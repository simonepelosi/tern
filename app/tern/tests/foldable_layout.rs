//! The unfolded screen can show an existing split without changing the cover
//! layout.

use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

const SWITCH: &str = "[role=switch][aria-label='Desktop layout when unfolded']";

fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn assert_split(session: &mut Session<Tern>, shown: bool) {
	let dividers = session.app().ui.query_all(".tn-div").expect("selector");
	assert_eq!(dividers.len(), usize::from(shown));
}

fn toggle_layout(session: &mut Session<Tern>) {
	run(session, "prefs appearance");
	run(session, &format!(r#"a11y scroll-into-view "{SWITCH}""#));
	run(session, &format!(r#"click "{SWITCH}""#));
	run(session, "prefs close");
	run(session, "wait 400");
}

#[test]
fn desktop_layout_can_show_a_split_on_the_inner_screen_only() {
	let dir = tempfile::tempdir().expect("shots");
	let args = vec![String::from("--dir"), String::from(env!("CARGO_MANIFEST_DIR"))];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 760.0, height: 830.0, scale: 1.0 };
	session
		.open("foldable-layout", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in
		["phone", "phone large", "phone unfolded", "layout studio", "ready", "split right", "ready"]
	{
		run(&mut session, line);
	}
	assert_split(&mut session, false);
	let state = run(&mut session, "state").expect("state");
	let focused = state["focused"]["id"].as_u64().expect("focused pane");

	toggle_layout(&mut session);
	assert_split(&mut session, true);
	run(&mut session, "size 830 760 1");
	assert_split(&mut session, true);
	run(&mut session, "size 760 420 1");
	assert_split(&mut session, true);

	run(&mut session, "size 390 844 1");
	run(&mut session, "phone unfolded off");
	assert_split(&mut session, false);
	run(&mut session, "size 760 830 1");
	run(&mut session, "phone unfolded");
	assert_split(&mut session, true);
	toggle_layout(&mut session);
	assert_split(&mut session, false);
	let state = run(&mut session, "state").expect("state");
	assert_eq!(state["focused"]["id"], focused);
}
