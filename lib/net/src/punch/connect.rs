//! The punch engine: binds an endpoint ([`bind`]) and dials peers through
//! NAT ([`Puncher`]).
//!
//! A dial knocks on the peer through the relay with a sealed offer of its
//! candidates; the peer answers with its own. Both ends then race tiers:
//! direct dials and UDP punching at once, port guessing after
//! [`PunchConfig::tier2_delay`], the relay after
//! [`PunchConfig::tier3_delay`] (or as soon as every direct tier failed).
//!
//! A signal on the relay is `[kind][attempt][sealed]`: kind 0 for a knock
//! or probe request, 1 for an answer or acknowledgement, the 16-byte
//! attempt in the clear (routing and dedup)
//! and again, hex, inside the sealed [`WireSignal`], which must match it.

use std::{
	collections::HashMap,
	fmt, io,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
	sync::Arc,
	time::Duration,
};

use parking_lot::{Mutex, RwLock};
use stencil_encoding::hex;
use tokio::{
	sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast::error::RecvError, oneshot, watch},
	task::{AbortHandle, JoinSet},
	time::{Instant, sleep, sleep_until, timeout_at},
};

use super::{
	discover,
	mux::{Mux, SidecarGuard, UdpHandle},
	portmap::{self, LeasePolicy, Mapping, Protocol},
	probe::{self, ProbeInbox, PunchDemux, Target, attempt_tag},
	seal::{self, EphemeralKey, KnockKey, SealError},
	types::{
		HostInfo, Method, MethodOutcome, Nat, Offer, ProbeReport, PunchConfig, PunchError,
		RouterMapping, StunServer, WireSignal,
	},
};
use crate::{
	Conn, NodeId,
	direct::{
		BackgroundGuess, Candidates, Direct, GuessedPath, GuessedSidecar, MAX_CANDIDATES, Permits,
	},
	relay::{
		IncomingSignal, RelayError, RelayLink, Relaying, SignalReject, SignalRejectKind,
		proto::MAX_SIGNAL,
	},
};

/// The signal kind of a client's knock or probe request.
const TO_HOST: u8 = 0;
/// The signal kind of a host's answer or probe acknowledgement.
const TO_CLIENT: u8 = 1;
/// The bytes of an attempt identifier.
const ATTEMPT: usize = 16;
/// The kind and attempt ahead of a sealed signal.
const HEADER: usize = 1 + ATTEMPT;
/// How long STUN servers have to answer.
const STUN_TIMEOUT: Duration = Duration::from_millis(1500);
/// How often the NAT mapping is kept warm and local interfaces are checked.
const KEEPALIVE: Duration = Duration::from_secs(15);
/// Normal interval between two STUN discoveries: five minutes.
const DISCOVER_INTERVAL: Duration = Duration::from_secs(300);
/// Retry delays after consecutive STUN rounds without answers before
/// falling back to [`DISCOVER_INTERVAL`].
const DISCOVER_BACKOFF: [Duration; 6] = [
	Duration::from_secs(1),
	Duration::from_secs(2),
	Duration::from_secs(5),
	Duration::from_secs(15),
	Duration::from_secs(30),
	Duration::from_secs(60),
];
/// Minimum time between two discovery rounds when [`Puncher::refresh`] is
/// called repeatedly.
const REFRESH_FLOOR: Duration = Duration::from_secs(1);
/// How often a router mapping is renewed at most.
const RENEW: Duration = Duration::from_secs(450);
/// How often a router mapping is renewed at least.
const MIN_RENEW: Duration = Duration::from_secs(30);
/// How long noq may send on a punched path before it hears back.
const PERMIT_FOR: Duration = Duration::from_secs(30);
/// How long a port-guess socket keeps carrying a quiet peer.
const SIDECAR_IDLE: Duration = Duration::from_secs(90);
/// How long a client runs port guessing once started, including in the
/// background after a relayed fallback wins.
///
/// Over 64,512 ports at 300 probes/s, 10 s gives >99.99% hit probability
/// with 256 hard-side sockets and ~95% with a phone's 64 sockets while
/// bounding socket and slot occupancy.
const GUESS_LIFETIME: Duration = Duration::from_secs(10);
/// How long a host works on one attempt: covers `tier2_delay`,
/// [`GUESS_LIFETIME`], relay signaling RTT and settle/linger.
const HOST_LIFETIME: Duration = Duration::from_secs(13);
/// How long a client waits for the host's answer.
const SIGNAL_WAIT: Duration = Duration::from_secs(2);
/// When an unanswered knock goes again.
const KNOCK_RETRY: Duration = Duration::from_millis(400);
/// How long a dial waits for the first discovery at most.
const READY_WAIT: Duration = Duration::from_millis(400);
/// How long the easy end of port guessing waits before it dials.
///
/// The hard end hands its winning socket to its endpoint once the exchange
/// has been quiet for 250 ms.
const GUESS_SETTLE: Duration = Duration::from_millis(350);
/// Knocks admitted per minute from one `/24` or `/64`.
const KNOCKS: u32 = 12;
/// Knocks admitted per minute from loopback.
const LOOPBACK_KNOCKS: u32 = 120;
/// The window knocks are counted in.
const KNOCK_WINDOW: Duration = Duration::from_secs(60);
/// How many prefixes the knock counter holds at most.
const MAX_PREFIXES: usize = 4096;

/// Why a dial skipped punching for an end without signaling.
const NO_SIGNALING: &str = "the relay does not carry punch signaling";
/// Why a dial skipped punching for a peer without signaling.
const NO_PEER_SIGNALING: &str = "the peer does not speak punch signaling";
/// Why a dial skipped every direct method.
const NO_CANDIDATES: &str = "no direct candidates";
/// Why a host declined an attempt.
const BUSY: &str = "the peer is busy";
/// Why port guessing does not apply.
const NO_GUESS: &str = "port guessing needs one hard and one easy NAT";

/// An attempt identifier.
type Attempt = [u8; ATTEMPT];

/// Decides which peers a host punches for.
type PeerFilter = Arc<dyn Fn(NodeId) -> bool + Send + Sync>;

/// An endpoint [`bind`] made, with its relay link, direct paths and puncher.
#[derive(Debug)]
pub struct Bound {
	/// The endpoint.
	pub endpoint: noq::Endpoint,
	/// Its link to the relay, when it has one.
	pub link:     Option<RelayLink>,
	/// What every connection it hands out goes through to look for direct
	/// paths ([`Direct::dialed`], [`Direct::accepted`]).
	pub direct:   Direct,
	/// What dials peers through NAT, falling back to the relay.
	pub punch:    Puncher,
}

/// A connection [`Puncher::connect`] made.
#[derive(Debug)]
pub struct Punched {
	/// The connection.
	pub conn:     noq::Connection,
	/// The method that made it.
	pub method:   Method,
	/// When the relay link came up, if it was down when the dial began.
	pub relay_up: Option<std::time::Instant>,
	/// Port guessing still running when the relay won; handed off by
	/// [`Punched::into_conn`] or aborted on drop.
	guess:        Option<BackgroundGuess>,
}

impl Punched {
	/// Wraps the connection in [`Conn`], watching a relayed one through
	/// `direct` and handing off any background port-guessing attempt.
	pub fn into_conn(self, direct: &Direct) -> Conn {
		let conn = Conn::from(self.conn);
		if self.method == Method::Relay {
			direct.dialed_with_guess(&conn, self.guess)
		} else {
			conn
		}
	}
}

/// A noq endpoint on `socket`, with its relay link, direct paths and
/// puncher.
///
/// The socket is bound, not yet registered with tokio; the endpoint takes
/// `config` and serves `server` when given. The relay link starts when
/// `relaying` names one; `candidates` are advertised for direct paths and
/// `punch` sets how NAT traversal runs. An endpoint that serves sends
/// direct datagrams only where its [`Direct`] permits.
///
/// What the node runtime binds, and what an application with its own
/// process model binds (Tern's host and client). Relayed peers' synthetic
/// addresses take the socket's address family.
///
/// # Errors
/// When noq cannot set the socket's options, tokio cannot register it, or
/// the relay's URL or certificate is unusable.
///
/// # Panics
/// Outside a tokio runtime.
pub fn bind(
	socket: std::net::UdpSocket,
	config: noq::EndpointConfig,
	server: Option<noq::ServerConfig>,
	relaying: Option<Relaying>,
	candidates: Candidates,
	mut punch: PunchConfig,
) -> io::Result<Bound> {
	let local = socket.local_addr()?;
	let link = relaying
		.map(|relaying| RelayLink::start(relaying, local.is_ipv6()))
		.transpose()
		.map_err(io::Error::other)?;
	let serving = server.is_some();
	let permits = serving.then(|| Arc::new(Permits::new()));
	let extra = Arc::new(RwLock::new(Vec::new()));
	let (mux, udp) = Mux::new(socket, link.clone(), permits.clone())?;
	let endpoint = noq::Endpoint::new_with_abstract_socket(
		config.clone(),
		server,
		Box::new(mux),
		Arc::new(noq::TokioRuntime),
	)?;
	let direct =
		Direct::new(candidates.clone(), local, link.clone(), permits, Some(Arc::clone(&extra)));
	let host = initial_host(&candidates, &punch);
	let demux = PunchDemux::new(udp.punch_rx());
	let shared = Shared {
		endpoint: endpoint.clone(),
		endpoint_config: config,
		udp,
		demux,
		link: link.clone(),
		candidates,
		serving,
		host: RwLock::new(host),
		ready: watch::channel(false).0,
		refresh: watch::channel(0).0,
		map_wake: Notify::new(),
		stun_servers: RwLock::new(punch.stun_servers.take()),
		runtime: tokio::runtime::Handle::current(),
		extra,
		direct: direct.clone(),
		pending: Mutex::default(),
		active: Mutex::default(),
		knocks: Mutex::default(),
		filter: RwLock::new(None),
		punch_slots: Arc::new(Semaphore::new(punch.max_concurrent_punches)),
		guess_slots: Arc::new(Semaphore::new(punch.max_concurrent_port_guess)),
		config: punch,
	};
	let punch = Puncher::start(shared);
	Ok(Bound { endpoint, link, direct, punch })
}

/// Dials peers through NAT over the relay's signaling, answers their
/// knocks, and keeps this host's addresses discovered and mapped.
///
/// Cheap to clone; its background tasks end with the last clone or at
/// [`Puncher::stop`].
#[derive(Clone)]
pub struct Puncher {
	/// What the handles and tasks share.
	shared: Arc<Shared>,
	/// The background tasks.
	tasks:  Arc<Tasks>,
}

impl fmt::Debug for Puncher {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Puncher")
			.field("local", &self.shared.udp.local_addr())
			.field("serving", &self.shared.serving)
			.field("host", &*self.shared.host.read())
			.finish_non_exhaustive()
	}
}

impl Puncher {
	/// Starts discovery, router mapping (when serving) and the signal
	/// dispatcher, as `shared` calls for.
	fn start(shared: Shared) -> Self {
		let shared = Arc::new(shared);
		let mut tasks = Vec::with_capacity(3);
		if let Some(link) = shared.link.clone() {
			let shared = Arc::clone(&shared);
			tasks.push(tokio::spawn(async move { shared.dispatch(&link).await }).abort_handle());
		}
		let puncher = Self {
			shared,
			tasks: Arc::new(Tasks(Mutex::new(TaskState {
				handles:           tasks,
				stopped:           false,
				discovery_started: false,
				portmap_started:   false,
			}))),
		};
		puncher.start_discovery();
		if puncher.shared.serving {
			puncher.start_portmap();
		}
		puncher
	}

	/// Starts discovery, once, when there are STUN servers to ask; without
	/// any, the interfaces' addresses are all a dial could wait for.
	fn start_discovery(&self) {
		let shared = &self.shared;
		let asks =
			stuns(&shared.candidates, shared.stun_servers.read().as_deref(), shared.udp.local_addr());
		if !asks {
			shared.found_addresses();
			return;
		}
		let mut state = self.tasks.0.lock();
		if state.stopped || state.discovery_started {
			return;
		}
		state.discovery_started = true;
		let discovering = Arc::clone(shared);
		state.handles.push(
			shared
				.runtime
				.spawn(async move { discovering.discover().await })
				.abort_handle(),
		);
	}

	/// Starts the router-mapping loop once when configured and eligible.
	///
	/// Serving endpoints map at bind; client endpoints map on their first
	/// dial so a warmed or unused client does not probe the local gateway.
	fn start_portmap(&self) {
		let local = self.shared.udp.local_addr();
		if !(self.shared.config.portmap
			&& self.shared.candidates == Candidates::Interfaces
			&& !local.ip().to_canonical().is_loopback())
		{
			return;
		}
		let mut state = self.tasks.0.lock();
		if state.stopped || state.portmap_started {
			return;
		}
		state.portmap_started = true;
		let shared = Arc::clone(&self.shared);
		state
			.handles
			.push(tokio::spawn(async move { shared.keep_mapped().await }).abort_handle());
	}

	/// Connects to `peer`: punches a direct path first, over the relay's
	/// signaling, and falls back to the relay.
	///
	/// `timeout` bounds the link coming up, the signaling and the direct
	/// tiers; a relay dial is given as long for the relay's route.
	///
	/// # Errors
	/// [`RelayError::NoRelay`] without a relay link, the link's error when
	/// it does not come up, [`RelayError::NoPeer`] when the peer has no
	/// link; with relay fallback, the relay dial's error; without it,
	/// [`PunchError::Exhausted`] or [`PunchError::Timeout`].
	pub async fn connect(
		&self,
		peer: NodeId,
		config: noq::ClientConfig,
		server_name: &str,
		timeout: Duration,
	) -> Result<Punched, PunchError> {
		let link = self.shared.link.clone().ok_or(RelayError::NoRelay)?;
		self.start_portmap();
		let was_up = link.is_up();
		let deadline = Instant::now() + timeout;
		let v3 = link.wait_up(timeout).await?;
		let dial = Dial {
			shared: Arc::clone(&self.shared),
			link,
			peer,
			config,
			server_name: Arc::from(server_name),
			timeout,
			deadline,
			relay_up: (!was_up).then(std::time::Instant::now),
		};
		if !v3 {
			return dial.fallback(NO_SIGNALING).await;
		}
		dial.knock().await
	}

	/// Tries every method to `peer` on its own, each within `per_method`,
	/// and reports how each went.
	///
	/// # Errors
	/// [`RelayError::NoRelay`] without a relay link, or the link's error
	/// when it does not come up.
	pub async fn probe(
		&self,
		peer: NodeId,
		config: noq::ClientConfig,
		server_name: &str,
		per_method: Duration,
	) -> Result<ProbeReport, PunchError> {
		let shared = &self.shared;
		let link = shared.link.clone().ok_or(RelayError::NoRelay)?;
		self.start_portmap();
		let v3 = link.wait_up(per_method).await?;
		let mut ready = shared.ready.subscribe();
		let _ = tokio::time::timeout(per_method, ready.wait_for(|ready| *ready)).await;
		let ours = shared.offer();
		let mut dial = Dial {
			shared: Arc::clone(shared),
			link,
			peer,
			config,
			server_name: Arc::from(server_name),
			timeout: per_method,
			deadline: Instant::now(),
			relay_up: None,
		};
		let mut report = ProbeReport {
			peer,
			local_nat: ours.nat,
			peer_nat: Nat::Unknown,
			local_public_v4: ours.public_v4(),
			peer_public_v4: None,
			results: Vec::with_capacity(Method::ALL.len()),
		};
		for method in Method::ALL {
			dial.deadline = Instant::now() + per_method;
			let outcome = match method {
				Method::Relay => dial.probe_relay().await,
				_ if !v3 => skipped(NO_SIGNALING),
				_ => dial.probe_method(method, &ours, &mut report).await,
			};
			report.results.push((method, outcome));
		}
		Ok(report)
	}

	/// What this host learned of its addresses and NAT.
	#[must_use]
	pub fn host_info(&self) -> HostInfo {
		self.shared.host.read().clone()
	}

	/// Punches only for peers `filter` allows (all without one); others are
	/// answered busy and fall back to the relay.
	pub fn set_peer_filter(&self, filter: Option<Arc<dyn Fn(NodeId) -> bool + Send + Sync>>) {
		*self.shared.filter.write() = filter;
	}

	/// Asks discovery and router mapping to run again soon (after a wake or
	/// network change), coalescing repeated calls.
	pub fn refresh(&self) {
		self.shared.refresh.send_modify(|n| *n = n.wrapping_add(1));
		self.shared.map_wake.notify_one();
	}

	/// How many port-guess attempts currently hold a concurrency slot.
	#[cfg(any(test, feature = "testing"))]
	pub fn active_port_guesses(&self) -> usize {
		self
			.shared
			.config
			.max_concurrent_port_guess
			.saturating_sub(self.shared.guess_slots.available_permits())
	}

	/// How many port-guess sidecar sockets are currently attached.
	#[cfg(any(test, feature = "testing"))]
	pub fn active_sidecars(&self) -> usize {
		self.shared.udp.sidecar_count()
	}

	/// Asks `servers` for this host's public address from now on: the
	/// built-in ones for `None`, nobody for an empty list, which also
	/// forgets the address they told. Callable from any thread.
	pub fn set_stun_servers(&self, servers: Option<Vec<StunServer>>) {
		{
			let mut current = self.shared.stun_servers.write();
			if *current == servers {
				return;
			}
			*current = servers;
		}
		self.start_discovery();
		self.refresh();
	}

	/// Stops discovery, router mapping and answering knocks.
	pub fn stop(&self) {
		self.tasks.abort();
	}
}

/// Background task handles and lifecycle state for a [`Puncher`].
struct TaskState {
	handles:           Vec<AbortHandle>,
	stopped:           bool,
	discovery_started: bool,
	portmap_started:   bool,
}

/// The background tasks of a [`Puncher`], aborted with its last clone.
struct Tasks(Mutex<TaskState>);

impl Tasks {
	/// Aborts every task.
	fn abort(&self) {
		let mut state = self.0.lock();
		state.stopped = true;
		for task in state.handles.drain(..) {
			task.abort();
		}
	}
}

impl Drop for Tasks {
	fn drop(&mut self) {
		self.abort();
	}
}

/// What a [`Puncher`]'s handles and tasks share.
struct Shared {
	/// The node's endpoint.
	endpoint:        noq::Endpoint,
	/// Its configuration, for the endpoints of port-guess sockets.
	endpoint_config: noq::EndpointConfig,
	/// Its socket's punch side.
	udp:             UdpHandle,
	/// Routes probes to attempts.
	demux:           PunchDemux,
	/// The relay link that carries signals.
	link:            Option<RelayLink>,
	/// What the endpoint advertises.
	candidates:      Candidates,
	/// Whether the endpoint accepts connections (and answers knocks).
	serving:         bool,
	/// What this host learned of its addresses.
	host:            RwLock<HostInfo>,
	/// Whether the first discovery is done.
	ready:           watch::Sender<bool>,
	/// Generation bumped by [`Puncher::refresh`] to wake discovery.
	refresh:         watch::Sender<u64>,
	/// Wakes router mapping on a refresh or gateway/LAN change.
	map_wake:        Notify,
	/// The STUN servers to ask ([`Puncher::set_stun_servers`]); the
	/// configuration's are moved here.
	stun_servers:    RwLock<Option<Vec<StunServer>>>,
	/// Where the engine's tasks run.
	runtime:         tokio::runtime::Handle,
	/// External addresses for [`Direct`]'s candidates.
	extra:           Arc<RwLock<Vec<SocketAddr>>>,
	/// Direct-path coordinator notified when external candidates change.
	direct:          Direct,
	/// Attempts this end awaits an answer for.
	pending:         Mutex<HashMap<Attempt, Arc<Pending>>>,
	/// Attempts this host works on, with the answer it sent.
	active:          Mutex<HashMap<(NodeId, Attempt), Vec<u8>>>,
	/// Knocks counted per source prefix.
	knocks:          Mutex<HashMap<IpAddr, Window>>,
	/// Which peers this host punches for.
	filter:          RwLock<Option<PeerFilter>>,
	/// Slots for attempts this host works on.
	punch_slots:     Arc<Semaphore>,
	/// Slots for port guessing.
	guess_slots:     Arc<Semaphore>,
	/// How traversal runs.
	config:          PunchConfig,
}

/// An attempt awaiting the host's answer.
struct Pending {
	/// The host.
	peer:    NodeId,
	/// The key that opens the answer.
	key:     EphemeralKey,
	/// Where the answer goes.
	replies: flume::Sender<Reply>,
}

/// A host's opened answer.
struct Reply {
	/// The host's address as the relay sees it.
	observed: SocketAddr,
	/// The answer.
	signal:   WireSignal,
}

/// Knocks counted from one prefix.
#[derive(Clone, Copy)]
struct Window {
	/// When counting began.
	since: Instant,
	/// Knocks since then.
	count: u32,
}

/// What came back for a signal.
enum Heard {
	/// The peer's answer.
	Reply(Box<Reply>),
	/// The peer has no link to the relay.
	NoPeer,
	/// The peer's link carries no signals.
	NoSignal,
	/// Nothing in time.
	Silent,
}

/// Forgets an attempt's pending answer when dropped.
struct Forget<'a> {
	/// The pending answers.
	pending: &'a Mutex<HashMap<Attempt, Arc<Pending>>>,
	/// The attempt.
	attempt: Attempt,
}

impl Drop for Forget<'_> {
	fn drop(&mut self) {
		self.pending.lock().remove(&self.attempt);
	}
}

/// One end's role in port guessing.
#[derive(Clone, Copy, Debug)]
enum Guess {
	/// Behind the hard NAT: many sockets ping the easy end's mapping.
	Hard {
		/// The easy end's mapping.
		target: SocketAddr,
	},
	/// Behind the easy NAT: probes random ports of the hard end's address.
	Easy {
		/// The hard end's public address.
		target: Ipv4Addr,
	},
}

/// Port guessing, ready to run.
struct Guessing {
	/// This end's role.
	role:  Guess,
	/// The probes' tag.
	tag:   Vec<u8>,
	/// The probes for the easy end.
	inbox: ProbeInbox,
	/// The slot it holds.
	_slot: OwnedSemaphorePermit,
}

/// What backs a peer's claimed addresses, along with the IP the relay saw
/// its WebSocket come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vouch {
	/// Host side before login: only the relay's observation backs claims.
	Relay(IpAddr),
	/// Client side: the host's pinned key sealed the answer, so public
	/// offered addresses are trusted even when the relay saw another family.
	Key(IpAddr),
}

impl Vouch {
	/// The IP the relay saw the peer's WebSocket come from.
	const fn observed(self) -> IpAddr {
		match self {
			Self::Relay(ip) | Self::Key(ip) => ip,
		}
	}
}

/// How strongly a peer's claimed address is backed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
	/// Backed by the relay's observation or the peer's pinned key.
	Vouched,
	/// Claimed in another address family than the relay observed: cannot be
	/// checked, so only a small probe budget is allowed.
	Unvouched,
	/// Contradicted by the relay's observation or not a routable address.
	Refused,
}

/// UDP punching toward a peer, ready to run.
struct Punching {
	/// Where to send probes.
	targets: Vec<Target>,
	/// The probes that come back.
	inbox:   ProbeInbox,
}

/// What a host does for an attempt after answering it.
#[derive(Default)]
struct Run {
	/// Punching toward the client.
	punching: Option<Punching>,
	/// Port guessing with the client.
	guessing: Option<Guessing>,
}

/// The direct ways a client tries after the host's answer.
struct Plan {
	/// Addresses that take a QUIC dial at once.
	inbound: Vec<(SocketAddr, Method)>,
	/// Addresses that take UDP punching first.
	punch:   Vec<(SocketAddr, Method)>,
	/// Port guessing, when the NATs call for it.
	guess:   Option<Guess>,
}

/// A connection one tier made.
struct Won {
	/// The connection.
	conn:   noq::Connection,
	/// The method.
	method: Method,
	/// The local end of its path.
	local:  SocketAddr,
	/// The peer's end of its path.
	peer:   SocketAddr,
}

/// The path proved by port-guess probing before QUIC uses it.
enum ProbedGuess {
	/// Hard end: the winning socket and the easy peer's address.
	Hard { socket: tokio::net::UdpSocket, peer: SocketAddr },
	/// Easy end: the hard peer's winning address.
	Easy { peer: SocketAddr },
}

/// Runs the port-guessing probe exchange for `role` until `deadline`.
async fn probe_role(
	udp: &UdpHandle,
	sockets: u16,
	role: Guess,
	tag: &[u8],
	inbox: &ProbeInbox,
	deadline: Instant,
) -> Result<ProbedGuess, String> {
	match role {
		Guess::Hard { target } => {
			let (socket, peer) = probe::port_guess_hard(target, tag, sockets, deadline)
				.await
				.map_err(|error| error.to_string())?;
			Ok(ProbedGuess::Hard { socket, peer })
		},
		Guess::Easy { target } => {
			let peer = probe::port_guess_easy_shared(udp, inbox, target, None, deadline)
				.await
				.map_err(|error| error.to_string())?;
			Ok(ProbedGuess::Easy { peer })
		},
	}
}

/// Awaits `bg_guess` when present; cancel-safe across `select!`.
async fn next_bg_guess(guess: &mut Option<BackgroundGuess>) -> Result<GuessedPath, String> {
	match guess.as_mut() {
		Some(guess) => guess.next().await,
		None => std::future::pending().await,
	}
}

/// Why one tier did not connect.
enum Lost {
	/// A direct method failed.
	Direct(Method, String),
	/// The relay dial failed.
	Relay(PunchError),
}

impl Shared {
	/// Discovers this host's addresses now and every five minutes (or
	/// sooner on failure, interface change, or [`Puncher::refresh`]),
	/// keeping the NAT mapping warm in between.
	async fn discover(&self) {
		let mut refresh = self.refresh.subscribe();
		let mut servers: Vec<SocketAddr> = Vec::new();
		let mut asked: Option<Vec<StunServer>> = None;
		let mut failures: usize = 0;
		loop {
			let _ = *refresh.borrow_and_update();
			let custom = self.stun_servers.read().clone();
			let off = custom.as_ref().is_some_and(Vec::is_empty);
			if custom != asked {
				// No more keepalives to servers that are not wanted.
				servers.clear();
				failures = 0;
				asked = custom;
			}
			let local_before = discover::local_host_info();
			let same = same_network(&self.host.read(), &local_before);
			if off || !same {
				let (cleared, _) = merge_discovery(
					&HostInfo::default(),
					local_before.clone(),
					&[],
					self.config.force_nat,
				);
				self.set_host(cleared);
				failures = 0;
				servers.clear();
			}

			let mut sightings =
				discover::reflect_default(&self.udp, asked.as_deref(), STUN_TIMEOUT).await;
			let local = discover::local_host_info();
			// The network changed under the round: its answers may name an
			// address of the old one, so it counts as unanswered. So does one
			// whose servers are no longer the ones to ask.
			if !same_network(&local_before, &local) || *self.stun_servers.read() != asked {
				sightings.clear();
			}
			let last_local = LocalInterfaces::of(&local);
			let previous = self.host.read().clone();
			let network_changed = !same_network(&previous, &local);
			let (info, answered) =
				merge_discovery(&previous, local, &sightings, self.config.force_nat);
			self.set_host(info);
			self.found_addresses();

			if answered {
				failures = 0;
				servers = sightings.into_iter().map(|(server, _)| server).collect();
			} else if off {
				failures = 0;
			} else if network_changed {
				failures = 1;
				servers.clear();
			} else {
				failures = failures.saturating_add(1);
			}

			let now = Instant::now();
			let earliest = now + REFRESH_FLOOR;
			let next_round = now + discover_delay(failures);
			let mut next_keepalive = now + KEEPALIVE;
			loop {
				let step = next_round.min(next_keepalive);
				tokio::select! {
					() = sleep_until(step) => {
						if step >= next_round {
							break;
						}
						let current = discover::local_host_info();
						if LocalInterfaces::of(&current) != last_local {
							failures = 0;
							break;
						}
						discover::send_keepalive(&self.udp, &servers).await;
						next_keepalive = Instant::now() + KEEPALIVE;
					},
					changed = refresh.changed() => {
						if changed.is_err() {
							return;
						}
						failures = 0;
						if Instant::now() < earliest {
							sleep_until(earliest).await;
						}
						break;
					},
				}
			}
		}
	}

	/// Tells dials the first discovery is done; it stays so.
	fn found_addresses(&self) {
		self
			.ready
			.send_if_modified(|ready| !std::mem::replace(ready, true));
	}

	/// Keeps a router mapping for the socket, renewing it and mapping
	/// afresh when renewal fails or the gateway or LAN address changes.
	async fn keep_mapped(&self) {
		let mut mapping: Option<Mapping> = None;
		let mut mapped_router = (None, None);
		loop {
			let router = router_of(&discover::local_host_info());
			let renewed = if let Some(active) = mapping.as_mut()
				&& router == mapped_router
			{
				active.renew().await.is_ok()
			} else {
				false
			};
			if !renewed {
				// Deleted before mapping again on the same router, so its
				// cleanup cannot remove the new mapping; on a different
				// router drop it for best-effort cleanup without blocking
				// on the old gateway.
				if let Some(stale) = mapping.take() {
					if router == mapped_router {
						let _ = stale.delete().await;
					} else {
						self.set_mapped(None);
					}
				}
				mapped_router = router;
				if let (Some(gateway), Some(lan)) = router {
					let port = self.udp.local_addr().port();
					let policy = if self.serving {
						LeasePolicy::AllowPermanent
					} else {
						LeasePolicy::FiniteOnly
					};
					mapping = portmap::map_any(gateway, lan, port, policy).await.ok();
				}
			}
			self.set_mapped(mapping.as_ref());
			let renew_at = Instant::now()
				+ mapping
					.as_ref()
					.map_or(RENEW, |mapping| renew_after(mapping.lifetime));
			loop {
				tokio::select! {
					() = sleep_until(renew_at) => break,
					() = self.map_wake.notified() => {
						if router_of(&discover::local_host_info()) != mapped_router {
							break;
						}
					},
				}
			}
		}
	}

	/// Takes a fresh discovery, keeping the router mapping while the
	/// gateway and LAN address are unchanged.
	fn set_host(&self, mut info: HostInfo) {
		let (changed, router_changed) = {
			let mut host = self.host.write();
			let router_changed = router_of(&host) != router_of(&info);
			info.mapped = if router_changed { None } else { host.mapped };
			let old_local = (host.lan, host.local_v4, host.ipv6);
			let new_local = (info.lan, info.local_v4, info.ipv6);
			*host = info;
			let next_extra = external(&host);
			let mut extra = self.extra.write();
			let extra_changed = *extra != next_extra;
			*extra = next_extra;
			(extra_changed || new_local != old_local, router_changed)
		};
		if router_changed {
			self.map_wake.notify_one();
		}
		if changed {
			self.direct.notify_candidates_changed();
		}
	}

	/// Takes the router mapping now held, if any.
	fn set_mapped(&self, mapping: Option<&Mapping>) {
		self.set_router_mapping(mapping.map(|mapping| RouterMapping {
			protocol:    mapping.protocol,
			external:    mapping.external,
			private_wan: RouterMapping::is_private_wan(*mapping.external.ip()),
		}));
	}

	/// Replaces the cached router mapping and notifies [`Direct`] when
	/// external candidates change.
	fn set_router_mapping(&self, mapped: Option<RouterMapping>) {
		let changed = {
			let mut host = self.host.write();
			host.mapped = mapped;
			let next_extra = external(&host);
			let mut extra = self.extra.write();
			let extra_changed = *extra != next_extra;
			*extra = next_extra;
			extra_changed
		};
		if changed {
			self.direct.notify_candidates_changed();
		}
	}

	/// This end's offer now.
	fn offer(&self) -> Offer {
		let host = self.host.read().clone();
		let local = self.udp.local_addr();
		let port = local.port();
		let mut offer = Offer { nat: host.nat, local_port: port, ..Offer::default() };
		match &self.candidates {
			Candidates::None => {},
			Candidates::Fixed(fixed) => {
				offer.fixed = fixed.iter().take(MAX_CANDIDATES).copied().collect();
			},
			Candidates::Interfaces => {
				let ip = local.ip().to_canonical();
				if ip.is_unspecified() {
					offer
						.lan
						.extend(host.lan.map(|lan| SocketAddr::from((lan, port))));
					if local.is_ipv6() {
						offer
							.ipv6
							.extend(host.ipv6.map(|ipv6| SocketAddr::from((ipv6, port))));
					}
				} else if !ip.is_loopback() {
					let at = SocketAddr::new(ip, port);
					match ip {
						IpAddr::V6(ipv6) if is_global_v6(ipv6) => offer.ipv6.push(at),
						// A public address is the reflexive one.
						IpAddr::V4(ipv4) if is_public_v4(ipv4) => {},
						_ => offer.lan.push(at),
					}
				}
				let reaches_v4 = match local {
					SocketAddr::V4(_) => true,
					SocketAddr::V6(v6) => v6.ip().is_unspecified() || v6.ip().to_ipv4_mapped().is_some(),
				};
				if reaches_v4 {
					offer.reflexive = host.reflexive_v4;
					offer.mapped = host.mapped;
				}
				offer.port_guess = self.config.port_guess_sockets > 0;
			},
		}
		offer
	}

	/// Whether a knock from `ip` is within its prefix's rate.
	fn admit(&self, ip: IpAddr) -> bool {
		let (prefix, limit) = match ip {
			ip if ip.is_loopback() => (ip, LOOPBACK_KNOCKS),
			IpAddr::V4(ip) => (IpAddr::V4(Ipv4Addr::from_bits(ip.to_bits() & !0xff)), KNOCKS),
			IpAddr::V6(ip) => {
				let mask = !u128::from(u64::MAX);
				(IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() & mask)), KNOCKS)
			},
		};
		let now = Instant::now();
		let mut knocks = self.knocks.lock();
		if knocks.len() >= MAX_PREFIXES && !knocks.contains_key(&prefix) {
			knocks.retain(|_, window| now.duration_since(window.since) < KNOCK_WINDOW);
			if knocks.len() >= MAX_PREFIXES {
				return false;
			}
		}
		let window = knocks
			.entry(prefix)
			.or_insert(Window { since: now, count: 0 });
		if now.duration_since(window.since) >= KNOCK_WINDOW {
			*window = Window { since: now, count: 0 };
		}
		if window.count >= limit {
			return false;
		}
		window.count += 1;
		true
	}

	/// Port guessing as `role`, when a slot is free.
	fn guessing(&self, role: Guess, tag: &str) -> Option<Guessing> {
		let slot = Arc::clone(&self.guess_slots).try_acquire_owned().ok()?;
		let tag = attempt_tag(tag, Method::PortGuess);
		let inbox = self.demux.register(tag.clone());
		Some(Guessing { role, tag, inbox, _slot: slot })
	}

	/// Sends `signal` to `peer` sealed as attempt `attempt` (again after
	/// [`KNOCK_RETRY`] when unanswered) and waits until `until` for what
	/// comes back.
	///
	/// Sealed from this node's id of `peer`'s kind, as the relay names it
	/// to `peer`: to an Ed25519 peer with its legacy key (v1), to a hybrid
	/// one with the X448 key of the hybrid key the relay says it proved
	/// (v2). Without an id of that kind the relay could not name this node
	/// to `peer`: as though `peer` had no link.
	async fn request(
		&self,
		link: &RelayLink,
		peer: NodeId,
		attempt: &Attempt,
		signal: &WireSignal,
		until: Instant,
	) -> Result<Heard, PunchError> {
		let plaintext = signal.encode().map_err(|_| SealError::TooLong)?;
		let Some(ours) = link.identity().id_of(peer.kind()) else {
			return Ok(Heard::NoPeer);
		};
		let host_x448 = match peer {
			NodeId::Ed25519(_) => None,
			NodeId::Hybrid(_) => {
				match link
					.peer_key(peer, until.saturating_duration_since(Instant::now()))
					.await
				{
					Ok(key) => Some(*key.x448()),
					Err(RelayError::NoPeer(_)) => return Ok(Heard::NoPeer),
					Err(RelayError::Timeout(_)) => return Ok(Heard::Silent),
					Err(error) => return Err(error.into()),
				}
			},
		};
		let (sealed, key) = seal::seal_knock(&peer, host_x448.as_ref(), &ours, &plaintext)?;
		let envelope = envelope(TO_HOST, attempt, &sealed).ok_or(SealError::TooLong)?;
		let (replies_tx, replies) = flume::bounded(1);
		let pending = Arc::new(Pending { peer, key, replies: replies_tx });
		self.pending.lock().insert(*attempt, pending);
		let forget = Forget { pending: &self.pending, attempt: *attempt };
		let mut rejects = link.signal_rejects();
		link.send_signal(peer, &envelope);
		let mut resend = Some(Instant::now() + KNOCK_RETRY);
		let heard = loop {
			tokio::select! {
				reply = replies.recv_async() => break reply.map_or(Heard::Silent, |reply| Heard::Reply(Box::new(reply))),
				rejected = rejects.recv() => match rejected {
					Ok(SignalReject { peer: to, kind }) if to == peer => break match kind {
						SignalRejectKind::NoPeer => Heard::NoPeer,
						SignalRejectKind::NoSignal => Heard::NoSignal,
					},
					Ok(_) | Err(RecvError::Lagged(_)) => {},
					Err(RecvError::Closed) => break Heard::Silent,
				},
				() = sleep_until(resend.unwrap_or(until)), if resend.is_some() => {
					resend = None;
					link.send_signal(peer, &envelope);
				},
				() = sleep_until(until) => break Heard::Silent,
			}
		};
		drop(forget);
		Ok(heard)
	}

	/// Reads the link's signals: answers to this end's attempts and, when
	/// serving, peers' knocks and probe requests.
	async fn dispatch(self: &Arc<Self>, link: &RelayLink) {
		let signals = link.incoming_signals();
		let mut tasks = JoinSet::new();
		loop {
			tokio::select! {
				signal = signals.recv_async() => {
					let Ok(signal) = signal else { break };
					let Some((kind, attempt, sealed)) = parse_envelope(&signal.payload) else {
						continue;
					};
					match kind {
						TO_CLIENT => self.on_answer(link, &signal, attempt, sealed),
						TO_HOST if self.serving => {
							self.on_request(link, &signal, attempt, sealed, &mut tasks);
						},
						_ => {},
					}
				},
				Some(_) = tasks.join_next() => {},
			}
		}
	}

	/// Hands a host's answer to the attempt awaiting it.
	fn on_answer(&self, link: &RelayLink, signal: &IncomingSignal, attempt: Attempt, sealed: &[u8]) {
		let Some(pending) = self.pending.lock().get(&attempt).cloned() else {
			return;
		};
		if pending.peer != signal.from {
			return;
		}
		let Some(our_id) = link.identity().id_of(signal.from.kind()) else {
			return;
		};
		let Ok(plaintext) = seal::open_answer(&pending.key, &signal.from, &our_id, sealed) else {
			return;
		};
		let Ok(reply) = WireSignal::decode(&plaintext) else {
			return;
		};
		let named = match &reply {
			WireSignal::Answer { attempt, .. } | WireSignal::ProbeAck { attempt, .. } => attempt,
			WireSignal::Knock { .. } | WireSignal::ProbeReq { .. } => return,
		};
		if *named != hex::encode(&attempt) {
			return;
		}
		let _ = pending
			.replies
			.try_send(Reply { observed: signal.observed, signal: reply });
	}

	/// Answers a client's knock or probe request, and starts this host's
	/// part of it.
	///
	/// Rate-limited knocks are dropped before they are opened; refused or
	/// busy ones are answered busy.
	fn on_request(
		self: &Arc<Self>,
		link: &RelayLink,
		signal: &IncomingSignal,
		attempt: Attempt,
		sealed: &[u8],
		tasks: &mut JoinSet<()>,
	) {
		let client = signal.from;
		let observed = signal.observed.ip().to_canonical();
		if !self.admit(observed) {
			return;
		}
		// A knock sent again: the answer may have been lost.
		if let Some(envelope) = self.active.lock().get(&(client, attempt)) {
			link.send_signal(client, envelope);
			return;
		}
		let Ok((plaintext, key)) = seal::open_knock(link.identity(), &client, sealed) else {
			return;
		};
		let tag = hex::encode(&attempt);
		let (method, offer) = match WireSignal::decode(&plaintext) {
			Ok(WireSignal::Knock { attempt: named, offer }) if named == tag => (None, offer),
			Ok(WireSignal::ProbeReq { attempt: named, method, offer }) if named == tag => {
				(Some(method), offer)
			},
			_ => return,
		};
		let filter = self.filter.read().clone();
		let slot = filter
			.is_none_or(|allowed| allowed(client))
			.then(|| Arc::clone(&self.punch_slots).try_acquire_owned().ok())
			.flatten();
		let host = self.offer();
		let Some(slot) = slot else {
			let busy = match method {
				None => WireSignal::Answer { attempt: tag, offer: Offer::default(), busy: true },
				Some(method) => {
					let skip = Some(String::from(BUSY));
					WireSignal::ProbeAck { attempt: tag, method, offer: host, skip }
				},
			};
			answer(link, client, &key, &attempt, &busy);
			return;
		};
		let (run, guess_after) = match method {
			None => (Ok(self.knock_run(&host, &offer, observed, &tag)), self.config.tier2_delay),
			Some(method) => (self.probe_run(method, &host, &offer, observed, &tag), Duration::ZERO),
		};
		let reply = match method {
			None => WireSignal::Answer { attempt: tag, offer: host, busy: false },
			Some(method) => {
				let skip = run.as_ref().err().map(|reason| String::from(*reason));
				WireSignal::ProbeAck { attempt: tag, method, offer: host, skip }
			},
		};
		let Some(envelope) = answer(link, client, &key, &attempt, &reply) else {
			return;
		};
		let Ok(run) = run else { return };
		if run.punching.is_none() && run.guessing.is_none() {
			return;
		}
		if let Some(punching) = &run.punching {
			for &target in &punching.targets {
				if target.is_vouched() {
					self.udp.permit(target.addr(), PERMIT_FOR);
				}
			}
		}
		self.active.lock().insert((client, attempt), envelope);
		let shared = Arc::clone(self);
		tasks.spawn(async move {
			let deadline = Instant::now() + HOST_LIFETIME;
			let _ = timeout_at(deadline, shared.respond(run, deadline, guess_after)).await;
			shared.active.lock().remove(&(client, attempt));
			drop(slot);
		});
	}

	/// This host's part in a knock: punching toward the client's validated
	/// candidates and port guessing when the NATs call for it.
	fn knock_run(&self, host: &Offer, client: &Offer, observed: IpAddr, tag: &str) -> Run {
		let vouch = Vouch::Relay(observed);
		let targets = knock_targets(host, client, vouch);
		// A client offering nothing may still reach this host's own
		// candidates; answer its peer-reflexive probes even with no targets.
		let direct = !host.fixed.is_empty()
			|| !host.lan.is_empty()
			|| !host.ipv6.is_empty()
			|| host.reflexive.is_some()
			|| host.mapped.is_some();
		let punching = (!targets.is_empty() || direct).then(|| Punching {
			targets,
			inbox: self.demux.register(attempt_tag(tag, Method::UdpPunch)),
		});
		let guessing = port_guess(host, client, vouch).and_then(|role| self.guessing(role, tag));
		Run { punching, guessing }
	}

	/// This host's part in probing `method`, or why it is skipped.
	fn probe_run(
		&self,
		method: Method,
		host: &Offer,
		client: &Offer,
		observed: IpAddr,
		tag: &str,
	) -> Result<Run, &'static str> {
		let vouch = Vouch::Relay(observed);
		match method {
			Method::Upnp | Method::NatPmp | Method::Pcp => host
				.mapped
				.is_some_and(|mapped| !mapped.private_wan && mapped_by(mapped.protocol) == method)
				.then(Run::default)
				.ok_or("no router mapping of this kind"),
			Method::PortGuess => {
				let role = port_guess(host, client, vouch).ok_or(NO_GUESS)?;
				let guessing = self.guessing(role, tag).ok_or(BUSY)?;
				Ok(Run { punching: None, guessing: Some(guessing) })
			},
			Method::QuicPunch if host.reflexive.is_none() => Err("no public address"),
			Method::Lan
			| Method::Hairpin
			| Method::Ipv6
			| Method::UdpPunch
			| Method::QuicPunch
			| Method::Relay => {
				let targets = match reach(method, host, client, vouch) {
					Ok(targets) => targets,
					Err(_)
						if matches!(method, Method::Lan | Method::Ipv6 | Method::UdpPunch)
							&& host.fixed.iter().any(|&addr| fixed_method(addr) == method) =>
					{
						Vec::new()
					},
					Err(reason) => return Err(reason),
				};
				let inbox = self.demux.register(attempt_tag(tag, method));
				Ok(Run { punching: Some(Punching { targets, inbox }), guessing: None })
			},
		}
	}

	/// Runs this host's part of an attempt until `deadline`: port guessing
	/// starts after `guess_after` unless punching already made a path, and
	/// whichever finishes a path stops the other and releases its slot.
	async fn respond(&self, run: Run, deadline: Instant, guess_after: Duration) {
		let Run { punching, guessing } = run;
		let (done_tx, mut punch_done) = watch::channel(false);
		let mut guess_done = done_tx.subscribe();
		let punch = async {
			if let Some(Punching { targets, inbox }) = punching {
				tokio::select! {
					res = probe::punch_shared(&self.udp, inbox, targets, deadline) => {
						if let Ok(peer) = res {
							self.udp.permit(peer, PERMIT_FOR);
							done_tx.send_replace(true);
						}
					},
					_ = punch_done.wait_for(|done| *done) => {},
				}
			}
		};
		let guess = async {
			if let Some(guessing) = guessing {
				tokio::select! {
					ok = self.guess_as_host(&guessing, deadline, guess_after) => {
						if ok {
							done_tx.send_replace(true);
						}
					},
					_ = guess_done.wait_for(|done| *done) => {},
				}
			}
		};
		tokio::join!(punch, guess);
	}

	/// This host's side of port guessing, after `after`: the winning hard
	/// socket carries the client from then on, a guessed easy path is
	/// permitted. Returns whether a path was proved.
	async fn guess_as_host(&self, guessing: &Guessing, deadline: Instant, after: Duration) -> bool {
		sleep(after).await;
		match guessing.role {
			Guess::Hard { target } => {
				let sockets = self.config.port_guess_sockets;
				if let Ok((socket, peer)) =
					probe::port_guess_hard(target, &guessing.tag, sockets, deadline).await
				{
					self.udp.attach_sidecar(socket, peer, SIDECAR_IDLE);
					return true;
				}
			},
			Guess::Easy { target } => {
				if let Ok(peer) =
					probe::port_guess_easy_shared(&self.udp, &guessing.inbox, target, None, deadline)
						.await
				{
					self.udp.permit(peer, PERMIT_FOR);
					return true;
				}
			},
		}
		false
	}
}

/// One dial to a peer, cheap to clone into its tiers.
#[derive(Clone)]
struct Dial {
	/// The puncher's state.
	shared:      Arc<Shared>,
	/// The relay link.
	link:        RelayLink,
	/// The peer.
	peer:        NodeId,
	/// The TLS client configuration.
	config:      noq::ClientConfig,
	/// The TLS server name.
	server_name: Arc<str>,
	/// How long the dial may take.
	timeout:     Duration,
	/// When the direct tiers give up.
	deadline:    Instant,
	/// When the relay link came up, if the dial waited for it.
	relay_up:    Option<std::time::Instant>,
}

impl Dial {
	/// Knocks on the peer and races the tiers its answer allows.
	async fn knock(&self) -> Result<Punched, PunchError> {
		let shared = &self.shared;
		let remaining = self.deadline.saturating_duration_since(Instant::now());
		let mut ready = shared.ready.subscribe();
		let _ =
			tokio::time::timeout(READY_WAIT.min(remaining / 4), ready.wait_for(|ready| *ready)).await;
		let attempt = new_attempt()?;
		let tag = hex::encode(&attempt);
		let ours = shared.offer();
		// Registered before the knock goes, so the host's first probes land.
		let punch_inbox = shared.demux.register(attempt_tag(&tag, Method::UdpPunch));
		let guess_tag = attempt_tag(&tag, Method::PortGuess);
		let guess_inbox = shared.demux.register(guess_tag.clone());
		let knock = WireSignal::Knock { attempt: tag, offer: ours.clone() };
		let until = (Instant::now() + SIGNAL_WAIT).min(self.deadline);
		let reply = match shared
			.request(&self.link, self.peer, &attempt, &knock, until)
			.await?
		{
			Heard::Reply(reply) => reply,
			Heard::NoPeer => return Err(RelayError::NoPeer(self.peer).into()),
			Heard::NoSignal => return self.fallback(NO_PEER_SIGNALING).await,
			Heard::Silent => return self.unanswered().await,
		};
		let WireSignal::Answer { offer: theirs, busy, .. } = reply.signal else {
			return self.unanswered().await;
		};
		if busy {
			return self.fallback(BUSY).await;
		}
		let plan = plan(&ours, &theirs, Vouch::Key(reply.observed.ip().to_canonical()));
		let guessing = plan.guess.and_then(|role| {
			let slot = Arc::clone(&shared.guess_slots).try_acquire_owned().ok()?;
			Some(Guessing { role, tag: guess_tag, inbox: guess_inbox, _slot: slot })
		});
		let listen_mapped = ours.mapped.is_some_and(|mapped| {
			!mapped.private_wan && !RouterMapping::is_private_wan(*mapped.external.ip())
		});
		if plan.inbound.is_empty() && plan.punch.is_empty() && !listen_mapped && guessing.is_none() {
			return self.fallback(NO_CANDIDATES).await;
		}
		self.race(plan, punch_inbox, listen_mapped, guessing).await
	}

	/// Races the tiers; the first connection wins and the rest are
	/// cancelled, except an in-flight port guess when the relay wins first,
	/// which keeps running in the background until [`GUESS_LIFETIME`] and
	/// moves the live relayed connection via [`Direct`].
	///
	/// Direct dials and punching start at once, port guessing after
	/// [`PunchConfig::tier2_delay`], the relay after
	/// [`PunchConfig::tier3_delay`] or once every direct tier failed.
	async fn race(
		&self,
		plan: Plan,
		punch_inbox: ProbeInbox,
		listen_mapped: bool,
		guessing: Option<Guessing>,
	) -> Result<Punched, PunchError> {
		let mut race = JoinSet::new();
		let mut direct = 0_usize;
		for (addr, method) in plan.inbound {
			let dial = self.clone();
			race.spawn(async move { dial.direct(addr, method).await });
			direct += 1;
		}
		if !plan.punch.is_empty() || listen_mapped {
			let (dial, targets) = (self.clone(), plan.punch);
			race.spawn(async move { dial.punch(&targets, punch_inbox).await });
			direct += 1;
		}
		let mut bg_guess = guessing.map(|guessing| {
			let after = self.shared.config.tier2_delay;
			let guess_deadline = if self.shared.config.allow_relay_fallback {
				Instant::now() + after + GUESS_LIFETIME
			} else {
				self.deadline
			};
			let udp = self.shared.udp.clone();
			let sockets = self.shared.config.port_guess_sockets;
			let (tx, rx) = oneshot::channel();
			let task = tokio::spawn(async move {
				if !after.is_zero() {
					sleep(after).await;
				}
				let probed = probe_role(
					&udp,
					sockets,
					guessing.role,
					&guessing.tag,
					&guessing.inbox,
					guess_deadline,
				)
				.await;
				// Release the guess slot and inbox before any settle wait.
				drop(guessing);
				let result = match probed {
					Ok(ProbedGuess::Easy { peer }) => {
						sleep(GUESS_SETTLE).await;
						Ok(GuessedPath { peer, sidecar: None })
					},
					Ok(ProbedGuess::Hard { socket, peer }) => Ok(GuessedPath {
						peer,
						sidecar: Some(GuessedSidecar::Socket { udp, socket, idle: SIDECAR_IDLE }),
					}),
					Err(reason) => Err(reason),
				};
				let _ = tx.send(result);
			});
			direct += 1;
			BackgroundGuess::running(rx, task.abort_handle())
		});
		let mut guessed_ready: Option<(SocketAddr, Option<SidecarGuard>)> = None;
		let tier3 = Instant::now() + self.shared.config.tier3_delay;
		let mut relaying = !self.shared.config.allow_relay_fallback;
		let mut reasons = Vec::new();
		let mut refused = None;
		loop {
			if !relaying && direct == 0 {
				relaying = true;
				self.spawn_relay(&mut race);
			}
			if race.is_empty() && bg_guess.is_none() {
				break;
			}
			tokio::select! {
				() = sleep_until(tier3), if !relaying => {
					relaying = true;
					self.spawn_relay(&mut race);
				},
				() = sleep_until(self.deadline), if bg_guess.is_some() && refused.is_some() => {
					bg_guess = None;
					direct -= 1;
					reasons.push((Method::PortGuess, String::from("timed out")));
				},
				found = next_bg_guess(&mut bg_guess), if bg_guess.is_some() => {
					bg_guess = None;
					match found {
						Ok(found) => {
							let peer = found.peer;
							let guard = found.attach_guarded();
							guessed_ready = Some((peer, guard));
							let dial = self.clone();
							race.spawn(async move { dial.direct(peer, Method::PortGuess).await });
						},
						Err(reason) => {
							direct -= 1;
							reasons.push((Method::PortGuess, reason));
						},
					}
				},
				Some(joined) = race.join_next(), if !race.is_empty() => match joined {
					Ok(Ok(won)) => {
						let guess = if won.method == Method::Relay {
							if let Some(bg) = bg_guess.take() {
								Some(bg)
							} else {
								guessed_ready.take().map(|(peer, guard)| {
									BackgroundGuess::ready(GuessedPath {
										peer,
										sidecar: guard.map(GuessedSidecar::Attached),
									})
								})
							}
						} else {
							if won.method == Method::PortGuess
								&& let Some((_, Some(guard))) = guessed_ready.take()
							{
								guard.tie_to(&won.conn);
							}
							None
						};
						return Ok(self.punched_with(won, guess));
					},
					Ok(Err(Lost::Direct(method, reason))) => {
						if method == Method::PortGuess {
							guessed_ready = None;
						}
						direct -= 1;
						reasons.push((method, reason));
					},
					Ok(Err(Lost::Relay(error))) => refused = Some(error),
					Err(error) => std::panic::resume_unwind(error.into_panic()),
				},
			}
		}
		Err(refused.unwrap_or(PunchError::Exhausted(reasons)))
	}

	/// Adds the relay dial to `race`.
	fn spawn_relay(&self, race: &mut JoinSet<Result<Won, Lost>>) {
		let dial = self.clone();
		race.spawn(async move { dial.relayed().await.map_err(Lost::Relay) });
	}

	/// The relay dial, or [`PunchError::Exhausted`] for `reason` without
	/// relay fallback.
	async fn fallback(&self, reason: &str) -> Result<Punched, PunchError> {
		if !self.shared.config.allow_relay_fallback {
			return Err(PunchError::Exhausted(vec![(Method::Relay, String::from(reason))]));
		}
		Ok(self.punched(self.relayed().await?))
	}

	/// The relay dial after an unanswered knock, or
	/// [`PunchError::Timeout`] without relay fallback.
	async fn unanswered(&self) -> Result<Punched, PunchError> {
		if !self.shared.config.allow_relay_fallback {
			return Err(PunchError::Timeout(self.timeout));
		}
		Ok(self.punched(self.relayed().await?))
	}

	/// `won` as the dial's result.
	fn punched(&self, won: Won) -> Punched {
		self.punched_with(won, None)
	}

	/// `won` as the dial's result, carrying any background port guess.
	fn punched_with(&self, won: Won, guess: Option<BackgroundGuess>) -> Punched {
		Punched { conn: won.conn, method: won.method, relay_up: self.relay_up, guess }
	}

	/// The handshake through the relay, raced against its refusal.
	async fn relayed(&self) -> Result<Won, PunchError> {
		let reaching = self.link.reaching(self.peer, self.timeout).await?;
		let addr = reaching.addr();
		let connecting =
			self
				.shared
				.endpoint
				.connect_with(self.config.clone(), addr, &self.server_name)?;
		let conn = tokio::select! {
			conn = connecting => conn?,
			error = reaching.refusal() => return Err(error.into()),
		};
		let local = self.shared.udp.local_addr();
		Ok(Won { conn, method: Method::Relay, local, peer: addr })
	}

	/// The handshake straight to `addr`.
	async fn direct(&self, addr: SocketAddr, method: Method) -> Result<Won, Lost> {
		self.shared.udp.permit(addr, PERMIT_FOR);
		let connecting =
			self
				.shared
				.endpoint
				.connect_with(self.config.clone(), addr, &self.server_name);
		let conn = handshake(connecting, self.deadline)
			.await
			.map_err(lost(method))?;
		Ok(Won { conn, method, local: self.shared.udp.local_addr(), peer: addr })
	}

	/// Punches toward `targets` and dials the first path that answers.
	async fn punch(&self, targets: &[(SocketAddr, Method)], inbox: ProbeInbox) -> Result<Won, Lost> {
		let first = targets
			.first()
			.map_or(Method::UdpPunch, |&(_, method)| method);
		let addrs = targets
			.iter()
			.map(|&(addr, _)| Target::Vouched(addr))
			.collect();
		let confirmed = probe::punch_shared(&self.shared.udp, inbox, addrs, self.deadline)
			.await
			.map_err(lost(first))?;
		self.direct(confirmed, method_for(targets, confirmed)).await
	}

	/// Guesses ports with the peer and dials the path found: the hard end
	/// from its winning socket, the easy end from the shared one.
	async fn guessed(&self, guessing: &Guessing) -> Result<Won, Lost> {
		let method = Method::PortGuess;
		let sockets = self.shared.config.port_guess_sockets;
		let probed = probe_role(
			&self.shared.udp,
			sockets,
			guessing.role,
			&guessing.tag,
			&guessing.inbox,
			self.deadline,
		)
		.await
		.map_err(|reason| Lost::Direct(method, reason))?;
		match probed {
			ProbedGuess::Hard { socket, peer } => {
				let local = socket.local_addr().map_err(lost(method))?;
				let socket = socket.into_std().map_err(lost(method))?;
				let config = self.shared.endpoint_config.clone();
				let runtime = Arc::new(noq::TokioRuntime);
				let endpoint = if cfg!(windows) {
					// Keep the winning port, but send its batches apart just as
					// on the shared socket.
					let (mux, _) = Mux::new(socket, None, None).map_err(lost(method))?;
					noq::Endpoint::new_with_abstract_socket(config, None, Box::new(mux), runtime)
				} else {
					noq::Endpoint::new(config, None, socket, runtime)
				}
				.map_err(lost(method))?;
				let connecting = endpoint.connect_with(self.config.clone(), peer, &self.server_name);
				let conn = handshake(connecting, self.deadline)
					.await
					.map_err(lost(method))?;
				Ok(Won { conn, method, local, peer })
			},
			ProbedGuess::Easy { peer } => {
				sleep(GUESS_SETTLE).await;
				self.direct(peer, method).await
			},
		}
	}

	/// Probes the relay on its own.
	async fn probe_relay(&self) -> MethodOutcome {
		if !self.shared.config.allow_relay_fallback {
			return skipped("relay fallback is disabled");
		}
		let started = Instant::now();
		let result = match timeout_at(self.deadline, self.relayed()).await {
			Ok(result) => result.map_err(Lost::Relay),
			Err(_) => Err(Lost::Direct(Method::Relay, String::from("timed out"))),
		};
		outcome(result, started)
	}

	/// Probes one direct method on its own, noting the peer's NAT in
	/// `report`.
	async fn probe_method(
		&self,
		method: Method,
		ours: &Offer,
		report: &mut ProbeReport,
	) -> MethodOutcome {
		let attempt = match new_attempt() {
			Ok(attempt) => attempt,
			Err(error) => return failed(&error),
		};
		let tag = hex::encode(&attempt);
		let probe_tag = attempt_tag(&tag, method);
		let inbox = self.shared.demux.register(probe_tag.clone());
		let request = WireSignal::ProbeReq { attempt: tag, method, offer: ours.clone() };
		let heard = self
			.shared
			.request(&self.link, self.peer, &attempt, &request, self.deadline);
		let reply = match heard.await {
			Ok(Heard::Reply(reply)) => reply,
			Ok(Heard::NoPeer) => return failed(&RelayError::NoPeer(self.peer)),
			Ok(Heard::NoSignal) => return skipped(NO_PEER_SIGNALING),
			Ok(Heard::Silent) => return failed(&"the peer did not answer"),
			Err(error) => return failed(&error),
		};
		let WireSignal::ProbeAck { method: acked, offer: theirs, skip, .. } = reply.signal else {
			return failed(&"the peer answered something else");
		};
		report.peer_nat = theirs.nat;
		report.peer_public_v4 = theirs.public_v4();
		if let Some(reason) = skip {
			return MethodOutcome::Skipped { reason };
		}
		if acked != method {
			return failed(&"the peer acknowledged another method");
		}
		let vouch = Vouch::Key(reply.observed.ip().to_canonical());
		let started = Instant::now();
		let result = match method {
			Method::PortGuess => {
				let Some(role) = port_guess(ours, &theirs, vouch) else {
					return skipped(NO_GUESS);
				};
				let Ok(slot) = Arc::clone(&self.shared.guess_slots).try_acquire_owned() else {
					return skipped("too many port guesses running");
				};
				self
					.guessed(&Guessing { role, tag: probe_tag, inbox, _slot: slot })
					.await
			},
			Method::Upnp | Method::NatPmp | Method::Pcp | Method::QuicPunch => {
				match reach(method, ours, &theirs, vouch) {
					Ok(addrs) => self.direct(addrs[0].addr(), method).await,
					Err(reason) => return skipped(reason),
				}
			},
			Method::Lan | Method::Hairpin | Method::Ipv6 | Method::UdpPunch | Method::Relay => {
				match reach(method, ours, &theirs, vouch) {
					Ok(addrs) => {
						let targets: Vec<_> = addrs
							.into_iter()
							.map(|target| (target.addr(), method))
							.collect();
						self.punch(&targets, inbox).await
					},
					Err(reason) => return skipped(reason),
				}
			},
		};
		outcome(result, started)
	}
}

/// The host info an endpoint starts from: its interfaces when it
/// advertises them, with the NAT forced when the configuration says so.
fn initial_host(candidates: &Candidates, config: &PunchConfig) -> HostInfo {
	let mut host = if *candidates == Candidates::Interfaces {
		discover::local_host_info()
	} else {
		HostInfo::default()
	};
	if let Some(nat) = config.force_nat {
		host.nat = nat;
	}
	host
}

/// Whether an endpoint bound at `local` asks STUN servers for its public
/// address.
///
/// Only interface candidates do; the built-in servers are not asked from
/// loopback, and an empty list disables STUN.
fn stuns(candidates: &Candidates, servers: Option<&[StunServer]>, local: SocketAddr) -> bool {
	*candidates == Candidates::Interfaces
		&& servers
			.map_or_else(|| !local.ip().to_canonical().is_loopback(), |servers| !servers.is_empty())
}

/// The external addresses [`Direct`] advertises for `host`: a public
/// router mapping, and the reflexive address unless the NAT is hard.
fn external(host: &HostInfo) -> Vec<SocketAddr> {
	let mut out = Vec::with_capacity(2);
	if let Some(mapped) = host.mapped
		&& !mapped.private_wan
	{
		out.push(SocketAddr::V4(mapped.external));
	}
	if host.nat != Nat::Hard
		&& let Some(reflexive) = host.reflexive_v4
		&& !out.contains(&reflexive)
	{
		out.push(reflexive);
	}
	out
}

/// The interface-derived fields of a [`HostInfo`], used to spot a change
/// between keepalives.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LocalInterfaces {
	/// A private IPv4 address for LAN connections.
	lan:      Option<Ipv4Addr>,
	/// The outbound IPv4 interface address.
	local_v4: Option<Ipv4Addr>,
	/// A routable local IPv6 address.
	ipv6:     Option<Ipv6Addr>,
	/// The IPv4 default gateway.
	gateway:  Option<Ipv4Addr>,
}

impl LocalInterfaces {
	/// Extracts the interface-derived fields from `host`.
	const fn of(host: &HostInfo) -> Self {
		Self {
			lan:      host.lan,
			local_v4: host.local_v4,
			ipv6:     host.ipv6,
			gateway:  host.gateway,
		}
	}
}

/// Whether two host snapshots belong to the same IPv4 network.
fn same_network(a: &HostInfo, b: &HostInfo) -> bool {
	a.local_v4 == b.local_v4 && a.gateway == b.gateway
}

/// The gateway and LAN address a router mapping belongs to.
fn router_of(host: &HostInfo) -> (Option<Ipv4Addr>, Option<Ipv4Addr>) {
	(host.gateway, host.lan.or(host.local_v4))
}

/// Delay before the next discovery round after `failures` consecutive
/// rounds without STUN answers (`0` means the last round answered).
fn discover_delay(failures: usize) -> Duration {
	let Some(index) = failures.checked_sub(1) else {
		return DISCOVER_INTERVAL;
	};
	DISCOVER_BACKOFF
		.get(index)
		.copied()
		.unwrap_or(DISCOVER_INTERVAL)
}

/// Merges a fresh local-interface snapshot and STUN sightings with the
/// previous discovery, returning the updated host info and whether STUN
/// answered.
///
/// LAN and IPv6 addresses always follow `local`. When STUN did not answer,
/// the previous public address, reflexive address and NAT kind are kept
/// only while the IPv4 network (`local_v4` and `gateway`) is unchanged. So
/// is the kind when too few servers answered to tell it and the public
/// address is the same.
fn merge_discovery(
	previous: &HostInfo,
	mut local: HostInfo,
	sightings: &[(SocketAddr, SocketAddr)],
	force_nat: Option<Nat>,
) -> (HostInfo, bool) {
	let (public_v4, reflexive_v4, nat) = discover::classify_nat(local.local_v4, sightings);
	let answered = public_v4.is_some() || reflexive_v4.is_some();
	if answered {
		local.public_v4 = public_v4;
		local.reflexive_v4 = reflexive_v4;
		let known =
			nat == Nat::Unknown && previous.public_v4 == public_v4 && same_network(previous, &local);
		local.nat = force_nat.unwrap_or(if known { previous.nat } else { nat });
	} else if same_network(previous, &local) {
		local.public_v4 = previous.public_v4;
		local.reflexive_v4 = previous.reflexive_v4;
		local.nat = force_nat.unwrap_or(previous.nat);
	} else {
		local.public_v4 = None;
		local.reflexive_v4 = None;
		local.nat = force_nat.unwrap_or(Nat::Unknown);
	}
	(local, answered)
}

/// When a mapping granted for `lifetime` is renewed (zero: permanent).
fn renew_after(lifetime: Duration) -> Duration {
	if lifetime.is_zero() {
		RENEW
	} else {
		(lifetime / 2).clamp(MIN_RENEW, RENEW)
	}
}

/// A fresh attempt identifier.
fn new_attempt() -> Result<Attempt, SealError> {
	let mut attempt = [0; ATTEMPT];
	getrandom::fill(&mut attempt).map_err(|_| SealError::Random)?;
	Ok(attempt)
}

/// `[kind][attempt][sealed]`; `None` past the relay's signal limit.
fn envelope(kind: u8, attempt: &Attempt, sealed: &[u8]) -> Option<Vec<u8>> {
	let len = HEADER + sealed.len();
	if len > MAX_SIGNAL {
		return None;
	}
	let mut envelope = Vec::with_capacity(len);
	envelope.push(kind);
	envelope.extend_from_slice(attempt);
	envelope.extend_from_slice(sealed);
	Some(envelope)
}

/// The kind, attempt and sealed signal of `payload`.
fn parse_envelope(payload: &[u8]) -> Option<(u8, Attempt, &[u8])> {
	if payload.len() > MAX_SIGNAL {
		return None;
	}
	let (&kind, rest) = payload.split_first()?;
	let (attempt, sealed) = rest.split_first_chunk::<ATTEMPT>()?;
	Some((kind, *attempt, sealed))
}

/// Seals `signal` as the answer to `client`'s attempt and sends it; the
/// envelope sent.
fn answer(
	link: &RelayLink,
	client: NodeId,
	key: &KnockKey,
	attempt: &Attempt,
	signal: &WireSignal,
) -> Option<Vec<u8>> {
	let plaintext = signal.encode().ok()?;
	let sealed = seal::seal_answer(link.identity(), &client, key, &plaintext).ok()?;
	let envelope = envelope(TO_CLIENT, attempt, &sealed)?;
	link.send_signal(client, &envelope);
	Some(envelope)
}

/// The QUIC handshake `connecting` started, until `deadline`.
async fn handshake(
	connecting: Result<noq::Connecting, noq::ConnectError>,
	deadline: Instant,
) -> Result<noq::Connection, String> {
	let connecting = connecting.map_err(|error| error.to_string())?;
	match timeout_at(deadline, connecting).await {
		Ok(Ok(conn)) => Ok(conn),
		Ok(Err(error)) => Err(error.to_string()),
		Err(_) => Err(String::from("timed out")),
	}
}

/// Maps an error to the loss of `method`.
fn lost<E: fmt::Display>(method: Method) -> impl FnOnce(E) -> Lost {
	move |error| Lost::Direct(method, error.to_string())
}

/// A probe's outcome: a connection is closed at once, its path reported.
fn outcome(result: Result<Won, Lost>, started: Instant) -> MethodOutcome {
	match result {
		Ok(Won { conn, local, peer, .. }) => {
			conn.close(noq::VarInt::from_u32(0), b"probe");
			MethodOutcome::Ok { elapsed: started.elapsed(), local, peer }
		},
		Err(Lost::Direct(_, reason)) => MethodOutcome::Failed { reason },
		Err(Lost::Relay(error)) => failed(&error),
	}
}

/// A failed probe.
fn failed(reason: &dyn fmt::Display) -> MethodOutcome {
	MethodOutcome::Failed { reason: reason.to_string() }
}

/// A skipped probe.
fn skipped(reason: &str) -> MethodOutcome {
	MethodOutcome::Skipped { reason: String::from(reason) }
}

/// The direct ways a client tries toward the host offering `theirs`,
/// backed by `vouch`.
///
/// Fixed, router-mapped and open addresses take a dial at once; LAN,
/// `IPv6`, hairpin and reflexive ones are punched first (only LAN and
/// `IPv6` when a NAT is hard: port guessing is its way).
fn plan(ours: &Offer, theirs: &Offer, vouch: Vouch) -> Plan {
	let mut inbound: Vec<_> = theirs
		.fixed
		.iter()
		.map(|&addr| (addr, fixed_method(addr)))
		.collect();
	let mut punch = inbound.clone();
	let open = (theirs.nat == Nat::Open).then_some(Method::QuicPunch);
	for method in [Method::Upnp, Method::NatPmp, Method::Pcp]
		.into_iter()
		.chain(open)
	{
		if let Ok(addrs) = reach(method, ours, theirs, vouch) {
			inbound.extend(addrs.into_iter().map(|target| (target.addr(), method)));
		}
	}
	for &method in punch_methods(ours, theirs) {
		if let Ok(addrs) = reach(method, ours, theirs, vouch) {
			punch.extend(addrs.into_iter().map(|target| (target.addr(), method)));
		}
	}
	dedup_by_addr(&mut inbound, |&(addr, _)| addr);
	dedup_by_addr(&mut punch, |&(addr, _)| addr);
	Plan { inbound, punch, guess: port_guess(ours, theirs, vouch) }
}

/// Where a host punches toward the client offering `client`, backed by
/// `vouch`: its fixed addresses, its public router mapping, LAN ones on the
/// same network, `IPv6` ones when both ends have it, and its reflexive
/// address when no NAT is hard. The mapping and the reflexive address count
/// as far as the relay backs them ([`claimed`]).
fn knock_targets(host: &Offer, client: &Offer, vouch: Vouch) -> Vec<Target> {
	let mut targets: Vec<_> = client.fixed.iter().copied().map(Target::Vouched).collect();
	if let Some(mapped) = client.mapped
		&& !mapped.private_wan
		&& !RouterMapping::is_private_wan(*mapped.external.ip())
	{
		targets.extend(claimed(mapped.external.into(), vouch));
	}
	for &method in punch_methods(host, client) {
		if let Ok(addrs) = reach(method, host, client, vouch) {
			targets.extend(addrs);
		}
	}
	dedup_by_addr(&mut targets, |target| target.addr());
	targets
}

/// The methods punched between two ends: hairpin and reflexive punching
/// only when neither NAT is hard.
fn punch_methods(a: &Offer, b: &Offer) -> &'static [Method] {
	if a.nat == Nat::Hard || b.nat == Nat::Hard {
		&[Method::Lan, Method::Ipv6]
	} else {
		&[Method::Lan, Method::Ipv6, Method::Hairpin, Method::UdpPunch]
	}
}

/// Where `method` reaches the end offering `theirs` (backed by `vouch`)
/// from the end offering `ours`, or why it cannot.
///
/// Its fixed addresses of `method`'s kind join the LAN, `IPv6` and
/// reflexive ones.
fn reach(
	method: Method,
	ours: &Offer,
	theirs: &Offer,
	vouch: Vouch,
) -> Result<Vec<Target>, &'static str> {
	let offered = reach_offered(method, ours, theirs, vouch);
	if !matches!(method, Method::Lan | Method::Ipv6 | Method::UdpPunch) {
		return offered;
	}
	let mut fixed: Vec<_> = theirs
		.fixed
		.iter()
		.copied()
		.filter(|&addr| fixed_method(addr) == method)
		.map(Target::Vouched)
		.collect();
	if fixed.is_empty() {
		return offered;
	}
	if let Ok(addrs) = offered {
		fixed.extend(addrs);
	}
	dedup_by_addr(&mut fixed, |target| target.addr());
	Ok(fixed)
}

/// Where `method` reaches the discovered addresses of the end offering
/// `theirs`, or why it cannot.
///
/// Claimed reflexive addresses are graded by [`seen_at`]: vouched under a
/// pinned key or a matching relay observation, unvouched on a cross-family
/// relay observation (budgeted probes only), and refused on a contradiction
/// or non-public claim.
fn reach_offered(
	method: Method,
	ours: &Offer,
	theirs: &Offer,
	vouch: Vouch,
) -> Result<Vec<Target>, &'static str> {
	let ours_v4 = ours.public_v4();
	let theirs_v4 = public_seen(theirs, vouch);
	let reflexive = theirs.reflexive.and_then(|addr| claimed(addr, vouch));
	let no_reflexive = "the peer offers no public address";
	match method {
		Method::Lan => match (ours_v4, theirs_v4) {
			(Some(a), Some(b)) if a != b => Err("the ends are on different networks"),
			_ if theirs.lan.is_empty() => Err("the peer offers no LAN address"),
			_ => Ok(theirs.lan.iter().copied().map(Target::Vouched).collect()),
		},
		Method::Hairpin => match (ours_v4, theirs_v4) {
			(Some(a), Some(b)) if a == b => reflexive.map(|target| vec![target]).ok_or(no_reflexive),
			(Some(_), Some(_)) => Err("the ends are behind different NATs"),
			_ => Err("the public address of an end is unknown"),
		},
		Method::Ipv6 if ours.ipv6.is_empty() => Err("no local IPv6 address"),
		Method::Ipv6 if theirs.ipv6.is_empty() => Err("the peer offers no IPv6 address"),
		Method::Ipv6 => Ok(theirs.ipv6.iter().copied().map(Target::Vouched).collect()),
		Method::Upnp | Method::NatPmp | Method::Pcp => theirs
			.mapped
			.filter(|mapped| !mapped.private_wan && mapped_by(mapped.protocol) == method)
			.map(|mapped| vec![Target::Vouched(SocketAddr::V4(mapped.external))])
			.ok_or("the peer has no router mapping of this kind"),
		Method::UdpPunch | Method::QuicPunch => match (ours_v4, theirs_v4) {
			(Some(a), Some(b)) if a == b => Err("the ends share a public address"),
			_ => reflexive.map(|target| vec![target]).ok_or(no_reflexive),
		},
		Method::PortGuess | Method::Relay => Err("not an address method"),
	}
}

/// This end's role in port guessing with the end offering `theirs` (backed
/// by `vouch`), when the NATs call for it.
///
/// One NAT must be hard and the other easy or open, both ends support it,
/// the target address must be vouched for (never unvouched, since port
/// guessing sprays hundreds of packets per second), and the two public
/// `IPv4` addresses must differ (unless on loopback).
fn port_guess(ours: &Offer, theirs: &Offer, vouch: Vouch) -> Option<Guess> {
	if !(ours.port_guess && theirs.port_guess) {
		return None;
	}
	let easy = |nat: Nat| matches!(nat, Nat::Easy | Nat::Open | Nat::Unknown);
	if ours.nat == Nat::Hard && easy(theirs.nat) {
		let target = reflexive_v4(
			theirs
				.reflexive
				.filter(|r| seen_at(r.ip(), vouch) == Claim::Vouched),
		)?;
		distinct(ours.public_v4(), *target.ip()).then_some(Guess::Hard { target: target.into() })
	} else if easy(ours.nat) && theirs.nat == Nat::Hard {
		let reflexive = reflexive_v4(ours.reflexive)?;
		let target = match (theirs.public_v4(), vouch.observed().to_canonical()) {
			(Some(ip), _) => (seen_at(IpAddr::V4(ip), vouch) == Claim::Vouched).then_some(ip)?,
			(None, IpAddr::V4(ip)) if !ip.is_unspecified() => ip,
			(None, _) => return None,
		};
		distinct(Some(*reflexive.ip()), target).then_some(Guess::Easy { target })
	} else {
		None
	}
}

/// Whether two public addresses are of different NATs (or on loopback).
fn distinct(ours: Option<Ipv4Addr>, theirs: Ipv4Addr) -> bool {
	ours.is_none_or(|ours| ours != theirs || ours.is_loopback())
}

/// `addr` when it is `IPv4`.
const fn reflexive_v4(addr: Option<SocketAddr>) -> Option<SocketAddrV4> {
	match addr {
		Some(SocketAddr::V4(addr)) => Some(addr),
		_ => None,
	}
}

/// The public `IPv4` address of the end offering `offer`: where the relay
/// sees it when that is a public `IPv4`, else what `offer` claims when
/// public (or loopback, for local tests).
fn public_seen(offer: &Offer, vouch: Vouch) -> Option<Ipv4Addr> {
	match vouch.observed().to_canonical() {
		IpAddr::V4(ip) if is_public_v4(ip) => Some(ip),
		_ => offer
			.public_v4()
			.filter(|&ip| is_public_v4(ip) || ip.is_loopback()),
	}
}

/// How strongly a peer's claimed `ip` is backed by `vouch`.
///
/// Under [`Vouch::Key`], any public address (or loopback, for local tests)
/// is vouched. Under [`Vouch::Relay`], an address matching `observed` (or
/// any public/loopback address when the relay saw loopback or unspecified)
/// is vouched; a different address in the same family contradicts the relay
/// and is refused; a public address in the other family cannot be checked
/// and is unvouched.
const fn seen_at(ip: IpAddr, vouch: Vouch) -> Claim {
	let ip = ip.to_canonical();
	match vouch {
		Vouch::Key(_) => {
			if is_public_or_loopback(ip) {
				Claim::Vouched
			} else {
				Claim::Refused
			}
		},
		Vouch::Relay(observed) => {
			let observed = observed.to_canonical();
			if observed.is_loopback() || observed.is_unspecified() {
				if is_public_or_loopback(ip) {
					Claim::Vouched
				} else {
					Claim::Refused
				}
			} else if ip.is_ipv4() == observed.is_ipv4() {
				if same_ip(ip, observed) {
					Claim::Vouched
				} else {
					Claim::Refused
				}
			} else if is_public(ip) {
				Claim::Unvouched
			} else {
				Claim::Refused
			}
		},
	}
}

/// The target `addr`, which an end claims for itself, makes under `vouch`;
/// `None` when it is refused.
const fn claimed(addr: SocketAddr, vouch: Vouch) -> Option<Target> {
	match seen_at(addr.ip(), vouch) {
		Claim::Vouched => Some(Target::Vouched(addr)),
		Claim::Unvouched => Some(Target::Unvouched(addr)),
		Claim::Refused => None,
	}
}

/// `const`-usable equality on two canonical [`IpAddr`]s.
const fn same_ip(a: IpAddr, b: IpAddr) -> bool {
	match (a, b) {
		(IpAddr::V4(a), IpAddr::V4(b)) => a.to_bits() == b.to_bits(),
		(IpAddr::V6(a), IpAddr::V6(b)) => a.to_bits() == b.to_bits(),
		_ => false,
	}
}

/// Whether `ip` is a public `IPv4` or global unicast `IPv6` address.
const fn is_public(ip: IpAddr) -> bool {
	match ip {
		IpAddr::V4(ip) => is_public_v4(ip),
		IpAddr::V6(ip) => is_global_v6(ip),
	}
}

/// Whether `ip` is public or loopback (for local tests).
const fn is_public_or_loopback(ip: IpAddr) -> bool {
	is_public(ip) || ip.is_loopback()
}

/// Whether `ip` is a public `IPv4` address.
const fn is_public_v4(ip: Ipv4Addr) -> bool {
	!(ip.is_unspecified()
		|| ip.is_loopback()
		|| ip.is_link_local()
		|| ip.is_broadcast()
		|| ip.is_multicast()
		|| RouterMapping::is_private_wan(ip))
}

/// Whether `ip` is global unicast `IPv6` (`2000::/3`).
const fn is_global_v6(ip: Ipv6Addr) -> bool {
	ip.segments()[0] & 0xe000 == 0x2000
}

/// The method a fixed address counts as.
const fn fixed_method(addr: SocketAddr) -> Method {
	match addr.ip().to_canonical() {
		IpAddr::V4(ip) if is_public_v4(ip) => Method::UdpPunch,
		IpAddr::V6(ip) if is_global_v6(ip) => Method::Ipv6,
		_ => Method::Lan,
	}
}

/// The method of a router mapping's protocol.
const fn mapped_by(protocol: Protocol) -> Method {
	match protocol {
		Protocol::Upnp => Method::Upnp,
		Protocol::NatPmp => Method::NatPmp,
		Protocol::Pcp => Method::Pcp,
	}
}

/// The method of the target `confirmed` answered on (a peer-reflexive
/// address it learned counts as UDP punching).
fn method_for(targets: &[(SocketAddr, Method)], confirmed: SocketAddr) -> Method {
	let confirmed = canonical(confirmed);
	targets
		.iter()
		.find(|&&(addr, _)| canonical(addr) == confirmed)
		.or_else(|| {
			targets
				.iter()
				.find(|&&(addr, _)| addr.ip().to_canonical() == confirmed.ip())
		})
		.map_or(Method::UdpPunch, |&(_, method)| method)
}

/// `addr` with an IPv4-mapped address as plain `IPv4`.
const fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Keeps the first item of each address, at most [`MAX_CANDIDATES`].
fn dedup_by_addr<T>(items: &mut Vec<T>, addr: impl Fn(&T) -> SocketAddr) {
	let mut seen = Vec::with_capacity(items.len());
	items.retain(|item| {
		let key = canonical(addr(item));
		let fresh = !seen.contains(&key);
		if fresh {
			seen.push(key);
		}
		fresh
	});
	items.truncate(MAX_CANDIDATES);
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::punch;

	fn addr(text: &str) -> SocketAddr {
		text.parse().unwrap()
	}

	fn offer(nat: Nat, reflexive: &str) -> Offer {
		Offer {
			nat,
			local_port: 4000,
			reflexive: Some(addr(reflexive)),
			port_guess: true,
			..Offer::default()
		}
	}

	#[test]
	fn envelopes_round_trip_within_the_signal_limit() {
		let attempt = [7; ATTEMPT];
		let sealed = vec![1; MAX_SIGNAL - HEADER];
		let envelope = envelope(TO_HOST, &attempt, &sealed).unwrap();
		assert_eq!(parse_envelope(&envelope), Some((TO_HOST, attempt, sealed.as_slice())));
		assert_eq!(super::envelope(TO_CLIENT, &attempt, &[1; MAX_SIGNAL - HEADER + 1]), None);
		assert_eq!(parse_envelope(&[TO_HOST; ATTEMPT]), None, "a cut attempt");
	}

	#[test]
	fn hosts_punch_only_toward_addresses_the_relay_vouches_for() {
		let host =
			Offer { ipv6: vec![addr("[2001:db8::1]:4000")], ..offer(Nat::Easy, "198.51.100.1:5000") };
		let client = Offer {
			lan: vec![addr("192.168.1.20:4000")],
			ipv6: vec![addr("[2001:db8::2]:4000")],
			fixed: vec![addr("192.0.2.9:4000")],
			..offer(Nat::Easy, "203.0.113.7:6000")
		};
		let seen = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)));
		assert_eq!(knock_targets(&host, &client, seen), [
			Target::Vouched(addr("192.0.2.9:4000")),
			Target::Vouched(addr("[2001:db8::2]:4000")),
			Target::Vouched(addr("203.0.113.7:6000")),
		]);
		// Same-family mismatch: a client claiming a different IPv4 than the
		// relay sees gets neither its reflexive nor its LAN probed.
		let spoofer = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)));
		assert_eq!(knock_targets(&host, &client, spoofer), [
			Target::Vouched(addr("192.0.2.9:4000")),
			Target::Vouched(addr("[2001:db8::2]:4000")),
		]);
		// Same-family IPv6 mismatch is also refused.
		let v6_client = offer(Nat::Easy, "[2001:db8::2]:6000");
		let v6_spoofer = Vouch::Relay("2001:db8::99".parse().unwrap());
		assert!(knock_targets(&host, &v6_client, v6_spoofer).is_empty());
		// Behind the host's NAT, its LAN is probed and its public mapping
		// hairpinned.
		let neighbour =
			Offer { lan: vec![addr("192.168.1.20:4000")], ..offer(Nat::Easy, "198.51.100.1:6000") };
		let seen = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)));
		assert_eq!(knock_targets(&host, &neighbour, seen), [
			Target::Vouched(addr("192.168.1.20:4000")),
			Target::Vouched(addr("198.51.100.1:6000")),
		]);
	}

	#[test]
	fn client_plans_udp_punch_and_hairpin_when_host_relays_over_ipv6() {
		let client = offer(Nat::Easy, "198.51.100.1:5000");
		let host =
			Offer { lan: vec![addr("192.168.1.20:4000")], ..offer(Nat::Easy, "203.0.113.7:6000") };
		let host_v6 = Vouch::Key("2001:db8::1".parse().unwrap());
		let planned = plan(&client, &host, host_v6);
		assert_eq!(planned.punch, [(addr("203.0.113.7:6000"), Method::UdpPunch)]);

		// Same NAT behind an IPv6 relay link: compares offered public IPv4s
		// and plans LAN + hairpin.
		let same_nat =
			Offer { lan: vec![addr("192.168.1.20:4000")], ..offer(Nat::Easy, "198.51.100.1:6000") };
		let planned = plan(&client, &same_nat, host_v6);
		assert_eq!(planned.punch, [
			(addr("192.168.1.20:4000"), Method::Lan),
			(addr("198.51.100.1:6000"), Method::Hairpin),
		]);

		// Non-public reflexive claims are still refused even under a pinned key.
		let private = offer(Nat::Easy, "192.168.1.20:6000");
		let cgnat = offer(Nat::Easy, "100.64.0.1:6000");
		assert!(plan(&client, &private, host_v6).punch.is_empty());
		assert!(plan(&client, &cgnat, host_v6).punch.is_empty());

		// Client can port-guess toward a host whose relay link is IPv6.
		let hard_host = offer(Nat::Hard, "203.0.113.7:6000");
		assert!(matches!(
			plan(&client, &hard_host, host_v6).guess,
			Some(Guess::Easy { target }) if target == Ipv4Addr::new(203, 0, 113, 7)
		));
		let hard_client = offer(Nat::Hard, "198.51.100.1:5000");
		assert!(matches!(
			plan(&hard_client, &host, host_v6).guess,
			Some(Guess::Hard { target }) if target == addr("203.0.113.7:6000")
		));
	}

	#[test]
	fn host_budgets_cross_family_claims_and_refuses_unvouched_port_guess() {
		let host = offer(Nat::Easy, "198.51.100.1:5000");
		let client =
			Offer { lan: vec![addr("192.168.1.20:4000")], ..offer(Nat::Easy, "203.0.113.7:6000") };
		let client_v6 = Vouch::Relay("2001:db8::2".parse().unwrap());
		// Different offered public IPv4s: skips LAN, budgets reflexive IPv4.
		assert_eq!(knock_targets(&host, &client, client_v6), [Target::Unvouched(addr(
			"203.0.113.7:6000"
		))]);

		// Reverse family mismatch (IPv4 observed, global IPv6 reflexive).
		let v6_reflexive = offer(Nat::Easy, "[2001:db8::2]:6000");
		let client_v4 = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)));
		assert_eq!(knock_targets(&host, &v6_reflexive, client_v4), [Target::Unvouched(addr(
			"[2001:db8::2]:6000"
		))]);

		// Same NAT over IPv6 relay: compares offered public IPv4s for LAN and
		// budgets the hairpin target.
		let neighbour =
			Offer { lan: vec![addr("192.168.1.20:4000")], ..offer(Nat::Easy, "198.51.100.1:6000") };
		assert_eq!(knock_targets(&host, &neighbour, client_v6), [
			Target::Vouched(addr("192.168.1.20:4000")),
			Target::Unvouched(addr("198.51.100.1:6000")),
		]);

		// Cross-family non-public claims are refused outright.
		let private = offer(Nat::Easy, "192.168.1.20:6000");
		let local = offer(Nat::Easy, "127.0.0.1:6000");
		assert!(knock_targets(&host, &private, client_v6).is_empty());
		assert!(knock_targets(&host, &local, client_v6).is_empty());

		// A host never port-guesses toward an unvouched or mismatched client.
		let hard_client = offer(Nat::Hard, "203.0.113.7:6000");
		let hard_host = offer(Nat::Hard, "198.51.100.1:5000");
		assert!(port_guess(&host, &hard_client, client_v6).is_none(), "easy host, IPv6 client");
		assert!(port_guess(&hard_host, &client, client_v6).is_none(), "hard host, IPv6 client");
		let bare_hard = Offer { reflexive: None, ..hard_client.clone() };
		assert!(port_guess(&host, &bare_hard, client_v6).is_none(), "no IPv4 observed");
		let wrong_v4 = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)));
		assert!(port_guess(&host, &hard_client, wrong_v4).is_none(), "same-family mismatch");
	}

	#[test]
	fn hard_nats_skip_reflexive_punching_for_port_guessing_both_ways() {
		let hard = offer(Nat::Hard, "127.0.0.1:5000");
		let easy = offer(Nat::Easy, "127.0.0.1:6000");
		let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let plan = plan(&easy, &hard, Vouch::Key(loopback));
		assert!(plan.inbound.is_empty() && plan.punch.is_empty());
		assert!(matches!(plan.guess, Some(Guess::Easy { target }) if target.is_loopback()));
		assert!(matches!(
			port_guess(&hard, &easy, Vouch::Relay(loopback)),
			Some(Guess::Hard { target }) if target == addr("127.0.0.1:6000")
		));
		assert!(knock_targets(&hard, &easy, Vouch::Relay(loopback)).is_empty());

		let public_hard = offer(Nat::Hard, "198.51.100.1:5000");
		let public_easy = offer(Nat::Easy, "198.51.100.1:6000");
		let seen = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)));
		assert!(port_guess(&public_easy, &public_hard, seen).is_none(), "one NAT");
		assert!(port_guess(&hard, &hard, Vouch::Relay(loopback)).is_none());
		let no_guess = Offer { port_guess: false, ..easy };
		assert!(port_guess(&no_guess, &hard, Vouch::Relay(loopback)).is_none());
	}

	#[test]
	fn unknown_nat_with_reflexive_address_punches_and_guesses_against_hard() {
		let unknown = offer(Nat::Unknown, "198.51.100.1:6000");
		let unknown_no_addr = Offer { reflexive: None, ..unknown.clone() };
		let other_unknown = offer(Nat::Unknown, "203.0.113.7:6000");
		let hard = offer(Nat::Hard, "203.0.113.7:5000");
		let seen_unknown = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)));
		let seen_hard = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)));

		let plan_vs_hard = plan(&unknown, &hard, seen_hard);
		assert!(plan_vs_hard.inbound.is_empty() && plan_vs_hard.punch.is_empty());
		assert!(matches!(
			plan_vs_hard.guess,
			Some(Guess::Easy { target }) if target == Ipv4Addr::new(203, 0, 113, 7)
		));
		assert!(matches!(
			port_guess(&hard, &unknown, seen_unknown),
			Some(Guess::Hard { target }) if target == addr("198.51.100.1:6000")
		));

		// Unknown without a reflexive address cannot act as the easy end.
		assert!(port_guess(&unknown_no_addr, &hard, seen_hard).is_none());
		assert!(port_guess(&hard, &unknown_no_addr, seen_unknown).is_none());

		// Two Unknown ends punch when reflexive addresses exist, without
		// guessing.
		let plan_two_unknown = plan(&unknown, &other_unknown, seen_hard);
		assert_eq!(plan_two_unknown.punch, [(addr("203.0.113.7:6000"), Method::UdpPunch)]);
		assert!(plan_two_unknown.guess.is_none());
		assert_eq!(knock_targets(&unknown, &other_unknown, seen_hard), [Target::Vouched(addr(
			"203.0.113.7:6000"
		))]);

		let plan_no_addr = plan(&unknown, &unknown_no_addr, seen_unknown);
		assert!(plan_no_addr.punch.is_empty() && plan_no_addr.guess.is_none());
	}

	#[test]
	fn hard_hosts_punch_clients_verified_public_mapping() {
		let host = offer(Nat::Hard, "198.51.100.1:5000");
		let public_map = RouterMapping {
			protocol:    Protocol::Pcp,
			external:    SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 6100),
			private_wan: false,
		};
		let client = Offer { mapped: Some(public_map), ..offer(Nat::Hard, "203.0.113.7:6000") };
		let mapped = addr("203.0.113.7:6100");
		let seen = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)));
		assert_eq!(knock_targets(&host, &client, seen), [Target::Vouched(mapped)]);

		// The relay saw the client over IPv6: only the small probe budget.
		let v6 = Vouch::Relay("2001:db8::7".parse().unwrap());
		assert_eq!(knock_targets(&host, &client, v6), [Target::Unvouched(mapped)]);

		// Contradicted by the relay's observed IP: ignored.
		let other = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)));
		assert!(knock_targets(&host, &client, other).is_empty());

		// Flagged private WAN: ignored even when the IP matches observed.
		let flagged_private = Offer {
			mapped: Some(RouterMapping { private_wan: true, ..public_map }),
			..client.clone()
		};
		assert!(knock_targets(&host, &flagged_private, seen).is_empty());

		// Private WAN IP with `private_wan` forged to false: still ignored.
		let forged_private = Offer {
			mapped: Some(RouterMapping {
				protocol:    Protocol::Upnp,
				external:    SocketAddrV4::new(Ipv4Addr::new(100, 64, 0, 9), 6100),
				private_wan: false,
			}),
			..client
		};
		let cgnat = Vouch::Relay(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)));
		assert!(knock_targets(&host, &forged_private, cgnat).is_empty());
	}

	#[test]
	fn punched_paths_name_their_method() {
		let targets =
			[(addr("192.168.1.2:4000"), Method::Lan), (addr("198.51.100.1:5000"), Method::UdpPunch)];
		assert_eq!(method_for(&targets, addr("[::ffff:192.168.1.2]:4000")), Method::Lan);
		assert_eq!(method_for(&targets, addr("198.51.100.1:5001")), Method::UdpPunch);
		assert_eq!(fixed_method(addr("127.0.0.1:1")), Method::Lan);
		assert_eq!(fixed_method(addr("[2001:db8::1]:1")), Method::Ipv6);
		assert_eq!(fixed_method(addr("192.0.2.1:1")), Method::UdpPunch);
	}

	#[tokio::test]
	async fn set_host_and_set_mapped_notify_direct_only_when_candidates_change() {
		let bound = punch::bind(
			std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("udp"),
			noq::EndpointConfig::default(),
			None,
			None,
			Candidates::Interfaces,
			PunchConfig {
				stun_servers: Some(Vec::new()),
				portmap: false,
				..PunchConfig::for_client()
			},
		)
		.expect("bind");
		let mut rx = bound.direct.subscribe_candidates();
		let _ = *rx.borrow_and_update();

		let info = HostInfo {
			local_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
			reflexive_v4: Some(addr("203.0.113.5:5000")),
			..HostInfo::default()
		};
		bound.punch.shared.set_host(info.clone());
		assert!(rx.has_changed().expect("watch open"));
		let _ = *rx.borrow_and_update();

		// Repeating the same discovery does not fire redundant notifications.
		bound.punch.shared.set_host(info);
		assert!(!rx.has_changed().expect("watch open"));

		let mapped = RouterMapping {
			protocol:    Protocol::Upnp,
			external:    SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 6), 6000),
			private_wan: false,
		};
		bound.punch.shared.set_router_mapping(Some(mapped));
		assert!(rx.has_changed().expect("watch open"));
		let _ = *rx.borrow_and_update();
		bound.punch.shared.set_router_mapping(Some(mapped));
		assert!(!rx.has_changed().expect("watch open"));
	}

	#[test]
	fn merge_discovery_keeps_or_drops_reflexive_by_network() {
		let previous = HostInfo {
			lan:          Some(Ipv4Addr::new(192, 168, 1, 10)),
			local_v4:     Some(Ipv4Addr::new(192, 168, 1, 10)),
			gateway:      Some(Ipv4Addr::new(192, 168, 1, 1)),
			ipv6:         Some("2001:db8::1".parse().unwrap()),
			public_v4:    Some(Ipv4Addr::new(198, 51, 100, 1)),
			reflexive_v4: Some(addr("198.51.100.1:5000")),
			nat:          Nat::Easy,
			mapped:       None,
		};

		// Failed round on the same network keeps public/reflexive/NAT while
		// taking fresh LAN and IPv6 addresses.
		let same_net = HostInfo {
			lan: Some(Ipv4Addr::new(192, 168, 1, 11)),
			local_v4: previous.local_v4,
			gateway: previous.gateway,
			ipv6: Some("2001:db8::2".parse().unwrap()),
			..HostInfo::default()
		};
		let (kept, answered) = merge_discovery(&previous, same_net, &[], None);
		assert!(!answered);
		assert_eq!(kept.public_v4, previous.public_v4);
		assert_eq!(kept.reflexive_v4, previous.reflexive_v4);
		assert_eq!(kept.nat, Nat::Easy);
		assert_eq!(kept.lan, Some(Ipv4Addr::new(192, 168, 1, 11)));
		assert_eq!(kept.ipv6, Some("2001:db8::2".parse().unwrap()));

		// Failed round after local IPv4 changed drops stale external info.
		let moved_ip = HostInfo {
			lan: Some(Ipv4Addr::new(10, 0, 0, 5)),
			local_v4: Some(Ipv4Addr::new(10, 0, 0, 5)),
			gateway: previous.gateway,
			ipv6: Some("2001:db8::3".parse().unwrap()),
			..HostInfo::default()
		};
		let (dropped, answered) = merge_discovery(&previous, moved_ip, &[], None);
		assert!(!answered);
		assert_eq!(dropped.public_v4, None);
		assert_eq!(dropped.reflexive_v4, None);
		assert_eq!(dropped.nat, Nat::Unknown);
		assert_eq!(dropped.lan, Some(Ipv4Addr::new(10, 0, 0, 5)));
		assert_eq!(dropped.ipv6, Some("2001:db8::3".parse().unwrap()));

		// Failed round after gateway changed also drops stale external info.
		let moved_gw = HostInfo {
			lan: previous.lan,
			local_v4: previous.local_v4,
			gateway: Some(Ipv4Addr::new(192, 168, 1, 254)),
			..HostInfo::default()
		};
		let (dropped_gw, answered) = merge_discovery(&previous, moved_gw, &[], Some(Nat::Hard));
		assert!(!answered);
		assert_eq!(dropped_gw.public_v4, None);
		assert_eq!(dropped_gw.reflexive_v4, None);
		assert_eq!(dropped_gw.nat, Nat::Hard);

		// A fresh STUN answer replaces the previous observation.
		let fresh_net = HostInfo {
			local_v4: Some(Ipv4Addr::new(10, 0, 0, 5)),
			gateway: Some(Ipv4Addr::new(10, 0, 0, 1)),
			..HostInfo::default()
		};
		let one = [(addr("192.0.2.1:3478"), addr("203.0.113.9:6000"))];
		let two = [one[0], (addr("192.0.2.2:3478"), addr("203.0.113.9:6000"))];
		let (fresh, answered) = merge_discovery(&previous, fresh_net, &two, None);
		assert!(answered);
		assert_eq!(fresh.public_v4, Some(Ipv4Addr::new(203, 0, 113, 9)));
		assert_eq!(fresh.reflexive_v4, Some(addr("203.0.113.9:6000")));
		assert_eq!(fresh.nat, Nat::Easy);

		// One answer cannot tell the kind: a known one stays, but only for
		// the same network and public address.
		let hard = HostInfo { nat: Nat::Hard, ..fresh };
		assert_eq!(merge_discovery(&hard, fresh.clone(), &one, None).0.nat, Nat::Hard);
		let elsewhere = HostInfo { gateway: Some(Ipv4Addr::new(10, 0, 0, 2)), ..fresh };
		assert_eq!(merge_discovery(&hard, elsewhere, &one, None).0.nat, Nat::Unknown);
	}

	#[test]
	fn discover_delay_backs_off_to_normal_interval() {
		assert_eq!(discover_delay(0), DISCOVER_INTERVAL);
		let mut prev = Duration::ZERO;
		for failures in 1..=DISCOVER_BACKOFF.len() {
			let delay = discover_delay(failures);
			assert!(delay > prev && delay < DISCOVER_INTERVAL);
			prev = delay;
		}
		assert_eq!(discover_delay(DISCOVER_BACKOFF.len() + 1), DISCOVER_INTERVAL);
		assert_eq!(discover_delay(usize::MAX), DISCOVER_INTERVAL);
	}

	#[tokio::test]
	async fn set_host_drops_router_mapping_when_router_changes() {
		let bound = punch::bind(
			std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("udp"),
			noq::EndpointConfig::default(),
			None,
			None,
			Candidates::Interfaces,
			PunchConfig {
				stun_servers: Some(Vec::new()),
				portmap: false,
				..PunchConfig::for_client()
			},
		)
		.expect("bind");
		let net_a = HostInfo {
			lan: Some(Ipv4Addr::new(192, 168, 1, 10)),
			local_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
			gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
			..HostInfo::default()
		};
		bound.punch.shared.set_host(net_a.clone());
		let mapped = RouterMapping {
			protocol:    Protocol::Upnp,
			external:    SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 6), 6000),
			private_wan: false,
		};
		bound.punch.shared.set_router_mapping(Some(mapped));

		// Same router keeps the mapping.
		let mut same_router = net_a;
		same_router.ipv6 = Some("2001:db8::9".parse().unwrap());
		bound.punch.shared.set_host(same_router);
		assert_eq!(bound.punch.host_info().mapped, Some(mapped));

		// Moving to another gateway drops the stale mapping at once.
		let mut rx = bound.direct.subscribe_candidates();
		let _ = *rx.borrow_and_update();
		let net_b = HostInfo {
			lan: Some(Ipv4Addr::new(10, 0, 0, 5)),
			local_v4: Some(Ipv4Addr::new(10, 0, 0, 5)),
			gateway: Some(Ipv4Addr::new(10, 0, 0, 1)),
			..HostInfo::default()
		};
		bound.punch.shared.set_host(net_b);
		assert_eq!(bound.punch.host_info().mapped, None);
		assert!(rx.has_changed().expect("watch open"));
	}

	/// Spawns a local STUN responder whose reflected address can be swapped
	/// or silenced (`None`), counting distinct discovery rounds by
	/// transaction id.
	async fn fake_stun(
		reply: Arc<Mutex<Option<SocketAddr>>>,
		rounds: Arc<std::sync::atomic::AtomicUsize>,
	) -> (SocketAddr, AbortHandle) {
		let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
			.await
			.expect("fake STUN socket");
		let at = socket.local_addr().expect("fake STUN addr");
		let task = tokio::spawn(async move {
			let mut buf = [0u8; 128];
			let mut last_txn: Option<[u8; 12]> = None;
			loop {
				let Ok((len, from)) = socket.recv_from(&mut buf).await else {
					break;
				};
				if len < 20 || !punch::stun::is_stun(&buf[..len]) {
					continue;
				}
				let txn: [u8; 12] = buf[8..20].try_into().expect("STUN txn");
				if last_txn != Some(txn) {
					last_txn = Some(txn);
					rounds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				}
				let mapped = *reply.lock();
				if let Some(mapped) = mapped {
					let _ = socket
						.send_to(&punch::stun::response(txn, mapped), from)
						.await;
				}
			}
		});
		(at, task.abort_handle())
	}

	#[tokio::test]
	async fn discover_retries_failed_round_and_keeps_reflexive_on_failure() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		let reply = Arc::new(Mutex::new(None));
		let rounds = Arc::new(AtomicUsize::new(0));
		let (stun_addr, stun_task) = fake_stun(Arc::clone(&reply), Arc::clone(&rounds)).await;

		let bound = punch::bind(
			std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("udp"),
			noq::EndpointConfig::default(),
			None,
			None,
			Candidates::Interfaces,
			PunchConfig {
				stun_servers: Some(vec![stun_addr.into()]),
				portmap: false,
				..PunchConfig::for_client()
			},
		)
		.expect("bind");

		// Wait for the initial failed round to complete.
		let mut ready = bound.punch.shared.ready.subscribe();
		tokio::time::timeout(Duration::from_secs(5), ready.wait_for(|r| *r))
			.await
			.expect("initial round finishes")
			.expect("watch open");
		assert_eq!(bound.punch.host_info().reflexive_v4, None);

		// Start answering; the retry backoff picks it up well before 5 min.
		let first = addr("198.51.100.1:5000");
		*reply.lock() = Some(first);
		tokio::time::timeout(Duration::from_secs(5), async {
			while bound.punch.host_info().reflexive_v4 != Some(first) {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("failed round retried promptly");

		// Silence STUN again and trigger a refresh: on the same network,
		// the last good reflexive address is kept and `ready` stays true.
		let before = rounds.load(Ordering::SeqCst);
		*reply.lock() = None;
		bound.punch.refresh();
		assert!(*ready.borrow());
		tokio::time::timeout(Duration::from_secs(5), async {
			while rounds.load(Ordering::SeqCst) <= before {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("refresh starts a round");
		// Let that silent round time out and commit its result.
		sleep(STUN_TIMEOUT + Duration::from_millis(250)).await;
		assert_eq!(bound.punch.host_info().reflexive_v4, Some(first));
		assert!(*ready.borrow());

		bound.punch.stop();
		stun_task.abort();
	}

	#[tokio::test]
	async fn stun_servers_change_live_and_off_forgets_the_address() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		let seen = addr("198.51.100.1:5000");
		let reply = Arc::new(Mutex::new(Some(seen)));
		let rounds = Arc::new(AtomicUsize::new(0));
		let (stun_addr, stun_task) = fake_stun(reply, Arc::clone(&rounds)).await;
		let bound = punch::bind(
			std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("udp"),
			noq::EndpointConfig::default(),
			None,
			None,
			Candidates::Interfaces,
			PunchConfig {
				stun_servers: Some(Vec::new()),
				portmap: false,
				..PunchConfig::for_client()
			},
		)
		.expect("bind");
		let told = |want: Option<SocketAddr>| {
			let punch = bound.punch.clone();
			tokio::time::timeout(Duration::from_secs(5), async move {
				while punch.host_info().reflexive_v4 != want {
					sleep(Duration::from_millis(10)).await;
				}
			})
		};

		// Off from the start: nobody asked. Turned on from a thread outside
		// the runtime, as a settings change is.
		assert_eq!(bound.punch.host_info().reflexive_v4, None);
		let punch = bound.punch.clone();
		std::thread::scope(|scope| {
			stencil_thread::Builder::new("settings", stencil_thread::Qos::User)
				.spawn_scoped(scope, || punch.set_stun_servers(Some(vec![stun_addr.into()])))
				.expect("a thread");
		});
		told(Some(seen)).await.expect("asked once turned on");

		bound.punch.set_stun_servers(Some(Vec::new()));
		told(None).await.expect("forgotten once turned off");
		let asked = rounds.load(Ordering::SeqCst);
		bound.punch.refresh();
		sleep(REFRESH_FLOOR + Duration::from_millis(300)).await;
		assert_eq!(rounds.load(Ordering::SeqCst), asked, "asked while off");
		assert_eq!(bound.punch.host_info().reflexive_v4, None);

		bound.punch.stop();
		stun_task.abort();
	}

	#[tokio::test]
	async fn refresh_triggers_round_and_coalesces_bursts() {
		use std::sync::atomic::{AtomicUsize, Ordering};

		let first = addr("198.51.100.1:5000");
		let second = addr("198.51.100.2:6000");
		let reply = Arc::new(Mutex::new(Some(first)));
		let rounds = Arc::new(AtomicUsize::new(0));
		let (stun_addr, stun_task) = fake_stun(Arc::clone(&reply), Arc::clone(&rounds)).await;

		let bound = punch::bind(
			std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("udp"),
			noq::EndpointConfig::default(),
			None,
			None,
			Candidates::Interfaces,
			PunchConfig {
				stun_servers: Some(vec![stun_addr.into()]),
				portmap: false,
				..PunchConfig::for_client()
			},
		)
		.expect("bind");

		tokio::time::timeout(Duration::from_secs(5), async {
			while bound.punch.host_info().reflexive_v4 != Some(first) {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("initial discovery");
		assert_eq!(rounds.load(Ordering::SeqCst), 1);

		// A burst of refresh calls coalesces into a single new round after
		// the refresh floor and never resets `ready`.
		*reply.lock() = Some(second);
		let ready = bound.punch.shared.ready.subscribe();
		for _ in 0..10 {
			bound.punch.refresh();
		}
		assert!(*ready.borrow());

		tokio::time::timeout(Duration::from_secs(5), async {
			while bound.punch.host_info().reflexive_v4 != Some(second) {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("refresh updated reflexive address");
		sleep(REFRESH_FLOOR + Duration::from_millis(150)).await;
		assert_eq!(rounds.load(Ordering::SeqCst), 2);
		assert!(*ready.borrow());

		bound.punch.stop();
		stun_task.abort();
	}
}
