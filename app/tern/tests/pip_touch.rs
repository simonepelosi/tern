//! Touching a stashed picture-in-picture block's edge tab on the phone.

use serde_json::{Value, json};
use stencil_harness::{Session, Viewport};
use stencil_math::Vec2;
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) -> Option<Value> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn stash(session: &mut Session<Tern>, side: &str) -> Vec2 {
	run(session, &format!("pip stash {side}"));
	run(session, "wait 500");
	let ui = &session.app().ui;
	let tabs = ui.query_all(".tn-pip-tab").unwrap();
	let &[tab] = tabs.as_slice() else {
		panic!("expected one stash tab")
	};
	ui.rect_now(tab).raw().center()
}

fn touch(session: &mut Session<Tern>, phase: &str, at: Vec2) {
	run(session, &format!("touch {phase} 1 {} {}", at.x, at.y));
}

fn assert_pip(session: &mut Session<Tern>, hidden_at: Option<&str>, case: &str) {
	let state = run(session, "state").expect("window state");
	let pip = &state["pips"][0];
	assert_eq!(pip["stashed"], json!(hidden_at), "{case}: {pip}");
	assert_eq!(pip["rect"].is_null(), hidden_at.is_some(), "{case}: {pip}");
	assert_eq!(state["phone"]["drawer"], json!(false), "{case}: opened the drawer");
}

#[test]
fn a_phone_stash_tab_restores_on_a_deliberate_inward_touch_release_or_tap() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 2.0 };
	session
		.open("pip-touch", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in ["phone", "home-indicator 34", "ready", "split right", "pip float br", "wait 500"] {
		run(&mut session, line);
	}

	for (side, corner, inward) in [("left", "bl", 1.0), ("right", "br", -1.0)] {
		run(&mut session, &format!("pip corner {corner}"));
		let at = stash(&mut session, side);
		let far = at + Vec2::new(72.0 * inward, 0.0);
		let short = at + Vec2::new(18.0 * inward, 0.0);
		let vertical = at + Vec2::new(0.0, -22.0);
		for (to, case) in [(short, "short pull"), (vertical, "vertical swipe")] {
			touch(&mut session, "down", at);
			touch(&mut session, "move", to);
			touch(&mut session, "up", to);
			assert_pip(&mut session, Some(side), case);
		}

		touch(&mut session, "down", at);
		touch(&mut session, "move", far);
		run(&mut session, "touch cancel 1");
		assert_pip(&mut session, Some(side), "canceled long pull");

		touch(&mut session, "down", at);
		touch(&mut session, "move", far);
		touch(&mut session, "move", at);
		touch(&mut session, "up", at);
		assert_pip(&mut session, Some(side), "long pull returned to the tab");

		touch(&mut session, "down", at);
		touch(&mut session, "move", far);
		assert_pip(&mut session, Some(side), "still held after a long pull");
		touch(&mut session, "up", far);
		assert_pip(&mut session, None, "long pull released");

		let at = stash(&mut session, side);
		touch(&mut session, "tap", at);
		assert_pip(&mut session, None, "tap after a pull");

		let at = stash(&mut session, side);
		touch(&mut session, "down", at);
		touch(&mut session, "up", vertical);
		assert_pip(&mut session, Some(side), "vertical swipe reported only on release");

		touch(&mut session, "down", at);
		run(&mut session, "wait 950");
		touch(&mut session, "move", far);
		touch(&mut session, "up", far);
		assert_pip(&mut session, None, "pull after a long press");
	}

	run(&mut session, "phone off");
	let at = stash(&mut session, "right");
	let far = at - Vec2::new(72.0, 0.0);
	touch(&mut session, "down", at);
	touch(&mut session, "move", far);
	touch(&mut session, "up", far);
	assert_pip(&mut session, Some("right"), "no inward drag shortcut outside the phone layout");
	touch(&mut session, "tap", at);
	assert_pip(&mut session, None, "tap outside the phone layout");
}
