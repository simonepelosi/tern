//! Punch signaling over loopback, with no public STUN servers or routers.
//!
//! Nodes punch by their hybrid ids (offers sealed with X448 to the key the
//! relay looks up) and, when upgraded from Ed25519 keys, by their legacy
//! ids (offers sealed with X25519).

mod support;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use rustls::NamedGroup;
use stencil_net::{
	Conn, Net, NetError, NodeId, NodeKey, PathKind, ProtocolOpts, Way, WayError,
	direct::Candidates,
	infra::{Infra, ProxyMode},
	punch::{Method, MethodOutcome, Nat, PunchConfig, stun},
	relay::RelayError,
	testing::{
		AllowAll, StaticBook,
		relay::{Behaviour, LoopbackRelay},
		shim::{Fault, Shim},
	},
	tls::{self, ClientAuth, TlsOpts},
};
use tokio::{
	net::UdpSocket,
	time::{sleep, timeout},
};

use self::support::{BENCH, ECHO, LOOPBACK, WAIT};

const SERVER_NAME: &str = "stencil-node";
const LATE_RELAY: Duration = Duration::from_secs(10);

fn key() -> NodeKey {
	NodeKey::generate_ephemeral().expect("a node key")
}

/// Bind a node that can only find its peers by signaling through `relay`.
fn node(
	relay: &LoopbackRelay,
	key: NodeKey,
	at: SocketAddr,
	candidates: Candidates,
	mut punch: PunchConfig,
) -> Net {
	let mut config =
		support::config(key, vec![BENCH], Arc::new(StaticBook::default()), Arc::new(AllowAll), at);
	config.infra = Infra { relay: Some(relay.target()), proxy: ProxyMode::Off };
	config.candidates = candidates;
	punch.portmap = false;
	punch.stun_servers.get_or_insert_default();
	config.punch = punch;
	Net::bind(config).expect("the node binds")
}

/// Waits until the relay registered every node: its link is up once its
/// answer to the challenge went, before the relay checked it and routes to
/// it, so only the welcome behind the registration (which tells the node
/// where the relay saw it) says a peer's dial will find it.
async fn linked(nodes: &[&Net]) {
	timeout(WAIT, async {
		for node in nodes {
			let link = node.relay().expect("a relay link");
			while !(link.is_up() && link.observed().is_some()) {
				sleep(Duration::from_millis(5)).await;
			}
		}
	})
	.await
	.expect("all nodes link to the relay");
}

fn serve(node: &Net) {
	support::serve(node.listen(BENCH, ProtocolOpts::default()).expect("listen"));
}

/// A serving host that advertises only the shim in front of it.
async fn shimmed_host(relay: &LoopbackRelay, fault: Fault) -> (Net, Shim) {
	shimmed(relay, key(), fault).await
}

/// A serving host with `key` that advertises only the shim in front of it.
async fn shimmed(relay: &LoopbackRelay, key: NodeKey, fault: Fault) -> (Net, Shim) {
	let socket = std::net::UdpSocket::bind(LOOPBACK).expect("a host port");
	let at = socket.local_addr().expect("the host address");
	let shim = Shim::start(at).await.expect("a UDP shim");
	shim.set(fault);
	drop(socket);
	let host = node(relay, key, at, Candidates::Fixed(vec![shim.addr()]), PunchConfig::for_server());
	serve(&host);
	(host, shim)
}

fn client_config(key: &NodeKey, peer: NodeId) -> noq::ClientConfig {
	let opts = TlsOpts {
		alpns:           vec![BENCH],
		idle:            Duration::from_secs(30),
		bidi:            100,
		uni:             100,
		early_data:      false,
		client_auth:     ClientAuth::Optional,
		max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
		congestion:      tls::Congestion::Cubic,
		legacy_until:    u64::MAX,
	};
	tls::node_client_config(key, Some(peer), Arc::default(), &opts, None).expect("client TLS config")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_punch_connects_directly_without_relay_data() {
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	let (b, shim) = shimmed_host(&relay, Fault::Pass).await;
	let punch = PunchConfig { allow_relay_fallback: false, ..PunchConfig::for_client() };
	let a = node(&relay, key(), LOOPBACK, Candidates::None, punch);
	linked(&[&a, &b]).await;

	let conn = timeout(WAIT, a.connect(b.id(), BENCH))
		.await
		.expect("dial ends")
		.expect("punch");
	assert_eq!(conn.path(), PathKind::Direct);
	assert_eq!(conn.remote_addr(), Some(shim.addr()));
	assert_eq!(conn.key_exchange(), Some(NamedGroup::X25519MLKEM768));
	timeout(WAIT, support::echo(&conn))
		.await
		.expect("a direct echo");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn punch_falls_back_to_relay_when_direct_path_blackholed() {
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	let (b, shim) = shimmed_host(&relay, Fault::Blackhole).await;
	let punch = PunchConfig { tier3_delay: Duration::from_millis(250), ..PunchConfig::for_client() };
	let a = node(&relay, key(), LOOPBACK, Candidates::None, punch);
	linked(&[&a, &b]).await;

	let conn = timeout(WAIT, a.connect(b.id(), BENCH))
		.await
		.expect("dial ends")
		.expect("relay");
	assert_eq!(conn.path(), PathKind::Relayed);
	assert!(shim.dropped().0 > 0, "at least one packet tried the black-holed path");
	timeout(WAIT, support::echo(&conn))
		.await
		.expect("an echo over the relay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hard_to_hard_nat_skips_punch_and_relays_immediately() {
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	let a_cfg = PunchConfig {
		force_nat: Some(Nat::Hard),
		tier3_delay: LATE_RELAY,
		..PunchConfig::for_client()
	};
	let b_cfg = PunchConfig {
		force_nat: Some(Nat::Hard),
		tier3_delay: LATE_RELAY,
		..PunchConfig::for_server()
	};
	let a = node(&relay, key(), LOOPBACK, Candidates::None, a_cfg);
	let b = node(&relay, key(), LOOPBACK, Candidates::None, b_cfg);
	serve(&b);
	linked(&[&a, &b]).await;

	let conn = timeout(Duration::from_secs(2), a.connect(b.id(), BENCH))
		.await
		.expect("Hard-to-Hard skips the relay delay")
		.expect("relay");
	assert_eq!(conn.path(), PathKind::Relayed);
}

/// A relay that takes legacy registrations whatever the date, speaking v2
/// at most when `v2_only`.
async fn relay(v2_only: bool) -> LoopbackRelay {
	LoopbackRelay::with(Behaviour { v2_only, legacy_until: u64::MAX, ..Behaviour::default() })
		.await
		.expect("a relay")
}

/// Upgraded nodes (a legacy key beside the hybrid one) on a v4 relay
/// punch by their legacy ids too: the knock is sealed with X25519 (v1) to
/// the Ed25519 id dialed, from the dialer's own Ed25519 id, as the relay
/// names it to the host, and the handshake proves the hybrid key through
/// its alias.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_punch_by_legacy_id_seals_with_the_legacy_keys() {
	let relay = relay(false).await;
	let (host_key, host_legacy) = support::upgraded_key();
	let (b, shim) = shimmed(&relay, host_key, Fault::Pass).await;
	let punch = PunchConfig { allow_relay_fallback: false, ..PunchConfig::for_client() };
	let (a_key, _) = support::upgraded_key();
	let a = node(&relay, a_key, LOOPBACK, Candidates::None, punch);
	linked(&[&a, &b]).await;

	let conn = timeout(WAIT, a.connect(host_legacy, BENCH))
		.await
		.expect("dial ends")
		.expect("punch");
	assert_eq!(conn.path(), PathKind::Direct);
	assert_eq!(conn.remote_addr(), Some(shim.addr()));
	assert_eq!((conn.peer().node, conn.peer().alias), (b.id(), Some(host_legacy)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v3_client_to_v2_host_falls_back_immediately_on_no_signal() {
	let relay = relay(true).await;
	let punch = PunchConfig { tier3_delay: LATE_RELAY, ..PunchConfig::for_client() };
	let a = node(&relay, support::upgraded_key().0, LOOPBACK, Candidates::None, punch);
	let (b_key, b_legacy) = support::upgraded_key();
	let b = node(&relay, b_key, LOOPBACK, Candidates::None, PunchConfig::for_server());
	serve(&b);
	linked(&[&a, &b]).await;

	let conn = timeout(Duration::from_secs(2), a.connect(b_legacy, BENCH))
		.await
		.expect("a link without signaling skips the relay delay")
		.expect("relay");
	assert_eq!(conn.path(), PathKind::Relayed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_peer_fails_fast_with_no_peer() {
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	let punch = PunchConfig { tier3_delay: LATE_RELAY, ..PunchConfig::for_client() };
	let a = node(&relay, key(), LOOPBACK, Candidates::None, punch);
	linked(&[&a]).await;
	let absent = key().id();

	let failed = timeout(Duration::from_secs(1), a.connect(absent, BENCH))
		.await
		.expect("the relay reports an offline peer immediately")
		.expect_err("the peer is absent");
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
}

/// Reflect the actual sender's address, preserving the request's transaction
/// ID.
async fn reflect(socket: UdpSocket) {
	let mut packet = [0; 128];
	loop {
		let (len, from) = socket.recv_from(&mut packet).await.expect("STUN request");
		assert!(stun::is_stun(&packet[..len]));
		let transaction = packet[8..20].try_into().expect("STUN transaction ID");
		socket
			.send_to(&stun::response(transaction, from), from)
			.await
			.expect("STUN response");
	}
}

async fn discovered(node: &Net) {
	let expected = Some(node.local_addr().expect("the node's address"));
	timeout(WAIT, async {
		while node.punch().host_info().reflexive_v4 != expected {
			sleep(Duration::from_millis(5)).await;
		}
	})
	.await
	.expect("the puncher discovers its reflected address");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn easy_and_hard_port_guess_connects_directly() {
	let stun = UdpSocket::bind(LOOPBACK).await.expect("a STUN socket");
	let stun_addr = stun.local_addr().expect("the STUN address");
	let reflector = tokio::spawn(reflect(stun));
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	for (a_nat, b_nat) in [(Nat::Hard, Nat::Easy), (Nat::Easy, Nat::Hard)] {
		let guess = |nat, defaults| PunchConfig {
			stun_servers: Some(vec![stun_addr.into()]),
			allow_relay_fallback: false,
			tier2_delay: Duration::from_millis(50),
			port_guess_sockets: 8,
			force_nat: Some(nat),
			..defaults
		};
		let b = node(
			&relay,
			key(),
			LOOPBACK,
			Candidates::Interfaces,
			guess(b_nat, PunchConfig::for_server()),
		);
		serve(&b);
		let a_key = key();
		let client_cfg = client_config(&a_key, b.id());
		let a = node(
			&relay,
			a_key,
			LOOPBACK,
			Candidates::Interfaces,
			guess(a_nat, PunchConfig::for_client()),
		);
		linked(&[&a, &b]).await;
		tokio::join!(discovered(&a), discovered(&b));

		// With the hard side hosting, the QUIC handshake and stream must
		// both reach its endpoint through the winning sidecar socket.
		let punched = a
			.punch()
			.connect(b.id(), client_cfg, SERVER_NAME, WAIT)
			.await
			.unwrap_or_else(|err| panic!("{a_nat} dialing {b_nat}: {err}"));
		assert_eq!(punched.method, Method::PortGuess, "{a_nat} dialing {b_nat}");
		let conn = Conn::from(punched.conn);
		assert_eq!(conn.path(), PathKind::Direct);
		timeout(WAIT, async {
			let (mut send, mut recv) = conn.open_bi().await.expect("an echo stream");
			send.write_all(&[ECHO, 42]).await.expect("an echo request");
			let mut echo = [0];
			recv.read_exact(&mut echo).await.expect("the echo");
			assert_eq!(echo, [42]);
			// A paste spanning several datagrams must get through in both
			// directions, including on the hard dialer's winning port.
			let paste = [42; 4096];
			send.write_all(&paste).await.expect("a paste");
			let mut reply = [0; 4096];
			recv.read_exact(&mut reply).await.expect("the paste echoed");
			assert_eq!(reply, paste);
		})
		.await
		.expect("the guessed path carries data");
	}
	reflector.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_matrix_reports_every_method() {
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	let (b, shim) = shimmed_host(&relay, Fault::Pass).await;
	let a_key = key();
	let client_cfg = client_config(&a_key, b.id());
	let a = node(&relay, a_key, LOOPBACK, Candidates::None, PunchConfig::for_client());
	linked(&[&a, &b]).await;

	let report = a
		.punch()
		.probe(b.id(), client_cfg, SERVER_NAME, Duration::from_secs(2))
		.await
		.expect("a probe report");
	assert!(
		report
			.results
			.iter()
			.map(|(method, _)| *method)
			.eq(Method::ALL),
		"{report}"
	);
	assert!(
		report.results.iter().any(|(method, outcome)| {
			*method == Method::Relay && matches!(outcome, MethodOutcome::Ok { .. })
		}),
		"{report}"
	);
	assert!(
		report.results.iter().any(|(method, outcome)| {
			*method == Method::Lan
				&& matches!(outcome, MethodOutcome::Ok { peer, .. } if *peer == shim.addr())
		}),
		"{report}"
	);
	let table = report.to_string();
	assert!(table.contains("Method") && table.contains(&shim.addr().to_string()), "{table}");
}

/// When the relay wins while port guessing is still pending/running, the
/// relayed connection is returned at once, carries traffic immediately, and
/// then moves in place to the guessed direct path for both client roles
/// (hard and easy) while keeping the relayed path as standby.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relayed_connection_moves_to_guessed_direct_path() {
	let stun = UdpSocket::bind(LOOPBACK).await.expect("a STUN socket");
	let stun_addr = stun.local_addr().expect("the STUN address");
	let reflector = tokio::spawn(reflect(stun));
	let relay = LoopbackRelay::start().await.expect("a v3 relay");
	for (a_nat, b_nat) in [(Nat::Hard, Nat::Easy), (Nat::Easy, Nat::Hard)] {
		let cfg = |nat, defaults| PunchConfig {
			stun_servers: Some(vec![stun_addr.into()]),
			allow_relay_fallback: true,
			tier2_delay: Duration::from_millis(300),
			tier3_delay: Duration::ZERO,
			port_guess_sockets: 8,
			force_nat: Some(nat),
			..defaults
		};
		let b = node(
			&relay,
			key(),
			LOOPBACK,
			Candidates::Interfaces,
			cfg(b_nat, PunchConfig::for_server()),
		);
		serve(&b);
		let a = node(
			&relay,
			key(),
			LOOPBACK,
			Candidates::Interfaces,
			cfg(a_nat, PunchConfig::for_client()),
		);
		linked(&[&a, &b]).await;
		tokio::join!(discovered(&a), discovered(&b));

		let conn = timeout(WAIT, a.connect(b.id(), BENCH))
			.await
			.expect("dial ends")
			.unwrap_or_else(|err| panic!("{a_nat} dialing {b_nat}: {err}"));
		assert_eq!(conn.path(), PathKind::Relayed, "{a_nat} dialing {b_nat} starts relayed");
		assert_eq!(
			a.punch().active_port_guesses(),
			1,
			"{a_nat} dialing {b_nat}: port guess continues in background"
		);
		let stable_id = conn.stable_id();

		// First use on the relayed path works immediately without waiting
		// for guessing.
		support::echo(&conn).await;

		let mut changes = conn.path_changes();
		timeout(WAIT, async {
			while changes.borrow_and_update().kind != PathKind::Direct {
				changes.changed().await.expect("path changes open");
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{a_nat} dialing {b_nat}: moved to guessed direct path"));

		assert_eq!(conn.stable_id(), stable_id, "same live connection moved in place");
		assert!(conn.quic().path(noq::PathId::ZERO).is_some(), "relayed path stays open as standby");
		timeout(WAIT, async {
			while !b
				.connections()
				.iter()
				.any(|info| info.peer.node == a.id() && info.path == PathKind::Direct)
			{
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{a_nat} dialing {b_nat}: host also moved to direct path"));

		// Guess slots are released on both ends once the path is proved.
		timeout(Duration::from_secs(2), async {
			while a.punch().active_port_guesses() != 0 || b.punch().active_port_guesses() != 0 {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{a_nat} dialing {b_nat}: guess slots released"));

		// Multi-datagram traffic flows both ways on the guessed direct path.
		timeout(WAIT, async {
			let (mut send, mut recv) = conn.open_bi().await.expect("an echo stream");
			send.write_all(&[ECHO]).await.expect("echo tag");
			let paste = [42; 4096];
			send.write_all(&paste).await.expect("a paste");
			let mut reply = [0; 4096];
			recv.read_exact(&mut reply).await.expect("the paste echoed");
			assert_eq!(reply, paste);
		})
		.await
		.unwrap_or_else(|_| panic!("{a_nat} dialing {b_nat}: guessed path carries data"));

		conn.close(0, b"done");
		drop(conn);
		timeout(Duration::from_secs(2), async {
			while a.punch().active_sidecars() != 0 {
				sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{a_nat} dialing {b_nat}: client sidecar released on close"));
	}
	reflector.abort();
}

/// When background port guessing never succeeds (host stops or drops probes),
/// closing the connection cancels it at once, and otherwise it stops at its
/// deadline leaving the relayed connection working with no slots or sidecars
/// left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_background_port_guess_leaves_relayed_connection_running_and_cleans_up() {
	let stun = UdpSocket::bind(LOOPBACK).await.expect("a STUN socket");
	let stun_addr = stun.local_addr().expect("the STUN address");
	let reflector = tokio::spawn(reflect(stun));
	let relay = LoopbackRelay::start().await.expect("a v3 relay");

	// Host advertises port guessing but takes no guess slot, simulating an
	// old host whose attempt already ended or a blocked path.
	let b = node(&relay, key(), LOOPBACK, Candidates::Interfaces, PunchConfig {
		stun_servers: Some(vec![stun_addr.into()]),
		max_concurrent_port_guess: 0,
		port_guess_sockets: 8,
		force_nat: Some(Nat::Easy),
		..PunchConfig::for_server()
	});
	serve(&b);

	let client_cfg = || PunchConfig {
		stun_servers: Some(vec![stun_addr.into()]),
		allow_relay_fallback: true,
		max_concurrent_port_guess: 1,
		tier2_delay: Duration::from_millis(50),
		tier3_delay: Duration::ZERO,
		port_guess_sockets: 8,
		force_nat: Some(Nat::Hard),
		..PunchConfig::for_client()
	};

	// Closing the connection cancels background guessing immediately.
	let a_close = node(&relay, key(), LOOPBACK, Candidates::Interfaces, client_cfg());
	linked(&[&a_close, &b]).await;
	tokio::join!(discovered(&a_close), discovered(&b));
	let conn = timeout(WAIT, a_close.connect(b.id(), BENCH))
		.await
		.expect("dial ends")
		.expect("relayed");
	assert_eq!(conn.path(), PathKind::Relayed);
	// Let guessing pass tier2_delay and bind its sockets before closing.
	sleep(Duration::from_millis(80)).await;
	assert_eq!(a_close.punch().active_port_guesses(), 1);
	conn.close(0, b"done");
	drop(conn);
	timeout(Duration::from_secs(1), async {
		while a_close.punch().active_port_guesses() != 0 {
			sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("closing connection stops background port guess immediately");
	assert_eq!(a_close.punch().active_sidecars(), 0);

	// Otherwise background guessing expires at its deadline, releasing its
	// slot and sockets while the relayed connection keeps carrying traffic.
	let a_expire = node(&relay, key(), LOOPBACK, Candidates::Interfaces, client_cfg());
	linked(&[&a_expire, &b]).await;
	discovered(&a_expire).await;
	let conn = timeout(WAIT, a_expire.connect(b.id(), BENCH))
		.await
		.expect("dial ends")
		.expect("relayed");
	assert_eq!(conn.path(), PathKind::Relayed);
	assert_eq!(a_expire.punch().active_port_guesses(), 1);

	timeout(Duration::from_secs(13), async {
		while a_expire.punch().active_port_guesses() != 0 {
			sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("background port guess ends at its deadline");
	assert_eq!(a_expire.punch().active_sidecars(), 0);
	assert_eq!(conn.path(), PathKind::Relayed);
	support::echo(&conn).await;

	conn.close(0, b"done");
	reflector.abort();
}
