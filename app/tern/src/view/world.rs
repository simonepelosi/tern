//! Tern's native half on the generic runtime (its `#[app]` is
//! [`super::app`]'s): the window and headless boot, packaging, the world
//! commands scenario scripts (and `tern shot`) drive, and the `state` JSON.
//!
//! [`World`] is the world commands' grammar: each variant's form says how it
//! is spelled and its doc what it does (`tern help dev` lists them), with the
//! commands of blocks and other parts flattened in from their modules
//! ([`super::navworld`], [`super::gitworld`], [`super::sqlite::world`], …).
//!
//! Fixture and named-scenario roots honor `STENCIL_FIXTURE_ROOT`, which names
//! the app crate directory (for Tern, `app/tern`, containing `goldens`;
//! plugins are in the sibling `../tern-plugins/fixtures`). Developer builds
//! default to this crate in the checkout, found at run time
//! ([`stencil_harness::SourceCrate`]). Shipping builds require this override
//! only for built-in fixtures; explicit file paths and ordinary commands work
//! without it.

#[cfg(any(windows, unix))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
	fmt,
	io::IsTerminal as _,
	num::NonZero,
	path::{Path, PathBuf},
	str::FromStr,
	time::{Duration, Instant},
};

use serde_json::{Value, json};
use stencil_effects::screen::ScreenTransition;
use stencil_harness::{Awaiting, CommandError, Settle, scenario};
use stencil_kit::{cell::CellAdjust, chrome::controls::Controls, rail};
use stencil_termview::GridMenu;
use stencil_window::{
	Mode,
	grammar::{Arg, Grammar, OnOff},
};

use super::{Tern, find, fixture::Fixture, menus, palette, stage};
use crate::{
	layout::{Axis, Dir},
	profile::FontStyle,
	session::{Alert, Session, TabColor, display_path},
	settings::{Layout, QuickStyle, Settings},
};

/// Settle time after a command (ms): animations, then the theme.
const SETTLED_MS: f64 = 450.0;
/// How long `run` lets a command print (real time) when the shell does not
/// say it finished: a program that keeps running, a shell without
/// integration.
const RUN_OUTPUT: Duration = Duration::from_millis(1200);

/// Tern's world commands (see the module docs).
#[derive(Clone, Debug, PartialEq, Grammar)]
pub enum World {
	/// Waits until every visible pane shows its shell prompt, then restarts
	/// the focused caret's blink.
	///
	/// Whole, from a shell with integration, and drawn again for the size the
	/// pane settled on, which it tells a shell the grid held it back from.
	#[op("ready")]
	Ready,
	/// Waits until the focused pane's directory has been read for its git
	/// part, and read again when a finished command asked for it.
	///
	/// A checkout or not ([`crate::gitinfo`]).
	#[op("git-read")]
	GitRead,
	/// Waits until the path under the pointer has been checked for
	/// existence and a followed link's file looked up.
	///
	/// The link modifier held, or a plain click opening links
	/// ([`super::termlinks`]).
	#[op("link-read")]
	LinkRead,
	/// Holds a finger on the first link the phone marks in the focused pane
	/// whose path (as written) or URL holds the text: its preview lifts
	/// ([`super::path_preview::hold`]), as the terminal's long press does.
	#[op("link-hold {text}")]
	LinkHold(String),
	/// Types a command line and Enter into the focused pane and waits (real
	/// time) for the command to finish; one still running after 1.2 s runs
	/// on, unless `done` waits for it however long it takes. `{fixtures}` is
	/// the file fixtures' directory.
	///
	/// Finished: its shell reported it finished and drew its next prompt
	/// whole, and on this machine its directory's git part was read again
	/// for it. A program that keeps running, a line a running program reads
	/// and a shell without integration never say they finished: the wait
	/// ends at 1.2 s (`done` then waits to the harness timeout).
	/// `{fixtures}` is a copy of the committed file fixtures
	/// (`app/tern/goldens/fixtures/files`) in the session's scratch
	/// directory, written `$HOME/tmp/fixtures/files` (quote it with `"`), so
	/// scenarios can `cd` there wherever the shells start and no shot shows
	/// the checkout; `{fixtures}/../NAME` reaches the fixture folder NAME,
	/// copied beside it.
	#[op("run {command} [done]")]
	Run {
		/// The command line.
		command: String,
		/// Wait past 1.2 s until it finished.
		done:    bool,
	},
	/// Waits (real time) until the focused pane's grid shows the text on one
	/// row.
	///
	/// A shell's echo of typed or dropped input, a command's output. Fails at
	/// the harness timeout.
	#[op("expect {text}")]
	Expect(String),
	/// Waits (real time) until no row of the focused pane's grid shows the
	/// text.
	///
	/// A line the shell cleared or redrew (`Ctrl+U`). Fails at the harness
	/// timeout.
	#[op("expect-gone {text}")]
	ExpectGone(String),
	/// Waits (real time) until the focused pane's cursor row, read from the
	/// cursor on, starts with the text.
	///
	/// A shell's answer to a cursor key (`Left`, `Ctrl+A`). Fails at the
	/// harness timeout.
	#[op("expect-cursor {text}")]
	ExpectCursor(String),
	/// Waits for a CSS selector to match a mounted element in the window.
	/// Use after input that makes a program send another frame, before `shot`.
	#[op("expect-node {selector}")]
	ExpectNode(String),
	/// Waits (real time) until no shell in any tab runs a command and each
	/// shows its prompt (whole once it marked a command: shell integration),
	/// then restarts the focused caret's blink.
	///
	/// A command `run` left running finished, on a tab out of sight too; a
	/// shell is back at its prompt after `Ctrl+C`. A line typed with
	/// `key Enter` may not have started yet: `run` waits for it. Fails at the
	/// harness timeout while a program keeps running.
	#[op("finished")]
	Finished,
	/// Waits (real time) until the focused pane's program ended.
	///
	/// A program a key, a signal or Carly ended (an agent's stand-in that
	/// `Ctrl+C` stops). Fails at the harness timeout while it runs on.
	#[op("exited")]
	Exited,
	/// Waits (real time) until the completion popover is open, its rows the
	/// shell's for the filter.
	///
	/// The focused pane's shell answered Tab, and the filter, when it asked
	/// for candidates the shell left out ([`super::complete`]). Fails at the
	/// harness timeout.
	#[op("completing")]
	Completing,
	/// Splits the focused pane.
	#[op("split {to}")]
	Split(Axis),
	/// Closes the focused pane.
	#[op("close")]
	Close,
	/// Zooms the focused pane.
	#[op("zoom")]
	Zoom,
	/// Evens out the split.
	#[op("equalize")]
	Equalize,
	/// Moves the focus towards a side or along reading order.
	#[op("focus {to}")]
	Focus(Step),
	/// Resizes the focused pane.
	#[op("resize-pane {dir}")]
	Resize(Dir),
	/// Opens, switches to or closes a tab.
	#[op("tab {op}")]
	Tab(TabOp),
	/// Renames the active tab.
	#[op("rename {name}")]
	Rename(String),
	/// Opens the command palette, typing the query when one is given (the
	/// rest of the line: `palette reload settings`); `{fixtures}` is the file
	/// fixtures' copy as `run` stages it, typed `~/tmp/fixtures/files`.
	#[op("palette {query...}")]
	Palette(String),
	/// Finds in the focused pane's scrollback.
	#[op("find {query}")]
	Find(String),
	/// Opens the project search over the focused pane's project, searching
	/// for the query when one is given (the rest of the line), and waits for
	/// the search to finish.
	#[op("project-search {query...}")]
	ProjectSearch(String),
	/// Opens the pane or tab popover menu.
	#[op("context {menu}")]
	Context(Menu),
	/// Sets the terminal font size (px); an interface following it follows.
	#[op("font {px}")]
	Font(u16),
	/// Sets the interface's font size (px; none: it follows the terminal's).
	#[op("ui-font-size [{px}]")]
	UiFontSize(Option<u16>),
	/// Sets the Font setting (none or empty: the built-in faces).
	#[op("font-family [{families}]")]
	FontFamily(Option<String>),
	/// Sets a style's font setting, such as Bold (empty: Font's families in
	/// that style).
	#[op("font-family {style} {families}")]
	StyleFamily(FontStyle, String),
	/// Turns a style, such as Bold, on or off (its text then draws as
	/// regular text).
	#[op("font-style {style} {on}")]
	StyleDrawn(FontStyle, OnOff),
	/// Turns Synthetic italics on or off: slanting text whose font has no
	/// italic.
	#[op("font-synthesis {on}")]
	FontSynthesis(OnOff),
	/// Sets the grid's Font weight (100–900).
	#[op("font-weight {weight}")]
	FontWeight(u16),
	/// Sets Line height: whole px or a percentage added to each grid row
	/// (`2`, `-1`, `20%`).
	#[op("adjust-cell-height {height}")]
	CellHeight(Adjust),
	/// Sets Cell width: whole px or a percentage added to each grid column
	/// (`1`, `-1`, `-7%`).
	#[op("adjust-cell-width {width}")]
	CellWidth(Adjust),
	/// Turns Thicken text on or off, on at a strength (0–255) when given.
	#[op("font-thicken {on} [{strength}]")]
	FontThicken(OnOff, Option<u8>),
	/// Sets Padding: the grid's room across and down (px; one value: both).
	#[op("padding {x} [{y}]")]
	Padding(u8, Option<u8>),
	/// Sets the UI font (none or empty: the built-in face).
	#[op("ui-font [{families}]")]
	UiFont(Option<String>),
	/// Sets the Code font (none or empty: the built-in face).
	#[op("code-font [{families}]")]
	CodeFont(Option<String>),
	/// Has the Program icons setting (`program_icons`) give a program key or
	/// command name (`codex`, `nvim`) that icon (`provider-openai`); none
	/// takes the program's entry out.
	#[op("program-icon {program} [{icon}]")]
	ProgramIcon(String, Option<String>),
	/// Draws the system's window controls, or Tern's traffic lights or title
	/// bar buttons in their place.
	///
	/// macOS's traffic lights, Linux's and Windows' title bar buttons
	/// ([`super::csd`]).
	#[op("decorations {controls}")]
	Decorations(Controls),
	/// Simulates the Windows tablet posture for title-bar controls.
	#[op("tablet-posture {on}")]
	TabletPosture(OnOff),
	/// Has the home indicator reach this many points up into the window, as
	/// an iPhone's or iPad's does under a window running to the screen's
	/// foot (0: none, or the keyboard is up).
	#[op("home-indicator {points}")]
	HomeIndicator(u16),
	/// Has the status bar reach this many points down into the window, as
	/// an iPhone's or iPad's does under a window running to the screen's top
	/// edge (0: none).
	#[op("status-bar {points}")]
	StatusBar(u16),
	/// Sets the window glass to that opacity (%), translucent in shots for a
	/// desktop to show through.
	///
	/// As a window draws it: the page stays translucent offscreen too
	/// (headless frames are otherwise opaque, with no desktop behind them), so
	/// shots keep the alpha a desktop would show through and can be
	/// composited over one.
	#[op("glass {opacity}")]
	Glass(Opacity),
	/// Sets the panes' own opacity (%) through glass, apart from the
	/// window's (Settings › Appearance › Pane opacity).
	#[op("pane-glass {opacity}")]
	PaneGlass(Opacity),
	/// Switches the window layout.
	#[op("layout {layout}")]
	Layout(Layout),
	/// Makes the window the quick terminal in this style as it shows on a
	/// display of the viewport's size ([`super::quick::stage`]): its chrome,
	/// and Summon's terminal rows and foot; the window stays the viewport.
	#[op("quick {style}")]
	Quick(QuickStyle),
	/// Drags the staged quick terminal's bottom edge, as Summon, until its
	/// card is that tall in points ([`super::quick::stage_drag`]).
	#[op("quick drag {height}")]
	QuickDrag(f32),
	/// Needs-attention entries recorded on the focused pane
	/// ([`super::inbox::Seed`]).
	#[op(flatten)]
	Alert(super::inbox::Seed),
	/// The inbox: open it, go to its selected entry, clear or close it.
	#[op(flatten)]
	Inbox(super::inbox::Op),
	/// The needs-you cards: age them, put the keys in them.
	#[op(flatten)]
	Needs(super::needs::Op),
	/// Shows tab peek (bare) or Mission Control at rest, or goes back to the
	/// terminal.
	///
	/// The gesture is the harness's `swipe up|down [X Y] [to P] [hold]`.
	#[op("peek [{level}]")]
	Peek(Option<super::peek::Level>),
	/// Parked panes: park, the hand, dealing, where the pile rests
	/// ([`super::park::Op`]).
	#[op(flatten)]
	Park(super::park::Op),
	/// Closes the current session, playing that much of the power-off over
	/// its last frame (0–1, default 1).
	///
	/// `freeze-anims` after it holds the frame mid-way.
	#[op("power-off [{progress}]")]
	PowerOff(Option<super::power_off::Progress>),
	/// Plays a GPU hang: the window's device, renamed to the adapter given,
	/// hung on a command buffer (`GpuPolicy::hung`). Headless sessions keep
	/// the record in memory.
	#[op("gpu-hang {adapter...}")]
	GpuHang(String),
	/// Starts recording what this window process takes in into the
	/// directory (default: `recordings/<time>` in the state directory):
	/// `tern record` ([`crate::record`]).
	#[op("session-record start [{dir}]")]
	RecordStart(Option<String>),
	/// Stops the recording under way (`tern record stop`).
	#[op("session-record stop")]
	RecordStop,
	/// Plays a `tern record` recording back: its hosts as they started,
	/// their daemons' replies on the document clock ([`super::replay`]).
	#[cfg(native)]
	#[op("session-replay {dir}")]
	Replay(Fixture),
	/// Crashes a pane's surface view through its panic boundary, mounting
	/// a full-pane view if needed; defaults to the focused pane.
	/// From a pane's shell, `tern debug crash-pane` targets that invoking
	/// pane. The crashed page offers Reload and a dino runner.
	#[op("crash-pane [{pane}]")]
	CrashPane(Option<u64>),
	/// Themes, scrolling and copying ([`super::qol`]).
	#[op(flatten)]
	Qol(super::qol::Qol),
	/// Tabs and navigation ([`super::navworld`]).
	#[op(flatten)]
	Nav(super::navworld::Nav),
	/// Sessions and blocks ([`super::sessworld`]).
	#[op(flatten)]
	Sess(super::sessworld::Sess),
	/// Remote hosts, played by an in-process daemon
	/// ([`super::remoteworld`]).
	#[op(flatten)]
	Remote(super::remoteworld::Remote),
	/// The preferences page ([`super::prefs::Script`]).
	#[op(flatten)]
	Prefs(super::prefs::Script),
	/// The phone shell ([`super::phone::Script`]).
	#[op(flatten)]
	Phone(super::phone::Script),
	/// The Connect from mobile sheet ([`super::pair::Script`]).
	#[cfg(desktop)]
	#[op(flatten)]
	Pair(super::pair::Script),
	/// A surface protocol recording replayed into the focused pane
	/// ([`super::surface`]).
	#[op(flatten)]
	SurfacePlay(super::surface::Play),
	/// Waits for background syntax highlighting in the focused pane's diffs.
	#[op("surface-highlighted")]
	SurfaceHighlighted,
	/// Surfaces' media viewers ([`super::surface_media::Script`]).
	#[op(flatten)]
	SurfaceMedia(super::surface_media::Script),
	/// Prints a file's text into the focused pane as if its program wrote it
	/// (`\e`: ESC, `\a`: BEL).
	///
	/// Lines end in CR LF, through the stand-in `surface-play` uses: prompts,
	/// bars and output drawn from fixed bytes.
	#[op("feed {file}")]
	Feed(Fixture),
	/// Browser blocks ([`super::browser::Script`]).
	#[op(flatten)]
	Browser(super::browser::Script),
	/// Pictures in picture ([`super::pip::Script`]).
	#[op(flatten)]
	Pip(super::pip::Script),
	/// The Files pane ([`super::filesworld`]).
	#[op(flatten)]
	Files(super::filesworld::Files),
	/// Files (Explorer) blocks ([`super::explorer::world`]).
	#[op(flatten)]
	Explorer(super::explorer::world::Script),
	/// GitHub blocks ([`super::github::world`]).
	#[op(flatten)]
	GitHub(super::github::world::Script),
	/// File blocks ([`super::fileworld`]).
	#[op(flatten)]
	File(super::fileworld::File),
	/// File blocks' breadcrumb picker ([`super::crumbs::world::Script`]).
	#[op(flatten)]
	Crumbs(super::crumbs::world::Script),
	/// Task-manager blocks ([`super::procs::Script`]).
	#[op(flatten)]
	Procs(super::procs::Script),
	/// The widget bar and its editor ([`super::widgets::Script`]).
	#[op(flatten)]
	Widgets(super::widgets::Script),
	/// Screen blocks ([`super::screen::world::Script`]).
	#[op(flatten)]
	Screen(super::screen::world::Script),
	/// Git blocks ([`super::gitworld`]).
	#[op(flatten)]
	Git(super::gitworld::Git),
	/// SQLite blocks ([`super::sqlite::world::Script`]).
	#[op(flatten)]
	Sqlite(super::sqlite::world::Script),
	/// Notebook blocks ([`super::notebook::world::Script`]).
	#[op(flatten)]
	Notebook(super::notebook::world::Script),
	/// Board blocks ([`super::board::world::Script`]).
	#[op(flatten)]
	Board(super::board::world::Script),
	/// Canvas blocks ([`super::canvas::world::Script`]).
	#[op(flatten)]
	Canvas(super::canvas::world::Script),
	/// Profile blocks ([`super::profiler::Script`]).
	#[op(flatten)]
	Profile(super::profiler::Script),
	/// Disassembler blocks ([`super::disasm::world::Script`]).
	#[op(flatten)]
	Disasm(super::disasm::world::Script),
	/// Workplanes ([`super::workplane::Script`]).
	#[op(flatten)]
	Workplane(super::workplane::Script),
	/// The Stencil account and its sign-in card ([`super::account::Script`]).
	#[op(flatten)]
	Account(super::account::Script),
	/// The macOS permissions guide ([`super::permissions::Script`]).
	#[cfg(target_os = "macos")]
	#[op(flatten)]
	Permissions(super::permissions::Script),
	/// Auto update ([`super::update::Script`]).
	#[cfg(hosts)]
	#[op(flatten)]
	Update(super::update::Script),
	/// Send to cloud's pill ([`super::cloud::Script`]).
	#[cfg(desktop)]
	#[op(flatten)]
	Cloud(super::cloud::Script),
	/// Carly, the assistant ([`super::carly::world::Script`]).
	#[cfg(desktop)]
	#[op(flatten)]
	Carly(super::carly::world::Script),
	/// Plugins.
	#[op(flatten)]
	Plugins(Plugins),
}

/// What `plugins` does.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Plugins {
	/// Makes this process's plugins `app/tern-plugins/fixtures`, loaded now
	/// (only without a daemon, whose plugins are its own), and waits (real
	/// time) until they loaded and what they sent is in.
	///
	/// Host halves included, under the `plugins` and `plugins_disabled` that
	/// `settings.json` saves (a headless session's settings are otherwise the
	/// defaults).
	#[op("plugins fixtures")]
	Fixtures,
	/// Makes this process's plugins the package in a directory, or every
	/// package in a plugins directory, loaded now (only without a daemon,
	/// whose plugins are its own), and waits (real time) until they loaded
	/// and what they sent is in.
	///
	/// A plugin of your own in a headless run (`tern shot`, `tern serve`); a
	/// relative path starts at the working directory. Every package runs,
	/// whatever `settings.json` turns off, and their data directories are the
	/// session's own, never the user's. Fails when a package does not load.
	#[op("plugins load {dir}")]
	Load(String),
	/// Runs an action by name, as a key would (`new_tab`,
	/// `plugin.hello.say_hi`).
	#[op("plugins run {action}")]
	Run(String),
	/// Waits until a surface of the focused pane shows the text.
	///
	/// A program's main view or dock, or a lens's native view. In real time
	/// while the plugins work; while they wait on their timers alone, virtual
	/// time runs until the timers fire.
	#[op("plugins expect {text}")]
	Expect(String),
}

/// Where `focus` moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Step {
	/// Towards a side.
	#[op("{dir}")]
	Dir(Dir),
	/// To the next pane in reading order.
	#[op("next")]
	Next,
	/// To the previous pane in reading order.
	#[op("prev")]
	Prev,
}

/// What `tab` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum TabOp {
	/// Opens one.
	#[op("new")]
	New,
	/// Activates the next one.
	#[op("next")]
	Next,
	/// Activates the previous one.
	#[op("prev")]
	Prev,
	/// Closes the active one.
	#[op("close")]
	Close,
	/// Activates the `n`th.
	#[op("{n}")]
	Select(NonZero<usize>),
}

/// The popover menu `context` opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Menu {
	/// The pane menu, over the focused pane.
	#[op("pane")]
	Pane,
	/// The tab menu, under the active tab.
	#[op("tab")]
	Tab,
}

/// The window glass's opacity (%): 0–100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opacity(u8);

impl FromStr for Opacity {
	type Err = String;

	fn from_str(word: &str) -> Result<Self, String> {
		word
			.parse()
			.ok()
			.filter(|&o| o <= 100)
			.map(Self)
			.ok_or_else(|| String::from("expected an opacity from 0 to 100"))
	}
}

impl fmt::Display for Opacity {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl Arg for Opacity {}

/// A cell adjustment (`2`, `-1`, `20%`; `""`: none).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Adjust(CellAdjust);

impl FromStr for Adjust {
	type Err = <CellAdjust as FromStr>::Err;

	fn from_str(word: &str) -> Result<Self, Self::Err> {
		word.parse().map(Self)
	}
}

impl fmt::Display for Adjust {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

impl Arg for Adjust {}

/// Real-time state of a running world command.
#[derive(Debug, Default)]
pub struct Script {
	/// A deadline the current wait runs to.
	until:             Option<Instant>,
	/// The command line `run` typed, which [`ran`] waits for.
	typed:             Option<Typed>,
	/// The text or selector the current expectation waits for.
	expect:            Option<String>,
	/// What `goto` or `insert-path` still types once the picker's listing
	/// landed ([`super::picker::set_query`]).
	pub(super) typing: Option<String>,
	/// The daemons `remote loopback` started in this process.
	loopbacks:         Vec<Loopback>,
}

impl Script {
	/// Takes charge of the daemon `remote loopback` started on `socket`,
	/// whose files are in `dir`: it stops with the app.
	pub(super) fn keep_loopback(&mut self, socket: PathBuf, dir: PathBuf) {
		self.loopbacks.push(Loopback { socket, dir });
	}

	/// The socket of the daemon `remote loopback` started last.
	pub(super) fn last_loopback(&self) -> Option<PathBuf> {
		self.loopbacks.last().map(|l| l.socket.clone())
	}
}

/// A command line `run` typed into a pane.
#[derive(Clone, Copy, Debug)]
struct Typed {
	/// The pane.
	pane:    u64,
	/// The generation ([`crate::session::Pane::command_generation`]) of the
	/// command its shell had started last.
	before:  u64,
	/// Whether its shell reads it as a command line: nothing ran there (it
	/// waited at its prompt, or was still starting), so no program takes it.
	command: bool,
	/// Whether to wait past [`RUN_OUTPUT`] until it finished (`run … done`).
	done:    bool,
}

/// A session daemon `remote loopback` runs in this process, stopped when
/// dropped. A daemon keeps its programs for the next window: left alone it
/// would keep a scenario's shells and their pseudoterminals until the
/// process ends, through every scenario after it.
#[derive(Debug)]
struct Loopback {
	/// The socket it serves.
	socket: PathBuf,
	/// The directory made for it.
	dir:    PathBuf,
}

impl Drop for Loopback {
	fn drop(&mut self) {
		/// How long the daemon gets to end its programs and go.
		const STOP: Duration = Duration::from_secs(2);
		let stopped = match crate::daemon::client::Client::connect_to(&self.socket) {
			Ok((client, _)) => client.stop(&self.socket, STOP),
			// Nothing listens: it never started, or is gone already.
			Err(_) => true,
		};
		if !stopped {
			tracing::warn!(socket = %self.socket.display(), "loopback daemon did not stop");
			return;
		}
		if let Err(error) = std::fs::remove_dir_all(&self.dir) {
			tracing::debug!(dir = %self.dir.display(), error = %error, "cannot remove a loopback daemon's files");
		}
	}
}

impl scenario::World for World {
	type App = Tern;

	#[cfg(native)]
	fn film_session(path: &std::path::Path) -> Result<Vec<String>, String> {
		super::replay::film_session(path)
	}

	fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let _span = tracing::trace_span!("world_command").entered();
		app.stage.reclaim_terms(&mut app.session);
		app.drain_deferred();
		let s = &mut app.session;
		match self {
			Self::Ready => {
				tell_sizes(app);
				if !ready(app) {
					return Ok(Settle::Retry(ready));
				}
				restart_blink(app);
				return Ok(Settle::Until { done: ready, then: SETTLED_MS });
			},
			Self::GitRead => {
				app.render();
				return Ok(Settle::Until { done: git_read, then: SETTLED_MS });
			},
			Self::LinkRead => {
				return Ok(Settle::Until { done: link_read, then: 100.0 });
			},
			Self::LinkHold(text) => {
				let id = s.focus_id().ok_or_else(|| {
					CommandError::Failed(
						stencil_i18n::tr!("core.world_scenario.link_hold_no_pane_has_focus").into_owned(),
					)
				})?;
				let held = super::termlinks::mark_point(app, id, text)
					.is_some_and(|p| super::path_preview::hold(app, id, p.x, p.y));
				if !held {
					return Err(CommandError::Failed(stencil_i18n::tr!(
						"core.world_scenario.link_hold_no_match",
						text = format!("{text:?}")
					)));
				}
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Run { command: line, done } => {
				let no_shell = || {
					CommandError::Failed(
						stencil_i18n::tr!("core.world_scenario.no_running_shell_has_focus").into_owned(),
					)
				};
				let id = s.focus_id().ok_or_else(no_shell)?;
				let line = with_fixtures(line)?;
				if !type_line(app, id, &line, *done) {
					return Err(no_shell());
				}
				return Ok(Settle::Until { done: ran, then: 100.0 });
			},
			Self::Expect(text) | Self::ExpectGone(text) | Self::ExpectCursor(text) => {
				if s.focused().and_then(|p| p.term.as_ref()).is_none() {
					return Err(CommandError::Failed(
						stencil_i18n::tr!("core.world_scenario.expect_no_terminal_has_focus")
							.into_owned(),
					));
				}
				app.script.expect = Some(text.clone());
				let done: fn(&Tern) -> bool = match self {
					Self::ExpectGone(_) => gone,
					Self::ExpectCursor(_) => at_cursor,
					_ => expected,
				};
				return Ok(Settle::Until { done, then: 100.0 });
			},
			Self::ExpectNode(selector) => {
				// Report a bad selector immediately, not as a timeout.
				let matches =
					stencil_harness::dump::query(&mut app.ui, selector).map_err(CommandError::Failed)?;
				if !matches.is_empty() {
					return Ok(Settle::NONE);
				}
				app.script.expect = Some(selector.clone());
				return Ok(Settle::Await { on: node_awaiting, then: 0.0 });
			},
			Self::Exited => return Ok(Settle::Until { done: exited, then: SETTLED_MS }),
			Self::Finished => {
				if !finished(app) {
					return Ok(Settle::Retry(finished));
				}
				// The prompts landed at whatever frame real time let them.
				restart_blink(app);
				return Ok(Settle::Until { done: finished, then: SETTLED_MS });
			},
			Self::Completing => {
				return Ok(Settle::Until { done: super::complete::is_settled, then: SETTLED_MS });
			},
			Self::Split(axis) => s.split(*axis),
			Self::Close => s.close_focused(),
			Self::Zoom => s.toggle_zoom(),
			Self::Equalize => {
				let floor = super::stage::floor(app);
				app.session.by_hand(|s| {
					if let Some(id) = s.tab().map(|t| t.id) {
						s.equalize(id, floor);
					}
				});
			},
			Self::Focus(Step::Dir(d)) => {
				s.focus_dir(*d);
			},
			Self::Focus(Step::Next) => s.focus_cycle(1),
			Self::Focus(Step::Prev) => s.focus_cycle(-1),
			Self::Resize(d) => {
				let floor = super::stage::floor(app);
				app.session.by_hand(|s| s.resize(*d, floor));
			},
			Self::Tab(TabOp::New) => s.new_tab(),
			Self::Tab(TabOp::Next) => super::vtabs::cycle(app, 1, false),
			Self::Tab(TabOp::Prev) => super::vtabs::cycle(app, -1, false),
			Self::Tab(TabOp::Close) => {
				let active = s.nav.active;
				s.close_tab(active);
			},
			Self::Tab(TabOp::Select(n)) => s.select_tab(n.get() - 1),
			Self::Rename(name) => s.rename_tab(Some(name)),
			Self::Palette(query) => {
				#[allow(
					clippy::literal_string_with_formatting_args,
					reason = "`{fixtures}` is the scenario command's own placeholder"
				)]
				let query = if query.contains("{fixtures}") {
					let fixtures = staged_fixtures(query).map_err(|e| {
						CommandError::Failed(stencil_i18n::tr!(
							"core.world_scenario.staging_fixtures_e",
							e = stencil_i18n::Arg::display(&(e))
						))
					})?;
					// Typed as a person would: `~/…`.
					let shown = crate::session::display_path(&fixtures);
					std::borrow::Cow::Owned(query.replace("{fixtures}", &shown))
				} else {
					std::borrow::Cow::Borrowed(query.as_str())
				};
				palette::open(app);
				palette::set_query(app, &query);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Find(query) => {
				find::open(app);
				find::set_query(app, query);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::ProjectSearch(query) => {
				super::search::open(app, (!query.is_empty()).then(|| query.clone()));
				return Ok(Settle::Until { done: super::search::settled, then: SETTLED_MS });
			},
			Self::Context(menu) => {
				app.render();
				open_menu(app, *menu);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Decorations(controls) => super::csd::force(app, *controls),
			Self::TabletPosture(on) => {
				super::csd::set_tablet_posture(app, on.on());
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::HomeIndicator(points) => {
				super::window::set_home_indicator(app, f64::from(*points));
				app.render();
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::StatusBar(points) => {
				super::window::set_status_bar(app, f64::from(*points));
				app.render();
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Glass(Opacity(opacity)) => {
				s.settings.opacity = *opacity;
				s.save_settings();
				stencil_kit::set_glass(&mut app.ui);
			},
			Self::PaneGlass(Opacity(opacity)) => {
				s.settings.pane_opacity = Some(*opacity);
				s.save_settings();
				stencil_kit::set_glass(&mut app.ui);
			},
			Self::Font(px) => s.set_font(*px),
			Self::UiFontSize(px) => {
				s.settings.ui_font_size = *px;
				s.settings.clamp();
				s.save_settings();
			},
			Self::FontFamily(families) => {
				s.settings.font_family = families.clone().unwrap_or_default();
				s.save_settings();
			},
			Self::StyleFamily(style, families) => {
				style.typed_mut(&mut s.settings).clone_from(families);
				s.save_settings();
			},
			Self::StyleDrawn(style, on) => {
				let Some(drawn) = style.drawn_mut(&mut s.settings) else {
					return Err(CommandError::Failed(String::from("regular text cannot be turned off")));
				};
				*drawn = on.on();
				s.save_settings();
			},
			Self::FontSynthesis(on) => {
				s.settings.font_synthetic_style = on.on();
				s.save_settings();
			},
			Self::FontWeight(weight) => {
				s.settings.font_weight = *weight;
				s.settings.clamp();
				s.save_settings();
			},
			Self::CellHeight(adjust) => {
				s.settings.adjust_cell_height = adjust.0;
				s.save_settings();
			},
			Self::CellWidth(adjust) => {
				s.settings.adjust_cell_width = adjust.0;
				s.save_settings();
			},
			Self::FontThicken(on, strength) => {
				s.settings.font_thicken = on.on();
				if let Some(strength) = strength {
					s.settings.font_thicken_strength = *strength;
				}
				s.save_settings();
			},
			Self::Padding(x, y) => {
				s.settings.padding_x = *x;
				s.settings.padding_y = y.unwrap_or(*x);
				s.settings.clamp();
				s.save_settings();
			},
			Self::UiFont(families) => {
				s.settings.ui_font = families.clone().unwrap_or_default();
				s.save_settings();
			},
			Self::CodeFont(families) => {
				s.settings.code_font = families.clone().unwrap_or_default();
				s.save_settings();
			},
			Self::ProgramIcon(program, icon) => {
				let key = program.to_lowercase();
				match icon {
					Some(icon) => {
						s.settings.program_icons.insert(key, icon.clone());
					},
					None => {
						s.settings.program_icons.remove(&key);
					},
				}
				s.save_settings();
			},
			Self::Layout(layout) => {
				tracing::debug!(kind = ?layout, "layout switching");
				s.set_layout(*layout);
			},
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			Self::Quick(style) => {
				super::quick::stage(app, *style);
				return Ok(Settle::After(SETTLED_MS));
			},
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			Self::QuickDrag(height) if app.desktop.quick.is_some() => {
				super::quick::stage_drag(app, *height);
				return Ok(Settle::After(SETTLED_MS));
			},
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			Self::QuickDrag(_) => {
				return Err(CommandError::Failed(String::from(
					"no quick terminal here: `quick summon`",
				)));
			},
			#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
			Self::Quick(_) | Self::QuickDrag(_) => {
				return Err(CommandError::Failed(
					stencil_i18n::tr!("core.world_scenario.quick_no_quick_terminal_here").into_owned(),
				));
			},
			Self::Alert(seed) => seed.apply(app).map_err(CommandError::Failed)?,
			Self::Needs(op) => {
				app.render();
				op.run(app).map_err(CommandError::Failed)?;
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Inbox(op) => {
				app.render();
				op.run(app).map_err(CommandError::Failed)?;
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Peek(level) => {
				app.render();
				super::peek::show(app, level.unwrap_or(super::peek::Level::Peek));
				// The overview's motion and its cards' stills run on the app's
				// clock.
				let on = |app: &Tern| Awaiting::clock(super::peek::ready(app));
				return Ok(Settle::Await { on, then: SETTLED_MS });
			},
			Self::Park(op) => {
				op.run(app).map_err(CommandError::Failed)?;
				if op.at_once() {
					return Ok(Settle::NONE);
				}
				// The hand's motion, turns and face captures run on the app's
				// clock.
				let on = |app: &Tern| Awaiting::clock(super::park::ready(app));
				return Ok(Settle::Await { on, then: SETTLED_MS });
			},
			Self::PowerOff(progress) => {
				let progress = progress.unwrap_or(super::power_off::Progress::END);
				return Ok(super::power_off::run(app, progress));
			},
			Self::CrashPane(pane) => {
				let pane = pane.or_else(|| s.focus_id()).ok_or_else(|| {
					CommandError::Failed(
						stencil_i18n::tr!("core.world_scenario.crash_pane_no_pane_has_focus")
							.into_owned(),
					)
				})?;
				super::stage::crash_pane(app, pane, "Developer-triggered pane crash")
					.map_err(CommandError::Failed)?;
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::GpuHang(adapter) => {
				let mut info = super::prefs::gpu(app).cloned().ok_or_else(|| {
					CommandError::Failed(
						stencil_i18n::tr!("core.world_scenario.gpu_hang_no_device_reported_yet")
							.into_owned(),
					)
				})?;
				info.name.clone_from(adapter);
				info.software = false;
				info.cpu = false;
				stencil_window::GpuPolicy::hung(app, &info, 1);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::RecordStart(dir) => {
				let failed = |why: String| {
					CommandError::Failed(stencil_i18n::tr!(
						"core.world_scenario.session_record_why",
						why = stencil_i18n::Arg::display(&(why))
					))
				};
				let dir = match dir {
					Some(dir) => std::path::PathBuf::from(dir),
					None => crate::record::default_dir().ok_or_else(|| {
						failed(
							stencil_i18n::tr!("core.world_scenario.no_state_directory_to_record_into")
								.into_owned(),
						)
					})?,
				};
				let (hosts, panes) = app.session.recording_start();
				let s = &app.session;
				let window = serde_json::json!({
					"viewport": [app.ui.viewport.w, app.ui.viewport.h],
					"scale": app.ui.scale,
					"theme": format!("{:?}", app.theme).to_lowercase(),
					"active_tab": s.nav.active,
					"focused": s.focus_id().map(|id| id.to_string()),
					"settings": crate::plugins::ops::settings::tree(&s.settings).map_err(failed)?,
				});
				crate::record::start(&dir, crate::record::Start { window, hosts, panes })
					.map_err(|e| failed(e.to_string()))?;
				return Ok(Settle::After(0.0));
			},
			Self::RecordStop => {
				crate::record::stop().map_err(|e| {
					CommandError::Failed(stencil_i18n::tr!(
						"core.world_scenario.session_record_e",
						e = stencil_i18n::Arg::display(&(e))
					))
				})?;
				return Ok(Settle::After(0.0));
			},
			#[cfg(native)]
			Self::Replay(dir) => {
				super::replay::start(app, dir.path()).map_err(|e| {
					CommandError::Failed(stencil_i18n::tr!(
						"core.world_scenario.session_replay_e",
						e = stencil_i18n::Arg::display(&(e))
					))
				})?;
				app.render();
				return Ok(Settle::Until { done: ready, then: 0.0 });
			},
			Self::Qol(command) => {
				command.run(app)?;
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Nav(command) => return command.run(app),
			Self::Phone(script) => return script.run(app),
			#[cfg(desktop)]
			Self::Pair(script) => return script.run(app),
			Self::Sess(command) => return command.run(app),
			Self::Remote(command) => return command.run(app),
			Self::Prefs(script) => {
				app.render();
				return script.run(app);
			},
			Self::SurfacePlay(play) => {
				app.render();
				return play.run(app);
			},
			Self::SurfaceHighlighted => {
				app.render();
				return Ok(Settle::Until { done: super::surface::highlighted, then: SETTLED_MS });
			},
			Self::SurfaceMedia(script) => return script.run(app),
			Self::Feed(file) => {
				let path = file.path();
				let text = std::fs::read_to_string(path)
					.map_err(|e| CommandError::Failed(format!("{}: {e}", path.display())))?;
				app.render();
				return super::surface::feed(app, &printed(&text));
			},
			Self::Browser(script) => {
				app.render();
				return script.run(app);
			},
			Self::Pip(script) => return script.run(app),
			Self::Files(command) => return command.run(app),
			Self::Explorer(command) => return super::explorer::world::run(app, command.clone()),
			Self::GitHub(script) => return script.run(app),
			Self::File(command) => return command.run(app),
			Self::Crumbs(script) => return script.run(app),
			Self::Procs(script) => {
				app.render();
				return script.run(app);
			},
			Self::Widgets(script) => return script.run(app),
			Self::Screen(script) => {
				app.render();
				return script.run(app);
			},
			Self::Git(command) => {
				app.render();
				return command.run(app);
			},
			Self::Sqlite(script) => {
				app.render();
				return script.run(app);
			},
			Self::Notebook(script) => {
				app.render();
				return script.run(app);
			},
			Self::Board(script) => {
				app.render();
				return script.run(app);
			},
			Self::Canvas(script) => {
				app.render();
				return script.run(app);
			},
			Self::Profile(script) => {
				app.render();
				return script.run(app);
			},
			Self::Disasm(script) => return Ok(script.run(app)),
			Self::Workplane(script) => return script.run(app),
			Self::Account(script) => return script.run(app),
			#[cfg(target_os = "macos")]
			Self::Permissions(script) => return Ok(script.run(app)),
			#[cfg(hosts)]
			Self::Update(script) => return script.run(app),
			#[cfg(desktop)]
			Self::Cloud(script) => return script.run(app),
			#[cfg(desktop)]
			Self::Carly(script) => return script.run(app),
			Self::Plugins(Plugins::Fixtures) => {
				if app.session.attached() {
					return Err(CommandError::Failed(
						stencil_i18n::tr!(
							"core.world_scenario.plugins_fixtures_a_daemon_runs_this_machine_s_panes"
						)
						.into_owned(),
					));
				}
				let fixtures = stencil_harness::fixture_root!()
					.map_err(|e| CommandError::Failed(e.to_string()))?
					.join("../tern-plugins/fixtures");
				crate::plugins::use_dir(fixtures);
				// Both halves read their switches from the session's settings,
				// which a headless session starts at the defaults.
				let saved = crate::settings::Settings::load();
				app.session.settings.plugins = saved.plugins;
				app.session.settings.plugins_disabled = saved.plugins_disabled;
				app.session.reload_plugins();
				crate::plugins::reload(app);
				return Ok(Settle::Until { done: plugins_loaded, then: SETTLED_MS });
			},
			Self::Plugins(Plugins::Load(dir)) => {
				if app.session.attached() {
					return Err(CommandError::Failed(
						stencil_i18n::tr!(
							"core.world_scenario.plugins_load_a_daemon_runs_this_machine_s_panes"
						)
						.into_owned(),
					));
				}
				crate::plugins::use_paths(load_paths(dir).map_err(CommandError::Failed)?);
				// Every package it names runs: a headless session's settings
				// are the defaults, a served window's may turn some off.
				app.session.settings.plugins = true;
				app.session.settings.plugins_disabled.clear();
				app.session.reload_plugins();
				crate::plugins::reload(app);
				return Ok(Settle::Until { done: plugins_loaded, then: SETTLED_MS });
			},
			Self::Plugins(Plugins::Run(name)) => {
				let action = name
					.parse::<super::keymap::Action>()
					.map_err(|e| CommandError::Failed(e.to_string()))?;
				super::keys::run(app, action);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Plugins(Plugins::Expect(text)) => {
				app.script.expect = Some(text.clone());
				return Ok(Settle::Await { on: surface_awaiting, then: SETTLED_MS });
			},
		}
		app.render();
		// New shells start in the background: wait for their prompts.
		Ok(Settle::Until { done: ready, then: SETTLED_MS })
	}

	fn answer(&self, app: &Tern) -> Option<Value> {
		match self {
			Self::Sess(command) => command.answer(app),
			_ => None,
		}
	}

	/// A file of the crate's fixtures drops as its copy in the session's
	/// scratch directory ([`super::fileworld::staged`]), as `file open` opens
	/// it: shots show `~/tmp/fixtures/…`, never the checkout.
	fn dropped_file(_: &mut Tern, path: &Path) -> PathBuf {
		super::fileworld::staged(path).unwrap_or_else(|error| {
			tracing::warn!(path = %path.display(), error = %error, "cannot stage a dropped fixture");
			path.to_path_buf()
		})
	}
}

/// Opens `menu`: the pane menu over the focused pane or the tab menu under
/// the active tab.
fn open_menu(app: &mut Tern, menu: Menu) {
	if menu == Menu::Tab {
		let anchor = super::tabbar::anchor(app);
		let r = app.ui.rect(anchor).raw();
		menus::tab_menu(app, None, None, r.x, r.y + r.h + 6.0);
		return;
	}
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let r = app.ui.rect(app.regions.panel).raw();
	let menu = GridMenu { x: r.x + r.w * 0.5, y: r.y + r.h * 0.3, ..Default::default() };
	menus::pane_menu(app, id, menu);
}

/// Whether every visible pane shows its prompt (or ended) ([`shows_prompt`]).
pub(super) fn ready(app: &Tern) -> bool {
	app.session.tab().is_none_or(|t| {
		t.visible()
			.iter()
			.filter_map(|&id| app.session.pane(id))
			.all(shows_prompt)
	})
}

/// Whether pane `p` shows its prompt, or ended: whole
/// ([`stencil_term::Screen::shell_prompt_ready`]) from a shell that marks its
/// prompts (shell integration) and runs nothing, and drawn again for the
/// size it was told last; else (a program running, a shell without
/// integration) with the cursor past the first column of a row with text.
fn shows_prompt(p: &crate::session::Pane) -> bool {
	if !p.alive() || !p.body.is_program() {
		return true;
	}
	let Some(term) = p.term.as_ref() else {
		return false;
	};
	let screen = term.screen();
	// A shell (the pane runs no command of its own) that marked a prompt or a
	// command. A block's program that only printed marks (`feed`'s stand-in)
	// draws no prompt again.
	let marks = p.agent.command.is_none()
		&& p.commands.running.is_none()
		&& !screen.surfaces().listening()
		&& (p.commands.generation > 0 || screen.at_prompt() || screen.redraws_prompt());
	if !marks {
		return p.at_prompt();
	}
	// A size held back from the shell is not its to redraw for yet.
	screen.shell_prompt_ready() && (term.size_untold() || !screen.prompt_redraw_pending())
}

/// Tells each visible pane's program the size its screen has now, which
/// the grid holds back from a shell at its prompt for a moment after a
/// resize ([`stencil_termview::Grid::fit`]): `ready` waits for the prompts
/// drawn for the size the panes settled on.
fn tell_sizes(app: &mut Tern) {
	let Some(visible) = app.session.tab().map(crate::session::Tab::visible) else {
		return;
	};
	for id in visible {
		if let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut())
			&& term.size_untold()
		{
			let screen = term.screen();
			let (cols, rows, cell) = (screen.cols(), screen.rows(), screen.cell_size());
			term.resize_pixels(cols, rows, cell);
		}
	}
}

/// Restarts the blink of the focused pane's caret, as focus coming back does.
///
/// `ready` calls it once every shell is ready, in virtual time the script's:
/// a prompt that landed during the boot's frames moved the caret on
/// whichever frame real time let it, and the blink phase ran from there.
fn restart_blink(app: &mut Tern) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Tern { ui, stage, .. } = app;
	if let Some(handle) = stage.grid_handle(id)
		&& handle.get(ui).is_some_and(|grid| grid.focused(ui))
	{
		handle.focus(ui);
	}
}

/// Whether the focused pane's directory has been read for its git part,
/// with no read asked since outstanding.
fn git_read(app: &Tern) -> bool {
	app.session
		.focused()
		.is_none_or(|p| app.session.git.settled(&p.dir.path))
}

/// Whether the path under the pointer has been checked for existence, and a
/// followed link's file looked up.
fn link_read(app: &Tern) -> bool {
	!super::termlinks::pending(app) && !super::file::looking_up(app)
}

/// Whether the focused pane's grid shows the text `expect` waits for on
/// one of its rows.
fn expected(app: &Tern) -> bool {
	let Some(text) = app.script.expect.as_deref() else {
		return true;
	};
	app.session
		.focused()
		.and_then(|p| p.term.as_ref())
		.is_some_and(|t| {
			let screen = t.screen();
			let shown = screen.shown();
			(0..screen.rows()).any(|row| {
				shown
					.runs(row)
					.into_iter()
					.map(|r| r.text)
					.collect::<String>()
					.contains(text)
			})
		})
}

/// Whether no row of the focused pane's grid shows the text `expect-gone`
/// waits for.
fn gone(app: &Tern) -> bool {
	app.script.expect.is_none() || !expected(app)
}

/// Whether the focused pane's cursor row, read from the cursor's column on,
/// starts with the text `expect-cursor` waits for.
fn at_cursor(app: &Tern) -> bool {
	let Some(text) = app.script.expect.as_deref() else {
		return true;
	};
	app.session
		.focused()
		.and_then(|p| p.term.as_ref())
		.is_some_and(|t| {
			let screen = t.screen();
			let Some((row, col)) = screen.cursor() else {
				return false;
			};
			let mut after = String::new();
			let mut at = col;
			for run in screen.runs(row) {
				let end = run.col.saturating_add(run.cols);
				if end <= col {
					continue;
				}
				// The cells of a run the cursor sits inside that lie before
				// it: a wide character's run takes two columns a cell.
				let cells = if run.clusters.is_empty() {
					run.text.chars().count()
				} else {
					run.clusters.len()
				};
				let skip =
					usize::from(col.saturating_sub(run.col)) * cells / usize::from(run.cols).max(1);
				let start = if run.clusters.is_empty() {
					run.text
						.char_indices()
						.nth(skip)
						.map_or(run.text.len(), |(i, _)| i)
				} else {
					run.clusters
						.get(skip)
						.and_then(|&i| usize::try_from(i).ok())
						.unwrap_or(run.text.len())
				};
				// Blank cells between runs.
				after.extend(std::iter::repeat_n(' ', usize::from(run.col.saturating_sub(at))));
				after.push_str(run.text.get(start..).unwrap_or_default());
				at = end;
			}
			after.starts_with(text)
		})
}

/// Whether the focused pane's program ended (or no pane has focus).
fn exited(app: &Tern) -> bool {
	app.session.focused().is_none_or(|p| !p.alive())
}

/// Whether no shell in any tab runs a command and each shows its prompt:
/// whole ([`stencil_term::Screen::shell_prompt_ready`]) once it marked a
/// command, as a shell with integration does; else drawn.
fn finished(app: &Tern) -> bool {
	let s = &app.session;
	s.tabs
		.iter()
		.flat_map(|t| t.root.leaves())
		.filter_map(|id| s.pane(id))
		.all(|p| {
			let prompt = || {
				if p.commands.generation > 0 {
					p.term
						.as_ref()
						.is_some_and(|t| t.screen().shell_prompt_ready())
				} else {
					p.at_prompt()
				}
			};
			!p.alive() || !p.body.is_program() || (p.commands.running.is_none() && prompt())
		})
}

/// Whether a surface of the focused pane shows the `plugins expect` text.
fn surface_expected(app: &Tern) -> bool {
	let Some(text) = app.script.expect.as_deref() else {
		return true;
	};
	app.session
		.focused()
		.and_then(|p| p.term.as_ref())
		.is_some_and(|t| super::surface::shows(t, text))
}

/// Whether the plugins `plugins fixtures` loaded have nothing under way:
/// loaded and started, what they sent in their panes, in virtual time the
/// script's rather than on whichever frame real time let them.
#[cfg(desktop)]
fn plugins_loaded(app: &Tern) -> bool {
	!app.plugins.reading() && app.session.plugins_quiet()
}

/// Whether the plugins `plugins fixtures` loaded have nothing under way:
/// here they run nowhere.
#[cfg(not(desktop))]
const fn plugins_loaded(_: &Tern) -> bool {
	true
}

/// Match the mounted tree, including controls without searchable text.
fn node_awaiting(app: &Tern) -> Awaiting {
	if let Some(selector) = app.script.expect.as_deref()
		&& app
			.ui
			.query_all(selector)
			.is_ok_and(|nodes| !nodes.is_empty())
	{
		return Awaiting::Nothing;
	}
	wait_for_frame(app, None)
}

/// The plugins directory and data root `plugins load` puts in place of the
/// user's for `dir`.
///
/// A package (a directory with a `plugin.toml`) is linked from a plugins
/// directory staged in the session's scratch directory
/// ([`crate::session::scratch_dir`]); any other directory is the plugins
/// directory itself. The data root is staged beside the link.
///
/// # Errors
/// `dir` is no directory, holds no package, or holds one that does not load.
fn load_paths(dir: &str) -> Result<tern_plugins::manifest::Paths, String> {
	let failed = |path: &Path, error: &dyn fmt::Display| {
		stencil_i18n::tr!(
			"core.world_scenario.plugins_load_failed",
			path = path.to_string_lossy(),
			error = error.to_string(),
		)
	};
	let dir = std::path::absolute(dir).map_err(|e| failed(Path::new(dir), &e))?;
	if !dir.is_dir() {
		return Err(stencil_i18n::tr!(
			"core.world_scenario.plugins_load_not_a_directory",
			path = dir.to_string_lossy(),
		));
	}
	let stage = crate::session::scratch_dir().join("tern-plugins-load");
	let plugins = if dir.join("plugin.toml").is_file() {
		let links = stage.join("plugins");
		std::fs::create_dir_all(&links)
			.and_then(|()| {
				std::fs::write(links.join("package.path"), dir.as_os_str().as_encoded_bytes())
			})
			.map_err(|e| failed(&links, &e))?;
		links
	} else {
		dir.clone()
	};
	let installed = tern_plugins::manifest::load(&plugins);
	if let Some(problem) = installed.problems.first() {
		return Err(failed(Path::new(&problem.dir), &problem.error));
	}
	if installed.packages.is_empty() {
		return Err(stencil_i18n::tr!(
			"core.world_scenario.plugins_load_no_package",
			path = dir.to_string_lossy(),
		));
	}
	Ok(tern_plugins::manifest::Paths { plugins, data: stage.join("data") })
}

/// What `plugins expect` still waits for: the plugins' work, or, while they
/// wait on their timers alone, the session's clock. Once the text shows,
/// what they still send lands too, before app time moves on.
fn surface_awaiting(app: &Tern) -> Awaiting {
	if surface_expected(app) {
		return Awaiting::work(plugins_loaded(app));
	}
	wait_for_frame(app, app.session.focus_id())
}

/// Programs answer in real time, but replay and plugin timers need frames
/// on the scenario clock. A selector can match in any pane; surface text
/// can only match in the focused one.
fn wait_for_frame(app: &Tern, pane: Option<u64>) -> Awaiting {
	let playing = match pane {
		Some(id) => app.plays.in_pane(id),
		None => app.plays.any(),
	};
	if playing {
		return Awaiting::Clock;
	}
	#[cfg(desktop)]
	if app.session.plugins_wait_for_clock() {
		return Awaiting::Clock;
	}
	Awaiting::Work
}

/// Whether the `run` deadline passed.
fn deadline(app: &Tern) -> bool {
	app.script.until.is_none_or(|t| Instant::now() >= t)
}

/// `line` as a shell takes it, `{fixtures}` written as the staged file
/// fixtures ([`staged_fixtures`]) below the home, `$HOME/…`: the shell
/// expands that, and a title shows the same in every session. `run` and
/// `agent-command` write their lines so.
///
/// # Errors
/// When the fixtures cannot be staged.
#[allow(
	clippy::literal_string_with_formatting_args,
	reason = "`{fixtures}` is the scenario command's own placeholder"
)]
pub(super) fn with_fixtures(line: &str) -> Result<std::borrow::Cow<'_, str>, CommandError> {
	if !line.contains("{fixtures}") {
		return Ok(std::borrow::Cow::Borrowed(line));
	}
	let fixtures = staged_fixtures(line).map_err(|e| {
		CommandError::Failed(stencil_i18n::tr!(
			"core.world_scenario.staging_fixtures_e",
			e = stencil_i18n::Arg::display(&(e))
		))
	})?;
	let home = crate::session::home_dir();
	let written = match fixtures.strip_prefix(&home) {
		Ok(rest) => format!("$HOME/{}", rest.display()),
		Err(_) => fixtures.to_string_lossy().into_owned(),
	};
	Ok(std::borrow::Cow::Owned(line.replace("{fixtures}", &written)))
}

/// What `run` writes for `{fixtures}` in `line`: the file fixtures' copy in
/// the session's scratch directory, `~/tmp/fixtures/files`
/// ([`super::fileworld::staged`]), so no shot shows where the checkout lies.
/// The fixture folders the line reaches as `{fixtures}/../NAME` are staged
/// beside it, every one for a bare `{fixtures}/..`.
#[allow(
	clippy::literal_string_with_formatting_args,
	reason = "`{fixtures}` is the scenario command's own placeholder"
)]
fn staged_fixtures(line: &str) -> std::io::Result<PathBuf> {
	let root = stencil_harness::fixture_root!()?;
	let files = root.join(super::fileworld::FIXTURES);
	let all = files
		.parent()
		.map_or_else(|| root.clone(), Path::to_path_buf);
	let mut names = Vec::new();
	for after in line.split("{fixtures}/..").skip(1) {
		if let Some(rest) = after.strip_prefix('/') {
			let name = rest
				.split(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)))
				.next()
				.unwrap_or_default();
			names.push(std::ffi::OsString::from(name));
		} else {
			for entry in std::fs::read_dir(&all)? {
				names.push(entry?.file_name());
			}
		}
	}
	for name in names.iter().filter(|name| !name.is_empty()) {
		super::fileworld::staged(&all.join(name))?;
	}
	super::fileworld::staged(&files)
}

/// Types `line` and Enter into pane `id`'s terminal and has [`ran`] wait for
/// it as `run` does (`done`: past [`RUN_OUTPUT`] until it finished); false
/// when the pane has no terminal.
pub(super) fn type_line(app: &mut Tern, id: u64, line: &str, done: bool) -> bool {
	let Some(pane) = app.session.pane_mut(id) else {
		return false;
	};
	let typed = Typed {
		pane: id,
		before: pane.commands.generation,
		command: pane.commands.running.is_none(),
		done,
	};
	let Some(term) = pane.term.as_mut() else {
		return false;
	};
	term.write(format!("{line}\r").as_bytes());
	app.script.typed = Some(typed);
	app.script.until = Some(Instant::now() + RUN_OUTPUT);
	true
}

/// Whether the command line `run` typed ran as far as `run` waits: its shell
/// started a command after it, reported it finished and drew its next prompt
/// whole, and, in a pane of this machine in sight, the git part of its
/// directory was read again for it (what a finished command sets off). Past
/// [`RUN_OUTPUT`] (without `done`) it may still run: a program that keeps
/// running, once its shell started it; a line a program read, or one a shell
/// without integration (it never marked a prompt or command) ran. A pane
/// that ended or closed counts as done.
pub(super) fn ran(app: &Tern) -> bool {
	let Some(typed) = app.script.typed else {
		return true;
	};
	let Some(pane) = app.session.pane(typed.pane).filter(|p| p.alive()) else {
		return true;
	};
	let prompt = pane
		.term
		.as_ref()
		.is_some_and(|term| term.screen().shell_prompt_ready());
	let started = pane.commands.generation > typed.before;
	if started && pane.commands.finished == Some(pane.commands.generation) && prompt {
		let watched = crate::session::hosts::host_of(pane.id) == crate::session::hosts::LOCAL
			&& app
				.session
				.tab()
				.is_some_and(|t| t.visible().contains(&pane.id));
		return !watched || app.session.git.settled(&pane.dir.path);
	}
	if typed.done || !deadline(app) {
		return false;
	}
	// A shell that marks its prompts starts the line as a command: the
	// deadline counts once it did, however long it took to read it.
	let marks = pane.commands.generation > 0 || prompt;
	started || !typed.command || !marks
}

/// What `feed` prints for fixture text `text`: its lines ending in CR LF
/// (none after the last), `\e` as ESC and `\a` as BEL.
fn printed(text: &str) -> Vec<u8> {
	text
		.strip_suffix('\n')
		.unwrap_or(text)
		.replace("\\e", "\x1b")
		.replace("\\a", "\x07")
		.replace('\n', "\r\n")
		.into_bytes()
}

/// What `tern help` says: the window, the daemon's commands `main.rs` runs
/// before the runtime, and the environment (`tern help dev` adds the
/// [`World`] forms).
pub(super) const HELP: stencil_harness::Help = stencil_harness::Help {
	about:       "core.help.about",
	commands:    &[
		(
			"tern [DIR]",
			"core.help.directory",
		),
		("tern FILE[:LINE[:COL]]", "core.help.file"),
		(
			"tern -e COMMAND [ARGS...]",
			"core.help.execute",
		),
		(
			"tern open [--split right|down|--tab|--preview] [--wait] PATH[:LINE[:COL]]...",
			"core.help.open",
		),
		(
			"tern review [--base REF] [--name NAME] [--focus] [DIR]",
			"core.help.review",
		),
		(
			"tern ls|inspect|new|split|run|move|pip|dock|rename|focus|close|kill|wait|keep-open|send|\
			 capture|process|events|browser ...",
			"core.help.scripting",
		),
		(
			"tern restart [--json]",
			"core.help.restart",
		),
		("tern whoami [--json]", "core.help.whoami"),
		(
			"tern docs [PAGE | search WORD...] [--json]",
			"core.help.docs",
		),
		("tern perf [DAYS]", "core.help.perf"),
		("tern report issue|feature|performance ...", "core.help.report"),
		(
			"tern themes import SOURCE [--name NAME]",
			"core.help.themes_import",
		),
		(
			"tern ctl COMMAND...",
			"core.help.ctl",
		),
		(
			"tern ssh [SSH ARGUMENTS...]",
			"core.help.ssh",
		),
		("tern --version", "core.help.version"),
		(
			"tern plugin list|reload|dir|install|remove|link|unlink|types ...",
			"core.help.plugin",
		),
		(
			"tern daemon [stop] [--socket PATH] [--login]",
			"core.help.daemon",
		),
		(
			"tern remote serve|host-key|install|update|login|trust|setup|doctor|hosts|discover|forget ...",
			"core.help.remote",
		),
		(
			"tern web serve [--listen ADDR:PORT] [--token FILE] [--assets DIR] [--allow-origin \
			 ORIGIN]... [--access FILE]",
			"core.help.web",
		),
	],
	environment: &[
		("TERN_CONFIG_DIR=DIR", "core.help.config_dir"),
		("TERN_DAEMON_SOCKET=PATH", "core.help.daemon_socket"),
		(
			"TERN_AUTH_URL=ORIGIN",
			"core.help.auth_url",
		),
		(
			"TERN_BUILD_URL=ORIGIN",
			"core.help.build_url",
		),
		(
			"STENCIL_TRACE=1",
			"core.help.trace",
		),
	],
};

/// Tern's packaging metadata (`#[app(bundle)]`).
///
/// Includes file types and folders, the session daemon's launch agents, the
/// privacy reasons programs in its panes are asked about, a browser's
/// `Info.plist` policy and a terminal emulator's Linux desktop entry.
pub const BUNDLE: stencil_window::BundleConfig = stencil_window::BundleConfig {
	// Every program in a pane asks macOS as Tern (its responsible process), so
	// each protected resource needs a reason here or the request fails without
	// a prompt. The set includes the access levels macOS 14 split Calendar and
	// Reminders into (full, write-only); the old keys stay for programs built
	// against earlier SDKs.
	usage:        &[
		(
			"NSMicrophoneUsageDescription",
			"A program running in Tern would like to use your microphone.",
		),
		("NSCameraUsageDescription", "A program running in Tern would like to use the camera."),
		(
			"NSAudioCaptureUsageDescription",
			"A program running in Tern would like to access your system's audio.",
		),
		(
			"NSSpeechRecognitionUsageDescription",
			"A program running in Tern would like to use speech recognition.",
		),
		("NSAppleEventsUsageDescription", "A program running in Tern would like to use AppleScript."),
		(
			"NSLocalNetworkUsageDescription",
			"A program running in Tern would like to access the local network.",
		),
		(
			"NSBluetoothAlwaysUsageDescription",
			"A program running in Tern would like to use Bluetooth.",
		),
		(
			"NSLocationUsageDescription",
			"A program running in Tern would like to access your location information.",
		),
		(
			"NSContactsUsageDescription",
			"A program running in Tern would like to access your Contacts.",
		),
		(
			"NSCalendarsUsageDescription",
			"A program running in Tern would like to access your Calendar.",
		),
		(
			"NSCalendarsFullAccessUsageDescription",
			"A program running in Tern would like to access your Calendar.",
		),
		(
			"NSCalendarsWriteOnlyAccessUsageDescription",
			"A program running in Tern would like to add events to your Calendar.",
		),
		(
			"NSRemindersUsageDescription",
			"A program running in Tern would like to access your reminders.",
		),
		(
			"NSRemindersFullAccessUsageDescription",
			"A program running in Tern would like to access your reminders.",
		),
		(
			"NSPhotoLibraryUsageDescription",
			"A program running in Tern would like to access your Photo Library.",
		),
		("NSMotionUsageDescription", "A program running in Tern would like to access motion data."),
		(
			"NSSystemAdministrationUsageDescription",
			"A program running in Tern requires elevated privileges.",
		),
	],
	agents:       &[crate::daemon::AGENT, crate::daemon::LOGIN],
	daemons:      &[crate::limits::HELPER],
	associations: super::file::associations,
	mac:          stencil_window::MacBundle {
		// Web views are a browser: they load plain `http://` from anywhere
		// (dev servers on the network, tailnet names, sites without TLS),
		// which App Transport Security refuses by default.
		web_content_arbitrary_loads: true,
		// Only explicitly marked code-entry fields should receive security
		// codes from Mail or Messages, never terminals or prose composers.
		one_time_codes_need_content_type: true,
		// The menu bar icon's background app, `Tern Tray`
		// (`crate::daemon::server::tray`), which Launch Services must not
		// take for Tern.
		helper: Some("Tray"),
		..stencil_window::MacBundle::DEFAULT
	},
	// A terminal emulator: started in a folder (a file manager's "Open
	// Terminal Here") it opens a tab there, and `tern -e COMMAND [ARGS…]`
	// runs the command in one.
	desktop:      stencil_window::DesktopEntry {
		categories:   &["System", "TerminalEmulator"],
		command_flag: Some("-e"),
	},
};

/// What Tern's browser blocks let pages do (`#[app(web_views)]`).
///
/// Uses Safari's user agent tokens (sites such as Atlassian's refuse WebKit's
/// bare agent), the keyboard staying where Tern puts it (a page focusing an
/// element must not take it from the focused pane), the Web Inspector always.
pub const WEB_VIEWS: stencil_window::WebViewPolicy = stencil_window::WebViewPolicy {
	user_agent:       stencil_window::UserAgent::SafariCompatible,
	page_takes_focus: false,
	inspectable:      true,
};

/// Opens Tern with one tab in `--dir DIR` or the first positional.
///
/// The directory defaults to the current one. Headless: default settings
/// (never saved), the system appearance (driven by the `appearance`
/// command); `app/tern/goldens` holds one scenario per screen. Other
/// flags (launch services' `-psn_…`) are ignored. The native boot of Tern's
/// `#[app]` ([`super::app::boot`]).
///
/// # Errors
/// `--dir` lacks its value, the directory does not resolve, or the file to
/// open does not open.
pub fn boot(args: &[String], mode: Mode) -> Result<Tern, String> {
	let headless = mode == Mode::Headless;
	// Picking a window's store reads this executable's code signature on
	// macOS, some 10 ms: beside the boot, which waits for it below. Nothing
	// before that may ask for the store.
	if cfg!(target_os = "macos") && !headless {
		let _ = stencil_thread::Builder::new("secrets", stencil_thread::Qos::Interactive)
			.spawn(move || stencil_secrets::boot(mode));
	} else {
		stencil_secrets::boot(mode);
	}
	// Listing the installed font families is a round trip to the font
	// server: beside the boot, before the first text layout needs it.
	#[cfg(target_os = "macos")]
	if !headless {
		let _ = stencil_thread::Builder::new("font-families", stencil_thread::Qos::Interactive)
			.spawn(stencil_ui::text::prefetch_families);
	}
	// Before the first text layout, so the Font setting finds their families.
	#[cfg(any(target_os = "ios", target_os = "android"))]
	if !headless {
		register_fonts();
	}
	let launch = Launch::parse(args, Path::new(""))?;
	let settings = if headless {
		// Goldens are written against the default layout (tiles) and pick
		// others with `layout`.
		Settings {
			// A scenario opts in explicitly when it needs a host's installed
			// server.
			lsp: crate::settings::lsp::LspSettings { enabled: false, ..Default::default() },
			..Settings::default()
		}
	} else {
		Settings::load()
	};
	stencil_window::perf::launch_mark("settings");
	// Headless runs (shots, goldens) highlight with the built-in grammars
	// only, whatever the machine has in its syntax folder and plugins.
	let installed = if headless {
		None
	} else {
		// What is wrong with a plugin is said in the interface's language.
		crate::i18n::init_locale(&settings.language);
		crate::syntaxes::install(&settings)
	};
	// Grammar regexes compile off the UI thread while the window comes up,
	// not on the first code block shown (omp's /copy picker).
	#[cfg(native)]
	if !headless {
		stencil_highlight::warm();
	}
	let (dir, asked) = launch
		.named_dir()
		.unwrap_or_else(|| launch_dir(headless, &settings));
	let Launch { file, command, .. } = launch;
	let dir = dunce::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
	// Where this Tern is installed, before an update could rename it.
	#[cfg(hosts)]
	if !headless {
		crate::update::locate();
	}
	// A bundle on a disk image, translocated or in Downloads offers to move
	// to Applications first ([`super::relocate`]).
	#[cfg(target_os = "macos")]
	let relocation = (!headless && settings.ask_to_move)
		.then(crate::firstrun::Relocation::current)
		.flatten();
	// Screen blocks in shots and `serve` share the synthetic test pattern,
	// and process monitors the synthetic process table, in this process or
	// through an in-process daemon: never the screen or the processes of the
	// machine these runs happen on.
	#[cfg(hosts)]
	if headless {
		stencil_screen::source::force_synthetic();
		stencil_procs::force_synthetic();
	}
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	let recovery = !headless && crate::launch_guard::recovering();
	#[cfg(target_os = "macos")]
	let relocation = relocation.filter(|_| !recovery);
	let mut session = Session::new(settings, dir.clone(), headless);
	// A restart's replacement shows the windows that quit, as they were.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	if recovery {
		// In particular, never attach under a saved key with a blank layout.
		// The daemon keeps every saved structure and program untouched.
		session.defer_daemon();
	} else if !headless {
		session.restore_windows(crate::update::restored_windows().unwrap_or_default());
	}
	// Before the daemon's kept sessions replace the fresh tab.
	if asked || command.is_some() {
		session.launch_in(dir, command);
	}
	// Windows keep their programs in the session daemon; headless runs
	// never touch it. iOS and Android run none: their panes are remote
	// hosts'. While the move is offered it waits for the answer (no daemon
	// from the copy that is leaving).
	#[cfg(target_os = "macos")]
	if relocation.is_some() {
		session.defer_daemon();
	} else if !headless && !recovery {
		session.attach_daemon();
	}
	#[cfg(any(target_os = "linux", windows))]
	if !headless && !recovery {
		session.attach_daemon();
	}
	#[cfg(not(hosts))]
	if !headless {
		session.remote_only();
	}
	if !headless {
		// Waits for the thread above, and picks the store if that never ran.
		stencil_secrets::boot(mode);
	}
	let mut app = Tern::unrendered(session, installed);
	if headless {
		app.render();
	}
	// The view built: the kit, its fonts and the plugins loaded.
	stencil_window::perf::launch_mark("ui");
	// Offscreen frames have no desktop behind them to show through (nor do
	// iOS windows).
	if !headless && !cfg!(not(hosts)) {
		stencil_kit::set_glass(&mut app.ui);
	}
	#[cfg(not(hosts))]
	if !headless {
		ios_launch(&mut app);
		super::share_logs::clear();
	}
	#[cfg(target_os = "macos")]
	if let Some(relocation) = relocation {
		super::relocate::ask(&mut app, relocation);
	}
	if let Some(file) = file {
		open_file(&mut app, file)?;
	}
	// After an update, the release notes since the version launched before
	// open as a note once the window settles (`Doc::tick`), unless the user
	// turned that off (`Settings::whats_new`); the version is recorded
	// either way, so turning it on again opens only later notes.
	// Development builds carry the crate's version, not a release's: they
	// never record.
	if !headless && crate::commit().is_some() {
		let seen = crate::changelog::launched(crate::VERSION);
		if app.session.settings.whats_new {
			app.whats_new = seen.and_then(|seen| {
				crate::changelog::since(crate::changelog::CHANGELOG, &seen, crate::VERSION)
			});
		}
	}
	// A desktop window may sign in to a Stencil account (shots, goldens and
	// `serve` never do).
	#[cfg(hosts)]
	if !headless {
		super::account::launch(&mut app);
		// A desktop window manages omp once the user asks.
		super::managed::launch(&mut app);
		// Both start, with the updater, the report senders and the desktop
		// integration, once the window takes input (`window::start_services`).
		app.launch.services_due = true;
	}
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	if recovery {
		super::update::recovery(&mut app);
	}
	Ok(app)
}

/// What a window launch's arguments ask for ([`boot`], and a launch another
/// Tern process handed over: [`second_launch`]).
#[derive(Debug, Default)]
struct Launch {
	/// `--dir DIR`, which a path argument overrides.
	dir:     Option<PathBuf>,
	/// `tern DIR`, or `tern FILE`'s directory.
	target:  Option<PathBuf>,
	/// `tern FILE[:LINE[:COL]]`: its directory, then the file in a tab.
	file:    Option<(PathBuf, Option<stencil_code::LineRange>, Option<u32>)>,
	/// `tern -e COMMAND…` ([`exec_argv`]): the launch's tab runs it.
	command: Option<String>,
}

impl Launch {
	/// Reads `args` (after [`exec_argv`]), relative paths from `base` (empty:
	/// the current directory).
	fn parse(args: &[String], base: &Path) -> Result<Self, String> {
		let mut launch = Self::default();
		let mut it = args.iter();
		while let Some(arg) = it.next() {
			match arg.as_str() {
				"--dir" => {
					launch.dir = Some(base.join(it.next().ok_or("--dir needs a value")?));
				},
				flag if let Some(line) = flag.strip_prefix(EXEC_FLAG) => {
					launch.command = Some(line.to_owned());
				},
				flag if flag.starts_with('-') => {},
				path => {
					if launch.target.is_none() {
						let (bare, line, col) = stencil_editor::file::split_position(path);
						let candidate = base.join(bare);
						if std::fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
							let parent = candidate
								.parent()
								.filter(|p| !p.is_empty())
								.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
							launch.target = Some(parent);
							launch.file = Some((candidate, line, col));
						} else {
							launch.target = Some(base.join(path));
						}
					}
				},
			}
		}
		Ok(launch)
	}

	/// The directory the arguments name for the launch's tab, and whether
	/// they ask for a tab there: a directory argument does, unlike `--dir`
	/// (where `tern open` starts a fresh session) and `tern FILE`, whose file
	/// opens in a tab of its own. `None` when they name none.
	fn named_dir(&self) -> Option<(PathBuf, bool)> {
		match (&self.target, &self.dir) {
			(Some(target), _) => Some((target.clone(), self.file.is_none())),
			(None, Some(dir)) => Some((dir.clone(), false)),
			(None, None) => None,
		}
	}
}

/// Opens a launch's `tern FILE[:LINE[:COL]]` in a tab of its own.
pub(super) fn open_file(
	app: &mut Tern,
	(path, line, col): (PathBuf, Option<stencil_code::LineRange>, Option<u32>),
) -> Result<(), String> {
	let path = dunce::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
	let file = super::file::FileRef::local(path);
	super::file::open(app, super::file::Open { file, line, col, how: super::file::Where::Tab });
	Ok(())
}

/// What a launch `hand_over` hands over leads with when a person typed it
/// ([`typed`]): the Tern taking it opens a tab in its directory, as this
/// launch's own window would have.
const TYPED_FLAG: &str = "--typed";

/// The window layer delivers open requests separately, leaving the same
/// empty command line as a desktop shortcut. Only the latter asks for a
/// shell window.
const ACTIVATE_FLAG: &str = "--activate-only";

#[cfg(any(windows, target_os = "linux", test))]
fn forwarded(mut args: Vec<String>, typed: bool) -> Vec<String> {
	if args.first().is_some_and(|a| a.starts_with("--open-"))
		&& stencil_platform::split_launch(args.clone()).args.is_empty()
	{
		args.insert(0, ACTIVATE_FLAG.to_owned());
	} else if typed {
		args.insert(0, TYPED_FLAG.to_owned());
	}
	args
}

/// Hands this window launch to the Tern already running for this user's
/// session daemon; whether one took it, its main thread opening or raising
/// a window for it (this process then exits).
///
/// Else this process takes the launches that follow (`second_launch`), as
/// does a restart's Tern once the Tern it replaces exited ([`take_over`]).
/// A running Tern that does not take the launch (its last window gone, or
/// no answer within seconds: it hangs) is left behind that way too
/// (`stencil_platform::single_instance`).
///
/// Windows and Linux start the executable for every launch (the Start menu,
/// the taskbar, desktop launchers, a typed `tern`), so a launch while Tern
/// starts (on Windows that can take many seconds) or runs would open a
/// second process and window. macOS needs none: Launch Services hands the
/// Dock's, Finder's and `open`'s launches to the running Tern, and a `tern`
/// typed in a shell opens its own window there. Launches for automation
/// and measurement (`--control`, `--out`, `--exit-after-first-frame`) run on
/// their own, as do Terns with a daemon of their own (`TERN_DAEMON_SOCKET`).
#[cfg(any(windows, target_os = "linux"))]
pub fn hand_over() -> bool {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let Some(lock) = instance_lock(&args) else {
		return false;
	};
	!stencil_platform::single_instance(&lock, forwarded(args, typed()))
}

/// Has this restart's Tern take the launches that follow once the Tern it
/// replaces exited, unless one of them became the running Tern meanwhile.
///
/// Without it each would open a process and window of its own.
/// `update::after_predecessor` calls it once that Tern exited: [`hand_over`]
/// would hand this launch to the quitting Tern, where it would vanish.
#[cfg(any(windows, target_os = "linux"))]
pub fn take_over() {
	let args: Vec<String> = std::env::args().skip(1).collect();
	if let Some(lock) = instance_lock(&args)
		&& stencil_platform::claim_instance(&lock)
	{
		tracing::info!("took over the launches of the Tern this restart replaced");
	}
}

/// The single-instance lock window launch `args` takes part in
/// ([`hand_over`]): none for launches for automation and measurement
/// (`--control`, `--out`, `--exit-after-first-frame`) or without a daemon
/// socket.
#[cfg(any(windows, target_os = "linux"))]
fn instance_lock(args: &[String]) -> Option<String> {
	let own = exec_argv(args.to_vec())
		.iter()
		.any(|arg| matches!(arg.as_str(), "--control" | "--out" | "--exit-after-first-frame"));
	if own {
		return None;
	}
	crate::daemon::socket_path().map(|socket| instance_id(&socket))
}

/// The single-instance lock of the Terns using the daemon on `socket`
/// ([`hand_over`]).
#[cfg(any(windows, target_os = "linux"))]
fn instance_id(socket: &Path) -> String {
	let hash = stencil_hash::stable_hash(socket.as_os_str().as_encoded_bytes());
	format!("so.stencil.tern-{hash:016x}")
}

/// A window launch another Tern process handed this one (`hand_over`,
/// `args` and `cwd` its own): Tern comes to the front and opens the tab, `-e`
/// command and file it asked for, as [`boot`] would have. On Linux it opens
/// them in a window of its own instead (`own_window`), as a launch of a
/// desktop's terminal does.
pub(super) fn second_launch(app: &mut Tern, args: &[String], cwd: &Path) {
	if matches!(args, [flag] if flag == ACTIVATE_FLAG) {
		app.system.activate_app();
		return;
	}
	let (typed, args) = match args.split_first() {
		Some((first, rest)) if first == TYPED_FLAG => (true, rest),
		_ => (false, args),
	};
	tracing::info!(typed, args = args.len(), "window launch handed over");
	#[cfg(target_os = "linux")]
	if super::windows::can_open(app) {
		let focused = super::windows::any_focused(app);
		let start = app.session.settings.start_folder_dir();
		match own_window(args, cwd, typed, focused, start) {
			Ok(Some(launched)) => {
				super::windows::launch(app, launched);
				app.render();
				return;
			},
			Ok(None) => {},
			Err(error) => {
				stencil_kit::toast_level(
					&mut app.ui,
					stencil_kit::ToastLevel::Error,
					&stencil_i18n::tr!("core.world.couldn_t_open_what_tern_was_started_with"),
					&error,
				);
				app.render();
				return;
			},
		}
	}
	app.system.activate_app();
	if let Err(error) = open_launch(app, args, cwd, typed) {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&stencil_i18n::tr!("core.world.couldn_t_open_what_tern_was_started_with"),
			&error,
		);
	}
	app.render();
}

/// The window handed-over launch `args` from `cwd` (`typed` or not) opens
/// on Linux ([`second_launch`]), `None` to open what it asks for in the
/// focused window instead: a tab, command or file asked while one of
/// Tern's windows has focus (`focused`: `tern .` or `tern FILE` typed in a
/// pane). Every other launch gets a window of its own, as its own process
/// would have shown, starting where it names, else in the start folder
/// `start`: the running Tern's window cannot come to the front on Wayland
/// without the launcher's activation token, which this process never had,
/// so the launch would show nothing (and one asking for nothing, from a
/// desktop launcher or a keyboard shortcut, nothing anywhere).
///
/// # Errors
/// The arguments do not read, or name a folder that is missing.
#[cfg(any(target_os = "linux", test))]
fn own_window(
	args: &[String],
	cwd: &Path,
	typed: bool,
	focused: bool,
	start: PathBuf,
) -> Result<Option<super::windows::Launched>, String> {
	let launch = Launch::parse(&exec_argv(args.to_vec()), cwd)?;
	let named = launch.named_dir();
	let (dir, asked) = named
		.clone()
		.unwrap_or_else(|| here_or_home(Some(cwd.to_path_buf()), typed));
	if focused && (asked || launch.command.is_some() || launch.file.is_some()) {
		return Ok(None);
	}
	let dir = if named.is_some() || asked {
		dunce::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?
	} else {
		start
	};
	Ok(Some(super::windows::Launched { dir, asked, command: launch.command, file: launch.file }))
}

/// Opens what launch `args` from `cwd` asked for in window `app`
/// ([`second_launch`]).
fn open_launch(app: &mut Tern, args: &[String], cwd: &Path, typed: bool) -> Result<(), String> {
	let launch = Launch::parse(&exec_argv(args.to_vec()), cwd)?;
	let (dir, asked) = launch
		.named_dir()
		.unwrap_or_else(|| here_or_home(Some(cwd.to_path_buf()), typed));
	if asked || launch.command.is_some() {
		let dir = dunce::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
		app.session.launch_in(dir, launch.command);
	}
	if let Some(file) = launch.file {
		open_file(app, file)?;
	}
	Ok(())
}

/// The window flag `tern -e COMMAND…` becomes ([`exec_argv`]): `--exec=`
/// and the command line.
const EXEC_FLAG: &str = "--exec=";

/// `tern -e COMMAND [ARGS…]` as one [`EXEC_FLAG`] argument, the command line
/// [`crate::browse::command_line`] makes of the words (one word is a line
/// as it is). The runtime's option parsing would otherwise mix the
/// command's own arguments into Tern's. Only a leading `-e` counts, as
/// desktops start terminals (`X-TerminalArgExec`, KDE's and XFCE's
/// terminal launchers); anywhere else it is an ordinary argument.
pub(super) fn exec_argv(args: Vec<String>) -> Vec<String> {
	match args.split_first() {
		Some((flag, words)) if flag == "-e" && !words.is_empty() => {
			let line = crate::browse::command_line(words).unwrap_or_default();
			vec![format!("{EXEC_FLAG}{line}")]
		},
		_ => args,
	}
}

/// Where a window opened without a directory starts, and whether the
/// launch asked for it ([`Session::launch_in`]).
///
/// A typed `tern` ([`typed`]) asks for a tab in the current directory, as
/// `tern .` does; a headless run starts a fresh session there. On Linux a
/// file manager's "Open Terminal Here" (Dolphin, Nemo, Thunar,
/// `xdg-terminal-exec`) starts Tern in the folder without a terminal: any
/// directory but `/` and home ([`file_manager_dir`]) asks for a tab there.
/// Else the start folder (Settings › General › Start folder, home unless
/// set): the Dock, Finder, the Start menu and desktop launchers start apps
/// in `/`, home, `System32` or the app's own folder.
fn launch_dir(headless: bool, settings: &Settings) -> (PathBuf, bool) {
	let cwd = std::env::current_dir().ok();
	if headless {
		return (cwd.unwrap_or_else(crate::session::home_dir), false);
	}
	match here_or_home(cwd, typed()) {
		(_, false) => (settings.start_folder_dir(), false),
		asked => asked,
	}
}

/// [`launch_dir`] of a window launch in `cwd`, `typed` or not.
fn here_or_home(cwd: Option<PathBuf>, typed: bool) -> (PathBuf, bool) {
	let home = crate::session::home_dir();
	let asked = |cwd: &PathBuf| typed || (cfg!(target_os = "linux") && file_manager_dir(cwd, &home));
	match cwd.filter(asked) {
		Some(cwd) => (cwd, true),
		None => (home, false),
	}
}

/// Set by [`mark_typed`].
#[cfg(any(windows, unix))]
static TYPED: AtomicBool = AtomicBool::new(false);

/// Marks this window launch as a typed `tern` ([`typed`]).
///
/// On Windows `main` calls it for a launch `tern.com` started: a
/// GUI-subsystem program has no terminal for standard input, whether
/// started from a console, Explorer's address bar or Run. On macOS and
/// Linux it calls it for the window a typed `tern` restarted detached from
/// its shell, its standard input no longer the terminal.
#[cfg(any(windows, unix))]
pub fn mark_typed() {
	TYPED.store(true, Ordering::Relaxed);
}

/// Whether a person typed the `tern` launching this window, in a shell (its
/// standard input a terminal) or, on Windows, anywhere `tern.com` runs
/// ([`mark_typed`]).
pub(crate) fn typed() -> bool {
	#[cfg(any(windows, unix))]
	if TYPED.load(Ordering::Relaxed) {
		return true;
	}
	std::io::stdin().is_terminal()
}

/// Whether `cwd` (canonical, as the current directory is) is a folder a
/// file manager started Tern in rather than where a desktop launcher
/// starts apps: neither `/` nor `home` (compared canonical: home may be a
/// link, as `/home` to `/var/home` on Fedora's atomic desktops).
fn file_manager_dir(cwd: &Path, home: &Path) -> bool {
	cwd.parent().is_some() && dunce::canonicalize(home).map_or(true, |home| home != cwd)
}

/// Environment variable naming an OpenSSH private key file the iOS app takes as
/// its device key at launch.
///
/// For automation: a key a test host already trusts;
/// `SIMCTL_CHILD_TERN_DEVICE_KEY` through `simctl launch`.
pub const DEVICE_KEY_ENV: &str = "TERN_DEVICE_KEY";

/// The folder whose font files Tern registers at launch ([`register_fonts`]),
/// which the user reaches without root: on iOS `<home>/Documents/Fonts`, the
/// Files app's "On My iPhone › Tern › Fonts", beside Themes and Plugins; on
/// Android `Fonts` in the app's external files, `Android/data/<package>/files`
/// on shared storage (over USB, from a file manager, with `adb push`),
/// else in its internal files when there is no shared storage.
#[cfg(any(target_os = "ios", target_os = "android"))]
pub fn fonts_folder() -> Option<std::path::PathBuf> {
	#[cfg(target_os = "ios")]
	let base = stencil_os::user::home().map(|home| home.join("Documents"));
	#[cfg(target_os = "android")]
	let base = stencil_platform::android::activity().and_then(|activity| {
		activity
			.external_data_path()
			.or_else(|| activity.internal_data_path())
	});
	base.map(|base| base.join("Fonts"))
}

/// Registers the font files of [`fonts_folder`] (made when missing) for
/// this process: an app sees only the system's fonts and the ones it
/// registers.
#[cfg(any(target_os = "ios", target_os = "android"))]
fn register_fonts() {
	let Some(dir) = fonts_folder() else {
		return;
	};
	if let Err(error) = std::fs::create_dir_all(&dir) {
		tracing::warn!(error = %error, dir = %dir.display(), "cannot make the fonts folder");
		return;
	}
	stencil_ui::text::register_font_folder(&dir);
}

/// iOS launch: takes the device key from [`DEVICE_KEY_ENV`] when set (else
/// makes or loads its own) and publishes its public half beside the
/// settings. Until a host is added, the window shows how to connect one
/// (`phone`'s welcome).
#[cfg(not(hosts))]
fn ios_launch(app: &mut Tern) {
	let secrets = stencil_secrets::secrets();
	let key = match std::env::var_os(DEVICE_KEY_ENV) {
		Some(path) => crate::device::import(&secrets, std::path::Path::new(&path)),
		None => crate::device::key(&secrets),
	};
	match key {
		Ok(key) => {
			if let Some(dir) = crate::settings::config_dir()
				&& let Err(error) = crate::device::publish(&key, &dir)
			{
				tracing::warn!(error = %error, "cannot write device public key");
			}
		},
		Err(error) => {
			tracing::error!(error = %error, "cannot load device key");
			app.session.out.toast(crate::session::Toast {
				level: stencil_kit::ToastLevel::Error,
				text:  String::from("No key for this device"),
				sub:   error.to_string(),
				pane:  None,
			});
		},
	}
}

impl Tern {
	/// What Tern shows: tabs, the focused pane (its scrollbar's thumb and
	/// ticks too), visible grid sizes, overlays, settings, viewport and the
	/// focused element (the control protocol's `state`, and Open logs and
	/// app state's snapshot).
	pub(super) fn state(&mut self) -> Value {
		self.stage.reclaim_terms(&mut self.session);
		let file_blocks = super::fileworld::state(self);
		// The focused pane's scrollbar: the thumb's top and length and its
		// ticks' tops (viewport px).
		let bar = self
			.session
			.focused()
			.and_then(|p| self.stage.grid(&self.ui, p.id))
			.map(|g| g.bar());
		let rail = bar
			.and_then(|bar| rail::geometry(&mut self.ui, bar))
			.map(|g| {
				json!({
					"thumb": g.thumb.map(|(top, len)| [top, len]),
					"marks": g.marks.iter().map(|&(top, _)| top).collect::<Vec<_>>(),
				})
			});
		let s = &self.session;
		let alert = |a: Option<Alert>| match a {
			None => Value::Null,
			Some(Alert::Bell) => json!("bell"),
			Some(Alert::Done(status)) => json!({ "done": status }),
			Some(Alert::Exited(status)) => json!({ "exited": status }),
			Some(Alert::Waiting) => json!("waiting"),
			Some(Alert::Finished) => json!("finished"),
			Some(Alert::Failed) => json!("failed"),
		};
		let tabs: Vec<Value> = s
			.tabs
			.iter()
			.enumerate()
			.map(|(i, t)| {
				json!({
					"title": s.tab_title(t),
					"color": t.color.map(TabColor::key),
					"panes": t.root.leaves().len(),
					"active": i == s.nav.active,
					"zoomed": t.zoomed,
					"broadcast": i == s.nav.active && s.broadcasting(),
					"busy": s.tab_busy(t),
					"alert": alert(s.tab_alert(t)),
				})
			})
			.collect();
		let focused = s.focused().map(|p| {
			json!({
				"id": p.id,
				"label": p.label(),
				"cwd": display_path(&p.dir.path),
				"git": s.git_of(p.id).map(|g| json!({
					"branch": g.branch,
					"ahead": g.ahead,
					"behind": g.behind,
					"staged": g.staged,
					"modified": g.modified,
					"untracked": g.untracked,
					"conflicted": g.conflicted,
				})),
				"running": p.commands.running.as_ref().map(|r| r.line.clone()),
				"busy": p.busy(),
				"last": p.commands.last.as_ref().map(|l| json!({ "line": l.line, "status": l.status })),
				"exited": p.exited,
				"error": p.error,
				"prompt": p.at_prompt(),
				"selection": p.term.as_ref().and_then(|t| t.screen().selection_text()),
				"rail": rail,
				// Its recording ([`super::record`]): phase and length.
				"recording": super::record::recording(s, p.id).map(|r| json!({
					"phase": format!("{:?}", r.phase).to_lowercase(),
					"elapsed_ms": u64::try_from(r.elapsed.as_millis()).unwrap_or(u64::MAX),
				})),
				// What its surfaces lately sent the program (a click's action).
				"surface_events": self
					.stage
					.surfaces(p.id)
					.map_or_default(|views| views.heard().cloned().collect::<Vec<_>>()),
			})
		});
		let panes: Vec<Value> = stage::sizes(self)
			.into_iter()
			.map(|(id, cols, rows)| json!({ "id": id, "cols": cols, "rows": rows }))
			.collect();
		let gaps = s.settings.gaps(super::shell::layout(self));
		let mut state = json!({
			"tabs": tabs,
			"focused": focused,
			"panes": panes,
			"palette": palette::is_open(self).then(|| palette::query(self)),
			"palette_scope": palette::is_open(self).then(|| palette::scope(self).label()),
			"sessions": s.spaces.iter().map(|x| json!({
				"name": x.name,
				"color": x.color.map(TabColor::key),
				"tabs": s.space_tabs(x.id).len(),
				"current": x.id == s.space,
			})).collect::<Vec<_>>(),
			"find": find::state(self).map(|(query, hits, current, nudge)| {
				json!({ "query": query, "hits": hits, "current": current, "nudge": nudge })
			}),
			"project_search": super::search::state(self),
			"theme_dark": s.themes.get(s.theme(true)).map(|t| t.id.clone()),
			"theme_light": s.themes.get(s.theme(false)).map(|t| t.id.clone()),
			"theme_preview": super::theme_picker::state(self),
			"term_select": super::term_select::state(self),
			"menu": menus::is_open(self),
			"layout": s.settings.layout.label().to_lowercase(),
			"tab_orientation": if s.settings.tabs == crate::settings::TabOrientation::Vertical { "vertical" } else { "horizontal" },
			"tab_grouping": s.settings.tab_grouping.key(),
			"tab_sorting": s.settings.tab_sorting.key(),
			"tab_badges": super::tabbar::numbers(self),
			"widgets": super::widgets::state(self),
			"pane_headers": s.settings.pane_headers.label(),
			"material": s.settings.material.label(),
			"opacity": s.settings.opacity,
			"blur": s.settings.blur,
			"hud": super::hud::state(self),
			"gaps": { "pane": gaps.pane, "edge": gaps.edge },
			"density": s.settings.density.label(),
			"picker": super::picker::state(self),
			"pane_drag": self.pane_drag.dragging().map(|dragged| json!({
				"pane": dragged.pane(),
				"block": match dragged {
					super::panedrag::Dragged::Block(block) => Some(block.id()),
					super::panedrag::Dragged::Pane(_) => None,
				},
				"over": self.pane_drag.hover().map(|h| format!("{} {:?}", h.pane, h.place)),
			})),
			"decks": s.space_tabs(s.space).iter().map(|&i| super::deck::Deck::of(s, &s.tabs[i]).describe()).collect::<Vec<_>>(),
			"font": s.settings.font_size,
			"theme": format!("{:?}", self.theme).to_lowercase(),
			"viewport": [self.ui.viewport.w, self.ui.viewport.h],
			"recording": crate::record::status(),
			"csd": self.ui.has_class(self.ui.root(), "csd"),
			"focused_element": stencil_harness::dump::focused_json(&self.ui),
			"inbox": super::inbox::state(self),
			"needs": super::needs::state(self),
			"hosts": super::hosts::state(self),
			"prefs": super::prefs::state(self),
			"peek": super::peek::state(self),
			"pips": super::pip::state(self),
			"files": self.files_state(),
			"file_blocks": file_blocks,
			"pip_commits": self.pip.commits(),
			"screen_effect": stencil_effects::screen::playing(&self.ui).map(|(effect, progress)| {
				let effect = match effect {
					ScreenTransition::Fade(_) => "fade",
					ScreenTransition::Filter(f) if f.kind == super::power_off::filter() => "power-off",
					ScreenTransition::Filter(_) => "filter",
				};
				json!({ "effect": effect, "progress": progress })
			}),
		});
		let face =
			crate::profile::Face::resolve(&mut self.ui.fonts, &self.session.settings.font_family);
		// Past `json!`'s recursion limit: set on its own.
		state["tmux_status"] = json!(self.session.settings.tmux_status);
		state["quicklook"] = super::quicklook::state(self);
		state["lightbox"] = super::lightbox::state(self);
		state["draft"] = super::draft::state(self);
		state["annotator"] = super::annotate::state(self);
		state["crumbs"] = super::crumbs::state(self);
		state["park"] = super::park::state(self);
		state["phone"] = super::phone::state(self);
		state["phone_sheet"] = super::phone_sheet::state(self);
		state["softkeys"] = super::softkeys::state(self);
		#[cfg(desktop)]
		{
			state["connect_mobile"] = super::pair::state(self);
		}
		state["term_link"] = super::termlinks::state(self);
		state["link_preview"] = super::path_preview::state(self);
		state["account"] = super::account::state(self);
		state["task_manager_blocks"] = super::procs::state(self);
		state["screen_blocks"] = super::screen::state(self);
		state["git_blocks"] = super::gitworld::state(self);
		state["sqlite_blocks"] = super::sqlite::state(self);
		state["notebook_blocks"] = super::notebook::state(self);
		state["board_blocks"] = super::board::state(self);
		state["canvas_blocks"] = super::canvas::state(self);
		state["workplane"] = super::workplane::state(self);
		state["profile_blocks"] = super::profiler::state(self);
		state["ui_font"] = json!(self.session.settings.ui_size());
		state["font_family"] = json!(self.session.settings.font_family);
		state["face"] = json!(face.used());
		let mut faces = serde_json::Map::new();
		for style in FontStyle::ALL.into_iter().skip(1) {
			let typed = style.typed(&self.session.settings);
			let grid = &self.session.settings.font_family;
			let used = if style.drawn(&self.session.settings) {
				let styled = crate::profile::Face::styled(&mut self.ui.fonts, style, typed, grid);
				styled.used().map(str::to_owned)
			} else {
				face.used().map(str::to_owned)
			};
			faces.insert(style.to_string(), json!({ "font_family": typed, "face": used }));
		}
		state["faces"] = Value::Object(faces);
		state["tabs_out"] = json!(super::sidebar::out(self));
		state["tabs_resizable"] = json!(self.session.settings.tabs_resizable);
		state["tabs_width"] = json!(super::sidebar::width(self));
		#[cfg(hosts)]
		{
			state["update"] = super::update::state(self);
		}
		state["carly"] = super::carly::state(self);
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		{
			state["quick"] = super::quick::state(self);
		}
		state
	}
}

#[cfg(test)]
mod tests {
	use stencil_harness::commands::Commands;

	use super::*;

	fn strings(words: &[&str]) -> Vec<String> {
		words.iter().map(|w| (*w).to_owned()).collect()
	}

	#[test]
	fn a_leading_e_takes_the_rest_as_one_command_line() {
		assert_eq!(exec_argv(strings(&["-e", "htop", "-d", "5"])), ["--exec=htop -d 5"]);
		// One word is a command line already (XFCE's `-e "%s"`).
		assert_eq!(exec_argv(strings(&["-e", "vim 'a b'"])), ["--exec=vim 'a b'"]);
		assert_eq!(exec_argv(strings(&["-e", "less", "a b"])), ["--exec=less 'a b'"]);
		for untouched in [&["-e"][..], &["~/src", "-e", "ls"], &["shot", "-e"]] {
			assert_eq!(exec_argv(strings(untouched)), strings(untouched));
		}
	}

	#[test]
	fn a_handed_over_launch_finds_its_paths_from_its_own_directory() {
		let tmp = tempfile::tempdir().expect("tmp");
		let cwd = tmp.path();
		let project = cwd.join("project");
		std::fs::create_dir(&project).expect("dir");
		std::fs::write(project.join("notes.txt"), "").expect("file");
		let parse = |words: &[&str]| Launch::parse(&exec_argv(strings(words)), cwd);
		let launch = parse(&["project"]).expect("dir");
		assert_eq!(launch.named_dir(), Some((project.clone(), true)), "a directory asks for a tab");
		let launch = parse(&["project/notes.txt:3"]).expect("file");
		assert_eq!(launch.file, Some((project.join("notes.txt"), Some(3.into()), None)));
		assert_eq!(launch.named_dir(), Some((project.clone(), false)), "the file has its own tab");
		let launch = parse(&["--dir", "project"]).expect("--dir");
		assert_eq!(launch.named_dir(), Some((project.clone(), false)));
		let launch = parse(&["-e", "htop", "-d", "5"]).expect("-e");
		assert_eq!(launch.command.as_deref(), Some("htop -d 5"));
		assert_eq!(launch.named_dir(), None);
		assert!(parse(&["--dir"]).is_err());
		// A typed `tern` without a directory asks for a tab where it ran.
		assert_eq!(here_or_home(Some(project.clone()), true), (project, true));
		assert_eq!(here_or_home(None, true), (crate::session::home_dir(), false));
	}

	#[test]
	fn forwarded_opens_do_not_ask_for_a_shell_as_well() {
		use stencil_platform::Event;
		let cwd = PathBuf::from("work");
		let events = |words: &[&str], typed| {
			stencil_window::second_instance(forwarded(strings(words), typed), cwd.clone())
		};
		for typed in [false, true] {
			let opens = events(&["--open-file", "one.md", "--open-file=two.md"], typed);
			assert!(matches!(opens.as_slice(), [
				Event::SecondInstance { args, .. }, Event::OpenFiles(paths)
			] if args == &[ACTIVATE_FLAG] && paths == &[cwd.join("one.md"), cwd.join("two.md")]));
		}
		assert!(matches!(events(&[], false).as_slice(), [
			Event::SecondInstance { args, .. }
		] if args.is_empty()));
		assert!(matches!(events(&["--open-file=x", "src"], true).as_slice(), [
			Event::SecondInstance { args, .. }, Event::OpenFiles(_)
		] if args == &[TYPED_FLAG, "src"]));
	}

	/// A launch handed to the running Tern on Linux opens a window of its
	/// own, unless it asks for something while a Tern window has focus.
	#[test]
	fn a_handed_over_launch_opens_its_own_window_unless_typed_into_tern() {
		use super::super::windows::Launched;
		let tmp = tempfile::tempdir().expect("tmp");
		let cwd = dunce::canonicalize(tmp.path()).expect("cwd");
		let start = PathBuf::from("/start");
		let home = crate::session::home_dir();
		let own = |words: &[&str], at: &Path, typed, focused| {
			own_window(&strings(words), at, typed, focused, start.clone())
		};
		// A desktop launcher or a keyboard shortcut asks for nothing: a window
		// in the start folder, Tern focused or not.
		let bare = Launched { dir: start.clone(), asked: false, command: None, file: None };
		assert_eq!(own(&[], &home, false, false), Ok(Some(bare)));
		assert!(matches!(own(&[], &home, false, true), Ok(Some(_))));
		// `tern` typed in another terminal: a window with a tab where it ran.
		let here = Launched { dir: cwd.clone(), asked: true, command: None, file: None };
		assert_eq!(own(&[], &cwd, true, false), Ok(Some(here)));
		assert_eq!(
			own(&["-e", "htop"], &home, false, false).map(|l| l.and_then(|l| l.command)),
			Ok(Some(String::from("htop")))
		);
		// Typed in a Tern pane: the focused window opens it.
		assert_eq!(own(&[], &cwd, true, true), Ok(None));
		assert_eq!(own(&["-e", "htop"], &home, false, true), Ok(None));
		assert!(own(&["missing"], &cwd, false, false).is_err());
	}

	#[test]
	fn font_commands_reject_extra_arguments_rather_than_reset_the_font() {
		let commands = Commands::world::<World>();
		let parsed = |line: &str| match scenario::parse_line::<World>(&commands, line) {
			Ok(Some(scenario::Command::World(world))) => Ok(world),
			other => Err(format!("{other:?}")),
		};
		assert_eq!(parsed("font-family"), Ok(World::FontFamily(None)));
		assert_eq!(parsed("font-family \"A, B\""), Ok(World::FontFamily(Some("A, B".into()))));
		// One word is the families, even a style's name.
		assert_eq!(parsed("font-family bold"), Ok(World::FontFamily(Some("bold".into()))));
		assert_eq!(parsed("font-family bold X"), Ok(World::StyleFamily(FontStyle::Bold, "X".into())));
		assert_eq!(
			parsed("font-style bold-italic off"),
			Ok(World::StyleDrawn(FontStyle::BoldItalic, OnOff::Off))
		);
		assert_eq!(parsed("code-font"), Ok(World::CodeFont(None)));
		assert_eq!(parsed("ui-font Georgia"), Ok(World::UiFont(Some("Georgia".into()))));
		let extra = ["font-family bold X extra", "font-family A B C", "ui-font A B", "code-font A B"];
		for line in extra {
			assert!(parsed(line).is_err(), "{line} is a syntax error");
		}
	}

	#[test]
	fn palette_takes_the_rest_of_the_line_as_its_query() {
		let commands = Commands::world::<World>();
		let parsed = |line: &str| match scenario::parse_line::<World>(&commands, line) {
			Ok(Some(scenario::Command::World(world))) => Ok(world),
			other => Err(format!("{other:?}")),
		};
		assert_eq!(parsed("palette"), Ok(World::Palette(String::new())));
		let reload = Ok(World::Palette("Reload settings".into()));
		assert_eq!(parsed("palette Reload settings"), reload);
		assert_eq!(parsed("palette \"Reload settings\""), reload);
	}

	#[cfg(unix)]
	#[test]
	fn only_a_folder_that_is_neither_root_nor_home_is_a_file_managers() {
		let tmp = tempfile::tempdir().expect("tmp");
		let home = tmp.path().join("home");
		let project = home.join("project");
		std::fs::create_dir_all(&project).expect("dirs");
		let home = dunce::canonicalize(&home).expect("home");
		let link = tmp.path().join("linked-home");
		std::os::unix::fs::symlink(&home, &link).expect("link");
		assert!(file_manager_dir(&home.join("project"), &home));
		assert!(!file_manager_dir(&home, &home));
		assert!(!file_manager_dir(&home, &link), "a home reached through a link");
		assert!(!file_manager_dir(Path::new("/"), &home));
	}
}
