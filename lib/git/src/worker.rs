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
	model::{
		Commit, CommitDetail, DiffDoc, DiffRequest, FileDoc, Oid, Operation, RangeDetail, RepoPrefs,
		ReviewDetail, ReviewSource, Scope, Snapshot, Update, Working,
	},
	ops::{Op, Outcome},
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
	/// New call settings for every later job.
	Configure(GitConfig),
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
		working:   Working,
		/// The operation in progress.
		operation: Option<Operation>,
	},
	/// Updated changed-path count from a linked worktree, independent of
	/// history.
	Worktree {
		/// Root as listed in the snapshot.
		path:    std::path::PathBuf,
		/// Zero removes the working-tree row.
		changes: usize,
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
		path:    String,
		/// Newest first.
		commits: Vec<Commit>,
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
