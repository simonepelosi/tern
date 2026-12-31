//! One open repository: its worker, the latest snapshot and everything the
//! views select, open and edit in it.
//!
//! Handlers call methods here; the git work runs on the repository's
//! [`Engine`] (its [`Worker`] here, or a remote host's) and comes back
//! through [`RepoSession::apply`]. Every
//! background result carries its job's ticket, and results for anything but
//! the latest request of their kind are dropped, so a slow answer never
//! overwrites a newer one.

use std::{
	collections::{BTreeSet, HashMap},
	path::PathBuf,
	rc::Rc,
	sync::Arc,
	time::Duration,
};

use serde_json::Value;
use stencil_i18n::tr;
use web_time::Instant;

use crate::{
	GitConfig,
	ai::{Ai, Gateway},
	ai_stage,
	asset::Blob,
	model::{
		Change, Commit, CommitDetail, DiffDoc, DiffRequest, FileDoc, LineSel, Oid, Progress,
		RangeDetail, Record, RepoPrefs, Rev, ReviewDetail, ReviewSource, RowKind, Scope, Snapshot,
		Update, Whitespace, Working, WorkingFile,
	},
	notes::{Level, Notes},
	ops::{Op, Outcome},
	repos::Place as RepoPlace,
	worker::{Engine, Event, Job, Peeked},
};
#[cfg(desktop)]
use crate::{Repo, worker::Worker};

/// Back / forward entries kept per repository ([`RepoSession::travel`]).
const NAV_DEPTH: usize = 50;

/// How many times its own cost periodic polls rest after a refresh.
///
/// After a refresh that took `t` (asked to answered), polls leave the
/// repository be for `t × POLL_REST` ([`RepoSession::poll_due`]), so they
/// keep its worker busy at most a fifth of the time (a `git status` taking
/// 2 s, every 10 s), leaving the rest for diffs and operations. The spacing
/// the Files pane and the terminal's git marks give their status runs.
pub const POLL_REST: u32 = 4;

/// The status reads a repository applied ([`RepoSession::status_read`]).
///
/// Another view of its working tree follows it to show the same read (the
/// Files pane, which lends its status runs to an open repository).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusRead {
	/// How many landed: each snapshot (not a provisional one), each status,
	/// changed or not, and each failed refresh.
	pub count:  u64,
	/// How long the last answered refresh took, asked to answered.
	pub took:   Duration,
	/// When the last one landed.
	pub at:     Option<Instant>,
	/// The last one failed: the snapshot holds the read before.
	pub failed: bool,
}

/// How a working-tree file counts in a [`stencil_vcs::WorktreeSummary`] and
/// shows in the Files pane: a conflict, then untracked, then unstaged
/// changes over staged ones.
fn file_status(f: &WorkingFile) -> stencil_vcs::FileStatus {
	use stencil_vcs::FileStatus;

	match (f.staged, f.unstaged) {
		(Some(Change::Conflicted), _) | (_, Some(Change::Conflicted)) => FileStatus::Conflicted,
		(_, Some(Change::Untracked)) => FileStatus::Untracked,
		(_, Some(_)) => FileStatus::Modified,
		_ => FileStatus::Staged,
	}
}

/// History rows requested first.
pub const FIRST_PAGE: usize = 500;
/// The most history rows ever requested.
pub const MAX_LIMIT: usize = 100_000;

/// A direction through the selection and diff surface history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Travel {
	/// To where the user was before (⌘[, swipe right).
	Back,
	/// Undo a step back (⌘], swipe left).
	Forward,
}

/// Where the user was: the selection and the file open in the diff surface
/// (its home trees, whitespace-neutral) with its mode.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
	/// The selection.
	sel:  Selection,
	/// The open file and how it showed.
	open: Option<(DiffRequest, OpenMode)>,
}

/// The bounded back / forward stacks of [`Place`]s, newest last.
#[derive(Clone, Debug, Default)]
struct Nav {
	/// Places to go back to.
	back:      Vec<Place>,
	/// Places stepped back from.
	forward:   Vec<Place>,
	/// The newest step left for a graph search hit: further hits replace
	/// the current place instead of adding steps.
	searching: bool,
}

impl Nav {
	/// The stack `way` pops from.
	const fn stack(&self, way: Travel) -> &Vec<Place> {
		match way {
			Travel::Back => &self.back,
			Travel::Forward => &self.forward,
		}
	}
}

/// What the inspector shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
	/// Nothing selected.
	#[default]
	None,
	/// The working tree (the WIP row).
	Wip,
	/// A linked worktree's working tree (its WIP row), by root.
	Worktree(PathBuf),
	/// One or more commits, newest first (graph order); the anchor is the
	/// last plainly clicked one (Shift extends from it).
	Commits {
		/// Selected ids in graph order.
		ids:    Vec<Oid>,
		/// Range anchor.
		anchor: Oid,
	},
}

impl Selection {
	/// The single selected commit.
	pub fn commit(&self) -> Option<&str> {
		match self {
			Self::Commits { ids, .. } if ids.len() == 1 => Some(&ids[0]),
			_ => None,
		}
	}

	/// Whether `id` is selected.
	pub fn contains(&self, id: &str) -> bool {
		matches!(self, Self::Commits { ids, .. } if ids.iter().any(|i| i == id))
	}
}

/// What the diff surface shows for the open file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenMode {
	/// The change.
	#[default]
	Diff,
	/// The whole file at the new side's revision.
	File,
	/// Commits touching the file; picking one shows its change.
	History,
}

/// Find-in-diff state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSearch {
	/// The query (case-insensitive).
	pub query: String,
	/// Matching row indices.
	pub hits:  Vec<usize>,
	/// Index into `hits`.
	pub cur:   usize,
}

/// One side's lines of a streamed diff, in the chunks they arrived in
/// (shared with the highlighter without copying).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lines {
	/// The chunks, in order.
	chunks: Vec<Arc<[String]>>,
	/// Index of each chunk's first line.
	starts: Vec<usize>,
	/// Lines in all chunks.
	len:    usize,
}

impl Lines {
	/// Line count.
	pub const fn len(&self) -> usize {
		self.len
	}

	/// No lines yet.
	pub const fn is_empty(&self) -> bool {
		self.len == 0
	}

	/// Line `i`.
	pub fn get(&self, i: usize) -> Option<&str> {
		let chunk = self
			.starts
			.partition_point(|&start| start <= i)
			.checked_sub(1)?;
		self.chunks[chunk]
			.get(i - self.starts[chunk])
			.map(String::as_str)
	}

	/// The chunks, in order.
	pub fn chunks(&self) -> &[Arc<[String]>] {
		&self.chunks
	}

	/// Appends `lines` (which start at line `offset`, the current length).
	fn extend(&mut self, offset: usize, lines: Vec<String>) {
		debug_assert_eq!(offset, self.len, "stream updates append");
		if lines.is_empty() {
			return;
		}
		self.starts.push(self.len);
		self.len += lines.len();
		self.chunks.push(Arc::from(lines));
	}
}

impl From<Vec<String>> for Lines {
	fn from(lines: Vec<String>) -> Self {
		let mut out = Self::default();
		out.extend(0, lines);
		out
	}
}

/// Both sides of the open file's diff as they stream in from the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sides {
	/// The diff job they belong to.
	pub ticket:   u64,
	/// Which run of that job streamed them: a job asked again (a remote
	/// engine reopened after a reconnect) streams from the start.
	pub run:      u32,
	/// Old side lines so far.
	pub old:      Lines,
	/// New side lines so far.
	pub new:      Lines,
	/// Loading state.
	pub progress: Progress,
	/// The open doc was aligned from these sides (same job).
	pub doc:      bool,
}

impl Sides {
	/// The job and run the lines came from: what was built from them
	/// starts over when it changes.
	pub const fn key(&self) -> (u64, u32) {
		(self.ticket, self.run)
	}

	/// Applies job `ticket`'s `update`: a new job's first update starts
	/// over, and so does one that does not continue the lines so far (the
	/// job streams again from the start, as after a reconnect).
	fn apply(this: &mut Option<Self>, ticket: u64, update: Update) {
		let run = match this {
			Some(sides) if sides.ticket == ticket => {
				let behind = update.old_offset < sides.old.len() || update.new_offset < sides.new.len();
				behind.then(|| sides.run.wrapping_add(1))
			},
			_ => Some(0),
		};
		if let Some(run) = run {
			*this = Some(Self {
				ticket,
				run,
				old: Lines::default(),
				new: Lines::default(),
				progress: Progress::default(),
				doc: false,
			});
		}
		let Some(sides) = this else {
			return;
		};
		sides.old.extend(update.old_offset, update.old_lines);
		sides.new.extend(update.new_offset, update.new_lines);
		sides.progress = update.progress;
	}
}

/// The file open in the diff surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
	/// Which file and trees.
	pub request:   DiffRequest,
	/// Diff, whole file or history.
	pub mode:      OpenMode,
	/// The loaded diff.
	pub doc:       Option<Arc<DiffDoc>>,
	/// The loaded file.
	pub file:      Option<Rc<FileDoc>>,
	/// Both sides of the file whole, for a diff drawn from them (a rendered
	/// Markdown diff, [`RepoSession::load_whole_file`]), or why they could
	/// not be read (the diff stands).
	pub whole:     Option<Result<Rc<FileDoc>, String>>,
	/// The latest diff's sides as they stream in (a provisional view until
	/// `doc` arrives; full-file highlighting context after).
	pub sides:     Option<Sides>,
	/// The file's history (History mode).
	pub history:   Option<Rc<Vec<Commit>>>,
	/// The history commit shown (History mode).
	pub picked:    Option<Oid>,
	/// Current hunk index (hunk navigation, minimap highlight).
	pub hunk:      usize,
	/// Row the view should scroll to next (taken by the view).
	pub seek:      Option<usize>,
	/// Rows picked for line staging.
	pub rows:      BTreeSet<usize>,
	/// Last picked row (Shift-click extends from it).
	pub anchor:    Option<usize>,
	/// Find-in-diff (open when `Some`).
	pub search:    Option<DiffSearch>,
	/// The doc failed to load.
	pub error:     Option<String>,
	/// The trees Diff and File modes compare (History picks replace
	/// `request.scope` with the picked commit).
	pub home:      Scope,
	/// Land on the last hunk once the diff loads (stepping back from the
	/// next file's first hunk).
	pub land_last: bool,
}

impl Open {
	/// A fresh surface for `request`.
	fn new(request: DiffRequest, mode: OpenMode) -> Self {
		Self {
			home: request.scope.clone(),
			request,
			mode,
			doc: None,
			file: None,
			whole: None,
			sides: None,
			history: None,
			picked: None,
			hunk: 0,
			seek: None,
			rows: BTreeSet::new(),
			anchor: None,
			search: None,
			error: None,
			land_last: false,
		}
	}

	/// The diff to show and act on: `doc` once it diffs the requested file
	/// and trees, under any whitespace mode. A whitespace change keeps the
	/// previous mode's diff up until its replacement arrives, rather than
	/// dropping the view to a loading state for what is often the same diff.
	pub fn diff(&self) -> Option<&Arc<DiffDoc>> {
		let request = &self.request;
		self.doc.as_ref().filter(|d| {
			d.request.path == request.path
				&& d.request.old_path == request.old_path
				&& d.request.scope == request.scope
		})
	}

	/// The picked rows as line selections (changed rows only).
	pub fn line_selection(&self) -> Vec<LineSel> {
		let Some(doc) = &self.doc else {
			return Vec::new();
		};
		self
			.rows
			.iter()
			.filter_map(|&i| doc.rows.get(i))
			.filter(|row| matches!(row.kind, RowKind::Added | RowKind::Deleted | RowKind::Changed))
			.map(|row| LineSel {
				old: row.old.as_ref().map(|l| l.no),
				new: row.new.as_ref().map(|l| l.no),
			})
			.collect()
	}
}

/// Graph search state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
	/// The query.
	pub query: String,
	/// Matching commit rows.
	pub hits:  Vec<usize>,
	/// Index into `hits`.
	pub cur:   usize,
}

/// The commit composer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composer {
	/// Subject line.
	pub summary: String,
	/// Body.
	pub body:    String,
	/// Amend `HEAD`.
	pub amend:   bool,
	/// Draft identity; prefill, AI and commit completion start a fresh draft.
	pub stamp:   u64,
}

/// The kind of change each working-tree list shows alone (`None`: every
/// kind), picked from the list's counts ([`RepoSession::toggle_only`]),
/// while the list has that kind and another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Only {
	/// The unstaged list's.
	pub unstaged: Option<Change>,
	/// The staged list's.
	pub staged:   Option<Change>,
}

/// An AI answer in the inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiPanel {
	/// What was asked.
	pub task:   AiAsk,
	/// The commit it is about (`None` for the working tree).
	pub commit: Option<Oid>,
	/// Progress or result.
	pub state:  AiState,
}

/// What the AI was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiAsk {
	/// Explain a published commit.
	Explain,
	/// Rewrite an unpushed commit's message.
	Recompose,
	/// Write a message for the staged changes.
	Compose,
}

/// Progress of an [`AiPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiState {
	/// Waiting for the patch or the model.
	Loading,
	/// Prose (Explain).
	Text(String),
	/// A proposed message (Recompose).
	Message {
		/// Subject.
		summary: String,
		/// Body.
		body:    String,
	},
	/// It failed (why, for display).
	Failed(String),
}

/// A patch the AI asked for, as [`RepoSession::poll`] hands it on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiPatch {
	/// Which trees.
	pub scope:  Scope,
	/// The patch, truncated for prompts.
	pub text:   String,
	/// The worktree root's `AGENTS.md` (Explain only, when present).
	pub agents: Option<String>,
}

/// An operation in flight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
	/// Its ticket.
	pub ticket: u64,
	/// Spinner label (`Pushing…`).
	pub label:  String,
}

/// Behaviorally relevant kind of an operation in flight, independent of its
/// display label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingKind {
	/// Staging, unstaging or discarding changes.
	Worktree,
	/// Fetching remotes.
	Fetch,
	/// Pulling from the upstream.
	Pull,
	/// Pushing a branch.
	Push,
	/// Pushing a tag.
	PushTag,
	/// Committing or amending without updating the push control.
	Commit,
	/// Committing and pushing in one operation.
	CommitAndPush,
	/// Undoing or redoing a journal record.
	UndoRedo,
}

impl PendingKind {
	const fn of(op: &Op) -> Option<Self> {
		Some(match op {
			Op::Stage(_)
			| Op::Unstage(_)
			| Op::StageAll
			| Op::UnstageAll
			| Op::StageHunk { .. }
			| Op::StageLines { .. }
			| Op::UnstageLines { .. }
			| Op::DiscardLines { .. }
			| Op::StageSelection { .. }
			| Op::Discard(_)
			| Op::Untrack(_) => Self::Worktree,
			Op::Fetch { .. } => Self::Fetch,
			Op::Pull(_) => Self::Pull,
			Op::Push { .. } => Self::Push,
			Op::PushTag { .. } => Self::PushTag,
			Op::Commit { amend: false, push: true, .. } => Self::CommitAndPush,
			Op::Commit { .. } => Self::Commit,
			Op::Undo(_) | Op::Redo(_) => Self::UndoRedo,
			_ => return None,
		})
	}
}

/// A review source as asked for and read ([`RepoSession::read_review`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRead {
	/// What was asked for.
	pub source: ReviewSource,
	/// What it holds, once read (the last read's while it is read again).
	pub detail: Option<Rc<ReviewDetail>>,
	/// Why it could not be read.
	pub error:  Option<String>,
	/// Its latest read.
	ticket:     u64,
}

/// A branch comparison a command waits on ([`RepoSession::compare_branch`]).
struct Comparison {
	/// The refresh that reads which branch is checked out, naming it.
	ticket: u64,
	/// What the branch is compared with.
	base:   Option<String>,
	/// How far it is.
	step:   Compare,
}

/// A [`Comparison`]'s step.
enum Compare {
	/// `HEAD` is being read.
	Head,
	/// The source is being read by this ticket's [`Job::Review`].
	Source(u64, ReviewSource),
	/// The source, once read, or why there is none.
	Done(Result<ReviewSource, String>),
}

/// Latest ticket per request kind.
#[derive(Clone, Copy, Debug, Default)]
struct Tickets {
	/// Snapshot or refresh.
	snapshot: u64,
	/// Commit detail.
	detail:   u64,
	/// Range detail.
	range:    u64,
	/// Open diff.
	diff:     u64,
	/// Open file.
	file:     u64,
	/// Open file's both sides whole.
	whole:    u64,
	/// Previewed file.
	peek:     u64,
	/// File history.
	history:  u64,
	/// Patch for the AI.
	patch:    u64,
	/// `HEAD` message for amend.
	head:     u64,
	/// Repository preferences.
	prefs:    u64,
	/// The latest auto-fetch: notes only its failure.
	fetch:    u64,
}

/// One open repository.
pub struct RepoSession {
	/// Worktree root (on [`Self::host`]).
	pub root:            PathBuf,
	/// The host it is on ([`crate::repos::LOCAL`]: this machine's slot).
	pub host:            u8,
	/// Where its jobs run.
	worker:              Box<dyn Engine>,
	/// The latest snapshot (provisional until `ready`). Replace it with
	/// [`Self::set_snapshot`]; status updates change `working` and
	/// `operation` in place.
	pub snap:            Rc<Snapshot>,
	/// Bumped by every [`Self::set_snapshot`], never by status updates: what
	/// the history rows show changes only when it does.
	history:             u64,
	/// A complete snapshot arrived; mutations are allowed.
	pub ready:           bool,
	/// History rows requested.
	pub limit:           usize,
	/// What is selected.
	pub sel:             Selection,
	/// The selected commit's detail.
	pub detail:          Option<Rc<CommitDetail>>,
	/// The selected range's detail.
	pub range:           Option<Rc<RangeDetail>>,
	/// The review sources read ([`Self::read_review`]), one each: reviews of
	/// different branches keep their files beside each other.
	reviews:             Vec<ReviewRead>,
	/// "View all files" in the commit detail.
	pub all_files:       bool,
	/// The diff surface.
	pub open:            Option<Open>,
	/// Another file's diff read for a preview ([`Self::peek_file`]).
	pub peek:            Option<Peek>,
	/// Graph search (open when `Some`).
	pub search:          Option<Search>,
	/// Graph row the view should scroll to next (taken by the view).
	pub reveal:          Option<usize>,
	/// The commit composer.
	pub composer:        Composer,
	/// Working-tree paths checked for "Stage selected".
	pub checked:         BTreeSet<String>,
	/// The kind of change each working-tree list shows alone.
	pub only:            Only,
	/// Undo journal, newest last.
	pub undo:            Vec<Record>,
	/// Redo journal, newest last.
	pub redo:            Vec<Record>,
	/// Operations in flight.
	pub running:         Vec<Pending>,
	pending_kinds:       Vec<(u64, PendingKind)>,
	/// Completion listeners for operations requested by automation.
	observers:           Vec<(u64, flume::Sender<Result<String, String>>)>,
	/// LFS and sparse checkout state (Preferences › Repository).
	pub prefs:           Option<RepoPrefs>,
	/// The AI answer shown in the inspector.
	pub ai:              Option<AiPanel>,
	/// Unix seconds of the last successful fetch.
	pub last_fetch:      Option<i64>,
	/// Bumped on every change the views render.
	pub version:         u64,
	/// How diffs treat whitespace (every opened diff asks with it).
	pub whitespace:      Whitespace,
	/// AI staging in progress or its last outcome (the WIP banner).
	pub staging:         Option<AiStaging>,
	/// Compose asked with nothing staged: its patch is requested once the
	/// Stage all it started finishes.
	compose_after_stage: bool,
	/// AI staging tickets whose answers are no longer wanted
	/// ([`Self::take_canceled`]).
	canceled:            Vec<u64>,
	/// Back / forward history of selections and open files.
	nav:                 Nav,
	/// Latest tickets.
	tickets:             Tickets,
	/// Stored file reads by ticket ([`Self::read_blob`]): `None` until their
	/// answer arrived.
	blobs:               HashMap<u64, Option<Blob>>,
	/// Branch comparisons not taken yet ([`Self::compare_branch`]).
	comparisons:         Vec<Comparison>,
	/// The newest [`Self::refresh`] not answered yet: its ticket and when it
	/// was asked.
	refreshing:          Option<(u64, Instant)>,
	/// Polls leave the repository be until then ([`POLL_REST`]).
	rest_until:          Option<Instant>,
	/// The status reads applied ([`Self::status_read`]).
	read:                StatusRead,
}

/// AI-assisted staging of the working tree ([`crate::ai_stage`]).
pub struct AiStaging {
	/// What the user asked to stage.
	pub instruction: String,
	/// The run's latest progress line.
	pub progress:    String,
	/// The outcome once finished (`Err`: why it failed).
	pub done:        Option<Result<ai_stage::Outcome, String>>,
	/// While its units are read: their job's ticket and the model to ask.
	reading:         Option<(u64, Ai)>,
	/// The judgments, once the units arrived (until decided).
	judge:           Option<ai_stage::Judge>,
	/// While the accepted units are staged: the op's ticket and the outcome
	/// it reports once it succeeds.
	applying:        Option<(u64, ai_stage::Outcome)>,
}

/// A file's diff read beside the open one ([`RepoSession::peek_file`]): the
/// phone's long-press sheet previews its first hunk.
pub struct Peek {
	/// What was asked for.
	pub request:     DiffRequest,
	/// The diff, once read.
	pub doc:         Option<Arc<DiffDoc>>,
	/// Why it could not be read.
	pub error:       Option<String>,
	/// Its engine reads no previews (a remote host's older Tern): the asker
	/// shows what it knows instead, with no error.
	pub unsupported: bool,
}

impl AiStaging {
	/// Whether the run is still going.
	pub const fn running(&self) -> bool {
		self.reading.is_some() || self.judge.is_some() || self.applying.is_some()
	}

	/// A banner state without a run behind it (screenshots): `done: None`
	/// shows `progress` as if it were running.
	pub const fn shown(
		instruction: String,
		progress: String,
		done: Option<Result<ai_stage::Outcome, String>>,
	) -> Self {
		Self { instruction, progress, done, reading: None, judge: None, applying: None }
	}
}

impl RepoSession {
	/// Opens `root` (already resolved to a toplevel) and starts loading it.
	#[cfg(desktop)]
	pub fn open(
		root: PathBuf,
		config: GitConfig,
		cache_dir: Option<PathBuf>,
		waker: &stencil_thread::Later,
	) -> Self {
		let repo = Repo { root: root.clone(), config };
		let worker =
			Worker::spawn(repo, cache_dir, FIRST_PAGE, stencil_thread::Wake::Later(waker.clone()));
		Self::with_engine(RepoPlace::local(root), Box::new(worker))
	}

	/// The repository at `place` (a worktree root there), whose jobs run on
	/// `worker` ([`Job::Open`] is submitted here).
	pub fn with_engine(place: RepoPlace, worker: Box<dyn Engine>) -> Self {
		let RepoPlace { host, root } = place;
		let snapshot = worker.submit(Job::Open);
		let name = root
			.file_name()
			.map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned());
		let snap = Snapshot { path: root.clone(), name, ..Snapshot::default() };
		Self {
			root,
			host,
			worker,
			snap: Rc::new(snap),
			history: 0,
			ready: false,
			limit: FIRST_PAGE,
			sel: Selection::None,
			detail: None,
			range: None,
			reviews: Vec::new(),
			all_files: false,
			open: None,
			peek: None,
			search: None,
			reveal: None,
			composer: Composer::default(),
			checked: BTreeSet::new(),
			only: Only::default(),
			undo: Vec::new(),
			redo: Vec::new(),
			running: Vec::new(),
			pending_kinds: Vec::new(),
			observers: Vec::new(),
			prefs: None,
			ai: None,
			last_fetch: None,
			version: 1,
			whitespace: Whitespace::Exact,
			staging: None,
			compose_after_stage: false,
			canceled: Vec::new(),
			nav: Nav::default(),
			tickets: Tickets { snapshot, ..Tickets::default() },
			blobs: HashMap::new(),
			comparisons: Vec::new(),
			refreshing: None,
			rest_until: None,
			read: StatusRead::default(),
		}
	}

	/// Where it is: its host and root.
	pub fn location(&self) -> RepoPlace {
		RepoPlace::new(self.host, self.root.clone())
	}

	/// Sends new call settings to the worker.
	pub fn configure(&self, config: GitConfig) {
		self.worker.submit(Job::Configure(config));
	}

	/// Starts reading stored file `spec` (`<rev>:<repo-relative path>`,
	/// `:0:<path>` for the index) where the repository is, LFS pointers
	/// resolved there; its answer arrives through [`Self::take_blob`] (the
	/// repositories' waker fires). Media viewers call it for a revision's
	/// file and a 3D model's siblings.
	pub fn read_blob(&mut self, spec: String) -> u64 {
		let ticket = self.worker.submit(Job::Blob { spec });
		self.blobs.insert(ticket, None);
		ticket
	}

	/// The answer to [`Self::read_blob`]'s `ticket`, once it arrived (taken
	/// once).
	pub fn take_blob(&mut self, ticket: u64) -> Option<Blob> {
		if !matches!(self.blobs.get(&ticket), Some(Some(_))) {
			return None;
		}
		self.blobs.remove(&ticket).flatten()
	}

	/// Forgets [`Self::read_blob`]'s `ticket`: its asker went (a viewer
	/// closed), so its answer is dropped when it comes instead of kept.
	pub fn cancel_blob(&mut self, ticket: u64) {
		self.blobs.remove(&ticket);
	}

	/// Starts reading `request`'s diff off the UI thread with the open
	/// file's loader, leaving the open file be; it lands in [`Self::peek`]
	/// (replacing any earlier preview).
	pub fn peek_file(&mut self, request: DiffRequest) {
		self.tickets.peek = self.worker.submit(Job::Peek(request.clone()));
		self.peek = Some(Peek { request, doc: None, error: None, unsupported: false });
		self.touch();
	}

	/// Whether a snapshot read after job `ticket` applied: for a mutation
	/// (its ticket is in [`Self::running`] while it runs), the refresh the
	/// worker reads after it, so the views show what it changed.
	pub const fn read_after(&self, ticket: u64) -> bool {
		self.tickets.snapshot >= ticket
	}

	/// Drops the preview (its sheet closed); a late answer is ignored.
	pub fn close_peek(&mut self) {
		if self.peek.take().is_some() {
			self.tickets.peek = 0;
			self.touch();
		}
	}

	/// Marks the views dirty.
	const fn touch(&mut self) {
		self.version += 1;
	}

	/// Applies every queued worker event; returns the patches the AI asked
	/// for, which the session forwards to the provider.
	pub fn poll(&mut self, notes: &mut Notes, quiet: Quiet) -> Vec<AiPatch> {
		let mut patches = Vec::new();
		for (ticket, event) in self.worker.drain() {
			let read = match &event {
				Event::Status { .. } => Some(Ok(())),
				Event::Snapshot(snap) if !snap.provisional => Some(Ok(())),
				Event::Failed { what, error }
					if matches!(&**what, "refresh" | "status" | "snapshot") =>
				{
					Some(Err(error.clone()))
				},
				_ => None,
			};
			if let Some(patch) = self.apply(ticket, event, notes, quiet) {
				patches.push(patch);
			}
			if let Some(read) = read {
				self.head_read(ticket, &read);
			}
		}
		patches
	}

	/// Reads the source of each [`Comparison`] whose refresh the read of
	/// `ticket` answers, now that the snapshot has the branch checked out; a
	/// read that failed ends it.
	fn head_read(&mut self, ticket: u64, read: &Result<(), String>) {
		for comparison in &mut self.comparisons {
			if !matches!(comparison.step, Compare::Head) || ticket < comparison.ticket {
				continue;
			}
			comparison.step = match (read, self.snap.head.branch()) {
				(Err(error), _) => Compare::Done(Err(error.clone())),
				(Ok(()), None) => Compare::Done(Err(tr!("error.review-detached-head").into_owned())),
				(Ok(()), Some(tip)) => {
					let source =
						ReviewSource::Branch { tip: tip.to_owned(), base: comparison.base.take() };
					Compare::Source(self.worker.submit(Job::Review(source.clone())), source)
				},
			};
			self.version += 1;
		}
	}

	/// Ends the [`Comparison`] whose source `ticket` reads, with `error` when
	/// it could not; false when `ticket` is no comparison's.
	fn compared(&mut self, ticket: u64, error: Option<&str>) -> bool {
		for comparison in &mut self.comparisons {
			if let Compare::Source(asked, source) = &comparison.step
				&& *asked == ticket
			{
				comparison.step = Compare::Done(match error {
					Some(error) => Err(error.to_owned()),
					None => Ok(source.clone()),
				});
				self.version += 1;
				return true;
			}
		}
		false
	}

	/// Applies one worker event (see the module docs for ticket rules).
	fn apply(
		&mut self,
		ticket: u64,
		event: Event,
		notes: &mut Notes,
		quiet: Quiet,
	) -> Option<AiPatch> {
		let _span = tracing::trace_span!("repo_event", ticket).entered();
		if matches!(&event, Event::Status { .. })
			|| matches!(&event, Event::Snapshot(s) if !s.provisional)
		{
			self.refresh_answered(ticket, Instant::now());
		}
		if let Event::Failed { what, .. } = &event
			&& matches!(&**what, "refresh" | "status" | "snapshot")
		{
			self.refresh_answered(ticket, Instant::now());
			self.read_landed(true);
		}
		match event {
			Event::Snapshot(snap) => {
				// A reconnect replays Open with its original ticket. Never
				// replace live status with a preview, even under the same ticket.
				if snap.provisional && (self.ready || ticket < self.tickets.snapshot) {
					return None;
				}
				tracing::debug!(
					ticket,
					commits = snap.commits.len(),
					has_more = snap.has_more,
					provisional = snap.provisional,
					"snapshot applied"
				);
				self.tickets.snapshot = self.tickets.snapshot.max(ticket);
				self.ready |= !snap.provisional;
				if !snap.provisional {
					self.read_landed(false);
				}
				let changed = !snap.provisional && self.open_changed(&snap.working);
				self.set_snapshot(Rc::from(snap));
				self.after_snapshot(changed);
			},
			Event::Worktree { path, changes } => {
				let index = self.snap.worktrees.iter().position(|tree| {
					tree.kind == crate::model::WorktreeKind::Linked
						&& tree.path == path
						&& tree.changes != changes
				})?;
				Rc::make_mut(&mut self.snap).worktrees[index].changes = changes;
			},
			Event::Status { working, operation } => {
				if ticket < self.tickets.snapshot {
					return None;
				}
				self.read_landed(false);
				if self.snap.working == working && self.snap.operation == operation {
					return None;
				}
				let changed = self.open_changed(&working);
				let snap = Rc::make_mut(&mut self.snap);
				snap.working = working;
				snap.operation = operation;
				self.after_status(changed);
			},
			Event::Detail(detail) => {
				if ticket != self.tickets.detail {
					return None;
				}
				self.detail = Some(Rc::from(detail));
			},
			Event::Range(range) => {
				if ticket != self.tickets.range {
					return None;
				}
				self.range = Some(Rc::from(range));
			},
			Event::Review(detail) => {
				if self.compared(ticket, None) {
					return None;
				}
				let review = self.reviews.iter_mut().find(|r| r.ticket == ticket)?;
				review.detail = Some(Rc::from(detail));
				review.error = None;
			},
			Event::DiffStream(update) => {
				let open = self.open.as_mut().filter(|_| ticket == self.tickets.diff)?;
				Sides::apply(&mut open.sides, ticket, *update);
			},
			Event::Diff(doc) => {
				let open = self.open.as_mut().filter(|_| ticket == self.tickets.diff)?;
				if let Some(sides) = &mut open.sides {
					sides.doc = sides.ticket == ticket;
				}
				let rows = doc.rows.len();
				open.rows.retain(|&r| r < rows);
				open.hunk = open.hunk.min(doc.hunks.len().saturating_sub(1));
				if std::mem::take(&mut open.land_last)
					&& let Some(last) = doc.hunks.last()
				{
					open.hunk = doc.hunks.len() - 1;
					open.seek = Some(last.row);
				}
				open.error = None;
				open.doc = Some(Arc::from(doc));
				if let Some(search) = &mut open.search {
					search.hits = diff_hits(open.doc.as_deref(), &search.query);
					search.cur = search.cur.min(search.hits.len().saturating_sub(1));
				}
			},
			Event::Peek(peeked) => {
				let peek = self.peek.as_mut().filter(|_| ticket == self.tickets.peek)?;
				peek.error = None;
				match peeked {
					Peeked::Doc(doc) => peek.doc = Some(Arc::from(doc)),
					Peeked::Unsupported => peek.unsupported = true,
				}
			},
			Event::File(file) => {
				let open = self.open.as_mut().filter(|_| ticket == self.tickets.file)?;
				open.error = None;
				open.file = Some(Rc::from(file));
			},
			Event::WholeSides(file) => {
				let open = self
					.open
					.as_mut()
					.filter(|o| ticket == self.tickets.whole && o.request.path == file.path)?;
				open.whole = Some(Ok(Rc::from(file)));
			},
			Event::FileHistory { path, commits } => {
				let open = self
					.open
					.as_mut()
					.filter(|o| ticket == self.tickets.history && o.request.path == path)?;
				let newest = commits.first().map(|c| c.id.clone());
				let pick = open.mode == OpenMode::History && open.picked.is_none();
				open.history = Some(Rc::new(commits));
				// History mode shows the newest change until another is picked.
				if pick && let Some(id) = newest {
					self.pick_history(&id);
				}
			},
			Event::Patch { scope, text, agents } => {
				if ticket != self.tickets.patch {
					return None;
				}
				return Some(AiPatch { scope, text, agents });
			},
			Event::HeadMessage { subject, body } => {
				if ticket != self.tickets.head {
					return None;
				}
				if self.composer.amend && self.composer.summary.is_empty() {
					self.composer.summary = subject;
					self.composer.body = body;
					self.composer.stamp += 1;
				}
			},
			Event::RepoPrefs(prefs) => {
				if ticket != self.tickets.prefs {
					return None;
				}
				self.prefs = Some(prefs);
			},
			Event::Done { op, result } => self.done(ticket, op, result, notes, quiet),
			Event::StageUnits(units) => {
				let staging = self
					.staging
					.as_mut()
					.filter(|s| s.reading.as_ref().is_some_and(|(t, _)| *t == ticket))?;
				let (_, ai) = staging.reading.take()?;
				match units {
					Ok(units) => {
						tracing::debug!(
							units = units.units.len(),
							files = units.paths.len(),
							"ai staging judging"
						);
						let judge = ai_stage::Judge::new(staging.instruction.clone(), ai, units);
						judge.progress().clone_into(&mut staging.progress);
						staging.judge = Some(judge);
					},
					Err(error) => {
						tracing::warn!(error = %error, "ai staging could not read the changes");
						notes.push(Level::Error, tr!("ai-stage.failed"), error.clone());
						staging.done = Some(Err(error));
					},
				}
			},
			Event::Failed { what, error } => {
				if let Some(slot) = self.blobs.get_mut(&ticket) {
					*slot = Some(Blob::Failed(error));
					return None;
				}
				if self.compared(ticket, Some(&error)) {
					return None;
				}
				self.failed(ticket, &what, &error, notes);
			},
			// Viewers take it; nothing the git views render changed.
			Event::Blob { blob, .. } => {
				if let Some(slot) = self.blobs.get_mut(&ticket) {
					*slot = Some(blob);
				}
				return None;
			},
		}
		self.touch();
		None
	}

	/// A background read failed: surfaces it where it was asked for.
	fn failed(&mut self, ticket: u64, what: &str, error: &str, notes: &mut Notes) {
		let t = self.tickets;
		if let Some(peek) = self.peek.as_mut().filter(|_| ticket == t.peek) {
			peek.error = Some(error.to_owned());
			return;
		}
		if what == "whole sides" {
			// What was drawn from them shows the rows instead; the diff
			// stands (and an older read's failure is moot).
			if let Some(open) = self.open.as_mut().filter(|_| ticket == t.whole) {
				open.whole = Some(Err(error.to_owned()));
			}
			return;
		}
		if let Some(open) = &mut self.open
			&& (ticket == t.diff || ticket == t.file || ticket == t.history)
		{
			open.error = Some(error.to_owned());
			return;
		}
		if let Some(review) = self.reviews.iter_mut().find(|r| r.ticket == ticket) {
			review.error = Some(error.to_owned());
			return;
		}
		if ticket == t.patch
			&& let Some(ai) = &mut self.ai
		{
			ai.state = AiState::Failed(error.to_owned());
			return;
		}
		let title = match what {
			"detail" => tr!("repo.load-detail-failed").into_owned(),
			"range" => tr!("repo.load-range-failed").into_owned(),
			"review" => tr!("repo.load-review-failed").into_owned(),
			"peek" => tr!("repo.load-peek-failed").into_owned(),
			"file" => tr!("repo.load-file-failed").into_owned(),
			"file history" => tr!("repo.load-file-history-failed").into_owned(),
			"patch" => tr!("repo.load-patch-failed").into_owned(),
			"head message" => tr!("repo.load-head-message-failed").into_owned(),
			"repository preferences" => tr!("repo.load-repository-preferences-failed").into_owned(),
			"snapshot" => tr!("repo.load-snapshot-failed").into_owned(),
			"status" => tr!("repo.load-status-failed").into_owned(),
			"refresh" => tr!("repo.load-refresh-failed").into_owned(),
			"diff" => tr!("repo.load-diff-failed").into_owned(),
			_ => tr!("repo.load-other-failed", what = what),
		};
		notes.push(Level::Error, title, error);
	}

	/// An operation finished.
	fn done(
		&mut self,
		ticket: u64,
		op: Op,
		result: Result<Outcome, String>,
		notes: &mut Notes,
		quiet: Quiet,
	) {
		self.running.retain(|p| p.ticket != ticket);
		self.pending_kinds.retain(|(id, _)| *id != ticket);
		if let Some(staging) = &mut self.staging
			&& let Some((_, outcome)) = staging.applying.take_if(|(id, _)| *id == ticket)
		{
			staging.done = Some(result.as_ref().map(|_| outcome).map_err(Clone::clone));
		}
		if let Some(at) = self.observers.iter().position(|(id, _)| *id == ticket) {
			let (_, sender) = self.observers.swap_remove(at);
			let answer = result
				.as_ref()
				.map(|outcome| outcome.message.clone())
				.map_err(Clone::clone);
			let _ = sender.send(answer);
		}
		match result {
			Ok(outcome) => {
				match (&op, outcome.record) {
					(Op::Undo(record), _) => self.redo.push(record.clone()),
					(Op::Redo(record), _) => self.undo.push(record.clone()),
					(_, Some(record)) => {
						self.undo.push(record);
						self.redo.clear();
					},
					(_, None) => {},
				}
				match &op {
					Op::Commit { .. } => {
						self.composer =
							Composer { stamp: self.composer.stamp + 1, ..Composer::default() };
						self.checked.clear();
					},
					Op::Reword { .. } => self.ai = None,
					Op::Fetch { .. } | Op::Pull(_) => {
						self.last_fetch = Some(jiff::Timestamp::now().as_second());
					},
					Op::StageHunk { path, .. } => {
						// The index moved under the edited file: fresh bases.
						if let Some(open) = self
							.open
							.as_ref()
							.filter(|o| o.request.path == *path && o.mode == OpenMode::File)
						{
							let request = open.request.clone();
							self.load_open(request, OpenMode::File, true);
						}
					},
					Op::StageLines { .. } | Op::UnstageLines { .. } | Op::DiscardLines { .. } => {
						if let Some(open) = &mut self.open {
							open.rows.clear();
							open.anchor = None;
						}
					},
					Op::LfsTrack(_) | Op::LfsUntrack(_) | Op::SparseSet(_) | Op::SparseDisable => {
						self.load_prefs();
					},
					Op::StageAll if std::mem::take(&mut self.compose_after_stage) => {
						self.tickets.patch = self
							.worker
							.submit(Job::Patch { scope: Scope::Staged, agents: false });
					},
					_ => {},
				}
				if quiet.success || ticket == self.tickets.fetch {
					return;
				}
				if let Some(commit) = outcome.commit {
					notes.committed(
						RepoPlace::new(self.host, self.root.clone()),
						outcome.message,
						commit,
					);
				} else {
					notes.push(Level::Success, outcome.message, "");
				}
			},
			Err(error) => {
				if matches!(op, Op::StageAll)
					&& std::mem::take(&mut self.compose_after_stage)
					&& let Some(ai) = &mut self.ai
				{
					ai.state = AiState::Failed(error.clone());
				}
				if !quiet.failure {
					notes.push(
						Level::Error,
						tr!("repo.operation-failed", operation = op_label(&op)),
						error,
					);
				}
			},
		}
	}

	/// The graph can render a preview before [`Self::ready`] permits writes.
	pub fn has_snapshot(&self) -> bool {
		self.ready || self.snap.provisional
	}

	/// Replaces the whole snapshot (history, refs and status).
	pub fn set_snapshot(&mut self, snap: Rc<Snapshot>) {
		self.snap = snap;
		self.history += 1;
	}

	/// Changes with every [`Self::set_snapshot`] and only then: equal values
	/// mean the commits, their layout and every ref are unchanged, whatever
	/// happened to the working tree.
	pub const fn history(&self) -> u64 {
		self.history
	}

	/// Keeps selection, detail and the open diff consistent with a new
	/// snapshot; `changed`: the open file's status entry changed
	/// ([`Self::open_changed`]).
	fn after_snapshot(&mut self, changed: bool) {
		if let Some(search) = &mut self.search {
			search.hits = graph_hits(&self.snap.commits, &search.query);
			search.cur = search.cur.min(search.hits.len().saturating_sub(1));
		}
		// A truncated or history-only preview can't tell us a selected
		// commit or an open working-tree file is gone.
		if self.snap.provisional {
			return;
		}
		if let Selection::Commits { ids, anchor } = &mut self.sel {
			let snap = &self.snap;
			ids.retain(|id| {
				snap.has_more
					|| snap.commits.iter().any(|c| &c.id == id)
					|| snap.stashes.iter().any(|s| &s.target == id)
			});
			if ids.is_empty() {
				self.sel = Selection::None;
				self.detail = None;
				self.range = None;
			} else if !ids.contains(anchor) {
				anchor.clone_from(&ids[0]);
			}
		}
		self.after_status(changed);
	}

	/// Whether the open working-tree file's status entry in `working` differs
	/// from the current one, or carries no stamp for the open scope (a host
	/// running an older Tern), so a change to its content cannot be ruled
	/// out. False when no working-tree diff is open.
	fn open_changed(&self, working: &Working) -> bool {
		let Some(open) = &self.open else {
			return false;
		};
		let scope = &open.request.scope;
		if !matches!(scope, Scope::Staged | Scope::Unstaged) {
			return false;
		}
		let path = &open.request.path;
		let new = working.files.iter().find(|f| &f.path == path);
		let old = self.snap.working.files.iter().find(|f| &f.path == path);
		new != old || new.is_some_and(|f| f.stamp(scope) == 0)
	}

	/// Keeps a working-tree diff in step with the new status: reloads it
	/// when its file's entry `changed` ([`Self::open_changed`]), switches it
	/// to the other scope when its own emptied, closes it when its file left
	/// the status. Shows every kind again in a list left without the one it
	/// showed alone, or with it alone.
	fn after_status(&mut self, changed: bool) {
		let files = &self.snap.working.files;
		let keeps = |kind: Change, side: fn(&WorkingFile) -> Option<Change>| {
			let mut kinds = files.iter().filter_map(side);
			kinds.clone().any(|c| c == kind) && kinds.any(|c| c != kind)
		};
		self.only.unstaged = self.only.unstaged.filter(|&k| keeps(k, |f| f.unstaged));
		self.only.staged = self.only.staged.filter(|&k| keeps(k, |f| f.staged));
		let Some(open) = &self.open else {
			return;
		};
		let scope = open.request.scope.clone();
		if !matches!(scope, Scope::Staged | Scope::Unstaged) {
			return;
		}
		let file = self
			.snap
			.working
			.files
			.iter()
			.find(|f| f.path == open.request.path);
		let (staged, unstaged) = file.map_or_default(|f| (f.staged.is_some(), f.unstaged.is_some()));
		let next = match scope {
			Scope::Staged if staged => Some(Scope::Staged),
			Scope::Unstaged if unstaged => Some(Scope::Unstaged),
			_ if staged => Some(Scope::Staged),
			_ if unstaged => Some(Scope::Unstaged),
			_ => None,
		};
		match next {
			Some(next) if next == scope && !changed => {},
			Some(scope) => {
				let mode = open.mode;
				let mut request = open.request.clone();
				request.scope = scope;
				self.load_open(request, mode, true);
			},
			None => self.open = None,
		}
		self
			.checked
			.retain(|p| self.snap.working.files.iter().any(|f| &f.path == p));
	}

	// ---------------------------------------------------------------- reads

	/// Re-reads status (and history when refs moved), whatever an earlier
	/// refresh costs: window focus, a finished command, a manual refresh.
	/// Periodic polls ask [`Self::poll_due`] first.
	pub fn refresh(&mut self) {
		self.ask_refresh();
	}

	/// [`Self::refresh`], returning its ticket.
	fn ask_refresh(&mut self) -> u64 {
		let ticket = self.worker.submit(Job::Refresh);
		self.refreshing = Some((ticket, Instant::now()));
		ticket
	}

	/// Starts comparing the branch checked out now with `base` (`None`: the
	/// branch it is compared with by default), for a command that waits on it:
	/// reads `HEAD` again, which may have moved since the last snapshot, then
	/// the comparison. The answer goes to [`Self::take_comparison`] and to no
	/// review.
	pub fn compare_branch(&mut self, base: Option<String>) -> u64 {
		let ticket = self.ask_refresh();
		self
			.comparisons
			.push(Comparison { ticket, base, step: Compare::Head });
		ticket
	}

	/// The answer to [`Self::compare_branch`]'s `ticket` once it is there
	/// (taken once): the source comparing the branch, which can be read, or
	/// why there is none.
	pub fn take_comparison(&mut self, ticket: u64) -> Option<Result<ReviewSource, String>> {
		let at = self
			.comparisons
			.iter()
			.position(|c| c.ticket == ticket && matches!(c.step, Compare::Done(_)))?;
		match self.comparisons.swap_remove(at).step {
			Compare::Done(answer) => Some(answer),
			Compare::Head | Compare::Source(..) => None,
		}
	}

	/// Whether a periodic poll may refresh it at `now`: no refresh is
	/// unanswered, and it rested [`POLL_REST`] times the last one's duration
	/// since that one was answered.
	pub fn poll_due(&self, now: Instant) -> bool {
		self.refreshing.is_none() && self.rest_until.is_none_or(|until| now >= until)
	}

	/// Notes an event answering a refresh with `ticket` at `now`: the worker
	/// answers a run of queued refreshes once, with the newest ticket, so it
	/// answers every refresh asked up to `ticket`.
	fn refresh_answered(&mut self, ticket: u64, now: Instant) {
		let Some((asked, at)) = self.refreshing.filter(|&(asked, _)| ticket >= asked) else {
			return;
		};
		let took = now.saturating_duration_since(at);
		tracing::trace!(ticket = asked, took_ms = took.as_millis(), "refresh answered");
		self.refreshing = None;
		self.rest_until = Some(now + took * POLL_REST);
		self.read.took = took;
	}

	/// Counts a status read that landed, or `failed` ([`Self::status_read`]).
	fn read_landed(&mut self, failed: bool) {
		self.read.count += 1;
		self.read.at = Some(Instant::now());
		self.read.failed = failed;
	}

	/// The status reads applied so far: their number moves with each one
	/// that landed (the working tree in [`Self::snap`] may be unchanged).
	pub const fn status_read(&self) -> StatusRead {
		self.read
	}

	/// The working tree as [`stencil_vcs::git::GitRepo::status`] reports it,
	/// from the latest snapshot: what the Files pane shows of a repository
	/// whose status runs it lends here. This read lists every untracked file
	/// (where `git status` alone collapses a wholly untracked folder, so the
	/// untracked count may be higher) and a rename as one path.
	pub fn worktree_status(&self) -> stencil_vcs::WorktreeStatus {
		let entries = self
			.snap
			.working
			.files
			.iter()
			.map(|f| stencil_vcs::PathStatus {
				path:   f.path.clone().into_bytes(),
				status: file_status(f),
				dir:    false,
			})
			.collect();
		stencil_vcs::WorktreeStatus { summary: self.worktree_summary(), entries }
	}

	/// The branch and change counts of [`Self::worktree_status`], without
	/// listing the files: what the pane headers show of a repository a git
	/// view keeps reading.
	pub fn worktree_summary(&self) -> stencil_vcs::WorktreeSummary {
		use stencil_vcs::{FileStatus, WorktreeSummary};

		let snap = &self.snap;
		let branch = snap.head.branch();
		let tracking = branch.and_then(|name| {
			snap
				.branches
				.iter()
				.find(|b| b.remote.is_none() && b.name == name)
		});
		let mut summary = WorktreeSummary {
			branch: branch.map(str::to_owned),
			commit: snap.head.oid().map(str::to_owned),
			upstream: tracking.and_then(|b| b.upstream.clone()),
			ahead: tracking.map_or(0, |b| b.ahead),
			behind: tracking.map_or(0, |b| b.behind),
			..WorktreeSummary::default()
		};
		for f in &snap.working.files {
			match file_status(f) {
				FileStatus::Conflicted => summary.conflicted += 1,
				FileStatus::Untracked => summary.untracked += 1,
				_ => {
					summary.staged += u32::from(f.staged.is_some());
					summary.modified += u32::from(f.unstaged.is_some());
				},
			}
		}
		summary
	}

	/// Explicit reload: re-read the graph and all worktrees even when refs
	/// match.
	pub fn reload(&mut self) {
		self.tickets.snapshot = self
			.worker
			.submit(Job::Snapshot { limit: self.snap.limit.max(FIRST_PAGE) });
	}

	/// Doubles the history limit (graph paging), up to [`MAX_LIMIT`].
	pub fn load_more(&mut self) {
		if !self.snap.has_more || self.limit >= MAX_LIMIT {
			return;
		}
		self.limit = (self.limit * 2).min(MAX_LIMIT);
		self.tickets.snapshot = self.worker.submit(Job::Snapshot { limit: self.limit });
	}

	/// Whether a history page is loading.
	pub fn loading_more(&self) -> bool {
		self.snap.commits.len() < self.limit && self.snap.has_more
	}

	/// Loads LFS and sparse checkout state.
	pub fn load_prefs(&mut self) {
		self.tickets.prefs = self.worker.submit(Job::RepoPrefs);
	}

	// ------------------------------------------------------------ selection

	/// Selects the working tree.
	pub fn select_wip(&mut self) {
		self.select_tree(Selection::Wip);
	}

	/// Selects the working tree of the linked worktree at `root`.
	pub fn select_worktree(&mut self, root: PathBuf) {
		self.select_tree(Selection::Worktree(root));
	}

	/// Selects a working tree (`sel`), dropping the commit detail.
	fn select_tree(&mut self, sel: Selection) {
		let before = self.place();
		self.sel = sel;
		self.detail = None;
		self.range = None;
		self.ai = None;
		self.touch();
		self.record(before);
	}

	/// Clears the selection (closes the inspector).
	pub fn clear_selection(&mut self) {
		let before = self.place();
		self.unselect();
		self.record(before);
	}

	/// Clears the selection without recording a history step.
	fn unselect(&mut self) {
		self.sel = Selection::None;
		self.detail = None;
		self.range = None;
		self.ai = None;
		self.touch();
	}

	/// Clicks commit `id`: plain selects it, `extend` (Shift) selects the
	/// graph range from the anchor, `toggle` (⌘) adds or removes it.
	pub fn select_commit(&mut self, id: &str, extend: bool, toggle: bool) {
		let before = self.place();
		self.pick_commit(id, extend, toggle);
		self.record(before);
	}

	/// [`Self::select_commit`] without recording a history step.
	fn pick_commit(&mut self, id: &str, extend: bool, toggle: bool) {
		let index = |id: &str| self.snap.commits.iter().position(|c| c.id == id);
		let ids = match (&self.sel, extend, toggle) {
			(Selection::Commits { anchor, .. }, true, _) => {
				let (Some(a), Some(b)) = (index(anchor), index(id)) else {
					return self.pick_commit(id, false, false);
				};
				let (lo, hi) = (a.min(b), a.max(b));
				let ids = self.snap.commits[lo..=hi]
					.iter()
					.map(|c| c.id.clone())
					.collect();
				self.sel = Selection::Commits { ids, anchor: anchor.clone() };
				None
			},
			(Selection::Commits { ids, .. }, false, true) => {
				let mut ids = ids.clone();
				if let Some(at) = ids.iter().position(|i| i == id) {
					ids.remove(at);
				} else {
					ids.push(id.to_owned());
				}
				ids.sort_by_key(|i| index(i).unwrap_or(usize::MAX));
				Some(ids)
			},
			_ => Some(vec![id.to_owned()]),
		};
		if let Some(ids) = ids {
			if ids.is_empty() {
				return self.unselect();
			}
			self.sel = Selection::Commits { ids, anchor: id.to_owned() };
		}
		self.ai = None;
		self.load_selection();
		self.touch();
	}

	/// Requests the detail (one commit) or range detail (several) of the
	/// selection.
	fn load_selection(&mut self) {
		let Selection::Commits { ids, .. } = &self.sel else {
			return;
		};
		if let [id] = ids.as_slice() {
			if self
				.detail
				.as_ref()
				.is_some_and(|d| &d.id == id && (d.tree.is_some() || !self.all_files))
			{
				return;
			}
			self.range = None;
			self.tickets.detail = self
				.worker
				.submit(Job::Detail { id: id.clone(), tree: self.all_files });
		} else {
			let (newest, oldest) = (ids[0].clone(), ids[ids.len() - 1].clone());
			if self
				.range
				.as_ref()
				.is_some_and(|r| r.newest == newest && r.oldest == oldest)
			{
				return;
			}
			self.detail = None;
			self.tickets.range = self.worker.submit(Job::Range { oldest, newest });
		}
	}

	/// Reads what review `source` holds into [`Self::review`] (again: a
	/// branch's tip may have moved), the files read before for the same
	/// source showing until it lands.
	pub fn read_review(&mut self, source: ReviewSource) {
		let ticket = self.worker.submit(Job::Review(source.clone()));
		if let Some(review) = self.reviews.iter_mut().find(|r| r.source == source) {
			review.ticket = ticket;
			review.error = None;
		} else {
			self
				.reviews
				.push(ReviewRead { source, detail: None, error: None, ticket });
		}
		self.touch();
	}

	/// What was read of review `source`, once asked for
	/// ([`Self::read_review`]).
	pub fn review(&self, source: &ReviewSource) -> Option<&ReviewRead> {
		self.reviews.iter().find(|r| r.source == *source)
	}

	/// Whether every review source asked for was read, or could not be.
	pub fn reviews_read(&self) -> bool {
		self
			.reviews
			.iter()
			.all(|r| r.detail.is_some() || r.error.is_some())
	}

	/// Forgets the review sources `keep` says no review reads.
	pub fn keep_reviews(&mut self, keep: impl Fn(&ReviewSource) -> bool) {
		self.reviews.retain(|r| keep(&r.source));
	}

	/// Selects a commit outside the graph (a stash entry) to show its
	/// detail.
	pub fn inspect(&mut self, id: &str) {
		let before = self.place();
		self.sel = Selection::Commits { ids: vec![id.to_owned()], anchor: id.to_owned() };
		self.ai = None;
		self.load_selection();
		self.touch();
		self.record(before);
	}

	/// Selects `id` and scrolls the graph to it, paging history in when it
	/// is not loaded yet.
	pub fn jump(&mut self, id: &str) {
		match self
			.snap
			.commits
			.iter()
			.position(|c| c.id == id || c.id.starts_with(id))
		{
			Some(row) => {
				let id = self.snap.commits[row].id.clone();
				self.select_commit(&id, false, false);
				self.reveal = Some(row);
			},
			None => self.load_more(),
		}
		self.touch();
	}

	/// Moves the single selection `delta` rows (J/K, ↑/↓ in the graph).
	pub fn step(&mut self, delta: isize) {
		let commits = &self.snap.commits;
		if commits.is_empty() {
			return;
		}
		let current = match &self.sel {
			Selection::Commits { anchor, .. } => commits.iter().position(|c| &c.id == anchor),
			_ => None,
		};
		let next =
			current.map_or_default(|at| at.saturating_add_signed(delta).min(commits.len() - 1));
		let id = commits[next].id.clone();
		self.select_commit(&id, false, false);
		self.reveal = Some(next);
	}

	/// Toggles "View all files" (reloads the detail with the tree).
	pub fn toggle_all_files(&mut self) {
		self.all_files = !self.all_files;
		self.load_selection();
		self.touch();
	}

	/// Checks working-tree `paths` for "Stage selected", or unchecks them
	/// when every one already is.
	pub fn toggle_checked(&mut self, paths: &[String]) {
		if paths.iter().all(|p| self.checked.contains(p)) {
			for p in paths {
				self.checked.remove(p);
			}
		} else {
			for p in paths {
				if !self.checked.contains(p) {
					self.checked.insert(p.clone());
				}
			}
		}
		self.touch();
	}

	/// Shows only `kind` changes in the working tree's `scope` list
	/// ([`Scope::Unstaged`] or [`Scope::Staged`]), or every kind again when
	/// it shows only `kind` already.
	pub fn toggle_only(&mut self, scope: &Scope, kind: Change) {
		let only = match scope {
			Scope::Unstaged => &mut self.only.unstaged,
			Scope::Staged => &mut self.only.staged,
			Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. } => return,
		};
		*only = (*only != Some(kind)).then_some(kind);
		self.touch();
	}

	// ---------------------------------------------------------- back / forward

	/// Where the user is now.
	fn place(&self) -> Place {
		Place {
			sel:  self.sel.clone(),
			open: self.open.as_ref().map(|o| {
				let mut request = o.request.clone();
				request.scope = o.home.clone();
				request.whitespace = Whitespace::Exact;
				(request, o.mode)
			}),
		}
	}

	/// Records `before` as a back step when the user moved away from it:
	/// the forward stack clears, repeats collapse and the oldest step goes
	/// past [`NAV_DEPTH`].
	fn record(&mut self, before: Place) {
		if before == self.place() {
			return;
		}
		self.nav.searching = false;
		self.nav.forward.clear();
		if self.nav.back.last() != Some(&before) {
			self.nav.back.push(before);
			if self.nav.back.len() > NAV_DEPTH {
				self.nav.back.remove(0);
			}
		}
	}

	/// Whether `place` differs from `here` and its selection still exists.
	fn can_visit(&self, place: &Place, here: &Place) -> bool {
		place != here
			&& match &place.sel {
				Selection::Commits { ids, .. } => ids.iter().any(|id| self.has_commit(id)),
				_ => true,
			}
	}

	/// Whether commit `id` is loaded (or may be, while history continues).
	fn has_commit(&self, id: &str) -> bool {
		let snap = &self.snap;
		snap.has_more
			|| snap.commits.iter().any(|c| c.id == id)
			|| snap.stashes.iter().any(|s| s.target == id)
	}

	/// Whether there is somewhere to go `way`.
	pub fn can_travel(&self, way: Travel) -> bool {
		let here = self.place();
		self.nav.stack(way).iter().any(|p| self.can_visit(p, &here))
	}

	/// Goes back or forward one step, skipping steps that no longer exist;
	/// false when there is nowhere to go.
	pub fn travel(&mut self, way: Travel) -> bool {
		let here = self.place();
		let (mut from, mut to) = match way {
			Travel::Back => {
				(std::mem::take(&mut self.nav.back), std::mem::take(&mut self.nav.forward))
			},
			Travel::Forward => {
				(std::mem::take(&mut self.nav.forward), std::mem::take(&mut self.nav.back))
			},
		};
		let mut next = None;
		while let Some(place) = from.pop() {
			if self.can_visit(&place, &here) {
				next = Some(place);
				break;
			}
		}
		if next.is_some() {
			to.push(here);
		}
		(self.nav.back, self.nav.forward) = match way {
			Travel::Back => (from, to),
			Travel::Forward => (to, from),
		};
		let Some(place) = next else {
			return false;
		};
		self.nav.searching = false;
		self.visit(place);
		true
	}

	/// Restores `place`: its selection (dropping commits that are gone,
	/// revealing the anchor in the graph) and its open file.
	fn visit(&mut self, place: Place) {
		self.ai = None;
		match place.sel {
			Selection::Commits { mut ids, mut anchor } => {
				ids.retain(|id| self.has_commit(id));
				if !ids.contains(&anchor) {
					anchor.clone_from(&ids[0]);
				}
				self.reveal = self.snap.commits.iter().position(|c| c.id == anchor);
				self.sel = Selection::Commits { ids, anchor };
				self.load_selection();
			},
			sel => {
				self.sel = sel;
				self.detail = None;
				self.range = None;
			},
		}
		let now = self.place().open;
		match place.open {
			Some(open) if now.as_ref() == Some(&open) => {},
			Some((mut request, mode)) => {
				request.whitespace = self.whitespace;
				self.load_open(request, mode, false);
				self.after_status(false);
			},
			None => self.open = None,
		}
		self.touch();
	}

	// --------------------------------------------------------------- search

	/// Opens graph search (or keeps it open).
	pub fn open_search(&mut self) {
		if self.search.is_none() {
			self.search = Some(Search::default());
			self.touch();
		}
	}

	/// Closes graph search.
	pub fn close_search(&mut self) {
		self.search = None;
		self.touch();
	}

	/// Sets the graph search query and jumps to the first hit.
	pub fn set_search(&mut self, query: &str) {
		let hits = graph_hits(&self.snap.commits, query);
		self.search = Some(Search { query: query.to_owned(), hits, cur: 0 });
		self.show_hit();
	}

	/// Moves to the next (`1`) or previous (`-1`) hit, wrapping.
	pub fn search_step(&mut self, delta: isize) {
		let Some(search) = &mut self.search else {
			return;
		};
		if search.hits.is_empty() {
			return;
		}
		let n = search.hits.len();
		search.cur = (search.cur as isize + delta).rem_euclid(n as isize) as usize;
		self.show_hit();
	}

	/// Selects and reveals the current hit.
	fn show_hit(&mut self) {
		let hit = self
			.search
			.as_ref()
			.and_then(|s| s.hits.get(s.cur).copied());
		if let Some(row) = hit {
			// One step back leaves the whole search, not each hit typed past.
			let before = self.place();
			let id = self.snap.commits[row].id.clone();
			self.pick_commit(&id, false, false);
			self.reveal = Some(row);
			if !self.nav.searching && before != self.place() {
				self.record(before);
				self.nav.searching = true;
			}
		}
		self.touch();
	}

	// ----------------------------------------------------------------- diff

	/// Opens a file's diff (or its whole file / history, per `mode`), with
	/// the session's whitespace mode.
	pub fn open_file(&mut self, mut request: DiffRequest, mode: OpenMode) {
		let before = self.place();
		request.whitespace = self.whitespace;
		self.load_open(request, mode, false);
		self.touch();
		self.record(before);
	}

	/// Sets how diffs treat whitespace and reloads the open diff with it.
	pub fn set_whitespace(&mut self, whitespace: Whitespace) {
		if self.whitespace == whitespace {
			return;
		}
		self.whitespace = whitespace;
		if let Some(open) = &self.open
			&& open.mode != OpenMode::File
		{
			let mut request = open.request.clone();
			request.whitespace = whitespace;
			let mode = open.mode;
			self.load_open(request, mode, true);
		}
		self.touch();
	}

	/// The files `]` / `[` step through for the open file's scope, in the
	/// inspector's order: the unstaged then the staged working-tree files,
	/// or the selected commit's (range's) files, or a review source's, each
	/// by path.
	pub fn file_list(&self) -> Vec<DiffRequest> {
		let Some(open) = &self.open else {
			return Vec::new();
		};
		let whitespace = self.whitespace;
		let request = |path: &str, old_path: Option<&String>, scope: Scope| DiffRequest {
			path: path.to_owned(),
			old_path: old_path.cloned(),
			scope,
			whitespace,
		};
		let committed = |files: &[crate::model::FileChange], scope: &Scope| {
			let mut files: Vec<DiffRequest> = files
				.iter()
				.map(|f| request(&f.path, f.old_path.as_ref(), scope.clone()))
				.collect();
			files.sort_by(|a, b| a.path.cmp(&b.path));
			files
		};
		let reviewed = |scope: &Scope| {
			self
				.reviews
				.iter()
				.filter_map(|r| r.detail.as_ref())
				.find(|d| d.scope == *scope)
				.map(|d| committed(&d.files, scope))
		};
		match &open.home {
			Scope::Staged | Scope::Unstaged => {
				let mut files = self.working_files(&Scope::Unstaged);
				files.extend(self.working_files(&Scope::Staged));
				files
			},
			scope @ Scope::Commit(id) => self
				.detail
				.as_ref()
				.filter(|d| &d.id == id)
				.map(|d| committed(&d.files, scope))
				.or_else(|| reviewed(scope))
				.unwrap_or_default(),
			scope @ Scope::Range { oldest, newest } => self
				.range
				.as_ref()
				.filter(|r| &r.oldest == oldest && &r.newest == newest)
				.map(|r| committed(&r.files, scope))
				.or_else(|| reviewed(scope))
				.unwrap_or_default(),
			scope @ Scope::Compare { .. } => reviewed(scope).unwrap_or_default(),
		}
	}

	/// The working-tree files with a change on side `scope` (`Unstaged` or
	/// `Staged`; any other scope has none), by path: what that side's list
	/// shows.
	pub fn working_files(&self, scope: &Scope) -> Vec<DiffRequest> {
		let staged = match scope {
			Scope::Staged => true,
			Scope::Unstaged => false,
			Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. } => return Vec::new(),
		};
		let mut files: Vec<DiffRequest> = self
			.snap
			.working
			.files
			.iter()
			.filter(|f| {
				if staged {
					f.staged.is_some()
				} else {
					f.unstaged.is_some()
				}
			})
			.map(|f| DiffRequest {
				path:       f.path.clone(),
				old_path:   f.old_path.clone().filter(|_| staged),
				scope:      scope.clone(),
				whitespace: self.whitespace,
			})
			.collect();
		files.sort_by(|a, b| a.path.cmp(&b.path));
		files
	}

	/// Shows the next (`1`) or previous (`-1`) file of [`Self::file_list`]
	/// (`last`: landing on its last hunk); false at either end.
	pub fn step_file(&mut self, delta: isize, last: bool) -> bool {
		let Some(open) = &self.open else {
			return false;
		};
		let files = self.file_list();
		let at = files
			.iter()
			.position(|f| f.path == open.request.path && f.scope == open.home);
		let Some(next) = adjacent(at, files.len(), delta) else {
			return false;
		};
		let request = files[next].clone();
		self.open_file(request, OpenMode::Diff);
		if let Some(open) = &mut self.open {
			open.land_last = last;
		}
		true
	}

	/// Alt+↓ / Alt+↑: the next or previous hunk, rolling into the adjacent
	/// file at either end (landing on its first or last hunk).
	pub fn hunk_or_file(&mut self, delta: isize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let hunks = open.diff().map_or_default(|d| d.hunks.len());
		match hunk_move(open.hunk, hunks, delta) {
			HunkMove::To(hunk) => {
				open.hunk = hunk;
				open.seek = open.doc.as_ref().map(|d| d.hunks[hunk].row);
				self.touch();
			},
			HunkMove::Prev => {
				self.step_file(-1, true);
			},
			HunkMove::Next => {
				self.step_file(1, false);
			},
		}
	}

	/// Makes hunk `hunk` of the open diff current and scrolls the view to it
	/// (a press on its band in the minimap); nothing for a hunk it lacks.
	pub fn go_hunk(&mut self, hunk: usize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(row) = open.diff().and_then(|d| d.hunks.get(hunk)).map(|h| h.row) else {
			return;
		};
		open.hunk = hunk;
		open.seek = Some(row);
		self.touch();
	}

	/// Loads what `mode` shows for `request`; `keep` preserves the scroll
	/// position, picks and search of a reload of the same file.
	fn load_open(&mut self, request: DiffRequest, mode: OpenMode, keep: bool) {
		let same = self
			.open
			.as_ref()
			.is_some_and(|o| o.request.path == request.path);
		let mut open = match self.open.take() {
			Some(mut open) if keep && same => {
				open.request = request;
				open.mode = mode;
				open
			},
			Some(old) if same => {
				let mut open = Open::new(request, mode);
				open.history = old.history;
				open.search = old.search;
				open
			},
			_ => Open::new(request, mode),
		};
		match mode {
			OpenMode::Diff => {
				self.tickets.diff = self.worker.submit(Job::Diff(open.request.clone()));
			},
			OpenMode::File => {
				self.tickets.file = self.worker.submit(Job::File(open.request.clone()));
			},
			OpenMode::History => {
				if open.history.is_none() {
					self.tickets.history = self
						.worker
						.submit(Job::FileHistory { path: open.request.path.clone() });
				}
				if open.picked.is_some() {
					self.tickets.diff = self.worker.submit(Job::Diff(open.request.clone()));
				}
			},
		}
		if !keep {
			open.seek = Some(0);
		}
		self.open = Some(open);
	}

	/// Reads the open file's whole text at its new side, with the versions it
	/// is compared with ([`FileDoc::bases`]), into [`Open::whole`] whatever
	/// the mode shows: a diff drawn from the whole sides (a rendered Markdown
	/// diff) reads them there. A new side the file is missing from (a deleted
	/// file) is empty; a failure stays there, apart from the diff's own.
	pub fn load_whole_file(&mut self) {
		let Some(open) = &mut self.open else {
			return;
		};
		open.whole = None;
		self.tickets.whole = self.worker.submit(Job::WholeSides(open.request.clone()));
	}

	/// Closes the diff surface.
	pub fn close_file(&mut self) {
		let before = self.place();
		self.open = None;
		self.touch();
		self.record(before);
	}

	/// Switches the open file between diff, whole file and history.
	pub fn set_mode(&mut self, mode: OpenMode) {
		let Some(open) = &self.open else {
			return;
		};
		if open.mode == mode {
			return;
		}
		let mut request = open.request.clone();
		if mode != OpenMode::History {
			request.scope = open.home.clone();
		}
		self.load_open(request, mode, true);
		self.touch();
	}

	/// Flips a working-tree diff between its staged and unstaged side.
	pub fn toggle_scope(&mut self) {
		let Some(open) = &self.open else {
			return;
		};
		let scope = match open.request.scope {
			Scope::Staged => Scope::Unstaged,
			Scope::Unstaged => Scope::Staged,
			_ => return,
		};
		let file = self
			.snap
			.working
			.files
			.iter()
			.find(|f| f.path == open.request.path);
		let has = file.is_some_and(|f| match scope {
			Scope::Staged => f.staged.is_some(),
			_ => f.unstaged.is_some(),
		});
		if !has {
			return;
		}
		let mut request = open.request.clone();
		request.scope = scope;
		let mode = open.mode;
		self.load_open(request, mode, false);
		self.touch();
	}

	/// Picks a history commit: shows the file's change in it.
	pub fn pick_history(&mut self, id: &str) {
		let Some(open) = &mut self.open else {
			return;
		};
		open.picked = Some(id.to_owned());
		open.request.scope = Scope::Commit(id.to_owned());
		open.doc = None;
		open.sides = None;
		open.seek = Some(0);
		self.tickets.diff = self.worker.submit(Job::Diff(open.request.clone()));
		self.touch();
	}

	/// Moves to the next (`1`) or previous (`-1`) hunk, wrapping.
	pub fn hunk_step(&mut self, delta: isize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(doc) = &open.doc else {
			return;
		};
		if doc.hunks.is_empty() {
			return;
		}
		let n = doc.hunks.len() as isize;
		open.hunk = (open.hunk as isize + delta).rem_euclid(n) as usize;
		open.seek = Some(doc.hunks[open.hunk].row);
		self.touch();
	}

	/// Scrolls the diff to `row` (minimap click), updating the current hunk.
	pub fn seek(&mut self, row: usize) {
		let Some(open) = &mut self.open else {
			return;
		};
		if let Some(doc) = &open.doc {
			open.hunk = doc.hunks.iter().rposition(|h| h.row <= row).unwrap_or(0);
		}
		open.seek = Some(row);
		self.touch();
	}

	/// Picks diff rows for line staging: plain replaces the pick, `extend`
	/// adds the range from the anchor, `toggle` flips one row.
	pub fn pick_row(&mut self, row: usize, extend: bool, toggle: bool) {
		let Some(open) = &mut self.open else {
			return;
		};
		match (open.anchor, extend) {
			(Some(anchor), true) => {
				open.rows.extend(anchor.min(row)..=anchor.max(row));
			},
			_ if toggle => {
				if !open.rows.remove(&row) {
					open.rows.insert(row);
				}
				open.anchor = Some(row);
			},
			_ => {
				open.rows = BTreeSet::from([row]);
				open.anchor = Some(row);
			},
		}
		self.touch();
	}

	/// Clears the row pick.
	pub fn clear_rows(&mut self) {
		if let Some(open) = &mut self.open {
			open.rows.clear();
			open.anchor = None;
			self.touch();
		}
	}

	/// Opens, updates or closes (`None`) find-in-diff.
	pub fn set_diff_search(&mut self, query: Option<&str>) {
		let Some(open) = &mut self.open else {
			return;
		};
		open.search = query.map(|q| {
			let hits = diff_hits(open.doc.as_deref(), q);
			DiffSearch { query: q.to_owned(), hits, cur: 0 }
		});
		if let Some(&row) = open.search.as_ref().and_then(|s| s.hits.first()) {
			open.seek = Some(row);
		}
		self.touch();
	}

	/// Moves find-in-diff to the next or previous hit, wrapping.
	pub fn diff_search_step(&mut self, delta: isize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(search) = &mut open.search else {
			return;
		};
		if search.hits.is_empty() {
			return;
		}
		let n = search.hits.len() as isize;
		search.cur = (search.cur as isize + delta).rem_euclid(n) as usize;
		open.seek = Some(search.hits[search.cur]);
		self.touch();
	}

	/// Makes find-in-diff hit `hit` current and scrolls the view to it (a
	/// press on its tick in the minimap); nothing for a hit it lacks.
	pub fn go_diff_hit(&mut self, hit: usize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(search) = &mut open.search else {
			return;
		};
		let Some(&row) = search.hits.get(hit) else {
			return;
		};
		search.cur = hit;
		open.seek = Some(row);
		self.touch();
	}

	// ------------------------------------------------------------- composer

	/// Edits the composer's subject.
	pub fn set_summary(&mut self, text: &str) {
		text.clone_into(&mut self.composer.summary);
		self.touch();
	}

	/// Edits the composer's body.
	pub fn set_body(&mut self, text: &str) {
		text.clone_into(&mut self.composer.body);
		self.touch();
	}

	/// Toggles amend; turning it on with an empty composer prefills
	/// `HEAD`'s message.
	pub fn toggle_amend(&mut self) {
		self.composer.amend = !self.composer.amend;
		if self.composer.amend && self.composer.summary.is_empty() {
			self.tickets.head = self.worker.submit(Job::HeadMessage);
		} else if !self.composer.amend {
			self.composer.stamp += 1;
			self.composer.summary.clear();
			self.composer.body.clear();
		}
		self.touch();
	}

	/// Whether the composer can commit (staged changes or amend, and a
	/// subject).
	pub fn can_commit(&self) -> bool {
		!self.composer.summary.trim().is_empty()
			&& (self.composer.amend || self.snap.working.staged().next().is_some())
	}

	/// Commits the composer (and pushes when `push`).
	pub fn commit(&mut self, push: bool, notes: &mut Notes) {
		if !self.can_commit() {
			return;
		}
		let c = &self.composer;
		let op = Op::Commit {
			summary: c.summary.trim().to_owned(),
			body: c.body.trim().to_owned(),
			amend: c.amend,
			push,
		};
		self.run(op, notes);
	}

	// ------------------------------------------------------------------- ai

	/// Asks the AI about the selected commit: recompose when unpushed,
	/// explain otherwise. Returns false when nothing is selected.
	pub fn ask_ai_commit(&mut self) -> bool {
		let Some(id) = self.sel.commit().map(str::to_owned) else {
			return false;
		};
		let local = self
			.snap
			.commits
			.iter()
			.find(|c| c.id == id)
			.is_some_and(|c| c.local);
		let task = if local {
			AiAsk::Recompose
		} else {
			AiAsk::Explain
		};
		self.ai = Some(AiPanel { task, commit: Some(id.clone()), state: AiState::Loading });
		// Only Explain reads the project's AGENTS.md; a message rewrite stays on
		// the patch.
		let agents = task == AiAsk::Explain;
		self.tickets.patch = self
			.worker
			.submit(Job::Patch { scope: Scope::Commit(id), agents });
		self.touch();
		true
	}

	/// Asks the AI for a message for the staged changes; with nothing
	/// staged, stages everything first (the empty commit form of `omp git`).
	pub fn ask_ai_compose(&mut self, notes: &mut Notes) {
		let staged = self.snap.working.staged().next().is_some();
		if !staged && !self.snap.working.is_dirty() {
			notes.push(Level::Info, tr!("repo.nothing-to-commit"), tr!("repo.clean-tree"));
			return;
		}
		if !staged && !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		self.ai = Some(AiPanel { task: AiAsk::Compose, commit: None, state: AiState::Loading });
		if staged {
			self.tickets.patch = self
				.worker
				.submit(Job::Patch { scope: Scope::Staged, agents: false });
		} else {
			self.compose_after_stage = true;
			self.run(Op::StageAll, notes);
		}
		self.touch();
	}

	/// Starts AI-assisted staging of the unstaged changes against
	/// `instruction` (conflicted files are skipped), asking `ai`'s model:
	/// the engine reads their units where the repository is
	/// ([`Job::StageUnits`]), then [`Self::step_ai_stage`] judges them.
	pub fn ai_stage(&mut self, instruction: &str, ai: Ai, notes: &mut Notes) {
		let instruction = instruction.trim();
		if instruction.is_empty() || self.staging.as_ref().is_some_and(AiStaging::running) {
			return;
		}
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		let (mut tracked, mut untracked) = (Vec::new(), Vec::new());
		for file in self.snap.working.unstaged() {
			match file.unstaged {
				Some(Change::Untracked) => untracked.push(file.path.clone()),
				Some(Change::Conflicted) | None => {},
				Some(_) => tracked.push(file.path.clone()),
			}
		}
		if tracked.is_empty() && untracked.is_empty() {
			notes.push(Level::Info, tr!("ai-stage.no-unstaged"), "");
			return;
		}
		tracing::debug!(tracked = tracked.len(), untracked = untracked.len(), "ai staging started");
		self.dismiss_ai_stage();
		let ticket = self.worker.submit(Job::StageUnits { tracked, untracked });
		self.staging = Some(AiStaging {
			instruction: instruction.to_owned(),
			progress:    tr!("ai-stage.reading").into_owned(),
			done:        None,
			reading:     Some((ticket, ai)),
			judge:       None,
			applying:    None,
		});
		self.touch();
	}

	/// Stops a running AI staging (its judgments in flight are canceled), or
	/// dismisses a finished one's outcome.
	pub fn dismiss_ai_stage(&mut self) {
		if let Some(judge) = self.staging.take().and_then(|s| s.judge) {
			self.canceled.extend(judge.tickets());
		}
		self.touch();
	}

	/// The AI staging tickets whose answers are no longer wanted, for the
	/// gateway to cancel.
	pub fn take_canceled(&mut self) -> Vec<u64> {
		std::mem::take(&mut self.canceled)
	}

	/// Steps AI staging's judgments with `answers` (it takes its own) from
	/// the repository host's `gateway` (`Err`: why that host has none),
	/// numbering new posts from `tickets`; a decided run stages what it
	/// accepted and finishes with that op. Returns whether anything changed.
	pub fn step_ai_stage(
		&mut self,
		gateway: Result<&dyn Gateway, &str>,
		tickets: &mut u64,
		answers: &mut Vec<(u64, Result<Value, String>)>,
		notes: &mut Notes,
	) -> bool {
		let Some(staging) = &mut self.staging else {
			return false;
		};
		let Some(judge) = &mut staging.judge else {
			return false;
		};
		let decided = match gateway {
			Ok(gateway) => judge.step(gateway, tickets, answers),
			Err(why) => Some(Err(why.to_owned())),
		};
		let mut changed = judge.progress() != staging.progress;
		if changed {
			judge.progress().clone_into(&mut staging.progress);
		}
		let mut stage = None;
		if let Some(result) = decided {
			changed = true;
			staging.judge = None;
			match result {
				Ok(plan) => {
					tracing::debug!(
						matched_files = plan.outcome.matched_files,
						staged_hunks = plan.outcome.staged_hunks,
						whole_files = plan.outcome.whole_files,
						"ai staging planned"
					);
					match plan.op {
						None => {
							notes.push(Level::Info, plan.outcome.message(&staging.instruction), "");
							staging.done = Some(Ok(plan.outcome));
						},
						Some(op) => {
							staging.progress = tr!("ai-stage.staging").into_owned();
							stage = Some((op, plan.outcome));
						},
					}
				},
				Err(error) => {
					tracing::warn!(error = %error, "ai staging failed");
					notes.push(Level::Error, tr!("ai-stage.failed"), error.clone());
					staging.done = Some(Err(error));
				},
			}
		}
		// `ai_stage` refuses to start unready, and `ready` never resets.
		if let Some((op, outcome)) = stage {
			let ticket = self.submit(op);
			if let Some(staging) = &mut self.staging {
				staging.applying = Some((ticket, outcome));
			}
		}
		if changed {
			self.touch();
		}
		changed
	}

	/// Applies an AI result to the panel (or the composer for Compose).
	pub fn ai_result(&mut self, state: AiState) {
		let Some(ai) = &mut self.ai else {
			return;
		};
		if ai.task == AiAsk::Compose
			&& let AiState::Message { summary, body } = &state
		{
			self.composer.summary.clone_from(summary);
			self.composer.body.clone_from(body);
			self.composer.stamp += 1;
			self.ai = None;
		} else {
			ai.state = state;
		}
		self.touch();
	}

	/// Dismisses the AI panel.
	pub fn dismiss_ai(&mut self) {
		self.ai = None;
		self.touch();
	}

	// ---------------------------------------------------------------- ops

	/// Runs `op` on the worker (refused while the snapshot is provisional).
	pub fn run(&mut self, op: Op, notes: &mut Notes) {
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		self.submit(op);
	}

	/// Queues a mutation on the shared worker and reports its actual completion.
	pub fn run_observed(
		&mut self,
		op: Op,
	) -> Result<flume::Receiver<Result<String, String>>, String> {
		if !self.ready {
			return Err(tr!("error.repo-loading").into_owned());
		}
		let (sender, receiver) = flume::unbounded();
		let ticket = self.submit(op);
		self.observers.push((ticket, sender));
		Ok(receiver)
	}

	/// Fetches every remote on its own (the auto-fetch clock): it spins like
	/// [`Self::run`], but only a failure leaves a note. The caller checks
	/// `ready`.
	pub fn auto_fetch(&mut self, prune: bool) {
		self.tickets.fetch = self.submit(Op::Fetch { prune });
	}

	/// Queues `op` behind a spinner; returns its ticket.
	fn submit(&mut self, op: Op) -> u64 {
		let label = tr!("repo.operation-pending", operation = op_label(&op));
		let kind = PendingKind::of(&op);
		let ticket = self.worker.submit(Job::Op(op));
		if let Some(kind) = kind {
			self.pending_kinds.push((ticket, kind));
		}
		self.running.push(Pending { ticket, label });
		self.touch();
		ticket
	}

	/// The kind of a pending operation relevant to UI controls, if any.
	pub fn pending_kind(&self, ticket: u64) -> Option<PendingKind> {
		self
			.pending_kinds
			.iter()
			.find(|(id, _)| *id == ticket)
			.map(|(_, kind)| *kind)
	}

	pub(crate) fn fetch_pending(&self) -> bool {
		self
			.pending_kinds
			.iter()
			.any(|(_, kind)| *kind == PendingKind::Fetch)
	}

	/// Undoes the newest journal record.
	pub fn undo(&mut self, notes: &mut Notes) {
		if self
			.pending_kinds
			.iter()
			.any(|(_, kind)| *kind == PendingKind::UndoRedo)
		{
			return;
		}
		if let Some(record) = self.undo.pop() {
			self.run(Op::Undo(record), notes);
		}
	}

	/// Redoes the newest undone record.
	pub fn redo(&mut self, notes: &mut Notes) {
		if self
			.pending_kinds
			.iter()
			.any(|(_, kind)| *kind == PendingKind::UndoRedo)
		{
			return;
		}
		if let Some(record) = self.redo.pop() {
			self.run(Op::Redo(record), notes);
		}
	}

	/// Stages or unstages the picked diff rows, or discards them (refused
	/// while whitespace is ignored: the rows are not git's own diff).
	pub fn apply_rows(&mut self, action: RowAction, notes: &mut Notes) {
		let Some(open) = &self.open else {
			return;
		};
		if open.doc.as_ref().is_some_and(|d| !d.patchable) {
			notes.push(Level::Info, tr!("repo.lines-whitespace"), tr!("repo.lines-whitespace-detail"));
			return;
		}
		let lines = open.line_selection();
		if lines.is_empty() {
			return;
		}
		let path = open.request.path.clone();
		let op = match action {
			RowAction::Stage => Op::StageLines { path, lines },
			RowAction::Unstage => Op::UnstageLines { path, lines },
			RowAction::Discard => Op::DiscardLines { path, lines },
		};
		self.run(op, notes);
	}
}

/// What to do with picked diff rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
	/// Stage them.
	Stage,
	/// Unstage them.
	Unstage,
	/// Revert them in the worktree.
	Discard,
}

/// Which results stay silent (Preferences › Notifications).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quiet {
	/// No success notes.
	pub success: bool,
	/// No failure notes.
	pub failure: bool,
}

/// Where a hunk step lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkMove {
	/// This hunk of the same file.
	To(usize),
	/// Before the first hunk: the previous file.
	Prev,
	/// Past the last hunk: the next file.
	Next,
}

/// A step of `delta` from hunk `cur` of `count`: within the file, or off
/// either end (a file without hunks always rolls over).
pub const fn hunk_move(cur: usize, count: usize, delta: isize) -> HunkMove {
	let to = cur as isize + delta;
	if count == 0 {
		return if delta < 0 {
			HunkMove::Prev
		} else {
			HunkMove::Next
		};
	}
	if to < 0 {
		HunkMove::Prev
	} else if to as usize >= count {
		HunkMove::Next
	} else {
		HunkMove::To(to as usize)
	}
}

/// The index `delta` steps from `at` in a list of `len` (`None` off either
/// end); from nowhere only a forward step lands, on the first.
pub fn adjacent(at: Option<usize>, len: usize, delta: isize) -> Option<usize> {
	let to = at.map_or(if delta > 0 { 0 } else { -1 }, |at| at as isize + delta);
	(0..len as isize).contains(&to).then_some(to as usize)
}

/// The rows of the hunk whose header is diff row `header`: up to the next
/// header or the end.
pub fn hunk_rows(doc: &DiffDoc, header: usize) -> std::ops::Range<usize> {
	let start = (header + 1).min(doc.rows.len());
	let end = doc.rows[start..]
		.iter()
		.position(|r| r.kind == RowKind::Hunk)
		.map_or(doc.rows.len(), |n| start + n);
	start..end
}

/// The file revision the whole-file view shows for a diff scope.
pub fn rev_of(scope: &Scope) -> Rev {
	match scope {
		Scope::Unstaged => Rev::Worktree,
		Scope::Staged => Rev::Index,
		Scope::Commit(id) => Rev::Commit(id.clone()),
		Scope::Range { newest, .. } => Rev::Commit(newest.clone()),
		Scope::Compare { tip, .. } => Rev::Commit(tip.clone()),
	}
}

/// Graph rows whose subject, author or id match `query` (case-insensitive;
/// ids by prefix).
pub fn graph_hits(commits: &[Commit], query: &str) -> Vec<usize> {
	let q = query.trim().to_lowercase();
	if q.is_empty() {
		return Vec::new();
	}
	commits
		.iter()
		.enumerate()
		.filter(|(_, c)| {
			c.id.starts_with(&q)
				|| c.subject.to_lowercase().contains(&q)
				|| c.author.to_lowercase().contains(&q)
		})
		.map(|(i, _)| i)
		.collect()
}

/// Diff rows whose old or new text contains `query` (case-insensitive).
pub fn diff_hits(doc: Option<&DiffDoc>, query: &str) -> Vec<usize> {
	let q = query.to_lowercase();
	let Some(doc) = doc.filter(|_| !q.is_empty()) else {
		return Vec::new();
	};
	let has = |line: &Option<crate::model::Line>| {
		line
			.as_ref()
			.is_some_and(|l| l.text.to_lowercase().contains(&q))
	};
	doc.rows
		.iter()
		.enumerate()
		.filter(|(_, row)| has(&row.old) || has(&row.new))
		.map(|(i, _)| i)
		.collect()
}

/// A short verb phrase for `op` (spinners and failure notes).
pub fn op_label(op: &Op) -> String {
	match op {
		Op::Stage(p) if p.len() == 1 => tr!("op.stage-file", path = file_name(&p[0])),
		Op::Stage(_) => tr!("op.stage-files").into_owned(),
		Op::Unstage(p) if p.len() == 1 => tr!("op.unstage-file", path = file_name(&p[0])),
		Op::Unstage(_) => tr!("op.unstage-files").into_owned(),
		Op::StageAll => tr!("op.stage-all").into_owned(),
		Op::UnstageAll => tr!("op.unstage-all").into_owned(),
		Op::StageHunk { .. } => tr!("op.stage-hunk").into_owned(),
		Op::StageLines { .. } => tr!("op.stage-lines").into_owned(),
		Op::UnstageLines { .. } => tr!("op.unstage-lines").into_owned(),
		Op::DiscardLines { .. } => tr!("op.discard-lines").into_owned(),
		Op::StageSelection { .. } => tr!("op.stage-selection").into_owned(),
		Op::Discard(_) => tr!("op.discard").into_owned(),
		Op::DeleteFile(p) => tr!("op.delete-file", path = file_name(p)),
		Op::StashFile(p) => tr!("op.stash-file", path = file_name(p)),
		Op::Ignore(p) => tr!("op.ignore", pattern = p),
		Op::Commit { amend: true, .. } => tr!("op.amend").into_owned(),
		Op::Commit { push: true, .. } => tr!("op.commit-push").into_owned(),
		Op::Commit { .. } => tr!("op.commit").into_owned(),
		Op::Reword { .. } => tr!("op.reword").into_owned(),
		Op::Checkout(b) | Op::CheckoutDetached(b) => {
			tr!("op.checkout", target = crate::model::short(b))
		},
		Op::CreateBranch { name, .. } => tr!("op.create-branch", name = name),
		Op::RenameBranch { from, .. } => tr!("op.rename-branch", from = from),
		Op::DeleteBranches(b) if b.len() == 1 => tr!("op.delete-branch", name = &b[0]),
		Op::DeleteBranches(b) => tr!("op.delete-branches", count = b.len()),
		Op::DeleteRemoteBranch { remote, name } => {
			tr!("op.delete-remote-branch", remote = remote, name = name)
		},
		Op::FastForward(b) => tr!("op.fast-forward", target = b),
		Op::FastForwardTo { target, .. } => tr!("op.fast-forward-to", target = target),
		Op::Merge(b) => tr!("op.merge", target = b),
		Op::Rebase(b) => tr!("op.rebase", target = b),
		Op::RebaseOnto { source, target } => tr!("op.rebase-onto", source = source, target = target),
		Op::CherryPick(id) => tr!("op.cherry-pick", id = crate::model::short(id)),
		Op::Revert(id) => tr!("op.revert", id = crate::model::short(id)),
		Op::Reset { mode, .. } => tr!("op.reset", mode = mode.as_str()),
		Op::CreateTag { name, .. } => tr!("op.create-tag", name = name),
		Op::DeleteTag(t) => tr!("op.delete-tag", name = t),
		Op::PushTag { name, .. } => tr!("op.push-tag", name = name),
		Op::Stash(_) => tr!("op.stash").into_owned(),
		Op::StashPop(_) => tr!("op.stash-pop").into_owned(),
		Op::StashApply(_) => tr!("op.stash-apply").into_owned(),
		Op::StashDrop(_) => tr!("op.stash-drop").into_owned(),
		Op::Fetch { .. } => tr!("op.fetch").into_owned(),
		Op::Pull(_) => tr!("op.pull").into_owned(),
		Op::Push { .. } => tr!("op.push").into_owned(),
		Op::AddRemote { name, .. } => tr!("op.add-remote", name = name),
		Op::RemoveRemote(name) => tr!("op.remove-remote", name = name),
		Op::SavePatch { .. } | Op::SaveChanges { .. } => tr!("op.save-patch").into_owned(),
		Op::Continue => tr!("op.continue").into_owned(),
		Op::Abort => tr!("op.abort").into_owned(),
		Op::Lfs(op) => tr!("op.lfs", command = op.as_str()),
		Op::LfsTrack(p) => tr!("op.lfs-track", pattern = p),
		Op::LfsUntrack(p) => tr!("op.lfs-untrack", pattern = p),
		Op::Untrack(p) if p.len() == 1 => tr!("op.untrack-file", path = file_name(&p[0])),
		Op::Untrack(p) => tr!("op.untrack-files", count = p.len()),
		Op::SparseSet(_) => tr!("op.sparse").into_owned(),
		Op::SparseDisable => tr!("op.sparse-disable").into_owned(),
		Op::Undo(_) => tr!("op.undo").into_owned(),
		Op::Redo(_) => tr!("op.redo").into_owned(),
	}
}

/// The last path segment.
fn file_name(path: &str) -> &str {
	path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
	use std::{
		cell::{Cell, RefCell},
		path::{Path, PathBuf},
		process::Command,
		rc::Rc,
		sync::Arc,
		time::{Duration, Instant},
	};

	use super::{
		HunkMove, NAV_DEPTH, Open, OpenMode, Quiet, RepoPlace, RepoSession, Selection, Travel,
		adjacent, diff_hits, graph_hits, hunk_move,
	};
	use crate::{
		GitConfig,
		model::{
			Change, Commit, DiffDoc, DiffRequest, DiffRow, Line, ReviewDetail, ReviewSource, RowKind,
			Scope, Snapshot, Working, WorkingFile,
		},
		notes::{Level, Notes},
		ops::Op,
		worker::{Engine, Event, Job},
	};

	/// An engine that keeps the jobs it is given and answers with the
	/// events a test queues.
	#[derive(Clone, Default)]
	struct Script(Rc<ScriptState>);

	/// What a [`Script`] and its test share.
	#[derive(Default)]
	struct ScriptState {
		/// The last ticket given.
		ticket: Cell<u64>,
		/// Every job submitted, oldest first.
		jobs:   RefCell<Vec<Job>>,
		/// Events not drained yet.
		events: RefCell<Vec<(u64, Event)>>,
	}

	impl Engine for Script {
		fn submit(&self, job: Job) -> u64 {
			self.0.ticket.set(self.0.ticket.get() + 1);
			self.0.jobs.borrow_mut().push(job);
			self.0.ticket.get()
		}

		fn drain(&self) -> Vec<(u64, Event)> {
			self.0.events.take()
		}
	}

	impl Script {
		/// A session on this engine (its `Open` job gets ticket 1).
		fn session(&self) -> RepoSession {
			let place = RepoPlace::local(PathBuf::from("/scripted"));
			RepoSession::with_engine(place, Box::new(self.clone()))
		}

		/// Delivers `event` for `ticket` to `s`.
		fn answer(&self, s: &mut RepoSession, ticket: u64, event: Event) {
			self.0.events.borrow_mut().push((ticket, event));
			s.poll(&mut Notes::default(), Quiet::default());
		}

		/// The diff requests submitted so far.
		fn diffs(&self) -> Vec<DiffRequest> {
			let jobs = self.0.jobs.borrow();
			jobs
				.iter()
				.filter_map(|j| match j {
					Job::Diff(request) => Some(request.clone()),
					_ => None,
				})
				.collect()
		}

		/// How many refreshes were submitted so far.
		fn refreshes(&self) -> usize {
			self
				.0
				.jobs
				.borrow()
				.iter()
				.filter(|j| matches!(j, Job::Refresh))
				.count()
		}
	}

	/// A status event of `files`.
	fn status(files: Vec<WorkingFile>) -> Event {
		Event::Status { working: Working { files }, operation: None }
	}

	/// A complete snapshot with `branch` checked out.
	fn on_branch(branch: &str) -> Event {
		let head = crate::model::Head::Branch { name: branch.into(), oid: Some("abc".into()) };
		Event::Snapshot(Box::new(Snapshot { head, ..Snapshot::default() }))
	}

	/// Branch `tip` compared with `develop`.
	fn since_develop(tip: &str) -> ReviewSource {
		ReviewSource::Branch { tip: tip.into(), base: Some("develop".into()) }
	}

	/// What the worker read of `source`.
	fn read_of(source: &ReviewSource) -> Event {
		Event::Review(Box::new(ReviewDetail {
			source:  source.clone(),
			scope:   Scope::Staged,
			base:    None,
			commits: 1,
			files:   Vec::new(),
		}))
	}

	#[test]
	fn a_branch_comparison_reads_head_again_and_answers_for_the_branch_it_finds() {
		let script = Script::default();
		let mut s = script.session();
		script.answer(&mut s, 1, on_branch("feature"));
		let ticket = s.compare_branch(Some("develop".into()));
		assert_eq!(ticket, 2, "a refresh of its own");
		// A read asked for before it may hold the branch left since.
		script.answer(&mut s, 1, on_branch("feature"));
		assert!(
			!script
				.0
				.jobs
				.borrow()
				.iter()
				.any(|j| matches!(j, Job::Review(_)))
		);
		script.answer(&mut s, 2, on_branch("other"));
		let source = since_develop("other");
		assert_eq!(script.0.jobs.borrow().last(), Some(&Job::Review(source.clone())));
		assert_eq!(s.take_comparison(ticket), None, "its base is still unread");
		script.answer(&mut s, 3, read_of(&source));
		assert_eq!(s.take_comparison(ticket), Some(Ok(source.clone())));
		assert_eq!(s.take_comparison(ticket), None, "taken once");
		assert!(s.review(&source).is_none(), "no review reads it");
	}

	#[test]
	fn a_branch_comparison_ends_with_the_read_that_failed() {
		let failed = |what: &'static str| Event::Failed { what: what.into(), error: what.into() };
		let script = Script::default();
		let mut s = script.session();
		// The repository was found but its first snapshot fails.
		let unread = s.compare_branch(None);
		script.answer(&mut s, 2, failed("snapshot"));
		assert_eq!(s.take_comparison(unread), Some(Err("snapshot".into())));

		let bad_base = s.compare_branch(Some("typo".into()));
		script.answer(&mut s, 3, on_branch("feature"));
		script.answer(&mut s, 4, failed("review"));
		assert_eq!(s.take_comparison(bad_base), Some(Err("review".into())));

		let detached = s.compare_branch(None);
		let head = crate::model::Head::Detached { oid: "abc".into() };
		let snap = Snapshot { head, ..Snapshot::default() };
		script.answer(&mut s, 5, Event::Snapshot(Box::new(snap)));
		let answer = s.take_comparison(detached).expect("answered");
		assert!(answer.is_err_and(|e| e.contains("detached")));
	}

	#[test]
	fn reviews_of_two_branches_keep_their_files_beside_each_other() {
		let script = Script::default();
		let mut s = script.session();
		script.answer(&mut s, 1, on_branch("one"));
		let (one, two) = (since_develop("one"), since_develop("two"));
		s.read_review(one.clone());
		s.read_review(two.clone());
		script.answer(&mut s, 3, read_of(&two));
		assert!(!s.reviews_read());
		script.answer(&mut s, 2, read_of(&one));
		assert!(s.reviews_read());
		for source in [&one, &two] {
			let detail = s.review(source).and_then(|r| r.detail.as_ref());
			assert_eq!(detail.map(|d| &d.source), Some(source));
		}
		s.keep_reviews(|source| *source == two);
		assert!(s.review(&one).is_none() && s.review(&two).is_some());
	}

	#[test]
	fn the_working_tree_reads_as_git_status_counts_it_and_every_read_counts() {
		use stencil_vcs::FileStatus;

		use crate::model::{Branch, Head};

		let script = Script::default();
		let mut s = script.session();
		let snap = Snapshot {
			head: Head::Branch { name: "main".into(), oid: Some("abc".into()) },
			branches: vec![Branch {
				name:     "main".into(),
				remote:   None,
				target:   "abc".into(),
				upstream: Some("origin/main".into()),
				ahead:    2,
				behind:   1,
				gone:     false,
				current:  true,
			}],
			..Snapshot::default()
		};
		script.answer(&mut s, 1, Event::Snapshot(Box::new(snap)));
		let side = |path: &str, staged, unstaged| WorkingFile { staged, unstaged, ..edited(path, 1) };
		let files = vec![
			side("both.rs", Some(Change::Modified), Some(Change::Modified)),
			side("staged.rs", Some(Change::Added), None),
			side("new.txt", None, Some(Change::Untracked)),
			side("clash.rs", Some(Change::Conflicted), Some(Change::Conflicted)),
		];
		script.answer(&mut s, 2, status(files.clone()));
		// The same status again still counts: the Files pane's ask waits on it.
		script.answer(&mut s, 3, status(files));
		assert_eq!(s.status_read().count, 3);
		let read = s.worktree_status();
		let sum = &read.summary;
		assert_eq!(
			(sum.branch.as_deref(), sum.commit.as_deref(), sum.upstream.as_deref()),
			(Some("main"), Some("abc"), Some("origin/main"))
		);
		assert_eq!((sum.ahead, sum.behind), (2, 1));
		assert_eq!(
			(sum.staged, sum.modified, sum.untracked, sum.conflicted),
			(2, 1, 1, 1),
			"each side of a change counts once; a conflict on neither"
		);
		let statuses: Vec<_> = read
			.entries
			.iter()
			.map(|e| (String::from_utf8_lossy(&e.path).into_owned(), e.status))
			.collect();
		assert_eq!(statuses, vec![
			("both.rs".to_owned(), FileStatus::Modified),
			("staged.rs".to_owned(), FileStatus::Staged),
			("new.txt".to_owned(), FileStatus::Untracked),
			("clash.rs".to_owned(), FileStatus::Conflicted),
		]);
	}

	/// A worktree edit of `path`, its content stamped `stamp`.
	fn edited(path: &str, stamp: u64) -> WorkingFile {
		WorkingFile {
			path:           path.to_owned(),
			old_path:       None,
			staged:         None,
			unstaged:       Some(Change::Modified),
			staged_stat:    None,
			unstaged_stat:  Some((1, 1)),
			conflict:       None,
			staged_stamp:   1,
			unstaged_stamp: stamp,
		}
	}

	/// A throwaway repository, deleted on drop.
	struct TempRepo(PathBuf);

	impl TempRepo {
		/// `git init` with an identity and `commits` commits of `f<i>.txt`.
		fn new(name: &str, commits: usize) -> Self {
			let dir = std::env::temp_dir().join(format!("git-session-{name}-{}", std::process::id()));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(&dir).expect("temp dir");
			let repo = Self(dir);
			repo.git(&["init", "-q", "-b", "main"]);
			repo.git(&["config", "user.name", "Ada"]);
			repo.git(&["config", "user.email", "ada@example.com"]);
			repo.git(&["config", "commit.gpgsign", "false"]);
			for i in 0..commits {
				repo.write(&format!("f{i}.txt"), &format!("{i}\n"));
				repo.git(&["add", "-A"]);
				repo.git(&["commit", "-q", "-m", &format!("commit {i}")]);
			}
			repo
		}

		/// Runs git in the repository.
		fn git(&self, args: &[&str]) -> String {
			let out = Command::new("git")
				.arg("-C")
				.arg(&self.0)
				.args(args)
				.output()
				.expect("git");
			assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
			String::from_utf8_lossy(&out.stdout).trim().to_owned()
		}

		/// Writes a file.
		fn write(&self, path: &str, text: &str) {
			std::fs::write(self.0.join(path), text).expect("write");
		}

		/// The root.
		fn path(&self) -> &Path {
			&self.0
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// Opens `repo` and waits for its real snapshot.
	fn open(repo: &TempRepo) -> (RepoSession, Notes) {
		let mut session = RepoSession::open(
			repo.path().to_path_buf(),
			GitConfig::default(),
			None,
			&stencil_thread::Later::default(),
		);
		let mut notes = Notes::default();
		settle(&mut session, &mut notes, |s| s.ready);
		(session, notes)
	}

	/// Polls until `done` (panics after 15 s).
	fn settle(session: &mut RepoSession, notes: &mut Notes, done: impl Fn(&RepoSession) -> bool) {
		let start = Instant::now();
		while !done(session) {
			assert!(start.elapsed() < Duration::from_secs(15), "timed out; notes: {notes:?}");
			session.poll(notes, Quiet::default());
			std::thread::sleep(Duration::from_millis(15));
		}
	}

	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn linked_edits_and_reverts_update_without_moving_history() {
		let repo = TempRepo::new("linked", 1);
		let (mut s, mut notes) = open(&repo);
		// A detached checkout changes neither the branch list nor this HEAD.
		repo.git(&["worktree", "add", "-q", "--detach", "linked"]);
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.worktrees.len() == 1);
		let history = s.history();
		assert_eq!(s.snap.worktrees[0].changes, 0);

		repo.write("linked/f0.txt", "edited\n");
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes == 1);
		repo.write("linked/extra", "new\n");
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes == 2);
		repo.write("linked/f0.txt", "0\n");
		std::fs::remove_file(repo.path().join("linked/extra")).unwrap();
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes == 0);
		assert_eq!(s.history(), history);

		repo.git(&["worktree", "remove", "linked"]);
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.worktrees.is_empty());
	}

	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn linked_worktrees_past_the_watched_ones_are_counted_but_update_on_reload() {
		let repo = TempRepo::new("watched", 1);
		let trees = crate::worker::WATCHED_WORKTREES + 1;
		for i in 0..trees {
			repo.git(&["worktree", "add", "-q", "--detach", &format!("wt{i}")]);
			repo.write(&format!("wt{i}/f0.txt"), "edited\n");
		}
		// wt0 last saw git activity long ago: the one left unwatched.
		let admin = repo.path().join(".git/worktrees/wt0");
		for name in ["index", "HEAD"] {
			let file = std::fs::File::options()
				.write(true)
				.open(admin.join(name))
				.unwrap();
			file
				.set_modified(std::time::SystemTime::UNIX_EPOCH)
				.unwrap();
		}
		let changes = |s: &RepoSession, name: &str| {
			s.snap
				.worktrees
				.iter()
				.find(|w| w.path.ends_with(name))
				.map(|w| w.changes)
		};
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| {
			s.snap.worktrees.len() == trees && s.snap.worktrees.iter().all(|w| w.changes == 1)
		});

		repo.write("wt0/f0.txt", "0\n");
		repo.write("wt1/f0.txt", "0\n");
		settle(&mut s, &mut notes, |s| changes(s, "wt1") == Some(0));
		assert_eq!(changes(&s, "wt0"), Some(1), "an unwatched worktree waits for a full read");
		s.reload();
		settle(&mut s, &mut notes, |s| changes(s, "wt0") == Some(0));
	}

	#[test]
	fn manual_reload_recounts_index_only_changes_in_linked_worktrees() {
		let repo = TempRepo::new("linked-index", 1);
		repo.git(&["worktree", "add", "-q", "-b", "other", "linked"]);
		repo.git(&["-C", "linked", "rm", "-q", "--cached", "f0.txt"]);
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes > 0);
		let history = s.history();
		repo.git(&["-C", "linked", "reset", "-q", "HEAD"]);
		s.reload();
		settle(&mut s, &mut notes, |s| s.history() > history && s.snap.worktrees[0].changes == 0);
		assert_eq!(s.snap.worktrees[0].branch.as_deref(), Some("other"));
	}

	#[test]
	fn a_list_shows_one_kind_alone_only_while_it_has_another() {
		let repo = TempRepo::new("only", 2);
		let (mut s, mut notes) = open(&repo);
		repo.write("f0.txt", "changed\n");
		repo.write("f1.txt", "changed\n");
		repo.write("new.txt", "new\n");
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.working.unstaged().count() == 3);
		s.toggle_only(&Scope::Unstaged, Change::Untracked);
		let picked = vec![String::from("f0.txt"), String::from("new.txt")];
		s.run(Op::Stage(picked), &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 2);
		assert_eq!(s.only.unstaged, None, "no untracked file is left unstaged");
		// Staged: modified and added; unstaged: modified, then untracked too.
		s.toggle_only(&Scope::Staged, Change::Added);
		s.toggle_only(&Scope::Unstaged, Change::Modified);
		repo.write("new2.txt", "new\n");
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.working.unstaged().count() == 2);
		assert_eq!((s.only.unstaged, s.only.staged), (Some(Change::Modified), Some(Change::Added)));
		s.run(Op::Stage(vec![String::from("new2.txt")]), &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 3);
		assert_eq!(s.only.unstaged, None, "the modified file is all the list has left");
	}

	#[test]
	fn observed_git_mutations_report_errors_and_keep_journal_and_refresh() {
		let repo = TempRepo::new("observed", 1);
		let (mut s, mut notes) = open(&repo);
		repo.write("f0.txt", "changed\n");
		let staged = s
			.run_observed(Op::Stage(vec![String::from("f0.txt")]))
			.unwrap();
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert!(staged.recv().unwrap().is_ok());
		let committed = s
			.run_observed(Op::Commit {
				summary: String::from("automation"),
				body:    String::new(),
				amend:   false,
				push:    false,
			})
			.unwrap();
		settle(&mut s, &mut notes, |s| {
			s.running.is_empty()
				&& s
					.snap
					.commits
					.first()
					.is_some_and(|c| c.subject == "automation")
		});
		assert!(committed.recv().unwrap().is_ok());
		assert_eq!(s.undo.len(), 1);
		assert!(s.snap.working.files.is_empty());
		let failed = s
			.run_observed(Op::Checkout(String::from("no-such-branch")))
			.unwrap();
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert!(failed.recv().unwrap().is_err());
		assert_eq!(s.undo.len(), 1);
		s.ready = false;
		assert!(s.run_observed(Op::StageAll).is_err());
	}

	#[test]
	fn a_repository_read_before_the_window_wires_its_wake_still_loads() {
		for commits in [2, 0] {
			let repo = TempRepo::new(&format!("boot-{commits}"), commits);
			// Headless boot: the worker reads an uncached repository before the
			// driver wires its wake, and the driver polls only when woken.
			let cache = repo.path().join(".git/git-cache");
			let waker = stencil_thread::Later::default();
			let mut session = RepoSession::open(
				repo.path().to_path_buf(),
				GitConfig::default(),
				Some(cache.clone()),
				&waker,
			);
			// The cache is written after the snapshot event (and its wake).
			let cached = || {
				std::fs::read_dir(cache.join("snapshots-v1")).is_ok_and(|entries| {
					entries
						.flatten()
						.any(|e| e.path().extension().is_some_and(|x| x == "json"))
				})
			};
			let start = Instant::now();
			while !cached() {
				assert!(start.elapsed() < Duration::from_secs(15), "no snapshot was read");
				std::thread::sleep(Duration::from_millis(5));
			}
			let (wake, wakes) = flume::unbounded();
			waker.set(stencil_thread::Wake::Channel(wake));
			assert!(
				wakes.recv_timeout(Duration::from_secs(5)).is_ok(),
				"the boot-time snapshot never woke the window"
			);
			let mut notes = Notes::default();
			session.poll(&mut notes, Quiet::default());
			assert!(session.ready, "notes: {notes:?}");
			assert_eq!(session.snap.commits.len(), commits);
		}
	}

	#[test]
	fn hunk_steps_stay_in_the_file_until_its_ends() {
		assert_eq!(hunk_move(0, 3, 1), HunkMove::To(1));
		assert_eq!(hunk_move(2, 3, -1), HunkMove::To(1));
		assert_eq!(hunk_move(2, 3, 1), HunkMove::Next);
		assert_eq!(hunk_move(0, 3, -1), HunkMove::Prev);
		// A file without hunks (binary, image) always rolls over.
		assert_eq!(hunk_move(0, 0, 1), HunkMove::Next);
		assert_eq!(hunk_move(0, 0, -1), HunkMove::Prev);
		assert_eq!(adjacent(Some(1), 3, 1), Some(2));
		assert_eq!(adjacent(Some(2), 3, 1), None);
		assert_eq!(adjacent(Some(0), 3, -1), None);
		assert_eq!(adjacent(None, 3, 1), Some(0));
		assert_eq!(adjacent(None, 3, -1), None);
	}

	#[test]
	fn hunk_steps_roll_into_the_adjacent_file_and_whitespace_reloads() {
		let repo = TempRepo::new("roll", 0);
		let lines = |edit: Option<(usize, &str)>| -> String {
			(1..=20)
				.map(|n| match edit {
					Some((at, text)) if at == n => format!("{text}\n"),
					_ => format!("{n}\n"),
				})
				.collect()
		};
		repo.write("a.txt", &lines(None));
		repo.write("b.txt", &lines(None));
		repo.git(&["add", "-A"]);
		repo.git(&["commit", "-q", "-m", "base"]);
		repo.write("a.txt", &lines(Some((2, "two"))).replace("19\n", "nineteen\n"));
		repo.write("b.txt", &lines(Some((10, "  10"))));
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| s.snap.working.files.len() == 2);
		let request = |path: &str| DiffRequest {
			path:       path.to_owned(),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		let loaded = |path: &'static str, hunks: usize| {
			move |s: &RepoSession| {
				s.open.as_ref().is_some_and(|o| {
					o.request.path == path
						&& o
							.doc
							.as_ref()
							.is_some_and(|d| d.request == o.request && d.hunks.len() == hunks)
				})
			}
		};
		s.open_file(request("a.txt"), OpenMode::Diff);
		settle(&mut s, &mut notes, loaded("a.txt", 2));
		s.hunk_or_file(1);
		assert_eq!(s.open.as_ref().map(|o| o.hunk), Some(1));
		// Past the last hunk: the next file, on its first hunk.
		s.hunk_or_file(1);
		settle(&mut s, &mut notes, loaded("b.txt", 1));
		assert_eq!(s.open.as_ref().map(|o| o.hunk), Some(0));
		// Before the first hunk: back to a.txt, landing on its last hunk.
		s.hunk_or_file(-1);
		settle(&mut s, &mut notes, loaded("a.txt", 2));
		assert_eq!(s.open.as_ref().map(|o| o.hunk), Some(1));
		assert!(!s.step_file(-1, false), "a.txt is the first file");
		// b.txt only changed indentation: ignoring whitespace empties it.
		assert!(s.step_file(1, false));
		settle(&mut s, &mut notes, loaded("b.txt", 1));
		s.set_whitespace(crate::model::Whitespace::IgnoreSpace);
		assert_eq!(
			s.open.as_ref().and_then(Open::diff).map(|d| d.hunks.len()),
			Some(1),
			"the exact diff shows until the whitespace-blind one arrives"
		);
		settle(&mut s, &mut notes, loaded("b.txt", 0));
		let doc = s.open.as_ref().and_then(|o| o.doc.clone()).expect("doc");
		assert!(!doc.patchable, "whitespace-blind rows are not stageable");
	}

	#[test]
	fn a_deleted_files_whole_sides_read_beside_its_diff() {
		let repo = TempRepo::new("deleted", 1);
		std::fs::remove_file(repo.path().join("f0.txt")).expect("remove");
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| !s.snap.working.files.is_empty());
		s.open_file(
			DiffRequest {
				path:       String::from("f0.txt"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		s.load_whole_file();
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.whole.is_some()));
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.error, None, "the diff stands");
		let file = open.whole.clone().expect("answered").expect("read");
		assert_eq!(file.text.to_string(), "", "the missing new side is empty");
		assert_eq!(
			file
				.bases
				.index
				.as_ref()
				.map(ToString::to_string)
				.as_deref(),
			Some("0\n")
		);
	}

	#[test]
	fn a_failed_whole_sides_read_leaves_the_diff_standing() {
		let script = Script::default();
		let mut s = script.session();
		s.open_file(
			DiffRequest {
				path:       String::from("guide.md"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		s.load_whole_file();
		let ticket = script.0.ticket.get();
		let failed = Event::Failed { what: "whole sides".into(), error: String::from("gone") };
		script.answer(&mut s, ticket, failed);
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.error, None, "the diff stands");
		assert_eq!(open.whole, Some(Err(String::from("gone"))));
	}

	#[test]
	fn selection_extends_and_toggles_in_graph_order() {
		let repo = TempRepo::new("select", 4);
		let (mut s, _) = open(&repo);
		let ids: Vec<String> = s.snap.commits.iter().map(|c| c.id.clone()).collect();
		assert_eq!(ids.len(), 4);
		s.select_commit(&ids[1], false, false);
		s.select_commit(&ids[3], true, false);
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &ids[1..=3] && anchor == &ids[1])
		);
		s.select_commit(&ids[0], false, true);
		assert!(matches!(&s.sel, Selection::Commits { ids: got, .. } if got == &ids));
		s.select_commit(&ids[2], false, true);
		let expect = [ids[0].clone(), ids[1].clone(), ids[3].clone()];
		assert!(matches!(&s.sel, Selection::Commits { ids: got, .. } if got == &expect));
		s.step(-1);
		assert_eq!(s.sel.commit(), Some(ids[1].as_str()), "step moves from the anchor");
	}

	#[test]
	fn back_and_forward_retrace_selections_and_the_diff_surface() {
		let repo = TempRepo::new("travel", 3);
		repo.write("f0.txt", "changed\n");
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| !s.snap.working.files.is_empty());
		let ids: Vec<String> = s.snap.commits.iter().map(|c| c.id.clone()).collect();
		assert!(!s.can_travel(Travel::Back) && !s.travel(Travel::Back), "nowhere to go yet");
		s.select_commit(&ids[0], false, false);
		s.select_commit(&ids[1], false, false);
		s.select_wip();
		let request = DiffRequest {
			path:       String::from("f0.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		// Back closes the diff, keeping the working tree selected.
		assert!(s.travel(Travel::Back));
		assert!(s.open.is_none());
		assert_eq!(s.sel, Selection::Wip);
		assert!(s.travel(Travel::Back));
		assert_eq!(s.sel.commit(), Some(ids[1].as_str()));
		assert_eq!(s.reveal, Some(1), "the graph scrolls to the restored commit");
		// Forward reopens what back left.
		assert!(s.can_travel(Travel::Forward));
		assert!(s.travel(Travel::Forward) && s.travel(Travel::Forward));
		assert_eq!(s.open.as_ref().map(|o| o.request.path.as_str()), Some("f0.txt"));
		assert!(!s.can_travel(Travel::Forward));
		// A new step after going back drops the forward trail.
		assert!(s.travel(Travel::Back));
		s.select_commit(&ids[2], false, false);
		assert!(!s.can_travel(Travel::Forward));
		// A search's hits are one step; the stack stays bounded.
		s.open_search();
		s.set_search("commit 1");
		s.set_search("commit");
		assert_eq!(s.sel.commit(), Some(ids[0].as_str()));
		assert!(s.travel(Travel::Back));
		assert_eq!(s.sel.commit(), Some(ids[2].as_str()), "back skips the search hits");
		for _ in 0..NAV_DEPTH * 2 {
			s.step(1);
			s.step(-1);
		}
		let mut steps = 0;
		while s.travel(Travel::Back) {
			steps += 1;
		}
		assert_eq!(steps, NAV_DEPTH);
	}

	#[test]
	fn commit_clears_the_composer_and_undo_redo_move_head() {
		let repo = TempRepo::new("commit", 1);
		let (mut s, mut notes) = open(&repo);
		let before = repo.git(&["rev-parse", "HEAD"]);
		repo.write("new.txt", "hello\n");
		s.run(Op::Stage(vec![String::from("new.txt")]), &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert!(!s.can_commit(), "no subject yet");
		s.set_summary("add new");
		assert!(s.can_commit());
		s.commit(false, &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && !s.snap.working.is_dirty());
		assert!(s.composer.summary.is_empty());
		assert_eq!(s.undo.len(), 1);
		assert_ne!(repo.git(&["rev-parse", "HEAD"]), before);
		s.undo(&mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert_eq!(repo.git(&["rev-parse", "HEAD"]), before);
		assert_eq!((s.undo.len(), s.redo.len()), (0, 1));
		s.redo(&mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && !s.snap.working.is_dirty());
		assert_eq!((s.undo.len(), s.redo.len()), (1, 0));
	}

	#[test]
	fn an_open_unstaged_diff_follows_its_file_into_the_index() {
		let repo = TempRepo::new("follow", 1);
		repo.write("f0.txt", "changed\n");
		let (mut s, mut notes) = open(&repo);
		let request = DiffRequest {
			path:       String::from("f0.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		s.run(Op::Stage(vec![String::from("f0.txt")]), &mut notes);
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.request.scope == Scope::Staged
					&& o
						.doc
						.as_ref()
						.is_some_and(|d| d.request.scope == Scope::Staged)
			})
		});
		s.run(
			Op::Reset { to: repo.git(&["rev-parse", "HEAD"]), mode: crate::model::ResetMode::Hard },
			&mut notes,
		);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.open.is_none());
	}

	#[test]
	fn a_mutation_is_read_after_once_the_refresh_it_runs_applies() {
		let repo = TempRepo::new("read-after", 1);
		let (mut s, mut notes) = open(&repo);
		let done = s
			.run_observed(Op::CreateBranch { name: String::from("topic"), at: None })
			.expect("ready");
		let ticket = s.running.last().expect("running").ticket;
		assert!(!s.read_after(ticket));
		settle(&mut s, &mut notes, |s| s.read_after(ticket));
		assert!(done.try_recv().is_ok_and(|r| r.is_ok()));
		assert!(s.snap.branches.iter().any(|b| b.name == "topic"));
	}

	#[test]
	fn a_peeked_diff_loads_beside_the_open_file_and_keeps_only_the_latest() {
		let repo = TempRepo::new("peek", 3);
		repo.write("f0.txt", "changed\n");
		repo.write("f1.txt", "peeked\n");
		repo.write("f2.txt", "also\n");
		let (mut s, mut notes) = open(&repo);
		let request = |path: &str| DiffRequest {
			path:       String::from(path),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request("f0.txt"), OpenMode::Diff);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		s.peek_file(request("f2.txt"));
		s.peek_file(request("f1.txt"));
		settle(&mut s, &mut notes, |s| s.peek.as_ref().is_some_and(|p| p.doc.is_some()));
		let peek = s.peek.as_ref().expect("peek");
		let doc = peek.doc.as_deref().expect("doc");
		assert_eq!((peek.request.path.as_str(), doc.request.path.as_str()), ("f1.txt", "f1.txt"));
		let hunk = doc.hunks.first().expect("a hunk");
		let added: Vec<_> = doc.rows[hunk.row + 1..]
			.iter()
			.filter_map(|r| r.new.as_ref().map(|l| l.text.as_str()))
			.collect();
		assert_eq!(added, ["peeked"]);
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.request.path, "f0.txt", "the open file stays");
		s.close_peek();
		assert!(s.peek.is_none());
	}

	/// `+`/`-` lines of `git diff --cached`.
	fn cached_changes(repo: &TempRepo) -> Vec<String> {
		repo
			.git(&["diff", "--cached", "--no-color"])
			.lines()
			.filter(|l| {
				(l.starts_with('+') || l.starts_with('-'))
					&& !l.starts_with("+++")
					&& !l.starts_with("---")
			})
			.map(str::to_owned)
			.collect()
	}

	#[test]
	fn picked_rows_stage_exactly_their_lines() {
		let repo = TempRepo::new("pick", 0);
		repo.write("f.txt", "l1\nl2\nl3\nl4\nl5\nl6\nl7\n");
		repo.git(&["add", "-A"]);
		repo.git(&["commit", "-q", "-m", "base"]);
		repo.write("f.txt", "l1\nL2\nl3\nl4\nnew\nl5\nl7\n");
		let (mut s, mut notes) = open(&repo);
		let request = DiffRequest {
			path:       String::from("f.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		let doc = s.open.as_ref().and_then(|o| o.doc.clone()).expect("doc");
		let find = |kind| doc.rows.iter().position(|r| r.kind == kind).expect("row");
		let (changed, added) = (find(RowKind::Changed), find(RowKind::Added));
		s.pick_row(changed, false, false);
		s.pick_row(added, false, true);
		s.apply_rows(super::RowAction::Stage, &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert_eq!(
			cached_changes(&repo),
			["-l2", "+L2", "+new"],
			"the deletion of l6 stays unstaged"
		);
		assert!(s.open.as_ref().is_some_and(|o| o.rows.is_empty()), "applying clears the pick");
	}

	#[test]
	fn history_shows_the_newest_change_and_diff_mode_returns_home() {
		let repo = TempRepo::new("history", 1);
		repo.write("f0.txt", "0\n1\n");
		repo.git(&["commit", "-q", "-am", "grow f0"]);
		let newest = repo.git(&["rev-parse", "HEAD"]);
		repo.write("f0.txt", "0\n1\n2\n");
		let (mut s, mut notes) = open(&repo);
		let request = DiffRequest {
			path:       String::from("f0.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::History);
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.doc
					.as_ref()
					.is_some_and(|d| d.request.scope == Scope::Commit(newest.clone()))
			})
		});
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.history.as_ref().map(|h| h.len()), Some(2));
		assert_eq!(open.picked.as_deref(), Some(newest.as_str()));
		s.set_mode(OpenMode::Diff);
		assert_eq!(s.open.as_ref().map(|o| o.request.scope.clone()), Some(Scope::Unstaged));
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.doc
					.as_ref()
					.is_some_and(|d| d.request.scope == Scope::Unstaged)
			})
		});
	}

	#[test]
	fn auto_fetch_notes_only_failure_while_a_requested_fetch_reports() {
		let origin = TempRepo::new("fetch-origin", 1);
		let repo = TempRepo::new("fetch", 1);
		repo.git(&["remote", "add", "origin", &origin.path().to_string_lossy()]);
		let (mut s, mut notes) = open(&repo);
		notes.take_fresh();
		let levels = |notes: &mut Notes| -> Vec<Level> {
			notes.take_fresh().into_iter().map(|n| n.level).collect()
		};

		s.auto_fetch(false);
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert!(s.last_fetch.is_some(), "the auto-fetch ran");
		assert_eq!(levels(&mut notes), Vec::<Level>::new());

		s.run(Op::Fetch { prune: false }, &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert_eq!(levels(&mut notes), [Level::Success]);

		repo.git(&["remote", "set-url", "origin", "/nonexistent/origin"]);
		s.auto_fetch(false);
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert_eq!(levels(&mut notes), [Level::Error]);
	}

	fn commit(id: &str, subject: &str, author: &str) -> Commit {
		Commit {
			id:      id.to_owned(),
			subject: subject.to_owned(),
			summary: String::new(),
			author:  author.to_owned(),
			email:   String::new(),
			time:    0,
			parents: Vec::new(),
			refs:    Vec::new(),
			local:   false,
		}
	}

	#[test]
	fn graph_search_matches_subject_author_and_id_prefix() {
		let commits = [
			commit("abc123", "Fix the Parser", "Ada"),
			commit("def456", "docs", "Grace Hopper"),
			commit("0abc00", "chore", "Linus"),
		];
		assert_eq!(graph_hits(&commits, "parser"), [0]);
		assert_eq!(graph_hits(&commits, "hopper"), [1]);
		assert_eq!(graph_hits(&commits, "abc"), [0]);
		assert!(graph_hits(&commits, "  ").is_empty());
	}

	#[test]
	fn diff_search_looks_at_both_sides() {
		let line = |no, text: &str| Some(Line { no, text: text.to_owned(), mark: None, raw: None });
		let doc = DiffDoc {
			request:   DiffRequest {
				path:       "a".into(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			old_label: String::new(),
			new_label: String::new(),
			rows:      vec![
				DiffRow { kind: RowKind::Context, old: line(1, "alpha"), new: line(1, "alpha") },
				DiffRow { kind: RowKind::Changed, old: line(2, "Beta"), new: line(2, "gamma") },
				DiffRow { kind: RowKind::Added, old: None, new: line(3, "BETA two") },
			],
			hunks:     Vec::new(),
			binary:    false,
			adds:      1,
			dels:      0,
			patchable: true,
			assets:    None,
		};
		assert_eq!(diff_hits(Some(&doc), "beta"), [1, 2]);
		assert!(diff_hits(Some(&doc), "").is_empty());
		assert!(diff_hits(None, "beta").is_empty());
	}

	/// A diff job asked again after a reconnect streams from the start
	/// under the same ticket: its lines replace those that came, under a
	/// new run, instead of appending to them.
	#[test]
	fn a_diff_streamed_again_starts_its_sides_over() {
		use super::Sides;
		use crate::model::Update;

		let update = |old: &[&str], old_offset, new: &[&str], new_offset| Update {
			old_offset,
			old_lines: old.iter().map(|l| (*l).to_owned()).collect(),
			new_offset,
			new_lines: new.iter().map(|l| (*l).to_owned()).collect(),
			progress: Default::default(),
		};
		let shape = |sides: &Option<Sides>| {
			let s = sides.as_ref().expect("sides");
			(s.key(), s.old.len(), s.new.len())
		};
		let mut sides = None;
		Sides::apply(&mut sides, 7, update(&["a"], 0, &["a", "b"], 0));
		Sides::apply(&mut sides, 7, update(&["c"], 1, &[], 2));
		assert_eq!(shape(&sides), ((7, 0), 2, 2));

		Sides::apply(&mut sides, 7, update(&["a"], 0, &["A"], 0));
		assert_eq!(shape(&sides), ((7, 1), 1, 1), "the lost run's lines are gone");
		assert_eq!(sides.as_ref().and_then(|s| s.new.get(0)), Some("A"));
		Sides::apply(&mut sides, 7, update(&[], 1, &["B"], 1));
		assert_eq!(shape(&sides), ((7, 1), 1, 2), "the new run continues");

		Sides::apply(&mut sides, 8, update(&["x"], 0, &[], 0));
		assert_eq!(shape(&sides), ((8, 0), 1, 0), "a new job starts over");
	}

	#[test]
	fn blob_reads_answer_their_ticket_once_and_canceled_ones_never() {
		use crate::asset::Blob;

		let repo = TempRepo::new("blob", 1);
		let (mut s, mut notes) = open(&repo);
		let canceled = s.read_blob(String::from("HEAD:f0.txt"));
		let read = s.read_blob(String::from("HEAD:f0.txt"));
		let missing = s.read_blob(String::from("HEAD:nope.txt"));
		s.cancel_blob(canceled);
		let version = s.version;
		let start = Instant::now();
		let (mut got, mut gone) = (None, None);
		while got.is_none() || gone.is_none() {
			assert!(start.elapsed() < Duration::from_secs(15), "timed out; notes: {notes:?}");
			s.poll(&mut notes, Quiet::default());
			got = got.or_else(|| s.take_blob(read));
			gone = gone.or_else(|| s.take_blob(missing));
			std::thread::sleep(Duration::from_millis(15));
		}
		assert_eq!(got, Some(Blob::Bytes { bytes: Arc::from(&b"0\n"[..]), lfs: None }));
		assert_eq!(gone, Some(Blob::Missing));
		assert_eq!((s.take_blob(read), s.take_blob(canceled)), (None, None));
		assert_eq!(s.version, version, "blob answers render nothing");
	}

	#[test]
	fn polls_wait_for_the_refresh_answer_then_rest_after_its_cost() {
		let script = Script::default();
		let mut s = script.session();
		let start = Instant::now();
		assert!(s.poll_due(start), "nothing asked yet");

		s.refresh();
		let first = script.0.ticket.get();
		assert!(!s.poll_due(start + Duration::from_secs(600)), "its refresh is unanswered");
		script.answer(&mut s, first - 1, status(Vec::new()));
		let failed = Event::Failed { what: "diff".into(), error: String::from("x") };
		script.answer(&mut s, first + 1, failed);
		assert!(!s.poll_due(start + Duration::from_secs(600)), "an older or unrelated answer");

		s.refresh();
		assert_eq!(script.refreshes(), 2, "an explicit refresh never waits");
		let merged = script.0.ticket.get();
		script.answer(&mut s, first, status(Vec::new()));
		assert!(!s.poll_due(start + Duration::from_secs(600)), "the newer refresh is unanswered");

		// The run answered once with the newest ticket, asked a second ago.
		let asked = Instant::now()
			.checked_sub(Duration::from_secs(1))
			.expect("a second after boot");
		s.refreshing = Some((merged, asked));
		script.answer(&mut s, merged, status(Vec::new()));
		let rest = s.rest_until.expect("answered");
		assert!(rest >= asked + Duration::from_secs(1) * (1 + super::POLL_REST));
		let before = rest
			.checked_sub(Duration::from_millis(1))
			.expect("after asking");
		assert!(!s.poll_due(before), "still resting");
		assert!(s.poll_due(rest));

		// The worker's own refresh (ticket 0) leaves ours waiting; a newer
		// refresh's answer clears it, a failed one too.
		s.refresh();
		let ours = script.0.ticket.get();
		script.answer(&mut s, 0, status(Vec::new()));
		assert!(s.refreshing.is_some(), "ours is still queued");
		let failed = Event::Failed { what: "status".into(), error: String::from("x") };
		script.answer(&mut s, ours + 3, failed);
		assert!(s.refreshing.is_none());
	}

	#[test]
	fn a_preview_keeps_a_pending_diff_but_never_supersedes_live_status() {
		let script = Script::default();
		let mut s = script.session();
		s.open_file(
			DiffRequest {
				path:       String::from("a"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		let preview =
			|| Event::Snapshot(Box::new(Snapshot { provisional: true, ..Snapshot::default() }));
		script.answer(&mut s, 1, preview());
		assert!(s.has_snapshot() && s.open.is_some());
		assert!(s.run_observed(Op::StageAll).is_err());
		assert_eq!(s.status_read().count, 0);

		let working = Working { files: vec![edited("a", 10)] };
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { working, ..Snapshot::default() })),
		);
		script.answer(&mut s, 1, preview());
		assert!(s.ready && s.open.is_some());
		assert_eq!(s.snap.working.files[0].path, "a");
		assert_eq!(s.status_read().count, 1);
	}

	#[test]
	fn an_open_diff_reloads_only_when_its_own_entry_changes() {
		let script = Script::default();
		let mut s = script.session();
		let working = Working { files: vec![edited("a", 10), edited("b", 20)] };
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { working, ..Snapshot::default() })),
		);
		let request = DiffRequest {
			path:       String::from("a"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		assert_eq!(script.diffs().len(), 1);

		script.answer(&mut s, 1, status(vec![edited("a", 10), edited("b", 21)]));
		assert_eq!(script.diffs().len(), 1, "only another file changed");

		script.answer(&mut s, 1, status(vec![edited("a", 11), edited("b", 21)]));
		assert_eq!(script.diffs().len(), 2, "its content changed");

		let staged = WorkingFile {
			staged: Some(Change::Modified),
			unstaged: None,
			staged_stamp: 5,
			..edited("a", 0)
		};
		script.answer(&mut s, 1, status(vec![staged, edited("b", 21)]));
		let diffs = script.diffs();
		assert_eq!(diffs.len(), 3, "its side emptied");
		assert_eq!(diffs[2].scope, Scope::Staged);
		assert_eq!(s.open.as_ref().map(|o| &o.request.scope), Some(&Scope::Staged));

		script.answer(&mut s, 1, status(vec![edited("b", 21)]));
		assert!(s.open.is_none(), "its file left the status");
		assert_eq!(script.diffs().len(), 3);
	}
}
