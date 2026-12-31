//! A window's structure edits kept when another client's structure came
//! in first.
//!
//! A window publishes its whole structure (sessions, tabs, splits, what
//! its blocks show) as an edit of the one its daemon last kept that the
//! window took ([`crate::daemon::client::Client::publish_over`]). When
//! another client's came in meanwhile (a `tern new tab`, another window),
//! the daemon keeps that one and refuses the window's, and the window hears
//! the newer one before the refusal. Adopting it as it is would lose the
//! window's edit, and writing over it would lose the other client's: the
//! window makes its own edits since again over it ([`rebase`]) and
//! publishes the result. [`LayoutSync`] keeps what that takes: the
//! revision and structure the daemon last kept for the window, and the
//! window's edits waiting for their answer.

use std::collections::{HashSet, VecDeque};

use serde::Serialize;

use super::attach::{SavedPane, SavedTab, Structure};
use crate::layout::{Axis, Dir, Node, Sheet, Split};

/// What a window knows of the structure its daemon keeps for it.
#[derive(Debug, Default)]
pub struct LayoutSync {
	/// The revision of the structure the window last took from its daemon
	/// or had it keep: the `base` of its next edit.
	pub(super) revision: u64,
	/// That structure (JSON; empty: none yet): what the window's edits
	/// since are made over.
	confirmed:           String,
	/// The window's edits the daemon has not answered yet, oldest first:
	/// their ids and structures.
	unanswered:          VecDeque<(u64, String)>,
	/// The window's structure as it took the welcome's (JSON), until it
	/// publishes or takes another: how it shows that one (its own session,
	/// tab and size), which is no edit of the window's.
	own_welcome:         String,
}

impl LayoutSync {
	/// Starts over with structure `json` (empty: none), which a
	/// connection's welcome carried (the daemon knows the window holds it),
	/// and which the window shows as `own`.
	pub(super) fn welcomed(&mut self, json: String, own: String) {
		*self =
			Self { revision: 0, confirmed: json, unanswered: VecDeque::new(), own_welcome: own };
	}

	/// The window sent its structure `json` as edit `id`.
	pub(super) fn sent(&mut self, id: u64, json: String) {
		self.own_welcome.clear();
		self.unanswered.push_back((id, json));
	}

	/// Whether `json`, the window's structure, is how it shows the welcome's
	/// and no edit of its own.
	pub(super) fn as_welcomed(&self, json: &str) -> bool {
		!self.own_welcome.is_empty() && self.own_welcome == json
	}

	/// Whether edits the window sent wait for their answer.
	pub(super) const fn waiting(&self) -> bool {
		!self.unanswered.is_empty()
	}

	/// The daemon answered edit `id`: it kept it (`swapped`) as revision
	/// `revision`, or refused it. Answers come in the order the edits went,
	/// so older ones still waiting went on a connection since lost, and no
	/// answer comes for them.
	pub(super) fn answered(&mut self, id: u64, swapped: bool, revision: u64) {
		while self.unanswered.front().is_some_and(|&(sent, _)| sent <= id) {
			let Some((sent, json)) = self.unanswered.pop_front() else {
				break;
			};
			if sent == id && swapped {
				self.revision = revision;
				self.confirmed = json;
			}
		}
	}

	/// The window took structure `json` of revision `revision`, another
	/// client's, from its daemon.
	pub(super) fn took(&mut self, revision: u64, json: String) {
		self.own_welcome.clear();
		self.revision = revision;
		self.confirmed = json;
	}

	/// The structure the daemon last kept for the window, as the window
	/// took it (empty when none yet: all the window has is its own).
	pub(super) fn kept(&self) -> Structure {
		if self.confirmed.is_empty() {
			return Structure::default();
		}
		serde_json::from_str(&self.confirmed)
			.inspect_err(|error| tracing::warn!(error = %error, "cannot decode the kept layout"))
			.unwrap_or_default()
	}
}

/// Structure `theirs`, which another client made over `base`, with this
/// window's own edits since `base` made again over it: `mine` is the
/// window's structure now.
///
/// What runs in no tab is what counts. A block the window opened stays in
/// a tab: in the same tab when theirs still has it (split off beside the
/// block next to it, or floating over the same block), else in the
/// window's tab of its own; a block the window closed (its program ended)
/// stays closed, and one theirs closed does not come back. A session or
/// tab only the window changed is the window's; one both changed is
/// theirs, with the window's blocks opened and closed in it. The Files
/// width merges separately: theirs wins only if they resized it. So does a
/// block that went from a file's text to its viewer or page, or back: the
/// window's stands where only the window did that. Each block ends up in one
/// tab at most. What the window shows (its session, tab and size) stays its
/// own as it adopts the result.
pub(super) fn rebase(base: &Structure, mine: &Structure, mut theirs: Structure) -> Structure {
	let ids = |s: &Structure| -> HashSet<u64> { s.panes.iter().map(|p| p.id).collect() };
	let (before, now, there) = (ids(base), ids(mine), ids(&theirs));
	// Blocks the window opened since; theirs cannot have them.
	let opened: HashSet<u64> = now
		.iter()
		.copied()
		.filter(|id| !before.contains(id) && !there.contains(id))
		.collect();
	// Blocks the window closed since (it ended their programs).
	let closed: HashSet<u64> = before.difference(&now).copied().collect();
	for space in &mine.spaces {
		let was = base.spaces.iter().find(|s| s.id == space.id);
		match (theirs.spaces.iter().position(|s| s.id == space.id), was) {
			// Only the window changed it.
			(Some(at), Some(was)) if same(was, &theirs.spaces[at]) => {
				theirs.spaces[at] = space.clone();
			},
			// The window made it.
			(None, None) => theirs.spaces.push(space.clone()),
			// Theirs changed or ended it.
			_ => {},
		}
	}
	for tab in &mine.tabs {
		let was = base.tabs.iter().find(|t| t.id == tab.id);
		let Some(incoming) = theirs.tabs.iter_mut().find(|t| t.id == tab.id) else {
			// The window opened it, or opened blocks in a tab theirs closed.
			if was.is_none() || blocks(tab).iter().any(|id| opened.contains(id)) {
				theirs.tabs.push(tab.clone());
			}
			continue;
		};
		if let Some(was) = was {
			let files_width = if incoming.files_width == was.files_width {
				tab.files_width
			} else {
				incoming.files_width
			};
			// A resize alone is no change to the rest of the tab (and compare
			// tabs without window-local focus).
			incoming.files_width = was.files_width;
			if same_tab(was, incoming) {
				let tab_unresized = SavedTab { files_width: was.files_width, ..tab.clone() };
				let focus = if !same_tab(was, &tab_unresized) {
					tab.focus
				} else {
					incoming.focus
				};
				*incoming = SavedTab { files_width, focus, ..tab.clone() };
				continue;
			}
			incoming.files_width = files_width;
		}
		// Keep their layout, with the blocks the window opened in it.
		for id in blocks(tab) {
			if opened.contains(&id) {
				place(incoming, tab, id);
			}
		}
	}
	// Each block in one tab at most (the first), and only blocks still
	// running.
	let live: HashSet<u64> = there
		.union(&opened)
		.copied()
		.filter(|id| !closed.contains(id))
		.collect();
	let mut placed = HashSet::new();
	theirs
		.tabs
		.retain_mut(|tab| keep_blocks(tab, |id| live.contains(&id) && placed.insert(id)));
	theirs.panes.retain(|p| !closed.contains(&p.id));
	for pane in &mut theirs.panes {
		if let Some(shown) = mine.panes.iter().find(|p| p.id == pane.id)
			&& let Some(was) = base.panes.iter().find(|p| p.id == pane.id)
			&& was.file.is_some() != shown.file.is_some()
			// Theirs left it as it was; or it became the file's viewer or page
			// here, where theirs merely moved its caret or scrolled.
			&& (same(was, pane) || (shown.file.is_none() && same_file(was, pane)))
		{
			*pane = shown.clone();
		}
	}
	theirs.panes.extend(
		mine
			.panes
			.iter()
			.filter(|p| opened.contains(&p.id))
			.cloned(),
	);
	theirs
		.covers
		.retain(|(block, under)| !closed.contains(block) && !closed.contains(under));
	theirs.covers.extend(
		mine
			.covers
			.iter()
			.filter(|(block, _)| opened.contains(block))
			.copied(),
	);
	// A session the window ended goes once it holds no tab; one theirs
	// ended comes back while a tab the window kept is in it.
	theirs.spaces.retain(|space| {
		let ended = base.spaces.iter().any(|s| s.id == space.id)
			&& mine.spaces.iter().all(|s| s.id != space.id);
		!ended || theirs.tabs.iter().any(|t| t.space == space.id)
	});
	for tab in &theirs.tabs {
		if theirs.spaces.iter().all(|s| s.id != tab.space)
			&& let Some(space) = mine.spaces.iter().find(|s| s.id == tab.space)
		{
			theirs.spaces.push(space.clone());
		}
	}
	theirs
}

/// Whether `a` and `b` are file blocks of one file.
fn same_file(a: &SavedPane, b: &SavedPane) -> bool {
	matches!((&a.file, &b.file), (Some(a), Some(b)) if a.path == b.path)
}

/// Whether `a` and `b` say the same.
fn same(a: &impl Serialize, b: &impl Serialize) -> bool {
	match (serde_json::to_value(a), serde_json::to_value(b)) {
		(Ok(a), Ok(b)) => a == b,
		_ => false,
	}
}

/// Whether two tabs have identical shared structure (ignoring window-local
/// split pane focus).
fn same_tab(a: &SavedTab, b: &SavedTab) -> bool {
	let a = SavedTab { focus: 0, ..a.clone() };
	let b = SavedTab { focus: 0, ..b.clone() };
	same(&a, &b)
}

/// Tab `tab`'s blocks: its split tree's in reading order, then the
/// floating ones, then what lies on its plane (each sheet, then its tiles).
fn blocks(tab: &SavedTab) -> Vec<u64> {
	let mut ids = tab.root.leaves();
	ids.extend(tab.pips.iter().map(|pip| pip.pane));
	ids.extend(tab.sheets.iter().flat_map(Sheet::panes));
	ids.extend(tab.terminal_glimpse);
	ids
}

/// Puts block `id`, which the window opened in its tab `mine`, into `tab`,
/// theirs of the same tab: on its plane where it lies on the window's (a
/// sheet at its place, a tile off the same sheet), floating over the block
/// it floats over in the window's (else over the tab's first), else split
/// off beside the block next to it in the window's tree, on the same side
/// (else beside the tab's focused block). A sheet or tile whose plane or
/// sheet theirs lost goes beside the focused block too: nothing stays in no
/// tab, and the window parts it from a Workplane as it adopts the result.
fn place(tab: &mut SavedTab, mine: &SavedTab, id: u64) {
	if mine.terminal_glimpse == Some(id) && tab.terminal_glimpse.is_none() {
		tab.terminal_glimpse = Some(id);
		return;
	}
	let first = tab.root.leaves().first().copied().unwrap_or(tab.focus);
	let plane = matches!((&tab.root, &mine.root), (Node::Leaf(a), Node::Leaf(b)) if a == b);
	if let Some(sheet) = mine
		.sheets
		.iter()
		.find(|sheet| sheet.pane == id)
		.filter(|_| plane)
	{
		// Its tiles are the window's too: each is placed in its turn.
		tab.sheets
			.push(Sheet { tiles: Vec::new(), ..sheet.clone() });
		return;
	}
	let hung = mine
		.sheets
		.iter()
		.find_map(|sheet| Some((sheet.pane, *sheet.tiles.iter().find(|tile| tile.pane == id)?)));
	if let Some((owner, tile)) = hung
		&& let Some(sheet) = tab.sheets.iter_mut().find(|sheet| sheet.pane == owner)
	{
		sheet.tiles.push(tile);
		return;
	}
	if let Some(pip) = mine.pips.iter().find(|pip| pip.pane == id) {
		let mut pip = pip.clone();
		if !tab.root.contains(pip.owner) {
			pip.owner = first;
		}
		tab.pips.push(pip);
		return;
	}
	let (next, dir, split) = match parent(&mine.root, id) {
		Some((split, second)) => {
			// The block before it, or the first after it.
			let side = if second {
				split.a.leaves()
			} else {
				split.b.leaves()
			};
			let next = if second { side.last() } else { side.first() };
			let dir = match (split.axis, second) {
				(Axis::Row, true) => Dir::Right,
				(Axis::Row, false) => Dir::Left,
				(Axis::Column, true) => Dir::Down,
				(Axis::Column, false) => Dir::Up,
			};
			(next.copied(), dir, split.id)
		},
		None => (None, Dir::Right, id),
	};
	let target = next
		.filter(|&next| tab.root.contains(next))
		.or_else(|| tab.root.contains(tab.focus).then_some(tab.focus))
		.unwrap_or(first);
	// Its split's id is the window's, new to theirs; else the block's own,
	// which no split has.
	let split = if has_split(&tab.root, split) {
		id
	} else {
		split
	};
	if tab.root.insert(target, id, split, dir) {
		tab.zoomed = false;
	}
}

/// The split in `node` one of whose halves is leaf `id`, and whether it is
/// the second half.
fn parent(node: &Node, id: u64) -> Option<(&Split, bool)> {
	let Node::Split(split) = node else {
		return None;
	};
	if *split.a == Node::Leaf(id) {
		return Some((split, false));
	}
	if *split.b == Node::Leaf(id) {
		return Some((split, true));
	}
	parent(&split.a, id).or_else(|| parent(&split.b, id))
}

/// Whether `node` has a split of id `id`.
fn has_split(node: &Node, id: u64) -> bool {
	match node {
		Node::Leaf(_) => false,
		Node::Split(split) => split.id == id || has_split(&split.a, id) || has_split(&split.b, id),
	}
}

/// Leaves in tab `tab` only the blocks `keep` takes (asked once each, in
/// reading order, the floating ones next, what lies on its plane last);
/// false when none is left. A floating block takes the place of a split
/// tree left with none; one whose block went floats over the tab's first,
/// and the focus goes there when its block went. A sheet that went takes
/// what hung off it out of the tab, and a tab left with no block takes its
/// sheets: the window floats what then runs in no tab as it adopts the
/// result.
fn keep_blocks(tab: &mut SavedTab, mut keep: impl FnMut(u64) -> bool) -> bool {
	let leaves = tab.root.leaves();
	let gone: Vec<u64> = leaves.iter().copied().filter(|&id| !keep(id)).collect();
	tab.pips.retain(|pip| keep(pip.pane));
	tab.sheets.retain_mut(|sheet| {
		let kept = keep(sheet.pane);
		sheet.tiles.retain(|tile| kept && keep(tile.pane));
		kept
	});
	tab.terminal_glimpse.take_if(|id| !keep(*id));
	if gone.len() == leaves.len() {
		if tab.pips.is_empty() {
			return false;
		}
		let pip = tab.pips.remove(0);
		tab.root = Node::Leaf(pip.pane);
	} else {
		for id in gone {
			tab.root.remove(id);
		}
	}
	let leaves = tab.root.leaves();
	let Some(&first) = leaves.first() else {
		return false;
	};
	for pip in &mut tab.pips {
		if !leaves.contains(&pip.owner) {
			pip.owner = first;
		}
	}
	let focused = leaves.contains(&tab.focus)
		|| tab.pips.iter().any(|pip| pip.pane == tab.focus)
		|| tab.sheets.iter().any(|sheet| sheet.holds(tab.focus));
	if !focused {
		tab.focus = first;
		tab.zoomed = false;
	}
	true
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};

	use super::*;

	fn leaf(id: u64) -> Value {
		json!({ "Leaf": id })
	}

	fn split(id: u64, a: Value, b: Value) -> Value {
		json!({ "Split": { "id": id, "axis": "Row", "ratio": 0.5, "a": a, "b": b } })
	}

	/// Session 1 with tabs `tabs` (id, split tree), each focused on its
	/// first block, every block they name among the panes.
	fn structure(tabs: Vec<(u64, Value)>) -> Structure {
		let tabs: Vec<Value> = tabs
			.into_iter()
			.map(|(id, root)| {
				json!({ "id": id, "space": 1, "name": null, "root": root, "focus": 0, "zoomed": false })
			})
			.collect();
		let mut s: Structure = serde_json::from_value(json!({
			"spaces": [{ "id": 1, "name": "work" }],
			"space": 1,
			"tabs": tabs,
		}))
		.expect("a structure");
		for tab in &mut s.tabs {
			tab.focus = tab.root.leaves()[0];
		}
		s.panes = s
			.tabs
			.iter()
			.flat_map(|t| t.root.leaves())
			.map(|id| {
				serde_json::from_value(json!({ "id": id, "cwd": "/", "command": null }))
					.expect("a pane")
			})
			.collect();
		s
	}

	/// Each tab's blocks in reading order.
	fn tabs(s: &Structure) -> Vec<(u64, Vec<u64>)> {
		s.tabs.iter().map(|t| (t.id, t.root.leaves())).collect()
	}

	/// The panes, in id order.
	fn panes(s: &Structure) -> Vec<u64> {
		let mut ids: Vec<u64> = s.panes.iter().map(|p| p.id).collect();
		ids.sort_unstable();
		ids
	}

	#[test]
	fn a_tab_another_client_opened_and_a_split_the_window_made_both_stay() {
		let base = structure(vec![(10, leaf(2))]);
		let theirs = structure(vec![(10, leaf(2)), (11, leaf(5))]);
		let mine = structure(vec![(10, split(20, leaf(2), leaf(3)))]);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(tabs(&s), [(10, vec![2, 3]), (11, vec![5])]);
		assert_eq!(panes(&s), [2, 3, 5]);
	}

	#[test]
	fn a_files_resize_and_an_incoming_split_in_the_same_tab_both_stay() {
		let base = structure(vec![(10, leaf(2))]);
		let mut mine = base.clone();
		mine.tabs[0].files_width = Some(320);
		let theirs = structure(vec![(10, split(20, leaf(2), leaf(3)))]);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(tabs(&s), [(10, vec![2, 3])]);
		assert_eq!(s.tabs[0].files_width, Some(320));
	}

	#[test]
	fn an_incoming_files_resize_wins_the_width_but_not_the_tab_name() {
		let mut base = structure(vec![(10, leaf(2))]);
		base.tabs[0].files_width = Some(320);
		let mut mine = base.clone();
		mine.tabs[0].name = Some("work".into());
		mine.tabs[0].files_width = Some(400);
		let mut theirs = base.clone();
		theirs.tabs[0].files_width = Some(440);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(s.tabs[0].files_width, Some(440));
		assert_eq!(s.tabs[0].name.as_deref(), Some("work"));
	}

	#[test]
	fn splits_both_made_in_one_tab_both_stay_beside_their_blocks() {
		let base = structure(vec![(10, split(20, leaf(2), leaf(4)))]);
		let theirs = structure(vec![(10, split(20, leaf(2), split(21, leaf(4), leaf(5))))]);
		let mine = structure(vec![(10, split(20, split(22, leaf(2), leaf(3)), leaf(4)))]);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(tabs(&s), [(10, vec![2, 3, 4, 5])]);
		assert_eq!(panes(&s), [2, 3, 4, 5]);
	}

	#[test]
	fn a_block_the_window_closed_stays_closed_and_one_theirs_closed_stays_gone() {
		let base = structure(vec![(10, split(20, split(21, leaf(2), leaf(3)), leaf(4)))]);
		let theirs = structure(vec![(10, split(21, leaf(2), leaf(3))), (11, leaf(5))]);
		let mine = structure(vec![(10, split(20, leaf(2), leaf(4)))]);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(tabs(&s), [(10, vec![2]), (11, vec![5])]);
		assert_eq!(panes(&s), [2, 5]);
	}

	#[test]
	fn a_tab_the_window_opened_stays_with_its_blocks() {
		let base = structure(vec![(10, leaf(2))]);
		let theirs = structure(vec![(10, leaf(2)), (11, leaf(5))]);
		let mine = structure(vec![(10, leaf(2)), (12, split(23, leaf(6), leaf(7)))]);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(tabs(&s), [(10, vec![2]), (11, vec![5]), (12, vec![6, 7])]);
		assert_eq!(panes(&s), [2, 5, 6, 7]);
	}

	#[test]
	fn a_block_the_window_opened_in_a_tab_theirs_closed_keeps_that_tab() {
		let base = structure(vec![(10, leaf(2)), (11, leaf(4))]);
		let theirs = structure(vec![(10, leaf(2))]);
		let mine = structure(vec![(10, leaf(2)), (11, split(24, leaf(4), leaf(6)))]);
		let s = rebase(&base, &mine, theirs);
		// Block 4 closed with its tab in theirs: only the window's block stays.
		assert_eq!(tabs(&s), [(10, vec![2]), (11, vec![6])]);
		assert_eq!(panes(&s), [2, 6]);
		assert_eq!(s.tabs[1].focus, 6);
	}

	#[test]
	fn with_nothing_but_its_blocks_state_changed_the_window_takes_theirs() {
		let base = structure(vec![(10, leaf(2))]);
		let mut mine = structure(vec![(10, leaf(2))]);
		mine.panes[0].cwd = std::path::PathBuf::from("/tmp");
		let theirs = structure(vec![(10, leaf(2)), (11, leaf(5))]);
		let s = rebase(&base, &mine, theirs);
		assert_eq!(tabs(&s), [(10, vec![2]), (11, vec![5])]);
		assert_eq!(panes(&s), [2, 5]);
	}

	#[test]
	fn the_daemons_answers_move_the_kept_structure_on() {
		let mut sync = LayoutSync::default();
		sync.welcomed(String::from("{\"tabs\":[]}"), String::from("{\"space\":0}"));
		assert!(sync.as_welcomed("{\"space\":0}"));
		sync.sent(4, String::from("{\"space\":1}"));
		assert!(!sync.as_welcomed("{\"space\":0}"));
		sync.sent(5, String::from("{\"space\":2}"));
		assert!(sync.waiting());
		// The first goes in, the second not: the window took another
		// client's in between.
		sync.answered(4, true, 7);
		assert_eq!((sync.revision, sync.kept().space), (7, 1));
		sync.took(8, String::from("{\"space\":3}"));
		sync.answered(5, false, 8);
		assert!(!sync.waiting());
		assert_eq!((sync.revision, sync.kept().space), (8, 3));
		// One sent on a lost connection never hears back: a later answer
		// ends its wait.
		sync.sent(6, String::from("{\"space\":4}"));
		sync.sent(9, String::from("{\"space\":5}"));
		sync.answered(9, true, 9);
		assert!(!sync.waiting());
		assert_eq!((sync.revision, sync.kept().space), (9, 5));
	}
}
