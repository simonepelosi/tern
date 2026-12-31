//! The filter's path index: every relative path under a root in one byte
//! buffer, built by a parallel, ignore-aware walk that streams its growth,
//! patched by the watcher, and scanned by [`Filter`].
//!
//! Storage is one `Vec<u8>` of `/`-separated relative paths back to back and
//! one `u32` per path (its start, with the directory and removed flags in the
//! top bits): a path costs its bytes plus 4. The name start isn't stored; it
//! is one `memrchr` away.

use std::{
	cmp::Ordering,
	collections::VecDeque,
	io, mem,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
	},
	thread,
	time::{Duration, Instant},
};

use flume::RecvTimeoutError;
use parking_lot::{Condvar, Mutex};
use stencil_thread::{Builder, Qos};

use crate::{matcher::PathMatcher, proto::Match, search::GlobFilter};

/// A start's flag: the path is a directory (or a symlink to one).
const DIR: u32 = 1 << 31;
/// A start's flag: the path was removed (a tombstone until compaction).
const DEAD: u32 = 1 << 30;
/// A start's offset bits.
const OFFSET: u32 = DEAD - 1;
/// A walker hands its batch to the collector after this many paths.
const FLUSH_PATHS: usize = 2048;
/// A walker hands its batch over at least this often while it has paths.
const FLUSH_EVERY: Duration = Duration::from_millis(10);
/// The most threads a walk lists folders on. On macOS, APFS directory reads
/// contend in the kernel past four threads (a 596 000-path tree: 1.2 s on 4,
/// 2.1 s on 8 with 4× the system time), so four it is there.
#[cfg(target_os = "macos")]
const WALK_THREADS: usize = 4;
/// The most threads a walk lists folders on.
#[cfg(not(target_os = "macos"))]
const WALK_THREADS: usize = 8;
/// Scans with at least this many candidates split across the pool.
const PARALLEL_MIN: usize = 16_384;
/// How often a walker polls the stop flags inside one folder, in entries.
const CANCEL_EVERY: usize = 1024;
/// Scan jobs take candidates in chunks this big (and poll the cancel flag
/// between them).
const SCAN_CHUNK: usize = 4096;

/// The most bytes of path text an index holds.
pub const MAX_BYTES: usize = OFFSET as usize;
/// The most paths a build indexes, whatever cap the caller asks for.
pub const MAX_PATHS: usize = 2_000_000;
/// How many best matches a [`Filter`] keeps by default.
pub const TOP: usize = 5_000;
/// How often a build reports its growth.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(20);

/// Relative paths under one root, in walk order, addressed by slot.
///
/// Slots are stable until [`compact`](Self::compact) (which bumps the
/// [`generation`](Self::generation)); appends never move them.
#[derive(Clone, Debug, Default)]
pub struct PathIndex {
	/// Every path's bytes, back to back.
	bytes:      Vec<u8>,
	/// Each slot's start in `bytes` with its [`DIR`]/[`DEAD`] flags.
	starts:     Vec<u32>,
	/// Removed slots not yet compacted away.
	dead:       usize,
	/// Bumps whenever slots are removed or renumbered.
	generation: u64,
}

impl PathIndex {
	/// An empty index.
	pub const fn new() -> Self {
		Self { bytes: Vec::new(), starts: Vec::new(), dead: 0, generation: 0 }
	}

	/// Number of slots, removed ones included.
	pub const fn len(&self) -> usize {
		self.starts.len()
	}

	/// Whether there are no slots.
	pub const fn is_empty(&self) -> bool {
		self.starts.is_empty()
	}

	/// Number of paths not removed.
	pub const fn live(&self) -> usize {
		self.starts.len() - self.dead
	}

	/// Slot `i`'s relative path (`/`-separated, no leading or trailing `/`).
	pub fn path(&self, i: usize) -> &[u8] {
		let start = (self.starts[i] & OFFSET) as usize;
		let end = self
			.starts
			.get(i + 1)
			.map_or(self.bytes.len(), |&s| (s & OFFSET) as usize);
		&self.bytes[start..end]
	}

	/// Whether slot `i` is a directory (a symlink to one counts).
	pub fn is_dir(&self, i: usize) -> bool {
		self.starts[i] & DIR != 0
	}

	/// Whether slot `i` was removed.
	pub fn is_removed(&self, i: usize) -> bool {
		self.starts[i] & DEAD != 0
	}

	/// Where slot `i`'s name (its last component) starts in its path.
	pub fn name_start(&self, i: usize) -> usize {
		memchr::memrchr(b'/', self.path(i)).map_or_default(|k| k + 1)
	}

	/// Bumps whenever slots are removed or renumbered; a [`Filter`] run
	/// against an older generation starts over.
	pub const fn generation(&self) -> u64 {
		self.generation
	}

	/// Heap bytes held.
	pub const fn mem_bytes(&self) -> usize {
		self.bytes.capacity() + self.starts.capacity() * 4
	}

	/// Appends `rel` (a new path; the index doesn't look for duplicates).
	/// False when the index is full ([`MAX_BYTES`]).
	pub fn insert(&mut self, rel: &[u8], is_dir: bool) -> bool {
		if self.bytes.len() + rel.len() > MAX_BYTES {
			return false;
		}
		self
			.starts
			.push(self.bytes.len() as u32 | if is_dir { DIR } else { 0 });
		self.bytes.extend_from_slice(rel);
		true
	}

	/// Removes `rel` and everything under it (every path when `rel` is
	/// empty); returns how many paths went. Compacts once removed slots
	/// outnumber live ones.
	pub fn remove_prefix(&mut self, rel: &[u8]) -> usize {
		let mut removed = 0;
		for i in 0..self.starts.len() {
			if self.is_removed(i) {
				continue;
			}
			let p = self.path(i);
			let under = rel.is_empty()
				|| (p.starts_with(rel) && (p.len() == rel.len() || p[rel.len()] == b'/'));
			if under {
				self.starts[i] |= DEAD;
				removed += 1;
			}
		}
		if removed > 0 {
			self.dead += removed;
			self.generation += 1;
			if self.dead * 2 > self.starts.len() {
				self.compact();
			}
		}
		removed
	}

	/// The live slot holding `rel`, by a linear scan.
	pub fn find(&self, rel: &[u8]) -> Option<usize> {
		(0..self.starts.len()).find(|&i| !self.is_removed(i) && self.path(i) == rel)
	}

	/// Drops removed slots, renumbering the rest (walk order kept).
	pub fn compact(&mut self) {
		if self.dead == 0 {
			return;
		}
		let (mut at, mut kept) = (0, 0);
		for i in 0..self.starts.len() {
			let s = self.starts[i];
			if s & DEAD != 0 {
				continue;
			}
			let start = (s & OFFSET) as usize;
			let end = self
				.starts
				.get(i + 1)
				.map_or(self.bytes.len(), |&e| (e & OFFSET) as usize);
			self.bytes.copy_within(start..end, at);
			self.starts[kept] = at as u32 | (s & DIR);
			at += end - start;
			kept += 1;
		}
		self.bytes.truncate(at);
		self.starts.truncate(kept);
		self.dead = 0;
		self.generation += 1;
	}

	/// Appends a walker's first `take` paths. False (nothing appended) when
	/// that would pass [`MAX_BYTES`].
	fn append(&mut self, batch: &Batch, take: usize) -> bool {
		let end = batch
			.starts
			.get(take)
			.map_or(batch.bytes.len(), |&s| (s & OFFSET) as usize);
		if self.bytes.len() + end > MAX_BYTES {
			return false;
		}
		let base = self.bytes.len() as u32;
		self.bytes.extend_from_slice(&batch.bytes[..end]);
		self
			.starts
			.extend(batch.starts[..take].iter().map(|&s| s + base));
		true
	}
}

/// What a build indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkOpts {
	/// Index dotfiles and descend dot-folders (`.git` never is).
	pub hidden:         bool,
	/// Index ignored paths too (the ignore predicate isn't consulted).
	pub search_ignored: bool,
	/// Stop after this many paths (at most [`MAX_PATHS`]).
	pub cap:            usize,
}

impl Default for WalkOpts {
	fn default() -> Self {
		Self { hidden: false, search_ignored: false, cap: MAX_PATHS }
	}
}

/// One walker thread's ignore predicate: `(relative path, is_dir)` →
/// ignored. Ignored folders are not descended.
pub type Ignore = Box<dyn FnMut(&[u8], bool) -> bool + Send>;

/// Makes each walker thread its own [`Ignore`].
pub type IgnoreFactory = dyn Fn() -> Ignore + Sync;

/// How a build ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildEnd {
	/// Every path was indexed.
	Complete,
	/// The cap was reached; the index holds the first `cap` paths found.
	Capped,
	/// The cancel flag was raised; the index is partial.
	Canceled,
}

/// A finished build.
#[derive(Debug)]
pub struct Built {
	/// The paths found.
	pub index: PathIndex,
	/// Why the walk stopped.
	pub end:   BuildEnd,
}

/// Indexes every path under `root`.
///
/// A breadth-first walk fanned out over up to eight threads (four on macOS,
/// where APFS directory reads contend past that): `.git` is skipped, dotfiles
/// unless `options.hidden`, paths `ignore` rejects unless
/// `options.search_ignored`; symlinks are indexed (as folders when they point
/// at one) but never descended. Entry kinds come from the directory listing,
/// so only symlinks (and file systems that don't report kinds) cost a `stat`.
///
/// `progress` runs on the calling thread about every [`PROGRESS_EVERY`] while
/// the walk runs (whether or not paths arrived) and once at the end when
/// paths arrived since, with the index so far (paths are only ever appended),
/// so the caller can match the new part and show results while indexing, or
/// answer its own messages. Raising `cancel` stops the walk soon after.
///
/// # Errors
/// When `root` can't be listed. Folders below it that can't be read are
/// skipped.
pub fn build(
	root: &Path,
	options: WalkOpts,
	ignore: Option<&IgnoreFactory>,
	cancel: &AtomicBool,
	progress: &mut dyn FnMut(&PathIndex),
) -> io::Result<Built> {
	let _build = tracing::debug_span!("index_build", root = %root.display()).entered();
	let started = Instant::now();
	drop(std::fs::read_dir(root)?);
	let threads = thread::available_parallelism()
		.map_or(1, |n| n.get())
		.min(WALK_THREADS);
	let cap = options.cap.min(MAX_PATHS);
	let shared = Shared {
		queue: Mutex::new(Queue { dirs: VecDeque::from([Vec::new()]), busy: 0 }),
		wake: Condvar::new(),
		stop: AtomicBool::new(false),
		cancel,
		spare: Mutex::new(Vec::new()),
	};
	let mut index = PathIndex::new();
	let mut end = BuildEnd::Complete;
	let mut shown = 0;
	let spawned = thread::scope(|s| {
		let (tx, rx) = flume::unbounded::<Batch>();
		let mut spawned = Ok(());
		for _ in 0..threads {
			let tx = tx.clone();
			let shared = &shared;
			// Walkers block on directory reads and on each other's folders:
			// dedicated threads, not the pool.
			let worker = Builder::new("files-index", Qos::User).spawn_scoped(s, move || {
				let ignore = if options.search_ignored {
					None
				} else {
					ignore.map(|f| f())
				};
				Walker::new(shared, root, options, ignore, tx).run();
			});
			if let Err(e) = worker {
				spawned = Err(e);
				shared.stop.store(true, Relaxed);
				break;
			}
		}
		drop(tx);
		let mut last = Instant::now();
		loop {
			match rx.recv_timeout(PROGRESS_EVERY.saturating_sub(last.elapsed())) {
				Ok(mut batch) => {
					if end == BuildEnd::Complete && spawned.is_ok() {
						let take = batch.starts.len().min(cap - index.len());
						if !index.append(&batch, take) || take < batch.starts.len() {
							end = BuildEnd::Capped;
							shared.stop.store(true, Relaxed);
						}
					}
					batch.bytes.clear();
					batch.starts.clear();
					let mut spare = shared.spare.lock();
					if spare.len() < threads * 2 {
						spare.push(batch);
					}
				},
				Err(RecvTimeoutError::Timeout) => {},
				Err(_) => break,
			}
			if cancel.load(Relaxed) {
				end = BuildEnd::Canceled;
			} else if last.elapsed() >= PROGRESS_EVERY {
				progress(&index);
				shown = index.len();
				last = Instant::now();
			}
		}
		spawned
	});
	spawned?;
	index.bytes.shrink_to_fit();
	index.starts.shrink_to_fit();
	if cancel.load(Relaxed) {
		end = BuildEnd::Canceled;
	} else if index.len() > shown {
		progress(&index);
	}
	tracing::debug!(paths = index.len(), elapsed = ?started.elapsed(), "index built");
	Ok(Built { index, end })
}

/// A walker's paths on their way to the collector.
#[derive(Debug, Default)]
struct Batch {
	/// Path bytes, back to back.
	bytes:  Vec<u8>,
	/// Each path's start in `bytes`, with [`DIR`].
	starts: Vec<u32>,
}

/// Folders still to list.
#[derive(Debug)]
struct Queue {
	/// Relative paths of folders waiting, breadth first.
	dirs: VecDeque<Vec<u8>>,
	/// Walkers listing a folder right now (and so maybe about to queue more).
	busy: usize,
}

/// State the walkers and the collector share.
struct Shared<'a> {
	/// The folder queue.
	queue:  Mutex<Queue>,
	/// Signalled when folders are queued or the walk ends.
	wake:   Condvar,
	/// Raised by the collector at the cap.
	stop:   AtomicBool,
	/// The caller's cancel flag.
	cancel: &'a AtomicBool,
	/// Emptied batches for walkers to refill.
	spare:  Mutex<Vec<Batch>>,
}

impl Shared<'_> {
	/// Whether walkers should stop.
	fn stopped(&self) -> bool {
		self.stop.load(Relaxed) || self.cancel.load(Relaxed)
	}
}

/// One walker thread.
struct Walker<'a, 's> {
	/// The shared queue and flags.
	shared:  &'a Shared<'s>,
	/// The root.
	root:    &'a Path,
	/// What to index.
	options: WalkOpts,
	/// This thread's ignore predicate.
	ignore:  Option<Ignore>,
	/// Where batches go.
	tx:      flume::Sender<Batch>,
	/// Paths not yet handed over.
	batch:   Batch,
	/// When the last batch was handed over.
	flushed: Instant,
	/// Folders found in the folder being listed.
	subdirs: Vec<Vec<u8>>,
	/// Listed folders' buffers, reused for the next ones found.
	pool:    Vec<Vec<u8>>,
	/// The folder being listed, absolute and NUL-terminated.
	#[cfg(unix)]
	abs:     Vec<u8>,
	/// A child's absolute NUL-terminated path, for `stat`.
	#[cfg(unix)]
	child:   Vec<u8>,
}

impl<'a, 's> Walker<'a, 's> {
	/// A walker over `root`.
	fn new(
		shared: &'a Shared<'s>,
		root: &'a Path,
		options: WalkOpts,
		ignore: Option<Ignore>,
		tx: flume::Sender<Batch>,
	) -> Self {
		Self {
			shared,
			root,
			options,
			ignore,
			tx,
			batch: Batch::default(),
			flushed: Instant::now(),
			subdirs: Vec::new(),
			pool: Vec::new(),
			#[cfg(unix)]
			abs: Vec::new(),
			#[cfg(unix)]
			child: Vec::new(),
		}
	}

	/// Lists folders until the queue drains or the walk stops.
	fn run(mut self) {
		tracing::debug!("index walker started");
		while let Some(dir) = self.next_dir() {
			self.list(&dir);
			if self.pool.len() < 64 {
				self.pool.push(dir);
			}
			{
				let mut q = self.shared.queue.lock();
				let queued = !self.subdirs.is_empty();
				q.dirs.extend(self.subdirs.drain(..));
				q.busy -= 1;
				if queued || q.busy == 0 {
					self.shared.wake.notify_all();
				}
			}
			if self.batch.starts.len() >= FLUSH_PATHS || self.flushed.elapsed() >= FLUSH_EVERY {
				self.flush();
			}
		}
		tracing::debug!("index walker done");
	}

	/// The next folder to list, or `None` when the walk is over.
	fn next_dir(&mut self) -> Option<Vec<u8>> {
		let mut q = self.shared.queue.lock();
		loop {
			if self.shared.stopped() {
				return None;
			}
			if let Some(dir) = q.dirs.pop_front() {
				q.busy += 1;
				return Some(dir);
			}
			self.flush();
			if q.busy == 0 {
				self.shared.wake.notify_all();
				return None;
			}
			// A timed wait also notices cancellation without a signal.
			self.shared.wake.wait_for(&mut q, Duration::from_millis(5));
		}
	}

	/// Hands the pending paths to the collector.
	fn flush(&mut self) {
		if self.batch.starts.is_empty() {
			return;
		}
		let next = self.shared.spare.lock().pop().unwrap_or_default();
		// The collector only hangs up after every walker is gone.
		let _ = self.tx.send(mem::replace(&mut self.batch, next));
		self.flushed = Instant::now();
	}

	/// Whether an entry named `name` is skipped before looking at its kind.
	fn skipped(&self, name: &[u8]) -> bool {
		name == b".git" || (!self.options.hidden && name.first() == Some(&b'.'))
	}

	/// Records entry `name` of folder `dir` unless it's ignored, queueing it
	/// when it's a folder to descend.
	fn push(&mut self, dir: &[u8], name: &[u8], is_dir: bool, descend: bool) {
		let start = self.batch.bytes.len();
		if !dir.is_empty() {
			self.batch.bytes.extend_from_slice(dir);
			self.batch.bytes.push(b'/');
		}
		self.batch.bytes.extend_from_slice(name);
		if let Some(ignored) = &mut self.ignore
			&& ignored(&self.batch.bytes[start..], is_dir)
		{
			self.batch.bytes.truncate(start);
			return;
		}
		self
			.batch
			.starts
			.push(start as u32 | if is_dir { DIR } else { 0 });
		if descend {
			let mut sub = self.pool.pop().unwrap_or_default();
			sub.clear();
			sub.extend_from_slice(&self.batch.bytes[start..]);
			self.subdirs.push(sub);
		}
		// A huge folder streams out while it is still being listed.
		if self.batch.starts.len() >= FLUSH_PATHS {
			self.flush();
		}
	}

	/// Lists folder `dir` (relative) with `opendir`/`readdir`: kinds from
	/// `d_type`, a `stat` only for symlinks and unknown kinds.
	#[cfg(unix)]
	fn list(&mut self, dir: &[u8]) {
		use std::os::unix::ffi::OsStrExt;

		let _list = tracing::trace_span!("list_dir").entered();
		self.abs.clear();
		self.abs.extend_from_slice(self.root.as_os_str().as_bytes());
		if !dir.is_empty() {
			self.abs.push(b'/');
			self.abs.extend_from_slice(dir);
		}
		let base = self.abs.len();
		self.abs.push(0);
		let Some(mut stream) = sys::Dir::open(&self.abs) else {
			return;
		};
		let mut seen = 0_usize;
		while let Some((name, kind)) = stream.next() {
			seen += 1;
			if seen.is_multiple_of(CANCEL_EVERY) && self.shared.stopped() {
				return;
			}
			if self.skipped(name) {
				continue;
			}
			let (is_dir, descend) = match kind {
				sys::Kind::Dir => (true, true),
				sys::Kind::File => (false, false),
				sys::Kind::Link => (self.stat(base, name, true).is_some_and(sys::is_dir), false),
				sys::Kind::Unknown => match self.stat(base, name, false) {
					Some(m) if sys::is_dir(m) => (true, true),
					Some(m) if sys::is_link(m) => {
						(self.stat(base, name, true).is_some_and(sys::is_dir), false)
					},
					_ => (false, false),
				},
			};
			self.push(dir, name, is_dir, descend);
		}
	}

	/// The mode of child `name` of the folder in `abs[..base]`, following a
	/// symlink when `follow`.
	#[cfg(unix)]
	fn stat(&mut self, base: usize, name: &[u8], follow: bool) -> Option<libc::mode_t> {
		self.child.clear();
		self.child.extend_from_slice(&self.abs[..base]);
		self.child.push(b'/');
		self.child.extend_from_slice(name);
		self.child.push(0);
		sys::mode(&self.child, follow)
	}

	/// Lists folder `dir` (relative) through `std::fs::read_dir`, whose
	/// entries carry their kind (`FindFirstFileEx` data on Windows).
	#[cfg(not(unix))]
	fn list(&mut self, dir: &[u8]) {
		let _list = tracing::trace_span!("list_dir").entered();
		let Ok(entries) = std::fs::read_dir(crate::proto::join(self.root, dir)) else {
			return;
		};
		for (seen, entry) in entries.flatten().enumerate() {
			if (seen + 1).is_multiple_of(CANCEL_EVERY) && self.shared.stopped() {
				return;
			}
			let name = entry.file_name();
			let name = name.to_string_lossy();
			let name = name.as_bytes();
			if self.skipped(name) {
				continue;
			}
			let Ok(kind) = entry.file_type() else {
				continue;
			};
			let (is_dir, descend) = if kind.is_symlink() {
				(std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()), false)
			} else {
				(kind.is_dir(), kind.is_dir())
			};
			self.push(dir, name, is_dir, descend);
		}
	}
}

/// `opendir`/`readdir`/`stat` without per-entry allocation.
#[cfg(unix)]
mod sys {
	use std::{ffi::CStr, mem::MaybeUninit, ptr::NonNull};

	/// What `d_type` says an entry is.
	pub enum Kind {
		/// A directory.
		Dir,
		/// A regular file or anything else that isn't a folder.
		File,
		/// A symbolic link.
		Link,
		/// The file system didn't say.
		Unknown,
	}

	/// An open directory stream.
	pub struct Dir(NonNull<libc::DIR>);

	impl Dir {
		/// Opens the directory at `path`, which ends in its only NUL.
		pub fn open(path: &[u8]) -> Option<Self> {
			debug_assert_eq!(path.last(), Some(&0));
			// SAFETY: `path` is NUL-terminated; names hold no interior NUL.
			NonNull::new(unsafe { libc::opendir(path.as_ptr().cast()) }).map(Self)
		}

		/// The next entry's name and kind (`.` and `..` skipped); the name
		/// lives until the next call.
		pub fn next(&mut self) -> Option<(&[u8], Kind)> {
			loop {
				// SAFETY: the stream is open and owned by `self`.
				let entry = unsafe { libc::readdir(self.0.as_ptr()) };
				if entry.is_null() {
					return None;
				}
				// SAFETY: `readdir` returned an entry that stays valid until the
				// next `readdir`/`closedir` on this stream, both of which need
				// `&mut self`; `d_name` is NUL-terminated.
				let (name, kind) =
					unsafe { (CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes(), (*entry).d_type) };
				if name == b"." || name == b".." {
					continue;
				}
				let kind = match kind {
					libc::DT_DIR => Kind::Dir,
					libc::DT_LNK => Kind::Link,
					libc::DT_UNKNOWN => Kind::Unknown,
					_ => Kind::File,
				};
				return Some((name, kind));
			}
		}
	}

	impl Drop for Dir {
		fn drop(&mut self) {
			// SAFETY: the stream is open and closed only here.
			unsafe { libc::closedir(self.0.as_ptr()) };
		}
	}

	/// The mode of `path` (NUL-terminated), following a symlink when `follow`.
	pub fn mode(path: &[u8], follow: bool) -> Option<libc::mode_t> {
		debug_assert_eq!(path.last(), Some(&0));
		let mut st = MaybeUninit::<libc::stat>::uninit();
		let p = path.as_ptr().cast();
		// SAFETY: `path` is NUL-terminated and `st` is writable for a `stat`.
		let r = unsafe {
			if follow {
				libc::stat(p, st.as_mut_ptr())
			} else {
				libc::lstat(p, st.as_mut_ptr())
			}
		};
		// SAFETY: a zero return filled `st`.
		(r == 0).then(|| unsafe { st.assume_init() }.st_mode)
	}

	/// Whether `mode` is a directory's.
	pub const fn is_dir(mode: libc::mode_t) -> bool {
		mode & libc::S_IFMT == libc::S_IFDIR
	}

	/// Whether `mode` is a symlink's.
	pub const fn is_link(mode: libc::mode_t) -> bool {
		mode & libc::S_IFMT == libc::S_IFLNK
	}
}

/// One filter match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
	/// The path's slot in the index.
	pub index: u32,
	/// Its [`PathMatcher`] score; higher is better.
	pub score: i32,
}

/// A query run against a [`PathIndex`]: the best matches (score descending,
/// then tree order: `/` sorts before every other byte) and the total count.
///
/// Incremental: a query that extends the previous one (starts with it)
/// rescans only the previous matches; [`extend`](Self::extend) matches the
/// paths appended since the last scan. Big scans split across threads.
#[derive(Debug)]
pub struct Filter {
	/// One matcher per scan thread; the first also answers `positions`.
	matchers:   Vec<PathMatcher>,
	/// Per-thread results, reused.
	parts:      Vec<Part>,
	/// The current tree exclusion patterns and their compiled filter.
	exclude:    Vec<String>,
	exclusions: Option<GlobFilter>,
	/// Every matching slot, ascending, over `0..scanned`.
	hits:       Vec<u32>,
	/// The previous query's hits while rescanning them (a reused buffer).
	spare:      Vec<u32>,
	/// The best `limit` hits, unordered.
	top:        Vec<Hit>,
	/// `top`, best first.
	ranked:     Vec<Hit>,
	/// Slots scanned so far.
	scanned:    usize,
	/// The index generation `hits` belong to.
	generation: u64,
	/// Whether `hits` are complete for the query (an extension may use them).
	base:       bool,
	/// How many best hits to keep.
	limit:      usize,
}

/// One scan thread's share.
#[derive(Debug, Default)]
struct Part {
	/// Matching slots, ascending.
	hits:  Vec<u32>,
	/// Its best hits, as a heap whose root is the worst of them.
	top:   Vec<Hit>,
	/// How the scan went.
	state: PartState,
}

/// Where one part's scan got to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PartState {
	/// Took no chunk (its thread couldn't start or found none left).
	#[default]
	Pending,
	/// Scanned every candidate.
	Done,
	/// Stopped by the cancel flag.
	Canceled,
}

/// Slots to scan.
#[derive(Clone, Copy, Debug)]
enum Cands<'a> {
	/// These slots (the previous query's hits).
	List(&'a [u32]),
	/// A slot range.
	Range(usize, usize),
}

impl Cands<'_> {
	/// Number of candidates.
	const fn len(&self) -> usize {
		match self {
			Self::List(l) => l.len(),
			Self::Range(a, b) => *b - *a,
		}
	}

	/// Candidates `from..to` of these.
	fn slice(&self, from: usize, to: usize) -> Self {
		match *self {
			Self::List(l) => Self::List(&l[from..to]),
			Self::Range(a, _) => Self::Range(a + from, a + to),
		}
	}
}

impl Default for Filter {
	fn default() -> Self {
		Self::new(TOP)
	}
}

impl Filter {
	/// A filter keeping the best `limit` matches.
	pub fn new(limit: usize) -> Self {
		let threads = thread::available_parallelism()
			.map_or(1, |n| n.get())
			.min(8);
		Self {
			matchers: vec![PathMatcher::default(); threads],
			parts: (0..threads).map(|_| Part::default()).collect(),
			exclude: Vec::new(),
			exclusions: None,
			hits: Vec::new(),
			spare: Vec::new(),
			top: Vec::new(),
			ranked: Vec::new(),
			scanned: 0,
			generation: 0,
			base: false,
			limit,
		}
	}

	/// The current query.
	pub fn query(&self) -> &str {
		self.matchers[0].query()
	}

	/// The best matches, best first (removed paths are dropped by the next
	/// run after the index's generation changes).
	pub fn results(&self) -> &[Hit] {
		&self.ranked
	}

	/// How many paths match in all.
	pub const fn total(&self) -> usize {
		self.hits.len()
	}

	/// Slots scanned so far (the index length at the last run or extend).
	pub const fn scanned(&self) -> usize {
		self.scanned
	}

	/// Highlight offsets of `path` under the current query
	/// ([`PathMatcher::positions`]).
	pub fn positions(&mut self, path: &[u8], out: &mut Vec<u32>) -> Option<i32> {
		self.matchers[0].positions(path, out)
	}

	/// Forgets the query and every result.
	pub fn clear(&mut self) {
		for m in &mut self.matchers {
			m.set_query("");
		}
		self.reset();
	}

	/// Updates the tree exclusions, discarding the previous matches when they
	/// change.
	fn set_exclusions(&mut self, exclude: Vec<String>) {
		if self.exclude != exclude {
			self.exclusions = (!exclude.is_empty()).then(|| GlobFilter::tree_exclusions(&exclude));
			self.exclude = exclude;
			self.reset();
		}
	}

	/// Runs `query` over the whole index: over the previous matches only when
	/// it extends the previous query and the index generation is unchanged.
	/// An empty query matches nothing. False when `cancel` was raised (the
	/// filter is then empty and the next run starts fresh).
	pub fn run(&mut self, index: &PathIndex, query: &str, cancel: &AtomicBool) -> bool {
		let extends = self.base
			&& self.generation == index.generation()
			&& !self.matchers[0].is_empty()
			&& query.starts_with(self.matchers[0].query());
		for m in &mut self.matchers {
			m.set_query(query);
		}
		self.top.clear();
		self.ranked.clear();
		self.generation = index.generation();
		if self.matchers[0].is_empty() {
			self.hits.clear();
			self.scanned = index.len();
			self.base = false;
			return true;
		}
		let mut ok = true;
		if extends {
			let previous = mem::replace(&mut self.hits, mem::take(&mut self.spare));
			self.hits.clear();
			ok = self.scan(index, Cands::List(&previous), cancel);
			self.spare = previous;
		} else {
			self.hits.clear();
			self.scanned = 0;
		}
		ok = ok && self.scan(index, Cands::Range(self.scanned, index.len()), cancel);
		self.finish(index, ok)
	}

	/// Matches the paths appended to the index since the last scan (a full
	/// [`run`](Self::run) when its generation changed). False when `cancel`
	/// was raised.
	pub fn extend(&mut self, index: &PathIndex, cancel: &AtomicBool) -> bool {
		if self.matchers[0].is_empty() {
			self.scanned = index.len();
			return true;
		}
		if !self.base || self.generation != index.generation() {
			let query = self.matchers[0].query().to_owned();
			self.base = false;
			return self.run(index, &query, cancel);
		}
		let ok = self.scan(index, Cands::Range(self.scanned, index.len()), cancel);
		self.finish(index, ok)
	}

	/// Settles a scan: ranks the best hits, or empties everything when it was
	/// canceled.
	fn finish(&mut self, index: &PathIndex, ok: bool) -> bool {
		if !ok {
			self.reset();
			return false;
		}
		self.scanned = index.len();
		self.base = true;
		self.ranked.clear();
		self.ranked.extend_from_slice(&self.top);
		self.ranked.sort_unstable_by(|&a, &b| rank(a, b, index));
		true
	}

	/// Drops every result.
	fn reset(&mut self) {
		self.hits.clear();
		self.top.clear();
		self.ranked.clear();
		self.scanned = 0;
		self.base = false;
	}

	/// Scores `cands`, appending matches to `hits` and `top`. False when
	/// canceled.
	fn scan(&mut self, index: &PathIndex, cands: Cands, cancel: &AtomicBool) -> bool {
		let n = cands.len();
		if n == 0 {
			return true;
		}
		let parts = if n >= PARALLEL_MIN {
			self.matchers.len()
		} else {
			1
		};
		let next = AtomicUsize::new(0);
		let limit = self.limit;
		let exclusions = self.exclusions.as_ref();
		let work = &|m: &mut PathMatcher, part: &mut Part| {
			scan_part(m, index, cands, &next, part, limit, cancel, exclusions);
		};
		for part in &mut self.parts[..parts] {
			part.hits.clear();
			part.top.clear();
			part.state = PartState::Pending;
		}
		let mut pairs = self.matchers.iter_mut().zip(&mut self.parts).take(parts);
		if let Some((m, part)) = pairs.next() {
			stencil_thread::pool(Qos::User).scope(|s| {
				// Helper jobs take chunks alongside this one; chunks a helper
				// queued behind other work never gets to, the others take.
				for (m, part) in pairs {
					s.spawn(move |_| work(m, part));
				}
				work(m, part);
			});
		}
		let mut ok = true;
		for part in &mut self.parts[..parts] {
			ok &= part.state != PartState::Canceled;
			self.hits.extend_from_slice(&part.hits);
			self.top.extend_from_slice(&part.top);
		}
		if self.top.len() > limit {
			if let Some(last) = limit.checked_sub(1) {
				self
					.top
					.select_nth_unstable_by(last, |&a, &b| rank(a, b, index));
			}
			self.top.truncate(limit);
		}
		ok
	}
}

/// Scores one part's candidates.
fn scan_part(
	m: &mut PathMatcher,
	index: &PathIndex,
	cands: Cands,
	next: &AtomicUsize,
	part: &mut Part,
	limit: usize,
	cancel: &AtomicBool,
	exclusions: Option<&GlobFilter>,
) {
	let n = cands.len();
	loop {
		let from = next.fetch_add(SCAN_CHUNK, Relaxed);
		if from >= n {
			break;
		}
		if cancel.load(Relaxed) {
			part.state = PartState::Canceled;
			return;
		}
		let mut visit = |i: usize| {
			if index.is_removed(i) {
				return;
			}
			let path = index.path(i);
			if let Some(score) = m.score(path)
				&& !exclusions
					.is_some_and(|filter| filter.excludes_path(&String::from_utf8_lossy(path)))
			{
				part.hits.push(i as u32);
				push_top(&mut part.top, Hit { index: i as u32, score }, limit, index);
			}
		};
		match cands.slice(from, (from + SCAN_CHUNK).min(n)) {
			Cands::List(l) => l.iter().for_each(|&i| visit(i as usize)),
			Cands::Range(a, b) => (a..b).for_each(visit),
		}
	}
	part.state = PartState::Done;
}

/// Filter order: score descending, then tree order of the paths.
fn rank(a: Hit, b: Hit, index: &PathIndex) -> Ordering {
	b.score.cmp(&a.score).then_with(|| {
		let key = |c: u8| if c == b'/' { 0 } else { c };
		let (pa, pb) = (index.path(a.index as usize), index.path(b.index as usize));
		match pa.iter().zip(pb).position(|(x, y)| x != y) {
			Some(k) => key(pa[k]).cmp(&key(pb[k])),
			None => pa.len().cmp(&pb.len()),
		}
		.then(a.index.cmp(&b.index))
	})
}

/// Offers `h` to the bounded heap `top` (root = worst kept hit).
fn push_top(top: &mut Vec<Hit>, h: Hit, limit: usize, index: &PathIndex) {
	let before = |a: Hit, b: Hit| rank(a, b, index) == Ordering::Less;
	if top.len() < limit {
		top.push(h);
		let mut i = top.len() - 1;
		while i > 0 {
			let parent = (i - 1) / 2;
			if !before(top[parent], top[i]) {
				break;
			}
			top.swap(parent, i);
			i = parent;
		}
	} else if limit > 0 && before(h, top[0]) {
		top[0] = h;
		let mut i = 0;
		loop {
			let mut worst = i;
			for c in [2 * i + 1, 2 * i + 2] {
				if c < top.len() && before(top[worst], top[c]) {
					worst = c;
				}
			}
			if worst == i {
				break;
			}
			top.swap(i, worst);
			i = worst;
		}
	}
}

/// How often an [`Indexer`] re-emits a query's results while it builds.
const EMIT_EVERY: Duration = Duration::from_millis(50);

/// One emission of an [`Indexer`] query's results.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
	/// The query's generation, as given to [`Indexer::query`].
	pub generation: u32,
	/// The best matches, best first (at most [`TOP`]).
	pub items:      Vec<Match>,
	/// How many paths match in all.
	pub total:      u32,
	/// Paths indexed so far.
	pub indexed:    u32,
	/// The index is complete (built, patched) and these results cover it.
	pub done:       bool,
	/// Milliseconds the matching behind this emission took.
	pub ms:         f32,
}

/// What the owner tells the index thread.
enum Command {
	/// Run this query (empty: stop emitting).
	Query(u32, String, Vec<String>),
	/// A path appeared.
	Insert(Vec<u8>, bool),
	/// A path (and its subtree) went.
	Remove(Vec<u8>),
}

/// What the index thread reports back to its owner.
#[derive(Debug, Default)]
struct Stats {
	/// Live paths indexed.
	len:      AtomicUsize,
	/// Heap bytes the index holds.
	bytes:    AtomicUsize,
	/// The build stopped at its cap.
	capped:   AtomicBool,
	/// When the build finished.
	built_at: Mutex<Option<Instant>>,
	/// Raised on drop: stops the walk.
	cancel:   AtomicBool,
	/// Raised by a newer query (and on drop): stops the running match.
	stale:    AtomicBool,
}

/// The filter index of one root as a service.
///
/// A `files-index` thread builds
/// it (the walk's own threads fanned out under it), answers queries as it
/// grows and afterwards, and applies the watcher's patches. Dropping it
/// cancels the walk and joins the thread.
pub struct Indexer {
	/// Commands to the thread (taken on drop to hang up).
	tx:     Option<flume::Sender<Command>>,
	/// Shared counters and flags.
	stats:  Arc<Stats>,
	/// The thread.
	thread: Option<thread::JoinHandle<()>>,
}

impl Indexer {
	/// Starts building the index of `root` in the background; `emit` gets
	/// every query's results on the index thread.
	pub fn start(
		root: PathBuf,
		walk: WalkOpts,
		ignore: impl Fn() -> Ignore + Send + Sync + 'static,
		emit: impl Fn(Found) + Send + 'static,
	) -> Self {
		let (tx, rx) = flume::unbounded();
		let stats = Arc::new(Stats::default());
		let shared = Arc::clone(&stats);
		let spawned = Builder::new("files-index", Qos::User)
			.spawn(move || Service::new(emit, rx, shared).serve(&root, walk, &ignore));
		if let Err(error) = &spawned {
			tracing::error!(error = %error, "cannot spawn the index thread");
		}
		let thread = spawned.ok();
		if thread.is_none() {
			// No thread, no index: say so at once rather than never.
			*stats.built_at.lock() = Some(Instant::now());
		}
		Self { tx: Some(tx), stats, thread }
	}

	/// Runs `query` (empty: stop emitting) as generation `generation`: its
	/// results are emitted now over what is indexed so far and again as the
	/// index grows (about every 50 ms while building); the last one has
	/// `done`. Watcher patches re-emit the active query.
	pub fn query(&self, generation: u32, query: String, exclude: Vec<String>) {
		self.stats.stale.store(true, Relaxed);
		self.send(Command::Query(generation, query, exclude));
	}

	/// Adds a path the watcher found (not already indexed).
	pub fn insert(&self, rel: Vec<u8>, is_dir: bool) {
		self.send(Command::Insert(rel, is_dir));
	}

	/// Drops a path the watcher saw go, with everything under it.
	pub fn remove(&self, rel: Vec<u8>) {
		self.send(Command::Remove(rel));
	}

	/// When the build finished (for staleness), or `None` while building.
	pub fn built_at(&self) -> Option<Instant> {
		*self.stats.built_at.lock()
	}

	/// Paths indexed.
	pub fn len(&self) -> usize {
		self.stats.len.load(Relaxed)
	}

	/// Whether nothing is indexed (yet).
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// Heap bytes the index holds.
	pub fn bytes(&self) -> usize {
		self.stats.bytes.load(Relaxed)
	}

	/// Whether the build stopped at its cap.
	pub fn capped(&self) -> bool {
		self.stats.capped.load(Relaxed)
	}

	/// Queues `command` for the thread (dropped when it has gone).
	fn send(&self, command: Command) {
		if let Some(tx) = &self.tx {
			let _ = tx.send(command);
		}
	}
}

impl Drop for Indexer {
	fn drop(&mut self) {
		self.stats.cancel.store(true, Relaxed);
		self.stats.stale.store(true, Relaxed);
		self.tx = None;
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

impl std::fmt::Debug for Indexer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Indexer")
			.field("stats", &self.stats)
			.finish_non_exhaustive()
	}
}

/// The index thread's state.
struct Service {
	/// Where results go.
	emit:       Box<dyn Fn(Found) + Send>,
	/// Commands from the owner.
	rx:         flume::Receiver<Command>,
	/// Shared counters and flags.
	stats:      Arc<Stats>,
	/// The active query's matches.
	filter:     Filter,
	/// The active query (empty: none).
	query:      String,
	/// Its generation.
	generation: u32,
	/// The active query hasn't been run yet.
	fresh:      bool,
	/// The index changed since the last emission.
	changed:    bool,
	/// When results were last emitted.
	emitted:    Instant,
	/// Patches that arrived during the build, applied after it.
	pending:    Vec<Command>,
}

impl Service {
	/// A service reading `rx`.
	fn new(
		emit: impl Fn(Found) + Send + 'static,
		rx: flume::Receiver<Command>,
		stats: Arc<Stats>,
	) -> Self {
		Self {
			emit: Box::new(emit),
			rx,
			stats,
			filter: Filter::new(TOP),
			query: String::new(),
			generation: 0,
			fresh: false,
			changed: false,
			emitted: Instant::now(),
			pending: Vec::new(),
		}
	}

	/// Builds the index, then answers commands until the owner hangs up.
	fn serve(mut self, root: &Path, walk: WalkOpts, ignore: &IgnoreFactory) {
		tracing::debug!(root = %root.display(), "index thread started");
		let cancel = &Arc::clone(&self.stats);
		let built = build(root, walk, Some(ignore), &cancel.cancel, &mut |index| {
			self.publish(index);
			while let Ok(command) = self.rx.try_recv() {
				match command {
					Command::Query(generation, query, exclude) => {
						self.set_query(generation, query, exclude);
					},
					patch => self.pending.push(patch),
				}
			}
			if !self.query.is_empty() && (self.fresh || self.emitted.elapsed() >= EMIT_EVERY) {
				self.answer(index, false);
			}
		});
		if self.stats.cancel.load(Relaxed) {
			tracing::debug!("index thread done");
			return;
		}
		let mut index = match built {
			Ok(built) => {
				self
					.stats
					.capped
					.store(built.end == BuildEnd::Capped, Relaxed);
				built.index
			},
			Err(error) => {
				tracing::warn!(root = %root.display(), error = %error, "cannot index the root");
				PathIndex::new()
			},
		};
		for patch in mem::take(&mut self.pending) {
			self.apply(&mut index, patch);
		}
		*self.stats.built_at.lock() = Some(Instant::now());
		self.publish(&index);
		self.changed = true;
		loop {
			if !self.query.is_empty() && (self.fresh || self.changed) {
				self.answer(&index, true);
			}
			let Ok(command) = self.rx.recv() else {
				tracing::debug!("index thread done");
				return;
			};
			self.apply(&mut index, command);
			while let Ok(command) = self.rx.try_recv() {
				self.apply(&mut index, command);
			}
			self.publish(&index);
		}
	}

	/// Makes `query` the active one.
	fn set_query(&mut self, generation: u32, query: String, exclude: Vec<String>) {
		self.generation = generation;
		self.query = query;
		self.fresh = true;
		self.filter.set_exclusions(exclude);
		if self.query.is_empty() {
			self.filter.clear();
		}
	}

	/// Applies one command to the built index.
	fn apply(&mut self, index: &mut PathIndex, command: Command) {
		match command {
			Command::Query(generation, query, exclude) => self.set_query(generation, query, exclude),
			Command::Insert(rel, is_dir) => {
				if index.find(&rel).is_none() && index.insert(&rel, is_dir) {
					self.changed = true;
				}
			},
			Command::Remove(rel) => self.changed |= index.remove_prefix(&rel) > 0,
		}
	}

	/// Shares the index's size.
	fn publish(&self, index: &PathIndex) {
		self.stats.len.store(index.live(), Relaxed);
		self.stats.bytes.store(index.mem_bytes(), Relaxed);
	}

	/// Matches the active query (fully when fresh, else what was appended or
	/// changed) and emits the results, unless a newer query stopped it.
	fn answer(&mut self, index: &PathIndex, done: bool) {
		self.stats.stale.store(false, Relaxed);
		let started = Instant::now();
		let ok = if self.fresh {
			self.filter.run(index, &self.query, &self.stats.stale)
		} else {
			self.filter.extend(index, &self.stats.stale)
		};
		if !ok {
			return;
		}
		self.fresh = false;
		self.changed = false;
		let items = self
			.filter
			.results()
			.iter()
			.map(|h| Match {
				path:  index.path(h.index as usize).to_vec(),
				dir:   index.is_dir(h.index as usize),
				score: h.score,
			})
			.collect();
		(self.emit)(Found {
			generation: self.generation,
			items,
			total: self.filter.total() as u32,
			indexed: index.live() as u32,
			done,
			ms: started.elapsed().as_secs_f32() * 1000.0,
		});
		self.emitted = Instant::now();
	}
}

#[cfg(test)]
mod tests {
	use std::{collections::BTreeSet, fmt::Write, fs};

	use super::*;

	/// A small tree covering every walk rule.
	fn fixture() -> tempfile::TempDir {
		let dir = tempfile::tempdir().expect("tempdir");
		let root = dir.path();
		for d in ["src/view", ".hidden", ".git/objects", "target/debug", "loop"] {
			fs::create_dir_all(root.join(d)).expect("mkdir");
		}
		for f in [
			"Cargo.toml",
			"src/main.rs",
			"src/view/files.rs",
			".env",
			".hidden/x.rs",
			".git/HEAD",
			".git/objects/a",
			"target/debug/app",
			"notes.log",
		] {
			fs::write(root.join(f), b"x").expect("write");
		}
		#[cfg(unix)]
		{
			std::os::unix::fs::symlink(root.join("src"), root.join("link")).expect("symlink");
			std::os::unix::fs::symlink("../loop", root.join("loop/self")).expect("symlink");
			std::os::unix::fs::symlink("missing", root.join("dangling")).expect("symlink");
		}
		dir
	}

	fn ignore() -> Ignore {
		Box::new(|rel: &[u8], dir: bool| (dir && rel == b"target") || rel.ends_with(b".log"))
	}

	fn walk(root: &Path, opts: WalkOpts) -> (BTreeSet<(String, bool)>, BuildEnd) {
		let factory: &IgnoreFactory = &ignore;
		let built =
			build(root, opts, Some(factory), &AtomicBool::new(false), &mut |_| {}).expect("build");
		let idx = &built.index;
		let set = (0..idx.len())
			.map(|i| (String::from_utf8_lossy(idx.path(i)).into_owned(), idx.is_dir(i)))
			.collect();
		(set, built.end)
	}

	fn set(items: &[(&str, bool)]) -> BTreeSet<(String, bool)> {
		items.iter().map(|&(p, d)| (p.to_owned(), d)).collect()
	}

	/// Paths every build of the fixture has.
	const BASE: [(&str, bool); 6] = [
		("Cargo.toml", false),
		("src", true),
		("src/main.rs", false),
		("src/view", true),
		("src/view/files.rs", false),
		("loop", true),
	];

	#[test]
	fn build_honors_hidden_ignore_git_and_symlinks() {
		let dir = fixture();
		// Symlinks are indexed (folders when they point at one), never descended.
		let links: &[(&str, bool)] = if cfg!(unix) {
			&[("link", true), ("loop/self", true), ("dangling", false)]
		} else {
			&[]
		};
		let base = &set(&BASE) | &set(links);
		assert_eq!(walk(dir.path(), WalkOpts::default()), (base.clone(), BuildEnd::Complete));

		let mut hidden = base.clone();
		hidden.extend(set(&[(".env", false), (".hidden", true), (".hidden/x.rs", false)]));
		let opts = WalkOpts { hidden: true, ..WalkOpts::default() };
		assert_eq!(walk(dir.path(), opts).0, hidden);

		let mut ignored = base;
		ignored.extend(set(&[
			("target", true),
			("target/debug", true),
			("target/debug/app", false),
			("notes.log", false),
		]));
		let opts = WalkOpts { search_ignored: true, ..WalkOpts::default() };
		assert_eq!(walk(dir.path(), opts).0, ignored);
	}

	#[test]
	fn build_stops_at_the_cap_and_on_cancel() {
		let dir = fixture();
		let (paths, end) = walk(dir.path(), WalkOpts { cap: 3, ..WalkOpts::default() });
		assert_eq!((paths.len(), end), (3, BuildEnd::Capped));

		let built = build(dir.path(), WalkOpts::default(), None, &AtomicBool::new(true), &mut |_| {})
			.expect("build");
		assert_eq!(built.end, BuildEnd::Canceled);
		assert!(
			build(
				&dir.path().join("nope"),
				WalkOpts::default(),
				None,
				&AtomicBool::new(false),
				&mut |_| {}
			)
			.is_err()
		);
	}

	#[test]
	fn build_progress_sees_every_path_by_the_end() {
		let dir = fixture();
		let mut seen = Vec::new();
		let built = build(dir.path(), WalkOpts::default(), None, &AtomicBool::new(false), &mut |i| {
			seen.push(i.len());
		})
		.expect("build");
		assert!(seen.is_sorted());
		assert_eq!(seen.last(), Some(&built.index.len()));
	}

	fn index_of(paths: &[&str]) -> PathIndex {
		let mut idx = PathIndex::new();
		for p in paths {
			assert!(idx.insert(p.as_bytes(), !p.contains('.')));
		}
		idx
	}

	fn live(idx: &PathIndex) -> Vec<&str> {
		(0..idx.len())
			.filter(|&i| !idx.is_removed(i))
			.map(|i| std::str::from_utf8(idx.path(i)).expect("utf8"))
			.collect()
	}

	#[test]
	fn remove_prefix_drops_a_subtree_only() {
		let mut idx =
			index_of(&["src", "src/a.rs", "src/b/c.rs", "src2", "src2/d.rs", "x/src/e.rs", "y.rs"]);
		let g = idx.generation();
		assert_eq!(idx.remove_prefix(b"src"), 3);
		assert!(idx.generation() > g);
		assert_eq!(live(&idx), ["src2", "src2/d.rs", "x/src/e.rs", "y.rs"]);
		assert_eq!(idx.remove_prefix(b"src"), 0);
		// A majority removed compacts: slots renumber, paths and kinds survive.
		assert_eq!(idx.remove_prefix(b"src2"), 2);
		assert_eq!(idx.len(), 2);
		assert_eq!(live(&idx), ["x/src/e.rs", "y.rs"]);
		assert!(!idx.is_dir(0) && idx.name_start(0) == 6);
		assert_eq!(idx.remove_prefix(b""), 2);
		assert_eq!(idx.live(), 0);
	}

	/// A deterministic synthetic tree of `n` paths.
	fn synthetic(n: usize, seed: u64) -> Vec<String> {
		const WORDS: [&str; 16] = [
			"cargo", "crates", "view", "files", "rename", "model", "src", "tern", "carousel",
			"garage", "index", "matcher", "Card", "graph", "tests", "ui",
		];
		let mut x = seed;
		let mut next = move || {
			x ^= x << 13;
			x ^= x >> 7;
			x ^= x << 17;
			x as usize
		};
		(0..n)
			.map(|i| {
				let depth = 1 + next() % 4;
				let mut p = String::new();
				for _ in 0..depth {
					p.push_str(WORDS[next() % WORDS.len()]);
					p.push(['/', '_', '-', '/'][next() % 4]);
				}
				let _ = write!(p, "{}{i}.rs", WORDS[next() % WORDS.len()]);
				p
			})
			.collect()
	}

	fn fresh(idx: &PathIndex, q: &str, limit: usize) -> (Vec<Hit>, usize) {
		let mut f = Filter::new(limit);
		assert!(f.run(idx, q, &AtomicBool::new(false)));
		(f.results().to_vec(), f.total())
	}

	#[test]
	fn incremental_runs_equal_fresh_ones() {
		let paths = synthetic(60_000, 7);
		let mut idx = PathIndex::new();
		for p in &paths[..50_000] {
			idx.insert(p.as_bytes(), false);
		}
		let no = AtomicBool::new(false);
		let mut f = Filter::new(300);
		for q in ["c", "ca", "car", "carg", "carg 1", "carg 12", "cxrg", "ma", "mat"] {
			assert!(f.run(&idx, q, &no));
			assert_eq!((f.results().to_vec(), f.total()), fresh(&idx, q, 300), "{q}");
			assert!(f.total() > 0, "{q}");
		}
		for p in &paths[50_000..] {
			idx.insert(p.as_bytes(), false);
		}
		assert!(f.extend(&idx, &no));
		assert_eq!((f.results().to_vec(), f.total()), fresh(&idx, "mat", 300));
		idx.remove_prefix(b"matcher");
		assert!(f.extend(&idx, &no));
		assert_eq!((f.results().to_vec(), f.total()), fresh(&idx, "mat", 300));
	}

	#[test]
	fn results_rank_by_score_then_tree_order() {
		let idx = index_of(&["b/xq.rs", "a/xq.rs", "a/b/xq.rs", "a.b/xq.rs", "zz.rs", "xq.rs"]);
		let (hits, total) = fresh(&idx, "xq", 10);
		assert_eq!(total, 5);
		let order: Vec<_> = hits.iter().map(|h| idx.path(h.index as usize)).collect();
		// Ties in tree order: a folder's contents before its `.`-suffixed
		// sibling.
		assert_eq!(order, [&b"xq.rs"[..], b"a/xq.rs", b"b/xq.rs", b"a/b/xq.rs", b"a.b/xq.rs"]);
		// The bounded heap keeps the best, whatever the scan order.
		let (top, total) = fresh(&idx, "xq", 2);
		assert_eq!((top, total), (hits[..2].to_vec(), 5));
		assert_eq!(fresh(&idx, "", 10), (vec![], 0));
	}

	#[test]
	fn exclusions_apply_before_the_match_limit_and_survive_incremental_scans() {
		let mut idx = PathIndex::new();
		for i in 0..=TOP {
			assert!(idx.insert(format!("tmp/{i}/needle.rs").as_bytes(), false));
		}
		let visible = b"long-visible-folder/needle.rs";
		let other = b"long-visible-folder/needful.rs";
		assert!(idx.insert(visible, false));
		assert!(idx.insert(other, false));
		let cancel = AtomicBool::new(false);
		let mut filter = Filter::default();
		assert!(filter.run(&idx, "need", &cancel));
		assert_eq!(filter.total(), TOP + 3);
		assert_eq!(filter.results().len(), TOP);
		assert!(
			filter
				.results()
				.iter()
				.all(|h| idx.path(h.index as usize).starts_with(b"tmp/"))
		);

		filter.set_exclusions(vec!["tmp/".into()]);
		assert!(filter.run(&idx, "need", &cancel));
		assert_eq!(filter.total(), 2);
		assert_eq!(filter.results().len(), 2);
		assert!(filter.run(&idx, "needle", &cancel));
		assert_eq!(filter.total(), 1);
		assert_eq!(idx.path(filter.results()[0].index as usize), visible);

		assert!(idx.insert(b"tmp/new/needle.rs", false));
		assert!(idx.insert(b"long-visible-folder/needle-new.rs", false));
		assert!(filter.extend(&idx, &cancel));
		assert_eq!(filter.total(), 2);
		assert_eq!(filter.results().len(), 2);
		assert_eq!(idx.path(filter.results()[0].index as usize), visible);

		filter.set_exclusions(vec!["long-visible-folder/".into()]);
		assert!(filter.run(&idx, "needle", &cancel));
		assert_eq!(filter.total(), TOP + 2);
		assert_eq!(filter.results().len(), TOP);

		filter.set_exclusions(Vec::new());
		assert!(filter.run(&idx, "needle visible", &cancel));
		assert_eq!(filter.total(), 2);
		assert_eq!(filter.results().len(), 2);
		assert_eq!(idx.path(filter.results()[0].index as usize), visible);
	}

	#[test]
	fn canceled_runs_leave_nothing_and_restart_fresh() {
		let paths = synthetic(40_000, 3);
		let mut idx = PathIndex::new();
		for p in &paths {
			idx.insert(p.as_bytes(), false);
		}
		let mut f = Filter::default();
		assert!(!f.run(&idx, "ca", &AtomicBool::new(true)));
		assert_eq!((f.results().len(), f.total()), (0, 0));
		assert!(f.run(&idx, "car", &AtomicBool::new(false)));
		assert_eq!((f.results().to_vec(), f.total()), fresh(&idx, "car", TOP));
	}

	#[test]
	fn indexer_streams_supersedes_and_patches() {
		let dir = fixture();
		let (tx, rx) = flume::unbounded();
		let indexer =
			Indexer::start(dir.path().to_path_buf(), WalkOpts::default(), ignore, move |found| {
				let _ = tx.send(found);
			});
		let wait_done = |generation: u32| loop {
			let found = rx.recv_timeout(Duration::from_secs(10)).expect("results");
			if found.done && found.generation == generation {
				return found;
			}
		};
		let names = |found: &Found| -> Vec<String> {
			found
				.items
				.iter()
				.map(|m| String::from_utf8_lossy(&m.path).into_owned())
				.collect()
		};
		indexer.query(1, "carg".into(), Vec::new());
		let found = wait_done(1);
		assert_eq!(names(&found), ["Cargo.toml"]);
		assert_eq!(found.indexed as usize, indexer.len());
		assert!(indexer.built_at().is_some() && indexer.bytes() > 0 && !indexer.capped());

		indexer.query(2, "zzz".into(), Vec::new());
		indexer.query(3, "rs".into(), Vec::new());
		let found = wait_done(3);
		assert_eq!(names(&found)[0], "src/main.rs");
		assert!(found.items.iter().all(|m| !m.dir));

		indexer.insert(b"src/new.rs".to_vec(), false);
		indexer.remove(b"src/view".to_vec());
		// The thread may answer between the two patches: wait for both.
		let patched = |found: &Found| {
			names(found).contains(&"src/new.rs".to_owned())
				&& !names(found).iter().any(|n| n.starts_with("src/view"))
		};
		while !patched(&wait_done(3)) {}

		indexer.query(4, String::new(), Vec::new());
		indexer.insert(b"other.rs".to_vec(), false);
		assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "an empty query emits nothing");
		drop(indexer);
	}

	/// Percentile `p` (0..=100) of `v` in milliseconds.
	fn pct(v: &mut [f64], p: usize) -> f64 {
		v.sort_by(f64::total_cmp);
		v[(v.len() - 1) * p / 100]
	}

	/// Builds a 500 000-file tree on disk and reports build time, first
	/// results, bytes per path and keystroke times
	/// (`cango test --release -p stencil-files --lib index::tests::perf --
	/// --ignored --nocapture`).
	#[test]
	#[ignore = "writes 500 000 files; run by hand for the numbers"]
	fn perf_500k() {
		let dir = tempfile::tempdir().expect("tempdir");
		let paths = synthetic(500_000, 11);
		let started = Instant::now();
		let root = dir.path();
		let dirs: BTreeSet<&str> = paths
			.iter()
			.filter_map(|p| p.rsplit_once('/').map(|(d, _)| d))
			.collect();
		for d in &dirs {
			fs::create_dir_all(root.join(d)).expect("mkdir");
		}
		thread::scope(|s| {
			for chunk in paths.chunks(paths.len() / 8 + 1) {
				Builder::new("files-test-create", Qos::User)
					.spawn_scoped(s, move || {
						for p in chunk {
							fs::File::create(root.join(p)).expect("create");
						}
					})
					.expect("spawn a file-creating thread");
			}
		});
		eprintln!("generated {} files in {:.1}s", paths.len(), started.elapsed().as_secs_f64());

		let mut built = None;
		for run in 0..3 {
			let started = Instant::now();
			let mut first = None;
			let b = build(root, WalkOpts::default(), None, &AtomicBool::new(false), &mut |i| {
				if first.is_none() && !i.is_empty() {
					first = Some((started.elapsed(), i.len()));
				}
			})
			.expect("build");
			let (first_at, first_len) = first.expect("progress");
			eprintln!(
				"build {run}: {} paths in {:.0} ms; first progress at {:.0} ms with {} paths",
				b.index.len(),
				started.elapsed().as_secs_f64() * 1e3,
				first_at.as_secs_f64() * 1e3,
				first_len
			);
			built = Some(b);
		}
		let idx = built.expect("built").index;
		let text: usize = (0..idx.len()).map(|i| idx.path(i).len()).sum();
		eprintln!(
			"{} B/path held ({} B/path of path text)",
			idx.mem_bytes() / idx.len(),
			text / idx.len()
		);

		let no = AtomicBool::new(false);
		let mut keys: Vec<Vec<f64>> = vec![Vec::new(); 6];
		let mut all = Vec::new();
		for _ in 0..20 {
			let mut f = Filter::default();
			for (k, q) in ["c", "ca", "car", "carg", "cag", "view fil"]
				.iter()
				.enumerate()
			{
				let t = Instant::now();
				assert!(f.run(&idx, q, &no));
				let ms = t.elapsed().as_secs_f64() * 1e3;
				keys[k].push(ms);
				all.push(ms);
				if keys[k].len() == 1 {
					eprintln!("{q:>8}: {} matches", f.total());
				}
			}
		}
		for (q, v) in ["c", "ca", "car", "carg", "cag (edit)", "view fil"]
			.iter()
			.zip(&mut keys)
		{
			eprintln!("{q:>12}: p50 {:.1} ms, p95 {:.1} ms", pct(v, 50), pct(v, 95));
		}
		eprintln!("all keystrokes: p50 {:.1} ms, p95 {:.1} ms", pct(&mut all, 50), pct(&mut all, 95));
	}
}
