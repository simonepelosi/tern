use std::path::Path;

use super::Exits;
use crate::session::{
	Session,
	attach::tests::failures::{Host, listed, told, window},
};

/// An app whose told exits are kept at `path`.
fn phone(path: &Path) -> Session {
	let mut s = window();
	s.exits = Exits::kept(path.to_path_buf());
	s.set_app_active(true);
	s
}

#[test]
fn a_launch_tells_only_of_failures_no_launch_has_shown() {
	let dir = tempfile::tempdir().expect("a directory");
	let path = dir.path().join("told-exits");
	let host = Host::new(7);

	// Heard in the background, and the app ended there: nobody saw it.
	{
		let mut app = crate::view::Tern::new(phone(&path));
		crate::view::notices::phase(&mut app, stencil_window::system::AppPhase::Background);
		assert!(app.session.window_focused, "the phone kept window focus");
		let id = host.attach(&mut app.session, "me@box");
		host.connects(&mut app.session, 1, Some(2));
		assert!(listed(&app.session, id));
	}

	let again = host.relaunched();
	let mut s = phone(&path);
	let id = again.attach(&mut s, "me@box");
	again.connects(&mut s, 1, Some(2));
	assert!(listed(&s, id), "still news in front");

	let again = host.relaunched();
	let mut s = phone(&path);
	let id = again.attach(&mut s, "me@box");
	again.connects(&mut s, 1, Some(2));
	assert_eq!((told(&s, id), listed(&s, id)), (0, false), "an earlier launch showed it");

	// Restarted and failed again before the next launch.
	let again = host.relaunched();
	let mut s = phone(&path);
	let id = again.attach(&mut s, "me@box");
	again.connects(&mut s, 2, Some(2));
	assert!(listed(&s, id), "another program's failure");
}

#[test]
fn a_launch_tells_of_a_failure_numbered_afresh_after_a_failed_restart() {
	let dir = tempfile::tempdir().expect("a directory");
	let path = dir.path().join("told-exits");
	let host = Host::new(7);
	let mut s = phone(&path);
	let id = host.attach(&mut s, "me@box");
	host.connects(&mut s, 1, Some(2));
	assert!(listed(&s, id));
	host.fails_to_restart(&mut s);

	let again = host.relaunched();
	let mut s = phone(&path);
	let id = again.attach(&mut s, "me@box");
	again.connects(&mut s, 1, Some(2));
	assert!(listed(&s, id), "another program's failure");
}
