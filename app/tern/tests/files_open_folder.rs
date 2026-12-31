//! The Files pane's Open folder… and where the next tab starts, in a headless
//! window.

use std::path::{Path, PathBuf};

use stencil_harness::{Session, Viewport};
use tern::{settings::TabDir, view::Tern};

/// A window with a terminal in `old`, beside a folder `new`.
struct Window {
	session: Session<Tern>,
	old:     PathBuf,
	new:     PathBuf,
	_dir:    tempfile::TempDir,
}

impl Window {
	fn open(name: &str) -> Self {
		let dir = tempfile::tempdir().expect("a folder");
		let base = dir.path().canonicalize().expect("its path");
		let (old, new) = (base.join("old"), base.join("new"));
		for folder in [&old, &new] {
			std::fs::create_dir(folder).expect("a folder");
			std::fs::write(folder.join("file.txt"), "text").expect("a file");
		}
		Self::start(name, dir, old, new)
	}

	/// The window over folders of `dir` that are already there.
	fn start(name: &str, dir: tempfile::TempDir, old: PathBuf, new: PathBuf) -> Self {
		let args = vec![String::from("--dir"), old.to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 700.0, scale: 1.0 };
		session
			.open(name, dir.path().join("out"), viewport, false, "")
			.expect("tern boots");
		let mut window = Self { session, old, new, _dir: dir };
		window.run("ready");
		window
	}

	/// Runs control line `line`; panics on an error.
	fn run(&mut self, line: &str) {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"));
	}

	/// Answers the folder picker with `folder`.
	fn pick(&mut self, folder: &Path) {
		self.run(&format!("dialog open {}", quoted(folder)));
		self.run("files wait");
	}

	/// Picks `folder` through the palette's Files: Open folder….
	fn open_from_palette(&mut self, folder: &Path) {
		self.run("palette Files: Open folder");
		self.run("key Enter");
		self.pick(folder);
	}

	/// The folder the Files pane shows.
	fn root(&mut self) -> Option<PathBuf> {
		let files = &self.session.app().session.files;
		files.root().map(|r| r.key.path.clone())
	}

	/// Opens a tab and returns where it started.
	fn new_tab_dir(&mut self) -> PathBuf {
		self.run("tab new");
		let pane = self.session.app().session.focused().expect("a pane");
		pane.dir.path.clone()
	}
}

/// `path` as one word of a control line.
fn quoted(path: &Path) -> String {
	format!("\"{}\"", path.to_string_lossy().replace('\\', "\\\\"))
}

#[test]
fn the_open_folder_button_starts_an_empty_sessions_next_tab_there() {
	let mut window = Window::open("open-folder-button");
	window.run("tab close");
	window.run("files show");
	window.run("files wait");
	window.run("click \".ft-state button\"");
	let new = window.new.clone();
	window.pick(&new);
	assert_eq!(window.root(), Some(new.clone()));
	assert_eq!(window.new_tab_dir(), new);
}

#[test]
fn open_folder_replaces_the_tree_a_closed_tab_left() {
	let mut window = Window::open("open-folder-left-tree");
	window.run("files show");
	window.run("files wait");
	window.run("tab close");
	let (old, new) = (window.old.clone(), window.new.clone());
	assert_eq!(window.root(), Some(old));
	window.open_from_palette(&new);
	assert_eq!(window.root(), Some(new.clone()));
	assert_eq!(window.new_tab_dir(), new);
}

#[test]
fn open_folder_shows_a_hidden_folder_inside_the_tree_a_closed_tab_left() {
	let mut window = Window::open("open-folder-hidden");
	let old = window.old.clone();
	let hidden = old.join(".config");
	std::fs::create_dir(&hidden).expect("a folder");
	window.session.app().session.settings.file_tree.hidden = false;
	window.run("files show");
	window.run("files wait");
	window.run("tab close");
	assert_eq!(window.root(), Some(old));
	window.open_from_palette(&hidden);
	assert_eq!(window.root(), Some(hidden.clone()));
	assert_eq!(window.new_tab_dir(), hidden);
}

#[test]
fn files_exclusions_hide_names_and_subtrees_and_update_both_views_live() {
	let mut window = Window::open("files-exclusions");
	let files = [
		".github/workflow.yml",
		".agent/keep.txt",
		"AGENTS.md",
		"docs/AGENTS.md",
		"docs/generated/cache.txt",
		"docs/report.log",
		"docs/guide.md",
		"generated/keep.txt",
	];
	for rel in files {
		let path = window.old.join(rel);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, "text").unwrap();
	}
	let app = window.session.app();
	app.session.settings.file_tree.compact = false;
	app.session.settings.file_tree.hidden = true;
	window.run("files show");
	window.run("files wait");
	window.run("files expand .github .agent docs docs/generated generated");
	window.run("files wait");
	let visible = |window: &mut Window| {
		let root = window.session.app().session.files.root().unwrap();
		let (tree, flat, _) = root.shown();
		flat
			.rows()
			.iter()
			.map(|r| tree.rel(r.tail))
			.collect::<Vec<_>>()
	};
	let before = visible(&mut window);
	for rel in files {
		assert!(before.contains(&rel.as_bytes().to_vec()), "{rel} shows initially");
	}
	window.run("prefs files");
	window.run("prefs search exclude files");
	window.run("click \"input[aria-label='Exclude files']\"");
	window.run("type \"AGENTS.md, .agent/, *.log, docs/generated\"");
	window.run("wait 600");
	window.run("prefs close");
	let after = visible(&mut window);
	assert!(after.contains(&b".github/workflow.yml".to_vec()));
	assert!(after.contains(&b"docs/guide.md".to_vec()));
	assert!(after.contains(&b"generated/keep.txt".to_vec()));
	for rel in [
		".agent",
		".agent/keep.txt",
		"AGENTS.md",
		"docs/AGENTS.md",
		"docs/generated",
		"docs/generated/cache.txt",
		"docs/report.log",
	] {
		assert!(!after.contains(&rel.as_bytes().to_vec()), "{rel} is excluded");
		assert!(window.old.join(rel).exists(), "{rel} still exists");
	}
	window.run("files filter AGENTS.md");
	assert!(visible(&mut window).is_empty());
	let original = window
		.session
		.app()
		.session
		.settings
		.file_tree
		.exclude
		.clone();
	let update = |window: &mut Window, patterns: Vec<String>| {
		let app = window.session.app();
		app.session.settings.file_tree.exclude = patterns;
		app.render();
		window.run("files wait");
	};
	update(&mut window, vec![String::from("docs/AGENTS.md")]);
	assert_eq!(visible(&mut window), [b"AGENTS.md".to_vec()]);
	let count = |window: &mut Window| {
		let filter = window
			.session
			.app()
			.session
			.files
			.root()
			.unwrap()
			.filter
			.as_ref()
			.unwrap();
		assert!(filter.done);
		assert_eq!(filter.query, "AGENTS.md");
		filter.visible
	};
	assert_eq!(count(&mut window), 1);
	update(&mut window, Vec::new());
	let all = visible(&mut window);
	assert!(all.contains(&b"AGENTS.md".to_vec()));
	assert!(all.contains(&b"docs/AGENTS.md".to_vec()));
	assert_eq!(count(&mut window), 2);
	update(&mut window, original);
	assert!(visible(&mut window).is_empty());
	assert_eq!(count(&mut window), 0);
	window.run("files filter \"\"");
	window.run("size 390 844 3");
	window.run("phone");
	window.run("files page docs");
	window.run("files wait");
	let phone_rows =
		|window: &mut Window| tern::view::files::phone::state(window.session.app())["rows"].clone();
	assert_eq!(phone_rows(&mut window), serde_json::json!(["guide.md"]));
	let app = window.session.app();
	app.session.settings.file_tree.exclude.clear();
	app.render();
	window.run("files wait");
	assert_eq!(
		phone_rows(&mut window),
		serde_json::json!(["generated", "AGENTS.md", "guide.md", "report.log"])
	);
	assert_eq!(visible(&mut window), before);
}

#[test]
fn an_empty_session_starts_in_a_picked_omp_worktree_but_not_in_an_inherited_one() {
	let dir = tempfile::tempdir().expect("a folder");
	let base = dir.path().canonicalize().expect("its path");
	let (repo, worktrees) = (base.join("repo"), base.join("wt"));
	let tree = worktrees.join("task");
	for folder in [&repo, &worktrees] {
		std::fs::create_dir(folder).expect("a folder");
	}
	let git = |args: &[&str]| {
		let status = std::process::Command::new("git")
			.args(["-c", "user.name=t", "-c", "user.email=t@t"])
			.args(args)
			.current_dir(&repo)
			.status()
			.expect("git runs");
		assert!(status.success(), "git {args:?}");
	};
	git(&["init", "-q"]);
	git(&["commit", "-q", "--allow-empty", "-m", "init"]);
	git(&["worktree", "add", "-q", tree.to_str().expect("UTF-8")]);
	// SAFETY: nextest runs each test in a process of its own, and the window's
	// threads start after this.
	unsafe { std::env::set_var("OMP_WORKTREE_DIR", &worktrees) };

	let mut window = Window::start("open-folder-worktree", dir, tree.clone(), repo.clone());
	window.run("tab close");
	assert_eq!(window.new_tab_dir(), repo, "a closed terminal left it");
	window.run("tab close");
	window.open_from_palette(&tree);
	assert_eq!(window.root(), Some(tree.clone()));
	assert_eq!(window.new_tab_dir(), tree, "picked");
	window.run("tab close");
	assert_eq!(window.new_tab_dir(), repo, "the terminal opened there left it");
}

#[test]
fn the_start_folder_wins_over_a_folder_picked_in_an_empty_session() {
	let mut window = Window::open("open-folder-start-folder");
	let (old, new) = (window.old.clone(), window.new.clone());
	let settings = &mut window.session.app().session.settings;
	settings.new_tabs = TabDir::Home;
	settings.start_folder = old.to_string_lossy().into_owned();
	window.run("tab close");
	window.open_from_palette(&new);
	assert_eq!(window.root(), Some(new));
	assert_eq!(window.new_tab_dir(), old);
}

#[test]
fn a_folder_picked_in_a_remote_session_is_not_its_next_tabs() {
	let mut window = Window::open("open-folder-remote");
	let new = window.new.clone();
	let session = &mut window.session.app().session;
	session.settings.close_empty_sessions = false;
	let host = session.stage_host("me@example.com").expect("a host");
	session.new_space_on(host, None);
	// Shows the session, so that its tab is the one that closes.
	window.run("files show");
	window.run("tab close");
	window.open_from_palette(&new);
	assert_eq!(window.root(), Some(new));
	let session = &window.session.app().session;
	assert!(session.tab().is_none());
	assert_eq!(session.current_host(), host);
	// The host expands `~`; the pick names a folder of this machine.
	assert_eq!(window.new_tab_dir(), Path::new("~"));
}

#[test]
fn only_a_folder_opened_in_an_empty_session_moves_its_next_tab() {
	let mut window = Window::open("open-folder-with-a-tab");
	let (old, new) = (window.old.clone(), window.new.clone());
	window.run("tab close");
	window.open_from_palette(&new);
	// A file's tab: closing a terminal's would make its folder the next
	// tab's, whatever was picked.
	window.run(&format!("file open {} tab", quoted(&new.join("file.txt"))));
	window.open_from_palette(&old);
	assert_eq!(window.root(), Some(old));
	window.run("tab close");
	assert_eq!(window.new_tab_dir(), new);
}
