//! The background worker: one `git-worker` thread that runs every read and
//! mutation for a repository, off the UI thread.
//!
//! The UI [`Worker::submit`]s [`Job`]s and gets a ticket back; results come
//! back as [`Event`]s tagged with their job's ticket through
//! [`Worker::drain`], and `wake` fires after each so the UI knows to drain.
//! Jobs run in queue order, except that a read someone waits to see (a
//! diff, file, detail) runs before queued snapshots and refreshes, never
//! before a queued mutation. Consecutive queued [`Job::Refresh`]es run
//! once, and a newer diff, detail or file request drops the queued older one
//! of its kind (the UI only wants the latest); a newer diff also cancels the
//! one streaming. Ticket 0 carries the worker's own refreshes and linked
//! worktree change counts.

#[cfg(all(desktop, test))]
pub(crate) use runner::WATCHED_WORKTREES;
#[cfg(native)]
pub use runner::Worker;

use crate::{
	GitConfig, ai_stage,
	blame::BlameFile,
	merge::MergeDoc,
	model::{
		Change, Commit, CommitDetail, DiffCounts, DiffDoc, DiffRequest, FileDoc, Oid, Operation,
		RangeDetail, RefVisibility, RepoPrefs, Rev, ReviewDetail, ReviewSource, Scope, Snapshot,
		Update, Working,
	},
	ops::{AuthInput, Op, Outcome},
	rebase::{RebaseMode, RebaseStep},
};

#[cfg(native)]
mod runner;

/// Commits a snapshot reads until the UI pages for more.
pub const DEFAULT_LIMIT: usize = 500;

/// Work for the git thread.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Job {
	/// Preview cached history or the first graph before status, then send
	/// the complete snapshot at the current limit.
	Open,
	/// Re-read everything at `limit` commits (paging doubles it).
	Snapshot {
		/// Commits to read.
		limit: usize,
	},
	/// Status only when no ref moved, else a full snapshot.
	Refresh,
	/// One commit's detail.
	Detail {
		/// The commit.
		id:   Oid,
		/// Also list its whole tree.
		tree: bool,
	},
	/// A range of commits as one change.
	Range {
		/// Oldest selected commit.
		oldest: Oid,
		/// Newest selected commit.
		newest: Oid,
	},
	/// An arbitrary (non-contiguous) batch of selected commits, newest first.
	Batch {
		/// Selected commit ids, newest first.
		ids: Vec<Oid>,
	},
	/// What a review source holds ([`Event::Review`]).
	Review(ReviewSource),
	/// One file's aligned diff, streamed: [`Event::DiffStream`] progress
	/// (the sides' lines as they load), then [`Event::Diff`]. A newer
	/// queued diff cancels it (no `Diff` event then).
	Diff(DiffRequest),
	/// Another file's aligned diff beside the open one, read whole by the
	/// same loader (no stream), answered by [`Event::Peek`]: a preview such
	/// as the phone's long-press sheet shows its first hunk. Every peek is
	/// answered; the session keeps only its latest.
	Peek(DiffRequest),
	/// One file whole at its request's new side, with the versions its
	/// changes show against (`diff::whole`).
	File(DiffRequest),
	/// One file's both sides whole, for a diff drawn from them (a rendered
	/// Markdown diff): [`Job::File`], but a new side the file is missing
	/// from reads as empty (`diff::whole_sides`); answered by
	/// [`Event::WholeSides`].
	WholeSides(DiffRequest),
	/// The commits that touched a file.
	FileHistory {
		/// Path.
		path: String,
	},
	/// Per-line blame for a file at a revision.
	Blame {
		/// Path.
		path: String,
		/// Revision to blame.
		rev:  Rev,
	},
	/// Unified patch text for the AI prompts.
	Patch {
		/// Which trees.
		scope:  Scope,
		/// Also read the worktree root's `AGENTS.md` (Explain's context).
		#[serde(default)]
		agents: bool,
	},
	/// `HEAD`'s subject and body (amend prefill).
	HeadMessage,
	/// Repository preferences (LFS and sparse checkout).
	RepoPrefs,
	/// A mutation, followed by a refresh.
	Op(Op),
	/// A mutation retried once with ephemeral credentials or passphrase,
	/// followed by a refresh.
	OpWithAuth {
		/// The mutation to retry.
		op:   Op,
		/// Ephemeral credentials or passphrase (never persisted or logged).
		auth: AuthInput,
	},
	/// New call settings for every later job.
	Configure(GitConfig),
	/// Per-file text encoding override (`None` restores the repository default).
	SetFileEncoding {
		/// Repository-relative path.
		path:     String,
		/// Explicit encoding, or `None` to clear the override.
		encoding: Option<crate::Encoding>,
	},
	/// New graph ref visibility and pinned-branch state; triggers a fresh
	/// snapshot using that filter.
	SetVisibility(Box<RefVisibility>),
	/// The AI staging units of the unstaged changes to `tracked` (their
	/// hunks) and of the `untracked` files (their heads).
	StageUnits {
		/// Tracked paths with unstaged changes.
		tracked:   Vec<String>,
		/// Untracked paths.
		untracked: Vec<String>,
	},
	/// One stored version of a file for a viewer ([`crate::asset::blob`]),
	/// answered by [`Event::Blob`].
	Blob {
		/// Git's `<rev>:<repo-relative path>` (`:0:<path>`: the index).
		spec: String,
	},
	/// Per-commit diffstats (`files`, `additions`, `deletions`) for the
	/// graph's `Changes` column, answered by [`Event::CommitStats`].
	CommitStats {
		/// Commit ids to measure.
		ids: Vec<Oid>,
	},
	/// Enumerate commits for an interactive rebase (`base..HEAD`) or
	/// interactive cherry-pick (`shas`), answered by [`Event::RebasePlan`].
	RebasePlan {
		/// Panel mode (`Rebase` enumerates `base..HEAD`; `CherryPick` reads
		/// `shas`).
		mode: RebaseMode,
		/// Base revision for `RebaseMode::Rebase` (`None` for root).
		base: Option<String>,
		/// Chronological commit SHAs for `RebaseMode::CherryPick`.
		shas: Vec<Oid>,
	},
	/// Read unmerged stages (`:1:`, `:2:`, `:3:`) and commit metadata for
	/// `path`, answered by [`Event::MergeConflict`].
	MergeConflict {
		/// Repository-relative path.
		path: String,
	},
	/// Verify a single commit's GPG/SSH signature off the critical `Detail`
	/// read path, answered by [`Event::Signature`].
	VerifySignature {
		/// Commit OID to verify.
		id: Oid,
	},
}

/// What AI staging judges ([`Job::StageUnits`]): the units of the unstaged
/// changes and every changed path.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Units {
	/// The units, tracked files' hunks first.
	pub units: Vec<ai_stage::Unit>,
	/// Every changed path (contrast for the judge).
	pub paths: Vec<String>,
}

/// A result from the git thread.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Event {
	/// A provisional first paint or the complete repository snapshot.
	Snapshot(Box<Snapshot>),
	/// Refs unchanged: fresh index and worktree status only.
	Status {
		/// Index and worktree status.
		working:         Working,
		/// The operation in progress.
		operation:       Option<Operation>,
		/// Pending merge/squash message or configured `commit.template`.
		#[serde(default)]
		commit_template: Option<(String, String)>,
	},
	/// Updated changed-path count from a linked worktree, independent of
	/// history.
	Worktree {
		/// Root as listed in the snapshot.
		path:        std::path::PathBuf,
		/// Zero removes the working-tree row.
		changes:     usize,
		/// Per-change-type breakdown for `changes`.
		#[serde(default)]
		diff_counts: DiffCounts,
	},
	/// A commit's detail.
	Detail(Box<CommitDetail>),
	/// A range's detail.
	Range(Box<RangeDetail>),
	/// A review source's files ([`Job::Review`]).
	Review(Box<ReviewDetail>),
	/// Lines of a streaming diff's sides that completed since the last
	/// update; the last one before [`Event::Diff`] is `done`.
	DiffStream(Box<Update>),
	/// A file diff.
	Diff(Box<DiffDoc>),
	/// A previewed file's diff ([`Job::Peek`]), or that its engine reads
	/// none.
	Peek(Peeked),
	/// A file's content.
	File(Box<FileDoc>),
	/// A file's both sides whole ([`Job::WholeSides`]).
	WholeSides(Box<FileDoc>),
	/// A file's history.
	FileHistory {
		/// The file.
		path:     String,
		/// Newest first.
		commits:  Vec<Commit>,
		/// Per-commit file change kind (parallel to `commits`).
		#[serde(default)]
		changes:  Vec<Option<Change>>,
		/// Per-commit `(path, old_path)` (parallel to `commits`), where
		/// `old_path` is `Some` for renames and copies.
		#[serde(default)]
		paths:    Vec<(String, Option<String>)>,
		/// Older commits remain beyond the loaded window.
		#[serde(default)]
		has_more: bool,
	},
	/// Per-line blame for a file at a revision.
	Blame {
		/// The file.
		path:  String,
		/// Revision blamed.
		rev:   Rev,
		/// Parsed blame entries.
		blame: Box<BlameFile>,
	},
	/// Patch text.
	Patch {
		/// Which trees.
		scope:  Scope,
		/// The patch, truncated for prompts.
		text:   String,
		/// The worktree root's `AGENTS.md`, when asked for and present.
		#[serde(default)]
		agents: Option<String>,
	},
	/// `HEAD`'s message.
	HeadMessage {
		/// Subject line.
		subject: String,
		/// Body.
		body:    String,
	},
	/// Repository preferences.
	RepoPrefs(RepoPrefs),
	/// A mutation finished.
	Done {
		/// The mutation.
		op:     Op,
		/// Its outcome, or git's error message.
		result: Result<Outcome, String>,
	},
	/// A read failed.
	Failed {
		/// What was being read (`diff`, `snapshot`, …).
		what:  std::borrow::Cow<'static, str>,
		/// The error message.
		error: String,
	},
	/// The AI staging units ([`Job::StageUnits`]), or why not.
	StageUnits(Result<Units, String>),
	/// A stored file read ([`Job::Blob`]).
	Blob {
		/// What was read, as asked.
		spec: String,
		/// What it holds.
		blob: crate::asset::Blob,
	},
	/// Per-commit diffstats ([`Job::CommitStats`]).
	CommitStats(Vec<(Oid, crate::graph::CommitStat)>),
	/// Enumerated interactive rebase or cherry-pick steps ([`Job::RebasePlan`]).
	RebasePlan(Result<Vec<RebaseStep>, String>),
	/// A parsed 3-way merge conflict document ([`Job::MergeConflict`]).
	MergeConflict(Box<MergeDoc>),
	/// Verified GPG/SSH signature for commit `id` ([`Job::VerifySignature`]).
	Signature {
		/// Commit OID that was checked.
		id:        Oid,
		/// Parsed signature status, or `None` if unsigned.
		signature: Option<crate::model::Signature>,
	},
}

/// The answer to a [`Job::Peek`].
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Peeked {
	/// The file's diff.
	Doc(Box<DiffDoc>),
	/// The engine reads no previews (a remote host's older Tern, which
	/// drops the job unanswered): the asker shows what it already knows,
	/// with no error.
	Unsupported,
}

/// Where a repository's jobs run: its [`Worker`] on this machine, or a
/// remote host's worker through that host's link
/// ([`crate::repos::Link`]).
pub trait Engine {
	/// Queues `job`; returns its ticket (monotonic, per engine). Events
	/// carry their job's ticket.
	fn submit(&self, job: Job) -> u64;

	/// Takes every event that arrived, oldest first.
	fn drain(&self) -> Vec<(u64, Event)>;
}
