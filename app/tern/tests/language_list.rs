//! A finger reaches every choice of a list taller than its room: both
//! language lists (Change language and Settings › General › Language) and the
//! folders offered under a path field.

use std::{
	collections::BTreeSet,
	thread,
	time::{Duration, Instant},
};

use stencil_harness::{Session, Viewport};
use stencil_ui::NodeId;
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"));
}

fn open(dir: &tempfile::TempDir) -> Session<Tern> {
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 1.0 };
	session
		.open("language-list", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "phone");
	run(&mut session, "ready");
	session
}

fn shipped() -> BTreeSet<String> {
	tern::i18n::CATALOG
		.locales()
		.iter()
		.map(|locale| locale.tag().to_owned())
		.collect()
}

fn one(session: &mut Session<Tern>, selector: &str) -> NodeId {
	session.app().ui.query_all(selector).expect("selector")[0]
}

/// The texts of the rows wholly inside the list.
fn shown(session: &mut Session<Tern>, list: &str, row: &str) -> Vec<String> {
	let list = one(session, list);
	let ui = &session.app().ui;
	let room = ui.rect_now(list).raw();
	ui.query_all(row)
		.expect("selector")
		.into_iter()
		.filter(|&row| {
			let r = ui.rect_now(row).raw();
			r.h > 0.0 && r.y >= room.y - 0.5 && r.bottom() <= room.bottom() + 0.5
		})
		.map(|row| ui.text_content(row).trim().to_owned())
		.collect()
}

/// The tags of language rows: a row ends in its tag.
fn tags(rows: BTreeSet<String>) -> BTreeSet<String> {
	rows
		.iter()
		.filter_map(|text| text.rsplit_once(" · "))
		.map(|(_, tag)| tag.trim().to_owned())
		.collect()
}

/// Drags a finger up the list until nothing new shows.
fn swiped(session: &mut Session<Tern>, list: &str, row: &str) -> BTreeSet<String> {
	let mut seen: BTreeSet<_> = shown(session, list, row).into_iter().collect();
	loop {
		let node = one(session, list);
		let room = session.app().ui.rect_now(node).raw();
		let (x, from, to) = (room.center().x, room.y + room.h * 0.7, room.y + room.h * 0.3);
		for line in [
			format!("touch down 1 {x} {from}"),
			format!("touch move 1 {x} {to} steps 8"),
			String::from("wait 200"),
			format!("touch up 1 {x} {to}"),
			String::from("wait 1500"),
		] {
			run(session, &line);
		}
		let before = seen.len();
		seen.extend(shown(session, list, row));
		if seen.len() == before {
			return seen;
		}
	}
}

#[test]
fn a_finger_reaches_every_shipped_language_in_the_picker() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = open(&dir);
	for line in ["palette \"Change language\"", "wait 1200", "key Enter", "wait 1200"] {
		run(&mut session, line);
	}
	assert_eq!(tags(swiped(&mut session, "#pick .ck-list", "#pick .ck-item")), shipped());
}

/// The last swipe starts at the menu's end: the page behind stays still.
#[test]
fn a_finger_reaches_every_shipped_language_in_settings() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = open(&dir);
	for line in ["prefs general", "wait 800", "click \".pf-doc .sel-btn\"", "wait 600"] {
		run(&mut session, line);
	}
	let page = one(&mut session, ".pf-scroll");
	let ui = &session.app().ui;
	assert!(ui.user_scrollable(page)[1], "the page behind has room to scroll");
	let before = ui.node(page).scroll;
	assert_eq!(tags(swiped(&mut session, ".sel-menu", ".sel-menu .mi")), shipped());
	assert_eq!(session.app().ui.node(page).scroll, before, "the page behind stays still");
}

/// The path picker's list sits in a shorter box that scrolls too: nine
/// folders overflow that box alone, thirty overflow both.
#[test]
fn a_finger_reaches_every_folder_under_a_path_field() {
	for count in [9, 30] {
		assert_reaches_folders(count);
	}
}

fn assert_reaches_folders(count: usize) {
	let dir = tempfile::tempdir().expect("shots");
	let folders = tempfile::tempdir().expect("folders");
	let names: BTreeSet<_> = (10..10 + count).map(|i| format!("folder-{i}")).collect();
	for name in &names {
		std::fs::create_dir(folders.path().join(name)).expect("folder");
	}
	let mut session = open(&dir);
	for line in [
		"git open fixture",
		"git dialog init",
		"wait 800",
		"click \".pp-field input\"",
		"key Meta+a",
		&format!("type {:?}", format!("{}/", folders.path().display())),
	] {
		run(&mut session, line);
	}
	// A worker reads the folder.
	let deadline = Instant::now() + Duration::from_secs(10);
	while shown(&mut session, ".pp-list", ".pp-list .pp-item").first() != names.first() {
		assert!(Instant::now() < deadline, "the folders are listed");
		thread::sleep(Duration::from_millis(10));
		run(&mut session, "wait 50");
	}
	let field = one(&mut session, ".pp-field input");
	assert_eq!(swiped(&mut session, ".pp-list", ".pp-list .pp-item"), names);
	assert_eq!(session.app().ui.focused(), Some(field), "a pan keeps the path field focused");
}
