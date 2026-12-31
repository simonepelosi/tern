//! Repository mutations: every button, menu item and drop that changes the
//! repository is one [`Op`], run on the worker thread by `execute`.

use std::path::PathBuf;

#[cfg(native)]
pub use exec::{
	SpawnedMergeTool, clone, clone_with_depth, execute, execute_with_auth, init,
	launch_external_merge_tool, spawn_external_merge_tool, trust_repository,
};
#[cfg(native)]
pub(crate) use exec::{
	apply_active_auth, capture_discard_backup, current_branch, delete_branches, git, git_input,
	in_progress, kind, operand, reset_keep, rev, staged_paths, switch_to,
};

use crate::{
	merge::{ConflictSide, ConflictStamp},
	model::{LfsOp, LineSel, Oid, PullMode, Record, ResetMode, Scope},
	rebase::RebasePlanStep,
};

#[cfg(native)]
mod exec;
#[cfg(test)]
pub(crate) use exec::{local_exists, tests};

/// What [`Op::StashEntry`] does with its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StashVerb {
	/// Apply and drop it.
	Pop,
	/// Apply it, keeping it.
	Apply,
	/// Drop it.
	Drop,
}

/// One repository mutation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Op {
	/// `git add` these paths (deletions and untracked files included).
	Stage(Vec<String>),
	/// Reset these index paths to `HEAD` (both paths of a rename).
	Unstage(Vec<String>),
	/// Stage every change.
	StageAll,
	/// Unstage everything.
	UnstageAll,
	/// Stage only the picked rows of a file's unstaged diff.
	StageLines {
		/// The file.
		path:  String,
		/// Picked rows.
		lines: Vec<LineSel>,
	},
	/// Unstage only the picked rows of a file's staged diff.
	UnstageLines {
		/// The file.
		path:  String,
		/// Picked rows.
		lines: Vec<LineSel>,
	},
	/// Stage one change of a file being edited: `hunk` is a unified-diff
	/// hunk (`@@ … @@` and its lines) against the file's index entry.
	StageHunk {
		/// The file.
		path: String,
		/// The hunk.
		hunk: String,
	},
	/// Revert only the picked rows of a file's unstaged diff in the worktree.
	DiscardLines {
		/// The file.
		path:  String,
		/// Picked rows.
		lines: Vec<LineSel>,
	},
	/// Stage picked lines of several files plus whole files in one go (AI
	/// staging: the accepted hunks and untracked or binary files).
	StageSelection {
		/// Per file, the lines to stage.
		lines: Vec<(String, Vec<LineSel>)>,
		/// Files staged whole.
		files: Vec<String>,
	},
	/// Restore worktree files from the index; untracked files are removed,
	/// but never a folder holding another repository.
	Discard(Vec<String>),
	/// Remove a worktree file from disk.
	DeleteFile(String),
	/// `git stash push --include-untracked -- <path>`.
	StashFile(String),
	/// `git stash push --include-untracked [-m <message>] -- <paths...>`.
	StashFiles {
		/// Paths to stash.
		paths:   Vec<String>,
		/// Optional stash message.
		message: Option<String>,
	},
	/// Append a pattern to the root `.gitignore` (once).
	Ignore(String),
	/// Commit the index.
	Commit {
		/// Subject line.
		summary:   String,
		/// Body (may be empty).
		body:      String,
		/// Amend `HEAD`.
		amend:     bool,
		/// Push afterwards.
		push:      bool,
		/// Bypass pre-commit and commit-msg hooks (`--no-verify`).
		#[serde(default)]
		no_verify: bool,
		/// Explicit GPG signing override (`Some(true)` → `-S`,
		/// `Some(false)` → `--no-gpg-sign`, `None` → default config).
		#[serde(default)]
		gpg_sign:  Option<bool>,
	},
	/// Rewrite `HEAD`'s message, keeping its tree and the index.
	Reword {
		/// Subject line.
		summary: String,
		/// Body.
		body:    String,
	},
	/// Rewrite an ancestor commit's message (amending directly if `HEAD`, else
	/// rebasing its descendants onto it via the sequence driver).
	RewordCommit {
		/// Commit to reword.
		sha:     Oid,
		/// Subject line.
		summary: String,
		/// Body.
		body:    String,
	},
	/// Check out a local branch, or create a tracking branch for a remote
	/// one (`origin/x` → local `x`).
	Checkout(String),
	/// Detach `HEAD` at a commit or tag.
	CheckoutDetached(String),
	/// Create a branch at a commit (`HEAD` when `None`) and check it out.
	CreateBranch {
		/// Name.
		name: String,
		/// Start point.
		at:   Option<Oid>,
	},
	/// Rename a local branch.
	RenameBranch {
		/// Old name.
		from: String,
		/// New name.
		to:   String,
	},
	/// Delete local branches in one go (none checked out in any worktree).
	DeleteBranches(Vec<String>),
	/// Delete a branch on its remote.
	DeleteRemoteBranch {
		/// The remote.
		remote: String,
		/// Branch name on the remote.
		name:   String,
	},
	/// Fast-forward the current branch to a branch or tag.
	FastForward(String),
	/// Fast-forward local branch `target` to `source` (in place when it is
	/// not checked out).
	FastForwardTo {
		/// The ref to move to.
		source: String,
		/// The local branch to move.
		target: String,
	},
	/// Merge a branch or tag into the current branch.
	Merge(String),
	/// Merge `source` into local branch `target` (checks out `target` if not
	/// `HEAD`, then merges with auto-stash when enabled).
	MergeInto {
		/// Source branch, remote branch, or tag to merge.
		source: String,
		/// Target local branch name.
		target: String,
	},
	/// Rebase the current branch onto a branch.
	Rebase(String),
	/// `git rebase <target> <source>` (leaves `source` checked out).
	RebaseOnto {
		/// The branch to move.
		source: String,
		/// Its new base.
		target: String,
	},
	/// Run a non-interactive sequence rebase from `base` (`None` for `--root`).
	InteractiveRebase {
		/// Base commit or ref to rebase onto (`None` rebases from root).
		base:          Option<String>,
		/// Ordered plan steps (oldest first; `Drop` steps are stripped).
		steps:         Vec<RebasePlanStep>,
		/// Stash uncommitted worktree changes before rebasing and pop after.
		auto_stash:    bool,
		/// Expected `HEAD` OID when the plan was prepared; rejects if `HEAD`
		/// moved before execution.
		#[serde(default)]
		expected_head: Option<Oid>,
	},
	/// `git cherry-pick`.
	CherryPick(Oid),
	/// `git cherry-pick` several commits in order (oldest first).
	CherryPickMany(Vec<Oid>),
	/// Squash a linear commit chain ending at `HEAD` (`oldest..=newest`) into
	/// one commit with `summary` and `body`.
	Squash {
		/// Oldest commit in the chain (must have a parent).
		oldest:  Oid,
		/// Newest commit in the chain (must be `HEAD`).
		newest:  Oid,
		/// Combined commit subject.
		summary: String,
		/// Combined commit body.
		body:    String,
	},
	/// Cherry-pick an ordered sequence of commits with reword/squash/drop.
	InteractiveCherryPick {
		/// Ordered plan steps (oldest first; `Drop` steps are stripped).
		steps: Vec<RebasePlanStep>,
	},
	/// `git revert --no-edit`.
	Revert(Oid),
	/// `git reset --<mode>`.
	Reset {
		/// Target commit.
		to:   Oid,
		/// Mode.
		mode: ResetMode,
	},
	/// Create a tag (annotated when there is a message or it is signed).
	CreateTag {
		/// Name.
		name:    String,
		/// Commit.
		at:      Oid,
		/// Annotation message.
		message: Option<String>,
	},
	/// Delete a local tag.
	DeleteTag(String),
	/// Push a tag to a remote.
	PushTag {
		/// The remote.
		remote: String,
		/// Tag name.
		name:   String,
	},
	/// Stash tracked and untracked changes.
	Stash(Option<String>),
	/// Apply and drop whichever stash entry is at this index by now.
	StashPop(usize),
	/// Apply whichever stash entry is at this index by now, keeping it.
	StashApply(usize),
	/// Drop whichever stash entry is at this index by now.
	StashDrop(usize),
	/// Pop, apply or drop one known stash entry, wherever it is in the list by
	/// now; fails when it is gone.
	StashEntry {
		/// What to do.
		verb:   StashVerb,
		/// Its index when the user chose it, for peers that know only
		/// [`Op::StashPop`], [`Op::StashApply`] and [`Op::StashDrop`].
		index:  usize,
		/// Its commit.
		target: Oid,
	},
	/// Drop several stash entries, named by their commits.
	StashDropMany(Vec<Oid>),
	/// `git fetch --all [--prune]`.
	Fetch {
		/// Prune stale remote-tracking branches.
		prune: bool,
	},
	/// Integrate the upstream.
	Pull(PullMode),
	/// Push the current branch to its upstream, or to `origin` setting the
	/// upstream.
	Push {
		/// `--force-with-lease`.
		force: bool,
	},
	/// Push a specific local branch to `<remote>/<remote_branch>`.
	PushBranch {
		/// Local branch short name.
		local:         String,
		/// Target remote name.
		remote:        String,
		/// Branch name on the remote.
		remote_branch: String,
	},
	/// Add a remote (with an optional distinct push URL) and fetch it.
	AddRemote {
		/// Name.
		name:     String,
		/// Fetch URL.
		url:      String,
		/// Push URL.
		push_url: Option<String>,
	},
	/// Remove a remote.
	RemoveRemote(String),
	/// Write a commit as a mailbox patch.
	SavePatch {
		/// The commit.
		id:   Oid,
		/// Destination file.
		dest: PathBuf,
	},
	/// Write the changes of `scope` under `path` (a folder or a file) to a
	/// patch file `git apply` takes, an unstaged scope's untracked files
	/// included as new files.
	SaveChanges {
		/// Which changes.
		scope: Scope,
		/// The folder or file they are under.
		path:  String,
		/// Destination file.
		dest:  PathBuf,
	},
	/// Continue the in-progress merge, rebase, cherry-pick or revert.
	Continue,
	/// Skip the current commit of an in-progress rebase (`git rebase --skip`).
	Skip,
	/// Abort the in-progress merge, rebase, cherry-pick or revert.
	Abort,
	/// Write a resolved version of a conflicted path and optionally stage it.
	SaveConflictResolution {
		/// Repository-relative path.
		path:     String,
		/// Resolved bytes as the repository stores them; git's filters make
		/// the worktree file.
		#[serde(with = "crate::wire::bytes")]
		content:  Vec<u8>,
		/// Stage the resolution too.
		stage:    bool,
		/// The conflict the resolution was made from; refused when the index
		/// or the file changed since.
		#[serde(default)]
		expected: ConflictStamp,
	},
	/// Resolve an unmerged path by taking one side (`Ours`, `Theirs`, `Base`)
	/// or deleting it (`Delete`), then staging the result.
	TakeConflictSide {
		/// Repository-relative path.
		path: String,
		/// Side to keep or delete.
		side: ConflictSide,
	},
	/// Stage every currently unmerged path (`Mark All Resolved`).
	MarkAllResolved,
	/// A `git lfs` subcommand.
	Lfs(LfsOp),
	/// `git lfs track <pattern>`.
	LfsTrack(String),
	/// `git lfs untrack <pattern>`.
	LfsUntrack(String),
	/// `git rm --cached -- <paths>`: stop tracking files, keeping them on
	/// disk.
	Untrack(Vec<String>),
	/// `git sparse-checkout set` with newline- or space-separated paths.
	SparseSet(String),
	/// `git sparse-checkout disable`.
	SparseDisable,
	/// Update the superproject index to the submodule's current checked-out
	/// `HEAD`.
	SubmoduleUseHead(String),
	/// Create the initial commit on an unborn `HEAD` (`--allow-empty` when
	/// nothing is staged).
	InitialCommit {
		/// Subject line (defaults to `"Initial commit"` when empty).
		summary: String,
	},
	/// Run repository maintenance (`git maintenance run`, falling back to
	/// `git gc --auto`).
	Maintenance,
	/// `git fetch --deepen=<n>` to extend a shallow clone's history.
	Deepen(u32),
	/// `git fetch --unshallow` to convert a shallow clone into a full one.
	Unshallow,
	/// `git submodule add -- <url> <path>`.
	SubmoduleAdd {
		/// Repository URL.
		url:  String,
		/// Destination path inside the superproject.
		path: String,
	},
	/// `git submodule init [-- <path>]`.
	SubmoduleInit(Option<String>),
	/// `git submodule update [--init] [--recursive] [-- <path>]`.
	SubmoduleUpdate {
		/// Specific submodule path (`None` updates all).
		path:      Option<String>,
		/// Also initialize uninitialized submodules (`--init`).
		init:      bool,
		/// Recurse into nested submodules (`--recursive`).
		recursive: bool,
	},
	/// `git submodule sync [-- <path>]`.
	SubmoduleSync(Option<String>),
	/// `git worktree add [-b <new_branch>] -- <path> <target>`.
	WorktreeAdd {
		/// Directory to create the linked worktree in.
		path:       PathBuf,
		/// Branch, tag, or commit to check out.
		target:     String,
		/// Optional new branch name created at `target`.
		new_branch: Option<String>,
	},
	/// `git worktree lock [--reason <reason>] -- <path>`.
	WorktreeLock {
		/// Worktree directory.
		path:   PathBuf,
		/// Optional lock reason.
		reason: Option<String>,
	},
	/// `git worktree unlock -- <path>`.
	WorktreeUnlock(PathBuf),
	/// `git worktree prune`.
	WorktreePrune,
	/// `git worktree remove [--force] -- <path>`.
	WorktreeRemove {
		/// Worktree directory.
		path:  PathBuf,
		/// Force removal even with dirty files (`--force`).
		force: bool,
	},
	/// Remove a linked worktree and delete its local branch (and optionally its
	/// tracked remote branch).
	WorktreeRemoveWithBranch {
		/// Worktree directory.
		path:          PathBuf,
		/// Local branch short name checked out in that worktree.
		branch:        String,
		/// Optional `(remote, remote_branch)` to also delete on the remote.
		delete_remote: Option<(String, String)>,
		/// Force removal even with dirty files (`--force`).
		force:         bool,
	},
	/// `git fetch -- <remote>` for a single remote.
	FetchRemote(String),
	/// Update a remote's fetch URL (and optional distinct push URL).
	EditRemote {
		/// Remote name.
		name:     String,
		/// New fetch URL.
		url:      String,
		/// Optional distinct push URL (`None` or empty removes override).
		push_url: Option<String>,
	},
	/// Set or unset a local branch's upstream (`git branch --set-upstream-to`
	/// or `--unset-upstream`).
	SetUpstream {
		/// Local branch short name.
		branch:   String,
		/// Remote tracking branch (`origin/main`), or `None` to unset.
		upstream: Option<String>,
	},
	/// Delete a local branch and its corresponding remote branch together.
	DeleteBranchBoth {
		/// Local branch short name.
		name:          String,
		/// Remote name.
		remote:        String,
		/// Remote branch short name.
		remote_branch: String,
	},
	/// Push a tag to every configured remote.
	PushTagAll(String),
	/// Delete a tag from a single remote (`git push <remote> --delete
	/// refs/tags/<name>`).
	DeleteTagRemote {
		/// Remote name.
		remote: String,
		/// Tag name.
		name:   String,
	},
	/// Delete a tag from every configured remote.
	DeleteTagAllRemotes(String),
	/// Convert or re-annotate a local tag with `message` (`git tag -f -a`).
	AnnotateTag {
		/// Tag name.
		name:    String,
		/// Annotation message.
		message: String,
	},
	/// Edit a stash entry's message, keeping its commit and its place.
	EditStashMessage {
		/// Its commit.
		target:  Oid,
		/// Replacement stash message.
		message: String,
	},
	/// Create and check out branch `name` from a stash entry (`git stash
	/// branch`).
	CreateBranchFromStash {
		/// Its commit.
		target: Oid,
		/// New local branch name.
		name:   String,
	},
	/// Drop one or more non-merge commits from the current branch's history via
	/// an interactive rebase plan (`Drop` steps with auto-stash).
	DropCommits(Vec<Oid>),
	/// Discard dirty/uncommitted changes in submodule `path` (`git submodule
	/// update --force`).
	SubmoduleDiscard(String),
	/// Deinitialize and remove submodule `path` (`git submodule deinit -f` +
	/// `git rm -f`).
	SubmoduleRemove(String),
	/// Apply a patch file to the working tree (`git apply`, with auto-stash if
	/// needed).
	ApplyPatch(PathBuf),
	/// Delete multiple working-tree files from disk in one batch.
	DeleteFiles(Vec<String>),
	/// Append multiple patterns to `.gitignore` in one batch.
	IgnoreMany(Vec<String>),
	/// Restore one or more paths from `commit` (or stash commit) into the
	/// working tree (`git checkout <commit> -- <paths>`); refused when it
	/// would overwrite uncommitted changes.
	RestoreFilesFromCommit {
		/// Source commit or stash OID.
		commit: Oid,
		/// Repository-relative paths to restore.
		paths:  Vec<String>,
	},
	/// Unstage `paths` and discard both staged and unstaged edits (removing
	/// newly added files), recording an undoable backup stash when possible.
	UnstageAndDiscard(Vec<String>),
	/// Re-mark resolved `paths` as conflicted during an active merge/rebase
	/// (`git checkout -m -- <paths>`).
	MarkConflicted(Vec<String>),
	/// Update submodule `path`'s configured remote URL (`git submodule
	/// set-url`).
	SubmoduleEditUrl {
		/// Submodule repository-relative path.
		path: String,
		/// New remote URL.
		url:  String,
	},
	/// Stage submodule `path`'s current HEAD pointer and commit it in the
	/// superproject (`git add -- <path>` + `git commit -m <message> -- <path>`).
	SubmoduleCommit {
		/// Submodule repository-relative path.
		path:    String,
		/// Commit message for the superproject pointer update.
		message: String,
	},
	/// Undo a journal record.
	Undo(Record),
	/// Redo a journal record.
	Redo(Record),
}

/// What interactive credential or passphrase git required (detected from
/// stderr when an operation ran non-interactively).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AuthPromptKind {
	/// HTTP(S) username and password / personal access token.
	Credentials {
		/// The remote URL or host git named, when present in stderr.
		host:          Option<String>,
		/// True when git already knew the username and only asked for a
		/// password or token.
		password_only: bool,
	},
	/// Passphrase for an encrypted SSH private key.
	SshPassphrase {
		/// Key path git named, when present in stderr.
		key: Option<String>,
	},
	/// Passphrase for GPG commit or tag signing.
	GpgPassphrase,
}

/// Ephemeral credentials or passphrase supplied by the user to retry one
/// failed operation. Never logged and wiped on drop.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthInput {
	/// What git asked for.
	pub kind:     AuthPromptKind,
	/// Username (empty for SSH/GPG passphrases or password-only prompts).
	pub username: String,
	/// Password, personal access token, or key passphrase.
	pub secret:   String,
}

impl std::fmt::Debug for AuthInput {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AuthInput")
			.field("kind", &self.kind)
			.finish_non_exhaustive()
	}
}

/// Overwrites `secret`'s bytes with zeroes using volatile writes and a
/// compiler fence so the optimizer cannot eliminate the wipe.
pub(crate) fn wipe_string(secret: &mut String) {
	let mut bytes = std::mem::take(secret).into_bytes();
	for byte in &mut bytes {
		// SAFETY: `byte` is an exclusive mutable reference to an owned byte in
		// `bytes`.
		unsafe { std::ptr::write_volatile(byte, 0) };
	}
	std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl Drop for AuthInput {
	fn drop(&mut self) {
		wipe_string(&mut self.username);
		wipe_string(&mut self.secret);
	}
}

/// Classifies git stderr into an interactive authentication or passphrase
/// prompt when git failed because credentials or signing input were needed.
pub fn classify_auth_error(stderr: &str) -> Option<AuthPromptKind> {
	let lower = stderr.to_ascii_lowercase();
	if lower.contains("gpg failed to sign")
		|| lower.contains("gpg: signing failed")
		|| lower.contains("failed to sign the data")
	{
		return Some(AuthPromptKind::GpgPassphrase);
	}
	if lower.contains("enter passphrase for key") || lower.contains("permission denied (publickey") {
		let key = extract_quoted_after(stderr, "enter passphrase for key ");
		return Some(AuthPromptKind::SshPassphrase { key });
	}
	if lower.contains("could not read password") {
		let host = extract_quoted_after(stderr, "could not read password for ");
		return Some(AuthPromptKind::Credentials { host, password_only: true });
	}
	if lower.contains("could not read username")
		|| lower.contains("authentication failed")
		|| lower.contains("invalid username or password")
		|| lower.contains("invalid username or token")
		|| lower.contains("terminal prompts disabled")
	{
		let host = extract_quoted_after(stderr, "could not read username for ")
			.or_else(|| extract_quoted_after(stderr, "authentication failed for "));
		return Some(AuthPromptKind::Credentials { host, password_only: false });
	}
	None
}

/// Extracts a `'...'` or `"..."` token immediately following case-insensitive
/// `marker` in `text`, stripping embedded `user:pass@` URL credentials.
fn extract_quoted_after(text: &str, marker: &str) -> Option<String> {
	let lower = text.to_ascii_lowercase();
	let start = lower.find(marker)? + marker.len();
	let rest = text[start..].trim_start();
	for quote in ['\'', '"'] {
		if let Some(after) = rest.strip_prefix(quote)
			&& let Some(end) = after.find(quote)
		{
			let value = after[..end].trim();
			if !value.is_empty() {
				return Some(strip_url_userinfo(value));
			}
		}
	}
	None
}

/// Removes `user[:pass]@` from a URL string so dialog subtitles never echo
/// embedded secrets.
fn strip_url_userinfo(value: &str) -> String {
	let Some(at) = value.find("://") else {
		return value.to_owned();
	};
	let (scheme, tail) = value.split_at(at + 3);
	let end = tail
		.find(|c: char| c.is_whitespace() || matches!(c, '/' | '\'' | '"'))
		.unwrap_or(tail.len());
	let rest = tail[..end].rfind('@').map_or(tail, |pos| &tail[pos + 1..]);
	format!("{scheme}{rest}")
}

/// The commit a successful commit or amend made, including its optional push.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommitOutcome {
	/// The full commit ID.
	pub id:    Oid,
	/// Whether this rewrote the previous commit.
	pub amend: bool,
	/// The push result, or `None` when no push was attempted.
	pub push:  Option<bool>,
}

/// What a successful [`Op`] reports.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Outcome {
	/// Toast text (`Checked out main`).
	pub message:   String,
	/// The journal record to push for undo, when the op is undoable.
	pub record:    Option<Record>,
	/// Commit details, independent of the localized message.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub commit:    Option<CommitOutcome>,
	/// True when an external merge tool exited cleanly without modifying or
	/// staging the conflicted file.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub unchanged: bool,
}
