//! Nodes that no direct way reaches, through the Stencil relay on loopback
//! (`testing::relay`, a stand-in for the relay service): a relayed
//! connection names its peer like any other, a node the relay does not know
//! is answered at once, relayed connections outlive their links' redials and
//! the relay's restart, and a direct way that answers is preferred. An
//! upgraded node dialed by its legacy id is reached through its alias and
//! reported by both ids; a node with only a hybrid key cannot address a
//! legacy id. How fast a link and a dial get there: a dial's QUIC
//! `Initial` goes with its request for a route on a v2 relay (and waits for
//! the route on v1; a hybrid handshake takes a leg more than an Ed25519
//! one did), a
//! link to a TLS relay comes up past connections whose handshake stalls,
//! and a relay that refuses the node's proof says so to a dial.
//!
//! Run: `cargo test -p stencil-net --features testing --test relay --
//! --nocapture`.

mod support;

use std::{
	net::{Ipv4Addr, UdpSocket},
	sync::Arc,
	time::Duration,
};

use stencil_net::{
	Net, NetError, NodeKey, PathKind, PeerBook, ProtocolOpts, Way, WayError,
	direct::Candidates,
	infra::{Infra, ProxyMode},
	punch::{self, PunchConfig},
	relay::{RelayError, RelayIdentity, RelayLink, RelayTarget, Relaying, Stages},
	testing::{
		AllowAll, StaticBook,
		relay::{Behaviour, LoopbackRelay, Slow, Stalls},
		shim::{Fault, Shim},
	},
	tls::{self, ClientAuth, TlsOpts},
};
use tokio::time::{Instant, timeout};

use crate::support::{BENCH, LOOPBACK, WAIT, measure, ms};

/// An upgraded node (a hybrid key, and a legacy one beside it) on
/// loopback linked to `relay` (no proxy), dialing by `book`.
fn node(relay: &LoopbackRelay, book: impl PeerBook) -> Net {
	let (key, _) = support::upgraded_key();
	let mut config = support::config(key, vec![BENCH], Arc::new(book), Arc::new(AllowAll), LOOPBACK);
	config.infra = Infra { relay: Some(RelayTarget::new(relay.url())), proxy: ProxyMode::Off };
	config.candidates = Candidates::None;
	config.punch =
		PunchConfig { stun_servers: Some(Vec::new()), portmap: false, ..PunchConfig::for_server() };
	Net::bind(config).expect("the node binds")
}

/// Waits until `count` nodes hold links to `relay`.
async fn linked(relay: &LoopbackRelay, count: usize) {
	let deadline = Instant::now() + WAIT;
	while relay.links() < count {
		assert!(Instant::now() < deadline, "{count} nodes link to the relay in time");
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

/// A dialer endpoint (node `key`) linked to `relay` as a raw node, not a
/// runtime: what Tern's client binds.
fn raw_dialer(relay: &LoopbackRelay, key: &NodeKey) -> punch::Bound {
	let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a socket");
	let relaying = Relaying {
		identity:   RelayIdentity::of(key).with_legacy_until(u64::MAX),
		target:     relay.target(),
		proxy:      ProxyMode::Off,
		user_agent: None,
	};
	let punch =
		PunchConfig { stun_servers: Some(Vec::new()), portmap: false, ..PunchConfig::for_client() };
	punch::bind(
		socket,
		noq::EndpointConfig::default(),
		None,
		Some(relaying),
		Candidates::None,
		punch,
	)
	.expect("an endpoint")
}

/// Waits until `link` is up.
async fn up(link: &RelayLink) {
	timeout(WAIT, async {
		while !link.is_up() {
			tokio::time::sleep(Duration::from_millis(2)).await;
		}
	})
	.await
	.expect("the link comes up");
}

/// The node TLS settings the raw dialer uses.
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

/// How late a slow relay's frames reach the dialer.
const SLOW: Duration = Duration::from_millis(200);

/// A raw dialer's handshake with a serving node through a relay whose
/// frames reach the dialer [`SLOW`] late, once its link is up: how long
/// the handshake took from the dial, and the dial's stages. Both are
/// upgraded nodes: on a relay older than v4 they talk by their legacy ids
/// (an Ed25519 handshake), on v4 by their hybrid ids.
async fn slow_dial(behaviour: Behaviour) -> (Duration, Stages) {
	let legacy = behaviour.v1_only || behaviour.v2_only || behaviour.v3_only;
	let (key, key_legacy) = support::upgraded_key();
	let slow = Some(Slow { node: if legacy { key_legacy } else { key.id() }, by: SLOW });
	let relay = LoopbackRelay::with(Behaviour { slow, legacy_until: u64::MAX, ..behaviour })
		.await
		.expect("the relay starts");
	let b = node(&relay, StaticBook::default());
	let target = if legacy {
		b.legacy_id().expect("an upgraded node")
	} else {
		b.id()
	};
	support::serve(b.listen(BENCH, ProtocolOpts::default()).expect("listen"));
	let bound = raw_dialer(&relay, &key);
	let link = bound.link.clone().expect("a relay link");
	linked(&relay, 2).await;
	up(&link).await;
	let config =
		tls::node_client_config(&key, Some(target), Arc::default(), &opts(), None).expect("a config");
	let start = Instant::now();
	let reaching = link.reaching(target, WAIT).await.expect("a way to b");
	let connecting = bound
		.endpoint
		.connect_with(config, reaching.addr(), "stencil-node")
		.expect("a dial");
	let quic = tokio::select! {
		quic = timeout(WAIT, connecting) => quic.expect("the handshake ends").expect("the handshake"),
		refused = reaching.refusal() => panic!("the relay refused the dial: {refused}"),
	};
	let took = start.elapsed();
	let stages = link.stages(target);
	quic.close(0u32.into(), b"done");
	(took, stages)
}

/// On v2 and later the QUIC `Initial` goes with its request for a route:
/// with the relay's answers [`SLOW`] late, the handshake needs two slow
/// legs, not three (the route's, then the handshake's two). Two, not one:
/// nodes of this release offer the hybrid scheme, so even dialed by its
/// legacy id an upgraded server presents its hybrid certificate, a flight
/// over QUIC's anti-amplification budget that waits for a round trip of
/// the client's.
async fn initial_before_route(behaviour: Behaviour, metric: &str) {
	let (took, stages) = slow_dial(behaviour).await;
	measure(metric, ms(took));
	let (Some(sent), Some(routed)) = (stages.sent, stages.routed) else {
		panic!("the dial sent and was routed: {stages:?}");
	};
	assert!(sent < routed, "the Initial left before the route arrived: {stages:?}");
	assert!(took < SLOW * 2 + SLOW / 2, "two slow legs, not three: {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dial_on_a_v2_relay_sends_its_initial_before_the_route() {
	initial_before_route(
		Behaviour { v2_only: true, ..Behaviour::default() },
		"relay.slow_v2_handshake_ms",
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dial_on_a_v3_relay_sends_its_initial_before_the_route() {
	initial_before_route(
		Behaviour { v3_only: true, ..Behaviour::default() },
		"relay.slow_v3_handshake_ms",
	)
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hybrid_dial_on_a_v4_relay_sends_its_initial_before_the_route() {
	initial_before_route(Behaviour::default(), "relay.slow_v4_handshake_ms").await;
}

/// On a v1 relay a dial waits for its route, as before v2: its `Initial`
/// leaves once the route arrives, and the handshake takes the route's slow
/// leg and its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dial_on_a_v1_relay_waits_for_the_route() {
	let (took, stages) = slow_dial(Behaviour { v1_only: true, ..Behaviour::default() }).await;
	measure("relay.slow_v1_handshake_ms", ms(took));
	let (Some(sent), Some(routed)) = (stages.sent, stages.routed) else {
		panic!("the dial sent and was routed: {stages:?}");
	};
	assert!(sent >= routed, "the Initial waited for the route: {stages:?}");
	assert!(took >= SLOW * 2, "the route's leg, then the handshake's: {took:?}");
}

/// A relay that refuses the node's proof is redialed with backoff, as a
/// failed dial is, not in a loop: the first retry is after about 250 ms
/// and the next is not until about 700 ms. Its links never count as
/// welcomed, and waiting for one says the relay's reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_proof_is_redialed_with_backoff() {
	let relay = LoopbackRelay::with(Behaviour { refuse_proofs: true, ..Behaviour::default() })
		.await
		.expect("the relay starts");
	let (key, _) = support::upgraded_key();
	let bound = raw_dialer(&relay, &key);
	let link = bound.link.clone().expect("a relay link");
	let watch = Duration::from_millis(450);
	let refused = link.wait_welcomed(watch).await.expect_err("no welcome");
	assert!(matches!(refused, RelayError::Closed { .. }), "{refused:?}");
	let dials = relay.accepted();
	drop(link);
	drop(bound);
	assert!((2..=3).contains(&dials), "{dials} dials in {watch:?}");
	assert_eq!(relay.registrations(), 0);
}

/// A link to a TLS relay races its connections: the first two the relay
/// accepts stall their handshake, and the link comes up on the third
/// without waiting for them; only it registers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tls_link_comes_up_past_stalled_handshakes() {
	let stall = Duration::from_secs(5);
	let tls = Some(Stalls { first: 2, by: stall });
	let relay = LoopbackRelay::with(Behaviour { tls, ..Behaviour::default() })
		.await
		.expect("the relay starts");
	let key = NodeKey::generate_ephemeral().expect("a key");
	let start = Instant::now();
	let bound = raw_dialer(&relay, &key);
	let link = bound.link.clone().expect("a relay link");
	up(&link).await;
	let took = start.elapsed();
	measure("relay.raced_link_ms", ms(took));
	assert!(took < stall / 2, "up without the stalled connections: {took:?}");
	linked(&relay, 1).await;
	assert_eq!(relay.accepted(), 3, "the dial raced three connections");
	assert_eq!(relay.registrations(), 1, "one of them carries the link");
}

/// A server node `b` serving the bench protocol, and a client node `a`
/// whose only direct way to `b` is a shim that drops everything: `a`
/// reaches `b` through the relay alone.
struct Pair {
	relay: LoopbackRelay,
	a:     Net,
	b:     Net,
	_shim: Shim,
}

/// [`Pair`], both linked.
async fn pair() -> Pair {
	let relay = LoopbackRelay::start().await.expect("the relay starts");
	let b = node(&relay, StaticBook::default());
	support::serve(b.listen(BENCH, ProtocolOpts::default()).expect("listen"));
	let shim = Shim::start(b.local_addr().expect("b's address"))
		.await
		.expect("the shim");
	shim.set(Fault::Blackhole);
	let book = StaticBook::new([(b.id(), vec![Way::from(shim.addr())])]);
	let a = node(&relay, book);
	linked(&relay, 2).await;
	Pair { relay, a, b, _shim: shim }
}

/// A node whose direct way is black-holed is reached through the relay:
/// the connection is relayed on both ends, names each peer, carries an
/// echo and a megabyte, and the relay registered each node once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_no_direct_way_reaches_is_reached_through_the_relay() {
	let Pair { relay, a, b, _shim } = pair().await;
	let start = Instant::now();
	let conn = timeout(WAIT, a.connect(b.id(), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	measure("relay.cold_connect_ms", ms(start.elapsed()));
	assert_eq!(conn.path(), PathKind::Relayed);
	assert_eq!(conn.peer().way, Way::Relay);
	assert_eq!(conn.peer().node, b.id());
	assert_eq!(conn.peer().addr, None, "a relayed peer has no address worth showing");
	let echo = support::echo(&conn).await;
	measure("relay.echo_ms", ms(echo));
	let stream = conn.open_stream().await.expect("a stream");
	let (sent, took) = timeout(WAIT, support::sink(stream.send, stream.recv, 1 << 20, None))
		.await
		.expect("the megabyte arrives");
	assert_eq!(sent, 1 << 20);
	measure("relay.megabyte_mbit", support::mbit(sent, took));
	let on_b = b
		.connections()
		.into_iter()
		.find(|info| info.peer.node == a.id())
		.expect("b holds the connection from a");
	assert_eq!(on_b.peer.path, PathKind::Relayed);
	assert_eq!(on_b.peer.way, Way::Relay);
	assert_eq!(relay.registrations(), 2, "each node registered once, by challenge");
}

/// A node with no link to the relay is answered at once: the dial fails
/// with the relay's `NoPeer`, well inside the race's patience.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_the_relay_does_not_know_is_answered_at_once() {
	let relay = LoopbackRelay::start().await.expect("the relay starts");
	let a = node(&relay, StaticBook::default());
	linked(&relay, 1).await;
	let absent = NodeKey::generate_ephemeral().expect("key").id();
	let start = Instant::now();
	let failed = timeout(WAIT, a.connect(absent, BENCH))
		.await
		.expect("the connect ends")
		.expect_err("nobody is there");
	let took = start.elapsed();
	measure("relay.no_peer_ms", ms(took));
	let NetError::Unreachable { tried } = failed else {
		panic!("unreachable, not {failed:?}");
	};
	assert!(
		matches!(
			tried.as_slice(),
			[(Way::Relay, WayError::Relay(RelayError::NoPeer(peer)))] if *peer == absent
		),
		"{tried:?}"
	);
	assert!(took < Duration::from_secs(1), "answered at once: {took:?}");
}

/// A relayed connection outlives its relay links: the client's link is cut
/// and redialed, then the relay restarts and every link is redialed, and
/// the same connection still echoes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relayed_connection_outlives_link_redials_and_a_relay_restart() {
	let Pair { mut relay, a, b, _shim } = pair().await;
	let conn = timeout(WAIT, a.connect(b.id(), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	let id = conn.stable_id();
	support::echo(&conn).await;

	assert!(relay.disconnect(&a.id()), "a had a link");
	let start = Instant::now();
	timeout(WAIT, support::echo(&conn))
		.await
		.expect("an echo after a's link is redialed");
	measure("relay.redial_echo_ms", ms(start.elapsed()));

	relay.restart().await.expect("the relay restarts");
	linked(&relay, 2).await;
	let start = Instant::now();
	timeout(WAIT, support::echo(&conn))
		.await
		.expect("an echo after the relay restarted");
	measure("relay.restart_echo_ms", ms(start.elapsed()));
	assert_eq!(conn.stable_id(), id, "the same connection");
	assert!(conn.close_reason().is_none(), "never lost");
}

/// A direct way that answers wins over the relay, which is raced last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_way_that_answers_beats_the_relay() {
	let relay = LoopbackRelay::start().await.expect("the relay starts");
	let b = node(&relay, StaticBook::default());
	support::serve(b.listen(BENCH, ProtocolOpts::default()).expect("listen"));
	let book = StaticBook::new([(b.id(), vec![Way::from(b.local_addr().expect("address"))])]);
	let a = node(&relay, book);
	linked(&relay, 2).await;
	let conn = timeout(WAIT, a.connect(b.id(), BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	assert_eq!(conn.path(), PathKind::Direct);
	assert!(matches!(conn.peer().way, Way::Direct { .. }));
	a.shutdown().await;
	b.shutdown().await;
}

/// A node dialing an upgraded node by its legacy id (as a pin from before
/// the hybrid keys names it) reaches its hybrid key through the alias in
/// its certificate: the connection names the peer by its hybrid id and the
/// legacy one, on both ends. A node with only a hybrid key has no id the
/// relay could name it by to an Ed25519 one: the relay answers `NoPeer`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgraded_node_dialed_by_its_legacy_id_is_reported_by_both_ids() {
	let relay = LoopbackRelay::with(Behaviour { legacy_until: u64::MAX, ..Behaviour::default() })
		.await
		.expect("the relay starts");
	let b = node(&relay, StaticBook::default());
	support::serve(b.listen(BENCH, ProtocolOpts::default()).expect("listen"));
	let b_legacy = b.legacy_id().expect("an upgraded node");
	let a = node(&relay, StaticBook::new([(b_legacy, vec![Way::Relay])]));
	linked(&relay, 2).await;
	let conn = timeout(WAIT, a.connect(b_legacy, BENCH))
		.await
		.expect("the connect ends")
		.expect("connect");
	assert_eq!((conn.peer().node, conn.peer().alias), (b.id(), Some(b_legacy)));
	support::echo(&conn).await;
	let on_b = b
		.connections()
		.into_iter()
		.find(|info| info.peer.node == a.id())
		.expect("b holds the connection from a");
	assert_eq!(on_b.peer.alias, a.legacy_id(), "a came by its alias");

	let key = NodeKey::generate_ephemeral().expect("a key");
	let mut config = support::config(
		key,
		vec![BENCH],
		Arc::new(StaticBook::new([(b_legacy, vec![Way::Relay])])),
		Arc::new(AllowAll),
		LOOPBACK,
	);
	config.infra = Infra { relay: Some(RelayTarget::new(relay.url())), proxy: ProxyMode::Off };
	config.candidates = Candidates::None;
	let hybrid_only = Net::bind(config).expect("the node binds");
	linked(&relay, 3).await;
	let failed = timeout(WAIT, hybrid_only.connect(b_legacy, BENCH))
		.await
		.expect("the connect ends")
		.expect_err("no id to be named by");
	let NetError::Unreachable { tried } = failed else {
		panic!("unreachable, not {failed:?}");
	};
	assert!(
		matches!(
			tried.as_slice(),
			[(Way::Relay, WayError::Relay(RelayError::NoPeer(peer)))] if *peer == b_legacy
		),
		"{tried:?}"
	);
}
