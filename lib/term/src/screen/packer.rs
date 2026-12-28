//! Packing scrollback pages off the thread that feeds the screen.
//!
//! Sealing a page ([`super::scrollback`]) hands its lines to the background
//! packer thread, which packs them straight from their cells in the compact
//! live format ([`pack::encode_live`], [`Codec::Live`]); the page holds a
//! [`Packed`] that waits for the bytes only when someone needs them (reading,
//! changing or saving the page). At most [`BACKLOG`] pages wait for the
//! packer: a page sealed while that many do packs in place, on the thread
//! feeding the screen, so output arriving faster than the packer keeps up
//! shares its work instead of piling up unpacked lines or sleeping until a
//! job runs (a waiting thread yields, which macOS deprioritizes). A page
//! needed before its job started packs in place as well, so nobody waits for
//! a job queued behind others. Without threads (wasm32), pages pack in place.
//!
//! The packer is a thread of its own that sleeps on a condvar between bursts,
//! not jobs on the shared pool ([`stencil_thread::pool`]): a pool thread
//! spins, yielding, for a while after every job before it sleeps, and a job
//! per page kept every thread spinning while output streamed.
//!
//! The job hands the packed lines' cell buffers back ([`Packed::poll`]) via
//! [`Line::into_buffer`] with their dirty span recorded so
//! [`Line::from_buffer`] can blank them lazily via [`Line::stale`] instead of
//! zeroing every cell eagerly across cores before the screen overwrites them.
//! A terminal about to go quiet asks to be woken when its last job is over
//! ([`Packed::wake_when_done`]): no further seal would collect that answer.

use std::{cell::OnceCell, sync::Arc};
#[cfg(native)]
use std::{
	cell::RefCell,
	collections::VecDeque,
	fmt,
	panic::{self, AssertUnwindSafe},
	sync::{
		LazyLock,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
};

use bytes::{Bytes, BytesMut};
#[cfg(native)]
use parking_lot::{Condvar, Mutex};
#[cfg(native)]
use stencil_thread::{Builder, Qos, Wake};

use super::pack::{self, Codec, Corrupt, Writer};
use crate::cell::{Cell, Line};

/// A cell buffer and how many of its cells may not be blank.
pub(super) type Buffer = (Vec<Cell>, usize);

/// Pages waiting for the packer at most; sealing one more packs it in place,
/// bounding unpacked in-flight cell buffers while keeping the packer fed.
#[cfg(native)]
const BACKLOG: usize = 4;

/// Packer threads per process: one thread handles streaming bursts without
/// cross-core lock or allocator contention; overflow packs in place on the
/// screen thread.
#[cfg(native)]
const PACKERS: usize = 1;

/// Adaptive slab chunk bounds for packing consecutive cold pages together via
/// [`BytesMut::split`].
///
/// Each [`super::scrollback::Scrollback`] owns its own [`PageSlab`] so pages
/// from different panes never pin each other's memory, FIFO eviction frees
/// whole slabs cleanly (and recycles up to 2 full slabs in place), and dense
/// pages avoid macOS xzone bucket rounding (`33–50 KiB → 64 KiB`). A page over
/// the upper bound gets an allocation of its own, freed with it, so no pane
/// holds more than the bound per slab for ordinary output.
const SLAB_MIN_BYTES: usize = 16 * 1024;
const SLAB_MAX_BYTES: usize = 256 * 1024;

/// Per-`Scrollback` bump-allocated slab that carves shared immutable [`Bytes`]
/// slices in strict FIFO page order and recycles evicted slabs.
#[derive(Debug, Default)]
pub(super) struct PageSlab {
	buf:       BytesMut,
	/// Up to 2 evicted slabs waiting for immediate reuse on wrap.
	spares:    Vec<BytesMut>,
	next_size: usize,
	/// Adaptive target ceiling for this scrollback's slabs (`16 KiB..=256 KiB`).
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
		if data.len() > SLAB_MAX_BYTES {
			return Bytes::copy_from_slice(data);
		}
		if self.buf.capacity() < data.len() {
			// Target ~32 pages per slab (power of two in 16 KiB..=256 KiB).
			let target_cap = (data.len().saturating_mul(32))
				.clamp(SLAB_MIN_BYTES, SLAB_MAX_BYTES)
				.next_power_of_two()
				.min(SLAB_MAX_BYTES);
			self.cap_size = self.cap_size.max(target_cap);

			// Rewind our current slab in place if all earlier slices were evicted.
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
	/// The allocation of a page too large for a slab is freed instead.
	pub(super) fn recycle(&mut self, bytes: Bytes) {
		if self.spares.len() >= 2 {
			return;
		}
		let min_recycle = self.cap_size.max(SLAB_MIN_BYTES);
		if let Ok(mut bm) = bytes.try_into_mut() {
			bm.clear();
			if bm.try_reclaim(min_recycle) && bm.capacity() <= SLAB_MAX_BYTES {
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

/// Small pool of reusable staging buffers handed from the packer thread to the
/// owning `Scrollback` so background packing performs zero per-page heap
/// allocations in steady state.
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
/// Settled pages store `pending: None` (`Box` keeps `Packed` at 48 bytes
/// instead of 64 bytes by moving `Slot` and in-place `spares` out of cold
/// pages).
#[derive(Debug)]
pub(super) struct Packed {
	/// The packed bytes and codec, once known.
	data:    OnceCell<(Bytes, Codec)>,
	/// In-flight job or uncollected in-place spares; `None` once settled.
	pending: Option<Box<Pending>>,
}

/// In-flight job or uncollected in-place spares for a [`Packed`] page.
#[derive(Debug)]
struct Pending {
	/// The background job slot (`None` when packed in place with only `spares`).
	slot:   Option<Arc<Slot>>,
	/// The cell buffers of lines packed in place, until [`Packed::poll`]
	/// hands them back.
	spares: Vec<Buffer>,
}

/// Shared hand-off state between a [`Packed`] page and the packer thread:
/// avoids allocating a separate channel and mutex per page, and lets
/// [`Packed::poll`] check completion with a single atomic load.
#[cfg_attr(wasm, derive(Debug))]
#[cfg_attr(wasm, allow(dead_code, reason = "wasm32 packs every page in place"))]
struct Slot {
	/// Fast-path flag set once `state` holds `Done` or `Disconnected`.
	#[cfg(native)]
	done:  AtomicBool,
	#[cfg(native)]
	state: Mutex<SlotState>,
	#[cfg(native)]
	wake:  Condvar,
	/// Woken once the job is over ([`Packed::wake_when_done`]).
	#[cfg(native)]
	owner: Mutex<Wake>,
}

#[cfg(native)]
impl fmt::Debug for Slot {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Slot")
			.field("done", &self.done)
			.field("state", &self.state)
			.finish_non_exhaustive()
	}
}

#[cfg(native)]
#[derive(Debug)]
enum SlotState {
	/// Waiting for the packer thread (or a reader needing it first) to take it.
	Queued(Vec<Line>),
	/// Taken by the packer thread and currently being encoded.
	Running,
	/// Finished; ready for [`Packed::poll`] or [`Packed::resolved`].
	Done(Vec<u8>, Codec, Vec<Buffer>),
	/// Already consumed by [`Packed::poll`].
	Taken,
	/// The packer job dropped without publishing an answer.
	Disconnected,
}

#[cfg(native)]
impl Slot {
	fn queued(lines: Vec<Line>) -> Arc<Self> {
		Arc::new(Self {
			done:  AtomicBool::new(false),
			state: Mutex::new(SlotState::Queued(lines)),
			wake:  Condvar::new(),
			owner: Mutex::new(Wake::Noop),
		})
	}

	/// Takes the queued lines if the job has not started yet.
	fn take_queued(&self) -> Option<Vec<Line>> {
		let mut state = self.state.lock();
		if matches!(*state, SlotState::Queued(_)) {
			let prev = std::mem::replace(&mut *state, SlotState::Running);
			if let SlotState::Queued(lines) = prev {
				return Some(lines);
			}
		}
		None
	}

	/// Publishes the finished packed staging bytes and recycled cell buffers.
	fn finish(&self, bytes: Vec<u8>, codec: Codec, spares: Vec<Buffer>) {
		let mut state = self.state.lock();
		*state = SlotState::Done(bytes, codec, spares);
		self.done.store(true, Ordering::Release);
		self.wake.notify_all();
	}

	/// Registers `wake` for the end of the job; false when it is over.
	fn wake_when_done(&self, wake: &Wake) -> bool {
		// Under the state's lock: the job changes the state before it looks
		// for whom to wake, so it cannot miss a wake registered here.
		let state = self.state.lock();
		if !matches!(*state, SlotState::Queued(_) | SlotState::Running) {
			return false;
		}
		*self.owner.lock() = wake.clone();
		true
	}

	/// Wakes whoever asked for it ([`Slot::wake_when_done`]).
	fn wake_owner(&self) {
		// The wake runs the host's code, so no lock may be held by then.
		let owner = std::mem::take(&mut *self.owner.lock());
		owner.wake();
	}

	/// Marks the slot disconnected when a job unwinds without publishing.
	fn disconnect(&self) {
		let mut state = self.state.lock();
		if matches!(*state, SlotState::Running | SlotState::Queued(_)) {
			*state = SlotState::Disconnected;
			self.done.store(true, Ordering::Release);
			self.wake.notify_all();
		}
	}

	/// Non-blocking poll for completion.
	fn try_take(&self) -> Option<(Vec<u8>, Codec, Vec<Buffer>)> {
		if !self.done.load(Ordering::Acquire) {
			return None;
		}
		let mut state = self.state.lock();
		match std::mem::replace(&mut *state, SlotState::Taken) {
			SlotState::Done(bytes, codec, spares) => Some((bytes, codec, spares)),
			SlotState::Disconnected => panic!("scrollback packer disconnected"),
			SlotState::Taken => panic!("scrollback packer slot polled twice"),
			other => {
				*state = other;
				None
			},
		}
	}

	/// Blocks for the packed bytes into `slab` (used by `bench`
	/// `drain_pending`), or packs queued lines in place if the job has not
	/// started yet.
	#[cfg(feature = "bench")]
	fn finish_in(&self, slab: &mut PageSlab) -> (Bytes, Codec, Vec<Buffer>) {
		let mut state = self.state.lock();
		if matches!(*state, SlotState::Queued(_)) {
			let prev = std::mem::replace(&mut *state, SlotState::Taken);
			drop(state);
			if let SlotState::Queued(lines) = prev {
				let (bytes, codec) = pack_live_in(&lines, Effort::Quick, slab);
				let mut spares = Vec::with_capacity(lines.len());
				for line in lines {
					spares.push(line.into_buffer());
				}
				return (bytes, codec, spares);
			}
			unreachable!();
		}
		loop {
			match &*state {
				SlotState::Done(..) => {
					let SlotState::Done(buf, codec, spares) =
						std::mem::replace(&mut *state, SlotState::Taken)
					else {
						unreachable!();
					};
					drop(state);
					let bytes = slab.alloc(&buf);
					return_stage_buf(buf);
					return (bytes, codec, spares);
				},
				SlotState::Disconnected => panic!("scrollback packer disconnected"),
				SlotState::Running => self.wake.wait(&mut state),
				SlotState::Queued(_) | SlotState::Taken => {
					panic!("scrollback packer disconnected")
				},
			}
		}
	}

	/// Blocks for the packed bytes, copying out of the staging buffer and
	/// returning it to [`STAGE_POOL`], or packs queued lines in place if the
	/// job has not started yet.
	fn resolve(&self) -> (Bytes, Codec) {
		let mut state = self.state.lock();
		if matches!(*state, SlotState::Queued(_)) {
			let prev = std::mem::replace(&mut *state, SlotState::Taken);
			drop(state);
			if let SlotState::Queued(lines) = prev {
				return pack_live_standalone(&lines, Effort::Quick);
			}
			unreachable!();
		}
		loop {
			match &*state {
				SlotState::Done(..) => {
					let SlotState::Done(buf, codec, _spares) =
						std::mem::replace(&mut *state, SlotState::Taken)
					else {
						unreachable!();
					};
					drop(state);
					let bytes = Bytes::copy_from_slice(&buf);
					return_stage_buf(buf);
					return (bytes, codec);
				},
				SlotState::Disconnected => panic!("scrollback packer disconnected"),
				SlotState::Running => self.wake.wait(&mut state),
				SlotState::Queued(_) | SlotState::Taken => {
					panic!("scrollback packer disconnected")
				},
			}
		}
	}
}

#[cfg(wasm)]
impl Slot {
	fn try_take(&self) -> Option<(Vec<u8>, Codec, Vec<Buffer>)> {
		panic!("scrollback packer disconnected")
	}

	#[cfg(feature = "bench")]
	fn finish_in(&self, _slab: &mut PageSlab) -> (Bytes, Codec, Vec<Buffer>) {
		panic!("scrollback packer disconnected")
	}

	fn resolve(&self) -> (Bytes, Codec) {
		panic!("scrollback packer disconnected")
	}
}

impl Packed {
	/// Bytes compressed with `codec` already (a restored page), placed in
	/// `slab`.
	pub(super) fn new_in(bytes: &[u8], codec: Codec, slab: &mut PageSlab) -> Self {
		Self { data: OnceCell::from((slab.alloc(bytes), codec)), pending: None }
	}

	/// Stores freshly rewritten uncompressed `raw` bytes (from link remapping)
	/// into `slab`, re-compressing with LZ4 or entropy coding matching the
	/// page's previous compression strategy.
	pub(super) fn repack_live_in(raw: &[u8], codec: Codec, slab: &mut PageSlab) -> Self {
		let data = if codec.is_lz4() {
			#[cfg(native)]
			{
				SCRATCH.with_borrow_mut(|s| {
					if let Some(lz4) = pack::compress_fast_lz4_into(
						raw,
						&mut s.lz4_out,
						&mut s.fast_table,
						&mut s.lz4_large,
					) && lz4.len() < raw.len()
					{
						(slab.alloc(lz4), codec)
					} else if let Some(kind) =
						pack::compress_entropy_into(raw, raw.len(), &mut s.entropy_out)
					{
						(slab.alloc(&s.entropy_out), codec.as_entropy(kind))
					} else {
						(slab.alloc(raw), codec.as_raw())
					}
				})
			}
			#[cfg(wasm)]
			{
				let lz4 = codec.compress(raw);
				if lz4.len() < raw.len() {
					(slab.alloc(&lz4), codec)
				} else {
					(slab.alloc(raw), codec.as_raw())
				}
			}
		} else if codec.is_compressed_live() {
			#[cfg(native)]
			{
				SCRATCH.with_borrow_mut(|s| {
					if let Some(kind) = pack::compress_entropy_into(raw, raw.len(), &mut s.entropy_out) {
						(slab.alloc(&s.entropy_out), codec.as_entropy(kind))
					} else {
						(slab.alloc(raw), codec.as_raw())
					}
				})
			}
			#[cfg(wasm)]
			{
				let mut out = Vec::new();
				if let Some(kind) = pack::compress_entropy_into(raw, raw.len(), &mut out) {
					(slab.alloc(&out), codec.as_entropy(kind))
				} else {
					(slab.alloc(raw), codec.as_raw())
				}
			}
		} else {
			(slab.alloc(raw), codec)
		};
		Self { data: OnceCell::from(data), pending: None }
	}

	/// `lines`, packed by a packer thread when the backlog has room, or in place
	/// into `slab` otherwise.
	pub(super) fn lines_in(lines: Vec<Line>, slab: &mut PageSlab) -> Self {
		match send(lines) {
			Ok(slot) => Self {
				data:    OnceCell::new(),
				pending: Some(Box::new(Pending { slot: Some(slot), spares: Vec::new() })),
			},
			Err(lines) => Self::here_in(lines, slab),
		}
	}

	/// Submits a batch of pages to the packer thread under a single lock and
	/// wakeup; any pages past [`BACKLOG`] pack in place into `slab`.
	pub(super) fn batch_in(pages: Vec<Vec<Line>>, slab: &mut PageSlab) -> Vec<Self> {
		send_batch(pages, slab)
	}

	/// `lines`, packed on this thread into `slab`; [`Packed::poll`] hands their
	/// cell buffers back.
	pub(super) fn here_in(lines: Vec<Line>, slab: &mut PageSlab) -> Self {
		let data = pack_live_in(&lines, Effort::Quick, slab);
		let mut spares = Vec::with_capacity(lines.len());
		for line in lines {
			spares.push(line.into_buffer());
		}
		Self {
			data:    OnceCell::from(data),
			pending: Some(Box::new(Pending { slot: None, spares })),
		}
	}

	/// `lines`, packed on this thread into a standalone [`Bytes`] buffer (used
	/// by `elide.rs` and detached paths without a [`PageSlab`]).
	pub(super) fn here(lines: Vec<Line>) -> Self {
		let data = pack_live_standalone(&lines, Effort::Full);
		Self { data: OnceCell::from(data), pending: None }
	}

	/// How many packed bytes the page takes; `None` while its job still
	/// packs it.
	pub(super) fn packed_len(&self) -> Option<usize> {
		self.data.get().map(|(bytes, _)| bytes.len())
	}

	/// Consumes this packed page and offers its backing [`Bytes`] slice back
	/// to `slab` for zero-allocation FIFO recycling.
	pub(super) fn recycle_into(mut self, slab: &mut PageSlab) {
		if let Some((bytes, _)) = self.data.take() {
			slab.recycle(bytes);
		}
	}

	/// The packed lines, decoded (waiting for live work).
	///
	/// # Errors
	/// When the bytes do not decompress or decode (a corrupt snapshot page).
	pub(super) fn decode_lines(&self) -> Result<Vec<Line>, Corrupt> {
		let (bytes, codec) = self.resolved();
		pack::decode_packed(*codec, bytes)
	}

	/// The page as snapshots store it: deflated (waiting for live work).
	/// When `strip_links` is `true`, drops stale OSC 8 hyperlink ids while
	/// transcoding without materializing `Line`/`Vec<Cell>`.
	///
	/// # Errors
	/// When the bytes need transcoding and do not decompress or parse (a
	/// corrupt snapshot page). One stored as snapshots store it, its links
	/// kept, is copied unread.
	///
	/// # Panics
	/// If an unresolved job disconnects.
	pub(super) fn deflated(&self, strip_links: bool) -> Result<Box<[u8]>, Corrupt> {
		let (bytes, codec) = self.resolved();
		if !strip_links {
			return match codec {
				Codec::Deflate => Ok(bytes.as_ref().into()),
				Codec::Wire => Ok(Codec::Deflate.compress(bytes)),
				Codec::WireLz4
				| Codec::WireHuff
				| Codec::WireUtf8Bp
				| Codec::Live
				| Codec::LiveLz4
				| Codec::LiveHuff
				| Codec::LiveUtf8Bp => deflate_live(bytes, *codec, false),
			};
		}
		deflate_live(bytes, *codec, true)
	}

	/// Resolves the page (dropping any pending slot and spare buffers) and
	/// compresses uncompressed live/wire bytes whenever that shrinks them,
	/// so bounded overflow stores retain as much output as possible.
	pub(super) fn into_compressed(mut self) -> Self {
		let (bytes, codec) = self.shared();
		self.pending = None;
		let data = match codec {
			Codec::Wire | Codec::Live => compress_to_smallest(&bytes, codec),
			Codec::WireLz4
			| Codec::WireHuff
			| Codec::WireUtf8Bp
			| Codec::LiveLz4
			| Codec::LiveHuff
			| Codec::LiveUtf8Bp
			| Codec::Deflate => (bytes, codec),
		};
		Self { data: OnceCell::from(data), pending: None }
	}

	/// The bytes and codec, waiting for a running job, or packing the lines
	/// here when their job has not started (their cell buffers are then not
	/// handed back).
	///
	/// # Panics
	/// If an unresolved job disconnects instead of publishing history.
	fn resolved(&self) -> &(Bytes, Codec) {
		self.data.get_or_init(|| {
			let pending = self
				.pending
				.as_deref()
				.expect("scrollback packer disconnected");
			pending
				.slot
				.as_ref()
				.expect("scrollback packer disconnected")
				.resolve()
		})
	}

	/// The bytes, without waiting for a running job.
	///
	/// # Panics
	/// If an unresolved job disconnects instead of publishing history.
	pub(super) fn bytes(&self) -> &[u8] {
		&self.resolved().0
	}

	/// The bytes and their codec, sharing the packed buffer.
	pub(super) fn shared(&self) -> (Bytes, Codec) {
		let (bytes, codec) = self.resolved();
		(bytes.clone(), *codec)
	}

	/// `None` while packing; otherwise copies finished staging bytes into
	/// `slab`, returns the staging buffer to [`STAGE_POOL`], and returns the
	/// recycled cell buffers. Panics on unresolved job disconnection.
	pub(super) fn poll(&mut self, slab: &mut PageSlab) -> Option<Vec<Buffer>> {
		if self.data.get().is_some() {
			let spares = self.pending.take().map_or_default(|p| p.spares);
			return Some(spares);
		}
		let slot = self
			.pending
			.as_deref()
			.and_then(|p| p.slot.as_ref())
			.expect("scrollback packer disconnected");
		let (buf, codec, spares) = slot.try_take()?;
		self.pending = None;
		let bytes = slab.alloc(&buf);
		#[cfg(native)]
		return_stage_buf(buf);
		let _ = self.data.set((bytes, codec));
		Some(spares)
	}

	/// Wakes `wake` once the packer is through with the page, for a
	/// [`Packed::poll`] that found it packing; false when the page's answer is
	/// there to poll already.
	#[cfg(native)]
	pub(super) fn wake_when_done(&self, wake: &Wake) -> bool {
		self
			.pending
			.as_deref()
			.and_then(|pending| pending.slot.as_ref())
			.is_some_and(|slot| slot.wake_when_done(wake))
	}

	/// Blocks until this page is packed into `slab` and returns its cell
	/// buffers.
	#[cfg(feature = "bench")]
	pub(super) fn finish(&mut self, slab: &mut PageSlab) -> Vec<Buffer> {
		if self.data.get().is_some() {
			return self.pending.take().map_or_default(|p| p.spares);
		}
		let Some(pending) = self.pending.take() else {
			return Vec::new();
		};
		let slot = pending.slot.expect("scrollback packer disconnected");
		let (bytes, codec, spares) = slot.finish_in(slab);
		let _ = self.data.set((bytes, codec));
		spares
	}
}

impl Clone for Packed {
	fn clone(&self) -> Self {
		Self { data: OnceCell::from(self.shared()), pending: None }
	}
}

/// How much time packing a page may take.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effort {
	/// LZ4 at most: the terminal waits for this page, or more pages do.
	/// Entropy coding here would slow down a flood of output by a third.
	Quick,
	/// Entropy coding too, for text LZ4 does not shrink.
	Full,
}

/// Encodes `lines` on the current thread and hands the winning compressed slice
/// and codec to `emit`, keeping fast LZ4 when it beats `7/8` of raw and falling
/// back, with [`Effort::Full`], to canonical 11-bit Huffman / UTF-8 codepoint
/// bitpack on high-entropy pages so incompressible text still shrinks 15–35%
/// without taxing fast logs.
fn pack_live_with<R>(lines: &[Line], effort: Effort, emit: impl FnOnce(&[u8], Codec) -> R) -> R {
	let _span = tracing::trace_span!("scrollback_pack", lines = lines.len()).entered();
	#[cfg(native)]
	{
		SCRATCH.with_borrow_mut(|s| {
			s.raw.0.clear();
			let used_live = pack::encode_live(&mut s.raw, lines);
			let base = if used_live { Codec::Live } else { Codec::Wire };
			let raw = &s.raw.0;
			let mut lz4_len = None;
			if pack::looks_compressible(raw)
				&& let Some(lz4) = pack::compress_fast_lz4_into(
					raw,
					&mut s.lz4_out,
					&mut s.fast_table,
					&mut s.lz4_large,
				) {
				if lz4.len() <= raw.len() * 7 / 8 {
					return emit(lz4, base.as_lz4());
				}
				if lz4.len() < raw.len() {
					lz4_len = Some(lz4.len());
				}
			}
			let budget = lz4_len.unwrap_or(raw.len());
			if effort == Effort::Full
				&& let Some(kind) = pack::compress_entropy_into(raw, budget, &mut s.entropy_out)
			{
				return emit(&s.entropy_out, base.as_entropy(kind));
			}
			if let Some(n) = lz4_len {
				return emit(&s.lz4_out[..n], base.as_lz4());
			}
			emit(raw, base)
		})
	}
	#[cfg(wasm)]
	{
		let mut w = Writer::default();
		let used_live = pack::encode_live(&mut w, lines);
		let base = if used_live { Codec::Live } else { Codec::Wire };
		let lz4 = base.as_lz4().compress(&w.0);
		if lz4.len() <= w.0.len() * 7 / 8 {
			return emit(&lz4, base.as_lz4());
		}
		let budget = lz4.len().min(w.0.len());
		let mut ent = Vec::new();
		if effort == Effort::Full
			&& let Some(kind) = pack::compress_entropy_into(&w.0, budget, &mut ent)
		{
			return emit(&ent, base.as_entropy(kind));
		}
		if lz4.len() < w.0.len() {
			return emit(&lz4, base.as_lz4());
		}
		emit(&w.0, base)
	}
}

fn pack_live_in(lines: &[Line], effort: Effort, slab: &mut PageSlab) -> (Bytes, Codec) {
	pack_live_with(lines, effort, |slice, codec| (slab.alloc(slice), codec))
}

fn pack_live_standalone(lines: &[Line], effort: Effort) -> (Bytes, Codec) {
	pack_live_with(lines, effort, |slice, codec| (Bytes::copy_from_slice(slice), codec))
}

#[cfg(native)]
fn pack_live_staged(lines: &[Line], effort: Effort) -> (Vec<u8>, Codec) {
	pack_live_with(lines, effort, |slice, codec| {
		let mut stage = take_stage_buf();
		stage.extend_from_slice(slice);
		(stage, codec)
	})
}

/// Compresses uncompressed `raw` bytes with LZ4 (or entropy coding if LZ4 does
/// not shrink them) whenever that makes them strictly smaller (used by bounded
/// overflow stores).
fn compress_to_smallest(raw: &[u8], base: Codec) -> (Bytes, Codec) {
	#[cfg(native)]
	{
		SCRATCH.with_borrow_mut(|s| {
			let lz4_len =
				pack::compress_live_lz4_into(raw, &mut s.lz4_out, &mut s.lz4_small, &mut s.lz4_large)
					.filter(|lz4| lz4.len() < raw.len())
					.map(<[u8]>::len);
			let budget = lz4_len.unwrap_or(raw.len());
			if let Some(kind) = pack::compress_entropy_into(raw, budget, &mut s.entropy_out) {
				return (Bytes::copy_from_slice(&s.entropy_out), base.as_entropy(kind));
			}
			if let Some(n) = lz4_len {
				return (Bytes::copy_from_slice(&s.lz4_out[..n]), base.as_lz4());
			}
			(Bytes::copy_from_slice(raw), base)
		})
	}
	#[cfg(wasm)]
	{
		let lz4 = base.as_lz4().compress(raw);
		let budget = lz4.len().min(raw.len());
		let mut ent = Vec::new();
		if let Some(kind) = pack::compress_entropy_into(raw, budget, &mut ent) {
			return (Bytes::from(ent), base.as_entropy(kind));
		}
		if lz4.len() < raw.len() {
			(Bytes::from(lz4.into_vec()), base.as_lz4())
		} else {
			(Bytes::copy_from_slice(raw), base)
		}
	}
}

/// Transcodes live, wire, or deflated page bytes directly into deflated
/// snapshot wire bytes without materializing `Line`/`Vec<Cell>`, optionally
/// stripping stale OSC 8 hyperlink ids.
///
/// # Errors
/// When the bytes do not decompress or parse (a corrupt snapshot page).
fn deflate_live(bytes: &[u8], codec: Codec, strip_links: bool) -> Result<Box<[u8]>, Corrupt> {
	#[cfg(native)]
	{
		SCRATCH.with_borrow_mut(|s| {
			let decoded_deflate;
			let raw: &[u8] = if codec.is_compressed_live() {
				codec.decompress_into(bytes, &mut s.decode)?;
				&s.decode
			} else if codec == Codec::Deflate {
				decoded_deflate = codec.decompress(bytes)?;
				&decoded_deflate
			} else {
				bytes
			};
			if !strip_links && codec.is_wire() {
				return Ok(Codec::Deflate.compress(raw));
			}
			s.wire.clear();
			pack::live_to_wire_ex(raw, codec, &mut s.wire, strip_links)?;
			Ok(Codec::Deflate.compress(&s.wire))
		})
	}
	#[cfg(wasm)]
	{
		let decoded;
		let raw = if codec.is_compressed_live() || codec == Codec::Deflate {
			decoded = codec.decompress(bytes)?;
			decoded.as_slice()
		} else {
			bytes
		};
		if !strip_links && codec.is_wire() {
			return Ok(Codec::Deflate.compress(raw));
		}
		let mut wire = Vec::new();
		pack::live_to_wire_ex(raw, codec, &mut wire, strip_links)?;
		Ok(Codec::Deflate.compress(&wire))
	}
}

/// The packer threads and the pages handed to them: how many wait, and how
/// many are unfinished, including pages already evicted.
#[cfg(native)]
struct Packer {
	/// Jobs not started yet, at most [`BACKLOG`].
	waiting:  AtomicUsize,
	/// Jobs not finished yet.
	progress: Arc<Progress>,
	/// Pending job queue and sleeper count; `None` when the OS started no
	/// packer thread.
	queue:    Option<Arc<Queue>>,
}

#[cfg(native)]
#[derive(Default)]
struct Queue {
	inner:    Mutex<QueueState>,
	has_work: Condvar,
}

#[cfg(native)]
#[derive(Default)]
struct QueueState {
	jobs:     VecDeque<Job>,
	sleepers: usize,
}

/// A page handed to a packer thread.
#[cfg(native)]
struct Job {
	/// Shared slot holding the lines and receiving the packed answer.
	slot:       Arc<Slot>,
	completion: Completion,
}

#[cfg(native)]
impl Job {
	/// Packs the page and answers, unless a reader packed it in place first.
	fn run(self) {
		// Bound in this order so unwinding drops job-owned data before
		// publishing completion too.
		let Self { completion, slot } = self;
		PACKER.waiting.fetch_sub(1, Ordering::Relaxed);
		let Some(lines) = slot.take_queued() else {
			// The pages queued before this one are packed all the same.
			slot.wake_owner();
			drop(completion);
			return;
		};
		struct Guard<'a>(&'a Slot, bool);
		impl Drop for Guard<'_> {
			fn drop(&mut self) {
				if !self.1 {
					self.0.disconnect();
				}
			}
		}
		let mut guard = Guard(&slot, false);
		// Pages waiting behind this one mean output outruns the packer; the
		// next that find the queue full pack on the terminal's own thread.
		let effort = if PACKER.waiting.load(Ordering::Relaxed) == 0 {
			Effort::Full
		} else {
			Effort::Quick
		};
		let (bytes, codec) = pack_live_staged(&lines, effort);
		let mut spares = Vec::with_capacity(lines.len());
		for line in lines {
			spares.push(line.into_buffer());
		}
		slot.finish(bytes, codec, spares);
		guard.1 = true;
		drop(guard);
		slot.wake_owner();
		drop(slot);
		drop(completion);
	}
}

#[cfg(native)]
#[derive(Default)]
struct Progress {
	outstanding: AtomicUsize,
	waiters:     AtomicUsize,
	lock:        Mutex<()>,
	settled:     Condvar,
}

#[cfg(native)]
impl Progress {
	fn begin(self: &Arc<Self>) -> Completion {
		self.outstanding.fetch_add(1, Ordering::Relaxed);
		Completion(Arc::clone(self))
	}

	#[cfg(any(test, feature = "bench"))]
	fn settle(&self) {
		if self.outstanding.load(Ordering::Acquire) == 0 {
			return;
		}
		self.waiters.fetch_add(1, Ordering::SeqCst);
		let mut guard = self.lock.lock();
		while self.outstanding.load(Ordering::SeqCst) != 0 {
			self.settled.wait(&mut guard);
		}
		drop(guard);
		self.waiters.fetch_sub(1, Ordering::Relaxed);
	}
}

#[cfg(native)]
struct Completion(Arc<Progress>);

#[cfg(native)]
impl Drop for Completion {
	fn drop(&mut self) {
		if self.0.outstanding.fetch_sub(1, Ordering::SeqCst) == 1
			&& self.0.waiters.load(Ordering::SeqCst) != 0
		{
			let _guard = self.0.lock.lock();
			self.0.settled.notify_all();
		}
	}
}

#[cfg(native)]
static PACKER: LazyLock<Packer> = LazyLock::new(|| {
	let queue = Arc::new(Queue::default());
	let mut started = 0;
	for i in 0..PACKERS {
		let queue = Arc::clone(&queue);
		let thread = Builder::new(format!("term-packer-{i}"), Qos::User).spawn(move || {
			loop {
				let job = {
					let mut state = queue.inner.lock();
					loop {
						if let Some(job) = state.jobs.pop_front() {
							break job;
						}
						state.sleepers += 1;
						queue.has_work.wait(&mut state);
						state.sleepers -= 1;
					}
				};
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
		queue:    (started > 0).then_some(queue),
	}
});

#[cfg(native)]
struct Scratch {
	/// Encoded [`Codec::Live`] bytes before compression/slab copy.
	raw:         Writer,
	/// Reusable LZ4 output buffer (4-byte LE size prefix + block).
	lz4_out:     Vec<u8>,
	/// Reusable Huffman / UTF-8 bitpack output buffer.
	entropy_out: Vec<u8>,
	/// Reusable 8 KiB L1-resident hash table for fast live LZ4 compression.
	fast_table:  Box<[u16; 4096]>,
	/// Reusable 8 KiB LZ4 hash table for full-effort overflow compression.
	lz4_small:   lz4_flex::block::CompressTable,
	/// Lazily allocated 16 KiB LZ4 hash table for pages at or over 64 KiB.
	lz4_large:   Option<lz4_flex::block::CompressTable>,
	/// Transcoded wire bytes during snapshot saves.
	wire:        Vec<u8>,
	/// Decompressed [`Codec::Live`] bytes during snapshot saves.
	decode:      Vec<u8>,
}

#[cfg(native)]
impl Default for Scratch {
	fn default() -> Self {
		Self {
			raw:         Writer::default(),
			lz4_out:     Vec::new(),
			entropy_out: Vec::new(),
			fast_table:  Box::new([0; 4096]),
			lz4_small:   lz4_flex::block::CompressTable::small(),
			lz4_large:   None,
			wire:        Vec::new(),
			decode:      Vec::new(),
		}
	}
}

#[cfg(native)]
thread_local! {
	/// Per-thread packing and snapshot-transcoding scratch buffers, reused page to page.
	static SCRATCH: RefCell<Scratch> = RefCell::default();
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
fn send(lines: Vec<Line>) -> Result<Arc<Slot>, Vec<Line>> {
	if stencil_time::clock::pinned().is_some() {
		return Err(lines);
	}
	let packer = &*PACKER;
	let Some(queue) = &packer.queue else {
		return Err(lines);
	};
	if packer.waiting.fetch_add(1, Ordering::Relaxed) >= BACKLOG {
		packer.waiting.fetch_sub(1, Ordering::Relaxed);
		return Err(lines);
	}
	let slot = Slot::queued(lines);
	let job = Job { slot: Arc::clone(&slot), completion: packer.progress.begin() };
	let wake = {
		let mut state = queue.inner.lock();
		state.jobs.push_back(job);
		state.sleepers > 0
	};
	if wake {
		queue.has_work.notify_one();
	}
	Ok(slot)
}

/// Hands a batch of pages to the packer thread under one queue lock and at
/// most one condvar wakeup; pages that exceed [`BACKLOG`] pack in place after
/// admitted jobs are published so the worker runs concurrently with fallback
/// packing.
#[cfg(native)]
fn send_batch(pages: Vec<Vec<Line>>, slab: &mut PageSlab) -> Vec<Packed> {
	if pages.len() <= 1 || stencil_time::clock::pinned().is_some() {
		return pages
			.into_iter()
			.map(|p| Packed::lines_in(p, slab))
			.collect();
	}
	let packer = &*PACKER;
	let Some(queue) = &packer.queue else {
		return pages
			.into_iter()
			.map(|p| Packed::here_in(p, slab))
			.collect();
	};
	let mut out: Vec<Option<Packed>> = Vec::with_capacity(pages.len());
	let mut queued_jobs = Vec::with_capacity(pages.len());
	let mut overflow = Vec::new();
	for (idx, lines) in pages.into_iter().enumerate() {
		if packer.waiting.fetch_add(1, Ordering::Relaxed) >= BACKLOG {
			packer.waiting.fetch_sub(1, Ordering::Relaxed);
			out.push(None);
			overflow.push((idx, lines));
		} else {
			let slot = Slot::queued(lines);
			queued_jobs
				.push(Job { slot: Arc::clone(&slot), completion: packer.progress.begin() });
			out.push(Some(Packed {
				data:    OnceCell::new(),
				pending: Some(Box::new(Pending { slot: Some(slot), spares: Vec::new() })),
			}));
		}
	}
	if !queued_jobs.is_empty() {
		let wake = {
			let mut state = queue.inner.lock();
			state.jobs.extend(queued_jobs);
			state.sleepers > 0
		};
		if wake {
			queue.has_work.notify_one();
		}
	}
	for (idx, lines) in overflow {
		out[idx] = Some(Packed::here_in(lines, slab));
	}
	out.into_iter()
		.map(|packed| packed.expect("every batch page was populated"))
		.collect()
}

/// No threads: the page packs in place.
#[cfg(wasm)]
const fn send(lines: Vec<Line>) -> Result<Arc<Slot>, Vec<Line>> {
	Err(lines)
}

#[cfg(wasm)]
fn send_batch(pages: Vec<Vec<Line>>, slab: &mut PageSlab) -> Vec<Packed> {
	pages
		.into_iter()
		.map(|p| Packed::here_in(p, slab))
		.collect()
}

#[cfg(all(test, native))]
mod tests {
	use std::time::Duration;

	use super::*;
	use crate::cell::Color;

	/// A page whose job took its lines and answers through `slot`.
	fn taken() -> (Arc<Slot>, Packed) {
		let slot = Arc::new(Slot {
			done:  AtomicBool::new(false),
			state: Mutex::new(SlotState::Running),
			wake:  Condvar::new(),
			owner: Mutex::new(Wake::Noop),
		});
		let packed = Packed {
			data:    OnceCell::new(),
			pending: Some(Box::new(Pending { slot: Some(Arc::clone(&slot)), spares: Vec::new() })),
		};
		(slot, packed)
	}

	#[test]
	fn a_page_too_large_for_a_slab_is_not_kept_after_it_leaves() {
		let mut slab = PageSlab::default();
		let small = slab.alloc(&[1; 100]);
		let retained = slab.retained_bytes();
		let large = vec![7; 4 * SLAB_MAX_BYTES];
		let page = slab.alloc(&large);
		assert_eq!(page, large);
		assert_eq!(slab.retained_bytes(), retained, "the current slab stays in use");
		slab.recycle(page);
		assert_eq!(slab.retained_bytes(), retained, "the page's allocation is no spare");
		assert_eq!(small, [1u8; 100].as_slice());
	}

	#[test]
	fn live_results_distinguish_pending_cached_and_disconnected() {
		let mut slab = PageSlab::default();
		let (slot, mut packed) = taken();
		assert!(packed.poll(&mut slab).is_none());
		let lines = vec![Line::blank(2, Color::Indexed(4))];
		let mut raw = Writer::default();
		pack::encode_live(&mut raw, &lines);
		let bytes = raw.0.clone();
		slot.finish(bytes.clone(), Codec::Live, Vec::new());
		assert_eq!(packed.bytes(), bytes.as_slice());
		assert_eq!(packed.poll(&mut slab), Some(Vec::new()));
		assert_eq!(packed.decode_lines().expect("valid"), lines);
		let deflated = packed.deflated(false).expect("transcodes");
		assert_eq!(pack::unpack_lines(&deflated).expect("valid"), lines);

		for read_bytes in [true, false] {
			let (slot, mut packed) = taken();
			slot.disconnect();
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
		let slot = Slot::queued(lines.clone());
		let mut packed = Packed {
			data:    OnceCell::new(),
			pending: Some(Box::new(Pending { slot: Some(Arc::clone(&slot)), spares: Vec::new() })),
		};
		assert!(packed.poll(&mut slab).is_none(), "the job has not answered");
		assert_eq!(packed.decode_lines().expect("valid"), lines);
		// The job finds its lines already taken.
		assert!(slot.take_queued().is_none());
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
		assert_eq!(progress.outstanding.load(Ordering::Acquire), 0);
		settle();
	}

	#[test]
	fn resolving_a_finished_job_releases_its_cell_buffers() {
		let mut slab = PageSlab::default();
		let (slot, mut packed) = taken();
		let lines = vec![Line::blank(80, Color::Indexed(4)); 4];
		let mut raw = Writer::default();
		pack::encode_live(&mut raw, &lines);
		let bytes = raw.0.clone();
		let spares: Vec<Buffer> = lines.clone().into_iter().map(Line::into_buffer).collect();
		slot.finish(bytes.clone(), Codec::Live, spares);
		// Resolving via `bytes()` (the path overflow `Store::push_page` takes
		// after an incomplete `poll()`) must consume `SlotState::Done` and
		// release the recycled cell buffers rather than retaining them inside
		// `Slot`.
		assert_eq!(packed.bytes(), bytes.as_slice());
		assert!(matches!(*slot.state.lock(), SlotState::Taken));
		assert_eq!(packed.poll(&mut slab), Some(Vec::new()));
		assert_eq!(packed.decode_lines().expect("valid"), lines);
	}

	#[test]
	fn send_batch_preserves_order_across_queued_and_overflow_pages() {
		let mut slab = PageSlab::default();
		let pages: Vec<Vec<Line>> = (0..BACKLOG + 4)
			.map(|i| vec![Line::blank(4, Color::Indexed((i % 200) as u8)); 2])
			.collect();
		let packed = Packed::batch_in(pages.clone(), &mut slab);
		assert_eq!(packed.len(), pages.len());
		for (got, expected) in packed.iter().zip(&pages) {
			assert_eq!(got.decode_lines().expect("valid"), *expected);
		}
		settle();
	}
}
