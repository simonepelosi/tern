//! A new notebook saved over a file that changed on disk, and the answers to
//! the question that asks, in a headless window with its own file hub.

use std::path::{Path, PathBuf};

use stencil_harness::{Session, Viewport};
use stencil_platform::DialogResult;
use stencil_window::{
	Json,
	system::{DialogId, answer_dialog},
};
use tern::view::{Tern, commands::Command};

/// The overwrite question's buttons.
const OVERWRITE: usize = 0;
const RELOAD: usize = 1;
const CANCEL: usize = 2;

/// The first button of the question about a change on disk: Reload.
const RELOAD_CHANGED: usize = 0;

/// What another program wrote.
const THEIRS: &str = r#"{"cells":[{"cell_type":"code","execution_count":null,"id":"theirs","metadata":{},"outputs":[],"source":["theirs = 2"]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#;

/// A window, and a folder to save into.
struct Desk {
	session: Session<Tern>,
	root:    PathBuf,
	_dir:    tempfile::TempDir,
}

impl Desk {
	fn open(name: &str) -> Self {
		let dir = tempfile::tempdir().expect("a folder");
		// macOS reaches its temporary folder through a symlink; the hub names
		// files by their real path.
		let root = dunce::canonicalize(dir.path()).expect("its real path");
		let args = vec![String::from("--dir"), root.to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
		session
			.open(name, root.join("shots"), viewport, false, "")
			.expect("tern boots");
		let mut desk = Self { session, root, _dir: dir };
		desk.run("ready");
		desk
	}

	/// A new notebook with `mine = 1` in it, its first save stopped by the
	/// overwrite question: a file block has unsaved typing in the file, and
	/// another program wrote `theirs` to it.
	fn asked(name: &str, theirs: impl AsRef<[u8]>) -> (Self, PathBuf) {
		let mut desk = Self::open(name);
		// A name a file block opens as text.
		let path = desk.root.join("a.json");
		std::fs::write(&path, "{}\n").expect("a file");
		desk.run(&format!("file open {}", path.display()));
		desk.run("type x");
		std::fs::write(&path, theirs).expect("their write");
		desk.save_new(&path);
		desk.run("notebook wait");
		assert_eq!(desk.dialogs().len(), 1);
		assert_eq!(desk.cells(), ["mine = 1"]);
		(desk, path)
	}

	/// The same, but the file block saw their write first: the question about
	/// a change on disk is open too, behind the overwrite question.
	fn asked_twice(name: &str) -> (Self, PathBuf) {
		let mut desk = Self::open(name);
		let path = desk.root.join("a.json");
		std::fs::write(&path, "{}\n").expect("a file");
		desk.run(&format!("file open {}", path.display()));
		desk.run("file disk []");
		desk.run("type x");
		std::fs::write(&path, THEIRS).expect("their write");
		desk.save_new(&path);
		desk.run("notebook wait");
		assert_eq!(desk.dialogs().len(), 2);
		(desk, path)
	}

	fn run(&mut self, line: &str) -> Option<Json> {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"))
	}

	/// Opens a new notebook, types in it and saves it to `path`.
	fn save_new(&mut self, path: &Path) {
		Command::NewNotebook.run(self.session.app());
		self.run("notebook wait");
		self.run("notebook type mine = 1");
		self.run("notebook save");
		self.answer(0, DialogResult::Save(Some(path.to_path_buf())));
	}

	/// The only notebook block's state.
	fn notebook(&mut self) -> Json {
		self.run("state").expect("a state")["notebook_blocks"][0].clone()
	}

	/// The source of each of its cells.
	fn cells(&mut self) -> Vec<String> {
		let notebook = self.notebook();
		let cells = notebook["cells"].as_array().expect("cells");
		cells
			.iter()
			.map(|cell| cell["source"].as_str().expect("a source").to_owned())
			.collect()
	}

	fn dialogs(&mut self) -> Vec<DialogId> {
		self.session.app().system.dialogs().collect()
	}

	/// Answers the `n`th open system dialog.
	fn answer(&mut self, n: usize, result: DialogResult) {
		let id = self.dialogs()[n];
		answer_dialog(self.session.app(), id, result);
	}

	fn press(&mut self, n: usize, button: usize) {
		self.answer(n, DialogResult::Message { button, checked: false });
	}

	/// The notebook shows `theirs`, still what is on disk at `path`, and is
	/// that file's.
	#[track_caller]
	fn shows_theirs(&mut self, path: &Path, theirs: impl AsRef<[u8]>) {
		self.run("notebook wait");
		assert_eq!(self.cells(), ["theirs = 2"]);
		let notebook = self.notebook();
		assert_eq!(notebook["path"], path.to_string_lossy().as_ref());
		assert_eq!(notebook["dirty"], false);
		assert_eq!(std::fs::read(path).expect("their file"), theirs.as_ref());
	}

	/// The reload failed: a notice says so, and the notebook is still the
	/// unsaved one.
	#[track_caller]
	fn keeps_mine(&mut self, path: &Path) {
		self.run("notebook wait");
		let notebook = self.notebook();
		assert_eq!(notebook["phase"], "ready");
		assert_eq!(notebook["dirty"], true);
		assert_ne!(notebook["path"], path.to_string_lossy().as_ref());
		assert_eq!(self.cells(), ["mine = 1"]);
		let ui = &self.session.app().ui;
		let toasts = ui.query_all(".toast").expect("a selector");
		assert!(
			toasts
				.iter()
				.any(|&toast| ui.text_content(toast).contains("Couldn't open a.json")),
			"no notice"
		);
	}

	/// Saving again asks where, and the cells get there.
	#[track_caller]
	fn saves_elsewhere(&mut self) {
		let path = self.root.join("b.ipynb");
		self.run("notebook save");
		self.answer(0, DialogResult::Save(Some(path.clone())));
		self.lands(&path, "mine = 1");
	}

	/// `path` gets `text`, and the notebook is that file's.
	#[track_caller]
	fn lands(&mut self, path: &Path, text: &str) {
		self.run("notebook wait");
		assert_eq!(self.notebook()["path"], path.to_string_lossy().as_ref());
		let on_disk = std::fs::read_to_string(path).expect("the saved notebook");
		assert!(on_disk.contains(text), "{on_disk}");
	}
}

#[test]
fn reload_shows_the_file_and_the_notebook_is_its_from_then_on() {
	let (mut desk, path) = Desk::asked("notebook-reload", THEIRS);
	desk.press(0, RELOAD);
	desk.shows_theirs(&path, THEIRS);

	// A save goes there without asking where.
	desk.run("notebook edit");
	desk.run("notebook type saved_");
	desk.run("notebook save");
	assert_eq!(desk.dialogs().len(), 0);
	desk.lands(&path, "saved_");

	// So does Save in the question a close asks.
	desk.run("notebook type closed_");
	Command::ClosePane.run(desk.session.app());
	assert_eq!(desk.dialogs().len(), 1);
	desk.press(0, 0);
	desk.run("notebook wait");
	assert!(desk.notebook().is_null(), "the block closed");
	let text = std::fs::read_to_string(&path).expect("the saved notebook");
	assert!(text.contains("closed_"), "{text}");
}

/// The file block's document is UTF-8; what the other program wrote is not.
#[test]
fn reload_shows_a_file_rewritten_in_another_encoding() {
	let theirs: Vec<u8> = "\u{feff}"
		.encode_utf16()
		.chain(THEIRS.encode_utf16())
		.flat_map(u16::to_le_bytes)
		.collect();
	let (mut desk, path) = Desk::asked("notebook-reload-utf16", &theirs);
	desk.press(0, RELOAD);
	desk.shows_theirs(&path, &theirs);

	// The document took that encoding too: a save asks nothing and keeps it.
	desk.run("notebook edit");
	desk.run("notebook type saved_");
	desk.run("notebook save");
	desk.run("notebook wait");
	assert_eq!(desk.dialogs().len(), 0);
	assert_eq!(desk.notebook()["dirty"], false);
	let saved = std::fs::read(&path).expect("the saved notebook");
	assert!(saved.starts_with(b"\xff\xfe"), "not UTF-16LE");
	let text = stencil_textbuf::encoding::decode(&saved).rope.to_string();
	assert!(text.contains("saved_"), "{text}");
}

/// The file's document changed from the disk before: the notebook asks about
/// that too, and Reload there is the same.
#[test]
fn reload_in_the_changed_on_disk_question_shows_the_file() {
	let (mut desk, path) = Desk::asked_twice("notebook-reload-changed");
	desk.press(0, CANCEL);
	desk.press(0, RELOAD_CHANGED);
	desk.shows_theirs(&path, THEIRS);
}

/// The save the user chose is still running when the second question is
/// answered: it decides what the file and the notebook hold.
#[test]
fn reload_while_an_overwrite_is_saving_keeps_the_cells() {
	let (mut desk, path) = Desk::asked_twice("notebook-reload-saving");
	desk.press(0, OVERWRITE);
	desk.press(0, RELOAD_CHANGED);
	desk.lands(&path, "mine = 1");
	assert_eq!(desk.cells(), ["mine = 1"]);
	assert_eq!(desk.notebook()["dirty"], false);
}

#[test]
fn reload_of_a_file_that_is_gone_keeps_the_cells() {
	let (mut desk, path) = Desk::asked("notebook-reload-gone", THEIRS);
	std::fs::remove_file(&path).expect("their delete");
	desk.press(0, RELOAD);
	desk.keeps_mine(&path);
	desk.saves_elsewhere();
}

#[test]
fn reload_of_a_file_that_is_no_notebook_keeps_the_cells() {
	let (mut desk, path) = Desk::asked("notebook-reload-other", "not a notebook");
	desk.press(0, RELOAD);
	desk.keeps_mine(&path);
	assert_eq!(std::fs::read_to_string(&path).expect("their file"), "not a notebook");
	desk.saves_elsewhere();
}

#[test]
fn cancel_keeps_the_cells_and_the_file() {
	let (mut desk, path) = Desk::asked("notebook-reload-cancel", THEIRS);
	desk.press(0, CANCEL);
	desk.run("notebook wait");
	assert_eq!(desk.cells(), ["mine = 1"]);
	let notebook = desk.notebook();
	assert_eq!(notebook["dirty"], true);
	assert_ne!(notebook["path"], path.to_string_lossy().as_ref());
	assert_eq!(std::fs::read_to_string(&path).expect("their file"), THEIRS);
}

#[test]
fn overwrite_writes_the_cells() {
	let (mut desk, path) = Desk::asked("notebook-reload-overwrite", THEIRS);
	desk.press(0, OVERWRITE);
	desk.lands(&path, "mine = 1");
	assert_eq!(desk.cells(), ["mine = 1"]);
	assert_eq!(desk.notebook()["dirty"], false);
}
