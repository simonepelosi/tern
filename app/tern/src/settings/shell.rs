//! Shell preferences: what blocks run and where they start, a pane's
//! environment, terminals' pointer and scrollbar, pasting and the native
//! prompt.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use stencil_settings::settings;
use stencil_term::{ClipboardPolicy, PromptConfig, PromptStyle};
use stencil_termview::{Pointer, RightClick as GridRightClick, Scrollbar as GridScrollbar};
use stencil_window::grammar::Grammar;

use super::{Settings, agents};

/// Set to `1` in a pane's environment while command lenses are on, so the
/// shell integration exports pager hints for recognized commands.
pub const LENSES_ENV: &str = "TERN_LENSES";

/// Set in a pane's environment to the ids of the command lenses turned off one
/// by one, space-separated.
///
/// The shell integration leaves a command its pager when the lens that would
/// show its output is among them.
pub const LENSES_OFF_ENV: &str = "TERN_LENSES_OFF";

/// Set to `1` in a pane's environment while native completion is on, so the
/// shell's Tab widget sends its candidates to Tern.
pub const COMPLETE_ENV: &str = "TERN_COMPLETE";

/// Set to `1` only for the login shell Tern runs in the background to learn
/// the environment a prompt has (`$SHELL -l -i -c 'env -0'`), never in a
/// pane.
///
/// Startup files can then skip what only a prompt wants (an SSH agent
/// asking for a PIN). Documented in docs/src/guides/shell.md.
pub const ENV_CAPTURE_ENV: &str = "TERN_ENV_CAPTURE";

/// Pane environment variable naming the `tern` executable ([`crate::exe`]).
///
/// The shell integration completes `tern`'s command line through it
/// (`$TERN_EXE __complete …`, [`crate::completion`]): this build knows the
/// commands it completes, where the `tern` on `PATH` may predate them.
pub const EXE_ENV: &str = "TERN_EXE";

/// Pane environment variable naming the `tern` executable ([`crate::exe`])
/// while typed agent CLIs are wrapped ([`acp_var`]: until the user answers
/// the first-run question with "no").
///
/// The shell integration then wraps agent CLIs (`claude`, `codex`, …) to
/// open as ACP chats through it (`$TERN_ACP acp --typed=claude …`).
pub const ACP_ENV: &str = "TERN_ACP";

/// A new pane's [`ACP_ENV`] from `agents`: the `tern` executable when typed
/// agent CLIs open as ACP chats (`tern` when it can't be found), empty
/// otherwise, so a pane never inherits it.
pub fn acp_var(agents: &agents::AgentSettings) -> (String, String) {
	// Wrapped until the user has answered with "no" (`Some(false)`): the
	// pane's `tern acp --typed` asks once, or opens the chat.
	let value = if agents.auto_acp == Some(false) {
		""
	} else {
		crate::exe().unwrap_or("tern")
	};
	(String::from(ACP_ENV), String::from(value))
}

/// Environment variables for a new pane: [`EXE_ENV`], [`LENSES_ENV`],
/// [`LENSES_OFF_ENV`] (the lenses `off`) and [`COMPLETE_ENV`].
///
/// The executable is empty when the system can't say; the flags are `1` when on
/// and empty when off, so a pane never inherits them from the Tern pane this
/// process (a window, the daemon) was started in.
pub fn pane_vars(lenses: bool, off: &[String], complete: bool) -> [(String, String); 4] {
	let flag = |on: bool| String::from(if on { "1" } else { "" });
	[
		(String::from(EXE_ENV), String::from(crate::exe().unwrap_or_default())),
		(String::from(LENSES_ENV), flag(lenses)),
		(String::from(LENSES_OFF_ENV), off.join(" ")),
		(String::from(COMPLETE_ENV), flag(complete)),
	]
}

/// Where a new tab starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabDir {
	/// In the focused pane's directory.
	#[default]
	Focused,
	/// In the start folder ([`Settings::start_folder`], home unless set;
	/// the remote user's home on a remote host).
	Home,
}

/// Where blocks opened beside the focused one go ([`Settings::new_splits`]):
/// New shell block, files, browsers, agents, parked blocks dealt back. Split
/// right and Split down (⌘D, ⇧⌘D) always go their own way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDir {
	/// Where the tab has room ([`crate::layout::Node::placement`]): side by
	/// side first, then stacked, the right column before the left.
	#[default]
	Auto,
	/// Right of the focused block, its row sharing the width evenly.
	Right,
	/// Below the focused block, its column sharing the height evenly.
	Below,
}

/// The mouse pointer over terminals ([`Settings::pointer_shape`]), kitty's
/// `default_pointer_shape`; links a click opens show the hand either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerShape {
	/// The I-beam, for selecting text.
	#[default]
	Text,
	/// The arrow.
	Arrow,
}

impl PointerShape {
	/// The grid's pointer.
	pub const fn pointer(self) -> Pointer {
		match self {
			Self::Text => Pointer::Text,
			Self::Arrow => Pointer::Arrow,
		}
	}
}

/// When terminals show their overlay scrollbar ([`Settings::scrollbar`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scrollbar {
	/// While scrolling or when the pointer nears the right edge, then fades.
	#[default]
	Auto,
	/// Whenever there is scrollback to scroll.
	Always,
	/// Never.
	Never,
}

impl Scrollbar {
	/// The grid's scrollbar.
	pub const fn scrollbar(self) -> GridScrollbar {
		match self {
			Self::Auto => GridScrollbar::Auto,
			Self::Always => GridScrollbar::Always,
			Self::Never => GridScrollbar::Never,
		}
	}
}

/// When terminals show right-to-left text in reading order
/// ([`Settings::terminal_bidi`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalBidi {
	/// Main-screen rows reorder; alternate-screen programs keep their drawn
	/// order.
	#[default]
	Auto,
	/// Every row reorders.
	Always,
	/// No row reorders.
	Off,
}

impl TerminalBidi {
	/// The grid's bidi mode.
	pub const fn bidi(self) -> stencil_termview::BidiMode {
		match self {
			Self::Auto => stencil_termview::BidiMode::Auto,
			Self::Always => stencil_termview::BidiMode::Always,
			Self::Off => stencil_termview::BidiMode::Off,
		}
	}
}

/// Whether programs in panes may use a capability, kitty's `yes`/`ask`/`no`
/// option values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
	/// Without asking.
	#[default]
	Allow,
	/// After the user confirms, each time.
	Ask,
	/// Never.
	Deny,
}

/// What happens to text pasted into a pane, kitty's `paste_actions` (its
/// `filter` script and `no-op` aside).
#[settings]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PasteSettings {
	/// `quote-urls-at-prompt`: a URL pasted at a shell prompt is
	/// shell-quoted.
	pub quote_urls_at_prompt: bool = true,
	/// `confirm`: ask before pasting control codes, or newlines into a
	/// program without bracketed paste (which runs each line).
	pub confirm: bool = true,
	/// `confirm-if-large`: ask before pasting more than
	/// [`crate::paste::LARGE`] bytes.
	pub confirm_if_large: bool,
	/// `replace-dangerous-control-codes`: control codes paste as their
	/// visible symbols (␛), without asking.
	pub replace_dangerous_control_codes: bool,
	/// `replace-newline`: newlines paste as NEL, which moves to the next line
	/// without being Enter, into a program without bracketed paste (one with
	/// it takes newlines as text).
	pub replace_newline: bool,
}

/// Whether a middle click pastes the primary selection (Linux; Settings ›
/// General › Selection).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiddlePaste {
	/// As the desktop's middle-click paste setting says (GNOME's; KDE's
	/// takes the primary selection away, so nothing pastes either way).
	#[default]
	Desktop,
	/// Always, whatever the desktop says.
	On,
	/// Never.
	Off,
}

impl MiddlePaste {
	/// The document's preference ([`stencil_ui::HostPrefs::middle_paste`]):
	/// `None` follows the desktop.
	pub const fn pref(self) -> Option<bool> {
		match self {
			Self::Desktop => None,
			Self::On => Some(true),
			Self::Off => Some(false),
		}
	}
}

/// What a plain right-click in a terminal does (Windows; Settings › General ›
/// Selection).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RightClick {
	/// Pastes when there is no selection or link (the default, matching
	/// Windows Terminal); on a selection or link, opens the context menu
	/// unless a program tracks the mouse. Shift+right-click always opens the
	/// context menu.
	#[default]
	Paste,
	/// Copies the selection and clears it; without one, a program tracking
	/// the mouse gets the click, else as [`RightClick::Paste`].
	CopyOrPaste,
	/// Opens the context menu.
	ContextMenu,
}

impl RightClick {
	/// The grid's right-click behavior.
	pub const fn right_click(self) -> GridRightClick {
		match self {
			Self::Paste => GridRightClick::Paste,
			Self::CopyOrPaste => GridRightClick::CopyOrPaste,
			Self::ContextMenu => GridRightClick::Menu,
		}
	}
}

/// What a block runs: the login shell, or [`Settings::agent_command`]
/// through it.
///
/// New shell block and New agent block open their own kind, whatever
/// [`Settings::new_blocks`] says. Scenarios spell it by its word
/// (`block agent`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum BlockKind {
	/// The login shell: the default.
	#[default]
	#[op("shell")]
	Shell,
	/// The agent command.
	#[op("agent")]
	Agent,
}

/// What new tabs and splits open ([`Settings::new_blocks`]).
///
/// A shell or agent block, or a chooser asking which block every time. Saved as
/// [`BlockKind`] was (`"Shell"`, `"Agent"`), so older settings read on.
/// Scenarios spell it by its word (`new-blocks ask`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum NewBlocks {
	/// A shell block: the default.
	#[default]
	#[op("shell")]
	Shell,
	/// An agent block.
	#[op("agent")]
	Agent,
	/// A chooser block listing the block types; the one picked takes its
	/// place (`session::chooser`).
	#[op("ask")]
	Ask,
}

/// What the focus keys do at a tab's edge ([`Settings::focus_edge`]).
///
/// Scenarios spell it by its word (`focus-edge wrap`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum FocusEdge {
	/// Focus stays where it is: the default.
	#[default]
	#[op("stop")]
	Stop,
	/// Focus goes on to the previous or next tab, stopping at the first and
	/// last ([`Session::cross_tab`](crate::session::Session::cross_tab)).
	#[op("tab")]
	Tab,
	/// Focus loops round to the block on the tab's opposite edge in the same
	/// row or column, like Mario leaving one side of the screen
	/// ([`Session::focus_wrap`](crate::session::Session::focus_wrap)).
	#[op("wrap")]
	Wrap,
}

impl NewBlocks {
	/// The kind of block it opens straight away; `None` for [`Self::Ask`].
	pub const fn kind(self) -> Option<BlockKind> {
		match self {
			Self::Shell => Some(BlockKind::Shell),
			Self::Agent => Some(BlockKind::Agent),
			Self::Ask => None,
		}
	}
}

/// Where New agent block (⇧⌘A) opens the agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPlacement {
	/// In a split beside the focused pane, where [`Settings::new_splits`]
	/// puts it.
	#[default]
	Split,
	/// In place of the tab's only pane when that is a shell idle at its
	/// prompt (the shell ends); otherwise in a split.
	ReplaceIfAlone,
	/// In a tab of its own.
	NewTab,
}

/// Every element a [`Settings::prompt_parts`] layout may list: the
/// names of Tern's prompt segments, in the designer's order.
pub fn prompt_segment_names() -> Vec<&'static str> {
	tern_prompt::Engine::catalog()
		.iter()
		.map(|segment| segment.name())
		.collect()
}

/// A prompt style's label for the picker and the palette.
pub const fn prompt_style_label(style: PromptStyle) -> &'static str {
	match style {
		PromptStyle::Imported => "Your p10k config",
		PromptStyle::Tern => "Tern",
		PromptStyle::Lean => "Lean",
		PromptStyle::Classic => "Classic",
		PromptStyle::Rainbow => "Rainbow",
		PromptStyle::Pure => "Pure",
		PromptStyle::Starship => "Starship",
		PromptStyle::Spaceship => "Spaceship",
		PromptStyle::Robbyrussell => "Robby Russell",
		PromptStyle::Agnoster => "Agnoster",
		PromptStyle::Catppuccin => "Catppuccin Powerline",
		PromptStyle::Gruvbox => "Gruvbox Rainbow",
		PromptStyle::Pastel => "Pastel Powerline",
		PromptStyle::Tokyonight => "Tokyo Night",
	}
}

/// The prompt style name in the active locale.
pub fn localized_prompt_style_label(style: PromptStyle) -> std::borrow::Cow<'static, str> {
	match style {
		PromptStyle::Imported => stencil_i18n::tr!("core.settings_prompt_style.your_p10k_config"),
		PromptStyle::Tern => stencil_i18n::tr!("core.settings_prompt_style.tern"),
		PromptStyle::Lean => stencil_i18n::tr!("core.settings_prompt_style.lean"),
		PromptStyle::Classic => stencil_i18n::tr!("core.settings_prompt_style.classic"),
		PromptStyle::Rainbow => stencil_i18n::tr!("core.settings_prompt_style.rainbow"),
		PromptStyle::Pure => stencil_i18n::tr!("core.settings_prompt_style.pure"),
		PromptStyle::Starship => stencil_i18n::tr!("core.settings_prompt_style.starship"),
		PromptStyle::Spaceship => stencil_i18n::tr!("core.settings_prompt_style.spaceship"),
		PromptStyle::Robbyrussell => stencil_i18n::tr!("core.settings_prompt_style.robby_russell"),
		PromptStyle::Agnoster => stencil_i18n::tr!("core.settings_prompt_style.agnoster"),
		PromptStyle::Catppuccin => {
			stencil_i18n::tr!("core.settings_prompt_style.catppuccin_powerline")
		},
		PromptStyle::Gruvbox => stencil_i18n::tr!("core.settings_prompt_style.gruvbox_rainbow"),
		PromptStyle::Pastel => stencil_i18n::tr!("core.settings_prompt_style.pastel_powerline"),
		PromptStyle::Tokyonight => stencil_i18n::tr!("core.settings_prompt_style.tokyo_night"),
	}
}

impl Settings {
	/// The program local blocks run: [`Settings::shell`] with a leading `~/`
	/// as this user's home, else the baked login shell.
	pub fn shell_program(&self) -> String {
		let shell = self.shell.trim();
		if shell.is_empty() {
			return crate::profile::shell().to_owned();
		}
		match shell
			.strip_prefix('~')
			.and_then(|rest| rest.strip_prefix(std::path::is_separator))
		{
			Some(rest) => crate::session::home_dir()
				.join(rest)
				.to_string_lossy()
				.into_owned(),
			None => shell.to_owned(),
		}
	}

	/// Where windows, sessions and tabs on this machine start with no
	/// directory to inherit: [`Settings::start_folder`] under this user's
	/// home ([`start_folder_in`]).
	pub fn start_folder_dir(&self) -> PathBuf {
		start_folder_in(&self.start_folder, &crate::session::home_dir())
	}

	/// Resolve on the target host. An absent override uses the host's usual
	/// start directory; an invalid override falls back to the user's home.
	pub(crate) fn start_folder_for(
		session: Option<&str>,
		home: &Path,
		default: impl FnOnce() -> PathBuf,
	) -> PathBuf {
		session
			.filter(|path| !path.trim().is_empty())
			.map_or_else(default, |path| start_folder_in(path, home))
	}

	/// The native prompt style new shells start with; `None` when
	/// [`Settings::native_prompt`] is off.
	pub fn prompt(&self) -> Option<PromptStyle> {
		self.native_prompt.then_some(self.prompt_style)
	}

	/// How native prompt bars look: [`Settings::prompt_style`] with
	/// [`Settings::prompt_parts`] (what every pane's daemon is told).
	pub fn prompt_config(&self) -> PromptConfig {
		PromptConfig { style: self.prompt_style, parts: self.prompt_parts.clone() }
	}

	/// What programs may do with the clipboard: write it unless
	/// [`Settings::clipboard_write`] denies it, and only ask to read it
	/// (which panes refuse).
	pub fn clipboard_policy(&self) -> ClipboardPolicy {
		let write = self.clipboard_write != Permission::Deny;
		ClipboardPolicy { write_clipboard: write, write_primary: write, ..ClipboardPolicy::default() }
	}
}

/// The folder a [`Settings::start_folder`] of `text` names for `home`'s user.
///
/// `~` and `~/…` resolve under `home`, a relative path from it, an absolute
/// one as it is. Empty, missing or not a folder: `home` (the last two with a
/// warning), so a start folder never fails a spawn.
pub fn start_folder_in(text: &str, home: &Path) -> PathBuf {
	let text = text.trim();
	if text.is_empty() {
		return home.to_path_buf();
	}
	let dir = match text.strip_prefix('~') {
		Some("") => home.to_path_buf(),
		Some(rest) if rest.starts_with(std::path::is_separator) => {
			home.join(rest.trim_start_matches(std::path::is_separator))
		},
		// An absolute path replaces `home`.
		_ => home.join(text),
	};
	if dir.is_dir() {
		// Without a slash completion leaves at its end: a prompt showing the
		// last part of `$PWD` would show nothing.
		return dir.components().collect();
	}
	tracing::warn!(start_folder = text, "the start folder is not a folder: starting at home");
	home.to_path_buf()
}
