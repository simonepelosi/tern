//! Named sessions ([`Space`]) and their tabs of split panes ([`Tab`]).

use super::*;

/// A named session ("session" in the UI): a group of tabs. The tab bar
/// and next/previous tab only see the current one's tabs; ⌘1–9 too, unless
/// [`Session::numbers_globally`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Space {
	/// Stable id.
	pub id:                  u64,
	/// What the user calls it ("drifting cedar").
	pub name:                String,
	/// The color the user labeled it with (tints the top bar while shown).
	pub color:               Option<TabColor>,
	/// The tab created with this session, while the two go by one name: this
	/// session's, whatever the tab has stored.
	pub(crate) shared_tab:   Option<u64>,
	/// Its own random key (128 bits, hex), made when it is created and kept
	/// in the published structure: what names its browser blocks' website
	/// data store ([`webdata`]), so the store outlives restarts and renames
	/// and no later session shares it.
	pub key:                 String,
	/// The raw Start folder override; `None` inherits its host's setting.
	pub(crate) start_folder: Option<String>,
	/// Locked by the user against closing (`view::guard`).
	pub locked:              bool,
	/// Tabs and blocks protected when locked. Later additions are temporary
	/// until the next lock; IDs share the host's allocator.
	pub(crate) protected:    Vec<u64>,
	/// Folded in the vertical tab list: its group shows only its head.
	pub folded:              bool,
	/// The session's note (`note:<id>`, [`Session::session_note`]): the
	/// structure names it, so it outlives every block showing it.
	pub note:                Option<String>,
	/// Its parked panes (the deck): out of every tab, their programs still
	/// running ([`park`]).
	pub park:                Park,
}

/// Renames a session independently, keeping the title on its linked tab.
pub fn override_space_name<'a>(
	name: &mut String,
	shared_tab: &mut Option<u64>,
	next: &str,
	tab_name: impl FnOnce(u64) -> Option<&'a mut Option<String>>,
) {
	if let Some(title) = shared_tab.take().and_then(tab_name) {
		*title = Some(std::mem::replace(name, next.to_owned()));
	} else {
		next.clone_into(name);
	}
}

/// Renames the session along with its linked tab `tab` when that is its only
/// one; otherwise (or with the name cleared) the two part. The caller gives
/// the tab the name either way: a tab keeps it when it leaves the session.
pub fn rename_shared_tab(
	name: &mut String,
	shared_tab: &mut Option<u64>,
	tab: u64,
	next: Option<&str>,
	is_alone: impl FnOnce() -> bool,
) {
	if *shared_tab != Some(tab) {
		return;
	}
	if let Some(next) = next
		&& is_alone()
	{
		next.clone_into(name);
	} else {
		*shared_tab = None;
	}
}

/// A tab: panes in a split tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
	/// Stable id.
	pub id: u64,
	/// The [`Space`] it belongs to.
	pub space: u64,
	/// The name the user gave it.
	pub name: Option<String>,
	/// The color the user labeled it with (the tab menu's swatches).
	pub color: Option<TabColor>,
	/// The resource ceilings its panes start under (the tab menu's
	/// sliders): each runs in the tab's sandbox ([`crate::limits`]).
	pub limits: Limits,
	/// The split tree.
	pub root: Node,
	/// The focused pane.
	pub focus: u64,
	/// The focused pane (or a focused `PiP`'s owner) fills the tab.
	pub zoomed: bool,
	/// Blocks floating over the tree, each bound to a leaf
	/// ([`crate::layout::Pip`], `session::pip`).
	pub pips: Vec<crate::layout::Pip>,
	/// The blocks lying on its Workplane's plane, each with what hangs off
	/// it ([`crate::layout::Sheet`], `session::workplane`); empty unless
	/// the tab's one leaf is a Workplane.
	pub sheets: Vec<crate::layout::Sheet>,
	/// The block shown over the whole tab for a look, in no split
	/// (`session::glimpse`).
	pub glimpse: Option<Glimpse>,
	/// The tab's interactive Glimpse shell, including while it is hidden.
	pub(crate) terminal_glimpse: Option<u64>,

	/// The Files pane width chosen for this tab, otherwise the window's default.
	pub files_width:         Option<u16>,
	/// Pane that opened this tab, to focus when this tab closes while active.
	pub(crate) return_focus: Option<u64>,
}

impl Tab {
	/// Tab `id` of session `space` with pane `pane` alone in it, focused,
	/// unnamed and with no ceilings: a new tab's.
	pub const fn alone(id: u64, space: u64, pane: u64) -> Self {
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
			glimpse: None,
			terminal_glimpse: None,
			files_width: None,
			return_focus: None,
		}
	}

	/// The blocks drawn: the tree's panes ([`Tab::laid`]), the `PiPs` over
	/// them that are not stashed, what lies on its plane and the glimpse.
	pub fn visible(&self) -> Vec<u64> {
		let laid = self.laid();
		let pips: Vec<u64> = self
			.pips
			.iter()
			.filter(|p| p.stashed.is_none() && laid.contains(&p.owner))
			.map(|p| p.pane)
			.collect();
		let mut out = laid;
		out.extend(pips);
		out.extend(self.plane_panes());
		out.extend(self.glimpse.map(|g| g.pane));
		out
	}
}

/// A tab's color label, picked from the tab menu: a dot beside its title
/// and a tint on its fill wherever the tab shows (`styles/tabs.css`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(missing_docs, reason = "each variant is the color it names")]
pub enum TabColor {
	Red,
	Orange,
	Yellow,
	Green,
	Teal,
	Blue,
	Purple,
	Pink,
}

impl TabColor {
	/// Every color, in swatch order.
	pub const ALL: [Self; 8] = [
		Self::Red,
		Self::Orange,
		Self::Yellow,
		Self::Green,
		Self::Teal,
		Self::Blue,
		Self::Purple,
		Self::Pink,
	];

	/// Its key: the stylesheets' `data-tc` value, as the structure saves it.
	pub const fn key(self) -> &'static str {
		match self {
			Self::Red => "red",
			Self::Orange => "orange",
			Self::Yellow => "yellow",
			Self::Green => "green",
			Self::Teal => "teal",
			Self::Blue => "blue",
			Self::Purple => "purple",
			Self::Pink => "pink",
		}
	}

	/// What the swatch is called.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Red => "Red",
			Self::Orange => "Orange",
			Self::Yellow => "Yellow",
			Self::Green => "Green",
			Self::Teal => "Teal",
			Self::Blue => "Blue",
			Self::Purple => "Purple",
			Self::Pink => "Pink",
		}
	}
}

impl Session {
	/// The active tab's Files width before it is fit to the viewport.
	pub(crate) fn files_width(&self) -> u16 {
		self
			.tab()
			.and_then(|tab| tab.files_width)
			.unwrap_or(self.window_chrome.files.width)
	}

	/// Resizing Files leaves the window default and every other tab alone.
	pub(crate) fn set_files_width(&mut self, width: u16) {
		let width = crate::settings::clamp_files_width(width);
		if let Some(tab) = self.tab_mut()
			&& tab.files_width != Some(width)
		{
			tab.files_width = Some(width);
			self.touch();
		}
	}

	/// Tab `id`, in whichever space it belongs to.
	pub fn tab_by_id(&self, id: u64) -> Option<&Tab> {
		self.tabs.iter().find(|t| t.id == id)
	}

	/// Tab `id`, mutably.
	pub fn tab_by_id_mut(&mut self, id: u64) -> Option<&mut Tab> {
		self.tabs.iter_mut().find(|t| t.id == id)
	}

	/// Where tab `id` is in [`Session::tabs`].
	pub fn tab_index(&self, id: u64) -> Option<usize> {
		self.tabs.iter().position(|t| t.id == id)
	}
}
