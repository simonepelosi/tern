//! A connection's liveness: stall detection, reconnect timing and endpoint
//! rebinding.
//!
//! How long it may go unheard before it counts as
//! stalled ([`STALL`], [`stall_after`]), the [`Watchdog`] that tells, how
//! long a reconnect waits ([`backoff`]) and may take
//! ([`reconnect_deadline`]), and moving an endpoint to a fresh socket when
//! the network under it may be gone ([`rebind`]). A dialing endpoint
//! ([`endpoint`]) also moves to a fresh socket by itself when the system
//! takes its own away (iOS reclaims a suspended app's sockets), rather than
//! stopping.
//!
//! Keep-alives ([`tls::KEEP_ALIVE`](crate::tls::KEEP_ALIVE), every second)
//! give a live connection something to hear, so silence means a stalled
//! path rather than an idle peer.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use tokio::time::Instant;

use crate::punch::mux::Mux;

/// The least silence after which a connection counts as stalled.
///
/// Three keep-alive intervals ([`tls::KEEP_ALIVE`](crate::tls::KEEP_ALIVE))
/// without a packet.
pub const STALL: Duration = Duration::from_secs(3);
/// The most a first reconnect attempt's login may take on a fast link
/// ([`reconnect_deadline`]).
///
/// A network that is gone gets a fresh attempt (and socket) this soon
/// rather than after a whole connection timeout.
pub const RECONNECT_DEADLINE: Duration = Duration::from_secs(4);
/// The round trips a reconnect's login may take: a full hybrid-key
/// handshake, which takes a second one when the server hears too little to
/// be allowed its whole flight ([`tls`](crate::tls)), a lost packet resent,
/// the proof and the hello's answer, with room for a relay's leg.
const LOGIN_ROUND_TRIPS: u32 = 8;
/// How many times later attempts double [`RECONNECT_DEADLINE`] at most
/// (to 16 s), before the embedding application's own timeout caps them.
const DEADLINE_DOUBLINGS: u32 = 2;

/// The most reconnect attempt `attempt` (from 1) may take to log in, on a
/// link whose round trip last measured `rtt`.
///
/// [`RECONNECT_DEADLINE`] doubled for each attempt before it, at most
/// [`DEADLINE_DOUBLINGS`] times, and never less than
/// [`LOGIN_ROUND_TRIPS`] of the measured round trip: a network that is gone
/// gets fresh attempts soon, while a slow one (mobile data at hundreds of
/// milliseconds) gets time to finish a login instead of running out on
/// every attempt. The embedding application caps it with its own timeout.
pub fn reconnect_deadline(attempt: u32, rtt: Option<Duration>) -> Duration {
	let grown =
		RECONNECT_DEADLINE.saturating_mul(1 << attempt.saturating_sub(1).min(DEADLINE_DOUBLINGS));
	rtt.map_or(grown, |rtt| grown.max(rtt.saturating_mul(LOGIN_ROUND_TRIPS)))
}

/// Backoff before reconnect attempt `attempt` (from 1).
///
/// None for the
/// first, then 250 ms doubling to 2 s, less up to a fifth at random so
/// clients that lost the same host do not stampede.
pub fn backoff(attempt: u32) -> Duration {
	if attempt <= 1 {
		return Duration::ZERO;
	}
	let base = Duration::from_millis(250)
		.saturating_mul(1 << (attempt - 2).min(3))
		.min(Duration::from_secs(2));
	let mut jitter = [0u8; 1];
	let _ = getrandom::fill(&mut jitter);
	base.saturating_sub(base / 5 * u32::from(jitter[0]) / 255)
}

/// How long a connection whose round trip takes `rtt` may go unheard
/// before it counts as stalled: [`STALL`], or four round trips on a slow
/// path.
pub fn stall_after(rtt: Option<Duration>) -> Duration {
	rtt.map_or(STALL, |rtt| STALL.max(rtt.saturating_mul(4)))
}

/// A dialing endpoint on a fresh UDP socket bound to `addr` (port 0: any).
///
/// When the system takes its socket away it moves to a fresh one and
/// dials on, where noq's own socket would stop the endpoint for good.
///
/// # Errors
/// When the socket cannot be bound.
pub fn endpoint(addr: SocketAddr) -> io::Result<noq::Endpoint> {
	noq::Endpoint::new_with_abstract_socket(
		crate::tls::endpoint_config(),
		None,
		socket(addr)?,
		Arc::new(noq::TokioRuntime),
	)
}

/// Moves `endpoint` (an [`endpoint`]) to a fresh UDP socket of its address
/// family.
///
/// The old one may be bound to a network that is gone, and QUIC migrates
/// its connection, if any, to the new one.
pub fn rebind(endpoint: &noq::Endpoint) {
	let local = endpoint
		.local_addr()
		.map_or_else(|_| SocketAddr::from(([0u8; 4], 0)), |a| SocketAddr::new(a.ip(), 0));
	match socket(local).and_then(|socket| endpoint.rebind_abstract(socket)) {
		Ok(()) => tracing::debug!("remote client moved to a fresh socket"),
		Err(error) => tracing::debug!(error = %error, "cannot move remote client to a fresh socket"),
	}
}

/// A dialing endpoint's socket on `addr`: UDP that a fresh socket replaces
/// when the system takes it away ([`Mux`], without a relay).
fn socket(addr: SocketAddr) -> io::Result<Box<dyn noq::AsyncUdpSocket>> {
	Ok(Box::new(Mux::new(bind_udp(addr)?, None, None)?.0))
}

/// The send and receive buffers requested on a UDP socket: a
/// stream at gigabit rates outruns the defaults (on macOS 64 KiB to send,
/// so sends stall on a full buffer, and 768 KiB to receive, so bursts are
/// dropped). The kernel caps what it grants (`kern.ipc.maxsockbuf`, 8 MiB
/// on macOS; `net.core.rmem_max`/`wmem_max` on Linux).
pub(crate) const SOCKET_BUFFER: usize = 4 << 20;

/// Raises both UDP buffers where the kernel allows it.
pub(crate) fn tune_udp(socket: &socket2::SockRef<'_>) {
	if let Err(error) = socket.set_send_buffer_size(SOCKET_BUFFER) {
		tracing::debug!(%error, "the UDP socket keeps its default send buffer");
	}
	if let Err(error) = socket.set_recv_buffer_size(SOCKET_BUFFER) {
		tracing::debug!(%error, "the UDP socket keeps its default receive buffer");
	}
}

/// Binds a wildcard UDP socket, preferring IPv6 dual-stack over IPv4.
///
/// # Errors
/// When neither wildcard address can be bound on `port`.
pub fn bind_dual_stack_udp(port: u16) -> io::Result<std::net::UdpSocket> {
	bind_udp(SocketAddr::from(([0u16; 8], port)))
		.or_else(|_| bind_udp(SocketAddr::from(([0u8; 4], port))))
}

/// A UDP socket bound to `addr`, an IPv6 one dual-stack where the system
/// allows (as noq's `Endpoint::client` and `Endpoint::server` bind).
///
/// # Errors
/// When the address cannot be bound (in use, not this host's).
pub fn bind_udp(addr: SocketAddr) -> io::Result<std::net::UdpSocket> {
	use socket2::{Domain, Protocol, Socket, Type};
	let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
	if addr.is_ipv6()
		&& let Err(error) = socket.set_only_v6(false)
	{
		tracing::debug!(%error, "the UDP socket is IPv6 only");
	}
	tune_udp(&socket2::SockRef::from(&socket));
	socket.bind(&addr.into())?;
	Ok(socket.into())
}

/// What changed about a connection's liveness ([`Watchdog::heard`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liveness {
	/// Unheard for the quiet window: the path may be gone. The connection
	/// carries on (requests queue in it) until it is heard again or its
	/// idle timeout ends it.
	Stalled,
	/// Heard again after a stall: the same connection, nothing lost.
	Resumed,
}

/// Watches a connection's received-datagram count for silence.
///
/// For whatever keeps a connection up (the embedding application's link,
/// the node runtime's maintained connections), reading
/// [`Conn::received`](crate::Conn::received): unheard for the quiet window
/// its caller gives (usually [`stall_after`] the round trip), the
/// connection has stalled; heard after that, it has resumed. The caller
/// looks every so often (a quarter of the quiet window, say) and acts on what
/// changed ([`Liveness`]).
#[derive(Clone, Copy, Debug)]
pub struct Watchdog {
	/// Datagrams received so far.
	count:   u64,
	/// When that count last moved, or the watch started over.
	since:   Instant,
	/// Whether the connection stalled and has not been heard since.
	stalled: bool,
}

impl Watchdog {
	/// A watch from `now`, the connection having received `received`
	/// datagrams.
	pub const fn new(received: u64, now: Instant) -> Self {
		Self { count: received, since: now, stalled: false }
	}

	/// Whether the connection was heard since the watch last looked: it
	/// has now received `received` datagrams, a count that moved. Looks
	/// without noting anything, for a caller that acts on a silence before
	/// [`Self::heard`] would note it as a stall.
	pub const fn moved(&self, received: u64) -> bool {
		received != self.count
	}

	/// Notes that the connection has received `received` datagrams by
	/// `now`: [`Liveness::Resumed`] when it was heard after it stalled,
	/// [`Liveness::Stalled`] once it went unheard for `quiet` (said once: it
	/// stays stalled until it is heard).
	pub fn heard(&mut self, received: u64, now: Instant, quiet: Duration) -> Option<Liveness> {
		if received != self.count {
			self.count = received;
			self.since = now;
			return std::mem::take(&mut self.stalled).then_some(Liveness::Resumed);
		}
		if !self.stalled && self.silent(now) >= quiet {
			self.stalled = true;
			return Some(Liveness::Stalled);
		}
		None
	}

	/// How long the connection has gone unheard by `now`.
	pub fn silent(&self, now: Instant) -> Duration {
		now.saturating_duration_since(self.since)
	}

	/// Starts the silence over at `now` from `received` datagrams: after
	/// the device slept, its clocks stopped, so the silence counted so far
	/// says nothing of the path. A stall stays until the connection is
	/// heard.
	pub const fn reset(&mut self, received: u64, now: Instant) {
		self.count = received;
		self.since = now;
	}

	/// Whether the connection stalled and has not been heard since.
	pub const fn is_stalled(&self) -> bool {
		self.stalled
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn udp_bind_requests_large_buffers_and_can_bind_a_wildcard() -> io::Result<()> {
		let addr = SocketAddr::from(([127, 0, 0, 1], 0));
		let socket = bind_udp(addr)?;
		let buffers = socket2::SockRef::from(&socket);
		assert!(buffers.send_buffer_size()? >= 64 << 10);
		assert!(buffers.recv_buffer_size()? >= 64 << 10);
		let wildcard = bind_dual_stack_udp(0)?.local_addr()?;
		assert!(wildcard.ip().is_unspecified());
		assert_ne!(wildcard.port(), 0);
		Ok(())
	}

	/// A watch notes a stall once, at exactly the quiet window and not a
	/// millisecond before, and the first datagram after it ends the stall;
	/// datagrams while it is live change nothing.
	#[test]
	fn a_watch_stalls_at_the_quiet_window_once_and_resumes_when_heard() {
		let start = Instant::now();
		let at = |ms: u64| start + Duration::from_millis(ms);
		let mut watch = Watchdog::new(5, start);
		assert_eq!(watch.heard(5, at(2_999), STALL), None);
		assert_eq!(watch.silent(at(2_999)), Duration::from_millis(2_999));
		assert_eq!(watch.heard(5, at(3_000), STALL), Some(Liveness::Stalled));
		assert!(watch.is_stalled());
		assert_eq!(watch.heard(5, at(9_000), STALL), None, "a stall is said once");
		assert!(!watch.moved(5));
		assert!(watch.moved(6));
		assert_eq!(watch.heard(6, at(9_250), STALL), Some(Liveness::Resumed));
		assert!(!watch.is_stalled());
		assert_eq!(watch.silent(at(9_250)), Duration::ZERO);
		assert_eq!(watch.heard(7, at(9_500), STALL), None, "heard while live");
		// The silence counts from the last datagram.
		assert_eq!(watch.heard(7, at(12_499), STALL), None);
		assert_eq!(watch.heard(7, at(12_500), STALL), Some(Liveness::Stalled));
	}

	/// Starting over restarts the silence from the count given, keeping a
	/// stall until the connection is heard; a shorter quiet window (a
	/// device that just woke) stalls sooner.
	#[test]
	fn a_watch_started_over_counts_silence_afresh_and_keeps_its_stall() {
		let start = Instant::now();
		let at = |ms: u64| start + Duration::from_millis(ms);
		let mut watch = Watchdog::new(0, start);
		watch.reset(4, at(10_000));
		assert_eq!(watch.silent(at(10_000)), Duration::ZERO);
		assert!(!watch.moved(4), "the count given is the one heard");
		let wake = Duration::from_millis(1_500);
		assert_eq!(watch.heard(4, at(11_499), wake), None);
		assert_eq!(watch.heard(4, at(11_500), wake), Some(Liveness::Stalled));
		watch.reset(4, at(20_000));
		assert!(watch.is_stalled(), "starting over keeps the stall");
		assert_eq!(watch.heard(4, at(30_000), STALL), None, "and says it once");
		assert_eq!(watch.heard(5, at(30_250), STALL), Some(Liveness::Resumed));
	}

	/// No wait before the first attempt, 200 to 250 ms before the second,
	/// doubling to at most 2 s, each at most a fifth short of its base.
	#[test]
	fn reconnects_back_off_from_nothing_to_two_seconds_less_a_fifth_at_most() {
		assert_eq!(backoff(0), Duration::ZERO);
		assert_eq!(backoff(1), Duration::ZERO);
		for _ in 0..64 {
			let second = backoff(2);
			assert!(
				(Duration::from_millis(200)..=Duration::from_millis(250)).contains(&second),
				"{second:?}"
			);
			for (attempt, base) in [(3, 500), (4, 1_000), (5, 2_000), (6, 2_000), (40, 2_000)] {
				let wait = backoff(attempt);
				let base = Duration::from_millis(base);
				assert!(
					(base.saturating_sub(base / 5)..=base).contains(&wait),
					"attempt {attempt}: {wait:?}"
				);
			}
			assert!(backoff(u32::MAX) <= Duration::from_secs(2));
		}
	}

	/// A reconnect's login gets 4 s, then 8 s, then 16 s from the third
	/// attempt on, and at least eight round trips of a slow link from the
	/// first: a 1 s link's first attempt gets 8 s, not 4 s.
	#[test]
	fn reconnect_logins_grow_with_attempts_and_slow_round_trips() {
		let secs = Duration::from_secs;
		assert_eq!(reconnect_deadline(0, None), secs(4));
		assert_eq!(reconnect_deadline(1, None), secs(4));
		assert_eq!(reconnect_deadline(2, None), secs(8));
		assert_eq!(reconnect_deadline(3, None), secs(16));
		assert_eq!(reconnect_deadline(u32::MAX, None), secs(16));
		assert_eq!(reconnect_deadline(1, Some(Duration::from_millis(50))), secs(4));
		assert_eq!(reconnect_deadline(1, Some(secs(1))), secs(8));
		assert_eq!(reconnect_deadline(2, Some(secs(1))), secs(8));
		assert_eq!(reconnect_deadline(1, Some(secs(3))), secs(24));
		assert_eq!(reconnect_deadline(1, Some(Duration::MAX)), Duration::MAX);
	}

	/// A connection counts as stalled after 3 s, or four round trips on a
	/// path slower than 750 ms.
	#[test]
	fn a_stall_takes_three_seconds_or_four_slow_round_trips() {
		assert_eq!(stall_after(None), STALL);
		assert_eq!(stall_after(Some(Duration::from_millis(20))), STALL);
		assert_eq!(stall_after(Some(Duration::from_millis(750))), STALL);
		assert_eq!(stall_after(Some(Duration::from_secs(1))), Duration::from_secs(4));
		assert_eq!(stall_after(Some(Duration::MAX)), Duration::MAX);
	}
}
