//! World commands for the Files pane (see `world`): the pane itself,
//! deterministic fixture trees, model operations by path relative to the
//! shown root, and changes on disk the watcher reports.

use std::{
	fmt, io,
	path::{Path, PathBuf},
	str::FromStr,
};

use stencil_files::{model::Load, proto::Prio};
use stencil_harness::{CommandError, Settle};
use stencil_window::grammar::{self, Arg, Grammar};

use super::{Tern, files};
use crate::{
	filetree::{self, RootKey},
	settings::FilesSide,
};

/// Settle after a command (ms).
const SETTLED_MS: f64 = 350.0;

/// A Files world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Files {
	/// Shows the Files pane.
	#[op("files show")]
	Show,
	/// Hides the Files pane.
	#[op("files hide")]
	Hide,
	/// Shows the Files pane when hidden, else hides it.
	#[op("files toggle")]
	Toggle,
	/// Focuses the Files pane.
	#[op("files focus")]
	Focus,
	/// Builds a fixture tree and moves the focused block there.
	///
	/// The root follows the block: `tern-files-<tree>` in the session's
	/// scratch directory (`~/tmp` headless). The command ends once the
	/// block's shell moved there and drew its prompt.
	#[op("files fixture {tree}")]
	Fixture(Tree),
	/// Builds a balanced tree of `entries` entries and moves the focused block
	/// there.
	///
	/// Folders of 32 entries, three levels of folders then files (perf).
	#[op("files fixture synth {entries}")]
	Synth(usize),
	/// Pins the pane's root to a directory.
	#[op("files root {path}")]
	Root(String),
	/// Unpins the root: it follows the focused block again.
	#[op("files follow")]
	Follow,
	/// Opens folders by path relative to the shown root.
	///
	/// A path not listed yet opens, with the folders down to it, as their
	/// listings land.
	#[op("files expand {paths...}")]
	Expand(Rels),
	/// Closes folders by path relative to the shown root.
	#[op("files collapse {paths...}")]
	Collapse(Rels),
	/// Selects rows by path relative to the shown root.
	///
	/// The first replaces the selection, the others join it.
	#[op("files select {paths...}")]
	Select(Rels),
	/// Moves the cursor to a row by path relative to the shown root.
	#[op("files cursor {path}")]
	Cursor(String),
	/// Types a query into the filter; an empty one clears it.
	#[op("files filter {query...}")]
	Filter(String),
	/// Creates an empty file (and its folders) under the shown root.
	#[op("files touch {path}")]
	Touch(String),
	/// Removes a file or folder under the shown root.
	#[op("files rm {path}")]
	Rm(String),
	/// Writes `n` files into `storm/` under the shown root at once.
	#[op("files storm {n}")]
	Storm(usize),
	/// Holds the hub's answers back (the pane shows its loading states).
	#[op("files hold")]
	Hold,
	/// Lets held answers flow again.
	#[op("files release")]
	Release,
	/// Polls instead of watching (the "Not live" state).
	#[op("files poll")]
	Poll,
	/// Watches the root again.
	#[op("files watch")]
	Watch,
	/// Sets the current tab's Files pane width in px.
	#[op("files width {px}")]
	Width(u16),
	/// Sets the side of the panes it stands on.
	#[op("files side {side}")]
	Side(FilesSide),
	/// Reveals a path relative to the shown root and focuses its row.
	#[op("files reveal {path}")]
	Reveal(String),
	/// Waits until no listing, status, filter or operation is on its way.
	#[op("files wait")]
	Wait,
	/// Opens the phone's Files page at the focused pane's folder.
	#[op("files page")]
	Page,
	/// Opens the phone's Files page at a path relative to the focused pane's
	/// directory (a file: its folder, its row marked).
	#[op("files page {path}")]
	PageAt(String),
	/// Merges `rows` synthetic rows into the shown root's model.
	///
	/// 100 folders of `rows / 100` files, every folder open (perf: no disk
	/// involved).
	#[op("files model {rows}")]
	Model(usize),
}

/// A fixture tree `files fixture` builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Tree {
	/// Mixed kinds, dotfiles, a symlink and a compact chain.
	#[op("small")]
	Small,
	/// A repository with modified, staged, untracked, conflicted and ignored
	/// files (pinned dates).
	#[op("git")]
	Git,
	/// 10 000 files in one folder.
	#[op("wide")]
	Wide,
	/// A compact chain over two nested folders (three folders on the path line).
	#[op("deep")]
	Deep,
	/// `small` with a folder without permission.
	#[op("denied")]
	Denied,
	/// Nothing.
	#[op("empty")]
	Empty,
}

/// Paths relative to the shown root: the rest of a line's words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rels(pub Vec<String>);

impl FromStr for Rels {
	type Err = String;

	fn from_str(line: &str) -> Result<Self, String> {
		let tokens = grammar::tokenize(line)?;
		Ok(Self(tokens.into_iter().map(|t| t.text).collect()))
	}
}

impl fmt::Display for Rels {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		for (i, rel) in self.0.iter().enumerate() {
			if i > 0 {
				f.write_str(" ")?;
			}
			grammar::word(f, rel)?;
		}
		Ok(())
	}
}

impl Arg for Rels {}

/// What [`rows`] does with each path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowOp {
	/// Opens the folder.
	Expand,
	/// Closes the folder.
	Collapse,
	/// Selects the row (the first alone, the others joining).
	Select,
	/// Moves the cursor to the row.
	Cursor,
}

impl Files {
	/// Runs the command.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let fail = |text: String| CommandError::Failed(text);
		match self {
			Self::Show | Self::Hide | Self::Toggle | Self::Focus => {
				match self {
					Self::Show => files::set_open(app, true),
					Self::Hide => files::set_open(app, false),
					Self::Toggle => {
						let open = files::is_open(app);
						files::set_open(app, !open);
					},
					_ => {
						app.render();
						files::focus(app);
					},
				}
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Fixture(tree) => {
				let name = tree.to_string();
				return enter(app, &name, fixture(&name, |dir| build(dir, *tree)));
			},
			Self::Synth(n) => {
				return enter(app, "synth", fixture("synth", |dir| synth(dir, (*n).max(1))));
			},
			Self::Root(path) => {
				files::set_open(app, true);
				filetree::pin(
					&mut app.session,
					Some(RootKey { host: crate::session::hosts::LOCAL, path: PathBuf::from(path) }),
				);
			},
			Self::Follow => filetree::pin(&mut app.session, None),
			Self::Expand(Rels(paths)) => return rows(app, RowOp::Expand, paths).map_err(fail),
			Self::Collapse(Rels(paths)) => return rows(app, RowOp::Collapse, paths).map_err(fail),
			Self::Select(Rels(paths)) => return rows(app, RowOp::Select, paths).map_err(fail),
			Self::Cursor(rel) => {
				return rows(app, RowOp::Cursor, std::slice::from_ref(rel)).map_err(fail);
			},
			Self::Filter(query) => {
				files::input::open_filter(app);
				let input = files::input_node(app);
				app.ui.set_input_value(input, query);
				filetree::set_filter(&mut app.session, query);
				app.render();
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Touch(rel) | Self::Rm(rel) => {
				let root = app
					.session
					.files
					.root()
					.map(|r| r.key.path.clone())
					.ok_or_else(|| fail(String::from("no root")))?;
				let path = root.join(rel);
				let done = if matches!(self, Self::Touch(_)) {
					if let Some(parent) = path.parent() {
						let _ = std::fs::create_dir_all(parent);
					}
					std::fs::write(&path, b"")
				} else if path.is_dir() {
					std::fs::remove_dir_all(&path)
				} else {
					std::fs::remove_file(&path)
				};
				done.map_err(|e| fail(format!("{}: {e}", path.display())))?;
				// What the watcher is to bring: a touched file with the
				// folders made for it, a removed path gone (and nothing
				// expected below it any more).
				let rel = rel.trim_matches('/').as_bytes().to_vec();
				let expect = &mut app.session.files.expect;
				expect.retain(|(path, _)| {
					!(path.starts_with(&rel) && path.get(rel.len()).is_none_or(|&c| c == b'/'))
				});
				if matches!(self, Self::Touch(_)) {
					for (at, &c) in rel.iter().enumerate() {
						if c == b'/' {
							let dir = rel[..at].to_vec();
							expect.retain(|(path, _)| *path != dir);
							expect.push((dir, true));
						}
					}
					expect.push((rel, true));
				} else {
					expect.push((rel, false));
				}
				return Ok(Settle::Until { done: disk_shown, then: 600.0 });
			},
			Self::Storm(n) => {
				let root = app
					.session
					.files
					.root()
					.map(|r| r.key.path.clone())
					.ok_or_else(|| fail(String::from("no root")))?;
				let dir = root.join("storm");
				std::fs::create_dir_all(&dir).map_err(|e| fail(e.to_string()))?;
				for i in 0..*n {
					std::fs::write(dir.join(format!("f{i}")), b"").map_err(|e| fail(e.to_string()))?;
				}
				return Ok(Settle::Until { done: settled, then: 1000.0 });
			},
			Self::Hold => app.session.files.hold = true,
			Self::Release => {
				app.session.files.hold = false;
				super::files::poll(app);
			},
			Self::Poll | Self::Watch => {
				filetree::set_watching(&mut app.session, matches!(self, Self::Watch));
				app.render();
				return Ok(Settle::Until { done: live_known, then: SETTLED_MS });
			},
			Self::Width(px) => app.session.set_files_width(*px),
			Self::Side(side) => app.session.settings.file_tree.side = *side,
			Self::Reveal(rel) => {
				files::set_open(app, true);
				app.render();
				filetree::reveal(&mut app.session, rel.as_bytes().to_vec(), true);
				app.render();
				files::focus_rows(app);
				return Ok(Settle::Until { done: settled, then: SETTLED_MS });
			},
			Self::Wait => return Ok(Settle::Until { done: settled, then: SETTLED_MS }),
			Self::Page => {
				files::phone::open_here(app);
				return Ok(Settle::Until { done: page_settled, then: SETTLED_MS });
			},
			Self::PageAt(rel) => {
				let at = app
					.session
					.focused()
					.map(|p| (crate::session::hosts::host_of(p.id), p.dir.path.join(rel)))
					.ok_or_else(|| fail(String::from("no focused pane")))?;
				files::phone::open_at(app, at.0, &at.1);
				return Ok(Settle::Until { done: page_settled, then: SETTLED_MS });
			},
			Self::Model(n) => model(app, *n).map_err(fail)?,
		}
		app.render();
		Ok(Settle::Until { done: settled, then: SETTLED_MS })
	}
}

/// Whether the pane has nothing on its way (answers held count as
/// settled).
pub(super) fn settled(app: &Tern) -> bool {
	app.session.files.hold || !app.session.files.busy()
}

/// [`settled`], and the shown root's engine reported the watching `files
/// poll` or `files watch` asked for (the header's "Not live").
fn live_known(app: &Tern) -> bool {
	let files = &app.session.files;
	settled(app) && files.root().is_none_or(|root| root.live != files.polling)
}

/// [`settled`], and the tree shows what `files touch` and `files rm` did on
/// disk in every folder it has listed (the watcher reports it in real
/// time; an unlisted folder reads the disk when it opens).
fn disk_shown(app: &Tern) -> bool {
	let files = &app.session.files;
	settled(app)
		&& files.expect.iter().all(|(rel, there)| {
			files.root().is_none_or(|root| {
				let cut = rel.iter().rposition(|&c| c == b'/').unwrap_or(0);
				let listed = root
					.tree
					.resolve(&rel[..cut])
					.is_some_and(|dir| matches!(root.tree.load(dir), Load::Loaded | Load::Loading));
				!listed || root.tree.resolve(rel).is_some() == *there
			})
		})
}

/// Model operations by relative path; settles once the pane did.
fn rows(app: &mut Tern, op: RowOp, paths: &[String]) -> Result<Settle<Tern>, String> {
	app.render();
	let view = filetree::view_of(&app.session);
	let mut picked = Vec::new();
	for rel in paths {
		let root = app.session.files.root_mut().ok_or("no root")?;
		let Some(node) = root.tree.resolve(rel.as_bytes()) else {
			if op != RowOp::Expand {
				return Err(format!("{rel} is not listed"));
			}
			// Not listed yet (its parent is on its way): it and the folders
			// down to it open as their listings land; the nearest listed
			// ancestor opens and lists now.
			let mut at = rel.as_bytes();
			loop {
				root.restore.insert(at.to_vec());
				at = stencil_files::status::parent(at);
				if at.is_empty() {
					break;
				}
				if let Some(n) = root.tree.resolve(at) {
					root.tree.set_open(n, true);
					if let Some(i) = root.flat.find(&root.tree, n)
						&& root.tree.load(n) == Load::Loaded
					{
						root.flat.expand(&root.tree, view, i);
						root.follow_splices();
					} else {
						app.session.files.list(n, Prio::Visible);
					}
					break;
				}
			}
			continue;
		};
		match op {
			RowOp::Expand | RowOp::Collapse => {
				let open = op == RowOp::Expand;
				root.tree.set_open(node, open);
				match (open, root.flat.find(&root.tree, node)) {
					(true, Some(i)) if root.tree.load(node) == Load::Loaded => {
						root.flat.expand(&root.tree, view, i);
					},
					(false, Some(i)) => {
						root.flat.collapse(i);
					},
					(true, _) => {
						root.follow_splices();
						app.session.files.list(node, Prio::Visible);
						continue;
					},
					_ => {},
				}
				root.follow_splices();
			},
			RowOp::Select | RowOp::Cursor => {
				let i = root
					.flat
					.find(&root.tree, node)
					.ok_or_else(|| format!("{rel} is not shown"))?;
				picked.push(i);
			},
		}
	}
	app.session.files.generation += 1;
	if !picked.is_empty() {
		let root = app.session.files.root_mut().ok_or("no root")?;
		let (_, flat, sel) = root.shown_mut();
		for (k, &i) in picked.iter().enumerate() {
			let Some(row) = flat.get(i) else { continue };
			if k == 0 || op == RowOp::Cursor {
				sel.select_only(row.tail);
			} else {
				sel.toggle(row.tail);
			}
		}
		app.render();
		files::focus_rows(app);
	}
	app.render();
	Ok(Settle::Until { done: settled, then: SETTLED_MS })
}

/// Merges `n` synthetic rows into the shown root: 100 folders of
/// `n / 100` files, every folder open.
fn model(app: &mut Tern, n: usize) -> Result<(), String> {
	use stencil_files::listing::{Flags, Kind, Listing};
	let view = filetree::view_of(&app.session);
	let root = app.session.files.root_mut().ok_or("no root")?;
	let folders = 100.min(n.max(1));
	let per = n / folders;
	let mut top = Listing::with_capacity(folders);
	for f in 0..folders {
		top.push(format!("dir{f:03}").as_bytes(), Kind::Dir, Flags(0));
	}
	top.sort();
	let at = root.tree.root();
	root.tree.merge(at, &top);
	let dirs: Vec<_> = root.tree.kids(at).to_vec();
	for (f, dir) in dirs.into_iter().enumerate() {
		let mut files = Listing::with_capacity(per);
		for i in 0..per {
			let kind = if i.is_multiple_of(7) { "md" } else { "rs" };
			files.push(format!("file{f:03}_{i:06}.{kind}").as_bytes(), Kind::File, Flags(0));
		}
		files.sort();
		root.tree.merge(dir, &files);
		root.tree.set_open(dir, true);
	}
	root.rebuild(view);
	root.sel.clear();
	app.session.files.generation += 1;
	app.render();
	Ok(())
}

/// [`settled`], and the repository the phone's page follows read.
fn page_settled(app: &Tern) -> bool {
	settled(app) && super::git::focused_settled(app)
}

/// Moves the focused block to fixture root `dir` (built as `name`) and
/// shows the pane.
fn enter(
	app: &mut Tern,
	name: &str,
	dir: io::Result<PathBuf>,
) -> Result<Settle<Tern>, CommandError> {
	let fail = CommandError::Failed;
	let dir = dir.map_err(|e| fail(format!("fixture {name}: {e}")))?;
	let id = app
		.session
		.focus_id()
		.ok_or_else(|| fail(String::from("no focused block")))?;
	if let Some(pane) = app.session.pane_mut(id) {
		pane.dir.path.clone_from(&dir);
	}
	app.session.files.expect.clear();
	files::set_open(app, true);
	app.render();
	// `cd` goes in once the next frame fitted the grid to the width the pane
	// leaves it (a frame's callbacks run before its layout: the second
	// frame's see it), the shell told of it first: told while it runs `cd`,
	// a shell draws its next prompt for the old width; told at that prompt,
	// it redraws it whenever it gets to, perhaps after the shot.
	//
	// The pane's own root owns the two frames: a pane not mounted (its root
	// gone) has no grid to fit, so the `cd` is refused rather than typed.
	if let Some(owner) = app.stage.pane_root(id) {
		app.ui.after_for(owner, 0.0, move |doc| {
			doc.after_for(owner, 0.0, move |doc| {
				super::defer(doc, move |app| type_cd(app, id, &dir));
			});
		});
	}
	Ok(Settle::Until { done: entered, then: SETTLED_MS })
}

/// Tells pane `id`'s shell the size its grid holds now (the grid tells a
/// shell at its prompt only once a size has held) and types `cd` to `dir`
/// there.
fn type_cd(app: &mut Tern, id: u64, dir: &Path) {
	let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) else {
		return;
	};
	if term.size_untold() {
		let (cols, rows) = (term.screen().cols(), term.screen().rows());
		term.resize(cols, rows);
	}
	// `~/tmp/…` in a headless session: the same in every one.
	let shown = crate::session::display_path(dir);
	term.write(format!("cd {}\r", crate::browse::shell_quote(&shown)).as_bytes());
}

/// Whether the focused shell followed its block into the fixture (it
/// reported the block's directory, OSC 7) and drew its prompt there, and
/// the pane settled.
fn entered(app: &Tern) -> bool {
	settled(app)
		&& app.session.focused().is_none_or(|pane| {
			!pane.alive()
				|| pane.term.as_ref().is_none_or(|term| {
					let screen = term.screen();
					screen.cwd() == Some(pane.dir.path.as_path()) && screen.shell_prompt_ready()
				})
		})
}

/// Makes fixture root `tern-files-<name>` in the session's scratch
/// directory ([`crate::session::scratch_dir`]: its own, so sessions
/// running at once never share one, and the same path in every run),
/// emptied and filled by `fill`; returns it.
fn fixture(name: &str, fill: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
	let dir = crate::session::scratch_dir().join(format!("tern-files-{name}"));
	if dir.exists() {
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let _ =
				std::fs::set_permissions(dir.join("locked"), std::fs::Permissions::from_mode(0o755));
		}
		std::fs::remove_dir_all(&dir)?;
	}
	std::fs::create_dir_all(&dir)?;
	fill(&dir)?;
	Ok(dir)
}

/// Fills `dir` with `tree`.
fn build(dir: &Path, tree: Tree) -> io::Result<()> {
	let write = |rel: &str, text: &str| -> io::Result<()> {
		let path = dir.join(rel);
		if let Some(parent) = path.parent() {
			std::fs::create_dir_all(parent)?;
		}
		std::fs::write(path, text)
	};
	match tree {
		Tree::Small | Tree::Denied => {
			for rel in [
				"crates/tern/src/main.rs",
				"crates/tern/src/view/files.rs",
				"crates/tern/src/view/keys.rs",
				"crates/tern/Cargo.toml",
				"docs/guide.md",
				"docs/images/hero.png",
				"scripts/build.sh",
				"README.md",
				"Cargo.lock",
				"package.json",
				"Dockerfile",
				"justfile",
				".env",
				".gitignore",
				"notes.txt",
				"file2.txt",
				"file10.txt",
				"archive.tar.gz",
			] {
				write(rel, "")?;
			}
			#[cfg(unix)]
			std::os::unix::fs::symlink(dir.join("docs"), dir.join("docs-link"))?;
			if tree == Tree::Denied {
				write("locked/secret.txt", "")?;
				#[cfg(unix)]
				{
					use std::os::unix::fs::PermissionsExt as _;
					std::fs::set_permissions(
						dir.join("locked"),
						std::fs::Permissions::from_mode(0o000),
					)?;
				}
			}
		},
		Tree::Git => {
			let git = |args: &[&str]| -> io::Result<()> {
				let out = std::process::Command::new("git")
					.current_dir(dir)
					.args(args)
					.env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
					.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
					.env("GIT_AUTHOR_NAME", "Tern")
					.env("GIT_AUTHOR_EMAIL", "tern@example.com")
					.env("GIT_COMMITTER_NAME", "Tern")
					.env("GIT_COMMITTER_EMAIL", "tern@example.com")
					.output()?;
				out.status
					.success()
					.ok_or_else(|| io::Error::other(String::from_utf8_lossy_owned(out.stderr)))
			};
			git(&["init", "-q", "-b", "main"])?;
			for rel in ["src/lib.rs", "src/view/mod.rs", "README.md", "Cargo.toml", "both.txt"] {
				write(rel, "one\n")?;
			}
			// Long enough that its one change (row 15's body, line 58) sits
			// below the first screen: what opens on the first change shows.
			let rows = |changed: bool| {
				use std::fmt::Write as _;
				(1..=24).fold(String::new(), |mut rows, i| {
					let body = if changed && i == 15 {
						format!("\tlet y = x * {i};\n\ty + 1")
					} else {
						format!("\tx + {i}")
					};
					write!(rows, "pub fn row_{i:02}(x: u32) -> u32 {{\n{body}\n}}\n\n")
						.expect("writing to a String cannot fail");
					rows
				})
			};
			write("src/view/rows.rs", &rows(false))?;
			write(".gitignore", "target/\n*.log\n")?;
			git(&["add", "-A"])?;
			git(&["commit", "-q", "-m", "one"])?;
			git(&["checkout", "-q", "-b", "side"])?;
			write("both.txt", "side\n")?;
			git(&["commit", "-q", "-am", "side"])?;
			git(&["checkout", "-q", "main"])?;
			write("both.txt", "main\n")?;
			git(&["commit", "-q", "-am", "main"])?;
			let _ = git(&["merge", "-q", "side"]);
			write("src/lib.rs", "two\n")?;
			write("src/view/rows.rs", &rows(true))?;
			write("src/new.rs", "new\n")?;
			git(&["add", "src/new.rs"])?;
			write("notes/todo.md", "?\n")?;
			write("target/debug/tern", "")?;
			write("build.log", "")?;
		},
		Tree::Empty => {},
		Tree::Deep => {
			for i in 0..40 {
				write(&format!("vendor/merman-render/src/block/block{i:02}.rs"), "")?;
			}
			for rel in [
				"mermaid_style.rs",
				"mindmap.rs",
				"model.rs",
				"packet.rs",
				"pie.rs",
				"radar.rs",
				"lib.rs",
			] {
				write(&format!("vendor/merman-render/src/{rel}"), "")?;
			}
			write("vendor/merman-render/Cargo.toml", "")?;
			write("README.md", "")?;
		},
		Tree::Wide => {
			for i in 0..10_000 {
				write(&format!("wide/file{i:05}.rs"), "")?;
			}
			write("README.md", "")?;
		},
	}
	Ok(())
}

/// An `n`-entry balanced tree: folders of 32 entries, 3 levels of folders
/// then files.
fn synth(dir: &Path, n: usize) -> io::Result<()> {
	let per = 32;
	let mut made = 0;
	'out: for a in 0..per {
		for b in 0..per {
			let folder = dir.join(format!("d{a:02}/e{b:02}"));
			std::fs::create_dir_all(&folder)?;
			for c in 0..per * 16 {
				if made >= n {
					break 'out;
				}
				std::fs::write(folder.join(format!("f{c:04}.rs")), b"")?;
				made += 1;
			}
		}
	}
	Ok(())
}

impl Tern {
	/// The Files pane's state for `state`.
	pub fn files_state(&self) -> serde_json::Value {
		let files = &self.session.files;
		let Some(root) = files.root() else {
			return serde_json::json!({ "shown": files::shows(self), "root": null });
		};
		let (tree, flat, sel) = root.shown();
		let rel = |key: &stencil_files::model::NodeIx| String::from_utf8_lossy_owned(tree.rel(*key));
		let (nodes, names, kids) = root.tree.bytes();
		serde_json::json!({
			"shown": files::shows(self),
			"focused": files::has_focus(self),
			"width": files::width(self),
			"root": root.key.path.display().to_string(),
			"host": root.key.host,
			"pinned": self.session.tab().is_some_and(|t| files.pins.contains_key(&t.id)),
			"repo": root.repo.as_ref().map(|p| p.display().to_string()),
			"error": root.error,
			"rows": flat.len(),
			"loaded": root.tree.len(),
			"visible": flat.rows().iter().take(200).map(|r| {
				let mut s = "  ".repeat(r.depth as usize);
				s.push_str(&String::from_utf8_lossy(&tree.rel(r.tail)));
				s
			}).collect::<Vec<_>>(),
			"cursor": sel.cursor().map(rel),
			"selected": flat.rows().iter().filter(|r| sel.contains(&r.tail))
				.take(64).map(|r| rel(&r.tail)).collect::<Vec<_>>(),
			"filter": root.filter.as_ref().map(|f| serde_json::json!({
				"query": f.query, "matches": f.visible, "indexed": f.indexed, "done": f.done, "ms": f.ms,
				"applyMs": self.tree.apply_ms,
			})),
			"status": { "runs": root.status.0, "lastMs": root.status.1 },
			"pending": files.busy(),
			"live": root.live,
			"rows": files::items(self).map(|items| {
				let body = files::body(self);
				let v = stencil_kit::rows::visible(&self.ui, items, body);
				let m = self.ui.mounted_items(items);
				serde_json::json!({
					"visible": [v.start, v.end],
					"mounted": [m.start, m.end],
					"scroll": self.ui.node(body).scroll[1],
				})
			}),
			"mem": { "nodes": nodes, "names": names, "kids": kids, "status": root.tree.statuses().bytes() },
			"undo": { "depth": files.undo.len(), "redo": files.redo.len() },
			"events": files.counts.0,
			"relists": files.counts.1,
			"firstRowsMs": root.first_rows,
			"lastListMs": root.last_list,
		})
	}
}
