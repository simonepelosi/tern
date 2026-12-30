//! Connections made through the relay move to a direct path once one
//! answers, in place (`stencil_net::direct`): two nodes that know each
//! other only by id end up direct with their streams running; with no
//! direct path they stay relayed; a peer without multipath keeps its one
//! path; with two direct paths both ends settle on the dialer's pick; and
//! a host probes no address for a client it has not authorised.
//!
//! The relay is a v2 one (no punch signaling, so a connection starts
//! relayed), which names only Ed25519 ids: the nodes are upgraded ones,
//! with a legacy key beside their hybrid key, and dial each other by their
//! legacy ids, as nodes from before the hybrid keys reach them until the
//! cutoff.
//!
//! The direct path runs through a shim (`testing::shim`) the test opens
//! and black-holes at will; each node advertises the shim (or a port that
//! answers nothing) as its candidate, since nodes on loopback advertise
//! none by themselves.
//!
//! Run: `cargo test -p stencil-net --features testing --test direct --
//! --nocapture`.

mod support;

use std::{
	net::{Ipv4Addr, SocketAddr, UdpSocket},
	sync::Arc,
	time::Duration,
};

use parking_lot::Mutex;
use stencil_net::{
	Conn, Net, NodeId, NodeKey, PathKind, PeerBook, PeerEventKind, ProtocolOpts,
	direct::Candidates,
	infra::{Infra, ProxyMode},
	live,
	punch::{self, PunchConfig},
	relay::{RelayIdentity, RelayTarget, Relaying},
	testing::{
		AllowAll, StaticBook,
		relay::{Behaviour, LoopbackRelay},
		shim::{Fault, Shim},
	},
	tls::{self, ClientAuth, TlsOpts},
};
use tokio::time::{Instant, timeout};

use crate::support::{BENCH, ECHO, WAIT, measure, ms};

/// How long a connection may take to move to a direct path once one
/// answers: the dialer probes every 5 s while relayed, and a round's
/// probes go out within a second.
const UPGRADE: Duration = Duration::from_secs(12);

/// A UDP port that takes datagrams and answers none: a candidate nothing
/// answers at. Kept open for the test's life.
fn nowhere() -> (UdpSocket, SocketAddr) {
	let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a port");
	let addr = socket.local_addr().expect("its address");
	(socket, addr)
}

/// A free loopback UDP port (taken and given back: the node binds it next).
fn free_port() -> SocketAddr {
	nowhere().1
}

/// A v2 relay that takes legacy registrations whatever the date.
async fn v2_relay() -> LoopbackRelay {
	LoopbackRelay::with(Behaviour { v2_only: true, legacy_until: u64::MAX, ..Behaviour::default() })
		.await
		.expect("the relay starts")
}

/// An upgraded node at `at` on loopback, linked to `relay`, advertising
/// `candidates` and dialing by an empty book: the relay is its only way to
/// anyone.
fn node(relay: &LoopbackRelay, at: SocketAddr, candidates: Candidates) -> Net {
	let (key, _) = support::upgraded_key();
	let book: Arc<dyn PeerBook> = Arc::new(StaticBook::default());
	let mut config = support::config(key, vec![BENCH], book, Arc::new(AllowAll), at);
	config.infra = Infra { relay: Some(RelayTarget::new(relay.url())), proxy: ProxyMode::Off };
	config.candidates = candidates;
	config.punch =
		PunchConfig { stun_servers: Some(Vec::new()), portmap: false, ..PunchConfig::for_server() };
	Net::bind(config).expect("the node binds")
}

/// `node`'s legacy id, which the v2 relay knows it by.
fn legacy(node: &Net) -> NodeId {
	node.legacy_id().expect("an upgraded node")
}

/// Waits until `count` nodes hold links to `relay`.
async fn linked(relay: &LoopbackRelay, count: usize) {
	timeout(WAIT, async {
		while relay.links() < count {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the nodes link to the relay");
}

/// Waits (at most `within`) until `conn` is on `kind`; how long it took.
async fn on(conn: &Conn, kind: PathKind, within: Duration) -> Duration {
	let start = Instant::now();
	let mut changes = conn.path_changes();
	timeout(within, async {
		while conn.path() != kind {
			let _ = changes.changed().await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("the connection is {kind} within {within:?}"));
	start.elapsed()
}

/// Two nodes knowing each other only by id: `b` serves the bench protocol
/// and advertises the shim in front of it; `a` advertises a port that
/// answers nothing.
struct Pair {
	relay:    LoopbackRelay,
	a:        Net,
	b:        Net,
	shim:     Shim,
	_nowhere: UdpSocket,
}

/// [`Pair`] with the shim set to `fault`, both linked.
async fn pair(fault: Fault) -> Pair {
	let relay = v2_relay().await;
	let at = free_port();
	let shim = Shim::start(at).await.expect("the shim");
	shim.set(fault);
	let b = node(&relay, at, Candidates::Fixed(vec![shim.addr()]));
	support::serve(b.listen(BENCH, ProtocolOpts::default()).expect("listen"));
	let (nowhere, sink) = nowhere();
	let a = node(&relay, support::LOOPBACK, Candidates::Fixed(vec![sink]));
	linked(&relay, 2).await;
	Pair { relay, a, b, shim, _nowhere: nowhere }
}

/// Waits until the shim dropped at least `count` datagrams toward `b`:
/// the dialer's probes went out and were lost.
async fn probed(shim: &Shim, count: u64) {
	timeout(UPGRADE, async {
		while shim.dropped().0 < count {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the dialer probes the direct candidate");
}

/// Nodes that know each other only by id connect through the relay, the
/// connection moves to the direct path on both ends with its streams
/// running and the same connection id, and the next dial goes direct at
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_known_only_by_id_moves_to_a_direct_path() {
	let Pair { relay, a, b, shim, _nowhere } = pair(Fault::Pass).await;
	let mut events = a.events();
	let conn = timeout(WAIT, a.connect(legacy(&b), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	assert_eq!(conn.peer().path, PathKind::Relayed, "made through the relay");
	let id = conn.stable_id();
	let took = on(&conn, PathKind::Direct, UPGRADE).await;
	measure("direct.upgrade_ms", ms(took));
	assert_eq!(conn.remote_addr(), Some(shim.addr()), "the direct path is the shim's");
	timeout(WAIT, async {
		while !b
			.connections()
			.iter()
			.any(|info| info.peer.node == a.id() && info.path == PathKind::Direct)
		{
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("b's end moves too");
	let echo = support::echo(&conn).await;
	measure("direct.echo_ms", ms(echo));
	let stream = conn.open_stream().await.expect("a stream");
	let (sent, took) = timeout(WAIT, support::sink(stream.send, stream.recv, 1 << 20, None))
		.await
		.expect("the megabyte arrives");
	measure("direct.megabyte_mbit", support::mbit(sent, took));
	assert_eq!(conn.stable_id(), id, "the same connection");
	assert_eq!(conn.path(), PathKind::Direct);
	timeout(WAIT, async {
		loop {
			let event = events.recv().await.expect("an event");
			if matches!(event.kind, PeerEventKind::PathChanged { path: PathKind::Direct, .. }) {
				break;
			}
		}
	})
	.await
	.expect("the move is told");

	conn.close(0, b"again");
	drop(conn);
	let again = timeout(WAIT, async {
		loop {
			let conn = a.connect(legacy(&b), BENCH).await.expect("connect again");
			if conn.close_reason().is_none() {
				break conn;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the next connect ends");
	assert_eq!(again.peer().path, PathKind::Direct, "the next dial goes direct at once");
	assert_eq!(relay.links(), 2);
	a.shutdown().await;
	b.shutdown().await;
}

/// With the direct path black-holed the connection stays on the relay,
/// after the dialer's probes went out and were lost, and carries data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_a_direct_path_stays_relayed() {
	let Pair { relay: _relay, a, b, shim, _nowhere } = pair(Fault::Blackhole).await;
	let conn = timeout(WAIT, a.connect(legacy(&b), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	// A round sends several probes to the candidate, all lost.
	probed(&shim, 3).await;
	assert_eq!(conn.path(), PathKind::Relayed);
	support::echo(&conn).await;
	assert_eq!(conn.path(), PathKind::Relayed);
	a.shutdown().await;
	b.shutdown().await;
}

/// A dialer endpoint linked to `relay` as a raw node (`key`), not a
/// runtime: what an application with its own process model binds.
fn raw_dialer(relay: &LoopbackRelay, key: &NodeKey, candidates: Candidates) -> punch::Bound {
	let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a socket");
	let relaying = Relaying {
		identity:   RelayIdentity::of(key).with_legacy_until(u64::MAX),
		target:     RelayTarget::new(relay.url()),
		proxy:      ProxyMode::Off,
		user_agent: None,
	};
	let punch =
		PunchConfig { stun_servers: Some(Vec::new()), portmap: false, ..PunchConfig::for_client() };
	punch::bind(socket, noq::EndpointConfig::default(), None, Some(relaying), candidates, punch)
		.expect("an endpoint")
}

/// The node TLS settings the raw ends use.
fn opts() -> TlsOpts {
	TlsOpts {
		alpns:           vec![BENCH],
		idle:            Duration::from_secs(30),
		bidi:            100,
		uni:             100,
		early_data:      false,
		client_auth:     ClientAuth::Optional,
		max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
		congestion:      tls::Congestion::Cubic,
		legacy_until:    u64::MAX,
	}
}

/// Dials `server` through `bound`'s relay link with `config`.
async fn dial_relayed(
	bound: &punch::Bound,
	server: NodeId,
	config: noq::ClientConfig,
) -> noq::Connection {
	let link = bound.link.as_ref().expect("a relay link");
	let addr = link
		.reach(server, WAIT)
		.await
		.expect("a route to the server");
	let connecting = bound
		.endpoint
		.connect_with(config, addr, "stencil-node")
		.expect("a dial");
	timeout(WAIT, connecting)
		.await
		.expect("the handshake ends")
		.expect("the handshake")
}

/// A dialer whose transport has no multipath (an older release) keeps
/// the one relayed path: nothing to negotiate, so no candidates are traded
/// and the connection carries on through the relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_without_multipath_keeps_its_one_relayed_path() {
	let Pair { relay, a: _a, b, shim: _shim, _nowhere } = pair(Fault::Pass).await;
	let (key, _) = support::upgraded_key();
	let bound = raw_dialer(&relay, &key, Candidates::Interfaces);
	linked(&relay, 3).await;
	let seen = Arc::new(Mutex::new(None));
	let mut config =
		tls::node_client_config(&key, Some(legacy(&b)), seen, &opts(), None).expect("a config");
	let mut older = noq::TransportConfig::default();
	older.keep_alive_interval(Some(tls::KEEP_ALIVE));
	config.transport_config(Arc::new(older));
	let quic = dial_relayed(&bound, legacy(&b), config).await;
	let conn = bound.direct.dialed(&Conn::from(quic));
	assert!(
		conn.quic().get_local_nat_traversal_addresses().is_err(),
		"no NAT traversal with a peer that has no multipath"
	);
	// The listener's ready byte, then an echo, all through the relay.
	let mut ready = conn.accept_uni().await.expect("the ready stream");
	let mut byte = [0u8];
	ready.read_exact(&mut byte).await.expect("the ready byte");
	let (mut send, mut recv) = conn.open_bi().await.expect("a stream");
	send.write_all(&[ECHO, 9]).await.expect("an echo request");
	recv.read_exact(&mut byte).await.expect("the echo");
	assert_eq!(byte, [9]);
	assert_eq!(conn.path(), PathKind::Relayed);
	b.shutdown().await;
}

/// Two direct paths, each slower one way than the other, come up in
/// another order at each end: the dialer hears back first on one, the
/// acceptor on the other. The acceptor carries the connection where the
/// dialer does, so neither end goes unheard on the path it sends on: once
/// settled the connection stays on its path, through two stall windows of
/// traffic, rather than each end closing the path it chose as silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ends_carry_a_connection_on_one_direct_path() {
	let relay = v2_relay().await;
	let at = free_port();
	let (one, two) =
		(Shim::start(at).await.expect("a shim"), Shim::start(at).await.expect("a shim"));
	// The dialer hears back on `two` first (120 ms against 135), the
	// acceptor, which validates each path once the dialer's first packet
	// arrives, on `one` (140 ms against 235). Neither round trip is a fifth
	// below the other, so no end would move on its own: ends that chose
	// apart stay apart. The narrowest margin is 15 ms, wider than a loaded CI
	// runner's jitter.
	one.set_latencies(Duration::from_millis(5), Duration::from_millis(130));
	two.set_latencies(Duration::from_millis(115), Duration::from_millis(5));
	let b = node(&relay, at, Candidates::Fixed(vec![one.addr(), two.addr()]));
	support::serve(b.listen(BENCH, ProtocolOpts::default()).expect("listen"));
	let (_nowhere, sink) = nowhere();
	let a = node(&relay, support::LOOPBACK, Candidates::Fixed(vec![sink]));
	linked(&relay, 2).await;
	let mut moves = b.events();
	let conn = timeout(WAIT, a.connect(legacy(&b), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	on(&conn, PathKind::Direct, UPGRADE).await;
	let traffic = async {
		loop {
			support::echo(&conn).await;
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	};
	let settled = async {
		tokio::time::sleep(Duration::from_millis(2_500)).await;
		let held = conn.path_changes().borrow().addr;
		while moves.try_recv().is_ok() {}
		let mut changes = conn.path_changes();
		let watched = timeout(live::STALL * 2, async {
			loop {
				tokio::select! {
					_ = changes.changed() => break Some(*changes.borrow_and_update()),
					event = moves.recv() => if let Ok(event) = event
						&& matches!(event.kind, PeerEventKind::PathChanged { .. })
					{
						panic!("the acceptor moved the settled connection: {event:?}");
					},
				}
			}
		})
		.await;
		(held, watched)
	};
	let (held, moved) = tokio::select! {
		_ = traffic => unreachable!("the traffic runs until the watch ends"),
		watched = settled => watched,
	};
	assert_eq!(moved.ok().flatten(), None, "the settled connection stays on path {held:?}");
	assert_eq!(conn.path(), PathKind::Direct);
	a.shutdown().await;
	b.shutdown().await;
}

/// An idle direct path with the relay standing by stays open on both ends
/// when the dialer relaxes its keep-alive to [`tls::POWER_SAVE_KEEP_ALIVE`]
/// (5 s): the acceptor must not close the healthy direct path after 3 s of
/// silence before the dialer's 5 s ping arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_direct_path_survives_dialer_power_save_keep_alive() {
	let Pair { relay: _relay, a, b, shim: _shim, _nowhere } = pair(Fault::Pass).await;
	let conn = timeout(WAIT, a.connect(legacy(&b), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	on(&conn, PathKind::Direct, UPGRADE).await;
	timeout(WAIT, async {
		while !b
			.connections()
			.iter()
			.any(|info| info.peer.node == a.id() && info.path == PathKind::Direct)
		{
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("acceptor moved to direct path");

	// Switch the dialer to the mobile power-save keep-alive (5 s) and send
	// one ping so the path timer rearms cleanly on the relaxed interval.
	conn.set_keep_alive_interval(Some(tls::POWER_SAVE_KEEP_ALIVE));
	conn.ping();
	tokio::time::sleep(Duration::from_millis(150)).await;

	let mut dialer_changes = conn.path_changes();
	let mut acceptor_events = b.events();
	while acceptor_events.try_recv().is_ok() {}
	let _ = dialer_changes.borrow_and_update();

	// Wait past the old 3 s STALL threshold (4.2 s): neither end may drop
	// the idle direct path back to the relay while the dialer sleeps until
	// its 5 s keep-alive.
	let observe = Duration::from_millis(4_200);
	let changed = timeout(observe, async {
		loop {
			tokio::select! {
				res = dialer_changes.changed() => {
					if res.is_ok() {
						let active = *dialer_changes.borrow_and_update();
						if active.kind != PathKind::Direct {
							return Some(format!("dialer left direct path: {active:?}"));
						}
					}
				},
				ev = acceptor_events.recv() => {
					if let Ok(event) = ev
						&& matches!(
							event.kind,
							PeerEventKind::PathChanged { path: PathKind::Relayed, .. }
						)
					{
						return Some(format!("acceptor dropped direct path: {event:?}"));
					}
				},
			}
		}
	})
	.await;
	assert!(changed.is_err(), "direct path must stay open while idle: {changed:?}");
	assert_eq!(conn.path(), PathKind::Direct);
	assert!(
		b.connections()
			.iter()
			.any(|info| info.peer.node == a.id() && info.path == PathKind::Direct),
		"acceptor must still carry the connection on the direct path"
	);
	// Confirm the direct path still carries traffic after the idle window.
	support::echo(&conn).await;
	assert_eq!(conn.path(), PathKind::Direct);
	a.shutdown().await;
	b.shutdown().await;
}
