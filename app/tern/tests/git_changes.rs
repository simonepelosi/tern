//! Settings › Files & Editor › Git changes reaches a file that is already
//! open, and its command goes back to the quieter view last used.

use stencil_harness::{Session, Viewport};
use tern::{settings::GitChangesSetting, view::Tern};

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

/// How many mounted elements match `selector`.
fn count(session: &mut Session<Tern>, selector: &str) -> usize {
	session
		.app()
		.ui
		.query_all(selector)
		.expect("a selector")
		.len()
}

/// Picks option `n` of the Git changes row in Settings.
fn choose(session: &mut Session<Tern>, n: usize) {
	let option = format!(r#"click "[aria-label='Git changes'] > button:nth-of-type({n})""#);
	for line in ["prefs files", "wait 100", &option, "wait 100", "prefs close", "wait 500"] {
		run(session, line);
	}
}

/// Runs the palette's toggle.
fn toggle(session: &mut Session<Tern>) -> GitChangesSetting {
	for line in ["palette Toggle Git changes in the editor", "key Enter", "wait 500"] {
		run(session, line);
	}
	session.app().session.settings.files.git_changes
}

/// Whether the first change's Show Old opens a peek (rather than putting the
/// old lines between the lines of the text).
fn peeks(session: &mut Session<Tern>) -> bool {
	run(session, "file change 0 bar");
	let ui = &mut session.app().ui;
	let show_old = ui.query_all(".ed-hbar-b").expect("a selector")[0];
	ui.click(show_old);
	let peeks = count(session, ".ed-peek") == 1;
	run(session, "key Escape");
	peeks
}

#[test]
fn an_open_file_follows_the_git_changes_setting_and_its_command() {
	let dir = tempfile::tempdir().expect("a scratch directory");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
	session
		.open("git-changes", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	for line in ["ready", "file fixture git split", "file goto 34", "wait 500"] {
		run(&mut session, line);
	}
	let chip = ".ed-chip.git.on";
	assert_eq!(count(&mut session, chip), 1, "changes show by default");
	assert!(!peeks(&mut session), "in the text");

	choose(&mut session, 2);
	assert_eq!(count(&mut session, chip), 1, "gutter only keeps the chip");
	assert!(peeks(&mut session), "old lines stay out of the text");

	choose(&mut session, 3);
	assert_eq!(count(&mut session, chip), 0, "off hides the chip");
	let (change, _) = session.control("file change 0 hover");
	assert!(change.is_err(), "off leaves no change to point at");

	assert_eq!(toggle(&mut session), GitChangesSetting::Full);
	assert_eq!(count(&mut session, chip), 1, "the changes are back");
	assert!(!peeks(&mut session), "in the text again");
	assert_eq!(toggle(&mut session), GitChangesSetting::Off, "the quieter view last used");
	assert_eq!(count(&mut session, chip), 0);
}
