//! The keymap: which keys run which [`Action`], in four layers: the
//! defaults ([`DEFAULTS`], then the editor's own tables), the preset of
//! `settings.json`'s `keymap` (another terminal's defaults, [`presets`]),
//! plugin shortcuts (global on free keys, block-scoped ahead of global), then
//! the user's `keybinds` ([`crate::settings::Settings::keybinds`]).
//!
//! A binding maps keys to actions in priority order; a press runs the first
//! that applies where focus is (`keys::resolve`), else it goes on to the
//! focused view, the text system or the program. Actions know where they
//! apply, so one key can mean different things by focus: `cmd+f` finds in
//! the scrollback, but in a code view it opens the editor's find bar.
//!
//! Keys are one chord or a sequence of them, `>`-joined as in kitty:
//! `ctrl+b>%` is ⌃B, then %. The chords before the last are a
//! prefix: pressing one waits for the next key, which then belongs to the
//! sequence (Esc, or any key no sequence goes on with, ends it unrun, as in
//! tmux). After a sequence moves focus or a divider, its last key alone
//! does it again for half a second (tmux's `bind -r`). A chord either
//! starts sequences or runs actions, never both. Sequences run Tern's
//! actions, not the editor's chords. A Ctrl chord that starts sequences,
//! pressed twice, sends its control byte to the terminal's program
//! (tmux's `send-prefix`: ⌃A ⌃A is ⌃A), unless that pair is bound itself.
//!
//! A modifier named alone is its key tapped: pressed and released with
//! nothing else (`cmd>cmd`, ⌘ twice, asks Carly). Taps follow one another
//! within half a second (`keys::Taps`); any other key or a click ends them
//! and goes on as usual, so a tap never holds a key back. Taps go only with
//! taps: `cmd>t` does not parse, nor is a tap the prefix.
//!
//! A single chord bound only to block-scoped commands keeps the actions
//! under it as fallbacks. Otherwise an entry replaces
//! every binding of its keys and of the sequences it starts or begins,
//! and its first keys become the ones menus and tooltips show. A preset
//! keeps the editor's chords on the keys it takes, ahead of its own
//! actions, and gives its copy and paste keys the editor's copy and paste
//! after them, so a terminal's copy or paste key copies or pastes where
//! text is edited too; a `keybinds` entry replaces those too:
//!
//! ```json
//! "keymap": "tmux",
//! "keymap_prefix": "ctrl+a",
//! "keybinds": {
//!   "ctrl+shift+enter": "unbind",
//!   "cmd+d": ["editor.add_next_occurrence", "split_right"],
//!   "ctrl+a>space": "next_layout"
//! }
//! ```
//!
//! On Windows and Linux, and on macOS with `swap_ctrl_cmd` (Ctrl and ⌘
//! swapped system-wide), the keymap is read on the PC keyboard. The
//! defaults are written for Apple keyboards, with kitty's `ctrl+shift`
//! chords for PCs alone; there the ⌘ layer moves onto Ctrl+Shift and ⌃
//! onto Ctrl, so plain Ctrl chords stay the program's: `cmd+d` splits on
//! Ctrl+Shift+D while Ctrl+D is EOF, `cmd+f` finds on Ctrl+Shift+F. Where
//! two defaults land on one chord the first listed that applies runs
//! (Ctrl+Shift+T opens a tab), so what would land behind another default
//! takes a PC chord of its own, after Windows Terminal, VS Code or kitty
//! where they have one:
//! Ctrl+, opens the preferences, Alt+Shift+arrows move a divider, F3 and
//! Shift+F3 step through find matches (the palette handles F3 locally on a
//! selected session row), Ctrl+S saves a file block, and Ctrl+E switches a
//! Markdown block between rendered and source (Obsidian's; Ctrl+Shift+E is the
//! Files pane, as VS Code's Explorer). Kitty's Ctrl+Shift+V pastes in an editor
//! or text field too, never running anything else there, and its Ctrl+Shift+←/→
//! select a word there as PC text fields do, showing another tab elsewhere.
//! The editor's own chords keep ⌘ as Ctrl (Ctrl+F finds in a code view), and
//! a default's ⌘ tap is Ctrl's (Carly is Ctrl twice). In `keybinds` there
//! `ctrl` is the Ctrl key and `cmd`/`super` the Windows or Super key, as menu
//! accelerators name them: the example's `cmd+d` is Win+D.
//!
//! Keys are `+`-joined modifiers (`ctrl`, `alt`/`opt`, `shift`,
//! `cmd`/`super`) and one key, or a modifier alone ([`Shortcut`]): a
//! character as the layout types it (`ctrl+shift+2`, `cmd+plus`), a named
//! key, `f1`–`f20`, or a physical key (`cmd+digit_1`, `ctrl+key_a`,
//! `alt+bracket_left`). A press tries its physical key, the
//! character it typed, then the character its key types alone, so
//! `ctrl+shift+2` is ⌃⇧2 whether ⇧2 types `@` (US) or `'` (Turkish); last,
//! where the layout types a letter of another alphabet (Cyrillic, Greek, …),
//! its key's US character, so `cmd+t` opens a tab on a Russian layout too,
//! unless `cmd+е` is bound. An entry for a physical key or for the character
//! it types on a US keyboard replaces the bindings of both (`ctrl+shift+1`
//! takes `ctrl+shift+digit_1` from the tabs). Action names:
//!
//! - every palette command by its [`Command::id`] (`new_tab`, `split_right`,
//!   `layout:rail`, `move_pane:left`, …);
//! - `palette`; `goto_tab:N` (1-based), `last_tab`; `focus_pane:DIR` (of
//!   several blocks that way, the one focused last; the Files pane is the left
//!   edge's neighbor) and `resize_split:DIR` (`left`, `right`, `up`, `down`);
//!   `find_older`, `find_newer` (while the find bar is open);
//!   `scroll_top_at_shell`, `scroll_bottom_at_shell` (in a terminal, outside
//!   full-screen programs); `text:BYTES` writes bytes to the terminal's program
//!   (`\x1b`, `\e`, `\r`, `\n`, `\t`, `\\` escapes);
//! - `edit.select_all`, `edit.copy`, `edit.cut`, `edit.paste`, `edit.undo`,
//!   `edit.redo`, `edit.select_word_left`, `edit.select_word_right`: the text
//!   editing command for the focused editor or text field (never a terminal,
//!   whose program keeps the key);
//! - `editor.ID`: a code and hex view chord ([`CodeChord::id`]:
//!   `editor.toggle_comment`, …); `markdown.ID`: a rendered Markdown chord
//!   ([`MarkdownChord::id`]: `markdown.bold`, …);
//! - `browser.ID`: a browser key ([`BrowserKey::id`]: `browser.back`,
//!   `browser.forward`, `browser.reload`), where focus is in a browser block;
//! - `git.ID`: a git key ([`GitKey::id`]: `git.next_commit`, `git.stage`, …),
//!   where focus is in a git block or the Files pane's Changes or Refs tab
//!   (`keys::git`);
//! - `sqlite.ID`: a SQLite block action ([`SqliteChord::id`]: `sqlite.write`,
//!   `sqlite.area.browse`, `sqlite.browse.…`), in the focused SQLite block;
//! - `notebook.ID`: a notebook block action ([`NotebookChord::id`]), in the
//!   focused notebook block;
//! - `board.ID`: a board block action ([`BoardChord::id`]: `board.toggle`,
//!   `board.move_left`, …), in the focused board block outside its text fields;
//! - `canvas.ID`: a canvas block action ([`CanvasChord::id`]:
//!   `canvas.tool_rect`, `canvas.undo`, `canvas.copy`, …), while a canvas
//!   block's canvas holds the keys outside its text editor;
//! - `disasm.ID`: a disassembler block action ([`DisasmChord::id`]:
//!   `disasm.jump`, `disasm.decompile`, `disasm.xrefs_to`, …), in the focused
//!   disassembler block outside its text fields and modals;
//! - `unbind` (or `[]`): nothing, so the keys reach the view or program.
//!
//! The Keyboard preferences page writes these entries through [`bind`],
//! [`unbind`] and [`reset`], each keeping only what differs from the
//! defaults and the preset.

pub mod board;
pub mod canvas;
pub mod disasm;
pub mod notebook;
mod presets;
pub mod sqlite;

use std::{
	borrow::Cow,
	cell::RefCell,
	collections::{BTreeMap, HashMap, HashSet},
	fmt::{self, Write},
	rc::Rc,
	str::FromStr,
};

use stencil_code::keys::Chord as CodeChord;
use stencil_editor::markdown::keys::Chord as MarkdownChord;
use stencil_i18n::tr;
use stencil_kit::Kbds;
use stencil_macros::keymap;
use stencil_termview::Keyboard;
use stencil_ui::{EditCommand, Key, Modifiers, Physical, Shortcut, ShortcutError};

pub use self::{
	board::Chord as BoardChord, canvas::Chord as CanvasChord, disasm::Chord as DisasmChord,
	notebook::Chord as NotebookChord, sqlite::Chord as SqliteChord,
};
use super::commands::Command;
use crate::{
	layout::Dir,
	plugins::PluginKeys,
	settings::{Binding, DEFAULT_PREFIX, Settings},
};

/// What a key runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
	/// Run a command.
	Run(Command),
	/// Open the palette.
	Palette,
	/// Activate numbered tab `n` (0-based; `Session::numbered_tabs`).
	Tab(usize),
	/// Activate the last numbered tab.
	LastTab,
	/// Focus the pane in a direction.
	Focus(Dir),
	/// Move the nearest divider.
	Resize(Dir),
	/// Step to the older (`true`) or newer find match.
	FindStep(bool),
	/// Scroll to the top (`true`) or bottom, outside full-screen programs.
	Edge(bool),
	/// Write these bytes to the focused program.
	Send(Cow<'static, [u8]>),
	/// Apply a text editing command to the focused editor or field.
	Edit(EditCommand),
	/// A code or hex view chord (the view runs it).
	Code(CodeChord),
	/// A rendered Markdown chord (the view runs it).
	Markdown(MarkdownChord),
	/// A git key (`keys::git` runs it).
	Git(GitKey),
	/// A browser key (the focused browser block's page runs it).
	Browser(BrowserKey),
	/// A SQLite block action (the focused block runs it).
	Sqlite(SqliteChord),
	/// A notebook block action (the focused block runs it).
	Notebook(NotebookChord),
	/// A board block action (the focused block runs it).
	Board(BoardChord),
	/// A canvas block action (the focused block runs it).
	Canvas(CanvasChord),
	/// A disassembler block action (the focused block runs it).
	Disasm(DisasmChord),
	/// A plugin's action: `plugin.<plugin>.<id>` (a `tern.command`) or
	/// `plugin.<plugin>.bind.<n>` (a function bind; [`crate::plugins`]).
	Plugin(Rc<str>),
}

/// What a git key does, where focus is in a git block or the Files pane's
/// Changes or Refs tab; the diff keys while the repository has a file open
/// in the diff surface (`keys::git`).
#[keymap(no_keys)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitKey {
	/// Find in the open diff, else search the graph.
	Find,
	/// The new-branch form.
	NewBranch,
	/// Undo the newest operation (outside text fields).
	Undo,
	/// Redo the newest undone operation (outside text fields).
	Redo,
	/// Back through selections and opened diffs (outside text fields).
	Back,
	/// Forward through selections and opened diffs (outside text fields).
	Forward,
	/// Select the next commit (no diff open).
	NextCommit,
	/// Select the previous commit (no diff open).
	#[key(id = "previous_commit")]
	PrevCommit,
	/// Jump to the selected commit's first parent (`parents[0]`).
	FirstParent,
	/// Jump to the selected commit's first non-stash child.
	FirstChild,
	/// Jump to the `HEAD` commit.
	#[key(id = "jump_to_head")]
	JumpHead,
	/// Jump to `HEAD`'s upstream commit.
	#[key(id = "jump_to_upstream")]
	JumpUpstream,
	/// Jump to the first (newest) loaded commit.
	FirstCommit,
	/// Jump to the last (oldest) loaded commit.
	LastCommit,
	/// Fetch remotes in the active git block.
	Fetch,
	/// Peek at the selected commit, or close the peek.
	Peek,
	/// Select the working tree (no diff open).
	#[key(id = "select_working_tree")]
	SelectWip,
	/// The commit composer's summary field.
	#[key(id = "commit_message")]
	Composer,
	/// Re-read the repository.
	Refresh,
	/// The Refs tab's filter.
	FilterRefs,
	/// Open or toggle File History for the active file.
	FileHistory,
	/// The next hunk (the whole file: change) of the open diff.
	NextHunk,
	/// The previous hunk of the open diff.
	#[key(id = "previous_hunk")]
	PrevHunk,
	/// A review's line cursor down a line, into the next file past the
	/// last (`view::git::review`).
	NextLine,
	/// A review's line cursor up a line, into the previous file past the
	/// first.
	#[key(id = "previous_line")]
	PrevLine,
	/// The next changed file.
	NextFile,
	/// The previous changed file.
	#[key(id = "previous_file")]
	PrevFile,
	/// Wrap long diff lines.
	#[key(id = "toggle_wrap")]
	Wrap,
	/// Whitespace: exact → ignore whitespace → ignore formatting.
	#[key(id = "cycle_whitespace")]
	Whitespace,
	/// Reveal 20 more unchanged lines above and below the current hunk.
	ExpandContext,
	/// Reveal every unchanged line of the open diff, or fold them again.
	#[key(id = "toggle_all_context")]
	AllContext,
	/// Edit the open working-tree file in a file block.
	#[key(id = "edit_file")]
	Edit,
	/// Stage / unstage the picked lines, else the file.
	Stage,
	/// Discard the picked lines (asks first).
	DiscardLines,
	/// Discard the open file's unstaged changes (asks first).
	DiscardFile,
	/// A review's comment on the picked lines, else the cursor's line.
	Comment,
	/// Mark the file a review shows reviewed, or no longer.
	MarkReviewed,
	/// Open the open diff in the external diff tool.
	ExternalDiff,
	/// Save and stage the open 3-way merge conflict resolution.
	#[key(id = "save_merge")]
	SaveMerge,
}

/// Page and tab shortcuts in the focused browser block.
#[keymap(no_keys)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserKey {
	/// Back to the previous page.
	#[key(text = "Browser back")]
	Back,
	/// Forward to the next page.
	#[key(text = "Browser forward")]
	Forward,
	/// Load the page again.
	#[key(text = "Browser reload")]
	Reload,
	/// Find on the page (PCs: Ctrl+F; everywhere also `find`).
	#[key(text = "Browser find on page")]
	Find,
	/// Open a new tab in this browser block.
	#[key(text = "Browser new tab")]
	NewTab,
	/// Close the tab shown, in a block with tabs.
	#[key(text = "Browser close tab")]
	CloseTab,
	/// Show the next tab (the first after the last), in a block with tabs.
	#[key(text = "Browser next tab")]
	NextTab,
	/// Show the previous tab (the last before the first), in a block with
	/// tabs.
	#[key(id = "previous_tab", text = "Browser previous tab")]
	PrevTab,
}

impl BrowserKey {
	/// With one page, closing and switching tabs remain Tern's shortcuts.
	pub const fn requires_multiple_tabs(self) -> bool {
		matches!(self, Self::CloseTab | Self::NextTab | Self::PrevTab)
	}
}

/// Why an action name does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownAction(pub String);

impl fmt::Display for UnknownAction {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "unknown action `{}`", self.0)
	}
}

/// The text editing commands `edit.*` names.
const EDITS: [(&str, EditCommand); 8] = [
	("select_all", EditCommand::SelectAll),
	("copy", EditCommand::Copy),
	("cut", EditCommand::Cut),
	("paste", EditCommand::Paste),
	("undo", EditCommand::Undo),
	("redo", EditCommand::Redo),
	("select_word_left", EditCommand::MoveWordLeft { extend: true }),
	("select_word_right", EditCommand::MoveWordRight { extend: true }),
];

/// Direction names.
const DIRS: [(&str, Dir); 4] =
	[("left", Dir::Left), ("right", Dir::Right), ("up", Dir::Up), ("down", Dir::Down)];

/// The name of `dir`.
fn dir_name(dir: Dir) -> &'static str {
	DIRS
		.iter()
		.find(|&&(_, d)| d == dir)
		.map_or_default(|&(name, _)| name)
}

impl FromStr for Action {
	type Err = UnknownAction;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let unknown = || UnknownAction(s.to_owned());
		let dir = |name: &str| {
			DIRS
				.iter()
				.find(|&&(n, _)| n == name)
				.map(|&(_, d)| d)
				.ok_or_else(unknown)
		};
		if let Some(bytes) = s.strip_prefix("text:") {
			return unescape(bytes)
				.map(|b| Self::Send(b.into()))
				.ok_or_else(unknown);
		}
		if let Some((head, arg)) = s.split_once(':') {
			match head {
				"goto_tab" => {
					let n: usize = arg.parse().map_err(|_| unknown())?;
					return n.checked_sub(1).map(Self::Tab).ok_or_else(unknown);
				},
				"focus_pane" => return dir(arg).map(Self::Focus),
				"resize_split" => return dir(arg).map(Self::Resize),
				_ => {},
			}
		}
		if let Some(id) = s.strip_prefix("edit.") {
			return EDITS
				.iter()
				.find(|&&(name, _)| name == id)
				.map(|&(_, c)| Self::Edit(c))
				.ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("editor.") {
			return CodeChord::from_id(id).map(Self::Code).ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("markdown.") {
			return MarkdownChord::from_id(id)
				.map(Self::Markdown)
				.ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("git.") {
			return GitKey::from_id(id).map(Self::Git).ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("browser.") {
			return BrowserKey::from_id(id)
				.map(Self::Browser)
				.ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("sqlite.") {
			return SqliteChord::from_id(id)
				.map(Self::Sqlite)
				.ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("notebook.") {
			return NotebookChord::from_id(id)
				.map(Self::Notebook)
				.ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("board.") {
			return BoardChord::from_id(id).map(Self::Board).ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("canvas.") {
			return CanvasChord::from_id(id)
				.map(Self::Canvas)
				.ok_or_else(unknown);
		}
		if let Some(id) = s.strip_prefix("disasm.") {
			return DisasmChord::from_id(id)
				.map(Self::Disasm)
				.ok_or_else(unknown);
		}
		if let Some(rest) = s.strip_prefix("plugin.") {
			return rest
				.split_once('.')
				.filter(|(plugin, id)| !plugin.is_empty() && !id.is_empty())
				.map(|_| Self::Plugin(Rc::from(s)))
				.ok_or_else(unknown);
		}
		Ok(match s {
			"palette" => Self::Palette,
			"last_tab" => Self::LastTab,
			"find_older" => Self::FindStep(true),
			"find_newer" => Self::FindStep(false),
			"scroll_top_at_shell" => Self::Edge(true),
			"scroll_bottom_at_shell" => Self::Edge(false),
			_ => return Command::from_id(s).map(Self::Run).ok_or_else(unknown),
		})
	}
}

impl fmt::Display for Action {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Run(command) => f.write_str(command.id()),
			Self::Palette => f.write_str("palette"),
			Self::Tab(n) => write!(f, "goto_tab:{}", n + 1),
			Self::LastTab => f.write_str("last_tab"),
			Self::Focus(d) => write!(f, "focus_pane:{}", dir_name(*d)),
			Self::Resize(d) => write!(f, "resize_split:{}", dir_name(*d)),
			Self::FindStep(true) => f.write_str("find_older"),
			Self::FindStep(false) => f.write_str("find_newer"),
			Self::Edge(true) => f.write_str("scroll_top_at_shell"),
			Self::Edge(false) => f.write_str("scroll_bottom_at_shell"),
			Self::Send(bytes) => write!(f, "text:{}", escape(bytes)),
			Self::Edit(command) => {
				let name = EDITS
					.iter()
					.find(|&&(_, c)| c == *command)
					.map_or("?", |&(n, _)| n);
				write!(f, "edit.{name}")
			},
			Self::Code(chord) => write!(f, "editor.{}", chord.id()),
			Self::Markdown(chord) => write!(f, "markdown.{}", chord.id()),
			Self::Git(key) => write!(f, "git.{}", key.id()),
			Self::Browser(key) => write!(f, "browser.{}", key.id()),
			Self::Sqlite(chord) => write!(f, "sqlite.{}", chord.id()),
			Self::Notebook(chord) => write!(f, "notebook.{}", chord.id()),
			Self::Board(chord) => write!(f, "board.{}", chord.id()),
			Self::Canvas(chord) => write!(f, "canvas.{}", chord.id()),
			Self::Disasm(chord) => write!(f, "disasm.{}", chord.id()),
			Self::Plugin(name) => f.write_str(name),
		}
	}
}

/// The bytes a `text:` action spells, or `None` for a bad escape.
fn unescape(text: &str) -> Option<Vec<u8>> {
	let mut out = Vec::with_capacity(text.len());
	let mut bytes = text.bytes();
	while let Some(b) = bytes.next() {
		if b != b'\\' {
			out.push(b);
			continue;
		}
		out.push(match bytes.next()? {
			b'e' => 0x1b,
			b'r' => b'\r',
			b'n' => b'\n',
			b't' => b'\t',
			b'\\' => b'\\',
			b'x' => {
				let hex = [bytes.next()?, bytes.next()?];
				u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
			},
			_ => return None,
		});
	}
	Some(out)
}

/// `bytes` spelled for a `text:` action ([`unescape`] reads it back).
fn escape(bytes: &[u8]) -> String {
	let mut out = String::new();
	for &b in bytes {
		match b {
			b'\r' => out.push_str("\\r"),
			b'\n' => out.push_str("\\n"),
			b'\t' => out.push_str("\\t"),
			b'\\' => out.push_str("\\\\"),
			0x20..=0x7e => out.push(char::from(b)),
			_ => {
				let _ = write!(out, "\\x{b:02x}");
			},
		}
	}
	out
}

/// Tern's default bindings, in priority order per shortcut and, per
/// action, the chord menus show first. The editor's tables
/// ([`stencil_code::keys::Chord::DEFAULTS`],
/// [`stencil_editor::markdown::keys::Chord::DEFAULTS`]) follow, after Tern's
/// actions on shared keys unless listed here (`cmd+d` adds the next
/// occurrence where text is edited, before splitting). Written for Apple
/// keyboards, as macOS's Terminal binds them; on PCs the
/// ⌘ layer shares Ctrl+Shift with kitty's chords, which are `pc:` rows
/// (`default_keys`). Where a ⌘ or ⌃ chord would land there behind another
/// default, it is `apple:` only and a `pc:` row gives the action its PC
/// chord, after Windows Terminal, VS Code or kitty where they have one
/// (`pc:ctrl+,` opens the preferences, Alt+Shift+arrows move a divider).
pub const DEFAULTS: &[(&str, Action)] = &[
	("pc:ctrl+shift+p", Action::Palette),
	("apple:cmd+k", Action::Palette),
	// VS Code's pair: ⇧⌘P lists the commands, ⌘P opens a file (below). PCs
	// keep Ctrl+Shift+P for the palette (Ctrl+P is the shell's); kitty's
	// help key lists the commands there.
	("apple:shift+cmd+p", Action::Run(Command::ShowCommands)),
	("pc:ctrl+shift+f1", Action::Run(Command::ShowCommands)),
	// A focused browser opens its own tabs, and takes close and cycle
	// shortcuts once it has more than one. Recording ⌃Tab for Next tab
	// keeps the browser's binding ahead of Tern's ([`bind`]).
	("apple:cmd+t", Action::Browser(BrowserKey::NewTab)),
	("pc:ctrl+t", Action::Browser(BrowserKey::NewTab)),
	("apple:cmd+t", Action::Run(Command::WorkspaceSymbols)),
	("pc:ctrl+alt+t", Action::Run(Command::WorkspaceSymbols)),
	("apple:cmd+w", Action::Browser(BrowserKey::CloseTab)),
	("pc:ctrl+w", Action::Browser(BrowserKey::CloseTab)),
	("ctrl+tab", Action::Browser(BrowserKey::NextTab)),
	("ctrl+shift+tab", Action::Browser(BrowserKey::PrevTab)),
	("pc:ctrl+shift+t", Action::Run(Command::NewTab)),
	("cmd+t", Action::Run(Command::NewTab)),
	("cmd+n", Action::Run(Command::NewWindow)),
	// The quick terminal keeps its terminal as a tab of the main window
	// (elsewhere the keys stay the focused view's or program's).
	("apple:cmd+enter", Action::Run(Command::KeepQuick)),
	("pc:ctrl+alt+enter", Action::Run(Command::KeepQuick)),
	// Carly: ⌘ tapped twice (on PCs Ctrl, in ⌘'s place).
	("cmd>cmd", Action::Run(Command::Carly)),
	("apple:ctrl+cmd+k", Action::Run(Command::SwitchSession)),
	("pc:ctrl+shift+space", Action::Run(Command::SwitchSession)),
	// Files keeps ⇧⌘N for New Folder when focused. On PCs Ctrl+Shift+N
	// opens a window and Ctrl+Alt+Shift+N a note, and Ctrl+Alt+N is AltGr+N,
	// which types ń or ñ: a function key, beside kitty's Ctrl+Shift+F2 and F5.
	("apple:shift+cmd+n", Action::Run(Command::NewSession)),
	("pc:ctrl+shift+f9", Action::Run(Command::NewSession)),
	("apple:ctrl+alt+cmd+k", Action::Run(Command::FindPane)),
	("pc:ctrl+alt+shift+space", Action::Run(Command::FindPane)),
	("apple:ctrl+alt+cmd+r", Action::Run(Command::ShowRunning)),
	("pc:ctrl+alt+shift+d", Action::Run(Command::ShowRunning)),
	("pc:ctrl+shift+h", Action::Run(Command::OpenScrollback)),
	("apple:ctrl+cmd+h", Action::Run(Command::SwitchHost)),
	("pc:ctrl+shift+j", Action::Run(Command::SwitchHost)),
	("apple:ctrl+cmd+n", Action::Run(Command::AddRemoteHost)),
	("pc:ctrl+shift+y", Action::Run(Command::AddRemoteHost)),
	("apple:shift+cmd+t", Action::Run(Command::NewShellBlock)),
	("pc:ctrl+shift+`", Action::Run(Command::NewShellBlock)),
	("shift+cmd+a", Action::Run(Command::NewAgentBlock)),
	("shift+cmd+b", Action::Run(Command::NewBrowserBlock)),
	("alt+shift+cmd+b", Action::Run(Command::NewBrowserPip)),
	("alt+cmd+g", Action::Run(Command::NewGitBlock)),
	// ⌥⌘F falls back to Files outside Find and Replace views. PCs'
	// Ctrl+Alt+Shift+F searches the project (below): X for Explorer.
	("apple:alt+cmd+f", Action::Run(Command::NewFilesBlock)),
	("pc:ctrl+alt+shift+x", Action::Run(Command::NewFilesBlock)),
	#[cfg(native)]
	("alt+cmd+k", Action::Run(Command::NewBoardBlock)),
	("alt+cmd+e", Action::Run(Command::NewCanvasBlock)),
	("pc:ctrl+f2", Action::Code(CodeChord::SelectAllMatches)),
	// Subword keys on PCs (the editor's ⌃⌥ lands on the Windows key
	// there); Ctrl+Alt+Shift+←→ stay focus moves.
	("pc:ctrl+alt+left", Action::Code(CodeChord::SubwordMove(false))),
	("pc:ctrl+alt+right", Action::Code(CodeChord::SubwordMove(true))),
	("pc:ctrl+alt+backspace", Action::Code(CodeChord::SubwordDelete(false))),
	// Joining lines on PCs: the editor's ⌃J lands on the Windows key there.
	("pc:ctrl+j", Action::Code(CodeChord::JoinLines)),
	// Code views take ⌘L for selecting lines; elsewhere it focuses the
	// location field (or fetches in a git block). (PCs: the editor's Ctrl+L,
	// git block's Ctrl+L, the field's Ctrl+Shift+L.)
	("apple:cmd+l", Action::Code(CodeChord::SelectLine)),
	("pc:ctrl+l", Action::Code(CodeChord::SelectLine)),
	("cmd+l", Action::Run(Command::FocusAddress)),
	("pc:ctrl+shift+enter", Action::Run(Command::SplitRight)),
	("cmd+d", Action::Code(CodeChord::AddNext)),
	("cmd+d", Action::Markdown(MarkdownChord::Duplicate)),
	("cmd+d", Action::Run(Command::SplitRight)),
	("pc:ctrl+shift+o", Action::Run(Command::SplitDown)),
	("apple:shift+cmd+d", Action::Run(Command::SplitDown)),
	("pc:ctrl+shift+w", Action::Run(Command::ClosePane)),
	("cmd+w", Action::Run(Command::ClosePane)),
	("pc:ctrl+shift+q", Action::Run(Command::CloseTab)),
	("alt+cmd+w", Action::Run(Command::CloseTab)),
	// A browser's ⇧⌘T and Ctrl+Shift+T are New shell block's and New
	// tab's here: ⌥ joins ⇧⌘T, and PCs (where that lands on Rename tab)
	// take U, for undo.
	("apple:alt+shift+cmd+t", Action::Run(Command::ReopenClosedTab)),
	("pc:ctrl+alt+shift+u", Action::Run(Command::ReopenClosedTab)),
	("pc:ctrl+shift+r", Action::Run(Command::Zoom)),
	("apple:shift+cmd+enter", Action::Run(Command::Zoom)),
	("apple:ctrl+cmd+b", Action::Run(Command::BroadcastInput)),
	("pc:ctrl+alt+shift+y", Action::Run(Command::BroadcastInput)),
	("apple:ctrl+cmd+=", Action::Run(Command::Equalize)),
	("pc:alt+shift+=", Action::Run(Command::Equalize)),
	// In a browser block ⌘[ ⌘] go back and forward in its page, as in
	// Safari (mouse utilities send them for the side buttons); PCs take
	// Chrome's Alt+← Alt+→. Elsewhere ⌘[ ⌘] step through the blocks.
	("apple:cmd+[", Action::Browser(BrowserKey::Back)),
	("pc:alt+left", Action::Browser(BrowserKey::Back)),
	("apple:cmd+]", Action::Browser(BrowserKey::Forward)),
	("pc:alt+right", Action::Browser(BrowserKey::Forward)),
	// ⌘R reloads the page, as in Safari; PCs take Chrome's Ctrl+R and F5.
	// Elsewhere they stay the program's (Ctrl+R searches the shell history).
	("apple:cmd+r", Action::Browser(BrowserKey::Reload)),
	("pc:ctrl+r", Action::Browser(BrowserKey::Reload)),
	("pc:f5", Action::Browser(BrowserKey::Reload)),
	("pc:ctrl+f", Action::Browser(BrowserKey::Find)),
	("pc:ctrl+shift+]", Action::Run(Command::NextPane)),
	("cmd+]", Action::Run(Command::NextPane)),
	("pc:ctrl+shift+[", Action::Run(Command::PrevPane)),
	("cmd+[", Action::Run(Command::PrevPane)),
	("pc:ctrl+alt+shift+left", Action::Focus(Dir::Left)),
	("alt+cmd+left", Action::Focus(Dir::Left)),
	("pc:ctrl+alt+shift+right", Action::Focus(Dir::Right)),
	("alt+cmd+right", Action::Focus(Dir::Right)),
	("pc:ctrl+alt+shift+up", Action::Focus(Dir::Up)),
	("alt+cmd+up", Action::Focus(Dir::Up)),
	("pc:ctrl+alt+shift+down", Action::Focus(Dir::Down)),
	("alt+cmd+down", Action::Focus(Dir::Down)),
	// Where text is edited (editors, text fields, a composer holding a draft)
	// kitty's tab keys select a word, as PC text fields have them.
	("pc:ctrl+shift+right", Action::Edit(EditCommand::MoveWordRight { extend: true })),
	("pc:ctrl+shift+left", Action::Edit(EditCommand::MoveWordLeft { extend: true })),
	("pc:ctrl+shift+right", Action::Run(Command::NextTab)),
	("pc:ctrl+shift+left", Action::Run(Command::PrevTab)),
	("apple:ctrl+cmd+left", Action::Resize(Dir::Left)),
	("apple:ctrl+cmd+right", Action::Resize(Dir::Right)),
	("apple:ctrl+cmd+up", Action::Resize(Dir::Up)),
	("apple:ctrl+cmd+down", Action::Resize(Dir::Down)),
	// Code views keep the editor's line duplication on ⌥⇧↑↓, and take
	// Alt+Shift+←→ for expand / shrink selection (the editor's ⌃⇧←→ land
	// on the Windows key there).
	("pc:alt+shift+up", Action::Code(CodeChord::DuplicateLines(false))),
	("pc:alt+shift+down", Action::Code(CodeChord::DuplicateLines(true))),
	("pc:alt+shift+left", Action::Code(CodeChord::Shrink)),
	("pc:alt+shift+right", Action::Code(CodeChord::Expand)),
	("pc:alt+shift+left", Action::Resize(Dir::Left)),
	("pc:alt+shift+right", Action::Resize(Dir::Right)),
	("pc:alt+shift+up", Action::Resize(Dir::Up)),
	("pc:alt+shift+down", Action::Resize(Dir::Down)),
	("apple:alt+shift+cmd+left", Action::Run(Command::MovePane(Dir::Left))),
	("apple:alt+shift+cmd+right", Action::Run(Command::MovePane(Dir::Right))),
	("apple:alt+shift+cmd+up", Action::Run(Command::MovePane(Dir::Up))),
	("apple:alt+shift+cmd+down", Action::Run(Command::MovePane(Dir::Down))),
	// Focus's keys on the ones Fn turns the arrows into.
	("pc:ctrl+alt+shift+home", Action::Run(Command::MovePane(Dir::Left))),
	("pc:ctrl+alt+shift+end", Action::Run(Command::MovePane(Dir::Right))),
	("pc:ctrl+alt+shift+page_up", Action::Run(Command::MovePane(Dir::Up))),
	("pc:ctrl+alt+shift+page_down", Action::Run(Command::MovePane(Dir::Down))),
	("apple:ctrl+cmd+p", Action::Run(Command::Pip)),
	("pc:ctrl+alt+shift+p", Action::Run(Command::Pip)),
	("apple:ctrl+alt+cmd+p", Action::Run(Command::PipStashAll)),
	("pc:ctrl+shift+;", Action::Run(Command::PipStashAll)),
	("apple:shift+cmd+]", Action::Run(Command::NextTab)),
	("apple:shift+cmd+[", Action::Run(Command::PrevTab)),
	("pc:ctrl+shift+1", Action::Tab(0)),
	("cmd+1", Action::Tab(0)),
	("alt+1", Action::Tab(0)),
	("pc:ctrl+shift+2", Action::Tab(1)),
	("cmd+2", Action::Tab(1)),
	("alt+2", Action::Tab(1)),
	("pc:ctrl+shift+3", Action::Tab(2)),
	("cmd+3", Action::Tab(2)),
	("alt+3", Action::Tab(2)),
	("pc:ctrl+shift+4", Action::Tab(3)),
	("cmd+4", Action::Tab(3)),
	("alt+4", Action::Tab(3)),
	("pc:ctrl+shift+5", Action::Tab(4)),
	("cmd+5", Action::Tab(4)),
	("alt+5", Action::Tab(4)),
	("pc:ctrl+shift+6", Action::Tab(5)),
	("cmd+6", Action::Tab(5)),
	("alt+6", Action::Tab(5)),
	("pc:ctrl+shift+7", Action::Tab(6)),
	("cmd+7", Action::Tab(6)),
	("alt+7", Action::Tab(6)),
	("pc:ctrl+shift+8", Action::Tab(7)),
	("cmd+8", Action::Tab(7)),
	("alt+8", Action::Tab(7)),
	("pc:ctrl+shift+9", Action::Tab(8)),
	("cmd+9", Action::Tab(8)),
	("alt+9", Action::Tab(8)),
	("pc:ctrl+shift+0", Action::Tab(9)),
	// By physical key too: where the digit row types
	// `&é"'…` alone (AZERTY), ⌘ and ⌥ still pick tabs by position.
	// Ctrl+Shift+N needs none: Shift types the digit there.
	("cmd+digit_1", Action::Tab(0)),
	("cmd+digit_2", Action::Tab(1)),
	("cmd+digit_3", Action::Tab(2)),
	("cmd+digit_4", Action::Tab(3)),
	("cmd+digit_5", Action::Tab(4)),
	("cmd+digit_6", Action::Tab(5)),
	("cmd+digit_7", Action::Tab(6)),
	("cmd+digit_8", Action::Tab(7)),
	("cmd+digit_9", Action::Tab(8)),
	("alt+digit_1", Action::Tab(0)),
	("alt+digit_2", Action::Tab(1)),
	("alt+digit_3", Action::Tab(2)),
	("alt+digit_4", Action::Tab(3)),
	("alt+digit_5", Action::Tab(4)),
	("alt+digit_6", Action::Tab(5)),
	("alt+digit_7", Action::Tab(6)),
	("alt+digit_8", Action::Tab(7)),
	("alt+digit_9", Action::Tab(8)),
	("pc:ctrl+shift+.", Action::Run(Command::MoveTabRight)),
	("pc:ctrl+shift+,", Action::Run(Command::MoveTabLeft)),
	("pc:ctrl+alt+shift+t", Action::Run(Command::Rename)),
	("apple:shift+cmd+r", Action::Run(Command::Rename)),
	("ctrl+shift+tab", Action::Run(Command::ShowPreviousTab)),
	("ctrl+alt+down", Action::Run(Command::Peek)),
	("ctrl+alt+up", Action::Run(Command::MissionControl)),
	// Virtual machines' release keys (⌃⌥, PCs Ctrl+Alt) with Esc; pressed
	// twice, the chord goes to the screen's host (`view::screen`).
	("ctrl+alt+escape", Action::Run(Command::ReleaseScreen)),
	// The screen block's full screen and pointer grab, beside its release.
	("apple:ctrl+alt+f", Action::Run(Command::ScreenFullScreen)),
	("pc:ctrl+alt+shift+enter", Action::Run(Command::ScreenFullScreen)),
	("ctrl+alt+g", Action::Run(Command::ScreenGrab)),
	// Ctrl+Shift+↑↓ on every keyboard (on PCs they used to scroll a line).
	("apple:ctrl+shift+down", Action::Run(Command::ParkPane)),
	("pc:ctrl+shift+down", Action::Run(Command::ParkPane)),
	("apple:ctrl+shift+up", Action::Run(Command::ParkedPanes)),
	("pc:ctrl+shift+up", Action::Run(Command::ParkedPanes)),
	// Ctrl+Shift+C and Ctrl+Shift+V copy and paste where text is edited too
	// (editors, text fields), so a terminal's keys never run anything else
	// there.
	("pc:ctrl+shift+c", Action::Run(Command::Copy)),
	("pc:ctrl+shift+c", Action::Edit(EditCommand::Copy)),
	("pc:ctrl+shift+v", Action::Run(Command::Paste)),
	("pc:ctrl+shift+v", Action::Edit(EditCommand::Paste)),
	// Windows Terminal's and conhost's (and CUA's) Insert chords.
	("pc:ctrl+insert", Action::Run(Command::Copy)),
	("pc:ctrl+insert", Action::Edit(EditCommand::Copy)),
	("pc:shift+insert", Action::Run(Command::Paste)),
	("pc:shift+insert", Action::Edit(EditCommand::Paste)),
	("pc:ctrl+shift+s", Action::Run(Command::PasteSelection)),
	// A link back to the focused omp chat. PCs share Ctrl+Alt+Shift+C with a
	// canvas block's Copy as PNG, which a chat never has focus in.
	("apple:alt+shift+cmd+c", Action::Run(Command::CopySessionLink)),
	("pc:ctrl+alt+shift+c", Action::Run(Command::CopySessionLink)),
	// A terminal's text (a field or editor keeps its own ⌘A); PCs' Ctrl+A
	// is the program's and Ctrl+Shift+A New agent block.
	("apple:cmd+a", Action::Run(Command::SelectAll)),
	("pc:ctrl+alt+shift+a", Action::Run(Command::SelectAll)),
	// In a git block ⌘F finds in the open diff or searches the graph.
	("cmd+f", Action::Git(GitKey::Find)),
	("cmd+f", Action::Run(Command::Find)),
	("pc:f3", Action::FindStep(true)),
	("pc:f3", Action::Code(CodeChord::FindStep(false))),
	("pc:shift+f3", Action::FindStep(false)),
	("pc:shift+f3", Action::Code(CodeChord::FindStep(true))),
	("cmd+g", Action::FindStep(true)),
	("apple:shift+cmd+g", Action::FindStep(false)),
	("shift+cmd+g", Action::Code(CodeChord::FindStep(true))),
	("shift+cmd+g", Action::Run(Command::GotoDirectory)),
	("pc:ctrl+shift+page_up", Action::Run(Command::PageUp)),
	("pc:ctrl+shift+page_down", Action::Run(Command::PageDown)),
	("pc:ctrl+shift+home", Action::Run(Command::ScrollTop)),
	("pc:ctrl+shift+end", Action::Run(Command::ScrollBottom)),
	("apple:cmd+page_up", Action::Run(Command::PageUp)),
	("apple:cmd+page_down", Action::Run(Command::PageDown)),
	("apple:cmd+home", Action::Run(Command::ScrollTop)),
	("apple:cmd+end", Action::Run(Command::ScrollBottom)),
	// In a chat (omp's) the replies are what a prompt jump goes back to.
	("pc:ctrl+shift+z", Action::Run(Command::ReplyStart)),
	("pc:ctrl+shift+z", Action::Run(Command::PromptUp)),
	("apple:cmd+up", Action::Run(Command::ReplyStart)),
	("apple:cmd+up", Action::Run(Command::PromptUp)),
	("pc:ctrl+shift+x", Action::Run(Command::PromptDown)),
	("apple:cmd+down", Action::Run(Command::PromptDown)),
	("shift+cmd+k", Action::Run(Command::Clear)),
	// Terminal.app's line editing, as text: a program speaking the kitty
	// keyboard protocol gets it too, not a ⌘ chord it may not bind.
	("apple:cmd+left", Action::Send(Cow::Borrowed(b"\x01"))),
	("apple:cmd+right", Action::Send(Cow::Borrowed(b"\x05"))),
	("apple:cmd+backspace", Action::Send(Cow::Borrowed(b"\x15"))),
	("apple:alt+cmd+p", Action::Run(Command::InsertPath)),
	("pc:ctrl+shift+/", Action::Run(Command::InsertPath)),
	// Ctrl+Shift font keys by position: where ⇧0 types `=` (Turkish Q),
	// Ctrl+Shift+0 stays tab 10.
	("pc:ctrl+shift+equal", Action::Run(Command::FontUp)),
	("apple:cmd+=", Action::Run(Command::FontUp)),
	("apple:shift+cmd+=", Action::Run(Command::FontUp)),
	("pc:ctrl+shift+minus", Action::Run(Command::FontDown)),
	("cmd+-", Action::Run(Command::FontDown)),
	("pc:ctrl+shift+backspace", Action::Run(Command::FontReset)),
	("apple:cmd+0", Action::Run(Command::FontReset)),
	("apple:ctrl+cmd+t", Action::Run(Command::Theme)),
	("pc:ctrl+shift+m", Action::Run(Command::Theme)),
	("ctrl+cmd+l", Action::Run(Command::NextLayout)),
	("ctrl+cmd+e", Action::Run(Command::Files)),
	("apple:shift+cmd+e", Action::Run(Command::FocusFiles)),
	("pc:ctrl+digit_0", Action::Run(Command::FocusFiles)),
	("apple:ctrl+shift+e", Action::Run(Command::FocusFileTree)),
	("pc:ctrl+alt+shift+i", Action::Run(Command::FocusFileTree)),
	// VS Code's Source Control key.
	("apple:ctrl+shift+g", Action::Run(Command::FocusChanges)),
	("pc:ctrl+alt+shift+v", Action::Run(Command::FocusChanges)),
	("apple:ctrl+shift+b", Action::Run(Command::FocusBranches)),
	// Google Docs' comment chord, while a rendered document has a passage
	// picked.
	("alt+cmd+m", Action::Run(Command::CommentOnSelection)),
	("pc:ctrl+alt+shift+m", Action::Run(Command::FocusBranches)),
	// Finder's Copy as Pathname key.
	("apple:alt+cmd+c", Action::Run(Command::CopyRelativePath)),
	("pc:ctrl+alt+shift+r", Action::Run(Command::CopyRelativePath)),
	("shift+cmd+i", Action::Run(Command::Inbox)),
	// Not Ctrl+Shift+U on PCs: that starts IBus's Unicode entry on Linux.
	("apple:shift+cmd+u", Action::Run(Command::PeekNextWaiting)),
	("pc:ctrl+alt+u", Action::Run(Command::PeekNextWaiting)),
	// Chrome's: ⌥⌘I, and F12 everywhere (PCs' Ctrl+Shift+I is the inbox):
	// in a browser block its page's inspector, elsewhere Tern's own.
	("apple:alt+cmd+i", Action::Run(Command::InspectPage)),
	("apple:alt+cmd+i", Action::Run(Command::Devtools)),
	("f12", Action::Run(Command::InspectPage)),
	("f12", Action::Run(Command::LspGoToDefinition)),
	("f12", Action::Run(Command::Devtools)),
	("apple:cmd+,", Action::Run(Command::Preferences)),
	("pc:ctrl+,", Action::Run(Command::Preferences)),
	// Code views keep ⌘/ (PCs: Ctrl+/) to toggle comments; elsewhere ⌘/
	// opens the keyboard shortcuts cheatsheet (PCs: Ctrl+Alt+/, leaving
	// plain Ctrl+/ to terminal programs as 0x1f undo).
	("apple:cmd+/", Action::Code(CodeChord::Comment)),
	("pc:ctrl+/", Action::Code(CodeChord::Comment)),
	("apple:cmd+/", Action::Run(Command::KeyboardShortcuts)),
	("pc:ctrl+alt+/", Action::Run(Command::KeyboardShortcuts)),
	("pc:ctrl+shift+f2", Action::Run(Command::OpenConfig)),
	("pc:ctrl+shift+f5", Action::Run(Command::ReloadConfig)),
	("apple:cmd+q", Action::Run(Command::Quit)),
	("pc:alt+f4", Action::Run(Command::Quit)),
	("apple:cmd+o", Action::Run(Command::OpenFile)),
	("apple:cmd+p", Action::Run(Command::OpenFile)),
	("apple:shift+cmd+o", Action::Run(Command::DocumentSymbols)),
	("pc:ctrl+alt+shift+o", Action::Run(Command::DocumentSymbols)),
	("apple:shift+cmd+o", Action::Run(Command::OpenDatabaseReadOnly)),
	// DB4S's Ctrl+Shift+O splits down on PCs (Windows Terminal's).
	("pc:ctrl+alt+shift+o", Action::Run(Command::OpenDatabaseReadOnly)),
	("pc:ctrl+f12", Action::Run(Command::OpenFile)),
	// VS Code's Find in Files. PCs' Ctrl+Shift+F finds in the pane (⌘F's
	// chord there): Ctrl+Alt+Shift+F searches the project.
	("apple:shift+cmd+f", Action::Run(Command::SearchProject)),
	("pc:ctrl+alt+shift+f", Action::Run(Command::SearchProject)),
	("apple:shift+cmd+h", Action::Run(Command::ReplaceInProject)),
	("pc:ctrl+alt+shift+h", Action::Run(Command::ReplaceInProject)),
	("alt+shift+f", Action::Run(Command::FormatDocument)),
	("alt+cmd+n", Action::Run(Command::NewNote)),
	("cmd+z", Action::Run(Command::ReopenNote)),
	// Save keeps ⌘ on Ctrl as the editors' chords do: Ctrl+S, as in every
	// PC editor (Ctrl+Shift+S pastes the selection in a terminal). Plain
	// Ctrl+S reaches the program elsewhere (XOFF).
	("apple:cmd+s", Action::Run(Command::Save)),
	("pc:ctrl+s", Action::Run(Command::Save)),
	("apple:shift+cmd+s", Action::Run(Command::ToggleTabOrientation)),
	("pc:ctrl+shift+\\", Action::Run(Command::ToggleTabOrientation)),
	// ⌘B is a new branch in a git block and bold in a Markdown view or a
	// SQLite sheet; elsewhere it hides or shows the vertical tab column
	// (cmux's and VS Code's sidebar key). PCs leave Ctrl+B to the program
	// and Ctrl+Shift+B opens a browser block: the column takes Ctrl+Alt+Shift
	// beside its orientation's Ctrl+Shift+\.
	("apple:cmd+b", Action::Git(GitKey::NewBranch)),
	("apple:cmd+b", Action::Markdown(MarkdownChord::Bold)),
	("apple:cmd+b", Action::Sqlite(SqliteChord::Browse(sqlite::browse::Key::Bold))),
	("apple:cmd+b", Action::Run(Command::Sidebar)),
	("pc:ctrl+alt+shift+\\", Action::Run(Command::Sidebar)),
	// ⌘J puts the widget bar away or shows it again (VS Code's and Zed's
	// key for the panel along the foot). PCs leave Ctrl+J to the program (a
	// line feed) and Ctrl+Shift+J switches host: Ctrl+Alt+Shift+J, as the
	// sidebar's Ctrl+Alt+Shift+\.
	("apple:cmd+j", Action::Run(Command::WidgetBar)),
	("pc:ctrl+alt+shift+j", Action::Run(Command::WidgetBar)),
	("alt+shift+cmd+s", Action::Run(Command::SaveAs)),
	// ⌘E as a view's chord keeps ⌘ on Ctrl: Ctrl+E, Obsidian's reading view
	// key (Ctrl+Shift+E shows the Files pane, as VS Code's Explorer).
	("apple:cmd+e", Action::Run(Command::ToggleSource)),
	("pc:ctrl+e", Action::Run(Command::ToggleSource)),
	// omp's ⌃G (its draft in `$EDITOR`) opens the draft in Tern's editor
	// where a composer holds one, and puts it back from there; a text
	// view's ⌃G goes to a line.
	("ctrl+g", Action::Run(Command::EditDraft)),
	// ⌘. moves the keyboard into an omp chat's glance (its tray); PCs take
	// Ctrl+Alt+. (Ctrl+Shift+. moves the tab).
	("apple:cmd+.", Action::Run(Command::FocusGlance)),
	("pc:ctrl+alt+.", Action::Run(Command::FocusGlance)),
	("ctrl+g", Action::Run(Command::GoToLine)),
	("alt+z", Action::Run(Command::ToggleWrap)),
	("apple:ctrl+minus", Action::Run(Command::NavigateBack)),
	("apple:ctrl+shift+minus", Action::Run(Command::NavigateForward)),
	("pc:alt+left", Action::Run(Command::NavigateBack)),
	("pc:alt+right", Action::Run(Command::NavigateForward)),
	// Cursor's ⌘L adds the selection to its chat; ⌘L selects the line here.
	("alt+cmd+l", Action::Run(Command::SendSelectionToAgent)),
	// Inline AI Edit: ⌘K is Tern's global Command Palette, so ⌘I / Ctrl+I
	// (Cursor/Zed alternate, scoped to code views) opens the inline assistant.
	("apple:cmd+i", Action::Run(Command::InlineAiEdit)),
	("pc:ctrl+i", Action::Run(Command::InlineAiEdit)),
	// Trigger ghost-text edit prediction manually at the primary caret.
	("alt+\\", Action::Run(Command::TriggerEditPrediction)),
	("alt+f5", Action::Run(Command::NextChange)),
	("alt+shift+f5", Action::Run(Command::PrevChange)),
	// LSP code intelligence keys in code views.
	("f8", Action::Run(Command::LspNextDiagnostic)),
	("shift+f8", Action::Run(Command::LspPrevDiagnostic)),
	("f2", Action::Run(Command::LspRenameSymbol)),
	("shift+f12", Action::Run(Command::LspFindReferences)),
	("apple:cmd+.", Action::Run(Command::LspCodeActions)),
	("pc:ctrl+.", Action::Run(Command::LspCodeActions)),
	("ctrl+space", Action::Run(Command::LspTriggerCompletion)),
	("alt+k", Action::Run(Command::LspHover)),
	// Git keys, in a git block or the Files pane's Changes and Refs tabs.
	// Undo, redo, back and forward take the PC's own keys there (Ctrl
	// chords reach no program in a git block); back and forward are VS
	// Code's, as ⌘[ ⌘] step through panes. ⌘B is above, with the sidebar.
	("pc:ctrl+b", Action::Git(GitKey::NewBranch)),
	("apple:cmd+z", Action::Git(GitKey::Undo)),
	("pc:ctrl+z", Action::Git(GitKey::Undo)),
	("apple:shift+cmd+z", Action::Git(GitKey::Redo)),
	("pc:ctrl+y", Action::Git(GitKey::Redo)),
	("apple:ctrl+minus", Action::Git(GitKey::Back)),
	("pc:alt+left", Action::Git(GitKey::Back)),
	("apple:ctrl+shift+minus", Action::Git(GitKey::Forward)),
	("pc:alt+right", Action::Git(GitKey::Forward)),
	("j", Action::Git(GitKey::NextCommit)),
	("down", Action::Git(GitKey::NextCommit)),
	("k", Action::Git(GitKey::PrevCommit)),
	("up", Action::Git(GitKey::PrevCommit)),
	("shift+down", Action::Git(GitKey::FirstParent)),
	("shift+j", Action::Git(GitKey::FirstParent)),
	("shift+up", Action::Git(GitKey::FirstChild)),
	("shift+k", Action::Git(GitKey::FirstChild)),
	("alt+h", Action::Git(GitKey::FileHistory)),
	("h", Action::Git(GitKey::JumpHead)),
	("shift+h", Action::Git(GitKey::JumpUpstream)),
	("apple:cmd+home", Action::Git(GitKey::FirstCommit)),
	("pc:ctrl+home", Action::Git(GitKey::FirstCommit)),
	("apple:cmd+end", Action::Git(GitKey::LastCommit)),
	("pc:ctrl+end", Action::Git(GitKey::LastCommit)),
	("apple:cmd+l", Action::Git(GitKey::Fetch)),
	("pc:ctrl+l", Action::Git(GitKey::Fetch)),
	("space", Action::Git(GitKey::Peek)),
	("w", Action::Git(GitKey::Wrap)),
	("alt+z", Action::Git(GitKey::Wrap)),
	("w", Action::Git(GitKey::SelectWip)),
	("c", Action::Git(GitKey::Composer)),
	("apple:shift+cmd+m", Action::Git(GitKey::Composer)),
	("r", Action::Git(GitKey::Refresh)),
	("/", Action::Git(GitKey::FilterRefs)),
	("j", Action::Git(GitKey::NextLine)),
	("down", Action::Git(GitKey::NextLine)),
	("k", Action::Git(GitKey::PrevLine)),
	("up", Action::Git(GitKey::PrevLine)),
	("alt+down", Action::Git(GitKey::NextHunk)),
	("alt+up", Action::Git(GitKey::PrevHunk)),
	("ctrl+down", Action::Git(GitKey::NextHunk)),
	("ctrl+up", Action::Git(GitKey::PrevHunk)),
	("]", Action::Git(GitKey::NextFile)),
	("[", Action::Git(GitKey::PrevFile)),
	("b", Action::Git(GitKey::Whitespace)),
	("z", Action::Git(GitKey::ExpandContext)),
	("shift+z", Action::Git(GitKey::AllContext)),
	("e", Action::Git(GitKey::Edit)),
	("s", Action::Git(GitKey::Stage)),
	("u", Action::Git(GitKey::Stage)),
	("x", Action::Git(GitKey::DiscardLines)),
	("c", Action::Git(GitKey::Comment)),
	("v", Action::Git(GitKey::MarkReviewed)),
	("delete", Action::Git(GitKey::DiscardFile)),
	("backspace", Action::Git(GitKey::DiscardFile)),
	("apple:cmd+s", Action::Git(GitKey::SaveMerge)),
	("pc:ctrl+s", Action::Git(GitKey::SaveMerge)),
];

/// Bindings in display order: keys (one chord, or a sequence) with their
/// actions in priority order.
type Layer = Vec<(Vec<Shortcut>, Vec<Action>)>;

/// What a layer's entry keeps of the bindings of its own keys under it
/// ([`Keymap::over`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Under {
	/// Everything, after the block-scoped actions.
	Front,
	/// Nothing (`keybinds`).
	Dropped,
	/// The editor's and the blocks' own chords (a browser block's ⌘[ ⌘]
	/// too), ahead of its actions (presets).
	EditorKept,
}

/// Every binding: keys with their actions in priority order.
#[derive(Debug, Default)]
pub struct Keymap {
	/// The keyboard its keys are read on ([`Settings::keyboard`]).
	keyboard: Keyboard,
	/// Bound keys in display order: the user's first, then the preset's,
	/// then the defaults'.
	binds:    Layer,
	/// Index into `binds` by keys.
	index:    HashMap<Vec<Shortcut>, usize>,
	/// Every bound sequence's chords before its last: keys that wait for
	/// the next.
	prefixes: HashSet<Vec<Shortcut>>,
	/// The chords the user gave plugin commands of a built-in block.
	recorded: Vec<(Shortcut, Action)>,
	/// The plugin commands of a built-in block ([`native_scope`]), by name.
	native:   HashSet<String>,
}

impl Keymap {
	/// The preset and `plugin` shortcuts, without user overrides:
	/// what the Keyboard page resets to.
	pub fn defaults(settings: &Settings, plugin: &PluginKeys) -> Self {
		Self::layered(settings.keyboard(), settings, plugin, &BTreeMap::new()).0
	}

	/// The defaults with `settings`' preset, the plugins' binds `plugin`
	/// (chord, action name; [`plugin_layer`]) and `keybinds` over them, and
	/// a message for each `keybinds` entry (or action name) that does not
	/// parse or was left out.
	pub fn new(settings: &Settings, plugin: &PluginKeys) -> (Self, Vec<String>) {
		let _span = tracing::trace_span!("keymap_build").entered();
		Self::on(settings.keyboard(), settings, plugin)
	}

	/// [`Keymap::new`] for the modifiers `keyboard` reports.
	fn on(keyboard: Keyboard, settings: &Settings, plugin: &PluginKeys) -> (Self, Vec<String>) {
		Self::layered(keyboard, settings, plugin, &settings.keybinds)
	}

	fn layered(
		keyboard: Keyboard,
		settings: &Settings,
		plugin: &PluginKeys,
		keybinds: &BTreeMap<String, Binding>,
	) -> (Self, Vec<String>) {
		let mut errors = Vec::new();
		let mut map = Self::preset(keyboard, settings, &mut errors);
		map.native = plugin
			.scopes
			.iter()
			.filter(|(_, block)| native_scope(block))
			.map(|(name, _)| name.clone())
			.collect();
		if !plugin.binds.is_empty() {
			map.over(plugin_layer(keyboard, &map, plugin), Under::Dropped);
			if !plugin.scopes.is_empty() {
				map.over(scoped_layer(keyboard, &map, plugin), Under::Front);
			}
		}
		if !keybinds.is_empty() {
			let user = user_layer(&map, plugin, keybinds, &mut errors);
			map.recorded = user
				.iter()
				.filter_map(|(keys, actions)| {
					Some((<&[Shortcut; 1]>::try_from(&**keys).ok()?, actions))
				})
				.flat_map(|([chord], actions)| actions.iter().map(move |a| (chord, a)))
				.filter(|(_, action)| map.native_action(action))
				.map(|(chord, action)| (chord.clone(), action.clone()))
				.collect();
			let (scoped, plain): (Layer, Layer) = user.into_iter().partition(|(keys, actions)| {
				keys.len() == 1
					&& !actions.is_empty()
					&& actions.iter().all(|a| scoped_action(plugin, a))
			});
			map.over(plain, Under::Dropped);
			map.over(scoped, Under::Front);
		}
		// A plugin sequence can introduce a prefix just like a user's can.
		if !plugin.binds.is_empty() || !keybinds.is_empty() {
			map.send_prefixes();
		}
		(map, errors)
	}

	/// Whether the user gave any chord to a plugin's command of a built-in
	/// block.
	pub const fn has_recorded(&self) -> bool {
		!self.recorded.is_empty()
	}

	/// Whether `action` is a plugin's command of a built-in block.
	pub fn native_action(&self, action: &Action) -> bool {
		matches!(action, Action::Plugin(name) if self.native.contains(name.as_ref()))
	}

	/// Whether the user gave `chord` to `action`, a plugin's command of a
	/// built-in block: it comes before the block's own keys.
	pub fn recorded(&self, chord: &Shortcut, action: &Action) -> bool {
		self.recorded.iter().any(|(c, a)| c == chord && a == action)
	}

	/// tmux's `send-prefix` for every key that starts sequences: pressed
	/// twice it reaches the terminal's program as its control byte (⌃A
	/// twice sends ⌃A), unless that pair is bound or unbound itself.
	fn send_prefixes(&mut self) {
		let keyboard = self.keyboard;
		let mut prefixes: Vec<&Vec<Shortcut>> = self
			.prefixes
			.iter()
			.filter(|keys| keys.len() == 1)
			.collect();
		// In a stable order: the bindings show in it.
		prefixes.sort_by_key(|keys| keys[0].to_string());
		let sends: Layer = prefixes
			.into_iter()
			.filter_map(|keys| {
				let twice = vec![keys[0].clone(), keys[0].clone()];
				if self.index.contains_key(&twice) {
					return None;
				}
				let byte = control(&physical(keyboard, &keys[0]))?;
				Some((twice, vec![Action::Send(Cow::Owned(vec![byte]))]))
			})
			.collect();
		for (keys, actions) in sends {
			self.index.insert(keys.clone(), self.binds.len());
			self.binds.push((keys, actions));
		}
	}

	/// Built-in bindings and the preset on `keyboard`; a bad
	/// prefix adds its message to `errors`.
	fn preset(keyboard: Keyboard, settings: &Settings, errors: &mut Vec<String>) -> Self {
		let spelled = prefix_spelled(keyboard, settings, errors);
		let prefix = keybind_chord(keyboard, spelled).expect("the prefix parses");
		let parse = |keys: &str| vec![keys.parse::<Shortcut>().expect("default shortcuts parse")];
		let defaults = DEFAULTS.iter().filter_map(|(keys, action)| {
			Some((default_keys(keyboard, keys, &prefix, Scope::Tern)?, action.clone()))
		});
		let editor = CodeChord::DEFAULTS
			.iter()
			.map(|&(k, c)| (parse(k), Action::Code(c)));
		let markdown = MarkdownChord::DEFAULTS
			.iter()
			.map(|&(k, c)| (parse(k), Action::Markdown(c)));
		let sqlite = SqliteChord::DEFAULTS.iter().filter_map(|&(keys, chord)| {
			Some((default_keys(keyboard, keys, &prefix, Scope::View)?, Action::Sqlite(chord)))
		});
		let notebook = NotebookChord::DEFAULTS.iter().filter_map(|&(keys, chord)| {
			Some((default_keys(keyboard, keys, &prefix, Scope::View)?, Action::Notebook(chord)))
		});
		let board = BoardChord::DEFAULTS.iter().filter_map(|&(keys, chord)| {
			Some((default_keys(keyboard, keys, &prefix, Scope::View)?, Action::Board(chord)))
		});
		let canvas = canvas::defaults().filter_map(|(keys, chord)| {
			Some((default_keys(keyboard, keys, &prefix, Scope::View)?, Action::Canvas(chord)))
		});
		let disasm = DisasmChord::DEFAULTS.iter().filter_map(|&(keys, chord)| {
			Some((default_keys(keyboard, keys, &prefix, Scope::View)?, Action::Disasm(chord)))
		});
		let mut map = Self { keyboard, ..Self::default() };
		// A key's first action that applies runs: the notebook's chords apply
		// only in notebook blocks (in their mode), so they go before the
		// editor's on the keys both bind (⇥ completes, ⇧⇥ inspects, ⌘⏎ runs
		// in a cell's editor, as in Jupyter). The board's and the canvas's
		// apply only in their blocks outside their fields, so they go first
		// on every key they share (⌘Z undoes a board or canvas change there
		// before reopening a note, ⌘D duplicates shapes before splitting),
		// but their keys come last in display order: a block's chord never
		// changes which keys show for an action elsewhere (Ctrl+G stays
		// behind F3 for the editor's Find Next on PCs).
		let mut rows = layer(
			defaults
				.chain(notebook)
				.chain(editor)
				.chain(markdown)
				.chain(sqlite)
				.chain(board)
				.chain(canvas)
				.chain(disasm),
		);
		for (_, actions) in &mut rows {
			actions.sort_by_key(|a| match a {
				Action::Board(_) | Action::Canvas(_) => 0,
				Action::Run(Command::NewFilesBlock) => 2,
				_ => 1,
			});
		}
		map.over(rows, Under::Dropped);
		for table in presets::tables(settings.keymap) {
			let rows = table.iter().flat_map(|&(keys, name)| {
				let Some(keys) = default_keys(keyboard, keys, &prefix, Scope::Tern) else {
					return Vec::new();
				};
				let action: Action = name.parse().expect("preset actions parse");
				// A preset's copy or paste key also copies or pastes where
				// text is edited (editors, text fields), after its own
				// action, as Tern's defaults do: the editor's command
				// applies where the terminal's does not.
				let edit = match action {
					Action::Run(Command::Copy) => Some(EditCommand::Copy),
					Action::Run(Command::Paste) => Some(EditCommand::Paste),
					_ => None,
				};
				let mut rows = vec![(keys.clone(), action)];
				rows.extend(edit.map(|command| (keys, Action::Edit(command))));
				rows
			});
			map.over(layer(rows), Under::EditorKept);
		}
		map.send_prefixes();
		map
	}

	/// Lays `layer` over the bindings. `Front` keeps every fallback;
	/// other layers replace conflicting chords and sequences.
	fn over(&mut self, mut layer: Layer, under: Under) {
		if layer.is_empty() {
			return;
		}
		if under == Under::Front {
			layer.retain_mut(|(keys, actions)| {
				// A press may try a physical key before its character.
				let mut matched = false;
				for (other, below) in &mut self.binds {
					if other.len() == keys.len() && takes(keys, false, other) {
						below.retain(|a| !actions.contains(a));
						below.splice(..0, actions.iter().cloned());
						matched = true;
					}
				}
				!matched
			});
			if layer.is_empty() {
				return;
			}
		}
		let mut lower = std::mem::take(&mut self.binds);
		if under == Under::EditorKept {
			for (keys, actions) in &mut layer {
				let Some((_, below)) = lower.iter().find(|(k, _)| k == keys) else {
					continue;
				};
				let mut kept: Vec<Action> = below
					.iter()
					.filter(|a| {
						matches!(
							a,
							Action::Code(_)
								| Action::Markdown(_)
								| Action::Sqlite(_)
								| Action::Notebook(_)
								| Action::Board(_)
								| Action::Canvas(_)
								| Action::Disasm(_)
								| Action::Browser(_)
						) && !actions.contains(a)
					})
					.cloned()
					.collect();
				kept.append(actions);
				*actions = kept;
			}
		}
		if under != Under::Front {
			lower.retain(|(below, _)| {
				!layer
					.iter()
					.any(|(keys, a)| takes(keys, !a.is_empty(), below))
			});
		}
		layer.append(&mut lower);
		self.binds = layer;
		self.index = self
			.binds
			.iter()
			.enumerate()
			.map(|(i, (keys, _))| (keys.clone(), i))
			.collect();
		self.prefixes = self
			.binds
			.iter()
			.filter(|(_, actions)| !actions.is_empty())
			.flat_map(|(keys, _)| (1..keys.len()).map(|n| keys[..n].to_vec()))
			.collect();
	}

	/// `keys`' actions in priority order (empty when unbound).
	pub fn get(&self, keys: &[Shortcut]) -> &[Action] {
		self.index.get(keys).map_or(&[], |&i| &self.binds[i].1)
	}

	/// Whether `keys` are unbound on purpose (`unbind` or `[]` in
	/// `keybinds`, a preset's or a plugin's), so they reach the program even
	/// where a view would take them itself.
	pub fn unbinds(&self, keys: &[Shortcut]) -> bool {
		self
			.index
			.get(keys)
			.is_some_and(|&i| self.binds[i].1.is_empty())
	}

	/// Whether `keys` start a bound sequence, so a press of them waits for
	/// the next key.
	pub fn starts(&self, keys: &[Shortcut]) -> bool {
		self.prefixes.contains(keys)
	}

	/// A scoped shortcut must leave every sequence intact, including
	/// prefixes on a physical key that also matches its character.
	pub(super) fn scoped_chord(&self, keys: &[Shortcut]) -> bool {
		keys.len() == 1
			&& !self
				.prefixes
				.iter()
				.any(|prefix| takes(keys, false, prefix))
	}

	/// Every bound key with its actions, in display order.
	pub fn binds(&self) -> &[(Vec<Shortcut>, Vec<Action>)] {
		&self.binds
	}

	/// The keys bound to `action`, the ones to show first first.
	pub fn keys<'a>(&'a self, action: &'a Action) -> impl Iterator<Item = &'a [Shortcut]> + 'a {
		self
			.binds
			.iter()
			.filter(move |(_, a)| a.contains(action))
			.map(|(keys, _)| keys.as_slice())
	}
}

/// [`Settings::keymap_prefix`] where it names one chord on `keyboard`, else
/// the default, with a message in `errors`.
fn prefix_spelled<'a>(
	keyboard: Keyboard,
	settings: &'a Settings,
	errors: &mut Vec<String>,
) -> &'a str {
	let spelled = settings.keymap_prefix.as_str();
	match keybind_keys(keyboard, spelled).as_deref() {
		Ok([chord]) if chord.tapped().is_none() => return spelled,
		Ok([_]) => errors.push(tr!(
			"stage.keymap.keymap_prefix_is_a_modifier_alone",
			spelled = AsRef::<str>::as_ref(&spelled),
		)),
		Ok(_) => errors.push(tr!(
			"stage.keymap.keymap_prefix_is_a_sequence",
			spelled = AsRef::<str>::as_ref(&spelled),
		)),
		Err(err) => errors.push(format!("`keymap_prefix`: {err}")),
	}
	DEFAULT_PREFIX
}

/// The prefix tmux's table follows on `settings`' keyboard
/// ([`Settings::keymap_prefix`], or the default where that names no chord).
pub fn prefix(settings: &Settings) -> Shortcut {
	let keyboard = settings.keyboard();
	let spelled = prefix_spelled(keyboard, settings, &mut Vec::new());
	keybind_chord(keyboard, spelled).expect("the prefix parses")
}

/// A system-wide hotkey setting spelled `spelled` ([`Settings::global_hotkey`],
/// [`Settings::quick_hotkey`]) as the system sees its keys: `None` while
/// unset, else its chord or why it names none. It is spelled as `keybinds`
/// are (on PCs `ctrl` is the Ctrl key, `cmd` the Windows key), which is
/// what Windows sees; a Mac with Ctrl and ⌘ swapped sees them swapped, as
/// Tern's own keys do.
pub fn hotkey(settings: &Settings, spelled: &str) -> Option<Result<Shortcut, String>> {
	let keyboard = settings.keyboard();
	Some(hotkey_chord(settings, spelled)?.map(|chord| {
		if matches!(keyboard, Keyboard::Swapped) {
			chord
		} else {
			physical(keyboard, &chord)
		}
	}))
}

/// A hotkey setting spelled `spelled` as its host reports the chord (what
/// [`caps`] shows), or why it names none; `None` while unset ([`hotkey`]).
pub fn hotkey_chord(settings: &Settings, spelled: &str) -> Option<Result<Shortcut, String>> {
	let spelled = spelled.trim();
	if spelled.is_empty() {
		return None;
	}
	Some(match keybind_keys(settings.keyboard(), spelled).as_deref() {
		Ok([chord]) if chord.tapped().is_none() => Ok(chord.clone()),
		Ok([_]) => {
			Err(tr!("stage.keymap.is_a_modifier_alone", spelled = AsRef::<str>::as_ref(&spelled),))
		},
		Ok(_) => Err(tr!("stage.keymap.is_a_sequence", spelled = AsRef::<str>::as_ref(&spelled))),
		Err(err) => Err(format!("`{spelled}`: {err}")),
	})
}

/// A key of [`Settings::extra_keys`] spelled `spelled` (a chord or a
/// `>`-joined sequence, as `keybinds` spell keys) as its host reports the
/// chords, which the key row presses in turn, or why it names none: it
/// does not parse, or it taps a modifier alone, which no key press is.
pub fn extra_key(settings: &Settings, spelled: &str) -> Result<Vec<Shortcut>, String> {
	let keys = keybind_keys(settings.keyboard(), spelled.trim())
		.map_err(|err| format!("`{spelled}`: {err}"))?;
	if keys.iter().any(|chord| chord.tapped().is_some()) {
		return Err(tr!(
			"stage.keymap.is_a_modifier_alone",
			spelled = AsRef::<str>::as_ref(&spelled),
		));
	}
	Ok(keys)
}

/// The keyboard the keymap in effect is read on.
pub fn keyboard() -> Keyboard {
	current().keyboard
}

/// `keys` as `settings.json` spells them on the keyboard in effect
/// (`ctrl+b>%`).
pub fn spelled(keys: &[Shortcut]) -> String {
	keybind_name(keyboard(), keys)
}

/// Whether an entry of `keys` (running something: `runs`) takes the
/// binding of `below` from a layer under it: its own keys, a sequence they
/// start, or, when it runs something, a chord that starts it. Chords that
/// are one press ([`same_press`]) count as the same: binding Ctrl+Shift+1
/// takes the default `ctrl+shift+digit_1` too, which a press would
/// otherwise match first.
fn takes(keys: &[Shortcut], runs: bool, below: &[Shortcut]) -> bool {
	let starts = |long: &[Shortcut], short: &[Shortcut]| {
		long.len() >= short.len() && long.iter().zip(short).all(|(a, b)| same_press(a, b))
	};
	starts(below, keys) || (runs && starts(keys, below))
}

/// Whether chords `a` and `b` name one press: equal, or the same modifiers
/// on a physical key (`digit_1`) and on the character that key types on a
/// US keyboard (`1`), both of which [`Shortcut::pressed`] reads a press of
/// it as.
fn same_press(a: &Shortcut, b: &Shortcut) -> bool {
	if a == b {
		return true;
	}
	match (a.key, b.key) {
		(Key::Other(code), Key::Char(c)) | (Key::Char(c), Key::Other(code)) => {
			a.mods == b.mods && Physical { code, unshifted: None }.us() == Some(c)
		},
		_ => false,
	}
}

/// `rows` as one layer: the actions of the same keys gathered on the first
/// row's entry, in order.
fn layer(rows: impl Iterator<Item = (Vec<Shortcut>, Action)>) -> Layer {
	let mut layer = Layer::new();
	let mut index: HashMap<Vec<Shortcut>, usize> = HashMap::new();
	for (keys, action) in rows {
		let i = *index.entry(keys).or_insert_with_key(|keys| {
			layer.push((keys.clone(), Vec::new()));
			layer.len() - 1
		});
		let actions = &mut layer[i].1;
		if !actions.contains(&action) {
			actions.push(action);
		}
	}
	layer
}

/// Whether `block`, the scope of a plugin command, names a built-in pane
/// kind. Plugin blocks always hold a `.` (`<plugin>.<block>`).
pub fn native_scope(block: &str) -> bool {
	matches!(block, "git" | "file")
}

fn scoped_action(plugin: &PluginKeys, action: &Action) -> bool {
	matches!(action, Action::Plugin(name) if plugin.scopes.contains_key(name.as_ref()))
}

fn plugin_binding(
	keyboard: Keyboard,
	spelled: &str,
	name: &str,
) -> Option<(Vec<Shortcut>, Action)> {
	let keys = keybind_keys(keyboard, spelled)
		.inspect_err(|err| tracing::warn!(keys = spelled, %err, "plugin bind left out"))
		.ok()?;
	let action = name
		.parse::<Action>()
		.inspect_err(|err| tracing::warn!(keys = spelled, %err, "plugin bind left out"))
		.ok()?;
	Some((keys, action))
}

fn scoped_layer(keyboard: Keyboard, map: &Keymap, plugin: &PluginKeys) -> Layer {
	layer(plugin.binds.iter().filter_map(|(spelled, name)| {
		let scope = plugin.scopes.get(name)?;
		let (keys, action) = plugin_binding(keyboard, spelled, name)?;
		if keys.len() > 1 {
			tracing::warn!(
				keys = spelled,
				action = name,
				"scoped plugin bind left out: a block-scoped bind is one chord"
			);
			return None;
		}
		if !map.scoped_chord(&keys) {
			tracing::warn!(
				keys = spelled,
				action = name,
				"scoped plugin bind left out: it starts a bound sequence"
			);
			return None;
		}
		if native_scope(scope) {
			// The pane's own single keys and typing never reach the keymap,
			// so a default without ⌘ (Ctrl on PCs) could take them. Its own
			// ⌘ keys outside the keymap (rendered Markdown's ⌘⌥0) come first
			// while the key is dispatched (`keys::KeyContext::yields`).
			if !keys.iter().all(|chord| chord.mods.primary) {
				tracing::warn!(
					keys = spelled,
					action = name,
					"scoped plugin bind left out: a key in a built-in pane needs cmd (ctrl on PC \
					 keyboards)"
				);
				return None;
			}
			let taken = map.binds().iter().any(|(below, actions)| {
				actions.iter().any(|a| !matches!(a, Action::Plugin(_))) && takes(&keys, true, below)
			});
			// The text system's keys come after the keymap, which has none of
			// them (Ctrl+← on PCs).
			let edits = keys
				.iter()
				.any(|chord| stencil_platform::edits_text(chord.key, chord.mods, keyboard.keymap()));
			if taken || edits {
				tracing::warn!(
					keys = spelled,
					action = name,
					"scoped plugin bind left out: Tern binds these keys"
				);
				return None;
			}
		}
		Some((keys, action))
	}))
}

/// The plugins' binds (chord, action name) as a layer over `preset` (the
/// defaults and the preset): a row is left out, with a warning, when its
/// keys or action do not parse, when the preset already binds its keys, or
/// when they start or are started by one of its sequences. Plugins only
/// add keys; the user's `keybinds` go over them.
fn plugin_layer(keyboard: Keyboard, preset: &Keymap, plugin: &PluginKeys) -> Layer {
	let rows = plugin.binds.iter().filter_map(|(spelled, name)| {
		if plugin.scopes.contains_key(name) {
			return None;
		}
		let (keys, action) = plugin_binding(keyboard, spelled, name)?;
		let taken = preset
			.binds()
			.iter()
			.any(|(below, actions)| !actions.is_empty() && takes(&keys, true, below));
		if taken {
			tracing::warn!(
				keys = spelled,
				action = name,
				"plugin bind left out: the preset binds these keys"
			);
			return None;
		}
		Some((keys, action))
	});
	layer(rows)
}

/// Takes the actions that run in a plugin's block off the chord the user
/// `spelled`, with a message in `errors` for each.
fn remove_scoped(
	plugin: &PluginKeys,
	spelled: &str,
	actions: &mut Vec<Action>,
	errors: &mut Vec<String>,
) {
	actions.retain(|action| {
		if !scoped_action(plugin, action) {
			return true;
		}
		errors.push(tr!(
			"stage.keymap.scoped_needs_one_chord",
			spelled = spelled,
			name = action.to_string().as_str(),
		));
		false
	});
}

/// `keybinds` as a layer, with a message in `errors` for each entry or
/// action left out: keys or names that do not parse, editor chords on a
/// sequence (the views run them, a press at a time), and a chord bound
/// beside sequences it starts.
fn user_layer(
	map: &Keymap,
	plugin: &PluginKeys,
	keybinds: &BTreeMap<String, Binding>,
	errors: &mut Vec<String>,
) -> Layer {
	let mut layer = Layer::new();
	let mut names: Vec<&str> = Vec::new();
	for (spelled, binding) in keybinds {
		let keys = match keybind_keys(map.keyboard, spelled) {
			Ok(keys) => keys,
			Err(err) => {
				errors.push(format!("`{spelled}`: {err}"));
				continue;
			},
		};
		let mut actions: Vec<Action> = binding
			.actions()
			.iter()
			.filter(|name| name.as_str() != "unbind")
			.filter_map(|name| {
				let action = name
					.parse::<Action>()
					.map_err(|err| errors.push(format!("`{spelled}`: {err}")))
					.ok()?;
				if keys.len() > 1 && matches!(action, Action::Code(_) | Action::Markdown(_)) {
					errors.push(tr!(
						"stage.keymap.runs_on_one_chord_not_a_sequence",
						spelled = AsRef::<str>::as_ref(&spelled),
						name = AsRef::<str>::as_ref(&name),
					));
					return None;
				}
				Some(action)
			})
			.collect();
		// An absent plugin must not take a key or suppress a shorter
		// binding as the prefix of an unavailable sequence.
		if !actions.is_empty()
			&& actions
				.iter()
				.all(|a| matches!(a, Action::Plugin(name) if !plugin.actions.contains(name.as_ref())))
		{
			continue;
		}
		if actions.iter().any(|a| scoped_action(plugin, a)) && !map.scoped_chord(&keys) {
			remove_scoped(plugin, spelled, &mut actions, errors);
			if actions.is_empty() {
				continue;
			}
		}
		layer.push((keys, actions));
		names.push(spelled);
	}
	let starts: Vec<bool> = layer
		.iter()
		.map(|(keys, actions)| {
			let scoped = actions.iter().any(|a| scoped_action(plugin, a));
			!actions.is_empty()
				&& layer.iter().any(|(k, a)| {
					!a.is_empty()
						&& k.len() > keys.len()
						&& (k.starts_with(keys) || (scoped && takes(keys, false, k)))
				})
		})
		.collect();
	let mut kept = Layer::new();
	for ((mut entry, starts), spelled) in layer.into_iter().zip(starts).zip(names) {
		if starts {
			remove_scoped(plugin, spelled, &mut entry.1, errors);
			if entry.1.is_empty() {
				continue;
			}
			errors.push(tr!(
				"stage.keymap.starts_sequences_so_it_waits_for_their",
				spelled = AsRef::<str>::as_ref(&spelled),
			));
		} else {
			kept.push(entry);
		}
	}
	kept
}

/// The byte a terminal sends for `chord` when it is Ctrl and one key that
/// has a control code (⌃A–⌃Z, ⌃Space, ⌃[ ⌃\ ⌃] ⌃^ ⌃_), as tmux's
/// `send-prefix` does.
const fn control(chord: &Shortcut) -> Option<u8> {
	let m = chord.mods;
	if !m.secondary || m.alt || m.shift || m.primary {
		return None;
	}
	match chord.key {
		Key::Space => Some(0),
		Key::Char(c @ 'a'..='z') => Some(c as u8 - b'a' + 1),
		Key::Char(c @ ('[' | '\\' | ']' | '^' | '_')) => Some(c as u8 & 0x1f),
		_ => None,
	}
}

/// The chords of `keys`, `>`-joined (`ctrl+b>%`). A `>` is the `>` key
/// where it starts the keys or a chord, or follows a `+` (`ctrl+b>>`,
/// `ctrl+>`).
fn split(keys: &str) -> Vec<&str> {
	let mut chords = Vec::new();
	let mut start = 0;
	for (i, c) in keys.char_indices() {
		let chord = &keys[start..i];
		if c == '>' && !chord.is_empty() && !chord.ends_with('+') {
			chords.push(chord);
			start = i + 1;
		}
	}
	chords.push(&keys[start..]);
	chords
}

/// Where a default row's chords apply, which decides where its ⌘ lands on
/// PCs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
	/// Tern's own actions, which also run where a program has the keys: ⌘
	/// moves onto Ctrl+Shift so plain Ctrl chords stay the program's.
	Tern,
	/// A view's own chords (the SQLite block's), which run only where no
	/// program listens: ⌘ is plain Ctrl, as in DB4S and the editor.
	View,
}

/// A [`DEFAULTS`] or preset row's keys on `keyboard`; `None` where the row
/// is the other keyboard's. `prefix` stands for
/// [`Settings::keymap_prefix`]. `pc:` rows bind on PCs alone and name the
/// physical keys as `keybinds` does there ([`keybind_keys`]: `ctrl` is the
/// Ctrl key); `apple:` rows bind on Apple keyboards alone. The rest bind on
/// both: on PCs, whose hosts report Ctrl as `primary`, their ⌘ layer moves
/// onto Ctrl+Shift (keeping its ⌥) and ⌃ onto Ctrl, so plain Ctrl chords
/// stay the program's and the Windows key has no defaults; a
/// [`Scope::View`] row's ⌘ lands on plain Ctrl instead.
fn default_keys(
	keyboard: Keyboard,
	row: &str,
	prefix: &Shortcut,
	scope: Scope,
) -> Option<Vec<Shortcut>> {
	const PARSE: &str = "default shortcuts parse";
	let pc = keyboard.is_pc();
	let (only_pc, keys) = match (row.strip_prefix("pc:"), row.strip_prefix("apple:")) {
		(Some(keys), _) => (Some(true), keys),
		(_, Some(keys)) => (Some(false), keys),
		_ => (None, row),
	};
	if only_pc.is_some_and(|on| on != pc) {
		return None;
	}
	let chord = |spelled: &str| {
		if spelled == "prefix" {
			return prefix.clone();
		}
		if only_pc == Some(true) {
			return keybind_chord(keyboard, spelled).expect(PARSE);
		}
		let shortcut = spelled.parse::<Shortcut>().expect(PARSE);
		if !pc {
			return shortcut;
		}
		let Modifiers { shift, secondary, alt, primary, alt_right } = shortcut.mods;
		let shift = shift || (primary && scope == Scope::Tern);
		let mods =
			Modifiers { shift, secondary: false, alt, primary: secondary || primary, alt_right };
		Shortcut { mods, ..shortcut }
	};
	Some(split(keys).into_iter().map(chord).collect())
}

/// Why the keys a `keybinds` entry names do not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
enum KeysError {
	/// A chord does not.
	Chord(ShortcutError),
	/// Taps of a modifier alone and chords in one sequence, which could
	/// never run: taps follow only taps (`keys::Taps`).
	Mixed,
}

impl fmt::Display for KeysError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Chord(err) => err.fmt(f),
			Self::Mixed => f.write_str("a modifier alone goes only with modifiers alone"),
		}
	}
}

impl From<ShortcutError> for KeysError {
	fn from(err: ShortcutError) -> Self {
		Self::Chord(err)
	}
}

/// The keys a `keybinds` entry names on `keyboard`: chords `>`-joined
/// ([`split`]), each read by [`keybind_chord`], or modifier taps alone.
fn keybind_keys(keyboard: Keyboard, keys: &str) -> Result<Vec<Shortcut>, KeysError> {
	let keys: Vec<Shortcut> = split(keys)
		.into_iter()
		.map(|chord| keybind_chord(keyboard, chord))
		.collect::<Result<_, _>>()?;
	if mixed(&keys) {
		return Err(KeysError::Mixed);
	}
	Ok(keys)
}

/// Whether `keys` mix taps of a modifier alone with chords, which nothing
/// runs: taps follow only taps (`keys::Taps`). Recording refuses them.
pub fn mixed(keys: &[Shortcut]) -> bool {
	let taps = keys.iter().filter(|chord| chord.tapped().is_some()).count();
	taps > 0 && taps < keys.len()
}

/// The chord a `keybinds` chord names on `keyboard` ([`physical`]).
fn keybind_chord(keyboard: Keyboard, chord: &str) -> Result<Shortcut, ShortcutError> {
	Ok(physical(keyboard, &chord.parse()?))
}

/// `keys` as `keybinds` spells them on `keyboard` ([`keybind_keys`] reads
/// them back).
fn keybind_name(keyboard: Keyboard, keys: &[Shortcut]) -> String {
	let chords: Vec<String> = keys
		.iter()
		.map(|chord| physical(keyboard, chord).to_string())
		.collect();
	chords.join(">")
}

/// `chord` as `keybinds` names it on `keyboard`, from what its host
/// reports, or back. On PCs `ctrl` is the Ctrl key and `cmd`/`super`/`meta`
/// the Windows or Super key, as menu accelerators name them; their hosts
/// report the two the other way round, a tap of either too. The names are
/// the physical keys as Apple keyboards report them; between those and
/// `keyboard`'s report the two keys trade places or neither does, so one
/// mapping serves both ways.
fn physical(keyboard: Keyboard, chord: &Shortcut) -> Shortcut {
	let keymap = keyboard.keymap();
	let named = |mods: Modifiers| mods.physical(stencil_ui::Keymap::Apple).modifiers(keymap);
	chord
		.tapped()
		.and_then(|flag| Shortcut::tap(named(flag)))
		.unwrap_or_else(|| Shortcut { key: chord.key, mods: named(chord.mods) })
}

/// How `keys` read on the keyboard in effect, as keycaps: each chord's
/// ([`chord_caps`]: `⌃`, `⇧`, `T` on Apple keyboards, `Ctrl`, `Shift`, `T`
/// on PCs), [`Kbds::THEN`] between a sequence's chords.
pub fn caps(keys: &[Shortcut]) -> Vec<Cow<'static, str>> {
	caps_on(keyboard(), keys)
}

/// [`caps`] on `keyboard`.
fn caps_on(keyboard: Keyboard, keys: &[Shortcut]) -> Vec<Cow<'static, str>> {
	let Some((first, rest)) = keys.split_first() else {
		return Vec::new();
	};
	let mut caps = chord_caps(keyboard, first);
	for chord in rest {
		caps.push(Cow::Borrowed(Kbds::THEN));
		caps.extend(chord_caps(keyboard, chord));
	}
	caps
}

/// Whether `keyboard` labels keys by name as PCs do (`Ctrl`, `Shift`,
/// `+`-joined) rather than in macOS's glyphs (`⌃⇧T`). Web input follows
/// the browser, not the daemon. A Mac with Ctrl and ⌘ swapped still draws
/// its Ctrl key as ⌘.
pub(super) fn names_keys(keyboard: Keyboard) -> bool {
	match keyboard {
		Keyboard::Windows | Keyboard::Linux => true,
		Keyboard::Apple | Keyboard::Swapped => false,
		Keyboard::Web => stencil_kit::shortcut_keymap() == stencil_ui::Keymap::Pc,
	}
}

/// `shortcut` as keycaps on `keyboard`: macOS's glyphs in its order on
/// Apple keyboards, swapped ones too ([`Shortcut::caps`]: `⌃`, `⇧`, `T`);
/// on PCs ([`names_keys`]) the modifiers by name in Windows' order, Ctrl
/// for `primary` and Win (Linux: Super) for `secondary`, and named keys by
/// name (`Ctrl`, `Shift`, `Enter`). A tap shows its modifier (`⌘`, on PCs
/// `Ctrl`).
fn chord_caps(keyboard: Keyboard, shortcut: &Shortcut) -> Vec<Cow<'static, str>> {
	if let Some(flag) = shortcut.tapped() {
		return modifier_caps_on(keyboard, flag);
	}
	let mut caps = shortcut.caps();
	if !names_keys(keyboard) {
		return caps;
	}
	let key = pc_key(shortcut.key)
		.map(Cow::Borrowed)
		.or_else(|| caps.pop())
		.unwrap_or(Cow::Borrowed("?"));
	let m = shortcut.mods;
	let win = if keyboard == Keyboard::Windows {
		"Win"
	} else {
		"Super"
	};
	caps.clear();
	caps.extend(
		[(m.primary, "Ctrl"), (m.secondary, win), (m.alt, "Alt"), (m.shift, "Shift")]
			.into_iter()
			.filter_map(|(held, name)| held.then_some(Cow::Borrowed(name))),
	);
	caps.push(key);
	caps
}

/// Modifiers `mods` alone as one [`label`] on the keyboard in effect, as a
/// chord shows them: `⇧⌘` on Apple keyboards, `Ctrl+Shift` on PCs (where
/// `primary` is Ctrl).
pub fn modifier_label(mods: Modifiers) -> String {
	label(&modifier_caps_on(keyboard(), mods))
}

/// The keycaps of modifiers `mods` alone on `keyboard`.
fn modifier_caps_on(keyboard: Keyboard, mods: Modifiers) -> Vec<Cow<'static, str>> {
	let mut caps = chord_caps(keyboard, &Shortcut { key: Key::Char('a'), mods });
	caps.pop();
	caps
}

/// The key prose names for command `command` ([`action_label`]).
pub fn command_label(command: Command, usual: &str) -> String {
	action_label(&Action::Run(command), usual)
}

/// The key prose names for `action`: `usual` (a chord spelled as keybinds
/// are, `cmd+t`) when the keymap in effect runs the action by it, else the
/// first key it shows ([`shown_label`]), else "no key".
pub fn action_label(action: &Action, usual: &str) -> String {
	let keymap = current();
	let usual: Option<Shortcut> = usual.parse().ok();
	let keys = keymap
		.keys(action)
		.find(|keys| usual.as_ref().is_some_and(|u| *keys == [u.clone()]))
		.or_else(|| keymap.keys(action).next());
	keys.map_or_else(|| String::from("no key"), |keys| label(&caps(keys)))
}

/// A view's own fixed chord `spelled` as keybinds spell it (`cmd+shift+.`,
/// `meta` the Ctrl key on PCs) as this keyboard labels it: `⇧⌘.`,
/// `Ctrl+Shift+.`.
pub fn chord_label(spelled: &str) -> String {
	spelled
		.parse::<Shortcut>()
		.map_or_else(|_| spelled.to_owned(), |s| label(&caps(&[s])))
}

/// What PC keyboards call named key `key`; `None` where its keycap reads
/// the same (characters, arrows, Space, function keys).
const fn pc_key(key: Key) -> Option<&'static str> {
	Some(match key {
		Key::Enter => "Enter",
		Key::Escape => "Esc",
		Key::Tab => "Tab",
		Key::Backspace => "Backspace",
		Key::Delete => "Delete",
		Key::Home => "Home",
		Key::End => "End",
		Key::PageUp => "PgUp",
		Key::PageDown => "PgDn",
		_ => return None,
	})
}

/// The keycaps of the keys shown for `action` (the keymap's first), empty
/// when no key runs it.
pub fn shown_caps(action: &Action) -> Vec<Cow<'static, str>> {
	let keymap = current();
	keymap.keys(action).next().map_or_default(caps)
}

/// Keycaps ([`caps`]) as one label: each chord run together on Apple
/// keyboards (`⌃⇧T`), `+`-joined on PCs (`Ctrl+Shift+T`), a sequence's
/// chords spaced (`⌃B %`).
pub fn label(caps: &[Cow<'static, str>]) -> String {
	let map = if names_keys(keyboard()) {
		stencil_ui::Keymap::Pc
	} else {
		stencil_ui::Keymap::Apple
	};
	stencil_kit::caps_label(caps, map)
}

/// [`shown_caps`] as one [`label`]; empty when no key runs `action`.
pub fn shown_label(action: &Action) -> String {
	label(&shown_caps(action))
}

thread_local! {
	/// The keymap in effect on this (the UI) thread.
	static CURRENT: RefCell<Rc<Keymap>> =
		RefCell::new(Rc::new(Keymap::defaults(&Settings::default(), &PluginKeys::default())));
	/// The plugins' binds the keymap in effect layers ([`apply`]), which
	/// editing `keybinds` measures against.
	static PLUGIN: RefCell<Rc<PluginKeys>> = RefCell::default();
}

/// The plugins' binds in effect.
fn plugin_binds() -> Rc<PluginKeys> {
	PLUGIN.with(|p| Rc::clone(&p.borrow()))
}

/// The keymap in effect.
pub fn current() -> Rc<Keymap> {
	CURRENT.with(|k| Rc::clone(&k.borrow()))
}

/// Identity of an immutable keymap for retained shortcut hints. A weak
/// reference prevents address reuse without keeping the bindings themselves.
#[derive(Clone, Default)]
pub(super) struct Revision(std::rc::Weak<Keymap>);

impl PartialEq for Revision {
	fn eq(&self, other: &Self) -> bool {
		self.0.ptr_eq(&other.0)
	}
}

/// The bindings currently in effect, for comparison across renders.
pub(super) fn revision() -> Revision {
	CURRENT.with(|k| Revision(Rc::downgrade(&k.borrow())))
}

/// Puts the defaults with `settings`' preset, the plugins' binds `plugin`
/// and `keybinds` over them in effect; returns the `keybinds` entries that
/// do not parse or were left out ([`Keymap::new`]).
pub fn apply(settings: &Settings, plugin: &PluginKeys) -> Vec<String> {
	let (keymap, errors) = Keymap::new(settings, plugin);
	CURRENT.with(|k| *k.borrow_mut() = Rc::new(keymap));
	PLUGIN.with(|p| *p.borrow_mut() = Rc::new(plugin.clone()));
	errors
}

/// Binds `keys` to `action` (keeping fallbacks for a scoped command, and a
/// block's own tab navigation ahead of Tern's: [`keeps_block_tabs`]),
/// as recording them on the preferences page does;
/// returns what else they ran, and what the sequences they start or the chord
/// starting them ran, now unbound.
pub fn bind(settings: &mut Settings, keys: &[Shortcut], action: &Action) -> Vec<Action> {
	let plugin = plugin_binds();
	if scoped_action(&plugin, action) {
		let keyboard = settings.keyboard();
		let mut actions = vec![action.clone()];
		if let Some((_, binding)) = settings
			.keybinds
			.iter()
			.find(|(spelled, _)| keybind_keys(keyboard, spelled).is_ok_and(|other| other == keys))
		{
			actions.extend(
				binding
					.actions()
					.iter()
					.filter_map(|name| name.parse::<Action>().ok())
					.filter(|a| a != action),
			);
		}
		rebind(settings, keys, actions);
		return Vec::new();
	}
	let now = Keymap::new(settings, &plugin).0;
	let mut kept: Vec<Action> = Vec::new();
	let mut taken: Vec<Action> = Vec::new();
	for (other, actions) in now.binds() {
		if takes(keys, true, other) {
			let same = other.len() == keys.len();
			for a in actions {
				if a == action || kept.contains(a) || taken.contains(a) {
					continue;
				}
				if same && keeps_block_tabs(a, action) {
					kept.push(a.clone());
				} else {
					taken.push(a.clone());
				}
			}
		}
	}
	kept.push(action.clone());
	rebind(settings, keys, kept);
	taken
}

/// Recording the matching session command adds a fallback rather than
/// taking a browser or SQL editor's tab navigation away. Unrelated
/// rebindings still replace the chord.
fn keeps_block_tabs(below: &Action, action: &Action) -> bool {
	use sqlite::execute::Key as Sql;
	match action {
		Action::Run(Command::NextTab) => matches!(
			below,
			Action::Browser(BrowserKey::NextTab) | Action::Sqlite(SqliteChord::Execute(Sql::NextTab))
		),
		Action::Run(Command::PrevTab) => matches!(
			below,
			Action::Browser(BrowserKey::PrevTab)
				| Action::Sqlite(SqliteChord::Execute(Sql::PreviousTab))
		),
		_ => false,
	}
}

/// Takes `action` off `keys` in `settings`' `keybinds`; they keep running
/// whatever else they did.
pub fn unbind(settings: &mut Settings, keys: &[Shortcut], action: &Action) {
	let mut actions = Keymap::new(settings, &plugin_binds()).0.get(keys).to_vec();
	actions.retain(|a| a != action);
	rebind(settings, keys, actions);
}

/// Gives `action` its default keys (including the plugins' bindings) back
/// in `settings`' `keybinds` and takes it off every other: a default key of
/// it bound to something else since runs its defaults again.
pub fn reset(settings: &mut Settings, action: &Action) {
	let plugin = plugin_binds();
	let defaults = Keymap::defaults(settings, &plugin);
	let current = Keymap::new(settings, &plugin).0;
	let mut touched: Vec<&[Shortcut]> = Vec::new();
	for (keys, _) in current.binds().iter().chain(defaults.binds()) {
		let differs = current.get(keys).contains(action) != defaults.get(keys).contains(action);
		if differs && !touched.contains(&keys.as_slice()) {
			touched.push(keys);
		}
	}
	for keys in touched {
		let mut actions = defaults.get(keys).to_vec();
		if !actions.contains(action) {
			actions = current.get(keys).to_vec();
			actions.retain(|a| a != action);
		}
		rebind(settings, keys, actions);
	}
}

/// Whether "Clear all shortcuts" keeps `action` bound: the palette and
/// Settings (the way back to every command), quitting, the clipboard,
/// select all, and the keys that edit text or send bytes to a program.
fn essential(action: &Action) -> bool {
	matches!(
		action,
		Action::Palette
			| Action::Send(_)
			| Action::Edit(_)
			| Action::Run(
				Command::Preferences
					| Command::Quit
					| Command::Copy
					| Command::Paste
					| Command::SelectAll
			)
	)
}

/// Unbinds every key in `settings`' `keybinds` from all but its
/// [`essential`] actions: "Clear all shortcuts" in Settings › Keyboard.
pub fn clear_all(settings: &mut Settings) {
	let current = Keymap::new(settings, &plugin_binds()).0;
	for (keys, actions) in current.binds() {
		if actions.iter().all(essential) {
			continue;
		}
		let kept = actions.iter().filter(|a| essential(a)).cloned().collect();
		rebind(settings, keys, kept);
	}
}

/// Takes the entry of `spelled`'s keys out of `keybinds`, however it is
/// spelled there, so the keys run their defaults (the preset's and
/// plugins') again: what `cx.settings:reset` does.
///
/// # Errors
///
/// `spelled` names no keys on `keyboard`.
pub fn reset_keys(
	keybinds: &mut BTreeMap<String, Binding>,
	keyboard: Keyboard,
	spelled: &str,
) -> Result<(), String> {
	let keys = keybind_keys(keyboard, spelled).map_err(|err| format!("`{spelled}`: {err}"))?;
	keybinds.retain(|other, _| {
		keybind_keys(keyboard, other)
			.ok()
			.is_none_or(|other| other != keys)
	});
	Ok(())
}

/// Makes `keys` run `actions` in priority order (none: nothing, so they
/// reach the view or program) in `settings`' `keybinds`: their entry,
/// however spelled, is replaced, along with, when they run anything, the
/// entries they take ([`takes`]); it is dropped where the layers under it
/// run just that.
fn rebind(settings: &mut Settings, keys: &[Shortcut], actions: Vec<Action>) {
	let host = settings.keyboard();
	let runs = !actions.is_empty();
	settings.keybinds.retain(|spelled, _| {
		keybind_keys(host, spelled)
			.ok()
			.is_none_or(|other| other != keys && !(runs && takes(keys, true, &other)))
	});
	if Keymap::new(settings, &plugin_binds()).0.get(keys) == actions.as_slice() {
		return;
	}
	let mut names: Vec<String> = actions.iter().map(ToString::to_string).collect();
	let binding = match names.len() {
		1 => Binding::One(names.remove(0)),
		_ => Binding::Many(names),
	};
	settings.keybinds.insert(keybind_name(host, keys), binding);
}

#[cfg(test)]
mod tests {
	use stencil_ui::KeyPress;

	use super::*;
	use crate::settings::KeymapPreset;

	fn keys(s: &str) -> Vec<Shortcut> {
		split(s).into_iter().map(|c| c.parse().expect(s)).collect()
	}

	fn user(entries: &[(&str, Binding)]) -> Settings {
		let keybinds = entries
			.iter()
			.map(|(k, b)| ((*k).to_owned(), b.clone()))
			.collect();
		Settings { keybinds, ..Settings::default() }
	}

	fn one(name: &str) -> Binding {
		Binding::One(name.to_owned())
	}

	#[test]
	fn every_default_names_an_action_and_every_action_prints_its_name() {
		let (map, errors) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		assert!(errors.is_empty());
		for (_, actions) in map.binds() {
			for action in actions {
				assert_eq!(action.to_string().parse::<Action>().as_ref(), Ok(action));
			}
		}
		for command in Command::ALL {
			assert_eq!(Command::from_id(command.id()), Some(command), "{}", command.id());
		}
	}

	#[test]
	fn clear_all_keeps_only_the_essentials_and_undoes_by_restoring_keybinds() {
		let mut settings = Settings::default();
		clear_all(&mut settings);
		let map = Keymap::new(&settings, &PluginKeys::default()).0;
		assert!(
			map.binds()
				.iter()
				.all(|(_, actions)| actions.iter().all(essential))
		);
		assert!(map.keys(&Action::Palette).next().is_some());
		assert!(
			map.keys(&Action::Run(Command::Preferences))
				.next()
				.is_some()
		);
		assert!(map.keys(&Action::Run(Command::FocusFiles)).next().is_none());
		settings.keybinds.clear();
		let back = Keymap::new(&settings, &PluginKeys::default()).0;
		assert!(
			back
				.keys(&Action::Run(Command::FocusFiles))
				.next()
				.is_some()
		);
	}

	#[test]
	fn board_chords_come_first_on_the_keys_they_share() {
		// They apply only in a board block outside its fields, so ⌘Z undoes
		// a board change there and reopens a note or undoes text elsewhere.
		for keyboard in [Keyboard::Apple, Keyboard::Windows] {
			let (map, _) = Keymap::on(keyboard, &Settings::default(), &PluginKeys::default());
			let undo = if keyboard.is_pc() { "ctrl+z" } else { "cmd+z" };
			let undo = keybind_keys(keyboard, undo).expect("parses");
			assert_eq!(map.get(&undo).first(), Some(&Action::Board(BoardChord::Undo)));
		}
		let (map, _) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		let actions = map.get(&keys("cmd+z"));
		assert!(actions.contains(&Action::Run(Command::ReopenNote)), "{actions:?}");
		assert_eq!(map.get(&keys("j")).first(), Some(&Action::Board(BoardChord::Down)));
	}

	/// The first default action of `press` on an Apple keyboard, through
	/// its chords in order.
	fn first_of(press: &KeyPress) -> Option<Action> {
		first_on(Keyboard::Apple, press)
	}

	/// [`first_of`] on `keyboard`, past the SQLite, notebook and board
	/// blocks' chords (they apply only inside such a block, never where a
	/// program runs).
	fn first_on(keyboard: Keyboard, press: &KeyPress) -> Option<Action> {
		let (map, _) = Keymap::on(keyboard, &Settings::default(), &PluginKeys::default());
		Shortcut::pressed(press).find_map(|chord| {
			map.get(&[chord])
				.iter()
				.find(|a| {
					!matches!(
						a,
						Action::Sqlite(_)
							| Action::Notebook(_)
							| Action::Board(_)
							| Action::Canvas(_)
							| Action::Disasm(_)
					)
				})
				.cloned()
		})
	}

	/// A US keyboard's press of `key` (a character as typed, Shift applied)
	/// with `mods`.
	fn us_press(key: Key, mods: Modifiers) -> KeyPress {
		let physical = match key {
			Key::Char(c) => {
				let (code, unshifted) = Key::Char(c).us_physical();
				Physical { code, unshifted }
			},
			_ => Physical::default(),
		};
		KeyPress { key, mods, physical }
	}

	/// [`first_of`] a US keyboard's press of `key` with modifiers from flags
	/// ⇧ ⌃ ⌥ ⌘.
	#[expect(clippy::fn_params_excessive_bools, reason = "one flag per modifier key")]
	fn first(key: Key, shift: bool, ctrl: bool, alt: bool, meta: bool) -> Option<Action> {
		let mods = Modifiers { shift, secondary: ctrl, alt, primary: meta, alt_right: false };
		first_of(&us_press(key, mods))
	}

	/// Whether `action` applies only in a view of its own: the editor's
	/// chords, the git keys (in git blocks and the Files pane's git tabs),
	/// the browser keys and the SQLite, notebook and board blocks' chords.
	const fn in_view(action: &Action) -> bool {
		matches!(
			action,
			Action::Code(_)
				| Action::Markdown(_)
				| Action::Sqlite(_)
				| Action::Notebook(_)
				| Action::Board(_)
				| Action::Canvas(_)
				| Action::Disasm(_)
				| Action::Git(_)
				| Action::Browser(_)
		)
	}

	/// The first Tern action that applies everywhere ([`in_view`]) `map`
	/// runs for a US PC keyboard's press of `key` with physical ⇧, Ctrl, Alt
	/// and Win held, which PC hosts report with Ctrl as `primary` and Win as
	/// `secondary`.
	#[expect(clippy::fn_params_excessive_bools, reason = "one flag per modifier key")]
	fn pc(map: &Keymap, key: Key, shift: bool, ctrl: bool, alt: bool, win: bool) -> Option<Action> {
		let mods = Modifiers { shift, secondary: win, alt, primary: ctrl, alt_right: false };
		let press = us_press(key, mods);
		Shortcut::pressed(&press).find_map(|chord| {
			let actions = map.get(&[chord]);
			actions.iter().find(|a| !in_view(a)).cloned()
		})
	}

	#[expect(clippy::unnecessary_wraps, reason = "compared with `first`'s result as is")]
	fn run(c: Command) -> Option<Action> {
		Some(Action::Run(c))
	}

	#[test]
	fn other_layouts_reach_the_keys_by_their_own_character_or_position() {
		use stencil_ui::Code;
		let press = |key, mods, code, unshifted| KeyPress {
			key: Key::Char(key),
			mods,
			physical: Physical { code, unshifted: Some(unshifted) },
		};
		// Ctrl+Shift, as PC hosts report it.
		let cs = Modifiers { primary: true, shift: true, ..Modifiers::default() };
		let pc = |press: KeyPress| first_on(Keyboard::Windows, &press);
		// Turkish Q: Ctrl+Shift+3 types `^` (US ⇧6), Ctrl+Shift+4 `+` (US ⇧=),
		// Ctrl+Shift+0 `=`; the font keys are where US `=` and `-` are.
		assert_eq!(pc(press('^', cs, Code::Digit3, '3')), Some(Action::Tab(2)));
		assert_eq!(pc(press('+', cs, Code::Digit4, '4')), Some(Action::Tab(3)));
		assert_eq!(pc(press('=', cs, Code::Digit0, '0')), Some(Action::Tab(9)));
		assert_eq!(pc(press('_', cs, Code::Equal, '-')), Some(Action::Run(Command::FontUp)));
		assert_eq!(pc(press('?', cs, Code::Minus, '*')), Some(Action::Run(Command::FontDown)));
		// AZERTY: the digit row types `&` alone; ⌘ on it is still tab 1.
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		assert_eq!(first_of(&press('&', cmd, Code::Digit1, '&')), Some(Action::Tab(0)));
		// Russian: the letters read as their US keys, ⌘ on the key typing `е`
		// (US T) opens a tab (a browser block's own when focused),
		// `л` (US K) the palette, Ctrl+Shift+Е on PCs too.
		assert_eq!(
			first_of(&press('е', cmd, Code::KeyT, 'е')),
			Some(Action::Browser(BrowserKey::NewTab))
		);
		assert_eq!(first_of(&press('л', cmd, Code::KeyK, 'л')), Some(Action::Palette));
		assert_eq!(pc(press('Е', cs, Code::KeyT, 'е')), run(Command::NewTab));
		assert_eq!(pc(press('Ц', cs, Code::KeyW, 'ц')), run(Command::ClosePane));
	}

	#[test]
	fn kitty_chords_match_the_keys_own_character_on_pcs() {
		let (map, _) = Keymap::on(Keyboard::Linux, &Settings::default(), &PluginKeys::default());
		let cs = |key| pc(&map, key, true, true, false, false);
		assert_eq!(cs(Key::Char('t')), run(Command::NewTab));
		assert_eq!(cs(Key::Char('T')), run(Command::NewTab));
		assert_eq!(cs(Key::Char('>')), run(Command::MoveTabRight));
		assert_eq!(cs(Key::Char('+')), run(Command::FontUp));
		assert_eq!(cs(Key::Char('@')), Some(Action::Tab(1)));
		assert_eq!(cs(Key::Char('0')), Some(Action::Tab(9)));
		assert_eq!(cs(Key::Enter), run(Command::SplitRight));
		assert_eq!(cs(Key::Char('p')), Some(Action::Palette));
		assert_eq!(cs(Key::Up), run(Command::ParkedPanes));
		assert_eq!(cs(Key::Down), run(Command::ParkPane));
		// Where text is edited it selects a word, elsewhere it shows a tab.
		let left = keybind_keys(Keyboard::Linux, "ctrl+shift+left").expect("ctrl+shift+left");
		assert_eq!(map.get(&left), [
			Action::Edit(EditCommand::MoveWordLeft { extend: true }),
			Action::Run(Command::PrevTab)
		]);
		assert_eq!(pc(&map, Key::Left, true, true, true, false), Some(Action::Focus(Dir::Left)));
		assert_eq!(pc(&map, Key::Char('t'), true, true, true, false), run(Command::Rename));
		assert_eq!(pc(&map, Key::Char('u'), true, true, true, false), run(Command::ReopenClosedTab));
		assert_eq!(pc(&map, Key::Char('a'), true, true, true, false), run(Command::SelectAll));
		assert_eq!(pc(&map, Key::Char('f'), true, true, true, false), run(Command::SearchProject));
		assert_eq!(pc(&map, Key::Char('q'), true, true, true, false), None);
	}

	#[test]
	fn mac_chords_work_without_shadowing_their_neighbors() {
		let cmd = |key| first(key, false, false, false, true);
		let shift_cmd = |key| first(key, true, false, false, true);
		assert_eq!(cmd(Key::Char('3')), Some(Action::Tab(2)));
		assert_eq!(cmd(Key::Char('0')), run(Command::FontReset));
		assert_eq!(shift_cmd(Key::Char('D')), run(Command::SplitDown));
		assert_eq!(shift_cmd(Key::Char('S')), run(Command::ToggleTabOrientation));
		assert_eq!(first(Key::Char('l'), false, true, false, true), run(Command::NextLayout));
		assert_eq!(shift_cmd(Key::Char('G')), Some(Action::FindStep(false)));
		assert_eq!(cmd(Key::Char('g')), Some(Action::FindStep(true)));
		assert_eq!(cmd(Key::Char('p')), run(Command::OpenFile));
		assert_eq!(shift_cmd(Key::Char('F')), run(Command::SearchProject));
		assert_eq!(shift_cmd(Key::Char('P')), run(Command::ShowCommands));
		assert_eq!(shift_cmd(Key::Char('T')), run(Command::NewShellBlock));
		assert_eq!(first(Key::Char('T'), true, false, true, true), run(Command::ReopenClosedTab));
		assert_eq!(cmd(Key::Char('a')), run(Command::SelectAll));
		assert_eq!(first(Key::Char('p'), false, false, true, true), run(Command::InsertPath));
		assert_eq!(first(Key::Left, false, true, false, true), Some(Action::Resize(Dir::Left)));
		assert_eq!(first(Key::Left, true, false, true, true), run(Command::MovePane(Dir::Left)));
		assert_eq!(first(Key::Left, false, false, true, true), Some(Action::Focus(Dir::Left)));
		// ⌘← ⌘→ ⌘⌫ are bound as text, which the grid never encodes as a
		// kitty keyboard protocol ⌘ chord.
		let text = |bytes: &'static [u8]| Some(Action::Send(Cow::Borrowed(bytes)));
		assert_eq!(cmd(Key::Left), text(b"\x01"));
		assert_eq!(cmd(Key::Right), text(b"\x05"));
		assert_eq!(cmd(Key::Backspace), text(b"\x15"));
		// ⌘V and ⌘C stay with the text input and the grid.
		assert_eq!(cmd(Key::Char('v')), None);
		assert_eq!(cmd(Key::Char('c')), None);
		// ⌃⇧ chords are the program's on a Mac: at most a view's own chord
		// (⌃⇧→ expands a code view's selection) takes one.
		for key in [Key::Char('T'), Key::Char('V'), Key::Char('P'), Key::Enter, Key::Right] {
			let action = first(key, true, true, false, false);
			assert!(action.as_ref().is_none_or(in_view), "{key:?}: {action:?}");
		}
		assert_eq!(first(Key::Home, false, false, false, true), run(Command::ScrollTop));
	}

	#[test]
	fn plain_keys_the_defaults_bind_and_those_they_leave_to_programs() {
		let alt = |key| first(key, false, false, true, false);
		assert_eq!(alt(Key::Char('1')), Some(Action::Tab(0)));
		assert_eq!(alt(Key::Char('0')), None);
		// ⌥ stays Meta for programs on other keys.
		assert_eq!(alt(Key::Char('b')), None);
		assert_eq!(first(Key::Down, false, true, true, false), run(Command::Peek));
		// ⇧↵ (but in a Markdown view), ⌃→ and Home stay with the program, ⌃L
		// a form feed; plain typing and ⌃↑ are bound only for git blocks (j,
		// k, w, …; ⌃↑ the previous change, else macOS's own Mission
		// Control), where no program reads them.
		assert_eq!(
			first(Key::Char('j'), false, false, false, false),
			Some(Action::Git(GitKey::NextCommit))
		);
		assert_eq!(
			first(Key::Enter, true, false, false, false),
			Some(Action::Markdown(MarkdownChord::HardBreak))
		);
		assert_eq!(first(Key::Right, false, true, false, false), None);
		assert_eq!(first(Key::Enter, false, true, false, false), None);
		assert_eq!(first(Key::Home, false, false, false, false), None);
		assert_eq!(first(Key::Up, false, true, false, false), Some(Action::Git(GitKey::PrevHunk)));
		assert_eq!(first(Key::Char('l'), false, true, false, false), None);
		assert_eq!(first(Key::Char('a'), false, false, false, false), None);
		assert_eq!(first(Key::Enter, false, false, false, false), None);
	}

	#[test]
	fn pc_ctrl_chords_reach_programs_and_ctrl_shift_runs_tern() {
		// A Mac with Ctrl and ⌘ swapped reports them as PC hosts do.
		for keyboard in [Keyboard::Windows, Keyboard::Swapped] {
			let (map, errors) = Keymap::on(keyboard, &Settings::default(), &PluginKeys::default());
			assert!(errors.is_empty(), "{errors:?}");
			let ctrl = |key| pc(&map, key, false, true, false, false);
			let ctrl_shift = |key| pc(&map, key, true, true, false, false);
			for c in ['c', 'd', 'w', 'k', 'l', 't', 'f', 'z', '/'] {
				assert_eq!(ctrl(Key::Char(c)), None, "Ctrl+{c} on {keyboard:?}");
			}
			assert_eq!(
				pc(&map, Key::Char('/'), false, true, true, false),
				run(Command::KeyboardShortcuts)
			);
			assert_eq!(ctrl_shift(Key::Char('T')), run(Command::NewTab));
			assert_eq!(ctrl_shift(Key::Char('W')), run(Command::ClosePane));
			assert_eq!(ctrl_shift(Key::Char('C')), run(Command::Copy));
			assert_eq!(ctrl_shift(Key::Char('V')), run(Command::Paste));
			assert_eq!(ctrl_shift(Key::Char('F')), run(Command::Find));
			assert_eq!(ctrl_shift(Key::Char('P')), Some(Action::Palette));
			assert_eq!(ctrl_shift(Key::Char('H')), run(Command::OpenScrollback));
			// ⌘'s chords land there too, behind kitty's.
			assert_eq!(ctrl_shift(Key::Char('D')), run(Command::SplitRight));
			assert_eq!(ctrl_shift(Key::Char('!')), Some(Action::Tab(0)));
			let right = keybind_keys(keyboard, "ctrl+shift+right").expect("ctrl+shift+right");
			assert_eq!(map.get(&right), [
				Action::Edit(EditCommand::MoveWordRight { extend: true }),
				Action::Run(Command::NextTab)
			]);
			assert_eq!(ctrl_shift(Key::Up), run(Command::ParkedPanes));
			// Ctrl chords are the program's; the Windows key has no defaults.
			assert_eq!(ctrl(Key::Right), None);
			assert_eq!(pc(&map, Key::Char('t'), false, false, false, true), None);
			assert_eq!(pc(&map, Key::Left, false, false, true, true), None);
		}
	}

	#[test]
	fn pc_keybinds_name_the_physical_keys() {
		let (map, errors) = Keymap::on(
			Keyboard::Windows,
			&user(&[("ctrl+d", one("split_right")), ("super+t", one("new_tab"))]),
			&PluginKeys::default(),
		);
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(pc(&map, Key::Char('d'), false, true, false, false), run(Command::SplitRight));
		assert_eq!(pc(&map, Key::Char('t'), false, false, false, true), run(Command::NewTab));
		// Recorded keys are written back the same way.
		let split = Action::Run(Command::SplitRight);
		let keys = map.keys(&split).next().expect("bound");
		assert_eq!(keybind_name(Keyboard::Windows, keys), "ctrl+d");
	}

	#[test]
	fn pc_chords_show_as_pc_keys() {
		let (map, _) = Keymap::on(Keyboard::Windows, &Settings::default(), &PluginKeys::default());
		let shown = |action: Action| {
			let first = map.keys(&action).next();
			caps_on(Keyboard::Windows, first.expect("bound"))
		};
		assert_eq!(shown(Action::Run(Command::NewTab)), ["Ctrl", "Shift", "T"]);
		assert_eq!(shown(Action::Run(Command::SplitRight)), ["Ctrl", "Shift", "Enter"]);
		assert_eq!(shown(Action::Focus(Dir::Left)), ["Ctrl", "Alt", "Shift", "←"]);
		// The Super key (reported as `secondary`) by Linux's name.
		assert_eq!(caps_on(Keyboard::Linux, &keys("ctrl+k")), ["Super", "K"]);
		assert_eq!(caps_on(Keyboard::Apple, &keys("ctrl+shift+t")), ["⌃", "⇧", "T"]);
		// Modifiers alone, as prose names them: ⌘ is Ctrl on PCs.
		let mods = keys("cmd+shift+a")[0].mods;
		assert_eq!(modifier_caps_on(Keyboard::Apple, mods), ["⇧", "⌘"]);
		assert_eq!(modifier_caps_on(Keyboard::Windows, mods), ["Ctrl", "Shift"]);
		assert_eq!(modifier_caps_on(Keyboard::Linux, keys("ctrl+a")[0].mods), ["Super"]);
	}

	#[test]
	fn web_shortcut_labels_follow_the_viewer_without_changing_the_binding() {
		let chord = keys("cmd+enter");
		let caps = caps_on(Keyboard::Web, &chord);
		match stencil_kit::shortcut_keymap() {
			stencil_ui::Keymap::Apple => assert_eq!(caps, ["⌘", "↵"]),
			stencil_ui::Keymap::Pc => assert_eq!(caps, ["Ctrl", "Enter"]),
		}
	}

	#[test]
	fn a_swapped_mac_shows_its_pc_chords_in_macos_glyphs() {
		// The Ctrl key reaches Tern (and every menu macOS draws) as ⌘.
		let (map, _) = Keymap::on(Keyboard::Swapped, &Settings::default(), &PluginKeys::default());
		let first = map
			.keys(&Action::Run(Command::NewTab))
			.next()
			.expect("bound");
		assert_eq!(caps_on(Keyboard::Swapped, first), ["⇧", "⌘", "T"]);
		let secondary = keybind_keys(Keyboard::Swapped, "cmd+k").expect("parses");
		assert_eq!(caps_on(Keyboard::Swapped, &secondary), ["⌃", "K"]);
	}

	#[test]
	fn hint_chords_show_as_ctrl_chords_on_pcs() {
		let (map, _) = Keymap::on(Keyboard::Windows, &Settings::default(), &PluginKeys::default());
		// The many-PiPs note's stash-all chord and the closed-note toast's undo.
		for command in [Command::PipStashAll, Command::ReopenNote, Command::AddRemoteHost] {
			let action = Action::Run(command);
			let keys = map.keys(&action).next().expect("bound on PCs");
			let caps = caps_on(Keyboard::Windows, keys);
			assert_eq!(caps.first().map(Cow::as_ref), Some("Ctrl"), "{command:?}: {caps:?}");
			assert!(
				caps
					.iter()
					.all(|cap| !["⌘", "⌥", "⌃", "⇧"].contains(&cap.as_ref())),
				"{command:?}: {caps:?}"
			);
		}
		// `cmd+z` reopens a note; on PCs the ⌘ layer is Ctrl+Shift, so Ctrl+Z
		// stays the program's undo.
		let reopen = Action::Run(Command::ReopenNote);
		let undo = map.keys(&reopen).next().expect("bound on PCs");
		assert_eq!(caps_on(Keyboard::Windows, undo), ["Ctrl", "Shift", "Z"]);
	}

	#[test]
	fn shared_keys_list_their_actions_in_priority_order() {
		let (map, _) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		assert_eq!(map.get(&keys("cmd+d")), [
			Action::Canvas(CanvasChord::Run(stencil_canvas::editor::Command::Duplicate)),
			Action::Code(CodeChord::AddNext),
			Action::Markdown(MarkdownChord::Duplicate),
			Action::Run(Command::SplitRight),
		]);
		// Code views select lines; elsewhere ⌘L focuses the location field
		// (or fetches in a git block, or opens a SQLite block's log).
		assert_eq!(map.get(&keys("cmd+l")), [
			Action::Code(CodeChord::SelectLine),
			Action::Run(Command::FocusAddress),
			Action::Git(GitKey::Fetch),
			Action::Sqlite(SqliteChord::Log),
		]);
		// A git block's find first, then Tern's scrollback find; in files
		// (code, hex and rendered Markdown) neither applies and the editor's
		// find bar opens.
		assert_eq!(map.get(&keys("cmd+f")), [
			Action::Git(GitKey::Find),
			Action::Run(Command::Find),
			Action::Code(CodeChord::Find(false)),
			Action::Sqlite(SqliteChord::Browse(sqlite::browse::Key::Find)),
			Action::Disasm(DisasmChord::SearchText),
		]);
		// The views' own ⌘B first: the sidebar's applies wherever tabs are
		// vertical.
		assert_eq!(map.get(&keys("cmd+b")), [
			Action::Git(GitKey::NewBranch),
			Action::Markdown(MarkdownChord::Bold),
			Action::Sqlite(SqliteChord::Browse(sqlite::browse::Key::Bold)),
			Action::Run(Command::Sidebar),
		]);
		assert_eq!(map.get(&keys("ctrl+a")), []);
	}

	#[test]
	fn option_command_f_reaches_find_and_replace_before_opening_a_files_block() {
		let (map, _) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		let chord = keys("alt+cmd+f");
		let actions = map.get(&chord);
		for action in [
			Action::Code(CodeChord::Find(true)),
			Action::Notebook(NotebookChord::FindReplace),
			Action::Sqlite(SqliteChord::Browse(sqlite::browse::Key::Replace)),
			Action::Run(Command::NewFilesBlock),
		] {
			assert!(runs(actions, &action), "⌥⌘F never reaches {action:?}; candidates: {actions:?}");
		}
	}

	#[test]
	fn browser_history_keys_come_before_the_block_keys_they_share() {
		let back = Action::Browser(BrowserKey::Back);
		let forward = Action::Browser(BrowserKey::Forward);
		// ⌘[ ⌘] go back and forward in a browser block, as in Safari (a
		// canvas sends shapes to the back and front), and step through the
		// blocks elsewhere; the Ghostty preset, which binds them to its
		// splits, keeps the blocks' own first.
		let canvas = |c| Action::Canvas(CanvasChord::Run(c));
		for p in [KeymapPreset::Tern, KeymapPreset::Ghostty] {
			let (map, _) =
				Keymap::on(Keyboard::Apple, &preset(p, DEFAULT_PREFIX), &PluginKeys::default());
			assert_eq!(map.get(&keys("cmd+[")), [
				canvas(stencil_canvas::editor::Command::SendToBack),
				back.clone(),
				Action::Run(Command::PrevPane),
			]);
			assert_eq!(map.get(&keys("cmd+]")), [
				canvas(stencil_canvas::editor::Command::BringToFront),
				forward.clone(),
				Action::Run(Command::NextPane),
			]);
			assert!(runs(map.get(&keys("cmd+[")), &back));
			assert!(runs(map.get(&keys("cmd+[")), &Action::Run(Command::PrevPane)));
		}
		// PCs take Chrome's Alt+← Alt+→ (also a git block's back and forward,
		// and a board's card moves); Ctrl+Shift+[ ] stay the block keys.
		let (map, _) = Keymap::on(Keyboard::Windows, &Settings::default(), &PluginKeys::default());
		let pc_keys = |spelled: &str| keybind_keys(Keyboard::Windows, spelled).expect(spelled);
		let alt_left = pc_keys("alt+left");
		assert!(runs(map.get(&alt_left), &back), "{:?}", map.get(&alt_left));
		assert!(runs(map.get(&alt_left), &Action::Git(GitKey::Back)));
		assert!(runs(map.get(&pc_keys("alt+right")), &forward));
		assert_eq!(map.get(&pc_keys("ctrl+shift+[")), [Action::Run(Command::PrevPane)]);
		assert_eq!(map.keys(&back).next(), Some(alt_left.as_slice()), "Settings shows Alt+←");
		assert_eq!("browser.back".parse(), Ok(back.clone()));
		assert_eq!(back.to_string(), "browser.back");
		assert!("browser.home".parse::<Action>().is_err());
	}

	#[test]
	fn only_keys_unbound_on_purpose_count_as_unbound() {
		let (map, errors) = Keymap::on(
			Keyboard::Apple,
			&user(&[("ctrl+v", Binding::Many(Vec::new())), ("ctrl+shift+v", one("unbind"))]),
			&PluginKeys::default(),
		);
		assert!(errors.is_empty(), "{errors:?}");
		assert!(map.unbinds(&keys("ctrl+v")));
		assert!(map.unbinds(&keys("ctrl+shift+v")));
		assert!(!map.unbinds(&keys("ctrl+alt+v")), "never bound is not unbound");
	}

	#[test]
	fn a_user_binding_replaces_every_default_of_its_keys_and_shows_first() {
		let (map, errors) = Keymap::on(
			Keyboard::Apple,
			&user(&[
				("ctrl+a", one("edit.select_all")),
				("ctrl+shift+enter", one("split_right")),
				("cmd+d", one("split_down")),
				("shift+cmd+t", one("unbind")),
				("cmd+t", Binding::Many(Vec::new())),
			]),
			&PluginKeys::default(),
		);
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(map.get(&keys("ctrl+a")), [Action::Edit(EditCommand::SelectAll)]);
		assert_eq!(map.get(&keys("cmd+d")), [Action::Run(Command::SplitDown)]);
		assert_eq!(map.get(&keys("shift+cmd+t")), []);
		assert_eq!(map.get(&keys("cmd+t")), []);
		let split = Action::Run(Command::SplitRight);
		assert_eq!(map.keys(&split).collect::<Vec<_>>(), [keys("ctrl+shift+enter").as_slice()]);
		let down = Action::Run(Command::SplitDown);
		assert_eq!(
			map.keys(&down).next(),
			Some(keys("cmd+d").as_slice()),
			"the user's chord shows first"
		);
		assert!(map.keys(&down).any(|k| k == keys("shift+cmd+d")), "other defaults stay");
		assert_eq!(map.keys(&Action::Run(Command::NewTab)).count(), 0);
		assert_eq!(map.keys(&Action::Run(Command::NewShellBlock)).count(), 0);
	}

	#[test]
	fn plugin_actions_parse_and_print_their_names() {
		let action: Action = "plugin.hello.say_hi".parse().expect("parses");
		assert_eq!(action, Action::Plugin(Rc::from("plugin.hello.say_hi")));
		assert_eq!(action.to_string(), "plugin.hello.say_hi");
		let bound: Action = "plugin.hello.bind.0".parse().expect("parses");
		assert_eq!(bound.to_string(), "plugin.hello.bind.0");
		for bad in ["plugin.hello", "plugin..say_hi", "plugin.hello."] {
			assert!(bad.parse::<Action>().is_err(), "{bad}");
		}
	}

	#[test]
	fn plugin_binds_take_free_keys_under_the_users_keybinds() {
		let say_hi = Action::Plugin(Rc::from("plugin.hello.say_hi"));
		let row = |keys: &str| (keys.to_owned(), String::from("plugin.hello.say_hi"));
		let binds =
			PluginKeys { binds: vec![row("ctrl+alt+shift+h"), row("cmd+t")], ..PluginKeys::default() };
		let free = keybind_keys(Keyboard::Apple, "ctrl+alt+shift+h").expect("parses");
		let (defaults, _) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		assert!(defaults.get(&free).is_empty(), "the chord is free by default");

		let (map, errors) = Keymap::on(Keyboard::Apple, &Settings::default(), &binds);
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(map.get(&free), std::slice::from_ref(&say_hi));
		// A key the preset binds stays the preset's.
		let new_tab = keybind_keys(Keyboard::Apple, "cmd+t").expect("parses");
		assert!(!map.get(&new_tab).contains(&say_hi));
		assert!(map.get(&new_tab).contains(&Action::Run(Command::NewTab)));
		assert_eq!(map.get(&new_tab), defaults.get(&new_tab));

		// The user's keybinds go over the plugins'.
		let settings = user(&[("ctrl+alt+shift+h", one("split_right"))]);
		let (map, errors) = Keymap::on(Keyboard::Apple, &settings, &binds);
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(map.get(&free), [Action::Run(Command::SplitRight)]);
	}

	#[test]
	fn scoped_plugin_shortcuts_keep_fallbacks_unless_the_user_replaces_the_chord() {
		let name = "plugin.probe.next";
		let action = Action::Plugin(name.into());
		let mut plugin = PluginKeys {
			binds: vec![
				("j".into(), name.into()),
				("j".into(), "plugin.probe.global".into()),
				("g>g".into(), name.into()),
				("ctrl+b".into(), name.into()),
			],
			..PluginKeys::default()
		};
		plugin.actions.insert(name.into());
		plugin.scopes.insert(name.into(), "probe.view".into());
		let settings = preset(KeymapPreset::Tmux, "ctrl+b");
		let (defaults, _) = Keymap::on(Keyboard::Apple, &settings, &PluginKeys::default());
		let (map, _) = Keymap::on(Keyboard::Apple, &settings, &plugin);
		let j = keys("j");
		assert!(!defaults.get(&j).is_empty());
		assert_eq!(map.get(&j).split_first(), Some((&action, defaults.get(&j))));
		assert!(!map.get(&keys("g>g")).contains(&action));
		assert!(map.starts(&keys("ctrl+b")));
		assert!(!map.get(&keys("ctrl+b")).contains(&action));

		let mut settings = settings;
		settings
			.keybinds
			.insert("j".into(), Binding::Many(Vec::new()));
		settings.keybinds.insert("n".into(), one(name));
		let (map, errors) = Keymap::on(Keyboard::Apple, &settings, &plugin);
		assert!(errors.is_empty(), "{errors:?}");
		assert!(map.unbinds(&j));
		let n = keys("n");
		assert!(!defaults.get(&n).is_empty());
		assert_eq!(map.get(&n).split_first(), Some((&action, defaults.get(&n))));
	}

	#[test]
	fn a_plugin_default_in_a_built_in_block_never_takes_text_editing_keys() {
		let name = "plugin.probe.next";
		let action = Action::Plugin(name.into());
		let settings = Settings::default();
		let primary = Modifiers { primary: true, ..Modifiers::default() };
		for (keyboard, held) in
			[(Keyboard::Apple, "cmd"), (Keyboard::Windows, "ctrl"), (Keyboard::Linux, "ctrl")]
		{
			let bound = |chord: &str| {
				let mut plugin = PluginKeys::default();
				plugin.actions.insert(name.into());
				plugin.scopes.insert(name.into(), "file".into());
				plugin.binds = vec![(chord.into(), name.into())];
				Keymap::on(keyboard, &settings, &plugin).0
			};
			for (key, spelled) in [
				(Key::Left, "left"),
				(Key::Right, "right"),
				(Key::Up, "up"),
				(Key::Down, "down"),
				(Key::Backspace, "backspace"),
				(Key::Delete, "delete"),
			] {
				for shift in [false, true] {
					let mods = Modifiers { shift, ..primary };
					let chord = format!("{held}+{}{spelled}", if shift { "shift+" } else { "" });
					let map = bound(&chord);
					let runs = Shortcut::pressed(&KeyPress::new(key, mods))
						.any(|pressed| map.get(&[pressed]).contains(&action));
					assert!(!runs, "{keyboard:?}: {chord}");
				}
			}
			let free = bound(&format!("{held}+alt+shift+z"));
			let mods = Modifiers { shift: true, alt: true, ..primary };
			assert!(
				Shortcut::pressed(&KeyPress::new(Key::Char('z'), mods))
					.any(|pressed| free.get(&[pressed]).contains(&action)),
				"{keyboard:?}: a free chord stays"
			);
		}
	}

	#[test]
	fn a_plugin_default_in_a_built_in_block_never_takes_terns_keys() {
		let name = "plugin.probe.next";
		let action = Action::Plugin(name.into());
		let settings = Settings::default();
		let plain = Keymap::on(Keyboard::Apple, &settings, &PluginKeys::default()).0;
		for scope in ["git", "file"] {
			let mut plugin = PluginKeys::default();
			plugin.actions.insert(name.into());
			plugin.scopes.insert(name.into(), scope.into());
			for chord in [
				"j",
				"n",
				"alt+j",
				"ctrl+k",
				"cmd+a",
				"cmd+c",
				"cmd+v",
				"cmd+x",
				"cmd+z",
				"cmd+s",
				"cmd+f",
				"cmd+left",
				"cmd+backspace",
			] {
				plugin.binds = vec![(chord.into(), name.into())];
				let map = Keymap::on(Keyboard::Apple, &settings, &plugin).0;
				assert_eq!(map.get(&keys(chord)), plain.get(&keys(chord)), "{scope}: {chord}");
			}
			plugin.binds = vec![("cmd+alt+shift+j".into(), name.into())];
			let map = Keymap::on(Keyboard::Apple, &settings, &plugin).0;
			assert_eq!(map.get(&keys("cmd+alt+shift+j")), std::slice::from_ref(&action));

			let recorded = user(&[("n", one(name))]);
			let map = Keymap::on(Keyboard::Apple, &recorded, &plugin).0;
			assert_eq!(map.get(&keys("n")).first(), Some(&action), "the user's choice wins");
		}
	}

	#[test]
	fn scoped_user_shortcuts_cannot_start_or_consume_sequences() {
		let name = "plugin.probe.next";
		let mut plugin = PluginKeys::default();
		plugin.actions.insert(name.into());
		plugin.scopes.insert(name.into(), "probe.view".into());
		let mut settings = preset(KeymapPreset::Tmux, "ctrl+b");
		settings.keybinds = user(&[
			("ctrl+b", one(name)),
			("j>k", one(name)),
			("ctrl+g", one(name)),
			("ctrl+g>g", one("split_right")),
			("n>n", Binding::Many(vec![name.into(), "new_tab".into()])),
		])
		.keybinds;
		let (map, errors) = Keymap::on(Keyboard::Apple, &settings, &plugin);
		assert!(map.starts(&keys("ctrl+b")));
		assert!(map.get(&keys("ctrl+b")).is_empty());
		assert!(!map.starts(&keys("j")));
		assert!(!map.unbinds(&keys("j>k")));
		assert_eq!(map.get(&keys("ctrl+g>g")), [Action::Run(Command::SplitRight)]);
		assert_eq!(map.get(&keys("n>n")), [Action::Run(Command::NewTab)]);
		for chord in ["ctrl+b", "j>k", "ctrl+g", "n>n"] {
			assert!(errors.iter().any(|e| e.contains(chord) && e.contains(name)), "{errors:?}");
		}
	}

	#[test]
	fn missing_plugin_shortcuts_leave_preset_chords_and_sequences_alone() {
		let plugin = PluginKeys::default();
		let mut settings = preset(KeymapPreset::Tmux, "ctrl+b");
		let (before, _) = Keymap::on(Keyboard::Apple, &settings, &plugin);
		settings
			.keybinds
			.insert("j".into(), one("plugin.gone.next"));
		settings
			.keybinds
			.insert("ctrl+b".into(), one("plugin.gone.next"));
		let (map, errors) = Keymap::on(Keyboard::Apple, &settings, &plugin);
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(map.get(&keys("j")), before.get(&keys("j")));
		assert!(map.starts(&keys("ctrl+b")));
	}

	#[test]
	fn recording_a_scoped_plugin_shortcut_keeps_preset_and_user_fallbacks() {
		let name = "plugin.probe.next";
		let action = Action::Plugin(name.into());
		let mut plugin = PluginKeys::default();
		plugin.actions.insert(name.into());
		plugin.scopes.insert(name.into(), "probe.view".into());
		let mut settings = user(&[("j", one("split_right"))]);
		let _ = apply(&settings, &plugin);
		for chord in ["n", "j"] {
			let keys = keys(chord);
			let before = current();
			assert!(!before.get(&keys).is_empty());
			assert!(bind(&mut settings, &keys, &action).is_empty());
			let _ = apply(&settings, &plugin);
			assert_eq!(current().get(&keys).split_first(), Some((&action, before.get(&keys))));
		}
		let _ = apply(&Settings::default(), &PluginKeys::default());
	}

	#[test]
	fn bad_entries_are_reported_and_the_rest_still_bind() {
		let (map, errors) = Keymap::on(
			Keyboard::Apple,
			&user(&[
				("hyper+a", one("new_tab")),
				("ctrl+b", Binding::Many(vec!["nope".to_owned(), "new_tab".to_owned()])),
			]),
			&PluginKeys::default(),
		);
		assert_eq!(errors, [
			"`ctrl+b`: unknown action `nope`",
			"`hyper+a`: unknown modifier `hyper`"
		]);
		assert_eq!(map.get(&keys("ctrl+b")), [Action::Run(Command::NewTab)]);
	}

	// `bind`, `unbind` and `reset` read keys on the host's keyboard: these spell
	// a Mac's.
	#[test]
	#[cfg(target_os = "macos")]
	fn edits_write_only_what_differs_from_the_defaults_and_reset_undoes_them() {
		let split = Action::Run(Command::SplitRight);
		let down = Action::Run(Command::SplitDown);
		let new_tab = Action::Run(Command::NewTab);
		let mut settings = Settings::default();
		// Off a shared key: the canvas's and the editor's chords keep it.
		unbind(&mut settings, &keys("cmd+d"), &split);
		assert_eq!(
			settings.keybinds.get("cmd+d"),
			Some(&Binding::Many(vec![
				"canvas.duplicate".to_owned(),
				"editor.add_next_occurrence".to_owned(),
				"markdown.duplicate_block".to_owned()
			]))
		);
		// Recording takes the keys over and says from what.
		assert_eq!(bind(&mut settings, &keys("shift+cmd+d"), &new_tab), std::slice::from_ref(&down));
		assert_eq!(settings.keybinds.get("shift+cmd+d"), Some(&one("new_tab")));
		let map = Keymap::new(&settings, &PluginKeys::default()).0;
		assert_eq!(map.keys(&split).count(), 0);
		assert_eq!(map.keys(&down).count(), 0);
		// Put back by hand, a default key's entry goes: spelling does not matter.
		settings
			.keybinds
			.insert("Shift+Cmd+T".to_owned(), one("new_tab"));
		unbind(&mut settings, &keys("shift+cmd+t"), &new_tab);
		bind(&mut settings, &keys("shift+cmd+t"), &Action::Run(Command::NewShellBlock));
		assert!(!settings.keybinds.contains_key("Shift+Cmd+T"));
		assert!(!settings.keybinds.contains_key("shift+cmd+t"));
		reset(&mut settings, &split);
		reset(&mut settings, &down);
		reset(&mut settings, &new_tab);
		assert!(settings.keybinds.is_empty(), "{:?}", settings.keybinds);
	}

	/// Recording ⌃Tab for Next tab keeps a browser block's own ⌃Tab ahead of
	/// it, as a preset does; a command that is no tab command takes the key
	/// from both, and an entry written by hand runs just what it names.
	#[test]
	fn recording_a_tab_command_keeps_the_browsers_tab_key_ahead() {
		let keyboard = Settings::default().keyboard();
		let ctrl_tab = keybind_keys(keyboard, "ctrl+tab").expect("ctrl+tab");
		let next = Action::Run(Command::NextTab);
		let browser = Action::Browser(BrowserKey::NextTab);
		let mut settings = Settings::default();
		assert!(bind(&mut settings, &ctrl_tab, &next).is_empty());
		let map = Keymap::new(&settings, &PluginKeys::default()).0;
		let sql = Action::Sqlite(SqliteChord::Execute(sqlite::execute::Key::NextTab));
		assert_eq!(map.get(&ctrl_tab), [browser.clone(), sql.clone(), next.clone()]);
		let split = Action::Run(Command::SplitRight);
		assert_eq!(bind(&mut settings, &ctrl_tab, &split), [browser, sql, next.clone()]);
		let map = Keymap::new(&settings, &PluginKeys::default()).0;
		assert_eq!(map.get(&ctrl_tab), [split]);
		let by_hand = user(&[("ctrl+tab", one("next_tab"))]);
		assert_eq!(
			Keymap::new(&by_hand, &PluginKeys::default())
				.0
				.get(&ctrl_tab),
			[next]
		);
	}

	#[test]
	fn a_chord_on_a_digit_takes_the_same_chord_on_its_key() {
		// Ctrl+Shift+1 and Alt+2 pick tabs by digit and by the digit row's
		// key on PCs; a press tries the key first, so a keybind on either
		// spelling must take both or the tab still answers.
		let new_tab = Action::Run(Command::NewTab);
		let settings = user(&[("ctrl+shift+1", one("new_tab")), ("alt+digit_2", one("new_tab"))]);
		let (map, errors) = Keymap::on(Keyboard::Linux, &settings, &PluginKeys::default());
		assert!(errors.is_empty(), "{errors:?}");
		let ctrl_shift = Modifiers { primary: true, shift: true, ..Modifiers::default() };
		let alt = Modifiers { alt: true, ..Modifiers::default() };
		for press in [us_press(Key::Char('!'), ctrl_shift), us_press(Key::Char('2'), alt)] {
			let first = Shortcut::pressed(&press).find_map(|chord| map.get(&[chord]).first().cloned());
			assert_eq!(first, Some(new_tab.clone()), "{press:?}");
		}
		// The other chords of tab 1 and tab 2 stay.
		let linux = |spelled: &str| keybind_keys(Keyboard::Linux, spelled).expect(spelled);
		let tab = |n| {
			map.keys(&Action::Tab(n))
				.map(<[Shortcut]>::to_vec)
				.collect::<Vec<_>>()
		};
		assert_eq!(tab(0), [linux("alt+1"), linux("alt+digit_1")]);
		assert_eq!(tab(1), [linux("ctrl+shift+2"), linux("ctrl+shift+digit_2")]);
	}

	/// Where focus is, as far as which defaults apply goes.
	#[derive(Clone, Copy, PartialEq, Eq)]
	enum Place {
		Terminal,
		Code,
		Markdown,
		Browser,
		Git,
		Sqlite,
		Notebook,
		Board,
		Canvas,
		Disasm,
	}

	/// Where `action` applies, coarsely as `keys::applies` has it, and
	/// whether only for a moment there (a find step while the find bar is
	/// open, reopening a note while its Undo toast is up), so that it never
	/// keeps a later action on its keys from running.
	fn applies(action: &Action) -> (&'static [Place], bool) {
		const ALL: &[Place] = &[
			Place::Terminal,
			Place::Code,
			Place::Markdown,
			Place::Browser,
			Place::Git,
			Place::Sqlite,
			Place::Notebook,
			Place::Board,
			Place::Canvas,
			Place::Disasm,
		];
		const TEXT: &[Place] = &[Place::Code, Place::Markdown];
		let places: &[Place] = match action {
			Action::Git(_) => &[Place::Git],
			Action::Browser(_) => &[Place::Browser],
			// Rendered Markdown finds with the code view's keys.
			Action::Code(CodeChord::Find(_) | CodeChord::FindStep(_) | CodeChord::UseSelection) => {
				&[Place::Code, Place::Markdown]
			},
			Action::Code(_)
			| Action::Run(
				Command::ToggleWrap
				| Command::LspGoToDefinition
				| Command::LspGoToTypeDefinition
				| Command::LspGoToImplementation
				| Command::LspFindReferences
				| Command::LspRenameSymbol
				| Command::LspCodeActions
				| Command::LspHover
				| Command::LspNextDiagnostic
				| Command::LspPrevDiagnostic
				| Command::LspTriggerCompletion
				| Command::InlineAiEdit
				| Command::TriggerEditPrediction,
			) => &[Place::Code],
			Action::Markdown(_) => &[Place::Markdown],
			// An HTML file's code too, not code at large: there the chord is
			// Use Selection for Find's.
			Action::Run(Command::ToggleSource) => &[Place::Markdown, Place::Browser],
			Action::Sqlite(_) => &[Place::Sqlite],
			Action::Notebook(_) => &[Place::Notebook],
			Action::Board(_) => &[Place::Board],
			Action::Canvas(_) => &[Place::Canvas],
			Action::Disasm(_) => &[Place::Disasm],
			// A text editing command applies in the editors and fields,
			// not in the terminal or a view's chrome, so it never takes a
			// view chord's place.
			Action::Edit(_) => TEXT,
			Action::FindStep(_) => return (&[Place::Terminal], true),
			// Only in the quick terminal.
			Action::Run(Command::KeepQuick) => return (&[Place::Terminal], true),
			Action::Run(Command::ReopenNote) => return (ALL, true),
			// Only while a rendered document has a passage picked.
			Action::Run(Command::CommentOnSelection) => return (&[Place::Markdown], true),
			// Only while a composer holds a draft or the draft editor is
			// open.
			Action::Run(Command::EditDraft) => return (&[Place::Terminal], true),
			// Only in a chat with a glance.
			Action::Run(Command::FocusGlance) => return (&[Place::Terminal], true),
			Action::Run(Command::FocusAddress) => &[Place::Code, Place::Markdown, Place::Browser],
			Action::Run(Command::InspectPage) => &[Place::Browser],
			Action::Run(Command::InsertPath) => &[Place::Terminal, Place::Code, Place::Markdown],
			Action::Run(
				Command::Save
				| Command::SaveAs
				| Command::Revert
				| Command::GoToLine
				| Command::FormatDocument
				| Command::DocumentSymbols
				| Command::WorkspaceSymbols
				| Command::InsertSnippet
				| Command::NavigateBack
				| Command::NavigateForward
				| Command::NextChange
				| Command::PrevChange,
			) => TEXT,
			Action::Send(_)
			| Action::Edge(_)
			| Action::Run(
				Command::Copy
				| Command::SelectAll
				| Command::Paste
				| Command::PasteSelection
				| Command::Find
				| Command::LineUp
				| Command::LineDown
				| Command::PageUp
				| Command::PageDown
				| Command::ScrollTop
				| Command::ScrollBottom
				| Command::PromptUp
				| Command::PromptDown
				| Command::ReplyStart
				| Command::ReplyWithSelection
				| Command::OpenScrollback
				| Command::CopyCommand
				| Command::CopyCommandOutput
				| Command::CopyCommandAndOutput
				| Command::FoldOutput
				| Command::Clear
				| Command::Restart,
			) => &[Place::Terminal],
			_ => ALL,
		};
		(places, false)
	}

	/// Whether keys bound to `actions` run `action` somewhere: where it
	/// applies and no action before it does for good.
	fn runs(actions: &[Action], action: &Action) -> bool {
		let Some(i) = actions.iter().position(|a| a == action) else {
			return false;
		};
		applies(action).0.iter().any(|place| {
			actions[..i].iter().all(|a| {
				let (places, moment) = applies(a);
				moment || !places.contains(place)
			})
		})
	}

	#[test]
	fn every_action_a_mac_key_runs_shows_a_pc_chord_that_runs_it() {
		let (apple, _) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		let (map, errors) =
			Keymap::on(Keyboard::Windows, &Settings::default(), &PluginKeys::default());
		assert!(errors.is_empty(), "{errors:?}");
		// `text:` defaults are Terminal.app's ⌘ line editing; on PCs the
		// program reads its own Ctrl+A, Ctrl+E and Ctrl+U.
		let on_mac = |action: &Action| {
			!matches!(action, Action::Send(_)) && apple.binds().iter().any(|(_, a)| runs(a, action))
		};
		let mut wrong = Vec::new();
		for (_, actions) in apple.binds() {
			for action in actions.iter().filter(|a| on_mac(a)) {
				let shown = map.keys(action).next();
				if !shown.is_some_and(|keys| runs(map.get(keys), action)) {
					wrong.push(format!(
						"{action} shows {:?} on PCs, which runs {:?}",
						shown.map(|keys| label(&caps_on(Keyboard::Windows, keys))),
						shown.map(|keys| map.get(keys))
					));
				}
			}
		}
		assert!(wrong.is_empty(), "{wrong:#?}");
	}

	/// New session's PC key runs nothing else in any preset, and leaves
	/// Ctrl+Alt+N, as Windows reports AltGr+N (ń, ñ), to typing.
	#[test]
	fn new_sessions_pc_key_is_its_own_and_leaves_altgr_n_to_typing() {
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			let chord = |spelled: &str| keybind_keys(keyboard, spelled).expect(spelled);
			for p in KeymapPreset::ALL {
				let (map, _) = Keymap::on(keyboard, &preset(p, DEFAULT_PREFIX), &PluginKeys::default());
				assert_eq!(
					map.get(&chord("ctrl+shift+f9")),
					[Action::Run(Command::NewSession)],
					"{p:?} on {keyboard:?}"
				);
				assert!(map.get(&chord("ctrl+alt+n")).is_empty(), "{p:?} on {keyboard:?}");
			}
		}
	}

	#[test]
	fn pc_chords_of_their_own_follow_windows_terminal_vs_code_and_kitty() {
		let (map, _) = Keymap::on(Keyboard::Windows, &Settings::default(), &PluginKeys::default());
		let get = |keys: &str| {
			map.get(&keybind_keys(Keyboard::Windows, keys).expect(keys))
				.to_vec()
		};
		let ctrl = |key| pc(&map, key, false, true, false, false);
		let ctrl_shift = |key| pc(&map, key, true, true, false, false);
		let f = |name: &str| keys(name).remove(0).key;
		assert_eq!(ctrl(Key::Char(',')), run(Command::Preferences));
		assert_eq!(ctrl_shift(Key::Char('K')), run(Command::Clear));
		assert_eq!(pc(&map, f("f4"), false, false, true, false), run(Command::Quit));
		assert_eq!(pc(&map, Key::Left, true, false, true, false), Some(Action::Resize(Dir::Left)));
		assert_eq!(pc(&map, Key::Char('+'), true, false, true, false), run(Command::Equalize));
		assert_eq!(ctrl(Key::Char('0')), run(Command::FocusFiles));
		assert_eq!(ctrl_shift(Key::Char('~')), run(Command::NewShellBlock));
		assert_eq!(ctrl(f("f12")), run(Command::OpenFile));
		assert_eq!(ctrl_shift(Key::Space), run(Command::SwitchSession));
		// ⇧⌘N would land on New window's Ctrl+Shift+N.
		assert_eq!(get("ctrl+shift+f9"), [Action::Run(Command::NewSession)]);
		assert_eq!(get("ctrl+shift+n"), [Action::Run(Command::NewWindow)]);
		assert_eq!(ctrl_shift(Key::Char('J')), run(Command::SwitchHost));
		assert_eq!(ctrl_shift(Key::Char('Y')), run(Command::AddRemoteHost));
		assert_eq!(ctrl_shift(Key::Char('M')), run(Command::Theme));
		assert_eq!(ctrl_shift(Key::Char(':')), run(Command::PipStashAll));
		assert_eq!(ctrl_shift(Key::Char('?')), run(Command::InsertPath));
		assert_eq!(ctrl_shift(Key::Char('|')), run(Command::ToggleTabOrientation));
		assert_eq!(pc(&map, Key::Home, true, true, true, false), run(Command::MovePane(Dir::Left)));
		// F3 and Shift+F3 step through matches, the find bar's or the editor's.
		assert_eq!(get("f3"), [
			Action::FindStep(true),
			Action::Code(CodeChord::FindStep(false)),
			Action::Sqlite(SqliteChord::Browse(sqlite::browse::Key::FindNext)),
		]);
		assert_eq!(get("shift+f3"), [
			Action::FindStep(false),
			Action::Code(CodeChord::FindStep(true)),
			Action::Sqlite(SqliteChord::Browse(sqlite::browse::Key::FindPrevious)),
		]);
		// Kitty's paste key pastes in terminals and where text is edited;
		// Obsidian's reading view key shows a Markdown block's source.
		assert_eq!(get("ctrl+shift+v"), [
			Action::Run(Command::Paste),
			Action::Edit(EditCommand::Paste)
		]);
		// Windows Terminal's Insert chords copy and paste where text is too.
		assert_eq!(get("shift+insert"), [
			Action::Run(Command::Paste),
			Action::Edit(EditCommand::Paste)
		]);
		assert_eq!(get("ctrl+insert"), [Action::Run(Command::Copy), Action::Edit(EditCommand::Copy)]);
		let paste = Action::Run(Command::Paste);
		let ctrl_shift_v = keybind_keys(Keyboard::Windows, "ctrl+shift+v").expect("ctrl+shift+v");
		assert_eq!(map.keys(&paste).next(), Some(ctrl_shift_v.as_slice()), "menus show Ctrl+Shift+V");
		// Ctrl+Shift+C copies where text is edited too, ahead of the SQLite
		// and hex cell chords it also reaches.
		assert!(
			get("ctrl+shift+c")
				.starts_with(&[Action::Run(Command::Copy), Action::Edit(EditCommand::Copy)])
		);
		assert_eq!(get("ctrl+e"), [
			Action::Run(Command::ToggleSource),
			Action::Code(CodeChord::UseSelection),
			Action::Sqlite(SqliteChord::Sheet(crate::session::sqlite::Sheet::Cell)),
		]);
		let (apple, _) = Keymap::on(Keyboard::Apple, &Settings::default(), &PluginKeys::default());
		assert_eq!(apple.get(&keys("cmd+e")).first(), Some(&Action::Run(Command::ToggleSource)));
		// Ctrl+S saves a file block, as the notebook's and SQLite's own
		// Ctrl+S save theirs; Ctrl+Shift+S pastes the selection in a terminal.
		let save = Action::Run(Command::Save);
		assert_eq!(get("ctrl+s").first(), Some(&save));
		let ctrl_s = keybind_keys(Keyboard::Windows, "ctrl+s").expect("ctrl+s");
		assert_eq!(map.keys(&save).next(), Some(ctrl_s.as_slice()), "menus show Ctrl+S");
		assert_eq!(get("ctrl+shift+s"), [Action::Run(Command::PasteSelection)]);
		assert_eq!(apple.get(&keys("cmd+s")).first(), Some(&Action::Run(Command::Save)));
		// Code views keep VS Code's line duplication and occurrence keys.
		assert_eq!(get("alt+shift+up"), [
			Action::Code(CodeChord::DuplicateLines(false)),
			Action::Resize(Dir::Up)
		]);
		assert_eq!(get("ctrl+f2"), [Action::Code(CodeChord::SelectAllMatches)]);
		// Lines join on Ctrl+J and select on the editor's Ctrl+L.
		assert_eq!(get("ctrl+j"), [Action::Code(CodeChord::JoinLines)]);
		assert_eq!(get("ctrl+l"), [
			Action::Code(CodeChord::SelectLine),
			Action::Git(GitKey::Fetch),
			Action::Sqlite(SqliteChord::Log),
		]);
		// Ctrl+Enter runs a notebook cell (its editor too), leaves an inline
		// block or opens a line below in other code views, else is the
		// program's.
		assert_eq!(get("ctrl+enter"), [
			Action::Notebook(NotebookChord::Run),
			Action::Notebook(NotebookChord::ApplyMetadata),
			Action::Code(CodeChord::Leave),
			Action::Code(CodeChord::NewLine(false)),
			Action::Sqlite(SqliteChord::Structure(sqlite::structure::Key::Refresh)),
			Action::Sqlite(SqliteChord::Execute(sqlite::execute::Key::Execute)),
			Action::Sqlite(SqliteChord::Pragmas(sqlite::pragmas::Key::Save)),
			Action::Sqlite(SqliteChord::Cell(sqlite::cell::Key::Apply)),
		]);
		assert_eq!(ctrl(Key::Enter), None);
	}

	#[test]
	fn text_actions_round_trip_their_escapes() {
		let action: Action = "text:\\e[A\\x00\\\\".parse().expect("parses");
		assert_eq!(action, Action::Send(Cow::Borrowed(b"\x1b[A\x00\\")));
		assert_eq!(action.to_string(), "text:\\x1b[A\\x00\\\\");
		assert!("text:\\q".parse::<Action>().is_err());
		assert!("text:\\x1".parse::<Action>().is_err());
		assert_eq!("goto_tab:10".parse(), Ok(Action::Tab(9)));
		assert!("goto_tab:0".parse::<Action>().is_err());
	}

	fn preset(preset: KeymapPreset, prefix: &str) -> Settings {
		Settings { keymap: preset, keymap_prefix: prefix.to_owned(), ..Settings::default() }
	}

	#[test]
	fn sequences_spell_and_read_back_with_the_greater_than_key() {
		assert_eq!(split("ctrl+b>%"), ["ctrl+b", "%"]);
		assert_eq!(split("ctrl+b>>"), ["ctrl+b", ">"]);
		assert_eq!(split("ctrl+>"), ["ctrl+>"]);
		assert_eq!(split(">"), [">"]);
		assert_eq!(split("ctrl+b>"), ["ctrl+b", ""]);
		assert!(keybind_keys(Keyboard::Apple, "ctrl+b>").is_err(), "a sequence needs its last key");
		for spelled in ["ctrl+b>%", "ctrl+b>>", "ctrl+a>shift+e", "ctrl+space>plus"] {
			let keys = keybind_keys(Keyboard::Windows, spelled).expect(spelled);
			assert_eq!(keybind_name(Keyboard::Windows, &keys), spelled);
		}
		assert_eq!(caps_on(Keyboard::Apple, &keys("ctrl+b>%")), ["⌃", "B", Kbds::THEN, "%"]);
	}

	#[test]
	fn taps_spell_by_the_key_tapped_and_go_only_with_taps() {
		// Carly is ⌘ twice on a Mac, Ctrl twice on PCs: hosts report both as
		// `primary`, the tap of the left Meta key.
		let carly = [Action::Run(Command::Carly)];
		for (keyboard, spelled, cap) in
			[(Keyboard::Apple, "cmd>cmd", "⌘"), (Keyboard::Windows, "ctrl>ctrl", "Ctrl")]
		{
			let taps = keybind_keys(keyboard, spelled).expect(spelled);
			assert_eq!(taps, keys("cmd>cmd"));
			assert_eq!(
				Keymap::on(keyboard, &Settings::default(), &PluginKeys::default())
					.0
					.get(&taps),
				carly
			);
			assert_eq!(keybind_name(keyboard, &taps), spelled);
			assert_eq!(caps_on(keyboard, &taps), [cap, Kbds::THEN, cap]);
		}
		assert_eq!(keybind_keys(Keyboard::Apple, "cmd>t"), Err(KeysError::Mixed));
		assert_eq!(keybind_keys(Keyboard::Apple, "ctrl+b>shift"), Err(KeysError::Mixed));
		// A tap is no prefix: tmux falls back to ⌃B.
		let (map, errors) =
			Keymap::on(Keyboard::Apple, &preset(KeymapPreset::Tmux, "ctrl"), &PluginKeys::default());
		assert!(map.starts(&keys("ctrl+b")));
		assert_eq!(errors.len(), 1);
	}

	#[test]
	fn every_preset_parses_on_both_keyboards_and_never_binds_a_prefix() {
		for keyboard in [Keyboard::Apple, Keyboard::Windows, Keyboard::Linux] {
			for p in KeymapPreset::ALL {
				let (map, errors) =
					Keymap::on(keyboard, &preset(p, DEFAULT_PREFIX), &PluginKeys::default());
				assert!(errors.is_empty(), "{p:?}: {errors:?}");
				for (keys, actions) in map.binds() {
					assert!(
						actions.is_empty() || !map.starts(keys),
						"{p:?} on {keyboard:?}: {keys:?} both runs {actions:?} and starts sequences"
					);
				}
			}
		}
	}

	#[test]
	fn a_preset_takes_its_keys_and_leaves_the_editors_chords_ahead() {
		let kitty = Keymap::on(
			Keyboard::Apple,
			&preset(KeymapPreset::Kitty, DEFAULT_PREFIX),
			&PluginKeys::default(),
		)
		.0;
		// A browser block with tabs keeps closing its own on ⌘W.
		assert_eq!(kitty.get(&keys("cmd+w")), [
			Action::Browser(BrowserKey::CloseTab),
			Action::Run(Command::CloseTab)
		]);
		// Notebook cells still run on ⌘↵, inline code blocks leave and code
		// views open a line below; SQLite blocks keep theirs.
		assert_eq!(kitty.get(&keys("cmd+enter")), [
			Action::Notebook(NotebookChord::Run),
			Action::Notebook(NotebookChord::ApplyMetadata),
			Action::Code(CodeChord::Leave),
			Action::Code(CodeChord::NewLine(false)),
			Action::Sqlite(SqliteChord::Structure(sqlite::structure::Key::Refresh)),
			Action::Sqlite(SqliteChord::Execute(sqlite::execute::Key::Execute)),
			Action::Sqlite(SqliteChord::Pragmas(sqlite::pragmas::Key::Save)),
			Action::Sqlite(SqliteChord::Cell(sqlite::cell::Key::Apply)),
			Action::Run(Command::SplitRight)
		]);
		assert_eq!(
			kitty.keys(&Action::Run(Command::ClosePane)).next(),
			Some(keys("ctrl+shift+w").as_slice())
		);
		// Keys kitty leaves alone keep Tern's: ⌘D still splits.
		assert!(
			kitty
				.get(&keys("cmd+d"))
				.contains(&Action::Run(Command::SplitRight))
		);
		let ghostty = Keymap::on(
			Keyboard::Apple,
			&preset(KeymapPreset::Ghostty, DEFAULT_PREFIX),
			&PluginKeys::default(),
		)
		.0;
		assert_eq!(ghostty.get(&keys("cmd+k")), [Action::Run(Command::Clear)]);
		assert_eq!(ghostty.get(&keys("cmd+digit_9")), [Action::LastTab]);
		assert_eq!(ghostty.get(&keys("cmd+d")), [
			Action::Canvas(CanvasChord::Run(stencil_canvas::editor::Command::Duplicate)),
			Action::Code(CodeChord::AddNext),
			Action::Markdown(MarkdownChord::Duplicate),
			Action::Run(Command::SplitRight),
		]);
		// cmux over Ghostty: ⌘N is a workspace (tab) before Tern's own New
		// Window, ⌘K still clears.
		let cmux = Keymap::on(
			Keyboard::Apple,
			&preset(KeymapPreset::Cmux, DEFAULT_PREFIX),
			&PluginKeys::default(),
		)
		.0;
		assert_eq!(cmux.get(&keys("cmd+n")).first(), Some(&Action::Run(Command::NewTab)));
		assert_eq!(cmux.get(&keys("cmd+k")), [Action::Run(Command::Clear)]);
		// Ghostty's Linux keys on PCs, not its macOS ones moved to Ctrl+Shift.
		let linux = Keymap::on(
			Keyboard::Linux,
			&preset(KeymapPreset::Ghostty, DEFAULT_PREFIX),
			&PluginKeys::default(),
		)
		.0;
		let get = |spelled: &str| {
			linux
				.get(&keybind_keys(Keyboard::Linux, spelled).expect(spelled))
				.to_vec()
		};
		assert_eq!(get("ctrl+shift+o"), [Action::Run(Command::SplitRight)]);
		assert_eq!(get("ctrl+shift+e"), [Action::Run(Command::SplitDown)]);
		assert_eq!(get("alt+9"), [Action::LastTab]);
	}

	#[test]
	fn tmux_binds_its_table_behind_the_prefix_it_is_given() {
		let map =
			Keymap::on(Keyboard::Apple, &preset(KeymapPreset::Tmux, "ctrl+a"), &PluginKeys::default())
				.0;
		assert!(map.starts(&keys("ctrl+a")));
		assert!(!map.starts(&keys("ctrl+b")));
		assert_eq!(map.get(&keys("ctrl+a>%")), [Action::Run(Command::SplitRight)]);
		assert_eq!(map.get(&keys("ctrl+a>0")), [Action::Tab(0)]);
		assert_eq!(map.get(&keys("ctrl+a>ctrl+a")), [Action::Send(Cow::Borrowed(b"\x01"))]);
		assert_eq!(
			map.keys(&Action::Run(Command::NewTab)).next(),
			Some(keys("ctrl+a>c").as_slice()),
			"the preset's keys show first"
		);
		// Tern's own keys stay beside it.
		assert!(
			map.get(&keys("cmd+t"))
				.contains(&Action::Run(Command::NewTab))
		);
		// A prefix without a control byte has no send-prefix; a bad one falls
		// back to ⌃B and says so.
		let alt =
			Keymap::on(Keyboard::Apple, &preset(KeymapPreset::Tmux, "alt+a"), &PluginKeys::default())
				.0;
		assert!(alt.starts(&keys("alt+a")));
		assert_eq!(alt.get(&keys("alt+a>alt+a")), []);
		let (bad, errors) = Keymap::on(
			Keyboard::Apple,
			&preset(KeymapPreset::Tmux, "ctrl+b>c"),
			&PluginKeys::default(),
		);
		assert!(bad.starts(&keys("ctrl+b")));
		assert_eq!(errors, ["`keymap_prefix`: `ctrl+b>c` is a sequence"]);
		// On PCs the prefix is spelled as keybinds are: Ctrl is the Ctrl key.
		let pc = Keymap::on(
			Keyboard::Windows,
			&preset(KeymapPreset::Tmux, "ctrl+a"),
			&PluginKeys::default(),
		)
		.0;
		assert_eq!(pc.get(&keybind_keys(Keyboard::Windows, "ctrl+a>%").expect("parses")), [
			Action::Run(Command::SplitRight)
		]);
	}

	#[test]
	fn a_ctrl_prefix_of_keybinds_pressed_twice_sends_itself() {
		let send = |byte: u8| vec![Action::Send(Cow::Owned(vec![byte]))];
		// Sequences of the user's own, without tmux's table.
		let settings = user(&[("ctrl+a>c", one("new_tab")), ("ctrl+space>x", one("close_pane"))]);
		for keyboard in [Keyboard::Apple, Keyboard::Windows, Keyboard::Linux] {
			let (map, errors) = Keymap::on(keyboard, &settings, &PluginKeys::default());
			assert!(errors.is_empty(), "{errors:?}");
			let get = |spelled: &str| {
				map.get(&keybind_keys(keyboard, spelled).expect(spelled))
					.to_vec()
			};
			assert_eq!(get("ctrl+a>ctrl+a"), send(0x01), "{keyboard:?}");
			assert_eq!(get("ctrl+space>ctrl+space"), send(0x00), "{keyboard:?}");
			assert_eq!(get("ctrl+a>c"), [Action::Run(Command::NewTab)], "{keyboard:?}");
		}
		// A binding of the pair, or its unbinding, wins; a prefix without a
		// control byte sends nothing.
		let settings = user(&[
			("ctrl+a>c", one("new_tab")),
			("ctrl+a>ctrl+a", one("last_tab")),
			("ctrl+b>c", one("new_tab")),
			("ctrl+b>ctrl+b", Binding::Many(Vec::new())),
			("alt+a>c", one("new_tab")),
		]);
		let map = Keymap::on(Keyboard::Apple, &settings, &PluginKeys::default()).0;
		assert_eq!(map.get(&keys("ctrl+a>ctrl+a")), [Action::LastTab]);
		assert_eq!(map.get(&keys("ctrl+b>ctrl+b")), []);
		assert_eq!(map.get(&keys("alt+a>alt+a")), []);
		// The defaults the Keyboard page resets to send it too.
		let tmux = preset(KeymapPreset::Tmux, "ctrl+a");
		let twice = keybind_keys(tmux.keyboard(), "ctrl+a>ctrl+a").expect("parses");
		assert_eq!(Keymap::defaults(&tmux, &PluginKeys::default()).get(&twice), send(0x01));

		// A plugin's sequence adds the same send-prefix binding to both
		// maps. A user override of the pair changes only the live map.
		let settings = user(&[("ctrl+^>ctrl+^", one("last_tab"))]);
		let plugin = PluginKeys {
			binds: vec![("ctrl+^>c".into(), "plugin.hello.say_hi".into())],
			..PluginKeys::default()
		};
		let twice = keybind_keys(settings.keyboard(), "ctrl+^>ctrl+^").expect("parses");
		assert_eq!(Keymap::defaults(&settings, &plugin).get(&twice), send(0x1e));
		assert_eq!(Keymap::new(&settings, &plugin).0.get(&twice), [Action::LastTab]);
	}

	#[test]
	fn user_sequences_and_chords_take_each_others_keys() {
		let mut settings = preset(KeymapPreset::Tmux, DEFAULT_PREFIX);
		settings.keybinds = user(&[
			("ctrl+b", one("palette")),
			("cmd+d>x", one("close_pane")),
			("ctrl+k>c", one("editor.toggle_comment")),
			("ctrl+g", one("find")),
			("ctrl+g>g", one("goto_directory")),
		])
		.keybinds;
		let (map, errors) = Keymap::on(Keyboard::Apple, &settings, &PluginKeys::default());
		assert_eq!(errors, [
			"`ctrl+k>c`: `editor.toggle_comment` runs on one chord, not a sequence",
			"`ctrl+g`: starts sequences, so it waits for their next key",
		]);
		// The user's ⌃B takes the prefix back from tmux's table.
		assert_eq!(map.get(&keys("ctrl+b")), [Action::Palette]);
		assert!(!map.starts(&keys("ctrl+b")));
		assert_eq!(map.get(&keys("ctrl+b>c")), []);
		// A sequence takes the chord that starts it, the editor's too.
		assert!(map.starts(&keys("cmd+d")));
		assert_eq!(map.get(&keys("cmd+d")), []);
		assert_eq!(map.get(&keys("ctrl+g>g")), [Action::Run(Command::GotoDirectory)]);
	}

	// `bind`, `unbind` and `reset` read keys on the host's keyboard: these spell
	// a Mac's.
	#[test]
	#[cfg(target_os = "macos")]
	fn recording_over_a_prefix_says_what_it_took_and_reset_gives_it_back() {
		let mut settings = preset(KeymapPreset::Tmux, DEFAULT_PREFIX);
		let new_tab = Action::Run(Command::NewTab);
		let taken = bind(&mut settings, &keys("ctrl+b"), &Action::Palette);
		assert!(taken.contains(&new_tab) && taken.contains(&Action::Run(Command::SplitRight)));
		assert_eq!(settings.keybinds.get("ctrl+b"), Some(&one("palette")));
		reset(&mut settings, &new_tab);
		assert!(settings.keybinds.is_empty(), "{:?}", settings.keybinds);
		assert_eq!(
			Keymap::new(&settings, &PluginKeys::default())
				.0
				.get(&keys("ctrl+b>c")),
			[new_tab]
		);
		// A recorded sequence over a default chord takes the chord.
		let split = Action::Run(Command::SplitRight);
		assert_eq!(bind(&mut settings, &keys("cmd+d>d"), &split), [
			Action::Canvas(CanvasChord::Run(stencil_canvas::editor::Command::Duplicate)),
			Action::Code(CodeChord::AddNext),
			Action::Markdown(MarkdownChord::Duplicate),
		]);
		assert_eq!(settings.keybinds.get("cmd+d>d"), Some(&one("split_right")));
		assert!(
			Keymap::new(&settings, &PluginKeys::default())
				.0
				.starts(&keys("cmd+d"))
		);
	}

	#[test]
	fn a_presets_paste_and_copy_keys_edit_text_too() {
		let paste = [Action::Run(Command::Paste), Action::Edit(EditCommand::Paste)];
		let copy = [Action::Run(Command::Copy), Action::Edit(EditCommand::Copy)];
		for keyboard in [Keyboard::Apple, Keyboard::Windows, Keyboard::Linux] {
			let kitty = Keymap::on(
				keyboard,
				&preset(KeymapPreset::Kitty, DEFAULT_PREFIX),
				&PluginKeys::default(),
			)
			.0;
			let ghostty = Keymap::on(
				keyboard,
				&preset(KeymapPreset::Ghostty, DEFAULT_PREFIX),
				&PluginKeys::default(),
			)
			.0;
			let get = |map: &Keymap, spelled: &str| {
				map.get(&keybind_keys(keyboard, spelled).expect(spelled))
					.to_vec()
			};
			// kitty's `kitty_mod` (Ctrl+Shift) keys bind on every keyboard;
			// the terminal's action runs first, the editor's where text is.
			assert_eq!(get(&kitty, "ctrl+shift+v"), paste.clone(), "{keyboard:?}");
			assert!(get(&kitty, "ctrl+shift+c").ends_with(&copy), "{keyboard:?}");
			// Ghostty's are its Linux (GTK) keys, so PC keyboards alone; on
			// Apple ⌘C and ⌘V are the grid's and it binds no paste at all.
			if keyboard.is_pc() {
				assert_eq!(get(&ghostty, "ctrl+shift+v"), paste.clone(), "{keyboard:?}");
				assert!(get(&ghostty, "ctrl+shift+c").ends_with(&copy), "{keyboard:?}");
			} else {
				assert!(ghostty.keys(&Action::Run(Command::Paste)).next().is_none());
			}
		}
	}

	#[test]
	fn every_default_row_parses_on_apple_and_pc_and_round_trips_action() {
		let prefix = "ctrl+b".parse::<Shortcut>().expect("prefix parses");
		for keyboard in [Keyboard::Apple, Keyboard::Windows, Keyboard::Linux] {
			let mut active = 0usize;
			for (keys, action) in DEFAULTS {
				if let Some(parsed) = default_keys(keyboard, keys, &prefix, Scope::Tern) {
					assert!(!parsed.is_empty(), "{keyboard:?}: `{keys}` parsed to empty sequence");
					active += 1;
				}
				assert_eq!(
					action.to_string().parse::<Action>(),
					Ok(action.clone()),
					"default action {action:?} failed Display/FromStr round-trip"
				);
			}
			assert!(active > 0, "{keyboard:?}: no default rows active");
		}
	}
}
