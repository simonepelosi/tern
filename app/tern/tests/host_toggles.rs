//! A host row's notices and sharing buttons in Settings › Hosts, as a screen
//! reader hears them: each keeps its name in both positions, so that name and
//! pressed state together say what is so.
#![cfg(desktop)]

use stencil_ui::NodeId;
use tern::{
	session::{Session, hosts::this_machine},
	settings::Settings,
	view::{Tern, prefs},
};

/// The toggles of the one remote host's row: node, name and pressed state.
fn toggles(app: &Tern) -> Vec<(NodeId, String, String)> {
	let text = |node, name| {
		let value = app.ui.attr(node, name).and_then(|v| v.text());
		value.expect("an attribute").into_owned()
	};
	app.ui
		.query_all(".tn-ph-acts [aria-pressed]")
		.expect("selector")
		.into_iter()
		.map(|node| (node, text(node, "aria-label"), text(node, "aria-pressed")))
		.collect()
}

#[test]
fn a_host_rows_toggles_keep_their_name_and_report_their_state() {
	const HOST: &str = "me@devbox";
	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app.session.stage_host(HOST).expect("a host");
	prefs::open(&mut app, Some(prefs::Page::Hosts));
	let names =
		[String::from("Quiet notices for devbox"), format!("Keep devbox to {}", this_machine())];
	for on in [false, true, false] {
		assert_eq!(app.session.host_quiet(HOST), on, "the notices button sets the setting");
		assert_eq!(app.session.host_private(HOST), on, "the sharing button sets the setting");
		let shown: Vec<_> = toggles(&app)
			.into_iter()
			.map(|(_, name, pressed)| (name, pressed))
			.collect();
		assert_eq!(
			shown,
			names.clone().map(|name| (name, on.to_string())),
			"names and pressed states while quiet and private are {on}"
		);
		for at in 0..names.len() {
			let button = toggles(&app)[at].0;
			app.ui.click(button);
			let now = app.ui.now;
			stencil_window::update(&mut app, now);
		}
	}
}
