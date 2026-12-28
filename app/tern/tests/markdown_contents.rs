//! Markdown Contents follows the real editor selection in both file modes.

use std::fmt::Write as _;

use stencil_harness::{Session, Viewport};
use stencil_window::Json;
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// Boots Tern on `dir` with `path` open in a tab.
fn open(dir: &tempfile::TempDir, path: &std::path::Path) -> Session<Tern> {
	let mut session =
		Session::<Tern>::new(vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()])
			.expect("headless Tern");
	session
		.open(
			"markdown-contents",
			dir.path().join("shots"),
			Viewport { width: 1100.0, height: 800.0, scale: 1.0 },
			false,
			"",
		)
		.expect("tern boots");
	let open = format!("file open {:?} tab", path.to_string_lossy());
	for command in ["ready", &open, "file wait"] {
		run(&mut session, command);
	}
	session
}

/// Whether the toolbar shows the Contents toggle.
fn toggle_shown(session: &mut Session<Tern>) -> bool {
	let ui = &mut session.app().ui;
	let toggles = ui.query_all(".ed-contents-toggle").expect("selector");
	toggles
		.into_iter()
		.any(|toggle| ui.rect(toggle).raw().w > 0.0)
}

/// Moves focus to the Contents toggle as the keyboard reaches it from rendered
/// text, where Tab indents: through the location field, then along the toolbar.
fn tab_to_toggle(session: &mut Session<Tern>) {
	// ⌘L, and Ctrl+Shift+L on PCs.
	run(
		session,
		if cfg!(target_os = "macos") {
			"key Meta+l"
		} else {
			"key Meta+Shift+l"
		},
	);
	for _ in 0..24 {
		run(session, "key Tab");
		let on = session
			.app()
			.ui
			.query_all(".ed-contents-toggle:focus")
			.expect("selector");
		if !on.is_empty() {
			return;
		}
	}
	panic!("Tab never reaches the Contents toggle");
}

#[test]
fn the_keyboard_moves_through_contents_and_returns_to_the_text() {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("long.md");
	let mut source = String::new();
	for i in 1..=500 {
		writeln!(source, "# Section {i}\n\nBody.\n").expect("write to a string");
	}
	std::fs::write(&path, source).expect("write Markdown");
	let mut session = open(&dir, &path);
	run(&mut session, "file goto 1:1");
	tab_to_toggle(&mut session);
	for command in [
		"key Enter",
		"expect-node .ed-contents-list:focus",
		"expect-node .ed-contents-row.cur",
		"key End",
		"key Enter",
		"expect-node .ed-contents-list:not(:focus)",
	] {
		run(&mut session, command);
	}
	// Pressed again, the toggle closes the list; once more, it is back in it.
	tab_to_toggle(&mut session);
	for command in [
		"key Enter",
		"expect-node .ed-contents-toggle[aria-expanded='false']",
		"key Enter",
		"expect-node .ed-contents-list:focus",
		"key Escape",
		"type \"typed\"",
	] {
		run(&mut session, command);
	}
	let rows = run(&mut session, "dump .ed-contents").expect("outline");
	assert!(rows["elements"].as_array().expect("elements").is_empty(), "Escape closes Contents");
	for command in ["file mode source", "file wait"] {
		run(&mut session, command);
	}
	let state = run(&mut session, "state").expect("editor state");
	assert_eq!(state["file_blocks"][0]["caret"][0].as_u64(), Some(499 * 4 + 1));
	run(&mut session, "file save");
	run(&mut session, "file wait saved");
	let saved = std::fs::read_to_string(&path).expect("saved Markdown");
	assert!(saved.contains("typed"), "typing after Escape reaches the text");
	// A mode without the toggle takes the keyboard from it.
	for command in ["file mode rendered", "file wait"] {
		run(&mut session, command);
	}
	tab_to_toggle(&mut session);
	for command in ["file mode hex", "file wait", "wait 100", "expect-node .ed-body:focus-within"] {
		run(&mut session, command);
	}
}

#[test]
fn markdown_contents_jumps_and_tracks_edits_in_both_modes() {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("guide.md");
	let prefix = "---\ntitle: guide\n# Front matter comment\n---\n\n";
	let mut source = format!("{prefix}# Introduction\n\nIntro text.\n\n");
	for _ in 0..50 {
		source.push_str("This paragraph gives the document enough room to scroll.\n\n");
	}
	source.push_str(
		"## *Setup*\n\n```sh\n# Code comment\n```\n\n> #### Same label\n\nSame \
		 label\n----------\n\nLast paragraph.\n",
	);
	std::fs::write(&path, &source).expect("write Markdown");
	let setup = source[..source.find("## *Setup*").expect("setup")]
		.lines()
		.count()
		+ 1;
	let mut session = open(&dir, &path);
	for command in ["click .ed-contents-toggle", "expect-node .ed-contents-row:nth-child(4)"] {
		run(&mut session, command);
	}
	let rows = run(&mut session, "dump .ed-contents-row").expect("heading rows");
	assert_eq!(
		rows["elements"].as_array().expect("elements").len(),
		4,
		"front matter and fenced code must not appear in Contents"
	);
	for command in [
		"expect-node .ed-contents-row:nth-child(3)[aria-level='3']",
		"expect-node .ed-contents-row:nth-child(4)[aria-level='2']",
		"click .ed-contents-row:nth-child(3)",
		"expect-node .ed-contents-row.cur:nth-child(3)",
		"file mode source",
		"file wait",
		"click .ed-contents-row:nth-child(2)",
		"expect-node .ed-contents-row.cur:nth-child(2)",
	] {
		run(&mut session, command);
	}
	let state = run(&mut session, "state").expect("editor state");
	assert_eq!(state["file_blocks"][0]["caret"][0].as_u64(), Some(setup as u64));
	let intro = source.find("Intro text.").expect("intro paragraph");
	let select = format!("file select {intro} {}", intro + "Intro text.".len());
	assert!(toggle_shown(&mut session), "Source offers Contents");
	for command in [
		"file goto 1:1",
		"expect-node .ed-contents-row:first-child:not(.cur)",
		"file goto 8:1",
		"expect-node .ed-contents-row.cur:first-child",
		&select,
		"type \"##### Added while editing\"",
		// The list is read again once typing rests.
		"wait 400",
		"expect-node .ed-contents-row:nth-child(5)",
		"expect-node .ed-contents-row.cur:nth-child(2)",
		"file mode hex",
		"file wait",
	] {
		run(&mut session, command);
	}
	let rows = run(&mut session, "dump .ed-contents-row").expect("heading rows");
	assert!(
		rows["elements"].as_array().expect("elements").is_empty(),
		"leaving the Markdown views should close Contents"
	);
	assert!(!toggle_shown(&mut session), "Hex has no Contents to offer");
}
