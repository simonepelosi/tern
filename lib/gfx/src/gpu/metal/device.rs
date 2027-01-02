//! An open Metal device ([`Device`]): resources, writes, submissions and
//! the state every handle of it shares ([`Shared`]).

use std::{
	collections::VecDeque,
	fmt,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
	},
};

use objc2::{
	available,
	rc::{Retained, autoreleasepool},
	runtime::{NSObjectProtocol, ProtocolObject},
};
use objc2_metal::{
	MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
	MTLCommandQueue, MTLCompareFunction, MTLCounterSamplingPoint, MTLCounterSet,
	MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLGPUFamily, MTLLanguageVersion,
	MTLOrigin, MTLPurgeableState, MTLResource, MTLResourceOptions, MTLSize,
};
use parking_lot::{Condvar, Mutex};
use stencil_thread::PriorityMutex;

use super::{
	Metal, Obj,
	archive::Archive,
	commands::{Commands, PassPool, RecordingPool},
	done::{self, Done},
	pipeline::{self, Layout, Pipeline, Shader},
	resources::{self, Bindings, Buffer, Sampler, Texture},
	stopwatch::Stopwatch,
	stream::Stream,
	surface::{Drawable, Surface},
	upload::Uploads,
};
use crate::gpu::{
	backend,
	faults::Faults,
	types::{
		Bind, BufferDesc, BufferUses, Caps, Error, Format, LayoutDesc, PipelineDesc, SamplerDesc,
		SurfaceTarget, TextureDesc, TextureWrite,
	},
};

/// Most command buffers made and not yet completed, the queue's limit:
/// past it Metal makes a new one wait for one to complete, which never
/// comes if the waiting thread holds the uncommitted ones. The backend
/// refuses a command buffer past it instead ([`Shared::command_buffer`]).
const MAX_COMMAND_BUFFERS: usize = 4096;

/// Most bytes of readback staging a device keeps for the next readback.
const READBACK_KEEP: usize = 16 << 20;

/// Shared memory a readback's blit writes and the CPU then reads.
type Staging = Obj<ProtocolObject<dyn MTLBuffer>>;

/// An open Metal device. Cloning shares it.
#[derive(Clone)]
pub struct Device {
	shared: Arc<Shared>,
}

#[cfg(test)]
impl Device {
	/// The state its surfaces and resources share, for the backend's tests.
	pub(super) const fn shared(&self) -> &Arc<Shared> {
		&self.shared
	}
}

impl fmt::Debug for Device {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Device")
			.field("caps", &self.shared.caps)
			.finish_non_exhaustive()
	}
}

/// One Metal device's resources and health, shared by all its queues.
pub(super) struct Hardware {
	pub(super) raw:          Retained<ProtocolObject<dyn MTLDevice>>,
	pub(super) caps:         Caps,
	/// The CPU and GPU share memory: resources the CPU writes are read by
	/// the GPU in place.
	pub(super) unified:      bool,
	/// Attachments that are never loaded or stored can have no memory.
	pub(super) memoryless:   bool,
	/// Textures the CPU can write in place (Apple GPUs; not the iOS
	/// simulator's, whose textures are private, nor a virtual machine's
	/// paravirtual device, whose CPU writes put back texels the GPU wrote):
	/// those the front end writes and never renders into are made shared, for
	/// [`Quiet::write`].
	pub(super) cpu_textures: bool,
	/// The work of every lane that a CPU write in place could race.
	pub(super) quiet:        Arc<Quiet>,
	/// The MSL version shaders are written in and compiled with. Stored
	/// atomically so a stale disk-cached version can be invalidated and
	/// re-probed once if Metal rejects it.
	msl:                     AtomicUsize,
	/// Whether [`Self::msl`] came from the disk cache without probing the
	/// live compiler yet.
	msl_from_cache:          AtomicBool,
	/// Serializes one-shot MSL re-probing after a compiler rejection.
	msl_reprobe:             Mutex<()>,
	pub(super) faults:       Arc<Faults>,
	failures:                AtomicU64,
	hangs:                   AtomicU64,
	lost:                    AtomicBool,
	lost_reason:             Mutex<Option<String>>,
	/// Depth states by [`pipeline::depth_index`].
	pub(super) depth_states: [Retained<ProtocolObject<dyn MTLDepthStencilState>>; 4],
	/// The counter set for pass timestamps, where passes sample at their
	/// boundaries.
	pub(super) timestamps:   Option<Retained<ProtocolObject<dyn MTLCounterSet>>>,
	/// Nanoseconds per GPU timestamp tick.
	pub(super) tick_ns:      f64,
	/// One archive for all pipelines on this device, saved once at teardown.
	pub(super) archive:      Option<Arc<Archive>>,
}

/// One submission lane: every recorder and writer on this queue shares
/// its ordering, staging pool and completion serials.
pub(super) struct Shared {
	hardware:               Arc<Hardware>,
	pub(super) queue:       Retained<ProtocolObject<dyn MTLCommandQueue>>,
	/// Command buffers committed and not completed. Apart from the rest,
	/// so a completion handler lets go of the device before it says the
	/// buffer completed: once [`Device::wait`] returns, no handler holds
	/// the device, and dropping its last handle drops it there and then
	/// (writing its binary archive).
	pub(super) flight:      Arc<Flight>,
	/// Command buffers made and not yet completed or dropped.
	outstanding:            AtomicUsize,
	/// Buffer and texture writes waiting for the next submission; priority
	/// inheritance lets UI writers and couriers lend priority to the holder.
	uploads:                PriorityMutex<Uploads>,
	/// A taken batch must reach the queue before another submission may
	/// take later writes. Writers can continue staging during encoding.
	/// Priority inheritance lets the UI and couriers lend priority to the
	/// holder while it encodes and commits a fused batch.
	upload_order:           PriorityMutex<()>,
	/// Window recordings' storage between frames.
	pub(super) recordings:  RecordingPool,
	/// The pass descriptor and attachment objects for the next recorder.
	pub(super) pass_setups: PassPool,
	/// The largest readback staging buffer of at most [`READBACK_KEEP`]
	/// bytes, idle: the next readback that fits copies into it.
	readback:               Mutex<Option<Staging>>,
}

impl std::ops::Deref for Shared {
	type Target = Hardware;

	fn deref(&self) -> &Hardware {
		&self.hardware
	}
}

/// The command buffers in flight, which [`Device::wait`] waits out, by
/// serial: the order they were committed in, from 1.
#[derive(Default)]
pub(super) struct Flight {
	books: Mutex<Books>,
	idle:  Condvar,
}

/// [`Flight`]'s books.
#[derive(Default)]
struct Books {
	/// The serial of the last command buffer committed.
	committed: u64,
	/// The serials of those committed and not completed, ascending.
	pending:   VecDeque<u64>,
}

impl Flight {
	/// A command buffer is about to be committed; returns its serial.
	pub(super) fn enter(&self) -> u64 {
		let mut books = self.books.lock();
		books.committed += 1;
		let serial = books.committed;
		books.pending.push_back(serial);
		serial
	}

	/// The command buffer of `serial` completed.
	pub(super) fn leave(&self, serial: u64) {
		let mut books = self.books.lock();
		// Buffers of one queue complete in order, so it is mostly the first.
		if let Some(at) = books.pending.iter().position(|&s| s == serial) {
			books.pending.remove(at);
		}
		if books.pending.front().is_none_or(|first| *first > serial) {
			self.idle.notify_all();
		}
	}

	/// The serial of the last command buffer committed (0: none yet).
	pub(super) fn committed(&self) -> u64 {
		self.books.lock().committed
	}

	/// The highest serial up to which every command buffer completed.
	pub(super) fn completed(&self) -> u64 {
		let books = self.books.lock();
		books
			.pending
			.front()
			.map_or(books.committed, |first| first - 1)
	}

	/// Waits only for the prefix committed at entry. Later submissions on
	/// a shared fallback queue cannot keep this waiter from returning.
	fn wait_prefix(&self) {
		let mut books = self.books.lock();
		let prefix = books.committed;
		while books.pending.front().is_some_and(|first| *first <= prefix) {
			self.idle.wait(&mut books);
		}
	}

	/// Blocks until every command buffer committed so far completed (and
	/// whatever was committed meanwhile).
	pub(super) fn wait_idle(&self) {
		let mut books = self.books.lock();
		while !books.pending.is_empty() {
			self.idle.wait(&mut books);
		}
	}
}

/// What a CPU write into memory the GPU reads in place could race or
/// overtake, counted over every lane of a device: command buffers committed
/// and not completed, staged writes not yet taken, and submissions from
/// taking staged writes to their last commit. [`Self::write`] runs only
/// while there is none, which is where a staged copy would land too.
#[derive(Debug, Default)]
pub(super) struct Quiet(PriorityMutex<u64>);

/// One count of a [`Quiet`]'s, given back when dropped.
pub(super) struct Busy(Arc<Quiet>);

impl Quiet {
	/// Counts work until the returned guard drops. Waits out a write in
	/// progress: the work counted starts after it.
	pub(super) fn busy(self: &Arc<Self>) -> Busy {
		*self.0.lock() += 1;
		Busy(Arc::clone(self))
	}

	/// Runs `write`, the CPU writing memory the GPU reads in place, while
	/// nothing is counted, holding off new counts until it returns: one
	/// write at a time on all lanes. `None`, `write` not run, otherwise.
	pub(super) fn write<R>(&self, write: impl FnOnce() -> R) -> Option<R> {
		let count = self.0.lock();
		let ran = (*count == 0).then(write);
		drop(count);
		ran
	}
}

impl Drop for Busy {
	fn drop(&mut self) {
		*self.0.0.lock() -= 1;
	}
}

/// `MTLCommandBufferErrorTimeout` and `MTLCommandBufferErrorAccessRevoked`:
/// the command buffer ran past the GPU watchdog, or macOS ignores the
/// process's GPU work after it caused too many errors.
const HANG_CODES: [isize; 2] = [2, 4];
/// `MTLCommandBufferErrorOutOfMemory`.
const OUT_OF_MEMORY: isize = 8;
/// `MTLCommandBufferErrorDeviceRemoved`.
const DEVICE_REMOVED: isize = 11;

/// Whether `raw` belongs to `family`, where Metal can tell (macOS 10.15,
/// iOS 13).
fn family(raw: &ProtocolObject<dyn MTLDevice>, family: MTLGPUFamily) -> bool {
	available!(macos = 10.15, ios = 13.0) && raw.supportsFamily(family)
}

/// A depth state comparing with `compare`, writing depth or not.
fn depth_state(
	raw: &ProtocolObject<dyn MTLDevice>,
	compare: MTLCompareFunction,
	write: bool,
) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, Error> {
	let desc = MTLDepthStencilDescriptor::new();
	desc.setDepthCompareFunction(compare);
	desc.setDepthWriteEnabled(write);
	raw.newDepthStencilStateWithDescriptor(&desc)
		.ok_or_else(|| {
			Error::Device(stencil_i18n::tr!("error.metal_made_no_depth_state").into_owned())
		})
}

impl Device {
	/// Creates a recorder for a window frame the courier will encode.
	pub(in crate::gpu) fn recorded_commands(&self) -> Commands {
		Commands::recorded(Arc::clone(&self.shared))
	}

	/// A sampled texture over `surface`'s texels, `size` texels of
	/// [`Format::Bgra8`].
	///
	/// # Errors
	/// When `surface` holds no 4-byte texels or Metal makes no texture of it.
	#[cfg(target_os = "macos")]
	pub(in crate::gpu) fn iosurface_texture(
		&self,
		label: &str,
		surface: &objc2_io_surface::IOSurfaceRef,
		size: [u32; 2],
	) -> Result<Texture, Error> {
		autoreleasepool(|_| resources::iosurface_texture(&self.shared, label, surface, size))
	}

	/// Lets the system take `texture`'s memory whenever it runs short
	/// (`volatile`: it no longer counts toward the process's footprint), or
	/// keeps it from then on. Whether its texels are still there.
	pub(in crate::gpu) fn set_volatile(texture: &Texture, volatile: bool) -> bool {
		let state = if volatile {
			MTLPurgeableState::Volatile
		} else {
			MTLPurgeableState::NonVolatile
		};
		texture.raw().setPurgeableState(state) != MTLPurgeableState::Empty
	}

	#[cfg(test)]
	pub(in crate::gpu) fn purge(texture: &Texture) {
		texture.raw().setPurgeableState(MTLPurgeableState::Empty);
	}

	fn queue(
		raw: &ProtocolObject<dyn MTLDevice>,
	) -> Option<Retained<ProtocolObject<dyn MTLCommandQueue>>> {
		raw.newCommandQueueWithMaxCommandBufferCount(MAX_COMMAND_BUFFERS)
	}

	fn on_queue(
		hardware: Arc<Hardware>,
		queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
	) -> Self {
		Self {
			shared: Arc::new(Shared {
				hardware,
				queue,
				flight: Arc::default(),
				outstanding: AtomicUsize::new(0),
				uploads: PriorityMutex::new(Uploads::default()),
				upload_order: PriorityMutex::default(),
				recordings: RecordingPool::default(),
				pass_setups: PassPool::default(),
				readback: Mutex::new(None),
			}),
		}
	}

	/// Opens `raw`.
	pub(super) fn open(
		raw: &Retained<ProtocolObject<dyn MTLDevice>>,
		faults: Arc<Faults>,
	) -> Result<Self, Error> {
		autoreleasepool(|_| {
			let raw = Retained::clone(raw);
			let queue = Self::queue(&raw).ok_or_else(|| {
				Error::Device(stencil_i18n::tr!(
					"error.no_command_queue",
					detail = raw.name().to_string()
				))
			})?;
			// A launch whose shader cache misses compiles dozens of libraries
			// at once, and Metal's compiler runs only a few at a time unless
			// told to use more threads (from macOS 13.3, iOS 16.4).
			if raw.respondsToSelector(objc2::sel!(setShouldMaximizeConcurrentCompilation:)) {
				raw.setShouldMaximizeConcurrentCompilation(true);
				tracing::debug!(
					tasks = raw.maximumConcurrentCompilationTaskCount(),
					"Metal compiles concurrently"
				);
			}
			// Only macOS has managed storage: the iOS simulator's device,
			// which says it has no unified memory, takes shared buffers too.
			let unified = raw.hasUnifiedMemory() || cfg!(not(target_os = "macos"));
			let memoryless = family(&raw, MTLGPUFamily::Apple1);
			let name = raw.name().to_string();
			// A macOS guest's "Apple Paravirtual device" claims Apple GPU
			// families and unified memory, yet a CPU write into a shared
			// texture hands the host the guest's copy of all of it, which
			// lacks what blits wrote since: a staged write before an in-place
			// one is lost. Its buffers stay coherent.
			let cpu_textures =
				memoryless && !cfg!(target_abi = "sim") && !name.contains("Paravirtual");
			let (msl, msl_from_cache) = pipeline::newest_msl(&raw);
			let archive = Archive::open(&raw, msl);
			let samples = [2, 4, 8]
				.into_iter()
				.filter(|&count| raw.supportsTextureSampleCount(count))
				.fold(1 << 1, |bits, count| bits | (1 << count));
			// Apple's feature tables: 32768 texels wide from the Apple10 family
			// (M5, A19), 16384 on every Mac and from the A9, else 8192.
			let max_texture_size = if family(&raw, MTLGPUFamily::Apple10) {
				32768
			} else if cfg!(target_os = "macos") || family(&raw, MTLGPUFamily::Apple3) {
				16384
			} else {
				8192
			};
			let timestamps = timestamp_counters(&raw);
			let caps = Caps {
				max_texture_size,
				max_layers: 2048,
				samples,
				depth_samples: samples,
				transient_free: memoryless,
				max_anisotropy: 16,
				fragment_storage: if picks_between_buffers(&raw) {
					// Storage arrays are buffers of the stage's argument table.
					u32::from(pipeline::MAX_BUFFERS)
				} else {
					// The per-frame arrays alone: paths then read their rows
					// from one buffer (`path_inline.wgsl`).
					3
				},
				timestamps: timestamps.is_some(),
				parallel_pipelines: true,
				parallel_recording: true,
			};
			// Intel GPUs tick at 12 MHz; Apple and AMD GPUs count nanoseconds.
			let tick_ns = if name.starts_with("Intel") {
				83.333
			} else {
				1.0
			};
			let depth_states = [
				depth_state(&raw, MTLCompareFunction::Less, false)?,
				depth_state(&raw, MTLCompareFunction::Less, true)?,
				depth_state(&raw, MTLCompareFunction::Always, false)?,
				depth_state(&raw, MTLCompareFunction::Always, true)?,
			];
			let hardware = Arc::new(Hardware {
				raw,
				caps,
				unified,
				memoryless,
				cpu_textures,
				quiet: Arc::default(),
				msl: AtomicUsize::new(msl.0),
				msl_from_cache: AtomicBool::new(msl_from_cache),
				msl_reprobe: Mutex::new(()),
				faults,
				failures: AtomicU64::new(0),
				hangs: AtomicU64::new(0),
				lost: AtomicBool::new(false),
				lost_reason: Mutex::new(None),
				depth_states,
				timestamps,
				tick_ns,
				archive,
			});
			Ok(Self::on_queue(hardware, queue))
		})
	}
}

impl Hardware {
	/// Current MSL language version used for shader translation and
	/// compilation.
	pub(super) fn msl(&self) -> MTLLanguageVersion {
		MTLLanguageVersion(self.msl.load(Ordering::Acquire))
	}

	/// Invalidates a disk-cached MSL version and re-probes the live compiler
	/// once when a shader compiled with `attempted` is rejected (e.g. a
	/// root-patched Mac whose driver/compiler changed without changing the OS
	/// build string or GPU name). Returns `true` if the active MSL version
	/// changed and callers should retry with [`Self::msl`].
	pub(super) fn reprobe_msl(&self, attempted: MTLLanguageVersion) -> bool {
		if self.msl() != attempted {
			return true;
		}
		// Waits out a probe under way: its version is worth a retry.
		let _guard = self.msl_reprobe.lock();
		if self.msl() != attempted {
			return true;
		}
		if !self.msl_from_cache.swap(false, Ordering::AcqRel) {
			return false;
		}
		let reprobed = pipeline::reprobe_msl(&self.raw);
		self.msl.store(reprobed.0, Ordering::Release);
		reprobed != attempted
	}
}

/// Whether a shader of `raw` can choose at run time which of two buffers it
/// reads. Intel's driver for GPUs before the Mac2 family (seen on Haswell's
/// Iris 5100, on an OCLP Mac) reads the same one whatever the condition, so
/// paths kept in the path store vanished.
fn picks_between_buffers(raw: &ProtocolObject<dyn MTLDevice>) -> bool {
	!raw.name().to_string().starts_with("Intel") || family(raw, MTLGPUFamily::Mac2)
}

/// The timestamp counter set of `raw`, where passes can sample it at their
/// boundaries (Apple GPUs; macOS 11, iOS 14).
fn timestamp_counters(
	raw: &ProtocolObject<dyn MTLDevice>,
) -> Option<Retained<ProtocolObject<dyn MTLCounterSet>>> {
	if !available!(macos = 11.0, ios = 14.0)
		|| !raw.supportsCounterSampling(MTLCounterSamplingPoint::AtStageBoundary)
	{
		return None;
	}
	// SAFETY: `MTLCommonCounterSetTimestamp` is an immutable string Metal
	// exports.
	let name = unsafe { objc2_metal::MTLCommonCounterSetTimestamp };
	raw.counterSets()?
		.to_vec()
		.into_iter()
		.find(|set| &*set.name() == name)
}

impl Shared {
	/// Commits pending writes and waits for an earlier fused batch to be
	/// committed, without waiting for GPU completion.
	fn flush_uploads(self: &Arc<Self>) {
		let _busy = self.quiet.busy();
		let _order = self.upload_order.lock();
		let batch = self.uploads.lock().take();
		if let Some((buffer, staged)) = batch {
			done::commit(self, &buffer, Done { staged, ..Done::default() });
		}
	}

	/// Counts `buffer`, which completed with an error, and raises it.
	pub(super) fn failed(&self, buffer: &ProtocolObject<dyn MTLCommandBuffer>) {
		self.failures.fetch_add(1, Ordering::Relaxed);
		let error = buffer.error();
		let code = error.as_ref().map_or(0, |error| error.code());
		// SAFETY: `MTLCommandBufferErrorDomain` is an immutable string Metal
		// exports.
		let domain = unsafe { objc2_metal::MTLCommandBufferErrorDomain };
		let metal = error
			.as_ref()
			.is_some_and(|error| &*error.domain() == domain);
		if metal && HANG_CODES.contains(&code) {
			self.hangs.fetch_add(1, Ordering::Relaxed);
		}
		let label = buffer.label().map_or_default(|label| label.to_string());
		let message =
			format!("Metal command buffer \"{label}\" failed: {}", done::Described(error.as_deref()));
		if metal && code == DEVICE_REMOVED {
			*self.lost_reason.lock() = Some(message.clone());
			self.lost.store(true, Ordering::Relaxed);
		}
		self.faults.raise(if metal && code == OUT_OF_MEMORY {
			Error::OutOfMemory(message)
		} else {
			Error::Gpu(message)
		});
	}

	/// A new command buffer of the queue, which counts against
	/// [`MAX_COMMAND_BUFFERS`] until it completed ([`done::commit`]) or was
	/// dropped uncommitted ([`Self::release_command_buffer`]). Refused at
	/// the limit rather than waiting for Metal to free one: recorders held
	/// and never submitted would make that wait forever.
	pub(super) fn command_buffer(&self) -> Result<Obj<ProtocolObject<dyn MTLCommandBuffer>>, Error> {
		let outstanding = self.outstanding.fetch_add(1, Ordering::AcqRel);
		if outstanding >= MAX_COMMAND_BUFFERS {
			self.release_command_buffer();
			return Err(Error::Gpu(format!(
				"{outstanding} Metal command buffers outstanding, the queue's limit: recorders must \
				 be submitted or dropped"
			)));
		}
		let made = self.queue.commandBuffer().map(Obj);
		if made.is_none() {
			self.release_command_buffer();
		}
		made.ok_or_else(|| {
			Error::Gpu(stencil_i18n::tr!("error.metal_made_no_command_buffer").into_owned())
		})
	}

	/// A command buffer [`Self::command_buffer`] made completed, or went
	/// uncommitted.
	pub(super) fn release_command_buffer(&self) {
		self.outstanding.fetch_sub(1, Ordering::AcqRel);
	}

	/// Shared memory of at least `len` bytes for a readback: the idle
	/// staging buffer when it is large enough, else a new one.
	fn readback_staging(&self, len: usize) -> Result<Staging, Error> {
		let kept = self.readback.lock().take_if(|kept| kept.length() >= len);
		if let Some(kept) = kept {
			return Ok(kept);
		}
		self
			.raw
			.newBufferWithLength_options(len.max(1), MTLResourceOptions::StorageModeShared)
			.map(Obj)
			.ok_or_else(|| {
				Error::OutOfMemory(stencil_i18n::tr!("error.readback_of_bytes", len = len.to_string()))
			})
	}

	/// Keeps `staging`, which no readback uses any more, for the next one:
	/// when within [`READBACK_KEEP`] and larger than the buffer kept.
	fn keep_readback(&self, staging: Staging) {
		if staging.length() > READBACK_KEEP {
			return;
		}
		let mut kept = self.readback.lock();
		if kept
			.as_ref()
			.is_none_or(|kept| kept.length() < staging.length())
		{
			*kept = Some(staging);
		}
	}

	/// Copies `width`×`height` texels from (`x`, `y`) of mip 0 of `texture`
	/// (inside it) into `staging`, rows `stride` bytes apart (`len` bytes in
	/// all, which `staging` holds), waits for the copy and returns the
	/// texels, `row` bytes a row.
	///
	/// # Errors
	/// When Metal makes no command buffer or blit encoder, or the copy's
	/// command buffer fails.
	fn read_into(
		self: &Arc<Self>,
		staging: &ProtocolObject<dyn MTLBuffer>,
		texture: &Texture,
		[x, y, width, height]: [u32; 4],
		row: usize,
		stride: usize,
		len: usize,
	) -> Result<Vec<u8>, Error> {
		let buffer = self.command_buffer()?;
		let Some(blit) = buffer.blitCommandEncoder() else {
			self.release_command_buffer();
			return Err(Error::Gpu(
				stencil_i18n::tr!("error.metal_made_no_blit_encoder").into_owned(),
			));
		};
		// SAFETY: the rect lies inside mip 0 of the texture (the caller checked),
		// and the buffer holds at least `height` rows of `stride` bytes.
		unsafe {
			blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
				texture.raw(),
				0,
				0,
				MTLOrigin { x: x as usize, y: y as usize, z: 0 },
				MTLSize { width: width as usize, height: height as usize, depth: 1 },
				staging,
				0,
				stride,
				len,
			);
		}
		blit.endEncoding();
		done::commit(self, &buffer, Done::default());
		buffer.waitUntilCompleted();
		if buffer.status() != MTLCommandBufferStatus::Completed {
			return Err(Error::Gpu(
				stencil_i18n::tr!("error.the_readback_s_command_buffer_failed").into_owned(),
			));
		}
		let mut texels = Vec::with_capacity(row * height as usize);
		// SAFETY: the copy completed, and nothing else writes the buffer while
		// this readback holds it: its first `len` bytes are the texels with
		// their row padding.
		let copied = unsafe {
			std::slice::from_raw_parts(staging.contents().as_ptr().cast::<u8>().cast_const(), len)
		};
		for line in copied.chunks(stride) {
			texels.extend_from_slice(&line[..row]);
		}
		Ok(texels)
	}

	/// The storage of buffers the GPU reads and copies write: shared where
	/// the GPU reads system memory in place, managed (a copy in video memory
	/// Metal fills from the contents a buffer is made with) on a discrete
	/// GPU, which only macOS has.
	pub(super) fn buffer_storage(&self) -> MTLResourceOptions {
		if self.unified {
			MTLResourceOptions::StorageModeShared
		} else {
			MTLResourceOptions::StorageModeManaged
		}
	}
}

impl backend::Device<Metal> for Device {
	const PREFETCHES: bool = true;

	fn background(&self) -> Option<Self> {
		// Graphics queues have no public priority setting. The worker's CPU
		// QoS and its one-tile completion gate bound interference instead.
		autoreleasepool(|_| {
			let queue = Self::queue(&self.shared.raw)?;
			Some(Self::on_queue(Arc::clone(&self.shared.hardware), queue))
		})
	}

	fn finish_background(&self) {
		self.shared.flush_uploads();
		self.shared.flight.wait_prefix();
	}

	fn caps(&self) -> Caps {
		self.shared.caps
	}

	fn texture(&self, desc: &TextureDesc<'_>) -> Result<Texture, Error> {
		autoreleasepool(|_| resources::texture(&self.shared, desc))
	}

	fn sampler(&self, desc: &SamplerDesc<'_>) -> Result<Sampler, Error> {
		autoreleasepool(|_| resources::sampler(&self.shared, desc))
	}

	fn buffer(&self, desc: &BufferDesc<'_>, contents: Option<&[u8]>) -> Result<Buffer, Error> {
		autoreleasepool(|_| resources::buffer(&self.shared, desc, contents))
	}

	fn stream(&self, label: &str, size: u64, _uses: BufferUses) -> Result<Stream, Error> {
		autoreleasepool(|_| Stream::new(&self.shared, label, size))
	}

	fn shader(&self, label: &str, wgsl: &str) -> Result<Shader, Error> {
		Shader::new(label, wgsl)
	}

	fn layout(&self, desc: &LayoutDesc<'_>) -> Result<Layout, Error> {
		Layout::new(desc)
	}

	fn prefetch_pipeline(&self, desc: &PipelineDesc<'_, Metal>) {
		autoreleasepool(|_| Pipeline::prefetch(&self.shared, desc));
	}

	fn pipeline(&self, desc: &PipelineDesc<'_, Metal>) -> Result<Pipeline, Error> {
		autoreleasepool(|_| Pipeline::new(&self.shared, desc))
	}

	fn bindings(
		&self,
		_layout: &Layout,
		_group: u32,
		binds: &[Bind<'_, Metal>],
	) -> Result<Bindings, Error> {
		Ok(Bindings::new(binds))
	}

	fn write_texture(
		&self,
		texture: &Texture,
		to: &TextureWrite,
		texels: &[u8],
	) -> Result<(), Error> {
		autoreleasepool(|_| {
			self
				.shared
				.uploads
				.lock()
				.write_texture(&self.shared, texture, to, texels)
		})
	}

	fn write_buffer(&self, buffer: &Buffer, offset: u64, bytes: &[u8]) -> Result<(), Error> {
		autoreleasepool(|_| {
			self
				.shared
				.uploads
				.lock()
				.write_buffer(&self.shared, buffer, offset, bytes)
		})
	}

	fn commands(&self) -> Result<Commands, Error> {
		Ok(Commands::new(Arc::clone(&self.shared)))
	}

	fn submit(
		&self,
		commands: impl IntoIterator<Item = Commands>,
		present: Option<Drawable>,
	) -> Result<(), Error> {
		autoreleasepool(|_| {
			let shared = &self.shared;
			if let Some(archive) = &shared.archive {
				archive.tick();
			}
			// No write in place from taking the staged writes to the last
			// commit: a staged write lands after the whole submission, never
			// between two of its recorders.
			let _busy = shared.quiet.busy();
			let mut commands = commands.into_iter().filter(Commands::has_work);
			let mut first = commands.next();
			let mut upload_order = {
				let order = shared.upload_order.lock();
				let batch = shared.uploads.lock().take();
				match (batch, first.as_mut()) {
					(Some((buffer, staged)), Some(first)) if first.can_prepend_uploads(shared) => {
						first.prepend_uploads(buffer, staged);
						Some(order)
					},
					(Some((buffer, staged)), _) => {
						done::commit(shared, &buffer, Done { staged, ..Done::default() });
						None
					},
					(None, _) => None,
				}
			};
			let last = if let Some(mut head) = first {
				// Fuse every following deferred recorder into the same Metal
				// command buffer so parallel fragment planners and root passes
				// do not multiply IOKit command-buffer submits or scheduling
				// latency.
				for next in commands {
					if next.can_prepend_uploads(shared) {
						head.append_deferred(next);
					} else {
						if let Some((buffer, done)) = head.finish() {
							done::commit(shared, &buffer, done);
						}
						upload_order.take();
						head = next;
					}
				}
				head.finish()
			} else {
				None
			};
			let Some(drawable) = present else {
				if let Some((buffer, done)) = last {
					done::commit(shared, &buffer, done);
				}
				return Ok(());
			};
			let (buffer, mut done) = match last {
				Some(last) => last,
				None => (shared.command_buffer()?, Done::default()),
			};
			let transaction = drawable.prepare_present(&buffer, &mut done);
			done::commit(shared, &buffer, done);
			drop(upload_order);
			if let Some(drawable) = transaction {
				// Join the window's transaction on the thread committing it,
				// never a transaction opened on Metal's scheduling thread
				// (macOS waits for the scheduling in `present`, for a while).
				#[cfg(target_os = "ios")]
				buffer.waitUntilScheduled();
				drawable.present();
			}
			Ok(())
		})
	}

	fn read_texture(&self, texture: &Texture, rect: [u32; 4]) -> Result<Vec<u8>, Error> {
		autoreleasepool(|_| {
			let shared = &self.shared;
			shared.flush_uploads();
			let [x, y, width, height] = rect;
			if !texture.holds([x, y], [width, height], 0..1, 0) {
				return Err(Error::Gpu(stencil_i18n::tr!(
					"error.a_readback_of_past_the_texture",
					rect = format!("{:?}", rect)
				)));
			}
			if texture.cpu_readable() {
				// Wait only for work already submitted on this queue (never a
				// new blit command buffer on the GPU).
				shared.flight.wait_prefix();
				return Ok(texture.read_direct(rect));
			}
			let texel = texture.format().texel_bytes() as usize;
			let row = width as usize * texel;
			// Metal copies rows into a buffer at strides of whole texels; 256
			// suits every format and GPU.
			let stride = row.next_multiple_of(256);
			let len = stride * height as usize;
			let staging = shared.readback_staging(len)?;
			let texels = shared.read_into(&staging, texture, rect, row, stride, len);
			// Waited out or never committed: no GPU work uses it any more.
			shared.keep_readback(staging);
			texels
		})
	}

	fn stopwatch(&self, laps: u32) -> Option<Stopwatch> {
		let set = self.shared.timestamps.as_ref()?;
		autoreleasepool(|_| Stopwatch::new(&self.shared, set, laps))
			.map_err(|error| self.shared.faults.raise(error))
			.ok()
	}

	fn committed(&self) -> u64 {
		self.shared.flight.committed()
	}

	fn completed(&self) -> u64 {
		self.shared.flight.completed()
	}

	fn wait(&self) {
		self.shared.flush_uploads();
		self.shared.flight.wait_idle();
	}

	fn lost(&self) -> bool {
		self.shared.lost.load(Ordering::Relaxed)
	}

	fn lost_reason(&self) -> Option<String> {
		self.shared.lost_reason.lock().clone()
	}

	fn hangs(&self) -> u64 {
		self.shared.hangs.load(Ordering::Relaxed)
	}

	fn failures(&self) -> u64 {
		self.shared.failures.load(Ordering::Relaxed)
	}

	fn allocated(&self) -> Option<u64> {
		Some(self.shared.raw.currentAllocatedSize() as u64)
	}

	unsafe fn surface(&self, target: SurfaceTarget) -> Result<Surface, Error> {
		let SurfaceTarget::Layer(layer) = target;
		// SAFETY: the caller's contract: `layer` is a live `CAMetalLayer`
		// that outlives the surface.
		unsafe { Surface::new(&self.shared, layer) }
	}
}

/// Texel format of Metal's pixel format: what the backend makes.
pub(super) const fn texel(format: Format) -> objc2_metal::MTLPixelFormat {
	use objc2_metal::MTLPixelFormat as F;
	match format {
		Format::Rgba8 => F::RGBA8Unorm,
		Format::Bgra8 => F::BGRA8Unorm,
		Format::R8 => F::R8Unorm,
		Format::Rgba32F => F::RGBA32Float,
		Format::Depth32F => F::Depth32Float,
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use objc2::rc::autoreleasepool;
	use objc2_metal::{MTLBuffer, MTLCreateSystemDefaultDevice, MTLLanguageVersion};
	use stencil_thread::{Builder, Qos};

	use super::{Device, Ordering, READBACK_KEEP};
	use crate::gpu::{
		backend::{Commands as _, Device as _},
		faults::Faults,
		types::{BufferDesc, BufferUses, Format, TextureDesc, TextureWrite, Uses},
	};

	/// The address and length of the staging buffer `device` keeps.
	fn kept(device: &Device) -> Option<(usize, usize)> {
		let kept = device.shared.readback.lock();
		kept.as_ref().map(|buffer| (buffer.addr(), buffer.length()))
	}

	/// A `size`×`size` texture whose texels read `value`, read back whole.
	fn round_trip(device: &Device, size: u32, value: u8) -> Vec<u8> {
		let texture = device
			.texture(&TextureDesc::new("texels", Format::Rgba8, [size, size], Uses::SAMPLED))
			.unwrap();
		let texels = vec![value; (size * size * 4) as usize];
		let to = TextureWrite {
			at:     [0, 0],
			size:   [size, size],
			layer:  0,
			mip:    0,
			stride: size * 4,
		};
		device.write_texture(&texture, &to, &texels).unwrap();
		let read = device.read_texture(&texture, [0, 0, size, size]).unwrap();
		assert_eq!(read, texels, "a {size}x{size} readback reads its own texels");
		read
	}

	/// Pipelines compile concurrently: every one refused under a stale cached
	/// MSL version retries, not just the first.
	#[test]
	fn every_pipeline_refused_under_a_stale_msl_version_retries() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let hardware = &device.shared.hardware;
			let accepted = hardware.msl();
			let stale = MTLLanguageVersion(0);
			hardware.msl.store(stale.0, Ordering::Release);
			// The first refused pipeline is probing.
			hardware.msl_from_cache.store(false, Ordering::Release);
			let probing = hardware.msl_reprobe.lock();
			std::thread::scope(|scope| {
				let second = Builder::new("metal-msl-test", Qos::User)
					.spawn_scoped(scope, || autoreleasepool(|_| hardware.reprobe_msl(stale)))
					.unwrap();
				std::thread::sleep(std::time::Duration::from_millis(50));
				hardware.msl.store(accepted.0, Ordering::Release);
				drop(probing);
				assert!(second.join().unwrap(), "gave up while the version was probed again");
			});
		});
	}

	/// Readback-only targets (`TARGET | COPY_SRC`, as backdrop sense rows
	/// use) read straight out of shared storage on Apple GPUs without
	/// submitting a blit command buffer.
	#[test]
	fn readback_only_target_reads_without_submitting_a_blit_buffer() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let target = device
				.texture(&TextureDesc::new(
					"sense",
					Format::Rgba8,
					[2, 1],
					Uses::TARGET | Uses::COPY_SRC,
				))
				.unwrap();
			let mut commands = device.recorded_commands();
			commands.begin_pass(&crate::gpu::types::PassDesc::new(
				"clear",
				&target,
				crate::gpu::types::Load::Clear(stencil_color::PremulRgba([1.0, 0.5, 0.0, 1.0])),
			));
			commands.end_pass();
			device.submit([commands], None).unwrap();
			let before = crate::gpu::metal::committed_command_buffers();
			let texels = device.read_texture(&target, [0, 0, 2, 1]).unwrap();
			if device.shared.cpu_textures {
				assert_eq!(
					crate::gpu::metal::committed_command_buffers() - before,
					0,
					"direct shared readback must not commit a blit command buffer"
				);
			}
			assert_eq!(texels, [255, 128, 0, 255, 255, 128, 0, 255]);
		});
	}

	#[test]
	fn readbacks_share_one_staging_buffer_that_grows_to_the_largest() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			round_trip(&device, 4, 1);
			let first = kept(&device).expect("the staging buffer is kept");
			round_trip(&device, 4, 2);
			assert_eq!(kept(&device), Some(first), "a readback that fits reuses it");
			round_trip(&device, 128, 3);
			let grown = kept(&device).expect("the larger staging buffer is kept");
			assert!(grown.1 > first.1);
			round_trip(&device, 4, 4);
			assert_eq!(kept(&device), Some(grown), "a smaller readback reuses the larger");
			assert!(grown.1 <= READBACK_KEEP);
		});
	}

	#[test]
	fn an_idle_write_lands_in_place_at_any_stride() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let uses = Uses::SAMPLED | Uses::COPY_DST | Uses::COPY_SRC;
			let texture = device
				.texture(&TextureDesc::new("texels", Format::Rgba8, [8, 8], uses))
				.unwrap();
			// 3×4 texels at (2, 1), the last row cut short at its last texel:
			// rows of whole texels (the first three in one go) and rows that
			// are not (one at a time).
			for stride in [16, 14] {
				let texels: Vec<u8> = (0..3 * stride + 12).map(|i| (i + stride) as u8).collect();
				let to = TextureWrite {
					at:     [2, 1],
					size:   [3, 4],
					layer:  0,
					mip:    0,
					stride: stride as u32,
				};
				assert_eq!(texture.replaces(&to, &device.shared.quiet), device.shared.cpu_textures);
				device.write_texture(&texture, &to, &texels).unwrap();
				let read = device.read_texture(&texture, [2, 1, 3, 4]).unwrap();
				let rows: Vec<u8> = texels
					.chunks(stride)
					.flat_map(|row| row[..12].iter().copied())
					.collect();
				assert_eq!(read, rows, "rows {stride} bytes apart");
			}
		});
	}

	#[test]
	fn another_devices_resources_are_written_staged() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let owner = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let other = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let uses = Uses::SAMPLED | Uses::COPY_DST | Uses::COPY_SRC;
			let texture = owner
				.texture(&TextureDesc::new("texels", Format::Rgba8, [4, 4], uses))
				.unwrap();
			let buffer = owner
				.buffer(&BufferDesc { label: "bytes", size: 16, uses: BufferUses::STORAGE }, None)
				.unwrap();
			let to = TextureWrite { at: [0, 0], size: [2, 2], layer: 0, mip: 0, stride: 8 };
			// Its own lanes count the owner's GPU work, not the other's.
			assert!(!texture.replaces(&to, &other.shared.quiet));
			assert!(!buffer.in_place(&other.shared.quiet));
			assert_eq!(buffer.in_place(&owner.shared.quiet), owner.shared.unified);
			let texels: Vec<u8> = (1..=16).collect();
			other.write_texture(&texture, &to, &texels).unwrap();
			assert_eq!(other.read_texture(&texture, [0, 0, 2, 2]).unwrap(), texels);
		});
	}

	#[test]
	fn an_idle_write_past_metals_stride_limit_goes_row_by_row() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let uses = Uses::SAMPLED | Uses::COPY_DST | Uses::COPY_SRC;
			let texture = device
				.texture(&TextureDesc::new("texels", Format::R8, [4, 4], uses))
				.unwrap();
			// A column of three texels, rows at and past Metal's limit of
			// 32767 texels apart.
			for stride in [32_767, 65_536] {
				let mut texels = vec![0; 2 * stride + 1];
				for (row, value) in [7, 8, 9].into_iter().enumerate() {
					texels[row * stride] = value;
				}
				let to = TextureWrite {
					at:     [1, 0],
					size:   [1, 3],
					layer:  0,
					mip:    0,
					stride: stride as u32,
				};
				assert_eq!(texture.replaces(&to, &device.shared.quiet), device.shared.cpu_textures);
				device.write_texture(&texture, &to, &texels).unwrap();
				let read = device.read_texture(&texture, [1, 0, 1, 3]).unwrap();
				assert_eq!(read, [7, 8, 9], "rows {stride} bytes apart");
			}
		});
	}
}
