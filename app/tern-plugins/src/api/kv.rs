//! `tern.kv.get(key)` / `tern.kv.set(key, value?)`: JSON values in
//! `<data>/kv.json`, rewritten atomically (temp file + rename) on every set.
//!
//! Both halves of a plugin, and every window, share one file, often from
//! different processes: readers keep the map they last saw with the file's
//! stamp and read the file again when the stamp changed, and a set applies its
//! key to the file as it is then, so it never writes back a stale copy. An
//! absent file is an empty store. Other I/O errors and invalid JSON raise
//! without replacing the last successful cache or allowing a set to write.
//!
//! Host VMs ([`Context::Host`]) run on worker threads and do all of this
//! synchronously. Window VMs ([`Context::Window`]) run on the UI thread, where
//! any file call, even a `stat`, can block for seconds (a virus scanner's
//! filter, a sleeping disk, APFS snapshots). They never touch the file: a
//! [`Store`] reads and writes it on workers. A `get` waits for the worker's
//! look at the file, but no longer than [`WARM_WAIT`] before it answers from
//! the last map read. A `set` queues its key and returns; gets see it at once.

use std::{
	error::Error,
	fs, io,
	path::{Path, PathBuf},
	rc::Rc,
	sync::{
		Arc, LazyLock,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, SystemTime},
};

use mlua::{Lua, Table, Value};
use parking_lot::{Condvar, Mutex};
use serde_json::{Map, Value as Json};
use stencil_hash::HashMap;
use stencil_thread::{Qos, blocking};

use super::json::{from_json, to_json};
use crate::vm::{Context, State};

#[cfg(test)]
mod tests;

/// How long a window VM waits for a look at the file before it answers from
/// the last map read. A disk that works answers within a fraction of this.
const WARM_WAIT: Duration = Duration::from_millis(50);

/// How long it waits when no read has succeeded yet, so there is no map to
/// answer from and the call raises instead.
const COLD_WAIT: Duration = Duration::from_secs(1);

/// Why the file could not be read or written; shared by every call it fails.
type Failure = Arc<dyn Error + Send + Sync>;

fn failure(error: impl Error + Send + Sync + 'static) -> Failure {
	Arc::new(error)
}

fn raise(failure: Failure) -> mlua::Error {
	mlua::Error::ExternalError(failure)
}

/// What a [`Store`]'s worker is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Job {
	/// Nothing: no worker runs.
	#[default]
	Idle,
	/// Looking at the file for a window VM that waits for it.
	Reading,
	/// The same, but the wait ran out: calls stop waiting until it is done.
	Late,
	/// Writing queued edits.
	Writing,
}

/// What a [`Store`]'s lock guards; never held during file I/O.
#[derive(Default)]
struct StoreState {
	job:     Job,
	/// The file as a worker last read or wrote it; `None` before that.
	cache:   Option<Cache>,
	/// Why the last read failed, if it did.
	failure: Option<Failure>,
	/// Values set since the worker last took them, by key; null deletes.
	queued:  Map<String, Json>,
	/// The edits being written, visible to gets until the file holds them.
	writing: Arc<Map<String, Json>>,
}

/// One `kv.json` as this process's window VMs see it, read and written on
/// workers. Host VMs in the same process see its unwritten edits too.
struct Store {
	path:    PathBuf,
	state:   Mutex<StoreState>,
	/// Signalled when `job` changes.
	changed: Condvar,
}

impl Store {
	fn for_path(path: PathBuf) -> Arc<Self> {
		static STORES: LazyLock<Mutex<HashMap<PathBuf, Arc<Store>>>> =
			LazyLock::new(|| Mutex::new(HashMap::default()));
		let mut stores = STORES.lock();
		Arc::clone(stores.entry(path).or_insert_with_key(|path| {
			Arc::new(Self {
				path:    path.clone(),
				state:   Mutex::default(),
				changed: Condvar::new(),
			})
		}))
	}

	/// The value set for `key` that the file may not hold yet; null when it
	/// was deleted.
	fn edit(&self, key: &str) -> Option<Json> {
		let st = self.state.lock();
		st.queued.get(key).or_else(|| st.writing.get(key)).cloned()
	}

	/// The map in the file, for a window VM: fresh when a worker can look at
	/// the file in time, else as last read.
	///
	/// # Errors
	/// The last look at the file failed, or none has finished yet.
	fn map(self: &Arc<Self>) -> mlua::Result<Arc<Map<String, Json>>> {
		let mut st = self.state.lock();
		if st.job == Job::Idle {
			let store = Arc::clone(self);
			// The UI thread waits for this one.
			blocking::run(Qos::Interactive, move || store.read()).map_err(mlua::Error::external)?;
			st.job = Job::Reading;
		}
		if st.job == Job::Reading {
			let wait = if st.cache.is_some() {
				WARM_WAIT
			} else {
				COLD_WAIT
			};
			self
				.changed
				.wait_while_for(&mut st, |st| st.job == Job::Reading, wait);
			if st.job == Job::Reading {
				st.job = Job::Late;
				tracing::debug!(path = %self.path.display(), "kv store is slow to read");
			}
		}
		if let Some(failure) = &st.failure {
			return Err(raise(Arc::clone(failure)));
		}
		st.cache
			.as_ref()
			.map(|cache| Arc::clone(&cache.map))
			.ok_or_else(|| mlua::Error::external(io::Error::from(io::ErrorKind::TimedOut)))
	}

	/// Queues `value` (null deletes) for `key`, to be written by a worker.
	///
	/// # Errors
	/// No worker could start; nothing is queued then.
	fn set(self: &Arc<Self>, key: String, value: Json) -> io::Result<()> {
		let mut st = self.state.lock();
		// Any other job's worker writes the edits before it ends.
		if st.job == Job::Idle {
			let store = Arc::clone(self);
			blocking::run(Qos::Utility, move || store.write())?;
			st.job = Job::Writing;
		}
		st.queued.insert(key, value);
		Ok(())
	}

	/// Worker: looks at the file, then writes what was queued meanwhile.
	fn read(&self) {
		let mut cache = self.state.lock().cache.clone().unwrap_or_default();
		let result = cache.refresh(&self.path);
		let mut st = self.state.lock();
		match result {
			Ok(()) => {
				st.cache = Some(cache);
				st.failure = None;
			},
			Err(failure) => st.failure = Some(failure),
		}
		let edited = !st.queued.is_empty();
		st.job = if edited { Job::Writing } else { Job::Idle };
		drop(st);
		self.changed.notify_all();
		if edited {
			self.write();
		}
	}

	/// Worker: writes queued edits until none remain, coalescing those that
	/// arrive during a write.
	fn write(&self) {
		loop {
			let (mut cache, edits) = {
				let mut st = self.state.lock();
				st.writing = Arc::new(std::mem::take(&mut st.queued));
				(st.cache.clone().unwrap_or_default(), Arc::clone(&st.writing))
			};
			let result = cache.apply(
				&self.path,
				edits
					.iter()
					.map(|(key, value)| (key.clone(), value.clone())),
			);
			let mut st = self.state.lock();
			st.writing = Arc::default();
			match result {
				Ok(()) => st.cache = Some(cache),
				Err(error) => {
					tracing::warn!(path = %self.path.display(), %error, "cannot write kv store");
					// Newer edits get another try, and take these along.
					if !st.queued.is_empty() {
						for (key, value) in edits.iter() {
							if !st.queued.contains_key(key) {
								st.queued.insert(key.clone(), value.clone());
							}
						}
					}
				},
			}
			if st.queued.is_empty() {
				st.job = Job::Idle;
				drop(st);
				self.changed.notify_all();
				return;
			}
		}
	}

	/// Waits until every queued edit was written.
	fn wait_written(&self) {
		self
			.changed
			.wait_while(&mut self.state.lock(), |st| st.job == Job::Writing || !st.queued.is_empty());
	}
}

/// Installs `tern.kv`.
pub(super) fn install(lua: &Lua, tern: &Table, state: &Rc<State>) -> mlua::Result<()> {
	let kv = lua.create_table()?;
	let store = Store::for_path(state.data.join("kv.json"));
	let st = Rc::clone(state);
	let shared = Arc::clone(&store);
	kv.set(
		"get",
		lua.create_function(move |lua, key: String| {
			if let Some(value) = shared.edit(&key) {
				return if value.is_null() {
					Ok(Value::Nil)
				} else {
					from_json(lua, &value)
				};
			}
			let map = match st.context {
				Context::Window => shared.map()?,
				Context::Host => {
					let mut cache = st.kv.borrow_mut();
					cache.refresh(&shared.path).map_err(raise)?;
					Arc::clone(&cache.map)
				},
			};
			map.get(&key).map_or(Ok(Value::Nil), |v| from_json(lua, v))
		})?,
	)?;
	let st = Rc::clone(state);
	kv.set(
		"set",
		lua.create_function(move |_, (key, value): (String, Value)| {
			let value = to_json(&value)?;
			match st.context {
				Context::Window => {
					// Raises for a store that cannot be read, which the write
					// would leave alone.
					store.map()?;
					store.set(key, value).map_err(mlua::Error::external)
				},
				Context::Host => {
					// A window half's queued write in this process goes first, so
					// the two never race on disk.
					store.wait_written();
					let mut cache = st.kv.borrow_mut();
					// Don't serve a change that failed to reach disk: publish the
					// map again only after a successful write.
					let mut next = std::mem::take(&mut *cache);
					next.apply(&store.path, [(key, value)]).map_err(raise)?;
					*cache = next;
					Ok(())
				},
			}
		})?,
	)?;
	tern.set("kv", kv)
}

/// Waits for the workers on `data/kv.json` to finish.
#[cfg(test)]
pub(crate) fn flush(data: &Path) {
	let store = Store::for_path(data.join("kv.json"));
	store
		.changed
		.wait_while(&mut store.state.lock(), |st| st.job != Job::Idle);
}

/// A file's modification time and length; `None` when it is absent.
type Stamp = Option<(SystemTime, u64)>;

/// A copy of `kv.json` and the file's stamp when it was read or written. The
/// default is an absent file's.
#[derive(Clone, Debug, Default)]
pub struct Cache {
	stamp: Stamp,
	map:   Arc<Map<String, Json>>,
}

impl Cache {
	/// Reads `path` again if it changed; a failure leaves the copy as it was.
	fn refresh(&mut self, path: &Path) -> Result<(), Failure> {
		let now = stamp(path).map_err(failure)?;
		if self.stamp == now {
			return Ok(());
		}
		// An absent stamp already tells us the store is empty; don't try to
		// open the missing file too.
		*self = if now.is_some() {
			match fs::read(path) {
				Ok(bytes) => {
					Self { stamp: now, map: serde_json::from_slice(&bytes).map_err(failure)? }
				},
				Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
				Err(error) => return Err(failure(error)),
			}
		} else {
			Self::default()
		};
		Ok(())
	}

	/// Applies `edits` (null deletes) to the file as it is now. After a failure
	/// the copy may hold edits the file doesn't: drop it.
	fn apply(
		&mut self,
		path: &Path,
		edits: impl IntoIterator<Item = (String, Json)>,
	) -> Result<(), Failure> {
		self.refresh(path)?;
		let map = Arc::make_mut(&mut self.map);
		for (key, value) in edits {
			if value.is_null() {
				map.remove(&key);
			} else {
				map.insert(key, value);
			}
		}
		let bytes = serde_json::to_vec_pretty(map).map_err(failure)?;
		if let Some(dir) = path.parent() {
			fs::create_dir_all(dir).map_err(failure)?;
		}
		self.stamp = write_atomic(path, &bytes).map_err(failure)?;
		Ok(())
	}
}

fn stamp(path: &Path) -> io::Result<Stamp> {
	match fs::metadata(path) {
		Ok(meta) => Ok(Some((meta.modified()?, meta.len()))),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error),
	}
}

/// Writes `bytes` to `path` through a sibling temp file and a rename, so
/// readers never see a partial file. Returns the written file's stamp.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<Stamp> {
	write_atomic_with(path, |tmp| fs::write(tmp, bytes))
}

/// Keeps cleanup identical for write and rename errors.
fn write_atomic_with(
	path: &Path,
	write: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<Stamp> {
	/// Tells apart the temp files of VMs writing in one process at once.
	static NEXT: AtomicU64 = AtomicU64::new(0);
	let mut tmp = path.as_os_str().to_owned();
	tmp.push(format!(".{}.{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
	let tmp = Path::new(&tmp);
	write(tmp)
		.and_then(|()| {
			// Before the rename, which keeps it: afterwards `path` may already
			// be another process's file.
			let stamp = stamp(tmp)?;
			fs::rename(tmp, path)?;
			Ok(stamp)
		})
		.inspect_err(|_| {
			let _ = fs::remove_file(tmp);
		})
}
