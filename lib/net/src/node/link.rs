//! Watching connections and keeping them up.
//!
//! Every connection the runtime hands out is watched until it closes
//! ([`Hub`], which broadcasts its [`PeerEvent`]s and lists it for
//! [`Net::connections`]), and a [`Link`] keeps one peer's connection on one
//! protocol up, reconnecting with backoff.
//!
//! An idle node wakes as little as it can: one watchdog task looks at all
//! of the node's connections together every [`WATCH_EVERY`] (none while it
//! has none), each connection's closing is awaited without a timer, and a
//! link follows its connection's stalls through the hub instead of a
//! timer of its own.

use std::{
	collections::HashMap,
	net::SocketAddr,
	pin::pin,
	sync::{
		Arc, Weak,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use parking_lot::Mutex;
use tokio::{
	sync::{Notify, broadcast, watch},
	task::AbortHandle,
	time::{Instant, Interval, MissedTickBehavior},
};

use super::{NetError, PeerConn, net::Net, pool::Key};
use crate::{
	Conn, ConnInfo, ConnectionError, LinkState, NodeId, PathKind, PeerEvent, PeerEventKind,
	PeerInfo,
	conn::{ActivePath, PathState},
	live::{self, Liveness, Watchdog},
};

/// How often the watchdog looks at the node's connections: a stall is told
/// within this of the stall window.
const WATCH_EVERY: Duration = Duration::from_millis(250);
/// How many events the broadcast keeps for a receiver that falls behind.
const EVENTS: usize = 1024;

/// Tells noq that every path of the node's endpoint recovers in place after
/// a stall.
///
/// Without a hint, a client-side multipath connection replaces each path
/// with a new one to the same address (noq-proto 1.4,
/// `Connection::handle_network_change`), and the new path's first
/// ack-eliciting packet restarts the connection's idle timer (its
/// `permit_idle_reset` starts set): a link that stalled would be lost a
/// stall window later than its idle timeout says. In place, the path is
/// pinged, as a connection without multipath does.
#[derive(Debug)]
struct InPlace;

impl noq::NetworkChangeHint for InPlace {
	fn is_path_recoverable(&self, _path_id: noq::PathId, _network_path: noq::FourTuple) -> bool {
		true
	}
}

/// A connection without keeping it open: what the runtime's registries
/// hold, so that a connection everyone else dropped closes (noq closes a
/// connection whose last handle is gone).
#[derive(Clone)]
pub(super) struct WeakConn(noq::WeakConnectionHandle, Arc<PathState>);

impl WeakConn {
	/// A weak handle to `conn`.
	pub(super) fn of(conn: &Conn) -> Self {
		Self(conn.quic().weak_handle(), Arc::clone(conn.path_state()))
	}

	/// The connection, while someone holds it.
	pub(super) fn upgrade(&self) -> Option<Conn> {
		self
			.0
			.upgrade()
			.map(|quic| Conn::with_paths(quic, Arc::clone(&self.1)))
	}
}

/// The node's watched connections: its event broadcast, its live
/// connections for [`Net::connections`] and shutdown, and their
/// watchdogs. Shared by the node, its listeners and links.
pub(super) struct Hub {
	/// The broadcast's sender.
	events:   broadcast::Sender<PeerEvent>,
	/// The connections being watched, by key.
	live:     Mutex<HashMap<u64, Watched>>,
	/// The next key in `live`.
	next:     AtomicU64,
	/// Wakes the watchdog task when a connection arrives while it rests
	/// (it has nothing to watch).
	woken:    Arc<Notify>,
	/// The direct address each node's connection last moved to from
	/// another path: what the next dial to the node tries first.
	upgraded: Mutex<HashMap<NodeId, SocketAddr>>,
}

/// A connection the watchdog watches.
struct Watched {
	/// Its peer.
	peer:     Arc<PeerInfo>,
	/// Its protocol.
	alpn:     &'static [u8],
	/// The connection.
	conn:     WeakConn,
	/// Its stable id, by which a link finds it ([`Hub::stalls`]).
	id:       usize,
	/// Its silence so far.
	watchdog: Watchdog,
	/// Whether it is stalled now, for the link that holds it.
	stalled:  watch::Sender<bool>,
	/// The path it was last told on.
	path:     ActivePath,
}

impl Hub {
	/// A hub watching nothing.
	pub(super) fn new() -> Arc<Self> {
		Arc::new(Self {
			events:   broadcast::channel(EVENTS).0,
			live:     Mutex::default(),
			next:     AtomicU64::new(0),
			woken:    Arc::new(Notify::new()),
			upgraded: Mutex::default(),
		})
	}

	/// The direct address `node`'s connection last moved to from another
	/// path (the relay), if any: tried first by the next dial.
	pub(super) fn upgraded(&self, node: &NodeId) -> Option<SocketAddr> {
		self.upgraded.lock().get(node).copied()
	}

	/// Forgets `node`'s [`Hub::upgraded`] address (a dial found it dead).
	pub(super) fn forget_upgraded(&self, node: &NodeId) {
		self.upgraded.lock().remove(node);
	}

	/// Starts the watchdog task, which ends with the hub (or when the
	/// returned handle aborts it).
	pub(super) fn start(self: &Arc<Self>) -> AbortHandle {
		let (hub, woken) = (Arc::downgrade(self), Arc::clone(&self.woken));
		tokio::spawn(watchdog(hub, woken)).abort_handle()
	}

	/// A new receiver of the events ([`Net::events`]).
	pub(super) fn subscribe(&self) -> broadcast::Receiver<PeerEvent> {
		self.events.subscribe()
	}

	/// Broadcasts `kind` for `node`'s connection on `alpn` (nobody
	/// listening is fine).
	fn send(&self, node: NodeId, alpn: &'static [u8], kind: PeerEventKind) {
		let _ = self.events.send(PeerEvent { node, alpn, kind });
	}

	/// Announces `conn`, just dialed or delivered
	/// ([`PeerEventKind::Connected`]), and watches it until it closes: stalls
	/// and resumes as the watchdog sees them, then [`PeerEventKind::Lost`].
	/// Nothing here holds a handle to the connection.
	pub(super) fn watch(self: &Arc<Self>, conn: &PeerConn) {
		let key = self.next.fetch_add(1, Ordering::Relaxed);
		let (node, alpn) = (conn.peer.node, conn.alpn);
		self.live.lock().insert(key, Watched {
			peer: Arc::clone(&conn.peer),
			alpn,
			conn: WeakConn::of(&conn.conn),
			id: conn.stable_id(),
			watchdog: Watchdog::new(conn.received(), Instant::now()),
			stalled: watch::channel(false).0,
			path: conn.active(),
		});
		self.woken.notify_one();
		let connected = PeerEventKind::Connected { way: conn.peer.way.clone(), path: conn.path() };
		self.send(node, alpn, connected);
		let hub = Arc::clone(self);
		let closed = conn.conn.quic().on_closed();
		tokio::spawn(async move { hub.lost(key, Some(closed.await.reason)) });
	}

	/// Whether `conn` is stalled, as the watchdog sees it, while it is
	/// watched: what a [`Link`] holding it follows.
	fn stalls(&self, conn: &Conn) -> Option<watch::Receiver<bool>> {
		let id = conn.stable_id();
		let live = self.live.lock();
		live
			.values()
			.find(|watched| watched.id == id)
			.map(|watched| watched.stalled.subscribe())
	}

	/// Forgets the connection watched as `key`, gone because of `error`
	/// (`None`: dropped by everyone), telling [`PeerEventKind::Lost`] once.
	fn lost(&self, key: u64, error: Option<ConnectionError>) {
		let Some(watched) = self.live.lock().remove(&key) else {
			return;
		};
		let error = error.unwrap_or(ConnectionError::LocallyClosed);
		self.send(watched.peer.node, watched.alpn, PeerEventKind::Lost { error });
	}

	/// Looks at every watched connection at `now`, telling the stalls and
	/// resumes; `false` when nothing is watched (the watchdog rests).
	fn check(&self, now: Instant) -> bool {
		let mut told = Vec::new();
		let mut gone = Vec::new();
		let watching = {
			let mut live = self.live.lock();
			for (&key, watched) in live.iter_mut() {
				let Some(conn) = watched.conn.upgrade() else {
					gone.push(key);
					continue;
				};
				let quiet = live::stall_after(conn.rtt());
				let heard = watched.watchdog.heard(conn.received(), now, quiet);
				let active = conn.active();
				drop(conn);
				if (active.kind, active.addr) != (watched.path.kind, watched.path.addr) {
					watched.path = active;
					if let Some(addr) = active.addr {
						// Under the legacy id too, which an upgraded peer may
						// be dialed by.
						let mut upgraded = self.upgraded.lock();
						for node in std::iter::once(watched.peer.node).chain(watched.peer.alias) {
							upgraded.insert(node, addr);
						}
					}
					let moved = PeerEventKind::PathChanged { path: active.kind, addr: active.addr };
					told.push((watched.peer.node, watched.alpn, moved));
				}
				let kind = match heard {
					Some(Liveness::Stalled) => PeerEventKind::Stalled,
					Some(Liveness::Resumed) => PeerEventKind::Resumed,
					None => continue,
				};
				watched
					.stalled
					.send_replace(heard == Some(Liveness::Stalled));
				told.push((watched.peer.node, watched.alpn, kind));
			}
			!live.is_empty()
		};
		for (node, alpn, kind) in told {
			self.send(node, alpn, kind);
		}
		for key in gone {
			self.lost(key, None);
		}
		watching
	}

	/// Every live connection watched, with its peer, protocol and RTT.
	pub(super) fn connections(&self) -> Vec<ConnInfo> {
		let live = self.live.lock();
		live
			.values()
			.filter_map(|watched| {
				let conn = watched.conn.upgrade()?;
				conn.close_reason().is_none().then(|| ConnInfo {
					peer: PeerInfo::clone(&watched.peer),
					alpn: watched.alpn,
					rtt:  conn.rtt(),
					path: conn.path(),
				})
			})
			.collect()
	}

	/// Closes every live connection watched with `code` and `reason`.
	pub(super) fn close_all(&self, code: u32, reason: &[u8]) {
		let live: Vec<WeakConn> = self
			.live
			.lock()
			.values()
			.map(|watched| watched.conn.clone())
			.collect();
		for conn in live.iter().filter_map(WeakConn::upgrade) {
			conn.close(code, reason);
		}
	}
}

/// The node's watchdog task ([`Hub::start`]): every [`WATCH_EVERY`] it
/// looks at all the hub's connections at once ([`Hub::check`]); with none
/// to watch it waits for one (`woken`) instead of ticking. It ends with
/// the hub.
async fn watchdog(hub: Weak<Hub>, woken: Arc<Notify>) {
	let mut tick = ticker();
	loop {
		tick.tick().await;
		let Some(hub) = hub.upgrade() else {
			return;
		};
		let watching = hub.check(Instant::now());
		drop(hub);
		if !watching {
			woken.notified().await;
			tick.reset();
		}
	}
}

/// A tick every [`WATCH_EVERY`], the first one [`WATCH_EVERY`] from now;
/// a late tick does not bunch up the next ones.
fn ticker() -> Interval {
	let mut tick = tokio::time::interval_at(Instant::now() + WATCH_EVERY, WATCH_EVERY);
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	tick
}

/// A peer's connection on one protocol, kept up ([`Net::maintain`]): what
/// the embedding daemon holds for a peer it talks to all the time.
///
/// The link dials through the node's pool, so its connection is the one
/// [`Net::connect`] returns. A lost connection is dialed again at once,
/// then after a [`live::backoff`] that grows to 2 s while dials fail (busy,
/// unreachable, not serving: every failure is retried); once the link had
/// a connection, each attempt is cut off after
/// [`live::reconnect_deadline`] and starts with the RTT it measured, so a
/// network that comes back is used within one backoff and a round trip,
/// and a slow one still gets through.
/// A stall ([`LinkState::Stalled`]) makes the node's direct endpoint
/// recover its paths in place.
///
/// Dropping the link stops it; its connection stays in the pool until it
/// is idle for
/// [`NetConfig::pool_idle_close`](super::NetConfig::pool_idle_close).
pub struct Link {
	/// The node it dials through.
	net:     Net,
	/// The peer and the protocol.
	key:     Key,
	/// The task keeping it up.
	task:    AbortHandle,
	/// Where it stands.
	state:   watch::Receiver<LinkState>,
	/// Its connection while it has one.
	current: Arc<Mutex<Option<PeerConn>>>,
}

impl Link {
	/// The connection, while the link has one (stalled included).
	pub fn current(&self) -> Option<PeerConn> {
		self.current.lock().clone()
	}

	/// Where the link stands, and each change.
	pub fn watch(&self) -> watch::Receiver<LinkState> {
		self.state.clone()
	}
}

impl Drop for Link {
	fn drop(&mut self) {
		self.task.abort();
		self.net.0.pool.lock().unlink(self.key);
	}
}

impl Net {
	/// Keeps a connection to `node` on `alpn` up until the returned
	/// [`Link`] is dropped (see there); the embedding daemon's links to the
	/// peers it replicates with. Runs on the current tokio runtime.
	pub fn maintain(&self, node: NodeId, alpn: &'static [u8]) -> Link {
		let key = (node, alpn);
		let (state, watched) = watch::channel(LinkState::Connecting);
		let current = Arc::new(Mutex::new(None));
		self.0.pool.lock().link(key);
		let task = tokio::spawn(keep(self.clone(), key, state, Arc::clone(&current)));
		Link { net: self.clone(), key, task: task.abort_handle(), state: watched, current }
	}
}

/// A link's task: keeps `key`'s connection up ([`keep_up`]) until the
/// node shuts down.
async fn keep(
	net: Net,
	key: Key,
	state: watch::Sender<LinkState>,
	current: Arc<Mutex<Option<PeerConn>>>,
) {
	let mut stopped = net.0.stopped.subscribe();
	tokio::select! {
		() = keep_up(&net, key, &state, &current) => {},
		_ = stopped.wait_for(|stopped| *stopped) => {},
	}
	*current.lock() = None;
}

/// Dials `key`'s connection, holds it until it closes, and dials again
/// after the backoff; returns once the node is shut down.
async fn keep_up(
	net: &Net,
	(node, alpn): Key,
	state: &watch::Sender<LinkState>,
	current: &Mutex<Option<PeerConn>>,
) {
	let mut failures = 0_u32;
	let mut rtt = None;
	loop {
		set(state, LinkState::Connecting);
		let attempt = net.connect_rtt(node, alpn, rtt);
		let dialed = match rtt {
			Some(_) => {
				let deadline = live::reconnect_deadline(failures.saturating_add(1), rtt);
				tokio::time::timeout(deadline, attempt).await.ok()
			},
			None => Some(attempt.await),
		};
		match dialed {
			Some(Ok(conn)) => {
				failures = 0;
				*current.lock() = Some(conn.clone());
				set(state, LinkState::Connected);
				rtt = hold(net, &conn, state).await.or(rtt);
				*current.lock() = None;
			},
			Some(Err(NetError::Closed)) => return,
			Some(Err(error)) => {
				failures = failures.saturating_add(1);
				tracing::debug!(node = %node.short(), error = %error, "link dial failed");
			},
			None => failures = failures.saturating_add(1),
		}
		let retry_in = live::backoff(failures.saturating_add(1));
		set(state, LinkState::Lost { retry_in });
		tokio::time::sleep(retry_in).await;
	}
}

/// Holds `conn` until it closes, telling stalls and resumes in `state`;
/// returns its last RTT.
async fn hold(net: &Net, conn: &PeerConn, state: &watch::Sender<LinkState>) -> Option<Duration> {
	let mut rtt = conn.rtt();
	let mut closed = pin!(conn.closed());
	// The hub's watchdog tells the stalls: no timer of the link's own.
	let Some(mut stalled) = net.0.hub.stalls(conn.conn()) else {
		closed.await;
		return conn.rtt().or(rtt);
	};
	loop {
		tokio::select! {
			_ = &mut closed => return conn.rtt().or(rtt),
			changed = stalled.changed() => {
				if changed.is_err() {
					// No longer watched: it closed.
					closed.await;
					return conn.rtt().or(rtt);
				}
				rtt = conn.rtt().or(rtt);
				if *stalled.borrow_and_update() {
					set(state, LinkState::Stalled);
					// The node's one endpoint also serves: a fresh socket
					// would move its port, so its paths recover in place. A
					// relayed path recovers with the relay link, which is
					// asked to prove itself (and is redialed when it
					// cannot).
					if conn.path() == PathKind::Relayed {
						if let Some(relay) = &net.0.relay {
							relay.check();
						}
					} else {
						net.0.endpoint.handle_network_change(Some(Arc::new(InPlace)));
					}
					net.0.punch.refresh();
				} else {
					set(state, LinkState::Connected);
				}
			},
		}
	}
}

/// Moves `state` to `to`, waking its watchers only when that changes it.
fn set(state: &watch::Sender<LinkState>, to: LinkState) {
	state.send_if_modified(|now| std::mem::replace(now, to) != to);
}
