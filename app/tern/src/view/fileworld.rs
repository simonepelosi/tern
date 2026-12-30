//! World commands for file blocks (see `world`).
//!
//! Commands act on the focused file block, else the newest file block of
//! the current tab. Opening commands wait until the file loaded and
//! highlighted unless `nowait`; `file wait` and `file wait loaded` fail when
//! the tab has no file block.

use std::{
	fmt,
	io::Write,
	path::{Path, PathBuf},
	str::FromStr,
	time::Duration,
};

use serde_json::{Value, json};
use stencil_code::{CodeHandle, InlineAiStatus, MenuContext, Mode};
use stencil_editor::{FileHandle, FileView, HexHandle, ImageHandle, Load, Zoom};
use stencil_harness::{Awaiting, CommandError, Settle};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_textbuf::{Selection, Selections};
use stencil_window::grammar::{Arg, Grammar};

use super::{
	Tern,
	file::{self, FileRef, Open, Where},
	fixture::Fixture,
};
use crate::{session::Pane, settings::AutoSave};

/// Settle after a command (ms).
const SETTLED_MS: f64 = 350.0;
/// Where the committed fixtures live, under the crate.
pub(super) const FIXTURES: &str = "goldens/fixtures/files";
/// Where the committed fixtures of every kind live, under the crate.
const ALL_FIXTURES: &str = "goldens/fixtures";
/// When the copies of committed fixtures say they were modified (2026-01-01
/// 00:00 UTC), however long ago the checkout wrote the originals.
const FIXTURE_MTIME: Duration = Duration::from_hours(490_896);

/// A `file` world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum File {
	/// Opens a file, at a 1-based line and column when one is given.
	///
	/// A relative path names a committed fixture in `goldens/fixtures/files`
	/// when one has that name, else resolves like other fixtures. A file of
	/// the crate opens as its copy in the session's scratch directory
	/// (`~/tmp/fixtures/<path below goldens/fixtures>` headless, its folder
	/// copied whole): outside any repository, the same path in every run.
	#[op("file open {path} [{how}] [{at}] [nowait]")]
	Open {
		/// The file.
		path:   OpenPath,
		/// Where it opens; the default place without one.
		how:    Option<How>,
		/// 1-based line and column.
		at:     Option<Position>,
		/// Don't wait for the load.
		nowait: bool,
	},
	/// Opens a fresh copy of a committed fixture.
	///
	/// The copy lives in a fresh directory of the session's scratch directory
	/// (`~/tmp/tern-scratch/<name>` headless), so goldens that edit, save or
	/// change the file on disk never touch the committed fixture.
	#[op("file scratch {name} [{how}] [nowait]")]
	Scratch {
		/// The committed fixture.
		name:   Committed,
		/// Where it opens; the default place without one.
		how:    Option<How>,
		/// Don't wait for the load.
		nowait: bool,
	},
	/// Generates a fixture into the session's scratch directory and opens it.
	///
	/// Large ones are made once per session.
	#[op("file fixture {fixture} [{how}] [nowait]")]
	Fixture {
		/// What to generate.
		fixture: Generated,
		/// Where it opens; the default place without one.
		how:     Option<How>,
		/// Don't wait for the load.
		nowait:  bool,
	},
	/// Switches the block's view mode ([`file::mode`]).
	#[op("file mode {mode}")]
	Mode(ViewMode),
	/// Moves the caret to a 1-based line and column.
	#[op("file goto {at}")]
	Goto(Position),
	/// Moves the hex view to a byte offset, as its ⌃G does.
	#[op("file offset {byte}")]
	Offset(ByteOffset),
	/// Sets byte-offset selections in the code view.
	///
	/// `<a> <b>` pairs; the last is primary, `a == b` is a caret.
	#[op("file select {ranges...}")]
	Select(Ranges),
	/// Zooms the image view, anchored at viewport point (`x`, `y`) when given.
	#[op("file zoom {zoom} [{x} {y}]")]
	Zoom {
		/// The zoom.
		zoom: ZoomLevel,
		/// The anchor's x.
		x:    Option<i32>,
		/// The anchor's y.
		y:    Option<i32>,
	},
	/// Opens the find bar searching for a query.
	///
	/// The hex view's when the block shows hex; `file wait` then waits for
	/// its count.
	#[op("file find {query} [regex] [case]")]
	Find {
		/// The query.
		query: String,
		/// As a regular expression.
		regex: bool,
		/// Matching case.
		case:  bool,
	},
	/// Saves the block.
	#[op("file save")]
	Save,
	/// Overwrites the block's file on disk.
	///
	/// The watcher reloads it or raises a conflict.
	#[op("file disk {text}")]
	Disk(String),
	/// Replaces one 1-based line of the block's file on disk.
	///
	/// The rest of the file stays as the disk has it; the watcher reloads it
	/// or raises a conflict.
	#[op("file disk-line {line} {text}")]
	DiskLine {
		/// The 1-based line.
		line: usize,
		/// Its new text (without the line break).
		text: String,
	},
	/// Deletes the block's file on disk.
	#[op("file delete-on-disk")]
	DeleteOnDisk,
	/// Opens the block's `⋯` menu.
	#[op("file menu more")]
	Menu,
	/// Runs a `⋯` menu action (`wrap`, `view-hex`, …) as choosing it would.
	#[op("file choose {action}")]
	Choose(MenuAction),
	/// Acts on git change `n` (0-based) of the code view.
	///
	/// Reverting is one undoable edit; staging settles once the hub answered
	/// and the diff landed.
	#[op("file change {n} {act}")]
	Change(usize, ChangeAct),
	/// Opens Inline AI Edit on the focused code view's selection, as ⌘I does.
	#[op("file ai open")]
	AiOpen,
	/// Submits a prompt to the open Inline AI prompt without asking a model:
	/// `file ai chunk` streams the answer.
	#[op("file ai submit {prompt}")]
	AiSubmit(String),
	/// Streams a chunk of the Inline AI answer (`\n` breaks lines).
	#[op("file ai chunk {text}")]
	AiChunk(String),
	/// Ends the Inline AI answer.
	#[op("file ai done")]
	AiDone,
	/// Stops the Inline AI answer where it is, as its Stop button does.
	#[op("file ai stop")]
	AiStop,
	/// Fails the Inline AI answer with a message.
	#[op("file ai fail {message}")]
	AiFail(String),
	/// Waits until every file block of the tab (its glimpse included)
	/// loaded and highlighted, and its git changes are current.
	#[op("file wait")]
	Wait,
	/// Runs one frame once every file block of the tab loaded, highlighted
	/// or not.
	///
	/// A shot then shows what the capture's own wait for the viewport's
	/// highlighting brings.
	#[op("file wait loaded")]
	Loaded,
	/// Waits until no save runs and no auto-save delay is pending.
	///
	/// The hub answers on its own thread, in real time.
	#[op("file wait saved")]
	Saved,
	/// Waits until every file block of the tab shows its language server's
	/// semantic tokens over its highlighting (LSP on, a server offering
	/// them installed).
	///
	/// The server answers on its own process, in real time.
	#[op("file wait semantic")]
	Semantic,
	/// Waits until the open peek (a Files pane row's hover card included)
	/// loaded and highlighted its file.
	///
	/// The file is read in real time, after the card shows.
	#[op("file wait peek")]
	PeekLoaded,
	/// Holds every file load after its first chunk: `file open`, `file
	/// fixture` and `file wait` settle there, the block mid-load.
	///
	/// The progress is the same in every run, however fast the disk reads.
	#[op("file hold")]
	Hold,
	/// Lets held loads go on; settles once the blocks did.
	#[op("file release")]
	Release,
	/// Turns auto-save off (only ⌘S saves), as the preferences do.
	#[op("file autosave off")]
	AutoSaveOff,
	/// Auto-saves when the block loses focus, as the preferences do.
	#[op("file autosave focus")]
	AutoSaveFocus,
	/// Auto-saves this many ms after typing stops, as the preferences do.
	#[op("file autosave {ms}")]
	AutoSaveAfter(u32),
	/// Does what a force click on the code view's text at a 1-based line and
	/// column does.
	///
	/// The link or path under it peeks ([`super::quicklook`]); fails when no
	/// link or path is there. Settles once the peek's text loaded and
	/// highlighted.
	#[op("file peek {at}")]
	Peek(LineCol),
	/// Opens data files in their structured views, as the preferences do
	/// (Settings › Files & Editor › Open data files in structured views).
	#[op("file structured on")]
	StructuredOn,
	/// Opens data files as plain text, as the preferences do.
	#[op("file structured off")]
	StructuredOff,
	/// Feeds a workflow file's form synthetic runs instead of GitHub's: `json`
	/// inline (`{…}`) or a committed fixture's path holding it (see
	/// [`file::parse_runs`]).
	#[op("data workflow-runs {path} {json}")]
	WorkflowRuns {
		/// The workflow file, resolved as `file open` resolves it.
		path: OpenPath,
		/// The runs.
		json: String,
	},
}

/// What `file change` does with a git change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum ChangeAct {
	/// Shows its hover bar.
	#[op("hover")]
	Hover,
	/// Shows or hides its old lines inline.
	#[op("toggle")]
	Toggle,
	/// Reverts it.
	#[op("revert")]
	Revert,
	/// Stages it.
	#[op("stage")]
	Stage,
	/// Unfolds its hunk bar, as a finger's tap on its gutter bar does (a
	/// phone).
	#[op("bar")]
	Bar,
}

/// Where an opening command puts the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum How {
	/// A split beside the focused pane.
	#[op("split")]
	#[op("beside")]
	Split,
	/// A new tab.
	#[op("tab")]
	Tab,
	/// The tab's preview block.
	#[op("preview")]
	Preview,
	/// The tab's glimpse, over its blocks.
	#[op("glimpse")]
	Glimpse,
}

impl How {
	/// The session's placement for `how` ([`Where::Default`] for none).
	const fn place(how: Option<Self>) -> Where {
		match how {
			None => Where::Default,
			Some(Self::Split) => Where::Beside,
			Some(Self::Tab) => Where::Tab,
			Some(Self::Preview) => Where::Preview,
			Some(Self::Glimpse) => Where::Glimpse,
		}
	}
}

/// A fixture `file fixture` generates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Generated {
	/// 1 000 000 lines of Rust-ish code (~42 MB).
	#[op("large")]
	Large,
	/// One 5 MB minified JavaScript line.
	#[op("longline")]
	LongLine,
	/// A long Markdown document.
	#[op("mdlong")]
	MdLong,
	/// A 600 MiB log (read-only past the editable limit).
	#[op("huge")]
	Huge,
	/// A sparse 4 GiB binary, paged as hex: marked records every 256 MiB,
	/// taking no disk space beyond them.
	#[op("bin4g")]
	Bin4g,
	/// `sample.rs` in a repository with added, changed and deleted lines.
	#[op("git")]
	Git,
	/// `notes.md` in a repository with a changed paragraph and table row, a
	/// deleted list item and an added task.
	#[op("gitmd")]
	GitMd,
	/// A file under an `.editorconfig` asking for two-space indents.
	#[op("editorconfig")]
	EditorConfig,
	/// A file without write permission.
	#[op("readonly")]
	ReadOnly,
	/// A short silent WAV audio clip (native Audio mode).
	#[op("audio")]
	Audio,
	/// A short WMV file (External mode).
	#[op("external")]
	External,
	/// A `MessagePack` record (read-only Outline mode): strings, integers, a
	/// float, a boolean, nil, an array, a nested map and binary bytes.
	#[op("msgpack")]
	MsgPack,
	/// The `.gitignore` of a repository built to show its rules: a large
	/// ignored build folder, a tracked `.env` under an ignore rule, a
	/// re-include under an ignored folder, untracked files no rule ignores.
	#[op("gitignore")]
	GitIgnore,
	/// The `.gitattributes` of the same repository: line endings, an LFS
	/// pattern, an attribute misspelt, `eol` without `text`, large files
	/// outside LFS.
	#[op("gitattributes")]
	GitAttributes,
}

/// The view modes `file mode` switches to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum ViewMode {
	/// Markdown as an editorial document.
	#[op("rendered")]
	Rendered,
	/// Markdown or SVG source in the code view.
	#[op("source")]
	Source,
	/// Bytes in the hex view.
	#[op("hex")]
	Hex,
	/// The image view.
	#[op("image")]
	Image,
	/// The 3D model viewer.
	#[op("model")]
	Model,
	/// The code view.
	#[op("text")]
	Text,
	/// A CSV file's table, in a SQLite block in the file block's place.
	#[op("table")]
	Table,
	/// A PDF rendered natively on the GPU.
	#[op("pdf")]
	Pdf,
	/// An audio file in the native waveform player.
	#[op("audio")]
	Audio,
	/// A video file in the native GPU player.
	#[op("video")]
	Video,
	/// An archive's entry tree and extractor.
	#[op("archive")]
	Archive,
	/// A Mermaid or Graphviz DOT diagram rendered natively.
	#[op("diagram")]
	Diagram,
	/// A presentation deck shown slide by slide.
	#[op("slides")]
	Slides,
	/// A font file in the native font inspector.
	#[op("font")]
	Font,
	/// Structured data as an editable outline.
	#[op("outline")]
	Outline,
	/// A package manifest as a form.
	#[op("form")]
	Form,
	/// A lockfile's package explorer.
	#[op("packages")]
	Packages,
	/// An ignore or attributes file's rules.
	#[op("rules")]
	Rules,
}

impl ViewMode {
	/// The editor's mode.
	const fn mode(self) -> Mode {
		match self {
			Self::Rendered => Mode::Rendered,
			Self::Source => Mode::Source,
			Self::Hex => Mode::Hex,
			Self::Image => Mode::Image,
			Self::Model => Mode::Model,
			Self::Text => Mode::Text,
			Self::Table => Mode::Table,
			Self::Pdf => Mode::Pdf,
			Self::Audio => Mode::Audio,
			Self::Video => Mode::Video,
			Self::Archive => Mode::Archive,
			Self::Diagram => Mode::Diagram,
			Self::Slides => Mode::Slides,
			Self::Font => Mode::Font,
			Self::Outline => Mode::Outline,
			Self::Form => Mode::Form,
			Self::Packages => Mode::Packages,
			Self::Rules => Mode::Rules,
		}
	}
}

/// The file `file open` opens: absolute as is, else a committed fixture in
/// [`FIXTURES`] when one has that name, else a [`Fixture`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenPath(pub Fixture);

impl FromStr for OpenPath {
	type Err = String;

	fn from_str(spec: &str) -> Result<Self, String> {
		if !Path::new(spec).is_absolute()
			&& let Ok(root) = stencil_harness::fixture_root!()
		{
			let committed = root.join(FIXTURES).join(spec);
			if committed.exists() {
				return Ok(Self(Fixture::resolved(spec.to_owned(), committed)));
			}
		}
		spec.parse().map(Self)
	}
}

impl fmt::Display for OpenPath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

impl Arg for OpenPath {}

/// A committed fixture's file name (in [`FIXTURES`], no folders).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed(pub String);

impl FromStr for Committed {
	type Err = String;

	fn from_str(name: &str) -> Result<Self, String> {
		if name.is_empty() || name.contains('/') {
			return Err(String::from("expected a fixture's file name"));
		}
		Ok(Self(name.to_owned()))
	}
}

impl fmt::Display for Committed {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl Arg for Committed {}

/// A 1-based line and optional column: `<line>[:<col>]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
	/// The line.
	pub line: u32,
	/// The column.
	pub col:  Option<u32>,
}

impl FromStr for Position {
	type Err = String;

	fn from_str(word: &str) -> Result<Self, String> {
		let (line, col) = word
			.split_once(':')
			.map_or((word, None), |(l, c)| (l, Some(c)));
		let bad = |_: std::num::ParseIntError| String::from("expected <line>[:<col>]");
		Ok(Self {
			line: line.parse::<u32>().map_err(bad)?,
			col:  col.map(str::parse::<u32>).transpose().map_err(bad)?,
		})
	}
}

impl fmt::Display for Position {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.col {
			Some(col) => write!(f, "{}:{col}", self.line),
			None => write!(f, "{}", self.line),
		}
	}
}

impl Arg for Position {}

/// A 1-based line and column: `<line>:<col>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCol {
	/// The line.
	pub line: u32,
	/// The column.
	pub col:  u32,
}

impl FromStr for LineCol {
	type Err = String;

	fn from_str(word: &str) -> Result<Self, String> {
		match word.parse::<Position>() {
			Ok(Position { line, col: Some(col) }) => Ok(Self { line, col }),
			_ => Err(String::from("expected <line>:<col>")),
		}
	}
}

impl fmt::Display for LineCol {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}:{}", self.line, self.col)
	}
}

impl Arg for LineCol {}

/// A byte offset, decimal or `0x…`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteOffset(pub u64);

impl FromStr for ByteOffset {
	type Err = String;

	fn from_str(word: &str) -> Result<Self, String> {
		let at = match word.strip_prefix("0x") {
			Some(hex) => u64::from_str_radix(hex, 16),
			None => word.parse(),
		};
		at.map(Self).map_err(|e| e.to_string())
	}
}

impl fmt::Display for ByteOffset {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{:#x}", self.0)
	}
}

impl Arg for ByteOffset {}

/// Byte-offset selections: one or more `<a> <b>` pairs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranges(pub Vec<(usize, usize)>);

impl FromStr for Ranges {
	type Err = String;

	fn from_str(line: &str) -> Result<Self, String> {
		let n = line
			.split_whitespace()
			.map(str::parse::<usize>)
			.collect::<Result<Vec<_>, _>>()
			.map_err(|e| e.to_string())?;
		if n.is_empty() || !n.len().is_multiple_of(2) {
			return Err(String::from("expected <a> <b> pairs"));
		}
		Ok(Self(n.as_chunks::<2>().0.iter().map(|&[a, b]| (a, b)).collect()))
	}
}

impl fmt::Display for Ranges {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		for (i, (a, b)) in self.0.iter().enumerate() {
			if i > 0 {
				f.write_str(" ")?;
			}
			write!(f, "{a} {b}")?;
		}
		Ok(())
	}
}

impl Arg for Ranges {}

/// The image view's zoom as written: `fit`, `100`, `actual` or a
/// percentage (`%` optional).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoomLevel(String);

impl ZoomLevel {
	/// The zoom it names.
	fn zoom(&self) -> Zoom {
		zoom_of(&self.0).unwrap_or(Zoom::Fit)
	}
}

impl FromStr for ZoomLevel {
	type Err = String;

	fn from_str(word: &str) -> Result<Self, String> {
		zoom_of(word)
			.map(|_| Self(word.to_owned()))
			.ok_or_else(|| String::from("expected fit, 100, actual or a percentage"))
	}
}

impl fmt::Display for ZoomLevel {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl Arg for ZoomLevel {}

/// A `⋯` menu action, named by its id (`wrap`, `view-hex`, `eol:lf`, …).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuAction(pub stencil_editor::FileAction);

impl FromStr for MenuAction {
	type Err = String;

	fn from_str(id: &str) -> Result<Self, String> {
		stencil_editor::FileAction::from_menu_id(id)
			.map(Self)
			.ok_or_else(|| String::from("not a file menu action"))
	}
}

impl fmt::Display for MenuAction {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0.menu_id())
	}
}

impl Arg for MenuAction {}

impl File {
	/// Runs the command.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let fail = CommandError::Failed;
		let loaded = Settle::Await { on: settled, then: SETTLED_MS };
		match self {
			Self::Open { path, how, at, nowait } => {
				let staged = staged(path.0.path()).map_err(|e| fail(format!("{path}: {e}")))?;
				open(app, &staged, *how, *at)?;
				return Ok(if *nowait { Settle::NONE } else { loaded });
			},
			Self::Scratch { name, how, nowait } => {
				let path = scratch(&name.0).map_err(|e| fail(format!("scratch {name}: {e}")))?;
				open(app, &path, *how, None)?;
				return Ok(if *nowait { Settle::NONE } else { loaded });
			},
			Self::Fixture { fixture, how, nowait } => {
				let path = generate(*fixture).map_err(|e| fail(format!("fixture {fixture}: {e}")))?;
				open(app, &path, *how, None)?;
				return Ok(if *nowait { Settle::NONE } else { loaded });
			},
			// Nothing to wait for passes vacuously: a golden whose block never
			// opened must fail here, not shoot the wrong screen.
			Self::Wait | Self::Loaded if waited(app).is_empty() && !file::looking_up(app) => {
				return Err(fail(String::from("file wait: no file block in the current tab")));
			},
			Self::Wait => return Ok(Settle::Await { on: shown, then: SETTLED_MS }),
			Self::Loaded => return Ok(Settle::Until { done: all_loaded, then: 0.0 }),
			Self::Saved => return Ok(Settle::Await { on: saves, then: SETTLED_MS }),
			Self::Semantic => return Ok(Settle::Until { done: semantic, then: SETTLED_MS }),
			Self::PeekLoaded if !super::quicklook::is_open(app) => {
				return Err(fail(String::from("file wait peek: no peek is open")));
			},
			Self::PeekLoaded => {
				return Ok(Settle::Until { done: super::quicklook::settled, then: SETTLED_MS });
			},
			Self::AutoSaveOff => return Ok(auto_save(app, AutoSave::Off)),
			Self::AutoSaveFocus => return Ok(auto_save(app, AutoSave::OnFocusChange)),
			Self::AutoSaveAfter(ms) => return Ok(auto_save(app, AutoSave::AfterDelay(*ms))),
			Self::StructuredOn | Self::StructuredOff => {
				app.session.settings.files.structured = matches!(self, Self::StructuredOn);
				app.session.save_settings();
				app.render();
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::WorkflowRuns { path, json } => {
				let staged = staged(path.0.path()).map_err(|e| fail(format!("{path}: {e}")))?;
				let json = if json.trim_start().starts_with('{') {
					json.clone()
				} else {
					let root = stencil_harness::fixture_root!().map_err(|e| fail(e.to_string()))?;
					std::fs::read_to_string(root.join(FIXTURES).join(json))
						.map_err(|e| fail(format!("{json}: {e}")))?
				};
				let runs = file::parse_runs(&json).map_err(|e| fail(format!("workflow runs: {e}")))?;
				file::set_synthetic_runs(app, staged, runs);
				return Ok(loaded);
			},
			Self::Hold => {
				file::hold_loads(app, true);
				return Ok(Settle::NONE);
			},
			Self::Release => {
				file::hold_loads(app, false);
				return Ok(loaded);
			},
			_ => {},
		}
		let id = target(app).ok_or_else(|| fail(String::from("no file block")))?;
		match self {
			Self::Mode(mode) => file::mode(app, id, mode.mode()),
			Self::Goto(Position { line, col }) => {
				file::goto(app, id, line.saturating_sub(1), col.unwrap_or(1).saturating_sub(1));
			},
			Self::Offset(ByteOffset(at)) => {
				let hex = hex_handle(app, id).ok_or_else(|| fail(String::from("no hex view")))?;
				hex.with(&mut app.ui, |ui, view| view.goto_offset(ui, *at));
			},
			Self::Select(Ranges(sels)) => {
				let code = code_handle(app, id).ok_or_else(|| fail(String::from("no code view")))?;
				code.with(&mut app.ui, |ui, view, doc| {
					let len = doc.text.len();
					let primary = sels.len() - 1;
					let sels = sels
						.iter()
						.map(|&(a, b)| Selection::new(a.min(len), b.min(len)));
					view.set_selections(ui, doc, Selections::new(sels, primary));
					view.focus(ui);
				});
				file::selection_changed(app, id);
			},
			Self::Zoom { zoom, x, y } => {
				let at = x.zip(*y);
				let zoom = zoom.zoom();
				let image = image_handle(app, id).ok_or_else(|| fail(String::from("no image view")))?;
				image.with(&mut app.ui, |ui, view| {
					view.zoom(ui, zoom, at.map(|(x, y)| Vec2::new(x as f32, y as f32)));
				});
			},
			Self::Find { query, case, .. }
				if app
					.session
					.pane(id)
					.and_then(Pane::file)
					.is_some_and(|b| b.mode == Mode::Hex) =>
			{
				let hex = hex_handle(app, id).ok_or_else(|| fail(String::from("no hex view")))?;
				hex.with(&mut app.ui, |ui, view| {
					view.find_mut().opts.case = *case;
					view
						.find_mut()
						.show(ui, stencil_code::find::Mode::Find, false, Some(query));
					view.find_changed(ui);
				});
			},
			Self::Find { query, regex, case } => {
				let code = code_handle(app, id).ok_or_else(|| fail(String::from("no code view")))?;
				code.with(&mut app.ui, |ui, view, doc| {
					view.search(ui, doc, query, *case, *regex);
				});
				file::selection_changed(app, id);
			},
			Self::Peek(LineCol { line, col }) => {
				let code = code_handle(app, id).ok_or_else(|| fail(String::from("no code view")))?;
				let found = code
					.with(&mut app.ui, |ui, view, doc| {
						let at = stencil_editor::file::offset_at(
							&doc.text,
							line.saturating_sub(1),
							col.saturating_sub(1),
						);
						view.link_box(ui, doc, at)
					})
					.flatten();
				let (target, rect) =
					found.ok_or_else(|| fail(format!("no link or path at {line}:{col}")))?;
				if !file::peek(app, id, &target, rect) {
					return Err(fail(format!("nothing to peek at {line}:{col}")));
				}
				return Ok(Settle::Until { done: super::quicklook::settled, then: SETTLED_MS });
			},
			Self::Save => file::save(app, id),
			Self::AiOpen => {
				if file::focused(app) != Some(id) {
					return Err(fail(String::from("file ai open: the file block is not focused")));
				}
				file::inline_ai::open(app);
				if !code_handle(app, id)
					.and_then(|c| c.with_view(&mut app.ui, |_, view| view.has_inline_ai()))
					.unwrap_or(false)
				{
					return Err(fail(String::from("file ai open: Inline AI Edit did not open")));
				}
			},
			Self::AiSubmit(_) | Self::AiChunk(_) | Self::AiDone | Self::AiStop | Self::AiFail(_) => {
				let code = code_handle(app, id).ok_or_else(|| fail(String::from("no code view")))?;
				code
					.with(&mut app.ui, |ui, view, doc| {
						let status = view.inline_ai().map(|s| s.status.clone());
						match (self, status) {
							(_, None) => {
								return Err(fail(String::from("file ai: Inline AI Edit is not open")));
							},
							(Self::AiSubmit(prompt), Some(_)) => {
								view
									.submit_inline_ai(ui, doc, prompt)
									.ok_or_else(|| fail(String::from("file ai submit: an empty prompt")))?;
							},
							(_, Some(status)) if status != InlineAiStatus::Streaming => {
								return Err(fail(format!("file ai: not streaming ({status:?})")));
							},
							(Self::AiChunk(text), _) => view.push_inline_ai_chunk(ui, doc, text),
							(Self::AiDone, _) => view.finish_inline_ai(ui, doc),
							(Self::AiStop, _) => view.stop_inline_ai(ui, doc),
							(Self::AiFail(message), _) => view.fail_inline_ai(ui, doc, message),
							_ => {},
						}
						Ok(())
					})
					.ok_or_else(|| fail(String::from("no code view")))??;
			},
			Self::Disk(text) => {
				let path = path_of(app, id)?;
				std::fs::write(&path, text).map_err(|e| fail(format!("{}: {e}", path.display())))?;
				return Ok(disk_wait());
			},
			Self::DiskLine { line, text } => {
				let path = path_of(app, id)?;
				let old = std::fs::read_to_string(&path)
					.map_err(|e| fail(format!("{}: {e}", path.display())))?;
				let mut lines: Vec<&str> = old.split_inclusive('\n').collect();
				let at = line
					.checked_sub(1)
					.filter(|&at| at < lines.len())
					.ok_or_else(|| fail(format!("no line {line} in {}", path.display())))?;
				let new = format!("{text}\n");
				lines[at] = &new;
				std::fs::write(&path, lines.concat())
					.map_err(|e| fail(format!("{}: {e}", path.display())))?;
				return Ok(disk_wait());
			},
			Self::DeleteOnDisk => {
				let path = path_of(app, id)?;
				std::fs::remove_file(&path).map_err(|e| fail(format!("{}: {e}", path.display())))?;
				return Ok(disk_wait());
			},
			Self::Menu => {
				let bar = file_handle(app, id)
					.and_then(|h| h.view(&app.ui))
					.map(FileView::toolbar)
					.ok_or_else(|| fail(String::from("no file view")))?;
				let r = app.ui.rect(bar).raw();
				file::menu(app, id, r.x + r.w - 8.0, r.y + r.h, &MenuContext::More { invoker: None });
			},
			Self::Choose(MenuAction(action)) => file::action(app, id, *action),
			Self::Change(n, act) => {
				let no = || fail(format!("no git change {n}"));
				match act {
					ChangeAct::Hover | ChangeAct::Toggle | ChangeAct::Bar => {
						let code =
							code_handle(app, id).ok_or_else(|| fail(String::from("no code view")))?;
						code
							.with(&mut app.ui, |ui, view, doc| {
								if *n >= view.hunks().len() {
									return Err(no());
								}
								match act {
									ChangeAct::Hover => view.hover_hunk(ui, doc, Some(*n)),
									ChangeAct::Bar => view.open_hunk_bar(ui, doc, *n),
									_ => view.toggle_old_lines(ui, doc, *n),
								}
								Ok(())
							})
							.ok_or_else(|| fail(String::from("no code view")))??;
					},
					ChangeAct::Revert => {
						let file =
							file_handle(app, id).ok_or_else(|| fail(String::from("no file view")))?;
						let code = file
							.view(&app.ui)
							.and_then(FileView::code)
							.ok_or_else(|| fail(String::from("no code view")))?;
						let changes = code
							.with(&mut app.ui, |_ui, view, doc| view.revert_change(doc, *n))
							.ok_or_else(|| fail(String::from("no code view")))?
							.ok_or_else(no)?;
						stencil_editor::apply_edit(
							&mut app.ui,
							file.root(),
							changes,
							stencil_textbuf::EditKind::Replace,
						);
					},
					ChangeAct::Stage => {
						let code =
							code_handle(app, id).ok_or_else(|| fail(String::from("no code view")))?;
						let hunk = code
							.with(&mut app.ui, |_ui, view, doc| view.stage_change(doc, *n))
							.ok_or_else(|| fail(String::from("no code view")))?
							.ok_or_else(|| fail(format!("git change {n} cannot be staged")))?;
						file::stage(app, id, hunk);
					},
				}
				app.render();
				return Ok(if matches!(act, ChangeAct::Revert | ChangeAct::Stage) {
					loaded
				} else {
					Settle::After(SETTLED_MS)
				});
			},
			Self::Open { .. }
			| Self::Scratch { .. }
			| Self::Fixture { .. }
			| Self::Wait
			| Self::Loaded
			| Self::Saved
			| Self::Semantic
			| Self::PeekLoaded
			| Self::Hold
			| Self::Release
			| Self::AutoSaveOff
			| Self::AutoSaveFocus
			| Self::AutoSaveAfter(_)
			| Self::StructuredOn
			| Self::StructuredOff
			| Self::WorkflowRuns { .. } => {},
		}
		app.render();
		// A new view, a menu's action (wrap), a jump or a search sets off
		// background work (highlighting, wrap measurement, the match count)
		// the shot must not outrun.
		let working =
			matches!(self, Self::Mode(_) | Self::Goto(_) | Self::Choose(_) | Self::Find { .. });
		Ok(if working {
			loaded
		} else {
			Settle::After(SETTLED_MS)
		})
	}
}

/// Sets the auto-save setting as the preferences do.
fn auto_save(app: &mut Tern, auto_save: AutoSave) -> Settle<Tern> {
	app.session.settings.files.auto_save = auto_save;
	app.session.save_settings();
	app.render();
	Settle::After(SETTLED_MS)
}

/// `fit|100|actual|<pct>[%]`.
fn zoom_of(word: &str) -> Option<Zoom> {
	match word {
		"fit" => Some(Zoom::Fit),
		"100" => Some(Zoom::Hundred),
		"actual" => Some(Zoom::Actual),
		_ => word
			.trim_end_matches('%')
			.parse::<f32>()
			.ok()
			.filter(|p| *p > 0.0)
			.map(Zoom::Percent),
	}
}

/// Opens `path` per `how` at `at`.
fn open(
	app: &mut Tern,
	path: &Path,
	how: Option<How>,
	at: Option<Position>,
) -> Result<(), CommandError> {
	let open = Open {
		file: FileRef::local(path),
		line: at.map(|a| a.line),
		col:  at.and_then(|a| a.col),
		how:  How::place(how),
	};
	if file::open_from(app, open, crate::plugins::Origin::Palette) == file::Opened::Failed {
		return Err(CommandError::Failed(format!("{} did not open", path.display())));
	}
	app.render();
	Ok(())
}

/// The file block commands act on: the focused one, else the newest file
/// block of the current tab.
fn target(app: &Tern) -> Option<u64> {
	file::focused(app).or_else(|| {
		blocks(app)
			.into_iter()
			.max_by_key(|&(_, at)| at)
			.map(|(id, _)| id)
	})
}

/// The current tab's file blocks, with when each was focused.
fn blocks(app: &Tern) -> Vec<(u64, u64)> {
	let s = &app.session;
	s.tabs.get(s.nav.active).map_or_default(|tab| {
		tab.root
			.leaves()
			.into_iter()
			.filter_map(|id| s.pane(id).and_then(Pane::file).map(|b| (id, b.focused_at)))
			.collect()
	})
}

/// The file blocks the waits wait for: the current tab's, and its glimpse
/// when that shows a file (a glimpse is over the tab, not one of its
/// leaves).
fn waited(app: &Tern) -> Vec<u64> {
	let s = &app.session;
	let glimpse = s
		.glimpse()
		.map(|g| g.pane)
		.filter(|&id| s.pane(id).and_then(Pane::file).is_some());
	blocks(app)
		.into_iter()
		.map(|(id, _)| id)
		.chain(glimpse)
		.collect()
}

/// What the file blocks of the current tab still wait for to load and
/// highlight: background work, or the app's clock while every unsettled
/// block waits on a debounce after edits ([`file::clock_due`]).
fn settled(app: &Tern) -> Awaiting {
	if file::looking_up(app) {
		return Awaiting::Work;
	}
	let mut awaiting = Awaiting::Nothing;
	for id in waited(app) {
		if file::settled(app, id) {
			continue;
		}
		if !file::clock_due(app, id) {
			return Awaiting::Work;
		}
		awaiting = Awaiting::Clock;
	}
	awaiting
}

/// What `file wait` still waits for: a followed link's block to open, then
/// what [`settled`] waits for. A link that opened none times out.
fn shown(app: &Tern) -> Awaiting {
	if waited(app).is_empty() {
		Awaiting::Work
	} else {
		settled(app)
	}
}

/// What `file wait saved` still waits for: a save under way (the hub answers
/// in real time), then an auto-save delay (the app's clock).
fn saves(app: &Tern) -> Awaiting {
	if file::saving(app) {
		Awaiting::Work
	} else {
		Awaiting::clock(!file::auto_save_pending(app))
	}
}

/// Whether every file block of the current tab shows semantic tokens.
fn semantic(app: &Tern) -> bool {
	let blocks = waited(app);
	!blocks.is_empty()
		&& blocks
			.into_iter()
			.all(|id| file::lsp::semantic_shown(app, id))
}

/// Whether every file block of the current tab, a followed link's to come
/// included, loaded (or failed). A link that opened none times out.
fn all_loaded(app: &Tern) -> bool {
	let blocks = waited(app);
	!file::looking_up(app)
		&& !blocks.is_empty()
		&& blocks.into_iter().all(|id| {
			file::load(app, id).is_some_and(|l| !matches!(l, Load::Opening | Load::Loading { .. }))
		})
}

/// The path block `id` shows.
fn path_of(app: &Tern, id: u64) -> Result<PathBuf, CommandError> {
	app.session
		.pane(id)
		.and_then(Pane::file)
		.map(|b| b.file.path.clone())
		.ok_or_else(|| CommandError::Failed(tr!("stage.fileworld.no_file_block").into_owned()))
}

/// Waits (real time) for a change on disk to reach the blocks
/// ([`file::disk_caught_up`]), then for them to settle.
fn disk_wait() -> Settle<Tern> {
	Settle::Await { on: disk_done, then: SETTLED_MS }
}

/// What a change on disk still waits for: the file hub to hear of it, then
/// what [`settled`] waits for.
fn disk_done(app: &Tern) -> Awaiting {
	if file::disk_caught_up(app) {
		settled(app)
	} else {
		Awaiting::Work
	}
}

/// Directory `sub` of the session's scratch directory
/// ([`crate::session::scratch_dir`]: its own, the same path in every run),
/// where fixtures are generated.
fn temp(sub: &str) -> std::io::Result<PathBuf> {
	let dir = crate::session::scratch_dir().join(sub);
	std::fs::create_dir_all(&dir)?;
	Ok(dir)
}

/// A fresh directory `tern-scratch/<name>` of the session (emptied).
fn fresh(name: &str) -> std::io::Result<PathBuf> {
	let dir = temp("tern-scratch")?.join(name);
	if dir.exists() {
		let _ = make_writable(&dir);
		std::fs::remove_dir_all(&dir)?;
	}
	std::fs::create_dir_all(&dir)?;
	Ok(dir)
}

/// Gives every file under `dir` write permission back (so it can be
/// removed after `readonly`).
fn make_writable(dir: &Path) -> std::io::Result<()> {
	for entry in std::fs::read_dir(dir)? {
		let path = entry?.path();
		let mut perms = std::fs::metadata(&path)?.permissions();
		#[allow(
			clippy::permissions_set_readonly_false,
			reason = "fixtures are made writable on purpose; they are throwaway scratch files"
		)]
		perms.set_readonly(false);
		std::fs::set_permissions(&path, perms)?;
	}
	Ok(())
}

/// Copies committed fixture `name` into a fresh directory; returns the
/// copy.
fn scratch(name: &str) -> std::io::Result<PathBuf> {
	let from = stencil_harness::fixture_root!()?.join(FIXTURES).join(name);
	let to = fresh(name)?.join(name);
	copy_dated(&from, &to)?;
	Ok(to)
}

/// What `file open` opens for `path`: a file of the crate is copied into the
/// session's scratch directory first and the copy opens, so a shot shows
/// `~/tmp/fixtures/…`, never where the checkout lies or what its git
/// status says. The copy keeps the path below the crate's committed
/// fixtures (else below the crate), and a fixtures folder is copied whole
/// the first time one of its files opens: a model's materials, a note's
/// images and the files a text links to come along. Paths outside the crate
/// open as given.
pub(super) fn staged(path: &Path) -> std::io::Result<PathBuf> {
	let Ok(root) = stencil_harness::fixture_root!() else {
		return Ok(path.to_path_buf());
	};
	let absolute = std::path::absolute(path)?;
	let Ok(in_crate) = absolute.strip_prefix(&root) else {
		return Ok(path.to_path_buf());
	};
	let (base, rel, whole) = match in_crate.strip_prefix(ALL_FIXTURES) {
		Ok(rel) => (root.join(ALL_FIXTURES), rel, true),
		Err(_) => (root, in_crate, false),
	};
	let copies = temp("fixtures")?;
	let unit = match rel.components().next() {
		Some(top) if whole => Path::new(top.as_os_str()),
		_ => rel,
	};
	let (from, into) = (base.join(unit), copies.join(unit));
	if from.exists() && !into.exists() {
		copy_dated(&from, &into)?;
	}
	Ok(copies.join(rel))
}

/// Copies file or folder `from` to `to` (folders whole), every file dated
/// [`FIXTURE_MTIME`]: the file card's Modified reads the same on every
/// machine.
fn copy_dated(from: &Path, to: &Path) -> std::io::Result<()> {
	if from.is_dir() {
		std::fs::create_dir_all(to)?;
		for entry in std::fs::read_dir(from)? {
			let entry = entry?;
			copy_dated(&entry.path(), &to.join(entry.file_name()))?;
		}
		return Ok(());
	}
	if let Some(parent) = to.parent() {
		std::fs::create_dir_all(parent)?;
	}
	std::fs::copy(from, to)?;
	std::fs::File::open(to)?.set_modified(std::time::UNIX_EPOCH + FIXTURE_MTIME)
}

/// Generates `fixture`; returns the file to open.
fn generate(fixture: Generated) -> std::io::Result<PathBuf> {
	let sample =
		|| stencil_harness::fixture_root!().map(|root| root.join(FIXTURES).join("sample.rs"));
	match fixture {
		Generated::Large => cached("large.rs", large),
		Generated::LongLine => cached("longline.min.js", longline),
		Generated::MdLong => cached("long.md", mdlong),
		Generated::Huge => {
			let path = temp("tern-fixtures")?.join("huge-600m.log");
			if !path.exists() {
				// Text over the 512 MiB limit: numbered log lines.
				let part = path.with_extension("part");
				let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&part)?);
				let (mut written, mut n) = (0u64, 0u64);
				while written < 600 << 20 {
					let line = format!(
						"{n:09}  INFO worker-{} request served in {} ms, cache hit\n",
						n % 64,
						n % 997
					);
					out.write_all(line.as_bytes())?;
					written += line.len() as u64;
					n += 1;
				}
				out.flush()?;
				drop(out);
				std::fs::rename(&part, &path)?;
			}
			Ok(path)
		},
		Generated::Bin4g => {
			let path = temp("tern-fixtures")?.join("sparse-4g.bin");
			if !path.exists() {
				// Past the 2 GiB text limit: a hole with a record every
				// 256 MiB (and one at the very end).
				let part = path.with_extension("part");
				let mut out = std::fs::File::create(&part)?;
				let size: u64 = 4 << 30;
				out.set_len(size)?;
				let mut at = 0;
				while at < size {
					let record = format!("\0\u{1}STENCIL-MARK @{at:#011x}\u{2}\0");
					std::io::Seek::seek(&mut out, std::io::SeekFrom::Start(at))?;
					out.write_all(record.as_bytes())?;
					at += 256 << 20;
				}
				std::io::Seek::seek(&mut out, std::io::SeekFrom::Start(size - 16))?;
				out.write_all(b"\0\0\0\0STENCIL-END\0")?;
				drop(out);
				std::fs::rename(&part, &path)?;
			}
			Ok(path)
		},
		Generated::Git => committed("git", &sample()?, |lines| {
			// Changed (line 24), added (after 40) and deleted (45–47) lines.
			lines[23] = "pub const WORKERS: usize = 8; // changed";
			lines.drain(44..47);
			lines.splice(40..40, ["// Added line one.", "// Added line two."]);
		}),
		Generated::GitMd => {
			let notes = stencil_harness::fixture_root!()?
				.join(FIXTURES)
				.join("notes.md");
			committed("gitmd", &notes, |lines| {
				// A changed paragraph line (11), a deleted list item (17), an
				// added task (after 28) and a changed table row (36).
				lines[35] = "| Markdown  | Rendered     | yes   | 6 KB   |";
				lines.insert(28, "- [ ] Write the release notes");
				lines.remove(16);
				lines[10] = "inline math $e^{i\\pi} + 1 = 0$, all in one paragraph.";
			})
		},
		Generated::EditorConfig => {
			let dir = fresh("editorconfig")?;
			std::fs::write(
				dir.join(".editorconfig"),
				"root = true\n\n[*]\nindent_style = space\nindent_size = 2\nend_of_line = \
				 lf\ninsert_final_newline = true\n",
			)?;
			let path = dir.join("config.rs");
			std::fs::write(
				&path,
				"fn main() {\n  let indent = \"two spaces\";\n  if true {\n    \
				 println!(\"{indent}\");\n  }\n}\n",
			)?;
			Ok(path)
		},
		Generated::ReadOnly => {
			let path = fresh("readonly")?.join("sample.rs");
			std::fs::copy(sample()?, &path)?;
			let mut perms = std::fs::metadata(&path)?.permissions();
			perms.set_readonly(true);
			std::fs::set_permissions(&path, perms)?;
			Ok(path)
		},
		Generated::Audio => {
			let path = fresh("audio")?.join("clip.wav");
			let data_len = 1_600u32;
			let mut wav = Vec::with_capacity(44 + data_len as usize);
			wav.extend_from_slice(b"RIFF");
			wav.extend_from_slice(&(36 + data_len).to_le_bytes());
			wav.extend_from_slice(b"WAVEfmt ");
			wav.extend_from_slice(&16u32.to_le_bytes());
			wav.extend_from_slice(&1u16.to_le_bytes());
			wav.extend_from_slice(&1u16.to_le_bytes());
			wav.extend_from_slice(&8_000u32.to_le_bytes());
			wav.extend_from_slice(&16_000u32.to_le_bytes());
			wav.extend_from_slice(&2u16.to_le_bytes());
			wav.extend_from_slice(&16u16.to_le_bytes());
			wav.extend_from_slice(b"data");
			wav.extend_from_slice(&data_len.to_le_bytes());
			wav.resize(44 + data_len as usize, 0);
			std::fs::write(&path, wav)?;
			std::fs::File::open(&path)?.set_modified(std::time::UNIX_EPOCH + FIXTURE_MTIME)?;
			Ok(path)
		},
		Generated::External => {
			let path = fresh("external")?.join("clip.wmv");
			// Minimal ASF header GUID (16 bytes) + binary payload so the hub
			// classifies it as binary and `Kind::guess` picks `Kind::External`.
			let mut wmv = vec![
				0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62,
				0xce, 0x6c,
			];
			wmv.resize(1_644, 0);
			std::fs::write(&path, wmv)?;
			std::fs::File::open(&path)?.set_modified(std::time::UNIX_EPOCH + FIXTURE_MTIME)?;
			Ok(path)
		},
		Generated::GitIgnore => rules_repo().map(|dir| dir.join(".gitignore")),
		Generated::GitAttributes => rules_repo().map(|dir| dir.join(".gitattributes")),
		Generated::MsgPack => {
			let path = fresh("msgpack")?.join("record.msgpack");
			std::fs::write(&path, msgpack())?;
			std::fs::File::open(&path)?.set_modified(std::time::UNIX_EPOCH + FIXTURE_MTIME)?;
			Ok(path)
		},
	}
}

/// The `.gitignore` [`Generated::GitIgnore`] opens.
const RULES_IGNORE: &str = "\
# Build output
/target/
*.profraw

# Secrets
.env
.env.*
!.env.example

# Generated assets, except the icons
assets/
!assets/icons/*.svg

# Editors
.idea/
.vscode/
.DS_Store
";

/// The `.gitattributes` [`Generated::GitAttributes`] opens.
const RULES_ATTRIBUTES: &str = "\
# Line endings
* text=auto
*.sh text eol=lf
*.bat text eol=crlf
*.bin -text eol=lf

# Large media in Git LFS
*.png filter=lfs diff=lfs merge=lfs -text
*.mp4 filter=lfs diff=lfs merge=lfs -text

# Diffs
*.rs diff=rust
*.lock linguist-generatd
Cargo.lock -diff
";

/// A fresh repository showing what rules files' views measure, committed
/// on fixed dates; returns its folder.
fn rules_repo() -> std::io::Result<PathBuf> {
	let dir = fresh("rules")?;
	let write = |rel: &str, body: &[u8]| -> std::io::Result<()> {
		let path = dir.join(rel);
		if let Some(parent) = path.parent() {
			std::fs::create_dir_all(parent)?;
		}
		std::fs::write(&path, body)
	};
	// A file of `len` bytes without writing them (sparse where the file
	// system can).
	let sized = |rel: &str, len: u64| -> std::io::Result<()> {
		let path = dir.join(rel);
		if let Some(parent) = path.parent() {
			std::fs::create_dir_all(parent)?;
		}
		std::fs::File::create(&path)?.set_len(len)
	};
	write("Cargo.toml", b"[package]\nname = \"relay\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")?;
	write("Cargo.lock", b"version = 4\n")?;
	write("src/main.rs", b"fn main() {\n\tprintln!(\"relay\");\n}\n")?;
	write("scripts/release.sh", b"#!/bin/sh\nset -e\ncargo build --release\n")?;
	write("scripts/setup.bat", b"@echo off\r\ncargo build\r\n")?;
	// Committed before the rule that ignores it: still tracked.
	write(".env", b"DATABASE_URL=postgres://relay@localhost/relay\nAPI_KEY=dev-only\n")?;
	write(".env.example", b"DATABASE_URL=\nAPI_KEY=\n")?;
	write("assets/icons/relay.svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n")?;
	write("docs/logo.png", b"\x89PNG\r\n\x1a\n")?;
	let git = |args: &[&str]| -> std::io::Result<()> {
		let ok = std::process::Command::new("git")
			.args(["-c", "user.name=Tern", "-c", "user.email=tern@example.com"])
			.args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
			.args(args)
			.env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
			.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
			.current_dir(&dir)
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.status()?
			.success();
		ok.ok_or_else(|| std::io::Error::other(format!("git {}", args.join(" "))))
	};
	git(&["init", "-q", "-b", "main"])?;
	// Its own global excludes, not the machine's: the same rules in every run.
	let global = dir.with_file_name("rules-global-ignore");
	std::fs::write(&global, "*.swp\n.DS_Store\n")?;
	git(&["config", "core.excludesFile", &global.to_string_lossy()])?;
	git(&["add", "."])?;
	git(&["commit", "-q", "-m", "relay"])?;
	write(".gitignore", RULES_IGNORE.as_bytes())?;
	write(".gitattributes", RULES_ATTRIBUTES.as_bytes())?;
	git(&["add", ".gitignore", ".gitattributes"])?;
	git(&["commit", "-q", "-m", "rules"])?;
	// Git LFS set up in its own config (pass-through filters, no git-lfs
	// needed): the view says so on every machine.
	git(&["config", "filter.lfs.clean", "cat"])?;
	git(&["config", "filter.lfs.smudge", "cat"])?;
	// Ignored: a large build folder, a profile, generated assets.
	for (i, len) in [96u64 << 20, 48 << 20, 12 << 20, 3 << 20]
		.into_iter()
		.enumerate()
	{
		sized(&format!("target/debug/deps/librelay-{i}.rlib"), len)?;
	}
	sized("target/debug/relay", 22 << 20)?;
	sized("target/release/relay", 9 << 20)?;
	sized("default_1.profraw", 2 << 20)?;
	sized("assets/generated/atlas.bin", 4 << 20)?;
	write("assets/icons/menu.svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n")?;
	// Untracked, no rule ignores them: suggestions.
	write("coverage/lcov.info", b"TN:\n")?;
	write("coverage/index.html", b"<html></html>\n")?;
	write("notes.log", b"started\n")?;
	write("server.log", b"listening\n")?;
	// Large media outside Git LFS.
	sized("design/home.psd", 14 << 20)?;
	sized("design/settings.psd", 9 << 20)?;
	sized("demo/intro.mov", 31 << 20)?;
	Ok(dir)
}

/// A `MessagePack` map of every kind of value (its float and integers hold
/// NUL bytes: the hub reads it as binary).
fn msgpack() -> Vec<u8> {
	/// A fixstr (under 32 bytes).
	fn str(out: &mut Vec<u8>, s: &str) {
		out.push(0xa0 | s.len() as u8);
		out.extend_from_slice(s.as_bytes());
	}
	let mut out = vec![0x89];
	str(&mut out, "name");
	str(&mut out, "tern-relay");
	str(&mut out, "version");
	out.push(3);
	str(&mut out, "port");
	out.extend_from_slice(&[0xcd, 0x1f, 0x90]);
	str(&mut out, "enabled");
	out.push(0xc3);
	str(&mut out, "ratio");
	out.push(0xcb);
	out.extend_from_slice(&0.75f64.to_be_bytes());
	str(&mut out, "offset");
	out.extend_from_slice(&[0xd1, 0xfe, 0x00]);
	str(&mut out, "tags");
	out.push(0x93);
	for tag in ["gpu", "term", "relay"] {
		str(&mut out, tag);
	}
	str(&mut out, "build");
	out.push(0x83);
	str(&mut out, "id");
	out.extend_from_slice(&[0xcd, 0x10, 0x00]);
	str(&mut out, "sha");
	out.extend_from_slice(&[0xc4, 0x04, 0xde, 0xad, 0xbe, 0xef]);
	str(&mut out, "started");
	out.extend_from_slice(&[0xce, 0x69, 0x55, 0xb9, 0x00]);
	str(&mut out, "parent");
	out.push(0xc0);
	out
}

/// Fixture `from` committed in a fresh repository `name`, then changed in
/// the worktree by `edit` (on its lines); returns the file to open.
fn committed(
	name: &str,
	from: &Path,
	edit: impl FnOnce(&mut Vec<&str>),
) -> std::io::Result<PathBuf> {
	let dir = fresh(name)?;
	let path = dir.join(from.file_name().unwrap_or_default());
	std::fs::copy(from, &path)?;
	let git = |args: &[&str]| -> std::io::Result<()> {
		let ok = std::process::Command::new("git")
			.args([
				"-c",
				"user.name=Tern",
				"-c",
				"user.email=tern@example.com",
				"-c",
				"commit.gpgsign=false",
			])
			.args(args)
			// The commit's dates, so its hash and age, the same in every run.
			.env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
			.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
			.current_dir(&dir)
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.status()?
			.success();
		ok.ok_or_else(|| std::io::Error::other(format!("git {}", args.join(" "))))
	};
	git(&["init", "-q", "-b", "main"])?;
	git(&["add", "."])?;
	git(&["commit", "-q", "-m", "fixture"])?;
	let text = std::fs::read_to_string(&path)?;
	let mut lines: Vec<&str> = text.lines().collect();
	edit(&mut lines);
	std::fs::write(&path, lines.join("\n") + "\n")?;
	Ok(path)
}

/// `tern-fixtures/<file>` in the session's scratch directory, written by
/// `write` unless it is there already.
fn cached(
	file: &str,
	write: fn(&mut dyn Write) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
	let path = temp("tern-fixtures")?.join(file);
	if path.metadata().is_ok_and(|m| m.len() > 0) {
		return Ok(path);
	}
	let part = path.with_extension("part");
	let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&part)?);
	write(&mut out)?;
	out.flush()?;
	drop(out);
	std::fs::rename(&part, &path)?;
	Ok(path)
}

/// 1 000 000 lines of varied Rust-ish code (~42 MB).
fn large(out: &mut dyn Write) -> std::io::Result<()> {
	const SHAPES: [&str; 8] = [
		"\t/// Returns the {i}th value, doubled when it is even.",
		"\tpub fn value_{i}(&self, x: u64) -> Option<u64> {{ self.items.get({i} % 64).map(|v| v * \
		 x) }}",
		"\tlet name_{i}: &str = \"item {i} of the large fixture\"; // a string",
		"\tif count_{i} >= 0x{i:x} && flag {{ total += {i}.5_f64 as u64; }} else {{ total -= 1; }}",
		"\t#[inline] const LIMIT_{i}: usize = {i} << 2; /* block comment */",
		"\tmatch state {{ State::Ready => run({i}), State::Busy(n) => wait(n + {i}), _ => {{}} }}",
		"\tfor (k, v) in map_{i}.iter().filter(|(k, _)| k.len() > 3) {{ println!(\"{{k}}={{v}}\"); \
		 }}",
		"",
	];
	for i in 0..1_000_000u32 {
		if i.is_multiple_of(40) {
			writeln!(out, "impl Block{} {{", i / 40)?;
			continue;
		}
		if i % 40 == 39 {
			writeln!(out, "}}")?;
			continue;
		}
		let shape = SHAPES[(i as usize * 7 + (i as usize / 40)) % SHAPES.len()];
		#[allow(
			clippy::literal_string_with_formatting_args,
			reason = "`{i}` and `{i:x}` are the shape templates' own placeholders"
		)]
		writeln!(
			out,
			"{}",
			shape
				.replace("{i}", &i.to_string())
				.replace("{i:x}", &format!("{i:x}"))
				.replace("{{", "{")
				.replace("}}", "}")
		)?;
	}
	Ok(())
}

/// One 5 MB line of minified JavaScript.
fn longline(out: &mut dyn Write) -> std::io::Result<()> {
	let mut n = 0usize;
	let mut i = 0u32;
	while n < 5_000_000 {
		let chunk = format!(
			"function f{i}(a,b){{var c=a+b*{i};if(c>{i}){{return\"v{i}\"+c}}for(var \
			 k=0;k<a.length;k++){{b[k]=a[k]^{i}}}return c}};"
		);
		out.write_all(chunk.as_bytes())?;
		n += chunk.len();
		i += 1;
	}
	out.write_all(b"\n")
}

/// A long Markdown document (sections of prose, lists, code and tables).
fn mdlong(out: &mut dyn Write) -> std::io::Result<()> {
	writeln!(out, "# A long document\n")?;
	for i in 1..=600 {
		writeln!(
			out,
			"## Section {i}\n\nParagraph {i} runs long enough to wrap in a narrow block, with *emphasis*, **strong** text, \
			 `code {i}` and a [link](https://example.com/{i}).\n\n- point {i}.1\n- point {i}.2\n- [ ] task {i}\n\n```rust\nfn \
			 section_{i}() -> u32 {{ {i} }}\n```\n\n| n | square |\n|---|---:|\n| {i} | {} |\n",
			i * i
		)?;
	}
	Ok(())
}

/// Reads a file block's current document window or its media and byte-selection
/// facts.
pub fn read(app: &Tern, id: u64, caps: &super::read::Caps) -> Value {
	let Some(block) = app.session.pane(id).and_then(Pane::file) else {
		return json!({});
	};
	let mut value = file::read_content(app, id, caps);
	value["path"] = json!(block.file.path.to_string_lossy());
	value["host"] = json!(block.file.host);
	value["kind"] = json!(format!("{:?}", block.kind).to_lowercase());
	value["mode"] = json!(block.mode.name());
	value["dirty"] = json!(block.dirty);
	value
}

/// The file blocks for `state.file_blocks[]`:
/// every tab's, with what the views know cheaply.
#[cfg_attr(
	target_os = "android",
	expect(
		clippy::needless_collect,
		reason = "the ids are collected first so each row can borrow `app` mutably for its views"
	)
)]
pub fn state(app: &mut Tern) -> Value {
	let ids: Vec<u64> = app
		.session
		.tabs
		.iter()
		.flat_map(|t| t.root.leaves())
		.filter(|&id| app.session.pane(id).and_then(Pane::file).is_some())
		.collect();
	ids.into_iter()
		.filter_map(|id| {
			let block = app.session.pane(id).and_then(Pane::file)?;
			let mode = block.mode;
			let mut row = json!({
				"id": id,
				"path": block.file.path.to_string_lossy(),
				"host": block.file.host,
				"kind": format!("{:?}", block.kind).to_lowercase(),
				"mode": block.mode.name(),
				"dirty": block.dirty,
				"bar": file::bar_name(app, id),
				"preview": block.preview,
				"load": match file::load(app, id) {
					None | Some(Load::Opening) => json!("opening"),
					Some(Load::Loading { done, total }) => json!({ "done": done, "total": total }),
					Some(Load::Ready) => json!("ready"),
					Some(Load::Failed(_)) => json!("failed"),
				},
			});
			if let Some(code) = code_handle(app, id) {
				code.with(&mut app.ui, |_ui, view, doc| {
					let facts = view.facts(doc);
					row["caret"] = json!([facts.line, facts.col]);
					row["selections"] = json!(facts.selections);
				});
			}
			if let Some(image) = image_handle(app, id)
				&& let Some(image) = image.get(&app.ui)
			{
				row["zoom"] = json!(image.facts().zoom);
			}
			if mode == Mode::Hex
				&& let Some(hex) = hex_handle(app, id)
			{
				hex.with(&mut app.ui, |_ui, view| {
					let sel = view.selection();
					let hits = &view.find_mut().hits;
					row["hex"] = json!({
						"selection": [sel.start, sel.end],
						"matches": hits.starts.len(),
						"counted": hits.done,
						"current": hits.current.as_ref().map(|r| r.start),
					});
				});
			}
			Some(row)
		})
		.collect()
}

fn file_handle(app: &Tern, id: u64) -> Option<FileHandle> {
	app.stage.registered::<FileHandle>(id).copied()
}

fn code_handle(app: &Tern, id: u64) -> Option<CodeHandle> {
	file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(FileView::code)
}

fn hex_handle(app: &Tern, id: u64) -> Option<HexHandle> {
	file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(FileView::hex)
}

fn image_handle(app: &Tern, id: u64) -> Option<ImageHandle> {
	file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(FileView::image)
}
