//! Native prompt bars: the information line of a shell prompt (directory,
//! git state, last status, …) that the shell sends as data and the terminal
//! draws, instead of the shell painting it into cells.
//!
//! A prompt theme such as powerlevel10k draws a full-width line of colored
//! segments above the input line. Painted into the grid, that line is fragile:
//! it wraps and duplicates when the window resizes, flickers when async state
//! (git) arrives and redraws, and depends on the font having the theme's
//! glyphs. As a bar, the line is no grid row at all: the shell prints only
//! blank columns as its prompt, and the terminal draws the bar as a block of
//! one row's height inserted above that line and the prompt itself (the
//! prompt character, a frame's corner: the bar's *prefix*) over the blank
//! columns. It can never wrap, updating it moves nothing, and nothing of it
//! is text in the grid.
//!
//! # Wire format
//!
//! APC strings, `ESC _ npp;<verb>;<json> ESC \`, with the JSON's control
//! characters escaped (`\u001b` for ESC), so the body never holds ESC or BEL:
//!
//! | Verb | Meaning |
//! | --- | --- |
//! | `s` | The shell's state for the prompt it is about to draw ([`model::ShellState`]: status, pipeline statuses, duration, jobs, vi mode, uid, the environment variables Tern's segments read). Sent once per prompt, before the prompt is printed (not inside it, so redraws don't resend it). The terminal keeps it until the next prompt start (`OSC 133;A`, not `k=s`), which attaches the bar Tern draws from it above the cursor's row as the *current* bar. |
//! | `m` | The current prompt's state changed (zsh's vi mode): the current bar is drawn again. Applies only while its prompt is up (before `OSC 133;C`). |
//! | `p` | The shell's own bar for the prompt it is about to draw (an explicit payload, below): zsh drawing the user's own powerlevel10k configuration. Sent after that prompt's `s` (both are kept: the configuration picks which is drawn); alone, the bar is the shell's whatever the configuration. |
//! | `u` | The current prompt's own bar is now `<json>` (explicit), for state that arrives while the user types (an async git status): nothing moves and the prompt is not redrawn. Applies only while the bar's prompt is up. |
//!
//! Tern draws the bars of `s` from the screen's [`model::PromptConfig`]
//! ([`crate::Screen::set_prompt_config`]: the preset and the parts the user
//! picked over it, [`design`]),
//! the prompt's state, the values Tern's segments computed for the pane
//! ([`model::Values`], [`crate::Screen::set_prompt_values`]) and the
//! screen's directory (OSC 7). Values computed for another directory don't
//! draw what depends on it; the directory then comes from OSC 7 and the
//! shell's `HOME`. [`PromptStyle::Imported`] draws the shell's own bar
//! (`p`, `u`) instead, or no bar when the prompt had none. A new
//! configuration draws every such bar again, the past ones in the scrollback
//! too (rows keep what their bar was drawn from); new values and directories
//! reach the current bar while its prompt is up. The prompt the terminal
//! draws over a row's first columns fits into the columns the shell printed
//! there (up to `OSC 133;B`), padded or clipped, whatever style draws it.
//!
//! A malformed message is ignored. The shell's prompt is `OSC 133;A`, as
//! many blank columns as the bar's prefix takes, `OSC 133;B`; the blank line
//! some prompts start with is the bar's spacing ([`PromptBar::spaced`]),
//! which the terminal draws too.
//!
//! # Rows
//!
//! A bar belongs to the row below it (the prompt's first row), which keeps
//! its own text. It moves with that row into the scrollback and through
//! reflow and snapshots; a row that is blanked or replaced (scrolled in,
//! `ED 2`/`ED 3`, `RIS`) loses it. Only the main screen has bars: an `s` on
//! the alternate screen, which a killed program left on, returns to the main
//! one.
//!
//! The current bar is *live* ([`BarState::Live`]) from its prompt's start
//! until the next prompt starts with a new bar, through the command it ran:
//! Enter changes nothing. The screen remembers it apart from its row, so a
//! prompt start without a new bar (a redraw: zle's reset-prompt, Ctrl+L, a
//! resize) moves it to (or keeps it on) the cursor's row even after a clear
//! blanked the row it was on. A new bar supersedes it: it turns *past*
//! ([`BarState::Past`]), which the terminal may draw compact, or, for an
//! `ephemeral` one (powerlevel10k's transient prompt), *collapsed*
//! ([`BarState::Collapsed`]): only its prefix stays, without a gap. `RIS`
//! forgets it.
//!
//! # Payload
//!
//! ```json
//! {"v":1,"ephemeral":true,"newline":true,
//!  "styled":{"prefix":"\u001b[38;5;242m╭─","left":["…"],"gap":"─","right":["…"],
//!            "suffix":"─╮","end":"─╯","indent":1,"input":"╰─\u001b[38;5;76m❯\u001b[0m "}}
//! ```
//!
//! A bar the shell sends (`p`, `u`) comes in one of three forms, each with a
//! prefix and spacing:
//!
//! - **Native** (`left`/`right`): segments as semantic data, drawn in the
//!   terminal's own look. `k` is the segment's kind (powerlevel10k's element
//!   name: `dir`, `vcs`, `status`, `command_execution_time`, `background_jobs`,
//!   `context`, `time`, `virtualenv`, `node_version`, …; the terminal picks the
//!   icon from it), `tone` its semantic color ([`Tone`]), `t` its text as spans
//!   whose `s` names semantic styles, space-separated: `path` (a directory part
//!   the terminal may shorten), `anchor` (the part it keeps), `lock` (not
//!   writable; drawn as an icon, text ignored), `branch`, `tag`, `commit`,
//!   `ahead`, `behind`, `stash`, `action`, `conflicted`, `staged`, `modified`,
//!   `untracked` (git counts: the terminal adds the glyphs), `num`, `muted`,
//!   `strong`, `error`. `left` segments sit at the left edge, `right` ones at
//!   the right edge, both in reading order. No prefix, no spacing.
//! - **Styled** (`styled`): the prompt theme's own rendition, resolved by the
//!   shell (zsh drawing the user's powerlevel10k configuration, style
//!   `imported`): `prefix` (the frame's `╭─`), `left` (one entry per segment,
//!   each with the separator that precedes it), `gap` (the filler repeated
//!   between the sides, e.g. `─`; absent for spaces), `right` (one entry per
//!   segment, with separators), `suffix` (`─╮`), `input` (the prefix: the whole
//!   start of the input line powerlevel10k draws, frame corner `╰─`, prompt
//!   character, its segments and the space after them), `end` (the frame's
//!   `─╯`, which the terminal draws at the right of the prompt's row while that
//!   row leaves room for it, as zsh draws a right prompt) and `indent` (how
//!   many columns the right side and `end` stop short of the edge, zsh's
//!   `ZLE_RPROMPT_INDENT`; default 0). Each text carries SGR color sequences,
//!   as zsh expands `%F{76}`. The terminal lays them out on one row, dropping
//!   whole `right` entries from the start when the row is too narrow.
//!   `transient` (optional, on ephemeral bars) is what the row shows once the
//!   bar collapses, in place of `input` (p10k's transient prompt; drawn
//!   left-aligned in `input`'s columns, clipped to them). `newline` (beside
//!   `styled`, default false) spaces the bar. Tern draws a design whose fill is
//!   text ([`design::Fill::Text`]) in this form.
//! - **Shaped** (`shaped`): colored blocks whose backgrounds, caps and dividers
//!   the terminal draws as shapes ([`ShapedBar`]): `prefix`, `suffix`, `gap`,
//!   `end`, `indent`, `input`, `transient` as for `styled`, and `left`/`right`
//!   lists of blocks `{"bg":"236","text":"<SGR>", "joined":false}` (`bg` a
//!   palette index, `#rrggbb` or a p10k color name; the text's backgrounds are
//!   dropped). Tern draws a design whose fill is blocks
//!   ([`design::Fill::Blocks`]) in this form, with the design's shape
//!   ([`ShapedBar::form`]). A payload names a shape (`"shape":"fade"`, a
//!   [`PromptShape::name`]) or its sides' edges ([`Edges`]):
//!   `"edges":{"start":"round","divider":"round","end":"round"}`, `start` and
//!   `end` each `flat`, `round`, `arrow`, `slant` or `fade` ([`Cap`]),
//!   `divider` `flat`, `arrow`, `round` or `slant` ([`Divider`]); an edge it
//!   leaves out, or names unknown, and a payload naming neither, are
//!   [`PromptShape::Rounded`]'s.
//!
//! `ephemeral` (default false) collapses the bar to its prefix (or its
//! transient prompt) when a new one supersedes it (powerlevel10k's transient
//! prompt). Unknown fields are ignored.

pub mod design;
mod facts;
mod looks;
pub mod model;
mod presets;
mod redact;
mod shape;

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use stencil_color::Rgb8;

use self::model::{PromptConfig, ShellState, Values};
pub(crate) use self::redact::public_state;
pub use self::{
	redact::EnvFilter,
	shape::{Cap, Divider, Edges, Form, PromptShape},
};
use crate::cell::Color;

/// The APC prefix of every message (after `ESC _`).
pub(crate) const PREFIX: &[u8] = b"npp;";

/// Which prompt a shell with native prompts draws; the terminal passes it to
/// the shell integration when it spawns a shell
/// ([`crate::ShellIntegration::NativePrompt`]).
///
/// Every style but [`Self::Imported`] is a built-in preset, a bundle of
/// design parts modeled on a widely used prompt theme ([`Self::parts`]),
/// that replaces whatever prompt the shell has and needs nothing installed:
/// zsh, bash, fish, nushell and PowerShell send their state (`s`, see the
/// module docs), Tern computes the rest and draws the design.
/// [`Self::Imported`] takes over only a zsh running powerlevel10k and draws the
/// user's own configuration (a `styled` bar); other shells keep their own
/// prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PromptStyle {
	/// The user's powerlevel10k configuration, drawn as p10k would.
	#[default]
	Imported,
	/// Tern's own look: chips tinted from the terminal's theme.
	Tern,
	/// powerlevel10k's wizard style "lean".
	Lean,
	/// powerlevel10k's wizard style "classic".
	Classic,
	/// powerlevel10k's wizard style "rainbow".
	Rainbow,
	/// sindresorhus/pure.
	Pure,
	/// Starship's default prompt.
	Starship,
	/// spaceship-prompt.
	Spaceship,
	/// oh-my-zsh's default theme, robbyrussell.
	Robbyrussell,
	/// oh-my-zsh's agnoster.
	Agnoster,
	/// Starship's Catppuccin Powerline preset (Latte on a light background,
	/// Mocha on a dark one).
	Catppuccin,
	/// Starship's Gruvbox Rainbow preset.
	Gruvbox,
	/// Starship's Pastel Powerline preset.
	Pastel,
	/// Starship's Tokyo Night preset.
	Tokyonight,
}

impl PromptStyle {
	/// Every style, in the order a picker lists them.
	pub const ALL: [Self; 14] = [
		Self::Imported,
		Self::Tern,
		Self::Lean,
		Self::Classic,
		Self::Rainbow,
		Self::Pure,
		Self::Starship,
		Self::Spaceship,
		Self::Robbyrussell,
		Self::Agnoster,
		Self::Catppuccin,
		Self::Gruvbox,
		Self::Pastel,
		Self::Tokyonight,
	];

	/// The style's name: the shell integration's `native-prompt=` flag value
	/// and how [`model::PromptConfig`] serializes it.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Imported => "imported",
			Self::Tern => "tern",
			Self::Lean => "lean",
			Self::Classic => "classic",
			Self::Rainbow => "rainbow",
			Self::Pure => "pure",
			Self::Starship => "starship",
			Self::Spaceship => "spaceship",
			Self::Robbyrussell => "robbyrussell",
			Self::Agnoster => "agnoster",
			Self::Catppuccin => "catppuccin",
			Self::Gruvbox => "gruvbox",
			Self::Pastel => "pastel",
			Self::Tokyonight => "tokyonight",
		}
	}

	/// The style named `name` ([`Self::name`]).
	pub fn parse(name: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|style| style.name() == name)
	}
}

impl serde::Serialize for PromptStyle {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(self.name())
	}
}

impl<'de> serde::Deserialize<'de> for PromptStyle {
	/// A style by [`PromptStyle::name`]; an unknown name is `tern`.
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let name = String::deserialize(deserializer)?;
		Ok(Self::parse(&name).unwrap_or(Self::Tern))
	}
}

/// The nerd-font glyph p10k's icon table has for icon `name` (`AWS_ICON`),
/// with p10k's default padding trimmed; a name starting with U+0001 is the
/// glyph itself. `None` for an unknown name.
#[must_use]
pub fn icon_glyph(name: &str) -> Option<String> {
	if let Some(glyph) = name.strip_prefix('\x01') {
		return Some(glyph.to_owned());
	}
	looks::icon(name).map(|icon| icon.trim_end().to_owned())
}

/// A parsed message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Message {
	/// `p`: the next prompt's bar.
	Prompt(Arc<PromptBar>),
	/// `u`: the current bar now shows this.
	Update(Arc<PromptBar>),
	/// `s`: the next prompt's shell state; Tern draws its bar.
	State(ShellState),
	/// `m`: the current prompt's shell state changed.
	StateUpdate(ShellState),
}

impl Message {
	/// Parses an APC body after [`PREFIX`]; `None` when malformed.
	pub(crate) fn parse(data: &[u8]) -> Option<Self> {
		let _span = tracing::trace_span!("prompt_bar", bytes = data.len()).entered();
		let (verb, json) = match data {
			[verb, b';', json @ ..] => (*verb, json),
			_ => return None,
		};
		match verb {
			b's' | b'm' => {
				// A shell can't cheaply check its environment is UTF-8: a
				// stray byte costs that character, not the state.
				let state = serde_json::from_str::<ShellState>(&String::from_utf8_lossy(json))
					.inspect_err(|err| {
						tracing::debug!(kind = "prompt_bar", %err, "malformed shell state");
					})
					.ok()?;
				Some(if verb == b's' {
					Self::State(state)
				} else {
					Self::StateUpdate(state)
				})
			},
			b'p' | b'u' => {
				let bar = Arc::new(PromptBar::from_json(std::str::from_utf8(json).ok()?)?);
				Some(if verb == b'p' {
					Self::Prompt(bar)
				} else {
					Self::Update(bar)
				})
			},
			_ => None,
		}
	}
}

/// One prompt bar: what a shell prompt shows above its input line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptBar {
	/// Collapsed to its prefix, not kept as a past bar, when superseded.
	pub ephemeral: bool,
	/// The segments and how to draw them.
	pub look:      BarLook,
	/// The prompt the terminal draws at the start of the prompt's row, over
	/// the blank columns the shell prints: a frame's corner, the prompt
	/// character, a space.
	pub prefix:    StyledText,
	/// A blank row goes above the bar when something is above it
	/// (powerlevel10k's `PROMPT_ADD_NEWLINE`).
	pub spaced:    bool,
	/// What a collapsed bar's row shows in place of [`Self::prefix`]
	/// (powerlevel10k's transient prompt: the prompt character without the
	/// frame); `None` keeps the prefix.
	pub transient: Option<StyledText>,
	/// What Tern drew it from, for a bar Tern draws; `None` for one the shell
	/// sent (`p`, `u`).
	inputs:        Option<Arc<Inputs>>,
	/// The JSON it was parsed from (or, for a bar Tern draws, its inputs),
	/// which snapshots store.
	json:          Box<str>,
}

/// What Tern draws a bar from: the pane's configuration, the prompt's shell
/// state, the values Tern's segments computed and the screen's directory.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct Inputs {
	/// The preset and the user's parts.
	pub config:  PromptConfig,
	/// The prompt's shell state.
	pub state:   ShellState,
	/// The pane's values.
	pub values:  Arc<Values>,
	/// The screen's directory (OSC 7), empty when unknown.
	pub cwd:     String,
	/// The screen's background is dark (Catppuccin draws Mocha then, Latte
	/// on a light one).
	#[serde(default = "dark")]
	pub dark:    bool,
	/// The screen's resolved colors, which [`design::Palette::Tern`] tints
	/// its blocks from; `None` draws it in ANSI colors.
	#[serde(default)]
	pub term:    Option<design::TermColors>,
	/// The bar the shell drew for the prompt itself (`p`, `u`: zsh's
	/// powerlevel10k emulation), which [`PromptStyle::Imported`] shows.
	#[serde(default, deserialize_with = "shell_bar")]
	pub shell:   Option<Arc<PromptBar>>,
	/// The columns the shell printed before the prompt's input, once it did
	/// (`OSC 133;B`): the prompt drawn over them is fitted into them, padded
	/// or clipped, whatever the style draws now.
	#[serde(default)]
	pub columns: Option<u16>,
	/// The command line run at the prompt, once it started (`OSC 133;C`) and
	/// if the shell said it: nothing the bar shows.
	#[serde(default)]
	pub command: Option<Box<str>>,
}

/// [`Inputs::shell`] from the payload snapshots store.
fn shell_bar<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Arc<PromptBar>>, D::Error> {
	let json = Option::<String>::deserialize(de)?;
	Ok(json
		.and_then(|json| PromptBar::from_json(&json))
		.map(Arc::new))
}

/// [`Inputs::dark`] for bars stored before it.
const fn dark() -> bool {
	true
}

/// [`Inputs`] as snapshots store them, borrowed.
#[derive(serde::Serialize)]
struct InputsRef<'a> {
	/// [`Inputs::config`].
	config:  &'a PromptConfig,
	/// [`Inputs::state`].
	state:   &'a ShellState,
	/// [`Inputs::values`].
	values:  &'a Values,
	/// [`Inputs::cwd`].
	cwd:     &'a str,
	/// [`Inputs::dark`].
	dark:    bool,
	/// [`Inputs::term`].
	#[serde(skip_serializing_if = "Option::is_none")]
	term:    Option<design::TermColors>,
	/// [`Inputs::shell`]'s payload.
	#[serde(skip_serializing_if = "Option::is_none")]
	shell:   Option<&'a str>,
	/// [`Inputs::columns`].
	#[serde(skip_serializing_if = "Option::is_none")]
	columns: Option<u16>,
	/// [`Inputs::command`].
	#[serde(skip_serializing_if = "Option::is_none")]
	command: Option<&'a str>,
}

/// A bar as a row carries it ([`crate::Screen::prompt_bar`]).
///
/// Every [`crate::cell::Line`] holds one inline, so it stays 16 bytes: the
/// exit status is a code plus a flag rather than an `Option<i32>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowBar {
	/// What it shows.
	pub bar:   Arc<PromptBar>,
	/// Where it is in its life.
	pub state: BarState,
	/// [`Self::status`]'s code; 0 while `ended` is false.
	code:      i32,
	/// Whether the command run at its prompt finished ([`Self::status`]).
	ended:     bool,
}

impl RowBar {
	/// A bar in `state` whose command hasn't finished.
	#[must_use]
	pub const fn new(bar: Arc<PromptBar>, state: BarState) -> Self {
		Self { bar, state, code: 0, ended: false }
	}

	/// The exit status the command run at its prompt finished with (`OSC
	/// 133;D`): `None` while none ran there or it still runs.
	#[must_use]
	pub const fn status(&self) -> Option<i32> {
		if self.ended { Some(self.code) } else { None }
	}

	/// Records that the command run at its prompt finished with `status`.
	pub const fn set_status(&mut self, status: i32) {
		self.code = status;
		self.ended = true;
	}

	/// Whether it is the current prompt's bar ([`BarState::Live`]).
	#[must_use]
	pub fn live(&self) -> bool {
		self.state == BarState::Live
	}
}

/// Where a row's bar is in its life (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BarState {
	/// The current prompt's, while the prompt is up and while its command
	/// runs.
	Live,
	/// An earlier prompt's.
	Past,
	/// An earlier prompt's ephemeral bar: only its prefix shows, without a
	/// gap.
	Collapsed,
}

/// A bar's content in the look the shell chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarLook {
	/// Semantic segments, drawn in the terminal's look.
	Native {
		/// At the left edge, in reading order.
		left:  Vec<Segment>,
		/// At the right edge, in reading order.
		right: Vec<Segment>,
	},
	/// The prompt theme's own rendition.
	Styled(StyledBar),
	/// Colored blocks whose backgrounds, caps and dividers the terminal
	/// draws as shapes.
	Shaped(ShapedBar),
}

/// A [`BarLook::Shaped`] bar: colored blocks; the terminal draws their
/// backgrounds, caps and dividers in its [`Form`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShapedBar {
	/// Before the left blocks (the frame's `╭─`), possibly empty.
	pub prefix: StyledText,
	/// After the right blocks (the frame's `─╮`), possibly empty.
	pub suffix: StyledText,
	/// Repeated to fill the space between the sides; `None` fills with
	/// blanks.
	pub gap:    Option<StyledText>,
	/// The left side's blocks, in order.
	pub left:   Vec<Block>,
	/// The right side's blocks, in order.
	pub right:  Vec<Block>,
	/// Columns the right side stops short of the edge (`ZLE_RPROMPT_INDENT`).
	pub indent: u16,
	/// The frame's end on the prompt's row (`─╯`), drawn in place of the
	/// shell's right prompt like [`StyledBar::end`]; possibly empty.
	pub end:    StyledText,
	/// How its blocks are drawn: its style's shape, or the edges the shell
	/// named.
	pub form:   Form,
}

/// One segment of a [`ShapedBar`]: its background and its text (icon,
/// content and the padding p10k puts inside it), drawn in its pen. The
/// text's runs have no background of their own: the block's shape is it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
	/// The block's background.
	pub bg:     Color,
	/// Its text.
	pub text:   StyledText,
	/// p10k's `_joined`: no divider before it.
	pub joined: bool,
}

/// A segment of a [`BarLook::Native`] bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
	/// powerlevel10k's element name (`dir`, `vcs`, `status`, …).
	pub kind:  String,
	/// Its semantic color; `None` is the segment kind's default.
	pub tone:  Option<Tone>,
	/// Its text.
	pub spans: Vec<Span>,
}

/// A run of a segment's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
	/// The text.
	pub text:  String,
	/// Semantic style tokens, space-separated (`path`, `anchor`, `ahead`, …);
	/// empty for plain text.
	pub style: String,
}

impl Span {
	/// Whether the span carries style token `token`.
	pub fn is(&self, token: &str) -> bool {
		self.style.split_ascii_whitespace().any(|t| t == token)
	}
}

/// A segment's semantic color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
	/// Plain.
	Neutral,
	/// The theme's accent.
	Accent,
	/// Informational.
	Info,
	/// Good (a clean checkout).
	Success,
	/// Needs a look (uncommitted changes).
	Warning,
	/// Failed (a non-zero status).
	Error,
	/// Still loading.
	Pending,
	/// Unimportant.
	Muted,
}

impl Tone {
	/// The tone named `name`, as the payload and CSS spell it.
	pub fn parse(name: &str) -> Option<Self> {
		Some(match name {
			"neutral" => Self::Neutral,
			"accent" => Self::Accent,
			"info" => Self::Info,
			"success" => Self::Success,
			"warning" => Self::Warning,
			"error" => Self::Error,
			"pending" => Self::Pending,
			"muted" => Self::Muted,
			_ => return None,
		})
	}

	/// The tone's name, as the payload and CSS spell it.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Neutral => "neutral",
			Self::Accent => "accent",
			Self::Info => "info",
			Self::Success => "success",
			Self::Warning => "warning",
			Self::Error => "error",
			Self::Pending => "pending",
			Self::Muted => "muted",
		}
	}
}

/// A [`BarLook::Styled`] bar: the theme's line, already styled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledBar {
	/// Before the left segments (the frame's `╭─`).
	pub prefix: StyledText,
	/// The left segments, each with the separator before it.
	pub left:   Vec<StyledText>,
	/// Repeated to fill the space between the sides; `None` fills with
	/// blanks.
	pub gap:    Option<StyledText>,
	/// The right segments, each with the separator before it.
	pub right:  Vec<StyledText>,
	/// After the right segments (the frame's `─╮`).
	pub suffix: StyledText,
	/// The frame's end on the prompt's row (`─╯`), drawn by the terminal in
	/// place of the shell's right prompt.
	pub end:    StyledText,
	/// Columns the right side and [`Self::end`] stop short of the row's end.
	pub indent: u16,
}

/// Text with colors and attributes, parsed from SGR sequences.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledText(pub Vec<StyledRun>);

impl StyledText {
	/// Parses `text` with its SGR sequences (`ESC [ … m`); other escape
	/// sequences are dropped.
	pub fn parse(text: &str) -> Self {
		let mut runs: Vec<StyledRun> = Vec::new();
		let mut pen = StyledRun::default();
		let mut chars = text.chars().peekable();
		while let Some(ch) = chars.next() {
			if ch == '\x1b' {
				match chars.next() {
					Some('[') => {},
					// An OSC (a hyperlink): skip to its BEL or ST.
					Some(']') => {
						while let Some(c) = chars.next() {
							if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
								break;
							}
						}
						continue;
					},
					_ => continue,
				}
				let mut params = String::new();
				let mut end = None;
				for c in chars.by_ref() {
					if ('\x40'..='\x7e').contains(&c) {
						end = Some(c);
						break;
					}
					params.push(c);
				}
				if end == Some('m') {
					pen.apply_sgr(&params);
				}
				continue;
			}
			if ch.is_control() {
				continue;
			}
			match runs.last_mut() {
				Some(last) if last.same_style(&pen) => last.text.push(ch),
				_ => {
					let mut run = pen.clone();
					run.text.push(ch);
					runs.push(run);
				},
			}
		}
		Self(runs)
	}

	/// The text without its styling.
	pub fn plain(&self) -> String {
		self.0.iter().map(|run| run.text.as_str()).collect()
	}

	/// Whether there is no text.
	pub fn is_empty(&self) -> bool {
		self.0.iter().all(|run| run.text.is_empty())
	}

	/// The text in exactly `columns` columns: blanks pad it, or what doesn't
	/// fit is cut (a wide character that would straddle the edge goes too,
	/// a blank in its place).
	#[must_use]
	pub fn fit(mut self, columns: u16) -> Self {
		let mut left = usize::from(columns);
		let mut cut = None;
		'runs: for (at, run) in self.0.iter_mut().enumerate() {
			for (byte, ch) in run.text.char_indices() {
				let width = usize::from(crate::width::char_width(ch));
				if width > left {
					run.text.truncate(byte);
					cut = Some(at);
					break 'runs;
				}
				left -= width;
			}
		}
		if let Some(at) = cut {
			self.0.truncate(at + 1);
		}
		if left > 0 {
			self
				.0
				.push(StyledRun { text: " ".repeat(left), ..StyledRun::default() });
		}
		self
	}
}

/// A run of [`StyledText`] in one style.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledRun {
	/// The text.
	pub text:      String,
	/// Foreground.
	pub fg:        Color,
	/// Background.
	pub bg:        Color,
	/// SGR 1.
	pub bold:      bool,
	/// SGR 3.
	pub italic:    bool,
	/// SGR 4.
	pub underline: bool,
}

impl StyledRun {
	/// Whether `other` draws the same way.
	fn same_style(&self, other: &Self) -> bool {
		(self.fg, self.bg, self.bold, self.italic, self.underline)
			== (other.fg, other.bg, other.bold, other.italic, other.underline)
	}

	/// Applies one SGR parameter string (`38;5;76`, `1`, `0`, …).
	fn apply_sgr(&mut self, params: &str) {
		let mut codes = params
			.split([';', ':'])
			.map(|p| p.parse::<u16>().unwrap_or(0));
		let mut any = false;
		while let Some(code) = codes.next() {
			any = true;
			match code {
				0 => {
					let text = std::mem::take(&mut self.text);
					*self = Self { text, ..Self::default() };
				},
				1 => self.bold = true,
				3 => self.italic = true,
				4 => self.underline = true,
				22 => self.bold = false,
				23 => self.italic = false,
				24 => self.underline = false,
				30..=37 => self.fg = Color::Indexed((code - 30) as u8),
				90..=97 => self.fg = Color::Indexed((code - 90 + 8) as u8),
				40..=47 => self.bg = Color::Indexed((code - 40) as u8),
				100..=107 => self.bg = Color::Indexed((code - 100 + 8) as u8),
				39 => self.fg = Color::Default,
				49 => self.bg = Color::Default,
				38 | 48 => {
					let color = match codes.next() {
						Some(5) => codes.next().map(|i| Color::Indexed(i.min(255) as u8)),
						Some(2) => {
							let mut c = || codes.next().map_or_default(|v| v.min(255) as u8);
							Some(Color::Rgb(Rgb8::new(c(), c(), c())))
						},
						_ => None,
					};
					if let Some(color) = color {
						if code == 38 {
							self.fg = color;
						} else {
							self.bg = color;
						}
					}
				},
				_ => {},
			}
		}
		if !any {
			let text = std::mem::take(&mut self.text);
			*self = Self { text, ..Self::default() };
		}
	}
}

impl PromptBar {
	/// Parses a payload; `None` when it is not a JSON object.
	pub fn from_json(json: &str) -> Option<Self> {
		let value: Value = serde_json::from_str(json)
			.inspect_err(|_| {
				tracing::debug!(kind = "prompt_bar", bytes = json.len(), "malformed prompt bar");
			})
			.ok()?;
		let object = value.as_object()?;
		let ephemeral = object
			.get("ephemeral")
			.and_then(Value::as_bool)
			.unwrap_or(false);
		let (look, prefix, spaced, transient) =
			if let Some(shaped) = object.get("shaped").and_then(Value::as_object) {
				let input = shaped
					.get("input")
					.and_then(Value::as_str)
					.unwrap_or_default();
				let spaced = object
					.get("newline")
					.and_then(Value::as_bool)
					.unwrap_or(false);
				let transient = shaped
					.get("transient")
					.and_then(Value::as_str)
					.map(StyledText::parse);
				(
					BarLook::Shaped(ShapedBar::from_object(shaped)),
					StyledText::parse(input),
					spaced,
					transient,
				)
			} else if let Some(styled) = object.get("styled").and_then(Value::as_object) {
				let input = styled
					.get("input")
					.and_then(Value::as_str)
					.unwrap_or_default();
				let spaced = object
					.get("newline")
					.and_then(Value::as_bool)
					.unwrap_or(false);
				let transient = styled
					.get("transient")
					.and_then(Value::as_str)
					.map(StyledText::parse);
				(
					BarLook::Styled(StyledBar::from_object(styled)),
					StyledText::parse(input),
					spaced,
					transient,
				)
			} else {
				(BarLook::native(object), StyledText::default(), false, None)
			};
		Some(Self { ephemeral, look, prefix, spaced, transient, inputs: None, json: json.into() })
	}

	/// A bar from its [`Self::json`]: a payload, or the inputs of a bar Tern
	/// drew (drawn again from them). `None` when malformed.
	pub(crate) fn restore(json: &str) -> Option<Self> {
		#[derive(Deserialize)]
		struct Stored {
			/// The inputs of a bar Tern drew.
			tern: Inputs,
		}
		match serde_json::from_str::<Stored>(json) {
			Ok(stored) => Some(Self::tern(Arc::new(stored.tern))),
			Err(_) => Self::from_json(json),
		}
	}

	/// The bar Tern draws from `inputs`: in a preset's style, Tern's
	/// rendition of the prompt's state; in [`PromptStyle::Imported`], the
	/// shell's own bar ([`Inputs::shell`]), or none ([`Self::shows`]). The
	/// prompt drawn over the row's first columns is fitted into the columns
	/// the shell printed ([`Inputs::columns`]).
	pub(crate) fn tern(inputs: Arc<Inputs>) -> Self {
		let mut bar = if inputs.config.style == PromptStyle::Imported {
			inputs.shell.as_deref().map_or_else(
				|| Self {
					ephemeral: false,
					look:      BarLook::Native { left: Vec::new(), right: Vec::new() },
					prefix:    StyledText::default(),
					spaced:    false,
					transient: None,
					inputs:    None,
					json:      Box::default(),
				},
				Self::clone,
			)
		} else {
			let drawn = looks::render(
				&inputs.config,
				&inputs.state,
				&inputs.values,
				&inputs.cwd,
				inputs.dark,
				inputs.term.as_ref(),
			);
			Self {
				// Superseded, it collapses to the transient prompt unless the
				// user keeps past bars.
				ephemeral: inputs.config.parts.collapse,
				look:      drawn.look,
				prefix:    drawn.prefix,
				spaced:    drawn.spaced,
				transient: Some(drawn.transient),
				inputs:    None,
				json:      Box::default(),
			}
		};
		if let Some(columns) = inputs.columns {
			bar.prefix = bar.prefix.fit(columns);
			bar.transient = bar.transient.map(|text| text.fit(columns));
		}
		let stored = InputsRef {
			config:  &inputs.config,
			state:   &inputs.state,
			values:  &inputs.values,
			cwd:     &inputs.cwd,
			dark:    inputs.dark,
			term:    inputs.term,
			shell:   inputs.shell.as_deref().map(Self::json),
			columns: inputs.columns,
			command: inputs.command.as_deref(),
		};
		bar.json = serde_json::json!({ "v": 1, "tern": stored })
			.to_string()
			.into();
		bar.inputs = Some(inputs);
		bar
	}

	/// Whether the bar draws anything: a prompt in
	/// [`PromptStyle::Imported`] without a bar of the shell's own has none
	/// ([`crate::Screen::prompt_bar`] skips it), though the row keeps its
	/// state for another style.
	#[must_use]
	pub fn shows(&self) -> bool {
		self.inputs.as_ref().is_none_or(|inputs| {
			inputs.config.style != PromptStyle::Imported || inputs.shell.is_some()
		})
	}

	/// This bar drawn again from its inputs with the environment the shell
	/// reported ([`ShellState::env`]) cut to `HOME`: for a copy others see.
	/// `None` for a bar the shell sent, or one whose state reported nothing
	/// else.
	pub(crate) fn public(&self) -> Option<Self> {
		let inputs = self
			.inputs
			.as_ref()
			.filter(|inputs| redact::holds_more_than_home(&inputs.state.env))?;
		let mut inputs = Inputs::clone(inputs);
		redact::keep_home(&mut inputs.state.env);
		Some(Self::tern(Arc::new(inputs)))
	}

	/// What Tern drew this bar from, for a bar it drew.
	pub(crate) const fn inputs(&self) -> Option<&Arc<Inputs>> {
		self.inputs.as_ref()
	}

	/// The shell state a bar Tern drew was drawn from; `None` for a bar the
	/// shell sent.
	#[must_use]
	pub fn shell_state(&self) -> Option<&ShellState> {
		self.inputs.as_ref().map(|inputs| &inputs.state)
	}

	/// The command line run at the prompt, for a bar Tern drew whose shell
	/// reported it.
	pub(crate) fn command(&self) -> Option<&str> {
		self.inputs.as_ref()?.command.as_deref()
	}

	/// The JSON the bar was parsed from (or, for a bar Tern drew, its inputs),
	/// which snapshots store.
	pub fn json(&self) -> &str {
		&self.json
	}
}

impl PromptConfig {
	/// The bar this configuration draws for a prompt with `state`, the
	/// values Tern computed (`values`) and the screen in directory `cwd`
	/// (empty when unknown): what a pane shows, for previews.
	#[must_use]
	pub fn render(&self, state: &ShellState, values: &Values, cwd: &str) -> PromptBar {
		self.render_on(state, values, cwd, true, None)
	}

	/// [`Self::render`] on a dark background (`dark`) or a light one, every
	/// palette in its variant for it, and with the terminal's colors
	/// (`term`, [`crate::Screen::term_colors`]) the `tern` palette tints its
	/// blocks from (ANSI colors without).
	#[must_use]
	pub fn render_on(
		&self,
		state: &ShellState,
		values: &Values,
		cwd: &str,
		dark: bool,
		term: Option<design::TermColors>,
	) -> PromptBar {
		PromptBar::tern(Arc::new(Inputs {
			config: self.clone(),
			state: state.clone(),
			values: Arc::new(values.clone()),
			cwd: cwd.to_owned(),
			dark,
			term,
			shell: None,
			columns: None,
			command: None,
		}))
	}
}

impl BarLook {
	/// The native look from the payload's `left` and `right` lists.
	fn native(object: &serde_json::Map<String, Value>) -> Self {
		let segments = |key: &str| {
			object
				.get(key)
				.and_then(Value::as_array)
				.map_or_default(|items| items.iter().filter_map(Segment::from_value).collect())
		};
		Self::Native { left: segments("left"), right: segments("right") }
	}
}

impl ShapedBar {
	/// The bar from the payload's `shaped` object.
	fn from_object(shaped: &serde_json::Map<String, Value>) -> Self {
		let text = |key: &str| {
			shaped
				.get(key)
				.and_then(Value::as_str)
				.map_or_default(StyledText::parse)
		};
		let blocks = |key: &str| {
			shaped
				.get(key)
				.and_then(Value::as_array)
				.map_or_default(|items| items.iter().filter_map(Block::from_value).collect())
		};
		let gap = text("gap");
		Self {
			prefix: text("prefix"),
			suffix: text("suffix"),
			gap:    (!gap.is_empty()).then_some(gap),
			left:   blocks("left"),
			right:  blocks("right"),
			indent: shaped
				.get("indent")
				.and_then(Value::as_u64)
				.map_or_default(|n| u16::try_from(n).unwrap_or(u16::MAX)),
			end:    text("end"),
			form:   shaped
				.get("shape")
				.and_then(Value::as_str)
				.and_then(PromptShape::parse)
				.map(PromptShape::form)
				.or_else(|| shaped.get("edges").and_then(Value::as_object).map(edges))
				.unwrap_or_default(),
		}
	}
}

/// The edges a payload's `edges` object names, [`PromptShape::Rounded`]'s
/// for one it leaves out or names unknown.
fn edges(object: &serde_json::Map<String, Value>) -> Form {
	let name = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or_default();
	let rounded = Edges::default();
	Form::Strip(Edges {
		start:   Cap::parse(name("start")).unwrap_or(rounded.start),
		divider: Divider::parse(name("divider")).unwrap_or(rounded.divider),
		end:     Cap::parse(name("end")).unwrap_or(rounded.end),
	})
}

impl Block {
	/// A block from its payload object: `bg` (a palette index, `#rrggbb` or
	/// one of p10k's color names), `text` (with SGR; its backgrounds are
	/// dropped) and `joined`.
	fn from_value(value: &Value) -> Option<Self> {
		let object = value.as_object()?;
		let bg = object.get("bg").and_then(Value::as_str).unwrap_or_default();
		let text = StyledText::parse(
			object
				.get("text")
				.and_then(Value::as_str)
				.unwrap_or_default(),
		);
		Some(Self {
			bg:     looks::color(bg),
			text:   StyledText(
				text
					.0
					.into_iter()
					.map(|run| StyledRun { bg: Color::Default, ..run })
					.collect(),
			),
			joined: object
				.get("joined")
				.and_then(Value::as_bool)
				.unwrap_or(false),
		})
	}
}

impl StyledBar {
	/// The bar from the payload's `styled` object.
	fn from_object(styled: &serde_json::Map<String, Value>) -> Self {
		let text = |key: &str| {
			styled
				.get(key)
				.and_then(Value::as_str)
				.map_or_default(StyledText::parse)
		};
		let list = |key: &str| {
			styled
				.get(key)
				.and_then(Value::as_array)
				.map_or_default(|items| {
					items
						.iter()
						.filter_map(Value::as_str)
						.map(StyledText::parse)
						.collect()
				})
		};
		let gap = text("gap");
		Self {
			prefix: text("prefix"),
			left:   list("left"),
			gap:    (!gap.is_empty()).then_some(gap),
			right:  list("right"),
			suffix: text("suffix"),
			end:    text("end"),
			indent: styled
				.get("indent")
				.and_then(Value::as_u64)
				.map_or_default(|n| u16::try_from(n).unwrap_or(u16::MAX)),
		}
	}
}

impl Segment {
	/// A segment from its payload object; `None` without a kind.
	fn from_value(value: &Value) -> Option<Self> {
		let object = value.as_object()?;
		let kind = object.get("k")?.as_str()?.to_owned();
		let tone = object
			.get("tone")
			.and_then(Value::as_str)
			.and_then(Tone::parse);
		let spans = object
			.get("t")
			.and_then(Value::as_array)
			.map_or_default(|spans| {
				spans
					.iter()
					.filter_map(|span| {
						let span = span.as_object()?;
						Some(Span {
							text:  span
								.get("t")
								.and_then(Value::as_str)
								.unwrap_or_default()
								.to_owned(),
							style: span
								.get("s")
								.and_then(Value::as_str)
								.unwrap_or_default()
								.to_owned(),
						})
					})
					.collect()
			});
		Some(Self { kind, tone, spans })
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_native_bar_keeps_its_segments_in_order_and_skips_ones_without_a_kind() {
		let Some(Message::Prompt(bar)) = Message::parse(
			br#"p;{"v":1,"left":[{"k":"dir","t":[{"t":"~/w/","s":"path"},{"t":"x","s":"anchor strong"}]},{"t":[]}],"right":[{"k":"status","tone":"error","t":[{"t":"1"}]}]}"#,
		) else {
			panic!("not a bar");
		};
		let BarLook::Native { left, right } = &bar.look else {
			panic!("not native")
		};
		assert_eq!(left.len(), 1);
		assert!(left[0].spans[1].is("strong") && left[0].spans[1].is("anchor"));
		assert!(!left[0].spans[0].is("anchor"));
		assert_eq!(right[0].tone, Some(Tone::Error));
		assert!(!bar.ephemeral);
		// The explicit native form has no prefix and no spacing.
		assert!(bar.prefix.is_empty() && !bar.spaced);
	}

	#[test]
	fn a_styled_bar_parses_sgr_colors_and_an_empty_gap_means_blanks() {
		let Some(Message::Update(bar)) = Message::parse(
			"u;{\"ephemeral\":true,\"newline\":true,\"styled\":{\"prefix\":\"\\u001b[38;5;240m╭─\",\"\
			 left\":[\"\\u001b[48;5;236m\\u001b[1m dir \
			 \\u001b[0mx\"],\"gap\":\"\",\"indent\":1,\"input\":\"\\u001b[38;5;240m╰─\\u001b[38;5;\
			 76m❯\\u001b[0m \"}}"
				.as_bytes(),
		) else {
			panic!("not an update");
		};
		assert!(bar.ephemeral);
		let BarLook::Styled(styled) = &bar.look else {
			panic!("not styled")
		};
		assert_eq!(styled.prefix.0[0].fg, Color::Indexed(240));
		assert_eq!(styled.prefix.plain(), "╭─");
		let left = &styled.left[0].0;
		assert_eq!(
			(left[0].bg, left[0].bold, left[0].text.as_str()),
			(Color::Indexed(236), true, " dir ")
		);
		assert_eq!((left[1].bg, left[1].bold, left[1].text.as_str()), (Color::Default, false, "x"));
		assert_eq!(styled.gap, None);
		assert_eq!(styled.indent, 1);
		// `input` is the prefix; `newline` spaces the bar; no `transient`.
		assert_eq!(bar.prefix.plain(), "╰─❯ ");
		assert_eq!(bar.transient, None);
		assert_eq!(bar.prefix.0[1].fg, Color::Indexed(76));
		assert!(bar.spaced);
	}

	#[test]
	fn a_shaped_bar_is_drawn_in_the_shape_or_edges_it_names_and_rounded_for_the_rest() {
		let form = |named: &str| {
			let json = format!(r#"{{"shaped":{{"left":[{{"bg":"1","text":"a"}}]{named}}}}}"#);
			match PromptBar::from_json(&json).map(|bar| bar.look) {
				Some(BarLook::Shaped(bar)) => bar.form,
				other => panic!("not a shaped bar: {other:?}"),
			}
		};
		let edges = |start, divider, end| Form::Strip(Edges { start, divider, end });
		assert_eq!(
			form(r#","edges":{"start":"round","divider":"round","end":"fade"}"#),
			edges(Cap::Round, Divider::Round, Cap::Fade)
		);
		// An edge left out or unknown to this terminal is Rounded's.
		assert_eq!(
			form(r#","edges":{"divider":"slant","end":"flame"}"#),
			edges(Cap::Round, Divider::Slant, Cap::Arrow)
		);
		assert_eq!(form(r#","shape":"chips""#), Form::Chips);
		assert_eq!(form(""), PromptShape::Rounded.form());
	}

	#[test]
	fn every_style_name_parses_back() {
		for style in PromptStyle::ALL {
			assert_eq!(PromptStyle::parse(style.name()), Some(style));
		}
		assert_eq!(PromptStyle::parse("p10k"), None);
	}

	#[test]
	fn sgr_handles_bright_truecolor_and_bare_reset() {
		let text = StyledText::parse("\x1b[91ma\x1b[38;2;1;2;3;44mb\x1b[mc\x1b]8;;x\x07");
		let runs: Vec<_> = text
			.0
			.iter()
			.map(|r| (r.text.as_str(), r.fg, r.bg))
			.collect();
		assert_eq!(runs, [
			("a", Color::Indexed(9), Color::Default),
			("b", Color::Rgb(Rgb8::new(1, 2, 3)), Color::Indexed(4)),
			("c", Color::Default, Color::Default),
		]);
	}

	#[test]
	fn malformed_messages_are_ignored() {
		assert_eq!(Message::parse(b"p;not json"), None);
		assert_eq!(Message::parse(b"x;{}"), None);
		assert_eq!(Message::parse(b"p{}"), None);
		assert_eq!(Message::parse(b"p;[1]"), None);
		// `b`, the old in-prompt bar, is gone.
		assert_eq!(Message::parse(br#"b;{"v":1}"#), None);
	}
}
