use std::{
	fs,
	path::{Path, PathBuf},
	thread,
	time::{Duration, Instant},
};

use serde_json::{Value, json};
use stencil_term::{Config, Screen, SurfaceId};
use tern_lens::{Invocation, OutputLine, Registry, command::Command};

use super::*;

fn fixtures() -> PathBuf {
	Path::new("fixtures").to_path_buf()
}

fn runtime(plugins: &Path, data: &Path) -> Runtime {
	Runtime::load(
		Paths { plugins: plugins.to_path_buf(), data: data.to_path_buf() },
		Switches::default(),
		Wake::Noop,
		Clock::default(),
	)
}

/// Drains `rt` until `done` holds for everything drained (or `limit`
/// passes), then returns it all.
fn collect(rt: &Runtime, limit: Duration, done: impl Fn(&[Out]) -> bool) -> Vec<Out> {
	let until = Instant::now() + limit;
	let mut outs = Vec::new();
	loop {
		outs.extend(rt.drain());
		if done(&outs) || Instant::now() >= until {
			return outs;
		}
		thread::sleep(Duration::from_millis(5));
	}
}

fn views(outs: &[Out]) -> Vec<&Value> {
	outs
		.iter()
		.filter_map(|o| match o {
			Out::LensView { view: Some(view), .. } => Some(view),
			_ => None,
		})
		.collect()
}

fn toasts(outs: &[Out]) -> Vec<&Effect> {
	outs
		.iter()
		.flat_map(|o| match o {
			Out::Effects { effects, .. } => effects.iter().collect(),
			_ => Vec::new(),
		})
		.filter(|e| matches!(e, Effect::Toast { .. }))
		.collect()
}

/// Every node of `kind` in wire tree `node`.
fn find<'a>(node: &'a Value, kind: &str, out: &mut Vec<&'a Value>) {
	if node["k"] == kind {
		out.push(node);
	}
	for child in node["c"].as_array().into_iter().flatten() {
		find(child, kind, out);
	}
}

/// The rows of the view's table and its badge's text.
fn greeting(view: &Value) -> (usize, String) {
	let (mut tables, mut badges) = (Vec::new(), Vec::new());
	find(view, "table", &mut tables);
	find(view, "badge", &mut badges);
	assert_eq!(tables.len(), 1, "{view}");
	assert_eq!(badges.len(), 1, "{view}");
	assert_eq!(badges[0]["p"]["actions"], json!({"click": "flip"}));
	let rows = tables[0]["p"]["rows"].as_array().map_or_default(Vec::len);
	(
		rows,
		badges[0]["p"]["text"]
			.as_str()
			.unwrap_or_default()
			.to_owned(),
	)
}

fn ready(rt: &Runtime, id: &str) {
	let entry = rt
		.catalog()
		.plugins
		.iter()
		.find(|e| e.id == id)
		.expect("installed");
	assert_eq!(entry.status, Status::Ready, "{:?}", rt.catalog());
}

#[test]
fn fixture_lens_end_to_end() {
	let tmp = tempfile::tempdir().unwrap();
	let mut rt = runtime(&fixtures(), tmp.path());
	ready(&rt, "hello");
	let line = "tern-hello a b";
	let run = Invocation { line, typed: line, cwd: None };
	assert_eq!(
		rt.catalog()
			.claim(&Command::parse(&run).unwrap())
			.as_deref(),
		Some("hello.greet")
	);
	assert!(rt.catalog_json().contains("\"greet\""));

	let lenses = rt.lenses_for(7, Registry::default());
	let mut lens = lenses.open(&run).expect("claimed");
	assert_eq!(lens.id(), "plugin.hello.greet");
	assert!(lens.keeps());
	let block = SurfaceId::new(3).unwrap();
	lens.opened(block);
	for text in ["a b c", "d e f", "g h i"] {
		lens.line(&OutputLine { text: text.into(), ..OutputLine::default() });
	}
	lens.finish(0);
	assert_eq!(lens.view(), None);
	// A stalled worker may send a coalesced view of the first lines before
	// the finished one: wait for the view of all three.
	let outs =
		collect(&rt, Duration::from_secs(5), |o| views(o).last().is_some_and(|v| greeting(v).0 == 3));
	let shown = views(&outs);
	assert!(matches!(outs[0], Out::LensView { pane: 7, block: 3, .. }), "{outs:?}");
	assert_eq!(greeting(shown[shown.len() - 1]), (3, "Hello".into()));

	let flip = r#"{"ev":"action","id":"main.0","act":"flip"}"#;
	rt.lens_event(7, 3, flip.into(), None, None);
	let outs =
		collect(&rt, Duration::from_secs(5), |o| !views(o).is_empty() && !toasts(o).is_empty());
	let flipped = views(&outs)[0].clone();
	assert_eq!(greeting(&flipped), (3, "Goodbye".into()));
	assert_eq!(toasts(&outs).len(), 1, "{outs:?}");
	assert!(
		outs
			.iter()
			.any(|o| matches!(o, Out::Effects { to: Target::Pane(7), .. }))
	);

	// A reloaded worker has no state for the block: it re-runs the lens from
	// the block's raw output and lands on the same view.
	rt.reload(Switches::default());
	ready(&rt, "hello");
	let seed = LensSeed {
		line:  line.into(),
		typed: line.into(),
		cwd:   None,
		raw:   "a b c\r\nd e f\r\ng h i\r\n".into(),
		cols:  80,
		exit:  Some(0),
	};
	rt.lens_event(7, 3, flip.into(), Some(seed), None);
	let outs = collect(&rt, Duration::from_secs(5), |o| !views(o).is_empty());
	assert_eq!(views(&outs)[0], &flipped);
	drop(lens);
}

fn has_frame(outs: &[Out], pane: u64) -> bool {
	outs
		.iter()
		.any(|out| matches!(out, Out::SurfaceFrame { pane: p, .. } if *p == pane))
}

/// What an external window or recording receives for this pane.
fn bytes(outs: &[Out], pane: u64) -> String {
	let mut wire = Vec::new();
	for out in outs {
		match out {
			Out::PaneBytes { pane: p, bytes } if *p == pane => wire.extend_from_slice(bytes),
			Out::SurfaceFrame { pane: p, frame } if *p == pane => frame.write_tsp(&mut wire),
			_ => {},
		}
	}
	String::from_utf8_lossy(&wire).into_owned()
}

fn state(outs: &[Out]) -> Option<&str> {
	outs.iter().rev().find_map(|o| match o {
		Out::PaneState { state, .. } => Some(state.as_str()),
		_ => None,
	})
}

#[test]
fn counter_block_runs_saves_and_restarts() {
	let tmp = tempfile::tempdir().unwrap();
	let mut rt = runtime(&fixtures(), tmp.path());
	let launch = BlockLaunch { kind: "hello.counter".into(), ..BlockLaunch::default() };
	let missing = BlockLaunch { kind: "hello.nope".into(), ..BlockLaunch::default() };
	assert_eq!(
		rt.start_block(1, &missing, 80, 24).err().as_deref(),
		Some("no block type hello.nope on this host")
	);
	let mut link = rt.start_block(9, &launch, 80, 24).expect("starts");
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 9));
	let started = bytes(&outs, 9);
	assert!(started.starts_with("\x1b_tsp;q;"), "{started:?}");
	// No `features`: every key stays the block's (no native editing).
	assert!(started.contains("\"features\":[]"), "{started:?}");
	assert!(started.contains("\x1b[>9u"));
	assert!(started.contains("\"role\":\"plugin.hello.counter\""), "{started:?}");
	assert!(started.contains("\"t\":\"0\""), "{started:?}");
	assert!(started.contains("\x1b]2;Counter 0\x1b\\"), "{started:?}");
	assert_eq!(state(&outs), Some(r#"{"count":0}"#));
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	crate::block::feed_screen(&mut screen, 9, &outs);

	link.write(b"+");
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	let frame = bytes(&outs, 9);
	assert!(frame.starts_with("\x1b_tsp;f;"), "{frame:?}");
	assert!(frame.contains("\"t\":\"1\""), "{frame:?}");
	assert!(frame.contains("Counter 1"), "{frame:?}");
	assert_eq!(state(&outs), Some(r#"{"count":1}"#));

	// The host's native frame updates the same terminal surface it opened.
	crate::block::feed_screen(&mut screen, 9, &outs);
	let surface = screen
		.surfaces()
		.iter()
		.find(|s| s.is_open())
		.expect("open surface");
	assert_eq!(surface.role(), Some("plugin.hello.counter"));
	let text: String = surface
		.doc()
		.get("main.0")
		.and_then(|n| n.props().get("spans"))
		.map_or_default(Value::to_string);
	assert!(text.contains("\"1\""), "{text}");

	// A click on `+`, then a reload: the block restarts from its saved count.
	link.write(b"\x1b_tsp;e;{\"ev\":\"action\",\"id\":\"main.1.1\",\"act\":\"+\"}\x1b\\");
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	assert_eq!(state(&outs), Some(r#"{"count":2}"#));
	assert!(!rt.reload(Switches::default()), "same plugins, same catalog");
	ready(&rt, "hello");
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 9));
	let restarted = bytes(&outs, 9);
	assert!(restarted.contains("tsp;o;"), "{restarted:?}");
	assert!(restarted.contains("\"t\":\"2\""), "{restarted:?}");
	link.write(b"\r");
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	assert_eq!(state(&outs), Some(r#"{"count":3}"#));

	// A control change reaches `event` with its form's values intact.
	link.write(
		b"\x1b_tsp;e;{\"ev\":\"change\",\"id\":\"main.2\",\"value\":\"on\",\"checked\":true,\
		\"values\":{\"n\":\"40\",\"tags\":[\"a\",\"b\"],\"pick\":null}}\x1b\\",
	);
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	assert_eq!(state(&outs), Some(r#"{"count":42}"#));
	assert_eq!(link.exit_status(), None);
}

/// The last state `outs` saved, parsed.
fn saved(outs: &[Out]) -> Value {
	serde_json::from_str(state(outs).expect("saved")).expect("JSON")
}

/// The fixture's `layers` block hears a drag as the one `action` Tern's
/// renderer sends on the release (`app/tern-surface/tests/drag.rs`): a move to
/// a new index in its `drag` column, then a drop before a `drop` fact.
#[test]
fn a_block_reorders_and_moves_children_from_drag_events() {
	let tmp = tempfile::tempdir().unwrap();
	let rt = runtime(&fixtures(), tmp.path());
	let launch = BlockLaunch { kind: "hello.layers".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(11, &launch, 80, 24).expect("starts");
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 11));
	let started = bytes(&outs, 11);
	assert!(started.contains(r#""drag":"reorder-layer""#), "{started:?}");
	assert!(started.contains(r#""drop":"move-fact""#), "{started:?}");
	assert_eq!(saved(&outs), json!({"layers": ["a", "b", "c"], "facts": ["x", "y"]}));

	// Layer a dragged below c.
	link.write(
		b"\x1b_tsp;e;{\"ev\":\"action\",\"sf\":\"p\",\"id\":\"main.layers\",\
		\"act\":\"reorder-layer\",\"item\":\"main.layers.a\",\"value\":2}\x1b\\",
	);
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	let frame = bytes(&outs, 11);
	assert!(frame.contains(r#"["move","main.layers.a","main.layers",null]"#), "{frame:?}");
	assert!(frame.contains("Layers b c a"), "{frame:?}");
	assert_eq!(saved(&outs), json!({"layers": ["b", "c", "a"], "facts": ["x", "y"]}));

	// Layer b dropped on the upper half of fact y.
	link.write(
		b"\x1b_tsp;e;{\"ev\":\"action\",\"sf\":\"p\",\"id\":\"main.facts.y\",\
		\"act\":\"move-fact\",\"item\":\"main.layers.b\",\"value\":\"before\"}\x1b\\",
	);
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	let frame = bytes(&outs, 11);
	assert!(frame.contains(r#"["del","main.layers.b"]"#), "{frame:?}");
	assert!(frame.contains(r#""add","main.facts.b","main.facts","main.facts.y""#), "{frame:?}");
	assert_eq!(saved(&outs), json!({"layers": ["c", "a"], "facts": ["x", "b", "y"]}));
}

/// `spec` as the first filter answer that changes it: the daemon gives each
/// `spawn` filter 50 ms, which a loaded machine can miss, leaving the spec
/// as it was.
fn filtered(rt: &Runtime, spec: &SpawnSpec) -> SpawnSpec {
	let until = Instant::now() + Duration::from_secs(10);
	loop {
		let mut out = spec.clone();
		rt.filter_spawn(&mut out);
		if out != *spec {
			return out;
		}
		assert!(Instant::now() < until, "no spawn filter answered: {spec:?}");
		thread::sleep(Duration::from_millis(20));
	}
}

#[test]
fn spawn_filters_and_hooks() {
	let tmp = tempfile::tempdir().unwrap();
	let rt = runtime(&fixtures(), tmp.path());
	let spec = SpawnSpec {
		program: "zsh".into(),
		env: vec![("A".into(), "1".into())],
		..SpawnSpec::default()
	};
	let spec = filtered(&rt, &spec);
	assert_eq!(spec.env, [("A".into(), "1".into()), ("HELLO".into(), "1".into())]);
	assert_eq!(spec.program, "zsh");

	let mut slow =
		SpawnSpec { env: vec![("HELLO_SLOW".into(), "1".into())], ..SpawnSpec::default() };
	rt.filter_spawn(&mut slow);
	assert_eq!(slow.env, [("HELLO_SLOW".into(), "1".into())]);

	rt.hook(HostEvent::CommandFinished {
		pane:    4,
		line:    "false".into(),
		status:  1,
		took_ms: 3,
	});
	let kv = tmp.path().join("hello/kv.json");
	let until = Instant::now() + Duration::from_secs(5);
	let mut stored = Value::Null;
	while Instant::now() < until {
		if let Ok(text) = fs::read_to_string(&kv) {
			stored = serde_json::from_str(&text).unwrap_or_default();
			if stored.get("last").is_some() {
				break;
			}
		}
		thread::sleep(Duration::from_millis(10));
	}
	assert_eq!(stored["last"], json!({"line": "false", "status": 1}));
}

/// `reopening`'s command once a `reopen` filter changes it (see
/// [`filtered`] for why it asks again).
fn reopened(rt: &Runtime, reopening: &Reopening) -> String {
	let until = Instant::now() + Duration::from_secs(10);
	loop {
		let mut out = reopening.clone();
		rt.filter_reopen(&mut out);
		if out.command != reopening.command {
			return out.command;
		}
		assert!(Instant::now() < until, "no reopen filter answered: {reopening:?}");
		thread::sleep(Duration::from_millis(20));
	}
}

#[test]
fn a_reopen_filter_wraps_the_command_and_multiline_results_are_refused() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"sandbox",
		"",
		r#"
		tern.on("reopen", function(ev)
			if ev.how == "fork" then
				return "sandbox\n" .. ev.command
			end
			local wrapper = ev.line and string.match(ev.line, "^(sandbox %-[kp]) ")
			if wrapper and ev.agent == "omp" then
				return wrapper .. " " .. ev.command
			end
			return nil
		end)
		"#,
	);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "sandbox");
	let crashed = Reopening {
		pane:    3,
		cwd:     "/work".into(),
		shell:   "/bin/zsh".into(),
		agent:   "omp",
		session: "/home/u/.omp/s.jsonl".into(),
		how:     "restore",
		command: "omp".into(),
		line:    Some("sandbox -k omp --model x".into()),
	};
	assert_eq!(reopened(&rt, &crashed), "sandbox -k omp");

	let mut forked = Reopening { how: "fork", ..crashed };
	rt.filter_reopen(&mut forked);
	assert_eq!(forked.command, "omp");
	let outs = collect(&rt, Duration::from_secs(5), |o| !toasts(o).is_empty());
	let [Effect::Toast { text, sub, .. }] = toasts(&outs)[..] else {
		panic!("{outs:?}");
	};
	assert_eq!(text, "Plugin sandbox: reopen failed");
	assert!(
		sub.as_deref()
			.is_some_and(|s| s.contains("control characters")),
		"{sub:?}"
	);
	assert!(matches!(outs[0], Out::Effects { to: Target::Pane(3), .. }));
}

fn plugin(root: &Path, id: &str, extra: &str, host: &str) {
	let dir = root.join(id);
	fs::create_dir_all(&dir).unwrap();
	fs::write(
		dir.join("plugin.toml"),
		format!(
			"schema = 1\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1\"\nhost = \
			 \"host.luau\"\n{extra}"
		),
	)
	.unwrap();
	fs::write(dir.join("host.luau"), host).unwrap();
}

#[test]
fn replicas_have_private_events_replay_checkpoints_and_retire_on_reload() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"model",
		"[ui.main]\nentry=\"ui.luau\"\n[[blocks]]\nid=\"demo\"\ntitle=\"Demo\"",
		r#"tern.block.define("demo",{init=function(_,_,saved) return {n=saved or 0} end,
		model=function(s)return s.n end, event=function(s,e) if e.ev=="increment" then s.n+=1 end end,
		save=function(s)return s.n end, unmount=function() tern.kv.set("retired",true) end})"#,
	);
	fs::write(plugins.join("model/ui.luau"),r#"
		local local_count=0
		return {mount=function(ui,data) ui.el("n","","button");ui.text("n",tostring(data));ui.bind("n","click") end,
		update=function(ui,data)ui.text("n",tostring(data)) end,
		event=function(ui,ev) if ev.value=="local" then local_count+=1;ui.text(ev.key,"local "..local_count) else ui.send(ev.key,"increment","") end end}
	"#).unwrap();
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	let launch = BlockLaunch { kind: "model.demo".into(), ..Default::default() };
	let link = rt.start_block(1, &launch, 80, 24).unwrap();
	let first = collect(&rt, Duration::from_secs(2), |out| {
		out.iter().any(|o| matches!(o, Out::UiFrame { .. }))
	});
	assert!(first.iter().all(|o| !matches!(
		o,
		Out::PaneBytes { .. } | Out::SurfaceFrame { .. } | Out::UiReplica { .. }
	)));
	let epoch = rt.ui_checkpoint(1).unwrap().epoch;
	let snapshot = |rt: &Runtime, conn: u64| {
		rt.ui_subscribe(1, conn);
		collect(rt, Duration::from_secs(2), |o| {
			o.iter()
				.any(|o| matches!(o,Out::UiReplica{conn:c,..} if *c==conn))
		})
		.into_iter()
		.find_map(|o| {
			if let Out::UiReplica { conn: c, frame, .. } = o
				&& c == conn
			{
				Some(frame)
			} else {
				None
			}
		})
		.unwrap()
	};
	let click = |rt: &Runtime, conn: u64, epoch: u64, value: &str| {
		rt.ui_event(
			1,
			crate::replica::UiInput::new(
				epoch,
				true,
				crate::replica::UiEvent::named("n", "click", value),
			),
			Some(Origin { conn, window: format!("window-{conn}") }),
		);
	};
	let a = snapshot(&rt, 10);
	let b = snapshot(&rt, 11);
	click(&rt, 10, epoch, "local");
	let delta = collect(&rt, Duration::from_secs(2), |o| {
		o.iter().any(|o| matches!(o, Out::UiReplica { .. }))
	});
	assert!(
		delta
			.iter()
			.any(|o| matches!(o,Out::UiReplica{conn:10,frame,..} if frame.base==a.revision))
	);
	assert!(
		!delta
			.iter()
			.any(|o| matches!(o, Out::UiReplica { conn: 11, .. }))
	);
	let local = snapshot(&rt, 10);
	assert_eq!(local.base, 0);
	let replay = crate::replica::Frame::decode(&local.encode().unwrap()).unwrap();
	assert!(
		replay
			.ops
			.contains(&crate::replica::UiOp::Text("n".into(), "local 1".into()))
	);
	assert_eq!(snapshot(&rt, 11).ops, b.ops);
	click(&rt, 10, epoch, "global");
	let changed = collect(&rt, Duration::from_secs(2), |outs| {
		outs
			.iter()
			.any(|o| matches!(o,Out::PaneState{state,..} if state=="1"))
	});
	assert!(
		changed
			.iter()
			.any(|o| matches!(o,Out::UiFrame{frame,..} if frame.data==serde_json::json!(1)))
	);
	rt.ui_disconnect(10);
	assert_eq!(snapshot(&rt, 10).data, serde_json::json!(1));
	// A link lost the receipt for its increment. Its new connection must
	// hear success without applying the increment a second time.
	let increment = |conn, writer, sequence| {
		rt.ui_router().deliver_ui_event(
			1,
			crate::replica::UiInput::new(
				epoch,
				false,
				crate::replica::UiEvent::named("n", "increment", ""),
			),
			Some(Origin { conn, window: "same".into() }),
			writer,
			sequence,
		)
	};
	assert!(increment(10, 7, 1));
	assert!(increment(12, 7, 1));
	assert!(increment(12, 7, 2));
	assert!(increment(10, 7, 1));
	assert!(increment(11, 8, 1));
	assert_eq!(snapshot(&rt, 12).data, serde_json::json!(4));
	rt.reload(Switches::default());
	collect(&rt, Duration::from_secs(2), |out| {
		out.iter()
			.any(|o| matches!(o,Out::UiFrame{frame,..} if frame.epoch!=epoch))
	});
	assert_ne!(rt.ui_checkpoint(1).unwrap().epoch, epoch);
	let persisted: serde_json::Value =
		serde_json::from_slice(&fs::read(tmp.path().join("data/model/kv.json")).unwrap()).unwrap();
	assert_eq!(persisted["retired"], true);
	click(&rt, 10, epoch, "global");
	assert!(!rt.ui_router().deliver_ui_event(
		1,
		crate::replica::UiInput::new(
			epoch,
			false,
			crate::replica::UiEvent::named("n", "increment", ""),
		),
		None,
		7,
		3,
	));
	assert_eq!(
		rt.ui_checkpoint(1).unwrap().data,
		serde_json::json!(4),
		"queued old-instance input was rejected"
	);
	drop(link);
	assert!(rt.ui_checkpoint(1).is_none());
}

#[test]
fn plugin_input_rejects_the_displayed_checkpoint_until_a_replacement_draws() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	let write = |model: &str| {
		plugin(
			&plugins,
			"model",
			"[ui.main]\nentry=\"ui.luau\"\n[[blocks]]\nid=\"demo\"\ntitle=\"Demo\"",
			&format!(
				r#"tern.block.define("demo", {{init=function() return {{}} end,
				model=function() {model} end}})"#
			),
		);
	};
	write("return 1");
	fs::write(plugins.join("model/ui.luau"), "return {mount=function() end}").unwrap();
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	let launch = BlockLaunch { kind: "model.demo".into(), ..Default::default() };
	let _link = rt.start_block(1, &launch, 80, 24).unwrap();
	let drawn = |out: &[Out]| out.iter().any(|o| matches!(o, Out::UiFrame { .. }));
	collect(&rt, Duration::from_secs(2), drawn);
	let old = rt.ui_checkpoint(1).unwrap().epoch;
	let router = rt.ui_router();
	let send = |epoch, sequence| {
		router.deliver_ui_event(
			1,
			crate::replica::UiInput::new(
				epoch,
				false,
				crate::replica::UiEvent::named("field", "input", "edit"),
			),
			None,
			7,
			sequence,
		)
	};
	assert!(send(old, 1));
	// A model error holds the gap open without racing the replacement worker.
	write("error('no model')");
	rt.reload_one("model", Switches::default());
	ready(&rt, "model");
	assert_eq!(rt.ui_checkpoint(1).unwrap().epoch, old);
	assert!(!send(old, 1), "even a replay must check the live instance first");
	assert!(!send(old, 2));
	write("return 2");
	rt.reload(Switches::default());
	collect(&rt, Duration::from_secs(2), drawn);
	let new = rt.ui_checkpoint(1).unwrap();
	assert_eq!(new.data, json!(2));
	assert!(send(new.epoch, 1));
	assert!(!send(old, 3));
}

#[test]
fn a_view_block_a_model_block_and_a_mount_only_entry_share_a_package() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	let manifest = "[ui.side]\nentry = \"ui.luau\"\n[ui.rail]\nentry = \"ui.luau\"\n[[blocks]]\nid \
	                = \"board\"\ntitle = \"Board\"\n[[blocks]]\nid = \"panel\"\ntitle = \
	                \"Panel\"\nui = \"side\"\n";
	plugin(
		&plugins,
		"mixed",
		manifest,
		r#"
		local function define(id, draw, drawn)
			tern.block.define(id, {
				init = function(_, _, saved) return saved or { n = 0 } end,
				[draw] = drawn,
				key = function(s, key, cx)
					if key.name == "!" then error("bad key") end
					if key.name == "q" then cx:exit(0) return false end
					s.n += 1
					s.frame = pcall(cx.frame, cx, {{"focus", "main.0"}})
					s.blob = pcall(cx.blob, cx, "x", "image/png")
				end,
				save = function(s) return s end,
				unmount = function() error("bye") end,
			})
		end
		define("board", "view", function(s)
			return { main = tern.ui.col({ tern.ui.node("text", { text = "board " .. s.n }) }) }
		end)
		define("panel", "model", function(s) return "panel " .. s.n end)
		tern.on("command_started", function() error("no") end)
		"#,
	);
	// Each definition is held to its own block's kind.
	let swapped = |id: &str, draw: &str| {
		let host = format!(
			"for _, id in {{ \"board\", \"panel\" }} do tern.block.define(id, {{ init = function() \
			 end, {draw} = function() end }}) end"
		);
		plugin(&plugins, id, manifest, &host);
	};
	swapped("views", "view");
	swapped("models", "model");
	for id in ["mixed", "views", "models"] {
		fs::write(
			plugins.join(id).join("ui.luau"),
			"return {mount=function(ui,data) ui.el('n','','p');ui.text('n',data) end}",
		)
		.unwrap();
	}
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "mixed");
	for (id, says) in [("views", "panel: `model` must be"), ("models", "board: `view` must be")] {
		let entry = rt.catalog().plugins.iter().find(|e| e.id == id).unwrap();
		assert!(
			matches!(&entry.status, Status::Failed(e) if e.contains(says)),
			"{id}: {:?}",
			entry.status
		);
	}

	let start = |pane: u64, kind: &str| {
		let launch = BlockLaunch { kind: kind.into(), ..BlockLaunch::default() };
		rt.start_block(pane, &launch, 80, 24).expect("starts")
	};
	let (mut board, mut panel) = (start(1, "mixed.board"), start(2, "mixed.panel"));
	let model = |outs: &[Out]| {
		outs.iter().rev().find_map(|o| match o {
			Out::UiFrame { pane: 2, frame } => Some(frame.data.clone()),
			_ => None,
		})
	};
	let shown = |rt: &Runtime, n: u32| {
		let (text, data) = (format!("board {n}"), json!(format!("panel {n}")));
		let outs = collect(rt, Duration::from_secs(5), |o| {
			bytes(o, 1).contains(&text) && model(o).as_ref() == Some(&data)
		});
		assert!(bytes(&outs, 1).contains(&text), "{outs:?}");
		assert_eq!(model(&outs), Some(data));
		assert_eq!(bytes(&outs, 2), "", "a model block writes no terminal output");
		assert!(rt.ui_checkpoint(1).is_none(), "a view block has no UI image");
		outs
	};
	let outs = shown(&rt, 0);
	assert!(bytes(&outs, 1).contains("\"role\":\"plugin.mixed.board\""), "{outs:?}");

	// Raw frames and blobs are the view block's alone.
	board.write(b"+");
	panel.write(b"+");
	let saved = |outs: &[Out], pane: u64| {
		outs.iter().rev().find_map(|o| match o {
			Out::PaneState { pane: p, state } if *p == pane => {
				serde_json::from_str::<Value>(state).ok()
			},
			_ => None,
		})
	};
	let outs = collect(&rt, Duration::from_secs(5), |o| {
		saved(o, 1).is_some_and(|s| s["n"] == 1) && saved(o, 2).is_some_and(|s| s["n"] == 1)
	});
	assert_eq!(saved(&outs, 1), Some(json!({"n": 1, "frame": true, "blob": true})));
	assert_eq!(saved(&outs, 2), Some(json!({"n": 1, "frame": false, "blob": false})));

	// Both come back from their saved state.
	rt.reload(Switches::default());
	shown(&rt, 1);
	rt.drain();

	// A hook goes by its block's kind (an event's by the package, whatever
	// block its pane shows), and only a surface closes.
	rt.hook(HostEvent::CommandStarted { pane: 1, line: "x".into(), cwd: None });
	let outs = collect(&rt, Duration::from_secs(5), |o| !toasts(o).is_empty());
	assert!(
		matches!(toasts(&outs)[..], [Effect::Toast { text, .. }] if text == "Plugin mixed: command_started#1 failed"),
		"{outs:?}"
	);
	let ends = |link: &mut Box<dyn stencil_term::Link>, pane: u64| {
		link.write(b"!");
		link.write(b"q");
		let outs = collect(&rt, Duration::from_secs(5), |o| toasts(o).len() == 2);
		assert!(
			outs
				.iter()
				.any(|o| matches!(o, Out::PaneExit { pane: p, status: 0 } if *p == pane))
		);
		let failed: Vec<String> = toasts(&outs)
			.into_iter()
			.filter_map(|t| match t {
				Effect::Toast { text, .. } => Some(text.clone()),
				_ => None,
			})
			.collect();
		(failed, bytes(&outs, pane))
	};
	let (failed, closed) = ends(&mut board, 1);
	assert_eq!(failed, ["Plugin mixed: board.key failed", "Plugin mixed: board.1.unmount failed"]);
	assert!(closed.contains("\x1b_tsp;x;"), "{closed:?}");
	let (failed, closed) = ends(&mut panel, 2);
	assert_eq!(failed, [
		"Plugin mixed: panel.key#2 failed",
		"Plugin mixed: panel.2.unmount#2 failed"
	]);
	assert_eq!(closed, "");
}

#[test]
fn a_reload_that_changes_a_blocks_kind_drops_what_the_old_one_showed() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	// `model` draws with the UI entry, `view` with a surface; `mute` is a UI
	// block that never publishes a model.
	let write = |model: &str, view: &str| {
		let manifest = format!(
			"[ui.side]\nentry = \"ui.luau\"\n[[blocks]]\nid = \"{model}\"\ntitle = \"M\"\nui = \
			 \"side\"\n[[blocks]]\nid = \"{view}\"\ntitle = \"V\"\n[[blocks]]\nid = \"mute\"\ntitle \
			 = \"N\"\nui = \"side\"\n"
		);
		let host = format!(
			r#"
			local init = function() return {{}} end
			tern.block.define("{model}", {{ init = init, model = function() return "model" end }})
			tern.block.define("{view}", {{ init = init, view = function()
				return {{ main = tern.ui.col({{ tern.ui.text("view") }}) }}
			end }})
			tern.block.define("mute", {{ init = init, model = function() error("no") end }})
			"#
		);
		plugin(&plugins, "swap", &manifest, &host);
		fs::write(plugins.join("swap/ui.luau"), "return {mount=function() end}").unwrap();
	};
	write("a", "b");
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "swap");
	let start = |pane: u64, kind: &str| {
		let launch = BlockLaunch { kind: kind.into(), ..BlockLaunch::default() };
		rt.start_block(pane, &launch, 80, 24).expect("starts")
	};
	let _links = (start(1, "swap.a"), start(2, "swap.b"), start(3, "swap.mute"));
	let drawn = |outs: &[Out], model: u64, view: u64| {
		has_frame(outs, view)
			&& outs
				.iter()
				.any(|o| matches!(o, Out::UiFrame { pane, .. } if *pane == model))
	};
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	let outs = collect(&rt, Duration::from_secs(5), |o| drawn(o, 1, 2));
	assert!(drawn(&outs, 1, 2), "{outs:?}");
	crate::block::feed_screen(&mut screen, 2, &outs);
	assert!(screen.surfaces().iter().any(|s| s.is_open()));

	write("b", "a");
	rt.reload(Switches::default());
	let outs = collect(&rt, Duration::from_secs(5), |o| drawn(o, 2, 1));
	assert!(drawn(&outs, 2, 1), "{outs:?}");
	assert!(rt.ui_checkpoint(1).is_none(), "a reconnecting window gets no old model");
	assert!(rt.ui_checkpoint(2).is_some());
	crate::block::feed_screen(&mut screen, 2, &outs);
	assert!(!screen.surfaces().iter().any(|s| s.is_open()), "the old view closed");
	assert_eq!(bytes(&outs, 3), "", "a UI block that never drew has no surface to close");

	// A model still queued when `view` takes over never reaches a window.
	let launch = BlockLaunch { kind: "swap.b".into(), ..BlockLaunch::default() };
	let _link = rt.start_block(4, &launch, 80, 24).expect("starts");
	let end = Instant::now() + Duration::from_secs(5);
	while rt.ui_checkpoint(4).is_none() && Instant::now() < end {
		std::thread::sleep(Duration::from_millis(5));
	}
	assert!(rt.ui_checkpoint(4).is_some());
	write("a", "b");
	rt.reload(Switches::default());
	let outs = collect(&rt, Duration::from_secs(5), |o| drawn(o, 1, 4));
	assert!(drawn(&outs, 1, 4), "{outs:?}");
	assert!(
		!outs
			.iter()
			.any(|o| matches!(o, Out::UiFrame { pane: 4, .. })),
		"{outs:?}"
	);
}

#[test]
fn browser_vms_reach_only_approved_same_connection_grants_through_the_broker() {
	use std::{rc::Rc, sync::Arc};

	use crate::replica::cap::{Access, Capability, Caps, Signal};
	struct Who(Signal);
	impl Capability for Who {
		fn request(
			&self,
			cx: &Access,
			_: &str,
			_: &serde_json::Value,
		) -> Result<serde_json::Value, String> {
			Ok(serde_json::json!({ "conn": cx.host, "pane": cx.pane }))
		}

		fn signal(&self) -> &Signal {
			&self.0
		}
	}
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"grants",
		"[ui.main]\nentry=\"ui.luau\"\ncapabilities=[\"git\", \
		 \"files\"]\n[[blocks]]\nid=\"b\"\ntitle=\"B\"",
		r#"tern.block.define("b",{init=function() return {} end, model=function() return 0 end})"#,
	);
	fs::write(
		plugins.join("grants/ui.luau"),
		r#"return {mount=function(ui)
			ui.el("t","","p")
			local ok, r = pcall(ui.cap.request, "git", "who")
			local files = pcall(ui.cap.request, "files", "who")
			ui.text("t", (ok and ("conn=" .. r.conn .. " pane=" .. r.pane) or "denied") .. (files and " files" or ""))
		end}"#,
	)
	.unwrap();
	let rt = runtime(&plugins, &tmp.path().join("data"));
	let built = Arc::new(parking_lot::Mutex::new(Vec::<(u64, Vec<String>)>::new()));
	let log = built.clone();
	rt.set_broker(Arc::new(move |access: &Rc<Access>, _: super::BrokerCx| {
		log.lock().push((access.host, access.names().to_vec()));
		let caps = Caps::default();
		caps.grant("git", Rc::new(Who(Signal::default())));
		caps.grant("files", Rc::new(Who(Signal::default())));
		super::BrokerGrant { caps, pump: None }
	}));
	let _link = rt
		.start_block(1, &BlockLaunch { kind: "grants.b".into(), ..Default::default() }, 80, 24)
		.unwrap();
	collect(&rt, Duration::from_secs(2), |out| out.iter().any(|o| matches!(o, Out::UiFrame { .. })));
	let shown = |rt: &Runtime, conn: u64, subscribe: bool| {
		if subscribe {
			rt.ui_subscribe(1, conn);
		}
		let outs = collect(rt, Duration::from_secs(2), |o| {
			o.iter()
				.any(|o| matches!(o, Out::UiReplica { conn: c, .. } if *c == conn))
		});
		outs
			.into_iter()
			.find_map(|o| match o {
				Out::UiReplica { conn: c, frame, .. } if c == conn => Some(format!("{:?}", frame.ops)),
				_ => None,
			})
			.unwrap()
	};
	let denied = shown(&rt, 10, true);
	assert!(denied.contains("denied"), "declared but unapproved: {denied}");
	assert!(built.lock().is_empty(), "nothing is built for an unapproved entry");

	let approvals = |names: &[&str]| {
		[("grants/main".to_owned(), names.iter().map(|n| (*n).to_owned()).collect())]
			.into_iter()
			.collect()
	};
	rt.set_approvals(approvals(&["git", "db"]));
	let granted = shown(&rt, 10, false);
	assert!(granted.contains("conn=10 pane=1"), "{granted}");
	assert!(
		!granted.contains("files"),
		"an approved name the entry never declared or a declared one never approved stays out"
	);
	assert_eq!(built.lock().last().cloned(), Some((10, vec!["git".to_owned()])));
	let other = shown(&rt, 11, true);
	assert!(other.contains("conn=11 pane=1"), "each connection leases for itself: {other}");

	rt.set_approvals(approvals(&[]));
	let withdrawn = shown(&rt, 10, false);
	assert!(withdrawn.contains("denied"), "a withdrawn approval re-leases at once: {withdrawn}");
}

#[test]
fn undefined_declarations_fail_the_plugin() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(&plugins, "lensless", "[[lenses]]\nid = \"l\"\nmatch = [\"x *\"]\n", "");
	plugin(&plugins, "broken", "", "error('boom')");
	plugin(&plugins, "off", "", "");
	let rt = Runtime::load(
		Paths { plugins, data: tmp.path().join("data") },
		Switches { enabled: true, disabled: vec!["off".into()] },
		Wake::Noop,
		Clock::default(),
	);
	let status = |id: &str| {
		rt.catalog()
			.plugins
			.iter()
			.find(|e| e.id == id)
			.map(|e| e.status.clone())
	};
	let Some(Status::Failed(error)) = status("lensless") else {
		panic!("{:?}", rt.catalog());
	};
	assert!(error.contains("lens l is declared"), "{error}");
	assert!(matches!(status("broken"), Some(Status::Failed(e)) if e.contains("boom")));
	assert_eq!(status("off"), Some(Status::Disabled));
	let run = Invocation { line: "x y", typed: "x y", cwd: None };
	assert!(rt.catalog().claim(&Command::parse(&run).unwrap()).is_none());
}

#[test]
fn a_block_opens_its_surface_in_its_font() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	let blocks = "[[blocks]]\nid = \"dash\"\ntitle = \"Dash\"\n";
	let define = |font: &str| {
		format!(
			r#"tern.block.define("dash", {{
				font = "{font}",
				init = function() return {{}} end,
				view = function()
					return {{ main = tern.ui.col({{ tern.ui.node("text", {{ text = "hi" }}) }}) }}
				end,
			}})"#
		)
	};
	plugin(&plugins, "dash", blocks, &define("sans"));
	plugin(&plugins, "serif", blocks, &define("serif"));
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "dash");
	let failed = rt
		.catalog()
		.plugins
		.iter()
		.find(|e| e.id == "serif")
		.map(|e| e.status.clone());
	assert!(
		matches!(&failed, Some(Status::Failed(e)) if e.contains("unknown font \"serif\"")),
		"{failed:?}"
	);

	let launch = BlockLaunch { kind: "dash.dash".into(), ..BlockLaunch::default() };
	let _link = rt.start_block(5, &launch, 80, 24).expect("starts");
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 5));
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	crate::block::feed_screen(&mut screen, 5, &outs);
	let surface = screen
		.surfaces()
		.iter()
		.find(|s| s.is_open())
		.expect("the block's surface");
	assert_eq!(surface.font(), stencil_term::SurfaceFont::Sans);
}

#[test]
fn a_block_can_fill_a_windowed_picker_after_scrolling() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"history",
		"[[blocks]]\nid = \"list\"\ntitle = \"History\"\n",
		r#"
		local ui = tern.ui
		tern.block.define("list", {
			init = function() return {first = 0, last = 1} end,
			view = function(s)
				local items, order = {}, {}
				for i = s.first, s.last - 1 do
					local id = "s" .. i
					table.insert(order, id)
					table.insert(items, {id = id, label = "Session " .. i})
				end
				return {layer = ui.col({ui.node("picker", {
					key = "sessions", layout = "rows", items = items, order = order,
					window = {at = s.first, size = 100000},
				})})}
			end,
			event = function(s, ev)
				if ev.ev == "range" and ev.id == "layer.sessions" then
					s.first, s.last = ev.from, ev.to
				end
			end,
		})
		"#,
	);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "history");
	let launch = BlockLaunch { kind: "history.list".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(5, &launch, 80, 24).expect("starts");
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	let start = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 5));
	crate::block::feed_screen(&mut screen, 5, &start);
	link.write(
		b"\x1b_tsp;e;{\"ev\":\"range\",\"id\":\"layer.sessions\",\"from\":99998,\"to\":100000}\x1b\\",
	);
	let update = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 5));
	crate::block::feed_screen(&mut screen, 5, &update);
	let surface = screen.surfaces().iter().find(|s| s.is_open()).unwrap();
	let props = surface.doc().get("layer.sessions").unwrap().props();
	assert_eq!(props["window"], json!({"at": 99998, "size": 100000}));
	assert_eq!(props["order"], json!(["s99998", "s99999"]));
	assert_eq!(props["items"][1]["label"], "Session 99999");
}

#[test]
fn a_block_opts_into_native_editing_and_hears_its_edits() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	let blocks = "[[blocks]]\nid = \"pad\"\ntitle = \"Pad\"\n";
	plugin(
		&plugins,
		"pad",
		blocks,
		r#"
		tern.block.define("pad", {
			features = { "edit", "undo", "edit" },
			init = function() return { text = "hello" } end,
			view = function(s)
				return { main = tern.ui.col({ tern.ui.node("editor", { text = s.text }) }) }
			end,
			event = function(s, ev, cx)
				if ev.ev == "edit" then
					s.text = s.text:sub(1, ev.from) .. ev.text .. s.text:sub(ev.to + 1)
					cx:frame({{"focus", "main.0"}})
				end
			end,
			save = function(s) return s.text end,
		})
		"#,
	);
	plugin(
		&plugins,
		"later",
		blocks,
		r#"
		tern.block.define("pad", {
			features = { "later" },
			init = function() return {} end,
			view = function() return {} end,
		})
		"#,
	);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "pad");
	let failed = rt
		.catalog()
		.plugins
		.iter()
		.find(|e| e.id == "later")
		.map(|e| e.status.clone());
	assert!(
		matches!(&failed, Some(Status::Failed(e)) if e.contains("unknown feature \"later\"")),
		"{failed:?}"
	);

	let launch = BlockLaunch { kind: "pad.pad".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(5, &launch, 80, 24).expect("starts");
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 5));
	let started = bytes(&outs, 5);
	assert!(started.contains("\"features\":[\"edit\",\"undo\"]"), "{started:?}");
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	crate::block::feed_screen(&mut screen, 5, &outs);
	let features = screen.surfaces().features();
	assert!(features.edit && features.undo, "{features:?}");

	link.write(
		b"\x1b_tsp;e;{\"ev\":\"edit\",\"id\":\"main.0\",\"from\":0,\"to\":5,\"text\":\"bye\",\
		\"cursor\":3,\"len\":5}\x1b\\",
	);
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	assert_eq!(state(&outs), Some("\"bye\""));
	crate::block::feed_screen(&mut screen, 5, &outs);
	let surface = screen.surfaces().iter().find(|s| s.is_open()).unwrap();
	assert_eq!(surface.doc().node_text("main.0"), Some("bye"));
	assert_eq!(surface.doc().focus(), Some("main.0"));
	assert_eq!(surface.seq(), 3); // initial view, edited view, authored focus frame
}

#[test]
fn a_chat_block_opens_inline_and_hears_sends_only_when_it_takes_them() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	let chat = "[[blocks]]\nid = \"chat\"\ntitle = \"Chat\"\n";
	let blocks = format!("{chat}[[blocks]]\nid = \"quiet\"\ntitle = \"Quiet\"\n");
	let define = |id: &str, options: &str| {
		format!(
			r#"tern.block.define("{id}", {{
				{options}
				init = function() return {{ seen = "" }} end,
				view = function(s)
					return {{ main = tern.ui.col({{ tern.ui.node("text", {{ text = s.seen }}) }}) }}
				end,
				event = function(s, ev)
					s.seen = s.seen .. ev.ev .. (ev.text and (":" .. ev.text) or "") .. ","
				end,
				save = function(s) return s end,
			}})"#
		)
	};
	let host = format!(
		"{}\n{}",
		define("chat", r#"features = { "send" }, mode = "inline", chat = true,"#),
		define("quiet", ""),
	);
	plugin(&plugins, "talk", &blocks, &host);
	plugin(&plugins, "flow", chat, &define("chat", r#"mode = "flow","#));
	plugin(&plugins, "maybe", chat, &define("chat", r#"chat = "yes","#));
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "talk");
	let failure = |id: &str| {
		rt.catalog()
			.plugins
			.iter()
			.find(|e| e.id == id)
			.and_then(|e| match &e.status {
				Status::Failed(error) => Some(error.clone()),
				_ => None,
			})
			.unwrap_or_default()
	};
	assert!(failure("flow").contains("unknown mode \"flow\""), "{}", failure("flow"));
	assert!(failure("maybe").contains("`chat` must be a boolean"), "{}", failure("maybe"));

	let send = b"\x1b_tsp;e;{\"ev\":\"send\",\"id\":\"main.0\",\"text\":\"hi\"}\x1b\\";
	let action = b"\x1b_tsp;e;{\"ev\":\"action\",\"id\":\"main.0\",\"act\":\"go\"}\x1b\\";

	let launch = BlockLaunch { kind: "talk.chat".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(5, &launch, 80, 24).expect("starts");
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 5));
	let started = bytes(&outs, 5);
	assert!(started.contains("\"features\":[\"send\"]"), "{started:?}");
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	crate::block::feed_screen(&mut screen, 5, &outs);
	assert!(screen.surfaces().features().send);
	let surface = screen
		.surfaces()
		.iter()
		.find(|s| s.is_open())
		.expect("the block's surface");
	assert!(surface.chat() && started.contains("\"mode\":\"inline\""), "{started:?}");
	link.write(send);
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	assert_eq!(state(&outs), Some(r#"{"seen":"send:hi,"}"#));
	crate::block::feed_screen(&mut screen, 5, &outs);
	// Clearing erases the inline surface's anchor: it opens again, at the
	// top, with the whole view, and the old one goes.
	link.clear();
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 5));
	let cleared = bytes(&outs, 5);
	assert!(cleared.starts_with("\x1b[H\x1b[2J\x1b[3J\x1b_tsp;o;"), "{cleared:?}");
	crate::block::feed_screen(&mut screen, 5, &outs);
	assert_eq!(screen.surfaces().iter().count(), 1);
	let surface = screen
		.surfaces()
		.iter()
		.find(|s| s.is_open())
		.expect("the block's surface");
	assert!(surface.chat() && surface.doc().text().contains("send:hi,"));

	let launch = BlockLaunch { kind: "talk.quiet".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(6, &launch, 80, 24).expect("starts");
	collect(&rt, Duration::from_secs(5), |o| has_frame(o, 6));
	link.write(send);
	link.write(action);
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	assert_eq!(state(&outs), Some(r#"{"seen":"action,"}"#));
}

#[test]
fn a_block_status_ends_with_it_unless_it_finished_or_failed() {
	use stencil_term::status::State;

	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"st",
		"[[blocks]]\nid = \"job\"\ntitle = \"Job\"\n",
		r#"
		tern.block.define("job", {
			init = function() return { errors = {} } end,
			view = function(s)
				local count = tern.ui.node("text", { text = tostring(#s.errors) })
				return { main = tern.ui.col({ count }) }
			end,
			event = function(s, ev, cx)
				if ev.act == "work" then
					cx:status("working", { progress = 40, msg = "Building" })
				elseif ev.act == "done" then
					cx:status("done", { msg = "Built" })
				elseif ev.act == "bad" then
					for _, args in {
						{ "clear" },
						{ "blocked", { kind = "money" } },
						{ "working", { progress = 120 } },
						{ "idle", { msg = string.rep("x", 2049) } },
					} do
						local _, err = pcall(cx.status, cx, args[1], args[2])
						table.insert(s.errors, tostring(err))
					end
				elseif ev.act == "end" then
					cx:exit(0)
				end
			end,
			save = function(s) return s.errors end,
		})
		"#,
	);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "st");
	let act = |act: &str| format!("\x1b_tsp;e;{{\"ev\":\"action\",\"act\":\"{act}\"}}\x1b\\");
	let exited = |outs: &[Out], pane: u64| {
		outs
			.iter()
			.any(|o| matches!(o, Out::PaneExit { pane: p, .. } if *p == pane))
	};

	let launch = BlockLaunch { kind: "st.job".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(7, &launch, 80, 24).expect("starts");
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	let outs = collect(&rt, Duration::from_secs(5), |o| has_frame(o, 7));
	crate::block::feed_screen(&mut screen, 7, &outs);

	link.write(act("bad").as_bytes());
	let outs = collect(&rt, Duration::from_secs(5), |o| state(o).is_some());
	let errors: Vec<String> = serde_json::from_str(state(&outs).unwrap()).unwrap();
	for (error, says) in errors.iter().zip([
		"cx:status: unknown state \"clear\"",
		"cx:status: unknown kind \"money\"",
		"cx:status: progress 120 is outside 0-100",
		"cx:status: msg is 2049 bytes, over 2048",
	]) {
		assert!(error.contains(says), "{error}");
	}
	assert_eq!(errors.len(), 4);

	link.write(act("work").as_bytes());
	let outs = collect(&rt, Duration::from_secs(5), |o| bytes(o, 7).contains("\x1b]7501;"));
	crate::block::feed_screen(&mut screen, 7, &outs);
	let record = screen.status().current().cloned().expect("a record");
	assert_eq!(
		(record.state, record.progress, record.msg.as_deref(), record.app.as_deref()),
		(State::Working, Some(40), Some("Building"), Some("st"))
	);
	link.write(act("end").as_bytes());
	let outs = collect(&rt, Duration::from_secs(5), |o| exited(o, 7));
	crate::block::feed_screen(&mut screen, 7, &outs);
	assert!(screen.status().is_empty(), "{:?}", screen.status().current());

	let mut link = rt.start_block(8, &launch, 80, 24).expect("starts");
	let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
	collect(&rt, Duration::from_secs(5), |o| has_frame(o, 8));
	link.write(act("work").as_bytes());
	link.write(act("done").as_bytes());
	link.write(act("end").as_bytes());
	let outs = collect(&rt, Duration::from_secs(5), |o| exited(o, 8));
	crate::block::feed_screen(&mut screen, 8, &outs);
	let record = screen.status().current().cloned().expect("the done record");
	assert_eq!((record.state, record.msg.as_deref()), (State::Done, Some("Built")));
}

#[test]
fn a_spinning_handler_trips_and_the_worker_keeps_serving() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"spin",
		"",
		r#"
		tern.on("command_started", function() while true do end end)
		tern.on("spawn", function(spec) spec.env.SPUN = "1"; return spec end)
		"#,
	);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "spin");
	rt.hook(HostEvent::CommandStarted { pane: 2, line: "x".into(), cwd: None });
	let outs = collect(&rt, Duration::from_secs(10), |o| !toasts(o).is_empty());
	let [Effect::Toast { text, sub, .. }] = toasts(&outs)[..] else {
		panic!("{outs:?}");
	};
	assert_eq!(text, "Plugin spin: command_started failed");
	assert!(sub.as_deref().is_some_and(|s| s.contains("exceeded")), "{sub:?}");
	assert!(matches!(outs[0], Out::Effects { to: Target::Pane(2), .. }));
	let spec = filtered(&rt, &SpawnSpec::default());
	assert_eq!(spec.env, [("SPUN".into(), "1".into())]);
	// The paused hook shows in the catalog `tern plugin list` reads.
	let catalog = Catalog::from_json(&rt.catalog_json()).expect("the catalog reads");
	let spin = catalog
		.plugins
		.iter()
		.find(|e| e.id == "spin")
		.expect("spin");
	assert_eq!(spin.paused, ["command_started"]);
}

#[test]
fn reloading_one_plugin_leaves_the_others_running() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(&plugins, "keep", "", "");
	plugin(&plugins, "fix", "", "error('boom')");
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "keep");
	let status = |rt: &Runtime, id: &str| {
		rt.catalog()
			.plugins
			.iter()
			.find(|e| e.id == id)
			.map(|e| e.status.clone())
	};
	assert!(matches!(status(&rt, "fix"), Some(Status::Failed(_))));
	let keep = rt
		.workers
		.iter()
		.find(|w| w.id == "keep")
		.map(|w| w.tx.clone())
		.expect("keep runs");
	plugin(&plugins, "fix", "", "");
	assert!(rt.reload_one("fix", Switches::default()), "the catalog changed");
	assert_eq!(status(&rt, "fix"), Some(Status::Ready));
	assert!(
		rt.workers
			.iter()
			.any(|w| w.id == "keep" && w.tx.same_channel(&keep)),
		"the other plugin kept its worker"
	);
	assert_eq!(rt.catalog().plugins.len(), 2);
}

/// The `cx:open` effects in `outs`, with where each goes.
fn opens(outs: &[Out]) -> Vec<(Target, String)> {
	outs
		.iter()
		.flat_map(|o| match o {
			Out::Effects { to, effects } => effects
				.iter()
				.filter_map(|e| match e {
					Effect::Open(target) => Some((to.clone(), target.clone())),
					_ => None,
				})
				.collect(),
			_ => Vec::new(),
		})
		.collect()
}

#[test]
fn a_block_event_opens_in_the_window_that_sent_it() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"links",
		"[[blocks]]\nid = \"links\"\ntitle = \"Links\"\n",
		r#"
		tern.block.define("links", {
			init = function() return {} end,
			view = function() return {} end,
			event = function(s, ev, cx)
				if ev.act == "here" then
					cx:open("https://x/" .. (ev.window or "none") .. "/" .. tostring(ev.client))
				else
					cx:open("https://pinned", { window = "9" })
				end
			end,
		})
		"#,
	);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "links");
	let launch = BlockLaunch { kind: "links.links".into(), ..BlockLaunch::default() };
	let mut link = rt.start_block(5, &launch, 80, 24).expect("starts");
	let here = b"\x1b_tsp;e;{\"ev\":\"action\",\"id\":\"main\",\"act\":\"here\"}\x1b\\";

	rt.set_origin(Some(Origin { conn: 7, window: "2".into() }));
	link.write(here);
	rt.set_origin(None);
	let outs = collect(&rt, Duration::from_secs(5), |o| !opens(o).is_empty());
	assert_eq!(opens(&outs), [(Target::Client { pane: Some(5), conn: 7 }, "https://x/2/7".into())]);

	// Input no window is named for keeps the pane's windows.
	link.write(here);
	let outs = collect(&rt, Duration::from_secs(5), |o| !opens(o).is_empty());
	assert_eq!(opens(&outs), [(Target::Pane(5), "https://x/none/nil".into())]);

	rt.set_origin(Some(Origin { conn: 7, window: "2".into() }));
	link.write(b"\x1b_tsp;e;{\"ev\":\"action\",\"id\":\"main\",\"act\":\"pin\"}\x1b\\");
	rt.set_origin(None);
	let outs = collect(&rt, Duration::from_secs(5), |o| !opens(o).is_empty());
	assert_eq!(opens(&outs), [(
		Target::Window { pane: Some(5), key: "9".into() },
		"https://pinned".into()
	)]);
}

/// What `tern.pane.write` sent, in order.
#[cfg(unix)]
fn writes(outs: &[Out]) -> String {
	outs
		.iter()
		.filter_map(|o| match o {
			Out::PaneWrite { bytes, .. } => Some(String::from_utf8_lossy(bytes).into_owned()),
			_ => None,
		})
		.collect()
}

/// A plugin whose first load starts the children `runs` (Lua calls) and
/// whose every load reports `unload` and `process_exit` through
/// `tern.pane.write`; a child waits for a file `go` in the plugin folder
/// with `while [ ! -e go ]; do sleep 0.02; done`.
#[cfg(unix)]
fn supervisor(plugins: &Path, runs: &str) {
	plugin(
		plugins,
		"sup",
		"",
		&format!(
			r#"
			if not tern.fs.exists("started") then
				tern.fs.write("started", ""):next(function(_, err)
					assert(not err, err)
					{runs}
					tern.pane.write(1, "started;")
				end)
			end
			tern.on("unload", function(cx) tern.pane.write(1, "unload;") end)
			tern.on("process_exit", function(ev, cx)
				local out, err = ev.stdout:gsub("\n", ","), ev.stderr:gsub("\n", ",")
				tern.pane.write(1, string.format("exit %s %d %s|%s %s;", tostring(ev.pid > 0), ev.status,
					out, err, tostring(ev.timed_out)))
			end)
			"#
		),
	);
}

#[cfg(unix)]
#[test]
fn a_reload_runs_unload_and_hands_a_running_childs_end_to_the_new_vm() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	supervisor(
		&plugins,
		r#"tern.process.run({"sh", "-c", "while [ ! -e go ]; do sleep 0.02; done; echo out; echo err >&2; exit 7"},
			function() tern.pane.write(1, "callback;") end)"#,
	);
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "sup");
	let outs = collect(&rt, Duration::from_secs(5), |o| writes(o).contains("started;"));
	assert_eq!(writes(&outs), "started;");
	rt.reload_one("sup", Switches::default());
	// The old VM is gone before the child ends: its callback went with it.
	let until = Instant::now() + Duration::from_secs(5);
	while Instant::now() < until
		&& rt
			.retired
			.iter()
			.any(|w| w.thread.as_ref().is_some_and(|t| !t.is_finished()))
	{
		thread::sleep(Duration::from_millis(5));
	}
	fs::write(plugins.join("sup/go"), "").unwrap();
	let outs = collect(&rt, Duration::from_secs(10), |o| writes(o).contains("exit"));
	assert_eq!(writes(&outs), "unload;exit true 7 out,|err, false;");
}

#[cfg(unix)]
#[test]
fn a_handed_over_child_is_reaped_killed_at_its_timeout_and_heard_after_the_handover() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	supervisor(
		&plugins,
		r#"tern.process.run({"sh", "-c", "echo early; while [ ! -e go ]; do sleep 0.02; done; echo late; exit 3"},
			function() end)
		tern.process.run({"sh", "-c", "echo slow; exec sleep 30"}, {timeout_ms = 1000}, function() end)"#,
	);
	let data = tmp.path().join("data");
	let mut old = runtime(&plugins, &data);
	ready(&old, "sup");
	let outs = collect(&old, Duration::from_secs(5), |o| writes(o).contains("started;"));
	assert_eq!(writes(&outs), "started;");
	old.stop();
	let handed = old.hand_over();
	assert_eq!(handed.len(), 2, "{handed:?}");
	assert!(
		handed
			.iter()
			.all(|h| h.plugin == "sup" && matches!(h.child, HandedChild::Running(_))),
		"{handed:?}"
	);
	drop(old);
	// The new image's plugin starts no child of its own: `started` is there.
	let mut new = runtime(&plugins, &data);
	new.adopt(handed);
	let outs = collect(&new, Duration::from_secs(10), |o| writes(o).contains("exit"));
	assert_eq!(writes(&outs), "exit true -1 slow,| true;", "killed at its timeout");
	fs::write(plugins.join("sup/go"), "").unwrap();
	let outs = collect(&new, Duration::from_secs(10), |o| writes(o).contains("exit"));
	assert_eq!(writes(&outs), "exit true 3 early,late,| false;", "reaped with its status");
}

/// On a manual clock a worker runs its timer once the clock reaches it, not
/// before: the owner hears of the deadline, the clock stays behind until the
/// worker ran the timer (`tern.now` reading the clock's time), and the owner
/// is woken once it did.
#[test]
fn a_manual_clock_runs_a_workers_timer_when_it_gets_there() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"clocked",
		"",
		r#"local tern = require("tern")
		tern.timer(1000, function() tern.kv.set("rang", tern.now()) end)"#,
	);
	let data = tmp.path().join("data");
	let clock = Clock::manual();
	let (tx, woken) = flume::bounded(1);
	let rt = Runtime::load(
		Paths { plugins, data: data.clone() },
		Switches::default(),
		Wake::Channel(tx),
		clock.clone(),
	);
	let wait = |what: &str, done: &dyn Fn() -> bool| {
		while !done() {
			woken
				.recv_timeout(Duration::from_secs(10))
				.unwrap_or_else(|_| panic!("never woken for {what}"));
		}
	};
	wait("the deadline", &|| clock.next_due_ms().is_some());
	assert_eq!(clock.next_due_ms(), Some(1000.0));
	let kv = data.join("clocked/kv.json");
	assert!(!clock.set(999.0), "not due yet");
	assert!(!clock.behind());
	assert!(!kv.exists(), "the timer ran early");
	assert!(clock.set(1000.0), "due now");
	wait("the timer to run", &|| !clock.behind());
	let stored: Value = serde_json::from_str(&fs::read_to_string(&kv).unwrap()).unwrap();
	assert_eq!(stored["rang"].as_f64(), Some(1000.0));
	assert_eq!(clock.next_due_ms(), None);
	drop(rt);
}

/// A host half's widgets render on its worker: at registration and at each
/// `tern.chrome.refresh` (from a timer here, where no `cx` reaches a
/// window), each change telling the owner; a render refreshing fails and
/// toasts, and a reload whose version registers none takes them back.
#[test]
fn host_widgets_render_on_the_worker_and_follow_refreshes() {
	const KATA: &str = r#"local tern = require("tern")
local held = 0
local ok, err = pcall(tern.chrome.widget, "Bad", { name = "x", render = function() end })
assert(not ok and string.find(tostring(err), "bad id", 1, true), tostring(err))
tern.chrome.widget("held", {
	name = "Held runs",
	icon = "pause",
	styles = { "ring", "text", "ring" },
	render = function()
		return { text = held .. " held", value = held / 4 }
	end,
})
tern.chrome.widget("loop", {
	name = "Loop",
	render = function()
		tern.chrome.refresh()
		return { text = "never" }
	end,
})
tern.timer(20, function()
	held += 2
	tern.chrome.refresh()
end)
"#;
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(&plugins, "kata", "", KATA);
	let mut rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "kata");
	let text = |rt: &Runtime| {
		rt.widgets()
			.iter()
			.find(|w| w.id == "held")
			.and_then(|w| w.view.as_ref())
			.map(|v| v.text.clone())
	};
	let outs = collect(&rt, Duration::from_secs(10), |_| text(&rt).as_deref() == Some("2 held"));
	assert!(outs.contains(&Out::Widgets), "the owner heard: {outs:?}");
	let widgets = rt.widgets();
	assert_eq!(widgets.len(), 2, "{widgets:?}");
	assert_eq!(widgets[0], HostWidget {
		plugin:         "kata".into(),
		id:             "held".into(),
		name:           "Held runs".into(),
		description:    String::new(),
		icon:           Some("pause".into()),
		styles:         vec!["ring".into(), "text".into()],
		style_revision: None,
		view:           Some(crate::widget::WidgetView {
			text: "2 held".into(),
			value: Some(0.5),
			..crate::widget::WidgetView::default()
		}),
	});
	assert_eq!(widgets[1].id, "loop");
	assert_eq!(widgets[1].view, None, "a render may not refresh");
	assert!(
		toasts(&outs).iter().any(
			|t| matches!(t, Effect::Toast { sub: Some(sub), .. } if sub.contains("not from a formatter"))
		),
		"{outs:?}"
	);

	plugin(&plugins, "kata", "", "");
	rt.reload_one("kata", Switches::default());
	let outs = collect(&rt, Duration::from_secs(10), |o| o.contains(&Out::Widgets));
	assert!(outs.contains(&Out::Widgets), "{outs:?}");
	assert_eq!(rt.widgets(), [], "the new version offers none");
}

#[test]
fn locale_changes_reach_workers_and_rerender_widgets_and_blocks() {
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(
		&plugins,
		"greeting",
		"locales = 'translations'\ndefault_locale = 'ar'\n[[blocks]]\nid = 'hello'\ntitle = \
		 'Hello'\n[l10n.ar.blocks.hello]\ntitle = 'مرحبا'\n",
		r#"local tern = require("tern")
local i18n = tern.i18n
local changed = "startup"
assert(i18n.t("fallback") == "default")
tern.on("locale", function(ev)
	assert(i18n.locale() == ev.locale and i18n.dir() == ev.dir)
	changed = ev.prev .. ">" .. ev.locale .. ":" .. ev.dir
end)
tern.chrome.widget("greeting", {
	name = "Greeting",
	render = function()
		return { text = i18n.locale() .. " " .. changed }
	end,
})
tern.block.define("hello", {
	init = function() return {} end,
	view = function()
		return { main = tern.ui.text({ tern.ui.span(i18n.t("greeting")) }) }
	end,
})
"#,
	);
	let locales = plugins.join("greeting/translations");
	fs::create_dir(&locales).unwrap();
	fs::write(locales.join("en.toml"), "greeting = 'Hello'").unwrap();
	fs::write(locales.join("ar.toml"), "greeting = 'مرحبا بالعالم'\nfallback = 'default'").unwrap();
	let mut rt =
		stencil_i18n::with_locale(Locale::EN, || runtime(&plugins, &tmp.path().join("data")));
	ready(&rt, "greeting");
	let launch = BlockLaunch { kind: "greeting.hello".into(), ..BlockLaunch::default() };
	let _link = rt.start_block(9, &launch, 80, 24).unwrap();
	let text = || {
		rt.widgets()
			.into_iter()
			.next()
			.and_then(|w| w.view)
			.map(|v| v.text)
	};
	let initial = collect(&rt, Duration::from_secs(2), |outs| {
		text().as_deref() == Some("en startup") && has_frame(outs, 9)
	});
	let started = bytes(&initial, 9);
	assert!(started.contains("\"t\":\"Hello\""), "{started:?}; {:?}", toasts(&initial));
	assert_eq!(text().as_deref(), Some("en startup"));

	let ar = Locale::parse("ar").unwrap();
	rt.set_locale(ar);
	let outs = collect(&rt, Duration::from_secs(2), |outs| {
		text().as_deref() == Some("ar en>ar:rtl") && has_frame(outs, 9)
	});
	let rendered = bytes(&outs, 9);
	assert!(rendered.contains("\"t\":\"مرحبا بالعالم\""), "{rendered:?}");
	assert!(rendered.contains("\x1b]2;مرحبا\x1b\\"), "{rendered:?}");
	assert!(outs.contains(&Out::Widgets));
	assert_eq!(text().as_deref(), Some("ar en>ar:rtl"));

	rt.reload_one("greeting", Switches::default());
	let outs = collect(&rt, Duration::from_secs(2), |outs| outs.contains(&Out::Widgets));
	assert!(outs.contains(&Out::Widgets), "{outs:?}");
	assert_eq!(rt.widgets()[0].view.as_ref().map(|view| view.text.as_str()), Some("ar startup"),);
}

/// A click on a button of a host widget's card reaches the plugin's
/// `widget_action` hooks with the widget's, the row's and the button's ids
/// and the clicking window's key, and a slider's release with the value it
/// ended on; the card's rows cross to the owner.
#[test]
fn widget_card_buttons_reach_the_host_half() {
	const DEV: &str = r#"local tern = require("tern")
local last = "none"
tern.chrome.widget("servers", {
	name = "Dev servers",
	render = function()
		return { text = last, card = {
			{ id = "web", label = "web", text = "http://localhost:3000",
				href = "http://localhost:3000", actions = { { id = "stop", label = "Stop" } } },
			{ id = "volume", label = "Volume", slider = { value = 0.5, max = 1, step = 0.1 } },
			{ text = "bad", href = "javascript:void(0)" },
		} }
	end,
})
tern.on("widget_action", function(ev, cx)
	last = `{ev.widget}/{ev.row}/{ev.act}={ev.value}@{ev.window}`
	tern.chrome.refresh()
end)
"#;
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(&plugins, "dev", "", DEV);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "dev");
	let view = |rt: &Runtime| {
		rt.widgets()
			.into_iter()
			.find(|w| w.id == "servers")
			.and_then(|w| w.view)
	};
	collect(&rt, Duration::from_secs(10), |_| view(&rt).is_some());
	let card = view(&rt).unwrap().card;
	assert_eq!(card.len(), 2, "the bad row is left out: {card:?}");
	assert_eq!(card[0].actions[0].id, "stop");
	assert_eq!(
		card[1]
			.slider
			.as_ref()
			.map(crate::widget::CardSlider::step_count),
		Some(11)
	);

	let act = |rt: &Runtime, row: &str, act: &str, value: Option<f64>, want: &str| {
		let action = crate::widget::WidgetAction {
			widget: "servers".into(),
			row: row.into(),
			act: act.into(),
			value,
		};
		let origin = Origin { conn: 3, window: "w1".into() };
		rt.widget_action("dev", action, Some(origin));
		collect(rt, Duration::from_secs(10), |_| view(rt).is_some_and(|v| v.text == want));
		assert_eq!(view(rt).map(|v| v.text).as_deref(), Some(want));
	};
	act(&rt, "web", "stop", None, "servers/web/stop=nil@w1");
	act(&rt, "volume", "change", Some(0.7), "servers/volume/change=0.7@w1");
}

/// A window's message (`cx.hosts:send`) reaches the plugin's `message`
/// hooks with its data and the window's key. What a hook returns answers
/// that call, for that window's connection; a hook may answer later with
/// `ev:reply`, and only the first answer counts. A plugin that listens to
/// none is answered at once that nothing does; one not running here takes
/// nothing.
#[test]
fn messages_reach_the_host_half_and_answer_their_call() {
	const FLEET: &str = r#"local tern = require("tern")
tern.on("message", function(ev, cx)
	if ev.data.later then
		tern.timer(5, function()
			ev:reply({ echo = ev.data.n, window = ev.window })
			ev:reply("dropped")
		end)
		return nil
	end
	return { echo = ev.data.n, window = ev.window }
end)
"#;
	let tmp = tempfile::tempdir().unwrap();
	let plugins = tmp.path().join("plugins");
	plugin(&plugins, "fleet", "", FLEET);
	plugin(&plugins, "deaf", "", r#"local tern = require("tern")"#);
	let rt = runtime(&plugins, &tmp.path().join("data"));
	ready(&rt, "fleet");
	ready(&rt, "deaf");
	let origin = Some(Origin { conn: 3, window: "w1".into() });
	assert!(rt.message("fleet", 1, String::from(r#"{"n":5}"#), origin.clone()));
	assert!(rt.message("fleet", 2, String::from(r#"{"n":6,"later":true}"#), origin));
	assert!(rt.message("deaf", 3, String::from("{}"), None));
	assert!(!rt.message("nobody", 4, String::from("{}"), None));
	let answers = |outs: &[Out]| {
		let mut answers: Vec<(Option<u64>, u64, Result<Value, String>)> = outs
			.iter()
			.filter_map(|o| match o {
				Out::Answer { conn, ticket, result } => Some((
					*conn,
					*ticket,
					result
						.clone()
						.map(|json| serde_json::from_str(&json).unwrap()),
				)),
				_ => None,
			})
			.collect();
		answers.sort_by_key(|a| a.1);
		answers
	};
	let outs = collect(&rt, Duration::from_secs(10), |outs| answers(outs).len() >= 3);
	let got = answers(&outs);
	assert_eq!(got.len(), 3, "one answer per call: {got:?}");
	assert_eq!(got[0], (Some(3), 1, Ok(json!({"echo": 5, "window": "w1"}))));
	assert_eq!(got[1], (Some(3), 2, Ok(json!({"echo": 6, "window": "w1"}))));
	assert_eq!(got[2].0, None);
	assert!(
		got[2]
			.2
			.as_ref()
			.is_err_and(|why| why.contains("no `message` handler")),
		"{got:?}"
	);
}
