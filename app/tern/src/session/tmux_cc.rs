//! Tabs for the session a `tmux -CC` client in a pane controls
//! ([`TmuxCcView`], `Update::TmuxCc`).
//!
//! The daemon runs a pane for each of the session's tmux panes. Each tmux
//! window becomes a tab of the session the client's pane is in, named after
//! it and laid out as tmux lays it out; a window whose panes changed (split,
//! closed, moved, zoomed) is laid out again, the user's own blocks split
//! into its tab staying beside tmux's. The panes end with their tmux panes,
//! or all at once when the client detaches, and their tabs close with them.

use std::collections::HashSet;

use super::{
	Pane, Session, Tab,
	hosts::{self, HostId},
};
use crate::{
	daemon::wire::{TmuxCcView, TmuxCcWindow},
	layout::{
		Axis, MIN_RATIO, Node, Split,
		tmux::{Cell, Cuts},
	},
};

/// How far a tab's split may sit from where tmux has it before it follows
/// (a cell's rounding stays).
const RATIO_SLACK: f32 = 0.05;

impl Session {
	/// The session the `tmux -CC` client in pane `gateway` (tagged) controls
	/// is now `view` (its ids host `host`'s; `None`: control mode ended, and
	/// its panes end on their own). A window that does not show the
	/// client's pane leaves it be. True when the tabs changed.
	pub(super) fn hear_tmux_cc(
		&mut self,
		host: HostId,
		gateway: u64,
		view: Option<&TmuxCcView>,
	) -> bool {
		let (Some(view), Some(space)) = (view, self.pane_space(gateway)) else {
			return false;
		};
		let Some(cwd) = self.pane(gateway).map(|p| p.dir.path.clone()) else {
			return false;
		};
		let ids: Vec<Vec<u64>> = view
			.windows
			.iter()
			.map(|w| {
				w.panes
					.iter()
					.map(|p| hosts::tagged(host, p.pane))
					.collect()
			})
			.collect();
		let all: HashSet<u64> = ids.iter().flatten().copied().collect();
		let claims = claims(&self.tabs, &ids);
		let mut changed = false;
		for &id in &all {
			if self.pane(id).is_none() {
				self.push_pane(Pane::new(id, cwd.clone(), None));
				changed = true;
			}
		}
		let mut current = None;
		for ((window, ids), claim) in view.windows.iter().zip(&ids).zip(claims) {
			if let Some(at) = claim {
				changed |= self.lay_tmux_window(host, at, window, ids, &all);
				continue;
			}
			let mut root = tmux_root(window, ids);
			self.number_splits(host, &mut root);
			let id = self.id_on(host);
			let focus = active(window, ids).unwrap_or(ids[0]);
			let mut tab = Tab::alone(id, space, focus);
			tab.root = root;
			tab.name = Some(window.name.clone());
			self.push_tab(tab);
			if window.active {
				current = Some(id);
			}
			changed = true;
		}
		// `tmux -CC` run in the tab on screen shows the session's current
		// window.
		if let Some(tab) = current
			&& self.tab_of(gateway) == Some(self.nav.active)
			&& let Some(at) = self.tabs.iter().position(|t| t.id == tab)
		{
			self.activate(at);
		}
		if changed {
			self.touch();
		}
		changed
	}

	/// Lays tab `at` out again as tmux has its window `window` (panes
	/// `ids`, tagged; `all`: every pane of the session) when its shape
	/// changed, its splits following tmux's when only those moved; leaves
	/// no tmux pane holds (the user's own) stay right of tmux's. True when
	/// the tab changed.
	fn lay_tmux_window(
		&mut self,
		host: HostId,
		at: usize,
		window: &TmuxCcWindow,
		ids: &[u64],
		all: &HashSet<u64>,
	) -> bool {
		let Some(tab) = self.tabs.get(at) else {
			return false;
		};
		let mut changed = false;
		let mut root = if window.zoomed {
			// Where the other panes sit is not where they will: the tree
			// stays, the panes it lacks joining it.
			let mut root = tab.root.clone();
			for &id in ids.iter().filter(|&&id| !tab.root.contains(id)) {
				root = beside(root, id);
			}
			root
		} else {
			tmux_root(window, ids)
		};
		for leaf in tab.root.leaves() {
			if !all.contains(&leaf) && !root.contains(leaf) {
				root = beside(root, leaf);
			}
		}
		let name = (tab.name.as_deref() != Some(window.name.as_str())).then(|| window.name.clone());
		let reshaped = !same_shape(&tab.root, &root);
		if reshaped {
			self.number_splits(host, &mut root);
		}
		let Some(tab) = self.tabs.get_mut(at) else {
			return false;
		};
		if reshaped {
			tracing::debug!(tab = tab.id, window = window.id, "tmux window laid out again");
			tab.root = root;
			tab.zoomed = false;
			if !tab.root.contains(tab.focus) {
				tab.focus = active(window, ids).unwrap_or(ids[0]);
			}
			changed = true;
		} else {
			changed |= follow_ratios(&mut tab.root, &root);
		}
		if let Some(name) = name {
			let (space, id) = (tab.space, tab.id);
			tab.name = Some(name);
			// A tab named by its session would show that name instead.
			self.unlink_tab_name(space, id);
			changed = true;
		}
		changed
	}

	/// Gives each split of `root` an id of host `host`'s.
	fn number_splits(&mut self, host: HostId, root: &mut Node) {
		if let Node::Split(s) = root {
			s.id = self.id_on(host);
			self.number_splits(host, &mut s.a);
			self.number_splits(host, &mut s.b);
		}
	}
}

/// The tab each window of the session goes to (`ids`: each window's
/// panes): the one holding most of its panes, unless a window holding more
/// of it (or as many, listed first) has it; `None` for a new tab.
fn claims(tabs: &[Tab], ids: &[Vec<u64>]) -> Vec<Option<usize>> {
	let best: Vec<Option<(usize, usize)>> = ids
		.iter()
		.map(|ids| {
			tabs
				.iter()
				.enumerate()
				.map(|(at, t)| (at, ids.iter().filter(|&&id| t.holds(id)).count()))
				.filter(|&(_, held)| held > 0)
				.max_by_key(|&(at, held)| (held, std::cmp::Reverse(at)))
		})
		.collect();
	best
		.iter()
		.enumerate()
		.map(|(i, &claim)| {
			let (at, held) = claim?;
			let beaten = best.iter().enumerate().any(|(j, &other)| {
				j != i && other.is_some_and(|(o, n)| o == at && (n > held || (n == held && j < i)))
			});
			(!beaten).then_some(at)
		})
		.collect()
}

/// The panes `ids` of tmux window `window` as tmux lays them out (split
/// ids 0), else side by side.
fn tmux_root(window: &TmuxCcWindow, ids: &[u64]) -> Node {
	let cells: Vec<Cell> = window
		.panes
		.iter()
		.map(|p| Cell { left: p.left, top: p.top, cols: p.cols, rows: p.rows })
		.collect();
	match Cuts::of(&cells).filter(|_| !window.zoomed) {
		Some(cuts) => node(&cuts, ids),
		None => {
			let mut root = Node::Leaf(ids[0]);
			for &id in &ids[1..] {
				root = beside(root, id);
			}
			root
		},
	}
}

/// `cuts` as a split tree of panes `ids`.
fn node(cuts: &Cuts, ids: &[u64]) -> Node {
	match cuts {
		Cuts::Pane(at) => Node::Leaf(ids[*at]),
		Cuts::Cut { axis, share, a, b } => Node::Split(Split {
			id:    0,
			axis:  *axis,
			ratio: share.clamp(MIN_RATIO, 1.0 - MIN_RATIO),
			a:     Box::new(node(a, ids)),
			b:     Box::new(node(b, ids)),
		}),
	}
}

/// `root` with pane `id` to its right, an even split.
fn beside(root: Node, id: u64) -> Node {
	Node::Split(Split {
		id:    0,
		axis:  Axis::Row,
		ratio: 0.5,
		a:     Box::new(root),
		b:     Box::new(Node::Leaf(id)),
	})
}

/// Whether `a` and `b` hold the same panes split the same ways, whatever
/// their ratios and split ids.
fn same_shape(a: &Node, b: &Node) -> bool {
	match (a, b) {
		(Node::Leaf(a), Node::Leaf(b)) => a == b,
		(Node::Split(a), Node::Split(b)) => {
			a.axis == b.axis && same_shape(&a.a, &b.a) && same_shape(&a.b, &b.b)
		},
		_ => false,
	}
}

/// Moves each split of `tree` to where its counterpart in `tmux` (the same
/// shape) sits, when it is further than [`RATIO_SLACK`]; true when one moved.
fn follow_ratios(tree: &mut Node, tmux: &Node) -> bool {
	let (Node::Split(s), Node::Split(t)) = (tree, tmux) else {
		return false;
	};
	let mut moved = false;
	if (s.ratio - t.ratio).abs() > RATIO_SLACK {
		s.ratio = t.ratio;
		moved = true;
	}
	moved |= follow_ratios(&mut s.a, &t.a);
	moved | follow_ratios(&mut s.b, &t.b)
}

/// The active pane of window `window` (panes `ids`).
fn active(window: &TmuxCcWindow, ids: &[u64]) -> Option<u64> {
	window.panes.iter().position(|p| p.active).map(|at| ids[at])
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::daemon::wire::TmuxCcPane;

	fn window(panes: &[(u16, u16, u16, u16)]) -> TmuxCcWindow {
		TmuxCcWindow {
			id:     1,
			name:   String::from("work"),
			active: true,
			zoomed: false,
			panes:  panes
				.iter()
				.enumerate()
				.map(|(at, &(left, top, cols, rows))| TmuxCcPane {
					pane: at as u64 + 10,
					left,
					top,
					cols,
					rows,
					active: at == 0,
				})
				.collect(),
		}
	}

	#[test]
	fn a_tmux_layout_becomes_the_same_splits() {
		let w = window(&[(0, 0, 40, 24), (41, 0, 39, 12), (41, 13, 39, 11)]);
		let root = tmux_root(&w, &[10, 11, 12]);
		let Node::Split(s) = &root else {
			panic!("no split: {root:?}");
		};
		assert_eq!(s.axis, Axis::Row);
		assert!((s.ratio - 0.5).abs() < 0.01);
		assert_eq!(*s.a, Node::Leaf(10));
		assert!(matches!(&*s.b, Node::Split(r) if r.axis == Axis::Column
			&& *r.a == Node::Leaf(11) && *r.b == Node::Leaf(12)));
	}

	#[test]
	fn a_zoomed_window_lines_its_panes_up() {
		let mut w = window(&[(0, 0, 80, 24), (41, 0, 39, 24)]);
		w.zoomed = true;
		assert_eq!(leaves_in_order(&tmux_root(&w, &[10, 11])), vec![10, 11]);
	}

	#[test]
	fn shapes_ignore_ratios_and_split_ids_but_not_axes() {
		let w = window(&[(0, 0, 40, 24), (41, 0, 39, 24)]);
		let a = tmux_root(&w, &[10, 11]);
		let mut b = a.clone();
		if let Node::Split(s) = &mut b {
			s.id = 7;
			s.ratio = 0.3;
		}
		assert!(same_shape(&a, &b));
		assert!(follow_ratios(&mut b, &a), "0.3 is past the slack from 0.5");
		let stacked = tmux_root(&window(&[(0, 0, 80, 12), (0, 13, 80, 11)]), &[10, 11]);
		assert!(!same_shape(&a, &stacked));
	}

	#[test]
	fn the_window_holding_more_of_a_tab_keeps_it() {
		let mut tab = Tab::alone(1, 0, 10);
		tab.root = beside(beside(Node::Leaf(10), 11), 12);
		let tabs = [tab];
		// 12 moved to a window of its own (`break-pane`): it gets a new tab.
		assert_eq!(claims(&tabs, &[vec![10, 11], vec![12]]), vec![Some(0), None]);
		// Two windows holding as many: the first listed keeps it.
		assert_eq!(claims(&tabs, &[vec![12], vec![10]]), vec![Some(0), None]);
		assert_eq!(claims(&tabs, &[vec![99]]), vec![None]);
	}

	fn leaves_in_order(node: &Node) -> Vec<u64> {
		match node {
			Node::Leaf(id) => vec![*id],
			Node::Split(s) => {
				let mut out = leaves_in_order(&s.a);
				out.extend(leaves_in_order(&s.b));
				out
			},
		}
	}
}
