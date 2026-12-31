//! Detects crash loops so a desktop window can start in recovery mode.
//!
//! A desktop window process owns the launch record until it exits. The lock
//! is released by the OS even when the process crashes or the machine reboots.
//!
//! Once the window is up, workers write the record: creating, syncing or
//! renaming a file can take seconds while the filesystem is busy, and the UI
//! thread must not wait that out. Only the way out of the process does.

use std::{
	fs::{self, File, OpenOptions, TryLockError},
	io::{self, Write as _},
	path::{Path, PathBuf},
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	thread::JoinHandle,
	time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use stencil_thread::{Builder, PriorityMutex, Qos};

const FILE: &str = "window-launch.json";
const SCHEMA: u8 = 1;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const RECOVER_AFTER: u8 = 2;

pub(crate) const HEALTHY_MS: f64 = 30_000.0;

static ACTIVE: OnceLock<Arc<Launch>> = OnceLock::new();

/// Begins tracking a real window process, after ordinary launch handoff.
pub fn start() {
	let Some(dir) = crate::daemon::state_dir() else {
		return;
	};
	match Launch::start(&dir, crate::commit().unwrap_or(crate::VERSION), SystemTime::now()) {
		Ok(Some(launch)) => {
			if launch.recovering() {
				tracing::warn!(early_deaths = launch.early_deaths, "starting in recovery mode");
			}
			let launch = Arc::new(launch);
			if ACTIVE.set(Arc::clone(&launch)).is_ok() {
				stencil_platform::before_exit(move || launch.finish());
			}
		},
		Ok(None) => {},
		Err(error) => tracing::warn!(%error, "cannot record window launch"),
	}
}

/// This process should open without the previous windows and sessions.
pub(crate) fn recovering() -> bool {
	ACTIVE.get().is_some_and(|launch| launch.recovering())
}

/// The hardware adapter the last early-failed launch opened, if known.
pub(crate) fn previous_gpu() -> Option<&'static str> {
	ACTIVE.get()?.previous_gpu.as_deref()
}

/// Whether this process owns an outstanding launch record awaiting health.
pub(crate) fn pending() -> bool {
	ACTIVE
		.get()
		.is_some_and(|launch| !launch.healthy.load(Ordering::Relaxed))
}

/// Remembers the adapter that drew during startup, without accusing it of a
/// hang: a later recovery can try a different one for that launch only.
pub(crate) fn opened(info: &stencil_ui::gfx::GpuInfo) {
	if let Some(launch) = ACTIVE.get()
		&& !launch.healthy.load(Ordering::Relaxed)
		&& !info.cpu
	{
		drop(launch.opened(&info.name));
	}
}

/// The first window stayed interactive.
pub(crate) fn healthy() {
	if let Some(launch) = ACTIVE.get() {
		drop(launch.healthy());
	}
}

#[derive(Deserialize, Serialize)]
struct Record<S> {
	schema:       u8,
	build:        S,
	started:      SystemTime,
	early_deaths: u8,
	healthy:      bool,
	gpu:          Option<S>,
}

impl Record<String> {
	fn live(&self, build: &str, now: SystemTime) -> bool {
		self.schema == SCHEMA
			&& self.build == build
			&& self.early_deaths <= RECOVER_AFTER
			&& now
				.duration_since(self.started)
				.is_ok_and(|age| age <= MAX_AGE)
	}
}

struct Launch {
	_lock:        File,
	path:         PathBuf,
	build:        String,
	started:      SystemTime,
	early_deaths: u8,
	previous_gpu: Option<String>,
	gpu:          OnceLock<String>,
	/// What the next write records; never cleared once set.
	healthy:      AtomicBool,
	/// Whether the file says healthy. Held across each write, so the UI thread
	/// must not take it.
	finished:     PriorityMutex<bool>,
}

impl Launch {
	fn start(dir: &Path, build: &str, now: SystemTime) -> io::Result<Option<Self>> {
		fs::create_dir_all(dir)?;
		// Lock a separate, stable file: replacing the record must not drop the
		// lock.
		let lock = OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(dir.join("window-launch.lock"))?;
		match lock.try_lock() {
			Ok(()) => {},
			Err(TryLockError::WouldBlock) => return Ok(None),
			Err(TryLockError::Error(error)) => return Err(error),
		}
		let path = dir.join(FILE);
		let failed = match fs::read(&path) {
			Ok(json) => serde_json::from_slice::<Record<String>>(&json)
				.ok()
				.filter(|record| !record.healthy && record.live(build, now)),
			Err(error) if error.kind() == io::ErrorKind::NotFound => None,
			Err(error) => return Err(error),
		};
		let early_deaths = failed
			.as_ref()
			.map_or(0, |record| (record.early_deaths + 1).min(RECOVER_AFTER));
		let launch = Self {
			_lock: lock,
			path,
			build: build.to_owned(),
			started: now,
			early_deaths,
			previous_gpu: failed.and_then(|record| record.gpu),
			gpu: OnceLock::new(),
			healthy: AtomicBool::new(false),
			finished: PriorityMutex::new(false),
		};
		launch.write(false)?;
		Ok(Some(launch))
	}

	const fn recovering(&self) -> bool {
		self.early_deaths == RECOVER_AFTER
	}

	/// Records the first hardware adapter without delaying the first draw.
	/// A crash before this write lands can leave the recovery launch without
	/// an adapter to avoid.
	fn opened(self: &Arc<Self>, name: &str) -> Option<JoinHandle<()>> {
		if self.gpu.get().is_some() {
			return None;
		}
		self.gpu.set(name.to_owned()).ok()?;
		self.queue_save()
	}

	/// Has a worker record that this launch is healthy.
	fn healthy(self: &Arc<Self>) -> Option<JoinHandle<()>> {
		if self.healthy.swap(true, Ordering::Relaxed) {
			return None;
		}
		self.queue_save()
	}

	/// Records that this launch is healthy before returning, however long the
	/// disk takes, unless a worker already has. For the way out of the process.
	fn finish(&self) {
		self.healthy.store(true, Ordering::Relaxed);
		self.save();
	}

	/// Starts a record write without making the window wait for disk I/O. Not
	/// `Utility`, whose I/O is throttled: the record should land before a
	/// driver crash, and quitting may wait for it.
	fn queue_save(self: &Arc<Self>) -> Option<JoinHandle<()>> {
		let launch = Arc::clone(self);
		match Builder::new("tern-launch-record", Qos::User).spawn(move || launch.save()) {
			Ok(worker) => Some(worker),
			Err(error) => {
				tracing::warn!(%error, "cannot start a window launch record write");
				None
			},
		}
	}

	/// Writes the record as it now stands. Writes take turns, and none follows
	/// a healthy one, so a late worker cannot undo it.
	fn save(&self) {
		let mut finished = self.finished.lock();
		if *finished {
			return;
		}
		let healthy = self.healthy.load(Ordering::Relaxed);
		match self.write(healthy) {
			Ok(()) => *finished = healthy,
			Err(error) => tracing::warn!(%error, healthy, "cannot update window launch record"),
		}
	}

	fn write(&self, healthy: bool) -> io::Result<()> {
		let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
		let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
		let record = Record {
			schema: SCHEMA,
			build: self.build.as_str(),
			started: self.started,
			early_deaths: if healthy { 0 } else { self.early_deaths },
			healthy,
			gpu: self.gpu.get().map(String::as_str),
		};
		serde_json::to_writer(&mut tmp, &record)?;
		tmp.flush()?;
		tmp.as_file().sync_all()?;
		tmp.persist(&self.path)?;
		#[cfg(unix)]
		File::open(dir)?.sync_all()?;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const BUILD: &str = "test-build";
	const NOW: SystemTime = SystemTime::UNIX_EPOCH;

	fn start(dir: &Path) -> Launch {
		Launch::start(dir, BUILD, NOW).unwrap().unwrap()
	}

	#[test]
	fn two_consecutive_early_deaths_trigger_recovery_until_it_is_healthy() {
		let dir = tempfile::tempdir().unwrap();
		assert!(!start(dir.path()).recovering());
		assert!(!start(dir.path()).recovering());
		assert!(start(dir.path()).recovering());
		let recovery = start(dir.path());
		assert!(recovery.recovering());
		recovery.finish();
		drop(recovery);
		assert!(!start(dir.path()).recovering());
	}

	#[test]
	fn a_death_after_interactive_health_does_not_count() {
		let dir = tempfile::tempdir().unwrap();
		drop(start(dir.path()));
		let interactive = Arc::new(start(dir.path()));
		interactive.healthy().unwrap().join().unwrap();
		drop(interactive);
		assert!(!start(dir.path()).recovering());
		assert!(!start(dir.path()).recovering());
	}

	#[test]
	fn clean_quit_and_update_restart_end_the_streak_even_before_interactive() {
		let dir = tempfile::tempdir().unwrap();
		drop(start(dir.path()));
		let quitting = start(dir.path());
		quitting.finish();
		drop(quitting);
		assert_eq!(start(dir.path()).early_deaths, 0);
		let restarting = start(dir.path());
		assert_eq!(restarting.early_deaths, 1);
		restarting.finish();
		drop(restarting);
		assert_eq!(start(dir.path()).early_deaths, 0);
	}

	#[test]
	fn concurrent_second_launches_cannot_count_or_clear_a_launch() {
		let dir = tempfile::tempdir().unwrap();
		let first = start(dir.path());
		assert!(Launch::start(dir.path(), BUILD, NOW).unwrap().is_none());
		assert!(Launch::start(dir.path(), BUILD, NOW).unwrap().is_none());
		drop(first);
		assert!(!start(dir.path()).recovering());
		assert!(start(dir.path()).recovering());
	}

	fn record(dir: &Path) -> Record<String> {
		serde_json::from_slice(&fs::read(dir.join(FILE)).unwrap()).unwrap()
	}

	#[test]
	fn a_stalled_record_write_does_not_block_window_callbacks() {
		let dir = tempfile::tempdir().unwrap();
		drop(start(dir.path()));
		let launch = Arc::new(start(dir.path()));
		// Keep the workers from writing until both window callbacks return.
		let stalled = launch.finished.lock();
		let (done, returned) = flume::bounded(1);
		let caller = Arc::clone(&launch);
		let window = Builder::new("launch-ui", Qos::User)
			.spawn(move || {
				let adapter = caller.opened("Slow GPU").unwrap();
				let health = caller.healthy().unwrap();
				let _ = done.send(());
				(adapter, health)
			})
			.unwrap();
		let returned = returned.recv_timeout(Duration::from_secs(5));
		drop(stalled);
		let (adapter, health) = window.join().unwrap();
		returned.expect("window callbacks waited for the launch record writer");

		// Quit can overtake a queued save, but nothing can undo its record.
		launch.finish();
		adapter.join().unwrap();
		health.join().unwrap();
		let saved = record(dir.path());
		assert!(saved.healthy);
		assert_eq!(saved.early_deaths, 0);
		assert_eq!(saved.gpu.as_deref(), Some("Slow GPU"));
	}

	#[test]
	fn the_exit_retries_a_healthy_record_that_failed_to_write() {
		let dir = tempfile::tempdir().unwrap();
		let launch = Arc::new(start(dir.path()));
		// A folder in the record's place cannot be replaced by a file.
		let path = dir.path().join(FILE);
		fs::remove_file(&path).unwrap();
		fs::create_dir(&path).unwrap();
		launch.healthy().unwrap().join().unwrap();
		assert!(path.is_dir());
		fs::remove_dir(&path).unwrap();
		launch.finish();
		assert!(record(dir.path()).healthy);
	}

	#[test]
	fn a_launch_that_dies_early_names_its_adapter_to_the_next() {
		let dir = tempfile::tempdir().unwrap();
		let launch = Arc::new(start(dir.path()));
		launch.opened("Crashing GPU").unwrap().join().unwrap();
		drop(launch);
		assert_eq!(start(dir.path()).previous_gpu.as_deref(), Some("Crashing GPU"));
	}

	#[test]
	fn corrupt_stale_and_other_build_records_are_ignored() {
		let dir = tempfile::tempdir().unwrap();
		fs::write(dir.path().join(FILE), b"{\"early_deaths\":2,").unwrap();
		assert_eq!(start(dir.path()).early_deaths, 0);
		let old_schema = Record {
			schema:       0,
			build:        BUILD,
			started:      NOW,
			early_deaths: RECOVER_AFTER,
			healthy:      false,
			gpu:          None,
		};
		fs::write(dir.path().join(FILE), serde_json::to_vec(&old_schema).unwrap()).unwrap();
		assert_eq!(start(dir.path()).early_deaths, 0);
		let later = NOW + MAX_AGE + Duration::from_secs(1);
		let stale = Launch::start(dir.path(), BUILD, later).unwrap().unwrap();
		assert_eq!(stale.early_deaths, 0);
		drop(stale);
		let replacement = Launch::start(dir.path(), "new-build", later)
			.unwrap()
			.unwrap();
		assert_eq!(replacement.early_deaths, 0);
	}
}
