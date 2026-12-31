use std::{
	fs,
	sync::{
		LazyLock,
		atomic::{AtomicUsize, Ordering},
	},
	thread,
};

use parking_lot::{Condvar, Mutex};
use stencil_term::prompt_bar::model::Generic;

use super::*;
use crate::{Family, Watch};

/// A test segment: a name, a watch and a compute function.
struct Probe {
	name:    &'static str,
	watch:   Watch,
	compute: fn(&Cx<'_>) -> Out,
}

impl Segment for Probe {
	fn name(&self) -> &'static str {
		self.name
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		self.name.into()
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		self.name.into()
	}

	fn family(&self) -> Family {
		Family::Core
	}

	fn watch(&self) -> Watch {
		self.watch
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		(self.compute)(cx)
	}

	fn sample(&self) -> Out {
		Out::Hidden
	}
}

/// A value holding `text`.
fn text(text: impl Into<String>) -> Out {
	Out::Segments(vec![Generic { content: text.into(), ..Generic::default() }])
}

/// `name`'s text in `values`.
fn text_of<'a>(values: &'a Values, name: &str) -> Option<&'a str> {
	values
		.extra
		.get(name)
		.and_then(|v| v.first())
		.map(|g| g.content.as_str())
}

/// A closed gate computations wait at until a test opens it.
struct Gate(Mutex<bool>, Condvar);

impl Gate {
	const fn new() -> Self {
		Self(Mutex::new(false), Condvar::new())
	}

	fn pass(&self) {
		let mut open = self.0.lock();
		while !*open {
			self.1.wait(&mut open);
		}
	}

	fn open(&self) {
		*self.0.lock() = true;
		self.1.notify_all();
	}
}

/// How long a directory change holds its values: a hang guard, as a short
/// settle would publish a slow segment's old value on a loaded run.
const HOLD: Duration = Duration::from_secs(10);

/// An engine over `catalog` whose wakes arrive on the returned receiver.
fn engine(catalog: Vec<&'static dyn Segment>) -> (Engine, flume::Receiver<()>) {
	let (tx, rx) = flume::unbounded();
	let engine = Engine::with_catalog(catalog, Wake::Channel(tx), HOLD, Duration::from_millis(100));
	(engine, rx)
}

/// Drains until `pane`'s values satisfy `pred` (5 s at most); every drained
/// value of `pane` is appended to `seen`.
fn wait_for(
	engine: &Engine,
	wakes: &flume::Receiver<()>,
	pane: u64,
	seen: &mut Vec<Arc<Values>>,
	pred: impl Fn(&Values) -> bool,
) -> Arc<Values> {
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		for (id, values) in engine.drain() {
			if id == pane {
				seen.push(Arc::clone(&values));
				if pred(&values) {
					return values;
				}
			}
		}
		let left = deadline.saturating_duration_since(Instant::now());
		assert!(!left.is_zero(), "timed out; drained {seen:#?}");
		let _ = wakes.recv_timeout(left.min(Duration::from_millis(50)));
	}
}

/// Waits until `count` reaches `n` (5 s at most).
fn wait_count(count: &AtomicUsize, n: usize) {
	let deadline = Instant::now() + Duration::from_secs(5);
	while count.load(Ordering::SeqCst) < n {
		assert!(Instant::now() < deadline, "count stuck at {}", count.load(Ordering::SeqCst));
		thread::sleep(Duration::from_millis(5));
	}
}

fn state() -> ShellState {
	ShellState::default()
}

#[test]
fn a_burst_of_triggers_while_computing_reruns_once() {
	static COUNT: AtomicUsize = AtomicUsize::new(0);
	static GATE: Gate = Gate::new();
	static SLOW: Probe = Probe {
		name:    "slow",
		watch:   Watch { prompt: true, ..Watch::NONE },
		compute: |_| {
			let n = COUNT.fetch_add(1, Ordering::SeqCst) + 1;
			GATE.pass();
			text(n.to_string())
		},
	};
	let (engine, wakes) = engine(vec![&SLOW]);
	engine.open(1, vec!["slow".into()]);
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&COUNT, 1);
	for _ in 0..5 {
		engine.observe(1, Path::new("/"), &state(), true);
	}
	GATE.open();
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "slow") == Some("2"));
	thread::sleep(Duration::from_millis(200));
	assert_eq!(COUNT.load(Ordering::SeqCst), 2);
}

#[test]
fn panes_with_identical_inputs_share_one_computation() {
	static COUNT: AtomicUsize = AtomicUsize::new(0);
	static GATE: Gate = Gate::new();
	static SHARED: Probe = Probe {
		name:    "shared",
		watch:   Watch { cwd: true, ..Watch::NONE },
		compute: |cx| {
			COUNT.fetch_add(1, Ordering::SeqCst);
			GATE.pass();
			text(cx.cwd().to_string_lossy())
		},
	};
	let (engine, wakes) = engine(vec![&SHARED]);
	for pane in [1, 2] {
		engine.open(pane, vec!["shared".into()]);
		engine.observe(pane, Path::new("/srv"), &state(), true);
	}
	wait_count(&COUNT, 1);
	GATE.open();
	let deadline = Instant::now() + Duration::from_secs(5);
	let mut done = HashSet::new();
	while done.len() < 2 {
		assert!(Instant::now() < deadline, "only {done:?} got values");
		for (pane, values) in engine.drain() {
			if text_of(&values, "shared") == Some("/srv") {
				done.insert(pane);
			}
		}
		let _ = wakes.recv_timeout(Duration::from_millis(50));
	}
	assert_eq!(COUNT.load(Ordering::SeqCst), 1);
}

#[test]
fn slow_segments_leave_a_worker_for_the_rest_after_heavy_use() {
	static CHURNED: AtomicUsize = AtomicUsize::new(0);
	static GATE: Gate = Gate::new();
	static CHURN: Probe = Probe {
		name:    "churn",
		watch:   Watch { cwd: true, ..Watch::NONE },
		compute: |_| {
			CHURNED.fetch_add(1, Ordering::SeqCst);
			Out::Hidden
		},
	};
	static SLOW: Probe = Probe {
		name:    "slow",
		watch:   Watch { cwd: true, ..Watch::NONE },
		compute: |_| {
			GATE.pass();
			Out::Hidden
		},
	};
	static FAST: Probe = Probe { name: "fast", watch: Watch::NONE, compute: |_| text("here") };
	let (engine, wakes) = engine(vec![&CHURN, &SLOW, &FAST]);
	// Heavy use: bursts of jobs, as prompts in many panes queue them.
	for pane in 0..16 {
		engine.open(pane, vec!["churn".into()]);
	}
	for round in 0..1000 {
		for pane in 0..16 {
			engine.observe(pane, Path::new(&format!("/{pane}/{round}")), &state(), true);
		}
		thread::sleep(Duration::from_micros(100));
	}
	wait_count(&CHURNED, 16 * 1000);
	// Every worker but one blocks; the last one still computes.
	for (pane, dir) in (100..).zip(0..WORKERS - 1) {
		engine.open(pane, vec!["slow".into()]);
		engine.observe(pane, Path::new(&format!("/slow/{dir}")), &state(), true);
	}
	engine.open(200, vec!["fast".into()]);
	engine.observe(200, Path::new("/"), &state(), true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 200, &mut seen, |v| text_of(v, "fast") == Some("here"));
	GATE.open();
}

#[test]
fn results_for_a_previous_directory_are_dropped() {
	static GATE: Gate = Gate::new();
	static STARTED: AtomicUsize = AtomicUsize::new(0);
	static WHERE: Probe = Probe {
		name:    "where",
		watch:   Watch { cwd: true, ..Watch::NONE },
		compute: |cx| {
			if cx.cwd() == "/a" {
				STARTED.fetch_add(1, Ordering::SeqCst);
				GATE.pass();
			}
			text(cx.cwd().to_string_lossy())
		},
	};
	let (engine, wakes) = engine(vec![&WHERE]);
	engine.open(1, vec!["where".into()]);
	engine.observe(1, Path::new("/a"), &state(), true);
	wait_count(&STARTED, 1);
	engine.observe(1, Path::new("/b"), &state(), true);
	let mut seen = Vec::new();
	let values = wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "where") == Some("/b"));
	assert_eq!(values.cwd, "/b");
	assert!(values.cwd_dependent.contains("where"));
	GATE.open();
	thread::sleep(Duration::from_millis(200));
	seen.extend(engine.drain().into_iter().map(|(_, v)| v));
	assert!(seen.iter().all(|v| text_of(v, "where") != Some("/a")), "{seen:#?}");
}

#[test]
fn only_changed_values_are_drained() {
	static COUNT: AtomicUsize = AtomicUsize::new(0);
	static SAME: Probe = Probe {
		name:    "same",
		watch:   Watch { prompt: true, ..Watch::NONE },
		compute: |_| {
			COUNT.fetch_add(1, Ordering::SeqCst);
			text("constant")
		},
	};
	let (engine, wakes) = engine(vec![&SAME]);
	engine.open(1, vec!["same".into()]);
	engine.observe(1, Path::new("/"), &state(), true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "same") == Some("constant"));
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&COUNT, 2);
	thread::sleep(Duration::from_millis(100));
	assert!(engine.drain().is_empty());
}

#[test]
fn environment_changes_recompute_only_who_watches_them() {
	static PLAIN: AtomicUsize = AtomicUsize::new(0);
	static ENV: Probe = Probe {
		name:    "env",
		watch:   Watch { env: &["FLAVOR"], ..Watch::NONE },
		compute: |cx| text(cx.env("FLAVOR").unwrap_or_default()),
	};
	static OTHER: Probe = Probe {
		name:    "other",
		watch:   Watch::NONE,
		compute: |_| {
			PLAIN.fetch_add(1, Ordering::SeqCst);
			text("x")
		},
	};
	let (engine, wakes) = engine(vec![&ENV, &OTHER]);
	engine.open(1, vec!["env".into(), "other".into(), "unknown".into()]);
	let mut st = state();
	st.env.insert("FLAVOR".into(), "vanilla".into());
	engine.observe(1, Path::new("/"), &st, true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| {
		text_of(v, "env") == Some("vanilla") && text_of(v, "other") == Some("x")
	});
	st.env.insert("FLAVOR".into(), "mint".into());
	engine.observe(1, Path::new("/"), &st, true);
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "env") == Some("mint"));
	assert_eq!(PLAIN.load(Ordering::SeqCst), 1);
}

#[test]
fn timers_run_only_while_the_segment_is_shown() {
	static TICKS: AtomicUsize = AtomicUsize::new(0);
	static TICK: Probe = Probe {
		name:    "tick",
		watch:   Watch { every: Some(Duration::from_millis(20)), ..Watch::NONE },
		compute: |_| text(TICKS.fetch_add(1, Ordering::SeqCst).to_string()),
	};
	let (engine, wakes) = engine(vec![&TICK]);
	engine.open(1, vec!["tick".into()]);
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&TICKS, 4);
	engine.set_elements(1, Vec::new());
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| !v.extra.contains_key("tick"));
	// A computation under way may still finish, and rerun once.
	let stopped = TICKS.load(Ordering::SeqCst);
	thread::sleep(Duration::from_millis(200));
	assert!(TICKS.load(Ordering::SeqCst) <= stopped + 2);
	assert!(
		engine
			.drain()
			.iter()
			.all(|(_, v)| !v.extra.contains_key("tick"))
	);
}

#[test]
fn closing_a_pane_stops_its_timers() {
	static TICKS: AtomicUsize = AtomicUsize::new(0);
	static TICK: Probe = Probe {
		name:    "tick",
		watch:   Watch { every: Some(Duration::from_millis(20)), ..Watch::NONE },
		compute: |_| text(TICKS.fetch_add(1, Ordering::SeqCst).to_string()),
	};
	let (engine, _wakes) = engine(vec![&TICK]);
	engine.open(1, vec!["tick".into()]);
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&TICKS, 2);
	engine.close(1);
	// A computation under way may still finish, and rerun once.
	let stopped = TICKS.load(Ordering::SeqCst);
	thread::sleep(Duration::from_millis(200));
	assert!(TICKS.load(Ordering::SeqCst) <= stopped + 2);
	assert!(engine.drain().is_empty());
}

/// The file a [`READS`] segment reads, per test process.
static DATA: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(Mutex::default);

/// Reads [`DATA`].
static READS: Probe = Probe {
	name:    "reads",
	watch:   Watch::NONE,
	compute: |cx| {
		let path = DATA.lock().clone();
		path
			.and_then(|p| cx.read(&p))
			.map_or(Out::Hidden, |t| text(&*t))
	},
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_change_to_a_file_it_read_recomputes_it() {
	let dir = tempfile::tempdir().expect("tempdir");
	let data = dir.path().join("data");
	fs::write(&data, "one").expect("write");
	*DATA.lock() = Some(data.clone());
	let (engine, wakes) = engine(vec![&READS]);
	engine.open(1, vec!["reads".into()]);
	engine.observe(1, dir.path(), &state(), true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "reads") == Some("one"));
	// The watch is armed after the result is delivered: write again until a
	// write lands after it.
	let deadline = Instant::now() + Duration::from_secs(10);
	'changed: loop {
		assert!(Instant::now() < deadline, "the change never recomputed: {seen:#?}");
		fs::write(&data, "two!").expect("write");
		let _ = wakes.recv_timeout(Duration::from_millis(100));
		for (id, values) in engine.drain() {
			if id == 1 {
				seen.push(Arc::clone(&values));
				if text_of(&values, "reads") == Some("two!") {
					break 'changed;
				}
			}
		}
	}
	fs::remove_file(&data).expect("remove");
	wait_for(&engine, &wakes, 1, &mut seen, |v| !v.extra.contains_key("reads"));
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn a_slow_segment_rests_between_recomputes_for_file_changes() {
	// `git status` in a huge work tree that something keeps touching.
	static COUNT: AtomicUsize = AtomicUsize::new(0);
	static BUSY: Probe = Probe {
		name:    "busy",
		watch:   Watch { files: &["busy"], ..Watch::NONE },
		compute: |_| {
			COUNT.fetch_add(1, Ordering::SeqCst);
			thread::sleep(Duration::from_millis(50));
			text("x")
		},
	};
	let dir = tempfile::tempdir().expect("tempdir");
	let busy = dir.path().join("busy");
	fs::write(&busy, "0").expect("write");
	let (tx, wakes) = flume::unbounded();
	let engine =
		Engine::with_catalog(vec![&BUSY], Wake::Channel(tx), HOLD, Duration::from_millis(10));
	engine.open(1, vec!["busy".into()]);
	engine.observe(1, dir.path(), &state(), true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "busy") == Some("x"));
	// Changes every 5 ms for 700 ms: back to back that is 14 computations; at
	// most one per five times the 50 ms one takes, it is about 3.
	let start = Instant::now();
	let mut n = 0_u32;
	while start.elapsed() < Duration::from_millis(700) {
		n += 1;
		fs::write(&busy, n.to_string()).expect("write");
		thread::sleep(Duration::from_millis(5));
	}
	let count = COUNT.load(Ordering::SeqCst);
	assert!((2..=6).contains(&count), "computed {count} times");
}

#[test]
fn a_new_prompt_rechecks_files_and_recomputes_only_on_change() {
	static COUNT: AtomicUsize = AtomicUsize::new(0);
	static MARKED: Probe = Probe {
		name:    "marked",
		watch:   Watch { files: &["marker"], ..Watch::NONE },
		compute: |cx| {
			COUNT.fetch_add(1, Ordering::SeqCst);
			text(if cx.find_up("marker").is_some() {
				"yes"
			} else {
				"no"
			})
		},
	};
	let dir = tempfile::tempdir().expect("tempdir");
	let cwd = dir.path().join("sub");
	fs::create_dir(&cwd).expect("mkdir");
	let (engine, wakes) = engine(vec![&MARKED]);
	engine.open(1, vec!["marked".into()]);
	engine.observe(1, &cwd, &state(), true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "marked") == Some("no"));
	engine.observe(1, &cwd, &state(), true);
	thread::sleep(Duration::from_millis(150));
	assert_eq!(COUNT.load(Ordering::SeqCst), 1);
	fs::write(dir.path().join("marker"), "").expect("write");
	engine.observe(1, &cwd, &state(), true);
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "marked") == Some("yes"));
	assert_eq!(COUNT.load(Ordering::SeqCst), 2);
}

#[test]
fn a_directory_change_publishes_its_values_together() {
	static FAST: Probe = Probe {
		name:    "fast",
		watch:   Watch { cwd: true, ..Watch::NONE },
		compute: |cx| text(cx.cwd().to_string_lossy()),
	};
	static LAGGING: Probe = Probe {
		name:    "lagging",
		watch:   Watch { cwd: true, ..Watch::NONE },
		compute: |cx| {
			thread::sleep(Duration::from_millis(30));
			text(cx.cwd().to_string_lossy())
		},
	};
	let (engine, wakes) = engine(vec![&FAST, &LAGGING]);
	engine.open(1, vec!["fast".into(), "lagging".into()]);
	engine.observe(1, Path::new("/one"), &state(), true);
	let mut seen = Vec::new();
	wait_for(&engine, &wakes, 1, &mut seen, |v| text_of(v, "lagging") == Some("/one"));
	engine.observe(1, Path::new("/two"), &state(), false);
	wait_for(&engine, &wakes, 1, &mut seen, |v| v.cwd == "/two");
	for values in &seen {
		for name in ["fast", "lagging"] {
			let text = text_of(values, name);
			assert!(text.is_none_or(|t| t == values.cwd), "{name} = {text:?} in {values:#?}");
		}
		if values.cwd == "/two" {
			assert_eq!(text_of(values, "fast"), Some("/two"));
			assert_eq!(text_of(values, "lagging"), Some("/two"));
		}
	}
}

#[test]
fn env_keys_cover_the_catalog() {
	let keys = Engine::env_keys();
	for key in ["PATH", "HOME", "VIRTUAL_ENV", "SSH_CONNECTION"] {
		assert!(keys.contains(&key), "{key}");
	}
	assert!(keys.is_sorted_by(|a, b| a < b));
}

#[test]
fn pausing_timers_stops_periodic_wakes_and_resuming_recomputes() {
	static TICKS: AtomicUsize = AtomicUsize::new(0);
	static TICK: Probe = Probe {
		name:    "tick",
		watch:   Watch { every: Some(Duration::from_millis(20)), ..Watch::NONE },
		compute: |_| text(TICKS.fetch_add(1, Ordering::SeqCst).to_string()),
	};
	let (engine, _wakes) = engine(vec![&TICK]);
	engine.open(1, vec!["tick".into()]);
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&TICKS, 2);

	engine.set_timers_active(1, false);
	let paused_at = TICKS.load(Ordering::SeqCst);
	thread::sleep(Duration::from_millis(160));
	assert!(TICKS.load(Ordering::SeqCst) <= paused_at + 1, "periodic ticks must stop while paused");

	let before_resume = TICKS.load(Ordering::SeqCst);
	engine.set_timers_active(1, true);
	wait_count(&TICKS, before_resume + 2);
}

#[test]
fn quick_pause_and_resume_does_not_recompute_slow_periodic_segment() {
	static SLOW_TICKS: AtomicUsize = AtomicUsize::new(0);
	static FAST_TICKS: AtomicUsize = AtomicUsize::new(0);
	static SLOW: Probe = Probe {
		name:    "slow",
		watch:   Watch { every: Some(Duration::from_secs(3600)), ..Watch::NONE },
		compute: |_| text(SLOW_TICKS.fetch_add(1, Ordering::SeqCst).to_string()),
	};
	static FAST: Probe = Probe {
		name:    "fast",
		watch:   Watch { every: Some(Duration::from_millis(25)), ..Watch::NONE },
		compute: |_| text(FAST_TICKS.fetch_add(1, Ordering::SeqCst).to_string()),
	};
	let (engine, _wakes) = engine(vec![&SLOW, &FAST]);
	engine.open(1, vec!["slow".into(), "fast".into()]);
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&SLOW_TICKS, 1);
	wait_count(&FAST_TICKS, 1);

	// 10 quick pause/observe/resume cycles (modeling short commands between
	// prompts) must not recompute a 1-hour periodic segment without
	// Watch::prompt.
	for _ in 0..10 {
		engine.set_timers_active(1, false);
		engine.observe(1, Path::new("/"), &state(), true);
		engine.set_timers_active(1, true);
	}
	thread::sleep(Duration::from_millis(60));
	assert_eq!(
		SLOW_TICKS.load(Ordering::SeqCst),
		1,
		"quick pause/resume must not recompute slow periodic segments"
	);

	// A segment whose cadence genuinely elapsed while paused still recomputes
	// promptly on resume.
	engine.set_timers_active(1, false);
	let before_pause = FAST_TICKS.load(Ordering::SeqCst);
	thread::sleep(Duration::from_millis(60));
	engine.set_timers_active(1, true);
	wait_count(&FAST_TICKS, before_pause + 1);
}

#[test]
fn time_cadence_override_slows_time_segment_ticks() {
	static TICKS: AtomicUsize = AtomicUsize::new(0);
	static TIME: Probe = Probe {
		name:    "time",
		watch:   Watch { every: Some(Duration::from_millis(20)), ..Watch::NONE },
		compute: |_| text(TICKS.fetch_add(1, Ordering::SeqCst).to_string()),
	};
	let (engine, _wakes) = engine(vec![&TIME]);
	engine.open(1, vec!["time".into()]);
	assert_eq!(engine.effective_every(1, "time"), Some(Duration::from_millis(20)));
	engine.set_time_cadence(1, Some(Duration::from_secs(60)));
	assert_eq!(engine.effective_every(1, "time"), Some(Duration::from_secs(60)));
	engine.observe(1, Path::new("/"), &state(), true);
	wait_count(&TICKS, 1);

	// Switching to a 10-year cadence cannot cross a wall-clock boundary during
	// the test and verifies the override replaces the segment's 20 ms timer.
	let huge = Duration::from_secs(10 * 365 * 24 * 3600);
	engine.set_time_cadence(1, Some(huge));
	assert_eq!(engine.effective_every(1, "time"), Some(huge));
	wait_count(&TICKS, 2);
	let after_override = TICKS.load(Ordering::SeqCst);
	thread::sleep(Duration::from_millis(100));
	assert_eq!(
		TICKS.load(Ordering::SeqCst),
		after_override,
		"overridden cadence must not fall back to the 20 ms default"
	);
}
