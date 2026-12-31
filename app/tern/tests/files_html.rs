//! HTML files in the Files pane: a look shows the page, which stays, steps on
//! and switches to its source like any other file's, in a headless window.

use std::{
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use stencil_harness::{Session, Viewport};
use tern::view::Tern;

/// A window with the Files pane on a folder holding `a.txt`, `b.html`,
/// `c.txt` and `d.html`.
struct Window {
	session: Session<Tern>,
	base:    PathBuf,
	_dir:    tempfile::TempDir,
}

/// What a block shows.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
	/// A file's text.
	Text(String),
	/// An HTML file's page.
	Page(String),
}

fn text(name: &str) -> Shown {
	Shown::Text(name.to_owned())
}

fn page(name: &str) -> Shown {
	Shown::Page(name.to_owned())
}

impl Window {
	fn open(name: &str) -> Self {
		let dir = tempfile::tempdir().expect("a folder");
		let base = dir.path().canonicalize().expect("its path").join("site");
		std::fs::create_dir(&base).expect("a folder");
		for (name, text) in [
			("a.txt", "a\n"),
			("b.html", "<!doctype html>\n<h1>hi</h1>\n"),
			("c.txt", "c\n"),
			("d.html", "<!doctype html>\n<h1>d</h1>\n"),
		] {
			std::fs::write(base.join(name), text).expect("a file");
		}
		let args = vec![String::from("--dir"), base.to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 700.0, scale: 1.0 };
		session
			.open(name, dir.path().join("out"), viewport, false, "")
			.expect("tern boots");
		let mut window = Self { session, base, _dir: dir };
		for line in ["ready", "files show", "files wait"] {
			window.run(line);
		}
		window
	}

	/// Runs control line `line`; panics on an error.
	fn run(&mut self, line: &str) {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"));
	}

	/// Runs `line`, then frames until the glimpse shows `want`.
	fn look(&mut self, line: &str, want: Option<&Shown>) {
		self.run(line);
		self.until(line, |w| w.glimpse().map(|(_, shown)| shown).as_ref() == want);
	}

	/// Runs `line`, then frames until block `id` shows `want`.
	fn swap(&mut self, line: &str, id: u64, want: Option<&Shown>) {
		self.run(line);
		self.until(line, |w| w.shown(id).as_ref() == want);
	}

	/// Runs frames until `done`: a page shows once its file's hub answered.
	fn until(&mut self, after: &str, done: impl Fn(&mut Self) -> bool) {
		let deadline = Instant::now() + Duration::from_secs(10);
		while !done(self) {
			let glimpse = self.glimpse();
			assert!(Instant::now() < deadline, "after `{after}` the glimpse shows {glimpse:?}");
			self.run("wait 20");
		}
		self.run("wait 300");
	}

	fn row(name: &str) -> String {
		format!("\".ft-row[data-name='{name}']\"")
	}

	/// What block `id` shows.
	fn shown(&mut self, id: u64) -> Option<Shown> {
		let base = self.base.clone();
		let name = |path: &Path| path.strip_prefix(&base).ok()?.to_str().map(str::to_owned);
		let session = &self.session.app().session;
		if let Some(file) = session.page_file(id) {
			return name(&file.path).map(Shown::Page);
		}
		name(&session.pane(id)?.file()?.file.path).map(Shown::Text)
	}

	/// The glimpse and what it shows.
	fn glimpse(&mut self) -> Option<(u64, Shown)> {
		let id = self.session.app().session.glimpse()?.pane;
		Some((id, self.shown(id)?))
	}
}

/// ↑ ↓ step through a page as through any file, in one card; Space on its
/// file closes it, as Esc does.
#[test]
fn the_keys_step_onto_a_page_and_past_it() {
	let mut w = Window::open("html-keys");
	w.look(&format!("click {}", Window::row("a.txt")), Some(&text("a.txt")));
	let card = w.glimpse().map(|(id, _)| id);
	for (key, want) in [
		("ArrowDown", page("b.html")),
		("ArrowDown", text("c.txt")),
		("ArrowUp", page("b.html")),
		("ArrowUp", text("a.txt")),
		("ArrowDown", page("b.html")),
	] {
		w.look(&format!("key {key}"), Some(&want));
		assert_eq!(w.glimpse().map(|(id, _)| id), card, "{key}");
	}
	for (key, want) in [("Space", None), ("Space", Some(page("b.html"))), ("Escape", None)] {
		w.look(&format!("key {key}"), want.as_ref());
	}
}

/// A click shows the page, a double click keeps it as a block (#731), and the
/// toolbar's Source and Rendered swap the two in place, in the glimpse and in
/// the block; a web page offers no Source.
#[test]
fn a_click_shows_the_page_and_its_toolbar_the_source() {
	let mut w = Window::open("html-toolbar");
	let row = Window::row("b.html");
	let source = |pane: &str| format!("click \".tn-pane.{pane} .kit-web-view [data-m='text']\"");
	let rendered = |pane: &str| format!("click \".tn-pane.{pane} .ed-modes [data-m='rendered']\"");
	let (html, code) = (page("b.html"), text("b.html"));

	w.look(&format!("click {row}"), Some(&html));
	let card = w.glimpse().map(|(id, _)| id);
	w.look(&source("glimpse"), Some(&code));
	w.run("file wait");
	w.look(&rendered("glimpse"), Some(&html));
	assert_eq!(w.glimpse().map(|(id, _)| id), card);

	w.look("key Escape", None);
	w.look(&format!("dblclick {row}"), None);
	let block = w.session.app().session.focus_id().expect("the block");
	w.until("dblclick", |w| w.shown(block).as_ref() == Some(&html));
	w.swap(&source("on"), block, Some(&code));
	w.run("file wait");
	w.swap(&rendered("on"), block, Some(&html));

	let web = "webview \".tn-pane.on .kit-web-page\" url \"https://example.com/b.html\"";
	w.swap(web, block, None);
	let (clicked, _) = w.session.control(&source("on"));
	assert!(clicked.is_err(), "no Source on a web page");
}

/// ⌘E in the Files pane acts on the page or text the glimpse shows, whatever
/// block the glimpse floats over; that block stays as it is. With no glimpse
/// it is the focused block's.
#[test]
fn the_source_chord_acts_on_the_glimpse_the_files_pane_opened() {
	let mut w = Window::open("html-chord");
	let row = Window::row("b.html");
	let (html, code) = (page("b.html"), text("b.html"));
	let c_row = Window::row("c.txt");

	// Over a terminal.
	w.look(&format!("click {row}"), Some(&html));
	w.look("key Meta+e", Some(&code));
	w.run("file wait");
	w.look("key Meta+e", Some(&html));
	w.look("key Escape", None);

	// Over an HTML file's source, which the chord would switch by itself.
	w.look(&format!("dblclick {row}"), None);
	let block = w.session.app().session.focus_id().expect("the block");
	w.until("dblclick", |w| w.shown(block).as_ref() == Some(&html));
	w.swap("key Meta+e", block, Some(&code));
	w.run("file wait");
	let d_row = Window::row("d.html");
	w.look(&format!("click {d_row}"), Some(&page("d.html")));
	w.look("key Meta+e", Some(&text("d.html")));
	assert_eq!(w.shown(block).as_ref(), Some(&code), "the block under it");
	w.look(&format!("click {c_row}"), Some(&text("c.txt")));
	w.run("key Meta+e");
	assert_eq!(w.shown(block).as_ref(), Some(&code), "nor for a file with no page");
}
