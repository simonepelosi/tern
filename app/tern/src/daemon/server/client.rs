//! One connection as the daemon keeps it ([`Client`]), what it sees of the
//! panes ([`View`]) and its pane flow control ([`PaneFlow`]).

use super::*;

/// Per-pane ordinary byte credit granted to each `CREDIT_LEVEL` viewer.
/// Bounds in-flight mirror memory per pane while keeping high-throughput
/// streaming saturated.
pub(super) const PANE_CREDIT: u64 = 4 << 20;

/// Maximum aggregate ordinary pane-stream bytes outstanding across all panes of
/// one `CREDIT_LEVEL` viewer (kept well below the 16 MiB transport outbox cap
/// so pane floods cannot exhaust the connection budget).
pub(super) const CLIENT_PANE_CREDIT: u64 = 8 << 20;

/// Ordinary outbox headroom reserved for control/non-pane replies when sending
/// pane-stream frames to a `CREDIT_LEVEL` viewer; hitting this pauses the pane
/// instead of closing the connection.
pub(super) const PANE_OUTBOX_HEADROOM: usize = 4 << 20;

/// Minimum returned credit required before resuming a paused pane, avoiding
/// thrashing between pause and checkpoint on tiny trickle parses.
pub(super) const PANE_RESUME_CREDIT: u64 = 1 << 20;

/// Parsed credit outlives the daemon's socket write. Bound ordinary
/// payloads still in the relay's queues, leaving its control headroom.
const RELAY_PANE_LIMIT: u64 = (crate::daemon::outbox::BACKLOG - PANE_OUTBOX_HEADROOM) as u64;

/// One connection: a window, a script, or a client on another machine.
pub(super) struct Client {
	/// Its reply queue, protocol and identity.
	pub(super) conn:      Conn,
	/// The events it hears.
	pub(super) events:    Events,
	/// Its sessions on this machine.
	pub(super) sessions:  Sessions,
	/// What it offers to do for the daemon.
	pub(super) offers:    Offers,
	/// The window key it shows or scripts.
	pub(super) key:       KeyState,
	/// What it sees of the panes.
	pub(super) view:      View,
	/// Its terminal colors, reported on attachment and appearance changes.
	pub(super) theme:     Option<Box<stencil_term::Theme>>,
	/// It follows what the panes ask of their user
	/// ([`Request::Attention`]).
	pub(super) attention: bool,
	/// Its app left the front ([`Request::Presence`]) and has not come
	/// back: its user looks at nothing here, so what the panes ask is
	/// pushed.
	#[cfg(hosts)]
	pub(super) away:      bool,
}

/// What a connection is: its reply queue, protocol and who it is.
pub(super) struct Conn {
	/// Its byte-budgeted reply queue, shared with its workers.
	pub(super) tx:          Outbox,
	/// It said hello with the right version.
	pub(super) ready:       bool,
	/// The protocol level its hello gave ([`wire::VERSION`] of its build).
	pub(super) version:     u32,
	/// Who it is: what the network service verified, else the daemon's
	/// own user.
	pub(super) identity:    Identity,
	/// What it is (a hello the network service stamped is remote).
	pub(super) kind:        ClientKind,
	/// When it said hello, in milliseconds since the Unix epoch.
	pub(super) since:       u64,
	/// The process at the other end, where the system says: a restart ends
	/// it when the window hangs ([`restart`]).
	pub(super) pid:         Option<u32>,
	/// A JSON script ([`json`]): it says only hello and its ops, so it hears
	/// only its welcome and their answers, through [`Self::frame`] (forks
	/// through [`json::fork_answer`]).
	pub(super) json:        Option<JsonScript>,
	/// True only for a direct native local client (`Hello.native`, local
	/// `Window`/`Cli`, never a web relay or remote host).
	pub(super) native:      bool,
	/// Authoritative allowlisted graphical-session snapshot reported by this
	/// native local client ([`Request::SessionEnv`]); `None` when none was
	/// reported or for non-native clients.
	pub(super) session_env: Option<Vec<(String, String)>>,
}

/// The routing context of a JSON script on the daemon socket.
#[derive(Clone, Copy)]
pub(super) struct JsonScript {
	/// The pane that launched the peer, if identified from its process tree.
	pub(super) pane: Option<u64>,
}

/// A connection's window key: which it shows, its id block and the
/// structure revision it holds.
#[derive(Default)]
pub(super) struct KeyState {
	/// The window key it shows or scripts (empty: the first window).
	pub(super) window:  String,
	/// The next id of the block its welcome gave it, for what the daemon
	/// makes on its behalf (a JSON script's forks).
	pub(super) next_id: u64,
	/// It spawned a block or sent a layout, which may name ids of its block:
	/// a script that did neither hands the block back when it leaves.
	pub(super) spent:   bool,
	/// The newest revision of its key's structure it is known to hold: the
	/// one its welcome carried, or the one its last structure kept got
	/// ([`Request::SwapLayout`]). An edit it sends goes in over that one
	/// even when its `base` is older: a window that sends edits one after
	/// another before hearing back builds each over its own last.
	pub(super) known:   u64,
	/// Its window closed for good ([`Request::CloseWindow`]): it no longer
	/// shows its key, though its connection has not ended yet.
	pub(super) closed:  bool,
	/// It shows every window's sessions at once ([`Request::Hello`]'s
	/// `every`: a phone): it hears every window key's panes and their
	/// structures together ([`Daemon::every_layout`]), and its edits go
	/// back into each key's ([`Daemon::relay_every`]). `window` is then
	/// only where the panes it starts begin, before its structure names
	/// them.
	pub(super) every:   bool,
	/// Its user asked for this window or has had its panes on screen
	/// ([`Request::Viewed`]), rather than a launch attaching it on its own.
	/// One too old to say ([`wire::VIEWERS_LEVEL`]) counts as viewed: its
	/// user may be working in it.
	pub(super) viewed:  bool,
	/// Who else views its key, as it last heard ([`Reply::Viewers`]);
	/// `None` while it does not follow that ([`Request::FollowViewers`]).
	pub(super) viewers: Option<wire::Viewers>,
}

impl KeyState {
	/// Whether it hears window key `key`'s panes: those of its own key, or
	/// of every window key ([`window_key`]) when it shows them all.
	pub(super) fn sees(&self, key: &str) -> bool {
		self.window == key || (self.every && window_key(key))
	}

	/// Whether it is a window of window key `key`: its own, unless it closed
	/// for good or shows every window. Such a window of this machine keeps
	/// launches from reopening the key ([`Daemon::shown_here`]).
	pub(super) fn shows(&self, key: &str) -> bool {
		!self.closed && !self.every && self.window == key
	}
}

/// What a window offers to do for the daemon.
#[derive(Default)]
pub(super) struct Offers {
	/// A window that runs browser ops ([`Request::Browsers`]): a local one,
	/// or a remote client from [`wire::REMOTE_BROWSERS_LEVEL`] on.
	pub(super) browsers:   bool,
	/// A window that takes relayed opens ([`Request::Opens`]).
	pub(super) opens:      bool,
	/// A local window that runs relayed control lines
	/// ([`Request::Controls`]).
	pub(super) controls:   bool,
	/// A local window that starts Tern again when a restart asks
	/// ([`Request::Relaunches`]).
	pub(super) relaunches: bool,
	/// A client on another machine that hosts the live audio of the panes
	/// it shows ([`Request::LiveAudio`], [`wire::LIVE_AUDIO_LEVEL`]).
	pub(super) live_audio: bool,
}

/// What a window sees of the panes: one entry per pane it sized, synced or
/// streams to, plus its flow-control totals, so a pane leaves in one step.
#[derive(Default)]
pub(super) struct View {
	/// What it holds of each pane; an entry with nothing left is removed.
	panes:            HashMap<u64, Viewed>,
	/// Ordinary bytes outstanding across all panes, including the bulk pane.
	in_flight:        u64,
	/// At most one oversized delivery (a checkpoint or an asset group) per
	/// viewer, independent of its ordinary credit.
	bulk:             Option<Bulk>,
	/// The panes it shows now, as it last said ([`Request::Shown`]).
	pub(super) shown: Vec<u64>,
	/// It said what it shows at least once: until then it has no say in
	/// which panes are seen ([`super::Daemon::tell_sight`]).
	pub(super) said:  bool,
}

/// Credits return in stream order for each pane. Keep the position of the
/// bulk reservation between the ordinary bytes sent before and after it.
struct Bulk {
	pane:   u64,
	before: u64,
	left:   u64,
	/// Its frames charged as ordinary at the relay. Keep them reserved
	/// until the entire group is acknowledged; a partial refund need not
	/// coincide with any particular transport frame.
	relay:  u64,
}

/// A blob a metered window asked for ([`Request::Blobs`]), waiting for its
/// pane's credit.
enum WantedBlob {
	/// Not looked up yet.
	Id(String),
	/// Looked up and framed, then refused for lack of credit: a retry
	/// neither reloads nor re-encodes it.
	Framed([SharedFrame; 2]),
}

/// What a window holds of one pane.
#[derive(Default)]
struct Viewed {
	/// The size it last asked for the pane (cols, rows, pixel width and
	/// height), applied or not: the pane takes it when its sizes come to
	/// apply ([`Daemon::take_sizes`]).
	size:     Option<(u16, u16, u16, u16)>,
	/// It brought the pane's mirror into sync ([`Request::Sync`]), if it
	/// pulls its screens ([`Client::pulls`]): only synced panes reach it.
	synced:   bool,
	/// Flow control for a [`wire::CREDIT_LEVEL`] window: unacknowledged
	/// bytes and whether delivery waits for credit or outbox headroom.
	flow:     Option<PaneFlow>,
	/// Whether it reads the pane's checkout and shows it itself, as it last
	/// said ([`Request::Checkout`]); `None`: it never said.
	checkout: Option<bool>,
	/// Blobs it asked for and has yet to be sent, oldest first.
	blobs:    VecDeque<WantedBlob>,
}

impl Viewed {
	/// Holds nothing: no size, not in sync, no flow, nothing said of its
	/// checkout, no blobs owed.
	const fn is_empty(&self) -> bool {
		self.size.is_none()
			&& !self.synced
			&& self.flow.is_none()
			&& self.checkout.is_none()
			&& self.blobs.is_empty()
	}
}

impl View {
	/// Records the size this window last asked for `pane`.
	pub(super) fn ask(&mut self, pane: u64, size: (u16, u16, u16, u16)) {
		self.panes.entry(pane).or_default().size = Some(size);
	}

	/// The sizes it asked for its panes.
	pub(super) fn sizes(&self) -> impl Iterator<Item = (u64, (u16, u16, u16, u16))> + '_ {
		self
			.panes
			.iter()
			.filter_map(|(&pane, viewed)| Some((pane, viewed.size?)))
	}

	/// Records whether this window reads `pane`'s checkout and shows it
	/// itself ([`Request::Checkout`]).
	pub(super) fn say_checkout(&mut self, pane: u64, shown: bool) {
		self.panes.entry(pane).or_default().checkout = Some(shown);
	}

	/// Whether it reads `pane`'s checkout and shows it itself, as it last
	/// said; `None`: it never said.
	pub(super) fn checkout(&self, pane: u64) -> Option<bool> {
		self.panes.get(&pane)?.checkout
	}

	/// Notes blobs `ids` it asked for of `pane`, after those it waits for.
	pub(super) fn want_blobs(&mut self, pane: u64, ids: Vec<String>) {
		if ids.is_empty() {
			return;
		}
		let wanted = &mut self.panes.entry(pane).or_default().blobs;
		wanted.extend(ids.into_iter().map(WantedBlob::Id));
	}

	/// The panes it waits for blobs of.
	fn wanting_blobs(&self) -> impl Iterator<Item = u64> + '_ {
		self
			.panes
			.iter()
			.filter(|(_, viewed)| !viewed.blobs.is_empty())
			.map(|(&pane, _)| pane)
	}

	/// Whether it asked a size for any pane.
	pub(super) fn sized(&self) -> bool {
		self.panes.values().any(|viewed| viewed.size.is_some())
	}

	/// Whether it brought `pane`'s mirror into sync.
	pub(super) fn synced(&self, pane: u64) -> bool {
		self.panes.get(&pane).is_some_and(|viewed| viewed.synced)
	}

	/// `pane` is in sync with a fresh mirror: its old flow is forgotten and,
	/// when the window is metered, a fresh one starts.
	pub(super) fn start(&mut self, pane: u64, metered: bool) {
		self.reset(pane, metered);
		self.panes.entry(pane).or_default().synced = true;
	}

	/// `pane` is in sync again over its existing mirror: a paused flow
	/// resumes with no frame after the last output marker sent.
	pub(super) fn resumed(&mut self, pane: u64) {
		let viewed = self.panes.entry(pane).or_default();
		viewed.synced = true;
		if let Some(flow) = &mut viewed.flow {
			flow.paused_at = None;
			flow.wait_bulk = None;
			flow.prefix_sent = false;
		}
	}

	/// `pane` falls out of sync: its flow is forgotten, its size kept.
	pub(super) fn unsync(&mut self, pane: u64) {
		self.forget_flow(pane);
		if let Some(viewed) = self.panes.get_mut(&pane) {
			viewed.synced = false;
		}
		self.prune(pane);
	}

	/// `pane` is gone: everything held of it goes, its credit returned.
	pub(super) fn forget(&mut self, pane: u64) {
		self.forget_flow(pane);
		self.panes.remove(&pane);
	}

	/// Pauses live delivery of `pane`, the last `seq` delivered being `at`.
	pub(super) fn pause(&mut self, pane: u64, at: u64) {
		self.flow_mut(pane).paused_at = Some(at);
	}

	/// Bytes sent for `pane` and not yet acknowledged.
	pub(super) fn in_flight(&self, pane: u64) -> u64 {
		self.flow(pane).map_or(0, |flow| flow.in_flight)
	}

	/// Whether any pane waits paused for credit or headroom.
	pub(super) fn any_paused(&self) -> bool {
		self.paused().next().is_some()
	}

	/// `pane`'s flow, started when it has none.
	pub(super) fn flow_mut(&mut self, pane: u64) -> &mut PaneFlow {
		self
			.panes
			.entry(pane)
			.or_default()
			.flow
			.get_or_insert_default()
	}

	/// `pane`'s flow, if it has one.
	fn flow(&self, pane: u64) -> Option<&PaneFlow> {
		self.panes.get(&pane)?.flow.as_ref()
	}

	/// The paused panes and the `seq` each paused after.
	fn paused(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
		self
			.panes
			.iter()
			.filter_map(|(&pane, viewed)| Some((pane, viewed.flow?.paused_at?)))
	}

	/// Forgets `pane`'s flow and, when metered, starts a fresh one: its
	/// mirror starts with a fresh empty inbox.
	fn reset(&mut self, pane: u64, metered: bool) {
		self.forget_flow(pane);
		if metered {
			self.panes.entry(pane).or_default().flow = Some(PaneFlow::default());
		}
	}

	/// Drops `pane`'s flow, returning its unacknowledged bytes to the totals.
	fn forget_flow(&mut self, pane: u64) {
		let Some(flow) = self
			.panes
			.get_mut(&pane)
			.and_then(|viewed| viewed.flow.take())
		else {
			return;
		};
		let bulk = self.bulk.take_if(|bulk| bulk.pane == pane);
		self.in_flight -= flow.in_flight - bulk.map_or(0, |bulk| bulk.left);
		self.prune(pane);
	}

	/// Removes `pane`'s entry when it holds nothing.
	fn prune(&mut self, pane: u64) {
		if self.panes.get(&pane).is_some_and(Viewed::is_empty) {
			self.panes.remove(&pane);
		}
	}

	/// Charges `bytes` sent for `pane`: past a pane's ordinary window they
	/// make it the bulk pane, else they count toward the total.
	pub(super) fn charge(&mut self, pane: u64, bytes: u64, relay: u64) {
		let flow = self.flow_mut(pane);
		let before = flow.in_flight;
		flow.in_flight += bytes;
		if bytes > PANE_CREDIT {
			debug_assert!(self.bulk.is_none());
			self.bulk = Some(Bulk { pane, before, left: bytes, relay });
		} else {
			self.in_flight += bytes;
		}
	}

	/// Returns `bytes` of parsed credit for `pane`, if it has a flow.
	fn credit(&mut self, pane: u64, bytes: u64) {
		let Some(flow) = self
			.panes
			.get_mut(&pane)
			.and_then(|viewed| viewed.flow.as_mut())
		else {
			return;
		};
		let delta = bytes.min(flow.in_flight);
		flow.in_flight -= delta;
		let mut ordinary = delta;
		if let Some(bulk) = self.bulk.as_mut().filter(|bulk| bulk.pane == pane) {
			let before = bulk.before.min(delta);
			bulk.before -= before;
			let paid = bulk.left.min(delta - before);
			bulk.left -= paid;
			ordinary -= paid;
			if bulk.left == 0 {
				self.bulk = None;
			}
		}
		self.in_flight -= ordinary;
	}

	/// One bulk group, with room for other panes and control even at a
	/// relay whose ordinary-sized pieces haven't finished writing.
	const fn has_bulk(&self, relay: u64) -> bool {
		self.bulk.is_none()
			&& self.in_flight.saturating_add(relay) <= RELAY_PANE_LIMIT - PANE_RESUME_CREDIT
	}

	/// Whether this delivery fits the pane, viewer and relay windows.
	pub(super) fn has_credit(&self, pane: u64, bytes: u64, relay: u64) -> bool {
		if bytes > PANE_CREDIT {
			return self.has_bulk(relay);
		}
		let bulk = self.bulk.as_ref().filter(|bulk| bulk.pane == pane);
		let ordinary = self.in_flight(pane) - bulk.map_or(0, |bulk| bulk.left);
		let total = self.in_flight.saturating_add(bytes);
		ordinary.saturating_add(bytes) <= PANE_CREDIT
			&& total <= CLIENT_PANE_CREDIT
			&& self
				.bulk
				.as_ref()
				.is_none_or(|bulk| total + bulk.relay <= RELAY_PANE_LIMIT)
	}

	/// Whether paused `pane` has its old inbox acknowledged and the total
	/// window enough room back to resume.
	fn can_resume(&self, pane: u64) -> bool {
		// Finish everything from the old inbox before replacing it. Its final
		// credit must never be mistaken for consumption of the new stream.
		self.in_flight(pane) == 0
			&& CLIENT_PANE_CREDIT.saturating_sub(self.in_flight) >= PANE_RESUME_CREDIT
			&& self
				.flow(pane)
				.and_then(|flow| flow.wait_bulk)
				.is_none_or(|relay| self.has_bulk(relay))
	}
}

/// Per-pane flow-control state for one [`wire::CREDIT_LEVEL`] viewer.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PaneFlow {
	/// Output/blob/image bytes sent to this viewer's mirror and not yet
	/// acknowledged via [`Request::PaneCredit`].
	pub(super) in_flight:   u64,
	/// When `Some(seq)`, live delivery for this pane is paused (last `seq`
	/// delivered before pausing) because credit or outbox headroom ran out;
	/// once credit returns, the daemon catches this pane up via replay or a
	/// live checkpoint without dropping the connection.
	pub(super) paused_at:   Option<u64>,
	/// A bulk catch-up couldn't reserve credit. Remember only its ordinary
	/// relay footprint, not the serialized checkpoint; don't rebuild it
	/// every daemon turn while the same reservation is unavailable.
	wait_bulk:              Option<u64>,
	/// A frame after the last output marker already reached the viewer.
	pub(super) prefix_sent: bool,
}

impl Client {
	/// A fresh connection that has not said hello: a window of the daemon's
	/// own user until its hello says otherwise.
	pub(super) fn new(tx: Outbox, pid: Option<u32>, identity: Identity) -> Self {
		Self {
			conn:               Conn {
				tx,
				ready: false,
				version: 0,
				identity,
				kind: ClientKind::Window,
				since: 0,
				pid,
				json: None,
				native: false,
				session_env: None,
			},
			events:             Events::NONE,
			sessions:           Sessions::default(),
			offers:             Offers::default(),
			key:                KeyState::default(),
			view:               View::default(),
			theme:              None,
			attention:          false,
			#[cfg(hosts)]
			away:               false,
		}
	}

	/// A window that pulls each pane's screen ([`wire::PULL_LEVEL`]): its
	/// welcome brings none, and a pane's replies reach it only once it
	/// synced that pane.
	pub(super) const fn pulls(&self) -> bool {
		self.conn.version >= wire::PULL_LEVEL && self.conn.kind.is_window()
	}

	/// Whether this window can use PIDs from the daemon's machine.
	pub(super) fn takes_child_pid(&self) -> bool {
		self.conn.kind == ClientKind::Window && self.conn.version >= wire::CHILD_PID_LEVEL
	}

	/// A window that speaks per-pane parsed-byte credit
	/// ([`wire::CREDIT_LEVEL`]).
	pub(super) const fn metered(&self) -> bool {
		self.conn.version >= wire::CREDIT_LEVEL
			&& self.conn.kind.is_window()
			&& self.conn.json.is_none()
	}

	/// Whether pane `pane`'s replies reach it (when it shows the pane).
	pub(super) fn hears(&self, pane: u64) -> bool {
		!self.pulls() || self.view.synced(pane)
	}

	/// Whether pane `pane` is currently paused on flow control for this viewer.
	pub(super) fn pane_paused(&self, pane: u64) -> bool {
		self
			.view
			.flow(pane)
			.is_some_and(|flow| flow.paused_at.is_some())
	}

	/// Drops per-pane flow-control tracking when `pane` leaves this client.
	pub(super) fn forget_pane_flow(&mut self, pane: u64) {
		self.view.forget_flow(pane);
	}

	/// Reserve one complete metered delivery, including its receipt, across
	/// the socket and relay before recording its parsed-credit charge.
	pub(super) fn send_pane_batch<'a>(
		&mut self,
		pane: u64,
		bytes: u64,
		frames: impl Iterator<Item = &'a SharedFrame> + Clone,
	) -> bool {
		let relay = relay_footprint(bytes, frames.clone());
		if !self.view.has_credit(pane, bytes, relay) {
			if bytes > PANE_CREDIT && self.pane_paused(pane) {
				let flow = self.view.flow_mut(pane);
				if relay > RELAY_PANE_LIMIT - PANE_RESUME_CREDIT {
					// No amount of returned credit would make this replay
					// fit. Its checkpoint can use the split bulk transport.
					flow.paused_at = Some(u64::MAX);
				} else {
					flow.wait_bulk = Some(relay);
				}
			}
			return false;
		}
		self.reserve_pane_batch(pane, bytes, relay, frames)
	}

	/// [`Self::send_pane_batch`] for a delivery beside the pane's stream (a
	/// blob its mirror asked for): a refusal leaves the pane's own catch-up
	/// as it was, and the delivery waits for credit on its own.
	fn send_pane_extra<'a>(
		&mut self,
		pane: u64,
		bytes: u64,
		frames: impl Iterator<Item = &'a SharedFrame> + Clone,
	) -> bool {
		let relay = relay_footprint(bytes, frames.clone());
		self.view.has_credit(pane, bytes, relay)
			&& self.reserve_pane_batch(pane, bytes, relay, frames)
	}

	/// Queues a delivery its credit admits, unless the outbox lacks room,
	/// and charges it.
	fn reserve_pane_batch<'a>(
		&mut self,
		pane: u64,
		bytes: u64,
		relay: u64,
		frames: impl Iterator<Item = &'a SharedFrame> + Clone,
	) -> bool {
		if self
			.conn
			.tx
			.try_send_pane_batch(frames, PANE_OUTBOX_HEADROOM)
			.is_err()
		{
			return false;
		}
		self.view.charge(pane, bytes, relay);
		true
	}

	/// Returns `bytes` of parsed credit for `pane`.
	pub(super) fn credit_pane(&mut self, pane: u64, bytes: u64) {
		if bytes != 0 && self.metered() {
			self.view.credit(pane, bytes);
		}
	}

	/// Whether a paused pane `pane` now has enough credit and outbox headroom
	/// to resume live delivery.
	pub(super) fn can_resume_pane(&self, pane: u64) -> bool {
		let outbox_ready = self.conn.tx.ordinary_used()
			<= self
				.conn
				.tx
				.ordinary_limit()
				.saturating_sub(PANE_OUTBOX_HEADROOM);
		self.view.can_resume(pane) && outbox_ready
	}

	/// Whether control relay requests can target this connection.
	pub(super) fn takes_controls(&self) -> bool {
		self.conn.ready && self.conn.kind == ClientKind::Window && self.offers.controls
	}

	/// Whether it keeps window key `key`'s programs running as another
	/// window of the key closes for good ([`Daemon::close_window`]): a
	/// window of the daemon's own user showing it always, one of another
	/// machine or a browser tab once its user viewed it
	/// ([`KeyState::viewed`]).
	pub(super) fn holds(&self, key: &str) -> bool {
		self.conn.ready
			&& self.key.shows(key)
			&& match self.conn.kind {
				ClientKind::Window => true,
				ClientKind::Remote => self.key.viewed,
				ClientKind::Cli | ClientKind::Tray => false,
			}
	}

	/// What another window's user is told it is ([`wire::Viewers`]): who is
	/// behind it, or nothing for a window of the daemon's own user and for
	/// a key known by its fingerprint alone.
	pub(super) fn viewer(&self) -> String {
		if self.conn.kind == ClientKind::Window {
			return String::new();
		}
		let label = self.conn.identity.label();
		if label.starts_with("SHA256:") {
			String::new()
		} else {
			label
		}
	}

	/// What [`Request::Inspect`] and client events tell about it.
	pub(super) fn info(&self, conn: u64) -> ClientInfo {
		ClientInfo {
			conn,
			identity: self.conn.identity.clone(),
			kind: self.conn.kind,
			since: self.conn.since,
			window: Some(self.key.window.clone()),
			controls: self.takes_controls(),
		}
	}

	/// Queues a reply in this connection's protocol. False if it has left
	/// or fallen behind; a reply its protocol skips is not a send failure.
	pub(super) fn send(&self, reply: &Reply) -> bool {
		self
			.frame(reply)
			.is_none_or(|frame| self.conn.tx.send(frame).is_ok())
	}

	/// `reply` as a frame for it: protobuf, or for a JSON script the
	/// replies it reads (`None` for the rest).
	pub(super) fn frame(&self, reply: &Reply) -> Option<Bytes> {
		if self.conn.json.is_none() {
			return framed(reply);
		}
		wire::frame(&json::encode(reply)?)
			.map_err(|error| tracing::warn!(%error, "cannot frame a script reply"))
			.ok()
	}
}

impl Daemon {
	/// Handles [`Request::PaneCredit`] from client `from`: returns parsed-byte
	/// credit for `pane` and resumes paused panes that now have room.
	pub(super) fn pane_credit(&mut self, from: u64, pane: u64, bytes: u64) {
		let Some(client) = self.clients.get_mut(&from) else {
			return;
		};
		client.credit_pane(pane, bytes);
		self.resume_paused_for(from);
		self.send_wanted_blobs(from);
	}

	/// Resumes paused panes and sends waiting blobs across every metered
	/// viewer whose credit and outbox headroom have recovered.
	pub(super) fn resume_deliveries(&mut self) {
		let clients: Vec<u64> = self
			.clients
			.iter()
			.filter(|(_, c)| c.view.any_paused() || c.view.wanting_blobs().next().is_some())
			.map(|(&id, _)| id)
			.collect();
		for id in clients {
			self.resume_paused_for(id);
			self.send_wanted_blobs(id);
		}
	}

	/// Sends metered client `from` the blobs it waits for while each pane's
	/// credit and the outbox allow, the shown panes' first; the rest wait
	/// for credit to return ([`Self::pane_credit`]). A transcript's images
	/// can outweigh all a slow link holds in flight: sent at once, they
	/// would overrun the connection's budget and end it.
	pub(super) fn send_wanted_blobs(&mut self, from: u64) {
		let Some(client) = self.clients.get_mut(&from) else {
			return;
		};
		let mut panes: Vec<(bool, u64)> = client
			.view
			.wanting_blobs()
			.map(|pane| (!client.view.shown.contains(&pane), pane))
			.collect();
		panes.sort_unstable();
		for (_, pane) in panes {
			while let Some(wanted) = client
				.view
				.panes
				.get_mut(&pane)
				.and_then(|v| v.blobs.pop_front())
			{
				let batch = match wanted {
					WantedBlob::Framed(batch) => batch,
					WantedBlob::Id(id) => {
						let Some(blob) = requested_blob(&self.panes, pane, &id) else {
							continue;
						};
						let Some(frame) = shared_frame(&blob, wire::MAX_FRAME + size_of::<u32>()) else {
							continue;
						};
						let Some(receipt) = pane_receipt(pane, pane_charge(&frame)) else {
							continue;
						};
						[frame, receipt]
					},
				};
				if !client.send_pane_extra(pane, pane_charge(&batch[0]), batch.iter()) {
					client
						.view
						.panes
						.get_mut(&pane)
						.expect("waiting pane")
						.blobs
						.push_front(WantedBlob::Framed(batch));
					break;
				}
			}
			client.view.prune(pane);
		}
	}

	/// Resumes paused panes of client `from` (shown panes first) once credit
	/// and outbox headroom allow.
	pub(super) fn resume_paused_for(&mut self, from: u64) {
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		if !client.metered() {
			return;
		}
		let mut paused: Vec<(bool, u64, u64)> = client
			.view
			.paused()
			.map(|(pane, seq)| (!client.view.shown.contains(&pane), pane, seq))
			.collect();
		if paused.is_empty() {
			return;
		}
		paused.sort_unstable();
		let epoch = self.epoch;
		for (_, pane, have) in paused {
			let Some(client) = self.clients.get(&from) else {
				return;
			};
			if !client.can_resume_pane(pane) {
				continue;
			}
			if !self.panes.contains_key(&pane) {
				if let Some(client) = self.clients.get_mut(&from) {
					client.forget_pane_flow(pane);
				}
				continue;
			}
			self.sync_pane(from, pane, epoch, (have != u64::MAX).then_some(have), true);
		}
	}
}

/// The ordinary bytes a delivery charging `bytes` of credit holds at the
/// relay: none counted apart for one within a pane's window, whose charge
/// covers its frames and receipt.
fn relay_footprint<'a>(bytes: u64, frames: impl Iterator<Item = &'a SharedFrame>) -> u64 {
	if bytes > PANE_CREDIT {
		frames.map(SharedFrame::relay_ordinary_bytes).sum()
	} else {
		0
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn forgetting_a_partial_bulk_returns_only_its_panes_reservations() {
		let mut view = View::default();
		let bulk = PANE_CREDIT + 1;
		view.charge(1, 20, 0);
		view.charge(2, PANE_CREDIT, 0);
		view.charge(1, bulk, 1024);
		view.charge(1, PANE_CREDIT - 20, 0);
		assert!(!view.has_credit(1, 1, 0), "ordinary per-pane limit still applies");
		assert!(!view.has_credit(3, 1, 0), "ordinary aggregate limit still applies");
		view.credit(1, 20 + bulk / 2);
		assert!(!view.has_credit(3, bulk, 1024), "the bulk slot is still owned");
		view.forget(1);
		assert_eq!(view.in_flight, PANE_CREDIT, "leave pane 2 charged");
		assert!(view.has_credit(3, bulk, 1024));
		assert!(view.has_credit(3, PANE_CREDIT, 0));
	}
}
