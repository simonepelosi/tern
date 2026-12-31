//! A new notebook whose first save did not go through is saved again, in a
//! headless window with its own file hub.

use std::path::{Path, PathBuf};

use stencil_harness::{Session, Viewport};
use stencil_platform::DialogResult;
use stencil_window::{Json, system::answer_dialog};
use tern::view::{Tern, commands::Command};

/// The overwrite question's buttons.
const OVERWRITE: usize = 0;
const CANCEL: usize = 2;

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

	fn path(&self, name: &str) -> PathBuf {
		self.root.join(name)
	}

	fn run(&mut self, line: &str) -> Option<Json> {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"))
	}

	/// The only notebook block's state.
	fn notebook(&mut self) -> Json {
		self.run("state").expect("a state")["notebook_blocks"][0].clone()
	}

	/// Opens a new notebook with something typed in it.
	fn new_notebook(&mut self) {
		Command::NewNotebook.run(self.session.app());
		self.run("notebook wait");
		self.run("notebook type kept = 1");
		assert_eq!(self.notebook()["dirty"], true);
	}

	/// Answers the only open system dialog.
	fn answer(&mut self, result: DialogResult) {
		let app = self.session.app();
		let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("one dialog is open");
		};
		answer_dialog(app, id, result);
	}

	fn press(&mut self, button: usize) {
		self.answer(DialogResult::Message { button, checked: false });
	}

	/// Saves the unnamed notebook, choosing `path` in the Save dialog.
	fn save_to(&mut self, path: &Path) {
		self.run("notebook save");
		self.answer(DialogResult::Save(Some(path.to_path_buf())));
		assert_eq!(self.notebook()["dirty"], false, "the save started");
	}

	/// The save fails: the notebook has unsaved changes again.
	#[track_caller]
	fn fails(&mut self) {
		self.run("notebook wait");
		assert_eq!(self.notebook()["dirty"], true);
	}

	#[track_caller]
	fn asks_overwrite(&mut self) {
		self.run("notebook wait");
		assert_eq!(self.session.app().system.dialogs().count(), 1);
	}

	/// The save lands: the block goes on at `path`, which has its text.
	#[track_caller]
	fn lands(&mut self, path: &Path) {
		self.run("notebook wait");
		let notebook = self.notebook();
		assert_eq!(notebook["path"], path.to_string_lossy().as_ref());
		assert_eq!(notebook["dirty"], false);
		let text = std::fs::read_to_string(path).expect("the saved notebook");
		assert!(text.contains("kept = 1"), "{text}");
	}
}

#[test]
fn a_failed_first_save_can_go_to_the_same_path_again() {
	let mut desk = Desk::open("notebook-save-failed");
	let path = desk.path("later/a.ipynb");
	desk.new_notebook();
	desk.save_to(&path);
	desk.fails();
	std::fs::create_dir(desk.path("later")).expect("the missing folder");
	desk.save_to(&path);
	desk.lands(&path);
}

/// The first save could not even read what was there: the second looks again.
#[test]
fn a_first_save_onto_an_unreadable_path_can_go_there_again() {
	let mut desk = Desk::open("notebook-save-unreadable");
	let path = desk.path("a.ipynb");
	std::fs::create_dir(&path).expect("a folder in the way");
	desk.new_notebook();
	desk.save_to(&path);
	desk.fails();
	std::fs::remove_dir(&path).expect("out of the way");
	desk.save_to(&path);
	desk.lands(&path);
}

#[test]
fn a_cancelled_first_save_can_go_to_the_same_path_again() {
	let mut desk = Desk::open("notebook-save-cancelled");
	// A name a file block opens as text.
	let path = desk.path("a.json");
	std::fs::write(&path, "{}\n").expect("a file");
	// Unsaved typing in a file block keeps the document at the text from
	// before another program's write, so the save has to ask.
	desk.run(&format!("file open {}", path.display()));
	desk.run("type x");
	desk.run("file disk theirs");
	desk.new_notebook();
	desk.save_to(&path);
	desk.asks_overwrite();
	desk.press(CANCEL);
	assert_eq!(std::fs::read_to_string(&path).expect("their file"), "theirs");
	desk.save_to(&path);
	desk.asks_overwrite();
	desk.press(OVERWRITE);
	desk.lands(&path);
}

#[test]
fn a_failed_first_save_can_go_to_another_path() {
	let mut desk = Desk::open("notebook-save-elsewhere");
	let path = desk.path("a.ipynb");
	desk.new_notebook();
	desk.save_to(&desk.path("missing/a.ipynb"));
	desk.fails();
	desk.save_to(&path);
	desk.lands(&path);
}
