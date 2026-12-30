use std::{
	error::Error,
	fs,
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use mlua::{Function, Table};

use super::{write_atomic, write_atomic_with};
use crate::vm::{Context, Owner, Profile, Setup, Vm};

struct Store {
	_tmp: tempfile::TempDir,
	_vm:  Vm,
	path: PathBuf,
	get:  Function,
	set:  Function,
}

/// A plugin's `context` half, its package and data under `tmp`.
fn vm(tmp: &Path, context: Context) -> Vm {
	Vm::new(Setup {
		context,
		owner: Owner {
			id: "kv-test".into(),
			name: "KV Test".into(),
			dir: tmp.to_owned(),
			..Owner::default()
		},
		profile: Profile::Plugin,
		data: tmp.join("data"),
		wake: stencil_thread::Wake::Noop,
		clock: crate::clock::Clock::default(),
	})
	.unwrap()
}

impl Store {
	fn new() -> Self {
		Self::of(Context::Host)
	}

	fn of(context: Context) -> Self {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("data/kv.json");
		let vm = vm(tmp.path(), context);
		let kv: Table = vm.api().get("kv").unwrap();
		let get = kv.get("get").unwrap();
		let set = kv.get("set").unwrap();
		Self { _tmp: tmp, _vm: vm, path, get, set }
	}

	fn seed(&self) {
		self.set.call::<()>(("previous", "kept")).unwrap();
		assert_eq!(self.get.call::<String>("previous").unwrap(), "kept");
	}
}

/// The string under `key` once a get finds `wanted`: a window VM answers from
/// its last read when a loaded machine is slow to look at the file.
fn eventually(store: &Store, key: &str, wanted: &str) {
	let deadline = Instant::now() + Duration::from_secs(10);
	while store.get.call::<Option<String>>(key).unwrap().as_deref() != Some(wanted) {
		assert!(Instant::now() < deadline, "`{key}` never became {wanted:?}");
		super::flush(store.path.parent().unwrap());
	}
}

fn external(error: &mlua::Error) -> &(dyn Error + 'static) {
	match error {
		mlua::Error::CallbackError { cause, .. } => external(cause),
		mlua::Error::ExternalError(cause) => cause.as_ref(),
		other => panic!("expected a typed external error, got {other:?}"),
	}
}

#[test]
fn editing_a_returned_table_does_not_change_subsequent_reads_or_writes() {
	let store = Store::new();
	fs::create_dir_all(store.path.parent().unwrap()).unwrap();
	fs::write(&store.path, br#"{"item":{"nested":[1,2]}}"#).unwrap();
	let item = store.get.call::<Table>("item").unwrap();
	item.get::<Table>("nested").unwrap().set(1, 42).unwrap();
	let again = store.get.call::<Table>("item").unwrap();
	assert_eq!(again.get::<Table>("nested").unwrap().get::<i64>(1).unwrap(), 1);
	store.set.call::<()>(("other", true)).unwrap();
	let saved: serde_json::Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
	assert_eq!(saved["item"]["nested"], serde_json::json!([1, 2]));
}

#[test]
fn corrupt_reload_rejects_get_and_set_without_clobbering_keys() {
	let store = Store::new();
	store.seed();
	let corrupt = b"{invalid JSON that differs in length from the cached store";
	fs::write(&store.path, corrupt).unwrap();
	for _ in 0..3 {
		let error = store.get.call::<String>("previous").unwrap_err();
		assert!(external(&error).is::<serde_json::Error>());
		let error = store.set.call::<()>(("new", true)).unwrap_err();
		assert!(external(&error).is::<serde_json::Error>());
		assert_eq!(fs::read(&store.path).unwrap(), corrupt);
	}
	// Recovery must reload the repaired store, not a successful empty cache.
	fs::write(&store.path, br#"{"previous":"kept","other":"recovered"}"#).unwrap();
	store.set.call::<()>(("new", true)).unwrap();
	let saved: serde_json::Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
	assert_eq!(saved, serde_json::json!({"previous": "kept", "other": "recovered", "new": true}));
}

#[test]
fn unreadable_reload_retries_without_clobbering_previous_keys() {
	let store = Store::new();
	store.seed();
	let backup = store.path.with_extension("saved");
	fs::rename(&store.path, &backup).unwrap();
	// A directory cannot be read as a JSON store even when tests run as root.
	// Restoring the original file also restores its original stamp.
	fs::create_dir(&store.path).unwrap();
	for _ in 0..3 {
		let error = store.get.call::<String>("previous").unwrap_err();
		assert!(external(&error).is::<std::io::Error>());
		let error = store.set.call::<()>(("new", true)).unwrap_err();
		assert!(external(&error).is::<std::io::Error>());
		assert!(store.path.is_dir());
	}
	fs::remove_dir(&store.path).unwrap();
	fs::rename(&backup, &store.path).unwrap();
	assert_eq!(store.get.call::<String>("previous").unwrap(), "kept");
	store.set.call::<()>(("new", true)).unwrap();
	let saved: serde_json::Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
	assert_eq!(saved, serde_json::json!({"previous": "kept", "new": true}));
}

#[test]
fn metadata_errors_are_not_treated_as_missing_store() {
	let store = Store::new();
	store.seed();
	let data = store.path.parent().unwrap();
	let backup = data.with_extension("saved");
	fs::rename(data, &backup).unwrap();
	fs::write(data, b"not a directory").unwrap();
	for _ in 0..3 {
		let error = store.get.call::<String>("previous").unwrap_err();
		assert!(external(&error).is::<std::io::Error>());
		let error = store.set.call::<()>(("new", true)).unwrap_err();
		assert!(external(&error).is::<std::io::Error>());
		assert_eq!(fs::read(data).unwrap(), b"not a directory");
	}
	fs::remove_file(data).unwrap();
	fs::rename(&backup, data).unwrap();
	assert_eq!(store.get.call::<String>("previous").unwrap(), "kept");
}

#[test]
fn corrupt_initial_store_is_not_an_empty_store() {
	let store = Store::new();
	fs::write(&store.path, b"[]").unwrap();
	let error = store.get.call::<Option<String>>("missing").unwrap_err();
	assert!(external(&error).is::<serde_json::Error>());
	assert!(store.set.call::<()>(("new", true)).is_err());
	assert_eq!(fs::read(&store.path).unwrap(), b"[]");
}

#[test]
fn absent_or_deleted_store_is_empty() {
	let store = Store::new();
	assert_eq!(store.get.call::<Option<String>>("missing").unwrap(), None);
	store.seed();
	fs::remove_file(&store.path).unwrap();
	assert_eq!(store.get.call::<Option<String>>("previous").unwrap(), None);
	store.set.call::<()>(("new", true)).unwrap();
	let saved: serde_json::Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
	assert_eq!(saved, serde_json::json!({"new": true}));
}

#[test]
fn partial_write_failures_remove_each_temporary_file() {
	let tmp = tempfile::tempdir().unwrap();
	let path = tmp.path().join("kv.json");
	fs::write(&path, b"previous contents").unwrap();
	for _ in 0..5 {
		let error = write_atomic_with(&path, |partial| {
			fs::write(partial, b"partial")?;
			Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "injected after partial write"))
		})
		.unwrap_err();
		assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
		assert_eq!(fs::read(&path).unwrap(), b"previous contents");
		assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
	}
	write_atomic(&path, b"replacement").unwrap();
	assert_eq!(fs::read(&path).unwrap(), b"replacement");
	assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn rename_failures_remove_each_temporary_file() {
	let tmp = tempfile::tempdir().unwrap();
	let path = tmp.path().join("kv.json");
	fs::create_dir(&path).unwrap();
	for _ in 0..5 {
		assert!(write_atomic(&path, b"replacement").is_err());
		assert!(path.is_dir());
		assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
	}
}

#[test]
fn window_vm_writes_are_visible_immediately_and_coalesce_to_disk() {
	let tmp = tempfile::tempdir().unwrap();
	let data = tmp.path().join("data");
	let window = vm(tmp.path(), Context::Window);
	let host = vm(tmp.path(), Context::Host);
	let w_kv: Table = window.api().get("kv").unwrap();
	let w_get: Function = w_kv.get("get").unwrap();
	let w_set: Function = w_kv.get("set").unwrap();
	let h_kv: Table = host.api().get("kv").unwrap();
	let h_get: Function = h_kv.get("get").unwrap();

	for i in 1..=20 {
		w_set.call::<()>(("n", i)).unwrap();
	}
	assert_eq!(w_get.call::<i64>("n").unwrap(), 20);
	assert_eq!(h_get.call::<i64>("n").unwrap(), 20);
	super::flush(&data);
	let saved: serde_json::Value =
		serde_json::from_slice(&fs::read(data.join("kv.json")).unwrap()).unwrap();
	assert_eq!(saved, serde_json::json!({"n": 20}));
}

#[test]
fn window_vm_sees_and_keeps_another_process_writes() {
	let store = Store::of(Context::Window);
	assert_eq!(store.get.call::<Option<String>>("theirs").unwrap(), None);
	for theirs in ["first", "second one"] {
		fs::write(&store.path, serde_json::json!({ "theirs": theirs }).to_string()).unwrap();
		eventually(&store, "theirs", theirs);
	}
	store.set.call::<()>(("mine", 1)).unwrap();
	super::flush(store.path.parent().unwrap());
	let saved: serde_json::Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
	assert_eq!(saved, serde_json::json!({"theirs": "second one", "mine": 1}));
}

#[test]
fn window_vm_raises_on_a_corrupt_store_and_recovers() {
	let store = Store::of(Context::Window);
	let corrupt = b"{not JSON";
	fs::write(&store.path, corrupt).unwrap();
	for _ in 0..2 {
		let error = store.get.call::<Option<String>>("key").unwrap_err();
		assert!(external(&error).is::<serde_json::Error>());
		let error = store.set.call::<()>(("key", true)).unwrap_err();
		assert!(external(&error).is::<serde_json::Error>());
	}
	super::flush(store.path.parent().unwrap());
	assert_eq!(fs::read(&store.path).unwrap(), corrupt);
	fs::write(&store.path, br#"{"key":"repaired"}"#).unwrap();
	// The look at the repaired file may outlast one call's wait.
	let _ = store.get.call::<Option<String>>("key");
	super::flush(store.path.parent().unwrap());
	eventually(&store, "key", "repaired");
}

/// A `kv.json` whose reads block, as on a disk that stopped answering: a FIFO
/// nobody writes to.
#[cfg(unix)]
struct Stall {
	answer:   flume::Sender<()>,
	answered: std::thread::JoinHandle<()>,
}

#[cfg(unix)]
impl Stall {
	/// The longest a stall lasts, so a read that waits for it fails its test
	/// instead of hanging it.
	const LIMIT: Duration = Duration::from_secs(4);

	/// Stalls reads of `path` until [`Stall::end`], after which it holds `then`
	/// and the read that was blocked gets an empty store.
	fn start(path: &Path, then: &'static [u8]) -> Self {
		use std::{ffi::CString, io::Write as _, os::unix::ffi::OsStrExt};

		let fifo = path.with_extension("fifo");
		let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
		// SAFETY: `name` is a live, NUL-terminated path; mkfifo retains no
		// pointer.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
		fs::rename(&fifo, path).unwrap();
		let path = path.to_owned();
		let (answer, asked) = flume::bounded(1);
		let answered = stencil_thread::Builder::new("kv-stall", stencil_thread::Qos::User)
			.spawn(move || {
				let _ = asked.recv_timeout(Self::LIMIT);
				fs::rename(&path, &fifo).unwrap();
				fs::write(&path, then).unwrap();
				// Read and write: opening a FIFO that way never blocks.
				let mut pipe = fs::OpenOptions::new()
					.read(true)
					.write(true)
					.open(&fifo)
					.unwrap();
				pipe.write_all(b"{}").unwrap();
			})
			.unwrap();
		Self { answer, answered }
	}

	fn end(self) {
		self.answer.send(()).unwrap();
		self.answered.join().unwrap();
	}
}

#[cfg(unix)]
#[test]
fn a_stalled_disk_never_blocks_a_window_vm() {
	let store = Store::of(Context::Window);
	fs::write(&store.path, br#"{"theirs":"before"}"#).unwrap();
	assert_eq!(store.get.call::<String>("theirs").unwrap(), "before");

	let stall = Stall::start(&store.path, br#"{"theirs":"after the stall"}"#);
	let started = Instant::now();
	let during = store.get.call::<Option<String>>("theirs").unwrap();
	store.set.call::<()>(("mine", 1)).unwrap();
	let mine = store.get.call::<Option<i64>>("mine").unwrap();
	let took = started.elapsed();
	assert!(took < Stall::LIMIT / 2, "the window waited {took:?} for the disk");
	assert_eq!((during.as_deref(), mine), (Some("before"), Some(1)));

	stall.end();
	super::flush(store.path.parent().unwrap());
	let saved: serde_json::Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
	assert_eq!(saved, serde_json::json!({"theirs": "after the stall", "mine": 1}));
	assert_eq!(store.get.call::<String>("theirs").unwrap(), "after the stall");
}

#[cfg(unix)]
#[test]
fn a_store_that_never_loaded_raises_while_the_disk_stalls() {
	let store = Store::of(Context::Window);
	let stall = Stall::start(&store.path, br#"{"key":"kept"}"#);
	let started = Instant::now();
	let get = store.get.call::<Option<String>>("key");
	let set = store.set.call::<()>(("key", "lost"));
	let took = started.elapsed();
	assert!(took < Stall::LIMIT / 2, "the window waited {took:?} for the disk");
	for error in [get.unwrap_err(), set.unwrap_err()] {
		let error = external(&error).downcast_ref::<std::io::Error>().unwrap();
		assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
	}

	stall.end();
	super::flush(store.path.parent().unwrap());
	eventually(&store, "key", "kept");
}
