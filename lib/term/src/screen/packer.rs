//! Packing scrollback pages off the thread that feeds the screen.
//!
//! Sealing a page ([`super::scrollback`]) hands its lines to one of
//! [`PACKERS`] packer threads, which packs them straight from their cells
//! ([`pack::encode_live_lines`]) and compresses them with [`Codec::Live`];
//! the page holds a [`Packed`] that waits for the bytes only when someone
//! needs them (reading, changing or saving the page). At most [`BACKLOG`]
//! pages wait for the packers: a page sealed while that many do packs in
//! place, on the thread feeding the screen, so output arriving faster than
//! the packers keep up shares its work instead of piling up unpacked lines
//! or sleeping until a job runs (a waiting thread yields, which macOS
//! deprioritizes). A page needed before its job started packs in place as
//! well, so nobody waits for a job queued behind others. Without threads
//! (wasm32), pages pack in place.
//!
//! The packers are threads of their own that sleep on a channel between
//! pages, not jobs on the shared pool ([`stencil_thread::pool`]): a pool
//! thread spins, yielding, for a while after every job before it sleeps,
//! and a job per page kept every thread of both of Tern's parsing processes
//! spinning while output streamed, which cost several cores and starved the
//! program writing the output.
//!
//! The job hands the packed lines' cell buffers back ([`Packed::poll`])
//! blanked, for the screen to take as rows scroll in instead of allocating.
//! Cells are plain data and a blank is all zeros, so blanking is a memory
//! fill; doing it in the job keeps it off the thread feeding the screen,
//! which measured faster than blanking there even though the screen's first
//! writes to a row then miss its cache.

use std::{
	cell::{OnceCell, RefCell},
	sync::Arc,
};
#[cfg(native)]
use std::{
	panic::{self, AssertUnwindSafe},
	sync::{
		LazyLock,
		atomic::{AtomicUsize, Ordering},
	},
};

use bytes::{Bytes, BytesMut};
use flume::Receiver;
#[cfg(native)]
use parking_lot::Condvar;
use parking_lot::Mutex;
#[cfg(native)]
use stencil_thread::{Builder, Qos};

use super::pack::{self, Codec, Corrupt, Writer};
use crate::cell::{Cell, Line};

/// The job's answer: the compressed bytes in a recycled staging `Vec<u8>`
/// (which [`Scrollback`] copies into its own sequential [`PageSlab`] on poll so
/// pages from different panes or threads never pin each other's slabs), whether
/// any cell in the page carried an OSC 8 hyperlink id (learned during encoding
/// on the packer thread), and the lines' blanked cell buffers
/// ([`Line::into_blank_buffer`]).
type Done = (Vec<u8>, bool, Vec<Buffer>);

/// A cell buffer and how many of its cells may not be blank.
pub(super) type Buffer = (Vec<Cell>, usize);

/// Pages waiting for the packers at most; sealing one more packs it in place.
/// Kept tight so in-flight unpacked `Line` buffers stay bounded in peak RSS
/// (fewer 3 KiB xzone slots dirtied during bursts).
#[cfg(native)]
const BACKLOG: usize = 4;

/// Packer threads per process: on gitlog output, one fell behind the screen
/// and more than two cost CPU without finishing sooner.
#[cfg(native)]
const PACKERS: usize = 2;

/// Starting slab size for a small scrollback; doubles up to an adaptive ceiling
/// (`SLAB_MIN_BYTES..=SLAB_MAX_BYTES`) matched to the scrollback's typical page
/// size so compressible streams (`gitlog`, `logseq`, `repeat`) fit cleanly in
/// one 4 MiB xzone segment with smaller 64 KiB slabs while dense pages (`utf8`,
/// `ascii`) use 256 KiB slabs with minimal tail slack.
const SLAB_MIN_BYTES: usize = 16 * 1024;
const SLAB_MAX_BYTES: usize = 256 * 1024;

/// Per-`Scrollback` bump-allocated slab that splits off shared immutable
/// [`Bytes`] slices in strict FIFO page order and recycles evicted slabs.
///
/// Because each `Scrollback` owns its own `PageSlab`:
/// 1. Pages from different panes never share a slab (closing pane A releases
///    100% of its memory immediately, never pinned by pane B).
/// 2. Pages sealed in order land contiguously regardless of which packer thread
///    compressed them, so FIFO eviction returns whole slabs cleanly.
/// 3. When the oldest page of a slab is evicted (`recycle`), the backing 256
///    KiB buffer has refcount 1 and is reclaimed in-place
///    (`Bytes::try_into_mut` + `try_reclaim`), eliminating steady-state
///    `malloc`/`free` churn and macOS xzone 4 MiB segment fragmentation.
#[derive(Debug, Default)]
pub(super) struct PageSlab {
	buf:       BytesMut,
	/// Up to 2 evicted slabs waiting for immediate reuse on wrap.
	spares:    Vec<BytesMut>,
	next_size: usize,
	/// Target ceiling for this scrollback's slabs (`16 KiB..=256 KiB`).
	cap_size:  usize,
}

impl Clone for PageSlab {
	fn clone(&self) -> Self {
		// Cloned scrollbacks start a fresh slab for future appends; existing
		// pages already share their immutable `Bytes`.
		Self::default()
	}
}

impl PageSlab {
	/// Allocates a [`Bytes`] slice holding `data` inside this scrollback's slab.
	pub(super) fn alloc(&mut self, data: &[u8]) -> Bytes {
		if self.buf.capacity() < data.len() {
			// Target ~32 pages per slab (power of two in 64 KiB..=256 KiB for
			// steady-state, or 16 KiB..=32 KiB for tiny repetitive pages).
			let target_cap = (data.len().saturating_mul(32))
				.clamp(SLAB_MIN_BYTES, SLAB_MAX_BYTES)
				.next_power_of_two()
				.min(SLAB_MAX_BYTES);
			self.cap_size = self.cap_size.max(target_cap);

			// If our own current slab has already had all earlier slices
			// evicted (e.g. small scrollback cap), rewind it in place!
			self.buf.clear();
			if !self.buf.try_reclaim(data.len().max(SLAB_MIN_BYTES)) {
				if let Some(pos) = self.spares.iter().position(|s| s.capacity() >= data.len()) {
					self.buf = self.spares.swap_remove(pos);
				} else {
					let chunk = if self.next_size == 0 {
						SLAB_MIN_BYTES
					} else {
						(self.next_size * 2).min(self.cap_size)
					};
					self.next_size = chunk;
					self.buf = BytesMut::with_capacity(chunk.max(data.len()));
				}
			}
		}
		self.buf.extend_from_slice(data);
		self.buf.split().freeze()
	}

	/// Reclaims an evicted page's backing slab when it was the last slice
	/// referencing it (`Bytes::try_into_mut`), keeping up to 2 full-sized
	/// spare slabs ready for the next wrap without hitting the system allocator.
	pub(super) fn recycle(&mut self, bytes: Bytes) {
		if self.spares.len() >= 2 {
			return;
		}
		let min_recycle = self.cap_size.max(SLAB_MIN_BYTES);
		if let Ok(mut bm) = bytes.try_into_mut() {
			bm.clear();
			if bm.try_reclaim(min_recycle) {
				self.spares.push(bm);
			}
		}
	}

	/// Retained unused slab capacity held by this scrollback: the active slab's
	/// remaining tail plus any recycled spare slabs waiting for reuse.
	pub(super) fn retained_bytes(&self) -> usize {
		let spares: usize = self.spares.iter().map(BytesMut::capacity).sum();
		self.buf.capacity() + spares
	}

	/// Releases cached spare slabs (e.g. when scrollback shrinks).
	pub(super) fn drop_spares(&mut self) {
		self.spares.clear();
	}
}

/// Small global pool of reusable staging buffers passed from packer threads
/// back to the owning `Scrollback` so steady-state background packing performs
/// zero per-page heap allocations.
#[cfg(native)]
static STAGE_POOL: LazyLock<Mutex<Vec<Vec<u8>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

#[cfg(native)]
fn take_stage_buf() -> Vec<u8> {
	let mut buf = STAGE_POOL.lock().pop().unwrap_or_default();
	buf.clear();
	buf
}

#[cfg(native)]
fn return_stage_buf(mut buf: Vec<u8>) {
	buf.clear();
	if buf.capacity() > 64 * 1024 {
		return;
	}
	let mut pool = STAGE_POOL.lock();
	if pool.len() < BACKLOG + PACKERS + 2 {
		pool.push(buf);
	}
}

/// A page's packed bytes, possibly still being packed.
///
/// While settled (99.9% of all pages), `pending` is `None` (`Box` keeps the
/// cold struct small — 40 bytes instead of 64 bytes — and keeps `spares` and
/// `Pending` out of every settled `Page`).
#[derive(Debug)]
pub(super) struct Packed {
	/// The compressed bytes, once known.
	bytes:     OnceCell<Bytes>,
	/// In-flight job or uncollected spares; `None` once settled.
	pending:   Option<Box<Pending>>,
	/// How `bytes` are compressed.
	codec:     Codec,
	/// Whether any cell in this page may carry an OSC 8 hyperlink id.
	/// Defaults to `true` while packing or restored from a snapshot (which does
	/// not store this bit), and tightens to the exact answer once packed/polled.
	has_links: bool,
}

/// A page handed to a packer thread or carrying uncollected in-place spares.
#[derive(Debug)]
#[cfg_attr(wasm, allow(dead_code, reason = "wasm32 packs every page in place"))]
struct Pending {
	/// The job's answer (`None` when packed in place with only `spares`).
	answer: Option<Receiver<Done>>,
	/// The page's lines until the job starts and takes them, or a reader
	/// needing the bytes first does.
	lines:  Option<Arc<Mutex<Option<Vec<Line>>>>>,
	/// The cell buffers of lines packed in place, until [`Packed::poll`]
	/// hands them back.
	spares: Vec<Buffer>,
}

impl Packed {
	/// Bytes compressed with `codec` already (a restored page), placed in
	/// `slab`.
	pub(super) fn new_in(bytes: &[u8], codec: Codec, slab: &mut PageSlab) -> Self {
		Self { bytes: OnceCell::from(slab.alloc(bytes)), pending: None, codec, has_links: true }
	}

	/// `lines`, packed by a packer thread when the backlog has room, or in place
	/// into `slab` otherwise.
	pub(super) fn lines_in(lines: Vec<Line>, slab: &mut PageSlab) -> Self {
		match send(lines) {
			Ok(pending) => Self {
				bytes:     OnceCell::new(),
				pending:   Some(Box::new(pending)),
				codec:     Codec::Live,
				has_links: true,
			},
			Err(lines) => Self::here_in(lines, slab),
		}
	}

	/// `lines`, packed on this thread into `slab`; [`Packed::poll`] hands their
	/// cell buffers back.
	pub(super) fn here_in(lines: Vec<Line>, slab: &mut PageSlab) -> Self {
		let (bytes, has_links) = compress_here_in(&lines, slab);
		let spares = lines.into_iter().map(Line::into_buffer).collect();
		Self {
			bytes: OnceCell::from(bytes),
			pending: Some(Box::new(Pending { answer: None, lines: None, spares })),
			codec: Codec::Live,
			has_links,
		}
	}

	/// `lines`, packed on this thread into `slab` without retaining spares.
	pub(super) fn here_discard_spares_in(lines: Vec<Line>, slab: &mut PageSlab) -> Self {
		let (bytes, has_links) = compress_here_in(&lines, slab);
		Self { bytes: OnceCell::from(bytes), pending: None, codec: Codec::Live, has_links }
	}

	/// `lines`, packed on this thread into its own exact `Bytes` without
	/// retaining spares (for callers without a [`PageSlab`], e.g. `elide.rs`).
	pub(super) fn here_discard_spares(lines: Vec<Line>) -> Self {
		let (bytes, has_links) = compress_standalone(&lines);
		Self { bytes: OnceCell::from(bytes), pending: None, codec: Codec::Live, has_links }
	}

	/// Whether any cell in this page may carry an OSC 8 hyperlink id.
	pub(super) const fn may_have_links(&self) -> bool {
		self.has_links
	}

	/// How many compressed bytes the page takes; `None` while its job still
	/// packs it.
	pub(super) fn packed_len(&self) -> Option<usize> {
		self.bytes.get().map(Bytes::len)
	}

	/// Consumes this packed page and offers its backing [`Bytes`] slice back
	/// to `slab` for zero-allocation FIFO recycling.
	pub(super) fn recycle_into(mut self, slab: &mut PageSlab) {
		if let Some(bytes) = self.bytes.take() {
			slab.recycle(bytes);
		}
	}

	/// The packed lines, uncompressed (waiting for live work).
	///
	/// # Errors
	/// When the bytes do not decompress (a corrupt snapshot page).
	#[cfg(feature = "bench")]
	pub(super) fn raw(&self) -> Result<Vec<u8>, Corrupt> {
		self.codec.decompress(self.bytes())
	}

	/// The packed lines, decoded (waiting for live work).
	///
	/// # Errors
	/// When the bytes do not decompress or decode (a corrupt snapshot page).
	pub(super) fn decode_lines(&self) -> Result<Vec<Line>, Corrupt> {
		self.codec.decode_lines(self.bytes())
	}

	/// The page as snapshots store it: deflated (waiting for live work).
	///
	/// # Panics
	/// If an unresolved job disconnects, or a live page fails to
	/// decompress (memory the job wrote).
	pub(super) fn deflated(&self) -> Box<[u8]> {
		match self.codec {
			Codec::Deflate => self.bytes().into(),
			Codec::Live => {
				let lines = self.decode_lines().expect("live pages decode");
				pack::pack_lines(&lines)
			},
		}
	}

	/// The bytes, waiting for a running job, or packing the lines here
	/// when their job has not started (their cell buffers are then not
	/// handed back).
	///
	/// # Panics
	/// If an unresolved job disconnects instead of publishing history.
	pub(super) fn shared_bytes(&self) -> &Bytes {
		self.bytes.get_or_init(|| {
			let pending = self
				.pending
				.as_deref()
				.expect("scrollback packer disconnected");
			if let Some(slot) = &pending.lines
				&& let Some(lines) = slot.lock().take()
			{
				return compress_standalone(&lines).0;
			}
			let (buf, ..) = pending
				.answer
				.as_ref()
				.expect("scrollback packer disconnected")
				.recv()
				.expect("scrollback packer disconnected");
			let bytes = Bytes::copy_from_slice(&buf);
			#[cfg(native)]
			return_stage_buf(buf);
			bytes
		})
	}

	/// The bytes, without waiting for a running job.
	///
	/// # Panics
	/// If an unresolved job disconnects instead of publishing history.
	pub(super) fn bytes(&self) -> &[u8] {
		self.shared_bytes()
	}

	/// The bytes and their codec, sharing the packed buffer.
	pub(super) fn shared(&self) -> (Bytes, Codec) {
		(self.shared_bytes().clone(), self.codec)
	}

	/// `None` while packing; otherwise copies the compressed bytes into `slab`,
	/// recycles the staging buffer, and returns the cell buffers. Panics on
	/// unresolved job disconnection.
	pub(super) fn poll(&mut self, slab: &mut PageSlab) -> Option<Vec<Buffer>> {
		if self.bytes.get().is_some() {
			let spares = self.pending.take().map_or_default(|p| p.spares);
			return Some(spares);
		}
		let pending = self
			.pending
			.as_deref()
			.expect("scrollback packer disconnected");
		let answer = pending
			.answer
			.as_ref()
			.expect("scrollback packer disconnected");
		let (buf, has_links, spares) = match answer.try_recv() {
			Ok(packed) => packed,
			Err(flume::TryRecvError::Empty) => return None,
			Err(flume::TryRecvError::Disconnected) => {
				panic!("scrollback packer disconnected")
			},
		};
		self.pending = None;
		self.has_links = has_links;
		let bytes = slab.alloc(&buf);
		#[cfg(native)]
		return_stage_buf(buf);
		let _ = self.bytes.set(bytes);
		Some(spares)
	}

	/// Drops any pending spares or moves a finished page into `slab` without
	/// requiring a caller-managed slab (used by `elide.rs`).
	pub(super) fn settle_detached(&mut self) {
		if self.bytes.get().is_some() {
			self.pending = None;
			return;
		}
		let _ = self.shared_bytes();
		self.pending = None;
	}

	/// Blocks until this page is packed into `slab` and drops its `Pending`
	/// channel/spares so no unpolled line buffers remain alive once settled.
	#[cfg(feature = "bench")]
	pub(super) fn finish(&mut self, slab: &mut PageSlab) -> Vec<Buffer> {
		if self.bytes.get().is_some() {
			return self.pending.take().map_or_default(|p| p.spares);
		}
		let Some(pending) = self.pending.take() else {
			return Vec::new();
		};
		if let Some(slot) = &pending.lines
			&& let Some(lines) = slot.lock().take()
		{
			let (bytes, has_links) = compress_here_in(&lines, slab);
			self.has_links = has_links;
			let _ = self.bytes.set(bytes);
			return lines.into_iter().map(Line::into_buffer).collect();
		}
		let (buf, has_links, spares) = pending
			.answer
			.expect("scrollback packer disconnected")
			.recv()
			.expect("scrollback packer disconnected");
		self.has_links = has_links;
		let bytes = slab.alloc(&buf);
		#[cfg(native)]
		return_stage_buf(buf);
		let _ = self.bytes.set(bytes);
		spares
	}
}

impl Clone for Packed {
	fn clone(&self) -> Self {
		Self {
			bytes:     OnceCell::from(self.shared_bytes().clone()),
			pending:   None,
			codec:     self.codec,
			has_links: self.has_links,
		}
	}
}

thread_local! {
	/// Calling thread's scratch writer and compression buffers for in-place
	/// page packing.
	static LOCAL_RAW: RefCell<Writer> = RefCell::default();
	static LOCAL_COMP: RefCell<(Vec<u8>, Vec<u8>)> = RefCell::default();
}

/// `lines` packed in the compact live format and placed into `slab`.
fn compress_here_in(lines: &[Line], slab: &mut PageSlab) -> (Bytes, bool) {
	let _span = tracing::trace_span!("scrollback_pack", lines = lines.len()).entered();
	LOCAL_RAW.with_borrow_mut(|raw| {
		raw.0.clear();
		let has_links = pack::encode_live_lines(raw, lines);
		let bytes = LOCAL_COMP.with_borrow_mut(|(comp, scratch)| {
			pack::compress_live_into(&raw.0, comp, scratch);
			let bytes = slab.alloc(comp);
			if comp.capacity() > 64 * 1024 {
				comp.clear();
				comp.shrink_to_fit();
			}
			if scratch.capacity() > 64 * 1024 {
				scratch.clear();
				scratch.shrink_to_fit();
			}
			bytes
		});
		if raw.0.capacity() > 64 * 1024 {
			raw.0.clear();
			raw.0.shrink_to_fit();
		}
		(bytes, has_links)
	})
}

/// `lines` packed in the compact live format into an exact standalone
/// [`Bytes`].
fn compress_standalone(lines: &[Line]) -> (Bytes, bool) {
	let _span = tracing::trace_span!("scrollback_pack", lines = lines.len()).entered();
	LOCAL_RAW.with_borrow_mut(|raw| {
		raw.0.clear();
		let has_links = pack::encode_live_lines(raw, lines);
		let mut out = Vec::new();
		LOCAL_COMP.with_borrow_mut(|(_, scratch)| {
			pack::compress_live_into(&raw.0, &mut out, scratch);
			if scratch.capacity() > 64 * 1024 {
				scratch.clear();
				scratch.shrink_to_fit();
			}
		});
		out.shrink_to_fit();
		if raw.0.capacity() > 64 * 1024 {
			raw.0.clear();
			raw.0.shrink_to_fit();
		}
		(Bytes::from(out), has_links)
	})
}

/// The packer threads and the pages handed to them: how many wait, and how
/// many are unfinished, including pages already evicted.
#[cfg(native)]
struct Packer {
	/// Jobs not started yet, at most [`BACKLOG`].
	waiting:  AtomicUsize,
	/// Jobs not finished yet.
	progress: Arc<Progress>,
	/// Hands jobs to the threads; `None` when the OS started none.
	jobs:     Option<flume::Sender<Job>>,
}

/// A page handed to a packer thread.
#[cfg(native)]
struct Job {
	/// The page's lines, unless a reader needing them first took them.
	lines:      Arc<Mutex<Option<Vec<Line>>>>,
	answer:     flume::Sender<Done>,
	completion: Completion,
}

#[cfg(native)]
impl Job {
	/// Packs the page and answers, unless a reader packed it in place first.
	fn run(self) {
		// Bound in this order so unwinding drops job-owned data before
		// publishing completion too.
		let Self { completion, answer, lines } = self;
		PACKER.waiting.fetch_sub(1, Ordering::Relaxed);
		let Some(lines) = lines.lock().take() else {
			return;
		};
		let _span = tracing::trace_span!("scrollback_pack", lines = lines.len()).entered();
		let (buf, has_links) = RAW.with_borrow_mut(|(raw, scratch)| {
			raw.0.clear();
			let has_links = pack::encode_live_lines(raw, &lines);
			let mut stage = take_stage_buf();
			pack::compress_live_into(&raw.0, &mut stage, scratch);
			if raw.0.capacity() > 64 * 1024 {
				raw.0.clear();
				raw.0.shrink_to_fit();
			}
			if scratch.capacity() > 64 * 1024 {
				scratch.clear();
				scratch.shrink_to_fit();
			}
			(stage, has_links)
		});
		let spares = lines.into_iter().map(Line::into_blank_buffer).collect();
		// The page may be gone already; then nobody waits.
		if let Err(flume::SendError((buf, ..))) = answer.send((buf, has_links, spares)) {
			return_stage_buf(buf);
		}
		drop(answer);
		drop(completion);
	}
}

#[cfg(native)]
#[derive(Default)]
struct Progress {
	outstanding: Mutex<usize>,
	settled:     Condvar,
}

#[cfg(native)]
impl Progress {
	fn begin(self: &Arc<Self>) -> Completion {
		*self.outstanding.lock() += 1;
		Completion(Arc::clone(self))
	}

	#[cfg(any(test, feature = "bench"))]
	fn settle(&self) {
		let mut outstanding = self.outstanding.lock();
		while *outstanding != 0 {
			self.settled.wait(&mut outstanding);
		}
	}
}

#[cfg(native)]
struct Completion(Arc<Progress>);

#[cfg(native)]
impl Drop for Completion {
	fn drop(&mut self) {
		let mut outstanding = self.0.outstanding.lock();
		*outstanding -= 1;
		if *outstanding == 0 {
			self.0.settled.notify_all();
		}
	}
}

#[cfg(native)]
static PACKER: LazyLock<Packer> = LazyLock::new(|| {
	let (jobs, queue) = flume::unbounded::<Job>();
	let mut started = 0;
	for i in 0..PACKERS {
		let queue = queue.clone();
		let thread = Builder::new(format!("term-packer-{i}"), Qos::User).spawn(move || {
			for job in &queue {
				// A panic is a bug in packing; log it and keep the thread.
				if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| job.run())) {
					let message = payload
						.downcast_ref::<&str>()
						.copied()
						.or_else(|| payload.downcast_ref::<String>().map(String::as_str))
						.unwrap_or("non-string payload");
					tracing::error!(message, "scrollback packer panicked");
				}
			}
		});
		match thread {
			Ok(_) => started += 1,
			Err(error) => tracing::warn!(%error, "the OS refused a scrollback packer thread"),
		}
	}
	Packer {
		waiting:  AtomicUsize::new(0),
		progress: Arc::new(Progress::default()),
		jobs:     (started > 0).then_some(jobs),
	}
});

#[cfg(native)]
thread_local! {
	/// A packer thread's scratch buffers before/during compression, reused page
	/// to page.
	static RAW: RefCell<(Writer, Vec<u8>)> = RefCell::default();
}

/// Waits for all pages handed to the packers; benchmarks run in isolation.
#[cfg(any(test, feature = "bench"))]
pub(super) fn settle() {
	#[cfg(native)]
	PACKER.progress.settle();
}

/// Hands `lines` to the packer threads; gives them back when [`BACKLOG`]
/// pages wait for them already, when the OS started none, or while the
/// clock is pinned (a headless run packs every page in place, so what the
/// scrollback holds and takes at a shot never depends on the packers' pace).
#[cfg(native)]
fn send(lines: Vec<Line>) -> Result<Pending, Vec<Line>> {
	if stencil_time::clock::pinned().is_some() {
		return Err(lines);
	}
	let packer = &*PACKER;
	let Some(jobs) = &packer.jobs else {
		return Err(lines);
	};
	if packer.waiting.fetch_add(1, Ordering::Relaxed) >= BACKLOG {
		packer.waiting.fetch_sub(1, Ordering::Relaxed);
		return Err(lines);
	}
	let (answer, receiver) = flume::bounded(1);
	let lines = Arc::new(Mutex::new(Some(lines)));
	let job = Job { lines: Arc::clone(&lines), answer, completion: packer.progress.begin() };
	// The threads hold the receiver for the life of the process.
	jobs.send(job).expect("scrollback packers stopped");
	Ok(Pending { answer: Some(receiver), lines: Some(lines), spares: Vec::new() })
}

/// No threads: the page packs in place.
#[cfg(wasm)]
const fn send(lines: Vec<Line>) -> Result<Pending, Vec<Line>> {
	Err(lines)
}

#[cfg(all(test, native))]
mod tests {
	use std::time::Duration;

	use super::*;
	use crate::cell::Color;

	/// A page whose job took its lines and answers through `answer`.
	fn taken(answer: Receiver<Done>) -> Packed {
		Packed {
			bytes:     OnceCell::new(),
			pending:   Some(Box::new(Pending {
				answer: Some(answer),
				lines:  Some(Arc::new(Mutex::new(None))),
				spares: Vec::new(),
			})),
			codec:     Codec::Live,
			has_links: true,
		}
	}

	#[test]
	fn live_results_distinguish_pending_cached_and_disconnected() {
		let mut slab = PageSlab::default();
		let (answer, receiver) = flume::bounded(1);
		let mut packed = taken(receiver);
		assert!(packed.poll(&mut slab).is_none());
		let lines = vec![Line::blank(2, Color::Indexed(4))];
		let mut raw = Writer::default();
		pack::encode_live_lines(&mut raw, &lines);
		let bytes = Codec::Live.compress(&raw.0).into_vec();
		answer
			.send((bytes.clone(), false, Vec::new()))
			.expect("receiver alive");
		drop(answer);
		assert_eq!(packed.bytes(), bytes.as_slice());
		assert_eq!(packed.poll(&mut slab), Some(Vec::new()));
		assert_eq!(packed.decode_lines().expect("valid"), lines);
		assert_eq!(pack::unpack_lines(&packed.deflated()).expect("valid"), lines);

		for read_bytes in [true, false] {
			let (answer, receiver) = flume::bounded(1);
			let mut packed = taken(receiver);
			drop(answer);
			let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				let mut slab = PageSlab::default();
				if read_bytes {
					packed.bytes();
				} else {
					packed.poll(&mut slab);
				}
			}));
			let error = failed.expect_err("a dead job must not produce blank history");
			let message = error
				.downcast_ref::<String>()
				.map(String::as_str)
				.or_else(|| error.downcast_ref::<&str>().copied())
				.expect("panic message");
			assert!(message.contains("scrollback packer disconnected"), "{message}");
		}
	}

	#[test]
	fn a_page_needed_before_its_job_starts_packs_in_place() {
		let mut slab = PageSlab::default();
		let lines = vec![Line::blank(2, Color::Indexed(4))];
		let (answer, receiver) = flume::bounded(1);
		let unstarted = Arc::new(Mutex::new(Some(lines.clone())));
		let mut packed = Packed {
			bytes:     OnceCell::new(),
			pending:   Some(Box::new(Pending {
				answer: Some(receiver),
				lines:  Some(unstarted),
				spares: Vec::new(),
			})),
			codec:     Codec::Live,
			has_links: true,
		};
		assert!(packed.poll(&mut slab).is_none(), "the job has not answered");
		assert_eq!(packed.decode_lines().expect("valid"), lines);
		// The job finds its lines gone and answers nothing.
		drop(answer);
		assert_eq!(packed.poll(&mut slab), Some(Vec::new()));
	}

	#[test]
	fn pages_pack_on_the_packers() {
		let mut slab = PageSlab::default();
		let lines = vec![Line::blank(3, Color::Indexed(2)); 4];
		let mut packed = Packed::lines_in(lines.clone(), &mut slab);
		assert_eq!(packed.decode_lines().expect("valid"), lines);
		assert!(packed.poll(&mut slab).is_some());
		settle();
	}

	#[test]
	fn completion_waits_for_unfinished_jobs() {
		let progress = Arc::new(Progress::default());
		let completion = progress.begin();
		let (started, running) = flume::unbounded();
		let (release, released) = flume::unbounded::<()>();
		let worker = Builder::new("packer-test-job", Qos::User)
			.spawn(move || {
				let completion = completion;
				started.send(()).expect("test waiting");
				released.recv().expect("released");
				drop(completion);
			})
			.expect("start the job");
		running.recv().expect("job started");
		let (settled, result) = flume::unbounded();
		let waiting = Arc::clone(&progress);
		let waiter = Builder::new("packer-test-settle", Qos::User)
			.spawn(move || {
				waiting.settle();
				settled.send(()).expect("test waiting");
			})
			.expect("start the waiter");
		let early = result.recv_timeout(Duration::from_millis(50));
		release.send(()).expect("job waiting");
		worker.join().expect("job");
		let finished = result.recv_timeout(Duration::from_secs(5));
		waiter.join().expect("waiter");
		assert!(early.is_err(), "settle returned with a job still running");
		assert!(finished.is_ok(), "settle did not observe completion");
		assert_eq!(*progress.outstanding.lock(), 0);
		settle();
	}
}
