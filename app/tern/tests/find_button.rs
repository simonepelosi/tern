//! The tab bar's Find button in a headless window: it opens the focused
//! block's own find, closes it again, and is off where there is none.

use stencil_harness::{Session, Viewport};
use tern::view::{Tern, find};

const BUTTON: &str = "#tabbar .tb-find";

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

/// Presses the button and lets what it opened or closed settle.
fn press(session: &mut Session<Tern>) {
	run(session, &format!("click \"{BUTTON}\""));
	run(session, "wait 450");
}

/// How many elements match `selector`.
fn count(session: &mut Session<Tern>, selector: &str) -> usize {
	let ui = &session.app().ui;
	ui.query_all(selector).expect("a selector").len()
}

/// Whether the button shows as pressed.
fn pressed(session: &mut Session<Tern>) -> bool {
	count(session, &format!("{BUTTON}[aria-pressed=true]")) == 1
}

fn window(name: &str) -> Session<Tern> {
	let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "ready");
	session
}

#[test]
fn a_second_press_closes_find_in_scrollback() {
	let mut session = window("find-button-term");
	assert!(!pressed(&mut session));
	press(&mut session);
	assert!(find::has_focus(session.app()));
	assert!(pressed(&mut session));
	press(&mut session);
	assert!(!find::is_open(session.app()));
	assert!(!pressed(&mut session));
	// Closed from the keyboard, the button follows.
	press(&mut session);
	run(&mut session, "key Escape");
	run(&mut session, "wait 450");
	assert!(!find::is_open(session.app()));
	assert!(!pressed(&mut session));
}

#[test]
fn over_a_file_it_opens_and_closes_the_editors_own_find() {
	const EDITORS: &str = ".tn-pane.file .find-bar.on";
	let mut session = window("find-button-file");
	let path = std::env::temp_dir().join(format!("find-button-{}.txt", std::process::id()));
	std::fs::write(&path, "what\nwhat\n").expect("the file");
	run(&mut session, &format!("file open {:?} tab", path.to_string_lossy()));
	assert!(!pressed(&mut session));
	press(&mut session);
	assert_eq!(count(&mut session, EDITORS), 1);
	assert!(!find::is_open(session.app()), "a file has no scrollback");
	assert!(pressed(&mut session));
	press(&mut session);
	assert_eq!(count(&mut session, EDITORS), 0);
	assert!(!pressed(&mut session));
	// With the text focused, closing moves no focus: the button follows still.
	press(&mut session);
	run(&mut session, "click \".tn-pane.file .ed-text\"");
	run(&mut session, "key Escape");
	run(&mut session, "wait 450");
	assert_eq!(count(&mut session, EDITORS), 0);
	assert!(!pressed(&mut session));
	std::fs::remove_file(&path).expect("the file");
}

#[test]
fn it_is_off_over_a_block_with_nothing_to_find() {
	let mut session = window("find-button-canvas");
	run(&mut session, "canvas new");
	run(&mut session, "wait 450");
	assert_eq!(count(&mut session, &format!("{BUTTON}[disabled]")), 1);
	press(&mut session);
	assert!(!find::is_open(session.app()));
	// ⌘F has nothing to open either.
	run(&mut session, "key Meta+f");
	run(&mut session, "wait 450");
	assert!(!find::is_open(session.app()));
}
