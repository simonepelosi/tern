//! Faults on the wire: injected by a UDP forwarder on loopback ([`Shim`]).
//!
//! Placed between
//! a dialer and a node, losing, delaying, reordering or swallowing their
//! datagrams as a test tells it ([`Fault`]), over a link as slow as the
//! test sets ([`Shim::set_latency`]). Races, stalls and resumes play out
//! over real QUIC without root or network namespaces.
//!
//! # Example
//! ```ignore
//! let shim = Shim::start(node_addr).await?;
//! let way = Way::from(shim.addr());
//! shim.set(Fault::Blackhole); // the path dies
//! shim.set(Fault::Pass); // and comes back
//! ```

use std::{
	cmp::{self, Reverse},
	collections::{BinaryHeap, HashMap, hash_map::Entry},
	io,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use parking_lot::Mutex;
use tokio::{
	net::UdpSocket,
	task::{JoinHandle, JoinSet},
	time::{Instant, sleep_until},
};

/// What a [`Shim`] does to every datagram, either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fault {
	/// Forwards it.
	#[default]
	Pass,
	/// Drops it: a path that died.
	Blackhole,
	/// Drops it with this chance, in percent (100 or more: every one).
	Drop(u8),
	/// Drops the one that is this many-th toward the target (from 1, counted
	/// from the shim's start), and forwards every other.
	Lose(u32),
	/// Forwards it this much later.
	Delay(Duration),
	/// Forwards every `every`-th datagram `late` after the rest, so those
	/// that follow it within `late` overtake it: reordering, as when a
	/// sender's transmit queues interleave.
	Reorder {
		/// Which datagrams are late: every this many-th.
		every: u8,
		/// How much later they go on than the rest.
		late:  Duration,
	},
}

impl Fault {
	/// How long the `nth` datagram of its direction `way` waits, beyond the
	/// link's latency, before it goes on; `None` when it is dropped.
	fn delay(self, way: usize, nth: u32) -> Option<Duration> {
		match self {
			Self::Pass => Some(Duration::ZERO),
			Self::Blackhole => None,
			Self::Drop(percent) => (roll() >= u32::from(percent)).then_some(Duration::ZERO),
			Self::Lose(lost) => (way != TOWARD || nth != lost).then_some(Duration::ZERO),
			Self::Delay(delay) => Some(delay),
			Self::Reorder { every, late } => {
				let held = every > 0 && nth.is_multiple_of(u32::from(every));
				Some(if held { late } else { Duration::ZERO })
			},
		}
	}
}

/// A number from 0 to 99, at random.
fn roll() -> u32 {
	let mut bytes = [0u8; 4];
	let _ = getrandom::fill(&mut bytes);
	u32::from_le_bytes(bytes) % 100
}

/// The index of datagrams toward the target in [`Wire::dropped`].
const TOWARD: usize = 0;
/// The index of datagrams back to senders in [`Wire::dropped`].
const BACK: usize = 1;

/// What a shim's handle sets and its forwarders read.
#[derive(Default)]
struct Wire {
	/// What happens to datagrams.
	fault:   Mutex<Fault>,
	/// The one-way delay every datagram has on top of the fault: toward
	/// the target, and back.
	latency: Mutex<[Duration; 2]>,
	/// How many datagrams were dropped toward the target, and back.
	dropped: [AtomicU64; 2],
}

/// A UDP forwarder on loopback in front of a target.
///
/// For tests that need a
/// path to fail, lose, lag or reorder on command: dial [`Shim::addr`]
/// instead of the target, and [`Shim::set`] says what happens to the
/// datagrams, either way, from then on. Each address that sends to the
/// shim gets a socket of its own toward the target, so the target tells
/// senders apart (and sees a sender that moved to a fresh socket migrate).
/// Stops when dropped, datagrams it still delays included.
pub struct Shim {
	/// Where senders send.
	addr: SocketAddr,
	/// What happens to datagrams.
	wire: Arc<Wire>,
	/// The forwarder.
	task: JoinHandle<()>,
}

impl Shim {
	/// A shim in front of `target` on the loopback address of its family,
	/// passing everything at once, running on the current tokio runtime.
	///
	/// # Errors
	/// When its socket cannot be bound.
	pub async fn start(target: SocketAddr) -> io::Result<Self> {
		let front = Arc::new(UdpSocket::bind(loopback(target)).await?);
		let addr = front.local_addr()?;
		let wire = Arc::new(Wire::default());
		let task = tokio::spawn(forward(front, target, Arc::clone(&wire)));
		Ok(Self { addr, wire, task })
	}

	/// The address to dial in place of the target.
	pub const fn addr(&self) -> SocketAddr {
		self.addr
	}

	/// Does `fault` to every datagram from now on.
	pub fn set(&self, fault: Fault) {
		*self.wire.fault.lock() = fault;
	}

	/// Delays every datagram from now on, either way and in order, by
	/// `latency` on top of the fault: a link's one-way delay, so round
	/// trips outweigh the scheduling noise of a loaded test host.
	pub fn set_latency(&self, latency: Duration) {
		self.set_latencies(latency, latency);
	}

	/// Delays every datagram from now on by `toward` on its way to the
	/// target and by `back` on its way to the sender: a link slower one way
	/// than the other, so the two ends see its packets arrive in another
	/// order.
	pub fn set_latencies(&self, toward: Duration, back: Duration) {
		let mut latency = [Duration::ZERO; 2];
		latency[TOWARD] = toward;
		latency[BACK] = back;
		*self.wire.latency.lock() = latency;
	}

	/// How many datagrams the shim dropped so far: toward the target, and
	/// back to the senders.
	pub fn dropped(&self) -> (u64, u64) {
		let count = |way: usize| self.wire.dropped[way].load(Ordering::Relaxed);
		(count(TOWARD), count(BACK))
	}
}

impl Drop for Shim {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Port 0 on the loopback address of `target`'s family.
const fn loopback(target: SocketAddr) -> SocketAddr {
	let ip = match target {
		SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
		SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
	};
	SocketAddr::new(ip, 0)
}

/// Whether a receive failed for an ICMP error an earlier send drew (some
/// systems report one on the next receive), which ends nothing.
fn transient(error: &io::Error) -> bool {
	matches!(error.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused)
}

/// A datagram waiting to go on.
struct Due {
	/// When it goes.
	at:       Instant,
	/// Its place among those due at the same instant (arrival order).
	seq:      u64,
	/// The socket it leaves from.
	socket:   Arc<UdpSocket>,
	/// Where it goes.
	to:       SocketAddr,
	/// The datagram.
	datagram: Vec<u8>,
}

impl PartialEq for Due {
	fn eq(&self, other: &Self) -> bool {
		(self.at, self.seq) == (other.at, other.seq)
	}
}

impl Eq for Due {}

impl PartialOrd for Due {
	fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for Due {
	fn cmp(&self, other: &Self) -> cmp::Ordering {
		(self.at, self.seq).cmp(&(other.at, other.seq))
	}
}

/// One direction of a shim: the datagrams it delays, sent in the order
/// they fall due.
#[derive(Default)]
struct Line {
	/// How many datagrams came this way (what [`Fault::Lose`] and
	/// [`Fault::Reorder`] count).
	seen:  u32,
	/// How many datagrams were queued (their [`Due::seq`]).
	seq:   u64,
	/// The delayed datagrams, earliest first.
	queue: BinaryHeap<Reverse<Due>>,
}

impl Line {
	/// Takes a datagram for `to` from `socket`, as `wire` says: drops it,
	/// sends it at once (nothing delayed ahead of it), or queues it.
	async fn take(
		&mut self,
		socket: &Arc<UdpSocket>,
		to: SocketAddr,
		datagram: &[u8],
		wire: &Wire,
		way: usize,
	) {
		self.seen = self.seen.wrapping_add(1);
		let fault = *wire.fault.lock();
		let Some(delay) = fault.delay(way, self.seen) else {
			wire.dropped[way].fetch_add(1, Ordering::Relaxed);
			return;
		};
		let wait = wire.latency.lock()[way] + delay;
		if wait.is_zero() && self.queue.is_empty() {
			let _ = socket.send_to(datagram, to).await;
			return;
		}
		self.seq += 1;
		self.queue.push(Reverse(Due {
			at: Instant::now() + wait,
			seq: self.seq,
			socket: Arc::clone(socket),
			to,
			datagram: datagram.to_vec(),
		}));
	}

	/// When the earliest delayed datagram is due.
	fn next(&self) -> Option<Instant> {
		self.queue.peek().map(|Reverse(due)| due.at)
	}

	/// Sends every delayed datagram now due, earliest first.
	async fn send_due(&mut self) {
		let now = Instant::now();
		while self.queue.peek().is_some_and(|Reverse(due)| due.at <= now) {
			if let Some(Reverse(due)) = self.queue.pop() {
				let _ = due.socket.send_to(&due.datagram, due.to).await;
			}
		}
	}
}

/// Forwards what senders send to `front` on to `target`, each from a socket
/// of its own, and the target's answers back to them, as `wire` says.
async fn forward(front: Arc<UdpSocket>, target: SocketAddr, wire: Arc<Wire>) {
	let mut toward: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
	// The answers' carriers, stopped with this task.
	let mut back = JoinSet::new();
	let mut buf = vec![0u8; usize::from(u16::MAX)];
	let mut line = Line::default();
	loop {
		let next = line.next();
		tokio::select! {
			received = front.recv_from(&mut buf) => {
				let (len, from) = match received {
					Ok(received) => received,
					Err(error) if transient(&error) => continue,
					Err(_) => return,
				};
				let upstream = match toward.entry(from) {
					Entry::Occupied(entry) => Arc::clone(entry.get()),
					Entry::Vacant(entry) => {
						let Ok(socket) = UdpSocket::bind(loopback(target)).await else {
							continue;
						};
						let socket = Arc::clone(entry.insert(Arc::new(socket)));
						back.spawn(answer(
							Arc::clone(&socket),
							Arc::clone(&front),
							from,
							Arc::clone(&wire),
						));
						socket
					},
				};
				line.take(&upstream, target, &buf[..len], &wire, TOWARD).await;
			},
			() = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
				line.send_due().await;
			},
		}
	}
}

/// Carries what the target sends to `upstream` back through `front` to
/// `sender`, as `wire` says.
async fn answer(
	upstream: Arc<UdpSocket>,
	front: Arc<UdpSocket>,
	sender: SocketAddr,
	wire: Arc<Wire>,
) {
	let mut buf = vec![0u8; usize::from(u16::MAX)];
	let mut line = Line::default();
	loop {
		let next = line.next();
		tokio::select! {
			received = upstream.recv_from(&mut buf) => {
				let len = match received {
					Ok((len, _)) => len,
					Err(error) if transient(&error) => continue,
					Err(_) => return,
				};
				line.take(&front, sender, &buf[..len], &wire, BACK).await;
			},
			() = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
				line.send_due().await;
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An echo server on loopback.
	async fn echo() -> SocketAddr {
		let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
			.await
			.expect("bind");
		let addr = socket.local_addr().expect("address");
		tokio::spawn(async move {
			let mut buf = [0u8; 64];
			while let Ok((len, from)) = socket.recv_from(&mut buf).await {
				let _ = socket.send_to(&buf[..len], from).await;
			}
		});
		addr
	}

	/// How long `client`'s datagram took to come back through `shim`, if it
	/// did within `wait`.
	async fn round_trip(client: &UdpSocket, shim: &Shim, wait: Duration) -> Option<Duration> {
		let sent = Instant::now();
		client.send_to(b"ping", shim.addr()).await.expect("send");
		let mut buf = [0u8; 64];
		let heard = tokio::time::timeout(wait, client.recv_from(&mut buf)).await;
		heard.ok().and_then(Result::ok).map(|_| sent.elapsed())
	}

	/// A shim forwards both ways, swallows everything in a blackhole, loses
	/// what its odds say (and counts it) and holds each datagram back for
	/// its delay and the link's latency, either way, as it is told at the
	/// time.
	#[tokio::test]
	async fn a_shim_passes_swallows_loses_and_delays_as_told() {
		let shim = Shim::start(echo().await).await.expect("shim");
		let client = UdpSocket::bind(loopback(shim.addr()))
			.await
			.expect("client");
		let (wait, gone) = (Duration::from_secs(2), Duration::from_millis(100));
		assert!(round_trip(&client, &shim, wait).await.is_some(), "passes");
		shim.set(Fault::Blackhole);
		assert_eq!(round_trip(&client, &shim, gone).await, None, "swallows");
		shim.set(Fault::Drop(100));
		assert_eq!(round_trip(&client, &shim, gone).await, None, "loses every one");
		assert_eq!(shim.dropped(), (2, 0), "counts what it dropped, by direction");
		shim.set(Fault::Drop(0));
		assert!(round_trip(&client, &shim, wait).await.is_some(), "loses none");
		let delay = Duration::from_millis(50);
		shim.set(Fault::Delay(delay));
		let took = round_trip(&client, &shim, wait)
			.await
			.expect("delayed, not lost");
		println!("MEASURE shim.delayed_round_trip_ms={:.1}", took.as_secs_f64() * 1e3);
		assert!(took >= delay * 2, "held back each way: {took:?}");
		shim.set(Fault::Pass);
		shim.set_latency(delay);
		let took = round_trip(&client, &shim, wait)
			.await
			.expect("slow, not lost");
		assert!(took >= delay * 2, "the latency each way: {took:?}");
	}

	/// Reordering sends every third datagram later than the rest, so the
	/// ones after it overtake it: 1..=8 reach the target as 1 2 4 5 7 8 3 6,
	/// and no datagram is lost.
	#[tokio::test]
	async fn a_reordering_shim_lets_later_datagrams_overtake() {
		let target = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
			.await
			.expect("target");
		let shim = Shim::start(target.local_addr().expect("address"))
			.await
			.expect("shim");
		shim.set(Fault::Reorder { every: 3, late: Duration::from_millis(100) });
		let client = UdpSocket::bind(loopback(shim.addr()))
			.await
			.expect("client");
		for n in 1..=8u8 {
			client.send_to(&[n], shim.addr()).await.expect("send");
		}
		let mut heard = Vec::new();
		let mut buf = [0u8; 64];
		for _ in 0..8 {
			let (len, _) = tokio::time::timeout(Duration::from_secs(2), target.recv_from(&mut buf))
				.await
				.expect("every datagram arrives")
				.expect("receive");
			heard.extend_from_slice(&buf[..len]);
		}
		assert_eq!(heard, [1, 2, 4, 5, 7, 8, 3, 6]);
	}
}
