//! Read-only rendered Markdown and editable Source share one document.

use std::fs;

use stencil_harness::{Session, Viewport};
use tern::view::Tern;

fn session(dir: &tempfile::TempDir) -> Session<Tern> {
	stencil_platform::set_app_identity(<Tern as stencil_window::App>::identity());
	let mut session = Session::<Tern>::new(Vec::new()).expect("headless Tern");
	session
		.open(
			"markdown-editing",
			dir.path().join("shots"),
			Viewport { width: 1280.0, height: 800.0, scale: 1.0 },
			false,
			"",
		)
		.unwrap();
	run(&mut session, &["ready"]);
	session
}

fn run(session: &mut Session<Tern>, lines: &[&str]) {
	for &line in lines {
		session
			.control(line)
			.0
			.unwrap_or_else(|e| panic!("{line}: {e}"));
	}
}

fn toggle_editing(session: &mut Session<Tern>) {
	run(session, &[
		"prefs files",
		r#"prefs search "Edit rendered Markdown""#,
		"wait 300",
		r#"click "[aria-label='Edit rendered Markdown']""#,
		"wait 100",
		"prefs close",
		"wait 100",
	]);
}

fn hover_shows_handle(session: &mut Session<Tern>) -> bool {
	run(session, &[r#"hover ".mde p""#]);
	!session
		.app()
		.ui
		.query_all(".mde-handle.on")
		.unwrap()
		.is_empty()
}

#[test]
fn rendered_editing_changes_live_without_locking_source() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("notes.md");
	fs::write(&path, "First\n\n- [ ] Task\n").unwrap();
	let mut session = session(&dir);
	run(&mut session, &[
		&format!("file open {:?} tab", path.to_string_lossy()),
		"file wait",
		"file goto 1:99",
		r#"type "A""#,
	]);
	assert!(hover_shows_handle(&mut session));
	toggle_editing(&mut session);
	assert!(!hover_shows_handle(&mut session));
	run(&mut session, &[
		"file goto 1:99",
		r#"type "blocked""#,
		"key Alt+ArrowDown",
		"key Backspace",
		"key Enter",
		r#"clipboard text "pasted""#,
		"key Meta+v",
		r#"click ".mde .task .cb""#,
	]);
	assert!(session.app().ui.query_all(".toast").unwrap().is_empty(), "reading is not a file lock");
	run(&mut session, &[
		"file mode source",
		"file goto 1:99",
		r#"type "B""#,
		"file mode rendered",
		"file goto 1:99",
		r#"type "blocked""#,
	]);
	toggle_editing(&mut session);
	assert!(hover_shows_handle(&mut session));
	run(&mut session, &["file goto 1:99", r#"type "C""#, "file save", "file wait saved"]);
	assert_eq!(fs::read_to_string(path).unwrap(), "FirstABC\n\n- [ ] Task\n");
}

#[test]
fn follow_links_and_copy_a_find_match_into_a_new_note_while_reading() {
	let dir = tempfile::tempdir().unwrap();
	let home = dir.path().join("Home.md");
	fs::write(&home, "[Agenda](agenda.md)\n").unwrap();
	fs::write(dir.path().join("agenda.md"), "[[Meeting notes]]\n").unwrap();
	fs::write(dir.path().join("Meeting notes.md"), "# Today\n\nDiscuss Orchids at lunch.\n")
		.unwrap();
	let mut session = session(&dir);
	toggle_editing(&mut session);
	// Wait for the destination, not just a settled file: resolving a link is
	// asynchronous.
	run(&mut session, &[
		&format!("file open {:?} tab", home.to_string_lossy()),
		r#"click ".mde a""#,
		r#"expect-node ".mde .wikilink""#,
		"file wait",
		r#"click ".mde .wikilink""#,
		r#"expect-node ".mde h1""#,
		"file wait",
	]);
	// Extend the match by one letter, then use the actual clipboard in a
	// built-in note.
	run(&mut session, &[
		r#"click ".mde h1""#,
		"key Meta+f",
		r#"type "Orchid""#,
		"key Escape",
		"key Shift+ArrowRight",
		"key Meta+c",
		if cfg!(target_os = "macos") {
			"key Alt+Meta+n"
		} else {
			"key Alt+Meta+Shift+n"
		},
		"file wait",
		"expect-node .ed-loc.note",
		r#"type "Copied: ""#,
		"key Meta+v",
	]);
	let ui = &session.app().ui;
	let paragraphs = ui.query_all(".mde .md:focus p").unwrap();
	assert_eq!(ui.text_content(paragraphs[0]), "Copied: Orchids");
}
