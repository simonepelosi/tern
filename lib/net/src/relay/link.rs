//! A node's link to its relay ([`RelayLink`]): dialing it (through a proxy
//! when the network has one), proving the node's id, keeping the link up,
//! and the routes to relayed peers.
//!
//! The link's task dials, carries the link until it breaks, and dials
//! again ([`redial_after`]: at once after a link that lived, after the
//! wait the relay asked for when it closed a link that lived; a link the
//! relay closed before its welcome, as for a refused proof, did not live
//! and backs off as a failed dial does, [`live::backoff`]'s quick steps and
//! then doubling to about a minute while dials keep failing, cut back to
//! the quick step for a caller waiting for the link). While it is up, the
//! node's endpoint sends relayed datagrams through it ([`RelayLink::send`])
//! and receives what peers sent ([`RelayLink::inbound`]). Each relayed peer
//! has a synthetic address for the life of the process, so a route that
//! comes and goes (the link redialed, the peer's link redialed) looks to
//! QUIC like loss on one unchanging path.
//!
//! The link is TLS to an `https://` relay. An `http://` relay (a dev or
//! test relay on loopback) gets a plain WebSocket: what it carries is
//! still the nodes' QUIC, end-to-end TLS pinned to their ids, so whoever
//! sees or runs a plain link can drop datagrams but not read them or pass
//! for a node.
//!
//! A dial to a TLS relay races [`DIAL_RACE`] connections and carries on
//! with the first to finish TLS. The link counts as up once the node's
//! answer to the relay's challenge is sent: the relay handles what follows
//! it once the answer checks out, so a dial's `Connect` does not wait a
//! round trip for the relay's welcome (an answer the relay refuses ends the
//! link with its reason, which a waiting [`RelayLink::reach`] reports). On
//! a link that speaks v2 ([`proto::PROTOCOL_V2`]), datagrams to a peer
//! asked for go before the relay routes it ([`Frame::SendTo`]); on v1 a
//! few wait for the route. A link that speaks v3 ([`proto::PROTOCOL_V3`])
//! also carries signals: small opaque payloads to and from peers without a
//! route ([`RelayLink::send_signal`], [`RelayLink::incoming_signals`]),
//! and the relay's word when one cannot be delivered
//! ([`RelayLink::signal_rejects`]).

use std::{
	collections::HashMap,
	fmt, io,
	net::SocketAddr,
	sync::Arc,
	time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use http::{
	HeaderValue,
	header::{SEC_WEBSOCKET_PROTOCOL, USER_AGENT},
};
use parking_lot::Mutex;
use rustls::pki_types::ServerName;
use stencil_cache::Lru;
use stencil_i18n::tr;
use tokio::{
	io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
	net::TcpStream,
	sync::{Notify, broadcast, watch},
	task::JoinHandle,
};
use tokio_websockets::{ClientBuilder, Limits, MaybeTlsStream, Message, WebSocketStream};
use url::{Host, Url};

use super::{
	CloseFrame, RelayError, RelayIdentity, RelayTarget, Relaying,
	proto::{
		self, Frame, MAX_DATAGRAM, MAX_MESSAGE, MAX_SIGNAL, OFFER, PATH, PROTOCOL, PROTOCOL_V2,
		PROTOCOL_V3, PROTOCOL_V4, max_send_to,
	},
	synthetic, ws,
};
use crate::{
	NodeId, NodeIdKind, hybrid,
	infra::{ProxyMode, shown},
	live,
};

/// How long dialing the relay may take, from TCP to the node's answer to
/// the relay's challenge.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How many connections a dial to a TLS relay opens at once. The first to
/// finish TLS carries the link; the next stand by in case its upgrade
/// fails, and the rest are dropped before they send a byte of HTTP. Behind
/// Cloudflare a connection's latency is the edge it lands on: from one
/// client about 40 % of connections finish TLS in 34–48 ms and see ~60 ms
/// round trips, the rest take 244–537 ms and see 250–700 ms. With three, a
/// link is slow about one dial in five rather than three in five.
const DIAL_RACE: usize = 3;

/// How many failed dials in a row [`live::backoff`]'s own steps cover (none,
/// then 250 ms doubling to 2 s); the waits after them double.
const QUICK_STEPS: u32 = 5;

/// How many times the 2 s wait doubles while dials keep failing: to about a
/// minute (51–64 s, after [`live::backoff`]'s jitter).
const REDIAL_DOUBLINGS: u32 = 5;
/// How often an idle link pings the relay.
const PING_EVERY: Duration = Duration::from_secs(15);
/// How long a ping may go unanswered before the link counts as dead.
const PONG_WAIT: Duration = Duration::from_secs(5);
/// How long a [`RelayLink::check`] ping may go unanswered, the write it
/// waits behind included.
const CHECK_WAIT: Duration = Duration::from_secs(1);
/// How long the connection may take to accept one message before the link
/// counts as dead. The relay (or a middlebox) can stop taking data without
/// closing the connection, and no ping gets out behind a blocked write.
/// Leave time to redial before a relayed connection's idle timeout.
const WRITE_WAIT: Duration = Duration::from_secs(5);
/// A link that lived shorter than this counts as a failed dial (so a relay
/// that drops every link at once is not redialed in a tight loop).
const SHORT_LIVED: Duration = Duration::from_secs(5);
/// Bytes of frames waiting for the link's writer before more datagrams are
/// dropped (half the relay's message limit, so one write is one message):
/// a backstop behind [`SOJOURN`], reached only by a link fast enough to
/// queue that much within it.
const OUT_CAP: usize = 512 << 10;
/// How long a datagram may wait for the link's writer; one that waited
/// longer is dropped when the writer takes the queue (or when the queue is
/// full), as a router's active queue management would.
///
/// QUIC paces by what it hears back, and a queue it cannot see (the
/// relay link's) only grows its round trip: a deep one has keystrokes and
/// control replies sit behind seconds of bulk, and a datagram that waited
/// that long is one QUIC has likely sent again already. 150 ms rides out
/// the jitter of a mobile uplink and a burst at a fast link's pace, and is
/// short enough that an interactive packet never waits behind more; QUIC
/// resends what is dropped and its controller backs off.
const SOJOURN: Duration = Duration::from_millis(150);
/// The unsent bytes the kernel takes for the link's socket before a write
/// waits (`TCP_NOTSENT_LOWAT`), so the backlog stays in the link's queue,
/// where [`SOJOURN`] bounds it, rather than in a send buffer that grows to
/// megabytes. A few milliseconds of a fast link, enough that the writer is
/// woken before the socket runs dry.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
const NOTSENT_LOWAT: libc::c_int = 32 << 10;
/// Relayed datagrams waiting for the endpoint before more are dropped.
const INBOUND: usize = 4096;
/// Signals from peers waiting for their reader before more are dropped.
const INBOUND_SIGNALS: usize = 256;
/// Undeliverable-signal answers a lagging reader may fall behind by.
const SIGNAL_REJECTS: usize = 128;
/// Datagrams a peer without a route yet holds until it has one: the first
/// ones sent, so both of a dial's hello are among them.
const WAITING: usize = 4;
/// How soon a peer without a route is asked for again.
const ASK_AGAIN: Duration = Duration::from_millis(250);
/// Peers used this recently are asked for again when the link comes back.
const RECENT: Duration = Duration::from_secs(60);
/// How many peers' hybrid keys a link keeps ([`RelayLink::peer_key`]).
const KEYS: usize = 256;
/// The longest head a proxy's answer to `CONNECT` may have.
const PROXY_HEAD: usize = 8 << 10;

/// A relayed datagram on its way to the endpoint: its peer's synthetic
/// address and the datagram (a slice of the message it came in).
#[derive(Debug)]
pub struct Relayed {
	/// The peer's synthetic address.
	pub from:     SocketAddr,
	/// The datagram.
	pub datagram: Bytes,
}

/// A signal a peer sent the node through the relay (its `signal-from`
/// frame).
#[derive(Clone, Debug)]
pub struct IncomingSignal {
	/// The peer that sent it.
	pub from:     NodeId,
	/// The peer's address as the relay sees it.
	pub observed: SocketAddr,
	/// What it says (a slice of the message it came in).
	pub payload:  Bytes,
}

/// Why the relay could not deliver the node's signal to a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalRejectKind {
	/// The peer has no link to the relay (`no-peer`, also the answer to a
	/// `Connect`).
	NoPeer,
	/// The peer's link does not speak v3 (`no-signal`).
	NoSignal,
}

/// The relay's word that a signal to `peer` went nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignalReject {
	/// The peer signaled.
	pub peer: NodeId,
	/// Why it went nowhere.
	pub kind: SignalRejectKind,
}

/// A node's link to its relay, kept up by its task until the last clone
/// is dropped.
///
/// The node runtime makes one at bind when its configuration names a relay
/// (`Infra::relay`); its endpoint's socket sends through it and the
/// dialer asks it for a route to a peer ([`RelayLink::reaching`]).
#[derive(Clone)]
pub struct RelayLink {
	/// What the handles, the socket and the task share.
	shared: Arc<Shared>,
	/// The task, aborted with the last handle.
	task:   Arc<Task>,
}

impl fmt::Debug for RelayLink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("RelayLink")
			.field("url", &self.shared.target.url.as_str())
			.field("id", &self.shared.identity.id())
			.field("up", &self.is_up())
			.field("observed", &self.observed())
			.finish_non_exhaustive()
	}
}

/// The link's task, aborted when dropped.
struct Task(JoinHandle<()>);

impl Drop for Task {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// What a link's handles, its endpoint's socket and its task share.
struct Shared {
	/// Who the node is, and the key that proves it.
	identity:   RelayIdentity,
	/// The relay.
	target:     RelayTarget,
	/// The proxy to reach it through.
	proxy:      ProxyMode,
	/// The caller's identification on WebSocket upgrades.
	user_agent: Option<HeaderValue>,
	/// Whether peers get IPv6 synthetic addresses (the endpoint is IPv6).
	v6:         bool,
	/// The TLS client configuration for the relay (`None`: an `http://`
	/// relay, a plain link).
	tls:        Option<Arc<rustls::ClientConfig>>,
	/// The relayed peers.
	table:      Mutex<Table>,
	/// Frames for the writer.
	out:        Mutex<Out>,
	/// Wakes the writer.
	wake:       Notify,
	/// Whether the link is up, which one it is, and why the last one ended.
	up:         watch::Sender<LinkState>,
	/// Each answer to a `Connect`: the peer, and whether it has a route.
	routed:     broadcast::Sender<(NodeId, bool)>,
	/// Relayed datagrams for the endpoint.
	inbound_tx: flume::Sender<Relayed>,
	/// Their receiving end, which the endpoint's sockets clone.
	inbound_rx: flume::Receiver<Relayed>,
	/// Signals from peers.
	signals_tx: flume::Sender<IncomingSignal>,
	/// Their receiving end, which [`RelayLink::incoming_signals`] clones.
	signals_rx: flume::Receiver<IncomingSignal>,
	/// The relay's answers to signals it could not deliver.
	rejects:    broadcast::Sender<SignalReject>,
	/// Asks the task to ping the relay now.
	check:      Notify,
	/// What its handles report of it ([`LinkStatus`]).
	status:     Mutex<LinkStatus>,
	/// The hybrid keys of peers the relay told ([`RelayLink::peer_key`]),
	/// each checked to be its id's, the [`KEYS`] used last. Not the link's
	/// state: an id names one key forever, whichever link told it.
	keys:       Mutex<Lru<NodeId, Arc<hybrid::PublicKey>>>,
	/// The peers whose keys lookups wait for, and how many wait for each:
	/// the only keys taken from the relay.
	lookups:    Mutex<HashMap<NodeId, usize>>,
	/// Each peer whose key just arrived in [`Shared::keys`].
	keyed:      broadcast::Sender<NodeId>,
	/// Updates to the address this node is observed at by the relay.
	observed:   watch::Sender<Option<SocketAddr>>,
}

/// A link's status as its handles report it, under one lock since a link
/// that comes up or is welcomed changes several fields at once.
#[derive(Default)]
struct LinkStatus {
	/// Why the last dial or link failed, until a dial succeeds.
	last_error: Option<RelayError>,
	/// The node's address as the relay saw it last.
	observed:   Option<SocketAddr>,
	/// When the current (or last) link came up.
	up_at:      Option<Instant>,
}

/// The links as their watchers see them.
#[derive(Default)]
struct LinkState {
	/// Whether a link is up.
	up:       bool,
	/// Whether the relay welcomed the current (or last) link: it took the
	/// node's proof, so the link lived.
	welcomed: bool,
	/// How many links came up so far: the current one's number.
	links:    u64,
	/// The protocol version the current (or last) link speaks: 1 to 4.
	version:  u8,
	/// Why the last link that ended did (kept while the next one is up,
	/// for a watcher that saw neither change).
	ended:    Option<RelayError>,
}

/// The frames for the writer, and whether they may be added to.
#[derive(Default)]
struct Out {
	/// Encoded frames, sent as one message by the writer.
	buf:     BytesMut,
	/// Each frame in `buf`, oldest first.
	frames:  Vec<Queued>,
	/// Whether the link is up (frames for a link that is not are dropped:
	/// their route ids would mean nothing to the next link).
	live:    bool,
	/// The protocol version the link speaks: 1, 2 ([`Frame::SendTo`]), 3
	/// (v2 and [`Frame::Signal`]) or 4 (v3 with hybrid ids).
	version: u8,
}

/// A frame waiting in [`Out::buf`].
#[derive(Clone, Copy)]
struct Queued {
	/// Where it ends in the buffer.
	end:      usize,
	/// When it was queued.
	at:       Instant,
	/// Whether it carries a datagram (which may be dropped, as UDP's
	/// may), rather than a control frame (which may not).
	datagram: bool,
}

/// The relayed peers: their synthetic addresses and routes.
#[derive(Default)]
struct Table {
	/// Each peer's slot.
	peers:  HashMap<NodeId, Slot>,
	/// The peer behind each synthetic address.
	addrs:  HashMap<SocketAddr, NodeId>,
	/// The peer and its synthetic address behind each route.
	routes: HashMap<u32, (NodeId, SocketAddr)>,
	/// Synthetic addresses handed out.
	count:  u64,
}

/// One relayed peer.
struct Slot {
	/// Its synthetic address.
	addr:    SocketAddr,
	/// Its route on the current link, once the relay gave one.
	route:   Option<u32>,
	/// When it was last asked for.
	asked:   Option<Instant>,
	/// When a datagram last went to it.
	used:    Instant,
	/// Whether a `Connect` for it went out on the current link and no
	/// `NoPeer` answered it: on a v2 link, datagrams may go to it before
	/// its route ([`Frame::SendTo`]).
	open:    bool,
	/// Datagrams sent before it had a route (a few; QUIC resends the rest).
	waiting: Vec<Bytes>,
	/// When it passed each stage on the current link (`up` aside).
	stages:  Stages,
}

/// When a dial through the relay passed its stages on the current link
/// ([`RelayLink::stages`]): what a field tool's timings read. `None`: not
/// yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stages {
	/// The link came up: the node's answer to the relay's challenge went.
	pub up:     Option<Instant>,
	/// The peer was first asked for (`Connect`).
	pub asked:  Option<Instant>,
	/// The relay's route to the peer arrived.
	pub routed: Option<Instant>,
	/// The first datagram to the peer went to the relay (the first of a
	/// dial's QUIC `Initial`s): before `routed` on a v2 link, at it on v1.
	pub sent:   Option<Instant>,
}

/// A dial's way through the relay to a peer ([`RelayLink::reaching`]): the
/// address to dial it at, and the relay's answer, which may be still to
/// come.
pub struct Reaching {
	/// The peer's synthetic address.
	addr:     SocketAddr,
	/// The peer.
	peer:     NodeId,
	/// How long the relay may take to answer.
	within:   Duration,
	/// When that runs out.
	deadline: tokio::time::Instant,
	/// What waits for the answer; `None` once the relay routed the peer.
	pending:  Option<Pending>,
}

/// What a [`Reaching`] waits on for the relay's answer.
struct Pending {
	/// The link.
	shared: Arc<Shared>,
	/// The answers to `Connect`s.
	routed: broadcast::Receiver<(NodeId, bool)>,
	/// The links.
	up:     watch::Receiver<LinkState>,
	/// The number of the link the peer was asked for on.
	link:   u64,
}

impl fmt::Debug for Reaching {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Reaching")
			.field("addr", &self.addr)
			.field("peer", &self.peer)
			.field("routed", &self.pending.is_none())
			.finish_non_exhaustive()
	}
}

impl Reaching {
	/// The peer's synthetic address: dial it now.
	pub const fn addr(&self) -> SocketAddr {
		self.addr
	}

	/// Why the relay will not carry the dial: [`RelayError::NoPeer`] when the
	/// peer has no link to it, the link's error when the link ends first,
	/// [`RelayError::Timeout`] when the relay does not answer in time. Never
	/// resolves once the relay routed the peer: race it against the
	/// handshake.
	pub async fn refusal(mut self) -> RelayError {
		match self.answer().await {
			Ok(()) => std::future::pending().await,
			Err(error) => error,
		}
	}

	/// Waits for the relay's answer: `Ok` once it routes the peer.
	async fn answer(&mut self) -> Result<(), RelayError> {
		let Some(Pending { shared, routed, up, link }) = &mut self.pending else {
			return Ok(());
		};
		let peer = self.peer;
		let answer = loop {
			tokio::select! {
				() = tokio::time::sleep_until(self.deadline) => break Err(RelayError::Timeout(self.within)),
				answered = routed.recv() => match answered {
					Ok((answered, has_route)) if answered == peer => {
						break if has_route { Ok(()) } else { Err(RelayError::NoPeer(peer)) };
					},
					Ok(_) => {},
					Err(broadcast::error::RecvError::Lagged(_)) => {
						let has_route = shared
							.table
							.lock()
							.peers
							.get(&peer)
							.is_some_and(|slot| slot.route.is_some());
						if has_route {
							break Ok(());
						}
					},
					Err(broadcast::error::RecvError::Closed) => break Err(RelayError::Ended(None)),
				},
				why = ended(up, *link) => break Err(why),
			}
		};
		if answer.is_ok() {
			self.pending = None;
		}
		answer
	}
}

/// Why link number `link` ended, once it has: the reason of the last link
/// that ended ([`RelayError::Ended`] without one).
async fn ended(up: &mut watch::Receiver<LinkState>, link: u64) -> RelayError {
	match up.wait_for(|state| !state.up || state.links != link).await {
		Ok(state) => state.ended.clone().unwrap_or(RelayError::Ended(None)),
		Err(_) => RelayError::Ended(None),
	}
}

impl Table {
	/// `peer`'s slot, made (with the next synthetic address) when new.
	fn slot(&mut self, peer: NodeId, v6: bool, now: Instant) -> &mut Slot {
		let Self { peers, addrs, count, .. } = self;
		peers.entry(peer).or_insert_with(|| {
			*count += 1;
			let addr = synthetic(v6, *count);
			addrs.insert(addr, peer);
			Slot {
				addr,
				route: None,
				asked: None,
				used: now,
				open: false,
				waiting: Vec::new(),
				stages: Stages::default(),
			}
		})
	}

	/// Forgets every route and what was asked for (the link they were on
	/// ended).
	fn forget_routes(&mut self) {
		self.routes.clear();
		for slot in self.peers.values_mut() {
			slot.route = None;
			slot.asked = None;
			slot.open = false;
		}
	}
}

impl Slot {
	/// Asks the relay for a route to `peer` (this slot's) on the link `out`
	/// queues for; whether the `Connect` was queued (not while the link is
	/// down or its queue full).
	fn ask(&mut self, peer: NodeId, out: &mut Out, now: Instant) -> bool {
		self.asked = Some(now);
		if !out.push(Frame::Connect { peer }, now) {
			return false;
		}
		self.open = true;
		self.stages.asked.get_or_insert(now);
		true
	}

	/// Queues `datagram` for `peer` (this slot's): on its route; else,
	/// asked for on a v2 link, addressed to the peer; else held (a few)
	/// for the route. Whether a frame was queued.
	fn carry(&mut self, peer: NodeId, datagram: &[u8], out: &mut Out, now: Instant) -> bool {
		let queued = if let Some(route) = self.route {
			datagram.len() <= MAX_DATAGRAM && out.push(Frame::Send { route, datagram }, now)
		} else if out.version >= 2 && self.open && datagram.len() <= max_send_to(out.version) {
			out.push(Frame::SendTo { peer, datagram }, now)
		} else {
			if self.waiting.len() < WAITING && datagram.len() <= MAX_DATAGRAM {
				self.waiting.push(Bytes::copy_from_slice(datagram));
			}
			false
		};
		if queued {
			self.stages.sent.get_or_insert(now);
		}
		queued
	}
}

impl Out {
	/// Appends `frame`, queued at `now`, unless the link is down, cannot
	/// carry it (a hybrid id on a link older than v4: [`Frame::fits`]) or
	/// that would exceed [`OUT_CAP`] once the datagrams past [`SOJOURN`] are
	/// dropped; whether it did. Only datagrams are ever shed: a signal is a
	/// control frame, sent however long it waited.
	fn push(&mut self, frame: Frame<'_>, now: Instant) -> bool {
		if !self.live || !frame.fits(self.version) {
			return false;
		}
		let len = frame.encoded_len(self.version);
		if self.buf.len() + len > OUT_CAP {
			self.shed(now);
			if self.buf.len() + len > OUT_CAP {
				return false;
			}
		}
		let datagram = matches!(frame, Frame::Send { .. } | Frame::SendTo { .. });
		frame.encode(self.version, &mut self.buf);
		self
			.frames
			.push(Queued { end: self.buf.len(), at: now, datagram });
		true
	}

	/// The writer's next message at `now`: every frame queued, less the
	/// datagrams that waited longer than [`SOJOURN`]; `None` when nothing
	/// is left.
	fn take(&mut self, now: Instant) -> Option<Bytes> {
		let dropped = self.shed(now);
		if dropped > 0 {
			tracing::trace!(dropped, "relayed datagrams waited too long for the link");
		}
		self.frames.clear();
		(!self.buf.is_empty()).then(|| self.buf.split().freeze())
	}

	/// Drops the datagrams queued longer than [`SOJOURN`] before `now`,
	/// keeping every other frame in order; how many it dropped.
	fn shed(&mut self, now: Instant) -> usize {
		let buf = &mut self.buf;
		let before = self.frames.len();
		let mut start = 0;
		let mut kept = 0;
		self.frames.retain_mut(|frame| {
			let (from, to) = (start, frame.end);
			start = to;
			if frame.datagram && now.saturating_duration_since(frame.at) > SOJOURN {
				return false;
			}
			if from != kept {
				buf.copy_within(from..to, kept);
			}
			kept += to - from;
			frame.end = kept;
			true
		});
		buf.truncate(kept);
		before - self.frames.len()
	}

	/// Empties the queue (the link came up or went down).
	fn clear(&mut self) {
		self.buf.clear();
		self.frames.clear();
	}
}

impl RelayLink {
	/// Starts the node's relay link with `relaying` for an endpoint of the
	/// IPv6 family when `v6` (its peers'
	/// synthetic addresses are of the same family). Runs on the current
	/// tokio runtime; what [`crate::punch::bind`] starts for its endpoint.
	///
	/// # Errors
	/// When the URL is not `https://host[:port]` (or `http://`), or no TLS
	/// configuration can be made for it (no OS trust store, an unusable
	/// certificate).
	pub(crate) fn start(relaying: Relaying, v6: bool) -> Result<Self, RelayError> {
		let Relaying { identity, target, proxy, user_agent } = relaying;
		let tls = client_tls(&target)?;
		let (inbound_tx, inbound_rx) = flume::bounded(INBOUND);
		let (signals_tx, signals_rx) = flume::bounded(INBOUND_SIGNALS);
		let shared = Arc::new(Shared {
			identity,
			target,
			proxy,
			user_agent,
			v6,
			tls,
			table: Mutex::default(),
			out: Mutex::default(),
			wake: Notify::new(),
			up: watch::channel(LinkState::default()).0,
			routed: broadcast::channel(64).0,
			inbound_tx,
			inbound_rx,
			signals_tx,
			signals_rx,
			rejects: broadcast::channel(SIGNAL_REJECTS).0,
			check: Notify::new(),
			status: Mutex::default(),
			keys: Mutex::new(Lru::new(KEYS)),
			lookups: Mutex::default(),
			keyed: broadcast::channel(64).0,
			observed: watch::channel(None).0,
		});
		let task = tokio::spawn(run(Arc::clone(&shared)));
		Ok(Self { shared, task: Arc::new(Task(task)) })
	}

	/// Ends the link for good (its node shut down): the task stops and the
	/// relay sees the link close.
	pub fn stop(&self) {
		self.task.0.abort();
	}

	/// Whether the link is up now.
	pub fn is_up(&self) -> bool {
		self.shared.up.borrow().up
	}

	/// Whether the link is up now and speaks v3 or later: whether signals
	/// go ([`RelayLink::send_signal`]).
	pub fn is_v3(&self) -> bool {
		let state = self.shared.up.borrow();
		state.up && state.version >= 3
	}

	/// Who the node is to the relay.
	pub fn identity(&self) -> &RelayIdentity {
		&self.shared.identity
	}

	/// Waits (at most `within`) for the link to be up; whether it speaks
	/// v3.
	///
	/// # Errors
	/// The last dial's or link's error when the link is not up in time;
	/// [`RelayError::Timeout`] without one.
	pub async fn wait_up(&self, within: Duration) -> Result<bool, RelayError> {
		let mut up = self.shared.up.subscribe();
		let version = tokio::time::timeout(within, up.wait_for(|state| state.up))
			.await
			.ok()
			.and_then(|state| state.ok().map(|state| state.version));
		match version {
			Some(version) => Ok(version >= 3),
			None => Err(self.last_error().unwrap_or(RelayError::Timeout(within))),
		}
	}

	/// Waits (at most `within`) for the relay to have welcomed the node on a
	/// link that is up: it took the node's proof, and peers reach the node
	/// there. Returns that link's number for [`RelayLink::wait_down`].
	///
	/// # Errors
	/// As [`RelayLink::wait_up`]'s.
	pub async fn wait_welcomed(&self, within: Duration) -> Result<u64, RelayError> {
		let mut up = self.shared.up.subscribe();
		let welcomed = up.wait_for(|state| state.up && state.welcomed);
		match tokio::time::timeout(within, welcomed).await {
			Ok(Ok(state)) => Ok(state.links),
			_ => Err(self.last_error().unwrap_or(RelayError::Timeout(within))),
		}
	}

	/// Waits until the link numbered by [`RelayLink::wait_welcomed`] has
	/// ended, even if its replacement is already up.
	pub async fn wait_down(&self, number: u64) {
		let mut up = self.shared.up.subscribe();
		let _ = up
			.wait_for(|state| !state.up || state.links != number)
			.await;
	}

	/// Sends `payload` to `peer` as a signal; whether it was queued: not
	/// when the link is down, does not speak v3 (or, for a hybrid `peer`,
	/// v4) or its queue is full, or `payload` is longer than 4096 bytes
	/// (`MAX_SIGNAL`). The relay
	/// delivers it ([`RelayLink::incoming_signals`] on the peer's side) or
	/// says why not ([`RelayLink::signal_rejects`]).
	pub fn send_signal(&self, peer: NodeId, payload: &[u8]) -> bool {
		if payload.len() > MAX_SIGNAL {
			return false;
		}
		let shared = &self.shared;
		let queued = {
			let mut out = shared.out.lock();
			out.version >= 3 && out.push(Frame::Signal { peer, payload }, Instant::now())
		};
		if queued {
			shared.wake.notify_one();
		}
		queued
	}

	/// Where signals from peers arrive (dropped while 256 wait unread).
	/// Every clone shares one queue: each signal goes to one reader.
	pub fn incoming_signals(&self) -> flume::Receiver<IncomingSignal> {
		self.shared.signals_rx.clone()
	}

	/// The relay's answers to signals it could not deliver, from now on.
	/// [`SignalRejectKind::NoPeer`] also answers a `Connect` to a peer
	/// without a link.
	pub fn signal_rejects(&self) -> broadcast::Receiver<SignalReject> {
		self.shared.rejects.subscribe()
	}

	/// The node's address as the relay saw it on the last link.
	pub fn observed(&self) -> Option<SocketAddr> {
		self.shared.status.lock().observed
	}

	/// Receives changes to the node's relay-observed address.
	pub(crate) fn observed_changes(&self) -> watch::Receiver<Option<SocketAddr>> {
		self.shared.observed.subscribe()
	}

	/// Why the last dial or link failed, while no dial has succeeded since.
	pub fn last_error(&self) -> Option<RelayError> {
		self.shared.status.lock().last_error.clone()
	}

	/// The synthetic address to dial `peer` at through the relay, once the
	/// relay routes to it: waits (at most `within`) for the link to be up
	/// and for the relay's answer. What a check of the peer's link wants; a
	/// dial wants [`RelayLink::reaching`].
	///
	/// # Errors
	/// [`RelayError::NoPeer`] when the peer has no link to the relay; the
	/// link's error when it is not up within `within` or ends first (a
	/// refused challenge answer: [`RelayError::Closed`]);
	/// [`RelayError::Timeout`] when the relay does not answer in time.
	pub async fn reach(&self, peer: NodeId, within: Duration) -> Result<SocketAddr, RelayError> {
		let mut reaching = self.reaching(peer, within).await?;
		reaching.answer().await?;
		Ok(reaching.addr)
	}

	/// A dial's way to `peer` through the relay: waits (at most `within`)
	/// for the link to be up and asks the relay for a route. On a v2 link it
	/// returns at once, and the dial's datagrams go with the request; on v1
	/// it waits for the route, as [`RelayLink::reach`] does. Race the
	/// handshake to [`Reaching::addr`] against [`Reaching::refusal`].
	///
	/// # Errors
	/// As [`RelayLink::reach`]'s; on a v2 link only the link's. A hybrid
	/// `peer` is [`RelayError::NoPeer`] on a link older than v4, which can
	/// name only Ed25519 nodes.
	pub async fn reaching(&self, peer: NodeId, within: Duration) -> Result<Reaching, RelayError> {
		let shared = &self.shared;
		let deadline = tokio::time::Instant::now() + within;
		let (link, up) = self.up_by(deadline, within).await?;
		let routed = shared.routed.subscribe();
		let now = Instant::now();
		let (addr, early) = {
			let mut table = shared.table.lock();
			let mut out = shared.out.lock();
			if !(Frame::Connect { peer }).fits(out.version) {
				return Err(RelayError::NoPeer(peer));
			}
			let slot = table.slot(peer, shared.v6, now);
			if slot.route.is_some() {
				return Ok(Reaching { addr: slot.addr, peer, within, deadline, pending: None });
			}
			slot.ask(peer, &mut out, now);
			(slot.addr, out.version >= 2)
		};
		shared.wake.notify_one();
		let pending = Pending { shared: Arc::clone(shared), routed, up, link };
		let mut reaching = Reaching { addr, peer, within, deadline, pending: Some(pending) };
		if !early {
			reaching.answer().await?;
		}
		Ok(reaching)
	}

	/// Waits until `deadline` (`within` from the call) for the link to be
	/// up: its number, and a receiver of its changes. A link that is down
	/// is asked to dial at its soonest rather than after a long backoff.
	async fn up_by(
		&self,
		deadline: tokio::time::Instant,
		within: Duration,
	) -> Result<(u64, watch::Receiver<LinkState>), RelayError> {
		let shared = &self.shared;
		let mut up = shared.up.subscribe();
		if !up.borrow().up {
			shared.check.notify_one();
		}
		let link = tokio::time::timeout_at(deadline, up.wait_for(|state| state.up))
			.await
			.ok()
			.and_then(|state| state.ok().map(|state| state.links));
		match link {
			Some(link) => Ok((link, up)),
			None => Err(
				shared
					.status
					.lock()
					.last_error
					.clone()
					.unwrap_or(RelayError::Timeout(within)),
			),
		}
	}

	/// The hybrid key `peer` proved to the relay: what this link was told
	/// before, else the relay's answer to a lookup ([`Frame::Key`]), within
	/// `within`. The key is checked to be `peer`'s (its
	/// `SubjectPublicKeyInfo` hashes to the id) and kept among the last
	/// [`KEYS`] used: an id names one key forever.
	///
	/// # Errors
	/// [`RelayError::NoPeer`] when the relay has no link for `peer`, `peer`
	/// is no hybrid id, or the link speaks no v4 (it cannot look keys up);
	/// the link's error when it is not up within `within` or ends first;
	/// [`RelayError::Timeout`] when no (valid) key arrives in time.
	pub(crate) async fn peer_key(
		&self,
		peer: NodeId,
		within: Duration,
	) -> Result<Arc<hybrid::PublicKey>, RelayError> {
		let shared = &self.shared;
		if let Some(key) = shared.keys.lock().get(&peer) {
			return Ok(Arc::clone(key));
		}
		let _waiting = Lookup::start(shared, peer);
		if peer.kind() != NodeIdKind::Hybrid {
			return Err(RelayError::NoPeer(peer));
		}
		let deadline = tokio::time::Instant::now() + within;
		let (link, mut up) = self.up_by(deadline, within).await?;
		let mut keyed = shared.keyed.subscribe();
		let mut rejects = shared.rejects.subscribe();
		if !shared.out.lock().push(Frame::Key { peer }, Instant::now()) {
			return Err(RelayError::NoPeer(peer));
		}
		shared.wake.notify_one();
		let known = || shared.keys.lock().peek(&peer).cloned();
		loop {
			tokio::select! {
				() = tokio::time::sleep_until(deadline) => return Err(RelayError::Timeout(within)),
				arrived = keyed.recv() => match arrived {
					Ok(arrived) if arrived != peer => {},
					Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => if let Some(key) = known() {
						return Ok(key);
					},
					Err(broadcast::error::RecvError::Closed) => return Err(RelayError::Ended(None)),
				},
				rejected = rejects.recv() => match rejected {
					Ok(SignalReject { peer: rejected, kind: SignalRejectKind::NoPeer }) if rejected == peer => {
						return Err(RelayError::NoPeer(peer));
					},
					Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {},
					Err(broadcast::error::RecvError::Closed) => return Err(RelayError::Ended(None)),
				},
				why = ended(&mut up, link) => return Err(why),
			}
		}
	}

	/// When the link and a dial to `peer` through it passed their stages
	/// (all `None` but `up` for a peer never dialed).
	pub fn stages(&self, peer: NodeId) -> Stages {
		let shared = &self.shared;
		let mut stages = shared
			.table
			.lock()
			.peers
			.get(&peer)
			.map_or_default(|slot| slot.stages);
		stages.up = shared.status.lock().up_at;
		stages
	}

	/// The relayed peer behind synthetic address `addr`.
	pub fn peer_of(&self, addr: SocketAddr) -> Option<NodeId> {
		let addr = SocketAddr::new(addr.ip().to_canonical(), addr.port());
		self.shared.table.lock().addrs.get(&addr).copied()
	}

	/// Asks the link to prove itself now (a relayed connection stalled): a
	/// ping that, unanswered within a second, has the link redialed, a write
	/// still in progress or not. A link that is down dials at its soonest
	/// rather than after a long backoff.
	pub fn check(&self) {
		self.shared.check.notify_one();
	}

	/// Sends `contents` (datagrams of `segment` bytes each, the last
	/// shorter; `None`: one datagram) to the relayed peer at synthetic
	/// address `to`. Dropped, as UDP would drop them, when the link is
	/// down or its queue full, or by the writer once they waited longer than
	/// [`SOJOURN`]. A peer without a route yet is asked for;
	/// its datagrams go ahead of the route on a v2 link, and a few wait for
	/// it on v1.
	pub(crate) fn send(&self, to: SocketAddr, contents: &[u8], segment: Option<usize>) {
		let shared = &self.shared;
		let to = SocketAddr::new(to.ip().to_canonical(), to.port());
		let size = segment.unwrap_or(contents.len()).max(1);
		let now = Instant::now();
		let mut table = shared.table.lock();
		let Some(&peer) = table.addrs.get(&to) else {
			return;
		};
		let Some(slot) = table.peers.get_mut(&peer) else {
			return;
		};
		slot.used = now;
		let mut out = shared.out.lock();
		let mut queued = false;
		if slot.route.is_none()
			&& slot
				.asked
				.is_none_or(|asked| now.duration_since(asked) >= ASK_AGAIN)
		{
			queued |= slot.ask(peer, &mut out, now);
		}
		for datagram in contents.chunks(size) {
			queued |= slot.carry(peer, datagram, &mut out, now);
		}
		drop((out, table));
		if queued {
			shared.wake.notify_one();
		}
	}

	/// Where relayed datagrams for the endpoint arrive.
	pub(crate) fn inbound(&self) -> flume::Receiver<Relayed> {
		self.shared.inbound_rx.clone()
	}
}

impl Shared {
	/// Queues a control frame and wakes the writer.
	fn push(&self, frame: Frame<'_>) {
		if self.out.lock().push(frame, Instant::now()) {
			self.wake.notify_one();
		}
	}

	/// The link came up, speaking protocol `version`: frames may be queued,
	/// every old route is forgotten, and recent peers are asked for again
	/// (on v2 and later, what waited for them goes along).
	fn came_up(&self, version: u8) {
		let v2 = version >= 2;
		let now = Instant::now();
		self.status.lock().up_at = Some(now);
		{
			let mut table = self.table.lock();
			table.forget_routes();
			let mut out = self.out.lock();
			out.clear();
			out.live = true;
			out.version = version;
			for (&peer, slot) in &mut table.peers {
				slot.stages = Stages::default();
				if slot.waiting.is_empty() && now.duration_since(slot.used) >= RECENT {
					continue;
				}
				if slot.ask(peer, &mut out, now) && v2 {
					for datagram in std::mem::take(&mut slot.waiting) {
						slot.carry(peer, &datagram, &mut out, now);
					}
				}
			}
		}
		self.wake.notify_one();
		self.up.send_modify(|state| {
			state.up = true;
			state.welcomed = false;
			state.links += 1;
			state.version = version;
		});
	}

	/// The link went down for `why`: nothing more is queued, and its routes
	/// are gone.
	fn went_down(&self, why: RelayError) {
		{
			let mut out = self.out.lock();
			out.live = false;
			out.clear();
		}
		self.table.lock().forget_routes();
		self.up.send_modify(|state| {
			state.up = false;
			state.ended = Some(why);
		});
	}

	/// The relay routes `peer` on `route`: sends what waited for it, and
	/// tells whoever asked.
	fn routed(&self, peer: NodeId, route: u32) {
		let now = Instant::now();
		let queued = {
			let mut table = self.table.lock();
			let slot = table.slot(peer, self.v6, now);
			let old = slot.route.replace(route);
			slot.stages.routed.get_or_insert(now);
			let addr = slot.addr;
			let mut queued = false;
			if !slot.waiting.is_empty() {
				let mut out = self.out.lock();
				for datagram in std::mem::take(&mut slot.waiting) {
					queued |= slot.carry(peer, &datagram, &mut out, now);
				}
			}
			if let Some(old) = old {
				table.routes.remove(&old);
			}
			table.routes.insert(route, (peer, addr));
			queued
		};
		if queued {
			self.wake.notify_one();
		}
		let _ = self.routed.send((peer, true));
	}

	/// The relay has no link for `peer`: what waited for it is dropped, and
	/// nothing more goes to it until it is asked for again.
	fn no_peer(&self, peer: NodeId) {
		if let Some(slot) = self.table.lock().peers.get_mut(&peer) {
			slot.waiting.clear();
			slot.open = false;
		}
		let _ = self.routed.send((peer, false));
	}

	/// Route `route` ended: its peer has none until it is asked for again
	/// (on its next datagram).
	fn gone(&self, route: u32) {
		let mut table = self.table.lock();
		if let Some((peer, _)) = table.routes.remove(&route)
			&& let Some(slot) = table.peers.get_mut(&peer)
			&& slot.route == Some(route)
		{
			slot.route = None;
			slot.asked = None;
			slot.open = false;
		}
	}

	/// The relay's answer to a key lookup: `spki` for `peer`, kept when a
	/// lookup waits for it and it is `peer`'s hybrid key, else dropped (a
	/// lookup then times out).
	fn peer_key(&self, peer: NodeId, spki: &[u8]) {
		if !self.lookups.lock().contains_key(&peer) {
			tracing::debug!(peer = %peer, "the relay sent a key no lookup waits for");
			return;
		}
		let key = hybrid::PublicKey::parse(spki).filter(|_| hybrid::id(spki) == peer);
		let Some(key) = key else {
			tracing::debug!(peer = %peer, "the relay sent a key that is not the peer's");
			return;
		};
		self.keys.lock().insert(peer, Arc::new(key), 1);
		let _ = self.keyed.send(peer);
	}

	/// Handles one message from the relay on a link speaking `version`; the
	/// number of the pong it carried, if any.
	fn on_message(&self, message: &Bytes, version: u8) -> Result<Option<u64>, RelayError> {
		let mut pong = None;
		for frame in proto::frames(message, version) {
			match frame? {
				Frame::PeerKey { peer, spki } => self.peer_key(peer, spki),
				Frame::Recv { route, datagram } => {
					let from = self.table.lock().routes.get(&route).map(|&(_, addr)| addr);
					if let Some(from) = from {
						let datagram = message.slice_ref(datagram);
						let _ = self.inbound_tx.try_send(Relayed { from, datagram });
					}
				},
				Frame::Route { peer, route, .. } => self.routed(peer, route),
				Frame::NoPeer { peer } => {
					self.no_peer(peer);
					let _ = self
						.rejects
						.send(SignalReject { peer, kind: SignalRejectKind::NoPeer });
				},
				Frame::NoSignal { peer } => {
					let _ = self
						.rejects
						.send(SignalReject { peer, kind: SignalRejectKind::NoSignal });
				},
				Frame::SignalFrom { peer, observed, payload } => {
					let payload = message.slice_ref(payload);
					let _ = self
						.signals_tx
						.try_send(IncomingSignal { from: peer, observed, payload });
				},
				Frame::Gone { route } => self.gone(route),
				Frame::Pong(n) => pong = Some(n),
				Frame::Welcome { observed } => {
					self.status.lock().observed = Some(observed);
					self.up.send_modify(|state| state.welcomed = true);
					tracing::info!(relay = %self.target.url, "the relay link is up");
					self.observed.send_if_modified(|current| {
						let changed = *current != Some(observed);
						*current = Some(observed);
						changed
					});
				},
				Frame::Closing { reason, retry_after } => {
					return Err(RelayError::Closed { reason: reason.into(), retry_after });
				},
				// A challenge on a link already up, or frames only nodes
				// send: nothing to do.
				_ => {},
			}
		}
		Ok(pong)
	}
}

/// A key lookup waiting for its answer ([`RelayLink::peer_key`]): while it
/// lives, the relay's key for its peer is taken.
struct Lookup<'a> {
	/// The link.
	shared: &'a Shared,
	/// The peer.
	peer:   NodeId,
}

impl<'a> Lookup<'a> {
	/// A lookup of `peer` on `shared` from now on.
	fn start(shared: &'a Shared, peer: NodeId) -> Self {
		*shared.lookups.lock().entry(peer).or_default() += 1;
		Self { shared, peer }
	}
}

impl Drop for Lookup<'_> {
	fn drop(&mut self) {
		let mut lookups = self.shared.lookups.lock();
		if let Some(waiting) = lookups.get_mut(&self.peer) {
			*waiting -= 1;
			if *waiting == 0 {
				lookups.remove(&self.peer);
			}
		}
	}
}

/// The link's task: dials, carries the link while it lasts, waits, dials
/// again, until aborted. A caller waiting for the link ([`RelayLink::check`],
/// [`RelayLink::reaching`]) cuts a long wait to its soonest.
async fn run(shared: Arc<Shared>) {
	let mut failures: u32 = 0;
	loop {
		let dialed = tokio::time::timeout(DIAL_TIMEOUT, dial(&shared))
			.await
			.unwrap_or(Err(RelayError::Timeout(DIAL_TIMEOUT)));
		let (wait, soonest) = match dialed {
			Ok((link, version)) => {
				shared.status.lock().last_error = None;
				let began = Instant::now();
				let ended = carry(&shared, link, version).await;
				let welcomed = shared.up.borrow().welcomed;
				let close = ended.close_frame();
				tracing::warn!(
					error = %ended,
					close_code = close.map(|close| close.code),
					close_reason = close.and_then(CloseFrame::shown_reason),
					welcomed,
					relay = %shared.target.url,
					"the relay link ended"
				);
				failures = if welcomed && began.elapsed() >= SHORT_LIVED {
					0
				} else {
					failures + 1
				};
				let wait = redial_after(&ended, failures, welcomed);
				shared.status.lock().last_error = Some(ended.clone());
				shared.went_down(ended);
				wait
			},
			Err(error) => {
				failures += 1;
				let wait = redial_after(&error, failures, false);
				let close = error.close_frame();
				tracing::info!(
					error = %error,
					status = error.upgrade_status(),
					close_code = close.map(|close| close.code),
					close_reason = close.and_then(CloseFrame::shown_reason),
					failures,
					retry_in = ?wait.0,
					relay = %shared.target.url,
					"cannot reach the relay"
				);
				shared.status.lock().last_error = Some(error);
				wait
			},
		};
		tokio::select! {
			() = tokio::time::sleep(wait) => {},
			() = async {
				tokio::time::sleep(soonest).await;
				shared.check.notified().await;
			} => {},
		}
	}
}

/// How long to wait before dialing again after `error`, the `failures`th
/// in a row, on a link that lived (the relay welcomed it) or not, and the
/// soonest a caller waiting for the link cuts that to. What the relay asked
/// for when it closed a link that lived; else the backoff, or longer when
/// the relay asked for longer: [`live::backoff`]'s quick steps up to 2 s,
/// then doubling up to [`REDIAL_DOUBLINGS`] times while dials keep failing,
/// so a node its relay refuses, or one long offline, does not dial every two
/// seconds; a caller cuts it to the quick step, never below what the relay
/// asked. A relay that refuses the node's proof (retry 0) is redialed with
/// backoff, not in a loop.
fn redial_after(error: &RelayError, failures: u32, lived: bool) -> (Duration, Duration) {
	let quick = live::backoff(failures + 1);
	let doublings = (failures + 1)
		.saturating_sub(QUICK_STEPS)
		.min(REDIAL_DOUBLINGS);
	let backoff = quick.saturating_mul(1 << doublings);
	match error {
		RelayError::Closed { retry_after, .. } if lived => (*retry_after, *retry_after),
		RelayError::Closed { retry_after, .. } => {
			((*retry_after).max(backoff), (*retry_after).max(quick))
		},
		_ => (backoff, quick),
	}
}

/// A host as TCP dials it (an IPv6 address without brackets).
fn dialable(host: Host<&str>) -> String {
	match host {
		Host::Domain(name) => name.to_owned(),
		Host::Ipv4(ip) => ip.to_string(),
		Host::Ipv6(ip) => ip.to_string(),
	}
}

/// The stream a link runs on: TLS, or plain to an `http://` relay.
pub(super) type Stream = MaybeTlsStream<TcpStream>;

/// TCP to `target`, through `proxy`'s `CONNECT` when it names one, then
/// TLS with `tls` (none: a plain `http://` relay); with the relay's
/// authority (`host:port`) for the upgrade.
pub(super) async fn open(
	target: &RelayTarget,
	tls: Option<&Arc<rustls::ClientConfig>>,
	proxy: &ProxyMode,
) -> Result<(Stream, String), RelayError> {
	let url = &target.url;
	let bad = || RelayError::BadUrl(url.clone());
	let host = dialable(url.host().ok_or_else(bad)?);
	let port = url.port_or_known_default().ok_or_else(bad)?;
	let authority = format!("{}:{port}", url.host_str().ok_or_else(bad)?);
	let tcp = match proxy.for_target(url)? {
		Some(proxy) => {
			if proxy.scheme() != "http" {
				return Err(RelayError::HttpsProxy { proxy: shown(&proxy) });
			}
			let at = dialable(
				proxy
					.host()
					.ok_or_else(|| RelayError::BadUrl(proxy.clone()))?,
			);
			let mut tcp = tcp(&at, proxy.port_or_known_default().unwrap_or(80)).await?;
			tunnel(&mut tcp, &authority).await?;
			tcp
		},
		None => tcp(&host, port).await?,
	};
	let Some(tls) = tls else {
		return Ok((MaybeTlsStream::Plain(tcp), authority));
	};
	let name = ServerName::try_from(host).map_err(|_| bad())?;
	let tls = tokio_rustls::TlsConnector::from(Arc::clone(tls))
		.connect(name, tcp)
		.await
		.map_err(tls_error)?;
	Ok((MaybeTlsStream::Rustls(tls), authority))
}

/// The relay's link, up: a stream to the relay ([`open`]; the first of
/// [`DIAL_RACE`] to finish TLS to a TLS relay), then [`link_up`]; with
/// the protocol version it speaks. When the upgrade or the challenge fails on
/// that stream, the next one the race opened takes over, unless the relay
/// itself refused ([`refused`]); the rest are dropped unused. Without a
/// stream that gets there, the first failure.
async fn dial(shared: &Shared) -> Result<(WebSocketStream<Stream>, u8), RelayError> {
	let racers = if shared.tls.is_some() { DIAL_RACE } else { 1 };
	let mut race = tokio::task::JoinSet::new();
	for _ in 0..racers {
		let target = shared.target.clone();
		let tls = shared.tls.clone();
		let proxy = shared.proxy.clone();
		race.spawn(async move { open(&target, tls.as_ref(), &proxy).await });
	}
	let mut first = None;
	while let Some(opened) = race.join_next().await {
		let error = match opened.unwrap_or(Err(RelayError::Ended(None))) {
			Ok((stream, authority)) => match link_up(shared, stream, &authority).await {
				Ok(up) => return Ok(up),
				Err(error) if refused(&error) => return Err(error),
				Err(error) => error,
			},
			Err(error) => error,
		};
		first.get_or_insert(error);
	}
	Err(first.unwrap_or(RelayError::Ended(None)))
}

/// Whether `error` is the relay's own answer, which another connection
/// would get too: its `Closing`, or a 4xx to the upgrade.
fn refused(error: &RelayError) -> bool {
	match error {
		RelayError::Closed { .. } => true,
		RelayError::Upgrade(error) => matches!(
			**error,
			tokio_websockets::Error::Upgrade(tokio_websockets::upgrade::Error::DidNotSwitchProtocols(
				400..=499
			))
		),
		_ => false,
	}
}

/// The WebSocket upgrade on `stream` to the relay at `authority`, offering
/// v4 to v1 ([`OFFER`]), and the node's answer to the relay's challenge
/// (v4: the hybrid proof with the alias while it has one; older: the
/// Ed25519 proof, [`RelayError::HybridOnly`] without that key): the link,
/// up, and the protocol version the relay chose. The relay's welcome, and
/// its refusal of the answer, come to [`carry`].
async fn link_up(
	shared: &Shared,
	stream: Stream,
	authority: &str,
) -> Result<(WebSocketStream<Stream>, u8), RelayError> {
	let bad = || RelayError::BadUrl(shared.target.url.clone());
	let upgrade = |error| RelayError::Upgrade(Arc::new(error));
	let scheme = if shared.tls.is_some() { "wss" } else { "ws" };
	let mut request = ClientBuilder::new()
		.uri(&format!("{scheme}://{authority}{PATH}"))
		.map_err(|_| bad())?
		.limits(Limits::default().max_payload_len(Some(MAX_MESSAGE)))
		.add_header(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(OFFER))
		.map_err(upgrade)?;
	if let Some(agent) = &shared.user_agent {
		request = request
			.add_header(USER_AGENT, agent.clone())
			.map_err(upgrade)?;
	}
	let (mut link, response) = request.connect_on(stream).await.map_err(upgrade)?;
	let chosen = response
		.headers()
		.get(SEC_WEBSOCKET_PROTOCOL)
		.map(HeaderValue::as_bytes);
	let version = match chosen {
		Some(chosen) if chosen == PROTOCOL_V4.as_bytes() => 4,
		Some(chosen) if chosen == PROTOCOL_V3.as_bytes() => 3,
		Some(chosen) if chosen == PROTOCOL_V2.as_bytes() => 2,
		Some(chosen) if chosen == PROTOCOL.as_bytes() => 1,
		_ => {
			tracing::debug!(relay = %shared.target.url, "the relay chose no protocol it was offered; speaking v1");
			1
		},
	};
	loop {
		let message = ws::next(&mut link)
			.await
			.ok_or(RelayError::Ended(None))?
			.map_err(|error| RelayError::Broken(Arc::new(error)))?;
		if message.is_close() {
			return Err(RelayError::Ended(CloseFrame::of(&message)));
		}
		if !message.is_binary() {
			continue;
		}
		let payload = message.into_payload();
		match proto::frames(&payload, version).next() {
			Some(Ok(Frame::Challenge { nonce })) => {
				let identity = &shared.identity;
				let mut answer = BytesMut::new();
				if version >= 4 {
					let (sig, alias) = proto::challenge_proof_v4(identity, &nonce);
					let spki = &identity.hybrid().spki()[..];
					Frame::AuthV4 { spki, sig: &sig, alias: alias.as_ref() }
						.encode(version, &mut answer);
				} else {
					let (Some(node), Some(sig)) =
						(identity.legacy_id(), proto::challenge_proof(identity, &nonce))
					else {
						return Err(RelayError::HybridOnly);
					};
					Frame::Auth { node, sig }.encode(version, &mut answer);
				}
				ws::send(&mut link, Message::binary(answer.freeze()))
					.await
					.map_err(|error| RelayError::Broken(Arc::new(error)))?;
				return Ok((link, version));
			},
			Some(Ok(Frame::Closing { reason, retry_after })) => {
				return Err(RelayError::Closed { reason: reason.into(), retry_after });
			},
			Some(Err(error)) => return Err(error.into()),
			_ => {},
		}
	}
}

/// Carries the link (speaking protocol `version`) until it ends, and why it
/// did. One message is written at a time, beside the reads and the
/// deadlines: a write the relay does not take ends the link after
/// [`WRITE_WAIT`], as a ping it does not answer does after its own wait.
async fn carry<S>(shared: &Shared, mut link: WebSocketStream<S>, version: u8) -> RelayError
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	shared.came_up(version);
	let mut pinged: u64 = 0;
	let mut next_ping = Instant::now() + PING_EVERY;
	let mut pong_due: Option<(u64, Instant)> = None;
	// By when the message being written must be. The next ping waits for it.
	let mut write_due: Option<Instant> = None;
	loop {
		let next = write_due.unwrap_or(next_ping);
		let wake_at = pong_due.map_or(next, |(_, due)| due.min(next));
		tokio::select! {
			turn = ws::turn(&mut link, write_due.is_some()) => {
				let message = match turn {
					Ok(ws::Turn::Message(message)) => message,
					Ok(ws::Turn::Written) => {
						write_due = None;
						continue;
					},
					Ok(ws::Turn::Closed) => return RelayError::Ended(None),
					Err(error) => return RelayError::Broken(Arc::new(error)),
				};
				if message.is_close() {
					return RelayError::Ended(CloseFrame::of(&message));
				}
				if message.is_binary() {
					let message = Bytes::from(message.into_payload());
					match shared.on_message(&message, version) {
						Ok(Some(pong)) if pong_due.is_some_and(|(n, _)| n == pong) => pong_due = None,
						Ok(_) => {},
						Err(error) => return error,
					}
				}
			},
			() = shared.wake.notified(), if write_due.is_none() => {
				let now = Instant::now();
				let batch = shared.out.lock().take(now);
				if let Some(batch) = batch {
					if let Err(error) = ws::queue(&mut link, Message::binary(batch)) {
						return RelayError::Broken(Arc::new(error));
					}
					write_due = Some(now + WRITE_WAIT);
				}
			},
			() = shared.check.notified() => {
				if pong_due.is_none() {
					pinged += 1;
					pong_due = Some((pinged, Instant::now() + CHECK_WAIT));
					shared.push(Frame::Ping(pinged));
				}
			},
			() = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {
				let now = Instant::now();
				if let Some((_, due)) = pong_due
					&& now >= due
				{
					return RelayError::Timeout(PONG_WAIT);
				}
				if let Some(due) = write_due {
					if now >= due {
						return RelayError::Timeout(WRITE_WAIT);
					}
				} else if now >= next_ping {
					next_ping = now + PING_EVERY;
					if pong_due.is_none() {
						pinged += 1;
						pong_due = Some((pinged, now + PONG_WAIT));
						shared.push(Frame::Ping(pinged));
					}
				}
			},
		}
	}
}

/// TCP to `host` (a name or an address) at `port`.
async fn tcp(host: &str, port: u16) -> Result<TcpStream, RelayError> {
	let unreachable =
		|error| RelayError::Unreachable { at: format!("{host}:{port}"), error: Arc::new(error) };
	let addresses = stencil_os::lookup(host, port).await.map_err(unreachable)?;
	let tcp = TcpStream::connect(addresses.as_slice())
		.await
		.map_err(unreachable)?;
	let _ = tcp.set_nodelay(true);
	#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
	notsent_lowat(&tcp);
	Ok(tcp)
}

/// Sets [`NOTSENT_LOWAT`] on `tcp`; a socket that refuses it still works,
/// with the kernel's deeper queue.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn notsent_lowat(tcp: &TcpStream) {
	use std::os::fd::AsRawFd as _;
	/// `<netinet/tcp.h>`'s, which the `libc` crate leaves out on Apple
	/// systems.
	#[cfg(target_vendor = "apple")]
	const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
	#[cfg(not(target_vendor = "apple"))]
	const TCP_NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
	let lowat = NOTSENT_LOWAT;
	let len = libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4);
	// SAFETY: `tcp` is an open socket and `lowat` a c_int of `len` bytes
	// that outlives the call.
	let set = unsafe {
		libc::setsockopt(
			tcp.as_raw_fd(),
			libc::IPPROTO_TCP,
			TCP_NOTSENT_LOWAT,
			(&raw const lowat).cast(),
			len,
		)
	};
	if set != 0 {
		tracing::debug!(error = %io::Error::last_os_error(), "cannot set TCP_NOTSENT_LOWAT on the relay link");
	}
}

/// Asks the HTTP proxy on `tcp` for a tunnel to `authority`, and reads its
/// answer. A proxy may answer and close before it read the whole request,
/// so its status line counts even when sending the request failed.
async fn tunnel(tcp: &mut TcpStream, authority: &str) -> Result<(), RelayError> {
	let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
	let sent = tcp.write_all(request.as_bytes()).await;
	let mut head = Vec::with_capacity(512);
	let mut chunk = [0u8; 512];
	while head.len() < PROXY_HEAD && !head.windows(4).any(|w| w == b"\r\n\r\n") {
		match tcp.read(&mut chunk).await {
			Ok(0) | Err(_) => break,
			Ok(n) => head.extend_from_slice(&chunk[..n]),
		}
	}
	let status = head
		.split(|&byte| byte == b'\n')
		.next()
		.map_or_default(|line| String::from_utf8_lossy(line).trim().to_owned());
	if status.is_empty() {
		return Err(match sent {
			Err(error) => {
				RelayError::Unreachable { at: authority.to_owned(), error: Arc::new(error) }
			},
			Ok(()) => RelayError::Proxy { status: tr!("relay.proxy_no_answer").into_owned() },
		});
	}
	let accepted = status
		.split_whitespace()
		.nth(1)
		.is_some_and(|code| code.starts_with('2'));
	if accepted {
		Ok(())
	} else {
		Err(RelayError::Proxy { status })
	}
}

/// A TLS handshake's failure: [`RelayError::Untrusted`] when the relay's
/// certificate was refused.
fn tls_error(error: io::Error) -> RelayError {
	let untrusted = error
		.get_ref()
		.and_then(|inner| inner.downcast_ref::<rustls::Error>())
		.is_some_and(|inner| matches!(inner, rustls::Error::InvalidCertificate(_)));
	if untrusted {
		RelayError::Untrusted(Arc::new(error))
	} else {
		RelayError::Tls(Arc::new(error))
	}
}

/// Whether `url` names a plain relay (`http://host[:port]`) rather than a
/// TLS one (`https://host[:port]`).
///
/// # Errors
/// [`RelayError::BadUrl`] for any other URL.
fn plain(url: &Url) -> Result<bool, RelayError> {
	match url.scheme() {
		_ if url.host().is_none() => Err(RelayError::BadUrl(url.clone())),
		"https" => Ok(false),
		"http" => Ok(true),
		_ => Err(RelayError::BadUrl(url.clone())),
	}
}

/// The TLS client configuration for `target`: its pinned certificate, else
/// the OS trust store; ALPN `http/1.1`. `None` for a plain `http://`
/// relay.
///
/// # Errors
/// [`RelayError::BadUrl`] for a URL that is neither, [`RelayError::Tls`]
/// when no configuration can be made (no OS trust store, an unusable
/// pinned certificate).
pub(super) fn client_tls(
	target: &RelayTarget,
) -> Result<Option<Arc<rustls::ClientConfig>>, RelayError> {
	if plain(&target.url)? {
		return Ok(None);
	}
	let setup = |error: rustls::Error| RelayError::Tls(Arc::new(io::Error::other(error)));
	let provider = stencil_tls::provider();
	let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
		.with_safe_default_protocol_versions()
		.map_err(setup)?;
	let mut config = if let Some(ca) = &target.ca {
		let mut roots = rustls::RootCertStore::empty();
		roots
			.add(ca.clone())
			.map_err(|error| RelayError::Tls(Arc::new(io::Error::other(error))))?;
		builder.with_root_certificates(roots).with_no_client_auth()
	} else {
		let verifier = rustls_platform_verifier::Verifier::new(provider).map_err(setup)?;
		builder
			.dangerous()
			.with_custom_certificate_verifier(Arc::new(verifier))
			.with_no_client_auth()
	};
	config.alpn_protocols = vec![b"http/1.1".to_vec()];
	Ok(Some(Arc::new(config)))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_node_identifies_its_application_only_when_configured() {
		use tokio::net::TcpListener;
		use tokio_websockets::ServerBuilder;

		for user_agent in [Some(HeaderValue::from_static("test-client/1.2.3")), None] {
			let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
			let url = format!("http://{}", listener.local_addr().expect("address"));
			let relaying = Relaying {
				identity:   RelayIdentity::ephemeral().expect("identity"),
				target:     RelayTarget::new(url.parse().expect("relay URL")),
				proxy:      ProxyMode::Off,
				user_agent: user_agent.clone(),
			};
			let _link = RelayLink::start(relaying, false).expect("relay link");
			let request = tokio::time::timeout(Duration::from_secs(5), async {
				let (stream, _) = listener.accept().await.expect("connection");
				let (request, _socket) = ServerBuilder::new().accept(stream).await.expect("upgrade");
				request
			})
			.await
			.expect("a relay upgrade");
			assert_eq!(request.uri().path(), PATH);
			assert_eq!(request.headers().get(USER_AGENT), user_agent.as_ref());
		}
	}

	#[test]
	fn failed_dials_back_off_to_about_a_minute_and_a_waiting_caller_to_the_quick_step() {
		let secs = Duration::from_secs_f64;
		// The quick steps: at once, then up to 2 s.
		for failures in 0..QUICK_STEPS {
			let (wait, soonest) = redial_after(&RelayError::Ended(None), failures, false);
			assert_eq!(wait, soonest, "{failures}");
			assert!(wait <= secs(2.0), "{failures}: {wait:?}");
		}
		// Then doubling, jittered by up to a fifth.
		let (wait, soonest) = redial_after(&RelayError::Ended(None), QUICK_STEPS, false);
		assert!((secs(3.2)..=secs(4.0)).contains(&wait), "{wait:?}");
		assert!(soonest <= secs(2.0), "{soonest:?}");
		for failures in [QUICK_STEPS + REDIAL_DOUBLINGS, 1000, u32::MAX - 1] {
			let (wait, soonest) = redial_after(&RelayError::Ended(None), failures, false);
			assert!((secs(51.2)..=secs(64.0)).contains(&wait), "{failures}: {wait:?}");
			assert!(soonest <= secs(2.0), "{failures}: {soonest:?}");
		}
		// What the relay asked for holds, for a waiting caller too.
		let closed = |retry_after| RelayError::Closed { reason: "limited", retry_after };
		let asked = Duration::from_mins(2);
		assert_eq!(redial_after(&closed(asked), 0, true), (asked, asked));
		assert_eq!(redial_after(&closed(asked), 40, false), (asked, asked));
		let (wait, soonest) = redial_after(&closed(Duration::ZERO), 40, false);
		assert!(wait >= secs(51.2) && soonest <= secs(2.0), "a refused proof backs off: {wait:?}");
	}

	/// The queue of a link that is up and speaks v3.
	fn live() -> Out {
		Out { live: true, version: 3, ..Out::default() }
	}

	/// The frames of a message the writer took from a v3 link's queue.
	fn frames(message: &[u8]) -> Vec<Frame<'_>> {
		proto::frames(message, 3)
			.collect::<Result<_, _>>()
			.expect("frames")
	}

	/// The writer drops the datagrams that waited past the sojourn bound,
	/// and sends every control frame (signals too) however long it waited,
	/// and the datagrams within the bound, in the order they were queued.
	#[test]
	fn the_writer_drops_datagrams_that_waited_too_long_and_keeps_the_rest_in_order() {
		let t0 = Instant::now();
		let peer = NodeId::Ed25519([7; 32]);
		let mut out = live();
		assert!(out.push(Frame::Send { route: 1, datagram: b"stale" }, t0));
		assert!(out.push(Frame::Connect { peer }, t0));
		assert!(out.push(Frame::SendTo { peer, datagram: b"stale too" }, t0));
		assert!(out.push(Frame::Signal { peer, payload: b"offer" }, t0));
		assert!(out.push(Frame::Send { route: 2, datagram: b"on the bound" }, t0 + SOJOURN / 3));
		assert!(out.push(Frame::Ping(9), t0 + SOJOURN / 2));
		assert!(out.push(Frame::Send { route: 3, datagram: b"fresh" }, t0 + SOJOURN));
		let now = t0 + SOJOURN / 3 + SOJOURN;
		let message = out.take(now).expect("a message");
		assert_eq!(frames(&message), [
			Frame::Connect { peer },
			Frame::Signal { peer, payload: b"offer" },
			Frame::Send { route: 2, datagram: b"on the bound" },
			Frame::Ping(9),
			Frame::Send { route: 3, datagram: b"fresh" },
		]);
		assert_eq!(out.take(now), None, "the message took the whole queue");

		// Nothing stale: the queue goes out as it is.
		assert!(out.push(Frame::Send { route: 4, datagram: b"next" }, now));
		assert!(out.push(Frame::Ping(10), now));
		let message = out.take(now).expect("a message");
		assert_eq!(frames(&message), [Frame::Send { route: 4, datagram: b"next" }, Frame::Ping(10)]);
	}

	/// A full queue refuses more while what it holds is fresh, and makes
	/// room by dropping what waited past the bound.
	#[test]
	fn a_full_queue_makes_room_by_dropping_what_waited_too_long() {
		let t0 = Instant::now();
		let datagram = vec![5u8; 60_000];
		let mut out = live();
		assert!(out.push(Frame::Ping(1), t0));
		let mut queued = 0;
		while out.push(Frame::Send { route: 1, datagram: &datagram }, t0) {
			queued += 1;
		}
		assert!(queued > 1 && out.buf.len() <= OUT_CAP, "{queued} queued");
		assert!(
			!out.push(Frame::Send { route: 2, datagram: &datagram }, t0 + SOJOURN),
			"the queue is full of datagrams within the bound"
		);
		let later = t0 + SOJOURN + Duration::from_millis(1);
		assert!(out.push(Frame::Send { route: 2, datagram: &datagram }, later));
		let message = out.take(later).expect("a message");
		assert_eq!(frames(&message), [Frame::Ping(1), Frame::Send {
			route:    2,
			datagram: &datagram,
		},]);
	}

	/// Over v4 a node learns a hybrid peer's key (checked against its id,
	/// then kept) and reaches it by either of its ids; an unknown hybrid id
	/// has no key. Over v3 a hybrid peer cannot be named at all.
	#[tokio::test]
	async fn a_v4_link_looks_up_a_hybrid_peers_key_and_reaches_it_by_either_id() {
		use crate::testing::relay::{Behaviour, LoopbackRelay};

		const WITHIN: Duration = Duration::from_secs(5);
		for v3_only in [false, true] {
			let behaviour = Behaviour { legacy_until: u64::MAX, v3_only, ..Behaviour::default() };
			let relay = LoopbackRelay::with(behaviour).await.expect("relay");
			let identity = || RelayIdentity::ephemeral_until(u64::MAX).expect("key");
			let (a_id, b_id) = (identity(), identity());
			let start = |identity| {
				let relaying = Relaying {
					identity,
					target: relay.target(),
					proxy: ProxyMode::Off,
					user_agent: None,
				};
				RelayLink::start(relaying, false).expect("relay link")
			};
			let a = start(a_id.clone());
			let b = start(b_id);
			a.wait_up(WITHIN).await.expect("a up");
			b.wait_up(WITHIN).await.expect("b up");
			while relay.registrations() < 2 {
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			let legacy = a_id.legacy_id().expect("alias");
			b.reach(legacy, WITHIN).await.expect("by the Ed25519 id");
			if v3_only {
				assert!(matches!(b.peer_key(a_id.id(), WITHIN).await, Err(RelayError::NoPeer(_))));
				assert!(matches!(b.reach(a_id.id(), WITHIN).await, Err(RelayError::NoPeer(_))));
				continue;
			}
			b.shared.peer_key(a_id.id(), &a_id.hybrid().spki()[..]);
			assert!(
				!b.shared.keys.lock().contains_key(&a_id.id()),
				"a key no lookup waits for is not taken"
			);
			let key = b.peer_key(a_id.id(), WITHIN).await.expect("a's key");
			assert_eq!(key.x448(), a_id.hybrid().x448_public());
			assert!(b.shared.keys.lock().contains_key(&a_id.id()), "kept");
			assert!(b.shared.lookups.lock().is_empty(), "no lookup waits any more");
			b.reach(a_id.id(), WITHIN).await.expect("by the hybrid id");
			let stranger = NodeId::Hybrid([9; 32]);
			assert!(matches!(b.peer_key(stranger, WITHIN).await, Err(RelayError::NoPeer(_))));
		}
	}

	/// A relay that stops reading but keeps the connection open ends the
	/// link, so it is redialed.
	#[tokio::test]
	async fn a_link_whose_write_is_stuck_ends() {
		let relaying = Relaying {
			identity:   RelayIdentity::ephemeral().expect("identity"),
			target:     RelayTarget::new("http://127.0.0.1:1".parse().expect("relay URL")),
			proxy:      ProxyMode::Off,
			user_agent: None,
		};
		let link = RelayLink::start(relaying, false).expect("relay link");
		// Smaller than the signal, and never read.
		let (near, _far) = tokio::io::duplex(64);
		let ws = ClientBuilder::new().take_over(near);
		let carried = tokio::time::timeout(WRITE_WAIT * 2, carry(&link.shared, ws, 4));
		let (ended, queued) = tokio::join!(carried, async {
			link.send_signal(NodeId::Hybrid([9; 32]), &[0; MAX_SIGNAL])
		});
		assert!(queued, "the link is up");
		assert!(matches!(ended, Ok(RelayError::Timeout(_))), "{ended:?}");
	}

	/// The log says why the relay ended a link, up or not yet, and with what
	/// HTTP status it refused one. What the relay wrote stays on its line.
	#[tokio::test]
	async fn the_log_says_why_the_relay_ended_or_refused_a_link() {
		use tokio::net::TcpListener;
		use tokio_websockets::{CloseCode, ServerBuilder};

		#[derive(Clone, Debug, Default)]
		struct Event {
			status:       Option<u64>,
			close_code:   Option<u64>,
			close_reason: Option<String>,
		}
		impl tracing::field::Visit for Event {
			fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
				match field.name() {
					"status" => self.status = Some(value),
					"close_code" => self.close_code = Some(value),
					_ => {},
				}
			}

			fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
				if field.name() == "close_reason" {
					self.close_reason = Some(format!("{value:?}"));
				}
			}
		}
		#[derive(Clone, Default)]
		struct Capture(Arc<Mutex<Vec<Event>>>);
		impl tracing::Subscriber for Capture {
			fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
				*meta.level() <= tracing::Level::INFO
			}

			fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
				tracing::span::Id::from_u64(1)
			}

			fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

			fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

			fn event(&self, event: &tracing::Event<'_>) {
				let mut fields = Event::default();
				event.record(&mut fields);
				if fields.status.is_some() || fields.close_code.is_some() {
					self.0.lock().push(fields);
				}
			}

			fn enter(&self, _: &tracing::span::Id) {}

			fn exit(&self, _: &tracing::span::Id) {}
		}

		// With one subscriber in the process, a log call another test's thread
		// makes first is cached as disabled for all; with two, each is asked.
		let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
		let capture = Capture::default();
		// The link's task runs on this thread too.
		let _logging = tracing::subscriber::set_default(capture.clone());

		let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
		let url = format!("http://{}", listener.local_addr().expect("address"));
		let relaying = Relaying {
			identity:   RelayIdentity::ephemeral_until(u64::MAX).expect("identity"),
			target:     RelayTarget::new(url.parse().expect("relay URL")),
			proxy:      ProxyMode::Off,
			user_agent: None,
		};
		let _link = RelayLink::start(relaying, false).expect("relay link");
		let serve = async {
			let mut links = Vec::new();
			for (challenge, code, reason) in
				[(true, 1012, "relay restarting\nforged"), (false, 4001, "too early")]
			{
				let (stream, _) = listener.accept().await.expect("connection");
				let (_, mut ws) = ServerBuilder::new().accept(stream).await.expect("upgrade");
				if challenge {
					let mut frame = BytesMut::new();
					Frame::Challenge { nonce: [7; 32] }.encode(1, &mut frame);
					let sent = ws::send(&mut ws, Message::binary(frame.freeze())).await;
					sent.expect("the challenge");
					let answer = ws::next(&mut ws).await.expect("open").expect("the answer");
					assert!(answer.is_binary());
				}
				let code = CloseCode::try_from(code).expect("a close code");
				let sent = ws::send(&mut ws, Message::close(Some(code), reason)).await;
				sent.expect("the close");
				links.push(ws);
			}
			let (mut refused, _) = listener.accept().await.expect("connection");
			let mut head = Vec::new();
			while !head.ends_with(b"\r\n\r\n") {
				head.push(refused.read_u8().await.expect("the request"));
			}
			let answer = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
			refused.write_all(answer).await.expect("the refusal");
			// The next dial comes after the refusal was logged.
			listener.accept().await.expect("connection");
			// Open until now, so no reset overtook what was sent.
			(links, refused)
		};
		tokio::time::timeout(Duration::from_secs(20), serve)
			.await
			.expect("every dial comes");

		let events = capture.0.lock().clone();
		let [up, early, refused] = &events[..] else {
			panic!("an event for each end, not:\n{events:?}");
		};
		assert_eq!(up.close_code, Some(1012));
		let up_reason = up.close_reason.as_deref().expect("a reason");
		assert!(
			up_reason.contains("relay restarting\\nforged") && !up_reason.contains('\n'),
			"{up_reason}"
		);
		assert_eq!(early.close_code, Some(4001));
		assert!(
			early
				.close_reason
				.as_deref()
				.is_some_and(|r| r.contains("too early")),
			"{early:?}"
		);
		assert_eq!(refused.status, Some(503));
	}

	/// However long a close reason is and whatever it holds, the log gets a
	/// short piece of one line; a close frame without a code says nothing.
	#[test]
	fn a_close_reason_is_logged_short_and_escaped() {
		use tokio_websockets::CloseCode;

		let code = Some(CloseCode::try_from(1012).expect("a close code"));
		let shown = |reason: &str| {
			let close = CloseFrame::of(&Message::close(code, reason)).expect("a code");
			assert_eq!(close.code, 1012);
			close.shown_reason().map(|shown| format!("{shown:?}"))
		};
		assert_eq!(shown(""), None);
		let hostile = shown("a\nb\r\u{1b}[31m\u{202e}\" status=200").expect("a reason");
		assert!(hostile.chars().all(|c| c.is_ascii() && !c.is_control()), "{hostile}");
		assert!(hostile.contains("\\\" status"), "it cannot end its own quotes: {hostile}");
		let long = shown(&"\u{1}".repeat(123)).expect("a reason");
		assert!(long.len() < 1000, "{} bytes", long.len());
		assert!(CloseFrame::of(&Message::close(None, "")).is_none());
	}

	/// Hangs a node's link at the relay while the node sends to a peer
	/// until its write blocks, asks the link to prove itself when `check`,
	/// and waits until the node registered again and the peer reaches it:
	/// how long that took from the blocked write. Panics past `most`.
	async fn redialed_past_a_blocked_write(check: bool, most: Duration) -> Duration {
		use crate::testing::relay::LoopbackRelay;

		const WITHIN: Duration = Duration::from_secs(5);
		let relay = LoopbackRelay::start().await.expect("relay");
		let start = |identity| {
			let relaying =
				Relaying { identity, target: relay.target(), proxy: ProxyMode::Off, user_agent: None };
			RelayLink::start(relaying, false).expect("relay link")
		};
		let identity = || RelayIdentity::ephemeral().expect("key");
		let (a_identity, b_identity) = (identity(), identity());
		let (a_id, b_id) = (a_identity.id(), b_identity.id());
		let (a, b) = (start(a_identity), start(b_identity));
		let first = a.wait_welcomed(WITHIN).await.expect("a up");
		b.wait_welcomed(WITHIN).await.expect("b up");
		let addr = a.reach(b_id, WITHIN).await.expect("a route to b");
		assert!(relay.hang(&a_id), "a had a link");
		let datagram = vec![0u8; 60_000];
		let filling = Instant::now();
		// What is still queued a while after it was sent waits for a write.
		loop {
			a.send(addr, &datagram, None);
			tokio::time::sleep(Duration::from_millis(1)).await;
			if a.shared.out.lock().buf.len() > 5 * datagram.len() {
				break;
			}
			assert!(filling.elapsed() < WITHIN, "the socket's buffers fill");
		}
		let blocked = Instant::now();
		if check {
			a.check();
		}
		while relay.registrations() < 3 {
			assert!(blocked.elapsed() < most, "not redialed after {:?}", blocked.elapsed());
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		let took = blocked.elapsed();
		let next = a.wait_welcomed(WITHIN).await.expect("a back up");
		assert_ne!(first, next);
		// A watcher can miss the whole outage between its two waits.
		tokio::time::timeout(CHECK_WAIT, a.wait_down(first))
			.await
			.expect("the first link ended before the new welcome");
		b.reach(a_id, WITHIN)
			.await
			.expect("b reaches a on its new link");
		// A cached route on b need not belong to the replacement link.
		assert!(b.send_signal(a_id, b"probe"));
		let probe = tokio::time::timeout(WITHIN, a.incoming_signals().recv_async())
			.await
			.expect("the new link carries signals")
			.expect("the signal queue is open");
		assert_eq!(probe.from, b_id);
		assert_eq!(&probe.payload[..], b"probe");
		took
	}

	/// A relay that stops taking data without closing the connection blocks
	/// the link's write. The link still ends on its own deadline and is
	/// redialed.
	#[tokio::test]
	async fn a_link_with_a_blocked_write_is_redialed() {
		redialed_past_a_blocked_write(false, WRITE_WAIT + CHECK_WAIT * 2).await;
	}

	/// A link asked to prove itself while its write is blocked is redialed
	/// within the check's wait.
	#[tokio::test]
	async fn a_check_redials_a_link_with_a_blocked_write() {
		redialed_past_a_blocked_write(true, CHECK_WAIT * 3).await;
	}

	/// A link that is down queues nothing, and one that comes up starts
	/// with an empty queue.
	#[test]
	fn a_link_that_is_down_queues_nothing() {
		let now = Instant::now();
		let mut out = Out::default();
		assert!(!out.push(Frame::Ping(1), now));
		out.live = true;
		assert!(out.push(Frame::Send { route: 1, datagram: b"old link" }, now));
		out.clear();
		assert_eq!(out.take(now), None);
	}
}
