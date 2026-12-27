//! A push from a host the phone app in front hears from itself makes no
//! banner and no sound; every other push keeps both.

use std::time::{Duration, Instant};

use serde_json::json;
use stencil_window::{App as _, Mode, system::AppPhase};
use tern::{
	push,
	session::{Session, hosts::HostState},
	settings::{self, Settings},
	view::{self, Tern, notices},
};

/// The grants whose pushes the system only lists: none unless it was told.
fn silent(app: &Tern) -> Vec<String> {
	app.system.json()["watchedGrants"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|grant| grant.as_str().expect("a grant id").to_owned())
		.collect()
}

#[test]
fn only_a_host_the_app_in_front_hears_from_pushes_in_silence() {
	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing else
	// reads the environment here.
	unsafe { std::env::set_var(settings::CONFIG_DIR_ENV, dir.path()) };
	stencil_platform::set_app_identity(Tern::identity());
	stencil_secrets::boot(Mode::Headless);
	let mut session = Session::new(Settings::default(), dir.path().to_path_buf(), false);
	let host = session.stage_host("me@devbox").expect("a host");
	let other = session.stage_host("me@mini").expect("another host");

	// Both hosts got their grants in an earlier launch.
	let grants: Vec<_> = [(host, "g1"), (other, "g2")]
		.into_iter()
		.map(|(id, grant)| {
			let host = session.host(id).expect("staged");
			json!({
				"host": host.address(),
				"label": host.name,
				"grant": grant,
				"secret": "s",
				"key": "A".repeat(43),
			})
		})
		.collect();
	let stored = serde_json::to_vec(&json!({ "grants": grants })).expect("JSON");
	stencil_secrets::secrets()
		.set(push::ACCOUNT, &stored)
		.expect("the push state");

	let mut app = Tern::new(session);
	app.ui.set_viewport(390.0, 844.0, 3.0);
	view::phone::Script::Phone(None)
		.run(&mut app)
		.expect("the phone shell");
	notices::phase(&mut app, AppPhase::Active);
	let deadline = Instant::now() + Duration::from_secs(20);
	while app.system.json()["push"]["keys"].as_array().map(Vec::len) != Some(2) {
		assert!(Instant::now() < deadline, "the stored grants were not read");
		std::thread::sleep(Duration::from_millis(5));
		app.poll();
	}

	let mut on = |state| {
		app.session.set_host_state(host, state);
		app.render();
		silent(&app)
	};
	assert!(on(HostState::Connecting).is_empty(), "not reached yet");
	assert_eq!(on(HostState::Connected), ["g1"], "the app shows what this host says");
	assert!(on(HostState::Stalled).is_empty(), "it may have missed something");
	let lost = HostState::Reconnecting { attempt: 1, error: String::new() };
	assert!(on(lost).is_empty(), "the link is lost");
	assert_eq!(on(HostState::Connected), ["g1"], "it is back");
	notices::phase(&mut app, AppPhase::Background);
	assert!(silent(&app).is_empty(), "the app is away");
}
