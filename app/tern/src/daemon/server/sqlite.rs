//! SQLite sessions ([`Reply::Sqlite`] answers them): the engines the daemon
//! runs for windows' SQLite blocks on this host.
//!
//! A session's feed ([`Feed`]) holds one engine ([`Db`]: a connection on a
//! thread of its own) and numbers what it reports. Interrupts, cancels and
//! stale marks act on the engine at once; ops queue behind each other. When
//! its window's connection goes without the window closing for good, the
//! feed parks ([`Feeds::parked`]) under the window's actor, window key,
//! client nonce and block, unwritten changes included, its events kept in a
//! bounded backlog; the same window's next connection adopts it
//! ([`SqliteRequest::Resume`]) and hears what it missed. Only parked feeds
//! are adoptable, so a database someone holds is never shared. A parked
//! feed closes without writing after [`PARK_GRACE`], or when newer parked
//! feeds push it out ([`MAX_PARKED`], those without unwritten changes
//! first).
//!
//! The window's own files reach an engine through the feed's staging
//! folder ([`stage`]): uploads ([`SqliteRequest::Upload`]) an import reads,
//! and exports to the window streamed back ([`SqliteReply::Chunk`]) before
//! their op's end. The folder goes with the feed.

use std::{
	collections::{HashMap, VecDeque, hash_map},
	path::PathBuf,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use bytes::Bytes;
use stencil_db::sqlite::{
	Db,
	conn::{Entry, Target},
	ops::{Engine as _, Event, Op, PageCaps, Reply as OpReply, Status, Ticket},
};

use self::stage::Staging;
use super::{Daemon, Note, Outbox, park, queue};
use crate::daemon::{
	identity::Actor,
	sqlite::{SqliteReply, SqliteRequest},
	wire::{self, Reply},
};

/// Most SQLite sessions one client may keep open.
const MAX_SQLITES: usize = 16;
/// Most ops one session's engine runs or holds; past it an op fails at once.
const MAX_QUEUED: usize = 256;
/// Most parked feeds per daemon: past it the oldest without unwritten
/// changes closes (else the oldest).
const MAX_PARKED: usize = 32;
/// How long a parked feed waits for its window.
pub(super) const PARK_GRACE: Duration = Duration::from_mins(10);
/// Most bytes of a feed's events kept for a resume.
const BACKLOG_BYTES: usize = 8 << 20;
/// The largest event sent: a larger one becomes its op's failure.
const EVENT_MAX: usize = wire::MAX_FRAME / 4;
/// How often a long op's statement log goes to its window at most.
const LOG_EVERY: Duration = Duration::from_millis(100);
/// Bytes of one logged statement sent at most (a longer one is cut).
const LOG_SQL_MAX: usize = 64 << 10;
/// Bytes of statements one [`SqliteReply::Log`] carries, roughly.
const LOG_BATCH: usize = 1 << 20;
/// Why an op whose event is past [`EVENT_MAX`] failed.
const TOO_LARGE: &str = "The result is too large to send from the host";
/// How long a database file's watch gathers changes before it reports (a
/// writer's burst answers once).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const WATCH_LATENCY: Duration = Duration::from_millis(250);
/// Why an op past [`MAX_QUEUED`] failed.
const QUEUE_FULL: &str = "Too many operations are waiting on the host";
/// Why a session past [`MAX_SQLITES`] was refused.
const TOO_MANY: &str = "Too many databases open";
/// Why an op without an engine was refused.
const NO_DATABASE: &str = "No database is open";

mod stage;

/// What a parked feed waits under: the acting hop's actor, the window key,
/// the client nonce and the block.
type ParkKey = (Actor, String, u128, u64);

/// An op's last event, held until the files it exported to the window
/// went.
struct Held {
	/// The window's ticket.
	ticket:    Ticket,
	/// The event.
	event:     Event,
	/// The transfers it waits for.
	transfers: Vec<u64>,
}

/// An op a feed's engine runs or holds.
struct Pending {
	/// The window's ticket.
	ticket:    Ticket,
	/// The engine's.
	local:     Ticket,
	/// The op, to fail it with when its result can't go.
	op:        Op,
	/// Its failure went in place of one of its events: the rest is dropped.
	answered:  bool,
	/// The transfers it exports to the window.
	transfers: Vec<u64>,
}

/// A SQLite session's engine and what it reported.
pub(super) struct Feed {
	/// Its key in [`Feeds`].
	id:        u64,
	/// The engine.
	db:        Db,
	/// The client and session holding it (stale while parked).
	owner:     (u64, u64),
	/// What it parks under.
	key:       ParkKey,
	/// The ops its engine runs or holds, in order.
	pending:   VecDeque<Pending>,
	/// The last ticket the window gave.
	received:  Ticket,
	/// The last event numbered.
	seq:       u64,
	/// The connection's status after the last op that reported it.
	status:    Status,
	/// How many of its log's entries went to its window.
	logged:    usize,
	/// When they last went.
	logged_at: Instant,
	/// The events sent while it is live, for a resume after a drop.
	backlog:   park::Backlog,
	/// Wakes the loop for it ([`Note::Sqlite`]).
	#[cfg_attr(
		not(any(target_os = "macos", target_os = "linux", windows)),
		expect(dead_code, reason = "only file watches wake through it")
	)]
	wake:      stencil_thread::Wake,
	/// The database file the last open named (`None`: in memory).
	path:      Option<PathBuf>,
	/// Its window asked to watch the file ([`SqliteRequest::Watch`]).
	watching:  bool,
	/// The watch saw the file change since the last [`SqliteReply::Changed`].
	changed:   Arc<AtomicBool>,
	/// The watch on [`Self::path`] while [`Self::watching`].
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	watch:     Option<stencil_os::watch::FileWatch>,
	/// Its window's uploads and the exports going back (removed with it).
	staging:   Staging,
	/// Ops' last events waiting for their exports to go, in order.
	held:      Vec<Held>,
}

impl Feed {
	/// Feed `id` of client `owner`'s session on engine `db`, parking under
	/// `key`.
	fn new(
		id: u64,
		owner: (u64, u64),
		key: ParkKey,
		db: Db,
		wake: stencil_thread::Wake,
		staging: Staging,
	) -> Self {
		Self {
			staging,
			held: Vec::new(),
			id,
			db,
			owner,
			key,
			pending: VecDeque::new(),
			received: 0,
			seq: 0,
			status: Status::default(),
			logged: 0,
			logged_at: Instant::now(),
			backlog: park::Backlog::new(BACKLOG_BYTES),
			wake,
			path: None,
			watching: false,
			changed: Arc::default(),
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			watch: None,
		}
	}

	/// Watches [`Self::path`] while [`Self::watching`], else nothing; a
	/// change wakes the loop to send [`SqliteReply::Changed`].
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	fn sync_watch(&mut self) {
		self.watch = None;
		let Some(path) = self.path.as_deref().filter(|_| self.watching) else {
			return;
		};
		let changed = Arc::clone(&self.changed);
		let wake = self.wake.clone();
		let sink = move |_events| {
			changed.store(true, Ordering::Relaxed);
			wake.wake();
		};
		match stencil_os::watch::files(WATCH_LATENCY, sink) {
			Ok(watch) => {
				watch.add(path);
				tracing::debug!(feed = self.id, path = %path.display(), "watching a SQLite database file");
				self.watch = Some(watch);
			},
			Err(error) => {
				tracing::warn!(feed = self.id, path = %path.display(), %error, "can't watch a SQLite database file");
			},
		}
	}

	/// No file watching on this platform.
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	#[expect(clippy::unused_self, reason = "the watching platforms' signature")]
	const fn sync_watch(&self) {}

	/// Swaps in engine `db` parking under `key`: the old one closes
	/// without writing, the numbering goes on.
	fn reopen(&mut self, db: Db, key: ParkKey) {
		self.db = db;
		self.key = key;
		self.pending.clear();
		self.held.clear();
		self.staging.abort_sends();
		self.status = Status::default();
		self.logged = 0;
		self.logged_at = Instant::now();
	}

	/// Hands the engine `op` under the window's `ticket`, its window files
	/// pointed at their staged files; past [`MAX_QUEUED`] (or naming an
	/// upload not staged) its failure instead, numbered and encoded.
	fn submit(&mut self, ticket: Ticket, mut op: Op) -> Option<(u64, String)> {
		self.received = self.received.max(ticket);
		if let Op::Open { target, .. } = &op {
			let path = match target {
				Target::File { path, .. } | Target::Create(path) => Some(path.clone()),
				Target::Memory => None,
			};
			if path != self.path {
				self.path = path;
				self.sync_watch();
			}
		}
		let staged = if self.pending.len() >= MAX_QUEUED {
			Err(String::from(QUEUE_FULL))
		} else {
			self.staging.resolve(&mut op)
		};
		let transfers = match staged {
			Ok(transfers) => transfers,
			Err(why) => {
				let reply = op.failed(why, self.status.clone());
				let json = event_json(self.seq + 1, ticket, Event::Done(Box::new(reply)))?;
				self.seq += 1;
				return Some((self.seq, json));
			},
		};
		let local = self.db.submit(op.clone());
		self
			.pending
			.push_back(Pending { ticket, local, op, answered: false, transfers });
		None
	}

	/// The events the engine queued, numbered and encoded (one past
	/// [`EVENT_MAX`] replaced by its op's failure), and whether an op
	/// finished.
	fn drain(&mut self) -> (Vec<(u64, String)>, bool) {
		let mut out = Vec::new();
		let mut finished = false;
		for (local, event) in self.db.drain() {
			let Some(at) = self.pending.iter().position(|p| p.local == local) else {
				continue;
			};
			let done = matches!(event, Event::Done(_));
			if let Event::Done(reply) = &event
				&& let Some(status) = status_of(reply)
			{
				self.status = status;
			}
			let ticket = self.pending[at].ticket;
			if done && !self.pending[at].transfers.is_empty() {
				// It goes once its files did.
				let transfers = std::mem::take(&mut self.pending[at].transfers);
				for &transfer in &transfers {
					self.staging.start(transfer);
				}
				if !self.pending[at].answered {
					self.held.push(Held { ticket, event, transfers });
				}
				finished = true;
				self.pending.remove(at);
				continue;
			}
			if !self.pending[at].answered
				&& let Some(json) = event_json(self.seq + 1, ticket, event)
			{
				let json = if json.len() <= EVENT_MAX {
					Some(json)
				} else {
					tracing::warn!(ticket, bytes = json.len(), "a SQLite result too large to send");
					self.pending[at].answered = true;
					let reply = self.pending[at]
						.op
						.failed(String::from(TOO_LARGE), self.status.clone());
					event_json(self.seq + 1, ticket, Event::Done(Box::new(reply)))
				};
				if let Some(json) = json {
					self.seq += 1;
					out.push((self.seq, json));
				}
			}
			if done {
				finished = true;
				self.pending.remove(at);
			}
		}
		(out, finished)
	}

	/// Keeps numbered event `(seq, json)` for a resume and sends it to the
	/// holding session on `tx`.
	fn emit(&mut self, tx: Option<&Outbox>, (seq, json): (u64, String)) {
		self.backlog.push(seq, Bytes::from(json.clone()));
		if let Some(tx) = tx {
			queue(tx, &Reply::Sqlite { id: self.owner.1, json });
		}
	}

	/// Sends the exported files' chunks the window's credit allows to the
	/// holding session on `tx` (none: its window is gone, and so are the
	/// files), then the held events whose files all went.
	fn stream(&mut self, tx: Option<&Outbox>) {
		match tx {
			Some(tx) => {
				for chunk in self.staging.chunks() {
					send_sqlite(tx, self.owner.1, &chunk);
				}
			},
			None => self.staging.abort_sends(),
		}
		for numbered in self.release() {
			self.emit(tx, numbered);
		}
	}

	/// The held events whose files all went, numbered and encoded.
	fn release(&mut self) -> Vec<(u64, String)> {
		let mut out = Vec::new();
		let released = self
			.held
			.extract_if(.., |h| !h.transfers.iter().any(|&t| self.staging.busy(t)));
		for held in released {
			if let Some(json) = event_json(self.seq + 1, held.ticket, held.event) {
				self.seq += 1;
				out.push((self.seq, json));
			}
		}
		out
	}

	/// The log entries its window lacks as [`SqliteReply::Log`] replies'
	/// JSON: once an op `finished`, else at most every [`LOG_EVERY`].
	fn logs(&mut self, finished: bool) -> Vec<String> {
		let now = Instant::now();
		if !finished && now.saturating_duration_since(self.logged_at) < LOG_EVERY {
			return Vec::new();
		}
		let entries = self.db.log().since(self.logged);
		if entries.is_empty() {
			return Vec::new();
		}
		self.logged += entries.len();
		self.logged_at = now;
		log_replies(entries)
	}
}

/// The status a reply reports, if any.
fn status_of(reply: &OpReply) -> Option<Status> {
	match reply {
		OpReply::Opened(Ok(opened)) => Some(opened.status.clone()),
		OpReply::Landed(landed) => Some(landed.status.clone()),
		OpReply::Paused(paused) => Some(paused.status.clone()),
		_ => None,
	}
}

/// Event `event` of the op under `ticket` as reply `seq`'s JSON.
fn event_json(seq: u64, ticket: Ticket, event: Event) -> Option<String> {
	serde_json::to_string(&SqliteReply::Event { seq, ticket, event })
		.inspect_err(|error| tracing::warn!(seq, ticket, %error, "cannot encode a SQLite event"))
		.ok()
}

/// `entries` as [`SqliteReply::Log`] replies' JSON of about [`LOG_BATCH`]
/// bytes each, statements past [`LOG_SQL_MAX`] cut.
fn log_replies(entries: Vec<Entry>) -> Vec<String> {
	let mut out = Vec::new();
	let mut batch = Vec::new();
	let mut bytes = 0;
	for mut entry in entries {
		cut(&mut entry.sql);
		if bytes + entry.sql.len() > LOG_BATCH && !batch.is_empty() {
			push_log(&mut out, std::mem::take(&mut batch));
			bytes = 0;
		}
		bytes += entry.sql.len();
		batch.push(entry);
	}
	if !batch.is_empty() {
		push_log(&mut out, batch);
	}
	out
}

/// Adds `batch` as a [`SqliteReply::Log`]'s JSON to `out`, unless it is
/// past [`EVENT_MAX`].
fn push_log(out: &mut Vec<String>, batch: Vec<Entry>) {
	match serde_json::to_string(&SqliteReply::Log(batch)) {
		Ok(json) if json.len() <= EVENT_MAX => out.push(json),
		Ok(json) => tracing::warn!(bytes = json.len(), "SQLite log entries too large to send"),
		Err(error) => tracing::warn!(%error, "cannot encode SQLite log entries"),
	}
}

/// Cuts `sql` to [`LOG_SQL_MAX`] bytes (at a character), marking the cut.
fn cut(sql: &mut String) {
	if sql.len() <= LOG_SQL_MAX {
		return;
	}
	sql.truncate(sql.floor_char_boundary(LOG_SQL_MAX));
	sql.push('…');
}

/// The daemon's SQLite feeds: live and parked.
pub(super) struct Feeds {
	/// Feeds someone holds, by id.
	live:   HashMap<u64, Feed>,
	/// Feeds whose window went, for its reconnect to adopt.
	parked: park::Parked<ParkKey, Feed>,
	/// The parked feeds' keys, by id.
	ids:    HashMap<u64, ParkKey>,
	/// The last id given out.
	last:   u64,
	/// Where feeds stage their windows' files (a folder per feed id).
	root:   PathBuf,
	/// How much a feed may stage.
	caps:   stage::Caps,
}

impl Default for Feeds {
	/// Staging in a folder of this process's own under the temporary
	/// folder; the `tern daemon` process stages in its cache instead
	/// ([`Feeds::stage_in_cache`]).
	fn default() -> Self {
		static DAEMONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
		let n = DAEMONS.fetch_add(1, Ordering::Relaxed);
		Self {
			live:   HashMap::new(),
			parked: park::Parked::new(PARK_GRACE, MAX_PARKED),
			ids:    HashMap::new(),
			last:   0,
			root:   std::env::temp_dir().join(format!("tern-sqlite-{}-{n}", std::process::id())),
			caps:   stage::Caps::default(),
		}
	}
}

impl Feeds {
	/// Stages in the user's cache (`Tern/sqlite`), emptied of what an
	/// earlier daemon left there.
	pub(super) fn stage_in_cache(&mut self) {
		if let Some(cache) = stencil_os::user::Env::current().cache_dir("Tern") {
			self.root = cache.join("sqlite");
			stage::sweep(&self.root);
		}
	}

	/// Parks `feed`, closing what that pushes out (without writing); its
	/// exports to the window are dropped, their ops' events kept.
	fn park(&mut self, mut feed: Feed) {
		feed.stream(None);
		let backlog = std::mem::replace(&mut feed.backlog, park::Backlog::new(0));
		self.ids.insert(feed.id, feed.key.clone());
		let key = feed.key.clone();
		if let Some(old) = self
			.parked
			.park_sparing(key, feed, backlog, |f| f.status.dirty)
		{
			tracing::info!(
				feed = old.id,
				dirty = old.status.dirty,
				"a parked SQLite engine pushed out"
			);
			self.ids.remove(&old.id);
		}
	}
}

/// Sends SQLite session `id` `reply`.
fn send_sqlite(tx: &Outbox, id: u64, reply: &SqliteReply) {
	match serde_json::to_string(reply) {
		Ok(json) => {
			queue(tx, &Reply::Sqlite { id, json });
		},
		Err(error) => tracing::warn!(id, %error, "cannot encode a SQLite reply"),
	}
}

impl Daemon {
	/// Hands client `from`'s SQLite session `id` a request (see the module
	/// docs); sessions past [`MAX_SQLITES`] are refused.
	pub(super) fn sqlite_request(&mut self, from: u64, id: u64, json: &str) {
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let tx = client.conn.tx.clone();
		let held = client.sessions.sqlites.get(&id).copied();
		let sessions = client.sessions.sqlites.len();
		let request = match serde_json::from_str::<SqliteRequest>(json) {
			Ok(request) => request,
			Err(error) => {
				tracing::warn!(from, id, %error, "dropping a SQLite request");
				let why = format!("The host can't read this request: {error}");
				send_sqlite(&tx, id, &SqliteReply::Failed(why));
				return;
			},
		};
		let starts = matches!(request, SqliteRequest::Open { .. } | SqliteRequest::Resume { .. });
		if starts && held.is_none() && sessions >= MAX_SQLITES {
			send_sqlite(&tx, id, &SqliteReply::Failed(String::from(TOO_MANY)));
			return;
		}
		match request {
			SqliteRequest::Open { ticket, op, caps, nonce, block } => {
				self.sqlite_open(from, id, (ticket, *op), caps, (nonce, block));
			},
			SqliteRequest::Resume { nonce, block, seen } => {
				self.sqlite_resume(from, id, (nonce, block), seen);
			},
			SqliteRequest::Close => self.sqlite_close(from, id),
			SqliteRequest::Op { ticket, op } => {
				let Some(feed) = held.and_then(|feed| self.sqlites.live.get_mut(&feed)) else {
					send_sqlite(&tx, id, &SqliteReply::Failed(String::from(NO_DATABASE)));
					return;
				};
				if let Some(numbered) = feed.submit(ticket, *op) {
					feed.emit(Some(&tx), numbered);
				}
			},
			SqliteRequest::Interrupt => {
				if let Some(feed) = held.and_then(|feed| self.sqlites.live.get(&feed)) {
					feed.db.interrupt();
				}
			},
			SqliteRequest::Cancel { ticket } => {
				if let Some(feed) = held.and_then(|feed| self.sqlites.live.get(&feed))
					&& let Some(pending) = feed.pending.iter().find(|p| p.ticket == ticket)
				{
					feed.db.cancel(pending.local);
				}
			},
			SqliteRequest::Stale { model, generation } => {
				if let Some(feed) = held.and_then(|feed| self.sqlites.live.get(&feed)) {
					feed.db.stale(model, generation);
				}
			},
			SqliteRequest::Watch { on } => {
				if let Some(feed) = held.and_then(|feed| self.sqlites.live.get_mut(&feed))
					&& feed.watching != on
				{
					feed.watching = on;
					feed.changed.store(false, Ordering::Relaxed);
					feed.sync_watch();
				}
			},
			SqliteRequest::Upload { upload, offset, data, done } => {
				let caps = self.sqlites.caps;
				let Some(feed) = held.and_then(|feed| self.sqlites.live.get_mut(&feed)) else {
					send_sqlite(&tx, id, &SqliteReply::Failed(String::from(NO_DATABASE)));
					return;
				};
				match feed.staging.upload(caps, upload, offset, &data, done) {
					Ok(offset) => send_sqlite(&tx, id, &SqliteReply::Uploaded { upload, offset }),
					Err(why) => {
						tracing::info!(from, id, upload, %why, "a SQLite upload failed");
						send_sqlite(&tx, id, &SqliteReply::Failed(why));
					},
				}
			},
			SqliteRequest::Credit { transfer, chunks } => {
				if let Some(feed) = held.and_then(|feed| self.sqlites.live.get_mut(&feed)) {
					feed.staging.credit(transfer, chunks);
					feed.stream(Some(&tx));
				}
			},
		}
	}

	/// Starts client `from`'s session `id`'s engine with `caps` (any it held
	/// closes without writing, its numbering going on) and runs `op` under
	/// `ticket`; it parks under the client's actor and window key, `nonce`
	/// and `block`.
	fn sqlite_open(
		&mut self,
		from: u64,
		id: u64,
		(ticket, op): (Ticket, Op),
		caps: PageCaps,
		(nonce, block): (u128, u64),
	) {
		let Some(client) = self.clients.get_mut(&from) else {
			return;
		};
		let key = (client.conn.identity.actor(), client.key.window.clone(), nonce, block);
		let feed_id = *client.sessions.sqlites.entry(id).or_insert_with(|| {
			self.sqlites.last += 1;
			self.sqlites.last
		});
		let tx = client.conn.tx.clone();
		let notes = Arc::clone(&self.notes);
		let wake = stencil_thread::Wake::new(move || {
			notes.send(Note::Sqlite { feed: feed_id });
		});
		let db = Db::spawn_with(wake.clone(), caps);
		tracing::info!(client = from, id, feed = feed_id, "SQLite engine started");
		let feed = match self.sqlites.live.entry(feed_id) {
			hash_map::Entry::Occupied(entry) => {
				let feed = entry.into_mut();
				feed.reopen(db, key);
				feed
			},
			hash_map::Entry::Vacant(entry) => {
				let staging = Staging::new(self.sqlites.root.join(feed_id.to_string()));
				entry.insert(Feed::new(feed_id, (from, id), key, db, wake, staging))
			},
		};
		if let Some(numbered) = feed.submit(ticket, op) {
			feed.emit(Some(&tx), numbered);
		}
	}

	/// Ends client `from`'s session `id`: its engine closes without writing.
	fn sqlite_close(&mut self, from: u64, id: u64) {
		let Some(feed) = self
			.clients
			.get_mut(&from)
			.and_then(|c| c.sessions.sqlites.remove(&id))
		else {
			return;
		};
		if self.sqlites.live.remove(&feed).is_some() {
			tracing::info!(client = from, id, feed, "SQLite engine closed");
		}
	}

	/// Client `from`'s session `id` adopts the feed parked under its actor,
	/// window key and `(nonce, block)`: the events after `seen`, then
	/// [`SqliteReply::Resumed`]; [`SqliteReply::Lost`] when none waits there
	/// or what the window missed is gone.
	fn sqlite_resume(&mut self, from: u64, id: u64, (nonce, block): (u128, u64), seen: u64) {
		self.sqlite_close(from, id);
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let tx = client.conn.tx.clone();
		let key = (client.conn.identity.actor(), client.key.window.clone(), nonce, block);
		let Some((mut feed, backlog)) = self.sqlites.parked.adopt(&key) else {
			let why = String::from("The host has no database waiting for this block");
			send_sqlite(&tx, id, &SqliteReply::Lost(why));
			return;
		};
		self.sqlites.ids.remove(&feed.id);
		let missed = seen < feed.seq
			&& backlog
				.after(seen)
				.next()
				.is_none_or(|(at, _)| *at != seen + 1);
		if missed {
			tracing::info!(
				client = from,
				id,
				feed = feed.id,
				seen,
				"a parked SQLite engine lost what its window missed"
			);
			let why = String::from(
				"The host dropped what the database reported while the connection was down",
			);
			send_sqlite(&tx, id, &SqliteReply::Lost(why));
			return;
		}
		tracing::info!(client = from, id, feed = feed.id, "SQLite engine adopted");
		for (_, bytes) in backlog.after(seen) {
			let json = String::from_utf8_lossy(bytes).into_owned();
			queue(&tx, &Reply::Sqlite { id, json });
		}
		send_sqlite(&tx, id, &SqliteReply::Resumed { ticket: feed.received });
		feed.backlog = backlog;
		feed.owner = (from, id);
		for json in feed.logs(true) {
			queue(&tx, &Reply::Sqlite { id, json });
		}
		let feed_id = feed.id;
		self.sqlites.live.insert(feed_id, feed);
		if let Some(client) = self.clients.get_mut(&from) {
			client.sessions.sqlites.insert(id, feed_id);
		}
		self.sqlite_events(feed_id);
	}

	/// Feed `feed`'s engine has news: its events, numbered, kept in its
	/// backlog and sent to its holder with the statement log.
	pub(super) fn sqlite_events(&mut self, feed: u64) {
		if let Some(live) = self.sqlites.live.get_mut(&feed) {
			let (drained, finished) = live.drain();
			let tx = self.clients.get(&live.owner.0).map(|c| c.conn.tx.clone());
			for numbered in drained {
				live.emit(tx.as_ref(), numbered);
			}
			live.stream(tx.as_ref());
			if let Some(tx) = &tx {
				for json in live.logs(finished) {
					queue(tx, &Reply::Sqlite { id: live.owner.1, json });
				}
				if live.changed.swap(false, Ordering::Relaxed) {
					send_sqlite(tx, live.owner.1, &SqliteReply::Changed);
				}
			}
			return;
		}
		let Some(key) = self.sqlites.ids.get(&feed).cloned() else {
			return;
		};
		if let Some((parked, backlog)) = self.sqlites.parked.get_mut(&key) {
			for (seq, json) in parked.drain().0 {
				backlog.push(seq, Bytes::from(json));
			}
			// Its exports have no window to go to.
			parked.staging.abort_sends();
			for (seq, json) in parked.release() {
				backlog.push(seq, Bytes::from(json));
			}
		}
	}

	/// Client `client` went: its feeds park for its reconnect, or close
	/// without writing when its window closed for good (`closed`).
	pub(super) fn sqlites_gone(&mut self, client: u64, closed: bool) {
		let held: Vec<u64> = self
			.sqlites
			.live
			.values()
			.filter(|f| f.owner.0 == client)
			.map(|f| f.id)
			.collect();
		for feed in held {
			let Some(live) = self.sqlites.live.remove(&feed) else {
				continue;
			};
			if closed {
				tracing::info!(client, feed, "SQLite engine closed with its window");
			} else {
				tracing::info!(client, feed, dirty = live.status.dirty, "SQLite engine parked");
				self.sqlites.park(live);
			}
		}
	}

	/// Closes, without writing, the feeds parked past [`PARK_GRACE`] at
	/// `now`.
	pub(super) fn sweep_sqlites(&mut self, now: Instant) {
		if self.sqlites.parked.is_empty() {
			return;
		}
		for feed in self.sqlites.parked.sweep(now) {
			tracing::info!(
				feed = feed.id,
				dirty = feed.status.dirty,
				"a parked SQLite engine expired"
			);
			self.sqlites.ids.remove(&feed.id);
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{
		path::Path,
		time::{Duration, Instant},
	};

	use bytes::Bytes;
	use stencil_db::sqlite::{
		Db, Value,
		conn::{OpenOptions, Source, Target},
		ident::Quotes,
		ops::{Engine as _, Event, Failed, Op, PageCaps, Points, Reply as OpReply, Ticket},
	};

	use super::{MAX_SQLITES, PARK_GRACE, TOO_MANY};
	use crate::daemon::{
		identity::{Hop, Identity, Method},
		server::{
			Daemon, Note, Store, Wakeup, channel,
			tests::{Frames, join},
		},
		sqlite::{SqliteReply, SqliteRequest},
		wire::{self, ClientKind, Reply, Request},
	};

	/// How long an op may take.
	const TIMEOUT: Duration = Duration::from_secs(30);

	/// A daemon and its note channel's loop side.
	fn daemon() -> (Wakeup, Daemon) {
		let (wakeup, notes) = channel().expect("channel");
		(wakeup, Daemon::new(Path::new("daemon.sock"), Store::new(None), notes))
	}

	/// Window `id` joined as `identity` with window key `w`; its frames
	/// arrive on the receiver.
	fn window(daemon: &mut Daemon, id: u64, identity: Option<Identity>) -> Frames {
		let rx = join(daemon, id);
		daemon.note(Note::Request(id, Request::Hello {
			version:  wire::VERSION,
			identity: None,
			kind:     ClientKind::Window,
			window:   String::from("w"),
			fresh:    false,
			every:    false,
			native:   false,
		}));
		if let Some(identity) = identity {
			daemon.clients.get_mut(&id).expect("joined").conn.identity = identity;
		}
		replies(&rx);
		rx
	}

	/// Someone at `from`.
	fn person(principal: &str, from: &str, user: &str) -> Identity {
		Identity { hops: vec![Hop::new(principal, Method::Tailscale, from, "box", user)] }
	}

	/// Sends client `from`'s SQLite session `id` `request`.
	fn send(daemon: &mut Daemon, from: u64, id: u64, request: &SqliteRequest) {
		let json = serde_json::to_string(request).expect("encodes");
		daemon.note(Note::Request(from, Request::Sqlite { id, json }));
	}

	/// The SQLite replies waiting on `rx`.
	fn replies(rx: &Frames) -> Vec<SqliteReply> {
		let mut out = Vec::new();
		while let Ok(frame) = rx.try_recv() {
			let bytes = frame.into_bytes();
			let mut stream = bytes.as_ref();
			let payload = wire::read_frame(&mut stream).expect("a frame");
			if let Ok(Reply::Sqlite { json, .. }) = Reply::decode(Bytes::from(payload)) {
				out.push(serde_json::from_str(&json).expect("a reply"));
			}
		}
		out
	}

	/// Pumps the daemon's notes until `done` holds of what `rx` heard
	/// (kept in `log`).
	fn until(
		wakeup: &Wakeup,
		daemon: &mut Daemon,
		rx: &Frames,
		log: &mut Vec<SqliteReply>,
		done: impl Fn(&[SqliteReply]) -> bool,
	) {
		let deadline = Instant::now() + TIMEOUT;
		loop {
			log.extend(replies(rx));
			if done(log) {
				return;
			}
			assert!(Instant::now() < deadline, "timed out; heard {log:?}");
			if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(50)) {
				daemon.note(note);
			}
		}
	}

	/// The reply the op under `ticket` finished with in `log`, and its
	/// event's number.
	fn done(log: &[SqliteReply], ticket: Ticket) -> Option<(&OpReply, u64)> {
		log.iter().find_map(|reply| match reply {
			SqliteReply::Event { seq, ticket: t, event: Event::Done(reply) } if *t == ticket => {
				Some((&**reply, *seq))
			},
			_ => None,
		})
	}

	/// Whether `log` says the session's engine is lost.
	fn lost(log: &[SqliteReply]) -> bool {
		log.iter()
			.any(|reply| matches!(reply, SqliteReply::Lost(_)))
	}

	/// A test's daemon and one window on it.
	struct Rig<'a> {
		/// The note channel.
		wakeup: &'a Wakeup,
		/// The daemon.
		daemon: &'a mut Daemon,
	}

	impl Rig<'_> {
		/// Runs `op` under `ticket` on client `from`'s session 1 (frames on
		/// `rx`): its reply and that event's number.
		fn run(&mut self, from: u64, rx: &Frames, ticket: Ticket, op: Op) -> (OpReply, u64) {
			send(self.daemon, from, 1, &SqliteRequest::Op { ticket, op: Box::new(op) });
			let mut log = Vec::new();
			until(self.wakeup, self.daemon, rx, &mut log, |log| done(log, ticket).is_some());
			done(&log, ticket)
				.map(|(reply, seq)| (reply.clone(), seq))
				.expect("answered")
		}

		/// Opens `target` with `caps` on client `from`'s session 1 (block 7,
		/// nonce `nonce`, ticket 1) and waits for it.
		fn open(&mut self, from: u64, rx: &Frames, target: Target, caps: PageCaps, nonce: u128) {
			send(self.daemon, from, 1, &SqliteRequest::Open {
				ticket: 1,
				op: Box::new(open_op(target)),
				caps,
				nonce,
				block: 7,
			});
			let mut log = Vec::new();
			until(self.wakeup, self.daemon, rx, &mut log, |log| done(log, 1).is_some());
			let (reply, _) = done(&log, 1).expect("answered");
			assert!(matches!(reply, OpReply::Opened(Ok(_))), "{reply:?}");
		}
	}

	/// Opening `target` with the default preferences.
	fn open_op(target: Target) -> Op {
		Op::Open { target, options: OpenOptions::default(), quotes: Quotes::Double, project: None }
	}

	/// Running the user's `sql` after `points`.
	fn exec(sql: &str, points: Points) -> Op {
		Op::Exec { sql: sql.to_owned(), source: Source::User, points, detail: String::new() }
	}

	/// Whether `reply` landed, and with unwritten changes.
	fn landed(reply: &OpReply) -> Option<bool> {
		match reply {
			OpReply::Landed(landed) if landed.result.is_ok() => Some(landed.status.dirty),
			_ => None,
		}
	}

	/// Opens the database at `path` on a connection of its own and runs
	/// `ops` there: each one's reply, the open's first.
	fn on_disk(path: &Path, read_only: bool, ops: Vec<Op>) -> Vec<OpReply> {
		let db = Db::spawn(stencil_thread::Wake::Noop);
		db.submit(open_op(Target::File { path: path.to_owned(), read_only }));
		for op in ops {
			db.submit(op);
		}
		db.settle();
		db.drain()
			.into_iter()
			.filter_map(|(_, event)| match event {
				Event::Done(reply) => Some(*reply),
				_ => None,
			})
			.collect()
	}

	/// The first value of `sql` on a connection of its own to `path`.
	fn value(path: &Path, sql: &str) -> Value {
		let replies = on_disk(path, true, vec![Op::Value { sql: sql.to_owned() }]);
		match replies.as_slice() {
			[OpReply::Opened(Ok(_)), OpReply::Value(Ok(value))] => value.clone(),
			other => panic!("{other:?}"),
		}
	}

	#[test]
	fn pages_end_early_at_the_byte_cap() {
		let (wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		let mut rig = Rig { wakeup: &wakeup, daemon: &mut daemon };
		let caps = PageCaps { bytes: Some(64 << 10), cell_bytes: None };
		rig.open(1, &rx, Target::Memory, caps, 5);
		let (made, _) = rig.run(
			1,
			&rx,
			2,
			exec(
				"CREATE TABLE t(x TEXT); WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM \
				 c WHERE i < 10000) INSERT INTO t SELECT printf('%0100d', i) FROM c",
				Points::None,
			),
		);
		assert!(landed(&made).is_some(), "{made:?}");
		let (mut start, mut pages, mut ticket) = (0_u64, 0, 3);
		loop {
			let (reply, _) = rig.run(1, &rx, ticket, Op::Page {
				model: 0,
				generation: 0,
				sql: String::from("SELECT x FROM t"),
				start,
				asked: 20_000,
				lead: 0,
				encoding: None,
				thumbs: false,
				ahead: None,
			});
			ticket += 1;
			let OpReply::Paged(Ok(page)) = reply else {
				panic!("{reply:?}");
			};
			assert!(!page.rows.is_empty(), "every page carries rows");
			pages += 1;
			start += u64::try_from(page.rows.len()).expect("fits");
			if page.end {
				break;
			}
			assert!(start < 10_000, "the last page ends the data");
		}
		assert_eq!(start, 10_000);
		assert!(pages > 2, "{pages} pages");
		send(&mut daemon, 1, 1, &SqliteRequest::Close);
		assert!(daemon.sqlites.live.is_empty());
	}

	#[test]
	fn an_interrupt_stops_the_running_statement() {
		let (wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		let mut rig = Rig { wakeup: &wakeup, daemon: &mut daemon };
		rig.open(1, &rx, Target::Memory, PageCaps::default(), 5);
		send(rig.daemon, 1, 1, &SqliteRequest::Op {
			ticket: 2,
			op:     Box::new(Op::Count {
				model:      0,
				generation: 0,
				sql:        String::from(
					"WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c) SELECT i FROM c",
				),
				count_sql:  None,
				whole:      None,
			}),
		});
		// An interrupt before the statement starts is lost: repeat until one
		// lands while it runs.
		let deadline = Instant::now() + TIMEOUT;
		let mut log = Vec::new();
		let stopped = loop {
			send(rig.daemon, 1, 1, &SqliteRequest::Interrupt);
			log.extend(replies(&rx));
			if let Some((reply, _)) = done(&log, 2) {
				break reply.clone();
			}
			assert!(Instant::now() < deadline, "the count never stopped");
			if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(10)) {
				rig.daemon.note(note);
			}
		};
		assert!(
			matches!(&stopped, OpReply::Counted(Err(Failed::Sql(why))) if why.contains("interrupted")),
			"{stopped:?}"
		);
		let (value, _) = rig.run(1, &rx, 3, Op::Value { sql: String::from("SELECT 1") });
		assert!(matches!(value, OpReply::Value(Ok(Value::Integer(1)))), "{value:?}");
	}

	#[test]
	fn a_parked_database_keeps_its_changes_for_its_window_only() {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let path = dir.path().join("parked.db");
		let (wakeup, mut daemon) = daemon();
		let alice = person("alice@github", "100.64.0.1", "alice");
		let first = window(&mut daemon, 1, Some(alice.clone()));
		let mut rig = Rig { wakeup: &wakeup, daemon: &mut daemon };
		rig.open(1, &first, Target::Create(path.clone()), PageCaps::default(), 5);
		let (made, seen) = rig.run(1, &first, 2, exec("CREATE TABLE t(x INTEGER)", Points::None));
		assert!(landed(&made).is_some(), "{made:?}");
		let (written, _) = rig.run(1, &first, 3, Op::Write);
		assert_eq!(landed(&written), Some(false), "{written:?}");
		let (edited, _) = rig.run(1, &first, 4, exec("INSERT INTO t VALUES (1)", Points::Undo));
		assert_eq!(landed(&edited), Some(true), "{edited:?}");
		assert_eq!(value(&path, "SELECT count(*) FROM t"), Value::Integer(0), "not written yet");

		// A live database is never adopted, not even under its own key.
		let twin = window(rig.daemon, 2, Some(alice.clone()));
		send(rig.daemon, 2, 1, &SqliteRequest::Resume { nonce: 5, block: 7, seen });
		assert!(lost(&replies(&twin)));
		assert_eq!(rig.daemon.sqlites.live.len(), 1);

		// Its window goes: it parks with its changes.
		rig.daemon.note(Note::Gone(1));
		assert_eq!((rig.daemon.sqlites.live.len(), rig.daemon.sqlites.parked.len()), (0, 1));

		// Another principal, another user or another nonce gets nothing.
		for (id, who, nonce) in [
			(3, person("eve@github", "100.64.0.1", "alice"), 5),
			(4, person("alice@github", "100.64.0.1", "root"), 5),
			(5, alice, 6),
		] {
			let rx = window(rig.daemon, id, Some(who));
			send(rig.daemon, id, 1, &SqliteRequest::Resume { nonce, block: 7, seen });
			assert!(lost(&replies(&rx)), "client {id}");
		}
		assert_eq!(rig.daemon.sqlites.parked.len(), 1);

		// The same actor from another address adopts it: what it missed,
		// then the last ticket it received.
		let back = window(rig.daemon, 6, Some(person("alice@github", "192.0.2.9", "alice")));
		send(rig.daemon, 6, 1, &SqliteRequest::Resume { nonce: 5, block: 7, seen });
		let log = replies(&back);
		let resumed = log
			.iter()
			.position(|r| matches!(r, SqliteReply::Resumed { ticket: 4 }))
			.unwrap_or_else(|| panic!("resumed after ticket 4: {log:?}"));
		let replayed = &log[..resumed];
		assert!(done(replayed, 3).is_some() && done(replayed, 4).is_some(), "{replayed:?}");
		assert!(
			replayed
				.iter()
				.all(|r| !matches!(r, SqliteReply::Event { seq, .. } if *seq <= seen)),
			"only what it missed: {replayed:?}"
		);
		assert!(rig.daemon.sqlites.parked.is_empty());
		let (refreshed, _) = rig.run(6, &back, 5, Op::Refresh { schema: false });
		assert_eq!(landed(&refreshed), Some(true), "{refreshed:?}");
		let (written, _) = rig.run(6, &back, 6, Op::Write);
		assert_eq!(landed(&written), Some(false), "{written:?}");
		assert_eq!(value(&path, "SELECT count(*) FROM t"), Value::Integer(1), "written");

		// Edited again and parked past its grace: it closes without writing.
		let (edited, _) = rig.run(6, &back, 7, exec("INSERT INTO t VALUES (2)", Points::Undo));
		assert_eq!(landed(&edited), Some(true), "{edited:?}");
		rig.daemon.note(Note::Gone(6));
		assert_eq!(rig.daemon.sqlites.parked.len(), 1);
		rig.daemon.sweep_sqlites(Instant::now() + PARK_GRACE);
		assert!(rig.daemon.sqlites.parked.is_empty());
		// Its connection lets go of the file once its thread winds down:
		// another one writes then, and the edit is gone.
		let deadline = Instant::now() + TIMEOUT;
		loop {
			let replies =
				on_disk(&path, false, vec![exec("INSERT INTO t VALUES (3)", Points::None), Op::Write]);
			if let [OpReply::Opened(Ok(_)), ran @ ..] = replies.as_slice()
				&& ran.iter().all(|reply| landed(reply).is_some())
			{
				break;
			}
			assert!(Instant::now() < deadline, "the file stayed locked: {replies:?}");
			std::thread::sleep(Duration::from_millis(20));
		}
		assert_eq!(value(&path, "SELECT count(*) FROM t WHERE x = 2"), Value::Integer(0));
		assert_eq!(value(&path, "SELECT count(*) FROM t"), Value::Integer(2));
	}

	/// A watched database file another connection writes answers
	/// `Changed`; nothing comes once the watch is off.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn a_watched_file_answers_changed_when_touched() {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let path = dir.path().join("watched.db");
		let (wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		let mut rig = Rig { wakeup: &wakeup, daemon: &mut daemon };
		rig.open(1, &rx, Target::Create(path.clone()), PageCaps::default(), 5);
		send(rig.daemon, 1, 1, &SqliteRequest::Watch { on: true });
		let deadline = Instant::now() + TIMEOUT;
		let mut n = 0;
		'touched: loop {
			assert!(Instant::now() < deadline, "no Changed after touching the file");
			// The OS watch may start a moment late: touch until it reports.
			n += 1;
			let replies_on_disk = on_disk(&path, false, vec![
				exec(&format!("CREATE TABLE t{n}(x)"), Points::None),
				Op::Write,
			]);
			assert!(matches!(replies_on_disk.first(), Some(OpReply::Opened(Ok(_)))));
			let wait = Instant::now() + Duration::from_secs(2);
			while Instant::now() < wait {
				if replies(&rx)
					.iter()
					.any(|r| matches!(r, SqliteReply::Changed))
				{
					break 'touched;
				}
				if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(50)) {
					rig.daemon.note(note);
				}
			}
		}
		send(rig.daemon, 1, 1, &SqliteRequest::Watch { on: false });
		on_disk(&path, false, vec![exec("CREATE TABLE after(x)", Points::None), Op::Write]);
		let quiet = Instant::now() + Duration::from_millis(800);
		while Instant::now() < quiet {
			if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(50)) {
				rig.daemon.note(note);
			}
		}
		assert!(
			!replies(&rx)
				.iter()
				.any(|r| matches!(r, SqliteReply::Changed)),
			"a stopped watch is quiet"
		);
	}

	#[test]
	fn opens_past_the_cap_are_refused() {
		let (_wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		let open = |block| SqliteRequest::Open {
			ticket: 1,
			op: Box::new(open_op(Target::Memory)),
			caps: PageCaps::default(),
			nonce: 5,
			block,
		};
		for id in 0..=u64::try_from(MAX_SQLITES).expect("fits") {
			send(&mut daemon, 1, id, &open(id));
		}
		let refused: Vec<_> = replies(&rx)
			.into_iter()
			.filter_map(|r| match r {
				SqliteReply::Failed(why) => Some(why),
				_ => None,
			})
			.collect();
		assert_eq!(refused, [TOO_MANY], "only the 17th session is refused");
		assert_eq!(daemon.clients[&1].sessions.sqlites.len(), MAX_SQLITES);
		// One closes: another opens.
		send(&mut daemon, 1, 0, &SqliteRequest::Close);
		send(&mut daemon, 1, 99, &open(99));
		assert!(
			!replies(&rx)
				.iter()
				.any(|r| matches!(r, SqliteReply::Failed(_)))
		);
		assert_eq!(daemon.sqlites.live.len(), MAX_SQLITES);
	}

	/// Uploads `bytes` as upload `upload` of client 1's session 1 in
	/// [`crate::daemon::sqlite::TRANSFER_CHUNK`]s: what the daemon answered.
	fn upload(daemon: &mut Daemon, rx: &Frames, upload: u64, bytes: &[u8]) -> Vec<SqliteReply> {
		use stencil_encoding::base64::{Engine as _, STANDARD};
		let chunks: Vec<&[u8]> = bytes
			.chunks(crate::daemon::sqlite::TRANSFER_CHUNK)
			.collect();
		let mut offset = 0;
		for (i, chunk) in chunks.iter().enumerate() {
			send(daemon, 1, 1, &SqliteRequest::Upload {
				upload,
				offset,
				data: STANDARD.encode(chunk),
				done: i + 1 == chunks.len(),
			});
			offset += u64::try_from(chunk.len()).expect("fits");
		}
		replies(rx)
	}

	#[test]
	fn a_window_file_goes_up_imports_and_comes_back_exported() {
		use stencil_db::{
			csv::CsvOptions,
			sqlite::{
				export::DataFormat,
				import::{ImportOptions, ImportOutcome, Imported, Source as CsvSource},
				ops::{Dest, Given},
			},
		};
		use stencil_encoding::base64::{Engine as _, STANDARD};

		let (wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		let mut rig = Rig { wakeup: &wakeup, daemon: &mut daemon };
		rig.open(1, &rx, Target::Memory, PageCaps::default(), 5);
		use std::fmt::Write as _;
		let mut csv = String::from("a,b\n");
		let mut rows = 0_u64;
		while csv.len() < 3 << 20 {
			rows += 1;
			writeln!(csv, "r{rows:07},v{rows:07}").expect("writing to a String");
		}
		let acks = upload(rig.daemon, &rx, 1, csv.as_bytes());
		let staged: Vec<u64> = acks
			.iter()
			.filter_map(|r| match r {
				SqliteReply::Uploaded { upload: 1, offset } => Some(*offset),
				_ => None,
			})
			.collect();
		assert_eq!(staged.len(), 4, "a chunk each: {acks:?}");
		assert_eq!(staged.last(), Some(&u64::try_from(csv.len()).expect("fits")));
		let feed = rig.daemon.clients[&1].sessions.sqlites[&1];
		let dir = rig.daemon.sqlites.live[&feed].staging.dir().to_owned();
		assert!(dir.is_dir(), "staged in {}", dir.display());

		let opts = ImportOptions { header: true, ..ImportOptions::default() };
		let (imported, _) = rig.run(1, &rx, 2, Op::CsvImport {
			source: CsvSource::Staged(1),
			table: String::from("t"),
			opts,
		});
		assert!(
			matches!(&imported, OpReply::Imported(Ok(ImportOutcome::Csv(Imported { rows: r, .. }))) if *r == rows),
			"{imported:?}"
		);

		let format = DataFormat::Csv(CsvOptions {
			header: true,
			newline: String::from("\n"),
			..CsvOptions::default()
		});
		send(rig.daemon, 1, 1, &SqliteRequest::Op {
			ticket: 3,
			op:     Box::new(Op::Export {
				given: Given::Sql(String::from("SELECT a, b FROM t")),
				format,
				dest: Dest::Window(9),
			}),
		});
		// Credit goes back for every chunk, as a window's would.
		let mut log = Vec::new();
		let deadline = Instant::now() + TIMEOUT;
		while done(&log, 3).is_none() {
			let heard = replies(&rx);
			for reply in &heard {
				if matches!(reply, SqliteReply::Chunk { transfer: 9, .. }) {
					send(rig.daemon, 1, 1, &SqliteRequest::Credit { transfer: 9, chunks: 1 });
				}
			}
			log.extend(heard);
			assert!(Instant::now() < deadline, "timed out; heard {log:?}");
			if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(50)) {
				rig.daemon.note(note);
			}
		}
		let (exported, _) = done(&log, 3).expect("answered");
		assert!(matches!(exported, OpReply::Exported(r) if r[..] == [Ok(rows)]), "{exported:?}");
		let at = log
			.iter()
			.position(|r| matches!(r, SqliteReply::Event { ticket: 3, event: Event::Done(_), .. }))
			.expect("done");
		let mut back = Vec::new();
		let mut last = false;
		for reply in &log[..at] {
			if let SqliteReply::Chunk { transfer: 9, offset, data, done } = reply {
				assert!(!last, "nothing after the last chunk");
				assert_eq!(*offset, u64::try_from(back.len()).expect("fits"));
				back.extend(STANDARD.decode(data).expect("base64"));
				last = *done;
			}
		}
		assert!(last, "every chunk came before the op's end");
		assert!(back == csv.as_bytes(), "the export is the upload's bytes");
		assert_eq!(
			std::fs::read_dir(&dir).expect("staging").count(),
			1,
			"only the upload stays while the session lives"
		);

		send(rig.daemon, 1, 1, &SqliteRequest::Close);
		assert!(!dir.exists(), "staging goes with the session");
	}

	#[test]
	fn an_upload_past_the_cap_fails() {
		let (wakeup, mut daemon) = daemon();
		daemon.sqlites.caps = super::stage::Caps { upload: 1000, session: 1 << 20 };
		let rx = window(&mut daemon, 1, None);
		let mut rig = Rig { wakeup: &wakeup, daemon: &mut daemon };
		rig.open(1, &rx, Target::Memory, PageCaps::default(), 5);
		let heard = upload(rig.daemon, &rx, 1, &[b'x'; 2000]);
		assert!(
			matches!(heard.as_slice(), [SqliteReply::Failed(why)] if why.contains("too large")),
			"{heard:?}"
		);
		let feed = rig.daemon.clients[&1].sessions.sqlites[&1];
		let dir = rig.daemon.sqlites.live[&feed].staging.dir().to_owned();
		assert!(!dir.join("upload-1").exists(), "the partial upload is gone");
		// An import of it fails at once.
		let (imported, _) = rig.run(1, &rx, 2, Op::SqlImport {
			source: stencil_db::sqlite::import::Source::Staged(1),
			mode:   stencil_db::sqlite::run::Batch::Clean,
		});
		assert!(matches!(imported, OpReply::Imported(Err(Some(_)))), "{imported:?}");
	}
}
