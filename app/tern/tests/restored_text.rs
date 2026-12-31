//! Unsaved text a restarted daemon brought back from its journals, in files
//! that something other than a file block opens and lets go: nobody is asked
//! about it, so it stays, until a user is asked and does not save it.
#![cfg(all(unix, hosts))]

use std::{
	path::{Path, PathBuf},
	sync::Arc,
	thread,
	time::{Duration, Instant},
};

use stencil_editor::Load;
use stencil_textbuf::ChangeSet;
use stencil_ui::{InputEvent, Modifiers, Pointer};
use stencil_window::{
	Doc,
	system::{DialogResult, answer_dialog},
};
use tern::{
	daemon::{client::Client, private_socket, serve},
	files::{
		client::{FileEvent, Files},
		hub::Hub,
	},
	filetree::{self, RootKey},
	session::{
		Session,
		hosts::LOCAL,
		sqlite::{Start, Startup, Target as Database},
	},
	settings::{CONFIG_DIR_ENV, ConfirmClose, Settings},
	view::{
		Tern, board,
		file::{self, FileRef, Open, Where},
		files,
		guard::{self, Closing, Target},
		notebook, quicklook, sqlite,
	},
};

/// Don't Save, in every question about unsaved text.
const DONT_SAVE: usize = 1;
/// Cancel, in the same questions and the one about overwriting a file.
const CANCEL: usize = 2;

/// Calls `step` until it answers.
fn until<T>(what: &str, mut step: impl FnMut() -> Option<T>) -> T {
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		if let Some(answer) = step() {
			return answer;
		}
		assert!(Instant::now() < deadline, "gave up waiting for {what}");
		thread::sleep(Duration::from_millis(2));
	}
}

/// Opens `path` through `files`: the version and text its hub has.
fn read(files: &mut Files, path: &Path) -> (u64, String) {
	let doc = files.open(&FileRef::local(path), true);
	let (mut at, mut read) = (0, String::new());
	until("the file", || {
		let mut loaded = false;
		for event in files.poll() {
			match event {
				FileEvent::Meta { doc: d, version, .. } if d == doc => at = version,
				FileEvent::Chunk { doc: d, text, .. } if d == doc => read.push_str(&text.to_string()),
				FileEvent::Loaded { doc: d } => loaded |= d == doc,
				_ => {},
			}
		}
		loaded.then_some(())
	});
	(at, read)
}

/// Opens `path` through `files` and waits for its text: its document.
fn load(files: &mut Files, path: &Path) -> u64 {
	let doc = files.open(&FileRef::local(path), true);
	until("the file", || {
		files
			.poll()
			.any(|e| matches!(e, FileEvent::Loaded { .. }))
			.then_some(())
	});
	doc
}

/// Moves the pointer to `x`, `y`.
fn point(app: &mut Tern, x: f32, y: f32) {
	Doc::ui(app).handle_input(InputEvent::PointerMove {
		x,
		y,
		pointer: Pointer::MOUSE,
		mods: Modifiers::default(),
	});
}

/// A daemon in this process. Dropped, it stops, before the test's folder goes.
struct Daemon {
	socket: PathBuf,
	thread: Option<thread::JoinHandle<std::io::Result<()>>>,
}

impl Daemon {
	fn start(socket: PathBuf) -> Self {
		let served = socket.clone();
		let thread = stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
			.spawn(move || serve(&served))
			.expect("daemon thread");
		Self { socket, thread: Some(thread) }
	}
}

impl Drop for Daemon {
	fn drop(&mut self) {
		let stopped = Client::connect_to(&self.socket)
			.is_ok_and(|(client, _)| client.stop(&self.socket, Duration::from_secs(20)));
		if !thread::panicking() {
			assert!(stopped, "the daemon stops");
		}
		if stopped && let Some(daemon) = self.thread.take() {
			let served = daemon.join();
			if !thread::panicking() {
				served.expect("no panic").expect("it served");
			}
		}
	}
}

/// A window on a daemon that restored one file's unsaved text.
struct Window {
	/// First: it stops while the window is there.
	daemon:   Daemon,
	app:      Tern,
	now:      f64,
	root:     PathBuf,
	/// The file, and what was typed into it before the restart.
	path:     PathBuf,
	journals: PathBuf,
	/// The files opened to wait for the hub ([`Self::settle`]).
	settled:  usize,
	_dir:     tempfile::TempDir,
}

/// Keeps the user's settings, caches and state out of the test: all of
/// Tern's folders are in `home`.
fn isolate(home: &Path) {
	for (key, folder) in [
		("HOME", ""),
		("XDG_CONFIG_HOME", "config"),
		("XDG_CACHE_HOME", "cache"),
		("XDG_STATE_HOME", "state"),
		("XDG_DATA_HOME", "data"),
		(CONFIG_DIR_ENV, "config/tern"),
	] {
		// SAFETY: nextest runs each test in a process of its own, and the
		// threads of its one [`Window`] start after this.
		unsafe { std::env::set_var(key, home.join(folder)) };
	}
}

impl Window {
	/// File `name` holding `saved` on disk (`None`: not there yet), with
	/// `unsaved` typed over it before the restart. One per test.
	fn new(name: &str, saved: Option<&str>, unsaved: &str) -> Self {
		let dir = tempfile::tempdir().expect("a folder");
		let root = dir.path().canonicalize().expect("canonical");
		isolate(&root.join("home"));
		let socket = private_socket(&root);
		let journals = socket.with_added_extension("buffers");
		let tree = root.join("tree");
		std::fs::create_dir(&tree).expect("the tree");
		let path = tree.join(name);
		if let Some(saved) = saved {
			std::fs::write(&path, saved).expect("the file");
		}
		{
			let hub = Arc::new(Hub::start(Some(journals.clone())).expect("a hub"));
			let mut before = Files::new();
			before.in_process(LOCAL, &hub);
			let doc = before.open(&FileRef::local(&path), true);
			until("the file", || {
				before
					.poll()
					.any(|e| matches!(e, FileEvent::Loaded { .. }))
					.then_some(())
			});
			let len = saved.map_or(0, str::len);
			before.edit(doc, &ChangeSet::replace(len, 0..len, unsaved));
			// Stopping, the hub journals what is unsaved before its thread ends.
		}

		let daemon = Daemon::start(socket);
		let settings = Settings {
			shell: String::from("/bin/sh"),
			confirm_close: ConfirmClose::Never,
			..Settings::default()
		};
		let mut app = Tern::new(Session::new(settings, root.clone(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		let (client, welcome) = until("the daemon", || Client::connect_to(&daemon.socket).ok());
		app.session.attach(client, welcome);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.render();
		Self { daemon, app, now: 0.0, root, path, journals, settled: 0, _dir: dir }
	}

	/// Runs frames until `done` answers.
	fn play<T>(&mut self, what: &str, mut done: impl FnMut(&mut Tern) -> Option<T>) -> T {
		until(what, || {
			self.now += 16.0;
			let app = &mut self.app;
			Doc::tick(app, self.now);
			stencil_window::update(app, self.now);
			app.poll();
			file::poll(app);
			app.render();
			done(app)
		})
	}

	/// Opens a database block, started as `startup` says.
	fn database(&mut self, project: Option<PathBuf>, startup: Startup) -> u64 {
		let path = self.root.join("data.db");
		std::fs::write(&path, "").expect("an empty database");
		let target = Database::File { path, read_only: false };
		let session = &mut self.app.session;
		let id = session.new_sqlite(target, Start::Open, Where::Beside);
		let block = session
			.pane_mut(id)
			.and_then(|p| p.sqlite_mut())
			.expect("a database");
		block.project_file = project;
		block.startup = (startup != Startup::default()).then_some(startup);
		self.play("the database", |app| {
			let state = sqlite::state(app).to_string();
			state.contains(r#""phase":"open""#).then_some(())
		});
		id
	}

	/// Closes block `id`, which asks nothing.
	fn close(&mut self, id: u64) {
		guard::close(&mut self.app, Target::Pane(id));
		self.play("the block closing", |app| {
			assert_eq!(app.system.dialogs().count(), 0, "it asks nothing");
			app.session.pane(id).is_none().then_some(())
		});
	}

	/// Answers the one dialog that is open.
	fn answer(&mut self, result: DialogResult) {
		let [question] = self.app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("one question");
		};
		answer_dialog(&mut self.app, question, result);
	}

	/// Saves the focused notebook as `path`.
	fn save_notebook_as(&mut self, path: &Path) {
		assert!(notebook::menu_action(&mut self.app, "notebook.save_as"));
		self.answer(DialogResult::Save(Some(path.to_path_buf())));
	}

	/// Closes block `id` and answers Don't Save.
	fn discard(&mut self, id: u64) {
		assert_eq!(guard::close(&mut self.app, Target::Pane(id)), Closing::Asking);
		self.answer(DialogResult::Message { button: DONT_SAVE, checked: false });
		self.play("the block closing", |app| app.session.pane(id).is_none().then_some(()));
	}

	/// Waits until the hub did what the window asked so far: it answers a
	/// window in order.
	fn settle(&mut self) {
		self.settled += 1;
		let other = self.root.join(format!("other-{}.txt", self.settled));
		std::fs::write(&other, "other\n").expect("a file");
		let open = Open::new(FileRef::local(other), Where::Beside);
		let block = file::open(&mut self.app, open).expect("a file block");
		self
			.play("the other file", |app| (file::load(app, block) == Some(Load::Ready)).then_some(()));
	}

	/// What another window opening the file gets.
	fn left(&mut self) -> String {
		self.settle();
		read(&mut self.files().1, &self.path).1
	}

	/// The files of another window on the daemon.
	fn files(&self) -> (Client, Files) {
		let (client, _) = Client::connect_to(&self.daemon.socket).expect("another window");
		let mut files = Files::new();
		files.connect(LOCAL, &client);
		(client, files)
	}

	/// Saves the SQL tab of block `id` as `b.sql`, which it returns.
	fn save_sql_as(&mut self, id: u64) -> PathBuf {
		let to = self.root.join("b.sql");
		let save = sqlite::execute::Script::Save(to.to_string_lossy().into_owned());
		assert!(save.run(&mut self.app, id).is_ok());
		self.play("the tab's new place", |app| {
			let state = sqlite::state(app).to_string();
			state.contains(r#""title":"b.sql""#).then_some(())
		});
		to
	}

	/// The journals on disk.
	fn journals(&self) -> usize {
		std::fs::read_dir(&self.journals)
			.expect("the journals")
			.filter_map(Result::ok)
			.filter(|e| e.path().extension().is_some_and(|x| x == "journal"))
			.count()
	}
}

/// A notebook of one cell.
fn cell(source: &str) -> String {
	serde_json::json!({
		"cells": [{
			"cell_type": "markdown", "id": "one", "metadata": {}, "source": [source],
		}],
		"metadata": {}, "nbformat": 4, "nbformat_minor": 5,
	})
	.to_string()
}

fn open_notebook(window: &mut Window) -> u64 {
	let file = FileRef::local(&window.path);
	let id = notebook::open_file(&mut window.app, file, Where::Beside).expect("a notebook");
	window.play("the notebook", |app| {
		notebook::state(app)
			.to_string()
			.contains("typed")
			.then_some(())
	});
	id
}

fn open_sql(window: &mut Window) -> u64 {
	let id = window.database(None, Startup::default());
	let path = window.path.to_string_lossy().into_owned();
	let open = sqlite::execute::Script::Open(path);
	assert!(open.run(&mut window.app, id).is_ok());
	window.play("the SQL file", |app| {
		sqlite::state(app)
			.to_string()
			.contains("typed")
			.then_some(())
	});
	id
}

#[test]
fn a_hover_card_keeps_restored_unsaved_text() {
	let mut window = Window::new("a.txt", Some("saved\n"), "typed\nover\nsaved\n");
	files::set_open(&mut window.app, true);
	let tree = RootKey { host: LOCAL, path: window.root.join("tree") };
	filetree::pin(&mut window.app.session, Some(tree));
	window.play("the card with the unsaved text", |app| {
		let row = *app
			.ui
			.query_all(".ft-row[data-name='a.txt']")
			.ok()?
			.first()?;
		if app.ui.hovered_within(row).is_none() {
			// The pane still slides in, its rows with it.
			let at = app.ui.rect(row).raw().center();
			point(app, at.x, at.y);
		}
		quicklook::row_card(app)?;
		(quicklook::state(app)["lines"] == 4).then_some(())
	});
	point(&mut window.app, 640.0, 790.0);
	window.play("the card going", |app| quicklook::row_card(app).is_none().then_some(()));
	assert_eq!(window.left(), "typed\nover\nsaved\n", "nobody was asked about the text");
	assert_eq!(window.journals(), 1);
}

#[test]
fn a_notebook_keeps_restored_unsaved_text() {
	let unsaved = cell("typed");
	let mut window = Window::new("a.ipynb", Some(&cell("saved")), &unsaved);
	let id = open_notebook(&mut window);
	window.close(id);
	assert_eq!(window.left(), unsaved, "nobody was asked about the text");
	assert_eq!(window.journals(), 1);
}

#[test]
fn a_board_keeps_restored_unsaved_text() {
	let unsaved = "## To do\n\n- [ ] typed\n";
	let mut window = Window::new("a.md", Some("## To do\n\n- [ ] saved\n"), unsaved);
	let file = FileRef::local(&window.path);
	let id = board::open_path(&mut window.app, &file, Where::Beside).expect("a board");
	window.play("the board", |app| {
		board::state(app)
			.to_string()
			.contains("typed")
			.then_some(())
	});
	window.close(id);
	assert_eq!(window.left(), unsaved, "nobody was asked about the text");
	assert_eq!(window.journals(), 1);
}

#[test]
fn an_sql_tab_keeps_restored_unsaved_text() {
	let mut window = Window::new("a.sql", Some("select 1;\n"), "select 'typed';\n");
	let id = open_sql(&mut window);
	window.close(id);
	assert_eq!(window.left(), "select 'typed';\n", "nobody was asked about the text");
	assert_eq!(window.journals(), 1);
}

#[test]
fn running_an_sql_file_at_startup_keeps_its_restored_unsaved_text() {
	let unsaved = "create table typed (x);\n";
	let mut window = Window::new("a.sql", Some("select 1;\n"), unsaved);
	let sql = vec![window.path.clone()];
	window.database(None, Startup { sql, ..Startup::default() });
	window.play("the SQL run", |app| {
		sqlite::state(app)
			.to_string()
			.contains("typed")
			.then_some(())
	});
	assert_eq!(window.left(), unsaved, "nobody was asked about the text");
	assert_eq!(window.journals(), 1);
}

/// A database project of one SQL tab, `tab`.
fn project(tab: &str) -> String {
	format!(
		"<?xml version=\"1.0\" encoding=\"UTF-8\"?><sqlb_project><db \
		 path=\"../data.db\"/><tab_sql><sql name=\"{tab}\">select 1;</sql><current_tab \
		 id=\"0\"/></tab_sql></sqlb_project>"
	)
}

/// A window whose project file was `typed` before the restart.
fn project_window() -> Window {
	Window::new("a.sqbpro", Some(&project("saved")), &project("typed"))
}

fn open_project(window: &mut Window) {
	let path = window.path.clone();
	window.database(Some(path), Startup { project: true, ..Startup::default() });
	window.play("the project", |app| {
		sqlite::state(app)
			.to_string()
			.contains("typed")
			.then_some(())
	});
}

#[test]
fn a_database_project_read_in_passing_keeps_its_restored_unsaved_text() {
	let mut window = project_window();
	open_project(&mut window);
	assert_eq!(window.left(), project("typed"), "nobody was asked about the text");
	assert_eq!(window.journals(), 1);
}

/// What a failed save was to write does not stay as the file's unsaved text.
#[test]
fn a_failed_save_as_of_an_sql_tab_leaves_no_unsaved_text() {
	let mut window = Window::new("a.sql", Some("saved"), "typed");
	let id = window.database(None, Startup::default());
	sqlite::execute::insert_text(&mut window.app, id, "select 2;\n");
	std::fs::remove_dir_all(window.path.parent().expect("the tree")).expect("removed");
	let to = window.path.to_string_lossy().into_owned();
	assert!(
		sqlite::execute::Script::Save(to)
			.run(&mut window.app, id)
			.is_ok()
	);
	window.play("the failed save", |app| {
		let toasts = app.ui.query_all(".toast").expect("a selector");
		let mut texts = toasts.into_iter().map(|t| app.ui.text_content(t));
		texts.any(|t| t.contains("save the SQL file")).then_some(())
	});
	assert_eq!(window.left(), "");
	assert_eq!(window.journals(), 0);
}

#[test]
fn saving_restored_text_leaves_none_unsaved() {
	let mut window = Window::new("a.txt", Some("saved\n"), "typed\n");
	let open = Open::new(FileRef::local(&window.path), Where::Beside);
	let id = file::open(&mut window.app, open).expect("a file block");
	window.play("the text", |app| (file::text(app, id).as_deref() == Some("typed\n")).then_some(()));
	file::save(&mut window.app, id);
	let path = window.path.clone();
	window.play("the save", |app| {
		let written = std::fs::read_to_string(&path).expect("the file") == "typed\n";
		(written && !file::saving(app)).then_some(())
	});
	window.close(id);
	assert_eq!(window.left(), "typed\n");
	assert_eq!(window.journals(), 0);
}

#[test]
fn an_sql_file_saved_as_another_leaves_no_restored_text() {
	let mut window = Window::new("a.sql", Some("select 1;\n"), "select 'typed';\n");
	let id = open_sql(&mut window);
	let to = window.save_sql_as(id);
	assert_eq!(window.left(), "select 1;\n", "the text is in the other file");
	assert_eq!(read(&mut window.files().1, &to).1, "select 'typed';\n");
	assert_eq!(window.journals(), 0);
}

#[test]
fn a_notebook_saved_as_another_leaves_no_restored_text() {
	let saved = cell("saved");
	let mut window = Window::new("a.ipynb", Some(&saved), &cell("typed"));
	open_notebook(&mut window);
	let to = window.root.join("b.ipynb");
	window.save_notebook_as(&to);
	window.play("the notebook's new place", |app| {
		(notebook::state(app)[0]["path"].as_str() == to.to_str()).then_some(())
	});
	assert_eq!(window.left(), saved, "the text is in the other file");
	assert!(read(&mut window.files().1, &to).1.contains("typed"));
	assert_eq!(window.journals(), 0);
}

/// A new notebook first saved over a file with restored text, which changed on
/// disk since: the save asks, and the notebook goes to another file instead.
/// Its text does not stay behind as the first file's.
#[test]
fn a_new_notebook_saved_elsewhere_leaves_no_unsaved_text() {
	use notebook::world::{Script, Text};

	let mut window = Window::new("a.ipynb", Some(&cell("saved")), &cell("typed"));
	let changed = cell("changed on disk");
	std::fs::write(&window.path, &changed).expect("the file");
	notebook::new_notebook(&mut window.app);
	window
		.play("the new notebook", |app| (notebook::state(app)[0]["phase"] == "ready").then_some(()));
	for script in [Script::Select(0), Script::Edit, Script::Type(Text(String::from("new")))] {
		assert!(script.run(&mut window.app).is_ok());
	}

	let first = window.path.clone();
	window.save_notebook_as(&first);
	window.play("the overwrite question", |app| app.system.dialogs().next());
	window.answer(DialogResult::Message { button: CANCEL, checked: false });
	let second = window.root.join("b.ipynb");
	window.save_notebook_as(&second);
	window.play("the notebook's new place", |app| {
		(notebook::state(app)[0]["path"].as_str() == second.to_str()).then_some(())
	});

	assert_eq!(window.left(), changed, "the file is as on disk");
	assert_eq!(window.journals(), 0);
}

#[test]
fn dont_save_in_a_notebook_discards_restored_text() {
	use notebook::world::{Script, Text};

	let saved = cell("saved");
	let mut window = Window::new("a.ipynb", Some(&saved), &cell("typed"));
	let id = open_notebook(&mut window);
	for script in [Script::Select(0), Script::Edit, Script::Type(Text(String::from("more")))] {
		assert!(script.run(&mut window.app).is_ok());
	}
	window.discard(id);
	assert_eq!(window.left(), saved, "the text does not come back");
	assert_eq!(window.journals(), 0);
}

#[test]
fn dont_save_in_an_sql_tab_discards_restored_text() {
	let mut window = Window::new("a.sql", Some("select 1;\n"), "select 'typed';\n");
	let id = open_sql(&mut window);
	sqlite::execute::insert_text(&mut window.app, id, "-- more\n");
	window.discard(id);
	assert_eq!(window.left(), "select 1;\n", "the text does not come back");
	assert_eq!(window.journals(), 0);
}

/// Another window previews the SQL file and closes it last.
#[test]
fn dont_save_in_an_sql_tab_discards_text_another_window_only_shows() {
	let mut window = Window::new("a.sql", Some("select 1;\n"), "select 'typed';\n");
	let id = open_sql(&mut window);
	let (_client, mut files) = window.files();
	let doc = load(&mut files, &window.path);
	sqlite::execute::insert_text(&mut window.app, id, "-- more\n");
	window.discard(id);
	window.settle();
	files.close(doc);
	// The hub heard of the close by the time it answers this.
	load(&mut files, &window.root.join("other-1.txt"));
	assert_eq!(window.left(), "select 1;\n", "the text does not come back");
	assert_eq!(window.journals(), 0);
}

/// Another window shows the SQL file and types in it before and after Don't
/// Save here: it keeps its text.
#[test]
fn dont_save_in_an_sql_tab_leaves_what_another_window_types() {
	let mut window = Window::new("a.sql", Some("select 1;\n"), "select 'typed';\n");
	let id = open_sql(&mut window);
	let (_client, mut files) = window.files();
	let doc = load(&mut files, &window.path);
	let type_there = |files: &mut Files, len: usize| {
		files.edit(doc, &ChangeSet::insert(len, 0, "-"));
		until("the change", || {
			files
				.poll()
				.any(|e| matches!(e, FileEvent::Edited { ack: true, .. }))
				.then_some(())
		});
	};
	type_there(&mut files, 16);
	sqlite::execute::insert_text(&mut window.app, id, "-- more\n");
	window.discard(id);
	window.settle();
	type_there(&mut files, 17);
	assert_eq!(window.left(), "--select 'typed';\n");
}

#[test]
fn dont_save_in_a_file_block_discards_a_file_not_on_disk() {
	let mut window = Window::new("a.txt", None, "typed\n");
	let file = FileRef::local(&window.path);
	let open = Open::new(file.clone(), Where::Beside);
	let id = file::open(&mut window.app, open).expect("a file block");
	let handle = file::open_document(&mut window.app, id, &file, true);
	window.play("the text", |app| (file::text(app, id).as_deref() == Some("typed\n")).then_some(()));
	file::replace_document(&mut window.app, handle, "typed\nmore\n");
	window.discard(id);
	assert_eq!(window.left(), "", "the text does not come back");
	assert_eq!(window.journals(), 0);
}

#[test]
fn a_file_without_unsaved_text_is_let_go() {
	let dir = tempfile::tempdir().expect("a folder");
	let path = dir.path().canonicalize().expect("canonical").join("a.txt");
	std::fs::write(&path, "one\n").expect("the file");
	let hub = Arc::new(Hub::start(Some(dir.path().join("buffers"))).expect("a hub"));
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let doc = files.open(&FileRef::local(&path), false);
	let wait = |files: &mut Files, done: fn(&FileEvent) -> bool| {
		until("the hub", || files.poll().any(|e| done(&e)).then_some(()));
	};
	wait(&mut files, |e| matches!(e, FileEvent::Loaded { .. }));
	files.edit(doc, &ChangeSet::insert(4, 0, "two\n"));
	files.save(doc, None, None);
	wait(&mut files, |e| matches!(e, FileEvent::Saved { clean: true, .. }));
	files.close(doc);
	// A buffer that stayed would go on from the version it was saved at.
	assert_eq!(read(&mut files, &path), (0, String::from("two\none\n")));
}
