//! The [`Engine`]: computes the shown segments of every pane on a pool of
//! worker threads, each segment on its own cadence ([`Watch`]), and hands
//! out the panes' values whenever they change.
//!
//! - **Triggers.** A pane's first state computes everything it shows; then a
//!   segment is recomputed when the directory changes (if it depends on it),
//!   one of its environment variables (or `PATH`, `HOME`, the uid) changes, at
//!   a new prompt (`Watch::prompt`), when one of its files changes (the
//!   `Watch::files` it found and every file it read: watched while idle, their
//!   state checked again at each prompt), and on its timer (`Watch::every`,
//!   armed only while shown).
//! - **Coalescing.** A computation is a job keyed by its inputs (segment,
//!   directory when it depends on it, its environment, `PATH`, `HOME`, uid):
//!   triggers for a queued job join it, triggers for a running one rerun it
//!   once afterwards, and panes with identical inputs share it.
//! - **Staleness.** A result is applied to a pane only while the pane's inputs
//!   still match the job's (no git of the previous directory after a `cd`).
//!   After a directory change the pane's published values keep the old
//!   directory until every directory-dependent segment has its new value (or a
//!   short settle time passes), so the bar changes once.
//! - **Publishing.** [`Engine::drain`] hands out only panes whose values differ
//!   from what it handed out last; `wake` is called when it has some.

use std::{
	collections::{BinaryHeap, HashMap, HashSet},
	panic::{AssertUnwindSafe, catch_unwind},
	path::{Path, PathBuf},
	sync::{Arc, Weak},
	time::{Duration, Instant, SystemTime},
};

use flume::RecvTimeoutError;
use parking_lot::Mutex;
use stencil_term::{ShellState, Values};
use stencil_thread::{Builder, Qos, Wake};

use crate::{
	Cx, Host, Out, Segment, Watch,
	cx::{Caches, Deps, Stamp},
	segments,
};

/// Worker threads, dedicated rather than the shared pool's: segments block on
/// files and programs, so a few slow ones must not hold up the rest.
const WORKERS: usize = 8;

/// How long a pane's values may keep the previous directory while its
/// directory-dependent segments compute.
const SETTLE: Duration = Duration::from_millis(150);

/// File changes recompute a segment at most this often (the first at once).
const THROTTLE: Duration = Duration::from_secs(2);

/// A slow segment rests longer: file changes recompute it at most once per
/// this many times its last computation took, so `git status` taking seconds
/// in a huge work tree that something keeps touching holds a core a fifth of
/// the time instead of all of it.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const SLOW_REST: u32 = 5;

/// How long file events gather before they are handed over.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const WATCH_LATENCY: Duration = Duration::from_millis(50);

/// Drives the segments for every pane.
pub struct Engine {
	/// The only lasting strong reference: the engine's threads hold it weakly,
	/// so dropping the engine drops the job and timer senders and the threads
	/// end (leaving queued jobs and timers).
	shared: Arc<Shared>,
}

/// What the engine's threads share.
struct Shared {
	/// The segments the engine knows; indexes name them.
	catalog:  Vec<&'static dyn Segment>,
	/// Each segment's [`Segment::watch`].
	watches:  Vec<Watch>,
	/// Segment index by name.
	by_name:  HashMap<&'static str, usize>,
	host:     Host,
	caches:   Caches,
	state:    Mutex<State>,
	/// Jobs to run, by key (the job itself is in [`State::jobs`]).
	jobs:     flume::Sender<Key>,
	/// Timers to arm.
	timers:   flume::Sender<(Instant, Timer)>,
	wake:     Wake,
	settle:   Duration,
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	throttle: Duration,
	/// The OS watch of segments' files (none where the platform has none).
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	files:    Option<stencil_os::watch::FileWatch>,
}

/// The engine's bookkeeping, under one lock held only for bookkeeping (never
/// for I/O).
#[derive(Default)]
struct State {
	panes:    HashMap<u64, Pane>,
	jobs:     HashMap<Key, Job>,
	/// Which pane's segments watch each file.
	watchers: HashMap<PathBuf, HashSet<(u64, usize)>>,
	/// `wake` was called and `drain` has not run since.
	woken:    bool,
	/// Timer generations hand out from here.
	next_gen: u64,
}

/// A computation's inputs; equal keys share one computation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
	seg: usize,
	/// The directory, for segments that depend on it.
	cwd: Option<PathBuf>,
	/// The segment's environment variables, then `PATH` and `HOME`.
	env: Vec<Option<String>>,
	uid: Option<u32>,
}

/// One queued or running computation.
struct Job {
	seg:         usize,
	cwd:         PathBuf,
	state:       Arc<ShellState>,
	/// The panes waiting for it.
	subscribers: Vec<u64>,
	running:     bool,
	/// Triggered again while running: run once more afterwards.
	rerun:       bool,
	/// Compute only when the files differ from this basis (a prompt-time
	/// check); `None` computes unconditionally.
	check:       Option<Arc<Basis>>,
}

/// The files a value was computed from, with their state then.
#[derive(Debug, PartialEq, Eq)]
struct Basis {
	/// Each of `Watch::files`: where it was found, or `None`.
	files: Vec<Option<(PathBuf, Stamp)>>,
	/// What the computation read.
	deps:  Deps,
}

impl Basis {
	/// Every path worth watching.
	fn paths(&self) -> impl Iterator<Item = &Path> {
		self
			.files
			.iter()
			.flatten()
			.map(|(p, _)| p.as_path())
			.chain(self.deps.iter().map(|(p, _)| p.as_path()))
	}
}

/// What a worker made of a job.
enum Done {
	/// The basis still holds: the value stands.
	Unchanged,
	/// The value, its basis and how long computing it took.
	Computed(Box<Out>, Arc<Basis>, Duration),
}

/// One pane.
struct Pane {
	/// The segments it shows, in layout order.
	shown:         Vec<usize>,
	/// Whether periodic (`Watch::every`) timers should run for this pane
	/// (paused when no window shows the pane or while a command is running).
	timers_active: bool,
	/// Optional override for the `time` segment's periodic cadence (e.g. 60 s
	/// when the prompt clock hides seconds, `None` to use the segment's
	/// default 1 s).
	time_every:    Option<Duration>,
	cwd:           Option<PathBuf>,
	state:         Arc<ShellState>,
	/// Every value as computed.
	work:          Values,
	/// What `drain` hands out: `work`, except while directory-dependent
	/// values for a new directory are still settling.
	public:        Arc<Values>,
	/// What `drain` handed out last.
	drained:       Option<Arc<Values>>,
	dirty:         bool,
	hold:          Option<Hold>,
	/// Per-segment state, indexed by catalog position.
	segs:          Vec<Option<SegState>>,
}

/// Directory-dependent values settling after a directory change.
struct Hold {
	/// Segments still computing for the new directory.
	pending: HashSet<usize>,
	epoch:   u64,
}

/// Maximum sleep between wall-clock checks for slow `time` clocks (e.g. 60 s
/// minute-only clocks): keeps suspend/wall-clock drift bounded to <= 5 s while
/// only recomputing the segment when the wall-clock bucket actually advances.
const MAX_CLOCK_SLEEP: Duration = Duration::from_secs(5);

/// One shown segment of a pane.
#[derive(Default)]
struct SegState {
	/// Its value in `Pane::work`.
	last:        Option<Out>,
	basis:       Option<Arc<Basis>>,
	/// The files watched for it.
	watched:     Vec<PathBuf>,
	/// Its `every` timer's generation (0: none).
	timer:       u64,
	/// Monotonic instant when this segment was last computed (used so quick
	/// pause/resume cycles arm for the remaining cadence instead of
	/// recomputing slow periodic segments such as `gcloud` on every prompt).
	last_at:     Option<Instant>,
	/// Wall-clock bucket (`unix_ms / every_ms`) of the last `time` compute, so
	/// bounded wakeups skip redundant computes when the minute has not moved.
	last_bucket: Option<u64>,
	/// When a file change last recomputed it.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	file_at:     Option<Instant>,
	/// How long its last computation took.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	took:        Duration,
	/// A throttled file change waits for this timer generation (0: none).
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	throttled:   u64,
}

/// A timer.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Timer {
	/// A segment's `Watch::every`.
	Every { pane: u64, seg: usize, epoch: u64 },
	/// The settle time of a directory change ends.
	Release { pane: u64, epoch: u64 },
	/// A throttled file change is due.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	Throttled { pane: u64, seg: usize, epoch: u64 },
}

impl Engine {
	/// An engine computing the catalog's segments; `wake` is called (from a
	/// worker) whenever [`Engine::drain`] has something.
	pub fn new(wake: Wake) -> Self {
		Self::with_catalog(segments::catalog().to_vec(), wake, SETTLE, THROTTLE)
	}

	/// An engine computing `catalog`.
	pub(crate) fn with_catalog(
		catalog: Vec<&'static dyn Segment>,
		wake: Wake,
		settle: Duration,
		#[cfg_attr(
			not(any(target_os = "macos", target_os = "linux", windows)),
			expect(unused_variables, reason = "file changes are throttled only where watched")
		)]
		throttle: Duration,
	) -> Self {
		let watches: Vec<Watch> = catalog.iter().map(|s| s.watch()).collect();
		let by_name = catalog
			.iter()
			.enumerate()
			.map(|(i, s)| (s.name(), i))
			.collect();
		let (jobs, job_rx) = flume::unbounded();
		let (timers, timer_rx) = flume::unbounded();
		#[cfg_attr(
			not(any(target_os = "macos", target_os = "linux", windows)),
			expect(unused_variables, reason = "no file watch here")
		)]
		let shared = Arc::new_cyclic(|weak: &Weak<Shared>| Shared {
			caches: Caches::new(&env_keys_of(&watches)),
			catalog,
			watches,
			by_name,
			host: Host::detect(),
			state: Mutex::default(),
			jobs,
			timers,
			wake,
			settle,
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			throttle,
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			files: {
				let weak = weak.clone();
				let sink = move |events| Shared::on_files(&weak, events);
				stencil_os::watch::files(WATCH_LATENCY, sink)
					.inspect_err(
						|error| tracing::warn!(error = %error, "prompt segments: no file watch"),
					)
					.ok()
			},
		});
		for i in 0..WORKERS {
			let (shared, rx) = (Arc::downgrade(&shared), job_rx.clone());
			let spawned = Builder::new(format!("prompt-worker-{i}"), Qos::User).spawn(move || {
				// A plain `recv`, never a `flume::Selector`: a selector woken
				// for a job another worker took first waits on, unregistered,
				// and that worker never takes a job again.
				while let Ok(key) = rx.recv()
					&& let Some(shared) = shared.upgrade()
				{
					shared.work(key);
				}
			});
			if let Err(error) = spawned {
				tracing::error!(error = %error, "prompt segments: cannot start a worker");
			}
		}
		let timer_shared = Arc::downgrade(&shared);
		let spawned = Builder::new("prompt-timers", Qos::User)
			.spawn(move || Shared::run_timers(&timer_shared, &timer_rx));
		if let Err(error) = spawned {
			tracing::error!(error = %error, "prompt segments: cannot start the timers");
		}
		Self { shared }
	}

	/// The environment variable names shells must report (`TERN_PROMPT_ENV`,
	/// colon-separated at spawn): every catalog segment's `watch().env` plus
	/// `PATH` and `HOME`, sorted.
	#[must_use]
	pub fn env_keys() -> Vec<&'static str> {
		let watches: Vec<Watch> = segments::catalog().iter().map(|s| s.watch()).collect();
		env_keys_of(&watches)
	}

	/// Every segment the engine knows (for the designer, docs and tests).
	#[must_use]
	pub fn catalog() -> &'static [&'static dyn Segment] {
		segments::catalog()
	}

	/// Starts tracking `pane`, computing `elements` (a
	/// `PromptConfig::elements()`; unknown names are ignored) once its first
	/// state arrives ([`Engine::observe`]).
	pub fn open(&self, pane: u64, elements: Vec<String>) {
		let shown = self.shared.indexes(&elements);
		let work =
			Values { cwd_dependent: self.shared.cwd_dependent_names(&shown), ..Values::default() };
		let public = Arc::new(work.clone());
		let mut segs: Vec<Option<SegState>> = Vec::new();
		segs.resize_with(self.shared.catalog.len(), || None);
		for &s in &shown {
			segs[s] = Some(SegState::default());
		}
		let mut st = self.shared.state.lock();
		let old = st.panes.insert(pane, Pane {
			shown,
			timers_active: true,
			time_every: None,
			cwd: None,
			state: Arc::default(),
			work,
			public,
			drained: None,
			dirty: false,
			hold: None,
			segs,
		});
		if let Some(old) = old {
			let unwatch = st.release_watches(pane, occupied(old.segs));
			drop(st);
			self.shared.unwatch(&unwatch);
		}
	}

	/// The pane's layout changed: compute these instead (unknown names are
	/// ignored). Dropped segments' values and timers go at once; new ones
	/// compute now.
	pub fn set_elements(&self, pane: u64, elements: Vec<String>) {
		let shared = &*self.shared;
		let shown = shared.indexes(&elements);
		let mut guard = shared.state.lock();
		let st = &mut *guard;
		let Some(p) = st.panes.get_mut(&pane) else {
			return;
		};
		let removed: Vec<usize> = p
			.shown
			.iter()
			.copied()
			.filter(|s| !shown.contains(s))
			.collect();
		let added: Vec<usize> = shown
			.iter()
			.copied()
			.filter(|s| !p.shown.contains(s))
			.collect();
		p.shown = shown;
		let mut gone = Vec::new();
		for seg in removed {
			p.put(shared, seg, Out::Hidden, true);
			if let Some(h) = &mut p.hold {
				h.pending.remove(&seg);
			}
			if let Some(state) = p.segs.get_mut(seg).and_then(Option::take) {
				gone.push((seg, state));
			}
		}
		let names = shared.cwd_dependent_names(&p.shown);
		p.work.cwd_dependent.clone_from(&names);
		if p.public.cwd_dependent != names {
			Arc::make_mut(&mut p.public).cwd_dependent = names;
			p.dirty = true;
		}
		for &seg in &added {
			*p.seg_entry(seg) = SegState::default();
		}
		let started = p.cwd.is_some();
		let dirty = p.dirty;
		let unwatch = st.release_watches(pane, gone.into_iter());
		if started {
			for seg in added {
				st.request(shared, pane, seg, None);
				st.arm_every(shared, pane, seg);
			}
		}
		let wake = dirty && !std::mem::replace(&mut st.woken, true);
		drop(guard);
		shared.unwatch(&unwatch);
		if wake {
			shared.wake.wake();
		}
	}

	/// The pane's directory changed (OSC 7) or a new prompt's state arrived
	/// (`npp;s`, `new_prompt`; `npp;m` while it is up): queues what went
	/// stale. Cheap, never waits for a computation.
	pub fn observe(&self, pane: u64, cwd: &Path, state: &ShellState, new_prompt: bool) {
		let shared = &*self.shared;
		let mut guard = shared.state.lock();
		let st = &mut *guard;
		let Some(p) = st.panes.get_mut(&pane) else {
			return;
		};
		let first = p.cwd.is_none();
		let cwd_changed = p.cwd.as_deref() != Some(cwd);
		let old = Arc::clone(&p.state);
		if *old != *state {
			p.state = Arc::new(state.clone());
		}
		let base_changed = !first
			&& (old.uid != state.uid
				|| ["PATH", "HOME"]
					.iter()
					.any(|&k| old.env.get(k) != state.env.get(k)));
		let mut hold = None;
		if cwd_changed {
			p.cwd = Some(cwd.to_path_buf());
			p.work.cwd = cwd.to_string_lossy().into_owned();
			let pending: HashSet<usize> = p
				.shown
				.iter()
				.copied()
				.filter(|&s| shared.watches[s].cwd_dependent())
				.collect();
			for &seg in &pending {
				p.put(shared, seg, Out::Hidden, false);
				if let Some(s) = p.seg_mut(seg) {
					s.basis = None;
				}
			}
			st.next_gen += 1;
			let epoch = st.next_gen;
			hold = Some(epoch);
			p.hold = Some(Hold { pending, epoch });
		}
		let mut checks = Vec::new();
		for &seg in &p.shown {
			let w = &shared.watches[seg];
			let trigger = first
				|| base_changed
				|| (cwd_changed && w.cwd_dependent())
				|| (new_prompt && w.prompt)
				|| w.env.iter().any(|&k| old.env.get(k) != state.env.get(k));
			if trigger {
				checks.push((seg, None));
			} else if new_prompt
				&& let Some(basis) = p.seg(seg).and_then(|s| s.basis.clone())
				&& (!w.files.is_empty() || !basis.deps.is_empty())
			{
				checks.push((seg, Some(basis)));
			}
		}
		for (seg, check) in checks {
			st.request(shared, pane, seg, check);
		}
		if first {
			let shown = st.panes.get(&pane).map_or_default(|p| p.shown.clone());
			for seg in shown {
				st.arm_every(shared, pane, seg);
			}
		}
		if let Some(epoch) = hold {
			st.release_if_settled(pane);
			let _ = shared
				.timers
				.send((Instant::now() + shared.settle, Timer::Release { pane, epoch }));
		}
		let wake =
			st.panes.get(&pane).is_some_and(|p| p.dirty) && !std::mem::replace(&mut st.woken, true);
		drop(guard);
		if wake {
			shared.wake.wake();
		}
	}

	/// Sets whether `pane`'s periodic (`Watch::every`) timers are active.
	/// Pausing stops periodic wakeups (e.g. for hidden panes or while a
	/// command is running); resuming requests only periodic segments whose
	/// cadence has actually elapsed while paused and arms the rest for their
	/// remaining interval.
	pub fn set_timers_active(&self, pane: u64, active: bool) {
		let shared = &*self.shared;
		let mut guard = shared.state.lock();
		let st = &mut *guard;
		let Some(p) = st.panes.get_mut(&pane) else {
			return;
		};
		if p.timers_active == active {
			return;
		}
		p.timers_active = active;
		if !active {
			for seg in p.segs.iter_mut().flatten() {
				seg.timer = 0;
			}
			return;
		}
		if p.cwd.is_none() {
			return;
		}
		let now = Instant::now();
		let periodic: Vec<(usize, Duration, bool, Option<Instant>, Option<u64>)> = p
			.shown
			.iter()
			.copied()
			.filter_map(|seg| {
				let is_time = shared.by_name.get("time") == Some(&seg);
				let every = effective_every(shared, p, seg)?;
				let s = p.seg(seg);
				Some((seg, every, is_time, s.and_then(|s| s.last_at), s.and_then(|s| s.last_bucket)))
			})
			.collect();
		for (seg, every, is_time, last_at, last_bucket) in periodic {
			if is_time {
				let cur = wall_bucket(every);
				if last_bucket != Some(cur) {
					st.request(shared, pane, seg, None);
				}
				st.arm_every(shared, pane, seg);
			} else if let Some(at) = last_at {
				let elapsed = now.saturating_duration_since(at);
				if elapsed >= every {
					st.request(shared, pane, seg, None);
					st.arm_every(shared, pane, seg);
				} else {
					st.arm_every_in(shared, pane, seg, every.saturating_sub(elapsed));
				}
			} else {
				st.request(shared, pane, seg, None);
				st.arm_every(shared, pane, seg);
			}
		}
	}

	/// Overrides the `time` segment's periodic tick cadence for `pane` (for
	/// example `Some(Duration::from_secs(60))` when the clock omits seconds).
	pub fn set_time_cadence(&self, pane: u64, every: Option<Duration>) {
		let shared = &*self.shared;
		let mut guard = shared.state.lock();
		let st = &mut *guard;
		let Some(&time_seg) = shared.by_name.get("time") else {
			return;
		};
		let Some(p) = st.panes.get_mut(&pane) else {
			return;
		};
		if p.time_every == every {
			return;
		}
		p.time_every = every;
		if let Some(s) = p.seg_mut(time_seg) {
			s.last_bucket = None;
		}
		if p.cwd.is_some() && p.shown.contains(&time_seg) {
			if p.timers_active {
				st.request(shared, pane, time_seg, None);
				st.arm_every(shared, pane, time_seg);
			} else if let Some(s) = p.seg_mut(time_seg) {
				s.timer = 0;
			}
		}
	}

	/// Effective periodic cadence of segment `name` on `pane` (for tests).
	#[cfg(test)]
	pub(crate) fn effective_every(&self, pane: u64, name: &str) -> Option<Duration> {
		let shared = &*self.shared;
		let &seg = shared.by_name.get(name)?;
		let st = shared.state.lock();
		let p = st.panes.get(&pane)?;
		effective_every(shared, p, seg)
	}

	/// Stops tracking `pane`: its timers stop, its watches are released, its
	/// pending results are dropped.
	pub fn close(&self, pane: u64) {
		let mut st = self.shared.state.lock();
		let Some(p) = st.panes.remove(&pane) else {
			return;
		};
		let unwatch = st.release_watches(pane, occupied(p.segs));
		drop(st);
		self.shared.unwatch(&unwatch);
	}

	/// Fresh values for panes whose values changed since the last drain.
	pub fn drain(&self) -> Vec<(u64, Arc<Values>)> {
		let mut st = self.shared.state.lock();
		st.woken = false;
		let mut out = Vec::new();
		for (&id, p) in &mut st.panes {
			if !std::mem::take(&mut p.dirty) {
				continue;
			}
			if p.drained.as_deref() != Some(&*p.public) {
				p.drained = Some(Arc::clone(&p.public));
				out.push((id, Arc::clone(&p.public)));
			}
		}
		out
	}
}

/// [`Engine::env_keys`] of segments watching `watches`.
fn env_keys_of(watches: &[Watch]) -> Vec<&'static str> {
	let mut keys: Vec<&'static str> = watches
		.iter()
		.flat_map(|w| w.env.iter().copied())
		.chain(["PATH", "HOME"])
		.collect();
	keys.sort_unstable();
	keys.dedup();
	keys
}

impl Shared {
	/// The catalog indexes of `elements`, unknown and repeated names left out.
	fn indexes(&self, elements: &[String]) -> Vec<usize> {
		let mut out = Vec::new();
		for name in elements {
			if let Some(&i) = self.by_name.get(name.as_str())
				&& !out.contains(&i)
			{
				out.push(i);
			}
		}
		out
	}

	/// `Values::cwd_dependent` for segments `shown`.
	fn cwd_dependent_names(&self, shown: &[usize]) -> std::collections::BTreeSet<String> {
		shown
			.iter()
			.filter(|&&s| self.watches[s].cwd_dependent())
			.map(|&s| self.catalog[s].name().to_owned())
			.collect()
	}

	/// A worker runs job `key`.
	fn work(&self, key: Key) {
		let (seg, cwd, state, check) = {
			let mut st = self.state.lock();
			let Some(job) = st.jobs.get_mut(&key) else {
				return;
			};
			job.running = true;
			(job.seg, job.cwd.clone(), Arc::clone(&job.state), job.check.take())
		};
		let segment = self.catalog[seg];
		let watch = &self.watches[seg];
		let cx = Cx::new(&cwd, &state, &self.host, &self.caches, watch.env);
		let files: Vec<Option<(PathBuf, Stamp)>> = watch
			.files
			.iter()
			.map(|name| {
				let path = match name.strip_prefix("~/") {
					Some(rest) => cx.home().map(|h| h.join(rest)),
					None => cx.find_up(name),
				}?;
				let stamp = Stamp::of(&path);
				stamp.exists().then_some((path, stamp))
			})
			.collect();
		let unchanged = check
			.is_some_and(|old| old.files == files && old.deps.iter().all(|(p, s)| Stamp::of(p) == *s));
		let done = if unchanged {
			Done::Unchanged
		} else {
			let _span = tracing::debug_span!("prompt_segment", name = segment.name()).entered();
			let started = Instant::now();
			let out = catch_unwind(AssertUnwindSafe(|| segment.compute(&cx))).unwrap_or_else(|_| {
				tracing::error!(name = segment.name(), "prompt segment panicked");
				Out::Hidden
			});
			let took = started.elapsed();
			Done::Computed(Box::new(out), Arc::new(Basis { files, deps: cx.into_deps() }), took)
		};
		self.deliver(&key, done);
	}

	/// Applies a finished job to the panes still waiting for it.
	fn deliver(&self, key: &Key, done: Done) {
		let mut guard = self.state.lock();
		let st = &mut *guard;
		let Some(job) = st.jobs.get_mut(key) else {
			return;
		};
		let subscribers = job.subscribers.clone();
		if job.rerun {
			job.running = false;
			job.rerun = false;
			job.check = None;
			let _ = self.jobs.send(key.clone());
		} else {
			st.jobs.remove(key);
		}
		let mut watch = Vec::new();
		let mut unwatch = Vec::new();
		let mut dirty = false;
		for pane in subscribers {
			let Some(p) = st.panes.get_mut(&pane) else {
				continue;
			};
			// Stale: the pane moved on (directory, environment) or hides it.
			if !p.shown.contains(&key.seg) || p.key(self, key.seg) != *key {
				continue;
			}
			let finished_at = Instant::now();
			let finished_bucket = (self.by_name.get("time") == Some(&key.seg))
				.then(|| effective_every(self, p, key.seg).map(wall_bucket))
				.flatten();
			{
				let seg = p.seg_entry(key.seg);
				seg.last_at = Some(finished_at);
				if let Some(bucket) = finished_bucket {
					seg.last_bucket = Some(bucket);
				}
			}
			if let Done::Computed(out, basis, took) = &done {
				let seg = p.seg_entry(key.seg);
				#[cfg(any(target_os = "macos", target_os = "linux", windows))]
				{
					seg.took = *took;
				}
				#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
				let _ = took;
				let paths: Vec<PathBuf> = basis.paths().map(Path::to_path_buf).collect();
				let old = std::mem::replace(&mut seg.watched, paths.clone());
				seg.basis = Some(Arc::clone(basis));
				for path in &old {
					if !paths.contains(path) {
						let users = st.watchers.entry(path.clone()).or_default();
						users.remove(&(pane, key.seg));
						if users.is_empty() {
							st.watchers.remove(path);
							unwatch.push(path.clone());
						}
					}
				}
				for path in paths {
					if !old.contains(&path) {
						let users = st.watchers.entry(path.clone()).or_default();
						if users.is_empty() {
							watch.push(path);
						}
						users.insert((pane, key.seg));
					}
				}
				let cwd_dep = self.watches[key.seg].cwd_dependent();
				p.put(self, key.seg, (**out).clone(), !cwd_dep || p.hold.is_none());
			}
			if let Some(h) = &mut p.hold {
				h.pending.remove(&key.seg);
			}
			st.release_if_settled(pane);
			dirty |= st.panes.get(&pane).is_some_and(|p| p.dirty);
		}
		let wake = dirty && !std::mem::replace(&mut st.woken, true);
		drop(guard);
		self.unwatch(&unwatch);
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		if let Some(files) = &self.files {
			for path in &watch {
				files.add(path);
			}
		}
		#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
		drop(watch);
		if wake {
			self.wake.wake();
		}
	}

	/// Stops watching `paths`.
	#[cfg_attr(
		not(any(target_os = "macos", target_os = "linux", windows)),
		expect(
			clippy::unused_self,
			clippy::missing_const_for_fn,
			reason = "no file watch to update here"
		)
	)]
	fn unwatch(&self, paths: &[PathBuf]) {
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		if let Some(files) = &self.files {
			for path in paths {
				files.remove(path);
			}
		}
		#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
		let _ = paths;
	}

	/// Watched files changed: recompute the segments that depend on them.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	fn on_files(weak: &Weak<Self>, events: Vec<stencil_os::watch::Event>) {
		use stencil_os::watch::Event;
		let Some(shared) = weak.upgrade() else {
			return;
		};
		let mut st = shared.state.lock();
		let st = &mut *st;
		let mut hit = HashSet::new();
		for event in events {
			let (Event::File(path) | Event::Removed(path) | Event::Rescan(path) | Event::Dir(path)) =
				event;
			if let Some(users) = st.watchers.get(&path) {
				hit.extend(users.iter().copied());
			}
		}
		let now = Instant::now();
		for (pane, seg) in hit {
			let Some(s) = st.panes.get_mut(&pane).and_then(|p| p.seg_mut(seg)) else {
				continue;
			};
			let rest = shared.throttle.max(s.took.saturating_mul(SLOW_REST));
			match s.file_at {
				Some(at) if now < at + rest => {
					if s.throttled == 0 {
						st.next_gen += 1;
						s.throttled = st.next_gen;
						let timer = Timer::Throttled { pane, seg, epoch: s.throttled };
						let _ = shared.timers.send((at + rest, timer));
					}
				},
				_ => {
					s.file_at = Some(now);
					st.request(&shared, pane, seg, None);
				},
			}
		}
	}

	/// The timer thread: fires timers at their deadlines until the engine
	/// goes (and its timer sender with it).
	fn run_timers(weak: &Weak<Self>, rx: &flume::Receiver<(Instant, Timer)>) {
		let mut heap: BinaryHeap<std::cmp::Reverse<(Instant, Timer)>> = BinaryHeap::new();
		loop {
			let now = Instant::now();
			while heap.peek().is_some_and(|t| t.0.0 <= now) {
				if let Some(std::cmp::Reverse((_, timer))) = heap.pop() {
					let Some(shared) = weak.upgrade() else {
						return;
					};
					shared.fire(timer);
				}
			}
			let woke = match heap.peek() {
				Some(next) => rx.recv_deadline(next.0.0),
				None => rx
					.recv()
					.map_err(|flume::RecvError::Disconnected| RecvTimeoutError::Disconnected),
			};
			match woke {
				Ok(timer) => heap.push(std::cmp::Reverse(timer)),
				Err(RecvTimeoutError::Timeout) => {},
				Err(RecvTimeoutError::Disconnected) => return,
			}
		}
	}

	/// Fires one timer, if it still applies.
	fn fire(&self, timer: Timer) {
		let mut guard = self.state.lock();
		let st = &mut *guard;
		let mut wake = false;
		match timer {
			Timer::Every { pane, seg, epoch } => {
				let should_request = st.panes.get(&pane).and_then(|p| {
					let s = p.seg(seg)?;
					if s.timer != epoch {
						return None;
					}
					// Slow wall-clock `time` timers wake at most every
					// MAX_CLOCK_SLEEP so sleep/clock jumps settle promptly,
					// but only recompute when the wall-clock bucket moved.
					if self.by_name.get("time") == Some(&seg)
						&& let Some(every) = effective_every(self, p, seg)
						&& every > MAX_CLOCK_SLEEP
						&& s.last_bucket == Some(wall_bucket(every))
					{
						return Some(false);
					}
					Some(true)
				});
				if let Some(request) = should_request {
					if request {
						st.request(self, pane, seg, None);
					}
					st.arm_every(self, pane, seg);
				}
			},
			Timer::Release { pane, epoch } => {
				let Some(p) = st.panes.get_mut(&pane) else {
					return;
				};
				if p.hold.as_ref().is_some_and(|h| h.epoch == epoch) {
					p.release();
					wake = p.dirty && !std::mem::replace(&mut st.woken, true);
				}
			},
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			Timer::Throttled { pane, seg, epoch } => {
				let Some(s) = st.panes.get_mut(&pane).and_then(|p| p.seg_mut(seg)) else {
					return;
				};
				if s.throttled == epoch {
					s.throttled = 0;
					s.file_at = Some(Instant::now());
					st.request(self, pane, seg, None);
				}
			},
		}
		drop(guard);
		if wake {
			self.wake.wake();
		}
	}
}

impl State {
	/// Queues `seg` for `pane` (or joins the job with the same inputs).
	/// `check`: compute only if the files differ from it.
	fn request(&mut self, shared: &Shared, pane: u64, seg: usize, check: Option<Arc<Basis>>) {
		let Some(p) = self.panes.get(&pane) else {
			return;
		};
		let Some(cwd) = p.cwd.clone() else {
			return;
		};
		let key = p.key(shared, seg);
		let state = Arc::clone(&p.state);
		// A pane with no value yet takes a running computation's result as
		// it is; for anything else a trigger may postdate the start.
		let fresh = p.seg(seg).is_none_or(|s| s.basis.is_none());
		if let Some(job) = self.jobs.get_mut(&key) {
			let joined = !job.subscribers.contains(&pane);
			if joined {
				job.subscribers.push(pane);
			}
			job.state = state;
			if job.running {
				job.rerun |= !(joined && fresh) && check.is_none();
			} else if job.check != check {
				// Different bases: compute.
				job.check = None;
			}
		} else {
			self.jobs.insert(key.clone(), Job {
				seg,
				cwd,
				state,
				subscribers: vec![pane],
				running: false,
				rerun: false,
				check,
			});
			let _ = shared.jobs.send(key);
		}
	}

	/// Arms `seg`'s `every` timer for `pane` (replacing an armed one).
	fn arm_every(&mut self, shared: &Shared, pane: u64, seg: usize) {
		let Some(p) = self.panes.get_mut(&pane) else {
			return;
		};
		if !p.timers_active {
			if let Some(s) = p.seg_mut(seg) {
				s.timer = 0;
			}
			return;
		}
		let Some(every) = effective_every(shared, p, seg) else {
			return;
		};
		let is_time = shared.by_name.get("time") == Some(&seg);
		let mut delay = until_next_tick(every);
		if is_time && every > MAX_CLOCK_SLEEP {
			delay = delay.min(MAX_CLOCK_SLEEP);
		}
		self.arm_every_in(shared, pane, seg, delay);
	}

	/// Arms `seg`'s `every` timer for `pane` to fire after `delay`.
	fn arm_every_in(&mut self, shared: &Shared, pane: u64, seg: usize, delay: Duration) {
		let Some(p) = self.panes.get_mut(&pane) else {
			return;
		};
		if !p.timers_active {
			if let Some(s) = p.seg_mut(seg) {
				s.timer = 0;
			}
			return;
		}
		let Some(s) = p.seg_mut(seg) else {
			return;
		};
		self.next_gen += 1;
		s.timer = self.next_gen;
		let _ =
			shared
				.timers
				.send((Instant::now() + delay, Timer::Every { pane, seg, epoch: s.timer }));
	}

	/// Ends `pane`'s hold once nothing it waits for is pending.
	fn release_if_settled(&mut self, pane: u64) {
		if let Some(p) = self.panes.get_mut(&pane)
			&& p.hold.as_ref().is_some_and(|h| h.pending.is_empty())
		{
			p.release();
		}
	}

	/// Forgets the watches of `pane`'s segments `segs`: the paths no one
	/// watches any more.
	fn release_watches(
		&mut self,
		pane: u64,
		segs: impl Iterator<Item = (usize, SegState)>,
	) -> Vec<PathBuf> {
		let mut unwatch = Vec::new();
		for (seg, state) in segs {
			for path in state.watched {
				if let Some(users) = self.watchers.get_mut(&path) {
					users.remove(&(pane, seg));
					if users.is_empty() {
						self.watchers.remove(&path);
						unwatch.push(path);
					}
				}
			}
		}
		unwatch
	}
}

/// Effective periodic interval for segment `seg` on `pane`.
fn effective_every(shared: &Shared, pane: &Pane, seg: usize) -> Option<Duration> {
	let is_time = shared.by_name.get("time") == Some(&seg);
	let raw = if is_time {
		pane.time_every.or(shared.watches[seg].every)
	} else {
		shared.watches[seg].every
	};
	raw.filter(|e| !e.is_zero())
}

/// Current wall-clock bucket (`unix_ms / every_ms`) for cadence `every`.
fn wall_bucket(every: Duration) -> u64 {
	let every_ms = u64::try_from(every.as_millis()).unwrap_or(u64::MAX).max(1);
	let now_ms = SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or_default(|d| u64::try_from(d.as_millis()).unwrap_or(0));
	now_ms / every_ms
}

/// The time to the next multiple of `every` on the wall clock (a 1 s timer
/// ticks with the seconds), plus a little so the tick lands past it.
fn until_next_tick(every: Duration) -> Duration {
	let every_ms = u64::try_from(every.as_millis()).unwrap_or(u64::MAX).max(1);
	let now_ms = SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or_default(|d| u64::try_from(d.as_millis()).unwrap_or(0));
	Duration::from_millis(every_ms - now_ms % every_ms + 5)
}

/// The occupied slots of a pane's segment table with their indexes.
fn occupied(segs: Vec<Option<SegState>>) -> impl Iterator<Item = (usize, SegState)> {
	segs
		.into_iter()
		.enumerate()
		.filter_map(|(i, s)| Some((i, s?)))
}

/// The state in `segs[seg]`, created (growing the table) if absent.
fn slot(segs: &mut Vec<Option<SegState>>, seg: usize) -> &mut SegState {
	if seg >= segs.len() {
		segs.resize_with(seg + 1, || None);
	}
	segs[seg].get_or_insert_default()
}

impl Pane {
	/// State of segment `seg`, if tracked.
	fn seg(&self, seg: usize) -> Option<&SegState> {
		self.segs.get(seg)?.as_ref()
	}

	/// Mutable state of segment `seg`, if tracked.
	fn seg_mut(&mut self, seg: usize) -> Option<&mut SegState> {
		self.segs.get_mut(seg)?.as_mut()
	}

	/// State of segment `seg`, created if absent.
	fn seg_entry(&mut self, seg: usize) -> &mut SegState {
		slot(&mut self.segs, seg)
	}

	/// The inputs `seg` computes from in this pane now.
	fn key(&self, shared: &Shared, seg: usize) -> Key {
		let w = &shared.watches[seg];
		let env = w
			.env
			.iter()
			.chain(&["PATH", "HOME"])
			.map(|&k| self.state.env.get(k).cloned())
			.collect();
		Key {
			seg,
			cwd: if w.cwd_dependent() {
				self.cwd.clone()
			} else {
				None
			},
			env,
			uid: self.state.uid,
		}
	}

	/// Sets `seg`'s value to `out` in `work`, and in what `drain` hands out
	/// when `public`.
	fn put(&mut self, shared: &Shared, seg: usize, out: Out, public: bool) {
		let name = shared.catalog[seg].name();
		let state = slot(&mut self.segs, seg);
		let prev = state.last.take();
		put(&mut self.work, name, prev.as_ref(), &out);
		if public {
			let mut next = (*self.public).clone();
			put(&mut next, name, prev.as_ref(), &out);
			if next != *self.public {
				self.public = Arc::new(next);
				self.dirty = true;
			}
		}
		state.last = (out != Out::Hidden).then_some(out);
	}

	/// Publishes every value: the directory's values have settled.
	fn release(&mut self) {
		self.hold = None;
		if *self.public != self.work {
			self.public = Arc::new(self.work.clone());
			self.dirty = true;
		}
	}
}

/// Replaces element `name`'s value `prev` with `out` in `values`.
fn put(values: &mut Values, name: &str, prev: Option<&Out>, out: &Out) {
	match prev {
		Some(Out::Core(fact)) => fact.clear(&mut values.core),
		Some(Out::Segments(_)) => {
			values.extra.remove(name);
		},
		Some(Out::Hidden) | None => {},
	}
	out.clone().apply(name, values);
}

#[cfg(test)]
mod tests;
