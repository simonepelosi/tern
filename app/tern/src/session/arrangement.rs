//! Declarative tab building, grouping, tree inspection and arrangement undo.

use std::{
	collections::{HashMap, HashSet},
	path::{Path, PathBuf},
};

use super::{Launch, Pane, Park, Session, Tab, TabColor, hosts};
use crate::layout::{Axis, Corner, Dir, Floor, Node, Split};

/// A declarative tab tree, with launch descriptions at its leaves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabSpec {
	/// The directory inherited by descendants.
	pub cwd:    Option<PathBuf>,
	/// The tab's explicit title.
	pub name:   Option<String>,
	/// Which side the second subtree occupies.
	pub split:  Option<Dir>,
	/// The first subtree's share.
	pub ratio:  Option<f32>,
	/// What a leaf runs.
	pub launch: Launch,
	/// Whether a leaf's pane takes the focus once the tab is built, in place
	/// of the last pane opened; the first such leaf wins.
	pub focus:  bool,
	/// The first and second subtrees.
	pub sides:  Option<Box<(Self, Self)>>,
}

/// A pane or split, the split carrying its divider's id.
#[derive(Clone, Debug, PartialEq)]
pub enum TabTree {
	/// One tiled pane.
	Pane(u64),
	/// Two subtrees sharing an area.
	Split {
		/// The split's id; opening or closing panes may renumber it.
		id:    u64,
		/// Side-by-side or stacked.
		axis:  Axis,
		/// The left/top subtree's share.
		ratio: f32,
		/// The left/top subtree.
		a:     Box<Self>,
		/// The right/bottom subtree.
		b:     Box<Self>,
	},
}

impl TabTree {
	fn of(node: &Node) -> Self {
		match node {
			Node::Leaf(id) => Self::Pane(*id),
			Node::Split(s) => Self::Split {
				id:    s.id,
				axis:  s.axis,
				ratio: s.ratio,
				a:     Box::new(Self::of(&s.a)),
				b:     Box::new(Self::of(&s.b)),
			},
		}
	}

	/// The compact split-tree line used in Carly's window outline.
	pub fn outline(&self) -> String {
		match self {
			Self::Pane(id) => id.to_string(),
			Self::Split { axis, a, b, .. } => {
				let child = |t: &Self| match t {
					Self::Pane(_) => t.outline(),
					Self::Split { .. } => format!("({})", t.outline()),
				};
				format!("{} {} {}", child(a), if *axis == Axis::Row { "|" } else { "/" }, child(b))
			},
		}
	}
}

/// A floating pane and the leaf it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Float {
	/// The floating block.
	pub pane:   u64,
	/// Its tiled owner.
	pub over:   u64,
	/// Its corner over the owner.
	pub corner: Corner,
}

/// A tab's split tree, floats, zoom and focused block.
#[derive(Clone, Debug, PartialEq)]
pub struct TabLayout {
	/// The tab id.
	pub tab:    u64,
	/// Its tiled blocks.
	pub root:   TabTree,
	/// Its floating blocks.
	pub floats: Vec<Float>,
	/// Whether the focused leaf fills the tab.
	pub zoomed: bool,
	/// Its focused block.
	pub focus:  u64,
}

/// The shown window state held around a non-revealing caller operation.
#[cfg(native)]
pub struct Shown {
	space:        u64,
	tab:          Option<u64>,
	focus:        Option<u64>,
	zoomed:       bool,
	events:       usize,
	plugin_focus: Option<u64>,
	plugin_zoom:  Vec<u64>,
	previous:     Option<u64>,
	recent:       Option<u64>,
}

#[cfg(native)]
impl Shown {
	/// Captures shown focus and its event bookkeeping without marking a block
	/// seen.
	pub(crate) fn capture(s: &Session) -> Self {
		Self {
			space:        s.space,
			tab:          s.tab().map(|t| t.id),
			focus:        s.focus_id(),
			zoomed:       s.tab().is_some_and(|t| t.zoomed),
			events:       s.plugin.events.len(),
			plugin_focus: s.plugin.focus,
			plugin_zoom:  s.plugin.zoomed.clone(),
			previous:     s.nav.previous_tab,
			recent:       s.nav.recent.get(&s.space).copied(),
		}
	}

	/// Restores the shown tab, discarding transient focus events from the edit.
	pub(crate) fn restore(self, s: &mut Session) {
		s.space = self.space;
		if self.tab.is_none() {
			s.nav.active = s.tabs.len();
		} else if let Some(at) = self
			.tab
			.and_then(|id| s.tab_index(id))
			.filter(|at| s.tabs[*at].space == self.space)
		{
			s.nav.active = at;
			let tab = &mut s.tabs[at];
			if let Some(focus) = self.focus.filter(|id| tab.holds(*id)) {
				tab.focus = focus;
				tab.zoomed = self.zoomed;
			}
		} else if let Some(at) = s.tabs.iter().position(|t| t.space == self.space) {
			s.nav.active = at;
		} else {
			s.nav.active = s.tabs.len();
		}
		let mut at = 0;
		s.plugin.events.retain(|event| {
			let keep = at < self.events
				|| !matches!(
					event,
					crate::plugins::Event::Focus { .. } | crate::plugins::Event::ZoomChanged { .. }
				);
			at += 1;
			keep
		});
		s.plugin.zoomed = self.plugin_zoom;
		s.note_zoom();
		let focus = s.tab().map(|t| (t.focus, t.id));
		s.plugin.focus = focus.map(|(pane, _)| pane);
		if s.plugin.focus != self.plugin_focus
			&& let Some((pane, tab)) = focus
		{
			s.plugin
				.events
				.push(crate::plugins::Event::Focus { pane, tab });
		}
		s.nav.shown_tab = s.tab().map(|t| t.id);
		s.nav.previous_tab = self.previous;
		if let Some(tab) = self.recent {
			s.nav.recent.insert(self.space, tab);
		} else {
			s.nav.recent.remove(&self.space);
		}
		s.note_host_space();
	}
}

/// A restorable arrangement that never owns or restarts programs.
#[derive(Clone, Debug, PartialEq)]
pub struct Arrangement {
	tabs:   Vec<Tab>,
	/// Each session's id, name, color, tab sharing that name and deck.
	spaces: Vec<(u64, String, Option<TabColor>, Option<u64>, Park)>,
	/// Every block in a tab or a deck.
	panes:  HashSet<u64>,
}

/// A declarative regrouping of one session's tabs.
#[derive(Clone, Debug, Default)]
pub struct Arrange {
	/// The destination session (default the current one).
	pub session: Option<u64>,
	/// Groups in the desired tab order.
	pub tabs:    Vec<TabGroup>,
	/// Where blocks not named by a group go.
	pub rest:    Rest,
}

/// One destination tab and the blocks to bring into it.
#[derive(Clone, Debug, Default)]
pub struct TabGroup {
	/// A tab to reuse (otherwise choose the one holding most of its blocks).
	pub tab:    Option<u64>,
	/// Its new name (absent: keep it; blank: the pane's label).
	pub name:   Option<String>,
	/// Its new color (absent: keep it).
	pub color:  Option<TabColor>,
	/// Blocks to move; empty means a rename-only group.
	pub blocks: Vec<u64>,
	/// How to lay out the resulting tab (absent: keep its existing splits).
	pub split:  Option<Grouping>,
}

/// How a group lays out its blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grouping {
	/// Equal-width columns.
	Columns,
	/// Equal-height rows.
	Rows,
	/// Balanced alternating splits.
	Grid,
}

/// Where blocks omitted from all groups go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rest {
	/// Leave them in their current tabs.
	#[default]
	Keep,
	/// Bring them into a final tab named Other.
	Last,
}

/// The resulting tab list after a declarative regrouping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arranged {
	/// Tabs in their session order.
	pub tabs: Vec<TabArrangement>,
}

/// One resulting tab, suitable for a model-visible answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabArrangement {
	/// The tab id.
	pub id:       u64,
	/// Its one-based position.
	pub position: usize,
	/// Its displayed title.
	pub name:     String,
	/// Its blocks in reading order.
	pub blocks:   Vec<u64>,
}

impl Session {
	/// The one-based position of tab `id` in its session.
	pub fn tab_number(&self, id: u64) -> Option<usize> {
		let tab = self.tab_by_id(id)?;
		self
			.tabs
			.iter()
			.filter(|t| t.space == tab.space)
			.position(|t| t.id == id)
			.map(|n| n + 1)
	}

	/// Finds a one-based tab position, then title words, within `space`.
	pub fn find_tab(&self, spec: &str, space: u64) -> Option<u64> {
		let mut tabs = self.tabs.iter().filter(|t| t.space == space);
		let spec = spec.trim();
		if let Ok(n) = spec.parse::<usize>() {
			return n.checked_sub(1).and_then(|n| tabs.nth(n)).map(|t| t.id);
		}
		let word = spec.to_lowercase();
		tabs
			.into_iter()
			.find(|t| self.tab_title(t).to_lowercase().contains(&word))
			.map(|t| t.id)
	}

	/// Why no tab of session `space` answers `spec` (a tab id, a
	/// [`Self::find_tab`] spec), for an error a script or Carly retries
	/// from: the tab holding `spec` when it is a block's id, the session of
	/// the tab it names when that is another, else the session's tabs.
	pub fn no_tab(&self, spec: &str, space: u64) -> String {
		let why = stencil_i18n::tr!(
			"cli.session_arrangement.unknown_tab_in_session",
			spec = stencil_i18n::Arg::display(&spec),
			space = stencil_i18n::Arg::display(&space),
		);
		let id = spec.trim().parse::<u64>().ok();
		if let Some(at) = id.and_then(|id| self.tab_of(id)) {
			return stencil_i18n::tr!(
				"cli.session_arrangement.is_a_block_in_tab",
				why = stencil_i18n::Arg::display(&why),
				spec = stencil_i18n::Arg::display(&spec),
				value_3 = stencil_i18n::Arg::display(&(self.tabs[at].id)),
			);
		}
		if let Some(tab) = id.and_then(|id| self.tab_by_id(id)) {
			return stencil_i18n::tr!(
				"cli.session_arrangement.it_is_a_tab_of_session",
				why = stencil_i18n::Arg::display(&why),
				value_2 = stencil_i18n::Arg::display(&tab.space),
			);
		}
		let tabs = self
			.tabs
			.iter()
			.filter(|t| t.space == space)
			.enumerate()
			.map(|(n, t)| format!("{} [{}] \"{}\"", n + 1, t.id, self.tab_title(t)))
			.collect::<Vec<_>>();
		stencil_i18n::tr!(
			"cli.session_arrangement.its_tabs",
			why = stencil_i18n::Arg::display(&why),
			value_2 = stencil_i18n::Arg::display(&(tabs.join(", "))),
		)
	}

	/// Why no open or parked block answers `spec` ([`Self::resolve`]), for
	/// an error a script or Carly retries from: the blocks of the tab whose
	/// id `spec` is, since a window outline lists tab ids beside block ids.
	pub fn no_block(&self, spec: &str) -> String {
		let why = stencil_i18n::tr!(
			"cli.session_arrangement.unknown_block",
			spec = stencil_i18n::Arg::display(&spec),
		);
		let Some(tab) = spec
			.trim()
			.parse::<u64>()
			.ok()
			.and_then(|id| self.tab_by_id(id))
		else {
			return why;
		};
		let blocks = tab.blocks().iter().map(u64::to_string).collect::<Vec<_>>();
		stencil_i18n::tr!(
			"cli.session_arrangement.is_a_tab_holding_blocks",
			why = stencil_i18n::Arg::display(&why),
			spec = stencil_i18n::Arg::display(&spec),
			value_3 = stencil_i18n::Arg::display(&(blocks.join(", "))),
		)
	}

	/// Finds a session by id, exact name, then case-insensitive name.
	pub fn find_space(&self, spec: &str) -> Option<u64> {
		let spec = spec.trim();
		spec
			.parse::<u64>()
			.ok()
			.filter(|id| self.space_of(*id).is_some())
			.or_else(|| self.spaces.iter().find(|s| s.name == spec).map(|s| s.id))
			.or_else(|| {
				self
					.spaces
					.iter()
					.find(|s| {
						s.name
							.chars()
							.flat_map(char::to_lowercase)
							.eq(spec.chars().flat_map(char::to_lowercase))
					})
					.map(|s| s.id)
			})
	}

	/// Reads tab `id`'s tree, each split with its id.
	pub fn tree(&self, id: u64) -> Option<TabLayout> {
		let tab = self.tab_by_id(id)?;
		Some(TabLayout {
			tab:    id,
			root:   TabTree::of(&tab.root),
			zoomed: tab.zoomed,
			focus:  tab.focus,
			floats: tab
				.pips
				.iter()
				.map(|p| Float { pane: p.pane, over: p.owner, corner: p.corner })
				.collect(),
		})
	}

	/// Captures every tab's arrangement, session names and parked panes, not
	/// programs or shown focus.
	pub fn snapshot(&self) -> Arrangement {
		Arrangement {
			tabs:   self.tabs.clone(),
			spaces: self
				.spaces
				.iter()
				.map(|s| (s.id, s.name.clone(), s.color, s.shared_tab, s.park.clone()))
				.collect(),
			panes:  self.placed(),
		}
	}

	/// Every block in a tab or a deck.
	fn placed(&self) -> HashSet<u64> {
		self
			.tabs
			.iter()
			.flat_map(Tab::blocks)
			.chain(self.spaces.iter().flat_map(|s| s.park.cards()))
			.collect()
	}

	/// Restores layout if the blocks and sessions still exist, keeping the shown
	/// block. Decks come back too; a session opened since loses its parked
	/// panes to where the snapshot had them.
	pub fn restore(&mut self, snap: &Arrangement) -> Result<(), &'static str> {
		if self.placed() != snap.panes {
			return Err("blocks opened or closed since");
		}
		if snap
			.spaces
			.iter()
			.any(|(id, ..)| self.space_of(*id).is_none())
		{
			return Err("sessions closed since");
		}
		let shown = self.tab().map(|t| t.id);
		let focus = self.focus_id();
		self.arrangement_events(&snap.tabs);
		self.tabs.clone_from(&snap.tabs);
		for space in &mut self.spaces {
			match snap.spaces.iter().find(|(id, ..)| *id == space.id) {
				Some((_, name, color, shared_tab, park)) => {
					space.name.clone_from(name);
					space.color = *color;
					space.shared_tab = *shared_tab;
					space.park.clone_from(park);
				},
				None => space.park = Park::default(),
			}
		}
		let at = focus
			.and_then(|id| self.tab_of(id))
			.or_else(|| {
				shown.and_then(|id| {
					self
						.tabs
						.iter()
						.position(|t| t.id == id && t.space == self.space)
				})
			})
			.or_else(|| self.tabs.iter().position(|t| t.space == self.space));
		if let Some(at) = at {
			self.nav.active = at;
			self.space = self.tabs[at].space;
			if let Some(focus) = focus {
				self.tabs[at].focus = focus;
			}
		}
		self.touch();
		Ok(())
	}

	fn arrangement_events(&mut self, next: &[Tab]) {
		for tab in &self.tabs {
			if !next.iter().any(|t| t.id == tab.id) {
				self
					.plugin
					.events
					.push(crate::plugins::Event::TabClosed { tab: tab.id });
			}
		}
		for tab in next {
			if !self.tabs.iter().any(|t| t.id == tab.id) {
				self
					.plugin
					.events
					.push(crate::plugins::Event::TabCreated { tab: tab.id });
			}
		}
	}

	/// Builds a tab from a Rust split specification, returning any launches that
	/// failed. The pane of the leaf that asks for it ([`TabSpec::focus`]) has
	/// the focus, else the last one opened.
	pub fn build_tab(&mut self, space: u64, spec: &TabSpec) -> (Option<u64>, Vec<String>) {
		if self.space_of(space).is_none() {
			return (None, vec![
				stencil_i18n::tr!("cli.session_arrangement.unknown_session").into_owned(),
			]);
		}
		let old_space = self.space;
		self.space = space;
		let first = spec.leaf(None);
		let what = describe(&first);
		let pane = self.new_tab_with(first);
		self.space = old_space;
		let Some(pane) = pane else {
			return (None, vec![what]);
		};
		let mut missing = Vec::new();
		let focus = self.fill_spec(spec, pane, None, &mut missing);
		let tab = self.tab_of(pane).map(|at| self.tabs[at].id);
		if let Some(tab) = tab {
			self.name_tab(tab, spec.name.as_deref());
		}
		if let Some(focus) = focus {
			self.focus(focus);
		}
		(tab, missing)
	}

	/// Splits `pane` into `spec`'s subtrees; returns the pane of the first
	/// leaf that asks for the focus.
	fn fill_spec(
		&mut self,
		spec: &TabSpec,
		pane: u64,
		cwd: Option<&Path>,
		missing: &mut Vec<String>,
	) -> Option<u64> {
		let cwd = spec.cwd.as_deref().or(cwd);
		let Some(sides) = &spec.sides else {
			return spec.focus.then_some(pane);
		};
		let launch = sides.1.leaf(cwd);
		let what = describe(&launch);
		let side = spec.split.unwrap_or(Dir::Right);
		let other = self.split_at(pane, side, launch);
		// Record the new divider before either subtree introduces more splits.
		let divider = self
			.tab_of(pane)
			.and_then(|at| parent(&self.tabs[at].root, pane));
		if let (Some(divider), Some(ratio)) = (divider, spec.ratio)
			&& let Some(at) = self.tab_of(pane)
		{
			let ratio = if matches!(side, Dir::Left | Dir::Up) {
				1.0 - ratio
			} else {
				ratio
			};
			self.tabs[at].root.set_ratio(divider, ratio, Floor::NONE);
		}
		let first = self.fill_spec(&sides.0, pane, cwd, missing);
		let second = if let Some(other) = other {
			self.fill_spec(&sides.1, other, cwd, missing)
		} else {
			missing.push(what);
			None
		};
		first.or(second)
	}

	/// Regroups tabs atomically without ending programs, keeping the previously
	/// focused block. The groups' tabs take the places of those that already
	/// existed, in the groups' order (new ones after them); unlisted tabs keep
	/// theirs. A parked block named by a group leaves its deck for the
	/// group's tab. A group name that only repeats the title its tab shows
	/// anyway (its focused block's [`label`](Pane::label), such as a
	/// program's `Claude Code`) leaves the tab unnamed, so its title follows
	/// its blocks instead of holding that one after the program quits. A
	/// block that has its tab to itself ([`Self::indivisible`]) keeps it: a
	/// group that would add blocks to it is refused, no group lands in its
	/// tab unasked, and gathering the unnamed blocks leaves it where it is.
	/// What lies on a Workplane stays there unless a group names it: a
	/// named sheet leaves with what hangs off it, and a Workplane holding
	/// sheets goes nowhere but with its tab.
	pub fn arrange(&mut self, spec: &Arrange) -> Result<Arranged, String> {
		let spec = &self.carrying_tiles(spec);
		let space = spec.session.unwrap_or(self.space);
		if self.space_of(space).is_none() {
			return Err(stencil_i18n::tr!(
				"cli.session_arrangement.unknown_session_2",
				space = stencil_i18n::Arg::display(&space),
			));
		}
		let host = hosts::host_of(space);
		let mut named = HashSet::new();
		let mut targets = HashSet::new();
		for group in &spec.tabs {
			if let Some(id) = group.tab {
				let Some(tab) = self.tabs.iter().find(|t| t.id == id && t.space == space) else {
					return Err(self.no_tab(&id.to_string(), space));
				};
				if !targets.insert(tab.id) {
					return Err(stencil_i18n::tr!(
						"cli.session_arrangement.tab_occurs_in_two_groups",
						id = stencil_i18n::Arg::display(&id),
					));
				}
			}
			for &id in &group.blocks {
				if self.tab_of(id).is_none() && !self.parked(id) {
					return Err(self.no_block(&id.to_string()));
				}
				if !named.insert(id) {
					return Err(stencil_i18n::tr!(
						"cli.session_arrangement.block_occurs_in_two_groups",
						id = stencil_i18n::Arg::display(&id),
					));
				}
				if hosts::host_of(id) != host {
					return Err(stencil_i18n::tr!(
						"cli.session_arrangement.block_is_on_another_host",
						id = stencil_i18n::Arg::display(&id),
					));
				}
			}
		}
		let focused = self.focus_id();
		let shown = self.tab().map(|t| t.id);
		let mut tabs = self.tabs.clone();
		let mut order = Vec::new();
		let mut moves = HashMap::new();
		let mut selections = Vec::new();
		for group in &spec.tabs {
			let chosen = group.tab.or_else(|| {
				tabs
					.iter()
					.filter(|t| t.space == space && !targets.contains(&t.id))
					// A tab its block has to itself takes a group only when
					// the group names that block.
					.filter(|t| {
						t.root
							.leaves()
							.iter()
							.all(|id| !self.indivisible(*id) || group.blocks.contains(id))
					})
					.max_by_key(|t| {
						(
							group.blocks.iter().filter(|id| t.holds(**id)).count(),
							std::cmp::Reverse(self.tab_index(t.id)),
						)
					})
					.filter(|t| group.blocks.is_empty() || group.blocks.iter().any(|p| t.holds(*p)))
					.map(|t| t.id)
			});
			if chosen.is_none() && group.blocks.is_empty() {
				return Err(
					stencil_i18n::tr!("cli.session_arrangement.an_empty_group_needs_an_existing_tab")
						.into_owned(),
				);
			}
			if let Some(id) = chosen {
				targets.insert(id);
			}
			selections.push((chosen, group));
		}
		let mut groups = Vec::new();
		for (chosen, group) in selections {
			let id = chosen.unwrap_or_else(|| self.id_on(host));
			order.push(id);
			for &pane in &group.blocks {
				moves.insert(pane, id);
			}
			groups.push((id, group));
		}
		let uprooted = self.tabs.iter().find_map(|tab| match tab.root {
			Node::Leaf(plane) if !tab.sheets.is_empty() => moves
				.get(&plane)
				.is_some_and(|to| *to != tab.id)
				.then_some(plane),
			_ => None,
		});
		if let Some(id) = uprooted {
			return Err(stencil_i18n::tr!(
				"cli.session_arrangement.block_has_its_tab_to_itself",
				id = stencil_i18n::Arg::display(&id),
			));
		}
		let rest: Vec<u64> = self
			.tabs
			.iter()
			.filter(|t| t.space == space)
			.flat_map(Tab::blocks)
			.filter(|id| !named.contains(id) && !self.indivisible(*id) && !self.on_plane(*id))
			.collect();
		let other = if spec.rest == Rest::Last && !rest.is_empty() {
			let id = self.id_on(host);
			for pane in rest {
				moves.insert(pane, id);
			}
			order.push(id);
			Some(id)
		} else {
			None
		};
		// Retain each target's tree where possible; a moved PiP becomes a tiled
		// block.
		for tab in &mut tabs {
			let tab_id = tab.id;
			let kept = |id: u64| moves.get(&id).is_none_or(|to| *to == tab_id);
			let root = prune(&tab.root, &kept);
			tab.pips.retain(|p| kept(p.pane));
			tab.terminal_glimpse.take_if(|id| !kept(*id));
			tab.sheets.retain(|s| kept(s.pane));
			for sheet in &mut tab.sheets {
				sheet.tiles.retain(|t| kept(t.pane));
			}
			if let Some(root) = root {
				tab.root = root;
			} else if let Some(pip) = tab.pips.first() {
				tab.root = Node::Leaf(pip.pane);
				tab.pips.remove(0);
			} else {
				// Empty tabs are removed below, before publication.
				tab.root = Node::Leaf(0);
			}
			let orphaned: Vec<_> = tab
				.pips
				.iter()
				.filter(|p| !tab.root.contains(p.owner))
				.map(|p| p.pane)
				.collect();
			tab.pips.retain(|p| !orphaned.contains(&p.pane));
			for pane in orphaned {
				append(&mut tab.root, pane, self.id_on(host));
			}
		}
		for (id, group) in &groups {
			if !tabs.iter().any(|t| t.id == *id) {
				tabs.push(Tab::alone(*id, space, 0));
			}
			let tab = tabs.iter_mut().find(|t| t.id == *id).expect("group tab");
			for &pane in &group.blocks {
				if !tab.holds(pane) {
					append(&mut tab.root, pane, self.id_on(host));
				}
			}
			if let Some(name) = &group.name {
				tab.name = (!name.trim().is_empty()).then(|| name.trim().to_owned());
			}
			if let Some(color) = group.color {
				tab.color = Some(color);
			}
			// A tab its block has to itself keeps its one leaf.
			let whole = tab.root.leaves().iter().any(|id| self.indivisible(*id));
			if let Some(split) = group.split.filter(|_| !whole) {
				let mut blocks = group.blocks.clone();
				blocks.extend(
					tab.blocks()
						.into_iter()
						.filter(|id| *id != 0 && !group.blocks.contains(id)),
				);
				if !blocks.is_empty() {
					tab.root = self.group_tree(&blocks, split, Axis::Row);
				}
				tab.pips.clear();
			}
		}
		if let Some(id) = other {
			let mut tab = Tab::alone(id, space, 0);
			tab.name = Some(String::from("Other"));
			let panes: Vec<_> = self
				.tabs
				.iter()
				.filter(|t| t.space == space)
				.flat_map(Tab::blocks)
				.filter(|p| moves.get(p) == Some(&id))
				.collect();
			for pane in panes {
				append(&mut tab.root, pane, self.id_on(host));
			}
			tabs.push(tab);
		}
		tabs.retain(|t| t.root != Node::Leaf(0));
		for tab in &mut tabs {
			if !tab.holds(tab.focus) {
				tab.focus = tab.root.leaves()[0];
			}
			tab.zoomed = false;
		}
		// The groups' tabs take the places the ones that already existed held,
		// in the groups' order; new ones follow the last of those places (else
		// end the tabs). Unlisted tabs keep their places, so a rename moves
		// nothing.
		let listed: Vec<usize> = order
			.iter()
			.filter_map(|id| tabs.iter().position(|t| t.id == *id))
			.collect();
		let mut places: Vec<usize> = listed
			.iter()
			.copied()
			.filter(|&at| self.tab_index(tabs[at].id).is_some())
			.collect();
		places.sort_unstable();
		let mut tabs: Vec<Option<Tab>> = tabs.into_iter().map(Some).collect();
		let mut grouped = listed
			.iter()
			.filter_map(|&at| tabs[at].take())
			.collect::<Vec<_>>()
			.into_iter();
		let mut arranged = Vec::with_capacity(tabs.len());
		for (at, tab) in tabs.into_iter().enumerate() {
			if places.binary_search(&at).is_ok() {
				arranged.extend(grouped.next());
				if places.last() == Some(&at) {
					arranged.extend(grouped.by_ref());
				}
			} else {
				arranged.extend(tab);
			}
		}
		arranged.extend(grouped);
		let crowded = arranged.iter().find_map(|tab| {
			tab.blocks()
				.into_iter()
				.find(|&id| self.indivisible(id) && !tab.holds_only(id))
		});
		if let Some(id) = crowded {
			return Err(stencil_i18n::tr!(
				"cli.session_arrangement.block_has_its_tab_to_itself",
				id = stencil_i18n::Arg::display(&id),
			));
		}
		let ended: Vec<_> = self
			.tabs
			.iter()
			.filter(|t| arranged.iter().all(|next| next.id != t.id))
			.filter_map(|t| t.terminal_glimpse)
			.filter(|id| !moves.contains_key(id))
			.collect();
		self.end(&ended);
		self.arrangement_events(&arranged);
		self.tabs = arranged;
		for &id in &named {
			self.unpark(id);
		}
		if let Some(at) = focused.and_then(|id| self.tab_of(id)) {
			self.nav.active = at;
			self.space = self.tabs[at].space;
			self.tabs[at].focus = focused.expect("focused block");
		} else if let Some(at) = shown.and_then(|id| self.tab_index(id)) {
			self.nav.active = at;
		}
		for (id, _) in groups.iter().filter(|(_, g)| g.name.is_some()) {
			let Some(at) = self.tab_index(*id) else {
				continue;
			};
			self.unlink_tab_name(space, *id);
			let label = self.pane(self.tabs[at].focused_leaf()).map(Pane::label);
			if label.is_some() && label == self.tabs[at].name {
				self.tabs[at].name = None;
			}
		}
		self.touch();
		Ok(Arranged {
			tabs: self
				.tabs
				.iter()
				.filter(|t| t.space == space)
				.enumerate()
				.map(|(n, t)| TabArrangement {
					id:       t.id,
					position: n + 1,
					name:     self.tab_title(t),
					blocks:   t.blocks(),
				})
				.collect(),
		})
	}

	/// `spec` with the tiles of each sheet a group names following it into
	/// that group, unless a group names them: a sheet leaves its plane with
	/// what hangs off it.
	fn carrying_tiles(&self, spec: &Arrange) -> Arrange {
		let named: HashSet<u64> = spec
			.tabs
			.iter()
			.flat_map(|g| g.blocks.iter().copied())
			.collect();
		let mut spec = spec.clone();
		for group in &mut spec.tabs {
			group.blocks = group
				.blocks
				.iter()
				.flat_map(|&pane| {
					let sheet = self.tabs.iter().find_map(|t| t.sheet(pane));
					let tiles = sheet.map_or_default(|s| s.tiles.clone());
					std::iter::once(pane).chain(
						tiles
							.into_iter()
							.map(|t| t.pane)
							.filter(|tile| !named.contains(tile)),
					)
				})
				.collect();
		}
		spec
	}

	fn group_tree(&mut self, panes: &[u64], grouping: Grouping, axis: Axis) -> Node {
		if panes.len() == 1 {
			return Node::Leaf(panes[0]);
		}
		let axis = match grouping {
			Grouping::Columns => Axis::Row,
			Grouping::Rows => Axis::Column,
			Grouping::Grid => axis,
		};
		let mid = match grouping {
			Grouping::Grid => panes.len().div_ceil(2),
			_ => 1,
		};
		let next = if axis == Axis::Row {
			Axis::Column
		} else {
			Axis::Row
		};
		Node::Split(Split {
			id: self.id_on(hosts::host_of(panes[0])),
			axis,
			ratio: mid as f32 / panes.len() as f32,
			a: Box::new(self.group_tree(&panes[..mid], grouping, next)),
			b: Box::new(self.group_tree(&panes[mid..], grouping, next)),
		})
	}
}

impl TabSpec {
	fn leaf(&self, cwd: Option<&Path>) -> Launch {
		let cwd = self.cwd.as_deref().or(cwd);
		if let Some(sides) = &self.sides {
			return sides.0.leaf(cwd);
		}
		let mut launch = self.launch.clone();
		if launch.cwd.is_none() {
			launch.cwd = cwd.map(Path::to_path_buf);
		}
		launch
	}
}

fn parent(node: &Node, pane: u64) -> Option<u64> {
	match node {
		Node::Leaf(_) => None,
		Node::Split(s) if *s.a == Node::Leaf(pane) || *s.b == Node::Leaf(pane) => Some(s.id),
		Node::Split(s) => parent(&s.a, pane).or_else(|| parent(&s.b, pane)),
	}
}
fn describe(launch: &Launch) -> String {
	match (&launch.block, &launch.command) {
		(Some(block), _) => stencil_i18n::tr!(
			"cli.session_arrangement.block",
			value_1 = stencil_i18n::Arg::display(&block.kind),
		),
		(None, Some(command)) => format!("`{command}`"),
		(None, None) => String::from("a shell"),
	}
}

fn prune(node: &Node, kept: &impl Fn(u64) -> bool) -> Option<Node> {
	match node {
		Node::Leaf(id) => kept(*id).then(|| node.clone()),
		Node::Split(s) => match (prune(&s.a, kept), prune(&s.b, kept)) {
			(Some(a), Some(b)) => Some(Node::Split(Split {
				id:    s.id,
				axis:  s.axis,
				ratio: s.ratio,
				a:     Box::new(a),
				b:     Box::new(b),
			})),
			(Some(one), None) | (None, Some(one)) => Some(one),
			(None, None) => None,
		},
	}
}

fn append(root: &mut Node, pane: u64, split: u64) {
	if *root == Node::Leaf(0) {
		*root = Node::Leaf(pane);
	} else {
		let target = root.leaves().last().copied().expect("nonempty tree");
		root.insert(target, pane, split, Dir::Right);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		layout::Place,
		session::{Alert, Park, Space},
		settings::Settings,
	};

	fn session() -> Session {
		Session::new(Settings::default(), PathBuf::from("/tmp"), true)
	}

	fn three() -> (Session, Vec<u64>) {
		let mut s = session();
		let mut panes = vec![s.focus_id().expect("first")];
		s.split(Axis::Row);
		panes.push(s.focus_id().expect("second"));
		s.new_tab();
		panes.push(s.focus_id().expect("third"));
		s.new_tab();
		panes.push(s.focus_id().expect("fourth"));
		(s, panes)
	}

	#[test]
	fn core_moves_do_not_reveal_or_mark_blocks_seen() {
		let (mut s, panes) = three();
		let shown = s.tab().expect("shown").id;
		let space = s.space;
		s.pane_mut(panes[0]).expect("pane").signals.alert = Some(Alert::Bell);
		assert!(s.move_pane(panes[0], panes[2], Place::Edge(Dir::Down)));
		assert_eq!((s.space, s.tab().expect("shown").id), (space, shown));
		assert_eq!(s.pane(panes[0]).and_then(|p| p.signals.alert), Some(Alert::Bell));
		let to = s.tab_of(panes[0]).expect("destination");
		assert_eq!(s.tabs[to].focus, panes[0]);
		assert!(s.move_pane(panes[0], panes[2], Place::Float(Corner::TopRight)));
		assert_eq!((s.space, s.tab().expect("shown").id), (space, shown));
		assert_eq!(s.tabs[s.tab_of(panes[2]).expect("destination")].focus, panes[2]);
		let other = s.new_space(Some(String::from("other")));
		s.focus(panes[3]);
		let active = s.nav.active;
		assert!(s.move_pane_to_space(panes[0], other));
		assert_eq!((s.space, s.nav.active), (space, active));
	}

	#[test]
	fn restore_round_trips_layout_and_refuses_changed_blocks() {
		let (mut s, panes) = three();
		let before = s.snapshot();
		let tab = s.tabs[0].id;
		assert!(s.move_pane(panes[2], panes[0], Place::Edge(Dir::Down)));
		assert!(s.float(panes[2], Some(panes[0]), Some(Corner::BottomLeft)));
		assert!(s.dock_pip(panes[2], None, None, None));
		s.name_tab(tab, Some("changed"));
		s.color_tab(tab, Some(TabColor::Teal));
		s.move_tab_to(tab, 1);
		s.rename_space(s.space, String::from("changed session"));
		s.color_space(s.space, Some(TabColor::Purple));
		s.restore(&before).expect("restore");
		assert_eq!(s.snapshot(), before);
		assert_eq!(s.current_space().color, None);
		s.new_tab();
		assert_eq!(s.restore(&before), Err("blocks opened or closed since"));
		s.close_focused();
		s.close_pane(panes[1]);
		assert_eq!(s.restore(&before), Err("blocks opened or closed since"));
	}

	#[test]
	fn restore_puts_parked_panes_back_where_the_snapshot_had_them() {
		let (mut s, panes) = three();
		let home = s.space;
		assert!(s.park_pane(panes[1]));
		let before = s.snapshot();
		assert!(s.park_pane(panes[0]));
		assert!(s.deal(panes[1]));
		// A session opened since parks a pane the snapshot had in a tab.
		let other = s.id_on(hosts::LOCAL);
		s.spaces.push(Space {
			id:           other,
			name:         String::from("other"),
			color:        None,
			shared_tab:   None,
			key:          crate::session::webdata::space_key(),
			start_folder: None,
			locked:       false,
			protected:    Vec::new(),
			folded:       false,
			note:         None,
			park:         Park::default(),
		});
		assert!(s.move_pane_to_space(panes[2], other));
		assert!(s.park_pane(panes[2]));
		s.restore(&before).expect("restore");
		assert_eq!(s.park_of(home).map(|p| p.cards().collect()), Some(vec![panes[1]]));
		assert_eq!(s.tab_of(panes[1]), None);
		assert!(s.park_of(other).is_some_and(Park::is_empty));
		for pane in [panes[0], panes[2]] {
			assert!(s.tab_of(pane).is_some() && !s.parked(pane), "{pane} back in its tab only");
		}
	}

	#[test]
	fn built_tree_matches_the_spec_and_ratio() {
		let mut s = session();
		let spec = TabSpec {
			split: Some(Dir::Down),
			ratio: Some(0.3),
			sides: Some(Box::new((TabSpec::default(), TabSpec {
				split: Some(Dir::Right),
				sides: Some(Box::new((TabSpec::default(), TabSpec::default()))),
				..TabSpec::default()
			}))),
			..TabSpec::default()
		};
		let (tab, missing) = s.build_tab(s.space, &spec);
		assert!(missing.is_empty());
		let layout = s.tree(tab.expect("tab")).expect("tree");
		let root = &s.tab_by_id(layout.tab).expect("tab").root;
		let leaves = root.leaves();
		let Node::Split(outer) = root else {
			panic!("split root: {root:?}")
		};
		let Node::Split(inner) = &*outer.b else {
			panic!("split second side: {outer:?}")
		};
		assert_eq!(layout.root, TabTree::Split {
			id:    outer.id,
			axis:  Axis::Column,
			ratio: 0.3,
			a:     Box::new(TabTree::Pane(leaves[0])),
			b:     Box::new(TabTree::Split {
				id:    inner.id,
				axis:  Axis::Row,
				ratio: 0.5,
				a:     Box::new(TabTree::Pane(leaves[1])),
				b:     Box::new(TabTree::Pane(leaves[2])),
			}),
		});
	}

	#[test]
	fn tab_and_space_finders_obey_precedence() {
		let (mut s, _) = three();
		let home = s.space;
		s.name_tab(s.tabs[0].id, Some("second Logs"));
		s.name_tab(s.tabs[1].id, Some("first Logs"));
		assert_eq!(s.find_tab("2", home), Some(s.tabs[1].id));
		assert_eq!(s.find_tab("LOGS", home), Some(s.tabs[0].id));
		assert_eq!(s.find_tab("0", home), None);
		assert_eq!(s.find_tab("4", home), None);
		let other = s.new_space(Some(String::from("HOME")));
		s.rename_space(home, String::from("home"));
		assert_eq!(s.find_space("HOME"), Some(other));
		assert_eq!(s.find_space("HoMe"), Some(home));
		assert_eq!(s.find_space(&home.to_string()), Some(home));
		assert_eq!(s.find_tab("first", other), None);
		s.rename_space(other, home.to_string());
		assert_eq!(s.find_space(&home.to_string()), Some(home), "id precedes a numeric name");
		s.rename_space(home, String::from("Été"));
		assert_eq!(s.find_space("été"), Some(home));
	}

	#[test]
	fn arrange_regroups_three_tabs_without_ending_programs_and_keeps_focus() {
		let (mut s, panes) = three();
		let focused = panes[3];
		let before_panes: Vec<_> = s.panes.iter().map(|p| (p.id, p.alive())).collect();
		let result = s
			.arrange(&Arrange {
				tabs: vec![
					TabGroup {
						name: Some(String::from("Build")),
						color: Some(TabColor::Teal),
						blocks: vec![panes[0], panes[2]],
						split: Some(Grouping::Rows),
						..TabGroup::default()
					},
					TabGroup {
						name: Some(String::from("Work")),
						blocks: vec![panes[1], panes[3]],
						split: Some(Grouping::Grid),
						..TabGroup::default()
					},
				],
				..Arrange::default()
			})
			.expect("arrange");
		assert_eq!(result.tabs.len(), 2);
		assert_eq!(
			result
				.tabs
				.iter()
				.map(|t| t.name.as_str())
				.collect::<Vec<_>>(),
			["Build", "Work"]
		);
		assert_eq!(result.tabs[0].blocks, [panes[0], panes[2]]);
		assert_eq!(s.focus_id(), Some(focused));
		assert!(s.tab().expect("shown").holds(focused));
		assert_eq!(
			s.panes
				.iter()
				.map(|p| (p.id, p.alive()))
				.collect::<Vec<_>>(),
			before_panes
		);
		assert!(
			s.plugin
				.events
				.iter()
				.any(|e| matches!(e, crate::plugins::Event::TabClosed { .. }))
		);
	}

	#[test]
	fn arrange_leaves_a_name_repeating_its_blocks_title_unpinned() {
		let (mut s, panes) = three();
		s.pane_mut(panes[0]).expect("pane").title = String::from("Claude Code");
		s.arrange(&Arrange {
			tabs: vec![
				TabGroup {
					name: Some(String::from("Claude Code")),
					blocks: vec![panes[0]],
					..TabGroup::default()
				},
				TabGroup {
					name: Some(String::from("Agents")),
					blocks: vec![panes[1]],
					..TabGroup::default()
				},
			],
			..Arrange::default()
		})
		.expect("arrange");
		let at = |s: &Session, pane| s.tab_of(pane).expect("arranged");
		assert_eq!(s.tabs[at(&s, panes[0])].name, None);
		assert_eq!(s.tab_title(&s.tabs[at(&s, panes[0])]), "Claude Code");
		assert_eq!(s.tabs[at(&s, panes[1])].name.as_deref(), Some("Agents"));
		// The program quits: the tab no longer shows its title.
		s.pane_mut(panes[0]).expect("pane").title.clear();
		assert_ne!(s.tab_title(&s.tabs[at(&s, panes[0])]), "Claude Code");
	}

	#[test]
	fn arrange_rename_only_and_unmentioned_blocks_last() {
		let (mut s, panes) = three();
		let tab = s.tabs[1].id;
		let before = s.tabs[1].root.clone();
		s.arrange(&Arrange {
			tabs: vec![TabGroup {
				tab: Some(tab),
				name: Some(String::from("Logs")),
				..TabGroup::default()
			}],
			..Arrange::default()
		})
		.expect("rename");
		assert_eq!(s.tabs[1].id, tab, "a rename moves no tab");
		assert_eq!(s.tabs[1].root, before);
		assert_eq!(s.tabs[1].name.as_deref(), Some("Logs"));
		let result = s
			.arrange(&Arrange {
				tabs: vec![TabGroup {
					blocks: vec![panes[0]],
					name: Some(String::from("Main")),
					..TabGroup::default()
				}],
				rest: Rest::Last,
				..Arrange::default()
			})
			.expect("rest");
		assert_eq!(result.tabs.len(), 2);
		assert_eq!(result.tabs[0].blocks, [panes[0]]);
		assert_eq!(result.tabs[1].name, "Other");
		assert_eq!(result.tabs[1].blocks.len(), 3);
		assert_eq!(s.focus_id(), Some(panes[3]));
	}

	#[test]
	fn arrange_reorders_only_the_listed_tabs() {
		let (mut s, _) = three();
		let ids: Vec<u64> = s.tabs.iter().map(|t| t.id).collect();
		s.arrange(&Arrange {
			tabs: vec![TabGroup { tab: Some(ids[2]), ..TabGroup::default() }, TabGroup {
				tab: Some(ids[0]),
				..TabGroup::default()
			}],
			..Arrange::default()
		})
		.expect("reorder");
		assert_eq!(s.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [ids[2], ids[1], ids[0]]);
	}

	#[test]
	fn arrange_moves_floating_blocks_into_another_tabs_tree() {
		let (mut s, panes) = three();
		assert!(s.float(panes[1], Some(panes[0]), Some(Corner::TopLeft)));
		let target = s.tabs[1].id;
		let focus = s.focus_id();
		s.arrange(&Arrange {
			tabs: vec![TabGroup { tab: Some(target), blocks: vec![panes[1]], ..TabGroup::default() }],
			..Arrange::default()
		})
		.expect("move float");
		assert!(!s.is_pip(panes[1]));
		assert_eq!(s.tab_of(panes[1]), s.tab_index(target));
		assert_eq!(s.focus_id(), focus);
		assert_eq!(s.panes.len(), panes.len());
	}

	#[test]
	fn arrange_deals_parked_blocks_into_their_group() {
		let (mut s, panes) = three();
		assert!(s.park_pane(panes[1]));
		let result = s
			.arrange(&Arrange {
				tabs: vec![TabGroup { blocks: vec![panes[1], panes[2]], ..TabGroup::default() }],
				..Arrange::default()
			})
			.expect("arrange");
		let group = result.tabs.iter().find(|t| t.blocks.contains(&panes[2]));
		assert_eq!(group.expect("the group's tab").blocks, [panes[2], panes[1]]);
		assert!(s.park().is_empty());
	}

	#[test]
	fn arrange_validation_is_atomic_and_names_the_bad_block() {
		let (mut s, panes) = three();
		let before = s.snapshot();
		for (groups, word) in [
			(vec![TabGroup { blocks: vec![999], ..TabGroup::default() }], "unknown block 999"),
			(
				vec![TabGroup { blocks: vec![panes[0], panes[0]], ..TabGroup::default() }],
				"occurs in two groups",
			),
			(vec![TabGroup { tab: Some(999), ..TabGroup::default() }], "unknown tab 999"),
		] {
			let why = s
				.arrange(&Arrange { tabs: groups, ..Arrange::default() })
				.unwrap_err();
			assert!(why.contains(word), "{why}");
			assert_eq!(s.snapshot(), before);
		}
		let remote = hosts::tagged(1, 50);
		let pane = hosts::tagged(1, 52);
		s.spaces.push(Space {
			id:           remote,
			name:         String::from("far"),
			color:        None,
			shared_tab:   None,
			key:          crate::session::webdata::space_key(),
			start_folder: None,
			locked:       false,
			protected:    Vec::new(),
			folded:       false,
			note:         None,
			park:         Park::default(),
		});
		s.tabs.push(Tab::alone(hosts::tagged(1, 51), remote, pane));
		let before = s.snapshot();
		let why = s
			.arrange(&Arrange {
				tabs: vec![TabGroup { blocks: vec![pane], ..TabGroup::default() }],
				..Arrange::default()
			})
			.unwrap_err();
		assert!(why.contains("another host"));
		assert_eq!(s.snapshot(), before);
	}
}
