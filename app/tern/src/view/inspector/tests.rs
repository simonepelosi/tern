//! Exercise the same event boundary as a real pane; no model or remote job.

use std::path::Path;

use serde_json::json;

use super::*;
use crate::{session::Session, settings::Settings};

#[test]
fn opening_mid_call_uses_the_running_rows_clock_not_the_last_wire_age() {
	use stencil_term::{Config, Screen};
	let mut screen = Screen::with_config(128, 48, Config { surfaces: true, ..Config::default() });
	// The recording's second frame replaces the live row with a stopped one.
	let recording = include_str!("../../../goldens/fixtures/phone-agents-tray.jsonl");
	let frames: Vec<_> = recording
		.lines()
		.filter(|line| {
			let message: serde_json::Value = serde_json::from_str(line).unwrap();
			message["body"]["s"] != 2
		})
		.collect();
	screen.feed(&crate::view::surface::recorded(&frames.join("\n")));
	let doc = screen.surfaces().live().unwrap().doc();
	let data = model::read_with_clocks(doc, 0, |id| (id == "k.a").then_some(11_100.));
	let clock = data
		.agents
		.iter()
		.find(|a| a.id == "CreditAudit")
		.unwrap()
		.clock
		.unwrap();
	assert_eq!(clock.anchored(1800.).text(5900.), "0:15");
}

/// Replayed documents have fresh identities, even in the same pane.
fn input(pane: u64, owner: NodeId, fixture: &str) -> Input {
	use stencil_term::{Config, Screen};
	let mut screen = Screen::with_config(128, 48, Config { surfaces: true, ..Config::default() });
	screen.feed(&crate::view::surface::recorded(fixture));
	let surface = screen.surfaces().live().unwrap();
	let doc = surface.doc();
	Input {
		source: Source { pane, instance: doc.epoch().instance() },
		owner,
		at: 0.,
		stamp: model::stamp(surface.key(), doc),
		locale: active_locale(),
		listening: true,
		data: model::read(doc, 0),
	}
}

#[test]
fn returning_to_a_chat_restores_navigation_even_on_a_new_surface() {
	let mut ui = Document::new();
	let a = ui.create(Tag::Div);
	let b = ui.create(Tag::Div);
	ui.append(ui.body(), a);
	ui.append(ui.body(), b);
	let fixture = include_str!("../../../goldens/fixtures/fleet-glance.jsonl");
	let mut s = State::new(input(1, a, fixture));
	s.options.sort = Sort::Name;
	s.options.filter = Filter::Live;
	s.options.query = "phone".into();
	s.searching = true;
	s.options.folded.insert("Audit".into());
	s.selected = Some("UxPhone".into());
	s.activity = true;
	s.refilter();
	let original = s.input.source.instance;
	s.update(&mut ui, input(2, b, fixture));
	assert_eq!(s.options.sort, Sort::Name);
	assert!(s.options.query.is_empty() && s.options.folded.is_empty());
	assert!(!s.searching && s.selected.is_none());
	s.options.sort = Sort::Recent;
	s.options.filter = Filter::Failed;
	s.update(&mut ui, input(1, a, fixture));
	assert_ne!(s.input.source.instance, original);
	assert_eq!(s.options.sort, Sort::Recent);
	assert_eq!(s.options.filter, Filter::Live);
	assert!(s.searching && s.activity && s.options.folded.contains("Audit"));
	assert_eq!(s.options.query, "phone");
	assert_eq!(s.agent().unwrap().id, "UxPhone");
	s.update(&mut ui, input(1, a, fixture));
	assert_eq!(s.agent().unwrap().id, "UxPhone");
	s.update(&mut ui, input(2, b, fixture));
	assert_eq!(s.options.filter, Filter::Failed);
}

#[test]
fn a_failed_agent_in_history_is_not_a_success_or_counted_twice() {
	let mut data =
		input(1, NodeId::default(), include_str!("../../../goldens/fixtures/omp-tray-done.jsonl"))
			.data;
	let mut opts = Options { filter: Filter::Failed, ..Options::default() };
	let failed = list::history(&data, &opts);
	assert_eq!(
		failed
			.entries
			.iter()
			.map(|e| e.id.as_str())
			.collect::<Vec<_>>(),
		["PathProbe"]
	);
	assert_eq!(failed.counts[Filter::Failed as usize], 1);
	assert_eq!(failed.counts[Filter::Done as usize], 5);
	opts.filter = Filter::Done;
	let done = list::history(&data, &opts);
	assert!(done.entries.iter().all(|e| e.id != "PathProbe"));
	assert_eq!(done.entries.len(), 5);
	data.agents.push(Agent {
		id: "PathProbe".into(),
		status: Some(tern_surface::fleet::Status::Failed),
		..Agent::default()
	});
	opts.filter = Filter::Failed;
	let repeated = list::history(&data, &opts);
	assert!(repeated.entries.is_empty());
	assert_eq!(repeated.counts[Filter::Failed as usize], 1);
}

#[test]
fn a_shut_history_stays_reachable_where_it_may_hold_a_match() {
	let mut data =
		input(1, NodeId::default(), include_str!("../../../goldens/fixtures/omp-tray-done.jsonl"))
			.data;
	data.done.as_mut().unwrap().entries.clear();
	let count = data.done.as_ref().unwrap().count;
	let row = |filter: Filter, query: &str| {
		let history =
			list::history(&data, &Options { filter, query: query.into(), ..Options::default() });
		history.group.map(|_| history.count)
	};
	assert_eq!(row(Filter::All, ""), Some(count));
	assert_eq!(row(Filter::Done, ""), Some(count));
	assert_eq!(row(Filter::Failed, ""), Some(count));
	assert_eq!(row(Filter::All, "probe"), Some(count));
	assert_eq!(row(Filter::Live, ""), None);
}

/// An app whose focused pane shows a recorded omp chat with agents.
fn chat(dir: &Path, agent_inspector: bool) -> (Tern, u64) {
	let settings =
		Settings { shell: String::from("/bin/sh"), agent_inspector, ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.to_owned(), true));
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let pane = app.session.focus_id().unwrap();
	let recording = include_str!("../../../goldens/fixtures/fleet-glance.jsonl");
	feed(&mut app, pane, &crate::view::surface::recorded(recording));
	(app, pane)
}

/// The program in `pane` writes `bytes`.
fn feed(app: &mut Tern, pane: u64, bytes: &[u8]) {
	app.stage.reclaim_terms(&mut app.session);
	app.session
		.pane_mut(pane)
		.unwrap()
		.term
		.as_mut()
		.unwrap()
		.screen_mut()
		.feed(bytes);
	app.render();
	app.stage.reclaim_terms(&mut app.session);
}

#[test]
fn a_chat_shows_nothing_of_the_inspector_while_its_setting_is_off() {
	let dir = tempfile::tempdir().unwrap();
	let (mut app, pane) = chat(dir.path(), false);
	assert!(available(&app, pane), "the chat has agents to inspect");
	let offered = |app: &Tern| {
		!app
			.ui
			.query_all(".tn-insp-t.offered, .tn-inspector.on")
			.unwrap()
			.is_empty()
	};
	assert!(!offered(&app));
	crate::view::inspector_dock::toggle(&mut app);
	assert!(offered(&app));
	app.stage.reclaim_terms(&mut app.session);
	crate::view::inspector_dock::toggle(&mut app);
	assert!(!offered(&app));
}

/// Where the first node `selector` matches shows.
fn rect(app: &mut Tern, selector: &str) -> stencil_ui::gfx::Rect {
	let node = app.ui.query_all(selector).unwrap()[0];
	app.ui.rect(node).raw()
}

/// The stage, the inspector and Files at rest, in frames from `at` on.
fn boxes(app: &mut Tern, at: f64) -> [stencil_ui::gfx::Rect; 3] {
	// The inspector takes its room once a frame fits the stage's size.
	for frame in 0..3 {
		let now = at + 500.0 * f64::from(frame);
		app.render();
		app.ui.update(now);
		stencil_window::Doc::fit(app, now);
	}
	[".tn-stage", ".tn-inspector", ".ft"].map(|selector| rect(app, selector))
}

#[test]
fn files_floating_on_the_right_stands_at_the_windows_edge_over_the_inspector() {
	let dir = tempfile::tempdir().unwrap();
	let (mut app, _) = chat(dir.path(), true);
	// Narrow enough for Files to float, wide enough for the inspector.
	app.ui.set_viewport(800.0, 720.0, 1.0);
	app.session.settings.file_tree.side = crate::settings::FilesSide::Right;
	app.change_chrome(|c| (c.files.width, c.files.open) = (350, true));
	let [stage, inspector, over] = boxes(&mut app, 0.0);
	assert!(app.ui.has_class(app.ui.root(), "ft-over"));
	assert!(inspector.w > 0.0 && (stage.max().x - inspector.x).abs() < 0.5, "{inspector:?}");
	assert!((over.max().x - inspector.max().x).abs() < 0.5, "{over:?}, {inspector:?}");

	crate::view::inspector_dock::toggle(&mut app);
	let [stage, _, alone] = boxes(&mut app, 2000.0);
	assert!((alone.x - over.x).abs() < 0.5, "Files moved: {over:?} → {alone:?}");
	assert!((stage.max().x - alone.max().x).abs() < 0.5, "{stage:?}, {alone:?}");
}

#[test]
fn files_on_the_right_stands_beyond_the_inspector_and_stays_put() {
	let dir = tempfile::tempdir().unwrap();
	let (mut app, _) = chat(dir.path(), true);
	app.session.settings.file_tree.side = crate::settings::FilesSide::Right;
	app.change_chrome(|c| c.files.open = true);
	let [stage, inspector, files] = boxes(&mut app, 0.0);
	assert!((stage.max().x - inspector.x).abs() < 0.5, "{stage:?}, {inspector:?}");
	assert!((inspector.max().x - files.x).abs() < 0.5, "{inspector:?}, {files:?}");

	crate::view::inspector_dock::toggle(&mut app);
	let [stage, _, alone] = boxes(&mut app, 2000.0);
	assert!((alone.x - files.x).abs() < 0.5, "Files moved: {files:?} → {alone:?}");
	assert!((stage.max().x - alone.x).abs() < 0.5, "{stage:?}, {alone:?}");

	// Hiding Files, the inspector travels out to the window's edge with it,
	// its resize edge on the seam all the way.
	crate::view::inspector_dock::toggle(&mut app);
	let [_, start, _] = boxes(&mut app, 4000.0);
	let seam = rect(&mut app, ".tn-insp-grip").x - start.x;
	crate::view::files::toggle(&mut app);
	app.ui.update(5100.0);
	let mid = rect(&mut app, ".tn-inspector");
	let grip = rect(&mut app, ".tn-insp-grip");
	let [_, end, _] = boxes(&mut app, 6000.0);
	assert!(start.x < mid.x && mid.x < end.x, "{start:?} → {mid:?} → {end:?}");
	assert!((grip.x - mid.x - seam).abs() < 0.5, "{grip:?} left the seam of {mid:?}");
}

#[test]
#[cfg(native)]
fn inspector_toggle_and_width_are_local_to_each_window() {
	use crate::{settings, view::inspector_dock};

	let dir = tempfile::tempdir().unwrap();
	let window = |settings| Tern::new(Session::new(settings, dir.path().to_owned(), true));
	let (mut a, mut b) = (window(Settings::default()), window(Settings::default()));
	let inspector = |app: &Tern| {
		let chrome = app.session.window_chrome();
		(chrome.agent_inspector, chrome.inspector_width)
	};

	let initial = inspector(&b);
	let width = settings::INSPECTOR_WIDTH_RANGE.1;
	inspector_dock::toggle(&mut a);
	inspector_dock::set_width(&mut a, width);

	// Headless sessions don't publish their saves.
	settings::publish(&a.session.settings);
	assert!(b.session.follow_saved().is_some(), "the other window takes the save on");
	assert_eq!(inspector(&a), (true, width));
	assert_eq!(inspector(&b), initial);
	assert_eq!(inspector(&window(b.session.settings.clone())), (true, width));
}

#[test]
fn controls_follow_the_live_agent_not_a_stale_pane_or_turn() {
	let dir = tempfile::tempdir().unwrap();
	let (mut app, pane) = chat(dir.path(), true);
	let source = Source { pane, instance: live(&app, pane).unwrap().doc().epoch().instance() };
	let actions = |app: &Tern| {
		app.stage
			.surfaces(pane)
			.unwrap()
			.heard()
			.filter(|e| e["ev"] == "action")
			.map(|e| (e["act"].as_str().unwrap().to_owned(), e["value"].as_str().unwrap().to_owned()))
			.collect::<Vec<_>>()
	};
	perform(&mut app, source, Verb::Steer, "UxPhone");
	perform(&mut app, source, Verb::Stop, "UxCharts");
	perform(&mut app, source, Verb::Retry, "UxCharts");
	assert_eq!(actions(&app), [
		("agent.steer".into(), "UxPhone".into()),
		("tray.retry".into(), "UxCharts".into())
	]);
	let surface = live(&app, pane).unwrap();
	let tray = model::tray(surface.doc()).unwrap();
	let agent = surface
		.doc()
		.children(tray)
		.find(|n| n.prop("ref").is_some_and(|v| v == "UxPhone"))
		.unwrap();
	let update =
		json!({"sf":surface.id(), "s":3, "ops":[["set", agent.id(), {"switchModel":true}]]});
	feed(&mut app, pane, format!("\x1b_tsp;f;{update}\x1b\\").as_bytes());
	perform(&mut app, source, Verb::Model, "UxPhone");
	perform(&mut app, source, Verb::Stop, "UxPhone");
	assert_eq!(&actions(&app)[2..], [
		("tray.model".into(), "UxPhone".into()),
		("tray.stop".into(), "UxPhone".into())
	]);
	let id = live(&app, pane).unwrap().id();
	let tray_id = model::tray(live(&app, pane).unwrap().doc()).unwrap().id();
	let readonly = json!({"sf":id,"s":4,"ops":[["set",tray_id,{"readonly":true}]]});
	feed(&mut app, pane, format!("\x1b_tsp;f;{readonly}\x1b\\").as_bytes());
	perform(&mut app, source, Verb::Retry, "UxCharts");
	perform(&mut app, source, Verb::Stop, "UxPhone");
	assert_eq!(actions(&app).len(), 4, "a read-only update revokes the old buttons");
	app.session.new_tab();
	perform(&mut app, source, Verb::Open, "UxPhone");
	assert_eq!(actions(&app).len(), 4, "a deferred click cannot follow a tab switch");
}
