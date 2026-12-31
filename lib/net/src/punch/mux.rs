//! The node endpoint's socket ([`Mux`]): one UDP socket QUIC, STUN and
//! hole-punch probes share (RFC 7983), with the relay link and sidecars.
//!
//! noq sends to and receives from it as from one socket. What arrives on
//! the UDP socket is told apart by its first bytes: STUN messages
//! ([`stun::is_stun`]) go to [`UdpHandle::stun_rx`], punch probes
//! ([`is_punch`]) to [`UdpHandle::punch_rx`], everything else up to noq
//! (GRO-coalesced datagrams one by one). Datagrams for a relayed peer's
//! synthetic address ([`is_relayed`]) go to the relay link, one per GSO
//! segment; those for a peer with a sidecar ([`UdpHandle::attach_sidecar`])
//! go out that socket; everything else goes out the UDP socket, one send
//! per segment on Windows, GSO elsewhere. Relayed datagrams come up with
//! their peer's synthetic address, a sidecar's with its peer's. Errors other
//! than a full socket buffer are logged and the datagram dropped, as noq's
//! own socket does: an error returned to noq would end the connection.
//!
//! A receive error returned to noq ends the endpoint for good, so a UDP
//! socket the system took away (iOS reclaims a suspended app's sockets:
//! receives then fail with `ENOTCONN`, sends with `EPIPE`) is replaced by
//! a fresh one on its address instead; its connections
//! carry on from there as from a new path, and relayed ones never notice.

use std::{
	collections::HashMap,
	fmt,
	future::Future,
	io::{self, IoSliceMut},
	mem,
	net::{IpAddr, SocketAddr},
	num::NonZeroUsize,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Context, Poll, ready},
	time::{Duration, Instant},
};

use bytes::Bytes;
use futures_core::Stream;
use noq::{
	AsyncUdpSocket, UdpSender,
	udp::{RecvMeta, Transmit, UdpSocketState},
};
use parking_lot::{RwLock, RwLockReadGuard};
use tokio::{
	io::Interest,
	sync::{Notify, oneshot},
};

use super::stun;
use crate::{
	direct::Permits,
	live,
	relay::{RelayLink, Relayed, is_relayed},
};

/// What every hole-punch probe starts with.
///
/// A zero first byte, which QUIC's fixed bit rules out, and no STUN magic
/// cookie after it.
pub const PUNCH_MAGIC: &[u8] = b"\0punch";

/// How often a failing UDP send is logged at most.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// STUN messages held for [`UdpHandle::stun_rx`]; more are dropped.
const STUN_QUEUE: usize = 128;

/// Punch probes held for [`UdpHandle::punch_rx`]; more are dropped.
const PUNCH_QUEUE: usize = 512;

/// Sidecar datagrams held for noq; more are dropped.
const SIDECAR_QUEUE: usize = 1024;

/// The largest UDP payload a sidecar receives.
const SIDECAR_BUF: usize = 65_535;

/// What [`Mux::poll_recv`] reads from, in turn: UDP, relay, sidecars.
const SOURCES: u8 = 3;

/// Whether `packet` is a hole-punch probe.
#[must_use]
pub fn is_punch(packet: &[u8]) -> bool {
	packet.starts_with(PUNCH_MAGIC)
}

/// A datagram the [`Mux`] set aside from QUIC (a STUN message, a punch
/// probe) or a sidecar received, with its sender.
#[derive(Clone, Debug)]
pub struct RawPacket {
	/// The sender.
	pub from: SocketAddr,
	/// The datagram.
	pub data: Bytes,
}

/// `addr` with an IPv4-mapped IPv6 address as plain IPv4.
const fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// `to` as a socket bound at `local` addresses it: IPv4 mapped into IPv6
/// for an IPv6 (dual-stack) socket, mapped IPv4 unmapped for an IPv4 one.
const fn in_family(local: SocketAddr, to: SocketAddr) -> SocketAddr {
	match (local, to) {
		(SocketAddr::V6(_), SocketAddr::V4(v4)) => {
			SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
		},
		(SocketAddr::V4(_), SocketAddr::V6(_)) => canonical(to),
		_ => to,
	}
}

/// The UDP socket a [`Mux`], its senders and its [`UdpHandle`]s share: the
/// one in use, until the system takes it away ([`Udp::replace`]).
#[derive(Clone)]
struct Udp(Arc<RwLock<Arc<Bound>>>);

/// A UDP socket, registered with Tokio.
struct Bound {
	/// The socket.
	io:    tokio::net::UdpSocket,
	/// noq's state for it (GSO, GRO, ECN, MTU options).
	state: UdpSocketState,
	/// Where it is bound: a fresh socket takes the address again.
	addr:  SocketAddr,
}

impl Bound {
	/// `socket` (bound, not yet registered with Tokio), registered.
	fn new(socket: std::net::UdpSocket) -> io::Result<Self> {
		let addr = socket.local_addr()?;
		let state = UdpSocketState::new((&socket).into())?;
		let io = tokio::net::UdpSocket::from_std(socket)?;
		Ok(Self { io, state, addr })
	}

	/// Sends `transmit`, of which `sent` bytes went already: on Windows as
	/// single datagrams ([`send_apart`]).
	fn try_send(&self, transmit: &Transmit<'_>, sent: &mut usize) -> io::Result<()> {
		let send = |transmit: &Transmit<'_>| self.state.try_send((&self.io).into(), transmit);
		// Filter drivers that take over QUIC flows (AdGuard's SockFilter)
		// resend a batch as one datagram, without its segment size: the peer
		// can't decrypt it, and it never arrives above the path's MTU.
		if cfg!(windows) {
			send_apart(transmit, sent, send)
		} else {
			send(transmit)
		}
	}
}

/// Hands `send` the segments of `transmit` from byte `sent` on, each a
/// datagram of its own, and advances `sent` past each one taken: after a
/// full buffer the same `transmit` goes on where it stopped.
///
/// # Errors
/// What `send` returned for the segment at `sent`.
fn send_apart(
	transmit: &Transmit<'_>,
	sent: &mut usize,
	mut send: impl FnMut(&Transmit<'_>) -> io::Result<()>,
) -> io::Result<()> {
	let size = transmit
		.segment_size
		.unwrap_or(transmit.contents.len())
		.max(1);
	for segment in transmit.contents[*sent..].chunks(size) {
		send(&Transmit {
			destination:  transmit.destination,
			ecn:          transmit.ecn,
			contents:     segment,
			segment_size: None,
			src_ip:       transmit.src_ip,
		})?;
		*sent += segment.len();
	}
	Ok(())
}

impl Udp {
	/// The socket in use, held: [`Self::replace`] waits for it.
	fn current(&self) -> RwLockReadGuard<'_, Arc<Bound>> {
		self.0.read()
	}

	/// Replaces `taken`, the socket the system took away (`why`), with a
	/// fresh one on its address (a server's port stays the one its peers
	/// dial), or on another port of its IP while something still holds the
	/// taken one open; nothing when another caller replaced it already.
	///
	/// # Errors
	/// When no socket can be bound.
	fn replace(&self, taken: Arc<Bound>, why: &io::Error) -> io::Result<()> {
		let mut current = self.0.write();
		if !Arc::ptr_eq(&current, &taken) {
			return Ok(());
		}
		let addr = taken.addr;
		// The taken socket keeps its port until it closes: another port
		// stands in while it does.
		*current = Arc::new(Bound::new(live::bind_udp(SocketAddr::new(addr.ip(), 0))?)?);
		drop(taken);
		if let Ok(bound) = live::bind_udp(addr).and_then(Bound::new) {
			*current = Arc::new(bound);
		}
		tracing::info!(
			error = %why,
			from = %addr,
			to = %current.addr,
			"the system took the node's UDP socket; moved to a fresh one"
		);
		Ok(())
	}
}

/// The port-guess sockets a [`Mux`] reaches some peers through instead of
/// its UDP socket, by canonical peer address.
struct Sidecars {
	/// What [`Sidecar::last_active`] counts from.
	epoch: Instant,
	/// Each peer's sidecar.
	peers: RwLock<HashMap<SocketAddr, Arc<Sidecar>>>,
}

/// A socket that reached one peer by port guessing, kept for it.
struct Sidecar {
	/// The socket.
	socket:      tokio::net::UdpSocket,
	/// The peer, as the socket addresses it.
	to:          SocketAddr,
	/// When it last carried a datagram either way (milliseconds since
	/// [`Sidecars::epoch`]).
	last_active: AtomicU64,
	/// Wakes the reader task to exit when replaced or detached.
	stop:        Notify,
}

/// Keeps a guarded sidecar attached until dropped or bound to a live
/// connection ([`SidecarGuard::tie_to`]).
#[must_use]
pub(crate) struct SidecarGuard {
	sidecars: Arc<Sidecars>,
	key:      SocketAddr,
	sidecar:  Arc<Sidecar>,
	bind:     Option<oneshot::Sender<noq::OnClosed>>,
}

impl SidecarGuard {
	/// Binds this sidecar's lifetime to `conn`: it stops as soon as `conn`
	/// closes (or after its idle window, or if replaced).
	pub(crate) fn tie_to(mut self, conn: &noq::Connection) {
		if let Some(tx) = self.bind.take() {
			let _ = tx.send(conn.on_closed());
		}
	}
}

impl Drop for SidecarGuard {
	fn drop(&mut self) {
		if self.bind.take().is_some() {
			let mut peers = self.sidecars.peers.write();
			if peers
				.get(&self.key)
				.is_some_and(|held| Arc::ptr_eq(held, &self.sidecar))
			{
				peers.remove(&self.key);
			}
			self.sidecar.stop.notify_one();
		}
	}
}

impl fmt::Debug for SidecarGuard {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SidecarGuard")
			.field("peer", &self.key)
			.finish_non_exhaustive()
	}
}

/// How a sidecar reader task knows its connection has ended.
enum SidecarLife {
	/// Ends only on idle timeout or replacement.
	Idle,
	/// Waiting for [`SidecarGuard::tie_to`] (or drop to stop at once).
	Guarded(oneshot::Receiver<noq::OnClosed>),
	/// Stops as soon as the bound connection closes.
	Bound(Pin<Box<noq::OnClosed>>),
}

/// Resolves once `life` ends; cancel-safe across `select!` iterations.
async fn sidecar_life_ended(life: &mut SidecarLife) {
	loop {
		match life {
			SidecarLife::Idle => std::future::pending().await,
			SidecarLife::Guarded(rx) => match (&mut *rx).await {
				Ok(on_closed) => *life = SidecarLife::Bound(Box::pin(on_closed)),
				Err(_) => return,
			},
			SidecarLife::Bound(on_closed) => {
				let _ = on_closed.as_mut().await;
				return;
			},
		}
	}
}

impl Sidecars {
	/// None yet.
	fn new() -> Self {
		Self { epoch: Instant::now(), peers: RwLock::default() }
	}

	/// `at` as milliseconds since the epoch.
	fn millis(&self, at: Instant) -> u64 {
		u64::try_from(at.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
	}

	/// The sidecar for `peer`, if it has one.
	fn find(&self, peer: SocketAddr) -> Option<Arc<Sidecar>> {
		self.peers.read().get(&canonical(peer)).cloned()
	}

	/// Whether `sidecar` is still the one for `peer` (canonical).
	fn holds(&self, peer: SocketAddr, sidecar: &Arc<Sidecar>) -> bool {
		self
			.peers
			.read()
			.get(&peer)
			.is_some_and(|held| Arc::ptr_eq(held, sidecar))
	}
}

impl Sidecar {
	/// Sends `transmit` to the peer, one datagram per GSO segment.
	///
	/// # Errors
	/// `WouldBlock` when the socket takes none of it (a full buffer later
	/// drops the remaining segments, as lost datagrams); a send error.
	fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
		let size = transmit
			.segment_size
			.unwrap_or(transmit.contents.len())
			.max(1);
		for (sent, segment) in transmit.contents.chunks(size).enumerate() {
			match self.socket.try_send_to(segment, self.to) {
				Ok(_) => {},
				Err(error) if sent > 0 && error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
				Err(error) => return Err(error),
			}
		}
		Ok(())
	}
}

/// Logs a failed send of `transmit`, at most once per [`LOG_EVERY`].
fn log_failed(last_error: &mut Option<Instant>, error: &io::Error, transmit: &Transmit<'_>) {
	let now = Instant::now();
	if last_error.is_none_or(|last| now.duration_since(last) > LOG_EVERY) {
		*last_error = Some(now);
		tracing::warn!(
			%error,
			destination = %transmit.destination,
			len = transmit.contents.len(),
			"the node's UDP send failed"
		);
	}
}

/// The punch machinery's side of a [`Mux`]: the STUN messages and probes it
/// set aside, raw sends from its UDP socket, permits and sidecars.
#[derive(Clone)]
pub struct UdpHandle {
	/// The UDP socket.
	udp:        Udp,
	/// The STUN messages received.
	stun_rx:    flume::Receiver<RawPacket>,
	/// The punch probes received.
	punch_rx:   flume::Receiver<RawPacket>,
	/// Where an endpoint that serves may send direct datagrams.
	permits:    Option<Arc<Permits>>,
	/// The sidecars.
	sidecars:   Arc<Sidecars>,
	/// Hands what sidecars receive to the [`Mux`].
	sidecar_tx: flume::Sender<RawPacket>,
}

impl UdpHandle {
	/// Where the UDP socket is bound.
	pub fn local_addr(&self) -> SocketAddr {
		self.udp.current().addr
	}

	/// Sends `payload` to `to` from the UDP socket, past noq and the permits.
	///
	/// An IPv4 `to` is mapped into IPv6 for a dual-stack socket.
	///
	/// # Errors
	/// When the socket refuses the datagram.
	pub async fn send_raw(&self, to: SocketAddr, payload: &[u8]) -> io::Result<()> {
		let bound = Arc::clone(&self.udp.current());
		bound.io.send_to(payload, in_family(bound.addr, to)).await?;
		Ok(())
	}

	/// The STUN messages the UDP socket received (each to one receiver).
	pub fn stun_rx(&self) -> flume::Receiver<RawPacket> {
		self.stun_rx.clone()
	}

	/// The punch probes the UDP socket received (each to one receiver).
	pub fn punch_rx(&self) -> flume::Receiver<RawPacket> {
		self.punch_rx.clone()
	}

	/// Lets noq send direct datagrams to `addr` for `for_`.
	///
	/// Only an endpoint that serves checks permits; one that only dials
	/// sends anywhere.
	pub fn permit(&self, addr: SocketAddr, for_: Duration) {
		if let Some(permits) = &self.permits {
			permits.permit(addr, for_, Instant::now());
		}
	}

	/// Carries noq's datagrams to and from `peer` over `socket` instead.
	///
	/// `socket` reached `peer` by port guessing. It carries the peer until
	/// neither way carries a datagram for `idle`, and replaces any sidecar
	/// `peer` had.
	pub fn attach_sidecar(&self, socket: tokio::net::UdpSocket, peer: SocketAddr, idle: Duration) {
		let _ = self.attach_sidecar_inner(socket, peer, idle, SidecarLife::Idle);
	}

	/// Like [`UdpHandle::attach_sidecar`], returning a [`SidecarGuard`]
	/// that detaches the sidecar on drop unless tied to a connection.
	pub(crate) fn attach_sidecar_guarded(
		&self,
		socket: tokio::net::UdpSocket,
		peer: SocketAddr,
		idle: Duration,
	) -> SidecarGuard {
		let (tx, rx) = oneshot::channel();
		let (key, sidecar) = self.attach_sidecar_inner(socket, peer, idle, SidecarLife::Guarded(rx));
		SidecarGuard { sidecars: Arc::clone(&self.sidecars), key, sidecar, bind: Some(tx) }
	}

	/// How many port-guess sidecars are currently attached.
	#[cfg(any(test, feature = "testing"))]
	pub(crate) fn sidecar_count(&self) -> usize {
		self.sidecars.peers.read().len()
	}

	/// Registers `socket` for `peer` and spawns its reader task until
	/// `idle`, replacement, or `life` ending.
	fn attach_sidecar_inner(
		&self,
		socket: tokio::net::UdpSocket,
		peer: SocketAddr,
		idle: Duration,
		mut life: SidecarLife,
	) -> (SocketAddr, Arc<Sidecar>) {
		let key = canonical(peer);
		// The address noq knows the peer by: its UDP socket's family.
		let from = in_family(self.local_addr(), key);
		let to = socket
			.local_addr()
			.map_or(key, |local| in_family(local, key));
		let sidecars = Arc::clone(&self.sidecars);
		let sidecar = Arc::new(Sidecar {
			socket,
			to,
			last_active: AtomicU64::new(sidecars.millis(Instant::now())),
			stop: Notify::new(),
		});
		let previous = sidecars.peers.write().insert(key, Arc::clone(&sidecar));
		if let Some(previous) = previous {
			previous.stop.notify_one();
		}
		let task_sidecar = Arc::clone(&sidecar);
		let tx = self.sidecar_tx.clone();
		tokio::spawn(async move {
			let idle_ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
			let mut buf = vec![0_u8; SIDECAR_BUF];
			let mut wait = idle;
			loop {
				let recv = tokio::select! {
					() = task_sidecar.stop.notified() => break,
					() = sidecar_life_ended(&mut life) => break,
					recv = tokio::time::timeout(wait, task_sidecar.socket.recv_from(&mut buf)) => recv,
				};
				match recv {
					Ok(Ok((len, sender))) => {
						if canonical(sender) != key {
							continue;
						}
						let now = sidecars.millis(Instant::now());
						task_sidecar.last_active.store(now, Ordering::Relaxed);
						wait = idle;
						let datagram = &buf[..len];
						// Stray STUN and probes are no QUIC: noq never sees them.
						if stun::is_stun(datagram) || is_punch(datagram) {
							continue;
						}
						let packet = RawPacket { from, data: Bytes::copy_from_slice(datagram) };
						if let Err(flume::TrySendError::Disconnected(_)) = tx.try_send(packet) {
							break;
						}
					},
					// An ICMP unreachable, as Windows reports it: the
					// socket carries on.
					Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset => {},
					Ok(Err(error)) => {
						tracing::debug!(%error, peer = %key, "a sidecar UDP socket failed");
						break;
					},
					Err(_) => {
						if tx.is_disconnected() || !sidecars.holds(key, &task_sidecar) {
							break;
						}
						let quiet = sidecars
							.millis(Instant::now())
							.saturating_sub(task_sidecar.last_active.load(Ordering::Relaxed));
						if quiet >= idle_ms {
							break;
						}
						wait = Duration::from_millis(idle_ms - quiet);
					},
				}
			}
			let mut peers = sidecars.peers.write();
			if peers
				.get(&key)
				.is_some_and(|held| Arc::ptr_eq(held, &task_sidecar))
			{
				peers.remove(&key);
			}
		});
		(key, sidecar)
	}
}

impl fmt::Debug for UdpHandle {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("UdpHandle")
			.field("udp", &self.udp.current().addr)
			.field("sidecars", &self.sidecars.peers.read().len())
			.finish_non_exhaustive()
	}
}

/// The node endpoint's socket: UDP, the relay link, and sidecars.
///
/// STUN and probes on the UDP socket are set aside for the [`UdpHandle`];
/// noq gets the rest.
pub struct Mux {
	/// The UDP socket.
	udp:      Udp,
	/// The relay link, and the stream of what it received.
	relay:    Option<(RelayLink, Pin<Box<flume::r#async::RecvStream<'static, Relayed>>>)>,
	/// What the sidecars received for noq.
	sidecar:  Pin<Box<flume::r#async::RecvStream<'static, RawPacket>>>,
	/// The sidecars, for the senders.
	sidecars: Arc<Sidecars>,
	/// Which source is read first next time (they rotate, so none starves
	/// another).
	turn:     u8,
	/// Where an endpoint that serves may send direct datagrams; what it
	/// hears is told to them.
	permits:  Option<Arc<Permits>>,
	/// Takes the STUN messages the UDP socket receives.
	stun_tx:  flume::Sender<RawPacket>,
	/// Takes the punch probes the UDP socket receives.
	punch_tx: flume::Sender<RawPacket>,
}

impl Mux {
	/// The socket over `socket` (bound, not yet registered with Tokio) and
	/// `relay`, with the punch machinery's handle on it.
	///
	/// # Errors
	/// When noq cannot set the socket's options or Tokio cannot register
	/// it.
	pub(crate) fn new(
		socket: std::net::UdpSocket,
		relay: Option<RelayLink>,
		permits: Option<Arc<Permits>>,
	) -> io::Result<(Self, UdpHandle)> {
		let udp = Udp(Arc::new(RwLock::new(Arc::new(Bound::new(socket)?))));
		let relay = relay.map(|link| {
			let stream = Box::pin(link.inbound().into_stream());
			(link, stream)
		});
		let (stun_tx, stun_rx) = flume::bounded(STUN_QUEUE);
		let (punch_tx, punch_rx) = flume::bounded(PUNCH_QUEUE);
		let (sidecar_tx, sidecar_rx) = flume::bounded(SIDECAR_QUEUE);
		let sidecars = Arc::new(Sidecars::new());
		let handle = UdpHandle {
			udp: udp.clone(),
			stun_rx,
			punch_rx,
			permits: permits.clone(),
			sidecars: Arc::clone(&sidecars),
			sidecar_tx,
		};
		let mux = Self {
			udp,
			relay,
			sidecar: Box::pin(sidecar_rx.into_stream()),
			sidecars,
			turn: 0,
			permits,
			stun_tx,
			punch_tx,
		};
		Ok((mux, handle))
	}

	/// Fills `bufs` and `meta` with QUIC from the UDP socket, or registers
	/// to be woken; a socket the system took away is replaced first
	/// ([`Udp::replace`]).
	fn poll_udp(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		// A batch of nothing but STUN and probes reads on; Tokio's task
		// budget (spent by `poll_recv_ready`) bounds a flood of them.
		loop {
			let udp = self.udp.current();
			ready!(udp.io.poll_recv_ready(cx))?;
			let received = udp
				.io
				.try_io(Interest::READABLE, || udp.state.recv((&udp.io).into(), bufs, meta));
			match received {
				Ok(count) => {
					let kept = self.demux(bufs, &mut meta[..count]);
					if kept > 0 {
						return Poll::Ready(Ok(kept));
					}
				},
				Err(error) if error.kind() == io::ErrorKind::WouldBlock => {},
				Err(error) if error.kind() == io::ErrorKind::NotConnected => {
					let taken = Arc::clone(&udp);
					drop(udp);
					self.udp.replace(taken, &error)?;
				},
				Err(error) => return Poll::Ready(Err(error)),
			}
		}
	}

	/// Sets the STUN messages and punch probes among the received `meta`
	/// aside, moving what noq gets to the front; returns how many entries
	/// that is.
	fn demux(&self, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> usize {
		let heard = self
			.permits
			.as_ref()
			.map(|permits| (permits, Instant::now()));
		let mut last_heard = None;
		let mut kept = 0;
		for i in 0..meta.len() {
			let got = meta[i];
			let len = self.sift(&mut bufs[i][..got.len], got.addr, got.stride);
			if len == 0 {
				continue;
			}
			if kept != i {
				let (front, back) = bufs.split_at_mut(i);
				front[kept][..len].copy_from_slice(&back[0][..len]);
			}
			let mut keep = got;
			keep.len = len;
			keep.stride = got.stride.min(len);
			meta[kept] = keep;
			if let Some((permits, now)) = heard
				&& last_heard != Some(got.addr)
			{
				permits.heard(got.addr, now);
				last_heard = Some(got.addr);
			}
			kept += 1;
		}
		kept
	}

	/// Sets the STUN messages and punch probes among the datagrams in `buf`
	/// (from `from`, each `stride` long when GRO coalesced several) aside;
	/// the rest close up at its start, and their length is returned.
	fn sift(&self, buf: &mut [u8], from: SocketAddr, stride: usize) -> usize {
		let len = buf.len();
		let stride = if stride == 0 { len } else { stride };
		let mut start = 0;
		let mut end = 0;
		while start < len {
			let next = (start + stride).min(len);
			let datagram = &buf[start..next];
			let aside = if stun::is_stun(datagram) {
				Some(&self.stun_tx)
			} else if is_punch(datagram) {
				Some(&self.punch_tx)
			} else {
				None
			};
			if let Some(tx) = aside {
				// A full queue drops it, as a lost datagram.
				let _ = tx.try_send(RawPacket {
					from: canonical(from),
					data: Bytes::copy_from_slice(datagram),
				});
			} else {
				if end != start {
					buf.copy_within(start..next, end);
				}
				end += next - start;
			}
			start = next;
		}
		end
	}

	/// Fills `bufs` and `meta` with relayed datagrams, one each, or
	/// registers to be woken.
	fn poll_relay(
		&mut self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<usize> {
		let Some((_, stream)) = &mut self.relay else {
			return Poll::Pending;
		};
		fill(stream.as_mut(), cx, bufs, meta, |relayed| (relayed.from, relayed.datagram))
	}

	/// Fills `bufs` and `meta` with what sidecars received, one datagram
	/// each, or registers to be woken.
	fn poll_sidecar(
		&mut self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<usize> {
		fill(self.sidecar.as_mut(), cx, bufs, meta, |packet| (packet.from, packet.data))
	}
}

/// Fills `bufs` and `meta` from `stream`, one datagram each (`split` gives
/// an item's sender and bytes), or registers to be woken.
fn fill<S: Stream + ?Sized>(
	mut stream: Pin<&mut S>,
	cx: &mut Context<'_>,
	bufs: &mut [IoSliceMut<'_>],
	meta: &mut [RecvMeta],
	split: impl Fn(S::Item) -> (SocketAddr, Bytes),
) -> Poll<usize> {
	let mut filled = 0;
	for (buf, meta) in bufs.iter_mut().zip(meta.iter_mut()) {
		let Poll::Ready(Some(item)) = stream.as_mut().poll_next(cx) else {
			break;
		};
		let (from, datagram) = split(item);
		let len = datagram.len().min(buf.len());
		buf[..len].copy_from_slice(&datagram[..len]);
		let mut got = RecvMeta::default();
		got.addr = from;
		got.len = len;
		got.stride = len;
		*meta = got;
		filled += 1;
	}
	if filled == 0 {
		Poll::Pending
	} else {
		Poll::Ready(filled)
	}
}

impl fmt::Debug for Mux {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Mux")
			.field("udp", &self.udp.current().addr)
			.field("relay", &self.relay.is_some())
			.field("sidecars", &self.sidecars.peers.read().len())
			.finish_non_exhaustive()
	}
}

impl AsyncUdpSocket for Mux {
	fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
		Box::pin(MuxSender {
			udp:        self.udp.clone(),
			relay:      self.relay.as_ref().map(|(link, _)| link.clone()),
			sidecars:   Arc::clone(&self.sidecars),
			permits:    self.permits.clone(),
			writable:   None,
			sent:       0,
			last_error: None,
		})
	}

	fn poll_recv(
		&mut self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		let first = self.turn;
		self.turn = (first + 1) % SOURCES;
		for offset in 0..SOURCES {
			let polled = match (first + offset) % SOURCES {
				0 => self.poll_udp(cx, bufs, meta),
				1 => self.poll_relay(cx, bufs, meta).map(Ok),
				_ => self.poll_sidecar(cx, bufs, meta).map(Ok),
			};
			if polled.is_ready() {
				return polled;
			}
		}
		Poll::Pending
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		Ok(self.udp.current().addr)
	}

	fn max_receive_segments(&self) -> NonZeroUsize {
		self.udp.current().state.gro_segments()
	}

	fn may_fragment(&self) -> bool {
		self.udp.current().state.may_fragment()
	}
}

/// One task's sender on a [`Mux`].
struct MuxSender {
	/// The UDP socket.
	udp:        Udp,
	/// The relay link.
	relay:      Option<RelayLink>,
	/// The sidecars.
	sidecars:   Arc<Sidecars>,
	/// Where it may send direct datagrams (an endpoint that serves).
	permits:    Option<Arc<Permits>>,
	/// Waits for the UDP socket or a sidecar to take more, after a full
	/// buffer.
	writable:   Option<Writable>,
	/// How many bytes of the batch being sent went before the UDP socket's
	/// buffer filled up: noq polls with the same batch again.
	sent:       usize,
	/// When a failed send was last logged.
	last_error: Option<Instant>,
}

impl fmt::Debug for MuxSender {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("MuxSender")
	}
}

impl UdpSender for MuxSender {
	fn poll_send(
		self: Pin<&mut Self>,
		transmit: &Transmit<'_>,
		cx: &mut Context<'_>,
	) -> Poll<io::Result<()>> {
		let this = self.get_mut();
		let mut sent = mem::take(&mut this.sent);
		if let Some(relay) = &this.relay
			&& is_relayed(transmit.destination)
		{
			relay.send(transmit.destination, transmit.contents, transmit.segment_size);
			return Poll::Ready(Ok(()));
		}
		// Finish a partial UDP batch on its original route. A sidecar
		// attached while it waited would restart it from the first byte.
		if sent == 0
			&& let Some(sidecar) = this.sidecars.find(transmit.destination)
		{
			let now = this.sidecars.millis(Instant::now());
			sidecar.last_active.store(now, Ordering::Relaxed);
			loop {
				ready!(poll_writable(&mut this.writable, cx))?;
				match sidecar.try_send(transmit) {
					Ok(()) => return Poll::Ready(Ok(())),
					Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
						let sidecar = Arc::clone(&sidecar);
						this.writable = Some(Box::pin(async move { sidecar.socket.writable().await }));
					},
					Err(error) => {
						log_failed(&mut this.last_error, &error, transmit);
						return Poll::Ready(Ok(()));
					},
				}
			}
		}
		if let Some(permits) = &this.permits
			&& !permits.allows(transmit.destination, Instant::now())
		{
			// Dropped as a lost datagram: no permit (a probe an
			// unauthorised peer asked for).
			return Poll::Ready(Ok(()));
		}
		loop {
			let Poll::Ready(room) = poll_writable(&mut this.writable, cx) else {
				this.sent = sent;
				return Poll::Pending;
			};
			room?;
			let udp = this.udp.current();
			match udp
				.io
				.try_io(Interest::WRITABLE, || udp.try_send(transmit, &mut sent))
			{
				Ok(()) => return Poll::Ready(Ok(())),
				Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
					let udp = Arc::clone(&udp);
					this.writable = Some(Box::pin(async move { udp.io.writable().await }));
				},
				Err(error) => {
					log_failed(&mut this.last_error, &error, transmit);
					return Poll::Ready(Ok(()));
				},
			}
		}
	}

	fn max_transmit_segments(&self) -> NonZeroUsize {
		self.udp.current().state.max_gso_segments()
	}
}

/// A socket's wait for room after a full buffer ([`MuxSender::writable`]).
type Writable = Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>;

/// Waits out `writable`, if a full buffer left one.
fn poll_writable(writable: &mut Option<Writable>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
	if let Some(wait) = writable {
		let ready = ready!(wait.as_mut().poll(cx));
		*writable = None;
		ready?;
	}
	Poll::Ready(Ok(()))
}

#[cfg(test)]
mod tests {
	use std::{future::poll_fn, net::Ipv6Addr};

	use noq::udp::EcnCodepoint;
	use tokio::{net::UdpSocket, time::timeout};

	use super::*;

	/// How long a test waits for a datagram.
	const PATIENCE: Duration = Duration::from_secs(5);

	/// A mux on a fresh loopback socket.
	fn loopback_mux() -> (Mux, UdpHandle) {
		let socket = live::bind_udp(SocketAddr::from(([127, 0, 0, 1], 0))).expect("loopback binds");
		Mux::new(socket, None, None).expect("the mux registers")
	}

	/// What `mux` hands noq next: each datagram's sender and bytes.
	async fn noq_hears(mux: &mut Mux) -> Vec<(SocketAddr, Vec<u8>)> {
		const SLOT: usize = 64 * 1024;
		let mut storage = vec![0_u8; 4 * SLOT];
		let mut bufs: Vec<IoSliceMut<'_>> = storage.chunks_mut(SLOT).map(IoSliceMut::new).collect();
		let mut meta = [RecvMeta::default(); 4];
		let count = timeout(PATIENCE, poll_fn(|cx| mux.poll_recv(cx, &mut bufs, &mut meta)))
			.await
			.expect("noq hears a datagram")
			.expect("the receive succeeds");
		meta[..count]
			.iter()
			.zip(&bufs)
			.map(|(got, buf)| (got.addr, buf[..got.len].to_vec()))
			.collect()
	}

	/// Sends `contents` to `to` through `mux` as noq would.
	async fn noq_sends(mux: &Mux, to: SocketAddr, contents: &[u8]) {
		let mut sender = mux.create_sender();
		let transmit =
			Transmit { destination: to, ecn: None, contents, segment_size: None, src_ip: None };
		poll_fn(|cx| sender.as_mut().poll_send(&transmit, cx))
			.await
			.expect("the send succeeds");
	}

	/// The next datagram `socket` receives, and its sender.
	async fn next_datagram(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
		let mut buf = [0_u8; 2048];
		let (len, from) = timeout(PATIENCE, socket.recv_from(&mut buf))
			.await
			.expect("a datagram arrives")
			.expect("the receive succeeds");
		(buf[..len].to_vec(), from)
	}

	/// STUN goes to `stun_rx`, probes to `punch_rx`, QUIC up to noq, and
	/// none leaks into another's way.
	#[tokio::test]
	async fn rfc_7983_demux_keeps_stun_and_probes_from_quic() {
		let (mut mux, handle) = loopback_mux();
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let peer_addr = peer.local_addr().unwrap();
		let stun_reply = stun::response([7; 12], peer_addr);
		let mut probe = PUNCH_MAGIC.to_vec();
		probe.extend_from_slice(&[0, 3, 1, 2, 3]);
		let quic = [0xc0; 64];
		for datagram in [&stun_reply[..], &probe[..], &quic[..]] {
			peer.send_to(datagram, handle.local_addr()).await.unwrap();
		}

		assert_eq!(noq_hears(&mut mux).await, vec![(peer_addr, quic.to_vec())]);
		let stun_rx = handle.stun_rx();
		let punch_rx = handle.punch_rx();
		let got = stun_rx.try_recv().expect("STUN set aside");
		assert_eq!((got.from, &got.data[..]), (peer_addr, &stun_reply[..]));
		let got = punch_rx.try_recv().expect("the probe set aside");
		assert_eq!((got.from, &got.data[..]), (peer_addr, &probe[..]));
		assert!(stun_rx.try_recv().is_err());
		assert!(punch_rx.try_recv().is_err());
	}

	/// A dual-stack socket's raw sends reach an IPv4 peer.
	#[tokio::test]
	async fn send_raw_reaches_ipv4_from_a_dual_stack_socket() {
		// A host without IPv6 has no dual-stack socket to test.
		let Ok(socket) = live::bind_udp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))) else {
			return;
		};
		let (_mux, handle) = Mux::new(socket, None, None).expect("the mux registers");
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();

		handle
			.send_raw(peer.local_addr().unwrap(), b"hello")
			.await
			.expect("the send succeeds");
		let (datagram, from) = next_datagram(&peer).await;
		assert_eq!(datagram, b"hello");
		assert_eq!(from, SocketAddr::from(([127, 0, 0, 1], handle.local_addr().port())));
	}

	/// A batch sent apart goes on, after a full buffer, with the segment the
	/// socket did not take: each goes once, in order, marked as the batch is.
	#[test]
	fn a_batch_sent_apart_resumes_where_the_buffer_filled() {
		let contents: Vec<u8> = (0..95).collect();
		let batch = Transmit {
			destination:  SocketAddr::from(([127, 0, 0, 1], 9)),
			ecn:          Some(EcnCodepoint::Ect0),
			contents:     &contents,
			segment_size: Some(10),
			src_ip:       Some(IpAddr::from([127, 0, 0, 2])),
		};
		let mut took: Vec<Vec<u8>> = Vec::new();
		let mut full = false;
		let mut send = |segment: &Transmit<'_>| {
			if took.len() == 3 && !mem::replace(&mut full, true) {
				return Err(io::ErrorKind::WouldBlock.into());
			}
			assert_eq!(segment.destination, batch.destination);
			assert_eq!(segment.ecn, batch.ecn);
			assert_eq!(segment.src_ip, batch.src_ip);
			assert_eq!(segment.segment_size, None);
			took.push(segment.contents.to_vec());
			Ok(())
		};
		let mut sent = 0;
		let blocked = send_apart(&batch, &mut sent, &mut send).expect_err("the buffer is full");
		assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
		send_apart(&batch, &mut sent, &mut send).expect("the rest goes");
		let segments: Vec<Vec<u8>> = contents.chunks(10).map(<[u8]>::to_vec).collect();
		assert_eq!(took, segments);
	}

	/// A sidecar carries its peer's datagrams both ways, then, quiet for
	/// its idle time, goes and leaves the peer to the UDP socket.
	#[tokio::test]
	async fn sidecar_carries_its_peer_both_ways_until_idle() {
		let (mut mux, handle) = loopback_mux();
		let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let peer_addr = peer.local_addr().unwrap();
		let sidecar = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let sidecar_addr = sidecar.local_addr().unwrap();
		let idle = Duration::from_millis(300);
		handle.attach_sidecar(sidecar, peer_addr, idle);

		noq_sends(&mux, peer_addr, &[0xc1; 32]).await;
		assert_eq!(next_datagram(&peer).await, (vec![0xc1; 32], sidecar_addr));

		peer.send_to(&[0xc2; 40], sidecar_addr).await.unwrap();
		assert_eq!(noq_hears(&mut mux).await, vec![(peer_addr, vec![0xc2; 40])]);

		timeout(PATIENCE, async {
			while !handle.sidecars.peers.read().is_empty() {
				tokio::time::sleep(idle / 4).await;
			}
		})
		.await
		.expect("the idle sidecar goes");
		noq_sends(&mux, peer_addr, &[0xc3; 24]).await;
		assert_eq!(next_datagram(&peer).await, (vec![0xc3; 24], handle.local_addr()));
	}

	/// Dropping an untied [`SidecarGuard`] detaches its sidecar at once,
	/// without waiting for the idle window.
	#[tokio::test]
	async fn guarded_sidecar_stops_on_drop() {
		let (_mux, handle) = loopback_mux();
		let peer = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
			.await
			.expect("a peer");
		let peer_addr = peer.local_addr().expect("its address");
		let sidecar = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
			.await
			.expect("a sidecar");

		let guard = handle.attach_sidecar_guarded(sidecar, peer_addr, Duration::from_secs(90));
		assert_eq!(handle.sidecar_count(), 1);
		drop(guard);
		assert_eq!(handle.sidecar_count(), 0);
	}
}
