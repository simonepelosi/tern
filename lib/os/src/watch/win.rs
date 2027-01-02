//! Windows: `ReadDirectoryChangesW` with overlapped I/O on a completion
//! port, one thread per watch set. Trees watch the root recursively; files
//! watch their folders (which report writes to the files by name).

use std::{
	collections::HashMap,
	ffi::OsString,
	io, mem,
	os::windows::ffi::{OsStrExt, OsStringExt},
	path::{Path, PathBuf},
	ptr,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread::JoinHandle,
	time::Duration,
};

use parking_lot::Mutex;
use stencil_thread::{Builder, Qos};
use windows_sys::Win32::{
	Foundation::{
		CloseHandle, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, GetLastError, HANDLE,
		INVALID_HANDLE_VALUE, STATUS_PENDING, WAIT_TIMEOUT,
	},
	Storage::FileSystem::{
		CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
		FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
		FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
		FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
	},
	System::{
		IO::{
			CancelIoEx, CreateIoCompletionPort, GetOverlappedResult, GetQueuedCompletionStatus,
			OVERLAPPED, PostQueuedCompletionStatus,
		},
		Threading::{CreateEventW, INFINITE},
	},
};

use super::{
	Feed, Kind,
	files::{Change, FileSet, Id, Os},
};

/// The completion key that wakes a thread (stop, new poll deadline).
const WAKE: usize = 0;
/// The tree's root watch's completion key.
const ROOT: usize = 1;
/// What trees listen for: names of files and folders, attributes, and files
/// written, by their size: a file truncated and written again counts even when
/// it ends up as long as before, one overwritten in place at the same length
/// does not. `FILE_NOTIFY_CHANGE_LAST_WRITE` would see that too, but also names
/// a folder whose entries changed, even as late as when it is next listed: who
/// lists what an event names would never stop.
const TREE_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
	| FILE_NOTIFY_CHANGE_DIR_NAME
	| FILE_NOTIFY_CHANGE_ATTRIBUTES
	| FILE_NOTIFY_CHANGE_SIZE;
/// What file watches' folders listen for: names and content.
const FILES_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
	| FILE_NOTIFY_CHANGE_LAST_WRITE
	| FILE_NOTIFY_CHANGE_SIZE
	| FILE_NOTIFY_CHANGE_ATTRIBUTES
	| FILE_NOTIFY_CHANGE_CREATION;
/// A tree's buffer in `u32`s: 64 KiB, the most network shares take.
const TREE_WORDS: usize = 16 * 1024;
/// A file folder's buffer in `u32`s (16 KiB).
const FOLDER_WORDS: usize = 4 * 1024;
/// How often a lost root is looked for again (ms).
const ROOT_RETRY: u32 = 1000;

/// An I/O completion port.
struct Port(HANDLE);

// SAFETY: a completion port handle is usable from any thread.
unsafe impl Send for Port {}
// SAFETY: as above.
unsafe impl Sync for Port {}

impl Port {
	/// A new port.
	fn new() -> io::Result<Self> {
		// SAFETY: creates a port not tied to a file.
		let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
		if port.is_null() {
			Err(io::Error::last_os_error())
		} else {
			Ok(Self(port))
		}
	}

	/// Wakes the thread waiting on the port.
	fn wake(&self) {
		wake(self.0);
	}
}

impl Drop for Port {
	fn drop(&mut self) {
		// SAFETY: the port's own handle, closed once.
		unsafe { CloseHandle(self.0) };
	}
}

/// Posts a wake-up to port `port`.
fn wake(port: HANDLE) {
	// SAFETY: posts an empty completion with the wake key.
	unsafe { PostQueuedCompletionStatus(port, 0, WAKE, ptr::null()) };
}

/// One completion from a port.
struct Completion {
	/// Its key.
	key:   usize,
	/// Bytes transferred.
	bytes: u32,
	/// The failed I/O's error (0 on success).
	error: u32,
}

/// Waits up to `millis` for a completion; none on timeout or failure
/// (`Err` when the port itself failed).
fn next(port: HANDLE, millis: u32) -> Result<Option<Completion>, ()> {
	let (mut bytes, mut key, mut overlapped) = (0u32, 0usize, ptr::null_mut::<OVERLAPPED>());
	// SAFETY: out-pointers to live locals.
	let ok = unsafe {
		GetQueuedCompletionStatus(port, &raw mut bytes, &raw mut key, &raw mut overlapped, millis)
	};
	if ok != 0 {
		return Ok(Some(Completion { key, bytes, error: 0 }));
	}
	// SAFETY: reads this thread's last error.
	let error = unsafe { GetLastError() };
	if overlapped.is_null() {
		// No completion was dequeued.
		return if error == WAIT_TIMEOUT {
			Ok(None)
		} else {
			tracing::warn!(code = error, "cannot wait on the completion port");
			Err(())
		};
	}
	Ok(Some(Completion { key, bytes, error }))
}

/// A directory handle and its (possibly pending) `ReadDirectoryChangesW`.
/// Dropping it cancels the read and waits for it to end.
struct Watch {
	/// The directory.
	handle:     HANDLE,
	/// Signaled when the read ends. Windows need not signal a handle bound to
	/// a completion port, so waiting on `handle` instead can last forever.
	event:      HANDLE,
	/// The read's overlapped structure (stable address).
	overlapped: Box<OVERLAPPED>,
	/// The read's buffer (`DWORD`-aligned, stable address).
	buffer:     Box<[u32]>,
	/// A read was started and its completion not handled yet: the system may
	/// still write the buffers.
	pending:    bool,
	/// Watches the whole subtree.
	subtree:    bool,
	/// `FILE_NOTIFY_CHANGE_*` bits.
	filter:     u32,
}

// SAFETY: the handle and buffers are used by one thread at a time (behind
// the set's lock or owned by the tree's thread).
#[expect(clippy::non_send_fields_in_send_ty, reason = "a handle and I/O buffers, owned")]
unsafe impl Send for Watch {}

impl Watch {
	/// Opens `dir`, binds it to `port` under `key` and starts reading.
	fn open(
		dir: &Path,
		port: HANDLE,
		key: usize,
		subtree: bool,
		filter: u32,
		words: usize,
	) -> io::Result<Self> {
		let wide = wide(dir);
		// SAFETY: a NUL-terminated path; the handle is owned below.
		let handle = unsafe {
			CreateFileW(
				wide.as_ptr(),
				FILE_LIST_DIRECTORY,
				FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
				ptr::null(),
				OPEN_EXISTING,
				FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
				ptr::null_mut(),
			)
		};
		if handle == INVALID_HANDLE_VALUE {
			return Err(io::Error::last_os_error());
		}
		let mut watch = Self {
			handle,
			// SAFETY: a new unnamed manual-reset event; starting a read resets it.
			event: unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) },
			// SAFETY: plain data.
			overlapped: Box::new(unsafe { mem::zeroed() }),
			buffer: vec![0u32; words].into_boxed_slice(),
			pending: false,
			subtree,
			filter,
		};
		if watch.event.is_null() {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: binds our handle to a live port.
		if unsafe { CreateIoCompletionPort(handle, port, key, 0) }.is_null() {
			return Err(io::Error::last_os_error());
		}
		watch.arm()?;
		Ok(watch)
	}

	/// Starts the next read.
	fn arm(&mut self) -> io::Result<()> {
		// SAFETY: plain data.
		*self.overlapped = OVERLAPPED { hEvent: self.event, ..unsafe { mem::zeroed() } };
		let bytes = u32::try_from(mem::size_of_val(&*self.buffer)).unwrap_or(u32::MAX);
		// SAFETY: the buffer and overlapped structure live until the read
		// completes (dropping the watch waits for a `pending` one).
		let ok = unsafe {
			ReadDirectoryChangesW(
				self.handle,
				self.buffer.as_mut_ptr().cast(),
				bytes,
				i32::from(self.subtree),
				self.filter,
				ptr::null_mut(),
				&raw mut *self.overlapped,
				None,
			)
		};
		if ok == 0 {
			return Err(io::Error::last_os_error());
		}
		self.pending = true;
		Ok(())
	}

	/// Cancels the read in flight, if any (its completion still arrives).
	fn cancel(&self) {
		// SAFETY: cancels our own read.
		unsafe { CancelIoEx(self.handle, &raw const *self.overlapped) };
	}

	/// Calls `each` with every record in the first `len` bytes: its name
	/// relative to the watched folder.
	fn records<'a>(&'a self, len: usize, mut each: impl FnMut(&'a [u16])) {
		// SAFETY: the buffer's bytes, of which the read filled `len`.
		let bytes = unsafe {
			std::slice::from_raw_parts(
				self.buffer.as_ptr().cast::<u8>(),
				len.min(mem::size_of_val(&*self.buffer)),
			)
		};
		let mut at = 0usize;
		while at + 12 <= bytes.len() {
			let word =
				|i: usize| u32::from_ne_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
			let (next, name_bytes) = (word(at) as usize, word(at + 8) as usize);
			let start = at + 12;
			let end = (start + name_bytes).min(bytes.len());
			// SAFETY: records are `DWORD`-aligned, so the name (12 bytes in)
			// is `u16`-aligned; `end` stays inside the buffer.
			let name = unsafe {
				std::slice::from_raw_parts(bytes.as_ptr().add(start).cast::<u16>(), (end - start) / 2)
			};
			each(name);
			if next == 0 {
				break;
			}
			at += next;
		}
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		if self.pending {
			self.cancel();
			let mut bytes = 0;
			// SAFETY: our own handle and its only read, which signals our event;
			// returns at once when that has already completed.
			unsafe {
				GetOverlappedResult(self.handle, &raw const *self.overlapped, &raw mut bytes, 1)
			};
			// SAFETY: a live field, which the system writes when the read ends.
			let status = unsafe { ptr::read_volatile(&raw const self.overlapped.Internal) };
			if status == STATUS_PENDING as usize {
				tracing::error!("cannot wait for a canceled directory read, leaking its buffers");
				mem::forget((mem::take(&mut self.overlapped), mem::take(&mut self.buffer)));
			}
		}
		// SAFETY: our own handles, closed once; a read still pending keeps the
		// event itself alive.
		unsafe {
			CloseHandle(self.handle);
			if !self.event.is_null() {
				CloseHandle(self.event);
			}
		}
	}
}

/// State shared by a tree watch and its thread.
struct TreeShared {
	/// The completion port.
	port: Port,
	/// Asks the thread to exit.
	stop: AtomicBool,
	/// The root's watch is alive.
	live: AtomicBool,
}

/// A recursive watch of a tree.
pub struct Tree {
	/// State shared with the thread.
	shared: Arc<TreeShared>,
	/// The event thread.
	thread: Option<JoinHandle<()>>,
}

impl Tree {
	/// `ReadDirectoryChangesW` watches the whole subtree.
	pub const RECURSIVE: bool = true;

	/// Watches `root` (absolute) recursively.
	pub fn new(root: &Path, _latency: Duration, feed: Feed) -> io::Result<Self> {
		let port = Port::new()?;
		let watch = Watch::open(root, port.0, ROOT, true, TREE_FILTER, TREE_WORDS)?;
		let shared =
			Arc::new(TreeShared { port, stop: AtomicBool::new(false), live: AtomicBool::new(true) });
		let thread = {
			let (shared, root) = (Arc::clone(&shared), root.to_path_buf());
			Builder::new("stencil-watch-rdcw", Qos::User)
				.spawn(move || run_tree(&shared, &root, &feed, watch))?
		};
		Ok(Self { shared, thread: Some(thread) })
	}

	/// No-op: the watch is recursive.
	#[expect(
		clippy::unused_self,
		clippy::missing_const_for_fn,
		reason = "the API of Linux's per-directory watches"
	)]
	pub fn add(&self, _dir: &Path) {}

	/// No-op: the watch is recursive.
	#[expect(
		clippy::unused_self,
		clippy::missing_const_for_fn,
		reason = "the API of Linux's per-directory watches"
	)]
	pub fn remove(&self, _dir: &Path) {}

	/// Whether the root's watch is alive.
	pub fn live(&self) -> bool {
		self.shared.live.load(Ordering::Acquire)
	}
}

impl Drop for Tree {
	fn drop(&mut self) {
		self.shared.stop.store(true, Ordering::Release);
		self.shared.port.wake();
		if let Some(thread) = self.thread.take()
			&& thread.join().is_err()
		{
			tracing::error!("the tree watch thread panicked");
		}
	}
}

/// A tree's event loop: every record names its parent directory; an
/// overflow asks for a rescan; a dead root (removed, access lost) asks for
/// one too and is re-opened once it is back.
fn run_tree(shared: &TreeShared, root: &Path, feed: &Feed, watch: Watch) {
	tracing::debug!("tree watch thread started");
	let port = shared.port.0;
	let mut watch = Some(watch);
	let mut path = PathBuf::new();
	loop {
		let millis = if watch.is_some() {
			INFINITE
		} else {
			ROOT_RETRY
		};
		let Ok(completion) = next(port, millis) else {
			break;
		};
		if shared.stop.load(Ordering::Acquire) {
			break;
		}
		let Some(completion) = completion else {
			// Timed out: look for the lost root again.
			if let Ok(found) = Watch::open(root, port, ROOT, true, TREE_FILTER, TREE_WORDS) {
				tracing::debug!(root = %root.display(), "the lost root is back");
				watch = Some(found);
				shared.live.store(true, Ordering::Release);
				feed.push(root, Kind::Rescan);
			}
			continue;
		};
		if completion.key != ROOT {
			continue;
		}
		let Some(current) = watch.as_mut() else {
			continue;
		};
		current.pending = false;
		let alive = match completion.error {
			0 if completion.bytes == 0 => {
				tracing::warn!("directory changes overflowed the buffer, rescanning the tree");
				feed.push(root, Kind::Rescan);
				true
			},
			0 => {
				feed.batch(|batch| {
					let mut last: Option<&[u16]> = None;
					current.records(completion.bytes as usize, |name| {
						let parent = name
							.iter()
							.rposition(|&unit| unit == u16::from(b'\\'))
							.map_or(&name[..0], |at| &name[..at]);
						if last == Some(parent) {
							return;
						}
						last = Some(parent);
						path.clear();
						path.push(root);
						if !parent.is_empty() {
							path.push(OsString::from_wide(parent));
						}
						batch.push(&path, Kind::Dir);
					});
				});
				true
			},
			ERROR_NOTIFY_ENUM_DIR => {
				tracing::warn!("directory changes overflowed the buffer, rescanning the tree");
				feed.push(root, Kind::Rescan);
				true
			},
			code => {
				tracing::warn!(code, "the tree watch read failed");
				false
			},
		};
		let failed = alive.then(|| current.arm()).and_then(Result::err);
		if let Some(error) = &failed {
			tracing::warn!(error = %error, "cannot re-arm the tree watch");
		}
		if !alive || failed.is_some() {
			// The root went (or can no longer be read): report it, drop the
			// handle so it can really go, and look for it again.
			watch = None;
			shared.live.store(false, Ordering::Release);
			feed.push(root, Kind::Rescan);
		}
	}
	tracing::debug!("tree watch thread exiting");
}

/// Folder watches of files.
pub struct Files {
	/// The watched files.
	pub set: Arc<Mutex<FileSet<Rdcw>>>,
	/// The completion port.
	port:    Arc<Port>,
	/// Asks the thread to exit.
	stop:    Arc<AtomicBool>,
	/// The event thread.
	thread:  Option<JoinHandle<()>>,
}

impl Files {
	/// Starts the port and its thread.
	pub fn new(feed: Feed) -> io::Result<Self> {
		let port = Arc::new(Port::new()?);
		let os = Rdcw {
			port:    port.0,
			watches: HashMap::new(),
			closing: HashMap::new(),
			next:    ROOT + 1,
		};
		let set = Arc::new(Mutex::new(FileSet::new(os, feed)));
		let stop = Arc::new(AtomicBool::new(false));
		let thread = {
			let (set, port, stop) = (Arc::clone(&set), Arc::clone(&port), Arc::clone(&stop));
			Builder::new("stencil-watch-rdcw", Qos::User)
				.spawn(move || run_files(port.0, &set, &stop))?
		};
		Ok(Self { set, port, stop, thread: Some(thread) })
	}
}

impl Drop for Files {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Release);
		self.port.wake();
		if let Some(thread) = self.thread.take()
			&& thread.join().is_err()
		{
			tracing::error!("the file watch thread panicked");
		}
	}
}

/// The files' event loop: folder records become entry changes for the
/// files they name; overflows re-check the folder's files.
fn run_files(port: HANDLE, set: &Mutex<FileSet<Rdcw>>, stop: &AtomicBool) {
	tracing::debug!("file watch thread started");
	let mut names: Vec<u16> = Vec::new();
	let mut ends: Vec<usize> = Vec::new();
	loop {
		let millis = set
			.lock()
			.service()
			.map_or(INFINITE, |wait| u32::try_from(wait.as_millis().max(1)).unwrap_or(INFINITE - 1));
		let Ok(completion) = next(port, millis) else {
			break;
		};
		if stop.load(Ordering::Acquire) {
			break;
		}
		let Some(completion) = completion else {
			continue;
		};
		if completion.key == WAKE {
			continue;
		}
		let mut set = set.lock();
		if set.os.closing.remove(&completion.key).is_some() {
			// A canceled read finished: its buffers may go now.
			continue;
		}
		let Some(watch) = set.os.watches.get_mut(&completion.key) else {
			continue;
		};
		watch.pending = false;
		let id = completion.key as Id;
		names.clear();
		ends.clear();
		let change = match completion.error {
			0 if completion.bytes > 0 => {
				watch.records(completion.bytes as usize, |name| {
					// Folders are watched without their subtrees: names are bare.
					names.extend_from_slice(name);
					ends.push(names.len());
				});
				None
			},
			0 | ERROR_NOTIFY_ENUM_DIR => {
				tracing::warn!("directory changes overflowed the buffer, rechecking the files");
				Some(Change::Changed)
			},
			ERROR_OPERATION_ABORTED => continue,
			_ => Some(Change::Gone),
		};
		let change = if matches!(change, Some(Change::Gone)) || watch.arm().is_err() {
			Some(Change::Gone)
		} else {
			change
		};
		if let Some(change) = change {
			set.change(id, change);
		} else {
			let mut start = 0;
			for &end in &ends {
				let name = OsString::from_wide(&names[start..end]);
				set.change(id, Change::Entry(&name));
				start = end;
			}
		}
	}
	tracing::debug!("file watch thread exiting");
}

/// The `ReadDirectoryChangesW` side of [`FileSet`]: folder watches only
/// (their records name the files written).
pub struct Rdcw {
	/// The completion port.
	port:    HANDLE,
	/// Live folder watches by key.
	watches: HashMap<usize, Watch>,
	/// Stopped watches whose canceled read has not completed: kept so
	/// [`Os::unwatch`] need not wait for it.
	closing: HashMap<usize, Watch>,
	/// The next key.
	next:    usize,
}

// SAFETY: the port handle is usable from any thread; watches are `Send`.
unsafe impl Send for Rdcw {}

impl Os for Rdcw {
	const DIR_SEES_WRITES: bool = true;

	fn watch_file(&mut self, _path: &Path) -> Option<Id> {
		None
	}

	fn watch_dir(&mut self, dir: &Path) -> Option<Id> {
		let key = self.next;
		let watch = Watch::open(dir, self.port, key, false, FILES_FILTER, FOLDER_WORDS).ok()?;
		self.next += 1;
		self.watches.insert(key, watch);
		Some(key as Id)
	}

	fn unwatch(&mut self, id: Id) {
		let Ok(key) = usize::try_from(id) else {
			return;
		};
		if let Some(watch) = self.watches.remove(&key)
			&& watch.pending
		{
			watch.cancel();
			self.closing.insert(key, watch);
		}
	}

	fn wake(&self) {
		wake(self.port);
	}
}

/// `path` as NUL-terminated UTF-16.
fn wide(path: &Path) -> Vec<u16> {
	path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(test)]
mod tests {
	use std::fs;

	use super::{super::Pump, *};

	#[test]
	fn dropping_a_watch_cancels_its_read() {
		let dir = tempfile::tempdir().unwrap();
		let port = Port::new().unwrap();
		drop(Watch::open(dir.path(), port.0, ROOT, true, TREE_FILTER, TREE_WORDS).unwrap());
		let completion = next(port.0, 10_000).unwrap().unwrap();
		assert_eq!((completion.key, completion.error), (ROOT, ERROR_OPERATION_ABORTED));
	}

	/// The Files pane lists each folder an event names, which must not raise
	/// the next one.
	#[test]
	fn listing_a_folder_that_just_changed_reports_nothing() {
		let dir = tempfile::tempdir().unwrap();
		let sub = dir.path().join("sub");
		fs::create_dir(&sub).unwrap();
		fs::write(sub.join("new.txt"), "x").unwrap();
		let port = Port::new().unwrap();
		let _watch = Watch::open(dir.path(), port.0, ROOT, true, TREE_FILTER, TREE_WORDS).unwrap();
		// What the setup still raises.
		while next(port.0, 300).unwrap().is_some() {}
		assert_eq!(fs::read_dir(&sub).unwrap().count(), 1);
		assert!(next(port.0, 1000).unwrap().is_none());
	}

	/// The exit must not wait for a second completion of that read.
	#[test]
	fn a_tree_stops_on_a_completed_read() {
		let dir = tempfile::tempdir().unwrap();
		let (_pump, feed) = Pump::start(Duration::ZERO, drop).unwrap();
		let shared = TreeShared {
			port: Port::new().unwrap(),
			stop: AtomicBool::new(true),
			live: AtomicBool::new(true),
		};
		let watch =
			Watch::open(dir.path(), shared.port.0, ROOT, true, TREE_FILTER, TREE_WORDS).unwrap();
		fs::write(dir.path().join("new.txt"), "x").unwrap();
		run_tree(&shared, dir.path(), &feed, watch);
	}

	/// As [`a_tree_stops_on_a_completed_read`], for a file's folder.
	#[test]
	fn files_stop_on_a_completed_read() {
		let dir = tempfile::tempdir().unwrap();
		let (_pump, feed) = Pump::start(Duration::ZERO, drop).unwrap();
		let port = Port::new().unwrap();
		let os = Rdcw {
			port:    port.0,
			watches: HashMap::new(),
			closing: HashMap::new(),
			next:    ROOT + 1,
		};
		let set = Mutex::new(FileSet::new(os, feed));
		let file = dir.path().join("new.txt");
		set.lock().add(&file);
		fs::write(&file, "x").unwrap();
		run_files(port.0, &set, &AtomicBool::new(true));
	}
}
