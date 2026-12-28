//! Repository mutations: every button, menu item and drop that changes the
//! repository is one [`Op`], run on the worker thread by `execute`.

use std::path::PathBuf;

#[cfg(native)]
pub use exec::{clone, execute, init};
#[cfg(native)]
pub(crate) use exec::{
	current_branch, delete_branches, git, git_input, kind, operand, rev, switch_to,
};

use crate::model::{LfsOp, LineSel, Oid, PullMode, Record, ResetMode, Scope};

#[cfg(native)]
mod exec;
#[cfg(test)]
pub(crate) use exec::{local_exists, tests};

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
	/// Restore worktree files from the index; untracked files are removed.
	Discard(Vec<String>),
	/// Remove a worktree file from disk.
	DeleteFile(String),
	/// `git stash push --include-untracked -- <path>`.
	StashFile(String),
	/// Append a pattern to the root `.gitignore` (once).
	Ignore(String),
	/// Commit the index.
	Commit {
		/// Subject line.
		summary: String,
		/// Body (may be empty).
		body:    String,
		/// Amend `HEAD`.
		amend:   bool,
		/// Push afterwards.
		push:    bool,
	},
	/// Rewrite `HEAD`'s message, keeping its tree and the index.
	Reword {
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
	/// Rebase the current branch onto a branch.
	Rebase(String),
	/// `git rebase <target> <source>` (leaves `source` checked out).
	RebaseOnto {
		/// The branch to move.
		source: String,
		/// Its new base.
		target: String,
	},
	/// `git cherry-pick`.
	CherryPick(Oid),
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
	/// Apply and drop a stash entry.
	StashPop(usize),
	/// Apply a stash entry, keeping it.
	StashApply(usize),
	/// Drop a stash entry.
	StashDrop(usize),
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
	/// Abort the in-progress merge, rebase, cherry-pick or revert.
	Abort,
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
	/// Undo a journal record.
	Undo(Record),
	/// Redo a journal record.
	Redo(Record),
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
	pub message: String,
	/// The journal record to push for undo, when the op is undoable.
	pub record:  Option<Record>,
	/// Commit details, independent of the localized message.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub commit:  Option<CommitOutcome>,
}
