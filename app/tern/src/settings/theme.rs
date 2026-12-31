//! Appearance preferences: the color scheme, the window's material and
//! density, motion, the text cursor and how program surfaces read
//! (headings, diffs, the composer).

use serde::{Deserialize, Serialize};
use stencil_kit::caret::{CaretShape, CursorStyle, Pulse, Trail};
use stencil_settings::settings;
use stencil_window::grammar::Grammar;
use tern_surface::Chat;

/// A desktop background, read on the machine showing the window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundSource {
	/// One local image, animated GIF or video.
	File(String),
	/// A slideshow of the images, GIFs and videos directly inside this folder.
	Folder(String),
}

impl BackgroundSource {
	pub(crate) fn path(&self) -> &str {
		match self {
			Self::File(path) | Self::Folder(path) => path,
		}
	}
}

/// The desktop terminal background (Settings › Appearance › Background).
#[settings]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundSettings {
	/// A local image, GIF or video as `{"file": "..."}`, or a slideshow of
	/// them as `{"folder": "..."}`. GIFs and videos loop silently. Null turns it off.
	pub source:    Option<BackgroundSource>,
	/// Background opacity in percent, independent of the text and window opacity.
	pub opacity:   u8 = 20,
	/// Seconds between slides in a folder.
	pub interval:  u32 = 15,
	/// Show each file once in random order instead of by file name.
	pub shuffle:   bool = true,
	/// Fade between slides instead of switching instantly.
	pub crossfade: bool = true,
	/// Crossfade duration in milliseconds, limited during playback to half the slide interval.
	pub fade_ms:   u32 = 1400,
}

/// Window-wide color corrections, independent of the selected light and dark
/// themes.
#[settings]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorAdjustments {
	/// Black and white level offset, −100 to 100.
	pub brightness: i16,
	/// Lift or lower midtone luminance without moving black or white, −100 to
	/// 100.
	pub luminance:  i16,
	/// Separation of light and dark tones, −100 to 100.
	pub contrast:   i16,
	/// Display gamma in hundredths, 50 to 150; 100 is neutral.
	pub gamma:      i16 = 100,
	/// Color intensity, −100 (grayscale) to 100.
	pub saturation: i16,
	/// Color intensity weighted toward muted colors, −100 to 100.
	pub vibrance:   i16,
	/// White balance, −100 (cool) to 100 (warm).
	pub warmth:     i16,
}

/// One slider, shared by Settings, the palette and settings file validation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Adjustment {
	Brightness,
	Luminance,
	Contrast,
	Gamma,
	Saturation,
	Vibrance,
	Warmth,
}

impl Adjustment {
	pub const ALL: [Self; 7] = [
		Self::Brightness,
		Self::Luminance,
		Self::Contrast,
		Self::Gamma,
		Self::Saturation,
		Self::Vibrance,
		Self::Warmth,
	];

	pub const fn bounds(self) -> (i16, i16) {
		match self {
			Self::Gamma => (50, 150),
			_ => (-100, 100),
		}
	}

	pub const fn field(self, colors: &mut ColorAdjustments) -> &mut i16 {
		match self {
			Self::Brightness => &mut colors.brightness,
			Self::Luminance => &mut colors.luminance,
			Self::Contrast => &mut colors.contrast,
			Self::Gamma => &mut colors.gamma,
			Self::Saturation => &mut colors.saturation,
			Self::Vibrance => &mut colors.vibrance,
			Self::Warmth => &mut colors.warmth,
		}
	}
}

/// The text cursor and where it applies (Settings › Appearance › Cursor).
///
/// Terminal panes, program composers (omp's) and file-block editors.
/// Elsewhere carets stay plain. Its defaults keep every place's own caret.
#[settings]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CursorSettings {
	/// Its shape; `None` keeps each place's own (terminals a block, editors
	/// a bar), which programs always change: shells' integration asks for
	/// a bar at the prompt (DECSCUSR), Vim's modes switch the composer's.
	pub shape:        Option<CaretShape>,
	/// Programs may switch a picked [`Self::shape`] too (back to it once
	/// they let go); off, the default, it always shows.
	pub programs:     bool,
	/// It blinks (in terminals, as programs ask); off, it holds steady.
	pub blink:        bool = true,
	/// The blink fades out and back in instead of switching.
	pub smooth_blink: bool,
	/// How long it glides to a new place (ms,
	/// 0–[`MAX_CURSOR_GLIDE`](super::MAX_CURSOR_GLIDE)); 0 jumps there.
	pub glide:        u16,
	/// What it leaves behind when it jumps (after Neovide's effects), where
	/// it has focus.
	pub trail:        Trail = Trail::Off,
	/// What a change of its shape sets off (block ↔ bar, as Vim switches
	/// modes; only programs change it, so with [`Self::shape`] unset or
	/// [`Self::programs`] on), where it has focus.
	pub pulse:        Pulse = Pulse::Off,
	/// The settings apply in terminal panes.
	pub terminals:    bool = true,
	/// They apply in program composers (omp's) in terminal panes.
	pub composer:     bool = true,
	/// They apply in file blocks' editors, code and Markdown.
	pub editors:      bool = true,
}

impl CursorSettings {
	/// The style carets take where these settings apply (`on`), else the
	/// place's plain caret.
	pub const fn style(&self, on: bool) -> CursorStyle {
		if !on {
			return CursorStyle::PLAIN;
		}
		CursorStyle {
			shape:        self.shape,
			programs:     self.programs,
			blink:        self.blink,
			smooth_blink: self.smooth_blink,
			glide_ms:     self.glide,
			trail:        self.trail,
			pulse:        self.pulse,
		}
	}
}

/// How hard terminals ripple (Settings › Appearance › Ripples). A bell
/// always flashes its pane's edge; whether it also ripples is the
/// strongest step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ripples {
	/// Nothing ripples.
	Off,
	/// Files dropped onto a terminal ripple it gently.
	#[default]
	Subtle,
	/// Dropped files ripple it fully, and a bell ripples it out of its
	/// cursor.
	Full,
}

/// The window's color scheme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemePref {
	/// Follow the operating system: the default.
	#[default]
	System,
	/// Always light.
	Light,
	/// Always dark.
	Dark,
}

impl ThemePref {
	/// Label for menus and the palette.
	pub const fn label(self) -> &'static str {
		match self {
			Self::System => "System",
			Self::Light => "Light",
			Self::Dark => "Dark",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::System => stencil_i18n::tr!("core.settings_theme_pref_label.system"),
			Self::Light => stencil_i18n::tr!("core.settings_theme_pref_label.light"),
			Self::Dark => stencil_i18n::tr!("core.settings_theme_pref_label.dark"),
		}
	}
}

/// What the window's surfaces are made of (Change interface style).
/// Automation names it by its word (`style glass|clear|solid`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum Material {
	/// Liquid Glass: translucent page and panel over the window's
	/// vibrancy.
	#[op("glass")]
	Glass,
	/// Clear glass: the same translucent page and panel over the desktop
	/// blurred by [`Settings::blur`](super::Settings::blur) alone, without
	/// the vibrancy's own tint: the default.
	#[default]
	#[op("clear")]
	Clear,
	/// Solid system colors: opaque kit surfaces in an opaque window.
	#[op("solid")]
	Solid,
}

impl Material {
	/// Every material, in the picker's order.
	pub const ALL: [Self; 3] = [Self::Glass, Self::Clear, Self::Solid];

	/// Label for the picker.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Glass => "Liquid Glass",
			Self::Clear => "Clear",
			Self::Solid => "Solid",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Glass => stencil_i18n::tr!("core.settings_material.liquid_glass"),
			Self::Clear => stencil_i18n::tr!("core.settings_material.clear"),
			Self::Solid => stencil_i18n::tr!("core.settings_material.solid"),
		}
	}
}

/// How panes sit in the window (Change interface style). Automation names it
/// by its word (`style compact|islands`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum Density {
	/// Panes flush against each other, hairline dividers.
	#[default]
	#[op("compact")]
	Compact,
	/// Every pane a padded card with a gutter, comfortable.
	#[op("islands")]
	Islands,
}

impl Density {
	/// Both, in the picker's order.
	pub const ALL: [Self; 2] = [Self::Islands, Self::Compact];

	/// Label for the picker.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Compact => "Compact",
			Self::Islands => "Islands",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Compact => stencil_i18n::tr!("core.settings_density.compact"),
			Self::Islands => stencil_i18n::tr!("core.settings_density.islands"),
		}
	}
}

/// How Markdown headings read on program surfaces (omp's answers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Headings {
	/// Body size, told apart as omp's terminal render does: bold in the
	/// heading color, a dim `###` marker on deeper levels.
	Annotated,
	/// Scaled by level.
	Sized,
}

impl Headings {
	/// Label for the palette.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Annotated => "Annotated",
			Self::Sized => "Sized",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Annotated => stencil_i18n::tr!("core.settings_headings.annotated"),
			Self::Sized => stencil_i18n::tr!("core.settings_headings.sized"),
		}
	}

	/// The style `chat` reads with until the user picks one: sized in Reader's
	/// prose, annotated in Spine's and Console's terminal-like rows.
	pub const fn of(chat: Chat) -> Self {
		match chat {
			Chat::Reader => Self::Sized,
			Chat::Spine | Chat::Console => Self::Annotated,
		}
	}
}

/// Whose colors a chat's Markdown headings, inline code and list bullets take
/// on program surfaces (omp's answers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkdownColors {
	/// The text color: omp theme hues stay for code syntax, diff signs and
	/// status tones.
	Plain,
	/// The theme's `mdHeading`, `mdCode` and `mdListBullet`.
	Theme,
}

impl MarkdownColors {
	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Plain => stencil_i18n::tr!("core.settings_markdown_colors.plain"),
			Self::Theme => stencil_i18n::tr!("core.settings_markdown_colors.theme"),
		}
	}

	/// The colors `chat` reads with until the user picks: plain in Reader's
	/// and Spine's prose, the theme's in Console's terminal-like rows.
	pub const fn of(chat: Chat) -> Self {
		match chat {
			Chat::Reader | Chat::Spine => Self::Plain,
			Chat::Console => Self::Theme,
		}
	}
}

/// How edits (diffs) lay out on program surfaces, unless the program asks
/// for one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLayout {
	/// One column, removed lines above added ones.
	#[default]
	Inline,
	/// Old and new side by side when the pane is wide enough.
	Split,
}

impl DiffLayout {
	/// Label for the palette.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Inline => "Inline",
			Self::Split => "Split",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Inline => stencil_i18n::tr!("core.settings_diff_layout.inline"),
			Self::Split => stencil_i18n::tr!("core.settings_diff_layout.split"),
		}
	}

	/// The other one (the palette's toggle).
	pub const fn next(self) -> Self {
		match self {
			Self::Inline => Self::Split,
			Self::Split => Self::Inline,
		}
	}
}

/// How omp's composer shows what is typed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComposerText {
	/// Every character as typed.
	#[default]
	Plain,
	/// Markdown as it will read, as Notion shows it: bold, code, links,
	/// headings, lists and quotes styled, their syntax hidden until the
	/// caret reaches it.
	Markdown,
}

impl ComposerText {
	/// Label for the palette and Settings.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Plain => "Plain text",
			Self::Markdown => "Markdown",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Plain => stencil_i18n::tr!("core.settings_composer_text.plain_text"),
			Self::Markdown => stencil_i18n::tr!("core.settings_composer_text.markdown"),
		}
	}

	/// The other one (the palette's toggle).
	pub const fn next(self) -> Self {
		match self {
			Self::Plain => Self::Markdown,
			Self::Markdown => Self::Plain,
		}
	}
}

/// The app icon shown in the Dock, taskbar, app switcher, and mobile Home
/// Screen (Settings › Appearance › App icon).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
#[serde(rename_all = "kebab-case")]
pub enum AppIconStyle {
	/// Minimal dark three-color icon: black surface, cyan wings, pink bar
	/// (default).
	#[default]
	#[op("stencil-minimal")]
	StencilMinimal,
	/// Minimal dark monochrome icon.
	#[op("obsidian")]
	Obsidian,
	/// Minimal light monochrome icon.
	#[op("paper")]
	Paper,
	/// Dithered indigo-to-aurora horizon icon.
	#[op("aurora-indigo")]
	AuroraIndigo,
	/// Dithered burgundy-to-magenta horizon icon.
	#[op("nebula-crimson")]
	NebulaCrimson,
	/// Dithered amber-to-gold horizon icon.
	#[op("solar-ember")]
	SolarEmber,
	/// Dithered pine-to-seafoam horizon icon.
	#[op("emerald-borealis")]
	EmeraldBorealis,
	/// Dithered violet-to-lavender horizon icon.
	#[op("ultraviolet-eclipse")]
	UltravioletEclipse,
	/// Dithered monochrome carbon horizon icon.
	#[op("monochrome-carbon")]
	MonochromeCarbon,
	/// Light dithered glacier-blue horizon icon.
	#[op("glacier-paper")]
	GlacierPaper,
	/// Anodized dark titanium icon tuned for iOS Dark / Tinted home screens.
	#[op("liquid-glass")]
	LiquidGlass,
}

impl AppIconStyle {
	/// Every icon variant in the picker's order.
	pub const ALL: [Self; 11] = [
		Self::StencilMinimal,
		Self::Obsidian,
		Self::Paper,
		Self::AuroraIndigo,
		Self::NebulaCrimson,
		Self::SolarEmber,
		Self::EmeraldBorealis,
		Self::UltravioletEclipse,
		Self::MonochromeCarbon,
		Self::GlacierPaper,
		Self::LiquidGlass,
	];

	/// Stable kebab-case identifier (matches serde and asset filenames).
	pub const fn slug(self) -> &'static str {
		match self {
			Self::StencilMinimal => "stencil-minimal",
			Self::Obsidian => "obsidian",
			Self::Paper => "paper",
			Self::AuroraIndigo => "aurora-indigo",
			Self::NebulaCrimson => "nebula-crimson",
			Self::SolarEmber => "solar-ember",
			Self::EmeraldBorealis => "emerald-borealis",
			Self::UltravioletEclipse => "ultraviolet-eclipse",
			Self::MonochromeCarbon => "monochrome-carbon",
			Self::GlacierPaper => "glacier-paper",
			Self::LiquidGlass => "liquid-glass",
		}
	}

	/// Display name in the picker.
	pub const fn label(self) -> &'static str {
		match self {
			Self::StencilMinimal => "Stencil Minimal",
			Self::Obsidian => "Obsidian",
			Self::Paper => "Paper",
			Self::AuroraIndigo => "Aurora Indigo",
			Self::NebulaCrimson => "Nebula Crimson",
			Self::SolarEmber => "Solar Ember",
			Self::EmeraldBorealis => "Emerald Borealis",
			Self::UltravioletEclipse => "Ultraviolet Eclipse",
			Self::MonochromeCarbon => "Monochrome Carbon",
			Self::GlacierPaper => "Glacier Paper",
			Self::LiquidGlass => "Liquid Glass",
		}
	}

	/// Resolves an iOS `UIApplication.alternateIconName` (`None`: primary
	/// bundled icon) back to its [`AppIconStyle`].
	pub fn from_alternate_name(name: Option<&str>) -> Self {
		match name {
			None => Self::default(),
			Some(name) => Self::ALL
				.into_iter()
				.find(|style| style.alternate_name() == Some(name))
				.unwrap_or_default(),
		}
	}

	/// Alternate icon name registered in iOS `CFBundleAlternateIcons` and
	/// Android `<activity-alias>` (`None` for the primary bundled icon).
	pub const fn alternate_name(self) -> Option<&'static str> {
		match self {
			Self::StencilMinimal => None,
			Self::Obsidian => Some("AppIconObsidian"),
			Self::Paper => Some("AppIconPaper"),
			Self::AuroraIndigo => Some("AppIconAuroraIndigo"),
			Self::NebulaCrimson => Some("AppIconNebulaCrimson"),
			Self::SolarEmber => Some("AppIconSolarEmber"),
			Self::EmeraldBorealis => Some("AppIconEmeraldBorealis"),
			Self::UltravioletEclipse => Some("AppIconUltravioletEclipse"),
			Self::MonochromeCarbon => Some("AppIconMonochromeCarbon"),
			Self::GlacierPaper => Some("AppIconGlacierPaper"),
			Self::LiquidGlass => Some("AppIconLiquidGlass"),
		}
	}
}

/// Whether Tern's motion is reduced: animations and transitions jump to
/// their end, the fire and the running pulses hold still, and programs are
/// told to drop their own motion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReduceMotion {
	/// As the system's Reduce Motion setting says.
	#[default]
	System,
	/// Always reduced.
	On,
	/// Never reduced, whatever the system says.
	Off,
}

impl ReduceMotion {
	/// Whether motion is reduced while the system's setting is `system`.
	pub const fn applies(self, system: bool) -> bool {
		match self {
			Self::System => system,
			Self::On => true,
			Self::Off => false,
		}
	}
}
