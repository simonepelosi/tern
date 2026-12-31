//! Every window's sessions at once, for a window that shows them all
//! ([`KeyState::every`]: a phone, whose one window stands for the host).
//!
//! Its structure is every window key's ([`window_key`]) put together
//! ([`merge`]): each key's sessions, tabs and blocks one key's after
//! another, the sessions in the order it last published them. What it
//! publishes is taken apart again into each key's ([`split`]) and relayed
//! to that key's windows, so a desktop window hears the phone's edits of
//! its own sessions and nothing of the others'. The quick terminal's and a
//! cloud job's structures stay out of it.

use stencil_hash::HashMap;

use super::*;
use crate::{
	daemon::{identity::Actor, wire::Showing},
	session::attach::Structure,
};

impl Showing {
	/// What structure `s` shows.
	fn of(s: &Structure) -> Self {
		Self { space: s.space, active: s.active, recent: s.recent.clone() }
	}

	/// Shows it in `all`, as far as its sessions and tabs are still there.
	fn restore(&self, all: &mut Structure) {
		let in_space =
			|space: u64, tab: u64| all.tabs.iter().any(|t| t.id == tab && t.space == space);
		let recent: Vec<_> = self
			.recent
			.iter()
			.copied()
			.filter(|&(space, tab)| in_space(space, tab))
			.collect();
		let active = self.active.filter(|&tab| in_space(self.space, tab));
		all.recent
			.retain(|&(space, _)| !recent.iter().any(|&(s, _)| s == space));
		all.recent.extend(recent);
		if all.spaces.iter().any(|space| space.id == self.space) {
			all.space = self.space;
			all.active = active;
		}
	}
}

/// Structures `parts` (each window key's, in key order) as one: their
/// sessions in `order` (as a window showing every window last published
/// them; those it never had come after, each key's in its own order), their
/// tabs, blocks and covers one key's after another, showing the session and
/// tab key `front`'s structure shows (the window focused last's), else the
/// first key's.
pub(super) fn merge(
	parts: Vec<(String, Structure)>,
	front: Option<&str>,
	order: &[u64],
) -> Structure {
	let mut all = Structure::default();
	if let Some((_, shown)) = parts
		.iter()
		.find(|(key, _)| Some(key.as_str()) == front)
		.or_else(|| parts.first())
	{
		all.space = shown.space;
		all.active = shown.active;
	}
	for (_, s) in parts {
		all.spaces.extend(s.spaces);
		all.tabs.extend(s.tabs);
		all.panes.extend(s.panes);
		all.recent.extend(s.recent);
		all.covers.extend(s.covers);
	}
	let at: HashMap<u64, usize> = order.iter().enumerate().map(|(at, &id)| (id, at)).collect();
	// Stable: what `order` lacks keeps its key's order, after the rest.
	all.spaces
		.sort_by_key(|space| at.get(&space.id).copied().unwrap_or(usize::MAX));
	all
}

/// Structure `mine`, which a window showing every window made from
/// [`merge`]'s, taken apart into each window key's as `parts` (each key's
/// structure now) hold them: a session goes back to the key that has it, a
/// new one to `home`; a tab to its session's key; a block to the key of the
/// tab or parked deck holding it, or of the block it covers, else to the key
/// it runs under (`ran`), else to `home`. Each key keeps what its own
/// windows say of it: the session and tab they show (while that is still
/// the key's), the tabs each session showed last, the window's size and
/// place. Returns the JSON of each key whose structure changed, a key left
/// with nothing among them, so its sessions go.
pub(super) fn split(
	mut mine: Structure,
	parts: Vec<(String, Structure)>,
	home: &str,
	ran: impl Fn(u64) -> Option<String>,
) -> Vec<(String, String)> {
	let mut had: HashMap<u64, &str> = HashMap::default();
	let mut had_tab: HashMap<u64, &str> = HashMap::default();
	for (key, s) in &parts {
		had.extend(s.spaces.iter().map(|space| (space.id, key.as_str())));
		had_tab.extend(s.tabs.iter().map(|tab| (tab.id, key.as_str())));
	}
	// Each key's structure, emptied of what `mine` fills back in.
	let mut out: BTreeMap<String, Structure> = parts
		.iter()
		.map(|(key, s)| {
			let mut kept = s.clone();
			kept.spaces.clear();
			kept.tabs.clear();
			kept.panes.clear();
			kept.covers.clear();
			(key.clone(), kept)
		})
		.collect();
	let mut space_key: HashMap<u64, String> = HashMap::default();
	let mut block_key: HashMap<u64, String> = HashMap::default();
	for space in std::mem::take(&mut mine.spaces) {
		let key = had.get(&space.id).copied().unwrap_or(home).to_owned();
		block_key.extend(space.park.cards().map(|pane| (pane, key.clone())));
		space_key.insert(space.id, key.clone());
		out.entry(key).or_default().spaces.push(space);
	}
	for tab in std::mem::take(&mut mine.tabs) {
		let key = space_key
			.get(&tab.space)
			.map(String::as_str)
			.or_else(|| had_tab.get(&tab.id).copied())
			.unwrap_or(home)
			.to_owned();
		let blocks = tab
			.root
			.leaves()
			.into_iter()
			.chain(tab.pips.iter().map(|pip| pip.pane))
			.chain(tab.terminal_glimpse);
		block_key.extend(blocks.map(|pane| (pane, key.clone())));
		out.entry(key).or_default().tabs.push(tab);
	}
	let placed = |block_key: &HashMap<u64, String>, pane: u64| {
		block_key
			.get(&pane)
			.cloned()
			.or_else(|| ran(pane))
			.unwrap_or_else(|| home.to_owned())
	};
	for (block, under) in std::mem::take(&mut mine.covers) {
		let key = placed(&block_key, block);
		block_key.entry(under).or_insert_with(|| key.clone());
		out.entry(key).or_default().covers.push((block, under));
	}
	for pane in std::mem::take(&mut mine.panes) {
		let key = placed(&block_key, pane.id);
		out.entry(key).or_default().panes.push(pane);
	}
	let known: HashMap<&str, &Structure> = parts.iter().map(|(key, s)| (key.as_str(), s)).collect();
	out.into_iter()
		.filter_map(|(key, mut s)| {
			let was = known.get(key.as_str()).copied();
			if was.is_none() {
				// A key the window made sessions in: what it shows there.
				s.recent = mine
					.recent
					.iter()
					.copied()
					.filter(|(space, _)| space_key.get(space) == Some(&key))
					.collect();
			}
			if !s.spaces.iter().any(|space| space.id == s.space) {
				(s.space, s.active) = if space_key.get(&mine.space) == Some(&key) {
					(mine.space, mine.active)
				} else {
					(s.spaces.first().map_or(0, |space| space.id), None)
				};
			}
			let json = serde_json::to_string(&s)
				.map_err(|error| tracing::warn!(window = %key, %error, "cannot encode a window's part"))
				.ok()?;
			let changed = match was {
				Some(was) => serde_json::to_string(was)
					.ok()
					.is_none_or(|was| was != json),
				None => !s.spaces.is_empty() || !s.panes.is_empty(),
			};
			changed.then_some((key, json))
		})
		.collect()
}

/// Structure `all` of every window as its windows hear it.
fn encoded(all: &Structure) -> Option<String> {
	serde_json::to_string(all)
		.map_err(|error| tracing::warn!(%error, "cannot encode every window's structure"))
		.ok()
}

impl Daemon {
	/// Each window key's structure as it reads, in key order (shorter keys
	/// first: they count from 2 after the empty one). One that does not read
	/// is left out, and so left alone by [`split`].
	fn window_structures(&self) -> Vec<(String, Structure)> {
		let mut parts: Vec<(String, Structure)> = self
			.windows
			.layouts
			.iter()
			.filter(|(key, _)| window_key(key))
			.filter_map(|(key, json)| match serde_json::from_str(json) {
				Ok(s) => Some((key.clone(), s)),
				Err(error) => {
					tracing::warn!(window = %key, %error, "a window's structure does not read");
					None
				},
			})
			.collect();
		parts.sort_by(|(a, _), (b, _)| (a.len(), a).cmp(&(b.len(), b)));
		parts
	}

	/// The structure a window showing every window is welcomed with and
	/// hears: every window key's together ([`merge`]), showing what `who`'s
	/// showed last ([`Showing`]), else what the window focused last shows;
	/// `None` while no window key keeps one.
	pub(super) fn every_layout(&self, who: Option<&Actor>) -> Option<String> {
		encoded(&self.every_structure(who)?)
	}

	/// [`Daemon::every_layout`] before it is encoded.
	fn every_structure(&self, who: Option<&Actor>) -> Option<Structure> {
		let parts = self.window_structures();
		if parts.is_empty() {
			return None;
		}
		let front = self
			.windows
			.focused
			.and_then(|id| self.clients.get(&id))
			.filter(|c| !c.key.every)
			.map(|c| c.key.window.as_str());
		let mut all = merge(parts, front, &self.windows.order);
		if let Some(showing) = who.and_then(|who| self.windows.showing.get(who)) {
			showing.restore(&mut all);
		}
		Some(all)
	}

	/// Tells the windows showing every window, but `skip`, the structures as
	/// they are now ([`Daemon::every_layout`]; an empty one once no window
	/// key keeps any, so their sessions go there too), to show pane `reveal`
	/// now, if any ([`Daemon::follow_reveal`]).
	pub(super) fn tell_every(&self, skip: Option<u64>, reveal: Option<u64>) {
		let mut to = self
			.clients
			.iter()
			.filter(|&(&id, c)| Some(id) != skip && c.conn.ready && c.key.every)
			.peekable();
		if to.peek().is_none() {
			return;
		}
		let json = self
			.every_structure(None)
			.and_then(|mut all| {
				all.reveal = reveal;
				encoded(&all)
			})
			.unwrap_or_else(|| String::from("{}"));
		let Some(frame) = framed(&Reply::Layout { json, revision: self.windows.every }) else {
			return;
		};
		for (_, client) in to {
			let _ = client.conn.tx.send(frame.clone());
		}
	}

	/// Has the windows showing every window open next on the tab structure
	/// `json` asks windows to show (`tern focus`), if it does: they follow
	/// it, and publish nothing for that. Returns the pane it asks for.
	pub(super) fn follow_reveal(&mut self, json: &str) -> Option<u64> {
		// Few structures name one: the others are not read for it.
		if !json.contains(r#""reveal":"#) {
			return None;
		}
		let s = serde_json::from_str::<Structure>(json).ok()?;
		let pane = s.reveal?;
		let Some(tab) = s.active else {
			return Some(pane);
		};
		for client in self
			.clients
			.values()
			.filter(|c| c.conn.ready && c.key.every)
		{
			if let Some(showing) = self.windows.showing.get_mut(&client.conn.identity.actor()) {
				(showing.space, showing.active) = (s.space, Some(tab));
				showing.recent.retain(|&(space, _)| space != s.space);
				showing.recent.push((s.space, tab));
			}
		}
		Some(pane)
	}

	/// Adopts structure `json` that window `by`, showing every window, made
	/// from theirs together: each window key whose structure it changed gets
	/// its part ([`split`]; a new session goes to the lowest key keeping a
	/// structure, else to `by`'s own), relayed to that key's windows, and
	/// the other windows showing every window hear the result. Returns the
	/// revision of the structures together now ([`Windows::every`]).
	pub(super) fn relay_every(&mut self, by: u64, json: &str) -> u64 {
		let mut mine: Structure = match serde_json::from_str(json) {
			Ok(mine) => mine,
			Err(error) => {
				tracing::warn!(client = by, %error, "a structure of every window does not read");
				return self.windows.every;
			},
		};
		if let Some(client) = self.clients.get(&by) {
			let who = client.conn.identity.actor();
			let showing = Showing::of(&mine);
			// It may be all that changed: a restart keeps it too.
			self.saves.relaid |= self.windows.showing.get(&who) != Some(&showing);
			self.windows.showing.insert(who, showing);
		}
		let reordered = self
			.windows
			.reorder(mine.spaces.iter().map(|space| space.id).collect());
		let parts = self.window_structures();
		if self.legacy_layout_writer(by) {
			let folders: HashMap<_, _> = parts
				.iter()
				.flat_map(|(_, layout)| &layout.spaces)
				.filter_map(|space| {
					let folder = space.start_folder.as_deref()?;
					(!space.key.is_empty()).then_some(((space.id, space.key.as_str()), folder))
				})
				.collect();
			for space in &mut mine.spaces {
				if let Some(&folder) = folders.get(&(space.id, space.key.as_str()))
					&& space.start_folder.as_deref() != Some(folder)
				{
					space.start_folder = Some(folder.to_owned());
				}
			}
		}
		let home = parts
			.first()
			.map_or_else(|| self.window_of(by), |(key, _)| key.clone());
		let ran = |pane: u64| {
			self
				.panes
				.get(&pane)
				.map(|p| p.window.clone())
				.filter(|key| window_key(key))
		};
		let changed = split(mine, parts, &home, ran);
		if changed.is_empty() && !reordered {
			return self.windows.every;
		}
		for (key, json) in changed {
			self.relay_key(by, key, json);
		}
		self.tell_every(Some(by), None);
		self.windows.every
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::layout::{Axis, Node};

	/// A session with its tabs, each with its blocks: `(session, [(tab,
	/// [blocks])])`.
	type Session<'a> = (u64, &'a [(u64, &'a [u64])]);

	/// A structure of sessions `spaces`.
	fn structure(spaces: &[Session<'_>]) -> Structure {
		let mut tabs = Vec::new();
		let mut panes = Vec::new();
		for &(space, its) in spaces {
			for &(tab, blocks) in its {
				let mut root = Node::Leaf(blocks[0]);
				for &block in &blocks[1..] {
					assert!(root.split(blocks[0], block, block + 1000, Axis::Row));
				}
				tabs.push(serde_json::json!({
					"id": tab, "space": space, "name": null, "root": root, "focus": blocks[0],
					"zoomed": false,
				}));
				panes.extend(
					blocks
						.iter()
						.map(|&id| serde_json::json!({"id": id, "cwd": "/", "command": null})),
				);
			}
		}
		let spaces: Vec<_> = spaces
			.iter()
			.map(|&(id, _)| serde_json::json!({"id": id, "name": "s"}))
			.collect();
		let first = spaces.first().and_then(|s| s["id"].as_u64()).unwrap_or(0);
		serde_json::from_value(serde_json::json!({
			"spaces": spaces, "space": first, "tabs": tabs, "active": null, "panes": panes,
			"recent": [],
		}))
		.expect("a structure")
	}

	fn ids(s: &Structure) -> (Vec<u64>, Vec<u64>, Vec<u64>) {
		(
			s.spaces.iter().map(|x| x.id).collect(),
			s.tabs.iter().map(|t| t.id).collect(),
			s.panes.iter().map(|p| p.id).collect(),
		)
	}

	fn parts() -> Vec<(String, Structure)> {
		vec![
			(String::new(), structure(&[(1, &[(11, &[111])]), (2, &[(21, &[211])])])),
			(String::from("2"), structure(&[(3, &[(31, &[311, 312])])])),
		]
	}

	fn parsed(changed: &[(String, String)], key: &str) -> Structure {
		let json = &changed.iter().find(|(k, _)| k == key).expect("changed").1;
		serde_json::from_str(json).expect("reads")
	}

	#[test]
	fn merging_puts_every_window_together_in_the_order_last_published() {
		let all = merge(parts(), Some("2"), &[]);
		assert_eq!(ids(&all), (vec![1, 2, 3], vec![11, 21, 31], vec![111, 211, 311, 312]));
		assert_eq!(all.space, 3, "the focused window's session shows");
		let all = merge(parts(), Some("9"), &[3, 1]);
		assert_eq!(ids(&all).0, [3, 1, 2], "sessions it never had come after");
		assert_eq!(all.space, 1, "else the first window's");
	}

	#[test]
	fn an_edit_goes_back_only_to_the_windows_it_changed() {
		let untouched = merge(parts(), None, &[]);
		assert!(split(untouched, parts(), "", |_| None).is_empty());
		// Session 2 moves to the end of the list and its window's own order
		// stays: only the order every window's structure keeps changed.
		let mut reordered = merge(parts(), None, &[]);
		reordered.spaces.swap(1, 2);
		assert!(split(reordered, parts(), "", |_| None).is_empty());
		// The phone shows another session: that window's own stays.
		let mut elsewhere = merge(parts(), None, &[]);
		elsewhere.space = 3;
		assert!(split(elsewhere, parts(), "", |_| None).is_empty());
	}

	#[test]
	fn a_tab_moved_to_another_windows_session_takes_its_blocks_along() {
		let mut all = merge(parts(), None, &[]);
		let tab = all.tabs.iter_mut().find(|t| t.id == 31).expect("tab 31");
		tab.space = 2;
		let changed = split(all, parts(), "", |_| None);
		let first = parsed(&changed, "");
		assert_eq!(ids(&first), (vec![1, 2], vec![11, 21, 31], vec![111, 211, 311, 312]));
		let second = parsed(&changed, "2");
		assert_eq!(ids(&second), (vec![3], vec![], vec![]), "window 2 keeps its session, empty");
	}

	#[test]
	fn a_new_session_goes_home_and_a_closed_windows_last_session_goes() {
		let mut all = merge(parts(), None, &[]);
		let fresh = structure(&[(4, &[(41, &[411])])]);
		all.spaces.extend(fresh.spaces);
		all.tabs.extend(fresh.tabs);
		all.panes.extend(fresh.panes);
		all.spaces.retain(|x| x.id != 3);
		all.tabs.retain(|t| t.id != 31);
		all.panes.retain(|p| p.id != 311 && p.id != 312);
		let changed = split(all, parts(), "", |_| None);
		assert_eq!(ids(&parsed(&changed, "")).0, [1, 2, 4]);
		assert_eq!(ids(&parsed(&changed, "2")), (vec![], vec![], vec![]));
	}

	#[test]
	fn a_block_in_no_tab_stays_where_it_runs_and_a_covered_one_with_its_cover() {
		let mut all = merge(parts(), None, &[]);
		// 312 covered by a block opened over it in tab 31; 500 in no tab,
		// running under window 2; 600 in no tab and nowhere known.
		all.covers.push((311, 312));
		let tab = all.tabs.iter_mut().find(|t| t.id == 31).expect("tab 31");
		tab.root.remove(312);
		let extra = structure(&[(9, &[(99, &[500, 600])])]);
		all.panes.extend(extra.panes);
		let ran = |pane| (pane == 500).then(|| String::from("2"));
		let changed = split(all, parts(), "", ran);
		let second = parsed(&changed, "2");
		assert_eq!(ids(&second).2, [311, 312, 500]);
		assert_eq!(second.covers, [(311, 312)]);
		assert_eq!(ids(&parsed(&changed, "")).2, [111, 211, 600]);
	}
}
