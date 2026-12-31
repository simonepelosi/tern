//! The engine's threads for one front end (a window, or one client of a
//! daemon): [`Worker`] takes [`Request`]s and answers with [`Event`]s,
//! waking the front end after each batch.
//!
//! - `files-main` owns the state: the root, the listing cache (what the front
//!   end last saw of each folder, so refreshes go out as deltas), the watcher,
//!   rate limits, git status scheduling and the filter index.
//! - `files-list` threads (two) read folders in priority order (a folder the
//!   user opened before a revealed file's ancestors before a hover prefetch
//!   before a restored session), each with its own git exclude matcher, and
//!   resolve blocks' projects.
//! - `files-git` runs `git status` for the root's repository: at most one run
//!   in flight, 300 ms after the last change that could matter, never sooner
//!   than `max(1 s, 4 × the last run)` after the previous one, and only while
//!   the pane shows. Results go out as deltas. While the front end lends the
//!   root's repository to a reader that already reads it
//!   ([`Worker::lend_status`]: a git view's), the same schedule asks that
//!   reader instead and takes its answer ([`Worker::supply_status`]): one `git
//!   status` per change serves both.
//! - `files-op` runs file operations one at a time (their undo records must
//!   apply in order) and the folders they touched are re-listed at once,
//!   without waiting for the watcher.
//! - The platform watcher ([`stencil_os::watch::tree`]) reports folders; a
//!   change in a folder the front end hasn't listed re-reads no folder, a
//!   listed one is re-read at most four times a second. Where it sees listed
//!   folders only (Linux), a [`watch::RepoWatch`] beside it schedules status
//!   runs, or a 5 s poll where that can't cover the repository. Without a live
//!   watcher, listed folders are re-read every 5 s while shown. Hidden for 10
//!   s, the watchers and status stop; shown again, listed folders are re-read
//!   (as deltas) and status runs once. Root switches keep up to four inactive
//!   roots and their watchers for the same grace period, without listing or
//!   running status while inactive; rapid switches replay cached results.
//!
//! Nothing here touches the front end's thread.

use std::{
	cmp::Ordering as CmpOrdering,
	collections::BinaryHeap,
	path::{Path, PathBuf},
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	thread::JoinHandle,
	time::{Duration, Instant},
};

use flume::RecvTimeoutError;
use parking_lot::{Condvar, Mutex};
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Builder, Qos, Wake};
use stencil_vcs::{FileStatus, Repo, git::GitRepo};

use crate::{
	index::{Found, Ignore, Indexer, WalkOpts},
	listing::{self, Flags, Kind, Listing},
	ops::{self, Trash},
	proto::{Change, Event, Opts, Prio, RelPath, Request, join, rel_of},
	status::{Status, StatusMap, parent},
	watch,
};

/// A status run on `files-git`: the root's repository (root session, the
/// repository and the root's path in it), or nested checkouts.
enum GitJob {
	Root(u64, RepoCtx),
	Nested(u64, Vec<NestedJob>),
}

/// One nested checkout's status run: its folder (relative and on disk) and
/// its repository once opened.
struct NestedJob {
	dir:  RelPath,
	path: PathBuf,
	git:  Option<Arc<GitRepo>>,
}

/// A checkout of its own in a folder of the tree (`.git` inside it, a clone
/// beside others, a submodule), found when its parent folder is listed.
struct Nested {
	/// Its repository, opened by its first status run.
	git:    Option<Arc<GitRepo>>,
	/// Its last status, paths relative to the tree's root.
	status: StatusMap,
	/// A change under it since that status.
	dirty:  bool,
}

/// The folders among `listing`'s (`dir`'s entries, `path` on disk) with a
/// `.git` of their own: one probe per folder git does not ignore.
fn nested_dirs(path: &Path, dir: &[u8], listing: &Listing) -> Vec<RelPath> {
	listing
		.iter()
		.filter(|e| e.kind == Kind::Dir && !e.flags.has(Flags::IGNORED))
		.filter(|e| join(path, e.name).join(".git").exists())
		.map(|e| child_rel(dir, e.name))
		.collect()
}

/// Opens the checkout at `path` and reads its status, paths prefixed with
/// `dir`. `None` when `path` is not a checkout's root (a malformed `.git`
/// makes git find the one above) or git fails.
fn nested_status(job: &mut NestedJob) -> Option<StatusMap> {
	if job.git.is_none() {
		let git = GitRepo::discover(&job.path).ok()??;
		let own = std::fs::canonicalize(git.root()).ok()? == std::fs::canonicalize(&job.path).ok()?;
		job.git = own.then(|| Arc::new(git));
	}
	let mut read = job
		.git
		.as_ref()?
		.status()
		.inspect_err(|e| tracing::debug!(error = %e, "nested status failed"))
		.ok()?;
	for entry in &mut read.entries {
		entry.path = child_rel(&job.dir, &entry.path);
	}
	Some(status_map(&read.entries, &[]))
}

/// Most paths a filter index holds.
const INDEX_CAP: usize = 2_000_000;
/// Most paths indexed under a home directory.
const HOME_CAP: usize = 300_000;
/// How long a hidden pane keeps its watcher.
const HIDDEN_GRACE: Duration = Duration::from_secs(10);
/// Most recently shown inactive roots kept warm.
const WARM_ROOTS: usize = 4;
/// A listed folder is re-read at most this often on watcher changes.
const RELIST_GAP: Duration = Duration::from_millis(250);
/// Without a live watcher, listed folders are re-read this often.
const POLL: Duration = Duration::from_secs(5);
/// Git status waits this long after the last change.
const STATUS_DEBOUNCE: Duration = Duration::from_millis(300);
/// The filter index is rebuilt when older than this at the next filter.
const INDEX_STALE: Duration = Duration::from_secs(60);
/// An idle filter index is dropped after this.
const INDEX_DROP: Duration = Duration::from_secs(300);

/// How the engine runs.
#[derive(Clone, Debug)]
pub struct Config {
	/// Where trashed files go (the system Trash, or a sandbox headless).
	pub trash:   Trash,
	/// Folder-reading threads.
	pub listers: usize,
	/// Watcher coalescing.
	pub latency: Duration,
	/// Folders whose changes never schedule a git status or re-read ignore
	/// rules: an app's own background writes, like its logs, inside a
	/// watched tree. Those listed in the tree are still re-read.
	pub quiet:   Vec<PathBuf>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			trash:   Trash::System,
			listers: 2,
			latency: Duration::from_millis(100),
			quiet:   Vec::new(),
		}
	}
}

/// The engine for one front end; dropping it stops every thread.
pub struct Worker {
	/// Into `files-main`.
	tx:   flume::Sender<Msg>,
	/// Out of `files-main`.
	rx:   flume::Receiver<Event>,
	/// Status runs asked of the lent repository's reader, shared with
	/// `files-main`.
	asks: Arc<AtomicU64>,
	/// `files-main`, joined on drop.
	main: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Worker {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Worker")
	}
}

impl Worker {
	/// Starts the engine; `wake` runs (on an engine thread) whenever events
	/// are ready.
	///
	/// # Errors
	/// A thread couldn't be spawned.
	pub fn start(config: Config, wake: Wake) -> std::io::Result<Self> {
		let (tx, inbox) = flume::unbounded();
		let (out, rx) = flume::unbounded();
		let loop_tx = tx.clone();
		let state = Main::new(config, loop_tx, out, wake);
		let asks = Arc::clone(&state.asks);
		let main = Builder::new("files-main", Qos::User).spawn(move || state.run(&inbox))?;
		Ok(Self { tx, rx, asks, main: Some(main) })
	}

	/// Sends a request.
	pub fn send(&self, request: Request) {
		let _ = self.tx.send(Msg::Req(request));
	}

	/// Lends the git status runs of the repository at `repo` (its root, as
	/// [`Event::Opened`] names it) to a reader that already reads it, or
	/// takes them back (`None`). While the shown root is in it, a run that
	/// falls due asks instead of running git: [`Self::status_asks`] counts
	/// up and the front end wakes, and [`Self::supply_status`] answers. An
	/// ask left unanswered when the lend ends runs git at once.
	pub fn lend_status(&self, repo: Option<PathBuf>) {
		let _ = self.tx.send(Msg::Lend(repo));
	}

	/// How many status runs the engine has asked of the lent repository's
	/// reader ([`Self::lend_status`]).
	pub fn status_asks(&self) -> u64 {
		self.asks.load(Ordering::Acquire)
	}

	/// Gives the engine the lent repository's status as its reader read it
	/// (every changed path, repository-relative, and the summary) and how
	/// long reading took. It answers the ask in flight, if any, and goes out
	/// as an [`Event::Status`] delta like the engine's own runs; ignored
	/// unless `repo` is lent and holds the shown root, and while a run the
	/// engine started itself before the lend is in flight.
	pub fn supply_status(
		&self,
		repo: PathBuf,
		result: Result<stencil_vcs::WorktreeStatus, String>,
		took: Duration,
	) {
		let _ = self.tx.send(Msg::Supply { repo, result, took });
	}

	/// The next event, if one is ready.
	pub fn try_recv(&self) -> Option<Event> {
		self.rx.try_recv().ok()
	}
}

impl Drop for Worker {
	fn drop(&mut self) {
		let _ = self.tx.send(Msg::Quit);
		if let Some(main) = self.main.take() {
			let _ = main.join();
		}
	}
}

/// Into `files-main`.
enum Msg {
	/// From the front end.
	Req(Request),
	/// A folder was read.
	Listed {
		/// The root it belongs to.
		session: u64,
		/// The folder.
		dir:     RelPath,
		/// Its entries or the error.
		result:  Result<Listing, String>,
		/// Its folders with a checkout of their own ([`nested_dirs`]).
		nested:  Vec<RelPath>,
	},
	/// A project was resolved.
	Resolved {
		/// Asked about.
		dir:  PathBuf,
		/// Its workspace root.
		root: PathBuf,
	},
	/// The watcher's batch.
	Watch {
		/// The root it belongs to.
		session: u64,
		/// What changed.
		events:  Vec<watch::Event>,
	},
	/// The repository watch attached or saw a change outside the listing watch.
	RepoChanged { session: u64 },
	/// A status run of nested checkouts finished.
	Nested {
		/// The root it belongs to.
		session: u64,
		/// Each checkout's folder, repository and status (paths relative to
		/// the root).
		maps:    Vec<(RelPath, Arc<GitRepo>, StatusMap)>,
		/// How long git took.
		took:    Duration,
	},
	/// A status run finished.
	Status {
		/// The root it belongs to.
		session: u64,
		/// The paths and summary, or the error.
		result:  Result<(StatusMap, stencil_vcs::WorktreeSummary), String>,
		/// How long git took.
		took:    Duration,
	},
	/// The front end lent a repository's status runs, or took them back
	/// ([`Worker::lend_status`]).
	Lend(Option<PathBuf>),
	/// The lent repository's reader read its status
	/// ([`Worker::supply_status`]).
	Supply {
		/// The repository's root.
		repo:   PathBuf,
		/// Its changed paths and summary, or the error.
		result: Result<stencil_vcs::WorktreeStatus, String>,
		/// How long reading took.
		took:   Duration,
	},
	/// Filter results.
	Found {
		/// The root it belongs to.
		session: u64,
		/// The results.
		found:   Found,
	},
	/// An operation finished.
	OpDone {
		/// The root it belongs to.
		session: u64,
		/// The request's id.
		id:      u32,
		/// What happened.
		outcome: ops::Outcome,
	},
	/// Stop.
	Quit,
}

/// The root's repository as the listers use it.
#[derive(Clone)]
struct RepoCtx {
	/// The repository.
	git:    Arc<GitRepo>,
	/// The root's path inside the repository (`a/b/`, or empty).
	prefix: Vec<u8>,
}

/// Finds the root's repository and its path within that repository.
fn repo_context(path: &Path) -> Option<RepoCtx> {
	let Ok(Some(Repo::Git(git))) = stencil_vcs::detect(path) else {
		return None;
	};
	let mut prefix = rel_of(git.root(), path)?;
	if !prefix.is_empty() {
		prefix.push(b'/');
	}
	Some(RepoCtx { git, prefix })
}

/// A folder-reading job.
struct Job {
	/// Urgency.
	prio: Prio,
	/// Arrival order (FIFO within a priority).
	seq:  u64,
	/// What to do.
	kind: JobKind,
}

/// What a lister does.
enum JobKind {
	/// Read a folder.
	List {
		/// The root it belongs to.
		session:        u64,
		/// The folder, relative.
		dir:            RelPath,
		/// The folder, absolute.
		path:           PathBuf,
		/// The folder itself is ignored.
		parent_ignored: bool,
		/// The folder is a symlink (checked for loops).
		link:           bool,
		/// The root, for loop checks.
		root:           PathBuf,
		/// The repository, for excludes.
		repo:           Option<RepoCtx>,
		/// Exclude matchers older than this are rebuilt (a `.gitignore`
		/// changed).
		excludes:       u64,
		/// Whether to collect per-entry metadata (`size`, `mtime`, `btime`,
		/// `mode`).
		metadata:       bool,
	},
	/// Find a directory's project.
	Resolve(PathBuf),
	/// Run an operation.
	Op {
		/// The root it belongs to.
		session: u64,
		/// The request's id.
		id:      u32,
		/// What to do.
		change:  Change,
	},
}

impl PartialEq for Job {
	fn eq(&self, other: &Self) -> bool {
		self.cmp(other) == CmpOrdering::Equal
	}
}

impl Eq for Job {}

impl PartialOrd for Job {
	fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
		Some(self.cmp(other))
	}
}

impl Ord for Job {
	/// The max-heap pops the most urgent, oldest job first.
	fn cmp(&self, other: &Self) -> CmpOrdering {
		other
			.prio
			.cmp(&self.prio)
			.then_with(|| other.seq.cmp(&self.seq))
	}
}

/// The listers' shared queue.
struct Queue {
	/// Pending jobs.
	jobs:  Mutex<BinaryHeap<Job>>,
	/// Signals new jobs.
	ready: Condvar,
	/// Tells the listers to exit.
	quit:  AtomicBool,
}

impl Queue {
	/// Queues a job.
	fn push(&self, job: Job) {
		self.jobs.lock().push(job);
		self.ready.notify_one();
	}

	/// Waits for the next job; `None` once quitting.
	fn pop(&self) -> Option<Job> {
		let mut jobs = self.jobs.lock();
		loop {
			if self.quit.load(Ordering::Relaxed) {
				return None;
			}
			if let Some(job) = jobs.pop() {
				return Some(job);
			}
			self.ready.wait(&mut jobs);
		}
	}
}

/// A lister thread: reads folders with its own exclude matcher.
fn lister(queue: &Queue, tx: &flume::Sender<Msg>) {
	tracing::debug!("lister thread started");
	let mut excludes: Option<(PathBuf, u64, stencil_vcs::git::Excludes)> = None;
	let mut path_buf = Vec::new();
	while let Some(job) = queue.pop() {
		let msg = match job.kind {
			JobKind::List {
				session,
				dir,
				path,
				parent_ignored,
				link,
				root,
				repo,
				excludes: generation,
				metadata,
			} => {
				let result = if link && is_loop(&root, &path) {
					Err(crate::proto::LIST_LOOP.to_owned())
				} else {
					let matcher = repo.as_ref().and_then(|repo| {
						let fresh = excludes
							.as_ref()
							.is_some_and(|(at, g, _)| at == repo.git.root() && *g >= generation);
						if !fresh {
							excludes = repo
								.git
								.excludes()
								.ok()
								.map(|e| (repo.git.root().to_path_buf(), generation, e));
						}
						excludes.as_mut().map(|(_, _, e)| {
							// A nested checkout's rules see paths below its own
							// folder.
							let strip = rel_of(&root, repo.git.root())
								.map_or(0, |p| if p.is_empty() { 0 } else { p.len() + 1 });
							(e, repo.prefix.as_slice(), strip)
						})
					});
					let reader = if metadata {
						listing::read_meta
					} else {
						listing::read
					};
					match matcher {
						Some((ex, prefix, strip)) => {
							reader(&path, &dir, parent_ignored, &mut |rel, is_dir| {
								path_buf.clear();
								path_buf.extend_from_slice(prefix);
								path_buf.extend_from_slice(&rel[strip..]);
								ex.is_ignored(&path_buf, is_dir)
							})
						},
						None => reader(&path, &dir, parent_ignored, &mut |_, _| false),
					}
					.map_err(|e| io_message(&e))
				};
				let nested = result
					.as_ref()
					.map(|listing| nested_dirs(&path, &dir, listing))
					.unwrap_or_default();
				Msg::Listed { session, dir, result, nested }
			},
			JobKind::Resolve(dir) => {
				let root = project_root(&dir);
				Msg::Resolved { dir, root }
			},
			JobKind::Op { .. } => continue,
		};
		if tx.send(msg).is_err() {
			return;
		}
	}
	tracing::debug!("lister thread done");
}

/// Whether symlinked folder `path` points at one of its own ancestors (or
/// the root's).
fn is_loop(root: &Path, path: &Path) -> bool {
	let (Ok(target), Some(parent)) = (std::fs::canonicalize(path), path.parent()) else {
		return false;
	};
	let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
	let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
	parent.starts_with(&target) || root.starts_with(&target)
}

/// The workspace root of `dir` (git or jj), else `dir`.
pub fn project_root(dir: &Path) -> PathBuf {
	match stencil_vcs::detect_for_display(dir) {
		Ok(Some(Repo::Git(repo))) => repo.root().to_path_buf(),
		Ok(Some(Repo::Jj(ws))) => ws.root().to_path_buf(),
		_ => dir.to_path_buf(),
	}
}

/// A listing protocol error without the numeric OS error suffix.
pub fn io_message(e: &std::io::Error) -> String {
	match e.kind() {
		std::io::ErrorKind::PermissionDenied => crate::proto::LIST_PERMISSION_DENIED.to_owned(),
		std::io::ErrorKind::NotFound => crate::proto::LIST_NOT_FOUND.to_owned(),
		std::io::ErrorKind::NotADirectory => crate::proto::LIST_NOT_A_FOLDER.to_owned(),
		_ => {
			let text = e.to_string();
			match text.find(" (os error") {
				Some(at) => text[..at].to_owned(),
				None => text,
			}
		},
	}
}

/// The open root's state.
struct Root {
	/// Tags jobs and results for this root.
	session:             u64,
	/// The root folder.
	path:                PathBuf,
	/// Opening failure, replayed when reactivated.
	error:               Option<String>,
	/// Index options when this root was last active.
	opts:                Opts,
	/// Last successful summary, replayed without another status run.
	summary:             Option<stencil_vcs::WorktreeSummary>,
	/// Its repository, if any.
	repo:                Option<RepoCtx>,
	/// Watcher changes may have created, removed or retargeted its checkout.
	repo_dirty:          bool,
	/// Exclude matcher for watcher filtering (main thread).
	excludes:            Option<stencil_vcs::git::Excludes>,
	/// The configured quiet folders strictly inside the root, relative to it.
	quiet:               Vec<RelPath>,
	/// What the front end last saw of each listed folder.
	cache:               HashMap<RelPath, Listing>,
	/// Cached folders replayable once after a warm activation.
	replay:              HashSet<RelPath>,
	/// Folders being read, and whether the front end asked (a full listing
	/// goes out) or the watcher did (a delta).
	reading:             HashMap<RelPath, bool>,
	/// Folders to re-read, and when.
	due:                 HashMap<RelPath, Instant>,
	/// When each folder was last read.
	last_read:           HashMap<RelPath, Instant>,
	/// The watcher.
	watch:               Option<watch::TreeWatch>,
	/// Shallow watches miss collapsed folders and `.git`. Poll only status
	/// until the repository watch is ready or if it cannot cover the tree.
	repo_watch:          Option<Arc<OnceLock<watch::RepoWatch>>>,
	/// Whether the listing watcher is live.
	live:                bool,
	/// The root's own repository's last status (its reader's, when lent).
	status:              StatusMap,
	/// The checkouts of their own in listed folders, by folder.
	nested:              HashMap<RelPath, Nested>,
	/// [`Self::status`] with every nested checkout's laid over it: what the
	/// front end last saw (`None`: no nested checkouts).
	overlay:             Option<StatusMap>,
	/// When the dirty nested checkouts' next status run should start.
	nested_due:          Option<Instant>,
	/// A nested status run is in flight.
	nested_run:          bool,
	/// A status run is in flight.
	status_run:          bool,
	/// That run is an ask of the lent repository's reader, not `files-git`'s
	/// ([`Worker::lend_status`]).
	status_lent:         bool,
	/// When the next status run should start.
	status_due:          Option<Instant>,
	/// When the oldest change waiting for a status run arrived.
	status_first:        Option<Instant>,
	/// When the last status run ended and how long it took.
	status_end:          Option<(Instant, Duration)>,
	/// The filter index.
	index:               Option<Indexer>,
	/// When the filter was last used.
	index_used:          Instant,
	/// A rescan made the index stale.
	index_dirty:         bool,
	/// Exclude matchers older than this are rebuilt.
	excludes_generation: u64,
	/// The last poll without a live watcher.
	polled:              Instant,
}

impl Root {
	fn stop_watch(&mut self) {
		self.watch = None;
		self.repo_watch = None;
	}

	fn poll_status(&self) -> bool {
		self
			.repo_watch
			.as_ref()
			.is_some_and(|slot| !slot.get().is_some_and(watch::RepoWatch::live))
	}

	/// Installing inotify watches walks the worktree. Don't hold up listings
	/// or keep a retired root alive while that runs.
	fn watch_repo(&mut self, tx: &flume::Sender<Msg>, config: &Config) {
		let Some(repo) = &self.repo else {
			return;
		};
		let slot = Arc::new(OnceLock::new());
		let target = Arc::downgrade(&slot);
		self.repo_watch = Some(slot);
		let path = repo.git.root().to_owned();
		// The repository may reach above the Files root, and so may its quiet
		// folders.
		let quiet = quiet_in(&path, &config.quiet);
		let latency = config.latency;
		let (tx, session) = (tx.clone(), self.session);
		let notify = move || {
			let _ = tx.send(Msg::RepoChanged { session });
		};
		let start = move || {
			if target.strong_count() == 0 {
				return;
			}
			let watch = watch::RepoWatch::start_except(&path, latency, &quiet, notify.clone());
			// One that cannot cover the tree is dropped: polling stands in, and
			// its inotify watches go back to the user's other programs.
			if let Ok(watch) = watch
				&& watch.live()
				&& let Some(slot) = target.upgrade()
			{
				let _ = slot.set(watch);
				// Catch writes during the walk, after the first status read.
				notify();
			}
		};
		if let Err(error) = stencil_thread::blocking::run(Qos::Utility, start) {
			tracing::warn!(%error, "cannot start repository watch; polling status");
		}
	}

	/// What the front end shows.
	fn displayed(&self) -> &StatusMap {
		self.overlay.as_ref().unwrap_or(&self.status)
	}

	/// [`Self::status`] and the nested checkouts' as one map: each path's
	/// status comes from the innermost checkout holding it. The outer one
	/// keeps its word on a nested folder itself (a submodule's moved
	/// commit) unless that is a collapsed `?? child/`, which would mark
	/// every file in it untracked.
	fn compose(&self) -> Option<StatusMap> {
		if self.nested.is_empty() {
			return None;
		}
		let owns = |dir: &[u8], path: &[u8], untracked_dir: bool| {
			if untracked_dir && path != dir && self.nested.contains_key(path) {
				return false;
			}
			let mut at = parent(path);
			while at.len() > dir.len() {
				if self.nested.contains_key(at) {
					return false;
				}
				at = parent(at);
			}
			true
		};
		let outer = self
			.status
			.entries()
			.filter(|&(p, _, d)| owns(b"".as_slice(), p, d));
		let inner = self.nested.iter().flat_map(|(dir, repo)| {
			repo
				.status
				.entries()
				.filter(move |&(p, _, d)| owns(dir.as_slice(), p, d))
		});
		Some(StatusMap::build(outer.chain(inner)))
	}

	/// Marks the nested checkouts at, above or below `rel` changed, their
	/// status due at `at`.
	fn refresh_nested(&mut self, rel: &[u8], at: Instant) {
		for (dir, nested) in &mut self.nested {
			if under(rel, dir) || under(dir, rel) {
				nested.dirty = true;
				self.nested_due.get_or_insert(at);
			}
		}
	}

	/// Forgets an ask of the lent repository's reader still in flight
	/// ([`Worker::lend_status`]), which will not be answered: git runs
	/// instead at `now`, or once the root shows again.
	fn drop_ask(&mut self, now: Instant) {
		if !std::mem::take(&mut self.status_lent) {
			return;
		}
		self.status_run = false;
		self.status_due = Some(now);
	}
}

/// An inactive root. Its watcher only records invalidations; no timer runs
/// its reads, status or index work.
struct WarmRoot {
	at:   Instant,
	root: Root,
}

/// `files-main`.
struct Main {
	/// Configuration.
	config:     Config,
	/// Messages to itself (from listers, the watcher, git, ops).
	tx:         flume::Sender<Msg>,
	/// Events out.
	out:        flume::Sender<Event>,
	/// Wakes the front end.
	wake:       Wake,
	/// Wake pending.
	dirty:      bool,
	/// The listers' queue.
	queue:      Arc<Queue>,
	/// Lister threads.
	listers:    Vec<JoinHandle<()>>,
	/// Job order.
	seq:        u64,
	/// Root sessions.
	sessions:   u64,
	/// The open root.
	root:       Option<Root>,
	/// Recently active roots, oldest first.
	warm:       Vec<WarmRoot>,
	/// Applying an inactive root's background result: don't publish its events.
	silent:     bool,
	/// Options.
	opts:       Opts,
	/// The pane shows.
	shown:      bool,
	/// Since when it is hidden.
	hidden_at:  Option<Instant>,
	/// Resolved projects.
	projects:   HashMap<PathBuf, PathBuf>,
	/// Into `files-git`.
	git:        Option<flume::Sender<GitJob>>,
	/// Into `files-op`.
	ops:        Option<flume::Sender<Job>>,
	/// Shared exclude generation.
	generation: Arc<AtomicU64>,
	/// Polling instead of watching ([`Request::Watch`]).
	polling:    bool,
	/// The repository whose status runs a reader outside answers, by root
	/// ([`Worker::lend_status`]).
	lent:       Option<PathBuf>,
	/// Status runs asked of that reader, shared with [`Worker`].
	asks:       Arc<AtomicU64>,
}

impl Main {
	fn new(config: Config, tx: flume::Sender<Msg>, out: flume::Sender<Event>, wake: Wake) -> Self {
		Self {
			config,
			tx,
			out,
			wake,
			dirty: false,
			queue: Arc::new(Queue {
				jobs:  Mutex::new(BinaryHeap::new()),
				ready: Condvar::new(),
				quit:  AtomicBool::new(false),
			}),
			listers: Vec::new(),
			seq: 0,
			sessions: 0,
			root: None,
			warm: Vec::new(),
			silent: false,
			opts: Opts::default(),
			shown: true,
			hidden_at: None,
			projects: HashMap::default(),
			git: None,
			ops: None,
			generation: Arc::new(AtomicU64::new(0)),
			polling: false,
			lent: None,
			asks: Arc::new(AtomicU64::new(0)),
		}
	}

	/// Whether the shown root's repository is lent
	/// ([`Worker::lend_status`]).
	fn lends(&self) -> bool {
		let (Some(lent), Some(root)) = (&self.lent, &self.root) else {
			return false;
		};
		root.repo.as_ref().is_some_and(|r| r.git.root() == lent)
	}

	/// The front end lent a repository's status runs, or took them back.
	fn lend(&mut self, repo: Option<PathBuf>) {
		tracing::debug!(repo = ?repo, "status lent");
		self.lent = repo;
		if self.lends() {
			return;
		}
		// An ask nobody answers now: git runs instead, at once.
		if let Some(root) = self.root.as_mut() {
			root.drop_ask(Instant::now());
		}
	}

	/// The lent repository's reader read its status.
	fn supplied(
		&mut self,
		repo: &Path,
		result: Result<stencil_vcs::WorktreeStatus, String>,
		took: Duration,
	) {
		if self.lent.as_deref() != Some(repo) || !self.lends() {
			return;
		}
		let Some(root) = self.root.as_mut() else {
			return;
		};
		// A run the engine started before the lend answers for itself.
		if root.status_run && !root.status_lent {
			return;
		}
		root.status_lent = false;
		let prefix = root.repo.as_ref().map_or_default(|r| r.prefix.clone());
		let session = root.session;
		let result = result.map(|s| (status_map(&s.entries, &prefix), s.summary));
		self.status_done(session, result, took);
	}

	/// The loop: messages, then due timers, then one wake.
	fn run(mut self, inbox: &flume::Receiver<Msg>) {
		loop {
			let timeout = self
				.next_deadline()
				.map(|at| at.saturating_duration_since(Instant::now()));
			let msg = match timeout {
				Some(t) => inbox.recv_timeout(t),
				None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
			};
			match msg {
				Ok(Msg::Quit) | Err(RecvTimeoutError::Disconnected) => {
					break;
				},
				Ok(msg) => {
					self.handle(msg);
					while let Ok(msg) = inbox.try_recv() {
						if matches!(msg, Msg::Quit) {
							self.stop();
							return;
						}
						self.handle(msg);
					}
				},
				Err(RecvTimeoutError::Timeout) => {},
			}
			self.timers();
			if std::mem::take(&mut self.dirty) {
				self.wake.wake();
			}
		}
		self.stop();
	}

	/// Stops the threads.
	fn stop(&mut self) {
		self.queue.quit.store(true, Ordering::Relaxed);
		self.queue.ready.notify_all();
		self.root = None;
		self.warm.clear();
		for lister in self.listers.drain(..) {
			let _ = lister.join();
		}
	}

	/// Sends an event.
	fn emit(&mut self, event: Event) {
		if self.silent && !matches!(event, Event::OpDone { .. }) {
			return;
		}
		let _ = self.out.send(event);
		self.dirty = true;
	}

	/// Queues a lister job (starting the listers on first use).
	fn push(&mut self, prio: Prio, kind: JobKind) {
		if self.listers.is_empty() {
			for i in 0..self.config.listers.max(1) {
				let (queue, tx) = (Arc::clone(&self.queue), self.tx.clone());
				// Listers block on folder reads and keep the queue's priority
				// order: dedicated threads, not the pool.
				match Builder::new(format!("files-list-{i}"), Qos::User)
					.spawn(move || lister(&queue, &tx))
				{
					Ok(handle) => self.listers.push(handle),
					Err(error) => {
						tracing::warn!(error = %error, "cannot spawn a files-list thread");
					},
				}
			}
		}
		self.seq += 1;
		self.queue.push(Job { prio, seq: self.seq, kind });
	}

	fn handle(&mut self, msg: Msg) {
		let session = match &msg {
			Msg::Listed { session, .. }
			| Msg::Watch { session, .. }
			| Msg::RepoChanged { session }
			| Msg::Status { session, .. }
			| Msg::Nested { session, .. }
			| Msg::Found { session, .. }
			| Msg::OpDone { session, .. } => Some(*session),
			_ => None,
		};
		if let Some(session) = session
			&& self.root.as_ref().is_none_or(|r| r.session != session)
			&& let Some(i) = self.warm.iter().position(|r| r.root.session == session)
		{
			// Existing handlers maintain the same invalidation and in-flight
			// bookkeeping for warm roots, but only the active root emits UI data.
			let WarmRoot { at, root } = self.warm.remove(i);
			let active = self.root.replace(root);
			self.silent = true;
			self.handle(msg);
			self.silent = false;
			let root = self.root.take().expect("warm result keeps its root");
			self.warm.insert(i, WarmRoot { at, root });
			self.root = active;
			return;
		}
		match msg {
			Msg::Req(request) => self.request(request),
			Msg::Listed { session, dir, result, nested } => {
				self.listed(session, dir, result, nested);
			},
			Msg::Nested { session, maps, took } => {
				if let Some(root) = self.root.as_mut().filter(|r| r.session == session) {
					root.nested_run = false;
					for (dir, git, status) in maps {
						if let Some(repo) = root.nested.get_mut(&dir) {
							repo.git = Some(git);
							repo.status = status;
						}
					}
					self.publish_status(None, took);
				}
			},
			Msg::Resolved { dir, root } => {
				self.projects.insert(dir.clone(), root.clone());
				self.emit(Event::Resolved { dir, root });
			},
			Msg::Watch { session, events } => self.watched(session, events),
			Msg::RepoChanged { session } => {
				if self
					.root
					.as_ref()
					.is_some_and(|r| r.session == session && r.repo_watch.is_some())
				{
					self.status_soon(STATUS_DEBOUNCE);
				}
			},
			Msg::Status { session, result, took } => self.status_done(session, result, took),
			Msg::Lend(repo) => self.lend(repo),
			Msg::Supply { repo, result, took } => self.supplied(&repo, result, took),
			Msg::Found { session, found } => {
				if self.root.as_ref().is_some_and(|r| r.session == session) {
					self.emit(Event::Matches {
						generation:         found.generation,
						items:              found.items,
						total:              found.total,
						indexed:            found.indexed,
						done:               found.done,
						ms:                 found.ms,
						exclusions_applied: true,
					});
				}
			},
			Msg::OpDone { session, id, outcome } => {
				if let Some(root) = self.root.as_mut().filter(|r| r.session == session) {
					let now = Instant::now();
					for dir in &outcome.touched {
						if let Some(rel) = rel_of(&root.path, dir)
							&& root.cache.contains_key(&rel)
						{
							root.due.insert(rel, now);
						}
					}
				}
				self.emit(Event::OpDone { id, outcome });
			},
			Msg::Quit => {},
		}
	}

	fn request(&mut self, request: Request) {
		match request {
			Request::Resolve { dir } => {
				if let Some(root) = self.projects.get(&dir).cloned() {
					self.emit(Event::Resolved { dir, root });
				} else {
					self.push(Prio::Visible, JobKind::Resolve(dir));
				}
			},
			Request::Open { root, opts } => self.open(root, opts),
			Request::List { dir, prio } => self.list(dir, prio, true),
			Request::Forget { dir } => {
				if let Some(root) = self.root.as_mut() {
					root.cache.retain(|d, _| !under(d, &dir));
					root.due.retain(|d, _| !under(d, &dir));
					if let Some(watch) = &root.watch
						&& !watch.recursive()
					{
						watch.remove(&join(&root.path, &dir));
					}
					let count = root.nested.len();
					root.nested.retain(|d, _| !under(d, &dir));
					if count != root.nested.len() {
						self.publish_status(None, Duration::ZERO);
					}
				}
			},
			Request::Filter { generation, query, exclude } => self.filter(generation, query, exclude),
			Request::Op { id, change } => {
				let Some(session) = self.root.as_ref().map(|r| r.session) else {
					return;
				};
				self.op(Job {
					prio: Prio::Visible,
					seq:  0,
					kind: JobKind::Op { session, id, change },
				});
			},
			Request::SetOpts(opts) => {
				let reindex =
					opts.hidden != self.opts.hidden || opts.search_ignored != self.opts.search_ignored;
				let relist = opts.metadata && !self.opts.metadata;
				self.opts = opts;
				if let Some(root) = self.root.as_mut() {
					if reindex {
						root.index = None;
					}
					if relist {
						let now = Instant::now();
						for dir in root.cache.keys() {
							root.due.entry(dir.clone()).or_insert(now);
						}
					}
				}
			},
			Request::Shown(on) => self.shown(on),
			// The watcher's report of what the command changed, a moment
			// later, joins this run.
			Request::Refresh => {
				self.refresh_nested(STATUS_DEBOUNCE);
				self.status_soon(STATUS_DEBOUNCE);
			},
			Request::Watch(on) => {
				self.polling = !on;
				if !on {
					for warm in &mut self.warm {
						warm.root.stop_watch();
						warm.root.live = false;
					}
				}
				if let Some(root) = self.root.as_mut() {
					if !on {
						root.stop_watch();
						root.live = false;
					}
					root.polled = Instant::now();
				}
				if on {
					if self.shown {
						self.start_watch();
					}
				} else {
					self.emit(Event::Live(false));
				}
			},
			Request::Close => {
				self.root = None;
				self.warm.clear();
			},
		}
	}

	/// Opens `path` as the root.
	fn open(&mut self, path: PathBuf, opts: Opts) {
		let old_opts = self.opts;
		self.opts = opts;
		let now = Instant::now();
		self.evict_warm(now);
		if let Some(mut old) = self.root.take()
			&& old.error.is_none()
		{
			old.opts = old_opts;
			// Its reader answers only for the shown root.
			old.drop_ask(now);
			self.warm.push(WarmRoot { at: now, root: old });
		}
		if let Some(i) = self.warm.iter().position(|r| r.root.path == path) {
			let mut root = self.warm.remove(i).root;
			if root.opts != opts {
				if root.opts.hidden != opts.hidden || root.opts.search_ignored != opts.search_ignored {
					root.index = None;
				}
				if opts.metadata && !root.opts.metadata {
					for dir in root.cache.keys() {
						root.due.entry(dir.clone()).or_insert(now);
					}
				}
				root.opts = opts;
			}
			root.replay = root.cache.keys().cloned().collect();
			let watched = root.watch.as_ref().is_some_and(|w| w.live());
			let stale = !watched && now >= root.polled + POLL;
			if stale {
				for dir in root.cache.keys() {
					root.due.entry(dir.clone()).or_insert(now);
				}
				root.index_dirty = true;
			}
			let status_stale = root.repo_dirty
				|| root.summary.is_none()
				|| (!watched && root.status_end.is_none_or(|(at, _)| now >= at + POLL));
			if stale || root.repo_dirty {
				let repo = repo_context(&root.path);
				if root.repo.as_ref().map(|r| r.git.root()) != repo.as_ref().map(|r| r.git.root()) {
					// A different checkout needs a new generation: pending reads
					// from the old repository must not populate the replacement.
					drop(root);
					self.open(path, opts);
					return;
				}
				root.repo = repo;
				root.excludes = root.repo.as_ref().and_then(|r| r.git.excludes().ok());
				root.repo_dirty = false;
				root.excludes_generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
				root.index = None;
				for dir in root.cache.keys() {
					root.due.entry(dir.clone()).or_insert(now);
				}
			}
			let repo = root.repo.as_ref().map(|r| r.git.root().to_path_buf());
			let error = root.error.clone();
			let status = root.summary.clone().map(|summary| Event::Status {
				delta: StatusMap::default().diff(root.displayed()),
				summary,
				ms: root
					.status_end
					.map_or_default(|(_, took)| took.as_secs_f32() * 1000.0),
			});
			let needs_status = status_stale && !root.status_run;
			self.root = Some(root);
			self.emit(Event::Opened { root: path, repo, error });
			if let Some(status) = status {
				self.emit(status);
			}
			self.emit(Event::Live(self.root.as_ref().is_some_and(|r| r.live)));
			if self.shown {
				self.start_watch();
			}
			if needs_status {
				self.status_soon(Duration::ZERO);
			}
			self.evict_warm(now);
			return;
		}
		self.evict_warm(now);
		self.sessions += 1;
		let session = self.sessions;
		let error = match std::fs::metadata(&path) {
			Ok(m) if m.is_dir() => None,
			Ok(_) => Some(crate::proto::LIST_NOT_A_FOLDER.to_owned()),
			Err(e) => Some(io_message(&e)),
		};
		let repo = repo_context(&path);
		let excludes = repo.as_ref().and_then(|r| r.git.excludes().ok());
		let quiet = quiet_in(&path, &self.config.quiet);
		let now = Instant::now();
		self.root = Some(Root {
			session,
			path: path.clone(),
			error: error.clone(),
			opts,
			summary: None,
			repo: repo.clone(),
			repo_dirty: false,
			excludes,
			quiet,
			cache: HashMap::default(),
			replay: HashSet::default(),
			reading: HashMap::default(),
			due: HashMap::default(),
			last_read: HashMap::default(),
			watch: None,
			repo_watch: None,
			live: true,
			status: StatusMap::default(),
			nested: HashMap::default(),
			overlay: None,
			nested_due: None,
			nested_run: false,
			status_run: false,
			status_lent: false,
			status_due: None,
			status_first: None,
			status_end: None,
			index: None,
			index_used: now,
			index_dirty: false,
			excludes_generation: self.generation.load(Ordering::Relaxed),
			polled: now,
		});
		self.emit(Event::Opened {
			root:  path,
			repo:  repo.map(|r| r.git.root().to_path_buf()),
			error: error.clone(),
		});
		if error.is_none() {
			if self.polling {
				if let Some(root) = self.root.as_mut() {
					root.live = false;
				}
				self.emit(Event::Live(false));
			} else if self.shown {
				self.start_watch();
			}
			self.status_soon(Duration::ZERO);
		}
	}

	/// Evicts idle roots without waiting for another tab switch.
	fn evict_warm(&mut self, now: Instant) {
		self.warm.retain(|r| now < r.at + HIDDEN_GRACE);
		let excess = self.warm.len().saturating_sub(WARM_ROOTS);
		self.warm.drain(..excess);
	}

	/// Starts the root's watcher.
	fn start_watch(&mut self) {
		let Some(root) = self.root.as_mut() else {
			return;
		};
		if root.watch.is_some() || self.polling {
			return;
		}
		let (tx, session) = (self.tx.clone(), root.session);
		let sink = move |events| {
			let _ = tx.send(Msg::Watch { session, events });
		};
		match watch::tree(&root.path, self.config.latency, sink) {
			Ok(w) => {
				if !w.recursive() {
					for dir in root.cache.keys() {
						w.add(&join(&root.path, dir));
					}
					if w.live() {
						root.watch_repo(&self.tx, &self.config);
					}
				}
				root.watch = Some(w);
				if !root.live {
					root.live = true;
					self.emit(Event::Live(true));
				}
			},
			Err(error) => {
				tracing::warn!(
					root = %root.path.display(),
					error = %error,
					"cannot watch the tree; polling instead"
				);
				if root.live {
					root.live = false;
					self.emit(Event::Live(false));
				}
			},
		}
	}

	/// Reads folder `dir` (`asked`: the front end wants a full listing).
	fn list(&mut self, dir: RelPath, prio: Prio, asked: bool) {
		let Some(root) = self.root.as_mut() else {
			return;
		};
		// Opened asks the front end to refill its kept rows. A live, unchanged
		// recent listing needs only replay, not filesystem I/O.
		let replay = asked && root.replay.remove(&dir);
		if replay
			&& !root.due.contains_key(&dir)
			&& !root.reading.contains_key(&dir)
			&& (root.watch.as_ref().is_some_and(|w| w.live())
				|| root
					.last_read
					.get(&dir)
					.is_some_and(|at| Instant::now() < *at + POLL))
			&& let Some(listing) = root.cache.get(&dir).cloned()
		{
			self.emit(Event::Listed { dir, listing });
			return;
		}
		if let Some(wants) = root.reading.get_mut(&dir) {
			*wants |= asked;
			return;
		}
		root.reading.insert(dir.clone(), asked);
		root.due.remove(&dir);
		let (parent_ignored, link) = entry_facts(&root.cache, &dir);
		// Inside a nested checkout its own rules say what is ignored.
		let repo = root
			.nested
			.iter()
			.filter(|(d, r)| under(&dir, d) && r.git.is_some())
			.max_by_key(|(d, _)| d.len())
			.and_then(|(_, r)| r.git.clone())
			.map(|git| RepoCtx { git, prefix: Vec::new() })
			.or_else(|| root.repo.clone());
		let kind = JobKind::List {
			session: root.session,
			path: join(&root.path, &dir),
			dir,
			parent_ignored,
			link,
			root: root.path.clone(),
			repo,
			excludes: root.excludes_generation,
			metadata: self.opts.metadata,
		};
		self.push(prio, kind);
	}

	/// A folder was read.
	fn listed(
		&mut self,
		session: u64,
		dir: RelPath,
		result: Result<Listing, String>,
		nested: Vec<RelPath>,
	) {
		let Some(root) = self.root.as_mut().filter(|r| r.session == session) else {
			return;
		};
		let asked = root.reading.remove(&dir).unwrap_or(false);
		let now = Instant::now();
		root.last_read.insert(dir.clone(), now);
		// The folder's checkouts are what this read found: new ones read
		// their status now, gone ones leave.
		let before = root.nested.len();
		root
			.nested
			.retain(|d, _| parent(d) != dir.as_slice() || nested.contains(d));
		let dropped = root.nested.len() < before;
		for at in nested {
			if let std::collections::hash_map::Entry::Vacant(slot) = root.nested.entry(at) {
				slot.insert(Nested { git: None, status: StatusMap::default(), dirty: true });
				root.nested_due.get_or_insert(now);
			}
		}
		// Changes seen while it was read wait for the next read, a gap away.
		if let Some(at) = root.due.get_mut(&dir) {
			*at = (*at).max(now + RELIST_GAP);
		}
		match result {
			Ok(listing) => {
				let event = match root.cache.get(&dir) {
					Some(old) if !asked => {
						let (added, removed) = old.diff(&listing);
						(!added.is_empty() || !removed.is_empty()).then(|| Event::Delta {
							dir: dir.clone(),
							added,
							removed,
						})
					},
					_ => Some(Event::Listed { dir: dir.clone(), listing: listing.clone() }),
				};
				if let Some(old) = root.cache.get(&dir) {
					// Folders gone from the listing leave the cache with their
					// subtrees.
					let gone: Vec<RelPath> = old
						.iter()
						.filter(|e| e.kind.is_dir() && listing.find(e.name, true).is_none())
						.map(|e| child_rel(&dir, e.name))
						.collect();
					for g in gone {
						root.cache.retain(|d, _| !under(d, &g));
						root.nested.retain(|d, _| !under(d, &g));
					}
				}
				if !root.cache.contains_key(&dir)
					&& let Some(watch) = &root.watch
					&& !watch.recursive()
				{
					watch.add(&join(&root.path, &dir));
				}
				root.cache.insert(dir, listing);
				if let Some(event) = event {
					self.emit(event);
				}
			},
			Err(error) => {
				root.cache.remove(&dir);
				self.emit(Event::Failed { dir, error });
			},
		}
		if dropped || self.root.as_ref().is_some_and(|r| r.nested.len() < before) {
			self.publish_status(None, Duration::ZERO);
		}
	}

	/// The watcher's batch: listed folders are re-read (rate-limited),
	/// changes to the worktree or `.git` schedule status.
	fn watched(&mut self, session: u64, events: Vec<watch::Event>) {
		tracing::trace!(count = events.len(), "watcher batch");
		let Some(root) = self.root.as_mut().filter(|r| r.session == session) else {
			return;
		};
		let now = Instant::now();
		let mut status = false;
		let mut rules = false;
		let mut rel_buf = Vec::new();
		for event in events {
			let (path, rescan) = match event {
				watch::Event::Dir(p) | watch::Event::File(p) | watch::Event::Removed(p) => (p, false),
				watch::Event::Rescan(p) => (p, true),
			};
			let Some(rel) = rel_of(&root.path, &path) else {
				// The root itself moved or went away: re-read it.
				if root.path.starts_with(&path) {
					root.due.insert(Vec::new(), now);
				}
				continue;
			};
			root.repo_dirty |= rel.is_empty() || rel == b".git" || rescan;
			if rel == b".git" || rel.starts_with(b".git/") {
				status |= watch::git_state_changed(&rel);
				continue;
			}
			if rescan {
				root.refresh_nested(&rel, now + STATUS_DEBOUNCE);
				root.index_dirty = true;
				for dir in root.cache.keys() {
					if under(dir, &rel) {
						root.due.entry(dir.clone()).or_insert(now);
					}
				}
				status = true;
				continue;
			}
			if root.cache.contains_key(&rel) {
				let at = root
					.last_read
					.get(&rel)
					.map_or(now, |t| (*t + RELIST_GAP).max(now));
				root.due.entry(rel.clone()).or_insert(at);
			}
			if root.quiet.iter().any(|q| under(&rel, q)) {
				continue;
			}
			root.refresh_nested(&rel, now + STATUS_DEBOUNCE);
			rules |= touches_gitignore(root.cache.get(&rel));
			if let (Some(ex), Some(repo)) = (root.excludes.as_mut(), root.repo.as_ref()) {
				rel_buf.clear();
				rel_buf.extend_from_slice(&repo.prefix);
				rel_buf.extend_from_slice(&rel);
				status |= rel.is_empty() || !ex.is_ignored(&rel_buf, true);
			}
		}
		if rules && let Some(root) = self.root.as_mut() {
			// A `.gitignore` may have changed: every listed folder's ignored
			// flags are re-read with fresh matchers.
			root.excludes_generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
			root.excludes = root.repo.as_ref().and_then(|r| r.git.excludes().ok());
			for dir in root.cache.keys() {
				root.due.entry(dir.clone()).or_insert(now);
			}
		}
		if status {
			self.status_soon(STATUS_DEBOUNCE);
		}
	}

	/// Schedules a status run `after` from now (never sooner than the
	/// minimum interval after the last one).
	fn status_soon(&mut self, after: Duration) {
		let Some(root) = self.root.as_mut() else {
			return;
		};
		if root.repo.is_none() {
			return;
		}
		let now = Instant::now();
		let mut at = now + after;
		if let Some((end, took)) = root.status_end {
			at = at.max(end + (took * 4).max(Duration::from_secs(1)));
		}
		// Each change pushes the run back (debounce), but never more than
		// 2 s past the first change waiting, so churn can't starve it.
		let first = *root.status_first.get_or_insert(now);
		root.status_due = Some(
			root
				.status_due
				.map_or(at, |due| due.max(at))
				.min(at.max(first + Duration::from_secs(2))),
		);
	}

	/// A status run finished.
	fn status_done(
		&mut self,
		session: u64,
		result: Result<(StatusMap, stencil_vcs::WorktreeSummary), String>,
		took: Duration,
	) {
		let Some(root) = self.root.as_mut().filter(|r| r.session == session) else {
			return;
		};
		root.status_run = false;
		root.status_end = Some((Instant::now(), took));
		if let Ok((map, summary)) = result {
			root.summary = Some(summary);
			self.publish_status(Some(map), took);
		}
	}

	/// Sends what changed in the shown status: `outer` is the root's
	/// repository's new status, `None` when only nested checkouts changed.
	fn publish_status(&mut self, outer: Option<StatusMap>, took: Duration) {
		let Some(root) = self.root.as_mut() else {
			return;
		};
		let old = outer.map(|map| std::mem::replace(&mut root.status, map));
		let overlay = root.compose();
		let before = root
			.overlay
			.as_ref()
			.or(old.as_ref())
			.unwrap_or(&root.status);
		let delta = before.diff(overlay.as_ref().unwrap_or(&root.status));
		root.overlay = overlay;
		if old.is_none() && delta.is_empty() {
			return;
		}
		// Nested checkouts mark rows only; the summary stays the root's
		// repository's (the front end keeps none without one).
		let summary = root.summary.get_or_insert_default().clone();
		self.emit(Event::Status { delta, summary, ms: took.as_secs_f32() * 1000.0 });
	}

	/// Marks every nested checkout changed, its status due `after` now.
	fn refresh_nested(&mut self, after: Duration) {
		if let Some(root) = self.root.as_mut() {
			root.refresh_nested(&[], Instant::now() + after);
		}
	}

	/// Reads the changed nested checkouts' status on `files-git`.
	fn run_nested(&mut self) {
		let Some(root) = self.root.as_mut() else {
			return;
		};
		root.nested_due = None;
		let mut repos = Vec::new();
		for (dir, repo) in &mut root.nested {
			if std::mem::take(&mut repo.dirty) {
				let (path, git) = (join(&root.path, dir), repo.git.clone());
				repos.push(NestedJob { dir: dir.clone(), path, git });
			}
		}
		if !repos.is_empty() {
			root.nested_run = true;
			let session = root.session;
			self.git_job(GitJob::Nested(session, repos));
		}
	}

	/// Starts a status run on `files-git`, or asks the lent repository's
	/// reader for one.
	fn run_status(&mut self) {
		let lent = self.lends();
		let Some(root) = self.root.as_mut() else {
			return;
		};
		let Some(repo) = root.repo.clone() else {
			return;
		};
		let session = root.session;
		root.status_due = None;
		root.status_first = None;
		root.status_run = true;
		if lent {
			root.status_lent = true;
			self.asks.fetch_add(1, Ordering::AcqRel);
			// Wakes the front end, which asks the reader.
			self.dirty = true;
			return;
		}
		self.git_job(GitJob::Root(session, repo));
	}

	/// Sends `job` to `files-git`, starting it first.
	fn git_job(&mut self, job: GitJob) {
		if self.git.is_none() {
			let (tx, rx) = flume::unbounded::<GitJob>();
			let back = self.tx.clone();
			let spawned = Builder::new("files-git", Qos::User).spawn(move || {
				tracing::debug!("git thread started");
				while let Ok(job) = rx.recv() {
					let start = Instant::now();
					let msg = match job {
						GitJob::Root(session, repo) => {
							let result = repo
								.git
								.status()
								.map(|s| (status_map(&s.entries, &repo.prefix), s.summary))
								.map_err(|e| e.to_string());
							Msg::Status { session, result, took: start.elapsed() }
						},
						GitJob::Nested(session, repos) => {
							let maps = repos
								.into_iter()
								.filter_map(|mut job| {
									let status = nested_status(&mut job)?;
									Some((job.dir, job.git?, status))
								})
								.collect();
							Msg::Nested { session, maps, took: start.elapsed() }
						},
					};
					if back.send(msg).is_err() {
						return;
					}
				}
				tracing::debug!("git thread done");
			});
			if let Err(error) = spawned {
				tracing::warn!(error = %error, "cannot spawn the files-git thread");
				return;
			}
			self.git = Some(tx);
		}
		if let Some(git) = &self.git {
			let _ = git.send(job);
		}
	}

	/// Runs an operation on `files-op`.
	fn op(&mut self, job: Job) {
		if self.ops.is_none() {
			let (tx, rx) = flume::unbounded::<Job>();
			let (back, trash) = (self.tx.clone(), self.config.trash.clone());
			let spawned = Builder::new("files-op", Qos::User).spawn(move || {
				tracing::debug!("op thread started");
				while let Ok(job) = rx.recv() {
					let JobKind::Op { session, id, change } = job.kind else {
						continue;
					};
					let outcome = match &change {
						Change::Run(op) => ops::run(op, &trash),
						Change::Revert(record) => ops::revert(record, &trash),
					};
					if back.send(Msg::OpDone { session, id, outcome }).is_err() {
						return;
					}
				}
				tracing::debug!("op thread done");
			});
			if let Err(error) = spawned {
				tracing::error!(error = %error, "cannot spawn the files-op thread");
				return;
			}
			self.ops = Some(tx);
		}
		if let Some(ops) = &self.ops {
			let _ = ops.send(job);
		}
	}

	/// Filters by `query` (building the index on first use).
	fn filter(&mut self, generation: u32, query: String, exclude: Vec<String>) {
		let opts = self.opts;
		let Some(root) = self.root.as_mut() else {
			return;
		};
		root.index_used = Instant::now();
		let stale = root.index.as_ref().is_some_and(|ix| {
			root.index_dirty || ix.built_at().is_some_and(|at| at.elapsed() > INDEX_STALE)
		});
		if query.is_empty() {
			if let Some(ix) = &root.index {
				ix.query(generation, query, exclude);
			}
			return;
		}
		if root.index.is_none() || stale {
			if refuses_index(&root.path) {
				self.emit(Event::Matches {
					generation,
					items: Vec::new(),
					total: 0,
					indexed: 0,
					done: true,
					ms: 0.0,
					exclusions_applied: true,
				});
				return;
			}
			root.index_dirty = false;
			let home = stencil_os::user::home();
			let cap = if home.as_ref() == Some(&root.path) {
				HOME_CAP
			} else {
				INDEX_CAP
			};
			let repo = root.repo.clone();
			let ignore = move || -> Ignore {
				match repo
					.as_ref()
					.and_then(|r| r.git.excludes().ok().map(|e| (e, r.prefix.clone())))
				{
					Some((mut ex, prefix)) => {
						let mut buf = Vec::new();
						Box::new(move |rel: &[u8], is_dir: bool| {
							buf.clear();
							buf.extend_from_slice(&prefix);
							buf.extend_from_slice(rel);
							ex.is_ignored(&buf, is_dir)
						})
					},
					None => Box::new(|_: &[u8], _: bool| false),
				}
			};
			let (tx, session) = (self.tx.clone(), root.session);
			let walk = WalkOpts { hidden: opts.hidden, search_ignored: opts.search_ignored, cap };
			root.index = Some(Indexer::start(root.path.clone(), walk, ignore, move |found| {
				let _ = tx.send(Msg::Found { session, found });
			}));
		}
		if let Some(ix) = &root.index {
			ix.query(generation, query, exclude);
		}
	}

	/// The pane showed or hid.
	fn shown(&mut self, on: bool) {
		if on == self.shown {
			return;
		}
		self.shown = on;
		if on {
			self.hidden_at = None;
			let had_watch = self
				.root
				.as_ref()
				.is_some_and(|r| r.watch.as_ref().is_some_and(|w| w.live()));
			self.start_watch();
			let now = Instant::now();
			if !had_watch
				&& let Some(root) = self.root.as_mut()
				&& now >= root.polled + POLL
			{
				for dir in root.cache.keys() {
					root.due.insert(dir.clone(), now);
				}
			}
			if !had_watch
				&& self.root.as_ref().is_some_and(|r| {
					!r.status_run
						&& (r.summary.is_none() || r.status_end.is_none_or(|(at, _)| now >= at + POLL))
				}) {
				self.status_soon(Duration::ZERO);
			}
		} else {
			self.hidden_at = Some(Instant::now());
		}
	}

	/// The next timer.
	fn next_deadline(&self) -> Option<Instant> {
		let expiry = self.warm.iter().map(|r| r.at + HIDDEN_GRACE).min();
		let Some(root) = self.root.as_ref() else {
			return expiry;
		};
		let mut next = if self.shown {
			root
				.due
				.iter()
				.filter(|(d, _)| !root.reading.contains_key(*d))
				.map(|(_, at)| *at)
				.min()
		} else {
			None
		};
		let mut take = |at: Option<Instant>| {
			if let Some(at) = at {
				next = Some(next.map_or(at, |n| n.min(at)));
			}
		};
		take(expiry);
		if self.shown && !root.status_run {
			take(root.status_due);
		}
		if self.shown && !root.nested_run {
			take(root.nested_due);
		}
		take(
			self
				.hidden_at
				.map(|at| at + HIDDEN_GRACE)
				.filter(|_| root.watch.is_some()),
		);
		if self.shown && ((!root.live && !root.cache.is_empty()) || root.poll_status()) {
			take(Some(root.polled + POLL));
		}
		take(root.index.as_ref().map(|_| root.index_used + INDEX_DROP));
		next
	}

	/// Fires due timers.
	fn timers(&mut self) {
		let now = Instant::now();
		self.evict_warm(now);
		if let (Some(at), Some(root)) = (self.hidden_at, self.root.as_mut())
			&& now >= at + HIDDEN_GRACE
		{
			root.stop_watch();
			root.status_due = None;
		}
		let Some(root) = self.root.as_mut() else {
			return;
		};
		if root.watch.as_ref().is_some_and(|w| !w.live()) && root.live {
			root.live = false;
			self.emit(Event::Live(false));
		}
		let Some(root) = self.root.as_mut() else {
			return;
		};
		let poll = self.shown && (!root.live || root.poll_status()) && now >= root.polled + POLL;
		if poll {
			root.polled = now;
			if !root.live {
				for dir in root.cache.keys() {
					root.due.entry(dir.clone()).or_insert(now);
				}
			}
		}
		if root.index.is_some() && now >= root.index_used + INDEX_DROP {
			root.index = None;
		}
		if !self.shown {
			return;
		}
		// A folder being read stays due: what changed after the read began
		// may be missing from it.
		let due: Vec<RelPath> = root
			.due
			.iter()
			.filter(|(d, at)| **at <= now && !root.reading.contains_key(*d))
			.map(|(d, _)| d.clone())
			.collect();
		if poll {
			if !root.live {
				self.refresh_nested(Duration::ZERO);
			}
			self.status_soon(Duration::ZERO);
		}
		for dir in due {
			let known = self
				.root
				.as_ref()
				.is_some_and(|r| r.cache.contains_key(&dir) || dir.is_empty());
			if let Some(root) = self.root.as_mut() {
				root.due.remove(&dir);
			}
			if known {
				self.list(dir, Prio::Visible, false);
			}
		}
		let Some(root) = self.root.as_ref() else {
			return;
		};
		if self.shown && !root.status_run && root.status_due.is_some_and(|at| at <= now) {
			self.run_status();
		}
		if self
			.root
			.as_ref()
			.is_some_and(|r| !r.nested_run && r.nested_due.is_some_and(|at| at <= now))
		{
			self.run_nested();
		}
	}
}

/// Whether `dir` is `top` or inside it.
fn under(dir: &[u8], top: &[u8]) -> bool {
	top.is_empty() || dir == top || (dir.starts_with(top) && dir.get(top.len()) == Some(&b'/'))
}

/// The folders of `quiet` strictly inside `root`, relative to it. Both sides
/// are resolved on disk so different spellings (`/var` and `/private/var`, a
/// `\\?\` prefix, letter case) still meet; a folder not made yet resolves
/// through its parent.
fn quiet_in(root: &Path, quiet: &[PathBuf]) -> Vec<RelPath> {
	if quiet.is_empty() {
		return Vec::new();
	}
	let Ok(root) = std::fs::canonicalize(root) else {
		return Vec::new();
	};
	let resolve = |path: &Path| {
		std::fs::canonicalize(path).ok().or_else(|| {
			let parent = std::fs::canonicalize(path.parent()?).ok()?;
			Some(parent.join(path.file_name()?))
		})
	};
	quiet
		.iter()
		.filter_map(|q| rel_of(&root, &resolve(q)?))
		.filter(|rel| !rel.is_empty())
		.collect()
}

/// `dir/name`.
fn child_rel(dir: &[u8], name: &[u8]) -> RelPath {
	let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
	out.extend_from_slice(dir);
	if !dir.is_empty() {
		out.push(b'/');
	}
	out.extend_from_slice(name);
	out
}

/// Whether folder `dir` is ignored and whether it is a symlink, from its
/// parent's cached listing.
fn entry_facts(cache: &HashMap<RelPath, Listing>, dir: &[u8]) -> (bool, bool) {
	if dir.is_empty() {
		return (false, false);
	}
	let name = dir.rsplit(|&c| c == b'/').next().unwrap_or(dir);
	cache
		.get(parent(dir))
		.and_then(|l| l.find(name, true).map(|i| l.get(i)))
		.map_or_default(|e| (e.flags.has(Flags::IGNORED), e.kind == Kind::SymlinkDir))
}

/// Whether a changed folder holds a `.gitignore` (its rules may have
/// changed).
fn touches_gitignore(listing: Option<&Listing>) -> bool {
	listing.is_some_and(|l| l.find(b".gitignore", false).is_some())
}

/// Folders too broad to index.
fn refuses_index(root: &Path) -> bool {
	root.parent().is_none()
}

/// Repository-relative status entries as a map relative to the root
/// (entries outside it dropped).
fn status_map(entries: &[stencil_vcs::PathStatus], prefix: &[u8]) -> StatusMap {
	StatusMap::build(entries.iter().filter_map(|e| {
		let rel = e.path.strip_prefix(prefix)?;
		let status = match e.status {
			FileStatus::Clean => Status::Clean,
			FileStatus::Untracked => Status::Untracked,
			FileStatus::Staged => Status::Staged,
			FileStatus::Modified => Status::Modified,
			FileStatus::Conflicted => Status::Conflicted,
		};
		Some((rel, status, e.dir))
	}))
}

#[cfg(test)]
mod tests {
	use std::process::Command;

	use super::*;

	fn state() -> (Main, flume::Receiver<Event>) {
		let (tx, _) = flume::unbounded();
		let (out, rx) = flume::unbounded();
		(Main::new(Config::default(), tx, out, Wake::Noop), rx)
	}

	#[test]
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	fn rapid_root_switch_reuses_watch_listings_and_status() {
		let a = tempfile::tempdir().unwrap();
		let b = tempfile::tempdir().unwrap();
		let a_path = std::fs::canonicalize(a.path()).unwrap();
		let b_path = std::fs::canonicalize(b.path()).unwrap();
		assert!(
			Command::new("git")
				.current_dir(&a_path)
				.args(["init", "-q"])
				.status()
				.unwrap()
				.success()
		);
		let (mut main, events) = state();
		main.open(a_path.clone(), Opts::default());
		let session = main.root.as_ref().unwrap().session;
		assert!(main.root.as_ref().unwrap().watch.is_some());
		let mut listing = Listing::default();
		listing.push(b"kept.txt", Kind::File, Flags::default());
		main.listed(session, Vec::new(), Ok(listing.clone()), Vec::new());
		let summary =
			stencil_vcs::WorktreeSummary { branch: Some(String::from("main")), ..Default::default() };
		main.status_done(session, Ok((StatusMap::default(), summary.clone())), Duration::ZERO);
		main.root.as_mut().unwrap().status_due = None;
		main.root.as_mut().unwrap().status_end =
			Some((Instant::now().checked_sub(POLL * 2).unwrap(), Duration::ZERO));
		main
			.root
			.as_mut()
			.unwrap()
			.last_read
			.insert(Vec::new(), Instant::now().checked_sub(POLL * 2).unwrap());
		main.open(b_path.clone(), Opts::default());
		while events.try_recv().is_ok() {}
		main.open(a_path.clone(), Opts::default());
		let root = main.root.as_ref().unwrap();
		assert_eq!(root.session, session, "a warm root must not reopen");
		assert!(root.watch.is_some());
		assert!(root.status_due.is_none(), "unchanged reactivation must not run status");
		main.list(Vec::new(), Prio::Visible, true);
		assert!(main.queue.jobs.lock().is_empty(), "cached replay must not list on disk");
		main.shown(false);
		main.shown(true);
		assert!(
			main.root.as_ref().unwrap().status_due.is_none(),
			"a live watcher stays fresh while hidden"
		);
		let heard: Vec<_> = events.try_iter().collect();
		assert!(
			heard
				.iter()
				.any(|e| matches!(e, Event::Status { summary: s, .. } if *s == summary))
		);
		assert!(
			heard
				.iter()
				.any(|e| matches!(e, Event::Listed { listing: l, .. } if *l == listing))
		);

		// A first status still running follows its retained root; returning
		// must not enqueue a second initial status.
		main.root.as_mut().unwrap().summary = None;
		main.root.as_mut().unwrap().status_end = None;
		main.root.as_mut().unwrap().status_run = true;
		main.open(b_path.clone(), Opts::default());
		main.open(a_path.clone(), Opts::default());
		assert!(main.root.as_ref().unwrap().status_due.is_none());
		main.status_done(session, Ok((StatusMap::default(), summary)), Duration::ZERO);

		main.open(b_path, Opts::default());
		while events.try_recv().is_ok() {}
		main.handle(Msg::Watch { session, events: vec![watch::Event::Dir(a_path.clone())] });
		main.timers();
		assert!(main.queue.jobs.lock().is_empty(), "inactive roots must not list");
		assert!(main.git.is_none(), "inactive roots must not run git status");
		assert!(
			matches!(events.try_recv(), Err(flume::TryRecvError::Empty)),
			"inactive roots must not publish data"
		);
		main.open(a_path, Opts::default());
		let root = main.root.as_ref().unwrap();
		assert_eq!(root.session, session);
		assert!(root.due.contains_key(&Vec::new()), "hidden changes must survive reactivation");
		assert!(root.status_due.is_some(), "hidden changes must refresh status");
		main.stop();
	}

	#[test]
	fn checkout_creation_while_inactive_is_detected_on_return() {
		let a = tempfile::tempdir().unwrap();
		let b = tempfile::tempdir().unwrap();
		let a_path = std::fs::canonicalize(a.path()).unwrap();
		let (mut main, _) = state();
		main.open(a_path.clone(), Opts::default());
		let session = main.root.as_ref().unwrap().session;
		assert!(main.root.as_ref().unwrap().repo.is_none());
		main.open(b.path().to_path_buf(), Opts::default());
		assert!(
			Command::new("git")
				.current_dir(&a_path)
				.args(["init", "-q"])
				.status()
				.unwrap()
				.success()
		);
		main.handle(Msg::Watch { session, events: vec![watch::Event::Dir(a_path.clone())] });
		main.open(a_path, Opts::default());
		let root = main.root.as_ref().unwrap();
		assert_ne!(root.session, session, "a new checkout must reject old in-flight results");
		assert!(root.repo.is_some());
		assert!(root.status_due.is_some());
		main.stop();
	}

	#[test]
	fn a_lent_repository_answers_status_runs_until_the_lend_ends() {
		use stencil_vcs::{PathStatus, WorktreeStatus, WorktreeSummary};

		let a = tempfile::tempdir().unwrap();
		let b = tempfile::tempdir().unwrap();
		let a_path = std::fs::canonicalize(a.path()).unwrap();
		assert!(
			Command::new("git")
				.current_dir(&a_path)
				.args(["init", "-q"])
				.status()
				.unwrap()
				.success()
		);
		let (mut main, events) = state();
		main.open(a_path.clone(), Opts::default());
		main.lend(Some(a_path.clone()));
		main.run_status();
		assert!(main.git.is_none(), "a lent run starts no git");
		assert_eq!(main.asks.load(Ordering::Acquire), 1);
		// The reader's read becomes the tree's status.
		let read = WorktreeStatus {
			summary: WorktreeSummary { modified: 1, ..WorktreeSummary::default() },
			entries: vec![PathStatus {
				path:   b"src/a.rs".to_vec(),
				status: FileStatus::Modified,
				dir:    false,
			}],
		};
		main.supplied(&a_path, Ok(read), Duration::from_millis(5));
		let root = main.root.as_ref().unwrap();
		assert!(!root.status_run, "the supply answered the ask");
		assert_eq!(root.status.aggregate(b"src"), Status::Modified);
		assert!(events.try_iter().any(
			|e| matches!(e, Event::Status { summary, delta, .. } if summary.modified == 1 && !delta.is_empty())
		));
		// An ask still out when the root goes warm runs git on its return.
		main.run_status();
		main.open(b.path().to_path_buf(), Opts::default());
		main.open(a_path.clone(), Opts::default());
		let root = main.root.as_ref().unwrap();
		assert!(!root.status_run && root.status_due.is_some(), "the dropped ask runs again");
		// An ask still out when the lend ends runs git at once.
		main.run_status();
		assert_eq!(main.asks.load(Ordering::Acquire), 3);
		main.lend(None);
		let root = main.root.as_ref().unwrap();
		assert!(!root.status_run && root.status_due.is_some());
		main.supplied(&a_path, Ok(WorktreeStatus::default()), Duration::ZERO);
		assert_eq!(
			main.root.as_ref().unwrap().status.aggregate(b"src"),
			Status::Modified,
			"a supply after the lend is ignored"
		);
		main.run_status();
		assert!(main.git.is_some(), "taken back, git runs");
		main.stop();
	}

	#[test]
	fn warm_roots_expire_are_bounded_and_close_releases_them() {
		let dirs: Vec<_> = (0..WARM_ROOTS + 3)
			.map(|_| tempfile::tempdir().unwrap())
			.collect();
		let (mut main, _) = state();
		for dir in &dirs {
			main.open(dir.path().to_path_buf(), Opts::default());
		}
		assert_eq!(main.warm.len(), WARM_ROOTS);
		assert!(!main.warm.iter().any(|r| r.root.path == dirs[0].path()));
		let active = main.root.as_ref().unwrap().session;
		main.evict_warm(Instant::now() + HIDDEN_GRACE);
		assert!(main.warm.is_empty());
		assert_eq!(main.root.as_ref().unwrap().session, active);
		main.open(dirs[0].path().to_path_buf(), Opts::default());
		assert!(main.root.as_ref().unwrap().session > active, "expired roots must open afresh");
		main.request(Request::Close);
		assert!(main.root.is_none());
		assert!(main.warm.is_empty());
		main.stop();
	}

	#[test]
	fn hidden_pane_does_not_relist_pending_changes() {
		let dir = tempfile::tempdir().unwrap();
		let (mut main, _) = state();
		main.open(dir.path().to_path_buf(), Opts::default());
		main
			.root
			.as_mut()
			.unwrap()
			.due
			.insert(Vec::new(), Instant::now());
		main.shown(false);
		main.timers();
		assert!(main.queue.jobs.lock().is_empty());
		assert!(main.root.as_ref().unwrap().due.contains_key(&Vec::new()));
		main.hidden_at = Some(Instant::now().checked_sub(HIDDEN_GRACE).unwrap());
		main.timers();
		assert!(main.root.as_ref().unwrap().watch.is_none());
		main.stop();
	}

	/// Waits up to 5 s for an event `want` accepts.
	fn wait_for(
		w: &Worker,
		woke: &flume::Receiver<()>,
		mut want: impl FnMut(&Event) -> bool,
	) -> Event {
		let end = Instant::now() + Duration::from_secs(5);
		loop {
			while let Some(ev) = w.try_recv() {
				if want(&ev) {
					return ev;
				}
			}
			assert!(Instant::now() < end, "timed out");
			let _ = woke.recv_timeout(Duration::from_millis(50));
		}
	}

	#[test]
	fn nested_checkouts_mark_their_changes_in_a_folder_outside_git() {
		let temp = tempfile::tempdir().unwrap();
		let root = std::fs::canonicalize(temp.path()).unwrap();
		let child = root.join("child");
		assert!(
			Command::new("git")
				.args(["init", "-q"])
				.arg(&child)
				.status()
				.unwrap()
				.success()
		);
		std::fs::write(child.join("new.txt"), "new").unwrap();
		std::fs::create_dir(root.join("plain")).unwrap();
		let (tx, woke) = flume::unbounded();
		let w = Worker::start(Config::default(), Wake::Channel(tx)).unwrap();
		w.send(Request::Open { root, opts: Opts::default() });
		// Listing the root finds the checkout among its folders; it shows
		// its changes while still folded.
		w.send(Request::List { dir: Vec::new(), prio: Prio::Visible });
		let Event::Status { delta, summary, .. } =
			wait_for(&w, &woke, |e| matches!(e, Event::Status { .. }))
		else {
			unreachable!()
		};
		let mut map = StatusMap::default();
		map.apply(&delta);
		assert_eq!(map.own(b"child/new.txt"), Status::Untracked);
		assert_eq!(map.aggregate(b"child"), Status::Untracked);
		assert_eq!(map.own(b"new.txt"), Status::Clean);
		assert_eq!(summary.untracked, 0);
		std::fs::remove_file(child.join("new.txt")).unwrap();
		w.send(Request::Refresh);
		let Event::Status { delta, .. } = wait_for(&w, &woke, |e| matches!(e, Event::Status { .. }))
		else {
			unreachable!()
		};
		map.apply(&delta);
		assert!(map.is_empty());
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn an_external_git_directory_polls_marks_without_relisting() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path().join("tree");
		assert!(
			Command::new("git")
				.args(["init", "-q", "--separate-git-dir"])
				.arg(dir.path().join("git"))
				.arg(&root)
				.status()
				.unwrap()
				.success()
		);
		let (mut main, _) = state();
		main.open(root.clone(), Opts::default());
		main.lend(Some(root));
		let tree = main.root.as_mut().unwrap();
		tree.status_due = None;
		tree.cache.insert(Vec::new(), Listing::default());
		tree.polled = Instant::now().checked_sub(POLL).unwrap();
		// The poll schedules a status run for the next turn of the loop.
		assert!(main.next_deadline().is_some_and(|at| at <= Instant::now()));
		main.timers();
		main.timers();
		assert_eq!(main.asks.load(Ordering::Acquire), 1);
		assert!(main.root.as_ref().unwrap().reading.is_empty());
		main.stop();
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn external_edits_staging_and_commits_update_a_collapsed_tree() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let git = |args: &[&str]| {
			let result = Command::new("git")
				.current_dir(root)
				.args(["-c", "user.name=test", "-c", "user.email=test@example.org"])
				.args(args)
				.output()
				.unwrap();
			assert!(result.status.success(), "git {args:?}: {result:?}");
		};
		git(&["init", "-q"]);
		std::fs::create_dir_all(root.join("dir/sub")).unwrap();
		std::fs::write(root.join("dir/sub/deep.txt"), "deep").unwrap();
		std::fs::write(root.join("top.txt"), "top").unwrap();
		git(&["add", "."]);
		git(&["commit", "-qm", "first"]);

		let (tx, woke) = flume::unbounded();
		let worker = Worker::start(Config::default(), Wake::Channel(tx)).unwrap();
		worker.send(Request::Open { root: root.to_owned(), opts: Opts::default() });
		worker.send(Request::List { dir: Vec::new(), prio: Prio::Visible });
		let mut marks = StatusMap::default();
		let mut wait_marks = |folder, top| {
			wait_for(&worker, &woke, |event| {
				let Event::Status { delta, .. } = event else {
					return false;
				};
				marks.apply(delta);
				marks.aggregate(b"dir") == folder && marks.own(b"top.txt") == top
			});
		};
		wait_marks(Status::Clean, Status::Clean);
		std::fs::write(root.join("dir/sub/deep.txt"), "deep edit").unwrap();
		wait_marks(Status::Modified, Status::Clean);
		std::fs::write(root.join("top.txt"), "top edit").unwrap();
		wait_marks(Status::Modified, Status::Modified);
		git(&["add", "top.txt"]);
		wait_marks(Status::Modified, Status::Staged);
		git(&["commit", "-qam", "second"]);
		wait_marks(Status::Clean, Status::Clean);
	}

	#[test]
	fn lists_watches_deltas_status_and_operations() {
		let dir = tempfile::tempdir().unwrap();
		let root = std::fs::canonicalize(dir.path()).unwrap();
		let git = |args: &[&str]| {
			assert!(
				Command::new("git")
					.current_dir(&root)
					.args(args)
					.output()
					.unwrap()
					.status
					.success()
			);
		};
		git(&["init", "-q"]);
		std::fs::create_dir(root.join("src")).unwrap();
		std::fs::write(root.join("src/a.rs"), "a").unwrap();
		std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
		std::fs::create_dir(root.join("target")).unwrap();
		let (tx, woke) = flume::unbounded();
		let config = Config { trash: Trash::Sandbox(root.clone()), ..Config::default() };
		let w = Worker::start(config, Wake::Channel(tx)).unwrap();
		w.send(Request::Open { root: root.clone(), opts: Opts::default() });
		let opened = wait_for(&w, &woke, |e| matches!(e, Event::Opened { .. }));
		assert!(matches!(opened, Event::Opened { error: None, repo: Some(_), .. }));
		w.send(Request::List { dir: Vec::new(), prio: Prio::Visible });
		let Event::Listed { listing, .. } =
			wait_for(&w, &woke, |e| matches!(e, Event::Listed { .. }))
		else {
			unreachable!()
		};
		let target = listing.get(listing.find(b"target", true).unwrap());
		assert!(target.flags.has(Flags::IGNORED));
		let Event::Status { delta, .. } = wait_for(&w, &woke, |e| matches!(e, Event::Status { .. }))
		else {
			unreachable!()
		};
		assert!(
			delta
				.changed
				.iter()
				.any(|(p, s)| p == b"src" && *s == Status::Untracked)
				|| delta.dirs.iter().any(|(p, _)| p == b"src")
		);
		// A new file arrives as a delta through the watcher.
		std::fs::write(root.join("new.txt"), "").unwrap();
		let Event::Delta { added, .. } = wait_for(&w, &woke, |e| matches!(e, Event::Delta { .. }))
		else {
			unreachable!()
		};
		assert!(added.find(b"new.txt", false).is_some());
		// An operation, then the folder it touched re-listed.
		w.send(Request::Op {
			id:     9,
			change: Change::Run(ops::Op::Trash { items: vec![root.join("new.txt")] }),
		});
		let Event::OpDone { id, outcome } =
			wait_for(&w, &woke, |e| matches!(e, Event::OpDone { .. }))
		else {
			unreachable!()
		};
		assert_eq!(id, 9);
		assert!(matches!(outcome.record, Some(ops::UndoRecord::Trashed { .. })));
		let Event::Delta { removed, .. } = wait_for(&w, &woke, |e| matches!(e, Event::Delta { .. }))
		else {
			unreachable!()
		};
		assert_eq!(removed, vec![(b"new.txt".to_vec(), false)]);
		// Filter.
		w.send(Request::Filter {
			generation: 1,
			query:      String::from("ars"),
			exclude:    Vec::new(),
		});
		let Event::Matches { items, exclusions_applied, .. } =
			wait_for(&w, &woke, |e| matches!(e, Event::Matches { done: true, generation: 1, .. }))
		else {
			unreachable!()
		};
		assert_eq!(items.first().map(|m| m.path.as_slice()), Some(&b"src/a.rs"[..]));
		assert!(exclusions_applied);

		w.send(Request::Filter {
			generation: 2,
			query:      String::from("ars"),
			exclude:    vec!["src/".into()],
		});
		let Event::Matches { items, total, exclusions_applied, .. } =
			wait_for(&w, &woke, |e| matches!(e, Event::Matches { done: true, generation: 2, .. }))
		else {
			unreachable!()
		};
		assert!(exclusions_applied);
		assert!(items.is_empty());
		assert_eq!(total, 0);
	}

	#[test]
	fn changes_in_a_quiet_folder_refresh_it_without_a_status_run() {
		let dir = tempfile::tempdir().unwrap();
		let root = std::fs::canonicalize(dir.path()).unwrap();
		let init = Command::new("git")
			.current_dir(&root)
			.args(["init", "-q"])
			.output()
			.unwrap();
		assert!(init.status.success());
		std::fs::create_dir(root.join("logs")).unwrap();
		// Spelled as given (`/var/…` on macOS, not the root's `/private/var/…`);
		// the root itself and its parent are quiet too, which silences nothing.
		let config = Config {
			quiet: vec![
				dir.path().join("logs"),
				dir.path().to_path_buf(),
				dir.path().parent().unwrap().to_path_buf(),
			],
			..Config::default()
		};
		let (tx, _) = flume::unbounded();
		let (out, _events) = flume::unbounded();
		let mut main = Main::new(config, tx, out, Wake::Noop);
		main.open(root.clone(), Opts::default());
		let session = main.root.as_ref().unwrap().session;
		main.listed(session, b"logs".to_vec(), Ok(Listing::default()), Vec::new());
		// The opening run is not what this is about.
		main.root.as_mut().unwrap().status_due = None;
		main.root.as_mut().unwrap().status_first = None;
		// A write in `logs`, then one in the worktree, as the tree watch
		// reports them.
		let logs = root.join("logs");
		main.handle(Msg::Watch { session, events: vec![watch::Event::Dir(logs)] });
		let quiet = main.root.as_ref().unwrap();
		assert!(quiet.status_due.is_none(), "a quiet write ran status");
		assert!(quiet.due.contains_key(&b"logs"[..]), "the listed quiet folder was not re-read");
		main.handle(Msg::Watch { session, events: vec![watch::Event::Dir(root)] });
		assert!(main.root.as_ref().unwrap().status_due.is_some(), "a worktree write ran no status");
		main.stop();
	}
}
