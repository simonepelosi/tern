//! The pre-authentication gate in front of every connection a server
//! accepts, directly or through the relay.
//!
//! Before a connection proves who is behind it, it costs the server a
//! handshake and some memory, so the gate bounds what it can cost:
//! - a source the failed-authentication [`Limiter`] blocks is refused before
//!   its handshake ([`Gate::accept`]; a relayed peer counts by its synthetic
//!   address, which stands for one node);
//! - at most [`GateOpts::max_pending`] connections are between their first
//!   packet and the end of their pre-authentication at once, the others are
//!   refused, and so is what a refused dial sent besides: its hello takes two
//!   datagrams, and one that arrives after the refusal would pass for a dial of
//!   its own and hold a slot for a handshake that never completes;
//! - one absolute deadline, [`GateOpts::pre_auth`], covers the handshake and
//!   the application's authentication, its denial included; a connection past
//!   it is closed `1 too slow` and counted as a failure ([`Gate::preauth`]).
//!
//! The gate also keeps the authenticated connections ([`Gate::track`]), so
//! a stopping server can tell each that it will be back ([`Gate::stop`]).

use std::{
	collections::{HashMap, VecDeque},
	fmt, io,
	net::{IpAddr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::{
	Conn, close,
	limit::{Limiter, Source},
	live, relay,
};

/// How long a stopping server waits for its closes to go out: what the
/// embedding application passes to [`Gate::stop`] (and may give its
/// runtime's shutdown).
pub const STOP_GRACE: Duration = Duration::from_secs(1);
/// How many refused dials the gate remembers ([`Gate::refuse`]): the rest of
/// a dial's hello arrives right behind its first datagram, so only a flood
/// pushes one out sooner.
const REFUSED: usize = 256;

/// The gate's bounds, chosen by the embedding application when it makes
/// its [`Gate`]; [`Default`] is what a server facing the internet wants.
#[derive(Clone, Copy, Debug)]
pub struct GateOpts {
	/// Connections at once between their first packet and the end of their
	/// pre-authentication; one more is refused. Default 64.
	pub max_pending: usize,
	/// How long a connection may take from its first packet until it is
	/// authenticated or has heard it is denied: the application's own
	/// authentication timeout, [`deny_delay`](Self::deny_delay) and room
	/// for the TLS handshake and the denial. Past it the connection is
	/// closed, whatever it is waiting for, and its slot freed. Default 15 s.
	pub pre_auth:    Duration,
	/// How long a failed attempt waits before it hears it is denied, so
	/// every cause sounds the same ([`Gate::deny_delay`]). Default 1 s.
	pub deny_delay:  Duration,
}

impl Default for GateOpts {
	fn default() -> Self {
		Self {
			max_pending: 64,
			pre_auth:    Duration::from_secs(15),
			deny_delay:  Duration::from_secs(1),
		}
	}
}

/// A connection before its handshake: what the accept loop hands the
/// embedding application, which passes it to [`Gate::preauth`].
pub struct Arriving {
	/// The connection.
	incoming: noq::Incoming,
	/// Who it is from, as far as known before the handshake.
	peer:     PeerAddr,
}

impl From<noq::Incoming> for Arriving {
	/// A connection an endpoint accepted outside [`Gate::accept`] (a test's
	/// own accept loop).
	fn from(incoming: noq::Incoming) -> Self {
		let peer = PeerAddr { remote: incoming.remote_address(), local: incoming.local_ip() };
		Self { incoming, peer }
	}
}

impl Arriving {
	/// Turns it away without a handshake.
	pub fn refuse(self) {
		self.incoming.refuse();
	}

	/// Who it is from, as far as known before the handshake.
	pub const fn peer(&self) -> PeerAddr {
		self.peer
	}
}

/// Who a connection to the server's endpoint is from, straight or through
/// the relay: for the log, the limiter and the embedding application's
/// records of who connected from where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerAddr {
	/// The client's address (a relayed client's synthetic one,
	/// [`relay::is_relayed`]).
	pub remote: SocketAddr,
	/// This host's address it reached, when the platform says.
	pub local:  Option<IpAddr>,
}

impl PeerAddr {
	/// Whether it came through the Stencil relay.
	pub fn relayed(&self) -> bool {
		relay::is_relayed(self.remote)
	}

	/// How it reached this host, for the log: `UDP` or `relay`.
	pub fn transport(&self) -> &'static str {
		if self.relayed() { "relay" } else { "UDP" }
	}

	/// What its failures count against: its address (a relayed peer's
	/// synthetic address stands for its node, [`crate::limit::network`]).
	pub const fn source(&self) -> Source {
		Source::Ip(self.remote.ip())
	}

	/// Where it came from, for an identity hop or login record: the
	/// address, or `relay` (a relayed client's address is the relay's
	/// business, not this host's).
	pub fn origin(&self) -> String {
		if self.relayed() {
			String::from("relay")
		} else {
			self.remote.ip().to_canonical().to_string()
		}
	}
}

impl fmt::Display for PeerAddr {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if self.relayed() {
			write!(f, "{} (through the relay)", self.remote)
		} else {
			write!(f, "{}", self.remote)
		}
	}
}

/// A connection through [`Gate::preauth`]: authenticated by the embedding
/// application, which goes on to serve it.
pub struct Admitted<T> {
	/// The connection.
	pub conn:  Conn,
	/// Whom it is from.
	pub peer:  PeerAddr,
	/// What the application's authentication returned.
	pub value: T,
}

/// Why a connection did not get through [`Gate::preauth`]: what the
/// embedding application logs, if anything.
///
/// The gate has closed or refused
/// the connection already, except after [`Auth`](Self::Auth), which the
/// application's authentication handles itself.
pub enum PreAuthError<E> {
	/// Every pending slot is taken: refused without a handshake.
	Refused,
	/// The QUIC/TLS handshake failed.
	Handshake {
		/// Whom it was from, as known before the handshake.
		peer:  PeerAddr,
		/// Why it failed.
		error: noq::ConnectionError,
	},
	/// The application's authentication failed.
	Auth(E),
	/// [`GateOpts::pre_auth`] passed first: counted as a failure, and the
	/// connection (if its handshake got that far) closed `1 too slow`.
	TimedOut {
		/// Whom it is from, as far as known.
		peer: PeerAddr,
	},
}

/// The pre-authentication gate of one server (see the [module docs](self)):
/// made once by the embedding application, shared by its accept loops and
/// every connection's task.
pub struct Gate {
	/// Failed attempts by source.
	limiter:    Mutex<Limiter>,
	/// Bounds connections in pre-authentication.
	pending:    Semaphore,
	/// [`GateOpts::pre_auth`].
	pre_auth:   Duration,
	/// [`GateOpts::deny_delay`].
	deny_delay: Duration,
	/// The dials refused last, oldest first, by the connection id each one's
	/// first packets carry: at most [`REFUSED`].
	refused:    Mutex<VecDeque<noq::ConnectionId>>,
	/// Authenticated connections, to close when the server stops.
	live:       Mutex<HashMap<u64, Conn>>,
	/// The next key in `live`.
	next:       AtomicU64,
}

impl Gate {
	/// A gate with `opts`' bounds and no failures counted.
	pub fn new(opts: GateOpts) -> Arc<Self> {
		Arc::new(Self {
			limiter:    Mutex::new(Limiter::default()),
			pending:    Semaphore::new(opts.max_pending),
			pre_auth:   opts.pre_auth,
			deny_delay: opts.deny_delay,
			refused:    Mutex::default(),
			live:       Mutex::new(HashMap::new()),
			next:       AtomicU64::new(0),
		})
	}

	/// [`GateOpts::deny_delay`]: how long the application's authentication
	/// waits, once it failed, before it says "denied".
	pub const fn deny_delay(&self) -> Duration {
		self.deny_delay
	}

	/// Hands each connection `endpoint` accepts to `on`, refusing
	/// rate-limited sources and the rest of dials already refused, until the
	/// endpoint closes. `on` runs on the loop: it spawns the connection's task
	/// (under the application's own tracing span), which calls
	/// [`Gate::preauth`].
	pub async fn accept(&self, endpoint: &noq::Endpoint, on: impl Fn(Arriving)) {
		while let Some(incoming) = endpoint.accept().await {
			let peer = incoming.remote_address();
			let blocked = self
				.limiter
				.lock()
				.blocked(peer.ip().into(), Instant::now());
			if blocked || self.refused.lock().contains(&incoming.orig_dst_cid()) {
				self.refuse(incoming);
				continue;
			}
			on(Arriving::from(incoming));
		}
	}

	/// Refuses `incoming`, and whatever else arrives of the same dial.
	fn refuse(&self, incoming: noq::Incoming) {
		let dial = incoming.orig_dst_cid();
		{
			let mut refused = self.refused.lock();
			if !refused.contains(&dial) {
				if refused.len() == REFUSED {
					refused.pop_front();
				}
				refused.push_back(dial);
			}
		}
		incoming.refuse();
	}

	/// Takes `arriving` through pre-authentication: a pending slot (none
	/// free: refused), the handshake, then `auth` (the application's
	/// authentication on the connection), all under
	/// [`GateOpts::pre_auth`]. The slot is freed when
	/// this returns, before the connection is served. A failed `auth` is
	/// the application's to count ([`Gate::failed`]) and to answer; a
	/// successful one, to forget ([`Gate::succeeded`]).
	pub async fn preauth<T, E, F, Fut>(
		&self,
		arriving: Arriving,
		auth: F,
	) -> Result<Admitted<T>, PreAuthError<E>>
	where
		F: FnOnce(Conn, PeerAddr) -> Fut,
		Fut: Future<Output = Result<T, E>>,
	{
		let Ok(permit) = self.pending.try_acquire() else {
			self.refuse(arriving.incoming);
			return Err(PreAuthError::Refused);
		};
		let mut held = None;
		let peer = arriving.peer();
		let admitted =
			tokio::time::timeout(self.pre_auth, self.admit(arriving, &mut held, auth)).await;
		drop(permit);
		if let Ok(admitted) = admitted {
			admitted
		} else {
			self.failed(&peer);
			if let Some(conn) = held {
				conn.close(close::DENIED, b"too slow");
			}
			Err(PreAuthError::TimedOut { peer })
		}
	}

	/// The part of [`Gate::preauth`] under its deadline. `held` gets the
	/// connection as soon as there is one, so the caller can close it when
	/// the deadline cuts this short.
	async fn admit<T, E, F, Fut>(
		&self,
		arriving: Arriving,
		held: &mut Option<Conn>,
		auth: F,
	) -> Result<Admitted<T>, PreAuthError<E>>
	where
		F: FnOnce(Conn, PeerAddr) -> Fut,
		Fut: Future<Output = Result<T, E>>,
	{
		let Arriving { incoming, peer } = arriving;
		let conn = match incoming.await {
			Ok(quic) => Conn::from(quic),
			Err(error) => return Err(PreAuthError::Handshake { peer, error }),
		};
		// An address is not the client's to choose: the line needs no
		// sanitizing.
		tracing::debug!(peer = %peer, "remote connection accepted");
		*held = Some(conn.clone());
		match auth(conn.clone(), peer).await {
			Ok(value) => Ok(Admitted { conn, peer, value }),
			Err(error) => Err(PreAuthError::Auth(error)),
		}
	}

	/// Counts a failed attempt from `peer`.
	pub fn failed(&self, peer: &PeerAddr) {
		self.limiter.lock().fail(peer.source(), Instant::now());
	}

	/// Forgets the failures of `peer`'s source: it authenticated.
	pub fn succeeded(&self, peer: &PeerAddr) {
		self.limiter.lock().succeed(peer.source());
	}

	/// Counts a failed attempt against `source` itself rather than the
	/// address a connection came from: the node runtime counts a refused
	/// node by its id, as peers behind one NAT (or on one loopback) share an
	/// address.
	pub fn fail_source(&self, source: Source) {
		self.limiter.lock().fail(source, Instant::now());
	}

	/// Whether the limiter refuses `source` now ([`Gate::fail_source`]'s
	/// count, or the global budget spent): the node runtime asks before it
	/// consults its admission.
	pub fn blocked_source(&self, source: Source) -> bool {
		self.limiter.lock().blocked(source, Instant::now())
	}

	/// Forgets `source`'s failures: the node runtime delivered one of its
	/// connections.
	pub fn succeed_source(&self, source: Source) {
		self.limiter.lock().succeed(source);
	}

	/// Keeps `conn` among the live connections until the guard drops.
	pub fn track(self: &Arc<Self>, conn: &Conn) -> Tracked {
		let key = self.next.fetch_add(1, Ordering::Relaxed);
		self.live.lock().insert(key, conn.clone());
		Tracked { gate: Arc::clone(self), key }
	}

	/// Closes every live connection, and `endpoint`, saying
	/// [`close::RESTARTING`] (clients reconnect at once), and waits up to
	/// `grace` for the closes to go out: a stopping server's last act.
	pub async fn stop(&self, endpoint: &noq::Endpoint, grace: Duration) {
		let live: Vec<Conn> = self.live.lock().drain().map(|(_, conn)| conn).collect();
		for conn in live {
			conn.close(close::RESTARTING, b"restarting");
		}
		endpoint.close(close::RESTARTING.into(), b"restarting");
		let _ = tokio::time::timeout(grace, endpoint.wait_idle()).await;
	}
}

/// A connection among [`Gate::track`]'s live ones while it lives.
pub struct Tracked {
	/// Whose.
	gate: Arc<Gate>,
	/// Its key.
	key:  u64,
}

impl Drop for Tracked {
	fn drop(&mut self) {
		self.gate.live.lock().remove(&self.key);
	}
}

/// The server endpoint, its link to the relay with `relaying`, and its
/// direct paths advertising `candidates`.
///
/// On `listen`, else on `default_port` of every address (IPv6 dual-stack,
/// IPv4 when that fails); the relay link reaches the server for clients no
/// direct way reaches, and their connections then move to a direct path
/// where one answers ([`crate::punch::bind`]).
///
/// # Errors
/// The address cannot be bound (in use, not this host's), or the relay's
/// URL or certificate is unusable.
pub fn bind_dual_stack(
	config: noq::ServerConfig,
	listen: Option<SocketAddr>,
	default_port: u16,
	relaying: Option<relay::Relaying>,
	candidates: crate::direct::Candidates,
	punch: crate::punch::PunchConfig,
) -> io::Result<crate::punch::Bound> {
	let socket = match listen {
		Some(addr) => live::bind_udp(addr)?,
		None => live::bind_udp(SocketAddr::from(([0u16; 8], default_port)))
			.or_else(|_| live::bind_udp(SocketAddr::from(([0u8; 4], default_port))))?,
	};
	crate::punch::bind(
		socket,
		crate::tls::endpoint_config(),
		Some(config),
		relaying,
		candidates,
		punch,
	)
}

#[cfg(test)]
mod tests {
	use tokio::{net::UdpSocket, sync::mpsc};

	use super::*;
	use crate::{
		NodeKey, limit,
		tls::{self, TlsOpts},
	};

	/// The server name clients dial (the pinned key is what is checked).
	const NAME: &str = "stencil-node";

	/// Every test endpoint's protocol options.
	fn opts() -> TlsOpts {
		TlsOpts {
			alpns:           vec![b"test".as_slice()],
			idle:            Duration::from_secs(30),
			bidi:            2,
			uni:             0,
			early_data:      false,
			client_auth:     tls::ClientAuth::Off,
			max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
			congestion:      tls::Congestion::Cubic,
			legacy_until:    u64::MAX,
		}
	}

	/// A server endpoint on loopback with a fresh key, a client endpoint,
	/// and a client configuration trusting that key.
	fn endpoints() -> (noq::Endpoint, noq::Endpoint, noq::ClientConfig) {
		let key = NodeKey::generate_ephemeral().expect("key");
		let config = tls::server_config(&key, &opts()).expect("server config");
		let server =
			noq::Endpoint::server(config, SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
		let client = noq::Endpoint::client(SocketAddr::from(([127, 0, 0, 1], 0))).expect("client");
		let trusted = vec![key.fingerprint().to_owned()];
		let trusting = tls::client_config(trusted, Arc::default(), &opts()).expect("client config");
		(server, client, trusting)
	}

	/// A connection from `client` to `addr`, through its handshake.
	async fn dial(
		client: &noq::Endpoint,
		config: &noq::ClientConfig,
		addr: SocketAddr,
	) -> Result<noq::Connection, noq::ConnectionError> {
		client
			.connect_with(config.clone(), addr, NAME)
			.expect("connect")
			.await
	}

	/// Whether `error` is the server refusing the connection.
	fn refused(error: &noq::ConnectionError) -> bool {
		matches!(
			error,
			noq::ConnectionError::ConnectionClosed(close)
				if close.error_code == noq::TransportErrorCode::CONNECTION_REFUSED
		)
	}

	/// What the gate made of one connection.
	struct Outcome {
		/// How long from the accept loop handing it over until
		/// [`Gate::preauth`] returned.
		took: Duration,
		/// How it ended: `admitted`, `refused`, `handshake`, `auth` or
		/// `timed out`.
		how:  &'static str,
	}

	/// Serves `endpoint` behind `gate`: each connection's authentication
	/// waits for a control stream (which the tests' clients never open, so
	/// it ends only when the client leaves), and its outcome goes to the
	/// returned channel.
	fn serve(gate: &Arc<Gate>, endpoint: noq::Endpoint) -> mpsc::UnboundedReceiver<Outcome> {
		let (tx, rx) = mpsc::unbounded_channel();
		let gate = Arc::clone(gate);
		tokio::spawn(async move {
			gate
				.accept(&endpoint, |arriving| {
					let arrived = Instant::now();
					let (gate, tx) = (Arc::clone(&gate), tx.clone());
					tokio::spawn(async move {
						let auth =
							|conn: Conn, _: PeerAddr| async move { conn.accept_bi().await.map(drop) };
						let outcome = gate.preauth(arriving, auth).await;
						let how = match outcome {
							Ok(_) => "admitted",
							Err(PreAuthError::Refused) => "refused",
							Err(PreAuthError::Handshake { .. }) => "handshake",
							Err(PreAuthError::Auth(_)) => "auth",
							Err(PreAuthError::TimedOut { .. }) => "timed out",
						};
						let _ = tx.send(Outcome { took: arrived.elapsed(), how });
					});
				})
				.await;
		});
		rx
	}

	#[tokio::test]
	async fn the_65th_concurrent_unauthenticated_connection_is_refused() {
		let (server, client, config) = endpoints();
		let addr = server.local_addr().expect("addr");
		// No slot frees by the deadline while the test runs.
		let bounds = GateOpts { pre_auth: Duration::from_secs(300), ..GateOpts::default() };
		let gate = Gate::new(bounds);
		let mut outcomes = serve(&gate, server);
		let max = GateOpts::default().max_pending;
		let mut held = Vec::new();
		for _ in 0..max {
			match dial(&client, &config, addr).await {
				Ok(conn) => held.push(conn),
				Err(error) => panic!("connection {} has no slot: {error}", held.len() + 1),
			}
		}
		let index = held.len() + 1;
		match dial(&client, &config, addr).await {
			Ok(_) => panic!("connection {index} got a slot"),
			Err(error) => assert!(refused(&error), "{error}"),
		}
		let outcome = outcomes.recv().await.expect("an outcome");
		assert_eq!(outcome.how, "refused");
		println!("MEASURE gate.pending_admitted={max} gate.refused_index={index}");
		assert_eq!((max, index), (64, 65));

		// One leaves: its slot frees, and the next connection gets it.
		held.pop().expect("a connection").close(0u32.into(), b"bye");
		assert_eq!(outcomes.recv().await.expect("an outcome").how, "auth");
		match dial(&client, &config, addr).await {
			Ok(conn) => held.push(conn),
			Err(error) => panic!("the freed slot went unused: {error}"),
		}
	}

	/// The second datagram of a refused dial's hello, arriving once a slot is
	/// free again, is refused too: a server that took it for a new dial would
	/// hold the slot until its deadline.
	#[tokio::test]
	async fn the_rest_of_a_refused_dial_takes_no_slot() {
		let (server, client, config) = endpoints();
		let addr = server.local_addr().expect("addr");
		let gate = Gate::new(GateOpts {
			max_pending: 1,
			pre_auth: Duration::from_secs(300),
			..GateOpts::default()
		});
		let mut outcomes = serve(&gate, server);
		let held = dial(&client, &config, addr).await.expect("the only slot");

		// A dial to this test's own socket, which passes its hello on.
		let between = UdpSocket::bind("127.0.0.1:0").await.expect("a socket");
		let _dialing = client
			.connect_with(config.clone(), between.local_addr().expect("addr"), NAME)
			.expect("connect");
		let mut buf = [0; 2048];
		let mut hello = Vec::new();
		while hello.len() < 2 {
			let (len, _) = between.recv_from(&mut buf).await.expect("the hello");
			hello.push(buf[..len].to_vec());
		}
		between.send_to(&hello[0], addr).await.expect("send");
		assert_eq!(outcomes.recv().await.expect("an outcome").how, "refused");

		held.close(0u32.into(), b"bye");
		assert_eq!(outcomes.recv().await.expect("an outcome").how, "auth");
		between.send_to(&hello[1], addr).await.expect("send");
		// Two answers from the server: one refusal for each datagram.
		for _ in 0..2 {
			while between.recv_from(&mut buf).await.expect("an answer").1 != addr {}
		}
		assert!(outcomes.try_recv().is_err(), "the rest of the hello passed for a dial");
		dial(&client, &config, addr)
			.await
			.expect("the slot is free");
	}

	#[tokio::test]
	async fn a_stalled_handshake_is_closed_at_the_pre_auth_deadline() {
		let (server, client, config) = endpoints();
		let addr = server.local_addr().expect("addr");
		let deadline = Duration::from_millis(300);
		let gate = Gate::new(GateOpts { pre_auth: deadline, ..GateOpts::default() });
		let mut outcomes = serve(&gate, server);
		let start = Instant::now();
		let conn = dial(&client, &config, addr).await.expect("handshake");
		let closed = conn.closed().await;
		let seen = start.elapsed();
		let outcome = outcomes.recv().await.expect("an outcome");
		let ms = |d: Duration| d.as_secs_f64() * 1000.0;
		println!(
			"MEASURE gate.preauth_close_ms={:.1} gate.preauth_close_client_ms={:.1}",
			ms(outcome.took),
			ms(seen)
		);
		assert_eq!(outcome.how, "timed out");
		let noq::ConnectionError::ApplicationClosed(close) = &closed else {
			panic!("not closed by the server: {closed}");
		};
		assert_eq!(
			(close.error_code, &close.reason[..]),
			(noq::VarInt::from_u32(1), &b"too slow"[..])
		);
		let bound = Duration::from_millis(100);
		assert!(outcome.took.abs_diff(deadline) <= bound, "server closed after {:?}", outcome.took);
		assert!(seen.abs_diff(deadline) <= bound, "client saw the close after {seen:?}");
	}

	#[tokio::test]
	async fn timed_out_handshakes_count_until_their_address_is_refused_before_the_handshake() {
		let (server, client, config) = endpoints();
		let addr = server.local_addr().expect("addr");
		let deadline = Duration::from_millis(80);
		let gate = Gate::new(GateOpts { pre_auth: deadline, ..GateOpts::default() });
		let mut outcomes = serve(&gate, server);
		for _ in 0..limit::MAX_FAILURES {
			let conn = dial(&client, &config, addr).await.expect("handshake");
			let closed = conn.closed().await;
			let slow = matches!(
				&closed,
				noq::ConnectionError::ApplicationClosed(c) if c.reason[..] == b"too slow"[..]
			);
			assert!(slow, "{closed}");
			let outcome = outcomes.recv().await.expect("an outcome");
			let ms = outcome.took.as_secs_f64() * 1000.0;
			println!("MEASURE gate.short_preauth_close_ms={ms:.1}");
			assert_eq!(outcome.how, "timed out");
			assert!(outcome.took >= deadline, "closed early, after {:?}", outcome.took);
		}
		match dial(&client, &config, addr).await {
			Ok(_) => panic!("a blocked address got a handshake"),
			Err(error) => assert!(refused(&error), "{error}"),
		}
		// Refused by the accept loop: no pre-authentication began for it.
		assert!(outcomes.try_recv().is_err(), "the accept loop let it through");
	}
}
