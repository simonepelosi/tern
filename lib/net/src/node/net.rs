//! A node: [`Net::bind`] binds its endpoint (direct UDP and its relay link)
//! behind one pre-authentication gate; every connection that arrives is
//! proven (its peer's key), admitted ([`Admission`], the failure limiter)
//! and handed to the listener of its protocol.

use std::{
	io,
	net::SocketAddr,
	sync::{Arc, Weak},
	time::Duration,
};

use parking_lot::Mutex;
use tokio::{
	sync::{broadcast, watch},
	task::AbortHandle,
};

use super::{
	DEFAULT_MESH_PORT, ListenError, PeerConn,
	claim::Claims,
	close,
	link::Hub,
	pool::{self, Pool},
};
use crate::{
	Admission, Admit, Conn, ConnInfo, Interfaces, NodeId, NodeKey, PeerBook, PeerEvent, PeerInfo,
	Way,
	direct::{self, Candidates, Direct},
	gate::{self, Arriving, Gate, GateOpts, PeerAddr, PreAuthError},
	infra::Infra,
	limit::Source,
	punch::{self, PunchConfig, Puncher},
	relay::{RelayIdentity, RelayLink, Relaying},
	tls::{self, ClientAuth, Congestion, TlsOpts},
};

/// The node's TLS and QUIC settings for the connections it accepts
/// ([`tls::server_config`]), without keep-alives of its own.
///
/// The dialer keeps a connection alive (its pings every
/// [`tls::KEEP_ALIVE`]) and hears the ACKs; the accepting side hears the
/// pings. Pings of the accepting side's own would only double an idle
/// connection's packets and wakeups.
///
/// # Errors
/// When rustls refuses the key or the settings.
fn server_config(key: &NodeKey, opts: &TlsOpts) -> io::Result<noq::ServerConfig> {
	let mut server = tls::server_config(key, opts)?;
	let mut transport = tls::transport(opts, opts.bidi, opts.uni);
	transport.keep_alive_interval(None);
	transport.default_path_keep_alive_interval(None);
	tls::for_nodes(&mut transport);
	server.transport_config(Arc::new(transport));
	Ok(server)
}

/// The node's endpoint, serving `server`: on `direct`, else on
/// [`DEFAULT_MESH_PORT`] of every address (IPv6 dual-stack, IPv4 when
/// that fails), its socket buffers raised to [`crate::live::SOCKET_BUFFER`] and
/// its datagrams allowed up to [`tls::DEFAULT_UDP_PAYLOAD`]
/// ([`tls::endpoint_config`]); with its link to the relay `relaying` names
/// ([`punch::bind`]), advertising `candidates` for direct paths and
/// punching through NAT as `punch` says.
///
/// # Errors
/// The address cannot be bound (in use, not this host's), the relay's URL
/// or certificate is unusable, or no tokio runtime runs the call.
fn bind_endpoint(
	server: noq::ServerConfig,
	direct: Option<SocketAddr>,
	relaying: Option<Relaying>,
	candidates: Candidates,
	punch: PunchConfig,
) -> io::Result<punch::Bound> {
	let socket = match direct {
		Some(addr) => crate::live::bind_udp(addr)?,
		None => crate::live::bind_dual_stack_udp(DEFAULT_MESH_PORT)?,
	};
	punch::bind(socket, tls::endpoint_config(), Some(server), relaying, candidates, punch)
}

/// How a node binds and behaves: its key, its endpoints, the protocols it
/// declares, the seams it consults and its timeouts. [`NetConfig::new`]
/// fills in the defaults.
pub struct NetConfig {
	/// The node's key: its id, what proves it to its relay, and the certificate
	/// its direct connections present (both ways).
	pub key:             NodeKey,
	/// The relay the node links to, through which peers no direct way
	/// reaches are reached ([`Way::Relay`], raced last) and which reaches
	/// the node for them, and the proxy it is reached through
	/// ([`Infra::none`] by default: direct ways only).
	pub infra:           Infra,
	/// The direct endpoint's address. `None`: every address on
	/// [`DEFAULT_MESH_PORT`] (IPv6 dual-stack, else IPv4); tests bind
	/// `127.0.0.1:0`.
	pub direct:          Option<SocketAddr>,
	/// The addresses the node advertises, inside each connection, as its
	/// direct candidates, so a connection made through the relay moves to
	/// a direct path ([`Candidates::Interfaces`] by default; tests fix
	/// them).
	pub candidates:      Candidates,
	/// How the node punches through NAT to peers it reaches through the
	/// relay ([`PunchConfig::for_server`] by default).
	pub punch:           PunchConfig,
	/// The protocols (ALPNs) TLS offers, fixed at bind
	/// (beyond [`Net::declare`]): every protocol a role of the node may
	/// ever serve. Declared is not served: a protocol no listener claims is
	/// refused [`close::NOT_SERVING`].
	pub alpns:           Vec<&'static [u8]>,
	/// Whether 0-RTT is accepted, for every protocol of the endpoint (TLS
	/// configures it per endpoint): only when each one's handlers are
	/// replay-safe. Default `false`.
	pub early_data:      bool,
	/// How many admitted connections a listener may hold before it takes
	/// them; one more is refused [`close::BUSY`]. Default 128.
	pub listen_backlog:  usize,
	/// Where to dial a node.
	pub peer_book:       Arc<dyn PeerBook>,
	/// Who may connect, per protocol.
	pub admission:       Arc<dyn Admission>,
	/// The pre-authentication gate's bounds ([`GateOpts::default`]).
	pub gate:            GateOpts,
	/// How long a silent connection lives. Default 30 s.
	pub idle:            Duration,
	/// How long a pooled connection no link keeps up may go unused before
	/// it is closed. Default 60 s.
	pub pool_idle_close: Duration,
	/// Until when legacy Ed25519 keys and aliases are accepted
	/// ([`TlsOpts::legacy_until`]). Default [`crate::LEGACY_UNTIL`].
	pub legacy_until:    u64,
}

impl NetConfig {
	/// The defaults for everything but the key, the protocols and the seams:
	/// no relay, every address on
	/// [`DEFAULT_MESH_PORT`], no 0-RTT, a backlog of 128, the
	/// default gate, a 30 s idle timeout, a 60 s pool idle close and the
	/// legacy cutoff at [`crate::LEGACY_UNTIL`].
	pub fn new(
		key: NodeKey,
		alpns: Vec<&'static [u8]>,
		peer_book: Arc<dyn PeerBook>,
		admission: Arc<dyn Admission>,
	) -> Self {
		Self {
			key,
			infra: Infra::none(),
			direct: None,
			candidates: Candidates::Interfaces,
			punch: PunchConfig::for_server(),
			alpns,
			early_data: false,
			listen_backlog: 128,
			peer_book,
			admission,
			gate: GateOpts::default(),
			idle: Duration::from_secs(30),
			pool_idle_close: Duration::from_secs(60),
			legacy_until: crate::LEGACY_UNTIL,
		}
	}
}

/// A mesh node: its endpoints, the protocols it serves ([`Net::listen`])
/// and its connections to peers ([`Net::connect`], [`Net::maintain`]).
///
/// Made once by the embedding daemon ([`Net::bind`]) and cloned to whoever
/// dials or serves (clones share the node). It stores no membership: its
/// [`PeerBook`] says where peers are, its [`Admission`] who may connect.
/// Every connection it hands out names a peer the TLS handshake proved:
/// the key of the certificate the peer presented, directly or through the
/// relay (a client without one is refused).
///
/// The last clone dropped closes the endpoint; [`Net::shutdown`] says
/// goodbye first.
#[derive(Clone)]
pub struct Net(pub(super) Arc<Inner>);

/// A node's state, shared by its clones and tasks.
pub(super) struct Inner {
	/// The node's key.
	pub(super) key:       NodeKey,
	/// Its id.
	id:                   NodeId,
	/// The TLS settings it serves with (no streams before admission; a
	/// client certificate asked for).
	pub(super) tls:       TlsOpts,
	/// [`NetConfig::listen_backlog`].
	pub(super) backlog:   usize,
	/// Where to dial a node.
	pub(super) peer_book: Arc<dyn PeerBook>,
	/// Who may connect.
	admission:            Arc<dyn Admission>,
	/// The direct endpoint, which also dials (and carries relayed paths).
	pub(super) endpoint:  noq::Endpoint,
	/// The link to the relay, when the node has one.
	pub(super) relay:     Option<RelayLink>,
	/// The endpoint's direct paths.
	pub(super) direct:    Direct,
	/// The endpoint's NAT traversal.
	pub(super) punch:     Puncher,
	/// The gate in front of the endpoint.
	gate:                 Arc<Gate>,
	/// The declared protocols and their claims.
	pub(super) claims:    Arc<Mutex<Claims>>,
	/// The dialed connections.
	pub(super) pool:      Mutex<Pool>,
	/// The events and the watched connections.
	pub(super) hub:       Arc<Hub>,
	/// Whether the node shut down (links stop on it).
	pub(super) stopped:   watch::Sender<bool>,
	/// The accept loops and the pool's sweeper.
	tasks:                Mutex<Vec<AbortHandle>>,
}

/// Why an arriving connection was turned away (it is closed): for the
/// log.
#[derive(Clone, Copy, Debug, strum::IntoStaticStr)]
#[strum(serialize_all = "kebab-case")]
pub(super) enum Turned {
	/// A direct client without a certificate: no node.
	NoCertificate,
	/// The limiter blocks the node.
	Blocked,
	/// [`Admission`] refused it.
	Refused,
	/// Nothing serves its protocol now.
	NotServing,
	/// Its protocol's listener has a full backlog.
	Busy,
}

impl Net {
	/// Binds the node as `cfg` says: the endpoint (TLS offering
	/// `cfg.alpns`, asking for client certificates), its link to the relay
	/// `cfg.infra` names, and the gate in front of it. It
	/// serves at once; no protocol is served until [`Net::listen`] claims
	/// it. Runs on the current tokio runtime, which must outlive the node.
	///
	/// # Errors
	/// When the address cannot be bound, the key makes no TLS
	/// configuration, or the relay's URL or certificate is unusable.
	///
	/// # Panics
	/// Outside a tokio runtime (its tasks and socket are the runtime's).
	pub fn bind(cfg: NetConfig) -> io::Result<Self> {
		let tls = TlsOpts {
			alpns:           cfg.alpns.clone(),
			idle:            cfg.idle,
			bidi:            0,
			uni:             0,
			early_data:      cfg.early_data,
			client_auth:     ClientAuth::Optional,
			max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
			congestion:      Congestion::Cubic,
			legacy_until:    cfg.legacy_until,
		};
		let server = server_config(&cfg.key, &tls)?;
		let key = cfg.key;
		let Infra { relay: target, proxy } = cfg.infra;
		let relaying = target.map(|target| Relaying {
			identity: RelayIdentity::of(&key).with_legacy_until(cfg.legacy_until),
			target,
			proxy,
			user_agent: None,
		});
		let punch::Bound { endpoint, link: relay, direct, punch } =
			bind_endpoint(server, cfg.direct, relaying, cfg.candidates, cfg.punch)?;
		let inner = Arc::new(Inner {
			id: key.id(),
			key,
			tls,
			backlog: cfg.listen_backlog,
			peer_book: cfg.peer_book,
			admission: cfg.admission,
			endpoint,
			relay,
			direct,
			punch,
			gate: Gate::new(cfg.gate),
			claims: Arc::new(Mutex::new(Claims::new(cfg.alpns))),
			pool: Mutex::default(),
			hub: Hub::new(),
			stopped: watch::channel(false).0,
			tasks: Mutex::default(),
		});
		inner.start(cfg.pool_idle_close);
		Ok(Self(inner))
	}

	/// The node's id: its hybrid key's.
	pub fn id(&self) -> NodeId {
		self.0.id
	}

	/// The node's legacy Ed25519 id, while it has that key and legacy ids
	/// are accepted ([`NetConfig::legacy_until`]): what peers from before
	/// the hybrid keys know it by.
	pub fn legacy_id(&self) -> Option<NodeId> {
		self
			.0
			.key
			.legacy_id()
			.filter(|_| crate::legacy_accepted(self.0.tls.legacy_until))
	}

	/// The direct endpoint's bound address (a test's or a mesh's way to the
	/// node).
	///
	/// # Errors
	/// When the socket cannot say.
	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		self.0.endpoint.local_addr()
	}

	/// Declares `alpn` after bind, so that it may be
	/// claimed: TLS offers it to connections from now on. Optional: the
	/// protocols declared at bind are what peers rely on.
	///
	/// # Errors
	/// [`ListenError::Closed`] once the node shut down;
	/// [`ListenError::NotDeclared`] when no TLS configuration could be made
	/// with it (logged; it stays undeclared).
	pub fn declare(&self, alpn: &'static [u8]) -> Result<(), ListenError> {
		let inner = &self.0;
		let mut claims = inner.claims.lock();
		if claims.closed {
			return Err(ListenError::Closed);
		}
		if claims.declared(alpn).is_some() {
			return Ok(());
		}
		let mut alpns = claims.declared.clone();
		alpns.push(alpn);
		let opts = inner.opts(alpns);
		let server = match server_config(&inner.key, &opts) {
			Ok(server) => server,
			Err(error) => {
				tracing::error!(error = %error, "cannot declare a protocol");
				return Err(ListenError::NotDeclared);
			},
		};
		inner.endpoint.set_server_config(Some(server));
		claims.declared = opts.alpns;
		Ok(())
	}

	/// A receiver of the node's [`PeerEvent`]s from now on (see there for
	/// delivery).
	pub fn events(&self) -> broadcast::Receiver<PeerEvent> {
		self.0.hub.subscribe()
	}

	/// The node's own ways, to advertise (presence records, join tickets):
	/// for a direct endpoint on every address, its address on each private
	/// network (Tailscale, then Cloudflare Mesh), then every other address
	/// of an interface that is up (no loopback or link-local, IPv6 only on a
	/// dual-stack endpoint), with the bound port; for one on a single
	/// address, that one; then [`Way::Relay`] when it has a relay.
	pub fn local_ways(&self) -> Vec<Way> {
		let mut ways = Vec::new();
		if let Ok(bound) = self.0.endpoint.local_addr() {
			if bound.ip().is_unspecified() {
				for ip in direct::host_addresses() {
					let way = Way::from(SocketAddr::new(ip, bound.port()));
					if (bound.is_ipv6() || ip.is_ipv4()) && !ways.contains(&way) {
						ways.push(way);
					}
				}
			} else {
				ways.push(Way::from(bound));
			}
		}
		if self.0.relay.is_some() {
			ways.push(Way::Relay);
		}
		ways
	}

	/// The node's link to its relay, when it has one: whether it is up,
	/// the address the relay sees, why it last failed (status and
	/// `doctor`).
	pub fn relay(&self) -> Option<&RelayLink> {
		self.0.relay.as_ref()
	}

	/// The node's NAT traversal: how it punches direct paths to peers it
	/// reaches through the relay, and what it learned of its own NAT.
	pub fn punch(&self) -> &Puncher {
		&self.0.punch
	}

	/// `node` is at `addr`: the next dial to it tries `addr` first.
	pub fn add_hint(&self, node: NodeId, addr: SocketAddr) {
		self.0.pool.lock().hint(node, Way::from(addr));
	}

	/// Every live connection the node handed out (dialed, or taken by a
	/// listener), with its peer, protocol and RTT: for status and `doctor`,
	/// and for an event receiver that lagged to resync.
	pub fn connections(&self) -> Vec<ConnInfo> {
		self.0.hub.connections()
	}

	/// Shuts the node down: every claim ends (pending accepts return
	/// `None`, later [`Net::listen`] calls [`ListenError::Closed`]), links
	/// stop, every connection is closed [`close::RESTARTING`] (peers
	/// reconnect once the node is back) and the endpoints close, waiting up
	/// to [`gate::STOP_GRACE`] for the closes to go out. Later dials fail
	/// with [`NetError::Closed`](super::NetError::Closed).
	pub async fn shutdown(&self) {
		let inner = &self.0;
		inner.stopped.send_replace(true);
		{
			let untaken = inner.claims.lock().close_all();
			let pooled = inner.pool.lock().drain();
			for conn in untaken.iter().chain(&pooled) {
				conn.close(close::RESTARTING, b"restarting");
			}
		}
		inner.hub.close_all(close::RESTARTING, b"restarting");
		inner.gate.stop(&inner.endpoint, gate::STOP_GRACE).await;
		let tasks = std::mem::take(&mut *inner.tasks.lock());
		for task in tasks {
			task.abort();
		}
		inner.punch.stop();
		if let Some(relay) = &inner.relay {
			relay.stop();
		}
	}
}

impl Inner {
	/// Starts the accept loop and the pool's sweeper (closing connections
	/// idle for `pool_idle_close`); they end with the node.
	fn start(self: &Arc<Self>, pool_idle_close: Duration) {
		let mut tasks = Vec::new();
		let (gate, endpoint) = (Arc::clone(&self.gate), self.endpoint.clone());
		let arrive = arrivals(Arc::downgrade(self));
		let accepting = tokio::spawn(async move { gate.accept(&endpoint, arrive).await });
		tasks.push(accepting.abort_handle());
		let sweeper = tokio::spawn(pool::sweep(Arc::downgrade(self), pool_idle_close));
		tasks.push(sweeper.abort_handle());
		tasks.push(self.hub.start());
		*self.tasks.lock() = tasks;
	}

	/// The admission of `conn`, past its handshake from `from` (inside the
	/// gate's pre-authentication deadline): the peer's node from its key (a
	/// direct client without a certificate is denied, counted against its
	/// address), the limiter by node, [`Admission`], then the claim of the
	/// protocol. Refusals count against the node; a delivery forgets its
	/// failures; nothing serving the protocol, or a full backlog, counts
	/// neither way.
	fn admit(&self, conn: Conn, from: &PeerAddr) -> Result<(), Turned> {
		let Some(node) = conn.peer_node() else {
			conn.close(close::DENIED, b"denied");
			self.gate.failed(from);
			return Err(Turned::NoCertificate);
		};
		let source = Source::Node(node);
		if self.gate.blocked_source(source) {
			conn.close(close::DENIED, b"denied");
			return Err(Turned::Blocked);
		}
		let negotiated = conn.alpn().unwrap_or_default();
		let peer = accepted(node, conn.peer_alias(self.tls.legacy_until), &conn, from);
		if self.admission.admit(&peer, &negotiated) == Admit::Refuse {
			conn.close(close::DENIED, b"denied");
			self.gate.fail_source(source);
			return Err(Turned::Refused);
		}
		// Admitted: the connection may look for direct paths, and the
		// node advertises its candidates to the peer.
		let conn = self.direct.accepted(&conn);
		conn.advertise_direct();
		let claims = self.claims.lock();
		let Some(alpn) = claims.declared(&negotiated) else {
			conn.close(close::NOT_SERVING, b"not serving");
			return Err(Turned::NotServing);
		};
		claims.deliver(PeerConn { conn, peer: Arc::new(peer), alpn })?;
		drop(claims);
		self.gate.succeed_source(source);
		Ok(())
	}
}

impl Drop for Inner {
	fn drop(&mut self) {
		for task in self.tasks.get_mut().drain(..) {
			task.abort();
		}
		let untaken = self.claims.lock().close_all();
		for conn in untaken {
			conn.close(close::RESTARTING, b"restarting");
		}
		self.endpoint.close(close::RESTARTING.into(), b"restarting");
	}
}

/// What an accept loop does with each arriving connection: takes it
/// through [`arrive`] on a task of its own, while the node lives.
fn arrivals(node: Weak<Inner>) -> impl Fn(Arriving) + Send + 'static {
	move |arriving| match node.upgrade() {
		Some(inner) => {
			tokio::spawn(arrive(inner, arriving));
		},
		None => arriving.refuse(),
	}
}

/// Takes `arriving` through the gate's pre-authentication and the node's
/// admission ([`Inner::admit`]).
async fn arrive(inner: Arc<Inner>, arriving: Arriving) {
	let node = &*inner;
	let admitted = node
		.gate
		.preauth(arriving, move |conn, from| async move { node.admit(conn, &from) })
		.await;
	match admitted {
		Ok(_) => {},
		Err(PreAuthError::Auth(turned)) => {
			tracing::debug!(why = <&str>::from(turned), "node connection turned away");
		},
		Err(PreAuthError::Handshake { peer, error }) => {
			tracing::debug!(peer = %peer, error = %error, "node handshake failed");
		},
		Err(_) => tracing::debug!("node connection refused before admission"),
	}
}

/// Who `conn`, accepted from `from`, is: `node`, reached back over the
/// address it came from (direct, with the private network this host's
/// address it reached is on), or through the relay it came through; its
/// legacy `alias`, when its certificate carries a valid one.
fn accepted(node: NodeId, alias: Option<NodeId>, conn: &Conn, from: &PeerAddr) -> PeerInfo {
	let (way, network) = if from.relayed() {
		(Way::Relay, None)
	} else {
		let network = from
			.local
			.filter(|ip| !ip.is_loopback())
			.and_then(|ip| Interfaces::current().carrying(ip));
		(Way::from(from.remote), network)
	};
	PeerInfo { node, alias, way, path: conn.path(), addr: conn.remote_addr(), network }
}
