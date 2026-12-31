//! Delete, ⇧Delete, F2, the name field and New Folder's key in the Files pane,
//! in a headless window.

use std::path::PathBuf;

use stencil_harness::{Session, Viewport};
use stencil_platform::DialogResult;
use stencil_window::system::answer_dialog;
use tern::view::Tern;

/// The pane on a folder holding `doomed.txt` and `kept.txt`, the cursor on
/// the first.
struct Folder {
	session: Session<Tern>,
	doomed:  PathBuf,
	kept:    PathBuf,
}

impl Folder {
	fn open(name: &str) -> Self {
		let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 700.0, scale: 1.0 };
		session
			.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
			.expect("tern boots");
		let tree = tern::session::scratch_dir().join(name);
		std::fs::create_dir_all(&tree).expect("the folder");
		let doomed = tree.join("doomed.txt");
		let kept = tree.join("kept.txt");
		std::fs::write(&doomed, "text").expect("a file");
		std::fs::write(&kept, "text").expect("a file");
		let mut folder = Self { session, doomed, kept };
		for line in ["ready", &format!("files root {}", tree.display()), "files wait"] {
			folder.run(line);
		}
		folder.run("files focus");
		folder.run("files cursor doomed.txt");
		folder
	}

	/// Runs control line `line`; panics on an error.
	fn run(&mut self, line: &str) {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"));
	}

	/// Presses `combo` and waits for what it started.
	fn press(&mut self, combo: &str) {
		self.run(&format!("key {combo}"));
		self.run("files wait");
	}

	/// The system questions not answered yet.
	fn questions(&mut self) -> usize {
		self.session.app().system.dialogs().count()
	}

	/// Opens both files in editor blocks and edits them, then puts the
	/// cursor back on the first.
	fn edit_both(&mut self) {
		// Out of the pane, so typing reaches the editor.
		self.run("files hide");
		for path in [self.doomed.clone(), self.kept.clone()] {
			self.run(&format!("file open {}", path.display()));
			self.run("type x");
		}
		self.run("files show");
		self.run("files wait");
		self.run("files cursor doomed.txt");
	}

	/// What the control line `line` answers.
	fn answer(&mut self, line: &str) -> String {
		let (result, _) = self.session.control(line);
		result
			.unwrap_or_else(|e| panic!("{line}: {e}"))
			.expect("an answer")
			.to_string()
	}

	/// Shows a new folder holding `files` in the pane.
	fn show(&mut self, files: &[String]) -> PathBuf {
		let tree = self.kept.parent().expect("its folder").join("names");
		let _ = std::fs::remove_dir_all(&tree);
		std::fs::create_dir_all(&tree).expect("the folder");
		for name in files {
			std::fs::write(tree.join(name), "text").expect("a file");
		}
		self.run(&format!("files root {}", tree.display()));
		self.run("files wait");
		tree
	}

	/// Each name shown with its top and bottom, from the top down.
	fn names(&mut self) -> Vec<(String, f32, f32)> {
		let ui = &mut self.session.app().ui;
		let mut shown = Vec::new();
		for name in ui.query_all(".ft-row .lbl").expect("a selector") {
			if ui.visible(name) {
				let r = ui.rect(name).raw();
				shown.push((ui.text_content(name), r.y, r.y + r.h));
			}
		}
		shown.sort_by(|a, b| a.1.total_cmp(&b.1));
		shown
	}

	/// The top and bottom of the name field.
	fn field(&mut self) -> (f32, f32) {
		let ui = &mut self.session.app().ui;
		let [node] = ui.query_all(".ft-rename").expect("a selector")[..] else {
			panic!("one field");
		};
		let r = ui.rect(node).raw();
		(r.y, r.y + r.h)
	}

	/// The names above and below the name field; panics when one is under it.
	fn around(&mut self) -> (Vec<String>, Vec<String>) {
		let (top, bottom) = self.field();
		let (above, rest): (Vec<_>, Vec<_>) =
			self.names().into_iter().partition(|name| name.2 <= top);
		assert!(rest.iter().all(|name| name.1 >= bottom), "{rest:?} under {top}..{bottom}");
		let texts = |names: Vec<(String, f32, f32)>| names.into_iter().map(|n| n.0).collect();
		(texts(above), texts(rest))
	}

	/// Waits until the pane has `rows` rows, as the disk's changes arrive.
	fn until_rows(&mut self, rows: usize) {
		for _ in 0..200 {
			self.run("wait 50");
			let root = self.session.app().session.files.root().expect("a root");
			if root.shown().1.len() == rows {
				self.run("wait 500");
				return;
			}
			std::thread::sleep(std::time::Duration::from_millis(25));
		}
		panic!("never {rows} rows");
	}

	/// The one open system question, drawn by Tern instead (as without a
	/// system dialog tool).
	fn draw_question(&mut self) {
		let app = self.session.app();
		let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("one question");
		};
		answer_dialog(app, id, DialogResult::Unshown);
		self.run("wait 300");
	}

	/// Whether Tern's drawn question is up.
	fn drawn(&mut self) -> bool {
		let ui = &self.session.app().ui;
		ui.query_all(".tn-ask")
			.expect("a selector")
			.into_iter()
			.any(|n| !ui.is_exiting(n))
	}
}

#[test]
fn delete_trashes_the_selection() {
	let mut folder = Folder::open("files-delete-trash");
	// The headless Trash, emptied of an earlier run's file.
	let trashed = tern::session::scratch_dir().join("tern-trash/.tern-trash/doomed.txt");
	let _ = std::fs::remove_file(&trashed);
	folder.press("Delete");
	assert_eq!(folder.questions(), 0);
	assert!(!folder.doomed.exists());
	assert!(folder.kept.exists());
	assert!(trashed.exists(), "moved to the Trash, not deleted");
}

/// Renaming a file open with unsaved text keeps its block on it: Save writes
/// the new name.
#[test]
fn a_renamed_open_file_saves_under_its_new_name() {
	let mut folder = Folder::open("files-rename-open");
	let renamed = folder.doomed.with_file_name("renamed.txt");
	let _ = std::fs::remove_file(&renamed);
	folder.run("files hide");
	folder.run(&format!("file open {}", folder.doomed.display()));
	folder.run("type x");
	for line in ["files show", "files wait", "files cursor doomed.txt"] {
		folder.run(line);
	}
	folder.press("F2");
	folder.run("type renamed");
	folder.press("Enter");
	assert!(renamed.exists() && !folder.doomed.exists());
	folder.run("file save");
	folder.run("file wait saved");
	assert!(std::fs::read_to_string(&renamed).unwrap().starts_with('x'));
	assert!(!folder.doomed.exists(), "the old name came back");
}

#[test]
fn shift_delete_asks_and_cancel_keeps_the_file() {
	let mut folder = Folder::open("files-delete-cancel");
	folder.press("shift+Delete");
	assert_eq!(folder.questions(), 1);
	assert!(folder.doomed.exists(), "nothing is deleted before the answer");
	folder.draw_question();
	assert!(folder.drawn());
	// Cancel is the default button.
	folder.press("Enter");
	folder.run("wait 300");
	assert!(!folder.drawn(), "⏎ answered the question");
	assert!(folder.doomed.exists());
}

#[test]
fn the_question_names_an_unsaved_file() {
	let mut folder = Folder::open("files-delete-unsaved");
	folder.edit_both();
	folder.press("shift+Delete");
	let system = folder.answer("system");
	assert!(system.contains(r"doomed.txt\n\nThere are unsaved changes in an editor."), "{system}");
}

#[test]
fn the_phone_sheet_names_every_unsaved_file() {
	let mut folder = Folder::open("files-delete-phone");
	folder.edit_both();
	folder.run("phone on");
	folder.run("size 390 844");
	folder.run("files select doomed.txt kept.txt");
	folder.press("shift+Delete");
	folder.run("wait 600");
	let body = folder.answer("tree .fb-cf-body");
	for line in
		["This can't be undone.", "doomed.txt", "kept.txt", "There are unsaved changes in an editor."]
	{
		assert!(body.contains(line), "{line}: {body}");
	}
}

#[test]
fn the_answer_runs_on_the_host_asked_about() {
	let mut folder = Folder::open("files-delete-host");
	folder.press("shift+Delete");
	// The pane moves to another host while the question is up.
	let app = folder.session.app();
	app.session.files.root_mut().expect("a root").key.host = 1;
	let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
		panic!("one question");
	};
	answer_dialog(app, id, DialogResult::Message { button: 0, checked: false });
	app.session.files.root_mut().expect("a root").key.host = 0;
	folder.run("files wait");
	assert!(!folder.doomed.exists());
}

#[test]
fn shift_delete_confirmed_deletes_the_file() {
	let mut folder = Folder::open("files-delete-confirm");
	folder.press("shift+Delete");
	folder.run("dialog button 0");
	folder.run("files wait");
	assert!(!folder.doomed.exists());
	assert!(folder.kept.exists());
}

/// The field for a name is see-through in a glass window, so no row's name
/// may show under it: a renamed row drops its own, and the rows from a new
/// entry's place on move down until the field closes.
#[test]
fn no_name_shows_under_the_name_field() {
	let mut folder = Folder::open("files-name-field");
	folder.show(&["a.txt", "b.txt", "zebra.txt"].map(String::from));
	folder.run("files cursor a.txt");
	let before = folder.names();
	assert_eq!(before.len(), 3);

	// `untitled` sorts between `b.txt` and `zebra.txt`.
	folder.press("cmd+n");
	let (above, below) = folder.around();
	assert_eq!((above.len(), below.len()), (2, 1));
	assert_eq!(folder.names()[..2], before[..2]);
	folder.press("Escape");
	assert_eq!(folder.names(), before);

	folder.press("F2");
	assert_eq!(folder.names(), before[1..]);
	folder.press("Escape");
	assert_eq!(folder.names(), before);
}

/// Files come and go while a name is typed (agents write them): the field
/// stays with its entry, and only that entry's name is hidden.
#[test]
fn the_name_field_follows_its_entry() {
	let mut folder = Folder::open("files-name-follow");
	let tree = folder.show(&["b.txt", "c.txt", "d.txt", "zebra.txt"].map(String::from));
	let write = |name: &str| std::fs::write(tree.join(name), "text").expect("a file");
	let split = |above: &[&str], below: &[&str]| {
		let own = |names: &[&str]| names.iter().copied().map(String::from).collect::<Vec<_>>();
		(own(above), own(below))
	};
	folder.run("files cursor c.txt");
	folder.press("F2");
	folder.run("type typed");
	assert_eq!(folder.around(), split(&["b.txt"], &["d.txt", "zebra.txt"]));
	write("a.txt");
	folder.until_rows(5);
	assert_eq!(folder.around(), split(&["a.txt", "b.txt"], &["d.txt", "zebra.txt"]));

	// The renamed file goes away and comes back: what was typed stays, over
	// no other name.
	std::fs::remove_file(tree.join("c.txt")).expect("the file");
	folder.until_rows(4);
	assert_eq!(folder.around(), split(&["a.txt", "b.txt"], &["d.txt", "zebra.txt"]));
	write("c.txt");
	folder.until_rows(5);
	assert_eq!(folder.around(), split(&["a.txt", "b.txt"], &["d.txt", "zebra.txt"]));
	folder.press("Enter");
	assert!(tree.join("typed.txt").exists(), "⏎ renamed the entry");
	assert!(!tree.join("c.txt").exists());

	// A new entry keeps the place where it will sort.
	folder.press("cmd+n");
	let sorted = ["a.txt", "b.txt", "d.txt", "typed.txt"];
	assert_eq!(folder.around(), split(&sorted, &["zebra.txt"]));
	std::fs::remove_file(tree.join("a.txt")).expect("the file");
	folder.until_rows(4);
	assert_eq!(folder.around(), split(&sorted[1..], &["zebra.txt"]));
}

/// A new entry that sorts last in a list taller than the pane is named in
/// view.
#[test]
fn a_new_entry_past_the_last_row_scrolls_into_view() {
	let mut folder = Folder::open("files-name-end");
	let files: Vec<_> = (10..70).map(|i| format!("f{i}.txt")).collect();
	folder.show(&files);
	folder.run("files focus");
	folder.press("End");
	folder.run("wait 300");
	folder.press("cmd+n");
	folder.run("wait 300");
	let (above, below) = folder.around();
	assert_eq!(above.last().map(String::as_str), Some("f69.txt"));
	assert!(below.is_empty(), "{below:?}");
	let ui = &mut folder.session.app().ui;
	let [body] = ui.query_all(".ft-body").expect("a selector")[..] else {
		panic!("one list");
	};
	let body = ui.rect(body).raw();
	let (top, bottom) = folder.field();
	assert!(body.y <= top && bottom <= body.y + body.h, "{top}..{bottom} in {body:?}");

	// In Tiles the list runs past its last readable row, into the fade
	// beside the widget bar. The field must clear it like the last file.
	folder.press("Escape");
	folder.run("layout tiles");
	folder.run("widgets classic");
	folder.run("files cursor f69.txt");
	let (_, _, last) = folder.names().pop().expect("last row");
	folder.press("cmd+n");
	folder.run("wait 300");
	let (_, bottom) = folder.field();
	assert!(bottom <= last + 0.5, "field ends at {bottom}, last file at {last}");
}

/// The blank part of the tree targets the root, even with a folder selected.
#[test]
fn new_entries_from_blank_space_go_in_the_root() {
	let mut folder = Folder::open("files-new-root");
	let tree = folder.show(&[]);
	folder.run("files touch parent/inside.txt");
	folder.run("files wait");

	for (button, name) in [("last", "new-folder"), ("first", "new.txt")] {
		folder.run("files cursor parent");
		folder.run("click .ft-body right");
		folder.run("wait 300");
		folder.run(&format!("click .tn-mi-btn:{button}-child"));
		folder.run(&format!("type {name}"));
		folder.press("Enter");
	}
	assert!(tree.join("new-folder").is_dir());
	assert!(tree.join("new.txt").is_file());

	folder.run("files select parent new-folder");
	folder.run("click .ft-body");
	let selection = folder.session.app().session.files.root().unwrap().shown().2;
	assert!(selection.is_empty() && selection.cursor().is_none());
	folder.press("cmd+shift+n");
	folder.run("type keyboard");
	folder.press("Enter");
	assert!(tree.join("keyboard").is_dir());
}

/// Opening the menu can auto-reveal the file opened with Enter. It must
/// not redirect creation or paste into that file's parent.
#[test]
fn the_blank_menu_ignores_an_auto_revealed_file() {
	let mut folder = Folder::open("files-new-reveal");
	let tree = folder.show(&[]);
	folder.run("files touch parent/inside.txt");
	folder.run("files wait");
	folder.run("files expand parent");
	folder.run("files wait");
	folder.run("files cursor parent/inside.txt");
	folder.press("cmd+c");
	folder.press("Enter");
	folder.run("click .ft-body right");
	folder.run("wait 300");
	folder.run("click .tn-mi-btn:last-child");
	folder.run("type two");
	folder.press("Enter");
	assert!(tree.join("two").is_dir());

	folder.run("files cursor parent/inside.txt");
	folder.press("Enter");
	folder.run("click .ft-body right");
	folder.run("wait 300");
	let ui = &mut folder.session.app().ui;
	let paste = ui
		.query_all(".pop .mi")
		.unwrap()
		.into_iter()
		.find(|&node| ui.text_content(node).contains("Paste"))
		.expect("Paste in the blank-space menu");
	let at = ui.rect_now(paste).raw().center();
	folder.run(&format!("click {} {}", at.x, at.y));

	// The headless session has no window sync to complete the clipboard
	// read. Move the cursor before delivering it, as a late reply can do.
	folder.run("files cursor parent");
	let app = folder.session.app();
	let dest = app
		.tree
		.ops
		.paste_pending
		.take()
		.expect("the menu asked to paste");
	tern::view::files::ops::paste_clipboard(app, dest, stencil_window::ClipboardData::default());
	folder.run("files wait");
	assert!(tree.join("inside.txt").is_file());
}

/// Right-clicking commits the first name and selects its new folder.
#[test]
fn the_blank_menu_ignores_a_finishing_create() {
	let mut folder = Folder::open("files-new-pending");
	let tree = folder.show(&[]);
	folder.run("files focus");
	folder.press("cmd+shift+n");
	folder.run("type one");
	folder.run("click .ft-body right");
	folder.run("wait 300");
	folder.run("click .tn-mi-btn:first-child");
	folder.run("type two.txt");
	folder.press("Enter");
	assert!(tree.join("one").is_dir());
	assert!(tree.join("two.txt").is_file());
}

/// ⇧⌘N makes a folder while a row of Files has the focus, though it starts a
/// session elsewhere. PCs start one with a key Files has no use for.
#[test]
fn new_folder_keeps_the_new_sessions_key_in_files() {
	let mut folder = Folder::open("files-new-folder-key");
	let sessions = folder.session.app().session.spaces.len();
	let editing = |folder: &mut Folder, selector: &str| {
		!folder
			.session
			.app()
			.ui
			.query_all(selector)
			.unwrap()
			.is_empty()
	};
	let pc = cfg!(any(windows, target_os = "linux"));
	if pc {
		// On PCs `cmd` is Ctrl and AltGr+N can arrive as Ctrl+Alt+N.
		folder.press("cmd+alt+n");
		assert!(!editing(&mut folder, ".ft-rename.phantom"));
	}
	folder.press("cmd+n");
	assert!(editing(&mut folder, ".ft-rename.phantom"));
	assert!(!editing(&mut folder, ".ft-rename.phantom.dir"));
	folder.press("Escape");
	folder.press("cmd+shift+n");
	assert!(editing(&mut folder, ".ft-rename.phantom.dir"));
	assert_eq!(folder.session.app().session.spaces.len(), sessions);
	if pc {
		folder.press("Escape");
		folder.press("cmd+shift+F9");
		assert_eq!(folder.session.app().session.spaces.len(), sessions + 1);
	}
}

#[test]
fn delete_with_another_modifier_does_nothing() {
	let mut folder = Folder::open("files-delete-modified");
	for combo in ["cmd+Delete", "ctrl+Delete", "alt+Delete", "cmd+shift+Delete"] {
		folder.press(combo);
		assert_eq!(folder.questions(), 0, "{combo}");
		assert!(folder.doomed.exists(), "{combo}");
	}
}
