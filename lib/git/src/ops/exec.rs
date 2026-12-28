//! Running [`Op`]s, creating repositories and the git calls they share.
//! Native only ([`crate::IN_PROCESS`]).

use std::path::{Path, PathBuf};

use stencil_hash::HashSet;
use stencil_i18n::tr;

use super::{CommitOutcome, Op, Outcome};
use crate::{
	GitConfig, GitError, Repo, base_command,
	model::{
		LfsOp, LineSel, Oid, OperationKind, PullMode, Record, ResetMode, Scope, Upstream, short,
	},
	run, undo,
};

/// Runs `op` in `repo`.
///
/// # Errors
/// The git error, with git's own message; invalid operands and attempts to
/// delete a checked-out branch are [`GitError::Invalid`].
pub fn execute(repo: &Repo, op: &Op) -> Result<Outcome, GitError> {
	let _span = tracing::debug_span!("git_op", kind = kind(op)).entered();
	match op {
		Op::Stage(paths) => stage(repo, paths),
		Op::Unstage(paths) => unstage(repo, paths),
		Op::StageAll => simple(repo, &["add", "-A"], tr!("outcome.staged-all")),
		Op::UnstageAll => simple(repo, &["reset", "-q"], tr!("outcome.unstaged-all")),
		Op::StageLines { path, lines } => {
			crate::lines::stage(repo, [(path.as_str(), lines.as_slice())])?;
			Ok(toast(tr!("outcome.staged-lines", count = lines.len(), path = path)))
		},
		Op::StageHunk { path, hunk } => {
			crate::lines::stage_hunk(repo, path, hunk)?;
			Ok(toast(tr!("outcome.staged-hunk", path = path)))
		},
		Op::UnstageLines { path, lines } => {
			crate::lines::unstage(repo, path, lines)?;
			Ok(toast(tr!("outcome.unstaged-lines", count = lines.len(), path = path)))
		},
		Op::DiscardLines { path, lines } => {
			crate::lines::discard(repo, path, lines)?;
			Ok(toast(tr!("outcome.discarded-lines", count = lines.len(), path = path)))
		},
		Op::StageSelection { lines, files } => stage_selection(repo, lines, files),
		Op::Discard(paths) => discard(repo, paths),
		Op::DeleteFile(path) => delete_file(repo, path),
		Op::StashFile(path) => stash_file(repo, path),
		Op::Ignore(pattern) => ignore(repo, pattern),
		Op::Commit { summary, body, amend, push } => commit(repo, summary, body, *amend, *push),
		Op::Reword { summary, body } => reword(repo, summary, body),
		Op::Checkout(name) => checkout(repo, name),
		Op::CheckoutDetached(rev) => checkout_detached(repo, rev),
		Op::CreateBranch { name, at } => create_branch(repo, name, at.as_deref()),
		Op::RenameBranch { from, to } => rename_branch(repo, from, to),
		Op::DeleteBranches(names) => {
			let (deleted, upstreams) = delete_branches(repo, names.iter().map(String::as_str))?;
			let message = match deleted.as_slice() {
				[] => tr!("outcome.nothing-to-delete").into_owned(),
				[(name, _)] => tr!("outcome.deleted-item", name = name),
				all => tr!("outcome.deleted-branches", count = all.len()),
			};
			let record =
				(!deleted.is_empty()).then_some(Record::BranchDelete { branches: deleted, upstreams });
			Ok(Outcome { message, record, commit: None })
		},
		Op::DeleteRemoteBranch { remote, name } => {
			git(repo, &["push", "--delete", "--", operand(remote)?, operand(name)?])?;
			Ok(toast(tr!("outcome.deleted-remote-branch", remote = remote, name = name)))
		},
		Op::FastForward(to) => head_move(
			repo,
			&["merge", "--ff-only", "--", operand(to)?],
			HeadMove::FastForward,
			ResetMode::Hard,
		),
		Op::FastForwardTo { source, target } => fast_forward_to(repo, source, target),
		Op::Merge(from) => signed_move(repo, &["merge", "--no-edit"], from, HeadMove::Merge),
		Op::Rebase(onto) => signed_move(repo, &["rebase"], onto, HeadMove::Rebase),
		Op::RebaseOnto { source, target } => {
			git(repo, &["rebase", "--", operand(target)?, operand(source)?])?;
			Ok(toast(tr!("outcome.rebased-onto", source = source, target = target)))
		},
		Op::CherryPick(id) => signed_move(repo, &["cherry-pick"], id, HeadMove::CherryPick),
		Op::Revert(id) => signed_move(repo, &["revert", "--no-edit"], id, HeadMove::Revert),
		Op::Reset { to, mode } => head_move(
			repo,
			&["reset", &format!("--{}", mode.as_str()), operand(to)?, "--"],
			HeadMove::Reset,
			*mode,
		),
		Op::CreateTag { name, at, message } => create_tag(repo, name, at, message.as_deref()),
		Op::DeleteTag(name) => {
			simple(repo, &["tag", "-d", "--", operand(name)?], tr!("outcome.deleted-tag", name = name))
		},
		Op::PushTag { remote, name } => {
			let refspec = format!("refs/tags/{}", operand(name)?);
			simple(
				repo,
				&["push", "--", operand(remote)?, &refspec],
				tr!("outcome.pushed-tag", name = name, remote = remote),
			)
		},
		Op::Stash(message) => stash(repo, message.as_deref()),
		Op::StashPop(index) => stash_entry(repo, "pop", *index, "outcome.stash-pop"),
		Op::StashApply(index) => stash_entry(repo, "apply", *index, "outcome.stash-apply"),
		Op::StashDrop(index) => stash_entry(repo, "drop", *index, "outcome.stash-drop"),
		Op::Fetch { prune } => fetch(repo, *prune),
		Op::Pull(mode) => pull(repo, *mode),
		Op::Push { force } => push(repo, *force),
		Op::AddRemote { name, url, push_url } => add_remote(repo, name, url, push_url.as_deref()),
		Op::RemoveRemote(name) => simple(
			repo,
			&["remote", "remove", operand(name)?],
			tr!("outcome.removed-remote", name = name),
		),
		Op::SavePatch { id, dest } => save_patch(repo, id, dest),
		Op::SaveChanges { scope, path, dest } => save_changes(repo, scope, path, dest),
		Op::Continue => resume(repo, true),
		Op::Abort => resume(repo, false),
		Op::Lfs(op) => lfs(repo, *op),
		Op::LfsTrack(pattern) => lfs_pattern(repo, "track", pattern, "outcome.lfs-track"),
		Op::LfsUntrack(pattern) => lfs_pattern(repo, "untrack", pattern, "outcome.lfs-untrack"),
		Op::Untrack(paths) => untrack(repo, paths),
		Op::SparseSet(paths) => sparse_set(repo, paths),
		Op::SparseDisable => {
			simple(repo, &["sparse-checkout", "disable"], tr!("outcome.disabled-sparse"))
		},
		Op::Undo(record) => {
			undo::undo(repo, record)?;
			Ok(toast(record.undo_label()))
		},
		Op::Redo(record) => {
			undo::redo(repo, record)?;
			Ok(toast(record.redo_label()))
		},
	}
}

/// The name of `op`'s kind, for logs and profiles (its fields hold messages
/// and paths).
pub const fn kind(op: &Op) -> &'static str {
	match op {
		Op::Stage(_) => "stage",
		Op::Unstage(_) => "unstage",
		Op::StageAll => "stage_all",
		Op::UnstageAll => "unstage_all",
		Op::StageLines { .. } => "stage_lines",
		Op::StageHunk { .. } => "stage_hunk",
		Op::UnstageLines { .. } => "unstage_lines",
		Op::DiscardLines { .. } => "discard_lines",
		Op::StageSelection { .. } => "stage_selection",
		Op::Discard(_) => "discard",
		Op::DeleteFile(_) => "delete_file",
		Op::StashFile(_) => "stash_file",
		Op::Ignore(_) => "ignore",
		Op::Commit { .. } => "commit",
		Op::Reword { .. } => "reword",
		Op::Checkout(_) => "checkout",
		Op::CheckoutDetached(_) => "checkout_detached",
		Op::CreateBranch { .. } => "create_branch",
		Op::RenameBranch { .. } => "rename_branch",
		Op::DeleteBranches(_) => "delete_branches",
		Op::DeleteRemoteBranch { .. } => "delete_remote_branch",
		Op::FastForward(_) => "fast_forward",
		Op::FastForwardTo { .. } => "fast_forward_to",
		Op::Merge(_) => "merge",
		Op::Rebase(_) => "rebase",
		Op::RebaseOnto { .. } => "rebase_onto",
		Op::CherryPick(_) => "cherry_pick",
		Op::Revert(_) => "revert",
		Op::Reset { .. } => "reset",
		Op::CreateTag { .. } => "create_tag",
		Op::DeleteTag(_) => "delete_tag",
		Op::PushTag { .. } => "push_tag",
		Op::Stash(_) => "stash",
		Op::StashPop(_) => "stash_pop",
		Op::StashApply(_) => "stash_apply",
		Op::StashDrop(_) => "stash_drop",
		Op::Fetch { .. } => "fetch",
		Op::Pull(_) => "pull",
		Op::Push { .. } => "push",
		Op::AddRemote { .. } => "add_remote",
		Op::RemoveRemote(_) => "remove_remote",
		Op::SavePatch { .. } => "save_patch",
		Op::SaveChanges { .. } => "save_changes",
		Op::Continue => "continue",
		Op::Abort => "abort",
		Op::Lfs(_) => "lfs",
		Op::LfsTrack(_) => "lfs_track",
		Op::LfsUntrack(_) => "lfs_untrack",
		Op::Untrack(_) => "untrack",
		Op::SparseSet(_) => "sparse_set",
		Op::SparseDisable => "sparse_disable",
		Op::Undo(_) => "undo",
		Op::Redo(_) => "redo",
	}
}

/// Creates a repository in `dir` (created when missing) on `default_branch`
/// (git's default when empty); returns its worktree root.
pub fn init(config: &GitConfig, dir: &Path, default_branch: &str) -> Result<PathBuf, GitError> {
	std::fs::create_dir_all(dir)?;
	let dir_arg = dir.to_string_lossy();
	let branch = default_branch.trim();
	let mut args = vec!["init"];
	if !branch.is_empty() {
		args.extend(["-b", branch]);
	}
	args.extend(["--", &dir_arg]);
	let mut command = base_command(config)?;
	command.args(&args);
	run(command, &config.program, &args, None)?;
	Ok(Repo::open(dir, config.clone())?.root)
}

/// Clones `url` into `dest`; returns the new worktree root.
pub fn clone(config: &GitConfig, url: &str, dest: &Path) -> Result<PathBuf, GitError> {
	let url = required(url, "error.empty-clone-url")?;
	let dest_arg = dest.to_string_lossy();
	let args = ["clone", "--", url, &dest_arg];
	let mut command = base_command(config)?;
	command.args(args);
	run(command, &config.program, &args, None)?;
	Ok(Repo::open(dest, config.clone())?.root)
}

/// The commit `spec` resolves to (tags peeled), `None` when it does not
/// resolve (a missing ref, an unborn `HEAD`).
pub fn rev(repo: &Repo, spec: &str) -> Result<Option<Oid>, GitError> {
	let peeled = format!("{spec}^{{commit}}");
	match repo.git(&["rev-parse", "--verify", "-q", "--end-of-options", &peeled]) {
		Ok(out) => Ok(Some(out.trim().to_owned())),
		Err(GitError::Failed { .. }) => Ok(None),
		Err(error) => Err(error),
	}
}

/// The checked-out branch (also when unborn), `None` when detached.
pub fn current_branch(repo: &Repo) -> Result<Option<String>, GitError> {
	match repo.git(&["symbolic-ref", "-q", "--short", "HEAD"]) {
		Ok(out) => Ok(Some(out.trim().to_owned()).filter(|name| !name.is_empty())),
		Err(GitError::Failed { .. }) => Ok(None),
		Err(error) => Err(error),
	}
}

/// What `HEAD` names: the branch, or the commit id when detached.
pub fn head_ref(repo: &Repo) -> Result<String, GitError> {
	if let Some(branch) = current_branch(repo)? {
		return Ok(branch);
	}
	rev(repo, "HEAD")?.ok_or_else(|| GitError::Invalid(tr!("error.unresolved-head").into_owned()))
}

/// What `HEAD` named before a change, for its undo record; `None` (and no
/// undo) when it cannot be read.
fn previous_head(repo: &Repo) -> Option<String> {
	head_ref(repo)
		.inspect_err(|error| {
			tracing::warn!(error = %error, "cannot read HEAD; this change cannot be undone");
		})
		.ok()
}

/// Whether local branch `name` exists.
pub fn local_exists(repo: &Repo, name: &str) -> Result<bool, GitError> {
	let full = format!("refs/heads/{name}");
	exists(repo, &full)
}

/// Checks out local branch `name`, or detaches at `name` when no such branch
/// exists (a commit id recorded from a detached `HEAD`).
pub fn switch_to(repo: &Repo, name: &str) -> Result<(), GitError> {
	let name = operand(name)?;
	if local_exists(repo, name)? {
		git(repo, &["switch", "--", name])?;
	} else {
		git(repo, &["switch", "--detach", "--", name])?;
	}
	Ok(())
}

/// Runs `git <args>` with editors disabled (continue, merge commits take
/// git's prepared message).
pub fn git(repo: &Repo, args: &[&str]) -> Result<String, GitError> {
	git_input(repo, args, None)
}

/// [`git`] with `input` on stdin.
pub fn git_input(repo: &Repo, args: &[&str], input: Option<&[u8]>) -> Result<String, GitError> {
	let mut command = repo.command(args)?;
	command.env("GIT_EDITOR", "true");
	let out = run(command, &repo.config.program, args, input)?;
	Ok(String::from_utf8_lossy_owned(out))
}

/// Whether the full ref `name` exists.
fn exists(repo: &Repo, name: &str) -> Result<bool, GitError> {
	match repo.git(&["show-ref", "--verify", "-q", name]) {
		Ok(_) => Ok(true),
		Err(GitError::Failed { .. }) => Ok(false),
		Err(error) => Err(error),
	}
}

/// The value of config `key`, `None` when unset.
fn config_value(repo: &Repo, key: &str) -> Result<Option<String>, GitError> {
	match repo.git(&["config", "--get", key]) {
		Ok(out) => Ok(Some(out.trim().to_owned()).filter(|value| !value.is_empty())),
		Err(GitError::Failed { code: Some(1), .. }) => Ok(None),
		Err(error) => Err(error),
	}
}

/// An outcome without an undo record.
fn toast(message: impl Into<String>) -> Outcome {
	Outcome { message: message.into(), record: None, commit: None }
}

/// Runs `args` and reports `message`.
fn simple(repo: &Repo, args: &[&str], message: impl Into<String>) -> Result<Outcome, GitError> {
	git(repo, args)?;
	Ok(toast(message))
}

/// `value` trimmed, or [`GitError::Invalid`] formatted from `message` when
/// empty.
fn required<'a>(value: &'a str, message: &str) -> Result<&'a str, GitError> {
	let value = value.trim();
	if value.is_empty() {
		return Err(GitError::Invalid(tr!(message).into_owned()));
	}
	Ok(value)
}

/// Rejects a revision or name shaped like a Git option, even on subcommands
/// where `--` starts a path list rather than ending option parsing.
pub fn operand(value: &str) -> Result<&str, GitError> {
	if value.starts_with('-') {
		return Err(GitError::Invalid(tr!("error.option-like-operand").into_owned()));
	}
	Ok(value)
}

/// Rejects names git would not accept as `refs/<kind>/<name>`.
fn ref_name<'a>(repo: &Repo, name: &'a str, kind: &str) -> Result<&'a str, GitError> {
	let (empty, invalid) = if kind == "tag" {
		("error.empty-tag-name", "error.invalid-tag-name")
	} else {
		("error.empty-branch-name", "error.invalid-branch-name")
	};
	let name = required(name, empty)?;
	let full = format!("refs/{kind}s/{name}");
	if repo.git(&["check-ref-format", &full]).is_err() || name.starts_with('-') {
		return Err(GitError::Invalid(tr!(invalid, name = name)));
	}
	Ok(name)
}

/// `summary`, a blank line and `body`: the message fed to `commit -F -`.
fn commit_message(summary: &str, body: &str) -> Result<String, GitError> {
	let summary = required(summary, "error.empty-commit-summary")?;
	let body = body.trim();
	Ok(if body.is_empty() {
		format!("{summary}\n")
	} else {
		format!("{summary}\n\n{body}\n")
	})
}

/// `args` then `--` and `paths`, with pathspec magic off so names are
/// literal.
fn with_paths<'a>(args: &[&'a str], paths: &'a [String]) -> Vec<&'a str> {
	let mut all = vec!["--literal-pathspecs"];
	all.extend_from_slice(args);
	all.push("--");
	all.extend(paths.iter().map(String::as_str));
	all
}

/// `git add -A` for `paths`.
fn stage(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-stage")));
	}
	git(repo, &with_paths(&["add", "-A"], paths))?;
	Ok(toast(tr!("outcome.staged-files", count = paths.len())))
}

/// Stages the whole `files`, then every file's picked lines as one patch.
///
/// `git add` goes first because it fails at once while another git process
/// holds the index lock, and so leaves nothing staged; the lines then wait
/// for the lock and land together or not at all.
fn stage_selection(
	repo: &Repo,
	lines: &[(String, Vec<LineSel>)],
	files: &[String],
) -> Result<Outcome, GitError> {
	if !files.is_empty() {
		git(repo, &with_paths(&["add", "-A"], files))?;
	}
	if !lines.is_empty() {
		crate::lines::stage(
			repo,
			lines
				.iter()
				.map(|(path, picks)| (path.as_str(), picks.as_slice())),
		)?;
	}
	let touched = lines.len() + files.len();
	Ok(toast(tr!("outcome.staged-selection", count = touched)))
}

/// Resets the index entries of `paths` to `HEAD` (to nothing while unborn).
fn unstage(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-unstage")));
	}
	if rev(repo, "HEAD")?.is_some() {
		git(repo, &with_paths(&["reset", "-q"], paths))?;
	} else {
		git(repo, &with_paths(&["rm", "--cached", "-r", "-q", "--ignore-unmatch"], paths))?;
	}
	Ok(toast(tr!("outcome.unstaged-files", count = paths.len())))
}

/// Restores tracked `paths` from the index and removes untracked ones.
fn discard(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-discard")));
	}
	let listed = git(repo, &with_paths(&["ls-files", "-z"], paths))?;
	let indexed: HashSet<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
	let (tracked, untracked): (Vec<String>, Vec<String>) = paths
		.iter()
		.cloned()
		.partition(|path| indexed.contains(path.trim_end_matches('/')));
	// All checked first: a refused path leaves every file as it was.
	for path in &untracked {
		repo.abs(path)?;
	}
	if !tracked.is_empty() {
		git(repo, &with_paths(&["checkout", "-q"], &tracked))?;
	}
	for path in &untracked {
		// Checking out a symlink replaces the folder standing in its place,
		// and the untracked files in it: what the link leads to stays.
		match repo.abs(path) {
			Ok(path) => remove_path(&path)?,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
			Err(error) => return Err(error.into()),
		}
	}
	Ok(toast(tr!("outcome.discarded-files", count = paths.len())))
}

/// Removes a file, symlink or directory tree; a missing path is fine.
fn remove_path(path: &Path) -> Result<(), GitError> {
	let result = match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
		Ok(_) => std::fs::remove_file(path),
		Err(error) => Err(error),
	};
	match result {
		Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
		_ => Ok(()),
	}
}

/// Deletes a worktree file.
fn delete_file(repo: &Repo, path: &str) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	std::fs::remove_file(repo.abs(path)?)?;
	Ok(toast(tr!("outcome.deleted-item", name = path)))
}

/// Stashes one path, tracked or untracked, leaving every other change.
fn stash_file(repo: &Repo, path: &str) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	let paths = [path.to_owned()];
	git(repo, &with_paths(&["stash", "push", "--include-untracked"], &paths))?;
	Ok(toast(tr!("outcome.stashed-file", path = path)))
}

/// `git rm --cached -r -- <paths>`: the files leave the index and stay on
/// disk.
fn untrack(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.iter().all(|path| path.trim().is_empty()) {
		return Err(GitError::Invalid(tr!("error.empty-path").into_owned()));
	}
	git(repo, &untrack_args(paths))?;
	Ok(toast(tr!("outcome.untracked-files", count = paths.len())))
}

/// The arguments of [`untrack`].
fn untrack_args(paths: &[String]) -> Vec<&str> {
	with_paths(&["rm", "--cached", "-r", "-q"], paths)
}

/// Appends `pattern` to the root `.gitignore` unless a line already equals it.
fn ignore(repo: &Repo, pattern: &str) -> Result<Outcome, GitError> {
	let pattern = required(pattern, "error.empty-ignore-pattern")?;
	let file = repo.root.join(".gitignore");
	let mut content = match std::fs::read_to_string(&file) {
		Ok(content) => content,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
		Err(error) => return Err(error.into()),
	};
	if content.lines().any(|line| line.trim() == pattern) {
		return Ok(toast(tr!("outcome.already-ignored", pattern = pattern)));
	}
	if !content.is_empty() && !content.ends_with('\n') {
		content.push('\n');
	}
	content.push_str(pattern);
	content.push('\n');
	std::fs::write(&file, content)?;
	Ok(toast(tr!("outcome.ignored", pattern = pattern)))
}

/// Commits (or amends) the index, then pushes when asked.
fn commit(
	repo: &Repo,
	summary: &str,
	body: &str,
	amend: bool,
	push_after: bool,
) -> Result<Outcome, GitError> {
	let message = commit_message(summary, body)?;
	let before = rev(repo, "HEAD")?;
	let mut args = vec!["commit", "-F", "-"];
	if amend {
		args.push("--amend");
	}
	if repo.config.sign_commits {
		args.push("-S");
	}
	git_input(repo, &args, Some(message.as_bytes()))?;
	let label = if amend { "amend" } else { "commit" };
	let record = head_record(repo, before, label, ResetMode::Soft)?;
	let head = rev(repo, "HEAD")?;
	let id = head.as_deref().map_or_default(short);
	let pushed = push_after.then(|| push(repo, false));
	let message = if let Some(result) = &pushed {
		match (amend, result) {
			(false, Ok(_)) => tr!("outcome.committed-and-pushed", id = id),
			(true, Ok(_)) => tr!("outcome.amended-and-pushed", id = id),
			(false, Err(error)) => {
				tr!("outcome.committed-push-failed", id = id, error = stencil_i18n::Arg::display(error))
			},
			(true, Err(error)) => {
				tr!("outcome.amended-push-failed", id = id, error = stencil_i18n::Arg::display(error))
			},
		}
	} else if amend {
		tr!("outcome.amended", id = id)
	} else {
		tr!("outcome.committed", id = id)
	};
	Ok(Outcome {
		message,
		record,
		commit: head.map(|id| CommitOutcome { id, amend, push: pushed.map(|result| result.is_ok()) }),
	})
}

/// Rewrites `HEAD`'s message only: `--only` without paths keeps staged
/// changes out of the amended commit.
fn reword(repo: &Repo, summary: &str, body: &str) -> Result<Outcome, GitError> {
	let message = commit_message(summary, body)?;
	let before = rev(repo, "HEAD")?;
	if before.is_none() {
		return Err(GitError::Invalid(tr!("error.no-reword-commit").into_owned()));
	}
	let mut args = vec!["commit", "--amend", "--only", "--allow-empty", "-F", "-"];
	if repo.config.sign_commits {
		args.push("-S");
	}
	git_input(repo, &args, Some(message.as_bytes()))?;
	let record = head_record(repo, before, "reword", ResetMode::Soft)?;
	Ok(Outcome { message: tr!("outcome.reworded").into_owned(), record, commit: None })
}

/// Records `HEAD`'s move from `before` when it moved.
fn head_record(
	repo: &Repo,
	before: Option<Oid>,
	label: &str,
	mode: ResetMode,
) -> Result<Option<Record>, GitError> {
	let after = rev(repo, "HEAD")?;
	Ok(match (before, after) {
		(Some(before), Some(after)) if before != after => {
			Some(Record::Head { before, after, mode, label: label.to_owned() })
		},
		_ => None,
	})
}

#[derive(Clone, Copy)]
enum HeadMove {
	FastForward,
	Merge,
	Rebase,
	CherryPick,
	Revert,
	Reset,
	Pull,
}

impl HeadMove {
	const fn record_label(self) -> &'static str {
		match self {
			Self::FastForward => "fast-forward",
			Self::Merge => "merge",
			Self::Rebase => "rebase",
			Self::CherryPick => "cherry-pick",
			Self::Revert => "revert",
			Self::Reset => "reset",
			Self::Pull => "pull",
		}
	}
}

/// Runs `args`, recording `HEAD`'s move under `kind` with `mode`.
fn head_move(
	repo: &Repo,
	args: &[&str],
	kind: HeadMove,
	mode: ResetMode,
) -> Result<Outcome, GitError> {
	let before = rev(repo, "HEAD")?;
	git(repo, args)?;
	let record = head_record(repo, before, kind.record_label(), mode)?;
	let message = match (kind, &record) {
		(HeadMove::FastForward, Some(Record::Head { after, .. })) => {
			tr!("outcome.fast-forward-moved", id = short(after))
		},
		(HeadMove::FastForward, _) => tr!("outcome.fast-forward-current").into_owned(),
		(HeadMove::Merge, Some(Record::Head { after, .. })) => {
			tr!("outcome.merge-moved", id = short(after))
		},
		(HeadMove::Merge, _) => tr!("outcome.merge-current").into_owned(),
		(HeadMove::Rebase, Some(Record::Head { after, .. })) => {
			tr!("outcome.rebase-moved", id = short(after))
		},
		(HeadMove::Rebase, _) => tr!("outcome.rebase-current").into_owned(),
		(HeadMove::CherryPick, Some(Record::Head { after, .. })) => {
			tr!("outcome.cherry-pick-moved", id = short(after))
		},
		(HeadMove::CherryPick, _) => tr!("outcome.cherry-pick-current").into_owned(),
		(HeadMove::Revert, Some(Record::Head { after, .. })) => {
			tr!("outcome.revert-moved", id = short(after))
		},
		(HeadMove::Revert, _) => tr!("outcome.revert-current").into_owned(),
		(HeadMove::Reset, Some(Record::Head { after, .. })) => {
			tr!("outcome.reset-moved", id = short(after))
		},
		(HeadMove::Reset, _) => tr!("outcome.reset-current").into_owned(),
		(HeadMove::Pull, Some(Record::Head { after, .. })) => {
			tr!("outcome.pull-moved", id = short(after))
		},
		(HeadMove::Pull, _) => tr!("outcome.pull-current").into_owned(),
	};
	Ok(Outcome { message, record, commit: None })
}

/// [`head_move`] (hard) for `args`, `-S` when signing commits, then `rev`.
fn signed_move(repo: &Repo, args: &[&str], rev: &str, kind: HeadMove) -> Result<Outcome, GitError> {
	let mut all = args.to_vec();
	if repo.config.sign_commits {
		all.push("-S");
	}
	all.push(operand(rev)?);
	head_move(repo, &all, kind, ResetMode::Hard)
}

/// Checks out a local branch, or the local branch tracking remote branch
/// `name` (created when missing).
fn checkout(repo: &Repo, name: &str) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-branch-name")?)?;
	let previous = previous_head(repo);
	let target = if local_exists(repo, name)? {
		git(repo, &["switch", "--", name])?;
		name.to_owned()
	} else if let Some(local) = remote_branch_local(repo, name)? {
		let branch = operand(&local)?;
		if local_exists(repo, branch)? {
			git(repo, &["switch", "--", branch])?;
		} else {
			git(repo, &["switch", "-c", branch, "--track", "--", name])?;
		}
		local
	} else {
		return Err(GitError::Invalid(tr!("error.unknown-branch", name = name)));
	};
	let message = tr!("outcome.checkout", target = &target);
	let record = previous.map(|previous| Record::Checkout { previous, target });
	Ok(Outcome { message, record, commit: None })
}

/// The local name for remote-tracking branch `name` (`origin/x` → `x`),
/// `None` when `name` is not one.
fn remote_branch_local(repo: &Repo, name: &str) -> Result<Option<String>, GitError> {
	if !exists(repo, &format!("refs/remotes/{name}"))? {
		return Ok(None);
	}
	let remotes = repo.git(&["remote"])?;
	let local = remotes
		.lines()
		.map(str::trim)
		.filter_map(|remote| name.strip_prefix(remote)?.strip_prefix('/'))
		.min_by_key(|local| local.len())
		.map(str::to_owned);
	Ok(local)
}

/// Detaches `HEAD` at `rev`.
fn checkout_detached(repo: &Repo, rev_spec: &str) -> Result<Outcome, GitError> {
	let rev_spec = operand(required(rev_spec, "error.empty-commit")?)?;
	let previous = previous_head(repo);
	git(repo, &["switch", "--detach", "--", rev_spec])?;
	let target = head_ref(repo)?;
	let message = tr!("outcome.checkout-detached", target = short(&target));
	let record = previous.map(|previous| Record::Checkout { previous, target });
	Ok(Outcome { message, record, commit: None })
}

/// Creates branch `name` at `at` (or `HEAD`) and checks it out.
fn create_branch(repo: &Repo, name: &str, at: Option<&str>) -> Result<Outcome, GitError> {
	let name = ref_name(repo, name, "branch")?;
	let previous = previous_head(repo);
	if let Some(at) = at {
		git(repo, &["switch", "-c", name, "--", operand(at)?])?;
	} else {
		git(repo, &["switch", "-c", name])?;
	}
	let record = match (previous, rev(repo, "HEAD")?) {
		(Some(previous), Some(target)) => {
			Some(Record::BranchCreate { branch: name.to_owned(), target, previous })
		},
		_ => None,
	};
	Ok(Outcome { message: tr!("outcome.created-branch", name = name), record, commit: None })
}

/// Renames local branch `from` to `to`.
fn rename_branch(repo: &Repo, from: &str, to: &str) -> Result<Outcome, GitError> {
	let from = operand(required(from, "error.empty-branch-name")?)?;
	let to = ref_name(repo, to, "branch")?;
	git(repo, &["branch", "-m", "--", from, to])?;
	Ok(Outcome {
		message: tr!("outcome.renamed", from = from, to = to),
		record:  Some(Record::BranchRename { from: from.to_owned(), to: to.to_owned() }),
		commit:  None,
	})
}

/// What [`delete_branches`] deleted: each branch with its tip, then the
/// upstreams of those that had one.
type Deleted = (Vec<(String, Oid)>, Vec<Upstream>);

/// Deletes local branches `names` (merged or not) in one `git branch -D`;
/// returns each deleted branch with its tip, in `names` order, and the
/// upstreams of those that had one (git drops them with the branch).
///
/// Every name is checked first, so a refusal deletes nothing (git itself
/// would delete the others and fail on the refused one).
///
/// # Errors
/// [`GitError::Invalid`] for an empty name, a missing branch, or one checked
/// out in any worktree (this one included); the git error.
pub fn delete_branches<'a>(
	repo: &Repo,
	names: impl IntoIterator<Item = &'a str>,
) -> Result<Deleted, GitError> {
	let names = names
		.into_iter()
		.map(|name| operand(required(name, "error.empty-branch-name")?))
		.collect::<Result<Vec<_>, _>>()?;
	if names.is_empty() {
		return Ok((Vec::new(), Vec::new()));
	}
	let held = crate::read::checked_out(repo)?;
	if let Some(name) = names.iter().find(|name| held.iter().any(|h| h == *name)) {
		return Err(GitError::Invalid(tr!("error.delete-checked-out", name = *name)));
	}
	// One `for-each-ref` for every tip: a pattern also matches the refs under
	// it (`refs/heads/a` → `refs/heads/a/b`), so lookups are exact.
	let patterns: Vec<String> = names
		.iter()
		.map(|name| format!("refs/heads/{name}"))
		.collect();
	let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
	args.extend(patterns.iter().map(String::as_str));
	let out = repo.git(&args)?;
	let tips: Vec<(&str, &str)> = out
		.lines()
		.filter_map(|line| line.strip_prefix("refs/heads/")?.split_once(' '))
		.collect();
	let deleted = names
		.iter()
		.map(|&name| {
			tips
				.iter()
				.find(|(branch, _)| *branch == name)
				.map(|(_, tip)| (name.to_owned(), (*tip).to_owned()))
				.ok_or_else(|| GitError::Invalid(tr!("error.unknown-branch", name = name)))
		})
		.collect::<Result<Vec<_>, _>>()?;
	let upstreams = upstreams(repo, &names);
	let mut args = vec!["branch", "-D", "--"];
	args.extend(&names);
	git(repo, &args)?;
	Ok((deleted, upstreams))
}

/// The upstreams (`branch.<name>.remote` and `.merge`) of the local
/// branches `names` that have both, in `names` order. Best effort: config
/// git cannot read records none (exit 1 also means none is set).
fn upstreams(repo: &Repo, names: &[&str]) -> Vec<Upstream> {
	let config = repo
		.git(&["config", "--get-regexp", r"^branch\..*\.(remote|merge)$"])
		.unwrap_or_default();
	// `branch.<name>.<key> <value>`: the name keeps its case and may hold dots.
	let value = |name: &str, key: &str| {
		let want = format!("branch.{name}.{key}");
		config.lines().find_map(|line| {
			let (k, v) = line.split_once(' ')?;
			(k == want).then(|| v.to_owned())
		})
	};
	names
		.iter()
		.filter_map(|&name| {
			Some(Upstream {
				branch: name.to_owned(),
				remote: value(name, "remote")?,
				merge:  value(name, "merge")?,
			})
		})
		.collect()
}

/// Fast-forwards local branch `target` to `source`: a merge when `target` is
/// checked out, else an in-place `git fetch . source:target`.
fn fast_forward_to(repo: &Repo, source: &str, target: &str) -> Result<Outcome, GitError> {
	let source = operand(required(source, "error.empty-source")?)?;
	let target = operand(required(target, "error.empty-branch-name")?)?;
	if current_branch(repo)?.as_deref() == Some(target) {
		return head_move(
			repo,
			&["merge", "--ff-only", "--", source],
			HeadMove::FastForward,
			ResetMode::Hard,
		);
	}
	let full = repo.git(&["rev-parse", "--symbolic-full-name", source])?;
	let full = Some(full.trim())
		.filter(|full| !full.is_empty())
		.unwrap_or(source);
	let refspec = format!("{full}:refs/heads/{target}");
	git(repo, &["fetch", "--", ".", &refspec])?;
	Ok(toast(tr!("outcome.fast-forward-to", target = target, source = source)))
}

/// Creates a lightweight, annotated or (per [`GitConfig::sign_tags`])
/// signed tag.
fn create_tag(
	repo: &Repo,
	name: &str,
	at: &str,
	message: Option<&str>,
) -> Result<Outcome, GitError> {
	let name = ref_name(repo, name, "tag")?;
	let at = operand(required(at, "error.empty-commit")?)?;
	let message = message.map(str::trim).filter(|message| !message.is_empty());
	let mut args = vec!["tag"];
	if repo.config.sign_tags {
		args.extend(["-s", "-m", message.unwrap_or(name)]);
	} else if let Some(message) = message {
		args.extend(["-a", "-m", message]);
	}
	args.extend(["--", name, at]);
	git(repo, &args)?;
	Ok(toast(tr!("outcome.created-tag", name = name)))
}

/// Stashes tracked and untracked changes.
fn stash(repo: &Repo, message: Option<&str>) -> Result<Outcome, GitError> {
	let mut args = vec!["stash", "push", "--include-untracked"];
	let message = message.map(str::trim).filter(|message| !message.is_empty());
	if let Some(message) = message {
		args.extend(["-m", message]);
	}
	let out = git(repo, &args)?;
	if out.contains("No local changes to save") {
		return Ok(toast(tr!("outcome.nothing-to-stash")));
	}
	Ok(toast(tr!("outcome.stashed")))
}

/// `git stash <verb> stash@{index}`.
fn stash_entry(repo: &Repo, verb: &str, index: usize, message: &str) -> Result<Outcome, GitError> {
	let entry = format!("stash@{{{index}}}");
	git(repo, &["stash", verb, &entry])?;
	Ok(toast(tr!(message, entry = entry)))
}

/// `git fetch --all [--prune]`.
fn fetch(repo: &Repo, prune: bool) -> Result<Outcome, GitError> {
	let mut args = vec!["fetch", "--all"];
	if prune {
		args.push("--prune");
	}
	simple(repo, &args, tr!("outcome.fetched"))
}

/// Integrates the upstream per `mode`.
fn pull(repo: &Repo, mode: PullMode) -> Result<Outcome, GitError> {
	let flags: &[&str] = match mode {
		PullMode::FetchAll => return fetch(repo, false),
		PullMode::FastForward => &["--ff", "--no-edit"],
		PullMode::FastForwardOnly => &["--ff-only"],
		PullMode::Rebase => &["--rebase"],
	};
	let mut args = vec!["pull"];
	args.extend_from_slice(flags);
	if repo.config.sign_commits && mode != PullMode::FastForwardOnly {
		args.push("-S");
	}
	head_move(repo, &args, HeadMove::Pull, ResetMode::Hard)
}

/// Pushes the current branch to its upstream, or to the default remote
/// under the same name, setting the upstream.
fn push(repo: &Repo, force: bool) -> Result<Outcome, GitError> {
	let branch = current_branch(repo)?
		.ok_or_else(|| GitError::Invalid(tr!("error.detached-push").into_owned()))?;
	let remote = config_value(repo, &format!("branch.{branch}.remote"))?;
	let merge = config_value(repo, &format!("branch.{branch}.merge"))?;
	let mut args = vec!["push"];
	if force {
		args.push("--force-with-lease");
	}
	let (remote, refspec) = match (remote, merge) {
		(Some(remote), Some(merge)) if remote != "." => (remote, format!("HEAD:{merge}")),
		_ => {
			args.push("-u");
			(default_remote(repo)?, format!("HEAD:refs/heads/{branch}"))
		},
	};
	args.extend(["--", operand(&remote)?, &refspec]);
	simple(repo, &args, tr!("outcome.pushed", branch = &branch, remote = &remote))
}

/// `origin`, else the only remote.
fn default_remote(repo: &Repo) -> Result<String, GitError> {
	let remotes = repo.git(&["remote"])?;
	let remotes: Vec<&str> = remotes
		.lines()
		.map(str::trim)
		.filter(|r| !r.is_empty())
		.collect();
	match remotes.as_slice() {
		_ if remotes.contains(&"origin") => Ok(String::from("origin")),
		[only] => Ok((*only).to_owned()),
		[] => Err(GitError::Invalid(tr!("error.no-remote").into_owned())),
		_ => Err(GitError::Invalid(tr!("error.no-upstream").into_owned())),
	}
}

/// The current branch's upstream remote, else [`default_remote`].
fn upstream_remote(repo: &Repo) -> Result<String, GitError> {
	if let Some(branch) = current_branch(repo)?
		&& let Some(remote) = config_value(repo, &format!("branch.{branch}.remote"))?
		&& remote != "."
	{
		return Ok(remote);
	}
	default_remote(repo)
}

/// Adds remote `name` (with a distinct push URL when given) and fetches it.
fn add_remote(
	repo: &Repo,
	name: &str,
	url: &str,
	push_url: Option<&str>,
) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-remote-name")?)?;
	let url = required(url, "error.empty-remote-url")?;
	git(repo, &["remote", "add", "--", name, url])?;
	if let Some(push_url) = push_url.map(str::trim).filter(|url| !url.is_empty()) {
		git(repo, &["remote", "set-url", "--push", "--", name, push_url])?;
	}
	git(repo, &["fetch", "--", name])?;
	Ok(toast(tr!("outcome.added-remote", name = name)))
}

/// Writes commit `id` as a mailbox patch to `dest`.
fn save_patch(repo: &Repo, id: &str, dest: &Path) -> Result<Outcome, GitError> {
	let id = operand(required(id, "error.empty-commit")?)?;
	let patch = repo.git_bytes(&["format-patch", "-1", "--stdout", id, "--"], None)?;
	std::fs::write(dest, patch)?;
	Ok(toast(tr!("outcome.saved-patch", path = stencil_i18n::Arg::display(&dest.display()))))
}

/// Writes the changes of `scope` under `path` to `dest`
/// ([`crate::diff::patch_under`]).
fn save_changes(repo: &Repo, scope: &Scope, path: &str, dest: &Path) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	std::fs::write(dest, crate::diff::patch_under(repo, scope, path)?)?;
	Ok(toast(tr!("outcome.saved-patch", path = stencil_i18n::Arg::display(&dest.display()))))
}

/// The operation git is in the middle of, from the marker files in the git
/// directory.
fn in_progress(repo: &Repo) -> Result<Option<OperationKind>, GitError> {
	let dir = repo.git_dir()?;
	let kind = if dir.join("rebase-merge").is_dir() || dir.join("rebase-apply").is_dir() {
		Some(OperationKind::Rebase)
	} else if dir.join("MERGE_HEAD").is_file() {
		Some(OperationKind::Merge)
	} else if dir.join("CHERRY_PICK_HEAD").is_file() {
		Some(OperationKind::CherryPick)
	} else if dir.join("REVERT_HEAD").is_file() {
		Some(OperationKind::Revert)
	} else {
		None
	};
	Ok(kind)
}

/// Continues (`proceed`) or aborts the in-progress operation.
fn resume(repo: &Repo, proceed: bool) -> Result<Outcome, GitError> {
	let kind = in_progress(repo)?
		.ok_or_else(|| GitError::Invalid(tr!("error.no-operation").into_owned()))?;
	let name = kind.as_str();
	if !proceed {
		git(repo, &[name, "--abort"])?;
		return Ok(toast(tr!("outcome.aborted", operation = kind.label())));
	}
	if kind == OperationKind::Merge {
		let mut args = vec!["commit", "--no-edit"];
		if repo.config.sign_commits {
			args.push("-S");
		}
		git(repo, &args)?;
	} else {
		git(repo, &[name, "--continue"])?;
	}
	Ok(toast(tr!("outcome.continued", operation = kind.label())))
}

/// `git lfs <op>` (`push --all` to the upstream remote).
fn lfs(repo: &Repo, op: LfsOp) -> Result<Outcome, GitError> {
	let command = match op {
		LfsOp::Checkout => "git lfs checkout",
		LfsOp::Pull => "git lfs pull",
		LfsOp::Push => "git lfs push",
		LfsOp::Prune => "git lfs prune",
	};
	let message = tr!("outcome.lfs-finished", command = command);
	if op == LfsOp::Push {
		let remote = upstream_remote(repo)?;
		return simple(repo, &["lfs", "push", "--all", "--", operand(&remote)?], message);
	}
	simple(repo, &["lfs", op.as_str()], message)
}

/// `git lfs track|untrack <pattern>`.
fn lfs_pattern(repo: &Repo, verb: &str, pattern: &str, message: &str) -> Result<Outcome, GitError> {
	let pattern = required(pattern, "error.empty-lfs-pattern")?;
	simple(repo, &["lfs", verb, "--", pattern], tr!(message, pattern = pattern))
}

/// `git sparse-checkout set` with whitespace-separated paths (disables when
/// there are none).
fn sparse_set(repo: &Repo, paths: &str) -> Result<Outcome, GitError> {
	let mut paths = paths.split_whitespace();
	let Some(first) = paths.next() else {
		return simple(repo, &["sparse-checkout", "disable"], tr!("outcome.disabled-sparse"));
	};
	let mut args = vec!["sparse-checkout", "set", "--", first];
	args.extend(paths);
	simple(repo, &args, tr!("outcome.updated-sparse"))
}

#[cfg(test)]
pub mod tests {
	use std::{
		path::{Path, PathBuf},
		sync::atomic::{AtomicUsize, Ordering},
	};

	use super::*;
	use crate::GitConfig;

	/// Distinguishes temp repositories created by one test process.
	static NEXT: AtomicUsize = AtomicUsize::new(0);

	/// A throwaway repository on `main` under the temp dir, removed on drop.
	pub struct TempRepo {
		/// The directory holding the worktree (and any bare remotes).
		pub dir:  PathBuf,
		/// The worktree.
		pub repo: Repo,
	}

	impl TempRepo {
		/// An empty repository with a test identity and signing off.
		pub fn new() -> Self {
			let dir = std::env::temp_dir().join(format!(
				"git-ops-{}-{}",
				std::process::id(),
				NEXT.fetch_add(1, Ordering::Relaxed)
			));
			let _ = std::fs::remove_dir_all(&dir);
			let work = dir.join("work tree");
			let root = init(&GitConfig::default(), &work, "main").unwrap();
			let repo = Repo { root, config: GitConfig::default() };
			let this = Self { dir, repo };
			configure(&this.repo.root);
			this
		}

		/// A repository with one commit of `a.txt`.
		pub fn with_commit() -> Self {
			let this = Self::new();
			this.write("a.txt", "one\n");
			this.commit("first");
			this
		}

		/// Runs git in the worktree, panicking on failure.
		pub fn git(&self, args: &[&str]) -> String {
			self
				.repo
				.git(args)
				.unwrap_or_else(|e| panic!("git {args:?}: {e}"))
		}

		/// Writes a worktree file (creating directories).
		pub fn write(&self, path: &str, content: &str) {
			let file = self.repo.root.join(path);
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(file, content).unwrap();
		}

		/// Reads a worktree file.
		pub fn read(&self, path: &str) -> Option<String> {
			std::fs::read_to_string(self.repo.root.join(path)).ok()
		}

		/// Stages everything and commits; returns the new id.
		pub fn commit(&self, message: &str) -> Oid {
			self.git(&["add", "-A"]);
			self.git(&["commit", "-q", "-m", message]);
			self.head()
		}

		/// The commit `spec` resolves to.
		pub fn rev(&self, spec: &str) -> Oid {
			self.git(&["rev-parse", spec]).trim().to_owned()
		}

		/// `HEAD`'s commit.
		pub fn head(&self) -> Oid {
			self.rev("HEAD")
		}

		/// The checked-out branch (`None` when detached).
		pub fn branch(&self) -> Option<String> {
			current_branch(&self.repo).unwrap()
		}

		/// Paths in `git diff --cached`.
		pub fn staged(&self) -> Vec<String> {
			self
				.git(&["diff", "--cached", "--name-only"])
				.lines()
				.map(str::to_owned)
				.collect()
		}

		/// Runs `op`, panicking on failure.
		pub fn exec(&self, op: Op) -> Outcome {
			execute(&self.repo, &op).unwrap_or_else(|e| panic!("{op:?}: {e}"))
		}

		/// A bare repository added as `origin`, with `main` pushed and
		/// tracked.
		pub fn with_origin(&self) -> PathBuf {
			let bare = self.dir.join("origin.git");
			let bare_arg = bare.to_string_lossy().into_owned();
			let mut command = base_command(&self.repo.config).unwrap();
			command.args(["init", "-q", "--bare", "-b", "main", &bare_arg]);
			run(command, "git", &[], None).unwrap();
			self.git(&["remote", "add", "origin", &bare_arg]);
			self.git(&["push", "-q", "-u", "origin", "main"]);
			bare
		}

		/// A second clone of `origin` (another developer).
		pub fn other_clone(&self, origin: &Path) -> Self {
			let dir = self
				.dir
				.join(format!("other-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
			let root = clone(&GitConfig::default(), &origin.to_string_lossy(), &dir).unwrap();
			configure(&root);
			// The clone lives inside `self.dir`; an empty `dir` keeps drop from
			// removing anything twice.
			Self { dir: PathBuf::new(), repo: Repo { root, config: GitConfig::default() } }
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			if !self.dir.is_empty() {
				let _ = std::fs::remove_dir_all(&self.dir);
			}
		}
	}

	/// Test identity and no signing or hooks, whatever the user's global
	/// config says.
	fn configure(root: &Path) {
		let repo = Repo { root: root.to_path_buf(), config: GitConfig::default() };
		for (key, value) in [
			("user.name", "Test"),
			("user.email", "test@example.com"),
			("commit.gpgsign", "false"),
			("tag.gpgsign", "false"),
			("core.hooksPath", "/dev/null"),
			("pull.rebase", "false"),
			("fetch.prune", "false"),
		] {
			repo.git(&["config", key, value]).unwrap();
		}
	}

	#[test]
	fn commit_amend_and_reword() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("b.txt", "b\n");
		t.exec(Op::Stage(vec![String::from("b.txt")]));
		let op = Op::Commit {
			summary: String::from("add b"),
			body:    String::from("why\n"),
			amend:   false,
			push:    false,
		};
		let outcome = t.exec(op);
		let second = t.head();
		assert_eq!(t.git(&["log", "-1", "--format=%B"]).trim_end(), "add b\n\nwhy");
		assert_eq!(
			outcome.record,
			Some(Record::Head {
				before: first.clone(),
				after:  second,
				mode:   ResetMode::Soft,
				label:  String::from("commit"),
			})
		);

		t.write("c.txt", "c\n");
		t.exec(Op::Stage(vec![String::from("c.txt")]));
		let op = Op::Commit {
			summary: String::from("add b and c"),
			body:    String::new(),
			amend:   true,
			push:    false,
		};
		let amended = t.exec(op);
		assert_eq!(t.rev("HEAD^"), first);
		assert!(t.git(&["ls-tree", "--name-only", "HEAD"]).contains("c.txt"));
		assert!(matches!(amended.record, Some(Record::Head { ref label, .. }) if label == "amend"));

		// Staged changes stay staged and out of the reworded commit.
		t.write("a.txt", "changed\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		let tree = t.rev(concat!("HEAD^", "{tree}"));
		t.exec(Op::Reword { summary: String::from("reworded"), body: String::from("body") });
		assert_eq!(t.git(&["log", "-1", "--format=%B"]).trim_end(), "reworded\n\nbody");
		assert_eq!(t.rev(concat!("HEAD^", "{tree}")), tree);
		assert_eq!(t.staged(), ["a.txt"]);
	}

	#[test]
	fn empty_summary_is_rejected() {
		let t = TempRepo::with_commit();
		let op = Op::Commit {
			summary: String::from("  "),
			body:    String::new(),
			amend:   false,
			push:    false,
		};
		assert!(matches!(execute(&t.repo, &op), Err(GitError::Invalid(_))));
	}

	#[test]
	fn untrack_removes_from_the_index_only() {
		let paths = [String::from("a.txt"), String::from("-dir/x*")];
		assert_eq!(untrack_args(&paths), [
			"--literal-pathspecs",
			"rm",
			"--cached",
			"-r",
			"-q",
			"--",
			"a.txt",
			"-dir/x*"
		]);

		let t = TempRepo::with_commit();
		t.write("dir/b.txt", "b\n");
		t.exec(Op::StageAll);
		t.commit("b");
		t.exec(Op::Untrack(vec![String::from("a.txt"), String::from("dir")]));
		assert_eq!(t.git(&["ls-files"]).trim(), "");
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("dir/b.txt").as_deref(), Some("b\n"));
		assert!(matches!(
			execute(&t.repo, &Op::Untrack(vec![String::from(" ")])),
			Err(GitError::Invalid(_))
		));
	}

	#[test]
	fn first_commit_has_no_record() {
		let t = TempRepo::new();
		t.write("a.txt", "a\n");
		t.exec(Op::StageAll);
		let op = Op::Commit {
			summary: String::from("root"),
			body:    String::new(),
			amend:   false,
			push:    false,
		};
		assert_eq!(t.exec(op).record, None);
		assert_eq!(t.git(&["log", "--format=%s"]).trim(), "root");
	}

	#[test]
	fn commit_and_push() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		t.write("b.txt", "b\n");
		t.exec(Op::StageAll);
		let op = Op::Commit {
			summary: String::from("b"),
			body:    String::new(),
			amend:   false,
			push:    true,
		};
		let outcome = t.exec(op);
		assert!(outcome.message.ends_with("and pushed"), "{}", outcome.message);
		assert_eq!(
			outcome.commit,
			Some(crate::ops::CommitOutcome { id: t.head(), amend: false, push: Some(true) })
		);
		let bare = Repo { root: origin, config: GitConfig::default() };
		assert_eq!(bare.git(&["rev-parse", "main"]).unwrap().trim(), t.head());
	}

	#[test]
	fn stage_unstage_on_unborn_and_born_head() {
		let t = TempRepo::new();
		t.write("new file.txt", "x\n");
		t.exec(Op::Stage(vec![String::from("new file.txt")]));
		assert_eq!(t.staged(), ["new file.txt"]);
		t.exec(Op::Unstage(vec![String::from("new file.txt")]));
		assert!(t.staged().is_empty());
		t.exec(Op::StageAll);
		t.exec(Op::UnstageAll);
		assert!(t.staged().is_empty());

		let t = TempRepo::with_commit();
		std::fs::remove_file(t.repo.root.join("a.txt")).unwrap();
		t.write("b*.txt", "literal\n");
		t.write("bb.txt", "other\n");
		t.exec(Op::Stage(vec![String::from("a.txt"), String::from("b*.txt")]));
		assert_eq!(t.staged(), ["a.txt", "b*.txt"]);
		t.exec(Op::Unstage(vec![String::from("a.txt")]));
		assert_eq!(t.staged(), ["b*.txt"]);
	}

	#[test]
	fn checkout_local_remote_and_detached() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.git(&["branch", "feature"]);
		let outcome = t.exec(Op::Checkout(String::from("feature")));
		assert_eq!(t.branch().as_deref(), Some("feature"));
		assert_eq!(
			outcome.record,
			Some(Record::Checkout {
				previous: String::from("main"),
				target:   String::from("feature"),
			})
		);

		t.with_origin();
		t.git(&["push", "-q", "origin", "feature:topic"]);
		t.git(&["fetch", "-q", "origin"]);
		t.exec(Op::Checkout(String::from("origin/topic")));
		assert_eq!(t.branch().as_deref(), Some("topic"));
		assert_eq!(t.git(&["rev-parse", "--abbrev-ref", "topic@{u}"]).trim(), "origin/topic");
		// Again: the existing local branch is reused.
		t.exec(Op::Checkout(String::from("main")));
		t.exec(Op::Checkout(String::from("origin/topic")));
		assert_eq!(t.branch().as_deref(), Some("topic"));

		t.write("a.txt", "two\n");
		t.commit("second");
		let outcome = t.exec(Op::CheckoutDetached(first.clone()));
		assert_eq!(t.branch(), None);
		assert_eq!(t.head(), first);
		assert_eq!(
			outcome.record,
			Some(Record::Checkout { previous: String::from("topic"), target: first })
		);

		let missing = execute(&t.repo, &Op::Checkout(String::from("nope")));
		assert!(matches!(missing, Err(GitError::Invalid(_))));
	}

	#[test]
	fn option_shaped_operands_are_rejected_without_changing_the_repository() {
		let t = TempRepo::with_commit();
		let head = t.head();
		let origin = t.with_origin();
		t.git(&["branch", "feature"]);
		t.git(&["tag", "v1"]);
		let flag = || String::from("--quiet");
		let ops = [
			Op::RebaseOnto { source: "feature".into(), target: flag() },
			Op::RebaseOnto { source: flag(), target: "main".into() },
			Op::Rebase(flag()),
			Op::FastForward(flag()),
			Op::FastForwardTo { source: flag(), target: "feature".into() },
			Op::Merge(flag()),
			Op::CherryPick("--continue".into()),
			Op::Revert("--abort".into()),
			Op::Reset { to: "--hard".into(), mode: ResetMode::Soft },
			Op::CheckoutDetached(" --quiet".into()),
			Op::CreateBranch { name: "new".into(), at: Some(flag()) },
			Op::RenameBranch { from: "-f".into(), to: "new".into() },
			Op::CreateTag { name: "new".into(), at: flag(), message: None },
			Op::DeleteTag(flag()),
			Op::DeleteRemoteBranch { remote: flag(), name: "main".into() },
			Op::DeleteRemoteBranch { remote: "origin".into(), name: flag() },
			Op::PushTag { remote: flag(), name: "v1".into() },
			Op::AddRemote {
				name:     flag(),
				url:      origin.to_string_lossy().into(),
				push_url: None,
			},
			Op::SavePatch { id: flag(), dest: t.dir.join("out.patch") },
		];
		t.write("a.txt", "keep this edit\n");
		for op in ops {
			let result = execute(&t.repo, &op);
			assert!(matches!(result, Err(GitError::Invalid(_))), "{op:?}: {result:?}");
		}
		assert_eq!(t.branch().as_deref(), Some("main"));
		assert_eq!(t.head(), head);
		assert_eq!(t.read("a.txt").as_deref(), Some("keep this edit\n"));
		assert_eq!(
			t.git(&["for-each-ref", "--format=%(refname)", "refs/heads", "refs/tags"]),
			"refs/heads/feature\nrefs/heads/main\nrefs/tags/v1\n"
		);
		assert!(!t.dir.join("out.patch").exists());
	}

	#[test]
	fn create_rename_delete_branch() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		t.commit("second");
		let outcome = t.exec(Op::CreateBranch { name: String::from("x"), at: Some(first.clone()) });
		assert_eq!(t.branch().as_deref(), Some("x"));
		assert_eq!(t.head(), first);
		assert_eq!(
			outcome.record,
			Some(Record::BranchCreate {
				branch:   String::from("x"),
				target:   first.clone(),
				previous: String::from("main"),
			})
		);
		let bad = execute(&t.repo, &Op::CreateBranch { name: String::from("a..b"), at: None });
		assert!(matches!(bad, Err(GitError::Invalid(_))));

		t.exec(Op::RenameBranch { from: String::from("x"), to: String::from("y") });
		assert_eq!(t.branch().as_deref(), Some("y"));
		let current = execute(&t.repo, &Op::DeleteBranches(vec![String::from("y")]));
		assert!(matches!(current, Err(GitError::Invalid(_))));
		t.exec(Op::Checkout(String::from("main")));
		let outcome = t.exec(Op::DeleteBranches(vec![String::from("y")]));
		assert!(!local_exists(&t.repo, "y").unwrap());
		assert_eq!(outcome.message, "Deleted y");
		assert_eq!(
			outcome.record,
			Some(Record::BranchDelete {
				branches:  vec![(String::from("y"), first)],
				upstreams: Vec::new(),
			})
		);
	}

	#[test]
	fn delete_branches_all_or_none() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		let second = t.commit("second");
		t.git(&["branch", "feature/a", &first]);
		t.git(&["branch", "feature/ab"]);
		let wt = t.dir.join("linked");
		t.git(&["worktree", "add", "-q", "-b", "feature/wt", &wt.to_string_lossy()]);

		// A branch checked out in a linked worktree, or a missing one, refuses
		// the whole batch before git deletes the rest. `feature` is only a
		// folder: its `for-each-ref` pattern matches the branches under it.
		for refused in ["feature/wt", "feature"] {
			let names = vec![String::from("feature/ab"), String::from(refused)];
			let result = execute(&t.repo, &Op::DeleteBranches(names));
			assert!(matches!(result, Err(GitError::Invalid(_))), "{refused}: {result:?}");
			assert!(local_exists(&t.repo, "feature/ab").unwrap(), "{refused}");
		}

		let names = vec![String::from("feature/a"), String::from("feature/ab")];
		let outcome = t.exec(Op::DeleteBranches(names));
		assert_eq!(outcome.message, "Deleted 2 branches");
		assert_eq!(
			outcome.record,
			Some(Record::BranchDelete {
				branches:  vec![
					(String::from("feature/a"), first),
					(String::from("feature/ab"), second),
				],
				upstreams: Vec::new(),
			})
		);
		assert!(!local_exists(&t.repo, "feature/a").unwrap());
		assert!(!local_exists(&t.repo, "feature/ab").unwrap());
	}

	#[test]
	fn fast_forward_merge_and_rebase() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.git(&["switch", "-q", "-c", "f"]);
		t.write("f.txt", "f\n");
		let f = t.commit("f");
		t.git(&["switch", "-q", "main"]);
		let outcome = t.exec(Op::FastForward(String::from("f")));
		assert_eq!(t.head(), f);
		assert!(matches!(outcome.record, Some(Record::Head { ref before, .. }) if *before == base));

		// In place: `g` is not checked out.
		t.git(&["branch", "g", &base]);
		assert_eq!(
			t.exec(Op::FastForwardTo { source: String::from("main"), target: String::from("g") })
				.record,
			None
		);
		assert_eq!(t.rev("g"), f);
		assert_eq!(t.branch().as_deref(), Some("main"));

		// A real merge of diverged branches.
		t.git(&["switch", "-q", "-c", "m"]);
		t.write("m.txt", "m\n");
		t.commit("m");
		t.git(&["switch", "-q", "main"]);
		t.write("main.txt", "main\n");
		let main = t.commit("main");
		let merged = t.exec(Op::Merge(String::from("m")));
		assert_eq!(t.rev("HEAD^1"), main);
		assert_eq!(t.rev("HEAD^2"), t.rev("m"));
		assert!(matches!(merged.record, Some(Record::Head { mode: ResetMode::Hard, .. })));

		// Rebase the current branch.
		t.git(&["switch", "-q", "-c", "r", &base]);
		t.write("r.txt", "r\n");
		t.commit("r");
		t.exec(Op::Rebase(String::from("main")));
		assert_eq!(t.rev("HEAD^"), t.rev("main"));

		// Rebase another branch onto main: leaves it checked out.
		t.git(&["switch", "-q", "-c", "s", &base]);
		t.write("s.txt", "s\n");
		t.commit("s");
		t.git(&["switch", "-q", "main"]);
		t.exec(Op::RebaseOnto { source: String::from("s"), target: String::from("main") });
		assert_eq!(t.branch().as_deref(), Some("s"));
		assert_eq!(t.rev("s^"), t.rev("main"));
	}

	#[test]
	fn cherry_pick_and_revert() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "other"]);
		t.write("pick.txt", "pick\n");
		let pick = t.commit("pick");
		t.git(&["switch", "-q", "main"]);
		let outcome = t.exec(Op::CherryPick(pick));
		assert_eq!(t.read("pick.txt").as_deref(), Some("pick\n"));
		assert!(
			matches!(outcome.record, Some(Record::Head { ref label, .. }) if label == "cherry-pick")
		);

		t.write("a.txt", "changed\n");
		let change = t.commit("change");
		t.exec(Op::Revert(change));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert!(t.git(&["log", "-1", "--format=%s"]).starts_with("Revert"));
	}

	#[test]
	fn reset_modes() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		let second = t.commit("second");

		let soft = t.exec(Op::Reset { to: first.clone(), mode: ResetMode::Soft });
		assert_eq!(t.head(), first);
		assert_eq!(t.staged(), ["a.txt"]);
		assert!(
			matches!(soft.record, Some(Record::Head { mode: ResetMode::Soft, ref after, .. }) if *after == first)
		);

		t.git(&["reset", "-q", "--hard", &second]);
		t.exec(Op::Reset { to: first.clone(), mode: ResetMode::Mixed });
		assert!(t.staged().is_empty());
		assert_eq!(t.read("a.txt").as_deref(), Some("two\n"));

		t.git(&["reset", "-q", "--hard", &second]);
		t.exec(Op::Reset { to: first, mode: ResetMode::Hard });
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert!(t.git(&["status", "--porcelain"]).is_empty());
	}

	#[test]
	fn tags_create_delete_push() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let head = t.head();
		t.exec(Op::CreateTag {
			name:    String::from("light"),
			at:      head.clone(),
			message: None,
		});
		assert_eq!(t.git(&["cat-file", "-t", "refs/tags/light"]).trim(), "commit");
		let op = Op::CreateTag {
			name:    String::from("v1"),
			at:      head,
			message: Some(String::from("Release 1")),
		};
		t.exec(op);
		assert_eq!(t.git(&["cat-file", "-t", "refs/tags/v1"]).trim(), "tag");
		assert_eq!(
			t.git(&["tag", "-l", "--format=%(contents:subject)", "v1"])
				.trim(),
			"Release 1"
		);

		t.exec(Op::PushTag { remote: String::from("origin"), name: String::from("v1") });
		let bare = Repo { root: origin, config: GitConfig::default() };
		assert!(bare.git(&["tag", "-l"]).unwrap().contains("v1"));

		t.exec(Op::DeleteTag(String::from("light")));
		assert!(!t.git(&["tag", "-l"]).contains("light"));
	}

	#[test]
	fn stash_apply_pop_drop_and_file() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "dirty\n");
		t.write("new.txt", "untracked\n");
		t.exec(Op::Stash(Some(String::from("wip"))));
		assert!(t.git(&["status", "--porcelain"]).is_empty());
		assert!(t.git(&["stash", "list"]).contains("wip"));

		t.exec(Op::StashApply(0));
		assert_eq!(t.read("new.txt").as_deref(), Some("untracked\n"));
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);
		t.git(&["reset", "-q", "--hard"]);
		t.git(&["clean", "-qfd"]);

		t.exec(Op::StashPop(0));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty\n"));
		assert!(t.git(&["stash", "list"]).is_empty());

		t.exec(Op::Stash(None));
		t.exec(Op::StashDrop(0));
		assert!(t.git(&["stash", "list"]).is_empty());
		assert_eq!(t.exec(Op::Stash(None)).message, tr!("outcome.nothing-to-stash"));

		t.write("u1.txt", "1\n");
		t.write("u2.txt", "2\n");
		t.exec(Op::StashFile(String::from("u1.txt")));
		assert_eq!(t.read("u1.txt"), None);
		assert_eq!(t.read("u2.txt").as_deref(), Some("2\n"));
	}

	#[test]
	fn fetch_prunes_deleted_remote_branches() {
		let t = TempRepo::with_commit();
		t.with_origin();
		t.git(&["push", "-q", "origin", "main:gone"]);
		t.git(&["fetch", "-q", "origin"]);
		assert!(exists(&t.repo, "refs/remotes/origin/gone").unwrap());
		t.exec(Op::DeleteRemoteBranch {
			remote: String::from("origin"),
			name:   String::from("gone"),
		});
		t.git(&["update-ref", "refs/remotes/origin/gone", "HEAD"]);
		t.exec(Op::Fetch { prune: false });
		assert!(exists(&t.repo, "refs/remotes/origin/gone").unwrap());
		t.exec(Op::Fetch { prune: true });
		assert!(!exists(&t.repo, "refs/remotes/origin/gone").unwrap());
	}

	#[test]
	fn pull_fast_forward_only_and_rebase() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let other = t.other_clone(&origin);
		other.write("remote.txt", "r\n");
		let remote = other.commit("remote");
		other.git(&["push", "-q", "origin", "main"]);

		let before = t.head();
		let outcome = t.exec(Op::Pull(PullMode::FastForwardOnly));
		assert_eq!(t.head(), remote);
		assert_eq!(
			outcome.record,
			Some(Record::Head {
				before,
				after: remote,
				mode: ResetMode::Hard,
				label: String::from("pull")
			})
		);

		other.write("remote2.txt", "r\n");
		let remote2 = other.commit("remote 2");
		other.git(&["push", "-q", "origin", "main"]);
		t.write("local.txt", "l\n");
		t.commit("local");
		assert!(execute(&t.repo, &Op::Pull(PullMode::FastForwardOnly)).is_err());
		t.exec(Op::Pull(PullMode::Rebase));
		assert_eq!(t.rev("HEAD^"), remote2);
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "local");
	}

	#[test]
	fn push_sets_upstream_then_uses_it() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		t.git(&["switch", "-q", "-c", "feat"]);
		t.write("f.txt", "f\n");
		t.commit("f");
		t.exec(Op::Push { force: false });
		assert_eq!(t.git(&["rev-parse", "--abbrev-ref", "feat@{u}"]).trim(), "origin/feat");
		let bare = Repo { root: origin, config: GitConfig::default() };
		assert_eq!(bare.git(&["rev-parse", "feat"]).unwrap().trim(), t.head());

		t.write("f.txt", "g\n");
		t.commit("g");
		t.exec(Op::Push { force: false });
		assert_eq!(bare.git(&["rev-parse", "feat"]).unwrap().trim(), t.head());

		t.git(&["reset", "-q", "--hard", "HEAD^"]);
		t.write("f.txt", "h\n");
		t.commit("h");
		assert!(execute(&t.repo, &Op::Push { force: false }).is_err());
		t.git(&["fetch", "-q", "origin"]);
		t.exec(Op::Push { force: true });
		assert_eq!(bare.git(&["rev-parse", "feat"]).unwrap().trim(), t.head());
	}

	#[test]
	fn add_and_remove_remote() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let op = Op::AddRemote {
			name:     String::from("up"),
			url:      origin.to_string_lossy().into_owned(),
			push_url: Some(String::from("/elsewhere.git")),
		};
		t.exec(op);
		assert_eq!(t.git(&["remote", "get-url", "--push", "up"]).trim(), "/elsewhere.git");
		assert!(exists(&t.repo, "refs/remotes/up/main").unwrap());
		t.exec(Op::RemoveRemote(String::from("up")));
		assert!(!t.git(&["remote"]).contains("up"));
	}

	#[test]
	fn save_patch_writes_mailbox() {
		let t = TempRepo::with_commit();
		let dest = t.dir.join("out.patch");
		t.exec(Op::SavePatch { id: t.head(), dest: dest.clone() });
		let patch = std::fs::read_to_string(dest).unwrap();
		assert!(patch.starts_with("From "));
		assert!(patch.contains("Subject: [PATCH] first"));
	}

	#[test]
	fn save_changes_writes_the_folder_with_its_untracked_files() {
		let t = TempRepo::new();
		t.write("dir/kept.txt", "one\n");
		t.write("other/b.txt", "one\n");
		t.commit("first");
		t.write("dir/kept.txt", "two\n");
		t.write("dir/sub/new.txt", "new\n");
		t.write("other/b.txt", "two\n");
		t.write("other/new.txt", "new\n");
		let dest = t.dir.join("dir.patch");
		let save = |scope: Scope| {
			t.exec(Op::SaveChanges { scope, path: String::from("dir"), dest: dest.clone() });
			std::fs::read_to_string(&dest).unwrap()
		};

		let unstaged = save(Scope::Unstaged);
		assert!(unstaged.contains("+++ b/dir/kept.txt"));
		assert!(unstaged.contains("+++ b/dir/sub/new.txt"));
		assert!(!unstaged.contains("other/"));
		// The patch recreates the changes on a clean tree.
		t.git(&["stash", "push", "-q", "--include-untracked"]);
		t.git(&["apply", &dest.to_string_lossy()]);
		assert_eq!(t.read("dir/kept.txt").as_deref(), Some("two\n"));
		assert_eq!(t.read("dir/sub/new.txt").as_deref(), Some("new\n"));
		assert_eq!(t.read("other/b.txt").as_deref(), Some("one\n"));

		t.git(&["add", "dir/kept.txt"]);
		let staged = save(Scope::Staged);
		assert!(staged.contains("+++ b/dir/kept.txt"));
		assert!(!staged.contains("new.txt"));

		let id = t.commit("second");
		let committed = save(Scope::Commit(id));
		assert!(committed.contains("+++ b/dir/kept.txt"));
		assert!(committed.contains("+++ b/dir/sub/new.txt"));
		assert!(!committed.contains("other/"));
	}

	#[test]
	fn ignore_appends_once() {
		let t = TempRepo::with_commit();
		t.write(".gitignore", "target");
		t.exec(Op::Ignore(String::from("*.log")));
		t.exec(Op::Ignore(String::from(" *.log ")));
		assert_eq!(t.read(".gitignore").as_deref(), Some("target\n*.log\n"));

		let fresh = TempRepo::with_commit();
		fresh.exec(Op::Ignore(String::from("build/")));
		assert_eq!(fresh.read(".gitignore").as_deref(), Some("build/\n"));
	}

	#[test]
	fn discard_tracked_and_untracked() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "changed\n");
		t.write("dir/new.txt", "new\n");
		t.write("keep.txt", "keep\n");
		t.exec(Op::Discard(vec![String::from("a.txt"), String::from("dir/new.txt")]));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("dir/new.txt"), None);
		assert_eq!(t.read("keep.txt").as_deref(), Some("keep\n"));

		t.exec(Op::DeleteFile(String::from("keep.txt")));
		assert_eq!(t.read("keep.txt"), None);
	}

	#[test]
	fn deleting_and_discarding_refuse_paths_outside_the_worktree() {
		let t = TempRepo::with_commit();
		let outside = t.dir.join("outside.txt");
		std::fs::write(&outside, "outside\n").unwrap();
		for path in ["../outside.txt", "sub/../../outside.txt", outside.to_str().unwrap(), "."] {
			for op in [Op::DeleteFile(path.to_owned()), Op::Discard(vec![path.to_owned()])] {
				assert!(execute(&t.repo, &op).is_err(), "{op:?}");
				assert!(outside.exists(), "{op:?}");
				assert_eq!(t.read("a.txt").as_deref(), Some("one\n"), "{op:?}");
			}
		}
	}

	#[cfg(unix)]
	#[test]
	fn deleting_a_file_of_a_folder_replaced_by_a_symlink_keeps_the_targets_file() {
		let t = TempRepo::new();
		t.write("dir/a.txt", "one\n");
		t.commit("first");
		let target = t.dir.join("target");
		std::fs::rename(t.repo.root.join("dir"), &target).unwrap();
		std::os::unix::fs::symlink(&target, t.repo.root.join("dir")).unwrap();
		// What the Changes list offers Delete and Discard on.
		assert!(t.git(&["status", "--porcelain"]).contains(" D dir/a.txt"));

		assert!(execute(&t.repo, &Op::DeleteFile(String::from("dir/a.txt"))).is_err());
		assert!(target.join("a.txt").exists());
	}

	#[cfg(unix)]
	#[test]
	fn discarding_never_follows_a_symlink() {
		let t = TempRepo::with_commit();
		let target = t.dir.join("target");
		let victim = target.join("victim");
		std::fs::create_dir_all(&victim).unwrap();
		let link = t.repo.root.join("link");
		std::os::unix::fs::symlink(&target, &link).unwrap();
		t.write("a.txt", "changed\n");

		let paths = vec![String::from("a.txt"), String::from("link/victim")];
		assert!(execute(&t.repo, &Op::Discard(paths)).is_err());
		assert!(victim.exists());
		assert_eq!(
			t.read("a.txt").as_deref(),
			Some("changed\n"),
			"a refused discard changes nothing"
		);

		// The link itself goes, also when named like a folder.
		t.exec(Op::Discard(vec![String::from("link/")]));
		assert!(link.symlink_metadata().is_err());
		assert!(victim.exists());
	}

	#[cfg(unix)]
	#[test]
	fn discarding_restores_a_symlink_a_folder_replaced_and_keeps_its_target() {
		let t = TempRepo::with_commit();
		let target = t.dir.join("target");
		std::fs::create_dir_all(&target).unwrap();
		let kept = target.join("notes.txt");
		std::fs::write(&kept, "outside\n").unwrap();
		let link = t.repo.root.join("link");
		std::os::unix::fs::symlink(&target, &link).unwrap();
		t.commit("link");
		std::fs::remove_file(&link).unwrap();
		std::fs::create_dir(&link).unwrap();
		std::fs::write(link.join("notes.txt"), "inside\n").unwrap();

		t.exec(Op::Discard(vec![String::from("link"), String::from("link/notes.txt")]));
		assert!(link.symlink_metadata().unwrap().is_symlink());
		assert_eq!(std::fs::read_to_string(&kept).unwrap(), "outside\n");
	}

	#[test]
	fn a_path_with_a_dot_part_deletes_nothing() {
		let t = TempRepo::with_commit();
		for path in ["a.txt/.", "./a.txt"] {
			let deleted = execute(&t.repo, &Op::DeleteFile(path.to_owned()));
			assert!(deleted.is_err(), "{path}");
		}
		assert!(t.read("a.txt").is_some());
	}

	#[test]
	fn abort_and_continue_conflicted_merge() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "other"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		let ours = t.commit("ours");

		assert!(matches!(execute(&t.repo, &Op::Abort), Err(GitError::Invalid(_))));
		assert!(execute(&t.repo, &Op::Merge(String::from("other"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));
		t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.head(), ours);
		assert!(t.git(&["status", "--porcelain"]).is_empty());

		assert!(execute(&t.repo, &Op::Merge(String::from("other"))).is_err());
		t.write("a.txt", "both\n");
		t.exec(Op::StageAll);
		t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.rev("HEAD^1"), ours);
		assert_eq!(t.rev("HEAD^2"), t.rev("other"));
	}

	#[test]
	fn sparse_set_and_disable() {
		let t = TempRepo::new();
		t.write("keep/a.txt", "a\n");
		t.write("drop/b.txt", "b\n");
		t.write("--stdin/c.txt", "c\n");
		t.commit("tree");
		t.exec(Op::SparseSet(String::from("keep\n--stdin")));
		assert_eq!(t.read("keep/a.txt").as_deref(), Some("a\n"));
		assert_eq!(t.read("--stdin/c.txt").as_deref(), Some("c\n"));
		assert_eq!(t.read("drop/b.txt"), None);
		t.exec(Op::SparseSet(String::from(" \n")));
		assert_eq!(t.read("drop/b.txt").as_deref(), Some("b\n"));
	}

	#[test]
	fn init_and_clone() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let root = init(&GitConfig::default(), &t.dir.join("fresh"), "trunk").unwrap();
		let fresh = Repo { root, config: GitConfig::default() };
		assert_eq!(current_branch(&fresh).unwrap().as_deref(), Some("trunk"));

		let root =
			clone(&GitConfig::default(), &origin.to_string_lossy(), &t.dir.join("copy")).unwrap();
		let copy = Repo { root, config: GitConfig::default() };
		assert_eq!(rev(&copy, "HEAD").unwrap(), Some(t.head()));
		assert!(clone(&GitConfig::default(), " ", &t.dir.join("x")).is_err());
	}
}
