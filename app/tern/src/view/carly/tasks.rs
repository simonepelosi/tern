//! Persistent window-owned Carly tasks and isolated synchronous Lua checks.
//!
//! An in-process Carly's schedule is this machine's files, its tasks fired
//! by the window holding its key's lease file. A hosted Carly's lives on her
//! host: the window keeps a mirror ([`Schedule::mirror`]) whose changes go
//! to the host ([`flush`]) and which takes the host's schedule as it comes
//! back ([`adopt`]); the window fires its key's tasks while the host says it
//! holds the lease. A browser tab runs no Luau: a task with a check skips.

use std::{
	borrow::Cow,
	cell::{RefCell, RefMut},
	collections::HashSet,
	fmt::Write as _,
	hash::{Hash, Hasher},
	path::Path,
	time::Duration,
};

use jiff::{SignedDuration, Timestamp, ToSpan};
#[cfg(native)]
use mlua::{Function, Value};
use serde_json::{Value as Json, json};
use stencil_hash::HashMap;
#[cfg(native)]
use tern_carly::schedule::Lease;
use tern_carly::schedule::{By, Outcome, Run, Schedule, Task, TaskId, When};
#[cfg(native)]
use tern_plugins::{
	api::json::{from_json, to_json_at},
	clock::Clock,
	vm::{Context, Owner, Profile, Setup, Vm},
};
use web_time::Instant;

use super::{Tern, brain::Brain, tools};
use crate::plugins::{
	Event,
	ops::{app_id, lua_id},
};
#[cfg(native)]
use crate::plugins::{cx, ops::Caller};

const MAX_NAP: Duration = Duration::from_mins(5);
const RETRY: Duration = Duration::from_mins(1);
/// How often a window without its key's lease looks again while a task of
/// that key is due: the holder fires it, and this window takes over within
/// this once the holder closes.
const LEASE_RETRY: Duration = Duration::from_mins(1);
#[cfg(native)]
const CHECK_LIMIT: Duration = Duration::from_millis(50);
/// How long reads trust the schedule files' last check before requesting
/// another in the background.
#[cfg(native)]
const RECHECK: Duration = Duration::from_secs(1);
/// What a check's run records where Luau doesn't run.
#[cfg(wasm)]
const NO_CHECKS: &str = "Luau checks run in Tern on the desktop or iOS";

/// Window-local compiled checks and the shared persistent schedule.
#[derive(Default)]
pub struct State {
	store:   RefCell<Option<Schedule>>,
	/// When `store` last checked its files ([`RECHECK`]).
	#[cfg(native)]
	checked: std::cell::Cell<Option<Instant>>,
	/// Window events received while checking for externally edited watches.
	waiting: Vec<Event>,
	#[cfg(native)]
	checks:  HashMap<TaskId, Check>,
	pending: HashMap<TaskId, String>,
	retries: HashMap<TaskId, Instant>,
	resumed: HashSet<TaskId>,
	running: HashSet<TaskId>,
	/// Whether the last [`leased`] found this window firing its key's tasks,
	/// for [`due`], which doesn't try to take the lease.
	owner:   bool,
	/// The window key whose tasks this window fires, with its lease.
	#[cfg(native)]
	lease:   Option<(String, FileLease)>,
}

#[cfg(native)]
enum FileLease {
	Held { lock: Lease },
	Retry { at: Instant, owner: bool },
	Checking(flume::Receiver<std::io::Result<Option<Lease>>>),
}

/// Whether Carly runs on her host, which keeps the schedule.
fn hosted(app: &Tern) -> bool {
	app.carly.brain.as_ref().and_then(Brain::host).is_some()
}

/// Whether this window holds its key's lease, taking it when free: only the
/// holder fires the key's tasks. A hosted Carly holds it on her host; a
/// window without a cache folder (or an ephemeral one) fires its own.
fn leased(app: &mut Tern) -> bool {
	let owner = if let Some(host) = app.carly.brain.as_ref().and_then(Brain::host) {
		host.leased()
	} else {
		app.session.ephemeral() || file_lease(app)
	};
	app.carly.tasks.owner = owner;
	owner
}

/// Takes this machine's lease file for the window's key ([`leased`]).
#[cfg(native)]
fn file_lease(app: &mut Tern) -> bool {
	let key = app.session.window_key();
	let lease = app
		.carly
		.tasks
		.lease
		.as_ref()
		.filter(|(held, _)| held == key);
	let now = Instant::now();
	let result = match lease.map(|(_, lease)| lease) {
		Some(FileLease::Held { .. }) => return true,
		Some(FileLease::Retry { at, owner }) if now < *at => return *owner,
		Some(FileLease::Checking(rx)) => match rx.try_recv() {
			Ok(result) => result,
			Err(flume::TryRecvError::Empty) => return false,
			Err(flume::TryRecvError::Disconnected) => {
				app.carly.tasks.lease = None;
				return false;
			},
		},
		previous => {
			let retry = previous.is_some();
			app.carly.tasks.lease = None;
			let Some(cache) = stencil_os::user::Env::current().cache_dir("Tern") else {
				return true;
			};
			let name = if key.is_empty() { "main" } else { key };
			let path = cache.join("carly/owners").join(format!("{name}.lock"));
			if retry {
				let (tx, rx) = flume::bounded(1);
				let wake = app.service_wake(super::Capability::Carly);
				let job = move || {
					if tx.send(Lease::take(&path)).is_ok() {
						wake.wake();
					}
				};
				match stencil_thread::blocking::run(stencil_thread::Qos::Utility, job) {
					Ok(()) => {
						app.carly.tasks.lease = Some((key.to_owned(), FileLease::Checking(rx)));
						return false;
					},
					Err(error) => {
						tracing::warn!(%error, "starting Carly lease check");
						app.carly.tasks.lease = Some((key.to_owned(), FileLease::Retry {
							at:    now + RECHECK,
							owner: false,
						}));
						return false;
					},
				}
			}
			// Establish ownership alongside the initial authoritative load.
			Lease::take(&path)
		},
	};
	let (state, owner) = match result {
		Ok(Some(lock)) => {
			// A prior holder could have completed a task right before giving
			// up its lock. Don't fire from a snapshot taken before handoff.
			if let Some(schedule) = app.carly.tasks.store.borrow_mut().as_mut() {
				schedule.recheck(app.service_wake(super::Capability::Carly));
			}
			(FileLease::Held { lock }, true)
		},
		Ok(None) => (FileLease::Retry { at: now + RECHECK, owner: false }, false),
		Err(error) => {
			tracing::warn!(%error, "taking the Carly tasks lease");
			(FileLease::Retry { at: now + RECHECK, owner: true }, true)
		},
	};
	app.carly.tasks.lease = Some((key.to_owned(), state));
	owner
}

/// A browser tab has no lease file: before its hosted Carly exists, it
/// fires nothing.
#[cfg(wasm)]
const fn file_lease(_: &Tern) -> bool {
	false
}

/// A task's compiled check.
#[cfg(native)]
struct Check {
	source: String,
	vm:     Vm,
	func:   Function,
}

/// One Settings row, with its newest-first run history.
pub struct TaskRow {
	/// Stable task identity; zero is the heartbeat.
	pub id:          TaskId,
	/// The short display title.
	pub title:       String,
	/// Who created the task.
	pub by:          String,
	/// Human-readable trigger.
	pub trigger:     String,
	/// The next run, when timed.
	pub next:        Option<String>,
	/// Paused, failing or waiting status.
	pub state:       Option<String>,
	/// The most recent run summary.
	pub last:        Option<String>,
	/// Up to ten recent run summaries.
	pub runs:        Vec<String>,
	/// Whether its owner is this window.
	pub window_here: bool,
	/// The persistent owner window key.
	pub window:      String,
	/// The check's source.
	pub check:       Option<String>,
	/// The escalation instructions.
	pub prompt:      Option<String>,
	/// The editable trigger grammar.
	pub when:        String,
	/// Whether the task is paused.
	pub paused:      bool,
}

/// Editable task fields from Settings.
pub struct TaskEdit {
	/// The short display title.
	pub title:  String,
	/// The trigger grammar.
	pub when:   String,
	/// Optional model instructions.
	pub prompt: Option<String>,
	/// Optional deterministic Luau check.
	pub check:  Option<String>,
}

/// Display the cached snapshot while checking for edits and saving changes.
fn store(app: &Tern) -> RefMut<'_, Schedule> {
	let tasks = &app.carly.tasks;
	let mut slot = tasks.store.borrow_mut();
	if slot.is_none() {
		*slot = Some(if hosted(app) {
			Schedule::mirror()
		} else if app.session.ephemeral() {
			Schedule::load(Path::new(""), Path::new(""))
		} else {
			let defs = super::workspace().map(|p| p.join("schedule.json"));
			let runs = stencil_os::user::Env::current()
				.cache_dir("Tern")
				.map(|p| p.join("carly/runs.json"));
			let schedule = Schedule::load(
				defs.as_deref().unwrap_or_else(|| Path::new("")),
				runs.as_deref().unwrap_or_else(|| Path::new("")),
			);
			#[cfg(native)]
			tasks.checked.set(Some(Instant::now()));
			schedule
		});
	}
	#[cfg(native)]
	if let Some(store) = slot.as_mut() {
		let lease = match &tasks.lease {
			Some((key, FileLease::Held { lock })) if key == app.session.window_key() => Some(lock),
			_ => None,
		};
		store.background_writes(lease, || app.service_wake(super::Capability::Carly));
		if store.finish_recheck() {
			tasks.checked.set(Some(Instant::now()));
		} else if !store.checking()
			&& tasks
				.checked
				.get()
				.is_some_and(|at| at.elapsed() >= RECHECK)
		{
			store.recheck(app.service_wake(super::Capability::Carly));
			tasks.checked.set(Some(Instant::now()));
		}
	}
	RefMut::map(slot, |slot| slot.as_mut().expect("initialized schedule"))
}

/// A one-shot Lua query or user action cannot be repainted when a check
/// lands. Resolve any outstanding read before returning or acting on a task.
fn current(app: &Tern) -> RefMut<'_, Schedule> {
	let mut schedule = store(app);
	if schedule.checking() {
		schedule.reload();
	}
	schedule
}

fn creator(by: &By) -> String {
	match by {
		By::Carly => stencil_i18n::tr!("files_carly.carly_tasks.carly").into_owned(),
		By::User => stencil_i18n::tr!("files_carly.carly_tasks.you").into_owned(),
		By::Plugin(id) => format!("Plugin {id}"),
		By::Heartbeat => stencil_i18n::tr!("files_carly.carly_tasks.built_in").into_owned(),
	}
}

fn summary(run: &Run) -> String {
	let outcome = format!("{:?}", run.outcome).to_lowercase();
	let time = run
		.at
		.to_zoned(stencil_time::clock::zone())
		.time()
		.strftime("%H:%M");
	match run.text.as_deref() {
		Some(text) => format!("{time} · {outcome}: {}", super::clip(text, 120)),
		None => format!("{time} · {outcome}"),
	}
}

fn local_time(at: Timestamp) -> String {
	let now = stencil_time::clock::zoned();
	let at = at.to_zoned(now.time_zone().clone());
	let day = if at.date() == now.date() {
		String::from("today")
	} else if now.date().checked_add(1.days()).ok() == Some(at.date()) {
		String::from("tomorrow")
	} else {
		at.strftime("%b %-d").to_string()
	};
	format!("{day} {}", at.strftime("%H:%M"))
}

fn trigger(app: &Tern, task: &Task) -> String {
	match &task.when {
		When::Heartbeat if app.session.settings.carly.heartbeat == 0 => {
			stencil_i18n::tr!("files_carly.carly_tasks.off").into_owned()
		},
		When::Heartbeat => format!("Every {} min", app.session.settings.carly.heartbeat.max(5)),
		When::Once(at) => format!("At {}", local_time(*at)),
		When::Every { every, .. } if every.as_secs() % 60 == 0 => {
			format!("Every {} min", every.as_secs() / 60)
		},
		When::Every { every, .. } => format!("Every {every:#}"),
		When::Daily { at, days } => {
			let days = if *days == tern_carly::schedule::Days::ALL {
				stencil_i18n::tr!("files_carly.carly_tasks.daily").into_owned()
			} else if *days == tern_carly::schedule::Days::WEEKDAYS {
				stencil_i18n::tr!("files_carly.carly_tasks.weekdays").into_owned()
			} else {
				task
					.when
					.describe()
					.split(' ')
					.next()
					.unwrap_or_default()
					.to_owned()
			};
			format!("{days} {}", at.strftime("%H:%M"))
		},
		When::On { event, expires } => {
			let event = match (event.as_str(), task.pane) {
				("command_finished", Some(pane)) => {
					format!("block {} finishes a command", lua_id(pane))
				},
				("agent_finished", Some(pane)) => {
					format!("agent {} finishes", lua_id(pane))
				},
				_ => event.replace('_', " "),
			};
			format!("When {event} · watching, expires {}", local_time(*expires))
		},
	}
}

/// Lists tasks for Settings, with the heartbeat first.
pub fn rows(app: &Tern) -> Vec<TaskRow> {
	let store = store(app);
	store
		.tasks()
		.iter()
		.map(|task| {
			let window_here = task.window == app.session.window_key();
			let runs: Vec<_> = store.runs(task.id).iter().map(summary).collect();
			TaskRow {
				id: task.id,
				title: task.title.clone(),
				by: creator(&task.by),
				trigger: trigger(app, task),
				next: store.next_run(task.id).map(local_time),
				state: if let Some(why) = store.failing(task.id) {
					Some(format!("Failing: {why}"))
				} else if task.paused {
					Some(stencil_i18n::tr!("files_carly.carly_tasks.paused").into_owned())
				} else if let Some(window) = away(app, task) {
					Some(format!("Waiting for window {window}"))
				} else {
					None
				},
				last: latest(&store, task),
				runs,
				window_here,
				window: task.window.clone(),
				check: task.check.clone(),
				prompt: task.prompt.clone(),
				when: task.when.describe(),
				paused: task.paused,
			}
		})
		.collect()
}

/// The window that fires `task` (`1` for the first) while that window is
/// closed, so the task waits for it.
fn away<'a>(app: &Tern, task: &'a Task) -> Option<&'a str> {
	let here = task.window == app.session.window_key();
	(!here && !super::super::windows::is_open_key(&task.window)).then_some(
		if task.window.is_empty() {
			"1"
		} else {
			&task.window
		},
	)
}

/// `task`'s latest run as one line (`14:02 · quiet`); a quiet check counts
/// its quiet runs instead.
fn latest(store: &Schedule, task: &Task) -> Option<String> {
	store.runs(task.id).first().map(|run| {
		if run.outcome == Outcome::Quiet && task.check.is_some() {
			format!("quiet · checked {}×", store.quiet_count(task.id))
		} else {
			summary(run)
		}
	})
}

/// One task as the Notification Center's Scheduled section lists it
/// ([`plans`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
	/// The task.
	pub id:      TaskId,
	/// Its short title.
	pub title:   String,
	/// Its trigger as Settings words it (`Every 15 min`).
	trigger:     String,
	/// Its next run in local time, when the task can run.
	pub next:    Option<String>,
	/// It waits for an event rather than a time.
	pub watch:   bool,
	/// Paused, by hand or after failing three times running.
	pub paused:  bool,
	/// Carly is running it now.
	pub running: bool,
	/// Why its latest runs failed, while they do.
	pub failing: Option<String>,
	/// The closed window it waits for ([`away`]).
	away:        Option<String>,
	/// Its latest run ([`latest`]).
	pub last:    Option<String>,
}

impl Plan {
	/// The state or trigger shown under the task's title in the bell.
	pub fn detail(&self) -> Cow<'_, str> {
		if self.running {
			stencil_i18n::tr!("phone.inbox.carly_running")
		} else if let Some(error) = &self.failing {
			Cow::Owned(stencil_i18n::tr!("phone.inbox.carly_task_failed", error = error))
		} else if self.paused {
			stencil_i18n::tr!("files_carly.carly_tasks.paused")
		} else if let Some(window) = &self.away {
			Cow::Owned(stencil_i18n::tr!("phone.inbox.carly_waits_for_window", window = window))
		} else {
			Cow::Borrowed(&self.trigger)
		}
	}
}

/// Carly's tasks for the bell, her heartbeat left out. Timed runs come first
/// in chronological order, watches and blocked tasks after, paused ones last.
pub fn plans(app: &Tern) -> Vec<Plan> {
	let store = store(app);
	let mut plans: Vec<_> = store
		.tasks()
		.iter()
		.filter(|task| task.id != TaskId(0))
		.map(|task| {
			let away = away(app, task);
			let running = app.carly.tasks.running.contains(&task.id);
			let next = if away.is_none() && !running {
				store.next_run(task.id)
			} else {
				None
			};
			((task.paused, next.is_none(), next, task.id), task, away, running)
		})
		.collect();
	plans.sort_unstable_by_key(|(key, ..)| *key);
	plans
		.into_iter()
		.map(|((_, _, next, _), task, away, running)| Plan {
			id: task.id,
			title: task.title.clone(),
			trigger: if next.is_some() && matches!(task.when, When::Once(_)) {
				String::new()
			} else {
				trigger(app, task)
			},
			next: next.map(local_time),
			watch: matches!(task.when, When::On { .. }),
			paused: task.paused,
			running,
			failing: store.failing(task.id).map(Cow::into_owned),
			away: away.map(str::to_owned),
			last: latest(&store, task),
		})
		.collect()
}

/// Fingerprints task rows to invalidate the Settings page.
pub fn digest(app: &Tern) -> u64 {
	let store = store(app);
	let mut hash = stencil_hash::hasher();
	stencil_time::clock::zoned().date().hash(&mut hash);
	for task in store.tasks() {
		task.id.hash(&mut hash);
		task.title.hash(&mut hash);
		task.window.hash(&mut hash);
		task.paused.hash(&mut hash);
		task.check.hash(&mut hash);
		task.prompt.hash(&mut hash);
		task.pane.hash(&mut hash);
		task.once.hash(&mut hash);
		std::mem::discriminant(&task.by).hash(&mut hash);
		if let By::Plugin(id) = &task.by {
			id.hash(&mut hash);
		}
		std::mem::discriminant(&task.when).hash(&mut hash);
		match &task.when {
			When::Once(at) => at.hash(&mut hash),
			When::Every { every, from } => {
				every.hash(&mut hash);
				from.hash(&mut hash);
			},
			When::Daily { at, days } => {
				at.hash(&mut hash);
				days.0.hash(&mut hash);
			},
			When::On { event, expires } => {
				event.hash(&mut hash);
				expires.hash(&mut hash);
			},
			When::Heartbeat => app.session.settings.carly.heartbeat.hash(&mut hash),
		}
		store.next_run(task.id).hash(&mut hash);
		store.failing(task.id).hash(&mut hash);
		store.quiet_count(task.id).hash(&mut hash);
		for run in store.runs(task.id) {
			run.at.hash(&mut hash);
			std::mem::discriminant(&run.outcome).hash(&mut hash);
			run.text.hash(&mut hash);
		}
	}
	hash.finish()
}

/// Returns the Lua API's task information including all windows and history.
pub fn info(app: &Tern) -> Json {
	let store = current(app);
	Json::Array(
		store
			.tasks()
			.iter()
			.map(|task| {
				let mut spec = json!({
					"id": task.id.0, "title": task.title, "when": task.when.describe(),
					"check": task.check, "prompt": task.prompt, "pane": task.pane.map(lua_id),
					"once": task.once, "window": task.window, "paused": task.paused,
					"by": match &task.by { By::Carly => String::from("carly"),
						By::User => String::from("user"), By::Heartbeat => String::from("heartbeat"),
						By::Plugin(id) => format!("plugin:{id}") },
					"next": store.next_run(task.id).map(|t| t.to_string()),
					"runs": store.runs(task.id),
				});
				if let When::On { event, expires } = &task.when {
					spec
						.as_object_mut()
						.expect("task info object")
						.remove("when");
					spec["on"] = json!(event);
					spec["expires"] = json!(expires.to_string());
				}
				spec
			})
			.collect(),
	)
}

/// The heartbeat's interval from Settings › Carly (at least five minutes;
/// `None`: off, or headless).
pub fn heartbeat(app: &Tern) -> Option<SignedDuration> {
	let minutes = app.session.settings.carly.heartbeat;
	let minutes = if minutes == 0 { 0 } else { minutes.max(5) };
	(minutes > 0 && !app.session.ephemeral())
		.then(|| SignedDuration::from_secs(i64::from(minutes) * 60))
}

/// Applies the heartbeat interval to built-in task zero.
pub fn configure(app: &mut Tern) {
	leased(app);
	let every = heartbeat(app);
	store(app).set_heartbeat(every);
}

/// Forgets the schedule loaded so far, for the next read to load it where
/// Carly now thinks (her brain changed).
pub fn reload(app: &mut Tern) {
	*app.carly.tasks.store.get_mut() = None;
	#[cfg(native)]
	app.carly.tasks.checked.set(None);
	app.carly.tasks.waiting.clear();
	#[cfg(native)]
	if hosted(app) {
		app.carly.tasks.lease = None;
	}
}

/// Waits for queued task changes to reach the disk before the app quits: a
/// lost one would bring a cancelled task back or fire a recorded run again.
#[cfg(native)]
pub fn quit(app: &mut Tern) {
	if let Some(schedule) = app.carly.tasks.store.get_mut()
		&& !schedule.settle(Duration::from_secs(5))
	{
		tracing::warn!("Carly's task changes were not saved in time");
	}
}

/// Sends a hosted Carly what the window's mirror journaled.
pub fn flush(app: &mut Tern) {
	if !hosted(app) {
		return;
	}
	let ops = store(app).take_journal();
	if ops.is_empty() {
		return;
	}
	if let Some(host) = app.carly.brain.as_mut().and_then(Brain::host_mut) {
		host.schedule(ops);
	}
}

/// Takes the host's schedule into the mirror, with the ops it doesn't hold
/// yet replayed over it.
pub fn adopt(app: &mut Tern) {
	let Some((snapshot, unacked)) = app
		.carly
		.brain
		.as_mut()
		.and_then(Brain::host_mut)
		.and_then(super::brain::HostBrain::take_schedule)
	else {
		return;
	};
	store(app).adopt(snapshot, &unacked);
	let every = heartbeat(app);
	store(app).set_heartbeat(every);
	super::schedule(app);
}

/// A browser tab compiles no checks.
#[cfg(wasm)]
fn no_checks(task: &Task) -> Result<(), String> {
	match task.check {
		Some(_) => Err(format!("check: {NO_CHECKS}")),
		None => Ok(()),
	}
}

#[cfg(native)]
fn compile(app: &Tern, id: TaskId, source: &str) -> Result<Check, String> {
	let dir = super::workspace().ok_or("check: no Carly workspace")?;
	let cache = stencil_os::user::Env::current()
		.cache_dir("Tern")
		.ok_or("check: no cache directory")?;
	let vm = Vm::new(Setup {
		context: Context::Window,
		owner:   Owner {
			id: format!("schedule-{}", id.0),
			name: stencil_i18n::tr!("files_carly.carly_tasks.carly_check").into_owned(),
			dir,
			..Owner::default()
		},
		data:    cache.join("carly/checks"),
		wake:    app.service_wake(super::Capability::Carly),
		profile: Profile::Carly,
		clock:   Clock::default(),
	})
	.map_err(|why| format!("check: {why}"))?;
	let func = vm
		.call(&format!("schedule {}", id.0), CHECK_LIMIT, |lua| {
			let env = lua.create_table()?;
			let mt = lua.create_table()?;
			mt.set("__index", lua.globals())?;
			env.set_metatable(Some(mt))?;
			let tern = vm.api();
			let carly = lua.create_table()?;
			crate::plugins::install_carly_tasks(lua, &carly)?;
			carly.set_readonly(true);
			tern.set("carly", carly)?;
			tern.set_readonly(true);
			env.set("tern", tern)?;
			lua.load(source)
				.set_name(format!("=schedule {}", id.0))
				.set_environment(env)
				.eval::<Function>()
		})
		.map_err(|why| format!("check: {}", why.message))?;
	Ok(Check { source: source.to_owned(), vm, func })
}

#[cfg(native)]
fn evaluate(
	app: &mut Tern,
	check: &Check,
	id: TaskId,
	event: &Json,
	state: &Json,
) -> Result<(Json, Json), String> {
	check
		.vm
		.call(&format!("schedule {}", id.0), CHECK_LIMIT, |lua| {
			let ev = from_json(lua, event)?;
			let state = from_json(lua, state)?;
			let caller = Caller::Carly { origin: tern_carly::Origin::Task(id), turn: 0 };
			cx::scoped(lua, app, &caller, |cx| {
				let result: Value = check.func.call((ev, cx, state.clone()))?;
				if !matches!(
					result,
					Value::Nil | Value::Boolean(false) | Value::String(_) | Value::Table(_)
				) {
					return Err(mlua::Error::runtime("check: expected nil, false, string or table"));
				}
				Ok((to_json_at(&result, "check")?, to_json_at(&state, "state")?))
			})
		})
		.map_err(|why| format!("check: {}", why.message))
}

/// Validates, compiles and dry-runs a Lua task spec before persisting it.
pub fn add(app: &mut Tern, spec: Json, by: By) -> Result<TaskId, String> {
	let object = spec.as_object().ok_or("spec: expected a table")?;
	let text = |key: &str| -> Result<Option<String>, String> {
		match object.get(key) {
			None | Some(Json::Null) => Ok(None),
			Some(Json::String(text)) => Ok(Some(text.clone())),
			_ => Err(format!("{key}: expected a string")),
		}
	};
	let now = stencil_time::clock::zoned();
	let when = match (text("when")?, text("on")?) {
		(Some(_), Some(_)) => return Err(String::from("when: use either when or on, not both")),
		(Some(when), None) => When::parse(&when, &now).map_err(|why| why.to_string())?,
		(None, Some(event)) => {
			let expiry = text("expires")?.unwrap_or_else(|| String::from("12h"));
			let expires = match expiry.parse::<Timestamp>() {
				Ok(at) => at,
				Err(_) => now
					.timestamp()
					.checked_add(
						expiry
							.parse::<SignedDuration>()
							.map_err(|why| format!("expires: {why}"))?,
					)
					.map_err(|why| why.to_string())?,
			};
			if expires <= now.timestamp()
				|| expires.duration_since(now.timestamp()) > SignedDuration::from_secs(604_800)
			{
				return Err(String::from("expires: must be in the next seven days"));
			}
			When::On { event, expires }
		},
		_ => return Err(String::from("when: expected when or on")),
	};
	let id = match object.get("id") {
		None => TaskId(u32::MAX),
		Some(value) => TaskId(
			u32::try_from(value.as_u64().ok_or("id: expected an integer")?)
				.map_err(|_| "id: out of range")?,
		),
	};
	if id == TaskId(0) {
		return Err(
			stencil_i18n::tr!("files_carly.carly_tasks.id_heartbeat_is_edited_in_settings")
				.into_owned(),
		);
	}
	let boolean = |key: &str, default: bool| -> Result<bool, String> {
		object.get(key).map_or(Ok(default), |v| {
			v.as_bool()
				.ok_or_else(|| format!("{key}: expected a boolean"))
		})
	};
	let pane = object
		.get("pane")
		.filter(|v| !v.is_null())
		.map(|v| v.as_i64().map(app_id).ok_or("pane: expected an integer"))
		.transpose()?;
	prompt_events(app, &when, pane)?;
	let task = Task {
		id,
		title: text("title")?.ok_or("title: required")?,
		once: boolean("once", matches!(when, When::Once(_) | When::On { .. }))?,
		when,
		check: text("check")?,
		prompt: text("prompt")?,
		pane,
		window: app.session.window_key().to_owned(),
		by,
		paused: boolean("paused", false)?,
	};
	task.validate().map_err(|why| why.to_string())?;
	#[cfg(native)]
	let initial = if let Some(source) = &task.check {
		let check = compile(app, id, source)?;
		Some(evaluate(app, &check, id, &json!({"ev":"dry_run"}), &json!({}))?.1)
	} else {
		None
	};
	#[cfg(wasm)]
	let initial: Option<Json> = {
		no_checks(&task)?;
		None
	};
	drain_events(app);
	let id = store(app).upsert(task).map_err(|why| why.to_string())?;
	if let Some(state) = initial {
		store(app)
			.set_state(id, state)
			.map_err(|why| why.to_string())?;
	}
	#[cfg(native)]
	app.carly.tasks.checks.remove(&id);
	app.carly.tasks.pending.remove(&id);
	app.carly.tasks.retries.remove(&id);
	app.carly.tasks.resumed.remove(&id);
	super::schedule(app);
	Ok(id)
}

/// Refuses a watch for a shell prompt's events (`command_started`,
/// `command_finished`) on a block that runs its program directly (an agent
/// block, a launched command): no prompt there sends them, so it would never
/// fire. An agent's end comes as `agent_finished`.
fn prompt_events(app: &Tern, when: &When, pane: Option<u64>) -> Result<(), String> {
	let (When::On { event, .. }, Some(pane)) = (when, pane) else {
		return Ok(());
	};
	let Some(block) = app.session.pane(pane) else {
		return Ok(());
	};
	if !matches!(event.as_str(), "command_started" | "command_finished")
		|| block.agent.command.is_none()
	{
		return Ok(());
	}
	let id = lua_id(pane);
	let mut why = format!(
		"on: block {id} runs its program directly, not at a shell prompt, so it sends no {event}"
	);
	if block.is_agent() {
		let _ = write!(
			why,
			"; for its end use cx.agents:get({id}):tocarly('finished', message), whose result says \
			 exited or closed"
		);
	}
	Err(why)
}

/// Edits a task using the same validation and dry run as Lua creation.
pub fn edit(app: &mut Tern, id: TaskId, edit: TaskEdit) -> Result<(), String> {
	drain_events(app);
	let old = current(app)
		.tasks()
		.iter()
		.find(|t| t.id == id)
		.cloned()
		.ok_or("id: task not found")?;
	#[cfg(wasm)]
	let had = old.check.clone();
	let mut task = old;
	task.title = edit.title;
	if edit.when != task.when.describe() {
		task.when =
			When::parse(&edit.when, &stencil_time::clock::zoned()).map_err(|why| why.to_string())?;
	}
	task.check = edit.check;
	task.prompt = edit.prompt;
	task.validate().map_err(|why| why.to_string())?;
	#[cfg(native)]
	if let Some(source) = &task.check {
		let check = compile(app, id, source)?;
		let state = store(app).state(id);
		let state = if state.is_null() { json!({}) } else { state };
		evaluate(app, &check, id, &json!({"ev":"dry_run"}), &state)?;
	}
	// A check written elsewhere stays as it is; a new one can't dry-run here.
	#[cfg(wasm)]
	if task.check != had {
		no_checks(&task)?;
	}
	store(app).upsert(task).map_err(|why| why.to_string())?;
	#[cfg(native)]
	app.carly.tasks.checks.remove(&id);
	app.carly.tasks.pending.remove(&id);
	app.carly.tasks.retries.remove(&id);
	super::schedule(app);
	Ok(())
}

/// Pauses or resumes a task and re-arms this window's timer.
pub fn set_paused(app: &mut Tern, id: TaskId, paused: bool) {
	drain_events(app);
	if let Err(why) = store(app).set_paused(id, paused) {
		tracing::warn!(%why, "task pause failed");
	}
	app.carly.tasks.pending.remove(&id);
	app.carly.tasks.retries.remove(&id);
	if !paused {
		app.carly.tasks.resumed.remove(&id);
	}
	super::schedule(app);
}

/// Removes a task; heartbeat zero cannot be removed.
pub fn remove(app: &mut Tern, id: TaskId) {
	cancel(app, id);
}

/// Cancels a task, returning false for missing tasks or heartbeat zero.
pub fn cancel(app: &mut Tern, id: TaskId) -> bool {
	drain_events(app);
	let removed = store(app).remove(id).is_ok();
	if removed {
		#[cfg(native)]
		app.carly.tasks.checks.remove(&id);
		app.carly.tasks.pending.remove(&id);
		app.carly.tasks.retries.remove(&id);
	}
	super::schedule(app);
	removed
}

/// Records a heartbeat skipped for an empty checklist
/// ([`tern_carly::Event::Skipped`]).
pub fn skipped(app: &mut Tern, id: TaskId) {
	app.carly.tasks.running.remove(&id);
	let _ = store(app).record(id, Run {
		at:      stencil_time::clock::now(),
		outcome: Outcome::Skipped,
		text:    None,
	});
}

/// Finishes a model task and records its outcome.
pub fn finished(app: &mut Tern, id: TaskId, text: &str, error: Option<&str>) {
	app.carly.tasks.running.remove(&id);
	let once = store(app)
		.tasks()
		.iter()
		.any(|task| task.id == id && task.once);
	let outcome = if error.is_some() {
		Outcome::Failed
	} else if tern_carly::heartbeat::is_ack(text) {
		Outcome::Quiet
	} else {
		Outcome::Said
	};
	let _ = store(app).record(id, Run {
		at: stencil_time::clock::now(),
		outcome,
		text: error
			.map(str::to_owned)
			.or_else(|| (!text.is_empty()).then(|| text.to_owned())),
	});
	if once && error.is_none() {
		let _ = store(app).complete(id);
	}
}

/// Runs a task immediately, preserving retry when Carly is occupied.
pub fn run_now(app: &mut Tern, id: TaskId) {
	drain_events(app);
	drop(current(app));
	fire(app, id, json!({"ev":"run_now"}));
	super::sync(app);
	super::schedule(app);
}

/// Runs task `id`'s check `source` on `event`, keeping its state: what it
/// returned.
#[cfg(native)]
fn check(app: &mut Tern, id: TaskId, source: &str, event: &Json) -> Result<Json, String> {
	let mut checks = std::mem::take(&mut app.carly.tasks.checks);
	let result = (|| {
		if checks.get(&id).is_none_or(|c| c.source != *source) {
			checks.insert(id, compile(app, id, source)?);
		}
		let state = store(app).state(id);
		let state = if state.is_null() { json!({}) } else { state };
		let (value, next_state) = evaluate(app, &checks[&id], id, event, &state)?;
		if next_state != state {
			store(app)
				.set_state(id, next_state)
				.map_err(|why| why.to_string())?;
		}
		Ok::<_, String>(value)
	})();
	app.carly.tasks.checks = checks;
	result
}

/// A browser tab runs no checks ([`fire`] skips their tasks first).
#[cfg(wasm)]
fn check(_: &mut Tern, _: TaskId, _: &str, _: &Json) -> Result<Json, String> {
	Err(String::from(NO_CHECKS))
}

fn fire(app: &mut Tern, id: TaskId, event: Json) {
	if app.carly.tasks.running.contains(&id) || !leased(app) {
		return;
	}
	app.carly.tasks.retries.remove(&id);
	let Some(task) = store(app).tasks().iter().find(|t| t.id == id).cloned() else {
		return;
	};
	if task.window != app.session.window_key() || task.paused {
		return;
	}
	if matches!(task.when, When::On {expires, ..} if expires <= stencil_time::clock::now()) {
		let _ = store(app).record(id, Run {
			at:      stencil_time::clock::now(),
			outcome: Outcome::Missed,
			text:    Some(stencil_i18n::tr!("files_carly.carly_tasks.watch_expired").into_owned()),
		});
		return;
	}
	// A browser tab runs no Luau: the run skips (not a failure, so the task
	// doesn't pause) and waits for its next occurrence.
	#[cfg(wasm)]
	if task.check.is_some() && !app.carly.tasks.pending.contains_key(&id) {
		let _ = store(app).record(id, Run {
			at:      stencil_time::clock::now(),
			outcome: Outcome::Skipped,
			text:    Some(String::from(NO_CHECKS)),
		});
		if task.once {
			let _ = store(app).complete(id);
		}
		return;
	}
	let result = if let Some(text) = app.carly.tasks.pending.remove(&id) {
		Some(text)
	} else if let Some(source) = &task.check {
		match check(app, id, source, &event) {
			Ok(Json::Null) => {
				let _ = store(app).record(id, Run {
					at:      stencil_time::clock::now(),
					outcome: Outcome::Quiet,
					text:    None,
				});
				if matches!(task.when, When::Once(_)) {
					let _ =
						store(app).defer(id, stencil_time::clock::now() + SignedDuration::from_secs(60));
				}
				return;
			},
			Ok(Json::Bool(false)) => {
				cancel(app, id);
				return;
			},
			Ok(Json::String(text)) => Some(text),
			Ok(value) => Some(value.to_string()),
			Err(why) => {
				let _ = store(app).record(id, Run {
					at:      stencil_time::clock::now(),
					outcome: Outcome::Failed,
					text:    Some(why),
				});
				if matches!(task.when, When::Once(_)) {
					let _ =
						store(app).defer(id, stencil_time::clock::now() + SignedDuration::from_secs(60));
				}
				return;
			},
		}
	} else if matches!(&task.when, When::On { event: name, .. } if event["ev"] == name.as_str()) {
		// A watch without a check tells Carly the event that fired it.
		Some(event.to_string())
	} else {
		None
	};
	if task.check.is_some() && task.prompt.is_none() {
		let text = result.unwrap_or_default();
		super::task_alert(app, id, &task.title, &text);
		let _ = store(app).record(id, Run {
			at:      stencil_time::clock::now(),
			outcome: Outcome::Said,
			text:    Some(text),
		});
		return;
	}
	// The agent builds the heartbeat's prompt from its checklist and puts this
	// text after it ([`tern_carly::Agent::run_task`]).
	let prompt = if id != TaskId(0) {
		task.prompt.clone().unwrap_or_else(|| task.title.clone())
	} else if app.session.ephemeral() {
		stencil_i18n::tr!("files_carly.carly_tasks.run_the_heartbeat_checklist").into_owned()
	} else if app.carly.brain.is_none() {
		// No agent, so no checklist to run.
		skipped(app, id);
		return;
	} else {
		String::new()
	};
	let mut text = prompt;
	if let Some(result) = &result {
		text.push_str(if task.check.is_some() {
			"\nCheck result: "
		} else {
			"\nEvent: "
		});
		text.push_str(result);
	}
	let now = stencil_time::clock::now();
	if let When::Once(at) = task.when
		&& at < now
	{
		let _ = write!(text, "\nDue {at}, running late.");
	}
	let missed = store(app).missed(id, now);
	if missed > 0 {
		let _ = write!(text, "\nRunning late; missed {missed} scheduled runs.");
	}
	// The heartbeat reads what it checks through tools: a focused block's
	// screen would land in her conversation as if it were the task's.
	let target = if matches!(task.when, When::Heartbeat) {
		None
	} else {
		task.pane.or_else(|| app.session.focus_id())
	};
	let context = tools::context(app, target);
	let accepted = match &mut app.carly.brain {
		Some(brain) => brain.run_task(id, &task.title, &text, &context),
		None => app.session.ephemeral(),
	};
	if accepted {
		app.carly.tasks.running.insert(id);
		// Headless windows play her side: the task starts at once.
		if app.carly.brain.is_none() {
			super::apply(app, tern_carly::Event::Started(tern_carly::Origin::Task(id)));
		}
	} else {
		app.carly
			.tasks
			.pending
			.insert(id, result.unwrap_or_default());
		app.carly.tasks.retries.insert(id, Instant::now() + RETRY);
		let _ = store(app).defer(id, stencil_time::clock::now() + SignedDuration::from_secs(60));
	}
}

/// Runs due timed tasks and calls newly loaded event checks with a resume
/// event.
pub fn poll(app: &mut Tern) {
	if !leased(app) {
		app.carly.tasks.waiting.clear();
		return;
	}
	{
		let store = store(app);
		if store.checking() || store.saving() {
			return;
		}
	}
	drain_events(app);
	let now = stencil_time::clock::now();
	let expired: Vec<_> = store(app)
		.tasks()
		.iter()
		.filter(|task| {
			!task.paused
				&& task.window == app.session.window_key()
				&& match task.when {
					When::Once(at) => now.duration_since(at) > SignedDuration::from_secs(43200),
					When::On { expires, .. } => expires <= now,
					_ => false,
				}
		})
		.map(|task| task.title.clone())
		.collect();
	let mut due = store(app).due(app.session.window_key(), now);
	// A busy timer has both a wall-clock deferral and a monotonic retry.
	// Only the retry owns its pending result, even if both became due.
	due.retain(|id| !app.carly.tasks.retries.contains_key(id));
	if !expired.is_empty() {
		super::task_alert(
			app,
			TaskId(0),
			"Missed scheduled tasks",
			&format!("Missed while Tern was closed: {}", expired.join(", ")),
		);
	}
	let retry: Vec<_> = app
		.carly
		.tasks
		.retries
		.iter()
		.filter(|(_, at)| **at <= Instant::now())
		.map(|(id, _)| *id)
		.collect();
	for id in retry {
		fire(app, id, json!({"ev":"retry"}));
	}
	for id in due {
		fire(app, id, json!({"ev":"timer"}));
	}
	let events: Vec<_> = store(app)
		.tasks()
		.iter()
		.filter(|t| {
			!t.paused
				&& t.window == app.session.window_key()
				&& matches!(t.when, When::On { .. })
				// Only a check can tell whether its event came while the
				// window was away; without one, resuming would fire it.
				&& t.check.is_some()
		})
		.map(|t| t.id)
		.collect();
	for id in events {
		if app.carly.tasks.resumed.insert(id) {
			let since = store(app).runs(id).first().map(|r| r.at.to_string());
			fire(app, id, json!({"ev":"resume", "since":since}));
		}
	}
}

/// Returns a bounded monotonic wake time for wall-clock scheduling. A window
/// without its key's lease can't fire what is due, so it wakes no sooner
/// than [`LEASE_RETRY`] to try for the lease again.
pub fn due(app: &Tern) -> Option<Instant> {
	if app.session.ephemeral() {
		return None;
	}
	let now = Instant::now();
	let store = store(app);
	if store.checking() || store.saving() {
		// The read or write wakes Carly. Polling a stale, overdue cursor
		// meanwhile would arm another immediate timer on every frame.
		return None;
	}
	let next = store
		.tasks()
		.iter()
		.filter(|task| {
			!task.paused
				&& task.window == app.session.window_key()
				&& !app.carly.tasks.running.contains(&task.id)
		})
		.filter_map(|task| match task.when {
			When::On { expires, .. } => Some(expires),
			_ if app.carly.tasks.retries.contains_key(&task.id) => None,
			_ => store.next_run(task.id),
		})
		.min();
	let retry = app
		.carly
		.tasks
		.retries
		.values()
		.copied()
		.min()
		.unwrap_or(now + MAX_NAP);
	let wake = next
		.map_or(now + MAX_NAP, |at| {
			// Past times (negative) wake at once.
			let wait =
				Duration::try_from(at.duration_since(stencil_time::clock::now())).unwrap_or_default();
			now + wait.min(MAX_NAP)
		})
		.min(retry);
	Some(if app.carly.tasks.owner {
		wake
	} else {
		wake.max(now + LEASE_RETRY)
	})
}

/// Delivers the same drained window events plugins receive to task watches.
pub fn events(app: &mut Tern, events: &[Event]) {
	if events.is_empty() {
		return;
	}
	if !app.carly.tasks.waiting.is_empty() || store(app).checking() {
		app.carly.tasks.waiting.extend_from_slice(events);
		return;
	}
	deliver(app, events);
}

/// An event predating a local edit belongs to the old watches, not to
/// one the event's plugin handler is about to install. A normal poll only
/// reaches here after the check landed. If an edit gets here first it
/// already requires a synchronous read-modify-write.
fn drain_events(app: &mut Tern) {
	if app.carly.tasks.waiting.is_empty() {
		return;
	}
	if let Some(schedule) = app.carly.tasks.store.get_mut()
		&& schedule.checking()
	{
		schedule.reload();
	}
	let waiting = std::mem::take(&mut app.carly.tasks.waiting);
	deliver(app, &waiting);
}

fn deliver(app: &mut Tern, events: &[Event]) {
	let mut fired = false;
	for event in events {
		let mut payload = match event {
			Event::Focus { pane, tab } => json!({"pane":lua_id(*pane),"tab":lua_id(*tab)}),
			Event::PaneCreated { pane } | Event::PaneClosed { pane } => {
				json!({"pane":lua_id(*pane)})
			},
			Event::TabCreated { tab } | Event::TabClosed { tab } => json!({"tab":lua_id(*tab)}),
			Event::CommandStarted { pane, line, .. } => json!({"pane":lua_id(*pane),"line":line}),
			Event::CommandFinished { pane, line, status, took_ms } => {
				json!({"pane":lua_id(*pane),"line":line,"status":status,"took_ms":took_ms})
			},
			Event::Cwd { pane, path } => json!({"pane":lua_id(*pane),"path":path}),
			Event::Title { pane, title } => json!({"pane":lua_id(*pane),"title":title}),
			Event::AgentFinished { pane, end } => {
				json!({"pane":lua_id(*pane),"result":end.name()})
			},
			Event::AgentState { pane, old, new } => {
				json!({"pane":lua_id(*pane),"old":old,"new":new})
			},
			// Not an event task watches can name (`tern_carly::schedule`).
			Event::StatusChanged { .. }
			| Event::PaneExited { .. }
			| Event::PaneAlertChanged { .. }
			| Event::ReviewChanged { .. }
			| Event::GitChanged { .. }
			| Event::SettingsChanged
			| Event::FloatMoved { .. }
			| Event::SplitResized { .. }
			| Event::ZoomChanged { .. }
			| Event::SessionEnded { .. } => continue,
		};
		payload["ev"] = json!(event.name());
		let tasks: Vec<_> = store(app)
			.tasks()
			.iter()
			.filter(|t| {
				matches!(&t.when,
			When::On {event: name, ..} if name == event.name())
					&& (t.check.is_some()
						|| t.pane.is_none()
						|| payload["pane"].as_i64().map(app_id) == t.pane)
			})
			.map(|t| t.id)
			.collect();
		fired |= !tasks.is_empty();
		for id in tasks {
			fire(app, id, payload.clone());
		}
	}
	if fired {
		super::schedule(app);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::Settings};

	fn app() -> Tern {
		Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true))
	}

	fn due_task(app: &Tern) -> Task {
		Task {
			id:     TaskId::NEW,
			title:  String::from("Remind me"),
			when:   When::Once(stencil_time::clock::now()),
			check:  None,
			prompt: Some(String::from("Check the build")),
			pane:   None,
			once:   true,
			window: app.session.window_key().to_owned(),
			by:     By::User,
			paused: false,
		}
	}

	#[cfg(all(native, unix))]
	#[test]
	fn skipped_heartbeats_do_not_wait_for_schedule_io() {
		use std::{ffi::CString, fs, io::Write as _, os::unix::ffi::OsStrExt as _};

		let mut app = app();
		let dir = tempfile::tempdir().unwrap();
		let runs = dir.path().join("runs.json");
		let id = TaskId(0);
		let interval = SignedDuration::from_mins(5);
		let mut schedule = Schedule::load(Path::new(""), &runs);
		schedule.set_heartbeat(Some(interval));
		*app.carly.tasks.store.get_mut() = Some(schedule);

		let name = CString::new(runs.as_os_str().as_bytes()).unwrap();
		// SAFETY: `name` is a NUL-terminated path and lives through the call.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
		let (returned, release) = flume::bounded::<()>(1);
		let path = runs.clone();
		let disk = stencil_thread::Builder::new("slow-carly-schedule", stencil_thread::Qos::User)
			.spawn(move || {
				let in_time = release.recv_timeout(Duration::from_secs(3)).is_ok();
				let fifo = path.with_extension("fifo");
				fs::rename(&path, &fifo).unwrap();
				fs::write(&path, b"{}").unwrap();
				// Release a reader already in open(), without waiting for one.
				fs::OpenOptions::new()
					.read(true)
					.write(true)
					.open(fifo)
					.unwrap()
					.write_all(b"{}")
					.unwrap();
				in_time
			})
			.unwrap();

		super::super::apply(&mut app, tern_carly::Event::Skipped(id));
		finished(&mut app, id, "Second outcome", None);
		let _ = returned.send(());
		assert!(disk.join().unwrap(), "the window waited for Carly's run history");

		let deadline = Instant::now() + Duration::from_secs(3);
		loop {
			let schedule = store(&app);
			let persisted = Schedule::load(Path::new(""), &runs);
			if let [last, first] = persisted.runs(id) {
				assert_eq!(first.outcome, Outcome::Skipped);
				assert_eq!(last.outcome, Outcome::Said);
				assert_eq!(schedule.runs(id), [last.clone(), first.clone()]);
				assert_eq!(schedule.next_run(id), Some(last.at + interval));
				break;
			}
			assert!(Instant::now() < deadline, "Carly's run history was not saved");
			std::thread::sleep(Duration::from_millis(5));
		}
	}

	#[cfg(native)]
	#[test]
	fn a_recheck_sees_an_external_pause_without_losing_a_window_event() {
		let mut app = app();
		let dir = tempfile::tempdir().unwrap();
		let defs = dir.path().join("schedule.json");
		let runs = dir.path().join("runs.json");
		let mut schedule = Schedule::load(&defs, &runs);
		let timer = schedule.upsert(due_task(&app)).unwrap();
		let mut other = Schedule::load(&defs, &runs);
		other.set_paused(timer, true).unwrap();
		let pane = app.session.focus_id().unwrap();
		let watch = other
			.upsert(Task {
				when: When::On {
					event:   String::from("command_finished"),
					expires: stencil_time::clock::now() + SignedDuration::from_mins(5),
				},
				pane: Some(pane),
				..due_task(&app)
			})
			.unwrap();

		let (tx, rx) = flume::bounded(1);
		schedule.recheck(stencil_thread::Wake::Channel(tx));
		*app.carly.tasks.store.get_mut() = Some(schedule);
		events(&mut app, &[Event::CommandFinished {
			pane,
			status: 0,
			line: String::from("make"),
			took_ms: 10,
		}]);
		rx.recv_timeout(Duration::from_secs(5)).unwrap();
		poll(&mut app);
		assert_eq!(app.carly.turns.len(), 1);
		assert_eq!(app.carly.turns[0].task, Some(watch));
	}

	#[test]
	fn a_watch_does_not_receive_the_event_that_created_it() {
		let mut app = app();
		let pane = app.session.focus_id().unwrap();
		let event =
			Event::CommandFinished { pane, status: 0, line: String::from("make"), took_ms: 10 };
		app.carly.tasks.waiting.push(event.clone());
		let id = add(
			&mut app,
			json!({
				"title":"Next build", "on":"command_finished", "pane":lua_id(pane),
				"prompt":"Check the build",
			}),
			By::User,
		)
		.unwrap();
		poll(&mut app);
		assert!(app.carly.turns.is_empty());
		events(&mut app, &[event]);
		assert_eq!(app.carly.turns[0].task, Some(id));
	}

	#[test]
	fn a_wall_clock_jump_does_not_preempt_a_busy_tasks_retry() {
		let mut app = app();
		let id = store(&app).upsert(due_task(&app)).unwrap();
		app.carly
			.tasks
			.pending
			.insert(id, String::from("Build ready"));
		app.carly.tasks.retries.insert(id, Instant::now() + RETRY);
		poll(&mut app);
		assert!(app.carly.turns.is_empty());
		app.carly.tasks.retries.insert(id, Instant::now());
		poll(&mut app);
		assert_eq!(app.carly.turns.len(), 1);
		assert_eq!(app.carly.turns[0].task, Some(id));
	}

	#[test]
	fn headless_heartbeat_only_runs_when_the_world_explicitly_fires_it() {
		let mut app = app();
		configure(&mut app);
		poll(&mut app);
		assert!(app.carly.turns.is_empty());
		assert_eq!(store(&app).next_due(""), None);
	}

	#[test]
	fn dry_run_validates_fields_and_persists_the_check_baseline() {
		let mut app = app();
		assert!(
			add(&mut app, json!({"title":"Bad","when":"every 1m","prompt":"Check"}), By::User)
				.unwrap_err()
				.contains("when")
		);
		assert!(
			add(&mut app, json!({"title":"Bad","when":"every 1m","check":"return 3"}), By::User)
				.unwrap_err()
				.contains("check")
		);
		let id = add(
			&mut app,
			json!({"title":"Counter","when":"every 1m",
			"check":"return function(_, _, state) state.seen = (state.seen or 0) + 1 end"}),
			By::Carly,
		)
		.unwrap();
		assert_eq!(store(&app).state(id)["seen"], 1);
		fire(&mut app, id, json!({"ev":"timer"}));
		assert_eq!(store(&app).state(id)["seen"], 2);
		assert_eq!(store(&app).runs(id)[0].outcome, Outcome::Quiet);
		assert!(app.carly.turns.is_empty());
	}

	#[test]
	fn a_prompt_watch_on_a_block_without_a_prompt_is_refused() {
		let mut app = app();
		let id = app.session.focus_id().expect("a pane");
		let watch = json!({"title":"Done","on":"command_finished","pane":lua_id(id),
			"prompt":"Say it finished."});
		add(&mut app, watch.clone(), By::Carly).expect("a shell's prompt sends it");
		app.session.pane_mut(id).expect("the pane").agent.command = Some(String::from("top"));
		let why = add(&mut app, watch, By::Carly).unwrap_err();
		assert!(why.contains("tocarly"), "{why}");
	}

	#[test]
	fn checks_are_isolated_and_three_failures_pause_the_task() {
		let mut app = app();
		let first = add(
			&mut app,
			json!({"title":"First","when":"every 1m",
			"check":"return function(ev) marker = 42; if ev.ev ~= 'dry_run' then error('broken') end end"}),
			By::User,
		)
		.unwrap();
		let second = add(
			&mut app,
			json!({"title":"Second","when":"every 1m",
			"check":"return function() assert(marker == nil) end"}),
			By::User,
		)
		.unwrap();
		for _ in 0..3 {
			fire(&mut app, first, json!({"ev":"timer"}));
		}
		assert!(
			store(&app)
				.tasks()
				.iter()
				.find(|t| t.id == first)
				.unwrap()
				.paused
		);
		assert_eq!(store(&app).failure_count(first), 3);
		fire(&mut app, second, json!({"ev":"timer"}));
		assert_eq!(store(&app).runs(second)[0].outcome, Outcome::Quiet);
	}

	#[test]
	fn window_events_reach_matching_checks_and_keep_their_json_state() {
		let mut app = app();
		let id = add(&mut app, json!({"title":"Build watch","on":"command_finished",
			"check":"return function(ev, _, state) if ev.ev == 'command_finished' then state.status = ev.status end end"}),
			By::User).unwrap();
		events(&mut app, &[Event::Title { pane: 7, title: String::from("building") }]);
		assert!(store(&app).runs(id).is_empty());
		events(&mut app, &[Event::CommandFinished {
			pane:    7,
			status:  1,
			line:    String::from("cargo build"),
			took_ms: 500,
		}]);
		assert_eq!(store(&app).state(id)["status"], 1);
		assert_eq!(store(&app).runs(id)[0].outcome, Outcome::Quiet);
		assert!(app.carly.turns.is_empty());
	}

	#[test]
	fn tocarly_messages_carly_when_its_agent_finishes_and_not_before() {
		let mut app = app();
		let agent = app
			.session
			.new_agent(std::env::temp_dir(), String::from("omp"), None);
		let lua = mlua::Lua::new();
		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		cx::scoped(&lua, &mut app, &carly, |cx| {
			lua.globals().set("cx", cx)?;
			lua.globals().set("agent", lua_id(agent))?;
			lua.load(
				"
				a = cx.agents:get(agent)
				assert(a.pane == agent)
				assert(not pcall(function() a:tocarly('started', 'Next step.') end))
				assert(not pcall(function() a:tocarly('finished', '  ') end))
			",
			)
			.exec()
		})
		.unwrap();
		// The handle outlives the call that got it, as a Carly global does.
		cx::scoped(&lua, &mut app, &carly, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load("a:tocarly('finished', 'A finished: ask B to review.')")
				.exec()
		})
		.unwrap();
		poll(&mut app);
		assert!(app.carly.turns.is_empty(), "the agent has not finished");
		let end = crate::plugins::TurnEnd::Done;
		events(&mut app, &[Event::AgentFinished { pane: agent + 100, end }]);
		assert!(app.carly.turns.is_empty(), "another agent finished");
		events(&mut app, &[Event::AgentFinished { pane: agent, end }]);
		assert_eq!(app.carly.turns.len(), 1);
	}

	#[test]
	fn a_false_check_ends_the_watch_and_heartbeat_cannot_be_cancelled() {
		let mut app = app();
		let id = add(
			&mut app,
			json!({"title":"Done","on":"command_finished",
			"check":"return function(ev) if ev.ev ~= 'dry_run' then return false end end"}),
			By::Plugin(String::from("ci")),
		)
		.unwrap();
		fire(&mut app, id, json!({"ev":"resume"}));
		assert!(!store(&app).tasks().iter().any(|task| task.id == id));
		assert!(!cancel(&mut app, TaskId(0)));
	}
}
