//! Persistent wall-clock tasks, their trigger grammar and bounded run history.
//!
//! A window whose Carly runs on another machine keeps a [`Schedule::mirror`]:
//! an in-memory store that journals each mutation as an [`Op`], which the
//! host [`apply`](Schedule::apply)s to its files and answers with a
//! [`Snapshot`]. Whoever holds a window key's [`Lease`] fires its tasks.

use std::{cell::LazyCell, collections::BTreeMap, fs, io, path::Path, sync::Arc, time::SystemTime};

use jiff::{SignedDuration, Span, SpanRelativeTo, Timestamp, ToSpan, Zoned, civil};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A store-local task id; zero is the heartbeat and `NEW` requests allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskId(pub u32);

impl TaskId {
	/// The sentinel for inserting a new task rather than replacing one.
	pub const NEW: Self = Self(u32::MAX);
}

/// Weekday bits, Monday at bit zero and Sunday at bit six.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Days(pub u8);

impl Days {
	/// Every day of the week.
	pub const ALL: Self = Self(0x7f);
	/// Monday through Friday.
	pub const WEEKDAYS: Self = Self(0x1f);

	/// Whether the mask includes the given weekday.
	pub fn contains(self, day: civil::Weekday) -> bool {
		self.0 & (1 << day.to_monday_zero_offset()) != 0
	}
}

/// A persisted wall-clock or window-event trigger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum When {
	/// A single wall-clock occurrence.
	Once(Timestamp),
	/// A fixed-duration recurrence, coalesced after a late run.
	Every {
		/// The duration between checks or turns.
		every: SignedDuration,
		/// The first scheduled occurrence.
		from:  Timestamp,
	},
	/// A local civil time on selected weekdays.
	Daily {
		/// The local time, resolved in the system timezone at evaluation.
		at:   civil::Time,
		/// Allowed weekdays.
		days: Days,
	},
	/// A window event watch with a bounded lifetime.
	On {
		/// The window event's name.
		event:   String,
		/// The watch's absolute expiration.
		expires: Timestamp,
	},
	/// The built-in task whose interval comes from settings.
	Heartbeat,
}

/// Who created a task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum By {
	/// Created by Carly's conversation.
	Carly,
	/// Created by the user.
	User,
	/// Created by the named window plugin.
	Plugin(String),
	/// The built-in heartbeat.
	Heartbeat,
}

/// A persisted task specification, scoped to its creating window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
	/// The store-local id, or `TaskId::NEW` when inserting.
	pub id:     TaskId,
	/// A short label, at most sixty characters.
	pub title:  String,
	/// The persisted trigger.
	pub when:   When,
	/// Persistable Luau check source, not a closure.
	pub check:  Option<String>,
	/// The self-contained escalation prompt.
	pub prompt: Option<String>,
	/// The owner window's anchor pane.
	pub pane:   Option<u64>,
	/// Whether the task completes after its first escalation.
	pub once:   bool,
	/// The owning window key; heartbeat uses the empty key.
	pub window: String,
	/// The task's creator; it does not confer permissions.
	pub by:     By,
	/// Whether polling and event checks are disabled.
	pub paused: bool,
}

/// The result of one check or escalated run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	/// A check or turn had nothing to tell the user.
	Quiet,
	/// The task delivered an alert.
	Said,
	/// Its check or escalated turn failed.
	Failed,
	/// A one-shot or event watch expired while the owner was unavailable.
	Missed,
	/// The runner deliberately skipped the occurrence.
	Skipped,
}

/// One run; histories retain at most ten entries, newest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
	/// The actual run or missed-run recording time.
	pub at:      Timestamp,
	/// The classified result.
	pub outcome: Outcome,
	/// An optional alert or error summary.
	pub text:    Option<String>,
}

/// A malformed task, missing id or failed store operation.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
	/// A field validation error or unavailable task id.
	#[error("{0}")]
	Invalid(String),
	/// Reading or atomically replacing a store failed.
	#[error(transparent)]
	Io(#[from] io::Error),
	/// A store contains malformed JSON.
	#[error(transparent)]
	Json(#[from] serde_json::Error),
}

fn invalid(text: impl Into<String>) -> ScheduleError {
	ScheduleError::Invalid(text.into())
}

const WEEK: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn duration(text: &str) -> Result<SignedDuration, ScheduleError> {
	let value: SignedDuration = text
		.parse()
		.or_else(|_| {
			text
				.parse::<Span>()?
				.to_duration(SpanRelativeTo::days_are_24_hours())
		})
		.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.invalid_duration")))?;
	if value <= SignedDuration::ZERO {
		return Err(invalid(stencil_i18n::tr!("schedule_error.duration_must_be_positive")));
	}
	Ok(value)
}

fn after(at: Timestamp, every: SignedDuration) -> Result<Timestamp, ScheduleError> {
	at.checked_add(every)
		.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.timestamp_is_out_of_range")))
}

impl When {
	/// Parses the shared scheduling grammar in the supplied local timezone.
	pub fn parse(text: &str, now: &Zoned) -> Result<Self, ScheduleError> {
		let text = text.trim();
		if let Some(rest) = text.strip_prefix("in ") {
			return Ok(Self::Once(after(now.timestamp(), duration(rest)?)?));
		}
		if let Some(rest) = text.strip_prefix("every ") {
			let every = duration(rest)?;
			if every < SignedDuration::from_mins(1) {
				return Err(invalid(stencil_i18n::tr!(
					"schedule_error.interval_must_be_at_least_minute"
				)));
			}
			return Ok(Self::Every { every, from: after(now.timestamp(), every)? });
		}
		if let Some(rest) = text.strip_prefix("at ") {
			let local = if rest.contains([' ', 'T']) {
				rest.parse::<civil::DateTime>().map_err(|_| {
					invalid(stencil_i18n::tr!("schedule_error.expected_date_and_time_after_at"))
				})?
			} else {
				let at = rest
					.parse::<civil::Time>()
					.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.expected_time_after_at")))?;
				let mut date = now.date();
				let today = date
					.to_datetime(at)
					.to_zoned(now.time_zone().clone())
					.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.invalid_local_time")))?;
				if today.timestamp() <= now.timestamp() {
					date = date
						.checked_add(1.days())
						.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.date_is_out_of_range")))?;
				}
				date.to_datetime(at)
			};
			let at = local
				.to_zoned(now.time_zone().clone())
				.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.invalid_local_date_and_time")))?
				.timestamp();
			if at <= now.timestamp() {
				return Err(invalid(stencil_i18n::tr!("schedule_error.date_must_be_in_the_future")));
			}
			return Ok(Self::Once(at));
		}
		if let Some(rest) = text.strip_prefix("on ") {
			let (event, expiry) = rest.split_once(" expires ").unwrap_or((rest, "12h"));
			if !EVENTS.contains(&event) {
				return Err(invalid(stencil_i18n::tr!("schedule_error.unknown_window_event")));
			}
			let expires = if let Ok(expires) = expiry.parse::<Timestamp>() {
				expires
			} else {
				after(now.timestamp(), duration(expiry)?)?
			};
			if expires.duration_since(now.timestamp()) > SignedDuration::from_secs(7 * 86400) {
				return Err(invalid(stencil_i18n::tr!("schedule_error.must_be_at_most_days")));
			}
			return Ok(Self::On { event: event.to_owned(), expires });
		}
		if text == "heartbeat" {
			return Ok(Self::Heartbeat);
		}
		let (prefix, time) = text.split_once(' ').ok_or_else(|| {
			invalid(stencil_i18n::tr!("schedule_error.expected_in_at_every_daily_weekdays_or_on"))
		})?;
		let days = match prefix {
			"daily" => Days::ALL,
			"weekdays" => Days::WEEKDAYS,
			_ => {
				let mut bits = 0;
				for name in prefix.split(',') {
					let day = WEEK
						.iter()
						.position(|day| name.eq_ignore_ascii_case(day))
						.ok_or_else(|| {
							invalid(stencil_i18n::tr!("schedule_error.invalid_weekday_list"))
						})?;
					bits |= 1 << day;
				}
				Days(bits)
			},
		};
		let at = time
			.parse()
			.map_err(|_| invalid(stencil_i18n::tr!("schedule_error.invalid_daily_time")))?;
		Ok(Self::Daily { at, days })
	}

	/// Describes the trigger for a settings row or task summary.
	pub fn describe(&self) -> String {
		match self {
			Self::Once(at) => stencil_i18n::tr!(
				"schedule.once",
				time = at
					.to_zoned(stencil_time::clock::zone())
					.datetime()
					.to_string()
			),
			Self::Every { every, .. } => {
				stencil_i18n::tr!("schedule.every", duration = format!("{every:#}"))
			},
			Self::Daily { at, days } => {
				let prefix = if *days == Days::ALL {
					stencil_i18n::tr!("schedule.daily").into_owned()
				} else if *days == Days::WEEKDAYS {
					stencil_i18n::tr!("schedule.weekdays").into_owned()
				} else {
					let mut names = String::new();
					for (i, day) in WEEK.iter().enumerate() {
						if days.0 & (1 << i) == 0 {
							continue;
						}
						if !names.is_empty() {
							names.push(',');
						}
						names.push_str(day);
					}
					names
				};
				stencil_i18n::tr!("schedule.daily_time", prefix = prefix, time = at.to_string())
			},
			Self::On { event, expires } => {
				stencil_i18n::tr!("schedule.event", event = event, expiry = expires.to_string())
			},
			Self::Heartbeat => stencil_i18n::tr!("schedule.heartbeat").into_owned(),
		}
	}

	/// Finds the next occurrence, resolving daily times with compatible DST
	/// disambiguation.
	pub fn next(&self, last: Option<Timestamp>, now: &Zoned) -> Option<Timestamp> {
		let last = last.map(|at| at.min(now.timestamp()));
		match self {
			Self::Once(at) => last.is_none().then_some(*at),
			Self::Every { every, from } => {
				if *every <= SignedDuration::ZERO {
					return None;
				}
				last.map_or(Some(*from), |at| at.checked_add(*every).ok())
			},
			Self::Daily { at, days } => {
				let cursor = last.unwrap_or_else(|| now.timestamp());
				let mut date = cursor.to_zoned(now.time_zone().clone()).date();
				for _ in 0..8 {
					if days.contains(date.weekday()) {
						let candidate = date
							.to_datetime(*at)
							.to_zoned(now.time_zone().clone())
							.ok()?
							.timestamp();
						if candidate > cursor {
							return Some(candidate);
						}
					}
					date = date.checked_add(1.days()).ok()?;
				}
				None
			},
			Self::On { .. } | Self::Heartbeat => None,
		}
	}
}

const EVENTS: [&str; 10] = [
	"command_finished",
	"pane_closed",
	"title",
	"cwd",
	"focus",
	"pane_created",
	"tab_created",
	"tab_closed",
	"command_started",
	"agent_finished",
];

impl Task {
	/// Validates task fields independently of the store's task count.
	pub fn validate(&self) -> Result<(), ScheduleError> {
		if self.title.trim().is_empty() || self.title.chars().count() > 60 {
			return Err(invalid(stencil_i18n::tr!("schedule_error.must_contain_characters")));
		}
		if let When::Every { every, .. } = self.when {
			let minimum = if self.check.is_none() || self.prompt.is_some() {
				5
			} else {
				1
			};
			if every < SignedDuration::from_mins(minimum) {
				return Err(invalid(stencil_i18n::tr!("schedule.minimum", minimum = minimum)));
			}
		}
		if let When::Daily { days, .. } = self.when
			&& (days.0 == 0 || days.0 & !Days::ALL.0 != 0)
		{
			return Err(invalid(stencil_i18n::tr!(
				"schedule_error.weekday_mask_must_include_a_valid_day"
			)));
		}
		if let When::On { ref event, .. } = self.when {
			if !EVENTS.contains(&event.as_str()) {
				return Err(invalid(stencil_i18n::tr!("schedule_error.unknown_window_event")));
			}
			if self.check.is_none() && self.pane.is_none() {
				return Err(invalid(stencil_i18n::tr!(
					"schedule_error.event_tasks_need_a_check_or_pane"
				)));
			}
		}
		if matches!(self.when, When::Heartbeat) && self.id != TaskId(0) {
			return Err(invalid(stencil_i18n::tr!("schedule_error.heartbeat_is_reserved_for_task")));
		}
		Ok(())
	}
}

fn heartbeat() -> Task {
	Task {
		id:     TaskId(0),
		title:  stencil_i18n::tr!("schedule.heartbeat_title").into_owned(),
		when:   When::Heartbeat,
		check:  None,
		prompt: None,
		pane:   None,
		once:   false,
		window: String::new(),
		by:     By::Heartbeat,
		paused: false,
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Definitions {
	#[serde(default = "first_id")]
	next_id: u32,
	tasks:   Vec<Task>,
}

const fn first_id() -> u32 {
	1
}

impl Default for Definitions {
	fn default() -> Self {
		Self { next_id: 1, tasks: vec![heartbeat()] }
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Runtime {
	next:     Option<Timestamp>,
	last:     Option<Timestamp>,
	#[serde(default)]
	anchor:   Option<Timestamp>,
	#[serde(default)]
	state:    Value,
	#[serde(default)]
	runs:     Vec<Run>,
	#[serde(default)]
	failures: u32,
	#[serde(default)]
	quiet:    u64,
	#[serde(default)]
	deferred: Option<Timestamp>,
}

type Runtimes = BTreeMap<TaskId, Runtime>;
type Stamp = Option<(SystemTime, u64)>;

/// One mutation of a schedule, as a [`Schedule::mirror`] journals it and
/// the host [`apply`](Schedule::apply)s it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
	/// [`Schedule::upsert`], with the id the mirror gave it.
	Upsert(Task),
	/// [`Schedule::set_paused`].
	SetPaused(TaskId, bool),
	/// [`Schedule::remove`].
	Remove(TaskId),
	/// [`Schedule::defer`].
	Defer(TaskId, Timestamp),
	/// [`Schedule::record`].
	Record(TaskId, Run),
	/// [`Schedule::set_state`].
	SetState(TaskId, Value),
}

/// A schedule's definitions and runtime state, as the host sends them to a
/// window's mirror.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
	/// The task definitions.
	defs:    Definitions,
	/// Each task's cursors, state and runs.
	runtime: Runtimes,
}

/// A window key's exclusive right to fire its tasks: an advisory lock on
/// `owners/<key>.lock`, released when dropped.
#[cfg(native)]
#[derive(Clone, Debug)]
pub struct Lease {
	/// The locked file, also held by writes still in flight at handoff.
	file: Arc<fs::File>,
}

#[cfg(native)]
impl Lease {
	/// Takes the lease at `path`, or `None` while another handle (in this
	/// process or another) holds it.
	pub fn take(path: &Path) -> io::Result<Option<Self>> {
		if let Some(parent) = path.parent().filter(|parent| !parent.is_empty()) {
			fs::create_dir_all(parent)?;
		}
		let file = fs::OpenOptions::new()
			.create(true)
			.truncate(false)
			.write(true)
			.open(path)?;
		match file.try_lock() {
			Ok(()) => Ok(Some(Self { file: Arc::new(file) })),
			Err(fs::TryLockError::WouldBlock) => Ok(None),
			Err(fs::TryLockError::Error(error)) => Err(error),
		}
	}
}

/// A cached store with read-modify-write persistence. Window stores can
/// project changes immediately while a worker commits them in order.
// Definitions: {next_id, tasks}; runtime maps numeric ids to cursors, JSON
// state and ten runs. Empty paths skip disk I/O.
pub struct Schedule {
	defs_path:  Arc<Path>,
	runs_path:  Arc<Path>,
	defs_stamp: Stamp,
	runs_stamp: Stamp,
	defs:       Definitions,
	runtime:    Runtimes,
	heartbeat:  Option<SignedDuration>,
	/// A mirror's mutations not taken yet (`None`: not a mirror).
	journal:    Option<Vec<Op>>,
	/// A one-shot receiver belongs to exactly one read of this store. A
	/// synchronous read-modify-write drops it before reading either file.
	#[cfg(native)]
	pending:    Option<flume::Receiver<Result<Changes, ScheduleError>>>,
	#[cfg(native)]
	writer:     Option<Writer>,
}

#[cfg(native)]
struct Writer {
	wake:  stencil_thread::Wake,
	lease: Option<Lease>,
	queue: Arc<parking_lot::Mutex<Writes>>,
	/// Told when the worker has written everything queued.
	idle:  Arc<parking_lot::Condvar>,
}

#[cfg(native)]
#[derive(Default)]
struct Writes {
	ops:     Vec<Write>,
	running: bool,
	settled: bool,
}

#[cfg(native)]
struct Write {
	op:        Op,
	heartbeat: Option<SignedDuration>,
	_lease:    Option<Lease>,
}

enum Save {
	None,
	Defs,
	Runs,
	Both,
}

/// Read both changed files before installing either: a corrupt runs file
/// must not leave new definitions with old cursors.
struct Changes {
	defs: Option<(Definitions, Stamp)>,
	runs: Option<(Runtimes, Stamp)>,
}

fn stamp(path: &Path) -> Stamp {
	if path.is_empty() {
		return None;
	}
	let metadata = fs::metadata(path).ok()?;
	Some((metadata.modified().ok()?, metadata.len()))
}

fn read_store<T: for<'de> Deserialize<'de> + Default>(
	path: &Path,
	previous: Stamp,
	force: bool,
) -> Result<Option<(T, Stamp)>, ScheduleError> {
	let current = stamp(path);
	if path.is_empty() || (!force && previous == current) {
		return Ok(None);
	}
	let value = match fs::read(path) {
		Ok(bytes) => serde_json::from_slice(&bytes)?,
		Err(error) if error.kind() == io::ErrorKind::NotFound => T::default(),
		Err(error) => return Err(error.into()),
	};
	Ok(Some((value, current)))
}

fn atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), ScheduleError> {
	if path.is_empty() {
		return Ok(());
	}
	if let Some(parent) = path.parent().filter(|parent| !parent.is_empty()) {
		fs::create_dir_all(parent)?;
	}
	let temp = path.with_extension(format!("{}.tmp", std::process::id()));
	let result = (|| {
		fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
		fs::rename(&temp, path)?;
		Ok(())
	})();
	if result.is_err() {
		let _ = fs::remove_file(temp);
	}
	result
}

impl Schedule {
	/// Loads both stores; empty paths keep the corresponding store entirely in
	/// memory.
	pub fn load(defs: &Path, runs: &Path) -> Self {
		let mut schedule = Self::new(defs.into(), runs.into());
		if let Err(error) = schedule.refresh(true) {
			tracing::warn!(%error, "loading Carly schedule");
		}
		schedule.initialize(stencil_time::clock::now());
		schedule
	}

	fn new(defs_path: Arc<Path>, runs_path: Arc<Path>) -> Self {
		Self {
			defs_path,
			runs_path,
			defs_stamp: None,
			runs_stamp: None,
			defs: Definitions::default(),
			runtime: Runtimes::default(),
			heartbeat: None,
			journal: None,
			#[cfg(native)]
			pending: None,
			#[cfg(native)]
			writer: None,
		}
	}

	/// Keeps window-side mutations of existing tasks responsive. They update
	/// the cached state immediately and are replayed in order against disk.
	/// Upserts still use the authoritative store: they wait briefly for the
	/// writer, then return `WouldBlock`.
	#[cfg(native)]
	pub fn background_writes(
		&mut self,
		lease: Option<&Lease>,
		wake: impl FnOnce() -> stencil_thread::Wake,
	) {
		if self.defs_path.is_empty() && self.runs_path.is_empty() {
			return;
		}
		let writer = self.writer.get_or_insert_with(|| Writer {
			wake:  wake(),
			lease: None,
			queue: Arc::default(),
			idle:  Arc::default(),
		});
		if !matches!((&writer.lease, lease), (Some(held), Some(lease)) if Arc::ptr_eq(&held.file, &lease.file))
		{
			writer.lease = lease.cloned();
		}
	}

	/// An in-memory store for a window whose Carly runs elsewhere: every
	/// mutation is journaled ([`Self::take_journal`]) for the host.
	pub fn mirror() -> Self {
		let mut schedule = Self::load(Path::new(""), Path::new(""));
		schedule.journal = Some(Vec::new());
		schedule
	}

	/// The mutations journaled since the last call (none unless a
	/// [`Self::mirror`]).
	pub fn take_journal(&mut self) -> Vec<Op> {
		self.journal.as_mut().map_or_default(std::mem::take)
	}

	/// The definitions and runtime state, for a mirror to
	/// [`adopt`](Self::adopt).
	pub fn snapshot(&self) -> Snapshot {
		Snapshot { defs: self.defs.clone(), runtime: self.runtime.clone() }
	}

	/// Takes the host's `snapshot`, then replays the ops it does not hold
	/// yet (`unacked`) without journaling them again.
	pub fn adopt(&mut self, snapshot: Snapshot, unacked: &[Op]) {
		self.defs = snapshot.defs;
		self.runtime = snapshot.runtime;
		let journal = self.journal.take();
		for op in unacked {
			if let Err(error) = self.apply(op.clone()) {
				tracing::debug!(%error, "replaying a Carly schedule op");
			}
		}
		self.journal = journal;
		self.initialize(stencil_time::clock::now());
	}

	/// Applies a mirror's `op`. An upsert keeps its id when that id is free
	/// or names a task of the same window, and gets a new one otherwise.
	pub fn apply(&mut self, op: Op) -> Result<(), ScheduleError> {
		match op {
			Op::Upsert(mut task) => {
				let _lock = self.write_lock()?;
				self.refresh(true)?;
				if self
					.defs
					.tasks
					.iter()
					.any(|item| item.id == task.id && item.window != task.window)
				{
					task.id = TaskId::NEW;
				}
				self.put(task, true).map(drop)
			},
			op => self.update(op),
		}
	}

	/// Journals `op` when a mirror.
	fn journal(&mut self, op: impl FnOnce() -> Op) {
		if let Some(journal) = &mut self.journal {
			journal.push(op());
		}
	}

	// All owners share the runtime file, even when their window leases differ.
	// Serialize read-modify-write, not only the final rename.
	fn write_lock(&self) -> Result<Option<fs::File>, ScheduleError> {
		#[cfg(native)]
		{
			use std::time::{Duration, Instant};

			/// How long a window waits for its own writer, then for another
			/// owner's lock.
			const WAIT: Duration = Duration::from_secs(2);

			if !self.settle(WAIT) {
				return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
			}
			let path = if self.runs_path.is_empty() {
				&self.defs_path
			} else {
				&self.runs_path
			};
			if !path.is_empty() {
				let path = path.with_added_extension("lock");
				if let Some(parent) = path.parent().filter(|parent| !parent.is_empty()) {
					fs::create_dir_all(parent)?;
				}
				let lock = fs::OpenOptions::new()
					.create(true)
					.truncate(false)
					.write(true)
					.open(path)?;
				let locked = if self.writer.is_some() {
					let deadline = Instant::now() + WAIT;
					loop {
						match lock.try_lock() {
							Ok(()) => break Ok(()),
							Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
								std::thread::sleep(Duration::from_millis(5));
							},
							Err(fs::TryLockError::WouldBlock) => {
								return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
							},
							Err(fs::TryLockError::Error(error)) => break Err(error),
						}
					}
				} else {
					lock.lock()
				};
				// Some filesystems have no locks: save without one there.
				if let Err(error) = locked {
					tracing::warn!(%error, "locking Carly schedule");
					return Ok(None);
				}
				return Ok(Some(lock));
			}
		}
		Ok(None)
	}

	fn update(&mut self, op: Op) -> Result<(), ScheduleError> {
		#[cfg(native)]
		if let Some(writer) = &self.writer {
			self.validate_update(&op)?;
			writer
				.enqueue(&self.defs_path, &self.runs_path, self.heartbeat, op.clone())
				.inspect_err(|error| tracing::warn!(%error, "starting Carly schedule write"))?;
			// A recheck taken before this mutation cannot replace it.
			self.pending = None;
			self.update_cached(op);
			return Ok(());
		}

		let _lock = self.write_lock()?;
		self.refresh(true)?;
		self.validate_update(&op)?;
		let save = self.update_cached(op);
		if matches!(save, Save::Defs | Save::Both) {
			self.save_defs()?;
		}
		if matches!(save, Save::Runs | Save::Both) {
			self.save_runs()?;
		}
		Ok(())
	}

	fn validate_update(&self, op: &Op) -> Result<(), ScheduleError> {
		let id = match *op {
			Op::Remove(TaskId(0)) => {
				return Err(invalid(stencil_i18n::tr!("schedule_error.heartbeat_cannot_be_removed")));
			},
			Op::SetPaused(id, _)
			| Op::Remove(id)
			| Op::Defer(id, _)
			| Op::Record(id, _)
			| Op::SetState(id, _) => id,
			Op::Upsert(_) => unreachable!("upserts allocate separately"),
		};
		self.require(id)
	}

	fn update_cached(&mut self, op: Op) -> Save {
		match op {
			Op::SetPaused(id, paused) => {
				self
					.defs
					.tasks
					.iter_mut()
					.find(|task| task.id == id)
					.unwrap()
					.paused = paused;
				if !paused {
					self.runtime.entry(id).or_default().failures = 0;
				}
				self.journal(|| Op::SetPaused(id, paused));
				self.initialize(stencil_time::clock::now());
				Save::Both
			},
			Op::Remove(id) => {
				self.defs.tasks.retain(|task| task.id != id);
				self.journal(|| Op::Remove(id));
				Save::Defs
			},
			Op::Defer(id, until) => {
				self.initialize(stencil_time::clock::now());
				self.runtime.entry(id).or_default().deferred = Some(until);
				self.journal(|| Op::Defer(id, until));
				Save::Runs
			},
			Op::Record(id, run) => {
				self.journal(|| Op::Record(id, run.clone()));
				self.record_cached(id, run)
			},
			Op::SetState(id, value) => {
				if self.runtime.entry(id).or_default().state == value {
					return Save::None;
				}
				self.journal(|| Op::SetState(id, value.clone()));
				self.runtime.entry(id).or_default().state = value;
				Save::Runs
			},
			Op::Upsert(_) => unreachable!("upserts allocate separately"),
		}
	}

	fn refresh(&mut self, force: bool) -> Result<bool, ScheduleError> {
		#[cfg(native)]
		{
			self.pending = None;
		}
		let changes = Changes {
			defs: read_store(&self.defs_path, self.defs_stamp, force)?,
			runs: read_store(&self.runs_path, self.runs_stamp, force)?,
		};
		Ok(self.install(changes))
	}

	fn install(&mut self, changes: Changes) -> bool {
		let changed = changes.defs.is_some() || changes.runs.is_some();
		let mut triggers = Vec::new();
		if let Some((mut defs, defs_stamp)) = changes.defs {
			defs.tasks.sort_by_key(|task| task.id);
			if !defs.tasks.iter().any(|task| task.id == TaskId(0)) {
				defs.tasks.insert(0, heartbeat());
			}
			for task in &mut defs.tasks {
				if task.id == TaskId(0) {
					let paused = task.paused;
					*task = heartbeat();
					task.paused = paused;
				}
				let previous = self.defs.tasks.iter().find(|item| item.id == task.id);
				if previous.is_some_and(|previous| previous.when != task.when) {
					triggers.push((task.id, task.when.clone()));
				}
			}
			self.defs = defs;
			self.defs_stamp = defs_stamp;
		}
		if let Some((runtime, runs_stamp)) = changes.runs {
			self.runtime = runtime;
			for state in self.runtime.values_mut() {
				state.runs.truncate(10);
			}
			self.runs_stamp = runs_stamp;
		}
		let now = LazyCell::new(stencil_time::clock::zoned);
		for (id, when) in triggers {
			let state = self.runtime.entry(id).or_default();
			state.anchor = Some(now.timestamp());
			state.next = match when {
				When::Once(at) => Some(at),
				When::Every { from, .. } => Some(from),
				When::Daily { .. } => when.next(None, &now),
				When::On { expires, .. } => Some(expires),
				When::Heartbeat => None,
			};
			state.deferred = None;
		}
		changed
	}

	fn initialize(&mut self, now: Timestamp) {
		let zoned = LazyCell::new(|| now.to_zoned(stencil_time::clock::zone()));
		for task in &self.defs.tasks {
			let state = self.runtime.entry(task.id).or_default();
			if matches!(task.when, When::Daily { .. }) {
				let anchor = *state.anchor.get_or_insert(now);
				state.next = task.when.next(state.last.or(Some(anchor)), &zoned);
			}
			if state.next.is_none() || matches!(task.when, When::Heartbeat) {
				state.next = match task.when {
					When::On { expires, .. } => Some(expires),
					When::Heartbeat => self.heartbeat.and_then(|every| {
						state
							.last
							.map_or(Some(now), |last| last.min(now).checked_add(every).ok())
					}),
					When::Once(at) => Some(at),
					_ => task.when.next(state.last, &zoned),
				};
			}
		}
	}

	fn save_defs(&mut self) -> Result<(), ScheduleError> {
		atomic(&self.defs_path, &self.defs)?;
		self.defs_stamp = stamp(&self.defs_path);
		Ok(())
	}

	fn save_runs(&mut self) -> Result<(), ScheduleError> {
		atomic(&self.runs_path, &self.runtime)?;
		self.runs_stamp = stamp(&self.runs_path);
		Ok(())
	}

	/// Reloads externally changed files, retaining the last valid snapshot on
	/// errors.
	pub fn reload(&mut self) -> bool {
		match self.refresh(false) {
			Ok(changed) => {
				self.initialize(stencil_time::clock::now());
				changed
			},
			Err(error) => {
				tracing::warn!(%error, "reloading Carly schedule");
				false
			},
		}
	}

	/// Starts a background reload of the file-backed parts of this store.
	/// Supersedes any earlier request (e.g. one started before taking a
	/// lease). The window consumes it with [`Self::finish_recheck`] after
	/// `wake`; [`Self::checking`] allows ordinary reads to share a request.
	#[cfg(native)]
	pub fn recheck(&mut self, wake: stencil_thread::Wake) {
		if self.defs_path.is_empty() && self.runs_path.is_empty() {
			return;
		}
		self.pending = None;
		if self
			.writer
			.as_ref()
			.is_some_and(|writer| writer.queue.lock().running)
		{
			return;
		}
		let (defs, runs) = (self.defs_path.clone(), self.runs_path.clone());
		let (defs_stamp, runs_stamp) = (self.defs_stamp, self.runs_stamp);
		let (tx, rx) = flume::bounded(1);
		let read = move || {
			let changes = (|| {
				Ok(Changes {
					defs: read_store(&defs, defs_stamp, false)?,
					runs: read_store(&runs, runs_stamp, false)?,
				})
			})();
			let _ = tx.send(changes);
			wake.wake();
		};
		match stencil_thread::blocking::run(stencil_thread::Qos::Utility, read) {
			Ok(()) => self.pending = Some(rx),
			Err(error) => tracing::warn!(%error, "starting Carly schedule reload"),
		}
	}

	/// Whether an automatic firing decision still needs a fresh file read.
	pub const fn checking(&self) -> bool {
		#[cfg(native)]
		{
			self.pending.is_some()
		}
		#[cfg(wasm)]
		{
			false
		}
	}

	/// Whether queued changes are still being written, or were and the read
	/// that follows them has not started ([`Self::finish_recheck`] starts it).
	/// The cached store may miss other owners' changes until then.
	pub fn saving(&self) -> bool {
		#[cfg(native)]
		{
			self.writer.as_ref().is_some_and(|writer| {
				let queue = writer.queue.lock();
				queue.running || queue.settled
			})
		}
		#[cfg(wasm)]
		{
			false
		}
	}

	/// Waits up to `limit` for queued changes to be written; whether they
	/// were.
	#[cfg(native)]
	pub fn settle(&self, limit: std::time::Duration) -> bool {
		let Some(writer) = &self.writer else {
			return true;
		};
		let mut queue = writer.queue.lock();
		writer
			.idle
			.wait_while_for(&mut queue, |queue| queue.running, limit);
		!queue.running
	}

	/// Installs a completed recheck, returning whether it finished. A
	/// mutation or synchronous reload supersedes even an already queued
	/// result; the heartbeat is always the window's current setting.
	#[cfg(native)]
	pub fn finish_recheck(&mut self) -> bool {
		if let Some(writer) = &self.writer {
			let settled = {
				let mut queue = writer.queue.lock();
				!queue.running && std::mem::take(&mut queue.settled)
			};
			if settled {
				self.recheck(writer.wake.clone());
			}
		}
		let Some(rx) = &self.pending else {
			return false;
		};
		let changes = match rx.try_recv() {
			Ok(changes) => changes,
			Err(flume::TryRecvError::Empty) => return false,
			Err(flume::TryRecvError::Disconnected) => {
				self.pending = None;
				return true;
			},
		};
		self.pending = None;
		match changes {
			Ok(changes) => {
				self.install(changes);
				self.initialize(stencil_time::clock::now());
			},
			Err(error) => tracing::warn!(%error, "reloading Carly schedule"),
		}
		true
	}

	/// The current task definitions, including built-in heartbeat zero.
	pub fn tasks(&self) -> &[Task] {
		&self.defs.tasks
	}

	/// The last ten runs of a task, newest first, including deleted tasks'
	/// history.
	pub fn runs(&self, id: TaskId) -> &[Run] {
		self
			.runtime
			.get(&id)
			.map_or_default(|state| state.runs.as_slice())
	}

	/// The next wall-clock run, excluding event expirations and paused tasks.
	pub fn next_run(&self, id: TaskId) -> Option<Timestamp> {
		let task = self.defs.tasks.iter().find(|task| task.id == id)?;
		if task.paused
			|| matches!(task.when, When::On { .. })
			|| (matches!(task.when, When::Heartbeat) && self.heartbeat.is_none())
		{
			return None;
		}
		let state = self.runtime.get(&id)?;
		state
			.next
			.map(|next| state.deferred.map_or(next, |until| next.max(until)))
	}

	/// The latest error when the task is currently failing.
	pub fn failing(&self, id: TaskId) -> Option<std::borrow::Cow<'_, str>> {
		let state = self.runtime.get(&id)?;
		if state.failures == 0 {
			return None;
		}
		Some(
			state
				.runs
				.first()?
				.text
				.as_deref()
				.map_or_else(|| stencil_i18n::tr!("schedule.check_failed"), std::borrow::Cow::Borrowed),
		)
	}

	/// The number of consecutive failures.
	pub fn failure_count(&self, id: TaskId) -> u32 {
		self.runtime.get(&id).map_or_default(|state| state.failures)
	}

	/// The cumulative number of quiet checks, independent of the ten-run history
	/// limit.
	pub fn quiet_count(&self, id: TaskId) -> u64 {
		self.runtime.get(&id).map_or_default(|state| state.quiet)
	}

	/// The check's persisted JSON state, or null before its first update.
	pub fn state(&self, id: TaskId) -> Value {
		self
			.runtime
			.get(&id)
			.map_or(Value::Null, |state| state.state.clone())
	}

	/// Saves changed JSON state without rewriting unchanged state.
	pub fn set_state(&mut self, id: TaskId, value: Value) -> Result<(), ScheduleError> {
		self.update(Op::SetState(id, value))
	}

	fn require(&self, id: TaskId) -> Result<(), ScheduleError> {
		self
			.defs
			.tasks
			.iter()
			.any(|task| task.id == id)
			.ok_or_else(|| invalid(stencil_i18n::tr!("schedule.missing_task", id = id.0)))
	}

	/// Inserts `TaskId::NEW` or replaces an existing task without losing its
	/// history.
	///
	/// A window store waits briefly for pending writes and other owners, then
	/// returns `WouldBlock`.
	pub fn upsert(&mut self, task: Task) -> Result<TaskId, ScheduleError> {
		let _lock = self.write_lock()?;
		self.refresh(true)?;
		self.put(task, false)
	}

	/// [`Self::upsert`] on the loaded store; `free` inserts a task whose id
	/// is not taken under that id ([`Self::apply`]).
	fn put(&mut self, mut task: Task, free: bool) -> Result<TaskId, ScheduleError> {
		task.validate()?;
		if task.id == TaskId(0) {
			return Err(invalid(stencil_i18n::tr!("schedule_error.heartbeat_is_built_in")));
		}
		if let When::On { expires, .. } = task.when
			&& expires.duration_since(stencil_time::clock::now())
				> SignedDuration::from_secs(7 * 86400)
		{
			return Err(invalid(stencil_i18n::tr!("schedule_error.must_be_at_most_days")));
		}
		let taken = self.defs.tasks.iter().any(|item| item.id == task.id);
		if task.id == TaskId::NEW || (free && !taken) {
			if self
				.defs
				.tasks
				.iter()
				.filter(|task| task.id != TaskId(0))
				.count()
				>= 50
			{
				return Err(invalid(stencil_i18n::tr!("schedule_error.at_most_scheduled_tasks")));
			}
			let high = self
				.defs
				.tasks
				.iter()
				.map(|task| task.id.0)
				.max()
				.unwrap_or(0);
			if task.id == TaskId::NEW {
				let id = self.defs.next_id.max(high.saturating_add(1));
				if id == u32::MAX {
					return Err(invalid(stencil_i18n::tr!("schedule_error.task_ids_exhausted")));
				}
				task.id = TaskId(id);
			}
			self.defs.next_id = self.defs.next_id.max(task.id.0 + 1);
		} else {
			self.require(task.id)?;
		}
		let id = task.id;
		let state = self.runtime.entry(id).or_default();
		state.anchor = Some(stencil_time::clock::now());
		state.next = match task.when {
			When::Once(at) => Some(at),
			When::Every { from, .. } => Some(from),
			When::Daily { .. } => task.when.next(None, &stencil_time::clock::zoned()),
			When::On { expires, .. } => Some(expires),
			When::Heartbeat => None,
		};
		state.deferred = None;
		state.failures = 0;
		self.journal(|| Op::Upsert(task.clone()));
		if let Some(target) = self.defs.tasks.iter_mut().find(|item| item.id == id) {
			*target = task;
		} else {
			self.defs.tasks.push(task);
		}
		self.initialize(stencil_time::clock::now());
		self.save_defs()?;
		self.save_runs()?;
		Ok(id)
	}

	/// Pauses or resumes a task; resuming clears the consecutive failure
	/// counter.
	pub fn set_paused(&mut self, id: TaskId, paused: bool) -> Result<(), ScheduleError> {
		self.update(Op::SetPaused(id, paused))
	}

	/// Removes a definition while preserving its history; heartbeat zero cannot
	/// be removed.
	pub fn remove(&mut self, id: TaskId) -> Result<(), ScheduleError> {
		self.update(Op::Remove(id))
	}

	/// Completes a task by pausing its definition while preserving its settings
	/// row and history.
	pub fn complete(&mut self, id: TaskId) -> Result<(), ScheduleError> {
		self.set_paused(id, true)
	}

	/// Configures the built-in heartbeat without reading files. `None`
	/// disables its timer.
	pub fn set_heartbeat(&mut self, every: Option<SignedDuration>) {
		let every = every.filter(|every| *every > SignedDuration::ZERO);
		if self.heartbeat != every {
			self.heartbeat = every;
			self.initialize(stencil_time::clock::now());
		}
	}

	/// Defers a due task without claiming that it ran or changing its recurrence
	/// cursor.
	pub fn defer(&mut self, id: TaskId, until: Timestamp) -> Result<(), ScheduleError> {
		self.update(Op::Defer(id, until))
	}

	/// Records a run, coalesces recurrence and pauses completed or repeatedly
	/// failing tasks.
	pub fn record(&mut self, id: TaskId, run: Run) -> Result<(), ScheduleError> {
		self.update(Op::Record(id, run))
	}

	fn record_cached(&mut self, id: TaskId, run: Run) -> Save {
		let task = self
			.defs
			.tasks
			.iter_mut()
			.find(|task| task.id == id)
			.unwrap();
		let state = self.runtime.entry(id).or_default();
		state.failures = if run.outcome == Outcome::Failed {
			state.failures.saturating_add(1)
		} else {
			0
		};
		let paused = state.failures >= 3;
		let finished = run.outcome == Outcome::Missed || (task.once && run.outcome == Outcome::Said);
		if paused || finished {
			task.paused = true;
		}
		if run.outcome == Outcome::Quiet {
			state.quiet = state.quiet.saturating_add(1);
		}
		state.last = Some(run.at);
		state.deferred = None;
		state.next = match task.when {
			When::On { expires, .. } => Some(expires),
			When::Heartbeat => self
				.heartbeat
				.and_then(|every| run.at.checked_add(every).ok()),
			When::Once(at) => Some(at),
			_ => task
				.when
				.next(Some(run.at), &run.at.to_zoned(stencil_time::clock::zone())),
		};
		if state.runs.len() == 10 {
			state.runs.pop();
		}
		state.runs.insert(0, run);
		if paused || finished {
			Save::Both
		} else {
			Save::Runs
		}
	}

	/// Returns due time tasks and completes expired watches and one-shots older
	/// than twelve hours. Like every read it sees the files as last
	/// [`reload`](Self::reload)ed.
	pub fn due(&mut self, window: &str, now: Timestamp) -> Vec<TaskId> {
		self.initialize(now);
		let mut missed = Vec::new();
		let mut due = Vec::new();
		for task in &self.defs.tasks {
			if task.paused || task.window != window {
				continue;
			}
			let state = &self.runtime[&task.id];
			let next = match task.when {
				When::On { expires, .. } => {
					if expires <= now {
						missed.push(task.id);
					}
					continue;
				},
				When::Once(at) if now.duration_since(at) > SignedDuration::from_secs(12 * 3600) => {
					missed.push(task.id);
					continue;
				},
				When::Every { every, .. } if state.last.is_some_and(|last| last > now) => {
					now.checked_add(every).ok()
				},
				When::Daily { .. } if state.last.is_some_and(|last| last > now) => task
					.when
					.next(state.last, &now.to_zoned(stencil_time::clock::zone())),
				When::Heartbeat if self.heartbeat.is_none() => None,
				When::Heartbeat if state.last.is_some_and(|last| last > now) => {
					self.heartbeat.and_then(|every| now.checked_add(every).ok())
				},
				_ => state.next,
			};
			if let Some(next) = next {
				let next = state.deferred.map_or(next, |until| next.max(until));
				if next <= now {
					due.push(task.id);
				}
			}
		}
		for id in missed {
			if let Err(error) = self.record(id, Run {
				at:      now,
				outcome: Outcome::Missed,
				text:    Some(stencil_i18n::tr!("schedule.missed").into()),
			}) {
				tracing::warn!(%error, "recording missed Carly task");
			}
		}
		due.sort_unstable_by_key(|id| {
			let state = &self.runtime[id];
			state
				.next
				.map(|next| state.deferred.map_or(next, |until| next.max(until)))
		});
		due
	}

	/// The earliest timer or event expiration for an owner window.
	pub fn next_due(&self, window: &str) -> Option<Timestamp> {
		self
			.defs
			.tasks
			.iter()
			.filter(|task| task.window == window && !task.paused)
			.filter_map(|task| match task.when {
				When::On { expires, .. } => Some(expires),
				When::Heartbeat if self.heartbeat.is_none() => None,
				_ => self.next_run(task.id),
			})
			.min()
	}

	/// Counts coalesced occurrences beyond the one about to run.
	pub fn missed(&self, id: TaskId, now: Timestamp) -> u64 {
		let Some(task) = self.defs.tasks.iter().find(|task| task.id == id) else {
			return 0;
		};
		let Some(next) = self.runtime.get(&id).and_then(|state| state.next) else {
			return 0;
		};
		if next >= now {
			return 0;
		}
		let every = match task.when {
			When::Every { every, .. } => Some(every),
			When::Heartbeat => self.heartbeat,
			_ => None,
		};
		if let Some(every) = every.filter(|every| *every > SignedDuration::ZERO) {
			return u64::try_from(now.duration_since(next).as_nanos() / every.as_nanos())
				.unwrap_or(u64::MAX);
		}
		if let When::Daily { at, days } = task.when {
			let zone = stencil_time::clock::zone();
			let zoned = now.to_zoned(zone.clone());
			let start = next.to_zoned(zone.clone()).date();
			let end = zoned.date();
			let elapsed = end.duration_since(start).as_secs() / 86400;
			if elapsed <= 0 {
				return 0;
			}
			let elapsed = elapsed as u64;
			let mut count = (elapsed / 7) * u64::from(days.0.count_ones());
			for offset in 1..=(elapsed % 7) {
				if let Ok(date) = start.checked_add((offset as i64).days())
					&& days.contains(date.weekday())
				{
					count += 1;
				}
			}
			if days.contains(end.weekday())
				&& end
					.to_datetime(at)
					.to_zoned(zone)
					.is_ok_and(|at| at.timestamp() > now)
			{
				count = count.saturating_sub(1);
			}
			return count;
		}
		0
	}
}

#[cfg(native)]
impl Writer {
	fn enqueue(
		&self,
		defs: &Arc<Path>,
		runs: &Arc<Path>,
		heartbeat: Option<SignedDuration>,
		op: Op,
	) -> io::Result<()> {
		let mut queue = self.queue.lock();
		if !queue.running {
			let shared = self.queue.clone();
			let idle = self.idle.clone();
			let wake = self.wake.clone();
			let (defs, runs) = (defs.clone(), runs.clone());
			stencil_thread::blocking::run(stencil_thread::Qos::Utility, move || {
				let mut schedule = Schedule::new(defs, runs);
				loop {
					let ops = {
						let mut queue = shared.lock();
						if queue.ops.is_empty() {
							queue.running = false;
							queue.settled = true;
							idle.notify_all();
							break;
						}
						std::mem::take(&mut queue.ops)
					};
					for Write { op, heartbeat, _lease } in ops {
						schedule.heartbeat = heartbeat;
						if let Err(error) = schedule.apply(op) {
							tracing::warn!(%error, "saving Carly schedule change");
						}
					}
				}
				wake.wake();
			})?;
			queue.running = true;
		}
		queue
			.ops
			.push(Write { op, heartbeat, _lease: self.lease.clone() });
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn now() -> Zoned {
		"2026-10-03T10:00:00+02:00[Europe/Berlin]".parse().unwrap()
	}

	fn task(when: When) -> Task {
		Task {
			id: TaskId::NEW,
			title: "Test".into(),
			when,
			check: None,
			prompt: Some("Tell me".into()),
			pane: None,
			once: false,
			window: "window".into(),
			by: By::User,
			paused: false,
		}
	}

	fn memory() -> Schedule {
		Schedule::load(Path::new(""), Path::new(""))
	}

	fn run(at: Timestamp, outcome: Outcome) -> Run {
		Run { at, outcome, text: (outcome == Outcome::Failed).then(|| "bad check".into()) }
	}

	#[test]
	fn parses_all_trigger_forms() {
		let now = now();
		assert_eq!(
			When::parse("in 20m", &now).unwrap(),
			When::Once(
				now.timestamp()
					.checked_add(SignedDuration::from_mins(20))
					.unwrap()
			),
		);
		assert!(matches!(When::parse("in 2h 30m", &now).unwrap(), When::Once(_)));
		assert!(matches!(When::parse("in 1d", &now).unwrap(), When::Once(_)));
		assert!(matches!(When::parse("at 15:00", &now).unwrap(), When::Once(_)));
		let tomorrow = When::parse("at 09:00", &now)
			.unwrap()
			.next(None, &now)
			.unwrap();
		assert_eq!(
			tomorrow
				.to_zoned(now.time_zone().clone())
				.date()
				.to_string(),
			"2026-10-04"
		);
		assert!(matches!(When::parse("at 2026-10-04 09:00", &now).unwrap(), When::Once(_),));
		assert!(matches!(
			When::parse("every 30m", &now).unwrap(),
			When::Every { every, .. } if every == SignedDuration::from_mins(30),
		));
		assert!(matches!(When::parse("daily 09:00", &now).unwrap(), When::Daily {
			days: Days::ALL,
			..
		},));
		assert!(matches!(When::parse("weekdays 09:00", &now).unwrap(), When::Daily {
			days: Days::WEEKDAYS,
			..
		},));
		assert!(matches!(When::parse("mon,thu 18:30", &now).unwrap(), When::Daily {
			days: Days(9),
			..
		},));
		assert!(matches!(
			When::parse("on command_finished", &now).unwrap(),
			When::On { expires, .. }
				if expires.duration_since(now.timestamp()) == SignedDuration::from_secs(12 * 3600),
		));
		assert!(matches!(When::parse("on pane_closed expires 7d", &now).unwrap(), When::On { .. },));
		let watch = When::parse("on cwd expires 2h", &now).unwrap();
		assert_eq!(When::parse(&watch.describe(), &now).unwrap(), watch);
		assert_eq!(When::parse("heartbeat", &now).unwrap(), When::Heartbeat);
	}

	#[test]
	fn rejects_bad_grammar_and_nonpositive_or_short_intervals() {
		for text in [
			"",
			"soon",
			"in 0m",
			"in -5m",
			"in 1mo",
			"every 30s",
			"at 25:00",
			"at 2026-10-02 09:00",
			"daily nope",
			"mon,bogus 10:00",
			"on unknown",
			"on cwd expires 8d",
			"on cwd expires 0m",
		] {
			assert!(When::parse(text, &now()).is_err(), "{text}");
		}
	}

	#[test]
	fn daily_uses_compatible_spring_gap_and_runs_only_once_in_fall_fold() {
		let spring: Zoned = "2026-03-29T00:00:00+01:00[Europe/Berlin]".parse().unwrap();
		let daily = When::parse("daily 02:30", &spring).unwrap();
		let next = daily.next(None, &spring).unwrap();
		assert_eq!(next.to_string(), "2026-03-29T01:30:00Z");
		assert_eq!(next.to_zoned(spring.time_zone().clone()).time().to_string(), "03:30:00");

		let fall: Zoned = "2026-10-25T00:00:00+02:00[Europe/Berlin]".parse().unwrap();
		let first = daily.next(None, &fall).unwrap();
		assert_eq!(first.to_string(), "2026-10-25T00:30:00Z");
		let after_first = first.to_zoned(fall.time_zone().clone());
		assert_eq!(
			daily.next(Some(first), &after_first).unwrap().to_string(),
			"2026-10-26T01:30:00Z",
		);
	}

	#[test]
	fn weekday_masks_and_clock_back_respect_the_cursor() {
		let now = now();
		let weekdays = When::parse("weekdays 09:00", &now).unwrap();
		assert_eq!(
			weekdays
				.next(None, &now)
				.unwrap()
				.to_zoned(now.time_zone().clone())
				.date()
				.to_string(),
			"2026-10-05",
		);
		for (index, day) in [
			civil::Weekday::Monday,
			civil::Weekday::Tuesday,
			civil::Weekday::Wednesday,
			civil::Weekday::Thursday,
			civil::Weekday::Friday,
			civil::Weekday::Saturday,
			civil::Weekday::Sunday,
		]
		.into_iter()
		.enumerate()
		{
			assert_eq!(Days::WEEKDAYS.contains(day), index < 5);
			assert!(Days::ALL.contains(day));
		}
		let every = When::parse("every 5m", &now).unwrap();
		let future = now
			.timestamp()
			.checked_add(SignedDuration::from_secs(3600))
			.unwrap();
		assert_eq!(
			every.next(Some(future), &now).unwrap(),
			now.timestamp()
				.checked_add(SignedDuration::from_mins(5))
				.unwrap(),
		);
	}

	#[test]
	fn missed_once_and_expired_events_leave_paused_rows_and_history() {
		let now = now().timestamp();
		let mut schedule = memory();
		let old = now
			.checked_add(SignedDuration::from_secs(-13 * 3600))
			.unwrap();
		let late = now
			.checked_add(SignedDuration::from_secs(-12 * 3600))
			.unwrap();
		let missed = schedule.upsert(task(When::Once(old))).unwrap();
		let grace = schedule.upsert(task(When::Once(late))).unwrap();
		let mut event = task(When::On { event: "cwd".into(), expires: now });
		event.pane = Some(1);
		let expired = schedule.upsert(event).unwrap();
		assert_eq!(schedule.due("window", now), vec![grace]);
		for id in [missed, expired] {
			assert_eq!(schedule.runs(id)[0].outcome, Outcome::Missed);
			assert!(
				schedule
					.tasks()
					.iter()
					.find(|task| task.id == id)
					.unwrap()
					.paused
			);
		}
	}

	#[test]
	fn overdue_recurring_runs_coalesce_without_backfill() {
		let now = now().timestamp();
		let from = now.checked_add(SignedDuration::from_mins(-30)).unwrap();
		let mut schedule = memory();
		let id = schedule
			.upsert(task(When::Every { every: SignedDuration::from_mins(5), from }))
			.unwrap();
		assert_eq!(schedule.missed(id, now), 6);
		assert_eq!(schedule.due("window", now), vec![id]);
		schedule.record(id, run(now, Outcome::Quiet)).unwrap();
		assert_eq!(schedule.next_run(id), now.checked_add(SignedDuration::from_mins(5)).ok());
		assert!(schedule.due("window", now).is_empty());
	}

	#[test]
	fn daily_coalesces_from_its_persisted_anchor_without_skipping_a_late_occurrence() {
		let now = now().timestamp();
		let anchor: Timestamp = "2026-09-28T08:00:00Z".parse().unwrap();
		let mut schedule = memory();
		let id = schedule
			.upsert(task(When::Daily { at: "09:00".parse().unwrap(), days: Days::ALL }))
			.unwrap();
		schedule.runtime.get_mut(&id).unwrap().anchor = Some(anchor);
		schedule.initialize(now);
		assert_eq!(schedule.due("window", now), vec![id]);
		assert!(schedule.missed(id, now) >= 3);
		schedule.record(id, run(now, Outcome::Quiet)).unwrap();
		assert!(schedule.due("window", now).is_empty());
		assert!(schedule.next_run(id).unwrap() > now);
	}

	#[test]
	fn replacing_a_definition_keeps_history_and_rearms_the_new_trigger() {
		let now = now().timestamp();
		let mut schedule = memory();
		let id = schedule.upsert(task(When::Once(now))).unwrap();
		schedule.record(id, run(now, Outcome::Quiet)).unwrap();
		let at = now.checked_add(SignedDuration::from_secs(3600)).unwrap();
		let mut changed = task(When::Once(at));
		changed.id = id;
		schedule.upsert(changed).unwrap();
		assert_eq!(schedule.runs(id).len(), 1);
		assert_eq!(schedule.next_run(id), Some(at));
		assert!(schedule.due("window", now).is_empty());
	}

	#[test]
	fn quiet_once_checks_persist_said_finishes_and_failure_streak_pauses() {
		let now = now().timestamp();
		let mut schedule = memory();
		let mut once = task(When::Once(now));
		once.once = true;
		let id = schedule.upsert(once).unwrap();
		schedule.record(id, run(now, Outcome::Quiet)).unwrap();
		assert!(schedule.tasks().iter().any(|task| task.id == id));
		schedule
			.defer(id, now.checked_add(SignedDuration::from_mins(1)).unwrap())
			.unwrap();
		assert!(schedule.due("window", now).is_empty());
		schedule.record(id, run(now, Outcome::Said)).unwrap();
		assert!(
			schedule
				.tasks()
				.iter()
				.find(|task| task.id == id)
				.unwrap()
				.paused
		);

		let id = schedule
			.upsert(task(When::Every { every: SignedDuration::from_mins(5), from: now }))
			.unwrap();
		for _ in 0..3 {
			schedule.record(id, run(now, Outcome::Failed)).unwrap();
		}
		assert_eq!(schedule.failure_count(id), 3);
		assert_eq!(schedule.failing(id).as_deref(), Some("bad check"));
		assert!(
			schedule
				.tasks()
				.iter()
				.find(|task| task.id == id)
				.unwrap()
				.paused
		);
		schedule.set_paused(id, false).unwrap();
		assert_eq!(schedule.failure_count(id), 0);
	}

	#[test]
	fn files_round_trip_and_mutations_preserve_another_writers_definitions_and_state() {
		let dir = tempfile::tempdir().unwrap();
		let defs = dir.path().join("config").join("schedule.json");
		let runs = dir.path().join("cache").join("runs.json");
		let mut first = Schedule::load(&defs, &runs);
		let mut second = Schedule::load(&defs, &runs);
		let when = When::parse("every 5m", &now()).unwrap();
		let a = first.upsert(task(when.clone())).unwrap();
		let b = second.upsert(task(when)).unwrap();
		assert_ne!(a, b);
		first
			.set_state(a, serde_json::json!({"told": true}))
			.unwrap();
		second
			.set_state(b, serde_json::json!({"count": 4}))
			.unwrap();
		first.set_paused(a, true).unwrap();
		for index in 0..12 {
			let at = now()
				.timestamp()
				.checked_add(SignedDuration::from_secs(index))
				.unwrap();
			first.record(b, run(at, Outcome::Quiet)).unwrap();
		}
		let loaded = Schedule::load(&defs, &runs);
		assert_eq!(loaded.tasks().len(), 3);
		assert_eq!(loaded.state(a), serde_json::json!({"told": true}));
		assert_eq!(loaded.state(b), serde_json::json!({"count": 4}));
		assert_eq!(loaded.runs(b).len(), 10);
		assert_eq!(loaded.quiet_count(b), 12);
		assert!(loaded.runs(b).is_sorted_by(|x, y| x.at >= y.at));
		assert!(second.reload());
		assert!(
			second
				.tasks()
				.iter()
				.find(|task| task.id == a)
				.unwrap()
				.paused
		);
		first.remove(a).unwrap();
		let replacement = first.upsert(task(When::Once(now().timestamp()))).unwrap();
		assert!(replacement > b);
	}

	#[cfg(native)]
	#[test]
	fn queued_changes_preserve_order_and_other_windows_history() {
		use std::time::Duration;

		let dir = tempfile::tempdir().unwrap();
		let defs = dir.path().join("schedule.json");
		let runs = dir.path().join("runs.json");
		let lease_path = dir.path().join("owner.lock");
		let lease = Lease::take(&lease_path).unwrap().unwrap();
		let mut first = Schedule::load(&defs, &runs);
		let when = When::parse("every 5m", &now()).unwrap();
		let a = first.upsert(task(when.clone())).unwrap();
		let b = first
			.upsert(Task { window: "other".into(), ..task(when.clone()) })
			.unwrap();
		let mut second = Schedule::load(&defs, &runs);
		let lock = first.write_lock().unwrap().unwrap();

		let (first_tx, first_rx) = flume::bounded(1);
		let (second_tx, second_rx) = flume::bounded(1);
		first.background_writes(Some(&lease), || stencil_thread::Wake::Channel(first_tx));
		second.background_writes(None, || stencil_thread::Wake::Channel(second_tx));

		let at = now().timestamp();
		let until = at + SignedDuration::from_mins(10);
		first.record(a, run(at, Outcome::Quiet)).unwrap();
		first.defer(a, until).unwrap();
		second.record(b, run(at, Outcome::Said)).unwrap();
		assert_eq!(first.next_run(a), Some(until));
		assert!(
			matches!(first.upsert(task(when)), Err(ScheduleError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock)
		);

		drop(first);
		drop(lease);
		assert!(Lease::take(&lease_path).unwrap().is_none(), "handoff raced an unsaved run");
		drop(lock);
		first_rx.recv_timeout(Duration::from_secs(5)).unwrap();
		second_rx.recv_timeout(Duration::from_secs(5)).unwrap();

		let loaded = Schedule::load(&defs, &runs);
		assert_eq!(loaded.next_run(a), Some(until));
		assert_eq!(loaded.runs(a), [run(at, Outcome::Quiet)]);
		assert_eq!(loaded.runs(b), [run(at, Outcome::Said)]);
		assert!(Lease::take(&lease_path).unwrap().is_some(), "saving kept the old lease");
	}

	#[cfg(native)]
	#[test]
	fn a_queued_reload_cannot_undo_a_write_or_revert_heartbeat_settings() {
		let dir = tempfile::tempdir().unwrap();
		let defs = dir.path().join("schedule.json");
		let runs = dir.path().join("runs.json");
		let mut owner = Schedule::load(&defs, &runs);
		let mut other = Schedule::load(&defs, &runs);
		let id = other.upsert(task(When::Once(now().timestamp()))).unwrap();
		let ready = |schedule: &mut Schedule| {
			let (tx, rx) = flume::bounded(1);
			schedule.recheck(stencil_thread::Wake::Channel(tx));
			rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
		};

		ready(&mut owner);
		owner.set_heartbeat(Some(SignedDuration::from_mins(5)));
		assert!(owner.finish_recheck());
		assert!(owner.next_run(TaskId(0)).is_some());
		assert_eq!(owner.next_run(id), Some(now().timestamp()));

		other.set_state(id, serde_json::json!({"seen": 1})).unwrap();
		ready(&mut owner);
		// Taking over after another owner wrote needs a post-lease
		// snapshot, not the already queued result.
		other
			.set_state(id, serde_json::json!({"seen": 10}))
			.unwrap();
		ready(&mut owner);
		assert!(owner.finish_recheck());
		assert_eq!(owner.state(id)["seen"], 10);

		other
			.set_state(id, serde_json::json!({"seen": 100}))
			.unwrap();
		ready(&mut owner);
		owner.set_state(id, serde_json::json!({"seen": 2})).unwrap();
		owner.finish_recheck();
		assert_eq!(owner.state(id)["seen"], 2);
		assert_eq!(Schedule::load(&defs, &runs).state(id), owner.state(id));
	}

	#[test]
	fn bad_runtime_does_not_partially_install_a_new_definition() {
		let dir = tempfile::tempdir().unwrap();
		let defs = dir.path().join("schedule.json");
		let runs = dir.path().join("runs.json");
		let mut reader = Schedule::load(&defs, &runs);
		let mut writer = Schedule::load(&defs, &runs);
		let id = writer.upsert(task(When::Once(now().timestamp()))).unwrap();
		let good = fs::read(&runs).unwrap();
		fs::write(&runs, "{").unwrap();
		assert!(!reader.reload());
		assert!(!reader.tasks().iter().any(|t| t.id == id));
		fs::write(&runs, good).unwrap();
		assert!(reader.reload());
		assert_eq!(reader.next_run(id), Some(now().timestamp()));
	}

	#[test]
	fn store_limits_validation_and_heartbeat_protection() {
		let mut schedule = memory();
		let mut cheap = task(When::parse("every 1m", &now()).unwrap());
		assert!(schedule.upsert(cheap.clone()).is_err());
		cheap.prompt = None;
		cheap.check = Some("return function() end".into());
		assert!(schedule.upsert(cheap).is_ok());
		let mut too_long = task(When::Once(now().timestamp()));
		too_long.title = "é".repeat(61);
		assert!(schedule.upsert(too_long).is_err());
		assert!(
			schedule
				.upsert(task(When::On { event: "cwd".into(), expires: now().timestamp() }))
				.is_err()
		);
		assert!(schedule.remove(TaskId(0)).is_err());
		assert!(schedule.upsert(task(When::Heartbeat)).is_err());
		for _ in 1..50 {
			schedule
				.upsert(task(When::Once(now().timestamp())))
				.unwrap();
		}
		assert_eq!(schedule.tasks().len(), 51);
		assert!(
			schedule
				.upsert(task(When::Once(now().timestamp())))
				.is_err()
		);
		assert!(schedule.set_paused(TaskId(0), true).is_ok());
	}

	#[test]
	fn heartbeat_interval_and_disabled_timer_are_ephemeral_configuration() {
		let mut schedule = memory();
		assert_eq!(schedule.next_due(""), None);
		schedule.set_heartbeat(Some(SignedDuration::from_mins(30)));
		assert!(schedule.next_due("").is_some());
		let at = now().timestamp();
		schedule.record(TaskId(0), run(at, Outcome::Quiet)).unwrap();
		assert_eq!(schedule.next_due(""), at.checked_add(SignedDuration::from_mins(30)).ok());
		schedule.set_heartbeat(None);
		assert_eq!(schedule.next_due(""), None);
	}

	/// What a store shows of each task: its definition, runs, state and next
	/// run.
	fn shown(schedule: &Schedule) -> Vec<(Task, Vec<Run>, Value, Option<Timestamp>)> {
		schedule
			.tasks()
			.iter()
			.map(|task| {
				(
					task.clone(),
					schedule.runs(task.id).to_vec(),
					schedule.state(task.id),
					schedule.next_run(task.id),
				)
			})
			.collect()
	}

	#[test]
	fn replaying_a_mirrors_journal_reproduces_its_store() {
		let at = Timestamp::now()
			.checked_add(SignedDuration::from_hours(2))
			.unwrap();
		let mut mirror = Schedule::mirror();
		let first = mirror.upsert(task(When::Once(at))).unwrap();
		let second = mirror
			.upsert(task(When::Every { every: SignedDuration::from_mins(30), from: at }))
			.unwrap();
		let third = mirror.upsert(task(When::Once(at))).unwrap();
		mirror
			.set_state(first, serde_json::json!({ "seen": 2 }))
			.unwrap();
		mirror.record(second, run(at, Outcome::Said)).unwrap();
		mirror
			.defer(first, at.checked_add(SignedDuration::from_mins(5)).unwrap())
			.unwrap();
		mirror.set_paused(second, true).unwrap();
		mirror.remove(third).unwrap();
		let journal = mirror.take_journal();
		assert_eq!(journal.len(), 8, "{journal:?}");
		assert!(mirror.take_journal().is_empty());

		let mut host = memory();
		for op in journal {
			host.apply(op).unwrap();
		}
		assert_eq!(shown(&host), shown(&mirror));
		assert!(host.take_journal().is_empty(), "the host journals nothing");
	}

	#[test]
	fn an_upsert_of_a_task_the_host_gave_another_window_gets_a_new_id() {
		let at = Timestamp::now()
			.checked_add(SignedDuration::from_hours(2))
			.unwrap();
		let mut host = memory();
		let mut other = task(When::Once(at));
		other.window = String::from("other");
		let taken = host.upsert(other).unwrap();
		let mut mine = task(When::Once(at));
		mine.id = taken;
		host.apply(Op::Upsert(mine)).unwrap();
		assert_eq!(host.tasks().len(), 3);
		assert!(
			host
				.tasks()
				.iter()
				.any(|t| t.id != taken && t.window == "window")
		);
	}

	#[test]
	fn adopt_takes_the_snapshot_and_replays_unacknowledged_ops() {
		let at = Timestamp::now()
			.checked_add(SignedDuration::from_hours(2))
			.unwrap();
		let mut host = memory();
		let hosted = host.upsert(task(When::Once(at))).unwrap();
		let mut mirror = Schedule::mirror();
		mirror.adopt(host.snapshot(), &[]);
		assert_eq!(shown(&mirror), shown(&host));

		// The mirror adds a task the host has not applied yet; the host's
		// next snapshot misses it, and adopting keeps it.
		let mut late = task(When::Once(at));
		late.title = String::from("Late");
		mirror.upsert(late).unwrap();
		let unacked = mirror.take_journal();
		host.set_paused(hosted, true).unwrap();
		mirror.adopt(host.snapshot(), &unacked);
		assert!(mirror.take_journal().is_empty(), "replays are not journaled again");
		assert!(mirror.tasks().iter().any(|t| t.title == "Late"));
		assert!(mirror.tasks().iter().any(|t| t.id == hosted && t.paused));
	}

	#[test]
	#[cfg(native)]
	fn the_lease_is_exclusive_across_two_handles_on_one_path() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("owners").join("main.lock");
		let held = Lease::take(&path).unwrap();
		assert!(held.is_some());
		assert!(Lease::take(&path).unwrap().is_none());
		drop(held);
		assert!(Lease::take(&path).unwrap().is_some());
	}
}
