//! Dialing peers. A [`PeerConn`] is a connection to a proven peer on one
//! protocol; [`Net::connect`] keeps one per peer and protocol in the
//! node's pool and dials (one attempt for every caller, racing the peer's
//! ways) when it has none; [`Net::dial`] dials one way.
//!
//! A dial ends when the peer's listener took the connection: the listener
//! opens one unidirectional stream and sends [`READY`] on it, or the peer
//! closes the connection with why not ([`close`]).

use std::{
	collections::HashMap,
	net::SocketAddr,
	ops::Deref,
	sync::{Arc, LazyLock, Weak},
	time::Duration,
};

use parking_lot::Mutex;
use tokio::{sync::watch, task::AbortHandle, time::Instant};

use super::{
	NetError, ProtocolOpts, WayError, claim, close,
	net::{Inner, Net},
};
use crate::{
	BiStream, Conn, ConnectionError, Interfaces, KeyFiles, Network, NodeId, NodeIdKind, PeerInfo,
	VarInt, Way,
	punch::PunchError,
	race::{self, Resolved},
	relay::RelayError,
	tls::{self, Presented, TlsOpts},
};

/// The byte a node's listener sends, on the first stream it opens toward
/// the dialer, once it took the connection.
pub(super) const READY: u8 = 1;
/// TLS's `no_application_protocol` alert, which QUIC closes a handshake
/// with when the server speaks none of the client's protocols.
const NO_APPLICATION_PROTOCOL: u8 = 120;
/// The name a direct dial asks for (the pinned key is what is checked).
const SERVER_NAME: &str = KeyFiles::NODE.cert_name;
/// How long a relay way waits for the relay's link and its route to the
/// node before it fails.
const REACH: Duration = Duration::from_secs(5);
/// How many streams the peer may open toward this node at once on a
/// connection this node dialed: QUIC's usual 100 of each, as
/// [`ProtocolOpts::default`], so either side opens streams.
const DIALED: ProtocolOpts = ProtocolOpts { bidi: 100, uni: 100 };
/// How often the pool looks for idle connections at least, and at most.
const SWEEP: std::ops::RangeInclusive<Duration> =
	Duration::from_millis(10)..=Duration::from_secs(15);

/// A connection to a peer on one protocol, from [`Net::connect`],
/// [`Net::dial`] or a [`Listener`](super::Listener): the peer proven by the
/// handshake ([`PeerConn::peer`]), the protocol fixed for its life.
///
/// Clones share the connection, which closes when the last handle to it
/// is dropped (or by either side). It dereferences to the [`Conn`] for
/// what this type does not wrap.
#[derive(Clone, Debug)]
pub struct PeerConn {
	/// The connection.
	pub(super) conn: Conn,
	/// The peer.
	pub(super) peer: Arc<PeerInfo>,
	/// The protocol.
	pub(super) alpn: &'static [u8],
}

impl Deref for PeerConn {
	type Target = Conn;

	fn deref(&self) -> &Conn {
		&self.conn
	}
}

impl PeerConn {
	/// The peer: its node as the handshake proved it, and the way, path
	/// and network of the connection.
	pub fn peer(&self) -> &PeerInfo {
		&self.peer
	}

	/// The protocol (ALPN) of the connection.
	pub const fn alpn(&self) -> &'static [u8] {
		self.alpn
	}

	/// The connection itself.
	pub const fn conn(&self) -> &Conn {
		&self.conn
	}

	/// Opens a bidirectional stream as one byte stream (a request).
	pub async fn open_stream(&self) -> Result<BiStream, ConnectionError> {
		let (send, recv) = self.conn.open_bi().await?;
		Ok(BiStream { send, recv })
	}

	/// The next bidirectional stream the peer opens (once it sent on it).
	pub async fn accept_stream(&self) -> Result<BiStream, ConnectionError> {
		let (send, recv) = self.conn.accept_bi().await?;
		Ok(BiStream { send, recv })
	}
}

/// A pool entry's key: the peer and the protocol.
pub(super) type Key = (NodeId, &'static [u8]);

/// What a dial for a key came to, as every caller waiting on it gets it.
type Outcome = Option<Result<PeerConn, NetError>>;

/// The node's dialed connections, one per peer and protocol, and the
/// dials under way.
#[derive(Default)]
pub(super) struct Pool {
	/// The connection or dial of each key.
	slots:   HashMap<Key, Slot>,
	/// How many links keep each key up (the sweeper leaves them).
	links:   HashMap<Key, usize>,
	/// The way that last reached each node, or one a hint gave: tried
	/// first.
	memo:    HashMap<NodeId, Way>,
	/// The id of the last dial started.
	flights: u64,
}

/// One key's pool entry.
enum Slot {
	/// A connection.
	Live(Pooled),
	/// A dial its callers wait on.
	Dialing(Flight),
}

/// A pooled connection and how recently it was used.
struct Pooled {
	/// The connection.
	conn:     PeerConn,
	/// When it was last handed out, or seen carrying data.
	used:     Instant,
	/// Its count of stream frames received then.
	streamed: u64,
}

impl Pooled {
	/// `conn`, used now.
	fn new(conn: PeerConn) -> Self {
		Self { used: Instant::now(), streamed: conn.streamed(), conn }
	}
}

/// A dial that callers wait on.
struct Flight {
	/// Which dial.
	id:      u64,
	/// How many callers wait: the dial stops when the last one gives up.
	waiters: usize,
	/// Its outcome, once there is one.
	done:    watch::Receiver<Outcome>,
	/// Its task.
	task:    AbortHandle,
}

impl Pool {
	/// The live connection pooled for `key`, marked used. Past the legacy
	/// cutoff (`!legacy`) one that a legacy key authenticated (dialed by an
	/// Ed25519 id, through an alias or to an Ed25519 key) is no longer
	/// handed out, and leaves the pool.
	fn warm(&mut self, key: &Key, legacy: bool) -> Option<PeerConn> {
		let Some(Slot::Live(pooled)) = self.slots.get_mut(key) else {
			return None;
		};
		if pooled.conn.close_reason().is_some() {
			return None;
		}
		let peer = pooled.conn.peer();
		let by_legacy = [key.0, peer.node]
			.iter()
			.any(|id| id.kind() == NodeIdKind::Ed25519);
		if by_legacy && !legacy {
			self.slots.remove(key);
			return None;
		}
		pooled.used = Instant::now();
		Some(pooled.conn.clone())
	}

	/// A caller of dial `flight` for `key` gave up: the last one stops it.
	fn leave(&mut self, key: Key, flight: u64) {
		let Some(Slot::Dialing(dialing)) = self.slots.get_mut(&key) else {
			return;
		};
		if dialing.id != flight {
			return;
		}
		dialing.waiters -= 1;
		if dialing.waiters == 0 {
			dialing.task.abort();
			self.slots.remove(&key);
		}
	}

	/// Pools `conn` for `key` unless the pool has a live connection (one it
	/// would hand out while `legacy`) or a dial for it.
	fn offer(&mut self, key: Key, conn: &PeerConn, legacy: bool) {
		if self.warm(&key, legacy).is_none()
			&& !matches!(self.slots.get(&key), Some(Slot::Dialing(_)))
		{
			self
				.slots
				.insert(key, Slot::Live(Pooled::new(conn.clone())));
		}
	}

	/// A link keeps `key` up from now on.
	pub(super) fn link(&mut self, key: Key) {
		*self.links.entry(key).or_default() += 1;
	}

	/// A link of `key` stopped: its connection counts as used now, so it
	/// idles from here.
	pub(super) fn unlink(&mut self, key: Key) {
		if let Some(count) = self.links.get_mut(&key) {
			*count -= 1;
			if *count == 0 {
				self.links.remove(&key);
			}
		}
		if let Some(Slot::Live(pooled)) = self.slots.get_mut(&key) {
			pooled.used = Instant::now();
		}
	}

	/// `way` is to be tried first for `node` ([`Net::add_hint`]).
	pub(super) fn hint(&mut self, node: NodeId, way: Way) {
		self.memo.insert(node, way);
	}

	/// Empties the pool (the node shuts down): stops every dial and returns
	/// the connections.
	pub(super) fn drain(&mut self) -> Vec<PeerConn> {
		self
			.slots
			.drain()
			.filter_map(|(_, slot)| match slot {
				Slot::Live(pooled) => Some(pooled.conn),
				Slot::Dialing(dialing) => {
					dialing.task.abort();
					None
				},
			})
			.collect()
	}

	/// Takes out, at `now`, the connections closed and those unused for
	/// `idle` (no link keeps them, no caller took them, no stream data
	/// arrived), returning the idle ones to close.
	fn sweep(&mut self, now: Instant, idle: Duration) -> Vec<PeerConn> {
		let mut idled = Vec::new();
		let links = &self.links;
		self.slots.retain(|key, slot| {
			let Slot::Live(pooled) = slot else {
				return true;
			};
			if pooled.conn.close_reason().is_some() {
				return false;
			}
			let streamed = pooled.conn.streamed();
			if links.contains_key(key) || streamed != pooled.streamed {
				pooled.streamed = streamed;
				pooled.used = now;
				return true;
			}
			if now.saturating_duration_since(pooled.used) < idle {
				return true;
			}
			idled.push(pooled.conn.clone());
			false
		});
		idled
	}
}

/// A caller waiting on a dial; leaving (done or given up) is counted
/// ([`Pool::leave`]).
struct Waiting<'a> {
	/// The pool.
	pool:   &'a Mutex<Pool>,
	/// The key dialed.
	key:    Key,
	/// The dial.
	flight: u64,
}

impl Drop for Waiting<'_> {
	fn drop(&mut self) {
		self.pool.lock().leave(self.key, self.flight);
	}
}

/// Closes pooled connections unused for `idle` (`0 idle`), looking every
/// quarter of it (within [`SWEEP`]), until the node is gone.
pub(super) async fn sweep(node: Weak<Inner>, idle: Duration) {
	let every = (idle / 4).clamp(*SWEEP.start(), *SWEEP.end());
	let mut tick = tokio::time::interval_at(Instant::now() + every, every);
	loop {
		tick.tick().await;
		let Some(inner) = node.upgrade() else {
			return;
		};
		let idled = inner.pool.lock().sweep(Instant::now(), idle);
		for conn in idled {
			conn.close(0, b"idle");
		}
	}
}

impl Net {
	/// A connection to `node` on `alpn`: the pooled one when it is live
	/// (no await), else a new one, which the pool keeps. Callers that ask
	/// at once share one dial and its outcome. The dial races the node's
	/// ways (the one that reached it last first, then its [`PeerBook`]
	/// ways in order, [`race::race`]), each expecting `node`'s key, tells
	/// the book the way that won ([`PeerBook::reached`]), and returns once
	/// the peer's listener took the connection: until then a connection
	/// waiting in a full-but-unread backlog keeps its caller waiting.
	///
	/// Dropping the future gives up the caller's wait; the dial stops when
	/// the last caller waiting on it gave up.
	///
	/// [`PeerBook`]: crate::PeerBook
	/// [`PeerBook::reached`]: crate::PeerBook::reached
	///
	/// # Errors
	/// [`NetError::NoWays`] when the book knows no way; the peer's answer
	/// ([`NetError::Refused`], [`NetError::NotServing`],
	/// [`NetError::NoProtocol`], [`NetError::Busy`]); every way's failure
	/// ([`NetError::Unreachable`]); [`NetError::Closed`] once this node
	/// shut down.
	pub async fn connect(&self, node: NodeId, alpn: &'static [u8]) -> Result<PeerConn, NetError> {
		self.connect_rtt(node, alpn, None).await
	}

	/// [`Net::connect`], a new direct connection's first round trip guessed
	/// at `rtt` (a link's reconnect, [`tls::client_transport`]).
	pub(super) async fn connect_rtt(
		&self,
		node: NodeId,
		alpn: &'static [u8],
		rtt: Option<Duration>,
	) -> Result<PeerConn, NetError> {
		let key = (node, alpn);
		let (flight, mut done) = {
			let mut pool = self.0.pool.lock();
			if let Some(conn) = pool.warm(&key, crate::legacy_accepted(self.0.tls.legacy_until)) {
				return Ok(conn);
			}
			if *self.0.stopped.borrow() {
				return Err(NetError::Closed);
			}
			if let Some(Slot::Dialing(dialing)) = pool.slots.get_mut(&key) {
				dialing.waiters += 1;
				(dialing.id, dialing.done.clone())
			} else {
				pool.flights += 1;
				let id = pool.flights;
				let (outcome, done) = watch::channel(None);
				let task = tokio::spawn(fly(Arc::clone(&self.0), key, rtt, id, outcome));
				let dialing = Flight { id, waiters: 1, done: done.clone(), task: task.abort_handle() };
				pool.slots.insert(key, Slot::Dialing(dialing));
				(id, done)
			}
		};
		let _waiting = Waiting { pool: &self.0.pool, key, flight };
		let outcome = done
			.wait_for(Option::is_some)
			.await
			.ok()
			.and_then(|outcome| Outcome::clone(&outcome));
		outcome.unwrap_or(Err(NetError::Closed))
	}

	/// A connection to whoever answers at `way` on `alpn`, expecting
	/// `expect`'s key (`None`: any node's, as a setup or join dial before
	/// the peer is known; a relay way needs it). Always a new
	/// handshake, ended as [`Net::connect`]'s; the pool keeps the
	/// connection only when `expect` names the node and it has none for
	/// it.
	///
	/// # Errors
	/// As [`Net::connect`], the one way's failure in
	/// [`NetError::Unreachable`].
	pub async fn dial(
		&self,
		way: &Way,
		expect: Option<NodeId>,
		alpn: &'static [u8],
	) -> Result<PeerConn, NetError> {
		if *self.0.stopped.borrow() {
			return Err(NetError::Closed);
		}
		let (_, conn) = self
			.0
			.race_ways(std::slice::from_ref(way), expect, alpn, None)
			.await?;
		if let Some(node) = expect {
			let legacy = crate::legacy_accepted(self.0.tls.legacy_until);
			self.0.pool.lock().offer((node, alpn), &conn, legacy);
		}
		Ok(conn)
	}
}

/// A dial's task: dials `key` and leaves the outcome in the pool (when the
/// pool still waits on this dial, `id`) and in `outcome` for its callers.
async fn fly(
	inner: Arc<Inner>,
	key: Key,
	rtt: Option<Duration>,
	id: u64,
	outcome: watch::Sender<Outcome>,
) {
	let dialed = inner.dial_node(key.0, key.1, rtt).await;
	{
		let mut pool = inner.pool.lock();
		if matches!(pool.slots.get(&key), Some(Slot::Dialing(dialing)) if dialing.id == id) {
			match &dialed {
				Ok(conn) => {
					pool
						.slots
						.insert(key, Slot::Live(Pooled::new(conn.clone())));
				},
				Err(_) => {
					pool.slots.remove(&key);
				},
			}
		}
	}
	outcome.send_replace(Some(dialed));
}

/// A handshake that completed, before the ready signal.
struct Shaken {
	/// The connection.
	conn:    Conn,
	/// The private network a direct way runs over.
	network: Option<Network>,
}

impl Inner {
	/// Dials `node` on `alpn` for the pool ([`Net::connect`]).
	async fn dial_node(
		&self,
		node: NodeId,
		alpn: &'static [u8],
		rtt: Option<Duration>,
	) -> Result<PeerConn, NetError> {
		let mut ways: Vec<Way> = self
			.pool
			.lock()
			.memo
			.get(&node)
			.cloned()
			.into_iter()
			.collect();
		// A direct path an earlier connection moved to from the relay.
		let upgraded = self.hub.upgraded(&node).map(Way::from);
		if let Some(way) = &upgraded
			&& !ways.contains(way)
		{
			ways.insert(0, way.clone());
		}
		for way in self.peer_book.ways(&node) {
			if !ways.contains(&way) {
				ways.push(way);
			}
		}
		if self.relay.is_some() && !ways.contains(&Way::Relay) {
			ways.push(Way::Relay);
		}
		if ways.is_empty() {
			return Err(NetError::NoWays);
		}
		let raced = self.race_ways(&ways, Some(node), alpn, rtt).await;
		if let Some(direct) = &upgraded
			&& raced.as_ref().ok().map(|(way, _)| way) != Some(direct)
		{
			// It did not answer this time: the relay is the way until a
			// connection moves to a direct path again.
			self.hub.forget_upgraded(&node);
		}
		let (way, conn) = raced?;
		self.peer_book.reached(&node, &way);
		self.pool.lock().memo.insert(node, way);
		Ok(conn)
	}

	/// Races `ways` to a node with key `expect` (`None`: any) on `alpn`;
	/// the first handshake wins and is then waited on until the peer's
	/// listener took it. Returns the way that won with the connection,
	/// announced and watched ([`Hub::watch`](super::link::Hub::watch)).
	pub(super) async fn race_ways(
		&self,
		ways: &[Way],
		expect: Option<NodeId>,
		alpn: &'static [u8],
		rtt: Option<Duration>,
	) -> Result<(Way, PeerConn), NetError> {
		let interfaces: &LazyLock<Interfaces> = &LazyLock::new(Interfaces::current);
		let toward = move |addr: SocketAddr| network_toward(interfaces, addr);
		let start = move |at: usize, resolved: Option<Resolved>| {
			let way = &ways[at];
			async move {
				self
					.handshake(way, resolved, expect, alpn, rtt, interfaces)
					.await
					.map_err(|error| (at, error))
			}
		};
		match race::race(ways, toward, race::STAGGER, start).await {
			Ok((at, Ok(shaken))) => {
				let conn = self.ready(shaken, &ways[at], alpn).await?;
				Ok((ways[at].clone(), conn))
			},
			Ok((_, Err(answer))) => Err(answer),
			Err(failures) => {
				let tried = failures
					.into_iter()
					.map(|(at, error)| (ways[at].clone(), error))
					.collect();
				Err(NetError::Unreachable { tried })
			},
		}
	}

	/// The handshake over `way` (`resolved`: its address, as the race
	/// looked it up), expecting `expect`'s key. `Ok(Err(_))`: the peer
	/// answered that it will not serve `alpn` (the race is over); `Err`:
	/// the way failed.
	async fn handshake(
		&self,
		way: &Way,
		resolved: Option<Resolved>,
		expect: Option<NodeId>,
		alpn: &'static [u8],
		rtt: Option<Duration>,
		interfaces: &LazyLock<Interfaces>,
	) -> Result<Result<Shaken, NetError>, WayError> {
		match way {
			Way::Direct { host, port } => {
				let unresolved =
					|error| WayError::Resolve { host: host.clone(), error: Arc::new(error) };
				let (addr, network) = if let Some(resolved) = resolved {
					resolved.map_err(unresolved)?
				} else {
					let addr = race::resolve(host, *port).await.map_err(unresolved)?;
					(addr, network_toward(interfaces, addr))
				};
				self.direct(addr, network, expect, alpn, rtt).await
			},
			Way::Relay => self.by_relay(expect, alpn, rtt).await,
		}
	}

	/// The handshake with node `expect` through the node's relay: the
	/// handshake from the node's endpoint to the peer's synthetic address,
	/// as on a direct way, as soon as the relay is asked for a route to it
	/// (on a v1 relay, once it routed it), raced against the relay's
	/// refusal.
	async fn by_relay(
		&self,
		expect: Option<NodeId>,
		alpn: &'static [u8],
		rtt: Option<Duration>,
	) -> Result<Result<Shaken, NetError>, WayError> {
		if self.relay.is_none() {
			return Err(WayError::Relay(RelayError::NoRelay));
		}
		let peer = expect.ok_or(WayError::Relay(RelayError::NoId))?;
		let presented = Arc::new(Mutex::new(None));
		let opts = self.opts(vec![alpn]);
		let config = tls::node_client_config(&self.key, expect, Arc::clone(&presented), &opts, rtt)
			.map_err(|error| WayError::Tls(Arc::new(error)))?;
		match self.punch.connect(peer, config, SERVER_NAME, REACH).await {
			Ok(punched) => {
				let conn = punched.into_conn(&self.direct);
				Ok(Ok(Shaken { conn, network: None }))
			},
			Err(PunchError::Relay(error)) => Err(WayError::Relay(error)),
			Err(PunchError::Connect(error)) => Err(WayError::Connect(error)),
			Err(PunchError::Connection(error)) => failed(error, alpn, expect, &presented),
			Err(PunchError::Timeout(after)) => Err(WayError::Timeout(after)),
			Err(PunchError::Exhausted(_) | PunchError::Seal(_)) => {
				Err(WayError::Relay(RelayError::Timeout(REACH)))
			},
		}
	}

	/// The handshake with `addr` from the node's endpoint, presenting the
	/// node's certificate and expecting `expect`'s key.
	async fn direct(
		&self,
		addr: SocketAddr,
		network: Option<Network>,
		expect: Option<NodeId>,
		alpn: &'static [u8],
		rtt: Option<Duration>,
	) -> Result<Result<Shaken, NetError>, WayError> {
		let presented = Arc::new(Mutex::new(None));
		let opts = self.opts(vec![alpn]);
		let config = tls::node_client_config(&self.key, expect, Arc::clone(&presented), &opts, rtt)
			.map_err(|error| WayError::Tls(Arc::new(error)))?;
		self.direct.permit(addr);
		let connecting = self.endpoint.connect_with(config, addr, SERVER_NAME)?;
		match connecting.await {
			Ok(conn) => {
				let conn = self.direct.dialed(&Conn::from(conn));
				Ok(Ok(Shaken { conn, network }))
			},
			Err(error) => failed(error, alpn, expect, &presented),
		}
	}

	/// Waits until the peer's listener took `shaken` (dialed over `way`):
	/// the connection as a [`PeerConn`], announced and watched, or the
	/// peer's answer.
	async fn ready(
		&self,
		shaken: Shaken,
		way: &Way,
		alpn: &'static [u8],
	) -> Result<PeerConn, NetError> {
		let Shaken { conn, network } = shaken;
		let unreachable =
			|error| NetError::Unreachable { tried: vec![(way.clone(), WayError::Connection(error))] };
		let Some(node) = conn.peer_node() else {
			conn.close(0, b"not a node");
			return Err(unreachable(ConnectionError::LocallyClosed));
		};
		claim::limit(&conn, DIALED);
		if let Err(error) = readied(&conn).await {
			return Err(answer(&error, alpn).unwrap_or_else(|| unreachable(error)));
		}
		// Dialed by its legacy id, an upgraded peer proves its hybrid one
		// with the alias that names it: the same peer, reported as both.
		let peer = PeerInfo {
			node,
			alias: conn.peer_alias(self.tls.legacy_until),
			way: way.clone(),
			path: conn.path(),
			addr: conn.remote_addr(),
			network,
		};
		let conn = PeerConn { conn, peer: Arc::new(peer), alpn };
		self.hub.watch(&conn);
		Ok(conn)
	}

	/// The TLS settings of this node with `alpns` offered (a dial offers
	/// its one protocol; [`Net::declare`] serves more).
	pub(super) const fn opts(&self, alpns: Vec<&'static [u8]>) -> TlsOpts {
		TlsOpts {
			alpns,
			idle: self.tls.idle,
			bidi: self.tls.bidi,
			uni: self.tls.uni,
			early_data: self.tls.early_data,
			client_auth: self.tls.client_auth,
			max_udp_payload: self.tls.max_udp_payload,
			congestion: self.tls.congestion,
			legacy_until: self.tls.legacy_until,
		}
	}
}

/// Waits for the listener's [`READY`] on `conn`; `Err`: why the connection
/// closed instead (a connection still open that sent anything else is
/// closed here).
async fn readied(conn: &Conn) -> Result<(), ConnectionError> {
	if let Ok(mut stream) = conn.accept_uni().await {
		let mut byte = [0_u8];
		if stream.read_exact(&mut byte).await.is_ok() && byte == [READY] {
			return Ok(());
		}
	}
	if let Some(error) = conn.close_reason() {
		return Err(error);
	}
	conn.close(0, b"no ready signal");
	Err(ConnectionError::LocallyClosed)
}

/// How a dial on `alpn` expecting `expect` failed with `error`: the peer's
/// answer, a peer presenting another key than expected (neither as its
/// key nor as its alias), or the connection failing.
fn failed(
	error: ConnectionError,
	alpn: &'static [u8],
	expect: Option<NodeId>,
	presented: &Mutex<Option<Presented>>,
) -> Result<Result<Shaken, NetError>, WayError> {
	if let Some(answer) = answer(&error, alpn) {
		return Ok(Err(answer));
	}
	let seen = presented.lock().take();
	match (expect, seen) {
		(Some(expected), Some(seen))
			if seen.node != Some(expected) && seen.alias != Some(expected) =>
		{
			Err(WayError::WrongKey { expected, seen: seen.fingerprint })
		},
		_ => Err(WayError::Connection(error)),
	}
}

/// The peer's own answer in how `error` closed a dial on `alpn` (refused,
/// not serving it now, busy, not speaking it), as opposed to a way that
/// failed.
fn answer(error: &ConnectionError, alpn: &'static [u8]) -> Option<NetError> {
	match error {
		ConnectionError::ApplicationClosed(closed) => {
			let code = closed.error_code;
			if code == VarInt::from_u32(close::DENIED) {
				let reason = String::from_utf8_lossy(&closed.reason).into_owned();
				Some(NetError::Refused { reason })
			} else if code == VarInt::from_u32(close::NOT_SERVING) {
				Some(NetError::NotServing { alpn })
			} else if code == VarInt::from_u32(close::BUSY) {
				Some(NetError::Busy { alpn })
			} else {
				None
			}
		},
		ConnectionError::ConnectionClosed(closed)
			if closed.error_code == noq::TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL) =>
		{
			Some(NetError::NoProtocol { alpn })
		},
		_ => None,
	}
}

/// The private network the system routes `addr` over
/// ([`Interfaces::toward`]), the interfaces listed once per dial and only
/// when needed; none for loopback.
fn network_toward(interfaces: &LazyLock<Interfaces>, addr: SocketAddr) -> Option<Network> {
	if addr.ip().is_loopback() {
		return None;
	}
	interfaces.toward(addr)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{ProtocolOpts, testing::mesh};

	/// The protocol the test nodes declare.
	const A: &[u8] = b"test/a";

	/// Past the cutoff the pool hands out no connection a legacy key
	/// authenticated (dialed by an Ed25519 id, or to an Ed25519 key) and
	/// forgets it; a hybrid one it still hands out.
	#[tokio::test]
	async fn past_the_cutoff_a_legacy_pooled_connection_is_not_handed_out() {
		let nets = mesh(2, &[A]);
		let (a, b) = (&nets[0], &nets[1]);
		let mut listener = b.listen(A, ProtocolOpts::default()).expect("claim");
		let (dialed, _taken) = tokio::join!(a.connect(b.id(), A), listener.accept());
		let conn = dialed.expect("connected");
		let legacy = NodeId::Ed25519([7; 32]);
		let as_peer = |node, alias| PeerConn {
			conn: conn.conn.clone(),
			peer: Arc::new(PeerInfo { node, alias, ..PeerInfo::clone(&conn.peer) }),
			alpn: A,
		};
		let cases = [
			((legacy, A), as_peer(b.id(), Some(legacy)), "dialed by its legacy id"),
			((b.id(), A), as_peer(legacy, None), "an Ed25519 key"),
			((b.id(), A), as_peer(b.id(), None), "a hybrid key"),
		];
		for (key, pooled, what) in cases {
			let hybrid = key.0 == b.id() && pooled.peer.node == b.id();
			let mut pool = Pool::default();
			pool.slots.insert(key, Slot::Live(Pooled::new(pooled)));
			assert!(pool.warm(&key, true).is_some(), "{what}: before the cutoff");
			assert_eq!(pool.warm(&key, false).is_some(), hybrid, "{what}: after it");
			assert_eq!(pool.slots.contains_key(&key), hybrid, "{what}: kept only if handed out");
		}
	}
}
