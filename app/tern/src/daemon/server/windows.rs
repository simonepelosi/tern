//! Window keys and their structures: which key a window takes, which
//! sessions a launch adopts, structure revisions and whose sizes apply.

use super::*;
use crate::daemon::{identity::Actor, wire::Showing};

/// Window keys, their structures and whose sizes apply.
pub(super) struct Windows {
	/// The structure the last window of each key sent, by window key. None
	/// names a pane to show ([`without_reveal`]).
	pub(super) layouts:    BTreeMap<String, String>,
	/// Commands excluded from Agents for this pane's lifetime. Older
	/// layout writers discard fields they don't know.
	pub(super) terminals:  HashMap<u64, Option<String>>,
	/// The revision of each window key's structure, by window key: what
	/// `revision` was when it changed last ([`Windows::revise`]), also when
	/// that left nothing to keep in `layouts`, until no client uses the key
	/// ([`Daemon::retire_revision`]); a key without one has none (0). A
	/// script's edit goes in only over the revision it edited
	/// ([`Request::SwapLayout`]).
	pub(super) revisions:  HashMap<String, u64>,
	/// The last revision a structure got.
	pub(super) revision:   u64,
	/// The window keys whose last window, one of this machine's
	/// ([`ClientKind::Window`]), left without closing for good (killed,
	/// crashed, quit, its connection lost) and that no window of this
	/// machine showed since, whether or not another machine mirrors them:
	/// a launch beside another window takes their sessions
	/// ([`Daemon::dropped_for_launch`]).
	pub(super) dropped:    stencil_hash::HashSet<String>,
	/// The next window's id block.
	pub(super) next_block: u64,
	/// The window focused last (browser ops go to it).
	pub(super) focused:    Option<u64>,
	/// The window whose sizes apply, by window key.
	pub(super) sizing:     HashMap<String, u64>,
	/// The panes no window shows, and the live surface last told it is
	/// hidden (TSP `visible`, [`Daemon::tell_sight`]).
	pub(super) unseen:     stencil_hash::HashMap<u64, Option<SurfaceId>>,
	/// What each pane's live surface last heard of its checkout (TSP
	/// `checkout`, [`Daemon::tell_checkout`]): the surface (`None`: none
	/// was live) and whether the window whose sizes apply shows it.
	pub(super) checkouts:  stencil_hash::HashMap<u64, (Option<SurfaceId>, bool)>,
	/// The revision of every window key's structures together, as windows
	/// showing every window hold them ([`Daemon::every_layout`]): the last
	/// one a window key's structure got, or a later one when one went or
	/// their sessions were reordered.
	pub(super) every:      u64,
	/// The session order of every window key's structures together, as a
	/// window showing every window last published it ([`every::merge`]).
	pub(super) order:      Vec<u64>,
	/// What each device's window showing every window last showed itself: its
	/// next one opens there ([`Daemon::every_layout`]), after a restart of
	/// this daemon too ([`wire::State::showing`]).
	pub(super) showing:    stencil_hash::HashMap<Actor, Showing>,
}

impl Windows {
	/// The revision of window key `window`'s structure (0: it has none).
	pub(super) fn revision_of(&self, window: &str) -> u64 {
		self.revisions.get(window).copied().unwrap_or(0)
	}

	/// Gives window key `window`'s structure, which changed, a revision of
	/// its own, and returns it.
	pub(super) fn revise(&mut self, window: &str) -> u64 {
		self.revision += 1;
		let revision = self.revision;
		match self.revisions.get_mut(window) {
			Some(kept) => *kept = revision,
			None => {
				self.revisions.insert(window.to_owned(), revision);
			},
		}
		if window_key(window) {
			self.every = revision;
		}
		revision
	}

	/// Takes `order` as the session order of the structures together
	/// ([`Windows::order`]), under a revision of its own when it changed;
	/// whether it did.
	pub(super) fn reorder(&mut self, order: Vec<u64>) -> bool {
		if order == self.order {
			return false;
		}
		self.order = order;
		self.revision += 1;
		self.every = self.revision;
		true
	}

	/// Gives every structure a revision of its own after they all came
	/// back at once (restored, taken over).
	pub(super) fn revise_all(&mut self) {
		for layout in self.layouts.values().filter(|s| s.contains("\"no_agent\"")) {
			let _ = edit_panes(layout, |id, pane| keep_terminal_role(&mut self.terminals, id, pane));
		}
		// A build before this one kept them.
		for layout in self.layouts.values_mut() {
			if let Some(plain) = without_reveal(layout) {
				*layout = plain;
			}
		}
		let mut revision = self.revision;
		self.revisions = self
			.layouts
			.keys()
			.map(|key| {
				revision += 1;
				(key.clone(), revision)
			})
			.collect();
		self.revision = revision;
		self.every = revision;
	}

	/// Forgets window key `window`'s structure and whose sizes apply there:
	/// its window closed for good. Returns the revision the key has without
	/// one ([`Windows::revise`]).
	pub(super) fn forget(&mut self, window: &str) -> u64 {
		self.layouts.remove(window);
		self.sizing.remove(window);
		self.revise(window)
	}

	/// The window keys whose sizes client `id` held, which now apply
	/// nowhere: it left.
	pub(super) fn release_sizes(&mut self, id: u64) -> Vec<String> {
		let held: Vec<String> = self
			.sizing
			.iter()
			.filter(|&(_, &holder)| holder == id)
			.map(|(window, _)| window.clone())
			.collect();
		for window in &held {
			self.sizing.remove(window);
		}
		held
	}

	/// Hands out the next id block, the first id of a block of
	/// [`ID_BLOCK`] ids no other client or mirror uses.
	pub(super) const fn block(&mut self) -> u64 {
		let start = self.next_block;
		self.next_block += ID_BLOCK;
		start
	}

	/// Takes block `start` back while it is the last one handed out
	/// ([`Windows::block`]), so clients that used none of their ids don't
	/// push the next ones up.
	pub(super) const fn give_back(&mut self, start: u64) {
		if self.next_block == start + ID_BLOCK {
			self.next_block = start;
		}
	}

	/// Hands out no block below `next`: blocks a saved or handed-over state
	/// gave out before.
	pub(super) fn skip_to(&mut self, next: u64) {
		self.next_block = self.next_block.max(next);
	}
}

/// The window a CLI of window key `window` has open its files among
/// `clients`: `focused` when it takes relayed opens ([`Request::Opens`])
/// and shows that key, else the one of them that said hello last.
pub(super) fn open_window(
	clients: &HashMap<u64, Client>,
	window: &str,
	focused: Option<u64>,
) -> Option<u64> {
	pick_window(clients, focused, |c| {
		c.conn.ready && c.conn.kind.is_window() && c.offers.opens && c.key.window == window
	})
}

/// The window a CLI of window key `window` has run its control lines among
/// `clients`: `focused` when it is a local window ([`ClientKind::Window`],
/// never a remote client) of that key that runs them
/// ([`Request::Controls`]), else the one of them that said hello last.
pub(super) fn control_window(
	clients: &HashMap<u64, Client>,
	window: &str,
	focused: Option<u64>,
) -> Option<u64> {
	pick_window(clients, focused, |c| c.takes_controls() && c.key.window == window)
}

/// The relay target among `clients` for which `qualifies`: `focused` when
/// it does, else the qualifying one that said hello last. Shared by
/// [`open_window`], [`control_window`] and [`browser_window`].
pub(super) fn pick_window(
	clients: &HashMap<u64, Client>,
	focused: Option<u64>,
	qualifies: impl Fn(&Client) -> bool,
) -> Option<u64> {
	focused
		.filter(|id| clients.get(id).is_some_and(&qualifies))
		.or_else(|| {
			clients
				.iter()
				.filter(|&(_, c)| qualifies(c))
				.max_by_key(|&(&id, c)| (c.conn.since, id))
				.map(|(&id, _)| id)
		})
}

pub(super) fn browses(c: &Client) -> bool {
	c.conn.ready
		&& c.offers.browsers
		&& matches!(c.conn.kind, ClientKind::Window | ClientKind::Remote)
}

/// A script targeting a particular login must never fall back to another
/// window, cross session boundaries or move a block opened on another client.
pub(super) fn browser_on_client(
	clients: &HashMap<u64, Client>,
	session: &str,
	pinned: Option<u64>,
	conn: u64,
) -> Option<u64> {
	let c = clients.get(&conn)?;
	(browses(c) && !c.key.closed && c.key.sees(session) && pinned.is_none_or(|id| id == conn))
		.then_some(conn)
}

/// The window a browser op of window key `window`'s script goes to among
/// `clients`: `pinned` (the window its block lives in) while it is
/// connected, else `focused`, else the one that said hello last among the
/// windows of that key, else among any key's. Only local windows that run
/// browser ops qualify ([`Request::Browsers`]: not a browser tab of
/// `tern web serve`, which drives none).
///
/// With no such window on this machine, a client on another machine that
/// runs them ([`ClientKind::Remote`], [`wire::REMOTE_BROWSERS_LEVEL`]) and
/// shows the session the op belongs to: the window key of the pane its
/// `owner` names (`owner`: that pane and its key), else the script's.
/// Among those, the ones showing that pane ([`Request::Shown`]) come
/// first, then `focused`, then the one that said hello last. One that
/// does not show the session is never picked: its user would not see the
/// page, nor would the pane's agent find its own blocks there.
pub(super) fn browser_window(
	clients: &HashMap<u64, Client>,
	window: &str,
	focused: Option<u64>,
	pinned: Option<u64>,
	owner: Option<(u64, &str)>,
) -> Option<u64> {
	let local = |c: &Client| browses(c) && c.conn.kind == ClientKind::Window;
	let session = owner.map_or(window, |(_, key)| key);
	let remote = |c: &Client| {
		browses(c) && c.conn.kind == ClientKind::Remote && !c.key.closed && c.key.sees(session)
	};
	pinned
		.filter(|id| clients.get(id).is_some_and(browses))
		.or_else(|| pick_window(clients, focused, |c| local(c) && c.key.window == window))
		.or_else(|| pick_window(clients, focused, local))
		.or_else(|| {
			let (pane, _) = owner?;
			pick_window(clients, focused, |c| remote(c) && c.view.shown.contains(&pane))
		})
		.or_else(|| pick_window(clients, focused, remote))
}

/// Prefer windows showing the pane, then the focused window and the sizing
/// owner of its key. A remote mirror does not restyle a local user's terminals.
fn viewer_theme<'a>(
	clients: &'a HashMap<u64, Client>,
	windows: &Windows,
	local: bool,
	pane: u64,
	window: &str,
) -> Option<&'a stencil_term::Theme> {
	let sizing = windows.sizing.get(window).copied();
	clients
		.iter()
		.filter_map(|(&id, c)| {
			let theme = c.theme.as_deref()?;
			(!c.key.closed && c.key.sees(window) && (!local || c.conn.kind == ClientKind::Window))
				.then(|| {
					let shown = !c.view.said || c.view.shown.contains(&pane);
					((shown, windows.focused == Some(id), sizing == Some(id), c.conn.since, id), theme)
				})
		})
		.max_by_key(|&(rank, _)| rank)
		.map(|(_, theme)| theme)
}

/// The `id` of each entry of structure `layout`'s `panes` list (none when
/// it does not read).
pub(super) fn pane_ids(layout: &str) -> Vec<u64> {
	let Ok(value) = serde_json::from_str::<serde_json::Value>(layout) else {
		return Vec::new();
	};
	value
		.get("panes")
		.and_then(serde_json::Value::as_array)
		.map_or_default(|list| {
			list
				.iter()
				.filter_map(|entry| entry.get("id")?.as_u64())
				.collect()
		})
}

/// A layout is opaque apart from the fields the daemon owns. Only
/// re-encode it when one of those fields changed.
fn edit_panes(
	layout: &str,
	mut edit: impl FnMut(u64, &mut serde_json::Value) -> bool,
) -> Option<String> {
	let mut value: serde_json::Value = serde_json::from_str(layout).ok()?;
	let mut changed = false;
	for pane in value.get_mut("panes")?.as_array_mut()? {
		if let Some(id) = pane["id"].as_u64() {
			changed |= edit(id, pane);
		}
	}
	changed.then(|| value.to_string())
}

/// Structure `layout` without the pane it asks windows to show (`tern
/// focus`, `crate::session::attach::Structure::reveal`); `None` when it
/// names none. The windows there now hear it once: kept, it would take one
/// back to that pane at each reconnect.
fn without_reveal(layout: &str) -> Option<String> {
	// Few structures name one: the others are not read for it.
	if !layout.contains(r#""reveal":"#) {
		return None;
	}
	let mut value: serde_json::Value = serde_json::from_str(layout).ok()?;
	value.as_object_mut()?.remove("reveal")?;
	Some(value.to_string())
}

fn keep_terminal_role(
	terminals: &mut HashMap<u64, Option<String>>,
	id: u64,
	pane: &mut serde_json::Value,
) -> bool {
	if pane["no_agent"] == true {
		let command = pane["command"].as_str();
		let saved = terminals.entry(id).or_default();
		if saved.as_deref() != command {
			*saved = command.map(str::to_owned);
		}
	} else if let Some(saved) = terminals.get(&id) {
		if saved.as_deref() == pane["command"].as_str() && pane["restored"] != true {
			pane["no_agent"] = true.into();
			return true;
		}
		terminals.remove(&id);
	}
	false
}

/// Whether `key` is a window's own key (empty: the first window's; else
/// numbered from 2), not another client's (a cloud job's work window).
pub(super) fn window_key(key: &str) -> bool {
	key.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a launch or a restart reopens the window of key `key` whose
/// structure no window shows, and the tray offers it
/// ([`wire::Summary::kept`]): any but the quick terminal's
/// ([`QUICK_WINDOW`]), which only the quick terminal opens. The first
/// window's (the empty key) is one too, for a restart whose windows showed
/// other keys: a launch's first window takes it itself.
pub(super) fn reopens(key: &str) -> bool {
	key != QUICK_WINDOW
}

/// Whether structure `layout` names the remote session its window shows
/// (`crate::session::attach::Structure::shown`).
pub(super) fn shows_remote(layout: &str) -> bool {
	serde_json::from_str::<serde_json::Value>(layout)
		.is_ok_and(|value| value.get("shown").is_some_and(|shown| !shown.is_null()))
}

/// Whether structure `layout` holds sessions its user kept without any
/// block in them (`crate::session::attach::SavedSpace`): more than one
/// (Close empty sessions is off), or one that is locked, has a note, or
/// has its own Start folder. A window that closed its last block with
/// none of these keeps just a default empty session.
pub(super) fn keeps_sessions(layout: &str) -> bool {
	let Ok(value) = serde_json::from_str::<serde_json::Value>(layout) else {
		return false;
	};
	let Some(spaces) = value.get("spaces").and_then(serde_json::Value::as_array) else {
		return false;
	};
	spaces.len() > 1
		|| spaces.iter().any(|space| {
			space.get("locked").and_then(serde_json::Value::as_bool) == Some(true)
				|| space.get("note").is_some_and(|note| !note.is_null())
				|| space
					.get("start_folder")
					.and_then(serde_json::Value::as_str)
					.is_some_and(|path| !path.trim().is_empty())
		})
}

/// The Start folder structure `layout` keeps for session `session`: `None`
/// when it holds no such session, `Some(None)` when that one has none.
/// Reads nothing else, so an entry it cannot make sense of hides no other.
fn saved_start_folder(layout: &str, session: u64) -> Option<Option<String>> {
	let layout: serde_json::Value = serde_json::from_str(layout).ok()?;
	let space = layout["spaces"]
		.as_array()?
		.iter()
		.find(|space| space["id"].as_u64() == Some(session))?;
	Some(space["start_folder"].as_str().map(str::to_owned))
}

/// Older windows rewrite an opaque layout and drop fields they don't read.
/// Keep only the folders of sessions still present under the same id and
/// key, without interpreting (and possibly dropping) unrelated layout data.
fn restore_legacy_folders(kept: &str, incoming: &str) -> Option<String> {
	use serde_json::Value;

	fn identity(space: &Value) -> Option<(u64, &str)> {
		let key = space["key"].as_str()?;
		(!key.is_empty()).then_some((space["id"].as_u64()?, key))
	}

	if !kept.contains("\"start_folder\"") {
		return None;
	}
	let kept: Value = serde_json::from_str(kept).ok()?;
	let spaces = kept["spaces"].as_array()?;
	let folders: HashMap<_, _> = spaces
		.iter()
		.filter_map(|space| Some((identity(space)?, space["start_folder"].as_str()?)))
		.collect();
	if folders.is_empty() {
		return None;
	}
	let mut layout: Value = serde_json::from_str(incoming).ok()?;
	let mut changed = false;
	for space in layout.get_mut("spaces")?.as_array_mut()? {
		if let Some(&folder) = identity(space).and_then(|id| folders.get(&id))
			&& space.get("start_folder").and_then(Value::as_str) != Some(folder)
		{
			space["start_folder"] = Value::String(folder.to_owned());
			changed = true;
		}
	}
	changed.then(|| layout.to_string())
}

/// The first window's structure `layout` with `"windows"`: the keys of
/// the other windows whose structures no window shows, for it to open
/// (`crate::session::attach::Structure::windows`). Without any, or when
/// it does not read, `layout` as it is.
pub(super) fn with_windows(layout: &str, windows: &[&str]) -> String {
	if windows.is_empty() {
		return layout.to_owned();
	}
	let Ok(mut value) = serde_json::from_str::<serde_json::Value>(layout) else {
		return layout.to_owned();
	};
	let Some(object) = value.as_object_mut() else {
		return layout.to_owned();
	};
	object.insert(String::from("windows"), serde_json::json!(windows));
	value.to_string()
}

/// The structure `layout` (opaque to the daemon but for this) with
/// `"restored": true` on each entry of its `panes` list whose `id` is in
/// `panes`: windows run those panes' login shells instead of the agent
/// commands the entries name, and republish them unmarked. A structure
/// that does not read is kept as it is.
pub(super) fn mark_restored(
	layout: &str,
	panes: &[u64],
	awaiting: &HashMap<u64, persist::Awaiting>,
) -> String {
	edit_panes(layout, |id, pane| {
		if !panes.contains(&id) {
			return false;
		}
		let Some(entry) = pane.as_object_mut() else {
			return false;
		};
		if awaiting.contains_key(&id) && entry.get("no_agent").is_some_and(|v| v == true) {
			return entry.remove("restored").is_some();
		}
		entry.remove("no_agent");
		entry.insert(String::from("restored"), true.into());
		true
	})
	.unwrap_or_else(|| layout.to_owned())
}

/// The structure `layout` without the entries of its `panes` list whose
/// `id` is in `gone` (panes the daemon could not bring back): a window
/// then takes their leaves out of its tabs, and a tab of them alone
/// closes. A structure that does not read is kept as it is.
pub(super) fn without_panes(layout: &str, gone: &[u64]) -> String {
	if gone.is_empty() {
		return layout.to_owned();
	}
	let Ok(mut value) = serde_json::from_str::<serde_json::Value>(layout) else {
		return layout.to_owned();
	};
	let Some(list) = value
		.get_mut("panes")
		.and_then(serde_json::Value::as_array_mut)
	else {
		return layout.to_owned();
	};
	list.retain(|entry| {
		!entry
			.get("id")
			.and_then(serde_json::Value::as_u64)
			.is_some_and(|id| gone.contains(&id))
	});
	value.to_string()
}

impl Daemon {
	/// The structure of window key `window` a window of that key is
	/// welcomed with; a launch's or a restart's `first` window
	/// ([`Daemon::opens_kept`]) that is local also gets the other keys whose
	/// structure no window of this machine shows ([`with_windows`]), the
	/// first window's among them, for it to open their windows.
	pub(super) fn welcome_layout(
		&self,
		window: &str,
		first: bool,
		kind: ClientKind,
	) -> Option<String> {
		let layout = self.windows.layouts.get(window);
		if !first || kind != ClientKind::Window {
			return layout.cloned();
		}
		let detached: Vec<&str> = self.detached().filter(|&key| key != window).collect();
		match layout {
			Some(layout) => Some(with_windows(layout, &detached)),
			None if detached.is_empty() => None,
			None => Some(with_windows("{}", &detached)),
		}
	}

	/// The keys whose structure no window of this machine shows
	/// ([`Daemon::shown_here`]): windows a launch or a restart reopens,
	/// beside another machine's window that mirrors one. The quick
	/// terminal's ([`QUICK_WINDOW`]) is never one: its structure waits for
	/// the quick terminal to open again.
	pub(super) fn detached(&self) -> impl Iterator<Item = &str> {
		self
			.windows
			.layouts
			.keys()
			.map(String::as_str)
			.filter(move |&key| reopens(key) && !self.shown_here(key))
	}

	/// Whether window client `id`, saying hello for window key `window`
	/// (`fresh`: afresh), opens the other kept windows
	/// ([`Daemon::welcome_layout`]): it is the first window of a launch
	/// (asking afresh for the empty key) or of a restart's replacement
	/// (taking its first key as it is, whatever key that is: the window
	/// that restarted may have shown another than the empty one, whose
	/// sessions the daemon still keeps), so the first of its process
	/// attached here. One whose process the system did not say counts by
	/// its key alone, as the empty one's.
	///
	/// A window its own process reopens beside its first (a kept window,
	/// the tray's Reopen Window, `tern reopen`) opens none: its first did.
	pub(super) fn opens_kept(&self, id: u64, window: &str, fresh: bool) -> bool {
		let Some(pid) = self.clients.get(&id).and_then(|c| c.conn.pid) else {
			return window.is_empty();
		};
		let beside = self.clients.iter().any(|(&conn, c)| {
			conn != id && c.conn.ready && c.conn.kind.is_window() && c.conn.pid == Some(pid)
		});
		!beside && (window.is_empty() || !fresh)
	}

	/// The kept window a launch's first window takes instead of the empty
	/// key, `None` to keep it. A local window ([`ClientKind::Window`])
	/// asking afresh (`fresh`) for the empty key `window` whose structure
	/// is gone (that window was closed for good while another stayed open)
	/// or holds nothing ([`Daemon::first_is_bare`]) takes the lowest key no
	/// window of this machine shows: else it would open an empty session
	/// beside the windows it reopens, launch after launch.
	pub(super) fn kept_for_first(
		&self,
		window: &str,
		fresh: bool,
		kind: ClientKind,
	) -> Option<String> {
		let launch = window.is_empty() && fresh && kind == ClientKind::Window;
		if !launch || !self.first_is_bare() {
			return None;
		}
		// Keys count from 2: shorter is lower. A bare empty key is no window to
		// take.
		self
			.detached()
			.filter(|key| !key.is_empty())
			.min_by_key(|key| (key.len(), *key))
			.map(str::to_owned)
	}

	/// Whether the empty key holds nothing a launch would show: no
	/// structure, or one whose blocks all closed with no session its user
	/// kept and no remote session shown, and no pane besides. Unlike
	/// another window's, the first window's structure stays when its last
	/// block closes ([`Daemon::relay_layout`]).
	fn first_is_bare(&self) -> bool {
		let bare = self.windows.layouts.get("").is_none_or(|layout| {
			pane_ids(layout).is_empty() && !shows_remote(layout) && !keeps_sessions(layout)
		});
		bare && !self.panes.values().any(|p| p.window.is_empty())
	}

	/// Whether a welcomed window (not a script) shows window key `key`, one
	/// closed for good aside.
	pub(super) fn shows(&self, key: &str) -> bool {
		self
			.clients
			.values()
			.any(|c| c.conn.ready && c.conn.kind.is_window() && c.key.shows(key))
	}

	/// Tells each pane's live surface whether a window shows the pane (TSP
	/// `visible`), where that changed since its program last heard: a
	/// window shows the panes it last said ([`Request::Shown`]; none while
	/// it is out of sight), one below [`wire::SURFACE_SIGHT_LEVEL`] every
	/// pane, as it tells its programs itself. A window yet to say has no
	/// say, so attaching changes nothing until it does.
	pub(super) fn tell_sight(&mut self) {
		self
			.windows
			.unseen
			.retain(|pane, _| self.panes.contains_key(pane));
		let any_window = self
			.clients
			.values()
			.any(|c| c.conn.ready && c.conn.kind.is_window() && !c.key.closed);
		let windows: Vec<&Client> = self
			.clients
			.values()
			.filter(|c| c.conn.ready && c.conn.kind.is_window() && !c.key.closed)
			.filter(|c| c.view.said || c.conn.version < wire::SURFACE_SIGHT_LEVEL)
			.collect();
		// An attached window has not said what it shows yet: wait for its
		// first `Request::Shown` rather than flapping panes unseen. Once no
		// window is attached at all, every pane is unseen so the daemon
		// acknowledges its TSP frames and programs never stall.
		if any_window && windows.is_empty() {
			return;
		}
		let all = windows
			.iter()
			.any(|c| c.conn.version < wire::SURFACE_SIGHT_LEVEL);
		let changed: Vec<(u64, bool)> = self
			.panes
			.keys()
			.map(|&pane| {
				let seen = all || windows.iter().any(|c| c.view.shown.contains(&pane));
				(pane, seen)
			})
			.filter(|&(pane, seen)| self.windows.unseen.contains_key(&pane) == seen)
			.collect();
		drop(windows);
		for (pane, seen) in changed {
			let Some(p) = self.panes.get_mut(&pane) else {
				self.windows.unseen.remove(&pane);
				continue;
			};
			// While no window shows the pane, the daemon's own screen
			// acknowledges TSP frames as they apply (and reports ?2033
			// visibility), so programs never stall on credits when mirrors
			// are paused, unsynced, occluded or detached.
			p.term.set_visible(seen);
			let live = p
				.term
				.screen()
				.surfaces()
				.live()
				.map(|s| (s.key(), s.id().to_owned()));
			if seen {
				self.windows.unseen.remove(&pane);
			} else {
				self
					.windows
					.unseen
					.insert(pane, live.as_ref().map(|(key, _)| *key));
			}
			let prompt_up = p.term.screen().prompt_bar_up();
			if let Some((_, sf)) = live {
				let event = serde_json::json!({"ev": "visible", "sf": sf, "visible": seen});
				p.term.respond(|s| s.surface_event(&event));
			}
			self.prompts.set_timers_active(pane, seen && prompt_up);
		}
	}

	/// Whether a window of the daemon's own user ([`ClientKind::Window`]:
	/// not a script, nor a client the network service vouched for) shows
	/// window key `key`, one closed for good aside: a window opening
	/// afresh makes way for those alone, and those alone keep a launch
	/// from reopening the key ([`Daemon::detached`]) or taking the sessions
	/// its window left ([`Windows::dropped`]). Another machine's window
	/// keeps the key it asked for to mirror this machine's window of that
	/// key, so this machine's window mirrors it in turn, whichever came
	/// first.
	pub(super) fn shown_here(&self, key: &str) -> bool {
		self
			.clients
			.values()
			.any(|c| c.conn.ready && c.conn.kind == ClientKind::Window && c.key.shows(key))
	}

	/// The window key a window asking for `asked` attaches as: `asked`,
	/// unless it opens afresh (`fresh`: a launch, New Window) while another
	/// window of the daemon's own user shows that key
	/// ([`Daemon::shown_here`]), or (a numbered key) its structure waits for
	/// its own window to reopen. Then a launch's first window of this
	/// machine (the empty key; by `kind` a window, not a script, that the
	/// network service did not vouch for, `vouched`) takes the sessions a
	/// window of this machine left running ([`Daemon::dropped_for_launch`]),
	/// if there are any; any other (New Window among them) gets the lowest
	/// key from 2 that no window (another machine's included) shows and no
	/// structure holds: a window of its own. Another machine's window
	/// (`vouched` for, and a window) may take kept sessions instead
	/// ([`Daemon::orphan_for`]).
	pub(super) fn claim(
		&self,
		asked: String,
		fresh: bool,
		vouched: bool,
		kind: ClientKind,
	) -> String {
		if vouched
			&& kind == ClientKind::Window
			&& let Some(kept) = self.orphan_for(&asked)
		{
			tracing::info!(asked = %asked, kept = %kept, "remote window takes kept sessions");
			return kept;
		}
		let held = |key: &str| !key.is_empty() && self.windows.layouts.contains_key(key);
		if !fresh || !(self.shown_here(&asked) || held(&asked)) {
			return asked;
		}
		// A window, not a script or the tray: a hello cannot claim to be
		// another machine's.
		let launch = asked.is_empty() && !vouched && kind.is_window();
		if launch && let Some(kept) = self.dropped_for_launch() {
			tracing::info!(kept = %kept, "launch takes a dropped window's sessions");
			return kept;
		}
		// Every taken key is a client's or a structure's, so one of the first
		// `clients + layouts + 1` numbers is free.
		let last = 2 + (self.clients.len() + self.windows.layouts.len()) as u64;
		(2..=last)
			.map(|n| n.to_string())
			.find(|key| !self.shows(key) && !held(key))
			.unwrap_or(asked)
	}

	/// The key whose sessions another machine's window asking for window
	/// key `asked` takes, `None` to keep `asked`: when no structure holds
	/// `asked` and no window shows it, the lowest window key whose
	/// structure names panes no window shows. Their window quit and never
	/// came back (or was of another machine, or another key): their
	/// programs, agents among them, run on here, and without this no window
	/// of another key could show them again, each opening an empty session
	/// beside them. Keys of windows alone (empty or numbered): a cloud
	/// job's work window neither takes nor gives any.
	pub(super) fn orphan_for(&self, asked: &str) -> Option<String> {
		if !window_key(asked) || self.windows.layouts.contains_key(asked) || self.shows(asked) {
			return None;
		}
		self
			.windows
			.layouts
			.iter()
			.filter(|(key, layout)| {
				window_key(key.as_str()) && !self.shows(key) && !pane_ids(layout).is_empty()
			})
			.map(|(key, _)| key.as_str())
			// Keys count from 2 after the empty one: shorter is lower.
			.min_by_key(|key| (key.len(), *key))
			.map(str::to_owned)
	}

	/// The key whose sessions a launch's first window takes, beside another
	/// window of this machine showing the first key, rather than a key of
	/// its own; `None` for none: the lowest key whose window of this machine
	/// left without closing for good and none of this machine showed since
	/// ([`Daemon::dropped`]), and whose structure still names panes. That
	/// window was killed, crashed or replaced by a relaunch: without this
	/// each relaunch would leave its programs running unseen, and the next
	/// launch with no window open would reopen them all.
	pub(super) fn dropped_for_launch(&self) -> Option<String> {
		self
			.windows
			.dropped
			.iter()
			.map(String::as_str)
			.filter(|&key| {
				self
					.windows
					.layouts
					.get(key)
					.is_some_and(|layout| !pane_ids(layout).is_empty())
			})
			// Keys count from 2 after the empty one: shorter is lower.
			.min_by_key(|key| (key.len(), *key))
			.map(str::to_owned)
	}

	/// Client `from`'s window closed for good, not as the app quit: it no
	/// longer shows its key, and unless another window holds that
	/// ([`Client::holds`]), the key's programs end and its structure goes,
	/// so no launch reopens it. A window of the daemon's own user holds it,
	/// and so does one of another machine or a browser tab whose user
	/// viewed it; one a launch attached on its own, which nobody looked at,
	/// does not, or it would keep the key for as long as it runs. That one
	/// stays connected: it sees each program end and hears that no
	/// structure is kept ([`Daemon::forget_window`]). Windows closing at
	/// once each stop holding it, so the last close ends it. Scripts close
	/// no windows, and a window showing every window ends none: it is no
	/// window of its key. The closing window's user is told all of this
	/// beforehand ([`Daemon::tell_viewers`]).
	pub(super) fn close_window(&mut self, from: u64) {
		let Some(client) = self.clients.get_mut(&from) else {
			return;
		};
		if !client.conn.kind.is_window() {
			return;
		}
		client.key.closed = true;
		let every = client.key.every;
		let window = client.key.window.clone();
		self.refresh_terminal_themes();
		self.tell_viewers();
		if every || self.clients.values().any(|c| c.holds(&window)) {
			return;
		}
		let ended: Vec<u64> = self
			.panes
			.iter()
			.filter(|(_, p)| p.window == window)
			.map(|(&pane, _)| pane)
			.collect();
		tracing::info!(window = %window, panes = ended.len(), "window closed for good");
		for pane in ended {
			self.tell_pane(pane, &Reply::Exited { pane, status: 0 });
			self.drop_pane(pane);
			self.emit(&Event::PaneClosed { pane, by: from });
		}
		self.saves.dirty = true;
		self.sync_panes();
		self.forget_window(&window, from);
	}

	/// Tells each window that follows it ([`Request::FollowViewers`]) who
	/// else views its key, where that changed since it last heard: so its
	/// user knows, before closing it for good, whether its programs end
	/// ([`Daemon::close_window`]) and who loses them.
	pub(super) fn tell_viewers(&mut self) {
		let changed: Vec<(u64, wire::Viewers)> = self
			.clients
			.iter()
			.filter_map(|(&id, c)| {
				let told = c.key.viewers.as_ref()?;
				if c.key.closed || c.key.every {
					return None;
				}
				let now = self.viewers_of(id, &c.key.window);
				(now != *told).then_some((id, now))
			})
			.collect();
		for (id, viewers) in changed {
			self.send(id, &Reply::Viewers(viewers.clone()));
			if let Some(client) = self.clients.get_mut(&id) {
				client.key.viewers = Some(viewers);
			}
		}
	}

	/// Who views window key `window` besides client `id`: the windows that
	/// hold it, and those showing every window (phones) with a pane of it
	/// on screen, which hold nothing.
	fn viewers_of(&self, id: u64, window: &str) -> wire::Viewers {
		let mut viewers = wire::Viewers::default();
		for (_, c) in self.clients.iter().filter(|&(&other, _)| other != id) {
			if c.holds(window) {
				viewers.keeping.push(c.viewer());
			} else if c.conn.ready
				&& c.key.every
				&& !c.key.closed
				&& c
					.view
					.shown
					.iter()
					.any(|pane| self.panes.get(pane).is_some_and(|p| p.window == window))
			{
				viewers.losing.push(c.viewer());
			}
		}
		for names in [&mut viewers.keeping, &mut viewers.losing] {
			names.sort_unstable();
			names.dedup();
		}
		viewers
	}

	/// Forgets window key `window`'s structure on client `by`'s behalf, so
	/// no launch reopens it, and tells the windows that held it, or its part
	/// of the structures together: else they would keep it, and the next
	/// edit of theirs would be refused as made over a stale structure. The
	/// key's revision moves on for as long as one of them is left, so an
	/// edit still on its way over the structure that went is refused and
	/// brings nothing back.
	pub(super) fn forget_window(&mut self, window: &str, by: u64) {
		let revision = self.windows.forget(window);
		if let Some(frame) = framed(&Reply::Layout { json: String::from("{}"), revision }) {
			for client in self
				.clients
				.values()
				.filter(|c| c.conn.ready && c.conn.kind.is_window() && c.key.shows(window))
			{
				let _ = client.conn.tx.send(frame.clone());
			}
		}
		self.retire_revision(window);
		self.saves.relaid = true;
		self.tell_every(None, None);
		self.emit(&Event::LayoutChanged { by });
	}

	/// Drops window key `window`'s revision once the daemon keeps no
	/// structure for the key and no client is left to edit over it (one yet
	/// to be welcomed holds none). The structures together did not change,
	/// so their revision stays.
	pub(super) fn retire_revision(&mut self, window: &str) {
		let used = self
			.clients
			.values()
			.any(|c| c.conn.ready && !c.key.every && c.key.window == window);
		if !used && !self.windows.layouts.contains_key(window) {
			self.windows.revisions.remove(window);
		}
	}

	/// Client `id` may have used ids of its block ([`Client::spent`]).
	pub(super) fn spend(&mut self, id: u64) {
		if let Some(client) = self.clients.get_mut(&id) {
			client.key.spent = true;
		}
	}

	/// The window key whose window a CLI `from`'s `tern open` (`request`:
	/// `open::Request` JSON) goes to: the one whose structure holds the
	/// pane it runs in, where the pane is shown even when the CLI's own key
	/// (`$TERN_WINDOW_KEY`, set when the pane started) names another, such
	/// as a key a window on another machine no longer shows
	/// (tern-sdk#339); else the CLI's key ([`Self::window_of`]).
	pub(super) fn open_key(&self, from: u64, request: &str) -> String {
		let pane = serde_json::from_str::<serde_json::Value>(request)
			.ok()
			.and_then(|r| r.get("pane")?.as_u64());
		let own = self.window_of(from);
		let Some(pane) = pane else {
			return own;
		};
		if self
			.windows
			.layouts
			.get(&own)
			.is_some_and(|l| pane_ids(l).contains(&pane))
		{
			return own;
		}
		self
			.windows
			.layouts
			.iter()
			.find(|(_, layout)| pane_ids(layout).contains(&pane))
			.map_or(own, |(key, _)| key.clone())
	}

	/// The pane that launched a JSON script, found from its socket peer
	/// rather than the focused window or a window key saved at launch.
	pub(super) fn browser_script_pane(&self, mut pid: u32) -> Option<u64> {
		let daemon = std::process::id();
		for _ in 0..32 {
			if pid <= 1 || pid == daemon {
				break;
			}
			if let Some((&pane, _)) = self
				.panes
				.iter()
				.find(|(_, p)| p.exited.is_none() && p.term.child_pid() == Some(pid))
			{
				return Some(pane);
			}
			pid = process::parent(pid)?;
		}
		None
	}

	/// The window key of client `id` (empty when it is gone).
	pub(super) fn window_of(&self, id: u64) -> String {
		self
			.clients
			.get(&id)
			.map_or_default(|c| c.key.window.clone())
	}

	/// An aggregate window may launch into any of its visible sessions.
	pub(super) fn session_start_folder(&self, from: u64, session: u64) -> Option<String> {
		let key = &self.clients.get(&from)?.key;
		self
			.windows
			.layouts
			.iter()
			.filter(|(window, _)| key.sees(window))
			.find_map(|(_, layout)| saved_start_folder(layout, session))?
	}

	/// Whether client `from` may set the host's default theme, surface
	/// settings, scrollback, prompt config and preview: any but a window on
	/// another machine ([`ClientKind::Remote`]), which may only while none
	/// of the daemon's own user's windows is attached, so a phone or
	/// another computer showing this machine's panes doesn't restyle them
	/// under its owner (who sent them on attach; they stay when it goes).
	pub(super) fn sets_looks(&self, from: u64) -> bool {
		self
			.clients
			.get(&from)
			.is_some_and(|c| c.conn.kind != ClientKind::Remote)
			|| !self.has_local_window()
	}

	fn has_local_window(&self) -> bool {
		self
			.clients
			.values()
			.any(|c| c.conn.ready && c.conn.kind == ClientKind::Window && !c.key.closed)
	}

	/// The active viewer's colors for a new terminal, or `None` when no
	/// eligible viewer has reported a theme.
	pub(super) fn terminal_theme(&self, pane: u64, window: &str) -> Option<&stencil_term::Theme> {
		viewer_theme(&self.clients, &self.windows, self.has_local_window(), pane, window)
	}

	/// Apply each pane's current viewer theme, keeping the colors its program
	/// set; an unattended pane keeps its colors.
	pub(super) fn refresh_terminal_themes(&mut self) {
		self.apply_terminal_themes(stencil_term::Screen::rebase_theme);
	}

	/// Gives each pane whose viewer theme is not the one it has that theme
	/// through `apply`.
	pub(super) fn apply_terminal_themes(
		&mut self,
		apply: fn(&mut stencil_term::Screen, stencil_term::Theme),
	) {
		let local = self.has_local_window();
		for (&id, pane) in &mut self.panes {
			if pane.open
				&& pane.sleep.is_awake()
				&& let Some(theme) = viewer_theme(&self.clients, &self.windows, local, id, &pane.window)
				&& pane.term.screen().palette().theme() != theme
			{
				pane.term.respond(|s| apply(s, *theme));
			}
		}
	}

	/// Client `from`'s sizes apply to its window key's panes from now on (for
	/// one showing every window, to those of each key it sized panes of), as
	/// [`Daemon::take_key_sizes`] says.
	pub(super) fn take_sizes(&mut self, from: u64) {
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let keys = if client.key.every {
			let mut keys: Vec<String> = client
				.view
				.sizes()
				.filter_map(|(pane, _)| self.panes.get(&pane).map(|p| p.window.clone()))
				.collect();
			keys.sort_unstable();
			keys.dedup();
			keys
		} else {
			vec![client.key.window.clone()]
		};
		for key in keys {
			self.take_key_sizes(from, &key);
		}
	}

	/// Client `from`'s sizes apply to window key `window`'s panes from now
	/// on: each of them takes the size the client last asked for, which went
	/// unapplied while another window's applied.
	fn take_key_sizes(&mut self, from: u64, window: &str) {
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let sizes: Vec<(u64, (u16, u16, u16, u16))> = client
			.view
			.sizes()
			.filter(|(pane, _)| self.panes.get(pane).is_some_and(|p| p.window == window))
			.collect();
		self.windows.sizing.insert(window.to_owned(), from);
		for (pane, size) in sizes {
			self.resize_pane(pane, size);
		}
		self.tell_checkouts(window);
	}

	/// [`Daemon::tell_checkout`] for each pane of window key `window`: a
	/// window took its sizes.
	pub(super) fn tell_checkouts(&mut self, window: &str) {
		let panes: Vec<u64> = self
			.panes
			.iter()
			.filter(|(_, p)| p.window == window)
			.map(|(&id, _)| id)
			.collect();
		for pane in panes {
			self.tell_checkout(pane);
		}
	}

	/// Tells pane `pane`'s live surface whether the window whose sizes apply
	/// to it reads its checkout and shows it itself (TSP `checkout`), as
	/// that window last said ([`Request::Checkout`]), where that or the
	/// surface changed since its program last heard. A holder that said
	/// nothing yet, or that tells its programs itself (below
	/// [`wire::CHECKOUT_LEVEL`]), has no say: the program keeps what it
	/// heard.
	pub(super) fn tell_checkout(&mut self, pane: u64) {
		let Some(shown) = self.checkout_of(pane) else {
			return;
		};
		let Some(p) = self.panes.get_mut(&pane) else {
			return;
		};
		let live = p.term.screen().surfaces().live();
		let told = (live.map(|s| s.key()), shown);
		if self.windows.checkouts.get(&pane) == Some(&told) {
			return;
		}
		let sf = live.map(|s| s.id().to_owned());
		self.windows.checkouts.insert(pane, told);
		if let Some(sf) = sf {
			let event = serde_json::json!({"ev": "checkout", "sf": sf, "shown": shown});
			p.term.respond(|s| s.surface_event(&event));
		}
	}

	/// What the window whose sizes apply to pane `pane` last said of its
	/// checkout; `None` while no window holds them, or the holder has no say
	/// ([`Daemon::tell_checkout`]).
	fn checkout_of(&self, pane: u64) -> Option<bool> {
		let holder = self.windows.sizing.get(&self.panes.get(&pane)?.window)?;
		let client = self
			.clients
			.get(holder)
			.filter(|c| c.conn.version >= wire::CHECKOUT_LEVEL)?;
		client.view.checkout(pane)
	}

	/// Client `id` left: another window of each key whose sizes it held
	/// takes them (this machine's own first), so its programs don't keep
	/// the size of a phone that went away.
	pub(super) fn sizes_left(&mut self, id: u64) {
		for window in self.windows.release_sizes(id) {
			let next = self
				.clients
				.iter()
				.filter(|(_, c)| {
					c.conn.ready
						&& c.conn.kind.is_window()
						&& !c.key.closed
						&& c.key.sees(&window)
						&& c.view.sized()
				})
				.max_by_key(|&(&conn, c)| (c.conn.kind == ClientKind::Window, conn))
				.map(|(&conn, _)| conn);
			if let Some(next) = next {
				self.take_key_sizes(next, &window);
			}
		}
	}

	/// Whether layout writes from `id` can omit folders they do not know.
	pub(super) fn legacy_layout_writer(&self, id: u64) -> bool {
		self
			.clients
			.get(&id)
			.is_some_and(|client| client.conn.version < wire::SESSION_START_FOLDER_LEVEL)
	}

	/// Adopts structure `json` client `by` made for window key `window`, as
	/// [`Daemon::relay_key`] does, and tells the windows showing every
	/// window the structures together when it is a window's key. Returns
	/// the key's revision now ([`Daemon::revision_of`]).
	pub(super) fn relay_layout(&mut self, by: u64, window: String, json: String) -> u64 {
		let json = if self.legacy_layout_writer(by) {
			self
				.windows
				.layouts
				.get(&window)
				.and_then(|kept| restore_legacy_folders(kept, &json))
				.unwrap_or(json)
		} else {
			json
		};
		let every = window_key(&window);
		let reveal = every.then(|| self.follow_reveal(&json)).flatten();
		let revision = self.relay_key(by, window, json);
		if every {
			self.tell_every(None, reveal);
		}
		revision
	}

	/// Adopts structure `json` client `by` made for window key `window`:
	/// relays it to the key's own windows (but `by`, when it is one of them
	/// and has it already; not those showing every window, which hear the
	/// structures together: [`Daemon::tell_every`]), gives them the panes it
	/// names and keeps it for the key's next window, but for the pane it asks
	/// windows to show ([`without_reveal`]). Panes it takes from
	/// another key (a window of this process handed one to another,
	/// `session::Handoff`) are listed again to both keys' windows
	/// ([`Daemon::relist`]). Returns the key's revision now.
	pub(super) fn relay_key(&mut self, by: u64, window: String, mut json: String) -> u64 {
		let mut named = Vec::new();
		if let Some(updated) = edit_panes(&json, |id, pane| {
			named.push(id);
			keep_terminal_role(&mut self.windows.terminals, id, pane)
		}) {
			json = updated;
		}
		// Another window whose blocks are all closed is forgotten
		// (no launch reopens it); the first window's stays, as does one
		// showing a remote host's session (its sessions are there, and it
		// reopens to show them again) and one holding sessions its user
		// kept empty (tern-sdk#656): only closing them ends them.
		let kept =
			!named.is_empty() || window.is_empty() || shows_remote(&json) || keeps_sessions(&json);
		// A structure that goes moves the revision on as well: the key's
		// windows hear it and edit over it next, while an edit they made
		// over the one before, still on its way, is refused.
		let revision = self.windows.revise(&window);
		if let Some(frame) = framed(&Reply::Layout { json: json.clone(), revision }) {
			for (_, client) in self.clients.iter().filter(|&(&id, c)| {
				id != by
					&& c.conn.ready
					&& c.conn.kind.is_window()
					&& !c.key.every
					&& c.key.window == window
			}) {
				let _ = client.conn.tx.send(frame.clone());
			}
		}
		let (mut moved, mut keys) = (Vec::new(), Vec::new());
		for &id in &named {
			if let Some(p) = self.panes.get_mut(&id)
				&& p.window != window
			{
				let left = std::mem::replace(&mut p.window, window.clone());
				tracing::debug!(id, from = %left, to = %window, "pane changed window keys");
				moved.push(id);
				if !keys.contains(&left) {
					keys.push(left);
				}
			}
		}
		if !moved.is_empty() {
			keys.push(window.clone());
			self.refresh_terminal_themes();
			self.tell_viewers();
			self.relist(&moved, &keys);
		}
		if kept {
			let json = without_reveal(&json).unwrap_or(json);
			self.windows.layouts.insert(window, json);
		} else {
			self.windows.layouts.remove(&window);
			// A window showing every window may have emptied a key no client
			// uses: none leaves it later.
			self.retire_revision(&window);
		}
		#[cfg(hosts)]
		self.refresh_board_targets();
		self.saves.relaid = true;
		self.tell_notes();
		self.emit(&Event::LayoutChanged { by });
		revision
	}

	/// Adopts structure `json` client `by` (a script or a window) edited
	/// from window key `window`'s at revision `base`, as
	/// [`Daemon::relay_layout`] does (for a window showing every window,
	/// from the structures together, as [`Daemon::relay_every`] does), only
	/// while that is still the key's ([`Request::SwapLayout`]), or the one
	/// `by` is known to hold since ([`KeyState::known`]): else another
	/// client's came in meanwhile, which `by` is to edit again (a script) or
	/// has coming to it and makes its edit again over (a window). Answers
	/// whether it went in and the key's revision now.
	pub(super) fn swap_layout(&mut self, by: u64, id: u64, base: u64, json: String) {
		let Some((known, every)) = self.clients.get(&by).map(|c| (c.key.known, c.key.every)) else {
			return;
		};
		let window = self.window_of(by);
		let now = if every {
			self.windows.every
		} else {
			self.windows.revision_of(&window)
		};
		let base = base.max(known);
		let swapped = base == now;
		let revision = if swapped {
			let revision = if every {
				self.relay_every(by, &json)
			} else {
				self.relay_layout(by, window, json)
			};
			if let Some(client) = self.clients.get_mut(&by) {
				client.key.known = revision;
			}
			revision
		} else {
			tracing::debug!(client = by, window = %window, base, now, "stale structure edit refused");
			now
		};
		self.send(by, &Reply::LayoutSwapped { id, swapped, revision });
	}

	/// The revision of window key `window`'s structure (0: it has none):
	/// [`Windows::revision_of`].
	pub(super) fn revision_of(&self, window: &str) -> u64 {
		self.windows.revision_of(window)
	}
}
