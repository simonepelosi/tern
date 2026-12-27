//! The window's side of canvases: [`Canvases`] keeps one link per host (its
//! daemon's canvas hub, or a hub in process when there is no daemon) and
//! the sync state of every canvas the window opened.
//!
//! The window's replica of a canvas (its `stencil_canvas` document,
//! selection, undo) belongs to the canvas block; `Canvases` owns what keeps
//! it in step with the hub. Everything the hub says arrives, after a wake,
//! as [`CanvasEvent`]s from [`Canvases::poll`].
//!
//! # Using it
//!
//! 1. [`Canvases::open`] a canvas (`canvas:<id>`) on a host: the answer is
//!    [`CanvasEvent::Snapshot`] (`first`), or [`CanvasEvent::Failed`].
//! 2. Apply each edit to the replica at once and hand it to [`Canvases::push`],
//!    which numbers it. The hub sequences it after whatever reached it first
//!    and acknowledges it ([`CanvasEvent::Acked`]); until then it is
//!    *unacknowledged* ([`Canvases::unacked`]).
//! 3. Another window's change arrives as [`CanvasEvent::Changed`]: the hub
//!    applied it *before* this window's unacknowledged changes, so apply it to
//!    the replica and then apply the event's `replay` (those changes, as they
//!    stood when it arrived) again on top, in order. Changes are whole-record
//!    writes, so this leaves the replica exactly as the hub's records will be
//!    once it took them. (`replay` rather than [`Canvases::unacked`]: an
//!    acknowledgement later in the same [`Canvases::poll`] already shortened
//!    that.)
//! 4. [`Canvases::close`] when the block no longer shows it; changes not
//!    acknowledged yet still go first. [`Canvases::delete`] deletes it for good
//!    on its host.
//!
//! # Links that drop
//!
//! A link that drops keeps editing: pushes queue. When it is back (or
//! another link replaced it, its daemon restarted), every canvas opens
//! again and resyncs: a fresh [`CanvasEvent::Snapshot`] (not `first`)
//! carries the hub's records and, as `replay`, the window's changes the
//! hub does not hold yet (it says how many of this client's changes it
//! applied, so none applies twice). Replace the replica with the snapshot,
//! then apply `replay` on top, in order; the client sends them again by
//! itself. The same resync follows a [`CanvasEvent::Refused`] change (the
//! replica holds a change the hub refused) and a relayed change this build
//! cannot read. A hub refuses a change it cannot read (a daemon of an older
//! build than the window's, which does not know what the change holds), so
//! the edit is lost: the first such refusal of a canvas's changes for each
//! reason says so (`notify`, for the window to tell the user), the ones
//! that follow do not until the hub takes one of the canvas's changes
//! again.
//!
//! A daemon older than [`CANVAS_LEVEL`] keeps no canvases: opens on it
//! fail at once.

use std::{
	collections::{HashMap, HashSet, VecDeque},
	mem::Discriminant,
	sync::Arc,
};

use bytes::Bytes;
use parking_lot::Mutex;
use stencil_canvas::model::{Change, Snapshot};
use stencil_thread::Wake;

#[cfg(native)]
use super::hub::{Access, Hub, Sink};
use super::{
	canvas_id,
	wire::{Assembler, Error, Reply, Request},
};
use crate::{
	daemon::{client::Client, wire::CANVAS_LEVEL},
	session::hosts::HostId,
};

/// What a link hands the window's [`Canvases`]: a hub reply, or news of the
/// link itself.
#[derive(Debug)]
pub enum Inbound {
	/// A reply of the host's hub.
	Reply(Reply),
	/// The link dropped; it is trying to come back (pushes queue).
	Down,
	/// The link is back (after [`Inbound::Down`]).
	Up,
	/// The link is gone for good.
	Lost,
}

/// Where a link delivers what it hears (called on the link's thread).
pub type LinkSink = Arc<dyn Fn(Inbound) + Send + Sync>;

/// What the hubs said, for the canvas block to apply.
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasEvent {
	/// `doc` opened (`first`) or resynced: replace the replica with
	/// `snapshot`, then apply `replay` on top, in order.
	Snapshot {
		/// The document ([`Canvases::open`]'s answer).
		doc:      u64,
		/// The canvas as the hub holds it.
		snapshot: Snapshot,
		/// The sequence number of the last change it holds.
		seq:      u64,
		/// The window's changes it does not hold yet (they are on their
		/// way again), in order.
		replay:   Vec<Change>,
		/// The answer to the open (not a resync).
		first:    bool,
	},
	/// Another window's change to `doc` (or another document of this
	/// window on the same canvas): apply it, then `replay` again on top.
	Changed {
		/// The document.
		doc:    u64,
		/// Its sequence number at the hub.
		seq:    u64,
		/// The change.
		change: Change,
		/// `doc`'s changes the hub had not acknowledged when this one
		/// arrived (sequenced after it), in order; usually none.
		replay: Vec<Change>,
	},
	/// The hub took `doc`'s change `number` ([`Canvases::push`]'s answer)
	/// as change `seq`: it is no longer unacknowledged.
	Acked {
		/// The document.
		doc:    u64,
		/// The change.
		number: u64,
		/// Its sequence number at the hub.
		seq:    u64,
	},
	/// The hub refused `doc`'s change `number` and changed nothing (the
	/// window may only view, or the change did not decode there: the
	/// host's daemon runs an older build). The document resyncs: a
	/// [`CanvasEvent::Snapshot`] follows, without the change.
	Refused {
		/// The document.
		doc:    u64,
		/// The change.
		number: u64,
		/// Why.
		error:  Error,
		/// The canvas's first refusal for this reason since the hub last
		/// took one of its changes: tell the user (the others only log).
		notify: bool,
	},
	/// `doc` cannot be shown: the open failed, the stored canvas cannot be
	/// read, or it was deleted. The document is gone.
	Failed {
		/// The document.
		doc:   u64,
		/// Why.
		error: Error,
	},
}

/// What a link heard, decoded on the link's thread so a large snapshot or
/// change never decodes on the window's.
enum Heard {
	/// [`Reply::Snapshot`], decoded.
	Snapshot {
		/// The document.
		id:       u64,
		/// The canvas.
		canvas:   String,
		/// Its sequence number.
		seq:      u64,
		/// This client's changes it holds.
		applied:  u64,
		/// The records, or why they do not decode.
		snapshot: Result<Snapshot, String>,
	},
	/// [`Reply::Changed`]; another client's change decoded.
	Changed {
		/// The canvas.
		canvas:  String,
		/// Its sequence number.
		seq:     u64,
		/// Whose.
		client:  u64,
		/// Its number there.
		number:  u64,
		/// The JSON.
		change:  Bytes,
		/// It decoded (`None`: this client's own, not decoded yet).
		decoded: Option<Result<Change, String>>,
	},
	/// [`Reply::Refused`].
	Refused {
		/// The canvas.
		canvas: String,
		/// The change.
		number: u64,
		/// Why.
		error:  Error,
	},
	/// [`Reply::Failed`].
	Failed {
		/// The document (0: every one on the canvas).
		id:     u64,
		/// The canvas.
		canvas: String,
		/// Why.
		error:  Error,
	},
	/// [`Inbound::Down`].
	Down,
	/// [`Inbound::Up`].
	Up,
	/// [`Inbound::Lost`].
	Lost,
}

impl Heard {
	/// `inbound` as the window of client ids `me` ([`is_mine`]) needs it;
	/// `None` for a snapshot piece, which an [`Assembler`] takes first.
	fn of(me: u64, inbound: Inbound) -> Option<Self> {
		Some(match inbound {
			Inbound::Reply(Reply::Snapshot { id, canvas, seq, applied, snapshot }) => {
				let snapshot = Snapshot::from_json(&snapshot).map_err(|error| error.to_string());
				Self::Snapshot { id, canvas, seq, applied, snapshot }
			},
			Inbound::Reply(Reply::Changed { canvas, seq, client, number, change }) => {
				let decoded = (!is_mine(me, client))
					.then(|| Change::from_json(&change).map_err(|error| error.to_string()));
				Self::Changed { canvas, seq, client, number, change, decoded }
			},
			Inbound::Reply(Reply::Refused { canvas, number, error }) => {
				Self::Refused { canvas, number, error }
			},
			Inbound::Reply(Reply::Failed { id, canvas, error }) => Self::Failed { id, canvas, error },
			Inbound::Reply(Reply::Piece { .. }) => return None,
			Inbound::Down => Self::Down,
			Inbound::Up => Self::Up,
			Inbound::Lost => Self::Lost,
		})
	}
}

/// The client id document `doc` of the window whose base id is `me` pushes
/// its changes as.
///
/// Each document counts its own changes: two documents of one window
/// showing the same canvas send theirs independently (a resync replays
/// each one's on its own), so the hub, which applies a client's changes in
/// the order of their numbers, must tell them apart.
const fn doc_client(me: u64, doc: u64) -> u64 {
	me.wrapping_add(doc)
}

/// Whether `client` is one of the window whose base id is `me` (a
/// document's: [`doc_client`]). A stranger taken for one only has its
/// change decoded later.
const fn is_mine(me: u64, client: u64) -> bool {
	client.wrapping_sub(me) < 1 << 32
}

/// How a host's hub is reached.
enum Link {
	/// Its daemon.
	Daemon {
		/// What its news carries ([`Canvases::poll`] hears only the host's
		/// current link).
		id:     u64,
		/// The daemon connection.
		client: Client,
		/// Connected now.
		up:     bool,
	},
	/// A hub in this process (shared by its windows).
	#[cfg(native)]
	Hub {
		/// What its news carries, as a daemon link's.
		id:   u64,
		/// The hub.
		hub:  Arc<Hub>,
		/// This window's connection to it.
		conn: u64,
	},
}

#[cfg(native)]
impl Drop for Link {
	fn drop(&mut self) {
		if let Self::Hub { hub, conn, .. } = self {
			hub.leave(*conn);
		}
	}
}

impl Link {
	/// Sends `request` (dropped while the link is down: documents open
	/// again when it is back).
	fn send(&self, request: Request) {
		match self {
			Self::Daemon { client, up: true, .. } => client.canvas(request),
			Self::Daemon { up: false, .. } => {},
			#[cfg(native)]
			Self::Hub { hub, conn, .. } => hub.request(*conn, request),
		}
	}

	/// What its news carries.
	const fn id(&self) -> u64 {
		match self {
			Self::Daemon { id, .. } => *id,
			#[cfg(native)]
			Self::Hub { id, .. } => *id,
		}
	}

	/// Whether requests go through now.
	const fn up(&self) -> bool {
		match self {
			Self::Daemon { up, .. } => *up,
			#[cfg(native)]
			Self::Hub { .. } => true,
		}
	}

	/// Whether the hub behind it keeps canvases (a daemon older than
	/// [`CANVAS_LEVEL`] does not).
	fn keeps_canvases(&self) -> bool {
		match self {
			Self::Daemon { client, .. } => client.runs_canvases(),
			#[cfg(native)]
			Self::Hub { .. } => true,
		}
	}
}

/// A change not acknowledged yet.
struct Pending {
	/// Its number.
	number: u64,
	/// The change.
	change: Change,
	/// Its JSON, encoded once.
	json:   Bytes,
}

/// One open document's sync state.
struct Doc {
	/// Its client id ([`doc_client`]).
	client:   u64,
	/// Its host.
	host:     HostId,
	/// Its canvas.
	canvas:   String,
	/// An open is in flight: the hub's changes wait for its snapshot.
	awaiting: bool,
	/// It had its first snapshot.
	opened:   bool,
	/// The sequence number of the last change the replica holds.
	seq:      u64,
	/// The window's changes not acknowledged, in order.
	pending:  VecDeque<Pending>,
	/// How many of them went over the current link.
	sent:     usize,
	/// Closed by the window: it goes once its changes are acknowledged,
	/// and tells nothing meanwhile.
	closing:  bool,
}

/// The window's canvases on every host (see the [module docs](self)).
pub struct Canvases {
	/// This window's base client id: its documents' are near it
	/// ([`doc_client`]).
	me:        u64,
	/// Links by host.
	links:     HashMap<HostId, Link>,
	/// What the links heard: the host, the link's id, the news.
	inbox:     flume::Receiver<(HostId, u64, Heard)>,
	/// The sending end the links push into.
	outbox:    flume::Sender<(HostId, u64, Heard)>,
	/// Wakes the window when an in-process hub answers.
	wake:      stencil_thread::Later,
	/// Documents by id.
	docs:      HashMap<u64, Doc>,
	/// The next document or link id.
	next:      u64,
	/// The last change number handed out.
	number:    u64,
	/// Events not drained yet.
	events:    Vec<CanvasEvent>,
	/// Deletions waiting for their host's link.
	deletions: Vec<(HostId, String)>,
	/// The canvases a hub refused a change of, with the reason, since it
	/// last took one of theirs (their next refusal for it does not notify).
	refused:   HashSet<(HostId, String, Discriminant<Error>)>,
}

impl std::fmt::Debug for Canvases {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Canvases")
			.field("client", &self.me)
			.field("docs", &self.docs.len())
			.finish_non_exhaustive()
	}
}

impl Default for Canvases {
	fn default() -> Self {
		Self::new()
	}
}

/// A random client id (the clock and a counter where the platform gives
/// no randomness).
pub(crate) fn client_id() -> u64 {
	#[cfg(native)]
	{
		let mut bytes = [0u8; 8];
		match getrandom::fill(&mut bytes) {
			Ok(()) => return u64::from_le_bytes(bytes),
			Err(error) => tracing::warn!(error = %error, "cannot randomize canvas client id"),
		}
	}
	static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let nanos = web_time::SystemTime::now()
		.duration_since(web_time::UNIX_EPOCH)
		.map_or_default(|d| d.as_nanos() as u64);
	let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	// SplitMix64's finalizer.
	let mut z = nanos ^ count.wrapping_mul(0x9e37_79b9_7f4a_7c15);
	z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
	z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
	z ^ (z >> 31)
}

impl Canvases {
	/// No links, no documents, a fresh random client id.
	pub fn new() -> Self {
		let (outbox, inbox) = flume::unbounded();
		Self {
			me: client_id(),
			links: HashMap::new(),
			inbox,
			outbox,
			wake: stencil_thread::Later::default(),
			docs: HashMap::new(),
			next: 1,
			number: 0,
			events: Vec::new(),
			deletions: Vec::new(),
			refused: HashSet::new(),
		}
	}

	/// How an in-process hub wakes the window (daemon links wake it
	/// themselves).
	pub fn set_wake(&self, wake: Wake) {
		self.wake.set(wake);
	}

	/// A new document or link id.
	const fn ticket(&mut self) -> u64 {
		let ticket = self.next;
		self.next += 1;
		ticket
	}

	/// Host `host`'s canvases go through its daemon `client`, in place of
	/// any link it had; documents already open there resync.
	pub fn connect(&mut self, host: HostId, client: &Client) {
		self.disconnect(host);
		let (id, outbox, me) = (self.ticket(), self.outbox.clone(), self.me);
		let assembler = Mutex::new(Assembler::default());
		client.set_canvases(Some(Arc::new(move |inbound| {
			let inbound = match inbound {
				Inbound::Reply(reply) => {
					let whole = assembler.lock().take(reply);
					match whole {
						Some(reply) => Inbound::Reply(reply),
						None => return,
					}
				},
				news => {
					assembler.lock().reset();
					news
				},
			};
			if let Some(heard) = Heard::of(me, inbound) {
				outbox.send((host, id, heard)).ok();
			}
		})));
		self
			.links
			.insert(host, Link::Daemon { id, client: client.clone(), up: true });
		self.resume(host);
	}

	/// Host `host`'s canvases go through `hub`, a hub in this process (one
	/// per process, shared by its windows: [`super::hub::local`]), in place
	/// of any link it had; documents already open there resync.
	#[cfg(native)]
	pub fn in_process(&mut self, host: HostId, hub: &Arc<Hub>) {
		self.disconnect(host);
		let (id, outbox, wake, me) = (self.ticket(), self.outbox.clone(), self.wake.clone(), self.me);
		let conn = hub.attach(
			Access::Edit,
			Sink::Values(Arc::new(move |reply| {
				// A hub in process sends snapshots whole.
				let Some(heard) = Heard::of(me, Inbound::Reply(reply)) else {
					return;
				};
				outbox.send((host, id, heard)).ok();
				Wake::Later(wake.clone()).wake();
			})),
		);
		self
			.links
			.insert(host, Link::Hub { id, hub: Arc::clone(hub), conn });
		self.resume(host);
	}

	/// Makes in-process hubs save what is not on disk yet ([`Hub::flush`])
	/// before the process quits; a daemon's hub outlives the window and
	/// saves by itself.
	#[cfg(native)]
	pub fn flush(&self) {
		for link in self.links.values() {
			// A window quitting has nothing left to try: the hub logged it.
			if let Link::Hub { hub, .. } = link {
				let _ = hub.flush();
			}
		}
	}

	/// Host `host` is gone (removed, or its daemon lost): its documents
	/// stay, their pushes queued, until it connects again; what its link
	/// still says is not heard.
	pub fn disconnect(&mut self, host: HostId) {
		if let Some(Link::Daemon { client, .. }) = &self.links.remove(&host) {
			client.set_canvases(None);
		}
	}

	/// Whether host `host` has a link (up or coming back).
	pub fn is_linked(&self, host: HostId) -> bool {
		self.links.contains_key(&host)
	}

	/// Opens canvas `canvas` (`canvas:<id>`, created when missing) on host
	/// `host`. The answer names the document from now on; its
	/// [`CanvasEvent::Snapshot`] follows once the host's hub answers (a
	/// host not linked yet is asked when it links), or
	/// [`CanvasEvent::Failed`].
	pub fn open(&mut self, host: HostId, canvas: &str) -> u64 {
		let doc = self.ticket();
		if canvas_id(canvas).is_none() {
			self
				.events
				.push(CanvasEvent::Failed { doc, error: Error::BadName });
			return doc;
		}
		self.docs.insert(doc, Doc {
			client: doc_client(self.me, doc),
			host,
			canvas: canvas.to_owned(),
			awaiting: true,
			opened: false,
			seq: 0,
			pending: VecDeque::new(),
			sent: 0,
			closing: false,
		});
		self.ask_open(doc);
		doc
	}

	/// The window applied `change` to `doc`'s replica: it goes to the hub.
	/// Its number, which [`CanvasEvent::Acked`] answers; `None` for a
	/// document not open (failed, deleted, closed).
	pub fn push(&mut self, doc: u64, change: &Change) -> Option<u64> {
		let d = self.docs.get_mut(&doc).filter(|d| !d.closing)?;
		self.number += 1;
		let number = self.number;
		let json = Bytes::from(change.to_json());
		d.pending
			.push_back(Pending { number, change: change.clone(), json });
		self.pump(doc);
		Some(number)
	}

	/// `doc`'s changes the hub has not acknowledged now (after everything
	/// [`Canvases::poll`] handed out), in the order pushed: what the
	/// replica holds on top of the hub's records.
	pub fn unacked(&self, doc: u64) -> impl Iterator<Item = &Change> + '_ {
		self
			.docs
			.get(&doc)
			.into_iter()
			.flat_map(|d| d.pending.iter().map(|p| &p.change))
	}

	/// Whether `doc` is open with every change acknowledged and no resync
	/// in flight.
	pub fn synced(&self, doc: u64) -> bool {
		self
			.docs
			.get(&doc)
			.is_some_and(|d| d.opened && !d.awaiting && d.pending.is_empty())
	}

	/// The window no longer shows `doc`. Changes not acknowledged yet
	/// still go first (a canvas closed right after a stroke keeps it); the
	/// hub lets go after. Nothing about `doc` is told from now on.
	pub fn close(&mut self, doc: u64) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		d.closing = true;
		if d.pending.is_empty() {
			self.finish_close(doc);
		}
	}

	/// Tells the hub `doc` is closed (when its link is up: a dropped
	/// link's opens are gone already) and forgets it.
	fn finish_close(&mut self, doc: u64) {
		let Some(d) = self.docs.remove(&doc) else {
			return;
		};
		if let Some(link) = self.links.get(&d.host).filter(|l| l.up()) {
			link.send(Request::Close { id: doc, canvas: d.canvas });
		}
	}

	/// Deletes canvas `canvas` on host `host` for good: its records and its
	/// files. Documents showing it here are forgotten without a word;
	/// other windows' fail ([`Error::Deleted`]). While the host's link is
	/// down the deletion waits and goes when it is back.
	pub fn delete(&mut self, host: HostId, canvas: &str) {
		self
			.docs
			.retain(|_, d| d.host != host || d.canvas != canvas);
		match self.links.get(&host).filter(|l| l.up()) {
			Some(link) => link.send(Request::Delete { canvas: canvas.to_owned() }),
			None => self.deletions.push((host, canvas.to_owned())),
		}
	}

	/// Asks `doc`'s host to open it (again), or fails it when the host
	/// keeps no canvases. A host without a link is asked when it links.
	fn ask_open(&mut self, doc: u64) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		d.awaiting = true;
		d.sent = 0;
		let Some(link) = self.links.get(&d.host).filter(|l| l.up()) else {
			return;
		};
		if !link.keeps_canvases() {
			let error = Error::Io(stencil_i18n::tr!(
				"cli.canvas_client.the_host_s_tern_is_too_old",
				CANVAS_LEVEL = stencil_i18n::Arg::display(&CANVAS_LEVEL),
			));
			self.fail(doc, error);
			return;
		}
		link.send(Request::Open { id: doc, canvas: d.canvas.clone(), client: d.client });
	}

	/// Sends `doc`'s changes not sent over the current link (none while an
	/// open is in flight: they follow its snapshot).
	fn pump(&mut self, doc: u64) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		if d.awaiting {
			return;
		}
		let Some(link) = self.links.get(&d.host).filter(|l| l.up()) else {
			return;
		};
		for p in d.pending.iter().skip(d.sent) {
			link.send(Request::Push {
				canvas: d.canvas.clone(),
				client: d.client,
				number: p.number,
				change: p.json.clone(),
			});
		}
		d.sent = d.pending.len();
	}

	/// Forgets `doc` and tells the window why (unless it closed it).
	fn fail(&mut self, doc: u64, error: Error) {
		if let Some(d) = self.docs.remove(&doc)
			&& !d.closing
		{
			self.events.push(CanvasEvent::Failed { doc, error });
		}
	}

	/// Opens every document on `host` again (a link that came back, or a
	/// new one), and sends the deletions that waited for it.
	fn resume(&mut self, host: HostId) {
		if let Some(link) = self.links.get(&host).filter(|l| l.up()) {
			self.deletions.retain(|(h, canvas)| {
				let here = *h == host;
				if here {
					link.send(Request::Delete { canvas: canvas.clone() });
				}
				!here
			});
		}
		let docs: Vec<u64> = self
			.docs
			.iter()
			.filter(|(_, d)| d.host == host)
			.map(|(&id, _)| id)
			.collect();
		for doc in docs {
			self.ask_open(doc);
		}
	}

	/// The documents on `host` showing `canvas`.
	fn docs_on(&self, host: HostId, canvas: &str) -> Vec<u64> {
		let mut docs: Vec<u64> = self
			.docs
			.iter()
			.filter(|(_, d)| d.host == host && d.canvas == canvas)
			.map(|(&id, _)| id)
			.collect();
		docs.sort_unstable();
		docs
	}

	/// What the hubs said since the last call: apply them in order.
	pub fn poll(&mut self) -> impl Iterator<Item = CanvasEvent> + '_ {
		let _span = tracing::trace_span!("canvas_client_poll").entered();
		let inbound: Vec<_> = self.inbox.try_iter().collect();
		for (host, link, heard) in inbound {
			// A link since replaced or dropped: its news is stale.
			if self.links.get(&host).is_none_or(|l| l.id() != link) {
				continue;
			}
			self.hear(host, heard);
		}
		self.events.drain(..)
	}

	/// Applies one piece of `host`'s news.
	fn hear(&mut self, host: HostId, heard: Heard) {
		match heard {
			Heard::Down => {
				if let Some(Link::Daemon { up, .. }) = self.links.get_mut(&host) {
					*up = false;
				}
				for d in self.docs.values_mut().filter(|d| d.host == host) {
					d.awaiting = true;
					d.sent = 0;
				}
			},
			Heard::Up => {
				if let Some(Link::Daemon { up, .. }) = self.links.get_mut(&host) {
					*up = true;
				}
				self.resume(host);
			},
			Heard::Lost => self.disconnect(host),
			Heard::Snapshot { id, canvas, seq, applied, snapshot } => {
				self.snapshot(host, id, &canvas, seq, applied, snapshot);
			},
			Heard::Changed { canvas, seq, client, number, change, decoded } => {
				self.changed(host, &canvas, seq, client, number, &change, decoded);
			},
			Heard::Refused { canvas, number, error } => {
				let Some(doc) = self
					.docs_on(host, &canvas)
					.into_iter()
					.find(|doc| self.docs[doc].pending.iter().any(|p| p.number == number))
				else {
					return;
				};
				let d = self.docs.get_mut(&doc).expect("found above");
				d.pending.retain(|p| p.number != number);
				if !d.closing {
					let notify = self
						.refused
						.insert((host, canvas, std::mem::discriminant(&error)));
					self
						.events
						.push(CanvasEvent::Refused { doc, number, error, notify });
				}
				if d.closing && d.pending.is_empty() {
					self.finish_close(doc);
				} else {
					// The replica holds what the hub refused: start over
					// from the hub's records.
					self.ask_open(doc);
				}
			},
			Heard::Failed { id: 0, canvas, error } => {
				for doc in self.docs_on(host, &canvas) {
					self.fail(doc, error.clone());
				}
			},
			Heard::Failed { id, canvas, error } => {
				if self
					.docs
					.get(&id)
					.is_some_and(|d| d.host == host && d.canvas == canvas)
				{
					self.fail(id, error);
				}
			},
		}
	}

	/// The answer to an open of `doc` (its first, or a resync).
	fn snapshot(
		&mut self,
		host: HostId,
		doc: u64,
		canvas: &str,
		seq: u64,
		applied: u64,
		snapshot: Result<Snapshot, String>,
	) {
		let Some(d) = self
			.docs
			.get_mut(&doc)
			.filter(|d| d.host == host && d.canvas == canvas)
		else {
			// Closed or deleted before the answer came.
			return;
		};
		let snapshot = match snapshot {
			Ok(snapshot) => snapshot,
			Err(error) => {
				if let Some(link) = self.links.get(&host) {
					link.send(Request::Close { id: doc, canvas: canvas.to_owned() });
				}
				self.fail(doc, Error::Unreadable(error));
				return;
			},
		};
		// What the hub holds of this window's changes is acknowledged.
		d.pending.retain(|p| p.number > applied);
		d.seq = seq;
		d.awaiting = false;
		d.sent = 0;
		if !d.closing {
			let first = !std::mem::replace(&mut d.opened, true);
			let replay = d.pending.iter().map(|p| p.change.clone()).collect();
			self
				.events
				.push(CanvasEvent::Snapshot { doc, snapshot, seq, replay, first });
		}
		self.pump(doc);
		if self
			.docs
			.get(&doc)
			.is_some_and(|d| d.closing && d.pending.is_empty())
		{
			self.finish_close(doc);
		}
	}

	/// `canvas` took change `seq`, change `number` of `client`.
	fn changed(
		&mut self,
		host: HostId,
		canvas: &str,
		seq: u64,
		client: u64,
		number: u64,
		json: &Bytes,
		mut decoded: Option<Result<Change, String>>,
	) {
		for doc in self.docs_on(host, canvas) {
			let d = self.docs.get_mut(&doc).expect("listed above");
			if client == d.client && d.pending.iter().any(|p| p.number == number) {
				// The hub takes the canvas's changes again: a refusal notifies
				// anew.
				self.refused.retain(|(h, c, _)| *h != host || c != canvas);
				// The acknowledgement: this change and every one before it.
				while d.pending.pop_front_if(|p| p.number <= number).is_some() {
					d.sent = d.sent.saturating_sub(1);
				}
				if d.awaiting {
					continue;
				}
				d.seq = d.seq.max(seq);
				if d.closing {
					if d.pending.is_empty() {
						self.finish_close(doc);
					}
				} else {
					self.events.push(CanvasEvent::Acked { doc, number, seq });
				}
				continue;
			}
			// Held in the snapshot an open in flight brings, or already
			// in the one that came.
			if d.awaiting || seq <= d.seq || d.closing {
				continue;
			}
			let change = decoded
				.get_or_insert_with(|| Change::from_json(json).map_err(|error| error.to_string()));
			match change {
				Ok(change) => {
					d.seq = seq;
					let replay = d.pending.iter().map(|p| p.change.clone()).collect();
					let change = change.clone();
					self
						.events
						.push(CanvasEvent::Changed { doc, seq, change, replay });
				},
				Err(error) => {
					// A newer build's change: read the hub's records instead.
					tracing::warn!(canvas, seq, error = %error, "cannot read relayed canvas change");
					self.ask_open(doc);
				},
			}
		}
	}
}
