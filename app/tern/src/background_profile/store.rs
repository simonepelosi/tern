//! `perf.db`: the background profiler's aggregates, SQLite in the logs
//! folder.
//!
//! Windows and their threads are kept one row each; spans and stack samples
//! add up per UTC day, build and thread, and stacks are interned as function
//! ids so the database stays small. Data older than [`RETENTION_DAYS`] is
//! pruned at most once a day. `digest` holds one row: when the last digest
//! went out, the newest window it covered, and the id of one still to be
//! delivered ([`Store::claim_digest`]).
//!
//! Some queries to dig in directly (`sqlite3 perf.db`):
//!
//! ```sql
//! -- Main-thread spans by self time over the last week.
//! SELECT target || '::' || name AS span, sum(count) AS calls,
//!        sum(self_us) / 1000.0 AS self_ms, sum(total_us) / 1000.0 AS total_ms
//! FROM spans WHERE thread = 'main' AND day >= date('now', '-6 days')
//! GROUP BY target, name ORDER BY self_ms DESC LIMIT 20;
//!
//! -- Where each thread spent its time, per build.
//! SELECT w.build, t.thread, count(*) AS windows, sum(t.samples) AS ran_ms, sum(t.busy) AS busy_ms
//! FROM threads t JOIN windows w ON w.id = t.window
//! GROUP BY w.build, t.thread ORDER BY busy_ms DESC;
//!
//! -- The hottest main-thread stacks per day (decode `stacks.frames`: u32
//! -- little-endian `functions.id`s, outermost first; `hex()` shows them).
//! SELECT s.day, s.samples, hex(k.frames) AS frames
//! FROM samples s JOIN stacks k ON k.id = s.stack
//! WHERE s.thread = 'main' ORDER BY s.samples DESC LIMIT 20;
//! ```

use std::{
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use stencil_hash::{HashMap, HashSet};
use stencil_trace::summary::Summary;

/// The schema version (`PRAGMA user_version`). A version a build does not
/// know empties the store, older builds' included: a table they can ignore
/// joins [`SCHEMA`] without a new one.
const VERSION: i64 = 1;
/// Days of data kept.
pub const RETENTION_DAYS: i64 = 30;
/// Milliseconds in a day.
pub const DAY_MS: i64 = 86_400_000;
/// Days of data a digest reports.
pub const DIGEST_DAYS: i64 = 2;
/// Milliseconds between two digests.
const DIGEST_EVERY: u64 = 12 * 60 * 60 * 1000;
/// Milliseconds between two tries of one digest.
const DIGEST_RETRY: u64 = 15 * 60 * 1000;

/// The schema.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS windows(id INTEGER PRIMARY KEY, at INTEGER NOT NULL, build TEXT NOT \
                      NULL, wall_ms REAL NOT NULL, frames TEXT);
CREATE INDEX IF NOT EXISTS windows_at ON windows(at);
CREATE TABLE IF NOT EXISTS threads(window INTEGER NOT NULL, thread TEXT NOT NULL, samples INTEGER \
                      NOT NULL, busy INTEGER NOT NULL, PRIMARY KEY(window, thread));
CREATE TABLE IF NOT EXISTS functions(id INTEGER PRIMARY KEY, name TEXT NOT NULL, module TEXT NOT \
                      NULL, UNIQUE(name, module));
CREATE TABLE IF NOT EXISTS stacks(id INTEGER PRIMARY KEY, frames BLOB NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS samples(day TEXT NOT NULL, build TEXT NOT NULL, thread TEXT NOT NULL, \
                      stack INTEGER NOT NULL, samples INTEGER NOT NULL, PRIMARY KEY(day, build, \
                      thread, stack)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS spans(day TEXT NOT NULL, build TEXT NOT NULL, thread TEXT NOT NULL, \
                      target TEXT NOT NULL, name TEXT NOT NULL, count INTEGER NOT NULL, total_us \
                      INTEGER NOT NULL, self_us INTEGER NOT NULL, PRIMARY KEY(day, build, thread, \
                      target, name)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS digest(one INTEGER PRIMARY KEY CHECK(one = 1), at INTEGER NOT NULL, \
                      window INTEGER NOT NULL, pending TEXT, tried INTEGER NOT NULL);
";

/// Where `perf.db` lives: the logs folder.
pub fn path() -> Option<PathBuf> {
	stencil_trace::log_dir().map(|dir| dir.join("perf.db"))
}

/// Milliseconds since the Unix epoch.
pub fn epoch_ms(at: SystemTime) -> i64 {
	at.duration_since(UNIX_EPOCH)
		.ok()
		.and_then(|d| i64::try_from(d.as_millis()).ok())
		.unwrap_or(0)
}

/// The UTC day (`YYYY-MM-DD`) of epoch milliseconds.
pub fn day(ms: i64) -> String {
	// Howard Hinnant's civil_from_days.
	let z = ms.div_euclid(DAY_MS) + 719_468;
	let era = z.div_euclid(146_097);
	let doe = z - era * 146_097;
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let d = doy - (153 * mp + 2) / 5 + 1;
	let m = if mp < 10 { mp + 3 } else { mp - 9 };
	let y = yoe + era * 400 + i64::from(m <= 2);
	format!("{y:04}-{m:02}-{d:02}")
}

/// A count as SQLite stores it, saturating.
fn int(value: u64) -> i64 {
	i64::try_from(value).unwrap_or(i64::MAX)
}

/// Microseconds of a duration, saturating.
fn micros(d: Duration) -> i64 {
	i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// The function ids of a stack blob (u32 LE, outermost first).
pub fn decode(blob: &[u8]) -> impl Iterator<Item = u32> + '_ {
	blob
		.as_chunks::<4>()
		.0
		.iter()
		.map(|&id| u32::from_le_bytes(id))
}

/// Opens the database with the settings every connection uses.
pub fn connect(path: &Path) -> rusqlite::Result<Connection> {
	let conn = Connection::open(path)?;
	conn.busy_timeout(Duration::from_secs(5))?;
	conn.pragma_update(None, "journal_mode", "WAL")?;
	Ok(conn)
}

/// The digest to send now.
enum Due {
	/// The pending one again.
	Retry(String),
	/// A new one, up to this window.
	New(i64),
}

/// What [`Store::claim_digest`] would claim at `now` (epoch ms). Times count
/// by their distance: a clock set back leaves one in the future, which must
/// not hold digests up until then.
fn due(conn: &Connection, now: i64) -> rusqlite::Result<Option<Due>> {
	let last: Option<(i64, i64, Option<String>, i64)> = conn
		.query_row("SELECT at, window, pending, tried FROM digest", [], |r| {
			Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
		})
		.optional()?;
	let covered = match last {
		Some((at, _, pending, tried)) if now.abs_diff(at) < DIGEST_EVERY => {
			return Ok(pending
				.filter(|_| now.abs_diff(tried) >= DIGEST_RETRY)
				.map(Due::Retry));
		},
		Some((_, window, ..)) => window,
		None => 0,
	};
	let newest: Option<i64> = conn.query_row(
		"SELECT max(id) FROM windows WHERE id > ?1 AND at >= ?2",
		params![covered, now - DIGEST_DAYS * DAY_MS],
		|r| r.get(0),
	)?;
	Ok(newest.map(Due::New))
}

/// The open store the scheduler writes windows to.
pub struct Store {
	/// The connection.
	conn:   Connection,
	/// The epoch day last pruned in this process.
	pruned: Option<i64>,
}

impl Store {
	/// Opens (creating or migrating) the store at `path`.
	pub fn open(path: &Path) -> rusqlite::Result<Self> {
		let conn = connect(path)?;
		let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
		if version != VERSION {
			if version != 0 {
				// An unknown layout: start over rather than misread it.
				conn.execute_batch(
					"DROP TABLE IF EXISTS windows; DROP TABLE IF EXISTS threads; DROP TABLE IF EXISTS \
					 functions;
					 DROP TABLE IF EXISTS stacks; DROP TABLE IF EXISTS samples; DROP TABLE IF EXISTS spans;
					 DROP TABLE IF EXISTS digest;",
				)?;
			}
			conn.pragma_update(None, "user_version", VERSION)?;
		}
		conn.execute_batch(SCHEMA)?;
		Ok(Self { conn, pruned: None })
	}

	/// The connection (reports and tests read through it).
	pub const fn conn(&self) -> &Connection {
		&self.conn
	}

	/// Whether a digest is due at `now` (epoch ms): 12 hours after the last
	/// with a new window since, or a quarter hour after a try that failed.
	pub fn digest_due(&self, now: i64) -> rusqlite::Result<bool> {
		due(&self.conn, now).map(|due| due.is_some())
	}

	/// Claims the digest due at `now` for this caller alone, among every
	/// store open on the file: the id to send it under, `fresh` unless a
	/// pending one is tried again. It stays pending until
	/// [`Self::end_digest`], at most until the next is due.
	pub fn claim_digest(&mut self, fresh: &str, now: i64) -> rusqlite::Result<Option<String>> {
		let tx = self
			.conn
			.transaction_with_behavior(TransactionBehavior::Immediate)?;
		let id = match due(&tx, now)? {
			None => return Ok(None),
			Some(Due::Retry(id)) => {
				tx.execute("UPDATE digest SET tried = ?1", params![now])?;
				id
			},
			Some(Due::New(window)) => {
				tx.execute(
					"INSERT OR REPLACE INTO digest(one, at, window, pending, tried) VALUES (1, ?1, ?2, \
					 ?3, ?1)",
					params![now, window, fresh],
				)?;
				fresh.to_owned()
			},
		};
		tx.commit()?;
		Ok(Some(id))
	}

	/// Ends digest `id` at `now`, delivered or given up: the next is due 12
	/// hours later.
	pub fn end_digest(&self, id: &str, now: i64) -> rusqlite::Result<()> {
		self
			.conn
			.execute("UPDATE digest SET at = ?1, pending = NULL WHERE pending = ?2", params![now, id])
			.map(drop)
	}

	/// Stores one window recorded at `at` (epoch ms) by `build`, in one
	/// transaction, then prunes old data when it did not today.
	pub fn record(
		&mut self,
		at: i64,
		build: &str,
		summary: &Summary,
		frames: Option<&serde_json::Value>,
	) -> rusqlite::Result<()> {
		let day = day(at);
		let tx = self.conn.transaction()?;
		tx.execute(
			"INSERT INTO windows(at, build, wall_ms, frames) VALUES (?1, ?2, ?3, ?4)",
			params![at, build, summary.wall.as_secs_f64() * 1000.0, frames.map(ToString::to_string)],
		)?;
		let window = tx.last_insert_rowid();
		// A window holds thousands of stacks: each statement is prepared
		// once.
		let mut add_thread = tx.prepare_cached(
			"INSERT INTO threads(window, thread, samples, busy) VALUES (?1, ?2, ?3, ?4)
			 ON CONFLICT(window, thread) DO UPDATE SET samples = samples + excluded.samples, busy = busy + \
			 excluded.busy",
		)?;
		let mut add_span = tx.prepare_cached(
			"INSERT INTO spans(day, build, thread, target, name, count, total_us, self_us) VALUES \
			 (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
			 ON CONFLICT(day, build, thread, target, name) DO UPDATE SET count = count + excluded.count,
			 total_us = total_us + excluded.total_us, self_us = self_us + excluded.self_us",
		)?;
		let mut add_function =
			tx.prepare_cached("INSERT OR IGNORE INTO functions(name, module) VALUES (?1, ?2)")?;
		let mut function_id =
			tx.prepare_cached("SELECT id FROM functions WHERE name = ?1 AND module = ?2")?;
		let mut add_stack = tx.prepare_cached("INSERT OR IGNORE INTO stacks(frames) VALUES (?1)")?;
		let mut stack_id = tx.prepare_cached("SELECT id FROM stacks WHERE frames = ?1")?;
		let mut add_samples = tx.prepare_cached(
			"INSERT INTO samples(day, build, thread, stack, samples) VALUES (?1, ?2, ?3, ?4, ?5)
			 ON CONFLICT(day, build, thread, stack) DO UPDATE SET samples = samples + excluded.samples",
		)?;
		let mut functions: HashMap<u32, u32> = HashMap::default();
		for thread in &summary.threads {
			add_thread.execute(params![window, thread.name, int(thread.samples), int(thread.busy)])?;
			for span in &thread.spans {
				add_span.execute(params![
					day,
					build,
					thread.name,
					span.target,
					span.name,
					int(span.count),
					micros(span.total),
					micros(span.own)
				])?;
			}
			for stack in &thread.stacks {
				let mut blob = Vec::with_capacity(stack.frames.len() * 4);
				for &frame in &stack.frames {
					let id = if let Some(&id) = functions.get(&frame) {
						id
					} else {
						let Some(f) = summary.frames.get(frame as usize) else {
							continue;
						};
						add_function.execute(params![&*f.function, &*f.module])?;
						let id: u32 =
							function_id.query_row(params![&*f.function, &*f.module], |r| r.get(0))?;
						functions.insert(frame, id);
						id
					};
					blob.extend_from_slice(&id.to_le_bytes());
				}
				add_stack.execute(params![blob])?;
				let row: i64 = stack_id.query_row(params![blob], |r| r.get(0))?;
				add_samples.execute(params![day, build, thread.name, row, int(stack.samples)])?;
			}
		}
		drop((add_thread, add_span, add_function, function_id, add_stack, stack_id, add_samples));
		tx.commit()?;
		let today = at.div_euclid(DAY_MS);
		if self.pruned != Some(today) {
			self.prune(at)?;
			self.pruned = Some(today);
		}
		Ok(())
	}

	/// Deletes what is older than [`RETENTION_DAYS`] before `now` (epoch
	/// ms), then the stacks and functions nothing refers to any more.
	fn prune(&mut self, now: i64) -> rusqlite::Result<()> {
		let cutoff = now - RETENTION_DAYS * DAY_MS;
		let cutoff_day = day(cutoff);
		let tx = self.conn.transaction()?;
		tx.execute("DELETE FROM windows WHERE at < ?1", params![cutoff])?;
		tx.execute("DELETE FROM threads WHERE window NOT IN (SELECT id FROM windows)", [])?;
		tx.execute("DELETE FROM samples WHERE day < ?1", params![cutoff_day])?;
		tx.execute("DELETE FROM spans WHERE day < ?1", params![cutoff_day])?;
		tx.execute("DELETE FROM stacks WHERE id NOT IN (SELECT DISTINCT stack FROM samples)", [])?;
		let mut used: HashSet<u32> = HashSet::default();
		{
			let mut stmt = tx.prepare("SELECT frames FROM stacks")?;
			let mut rows = stmt.query([])?;
			while let Some(row) = rows.next()? {
				let blob: Vec<u8> = row.get(0)?;
				used.extend(decode(&blob));
			}
		}
		let all: Vec<u32> = tx
			.prepare("SELECT id FROM functions")?
			.query_map([], |r| r.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		{
			let mut delete = tx.prepare("DELETE FROM functions WHERE id = ?1")?;
			for id in all.into_iter().filter(|id| !used.contains(id)) {
				delete.execute(params![id])?;
			}
		}
		tx.commit()
	}
}

/// Whether the store has any window (the report's empty state).
pub fn has_windows(conn: &Connection) -> rusqlite::Result<bool> {
	conn
		.query_row("SELECT 1 FROM windows LIMIT 1", [], |_| Ok(()))
		.optional()
		.map(|row| row.is_some())
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use stencil_trace::summary::{Frame, Span, Stack, Summary, Thread};

	use super::*;

	/// A one-thread summary: `stack` sampled `samples` times, one span.
	fn summary(names: &[&str], stack: Vec<u32>, samples: u64) -> Summary {
		Summary {
			wall:    Duration::from_secs(10),
			frames:  names
				.iter()
				.map(|n| Frame { function: (*n).into(), module: "tern".into() })
				.collect(),
			threads: vec![Thread {
				name: "main".to_owned(),
				samples,
				busy: samples,
				spans: vec![Span {
					target: "stencil_ui::frame",
					name:   "style",
					count:  3,
					total:  Duration::from_millis(6),
					own:    Duration::from_millis(4),
				}],
				stacks: vec![Stack { frames: stack, samples }],
			}],
		}
	}

	fn count(conn: &Connection, sql: &str) -> i64 {
		conn.query_row(sql, [], |r| r.get(0)).unwrap()
	}

	#[test]
	fn windows_of_one_day_merge_and_old_ones_are_pruned() {
		let mut store = Store::open(Path::new(":memory:")).unwrap();
		let now = 1_765_800_000_000; // 2025-12-15
		let old = now - 40 * DAY_MS;
		store
			.record(old, "b", &summary(&["old_main", "old_leaf"], vec![0, 1], 7), None)
			.unwrap();
		store
			.record(now, "b", &summary(&["main", "leaf"], vec![0, 1], 5), None)
			.unwrap();
		store
			.record(now + 1000, "b", &summary(&["main", "leaf"], vec![0, 1], 2), None)
			.unwrap();
		let conn = store.conn();
		let today = day(now);
		let samples: i64 = conn
			.query_row("SELECT samples FROM samples WHERE day = ?1", params![today], |r| r.get(0))
			.unwrap();
		assert_eq!(samples, 7);
		let (calls, self_us): (i64, i64) = conn
			.query_row("SELECT count, self_us FROM spans WHERE day = ?1", params![today], |r| {
				Ok((r.get(0)?, r.get(1)?))
			})
			.unwrap();
		assert_eq!((calls, self_us), (6, 8000));
		assert_eq!(count(conn, "SELECT count(*) FROM windows"), 2);
		assert_eq!(count(conn, "SELECT count(*) FROM samples"), 1);
		assert_eq!(count(conn, "SELECT count(*) FROM stacks"), 1);
		assert_eq!(count(conn, "SELECT count(*) FROM functions WHERE name LIKE 'old_%'"), 0);
		assert_eq!(count(conn, "SELECT count(*) FROM threads"), 2);
	}

	#[test]
	fn a_store_from_before_digests_keeps_its_windows() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("perf.db");
		let now = 1_765_800_000_000;
		let mut store = Store::open(&path).unwrap();
		store
			.record(now, "b", &summary(&["main", "leaf"], vec![0, 1], 5), None)
			.unwrap();
		store.conn().execute_batch("DROP TABLE digest").unwrap();
		drop(store);
		let mut store = Store::open(&path).unwrap();
		assert_eq!(count(store.conn(), "SELECT count(*) FROM windows"), 1);
		assert_eq!(store.claim_digest("id", now).unwrap().as_deref(), Some("id"));
	}

	#[test]
	fn days_are_utc_calendar_days() {
		assert_eq!(day(0), "1970-01-01");
		assert_eq!(day(951_782_400_000), "2000-02-29");
		assert_eq!(day(1_765_800_000_000), "2025-12-15");
	}
}
