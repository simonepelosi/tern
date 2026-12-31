//! Local interfaces and STUN reflection on the punch socket.

use std::{
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use jiff::tz::TimeZone;
use stencil_os::net;
use tokio::{
	task::JoinSet,
	time::{Instant, MissedTickBehavior, interval, sleep_until},
};

use super::{
	mux::UdpHandle,
	stun,
	types::{HostInfo, Nat, PunchConfig, StunServer},
};
use crate::{direct::is_virtual, tailscale::is_tailnet};

static STUN_SERVERS: [StunServer; 4] = [
	StunServer::new("stun.cloudflare.com", 3478),
	StunServer::new("stun.l.google.com", 19302),
	StunServer::new("global.stun.twilio.com", 3478),
	StunServer::new("stun.nextcloud.com", 443),
];
/// Asked only by computers in mainland China ([`in_mainland_china`]), where
/// the others may be blocked.
static FALLBACK_STUN_SERVERS: [StunServer; 2] =
	[StunServer::new("stun.miwifi.com", 3478), StunServer::new("stun.chat.bilibili.com", 3478)];
/// The IANA time zones of mainland China, old names included.
const MAINLAND_CHINA_ZONES: [&str; 7] = [
	"Asia/Shanghai",
	"Asia/Urumqi",
	"Asia/Chongqing",
	"Asia/Chungking",
	"Asia/Harbin",
	"Asia/Kashgar",
	"PRC",
];
const STUN_TIMEOUT: Duration = Duration::from_millis(1500);
const STUN_GRACE: Duration = Duration::from_millis(200);
const RETRY_INTERVAL: Duration = Duration::from_millis(300);

/// The host's usable interface addresses and default route, without STUN.
#[must_use]
pub fn local_host_info() -> HostInfo {
	let primary = net::primary();
	let mut preferred = HostInfo::default();
	let mut fallback = HostInfo::default();
	for address in net::addresses().unwrap_or_default() {
		if !address.up || is_virtual(&address.interface) {
			continue;
		}
		let info = if primary
			.as_ref()
			.is_some_and(|p| p.interface == address.interface)
		{
			&mut preferred
		} else {
			&mut fallback
		};
		match address.ip.to_canonical() {
			IpAddr::V4(ip)
				if !ip.is_unspecified()
					&& !ip.is_loopback()
					&& !ip.is_link_local()
					&& !is_tailnet(IpAddr::V4(ip)) =>
			{
				info.local_v4.get_or_insert(ip);
				if ip.is_private() {
					info.lan.get_or_insert(ip);
				}
			},
			// Global unicast space (2000::/3), excluding local and multicast
			// addresses.
			IpAddr::V6(ip) if ip.segments()[0] & 0xe000 == 0x2000 => {
				info.ipv6.get_or_insert(ip);
			},
			_ => {},
		}
	}
	HostInfo {
		local_v4: preferred.local_v4.or(fallback.local_v4),
		lan: preferred.lan.or(fallback.lan),
		ipv6: preferred.ipv6.or(fallback.ipv6),
		gateway: match primary.and_then(|p| p.router) {
			Some(IpAddr::V4(ip)) => Some(ip),
			_ => None,
		},
		..preferred
	}
}

struct Reflection {
	server:  SocketAddr,
	txn:     [u8; 12],
	request: Vec<u8>,
	mapped:  Option<SocketAddr>,
}

/// Queries STUN servers on the punch socket, returning answers in server order.
///
/// Once answers from two different server addresses arrive, waits briefly for
/// stragglers instead of the full timeout.
/// Run only one reflection at a time per socket.
pub async fn stun_reflect(
	udp: &UdpHandle,
	servers: &[SocketAddr],
	timeout: Duration,
) -> Vec<(SocketAddr, SocketAddr)> {
	stun_reflect_from(udp, servers, timeout, None).await
}

async fn stun_reflect_from(
	udp: &UdpHandle,
	servers: &[SocketAddr],
	timeout: Duration,
	prior_ip: Option<IpAddr>,
) -> Vec<(SocketAddr, SocketAddr)> {
	if servers.is_empty() || timeout.is_zero() {
		return Vec::new();
	}

	let mut queries: Vec<_> = servers
		.iter()
		.filter_map(|&server| {
			let txn = stun::random_txn().ok()?;
			Some(Reflection { server, txn, request: stun::request(txn, "stencil"), mapped: None })
		})
		.collect();
	let rx = udp.stun_rx();
	let mut remaining = queries.len();
	let mut first_server_ip = prior_ip;
	let mut grace_started = false;
	let deadline = sleep_until(Instant::now() + timeout);
	tokio::pin!(deadline);
	let mut retry = interval(RETRY_INTERVAL);
	retry.set_missed_tick_behavior(MissedTickBehavior::Skip);
	while remaining != 0 {
		tokio::select! {
			biased;
			() = &mut deadline => break,
			packet = rx.recv_async() => {
				let Ok(packet) = packet else { break };
				let Some((txn, mapped)) = stun::parse(&packet.data) else { continue };
				let from = unmap(packet.from);
				if let Some(query) = queries.iter_mut().find(|query| {
					query.mapped.is_none() && query.txn == txn && unmap(query.server) == from
				}) {
					query.mapped = Some(unmap(mapped));
					remaining -= 1;
					match first_server_ip {
						None => first_server_ip = Some(from.ip()),
						Some(ip) if !grace_started && ip != from.ip() => {
							grace_started = true;
							let grace = Instant::now() + STUN_GRACE;
							if grace < deadline.deadline() {
								deadline.as_mut().reset(grace);
							}
						},
						Some(_) => {},
					}
				}
			},
			_ = retry.tick() => {
				for query in queries.iter().filter(|query| query.mapped.is_none()) {
					let _ = udp.send_raw(query.server, &query.request).await;
				}
			},
		}
	}
	queries
		.into_iter()
		.filter_map(|query| Some((query.server, query.mapped?)))
		.collect()
}

/// Resolves up to one unique `IPv4` address per host, preserving list order.
/// Once two distinct addresses resolve, waits briefly for stragglers instead of
/// the full timeout.
async fn resolve_servers(servers: &[StunServer], timeout: Duration) -> Vec<SocketAddr> {
	if servers.is_empty() || timeout.is_zero() {
		return Vec::new();
	}

	let mut lookups = JoinSet::new();
	for (index, StunServer { host, port }) in servers.iter().cloned().enumerate() {
		lookups.spawn(async move {
			let addresses = tokio::time::timeout(timeout, stencil_os::lookup(&host, port))
				.await
				.ok()?
				.ok()?;
			let v4: Vec<SocketAddr> = addresses.into_iter().filter(SocketAddr::is_ipv4).collect();
			(!v4.is_empty()).then_some((index, v4))
		});
	}
	let mut resolved: Vec<(usize, SocketAddr)> = Vec::new();
	let mut first_ip = None;
	let mut grace_started = false;
	let deadline = sleep_until(Instant::now() + timeout);
	tokio::pin!(deadline);
	loop {
		tokio::select! {
			biased;
			() = &mut deadline => break,
			result = lookups.join_next() => {
				let Some(result) = result else { break };
				let Ok(Some((index, addresses))) = result else { continue };
				let Some(addr) = addresses
					.into_iter()
					.find(|addr| !resolved.iter().any(|&(_, existing)| existing.ip() == addr.ip()))
				else {
					continue;
				};
				resolved.push((index, addr));
				match first_ip {
					None => first_ip = Some(addr.ip()),
					Some(ip) if !grace_started && ip != addr.ip() => {
						grace_started = true;
						let grace = Instant::now() + STUN_GRACE;
						if grace < deadline.deadline() {
							deadline.as_mut().reset(grace);
						}
					},
					Some(_) => {},
				}
			},
		}
	}
	lookups.abort_all();
	resolved.sort_unstable_by_key(|&(index, _)| index);
	resolved.into_iter().map(|(_, addr)| addr).collect()
}

/// Whether `sightings` contains answers from at least two distinct server IPs.
fn has_two_servers(sightings: &[(SocketAddr, SocketAddr)]) -> bool {
	let mut first = None;
	for &(server, _) in sightings {
		let ip = unmap(server).ip();
		match first {
			None => first = Some(ip),
			Some(prev) if prev != ip => return true,
			Some(_) => {},
		}
	}
	false
}

/// Queries `primary` STUN servers, resolving and querying `fallback` only when
/// fewer than two distinct server addresses answered.
///
/// The first round runs for at most `first_timeout`, and any fallback round
/// finishes by `overall`.
async fn reflect_with_fallback<F, Fut>(
	udp: &UdpHandle,
	primary: &[SocketAddr],
	first_timeout: Duration,
	overall: Instant,
	fallback: F,
) -> Vec<(SocketAddr, SocketAddr)>
where
	F: FnOnce(Duration) -> Fut,
	Fut: Future<Output = Vec<SocketAddr>>,
{
	let mut sightings = stun_reflect_from(udp, primary, first_timeout, None).await;
	if has_two_servers(&sightings) {
		return sightings;
	}
	let remaining = overall.saturating_duration_since(Instant::now());
	if remaining.is_zero() {
		return sightings;
	}
	let fallback_servers = fallback(remaining).await;
	let fallback_timeout = overall.saturating_duration_since(Instant::now());
	if fallback_servers.is_empty() || fallback_timeout.is_zero() {
		return sightings;
	}
	let prior_ip = sightings.first().map(|&(server, _)| unmap(server).ip());
	let extra = stun_reflect_from(udp, &fallback_servers, fallback_timeout, prior_ip).await;
	for sighting in extra {
		if !sightings
			.iter()
			.any(|&(server, _)| unmap(server) == unmap(sighting.0))
		{
			sightings.push(sighting);
		}
	}
	sightings
}

/// Resolves and queries the supplied STUN servers, or public ones. An
/// explicitly empty list disables discovery without doing any I/O.
///
/// With the built-in list, four global servers (Cloudflare first) are tried
/// first. The two mainland China fallback servers are resolved and queried
/// only on a computer there ([`in_mainland_china`]), and only when fewer than
/// two distinct server addresses answered; no other computer contacts them.
/// Each round
/// has `timeout` to resolve its servers and `timeout` for their answers, so
/// a slow link is not taken for a blocked one; the whole takes at most four
/// times `timeout`.
pub async fn reflect_default(
	udp: &UdpHandle,
	custom_servers: Option<&[StunServer]>,
	timeout: Duration,
) -> Vec<(SocketAddr, SocketAddr)> {
	if let Some(servers) = custom_servers {
		let servers = resolve_servers(servers, timeout).await;
		return stun_reflect(udp, &servers, timeout).await;
	}

	let primary = resolve_servers(&STUN_SERVERS, timeout).await;
	if !in_mainland_china(TimeZone::system().iana_name()) {
		return stun_reflect(udp, &primary, timeout).await;
	}
	let overall = Instant::now() + 3 * timeout;
	reflect_with_fallback(udp, &primary, timeout, overall, |_| {
		resolve_servers(&FALLBACK_STUN_SERVERS, timeout)
	})
	.await
}

/// Whether a computer set to the time zone `zone` is in mainland China.
///
/// The zone rather than the language, which many share who live elsewhere;
/// an unknown one counts as elsewhere.
fn in_mainland_china(zone: Option<&str>) -> bool {
	zone.is_some_and(|zone| MAINLAND_CHINA_ZONES.contains(&zone))
}

/// The first IPv4 mapping and how it varies across the reporting servers.
///
/// Classifying a NAT as easy or hard requires answers from at least two
/// servers with different IPv4 addresses; a single server suffices for
/// `Open` and still yields the reflected address.
#[must_use]
pub fn classify_nat(
	local_v4: Option<Ipv4Addr>,
	sightings: &[(SocketAddr, SocketAddr)],
) -> (Option<Ipv4Addr>, Option<SocketAddr>, Nat) {
	let mut first = None;
	let mut first_server = None;
	let mut two_servers = false;
	let mut same_mapping = true;
	for &(server, addr) in sightings {
		let SocketAddr::V4(mapped) = unmap(addr) else {
			continue;
		};
		let first_mapped = *first.get_or_insert(mapped);
		if mapped != first_mapped {
			same_mapping = false;
		}
		if let SocketAddr::V4(server) = unmap(server) {
			match first_server {
				None => first_server = Some(*server.ip()),
				Some(ip) if ip != *server.ip() => two_servers = true,
				Some(_) => {},
			}
		}
	}
	let Some(first) = first else {
		return (None, None, Nat::Unknown);
	};
	let public_v4 = Some(*first.ip());
	let nat = if local_v4 == public_v4 {
		Nat::Open
	} else if !two_servers {
		Nat::Unknown
	} else if same_mapping {
		Nat::Easy
	} else {
		Nat::Hard
	};
	(public_v4, Some(SocketAddr::V4(first)), nat)
}

/// Discovers the host's local addresses, public mapping, and NAT behavior.
pub async fn discover_host(udp: &UdpHandle, config: &PunchConfig) -> HostInfo {
	let mut info = local_host_info();
	let custom = config.stun_servers.as_deref();
	let reflect = match custom {
		Some(servers) => !servers.is_empty(),
		None => !udp.local_addr().ip().to_canonical().is_loopback(),
	};
	if reflect {
		let sightings = reflect_default(udp, custom, STUN_TIMEOUT).await;
		(info.public_v4, info.reflexive_v4, info.nat) = classify_nat(info.local_v4, &sightings);
	}
	if let Some(forced) = config.force_nat {
		info.nat = forced;
	}
	info
}

/// Refreshes the punch socket's NAT mappings with up to two STUN servers.
pub async fn send_keepalive(udp: &UdpHandle, servers: &[SocketAddr]) {
	if servers.is_empty() {
		return;
	}
	let Ok(txn) = stun::random_txn() else { return };
	let request = stun::request(txn, "stencil");
	for &server in servers.iter().take(2) {
		let _ = udp.send_raw(server, &request).await;
	}
}

const fn unmap(addr: SocketAddr) -> SocketAddr {
	if let SocketAddr::V6(v6) = addr
		&& let Some(ip) = v6.ip().to_ipv4_mapped()
	{
		return SocketAddr::new(IpAddr::V4(ip), v6.port());
	}
	addr
}

#[cfg(test)]
mod tests {
	use std::{
		future::{Future as _, poll_fn},
		io::IoSliceMut,
		pin::pin,
		task::{Context, Poll, Waker},
	};

	use noq::{AsyncUdpSocket as _, udp::RecvMeta};
	use tokio::{net::UdpSocket, time::timeout};

	use super::{super::mux::Mux, *};

	#[test]
	fn only_mainland_china_zones_ask_the_fallback_servers() {
		assert!(in_mainland_china(Some("Asia/Shanghai")));
		for zone in ["Asia/Hong_Kong", "Asia/Taipei", "Asia/Singapore", "Etc/UTC", "Europe/Malta"] {
			assert!(!in_mainland_china(Some(zone)), "{zone}");
		}
		assert!(!in_mainland_china(None));
	}

	#[test]
	fn classifies_only_canonical_v4_mappings() {
		let server_a: SocketAddr = "198.51.100.1:3478".parse().unwrap();
		let server_a_other_port: SocketAddr = "198.51.100.1:3479".parse().unwrap();
		let server_b: SocketAddr = "198.51.100.2:3478".parse().unwrap();
		let server_b_mapped: SocketAddr = "[::ffff:198.51.100.2]:3478".parse().unwrap();
		let v6 = "[2001:db8::1]:4000".parse().unwrap();
		let v4: SocketAddr = "192.0.2.1:4000".parse().unwrap();
		let mapped_v6 = "[::ffff:192.0.2.1]:4000".parse().unwrap();
		let other_port = "192.0.2.1:4001".parse().unwrap();
		let IpAddr::V4(public) = v4.ip() else {
			unreachable!()
		};
		let local = Some(Ipv4Addr::new(192, 168, 1, 2));

		assert_eq!(classify_nat(local, &[]), (None, None, Nat::Unknown));
		assert_eq!(classify_nat(local, &[(server_a, v6)]), (None, None, Nat::Unknown));
		// One answer still yields the address and recognises Open, but cannot
		// tell Easy from Hard.
		assert_eq!(
			classify_nat(Some(public), &[(server_a, mapped_v6)]),
			(Some(public), Some(v4), Nat::Open),
		);
		assert_eq!(
			classify_nat(local, &[(server_a, mapped_v6)]),
			(Some(public), Some(v4), Nat::Unknown),
		);
		assert_eq!(
			classify_nat(local, &[(server_a, v4), (server_b, v6)]),
			(Some(public), Some(v4), Nat::Unknown),
		);
		// Two ports on the same server IP do not count as two servers.
		assert_eq!(
			classify_nat(local, &[(server_a, mapped_v6), (server_a_other_port, v4)]),
			(Some(public), Some(v4), Nat::Unknown),
		);
		assert_eq!(
			classify_nat(local, &[(server_a, mapped_v6), (server_a_other_port, other_port)]),
			(Some(public), Some(v4), Nat::Unknown),
		);
		// Two distinct server IPv4 addresses decide Easy vs Hard.
		assert_eq!(
			classify_nat(local, &[(server_a, v6), (server_a, mapped_v6), (server_b_mapped, v4)]),
			(Some(public), Some(v4), Nat::Easy),
		);
		assert_eq!(
			classify_nat(local, &[(server_a, mapped_v6), (server_b, other_port)]),
			(Some(public), Some(v4), Nat::Hard),
		);
	}

	fn loopback_mux() -> (Mux, UdpHandle) {
		let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		socket.set_nonblocking(true).unwrap();
		Mux::new(socket, None, None).unwrap()
	}

	async fn reply(server: &UdpSocket, mapped: SocketAddr, drop_first: bool) {
		let mut buf = [0; 128];
		let (len, from) = server.recv_from(&mut buf).await.unwrap();
		assert!(stun::is_stun(&buf[..len]));
		let txn = buf[8..20].try_into().unwrap();
		if drop_first {
			let (len, retried_from) = server.recv_from(&mut buf).await.unwrap();
			assert_eq!(retried_from, from);
			assert!(stun::is_stun(&buf[..len]));
			assert_eq!(buf[8..20], txn);
		}
		let response = stun::response(txn, mapped);
		server.send_to(&response, from).await.unwrap();
	}

	#[tokio::test]
	async fn reflects_through_mux_and_retries_unanswered_servers() {
		let (mut mux, udp) = loopback_mux();
		let first = "192.0.2.1:4000".parse().unwrap();
		let mut buf = [0; 2048];
		let mut meta = [RecvMeta::default()];
		for second in ["192.0.2.1:4000", "192.0.2.1:4001"] {
			let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
			let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
			let servers = [a.local_addr().unwrap(), b.local_addr().unwrap()];
			let second = second.parse().unwrap();
			let run = timeout(Duration::from_secs(3), async {
				tokio::join!(
					stun_reflect(&udp, &servers, STUN_TIMEOUT),
					reply(&a, first, false),
					reply(&b, second, true),
				)
			});
			let (sightings, (), ()) = tokio::select! {
				result = run => result.expect("both loopback STUN servers received a request"),
				result = poll_fn(|cx| mux.poll_recv(cx, &mut [IoSliceMut::new(&mut buf)], &mut meta)) => {
					panic!("the mux exposed a STUN packet to QUIC: {result:?}");
				},
			};
			assert_eq!(sightings, [(servers[0], first), (servers[1], second)]);
			// Both loopback servers share 127.0.0.1, so NAT stays Unknown.
			assert_eq!(classify_nat(Some(Ipv4Addr::LOCALHOST), &sightings).2, Nat::Unknown);
		}
	}

	async fn two_ip_mux() -> Option<(Mux, UdpHandle, UdpSocket, UdpSocket)> {
		if let Ok(b) = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).await {
			let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
			socket.set_nonblocking(true).unwrap();
			let (mux, udp) = Mux::new(socket, None, None).unwrap();
			let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
			Some((mux, udp, a, b))
		} else {
			let socket =
				crate::live::bind_udp(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0))).ok()?;
			let (mux, udp) = Mux::new(socket, None, None).unwrap();
			let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
			let b = UdpSocket::bind((std::net::Ipv6Addr::LOCALHOST, 0))
				.await
				.unwrap();
			Some((mux, udp, a, b))
		}
	}

	#[tokio::test]
	async fn silent_server_does_not_hold_reflection_for_full_timeout() {
		let Some((mut mux, udp, a, b)) = two_ip_mux().await else {
			return;
		};
		let late = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let servers = [
			a.local_addr().unwrap(),
			b.local_addr().unwrap(),
			late.local_addr().unwrap(),
			silent.local_addr().unwrap(),
		];
		let first: SocketAddr = "192.0.2.1:4000".parse().unwrap();
		let second: SocketAddr = "192.0.2.1:4000".parse().unwrap();
		let third: SocketAddr = "192.0.2.1:4001".parse().unwrap();
		let delayed = async {
			let mut buf = [0; 128];
			let (len, from) = late.recv_from(&mut buf).await.unwrap();
			assert!(stun::is_stun(&buf[..len]));
			let txn = buf[8..20].try_into().unwrap();
			tokio::time::sleep(Duration::from_millis(50)).await;
			late
				.send_to(&stun::response(txn, third), from)
				.await
				.unwrap();
		};
		let started = Instant::now();
		let mut buf = [0; 2048];
		let mut meta = [RecvMeta::default()];
		let (sightings, (), (), ()) = tokio::select! {
			result = async {
				tokio::join!(
					stun_reflect(&udp, &servers, Duration::from_secs(5)),
					reply(&a, first, false),
					reply(&b, second, false),
					delayed,
				)
			} => result,
			result = poll_fn(|cx| mux.poll_recv(cx, &mut [IoSliceMut::new(&mut buf)], &mut meta)) => {
				panic!("the mux exposed a STUN packet to QUIC: {result:?}");
			},
		};
		assert!(
			started.elapsed() < Duration::from_secs(1),
			"reflection waited {:?} despite two servers answering",
			started.elapsed(),
		);
		assert_eq!(sightings, [(servers[0], first), (servers[1], second), (servers[2], third)]);
	}

	#[tokio::test]
	async fn fallback_is_not_contacted_when_two_primary_servers_answer() {
		use std::sync::atomic::{AtomicBool, Ordering};

		let Some((mut mux, udp, a, b)) = two_ip_mux().await else {
			return;
		};
		let fallback = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let fallback_addr = fallback.local_addr().unwrap();
		let primary = [a.local_addr().unwrap(), b.local_addr().unwrap()];
		let first: SocketAddr = "192.0.2.1:4000".parse().unwrap();
		let second: SocketAddr = "192.0.2.1:4000".parse().unwrap();
		let fallback_called = AtomicBool::new(false);
		let overall = Instant::now() + STUN_TIMEOUT;
		let mut buf = [0; 2048];
		let mut meta = [RecvMeta::default()];
		let (sightings, (), ()) = tokio::select! {
			result = async {
				tokio::join!(
					reflect_with_fallback(&udp, &primary, STUN_TIMEOUT / 2, overall, |_| async {
						fallback_called.store(true, Ordering::Relaxed);
						vec![fallback_addr]
					}),
					reply(&a, first, false),
					reply(&b, second, false),
				)
			} => result,
			result = poll_fn(|cx| mux.poll_recv(cx, &mut [IoSliceMut::new(&mut buf)], &mut meta)) => {
				panic!("the mux exposed a STUN packet to QUIC: {result:?}");
			},
		};
		assert!(!fallback_called.load(Ordering::Relaxed));
		assert_eq!(
			fallback.try_recv(&mut [0; 64]).unwrap_err().kind(),
			std::io::ErrorKind::WouldBlock,
		);
		assert_eq!(sightings, [(primary[0], first), (primary[1], second)]);
	}

	#[tokio::test]
	async fn fallback_is_contacted_when_only_one_primary_server_answers() {
		let Some((mut mux, udp, a, fallback)) = two_ip_mux().await else {
			return;
		};
		let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let primary = [a.local_addr().unwrap(), silent.local_addr().unwrap()];
		let fallback_addr = fallback.local_addr().unwrap();
		let first: SocketAddr = "192.0.2.1:4000".parse().unwrap();
		let second: SocketAddr = "192.0.2.1:4001".parse().unwrap();
		let total = Duration::from_millis(800);
		let started = Instant::now();
		let overall = started + total;
		let mut buf = [0; 2048];
		let mut meta = [RecvMeta::default()];
		let (sightings, (), ()) = tokio::select! {
			result = async {
				tokio::join!(
					reflect_with_fallback(&udp, &primary, total / 2, overall, |_| async {
						vec![fallback_addr]
					}),
					reply(&a, first, false),
					reply(&fallback, second, false),
				)
			} => result,
			result = poll_fn(|cx| mux.poll_recv(cx, &mut [IoSliceMut::new(&mut buf)], &mut meta)) => {
				panic!("the mux exposed a STUN packet to QUIC: {result:?}");
			},
		};
		assert!(
			started.elapsed() < total + Duration::from_millis(200),
			"both rounds took {:?} for a {total:?} budget",
			started.elapsed(),
		);
		assert_eq!(sightings, [(primary[0], first), (fallback_addr, second)]);
	}

	#[tokio::test]
	async fn empty_server_override_neither_resolves_nor_waits() {
		let (_mux, udp) = loopback_mux();
		let mut reflection = pin!(reflect_default(&udp, Some(&[]), STUN_TIMEOUT));
		let mut cx = Context::from_waker(Waker::noop());
		assert_eq!(reflection.as_mut().poll(&mut cx), Poll::Ready(Vec::new()));
	}
}
