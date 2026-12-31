//! Layout preferences: the window's layout, when panes wear headers,
//! where the tab list sits, how a program's settings page opens and how an
//! empty omp chat opens.

use std::sync::LazyLock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use stencil_window::grammar::Grammar;
use tern_surface::Intro;

/// The pane cards' spacing, px at the interface's zoom
/// ([`super::Settings::gaps`]; `styles/layouts.css` scales it by the zoom).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gaps {
	/// Between two cards.
	pub pane: u8,
	/// Between a card and the window's side or foot.
	pub edge: u8,
}

/// How much chrome frames the terminals, switched at runtime (palette, ⌃⌘L).
///
/// Every layout is terminal-first (the window is the terminal, a
/// tab bar above it, the dock's at its foot) and shows the same tabs and
/// panes. A layout name a settings file no longer knows loads as the
/// default. Automation names it by its word (`Display`, `FromStr`:
/// `layout rail`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Grammar)]
pub enum Layout {
	/// Arc: two-line tabs down the left edge on the glass, no top bar.
	#[op("rail")]
	Rail,
	/// Zen: the terminal fills the window; a glass pill holds the tabs and
	/// fades while you type.
	#[op("float")]
	Float,
	/// Tiling: every pane its own card on the glass: the default.
	#[default]
	#[op("tiles")]
	Tiles,
	/// Studio: tabs as pills inside a 38px titlebar, every pane
	/// headed (title, split buttons), the whole window one tinted surface.
	#[op("studio")]
	Studio,
	/// Dock: the terminals fill the window; one ink capsule at its foot
	/// holds the session, the tabs and a command field, and the palette
	/// rises from where it stands.
	#[op("dock")]
	Dock,
}

impl Layout {
	/// Every layout, in the order ⌃⌘L cycles them.
	pub const ALL: [Self; 5] = [Self::Rail, Self::Float, Self::Tiles, Self::Studio, Self::Dock];

	/// The next layout ⌃⌘L switches to.
	pub fn next(self) -> Self {
		let i = Self::ALL.iter().position(|&l| l == self).unwrap_or(0);
		Self::ALL[(i + 1) % Self::ALL.len()]
	}

	/// Whether its tab bar shows each tab's Deck icon: Rail and Studio do,
	/// Float and Tiles name tabs in text alone (`layouts.css`).
	pub const fn tab_icons(self) -> bool {
		matches!(self, Self::Rail | Self::Studio)
	}

	/// Label for the palette.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Rail => "Rail",
			Self::Float => "Float",
			Self::Tiles => "Tiles",
			Self::Studio => "Studio",
			Self::Dock => "Dock",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Rail => stencil_i18n::tr!("core.settings_layout.rail"),
			Self::Float => stencil_i18n::tr!("core.settings_layout.float"),
			Self::Tiles => stencil_i18n::tr!("core.settings_layout.tiles"),
			Self::Studio => stencil_i18n::tr!("core.settings_layout.studio"),
			Self::Dock => stencil_i18n::tr!("core.settings_layout.dock"),
		}
	}
}

impl<'de> Deserialize<'de> for Layout {
	/// The variant's name; a name Tern no longer has (an earlier release's
	/// `Classic`, `Edge` or `Strip`) loads the default rather than failing
	/// the whole settings file.
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		let name = String::deserialize(d)?;
		Ok(Self::ALL
			.into_iter()
			.find(|l| l.label() == name)
			.unwrap_or_default())
	}
}

/// When a pane wears its header (its title and split, float, zoom and
/// close buttons), the same in every layout (`html.tn-heads-*`).
///
/// The header also names the pane's directory and branch — unless the
/// widget bar holds the Directory widget
/// ([`Settings::widgets`](super::Settings::widgets)), which is then their one
/// home; nothing is said twice. So with the title: the open tab of a split
/// whose panes wear headers keeps its icons and drops its title (the
/// strip's `TabRow::headed`), and a lone pane's header drops its title
/// for its tab's. Automation names it by its word
/// (`pane-headers never|split|always`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum PaneHeaders {
	/// Never, the default: the tab names what runs, the veil marks the
	/// unfocused pane, and a split pane is dragged by its grip.
	#[default]
	#[op("never")]
	Never,
	/// Once a tab is split.
	#[op("split")]
	Split,
	/// On every pane, lone ones too.
	#[op("always")]
	Always,
}

impl PaneHeaders {
	/// Every choice, in the picker's order.
	pub const ALL: [Self; 3] = [Self::Never, Self::Split, Self::Always];

	/// Label for the picker and the palette.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Never => "Never",
			Self::Split => "When split",
			Self::Always => "Always",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Never => stencil_i18n::tr!("core.settings_pane_headers_label.never"),
			Self::Split => stencil_i18n::tr!("core.settings_pane_headers_label.when_split"),
			Self::Always => stencil_i18n::tr!("core.settings_pane_headers_label.always"),
		}
	}

	/// Whether a pane shows its header, `multi` when its tab is split.
	pub const fn shows(self, multi: bool) -> bool {
		match self {
			Self::Never => false,
			Self::Split => multi,
			Self::Always => true,
		}
	}

	/// The `html` class the sheets read.
	pub const fn class(self) -> &'static str {
		match self {
			Self::Never => "tn-heads-never",
			Self::Split => "tn-heads-split",
			Self::Always => "tn-heads-always",
		}
	}
}

/// Which tabs show a parked pane's card in the pile
/// (`crate::session::Session::piled`). Parked panes themselves (⌃⇧↑) are the
/// session's either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PileScope {
	/// Every tab of its session, the default.
	#[default]
	EveryTab,
	/// The tab it was parked out of; every tab once that one is gone.
	OwnTab,
}

impl PileScope {
	/// Every choice, in the picker's order.
	pub const ALL: [Self; 2] = [Self::EveryTab, Self::OwnTab];

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::EveryTab => stencil_i18n::tr!("core.settings_pile_scope_label.every_tab"),
			Self::OwnTab => stencil_i18n::tr!("core.settings_pile_scope_label.own_tab"),
		}
	}
}

/// Where the tab list sits, switched at runtime (⇧⌘S). Each layout reads
/// it its own way (`view::vtabs` has the rule). Automation names it by its
/// word (`tabs horizontal|vertical`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum TabOrientation {
	/// Along the top: the layout's own tab bar.
	#[default]
	#[op("horizontal")]
	Horizontal,
	/// Down the left edge: every session's tabs grouped, with a filter.
	#[op("vertical")]
	Vertical,
}

impl TabOrientation {
	/// The other orientation.
	pub const fn toggled(self) -> Self {
		match self {
			Self::Horizontal => Self::Vertical,
			Self::Vertical => Self::Horizontal,
		}
	}
}

/// What the side tabs are grouped by, under each host. A view over the tabs:
/// it changes neither their sessions, their order nor their numbers.
/// Automation names it by its word (`tabs group status`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum TabGrouping {
	/// Their session.
	#[default]
	#[op("session")]
	Session,
	/// The repository their directory is a checkout of, by its git remote.
	#[op("remote")]
	Remote,
	/// The directory they work in.
	#[op("directory")]
	Directory,
	/// What their programs report doing.
	#[op("status")]
	Status,
}

impl TabGrouping {
	/// Every choice, in the menu's and Settings' order.
	pub const ALL: [Self; 4] = [Self::Session, Self::Remote, Self::Directory, Self::Status];

	/// Its word (`Display`), for the state automation reads.
	pub const fn key(self) -> &'static str {
		match self {
			Self::Session => "session",
			Self::Remote => "remote",
			Self::Directory => "directory",
			Self::Status => "status",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Session => stencil_i18n::tr!("core.tab_grouping.session"),
			Self::Remote => stencil_i18n::tr!("core.tab_grouping.git_remote"),
			Self::Directory => stencil_i18n::tr!("core.tab_grouping.directory"),
			Self::Status => stencil_i18n::tr!("core.tab_grouping.status"),
		}
	}
}

/// What the tabs of each side tab group are sorted by. A view, as
/// [`TabGrouping`] is. Automation names it by its word (`tabs sort name`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
pub enum TabSorting {
	/// The order the user gives them.
	#[default]
	#[op("manual")]
	Manual,
	/// What their programs report doing, most urgent first.
	#[op("status")]
	Status,
	/// Their titles.
	#[op("name")]
	Name,
}

impl TabSorting {
	/// Every choice, in the menu's and Settings' order.
	pub const ALL: [Self; 3] = [Self::Manual, Self::Status, Self::Name];

	/// Its word (`Display`), for the state automation reads.
	pub const fn key(self) -> &'static str {
		match self {
			Self::Manual => "manual",
			Self::Status => "status",
			Self::Name => "name",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Manual => stencil_i18n::tr!("core.tab_sorting.manual"),
			Self::Status => stencil_i18n::tr!("core.tab_grouping.status"),
			Self::Name => stencil_i18n::tr!("core.tab_sorting.name"),
		}
	}
}

/// How a program's settings page (omp's `/settings`) opens over its chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProgramSettings {
	/// A window centered over the pane on a dim backdrop, as Tern's own
	/// Settings: the chat stays whole under it.
	#[default]
	Window,
	/// A sheet docked at the pane's right edge,
	/// [`Settings::prefs_width`](super::Settings::prefs_width) wide, the chat
	/// narrowed beside it.
	Sheet,
}

impl ProgramSettings {
	/// Every choice, in Settings' order.
	pub const ALL: [Self; 2] = [Self::Window, Self::Sheet];

	/// Label for Settings.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Window => "Window",
			Self::Sheet => "Beside the chat",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Window => stencil_i18n::tr!("core.settings_program_settings_label.window"),
			Self::Sheet => stencil_i18n::tr!("core.settings_program_settings_label.beside_the_chat"),
		}
	}
}

/// How an empty omp chat opens ([`Intro`]): a burst over the pane in one
/// medium as omp's welcome arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WelcomeIntro {
	/// One of the others, picked for each chat and never the one the chat
	/// before drew.
	#[default]
	Random,
	/// A ring of ASCII glyphs.
	Shockwave,
	/// A printhead printing braille.
	DotMatrix,
}

impl WelcomeIntro {
	/// Every choice, in Settings' order.
	pub const ALL: [Self; 3] = [Self::Random, Self::Shockwave, Self::DotMatrix];

	/// Label for Settings.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Random => "Random",
			Self::Shockwave => "Shockwave",
			Self::DotMatrix => "Dot-matrix",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Random => stencil_i18n::tr!("core.settings_welcome_intro_label.random"),
			Self::Shockwave => stencil_i18n::tr!("core.settings_welcome_intro_label.shockwave"),
			Self::DotMatrix => stencil_i18n::tr!("core.settings_welcome_intro_label.dot_matrix"),
		}
	}

	/// The intro every chat opens with, or `None` for [`Self::Random`]
	/// (each chat draws its own, [`random_intro`]; headless: Shockwave, so a
	/// scenario shoots the same pixels every run).
	pub const fn fixed(self, headless: bool) -> Option<Intro> {
		match self {
			Self::Random if headless => Some(Intro::Shockwave),
			Self::Random => None,
			Self::Shockwave => Some(Intro::Shockwave),
			Self::DotMatrix => Some(Intro::DotMatrix),
		}
	}
}

/// What [`random_intro`] has handed out this launch.
#[derive(Default)]
struct Draws {
	/// The latest pick, which the next chat's differs from.
	last:    Option<Intro>,
	/// Each chat's (pane's) pick, so a chat keeps its intro while it lives.
	by_pane: stencil_hash::HashMap<u64, Intro>,
}

static DRAWS: LazyLock<Mutex<Draws>> = LazyLock::new(Mutex::default);

/// The intro [`WelcomeIntro::Random`] gives the chat in pane `pane`: drawn
/// when the pane first asks, then fixed for the launch.
pub fn random_intro(pane: u64) -> Intro {
	let mut draws = DRAWS.lock();
	if let Some(&intro) = draws.by_pane.get(&pane) {
		return intro;
	}
	// Without the system's randomness: the first other intro.
	let roll = crate::random().map_or_default(|bits| bits as u32);
	let intro = other_than(draws.last, roll);
	draws.last = Some(intro);
	draws.by_pane.insert(pane, intro);
	intro
}

/// The intro `roll` picks among those but `last`.
fn other_than(last: Option<Intro>, roll: u32) -> Intro {
	let others = Intro::ALL.iter().filter(|&&i| Some(i) != last);
	let count = others.clone().count();
	others
		.copied()
		.nth(roll as usize % count)
		.unwrap_or_default()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_pick_never_repeats_the_last_and_reaches_every_other() {
		for last in Intro::ALL {
			let picks: Vec<Intro> = (0..64).map(|roll| other_than(Some(last), roll)).collect();
			assert!(!picks.contains(&last));
			for other in Intro::ALL.into_iter().filter(|&i| i != last) {
				assert!(picks.contains(&other), "{other:?} after {last:?}");
			}
		}
		let first: Vec<Intro> = (0..64).map(|roll| other_than(None, roll)).collect();
		for intro in Intro::ALL {
			assert!(first.contains(&intro));
		}
	}

	#[test]
	fn a_chat_keeps_its_intro_and_the_next_chat_draws_another() {
		let (a, b) = (u64::MAX - 1, u64::MAX - 2);
		let first = random_intro(a);
		assert_eq!(random_intro(a), first);
		assert_ne!(random_intro(b), first);
	}
}
