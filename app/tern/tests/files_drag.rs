//! Dragging rows out of the Files pane and onto its folders, in a headless
//! window.

use std::path::{Path, PathBuf};

use stencil_harness::{Session, Viewport};
use tern::view::Tern;

/// The pane on `checks/`, `formulas/` and `to-sort/mech4502/sample.txt`, the
/// last two folders on one compact row.
struct Compact {
	session: Session<Tern>,
	tree:    PathBuf,
}

impl Compact {
	fn open(name: &str) -> Self {
		let args = vec![String::from("--dir"), std::env::temp_dir().to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 700.0, scale: 1.0 };
		session
			.open(name, std::env::temp_dir().join(format!("stencil-{name}")), viewport, false, "")
			.expect("tern boots");
		let tree = tern::session::scratch_dir().join(name);
		let _ = std::fs::remove_dir_all(&tree);
		for dir in ["checks", "formulas", "to-sort/mech4502"] {
			std::fs::create_dir_all(tree.join(dir)).expect("a folder");
		}
		std::fs::write(tree.join("to-sort/mech4502/sample.txt"), "text").expect("a file");
		let mut pane = Self { session, tree };
		let root = format!("files root {}", pane.tree.display());
		for line in ["ready", &root, "files wait", "files expand to-sort", "files wait"] {
			pane.run(line);
		}
		pane
	}

	/// Runs control line `line`; panics on an error.
	fn run(&mut self, line: &str) {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"));
	}

	/// Drags the compact row by its segment `k` onto `formulas`; returns what
	/// the drag carried, relative to the tree.
	fn drag(&mut self, k: usize) -> Vec<PathBuf> {
		self.run(&format!("hover \".ft-row .seg[data-seg='{k}']\""));
		self.run("down");
		self.run("hover \".ft-row[data-name='formulas']\"");
		let input = self.session.app().ui.input();
		let files = input.drag_out().expect("a drag").data.files.clone();
		let paths: Vec<String> = files
			.iter()
			.map(|p| format!("file {}", p.display()))
			.collect();
		self.run(&format!("drop \".ft-row[data-name='formulas']\" {} move", paths.join(" ")));
		self.run("drag-end move");
		self.run("files wait");
		files
			.iter()
			.map(|p| {
				p.strip_prefix(&self.tree)
					.expect("in the tree")
					.to_path_buf()
			})
			.collect()
	}

	/// Whether `rel` is in the tree on disk.
	fn has(&self, rel: &str) -> bool {
		self.tree.join(rel).exists()
	}
}

#[test]
fn a_compact_rows_parent_segment_drags_the_parent() {
	let mut pane = Compact::open("files-drag-parent");
	assert_eq!(pane.drag(0), [Path::new("to-sort")]);
	assert!(pane.has("formulas/to-sort/mech4502/sample.txt"));
	assert!(!pane.has("to-sort"));
}

#[test]
fn a_compact_rows_last_segment_drags_the_last_folder() {
	let mut pane = Compact::open("files-drag-last");
	assert_eq!(pane.drag(1), [Path::new("to-sort/mech4502")]);
	assert!(pane.has("formulas/mech4502/sample.txt"));
	assert!(pane.has("to-sort"));
}

/// The pressed segment decides for its own row; the rest of the selection
/// comes along.
#[test]
fn a_parent_segment_in_a_selection_drags_the_parent_with_the_rest() {
	let mut pane = Compact::open("files-drag-selection");
	pane.run("files select checks to-sort/mech4502");
	assert_eq!(pane.drag(0), [Path::new("checks"), Path::new("to-sort")]);
	assert!(pane.has("formulas/checks"));
	assert!(pane.has("formulas/to-sort/mech4502/sample.txt"));
	assert!(!pane.has("to-sort"));
}
