//! Scrollback snapshots opened from the command palette in a headless window.

use stencil_harness::{Session, Viewport};
use tempfile::TempPath;
use tern::{
	session::hosts::{LOCAL, host_of},
	view::{Tern, file},
};

struct Window {
	session: Session<Tern>,
	dir:     tempfile::TempDir,
}

impl Window {
	fn new(name: &str) -> Self {
		let dir = tempfile::tempdir().expect("a test folder");
		let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
		session
			.open(name, dir.path().join("shots"), viewport, false, "")
			.expect("Tern boots");
		let mut window = Self { session, dir };
		window.run("ready");
		window
	}

	fn run(&mut self, line: &str) {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|error| panic!("{line}: {error}"));
	}

	fn focus(&mut self, pane: u64) {
		let app = self.session.app();
		app.session.focus(pane);
		app.render();
	}

	fn feed(&mut self, text: &str) {
		let path = self.dir.path().join("terminal-output.txt");
		std::fs::write(&path, format!("\\e[3J\\e[2J\\e[H{text}\n")).expect("terminal output");
		self.run(&format!("feed {:?}", path.to_str().expect("a UTF-8 path")));
	}

	fn open_scrollback(&mut self) {
		self.run("palette Open scrollback in editor");
		self.run("key Enter");
	}

	fn wait_for(&mut self, mut ready: impl FnMut(&Tern) -> bool) {
		let start = std::time::Instant::now();
		while !ready(self.session.app()) {
			assert!(start.elapsed() < std::time::Duration::from_secs(5), "snapshot did not open");
			self.run("wait 16");
		}
	}

	fn native_snapshot(&mut self, expected: &str) -> TempPath {
		let before = self.session.app().session.file_block_ids();
		self.open_scrollback();
		self.wait_for(|app| app.session.file_block_ids().len() > before.len());
		let app = self.session.app();
		let new: Vec<_> = app
			.session
			.file_block_ids()
			.into_iter()
			.filter(|id| !before.contains(id))
			.collect();
		let [id] = new.as_slice() else {
			panic!("expected one new editor block, got {new:?}");
		};
		let id = *id;
		let block = app
			.session
			.pane(id)
			.and_then(|pane| pane.file())
			.expect("scrollback opens in a file block");
		let snapshot = TempPath::try_from_path(block.file.path.clone()).expect("a snapshot path");
		assert_eq!(block.file.host, LOCAL);
		assert_eq!(app.session.current_host(), LOCAL);
		assert_eq!(app.session.focus_id(), Some(id));
		self.run("file wait");
		let text = file::text(self.session.app(), id).expect("text in the editor");
		assert!(text.contains(expected), "the editor should contain {expected:?}, got {text:?}");
		snapshot
	}
}

#[test]
fn scrollback_editor_keeps_each_snapshot_and_uses_the_selected_editor() {
	let mut window = Window::new("scrollback-editor");
	let terminal = window.session.app().session.focus_id().expect("a terminal");
	window.run("file open notes.md beside");
	let editor = window
		.session
		.app()
		.session
		.focused()
		.expect("an existing editor");
	let existing = editor.file().expect("a file").file.clone();
	let editor = editor.id;

	window.focus(terminal);
	window.feed("first scrollback snapshot");
	let first = window.native_snapshot("first scrollback snapshot");
	let first_text = std::fs::read_to_string(&first).expect("the first snapshot");

	window.focus(terminal);
	window.feed("second scrollback snapshot");
	let second = window.native_snapshot("second scrollback snapshot");
	assert_ne!(&*first, &*second);
	assert_eq!(std::fs::read_to_string(&first).expect("the first snapshot"), first_text);
	let app = window.session.app();
	let block = app
		.session
		.pane(editor)
		.and_then(|pane| pane.file())
		.expect("the existing editor stays open");
	assert_eq!(block.file, existing);
	let system = app.system.json();
	let log = system["log"].as_array().expect("the headless system log");
	assert!(log.iter().all(|call| call["op"] != "open-path"));

	window.focus(terminal);
	window.run("prefs search Open scrollback in");
	window.run("click \".pf-seg[aria-label='Open scrollback in'] button:nth-child(2)\"");
	window.run("prefs close");
	window.open_scrollback();
	window.wait_for(|app| {
		app.system.json()["log"]
			.as_array()
			.is_some_and(|log| log.iter().any(|call| call["op"] == "open-path"))
	});

	let app = window.session.app();
	assert_eq!(app.session.focus_id(), Some(terminal));
	let system = app.system.json();
	let call = system["log"]
		.as_array()
		.expect("the headless system log")
		.iter()
		.find(|call| call["op"] == "open-path")
		.expect("a system open request");
	let path = call["path"].as_str().expect("the requested path");
	let external = TempPath::try_from_path(path).expect("a snapshot path");
	let text = std::fs::read_to_string(&external).expect("the external snapshot");
	assert!(text.contains("second scrollback snapshot"));
}

#[test]
fn scrollback_editor_on_phone_returns_to_the_terminal() {
	let mut window = Window::new("phone-scrollback-editor");
	window.run("size 390 844 3");
	window.run("phone");
	let terminal = window.session.app().session.focus_id().expect("a terminal");
	window.feed("scrollback shown on the phone");
	let _snapshot = window.native_snapshot("scrollback shown on the phone");
	let app = window.session.app();
	let editor = app.session.focus_id().expect("an editor");
	assert_eq!(app.session.covered(editor), Some(terminal));
	window.run("click \"#tn-ph-back\"");
	window.run("wait 300");
	assert_eq!(window.session.app().session.focus_id(), Some(terminal));
}

#[test]
fn scrollback_editor_opens_a_remote_terminals_snapshot_locally() {
	let mut window = Window::new("remote-scrollback-editor");
	window.run("remote loopback can@devbox");
	let terminal = window
		.session
		.app()
		.session
		.focus_id()
		.expect("the remote terminal");
	assert_ne!(host_of(terminal), LOCAL);
	window.feed("scrollback from a remote terminal");
	let _snapshot = window.native_snapshot("scrollback from a remote terminal");
	assert_eq!(window.session.app().session.current_host(), LOCAL);
}
