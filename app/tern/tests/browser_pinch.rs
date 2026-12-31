//! Trackpad pinch pass-through to web pages (`browser_pinch_to_page`), `PiP`
//! and Workplane opt-outs, Settings search discovery, and `⌘0` resetting a
//! focused browser block's page zoom.

use stencil_ui::{Event, EventKind, ScrollPhase};
use stencil_webview::WebDocument as _;
use tern::{
	session::{Pane, Session, file::Where},
	settings::Settings,
	view::{Tern, browser, commands::Command, pip, zoom},
};

fn test_app(pinch_to_page: bool) -> Tern {
	let settings = Settings {
		shell: String::from("/bin/sh"),
		browser_pinch_to_page: pinch_to_page,
		..Settings::default()
	};
	let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 2.0);
	app
}

fn page_slot(app: &mut Tern, id: u64) -> stencil_webview::WebSlot {
	browser::sync(app);
	let root = app.stage.pane_root(id).expect("pane root");
	let page = app
		.ui
		.query_all_in(root, ".kit-web-page")
		.expect("page query")
		.into_iter()
		.find(|&n| app.ui.web_slot(n).is_some())
		.expect("browser page node");
	app.ui.web_slot(page).expect("web slot").clone()
}

fn pinch_step(app: &mut Tern, id: u64, phase: ScrollPhase, scale: f32) -> bool {
	let target = app.stage.pane_root(id).expect("pane root");
	let mut ev = Event::new(EventKind::Magnify, target);
	ev.phase = phase;
	ev.scale = scale;
	zoom::magnify_page(app, id, &mut ev);
	ev.is_prevented()
}

#[test]
fn magnify_page_is_gated_when_pinch_to_page_is_enabled() {
	let mut app = test_app(false);
	let id = app.session.new_browser("https://example.com/", Where::Tab);
	app.render();

	assert!(!page_slot(&mut app, id).pinch_to_page);
	assert!(pinch_step(&mut app, id, ScrollPhase::Began, 1.0));
	assert!(pinch_step(&mut app, id, ScrollPhase::Changed, 1.25));
	assert!(pinch_step(&mut app, id, ScrollPhase::Ended, 1.0));
	let zoomed = app
		.session
		.pane(id)
		.and_then(Pane::page)
		.expect("page")
		.zoom;
	assert_eq!(zoomed, 1.25, "pinching steps page zoom while pass-through is off");

	app.session.settings.browser_pinch_to_page = true;
	let supported = stencil_platform::webview_pinch_to_page();
	assert_eq!(page_slot(&mut app, id).pinch_to_page, supported);
	if supported {
		assert!(!pinch_step(&mut app, id, ScrollPhase::Began, 1.0));
		assert!(!pinch_step(&mut app, id, ScrollPhase::Changed, 1.5));
		assert!(!pinch_step(&mut app, id, ScrollPhase::Ended, 1.0));
		let after = app
			.session
			.pane(id)
			.and_then(Pane::page)
			.expect("page")
			.zoom;
		assert_eq!(after, 1.25, "pass-through prevents Tern from stepping page zoom");
	} else {
		assert!(pinch_step(&mut app, id, ScrollPhase::Began, 1.0));
		assert!(pinch_step(&mut app, id, ScrollPhase::Changed, 1.2));
		assert!(pinch_step(&mut app, id, ScrollPhase::Ended, 1.0));
		let after = app
			.session
			.pane(id)
			.and_then(Pane::page)
			.expect("page")
			.zoom;
		assert_eq!(after, 1.5, "host zoom stays active whenever page pass-through is unavailable");
	}
}

#[test]
fn non_expanded_pip_and_workplane_keep_pinch_to_page_off() {
	let mut app = test_app(true);
	let supported = stencil_platform::webview_pinch_to_page();
	let term = app.session.focus_id().expect("initial pane");
	let regular = app.session.new_browser("https://example.com/", Where::Tab);
	app.render();
	assert_eq!(page_slot(&mut app, regular).pinch_to_page, supported);

	let pip_id = app
		.session
		.new_browser_pip("https://pip.example/")
		.expect("pip browser");
	app.render();
	assert!(app.session.is_pip(pip_id));
	assert!(!app.pip.expanded_is(pip_id));
	assert!(
		!page_slot(&mut app, pip_id).pinch_to_page,
		"non-expanded PiP keeps pinch for PiP resize"
	);

	app.session.focus(pip_id);
	pip::toggle_expand(&mut app);
	app.render();
	assert!(app.pip.expanded_is(pip_id));
	assert_eq!(
		page_slot(&mut app, pip_id).pinch_to_page,
		supported,
		"expanded PiP passes pinch to the page when supported"
	);

	pip::toggle_expand(&mut app);
	app.render();
	assert!(!app.pip.expanded_is(pip_id));
	assert!(!page_slot(&mut app, pip_id).pinch_to_page);

	// Attach a browser PiP to the terminal, then lay that terminal on a
	// Workplane so the browser becomes a Workplane tile (not a PiP).
	app.session.focus(term);
	let on_plane = app
		.session
		.new_browser_pip("https://workplane.example/")
		.expect("browser to carry onto workplane");
	let plane = app.session.new_workplane();
	assert!(app.session.lay(term, plane, None));
	app.render();
	assert!(!app.session.is_pip(on_plane), "Workplane tile is not a PiP");
	assert_eq!(app.session.workplane_of(on_plane), Some(plane));
	assert!(
		!page_slot(&mut app, on_plane).pinch_to_page,
		"Workplane panes keep pinch for Workplane zoom"
	);
}

#[test]
fn font_reset_resets_focused_browser_page_zoom_only() {
	let mut app = test_app(false);
	let first = app.session.new_browser("https://a.example/", Where::Tab);
	let second = app.session.new_browser("https://b.example/", Where::Beside);
	app.render();

	assert!(app.session.set_page_zoom(first, 1.5));
	assert!(app.session.set_page_zoom(second, 1.25));
	app.session.focus(second);
	app.render();

	assert_eq!(page_slot(&mut app, second).page_zoom, 1.25);
	Command::FontReset.run(&mut app);
	assert_eq!(
		app.session
			.pane(second)
			.and_then(Pane::page)
			.expect("second")
			.zoom,
		1.0,
		"⌘0 resets focused browser block's page zoom"
	);
	assert_eq!(page_slot(&mut app, second).page_zoom, 1.0);
	assert_eq!(
		app.session
			.pane(first)
			.and_then(Pane::page)
			.expect("first")
			.zoom,
		1.5,
		"unfocused browser block keeps its page zoom"
	);

	Command::FontUp.run(&mut app);
	assert!(app.session.set_page_zoom(second, 1.5));
	app.render();
	assert!(page_slot(&mut app, second).page_zoom > 1.5);
	Command::FontReset.run(&mut app);
	assert_eq!(page_slot(&mut app, second).page_zoom, 1.0);
}

#[cfg(target_os = "macos")]
#[test]
fn prefs_search_pinch_finds_both_switches() {
	use tern::view::prefs;

	let mut app = test_app(false);
	app.render();
	prefs::Script::Search(String::from("pinch"))
		.run(&mut app)
		.expect("prefs search runs");
	app.render();
	let rows = app
		.ui
		.query_all(".pf-row:not([hidden])")
		.expect("prefs rows");
	let text: Vec<String> = rows
		.into_iter()
		.map(|row| app.ui.text_content(row))
		.collect();
	assert!(
		text.iter().any(|t| t.contains("Pinch to zoom text")),
		"expected Pinch to zoom text in {text:?}"
	);
	let has_browser_pinch = text
		.iter()
		.any(|t| t.contains("Pass trackpad pinch to web pages"));
	assert_eq!(
		has_browser_pinch,
		stencil_platform::webview_pinch_to_page(),
		"browser pinch switch follows engine support in {text:?}"
	);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_wpe_and_system_webkit_engines_gate_pinch_to_page() {
	// Skip recursion when invoked as the child probe.
	if std::env::var_os("TERN_PINCH_ENGINE_CHILD").is_some() {
		return;
	}
	let exe = std::env::current_exe().expect("test binary");
	for (engine, want_supported) in [("wpe", true), ("system", false)] {
		let out = std::process::Command::new(&exe)
			.args(["--exact", "browser_pinch::magnify_page_is_gated_when_pinch_to_page_is_enabled"])
			.env("STENCIL_WEBKIT", engine)
			.env("TERN_PINCH_ENGINE_CHILD", "1")
			.output()
			.expect("run child test");
		assert!(
			out.status.success(),
			"STENCIL_WEBKIT={engine} (want supported={want_supported}) failed:\nstdout: {}\nstderr: \
			 {}",
			String::from_utf8_lossy(&out.stdout),
			String::from_utf8_lossy(&out.stderr),
		);
		let prefs_out = std::process::Command::new(&exe)
			.args(["--exact", "browser_pinch::prefs_search_pinch_finds_both_switches"])
			.env("STENCIL_WEBKIT", engine)
			.env("TERN_PINCH_ENGINE_CHILD", "1")
			.output()
			.expect("run prefs child test");
		assert!(
			prefs_out.status.success(),
			"prefs under STENCIL_WEBKIT={engine} failed:\nstdout: {}\nstderr: {}",
			String::from_utf8_lossy(&prefs_out.stdout),
			String::from_utf8_lossy(&prefs_out.stderr),
		);
	}
}
