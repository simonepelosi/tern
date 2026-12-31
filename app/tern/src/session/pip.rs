//! Pictures in picture in the session: blocks floating over their tab,
//! bound to a leaf of its split tree ([`Pip`], `layout::pip`).
//!
//! A `PiP`'s pane is in exactly one tab's [`Tab::pips`] and in no tab's tree;
//! its owner is always a leaf of that tab's tree. Every operation here keeps
//! that (`Session::touch` checks it in debug builds). What a window does
//! with the pointer (drag, fling, focus growth, decks) is view state; only
//! the landing is a session change, so one gesture publishes once.

use stencil_math::Size;

use super::{Body, Pane, Session, Tab, Toast, hosts};
use crate::layout::{self, Corner, Dir, MIN_SIZE, Node, Pip, Removed, Side};

/// A browser `PiP`'s default outer size (a 16:9 page under the head strip).
pub const BROWSER_SIZE: Size = Size::new(420.0, 260.0);
/// A terminal `PiP`'s default outer size.
pub const TERMINAL_SIZE: Size = Size::new(480.0, 280.0);
/// A file `PiP`'s default outer size.
pub const FILE_SIZE: Size = Size::new(420.0, 300.0);
/// A process `PiP`'s default outer size (the table's busiest rows).
pub const PROCS_SIZE: Size = Size::new(460.0, 300.0);
/// A SQLite `PiP`'s default outer size (the header and a few rows).
pub const SQLITE_SIZE: Size = Size::new(480.0, 320.0);
/// A notebook `PiP`'s default outer size (the toolbar and a cell or two).
pub const NOTEBOOK_SIZE: Size = Size::new(480.0, 320.0);
/// A board `PiP`'s default outer size (a lane or two of a few cards).
pub const BOARD_SIZE: Size = Size::new(480.0, 340.0);
/// A canvas `PiP`'s default outer size (a 4:3 sketch).
pub const CANVAS_SIZE: Size = Size::new(440.0, 330.0);
/// A screen `PiP`'s default outer size (a 16:10 display under the toolbar).
pub const SCREEN_SIZE: Size = Size::new(480.0, 330.0);
/// A profile `PiP`'s default outer size (the bar and a flame graph's top
/// levels).
pub const PROFILE_SIZE: Size = Size::new(520.0, 320.0);
/// A disassembler `PiP`'s default outer size.
pub const DISASM_SIZE: Size = Size::new(560.0, 380.0);
/// A Carly `PiP`'s default outer size (a phone-like column of messages).
pub const CARLY_SIZE: Size = Size::new(340.0, 420.0);
/// How many `PiPs` one owner takes before a gentle warning.
const MANY: usize = 8;
/// Why a `PiP` became its tab's block: the block it floated over closed.
pub(super) const OVER_CLOSED: &str = "It was a picture in picture over the closed block";
/// Why a `PiP` became its tab's block: the block it floated over was
/// parked (`session::park`).
pub(super) const OVER_PARKED: &str = "It was a picture in picture over the parked block";
/// Why a `PiP` became its tab's block: the block it floated over went to
/// another window (`session::handoff`).
pub(super) const OVER_MOVED: &str =
	"It was a picture in picture over the block that went to another window";

/// The many-`PiPs` note's detail, naming `keys` (a
/// [`crate::view::keymap::label`]; empty when no key stashes them all) as the
/// chord that hides them.
fn stash_hint(keys: &str) -> String {
	if keys.is_empty() {
		stencil_i18n::tr!("cli.session_pip.they_collapse_into_decks").into_owned()
	} else {
		stencil_i18n::tr!(
			"cli.session_pip.they_collapse_into_decks_hides_them_all",
			keys = stencil_i18n::Arg::display(&keys),
		)
	}
}

impl Tab {
	/// The panes of its split tree drawn: all of them, or only the zoomed
	/// one.
	pub fn laid(&self) -> Vec<u64> {
		if self.zoomed {
			vec![self.focused_leaf()]
		} else {
			self.root.leaves()
		}
	}

	/// The focused leaf: the focused pane, a focused `PiP`'s or glimpse's
	/// owner, or the Workplane a focused sheet lies on ([`Tab::leaf_of`]).
	/// Zoom fills it (a `PiP` focused over the zoomed pane keeps the zoom)
	/// and it names the tab ([`Session::tab_title`]).
	pub fn focused_leaf(&self) -> u64 {
		match self.glimpse {
			Some(g) if g.pane == self.focus => g.owner,
			_ => self.leaf_of(self.focus),
		}
	}

	/// The block a new float opens over: the sheet the focused pane is or
	/// hangs off on a Workplane ([`Tab::sheet_of`]), else the
	/// [focused leaf](Self::focused_leaf).
	pub fn float_owner(&self) -> u64 {
		self
			.sheet_of(self.focus)
			.map_or_else(|| self.focused_leaf(), |sheet| sheet.pane)
	}

	/// `PiP` `pane`.
	pub fn pip(&self, pane: u64) -> Option<&Pip> {
		self.pips.iter().find(|p| p.pane == pane)
	}

	/// `PiP` `pane`, mutably.
	pub fn pip_mut(&mut self, pane: u64) -> Option<&mut Pip> {
		self.pips.iter_mut().find(|p| p.pane == pane)
	}

	/// Whether pane `pane` is one of its blocks (a leaf, a `PiP`, a sheet
	/// or tile on its plane, or a glimpse, including a hidden shell).
	pub fn holds(&self, pane: u64) -> bool {
		self.root.contains(pane)
			|| self.pip(pane).is_some()
			|| self.on_plane(pane)
			|| self.glimpse.is_some_and(|g| g.pane == pane)
			|| self.terminal_glimpse == Some(pane)
	}

	/// Owner `owner`'s `PiPs` in cycling order: corner by corner in reading
	/// order, each corner's slot first.
	pub fn pips_of(&self, owner: u64) -> Vec<u64> {
		layout::owned(&self.pips, owner)
	}

	/// Every block in reading order, each owner's `PiPs` right after it,
	/// then what lies on its plane, each sheet's tiles right after it.
	pub fn blocks(&self) -> Vec<u64> {
		self
			.root
			.leaves()
			.into_iter()
			.flat_map(|leaf| std::iter::once(leaf).chain(self.pips_of(leaf)))
			.chain(self.plane_panes())
			.collect()
	}
}

/// The outer size a `PiP` of `pane` starts at.
pub const fn default_size(pane: &Pane) -> Size {
	match pane.body {
		Body::Program => TERMINAL_SIZE,
		Body::Browser(_) => BROWSER_SIZE,
		Body::File(_) => FILE_SIZE,
		Body::Procs(_) => PROCS_SIZE,
		// A graph wants a file's width.
		Body::Git(_) => FILE_SIZE,
		Body::Sqlite(_) => SQLITE_SIZE,
		Body::Notebook(_) => NOTEBOOK_SIZE,
		Body::Board(_) => BOARD_SIZE,
		Body::Canvas(_) => CANVAS_SIZE,
		Body::Screen(_) => SCREEN_SIZE,
		Body::Profile(_) => PROFILE_SIZE,
		Body::Disasm(_) => DISASM_SIZE,
		Body::Carly => CARLY_SIZE,
		// It never floats: any size will do.
		Body::Workplane(_) => TERMINAL_SIZE,
		Body::Chooser => FILE_SIZE,
		Body::Explorer(_) => FILE_SIZE,
		Body::GitHub(_) => FILE_SIZE,
	}
}

impl Session {
	/// The `PiP` of pane `pane`, in whichever tab.
	pub fn pip(&self, pane: u64) -> Option<&Pip> {
		self.tabs.iter().find_map(|t| t.pip(pane))
	}

	/// Whether pane `pane` floats.
	pub fn is_pip(&self, pane: u64) -> bool {
		self.pip(pane).is_some()
	}

	/// A fresh stacking recency on `pane`'s host.
	fn raise_stamp(&mut self, pane: u64) -> u64 {
		self.id_on(hosts::host_of(pane))
	}

	/// Whether pane `pane` can pop out: a leaf of a tree with another leaf
	/// to float over.
	pub fn can_float(&self, pane: u64) -> bool {
		self.tab_of(pane).is_some_and(|at| {
			self.tabs[at].root.contains(pane) && self.tabs[at].root.leaves().len() > 1
		})
	}

	/// Pops leaf `pane` out of its tree as a `PiP` over `owner` (default: the
	/// leaf taking its area over) in `corner` (default: the owner's corner
	/// nearest the pane's old center); only in those defaults does an
	/// undirected dock return it to the split it left ([`Node::pop`]). Its
	/// own `PiPs` follow the owner; focus goes to the owner. False,
	/// untouched, for the root leaf, a `PiP`, or an owner that is not another
	/// leaf of its tab on its host.
	pub fn float(&mut self, pane: u64, owner: Option<u64>, corner: Option<Corner>) -> bool {
		tracing::debug!(id = pane, owner, "pane float requested");
		if !self.can_float(pane) {
			return false;
		}
		let Some(at) = self.tab_of(pane) else {
			return false;
		};
		let root = &self.tabs[at].root;
		let host = hosts::host_of(pane);
		let owner = owner.filter(|&o| o != pane && root.contains(o) && hosts::host_of(o) == host);
		let size = self.pane(pane).map_or(TERMINAL_SIZE, default_size);
		let raised = self.raise_stamp(pane);
		let tab = &mut self.tabs[at];
		let Some((owner, corner, home)) = tab.root.pop(pane, owner, corner) else {
			return false;
		};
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
		self.relayout_left(at);
		self.warn_many(at, owner);
		self.touch();
		true
	}

	/// Adds block `pane` (its id fresh, on `owner`'s host) floating over leaf
	/// `owner` in `corner` (default bottom right); the focus stays where it
	/// is (callers that want the new block focused focus it). Over a block
	/// on a Workplane it hangs off that block's sheet instead
	/// ([`Self::new_tile`]). Its id, or `None` (the pane dropped) when
	/// `owner` is neither, or a leaf that has its tab to itself
	/// ([`Self::indivisible`]).
	pub fn new_pip(&mut self, pane: Pane, owner: u64, corner: Option<Corner>) -> Option<u64> {
		tracing::debug!(id = pane.id, owner, "floating pane requested");
		if self.on_plane(owner) {
			return self.new_tile(pane, owner);
		}
		let at = self
			.tab_of(owner)
			.filter(|&at| self.tabs[at].root.contains(owner) && !self.indivisible(owner))?;
		let id = pane.id;
		let size = default_size(&pane);
		self.panes.push(pane);
		let raised = self.raise_stamp(id);
		let tab = &mut self.tabs[at];
		tab.pips.push(Pip {
			pane: id,
			owner,
			corner: corner.unwrap_or(Corner::BottomRight),
			size,
			focus_size: None,
			stashed: None,
			raised,
			home: None,
			natural: None,
		});
		self.warn_many(at, owner);
		self.touch();
		Some(id)
	}

	/// A soft note once an owner carries many `PiPs` (decks keep them usable).
	fn warn_many(&mut self, at: usize, owner: u64) {
		let n = self.tabs[at]
			.pips
			.iter()
			.filter(|p| p.owner == owner)
			.count();
		if n == MANY {
			let name = self.pane(owner).map_or_default(Pane::label);
			self.out.toasts.push(Toast {
				level: stencil_kit::ToastLevel::Info,
				text:  stencil_i18n::tr!(
					"cli.session_pip.pictures_in_picture_over",
					n = stencil_i18n::Arg::display(&n),
					name = stencil_i18n::Arg::display(&name),
				),
				sub:   stash_hint(&crate::view::keymap::shown_label(
					&crate::view::keymap::Action::Run(crate::view::commands::Command::PipStashAll),
				)),
				pane:  Some(owner),
			});
		}
	}

	/// Lands `PiP` `pip` over leaf `owner` (of its tab, on its host) in
	/// `corner`, shown and nearest that corner ([`Pip::place`]). False when
	/// either is wrong.
	pub fn place_pip(&mut self, pip: u64, owner: u64, corner: Corner) -> bool {
		let Some(at) = self.tab_of(pip) else {
			return false;
		};
		if !self.tabs[at].root.contains(owner) || hosts::host_of(owner) != hosts::host_of(pip) {
			return false;
		}
		let raised = self.raise_stamp(pip);
		let Some(p) = self.tabs[at].pip_mut(pip) else {
			return false;
		};
		p.place(owner, corner, raised);
		self.touch();
		true
	}

	/// Notes browser `PiP` `pip`'s page layout size (CSS px, the size it had
	/// as a split block): it is scaled to its card, never reflowed, so it
	/// is kept exactly (a floor would reflow a narrow split's page on pop).
	pub fn set_pip_natural(&mut self, pip: u64, size: Size) {
		let size = size.round().max(Size::new(1.0, 1.0));
		if let Some(p) = self.tabs.iter_mut().find_map(|t| t.pip_mut(pip))
			&& p.natural != Some(size)
		{
			p.natural = Some(size);
			self.touch();
		}
	}

	/// Brings `PiP` `pip` to its corner's slot (a deck card picked).
	pub fn raise_pip(&mut self, pip: u64) {
		let raised = self.raise_stamp(pip);
		if let Some(p) = self.tabs.iter_mut().find_map(|t| t.pip_mut(pip)) {
			p.raised = raised;
			self.touch();
		}
	}

	/// Docks `PiP` `pip` back into its tab's tree: with no `dir`, exactly where
	/// it floated from when it never moved and those siblings are still
	/// together, else beside its owner on the side its corner faces; with
	/// `dir`, beside `target`
	/// (default its owner) on that side. `share` is the part of the target's
	/// area it takes (clamped; default half). It takes focus. False when
	/// `pip` does not float or `target` is no leaf of its tab.
	pub fn dock_pip(
		&mut self,
		pip: u64,
		target: Option<u64>,
		dir: Option<Dir>,
		share: Option<f32>,
	) -> bool {
		let Some(at) = self.tab_of(pip) else {
			return false;
		};
		let split = self.id_on(hosts::host_of(pip));
		let tab = &mut self.tabs[at];
		if !layout::dock(&mut tab.root, &mut tab.pips, pip, target, dir, share, split) {
			return false;
		}
		tracing::debug!(id = pip, "floating pane docked");
		tab.focus = pip;
		tab.zoomed = false;
		self.touch();
		true
	}

	/// Slides `PiP` `pip` off its frame's `side` edge (`None`: back into its
	/// corner's slot).
	pub fn stash_pip(&mut self, pip: u64, side: Option<Side>) {
		tracing::debug!(id = pip, "floating pane stash toggled");
		let raised = self.raise_stamp(pip);
		let Some(at) = self.tab_of(pip) else {
			return;
		};
		let tab = &mut self.tabs[at];
		let Some(p) = tab.pip_mut(pip) else {
			return;
		};
		if p.stashed == side {
			return;
		}
		p.stashed = side;
		let owner = p.owner;
		if side.is_none() {
			p.raised = raised;
		} else if tab.focus == pip {
			tab.focus = owner;
		}
		self.touch();
	}

	/// Whether every `PiP` of the active tab is stashed (and it has some).
	pub fn pips_hidden(&self) -> bool {
		self
			.tab()
			.is_some_and(|t| !t.pips.is_empty() && t.pips.iter().all(|p| p.stashed.is_some()))
	}

	/// Hides every `PiP` of the active tab against the side its corner is on,
	/// or (`hide` false) brings them all back.
	pub fn stash_all(&mut self, hide: bool) {
		let Some(tab) = self.tab_mut() else {
			return;
		};
		for p in &mut tab.pips {
			p.stashed = hide.then(|| p.corner.side());
		}
		if hide && tab.pip(tab.focus).is_some() {
			tab.focus = tab.focused_leaf();
		}
		self.touch();
	}

	/// Sets `PiP` `pip`'s glance (or `focused`) size, no smaller than
	/// [`MIN_SIZE`] (the frame's clamp is each window's).
	pub fn resize_pip(&mut self, pip: u64, size: Size, focused: bool) {
		let size = size.max(MIN_SIZE).round();
		let Some(p) = self.tabs.iter_mut().find_map(|t| t.pip_mut(pip)) else {
			return;
		};
		let now = if focused { p.focused_size() } else { p.size };
		if now == size {
			return;
		}
		if focused {
			p.focus_size = Some(size);
		} else {
			p.size = size;
		}
		self.touch();
	}

	/// Moves the focused `PiP` to its corner next in direction `dir`, or (at
	/// that edge, left or right) stashes it there. False without a focused
	/// `PiP` or anywhere to go.
	pub fn move_focused_pip(&mut self, dir: Dir) -> bool {
		let Some(p) = self.tab().and_then(|t| t.pip(t.focus)).cloned() else {
			return false;
		};
		match (p.corner.toward(dir), dir) {
			(Some(corner), _) => self.place_pip(p.pane, p.owner, corner),
			(None, Dir::Left) => {
				self.stash_pip(p.pane, Some(Side::Left));
				true
			},
			(None, Dir::Right) => {
				self.stash_pip(p.pane, Some(Side::Right));
				true
			},
			(None, _) => false,
		}
	}

	/// Leaf `gone` leaves tab `at`'s tree for good or for another tab: its
	/// `PiPs` follow the leaf taking its area over; the tab's last leaf lands
	/// its front `PiP` as the tab's pane instead, with a toast saying `why`
	/// ([`OVER_CLOSED`], [`OVER_PARKED`]). True when a `PiP` landed (the tab
	/// stays).
	pub(super) fn hand_over_pips(&mut self, at: usize, gone: u64, why: &str) -> bool {
		let tab = &mut self.tabs[at];
		let heir = tab.root.heir(gone);
		match layout::on_leaf_removed(&mut tab.pips, gone, heir) {
			Removed::Nothing | Removed::Rebound => false,
			Removed::Land(front) => {
				tab.root = Node::Leaf(front);
				tab.focus = front;
				tab.zoomed = false;
				let name = self.pane(front).map_or_default(Pane::label);
				self.out.toasts.push(Toast {
					level: stencil_kit::ToastLevel::Info,
					text:  stencil_i18n::tr!(
						"cli.session_pip.kept_as_a_block",
						name = stencil_i18n::Arg::display(&name),
					),
					sub:   String::from(why),
					pane:  Some(front),
				});
				true
			},
		}
	}

	/// Makes host `host`'s adopted structure whole: drops `PiPs`, sheets and
	/// tiles of unknown panes or panes already placed, rebinds `PiPs` whose
	/// owner is no leaf to their tab's first leaf, and re-homes panes in no
	/// tab and no deck
	/// (an older window republished without `PiPs`) as `PiPs` of tab
	/// `prefer` (else the host's first tab), bottom right, with a toast.
	/// Nothing is lost; parked panes stay parked (`session::park`).
	pub(super) fn rescue_orphans(&mut self, host: hosts::HostId, prefer: Option<u64>) {
		let known: std::collections::HashSet<u64> = self.panes.iter().map(|p| p.id).collect();
		let mut placed = std::collections::HashSet::new();
		for tab in self
			.tabs
			.iter_mut()
			.filter(|t| hosts::host_of(t.id) == host)
		{
			let leaves = tab.root.leaves();
			placed.extend(leaves.iter().copied());
			placed.extend(
				tab.glimpse
					.filter(|g| Some(g.pane) != tab.terminal_glimpse)
					.map(|g| g.pane),
			);
			tab.pips.retain(|p| {
				known.contains(&p.pane) && !leaves.contains(&p.pane) && placed.insert(p.pane)
			});
			for p in &mut tab.pips {
				if !leaves.contains(&p.owner) {
					p.owner = leaves[0];
				}
			}
			tab.sheets
				.retain(|s| known.contains(&s.pane) && placed.insert(s.pane));
			for sheet in &mut tab.sheets {
				sheet
					.tiles
					.retain(|t| known.contains(&t.pane) && placed.insert(t.pane));
			}
			tab.terminal_glimpse
				.take_if(|id| !known.contains(id) || !placed.insert(*id));
			if !tab.holds(tab.focus) {
				tab.focus = leaves[0];
			}
		}
		placed.extend(self.spaces.iter().flat_map(|s| s.park.cards()));
		let orphans: Vec<u64> = self
			.panes
			.iter()
			.filter(|p| hosts::host_of(p.id) == host && !placed.contains(&p.id))
			.map(|p| p.id)
			.collect();
		if orphans.is_empty() {
			return;
		}
		let at = self
			.tabs
			.iter()
			.position(|t| Some(t.id) == prefer && hosts::host_of(t.id) == host)
			.or_else(|| self.tabs.iter().position(|t| hosts::host_of(t.id) == host));
		let Some(at) = at else {
			return;
		};
		let owner = self.tabs[at].focused_leaf();
		for &pane in &orphans {
			let size = self.pane(pane).map_or(TERMINAL_SIZE, default_size);
			let raised = self.raise_stamp(pane);
			self.tabs[at].pips.push(Pip {
				pane,
				owner,
				corner: Corner::BottomRight,
				size,
				focus_size: None,
				stashed: None,
				raised,
				home: None,
				natural: None,
			});
		}
		let n = orphans.len();
		tracing::debug!(host, count = n, "orphan panes rescued as floating panes");
		self.out.toasts.push(Toast {
			level: stencil_kit::ToastLevel::Info,
			text:  if n == 1 {
				stencil_i18n::tr!("cli.session_pip.kept_a_block_as_a_picture_in").into_owned()
			} else {
				stencil_i18n::tr!(
					"cli.session_pip.kept_blocks_as_pictures_in_picture",
					n = stencil_i18n::Arg::display(&n),
				)
			},
			sub:   stencil_i18n::tr!("cli.session_pip.another_window_left_them_in_no_tab")
				.into_owned(),
			pane:  None,
		});
	}

	/// Checks the `PiP` and glimpse invariants: every owner a leaf, no `PiP`
	/// or glimpse in a tree, each pane in one tab or deck at most, focus on
	/// one of the tab's blocks.
	#[cfg(debug_assertions)]
	pub(super) fn check_pips(&self) {
		let mut seen = std::collections::HashSet::new();
		for tab in &self.tabs {
			let leaves = tab.root.leaves();
			for p in &tab.pips {
				debug_assert!(leaves.contains(&p.owner), "PiP {} owner {} is no leaf", p.pane, p.owner);
				debug_assert!(!leaves.contains(&p.pane), "PiP {} is also a leaf", p.pane);
			}
			if let Some(g) = tab.glimpse {
				debug_assert!(
					leaves.contains(&g.owner),
					"glimpse {} owner {} is no leaf",
					g.pane,
					g.owner
				);
			}
			for id in leaves
				.iter()
				.copied()
				.chain(tab.pips.iter().map(|p| p.pane))
				.chain(tab.plane_panes())
				.chain(tab.glimpse.map(|g| g.pane))
				.chain(
					tab.terminal_glimpse
						.filter(|&id| tab.glimpse.is_none_or(|g| g.pane != id)),
				) {
				let fresh = seen.insert(id);
				debug_assert!(fresh, "pane {id} is in two places");
			}
		}
		for id in self.spaces.iter().flat_map(|s| s.park.cards()) {
			let fresh = seen.insert(id);
			debug_assert!(fresh, "parked pane {id} is in two places");
		}
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{
		layout::{Axis, Floor},
		settings::Settings,
	};

	fn session() -> Session {
		Session::new(Settings::default(), PathBuf::from("/tmp"), true)
	}

	/// A session whose tab is `a | b`, focus on `b`.
	fn two() -> (Session, u64, u64) {
		let mut s = session();
		let a = s.focus_id().expect("a pane");
		s.split(Axis::Row);
		let b = s.focus_id().expect("a second pane");
		(s, a, b)
	}

	#[test]
	fn floating_then_docking_home_restores_the_identical_tree() {
		let (mut s, a, b) = two();
		s.split(Axis::Column);
		let c = s.focus_id().expect("a third pane");
		let splits: Vec<u64> = {
			let (_, d) = s.tab().expect("tab").root.layout(crate::layout::FULL);
			d.iter().map(|d| d.split).collect()
		};
		let tab = s.tab().expect("tab").id;
		s.set_tab_ratio(tab, splits[0], 0.3, Floor::NONE);
		s.set_tab_ratio(tab, splits[1], 0.65, Floor::NONE);
		let before = s.tab().expect("tab").root.clone();
		assert!(s.float(b, None, None));
		let tab = s.tab().expect("tab");
		assert_eq!(tab.root.leaves(), [a, c]);
		assert_eq!(tab.pip(b).map(|p| p.owner), Some(c), "the heir takes its area");
		assert_eq!(tab.focus, c);
		assert!(s.dock_pip(b, None, None, None));
		assert_eq!(s.tab().expect("tab").root, before);
		assert!(s.tab().expect("tab").pips.is_empty());
		assert_eq!(s.focus_id(), Some(b));
	}

	#[test]
	fn closing_an_owner_rebinds_and_closing_the_last_leaf_lands_the_pip() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		assert!(s.float(c, Some(b), Some(Corner::TopLeft)));
		s.close_pane(b);
		let tab = s.tab().expect("tab stays");
		assert_eq!(tab.pip(c).map(|p| p.owner), Some(a));
		assert!(s.pane(c).is_some(), "closing an owner never ends a PiP");
		s.close_pane(a);
		let tab = s.tab().expect("the landed PiP keeps the tab");
		assert_eq!(tab.root, Node::Leaf(c));
		assert!(tab.pips.is_empty());
		assert_eq!(s.focus_id(), Some(c));
	}

	#[test]
	fn closing_a_tab_ends_its_pips() {
		let (mut s, _, b) = two();
		assert!(s.float(b, None, None));
		s.new_tab();
		let first = 0;
		s.close_tab(first);
		assert!(s.pane(b).is_none());
	}

	#[test]
	fn moving_an_owner_to_another_tab_carries_its_pips() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		assert!(s.float(c, Some(b), None));
		s.new_tab();
		let other = s.nav.active;
		assert!(s.move_pane_to_tab(b, other));
		let tab = &s.tabs[other];
		assert!(tab.root.contains(b));
		assert_eq!(tab.pip(c).map(|p| p.owner), Some(b));
		assert!(s.tabs[0].pips.is_empty());
		assert_eq!(s.tabs[0].root, Node::Leaf(a));
	}

	#[test]
	fn cycling_visits_each_owners_pips_right_after_it() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		assert!(s.float(c, Some(a), None));
		s.focus(a);
		s.focus_cycle(1);
		assert_eq!(s.focus_id(), Some(c));
		s.focus_cycle(1);
		assert_eq!(s.focus_id(), Some(b));
		s.focus_cycle(1);
		assert_eq!(s.focus_id(), Some(a));
	}

	#[test]
	fn focusing_a_pip_keeps_its_owners_zoom_and_another_pane_ends_it() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		assert!(s.float(c, Some(b), None));
		s.focus(b);
		s.toggle_zoom();
		s.focus(c);
		let tab = s.tab().expect("tab");
		assert!(tab.zoomed, "the PiP floats over the zoomed pane");
		assert_eq!(tab.laid(), [b]);
		s.focus(a);
		assert!(!s.tab().expect("tab").zoomed);
	}

	#[test]
	fn a_focused_pip_names_its_tab_after_its_owner() {
		let (mut s, a, b) = two();
		s.rename_tab(None);
		for (id, title) in [(a, "vim notes.md"), (b, "Example Domain")] {
			s.pane_mut(id).expect("pane").title = title.to_owned();
		}
		assert!(s.float(b, Some(a), None));
		s.focus(b);
		let tab = s.tab().expect("tab");
		assert_eq!(s.focus_id(), Some(b));
		assert_eq!(s.tab_title(tab), "vim notes.md");
		assert_eq!(s.tab_caption(tab), "vim notes.md");
	}

	#[test]
	fn a_pip_moves_between_corners_and_stashes_at_the_side() {
		let (mut s, _, b) = two();
		assert!(s.float(b, None, Some(Corner::BottomRight)));
		s.focus(b);
		assert!(s.move_focused_pip(Dir::Up));
		assert_eq!(s.pip(b).map(|p| p.corner), Some(Corner::TopRight));
		assert!(!s.move_focused_pip(Dir::Up));
		assert!(s.move_focused_pip(Dir::Right));
		assert_eq!(s.pip(b).and_then(|p| p.stashed), Some(Side::Right));
		assert_ne!(s.focus_id(), Some(b), "a stashed PiP gives focus back");
	}

	#[test]
	fn the_many_pips_note_names_the_given_chord() {
		assert_eq!(
			stash_hint("Ctrl+Shift+;"),
			"They collapse into decks; Ctrl+Shift+; hides them all"
		);
		assert_eq!(stash_hint(""), "They collapse into decks");
	}
}
