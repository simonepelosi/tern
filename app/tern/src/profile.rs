//! Tern's baked-in profile: the owner's terminal setup, compiled in as Tern's
//! defaults.
//!
//! | Profile | Tern |
//! |---|---|
//! | `font-family = "SF Mono"`, `font-size = 13` | [`FONT_FAMILY`] after the Font setting ([`font_family`]), [`crate::settings::DEFAULT_FONT`] |
//! | `font-family-bold`, `font-family-italic`, `font-family-bold-italic` (unset) | the Bold, Italic and Bold italic font settings ([`FontStyle`]), empty by default |
//! | `font-feature = +calt, +liga` | on by default in the text stack |
//! | `window-padding-x/y = 10` | the Padding setting ([`crate::settings::Settings::padding_x`], [`crate::settings::Settings::padding_y`]), [`crate::settings::DEFAULT_PADDING`] by default |
//! | `adjust-cell-height = 0`, `adjust-cell-width = 0` | [`GRID`] rows as tall as the face's own line height (its ascent, descent and line gap, SF Mono's ≈ 1.19 em) and cells as wide as its advance, adjusted by the Line height and Cell width settings ([`crate::settings::Settings::adjust_cell_height`], [`crate::settings::Settings::adjust_cell_width`], `0` by default) |
//! | `bold-color = bright` | [`GRID`] `bold_is_bright` |
//! | `command = /bin/zsh` | [`shell`]: the user's own login shell (zsh for the owner), run as a login shell |
//! | `scrollback-limit = 500000000` | [`SCROLLBACK_LINES`], the `scrollback_lines` setting's default |
//! | `cursor-style = block`, `cursor-style-blink = true` | the grid's default cursor |
//! | `unfocused-split-opacity = 0.8` | the Dim unfocused panes setting ([`crate::settings::Settings::unfocused_dim`]), [`crate::settings::DEFAULT_DIM`] (20 %) by default: the `.tn-veil` over unfocused panes (`stage.css`) |
//! | `background-opacity = 0.6`, `background-blur = 64` | the glass window (`themes.css`, `Material::Hud`); the Opacity and Blur settings ([`crate::settings::DEFAULT_OPACITY`], [`crate::settings::DEFAULT_BLUR`] (56), the default Clear material) |
//! | `background`, `foreground`, `cursor-color`, `cursor-text`, `palette = 0…15` | the omp theme's ([`crate::themes`]) |
//! | `window-inherit-working-directory = true` | new tabs and splits start in the focused pane's directory |
//! | `quit-after-last-window-closed = false`, `confirm-close-surface = false` | closing the last tab leaves the empty state; no close confirmations |
//!
//! Keys are not baked in: the defaults follow each platform (`view::keymap`).
//! `macos-option-as-alt` is [`crate::settings::Settings::option_as_alt`],
//! `keybind`s are `keybinds`, and Linux-style `ctrl+shift` keys over a
//! Ctrl/⌘ swap (Karabiner) are [`crate::settings::Settings::swap_ctrl_cmd`].

use std::{
	path::PathBuf,
	sync::{Arc, LazyLock},
};

use stencil_kit::{
	caret::CursorStyle,
	cell::CellAdjust,
	font::{families, quoted_families},
};
use stencil_math::Vec2;
use stencil_os::user::Env;
use stencil_term::{Config, Lenses, TermProgram, Theme, URL_PREFIXES};
use stencil_termview::{BidiMode, Keyboard, Options, Pointer, RightClick, Scrollbar};
use stencil_ui::text::{Family, FontSystem, LineHeight, TextStyle};
use stencil_window::grammar::Grammar;

use crate::{
	settings::{DEFAULT_PADDING, Settings},
	themes::Variant,
};

/// The shell every pane runs by default, started with its [`login_args`]:
/// the user's login shell ([`stencil_login::env::shell`], resolved once).
#[cfg(unix)]
pub fn shell() -> &'static str {
	stencil_login::env::shell()
}

/// The shell every pane runs by default, started with its [`login_args`]:
/// PowerShell 7 when `pwsh.exe` is on the `PATH` panes start with (the
/// user's, [`stencil_login::env::pane`], else this process's; looked up
/// once), else Windows PowerShell, which every Windows machine has.
#[cfg(windows)]
pub fn shell() -> &'static str {
	use std::sync::LazyLock;

	static SHELL: LazyLock<&str> = LazyLock::new(|| {
		let pane = stencil_login::env::pane("", &[]);
		let path = pane
			.as_deref()
			.and_then(|env| {
				env.iter()
					.find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
			})
			.map_or_else(|| std::env::var_os("PATH").unwrap_or_default(), |(_, path)| path.into());
		if stencil_os::path::which("pwsh.exe", &path, None).is_some() {
			"pwsh.exe"
		} else {
			"powershell.exe"
		}
	});
	*SHELL
}

/// The shell every pane runs by default in the web client: an empty
/// program, which the daemon resolves to its user's login shell.
#[cfg(not(any(unix, windows)))]
pub const fn shell() -> &'static str {
	""
}

/// `program`'s name as shells are told apart.
///
/// Its file name without the directory, `.exe` or the `-` that marks a
/// login shell, in lowercase, as
/// Windows matches file names (`/bin/zsh`, `-zsh` and
/// `C:\Program Files\Git\bin\ZSH.EXE` are all `zsh`).
pub fn shell_name(program: &str) -> String {
	let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
	let stem = match name
		.len()
		.checked_sub(4)
		.and_then(|at| name.split_at_checked(at))
	{
		Some((stem, ext)) if ext.eq_ignore_ascii_case(".exe") => stem,
		_ => name,
	};
	stem.trim_start_matches('-').to_ascii_lowercase()
}

/// The arguments that start shell `program` as an interactive login shell.
///
/// By its [`shell_name`]: `-l` in the shells that take it, `-NoLogo` in
/// PowerShell on Windows (no banner: it has no login mode there; its profile
/// scripts run, as in any terminal), nothing in any other (cmd, wsl,
/// elvish…), which may refuse a flag it doesn't know.
/// Nothing for an empty program, which the daemon resolves and gives its own.
pub fn login_args(program: &str) -> Vec<String> {
	let args: &[&str] = match shell_name(program).as_str() {
		"pwsh" if cfg!(unix) => &["-l"],
		"pwsh" | "powershell" => &["-NoLogo"],
		"sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "yash" | "fish" | "nu"
		| "xonsh" | "csh" | "tcsh" => &["-l"],
		_ => &[],
	};
	args.iter().map(|a| (*a).to_owned()).collect()
}

/// The flag before the command string shell `program` runs instead of a
/// prompt (an agent block's command): cmd's `/c`, wsl.exe's `--` (it
/// refuses `-c` and exits with -1), every other shell's `-c`.
pub fn command_flag(program: &str) -> &'static str {
	match shell_name(program).as_str() {
		"cmd" => "/c",
		"wsl" => "--",
		_ => "-c",
	}
}

/// The arguments after its [`login_args`] that make shell `program` run
/// `command` instead of a prompt: its [`command_flag`], then the command.
///
/// wsl.exe runs what follows its `--` through the distribution's shell
/// (`--shell-type login`: a login shell, as everywhere else) exactly as it
/// reads on wsl.exe's own command line, quotes and all. The command goes as
/// its words, which reach it unquoted: as one argument, `codex --yolo` would
/// arrive quoted, a single word naming no program. A `"` in it reaches the
/// shell escaped (single quotes pass as typed).
pub fn command_args(program: &str, command: &str) -> Vec<String> {
	let flag = command_flag(program);
	if shell_name(program) == "wsl" {
		["--shell-type", "login", flag]
			.into_iter()
			.chain(command.split_whitespace())
			.map(str::to_owned)
			.collect()
	} else {
		vec![flag.to_owned(), command.to_owned()]
	}
}

/// The built-in grid faces, most preferred first: the grid's faces while
/// the Font setting is empty, and the fallback after the families it names
/// ([`font_family`]).
pub const FONT_FAMILY: &str = "\"SF Mono\", \"Ioskeley Mono Term\", monospace";

/// The grid's CSS family list (`--tv-font`).
///
/// The families `typed` names
/// (the Font setting, [`crate::settings::Settings::font_family`]) quoted,
/// then the built-in [`FONT_FAMILY`], so a face that isn't installed falls
/// back to the default one.
pub fn font_family(typed: &str) -> String {
	font_list(typed, FONT_FAMILY)
}

/// The kit's built-in interface face (`--sans`, `stencil-kit`'s
/// `theme.css`): the UI Font setting's fallback.
pub const SANS_FAMILY: &str = "\"Geist\", -apple-system, \"SF Pro Text\", system-ui, sans-serif";

/// The kit's built-in monospace face (`--mono`, `theme.css`): the Code font
/// setting's fallback.
pub const MONO_FAMILY: &str =
	"\"Ioskeley Mono Term\", ui-monospace, \"SF Mono\", SFMono-Regular, Menlo, monospace";

/// The families `typed` names quoted (generics bare), then `built_in`.
pub fn font_list(typed: &str, built_in: &str) -> String {
	let mut css = quoted_families(typed);
	if !css.is_empty() {
		css.push_str(", ");
	}
	css.push_str(built_in);
	css
}

/// The CSS family list that the font settings of `s` name.
///
/// The families every font setting of `s` names, as one CSS family list in
/// the order they apply: the Font setting's styles (regular, bold, italic,
/// bold italic), then the Code and UI fonts; empty when none names any. The
/// faces `tern web serve` hands a tab for what its own fonts lack come from
/// these first.
pub fn configured_families(s: &Settings) -> String {
	let typed = FontStyle::ALL
		.map(|style| style.typed(s))
		.into_iter()
		.chain([s.code_font.as_str(), s.ui_font.as_str()]);
	let mut css = String::new();
	for list in typed {
		let quoted = quoted_families(list);
		if quoted.is_empty() {
			continue;
		}
		if !css.is_empty() {
			css.push_str(", ");
		}
		css.push_str(&quoted);
	}
	css
}

/// The families of `list` (a CSS family list, or names separated by
/// commas) as a text style's, each generic as its keyword, installed or
/// not (the cascade passes over the missing).
pub fn text_families(list: &str) -> Vec<Family> {
	families(list)
		.map(|(name, generic)| Family::Named(generic.unwrap_or(name).to_owned()))
		.collect()
}

/// A grid text style with a font setting of its own: the Font setting's
/// regular text, or bold, italic or bold italic text with its own families.
///
/// Its word (`Display`, `FromStr`) names it in automation (`font-family bold
/// "…"`, the state's `faces`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum FontStyle {
	/// Plain text: the Font setting ([`Settings::font_family`]).
	#[op("regular")]
	Regular,
	/// Bold text ([`Settings::font_family_bold`]).
	#[op("bold")]
	Bold,
	/// Italic text ([`Settings::font_family_italic`]).
	#[op("italic")]
	Italic,
	/// Bold italic text ([`Settings::font_family_bold_italic`]).
	#[op("bold-italic")]
	BoldItalic,
}

impl FontStyle {
	/// Every style, regular first.
	pub const ALL: [Self; 4] = [Self::Regular, Self::Bold, Self::Italic, Self::BoldItalic];

	/// The custom property the grid reads the style's families from:
	/// `--tv-font`, or `stencil_termview`'s `--tv-font-bold`,
	/// `--tv-font-italic` and `--tv-font-bold-italic`.
	pub const fn var(self) -> &'static str {
		match self {
			Self::Regular => "--tv-font",
			Self::Bold => "--tv-font-bold",
			Self::Italic => "--tv-font-italic",
			Self::BoldItalic => "--tv-font-bold-italic",
		}
	}

	/// Its setting: the families as typed.
	pub fn typed(self, s: &Settings) -> &str {
		match self {
			Self::Regular => &s.font_family,
			Self::Bold => &s.font_family_bold,
			Self::Italic => &s.font_family_italic,
			Self::BoldItalic => &s.font_family_bold_italic,
		}
	}

	/// Its setting, to change.
	pub const fn typed_mut(self, s: &mut Settings) -> &mut String {
		match self {
			Self::Regular => &mut s.font_family,
			Self::Bold => &mut s.font_family_bold,
			Self::Italic => &mut s.font_family_italic,
			Self::BoldItalic => &mut s.font_family_bold_italic,
		}
	}

	/// Whether its text draws in it: a style turned off draws as regular
	/// text. Regular text always does.
	pub const fn drawn(self, s: &Settings) -> bool {
		match self {
			Self::Regular => true,
			Self::Bold => s.font_style_bold,
			Self::Italic => s.font_style_italic,
			Self::BoldItalic => s.font_style_bold_italic,
		}
	}

	/// [`Self::drawn`]'s setting, to change; `None` for regular text, which
	/// has none.
	pub const fn drawn_mut(self, s: &mut Settings) -> Option<&mut bool> {
		match self {
			Self::Regular => None,
			Self::Bold => Some(&mut s.font_style_bold),
			Self::Italic => Some(&mut s.font_style_italic),
			Self::BoldItalic => Some(&mut s.font_style_bold_italic),
		}
	}

	/// The CSS weight and italic its faces are matched at, over the
	/// regular weight 400 (the grid draws bold 300 heavier, at least 700).
	const fn matched(self) -> (f32, bool) {
		match self {
			Self::Regular => (400.0, false),
			Self::Bold => (700.0, false),
			Self::Italic => (400.0, true),
			Self::BoldItalic => (700.0, true),
		}
	}
}

/// What the grid's families resolve to among the fonts there are, each
/// named as its family and its style unless that is regular
/// (`JetBrainsMono Nerd Font Mono Light`, `SF Mono`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Face {
	/// The face the Font setting's names resolve to (a family, or a face
	/// name such as `JetBrainsMono Nerd Font Mono Light`); `None` when none
	/// is installed (or the setting is empty).
	pub chosen:   Option<String>,
	/// The face the built-in [`FONT_FAMILY`] resolves to: the grid's face
	/// without `chosen`.
	pub fallback: Option<String>,
}

impl Face {
	/// Resolves `typed` (the Font setting) and the built-in faces in
	/// `fonts`, as the grid's text resolves its family list.
	pub fn resolve(fonts: &mut FontSystem, typed: &str) -> Self {
		let _span = tracing::debug_span!("grid_font_resolve").entered();
		let style = FontStyle::Regular;
		Self { chosen: resolve(fonts, typed, style), fallback: resolve(fonts, FONT_FAMILY, style) }
	}

	/// Resolves `typed`, the families of `style`'s own setting, in `fonts`
	/// at that style's weight and slant; without one installed the style
	/// draws in the grid's families, `grid` (the Font setting, then the
	/// built-in faces), matched the same way: a Light Font's bold text in
	/// its family's Bold.
	pub fn styled(fonts: &mut FontSystem, style: FontStyle, typed: &str, grid: &str) -> Self {
		let _span = tracing::debug_span!("grid_font_resolve", style = %style).entered();
		let fallback = resolve(fonts, &font_family(grid), style);
		Self { chosen: resolve(fonts, typed, style), fallback }
	}

	/// The face the grid draws in.
	pub fn used(&self) -> Option<&str> {
		self.chosen.as_deref().or(self.fallback.as_deref())
	}
}

/// The face the first family (or face name) `list` names that is installed
/// resolves to in `fonts`, matched in `style`; `None` when none is.
fn resolve(fonts: &mut FontSystem, list: &str, style: FontStyle) -> Option<String> {
	let families = text_families(list);
	if families.is_empty() {
		return None;
	}
	let (weight, italic) = style.matched();
	fonts.resolved_face(&TextStyle { families, weight, italic, ..TextStyle::default() })
}

/// Grid drawing and key options.
pub const GRID: Options = Options {
	padding:        Vec2::splat(DEFAULT_PADDING as f32),
	line_height:    LineHeight::Normal,
	cell_width:     CellAdjust::NONE,
	cell_height:    CellAdjust::NONE,
	bold_is_bright: true,
	option_as_alt:  None,
	keyboard:       Keyboard::HOST,
	ime:            true,
	smooth_scroll:  true,
	cursor:         CursorStyle::PLAIN,
	composer:       CursorStyle::PLAIN,
	autocorrect:    true,
	pointer:        Pointer::Text,
	scrollbar:      Scrollbar::Auto,
	right_click:    RightClick::Paste,
	bidi:           BidiMode::Auto,
	command_blocks: false,
};

/// Scrollback kept per pane by default, the `scrollback_lines` setting's
/// default (a 500 MB budget is in bytes; this is its order of
/// magnitude in lines of a wide window).
pub const SCROLLBACK_LINES: usize = 200_000;

/// Lines past which a finished command's output folds by default, the
/// `fold_output_lines` setting's default: only output no one reads line by
/// line, so a long build log or listing stays whole.
pub const FOLD_OUTPUT_LINES: u32 = 100_000;

/// The terminal colors programs see (OSC 4/10/11/12 queries, color-scheme
/// reports) for a theme variant: its 16 ANSI colors over the xterm cube,
/// its foreground, background and cursor.
pub fn theme(variant: &Variant) -> Theme {
	let mut theme = Theme {
		background: variant.background,
		foreground: variant.foreground,
		cursor: Some(variant.cursor),
		cursor_text: Some(variant.cursor_text),
		..Theme::default()
	};
	theme.palette[..variant.ansi.len()].copy_from_slice(&variant.ansi);
	theme
}

/// Most bytes of surface images [`blob_cache`] keeps; the least recently
/// shown go first when the daemon starts.
pub const BLOB_CACHE_BYTES: u64 = 1 << 30;

/// Where panes keep the images programs send their surfaces (Tern's cache
/// folder, `blobs/`).
///
/// A window restarted over its daemon, or a pane
/// restored after a crash, shows them again; `None` without a cache folder.
pub fn blob_cache() -> Option<PathBuf> {
	static DIR: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
		// Unit tests' panes keep their images out of the user's cache.
		if cfg!(test) {
			return Some(std::env::temp_dir().join("tern-test-blobs"));
		}
		Env::current()
			.cache_dir("Tern")
			.map(|dir| dir.join("blobs"))
	});
	DIR.clone()
}

/// Pane environment variable naming the [`blob_cache`] folder of the
/// pane's machine (empty without one).
///
/// A program may write a surface image there itself, named by its sha256
/// in lowercase hex (through a `<id>.tmp<pid>` file it renames), and ask
/// for it with a TSP `blobs` query instead of sending it inline.
pub const BLOB_DIR_ENV: &str = "TERN_BLOB_DIR";

/// [`BLOB_DIR_ENV`] for a pane whose program runs on this machine.
///
/// The [`blob_cache`] folder, created on first use, or empty when there is
/// none or it cannot be made, so a value inherited from another Tern does
/// not leak in.
pub fn blob_dir_var() -> (String, String) {
	static DIR: LazyLock<Option<String>> = LazyLock::new(|| {
		let dir = blob_cache()?;
		if let Err(error) = std::fs::create_dir_all(&dir) {
			tracing::warn!(path = %dir.display(), error = %error, "cannot create the blob cache");
			return None;
		}
		Some(dir.to_string_lossy().into_owned())
	});
	(String::from(BLOB_DIR_ENV), DIR.clone().unwrap_or_default())
}

/// [`config`] for a pane's screen in the daemon: it also records the
/// images it takes in, which the daemon relays to its windows
/// (`daemon::wire::Reply::Blob`) instead of the TSP messages carrying them.
pub fn daemon_config(theme: Theme, scrollback_lines: usize, lenses: Arc<dyn Lenses>) -> Config {
	Config { relay_blobs: true, ..config(theme, scrollback_lines, lenses) }
}

/// A pane's screen settings with the colors `theme`.
///
/// Keeps `scrollback_lines` lines of scrollback and reads commands with
/// `lenses` (built-in lenses plus the claims of the pane's host's plugins:
/// every replica of a pane must use the same rules).
///
/// Programs learn they
/// run in Tern (`TERM_PROGRAM`, the surface `hello`), surfaces are
/// modeled (the "Native program surfaces" setting turns the answer off at
/// runtime through [`stencil_term::SurfaceEnv`]) and their images kept in
/// [`blob_cache`]. A shell command's long output keeps to a share of the
/// scrollback and folds once it finishes
/// ([`stencil_term::Config::fold_long_output`], past the length the
/// "Fold output longer than" setting gives [`stencil_term::SurfaceEnv`]),
/// so a `seq 1 10000000` no longer pushes everything before it out.
/// `tern://` links in output open as web links do.
pub fn config(theme: Theme, scrollback_lines: usize, lenses: Arc<dyn Lenses>) -> Config {
	Config {
		scrollback_lines,
		theme,
		surfaces: true,
		blob_cache: blob_cache(),
		lenses: Some(lenses),
		fold_long_output: true,
		url_prefixes: URL_PREFIXES
			.into_iter()
			.chain(["tern"])
			.map(str::to_owned)
			.collect(),
		term_program: Some(TermProgram {
			name:    String::from("tern"),
			version: String::from(crate::VERSION),
		}),
		..Config::default()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::themes;

	#[test]
	fn programs_see_the_theme_over_the_xterm_cube() {
		let themes = themes::Themes::builtin();
		let variant = themes
			.get(themes.chosen(true, None))
			.expect("default")
			.variant;
		let seen = theme(&variant);
		assert_eq!((seen.background, seen.foreground), (variant.background, variant.foreground));
		assert_eq!(seen.palette[..16], variant.ansi);
		// Beyond the 16 base colors the xterm cube is untouched.
		assert_eq!(seen.palette[200], Theme::default().palette[200]);
	}

	#[test]
	fn the_typed_families_come_quoted_before_the_built_in_ones() {
		let css = |typed: &str| font_family(typed);
		assert_eq!(css(""), FONT_FAMILY);
		assert_eq!(css(" , "), FONT_FAMILY);
		assert_eq!(css("  Fira Code Nerd Font "), format!("\"Fira Code Nerd Font\", {FONT_FAMILY}"));
		// A typed list, quoted or not, keeps its order; bare generics stay
		// keywords, quoted ones are names.
		assert_eq!(
			css("'JetBrains Mono', \"Fira Code\",Iosevka, Monospace, \"serif\""),
			format!(
				"\"JetBrains Mono\", \"Fira Code\", \"Iosevka\", monospace, \"serif\", {FONT_FAMILY}"
			)
		);
		// What would end the CSS string goes.
		assert_eq!(css("Fira\"Code\\"), format!("\"FiraCode\", {FONT_FAMILY}"));
		// A bold or italic font's families alone: the grid falls back to
		// its own after them.
		assert_eq!(quoted_families(" , "), "");
		assert_eq!(quoted_families("Iosevka Bold, ui-monospace"), "\"Iosevka Bold\", ui-monospace");
	}

	#[test]
	fn a_shell_starts_with_only_the_flags_it_takes() {
		// The Shell setting naming another shell on Windows: no PowerShell
		// flags, which bash, nu or cmd would refuse.
		for shell in [
			"C:\\Program Files\\Git\\bin\\bash.exe",
			"C:\\Program Files\\Git\\bin\\BASH.EXE",
			"nu.exe",
			"/bin/zsh",
			"-fish",
			"/usr/local/bin/xonsh",
			"C:\\Users\\me\\.local\\bin\\xonsh.exe",
		] {
			assert_eq!(login_args(shell), ["-l"], "{shell}");
		}
		// WSL, cmd and shells Tern knows no flag for get none, however named.
		for shell in [
			"wsl",
			"wsl.exe",
			"WSL.EXE",
			"Wsl.Exe",
			"C:\\Windows\\System32\\wsl.exe",
			"C:/Windows/System32/wsl.exe",
			"C:\\Windows\\system32\\cmd.exe",
			"CMD",
			"elvish",
			"powershell_ise.exe",
			"pwsh-preview",
			"",
		] {
			assert!(login_args(shell).is_empty(), "{shell}");
		}
		for shell in [
			"powershell",
			"powershell.exe",
			"PowerShell.EXE",
			"C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
		] {
			assert_eq!(login_args(shell), ["-NoLogo"], "{shell}");
		}
		// PowerShell 7 is a login shell where it has one.
		for shell in ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "PWSH.EXE", "/usr/bin/pwsh"] {
			assert_eq!(login_args(shell), [if cfg!(unix) { "-l" } else { "-NoLogo" }], "{shell}");
		}
		for shell in ["C:\\Windows\\system32\\cmd.exe", "CMD.EXE"] {
			assert_eq!(command_flag(shell), "/c", "{shell}");
		}
		for shell in ["pwsh.exe", "xonsh", "/bin/bash"] {
			assert_eq!(command_flag(shell), "-c", "{shell}");
		}
	}

	#[test]
	fn an_agent_command_reaches_the_shell_as_it_takes_one() {
		assert_eq!(command_args("/bin/zsh", "codex --yolo"), ["-c", "codex --yolo"]);
		assert_eq!(command_args("CMD.EXE", "claude"), ["/c", "claude"]);
		// wsl.exe refuses `-c` (exit -1) and hands what follows `--` to the
		// distribution's shell unquoted: the command goes as its words.
		for shell in ["wsl", "WSL.exe", "C:\\Windows\\System32\\wsl.exe"] {
			assert_eq!(
				command_args(shell, " codex  --yolo "),
				["--shell-type", "login", "--", "codex", "--yolo"],
				"{shell}"
			);
		}
	}
}
