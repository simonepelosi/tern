//! Parked panes: each session's deck ([`Park`]), panes out of every tab
//! whose programs keep running.
//!
//! Parking ([`Session::park_pane`]) takes a pane out of its tab into its
//! session's deck: its split collapses, or its tab closes when it was the
//! tab's only pane; `PiPs` it owned stay in the tab with the block taking
//! its area over, as when it closes. The deck keeps two stacks, oldest
//! first: `quiet` for parked panes, `calling` for those that came to need
//! attention while parked (any alert but a bell: [`Session::record`]), which
//! stay there once seen. Dealing a card ([`Session::deal`]) splits it into
//! the current tab beside the focused block and focuses it, whichever
//! session's deck held it; one alone in a tab the user named or colored
//! comes back as that tab, name and color included. A card remembers the
//! tab it was parked out of only for where the pile shows it
//! ([`Session::piled`]). A card dragged onto a pane
//! ([`Session::deal_onto`]) lands as a dragged pane does, a swap parking
//! the pane it lands on. Closing a parked
//! pane, or its session, ends it like any other.

use serde::{Deserialize, Serialize};
use stencil_hash::{FixedState, HashMap, HashSet};

use super::{Alert, Session, Tab, TabColor, hosts, pip};
use crate::{
	layout::{self, Dir, Node, Place},
	settings::PileScope,
};

/// A session's parked panes (the deck): panes out of every tab whose
/// programs keep running, quiet ones first, then those calling for
/// attention, each stack oldest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(from = "ParkData")]
pub struct Park {
	/// Stack 1: parked panes, oldest first.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub quiet:   Vec<u64>,
	/// Stack 2: panes that came to need attention while parked, in the
	/// order they did.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub calling: Vec<u64>,
	/// The name and color the user gave the tab a card was alone in, which
	/// closed when it parked: a tab of its own gets them back on dealing.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub labels:  Vec<(u64, TabLabel)>,
	/// The tab each card was parked out of (`pane, tab`), or whose pile it
	/// was dropped on ([`Session::home_here`]), unless its tab closed as it
	/// parked. The tab may have closed or changed session since
	/// ([`Session::home_tab`]).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub homes:   Vec<(u64, u64)>,
	/// Membership and stack index (`pane -> calling`) for O(1) lookup.
	#[serde(skip)]
	index:       HashMap<u64, bool>,
}

/// What the user called a tab and labeled it with ([`Tab::name`],
/// [`Tab::color`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabLabel {
	/// The tab's name.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub name:  Option<String>,
	/// The tab's color.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub color: Option<TabColor>,
}

/// Wire representation of [`Park`] so deserialization builds [`Park::index`].
#[derive(Deserialize)]
struct ParkData {
	#[serde(default)]
	quiet:   Vec<u64>,
	#[serde(default)]
	calling: Vec<u64>,
	#[serde(default)]
	labels:  Vec<(u64, TabLabel)>,
	#[serde(default)]
	homes:   Vec<(u64, u64)>,
}

impl From<ParkData> for Park {
	fn from(data: ParkData) -> Self {
		let mut index = HashMap::with_capacity_and_hasher(
			data.quiet.len() + data.calling.len(),
			FixedState::default(),
		);
		for &id in &data.quiet {
			index.insert(id, false);
		}
		for &id in &data.calling {
			index.insert(id, true);
		}
		let mut labels = data.labels;
		labels.retain(|(id, _)| index.contains_key(id));
		let mut homes = data.homes;
		homes.retain(|(id, _)| index.contains_key(id));
		Self { quiet: data.quiet, calling: data.calling, labels, homes, index }
	}
}

impl PartialEq for Park {
	fn eq(&self, other: &Self) -> bool {
		self.quiet == other.quiet
			&& self.calling == other.calling
			&& self.labels == other.labels
			&& self.homes == other.homes
	}
}

impl Eq for Park {}

impl Park {
	/// Every card in deck order: stack 1, then stack 2.
	pub fn cards(&self) -> impl Iterator<Item = u64> + '_ {
		self.quiet.iter().chain(&self.calling).copied()
	}

	/// Every card, each stack's newest first, stack 2 ahead: the cards a
	/// view with room for few shows lead, so their screens are the first
	/// the window asks for ([`Session::sync_order`]).
	pub fn newest(&self) -> impl Iterator<Item = u64> + '_ {
		self
			.calling
			.iter()
			.rev()
			.chain(self.quiet.iter().rev())
			.copied()
	}

	/// The card dealt first: the head of stack 1, else of stack 2.
	pub fn first(&self) -> Option<u64> {
		self.cards().next()
	}

	/// How many panes are parked.
	pub const fn len(&self) -> usize {
		self.quiet.len() + self.calling.len()
	}

	/// Whether no pane is parked.
	pub const fn is_empty(&self) -> bool {
		self.quiet.is_empty() && self.calling.is_empty()
	}

	/// Whether pane `pane` is parked here.
	pub fn holds(&self, pane: u64) -> bool {
		self.index.contains_key(&pane)
	}

	/// Whether parked pane `pane` came to need attention (stack 2).
	pub fn calls(&self, pane: u64) -> bool {
		self.index.get(&pane).copied().unwrap_or(false)
	}

	/// Parks pane `pane` at the tail of stack 2 when `calling`, else of
	/// stack 1.
	pub(crate) fn push(&mut self, pane: u64, calling: bool) {
		if calling {
			self.calling.push(pane);
		} else {
			self.quiet.push(pane);
		}
		self.index.insert(pane, calling);
	}

	/// Moves quiet card `pane` to the tail of stack 2; false when it is not
	/// in stack 1.
	fn call(&mut self, pane: u64) -> bool {
		if self.index.get(&pane) != Some(&false) {
			return false;
		}
		let Some(at) = self.quiet.iter().position(|&id| id == pane) else {
			return false;
		};
		self.quiet.remove(at);
		self.calling.push(pane);
		self.index.insert(pane, true);
		true
	}

	/// Takes card `pane` out of the deck, with its tab's label
	/// ([`Self::labels`]), which it returns.
	pub(crate) fn remove(&mut self, pane: u64) -> Option<TabLabel> {
		let calling = self.index.remove(&pane)?;
		let label = self
			.labels
			.iter()
			.position(|(id, _)| *id == pane)
			.map(|at| self.labels.swap_remove(at).1);
		self.homes.retain(|&(id, _)| id != pane);
		let stack = if calling {
			&mut self.calling
		} else {
			&mut self.quiet
		};
		if let Some(at) = stack.iter().position(|&id| id == pane) {
			stack.remove(at);
		}
		label
	}

	/// Keeps only the cards `keep` accepts, in order.
	pub(super) fn retain(&mut self, mut keep: impl FnMut(u64) -> bool) {
		self.quiet.retain(|&id| keep(id));
		self.calling.retain(|&id| keep(id));
		self.index.clear();
		for &id in &self.quiet {
			self.index.insert(id, false);
		}
		for &id in &self.calling {
			self.index.insert(id, true);
		}
		let index = &self.index;
		self.labels.retain(|(id, _)| index.contains_key(id));
		self.homes.retain(|(id, _)| index.contains_key(id));
	}

	/// Its cards and their tabs through `f` (ids to and from a host's
	/// daemon), without those `f` drops.
	pub(super) fn filter_map(&self, f: impl Fn(u64) -> Option<u64>) -> Self {
		Self::from(ParkData {
			quiet:   self.quiet.iter().filter_map(|&id| f(id)).collect(),
			calling: self.calling.iter().filter_map(|&id| f(id)).collect(),
			labels:  self
				.labels
				.iter()
				.filter_map(|(id, label)| Some((f(*id)?, label.clone())))
				.collect(),
			homes:   self
				.homes
				.iter()
				.filter_map(|&(id, tab)| Some((f(id)?, f(tab)?)))
				.collect(),
		})
	}
}

impl Session {
	/// The current session's deck.
	pub fn park(&self) -> &Park {
		&self.current_space().park
	}

	/// Session `space`'s deck.
	pub fn park_of(&self, space: u64) -> Option<&Park> {
		self.space_of(space).map(|s| &s.park)
	}

	/// Whether any session's deck holds `pane`.
	pub fn parked(&self, pane: u64) -> bool {
		self.parked_in(pane).is_some()
	}

	/// The session whose deck holds pane `pane`.
	pub fn parked_in(&self, pane: u64) -> Option<u64> {
		self
			.spaces
			.iter()
			.find(|s| s.park.holds(pane))
			.map(|s| s.id)
	}

	/// The tab parked pane `pane` was parked out of, while that tab is open
	/// in the session whose deck holds the pane.
	pub fn home_tab(&self, pane: u64) -> Option<u64> {
		let space = self.spaces.iter().find(|s| s.park.holds(pane))?;
		let &(_, home) = space.park.homes.iter().find(|&&(id, _)| id == pane)?;
		self
			.tabs
			.iter()
			.any(|t| t.id == home && t.space == space.id)
			.then_some(home)
	}

	/// Keeps parked pane `pane`'s card to the current tab instead of the one
	/// it was parked out of, as the pile it was dropped on belongs to this
	/// tab; false when nothing changed. A card without a tab still shows over
	/// every tab, and one in another session's deck keeps its own.
	pub fn home_here(&mut self, pane: u64) -> bool {
		let Some((space, tab)) = self.tab().map(|t| (t.space, t.id)) else {
			return false;
		};
		let Some((_, home)) = self
			.park_mut(space)
			.and_then(|park| park.homes.iter_mut().find(|(id, _)| *id == pane))
			.filter(|(_, home)| *home != tab)
		else {
			return false;
		};
		*home = tab;
		self.touch();
		true
	}

	/// Whether the pile shows parked pane `pane`'s card over the current tab
	/// ([`Settings::park_pile_scope`]): with cards kept to their own tabs,
	/// one whose tab is gone ([`Self::home_tab`]) shows over every tab.
	///
	/// [`Settings::park_pile_scope`]: crate::settings::Settings::park_pile_scope
	pub fn piled(&self, pane: u64) -> bool {
		match self.settings.park_pile_scope {
			PileScope::EveryTab => true,
			PileScope::OwnTab => self
				.home_tab(pane)
				.is_none_or(|home| self.tab().is_some_and(|t| t.id == home)),
		}
	}

	/// Session `space`'s deck, mutably.
	fn park_mut(&mut self, space: u64) -> Option<&mut Park> {
		self
			.spaces
			.iter_mut()
			.find(|s| s.id == space)
			.map(|s| &mut s.park)
	}

	/// Takes parked pane `pane` out of its deck; false when no deck holds it.
	pub(super) fn unpark(&mut self, pane: u64) -> bool {
		if !self.parked(pane) {
			return false;
		}
		self.take_parked(pane);
		true
	}

	/// Takes parked pane `pane` out of its deck ([`Self::unpark`]) with the
	/// name and color of the tab it was alone in, if it was
	/// ([`Park::labels`]).
	pub(super) fn take_parked(&mut self, pane: u64) -> Option<TabLabel> {
		let space = self.parked_in(pane)?;
		self.park_mut(space)?.remove(pane)
	}

	/// Whether pane `pane` needs attention (any alert but a bell): it parks
	/// into stack 2.
	fn calling(&self, pane: u64) -> bool {
		self
			.pane(pane)
			.and_then(|p| p.signals.alert)
			.is_some_and(Alert::is_calling)
	}

	/// Parks pane `pane` (a tab's leaf or a `PiP`) at the tail of its
	/// session's stack 1 — or stack 2 when it already needs attention (its
	/// alert is anything but a bell). Its split collapses, or its tab closes
	/// when it was the only pane; `PiPs` it owned stay with the block taking
	/// its area over (the tab's last leaf lands its front `PiP`, else its
	/// hidden shell, as the tab's pane instead), and what hung off a sheet gets
	/// a tab of its own ([`Self::strand`]). False, nothing changed, for an
	/// unknown or already parked pane, or a block that has its tab to itself,
	/// which stays with it ([`Self::indivisible`]).
	pub fn park_pane(&mut self, pane: u64) -> bool {
		if self.parked(pane) || self.indivisible(pane) {
			return false;
		}
		let Some(at) = self.tab_of(pane) else {
			return false;
		};
		let tab = &self.tabs[at];
		let (space, lone, floats) =
			(tab.space, tab.root == Node::Leaf(pane), tab.pip(pane).is_some());
		let label = TabLabel { name: tab.name.clone(), color: tab.color };
		let mut home = Some(tab.id);
		let mut kept = None;
		tracing::debug!(id = pane, space, "pane parked");
		if lone {
			if !self.hand_over_pips(at, pane, pip::OVER_PARKED) && !self.promote_terminal_glimpse(at) {
				self.remove_tab(at);
				home = None;
				// The tab closed with it: a tab of its own gets its name back.
				kept = (label != TabLabel::default()).then_some(label);
			}
		} else {
			if !floats {
				self.hand_over_pips(at, pane, pip::OVER_PARKED);
			}
			let tiles = self.detach(pane);
			self.part(at, pane, tiles, pip::OVER_PARKED);
		}
		let calling = self.calling(pane);
		if let Some(park) = self.park_mut(space) {
			park.push(pane, calling);
			if let Some(label) = kept {
				park.labels.push((pane, label));
			}
			park.homes.extend(home.map(|tab| (pane, tab)));
		}
		self.touch();
		true
	}

	/// Deals parked pane `pane` into the current tab where automatic
	/// placement says ([`Node::placement`]) and focuses it, marking it
	/// seen; a card of another session's deck moves to the current session. With
	/// no tab here, a tab on another host or a tab its block has to itself
	/// ([`Self::indivisible`]), or when it was alone in a tab the user named
	/// or colored ([`Park::labels`]), it gets a new tab of its own (that
	/// name and color back): in the current
	/// session, or (a program cannot move machines) in the session that
	/// parked it when the current one is on another host. A terminal block
	/// dealt while a Workplane shows lies on its plane instead
	/// ([`Self::lay`]). False when `pane` isn't parked.
	pub fn deal(&mut self, pane: u64) -> bool {
		let Some(from) = self.parked_in(pane) else {
			return false;
		};
		let plane = self.tab().and_then(|t| self.workplane_of(t.focus));
		if let Some(plane) = plane
			&& self.lay(pane, plane, None)
		{
			self.mark_read(pane);
			return true;
		}
		let label = self.park_mut(from).and_then(|park| park.remove(pane));
		let host = hosts::host_of(pane);
		let placement = self
			.tab()
			.filter(|_| label.is_none())
			.map(Tab::focused_leaf)
			.filter(|&leaf| hosts::host_of(leaf) == host && !self.indivisible(leaf))
			.map(|leaf| self.placement(leaf));
		tracing::debug!(id = pane, ?placement, "parked pane dealt");
		let placed = placement.is_some_and(|at| {
			let split = self.id_on(host);
			self.tab_mut().is_some_and(|tab| {
				tab.zoomed = false;
				tab.root.place(at, pane, split)
			})
		});
		if !placed {
			let space = if hosts::host_of(self.space) == host {
				self.space
			} else {
				from
			};
			let id = self.id_on(host);
			let mut tab = Tab::alone(id, space, pane);
			if let Some(label) = label {
				tab.name = label.name;
				tab.color = label.color;
			}
			self.push_tab(tab);
		}
		self.focus(pane);
		// Dealt on purpose, unlike a tab passed through: read at once.
		self.mark_read(pane);
		true
	}

	/// Deals parked pane `pane` to `place` on leaf `target` (of any tab on
	/// its host), where a pane dragged there lands ([`Self::move_pane`]): an
	/// edge splits `target` on that side, `Swap` gives it `target`'s slot and
	/// `PiPs` and parks `target` in its place, a corner floats it over
	/// `target`. It takes the tab's focus (`target` keeps it under a float).
	/// False, nothing changed, when `pane` isn't parked or `target` is no
	/// leaf on its host.
	pub(super) fn deal_onto(&mut self, pane: u64, target: u64, place: Place) -> bool {
		let host = hosts::host_of(pane);
		let Some(to) = self
			.tab_of(target)
			.filter(|&at| self.tabs[at].root.contains(target))
		else {
			return false;
		};
		if hosts::host_of(target) != host || !self.unpark(pane) {
			return false;
		}
		tracing::debug!(id = pane, target, ?place, "parked pane dealt onto a pane");
		let split = self.id_on(host);
		let calling = self.calling(target);
		let tab = &mut self.tabs[to];
		tab.zoomed = false;
		tab.focus = pane;
		match place {
			Place::Edge(dir) => {
				tab.root.insert(target, pane, split, dir);
			},
			Place::Float(_) => {
				tab.root.insert(target, pane, split, Dir::Right);
			},
			Place::Swap => {
				tab.root.replace(target, pane);
				layout::rebind(&mut tab.pips, target, pane);
				let (space, home) = (tab.space, tab.id);
				if let Some(park) = self.park_mut(space) {
					park.push(target, calling);
					park.homes.push((target, home));
				}
			},
		}
		// Dealt beside `target`, it floats out over it.
		if let Place::Float(corner) = place {
			self.float(pane, Some(target), Some(corner));
		}
		self.touch();
		true
	}

	/// Puts new block `id` in pane `target`'s slot of its tab's split tree
	/// (`target`'s `PiPs` follow it) and parks `target`, its program still
	/// running, until `id` closes: then `target` goes back into that slot
	/// ([`Self::uncover`]). `id` takes focus. A target that is no leaf of a
	/// tab on `id`'s host (a `PiP`, a parked or closed pane), or that has
	/// its tab to itself ([`Self::indivisible`]), gets `id` beside the
	/// focused pane instead.
	pub(super) fn open_over(&mut self, target: u64, id: u64) {
		let at = self.tab_of(target).filter(|&at| {
			hosts::host_of(target) == hosts::host_of(id)
				&& self.tabs[at].root.contains(target)
				&& !self.indivisible(target)
		});
		let Some(at) = at else {
			let focus = self.focus_id();
			self.open_beside(focus, id);
			return;
		};
		tracing::debug!(id, target, "block opened over a pane");
		let calling = self.calling(target);
		let tab = &mut self.tabs[at];
		tab.root.replace(target, id);
		layout::rebind(&mut tab.pips, target, id);
		tab.focus = id;
		let (space, home) = (tab.space, tab.id);
		if let Some(park) = self.park_mut(space) {
			park.push(target, calling);
			park.homes.push((target, home));
		}
		self.nav.covers.push((id, target));
		self.focus(id);
	}

	/// The pane block `id` was opened over ([`Self::open_over`]) and that
	/// waits under it, parked, until it closes (a phone's file page over the
	/// pane it came from).
	pub fn covered(&self, id: u64) -> Option<u64> {
		self
			.nav
			.covers
			.iter()
			.find(|&&(block, _)| block == id)
			.map(|&(_, under)| under)
	}

	/// Keeps block `id`, opened over a pane, as a tab of its own: the pane
	/// it covered goes back into its slot ([`Self::uncover`]) and `id`
	/// takes a new tab, focused. False, nothing changed, when it covers
	/// nothing any more.
	pub fn keep_over(&mut self, id: u64) -> bool {
		if self.covered(id).is_none() || !self.uncover(id) {
			return false;
		}
		tracing::debug!(id, "covering block kept as a tab");
		self.open_split(None, id, None);
		self.focus(id);
		self.touch();
		true
	}

	/// Block `id` was opened over a pane ([`Self::open_over`]) and still
	/// sits in a tab's split tree: puts that pane back into its slot, out
	/// of its deck, with `id`'s `PiPs` and the tab's focus when `id` had it;
	/// true then. False, the cover forgotten and nothing else changed, when
	/// that pane left the deck (dealt or closed) or `id` left the split tree
	/// (parked or floating): `id` then closes as any block does.
	pub(super) fn uncover(&mut self, id: u64) -> bool {
		let Some(at) = self.nav.covers.iter().position(|&(block, _)| block == id) else {
			return false;
		};
		let (_, under) = self.nav.covers.remove(at);
		let Some(at) = self
			.tab_of(id)
			.filter(|&at| self.tabs[at].root.contains(id))
		else {
			return false;
		};
		if !self.unpark(under) {
			return false;
		}
		tracing::debug!(id, pane = under, "covered pane back in its slot");
		let tab = &mut self.tabs[at];
		tab.root.replace(id, under);
		layout::rebind(&mut tab.pips, id, under);
		if tab.focus == id {
			tab.focus = under;
		}
		true
	}

	/// Gives every block opened over a pane of tab `index` (in its split
	/// tree) its slot back to the pane it covered ([`Self::uncover`]), the
	/// latest first so a block over a block over a pane unwinds to that
	/// pane. Returns those blocks, now in no tab: the caller ends them.
	pub(super) fn uncover_tab(&mut self, index: usize) -> Vec<u64> {
		let mut covering = Vec::new();
		while let Some(block) = self.tabs.get(index).and_then(|tab| {
			self
				.nav
				.covers
				.iter()
				.rev()
				.map(|&(block, _)| block)
				.find(|&block| tab.root.contains(block))
		}) {
			if self.uncover(block) {
				covering.push(block);
			}
		}
		covering
	}

	/// Moves parked pane `pane` from stack 1 to the tail of its deck's
	/// stack 2 when `alert` calls for attention (anything but a bell); a
	/// card already in stack 2 keeps its place.
	pub(crate) fn call_parked(&mut self, pane: u64, alert: Alert) {
		if !alert.is_calling() {
			return;
		}
		for space in &mut self.spaces {
			if space.park.call(pane) {
				tracing::debug!(id = pane, space = space.id, "parked pane calling");
				return;
			}
		}
	}

	/// Keeps host `host`'s decks to panes that exist and sit in no tab, each
	/// in one place (an adopted structure).
	pub(super) fn settle_parks(&mut self, host: hosts::HostId) {
		let known: HashSet<u64> = self.panes.iter().map(|p| p.id).collect();
		let mut placed: HashSet<u64> = self.tabs.iter().flat_map(Tab::blocks).collect();
		for space in self
			.spaces
			.iter_mut()
			.filter(|s| hosts::host_of(s.id) == host)
		{
			space
				.park
				.retain(|id| known.contains(&id) && placed.insert(id));
		}
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{
		layout::{Axis, Corner, Dir, Floor, Rect},
		settings::Settings,
	};

	/// A session whose shells never start (no wake).
	fn session() -> Session {
		Session::new(Settings::default(), PathBuf::from("/tmp"), true)
	}

	/// The window wants its parked panes' screens right after those of the
	/// tab it shows (their cards show them), ahead of its other tabs'; a
	/// session it does not show, its tabs' then its deck's.
	#[test]
	fn parked_panes_screens_follow_the_shown_tabs() {
		let mut s = session();
		let home = s.space;
		let behind = s.focus_id().expect("a pane");
		s.new_tab();
		let shown = s.focus_id().expect("a tab's pane");
		let mut parked = Vec::new();
		for _ in 0..3 {
			s.split(Axis::Row);
			parked.push(s.focus_id().expect("a split"));
		}
		for &pane in &parked {
			assert!(s.park_pane(pane));
		}
		s.record(parked[0], Alert::Waiting, String::from("Allow edit?"));
		s.new_space(None);
		let away = s.focus_id().expect("a session's pane");
		s.split(Axis::Row);
		let away_parked = s.focus_id().expect("a split");
		assert!(s.park_pane(away_parked));
		s.switch_space(home);
		let (order, on_screen) = s.sync_order();
		assert_eq!(order, [shown, parked[0], parked[2], parked[1], behind, away, away_parked]);
		assert_eq!(on_screen, 1);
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
	fn parking_a_split_pane_collapses_its_split_and_keeps_its_program() {
		let (mut s, a, b) = two();
		assert!(s.park_pane(b));
		let tab = s.tab().expect("the tab stays");
		assert_eq!(tab.root, Node::Leaf(a));
		assert_eq!(s.focus_id(), Some(a), "the heir takes focus");
		assert!(s.pane(b).is_some(), "parking never ends a pane");
		assert_eq!(s.tab_of(b), None);
		assert_eq!(s.park().quiet, [b]);
		assert_eq!(s.pane_space(b), Some(s.space));
		assert!(!s.park_pane(b), "already parked");
		assert!(!s.park_pane(u64::MAX), "unknown");
	}

	#[test]
	fn a_parked_owners_pips_stay_in_the_tab() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		assert!(s.float(c, Some(b), Some(Corner::TopLeft)));
		assert!(s.park_pane(b));
		assert_eq!(s.pip(c).map(|p| p.owner), Some(a), "the heir takes its PiP");
		assert!(!s.parked(c));
		// The tab's last leaf: its PiP lands as the tab's pane instead.
		assert!(s.park_pane(a));
		let tab = s.tab().expect("the landed PiP keeps the tab");
		assert_eq!(tab.root, Node::Leaf(c));
		assert!(tab.pips.is_empty());
		assert_eq!(s.focus_id(), Some(c));
		assert_eq!(s.park().quiet, [b, a]);
	}

	#[test]
	fn parking_a_tabs_only_pane_closes_the_tab_and_shows_a_neighbor() {
		let (mut s, a, b) = two();
		s.new_tab();
		let c = s.focus_id().expect("the second tab's pane");
		assert!(s.park_pane(c));
		assert_eq!(s.tabs.len(), 1);
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![a, b]));
		assert_eq!(s.focus_id(), Some(b));
		// A session's last tab: the session stays, empty.
		let other = s.new_space(None);
		let d = s.focus_id().expect("the new session's pane");
		assert!(s.park_pane(d));
		assert_eq!(s.space, other);
		assert!(s.tab().is_none());
		assert!(s.pane(d).is_some());
		assert_eq!(s.park().quiet, [d]);
	}

	#[test]
	fn the_deck_deals_quiet_cards_oldest_first_then_calling_ones() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		for pane in [a, b, c] {
			assert!(s.park_pane(pane));
		}
		assert_eq!(s.park().quiet, [a, b, c]);
		assert_eq!(s.park().first(), Some(a));
		s.record(a, Alert::Waiting, String::from("Allow edit?"));
		assert_eq!(s.park().cards().collect::<Vec<_>>(), [b, c, a]);
		assert_eq!(s.park().first(), Some(b));
		assert!(s.deal(b));
		assert!(s.deal(c));
		assert_eq!(s.park().first(), Some(a), "stack 1 empty: stack 2's head");
		assert_eq!(s.park().len(), 1);
	}

	#[test]
	fn a_calling_alert_moves_a_quiet_card_to_calling_for_good() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		for pane in [a, b] {
			assert!(s.park_pane(pane));
		}
		s.record(a, Alert::Bell, String::new());
		assert_eq!(s.park().quiet, [a, b], "a bell does not call");
		s.record(b, Alert::Waiting, String::from("Allow edit?"));
		s.record(a, Alert::Done(1), String::from("cargo test · exit 1"));
		assert_eq!(s.park().calling, [b, a]);
		assert!(s.park().quiet.is_empty());
		s.record(b, Alert::Finished, String::new());
		assert_eq!(s.park().calling, [b, a], "a calling card keeps its place");
		s.clear_inbox();
		assert_eq!(s.pane(b).and_then(|p| p.signals.alert), None);
		assert_eq!(s.park().calling, [b, a], "seen, it stays in stack 2");
		assert!(s.park().calls(b));
	}

	/// With cards kept to their own tabs, one shows over the tab it was
	/// parked out of alone, one that needs you too; over every tab once that
	/// tab closes or goes to another session.
	#[test]
	fn a_card_kept_to_its_tab_shows_over_that_tab_until_it_is_gone() {
		let (mut s, _, b) = two();
		let home = s.tab().expect("a tab").id;
		s.new_tab();
		let other = s.tab().expect("a second tab").id;
		assert!(s.park_pane(b), "parked from a tab not shown");
		assert!(s.piled(b), "every tab shows every card by default");

		s.settings.park_pile_scope = PileScope::OwnTab;
		assert_eq!(s.home_tab(b), Some(home));
		assert!(!s.piled(b));
		s.record(b, Alert::Waiting, String::from("Allow edit?"));
		assert!(s.park().calls(b) && !s.piled(b), "one that needs you stays on its tab");
		let at = |s: &Session, id| s.tabs.iter().position(|t| t.id == id).expect("open");
		s.select_tab(at(&s, home));
		assert!(s.piled(b));

		// Its tab in another session: the card stays in the deck it is in.
		let space = s.space;
		let away = s.new_space(None);
		s.switch_space(space);
		assert!(s.move_tab_to_space(home, away));
		s.switch_space(space);
		assert_eq!((s.home_tab(b), s.parked_in(b)), (None, Some(space)));
		s.select_tab(at(&s, other));
		assert!(s.piled(b), "its tab left the session");
		assert!(s.move_tab_to_space(home, space));
		s.switch_space(space);
		s.select_tab(at(&s, other));
		assert!(!s.piled(b), "its tab is back");

		s.close_tab(at(&s, home));
		assert!(s.pane(b).is_some(), "closing its tab leaves its program running");
		assert!(s.piled(b), "its tab closed");
		assert!(s.deal(b));
		assert_eq!(s.tab().map(|t| t.id), Some(other), "it comes back in the current tab");
		assert!(s.park().homes.is_empty());
	}

	/// A pane alone in its tab closes the tab as it parks, so its card has
	/// none to stay on; one parked by a swap or a block opened over it does.
	#[test]
	fn every_way_of_parking_gives_a_card_its_tab() {
		let (mut s, a, b) = two();
		s.settings.park_pile_scope = PileScope::OwnTab;
		let home = s.tab().expect("a tab").id;
		s.new_tab();
		let lone = s.focus_id().expect("the second tab's pane");
		assert!(s.park_pane(lone));
		assert_eq!(s.home_tab(lone), None);
		assert!(s.piled(lone));
		s.new_tab();
		assert!(s.piled(lone), "a card without a tab shows over them all");

		assert!(s.move_pane(lone, a, Place::Swap));
		assert_eq!((s.home_tab(a), s.home_tab(lone)), (Some(home), None));
		s.split(Axis::Row);
		let over = s.focus_id().expect("a split");
		s.detach(over);
		s.open_over(b, over);
		assert_eq!(s.home_tab(b), Some(home));
	}

	/// A pane dragged to another tab's pile stays with that tab; one whose
	/// own tab closed as it parked still shows over every tab.
	#[test]
	fn a_card_dropped_on_another_tabs_pile_stays_there() {
		let (mut s, _, b) = two();
		s.settings.park_pile_scope = PileScope::OwnTab;
		s.new_tab();
		let other = s.tab().expect("a second tab").id;
		assert!(s.park_pane(b));
		assert!(!s.piled(b));
		assert!(s.home_here(b));
		assert_eq!((s.home_tab(b), s.piled(b)), (Some(other), true));

		s.new_tab();
		let lone = s.focus_id().expect("the third tab's pane");
		assert!(s.park_pane(lone));
		assert!(!s.home_here(lone));
		s.new_tab();
		assert!(s.piled(lone));
	}

	/// Decks saved before cards knew their tabs show over every tab.
	#[test]
	fn a_card_saved_without_its_tab_shows_over_every_tab() {
		let (mut s, _, b) = two();
		s.settings.park_pile_scope = PileScope::OwnTab;
		assert!(s.park_pane(b));
		let json = serde_json::to_string(s.park()).expect("serializes");
		assert_eq!(&serde_json::from_str::<Park>(&json).expect("deserializes"), s.park());
		let home = s.tab().expect("a tab").id;
		let remote = s.park().filter_map(|id| Some(id + 1000));
		assert_eq!(remote.homes, [(b + 1000, home + 1000)], "a host's ids, tabs' too");
		let space = s.space;
		*s.park_mut(space).expect("a deck") =
			serde_json::from_str(&format!(r#"{{"quiet":[{b}]}}"#)).expect("an older deck");
		s.new_tab();
		assert!(s.piled(b));
	}

	#[test]
	fn a_pane_already_calling_parks_into_calling() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		s.record(a, Alert::Exited(130), String::from("exit 130 · /tmp"));
		s.record(b, Alert::Bell, String::new());
		assert!(s.park_pane(a));
		assert!(s.park_pane(b));
		assert_eq!(s.park().quiet, [b]);
		assert_eq!(s.park().calling, [a]);
	}

	#[test]
	fn dealing_splits_the_largest_block_and_focuses_the_card_seen() {
		let (mut s, a, b) = two();
		let home = s.space;
		assert!(s.park_pane(a));
		s.record(a, Alert::Waiting, String::from("Allow edit?"));
		s.split(Axis::Column);
		let c = s.focus_id().expect("a pane below");
		s.stage_size = stencil_math::Size::new(2560.0, 800.0);
		s.resize_pane(c, Dir::Down, 0.25, Floor::NONE);
		s.tab_mut().expect("a tab").zoomed = true;
		assert!(s.deal(a));
		let tab = s.tab().expect("the tab stays");
		assert!(!tab.zoomed, "dealing exposes the full layout");
		assert_eq!(tab.root.layout(crate::layout::FULL).0, [
			(b, Rect { x: 0.0, y: 0.0, w: 0.5, h: 0.75 }),
			(a, Rect { x: 0.5, y: 0.0, w: 0.5, h: 0.75 }),
			(c, Rect { x: 0.0, y: 0.75, w: 1.0, h: 0.25 }),
		]);
		assert_eq!(s.focus_id(), Some(a));
		assert_eq!(s.pane(a).and_then(|p| p.signals.alert), None);
		assert!(s.inbox.entries().iter().all(|e| e.pane != a));
		assert!(s.park().is_empty());
		assert!(!s.deal(a), "no longer parked");
		// Another session's card, into a session with no tab: a tab of its
		// own there.
		assert!(s.park_pane(b));
		let other = s.new_space(None);
		let d = s.focus_id().expect("the new session's pane");
		assert!(s.park_pane(d));
		assert!(s.deal(b));
		let tab = s.tab().expect("a tab of its own");
		assert_eq!((tab.space, tab.root.leaves()), (other, vec![b]));
		assert_eq!(s.focus_id(), Some(b));
		assert!(s.park_of(home).is_some_and(Park::is_empty));
		assert!(s.deal(d));
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![b, d]));
	}

	#[test]
	fn a_card_dragged_onto_a_pane_lands_where_a_dragged_pane_would() {
		let (mut s, a, b) = two();
		s.split(Axis::Row);
		let c = s.focus_id().expect("third");
		s.split(Axis::Row);
		let d = s.focus_id().expect("fourth");
		assert!(s.float(d, Some(b), Some(Corner::TopLeft)));
		assert!(s.park_pane(c));
		assert!(s.move_pane(c, a, Place::Edge(Dir::Left)));
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![c, a, b]));
		assert_eq!(s.focus_id(), Some(c));
		assert!(!s.parked(c));

		// A swap takes the target's slot and PiPs and parks the target.
		assert!(s.park_pane(c));
		assert!(s.move_pane(c, b, Place::Swap));
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![a, c]));
		assert_eq!(s.pip(d).map(|p| p.owner), Some(c));
		assert_eq!(s.park().cards().collect::<Vec<_>>(), [b]);
		assert_eq!(s.focus_id(), Some(c));

		// A corner floats it over the target, which keeps the focus.
		assert!(s.move_pane(b, a, Place::Float(Corner::TopRight)));
		let pip = s.pip(b).expect("floats");
		assert_eq!((pip.owner, pip.corner), (a, Corner::TopRight));
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![a, c]));
		assert_eq!(s.focus_id(), Some(a));
		assert!(s.park().is_empty());

		// Onto a tab or a session, as a dragged pane goes there.
		assert!(s.park_pane(b));
		let first = s.nav.active;
		s.new_tab();
		assert!(s.move_pane_to_tab(b, first));
		assert_eq!(s.tabs[first].root.leaves(), [a, b, c]);
		assert!(s.park_pane(b));
		let space = s.space;
		let tabs = s.tabs.len();
		assert!(s.move_pane_to_space(b, space));
		assert_eq!(s.tabs.len(), tabs + 1);
		assert_eq!(s.tabs.last().map(|t| t.root.leaves()), Some(vec![b]));
		assert!(s.park().is_empty());

		// Nothing lands on a PiP.
		assert!(s.park_pane(b));
		assert!(!s.move_pane(b, d, Place::Swap));
		assert!(s.parked(b));
	}

	#[test]
	fn jumping_to_a_parked_pane_deals_it_back() {
		let (mut s, a, b) = two();
		assert!(s.park_pane(a));
		s.focus(a);
		assert!(!s.parked(a));
		assert_eq!(s.focus_id(), Some(a));
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![b, a]));
	}

	#[test]
	fn specs_name_parked_panes_after_those_in_tabs() {
		let (mut s, a, b) = two();
		s.new_tab();
		let c = s.focus_id().expect("the second tab's pane");
		for (pane, title) in [(a, "logs"), (b, "logs"), (c, "shell")] {
			s.pane_mut(pane).expect("pane").title = String::from(title);
		}
		assert!(s.park_pane(a));
		assert_eq!(s.resolve(&a.to_string()), Some(a), "an id names a parked pane");
		assert_eq!(s.resolve("logs"), Some(b), "a pane in a tab before a parked one");
		assert!(s.park_pane(b));
		assert_eq!(s.resolve("LOGS"), Some(a), "parked panes answer to their names");
	}

	#[test]
	fn rescuing_orphans_leaves_parked_panes_alone() {
		let (mut s, _, b) = two();
		assert!(s.park_pane(b));
		s.rescue_orphans(hosts::LOCAL, None);
		assert!(s.parked(b));
		assert!(!s.is_pip(b));
		assert!(s.tabs.iter().all(|t| t.pips.is_empty()));
	}

	#[test]
	fn closing_a_parked_pane_or_its_session_ends_it() {
		let (mut s, a, b) = two();
		assert!(s.park_pane(b));
		s.close_pane(b);
		assert!(s.pane(b).is_none());
		assert!(s.park().is_empty());
		let other = s.new_space(None);
		s.split(Axis::Row);
		let d = s.focus_id().expect("a second pane");
		assert!(s.park_pane(d));
		s.close_space(other);
		assert!(s.pane(d).is_none(), "closing its session ends a parked pane");
		assert!(!s.parked(d));
		assert!(s.pane(a).is_some());
	}
	/// Park pane / Parked panes round-trips a named, colored tab: its lone
	/// pane comes back as that tab, not split into the focused one.
	#[test]
	fn a_named_tabs_lone_pane_deals_back_as_that_tab() {
		let (mut s, ..) = two();
		s.new_tab();
		let lone = s.focus_id().expect("the second tab's pane");
		s.rename_tab(Some("build-logs"));
		s.tab_mut().expect("tab").color = Some(TabColor::Green);
		let tabs = s.tabs.len();
		assert!(s.park_pane(lone));
		assert_eq!(s.tabs.len(), tabs - 1, "its tab closed with it");
		let json = serde_json::to_string(s.park()).expect("serializes");
		let restored: Park = serde_json::from_str(&json).expect("deserializes");
		assert_eq!(&restored, s.park(), "the label survives a save");
		assert!(s.deal(lone));
		assert_eq!(s.tabs.len(), tabs, "it came back as a tab of its own");
		let tab = s.tab().expect("its tab");
		assert_eq!(tab.root, Node::Leaf(lone));
		assert_eq!(tab.name.as_deref(), Some("build-logs"));
		assert_eq!(tab.color, Some(TabColor::Green));
		assert!(s.park().labels.is_empty());
	}

	#[test]
	fn park_index_stays_in_sync_across_serde_and_mutations() {
		let mut park = Park::default();
		park.push(10, false);
		park.push(20, true);
		assert!(park.holds(10) && !park.calls(10));
		assert!(park.holds(20) && park.calls(20));
		assert!(!park.holds(30));

		let json = serde_json::to_string(&park).expect("serializes");
		let mut restored: Park = serde_json::from_str(&json).expect("deserializes");
		assert_eq!(restored, park);
		assert!(restored.holds(10) && !restored.calls(10));
		assert!(restored.holds(20) && restored.calls(20));

		assert!(restored.call(10));
		assert!(!restored.call(10), "already calling");
		assert!(restored.calls(10));

		let mapped = restored.filter_map(|id| (id != 20).then_some(id + 1));
		assert!(mapped.holds(11) && mapped.calls(11));
		assert!(!mapped.holds(21));

		restored.remove(10);
		assert!(!restored.holds(10));
		assert!(restored.holds(20));
		restored.retain(|_| false);
		assert!(restored.is_empty() && !restored.holds(20));
	}
}
