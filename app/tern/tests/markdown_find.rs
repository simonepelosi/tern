//! Find follows the current file in the floating editor.

use stencil_harness::{Session, Viewport};
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

fn click_file(session: &mut Session<Tern>, name: &str) {
	run(session, &format!(r#"click ".ft-row[data-name='{name}'] .lbl""#));
	run(session, "file wait");
}

fn open_find(session: &mut Session<Tern>) {
	// Selector clicks need the floating editor to finish moving into place.
	run(session, "wait 400");
	run(session, "click .mde-col h1");
	run(session, "wait 150");
	run(session, "key Meta+f");
	run(session, "wait 250");
	run(session, r#"type "orchard""#);
	run(session, "wait 300");
	assert_eq!(visible_find_boxes(session), 1);
}

fn visible_find_boxes(session: &mut Session<Tern>) -> usize {
	let ui = &mut session.app().ui;
	ui.query_all(".ed .ed-find.on")
		.expect("selector")
		.into_iter()
		.filter(|&bar| ui.rect(bar).raw().w > 0.0)
		.count()
}

#[test]
fn switching_files_in_the_floating_editor_dismisses_markdown_find() {
	let dir = tempfile::tempdir().expect("fixture folder");
	for (name, text) in [
		("first.md", "# First\n\norchard orchard\n"),
		("second.md", "# Second\n\norchard\n"),
		("main.rs", "fn main() {}\n"),
	] {
		std::fs::write(dir.path().join(name), text).expect("fixture file");
	}
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("headless Tern");
	session
		.open(
			"markdown-find",
			dir.path().join("shots"),
			Viewport { width: 1280.0, height: 800.0, scale: 1.0 },
			false,
			"",
		)
		.expect("tern boots");
	for line in ["ready", "files show", &format!("files root {:?}", dir.path()), "files wait"] {
		run(&mut session, line);
	}

	click_file(&mut session, "first.md");
	open_find(&mut session);
	click_file(&mut session, "second.md");
	assert_eq!(visible_find_boxes(&mut session), 0, "switching to another Markdown file");

	open_find(&mut session);
	run(&mut session, "click .ed-find.on .ed-fb.close");
	assert_eq!(visible_find_boxes(&mut session), 0, "Close still works in the new editor");

	open_find(&mut session);
	click_file(&mut session, "main.rs");
	assert_eq!(visible_find_boxes(&mut session), 0, "switching to a source file");
}
