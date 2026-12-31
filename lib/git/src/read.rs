//! Reading a repository: the [`Snapshot`] the graph, sidebar and status
//! views paint, commit and range details, file history, patch text for the
//! AI prompts and repository preferences.
//!
//! Git output is requested in NUL-separated formats (`-z`, `%x00`, `%00`,
//! `%1e` record separators), so subjects, names and paths with any
//! characters parse.
//!
//! # Cost of a snapshot
//!
//! [`snapshot`] runs a fixed number of git processes, independent of the
//! history size:
//!
//! 1. `rev-parse --absolute-git-dir --git-common-dir`;
//! 2. `for-each-ref` over every ref (targets, peeled tags, upstreams with
//!    ahead/behind, tag subjects; also the input of [`refs_signature`]);
//! 3. `config --get-regexp` for the remotes (ovnfs' checkout remotes are not
//!    among them: the `ovnfs` module reads those checkouts as worktrees, which
//!    costs a few git and ovnfs calls per checkout, several at once, and
//!    nothing in a repository without checkouts);
//! 4. `worktree list --porcelain`;
//! 5. one `log --date-order` over every tip, fed on stdin (skipped when there
//!    are no commits);
//! 6. one `rev-list --not --remotes` for the unpushed set (skipped without
//!    remote-tracking branches: everything is local);
//!
//! The worker can paint the graph at this point, before:
//!
//! 7. `stash list` (only when `refs/stash` exists);
//! 8. `submodule status` (only when `.gitmodules` exists);
//! 9. one `status --porcelain` per live linked worktree (the worker defers
//!    these reads until its interactive jobs are done, and recounts only the
//!    most recently active between full reads);
//! 10. `status --porcelain=v2` and change statistics.
//!
//! `HEAD` and the in-progress operation are read from files in the git
//! directory, not through git. On a 56k-commit, 3k-branch repository a
//! snapshot at the default limit takes about 0.3 s (the full history about
//! 0.6 s); in large worktrees `status --untracked-files=all` dominates.

use std::{
	fmt::Write as _,
	fs,
	io::{Read as _, Seek as _, SeekFrom},
	path::{Component, Path, PathBuf},
};

use stencil_hash::{Fnv64, HashMap, HashSet, StableHasher, stable_hash};
use stencil_i18n::tr;

pub use crate::model::{UntrustedRepo, detect_untrusted_repo, parse_dubious_ownership_path};
use crate::{
	GitError, Repo,
	asset::MAX_FILE_BYTES,
	diff::is_binary,
	graph::{self, CommitStat},
	model::{
		Branch, Change, Commit, CommitDetail, Conflict, DiffCounts, FileChange, Head, Oid, Operation,
		OperationKind, RangeDetail, RefKind, RefLabel, RefVisibility, Remote, RepoPrefs,
		ReviewDetail, ReviewSource, Scope, Signature, Snapshot, Stash, Submodule, SubmoduleState,
		Tag, Working, WorkingFile, Worktree, WorktreeKind,
		parse_co_authors as parse_detail_co_authors,
	},
	ovnfs,
};

/// The empty tree of SHA-1 repositories (the "parent" of a root commit).
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The empty tree of SHA-256 repositories.
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// `git log` format of a graph [`Commit`]: [`LOG_FIELDS`] NUL-separated
/// fields (records are NUL-terminated by `-z`). Intentionally excludes
/// `%G?`/`%GS`/`%GK`/`%GF` so bulk graph and history walks never spawn a
/// `gpg`/`ssh-keygen` subprocess per commit; signatures are verified off the
/// critical path by [`verify_commit_signature`].
const LOG_FORMAT: &str = "--format=%H%x00%P%x00%an%x00%ae%x00%at%x00%s%x00%b";

/// Fields per [`LOG_FORMAT`] record.
const LOG_FIELDS: usize = 7;

/// `git log` format of a [`CommitDetail`] header: [`DETAIL_FIELDS`] fields.
/// Intentionally excludes `%G?`/`%GS`/`%GK`/`%GF` so commit detail stays fast
/// and in-process compatible; signatures are verified off the critical path
/// via [`verify_commit_signature`].
const DETAIL_FORMAT: &str = "--format=%H%x00%P%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct%x00%B";

/// Fields per [`DETAIL_FORMAT`] record.
const DETAIL_FIELDS: usize = 9;

/// `git log` format of an interactive rebase step: [`REBASE_LOG_FIELDS`]
/// fields.
const REBASE_LOG_FORMAT: &str = "--format=%H%x00%an%x00%ae%x00%B";

/// Fields per [`REBASE_LOG_FORMAT`] record.
const REBASE_LOG_FIELDS: usize = 4;

/// `for-each-ref` format of a snapshot: NUL-separated fields, records ended
/// by `0x1e`. The tag subject is only read for tag objects.
const REF_FORMAT: &str = "--format=%(refname)%00%(objectname)%00%(objecttype)%00%(*objectname)%00%\
                          (*objecttype)%00%(symref)%00%(upstream:short)%00%(upstream:track)%00%\
                          (if:equals=tag)%(objecttype)%(then)%(contents:subject)%(end)%1e";

/// `for-each-ref` format of [`refs_signature`]: name, target and upstream
/// (no ahead/behind walk).
const SIG_FORMAT: &str = "--format=%(refname)%00%(objectname)%00%(upstream:short)%1e";

/// `git stash list` format: [`STASH_FIELDS`] fields.
const STASH_FORMAT: &str = "--format=%H%x00%P%x00%ct%x00%gs";

/// Fields per [`STASH_FORMAT`] record.
const STASH_FIELDS: usize = 4;

/// Reads everything the graph, sidebar and status views show, with history
/// cut at `limit` commits.
///
/// A commit an ovnfs checkout has and the repository lacks is fetched first
/// from the checkout's remote: the one thing a snapshot writes.
pub fn snapshot(repo: &Repo, limit: usize) -> Result<Snapshot, GitError> {
	snapshot_with(repo, limit, &RefVisibility::default())
}

/// Reads a snapshot using `visibility` to filter the commit-graph rev-walk
/// and pin the chosen branch to column 0. All refs are still listed in the
/// snapshot so the Refs view can unhide or unsolo them.
pub fn snapshot_with(
	repo: &Repo,
	limit: usize,
	visibility: &RefVisibility,
) -> Result<Snapshot, GitError> {
	graph_in(repo, limit, visibility, &mut ovnfs::Checkouts::default())?.finish()
}

/// History and refs, ready to paint while the worker reads the working trees.
pub(crate) struct GraphRead<'a> {
	/// The graph alone, not yet authoritative for changes or operations.
	pub snapshot:        Snapshot,
	repo:                &'a Repo,
	git_dir:             PathBuf,
	has_stash:           bool,
	/// Configured `commit.template` path, kept for status-only refreshes.
	pub template_config: Option<String>,
	/// Indices of linked worktrees eligible for a status read.
	pub count:           Vec<usize>,
}

impl GraphRead<'_> {
	/// Completes the same snapshot without walking history again.
	pub fn finish(mut self) -> Result<Snapshot, GitError> {
		let _span = tracing::debug_span!("snapshot_status").entered();
		let snap = &mut self.snapshot;
		if self.has_stash {
			snap.stashes = stashes(self.repo)?;
		}
		for index in self.count {
			let tree = &mut snap.worktrees[index];
			let (changes, diff_counts) = worktree_counts(self.repo, &tree.path);
			tree.changes = changes;
			tree.diff_counts = diff_counts;
		}
		let (working, porcelain_v2) = working_with_porcelain(self.repo)?;
		snap.working = working;
		if self.repo.root.join(".gitmodules").is_file() {
			snap.submodules = submodules(self.repo, &porcelain_v2)?;
		}
		snap.operation = operation(&self.git_dir, &snap.working);
		snap.commit_template = commit_template(
			self.repo,
			&self.git_dir,
			self.template_config.as_deref(),
			snap.operation.is_some(),
		);
		snap.provisional = false;
		Ok(self.snapshot)
	}
}

/// Reads all graph inputs, reusing the worker's unchanged ovnfs checkouts.
pub(crate) fn graph_in<'a>(
	repo: &'a Repo,
	limit: usize,
	visibility: &RefVisibility,
	checkouts: &mut ovnfs::Checkouts,
) -> Result<GraphRead<'a>, GitError> {
	let _span = tracing::debug_span!("snapshot", limit).entered();
	let dirs = Dirs::read(repo)?;
	// Before the refs are read: this may fetch.
	let (checkout_remotes, checkouts) = checkouts.read(repo, &dirs.common);
	let head_ref = read_head(repo, &dirs.git)?;
	let refs_out = repo.git(&["for-each-ref", REF_FORMAT])?;
	let mut refs = parse_refs(&refs_out);
	let listing = worktree_list(repo, &dirs.common)?;
	let refs_sig = signature(
		refs.iter().map(|r| (r.name, r.oid, r.upstream)),
		&head_ref,
		&dirs.common,
		&listing,
	);
	// A checkout's tracking ref is its `HEAD` as last fetched, not a branch.
	refs.retain(|r| !checkout_remotes.track(r.name));
	let default_remote_head = refs
		.iter()
		.find(|r| r.name == "refs/remotes/origin/HEAD" && !r.symref.is_empty())
		.map(|r| r.symref);
	let RepoConfig { remotes, commit_gpgsign, commit_template: template_config } =
		repo_config(repo, &checkout_remotes)?;
	let head = resolve_head(head_ref, &refs);
	let (branches, tags, default_branches) = classify(&refs, &remotes, &head);
	let has_stash = refs.iter().any(|r| r.name == "refs/stash");
	let (mut worktrees, count) = worktrees(repo, &listing);
	worktrees.extend(checkouts);
	let smart_set = visibility.smart_branches.then(|| {
		let recent = read_recent_checkouts(&dirs.git);
		smart_branches_set(&head, &branches, &worktrees, default_remote_head, &recent)
	});
	let (include_head, vis_branches, vis_tags, vis_worktrees) =
		visible_refs(visibility, &head, &branches, &tags, &worktrees, smart_set.as_ref());
	let tips = tips(include_head, &head, &vis_branches, &vis_tags, &vis_worktrees);
	let (mut commits, has_more) = history(repo, &tips, limit)?;
	let has_remotes = branches.iter().any(|b| b.remote.is_some());
	let walk = has_remotes && !commits.is_empty();
	let unpushed = unpushed(repo, &tips, &checkout_remotes, walk)?;
	mark_local(&mut commits, unpushed.as_ref());
	label(
		&mut commits,
		include_head,
		&head,
		&vis_branches,
		&vis_tags,
		&vis_worktrees,
		visibility.pinned_branch.as_deref(),
	);
	let pinned_oid = visibility.pinned_oid(&head, &branches, &tags);
	let layout = graph::layout_with_pin(&commits, pinned_oid, head.oid());
	let snapshot = Snapshot {
		name: repo
			.root
			.file_name()
			.map_or_default(|n| n.to_string_lossy().into_owned()),
		path: repo.root.clone(),
		head,
		branches,
		remotes,
		tags,
		worktrees,
		commits,
		layout,
		has_more,
		limit,
		refs_sig,
		provisional: true,
		commit_gpgsign,
		shallow: dirs.common.join("shallow").is_file(),
		default_branches,
		..Snapshot::default()
	};
	Ok(GraphRead { snapshot, repo, git_dir: dirs.git, has_stash, template_config, count })
}

/// Reads the index and worktree status and the operation git is in the
/// middle of (its unmerged paths as conflicts).
pub fn status(repo: &Repo) -> Result<(Working, Option<Operation>), GitError> {
	let (working, operation, _) = status_with_template(repo, None)?;
	Ok((working, operation))
}

/// Working-tree status, in-progress operation, and optional commit template
/// `(source, body)`.
pub(crate) type StatusWithTemplate = (Working, Option<Operation>, Option<(String, String)>);

/// [`status`] plus any pending merge/squash message or configured
/// `commit.template`.
pub(crate) fn status_with_template(
	repo: &Repo,
	template_config: Option<&str>,
) -> Result<StatusWithTemplate, GitError> {
	let _span = tracing::debug_span!("status").entered();
	let git_dir = repo.git_dir()?;
	let working = working(repo)?;
	let operation = operation(&git_dir, &working);
	let template = commit_template(repo, &git_dir, template_config, operation.is_some());
	Ok((working, operation, template))
}

/// A digest of every ref and its upstream, `HEAD`, the stash reflog and
/// worktree placement. Adding a detached worktree, using an existing branch
/// or setting an upstream moves no ref.
pub fn refs_signature(repo: &Repo) -> Result<u64, GitError> {
	let _span = tracing::debug_span!("refs_signature").entered();
	let dirs = Dirs::read(repo)?;
	let head = read_head(repo, &dirs.git)?;
	let out = repo.git(&["for-each-ref", SIG_FORMAT])?;
	let refs = records(&out).filter_map(|record| {
		let mut fields = record.split('\0');
		Some((fields.next()?, fields.next()?, fields.next()?))
	});
	Ok(signature(refs, &head, &dirs.common, &worktree_list(repo, &dirs.common)?))
}

/// A commit's metadata and its changes against its first parent (the empty
/// tree for a root); `tree` also lists every path in its tree.
pub fn commit_detail(repo: &Repo, id: &str, tree: bool) -> Result<CommitDetail, GitError> {
	let rev = format!("{id}^{{commit}}");
	let out = repo.git(&[
		"log",
		"-n1",
		"-z",
		"--no-show-signature",
		DETAIL_FORMAT,
		"--end-of-options",
		&rev,
		"--",
	])?;
	let fields: Vec<&str> = out.split('\0').collect();
	if fields.len() < DETAIL_FIELDS || fields[0].is_empty() {
		return Err(GitError::Invalid(tr!("error.no-commit", id = id)));
	}
	let id = fields[0].to_owned();
	let parents: Vec<String> = fields[1].split_whitespace().map(str::to_owned).collect();
	let base = parents
		.first()
		.map_or_else(|| empty_tree(&id).to_owned(), Clone::clone);
	let files = changes(repo, &base, &id)?;
	let tree = if tree {
		Some(ls_tree(repo, &id)?)
	} else {
		None
	};
	let message = fields[8];
	let conflicts = if parents.len() > 1 {
		parse_conflicts(message)
	} else {
		Vec::new()
	};
	let (subject, body) = split_message(message);
	let co_authors = parse_detail_co_authors(&body);
	Ok(CommitDetail {
		subject,
		body,
		author: fields[2].to_owned(),
		email: fields[3].to_owned(),
		time: fields[4].trim().parse().unwrap_or(0),
		committer: fields[5].to_owned(),
		committer_email: fields[6].to_owned(),
		commit_time: fields[7].trim().parse().unwrap_or(0),
		id,
		parents,
		files,
		tree,
		conflicts,
		signature: None,
		co_authors,
	})
}

/// Resolves the `.git` metadata directory for `root` (handling standard
/// repositories, linked worktrees/submodules with `.git` files, and bare
/// repositories) without spawning a subprocess.
pub(crate) fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
	let dot_git = root.join(".git");
	if dot_git.is_dir() {
		return Some(dot_git);
	}
	if dot_git.is_file() {
		let text = fs::read_to_string(&dot_git).ok()?;
		let target = text.trim_end().strip_prefix("gitdir: ")?;
		let dir = root.join(target);
		return Some(dir.canonicalize().unwrap_or(dir));
	}
	if root.join("HEAD").is_file() && root.join("objects").is_dir() {
		return Some(root.to_path_buf());
	}
	None
}

/// Whether raw commit object bytes contain a `gpgsig` or `gpgsig-sha256`
/// header before the blank line separating headers from the commit message.
fn raw_commit_has_signature_header(data: &[u8]) -> bool {
	let headers = match data.windows(2).position(|w| w == b"\n\n") {
		Some(pos) => &data[..pos],
		None => data,
	};
	headers
		.split(|&b| b == b'\n')
		.any(|line| line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 "))
}

/// Checks in-process via gitoxide whether commit `id` carries a signature
/// header (`Some(true)` / `Some(false)`), or `None` if the object cannot be
/// inspected directly.
///
/// Opens the repository each time: a handle kept open maps its packs, which
/// Windows then lets no `git gc` replace.
fn commit_has_signature_header(repo: &Repo, id: &str) -> Option<bool> {
	let git_dir = resolve_git_dir(&repo.root)?;
	let gix_repo = gix::open::Options::isolated()
		.with(gix::sec::Trust::Full)
		.open_path_as_is(true)
		.open(git_dir)
		.ok()?
		.to_thread_local();
	let oid = match gix::ObjectId::from_hex(id.as_bytes()) {
		Ok(oid) => oid,
		Err(_) => gix_repo.rev_parse_single(id).ok()?.detach(),
	};
	let object = gix_repo.find_object(oid).ok()?;
	(object.kind == gix::objs::Kind::Commit).then(|| raw_commit_has_signature_header(&object.data))
}

/// Verifies a commit's cryptographic signature (GPG / SSH) off the critical
/// [`commit_detail`] path.
///
/// Inspects raw commit object headers in-process first so unsigned commits
/// return `Ok(None)` with zero subprocess forks; only commits carrying a
/// `gpgsig` / `gpgsig-sha256` header invoke `git log -1` with `%G?`..`%GF`.
pub fn verify_commit_signature(repo: &Repo, id: &str) -> Result<Option<Signature>, GitError> {
	if !is_valid_commit_id(id) {
		return Err(GitError::Invalid(tr!("error.no-commit", id = id)));
	}
	if let Some(has_sig) = commit_has_signature_header(repo, id)
		&& !has_sig
	{
		return Ok(None);
	}
	if crate::builtin::selected(&repo.config.program) {
		return Ok(None);
	}
	let rev = format!("{id}^{{commit}}");
	let out = repo.git(&[
		"log",
		"-n1",
		"--no-show-signature",
		"--format=%G?%x1f%GS%x1f%GK%x1f%GF",
		"--end-of-options",
		&rev,
		"--",
	])?;
	let line = out.trim_end_matches(['\r', '\n']);
	let fields: Vec<&str> = line.split('\x1f').collect();
	if fields.len() < 4 {
		return Ok(None);
	}
	Ok(Signature::parse(fields[0], fields[1], fields[2], fields[3]))
}

/// Validates a commit id before passing it to `git diff-tree` or `git log
/// --stdin` so option-like or multiline entries cannot inject arguments.
fn is_valid_commit_id(id: &str) -> bool {
	!id.is_empty() && !id.starts_with('-') && !id.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\0'))
}

/// Per-commit diffstats (`files`, `additions`, `deletions`) for a batch of
/// commit ids, measured against each commit's first parent (the empty tree for
/// a root commit).
pub fn commit_stats(repo: &Repo, ids: &[String]) -> Result<Vec<(Oid, CommitStat)>, GitError> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	for id in ids {
		if !is_valid_commit_id(id) {
			return Err(GitError::Invalid(tr!("error.no-commit", id = id)));
		}
	}
	if crate::builtin::selected(&repo.config.program) {
		let mut out = Vec::with_capacity(ids.len());
		for id in ids {
			let raw = repo.git(&[
				"diff-tree",
				"-r",
				"-z",
				"--root",
				"--no-commit-id",
				"--numstat",
				"--end-of-options",
				id,
			])?;
			out.push((id.clone(), parse_numstat_z(&raw)));
		}
		return Ok(out);
	}
	let mut stdin = String::with_capacity(ids.len() * 41);
	for id in ids {
		stdin.push_str(id);
		stdin.push('\n');
	}
	let bytes = repo.git_bytes(
		&[
			"log",
			"--no-walk=unsorted",
			"--stdin",
			"-m",
			"--first-parent",
			"--numstat",
			"-z",
			"--no-show-signature",
			"--format=%x00%x1e%H%x00",
		],
		Some(stdin.as_bytes()),
	)?;
	let text = String::from_utf8_lossy_owned(bytes);
	Ok(parse_commit_stats_z(&text))
}

/// Parses `git log --no-walk --numstat -z --format=%x00%x1e%H%x00` output into
/// `(oid, CommitStat)` pairs by framing commit headers strictly at NUL token
/// boundaries and consuming both rename operands before inspecting the next
/// token.
fn parse_commit_stats_z(out: &str) -> Vec<(Oid, CommitStat)> {
	let mut result = Vec::new();
	let mut current: Option<(Oid, CommitStat)> = None;
	let mut tokens = out.split('\0');
	while let Some(tok) = tokens.next() {
		let line = tok.trim_start_matches('\n');
		if line.is_empty() {
			continue;
		}
		if let Some(oid) = line.strip_prefix('\x1e')
			&& !oid.contains('\t')
		{
			let oid = oid.trim();
			if !oid.is_empty() {
				if let Some(done) = current.take() {
					result.push(done);
				}
				current = Some((oid.to_owned(), CommitStat::default()));
			}
			continue;
		}
		let Some((_, stat)) = current.as_mut() else {
			continue;
		};
		parse_numstat_record(line, &mut tokens, stat);
	}
	if let Some(done) = current {
		result.push(done);
	}
	result
}

/// Parses a single commit's `-z --numstat` stream into one [`CommitStat`].
fn parse_numstat_z(out: &str) -> CommitStat {
	let mut tokens = out.split('\0');
	let mut stat = CommitStat::default();
	while let Some(tok) = tokens.next() {
		let line = tok.trim_start_matches('\n');
		if line.is_empty() {
			continue;
		}
		parse_numstat_record(line, &mut tokens, &mut stat);
	}
	stat
}

/// Consumes one `-z --numstat` record (`adds\tdels\tpath`, or empty path
/// followed by old and new path tokens for renames) into `stat`.
fn parse_numstat_record<'a>(
	line: &str,
	tokens: &mut impl Iterator<Item = &'a str>,
	stat: &mut CommitStat,
) {
	let mut parts = line.splitn(3, '\t');
	let (Some(adds), Some(dels), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
		return;
	};
	if path.is_empty() {
		// Rename in `-z --numstat`: old path then new path follow as two NUL
		// tokens; consume both before testing any subsequent token for a header.
		let _ = tokens.next();
		let _ = tokens.next();
	}
	stat.files = stat.files.saturating_add(1);
	stat.additions = stat
		.additions
		.saturating_add(adds.parse::<u32>().unwrap_or(0));
	stat.deletions = stat
		.deletions
		.saturating_add(dels.parse::<u32>().unwrap_or(0));
}

/// The combined change of the inclusive selection `oldest..=newest`:
/// `oldest^` (the empty tree for a root) against `newest`.
pub fn range_detail(repo: &Repo, oldest: &str, newest: &str) -> Result<RangeDetail, GitError> {
	let base = base_of(repo, oldest)?;
	let files = changes(repo, &base, newest)?;
	Ok(RangeDetail {
		oldest: oldest.to_owned(),
		newest: newest.to_owned(),
		files,
		ids: Vec::new(),
		file_commits: Vec::new(),
	})
}

/// The aggregate changed files and combined diffstat of an arbitrary
/// (possibly non-contiguous) selection of commits (`ids`, newest first).
pub fn batch_detail(repo: &Repo, ids: &[String]) -> Result<RangeDetail, GitError> {
	let (Some(newest), Some(oldest)) = (ids.first(), ids.last()) else {
		return Ok(RangeDetail {
			oldest:       String::new(),
			newest:       String::new(),
			files:        Vec::new(),
			ids:          Vec::new(),
			file_commits: Vec::new(),
		});
	};
	for id in ids {
		if !is_valid_commit_id(id) {
			return Err(GitError::Invalid(tr!("error.no-commit", id = id)));
		}
	}
	let per_commit = if ids.len() > 1 && !crate::builtin::selected(&repo.config.program) {
		let mut stdin = String::with_capacity(ids.len() * 41);
		for id in ids.iter().rev() {
			stdin.push_str(id);
			stdin.push('\n');
		}
		let bytes = repo.git_bytes(
			&[
				"log",
				"--no-walk=unsorted",
				"--stdin",
				"-m",
				"--first-parent",
				"-M",
				"--no-abbrev",
				"--raw",
				"--numstat",
				"-z",
				"--no-show-signature",
				"--format=%x1e%H%x00",
			],
			Some(stdin.as_bytes()),
		)?;
		let text = String::from_utf8_lossy_owned(bytes);
		parse_batch_changes_z(&text)
	} else {
		let mut out = Vec::with_capacity(ids.len());
		for id in ids.iter().rev() {
			let base = base_of(repo, id)?;
			out.push((id.clone(), changes(repo, &base, id)?));
		}
		out
	};
	let (files, file_commits) = aggregate_changes(per_commit);
	Ok(RangeDetail {
		oldest: oldest.clone(),
		newest: newest.clone(),
		files,
		ids: ids.to_vec(),
		file_commits,
	})
}

/// Parses `git log --no-walk=unsorted --stdin -m --first-parent -M --no-abbrev
/// --raw --numstat -z --format=%x1e%H%x00` into `(oid, Vec<FileChange>)` pairs
/// in input order.
fn parse_batch_changes_z(out: &str) -> Vec<(Oid, Vec<FileChange>)> {
	let mut result = Vec::new();
	for record in out.split('\x1e') {
		if record.is_empty() {
			continue;
		}
		let Some((id, rest)) = record.split_once('\0') else {
			continue;
		};
		let id = id.trim();
		if id.is_empty() {
			continue;
		}
		result.push((id.to_owned(), parse_changes(rest)));
	}
	result
}

/// Merges per-commit `(commit_id, files)` lists (oldest commit first) into one
/// aggregate file list with summed line stats, sorted by path, alongside the
/// newest selected commit id that modified each path.
fn aggregate_changes(
	commits: impl IntoIterator<Item = (Oid, Vec<FileChange>)>,
) -> (Vec<FileChange>, Vec<Oid>) {
	let mut by_path: HashMap<String, (FileChange, Oid)> = HashMap::default();
	for (commit_id, files) in commits {
		for file in files {
			match by_path.get_mut(&file.path) {
				Some((existing, newest_commit)) => {
					existing.adds = existing.adds.saturating_add(file.adds);
					existing.dels = existing.dels.saturating_add(file.dels);
					existing.binary |= file.binary;
					existing.change = match (existing.change, file.change) {
						(Change::Added, Change::Modified) => Change::Added,
						(_, next) => next,
					};
					if existing.old_path.is_none() {
						existing.old_path = file.old_path;
					}
					existing.stamp = stable_hash(
						&[existing.stamp.to_le_bytes().as_slice(), file.stamp.to_le_bytes().as_slice()]
							.concat(),
					);
					newest_commit.clone_from(&commit_id);
				},
				None => {
					by_path.insert(file.path.clone(), (file, commit_id.clone()));
				},
			}
		}
	}
	let mut paired: Vec<(FileChange, Oid)> = by_path.into_values().collect();
	paired.sort_by(|(a, _), (b, _)| a.path.cmp(&b.path));
	paired.into_iter().unzip()
}

/// What review `source` holds.
///
/// The scope its files' diffs open in, its
/// files and how many commits it spans. A branch is compared from its merge
/// base with the branch it is compared with ([`ReviewSource::Branch`]).
pub fn review_detail(repo: &Repo, source: ReviewSource) -> Result<ReviewDetail, GitError> {
	let missing = |what: &str| GitError::Invalid(tr!("error.no-branch-or-commit", reference = what));
	let (scope, base, from, to) = match &source {
		ReviewSource::Commit(id) => (Scope::Commit(id.clone()), None, base_of(repo, id)?, id.clone()),
		ReviewSource::Range { oldest, newest } => {
			let scope = Scope::Range { oldest: oldest.clone(), newest: newest.clone() };
			(scope, None, base_of(repo, oldest)?, newest.clone())
		},
		ReviewSource::Branch { tip, base } => {
			let tip_id = commit_of(repo, tip).ok_or_else(|| missing(tip))?;
			let base = match base {
				Some(base) => base.clone(),
				None => compare_base(repo, tip)
					.ok_or_else(|| GitError::Invalid(tr!("error.no-compare-branch", tip = tip)))?,
			};
			let base_id = commit_of(repo, &base).ok_or_else(|| missing(&base))?;
			let fork = repo
				.git(&["merge-base", &base_id, &tip_id])?
				.trim()
				.to_owned();
			if fork.is_empty() {
				return Err(GitError::Invalid(tr!("error.no-shared-history", tip = tip, base = &base)));
			}
			let scope = Scope::Compare { base: fork.clone(), tip: tip_id.clone() };
			(scope, Some(base), fork, tip_id)
		},
	};
	let files = changes(repo, &from, &to)?;
	let commits = count(repo, &from, &to)?;
	Ok(ReviewDetail { source, scope, base, commits, files })
}

/// The commit `name` (a branch, tag or id) names, if any.
fn commit_of(repo: &Repo, name: &str) -> Option<String> {
	if name.starts_with('-') {
		return None;
	}
	let out = repo
		.git(&["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])
		.ok()?;
	let id = out.trim();
	is_oid(id).then(|| id.to_owned())
}

/// The branch `tip` is compared with by default: the `origin` remote's
/// default branch, else `main` or `master` (local, then `origin`'s), unless
/// that is `tip` itself; else `tip`'s upstream.
fn compare_base(repo: &Repo, tip: &str) -> Option<String> {
	let remote = repo
		.git(&["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
		.ok()
		.map(|name| name.trim().to_owned())
		.filter(|name| !name.is_empty());
	let named = ["main", "master", "origin/main", "origin/master"].map(str::to_owned);
	remote
		.into_iter()
		.chain(named)
		.filter(|name| name != tip)
		.find(|name| commit_of(repo, name).is_some())
		.or_else(|| {
			let upstream = format!("{tip}@{{upstream}}");
			repo
				.git(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", &upstream])
				.ok()
				.map(|name| name.trim().to_owned())
				.filter(|name| !name.is_empty())
		})
}

/// The commits reachable from `tip` and not from `base` (every one when
/// `base` is the empty tree).
fn count(repo: &Repo, base: &str, tip: &str) -> Result<u32, GitError> {
	let span = format!("{base}..{tip}");
	let arg = if base == empty_tree(tip) {
		tip
	} else {
		span.as_str()
	};
	let out = repo.git(&["rev-list", "--count", "--end-of-options", arg])?;
	Ok(out.trim().parse().unwrap_or(0))
}

/// One file's commit history, newest first, with how the file changed in each
/// commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileHistory {
	/// Commits touching the file, newest first; labels are empty.
	pub commits:  Vec<Commit>,
	/// Per-commit file change kind (parallel to `commits`).
	pub changes:  Vec<Option<Change>>,
	/// Per-commit `(path, old_path)` (parallel to `commits`), where `old_path`
	/// is `Some` for renames and copies.
	pub paths:    Vec<(String, Option<String>)>,
	/// Older commits remain beyond `limit`.
	pub has_more: bool,
}

/// Record-separated [`LOG_FORMAT`] for `git log --name-status -z`.
const FILE_HISTORY_FORMAT: &str = "--format=%x1e%H%x00%P%x00%an%x00%ae%x00%at%x00%s%x00%b";

/// The newest `limit` commits of `HEAD` touching `path`, following renames,
/// with per-commit change kinds and whether older commits remain.
pub fn file_history_detail(repo: &Repo, path: &str, limit: usize) -> Result<FileHistory, GitError> {
	if limit == 0 || resolve(repo, "HEAD")?.is_none() {
		return Ok(FileHistory::default());
	}
	let n = limit.saturating_add(1).to_string();
	let out = repo.git(&[
		"--literal-pathspecs",
		"log",
		"--follow",
		"--name-status",
		"-z",
		"--no-show-signature",
		FILE_HISTORY_FORMAT,
		"-n",
		&n,
		"HEAD",
		"--",
		path,
	])?;
	let mut history = parse_file_history(&out);
	history.has_more = history.commits.len() > limit;
	history.commits.truncate(limit);
	history.changes.truncate(limit);
	history.paths.truncate(limit);
	let has_remotes = !repo
		.git(&["for-each-ref", "--count=1", "--format=%(refname)", "refs/remotes"])?
		.trim()
		.is_empty();
	let walk = has_remotes && !history.commits.is_empty();
	let checkouts = if walk {
		ovnfs::Remotes::read(repo, &Dirs::read(repo)?.common)
	} else {
		ovnfs::Remotes::default()
	};
	let unpushed = unpushed(repo, &["HEAD"], &checkouts, walk)?;
	mark_local(&mut history.commits, unpushed.as_ref());
	Ok(history)
}

/// Parses [`FILE_HISTORY_FORMAT`] with `--name-status -z`.
fn parse_file_history(out: &str) -> FileHistory {
	let mut commits = Vec::new();
	let mut changes = Vec::new();
	let mut paths = Vec::new();
	for record in out.split('\x1e') {
		if record.is_empty() {
			continue;
		}
		let fields: Vec<&str> = record.split('\0').collect();
		if fields.len() < LOG_FIELDS {
			continue;
		}
		let id = fields[0].trim_start_matches('\n');
		if id.is_empty() {
			continue;
		}
		let status = fields
			.get(LOG_FIELDS)
			.and_then(|s| s.trim_start_matches(['\n', '\r']).bytes().next());
		let change = status.and_then(status_change);
		let path_entry = match status {
			Some(b'R' | b'C') => match fields.get(LOG_FIELDS + 2).copied() {
				Some(new_path) if !new_path.is_empty() => {
					let old_path = fields
						.get(LOG_FIELDS + 1)
						.copied()
						.filter(|s| !s.is_empty())
						.map(str::to_owned);
					(new_path.to_owned(), old_path)
				},
				_ => (String::new(), None),
			},
			Some(_) => (
				fields
					.get(LOG_FIELDS + 1)
					.copied()
					.unwrap_or_default()
					.to_owned(),
				None,
			),
			None => (String::new(), None),
		};
		commits.push(Commit {
			id:         id.to_owned(),
			parents:    fields[1].split_whitespace().map(str::to_owned).collect(),
			author:     fields[2].to_owned(),
			email:      fields[3].to_owned(),
			time:       fields[4].trim().parse().unwrap_or(0),
			subject:    fields[5].to_owned(),
			summary:    fields[6]
				.lines()
				.map(str::trim)
				.find(|l| !l.is_empty())
				.unwrap_or_default()
				.to_owned(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		});
		changes.push(change);
		paths.push(path_entry);
	}
	FileHistory { commits, changes, paths, has_more: false }
}

/// The newest `limit` commits of `HEAD` touching `path`, following renames;
/// labels are left empty.
pub fn file_history(repo: &Repo, path: &str, limit: usize) -> Result<Vec<Commit>, GitError> {
	file_history_detail(repo, path, limit).map(|h| h.commits)
}

/// Unified patch text of `scope` (renames detected), cut to at most
/// `max_bytes` at a line boundary with a marker line naming what was left
/// out.
pub fn patch(repo: &Repo, scope: &Scope, max_bytes: usize) -> Result<String, GitError> {
	patch_path(repo, scope, None, max_bytes)
}

/// The first `max_bytes` of the worktree root's `AGENTS.md` (lossy UTF-8);
/// `None` when it is absent, unreadable or blank.
pub fn agents_md(repo: &Repo, max_bytes: usize) -> Option<String> {
	let path = repo.root.join("AGENTS.md");
	let mut bytes = Vec::new();
	let read = fs::File::open(&path).and_then(|file| {
		file
			.take(u64::try_from(max_bytes).unwrap_or(u64::MAX))
			.read_to_end(&mut bytes)
	});
	if let Err(error) = read {
		tracing::debug!(path = %path.display(), %error, "no AGENTS.md for the prompt");
		return None;
	}
	let text = String::from_utf8_lossy(&bytes).into_owned();
	(!text.trim().is_empty()).then_some(text)
}

/// Unified patch text of a scope, optionally restricted to one literal path.
pub fn patch_path(
	repo: &Repo,
	scope: &Scope,
	path: Option<&str>,
	max_bytes: usize,
) -> Result<String, GitError> {
	// Tree-to-tree patches render in process; index and worktree patches stay
	// on git (the in-process index diff missed staged paths on a live
	// index-v4 worktree).
	let range = match scope {
		Scope::Commit(id) => Some((None, id, id)),
		Scope::Range { oldest, newest } => Some((None, oldest, newest)),
		Scope::Compare { base, tip } => Some((Some(base), base, tip)),
		Scope::Staged | Scope::Unstaged => None,
	};
	if let Some((base, oldest, head)) = range
		&& repo.config.encoding == crate::Encoding::Utf8
	{
		let base = match base {
			Some(base) => base.clone(),
			None => base_of(repo, oldest)?,
		};
		let options = stencil_vcs::DiffOptions {
			base: Some(base),
			head: Some(head.clone()),
			files: path.into_iter().map(str::to_owned).collect(),
			..Default::default()
		};
		return Ok(truncate(repo.vcs()?.diff_text(&options)?, max_bytes));
	}
	if let Some(path) = path {
		let paths = [path];
		let bytes = match scope {
			Scope::Commit(id) => crate::diff::git_diff(repo, &[&base_of(repo, id)?, id], &paths)?,
			Scope::Range { oldest, newest } => {
				crate::diff::git_diff(repo, &[&base_of(repo, oldest)?, newest], &paths)?
			},
			Scope::Compare { base, tip } => crate::diff::git_diff(repo, &[base, tip], &paths)?,
			Scope::Staged => crate::diff::git_diff(repo, &["--cached", "-M"], &paths)?,
			Scope::Unstaged => crate::diff::unstaged_patch(repo, path, &["-M"], &paths)?,
		};
		return Ok(truncate(repo.config.encoding.decode(&bytes), max_bytes));
	}
	let bytes = match scope {
		Scope::Commit(id) => tree_patch(repo, &base_of(repo, id)?, id)?,
		Scope::Range { oldest, newest } => tree_patch(repo, &base_of(repo, oldest)?, newest)?,
		Scope::Compare { base, tip } => tree_patch(repo, base, tip)?,
		Scope::Staged => {
			repo.git_bytes(&["diff", "--cached", "-M", "--no-color", "--no-ext-diff"], None)?
		},
		Scope::Unstaged => repo.git_bytes(&["diff", "-M", "--no-color", "--no-ext-diff"], None)?,
	};
	Ok(truncate(repo.config.encoding.decode(&bytes), max_bytes))
}

/// Maximum commits loaded for a single interactive rebase session.
pub const MAX_REBASE_STEPS: usize = 500;

/// Enumerates commits in `<base>..HEAD` (or all commits reachable from `HEAD`
/// when `base` is `None`) in chronological (oldest-first) order for interactive
/// rebase. A range holding a merge is refused: replaying it as a flat list
/// would leave the merge out.
pub fn rebase_steps(
	repo: &Repo,
	base: Option<&str>,
) -> Result<Vec<crate::rebase::RebaseStep>, GitError> {
	rebase_steps_bounded(repo, base, MAX_REBASE_STEPS)
}

fn rebase_steps_bounded(
	repo: &Repo,
	base: Option<&str>,
	max_steps: usize,
) -> Result<Vec<crate::rebase::RebaseStep>, GitError> {
	let range = match base.map(str::trim).filter(|b| !b.is_empty()) {
		Some(base) => {
			if base.starts_with('-') {
				return Err(GitError::Invalid(tr!("error.option-like-operand").into_owned()));
			}
			format!("{base}..HEAD")
		},
		None => String::from("HEAD"),
	};
	let merge = repo.git(&["rev-list", "--merges", "-n1", "--end-of-options", &range, "--"])?;
	if !merge.trim().is_empty() {
		return Err(GitError::Invalid(tr!("error.rebase-merge-history").into_owned()));
	}
	let limit_arg = format!("-n{}", max_steps.saturating_add(1));
	let out = repo.git(&[
		"log",
		&limit_arg,
		"--reverse",
		"--no-show-signature",
		"-z",
		REBASE_LOG_FORMAT,
		"--end-of-options",
		&range,
		"--",
	])?;
	let steps = parse_rebase_steps(&out);
	if steps.len() > max_steps {
		return Err(GitError::Invalid(tr!("error.rebase-too-many-commits", max = max_steps)));
	}
	Ok(steps)
}

/// Loads full commit metadata for `shas` in the exact order given for
/// interactive cherry-pick.
pub fn cherry_pick_steps(
	repo: &Repo,
	shas: &[String],
) -> Result<Vec<crate::rebase::RebaseStep>, GitError> {
	if shas.is_empty() {
		return Ok(Vec::new());
	}
	for sha in shas {
		if sha.trim().is_empty() || sha.starts_with('-') {
			return Err(GitError::Invalid(tr!("error.option-like-operand").into_owned()));
		}
	}
	let mut args = vec![
		"log",
		"--no-walk=unsorted",
		"--no-show-signature",
		"-z",
		REBASE_LOG_FORMAT,
		"--end-of-options",
	];
	args.extend(shas.iter().map(String::as_str));
	args.push("--");
	let out = repo.git(&args)?;
	Ok(parse_rebase_steps(&out))
}

/// Parses [`REBASE_LOG_FORMAT`] NUL-separated output into chronological
/// [`crate::rebase::RebaseStep`]s.
fn parse_rebase_steps(out: &str) -> Vec<crate::rebase::RebaseStep> {
	let fields: Vec<&str> = out.split('\0').collect();
	fields
		.as_chunks::<REBASE_LOG_FIELDS>()
		.0
		.iter()
		.filter_map(|f| {
			let sha = f[0].trim_start_matches('\n').trim();
			(!sha.is_empty()).then(|| {
				let message = f[3].trim_end_matches(['\r', '\n']);
				crate::rebase::RebaseStep::with_meta(sha, message, f[1], f[2], 0)
			})
		})
		.collect()
}

/// LFS patterns, the LFS filter and sparse-checkout paths.
pub fn repo_prefs(repo: &Repo) -> Result<RepoPrefs, GitError> {
	let config = config_regexp(repo, &[], r"^(filter\.lfs\..*|core\.sparsecheckout)$")?;
	let value = |key: &str| {
		config
			.iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	};
	let lfs_installed = ["filter.lfs.process", "filter.lfs.clean", "filter.lfs.smudge"]
		.iter()
		.any(|key| value(key).is_some_and(|v| !v.trim().is_empty()));
	let sparse = if value("core.sparsecheckout").is_some_and(config_bool) {
		let list = repo.git(&["sparse-checkout", "list"])?;
		Some(
			list
				.lines()
				.map(str::trim)
				.filter(|l| !l.is_empty())
				.collect::<Vec<_>>()
				.join("\n"),
		)
	} else {
		None
	};
	let attributes = fs::read_to_string(repo.root.join(".gitattributes")).unwrap_or_default();
	Ok(RepoPrefs { lfs_patterns: lfs_patterns(&attributes), lfs_installed, sparse })
}

/// Subject and body of `HEAD`'s message (the amend prefill).
pub fn head_message(repo: &Repo) -> Result<(String, String), GitError> {
	let out = repo.git(&["log", "-n1", "--no-show-signature", "--format=%B", "HEAD", "--"])?;
	Ok(split_message(&out))
}

/// The per-worktree and the shared git directory.
struct Dirs {
	/// `HEAD`, `MERGE_HEAD`, `rebase-merge/`, … live here.
	git:    PathBuf,
	/// Refs and reflogs shared by every worktree.
	common: PathBuf,
}

impl Dirs {
	/// Asks git for both directories in one call.
	fn read(repo: &Repo) -> Result<Self, GitError> {
		let out = repo.git(&["rev-parse", "--absolute-git-dir", "--git-common-dir"])?;
		let mut lines = out.lines();
		let git = PathBuf::from(lines.next().unwrap_or_default());
		let common = lines
			.next()
			.map_or_else(|| git.clone(), |c| repo.root.join(c));
		Ok(Self { git, common })
	}
}

/// What the `HEAD` file says.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HeadRef {
	/// `ref: <full ref name>`.
	Symbolic(String),
	/// A detached commit id.
	Detached(String),
}

/// Reads `HEAD` from the git directory, asking git only when the file does
/// not hold it (the reftable backend).
fn read_head(repo: &Repo, git_dir: &Path) -> Result<HeadRef, GitError> {
	let text = fs::read_to_string(git_dir.join("HEAD")).unwrap_or_default();
	let text = text.trim();
	match text.strip_prefix("ref:") {
		Some(target) if target.trim() != "refs/heads/.invalid" => {
			return Ok(HeadRef::Symbolic(target.trim().to_owned()));
		},
		None if is_oid(text) => return Ok(HeadRef::Detached(text.to_owned())),
		_ => {},
	}
	match repo.git(&["symbolic-ref", "-q", "HEAD"]) {
		Ok(target) => Ok(HeadRef::Symbolic(target.trim().to_owned())),
		Err(GitError::Failed { code: Some(1), .. }) => {
			let oid = resolve(repo, "HEAD")?.unwrap_or_default();
			Ok(HeadRef::Detached(oid))
		},
		Err(error) => Err(error),
	}
}

/// The full id `rev` resolves to, `None` when it does not (an unborn
/// `HEAD`).
fn resolve(repo: &Repo, rev: &str) -> Result<Option<String>, GitError> {
	Ok(repo.vcs()?.resolve_ref(rev)?)
}

/// A full hex object id (SHA-1 or SHA-256).
pub(crate) fn is_oid(text: &str) -> bool {
	matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The empty tree of the hash `id` is written in.
const fn empty_tree(id: &str) -> &'static str {
	if id.len() == 64 {
		EMPTY_TREE_SHA256
	} else {
		EMPTY_TREE_SHA1
	}
}

/// Records of a `%1e`-terminated `for-each-ref` output (each followed by the
/// newline `for-each-ref` appends).
fn records(out: &str) -> impl Iterator<Item = &str> {
	out.split('\x1e')
		.map(|r| r.trim_start_matches('\n'))
		.filter(|r| !r.is_empty())
}

/// One `for-each-ref` record of [`REF_FORMAT`].
#[derive(Clone, Copy, Debug)]
struct RawRef<'a> {
	/// Full name (`refs/heads/main`).
	name:        &'a str,
	/// Target object.
	oid:         &'a str,
	/// Target object type (`commit`, `tag`, …).
	kind:        &'a str,
	/// A tag's peeled object.
	peeled:      &'a str,
	/// A tag's peeled object type.
	peeled_kind: &'a str,
	/// A symbolic ref's target (`refs/remotes/origin/main` for `origin/HEAD`),
	/// empty for non-symbolic refs.
	symref:      &'a str,
	/// `%(upstream:short)`.
	upstream:    &'a str,
	/// `%(upstream:track)` (`[ahead 1, behind 2]`, `[gone]`).
	track:       &'a str,
	/// An annotated tag's subject.
	subject:     &'a str,
}

/// Parses [`REF_FORMAT`] output.
fn parse_refs(out: &str) -> Vec<RawRef<'_>> {
	records(out)
		.filter_map(|record| {
			let f: Vec<&str> = record.split('\0').collect();
			(f.len() >= 9).then(|| RawRef {
				name:        f[0],
				oid:         f[1],
				kind:        f[2],
				peeled:      f[3],
				peeled_kind: f[4],
				symref:      f[5],
				upstream:    f[6],
				track:       f[7],
				subject:     f[8],
			})
		})
		.collect()
}

/// The ref digest: every `(name, target, upstream)` in order, the `HEAD`
/// file, the stash reflog's length (dropping an older stash entry leaves
/// the ref), and `.git/shallow` contents.
fn signature<'a>(
	refs: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
	head: &HeadRef,
	common: &Path,
	listing: &str,
) -> u64 {
	let mut hash = Fnv64::new();
	hash.write(listing.as_bytes());
	for (name, oid, upstream) in refs {
		hash.write(name.as_bytes());
		hash.write(&[0]);
		hash.write(oid.as_bytes());
		hash.write(&[0]);
		hash.write(upstream.as_bytes());
		hash.write(&[0]);
	}
	match head {
		HeadRef::Symbolic(target) => {
			hash.write(b"ref:");
			hash.write(target.as_bytes());
		},
		HeadRef::Detached(oid) => hash.write(oid.as_bytes()),
	}
	let stash_log = fs::metadata(common.join("logs/refs/stash")).map_or_default(|m| m.len());
	hash.write(&stash_log.to_le_bytes());
	let shallow = fs::read(common.join("shallow")).unwrap_or_default();
	hash.write(&[0xff]);
	hash.write(&shallow);
	hash.finish()
}

/// [`Head`] from the `HEAD` file and the refs.
fn resolve_head(head: HeadRef, refs: &[RawRef<'_>]) -> Head {
	match head {
		HeadRef::Detached(oid) => Head::Detached { oid },
		HeadRef::Symbolic(full) => {
			let oid = refs
				.iter()
				.find(|r| r.name == full)
				.map(|r| r.oid.to_owned());
			let name = full.strip_prefix("refs/heads/").unwrap_or(&full).to_owned();
			Head::Branch { name, oid }
		},
	}
}

/// Values read in one `git config --get-regexp` call during snapshot open.
struct RepoConfig {
	remotes:         Vec<Remote>,
	commit_gpgsign:  bool,
	commit_template: Option<String>,
}

/// Configured remotes (sorted by name, without ovnfs `checkouts`' own) plus
/// `commit.gpgsign` and `commit.template`.
fn repo_config(repo: &Repo, checkouts: &ovnfs::Remotes) -> Result<RepoConfig, GitError> {
	let mut remotes: Vec<Remote> = Vec::new();
	let mut push_urls: Vec<(String, String)> = Vec::new();
	let mut commit_gpgsign = false;
	let mut commit_template = None;
	for (key, value) in
		config_regexp(repo, &[], r"^(remote\..*\.(url|pushurl)|commit\.(gpgsign|template))$")?
	{
		if key == "commit.gpgsign" {
			commit_gpgsign = config_bool(&value);
			continue;
		}
		if key == "commit.template" {
			let path = value.trim();
			commit_template = (!path.is_empty()).then(|| path.to_owned());
			continue;
		}
		let Some(rest) = key.strip_prefix("remote.") else {
			continue;
		};
		if let Some(name) = rest.strip_suffix(".pushurl") {
			push_urls.push((name.to_owned(), value));
		} else if let Some(name) = rest.strip_suffix(".url")
			&& !remotes.iter().any(|r| r.name == name)
			&& !checkouts.has(name)
		{
			remotes.push(Remote { name: name.to_owned(), url: value, push_url: None });
		}
	}
	for (name, url) in push_urls {
		if let Some(remote) = remotes.iter_mut().find(|r| r.name == name)
			&& remote.url != url
			&& remote.push_url.is_none()
		{
			remote.push_url = Some(url);
		}
	}
	remotes.sort_by(|a, b| a.name.cmp(&b.name));
	Ok(RepoConfig { remotes, commit_gpgsign, commit_template })
}

/// Strips git `#` comment lines and scissors markers from a commit template or
/// pending operation message, returning `(subject, body)` when non-empty.
pub fn parse_commit_template(raw: &str) -> Option<(String, String)> {
	const SCISSORS: &str = "# ------------------------ >8 ------------------------";
	let mut lines = Vec::new();
	for line in raw.lines() {
		let line = line.strip_suffix('\r').unwrap_or(line);
		if line == SCISSORS {
			break;
		}
		if line.starts_with('#') {
			continue;
		}
		lines.push(line);
	}
	let cleaned = lines.join("\n");
	let (subject, body) = split_message(&cleaned);
	if subject.is_empty() {
		None
	} else {
		Some((subject, body))
	}
}

/// Resolves a `commit.template` path: expands leading `~` / `~/` against the
/// user's home directory, and joins relative paths against `root`.
pub fn resolve_template_path(root: &Path, raw: &str) -> PathBuf {
	let trimmed = raw.trim();
	if let Some(rest) = trimmed
		.strip_prefix("~/")
		.or_else(|| trimmed.strip_prefix("~\\"))
		.or_else(|| (trimmed == "~").then_some(""))
		&& let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
	{
		let home = PathBuf::from(home);
		return if rest.is_empty() {
			home
		} else {
			home.join(rest)
		};
	}
	let path = PathBuf::from(trimmed);
	if path.is_absolute() {
		path
	} else {
		root.join(path)
	}
}

/// Maximum bytes read from `commit.template` or pending commit message files.
const MAX_COMMIT_TEMPLATE_BYTES: u64 = 64 * 1024;

/// Reads at most `max_bytes` from regular file `path` as UTF-8, dropping any
/// trailing incomplete UTF-8 sequence when truncated mid-codepoint.
fn read_capped_utf8(path: &Path, max_bytes: u64) -> Option<String> {
	use std::io::Read as _;

	let file = fs::File::open(path).ok()?;
	if !file.metadata().ok()?.is_file() {
		return None;
	}
	let mut buf = Vec::new();
	file.take(max_bytes).read_to_end(&mut buf).ok()?;
	match String::from_utf8(buf) {
		Ok(text) => Some(text),
		Err(err) => {
			let valid = err.utf8_error().valid_up_to();
			let mut bytes = err.into_bytes();
			if valid == 0 && !bytes.is_empty() {
				return None;
			}
			bytes.truncate(valid);
			String::from_utf8(bytes).ok()
		},
	}
}

/// Reads any pending operation message (`.git/MERGE_MSG`, `.git/SQUASH_MSG`,
/// or `.git/rebase-merge/message`) when `has_operation` is true, or configured
/// `commit.template`, stripping `#` comments.
fn commit_template(
	repo: &Repo,
	git_dir: &Path,
	template_config: Option<&str>,
	has_operation: bool,
) -> Option<(String, String)> {
	if has_operation {
		for name in ["MERGE_MSG", "SQUASH_MSG", "rebase-merge/message"] {
			if let Some(raw) = read_capped_utf8(&git_dir.join(name), MAX_COMMIT_TEMPLATE_BYTES)
				&& let Some(parsed) = parse_commit_template(&raw)
			{
				return Some(parsed);
			}
		}
	}
	let path = template_config.map(str::trim).filter(|p| !p.is_empty())?;
	let resolved = resolve_template_path(&repo.root, path);
	let raw = read_capped_utf8(&resolved, MAX_COMMIT_TEMPLATE_BYTES)?;
	parse_commit_template(&raw)
}

/// `git config <options> -z --get-regexp <pattern>` as `(key, value)` pairs
/// (keys are lowercase except subsections; a bare key's value is empty, as
/// every value is with `--name-only`). `--file <path>` reads that file alone.
pub(crate) fn config_regexp(
	repo: &Repo,
	options: &[&str],
	pattern: &str,
) -> Result<Vec<(String, String)>, GitError> {
	let mut args = vec!["config"];
	args.extend(options);
	args.extend(["-z", "--get-regexp", pattern]);
	let out = match repo.git(&args) {
		Ok(out) => out,
		Err(GitError::Failed { code: Some(1), .. }) => return Ok(Vec::new()),
		Err(error) => return Err(error),
	};
	Ok(out
		.split('\0')
		.filter(|entry| !entry.is_empty())
		.map(|entry| match entry.split_once('\n') {
			Some((key, value)) => (key.to_owned(), value.to_owned()),
			None => (entry.to_owned(), String::new()),
		})
		.collect())
}

/// A git config boolean (a bare key is true).
fn config_bool(value: &str) -> bool {
	matches!(value.trim().to_ascii_lowercase().as_str(), "" | "true" | "yes" | "on" | "1")
}

/// Branches (locals then remote-tracking, each by name), tags (by name),
/// and remote default branch short names resolved from symbolic
/// `refs/remotes/*/HEAD` refs.
fn classify(
	refs: &[RawRef<'_>],
	remotes: &[Remote],
	head: &Head,
) -> (Vec<Branch>, Vec<Tag>, Vec<String>) {
	let mut locals = Vec::new();
	let mut remote_branches = Vec::new();
	let mut tags = Vec::new();
	let mut default_branches = Vec::new();
	for r in refs {
		if let Some(name) = r.name.strip_prefix("refs/heads/") {
			let (ahead, behind, gone) = parse_track(r.track);
			locals.push(Branch {
				name: name.to_owned(),
				remote: None,
				target: r.oid.to_owned(),
				upstream: (!r.upstream.is_empty()).then(|| r.upstream.to_owned()),
				ahead,
				behind,
				gone,
				current: head.branch() == Some(name),
			});
		} else if let Some(name) = r.name.strip_prefix("refs/remotes/") {
			if !r.symref.is_empty() {
				let remote = remote_of(name, remotes);
				if name
					.strip_prefix(remote)
					.is_some_and(|rest| rest == "/HEAD")
					&& let Some(target_ref) = r.symref.strip_prefix("refs/remotes/")
					&& let Some(short) = target_ref
						.strip_prefix(remote)
						.and_then(|rest| rest.strip_prefix('/'))
					&& !short.is_empty()
				{
					default_branches.push(short.to_owned());
				}
				continue;
			}
			remote_branches.push(Branch {
				name:     name.to_owned(),
				remote:   Some(remote_of(name, remotes).to_owned()),
				target:   r.oid.to_owned(),
				upstream: None,
				ahead:    0,
				behind:   0,
				gone:     false,
				current:  false,
			});
		} else if let Some(name) = r.name.strip_prefix("refs/tags/") {
			let annotated = r.kind == "tag";
			let target = match (annotated, r.kind, r.peeled_kind) {
				(true, _, "commit") => r.peeled,
				(false, "commit", _) => r.oid,
				_ => continue,
			};
			tags.push(Tag {
				name: name.to_owned(),
				target: target.to_owned(),
				annotated,
				subject: annotated.then(|| r.subject.to_owned()),
			});
		}
	}
	locals.sort_by(|a, b| a.name.cmp(&b.name));
	remote_branches.sort_by(|a, b| a.name.cmp(&b.name));
	tags.sort_by(|a, b| a.name.cmp(&b.name));
	default_branches.sort();
	default_branches.dedup();
	locals.append(&mut remote_branches);
	(locals, tags, default_branches)
}

/// The remote a remote-tracking branch (`origin/feature/x`) belongs to: the
/// longest configured remote name prefixing it, else its first component.
fn remote_of<'a>(name: &'a str, remotes: &'a [Remote]) -> &'a str {
	remotes
		.iter()
		.map(|r| r.name.as_str())
		.filter(|r| {
			name
				.strip_prefix(r)
				.is_some_and(|rest| rest.starts_with('/'))
		})
		.max_by_key(|r| r.len())
		.unwrap_or_else(|| name.split_once('/').map_or(name, |(first, _)| first))
}

/// `(ahead, behind, gone)` from `%(upstream:track)`.
fn parse_track(track: &str) -> (u32, u32, bool) {
	let inner = track.trim().trim_start_matches('[').trim_end_matches(']');
	if inner == "gone" {
		return (0, 0, true);
	}
	let mut ahead = 0;
	let mut behind = 0;
	for part in inner.split(',').map(str::trim) {
		if let Some(n) = part.strip_prefix("ahead ") {
			ahead = n.parse().unwrap_or(0);
		} else if let Some(n) = part.strip_prefix("behind ") {
			behind = n.parse().unwrap_or(0);
		}
	}
	(ahead, behind, false)
}

/// Stash entries, newest first.
fn stashes(repo: &Repo) -> Result<Vec<Stash>, GitError> {
	let out = repo.git(&["stash", "list", "-z", "--no-show-signature", STASH_FORMAT])?;
	let fields: Vec<&str> = out.split('\0').collect();
	Ok(fields
		.as_chunks::<STASH_FIELDS>()
		.0
		.iter()
		.filter(|f| !f[0].trim().is_empty())
		.enumerate()
		.map(|(index, f)| Stash {
			index,
			target: f[0].trim().to_owned(),
			base: f[1]
				.split_whitespace()
				.next()
				.unwrap_or_default()
				.to_owned(),
			time: f[2].trim().parse().unwrap_or(0),
			message: f[3].to_owned(),
		})
		.collect())
}

/// Avoid another git process on the common path without linked worktrees.
fn worktree_list(repo: &Repo, common: &Path) -> Result<String, GitError> {
	if common.join("worktrees").is_dir() {
		repo.git(&["worktree", "list", "--porcelain"])
	} else {
		Ok(String::new())
	}
}

/// Linked worktrees other than this one and the indices to count after paint.
fn worktrees(repo: &Repo, listing: &str) -> (Vec<Worktree>, Vec<usize>) {
	if listing.is_empty() {
		return (Vec::new(), Vec::new());
	}
	let here = canonical(&repo.root);
	let linked: Vec<WorktreeEntry> = parse_worktrees(listing)
		.into_iter()
		.filter(|w| canonical(&w.worktree.path) != here && !w.bare)
		.collect();
	let count = linked
		.iter()
		.enumerate()
		.filter_map(|(i, w)| (!w.prunable).then_some(i))
		.collect();
	(linked.into_iter().map(|w| w.worktree).collect(), count)
}

/// The branches checked out in any worktree of `repo`, this one included
/// (git refuses to delete them).
pub(crate) fn checked_out(repo: &Repo) -> Result<Vec<String>, GitError> {
	let out = repo.git(&["worktree", "list", "--porcelain"])?;
	Ok(parse_worktrees(&out)
		.into_iter()
		.filter_map(|w| w.worktree.branch)
		.collect())
}

/// `path` with symlinks resolved (`/tmp` → `/private/tmp`), else as given.
fn canonical(path: &Path) -> PathBuf {
	fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Parses `git status --porcelain` bytes into `(total_changes, diff_counts)`.
pub fn parse_porcelain_counts(out: &[u8]) -> (usize, DiffCounts) {
	let mut total = 0;
	let mut counts = DiffCounts::default();
	for line in out.split(|&b| b == b'\n') {
		if line.len() < 2 {
			continue;
		}
		total += 1;
		let (x, y) = (line[0], line[1]);
		let conflict = matches!((x, y), (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D'));
		if conflict {
			counts.modified += 1;
		} else if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
			counts.renamed += 1;
		} else if x == b'D' || y == b'D' {
			counts.deleted += 1;
		} else if (x == b'?' && y == b'?') || x == b'A' || y == b'A' {
			counts.added += 1;
		} else {
			counts.modified += 1;
		}
	}
	(total, counts)
}

/// Changed paths and per-change-type counts in the worktree at `path`.
pub(crate) fn worktree_counts(repo: &Repo, path: &Path) -> (usize, DiffCounts) {
	let args = ["status", "--porcelain"];
	let Ok(mut command) = crate::base_command(&repo.config) else {
		return (0, DiffCounts::default());
	};
	command.arg("-C").arg(path).args(args);
	crate::run(command, &repo.config.program, &args, None)
		.map_or_default(|out| parse_porcelain_counts(&out))
}

/// One `worktree list --porcelain` entry.
struct WorktreeEntry {
	/// The worktree (without `changes`).
	worktree: Worktree,
	/// The main worktree of a bare repository.
	bare:     bool,
	/// Its directory is gone.
	prunable: bool,
}

/// Parses `git worktree list --porcelain`.
fn parse_worktrees(out: &str) -> Vec<WorktreeEntry> {
	let mut entries = Vec::new();
	for block in out.split("\n\n") {
		let mut entry = WorktreeEntry {
			worktree: Worktree {
				name:          String::new(),
				path:          PathBuf::new(),
				branch:        None,
				head:          None,
				changes:       0,
				diff_counts:   DiffCounts::default(),
				locked:        false,
				locked_reason: None,
				prunable:      false,
				kind:          WorktreeKind::Linked,
			},
			bare:     false,
			prunable: false,
		};
		for line in block.lines() {
			let (key, value) = line.split_once(' ').unwrap_or((line, ""));
			match key {
				"worktree" => entry.worktree.path = PathBuf::from(unquote(value)),
				"HEAD" if is_oid(value) && value.bytes().any(|b| b != b'0') => {
					entry.worktree.head = Some(value.to_owned());
				},
				"branch" => {
					let short = value.strip_prefix("refs/heads/").unwrap_or(value);
					entry.worktree.branch = Some(short.to_owned());
				},
				"bare" => entry.bare = true,
				"locked" => {
					entry.worktree.locked = true;
					let reason = unquote(value);
					if !reason.is_empty() {
						entry.worktree.locked_reason = Some(reason);
					}
				},
				"prunable" => {
					entry.prunable = true;
					entry.worktree.prunable = true;
				},
				_ => {},
			}
		}
		if entry.worktree.path.is_empty() {
			continue;
		}
		entries.push(entry);
	}
	name_worktrees(&mut entries);
	entries
}

/// Names every worktree by the fewest trailing components of its path that
/// tell it from the repository's other worktrees: the directory name unless
/// another shares it (`/work/.tree/pi` and `/work/weft/pi` are `.tree/pi`
/// and `weft/pi`).
fn name_worktrees(entries: &mut [WorktreeEntry]) {
	// Each path's components, last first.
	let parts: Vec<Vec<String>> = entries
		.iter()
		.map(|e| {
			e.worktree
				.path
				.components()
				.rev()
				.filter_map(|c| match c {
					Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
					_ => None,
				})
				.collect()
		})
		.collect();
	let name = |parts: &[String], depth: usize| {
		let mut tail: Vec<&str> = parts.iter().take(depth).map(String::as_str).collect();
		tail.reverse();
		tail.join("/")
	};
	let mut depth = vec![1; parts.len()];
	loop {
		let names: Vec<String> = parts.iter().zip(&depth).map(|(p, &d)| name(p, d)).collect();
		let mut uses: HashMap<&str, usize> = HashMap::default();
		for n in &names {
			*uses.entry(n).or_default() += 1;
		}
		let mut grew = false;
		for (i, n) in names.iter().enumerate() {
			if uses[n.as_str()] > 1 && depth[i] < parts[i].len() {
				depth[i] += 1;
				grew = true;
			}
		}
		if !grew {
			for (entry, n) in entries.iter_mut().zip(names) {
				entry.worktree.name = n;
			}
			return;
		}
	}
}

/// Undoes git's C-style path quoting (`"a\tb"`); unquoted text is returned
/// as is.
fn unquote(text: &str) -> String {
	let Some(inner) = text.strip_circumfix('"', '"') else {
		return text.to_owned();
	};
	let mut bytes = Vec::with_capacity(inner.len());
	#[expect(clippy::unused_peekable, reason = "`next_if_map` consumes octal digits")]
	let mut iter = inner.bytes().peekable();
	while let Some(b) = iter.next() {
		if b != b'\\' {
			bytes.push(b);
			continue;
		}
		match iter.next() {
			Some(b'n') => bytes.push(b'\n'),
			Some(b't') => bytes.push(b'\t'),
			Some(b'r') => bytes.push(b'\r'),
			Some(b'a') => bytes.push(0x07),
			Some(b'b') => bytes.push(0x08),
			Some(b'f') => bytes.push(0x0c),
			Some(b'v') => bytes.push(0x0b),
			Some(d @ b'0'..=b'7') => {
				let mut value = u32::from(d - b'0');
				for _ in 0..2 {
					if let Some(digit) = iter.next_if_map(|b| char::from(b).to_digit(8).ok_or(b)) {
						value = value * 8 + digit;
					}
				}
				bytes.push(value as u8);
			},
			Some(other) => bytes.push(other),
			None => bytes.push(b'\\'),
		}
	}
	String::from_utf8_lossy_owned(bytes)
}

/// Submodules from `git submodule status`, enriched with `.gitmodules` URLs,
/// missing-directory detection, and porcelain v2 `dirty`/`added` flags from
/// the snapshot's single `git status --porcelain=v2 -z` output.
fn submodules(repo: &Repo, porcelain_v2: &str) -> Result<Vec<Submodule>, GitError> {
	let mut subs = parse_submodules(&repo.git(&["submodule", "status"])?);
	if subs.is_empty() {
		return Ok(subs);
	}
	let urls = parse_gitmodules_urls(&repo.root.join(".gitmodules"));
	for sub in &mut subs {
		if let Some(url) = urls.get(&sub.path) {
			sub.url = Some(url.clone());
		}
		if sub.state != SubmoduleState::Uninitialized {
			sub.deleted = !repo.root.join(&sub.path).exists();
		}
	}
	apply_submodule_status(&mut subs, porcelain_v2);
	Ok(subs)
}

/// Applies `git status --porcelain=v2 -z` submodule flags onto `subs`:
/// index `A` marks `added`, and submodule state `S<c><m><u>` with tracked
/// changes (`M`) or untracked files (`U`) marks `dirty`.
fn apply_submodule_status(subs: &mut [Submodule], porcelain_v2: &str) {
	let by_path: HashMap<String, usize> = subs
		.iter()
		.enumerate()
		.map(|(i, s)| (s.path.clone(), i))
		.collect();
	let mut tokens = porcelain_v2.split('\0');
	while let Some(entry) = tokens.next() {
		let parsed = match entry.as_bytes().first() {
			// 1 XY sub mH mI mW hH hI path
			Some(b'1') => ordinary(entry, 9),
			// 2 XY sub mH mI mW hH hI Xscore path, then origPath
			Some(b'2') => {
				let res = ordinary(entry, 10);
				let _ = tokens.next();
				res
			},
			// u XY sub m1 m2 m3 mW h1 h2 h3 path
			Some(b'u') => ordinary(entry, 11),
			_ => None,
		};
		let Some((xy, path, fields)) = parsed else {
			continue;
		};
		let Some(&idx) = by_path.get(path) else {
			continue;
		};
		if xy.first() == Some(&b'A') {
			subs[idx].added = true;
		}
		let sub_state = fields[2].as_bytes();
		if sub_state.first() == Some(&b'S')
			&& (sub_state.get(2) == Some(&b'M') || sub_state.get(3) == Some(&b'U'))
		{
			subs[idx].dirty = true;
		}
	}
}

/// Extracts `path -> url` mappings from a `.gitmodules` file without spawning
/// a subprocess.
fn parse_gitmodules_urls(file: &Path) -> HashMap<String, String> {
	let Ok(text) = fs::read_to_string(file) else {
		return HashMap::default();
	};
	let mut map = HashMap::default();
	let mut cur_path: Option<String> = None;
	let mut cur_url: Option<String> = None;
	let flush = |map: &mut HashMap<String, String>,
	             cur_path: &mut Option<String>,
	             cur_url: &mut Option<String>| {
		if let (Some(p), Some(u)) = (cur_path.take(), cur_url.take()) {
			map.insert(p, u);
		} else {
			*cur_path = None;
			*cur_url = None;
		}
	};
	for raw in text.lines() {
		let line = raw.trim();
		if line.starts_with('[') && line.ends_with(']') {
			flush(&mut map, &mut cur_path, &mut cur_url);
			continue;
		}
		if let Some((k, v)) = line.split_once('=') {
			match k.trim() {
				"path" => cur_path = Some(v.trim().to_owned()),
				"url" => cur_url = Some(v.trim().to_owned()),
				_ => {},
			}
		}
	}
	flush(&mut map, &mut cur_path, &mut cur_url);
	map
}

/// Parses `git submodule status` lines (`+<oid> <path> (<describe>)`).
fn parse_submodules(out: &str) -> Vec<Submodule> {
	out.lines()
		.filter_map(|line| {
			let mut chars = line.chars();
			let state = match chars.next()? {
				' ' => SubmoduleState::Current,
				'-' => SubmoduleState::Uninitialized,
				'+' => SubmoduleState::Modified,
				'U' => SubmoduleState::Conflicted,
				_ => return None,
			};
			let (oid, rest) = chars.as_str().split_once(' ')?;
			let (path, describe) = match rest.strip_suffix(')').and_then(|r| r.rsplit_once(" (")) {
				Some((path, describe)) => (path, Some(describe.to_owned())),
				None => (rest, None),
			};
			Some(Submodule {
				path: path.to_owned(),
				oid: oid.to_owned(),
				state,
				describe,
				url: None,
				dirty: false,
				added: false,
				deleted: false,
			})
		})
		.collect()
}

/// Maximum number of recently checked-out branches added by Smart Branches
/// beyond `HEAD`, the default branch and active worktree branches.
const SMART_RECENT_LIMIT: usize = 5;

/// Tail bytes read from `logs/HEAD` when discovering recent checkouts.
const HEAD_REFLOG_TAIL_BYTES: u64 = 64 * 1024;

/// Reads recently checked-out branch names (newest first) from `logs/HEAD`.
fn read_recent_checkouts(git_dir: &Path) -> Vec<String> {
	let path = git_dir.join("logs/HEAD");
	let Ok(mut file) = fs::File::open(path) else {
		return Vec::new();
	};
	if let Ok(meta) = file.metadata()
		&& meta.len() > HEAD_REFLOG_TAIL_BYTES
	{
		let _ = file.seek(SeekFrom::Start(meta.len() - HEAD_REFLOG_TAIL_BYTES));
	}
	let mut bytes = Vec::new();
	if file.read_to_end(&mut bytes).is_err() {
		return Vec::new();
	}
	parse_recent_checkouts(&String::from_utf8_lossy(&bytes))
}

/// Parses `checkout: moving from <from> to <to>` reflog lines into distinct
/// branch names, newest first.
fn parse_recent_checkouts(reflog: &str) -> Vec<String> {
	let mut seen: HashSet<String> = HashSet::default();
	let mut out = Vec::new();
	for line in reflog.lines().rev() {
		let Some((_, message)) = line.split_once('\t') else {
			continue;
		};
		let Some(rest) = message.strip_prefix("checkout: moving from ") else {
			continue;
		};
		let Some((from, to)) = rest.split_once(" to ") else {
			continue;
		};
		for name in [to.trim(), from.trim()] {
			if !name.is_empty() && !is_oid(name) && seen.insert(name.to_owned()) {
				out.push(name.to_owned());
			}
		}
	}
	out
}

/// Computes the set of full ref names auto-soloed by Smart Branches.
///
/// Includes `HEAD`'s branch (and its upstream), the default branch
/// (`origin/HEAD` target, else `main`/`master`), linked worktree branches, and
/// up to [`SMART_RECENT_LIMIT`] recently checked-out branches.
pub fn smart_branches_set(
	head: &Head,
	branches: &[Branch],
	worktrees: &[Worktree],
	default_remote_head: Option<&str>,
	recent_checkouts: &[String],
) -> HashSet<String> {
	let locals: HashMap<&str, &Branch> = branches
		.iter()
		.filter(|b| b.remote.is_none())
		.map(|b| (b.name.as_str(), b))
		.collect();
	let remotes: HashSet<&str> = branches
		.iter()
		.filter(|b| b.remote.is_some())
		.map(|b| b.name.as_str())
		.collect();
	let mut out: HashSet<String> = HashSet::default();
	let add_local = |name: &str, out: &mut HashSet<String>| {
		if let Some(b) = locals.get(name) {
			out.insert(b.full_name());
			if let Some(up) = &b.upstream
				&& remotes.contains(up.as_str())
			{
				out.insert(format!("refs/remotes/{up}"));
			}
		}
	};

	if let Some(cur) = head.branch() {
		add_local(cur, &mut out);
	}
	if let Some(sym) = default_remote_head
		&& let Some(rem_name) = sym.strip_prefix("refs/remotes/")
	{
		if remotes.contains(rem_name) {
			out.insert(sym.to_owned());
		}
		if let Some(b) = branches
			.iter()
			.find(|b| b.remote.is_some() && b.name == rem_name)
		{
			add_local(b.short(), &mut out);
		}
	}
	if locals.contains_key("main") {
		add_local("main", &mut out);
		if remotes.contains("origin/main") {
			out.insert(String::from("refs/remotes/origin/main"));
		}
	} else if locals.contains_key("master") {
		add_local("master", &mut out);
		if remotes.contains("origin/master") {
			out.insert(String::from("refs/remotes/origin/master"));
		}
	} else if remotes.contains("origin/main") {
		out.insert(String::from("refs/remotes/origin/main"));
	} else if remotes.contains("origin/master") {
		out.insert(String::from("refs/remotes/origin/master"));
	}
	for wt in worktrees {
		if let Some(branch) = wt.branch.as_deref() {
			add_local(branch, &mut out);
		}
	}
	let mut recent_added = 0usize;
	for name in recent_checkouts {
		if recent_added >= SMART_RECENT_LIMIT {
			break;
		}
		if locals.contains_key(name.as_str()) {
			let full = format!("refs/heads/{name}");
			if !out.contains(&full) {
				add_local(name, &mut out);
				recent_added += 1;
			}
		}
	}
	out
}

/// Filters `head`, `branches`, `tags` and `worktrees` for the commit-graph
/// rev-walk and row labels according to `visibility`.
fn visible_refs<'a>(
	visibility: &RefVisibility,
	head: &'a Head,
	branches: &'a [Branch],
	tags: &'a [Tag],
	worktrees: &'a [Worktree],
	smart_set: Option<&HashSet<String>>,
) -> (bool, Vec<&'a Branch>, Vec<&'a Tag>, Vec<&'a Worktree>) {
	if !visibility.is_filtered() {
		return (true, branches.iter().collect(), tags.iter().collect(), worktrees.iter().collect());
	}
	let is_soloing = visibility.is_soloing();
	let vis_branches: Vec<&'a Branch> = branches
		.iter()
		.filter(|b| visibility.is_branch_visible(b, smart_set))
		.collect();
	let vis_tags: Vec<&'a Tag> = tags
		.iter()
		.filter(|t| visibility.is_tag_visible(t))
		.collect();
	let include_head = match head {
		Head::Branch { name, .. } => {
			if is_soloing {
				let full = format!("refs/heads/{name}");
				visibility.is_ref_soloed(&full, None)
					|| (visibility.smart_branches && smart_set.is_some_and(|set| set.contains(&full)))
			} else {
				true
			}
		},
		Head::Detached { .. } => {
			!is_soloing
				|| visibility.smart_branches
				|| visibility.solo_refs.iter().any(|r| r == "HEAD")
		},
	};
	let vis_worktrees: Vec<&'a Worktree> = worktrees
		.iter()
		.filter(|w| match w.branch.as_deref() {
			Some(name) => {
				let full = format!("refs/heads/{name}");
				let soloed = visibility.is_ref_soloed(&full, None)
					|| (visibility.smart_branches && smart_set.is_some_and(|set| set.contains(&full)));
				let hidden = visibility.is_ref_hidden(&full, None, false);
				RefVisibility::ref_visible(is_soloing, soloed, hidden)
			},
			None => !is_soloing || visibility.smart_branches,
		})
		.collect();
	(include_head, vis_branches, vis_tags, vis_worktrees)
}

/// Every commit id history is walked from: `HEAD` (when `include_head`),
/// visible branches, tag targets and linked worktree heads, deduplicated.
fn tips<'a>(
	include_head: bool,
	head: &'a Head,
	branches: &[&'a Branch],
	tags: &[&'a Tag],
	worktrees: &[&'a Worktree],
) -> Vec<&'a str> {
	let mut seen = HashSet::default();
	include_head
		.then(|| head.oid())
		.flatten()
		.into_iter()
		.chain(branches.iter().map(|b| b.target.as_str()))
		.chain(tags.iter().map(|t| t.target.as_str()))
		.chain(worktrees.iter().filter_map(|w| w.head.as_deref()))
		.filter(|oid| seen.insert(*oid))
		.collect()
}

/// The newest `limit` commits reachable from `tips` in `--date-order`, and
/// whether older ones remain (one `git log`).
fn history(repo: &Repo, tips: &[&str], limit: usize) -> Result<(Vec<Commit>, bool), GitError> {
	if tips.is_empty() {
		return Ok((Vec::new(), false));
	}
	let n = limit.saturating_add(1).to_string();
	let mut input = tips.join("\n");
	input.push('\n');
	let out = repo.git_bytes(
		&["log", "--date-order", "--no-show-signature", "-z", LOG_FORMAT, "-n", &n, "--stdin"],
		Some(input.as_bytes()),
	)?;
	let mut commits = parse_log(&String::from_utf8_lossy(&out));
	let has_more = commits.len() > limit;
	commits.truncate(limit);
	Ok((commits, has_more))
}

/// Extracts co-author display names from `Co-authored-by: Name <email>`
/// trailers in a commit message body (case-insensitive, deduplicated).
pub fn parse_co_authors(body: &str) -> Vec<String> {
	let mut out = Vec::new();
	for line in body.lines() {
		let trimmed = line.trim();
		let Some(prefix) = trimmed.get(..15) else {
			continue;
		};
		if !prefix.eq_ignore_ascii_case("co-authored-by:") {
			continue;
		}
		let rest = trimmed[15..].trim();
		let Some((name, email_rest)) = rest.split_once('<') else {
			continue;
		};
		let Some((email, _)) = email_rest.split_once('>') else {
			continue;
		};
		let name = name.trim();
		if name.is_empty() || email.trim().is_empty() {
			continue;
		}
		if !out
			.iter()
			.any(|existing: &String| existing.eq_ignore_ascii_case(name))
		{
			out.push(name.to_owned());
		}
	}
	out
}

/// Parses [`LOG_FORMAT`] output (labels empty, `local` false).
fn parse_log(out: &str) -> Vec<Commit> {
	let fields: Vec<&str> = out.split('\0').collect();
	fields
		.as_chunks::<LOG_FIELDS>()
		.0
		.iter()
		.filter_map(|f| {
			let id = f[0].trim_start_matches('\n');
			(!id.is_empty()).then(|| Commit {
				id:         id.to_owned(),
				parents:    f[1].split_whitespace().map(str::to_owned).collect(),
				author:     f[2].to_owned(),
				email:      f[3].to_owned(),
				time:       f[4].trim().parse().unwrap_or(0),
				subject:    f[5].to_owned(),
				summary:    f[6]
					.lines()
					.map(str::trim)
					.find(|l| !l.is_empty())
					.unwrap_or_default()
					.to_owned(),
				refs:       Vec::new(),
				local:      false,
				signature:  None,
				co_authors: parse_co_authors(f[6]),
			})
		})
		.collect()
}

/// Commits reachable from `tips` but from no remote-tracking branch (the
/// tracking refs of the ovnfs `checkouts` are not such); `None` (everything
/// is local) when `walk` is false because there are no remotes.
fn unpushed(
	repo: &Repo,
	tips: &[&str],
	checkouts: &ovnfs::Remotes,
	walk: bool,
) -> Result<Option<HashSet<String>>, GitError> {
	if !walk {
		return Ok(None);
	}
	let mut input = tips.join("\n");
	input.push('\n');
	let excluded: Vec<String> = checkouts.excluded().collect();
	let mut args = vec!["rev-list", "--stdin", "--not"];
	args.extend(excluded.iter().map(String::as_str));
	args.push("--remotes");
	let out = repo.git_bytes(&args, Some(input.as_bytes()))?;
	Ok(Some(
		String::from_utf8_lossy(&out)
			.lines()
			.map(str::to_owned)
			.collect(),
	))
}

/// Sets [`Commit::local`]: in `unpushed`, or everywhere when it is `None`.
fn mark_local(commits: &mut [Commit], unpushed: Option<&HashSet<String>>) {
	for commit in commits {
		commit.local = unpushed.is_none_or(|set| set.contains(&commit.id));
	}
}

/// Whether `label` matches `pinned` (a full ref name like `refs/heads/main`).
fn is_label_pinned(label: &RefLabel, pinned: Option<&str>) -> bool {
	let Some(pinned) = pinned else {
		return false;
	};
	match label.kind {
		RefKind::Branch => {
			(label.local
				&& pinned
					.strip_prefix("refs/heads/")
					.is_some_and(|n| n == label.name))
				|| label.remotes.iter().any(|r| {
					pinned
						.strip_prefix("refs/remotes/")
						.and_then(|rest| rest.strip_prefix(r.as_str()))
						.and_then(|rest| rest.strip_prefix('/'))
						.is_some_and(|n| n == label.name)
				})
		},
		RefKind::Tag => pinned
			.strip_prefix("refs/tags/")
			.is_some_and(|n| n == label.name),
		RefKind::Head => pinned == "HEAD",
		RefKind::Worktree => false,
	}
}

/// Attaches ref labels: detached `HEAD`, branches (a local and the
/// same-named remote-tracking branches at one commit share a label), tags,
/// linked worktrees.
///
/// Only refs at one of `commits` make labels, and a remote branch finds the
/// label it joins by `(commit, short name)` in a map: 60,000 remote branches
/// on one commit took 2.6 s scanning that commit's labels one by one.
fn label(
	commits: &mut [Commit],
	include_head: bool,
	head: &Head,
	branches: &[&Branch],
	tags: &[&Tag],
	worktrees: &[&Worktree],
	pinned_branch: Option<&str>,
) {
	let index: HashMap<&str, usize> = commits
		.iter()
		.enumerate()
		.map(|(i, c)| (c.id.as_str(), i))
		.collect();
	let mut at: Vec<Vec<RefLabel>> = vec![Vec::new(); commits.len()];
	// The first branch label per (commit, short name), as an index in `at`.
	let mut named: HashMap<(usize, &str), usize> = HashMap::default();
	let new = |kind, name: &str, local, head| RefLabel {
		kind,
		name: name.to_owned(),
		local,
		remotes: Vec::new(),
		head,
		checkout: false,
	};
	if include_head
		&& let Head::Detached { oid } = head
		&& let Some(&i) = index.get(oid.as_str())
	{
		at[i].push(new(RefKind::Head, "HEAD", false, true));
	}
	for branch in branches {
		let Some(&i) = index.get(branch.target.as_str()) else {
			continue;
		};
		let labels = &mut at[i];
		let Some(remote) = &branch.remote else {
			named.entry((i, &branch.name)).or_insert(labels.len());
			labels.push(new(RefKind::Branch, &branch.name, true, branch.current));
			continue;
		};
		let short = branch.short();
		let slot = *named.entry((i, short)).or_insert_with(|| {
			labels.push(new(RefKind::Branch, short, false, false));
			labels.len() - 1
		});
		labels[slot].remotes.push(remote.clone());
	}
	for tag in tags {
		if let Some(&i) = index.get(tag.target.as_str()) {
			at[i].push(new(RefKind::Tag, &tag.name, false, false));
		}
	}
	for worktree in worktrees {
		if let Some(&i) = worktree.head.as_deref().and_then(|oid| index.get(oid)) {
			let mut label = new(RefKind::Worktree, &worktree.name, false, false);
			label.checkout = worktree.kind == WorktreeKind::Checkout;
			at[i].push(label);
		}
	}
	for (commit, mut labels) in commits.iter_mut().zip(at) {
		if labels.is_empty() {
			continue;
		}
		labels.sort_by_key(|l| match l.kind {
			RefKind::Head => 0,
			RefKind::Branch if l.head => 1,
			RefKind::Branch | RefKind::Tag if is_label_pinned(l, pinned_branch) => 2,
			RefKind::Branch => 3,
			RefKind::Tag => 4,
			RefKind::Worktree => 5,
		});
		commit.refs = labels;
	}
}

/// The most changed paths `diff --numstat` names one by one. Past it, the
/// diff runs over the whole tree instead: git matches every index entry
/// against every pathspec (20,000 paths in a 78,000-file repository took 8 s
/// against 1.2 s for the whole diff), and the command line overflows near
/// 30,000.
const NUMSTAT_PATHSPECS: usize = 64;

/// Whether a side's change has line counts from `diff --numstat` (untracked
/// files are counted apart, conflicts not at all).
const fn numstat_counts(side: Option<Change>) -> bool {
	matches!(side, Some(c) if !matches!(c, Change::Untracked | Change::Conflicted))
}

/// What one [`working`] read spends line-counting untracked files, which it
/// re-reads on every refresh: in a debug build 5,000 three-line files took
/// 60 ms and 300 files of 1–4 MiB 260 ms. Files past either limit, in status
/// (path) order, get no stat.
#[derive(Clone, Copy, Debug)]
struct UntrackedBudget {
	/// Untracked files still to look at.
	files: usize,
	/// Bytes still to read.
	bytes: u64,
}

impl UntrackedBudget {
	/// One [`working`] read's: 1,000 files (~12 ms of small files) and 16 MiB
	/// (~6 ms warm; four files at [`MAX_FILE_BYTES`]).
	const READ: Self = Self { files: 1_000, bytes: 16 << 20 };
}

/// Index and worktree status (`status --porcelain=v2`), with per-side line
/// counts from `diff [--cached] --numstat` and a bounded read of untracked
/// files. The in-process index-vs-HEAD diff missed most staged paths on a live
/// index-v4 worktree.
fn working(repo: &Repo) -> Result<Working, GitError> {
	working_with_porcelain(repo).map(|(working, _)| working)
}

/// Like [`working`], also returning the raw `status --porcelain=v2 -z` output
/// so [`submodules`] can extract submodule `dirty`/`added` flags without
/// spawning a second `git status`.
fn working_with_porcelain(repo: &Repo) -> Result<(Working, String), GitError> {
	let out = repo.git_bytes(&["status", "--porcelain=v2", "-z", "--untracked-files=all"], None)?;
	let porcelain = String::from_utf8_lossy_owned(out);
	// Paths git itself just listed join the root unchecked ([`Repo::abs`]
	// stats every folder on the way, on each refresh).
	let mut working = parse_status(&porcelain, |path| worktree_stat(&repo.root.join(path)));
	if !working.files.is_empty() {
		let stats = |cached: bool| -> HashMap<String, (u32, u32)> {
			let files: Vec<String> = working
				.files
				.iter()
				.filter(|f| numstat_counts(if cached { f.staged } else { f.unstaged }))
				.flat_map(|f| std::iter::once(f.path.clone()).chain(f.old_path.clone()))
				.collect();
			if files.is_empty() {
				return HashMap::default();
			}
			let mut args =
				vec!["--literal-pathspecs", "diff", "--numstat", "-z", "-M", "--no-ext-diff"];
			if cached {
				args.push("--cached");
			}
			if files.len() <= NUMSTAT_PATHSPECS {
				args.push("--");
				args.extend(files.iter().map(String::as_str));
			}
			let out = repo.git(&args).unwrap_or_else(|error| {
				tracing::warn!(
					cmd = "diff --numstat",
					error = %crate::redact(&error.to_string()),
					"cannot read the change stats"
				);
				String::new()
			});
			parse_numstat(&out)
		};
		let (staged, unstaged) = (stats(true), stats(false));
		let mut bytes = Vec::new();
		let mut budget = UntrackedBudget::READ;
		for file in &mut working.files {
			// A whole-tree diff also lists paths status counts otherwise.
			file.staged_stat = numstat_counts(file.staged)
				.then(|| staged.get(&file.path).copied())
				.flatten();
			file.unstaged_stat = if file.unstaged == Some(Change::Untracked) {
				untracked_stat(&repo.root.join(&file.path), &mut bytes, &mut budget)
			} else {
				numstat_counts(file.unstaged)
					.then(|| unstaged.get(&file.path).copied())
					.flatten()
			};
		}
	}
	Ok((working, porcelain))
}

/// Counts a new file against an empty base without spawning git per path,
/// spending one file and the bytes read from `budget`; `None` once a limit is
/// reached.
fn untracked_stat(
	path: &Path,
	bytes: &mut Vec<u8>,
	budget: &mut UntrackedBudget,
) -> Option<(u32, u32)> {
	fn additions(bytes: &[u8]) -> Option<(u32, u32)> {
		if is_binary(bytes) {
			return None;
		}
		let lines = bytes.split_inclusive(|&b| b == b'\n').count();
		Some((u32::try_from(lines).ok()?, 0))
	}

	budget.files = budget.files.checked_sub(1)?;
	let meta = fs::symlink_metadata(path).ok()?;
	if meta.file_type().is_symlink() {
		return additions(fs::read_link(path).ok()?.as_os_str().as_encoded_bytes());
	}
	let cap = budget.bytes.min(MAX_FILE_BYTES);
	if !meta.is_file() || meta.len() > cap {
		return None;
	}
	bytes.clear();
	let read = fs::File::open(path).ok()?.take(cap + 1).read_to_end(bytes);
	budget.bytes = budget.bytes.saturating_sub(bytes.len() as u64);
	read.ok()?;
	if bytes.len() as u64 > cap {
		return None;
	}
	additions(bytes)
}

/// Parses `diff --numstat -z` into `path → (added, removed)`, keyed by the
/// new path of a rename; binary files are left out.
fn parse_numstat(out: &str) -> HashMap<String, (u32, u32)> {
	let mut stats = HashMap::default();
	let mut tokens = out.split('\0');
	while let Some(token) = tokens.next() {
		let mut parts = token.splitn(3, '\t');
		let (Some(adds), Some(dels), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
			continue;
		};
		let path = if path.is_empty() {
			tokens.next();
			tokens.next().unwrap_or_default()
		} else {
			path
		};
		if let (Ok(adds), Ok(dels)) = (adds.parse(), dels.parse()) {
			stats.insert(path.to_owned(), (adds, dels));
		}
	}
	stats
}

/// The size and modification time (ns since the epoch) of the worktree
/// file at `path` (a symlink's own); `None` when it is gone.
fn worktree_stat(path: &Path) -> Option<(u64, u128)> {
	let meta = fs::symlink_metadata(path).ok()?;
	let modified = meta
		.modified()
		.ok()
		.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
		.map_or(0, |d| d.as_nanos());
	Some((meta.len(), modified))
}

/// A stamp of a change ([`WorkingFile::staged_stamp`],
/// [`WorkingFile::unstaged_stamp`]): `parts` (status fields) and the
/// worktree file's `stat`, hashed. Stable across runs: reviews keep it.
fn stamp(parts: &[&str], stat: Option<(u64, u128)>) -> u64 {
	let mut h = StableHasher::new();
	for part in parts {
		h.update(part.as_bytes());
		h.update(b"\0");
	}
	match stat {
		Some((len, modified)) => {
			h.update(&len.to_le_bytes());
			h.update(&modified.to_le_bytes());
		},
		None => h.update(b"gone"),
	}
	h.digest()
}

/// Parses `status --porcelain=v2 -z` into files sorted by path, `stat`
/// giving a path's worktree file for its unstaged change's stamp.
fn parse_status(out: &str, stat: impl Fn(&str) -> Option<(u64, u128)>) -> Working {
	let mut files = Vec::new();
	let mut tokens = out.split('\0');
	// The unstaged stamp of `path`, from the status `fields` naming its
	// index side.
	let worktree = |path: &str, fields: &[&str]| stamp(fields, stat(path));
	while let Some(entry) = tokens.next() {
		let file = match entry.as_bytes().first() {
			// 1 XY sub mH mI mW hH hI path
			Some(b'1') => ordinary(entry, 9).map(|(xy, path, f)| {
				let mut file = file(path, None, xy);
				file.staged_stamp = stamp(&[f[3], f[4], f[6], f[7]], None);
				if file.unstaged.is_some() {
					file.unstaged_stamp = worktree(path, &[f[4], f[7]]);
				}
				file
			}),
			// 2 XY sub mH mI mW hH hI Xscore path, then the original path
			Some(b'2') => ordinary(entry, 10).map(|(xy, path, f)| {
				let from = tokens.next();
				let mut file = file(path, from.map(str::to_owned), xy);
				file.staged_stamp = stamp(&[f[3], f[4], f[6], f[7], from.unwrap_or_default()], None);
				if file.unstaged.is_some() {
					file.unstaged_stamp = worktree(path, &[f[4], f[7]]);
				}
				file
			}),
			// u XY sub m1 m2 m3 mW h1 h2 h3 path
			Some(b'u') => ordinary(entry, 11).map(|(xy, path, f)| WorkingFile {
				path:           path.to_owned(),
				old_path:       None,
				staged:         Some(Change::Conflicted),
				unstaged:       Some(Change::Conflicted),
				staged_stat:    None,
				unstaged_stat:  None,
				conflict:       Conflict::from_xy(xy),
				staged_stamp:   stamp(&[f[7], f[8], f[9]], None),
				unstaged_stamp: worktree(path, &[f[7], f[8], f[9]]),
			}),
			Some(b'?') => entry.get(2..).map(|path| WorkingFile {
				path:           path.to_owned(),
				old_path:       None,
				staged:         None,
				unstaged:       Some(Change::Untracked),
				staged_stat:    None,
				unstaged_stat:  None,
				conflict:       None,
				staged_stamp:   0,
				unstaged_stamp: worktree(path, &[]),
			}),
			_ => None,
		};
		files.extend(file);
	}
	files.sort_by(|a, b| a.path.cmp(&b.path));
	Working { files }
}

/// The `XY` field, path and fields of a status entry with `fields`
/// space-separated fields (the path is last and may contain spaces).
fn ordinary(entry: &str, fields: usize) -> Option<(&[u8], &str, Vec<&str>)> {
	let parts: Vec<&str> = entry.splitn(fields, ' ').collect();
	(parts.len() == fields).then(|| (parts[1].as_bytes(), parts[fields - 1], parts))
}

/// A [`WorkingFile`] from its `XY` status letters.
fn file(path: &str, old_path: Option<String>, xy: &[u8]) -> WorkingFile {
	WorkingFile {
		path: path.to_owned(),
		old_path,
		staged: xy.first().and_then(|&c| status_change(c)),
		unstaged: xy.get(1).and_then(|&c| status_change(c)),
		staged_stat: None,
		unstaged_stat: None,
		conflict: None,
		staged_stamp: 0,
		unstaged_stamp: 0,
	}
}

/// A porcelain status letter (`.` is unchanged).
const fn status_change(letter: u8) -> Option<Change> {
	Some(match letter {
		b'M' => Change::Modified,
		b'T' => Change::TypeChanged,
		b'A' => Change::Added,
		b'D' => Change::Deleted,
		b'R' => Change::Renamed,
		b'C' => Change::Copied,
		b'U' => Change::Conflicted,
		_ => return None,
	})
}

/// Reads the first hex object id line from `git_dir/name`, if present.
fn read_oid(git_dir: &Path, name: &str) -> Option<String> {
	let text = fs::read_to_string(git_dir.join(name)).ok()?;
	let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
	((line.len() == 40 || line.len() == 64) && line.bytes().all(|b| b.is_ascii_hexdigit()))
		.then(|| line.to_owned())
}

/// The operation git is stopped in, from marker files in `git_dir`. A `git
/// am` session (`rebase-apply/applying`) is not one of these.
pub(crate) fn operation_kind(git_dir: &Path) -> Option<OperationKind> {
	let marker = |name: &str| git_dir.join(name).exists();
	if marker("rebase-merge") || (marker("rebase-apply") && !marker("rebase-apply/applying")) {
		return Some(OperationKind::Rebase);
	}
	if marker("MERGE_HEAD") {
		return Some(OperationKind::Merge);
	}
	if marker("CHERRY_PICK_HEAD") {
		return Some(OperationKind::CherryPick);
	}
	if marker("REVERT_HEAD") {
		return Some(OperationKind::Revert);
	}
	// Between two commits of a series, after a conflict was finished with a
	// plain commit, only the sequencer's list says that more are to come.
	let todo = fs::read_to_string(git_dir.join("sequencer/todo")).ok()?;
	match todo.split_whitespace().next()? {
		"pick" => Some(OperationKind::CherryPick),
		"revert" => Some(OperationKind::Revert),
		_ => None,
	}
}

/// The operation git stopped in, with the unmerged paths of `working` as its
/// conflicts.
fn operation(git_dir: &Path, working: &Working) -> Option<Operation> {
	let kind = operation_kind(git_dir)?;
	let incoming = match kind {
		OperationKind::Rebase => read_oid(git_dir, "REBASE_HEAD")
			.or_else(|| read_oid(git_dir, "rebase-merge/stopped-sha"))
			.or_else(|| read_oid(git_dir, "rebase-merge/orig-head"))
			.or_else(|| read_oid(git_dir, "rebase-apply/orig-head")),
		OperationKind::Merge => read_oid(git_dir, "MERGE_HEAD"),
		OperationKind::CherryPick => read_oid(git_dir, "CHERRY_PICK_HEAD"),
		OperationKind::Revert => read_oid(git_dir, "REVERT_HEAD"),
	};
	let conflicts = working
		.files
		.iter()
		.filter(|f| f.staged == Some(Change::Conflicted) || f.unstaged == Some(Change::Conflicted))
		.map(|f| f.path.clone())
		.collect();
	Some(Operation { kind, conflicts, incoming })
}

/// What `id` is compared against: its first parent, or the empty tree for a
/// root.
fn base_of(repo: &Repo, id: &str) -> Result<String, GitError> {
	let out = repo.git(&["rev-list", "--parents", "-n1", "--end-of-options", id])?;
	let mut ids = out.split_whitespace();
	let own = ids
		.next()
		.ok_or_else(|| GitError::Invalid(tr!("error.no-commit", id = id)))?;
	Ok(ids.next().unwrap_or_else(|| empty_tree(own)).to_owned())
}

/// Paths changed from `base` to `target`, renames detected, with line
/// counts (one `diff-tree --raw --numstat`).
fn changes(repo: &Repo, base: &str, target: &str) -> Result<Vec<FileChange>, GitError> {
	let out = repo.git(&[
		"diff-tree",
		"-r",
		"-z",
		"-M",
		"--raw",
		"--numstat",
		"--end-of-options",
		base,
		target,
	])?;
	Ok(parse_changes(&out))
}

/// Parses `diff-tree -z --raw --numstat`: raw entries (`:modes oids
/// status`, then one or two paths) followed by numstat entries (`adds\tdels\t
/// path`, or an empty path then old and new for renames).
fn parse_changes(out: &str) -> Vec<FileChange> {
	let mut files: Vec<FileChange> = Vec::new();
	let mut index: HashMap<String, usize> = HashMap::default();
	let mut tokens = out.split('\0');
	while let Some(token) = tokens.next() {
		let token = token.trim_start_matches('\n');
		if let Some(raw) = token.strip_prefix(':') {
			let stamp = stable_hash(raw.as_bytes());
			let status = raw.rsplit(' ').next().unwrap_or_default();
			let change = match status.as_bytes().first() {
				Some(b'A') => Change::Added,
				Some(b'D') => Change::Deleted,
				Some(b'R') => Change::Renamed,
				Some(b'C') => Change::Copied,
				Some(b'T') => Change::TypeChanged,
				Some(b'U') => Change::Conflicted,
				_ => Change::Modified,
			};
			let first = tokens.next().unwrap_or_default().to_owned();
			let (path, old_path) = if matches!(change, Change::Renamed | Change::Copied) {
				(tokens.next().unwrap_or_default().to_owned(), Some(first))
			} else {
				(first, None)
			};
			index.insert(path.clone(), files.len());
			files.push(FileChange { path, old_path, change, adds: 0, dels: 0, binary: false, stamp });
		} else if !token.is_empty() {
			let mut parts = token.splitn(3, '\t');
			let (adds, dels) = (parts.next().unwrap_or("-"), parts.next().unwrap_or("-"));
			let path = match parts.next().unwrap_or_default() {
				"" => {
					tokens.next();
					tokens.next().unwrap_or_default()
				},
				path => path,
			};
			if let Some(&i) = index.get(path) {
				let file = &mut files[i];
				file.binary = adds == "-";
				file.adds = adds.parse().unwrap_or(0);
				file.dels = dels.parse().unwrap_or(0);
			}
		}
	}
	files
}

/// Every path in `id`'s tree.
fn ls_tree(repo: &Repo, id: &str) -> Result<Vec<String>, GitError> {
	let out =
		repo.git(&["ls-tree", "-r", "-z", "--name-only", "--full-tree", "--end-of-options", id])?;
	Ok(out
		.split('\0')
		.filter(|p| !p.is_empty())
		.map(str::to_owned)
		.collect())
}

/// Paths listed under a merge message's `Conflicts:` section (tab-indented,
/// optionally behind `#` from older git versions).
fn parse_conflicts(message: &str) -> Vec<String> {
	let mut lines = message.lines();
	if !lines
		.by_ref()
		.any(|l| l.trim_start_matches('#').trim() == "Conflicts:")
	{
		return Vec::new();
	}
	lines
		.map_while(|l| l.strip_prefix('#').unwrap_or(l).strip_prefix('\t'))
		.map(str::trim)
		.filter(|p| !p.is_empty())
		.map(str::to_owned)
		.collect()
}

/// `(subject, body)`: the first line and the trimmed rest.
fn split_message(message: &str) -> (String, String) {
	let message = message.trim();
	match message.split_once('\n') {
		Some((subject, body)) => (subject.trim().to_owned(), body.trim().to_owned()),
		None => (message.to_owned(), String::new()),
	}
}

/// `diff-tree -p` from `base` to `target`.
fn tree_patch(repo: &Repo, base: &str, target: &str) -> Result<Vec<u8>, GitError> {
	repo.git_bytes(&["diff-tree", "-p", "-M", "--no-color", "--end-of-options", base, target], None)
}

/// `text` cut to at most `max_bytes` at a line boundary, followed by a
/// marker line when anything was cut.
fn truncate(mut text: String, max_bytes: usize) -> String {
	let total = text.len();
	if total <= max_bytes {
		return text;
	}
	let end = text.floor_char_boundary(max_bytes);
	let end = text[..end].rfind('\n').map_or(end, |i| i + 1);
	text.truncate(end);
	if !text.is_empty() && !text.ends_with('\n') {
		text.push('\n');
	}
	let _ = writeln!(text, "[… patch truncated: {} of {total} bytes left out]", total - end);
	text
}

/// Patterns routed through `filter=lfs` in a `.gitattributes` text.
fn lfs_patterns(attributes: &str) -> Vec<String> {
	attributes
		.lines()
		.map(str::trim)
		.filter(|l| !l.starts_with('#'))
		.filter_map(|l| {
			let mut tokens = l.split_whitespace();
			let pattern = tokens.next()?;
			tokens
				.any(|t| t == "filter=lfs")
				.then(|| pattern.to_owned())
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use std::{
		process::Command,
		sync::atomic::{AtomicU32, Ordering},
	};

	use super::*;
	use crate::GitConfig;

	/// Unique suffix for temp directories within this process.
	static NEXT: AtomicU32 = AtomicU32::new(0);

	/// A throwaway repository under the temp dir, removed on drop.
	struct TempRepo {
		/// The directory holding the worktree (and sibling worktrees).
		base:  PathBuf,
		/// The repository.
		repo:  Repo,
		/// Commit timestamps count up from here so `--date-order` is fixed.
		clock: AtomicU32,
	}

	impl TempRepo {
		/// `git init -b main` with an identity and signing off.
		fn new() -> Self {
			let n = NEXT.fetch_add(1, Ordering::Relaxed);
			let base = std::env::temp_dir().join(format!("git-git-read-{}-{n}", std::process::id()));
			let _ = fs::remove_dir_all(&base);
			let dir = base.join("repo dir ü");
			fs::create_dir_all(&dir).unwrap();
			git_in(&dir, &["init", "-q", "-b", "main"]);
			for (key, value) in [
				("user.name", "Tess Ter"),
				("user.email", "tess@example.com"),
				("commit.gpgsign", "false"),
				("tag.gpgsign", "false"),
				("core.autocrlf", "false"),
			] {
				git_in(&dir, &["config", key, value]);
			}
			let repo = Repo::open(&dir, GitConfig::default()).unwrap();
			Self { base, repo, clock: AtomicU32::new(0) }
		}

		/// A fresh repository with one initial commit on `main`.
		fn with_commit() -> Self {
			let t = Self::new();
			t.commit("init.txt", "init\n", "initial");
			t
		}

		/// Runs git in the worktree with a fresh fixed timestamp.
		fn git(&self, args: &[&str]) -> String {
			let t = 1_700_000_000 + 60 * self.clock.fetch_add(1, Ordering::Relaxed);
			git_env(&self.repo.root, args, &t.to_string())
		}

		/// Writes `content` to repository-relative `path`.
		fn write(&self, path: &str, content: &str) {
			let abs = self.repo.root.join(path);
			fs::create_dir_all(abs.parent().unwrap()).unwrap();
			fs::write(abs, content).unwrap();
		}

		/// Writes, stages everything and commits; returns the new id.
		fn commit(&self, path: &str, content: &str, message: &str) -> String {
			self.write(path, content);
			self.git(&["add", "-A"]);
			self.git(&["commit", "-q", "-m", message]);
			self.head()
		}

		/// The `HEAD` commit id.
		fn head(&self) -> String {
			self.git(&["rev-parse", "HEAD"]).trim().to_owned()
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.base);
		}
	}

	/// Runs git in `dir`, panicking on failure.
	fn git_in(dir: &Path, args: &[&str]) -> String {
		git_env(dir, args, "1700000000")
	}

	/// Runs git in `dir` with author and committer dates at `time`.
	fn git_env(dir: &Path, args: &[&str], time: &str) -> String {
		let date = format!("@{time} +0000");
		let out = Command::new("git")
			.arg("-C")
			.arg(dir)
			.args(args)
			.env("GIT_AUTHOR_DATE", &date)
			.env("GIT_COMMITTER_DATE", &date)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("GIT_EDITOR", "true")
			.output()
			.unwrap();
		assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
		String::from_utf8_lossy(&out.stdout).into_owned()
	}

	/// The labels at commit `id`.
	fn labels<'a>(snapshot: &'a Snapshot, id: &str) -> &'a [RefLabel] {
		&snapshot.commits.iter().find(|c| c.id == id).unwrap().refs
	}

	#[test]
	fn empty_repository_is_unborn_without_history() {
		let t = TempRepo::new();
		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.head, Head::Branch { name: "main".into(), oid: None });
		assert!(s.commits.is_empty() && s.layout.rows.is_empty() && !s.has_more);
		assert!(s.branches.is_empty() && s.tags.is_empty() && s.stashes.is_empty());
		assert!(s.worktrees.is_empty() && s.operation.is_none());
		assert_eq!(s.name, "repo dir ü");

		t.write("new.txt", "x\n");
		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.working.files.len(), 1);
		assert_eq!(s.working.files[0].unstaged, Some(Change::Untracked));
	}

	#[test]
	fn linear_history_consolidates_local_and_remote_labels() {
		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n", "first");
		let second = t.commit("a.txt", "2\n", "second: with ünïcode \x1f and\ttab");
		t.git(&["remote", "add", "origin", "https://example.com/x.git"]);
		t.git(&["config", "remote.origin.pushurl", "git@example.com:x.git"]);
		t.git(&["update-ref", "refs/remotes/origin/main", &second]);
		t.git(&["update-ref", "refs/remotes/origin/feature", &first]);
		t.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
		t.git(&["branch", "--set-upstream-to=origin/main"]);
		let third = t.commit("a.txt", "3\n", "third\n\n\nbody line\nmore");

		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.head, Head::Branch { name: "main".into(), oid: Some(third.clone()) });
		let ids: Vec<_> = s.commits.iter().map(|c| c.id.as_str()).collect();
		assert_eq!(ids, [third.as_str(), &second, &first]);
		assert_eq!(s.commits[0].summary, "body line");
		assert_eq!(s.commits[1].subject, "second: with ünïcode \x1f and\ttab");
		assert_eq!(s.commits[1].parents, std::slice::from_ref(&first));
		assert_eq!(s.commits[2].author, "Tess Ter");
		assert_eq!(s.commits.iter().map(|c| c.local).collect::<Vec<_>>(), [true, false, false]);
		assert_eq!(s.layout.rows.len(), 3);

		let main = RefLabel {
			kind:     RefKind::Branch,
			name:     "main".into(),
			local:    true,
			remotes:  Vec::new(),
			head:     true,
			checkout: false,
		};
		assert_eq!(labels(&s, &third), [main]);
		let merged = &labels(&s, &second)[0];
		assert_eq!((merged.name.as_str(), merged.local), ("main", false));
		assert_eq!(merged.remotes, ["origin"]);
		assert_eq!(labels(&s, &first)[0].name, "feature");

		t.git(&["update-ref", "refs/remotes/origin/main", &third]);
		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(labels(&s, &third).len(), 1);
		assert_eq!(labels(&s, &third)[0].remotes, ["origin"]);
		assert!(labels(&s, &third)[0].local && labels(&s, &third)[0].head);
		assert!(s.commits.iter().all(|c| !c.local));

		let names: Vec<_> = s.branches.iter().map(|b| b.name.as_str()).collect();
		assert_eq!(names, ["main", "origin/feature", "origin/main"]);
		assert!(s.branches[0].current);
		assert_eq!(s.branches[1].remote.as_deref(), Some("origin"));
		assert_eq!(s.branches[1].short(), "feature");
		assert_eq!(s.remotes.len(), 1);
		assert_eq!(s.remotes[0].url, "https://example.com/x.git");
		assert_eq!(s.remotes[0].push_url.as_deref(), Some("git@example.com:x.git"));
	}

	#[test]
	fn upstream_tracking_counts_and_gone() {
		let t = TempRepo::new();
		let base = t.commit("a.txt", "1\n", "base");
		t.git(&["remote", "add", "origin", "https://example.com/x.git"]);
		t.git(&["update-ref", "refs/remotes/origin/main", &base]);
		t.git(&["branch", "--set-upstream-to=origin/main"]);
		t.commit("a.txt", "2\n", "ahead one");
		t.commit("a.txt", "3\n", "ahead two");
		t.git(&["checkout", "-q", "-b", "side", &base]);
		let remote_only = t.commit("b.txt", "r\n", "remote only");
		t.git(&["update-ref", "refs/remotes/origin/main", &remote_only]);
		t.git(&["update-ref", "refs/remotes/origin/lost", &base]);
		t.git(&["branch", "--set-upstream-to=origin/lost"]);
		t.git(&["update-ref", "-d", "refs/remotes/origin/lost"]);

		let s = snapshot(&t.repo, 100).unwrap();
		let main = s.branches.iter().find(|b| b.name == "main").unwrap();
		assert_eq!(main.upstream.as_deref(), Some("origin/main"));
		assert_eq!((main.ahead, main.behind, main.gone), (2, 1, false));
		let side = s.branches.iter().find(|b| b.name == "side").unwrap();
		assert!(side.gone && side.current);
	}

	#[test]
	fn detached_head_gets_its_own_label() {
		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n", "first");
		t.commit("a.txt", "2\n", "second");
		t.git(&["checkout", "-q", "--detach", &first]);

		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.head, Head::Detached { oid: first.clone() });
		let refs = labels(&s, &first);
		assert_eq!(refs[0].kind, RefKind::Head);
		assert!(refs[0].head);
		assert!(s.branches.iter().all(|b| !b.current));
		assert_eq!(s.commits.len(), 2);
		assert_ne!(s.refs_sig, 0);
	}

	#[test]
	fn tags_distinguish_annotated_from_lightweight() {
		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n", "first");
		let second = t.commit("a.txt", "2\n", "second");
		t.git(&["tag", "light", &first]);
		t.git(&["tag", "-a", "v1.0", "-m", "Release one\n\nnotes", &second]);
		let tree = t.git(&["write-tree"]);
		t.git(&["tag", "treetag", tree.trim()]);

		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.tags.len(), 2, "tags on non-commits are skipped");
		assert_eq!(s.tags[0], Tag {
			name:      "light".into(),
			target:    first,
			annotated: false,
			subject:   None,
		});
		assert_eq!(s.tags[1].target, second);
		assert!(s.tags[1].annotated);
		assert_eq!(s.tags[1].subject.as_deref(), Some("Release one"));
		assert!(
			labels(&s, &second)
				.iter()
				.any(|l| l.kind == RefKind::Tag && l.name == "v1.0")
		);
	}

	#[test]
	fn tag_only_history_is_walked() {
		let t = TempRepo::new();
		t.commit("a.txt", "1\n", "first");
		t.git(&["checkout", "-q", "--orphan", "other"]);
		let orphan = t.commit("b.txt", "1\n", "orphan");
		t.git(&["tag", "keep", &orphan]);
		t.git(&["checkout", "-q", "main"]);
		t.git(&["branch", "-D", "other"]);

		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.commits.len(), 2);
		assert!(s.commits.iter().all(|c| c.local), "no remotes: everything is local");
	}

	#[test]
	fn stash_is_listed_but_not_walked() {
		let t = TempRepo::new();
		let base = t.commit("a.txt", "1\n", "first");
		t.write("a.txt", "dirty\n");
		t.git(&["stash", "push", "-q", "-m", "keep this"]);
		t.write("a.txt", "dirty again\n");
		t.git(&["stash", "push", "-q", "-m", "newer"]);

		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.stashes.len(), 2);
		assert_eq!(s.stashes[0].index, 0);
		assert!(s.stashes[0].message.contains("newer"));
		assert!(s.stashes[1].message.contains("keep this"));
		assert_eq!(s.stashes[1].base, base);
		assert!(s.stashes[0].time > 0);
		assert_eq!(s.commits.len(), 1);
		assert_eq!(s.commits[0].id, base);
		assert!(!s.working.is_dirty());
	}

	#[test]
	fn git_patch_path_filters_commits_and_keeps_literal_untracked_names() {
		let t = TempRepo::new();
		let name = "[literal]\nfile.txt";
		t.write("other.txt", "other\n");
		let id = t.commit(name, "first\n", "base");
		let committed = patch_path(&t.repo, &Scope::Commit(id), Some(name), usize::MAX).unwrap();
		assert!(committed.contains("+first"));
		assert!(!committed.contains("other.txt"));
		t.write(name, "second\n");
		let changed = patch_path(&t.repo, &Scope::Unstaged, Some(name), usize::MAX).unwrap();
		assert!(changed.contains("-first") && changed.contains("+second"));
		t.write("new [file].txt", "untracked\n");
		let untracked =
			patch_path(&t.repo, &Scope::Unstaged, Some("new [file].txt"), usize::MAX).unwrap();
		assert!(untracked.contains("+untracked"));
		let empty = patch_path(&t.repo, &Scope::Staged, Some(name), usize::MAX).unwrap();
		assert!(empty.is_empty());
	}

	#[test]
	fn has_more_is_set_at_the_limit() {
		let t = TempRepo::new();
		for i in 0..5 {
			t.commit("a.txt", &format!("{i}\n"), &format!("c{i}"));
		}
		let s = snapshot(&t.repo, 3).unwrap();
		assert_eq!((s.commits.len(), s.has_more, s.limit), (3, true, 3));
		assert_eq!(s.commits[0].subject, "c4");
		assert_eq!(s.layout.rows.len(), 3);
		let s = snapshot(&t.repo, 5).unwrap();
		assert_eq!((s.commits.len(), s.has_more), (5, false));
	}

	#[test]
	fn linked_worktrees_report_changes_and_label_their_head() {
		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n", "first");
		t.commit("a.txt", "2\n", "second");
		let wt = t.base.join("linked wt");
		t.git(&["worktree", "add", "-q", "-b", "wtb", wt.to_str().unwrap(), &first]);
		fs::write(wt.join("a.txt"), "changed\n").unwrap();
		fs::write(wt.join("new.txt"), "new\n").unwrap();

		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.worktrees.len(), 1);
		let w = &s.worktrees[0];
		assert_eq!((w.name.as_str(), w.branch.as_deref()), ("linked wt", Some("wtb")));
		assert_eq!((w.head.as_deref(), w.changes, w.locked), (Some(first.as_str()), 2, false));
		assert!(
			labels(&s, &first)
				.iter()
				.any(|l| l.kind == RefKind::Worktree)
		);

		let linked = Repo::open(&wt, GitConfig::default()).unwrap();
		let s = snapshot(&linked, 100).unwrap();
		assert_eq!(s.head.branch(), Some("wtb"));
		assert_eq!(s.worktrees.len(), 1, "the main worktree, not this one");
		assert_eq!(s.worktrees[0].branch.as_deref(), Some("main"));
		assert_eq!(s.working.files.len(), 2);
	}

	#[test]
	fn worktrees_sharing_a_directory_name_are_named_by_their_parents() {
		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n", "first");
		for (parent, branch) in [("tree", "b1"), ("weft", "b2"), ("solo", "b3")] {
			let name = if parent == "solo" { "other" } else { "wt" };
			let wt = t.base.join(parent).join(name);
			t.git(&["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap(), &first]);
		}
		let s = snapshot(&t.repo, 100).unwrap();
		let mut names: Vec<&str> = s.worktrees.iter().map(|w| w.name.as_str()).collect();
		names.sort_unstable();
		assert_eq!(names, ["other", "tree/wt", "weft/wt"]);
	}

	#[test]
	fn changes_are_counted_even_past_sixteen_linked_worktrees() {
		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n", "first");
		for i in 0..17 {
			let wt = t.base.join(format!("wt{i}"));
			t.git(&["worktree", "add", "-q", "-b", &format!("b{i}"), wt.to_str().unwrap(), &first]);
			fs::write(wt.join("a.txt"), "changed\n").unwrap();
		}
		let s = snapshot(&t.repo, 100).unwrap();
		assert_eq!(s.worktrees.len(), 17);
		assert!(s.worktrees.iter().all(|w| w.changes == 1));
	}

	#[cfg(unix)]
	#[test]
	fn an_ovnfs_checkout_is_a_worktree_with_its_commits_not_a_remote() {
		use crate::ovnfs::fixture::{Fixture, commit, git};

		let f = Fixture::new("snapshot");
		let first = git(&f.repo.root, &["rev-parse", "HEAD"]).trim().to_owned();
		// `main` is pushed.
		git(&f.repo.root, &["remote", "add", "origin", "https://example.com/origin.git"]);
		git(&f.repo.root, &["update-ref", "refs/remotes/origin/main", &first]);
		let path = f.checkout("agent");
		let made = commit(&path, "b.txt", "two\n");
		fs::write(path.join("b.txt"), "edited\n").unwrap();
		f.set_changed("agent", &["b.txt"]);

		let s = graph_in(&f.repo, 100, &RefVisibility::default(), &mut f.checkouts())
			.unwrap()
			.finish()
			.unwrap();
		let remotes: Vec<&str> = s.remotes.iter().map(|r| r.name.as_str()).collect();
		assert_eq!(remotes, ["origin"]);
		let branches: Vec<&str> = s.branches.iter().map(|b| b.name.as_str()).collect();
		assert_eq!(branches, ["main", "origin/main"]);
		assert_eq!(s.worktrees.len(), 1);
		let w = &s.worktrees[0];
		assert_eq!((w.kind, w.name.as_str(), w.changes), (WorktreeKind::Checkout, "agent", 1));
		assert_eq!((w.head.as_deref(), w.branch.as_deref()), (Some(made.as_str()), Some("main")));
		// The checkout's commit is in the graph under the checkout's name,
		// and pushed nowhere although a tracking ref now points at it.
		let commit = s.commits.iter().find(|c| c.id == made).unwrap();
		assert!(commit.local);
		assert!(
			commit
				.refs
				.iter()
				.any(|l| l.kind == RefKind::Worktree && l.checkout && l.name == "agent")
		);
		assert!(!s.commits.iter().find(|c| c.id == first).unwrap().local);
	}

	#[cfg(unix)]
	#[test]
	fn fetching_a_checkouts_commit_leaves_the_snapshot_current() {
		use crate::ovnfs::fixture::{Fixture, commit};

		let f = Fixture::new("signature");
		let path = f.checkout("agent");
		commit(&path, "b.txt", "two\n");
		// The snapshot fetches the commit, moving a tracking ref: its digest
		// is of the refs after, or every refresh would read it all again.
		let s = graph_in(&f.repo, 10, &RefVisibility::default(), &mut f.checkouts())
			.unwrap()
			.finish()
			.unwrap();
		assert_eq!(refs_signature(&f.repo).unwrap(), s.refs_sig);
	}

	#[test]
	fn status_reports_every_kind_of_change() {
		let t = TempRepo::new();
		t.write("staged.txt", "1\n");
		t.write("unstaged.txt", "1\n");
		t.write("old name.txt", "rename me\nwith enough\ncontent\n");
		t.commit("both.txt", "1\n", "base");
		t.write("staged.txt", "2\n");
		t.git(&["add", "staged.txt"]);
		t.write("unstaged.txt", "2\n");
		t.git(&["mv", "old name.txt", "new näme.txt"]);
		t.write("both.txt", "2\n");
		t.git(&["add", "both.txt"]);
		t.write("both.txt", "3\n");
		t.write("dir with space/untracked.txt", "first\r\n\nlast");
		t.write("binary.bin", "not\0text\n");
		t.write("empty.txt", "");
		fs::File::create(t.repo.root.join("large.txt"))
			.unwrap()
			.set_len(MAX_FILE_BYTES + 1)
			.unwrap();

		let (working, operation) = status(&t.repo).unwrap();
		assert!(operation.is_none());
		let find = |p: &str| working.files.iter().find(|f| f.path == p).unwrap();
		assert_eq!(find("staged.txt").staged, Some(Change::Modified));
		assert_eq!(find("staged.txt").unstaged, None);
		assert_eq!(find("unstaged.txt").unstaged, Some(Change::Modified));
		assert_eq!(find("unstaged.txt").staged, None);
		let renamed = find("new näme.txt");
		assert_eq!(renamed.staged, Some(Change::Renamed));
		assert_eq!(renamed.old_path.as_deref(), Some("old name.txt"));
		assert_eq!(find("both.txt").staged, Some(Change::Modified));
		assert_eq!(find("both.txt").unstaged, Some(Change::Modified));
		let untracked = find("dir with space/untracked.txt");
		assert_eq!(untracked.unstaged, Some(Change::Untracked));
		assert_eq!(untracked.unstaged_stat, Some((3, 0)));
		assert_eq!(find("binary.bin").unstaged_stat, None);
		assert_eq!(find("empty.txt").unstaged_stat, Some((0, 0)));
		assert_eq!(find("large.txt").unstaged_stat, None);
		assert_eq!(find("staged.txt").staged_stat, Some((1, 1)));
		assert_eq!(find("staged.txt").unstaged_stat, None);
		assert_eq!(find("both.txt").staged_stat, Some((1, 1)));
		assert_eq!(find("both.txt").unstaged_stat, Some((1, 1)));
		assert_eq!(renamed.staged_stat, Some((0, 0)));
		let paths: Vec<_> = working.files.iter().map(|f| f.path.as_str()).collect();
		let mut sorted = paths.clone();
		sorted.sort_unstable();
		assert_eq!(paths, sorted);
		assert_eq!(paths.len(), 8);
	}

	#[test]
	fn merge_conflict_is_an_operation_with_conflicts() {
		let t = TempRepo::new();
		t.commit("c.txt", "base\n", "base");
		t.git(&["checkout", "-q", "-b", "feature"]);
		let theirs = t.commit("c.txt", "theirs\n", "theirs");
		t.git(&["checkout", "-q", "main"]);
		let ours = t.commit("c.txt", "ours\n", "ours");
		let out = Command::new("git")
			.arg("-C")
			.arg(&t.repo.root)
			.args(["merge", "--no-edit", "feature"])
			.output()
			.unwrap();
		assert!(!out.status.success());

		let (working, operation) = status(&t.repo).unwrap();
		let file = &working.files[0];
		assert_eq!(
			(file.staged, file.unstaged),
			(Some(Change::Conflicted), Some(Change::Conflicted))
		);
		let operation = operation.unwrap();
		assert_eq!(operation.kind, OperationKind::Merge);
		assert_eq!(operation.conflicts, ["c.txt"]);
		assert_eq!(operation.incoming.as_deref(), Some(theirs.as_str()));

		let snap = snapshot(&t.repo, 10).unwrap();
		assert_eq!(snap.operation, Some(operation));
		assert_eq!(snap.wip_node_type(), Some(graph::WipNodeType::MergeConflict));
		assert_eq!(snap.wip_parents(), vec![ours.as_str(), theirs.as_str()]);

		t.git(&["merge", "--abort"]);
		assert!(status(&t.repo).unwrap().1.is_none());
	}

	#[test]
	fn cherry_pick_and_revert_are_detected() {
		let t = TempRepo::new();
		t.commit("c.txt", "base\n", "base");
		t.git(&["checkout", "-q", "-b", "feature"]);
		let pick = t.commit("c.txt", "theirs\n", "theirs");
		t.git(&["checkout", "-q", "main"]);
		let ours = t.commit("c.txt", "ours\n", "ours");
		let failed = |args: &[&str]| {
			let out = Command::new("git")
				.arg("-C")
				.arg(&t.repo.root)
				.args(args)
				.output()
				.unwrap();
			assert!(!out.status.success());
		};
		failed(&["cherry-pick", &pick]);
		let cp = status(&t.repo).unwrap().1.unwrap();
		assert_eq!(cp.kind, OperationKind::CherryPick);
		assert_eq!(cp.incoming.as_deref(), Some(pick.as_str()));
		t.git(&["cherry-pick", "--abort"]);
		t.commit("c.txt", "later\n", "later");
		failed(&["revert", "--no-edit", &ours]);
		let rev = status(&t.repo).unwrap().1.unwrap();
		assert_eq!(rev.kind, OperationKind::Revert);
		assert_eq!(rev.incoming.as_deref(), Some(ours.as_str()));
	}

	#[test]
	fn a_stopped_rebase_is_an_operation_whatever_its_steps() {
		let t = TempRepo::new();
		t.commit("c.txt", "base\n", "base");
		t.git(&["checkout", "-q", "-b", "feature"]);
		let feature_tip = t.commit("c.txt", "feature\n", "feature");
		t.git(&["checkout", "-q", "main"]);
		let main_tip = t.commit("c.txt", "main\n", "main");
		t.git(&["checkout", "-q", "feature"]);
		let out = Command::new("git")
			.arg("-C")
			.arg(&t.repo.root)
			.args(["rebase", "main"])
			.output()
			.unwrap();
		assert!(!out.status.success());

		let snap = snapshot(&t.repo, 10).unwrap();
		let op = snap.operation.as_ref().unwrap();
		assert_eq!(op.kind, OperationKind::Rebase);
		assert_eq!(op.incoming.as_deref(), Some(feature_tip.as_str()));
		assert_eq!(snap.wip_node_type(), Some(graph::WipNodeType::MergeConflict));
		assert_eq!(snap.wip_parents(), vec![main_tip.as_str(), feature_tip.as_str()]);

		let git_dir = t.repo.git_dir().unwrap();
		fs::write(git_dir.join("rebase-merge/git-rebase-todo"), "fixup deadbeef msg\n").unwrap();
		let snap = snapshot(&t.repo, 10).unwrap();
		assert_eq!(snap.operation.as_ref().unwrap().kind, OperationKind::Rebase);
		assert_eq!(snap.wip_node_type(), Some(graph::WipNodeType::MergeConflict));

		t.git(&["rebase", "--abort"]);
		assert!(status(&t.repo).unwrap().1.is_none());

		// The apply backend's `rebase-apply/` (without `applying`) is one too.
		let apply_dir = git_dir.join("rebase-apply");
		fs::create_dir_all(&apply_dir).unwrap();
		fs::write(apply_dir.join("orig-head"), format!("{feature_tip}\n")).unwrap();
		let snap = snapshot(&t.repo, 10).unwrap();
		let op = snap.operation.as_ref().unwrap();
		assert_eq!(op.kind, OperationKind::Rebase);
		assert_eq!(op.incoming.as_deref(), Some(feature_tip.as_str()));
		assert_eq!(snap.wip_node_type(), Some(graph::WipNodeType::WorkDirChanges));

		// `rebase-apply/applying` is a `git am` session, not a rebase operation.
		fs::write(apply_dir.join("applying"), "").unwrap();
		assert!(status(&t.repo).unwrap().1.is_none());
		fs::remove_dir_all(&apply_dir).unwrap();
	}

	#[test]
	fn commit_detail_of_a_root_commit_and_a_rename() {
		let t = TempRepo::new();
		t.write("bin.dat", "a\0b");
		let root = t.commit("a.txt", "one\ntwo\n", "root subject\n\nroot body\n");
		let d = commit_detail(&t.repo, &root, true).unwrap();
		assert_eq!((d.subject.as_str(), d.body.as_str()), ("root subject", "root body"));
		assert!(d.parents.is_empty());
		assert_eq!((d.author.as_str(), d.committer.as_str()), ("Tess Ter", "Tess Ter"));
		assert!(d.time > 0 && d.commit_time == d.time);
		let a = d.files.iter().find(|f| f.path == "a.txt").unwrap();
		assert_eq!((a.change, a.adds, a.dels, a.binary), (Change::Added, 2, 0, false));
		let bin = d.files.iter().find(|f| f.path == "bin.dat").unwrap();
		assert!(bin.binary);
		assert_eq!(d.tree.as_deref(), Some(&["a.txt".to_owned(), "bin.dat".to_owned()][..]));

		fs::create_dir_all(t.repo.root.join("b dir")).unwrap();
		t.git(&["mv", "a.txt", "b dir/b ü.txt"]);
		t.write("b dir/b ü.txt", "one\ntwo\nthree\n");
		t.git(&["add", "-A"]);
		t.git(&["commit", "-q", "-m", "move"]);
		let short = &t.head()[..8];
		let d = commit_detail(&t.repo, short, false).unwrap();
		assert_eq!(d.id, t.head());
		assert_eq!(d.parents, [root]);
		assert!(d.tree.is_none());
		assert_eq!(d.files.len(), 1);
		let f = &d.files[0];
		assert_eq!((f.path.as_str(), f.old_path.as_deref()), ("b dir/b ü.txt", Some("a.txt")));
		assert_eq!((f.change, f.adds, f.dels), (Change::Renamed, 1, 0));

		assert!(commit_detail(&t.repo, "no-such-rev", false).is_err());
	}

	#[test]
	fn commit_detail_of_a_merge_diffs_the_first_parent() {
		let t = TempRepo::new();
		t.commit("a.txt", "1\n", "base");
		t.git(&["checkout", "-q", "-b", "side"]);
		t.commit("side.txt", "s\n", "side");
		t.git(&["checkout", "-q", "main"]);
		t.commit("main.txt", "m\n", "main");
		t.git(&["merge", "-q", "--no-edit", "side"]);
		let d = commit_detail(&t.repo, &t.head(), false).unwrap();
		assert_eq!(d.parents.len(), 2);
		let paths: Vec<_> = d.files.iter().map(|f| f.path.as_str()).collect();
		assert_eq!(paths, ["side.txt"]);
	}

	#[test]
	fn range_detail_combines_the_selection() {
		let t = TempRepo::new();
		let root = t.commit("a.txt", "1\n", "one");
		let middle = t.commit("b.txt", "1\n", "two");
		let newest = t.commit("a.txt", "1\n2\n", "three");

		let r = range_detail(&t.repo, &root, &newest).unwrap();
		let paths: Vec<_> = r
			.files
			.iter()
			.map(|f| (f.path.as_str(), f.change))
			.collect();
		assert_eq!(paths, [("a.txt", Change::Added), ("b.txt", Change::Added)]);
		assert_eq!((r.oldest.as_str(), r.newest.as_str()), (root.as_str(), newest.as_str()));

		let r = range_detail(&t.repo, &middle, &newest).unwrap();
		let paths: Vec<_> = r
			.files
			.iter()
			.map(|f| (f.path.as_str(), f.change))
			.collect();
		assert_eq!(paths, [("a.txt", Change::Modified), ("b.txt", Change::Added)]);
	}

	#[test]
	fn a_branch_is_reviewed_from_where_it_forked() {
		let t = TempRepo::new();
		t.commit("a.txt", "1\n", "base");
		t.git(&["checkout", "-q", "-b", "feature"]);
		t.commit("f.txt", "1\n", "feature work");
		t.git(&["checkout", "-q", "main"]);
		t.commit("m.txt", "1\n", "main moves on");
		t.git(&["checkout", "-q", "feature"]);
		// Main merged into the branch: its changes are not the branch's.
		t.git(&["merge", "-q", "--no-edit", "main"]);
		let tip = t.commit("f.txt", "1\n2\n", "more work");

		let branch = |tip: &str| ReviewSource::Branch { tip: tip.to_owned(), base: None };
		let r = review_detail(&t.repo, branch("feature")).unwrap();
		let paths: Vec<_> = r.files.iter().map(|f| f.path.as_str()).collect();
		assert_eq!(paths, ["f.txt"]);
		assert_eq!(r.base.as_deref(), Some("main"));
		assert_eq!(r.commits, 3);
		assert!(matches!(&r.scope, Scope::Compare { tip: at, .. } if *at == tip));
		// Main has no other branch to be compared with here.
		assert!(review_detail(&t.repo, branch("main")).is_err());
	}

	#[test]
	fn file_history_follows_renames() {
		let t = TempRepo::new();
		let content = "line one\nline two\nline three\nline four\n";
		let created = t.commit("old.txt", content, "create");
		t.commit("other.txt", "x\n", "unrelated");
		t.git(&["mv", "old.txt", "new.txt"]);
		t.git(&["commit", "-q", "-m", "rename"]);
		let renamed = t.head();
		let edited = t.commit("new.txt", &format!("{content}line five\n"), "edit");

		let history = file_history_detail(&t.repo, "new.txt", 10).unwrap();
		let ids: Vec<_> = history.commits.iter().map(|c| c.id.as_str()).collect();
		assert_eq!(ids, [edited.as_str(), &renamed, &created]);
		assert_eq!(history.changes, [
			Some(Change::Modified),
			Some(Change::Renamed),
			Some(Change::Added),
		]);
		assert_eq!(history.paths, [
			(String::from("new.txt"), None),
			(String::from("new.txt"), Some(String::from("old.txt"))),
			(String::from("old.txt"), None),
		]);
		assert!(!history.has_more);
		assert!(history.commits.iter().all(|c| c.refs.is_empty() && c.local));

		let paged = file_history_detail(&t.repo, "new.txt", 1).unwrap();
		assert_eq!(paged.commits.len(), 1);
		assert_eq!(paged.changes, [Some(Change::Modified)]);
		assert_eq!(paged.paths, [(String::from("new.txt"), None)]);
		assert!(paged.has_more);
		assert_eq!(file_history(&t.repo, "new.txt", 1).unwrap().len(), 1);
		assert!(
			file_history(&TempRepo::new().repo, "x", 10)
				.unwrap()
				.is_empty()
		);
	}

	#[test]
	fn refs_signature_tracks_refs_not_the_worktree() {
		let t = TempRepo::new();
		t.commit("a.txt", "1\n", "one");
		let before = refs_signature(&t.repo).unwrap();
		assert_eq!(snapshot(&t.repo, 10).unwrap().refs_sig, before);

		t.write("a.txt", "edited\n");
		t.write("new.txt", "new\n");
		t.git(&["add", "new.txt"]);
		assert_eq!(refs_signature(&t.repo).unwrap(), before);

		t.git(&["commit", "-q", "-m", "two"]);
		let after = refs_signature(&t.repo).unwrap();
		assert_ne!(after, before);
		assert_eq!(snapshot(&t.repo, 10).unwrap().refs_sig, after);

		t.git(&["checkout", "-q", "--detach"]);
		assert_ne!(refs_signature(&t.repo).unwrap(), after);
		t.git(&["checkout", "-q", "main"]);
		assert_eq!(refs_signature(&t.repo).unwrap(), after);

		t.git(&["stash", "push", "-q"]);
		t.write("a.txt", "again\n");
		t.git(&["stash", "push", "-q"]);
		let two = refs_signature(&t.repo).unwrap();
		t.git(&["stash", "drop", "-q", "stash@{1}"]);
		assert_ne!(refs_signature(&t.repo).unwrap(), two, "dropping an older stash counts");
	}

	#[test]
	fn refs_signature_tracks_upstreams() {
		let t = TempRepo::new();
		t.commit("a.txt", "1\n", "one");
		t.git(&["branch", "other"]);
		let before = refs_signature(&t.repo).unwrap();

		t.git(&["branch", "-q", "-u", "other"]);
		let tracking = refs_signature(&t.repo).unwrap();
		assert_ne!(tracking, before);
		assert_eq!(snapshot(&t.repo, 10).unwrap().refs_sig, tracking);

		t.git(&["branch", "-q", "--unset-upstream"]);
		assert_eq!(refs_signature(&t.repo).unwrap(), before);
	}

	#[test]
	fn patch_covers_each_scope_and_truncates() {
		let t = TempRepo::new();
		let root = t.commit("a.txt", "one\n", "one");
		let second = t.commit("a.txt", "one\ntwo\n", "two");
		t.write("a.txt", "one\ntwo\nthree\n");
		t.write("b.txt", "staged\n");
		t.git(&["add", "b.txt"]);

		let commit = patch(&t.repo, &Scope::Commit(root.clone()), 10_000).unwrap();
		assert!(commit.contains("new file mode") && commit.contains("+one"));
		let range = Scope::Range { oldest: root, newest: second.clone() };
		assert!(patch(&t.repo, &range, 10_000).unwrap().contains("+two"));
		assert!(
			patch(&t.repo, &Scope::Commit(second), 10_000)
				.unwrap()
				.contains("+two")
		);
		let staged = patch(&t.repo, &Scope::Staged, 10_000).unwrap();
		assert!(staged.contains("+staged") && !staged.contains("+three"));
		let unstaged = patch(&t.repo, &Scope::Unstaged, 10_000).unwrap();
		assert!(unstaged.contains("+three") && !unstaged.contains("+staged"));

		let cut = patch(&t.repo, &Scope::Unstaged, 40).unwrap();
		let (kept, marker) = cut.trim_end().rsplit_once('\n').unwrap();
		assert!(kept.len() < 40 && unstaged.starts_with(kept));
		assert!(marker.starts_with("[… patch truncated"));
	}

	#[test]
	fn truncate_respects_char_boundaries() {
		assert_eq!(truncate("short\n".into(), 100), "short\n");
		let cut = truncate("ééééé".into(), 3);
		assert!(cut.starts_with("é\n[… patch truncated: 8 of 10 bytes"));
	}

	#[test]
	fn repo_prefs_reads_lfs_and_sparse_checkout() {
		let t = TempRepo::new();
		t.commit("dir/a.txt", "1\n", "one");
		let prefs = repo_prefs(&t.repo).unwrap();
		assert!(prefs.lfs_patterns.is_empty() && prefs.sparse.is_none());

		t.write(".gitattributes", "# lfs\n*.psd filter=lfs diff=lfs merge=lfs -text\n*.txt text\n");
		t.git(&["config", "filter.lfs.clean", "git-lfs clean -- %f"]);
		t.git(&["sparse-checkout", "set", "dir"]);
		let prefs = repo_prefs(&t.repo).unwrap();
		assert_eq!(prefs.lfs_patterns, ["*.psd"]);
		assert!(prefs.lfs_installed);
		assert_eq!(prefs.sparse.as_deref(), Some("dir"));
	}

	#[test]
	fn head_message_splits_subject_and_body() {
		let t = TempRepo::new();
		t.commit("a.txt", "1\n", "Subject line\n\nBody one\nBody two\n");
		assert_eq!(
			head_message(&t.repo).unwrap(),
			("Subject line".to_owned(), "Body one\nBody two".to_owned()),
		);
	}

	#[test]
	fn unmerged_status_entries_map_to_their_conflict() {
		let z = "0".repeat(40);
		let entry = |xy: &str, path: &str| {
			format!("u {xy} N... 100644 100644 100644 100644 {z} {z} {z} {path}")
		};
		let pairs = [
			("DD", Conflict::BothDeleted),
			("AU", Conflict::AddedByUs),
			("UD", Conflict::DeletedByThem),
			("UA", Conflict::AddedByThem),
			("DU", Conflict::DeletedByUs),
			("AA", Conflict::BothAdded),
			("UU", Conflict::BothModified),
		];
		let mut out: Vec<String> = pairs
			.iter()
			.map(|(xy, _)| entry(xy, &format!("{xy} file")))
			.collect();
		out.push(format!("1 .M N... 100644 100644 100644 {z} {z} plain"));
		let working = parse_status(&out.join("\0"), |_| None);
		for (xy, conflict) in pairs {
			let f = working
				.files
				.iter()
				.find(|f| f.path == format!("{xy} file"))
				.unwrap();
			assert_eq!(f.conflict, Some(conflict), "{xy}");
			assert_eq!((f.staged, f.unstaged), (Some(Change::Conflicted), Some(Change::Conflicted)));
		}
		let plain = working.files.iter().find(|f| f.path == "plain").unwrap();
		assert_eq!((plain.conflict, plain.unstaged), (None, Some(Change::Modified)));
		// Ordinary pairs are not conflicts.
		for xy in ["MM", "A.", ".D", "R.", "??"] {
			assert_eq!(Conflict::from_xy(xy.as_bytes()), None, "{xy}");
		}
	}

	#[test]
	fn stamps_change_with_the_change_they_stamp() {
		let (head, a, b) = ("0".repeat(40), "a".repeat(40), "b".repeat(40));
		let stamps = |index: &str, stat: Option<(u64, u128)>| {
			let entry = format!("1 MM N... 100644 100644 100644 {head} {index} f");
			let working = parse_status(&entry, |_| stat);
			(working.files[0].staged_stamp, working.files[0].unstaged_stamp)
		};
		let (staged, unstaged) = stamps(&a, Some((3, 10)));
		// The worktree file was written again: only the unstaged change may
		// have changed.
		let (staged2, unstaged2) = stamps(&a, Some((3, 11)));
		assert_eq!(staged, staged2);
		assert_ne!(unstaged, unstaged2);
		// Staged again: both did.
		let (staged3, unstaged3) = stamps(&b, Some((3, 10)));
		assert_ne!(staged, staged3);
		assert_ne!(unstaged, unstaged3);
		assert_eq!(stamps(&a, Some((3, 10))), (staged, unstaged), "stable across reads");
	}

	#[test]
	fn merge_message_conflicts_are_parsed() {
		let message = "Merge branch 'x'\n\nConflicts:\n\ta.txt\n\tdir/b c.txt\n\nmore\n";
		assert_eq!(parse_conflicts(message), ["a.txt", "dir/b c.txt"]);
		let commented = "Merge\n\n# Conflicts:\n#\ta.txt\n";
		assert_eq!(parse_conflicts(commented), ["a.txt"]);
		assert!(parse_conflicts("Merge\n\nno section").is_empty());
	}

	#[test]
	fn submodule_status_lines_parse() {
		let oid = "1".repeat(40);
		let out =
			format!(" {oid} lib/a (v1.0)\n-{oid} lib/b c\n+{oid} lib/d (heads/main)\nU{oid} lib/e\n");
		let subs = parse_submodules(&out);
		let got: Vec<_> = subs
			.iter()
			.map(|s| (s.path.as_str(), s.state, s.describe.as_deref()))
			.collect();
		assert_eq!(got, [
			("lib/a", SubmoduleState::Current, Some("v1.0")),
			("lib/b c", SubmoduleState::Uninitialized, None),
			("lib/d", SubmoduleState::Modified, Some("heads/main")),
			("lib/e", SubmoduleState::Conflicted, None),
		]);
	}

	#[test]
	fn submodule_porcelain_sets_dirty_and_added_flags() {
		use crate::refs::SubmoduleStatus;

		let oid = "1".repeat(40);
		let status_out = format!(
			" {oid} lib/clean\n {oid} lib/dirty-tracked\n {oid} lib/dirty-untracked\n+{oid} \
			 lib/out-of-sync\n {oid} lib/added-init\n-{oid} lib/added-uninit\n"
		);
		let mut subs = parse_submodules(&status_out);
		let porcelain = [
			format!("1 .M S.M. 160000 160000 160000 {oid} {oid} lib/dirty-tracked"),
			format!("1 .M S..U 160000 160000 160000 {oid} {oid} lib/dirty-untracked"),
			format!("1 .M SC.. 160000 160000 160000 {oid} {oid} lib/out-of-sync"),
			format!("1 A. S... 000000 160000 160000 {} {oid} lib/added-init", "0".repeat(40)),
			format!("1 A. S... 000000 160000 160000 {} {oid} lib/added-uninit", "0".repeat(40)),
		]
		.join("\0");
		apply_submodule_status(&mut subs, &porcelain);
		let got: Vec<_> = subs
			.iter()
			.map(|s| (s.path.as_str(), s.dirty, s.added, s.detailed_status()))
			.collect();
		assert_eq!(got, [
			("lib/clean", false, false, SubmoduleStatus::InSync),
			("lib/dirty-tracked", true, false, SubmoduleStatus::Dirty),
			("lib/dirty-untracked", true, false, SubmoduleStatus::Dirty),
			("lib/out-of-sync", false, false, SubmoduleStatus::OutOfSync),
			("lib/added-init", false, true, SubmoduleStatus::AddedInitialized),
			("lib/added-uninit", false, true, SubmoduleStatus::AddedUninitialized),
		]);
	}

	#[test]
	fn quoted_paths_unquote() {
		assert_eq!(unquote("/plain path"), "/plain path");
		assert_eq!(unquote(r#""/a\tb\"c\303\274""#), "/a\tb\"cü");
	}

	#[test]
	fn label_merges_many_branches_on_one_commit_and_skips_unloaded_commits() {
		const N: usize = 2_000;
		let commit = |id: &str| Commit {
			id:         id.to_owned(),
			subject:    String::new(),
			summary:    String::new(),
			author:     String::new(),
			email:      String::new(),
			time:       0,
			parents:    Vec::new(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		};
		let (a, b, off) = ("a".repeat(40), "b".repeat(40), "f".repeat(40));
		let mut commits = vec![commit(&a), commit(&b)];
		let branch = |name: String, remote: Option<&str>, target: &str, current| Branch {
			name,
			remote: remote.map(str::to_owned),
			target: target.to_owned(),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone: false,
			current,
		};
		// As `classify` orders them: locals, then remote branches.
		let mut branches: Vec<Branch> = (0..N)
			.step_by(2)
			.map(|i| branch(format!("n{i}"), None, &a, i == 2))
			.collect();
		for remote in ["origin", "upstream"] {
			branches.extend((0..N).map(|i| branch(format!("{remote}/n{i}"), Some(remote), &a, false)));
			branches.push(branch(format!("{remote}/n1"), Some(remote), &b, false));
			branches.push(branch(format!("{remote}/gone"), Some(remote), &off, false));
		}
		let tag = |name: &str, target: &str| Tag {
			name:      name.to_owned(),
			target:    target.to_owned(),
			annotated: false,
			subject:   None,
		};
		let tags = [tag("v2", &a), tag("v1", &a), tag("old", &off)];
		let worktree = Worktree {
			name:          "wt".into(),
			path:          "/wt".into(),
			branch:        None,
			head:          Some(a.clone()),
			changes:       0,
			diff_counts:   DiffCounts::default(),
			locked:        false,
			locked_reason: None,
			prunable:      false,
			kind:          WorktreeKind::Checkout,
		};
		let branch_refs: Vec<&Branch> = branches.iter().collect();
		let tag_refs: Vec<&Tag> = tags.iter().collect();
		let worktree_refs = [&worktree];
		label(
			&mut commits,
			true,
			&Head::Detached { oid: a.clone() },
			&branch_refs,
			&tag_refs,
			&worktree_refs,
			None,
		);

		let new = |kind, name: &str, local, remotes: &[&str], head| RefLabel {
			kind,
			name: name.to_owned(),
			local,
			remotes: remotes.iter().map(|r| (*r).to_owned()).collect(),
			head,
			checkout: false,
		};
		let both = ["origin", "upstream"];
		let mut expected = vec![
			new(RefKind::Head, "HEAD", false, &[], true),
			new(RefKind::Branch, "n2", true, &both, true),
		];
		expected.extend(
			(0..N)
				.step_by(2)
				.filter(|&i| i != 2)
				.map(|i| new(RefKind::Branch, &format!("n{i}"), true, &both, false)),
		);
		expected.extend(
			(1..N)
				.step_by(2)
				.map(|i| new(RefKind::Branch, &format!("n{i}"), false, &both, false)),
		);
		expected.push(new(RefKind::Tag, "v2", false, &[], false));
		expected.push(new(RefKind::Tag, "v1", false, &[], false));
		let mut wt = new(RefKind::Worktree, "wt", false, &[], false);
		wt.checkout = true;
		expected.push(wt);
		assert_eq!(commits[0].refs, expected);
		assert_eq!(commits[1].refs, [new(RefKind::Branch, "n1", false, &both, false)]);

		// Detached HEAD label is omitted when include_head is false (e.g.
		// soloing another branch whose ancestry contains the detached commit).
		commits[0].refs.clear();
		label(&mut commits[..1], false, &Head::Detached { oid: a }, &[], &[], &[], None);
		assert!(commits[0].refs.is_empty(), "detached HEAD chip must respect include_head");
	}

	#[test]
	fn untracked_stat_stops_at_the_budget() {
		let t = TempRepo::new();
		t.write("a.txt", "1\n2\n");
		t.write("b.txt", "1\n2\n3\n4");
		t.write("c.txt", "abcdef");
		t.write("empty.txt", "");
		let mut bytes = Vec::new();
		let mut budget = UntrackedBudget { files: 4, bytes: 10 };
		let mut stat = |path: &str| untracked_stat(&t.repo.root.join(path), &mut bytes, &mut budget);
		assert_eq!(stat("a.txt"), Some((2, 0)));
		// 7 bytes with 6 left: not read.
		assert_eq!(stat("b.txt"), None);
		// Exactly the 6 left.
		assert_eq!(stat("c.txt"), Some((1, 0)));
		assert_eq!(stat("empty.txt"), Some((0, 0)));
		// Out of files.
		assert_eq!(stat("a.txt"), None);
		assert_eq!((budget.files, budget.bytes), (0, 0));
	}

	#[test]
	fn commit_template_parsing_strips_comments_and_scissors() {
		assert_eq!(parse_commit_template("# only comments\n# second\n\n"), None);
		let raw = "# Header comment\nfeat(ui): add template\n\n# Body hint\nDetails here.\n# \
		           ------------------------ >8 ------------------------\nIgnored diff\n";
		assert_eq!(
			parse_commit_template(raw),
			Some((String::from("feat(ui): add template"), String::from("Details here.")))
		);
	}

	#[test]
	fn commit_template_resolves_relative_and_home_paths() {
		let root = Path::new("/repo/work");
		assert_eq!(
			resolve_template_path(root, ".gitmessage"),
			PathBuf::from("/repo/work/.gitmessage")
		);
		assert_eq!(resolve_template_path(root, "/etc/gitmessage"), PathBuf::from("/etc/gitmessage"));
		if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
			assert_eq!(
				resolve_template_path(root, "~/.gitmessage"),
				PathBuf::from(home).join(".gitmessage")
			);
		}
	}

	#[test]
	fn snapshot_reads_commit_template_gpgsign_and_pending_merge_msg() {
		let t = TempRepo::new();
		t.commit("a.txt", "a\n", "init");
		t.write(".gitmessage", "# Comment\nchore: from template\n\nTemplate body\n");
		t.git(&["config", "commit.template", ".gitmessage"]);
		t.git(&["config", "commit.gpgsign", "true"]);

		let snap = snapshot(&t.repo, 10).unwrap();
		assert!(snap.commit_gpgsign);
		assert_eq!(
			snap.commit_template,
			Some((String::from("chore: from template"), String::from("Template body")))
		);

		// Pending MERGE_MSG takes precedence over commit.template during a merge.
		let git_dir = t.repo.git_dir().unwrap();
		let head = t.git(&["rev-parse", "HEAD"]);
		std::fs::write(git_dir.join("MERGE_HEAD"), format!("{}\n", head.trim())).unwrap();
		std::fs::write(git_dir.join("MERGE_MSG"), "Merge branch 'feat'\n\n# Conflicts:\n#\ta.txt\n")
			.unwrap();
		let (_, _, pending) = status_with_template(&t.repo, Some(".gitmessage")).unwrap();
		assert_eq!(pending, Some((String::from("Merge branch 'feat'"), String::new())));

		// Oversized `commit.template` is capped to 64 KiB.
		let _ = std::fs::remove_file(git_dir.join("MERGE_HEAD"));
		let _ = std::fs::remove_file(git_dir.join("MERGE_MSG"));
		let oversized = format!("oversized subject\n\n{}", "x".repeat(128 * 1024));
		t.write(".gitmessage", &oversized);
		let (_, _, capped) = status_with_template(&t.repo, Some(".gitmessage")).unwrap();
		let (subject, body) = capped.expect("capped template");
		assert_eq!(subject, "oversized subject");
		assert!(body.len() <= 64 * 1024, "body must be capped to 64 KiB: {}", body.len());
	}

	#[test]
	fn stale_commit_editmsg_is_not_loaded_during_rebase() {
		let t = TempRepo::new();
		t.commit("a.txt", "a\n", "init");
		let git_dir = t.repo.git_dir().unwrap();
		std::fs::write(git_dir.join("COMMIT_EDITMSG"), "stale previous commit\n").unwrap();
		std::fs::create_dir_all(git_dir.join("rebase-merge")).unwrap();

		let (_, op, template) = status_with_template(&t.repo, None).unwrap();
		assert_eq!(op.as_ref().map(|o| o.kind), Some(OperationKind::Rebase));
		assert_eq!(template, None, "stale COMMIT_EDITMSG must not prefill during rebase");

		// A real rebase-merge/message takes precedence when present.
		std::fs::write(git_dir.join("rebase-merge/message"), "feat: rebased commit\n\nRebase body\n")
			.unwrap();
		let (_, _, rebase_msg) = status_with_template(&t.repo, None).unwrap();
		assert_eq!(
			rebase_msg,
			Some((String::from("feat: rebased commit"), String::from("Rebase body")))
		);
	}

	#[test]
	fn parse_log_and_detail_format_omit_signatures_for_in_process_speed() {
		assert!(
			!LOG_FORMAT.contains("%G"),
			"LOG_FORMAT must not invoke gpg/ssh verification per commit"
		);
		assert!(
			!DETAIL_FORMAT.contains("%G"),
			"DETAIL_FORMAT must stay 9-field so commit_detail runs in-process without gpg forks"
		);

		let a = "a".repeat(40);
		let b = "b".repeat(40);
		let c = "c".repeat(40);
		let d = "d".repeat(40);
		let fields = [
			a.as_str(),
			b.as_str(),
			"Ada",
			"ada@example.com",
			"1700000000",
			"signed gpg",
			"body line",
			b.as_str(),
			c.as_str(),
			"Linus",
			"linus@example.com",
			"1700000001",
			"signed ssh",
			"",
			d.as_str(),
			"",
			"Grace",
			"grace@example.com",
			"1700000002",
			"unsigned",
			"",
		];
		let raw = format!("{}\0", fields.join("\0"));
		let commits = parse_log(&raw);
		assert_eq!(commits.len(), 3);
		assert_eq!(commits[0].subject, "signed gpg");
		assert_eq!(commits[0].summary, "body line");
		assert!(commits[0].signature.is_none());
		assert_eq!(commits[1].subject, "signed ssh");
		assert!(commits[1].signature.is_none());
		assert_eq!(commits[2].subject, "unsigned");
		assert!(commits[2].signature.is_none());

		let gpg = Signature::parse("G", "Ada <ada@example.com>", "KEY123", "FP123456")
			.expect("gpg signature");
		assert_eq!(gpg.status, crate::model::SignatureStatus::Good);
		assert!(!gpg.is_ssh());
		assert_eq!(gpg.signer, "Ada <ada@example.com>");
		assert_eq!(gpg.key_id, "KEY123");
		assert_eq!(gpg.fingerprint, "FP123456");

		let ssh = Signature::parse("G", "linus@example.com", "", "SHA256:abcdef0123456789")
			.expect("ssh signature");
		assert_eq!(ssh.status, crate::model::SignatureStatus::Good);
		assert!(ssh.is_ssh());
		assert_eq!(ssh.signer, "linus@example.com");
		assert_eq!(ssh.key_id, "");
		assert_eq!(ssh.fingerprint, "SHA256:abcdef0123456789");

		assert!(Signature::parse("N", "", "", "").is_none());
	}

	#[test]
	fn aggregate_changes_combines_non_contiguous_commits() {
		let c1 = (String::from("1111111111111111111111111111111111111111"), vec![FileChange {
			path:     "src/lib.rs".into(),
			old_path: None,
			change:   Change::Added,
			adds:     10,
			dels:     0,
			binary:   false,
			stamp:    1,
		}]);
		let c2 = (String::from("2222222222222222222222222222222222222222"), vec![
			FileChange {
				path:     "src/lib.rs".into(),
				old_path: None,
				change:   Change::Modified,
				adds:     3,
				dels:     2,
				binary:   false,
				stamp:    2,
			},
			FileChange {
				path:     "README.md".into(),
				old_path: None,
				change:   Change::Modified,
				adds:     4,
				dels:     1,
				binary:   false,
				stamp:    3,
			},
		]);
		let (merged, file_commits) = aggregate_changes([c1, c2]);
		assert_eq!(merged.len(), 2);
		assert_eq!(merged[0].path, "README.md");
		assert_eq!((merged[0].adds, merged[0].dels), (4, 1));
		assert_eq!(file_commits[0], "2222222222222222222222222222222222222222");
		assert_eq!(merged[1].path, "src/lib.rs");
		assert_eq!(merged[1].change, Change::Added);
		assert_eq!((merged[1].adds, merged[1].dels), (13, 2));
		assert_eq!(file_commits[1], "2222222222222222222222222222222222222222");
	}

	#[test]
	fn snapshot_detects_unborn_head_cleanly() {
		let t = TempRepo::new();
		let snap = snapshot(&t.repo, 100).expect("unborn snapshot succeeds");
		assert!(snap.head.is_unborn(), "freshly initialized repo has unborn HEAD");
		assert!(snap.is_unborn());
		assert_eq!(snap.head.branch(), Some("main"));
		assert!(snap.commits.is_empty());
		assert!(!snap.working.is_dirty());

		t.commit("readme.md", "hello\n", "initial");
		let after = snapshot(&t.repo, 100).expect("snapshot after first commit");
		assert!(!after.head.is_unborn());
		assert!(!after.is_unborn());
		assert_eq!(after.commits.len(), 1);
	}

	#[test]
	fn visibility_hide_and_solo_precedence_filters_rev_walk() {
		let t = TempRepo::with_commit();
		let base = t.git(&["rev-parse", "HEAD"]).trim().to_owned();

		// Create `feature` with its own commit.
		t.git(&["checkout", "-qb", "feature"]);
		let feat_oid = t.commit("feat.txt", "f\n", "feature commit");

		// Create `other` with its own commit and a lightweight tag.
		t.git(&["checkout", "-q", "main"]);
		t.git(&["checkout", "-qb", "other"]);
		let other_oid = t.commit("other.txt", "o\n", "other commit");
		t.git(&["tag", "v1", &other_oid]);

		// Create a detached tag-only commit and return to `main`.
		t.git(&["checkout", "-q", "--detach", &base]);
		let tag_only_oid = t.commit("tagonly.txt", "t\n", "tag only commit");
		t.git(&["tag", "v-only", &tag_only_oid]);

		// Add a simulated remote-tracking branch under `origin`.
		t.git(&["checkout", "-q", "main"]);
		t.git(&["config", "remote.origin.url", "https://example.com/repo.git"]);
		t.git(&["update-ref", "refs/remotes/origin/remote-only", &feat_oid]);

		let ids =
			|snap: &Snapshot| -> Vec<String> { snap.commits.iter().map(|c| c.id.clone()).collect() };

		// Unfiltered walks every tip.
		let all = snapshot_with(&t.repo, 50, &RefVisibility::default()).unwrap();
		let all_ids = ids(&all);
		assert!(all_ids.contains(&base));
		assert!(all_ids.contains(&feat_oid));
		assert!(all_ids.contains(&other_oid));
		assert!(all_ids.contains(&tag_only_oid));

		// Hiding a specific local branch drops its commit once its remote twin is
		// also hidden.
		let hide_feat = RefVisibility {
			exclude_refs: vec![
				String::from("refs/heads/feature"),
				String::from("refs/remotes/origin/remote-only"),
			],
			..RefVisibility::default()
		};
		let snap = snapshot_with(&t.repo, 50, &hide_feat).unwrap();
		assert!(!ids(&snap).contains(&feat_oid));
		assert!(ids(&snap).contains(&base));
		assert!(ids(&snap).contains(&other_oid));
		// All branches remain listed in snapshot for the Refs sidebar.
		assert!(
			snap
				.branches
				.iter()
				.any(|b| b.remote.is_none() && b.name == "feature")
		);

		// Hiding all heads + tags + remotes NEVER hides the checked-out branch
		// (`main`).
		let hide_types = RefVisibility {
			exclude_heads: true,
			exclude_remotes: true,
			exclude_tags: true,
			..RefVisibility::default()
		};
		let snap = snapshot_with(&t.repo, 50, &hide_types).unwrap();
		assert_eq!(ids(&snap), vec![base.clone()]);

		// Solo overrides hide: even with `exclude_heads` and explicit
		// `exclude_refs`, soloing `refs/heads/feature` walks ONLY `feature`'s
		// history.
		let solo_over_hide = RefVisibility {
			exclude_heads: true,
			exclude_remotes: true,
			exclude_tags: true,
			exclude_refs: vec![String::from("refs/heads/feature")],
			solo_refs: vec![String::from("refs/heads/feature")],
			..RefVisibility::default()
		};
		let snap = snapshot_with(&t.repo, 50, &solo_over_hide).unwrap();
		let solo_ids = ids(&snap);
		assert!(solo_ids.contains(&feat_oid));
		assert!(solo_ids.contains(&base));
		assert!(!solo_ids.contains(&other_oid));
		assert!(!solo_ids.contains(&tag_only_oid));

		// Soloing a remote overrides `exclude_remotes_by_name`.
		let solo_remote = RefVisibility {
			exclude_remotes_by_name: vec![String::from("origin")],
			solo_remotes: vec![String::from("origin")],
			..RefVisibility::default()
		};
		let snap = snapshot_with(&t.repo, 50, &solo_remote).unwrap();
		let remote_ids = ids(&snap);
		assert!(remote_ids.contains(&feat_oid));
		assert!(!remote_ids.contains(&other_oid));
		assert!(!remote_ids.contains(&tag_only_oid));
	}

	#[test]
	fn smart_branches_auto_solos_head_default_and_recent_checkouts() {
		let t = TempRepo::with_commit();
		let base = t.git(&["rev-parse", "HEAD"]).trim().to_owned();

		// Create an untouched branch via `git branch` (never checked out).
		t.git(&["checkout", "-qb", "stale"]);
		let stale_oid = t.commit("stale.txt", "s\n", "stale work");

		// Reset reflog by creating another branch without checking out `stale`
		// recently, and create 6 more checked-out branches so `stale` falls
		// outside the recent cap.
		t.git(&["checkout", "-q", "main"]);
		let mut recent_oids = Vec::new();
		for i in 1..=6 {
			let name = format!("recent-{i}");
			t.git(&["checkout", "-qb", &name, &base]);
			recent_oids.push(t.commit(&format!("r{i}.txt"), "r\n", &format!("recent {i}")));
		}
		// Now on `recent-6` (HEAD). `main` is default, `recent-5..recent-1` are
		// the 5 most recently checked out branches; `stale` was oldest and falls
		// out.
		let vis = RefVisibility { smart_branches: true, ..RefVisibility::default() };
		let snap = snapshot_with(&t.repo, 50, &vis).unwrap();
		let ids: HashSet<&str> = snap.commits.iter().map(|c| c.id.as_str()).collect();
		assert!(ids.contains(base.as_str()), "default branch main included");
		assert!(ids.contains(recent_oids[5].as_str()), "HEAD branch recent-6 included");
		assert!(ids.contains(recent_oids[4].as_str()), "recent-5 included");
		assert!(!ids.contains(stale_oid.as_str()), "older stale branch excluded");
	}

	#[test]
	fn pinned_branch_runs_on_lane_zero_in_snapshot() {
		let t = TempRepo::with_commit();
		let main_oid = t.commit("m1.txt", "1\n", "main commit");

		t.git(&["checkout", "-qb", "feature", "HEAD~1"]);
		let feat_oid = t.commit("f1.txt", "1\n", "feature commit");

		let vis = RefVisibility {
			pinned_branch: Some(String::from("refs/heads/main")),
			..RefVisibility::default()
		};
		let snap = snapshot_with(&t.repo, 50, &vis).unwrap();
		let main_row = snap.commits.iter().position(|c| c.id == main_oid).unwrap();
		let feat_row = snap.commits.iter().position(|c| c.id == feat_oid).unwrap();
		assert_eq!(snap.layout.rows[main_row].lane, 0, "pinned main sits on lane 0");
		assert_eq!(snap.layout.rows[feat_row].lane, 1, "checked-out feature moves to lane 1");
	}

	#[test]
	fn commit_stats_parses_text_binary_renames_and_empty_commits() {
		let raw = concat!(
			"\x1eaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0\0\n",
			"4\t2\tsrc/main.rs\0-\t-\timg.png\0",
			"3\t1\t\0old/a.rs\0new/a.rs\0",
			"\x1ebbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\0\0",
		);
		let parsed = parse_commit_stats_z(raw);
		assert_eq!(parsed, vec![
			("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(), CommitStat {
				files:     3,
				additions: 7,
				deletions: 3,
			},),
			("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(), CommitStat::default(),),
		]);

		let t = TempRepo::new();
		let first = t.commit("a.txt", "1\n2\n3\n", "first");
		let second = t.commit("a.txt", "1\n4\n", "second");
		let stats = commit_stats(&t.repo, &[second.clone(), first.clone()]).unwrap();
		assert_eq!(stats.len(), 2);
		let by_id: HashMap<_, _> = stats.into_iter().collect();
		assert_eq!(by_id[&first], CommitStat { files: 1, additions: 3, deletions: 0 });
		assert_eq!(by_id[&second], CommitStat { files: 1, additions: 1, deletions: 2 });

		// Paths containing literal 0x1e record-separator bytes (including a
		// following file and a rename operand starting with 0x1e) must not
		// split the commit record or drop subsequent files.
		let sep_raw = concat!(
			"\x00\x1eaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\x00\n",
			"1\t0\taa\x1ezz\x00",
			"2\t1\t\x00\x1ecccccccccccccccccccccccccccccccccccccccc\x00new\x1epath\x00",
			"5\t3\tafter.txt\x00",
			"\x00\x1ebbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\x00",
		);
		assert_eq!(parse_commit_stats_z(sep_raw), vec![
			("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(), CommitStat {
				files:     3,
				additions: 8,
				deletions: 4,
			},),
			("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(), CommitStat::default(),),
		]);

		// External-git integration test with a literal 0x1e filename followed
		// by another changed file in the same commit (and a second commit in
		// the same batch).
		t.write("aa\x1ezz", "sep1\nsep2\n");
		t.write("z_after.txt", "after1\nafter2\nafter3\n");
		t.git(&["add", "-A"]);
		t.git(&["commit", "-q", "-m", "record separator path"]);
		let third = t.git(&["rev-parse", "HEAD"]).trim().to_owned();
		let ext_stats = commit_stats(&t.repo, &[third.clone(), second.clone()]).unwrap();
		assert_eq!(ext_stats.len(), 2);
		let ext_by_id: HashMap<_, _> = ext_stats.into_iter().collect();
		assert_eq!(ext_by_id[&third], CommitStat { files: 2, additions: 5, deletions: 0 });
		assert_eq!(ext_by_id[&second], CommitStat { files: 1, additions: 1, deletions: 2 });

		// Option-like, empty, or multiline commit ids are rejected before
		// invoking git.
		for bad in ["", "--all", "-n1", "abc\n--all", "abc\rdef", "abc\0def"] {
			assert!(
				matches!(commit_stats(&t.repo, &[bad.to_owned()]), Err(GitError::Invalid(_))),
				"expected invalid error for {bad:?}"
			);
		}
	}

	#[test]
	fn parse_porcelain_counts_buckets_every_status_code() {
		let out = b" M a.rs\nMM b.rs\nA  c.rs\n?? d.rs\n D e.rs\nAD f.rs\nR  old.rs -> new.rs\nC  x.rs -> y.rs\nUU g.rs\nAA h.rs\nDD i.rs\nAU j.rs\n";
		let (total, counts) = parse_porcelain_counts(out);
		assert_eq!(total, 12);
		assert_eq!(counts, DiffCounts { modified: 6, added: 2, deleted: 2, renamed: 2 });
	}

	#[test]
	fn parse_co_authors_extracts_and_deduplicates_trailers() {
		let body = "Body line.\n\nCo-authored-by: Ada Lovelace <ada@example.com>\nco-authored-by: \
		            Grace Hopper <grace@example.com>\nCo-Authored-By: ada lovelace \
		            <other@example.com>\nCo-authored-by: Malformed Line\n";
		assert_eq!(parse_co_authors(body), vec!["Ada Lovelace", "Grace Hopper"]);
	}

	#[test]
	fn raw_commit_has_signature_header_detects_gpgsig_and_ignores_body() {
		let unsigned = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
			author Ada <ada@example.com> 1700000000 +0000\n\
			committer Ada <ada@example.com> 1700000000 +0000\n\n\
			Plain commit\n\ngpgsig -----BEGIN PGP SIGNATURE-----\n";
		assert!(!raw_commit_has_signature_header(unsigned));

		let gpg = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
			author Ada <ada@example.com> 1700000000 +0000\n\
			committer Ada <ada@example.com> 1700000000 +0000\n\
			gpgsig -----BEGIN PGP SIGNATURE-----\n \n -----END PGP SIGNATURE-----\n\n\
			Signed commit\n";
		assert!(raw_commit_has_signature_header(gpg));

		let sha256 = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
			author Ada <ada@example.com> 1700000000 +0000\n\
			committer Ada <ada@example.com> 1700000000 +0000\n\
			gpgsig-sha256 -----BEGIN SSH SIGNATURE-----\n\n\
			Signed SHA-256 commit\n";
		assert!(raw_commit_has_signature_header(sha256));
	}

	#[test]
	fn verify_commit_signature_skips_subprocess_for_unsigned_commits() {
		let t = TempRepo::with_commit();
		let head = t.git(&["rev-parse", "HEAD"]).trim().to_owned();

		// `commit_detail` leaves signature as `None` (verified off the critical
		// path).
		let detail = commit_detail(&t.repo, &head, false).unwrap();
		assert_eq!(detail.signature, None);

		// Point `program` at a non-existent binary: unsigned commits must still
		// resolve via the in-process gix header check with zero subprocess forks.
		let mut no_git = t.repo.clone();
		no_git.config.program = String::from("/nonexistent-git-binary-for-signature-test");
		assert_eq!(verify_commit_signature(&no_git, &head).unwrap(), None);
		assert_eq!(verify_commit_signature(&no_git, &head[..7]).unwrap(), None);

		// Option-like and malformed ids are rejected before touching git or gix.
		for bad in ["", "--all", "-n1", "abc\n--all", "abc\0def"] {
			assert!(
				matches!(verify_commit_signature(&t.repo, bad), Err(GitError::Invalid(_))),
				"expected invalid error for {bad:?}"
			);
		}
	}

	/// A merge in the range would be missing from the plan, and its commits
	/// flattened out of the history.
	#[test]
	fn rebase_steps_refuse_a_range_holding_a_merge() {
		let t = TempRepo::new();
		let base = t.commit("a.txt", "a\n", "base");
		t.git(&["checkout", "-q", "-b", "side"]);
		t.commit("b.txt", "b\n", "side");
		t.git(&["checkout", "-q", "main"]);
		t.commit("c.txt", "c\n", "main");
		t.git(&["merge", "-q", "--no-edit", "side"]);
		let merge = t.git(&["rev-parse", "HEAD"]).trim().to_owned();
		t.commit("d.txt", "d\n", "after");
		assert!(matches!(rebase_steps(&t.repo, Some(&base)), Err(GitError::Invalid(_))));
		assert_eq!(rebase_steps(&t.repo, Some(&merge)).unwrap().len(), 1);
	}

	#[test]
	fn rebase_steps_rejects_ranges_over_cap() {
		let t = TempRepo::new();
		let base = t.commit("base.txt", "base\n", "base");
		for i in 1..=4 {
			t.commit(&format!("f{i}.txt"), &format!("{i}\n"), &format!("commit {i}"));
		}
		assert_eq!(rebase_steps_bounded(&t.repo, Some(&base), 4).unwrap().len(), 4);
		assert!(matches!(rebase_steps_bounded(&t.repo, Some(&base), 3), Err(GitError::Invalid(_))));
	}
}
