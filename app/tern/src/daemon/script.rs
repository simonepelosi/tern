//! Scripting the session daemon: what `tern ls`, `tern split`, `tern wait`
//! … do ([`super::cli`]), as operations over a [`Client`] connected as a
//! script ([`ClientKind::Cli`]).
//!
//! A [`Script`] loads what runs ([`Client::inspect`]: the structure windows
//! publish, every pane, every client) and finds blocks the way people name
//! them ([`Script::resolve`]): by id, `@focused` (the focused block of the
//! tab shown), title or program name (`nvim`; `shell` for a shell at its
//! prompt), as `session/block` to look in one session only. Among several
//! blocks of that name, the one in the tab shown wins, then one in its
//! session.
//!
//! Structure edits (sessions, tabs, splits, moves, closes, renames, focus,
//! pictures in picture, parked blocks) change that structure with the split
//! tree's and the pictures in picture's own rules ([`crate::layout`]), as a
//! window does, and publish it: the daemon relays it and every attached
//! window adopts it live. Parking goes through a window on this machine
//! instead while one shows the sessions ([`Script::park`]). Blocks a script
//! starts are spawned before the structure naming them is published, so
//! windows have their screens when they adopt it. Edits leave what windows
//! show alone, and each tab's focus unless a window's same edit moves it
//! (floating a block focuses its owner, docking one focuses it);
//! [`Script::focus`] moves the focus, and every window of the script's key
//! shows that block.
//!
//! Every operation has taken effect in the daemon when it returns, so the
//! next script (or the next command line) sees it. Edits from several
//! scripts at once all land: the daemon takes an edited structure only
//! over the one it was edited from, and a script whose structure another
//! client replaced meanwhile makes its edit again over that one
//! ([`Client::swap_layout`]); one that no longer applies there fails,
//! ending the blocks started for it.
//!
//! A script works on one window's structure and blocks: the window key it
//! connects with ([`Script::connect_here_in`]: the window whose sessions
//! hold the pane it runs in now, else the key that pane started under,
//! else the first window), each window having its own.

use std::{
	io,
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use serde::Serialize;
use stencil_math::Size;
use stencil_term::{CaptureFormat, Mods, MouseAction, MouseButton};

use super::{
	client::{Client, EventFeed, Update},
	identity::{Identity, PANE_ENV, PANE_SOCKET_ENV, WINDOW_KEY_ENV},
	open::{self, Target, Watch},
	wire::{self, ClientInfo, ClientKind, Events, Inspect, PaneInfo, ProcessInfo, Spawn, Until},
};
use crate::{
	layout::{self, Axis, Corner, Dir, Node, Pip, Place, Removed, Sheet, Side, Tile, sheet},
	limits::{Limits, TabLimits},
	session::{
		DEFAULT_SPACE, Park, TabLabel,
		attach::{SavedPane, SavedSpace, SavedTab, Structure},
		file::{SavedFile, line_mode, opening_mode},
		notebook::NotebookBlock,
		pip::{
			BOARD_SIZE, BROWSER_SIZE, CANVAS_SIZE, DISASM_SIZE, FILE_SIZE, NOTEBOOK_SIZE, PROCS_SIZE,
			PROFILE_SIZE, SCREEN_SIZE, SQLITE_SIZE, TERMINAL_SIZE,
		},
		place::{TargetKind, classify_target},
		profiler::ProfileBlock,
		sqlite::{SqliteBlock, Start, Startup, Target as SqliteTarget},
		tab::{override_space_name, rename_shared_tab},
	},
};

/// The block name for the focused block of the tab shown.
pub const FOCUSED: &str = "@focused";

/// What [`Block::sqlite`] says for an in-memory database (SQLite's own
/// name for one).
pub const MEMORY_DB: &str = ":memory:";

/// How long [`Script::reload_plugins`] waits for the daemon's new catalog
/// (each host entry may run for 2 s as it loads).
const PLUGIN_RELOAD: Duration = Duration::from_secs(60);

/// How long a structure edit goes again over other clients' structures
/// that keep coming in before it gives up ([`Script::commit`]). Each round
/// one client's edit goes in, so only a crowd of scripts editing at once,
/// or a window publishing on every frame, makes one go again for long.
const SWAP_WITHIN: Duration = Duration::from_secs(10);

/// The socket scripts reach: `$TERN_DAEMON_SOCKET`, else the daemon of the
/// pane this runs in, else the user's ([`super::socket_path`]).
pub fn socket() -> Option<PathBuf> {
	let set = |key: &str| {
		std::env::var_os(key)
			.filter(|v| !v.is_empty())
			.map(PathBuf::from)
	};
	set(super::SOCKET_ENV)
		.or_else(|| set(PANE_SOCKET_ENV))
		.or_else(super::socket_path)
}

/// The window key scripts work on by default.
///
/// This is the window of the pane this runs in as it started
/// (`$TERN_WINDOW_KEY`), else the first window's (empty).
/// [`Script::connect_here_in`] follows the pane to the window that holds it
/// now.
pub fn window() -> String {
	std::env::var(WINDOW_KEY_ENV).unwrap_or_default()
}

/// The pane this process runs in (`$TERN_PANE`), when daemon `socket` runs
/// it (`$TERN_PANE_SOCKET` names it): another daemon's pane ids are not
/// that daemon's.
pub fn pane_here(socket: &Path) -> Option<u64> {
	std::env::var_os(PANE_SOCKET_ENV)
		.filter(|s| Path::new(s) == socket)
		.and_then(|_| std::env::var(PANE_ENV).ok()?.parse().ok())
}

/// Window key `key` as `--window` takes it on a command line and `tern
/// inspect` shows it: `""` for the first window's (empty) key, a
/// numbered key as it is.
pub fn spell_window(key: &str) -> String {
	if !key.is_empty()
		&& key
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
	{
		key.to_owned()
	} else {
		format!("{key:?}")
	}
}

/// A window's reply line to a control line: its JSON when it says `ok`,
/// else its `error` as the failure.
///
/// # Errors
/// When the window says the line failed, or the reply is no JSON.
pub fn answered(reply: &str) -> io::Result<serde_json::Value> {
	let reply: serde_json::Value = serde_json::from_str(reply).map_err(io::Error::other)?;
	if reply["ok"] == true {
		return Ok(reply);
	}
	let why = reply["error"].as_str().unwrap_or("the window refused");
	Err(io::Error::other(why.to_owned()))
}

/// Why window key `key` names no window, `None` when it does: a window (not
/// a script) shows it, or the daemon keeps its structure (`held`) or panes
/// (`panes`) for it. The first window's (empty) key always does: it is the
/// default, scripted with no window open too. The reason names the keys
/// windows show. A daemon whose `clients` do not say their keys (older) is
/// taken at its word.
fn unknown_window(key: &str, held: bool, panes: bool, clients: &[ClientInfo]) -> Option<String> {
	if key.is_empty() || held || panes || clients.iter().all(|c| c.window.is_none()) {
		return None;
	}
	let mut shown: Vec<&str> = clients
		.iter()
		.filter(|c| c.kind != ClientKind::Cli)
		.filter_map(|c| c.window.as_deref())
		.collect();
	if shown.contains(&key) {
		return None;
	}
	// Keys count from 2 after the empty one: shorter is lower.
	shown.sort_by_key(|k| (k.len(), *k));
	shown.dedup();
	let asked = spell_window(key);
	Some(if shown.is_empty() {
		format!("no window has key {asked}, and no window is open")
	} else {
		let keys: Vec<String> = shown
			.iter()
			.map(|k| {
				if k.is_empty() {
					format!("{} (the first)", spell_window(k))
				} else {
					spell_window(k)
				}
			})
			.collect();
		format!("no window has key {asked}; window keys: {}", keys.join(", "))
	})
}

/// A new block: what it runs and where.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Launch {
	/// A command line the login shell runs (`None`: the shell itself).
	pub command:        Option<String>,
	/// Keep the command out of agent lists.
	pub no_agent:       bool,
	/// Where it starts (`~` is the daemon user's home; `None`: the block
	/// it splits, the session's focused block, else home).
	pub cwd:            Option<String>,
	/// It stays after its program exits ([`Script::keep_open`]); otherwise
	/// windows close it once its program succeeds, as their own blocks.
	pub keep_open:      bool,
	/// Its program exiting with status 0 ends its whole session (windows
	/// then show the session they showed before); a failure leaves it as
	/// any other block.
	pub end_on_success: bool,
}

impl Launch {
	/// The program and arguments to spawn, and the shell command a window
	/// can run again. Resolve the CLI words against the very shell we start.
	pub(super) fn resolve(
		&self,
		shell: String,
		words: &[String],
	) -> (String, Vec<String>, Option<String>) {
		let command = match words {
			[] => self.command.clone(),
			[program, args @ ..]
				if !args.is_empty() && crate::profile::shell_name(&shell) == "cmd" =>
			{
				// Plain words still work with cmd's builtins and batch commands.
				// Otherwise let ConPTY quote the actual argv for CreateProcessW:
				// cmd would interpret operators even inside POSIX single quotes.
				if words.iter().all(|word| {
					!word.is_empty()
						&& word
							.bytes()
							.all(|b| b.is_ascii_alphanumeric() || b"@+=:,./_-".contains(&b))
				}) {
					Some(words.join(" "))
				} else {
					return (program.clone(), args.to_vec(), None);
				}
			},
			words => super::shell_command_line(&shell, words),
		};
		let args = command
			.as_deref()
			.map_or_else(Vec::new, |line| crate::profile::command_args(&shell, line));
		(shell, args, command)
	}
}

/// Where [`Script::move_block`] puts a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Move {
	/// Beside this block, on this side of it.
	Beside(Dir, u64),
	/// Into its session's tab with this number (from 1), beside that tab's
	/// focused block.
	Tab(usize),
	/// Out into a tab of its own.
	NewTab,
	/// Into a new tab of the window with this key (empty: the first), in
	/// the session it shows, shown there.
	Window {
		/// The window's key, as `--window` takes it.
		key: String,
		/// The block's whole tab goes, not only the block.
		tab: bool,
	},
}

/// What a new session, tab or split made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Created {
	/// Its session.
	pub session: u64,
	/// Its tab.
	pub tab:     u64,
	/// The block started.
	pub block:   u64,
}

/// A block as a script sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Block {
	/// Its id.
	pub id:             u64,
	/// The title its program set.
	pub title:          String,
	/// Its working directory: the last its shell reported, else where it
	/// started.
	pub cwd:            String,
	/// The program the daemon runs.
	pub program:        String,
	/// Its arguments.
	pub args:           Vec<String>,
	/// The command line its login shell runs (`None`: the shell itself).
	pub command:        Option<String>,
	/// A browser block's address.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub browser:        Option<String>,
	/// A file block's path.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub file:           Option<String>,
	/// A task-manager block.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub procs:          bool,
	/// A git block's repository root.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub git:            Option<String>,
	/// A SQLite block's database file (`:memory:` for an in-memory one).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sqlite:         Option<String>,
	/// A notebook block's `.ipynb` file.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub notebook:       Option<String>,
	/// A board block's Markdown file.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub board:          Option<String>,
	/// A canvas block's canvas (`canvas:<id>`).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub canvas:         Option<String>,
	/// A screen block: the display it shows (empty: its host's main one).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub screen:         Option<String>,
	/// A profile block: the process it samples.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub profile:        Option<String>,
	/// A Carly block.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub carly:          bool,
	/// A chooser block: a new tab or split asking which block to open.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub chooser:        bool,
	/// A Workplane: a plane of agents, the only block of its tab's split.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub workplane:      bool,
	/// Columns.
	pub cols:           u16,
	/// Rows.
	pub rows:           u16,
	/// Its program's exit status, once it exited.
	pub exited:         Option<i32>,
	/// It stays after its program exits.
	pub keep_open:      bool,
	/// It sleeps: its program stopped and its surface lives on disk until
	/// it wakes ([`Script::hibernate`]).
	pub hibernated:     bool,
	/// Hibernation passes it by ([`Script::keep_awake`]).
	pub keep_awake:     bool,
	/// Its program exiting with status 0 ends its session
	/// ([`Launch::end_on_success`]).
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub end_on_success: bool,
	/// Its tab's focused block.
	pub focused:        bool,
	/// The daemon has its terminal (false: a browser, file or process
	/// block, or one whose program is gone).
	pub live:           bool,
	/// Where it floats, when it is a picture in picture.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub pip:            Option<Floating>,
}

/// Where a picture in picture floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Floating {
	/// The block of its tab's split it floats over.
	pub owner:   u64,
	/// The owner's corner it snaps to: `tl`, `tr`, `bl` or `br`.
	pub corner:  &'static str,
	/// The edge of the owner it is slid off (`left`, `right`), if hidden.
	pub stashed: Option<&'static str>,
}

impl From<&Pip> for Floating {
	fn from(pip: &Pip) -> Self {
		Self {
			owner:   pip.owner,
			corner:  pip.corner.code(),
			stashed: pip.stashed.map(|side| match side {
				Side::Left => "left",
				Side::Right => "right",
			}),
		}
	}
}

impl Block {
	/// What to call it: its title, else its command, else its program, else
	/// its address.
	pub fn label(&self) -> String {
		if !self.title.is_empty() {
			return self.title.clone();
		}
		if let Some(command) = &self.command {
			return command.clone();
		}
		if let Some(url) = &self.browser {
			return url.clone();
		}
		if let Some(path) = &self.file {
			if crate::files::wire::note_id(path).is_some() {
				return String::from(crate::session::file::UNTITLED_NOTE);
			}
			return basename(path);
		}
		if self.procs {
			return String::from(crate::session::procs::TITLE);
		}
		if let Some(root) = &self.git {
			return basename(root);
		}
		match self.sqlite.as_deref() {
			Some(MEMORY_DB) => return String::from(crate::session::sqlite::MEMORY_TITLE),
			Some(path) => return basename(path),
			None => {},
		}
		if let Some(path) = self.notebook.as_ref().or(self.board.as_ref()) {
			return basename(path);
		}
		if self.canvas.is_some() {
			return String::from(crate::session::canvas::TITLE);
		}
		if self.screen.is_some() {
			return String::from(crate::session::screen::TITLE);
		}
		if let Some(process) = &self.profile {
			return format!("{} of {process}", crate::session::profiler::TITLE);
		}
		if self.chooser {
			return String::from(crate::session::chooser::TITLE);
		}
		if self.workplane {
			return String::from(crate::session::workplane::TITLE);
		}
		basename(&self.program)
	}
}

/// A tab and its blocks.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TabView {
	/// Its id.
	pub id:     u64,
	/// Its number in its session, from 1 (⌘1…).
	pub number: usize,
	/// The name the user gave it.
	pub name:   Option<String>,
	/// The session's shown tab.
	pub shown:  bool,
	/// Zoomed on its focused block.
	pub zoomed: bool,
	/// Its blocks in reading order, each block's pictures in picture right
	/// after it.
	pub blocks: Vec<Block>,
	/// Its split tree.
	pub splits: Node,
}

/// A session and its tabs.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionView {
	/// Its id.
	pub id:     u64,
	/// Its name.
	pub name:   String,
	/// Its color label (`None`: none).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub color:  Option<crate::session::TabColor>,
	/// The session shown (by the window that published last).
	pub shown:  bool,
	/// Its tabs in order.
	pub tabs:   Vec<TabView>,
	/// Its parked blocks (its deck), out of every tab: the quiet ones
	/// oldest first, then those that came to need attention while parked.
	pub parked: Vec<Block>,
}

/// Every session, tab and block ([`Script::tree`], `tern ls`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Tree {
	/// The sessions in switcher order.
	pub sessions: Vec<SessionView>,
	/// Panes the daemon runs that no tab holds and no session parks.
	pub detached: Vec<Block>,
}

/// What runs in the daemon ([`Script::inspect`], `tern inspect`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Inspection {
	/// The sessions, tabs and blocks.
	#[serde(flatten)]
	pub tree:    Tree,
	/// Every pane as the daemon has it.
	pub panes:   Vec<PaneInfo>,
	/// Every client connected: windows, scripts, remote windows.
	pub clients: Vec<ClientInfo>,
}

/// A script's connection to the daemon and what it loaded last.
#[derive(Debug)]
pub struct Script {
	/// The connection.
	client:           Client,
	/// The daemon's socket.
	socket:           PathBuf,
	/// The window key this script connected for.
	key:              String,
	/// Whom it acts for ([`Self::act_for`]; `None`: the daemon's own user).
	identity:         Option<Identity>,
	/// The next id of this connection's block.
	next:             u64,
	/// The structure as loaded, then as edited.
	structure:        Structure,
	/// Every pane the daemon runs.
	panes:            Vec<PaneInfo>,
	/// Every client that said hello.
	clients:          Vec<ClientInfo>,
	/// The daemon kept a structure for this script's window key as last
	/// loaded.
	held:             bool,
	/// The daemon's plugin catalog (JSON) as it said hello; `None` from a
	/// daemon without plugins.
	plugins:          Option<String>,
	/// Canonical layout JSON (with `reveal: None`) already on the daemon,
	/// used to skip redundant `Request::Layout` publishes when nothing changed.
	published_layout: Option<String>,
	/// The daemon's revision of the structure as loaded or published last
	/// ([`Inspect::revision`]): edits go in only over it.
	revision:         u64,
	/// True only when opened from an actual local CLI entry point (never the
	/// web `/api` relay): opts into native provenance and Linux
	/// graphical-session env forwarding.
	native:           bool,
}

impl Script {
	/// Connects to the daemon [`socket`] names for window key `window` and
	/// loads what runs in that window.
	///
	/// # Errors
	/// When no daemon answers there.
	pub fn connect(window: &str) -> io::Result<Self> {
		let socket = socket().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("daemon.script.no_directory_s_socket",).into_owned(),
			)
		})?;
		Self::connect_in(&socket, window)
	}

	/// Like [`Self::connect`], opting into native local CLI provenance (for
	/// actual local CLI commands, never browser relays).
	///
	/// # Errors
	/// When no daemon answers there.
	pub(crate) fn connect_cli(window: &str) -> io::Result<Self> {
		let socket = socket().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("daemon.script.no_directory_s_socket",).into_owned(),
			)
		})?;
		Self::connect_cli_in(&socket, window)
	}

	/// Connects to the daemon on `socket` for the window of the pane this
	/// runs in ([`Self::connect_here_in`]) and loads what runs.
	///
	/// # Errors
	/// When no daemon answers there.
	pub fn connect_to(socket: &Path) -> io::Result<Self> {
		Self::connect_here_in(socket)
	}

	/// Connects to the daemon [`socket`] names for the window of the pane
	/// this runs in ([`Self::connect_here_in`]).
	///
	/// # Errors
	/// When no daemon answers there.
	pub fn connect_here() -> io::Result<Self> {
		let socket = socket().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("daemon.script.no_directory_s_socket",).into_owned(),
			)
		})?;
		Self::connect_here_in(&socket)
	}

	/// Like [`Self::connect_here`], opting into native local CLI provenance
	/// (for actual local CLI commands, never browser relays).
	///
	/// # Errors
	/// When no daemon answers there.
	pub(crate) fn connect_cli_here() -> io::Result<Self> {
		let socket = socket().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("daemon.script.no_directory_s_socket",).into_owned(),
			)
		})?;
		Self::connect_cli_here_in(&socket)
	}

	/// Connects to the daemon on `socket` for the window of the pane this
	/// runs in and loads what runs there: the [`window`] key the pane
	/// started under, unless that daemon holds the pane ([`pane_here`])
	/// under another window's key now (dragged to another window, or its
	/// key given to another window since): then that key, found among
	/// the keys of the clients connected. Outside a pane of this daemon,
	/// or with the pane in no window's sessions, the [`window`] key.
	///
	/// # Errors
	/// When no daemon answers there.
	pub fn connect_here_in(socket: &Path) -> io::Result<Self> {
		Self::connect_here_with(socket, false)
	}

	/// Like [`Self::connect_here_in`], opting into native local CLI provenance.
	///
	/// # Errors
	/// When no daemon answers there.
	pub(crate) fn connect_cli_here_in(socket: &Path) -> io::Result<Self> {
		Self::connect_here_with(socket, true)
	}

	/// Shared implementation of [`Self::connect_here_in`] and
	/// [`Self::connect_cli_here_in`].
	fn connect_here_with(socket: &Path, native: bool) -> io::Result<Self> {
		let key = window();
		let script = Self::connect_with(socket, &key, native)?;
		let Some(pane) = pane_here(socket).filter(|&pane| !script.runs(pane)) else {
			return Ok(script);
		};
		let mut keys: Vec<&str> = script
			.clients
			.iter()
			.filter_map(|c| c.window.as_deref())
			.filter(|k| *k != key)
			.collect();
		keys.sort_unstable();
		keys.dedup();
		for other in keys {
			if let Ok(found) = Self::connect_with(socket, other, native)
				&& found.runs(pane)
			{
				tracing::debug!(pane, from = %key, to = %other, "script follows its pane's window");
				return Ok(found);
			}
		}
		Ok(script)
	}

	/// Whether this script's window holds pane `pane` (the daemon lists
	/// only the panes of the key it connected with).
	fn runs(&self, pane: u64) -> bool {
		self.panes.iter().any(|p| p.pane == pane)
	}

	/// Connects to the daemon on `socket` for window key `window` (empty:
	/// the first window) and loads what runs in that window.
	///
	/// # Errors
	/// When no daemon answers there.
	pub fn connect_in(socket: &Path, window: &str) -> io::Result<Self> {
		Self::connect_with(socket, window, false)
	}

	/// Like [`Self::connect_in`], opting into native local CLI provenance.
	///
	/// # Errors
	/// When no daemon answers there.
	pub(crate) fn connect_cli_in(socket: &Path, window: &str) -> io::Result<Self> {
		Self::connect_with(socket, window, true)
	}

	/// Shared implementation of [`Self::connect_in`] and
	/// [`Self::connect_cli_in`].
	fn connect_with(socket: &Path, window: &str, native: bool) -> io::Result<Self> {
		let connected = if native {
			Client::connect_native(socket, ClientKind::Cli, window)
		} else {
			Client::connect_as(socket, ClientKind::Cli, window)
		};
		let (client, welcome) = connected.map_err(|e| {
			let socket = socket.display();
			let why = format!(
				"no Tern is running (no session daemon on {socket}: {e}); start Tern, or run this \
				 inside a Tern pane"
			);
			io::Error::new(e.kind(), why)
		})?;
		let mut script = Self {
			client,
			socket: socket.to_path_buf(),
			key: window.to_owned(),
			identity: None,
			next: welcome.ids,
			structure: Structure::default(),
			panes: Vec::new(),
			clients: Vec::new(),
			held: false,
			plugins: welcome.plugins,
			published_layout: None,
			revision: 0,
			native,
		};
		script.reload()?;
		Ok(script)
	}

	/// Another connection to this script's daemon, for window key `window`.
	///
	/// # Errors
	/// When the daemon no longer answers.
	pub fn in_window(&self, window: &str) -> io::Result<Self> {
		let mut script = Self::connect_with(&self.socket, window, self.native)?;
		if let Some(identity) = &self.identity {
			script.act_for(identity.clone());
		}
		Ok(script)
	}

	/// Acts for `identity`, whom the web server authenticated: the panes it
	/// starts from here on, in other windows too ([`Self::in_window`]), carry
	/// their name. A daemon older than the request keeps its own user's.
	pub fn act_for(&mut self, identity: Identity) {
		self.client.act_for(&identity);
		self.identity = Some(identity);
	}

	/// The window key this script connected for.
	pub fn key(&self) -> &str {
		&self.key
	}

	/// The keys of the windows on the daemon's machine, sorted: where a
	/// relayed control line ([`Self::control`]) can find a window.
	///
	/// # Errors
	/// When the daemon does not report which windows take control lines.
	pub fn window_keys(&self) -> io::Result<Vec<String>> {
		self
			.client
			.require_control_level(wire::CONTROL_WINDOWS_LEVEL)?;
		let mut keys: Vec<String> = self
			.clients
			.iter()
			.filter(|client| client.controls)
			.filter_map(|client| client.window.clone())
			.collect();
		keys.sort_unstable();
		keys.dedup();
		Ok(keys)
	}

	/// Runs the control-protocol command line `line` in the window showing
	/// this script's window key, as `tern ctl` does, with at most `timeout`
	/// to answer; the window's reply line.
	///
	/// # Errors
	/// When the daemon cannot relay the line, the time runs out, or the
	/// connection drops.
	pub fn control(&self, line: &str, timeout: Duration) -> io::Result<String> {
		self.client.control(line, Some(timeout))
	}

	/// Has the daemon relay the open `request` (`open::Request` JSON) to a
	/// window that takes opens, whose plugins' routes see it; its answers
	/// follow on the returned [`RelayedOpen`](super::client::RelayedOpen).
	pub fn relay_open(&self, request: String) -> super::client::RelayedOpen {
		self.client.relay_open(request)
	}

	/// The daemon's plugin catalog (JSON) as it was when this connected.
	pub fn plugins(&self) -> Option<&str> {
		self.plugins.as_deref()
	}

	/// Has the daemon reload plugin `plugin`, or every plugin when it is
	/// empty; the new catalog (JSON).
	///
	/// # Errors
	/// When the daemon does not answer within a minute or the connection
	/// drops.
	pub fn reload_plugins(&self, plugin: &str) -> io::Result<String> {
		self.client.reload_plugins_and_wait(plugin, PLUGIN_RELOAD)
	}

	/// Loads what runs again (windows may have changed it since).
	///
	/// # Errors
	/// When the daemon does not answer.
	pub fn reload(&mut self) -> io::Result<()> {
		let _span = tracing::debug_span!("script_reload").entered();
		let inspect = self.client.inspect()?;
		self.apply_inspect(inspect);
		Ok(())
	}

	/// Applies an [`Inspect`] snapshot from the daemon into this script.
	fn apply_inspect(&mut self, inspect: Inspect) {
		self.held = inspect.layout.is_some();
		self.revision = inspect.revision;
		self.structure = inspect
			.layout
			.as_deref()
			.and_then(|json| {
				serde_json::from_str(json)
					.inspect_err(|error| {
						tracing::warn!(
							line = error.line(),
							column = error.column(),
							"cannot decode daemon layout"
						);
					})
					.ok()
			})
			.unwrap_or_default();
		// A focus asked for earlier is not asked for again.
		self.structure.reveal = None;
		self.published_layout = inspect
			.layout
			.as_ref()
			.and_then(|_| serde_json::to_string(&self.structure).ok());
		self.panes = inspect.panes;
		self.clients = inspect.clients;
	}

	/// Every session, tab and block.
	pub fn tree(&self) -> Tree {
		let _span = tracing::debug_span!("script_tree", count = self.panes.len()).entered();
		let s = &self.structure;
		let shown = s.shown_tab_of(s.space);
		let sessions = s
			.spaces
			.iter()
			.map(|space| SessionView {
				id:     space.id,
				name:   space.name.clone(),
				color:  space.color,
				shown:  space.id == s.space,
				tabs:   s
					.space_tabs(space.id)
					.into_iter()
					.enumerate()
					.map(|(n, at)| {
						let tab = &s.tabs[at];
						TabView {
							id:     tab.id,
							number: n + 1,
							name:   if space.shared_tab == Some(tab.id) {
								Some(space.name.clone())
							} else {
								tab.name.clone()
							},
							shown:  Some(at) == shown,
							zoomed: tab.zoomed,
							blocks: tab
								.blocks()
								.into_iter()
								.map(|id| self.block(id, Some(tab.focus)))
								.collect(),
							splits: tab.root.clone(),
						}
					})
					.collect(),
				parked: space.park.cards().map(|id| self.block(id, None)).collect(),
			})
			.collect();
		let detached = self
			.panes
			.iter()
			.filter(|p| {
				s.tab_of(p.pane).is_none() && !s.spaces.iter().any(|space| space.park.holds(p.pane))
			})
			.map(|p| self.block(p.pane, None))
			.collect();
		Tree { sessions, detached }
	}

	/// Fails unless window key `key`, the one this script connected for,
	/// names a window: one shows it, or the daemon keeps its sessions. The
	/// error names the keys windows show, as `--window` takes them
	/// ([`spell_window`]).
	///
	/// # Errors
	/// When no window has that key.
	pub fn check_window(&self, key: &str) -> io::Result<()> {
		match unknown_window(key, self.held, !self.panes.is_empty(), &self.clients) {
			None => Ok(()),
			Some(why) => Err(io::Error::new(io::ErrorKind::NotFound, why)),
		}
	}

	/// The tree, every pane as the daemon has it and every client.
	pub fn inspect(&self) -> Inspection {
		Inspection {
			tree:    self.tree(),
			panes:   self.panes.clone(),
			clients: self.clients.clone(),
		}
	}

	/// Block `id` (`focus`: its tab's focused block).
	fn block(&self, id: u64, focus: Option<u64>) -> Block {
		use stencil_files::proto::path_string;
		let saved = self.structure.panes.iter().find(|p| p.id == id);
		let info = self.panes.iter().find(|p| p.pane == id);
		let pip = self.structure.tabs.iter().find_map(|t| t.pip(id));
		Block {
			id,
			// A note is called by its title (it has no file name).
			title: info
				.map(|p| p.title.clone())
				.or_else(|| {
					saved
						.and_then(|p| p.file.as_ref())
						.and_then(|f| f.title.clone())
				})
				.unwrap_or_default(),
			cwd: info.map_or_else(|| saved.map_or_default(|p| path_string(&p.cwd)), |p| p.cwd.clone()),
			program: info.map_or_default(|p| p.program.clone()),
			args: info.map_or_default(|p| p.args.clone()),
			command: saved.and_then(|p| p.command.clone()),
			browser: saved.and_then(|p| p.browser.clone()),
			file: saved.and_then(|p| p.file.as_ref()).map(|f| f.path.clone()),
			procs: saved.is_some_and(|p| p.procs.is_some()),
			git: saved
				.and_then(|p| p.git.as_ref())
				.map(|g| path_string(&g.root)),
			sqlite: saved.and_then(|p| p.sqlite.as_ref()).map(|b| {
				b.target
					.path()
					.map_or_else(|| String::from(MEMORY_DB), path_string)
			}),
			notebook: saved
				.and_then(|p| p.notebook.as_ref())
				.map(|b| path_string(&b.path)),
			board: saved
				.and_then(|p| p.board.as_ref())
				.map(|b| path_string(&b.path)),
			canvas: saved
				.and_then(|p| p.canvas.as_ref())
				.map(|b| b.canvas.clone()),
			screen: saved
				.and_then(|p| p.screen.as_ref())
				.map(|s| s.display.clone().unwrap_or_default()),
			profile: saved
				.and_then(|p| p.profiler.as_ref())
				.map(|b| b.process.clone()),
			carly: saved.is_some_and(|p| p.carly),
			chooser: saved.is_some_and(|p| p.chooser),
			workplane: saved.is_some_and(|p| p.workplane.is_some()),
			cols: info.map_or_default(|p| p.cols),
			rows: info.map_or_default(|p| p.rows),
			exited: info.and_then(|p| p.exited),
			keep_open: info.is_some_and(|p| p.keep_open),
			hibernated: info.is_some_and(|p| p.hibernated),
			keep_awake: info.is_some_and(|p| p.keep_awake),
			end_on_success: saved.is_some_and(|p| p.end_on_success),
			focused: focus == Some(id),
			live: info.is_some(),
			pip: pip.map(Floating::from),
		}
	}

	/// The block `spec` names (see the [module docs](self)).
	///
	/// # Errors
	/// When no block has that name, or several do.
	pub fn resolve(&self, spec: &str) -> io::Result<u64> {
		self.resolve_near(spec, None)
	}

	/// [`Script::resolve`], preferring blocks in block `near`'s tab, then
	/// its session (`move nvim below shell`: the shell beside nvim).
	///
	/// # Errors
	/// When no block has that name, or several do.
	pub fn resolve_near(&self, spec: &str, near: Option<u64>) -> io::Result<u64> {
		let found = match lookup(&self.structure, &self.named(false), spec, near) {
			// Program names the daemon has to be asked for.
			Err(Miss::Nothing(_)) => lookup(&self.structure, &self.named(true), spec, near),
			found => found,
		};
		found.map_err(Miss::into_error)
	}

	/// The session `spec` names: its id or name (any case).
	///
	/// # Errors
	/// When there is no such session.
	pub fn session(&self, spec: &str) -> io::Result<u64> {
		self.structure.session_named(spec).ok_or_else(|| {
			let names: Vec<&str> = self
				.structure
				.spaces
				.iter()
				.map(|s| s.name.as_str())
				.collect();
			io::Error::new(
				io::ErrorKind::NotFound,
				format!("no session is called `{spec}` (sessions: {})", names.join(", ")),
			)
		})
	}

	/// The session shown (by the window that published last).
	///
	/// # Errors
	/// When there is no session.
	pub fn shown_session(&self) -> io::Result<u64> {
		let s = &self.structure;
		s.spaces
			.iter()
			.find(|x| x.id == s.space)
			.or_else(|| s.spaces.first())
			.map(|x| x.id)
			.ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::NotFound,
					stencil_i18n::tr!("daemon.script.there_no_session",).into_owned(),
				)
			})
	}

	/// Every block with the names it goes by; with `processes`, the daemon
	/// is asked what runs in front of each live one.
	fn named(&self, processes: bool) -> Vec<Named> {
		let mut ids: Vec<u64> = self
			.structure
			.tabs
			.iter()
			.flat_map(SavedTab::blocks)
			.collect();
		// Parked blocks, which no tab holds, and the daemon's other panes,
		// each once (a parked terminal is both).
		let parked = self.structure.spaces.iter().flat_map(|s| s.park.cards());
		for id in parked.chain(self.panes.iter().map(|p| p.pane)) {
			if !ids.contains(&id) {
				ids.push(id);
			}
		}
		ids.into_iter()
			.map(|id| {
				let block = self.block(id, None);
				let mut names: Vec<String> = Vec::new();
				if let Some(word) = block
					.command
					.as_deref()
					.and_then(|c| c.split_whitespace().next())
				{
					names.push(basename(word));
				}
				if !block.program.is_empty() {
					names.push(basename(&block.program));
				}
				if block.browser.is_some() {
					names.push(String::from("browser"));
				}
				if block.procs {
					names.push(String::from("processes"));
				}
				if block.git.is_some() {
					names.push(String::from("git"));
				}
				if block.sqlite.is_some() {
					names.push(String::from("database"));
				}
				if block.notebook.is_some() {
					names.push(String::from("notebook"));
				}
				if block.board.is_some() {
					names.push(String::from("board"));
				}
				if block.canvas.is_some() {
					names.push(String::from("canvas"));
				}
				if block.screen.is_some() {
					names.push(String::from("screen"));
				}
				if block.profile.is_some() {
					names.push(String::from("profile"));
				}
				if block.carly {
					names.push(String::from("carly"));
				}
				if block.workplane {
					names.push(String::from("workplane"));
				}
				if processes
					&& block.live
					&& block.exited.is_none()
					&& let Ok(process) = self.client.process(id)
				{
					names.extend(process_names(&process));
				}
				Named { id, title: block.title, names }
			})
			.collect()
	}

	/// A fresh id from this connection's block.
	const fn id(&mut self) -> u64 {
		let id = self.next;
		self.next += 1;
		id
	}

	/// Starts a block as `launch` says (in `cwd` unless it names one), in
	/// its tab's sandbox when the tab has `limits`, and returns it as the
	/// structure keeps it.
	fn start(
		&mut self,
		launch: &Launch,
		words: &[String],
		cwd: String,
		limits: Option<TabLimits>,
	) -> SavedPane {
		let id = self.id();
		let cwd = launch.cwd.clone().unwrap_or(cwd);
		let settings = crate::settings::Settings::load();
		let (program, args, command) = launch.resolve(settings.shell_program(), words);
		self.client.start(Spawn {
			pane: id,
			cwd: cwd.clone(),
			program,
			args,
			cols: 80,
			rows: 24,
			theme: None,
			keep_open: launch.keep_open,
			prompt: settings.prompt(),
			plugin: None,
			limits,
			reopens: None,
			folder_of: None,
		});
		SavedPane {
			id,
			cwd: PathBuf::from(cwd),
			no_agent: launch.no_agent && (command.is_some() || !words.is_empty()),
			command,
			browser: None,
			profile: None,
			private: false,
			zoom: None,
			sent: 0,
			tabs: None,
			file: None,
			procs: None,
			git: None,
			sqlite: None,
			notebook: None,
			board: None,
			canvas: None,
			screen: None,
			profiler: None,
			disasm: None,
			explorer: None,
			github: None,
			carly: false,
			chooser: false,
			folder_of: None,
			workplane: None,
			restored: false,
			note: None,
			plugin: None,
			end_on_success: launch.end_on_success,
		}
	}

	/// Where a new tab of session `session` starts: its focused block's
	/// directory; when it has no tab, its Start folder, else the host's
	/// (`~`).
	fn tab_cwd(&self, session: u64) -> String {
		if let Some(at) = self.structure.shown_tab_of(session) {
			return self.cwd_of(self.structure.tabs[at].focus);
		}
		let space = self.structure.spaces.iter().find(|s| s.id == session);
		crate::settings::Settings::start_folder_for(
			space.and_then(|s| s.start_folder.as_deref()),
			&crate::session::home_dir(),
			|| PathBuf::from("~"),
		)
		.to_string_lossy()
		.into_owned()
	}

	/// Block `pane`'s directory, for blocks started beside it.
	fn cwd_of(&self, pane: u64) -> String {
		self.block(pane, None).cwd
	}

	/// Edits the structure with `edit` and publishes it, after checking the
	/// blocks started for it (`started`) did start; what `edit` returned.
	///
	/// The daemon takes the edited structure only over the one it was
	/// edited from ([`Script::publish`]). When another client's came in
	/// meanwhile (two `tern new tab` at once), that one loads and `edit`
	/// goes again over it, so neither change is lost; `edit` checks again
	/// what it needs (the block it splits may have closed meanwhile). An
	/// edit that fails ends the programs started for it: none is left
	/// running in no tab.
	///
	/// # Errors
	/// When a program could not start or `edit` fails (nothing is published
	/// then), other clients' structures kept coming in for
	/// [`SWAP_WITHIN`], or the daemon does not answer.
	fn commit<T>(
		&mut self,
		started: &[u64],
		mut edit: impl FnMut(&mut Self) -> io::Result<T>,
	) -> io::Result<T> {
		if !started.is_empty() {
			// A failed start is answered before this question.
			let inspect = match self.client.inspect() {
				Ok(inspect) => inspect,
				Err(error) => return Err(self.abandon(started, error)),
			};
			let failed = self.client.updates().into_iter().find_map(|u| match u {
				Update::Failed { error, .. } => Some(error),
				_ => None,
			});
			if let Some(error) = failed {
				let error = io::Error::other(format!("the program could not start: {error}"));
				return Err(self.abandon(started, error));
			}
			// The blocks started are among the panes from now on.
			self.held = inspect.layout.is_some();
			self.panes = inspect.panes;
			self.clients = inspect.clients;
		}
		let deadline = Instant::now() + SWAP_WITHIN;
		loop {
			let done = match edit(self) {
				Ok(done) => done,
				Err(error) => return Err(self.abandon(started, error)),
			};
			match self.publish() {
				Ok(true) => return Ok(done),
				// Another client's structure came in since this one loaded:
				// the edit goes again over that one.
				Ok(false) if Instant::now() < deadline => {
					if let Err(error) = self.reload() {
						return Err(self.abandon(started, error));
					}
				},
				Ok(false) => {
					let error = io::Error::new(
						io::ErrorKind::TimedOut,
						stencil_i18n::tr!("daemon.script.other_clients_kept_changing_sessions_so",)
							.into_owned(),
					);
					return Err(self.abandon(started, error));
				},
				Err(error) => return Err(self.abandon(started, error)),
			}
		}
	}

	/// Publishes the edited structure when it changed: to go in only over
	/// the revision it was loaded at ([`Client::swap_layout`]), or, to a
	/// daemon before [`wire::SWAP_LEVEL`], as a window does, waiting until
	/// the daemon has it. False when another client's structure came in
	/// since it was loaded (the daemon keeps that one).
	///
	/// # Errors
	/// When the daemon does not answer.
	fn publish(&mut self) -> io::Result<bool> {
		let had_reveal = self.structure.reveal.is_some();
		let json = serde_json::to_string(&self.structure).map_err(io::Error::other)?;
		if !had_reveal && self.published_layout.as_deref() == Some(json.as_str()) {
			return Ok(true);
		}
		if self.client.swaps_layouts() {
			match self.client.swap_layout(self.revision, json.clone())? {
				Some(revision) => self.revision = revision,
				None => return Ok(false),
			}
		} else {
			self.client.publish(json.clone());
			// Fence the published layout on the daemon and refresh the pane
			// and client lists without re-decoding the structure just
			// serialized.
			let inspect = self.client.inspect()?;
			self.held = inspect.layout.is_some();
			self.panes = inspect.panes;
			self.clients = inspect.clients;
		}
		if had_reveal {
			self.structure.reveal = None;
			self.published_layout = serde_json::to_string(&self.structure).ok();
		} else {
			self.published_layout = Some(json);
		}
		Ok(true)
	}

	/// Ends the programs of blocks `ended`, which the published structure
	/// no longer holds, and loads what runs again.
	///
	/// # Errors
	/// When the daemon does not answer.
	fn end(&mut self, ended: &[u64]) -> io::Result<()> {
		// Windows drop the blocks from the structure before their
		// programs end.
		for &pane in ended {
			self.client.kill(pane);
		}
		self.reload()
	}

	/// Gives up an edit that failed with `error`: ends the programs started
	/// for it (`started`), so none is left running in no tab, and loads
	/// what runs again in place of the half-edited structure. Returns
	/// `error`.
	fn abandon(&mut self, started: &[u64], error: io::Error) -> io::Error {
		for &pane in started {
			self.client.kill(pane);
		}
		// Also waits until the daemon ended them: the command exits next.
		if let Err(reload) = self.reload() {
			tracing::debug!(error = %reload, "cannot load the daemon's state after a failed edit");
		}
		error
	}

	/// Creates session `name` with one tab running `launch`.
	///
	/// # Errors
	/// When the name is blank or taken, or the program cannot start.
	pub fn new_session(&mut self, name: &str, launch: &Launch) -> io::Result<Created> {
		self.new_session_with_args(name, launch, &[])
	}

	pub(super) fn new_session_with_args(
		&mut self,
		name: &str,
		launch: &Launch,
		words: &[String],
	) -> io::Result<Created> {
		let name = name.trim();
		if name.is_empty() {
			return Err(invalid("a session needs a name"));
		}
		if self.structure.spaces.iter().any(|s| s.name == name) {
			return Err(invalid(format!("a session is already called `{name}`")));
		}
		let session = self.id();
		let tab = self.id();
		let pane = self.start(launch, words, String::from("~"), None);
		let block = pane.id;
		let key = crate::session::webdata::space_key();
		self.commit(&[block], |s| {
			if s.structure.spaces.iter().any(|x| x.name == name) {
				return Err(invalid(format!("a session is already called `{name}`")));
			}
			s.structure
				.add_session(session, name, key.clone(), Some(tab));
			s.structure.open_tab(session, tab, pane.clone());
			Ok(())
		})?;
		Ok(Created { session, tab, block })
	}

	/// Opens a tab running `launch` in the session `name` names (its id or
	/// name, any case, as [`Script::session`]), created with that tab as its
	/// first when there is none. Several scripts doing so at once make one
	/// session. A session made here keeps its name when its tab is renamed,
	/// so the next call finds it.
	///
	/// # Errors
	/// When the name is blank or the program cannot start.
	pub(super) fn new_tab_in_named(
		&mut self,
		name: &str,
		launch: &Launch,
		words: &[String],
	) -> io::Result<Created> {
		let name = name.trim();
		if name.is_empty() {
			return Err(invalid("a session needs a name"));
		}
		let cwd = self
			.structure
			.session_named(name)
			.map_or_else(|| String::from("~"), |session| self.tab_cwd(session));
		let made = self.id();
		let tab = self.id();
		let pane = self.start(launch, words, cwd, None);
		let block = pane.id;
		let key = crate::session::webdata::space_key();
		let session = self.commit(&[block], |s| {
			// Looked up again: another client may have made or ended it
			// meanwhile.
			let session = s.structure.session_named(name).unwrap_or_else(|| {
				s.structure.add_session(made, name, key.clone(), None);
				made
			});
			s.structure.open_tab(session, tab, pane.clone());
			Ok(session)
		})?;
		Ok(Created { session, tab, block })
	}

	/// Ends session `session`'s programs and removes it (the only session
	/// stays, empty, as in a window).
	///
	/// # Errors
	/// When the daemon does not answer.
	pub fn kill_session(&mut self, session: u64) -> io::Result<()> {
		let ended = self.commit(&[], |s| Ok(s.structure.remove_session(session)))?;
		self.end(&ended)
	}

	/// Gives session `session` an independent name, preserving its tab's title.
	///
	/// # Errors
	/// When the name is blank or there is no such session.
	pub fn rename_session(&mut self, session: u64, name: &str) -> io::Result<()> {
		let name = name.trim();
		if name.is_empty() {
			return Err(invalid("a session needs a name"));
		}
		self.commit(&[], |s| {
			let space = s
				.structure
				.spaces
				.iter()
				.position(|x| x.id == session)
				.ok_or_else(|| invalid("no such session"))?;
			s.structure.override_session_name(space, name);
			Ok(())
		})
	}

	/// Opens a tab in session `session` running `launch` (by default in
	/// the session's focused block's directory).
	///
	/// # Errors
	/// When there is no such session or the program cannot start.
	pub fn new_tab(&mut self, session: u64, launch: &Launch) -> io::Result<Created> {
		self.new_tab_with_args(session, launch, &[])
	}

	pub(super) fn new_tab_with_args(
		&mut self,
		session: u64,
		launch: &Launch,
		words: &[String],
	) -> io::Result<Created> {
		if self.structure.spaces.iter().all(|s| s.id != session) {
			return Err(invalid("no such session"));
		}
		let cwd = self.tab_cwd(session);
		let tab = self.id();
		let pane = self.start(launch, words, cwd, None);
		let block = pane.id;
		self.commit(&[block], |s| {
			// Another client may have ended the session meanwhile.
			if s.structure.spaces.iter().all(|x| x.id != session) {
				return Err(invalid("no such session"));
			}
			s.structure.open_tab(session, tab, pane.clone());
			Ok(())
		})?;
		Ok(Created { session, tab, block })
	}

	/// Splits block `pane` along `axis` (`Row`: a new block on its right;
	/// `Column`: below it) with a block running `launch` (by default in
	/// `pane`'s directory).
	///
	/// # Errors
	/// When `pane` is in no tab, floats or has its tab to itself, or the
	/// program cannot start.
	pub fn split(&mut self, pane: u64, axis: Axis, launch: &Launch) -> io::Result<Created> {
		self.split_with_args(pane, axis, launch, &[])
	}

	pub(super) fn split_with_args(
		&mut self,
		pane: u64,
		axis: Axis,
		launch: &Launch,
		words: &[String],
	) -> io::Result<Created> {
		let at = self
			.structure
			.tab_of(pane)
			.ok_or_else(|| not_in_tab(pane))?;
		if self.structure.tabs[at].pip(pane).is_some() {
			return Err(invalid("a picture in picture does not split; dock it first"));
		}
		if self.structure.indivisible(pane) {
			return Err(invalid(WHOLE_TAB));
		}
		let (session, tab) = (self.structure.tabs[at].space, self.structure.tabs[at].id);
		let limits = self.structure.tabs[at].limits.of_tab(tab);
		if limits.is_some() && !self.client.runs_limits() {
			return Err(invalid(
				"this tab has resource limits, which the session daemon predates: restart it (Restart \
				 session daemon) first",
			));
		}
		let cwd = self.cwd_of(pane);
		let new = self.start(launch, words, cwd, limits);
		let block = new.id;
		let split = self.id();
		self.commit(&[block], |s| {
			// Another client may have closed, moved or floated the block
			// meanwhile: then it does not split.
			let at = s.structure.tab_of(pane).ok_or_else(|| not_in_tab(pane))?;
			if s.structure.tabs[at].pip(pane).is_some() {
				return Err(invalid("a picture in picture does not split; dock it first"));
			}
			if s.structure.tabs[at].id != tab {
				return Err(invalid(format!("block {pane} moved to another tab meanwhile")));
			}
			if !s.structure.split(pane, new.clone(), split, axis) {
				return Err(not_in_tab(pane));
			}
			Ok(())
		})?;
		Ok(Created { session, tab, block })
	}

	/// Closes block `pane` and ends its program; its pictures in picture
	/// follow the block taking its area over. The last block closes its
	/// tab, unless a picture in picture floats over it: that lands as the
	/// tab's block. A Workplane closes with what lies on its plane.
	///
	/// # Errors
	/// When the daemon does not answer.
	pub fn close(&mut self, pane: u64) -> io::Result<()> {
		let tab = self.id();
		let mut ended = self.commit(&[], |s| Ok(s.structure.close(pane, tab)))?;
		// A block in no tab still ends.
		if !ended.contains(&pane) {
			ended.push(pane);
		}
		self.end(&ended)
	}

	/// Moves block `pane` to `to` (a tab it leaves empty closes).
	///
	/// # Errors
	/// When either block is in no tab, or it cannot go there.
	pub fn move_block(&mut self, pane: u64, to: Move) -> io::Result<()> {
		let id = self.id();
		match to {
			Move::Beside(dir, target) => self.commit(&[], |s| {
				s.structure
					.move_beside(pane, target, dir, id)
					.map_err(invalid)
			}),
			Move::Tab(number) => {
				self.commit(&[], |s| s.structure.move_to_tab(pane, number, id).map_err(invalid))
			},
			Move::NewTab => {
				self.commit(&[], |s| s.structure.move_to_new_tab(pane, id).map_err(invalid))
			},
			Move::Window { key, tab } => self.move_to_window(pane, &key, tab),
		}
	}

	/// Moves block `pane` (with `tab`, its whole tab) into a new tab of
	/// window key `key`'s session shown, shown there; its programs keep
	/// running. The destination's structure goes first: its naming the
	/// panes has the daemon hand them to that key.
	///
	/// # Errors
	/// When `key` is this script's own or names no window, the daemon
	/// predates handing panes between windows, the block is in no tab, or
	/// the daemon does not answer.
	fn move_to_window(&mut self, pane: u64, key: &str, tab: bool) -> io::Result<()> {
		if key == self.key {
			return Err(invalid(format!("the block is already in window {}", spell_window(key))));
		}
		if !self.client.hands_off() {
			return Err(io::Error::other(
				stencil_i18n::tr!("daemon.script.session_predates_moving_blocks_between_windows",)
					.into_owned(),
			));
		}
		let mut to = self.in_window(key)?;
		to.check_window(key)?;
		let new_tab = to.id();
		let new_space = to.id();
		let take = |s: &mut Structure| {
			if tab {
				s.take_tab(pane)
			} else {
				s.take_block(pane, new_tab)
			}
		};
		let (moved, panes) = take(&mut self.structure.clone()).map_err(invalid)?;
		to.commit(&[], |there| {
			there
				.structure
				.land_tab(moved.clone(), panes.clone(), new_space);
			Ok(())
		})?;
		self.commit(&[], |s| {
			// Taken out by another client meanwhile: nothing left to take.
			if s.structure.tab_of(pane).is_none() {
				return Ok(());
			}
			take(&mut s.structure).map(drop).map_err(invalid)
		})
	}

	/// Floats block `pane` as a picture in picture over block `over` (a
	/// block of a split, in its tab or another) in `corner`, or places one
	/// that floats again. A block popping out of its split floats by
	/// default over the block taking its area over, in that block's corner
	/// nearest it; its own pictures in picture follow that block.
	///
	/// # Errors
	/// When either block is in no tab, `over` floats itself or has its tab
	/// to itself, or `pane` is its tab's only block.
	pub fn pip(&mut self, pane: u64, over: Option<u64>, corner: Option<Corner>) -> io::Result<()> {
		let raised = self.id();
		self.commit(&[], |s| {
			s.structure
				.float(pane, over, corner, raised)
				.map_err(invalid)
		})
	}

	/// Docks picture in picture `pane` back into its tab's split; it takes
	/// focus. With no `dir`, exactly where it floated from while those
	/// blocks are still together, else beside its owner on the side its
	/// corner faces; with `dir`, beside its owner on that side, taking half
	/// of its area.
	///
	/// # Errors
	/// When `pane` is in no tab or does not float.
	pub fn dock(&mut self, pane: u64, dir: Option<Dir>) -> io::Result<()> {
		let split = self.id();
		self.commit(&[], |s| s.structure.dock(pane, dir, split).map_err(invalid))
	}

	/// Names block `pane`'s tab, including its session while they share a
	/// name. A blank name goes back to the block's label.
	///
	/// # Errors
	/// When `pane` is in no tab.
	pub fn rename_tab(&mut self, pane: u64, name: Option<&str>) -> io::Result<()> {
		let name = name.map(str::trim).filter(|n| !n.is_empty());
		self.commit(&[], |s| {
			let at = s.structure.tab_of(pane).ok_or_else(|| not_in_tab(pane))?;
			s.structure.name_tab(at, name);
			Ok(())
		})
	}

	/// Focuses block `pane` in its tab and shows that tab: the windows of
	/// the window key this script connected as switch to it, others don't.
	///
	/// # Errors
	/// When `pane` is in no tab.
	pub fn focus(&mut self, pane: u64) -> io::Result<()> {
		self.commit(&[], |s| {
			if s.structure.focus(pane) {
				Ok(())
			} else {
				Err(not_in_tab(pane))
			}
		})
	}

	/// Types `command` and Enter into block `pane`.
	///
	/// # Errors
	/// When the daemon refuses the input or does not answer.
	pub fn run(&self, pane: u64, command: &str) -> io::Result<()> {
		self.client.input(pane, format!("{command}\r").as_bytes());
		self.client.input_fence(pane)
	}

	/// Types `text` into block `pane` as it is.
	///
	/// # Errors
	/// When the daemon refuses the input or does not answer.
	pub fn type_text(&self, pane: u64, text: &str) -> io::Result<()> {
		self.client.input(pane, text.as_bytes());
		self.client.input_fence(pane)
	}

	/// Presses the keys `combos` names in block `pane`, in order (`Up`,
	/// `Ctrl+c`; see [`wire::parse_combo`]).
	///
	/// # Errors
	/// When a combo names no key (none is pressed then), or the daemon
	/// refuses the input or does not answer.
	pub fn send_keys(&self, pane: u64, combos: &[impl AsRef<str>]) -> io::Result<()> {
		if let Some(bad) = combos
			.iter()
			.find(|c| wire::parse_combo(c.as_ref()).is_none())
		{
			return Err(invalid(format!("unknown key `{}`", bad.as_ref())));
		}
		for combo in combos {
			self.client.key(pane, combo.as_ref()).map_err(invalid)?;
		}
		self.client.input_fence(pane)
	}

	/// Pastes `text` into block `pane` (bracketed when its program asked).
	///
	/// # Errors
	/// When the daemon refuses the input or does not answer.
	pub fn paste(&self, pane: u64, text: &str) -> io::Result<()> {
		self.client.paste(pane, text, Vec::new());
		self.client.input_fence(pane)
	}

	/// A pointer event in block `pane` at cell `col`,`row` (reported when
	/// its program tracks the mouse).
	///
	/// # Errors
	/// When the daemon refuses the input or does not answer.
	pub fn mouse(
		&self,
		pane: u64,
		action: MouseAction,
		button: Option<MouseButton>,
		(col, row): (u16, u16),
		mods: Mods,
	) -> io::Result<()> {
		self.client.mouse(pane, action, button, col, row, mods);
		self.client.input_fence(pane)
	}

	/// Keeps block `pane` after its program exits, or lets it close.
	///
	/// # Errors
	/// When the daemon does not answer.
	pub fn keep_open(&self, pane: u64, on: bool) -> io::Result<()> {
		self.client.set_keep_open(pane, on);
		self.client.inspect().map(drop)
	}

	/// Puts block `pane` to sleep: the daemon stops its program and keeps
	/// its surface on disk until it wakes (a block it cannot resume stays
	/// awake).
	///
	/// # Errors
	/// When the daemon predates hibernation, refuses or does not answer.
	pub fn hibernate(&self, pane: u64) -> io::Result<()> {
		self
			.client
			.sleep_command(|id| wire::Request::Hibernate { id, pane })
	}

	/// Wakes sleeping block `pane`: the daemon runs its program again.
	///
	/// # Errors
	/// When the daemon predates hibernation, refuses or does not answer.
	pub fn wake(&self, pane: u64) -> io::Result<()> {
		self
			.client
			.sleep_command(|id| wire::Request::Wake { id, pane })
	}

	/// Pins block `pane` awake (`on`), or lets hibernation take it again.
	///
	/// # Errors
	/// When the daemon predates hibernation, refuses or does not answer.
	pub fn keep_awake(&self, pane: u64, on: bool) -> io::Result<()> {
		self
			.client
			.sleep_command(|id| wire::Request::SetKeepAwake { id, pane, on })
	}

	/// Waits until block `pane` meets `until`, at most `timeout`; its
	/// program's exit status for [`Until::Exit`].
	///
	/// # Errors
	/// When there is no such block, it is closed or can no longer meet the
	/// condition, or the time runs out ([`io::ErrorKind::TimedOut`]).
	pub fn wait(
		&self,
		pane: u64,
		until: Until,
		timeout: Option<Duration>,
	) -> io::Result<Option<i32>> {
		self.client.wait(pane, until, timeout)
	}

	/// Block `pane`'s screen as `format`, with the extras selected by `what`.
	///
	/// # Errors
	/// When there is no such block.
	pub fn capture(
		&self,
		pane: u64,
		format: CaptureFormat,
		what: stencil_term::Capture,
	) -> io::Result<String> {
		self.client.capture(pane, format, what)
	}

	/// Block `pane`'s program and the job in front of its terminal.
	///
	/// # Errors
	/// When there is no such block.
	pub fn process(&self, pane: u64) -> io::Result<ProcessInfo> {
		self.client.process(pane)
	}

	/// Runs the browser automation op `json` in a window (`tern browser`),
	/// waiting at most `timeout`; the answer's JSON.
	///
	/// # Errors
	/// When the time runs out ([`io::ErrorKind::TimedOut`]) or the daemon
	/// goes away.
	pub fn browser(&self, json: &str, timeout: Option<Duration>) -> io::Result<String> {
		self.client.browser(json, timeout)
	}

	/// Whether a window on this machine shows this script's window key.
	fn window_here(&self) -> bool {
		// A daemon that does not say its clients' keys is taken at its word.
		self.clients.iter().any(|c| {
			c.kind == ClientKind::Window && c.window.as_ref().is_none_or(|key| *key == self.key)
		})
	}

	/// Runs world command `line` in the window on this machine that shows
	/// this script's window key ([`Self::window_here`]), relayed as
	/// `tern ctl`'s lines are ([`Client::control`]).
	///
	/// # Errors
	/// When the window refuses the line (its error says why) or the daemon
	/// goes away.
	fn window_command(&self, line: &str) -> io::Result<()> {
		answered(&self.client.control(line, None)?).map(drop)
	}

	/// Parks block `pane` as Park pane does: out of every tab, its program
	/// running on. A window on this machine showing its session parks it;
	/// with none (a host shown from another machine, or by nobody) the
	/// structure is edited as for [`Self::move_block`].
	///
	/// # Errors
	/// When the block is in no tab, parked already or has its tab to
	/// itself, or the daemon does not answer.
	pub fn park(&mut self, pane: u64) -> io::Result<()> {
		if self.window_here() {
			return self.window_command(&format!("park block {pane}"));
		}
		let tab = self.id();
		self.commit(&[], |s| s.structure.park(pane, tab).map_err(invalid))
	}

	/// Brings parked block `pane` back in a tab of its own, last in session
	/// `space` (`None`: the session that parked it); windows show it when
	/// `focus`, else go on showing what they showed. Done where
	/// [`Self::park`] is.
	///
	/// # Errors
	/// When the block is not parked, the session is gone or on another
	/// host, or the daemon does not answer.
	pub fn unpark(&mut self, pane: u64, space: Option<u64>, focus: bool) -> io::Result<()> {
		if self.window_here() {
			let space = space.map_or_else(String::new, |space| format!(" in {space}"));
			let quiet = if focus { "" } else { " quiet" };
			return self.window_command(&format!("park unpark {pane}{space}{quiet}"));
		}
		let tab = self.id();
		self.commit(&[], |s| {
			s.structure.unpark(pane, space, tab).map_err(invalid)?;
			if focus {
				s.structure.focus(pane);
			}
			Ok(())
		})
	}

	/// Follows `events` as they happen.
	pub fn events(&self, events: Events) -> EventFeed {
		self.client.subscribe(events)
	}

	/// Whether a window shows the sessions (one on this machine or through
	/// the network service).
	pub fn viewed(&self) -> bool {
		self
			.clients
			.iter()
			.any(|c| matches!(c.kind, ClientKind::Window | ClientKind::Remote))
	}

	/// Opens `files` in file blocks as `place` says ([`open::Place`]),
	/// beside block `near` (else the focused block of the tab shown; with
	/// no tab, in a tab of their own): the first where `place` says, the
	/// rest stacked after it. The first takes focus and every window shows
	/// it, unless it is a preview. Returns the blocks, in the order of
	/// `files`.
	///
	/// # Errors
	/// When `--preview` names several files, or the daemon does not answer.
	pub fn open(
		&mut self,
		files: &[Target],
		place: open::Place,
		near: Option<u64>,
	) -> io::Result<Vec<u64>> {
		if place == open::Place::Preview && files.len() > 1 {
			return Err(invalid("a preview shows one file"));
		}
		let settings = crate::settings::Settings::load();
		self.commit(&[], |s| s.place_files(files, place, near, &settings))
	}

	/// Puts `files` in file blocks in the structure as [`Script::open`]
	/// says; the blocks, in the order of `files`.
	///
	/// # Errors
	/// When a database a file names does not read.
	fn place_files(
		&mut self,
		files: &[Target],
		place: open::Place,
		near: Option<u64>,
		settings: &crate::settings::Settings,
	) -> io::Result<Vec<u64>> {
		use open::Place as P;
		let rendered = settings.files.markdown_rendered;
		let s = &self.structure;
		let anchor = near
			.filter(|&p| s.tab_of(p).is_some())
			.or_else(|| s.shown_tab_of(s.space).map(|at| s.tabs[at].focus));
		let mut blocks = Vec::with_capacity(files.len());
		let mut last: Option<u64> = None;
		for target in files {
			let path = Path::new(&target.path);
			match classify_target(path, target.goto().is_some(), &settings.sqlite) {
				TargetKind::Profile => {
					let block = ProfileBlock::recorded(path.to_path_buf());
					let (id, reused) = self.place_profile(block, place, anchor, last);
					if !reused {
						last = Some(id);
					}
					blocks.push(id);
					continue;
				},
				kind @ (TargetKind::Sqlite | TargetKind::TextTable | TargetKind::Project) => {
					let block =
						database_block(path, kind == TargetKind::Project, false, Startup::default())?;
					let (id, reused) = self.place_database(block, place, anchor, last);
					if !reused {
						last = Some(id);
					}
					blocks.push(id);
					continue;
				},
				TargetKind::Notebook => {
					let block = NotebookBlock::new(PathBuf::from(&target.path));
					let (id, reused) = self.place_notebook(block, place, anchor, last);
					if !reused {
						last = Some(id);
					}
					blocks.push(id);
					continue;
				},
				TargetKind::File => {},
			}
			let goto = target.goto();
			let kind = stencil_code::Kind::guess(path);
			let line = target.line.map(stencil_code::LineRange::from);
			let reuse = matches!(place, P::Default | P::Preview)
				.then(|| self.structure.showing(&target.path))
				.flatten();
			if let Some(id) = reuse {
				if let Some(file) = self.structure.file_mut(id) {
					file.goto = goto;
					if let (Some(line), Some(mode)) = (line, stencil_code::Mode::parse(&file.mode)) {
						line_mode(kind, path, mode, line)
							.name()
							.clone_into(&mut file.mode);
					}
				}
				blocks.push(id);
				continue;
			}
			let saved = SavedFile {
				path: target.path.clone(),
				mode: opening_mode(kind, path, rendered, line).name().to_owned(),
				line: 0,
				col: 0,
				sel: None,
				top: 0,
				top_col: 0,
				dy: 0.0,
				zoom: None,
				preview: place == P::Preview,
				title: None,
				dirty: false,
				goto,
			};
			let cwd = path
				.parent()
				.map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
			if place == P::Preview
				&& let Some(slot) = anchor.and_then(|a| self.structure.preview_slot(a))
			{
				if let Some(pane) = self.structure.panes.iter_mut().find(|p| p.id == slot) {
					pane.cwd = cwd;
					pane.file = Some(saved);
				}
				blocks.push(slot);
				continue;
			}
			let id = self.id();
			let pane = SavedPane {
				id,
				cwd,
				command: None,
				no_agent: false,
				browser: None,
				profile: None,
				private: false,
				zoom: None,
				sent: 0,
				tabs: None,
				file: Some(saved),
				procs: None,
				git: None,
				sqlite: None,
				notebook: None,
				disasm: None,
				explorer: None,
				github: None,
				board: None,
				canvas: None,
				screen: None,
				profiler: None,
				carly: false,
				chooser: false,
				folder_of: None,
				workplane: None,
				restored: false,
				note: None,
				plugin: None,
				end_on_success: false,
			};
			self.place_pane(pane, place, anchor, last);
			last = Some(id);
			blocks.push(id);
		}
		if place != P::Preview
			&& let Some(&first) = blocks.first()
		{
			self.structure.focus(first);
		}
		Ok(blocks)
	}

	/// Opens database `db` (`tern db`) in a SQLite block as `place` says,
	/// beside block `near` (else the focused block of the tab shown); it
	/// takes focus and its startup runs in the window once the database
	/// opened. Returns the block.
	///
	/// # Errors
	/// When `db` names a project that doesn't read, or the daemon does not
	/// answer.
	pub fn open_database(
		&mut self,
		db: &open::Database,
		place: open::Place,
		near: Option<u64>,
	) -> io::Result<u64> {
		let path = Path::new(&db.path);
		let block = database_block(
			path,
			crate::settings::sqlite::is_project(path),
			db.read_only,
			db.startup.clone(),
		)?;
		self.commit(&[], |script| {
			let s = &script.structure;
			let anchor = near
				.filter(|&p| s.tab_of(p).is_some())
				.or_else(|| s.shown_tab_of(s.space).map(|at| s.tabs[at].focus));
			let (id, _) = script.place_database(block.clone(), place, anchor, None);
			script.structure.focus(id);
			Ok(id)
		})
	}

	/// Puts SQLite `block` where `place` says (after `last` in a batch,
	/// else beside `anchor`, else in a tab of its own), unless
	/// ([`open::Place::Default`]) a block shows the same database the same
	/// way already: that one gets `block`'s startup. Returns the block and
	/// whether it was one already there.
	fn place_database(
		&mut self,
		block: SqliteBlock,
		place: open::Place,
		anchor: Option<u64>,
		last: Option<u64>,
	) -> (u64, bool) {
		let reuse = (matches!(place, open::Place::Default | open::Place::Preview)
			&& block.project_file.is_none())
		.then(|| self.structure.showing_database(&block.target))
		.flatten();
		if let Some(id) = reuse {
			if let Some(shown) = self
				.structure
				.panes
				.iter_mut()
				.find(|p| p.id == id)
				.and_then(|p| p.sqlite.as_mut())
			{
				shown.startup = block.startup;
			}
			return (id, true);
		}
		let cwd = block
			.target
			.path()
			.and_then(Path::parent)
			.map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
		let id = self.id();
		let pane = SavedPane {
			id,
			cwd,
			command: None,
			no_agent: false,
			browser: None,
			profile: None,
			private: false,
			zoom: None,
			sent: 0,
			tabs: None,
			file: None,
			procs: None,
			git: None,
			sqlite: Some(block),
			notebook: None,
			board: None,
			canvas: None,
			screen: None,
			profiler: None,
			disasm: None,
			explorer: None,
			github: None,
			carly: false,
			chooser: false,
			folder_of: None,
			workplane: None,
			restored: false,
			note: None,
			plugin: None,
			end_on_success: false,
		};
		// A database has no preview block: it opens beside.
		let place = if place == open::Place::Preview {
			open::Place::Default
		} else {
			place
		};
		self.place_pane(pane, place, anchor, last);
		(id, false)
	}

	/// Puts notebook `block` where `place` says (after `last` in a batch,
	/// else beside `anchor`, else in a tab of its own), unless
	/// ([`open::Place::Default`]) a block shows the same notebook already.
	/// Returns the block and whether it was one already there.
	fn place_notebook(
		&mut self,
		block: NotebookBlock,
		place: open::Place,
		anchor: Option<u64>,
		last: Option<u64>,
	) -> (u64, bool) {
		let reuse = matches!(place, open::Place::Default | open::Place::Preview)
			.then(|| self.structure.showing_notebook(&block.path))
			.flatten();
		if let Some(id) = reuse {
			return (id, true);
		}
		let cwd = block
			.path
			.parent()
			.map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
		let id = self.id();
		let pane = SavedPane {
			id,
			cwd,
			command: None,
			no_agent: false,
			browser: None,
			profile: None,
			private: false,
			zoom: None,
			sent: 0,
			tabs: None,
			file: None,
			procs: None,
			git: None,
			sqlite: None,
			notebook: Some(block),
			board: None,
			canvas: None,
			screen: None,
			profiler: None,
			disasm: None,
			explorer: None,
			github: None,
			carly: false,
			chooser: false,
			folder_of: None,
			workplane: None,
			restored: false,
			note: None,
			plugin: None,
			end_on_success: false,
		};
		// A notebook has no preview block: it opens beside.
		let place = if place == open::Place::Preview {
			open::Place::Default
		} else {
			place
		};
		self.place_pane(pane, place, anchor, last);
		(id, false)
	}

	/// Puts profile `block` where `place` says (after `last` in a batch,
	/// else beside `anchor`, else in a tab of its own), unless
	/// ([`open::Place::Default`]) a block shows the same profile already.
	/// Returns the block and whether it was one already there.
	fn place_profile(
		&mut self,
		block: ProfileBlock,
		place: open::Place,
		anchor: Option<u64>,
		last: Option<u64>,
	) -> (u64, bool) {
		let reuse = matches!(place, open::Place::Default | open::Place::Preview)
			.then(|| self.structure.showing_profile(&block.path))
			.flatten();
		if let Some(id) = reuse {
			return (id, true);
		}
		let cwd = block
			.path
			.parent()
			.map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
		let id = self.id();
		let pane = SavedPane {
			id,
			cwd,
			command: None,
			no_agent: false,
			browser: None,
			profile: None,
			private: false,
			zoom: None,
			sent: 0,
			tabs: None,
			file: None,
			procs: None,
			git: None,
			sqlite: None,
			notebook: None,
			board: None,
			canvas: None,
			screen: None,
			profiler: Some(block),
			disasm: None,
			explorer: None,
			github: None,
			carly: false,
			chooser: false,
			folder_of: None,
			workplane: None,
			restored: false,
			note: None,
			plugin: None,
			end_on_success: false,
		};
		// A profile has no preview block: it opens beside.
		let place = if place == open::Place::Preview {
			open::Place::Default
		} else {
			place
		};
		self.place_pane(pane, place, anchor, last);
		(id, false)
	}

	/// Puts new `pane` where `place` says: after `last` (the block before
	/// it in a batch), else beside `anchor` (a split, unless a tab is
	/// asked for), else in a tab of its own.
	fn place_pane(
		&mut self,
		pane: SavedPane,
		place: open::Place,
		anchor: Option<u64>,
		last: Option<u64>,
	) {
		let split = self.id();
		let (first, rest) = if place == open::Place::Down {
			(Axis::Column, Axis::Row)
		} else {
			(Axis::Row, Axis::Column)
		};
		// Beside a block that has its tab to itself: a tab of its own.
		let beside = anchor
			.filter(|_| place != open::Place::Tab)
			.map(|a| self.structure.leaf_of(a))
			.filter(|&leaf| !self.structure.indivisible(leaf));
		match (last, beside) {
			(Some(previous), _) => {
				self.structure.split(previous, pane, split, rest);
			},
			(None, Some(leaf)) => {
				self.structure.split(leaf, pane, split, first);
			},
			(None, None) => {
				let space = match anchor.and_then(|a| self.structure.tab_of(a)) {
					Some(at) => self.structure.tabs[at].space,
					None => self.home_space(split),
				};
				self.structure.open_tab(space, split, pane);
			},
		}
	}

	/// The session shown, else the first; a new one when there is none.
	fn home_space(&mut self, tab: u64) -> u64 {
		if let Ok(space) = self.shown_session() {
			return space;
		}
		let id = self.id();
		self.structure.spaces.push(SavedSpace {
			id,
			name: String::from(DEFAULT_SPACE),
			color: None,
			shared_tab: Some(tab),
			key: crate::session::webdata::space_key(),
			start_folder: None,
			locked: false,
			protected: None,
			folded: false,
			note: None,
			park: Park::default(),
		});
		id
	}

	/// Waits until every block `watches` names closed or shows another
	/// file ([`open`]); true when one closed with its unsaved changes
	/// discarded. The last window leaving ends the wait, once one showed
	/// the blocks (with `launched`, the window started for them gets
	/// [`open::WINDOW_STARTUP`] to come): the blocks still open close, and
	/// one with unsaved changes counts as discarded.
	///
	/// # Errors
	/// When the daemon goes away.
	pub fn wait_closed(&mut self, watches: &mut Vec<Watch>, launched: bool) -> io::Result<bool> {
		let feed = self.client.subscribe(
			Events::LAYOUT_CHANGED
				.with(Events::CLIENT_CONNECTED)
				.with(Events::CLIENT_LEFT),
		);
		let startup = launched.then(|| Instant::now() + open::WINDOW_STARTUP);
		let (mut discarded, mut seen) = (false, false);
		loop {
			self.reload()?;
			let structure = &self.structure;
			watches.retain_mut(|w| {
				let pane = structure
					.tab_of(w.block)
					.and_then(|_| structure.panes.iter().find(|p| p.id == w.block));
				let file = pane
					.and_then(|p| p.file.as_ref())
					.filter(|f| w.shows(Path::new(&f.path)));
				let page = || {
					crate::session::page_path(pane?.browser.as_deref()?, crate::session::hosts::LOCAL)
				};
				if let Some(file) = file {
					w.saw(file.dirty);
					true
				} else if page().is_some_and(|path| w.shows(&path)) {
					// It shows the file's page.
					w.saw(false);
					true
				} else {
					discarded |= w.discarded();
					false
				}
			});
			if watches.is_empty() {
				return Ok(discarded);
			}
			if self.viewed() {
				seen = true;
			} else if seen || startup.is_some_and(|at| Instant::now() >= at) {
				discarded |= watches.iter().any(Watch::dirty);
				let tabs: Vec<u64> = watches.iter().map(|_| self.id()).collect();
				self.commit(&[], |s| {
					for (w, &tab) in watches.iter().zip(&tabs) {
						s.structure.close(w.block, tab);
					}
					Ok(())
				})?;
				return Ok(discarded);
			}
			// Out of time for the window: the next look gives up on it (a
			// connection gone fails that look).
			let heard = match startup.filter(|_| !seen) {
				Some(at) => {
					feed.recv_timeout(at.saturating_duration_since(Instant::now()));
					true
				},
				None => feed.recv().is_some(),
			};
			if !heard {
				return Err(io::Error::new(
					io::ErrorKind::ConnectionAborted,
					stencil_i18n::tr!("daemon.script.session_went_away",).into_owned(),
				));
			}
		}
	}
}

// A script's connection ends with it rather than with its process, so a
// long-lived host of scripts (`tern web serve`) keeps none it is done with
// (and a feed from [`Script::events`] ends with it).
impl Drop for Script {
	fn drop(&mut self) {
		self.client.clone().detach();
	}
}

/// A block and the names [`lookup`] knows it by.
#[derive(Clone, Debug)]
struct Named {
	/// The block.
	id:    u64,
	/// The title its program set.
	title: String,
	/// Program names, lowercase: its command's, the daemon's program, the
	/// processes running in it, `shell` at a shell prompt, `browser`.
	names: Vec<String>,
}

/// Why [`lookup`] found no one block.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Miss {
	/// No block has the name.
	Nothing(String),
	/// Several do.
	Ambiguous(String),
}

impl Miss {
	/// As an error for the caller.
	fn into_error(self) -> io::Error {
		match self {
			Self::Nothing(why) => io::Error::new(io::ErrorKind::NotFound, why),
			Self::Ambiguous(why) => io::Error::new(io::ErrorKind::InvalidInput, why),
		}
	}
}

/// The block `spec` names among `blocks` (see the [module docs](self)):
/// an id, [`FOCUSED`], an exact title, a title in any case, then a program
/// name; `session/…` looks in that session only. Several blocks of one
/// name: the one in `near`'s tab (else the tab shown), then its session.
fn lookup(s: &Structure, blocks: &[Named], spec: &str, near: Option<u64>) -> Result<u64, Miss> {
	let (space, name) = s.qualify(spec);
	let shown = |space: u64| s.shown_tab_of(space);
	if name == FOCUSED {
		return shown(space.unwrap_or(s.space))
			.map(|at| s.tabs[at].focus)
			.ok_or_else(|| Miss::Nothing(String::from("no tab is shown")));
	}
	let within: Vec<&Named> = blocks
		.iter()
		.filter(|b| space.is_none_or(|x| s.session_of(b.id) == Some(x)))
		.collect();
	if let Ok(id) = name.parse::<u64>()
		&& within.iter().any(|b| b.id == id)
	{
		return Ok(id);
	}
	let lower = name.to_lowercase();
	let tiers: [&dyn Fn(&Named) -> bool; 3] =
		[&|b: &Named| b.title == name, &|b: &Named| b.title.to_lowercase() == lower, &|b: &Named| {
			b.names.contains(&lower)
		}];
	let reference = near
		.and_then(|n| s.tab_of(n))
		.or_else(|| shown(space.unwrap_or(s.space)));
	// The session preferred next: `near`'s (a parked one's too), else the
	// reference tab's, else the one looked in.
	let home = near
		.and_then(|n| s.session_of(n))
		.or_else(|| reference.map(|r| s.tabs[r].space))
		.unwrap_or_else(|| space.unwrap_or(s.space));
	for tier in tiers {
		let found: Vec<u64> = within.iter().filter(|&&b| tier(b)).map(|b| b.id).collect();
		if found.is_empty() {
			continue;
		}
		let rank = |id: u64| {
			if reference.is_some() && s.tab_of(id) == reference {
				0
			} else if s.session_of(id) == Some(home) {
				1
			} else {
				2
			}
		};
		let best = found.iter().map(|&id| rank(id)).min().unwrap_or(2);
		let found: Vec<u64> = found.into_iter().filter(|&id| rank(id) == best).collect();
		return if let [id] = found.as_slice() {
			Ok(*id)
		} else {
			let ids: Vec<String> = found.iter().map(u64::to_string).collect();
			Err(Miss::Ambiguous(format!(
				"`{spec}` names blocks {}; name one by id or as session/block",
				ids.join(", ")
			)))
		};
	}
	Err(Miss::Nothing(format!("no block is called `{spec}`")))
}

/// The names of the processes in a block: its program, the job in front,
/// and `shell` when its shell is at the front (at its prompt).
fn process_names(process: &ProcessInfo) -> Vec<String> {
	let mut names = Vec::new();
	for p in [&process.child, &process.foreground].into_iter().flatten() {
		names.push(p.name.trim_start_matches('-').to_lowercase());
	}
	if let (Some(child), Some(front)) = (&process.child, &process.foreground)
		&& child.pid == front.pid
	{
		names.push(String::from("shell"));
	}
	names
}

/// The last part of `path`, lowercase, without a login shell's `-`.
fn basename(path: &str) -> String {
	Path::new(path)
		.file_name()
		.map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
		.trim_start_matches('-')
		.to_lowercase()
}

/// The SQLite block `tern open` or `tern db` opens for `path`: the
/// database (read-only with `read_only`), or for a DB4S project its
/// database (read-only when the project says so too) with the project to
/// apply. `startup` runs once it opened (the window opens it at once).
///
/// # Errors
/// When a project doesn't read.
fn database_block(
	path: &Path,
	project: bool,
	read_only: bool,
	mut startup: Startup,
) -> io::Result<SqliteBlock> {
	if project {
		let xml = std::fs::read_to_string(path)?;
		let head = stencil_db::sqlite::project::head(&xml, path)
			.map_err(|e| invalid(format!("{}: {e}", path.display())))?;
		let mut block = SqliteBlock::new(
			SqliteTarget::File { path: head.db, read_only: read_only || head.read_only },
			Start::Open,
		);
		block.project_file = Some(path.to_path_buf());
		startup.project = true;
		block.startup = Some(startup);
		return Ok(block);
	}
	let mut block =
		SqliteBlock::new(SqliteTarget::File { path: path.to_path_buf(), read_only }, Start::Open);
	block.startup = Some(startup);
	Ok(block)
}

/// A request that cannot be done as asked.
fn invalid(why: impl Into<String>) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidInput, why.into())
}

/// Block `pane` is in no tab.
fn not_in_tab(pane: u64) -> io::Error {
	invalid(format!("block {pane} is in no tab"))
}

/// Why a block that has its tab to itself (a Workplane, a plugin block
/// declared fullscreen) takes no split, move or picture in picture.
const WHOLE_TAB: &str = "this block has its tab to itself";

// A tab's pictures in picture and sheets, as `Session`'s `Tab` has them.
impl SavedTab {
	/// Tab `id` of session `space` with block `pane` alone in it, focused,
	/// unnamed and with no ceilings: a new tab's.
	const fn alone(id: u64, space: u64, pane: u64) -> Self {
		Self {
			id,
			space,
			name: None,
			color: None,
			limits: Limits::NONE,
			root: Node::Leaf(pane),
			focus: pane,
			zoomed: false,
			pips: Vec::new(),
			sheets: Vec::new(),
			terminal_glimpse: None,
			files: None,
			files_width: None,
		}
	}

	/// The sheet pane `pane` is, or hangs off as a tile.
	fn sheet_of(&self, pane: u64) -> Option<&Sheet> {
		self.sheets.iter().find(|s| s.holds(pane))
	}

	/// [`Self::sheet_of`], mutably.
	fn sheet_of_mut(&mut self, pane: u64) -> Option<&mut Sheet> {
		self.sheets.iter_mut().find(|s| s.holds(pane))
	}

	/// The leaf pane `pane` goes with: itself, the leaf a `PiP` floats
	/// over, or the Workplane a sheet or tile lies on.
	fn leaf_of(&self, pane: u64) -> u64 {
		if let Some(pip) = self.pip(pane) {
			return pip.owner;
		}
		match self.root {
			Node::Leaf(plane) if self.sheet_of(pane).is_some() => plane,
			_ => pane,
		}
	}

	/// Takes pane `pane` off its plane: a sheet, whose tiles come back as
	/// the pictures in picture they are off a plane (over `pane`, stacked
	/// in their order), or a tile alone. The focus, when it leaves with
	/// them, goes to the sheet a tile hung off, else to the Workplane.
	/// `None` when `pane` lies on no plane here.
	fn lift(&mut self, pane: u64) -> Option<Vec<Pip>> {
		if let Some(i) = self.sheets.iter().position(|s| s.pane == pane) {
			let sheet = self.sheets.remove(i);
			if sheet.holds(self.focus) {
				self.focus = self.root.leaves()[0];
			}
			return Some(
				sheet
					.tiles
					.into_iter()
					.map(|t| t.float(pane, t.pane))
					.collect(),
			);
		}
		let sheet = self.sheet_of_mut(pane)?;
		sheet.tiles.retain(|t| t.pane != pane);
		let owner = sheet.pane;
		if self.focus == pane {
			self.focus = owner;
		}
		Some(Vec::new())
	}

	/// `PiP` `pane`.
	fn pip(&self, pane: u64) -> Option<&Pip> {
		self.pips.iter().find(|p| p.pane == pane)
	}

	/// `PiP` `pane`, mutably.
	fn pip_mut(&mut self, pane: u64) -> Option<&mut Pip> {
		self.pips.iter_mut().find(|p| p.pane == pane)
	}

	/// Whether pane `pane` is one of its blocks (a leaf, a `PiP`, or a
	/// sheet or tile on its plane).
	fn holds(&self, pane: u64) -> bool {
		self.root.contains(pane)
			|| self.pip(pane).is_some()
			|| self.sheet_of(pane).is_some()
			|| self.terminal_glimpse == Some(pane)
	}

	/// The leaf zoom fills: the focused one, a focused `PiP`'s owner, or
	/// the Workplane a focused sheet lies on.
	fn zoom_target(&self) -> u64 {
		self.leaf_of(self.focus)
	}

	/// Every block in reading order, each leaf's `PiPs` right after it,
	/// then what lies on its plane, each sheet's tiles right after it.
	fn blocks(&self) -> Vec<u64> {
		self
			.root
			.leaves()
			.into_iter()
			.flat_map(|leaf| std::iter::once(leaf).chain(layout::owned(&self.pips, leaf)))
			.chain(self.sheets.iter().flat_map(Sheet::panes))
			.chain(self.terminal_glimpse)
			.collect()
	}
}

// The edits, as a window makes them (`Session`'s tab, pane, PiP and sheet
// methods, with the same `layout` rules), on the structure in the daemon's
// ids. A PiP's pane is in one tab's `pips` and no tree; its owner is a leaf
// of that tab's tree. A sheet's pane, and each tile's off it, is in one
// tab's `sheets`, whose one leaf is a Workplane.
impl Structure {
	/// The index of the tab holding pane `pane` (a leaf, a `PiP`, or a
	/// sheet or tile on its plane).
	pub(super) fn tab_of(&self, pane: u64) -> Option<usize> {
		self.tabs.iter().position(|t| t.holds(pane))
	}

	/// Whether pane `pane` is a block that has its tab to itself (a
	/// Workplane, or a plugin block declared fullscreen), as
	/// `Session::indivisible` says of a window's.
	fn indivisible(&self, pane: u64) -> bool {
		self.panes.iter().any(|p| {
			p.id == pane && (p.workplane.is_some() || p.plugin.as_ref().is_some_and(|b| b.fullscreen))
		})
	}

	/// The tab whose plane pane `pane` is or lies on: a Workplane's, or
	/// that of a sheet or tile on one, as `Session::workplane_of` finds it.
	fn plane_of(&self, pane: u64) -> Option<usize> {
		let at = self.tab_of(pane)?;
		let tab = &self.tabs[at];
		let Node::Leaf(plane) = tab.root else {
			return None;
		};
		((pane == plane || tab.sheet_of(pane).is_some())
			&& self
				.panes
				.iter()
				.any(|p| p.id == plane && p.workplane.is_some()))
		.then_some(at)
	}

	/// Whether pane `pane` can lie on a plane as a sheet: a block running a
	/// program in a terminal, as `Session::can_lie` says of a window's.
	fn can_lie(&self, pane: u64) -> bool {
		self.panes.iter().any(|p| p.id == pane && p.is_terminal())
	}

	/// Lays pane `pane` (in no tab) on tab `at`'s plane as a sheet, at the
	/// free place nearest the one beside the sheet `near` is or hangs off
	/// (the plane's origin when it lies on none), in front by recency
	/// `raised`; `carried`, what floated over it, hangs off it. It takes
	/// the tab's focus.
	fn lay(&mut self, at: usize, pane: u64, near: u64, carried: &[Pip], raised: u64) {
		let tab = &mut self.tabs[at];
		let near = tab
			.sheet_of(near)
			.map_or(stencil_math::Vec2::ZERO, sheet::beside);
		let mut laid = Sheet::new(pane, sheet::spot(&tab.sheets, near), raised);
		laid.tiles = carried.iter().map(Tile::of).collect();
		tab.sheets.push(laid);
		tab.focus = pane;
	}

	/// Gives the pictures in picture `tiles`, which hung off a sheet that
	/// left tab `at`'s plane without them, tab `id` of their own right
	/// after it: the front one lands as its pane, the others float over
	/// that (a window's `Session::strand`).
	fn strand(&mut self, at: usize, mut tiles: Vec<Pip>, id: u64) {
		if tiles.is_empty() {
			return;
		}
		let front = tiles.remove(0).pane;
		for tile in &mut tiles {
			tile.owner = front;
		}
		let (space, limits) = (self.tabs[at].space, self.tabs[at].limits);
		let tab = SavedTab { pips: tiles, limits, ..SavedTab::alone(id, space, front) };
		self.tabs.insert(at + 1, tab);
	}

	/// The session block `id` is in: its tab's, else the one whose deck
	/// holds it parked.
	fn session_of(&self, id: u64) -> Option<u64> {
		self
			.tab_of(id)
			.map(|at| self.tabs[at].space)
			.or_else(|| self.spaces.iter().find(|s| s.park.holds(id)).map(|s| s.id))
	}

	/// The indices of session `space`'s tabs, in tab order.
	fn space_tabs(&self, space: u64) -> Vec<usize> {
		self
			.tabs
			.iter()
			.enumerate()
			.filter(|(_, t)| t.space == space)
			.map(|(at, _)| at)
			.collect()
	}

	/// The tab session `space` shows: the tab shown for the session shown,
	/// else the one it showed last, else its first.
	fn shown_tab_of(&self, space: u64) -> Option<usize> {
		let remembered = if space == self.space {
			self.active
		} else {
			self
				.recent
				.iter()
				.find(|(s, _)| *s == space)
				.map(|&(_, t)| t)
		};
		remembered
			.and_then(|id| {
				self
					.tabs
					.iter()
					.position(|t| t.id == id && t.space == space)
			})
			.or_else(|| self.space_tabs(space).first().copied())
	}

	/// Session `name`: by id, then name, then name in any case.
	fn session_named(&self, name: &str) -> Option<u64> {
		let find = |f: &dyn Fn(&SavedSpace) -> bool| self.spaces.iter().find(|&s| f(s)).map(|s| s.id);
		name
			.parse::<u64>()
			.ok()
			.and_then(|id| find(&|s: &SavedSpace| s.id == id))
			.or_else(|| find(&|s: &SavedSpace| s.name == name))
			.or_else(|| find(&|s: &SavedSpace| s.name.eq_ignore_ascii_case(name)))
	}

	/// Splits `spec` into the session it names first (`work/nvim`) and the
	/// block name; no known session before a `/`: all of it is the name.
	fn qualify<'a>(&self, spec: &'a str) -> (Option<u64>, &'a str) {
		spec
			.match_indices('/')
			.find_map(|(at, _)| Some((Some(self.session_named(&spec[..at])?), &spec[at + 1..])))
			.unwrap_or((None, spec))
	}

	/// Notes that session `space` shows tab `tab`.
	fn remember(&mut self, space: u64, tab: u64) {
		self.recent.retain(|&(s, _)| s != space);
		self.recent.push((space, tab));
		self.recent.sort_unstable();
	}

	/// Adds session `id` named `name`, without tabs; `shared_tab` is the tab
	/// whose name it shares.
	fn add_session(&mut self, id: u64, name: &str, key: String, shared_tab: Option<u64>) {
		self.spaces.push(SavedSpace {
			id,
			name: name.to_owned(),
			color: None,
			shared_tab,
			key,
			start_folder: None,
			locked: false,
			protected: None,
			folded: false,
			note: None,
			park: Park::default(),
		});
	}

	/// Opens tab `tab` in session `space` holding `pane`; a structure that
	/// showed no tab shows it.
	fn open_tab(&mut self, space: u64, tab: u64, pane: SavedPane) {
		self.push_tab(SavedTab::alone(tab, space, pane.id));
		self.panes.push(pane);
	}

	/// Adds `tab`, last in its session; a structure that showed no tab
	/// shows it.
	fn push_tab(&mut self, tab: SavedTab) {
		let (space, id) = (tab.space, tab.id);
		self.tabs.push(tab);
		if self.spaces.iter().all(|s| s.id != self.space) {
			self.space = space;
		}
		if self.space == space
			&& self
				.active
				.is_none_or(|id| self.tabs.iter().all(|t| t.id != id))
		{
			self.active = Some(id);
		}
	}

	/// Gives a session a separate name without changing the title of its tab.
	fn override_session_name(&mut self, at: usize, name: &str) {
		let space = &mut self.spaces[at];
		override_space_name(&mut space.name, &mut space.shared_tab, name, |linked| {
			self
				.tabs
				.iter_mut()
				.find(|t| t.space == space.id && t.id == linked)
				.map(|t| &mut t.name)
		});
	}

	/// Names a tab without changing an independent or multi-tab session's title.
	fn name_tab(&mut self, at: usize, name: Option<&str>) {
		let tab = &self.tabs[at];
		if let Some(space) = self.spaces.iter_mut().find(|s| s.id == tab.space) {
			rename_shared_tab(&mut space.name, &mut space.shared_tab, tab.id, name, || {
				!self
					.tabs
					.iter()
					.any(|t| t.space == tab.space && t.id != tab.id)
			});
		}
		self.tabs[at].name = name.map(str::to_owned);
	}

	/// Opens tab `tab` holding `pane` right after tab `at`, in its session
	/// and held to its ceilings (a fork's tab); the tab shown stays.
	pub(super) fn open_tab_after(&mut self, at: usize, tab: u64, pane: SavedPane) {
		let (space, limits) = (self.tabs[at].space, self.tabs[at].limits);
		self
			.tabs
			.insert(at + 1, SavedTab { limits, ..SavedTab::alone(tab, space, pane.id) });
		self.panes.push(pane);
	}

	/// Splits pane `target` along `axis` with `pane` after it, as split
	/// `split`; the focus stays. Beside a block on a Workplane, a block
	/// running a program lies as a sheet of its own instead, in front by
	/// recency `split`. False when `target` is neither a tab's leaf nor on
	/// a plane, or has its tab to itself ([`Self::indivisible`]).
	pub(super) fn split(&mut self, target: u64, pane: SavedPane, split: u64, axis: Axis) -> bool {
		if self.indivisible(target) {
			return false;
		}
		if let Some(at) = self.plane_of(target)
			&& pane.is_terminal()
		{
			let focus = self.tabs[at].focus;
			self.lay(at, pane.id, target, &[], split);
			self.tabs[at].focus = focus;
			self.panes.push(pane);
			return true;
		}
		let Some(at) = self.tabs.iter().position(|t| t.root.contains(target)) else {
			return false;
		};
		let tab = &mut self.tabs[at];
		tab.root.split(target, pane.id, split, axis);
		tab.zoomed = false;
		self.panes.push(pane);
		true
	}

	/// Closes pane `pane`: the previous pane in reading order takes its
	/// focus (a closed `PiP` gives it to its owner); its `PiPs` follow the pane
	/// taking its area over. The last pane closes its tab, unless a `PiP`
	/// floats over it: that lands as the tab's pane. A sheet leaves its
	/// plane, what hung off it kept in tab `tab` of its own
	/// ([`Self::strand`]); a Workplane closes its tab, and its sheets with
	/// it. A block opened over a pane gives its slot back to that pane
	/// instead ([`Self::uncover`]); a parked block leaves its session's
	/// deck. Returns the panes closed: none when it is in no tab and no
	/// deck.
	fn close(&mut self, pane: u64, tab: u64) -> Vec<u64> {
		if self.uncover(pane) {
			self.panes.retain(|p| p.id != pane);
			return vec![pane];
		}
		// A parked block leaves its session's deck.
		if let Some(space) = self.spaces.iter_mut().find(|s| s.park.holds(pane)) {
			space.park.remove(pane);
			self.panes.retain(|p| p.id != pane);
			self.covers.retain(|&(_, under)| under != pane);
			return vec![pane];
		}
		let Some(at) = self.tab_of(pane) else {
			return Vec::new();
		};
		if self.tabs[at].terminal_glimpse == Some(pane) {
			self.tabs[at].terminal_glimpse = None;
		} else if let Some(tiles) = self.tabs[at].lift(pane) {
			self.strand(at, tiles, tab);
		} else if let Some(owner) = self.tabs[at].pip(pane).map(|p| p.owner) {
			let tab = &mut self.tabs[at];
			tab.pips.retain(|p| p.pane != pane);
			if tab.focus == pane {
				tab.focus = owner;
			}
		} else if self.tabs[at].root == Node::Leaf(pane) {
			if !self.hand_over_pips(at, pane) {
				return self.close_tab(at);
			}
		} else {
			self.hand_over_pips(at, pane);
			let tab = &mut self.tabs[at];
			let previous = tab.root.cycle(pane, -1);
			tab.root.remove(pane);
			if tab.focus == pane {
				tab.focus = previous.unwrap_or(pane);
				tab.zoomed = false;
			}
		}
		self.panes.retain(|p| p.id != pane);
		self
			.covers
			.retain(|&(block, under)| block != pane && under != pane);
		vec![pane]
	}

	/// Parks pane `pane` in its session's deck (a window's
	/// `Session::park_pane`): its split collapses, or its tab closes when it
	/// was the only pane and hid no shell, the deck keeping that tab's name
	/// and color. `PiPs`
	/// it owned stay with the block taking its area over; what hung off a
	/// sheet is kept in tab `tab` of its own ([`Self::strand`]).
	fn park(&mut self, pane: u64, tab: u64) -> Result<(), String> {
		let id = stencil_i18n::Arg::display(&pane);
		if self.spaces.iter().any(|s| s.park.holds(pane)) {
			return Err(stencil_i18n::tr!("blocks.park.block_n_is_already_parked", pane = id));
		}
		if self.indivisible(pane) {
			return Err(stencil_i18n::tr!("blocks.park.block_n_has_its_tab_to_itself", pane = id));
		}
		let Some(at) = self.tab_of(pane) else {
			return Err(stencil_i18n::tr!("blocks.park.no_block_n_in_a_tab", pane = id));
		};
		let from = &self.tabs[at];
		let (space, floats) = (from.space, from.pip(pane).is_some());
		let mut label = None;
		if from.root == Node::Leaf(pane) {
			if !self.hand_over_pips(at, pane) && !self.promote_terminal_glimpse(at) {
				let closed = self.drop_tab(at);
				let kept = TabLabel { name: closed.name, color: closed.color };
				label = (kept != TabLabel::default()).then_some(kept);
			}
		} else {
			if !floats {
				self.hand_over_pips(at, pane);
			}
			let tiles = self.detach(pane);
			self.strand(at, tiles, tab);
		}
		if let Some(space) = self.spaces.iter_mut().find(|s| s.id == space) {
			space.park.push(pane, false);
			space.park.labels.extend(label.map(|label| (pane, label)));
		}
		Ok(())
	}

	/// Brings parked pane `pane` back in tab `tab` of its own, last in
	/// session `to` (`None`: the one whose deck holds it), with the name and
	/// color of the tab it was alone in when it parked.
	fn unpark(&mut self, pane: u64, to: Option<u64>, tab: u64) -> Result<(), String> {
		let Some(from) = self.spaces.iter().position(|s| s.park.holds(pane)) else {
			return Err(stencil_i18n::tr!(
				"blocks.park.block_n_is_not_parked",
				pane = stencil_i18n::Arg::display(&pane),
			));
		};
		let space = to.unwrap_or(self.spaces[from].id);
		if self.spaces.iter().all(|s| s.id != space) {
			return Err(stencil_i18n::tr!(
				"blocks.park.no_session_n",
				space = stencil_i18n::Arg::display(&space),
			));
		}
		let label = self.spaces[from].park.remove(pane).unwrap_or_default();
		self.push_tab(SavedTab {
			name: label.name,
			color: label.color,
			..SavedTab::alone(tab, space, pane)
		});
		Ok(())
	}

	/// Block `pane` was opened over a pane (a window's `Session::open_over`)
	/// and still sits in a tab's split tree: puts that pane back into its
	/// slot, out of its deck, with `pane`'s `PiPs` and the tab's focus when
	/// `pane` had it; true then. False, the cover forgotten and nothing else
	/// changed, when that pane left the deck or `pane` left the split tree.
	fn uncover(&mut self, pane: u64) -> bool {
		let Some(at) = self.covers.iter().position(|&(block, _)| block == pane) else {
			return false;
		};
		let (_, under) = self.covers.remove(at);
		let Some(at) = self.tabs.iter().position(|t| t.root.contains(pane)) else {
			return false;
		};
		let Some(space) = self.spaces.iter_mut().find(|s| s.park.holds(under)) else {
			return false;
		};
		space.park.remove(under);
		let tab = &mut self.tabs[at];
		tab.root.replace(pane, under);
		layout::rebind(&mut tab.pips, pane, under);
		if tab.focus == pane {
			tab.focus = under;
		}
		true
	}

	/// Tab `at`'s last leaf leaves it for elsewhere: the shell hidden in it
	/// becomes the tab's block rather than being left in no tab (a window's
	/// `Session::promote_terminal_glimpse`). Whether there was one.
	fn promote_terminal_glimpse(&mut self, at: usize) -> bool {
		let tab = &mut self.tabs[at];
		let Some(shell) = tab.terminal_glimpse.take() else {
			return false;
		};
		tab.root = Node::Leaf(shell);
		tab.focus = shell;
		tab.zoomed = false;
		true
	}

	/// Leaf `gone` leaves tab `at`'s tree: its `PiPs` follow the leaf taking
	/// its area over; the tab's last leaf lands its front `PiP` as the tab's
	/// pane instead. True when a `PiP` landed (the tab stays).
	fn hand_over_pips(&mut self, at: usize, gone: u64) -> bool {
		let tab = &mut self.tabs[at];
		let heir = tab.root.heir(gone);
		match layout::on_leaf_removed(&mut tab.pips, gone, heir) {
			Removed::Nothing | Removed::Rebound => false,
			Removed::Land(front) => {
				tab.root = Node::Leaf(front);
				tab.focus = front;
				tab.zoomed = false;
				true
			},
		}
	}

	/// Closes tab `at`; returns its panes (leaves and `PiPs`). Blocks
	/// opened over its panes give their slots back first
	/// ([`Self::uncover`]), so the panes they parked close with it.
	fn close_tab(&mut self, at: usize) -> Vec<u64> {
		let mut ended = Vec::new();
		while let Some(block) = self
			.covers
			.iter()
			.rev()
			.map(|&(block, _)| block)
			.find(|&block| self.tabs[at].root.contains(block))
		{
			if self.uncover(block) {
				ended.push(block);
			}
		}
		ended.extend(self.drop_tab(at).blocks());
		self.panes.retain(|p| !ended.contains(&p.id));
		self
			.covers
			.retain(|(block, under)| !ended.contains(block) && !ended.contains(under));
		ended
	}

	/// Takes tab `at` out (its panes stay in `panes`), the next tab of its
	/// session (else the previous) shown in its place; returns it.
	fn drop_tab(&mut self, at: usize) -> SavedTab {
		let tab = self.tabs.remove(at);
		if let Some(space) = self
			.spaces
			.iter_mut()
			.find(|s| s.id == tab.space && s.shared_tab == Some(tab.id))
		{
			space.shared_tab = None;
		}
		self.recent.retain(|&(_, t)| t != tab.id);
		if self.active == Some(tab.id) {
			let next = self.tabs[at..].iter().find(|t| t.space == tab.space);
			let previous = self.tabs[..at].iter().rev().find(|t| t.space == tab.space);
			self.active = next.or(previous).map(|t| t.id);
		}
		tab
	}

	/// Closes session `space`'s tabs and removes it (the only session
	/// stays, empty); the next session (else the previous) shows in its
	/// place. Returns the panes closed.
	fn remove_session(&mut self, space: u64) -> Vec<u64> {
		let mut ended = Vec::new();
		while let Some(&at) = self.space_tabs(space).last() {
			ended.extend(self.close_tab(at));
		}
		self.recent.retain(|&(s, _)| s != space);
		if self.spaces.len() > 1
			&& let Some(at) = self.spaces.iter().position(|s| s.id == space)
		{
			self.spaces.remove(at);
			if self.space == space {
				let next = self.spaces[at.min(self.spaces.len() - 1)].id;
				let tab = self.shown_tab_of(next).map(|at| self.tabs[at].id);
				self.space = next;
				self.active = tab;
			}
		}
		ended
	}

	/// Takes pane `pane` out (with the `PiPs` it owns) as tab `tab` of its
	/// own, with its panes' saved entries, for another structure
	/// ([`Self::land_tab`]); a tab it leaves empty closes.
	fn take_block(&mut self, pane: u64, tab: u64) -> Result<(SavedTab, Vec<SavedPane>), String> {
		let at = self.tab_of(pane).ok_or_else(|| {
			stencil_i18n::tr!("daemon.script.block_no_tab", pane = stencil_i18n::Arg::display(&pane),)
		})?;
		let space = self.tabs[at].space;
		let pips = self.detach(pane);
		let taken = SavedTab { pips, ..SavedTab::alone(tab, space, pane) };
		let panes = self.take_panes(&taken.blocks());
		Ok((taken, panes))
	}

	/// Takes pane `pane`'s whole tab out (as [`Self::drop_tab`]), with its
	/// panes' saved entries, for another structure ([`Self::land_tab`]).
	fn take_tab(&mut self, pane: u64) -> Result<(SavedTab, Vec<SavedPane>), String> {
		let at = self.tab_of(pane).ok_or_else(|| {
			stencil_i18n::tr!("daemon.script.block_no_tab", pane = stencil_i18n::Arg::display(&pane),)
		})?;
		let taken = self.drop_tab(at);
		let panes = self.take_panes(&taken.blocks());
		Ok((taken, panes))
	}

	/// Removes and returns the saved entries of `ids`.
	fn take_panes(&mut self, ids: &[u64]) -> Vec<SavedPane> {
		self.panes.extract_if(.., |p| ids.contains(&p.id)).collect()
	}

	/// Lands `tab` (with its `panes`) as the last tab of the session shown
	/// (else the first; with none, a new [`DEFAULT_SPACE`] session
	/// `new_space`) and shows it.
	fn land_tab(&mut self, mut tab: SavedTab, panes: Vec<SavedPane>, new_space: u64) {
		let space = self
			.spaces
			.iter()
			.find(|s| s.id == self.space)
			.or_else(|| self.spaces.first())
			.map(|s| s.id);
		let space = space.unwrap_or_else(|| {
			self.spaces.push(SavedSpace {
				id:           new_space,
				name:         tab
					.name
					.clone()
					.unwrap_or_else(|| String::from(DEFAULT_SPACE)),
				color:        None,
				shared_tab:   Some(tab.id),
				key:          crate::session::webdata::space_key(),
				start_folder: None,
				locked:       false,
				protected:    None,
				folded:       false,
				note:         None,
				park:         Park::default(),
			});
			new_space
		});
		tab.space = space;
		self.space = space;
		self.active = Some(tab.id);
		self.tabs.push(tab);
		self.panes.extend(panes);
	}

	/// Takes pane `pane` out of its tab without ending it: its split
	/// collapses, or its tab goes when it was the only pane (a `PiP` just
	/// leaves its owner, a sheet or tile its plane). Returns the `PiPs` it
	/// owned, which travel with it: what floated over it, or hung off it on
	/// a plane.
	fn detach(&mut self, pane: u64) -> Vec<Pip> {
		let Some(at) = self.tab_of(pane) else {
			return Vec::new();
		};
		let tab = &mut self.tabs[at];
		if tab.terminal_glimpse.take_if(|id| *id == pane).is_some() {
			return Vec::new();
		}
		if let Some(tiles) = tab.lift(pane) {
			return tiles;
		}
		if let Some(owner) = tab.pip(pane).map(|p| p.owner) {
			tab.pips.retain(|p| p.pane != pane);
			if tab.focus == pane {
				tab.focus = owner;
			}
			return Vec::new();
		}
		let carried: Vec<_> = tab.pips.extract_if(.., |p| p.owner == pane).collect();
		if tab.root == Node::Leaf(pane) {
			if !self.promote_terminal_glimpse(at) {
				self.drop_tab(at);
			}
			return carried;
		}
		let previous = tab.root.cycle(pane, -1);
		tab.root.remove(pane);
		tab.zoomed = false;
		// The pane or one of the PiPs leaving with it had the focus.
		if !tab.holds(tab.focus) {
			tab.focus = previous.unwrap_or(pane);
		}
		carried
	}

	/// Moves pane `pane` to the `dir` side of leaf `target`, in its tab or
	/// another (a tab left empty closes), as split `split`; its `PiPs` travel
	/// with it, and a `PiP` docks there. Beside a Workplane or a block on
	/// one, a block running a program lies on the plane as a sheet, in
	/// front by recency `split`, and what floated over it hangs off it. A
	/// block that has its tab to itself neither moves in with another block
	/// nor takes one in ([`Self::indivisible`]).
	fn move_beside(&mut self, pane: u64, target: u64, dir: Dir, split: u64) -> Result<(), String> {
		if pane == target {
			return Err(String::from("a block cannot move beside itself"));
		}
		if self.plane_of(target).is_some() {
			if !self.can_lie(pane) {
				return Err(String::from("only a block running a program lies on a Workplane"));
			}
			if self
				.tabs
				.iter()
				.any(|t| t.sheets.iter().any(|s| s.pane == pane))
				&& self.plane_of(pane) == self.plane_of(target)
			{
				return Err(String::from("the block lies on that Workplane already"));
			}
			if self.tab_of(pane).is_none() {
				return Err(format!("block {pane} is in no tab"));
			}
			let carried = self.detach(pane);
			// Its old tab may have closed.
			let at = self
				.plane_of(target)
				.ok_or_else(|| format!("block {target} is in no tab"))?;
			self.lay(at, pane, target, &carried, split);
			return Ok(());
		}
		if self.indivisible(pane) || self.indivisible(target) {
			return Err(String::from(WHOLE_TAB));
		}
		let missing = |id: u64| format!("block {id} is in no tab");
		let from = self.tab_of(pane).ok_or_else(|| missing(pane))?;
		let mut to = self.tab_of(target).ok_or_else(|| missing(target))?;
		if self.tabs[to].pip(target).is_some() {
			return Err(String::from("a block cannot move beside a picture in picture"));
		}
		if from == to {
			let tab = &mut self.tabs[to];
			if tab.pip(pane).is_some() {
				let (target, dir) = (Some(target), Some(dir));
				layout::dock(&mut tab.root, &mut tab.pips, pane, target, dir, None, split);
			} else {
				tab.root.move_pane(pane, target, Place::Edge(dir), split);
			}
		} else {
			let carried = self.detach(pane);
			// Its old tab may have closed.
			to = self.tab_of(target).ok_or_else(|| missing(target))?;
			let tab = &mut self.tabs[to];
			tab.root.insert(target, pane, split, dir);
			tab.pips.extend(carried);
		}
		self.tabs[to].zoomed = false;
		Ok(())
	}

	/// Moves pane `pane` into its session's tab `number` (from 1), beside
	/// that tab's focused leaf (a focused `PiP`'s owner) on its right, as
	/// split `split`.
	fn move_to_tab(&mut self, pane: u64, number: usize, split: u64) -> Result<(), String> {
		let at = self.tab_of(pane).ok_or_else(|| {
			stencil_i18n::tr!("daemon.script.block_no_tab", pane = stencil_i18n::Arg::display(&pane),)
		})?;
		let to = self
			.space_tabs(self.tabs[at].space)
			.get(number.wrapping_sub(1))
			.copied()
			.ok_or_else(|| {
				stencil_i18n::tr!(
					"daemon.script.session_has_no_tab",
					number = stencil_i18n::Arg::display(&number),
				)
			})?;
		if to == at {
			return Err(String::from("the block is already in that tab"));
		}
		let target = self.tabs[to].zoom_target();
		self.move_beside(pane, target, Dir::Right, split)
	}

	/// Moves pane `pane` out into tab `tab` of its own in its session, with
	/// its `PiPs`.
	fn move_to_new_tab(&mut self, pane: u64, tab: u64) -> Result<(), String> {
		let at = self.tab_of(pane).ok_or_else(|| {
			stencil_i18n::tr!("daemon.script.block_no_tab", pane = stencil_i18n::Arg::display(&pane),)
		})?;
		if self.tabs[at].root == Node::Leaf(pane) {
			return Err(String::from("the block is its tab's only block"));
		}
		let space = self.tabs[at].space;
		let pips = self.detach(pane);
		self
			.tabs
			.push(SavedTab { pips, ..SavedTab::alone(tab, space, pane) });
		Ok(())
	}

	/// Floats pane `pane` as a `PiP` over leaf `over` in `corner`, stacked
	/// front by recency `raised`. A leaf of `over`'s tab pops out of the
	/// tree (by default over the leaf taking its area over, in its corner
	/// nearest the pane's old center; the pane's `PiPs` follow that owner),
	/// and the owner takes focus. A `PiP` there moves to `over` (default its
	/// owner) and `corner` (default its own), back in view. A pane of
	/// another tab moves over `over` as a `PiP` (bottom right by default), its
	/// `PiPs` following `over`, which takes focus. Over a block on a
	/// Workplane it hangs off that block's sheet as a tile instead, with
	/// what floated over it. A block that has its tab to itself neither
	/// floats nor has a block float over it ([`Self::indivisible`]).
	fn float(
		&mut self,
		pane: u64,
		over: Option<u64>,
		corner: Option<Corner>,
		raised: u64,
	) -> Result<(), String> {
		if self.indivisible(pane) || over.is_some_and(|owner| self.indivisible(owner)) {
			return Err(String::from(WHOLE_TAB));
		}
		let missing = |id: u64| format!("block {id} is in no tab");
		if let Some(owner) = over
			&& let Some(sheet) = self.tabs.iter().find_map(|t| t.sheet_of(owner))
		{
			if sheet.holds(pane) {
				return Err(String::from("the block hangs off that sheet already"));
			}
			let sheet = sheet.pane;
			let from = self.tab_of(pane).ok_or_else(|| missing(pane))?;
			let size = self.tabs[from]
				.pip(pane)
				.map(|p| p.size)
				.or_else(|| {
					let mut tiles = self.tabs[from].sheets.iter().flat_map(|s| &s.tiles);
					tiles.find(|t| t.pane == pane).map(|t| t.size)
				})
				.unwrap_or_else(|| self.pip_size(pane));
			let carried = self.detach(pane);
			// A tile never owns tiles: the moved pane's hang off the same
			// sheet.
			let tab = self
				.tabs
				.iter_mut()
				.find(|t| t.sheets.iter().any(|s| s.pane == sheet))
				.ok_or_else(|| missing(owner))?;
			if let Some(sheet) = tab.sheet_of_mut(sheet) {
				sheet.tiles.push(Tile { pane, size });
				sheet.tiles.extend(carried.iter().map(Tile::of));
			}
			tab.focus = sheet;
			return Ok(());
		}
		let from = self.tab_of(pane).ok_or_else(|| missing(pane))?;
		let to = match over {
			Some(owner) if owner == pane => {
				return Err(String::from("a block cannot float over itself"));
			},
			Some(owner) => self.tab_of(owner).ok_or_else(|| missing(owner))?,
			None => from,
		};
		if over.is_some_and(|owner| self.tabs[to].pip(owner).is_some()) {
			let why = "a block floats over a block of the split, not over a picture in picture";
			return Err(String::from(why));
		}
		let size = self.tabs[from]
			.pip(pane)
			.map_or_else(|| self.pip_size(pane), |p| p.size);
		if let Some(owner) = over.filter(|_| to != from) {
			let mut carried = self.detach(pane);
			// Its old tab may have closed.
			let to = self.tab_of(owner).ok_or_else(|| missing(owner))?;
			// A PiP never owns PiPs: the moved pane's follow the owner.
			layout::rebind(&mut carried, pane, owner);
			let tab = &mut self.tabs[to];
			tab.pips.extend(carried);
			tab.pips.push(Pip {
				pane,
				owner,
				corner: corner.unwrap_or(Corner::BottomRight),
				size,
				focus_size: None,
				stashed: None,
				raised,
				home: None,
				natural: None,
			});
			tab.focus = owner;
			tab.zoomed = false;
			return Ok(());
		}
		let tab = &mut self.tabs[from];
		if let Some(pip) = tab.pip_mut(pane) {
			pip.place(over.unwrap_or(pip.owner), corner.unwrap_or(pip.corner), raised);
			return Ok(());
		}
		let (owner, corner, home) = tab
			.root
			.pop(pane, over, corner)
			.ok_or_else(|| String::from("picture in picture needs a second block in its tab"))?;
		layout::rebind(&mut tab.pips, pane, owner);
		tab.pips.push(Pip {
			pane,
			owner,
			corner,
			size,
			focus_size: None,
			stashed: None,
			raised,
			home,
			natural: None,
		});
		tab.focus = owner;
		tab.zoomed = false;
		Ok(())
	}

	/// The glance size a new `PiP` of pane `pane` starts at, by its kind.
	fn pip_size(&self, pane: u64) -> Size {
		match self.panes.iter().find(|p| p.id == pane) {
			Some(p) if p.browser.is_some() => BROWSER_SIZE,
			Some(p) if p.file.is_some() => FILE_SIZE,
			Some(p) if p.procs.is_some() => PROCS_SIZE,
			Some(p) if p.git.is_some() => FILE_SIZE,
			Some(p) if p.sqlite.is_some() => SQLITE_SIZE,
			Some(p) if p.notebook.is_some() => NOTEBOOK_SIZE,
			Some(p) if p.board.is_some() => BOARD_SIZE,
			Some(p) if p.canvas.is_some() => CANVAS_SIZE,
			Some(p) if p.screen.is_some() => SCREEN_SIZE,
			Some(p) if p.profiler.is_some() => PROFILE_SIZE,
			Some(p) if p.disasm.is_some() => DISASM_SIZE,
			_ => TERMINAL_SIZE,
		}
	}

	/// Docks `PiP` `pip` back into its tab's tree, focused: with no `dir`,
	/// exactly where it floated from while those siblings are still
	/// together, else beside its owner on the side its corner faces; with
	/// `dir`, beside its owner on that side, taking half its area; as split
	/// `split`.
	fn dock(&mut self, pip: u64, dir: Option<Dir>, split: u64) -> Result<(), String> {
		let at = self.tab_of(pip).ok_or_else(|| {
			stencil_i18n::tr!("daemon.script.block_no_tab_2", pip = stencil_i18n::Arg::display(&pip),)
		})?;
		let tab = &mut self.tabs[at];
		if !layout::dock(&mut tab.root, &mut tab.pips, pip, None, dir, None, split) {
			return Err(String::from("the block is not a picture in picture"));
		}
		tab.focus = pip;
		tab.zoomed = false;
		Ok(())
	}

	/// The leaf a block beside pane `pane` splits: `pane`, the leaf a `PiP`
	/// floats over, or the Workplane a sheet or tile lies on.
	fn leaf_of(&self, pane: u64) -> u64 {
		self
			.tab_of(pane)
			.map_or(pane, |at| self.tabs[at].leaf_of(pane))
	}

	/// The file block of a tab showing the file at `path`, preferring
	/// the tab shown.
	fn showing(&self, path: &str) -> Option<u64> {
		let shows = |p: &&SavedPane| {
			p.file.as_ref().is_some_and(|f| f.path == path) && self.tab_of(p.id).is_some()
		};
		let shown = self.shown_tab_of(self.space);
		self
			.panes
			.iter()
			.filter(shows)
			.min_by_key(|p| self.tab_of(p.id) != shown)
			.map(|p| p.id)
	}

	/// The SQLite block of a tab holding `target`'s database opened the
	/// same way (read-only or not), preferring the tab shown.
	fn showing_database(&self, target: &SqliteTarget) -> Option<u64> {
		let shows = |p: &&SavedPane| {
			p.sqlite.as_ref().is_some_and(|b| b.target == *target) && self.tab_of(p.id).is_some()
		};
		let shown = self.shown_tab_of(self.space);
		self
			.panes
			.iter()
			.filter(shows)
			.min_by_key(|p| self.tab_of(p.id) != shown)
			.map(|p| p.id)
	}

	/// The notebook block of a tab holding the notebook at `path`,
	/// preferring the tab shown.
	fn showing_notebook(&self, path: &Path) -> Option<u64> {
		let shows = |p: &&SavedPane| {
			p.notebook.as_ref().is_some_and(|b| b.path == path) && self.tab_of(p.id).is_some()
		};
		let shown = self.shown_tab_of(self.space);
		self
			.panes
			.iter()
			.filter(shows)
			.min_by_key(|p| self.tab_of(p.id) != shown)
			.map(|p| p.id)
	}

	/// The profile block of a tab holding the profile at `path`,
	/// preferring the tab shown.
	fn showing_profile(&self, path: &Path) -> Option<u64> {
		let shows = |p: &&SavedPane| {
			p.profiler.as_ref().is_some_and(|b| b.path == path) && self.tab_of(p.id).is_some()
		};
		let shown = self.shown_tab_of(self.space);
		self
			.panes
			.iter()
			.filter(shows)
			.min_by_key(|p| self.tab_of(p.id) != shown)
			.map(|p| p.id)
	}

	/// File block `pane`'s file, to change.
	fn file_mut(&mut self, pane: u64) -> Option<&mut SavedFile> {
		self
			.panes
			.iter_mut()
			.find(|p| p.id == pane)
			.and_then(|p| p.file.as_mut())
	}

	/// Pane `pane`'s tab's preview block another file may take over: a
	/// clean one.
	fn preview_slot(&self, pane: u64) -> Option<u64> {
		let tab = &self.tabs[self.tab_of(pane)?];
		tab.blocks().into_iter().find(|&id| {
			self
				.panes
				.iter()
				.find(|p| p.id == id)
				.and_then(|p| p.file.as_ref())
				.is_some_and(|f| {
					f.preview && !f.dirty && crate::files::wire::note_id(&f.path).is_none()
				})
		})
	}

	/// Focuses pane `pane` in its tab and shows that tab and its session,
	/// asking every window to follow. Zoom holds while its pane (or a `PiP`
	/// over it) has focus; a stashed `PiP` comes back. False when it is in no
	/// tab.
	pub(super) fn focus(&mut self, pane: u64) -> bool {
		let Some(at) = self.tab_of(pane) else {
			return false;
		};
		let tab = &mut self.tabs[at];
		// The reveal asks the window to show the Glimpse without changing
		// the tab's underlying focus or zoom.
		if tab.terminal_glimpse != Some(pane) {
			let target = tab.zoom_target();
			tab.focus = pane;
			if tab.zoom_target() != target {
				tab.zoomed = false;
			}
			if let Some(pip) = tab.pip_mut(pane) {
				pip.stashed = None;
			}
		}
		let (space, id) = (tab.space, tab.id);
		if space != self.space
			&& let Some(shown) = self.active
		{
			self.remember(self.space, shown);
		}
		self.remember(space, id);
		self.space = space;
		self.active = Some(id);
		self.reveal = Some(pane);
		true
	}
}

#[cfg(test)]
mod tests {
	use std::num::NonZeroU16;

	use super::*;

	/// A pane in `/tmp`.
	fn pane(id: u64) -> SavedPane {
		SavedPane {
			id,
			cwd: PathBuf::from("/tmp"),
			command: None,
			no_agent: false,
			browser: None,
			profile: None,
			private: false,
			zoom: None,
			sent: 0,
			tabs: None,
			file: None,
			procs: None,
			git: None,
			sqlite: None,
			notebook: None,
			board: None,
			canvas: None,
			screen: None,
			profiler: None,
			disasm: None,
			explorer: None,
			github: None,
			carly: false,
			chooser: false,
			folder_of: None,
			workplane: None,
			restored: false,
			note: None,
			plugin: None,
			end_on_success: false,
		}
	}

	/// Session 1 "work" with tab 10 (panes 2 | 3, 3 focused) and tab 11
	/// (pane 4), session 5 "play" with tab 12 (pane 6); tab 10 shown.
	fn structure() -> Structure {
		let mut s = Structure::default();
		s.spaces = vec![
			SavedSpace {
				id:           1,
				name:         String::from("work"),
				color:        None,
				shared_tab:   None,
				key:          String::new(),
				start_folder: None,
				locked:       false,
				protected:    None,
				folded:       false,
				note:         None,
				park:         Park::default(),
			},
			SavedSpace {
				id:           5,
				name:         String::from("play"),
				color:        None,
				shared_tab:   None,
				key:          String::new(),
				start_folder: None,
				locked:       false,
				protected:    None,
				folded:       false,
				note:         None,
				park:         Park::default(),
			},
		];
		s.open_tab(1, 10, pane(2));
		assert!(s.split(2, pane(3), 20, Axis::Row));
		s.tabs[0].focus = 3;
		s.open_tab(1, 11, pane(4));
		s.open_tab(5, 12, pane(6));
		s
	}

	#[test]
	fn script_renames_a_shared_project_then_keeps_an_explicit_session_override() {
		let mut s = structure();
		s.drop_tab(1);
		s.spaces[0].shared_tab = Some(10);

		s.name_tab(0, Some("Lobster"));
		assert_eq!(s.session_named("Lobster"), Some(1));

		s.override_session_name(0, "Projects");
		assert_eq!(s.tabs[0].name.as_deref(), Some("Lobster"));
		s.name_tab(0, Some("Build"));
		assert_eq!(s.session_named("Projects"), Some(1));
		assert_eq!(s.tabs[0].name.as_deref(), Some("Build"));
	}

	#[test]
	fn a_renamed_shared_tab_keeps_its_name_in_each_window_it_moves_to() {
		let mut s = structure();
		s.drop_tab(1);
		s.spaces[0].shared_tab = Some(10);
		s.name_tab(0, Some("Lobster"));

		// Into a window with no session, whose new one it names.
		let (tab, panes) = s.take_tab(3).expect("takes");
		let mut to = Structure::default();
		to.land_tab(tab, panes, 70);
		assert_eq!(to.session_named("Lobster"), Some(70));
		let (tab, panes) = to.take_tab(3).expect("takes again");
		s.land_tab(tab, panes, 71);
		let landed = s.tabs.iter().find(|t| t.id == 10).expect("landed");
		assert_eq!(landed.name.as_deref(), Some("Lobster"));
	}

	/// A block called `title`, going by `names`.
	fn named(id: u64, title: &str, names: &[&str]) -> Named {
		Named { id, title: title.to_owned(), names: names.iter().map(|n| (*n).to_owned()).collect() }
	}

	/// Makes pane `id` of `s` a plugin block declared fullscreen.
	fn fullscreen(s: &mut Structure, id: u64) {
		let pane = s.panes.iter_mut().find(|p| p.id == id).expect("the pane");
		pane.plugin = Some(crate::session::PluginPane {
			kind:       String::from("ops.dashboard"),
			args:       Vec::new(),
			title:      String::from("Dashboard"),
			icon:       String::from("box"),
			fullscreen: true,
		});
	}

	/// Makes pane `id` of `s` a Workplane.
	fn workplane(s: &mut Structure, id: u64) {
		let pane = s.panes.iter_mut().find(|p| p.id == id).expect("the pane");
		pane.workplane = Some(crate::session::WorkplaneBlock::default());
	}

	#[test]
	fn a_fullscreen_block_keeps_its_tab_to_itself() {
		let mut s = structure();
		fullscreen(&mut s, 4);
		let before = serde_json::to_value(&s).expect("serializes");
		assert_eq!(s.move_beside(2, 4, Dir::Right, 30), Err(String::from(WHOLE_TAB)));
		assert_eq!(s.move_beside(4, 2, Dir::Right, 30), Err(String::from(WHOLE_TAB)));
		// Tab 2 of its session is the fullscreen block's.
		assert_eq!(s.move_to_tab(3, 2, 30), Err(String::from(WHOLE_TAB)));
		assert_eq!(s.float(2, Some(4), None, 30), Err(String::from(WHOLE_TAB)));
		assert_eq!(s.float(4, Some(2), None, 30), Err(String::from(WHOLE_TAB)));
		assert!(!s.split(4, pane(7), 31, Axis::Row));
		assert_eq!(serde_json::to_value(&s).expect("serializes"), before, "nothing moved");
	}

	#[test]
	fn blocks_moved_or_split_onto_a_workplane_lie_on_its_plane_and_leave_it_whole() {
		let mut s = structure();
		workplane(&mut s, 4);
		// Into its tab (tab 2 of its session), and beside the sheet there.
		s.move_to_tab(3, 2, 30).expect("moves");
		assert!(s.split(3, pane(7), 31, Axis::Row), "a split beside a sheet lays a sheet");
		let tab = &s.tabs[1];
		assert_eq!((tab.root.clone(), tab.blocks()), (Node::Leaf(4), vec![4, 3, 7]));
		let (first, second) = (tab.sheets[0].frame(), tab.sheets[1].frame());
		assert!(second.x >= first.right(), "the new sheet lies beside the one it split from");
		assert_eq!(s.tabs[0].root.leaves(), [2], "the split it left collapsed");
		assert_eq!(s.leaf_of(7), 4);
		// The Workplane itself splits with none.
		assert!(!s.split(4, pane(8), 32, Axis::Row));
		// What floats over a sheet hangs off it, and outlives it in a tab.
		s.float(2, Some(3), None, 33).expect("hangs");
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [11, 12]);
		let tab = &s.tabs[0];
		assert_eq!(
			tab.sheets[0]
				.tiles
				.iter()
				.map(|t| t.pane)
				.collect::<Vec<_>>(),
			[2]
		);
		assert_eq!(tab.blocks(), [4, 3, 2, 7]);
		assert_eq!(s.close(3, 40), [3]);
		assert_eq!(
			s.tabs
				.iter()
				.map(|t| (t.id, t.blocks()))
				.collect::<Vec<_>>(),
			[(11, vec![4, 7]), (40, vec![2]), (12, vec![6])]
		);
		assert!(s.panes.iter().all(|p| p.id != 3) && s.panes.iter().any(|p| p.id == 2));
		// A sheet moved out takes a split's place again.
		s.move_beside(7, 2, Dir::Right, 41).expect("moves");
		assert_eq!((s.tabs[0].blocks(), s.tabs[1].root.leaves()), (vec![4], vec![2, 7]));
		// The Workplane closes with what lies on it.
		s.move_beside(7, 4, Dir::Right, 42)
			.expect("lies on the plane again");
		assert_eq!(s.close(4, 43), [4, 7]);
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [40, 12]);
	}

	#[test]
	fn a_first_tab_is_shown_and_later_ones_leave_the_shown_tab_alone() {
		let s = structure();
		assert_eq!((s.space, s.active), (1, Some(10)));
		assert_eq!(s.tabs[0].root.leaves(), [2, 3]);
		// The split kept the focus where it was.
		assert_eq!(s.shown_tab_of(1).map(|at| s.tabs[at].focus), Some(3));
	}

	#[test]
	fn a_forks_tab_follows_its_source_tab_with_its_ceilings_and_leaves_the_shown_tab() {
		let mut s = structure();
		let limits = Limits { cpus: NonZeroU16::new(2), memory_mib: None };
		s.tabs[0].limits = limits;
		s.open_tab_after(0, 13, pane(7));
		let tabs: Vec<_> = s
			.tabs
			.iter()
			.map(|t| (t.id, t.space, t.root.leaves()))
			.collect();
		assert_eq!(tabs, [(10, 1, vec![2, 3]), (13, 1, vec![7]), (11, 1, vec![4]), (12, 5, vec![6])]);
		assert_eq!(s.tabs[1].limits, limits, "the source tab's ceilings hold the fork");
		assert_eq!(s.active, Some(10));
		assert!(s.panes.iter().any(|p| p.id == 7));
	}

	#[test]
	fn moving_a_tabs_only_block_away_closes_that_tab_and_shows_the_next() {
		let mut s = structure();
		s.active = Some(11);
		s.move_beside(4, 2, Dir::Down, 30).expect("moves");
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [10, 12]);
		assert_eq!(s.tabs[0].root.leaves(), [2, 4, 3]);
		assert_eq!(s.active, Some(10), "the shown tab closed: its session's other tab shows");
		assert!(s.panes.iter().any(|p| p.id == 4), "a moved block keeps running");
	}

	#[test]
	fn moving_within_a_tab_reorders_and_into_a_numbered_tab_lands_beside_its_focus() {
		let mut s = structure();
		s.move_beside(2, 3, Dir::Right, 30).expect("moves");
		assert_eq!(s.tabs[0].root.leaves(), [3, 2]);
		s.move_to_tab(2, 2, 31).expect("moves");
		assert_eq!(s.tabs[1].root.leaves(), [4, 2]);
		assert_eq!(s.tabs[0].root, Node::Leaf(3));
		assert_eq!(s.move_to_tab(2, 2, 32), Err(String::from("the block is already in that tab")));
		assert!(s.move_to_tab(2, 3, 32).is_err(), "tab numbers count the block's session only");
		s.move_to_new_tab(2, 33).expect("moves");
		assert_eq!(s.tabs.last().map(|t| (t.id, t.space, t.root.leaves())), Some((33, 1, vec![2])));
		assert_eq!(s.move_to_new_tab(2, 34), Err(String::from("the block is its tab's only block")));
	}

	#[test]
	fn closing_the_focused_block_focuses_the_previous_and_the_last_closes_the_tab() {
		let mut s = structure();
		assert!(!s.close(3, 90).is_empty());
		assert_eq!((s.tabs[0].root.clone(), s.tabs[0].focus), (Node::Leaf(2), 2));
		assert!(!s.close(2, 90).is_empty());
		assert_eq!(s.active, Some(11));
		assert!(s.panes.iter().all(|p| p.id != 2 && p.id != 3));
		assert!(s.close(99, 90).is_empty());
	}

	#[test]
	fn closing_a_parked_block_takes_it_out_of_its_sessions_deck() {
		let mut s = structure();
		s.panes.push(pane(7));
		s.spaces[1].park.push(7, false);
		assert_eq!(s.close(7, 90), [7]);
		assert!(s.spaces[1].park.is_empty(), "no card is left for a block gone");
		assert!(s.panes.iter().all(|p| p.id != 7));
	}

	#[test]
	fn parking_a_split_block_collapses_its_split_and_it_comes_back_in_a_last_tab() {
		let mut s = structure();
		assert!(s.float(4, Some(3), None, 30).is_ok());
		s.tabs[0].focus = 3;
		assert_eq!(s.park(3, 90), Ok(()));
		assert_eq!(s.spaces[0].park.quiet, [3]);
		let tab = &s.tabs[0];
		assert_eq!((tab.root.clone(), tab.focus), (Node::Leaf(2), 2));
		assert_eq!(tab.pip(4).map(|p| p.owner), Some(2), "its picture in picture stays");
		assert!(s.panes.iter().any(|p| p.id == 3), "the block lives on");
		// Into another session, what shows staying as it was.
		let shown = (s.space, s.active);
		assert_eq!(s.unpark(3, Some(5), 91), Ok(()));
		assert!(s.spaces[0].park.is_empty());
		let back = s.tabs.last().expect("its tab");
		assert_eq!((back.id, back.space, back.root.clone()), (91, 5, Node::Leaf(3)));
		assert_eq!((s.space, s.active, s.reveal), (shown.0, shown.1, None));
		// A picture in picture parks without taking its owner along.
		assert_eq!(s.park(4, 92), Ok(()));
		assert_eq!(s.tabs[0].blocks(), [2]);
	}

	#[test]
	fn a_parked_tabs_only_block_takes_the_tabs_name_along_and_back() {
		let mut s = structure();
		s.tabs[2].name = Some(String::from("logs"));
		assert_eq!(s.park(6, 90), Ok(()));
		assert!(s.space_tabs(5).is_empty());
		// The deck keeps the name through a save.
		let json = serde_json::to_string(&s).expect("serializes");
		let mut s: Structure = serde_json::from_str(&json).expect("parses");
		assert_eq!(s.unpark(6, None, 91), Ok(()));
		let back = &s.tabs[s.tab_of(6).expect("in a tab")];
		assert_eq!((back.space, back.name.as_deref()), (5, Some("logs")));
		assert!(s.spaces[1].park.labels.is_empty());
	}

	#[test]
	fn parking_a_sheet_keeps_what_hung_off_it_in_a_tab_of_its_own() {
		let mut s = structure();
		workplane(&mut s, 4);
		assert!(s.float(3, Some(2), None, 30).is_ok());
		assert_eq!(s.move_beside(2, 4, Dir::Right, 31), Ok(()));
		assert_eq!(s.park(2, 90), Ok(()));
		assert_eq!(s.spaces[0].park.quiet, [2]);
		assert_eq!(s.tabs[s.tab_of(3).expect("kept")].id, 90);
	}

	#[test]
	fn parking_refuses_what_a_window_refuses_and_changes_nothing() {
		let mut s = structure();
		workplane(&mut s, 4);
		assert_eq!(s.park(2, 90), Ok(()));
		let before = serde_json::to_string(&s).expect("serializes");
		for refused in [
			s.park(2, 91),
			s.park(4, 91),
			s.park(99, 91),
			s.unpark(3, None, 91),
			s.unpark(2, Some(77), 91),
		] {
			assert!(refused.is_err());
		}
		assert_eq!(serde_json::to_string(&s).expect("serializes"), before);
	}

	/// Pane `under` parked in session 1's deck and block `block` in its slot
	/// (a window's `Session::open_over`), as the window publishes it.
	fn cover(s: &mut Structure, under: u64, block: u64) {
		let at = s.tab_of(under).expect("a leaf");
		assert!(s.tabs[at].root.replace(under, block));
		s.tabs[at].focus = block;
		s.spaces[0].park.push(under, false);
		s.panes.push(pane(block));
		s.covers.push((block, under));
		let json = serde_json::to_string(&*s).expect("serializes");
		*s = serde_json::from_str(&json).expect("parses");
	}

	#[test]
	fn closing_a_block_opened_over_a_pane_puts_that_pane_back_in_its_slot() {
		let mut s = structure();
		// In a split: 3 goes back beside 2, focused.
		let before = s.tabs[0].root.clone();
		cover(&mut s, 3, 30);
		assert_eq!(s.tabs[0].root.leaves(), [2, 30]);
		assert!(!s.close(30, 90).is_empty());
		assert_eq!((s.tabs[0].root.clone(), s.tabs[0].focus), (before, 3));
		assert!(s.spaces[0].park.is_empty() && s.covers.is_empty());
		assert!(s.panes.iter().all(|p| p.id != 30));
		// A tab's only block: the tab stays, with 4 in it, under a block
		// over a block over it.
		cover(&mut s, 4, 31);
		cover(&mut s, 31, 32);
		assert!(!s.close(32, 90).is_empty());
		assert!(!s.close(31, 90).is_empty());
		assert_eq!((s.tabs[1].id, s.tabs[1].root.clone(), s.tabs[1].focus), (11, Node::Leaf(4), 4));
		assert!(s.spaces[0].park.is_empty() && s.covers.is_empty());
		// Its session ending ends the pane under the block with it.
		cover(&mut s, 4, 33);
		let mut ended = s.remove_session(1);
		ended.sort_unstable();
		assert_eq!(ended, [2, 3, 4, 33]);
		assert!(s.covers.is_empty());
	}

	#[test]
	fn killing_the_shown_session_shows_the_next_and_the_only_one_stays_empty() {
		let mut s = structure();
		let mut ended = s.remove_session(1);
		ended.sort_unstable();
		assert_eq!(ended, [2, 3, 4]);
		assert_eq!((s.space, s.active), (5, Some(12)));
		assert_eq!(s.remove_session(5), [6]);
		assert_eq!(s.spaces.len(), 1, "the only session stays");
		assert!(s.tabs.is_empty() && s.panes.is_empty());
	}

	#[test]
	fn focusing_a_block_elsewhere_shows_it_and_remembers_the_tab_left() {
		let mut s = structure();
		assert!(s.focus(6));
		assert_eq!((s.space, s.active, s.reveal), (5, Some(12), Some(6)));
		assert_eq!(s.shown_tab_of(1).map(|at| s.tabs[at].id), Some(10), "work remembers its tab");
		let json = serde_json::to_string(&s).expect("serializes");
		let back: Structure = serde_json::from_str(&json).expect("parses");
		assert_eq!(back.reveal, Some(6));
	}

	#[test]
	fn names_resolve_by_id_title_program_and_session_preferring_the_shown_tab() {
		let s = structure();
		let blocks = [
			named(2, "", &["zsh", "shell"]),
			named(3, "vim notes", &["zsh", "nvim"]),
			named(4, "", &["zsh", "shell"]),
			named(6, "Build", &["zsh", "cargo"]),
		];
		assert_eq!(lookup(&s, &blocks, "4", None), Ok(4));
		assert_eq!(lookup(&s, &blocks, FOCUSED, None), Ok(3));
		assert_eq!(lookup(&s, &blocks, "play/@focused", None), Ok(6));
		assert_eq!(lookup(&s, &blocks, "build", None), Ok(6), "titles match in any case");
		assert_eq!(lookup(&s, &blocks, "nvim", None), Ok(3));
		// Shells in tabs 10 and 11: the shown tab's wins, or the one beside
		// the block moved.
		assert_eq!(lookup(&s, &blocks, "shell", None), Ok(2));
		assert_eq!(lookup(&s, &blocks, "shell", Some(4)), Ok(4));
		assert!(matches!(lookup(&s, &blocks, "zsh", None), Err(Miss::Ambiguous(_))));
		assert_eq!(lookup(&s, &blocks, "play/zsh", None), Ok(6));
		assert_eq!(
			lookup(&s, &blocks, "play/2", None),
			Err(Miss::Nothing(String::from("no block is called `play/2`")))
		);
		assert!(matches!(lookup(&s, &blocks, "htop", None), Err(Miss::Nothing(_))));
	}

	#[test]
	fn a_parked_block_named_in_two_sessions_is_the_shown_sessions() {
		let mut s = structure();
		s.spaces[0].park.push(7, false);
		s.spaces[1].park.push(8, false);
		let blocks = [named(7, "", &["htop"]), named(8, "", &["htop"])];
		assert_eq!(lookup(&s, &blocks, "htop", None), Ok(7), "work is shown");
		assert_eq!(lookup(&s, &blocks, "htop", Some(6)), Ok(8), "beside a block of play");
		assert_eq!(lookup(&s, &blocks, "play/htop", None), Ok(8));
	}

	/// The structure with tab 10 as 2 | (3 / 7), ratios off center.
	fn three() -> Structure {
		let mut s = structure();
		assert!(s.split(3, pane(7), 21, Axis::Column));
		s.tabs[0].root.set_ratio(20, 0.4, layout::Floor::NONE);
		s.tabs[0].root.set_ratio(21, 0.7, layout::Floor::NONE);
		s
	}

	#[test]
	fn closing_an_owner_hands_its_pips_to_its_heir_and_the_last_leaf_lands_one() {
		let mut s = three();
		s.float(7, Some(2), Some(Corner::TopLeft), 40)
			.expect("floats");
		assert_eq!(s.tabs[0].root.leaves(), [2, 3]);
		assert!(!s.close(2, 90).is_empty());
		assert_eq!(
			s.tabs[0]
				.pips
				.iter()
				.map(|p| (p.pane, p.owner))
				.collect::<Vec<_>>(),
			[(7, 3)]
		);
		assert!(!s.close(3, 90).is_empty());
		let tab = &s.tabs[0];
		assert_eq!((tab.id, tab.root.clone(), tab.focus), (10, Node::Leaf(7), 7), "the PiP landed");
		assert!(tab.pips.is_empty());
		let panes: Vec<u64> = s.panes.iter().map(|p| p.id).collect();
		assert!(!panes.contains(&2) && !panes.contains(&3) && panes.contains(&7));
	}

	#[test]
	fn a_closed_pip_focuses_its_owner_and_a_closed_session_ends_its_pips() {
		let mut s = structure();
		s.float(3, None, None, 40).expect("floats");
		assert_eq!((s.tabs[0].root.clone(), s.tabs[0].focus), (Node::Leaf(2), 2));
		s.tabs[0].zoomed = true;
		assert!(s.focus(3));
		assert!(s.tabs[0].zoomed, "a PiP focused over the zoomed pane keeps the zoom");
		assert!(!s.close(3, 90).is_empty());
		assert_eq!((s.tabs[0].focus, s.tabs[0].pips.len()), (2, 0));
		s.float(4, Some(2), None, 41)
			.expect("a block of another tab floats over 2");
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [10, 12], "tab 11 emptied");
		let mut ended = s.remove_session(1);
		ended.sort_unstable();
		assert_eq!(ended, [2, 4]);
	}

	#[test]
	fn floating_then_docking_gives_back_the_identical_tree() {
		let mut s = three();
		let before = s.tabs[0].root.clone();
		s.float(3, None, None, 40).expect("floats");
		let tab = &s.tabs[0];
		assert!(!tab.root.contains(3));
		// Its heir took the right column; 3 sat in its top half.
		let pip = tab.pip(3).expect("floats");
		assert_eq!((pip.owner, pip.corner, tab.focus), (7, Corner::TopRight, 7));
		s.dock(3, None, 50).expect("docks");
		assert_eq!((s.tabs[0].root.clone(), s.tabs[0].focus), (before, 3));
		assert!(s.tabs[0].pips.is_empty());
		s.float(3, None, Some(Corner::BottomLeft), 51)
			.expect("floats");
		s.dock(3, Some(Dir::Left), 52)
			.expect("docks beside its owner");
		assert_eq!(s.tabs[0].root.leaves(), [2, 3, 7]);
		assert_eq!(s.dock(3, None, 53), Err(String::from("the block is not a picture in picture")));
		assert_eq!(
			s.float(4, None, None, 54),
			Err(String::from("picture in picture needs a second block in its tab"))
		);
	}

	#[test]
	fn a_moved_owner_carries_its_pips_and_a_moved_pip_docks() {
		let mut s = structure();
		s.float(3, None, None, 40).expect("floats");
		s.move_beside(2, 4, Dir::Right, 30).expect("moves");
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [11, 12]);
		let tab = &s.tabs[0];
		assert_eq!(tab.root.leaves(), [4, 2]);
		assert_eq!(
			tab.pips
				.iter()
				.map(|p| (p.pane, p.owner))
				.collect::<Vec<_>>(),
			[(3, 2)]
		);
		assert_eq!(
			s.move_beside(2, 3, Dir::Left, 31),
			Err(String::from("a block cannot move beside a picture in picture"))
		);
		s.move_beside(3, 4, Dir::Down, 31).expect("docks");
		assert_eq!(s.tabs[0].root.leaves(), [4, 3, 2]);
		assert!(s.tabs[0].pips.is_empty());
	}

	#[test]
	fn a_block_leaves_for_another_window_with_its_pips_into_a_new_shown_session() {
		let mut s = structure();
		s.float(3, None, None, 40).expect("floats");
		let (tab, panes) = s.take_block(2, 30).expect("takes");
		// Tab 10 had only block 2 (and its PiP 3): it closed.
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [11, 12]);
		assert_eq!(s.active, Some(11));
		assert!(s.panes.iter().all(|p| p.id != 2 && p.id != 3));
		assert_eq!((tab.id, tab.root.clone(), tab.focus), (30, Node::Leaf(2), 2));
		assert_eq!(
			tab.pips
				.iter()
				.map(|p| (p.pane, p.owner))
				.collect::<Vec<_>>(),
			[(3, 2)]
		);

		let mut to = Structure::default();
		to.land_tab(tab, panes, 50);
		assert_eq!(to.spaces.len(), 1);
		assert_eq!((to.spaces[0].id, to.spaces[0].name.as_str()), (50, DEFAULT_SPACE));
		assert_eq!((to.space, to.active), (50, Some(30)));
		assert_eq!(to.tabs[0].space, 50);
		assert_eq!(to.panes.iter().map(|p| p.id).collect::<Vec<_>>(), [2, 3]);
	}

	#[test]
	fn a_whole_tab_leaves_for_another_window_and_shows_in_its_shown_session() {
		let mut s = structure();
		s.tabs[0].name = Some(String::from("api"));
		let (tab, panes) = s.take_tab(3).expect("takes");
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [11, 12]);
		assert_eq!((s.space, s.active), (1, Some(11)), "the next tab shows");
		assert_eq!(s.panes.iter().map(|p| p.id).collect::<Vec<_>>(), [4, 6]);

		let mut to = Structure::default();
		to.spaces.push(SavedSpace {
			id:           60,
			name:         String::from("other"),
			color:        None,
			shared_tab:   None,
			key:          String::new(),
			start_folder: None,
			locked:       false,
			protected:    None,
			folded:       false,
			note:         None,
			park:         Park::default(),
		});
		to.open_tab(60, 61, pane(62));
		to.land_tab(tab, panes, 70);
		assert_eq!(to.spaces.len(), 1, "no session made");
		assert_eq!((to.space, to.active), (60, Some(10)));
		let landed = &to.tabs[1];
		assert_eq!((landed.id, landed.space, landed.focus), (10, 60, 3));
		assert_eq!(landed.name.as_deref(), Some("api"));
		assert_eq!(landed.root.leaves(), [2, 3]);
		assert_eq!(to.panes.iter().map(|p| p.id).collect::<Vec<_>>(), [62, 2, 3]);
	}

	#[test]
	fn listings_put_each_pip_after_its_owner_and_names_find_it() {
		let mut s = three();
		s.float(2, Some(3), Some(Corner::BottomRight), 40)
			.expect("floats");
		s.float(7, Some(3), Some(Corner::TopLeft), 41)
			.expect("floats");
		assert_eq!(s.tabs[0].blocks(), [3, 7, 2], "top left before bottom right");
		let json = serde_json::to_value(Floating::from(s.tabs[0].pip(2).expect("floats")))
			.expect("serializes");
		assert_eq!(json, serde_json::json!({ "owner": 3, "corner": "br", "stashed": null }));
		let blocks = [named(2, "logs", &["tail"]), named(3, "", &["zsh"]), named(7, "", &["zsh"])];
		assert_eq!(lookup(&s, &blocks, "work/logs", None), Ok(2));
	}

	/// Client `conn` of `kind` on window key `window`.
	fn client(conn: u64, kind: ClientKind, window: Option<&str>) -> ClientInfo {
		ClientInfo {
			conn,
			window: window.map(str::to_owned),
			identity: super::super::identity::Identity::local(),
			kind,
			since: 1,
			controls: false,
		}
	}

	#[test]
	fn window_keys_are_spelled_as_a_command_line_takes_them() {
		assert_eq!(spell_window(""), "\"\"");
		assert_eq!(spell_window("2"), "2");
		assert_eq!(spell_window("job-7"), "job-7");
		assert_eq!(spell_window("a b"), "\"a b\"");
	}

	#[test]
	fn every_window_key_shown_is_addressable_and_others_name_them() {
		let clients = [
			client(40, ClientKind::Window, Some("2")),
			client(41, ClientKind::Window, Some("")),
			client(42, ClientKind::Cli, Some("17")),
		];
		// The first window (empty key) is reachable explicitly, as is 2.
		assert_eq!(unknown_window("", false, false, &clients), None);
		assert_eq!(unknown_window("2", false, false, &clients), None);
		// A script on a key is no window of it.
		assert_eq!(
			unknown_window("17", false, false, &clients).as_deref(),
			Some("no window has key 17; window keys: \"\" (the first), 2")
		);
		// Sessions kept for a key no window shows are still there to script.
		assert_eq!(unknown_window("3", true, false, &clients), None);
		assert_eq!(unknown_window("3", false, true, &clients), None);
		assert_eq!(
			unknown_window("5", false, false, &[client(42, ClientKind::Cli, Some("5"))]).as_deref(),
			Some("no window has key 5, and no window is open")
		);
		// The default key needs no window: scripts run headless.
		assert_eq!(unknown_window("", false, false, &[client(42, ClientKind::Cli, Some(""))]), None);
		// An older daemon says no keys: take the key at its word.
		assert_eq!(unknown_window("9", false, false, &[client(1, ClientKind::Window, None)]), None);
	}

	#[test]
	fn inspected_clients_carry_their_window_key_beside_conn() {
		let inspection = Inspection {
			tree:    Tree { sessions: Vec::new(), detached: Vec::new() },
			panes:   Vec::new(),
			clients: vec![
				client(40, ClientKind::Window, Some("")),
				client(41, ClientKind::Window, Some("2")),
			],
		};
		let json = serde_json::to_value(&inspection).expect("serializes");
		let keys: Vec<(&serde_json::Value, &serde_json::Value)> = json["clients"]
			.as_array()
			.expect("clients")
			.iter()
			.map(|c| (&c["conn"], &c["window"]))
			.collect();
		assert_eq!(keys, [
			(&serde_json::json!(40), &serde_json::json!("")),
			(&serde_json::json!(41), &serde_json::json!("2"))
		]);
	}
}
