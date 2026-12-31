//! Moving a connection made through the relay to a direct path, in place.
//!
//! The two ends ([`Direct`]) trade their candidate addresses in-band, probe
//! each other's, and the connection moves to a direct path once one
//! validates, keeping the relayed path as a standby.
//!
//! It runs on noq's multipath extension and n0's NAT traversal on top of it
//! (the protocol iroh runs on noq). The acceptor advertises its candidates
//! (`ADD_ADDRESS` frames) only after its application authorised the peer
//! ([`Conn::advertise_direct`]); the dialer, which pinned the acceptor's
//! key, sends its own (`REACH_OUT`) and probes the acceptor's; the
//! acceptor probes the dialer's in turn, which opens its own NAT or
//! firewall toward them. Addresses travel only inside the encrypted
//! connection between the two ends: never through the relay, never
//! published.
//!
//! An endpoint that accepts connections sends direct datagrams only where
//! it may ([`Permits`]): to an address it heard from, one it dials, or one
//! an authorised dialer named as its own in a candidates datagram. So a
//! client that has not logged in cannot have a host probe anyone but
//! itself.
//!
//! The dialer chooses the path ([`select`]): the direct path with the
//! lowest round trip (a LAN one over a tailnet one when they are close),
//! the relayed one while no direct path is heard. The acceptor carries the
//! connection on the path the dialer marked available ([`follow`]). One
//! end decides because each end sends on its own choice alone, so each
//! hears on a path only what its peer sends there: two ends that chose
//! apart (each sees round trips the other doesn't, and paths come up in
//! another order at each end) would each hear nothing on the path it chose
//! and close it, over and over. A direct path that falls silent for the
//! stall window is closed: what was in flight on it goes again on the
//! relayed path (a path still open keeps its unacknowledged packets to
//! itself), and the dialer's next probing round opens a direct path again
//! once one answers.

use std::{
	collections::HashMap,
	fmt,
	future::Future,
	net::{IpAddr, SocketAddr},
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use noq::{PathError, PathEvent, PathId, PathStatus};
use parking_lot::RwLock;
use tokio::{
	sync::{oneshot, watch},
	task::AbortHandle,
};

use crate::{
	Conn,
	conn::{ActivePath, PathState},
	live,
	punch::mux::{SidecarGuard, UdpHandle},
	relay::{self, RelayLink, proto},
	tailscale,
};

/// How many candidates an end advertises at most (and accepts from its
/// peer: [`crate::tls`]'s transport says so to noq).
pub const MAX_CANDIDATES: usize = 16;
/// How often a connection with more than one path is looked at while a new
/// path is still settling.
const TICK: Duration = Duration::from_millis(250);
/// How often a connection with more than one path is looked at once all paths
/// have settled, keeping CPU wakeups low while preserving stall detection.
const SETTLED_TICK: Duration = Duration::from_secs(1);
/// How long a dialer waits after its peer's first candidates before it
/// probes them (more usually follow at once).
const FIRST_ROUND: Duration = Duration::from_millis(100);
/// How often a dialer probes again while no direct path is selected, for
/// the first [`EAGER_ROUNDS`] rounds.
const EAGER_EVERY: Duration = Duration::from_secs(5);
/// How many rounds run [`EAGER_EVERY`] apart before they slow to
/// [`LAZY_EVERY`].
const EAGER_ROUNDS: u32 = 6;
/// How often a dialer probes again after the eager rounds.
const LAZY_EVERY: Duration = Duration::from_secs(60);
/// How long the relayed path waits between keep-alives while it stands by
/// behind a direct one (the dialer keeps it; a third of a selected path's
/// packets, and shorter than any idle timeout callers set, netfield's
/// 4 s the shortest, so the standby is never abandoned as idle).
const STANDBY_KEEP_ALIVE: Duration = Duration::from_secs(3);
/// How long a direct path this module added may go unheard before noq
/// abandons it (a backstop: the stall window closes a silent one first, and
/// must exceed a mobile peer's [`POWER_SAVE_KEEP_ALIVE`] stall budget).
const DIRECT_IDLE: Duration = Duration::from_secs(20);
/// How long an acceptor waits for a datagram before it looks again (it
/// holds the connection while it waits, so this also bounds how long a
/// connection everyone else dropped stays open).
const READ_FOR: Duration = Duration::from_secs(1);
/// How long a candidates datagram's permits last.
const PERMIT_FOR: Duration = Duration::from_secs(60);
/// How often an acceptor takes a dialer's candidates at most.
const PERMITS_EVERY: Duration = Duration::from_secs(2);
/// How long an address counts as heard after its last datagram.
const HEARD_FOR: Duration = Duration::from_secs(120);
/// How many addresses (heard from or permitted) an endpoint remembers
/// before it forgets the stale ones.
const MAX_ADDRESSES: usize = 1 << 16;
/// The first byte of a candidates datagram.
const CANDIDATES: u8 = 1;
/// How many paths a connection may hold (noq's multipath limit; the
/// transport says so).
pub(crate) const MAX_PATHS: u32 = 8;
/// How long to retry opening a guessed direct path after a transient
/// path-slot or CID exhaustion error right after handshake.
const GUESS_OPEN_RETRY: Duration = Duration::from_secs(2);

/// The hard end's winning port-guess socket, either waiting to be attached
/// or already attached to the endpoint's mux.
pub(crate) enum GuessedSidecar {
	/// Not yet attached to the endpoint's mux.
	Socket {
		/// The mux handle to attach to.
		udp:    UdpHandle,
		/// The winning UDP socket.
		socket: tokio::net::UdpSocket,
		/// Idle lifetime after the last datagram.
		idle:   Duration,
	},
	/// Already attached during the dial race.
	Attached(SidecarGuard),
}

/// A direct path found by port guessing, ready to open on a live
/// connection.
pub(crate) struct GuessedPath {
	/// The peer's address on the guessed path.
	pub(crate) peer:    SocketAddr,
	/// On the hard end, the winning socket or its sidecar guard.
	pub(crate) sidecar: Option<GuessedSidecar>,
}

impl GuessedPath {
	/// Attaches any unattached hard-side socket as a guarded sidecar and
	/// returns its guard.
	pub(crate) fn attach_guarded(self) -> Option<SidecarGuard> {
		let peer = self.peer;
		self.sidecar.map(|sidecar| match sidecar {
			GuessedSidecar::Socket { udp, socket, idle } => {
				udp.attach_sidecar_guarded(socket, peer, idle)
			},
			GuessedSidecar::Attached(guard) => guard,
		})
	}
}

/// A background port-guess attempt handed to [`Direct`] when the relay won
/// the initial race first.
///
/// Dropping it aborts the background task (or detaches any ready sidecar)
/// so its sockets and concurrency slot are released at once.
pub(crate) enum BackgroundGuess {
	/// Probing is still running in a background task.
	Running {
		/// Delivers the guessed path or failure reason.
		rx:    oneshot::Receiver<Result<GuessedPath, String>>,
		/// Aborts the background task on drop.
		abort: AbortHandle,
	},
	/// Probing already found a path before the relay won.
	Ready(Option<GuessedPath>),
}

impl BackgroundGuess {
	/// Wraps a running background port-guess task.
	pub(crate) const fn running(
		rx: oneshot::Receiver<Result<GuessedPath, String>>,
		abort: AbortHandle,
	) -> Self {
		Self::Running { rx, abort }
	}

	/// Wraps an already-proved guessed path.
	pub(crate) const fn ready(path: GuessedPath) -> Self {
		Self::Ready(Some(path))
	}

	/// Awaits the background task's outcome; cancel-safe across `select!`.
	pub(crate) async fn next(&mut self) -> Result<GuessedPath, String> {
		match self {
			Self::Running { rx, .. } => rx
				.await
				.unwrap_or_else(|_| Err(String::from("port guess cancelled"))),
			Self::Ready(path) => path
				.take()
				.ok_or_else(|| String::from("port guess already consumed")),
		}
	}
}

impl Drop for BackgroundGuess {
	fn drop(&mut self) {
		if let Self::Running { abort, .. } = self {
			abort.abort();
		}
	}
}

impl fmt::Debug for BackgroundGuess {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Running { .. } => f.write_str("BackgroundGuess::Running"),
			Self::Ready(path) => f
				.debug_tuple("BackgroundGuess::Ready")
				.field(&path.as_ref().map(|p| p.peer))
				.finish(),
		}
	}
}

/// How long a direct path may go unheard before [`Book::step`] closes it as
/// silent. The dialer knows its own configured keep-alive cadence; the
/// acceptor sends no keep-alives of its own and cannot tell whether a remote
/// dialer has relaxed to [`crate::tls::POWER_SAVE_KEEP_ALIVE`] (5 s), so it
/// sizes its stall budget for at least that cadence while the dialer still
/// fails over within 3× its active keep-alive.
fn direct_stall_after(side: Side, keep_alive: Duration, rtt: Option<Duration>) -> Duration {
	let peer_keep = match side {
		Side::Dialer => keep_alive,
		Side::Acceptor => keep_alive.max(crate::tls::POWER_SAVE_KEEP_ALIVE),
	};
	live::stall_after(rtt).max(peer_keep.saturating_mul(3))
}

/// The addresses an end advertises as its direct candidates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Candidates {
	/// This host's interface addresses (private networks' first, then
	/// every other address that is up, no loopback or link-local) plus
	/// discovered external addresses or an estimate from the relay.
	#[default]
	Interfaces,
	/// These (a test's, or a node behind a known port forward).
	Fixed(Vec<SocketAddr>),
	/// None: the connection stays on the way it was made (a relay that is
	/// measured as one).
	None,
}

impl Candidates {
	/// The candidates of an endpoint bound at `bound` whose relay sees it
	/// at `observed`, at most [`MAX_CANDIDATES`].
	pub fn addresses(&self, bound: SocketAddr, observed: Option<SocketAddr>) -> Vec<SocketAddr> {
		let mut out = match self {
			Self::Fixed(fixed) => fixed.clone(),
			Self::None => return Vec::new(),
			Self::Interfaces if bound.ip().is_unspecified() => candidate_ips(&interfaces_up())
				.into_iter()
				.filter(|ip| bound.is_ipv6() || ip.is_ipv4())
				.map(|ip| SocketAddr::new(ip, bound.port()))
				.collect(),
			Self::Interfaces if bound.ip().is_loopback() => Vec::new(),
			Self::Interfaces => vec![bound],
		};
		if *self == Self::Interfaces
			&& let Some(observed) = observed
		{
			append_observed(&mut out, bound, observed);
		}
		out.dedup();
		out.truncate(MAX_CANDIDATES);
		out
	}
}

const fn fits_candidate(bound: SocketAddr, ip: IpAddr) -> bool {
	(bound.is_ipv6() || ip.is_ipv4()) && !ip.is_unspecified() && !ip.is_loopback()
}

fn append_observed(out: &mut Vec<SocketAddr>, bound: SocketAddr, observed: SocketAddr) {
	let ip = observed.ip().to_canonical();
	let at = SocketAddr::new(ip, bound.port());
	if fits_candidate(bound, ip) && rank(ip) == 2 && !out.contains(&at) {
		out.push(at);
	}
}

/// This host's interfaces that are up: name and address.
fn interfaces_up() -> Vec<(String, IpAddr)> {
	stencil_os::net::addresses()
		.unwrap_or_default()
		.into_iter()
		.filter(|address| address.up)
		.map(|address| (address.interface, address.ip))
		.collect()
}

/// The name prefixes (any case) of interfaces that stay inside this host
/// or reach only its virtual machines and containers: Docker, libvirt,
/// vmon and other bridges, veth pairs, VPN and tunnel devices (a tailnet's
/// or Cloudflare Mesh's tunnel is told by its addresses, not its name),
/// Apple's peer-to-peer links, Hyper-V, `VMware` and `VirtualBox` adapters.
/// Another host may number its own bridge the same (Docker's `172.17.0.1`
/// everywhere), so a probe to one could even answer from the prober's own
/// machine.
const VIRTUAL: [&str; 27] = [
	"docker", "br-", "virbr", "veth", "vmon", "vmnet", "vboxnet", "vnet", "tap", "tun", "utun",
	"bridge", "cni", "flannel", "cali", "kube", "lxc", "lxd", "podman", "zt", "wg", "ipsec", "gif",
	"stf", "awdl", "llw", "anpi",
];

/// Windows adapter names (any case) of the same kind as [`VIRTUAL`].
const VIRTUAL_WINDOWS: [&str; 4] = ["vEthernet", "VMware", "VirtualBox", "Hyper-V"];

/// Whether the interface named `name` is a virtual one ([`VIRTUAL`]).
pub(crate) fn is_virtual(name: &str) -> bool {
	let starts = |prefix: &str| {
		name
			.get(..prefix.len())
			.is_some_and(|start| start.eq_ignore_ascii_case(prefix))
	};
	VIRTUAL
		.iter()
		.chain(&VIRTUAL_WINDOWS)
		.any(|prefix| starts(prefix))
}

/// The addresses of `listed` (interface name, address) to advertise as
/// direct candidates, nearest first: the LAN's (private IPv4, unique local
/// IPv6) on real interfaces, then a tailnet's or Cloudflare Mesh's, then
/// the real interfaces' other ones (public IPv4, global IPv6). Never
/// loopback, link-local, or a virtual interface's ([`is_virtual`]).
fn candidate_ips(listed: &[(String, IpAddr)]) -> Vec<IpAddr> {
	let networks = crate::Interfaces::of(listed);
	let mut ranked: Vec<(u8, IpAddr)> = Vec::new();
	for (name, ip) in listed {
		let ip = ip.to_canonical();
		let usable = !ip.is_loopback()
			&& !ip.is_unspecified()
			&& match ip {
				IpAddr::V4(v4) => !v4.is_link_local(),
				IpAddr::V6(v6) => !v6.is_unicast_link_local(),
			};
		if !usable || ranked.iter().any(|&(_, seen)| seen == ip) {
			continue;
		}
		let near = if networks.carrying(ip).is_some() || tailscale::is_tailnet(ip) {
			1
		} else if is_virtual(name) {
			continue;
		} else if rank(ip) == 0 {
			0
		} else {
			2
		};
		ranked.push((near, ip));
	}
	ranked.sort_by_key(|&(near, _)| near);
	ranked.into_iter().map(|(_, ip)| ip).collect()
}

/// This host's addresses to advertise as its ways, private networks'
/// first: up, neither loopback nor link-local, canonical.
#[cfg(feature = "server")]
pub(crate) fn host_addresses() -> Vec<IpAddr> {
	let mut ips = Vec::new();
	#[cfg(hosts)]
	{
		let interfaces = crate::Interfaces::current();
		for network in crate::Network::ALL {
			ips.extend(interfaces.addresses(network));
		}
	}
	let listed = stencil_os::net::addresses().unwrap_or_default();
	ips.extend(
		listed
			.into_iter()
			.filter(|address| address.up)
			.map(|address| address.ip.to_canonical()),
	);
	ips.retain(|ip| {
		!ip.is_loopback()
			&& match ip {
				IpAddr::V4(v4) => !v4.is_link_local() && !v4.is_unspecified(),
				IpAddr::V6(v6) => !v6.is_unicast_link_local() && !v6.is_unspecified(),
			}
	});
	let mut seen = Vec::with_capacity(ips.len());
	ips.retain(|ip| {
		let new = !seen.contains(ip);
		seen.push(*ip);
		new
	});
	ips
}

/// How near an address is: 0 a LAN's (private IPv4, unique local IPv6),
/// 1 a tailnet's, 2 anything else.
fn rank(ip: IpAddr) -> u8 {
	let ip = ip.to_canonical();
	if tailscale::is_tailnet(ip) {
		return 1;
	}
	match ip {
		IpAddr::V4(v4) if v4.is_private() || v4.is_loopback() => 0,
		IpAddr::V6(v6) if v6.is_unique_local() || v6.is_loopback() => 0,
		_ => 2,
	}
}

/// `addr` as the endpoint's maps key it (an IPv4-mapped address as IPv4).
const fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Where an endpoint that accepts connections may send direct datagrams:
/// to addresses it heard from lately, and to ones it was permitted
/// ([`Permits::permit`]: one it dials, a dialer's candidates after the
/// dialer was authorised). What the endpoint's socket checks before every
/// direct send.
pub(crate) struct Permits {
	/// What the [`Permit`] times count from.
	epoch:     Instant,
	/// Each address heard from or permitted, at most [`MAX_ADDRESSES`]:
	/// read-locked for every datagram in or out, write-locked only to add
	/// an address.
	addresses: RwLock<HashMap<SocketAddr, Permit>>,
	/// Datagrams dropped for want of a permit.
	refused:   AtomicU64,
}

/// One address's standing in [`Permits`]: until when it may be sent to for
/// having been heard from, and for having been permitted, each in
/// milliseconds since the epoch (0: never). Atomics, so the per-datagram
/// paths read and update it under the map's read lock.
#[derive(Default)]
struct Permit {
	/// Until when it counts as heard: its last datagram's arrival plus
	/// [`HEARD_FOR`].
	heard_until:     AtomicU64,
	/// Until when it is permitted ([`Permits::permit`]).
	permitted_until: AtomicU64,
}

impl Permit {
	/// Whether it may be sent to at `now` (milliseconds since the epoch).
	fn allows(&self, now: u64) -> bool {
		self.heard_until.load(Ordering::Relaxed) > now || self.permitted(now)
	}

	/// Whether it holds a permit at `now` (milliseconds since the epoch).
	fn permitted(&self, now: u64) -> bool {
		self.permitted_until.load(Ordering::Relaxed) > now
	}
}

/// Makes room in a full `addresses` for one more at `now` (milliseconds
/// since the epoch): forgets those neither heard lately nor permitted and,
/// in a flood of sources, every one not permitted (live peers are heard
/// again within a keep-alive). Whether there is room.
fn make_room(addresses: &mut HashMap<SocketAddr, Permit>, now: u64) -> bool {
	addresses.retain(|_, permit| permit.allows(now));
	if addresses.len() >= MAX_ADDRESSES {
		addresses.retain(|_, permit| permit.permitted(now));
	}
	addresses.len() < MAX_ADDRESSES
}

impl Permits {
	/// None heard, none permitted.
	pub(crate) fn new() -> Self {
		Self { epoch: Instant::now(), addresses: RwLock::default(), refused: AtomicU64::new(0) }
	}

	/// `at` as milliseconds since the epoch.
	fn millis(&self, at: Instant) -> u64 {
		u64::try_from(at.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
	}

	/// A datagram from `from` arrived at `now`.
	pub(crate) fn heard(&self, from: SocketAddr, now: Instant) {
		let until = self.millis(now + HEARD_FOR);
		self.update(from, now, |permit| {
			// Stored at most once a second, so a busy address's cache line
			// stays shared.
			let heard = &permit.heard_until;
			if until.saturating_sub(heard.load(Ordering::Relaxed)) >= 1000 {
				heard.store(until, Ordering::Relaxed);
			}
		});
	}

	/// `to` may be sent to until `for_` from `now`.
	pub(crate) fn permit(&self, to: SocketAddr, for_: Duration, now: Instant) {
		let until = self.millis(now + for_);
		self.update(to, now, |permit| {
			permit.permitted_until.fetch_max(until, Ordering::Relaxed);
		});
	}

	/// Applies `update` at `now` to `to`'s [`Permit`]: under the read lock
	/// when it has one, else to a new one under the write lock, if there is
	/// room ([`make_room`]).
	fn update(&self, to: SocketAddr, now: Instant, update: impl FnOnce(&Permit)) {
		let key = canonical(to);
		if let Some(permit) = self.addresses.read().get(&key) {
			update(permit);
			return;
		}
		let mut addresses = self.addresses.write();
		if addresses.len() < MAX_ADDRESSES
			|| addresses.contains_key(&key)
			|| make_room(&mut addresses, self.millis(now))
		{
			update(addresses.entry(key).or_default());
		}
	}

	/// Whether a direct datagram may go to `to` at `now`; a refusal is
	/// counted.
	pub(crate) fn allows(&self, to: SocketAddr, now: Instant) -> bool {
		let at = self.millis(now);
		if self
			.addresses
			.read()
			.get(&canonical(to))
			.is_some_and(|permit| permit.allows(at))
		{
			return true;
		}
		self.refused.fetch_add(1, Ordering::Relaxed);
		false
	}

	/// How many direct datagrams were dropped for want of a permit.
	pub(crate) fn refused(&self) -> u64 {
		self.refused.load(Ordering::Relaxed)
	}
}

impl fmt::Debug for Permits {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Permits")
			.field("addresses", &self.addresses.read().len())
			.field("refused", &self.refused())
			.finish()
	}
}

/// An endpoint's direct paths, which each of its connections goes through
/// ([`Direct::dialed`], [`Direct::accepted`]).
///
/// It holds what the endpoint advertises, its relay link (whose view of
/// its address is a candidate) and, when it accepts connections, where it
/// may send ([`Permits`]).
///
/// Made by [`crate::punch::bind`]; cheap to clone.
#[derive(Clone)]
pub struct Direct(Arc<Shared>);

/// What a [`Direct`]'s clones and connection tasks share.
struct Shared {
	/// What the endpoint advertises.
	candidates: Candidates,
	/// Its socket's bound address.
	bound:      SocketAddr,
	/// Its relay link, whose observed address is a candidate.
	link:       Option<RelayLink>,
	/// Where it may send, when it accepts connections.
	permits:    Option<Arc<Permits>>,
	/// External addresses discovered for this socket.
	extra:      Option<Arc<RwLock<Vec<SocketAddr>>>>,
	/// Bumped whenever endpoint-level discovery changes this end's external
	/// or local candidate addresses.
	changed:    watch::Sender<u64>,
}

impl fmt::Debug for Direct {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Direct")
			.field("candidates", &self.0.candidates)
			.field("bound", &self.0.bound)
			.field("permits", &self.0.permits)
			.finish_non_exhaustive()
	}
}

/// Which end of a connection an endpoint is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
	/// It dialed: it probes, and opens the paths that answer.
	Dialer,
	/// It accepted: it advertises once authorised, and is probed.
	Acceptor,
}

impl Direct {
	/// The direct paths of an endpoint bound at `bound`, advertising
	/// `candidates`, with `link` to its relay and, when it accepts
	/// connections, `permits` its socket checks. The live `extra` list
	/// supplies discovered external addresses for interface candidates.
	pub(crate) fn new(
		candidates: Candidates,
		bound: SocketAddr,
		link: Option<RelayLink>,
		permits: Option<Arc<Permits>>,
		extra: Option<Arc<RwLock<Vec<SocketAddr>>>>,
	) -> Self {
		Self(Arc::new(Shared {
			candidates,
			bound,
			link,
			permits,
			extra,
			changed: watch::channel(0).0,
		}))
	}

	/// Wakes active connection tasks to re-advertise after endpoint-scoped
	/// candidate discovery updates.
	pub(crate) fn notify_candidates_changed(&self) {
		self.0.changed.send_modify(|rev| *rev = rev.wrapping_add(1));
	}

	/// Subscribes to endpoint-scoped candidate changes.
	pub(crate) fn subscribe_candidates(&self) -> watch::Receiver<u64> {
		self.0.changed.subscribe()
	}

	/// `conn`, which this endpoint dialed, looking for direct paths: its
	/// [`Conn::path`] follows the path carrying it from now on. Runs on the
	/// current tokio runtime.
	pub fn dialed(&self, conn: &Conn) -> Conn {
		self.watch(conn, Side::Dialer, None)
	}

	/// Like [`Direct::dialed`], handing off a background port-guess attempt
	/// that was still running when the relay won.
	pub(crate) fn dialed_with_guess(&self, conn: &Conn, guess: Option<BackgroundGuess>) -> Conn {
		self.watch(conn, Side::Dialer, guess)
	}

	/// `conn`, which this endpoint accepted, looking for direct paths once
	/// the application authorised its peer ([`Conn::advertise_direct`]).
	/// Runs on the current tokio runtime.
	pub fn accepted(&self, conn: &Conn) -> Conn {
		self.watch(conn, Side::Acceptor, None)
	}

	/// The endpoint may send to `to` for a minute: a dial's first flight.
	pub fn permit(&self, to: SocketAddr) {
		if let Some(permits) = &self.0.permits {
			permits.permit(to, PERMIT_FOR, Instant::now());
		}
	}

	/// How many direct datagrams the endpoint dropped for want of a permit
	/// (probes an unauthorised peer asked for, among them).
	pub fn refused(&self) -> u64 {
		self
			.0
			.permits
			.as_ref()
			.map_or(0, |permits| permits.refused())
	}

	/// The endpoint's candidates now.
	fn candidates(&self) -> Vec<SocketAddr> {
		self.candidates_with_observed(self.0.link.as_ref().and_then(RelayLink::observed))
	}

	fn candidates_with_observed(&self, observed: Option<SocketAddr>) -> Vec<SocketAddr> {
		let Shared { candidates, bound, extra, .. } = &*self.0;
		let (Candidates::Interfaces, Some(extra)) = (candidates, extra) else {
			return candidates.addresses(*bound, observed);
		};

		let mut out = candidates.addresses(*bound, None);
		let mut has_public_v4 = false;
		for &addr in extra.read().iter() {
			let addr = canonical(addr);
			let ip = addr.ip();
			if fits_candidate(*bound, ip) {
				has_public_v4 |= ip.is_ipv4() && rank(ip) == 2;
				if !out.contains(&addr) {
					out.push(addr);
				}
			}
		}
		if !has_public_v4 && let Some(observed) = observed {
			append_observed(&mut out, *bound, observed);
		}
		out.truncate(MAX_CANDIDATES);
		out
	}

	/// `conn` with live path state, and the task that keeps it; `conn`
	/// itself when it was made on a direct way (nothing to move to, so
	/// nothing is sent or armed: it keeps its handshake's path).
	fn watch(&self, conn: &Conn, side: Side, guess: Option<BackgroundGuess>) -> Conn {
		let quic = conn.quic();
		let relayed = quic
			.path(PathId::ZERO)
			.and_then(|path| path.remote_address().ok())
			.is_some_and(relay::is_relayed);
		if !relayed {
			return conn.clone();
		}
		let state = Arc::new(PathState::live(ActivePath::of(quic, PathId::ZERO)));
		let watched = Conn::with_paths(quic.clone(), Arc::clone(&state));
		tokio::spawn(run(quic.weak_handle(), state, side, self.clone(), guess));
		watched
	}
}

/// One established path as the selection sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
	/// The path.
	pub(crate) id:      PathId,
	/// Whether it runs through the relay.
	pub(crate) relayed: bool,
	/// Its round trip (zero before the first sample).
	pub(crate) rtt:     Duration,
	/// How near its peer address is ([`rank`]).
	pub(crate) rank:    u8,
	/// How many round-trip samples it has.
	pub(crate) samples: u32,
	/// Whether it went unheard for the stall window.
	pub(crate) silent:  bool,
}

/// Round-trip samples a direct path needs before it may take the
/// connection from another direct path.
const SETTLED: u32 = 3;

/// Whether `challenger` should carry a connection rather than `held`: a
/// nearer path (a LAN over a tailnet, a tailnet over a public address) at
/// most half again as slow; one as near a fifth faster; a farther one only
/// twice as fast. The margins are lopsided, so two paths never trade the
/// connection back and forth: the nearer one, once it carries it, keeps
/// it.
const fn beats(challenger: &Seen, held: &Seen) -> bool {
	let (c, h) = (challenger.rtt.as_micros(), held.rtt.as_micros());
	if challenger.rank < held.rank {
		c * 2 <= h * 3
	} else if challenger.rank == held.rank {
		c * 5 < h * 4
	} else {
		c * 2 < h
	}
}

/// The path that should carry a connection its end dialed now, given its
/// established `paths` and the one carrying it (`current`): the best
/// direct path that is heard, else the relayed one, else whatever there
/// is. A direct path carrying the connection keeps it until another
/// settled one ([`SETTLED`]) [`beats`] it; a connection on the relay takes
/// any heard direct path at once.
pub(crate) fn select(paths: &[Seen], current: Option<PathId>) -> Option<PathId> {
	let live = |seen: &&Seen| !seen.relayed && !seen.silent;
	let held = current.and_then(|id| paths.iter().find(|seen| seen.id == id));
	if let Some(held) = held.filter(live) {
		let challenger = paths
			.iter()
			.filter(live)
			.filter(|seen| seen.id != held.id && seen.samples >= SETTLED)
			.filter(|seen| beats(seen, held))
			.reduce(|best, seen| if beats(seen, best) { seen } else { best });
		return Some(challenger.map_or(held.id, |seen| seen.id));
	}
	let best_direct = paths
		.iter()
		.filter(live)
		.reduce(|best, seen| if beats(seen, best) { seen } else { best });
	if let Some(best) = best_direct {
		return Some(best.id);
	}
	if let Some(held) = held.filter(|held| held.relayed) {
		return Some(held.id);
	}
	paths
		.iter()
		.find(|seen| seen.relayed)
		.or_else(|| paths.first())
		.map(|seen| seen.id)
}

/// The path that should carry a connection its end accepted, given its
/// established `paths` and the one its dialer marked available last
/// (`chosen`): that one once it is established here and heard, else the
/// relayed one, else whatever there is.
pub(crate) fn follow(paths: &[Seen], chosen: Option<PathId>) -> Option<PathId> {
	chosen
		.filter(|&id| paths.iter().any(|seen| seen.id == id && !seen.silent))
		.or_else(|| paths.iter().find(|seen| seen.relayed).map(|seen| seen.id))
		.or_else(|| paths.first().map(|seen| seen.id))
}

/// The candidates datagram: [`CANDIDATES`], a count, the addresses
/// ([`proto`]'s encoding).
fn encode_candidates(addrs: &[SocketAddr]) -> Bytes {
	let addrs = &addrs[..addrs.len().min(MAX_CANDIDATES)];
	let mut out = BytesMut::with_capacity(2 + addrs.len() * 19);
	out.extend_from_slice(&[CANDIDATES, u8::try_from(addrs.len()).unwrap_or(u8::MAX)]);
	for addr in addrs {
		proto::put_addr(&mut out, *addr);
	}
	out.freeze()
}

/// The addresses of a candidates datagram; `None` for anything else.
fn decode_candidates(datagram: &[u8]) -> Option<Vec<SocketAddr>> {
	let (&[kind, count], mut rest) = datagram.split_first_chunk::<2>()?;
	if kind != CANDIDATES || usize::from(count) > MAX_CANDIDATES {
		return None;
	}
	let mut addrs = Vec::with_capacity(usize::from(count));
	for _ in 0..count {
		let addr = proto::get_addr(rest)?;
		rest = rest.get(proto::addr_len(addr)..)?;
		addrs.push(addr);
	}
	Some(addrs)
}

/// One path a connection task follows.
#[derive(Debug)]
struct Track {
	/// The peer's address on it (synthetic through the relay).
	remote:  SocketAddr,
	/// Whether it runs through the relay.
	relayed: bool,
	/// Datagrams received on it at the last look.
	rx:      u64,
	/// When it was last heard.
	heard:   Instant,
	/// Round-trip samples so far.
	samples: u32,
}

/// A connection task's view: its paths, the selected one, and the
/// dialer's probing rounds.
struct Book {
	/// Which end this is.
	side:         Side,
	/// The endpoint's direct paths.
	direct:       Direct,
	/// The live path state the connection's handles read.
	state:        Arc<PathState>,
	/// The established paths.
	paths:        HashMap<PathId, Track>,
	/// Paths established and not yet looked at.
	pending:      Vec<PathId>,
	/// The path carrying the connection.
	selected:     Option<PathId>,
	/// The path the peer marked available last: where an acceptor carries
	/// the connection ([`follow`]).
	chosen:       Option<PathId>,
	/// The candidates this end advertises now.
	locals:       Vec<SocketAddr>,
	/// The peer's candidates (a dialer's view).
	remotes:      Vec<SocketAddr>,
	/// Whether the peer's candidates changed since the last look.
	refresh:      bool,
	/// When the next probing round is due (a dialer's, while one can run:
	/// no direct path carries the connection and both ends have candidates;
	/// [`Book::round_due`]).
	round_at:     Option<Instant>,
	/// Rounds since the connection last left a direct path.
	rounds:       u32,
	/// Whether the acceptor advertises (its peer was authorised).
	open:         bool,
	/// When the acceptor last took the dialer's candidates.
	permitted:    Option<Instant>,
	/// A guessed path awaiting retry after a transient path-open failure.
	pending_open: Option<(SocketAddr, Instant)>,
}

/// The next item of `stream`.
async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
	std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// Waits for the next relay-observed address change when `observed` is present.
async fn next_observed(observed: &mut Option<watch::Receiver<Option<SocketAddr>>>) -> bool {
	match observed {
		Some(rx) => rx.changed().await.is_ok(),
		None => std::future::pending().await,
	}
}

/// Waits for `guess` to yield a path or finish, when one is running.
async fn next_guess(guess: &mut Option<BackgroundGuess>) -> Result<GuessedPath, String> {
	match guess.as_mut() {
		Some(guess) => guess.next().await,
		None => std::future::pending().await,
	}
}

/// A datagram from the peer of the connection `weak` names, waiting at
/// most [`READ_FOR`].
async fn read_one(weak: &noq::WeakConnectionHandle) -> Option<Bytes> {
	let quic = weak.upgrade()?;
	tokio::time::timeout(READ_FOR, quic.read_datagram())
		.await
		.ok()?
		.ok()
}

/// A connection's task: follows its paths, selects the one to carry it,
/// probes for direct ones (the dialer) or advertises once authorised (the
/// acceptor), until the connection ends. Holds the connection only while
/// it reads a datagram (at most [`READ_FOR`]).
async fn run(
	weak: noq::WeakConnectionHandle,
	state: Arc<PathState>,
	side: Side,
	direct: Direct,
	mut guess: Option<BackgroundGuess>,
) {
	let Some(quic) = weak.upgrade() else {
		return;
	};
	let mut book = Book {
		side,
		direct,
		state,
		paths: HashMap::new(),
		pending: (0..MAX_PATHS).map(PathId::from).collect(),
		selected: None,
		chosen: None,
		locals: Vec::new(),
		remotes: Vec::new(),
		// The peer's candidates may have arrived before this task subscribed.
		refresh: true,
		round_at: None,
		rounds: 0,
		open: false,
		permitted: None,
		pending_open: None,
	};
	if quic.get_local_nat_traversal_addresses().is_err() {
		// No multipath or NAT traversal with this peer (an older one): the
		// handshake's relayed path is the only one.
		return;
	}
	let mut events = Box::pin(quic.path_events());
	let mut updates = Box::pin(quic.nat_traversal_updates());
	let mut closed = Box::pin(quic.on_closed());
	let mut advertise = book.state.advertise.subscribe();
	let mut keep_alive_changed = book.state.keep_alive.subscribe();
	let mut candidates_changed = book.direct.subscribe_candidates();
	let mut observed_changed = book.direct.0.link.as_ref().map(RelayLink::observed_changes);
	// The dialer advertises at once; the acceptor once authorised, which
	// may have happened before this task ran.
	if side == Side::Dialer || *advertise.borrow_and_update() {
		let _ = candidates_changed.borrow_and_update();
		if let Some(rx) = &mut observed_changed {
			let _ = rx.borrow_and_update();
		}
		book.open = true;
		book.advertise(&quic);
	}
	book.step(&quic, Instant::now(), false);
	drop(quic);
	loop {
		if !book.relayed_selected() {
			guess = None;
		}
		let wake = book.wake(Instant::now());
		let reading = side == Side::Acceptor && book.open && book.relayed_selected();
		let mut datagram = None;
		let mut guessed = None;
		let mut local_changed = false;
		tokio::select! {
			_ = &mut closed => return,
			event = next(&mut events) => match event {
				None => return,
				Some(Ok(event)) => book.on_event(&event),
				Some(Err(_lagged)) => book.pending.extend((0..MAX_PATHS).map(PathId::from)),
			},
			update = next(&mut updates) => match update {
				None => return,
				Some(_) => book.refresh = true,
			},
			changed = advertise.changed(), if side == Side::Acceptor && !book.open => {
				if changed.is_err() {
					return;
				}
			},
			changed = keep_alive_changed.changed() => {
				if changed.is_ok() {
					let _ = keep_alive_changed.borrow_and_update();
					if let Some(quic) = weak.upgrade() {
						book.apply(&quic);
					}
					continue;
				}
			},
			changed = candidates_changed.changed(), if book.open => {
				if changed.is_ok() {
					local_changed = true;
				}
			},
			changed = next_observed(&mut observed_changed), if book.open && observed_changed.is_some() => {
				if changed {
					local_changed = true;
				} else {
					observed_changed = None;
				}
			},
			found = next_guess(&mut guess), if guess.is_some() => {
				guess = None;
				match found {
					Ok(path) => guessed = Some(path),
					Err(reason) => tracing::debug!(%reason, "background port guess ended"),
				}
			},
			read = read_one(&weak), if reading => datagram = read,
			() = sleep_until(wake) => {},
		}
		let Some(quic) = weak.upgrade() else {
			return;
		};
		let now = Instant::now();
		let mut local_arrived = false;
		if side == Side::Acceptor && !book.open && *advertise.borrow() {
			let _ = candidates_changed.borrow_and_update();
			if let Some(rx) = &mut observed_changed {
				let _ = rx.borrow_and_update();
			}
			book.open = true;
			book.advertise(&quic);
		} else if local_changed && book.open {
			local_arrived = book.advertise(&quic) && !book.locals.is_empty();
		}
		if let Some(datagram) = datagram {
			book.permit_from(&quic, &datagram, now);
		}
		if let Some(found) = guessed {
			book.open_guessed(&quic, found, now);
		}
		book.step(&quic, now, local_arrived);
	}
}

/// Sleeps until `at`; forever for `None`.
fn sleep_until(at: Option<Instant>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
	match at {
		Some(at) => Box::pin(tokio::time::sleep_until(tokio::time::Instant::from_std(at))),
		None => Box::pin(std::future::pending()),
	}
}

impl Book {
	/// Whether the relayed path carries the connection.
	fn relayed_selected(&self) -> bool {
		self
			.selected
			.and_then(|id| self.paths.get(&id))
			.is_some_and(|track| track.relayed)
	}

	/// When the task should look again by itself: [`TICK`] while new paths
	/// are pending or settling or a guessed path open is retrying,
	/// [`SETTLED_TICK`] once multiple paths are settled (scaled up when
	/// keep-alive is relaxed), and when a round is due.
	fn wake(&self, now: Instant) -> Option<Instant> {
		let tick = if !self.pending.is_empty() || self.pending_open.is_some() {
			Some(now + TICK)
		} else if self.paths.len() >= 2 {
			let settling = self
				.paths
				.values()
				.any(|track| !track.relayed && track.samples < SETTLED);
			let step = if settling {
				TICK
			} else {
				SETTLED_TICK.max(*self.state.keep_alive.borrow() / 2)
			};
			Some(now + step)
		} else {
			None
		};
		match (tick, self.round_at) {
			(Some(tick), Some(round)) => Some(tick.min(round)),
			(tick, round) => tick.or(round),
		}
	}

	/// Takes a path event in.
	fn on_event(&mut self, event: &PathEvent) {
		match event {
			PathEvent::Established { id, .. } => self.pending.push(*id),
			PathEvent::Abandoned { id, .. } | PathEvent::Discarded { id, .. } => {
				self.paths.remove(id);
				self.pending.retain(|pending| pending != id);
				self.chosen = self.chosen.filter(|chosen| chosen != id);
			},
			PathEvent::RemoteStatus { id, status, .. } => match status {
				PathStatus::Available => self.chosen = Some(*id),
				PathStatus::Backup => self.chosen = self.chosen.filter(|chosen| chosen != id),
			},
			_ => {},
		}
	}

	/// Advertises this end's candidates (and withdraws stale ones),
	/// returning whether the advertised set changed.
	fn advertise(&mut self, quic: &noq::Connection) -> bool {
		let fresh = self.direct.candidates();
		if fresh == self.locals {
			return false;
		}
		for gone in self.locals.iter().filter(|addr| !fresh.contains(addr)) {
			let _ = quic.remove_nat_traversal_address(*gone);
		}
		for addr in &fresh {
			if let Err(error) = quic.add_nat_traversal_address(*addr) {
				tracing::debug!(%addr, %error, "cannot advertise a direct candidate");
			}
		}
		self.locals = fresh;
		true
	}

	/// The acceptor takes the dialer's candidates from `datagram` as
	/// permits (at most every [`PERMITS_EVERY`]), and refreshes its own.
	fn permit_from(&mut self, quic: &noq::Connection, datagram: &[u8], now: Instant) {
		if self
			.permitted
			.is_some_and(|at| now.duration_since(at) < PERMITS_EVERY)
		{
			return;
		}
		let Some(addrs) = decode_candidates(datagram) else {
			return;
		};
		self.permitted = Some(now);
		if let Some(permits) = &self.direct.0.permits {
			for addr in addrs {
				permits.permit(addr, PERMIT_FOR, now);
			}
		}
		self.advertise(quic);
	}

	/// Looks at the connection at `now`: takes new paths in, samples them,
	/// selects the one to carry the connection, and runs a probing round
	/// when one is due.
	fn step(&mut self, quic: &noq::Connection, now: Instant, local_arrived: bool) {
		for id in std::mem::take(&mut self.pending) {
			if self.paths.contains_key(&id) {
				continue;
			}
			let Some(path) = quic.path(id) else {
				continue;
			};
			let Ok(remote) = path.remote_address() else {
				continue;
			};
			let relayed = relay::is_relayed(remote);
			if id != PathId::ZERO && !relayed {
				// A path this module added: abandoned when long unheard, and
				// kept alive by the dialer (the acceptor hears its pings).
				let _ = path.set_max_idle_timeout(Some(DIRECT_IDLE));
				if self.side == Side::Dialer {
					let keep = *self.state.keep_alive.borrow();
					let _ = path.set_keep_alive_interval(Some(keep));
				}
			}
			let rx = path.stats().udp_rx.datagrams;
			self
				.paths
				.insert(id, Track { remote, relayed, rx, heard: now, samples: 0 });
		}
		let mut seen = Vec::with_capacity(self.paths.len());
		self.paths.retain(|&id, track| {
			let Some(path) = quic.path(id) else {
				return false;
			};
			let rx = path.stats().udp_rx.datagrams;
			if rx != track.rx {
				track.rx = rx;
				track.heard = now;
			}
			let rtt = quic.rtt(id);
			if rtt.is_some() {
				track.samples = track.samples.saturating_add(1);
			}
			let stall = direct_stall_after(self.side, *self.state.keep_alive.borrow(), rtt);
			let silent = !track.relayed && now.duration_since(track.heard) >= stall;
			// A silent direct path is closed, unless it is the last one: its
			// packets in flight are sent again on the paths left.
			if silent && path.close().is_ok() {
				tracing::debug!(remote = %track.remote, "silent direct path closed");
				return false;
			}
			seen.push(Seen {
				id,
				relayed: track.relayed,
				rtt: rtt.unwrap_or_default(),
				rank: rank(track.remote.ip()),
				samples: track.samples,
				silent,
			});
			true
		});
		let chosen = match self.side {
			Side::Dialer => select(&seen, self.selected),
			Side::Acceptor => follow(&seen, self.chosen),
		};
		let left_direct = if chosen == self.selected {
			false
		} else {
			let was_direct = self.selected.is_some() && !self.relayed_selected();
			self.selected = chosen;
			// Its silence counts from now: the peer sends on it only once it
			// hears of the choice.
			if let Some(track) = chosen.and_then(|id| self.paths.get_mut(&id)) {
				track.heard = now;
			}
			self.apply(quic);
			was_direct && self.relayed_selected()
		};
		let arrived = self.side == Side::Dialer && self.refresh;
		if arrived {
			self.refresh = false;
			self.remotes = quic
				.get_remote_nat_traversal_addresses()
				.unwrap_or_default();
		}
		if local_arrived && self.side == Side::Dialer {
			self.rounds = 0;
		}
		if !self.relayed_selected() {
			self.pending_open = None;
		} else if let Some((peer, retry_until)) = self.pending_open {
			self.try_open_guessed(quic, peer, retry_until, now);
		}
		if self.round_due(left_direct, arrived || (local_arrived && self.side == Side::Dialer), now) {
			self.probe(quic, now);
		}
	}

	/// Attaches any hard-side sidecar (or permits `peer` on the easy side)
	/// and opens a multipath direct path to `found.peer` on `quic`.
	fn open_guessed(&mut self, quic: &noq::Connection, found: GuessedPath, now: Instant) {
		if !self.relayed_selected() {
			return;
		}
		let peer = found.peer;
		if let Some(guard) = found.attach_guarded() {
			guard.tie_to(quic);
		} else if let Some(permits) = &self.direct.0.permits {
			permits.permit(peer, PERMIT_FOR, now);
		}
		self.try_open_guessed(quic, peer, now + GUESS_OPEN_RETRY, now);
	}

	/// Calls `open_path_ensure` for a guessed `peer` as [`PathStatus::Backup`]
	/// so `Direct` selects and promotes it once `PathEvent::Established`
	/// fires, retrying transient CID/path-id exhaustion until `retry_until`.
	fn try_open_guessed(
		&mut self,
		quic: &noq::Connection,
		peer: SocketAddr,
		retry_until: Instant,
		now: Instant,
	) {
		let open = quic.open_path_ensure(peer, PathStatus::Backup);
		if let Some(id) = open.path_id() {
			tracing::debug!(%peer, ?id, "opening guessed direct path");
			self.pending_open = None;
			return;
		}
		let waker = std::task::Waker::noop();
		let mut cx = std::task::Context::from_waker(waker);
		let mut open = std::pin::pin!(open);
		if let std::task::Poll::Ready(Err(error)) = open.as_mut().poll(&mut cx) {
			let transient =
				matches!(error, PathError::RemoteCidsExhausted | PathError::MaxPathIdReached);
			if transient && now < retry_until {
				tracing::debug!(%peer, %error, "deferring guessed direct path open");
				self.pending_open = Some((peer, retry_until));
			} else {
				tracing::debug!(%peer, %error, "cannot open guessed direct path");
				self.pending_open = None;
			}
		}
	}

	/// Settles when the next probing round is due, at `now`, after the
	/// connection `left` a direct path (rounds start over, the first
	/// [`EAGER_EVERY`] on) and candidates `arrived` (one within
	/// [`FIRST_ROUND`]); whether one is due now. Only a dialer probes, and
	/// only while no direct path carries the connection and both ends have
	/// candidates. Otherwise none is due: a deadline left to pass would wake
	/// the connection's task at once, pass after pass.
	fn round_due(&mut self, left: bool, arrived: bool, now: Instant) -> bool {
		if left {
			self.rounds = 0;
		}
		let direct = self.selected.is_some() && !self.relayed_selected();
		if self.side == Side::Acceptor || direct || self.remotes.is_empty() || self.locals.is_empty()
		{
			self.round_at = None;
			return false;
		}
		if left {
			self.round_at = Some(now + EAGER_EVERY);
		}
		if arrived {
			let soon = now + FIRST_ROUND;
			self.round_at = Some(self.round_at.map_or(soon, |at| at.min(soon)));
		}
		now >= *self.round_at.get_or_insert(now)
	}

	/// Gives the selected path the connection and the others standby
	/// status, and publishes it.
	fn apply(&self, quic: &noq::Connection) {
		let relayed_selected = self.relayed_selected();
		let active_keep = *self.state.keep_alive.borrow();
		for (&id, track) in &self.paths {
			let Some(path) = quic.path(id) else {
				continue;
			};
			let status = if Some(id) == self.selected {
				PathStatus::Available
			} else {
				PathStatus::Backup
			};
			let _ = path.set_status(status);
			if self.side == Side::Dialer {
				let keep = if track.relayed {
					if relayed_selected {
						active_keep
					} else {
						STANDBY_KEEP_ALIVE.max(active_keep)
					}
				} else if Some(id) == self.selected {
					active_keep
				} else {
					STANDBY_KEEP_ALIVE.max(active_keep)
				};
				let _ = path.set_keep_alive_interval(Some(keep));
			}
		}
		if let Some(id) = self.selected {
			let active = ActivePath::of(quic, id);
			tracing::debug!(
				path = %active.kind,
				remote = ?active.addr,
				rtt = ?active.rtt,
				"connection path selected"
			);
			self.state.active.send_if_modified(|now| {
				let changed = now.id != active.id || now.kind != active.kind || now.addr != active.addr;
				*now = active;
				changed
			});
		}
	}

	/// The dialer's probing round, due at `now` ([`Book::round_due`]): it
	/// advertises and permits, sends the peer its candidates, and has noq
	/// probe the peer's.
	fn probe(&mut self, quic: &noq::Connection, now: Instant) {
		self.advertise(quic);
		if self.locals.is_empty() {
			self.round_at = None;
			return;
		}
		if let Some(permits) = &self.direct.0.permits {
			for remote in &self.remotes {
				permits.permit(*remote, PERMIT_FOR, now);
			}
		}
		let datagram = encode_candidates(&self.locals);
		if quic
			.max_datagram_size()
			.is_some_and(|max| max >= datagram.len())
		{
			let _ = quic.send_datagram(datagram);
		}
		match quic.initiate_nat_traversal_round() {
			Ok(probed) => tracing::debug!(probed = probed.len(), "direct path round"),
			Err(error) => tracing::debug!(%error, "no direct path round"),
		}
		self.rounds += 1;
		self.round_at = Some(
			now + if self.rounds < EAGER_ROUNDS {
				EAGER_EVERY
			} else {
				LAZY_EVERY
			},
		);
	}
}

#[cfg(test)]
mod tests {
	use std::net::Ipv4Addr;

	use super::*;
	use crate::conn::PathKind;

	/// A path as the selection sees it.
	fn seen(id: u32, relayed: bool, rtt_ms: u64, rank: u8, samples: u32, silent: bool) -> Seen {
		Seen {
			id: PathId::from(id),
			relayed,
			rtt: Duration::from_millis(rtt_ms),
			rank,
			samples,
			silent,
		}
	}

	/// A connection on the relay takes the first heard direct path at once
	/// (before any round trip settles), and stays relayed while none is.
	#[test]
	fn a_relayed_connection_takes_a_heard_direct_path_at_once() {
		let relay = seen(0, true, 80, 2, 10, false);
		assert_eq!(select(&[relay], Some(relay.id)), Some(relay.id));
		let lan = seen(1, false, 0, 0, 0, false);
		assert_eq!(select(&[relay, lan], Some(relay.id)), Some(lan.id));
		let deaf = seen(1, false, 2, 0, 5, true);
		assert_eq!(select(&[relay, deaf], Some(relay.id)), Some(relay.id), "a silent one is no way");
	}

	/// Two direct paths: the one carrying the connection keeps it until
	/// another settled one is nearer and at most half again as slow, as
	/// near and a fifth faster, or farther and twice as fast; an unsettled
	/// one never takes it, however fast. A LAN path takes the connection
	/// from a tailnet path over the same LAN (the field's Mac and xeon:
	/// 1.0 ms against 0.82 ms) and keeps it.
	#[test]
	fn a_direct_path_keeps_the_connection_within_the_margins() {
		let held = seen(1, false, 10, 2, 9, false);
		let similar = seen(2, false, 9, 2, 9, false);
		assert_eq!(select(&[held, similar], Some(held.id)), Some(held.id), "10 % faster: kept");
		let faster = seen(2, false, 7, 2, 9, false);
		assert_eq!(select(&[held, faster], Some(held.id)), Some(faster.id), "30 % faster: taken");
		let unsettled = seen(2, false, 1, 2, 2, false);
		assert_eq!(select(&[held, unsettled], Some(held.id)), Some(held.id), "not settled yet");
		let nearer = seen(2, false, 13, 0, 9, false);
		assert_eq!(select(&[held, nearer], Some(held.id)), Some(nearer.id), "a LAN, 30 % slower");
		let far_lan = seen(2, false, 16, 0, 9, false);
		assert_eq!(select(&[held, far_lan], Some(held.id)), Some(held.id), "a LAN, 60 % slower");

		let tailnet = Seen { rtt: Duration::from_micros(820), ..seen(1, false, 0, 1, 9, false) };
		let lan = Seen { rtt: Duration::from_micros(1000), ..seen(2, false, 0, 0, 9, false) };
		assert_eq!(select(&[tailnet, lan], Some(tailnet.id)), Some(lan.id), "the LAN takes it");
		assert_eq!(select(&[tailnet, lan], Some(lan.id)), Some(lan.id), "and keeps it");
		let quick_tailnet = Seen { rtt: Duration::from_micros(400), ..tailnet };
		assert_eq!(
			select(&[quick_tailnet, lan], Some(lan.id)),
			Some(quick_tailnet.id),
			"a farther path twice as fast takes it"
		);
	}

	/// Candidates from an interface listing like xeon's: the LAN's real
	/// NIC first, then the tailnet, then a public address; none of the
	/// Docker, libvirt or vmon bridges, nor loopback or link-local, and a
	/// macOS tailnet tunnel (a `utun` holding tailnet addresses) is kept
	/// while another `utun` is not.
	#[test]
	fn candidates_skip_virtual_interfaces_and_put_the_lan_first() {
		let ip = |text: &str| text.parse::<IpAddr>().expect("an address");
		let mut listed: Vec<(String, IpAddr)> = vec![
			(String::from("lo"), ip("127.0.0.1")),
			(String::from("tailscale0"), ip("100.97.175.76")),
			(String::from("enp5s0"), ip("192.168.1.69")),
			(String::from("enp5s0"), ip("fe80::1")),
			(String::from("enp6s0"), ip("203.0.113.7")),
			(String::from("docker0"), ip("172.17.0.1")),
			(String::from("virbr0"), ip("192.168.122.1")),
			(String::from("br-5f2a"), ip("172.18.0.1")),
			(String::from("veth12ab"), ip("10.10.0.1")),
			(String::from("utun7"), ip("10.8.0.2")),
			(String::from("utun3"), ip("fd7a:115c:a1e0::5")),
			(String::from("utun3"), ip("100.64.0.9")),
		];
		listed.extend((0..56).map(|n| (format!("vmon{n}"), ip(&format!("172.20.0.{}", n * 4 + 1)))));
		assert_eq!(candidate_ips(&listed), [
			ip("192.168.1.69"),
			ip("100.97.175.76"),
			ip("fd7a:115c:a1e0::5"),
			ip("100.64.0.9"),
			ip("203.0.113.7"),
		]);
		assert!(is_virtual("vEthernet (WSL)") && is_virtual("DOCKER_GWBRIDGE"));
		assert!(!is_virtual("Ethernet") && !is_virtual("en0") && !is_virtual("wlan0"));
	}

	/// A carrying direct path that falls silent hands the connection to
	/// the relay, or to another heard direct path; once heard again it
	/// takes the connection back from the relay.
	#[test]
	fn a_silent_direct_path_hands_the_connection_back() {
		let relay = seen(0, true, 80, 2, 10, false);
		let silent = seen(1, false, 2, 0, 9, true);
		assert_eq!(select(&[relay, silent], Some(silent.id)), Some(relay.id));
		let other = seen(2, false, 30, 1, 9, false);
		assert_eq!(select(&[relay, silent, other], Some(silent.id)), Some(other.id));
		let heard = seen(1, false, 2, 0, 9, false);
		assert_eq!(select(&[relay, heard], Some(relay.id)), Some(heard.id));
		assert_eq!(select(&[], None), None);
	}

	/// An acceptor carries the connection where its dialer marked: on the
	/// relay until the dialer's pick is established here, and back on it
	/// when that falls silent; never on a path of its own choosing, however
	/// much faster it looks from here.
	#[test]
	fn an_acceptor_carries_the_connection_where_its_dialer_does() {
		let relay = seen(0, true, 80, 2, 10, false);
		let picked = seen(1, false, 30, 2, 9, false);
		let faster = seen(2, false, 2, 0, 9, false);
		assert_eq!(follow(&[relay, picked, faster], Some(picked.id)), Some(picked.id));
		assert_eq!(follow(&[relay, faster], Some(picked.id)), Some(relay.id), "not established yet");
		assert_eq!(follow(&[relay, picked, faster], None), Some(relay.id), "nothing marked yet");
		let silent = Seen { silent: true, ..picked };
		assert_eq!(follow(&[relay, silent, faster], Some(picked.id)), Some(relay.id));
		assert_eq!(follow(&[relay, faster], Some(relay.id)), Some(relay.id));
		assert_eq!(follow(&[], Some(picked.id)), None);
	}

	/// Candidates: a fixed list as given (capped), none for `None`, the
	/// bound address of a specific bind, none on loopback, and the relay's
	/// view of a public address with the endpoint's own port, never a
	/// private or tailnet one.
	#[test]
	fn candidates_are_the_endpoints_addresses_and_its_public_one() {
		let port = |port| SocketAddr::from(([192, 168, 1, 7], port));
		let fixed: Vec<SocketAddr> = (1..40).map(port).collect();
		assert_eq!(Candidates::Fixed(fixed.clone()).addresses(port(1), None), fixed[..16]);
		assert!(Candidates::None.addresses(port(1), None).is_empty());
		let bound = SocketAddr::from(([192, 168, 1, 7], 8376));
		let public = SocketAddr::from(([203, 0, 113, 9], 0));
		assert_eq!(Candidates::Interfaces.addresses(bound, Some(public)), [
			bound,
			SocketAddr::from(([203, 0, 113, 9], 8376))
		]);
		let private = SocketAddr::from(([10, 0, 0, 1], 0));
		let tailnet = SocketAddr::from(([100, 100, 1, 1], 0));
		assert_eq!(Candidates::Interfaces.addresses(bound, Some(private)), [bound]);
		assert_eq!(Candidates::Interfaces.addresses(bound, Some(tailnet)), [bound]);
		let loopback = SocketAddr::from(([127, 0, 0, 1], 8376));
		assert!(Candidates::Interfaces.addresses(loopback, None).is_empty());
		let v4_only = SocketAddr::from(([0, 0, 0, 0], 8376));
		let all = Candidates::Interfaces.addresses(v4_only, None);
		assert!(all.iter().all(|addr| addr.is_ipv4() && addr.port() == 8376), "{all:?}");
		assert!(all.iter().all(|addr| !addr.ip().is_loopback()), "{all:?}");
	}

	#[test]
	fn interface_candidates_prefer_discovered_ports_to_relay_guess() {
		let bound = SocketAddr::from(([192, 168, 1, 7], 8376));
		let observed = SocketAddr::from(([203, 0, 113, 9], 443));
		let guess = SocketAddr::new(observed.ip(), bound.port());
		let reflexive = SocketAddr::new(observed.ip(), 50876);
		let mapped = SocketAddr::from(([203, 0, 113, 10], 61786));
		let extra = Arc::new(RwLock::new(Vec::new()));
		let direct = |candidates| Direct::new(candidates, bound, None, None, Some(extra.clone()));
		let interfaces = direct(Candidates::Interfaces);
		assert_eq!(interfaces.candidates_with_observed(Some(observed)), [bound, guess]);

		*extra.write() = vec![
			"[::ffff:203.0.113.9]:50876"
				.parse()
				.expect("a mapped address"),
			mapped,
			reflexive,
			SocketAddr::from(([0, 0, 0, 0], 50876)),
			SocketAddr::from(([127, 0, 0, 1], 50876)),
			"[2001:db8::1]:50876".parse().expect("an IPv6 address"),
		];
		assert_eq!(interfaces.candidates_with_observed(Some(observed)), [bound, reflexive, mapped]);
		assert!(
			direct(Candidates::None)
				.candidates_with_observed(Some(observed))
				.is_empty()
		);
		assert_eq!(
			direct(Candidates::Fixed(vec![bound])).candidates_with_observed(Some(observed)),
			[bound]
		);
	}

	/// The candidates datagram reads back as written; anything else, a
	/// count past the cap or a cut list reads as none.
	#[test]
	fn the_candidates_datagram_reads_back_and_refuses_the_rest() {
		let addrs = [
			SocketAddr::from(([192, 168, 1, 7], 8376)),
			"[2001:db8::1]:443".parse().expect("an address"),
		];
		let datagram = encode_candidates(&addrs);
		assert_eq!(decode_candidates(&datagram), Some(addrs.to_vec()));
		assert_eq!(decode_candidates(&datagram[..datagram.len() - 1]), None, "cut");
		assert_eq!(decode_candidates(&[2, 0]), None, "another kind");
		assert_eq!(decode_candidates(&[CANDIDATES, 17]), None, "past the cap");
		assert_eq!(decode_candidates(&[CANDIDATES, 0]), Some(Vec::new()));
	}

	/// Permits: an address heard from may be sent to, for a while; one
	/// permitted, until its permit ends; anything else is refused and
	/// counted. IPv4-mapped and plain IPv4 are one address.
	#[test]
	fn an_accepting_endpoint_sends_only_where_it_heard_or_was_permitted() {
		let permits = Permits::new();
		let now = Instant::now();
		let peer = SocketAddr::from(([198, 51, 100, 7], 4000));
		let mapped: SocketAddr = "[::ffff:198.51.100.7]:4000".parse().expect("an address");
		let stranger = SocketAddr::from(([198, 51, 100, 8], 4000));
		assert!(!permits.allows(peer, now));
		permits.heard(mapped, now);
		assert!(permits.allows(peer, now));
		assert!(!permits.allows(peer, now + HEARD_FOR + Duration::from_secs(1)), "heard long ago");
		assert!(!permits.allows(stranger, now));
		permits.permit(stranger, Duration::from_secs(60), now);
		assert!(permits.allows(stranger, now + Duration::from_secs(59)));
		assert!(!permits.allows(stranger, now + Duration::from_secs(61)));
		assert_eq!(permits.refused(), 4);
	}

	/// A flood of sources fills the permits: to make room, the merely heard
	/// are forgotten, a live permit is not.
	#[test]
	fn a_flood_of_sources_forgets_the_heard_but_keeps_the_permitted() {
		let permits = Permits::new();
		let now = Instant::now();
		let dialed = SocketAddr::from(([203, 0, 113, 9], 443));
		let source = |n: u32| SocketAddr::from((Ipv4Addr::from(n), 1));
		let flood = u32::try_from(MAX_ADDRESSES).expect("the cap fits a u32");
		permits.permit(dialed, PERMIT_FOR, now);
		for n in 0..flood {
			permits.heard(source(n), now);
		}
		assert!(permits.allows(dialed, now), "the permit outlives the flood");
		assert!(permits.allows(source(flood - 1), now), "the source that made room is heard");
		assert!(!permits.allows(source(0), now), "the flood's first sources are forgotten");
	}

	/// A `side` connection task's book at `now`: on the relay (path 0) with
	/// a direct path (1) beside it, both ends' candidates known.
	fn book(side: Side, now: Instant) -> Book {
		let at = SocketAddr::from(([192, 168, 1, 7], 8376));
		let track = |relayed| Track { remote: at, relayed, rx: 0, heard: now, samples: 0 };
		let active =
			ActivePath { kind: PathKind::Relayed, addr: None, rtt: None, id: PathId::ZERO };
		Book {
			side,
			direct: Direct::new(Candidates::None, at, None, None, None),
			state: Arc::new(PathState::live(active)),
			paths: HashMap::from([(PathId::ZERO, track(true)), (PathId::from(1_u32), track(false))]),
			pending: Vec::new(),
			selected: Some(PathId::ZERO),
			chosen: None,
			locals: vec![at],
			remotes: vec![at],
			refresh: false,
			round_at: None,
			rounds: 0,
			open: true,
			permitted: None,
			pending_open: None,
		}
	}

	/// An acceptor back on the relay from a direct path has no round due
	/// (it never probes), so once a round's time passes its task still
	/// sleeps until its next look instead of waking at once, pass after
	/// pass (one core spun under `tern remote serve`).
	#[test]
	fn an_acceptor_back_on_the_relay_never_has_a_round_due() {
		let now = Instant::now();
		let mut book = book(Side::Acceptor, now);
		assert!(!book.round_due(true, false, now));
		let later = now + EAGER_EVERY;
		assert!(!book.round_due(false, false, later));
		assert_eq!(book.round_at, None);
		assert!(book.wake(later).is_some_and(|wake| wake > later), "the task sleeps");
	}

	/// A dialer's round is due only while one can run: the peer
	/// withdrawing its candidates, or a direct path taking the connection,
	/// clears the deadline instead of leaving it to pass; the candidates
	/// coming back bring a round within [`FIRST_ROUND`].
	#[test]
	fn a_dialer_has_a_round_due_only_while_one_can_run() {
		let now = Instant::now();
		let mut book = book(Side::Dialer, now);
		assert!(!book.round_due(true, false, now), "back on the relay, the next round waits");
		assert_eq!(book.round_at, Some(now + EAGER_EVERY));
		let later = now + EAGER_EVERY;
		let remotes = std::mem::take(&mut book.remotes);
		assert!(!book.round_due(false, true, later));
		assert_eq!(book.round_at, None, "no peer candidates, no round due");
		assert!(book.wake(later).is_some_and(|wake| wake > later), "the task sleeps");
		book.remotes = remotes;
		assert!(!book.round_due(false, true, later));
		assert!(book.round_due(false, false, later + FIRST_ROUND));
		book.selected = Some(PathId::from(1_u32));
		assert!(!book.round_due(false, false, later + LAZY_EVERY));
		assert_eq!(book.round_at, None, "a direct path carries the connection");
	}

	/// Once all direct paths are settled, the multipath book ticks at
	/// [`SETTLED_TICK`] (and scales up with relaxed keep-alive) rather than
	/// waking the CPU every 250 ms.
	#[test]
	fn settled_multipath_book_slows_its_wake_cadence() {
		let now = Instant::now();
		let mut book = book(Side::Dialer, now);
		// Unsettled direct path (0 samples < SETTLED) keeps fast 250 ms tick.
		assert_eq!(book.wake(now), Some(now + TICK));
		// Once settled, drops to SETTLED_TICK (1 s).
		for track in book.paths.values_mut() {
			track.samples = SETTLED;
		}
		assert_eq!(book.wake(now), Some(now + SETTLED_TICK));
		// Under relaxed 5 s keep-alive, scales up to half keep-alive (2.5 s).
		book
			.state
			.keep_alive
			.send_replace(crate::tls::POWER_SAVE_KEEP_ALIVE);
		assert_eq!(book.wake(now), Some(now + crate::tls::POWER_SAVE_KEEP_ALIVE / 2));
	}

	/// The dialer's stall budget tracks its active keep-alive cadence while
	/// the acceptor always allows for a mobile peer relaxed to
	/// [`crate::tls::POWER_SAVE_KEEP_ALIVE`].
	#[test]
	fn acceptor_stall_budget_accommodates_power_save_keep_alive() {
		assert_eq!(direct_stall_after(Side::Dialer, crate::tls::KEEP_ALIVE, None), live::STALL);
		assert_eq!(
			direct_stall_after(Side::Dialer, crate::tls::POWER_SAVE_KEEP_ALIVE, None),
			crate::tls::POWER_SAVE_KEEP_ALIVE * 3
		);
		assert_eq!(
			direct_stall_after(Side::Acceptor, crate::tls::KEEP_ALIVE, None),
			crate::tls::POWER_SAVE_KEEP_ALIVE * 3
		);
	}
}

#[cfg(all(test, feature = "testing"))]
mod relay_tests {
	use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

	use parking_lot::Mutex;

	use super::*;
	use crate::{
		NodeKey,
		infra::ProxyMode,
		punch::{self, PunchConfig},
		relay::{RelayIdentity, RelayTarget, Relaying},
		testing::relay::{Behaviour, LoopbackRelay},
		tls::{self, ClientAuth, TlsOpts},
	};

	const WAIT: Duration = Duration::from_secs(5);
	const ALPN: &[u8] = b"nettest/direct/1";

	fn opts() -> TlsOpts {
		TlsOpts {
			alpns:           vec![ALPN],
			idle:            Duration::from_secs(30),
			bidi:            16,
			uni:             16,
			early_data:      false,
			client_auth:     ClientAuth::Optional,
			max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
			congestion:      tls::Congestion::Cubic,
			legacy_until:    u64::MAX,
		}
	}

	async fn start_relay() -> LoopbackRelay {
		LoopbackRelay::with(Behaviour {
			v2_only: true,
			legacy_until: u64::MAX,
			..Behaviour::default()
		})
		.await
		.expect("relay starts")
	}

	async fn wait_linked(relay: &LoopbackRelay, count: usize) {
		tokio::time::timeout(WAIT, async {
			while relay.links() < count {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("nodes linked to relay");
	}

	fn bind_endpoint(
		relay: &LoopbackRelay,
		key: &NodeKey,
		server: Option<noq::ServerConfig>,
		candidates: Candidates,
	) -> punch::Bound {
		let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback socket");
		let relaying = Relaying {
			identity:   RelayIdentity::of(key).with_legacy_until(u64::MAX),
			target:     RelayTarget::new(relay.url()),
			proxy:      ProxyMode::Off,
			user_agent: None,
		};
		let punch_cfg = PunchConfig {
			stun_servers: Some(Vec::new()),
			portmap: false,
			..PunchConfig::for_client()
		};
		punch::bind(
			socket,
			noq::EndpointConfig::default(),
			server,
			Some(relaying),
			candidates,
			punch_cfg,
		)
		.expect("punch bind")
	}

	async fn wait_for_remote_addr(quic: &noq::Connection, expected: SocketAddr) {
		let mut updates = Box::pin(quic.nat_traversal_updates());
		tokio::time::timeout(WAIT, async {
			loop {
				if quic
					.get_remote_nat_traversal_addresses()
					.is_ok_and(|addrs| addrs.contains(&expected))
				{
					return;
				}
				assert!(next(&mut updates).await.is_some(), "nat traversal updates ended");
			}
		})
		.await
		.expect("peer received advertised candidate");
	}

	/// An acceptor that connects on the relay with no initial local candidates
	/// later publishes discovered candidates to its existing peer when endpoint
	/// discovery notifies it.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn acceptor_with_empty_initial_candidates_advertises_on_discovery_update() {
		let relay = start_relay().await;
		let acceptor_key = NodeKey::generate_ephemeral_with_legacy().expect("acceptor key");
		let dialer_key = NodeKey::generate_ephemeral_with_legacy().expect("dialer key");
		let tls_opts = opts();
		let server_cfg = tls::server_config(&acceptor_key, &tls_opts).expect("server config");

		let acceptor = bind_endpoint(&relay, &acceptor_key, Some(server_cfg), Candidates::Interfaces);
		let dialer = bind_endpoint(&relay, &dialer_key, None, Candidates::None);
		wait_linked(&relay, 2).await;

		let server_id = acceptor_key.legacy_id().expect("legacy id");
		let relay_addr = dialer
			.link
			.as_ref()
			.expect("dialer relay link")
			.reach(server_id, WAIT)
			.await
			.expect("relay route");
		let client_cfg = tls::node_client_config(
			&dialer_key,
			Some(server_id),
			Arc::new(Mutex::new(None)),
			&tls_opts,
			None,
		)
		.expect("client config");

		let accept_fut = async {
			let incoming = acceptor
				.endpoint
				.accept()
				.await
				.expect("incoming connection");
			let quic = tokio::time::timeout(WAIT, incoming)
				.await
				.expect("accept timeout")
				.expect("accept ok");
			acceptor.direct.accepted(&Conn::from(quic))
		};
		let dial_fut = async {
			let connecting = dialer
				.endpoint
				.connect_with(client_cfg, relay_addr, "stencil-node")
				.expect("connect_with");
			let quic = tokio::time::timeout(WAIT, connecting)
				.await
				.expect("connect timeout")
				.expect("connect ok");
			dialer.direct.dialed(&Conn::from(quic))
		};
		let (server_conn, client_conn) = tokio::join!(accept_fut, dial_fut);
		server_conn.advertise_direct();

		// Let initial negotiation settle with empty local candidates on both
		// sides.
		tokio::time::sleep(Duration::from_millis(150)).await;
		let late: SocketAddr = "203.0.113.10:8376".parse().expect("candidate");
		assert!(
			!client_conn
				.quic()
				.get_remote_nat_traversal_addresses()
				.unwrap_or_default()
				.contains(&late),
			"no candidates before discovery"
		);

		let extra = acceptor.direct.0.extra.as_ref().expect("extra candidates");
		*extra.write() = vec![late];
		acceptor.direct.notify_candidates_changed();

		wait_for_remote_addr(client_conn.quic(), late).await;

		dialer.endpoint.close(0u32.into(), b"done");
		acceptor.endpoint.close(0u32.into(), b"done");
	}

	/// A dialer that connects on the relay with no initial local candidates
	/// advertises, permits, and probes on the existing connection once endpoint
	/// discovery supplies a candidate, delivering it to the acceptor.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn dialer_with_empty_initial_candidates_probes_after_discovery_update() {
		let relay = start_relay().await;
		let acceptor_key = NodeKey::generate_ephemeral_with_legacy().expect("acceptor key");
		let dialer_key = NodeKey::generate_ephemeral_with_legacy().expect("dialer key");
		let tls_opts = opts();
		let server_cfg = tls::server_config(&acceptor_key, &tls_opts).expect("server config");

		let sink_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("sink socket");
		let sink_addr = sink_sock.local_addr().expect("sink addr");
		let acceptor =
			bind_endpoint(&relay, &acceptor_key, Some(server_cfg), Candidates::Fixed(vec![sink_addr]));
		let dialer = bind_endpoint(&relay, &dialer_key, None, Candidates::Interfaces);
		wait_linked(&relay, 2).await;

		let server_id = acceptor_key.legacy_id().expect("legacy id");
		let relay_addr = dialer
			.link
			.as_ref()
			.expect("dialer relay link")
			.reach(server_id, WAIT)
			.await
			.expect("relay route");
		let client_cfg = tls::node_client_config(
			&dialer_key,
			Some(server_id),
			Arc::new(Mutex::new(None)),
			&tls_opts,
			None,
		)
		.expect("client config");

		let accept_fut = async {
			let incoming = acceptor
				.endpoint
				.accept()
				.await
				.expect("incoming connection");
			let quic = tokio::time::timeout(WAIT, incoming)
				.await
				.expect("accept timeout")
				.expect("accept ok");
			acceptor.direct.accepted(&Conn::from(quic))
		};
		let dial_fut = async {
			let connecting = dialer
				.endpoint
				.connect_with(client_cfg, relay_addr, "stencil-node")
				.expect("connect_with");
			let quic = tokio::time::timeout(WAIT, connecting)
				.await
				.expect("connect timeout")
				.expect("connect ok");
			dialer.direct.dialed(&Conn::from(quic))
		};
		let (server_conn, client_conn) = tokio::join!(accept_fut, dial_fut);
		server_conn.advertise_direct();

		// Dialer hears the acceptor's candidate while still having zero local
		// candidates: it must neither advertise empty candidates nor permit
		// anything.
		wait_for_remote_addr(client_conn.quic(), sink_addr).await;
		tokio::time::sleep(Duration::from_millis(150)).await;
		let acceptor_permits = acceptor.direct.0.permits.as_ref().expect("permits");
		let discovered: SocketAddr = "198.51.100.20:8376".parse().expect("candidate");
		assert!(
			!acceptor_permits.allows(discovered, Instant::now()),
			"dialer should not send candidates datagram before local discovery completes"
		);

		let extra = dialer.direct.0.extra.as_ref().expect("extra candidates");
		*extra.write() = vec![discovered];
		dialer.direct.notify_candidates_changed();

		tokio::time::timeout(WAIT, async {
			while !acceptor_permits.allows(discovered, Instant::now()) {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("acceptor permitted dialer candidate from probe datagram");

		drop(sink_sock);
		dialer.endpoint.close(0u32.into(), b"done");
		acceptor.endpoint.close(0u32.into(), b"done");
	}

	/// Selecting a direct path aborts any background port-guessing task at
	/// once so its sockets and slot are released immediately.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn direct_selection_aborts_background_port_guess() {
		let relay = start_relay().await;
		let acceptor_key = NodeKey::generate_ephemeral_with_legacy().expect("acceptor key");
		let dialer_key = NodeKey::generate_ephemeral_with_legacy().expect("dialer key");
		let tls_opts = opts();
		let server_cfg = tls::server_config(&acceptor_key, &tls_opts).expect("server config");

		let acceptor_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("acceptor socket");
		let acceptor_addr = acceptor_sock.local_addr().expect("acceptor addr");
		drop(acceptor_sock);
		let acceptor_sock = UdpSocket::bind(acceptor_addr).expect("rebind acceptor");
		let acceptor_relaying = Relaying {
			identity:   RelayIdentity::of(&acceptor_key).with_legacy_until(u64::MAX),
			target:     RelayTarget::new(relay.url()),
			proxy:      ProxyMode::Off,
			user_agent: None,
		};
		let acceptor = punch::bind(
			acceptor_sock,
			noq::EndpointConfig::default(),
			Some(server_cfg),
			Some(acceptor_relaying),
			Candidates::Fixed(vec![acceptor_addr]),
			PunchConfig {
				stun_servers: Some(Vec::new()),
				portmap: false,
				..PunchConfig::for_server()
			},
		)
		.expect("acceptor bind");

		let dialer_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("dialer socket");
		let dialer_addr = dialer_sock.local_addr().expect("dialer addr");
		let dialer_relaying = Relaying {
			identity:   RelayIdentity::of(&dialer_key).with_legacy_until(u64::MAX),
			target:     RelayTarget::new(relay.url()),
			proxy:      ProxyMode::Off,
			user_agent: None,
		};
		let dialer = punch::bind(
			dialer_sock,
			noq::EndpointConfig::default(),
			None,
			Some(dialer_relaying),
			Candidates::Fixed(vec![dialer_addr]),
			PunchConfig {
				stun_servers: Some(Vec::new()),
				portmap: false,
				..PunchConfig::for_client()
			},
		)
		.expect("dialer bind");
		wait_linked(&relay, 2).await;

		let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
		let (_tx, rx) = oneshot::channel();
		let task = tokio::spawn(async move {
			let _sentinel = dropped_tx;
			std::future::pending::<()>().await;
		});
		let bg = BackgroundGuess::running(rx, task.abort_handle());

		let accept_fut = async {
			let incoming = tokio::time::timeout(WAIT, acceptor.endpoint.accept())
				.await
				.expect("accept timeout")
				.expect("incoming");
			let quic = tokio::time::timeout(WAIT, incoming)
				.await
				.expect("handshake timeout")
				.expect("handshake ok");
			acceptor.direct.accepted(&Conn::from(quic))
		};
		let dial_fut = async {
			let link = dialer.link.as_ref().expect("dialer link");
			let peer = acceptor_key.legacy_id().expect("legacy id");
			let reaching = link.reaching(peer, WAIT).await.expect("reaching");
			let client_cfg = tls::node_client_config(
				&dialer_key,
				Some(peer),
				Arc::new(Mutex::new(None)),
				&tls_opts,
				None,
			)
			.expect("client cfg");
			let quic = tokio::time::timeout(
				WAIT,
				dialer
					.endpoint
					.connect_with(client_cfg, reaching.addr(), "stencil-node")
					.expect("connect_with"),
			)
			.await
			.expect("connect timeout")
			.expect("connect ok");
			dialer.direct.dialed_with_guess(&Conn::from(quic), Some(bg))
		};
		let (server_conn, client_conn) = tokio::join!(accept_fut, dial_fut);
		server_conn.advertise_direct();

		let mut changes = client_conn.path_changes();
		tokio::time::timeout(WAIT, async {
			while changes.borrow_and_update().kind != crate::PathKind::Direct {
				changes.changed().await.expect("path changes open");
			}
		})
		.await
		.expect("connection moved to direct path");

		// Dropping `BackgroundGuess` aborts the background task immediately,
		// closing `dropped_tx`.
		tokio::time::timeout(Duration::from_secs(1), dropped_rx)
			.await
			.expect("background guess aborted once direct path was selected")
			.expect_err("sentinel dropped on abort");

		dialer.endpoint.close(0u32.into(), b"done");
		acceptor.endpoint.close(0u32.into(), b"done");
	}
}
