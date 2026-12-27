//! A relay on loopback for tests.
//!
//! A routing-only stand-in for the relay service (`apps/relay`,
//! `GET /node`), on a plain WebSocket at `http://127.0.0.1:<port>`, or
//! behind TLS at `https://127.0.0.1:<port>` ([`Behaviour::tls`]).
//!
//! It negotiates `stencil-relay.v4` (or v3 at most, [`Behaviour::v3_only`];
//! v2 at most, [`Behaviour::v2_only`]; or v1 alone, [`Behaviour::v1_only`]),
//! registers nodes by challenge (on v4 a hybrid id and its alias, under the
//! same rules and legacy cutoff as the service: [`Behaviour::legacy_until`]),
//! handles what a node sends behind its answer once the answer checks out,
//! routes datagrams (and v2's peer-addressed ones) and v3's signals, naming
//! each node to its peer in the generation the peer addressed (its alias for
//! an Ed25519 id, its hybrid id for a hybrid one), looks up v4's keys, and
//! answers `NoPeer` (and `NoSignal` for a signal to a node whose link is
//! older than v3), as the service does for nodes that keep to the
//! protocol. It has none of the service's limits,
//! idle routes or queue bounds: those are the service's own tests' business
//! (`apps/relay/node_test.go`). What it can do that the service does not,
//! for tests: refuse every proof, be slow toward one node, stall TLS
//! handshakes ([`Behaviour`]), hang on a link ([`LoopbackRelay::hang`]).
//!
//! # Example
//! ```ignore
//! let relay = LoopbackRelay::start().await?;
//! let target = relay.target(); // http://127.0.0.1:<port>
//! relay.disconnect(&node); // the node loses its link
//! relay.restart().await?; // every node is asked back
//! ```

use std::{
	collections::HashMap,
	fmt, io,
	io::Cursor,
	net::{Ipv4Addr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
	time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use http::{HeaderValue, header::SEC_WEBSOCKET_PROTOCOL};
use parking_lot::Mutex;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::{
	io::{AsyncRead, AsyncReadExt as _, AsyncWrite},
	net::{TcpListener, TcpStream},
	sync::watch,
	task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;
use tokio_websockets::{Limits, Message, ServerBuilder, WebSocketStream};

use crate::{
	NodeId, NodeIdKind,
	relay::{
		RelayTarget,
		proto::{
			self, Frame, MAX_MESSAGE, MAX_SIGNAL, PROTOCOL, PROTOCOL_V2, PROTOCOL_V3, PROTOCOL_V4,
			Reason,
		},
		ws,
	},
};

/// How long a restart waits for the old links to close.
const RESTART_GRACE: Duration = Duration::from_secs(3);
/// How long a node has to answer the challenge.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// How long a replaced link is asked to wait, as the service asks.
const REPLACED_RETRY: Duration = Duration::from_secs(30);
/// How long a v1–v3 registration past the legacy cutoff is asked to wait,
/// as the service asks.
const LEGACY_RETRY: Duration = Duration::from_secs(3600);
/// What one message to a node carries at most.
const BATCH: usize = 64 << 10;
/// The longest upgrade request head it reads.
const HEAD_LIMIT: usize = 8 << 10;

/// How a [`LoopbackRelay`] behaves besides routing
/// ([`LoopbackRelay::with`]). The default: a v4 relay on a plain
/// WebSocket, with the legacy cutoff at [`crate::LEGACY_UNTIL`].
#[derive(Clone, Copy, Debug)]
pub struct Behaviour {
	/// Speak `stencil-relay.v1` alone, as relays deployed before v2 do.
	pub v1_only:       bool,
	/// Speak `stencil-relay.v2` at most (v1 to a node that offers only
	/// it), as relays deployed before v3 do.
	pub v2_only:       bool,
	/// Speak `stencil-relay.v3` at most, as relays deployed before v4 do.
	pub v3_only:       bool,
	/// Until when (seconds since the Unix epoch) aliases are registered,
	/// v1–v3 registrations taken and Ed25519 ids resolved: past it, aliases
	/// are ignored, v1–v3 links refused (`Closing`, reason `refused`, retry
	/// in an hour), and a new connect, signal, send-to or key lookup naming
	/// an Ed25519 id (a link's, or an alias registered before) finds no peer.
	pub legacy_until:  u64,
	/// Refuse every node's answer to the challenge (`Closing`, reason
	/// `protocol`), as the service refuses a wrong one.
	pub refuse_proofs: bool,
	/// A slow way from the relay to one node.
	pub slow:          Option<Slow>,
	/// Serve TLS with a fresh self-signed certificate
	/// ([`LoopbackRelay::target`] trusts it), stalling some handshakes.
	pub tls:           Option<Stalls>,
}

impl Default for Behaviour {
	fn default() -> Self {
		Self {
			v1_only:       false,
			v2_only:       false,
			v3_only:       false,
			legacy_until:  crate::LEGACY_UNTIL,
			refuse_proofs: false,
			slow:          None,
			tls:           None,
		}
	}
}

/// A slow way from the relay to a node ([`Behaviour::slow`]).
///
/// What the relay sends it once it registered (its routes, the datagrams
/// behind them) arrives `by` late, in order. What it sends the relay is not
/// slowed.
#[derive(Clone, Copy, Debug)]
pub struct Slow {
	/// The node (any id its link registers).
	pub node: NodeId,
	/// How late.
	pub by:   Duration,
}

/// Stalled TLS handshakes ([`Behaviour::tls`]): the first `first`
/// connections the relay accepts wait `by` before their handshake, as
/// connections landing on a slow edge do.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stalls {
	/// How many of the first connections stall.
	pub first: usize,
	/// For how long.
	pub by:    Duration,
}

/// A relay serving on `127.0.0.1` until dropped.
pub struct LoopbackRelay {
	/// Where it listens.
	addr:    SocketAddr,
	/// The registry now serving (a restart starts a fresh one).
	hub:     Arc<Hub>,
	/// How every generation serves.
	front:   Arc<Front>,
	/// The accept loop, which hands the listener back when it stops.
	serving: Option<JoinHandle<TcpListener>>,
}

/// How every generation of a relay serves.
struct Front {
	/// How it behaves.
	behaviour: Behaviour,
	/// Its TLS acceptor and certificate, when it serves TLS.
	tls:       Option<(TlsAcceptor, CertificateDer<'static>)>,
	/// The connections it accepted so far.
	accepted:  AtomicUsize,
}

/// What the accept loop and every link of one generation share.
struct Hub {
	/// Nodes, links and routes.
	state:         Mutex<State>,
	/// Registrations so far.
	registrations: AtomicU64,
	/// Set to `true` to stop accepting and ask every link back.
	stop:          watch::Sender<bool>,
}

/// Nodes, their links and the routes between them.
#[derive(Default)]
struct State {
	/// The current link of each registered id (a v4 link's hybrid id and
	/// alias both).
	nodes:        HashMap<NodeId, u64>,
	/// The live links, by number.
	links:        HashMap<u64, Entry>,
	/// The last link number handed out.
	last:         u64,
	/// Until when Ed25519 ids (and aliases) are resolved for new
	/// operations ([`Behaviour::legacy_until`]).
	legacy_until: u64,
}

/// What a link's task sends its node, and when it was queued.
type Queued = (Instant, Out);

/// One live link.
struct Entry {
	/// What it proved.
	proven:   Proven,
	/// Where it came from.
	observed: SocketAddr,
	/// The protocol version it speaks: 1 to 4.
	version:  u8,
	/// What its task sends the node.
	out:      flume::Sender<Queued>,
	/// Each route's far link, the route's id there, and the generation it
	/// names the two ends in.
	routes:   HashMap<u32, (u64, u32, NodeIdKind)>,
	/// The route to each far link, per generation.
	by_far:   HashMap<(u64, NodeIdKind), u32>,
	/// The last route id handed out.
	last:     u32,
}

/// What a link proved by its answer to the challenge.
#[derive(Clone, Debug)]
struct Proven {
	/// The node: hybrid on a v4 link, Ed25519 before.
	node:  NodeId,
	/// A v4 link's alias, while legacy ids are accepted.
	alias: Option<NodeId>,
	/// A v4 link's hybrid key.
	spki:  Option<Vec<u8>>,
}

impl Proven {
	/// Every id it registers.
	fn ids(&self) -> impl Iterator<Item = NodeId> {
		std::iter::once(self.node).chain(self.alias)
	}

	/// Its id of `kind`: what a peer that addressed an id of that kind
	/// knows it by.
	fn id_of(&self, kind: NodeIdKind) -> Option<NodeId> {
		self.ids().find(|id| id.kind() == kind)
	}
}

/// What a link's task sends its node.
enum Out {
	/// An encoded frame.
	Frame(Bytes),
	/// Why the link ends, and how long the node should wait.
	Close(Reason, Duration),
	/// Nothing more is read from the link or sent on it, its connection
	/// left open.
	Hang,
}

impl LoopbackRelay {
	/// A v3 relay on a plain WebSocket on a fresh loopback port.
	///
	/// # Errors
	/// When the port cannot be bound.
	pub async fn start() -> io::Result<Self> {
		Self::with(Behaviour::default()).await
	}

	/// A relay that behaves as `behaviour` says, on a fresh loopback port.
	///
	/// # Errors
	/// When the port cannot be bound, or no certificate can be made for
	/// TLS.
	pub async fn with(behaviour: Behaviour) -> io::Result<Self> {
		let tls = behaviour.tls.map(|_| tls_front()).transpose()?;
		let front = Arc::new(Front { behaviour, tls, accepted: AtomicUsize::new(0) });
		let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
		let addr = listener.local_addr()?;
		let hub = Arc::new(Hub::new(behaviour.legacy_until));
		let serving = Some(serve(Arc::clone(&hub), Arc::clone(&front), listener));
		Ok(Self { addr, hub, front, serving })
	}

	/// The relay's URL, as a node's `RelayTarget` names it.
	///
	/// # Panics
	/// Never: a socket address is a valid URL authority.
	pub fn url(&self) -> url::Url {
		let scheme = if self.front.tls.is_some() {
			"https"
		} else {
			"http"
		};
		url::Url::parse(&format!("{scheme}://{}", self.addr))
			.expect("a loopback address is a URL host")
	}

	/// The relay as a node's link targets it: its URL, trusting its
	/// certificate when it serves TLS.
	pub fn target(&self) -> RelayTarget {
		RelayTarget { url: self.url(), ca: self.front.tls.as_ref().map(|(_, cert)| cert.clone()) }
	}

	/// Where it listens.
	pub const fn addr(&self) -> SocketAddr {
		self.addr
	}

	/// How many links are registered now.
	pub fn links(&self) -> usize {
		self.hub.state.lock().links.len()
	}

	/// Moves the cutoff for resolving Ed25519 ids to `legacy_until` (`0`:
	/// passed now), for links already registered too: what the service
	/// does when the cutoff passes while they are up. Registrations keep
	/// [`Behaviour::legacy_until`].
	pub fn set_legacy_until(&self, legacy_until: u64) {
		self.hub.state.lock().legacy_until = legacy_until;
	}

	/// How many registrations it took since it (re)started.
	pub fn registrations(&self) -> u64 {
		self.hub.registrations.load(Ordering::Relaxed)
	}

	/// How many connections it accepted (TLS ones counted before their
	/// handshake) since it started.
	pub fn accepted(&self) -> usize {
		self.front.accepted.load(Ordering::Relaxed)
	}

	/// Closes the link `node` (any id it registered) is on as a restart
	/// would (it is asked back at once); whether it had one.
	pub fn disconnect(&self, node: &NodeId) -> bool {
		let state = self.hub.state.lock();
		let Some(entry) = state.nodes.get(node).and_then(|link| state.links.get(link)) else {
			return false;
		};
		entry
			.out
			.send((Instant::now(), Out::Close(Reason::Restarting, Duration::ZERO)))
			.is_ok()
	}

	/// Hangs the link `node` (any id it registered) is on: the relay reads
	/// and sends nothing more on it but keeps its connection open, so what
	/// the node writes fills the socket's buffers and then waits. Whether
	/// it had one.
	pub fn hang(&self, node: &NodeId) -> bool {
		let state = self.hub.state.lock();
		state
			.nodes
			.get(node)
			.and_then(|link| state.links.get(link))
			.is_some_and(|entry| entry.out.send((Instant::now(), Out::Hang)).is_ok())
	}

	/// Restarts the relay on the same port: every node is asked back and
	/// its link closed, and a fresh registry takes over.
	///
	/// # Errors
	/// When the accept loop cannot be joined (it panicked) or the port
	/// cannot be bound again.
	pub async fn restart(&mut self) -> io::Result<()> {
		self.hub.stop.send_replace(true);
		let listener = match self.serving.take() {
			Some(serving) => serving.await.map_err(io::Error::other)?,
			None => TcpListener::bind(self.addr).await?,
		};
		let deadline = Instant::now() + RESTART_GRACE;
		while !self.hub.state.lock().links.is_empty() && Instant::now() < deadline {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		self.hub = Arc::new(Hub::new(self.front.behaviour.legacy_until));
		self.serving = Some(serve(Arc::clone(&self.hub), Arc::clone(&self.front), listener));
		Ok(())
	}
}

impl fmt::Debug for LoopbackRelay {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("LoopbackRelay")
			.field("addr", &self.addr)
			.field("behaviour", &self.front.behaviour)
			.field("links", &self.links())
			.finish_non_exhaustive()
	}
}

impl Drop for LoopbackRelay {
	fn drop(&mut self) {
		self.hub.stop.send_replace(true);
		if let Some(serving) = self.serving.take() {
			serving.abort();
		}
	}
}

impl Hub {
	/// An empty registry, resolving Ed25519 ids until `legacy_until`.
	fn new(legacy_until: u64) -> Self {
		Self {
			state:         Mutex::new(State { legacy_until, ..State::default() }),
			registrations: AtomicU64::new(0),
			stop:          watch::channel(false).0,
		}
	}
}

impl State {
	/// Registers the new link that proved `proven`, speaking protocol
	/// `version`: its number, and the senders of the links it replaces
	/// (those that had registered any of its ids).
	fn register(
		&mut self,
		proven: Proven,
		observed: SocketAddr,
		version: u8,
		out: flume::Sender<Queued>,
	) -> (u64, Vec<flume::Sender<Queued>>) {
		self.last += 1;
		let link = self.last;
		let ids = proven.clone();
		let entry = Entry {
			proven,
			observed,
			version,
			out,
			routes: HashMap::new(),
			by_far: HashMap::new(),
			last: 0,
		};
		self.links.insert(link, entry);
		let mut replaced: Vec<u64> = ids
			.ids()
			.filter_map(|id| self.nodes.insert(id, link))
			.collect();
		replaced.sort_unstable();
		replaced.dedup();
		let replaced = replaced
			.iter()
			.filter_map(|old| self.links.get(old))
			.map(|old| old.out.clone())
			.collect();
		(link, replaced)
	}

	/// Queues `frame` for `link`'s node, laid out for its version.
	fn push(&self, link: u64, frame: Frame<'_>) {
		if let Some(entry) = self.links.get(&link) {
			let frame = encode(frame, entry.version);
			let _ = entry.out.send((Instant::now(), Out::Frame(frame)));
		}
	}

	/// The link registered under `peer`, for a new operation: none for an
	/// Ed25519 id (registered directly or as an alias) past the cutoff,
	/// whatever the link's age.
	fn resolve(&self, peer: NodeId) -> Option<u64> {
		let legacy = peer.kind() == NodeIdKind::Ed25519;
		self
			.nodes
			.get(&peer)
			.copied()
			.filter(|_| !legacy || crate::legacy_accepted(self.legacy_until))
	}

	/// The far link registered under `peer` for `near`'s request, and
	/// `near`'s id of `peer`'s kind to name it by there; `None` (and
	/// `NoPeer` answered) when `peer` has no link (or is an Ed25519 id past
	/// the cutoff), is `near` itself, or `near` has no id of that kind.
	fn far(&self, near: u64, peer: NodeId) -> Option<(u64, NodeId)> {
		let named = self.resolve(peer).filter(|&far| far != near).zip(
			self
				.links
				.get(&near)
				.and_then(|entry| entry.proven.id_of(peer.kind())),
		);
		if named.is_none() {
			self.push(near, Frame::NoPeer { peer });
		}
		named
	}

	/// A fresh route id on `link` (never 0, never one in use).
	fn fresh(&mut self, link: u64) -> u32 {
		let entry = self.links.get_mut(&link).expect("a live link");
		loop {
			entry.last = entry.last.wrapping_add(1);
			if entry.last != 0 && !entry.routes.contains_key(&entry.last) {
				return entry.last;
			}
		}
	}

	/// Answers `near`'s request for a route to `peer`: the far end hears of
	/// a new route first (naming `near` by its id of `peer`'s kind), so it
	/// knows it before datagrams arrive. One route per pair of links and
	/// generation.
	fn connect(&mut self, near: u64, peer: NodeId) {
		let Some((far, name)) = self.far(near, peer) else {
			return;
		};
		let kind = peer.kind();
		let far_observed = self.links[&far].observed;
		if let Some(&route) = self.links[&near].by_far.get(&(far, kind)) {
			self.push(near, Frame::Route { peer, route, observed: far_observed });
			return;
		}
		let (near_route, far_route) = (self.fresh(near), self.fresh(far));
		let near_entry = self.links.get_mut(&near).expect("a live link");
		near_entry.routes.insert(near_route, (far, far_route, kind));
		near_entry.by_far.insert((far, kind), near_route);
		let observed = near_entry.observed;
		let far_entry = self.links.get_mut(&far).expect("a live link");
		far_entry.routes.insert(far_route, (near, near_route, kind));
		far_entry.by_far.insert((near, kind), far_route);
		self.push(far, Frame::Route { peer: name, route: far_route, observed });
		self.push(near, Frame::Route { peer, route: near_route, observed: far_observed });
	}

	/// Answers `near`'s request for hybrid `peer`'s key: the key its link
	/// proved, else `NoPeer` (an Ed25519 id, no link, or `near` itself).
	fn key(&self, near: u64, peer: NodeId) {
		let spki = self
			.resolve(peer)
			.filter(|&far| far != near)
			.and_then(|far| self.links.get(&far))
			.filter(|entry| entry.proven.node == peer)
			.and_then(|entry| entry.proven.spki.as_deref());
		match spki {
			Some(spki) => self.push(near, Frame::PeerKey { peer, spki }),
			None => self.push(near, Frame::NoPeer { peer }),
		}
	}

	/// Forwards `datagram`, which `link`'s node sent on `route`, to the
	/// route's far end; dropped without such a route.
	fn forward(&self, link: u64, route: u32, datagram: &[u8]) {
		let far = self
			.links
			.get(&link)
			.and_then(|entry| entry.routes.get(&route));
		if let Some(&(far, route, _)) = far {
			self.push(far, Frame::Recv { route, datagram });
		}
	}

	/// Forwards `datagram`, which `link`'s node sent to `peer` (v2's
	/// send-to), over its route to `peer`'s link in `peer`'s generation;
	/// dropped without one.
	fn send_to(&self, link: u64, peer: NodeId, datagram: &[u8]) {
		let route = self.resolve(peer).and_then(|far| {
			self
				.links
				.get(&link)
				.and_then(|entry| entry.by_far.get(&(far, peer.kind())))
		});
		if let Some(&route) = route {
			self.forward(link, route, datagram);
		}
	}

	/// Hands `payload`, which `near`'s node signaled to `peer` (v3), to
	/// `peer`'s link with the sender (by its id of `peer`'s kind) and where
	/// it came from; answers `NoPeer` when `peer` has no link (or is the
	/// sender, or the sender has no id of its kind), `NoSignal` when its
	/// link is older than v3. Ignored from a link older than v3, or past
	/// [`MAX_SIGNAL`].
	fn signal(&self, near: u64, peer: NodeId, payload: &[u8]) {
		let Some(sender) = self.links.get(&near) else {
			return;
		};
		if sender.version < 3 || payload.len() > MAX_SIGNAL {
			return;
		}
		match self.far(near, peer) {
			None => {},
			Some((far, _)) if self.links[&far].version < 3 => {
				self.push(near, Frame::NoSignal { peer });
			},
			Some((far, name)) => {
				self.push(far, Frame::SignalFrom { peer: name, observed: sender.observed, payload });
			},
		}
	}

	/// Ends `link`'s route `route` (and its far half, telling that node).
	fn release(&mut self, link: u64, route: u32) {
		let Some(entry) = self.links.get_mut(&link) else {
			return;
		};
		let Some((far, far_route, kind)) = entry.routes.remove(&route) else {
			return;
		};
		entry.by_far.remove(&(far, kind));
		if let Some(far_entry) = self.links.get_mut(&far) {
			far_entry.routes.remove(&far_route);
			far_entry.by_far.remove(&(link, kind));
		}
		self.push(far, Frame::Gone { route: far_route });
	}

	/// Unregisters `link` (unless a newer link replaced it) and ends its
	/// routes.
	fn remove(&mut self, link: u64) {
		let routes: Vec<u32> = self
			.links
			.get(&link)
			.map_or_default(|entry| entry.routes.keys().copied().collect());
		for route in routes {
			self.release(link, route);
		}
		if let Some(entry) = self.links.remove(&link) {
			for id in entry.proven.ids() {
				if self.nodes.get(&id) == Some(&link) {
					self.nodes.remove(&id);
				}
			}
		}
	}
}

/// A TLS acceptor for `127.0.0.1` with a fresh self-signed certificate,
/// and the certificate.
fn tls_front() -> io::Result<(TlsAcceptor, CertificateDer<'static>)> {
	let minted = rcgen::generate_simple_self_signed(vec![Ipv4Addr::LOCALHOST.to_string()])
		.map_err(io::Error::other)?;
	let cert = minted.cert.der().clone();
	let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(minted.signing_key.serialize_der()));
	let provider = Arc::new(rustls::crypto::ring::default_provider());
	let config = rustls::ServerConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.map_err(io::Error::other)?
		.with_no_client_auth()
		.with_single_cert(vec![cert.clone()], key)
		.map_err(io::Error::other)?;
	Ok((TlsAcceptor::from(Arc::new(config)), cert))
}

/// Runs the accept loop on `listener` until `hub` stops, then hands the
/// listener back.
fn serve(hub: Arc<Hub>, front: Arc<Front>, listener: TcpListener) -> JoinHandle<TcpListener> {
	tokio::spawn(async move {
		let mut stop = hub.stop.subscribe();
		loop {
			let accepted = tokio::select! {
				accepted = listener.accept() => accepted,
				_ = stop.changed() => break,
			};
			if let Ok((tcp, from)) = accepted {
				let _ = tcp.set_nodelay(true);
				tokio::spawn(accept(Arc::clone(&hub), Arc::clone(&front), tcp, from));
			}
		}
		listener
	})
}

/// Serves the connection `tcp` from `from`: TLS first when the relay
/// serves it (stalled, for the first few), then the link.
async fn accept(hub: Arc<Hub>, front: Arc<Front>, tcp: TcpStream, from: SocketAddr) {
	let behaviour = front.behaviour;
	let Some((acceptor, _)) = &front.tls else {
		front.accepted.fetch_add(1, Ordering::Relaxed);
		return link(hub, behaviour, tcp, from).await;
	};
	let nth = front.accepted.fetch_add(1, Ordering::Relaxed);
	if let Some(stalls) = behaviour.tls
		&& nth < stalls.first
	{
		tokio::time::sleep(stalls.by).await;
	}
	if let Ok(tls) = acceptor.accept(tcp).await {
		link(hub, behaviour, tls, from).await;
	}
}

/// Serves one node's link on `stream` from `from`: the upgrade, the
/// challenge, then its frames until it ends.
async fn link<S>(hub: Arc<Hub>, behaviour: Behaviour, mut stream: S, from: SocketAddr)
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	let Some((head, protocol, version)) = upgrade_head(&mut stream, behaviour).await else {
		return;
	};
	// The head goes back in front of the stream for the upgrade to read.
	let (read, write) = tokio::io::split(stream);
	let stream = tokio::io::join(Cursor::new(head).chain(read), write);
	let Ok(builder) = ServerBuilder::new()
		.limits(Limits::default().max_payload_len(Some(MAX_MESSAGE)))
		.add_header(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(protocol))
	else {
		return;
	};
	let Ok((_, mut ws)) = builder.accept(stream).await else {
		return;
	};
	let proven = match prove(&mut ws, version, behaviour.legacy_until).await {
		Ok(_) if behaviour.refuse_proofs => Err((Reason::Protocol, Duration::ZERO)),
		proven => proven,
	};
	let proven = match proven {
		Ok(proven) => proven,
		Err((reason, retry_after)) => {
			close(&mut ws, reason, retry_after).await;
			return;
		},
	};
	let slow = behaviour
		.slow
		.filter(|slow| proven.ids().any(|id| id == slow.node));
	let (out, queue) = flume::unbounded();
	let (id, replaced) = hub.state.lock().register(proven, from, version, out);
	hub.registrations.fetch_add(1, Ordering::Relaxed);
	for replaced in replaced {
		let _ = replaced.send((Instant::now(), Out::Close(Reason::Replaced, REPLACED_RETRY)));
	}
	let queue = match slow {
		Some(slow) => delayed(queue, slow.by),
		None => queue,
	};
	if ws::send(&mut ws, Message::binary(encode(Frame::Welcome { observed: from }, version)))
		.await
		.is_ok()
	{
		carry(&hub, id, version, &mut ws, &queue).await;
	}
	hub.state.lock().remove(id);
}

/// The upgrade request's head, read from `stream` through its blank line,
/// and the subprotocol to answer it with and its version: the highest
/// offered that `behaviour` allows (v4, unless `v3_only`, `v2_only` or
/// `v1_only`; v3, unless `v2_only` or `v1_only`; v2, unless `v1_only`; v1);
/// `None` for none.
async fn upgrade_head<S>(
	stream: &mut S,
	behaviour: Behaviour,
) -> Option<(Vec<u8>, &'static str, u8)>
where
	S: AsyncRead + Unpin,
{
	let mut head = Vec::with_capacity(512);
	while !head.ends_with(b"\r\n\r\n") {
		if head.len() >= HEAD_LIMIT {
			return None;
		}
		head.push(stream.read_u8().await.ok()?);
	}
	let text = std::str::from_utf8(&head).ok()?;
	let offered: Vec<&str> = text
		.lines()
		.filter_map(|line| line.split_once(':'))
		.filter(|(name, _)| {
			name
				.trim()
				.eq_ignore_ascii_case(SEC_WEBSOCKET_PROTOCOL.as_str())
		})
		.flat_map(|(_, value)| value.split(','))
		.map(str::trim)
		.collect();
	let below_v4 = behaviour.v1_only || behaviour.v2_only || behaviour.v3_only;
	let (protocol, version) = if !below_v4 && offered.contains(&PROTOCOL_V4) {
		(PROTOCOL_V4, 4)
	} else if !behaviour.v1_only && !behaviour.v2_only && offered.contains(&PROTOCOL_V3) {
		(PROTOCOL_V3, 3)
	} else if !behaviour.v1_only && offered.contains(&PROTOCOL_V2) {
		(PROTOCOL_V2, 2)
	} else if offered.contains(&PROTOCOL) {
		(PROTOCOL, 1)
	} else {
		return None;
	};
	Some((head, protocol, version))
}

/// `queue`, each item handed on `by` after it was queued: a slow way to
/// the node.
fn delayed(queue: flume::Receiver<Queued>, by: Duration) -> flume::Receiver<Queued> {
	let (late, delayed) = flume::unbounded();
	tokio::spawn(async move {
		while let Ok((at, out)) = queue.recv_async().await {
			tokio::time::sleep_until(tokio::time::Instant::from_std(at + by)).await;
			if late.send((at, out)).is_err() {
				break;
			}
		}
	});
	delayed
}

/// What the link's peer proves by answering a fresh challenge (the first
/// frame of its first message; the rest of that message is ignored, as the
/// service ignores it), on a link speaking `version`: a v4 auth's hybrid id
/// and alias (the alias neither checked nor registered past
/// `legacy_until`), an older link's Ed25519 id. Else why the link closes,
/// and how long the node should wait: a v1–v3 registration past the
/// cutoff is refused without being checked.
async fn prove<S>(
	ws: &mut WebSocketStream<S>,
	version: u8,
	legacy_until: u64,
) -> Result<Proven, (Reason, Duration)>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	let broke = (Reason::Protocol, Duration::ZERO);
	let mut nonce = [0u8; 32];
	getrandom::fill(&mut nonce).map_err(|_| broke)?;
	ws::send(ws, Message::binary(encode(Frame::Challenge { nonce }, version)))
		.await
		.map_err(|_| broke)?;
	let answer = tokio::time::timeout(HANDSHAKE, async {
		loop {
			let message = ws::next(ws).await?.ok()?;
			if message.is_binary() {
				return Some(message.into_payload());
			}
			if message.is_text() || message.is_close() {
				return None;
			}
		}
	})
	.await
	.ok()
	.flatten()
	.ok_or(broke)?;
	if version < 4 && !crate::legacy_accepted(legacy_until) {
		return Err((Reason::Refused, LEGACY_RETRY));
	}
	match proto::frames(&answer, version).next() {
		Some(Ok(Frame::Auth { node, sig })) if proto::check_challenge_proof(&node, &nonce, &sig) => {
			Ok(Proven { node, alias: None, spki: None })
		},
		Some(Ok(Frame::AuthV4 { spki, sig, alias })) => {
			let (node, alias) =
				proto::check_challenge_proof_v4(&nonce, spki, sig, alias, legacy_until).ok_or(broke)?;
			Ok(Proven { node, alias, spki: Some(spki.to_vec()) })
		},
		_ => Err(broke),
	}
}

/// Carries link `id` (speaking protocol `version`) until it ends: the
/// node's frames in, its queue out.
async fn carry<S>(
	hub: &Hub,
	id: u64,
	version: u8,
	ws: &mut WebSocketStream<S>,
	queue: &flume::Receiver<Queued>,
) where
	S: AsyncRead + AsyncWrite + Unpin,
{
	let mut stop = hub.stop.subscribe();
	if *stop.borrow_and_update() {
		close(ws, Reason::Restarting, Duration::ZERO).await;
		return;
	}
	loop {
		tokio::select! {
			message = ws::next(ws) => {
				let Some(Ok(message)) = message else { return };
				if message.is_close() {
					return;
				}
				if !message.is_binary() {
					continue;
				}
				let message = message.into_payload();
				let broke = {
					let mut state = hub.state.lock();
					proto::frames(&message, version).any(|frame| match frame {
						Ok(Frame::Connect { peer }) => {
							state.connect(id, peer);
							false
						},
						Ok(Frame::Key { peer }) => {
							state.key(id, peer);
							false
						},
						Ok(Frame::Send { route, datagram }) => {
							state.forward(id, route, datagram);
							false
						},
						// A frame v1 does not know, on a v1 link.
						Ok(Frame::SendTo { peer, datagram }) => {
							if version >= 2 {
								state.send_to(id, peer, datagram);
							}
							false
						},
						// Ignored on a link older than v3.
						Ok(Frame::Signal { peer, payload }) => {
							state.signal(id, peer, payload);
							false
						},
						Ok(Frame::Ping(n)) => {
							state.push(id, Frame::Pong(n));
							false
						},
						Ok(Frame::Release { route }) => {
							state.release(id, route);
							false
						},
						Ok(_) => false,
						Err(_) => true,
					})
				};
				if broke {
					close(ws, Reason::Protocol, Duration::ZERO).await;
					return;
				}
			},
			out = queue.recv_async() => {
				let Ok((_, out)) = out else { return };
				let mut batch = BytesMut::new();
				let mut next = Some(out);
				while let Some(out) = next {
					match out {
						Out::Frame(frame) => batch.extend_from_slice(&frame),
						Out::Close(reason, retry_after) => {
							if !batch.is_empty() {
								let _ = ws::send(ws, Message::binary(batch.freeze())).await;
							}
							close(ws, reason, retry_after).await;
							return;
						},
						Out::Hang => {
							let _ = stop.changed().await;
							return;
						},
					}
					next = if batch.len() < BATCH {
						queue.try_recv().ok().map(|(_, out)| out)
					} else {
						None
					};
				}
				if ws::send(ws, Message::binary(batch.freeze())).await.is_err() {
					return;
				}
			},
			_ = stop.changed() => {
				close(ws, Reason::Restarting, Duration::ZERO).await;
				return;
			},
		}
	}
}

/// `frame`, encoded for a link speaking `version`.
fn encode(frame: Frame<'_>, version: u8) -> Bytes {
	let mut out = BytesMut::with_capacity(frame.encoded_len(version));
	frame.encode(version, &mut out);
	out.freeze()
}

/// Tells the node why its link ends and how long to wait, then closes the
/// WebSocket; gives up after a second.
async fn close<S>(ws: &mut WebSocketStream<S>, reason: Reason, retry_after: Duration)
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	let _ = tokio::time::timeout(Duration::from_secs(1), async {
		let closing = encode(Frame::Closing { reason, retry_after }, 1);
		ws::send(ws, Message::binary(closing)).await?;
		ws::send(ws, Message::close(None, "")).await
	})
	.await;
}

#[cfg(test)]
mod tests {
	use tokio_websockets::ClientBuilder;

	use super::*;
	use crate::relay::{
		RelayIdentity,
		proto::{OFFER, PATH},
	};

	/// A v4 relay that takes legacy registrations whatever the date.
	async fn never_cut_off() -> LoopbackRelay {
		LoopbackRelay::with(Behaviour { legacy_until: u64::MAX, ..Behaviour::default() })
			.await
			.expect("relay")
	}

	/// The first frame of the next message on `link`, owned.
	async fn next_frame(link: &mut WebSocketStream<TcpStream>) -> Vec<u8> {
		let message = tokio::time::timeout(Duration::from_secs(5), ws::next(link))
			.await
			.expect("a message within five seconds")
			.expect("open")
			.expect("a message");
		message.into_payload().to_vec()
	}

	/// A plain WebSocket to `relay` offering `protocols`, the protocol the
	/// relay chose, and the challenge it opened with.
	async fn upgrade_offering(
		relay: &LoopbackRelay,
		protocols: &'static str,
	) -> (WebSocketStream<TcpStream>, String, [u8; 32]) {
		let tcp = TcpStream::connect(relay.addr()).await.expect("tcp");
		let (mut link, response) = ClientBuilder::new()
			.uri(&format!("ws://{}{PATH}", relay.addr()))
			.expect("uri")
			.add_header(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(protocols))
			.expect("protocol")
			.connect_on(tcp)
			.await
			.expect("upgraded");
		let chosen = response
			.headers()
			.get(SEC_WEBSOCKET_PROTOCOL)
			.and_then(|chosen| chosen.to_str().ok())
			.unwrap_or_default()
			.to_owned();
		let challenge = next_frame(&mut link).await;
		let Some(Ok(Frame::Challenge { nonce })) = proto::frames(&challenge, 1).next() else {
			panic!("a challenge first");
		};
		(link, chosen, nonce)
	}

	/// A plain WebSocket to `relay` as a v1 node, and the challenge it
	/// opened with.
	async fn upgrade(relay: &LoopbackRelay) -> (WebSocketStream<TcpStream>, [u8; 32]) {
		let (link, _, nonce) = upgrade_offering(relay, PROTOCOL).await;
		(link, nonce)
	}

	/// `frame`, sent on `link` (a v1 one).
	async fn send(link: &mut WebSocketStream<TcpStream>, frame: Frame<'_>) {
		send_v(link, frame, 1).await;
	}

	/// `frame`, sent on `link`, which speaks `version`.
	async fn send_v(link: &mut WebSocketStream<TcpStream>, frame: Frame<'_>, version: u8) {
		ws::send(link, Message::binary(encode(frame, version)))
			.await
			.expect("sent");
	}

	/// A node that answers the challenge is welcomed with its address and
	/// counted; a restart asks it back at once and the relay listens on
	/// the same port again.
	#[tokio::test]
	async fn a_node_registers_by_challenge_and_hears_a_restart() {
		let mut relay = never_cut_off().await;
		let (mut link, nonce) = upgrade(&relay).await;
		let key = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let sig = proto::challenge_proof(&key, &nonce).expect("a legacy key");
		send(&mut link, Frame::Auth { node: key.legacy_id().expect("a legacy id"), sig }).await;
		let welcome = next_frame(&mut link).await;
		let Some(Ok(Frame::Welcome { observed })) = proto::frames(&welcome, 1).next() else {
			panic!("a welcome");
		};
		assert!(observed.ip().is_loopback(), "welcomed with its address: {observed}");
		assert_eq!((relay.registrations(), relay.links()), (1, 1));

		relay.restart().await.expect("restart");
		let closing = next_frame(&mut link).await;
		let Some(Ok(Frame::Closing { reason, retry_after })) = proto::frames(&closing, 1).next()
		else {
			panic!("a closing frame");
		};
		assert_eq!((reason, retry_after), (Reason::Restarting, Duration::ZERO));
		assert_eq!(relay.links(), 0);
		let (_again, _) = upgrade(&relay).await;
	}

	/// A signature by another key, for the claimed node, is refused: the
	/// link is closed for breaking the protocol and nothing registers.
	#[tokio::test]
	async fn a_node_that_cannot_prove_its_id_is_refused() {
		let relay = never_cut_off().await;
		let (mut link, nonce) = upgrade(&relay).await;
		let claimed = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let signer = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let sig = proto::challenge_proof(&signer, &nonce).expect("a legacy key");
		send(&mut link, Frame::Auth { node: claimed.legacy_id().expect("a legacy id"), sig }).await;
		let closing = next_frame(&mut link).await;
		let Some(Ok(Frame::Closing { reason, .. })) = proto::frames(&closing, 1).next() else {
			panic!("a closing frame");
		};
		assert_eq!(reason, Reason::Protocol, "refused for breaking the protocol");
		assert_eq!((relay.registrations(), relay.links()), (0, 0));
	}

	/// The relay picks the highest version a node offers: v4 for a v4 node,
	/// v3 for a v3 node, v2 for a v2 node, v1 for a v1 node; v3 at most when
	/// it plays a relay deployed before v4, v2 at most when it plays one
	/// deployed before v3, and v1 alone when it plays one deployed before
	/// v2.
	#[tokio::test]
	async fn the_relay_picks_the_highest_version_offered() {
		let relay = never_cut_off().await;
		assert_eq!(upgrade_offering(&relay, OFFER).await.1, PROTOCOL_V4);
		assert_eq!(
			upgrade_offering(&relay, "stencil-relay.v3, stencil-relay.v2")
				.await
				.1,
			PROTOCOL_V3
		);
		let v3 = LoopbackRelay::with(Behaviour { v3_only: true, ..Behaviour::default() })
			.await
			.expect("relay");
		assert_eq!(upgrade_offering(&v3, OFFER).await.1, PROTOCOL_V3);
		assert_eq!(
			upgrade_offering(&relay, "stencil-relay.v2, stencil-relay.v1")
				.await
				.1,
			PROTOCOL_V2
		);
		assert_eq!(upgrade_offering(&relay, PROTOCOL).await.1, PROTOCOL);
		let v2 = LoopbackRelay::with(Behaviour { v2_only: true, ..Behaviour::default() })
			.await
			.expect("relay");
		assert_eq!(upgrade_offering(&v2, OFFER).await.1, PROTOCOL_V2);
		let old = LoopbackRelay::with(Behaviour { v1_only: true, ..Behaviour::default() })
			.await
			.expect("relay");
		assert_eq!(upgrade_offering(&old, OFFER).await.1, PROTOCOL);
	}

	/// The frames of the next message on a v4 `link`.
	async fn next_v4(link: &mut WebSocketStream<TcpStream>) -> Vec<u8> {
		next_frame(link).await
	}

	/// A v4 link to `relay` registered by `key`'s proof (with its alias when
	/// it has one), welcomed.
	async fn register_v4(relay: &LoopbackRelay, key: &RelayIdentity) -> WebSocketStream<TcpStream> {
		let (mut link, chosen, nonce) = upgrade_offering(relay, OFFER).await;
		assert_eq!(chosen, PROTOCOL_V4);
		let (sig, alias) = proto::challenge_proof_v4(key, &nonce);
		let spki = &key.hybrid().spki()[..];
		send_v(&mut link, Frame::AuthV4 { spki, sig: &sig, alias: alias.as_ref() }, 4).await;
		let welcome = next_v4(&mut link).await;
		assert!(
			matches!(proto::frames(&welcome, 4).next(), Some(Ok(Frame::Welcome { .. }))),
			"welcomed"
		);
		link
	}

	/// A v1 link to `relay` registered by `key`'s Ed25519 proof, welcomed.
	async fn register_v1(relay: &LoopbackRelay, key: &RelayIdentity) -> WebSocketStream<TcpStream> {
		let (mut link, nonce) = upgrade(relay).await;
		let sig = proto::challenge_proof(key, &nonce).expect("a legacy key");
		send(&mut link, Frame::Auth { node: key.legacy_id().expect("a legacy id"), sig }).await;
		let welcome = next_frame(&mut link).await;
		assert!(matches!(proto::frames(&welcome, 1).next(), Some(Ok(Frame::Welcome { .. }))));
		link
	}

	/// The first frame of the next message on `link` (speaking `version`),
	/// owned as its description.
	async fn next_described(link: &mut WebSocketStream<TcpStream>, version: u8) -> String {
		let message = next_frame(link).await;
		format!("{:?}", proto::frames(&message, version).next().expect("a frame"))
	}

	/// A v4 link registers its hybrid id and its alias. Each pair of nodes
	/// talks in the generation of the id addressed: a hybrid-only node
	/// cannot address an Ed25519 id, a v1 node reaching an upgraded node by
	/// its alias is named by its Ed25519 id, and a v4 node reaching it by
	/// its hybrid id is named by its own. A key lookup answers the key a
	/// hybrid node proved, and nothing for an Ed25519 id or the asker
	/// itself.
	#[tokio::test]
	async fn v4_links_register_both_ids_and_name_peers_in_their_generation() {
		let relay = never_cut_off().await;
		let upgraded = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let alias = upgraded.legacy_id().expect("alias");
		let hybrid_only = RelayIdentity::ephemeral_until(0).expect("key");
		let old = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let mut a = register_v4(&relay, &upgraded).await;
		let mut b = register_v4(&relay, &hybrid_only).await;
		let mut c = register_v1(&relay, &old).await;
		assert_eq!(relay.links(), 3);

		send_v(&mut b, Frame::Connect { peer: alias }, 4).await;
		assert_eq!(
			next_described(&mut b, 4).await,
			format!("{:?}", Ok::<_, proto::ProtoError>(Frame::NoPeer { peer: alias })),
			"a hybrid-only node has no id to be named by to an Ed25519 one"
		);

		send_v(&mut b, Frame::Connect { peer: upgraded.id() }, 4).await;
		let to_a = next_described(&mut a, 4).await;
		assert!(to_a.contains(&format!("{:?}", hybrid_only.id())), "{to_a}");
		let to_b = next_described(&mut b, 4).await;
		assert!(to_b.contains(&format!("{:?}", upgraded.id())), "{to_b}");

		send(&mut c, Frame::Connect { peer: alias }).await;
		let to_a = next_described(&mut a, 4).await;
		let old_id = old.legacy_id().expect("legacy");
		assert!(to_a.contains(&format!("{old_id:?}")), "named by its Ed25519 id: {to_a}");
		let to_c = next_described(&mut c, 1).await;
		assert!(to_c.contains(&format!("{alias:?}")), "{to_c}");

		send_v(&mut b, Frame::Key { peer: upgraded.id() }, 4).await;
		let message = next_frame(&mut b).await;
		let Some(Ok(Frame::PeerKey { peer, spki })) = proto::frames(&message, 4).next() else {
			panic!("a peer key");
		};
		assert_eq!((peer, spki), (upgraded.id(), &upgraded.hybrid().spki()[..]));
		for asked in [alias, hybrid_only.id()] {
			send_v(&mut b, Frame::Key { peer: asked }, 4).await;
			assert_eq!(
				next_described(&mut b, 4).await,
				format!("{:?}", Ok::<_, proto::ProtoError>(Frame::NoPeer { peer: asked })),
			);
		}
	}

	/// When the cutoff passes while links are up, Ed25519 ids registered
	/// before it (a v1 link's, an alias) resolve no more: a connect, a
	/// signal or a key lookup naming one finds no peer, while hybrid ids
	/// still route.
	#[tokio::test]
	async fn past_the_cutoff_ed25519_ids_registered_before_resolve_no_more() {
		let relay = never_cut_off().await;
		let upgraded = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let alias = upgraded.legacy_id().expect("alias");
		let old = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let old_id = old.legacy_id().expect("legacy");
		let mut a = register_v4(&relay, &upgraded).await;
		let mut b =
			register_v4(&relay, &RelayIdentity::ephemeral_until(u64::MAX).expect("key")).await;
		let _c = register_v1(&relay, &old).await;
		relay.set_legacy_until(0);
		for peer in [alias, old_id] {
			send_v(&mut b, Frame::Connect { peer }, 4).await;
			assert_eq!(
				next_described(&mut b, 4).await,
				format!("{:?}", Ok::<_, proto::ProtoError>(Frame::NoPeer { peer })),
			);
			send_v(&mut b, Frame::Signal { peer, payload: b"hi" }, 4).await;
			assert_eq!(
				next_described(&mut b, 4).await,
				format!("{:?}", Ok::<_, proto::ProtoError>(Frame::NoPeer { peer })),
			);
		}
		send_v(&mut b, Frame::Connect { peer: upgraded.id() }, 4).await;
		assert!(next_described(&mut a, 4).await.contains("Route"), "hybrid ids still route");
	}

	/// Past the legacy cutoff a v1–v3 registration is refused unchecked
	/// (retry in an hour), and a v4 one registers its hybrid id alone.
	#[tokio::test]
	async fn past_the_cutoff_only_hybrid_ids_register() {
		let relay = LoopbackRelay::with(Behaviour { legacy_until: 0, ..Behaviour::default() })
			.await
			.expect("relay");
		let (mut link, _) = upgrade(&relay).await;
		let old = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		send(&mut link, Frame::Auth { node: old.legacy_id().expect("legacy"), sig: [0; 64] }).await;
		let closing = next_frame(&mut link).await;
		let Some(Ok(Frame::Closing { reason, retry_after })) = proto::frames(&closing, 1).next()
		else {
			panic!("a closing frame");
		};
		assert_eq!((reason, retry_after), (Reason::Refused, LEGACY_RETRY));

		let upgraded = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let mut a = register_v4(&relay, &upgraded).await;
		let mut b =
			register_v4(&relay, &RelayIdentity::ephemeral_until(u64::MAX).expect("key")).await;
		let alias = upgraded.legacy_id().expect("alias");
		send_v(&mut b, Frame::Connect { peer: alias }, 4).await;
		assert_eq!(
			next_described(&mut b, 4).await,
			format!("{:?}", Ok::<_, proto::ProtoError>(Frame::NoPeer { peer: alias })),
			"the alias did not register"
		);
		send_v(&mut b, Frame::Connect { peer: upgraded.id() }, 4).await;
		assert!(next_described(&mut a, 4).await.contains("Route"));
	}
}
