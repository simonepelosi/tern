//! Tagged UDP probes that open NAT mappings before QUIC uses the path.
//!
//! Every probe is `[PUNCH_MAGIC][kind][tag_len][tag][zero padding]`. The
//! leading zero byte clears QUIC's fixed bit (RFC 7983 demultiplexing), so a
//! late probe never becomes a QUIC packet, and the length-prefixed tag lets
//! [`PunchDemux`] route a packet to its attempt without trying every
//! attempt's [`Probes`].

use std::{
	collections::HashMap,
	io,
	net::{Ipv4Addr, SocketAddr},
	ops::RangeInclusive,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use parking_lot::Mutex;
use tokio::{
	net::UdpSocket,
	task::{AbortHandle, JoinSet},
	time::{Instant, MissedTickBehavior, interval, sleep_until, timeout_at},
};

use crate::punch::{
	mux::{PUNCH_MAGIC, RawPacket, UdpHandle},
	types::Method,
};

/// QUIC refuses paths that cannot carry 1200-byte UDP payloads (RFC 9000
/// §14).
pub const QUIC_MIN_DATAGRAM: usize = 1200;
/// How long a side that has proved its path keeps answering so the peer can
/// prove it too.
pub const LINGER: Duration = Duration::from_millis(500);
/// The longest tag a probe carries; longer tags are cut to this.
pub const MAX_TAG: usize = 200;
/// Maximum small [`Kind::Ping`] probes [`punch_shared`] sends to an
/// [`Target::Unvouched`] candidate before a probe carrying the attempt's
/// tag arrives from it.
///
/// Five ~48-byte pings (about 240 bytes in total, smaller than the sealed
/// knock) prevent reflection and amplification while tolerating initial
/// packet loss.
pub const UNVOUCHED_PINGS: u8 = 5;
/// Cadence of budgeted [`Kind::Ping`] probes to a [`Target::Unvouched`]
/// candidate: every sixth [`PUNCH_INTERVAL`] tick (450 ms).
///
/// The first ping leaves immediately to open the host's NAT before the
/// client even receives the answer; the five pings span 0..1800 ms, keeping
/// the mapping open across the client's 2 s direct punch window before
/// relay fallback at roughly two packets per second.
pub const UNVOUCHED_INTERVAL: Duration = Duration::from_millis(450);

/// Magic, kind and tag length.
const HEADER: usize = PUNCH_MAGIC.len() + 2;
/// Spray cadence of [`punch_shared`].
const PUNCH_INTERVAL: Duration = Duration::from_millis(75);
/// How many [`PUNCH_INTERVAL`] ticks separate two unvouched pings.
const UNVOUCHED_STRIDE: u32 = 6;
/// Answering after both directions carried a 1200-byte probe, for
/// retransmits already in flight.
const SETTLE: Duration = Duration::from_millis(100);
/// The most peer-reflexive targets [`punch_shared`] learns.
const MAX_TARGETS: usize = 32;
/// Ping cadence of every hard-side socket.
const HARD_INTERVAL: Duration = Duration::from_millis(400);
/// Quiet time on the winning hard-side socket after which the exchange is
/// over.
const HARD_LINGER: Duration = Duration::from_millis(250);
/// About 300 random-port probes per second from the easy side.
const EASY_INTERVAL: Duration = Duration::from_nanos(3_333_333);
/// Easy-side resend cadence of `Select` and `Big` once a port answered.
const EASY_RESEND: Duration = Duration::from_millis(100);
/// Queue of one attempt's inbox.
const INBOX_CAPACITY: usize = 256;
/// Queue between the hard-side readers and their attempt.
const HARD_QUEUE: usize = 1024;
/// Receive buffer: larger than any probe.
const BUFFER: usize = 1500;

/// A probe's operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// Ask the receiver to reply on the observed path.
	Ping     = 0,
	/// Answer a ping.
	Pong     = 1,
	/// Select this hard-side socket as the port-guessing winner.
	Select   = 2,
	/// Acknowledge the selected socket.
	Selected = 3,
	/// A ping padded to [`QUIC_MIN_DATAGRAM`] bytes: checks the path can carry
	/// QUIC.
	Big      = 4,
	/// Answer a [`Kind::Big`] (small: only the forward direction's size is
	/// under test).
	BigPong  = 5,
}

impl Kind {
	/// Every kind, in wire order.
	pub const ALL: [Self; 6] =
		[Self::Ping, Self::Pong, Self::Select, Self::Selected, Self::Big, Self::BigPong];

	/// The kind a wire byte names.
	const fn from_byte(byte: u8) -> Option<Self> {
		match byte {
			0 => Some(Self::Ping),
			1 => Some(Self::Pong),
			2 => Some(Self::Select),
			3 => Some(Self::Selected),
			4 => Some(Self::Big),
			5 => Some(Self::BigPong),
			_ => None,
		}
	}
}

/// What went wrong on a probed path.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
	/// A socket could not be bound or read.
	#[error("UDP probe socket: {0}")]
	Io(#[from] io::Error),
	/// No path answered before the deadline.
	#[error("no UDP path answered before the deadline")]
	Timeout,
	/// The path answers small probes but drops QUIC-sized datagrams.
	#[error("the path to {0} passes small probes but drops {QUIC_MIN_DATAGRAM}-byte datagrams")]
	MtuFailed(SocketAddr),
	/// The probe source (socket readers or demultiplexer) stopped.
	#[error("the UDP probe source closed")]
	Closed,
	/// The tag is longer than [`MAX_TAG`] bytes.
	#[error("probe tag longer than {MAX_TAG} bytes")]
	InvalidTag,
}

/// The tag of one attempt's method: `"<method>:<attempt>"`, at most
/// [`MAX_TAG`] bytes.
pub fn attempt_tag(attempt: &str, method: Method) -> Vec<u8> {
	let mut tag = format!("{}:{attempt}", method.name()).into_bytes();
	tag.truncate(MAX_TAG);
	tag
}

/// The kind and exact (unpadded) tag of a probe; `None` for anything else.
pub fn parse_raw(packet: &[u8]) -> Option<(Kind, &[u8])> {
	let ([kind, len], rest) = packet.strip_prefix(PUNCH_MAGIC)?.split_first_chunk::<2>()?;
	let len = usize::from(*len);
	if len > MAX_TAG {
		return None;
	}
	let kind = Kind::from_byte(*kind)?;
	let (tag, padding) = rest.split_at_checked(len)?;
	padding.iter().all(|&b| b == 0).then_some((kind, tag))
}

/// `tag` cut to [`MAX_TAG`] bytes.
fn clamp(tag: &[u8]) -> &[u8] {
	tag.get(..MAX_TAG).unwrap_or(tag)
}

/// One probe of `kind` carrying `tag` (at most [`MAX_TAG`] bytes).
fn encode(kind: Kind, tag: &[u8]) -> Vec<u8> {
	let len = if kind == Kind::Big {
		QUIC_MIN_DATAGRAM
	} else {
		HEADER + tag.len()
	};
	let mut packet = Vec::with_capacity(len);
	packet.extend_from_slice(PUNCH_MAGIC);
	packet.push(kind as u8);
	packet.push(tag.len() as u8);
	packet.extend_from_slice(tag);
	packet.resize(len, 0);
	packet
}

/// One attempt's pre-encoded probes and the exact tag it accepts.
pub struct Probes {
	tag:     Vec<u8>,
	packets: [Vec<u8>; 6],
}

impl Probes {
	/// Encodes every kind's packet once (tags past [`MAX_TAG`] bytes are cut).
	pub fn new(tag: &[u8]) -> Self {
		let tag = clamp(tag);
		Self { tag: tag.to_vec(), packets: Kind::ALL.map(|kind| encode(kind, tag)) }
	}

	/// The encoded packet of `kind`.
	pub fn packet(&self, kind: Kind) -> &[u8] {
		&self.packets[kind as usize]
	}

	/// The kind of a probe carrying exactly this attempt's tag.
	pub fn parse(&self, packet: &[u8]) -> Option<Kind> {
		parse_raw(packet).and_then(|(kind, tag)| (tag == self.tag).then_some(kind))
	}
}

/// Where one registered tag's probes go.
struct Route {
	/// Tells a re-registration of the same tag from the one it replaced.
	id: u64,
	tx: flume::Sender<(Kind, SocketAddr)>,
}

type Routes = Arc<Mutex<HashMap<Vec<u8>, Route>>>;

/// The demultiplexing task: aborted, and every inbox closed, with the last
/// [`PunchDemux`].
struct Task {
	handle: AbortHandle,
	routes: Routes,
}

impl Drop for Task {
	fn drop(&mut self) {
		self.handle.abort();
		self.routes.lock().clear();
	}
}

/// Routes the shared socket's probes to concurrent attempts by tag.
#[derive(Clone)]
pub struct PunchDemux {
	routes: Routes,
	_task:  Arc<Task>,
}

impl PunchDemux {
	/// Starts routing the probes of `rx` ([`UdpHandle::punch_rx`]).
	///
	/// A full inbox drops its probes, so one stalled attempt never holds up
	/// the others.
	pub fn new(rx: flume::Receiver<RawPacket>) -> Self {
		let routes = Routes::default();
		let task = tokio::spawn({
			let routes = Arc::clone(&routes);
			async move {
				while let Ok(packet) = rx.recv_async().await {
					let Some((kind, tag)) = parse_raw(&packet.data) else {
						continue;
					};
					if let Some(route) = routes.lock().get(tag) {
						let _ = route.tx.try_send((kind, packet.from));
					}
				}
				// The socket is gone: close every inbox.
				routes.lock().clear();
			}
		});
		let task = Task { handle: task.abort_handle(), routes: Arc::clone(&routes) };
		Self { routes, _task: Arc::new(task) }
	}

	/// The inbox of `tag`'s probes (cut to [`MAX_TAG`] bytes), replacing any
	/// earlier registration of it.
	pub fn register(&self, mut tag: Vec<u8>) -> ProbeInbox {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		tag.truncate(MAX_TAG);
		let id = NEXT.fetch_add(1, Ordering::Relaxed);
		let (tx, rx) = flume::bounded(INBOX_CAPACITY);
		self.routes.lock().insert(tag.clone(), Route { id, tx });
		ProbeInbox { tag, id, rx, routes: Arc::clone(&self.routes) }
	}
}

/// One attempt's probes from a [`PunchDemux`]; unregisters on drop.
pub struct ProbeInbox {
	tag:    Vec<u8>,
	id:     u64,
	rx:     flume::Receiver<(Kind, SocketAddr)>,
	routes: Routes,
}

impl ProbeInbox {
	/// The next probe and its source; `None` once the demultiplexer stopped.
	pub async fn recv(&self) -> Option<(Kind, SocketAddr)> {
		self.rx.recv_async().await.ok()
	}

	/// The tag this inbox receives.
	pub fn tag(&self) -> &[u8] {
		&self.tag
	}
}

impl Drop for ProbeInbox {
	fn drop(&mut self) {
		let mut routes = self.routes.lock();
		if routes
			.get(self.tag.as_slice())
			.is_some_and(|route| route.id == self.id)
		{
			routes.remove(self.tag.as_slice());
		}
	}
}

/// A candidate address for [`punch_shared`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
	/// Backed by the relay or the peer's pinned key: probed at full cadence.
	Vouched(SocketAddr),
	/// Claimed in another address family than the relay observed: probed with
	/// at most [`UNVOUCHED_PINGS`] small [`Kind::Ping`]s at
	/// [`UNVOUCHED_INTERVAL`] until a probe carrying the attempt's tag
	/// arrives from it.
	Unvouched(SocketAddr),
}

impl Target {
	/// The candidate's socket address.
	#[must_use]
	pub const fn addr(self) -> SocketAddr {
		match self {
			Self::Vouched(addr) | Self::Unvouched(addr) => addr,
		}
	}

	/// Whether this candidate is vouched for.
	#[must_use]
	pub const fn is_vouched(self) -> bool {
		matches!(self, Self::Vouched(_))
	}
}

/// An unvouched candidate with a remaining [`Kind::Ping`] budget.
struct Unvouched {
	addr:      SocketAddr,
	remaining: u8,
}

/// `addr` with an IPv4-mapped address as plain `IPv4`.
const fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Sprays pings every 75ms over the shared socket, learns peer-reflexive
/// paths, and confirms on the first pong; then requires a 1200-byte probe to
/// round-trip, since QUIC cannot use the path otherwise.
///
/// [`Target::Unvouched`] candidates receive at most [`UNVOUCHED_PINGS`]
/// small [`Kind::Ping`] probes spaced by [`UNVOUCHED_INTERVAL`] (and never
/// [`Kind::Big`]) until a probe carrying the attempt's tag arrives from that
/// address; from then on they are promoted to normal targets.
///
/// Returns as soon as the sized probe round-trips. A background task keeps
/// answering pings and sized probes for up to [`LINGER`] (or a short settle
/// if the peer's sized probe already arrived), never past `deadline`.
///
/// # Errors
/// [`ProbeError::Timeout`] when no pong came before `deadline`,
/// [`ProbeError::MtuFailed`] when the confirmed path drops 1200-byte
/// datagrams, [`ProbeError::Closed`] when the inbox closed.
pub async fn punch_shared(
	udp: &UdpHandle,
	inbox: ProbeInbox,
	targets: Vec<Target>,
	deadline: Instant,
) -> Result<SocketAddr, ProbeError> {
	let probes = Probes::new(inbox.tag());
	let mut vouched = Vec::new();
	let mut unvouched: Vec<Unvouched> = Vec::new();
	for target in targets {
		match target {
			Target::Vouched(addr) => {
				let key = canonical(addr);
				if !vouched.iter().any(|&v| canonical(v) == key) {
					vouched.push(addr);
				}
			},
			Target::Unvouched(addr) => {
				let key = canonical(addr);
				if !unvouched.iter().any(|u| canonical(u.addr) == key) {
					unvouched.push(Unvouched { addr, remaining: UNVOUCHED_PINGS });
				}
			},
		}
	}
	unvouched.retain(|u| !vouched.iter().any(|&v| canonical(v) == canonical(u.addr)));

	let mut confirmed: Option<SocketAddr> = None;
	let mut answered_big = false;
	let mut ticks: u32 = 0;
	let mut tick = interval(PUNCH_INTERVAL);
	tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
	loop {
		tokio::select! {
			() = sleep_until(deadline) => {
				return Err(confirmed.map_or(ProbeError::Timeout, ProbeError::MtuFailed));
			}
			_ = tick.tick() => match confirmed {
				Some(peer) => {
					let _ = udp.send_raw(peer, probes.packet(Kind::Big)).await;
				}
				None => {
					for &target in &vouched {
						// A candidate may be unroutable while another one works.
						let _ = udp.send_raw(target, probes.packet(Kind::Ping)).await;
					}
					if ticks.is_multiple_of(UNVOUCHED_STRIDE) && !unvouched.is_empty() {
						for target in &mut unvouched {
							target.remaining -= 1;
							let _ = udp.send_raw(target.addr, probes.packet(Kind::Ping)).await;
						}
						unvouched.retain(|target| target.remaining > 0);
					}
					ticks = ticks.wrapping_add(1);
				}
			},
			event = inbox.recv() => {
				let (kind, source) = event.ok_or(ProbeError::Closed)?;
				let key = canonical(source);
				unvouched.retain(|target| canonical(target.addr) != key);
				match kind {
					Kind::Ping => {
						let _ = udp.send_raw(source, probes.packet(Kind::Pong)).await;
						if vouched.len() < MAX_TARGETS
							&& !vouched.iter().any(|&v| canonical(v) == key)
						{
							vouched.push(source);
						}
					}
					Kind::Big => {
						let _ = udp.send_raw(source, probes.packet(Kind::BigPong)).await;
						answered_big = true;
						if vouched.len() < MAX_TARGETS
							&& !vouched.iter().any(|&v| canonical(v) == key)
						{
							vouched.push(source);
						}
					}
					Kind::Pong if confirmed.is_none() => {
						confirmed = Some(source);
						let _ = udp.send_raw(source, probes.packet(Kind::Big)).await;
					}
					Kind::BigPong if confirmed == Some(source) => {
						let linger_until = (Instant::now() + if answered_big { SETTLE } else { LINGER }).min(deadline);
						spawn_linger(udp.clone(), inbox, probes, linger_until);
						return Ok(source);
					}
					_ => {}
				}
			}
		}
	}
}

/// Keeps the attempt registered to answer trailing probes while QUIC starts.
fn spawn_linger(udp: UdpHandle, inbox: ProbeInbox, probes: Probes, linger_until: Instant) {
	tokio::spawn(timeout_at(linger_until, async move {
		while let Some((kind, source)) = inbox.recv().await {
			let reply = match kind {
				Kind::Ping => Kind::Pong,
				Kind::Big => Kind::BigPong,
				_ => continue,
			};
			let _ = udp.send_raw(source, probes.packet(reply)).await;
		}
	}));
}

/// The hard side of birthday-paradox port guessing: `socket_count` fresh
/// sockets ping the easy side's `target_easy` every 400ms until it selects
/// one of them.
///
/// Answers pings, the easy side's selection and its sized probe on the
/// winner; once the winner carried a 1200-byte probe and fell quiet for
/// 250ms, every reader stops and the winning socket is handed back alone.
///
/// # Errors
/// [`ProbeError::InvalidTag`] for a tag over [`MAX_TAG`] bytes,
/// [`ProbeError::Io`] when a socket cannot be bound,
/// [`ProbeError::Timeout`] when no socket was selected before `deadline`,
/// [`ProbeError::MtuFailed`] when the selected path never carried a sized
/// probe.
pub async fn port_guess_hard(
	target_easy: SocketAddr,
	tag: &[u8],
	socket_count: u16,
	deadline: Instant,
) -> Result<(UdpSocket, SocketAddr), ProbeError> {
	if tag.len() > MAX_TAG {
		return Err(ProbeError::InvalidTag);
	}
	let probes = Arc::new(Probes::new(tag));
	let count = usize::from(socket_count.max(1));
	let mut sockets = Vec::with_capacity(count);
	let (tx, rx) = flume::bounded(HARD_QUEUE);
	let mut readers = JoinSet::new();
	for index in 0..count {
		let socket = Arc::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?);
		sockets.push(Arc::clone(&socket));
		let tx = tx.clone();
		let probes = Arc::clone(&probes);
		readers.spawn(async move {
			let mut buf = [0; BUFFER];
			loop {
				match socket.recv_from(&mut buf).await {
					Ok((n, source)) => {
						if let Some(kind) = probes.parse(&buf[..n])
							&& tx.send_async((index, kind, source)).await.is_err()
						{
							break;
						}
					},
					Err(error) if transient(&error) => {},
					Err(_) => break,
				}
			}
		});
	}
	drop(tx);
	let mut tick = interval(HARD_INTERVAL);
	tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
	let mut winner: Option<(usize, SocketAddr)> = None;
	let mut answered_big = false;
	let mut quiet = deadline;
	let (index, peer) = loop {
		let stop = if answered_big {
			quiet.min(deadline)
		} else {
			deadline
		};
		tokio::select! {
			() = sleep_until(stop) => match winner {
				Some(won) if answered_big => break won,
				Some((_, peer)) => return Err(ProbeError::MtuFailed(peer)),
				None => return Err(ProbeError::Timeout),
			},
			_ = tick.tick() => match winner {
				Some((index, peer)) => {
					let _ = sockets[index].send_to(probes.packet(Kind::Selected), peer).await;
				}
				None => {
					for socket in &sockets {
						let _ = socket.send_to(probes.packet(Kind::Ping), target_easy).await;
					}
				}
			},
			event = rx.recv_async() => {
				let (index, kind, source) = event.map_err(|_| ProbeError::Closed)?;
				if winner.is_some_and(|won| won != (index, source)) {
					continue;
				}
				let socket = &sockets[index];
				match kind {
					Kind::Ping => {
						let _ = socket.send_to(probes.packet(Kind::Pong), source).await;
					}
					Kind::Select => {
						let _ = socket.send_to(probes.packet(Kind::Selected), source).await;
						winner.get_or_insert((index, source));
					}
					Kind::Big if winner.is_some() => {
						let _ = socket.send_to(probes.packet(Kind::BigPong), source).await;
						answered_big = true;
					}
					_ => {}
				}
				if winner.is_some() {
					quiet = Instant::now() + HARD_LINGER;
				}
			}
		}
	};
	// Join the aborted readers before handing the socket on: no other task may
	// consume its packets.
	readers.abort_all();
	while readers.join_next().await.is_some() {}
	let socket = sockets.swap_remove(index);
	drop(sockets);
	let socket = Arc::try_unwrap(socket).map_err(|_| ProbeError::Closed)?;
	crate::live::tune_udp(&socket2::SockRef::from(&socket));
	Ok((socket, peer))
}

/// The easy side of birthday-paradox port guessing on its own socket: sprays
/// pings at random ports of `target_ip` (from `port_range`, all of
/// 1024..=65535 by default) at about 300 per second.
///
/// A ping from the hard side is answered and pinged back (its source is a
/// peer-reflexive shortcut). The first port to pong is selected; once it
/// acknowledges, a 1200-byte probe must round-trip before the port counts.
///
/// # Errors
/// [`ProbeError::InvalidTag`] for a tag over [`MAX_TAG`] bytes,
/// [`ProbeError::Io`] when the socket fails or no randomness is available,
/// [`ProbeError::Timeout`] when no port was selected before `deadline`,
/// [`ProbeError::MtuFailed`] when the selected path never carried a sized
/// probe.
pub async fn port_guess_easy(
	socket: &UdpSocket,
	target_ip: Ipv4Addr,
	tag: &[u8],
	port_range: Option<RangeInclusive<u16>>,
	deadline: Instant,
) -> Result<SocketAddr, ProbeError> {
	if tag.len() > MAX_TAG {
		return Err(ProbeError::InvalidTag);
	}
	guess_easy(Path::Socket(socket), &Probes::new(tag), target_ip, port_range, deadline).await
}

/// [`port_guess_easy`] over the shared socket: sends through `udp` and
/// receives from `inbox`, so an easy-NAT host needs no extra socket.
///
/// # Errors
/// As [`port_guess_easy`], and [`ProbeError::Closed`] when the inbox closed.
pub async fn port_guess_easy_shared(
	udp: &UdpHandle,
	inbox: &ProbeInbox,
	target_ip: Ipv4Addr,
	port_range: Option<RangeInclusive<u16>>,
	deadline: Instant,
) -> Result<SocketAddr, ProbeError> {
	let probes = Probes::new(inbox.tag());
	guess_easy(Path::Shared(udp, inbox), &probes, target_ip, port_range, deadline).await
}

/// How the easy side sends and receives.
#[derive(Clone, Copy)]
enum Path<'a> {
	/// A socket of its own.
	Socket(&'a UdpSocket),
	/// The shared socket and this attempt's inbox.
	Shared(&'a UdpHandle, &'a ProbeInbox),
}

impl Path<'_> {
	async fn send(self, to: SocketAddr, packet: &[u8]) -> io::Result<()> {
		match self {
			Self::Socket(socket) => socket.send_to(packet, to).await.map(drop),
			Self::Shared(udp, _) => udp.send_raw(to, packet).await,
		}
	}

	/// The next probe of this attempt; `None` for a packet that is not one.
	async fn recv(
		self,
		buf: &mut [u8],
		probes: &Probes,
	) -> Result<Option<(Kind, SocketAddr)>, ProbeError> {
		match self {
			Self::Socket(socket) => match socket.recv_from(buf).await {
				Ok((n, source)) => Ok(probes.parse(&buf[..n]).map(|kind| (kind, source))),
				Err(error) if transient(&error) => Ok(None),
				Err(error) => Err(error.into()),
			},
			Self::Shared(_, inbox) => inbox.recv().await.map(Some).ok_or(ProbeError::Closed),
		}
	}
}

async fn guess_easy(
	path: Path<'_>,
	probes: &Probes,
	target_ip: Ipv4Addr,
	port_range: Option<RangeInclusive<u16>>,
	deadline: Instant,
) -> Result<SocketAddr, ProbeError> {
	let mut ports = Ports::new(port_range.unwrap_or(1024..=65535));
	let mut tick = interval(EASY_INTERVAL);
	tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
	let mut selected: Option<SocketAddr> = None;
	let mut confirmed = false;
	let mut resent = Instant::now();
	let mut buf = [0; BUFFER];
	loop {
		tokio::select! {
			() = sleep_until(deadline) => {
				return Err(match selected {
					Some(peer) if confirmed => ProbeError::MtuFailed(peer),
					_ => ProbeError::Timeout,
				});
			}
			_ = tick.tick() => if let Some(peer) = selected {
				if resent.elapsed() >= EASY_RESEND {
					let kind = if confirmed { Kind::Big } else { Kind::Select };
					let _ = path.send(peer, probes.packet(kind)).await;
					resent = Instant::now();
				}
			} else {
				let target = SocketAddr::from((target_ip, ports.sample()?));
				let _ = path.send(target, probes.packet(Kind::Ping)).await;
			},
			event = path.recv(&mut buf, probes) => {
				let Some((kind, source)) = event? else { continue };
				if selected.is_some_and(|peer| peer != source) {
					continue;
				}
				match kind {
					Kind::Ping => {
						let _ = path.send(source, probes.packet(Kind::Pong)).await;
						// An incoming ping is a peer-reflexive path worth probing back.
						let _ = path.send(source, probes.packet(Kind::Ping)).await;
					}
					Kind::Pong if !confirmed => {
						selected = Some(source);
						let _ = path.send(source, probes.packet(Kind::Select)).await;
						resent = Instant::now();
					}
					Kind::Selected if selected.is_some() && !confirmed => {
						confirmed = true;
						let _ = path.send(source, probes.packet(Kind::Big)).await;
						resent = Instant::now();
					}
					Kind::BigPong if confirmed => return Ok(source),
					_ => {}
				}
			}
		}
	}
}

/// Uniformly random ports of a range, from batched system randomness.
struct Ports {
	low:     u16,
	/// The range's size, 1..=65536.
	span:    u32,
	entropy: [[u8; 2]; 256],
	cursor:  usize,
}

impl Ports {
	fn new(range: RangeInclusive<u16>) -> Self {
		let (a, b) = range.into_inner();
		let (low, high) = (a.min(b), a.max(b));
		Self { low, span: u32::from(high - low) + 1, entropy: [[0; 2]; 256], cursor: 256 }
	}

	fn sample(&mut self) -> io::Result<u16> {
		// Rejection sampling: only candidates below the largest multiple of the
		// span keep every port equally likely.
		let limit = 0x1_0000 - 0x1_0000 % self.span;
		loop {
			if self.cursor == self.entropy.len() {
				getrandom::fill(self.entropy.as_flattened_mut()).map_err(io::Error::other)?;
				self.cursor = 0;
			}
			let candidate = u32::from(u16::from_be_bytes(self.entropy[self.cursor]));
			self.cursor += 1;
			if candidate < limit {
				return Ok(self.low + (candidate % self.span) as u16);
			}
		}
	}
}

/// Receive errors that are ICMP reports about earlier sends (Windows), not
/// a failed socket.
fn transient(error: &io::Error) -> bool {
	matches!(
		error.kind(),
		io::ErrorKind::ConnectionReset
			| io::ErrorKind::ConnectionRefused
			| io::ErrorKind::Interrupted
	)
}

#[cfg(test)]
mod tests {
	use bytes::Bytes;
	use tokio::time::timeout;

	use super::*;
	use crate::punch::mux::{Mux, is_punch};

	const WAIT: Duration = Duration::from_secs(5);

	/// A shared socket on loopback with a QUIC endpoint draining it, as a
	/// node runs one.
	struct Node {
		_endpoint: noq::Endpoint,
		udp:       UdpHandle,
		demux:     PunchDemux,
	}

	fn node() -> Node {
		let socket = crate::live::bind_udp(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
		let (mux, udp) = Mux::new(socket, None, None).unwrap();
		let endpoint = noq::Endpoint::new_with_abstract_socket(
			crate::tls::endpoint_config(),
			None,
			Box::new(mux),
			Arc::new(noq::TokioRuntime),
		)
		.unwrap();
		let demux = PunchDemux::new(udp.punch_rx());
		Node { _endpoint: endpoint, udp, demux }
	}

	async fn next(inbox: &ProbeInbox) -> (Kind, SocketAddr) {
		timeout(WAIT, inbox.recv()).await.unwrap().unwrap()
	}

	#[test]
	fn probes_round_trip_every_kind() {
		let tag = attempt_tag("attempt-1", Method::UdpPunch);
		assert_eq!(tag, b"udp-punch:attempt-1");
		let probes = Probes::new(&tag);
		let other = Probes::new(&attempt_tag("attempt-2", Method::UdpPunch));
		for kind in Kind::ALL {
			let packet = probes.packet(kind);
			assert!(is_punch(packet));
			assert_eq!(probes.parse(packet), Some(kind));
			assert_eq!(other.parse(packet), None);
			assert_eq!(parse_raw(packet), Some((kind, tag.as_slice())));
		}
		assert_eq!(probes.packet(Kind::Big).len(), QUIC_MIN_DATAGRAM);
		assert_eq!(probes.packet(Kind::BigPong).len(), HEADER + tag.len());

		let mut dirty = probes.packet(Kind::Big).to_vec();
		dirty[QUIC_MIN_DATAGRAM - 1] = 1;
		assert_eq!(parse_raw(&dirty), None, "non-zero padding");
		assert_eq!(parse_raw(&probes.packet(Kind::Ping)[..HEADER + 3]), None, "cut tag");
		let mut unknown = probes.packet(Kind::Ping).to_vec();
		unknown[PUNCH_MAGIC.len()] = 6;
		assert_eq!(parse_raw(&unknown), None, "unknown kind");
		assert_eq!(attempt_tag(&"x".repeat(300), Method::PortGuess).len(), MAX_TAG);
	}

	#[tokio::test]
	async fn demux_routes_by_tag_and_unregisters_on_drop() {
		let (tx, rx) = flume::unbounded();
		let demux = PunchDemux::new(rx);
		let a = demux.register(attempt_tag("a", Method::UdpPunch));
		let b = demux.register(attempt_tag("b", Method::UdpPunch));
		let (probes_a, probes_b) = (Probes::new(a.tag()), Probes::new(b.tag()));
		let from_a = SocketAddr::from(([10, 0, 0, 1], 1000));
		let from_b = SocketAddr::from(([10, 0, 0, 2], 2000));
		let send = |probes: &Probes, kind, from| {
			tx.send(RawPacket { from, data: Bytes::copy_from_slice(probes.packet(kind)) })
				.unwrap();
		};
		send(&probes_a, Kind::Big, from_a);
		send(&Probes::new(b"unregistered"), Kind::Ping, from_a);
		send(&probes_b, Kind::Ping, from_b);
		send(&probes_a, Kind::Pong, from_a);
		assert_eq!(next(&a).await, (Kind::Big, from_a));
		assert_eq!(next(&a).await, (Kind::Pong, from_a));
		assert_eq!(next(&b).await, (Kind::Ping, from_b));
		assert!(timeout(Duration::from_millis(50), b.recv()).await.is_err(), "cross-talk");

		drop(a);
		assert!(!demux.routes.lock().contains_key(probes_a.tag.as_slice()));
		send(&probes_a, Kind::Ping, from_a);
		send(&probes_b, Kind::Selected, from_b);
		assert_eq!(next(&b).await, (Kind::Selected, from_b));
	}

	#[tokio::test]
	async fn punch_shared_confirms_quic_sized_path_on_loopback() {
		let (a, b) = (node(), node());
		let tag = attempt_tag("loopback", Method::UdpPunch);
		let (inbox_a, inbox_b) = (a.demux.register(tag.clone()), b.demux.register(tag));
		let deadline = Instant::now() + WAIT;
		let (to_b, to_a) = tokio::join!(
			punch_shared(&a.udp, inbox_a, vec![Target::Vouched(b.udp.local_addr())], deadline),
			punch_shared(&b.udp, inbox_b, vec![Target::Vouched(a.udp.local_addr())], deadline),
		);
		assert_eq!(to_b.unwrap(), b.udp.local_addr());
		assert_eq!(to_a.unwrap(), a.udp.local_addr());
	}

	#[tokio::test]
	async fn punch_shared_caps_unvouched_target_to_ping_budget() {
		let host = node();
		let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let sink_addr = sink.local_addr().unwrap();
		let tag = attempt_tag("unvouched-budget", Method::UdpPunch);
		let probes = Probes::new(&tag);
		let wrong = Probes::new(&attempt_tag("wrong-tag", Method::UdpPunch));
		let inbox = host.demux.register(tag);
		let deadline = Instant::now()
			+ UNVOUCHED_INTERVAL * u32::from(UNVOUCHED_PINGS)
			+ Duration::from_millis(600);
		let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
		let collector = tokio::spawn(async move {
			let mut got = Vec::new();
			let mut buf = [0u8; BUFFER];
			loop {
				tokio::select! {
					_ = &mut done_rx => break,
					recv = sink.recv_from(&mut buf) => {
						let (len, from) = recv.unwrap();
						let now = Instant::now();
						if got.is_empty() {
							// A probe carrying another tag must not promote the target.
							let _ = sink.send_to(wrong.packet(Kind::Ping), from).await;
						}
						got.push((now, buf[..len].to_vec()));
					}
				}
			}
			got
		});
		let result =
			punch_shared(&host.udp, inbox, vec![Target::Unvouched(sink_addr)], deadline).await;
		let _ = done_tx.send(());
		let got = collector.await.unwrap();
		assert!(matches!(result, Err(ProbeError::Timeout)));
		assert_eq!(got.len(), usize::from(UNVOUCHED_PINGS));
		for (_, packet) in &got {
			assert_eq!(probes.parse(packet), Some(Kind::Ping));
			assert!(packet.len() < QUIC_MIN_DATAGRAM);
		}
		let span = got.last().unwrap().0.saturating_duration_since(got[0].0);
		let min_span =
			UNVOUCHED_INTERVAL * u32::from(UNVOUCHED_PINGS - 1) - Duration::from_millis(150);
		assert!(span >= min_span, "pings arrived too fast: {span:?} < {min_span:?}");
	}

	#[tokio::test]
	async fn punch_shared_promotes_unvouched_target_after_tagged_probe() {
		let (host, client) = (node(), node());
		let tag = attempt_tag("unvouched-promote", Method::UdpPunch);
		let (host_inbox, client_inbox) =
			(host.demux.register(tag.clone()), client.demux.register(tag));
		let deadline = Instant::now() + WAIT;
		let (to_client, to_host) = tokio::join!(
			punch_shared(
				&host.udp,
				host_inbox,
				vec![Target::Unvouched(client.udp.local_addr())],
				deadline,
			),
			punch_shared(
				&client.udp,
				client_inbox,
				vec![Target::Vouched(host.udp.local_addr())],
				deadline,
			),
		);
		assert_eq!(to_client.unwrap(), client.udp.local_addr());
		assert_eq!(to_host.unwrap(), host.udp.local_addr());
	}

	#[tokio::test]
	async fn port_guess_hard_and_easy_converge_on_loopback() {
		let easy = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let easy_addr = easy.local_addr().unwrap();
		// The random spray lands on a socket that never answers; the hard
		// side's pings make the path.
		let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let sink = sink.local_addr().unwrap().port();
		let tag = attempt_tag("guess", Method::PortGuess);
		let deadline = Instant::now() + WAIT;
		let (hard, guessed) = tokio::join!(
			port_guess_hard(easy_addr, &tag, 16, deadline),
			port_guess_easy(&easy, Ipv4Addr::LOCALHOST, &tag, Some(sink..=sink), deadline),
		);
		let (socket, peer) = hard.unwrap();
		assert_eq!(peer, easy_addr);
		assert_eq!(guessed.unwrap().port(), socket.local_addr().unwrap().port());
	}

	#[tokio::test]
	async fn port_guess_hard_and_easy_shared_converge_on_loopback() {
		let easy = node();
		let tag = attempt_tag("guess-shared", Method::PortGuess);
		let inbox = easy.demux.register(tag.clone());
		let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let sink = sink.local_addr().unwrap().port();
		let deadline = Instant::now() + WAIT;
		let (hard, guessed) = tokio::join!(
			port_guess_hard(easy.udp.local_addr(), &tag, 16, deadline),
			port_guess_easy_shared(
				&easy.udp,
				&inbox,
				Ipv4Addr::LOCALHOST,
				Some(sink..=sink),
				deadline
			),
		);
		let (socket, peer) = hard.unwrap();
		assert_eq!(peer, easy.udp.local_addr());
		assert_eq!(guessed.unwrap().port(), socket.local_addr().unwrap().port());
	}

	#[test]
	fn random_ports_stay_in_range() {
		let mut ports = Ports::new(40_000..=40_015);
		let mut seen = [false; 16];
		for _ in 0..2_000 {
			let port = ports.sample().unwrap();
			assert!((40_000..=40_015).contains(&port));
			seen[usize::from(port - 40_000)] = true;
		}
		assert!(seen.iter().all(|&hit| hit));
	}
}
