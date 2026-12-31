//! A real shell over a split tab: keyboard ownership, light dismissal, and
//! the PTY's lifetime are distinct from the lifetime of the floating card.

use stencil_harness::{Session, Viewport};
use tern::view::Tern;

const CHORD: &str = "key F8";
const DIM: &str = ".tn-gl-scrim.terminal.on";

type Window = Session<Tern>;

fn run(window: &mut Window, line: &str) {
	let _ = window
		.control(line)
		.0
		.unwrap_or_else(|e| panic!("{line}: {e}"));
}

fn enter(window: &mut Window, text: &str) {
	run(window, &format!("type {text:?}"));
	run(window, "key Enter");
}

/// Runs `line` in the focused shell and waits for the `marker` it prints: the
/// shell never says it finished where it does not load the integration (macOS's
/// `/bin/bash` 3.2 as a login shell).
fn run_until(window: &mut Window, line: &str, marker: &str) {
	run(window, &format!("run {line:?}"));
	run(window, &format!("expect {marker:?}"));
}

fn expect_node(window: &mut Window, selector: &str) {
	run(window, &format!("expect-node {selector:?}"));
}

fn focus(window: &mut Window) -> u64 {
	window.app().session.focus_id().expect("a focused pane")
}

fn expect_hidden(window: &mut Window, owner: u64) {
	assert!(window.app().session.glimpse().is_none());
	assert_eq!(focus(window), owner);
}

fn glimpse(window: &mut Window) -> u64 {
	expect_node(window, DIM);
	let app = window.app();
	let id = app.session.glimpse().expect("the visible Glimpse").pane;
	assert_eq!(app.session.focus_id(), Some(id));
	assert!(
		app.stage
			.grid(&app.ui, id)
			.expect("the live grid")
			.focused(&app.ui)
	);
	id
}

#[test]
fn a_split_tabs_terminal_glimpse_keeps_its_shell_until_close_or_exit() {
	let dir = tempfile::tempdir().expect("a scratch directory");
	let root = dunce::canonicalize(dir.path()).unwrap();
	let cwd = root.join("workspace");
	std::fs::create_dir(&cwd).unwrap();
	let mut window = Window::new(vec!["--dir".into(), root.to_str().unwrap().into()]).unwrap();
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	window
		.open("terminal-glimpse", root.join("shots"), viewport, false, "")
		.unwrap();
	run(&mut window, "ready");
	window.app().session.settings.shell = String::from("/bin/bash");
	run(&mut window, "split right");
	// Reports the directory (OSC 7) as the integration would.
	run_until(
		&mut window,
		r#"cd workspace; printf '\033]7;file://%s\007in-%s\n' "$PWD" workspace"#,
		"in-workspace",
	);
	let split_focus = focus(&mut window);
	let split = window.app().session.tabs[0].root.clone();
	run(&mut window, "prefs keyboard");
	run(&mut window, "prefs search \"Toggle terminal Glimpse\"");
	run(&mut window, "hover .pf-key");
	run(&mut window, "click \".pf-key .pf-add\"");
	run(&mut window, CHORD);
	run(&mut window, "key Enter");
	run(&mut window, "prefs close");

	run(&mut window, "palette \"Toggle terminal Glimpse\"");
	run(&mut window, "key Enter");
	let first = glimpse(&mut window);
	assert_ne!(first, split_focus);
	assert_eq!(window.app().session.tabs[0].root, split);
	enter(&mut window, "pwd -P; test -n \"$BASH_VERSION\" && printf 'configured-%s\\n' bash");
	run(&mut window, &format!("expect {:?}", cwd.to_str().unwrap()));
	run(&mut window, "expect \"configured-bash\"");
	// Echo cannot satisfy either marker: only the foreground command can
	// print them. The old line is pushed off the visible grid into history.
	enter(
		&mut window,
		r#"printf 'before-%s\n' hide; for ((i=0;i<120;i++)); do echo "$i"; done; stty -echo; printf 'waiting-%s\n' for-input; IFS= read -r answer; stty echo; if [[ $answer = $'\033done' ]]; then printf '%s-%s\n' resumed with-escape; fi"#,
	);
	run(&mut window, "expect \"waiting-for-input\"");

	run(&mut window, CHORD);
	expect_hidden(&mut window, split_focus);
	run(&mut window, CHORD);
	assert_eq!(glimpse(&mut window), first);
	run(&mut window, "down 20 400");
	expect_hidden(&mut window, split_focus);
	run(&mut window, "up 20 400");
	expect_hidden(&mut window, split_focus);

	run(&mut window, "tab new");
	let other_focus = focus(&mut window);
	expect_hidden(&mut window, other_focus);
	run(&mut window, CHORD);
	let other = glimpse(&mut window);
	assert_ne!(other, first);
	run(&mut window, "tab 1");
	expect_hidden(&mut window, split_focus);
	run(&mut window, "tab 2");
	expect_hidden(&mut window, other_focus);
	run(&mut window, CHORD);
	assert_eq!(glimpse(&mut window), other);
	enter(&mut window, "exit 0");
	expect_node(&mut window, ".tn-stage:not(:has(.tn-gl-scrim.terminal))");
	expect_hidden(&mut window, other_focus);
	assert!(window.app().session.pane(other).is_none());

	run(&mut window, "tab 1");
	expect_hidden(&mut window, split_focus);
	run(&mut window, CHORD);
	assert_eq!(glimpse(&mut window), first);
	run(&mut window, "state"); // Reclaim the Terminal from the grid before reading history.
	let text = window
		.app()
		.session
		.pane(first)
		.unwrap()
		.term
		.as_ref()
		.unwrap()
		.screen();
	assert!(text.history_len() > 0);
	assert!(
		text
			.scrollback_text()
			.lines()
			.any(|line| line == "before-hide")
	);
	run(&mut window, "key Escape");
	enter(&mut window, "done");
	run(&mut window, "expect \"resumed-with-escape\"");
	run_until(&mut window, r"printf 'idle-%s\n' shell", "idle-shell");
	run(&mut window, "click \".tn-pane.glimpse .tn-close\"");
	expect_hidden(&mut window, split_focus);
	assert_eq!(window.app().session.tabs[0].root, split);
	assert!(window.app().session.pane(first).is_none());

	run(&mut window, CHORD);
	assert_ne!(glimpse(&mut window), first);
}
