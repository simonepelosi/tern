//! The open device: what every resource shares ([`Core`]), submission and
//! its fences, uploads through staging, and device loss.

use std::{
	collections::VecDeque,
	ffi::CString,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

use ash::{ext, khr, vk};
use parking_lot::Mutex;
use smallvec::SmallVec;
use stencil_hash::HashMap;

use super::{
	Vulkan,
	cache::{self, Identity, Saver},
	commands::Commands,
	conv,
	instance::{Adapter, Instance, LOADER_RECORDS},
	memory::{Allocation, Allocator, Purpose},
	pass::{self, PassKey, RenderPass},
	resources::{
		self, Bindings, Buffer, Framebuffer, Layout, Pipeline, Sampler, Set, SetLayout, Shader,
		Texture,
	},
	stopwatch::{self, Stopwatch, Watch},
	stream::{self, Stream},
	surface::{self, Drawable, Surface, Swapchain},
};
use crate::gpu::{
	BufferUses, Caps, Entry, Error, Faults, SamplerDesc, SurfaceTarget, TextureDesc, TextureWrite,
	backend,
	types::{Bind, BufferDesc, LayoutDesc, PipelineDesc},
};

/// Bytes of a staging chunk uploads share.
const CHUNK: u64 = 1 << 20;

/// Staging chunks kept for reuse.
const SPARE_CHUNKS: usize = 4;

/// How long [`Core::wait_for`] waits for a fence before it checks again.
const WAIT_STEP_NS: u64 = 100_000_000;

/// Sets per descriptor pool.
const POOL_SETS: u32 = 256;

/// Dynamic rendering, core in Vulkan 1.3 or `VK_KHR_dynamic_rendering`.
pub enum Rendering {
	/// Vulkan 1.3's.
	Core,
	/// The extension's.
	Khr(khr::dynamic_rendering::Device),
}

/// A command pool with its one primary command buffer.
#[derive(Debug)]
pub struct Recorder {
	/// The pool, reset whole before the buffer records again.
	pub pool: vk::CommandPool,
	/// The command buffer.
	pub cb:   vk::CommandBuffer,
}

/// What submitted work names, held until the GPU ran it.
#[derive(Debug)]
#[allow(dead_code, reason = "held until the GPU ran the work that names it, never read")]
pub enum Keep {
	/// A texture.
	Texture(Texture),
	/// A buffer.
	Buffer(Buffer),
	/// A pipeline.
	Pipeline(Pipeline),
	/// Bindings and what they hold.
	Bindings(Bindings),
	/// A descriptor set that follows a stream.
	Set(Arc<Set>),
	/// A framebuffer.
	Framebuffer(Arc<Framebuffer>),
	/// A stopwatch's query pool.
	Watch(Arc<Watch>),
	/// A queue-to-queue signal or wait, or the wait on an image never
	/// presented, through completion of this submission.
	Semaphore(Arc<Semaphore>),
	/// A swapchain whose images' semaphores it names.
	Swapchain(Arc<Swapchain>),
}

/// A host-visible buffer staging uploads.
#[derive(Debug)]
pub struct Staging {
	buffer:     vk::Buffer,
	allocation: Allocation,
	size:       u64,
	/// Bytes used so far.
	cursor:     u64,
}

/// Uploads (texture and buffer writes, first layouts) recorded for the next
/// submission, which runs them before its recorders.
#[derive(Debug, Default)]
pub struct Uploads {
	recorder: Option<Recorder>,
	keep:     Vec<Keep>,
	/// Chunks this batch's copies read.
	used:     Vec<Staging>,
	current:  Option<Staging>,
	spare:    Vec<Staging>,
	/// The texture left in `TRANSFER_DST_OPTIMAL` by the last write, while
	/// writes into it follow one another.
	open:     Option<Texture>,
	/// Completed worker writes (or the foreground prefix a worker imports).
	/// Consumed only when the queue accepts the wait.
	ready:    Vec<Arc<Semaphore>>,
}

/// One submission the GPU has yet to finish.
#[derive(Debug)]
struct Flight {
	serial:    u64,
	fence:     Arc<vk::Fence>,
	recorders: Vec<Recorder>,
	keep:      Vec<Keep>,
	staging:   Vec<Staging>,
	/// Acquire semaphores it waited on, free again once it ran.
	acquired:  Vec<(Arc<Swapchain>, vk::Semaphore)>,
}

/// Submissions in flight, oldest first, unproved batches awaiting a
/// queue/device idle drain, and fences free for the next submission.
#[derive(Debug, Default)]
struct Flights {
	queue:     VecDeque<Flight>,
	/// Batches whose `vkQueueSubmit` outcome was indeterminate and whose
	/// immediate `vkQueueWaitIdle` failed with a non-loss error. Kept out of
	/// `queue` so an unsubmitted fence never stalls ordinary retirement.
	unretired: Vec<Flight>,
	/// Acquire semaphores of retired swapchains whose signals no submission
	/// waits on yet ([`Core::orphan`]).
	orphans:   Vec<vk::Semaphore>,
	fences:    Vec<Arc<vk::Fence>>,
}

/// One descriptor pool and how many live descriptor sets belong to it.
#[derive(Debug)]
struct PoolEntry {
	raw:     vk::DescriptorPool,
	live:    usize,
	/// While a thread frees sets of the pool, unlocked: those let go of
	/// since, which it frees next.
	freeing: Option<SmallVec<[vk::DescriptorSet; 4]>>,
}

/// What the thread freeing a pool's sets does next ([`DescriptorPools::next`]).
#[derive(Debug, PartialEq, Eq)]
enum Freeing {
	/// Free these sets, then ask again.
	Sets(SmallVec<[vk::DescriptorSet; 4]>),
	/// Destroy the pool, which was drained and taken out.
	Pool,
	/// Nothing: the pool serves allocations again.
	Done,
}

/// Descriptor pools; newer pools are tried first and drained non-last pools are
/// reclaimed.
///
/// A pool is used by one thread at a time: under the lock to allocate, and
/// unlocked to free, when allocations pass it over instead of waiting for the
/// driver.
#[derive(Debug, Default)]
pub struct DescriptorPools {
	pools: Vec<PoolEntry>,
}

impl DescriptorPools {
	/// Tries allocating from the pools no thread frees sets of in reverse
	/// order (newest first), incrementing `live` on the pool that succeeds.
	fn try_allocate<T>(
		&mut self,
		mut alloc: impl FnMut(vk::DescriptorPool) -> Result<T, vk::Result>,
	) -> Result<Option<(vk::DescriptorPool, T)>, vk::Result> {
		for entry in self
			.pools
			.iter_mut()
			.rev()
			.filter(|entry| entry.freeing.is_none())
		{
			match alloc(entry.raw) {
				Ok(set) => {
					entry.live += 1;
					return Ok(Some((entry.raw, set)));
				},
				Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {},
				Err(e) => return Err(e),
			}
		}
		Ok(None)
	}

	/// Records a newly created pool with one live set already allocated from it.
	fn push_allocated(&mut self, raw: vk::DescriptorPool) {
		self.pools.push(PoolEntry { raw, live: 1, freeing: None });
	}

	/// Lets go of `set` of `pool`. Returns whether the caller frees the
	/// pool's sets now, as [`Self::next`] says until it is done; otherwise
	/// the thread already doing so frees this one too.
	fn release(&mut self, pool: vk::DescriptorPool, set: vk::DescriptorSet) -> bool {
		let Some(entry) = self.pools.iter_mut().find(|entry| entry.raw == pool) else {
			return false;
		};
		let first = entry.freeing.is_none();
		entry.freeing.get_or_insert_default().push(set);
		first
	}

	/// What the thread freeing `pool`'s sets does next. Once none is left, a
	/// drained pool goes unless it is the sole remaining one.
	fn next(&mut self, pool: vk::DescriptorPool) -> Freeing {
		let Some(at) = self.pools.iter().position(|entry| entry.raw == pool) else {
			return Freeing::Done;
		};
		let entry = &mut self.pools[at];
		let sets = entry.freeing.take().unwrap_or_default();
		if !sets.is_empty() {
			entry.live = entry.live.saturating_sub(sets.len());
			entry.freeing = Some(SmallVec::new());
			return Freeing::Sets(sets);
		}
		if entry.live == 0 && self.pools.len() > 1 {
			self.pools.remove(at);
			return Freeing::Pool;
		}
		Freeing::Done
	}
}

/// Limits the backend works within.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
	/// What buffer binding offsets and stream regions are multiples of.
	pub buffer_align:      u64,
	/// Most dynamic uniform buffers of a pipeline layout.
	pub dynamic_uniforms:  u32,
	/// Most dynamic storage buffers of a pipeline layout.
	pub dynamic_storage:   u32,
	/// Nanoseconds per timestamp tick.
	pub timestamp_period:  f64,
	/// The bits of a timestamp that count.
	pub timestamp_mask:    u64,
	/// Largest uniform buffer binding.
	pub max_uniform_range: u64,
}

/// Device-wide state, shared across the foreground and private rendering lanes.
pub struct Shared {
	/// The instance.
	pub instance:        Arc<Instance>,
	/// The physical device.
	pub physical:        vk::PhysicalDevice,
	/// The device.
	pub raw:             ash::Device,
	/// The graphics queue family; private draws never transfer ownership.
	pub family:          u32,
	/// The device's API version.
	pub version:         u32,
	/// `VK_KHR_swapchain`, where the device presents.
	pub swapchain:       Option<khr::swapchain::Device>,
	/// Dynamic rendering, where the device has it.
	pub rendering:       Option<Rendering>,
	/// Object names and labels, with the validation layers and
	/// `VK_EXT_debug_utils`.
	pub debug:           Option<ext::debug_utils::Device>,
	/// Device memory.
	pub memory:          Allocator,
	/// Limits the backend works within.
	pub limits:          Limits,
	/// What the device can do.
	pub caps:            Caps,
	/// The format of depth attachments.
	pub depth_format:    vk::Format,
	/// The PCI vendor.
	pub vendor:          u32,
	/// Hardware `robustBufferAccess` enabled on the device (currently only on
	/// Qualcomm's proprietary Adreno driver).
	pub robust:          bool,
	/// A layout has a texture the vertex stage reads: passes then make
	/// earlier attachment writes visible to vertex shaders too.
	pub vertex_textures: AtomicBool,
	/// Pipelines built so far, for the driver's reuse; started from the
	/// last launch's ([`Saver`]).
	pub pipeline_cache:  vk::PipelineCache,
	/// Keeps the pipeline cache between launches.
	pub cache:           Saver,
	/// Set layouts by their entries.
	pub set_layouts:     Mutex<HashMap<Box<[Entry]>, Arc<SetLayout>>>,
	/// Render passes by what they do, with their render area granularity.
	pub render_passes:   Mutex<HashMap<PassKey, RenderPass>>,
	/// Where faults are raised.
	pub faults:          Arc<Faults>,
	descriptors:         Mutex<DescriptorPools>,
	fault:               Option<ext::device_fault::Device>,
	background_queue:    Option<Arc<Mutex<vk::Queue>>>,
	ids:                 AtomicU64,
	lost:                AtomicBool,
	failures:            AtomicU64,
	reason:              Mutex<Option<String>>,
}

/// One binary signal. Both flights using it hold it until their fences land.
pub struct Semaphore {
	raw:    vk::Semaphore,
	shared: Arc<Shared>,
}

impl std::fmt::Debug for Semaphore {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		std::fmt::Debug::fmt(&self.raw, f)
	}
}

impl Drop for Semaphore {
	fn drop(&mut self) {
		// SAFETY: no pending submission signals or waits on it any more.
		unsafe { self.shared.raw.destroy_semaphore(self.raw, None) };
	}
}

struct Worker {
	foreground: Arc<Core>,
	/// Signal from the last private submission, exported only after its fence.
	/// Serializes submission/publication on this worker, never the foreground.
	export:     Mutex<Option<Arc<Semaphore>>>,
}

/// How a `vkQueueSubmit` result affects pending/in-use lifetime accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmitOutcome {
	/// `VK_SUCCESS`: accepted by the queue.
	Accepted,
	/// `VK_ERROR_DEVICE_LOST`: counts as submitted for pending/in-use
	/// accounting until a covering wait retires the flight, while still
	/// reporting loss to the caller.
	Lost,
	/// Guaranteed rejected before reaching the queue: host/device OOM leaves
	/// queue state untouched per spec, so the batch can roll back immediately.
	Rejected(vk::Result),
	/// Any other error (such as `VK_ERROR_VALIDATION_FAILED_EXT` or
	/// `VK_ERROR_UNKNOWN`): neither guaranteed untouched nor guaranteed to
	/// signal its fence. Drain the queue before releasing the batch so in-use
	/// resources are not freed early and an unsubmitted fence cannot hang later
	/// waits.
	Indeterminate(vk::Result),
}

const fn classify_submit(result: Result<(), vk::Result>) -> SubmitOutcome {
	match result {
		Ok(()) => SubmitOutcome::Accepted,
		Err(vk::Result::ERROR_DEVICE_LOST) => SubmitOutcome::Lost,
		Err(e @ (vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)) => {
			SubmitOutcome::Rejected(e)
		},
		Err(e) => SubmitOutcome::Indeterminate(e),
	}
}

/// Test-only scripted Vulkan faults for deterministic retirement tests.
#[cfg(test)]
#[derive(Debug, Default)]
struct TestFaults {
	/// Next `vkQueueSubmit` override: `(call_real_submit, result)`.
	/// When `call_real_submit` is `true`, the real submit runs first and its
	/// `Ok(())` is replaced by `result`. When `false`, the real submit is
	/// skipped so the fence genuinely never enters the driver.
	submits:            VecDeque<(bool, Result<(), vk::Result>)>,
	/// When `true`, every `vkGetFenceStatus` call reports `VK_NOT_READY`.
	hold_polls:         bool,
	/// While `true`, the GPU finishes nothing: no fence polls as signaled and
	/// every `vkWaitForFences` call times out.
	stalled:            bool,
	/// Scripted `vkGetFenceStatus` overrides consumed in FIFO order.
	fence_status:       VecDeque<Result<bool, vk::Result>>,
	/// Next `vkWaitForFences` overrides: `(wait_real_first, result)`.
	/// When `wait_real_first` is `true`, the real fence wait finishes first so
	/// Lavapipe and validation observe completion before returning a scripted
	/// result.
	waits:              VecDeque<(bool, Result<(), vk::Result>)>,
	/// Fence handle lists passed to each `vkWaitForFences` call.
	wait_calls:         Vec<Vec<vk::Fence>>,
	/// Scripted `vkQueueWaitIdle` overrides consumed in FIFO order.
	queue_idle_results: VecDeque<Result<(), vk::Result>>,
	/// Count of `vkQueueWaitIdle` calls made for drain/recovery paths.
	queue_idles:        usize,
	/// The next `vkFreeDescriptorSets` call waits until its sender drops.
	free_gate:          Option<flume::Receiver<()>>,
}

/// One submission lane. Uploads, stream reuse, and flight retirement all use
/// this lane's own prefix, even on a device with only one hardware queue.
pub struct Core {
	shared:      Arc<Shared>,
	queue:       Arc<Mutex<vk::Queue>>,
	worker:      Option<Worker>,
	flights:     Mutex<Flights>,
	recorders:   Mutex<Vec<Recorder>>,
	uploads:     Mutex<Uploads>,
	submitted:   AtomicU64,
	completed:   AtomicU64,
	#[cfg(test)]
	test_faults: Mutex<TestFaults>,
}

impl std::ops::Deref for Core {
	type Target = Shared;

	fn deref(&self) -> &Shared {
		&self.shared
	}
}

impl std::fmt::Debug for Core {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Core")
			.field("physical", &self.physical)
			.field("caps", &self.caps)
			.finish_non_exhaustive()
	}
}

/// An image or buffer subresource barrier's source of earlier work.
pub mod sync {
	use ash::vk;

	/// Builds stage or access flags from several.
	macro_rules! flags {
		($ty:ident: $($flag:ident)|+) => {
			vk::$ty::from_raw(0 $(| vk::$ty::$flag.as_raw())+)
		};
	}

	/// Earlier work a pass, copy or upload waits for: attachment writes,
	/// copies, and the shader reads of what it overwrites.
	pub const EARLIER: vk::PipelineStageFlags = flags!(PipelineStageFlags:
		COLOR_ATTACHMENT_OUTPUT | EARLY_FRAGMENT_TESTS | LATE_FRAGMENT_TESTS | VERTEX_SHADER
			| FRAGMENT_SHADER | TRANSFER);
	/// The writes of [`EARLIER`] work.
	pub const EARLIER_WRITES: vk::AccessFlags = flags!(AccessFlags:
		COLOR_ATTACHMENT_WRITE | DEPTH_STENCIL_ATTACHMENT_WRITE | TRANSFER_WRITE);
	/// The stages a pass reads and writes in, but the vertex shader.
	pub const PASS: vk::PipelineStageFlags = flags!(PipelineStageFlags:
		COLOR_ATTACHMENT_OUTPUT | EARLY_FRAGMENT_TESTS | LATE_FRAGMENT_TESTS | FRAGMENT_SHADER);
	/// What a pass reads and writes.
	pub const PASS_ACCESS: vk::AccessFlags = flags!(AccessFlags:
		COLOR_ATTACHMENT_READ | COLOR_ATTACHMENT_WRITE | DEPTH_STENCIL_ATTACHMENT_READ
			| DEPTH_STENCIL_ATTACHMENT_WRITE | SHADER_READ);
	/// The stages a pass writes its attachments in.
	pub const PASS_WRITES: vk::PipelineStageFlags = flags!(PipelineStageFlags:
		COLOR_ATTACHMENT_OUTPUT | EARLY_FRAGMENT_TESTS | LATE_FRAGMENT_TESTS);
	/// What a pass writes.
	pub const PASS_WRITE_ACCESS: vk::AccessFlags = flags!(AccessFlags:
		COLOR_ATTACHMENT_WRITE | DEPTH_STENCIL_ATTACHMENT_WRITE);
	/// Later work that reads or overwrites what a pass wrote, but vertex
	/// shaders (whose passes wait themselves).
	pub const AFTER_PASS: vk::PipelineStageFlags = flags!(PipelineStageFlags:
		COLOR_ATTACHMENT_OUTPUT | EARLY_FRAGMENT_TESTS | LATE_FRAGMENT_TESTS | FRAGMENT_SHADER
			| TRANSFER);
	/// Later work that reads or overwrites what a copy or upload wrote.
	pub const LATER: vk::PipelineStageFlags = flags!(PipelineStageFlags:
		COLOR_ATTACHMENT_OUTPUT | EARLY_FRAGMENT_TESTS | LATE_FRAGMENT_TESTS | VERTEX_SHADER
			| FRAGMENT_SHADER | TRANSFER);
	/// What [`LATER`] and [`AFTER_PASS`] work does.
	pub const LATER_ACCESS: vk::AccessFlags = flags!(AccessFlags:
		COLOR_ATTACHMENT_READ | COLOR_ATTACHMENT_WRITE | DEPTH_STENCIL_ATTACHMENT_READ
			| DEPTH_STENCIL_ATTACHMENT_WRITE | SHADER_READ | TRANSFER_READ | TRANSFER_WRITE);
	/// The stages that read buffers.
	pub const BUFFER_READS: vk::PipelineStageFlags = flags!(PipelineStageFlags:
		VERTEX_INPUT | VERTEX_SHADER | FRAGMENT_SHADER);
	/// How buffers are read.
	pub const BUFFER_READ_ACCESS: vk::AccessFlags = flags!(AccessFlags:
		VERTEX_ATTRIBUTE_READ | INDEX_READ | UNIFORM_READ | SHADER_READ);

	/// A barrier moving all of `image` from `old` to `new`.
	pub fn image<'a>(
		image: vk::Image,
		aspect: vk::ImageAspectFlags,
		old: vk::ImageLayout,
		new: vk::ImageLayout,
		src: vk::AccessFlags,
		dst: vk::AccessFlags,
	) -> vk::ImageMemoryBarrier<'a> {
		vk::ImageMemoryBarrier::default()
			.image(image)
			.old_layout(old)
			.new_layout(new)
			.src_access_mask(src)
			.dst_access_mask(dst)
			.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.subresource_range(
				vk::ImageSubresourceRange::default()
					.aspect_mask(aspect)
					.level_count(vk::REMAINING_MIP_LEVELS)
					.layer_count(vk::REMAINING_ARRAY_LAYERS),
			)
	}
}

impl Core {
	fn new(shared: Arc<Shared>, queue: Arc<Mutex<vk::Queue>>, worker: Option<Worker>) -> Arc<Self> {
		Arc::new(Self {
			shared,
			queue,
			worker,
			flights: Mutex::default(),
			recorders: Mutex::default(),
			uploads: Mutex::default(),
			submitted: AtomicU64::new(0),
			completed: AtomicU64::new(0),
			#[cfg(test)]
			test_faults: Mutex::default(),
		})
	}

	/// A number no other resource of the device has.
	pub fn id(&self) -> u64 {
		self.ids.fetch_add(1, Ordering::Relaxed) + 1
	}

	/// Whether the device is lost.
	pub fn lost(&self) -> bool {
		self.lost.load(Ordering::Acquire)
	}

	/// The serial of the last submission (0: none yet).
	pub fn submitted(&self) -> u64 {
		self.submitted.load(Ordering::Acquire)
	}

	/// The serial of the last submission the GPU ran, all before it
	/// included, as of the last [`Self::finished`].
	pub fn completed(&self) -> u64 {
		self.completed.load(Ordering::Acquire)
	}

	/// Marks the device lost, once, with the driver's reason where it has
	/// one.
	pub fn lose(&self) {
		if self.lost.swap(true, Ordering::AcqRel) {
			return;
		}
		let reason = self.fault_reason();
		let message = match &reason {
			Some(reason) => format!("vulkan device lost: {reason}"),
			None => "vulkan device lost".to_owned(),
		};
		*self.reason.lock() = reason;
		self.faults.raise(Error::Gpu(message));
	}

	/// What `VK_EXT_device_fault` says of the loss.
	fn fault_reason(&self) -> Option<String> {
		let fault = self.fault.as_ref()?;
		let mut counts = vk::DeviceFaultCountsEXT::default();
		let mut info = vk::DeviceFaultInfoEXT::default();
		// SAFETY: with every count 0 the call fills only the description.
		let result = unsafe {
			(fault.fp().get_device_fault_info_ext)(self.raw.handle(), &mut counts, &mut info)
		};
		if result != vk::Result::SUCCESS && result != vk::Result::INCOMPLETE {
			return None;
		}
		let description = info
			.description_as_c_str()
			.ok()?
			.to_string_lossy()
			.into_owned();
		(!description.is_empty()).then_some(description)
	}

	/// The error of `result` from `what`; a lost device is marked lost.
	pub fn error(&self, what: &str, result: vk::Result) -> Error {
		match result {
			vk::Result::ERROR_OUT_OF_HOST_MEMORY
			| vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
			| vk::Result::ERROR_OUT_OF_POOL_MEMORY
			| vk::Result::ERROR_FRAGMENTED_POOL => Error::OutOfMemory(format!("{what}: {result}")),
			vk::Result::ERROR_DEVICE_LOST => {
				self.lose();
				Error::Gpu(stencil_i18n::tr!("error.device_lost_2", what = what.to_string()))
			},
			_ => Error::Gpu(format!("{what}: {result}")),
		}
	}

	/// The error of a call on a lost device.
	pub fn gone(what: &str) -> Error {
		Error::Gpu(stencil_i18n::tr!("error.the_device_is_lost", what = what.to_string()))
	}

	/// Names `object` for debuggers, with the validation layers on.
	pub fn name(&self, object: impl vk::Handle, label: &str) {
		if label.is_empty() {
			return;
		}
		let (Some(debug), Ok(name)) = (&self.debug, CString::new(label)) else {
			return;
		};
		let info = vk::DebugUtilsObjectNameInfoEXT::default()
			.object_handle(object)
			.object_name(&name);
		// SAFETY: the object is the device's and live.
		let _ = unsafe { debug.set_debug_utils_object_name(&info) };
	}

	/// A recorder recording, reused once the GPU ran what it last recorded.
	pub fn recorder(&self) -> Result<Recorder, Error> {
		let recycled = self.recorders.lock().pop();
		let recorder = if let Some(recorder) = recycled {
			// SAFETY: the pool's buffer ran (or never was submitted); only this
			// thread holds the pool now.
			if let Err(e) = unsafe {
				self
					.raw
					.reset_command_pool(recorder.pool, vk::CommandPoolResetFlags::empty())
			} {
				self.destroy_recorder(recorder);
				return Err(self.error("resetting a command pool", e));
			}
			recorder
		} else {
			let info = vk::CommandPoolCreateInfo::default()
				.flags(vk::CommandPoolCreateFlags::TRANSIENT)
				.queue_family_index(self.family);
			// SAFETY: `info` names the device's queue family.
			let pool = unsafe { self.raw.create_command_pool(&info, None) }
				.map_err(|e| self.error("creating a command pool", e))?;
			let info = vk::CommandBufferAllocateInfo::default()
				.command_pool(pool)
				.level(vk::CommandBufferLevel::PRIMARY)
				.command_buffer_count(1);
			// SAFETY: the pool is new and this thread's.
			match unsafe { self.raw.allocate_command_buffers(&info) } {
				Ok(buffers) => Recorder { pool, cb: buffers[0] },
				Err(e) => {
					// SAFETY: nothing was allocated from the pool.
					unsafe { self.raw.destroy_command_pool(pool, None) };
					return Err(self.error("allocating a command buffer", e));
				},
			}
		};
		let begin =
			vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
		// SAFETY: the buffer is in the initial state (new or its pool reset).
		if let Err(e) = unsafe { self.raw.begin_command_buffer(recorder.cb, &begin) } {
			self.destroy_recorder(recorder);
			return Err(self.error("beginning a command buffer", e));
		}
		Ok(recorder)
	}

	/// Takes back a recorder whose work ran or was never submitted.
	pub fn recycle(&self, recorder: Recorder) {
		self.recorders.lock().push(recorder);
	}

	/// Destroys a recorder.
	fn destroy_recorder(&self, recorder: Recorder) {
		// SAFETY: nothing the GPU runs uses the pool.
		unsafe { self.raw.destroy_command_pool(recorder.pool, None) };
	}

	/// Ends a recorder's command buffer.
	pub fn end(&self, recorder: &Recorder) -> Result<(), Error> {
		// SAFETY: the buffer is recording and no pass is open in it.
		unsafe { self.raw.end_command_buffer(recorder.cb) }
			.map_err(|e| self.error("ending a command buffer", e))
	}

	/// A descriptor set of `layout`, with the pool it came from.
	pub fn allocate_set(
		&self,
		layout: vk::DescriptorSetLayout,
	) -> Result<(vk::DescriptorPool, vk::DescriptorSet), Error> {
		let mut pools = self.descriptors.lock();
		let layouts = [layout];
		if let Some((pool, set)) = pools
			.try_allocate(|pool| {
				let info = vk::DescriptorSetAllocateInfo::default()
					.descriptor_pool(pool)
					.set_layouts(&layouts);
				// SAFETY: the pool is used under the lock only.
				unsafe { self.raw.allocate_descriptor_sets(&info) }.map(|sets| sets[0])
			})
			.map_err(|e| self.error("allocating a descriptor set", e))?
		{
			return Ok((pool, set));
		}
		let sizes = [
			(vk::DescriptorType::UNIFORM_BUFFER, POOL_SETS / 2),
			(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, POOL_SETS / 2),
			(vk::DescriptorType::STORAGE_BUFFER, POOL_SETS),
			(vk::DescriptorType::STORAGE_BUFFER_DYNAMIC, POOL_SETS),
			(vk::DescriptorType::SAMPLED_IMAGE, POOL_SETS * 2),
			(vk::DescriptorType::SAMPLER, POOL_SETS / 2),
		]
		.map(|(ty, descriptor_count)| vk::DescriptorPoolSize { ty, descriptor_count });
		let info = vk::DescriptorPoolCreateInfo::default()
			.flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
			.max_sets(POOL_SETS)
			.pool_sizes(&sizes);
		// SAFETY: `info` is complete.
		let pool = unsafe { self.raw.create_descriptor_pool(&info, None) }
			.map_err(|e| self.error("creating a descriptor pool", e))?;
		let info = vk::DescriptorSetAllocateInfo::default()
			.descriptor_pool(pool)
			.set_layouts(&layouts);
		// SAFETY: the pool is new and used under the lock only.
		let sets = match unsafe { self.raw.allocate_descriptor_sets(&info) } {
			Ok(sets) => sets,
			Err(e) => {
				// SAFETY: nothing was allocated from the pool.
				unsafe { self.raw.destroy_descriptor_pool(pool, None) };
				return Err(self.error("allocating a descriptor set", e));
			},
		};
		pools.push_allocated(pool);
		Ok((pool, sets[0]))
	}

	/// Frees a descriptor set no work reads any more. The driver may take its
	/// time: no lock is held meanwhile.
	pub fn free_set(&self, pool: vk::DescriptorPool, set: vk::DescriptorSet) {
		if !self.descriptors.lock().release(pool, set) {
			return;
		}
		loop {
			let next = self.descriptors.lock().next(pool);
			match next {
				// SAFETY: the pool allows freeing sets, each was let go of once,
				// and until `next` is done no other thread uses the pool.
				Freeing::Sets(sets) => unsafe { self.free_descriptor_sets(pool, &sets) },
				Freeing::Pool => {
					// SAFETY: `live` reached 0 and `pool` was removed under the
					// lock, so no live descriptor set belongs to it, no thread can
					// allocate from it, and `free_set` only runs after GPU work
					// reading its sets has completed.
					unsafe { self.raw.destroy_descriptor_pool(pool, None) };
					return;
				},
				Freeing::Done => return,
			}
		}
	}

	/// Calls `vkFreeDescriptorSets`, held up by tests where configured.
	///
	/// # Safety
	/// No work reads `sets`, which came from `pool` and are freed once, and
	/// nothing else uses `pool` during the call.
	unsafe fn free_descriptor_sets(&self, pool: vk::DescriptorPool, sets: &[vk::DescriptorSet]) {
		#[cfg(test)]
		{
			let gate = self.test_faults.lock().free_gate.take();
			if let Some(gate) = gate {
				let _ = gate.recv();
			}
		}
		// SAFETY: the caller upholds it. The call only ever succeeds.
		let _ = unsafe { self.raw.free_descriptor_sets(pool, sets) };
	}

	/// The render pass of `key`, made once.
	pub fn render_pass(&self, key: &PassKey) -> Result<RenderPass, Error> {
		let mut passes = self.render_passes.lock();
		if let Some(pass) = passes.get(key) {
			return Ok(*pass);
		}
		let pass =
			pass::create(&self.raw, key).map_err(|e| self.error("creating a render pass", e))?;
		passes.insert(*key, pass);
		Ok(pass)
	}

	/// Calls `vkQueueSubmit`, with test fault injection where configured.
	///
	/// # Safety
	/// Same preconditions as `vkQueueSubmit`: every command buffer and resource
	/// named in `submits` must stay valid until `fence` is retired, and `queue`
	/// must be externally synchronized.
	unsafe fn submit_queue(
		&self,
		queue: vk::Queue,
		submits: &[vk::SubmitInfo<'_>],
		fence: vk::Fence,
	) -> Result<(), vk::Result> {
		#[cfg(test)]
		{
			let scripted = self.test_faults.lock().submits.pop_front();
			if let Some((call_real, override_res)) = scripted {
				if call_real {
					// SAFETY: caller upholds `vkQueueSubmit` preconditions.
					return unsafe { self.raw.queue_submit(queue, submits, fence) }.and(override_res);
				}
				return override_res;
			}
		}
		// SAFETY: caller upholds `vkQueueSubmit` preconditions.
		unsafe { self.raw.queue_submit(queue, submits, fence) }
	}

	/// Calls `vkGetFenceStatus`, with test overrides where configured.
	///
	/// # Safety
	/// `fence` must be a live fence of this device.
	unsafe fn fence_status(&self, fence: vk::Fence) -> Result<bool, vk::Result> {
		#[cfg(test)]
		{
			let mut faults = self.test_faults.lock();
			if let Some(result) = faults.fence_status.pop_front() {
				return result;
			}
			if faults.hold_polls || faults.stalled {
				return Ok(false);
			}
		}
		// SAFETY: caller guarantees `fence` is live on this device.
		unsafe { self.raw.get_fence_status(fence) }
	}

	/// Calls `vkWaitForFences(..., true, timeout)`, with test overrides where
	/// configured.
	///
	/// # Safety
	/// Every fence in `fences` must stay live and un-reset for the duration of
	/// the call.
	unsafe fn wait_fences(&self, fences: &[vk::Fence], timeout: u64) -> Result<(), vk::Result> {
		#[cfg(test)]
		{
			let (stalled, scripted) = {
				let mut faults = self.test_faults.lock();
				faults.wait_calls.push(fences.to_vec());
				(faults.stalled, faults.waits.pop_front())
			};
			if stalled {
				std::thread::sleep(std::time::Duration::from_millis(1));
				return Err(vk::Result::TIMEOUT);
			}
			if let Some((wait_real, result)) = scripted {
				if wait_real {
					// SAFETY: caller keeps every fence in `fences` live.
					let _ = unsafe { self.raw.wait_for_fences(fences, true, u64::MAX) };
				}
				return result;
			}
		}
		// SAFETY: caller keeps every fence in `fences` live and un-reset.
		unsafe { self.raw.wait_for_fences(fences, true, timeout) }
	}

	/// Calls `vkQueueWaitIdle` for indeterminate-submit or shutdown drain.
	///
	/// # Safety
	/// `queue` must be externally synchronized by the caller.
	unsafe fn wait_queue_idle(&self, queue: vk::Queue) -> Result<(), vk::Result> {
		#[cfg(test)]
		{
			let scripted = {
				let mut faults = self.test_faults.lock();
				faults.queue_idles += 1;
				faults.queue_idle_results.pop_front()
			};
			if let Some(result) = scripted {
				return result;
			}
		}
		// SAFETY: caller holds the queue lock.
		unsafe { self.raw.queue_wait_idle(queue) }
	}

	/// Blocks until every queue of the device is idle, for a lane whose own
	/// queue cannot be drained.
	fn device_idle(&self) -> Result<(), vk::Result> {
		let foreground = self
			.worker
			.as_ref()
			.map_or(&self.queue, |worker| &worker.foreground.queue);
		let _foreground = foreground.lock();
		let _background = self.background_queue.as_ref().map(|queue| queue.lock());
		// SAFETY: the device's only two queues are both locked, so no lane
		// uses either during the wait.
		unsafe { self.raw.device_wait_idle() }
	}

	/// Records an error from draining a queue after an indeterminate submit.
	fn report_queue_idle_error(&self, error: vk::Result) {
		let err = self.error("waiting for the queue", error);
		if error != vk::Result::ERROR_DEVICE_LOST {
			self.faults.raise(err);
		}
	}

	/// Frees every queued and unretired flight after a queue or device idle
	/// has established completion; no lock is held while they are dropped.
	fn land_all(&self) {
		let mut done = Vec::new();
		{
			let mut flights = self.flights.lock();
			while let Some(flight) = flights.queue.pop_front() {
				if self.lost() {
					self.failures.fetch_add(1, Ordering::Relaxed);
				}
				flights.fences.push(Arc::clone(&flight.fence));
				done.push(flight);
			}
			if let Some(last) = done.last() {
				self.completed.fetch_max(last.serial, Ordering::AcqRel);
			}
			let unretired = std::mem::take(&mut flights.unretired);
			for flight in unretired {
				flights.fences.push(Arc::clone(&flight.fence));
				done.push(flight);
			}
		}
		self.land(done);
	}

	/// Frees what the submissions the GPU ran held. Never blocks on the GPU,
	/// and device loss alone retires nothing: only a signaled fence does.
	pub fn poll(&self) {
		self.land_through(self.finished());
	}

	/// The serial of the last submission the GPU ran, all before it included,
	/// from the fences of those in flight. Never blocks on the GPU, and frees
	/// nothing ([`Self::poll`] does), which could sit in the driver.
	pub fn finished(&self) -> u64 {
		let flights = self.flights.lock();
		let mut finished = self.completed();
		for flight in &flights.queue {
			if flight.serial <= finished {
				continue;
			}
			// SAFETY: the fence is the device's and was submitted; it is reset
			// only once its flight left the queue, which is locked.
			match unsafe { self.fence_status(*flight.fence) } {
				Ok(true) => finished = flight.serial,
				Ok(false) => break,
				Err(e) => {
					let _ = self.error("polling a fence", e);
					break;
				},
			}
		}
		self.completed.fetch_max(finished, Ordering::AcqRel);
		finished
	}

	/// Frees the flights through `serial`, whose fences signaled or a wait
	/// retired; no lock is held while they are dropped.
	fn land_through(&self, serial: u64) {
		let mut done = Vec::new();
		{
			let mut flights = self.flights.lock();
			while let Some(flight) = flights.queue.front() {
				if flight.serial > serial {
					break;
				}
				let Some(flight) = flights.queue.pop_front() else {
					break;
				};
				if self.lost() {
					self.failures.fetch_add(1, Ordering::Relaxed);
				}
				flights.fences.push(Arc::clone(&flight.fence));
				done.push(flight);
			}
			if let Some(last) = done.last() {
				self.completed.fetch_max(last.serial, Ordering::AcqRel);
			}
		}
		self.land(done);
	}

	/// Frees what flights that ran held; no lock is held.
	fn land(&self, done: Vec<Flight>) {
		if done.is_empty() {
			return;
		}
		let mut staging = Vec::new();
		for flight in done {
			for recorder in flight.recorders {
				self.recycle(recorder);
			}
			for (swapchain, semaphore) in flight.acquired {
				swapchain.release(semaphore);
			}
			staging.extend(flight.staging);
			drop(flight.keep);
		}
		let mut uploads = self.uploads.lock();
		for mut chunk in staging {
			if chunk.size == CHUNK && uploads.spare.len() < SPARE_CHUNKS {
				chunk.cursor = 0;
				uploads.spare.push(chunk);
			} else {
				self.destroy_staging(chunk);
			}
		}
	}

	/// Blocks until the GPU ran submission `serial` and all before it.
	///
	/// On a healthy device, waits on a single target fence without allocating.
	/// On a lost device, explicitly waits on every unretired fence in the
	/// prefix through `serial` so a `VK_ERROR_DEVICE_LOST` return retires only
	/// the flights covered by that wait. A timeout alone retires nothing, and a
	/// non-loss wait error returns without spinning or retiring unproved work.
	pub fn wait_for(&self, serial: u64) -> Result<(), Error> {
		let mut waited_target = false;
		loop {
			self.poll();
			if self.completed() >= serial {
				return Ok(());
			}
			if !self.lost() {
				let target = {
					let flights = self.flights.lock();
					let flight = if waited_target {
						flights
							.queue
							.front()
							.filter(|flight| flight.serial <= serial)
					} else {
						flights
							.queue
							.iter()
							.rev()
							.find(|flight| flight.serial <= serial)
					};
					flight.map(|flight| {
						let covers_prefix = flights
							.queue
							.front()
							.is_some_and(|front| front.serial == flight.serial);
						(flight.serial, Arc::clone(&flight.fence), covers_prefix)
					})
				};
				let Some((target_serial, fence, covers_prefix)) = target else {
					return Ok(());
				};
				// SAFETY: `fence` pins the handle against a concurrent reset.
				match unsafe { self.wait_fences(&[*fence], WAIT_STEP_NS) } {
					Ok(()) => {
						if covers_prefix {
							self.land_through(target_serial);
							if target_serial >= serial {
								return Ok(());
							}
						} else {
							waited_target = true;
						}
					},
					Err(vk::Result::TIMEOUT) => {},
					Err(vk::Result::ERROR_DEVICE_LOST) => {
						let _ = self.error("waiting for a fence", vk::Result::ERROR_DEVICE_LOST);
						if covers_prefix {
							self.land_through(target_serial);
							return Ok(());
						}
						// Earlier flights in the prefix were not passed to this
						// wait; loop into the lost path to cover them explicitly.
					},
					Err(e) => return Err(self.error("waiting for a fence", e)),
				}
				continue;
			}
			let (covered, fences): (u64, Vec<Arc<vk::Fence>>) = {
				let flights = self.flights.lock();
				let mut covered = 0;
				let fences: Vec<_> = flights
					.queue
					.iter()
					.take_while(|flight| flight.serial <= serial)
					.map(|flight| {
						covered = flight.serial;
						Arc::clone(&flight.fence)
					})
					.collect();
				if fences.is_empty() {
					return Ok(());
				}
				(covered, fences)
			};
			let raw: Vec<vk::Fence> = fences.iter().map(|fence| **fence).collect();
			// SAFETY: `fences` pins every handle against a concurrent reset.
			match unsafe { self.wait_fences(&raw, WAIT_STEP_NS) } {
				Ok(()) => {
					self.land_through(covered);
					if covered >= serial {
						return Ok(());
					}
				},
				Err(vk::Result::TIMEOUT) => {},
				Err(vk::Result::ERROR_DEVICE_LOST) => {
					let _ = self.error("waiting for a fence", vk::Result::ERROR_DEVICE_LOST);
					self.land_through(covered);
					return Ok(());
				},
				Err(e) => return Err(self.error("waiting for a fence", e)),
			}
		}
	}

	/// A fence unsignaled, for the next submission.
	fn fence(&self) -> Result<Arc<vk::Fence>, Error> {
		let free = {
			let mut flights = self.flights.lock();
			let at = flights
				.fences
				.iter()
				.rposition(|f| Arc::strong_count(f) == 1);
			at.map(|i| flights.fences.swap_remove(i))
		};
		if let Some(fence) = free {
			// SAFETY: the fence's submission ran; nothing waits on it here.
			if let Err(e) = unsafe { self.raw.reset_fences(&[*fence]) } {
				// SAFETY: the fence is neither pending nor pinned by a waiter.
				unsafe { self.raw.destroy_fence(*fence, None) };
				return Err(self.error("resetting a fence", e));
			}
			return Ok(fence);
		}
		// SAFETY: a default fence is unsignaled.
		unsafe { self.raw.create_fence(&vk::FenceCreateInfo::default(), None) }
			.map(Arc::new)
			.map_err(|e| self.error("creating a fence", e))
	}

	/// Records into the upload batch, which runs before the next
	/// submission's recorders.
	pub fn upload<T>(
		&self,
		record: impl FnOnce(&Self, &mut Uploads) -> Result<T, Error>,
	) -> Result<T, Error> {
		if self.lost() {
			return Err(Self::gone("upload"));
		}
		let mut uploads = self.uploads.lock();
		record(self, &mut uploads)
	}

	/// Submits `recorders` after the uploads, waiting on `present`'s
	/// acquire semaphore, and presents it; returns the submission's serial
	/// (or the last one's when there was nothing to submit).
	pub fn submit(
		&self,
		recorders: Vec<Recorder>,
		keep: Vec<Keep>,
		stamps: Vec<(Arc<Watch>, u32)>,
		present: Option<Drawable>,
	) -> Result<u64, Error> {
		let Some(worker) = &self.worker else {
			return self.submit_local(recorders, keep, stamps, present, None);
		};
		let mut export = worker.export.lock();
		if recorders.is_empty() && present.is_none() && self.uploads.lock().recorder.is_none() {
			return Ok(self.submitted());
		}
		// Only the private renderer writes its resources. Import the primary
		// prefix (including any pending uploads to shared immutable inputs).
		// The worker's *own* first layouts and uploads use its own queue.
		let primary = &worker.foreground;
		let edges = (|| {
			if Arc::ptr_eq(&self.queue, &primary.queue) {
				primary.submit_local(Vec::new(), Vec::new(), Vec::new(), None, None)?;
				return Ok(None);
			}
			let start = self.semaphore()?;
			let done = self.semaphore()?;
			primary.submit_local(Vec::new(), Vec::new(), Vec::new(), None, Some(&start))?;
			self.uploads.lock().ready.push(start);
			Ok(Some(done))
		})();
		let done = match edges {
			Ok(done) => done,
			Err(e) => {
				for recorder in recorders {
					self.recycle(recorder);
				}
				return Err(e);
			},
		};
		let serial = self.submit_local(recorders, keep, stamps, present, done.as_ref())?;
		*export = done;
		Ok(serial)
	}

	fn semaphore(&self) -> Result<Arc<Semaphore>, Error> {
		// SAFETY: a default binary semaphore, initially unsignaled.
		let raw = unsafe {
			self
				.raw
				.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
		}
		.map_err(|e| self.error("creating a queue handoff", e))?;
		Ok(Arc::new(Semaphore { raw, shared: Arc::clone(&self.shared) }))
	}

	/// Waits only this lane's prefix. The primary's next submit acquires the
	/// finished writes; no interactive submission can wait on unfinished work.
	fn finish_background(&self) {
		let Some(worker) = &self.worker else {
			self.wait_idle();
			return;
		};
		// Even a canceled encode may have staged private initial layouts or
		// uploads without a draw. Flush just this lane's work before retirement.
		if !self.lost()
			&& let Err(error) = self.submit(Vec::new(), Vec::new(), Vec::new(), None)
		{
			self.faults.raise(error);
		}
		let mut export = worker.export.lock();
		let waited = match self.wait_for(self.submitted()) {
			Ok(()) => true,
			Err(error) => {
				self.faults.raise(error);
				false
			},
		};
		if let Some(done) = export.take()
			&& waited
			&& !self.lost()
		{
			worker.foreground.uploads.lock().ready.push(done);
		}
	}

	fn submit_local(
		&self,
		recorders: Vec<Recorder>,
		mut keep: Vec<Keep>,
		stamps: Vec<(Arc<Watch>, u32)>,
		present: Option<Drawable>,
		signal: Option<&Arc<Semaphore>>,
	) -> Result<u64, Error> {
		// The drawable keeps its acquisition until the queue accepts the
		// submission: an early return drops it, which gives the image and its
		// pending semaphore back to the swapchain for the next acquire.
		let mut uploads = self.uploads.lock();
		let image = present.as_ref().and_then(Drawable::image);
		let fresh = image.is_some_and(|(swapchain, index, _)| swapchain.fresh(index));
		if let Some(drawable) = &present
			&& fresh
		{
			// A first use of the image: it starts presentable, as every pass
			// into it leaves it. Should the submission fail, the image stays
			// fresh and the next one records this again.
			let cb = uploads.cb(self)?;
			let barrier = sync::image(
				drawable.raw_image(),
				vk::ImageAspectFlags::COLOR,
				vk::ImageLayout::UNDEFINED,
				vk::ImageLayout::PRESENT_SRC_KHR,
				vk::AccessFlags::empty(),
				vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
			);
			// SAFETY: the upload buffer records outside any pass.
			unsafe {
				self.raw.cmd_pipeline_barrier(
					cb,
					vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
					vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
					vk::DependencyFlags::empty(),
					&[],
					&[],
					&[barrier],
				);
			}
		}
		let batch = uploads.take(self);
		let (mut all, staging) = match batch {
			Ok(Some((recorder, upload_keep, staging))) => {
				keep.extend(upload_keep);
				(vec![recorder], staging)
			},
			Ok(None) => (Vec::new(), Vec::new()),
			Err(error) => {
				drop(uploads);
				for recorder in recorders {
					self.recycle(recorder);
				}
				return Err(error);
			},
		};
		all.extend(recorders);
		if all.is_empty() && present.is_none() && signal.is_none() && uploads.ready.is_empty() {
			return Ok(self.submitted());
		}
		let queue = self.queue.lock();
		// A background lane records on its own thread. Where the driver faults
		// on buffers of several threads in flight together
		// (`Caps::parallel_recording`), its work has the shared queue to
		// itself: the queue drains before and after it, and the lock keeps
		// the foreground from submitting in between.
		let alone = self.worker.is_some() && !self.caps.parallel_recording;
		if alone {
			// SAFETY: the queue is used under its lock.
			if let Err(e) = unsafe { self.wait_queue_idle(*queue) } {
				drop(queue);
				drop(uploads);
				self.give_back(all, staging);
				return Err(self.error("waiting for the queue", e));
			}
		}
		let serial = self.submitted() + 1;
		let fence = match self.fence() {
			Ok(fence) => fence,
			Err(error) => {
				drop(queue);
				drop(uploads);
				self.give_back(all, staging);
				return Err(error);
			},
		};
		let buffers: Vec<vk::CommandBuffer> = all.iter().map(|recorder| recorder.cb).collect();
		let mut waits = SmallVec::<[vk::Semaphore; 2]>::new();
		let mut stages = SmallVec::<[vk::PipelineStageFlags; 2]>::new();
		let mut signals = SmallVec::<[vk::Semaphore; 2]>::new();
		if let Some((swapchain, index, acquire)) = image {
			waits.push(acquire);
			stages.push(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT);
			signals.push(swapchain.present_semaphore(index));
		}
		if let Some(signal) = signal {
			signals.push(signal.raw);
		}
		// ALL_COMMANDS makes imported writes visible to every consumer,
		// including transfers and vertex input, in this and later batches.
		for edge in &uploads.ready {
			waits.push(edge.raw);
			stages.push(vk::PipelineStageFlags::ALL_COMMANDS);
		}
		let info = vk::SubmitInfo::default()
			.wait_semaphores(&waits)
			.wait_dst_stage_mask(&stages)
			.command_buffers(&buffers)
			.signal_semaphores(&signals);
		// SAFETY: every buffer finished recording and names live objects
		// (`keep` holds them); the queue is used under its lock.
		let outcome = classify_submit(unsafe { self.submit_queue(*queue, &[info], *fence) });
		match outcome {
			SubmitOutcome::Rejected(e) => {
				self.flights.lock().fences.push(fence);
				drop(queue);
				drop(uploads);
				self.give_back(all, staging);
				return Err(self.error("submitting", e));
			},
			SubmitOutcome::Indeterminate(e) => {
				// Indeterminate dispatch may have consumed the acquire
				// semaphore and signaled the present semaphore; take ownership
				// so `Drawable::drop` never puts it back in `held`, and mark
				// the swapchain outdated so the next acquire replaces it. An
				// idle queue doesn't tell whether the acquire still signals
				// its semaphore, so it is leaked: never waited on again,
				// reused or destroyed.
				let presented = present.and_then(Drawable::into_parts);
				if let Some(image) = &presented {
					image.swapchain.invalidate();
				}
				// SAFETY: the queue is used under its lock.
				let idle = unsafe { self.wait_queue_idle(*queue) };
				if matches!(idle, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
					uploads.ready.clear();
					self.flights.lock().fences.push(fence);
					drop(queue);
					drop(uploads);
					drop(presented);
					self.give_back(all, staging);
				} else {
					keep.extend(uploads.ready.drain(..).map(Keep::Semaphore));
					if let Some(signal) = signal {
						keep.push(Keep::Semaphore(Arc::clone(signal)));
					}
					if let Some(image) = presented {
						keep.push(Keep::Texture(image.texture));
						keep.push(Keep::Swapchain(image.swapchain));
					}
					self.flights.lock().unretired.push(Flight {
						serial: 0,
						fence,
						recorders: all,
						keep,
						staging,
						acquired: Vec::new(),
					});
					drop(queue);
					drop(uploads);
				}
				if let Err(wait_err) = idle {
					self.report_queue_idle_error(wait_err);
				}
				return Err(self.error("submitting", e));
			},
			SubmitOutcome::Accepted | SubmitOutcome::Lost => {},
		}
		for (watch, query) in &stamps {
			watch.stamped(*query, serial);
		}
		keep.extend(uploads.ready.drain(..).map(Keep::Semaphore));
		if let Some(signal) = signal {
			keep.push(Keep::Semaphore(Arc::clone(signal)));
		}
		// Accepted (or lost, which counts as submitted for pending/in-use
		// accounting): the submission owns the acquire semaphore until its
		// flight retires.
		let presented = present.and_then(Drawable::into_parts);
		if fresh && let Some(image) = &presented {
			image.swapchain.used(image.index);
		}
		let acquired = presented
			.as_ref()
			.map(|image| (Arc::clone(&image.swapchain), image.acquire))
			.into_iter()
			.collect();
		if let Some(image) = &presented {
			keep.push(Keep::Texture(image.texture.clone()));
		}
		self.flights.lock().queue.push_back(Flight {
			serial,
			fence,
			recorders: all,
			keep,
			staging,
			acquired,
		});
		self.submitted.store(serial, Ordering::Release);
		// Others may upload while the present waits for the display.
		drop(uploads);
		// A lost submit may not have signaled its present semaphore.
		let lost = matches!(outcome, SubmitOutcome::Lost);
		if !lost && let Some(image) = presented {
			image.swapchain.present(self, *queue, image.index);
		}
		let idle = if alone && !lost {
			// SAFETY: the queue is used under its lock.
			unsafe { self.wait_queue_idle(*queue) }
		} else {
			Ok(())
		};
		drop(queue);
		if lost {
			return Err(self.error("submitting", vk::Result::ERROR_DEVICE_LOST));
		}
		if let Err(e) = idle {
			self.report_queue_idle_error(e);
		}
		self.poll();
		Ok(serial)
	}

	/// Takes back recorders and staging a failed submission did not use.
	fn give_back(&self, recorders: Vec<Recorder>, staging: Vec<Staging>) {
		for recorder in recorders {
			self.recycle(recorder);
		}
		let mut uploads = self.uploads.lock();
		uploads.used.extend(staging);
	}

	/// Submits the pending uploads, waits until the GPU ran everything
	/// submitted, then frees what that held.
	pub fn wait_idle(&self) {
		if self.lost() {
			if let Err(error) = self.wait_for(self.submitted()) {
				self.faults.raise(error);
			}
			return;
		}
		let serial = self
			.submit(Vec::new(), Vec::new(), Vec::new(), None)
			.unwrap_or_else(|_| self.submitted());
		if let Err(error) = self.wait_for(serial) {
			self.faults.raise(error);
		}
	}

	/// Blocks the queue until it is idle, for destroying what presentation
	/// may still read (swapchains and their semaphores).
	pub fn queue_idle(&self) {
		if self.lost() {
			return;
		}
		let queue = self.queue.lock();
		// SAFETY: the queue is used under its lock.
		if let Err(e) = unsafe { self.raw.queue_wait_idle(*queue) } {
			drop(queue);
			let _ = self.error("waiting for the queue", e);
		}
	}

	/// Retires `swapchain`, replaced or without a window: takes the acquire
	/// semaphores of its images never presented, and submits a wait on them.
	pub fn consume(&self, swapchain: &Arc<Swapchain>) {
		let held = swapchain.take_held();
		let pin = (!held.is_empty()).then(|| Keep::Swapchain(Arc::clone(swapchain)));
		self.orphan(held);
		self.wait_orphans(pin);
	}

	/// Takes acquire semaphores whose signals nothing waits on, from a
	/// swapchain that goes: destroying one is valid only after a wait on it
	/// ran. The next [`Self::consume`] or the shutdown submits that wait.
	pub fn orphan(&self, semaphores: impl IntoIterator<Item = vk::Semaphore>) {
		self.flights.lock().orphans.extend(semaphores);
	}

	/// Submits a wait with no work on the orphaned semaphores, which holds
	/// `pin` and destroys them once it ran. They stay orphaned when the queue
	/// rejects it, and are leaked once the device is lost (the signals may
	/// never come).
	fn wait_orphans(&self, pin: Option<Keep>) {
		if self.lost() {
			return;
		}
		let orphans = std::mem::take(&mut self.flights.lock().orphans);
		if orphans.is_empty() {
			return;
		}
		let Ok(fence) = self.fence() else {
			self.orphan(orphans);
			return;
		};
		let queue = self.queue.lock();
		let stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; orphans.len()];
		let info = vk::SubmitInfo::default()
			.wait_semaphores(&orphans)
			.wait_dst_stage_mask(&stages);
		let serial = self.submitted() + 1;
		// SAFETY: the semaphores have pending signals from acquires; the queue
		// is used under its lock.
		let outcome = classify_submit(unsafe { self.submit_queue(*queue, &[info], *fence) });
		match outcome {
			SubmitOutcome::Accepted | SubmitOutcome::Lost => {
				let keep = orphans
					.into_iter()
					.map(|raw| {
						Keep::Semaphore(Arc::new(Semaphore { raw, shared: Arc::clone(&self.shared) }))
					})
					.chain(pin)
					.collect();
				self.flights.lock().queue.push_back(Flight {
					serial,
					fence,
					recorders: Vec::new(),
					keep,
					staging: Vec::new(),
					acquired: Vec::new(),
				});
				self.submitted.store(serial, Ordering::Release);
				drop(queue);
				if matches!(outcome, SubmitOutcome::Lost) {
					let _ = self.error("submitting acquire waits", vk::Result::ERROR_DEVICE_LOST);
				}
			},
			SubmitOutcome::Rejected(e) => {
				{
					let mut flights = self.flights.lock();
					flights.fences.push(fence);
					flights.orphans.extend(orphans);
				}
				drop(queue);
				let _ = self.error("submitting acquire waits", e);
			},
			SubmitOutcome::Indeterminate(e) => {
				// Whether the wait ran is unknown, so the semaphores can be
				// neither waited on again nor destroyed: they are leaked.
				// SAFETY: the queue is used under its lock.
				let idle = unsafe { self.wait_queue_idle(*queue) };
				if matches!(idle, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
					self.flights.lock().fences.push(fence);
				} else {
					self.flights.lock().unretired.push(Flight {
						serial: 0,
						fence,
						recorders: Vec::new(),
						keep: pin.into_iter().collect(),
						staging: Vec::new(),
						acquired: Vec::new(),
					});
				}
				drop(queue);
				if let Err(wait_err) = idle {
					self.report_queue_idle_error(wait_err);
				}
				let _ = self.error("submitting acquire waits", e);
			},
		}
	}

	/// A staging chunk of at least `size` bytes.
	fn staging(&self, size: u64) -> Result<Staging, Error> {
		let info = vk::BufferCreateInfo::default()
			.size(size)
			.usage(vk::BufferUsageFlags::TRANSFER_SRC)
			.sharing_mode(vk::SharingMode::EXCLUSIVE);
		let (buffer, allocation) =
			resources::buffer_memory(self, &info, Purpose::Upload, "stencil staging")?;
		Ok(Staging { buffer, allocation, size, cursor: 0 })
	}

	/// Destroys a staging chunk no work reads.
	fn destroy_staging(&self, chunk: Staging) {
		// SAFETY: no submitted work reads the chunk.
		unsafe { self.raw.destroy_buffer(chunk.buffer, None) };
		self.memory.free(&self.raw, &chunk.allocation);
	}
}

impl Uploads {
	/// The upload batch's command buffer, begun if need be.
	pub fn cb(&mut self, core: &Core) -> Result<vk::CommandBuffer, Error> {
		if let Some(recorder) = &self.recorder {
			return Ok(recorder.cb);
		}
		let recorder = core.recorder()?;
		let cb = recorder.cb;
		self.recorder = Some(recorder);
		Ok(cb)
	}

	/// Holds `keep` until the batch ran.
	pub fn keep(&mut self, keep: Keep) {
		self.keep.push(keep);
	}

	/// `len` bytes of staging that `fill` writes, as the buffer and offset
	/// a copy reads them from.
	pub fn stage(
		&mut self,
		core: &Core,
		len: u64,
		fill: impl FnOnce(&mut [u8]),
	) -> Result<(vk::Buffer, u64), Error> {
		let fits = |chunk: &Staging| chunk.cursor.next_multiple_of(16) + len <= chunk.size;
		if !self.current.as_ref().is_some_and(fits) {
			if let Some(full) = self.current.take() {
				self.used.push(full);
			}
			let reused = self.spare.iter().position(|chunk| chunk.size >= len);
			self.current = Some(match reused {
				Some(at) => self.spare.swap_remove(at),
				None => core.staging(len.max(CHUNK))?,
			});
		}
		let Some(chunk) = self.current.as_mut() else {
			return Err(Error::Gpu(stencil_i18n::tr!("error.no_staging").into_owned()));
		};
		let offset = chunk.cursor.next_multiple_of(16);
		chunk.cursor = offset + len;
		let Some(mapped) = chunk.allocation.mapped else {
			return Err(Error::Gpu(
				stencil_i18n::tr!("error.staging_memory_is_not_mapped").into_owned(),
			));
		};
		// SAFETY: `offset + len` lies inside the chunk, which is mapped whole
		// and whose bytes from `offset` no submitted copy reads yet.
		let bytes =
			unsafe { std::slice::from_raw_parts_mut(mapped.ptr().add(offset as usize), len as usize) };
		fill(bytes);
		Ok((chunk.buffer, offset))
	}

	/// Opens `texture` for writes: from its resting layout to
	/// `TRANSFER_DST_OPTIMAL`, unless the last write already did; a write
	/// after a write into it waits for that one.
	pub fn open(&mut self, core: &Core, texture: &Texture) -> Result<vk::CommandBuffer, Error> {
		let cb = self.cb(core)?;
		if self
			.open
			.as_ref()
			.is_some_and(|open| Arc::ptr_eq(&open.0, &texture.0))
		{
			let barrier = vk::MemoryBarrier::default()
				.src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
				.dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
			// SAFETY: the buffer records outside any pass.
			unsafe {
				core.raw.cmd_pipeline_barrier(
					cb,
					vk::PipelineStageFlags::TRANSFER,
					vk::PipelineStageFlags::TRANSFER,
					vk::DependencyFlags::empty(),
					&[barrier],
					&[],
					&[],
				);
			}
			return Ok(cb);
		}
		self.close(core);
		let inner = &texture.0;
		let barrier = sync::image(
			inner.image,
			inner.aspect,
			inner.rest,
			vk::ImageLayout::TRANSFER_DST_OPTIMAL,
			sync::EARLIER_WRITES,
			vk::AccessFlags::TRANSFER_WRITE,
		);
		// SAFETY: as above.
		unsafe {
			core.raw.cmd_pipeline_barrier(
				cb,
				sync::EARLIER,
				vk::PipelineStageFlags::TRANSFER,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&[barrier],
			);
		}
		self.open = Some(texture.clone());
		Ok(cb)
	}

	/// Puts the open texture back in its resting layout.
	pub fn close(&mut self, core: &Core) {
		let (Some(texture), Some(recorder)) = (self.open.take(), &self.recorder) else {
			return;
		};
		let inner = &texture.0;
		let barrier = sync::image(
			inner.image,
			inner.aspect,
			vk::ImageLayout::TRANSFER_DST_OPTIMAL,
			inner.rest,
			vk::AccessFlags::TRANSFER_WRITE,
			sync::LATER_ACCESS,
		);
		// SAFETY: the buffer records outside any pass.
		unsafe {
			core.raw.cmd_pipeline_barrier(
				recorder.cb,
				vk::PipelineStageFlags::TRANSFER,
				sync::LATER,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&[barrier],
			);
		}
		self.keep.push(Keep::Texture(texture));
	}

	/// The batch for submission, ended, with what it holds; `None` when
	/// nothing was recorded.
	#[allow(clippy::type_complexity, reason = "the parts of one batch")]
	fn take(&mut self, core: &Core) -> Result<Option<(Recorder, Vec<Keep>, Vec<Staging>)>, Error> {
		self.close(core);
		let Some(recorder) = self.recorder.take() else {
			return Ok(None);
		};
		let mut staging = std::mem::take(&mut self.used);
		if let Some(current) = self.current.take() {
			staging.push(current);
		}
		let keep = std::mem::take(&mut self.keep);
		if let Err(error) = core.end(&recorder) {
			core.recycle(recorder);
			self.used = staging;
			return Err(error);
		}
		Ok(Some((recorder, keep, staging)))
	}
}

impl Drop for Core {
	fn drop(&mut self) {
		// SAFETY: the owner drained this lane at shutdown and every resource
		// with a reference to it is gone. Other lanes may still be drawing.
		unsafe {
			let raw = &self.shared.raw;
			for recorder in self.recorders.get_mut().drain(..) {
				raw.destroy_command_pool(recorder.pool, None);
			}
			let flights = std::mem::take(self.flights.get_mut());
			for fence in &flights.fences {
				raw.destroy_fence(**fence, None);
			}
			// Any remaining `flights.queue` or `flights.unretired` entries
			// could not be proved retired even by `shutdown`'s queue/device
			// idle fallback; do not destroy their fences or pools here.
			drop(flights.queue);
			drop(flights.unretired);
			let uploads = std::mem::take(self.uploads.get_mut());
			for chunk in uploads
				.used
				.into_iter()
				.chain(uploads.current)
				.chain(uploads.spare)
			{
				raw.destroy_buffer(chunk.buffer, None);
				self.shared.memory.free(raw, &chunk.allocation);
			}
			if let Some(recorder) = uploads.recorder {
				raw.destroy_command_pool(recorder.pool, None);
			}
		}
	}
}

impl Drop for Shared {
	fn drop(&mut self) {
		// SAFETY: all lanes and their resources are gone.
		unsafe {
			let _ = self.raw.device_wait_idle();
			for (_, pass) in self.render_passes.get_mut().drain() {
				self.raw.destroy_render_pass(pass.raw, None);
			}
			for (_, layout) in self.set_layouts.get_mut().drain() {
				self.raw.destroy_descriptor_set_layout(layout.raw, None);
			}
			for entry in self.descriptors.get_mut().pools.drain(..) {
				self.raw.destroy_descriptor_pool(entry.raw, None);
			}
			self.raw.destroy_pipeline_cache(self.pipeline_cache, None);
			self.memory.destroy(&self.raw);
			let _records = LOADER_RECORDS.write();
			self.raw.destroy_device(None);
		}
	}
}

/// An open Vulkan device.
#[derive(Debug)]
pub struct Device {
	core:    Arc<Core>,
	primary: Arc<Primary>,
}

/// Primary submissions can still be made on behalf of a worker after the
/// original device handle drops. Drain the primary only at the last handle.
#[derive(Debug)]
struct Primary(Arc<Core>);

impl Drop for Primary {
	fn drop(&mut self) {
		self.0.shutdown();
		self.0.cache.flush(&self.0);
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		if self.core.worker.is_some() {
			self.core.shutdown();
		}
	}
}

impl Core {
	/// Break the references back to this lane held by pending work. The
	/// device handles, not the resource handles, own this final flush.
	fn shutdown(&self) {
		self.finish_background();
		// A loss reported concurrently with wait_for can end the wait
		// before its final poll. Retire those flights and their references.
		self.poll();
		self.wait_orphans(None);
		let has_pending = {
			let flights = self.flights.lock();
			!flights.queue.is_empty() || !flights.unretired.is_empty()
		};
		if has_pending {
			let queue_idle = {
				let queue = self.queue.lock();
				// SAFETY: the queue is used under its lock.
				unsafe { self.wait_queue_idle(*queue) }
			};
			let drained = match queue_idle {
				Ok(()) => true,
				Err(vk::Result::ERROR_DEVICE_LOST) => {
					let _ = self.error("waiting for the queue", vk::Result::ERROR_DEVICE_LOST);
					true
				},
				Err(e) => {
					self.report_queue_idle_error(e);
					match self.device_idle() {
						Ok(()) => true,
						Err(vk::Result::ERROR_DEVICE_LOST) => {
							let _ = self.error("waiting for the device", vk::Result::ERROR_DEVICE_LOST);
							true
						},
						Err(dev_err) => {
							self
								.faults
								.raise(self.error("waiting for the device", dev_err));
							false
						},
					}
				},
			};
			if drained {
				self.land_all();
			}
		}
		let mut uploads = self.uploads.lock();
		uploads.open = None;
		uploads.keep.clear();
	}
}

/// The format depth attachments render with: 32-bit float where the device
/// has it, else 24-bit, else 16-bit (every device has that).
fn depth_format(instance: &ash::Instance, physical: vk::PhysicalDevice) -> vk::Format {
	[vk::Format::D32_SFLOAT, vk::Format::X8_D24_UNORM_PACK32]
		.into_iter()
		.find(|&format| {
			// SAFETY: `physical` is a device of the live instance.
			let properties =
				unsafe { instance.get_physical_device_format_properties(physical, format) };
			properties
				.optimal_tiling_features
				.contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT)
		})
		.unwrap_or(vk::Format::D16_UNORM)
}

/// The sample counts images of `format` render with as `usage`.
fn image_samples(
	instance: &ash::Instance,
	physical: vk::PhysicalDevice,
	format: vk::Format,
	usage: vk::ImageUsageFlags,
) -> vk::SampleCountFlags {
	// SAFETY: `physical` is a device of the live instance.
	unsafe {
		instance.get_physical_device_image_format_properties(
			physical,
			format,
			vk::ImageType::TYPE_2D,
			vk::ImageTiling::OPTIMAL,
			usage,
			vk::ImageCreateFlags::empty(),
		)
	}
	.map_or(vk::SampleCountFlags::TYPE_1, |properties| properties.sample_counts)
}

/// Whether the environment turns dynamic rendering off, to run the render
/// pass path on a device that has both.
fn render_passes_forced() -> bool {
	std::env::var_os("STENCIL_VULKAN_RENDER_PASSES").is_some_and(|value| value == "1")
}

impl Device {
	/// What its handles share, for tests that build resources directly.
	#[cfg(test)]
	pub(super) const fn core(&self) -> &Arc<Core> {
		&self.core
	}

	/// Has the driver sit in the next `vkFreeDescriptorSets` until the
	/// returned sender drops.
	#[cfg(all(test, target_os = "linux"))]
	pub(crate) fn stall_frees(&self) -> flume::Sender<()> {
		let (open, gate) = flume::bounded(0);
		self.core.test_faults.lock().free_gate = Some(gate);
		open
	}

	/// Has the GPU finish nothing more, or go on.
	#[cfg(all(test, target_os = "linux"))]
	pub(crate) fn stall(&self, stalled: bool) {
		self.core.test_faults.lock().stalled = stalled;
	}

	/// Opens `adapter`'s device.
	pub fn open(adapter: &Adapter, faults: Arc<Faults>) -> Result<Self, Error> {
		let instance = &adapter.instance;
		let raw = &instance.raw;
		let physical = adapter.physical;
		let version = adapter.version;
		// SAFETY: `physical` is a device of the live instance.
		let (properties, supported, extensions, families, memory) = unsafe {
			(
				raw.get_physical_device_properties(physical),
				raw.get_physical_device_features(physical),
				raw.enumerate_device_extension_properties(physical)
					.unwrap_or_default(),
				raw.get_physical_device_queue_family_properties(physical),
				raw.get_physical_device_memory_properties(physical),
			)
		};
		let has = |name: &std::ffi::CStr| {
			extensions
				.iter()
				.any(|extension| extension.extension_name_as_c_str() == Ok(name))
		};
		// What the device offers of dynamic rendering and fault reports.
		let mut dynamic = vk::PhysicalDeviceDynamicRenderingFeatures::default();
		let mut fault = vk::PhysicalDeviceFaultFeaturesEXT::default();
		let khr_dynamic = has(khr::dynamic_rendering::NAME) && version >= vk::API_VERSION_1_2;
		let offers_dynamic = version >= vk::API_VERSION_1_3 || khr_dynamic;
		let offers_fault = has(ext::device_fault::NAME);
		{
			let mut features = vk::PhysicalDeviceFeatures2::default();
			if offers_dynamic {
				features = features.push_next(&mut dynamic);
			}
			if offers_fault {
				features = features.push_next(&mut fault);
			}
			// SAFETY: the chained structures are ones the device offers.
			unsafe { raw.get_physical_device_features2(physical, &mut features) };
		}
		let use_dynamic =
			offers_dynamic && dynamic.dynamic_rendering == vk::TRUE && !render_passes_forced();
		let use_fault = offers_fault && fault.device_fault == vk::TRUE;
		let mut wanted: Vec<*const std::ffi::c_char> = Vec::new();
		let presents = has(khr::swapchain::NAME);
		if presents {
			wanted.push(khr::swapchain::NAME.as_ptr());
		}
		let core_dynamic = use_dynamic && version >= vk::API_VERSION_1_3;
		if use_dynamic && !core_dynamic {
			wanted.push(khr::dynamic_rendering::NAME.as_ptr());
		}
		if use_fault {
			wanted.push(ext::device_fault::NAME.as_ptr());
		}
		let sample_shading = supported.sample_rate_shading == vk::TRUE;
		let anisotropy = supported.sampler_anisotropy == vk::TRUE;
		let robust = resources::is_qualcomm_proprietary(properties.vendor_id, adapter.driver_id)
			&& supported.robust_buffer_access == vk::TRUE;
		let enabled = vk::PhysicalDeviceFeatures::default()
			.sample_rate_shading(sample_shading)
			.sampler_anisotropy(anisotropy)
			.robust_buffer_access(robust);
		// Without parallel recording the background lane takes turns with the
		// foreground on one queue (`Core::submit_local`).
		let second_queue =
			adapter.parallel_recording && families[adapter.family as usize].queue_count >= 2;
		let priorities = [1.0, 0.0];
		let queues = [vk::DeviceQueueCreateInfo::default()
			.queue_family_index(adapter.family)
			.queue_priorities(&priorities[..=usize::from(second_queue)])];
		let mut enable_dynamic =
			vk::PhysicalDeviceDynamicRenderingFeatures::default().dynamic_rendering(true);
		let mut enable_fault = vk::PhysicalDeviceFaultFeaturesEXT::default().device_fault(true);
		let mut info = vk::DeviceCreateInfo::default()
			.queue_create_infos(&queues)
			.enabled_extension_names(&wanted)
			.enabled_features(&enabled);
		if use_dynamic {
			info = info.push_next(&mut enable_dynamic);
		}
		if use_fault {
			info = info.push_next(&mut enable_fault);
		}
		// Creating the device adds the loader's record of it; loading its
		// commands may look records up.
		let records = LOADER_RECORDS.write();
		// SAFETY: `info` names extensions and features the device offers and
		// no more queues than the selected family offers.
		let device = unsafe { raw.create_device(physical, &info, None) }
			.map_err(|e| Error::Device(format!("vkCreateDevice: {e}")))?;
		let rendering = use_dynamic.then(|| {
			if core_dynamic {
				Rendering::Core
			} else {
				Rendering::Khr(khr::dynamic_rendering::Device::new(raw, &device))
			}
		});
		let swapchain = presents.then(|| khr::swapchain::Device::new(raw, &device));
		let debug = instance
			.debug
			.then(|| ext::debug_utils::Device::new(raw, &device));
		let fault = use_fault.then(|| ext::device_fault::Device::new(raw, &device));
		drop(records);
		// SAFETY: queue zero was requested; queue one only on a family with room.
		let queue = unsafe { device.get_device_queue(adapter.family, 0) };
		let background_queue = second_queue.then(|| {
			// SAFETY: queue one was requested in this family.
			Arc::new(Mutex::new(unsafe { device.get_device_queue(adapter.family, 1) }))
		});
		let limits = &properties.limits;
		let depth_format = depth_format(raw, physical);
		let attachment = vk::ImageUsageFlags::COLOR_ATTACHMENT;
		// Canvases are RGBA; a BGRA drawable may be the resolve target.
		let color_counts = limits.framebuffer_color_sample_counts
			& image_samples(raw, physical, vk::Format::R8G8B8A8_UNORM, attachment)
			& image_samples(raw, physical, vk::Format::B8G8R8A8_UNORM, attachment);
		let depth_counts = color_counts
			& limits.framebuffer_depth_sample_counts
			& image_samples(
				raw,
				physical,
				depth_format,
				vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
			);
		// Color targets' counts promise shading per sample (the 2D shaders
		// interpolate at samples); depth passes' counts only rasterization and
		// resolve, which pipelines without per-sample shading get anyway (no
		// pipeline sets `sampleShadingEnable`).
		let samples = if sample_shading {
			conv::sample_bits(color_counts)
		} else {
			1 << 1
		};
		let depth_samples = conv::sample_bits(depth_counts);
		let timestamp_bits = families[adapter.family as usize].timestamp_valid_bits;
		let allocator = Allocator::new(&memory);
		let caps = Caps {
			max_texture_size: limits
				.max_image_dimension2_d
				.min(limits.max_framebuffer_width)
				.min(limits.max_framebuffer_height),
			max_layers: limits.max_image_array_layers,
			samples,
			depth_samples,
			// Transient attachments get lazily allocated memory, which tilers
			// never back.
			transient_free: allocator.has_lazy(),
			max_anisotropy: if anisotropy {
				limits.max_sampler_anisotropy.clamp(1.0, 16.0) as u16
			} else {
				1
			},
			fragment_storage: limits.max_per_stage_descriptor_storage_buffers,
			timestamps: timestamp_bits > 0 && limits.timestamp_period > 0.0,
			// Drivers compile pipelines on the calling thread, and do so
			// thread-safely.
			parallel_pipelines: true,
			parallel_recording: adapter.parallel_recording,
		};
		let limits = Limits {
			buffer_align:      limits
				.min_uniform_buffer_offset_alignment
				.max(limits.min_storage_buffer_offset_alignment)
				.max(crate::gpu::UNIFORM_ALIGN),
			dynamic_uniforms:  limits.max_descriptor_set_uniform_buffers_dynamic,
			dynamic_storage:   limits.max_descriptor_set_storage_buffers_dynamic,
			timestamp_period:  f64::from(limits.timestamp_period),
			timestamp_mask:    if timestamp_bits >= 64 {
				u64::MAX
			} else {
				(1 << timestamp_bits) - 1
			},
			max_uniform_range: u64::from(limits.max_uniform_buffer_range),
		};
		let (mut saver, kept) = Saver::load(Identity::of(&properties));
		let (pipeline_cache, warm) = cache::create(&device, kept.as_deref());
		if kept.is_some() && !warm {
			saver.refused();
		}
		tracing::info!(bytes = kept.as_ref().map_or(0, Vec::len), warm, "vulkan pipeline cache");
		let shared = Shared {
			swapchain,
			debug,
			fault,
			memory: allocator,
			rendering,
			limits,
			caps,
			depth_format,
			vendor: properties.vendor_id,
			robust,
			vertex_textures: AtomicBool::new(false),
			pipeline_cache,
			cache: saver,
			set_layouts: Mutex::default(),
			render_passes: Mutex::default(),
			faults,
			descriptors: Mutex::default(),
			background_queue,
			ids: AtomicU64::new(0),
			lost: AtomicBool::new(false),
			failures: AtomicU64::new(0),
			reason: Mutex::new(None),
			instance: Arc::clone(instance),
			physical,
			family: adapter.family,
			version,
			raw: device,
		};
		let core = Core::new(Arc::new(shared), Arc::new(Mutex::new(queue)), None);
		tracing::info!(
			dynamic_rendering = core.rendering.is_some(),
			lazy_memory = core.memory.has_lazy(),
			robust_buffer_access = core.robust,
			depth = ?core.depth_format,
			"vulkan device open"
		);
		Ok(Self { primary: Arc::new(Primary(Arc::clone(&core))), core })
	}
}

impl backend::Device<Vulkan> for Device {
	const PREFETCHES: bool = true;

	fn background(&self) -> Option<Self> {
		let foreground = &self.primary.0;
		let queue = foreground
			.background_queue
			.as_ref()
			.unwrap_or(&foreground.queue);
		let worker = Worker { foreground: Arc::clone(foreground), export: Mutex::default() };
		Some(Self {
			core:    Core::new(Arc::clone(&foreground.shared), Arc::clone(queue), Some(worker)),
			primary: Arc::clone(&self.primary),
		})
	}

	fn finish_background(&self) {
		self.core.finish_background();
	}

	fn caps(&self) -> Caps {
		self.core.caps
	}

	fn texture(&self, desc: &TextureDesc<'_>) -> Result<Texture, Error> {
		resources::texture(&self.core, desc)
	}

	fn sampler(&self, desc: &SamplerDesc<'_>) -> Result<Sampler, Error> {
		resources::sampler(&self.core, desc)
	}

	fn buffer(&self, desc: &BufferDesc<'_>, contents: Option<&[u8]>) -> Result<Buffer, Error> {
		resources::buffer(&self.core, desc, contents)
	}

	fn stream(&self, label: &str, size: u64, uses: BufferUses) -> Result<Stream, Error> {
		stream::stream(&self.core, label, size, uses)
	}

	fn shader(&self, label: &str, wgsl: &str) -> Result<Shader, Error> {
		resources::shader(&self.core, label, wgsl)
	}

	fn layout(&self, desc: &LayoutDesc<'_>) -> Result<Layout, Error> {
		resources::layout(&self.core, desc)
	}

	fn prefetch_pipeline(&self, desc: &PipelineDesc<'_, Vulkan>) {
		resources::prefetch(&self.core, desc);
	}

	fn pipeline(&self, desc: &PipelineDesc<'_, Vulkan>) -> Result<Pipeline, Error> {
		resources::pipeline(&self.core, desc)
	}

	fn bindings(
		&self,
		layout: &Layout,
		group: u32,
		binds: &[Bind<'_, Vulkan>],
	) -> Result<Bindings, Error> {
		resources::bindings(&self.core, layout, group, binds)
	}

	fn write_texture(
		&self,
		texture: &Texture,
		to: &TextureWrite,
		texels: &[u8],
	) -> Result<(), Error> {
		resources::write_texture(&self.core, texture, to, texels)
	}

	fn write_buffer(&self, buffer: &Buffer, offset: u64, bytes: &[u8]) -> Result<(), Error> {
		resources::write_buffer(&self.core, buffer, offset, bytes)
	}

	fn commands(&self) -> Result<Commands, Error> {
		Commands::new(&self.core)
	}

	fn submit(
		&self,
		commands: impl IntoIterator<Item = Commands>,
		present: Option<Drawable>,
	) -> Result<(), Error> {
		let mut recorders = Vec::new();
		let mut keep = Vec::new();
		let mut stamps = Vec::new();
		let mut failed = None;
		for commands in commands {
			match commands.finish() {
				Ok((recorder, held, stamped)) => {
					recorders.push(recorder);
					keep.extend(held);
					stamps.extend(stamped);
				},
				Err(error) => failed = Some(error),
			}
		}
		if self.core.lost() {
			for recorder in recorders {
				self.core.recycle(recorder);
			}
			self.core.poll();
			return Ok(());
		}
		self.core.submit(recorders, keep, stamps, present)?;
		Saver::tick(&self.core);
		failed.map_or(Ok(()), Err)
	}

	fn read_texture(&self, texture: &Texture, rect: [u32; 4]) -> Result<Vec<u8>, Error> {
		resources::read_texture(&self.core, texture, rect)
	}

	fn stopwatch(&self, laps: u32) -> Option<Stopwatch> {
		stopwatch::stopwatch(&self.core, laps)
	}

	fn retire_completed(&self) {
		self.core.poll();
	}

	fn committed(&self) -> u64 {
		self.core.submitted()
	}

	fn completed(&self) -> u64 {
		self.core.finished()
	}

	fn wait(&self) {
		self.core.finish_background();
	}

	fn keep_pipelines(&self) {
		Saver::settle(&self.core);
	}

	fn lost(&self) -> bool {
		self.core.lost()
	}

	fn lost_reason(&self) -> Option<String> {
		self.core.reason.lock().clone()
	}

	fn failures(&self) -> u64 {
		self.core.failures.load(Ordering::Relaxed)
	}

	fn allocated(&self) -> Option<u64> {
		Some(self.core.memory.allocated())
	}

	unsafe fn surface(&self, target: SurfaceTarget) -> Result<Surface, Error> {
		// SAFETY: the caller's contract is this function's.
		unsafe { surface::surface(&self.core, target) }
	}
}

#[cfg(test)]
mod tests {
	use ash::vk::{self, Handle as _};
	use smallvec::smallvec;

	use super::{DescriptorPools, Freeing};

	#[test]
	fn worker_copy_imports_pending_uploads_and_exports_visible_texels() {
		use super::{super::instance, Device};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses,
			backend::{Commands as _, Device as _},
			types::{InstanceDesc, TextureCopy},
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return; // No headless Vulkan driver installed.
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let worker = primary.background().unwrap();
		let size = [2, 1];
		let desc = TextureDesc::new(
			"queue handoff",
			Format::Rgba8,
			size,
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let source = primary.texture(&desc).unwrap();
		let result = worker.texture(&desc).unwrap();
		let pixels = [16, 32, 64, 128, 128, 32, 16, 255];
		let write = TextureWrite { at: [0, 0], size, layer: 0, mip: 0, stride: 8 };
		primary.write_texture(&source, &write, &pixels).unwrap();
		let mut commands = worker.commands().unwrap();
		commands.copy(&TextureCopy {
			src: &source,
			src_at: [0, 0],
			dst: &result,
			dst_at: [0, 0],
			size,
			layers: 1,
			dst_layer: 0,
		});
		worker.submit([commands], None).unwrap();
		drop(source);
		worker.finish_background();
		assert_eq!(primary.read_texture(&result, [0, 0, 2, 1]).unwrap(), pixels);

		// A worker can retire after uploads but before encoding any draws.
		let tail = [1, 2, 3, 4, 5, 6, 7, 8];
		worker.write_texture(&result, &write, &tail).unwrap();
		worker.finish_background();
		drop(worker);
		assert_eq!(primary.read_texture(&result, [0, 0, 2, 1]).unwrap(), tail);
	}

	#[test]
	fn without_parallel_recording_a_worker_submission_runs_alone_on_the_shared_queue() {
		use std::sync::Arc;

		use super::{super::instance, Device};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(mut adapter) = instance::adapters(desc).into_iter().next() else {
			return; // No headless Vulkan driver installed.
		};
		adapter.parallel_recording = false;
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let worker = primary.background().unwrap();
		assert!(Arc::ptr_eq(&primary.core.queue, &worker.core.queue));
		let desc = TextureDesc::new(
			"lone worker",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = worker.texture(&desc).unwrap();
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };
		worker
			.write_texture(&texture, &write, &[10, 20, 30, 40])
			.unwrap();
		let serial = worker
			.core
			.submit(Vec::new(), Vec::new(), Vec::new(), None)
			.unwrap();
		// The queue drained of the foreground's work before it and of its own
		// after it.
		assert_eq!(worker.core.test_faults.lock().queue_idles, 2);
		assert_eq!(worker.core.completed(), serial);
		assert_eq!(primary.core.test_faults.lock().queue_idles, 0);
		worker.finish_background();
		assert_eq!(primary.read_texture(&texture, [0, 0, 1, 1]).unwrap(), [10, 20, 30, 40]);
	}

	#[test]
	fn an_idle_device_releases_the_last_frames_textures_without_another_submit() {
		use std::sync::Arc;

		use super::{super::instance, Device};
		use crate::gpu::{Format, TextureDesc, Uses, backend::Device as _, types::InstanceDesc};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return; // No headless Vulkan driver installed.
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let core = primary.core();
		let desc = TextureDesc::new("idle target", Format::Rgba8, [1, 1], Uses::TARGET);
		let texture = primary.texture(&desc).unwrap();
		let held = Arc::downgrade(&texture.0);
		// The initial layout transition keeps the target through submission.
		core.test_faults.lock().hold_polls = true;
		primary.submit([], None).unwrap();
		drop(texture);
		primary.retire_completed();
		assert!(held.upgrade().is_some(), "still in flight");

		// SAFETY: the queue lock excludes submissions during the test's wait.
		unsafe { core.wait_queue_idle(*core.queue.lock()) }.unwrap();
		core.test_faults.lock().hold_polls = false;
		primary.retire_completed();
		assert!(held.upgrade().is_none(), "nothing else draws to retire the flight");
	}

	#[test]
	fn lost_submit_keeps_work_until_a_wait_retires_it() {
		use std::sync::{Arc, atomic::Ordering};

		use super::{super::instance, Device, Keep};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return; // No headless Vulkan driver installed.
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"lost readback",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };
		primary
			.write_texture(&texture, &write, &[10, 20, 30, 40])
			.unwrap();
		// Flush texture creation and initial upload separately so the fault hits
		// only the readback copy submission.
		primary.wait();
		let core = primary.core();
		core.test_faults.lock().wait_calls.clear();
		assert!(core.flights.lock().queue.is_empty());
		let prior = core.submitted();

		core
			.test_faults
			.lock()
			.submits
			.push_back((true, Err(vk::Result::ERROR_DEVICE_LOST)));
		assert!(primary.read_texture(&texture, [0, 0, 1, 1]).is_err());
		assert!(core.lost());
		assert_eq!(core.submitted(), prior + 1);

		let (lost_fence, weak_readback) = {
			let flights = core.flights.lock();
			assert_eq!(flights.queue.len(), 1, "the lost submission may still be pending");
			let flight = flights.queue.front().unwrap();
			assert_eq!(flight.serial, prior + 1);
			assert!(
				!flights.fences.iter().any(|fence| **fence == *flight.fence),
				"its fence must not be recycled before retirement"
			);
			assert!(
				flight
					.keep
					.iter()
					.any(|keep| matches!(keep, Keep::Texture(t) if t.0.image == texture.0.image)),
				"the source texture must stay owned by the pending submission"
			);
			let buffers: Vec<_> = flight
				.keep
				.iter()
				.filter_map(|keep| match keep {
					Keep::Buffer(buf) => Some(buf),
					_ => None,
				})
				.collect();
			assert_eq!(buffers.len(), 1, "only the readback destination buffer should be kept");
			assert!(!flight.recorders.is_empty(), "its command pool must stay pending");
			(*flight.fence, Arc::downgrade(&buffers[0].0))
		};
		assert_eq!(weak_readback.strong_count(), 1, "the flight is the sole buffer owner");

		// Keep the fence deterministically unsignaled so poll() and a timed-out
		// wait are exercised even on a fast software driver.
		{
			let mut faults = core.test_faults.lock();
			faults.hold_polls = true;
			faults.waits.push_back((false, Err(vk::Result::TIMEOUT)));
			faults
				.waits
				.push_back((true, Err(vk::Result::ERROR_DEVICE_LOST)));
		}
		core.poll();
		assert_eq!(core.flights.lock().queue.len(), 1, "poll() must not retire on lost flag");
		assert_eq!(weak_readback.strong_count(), 1, "readback buffer stays alive across poll()");
		assert_eq!(core.completed(), prior);

		core.wait_for(prior + 1).unwrap();
		assert!(core.flights.lock().queue.is_empty());
		assert_eq!(core.completed(), prior + 1);
		assert_eq!(weak_readback.strong_count(), 0, "readback buffer drops on retirement");
		assert_eq!(core.failures.load(Ordering::Relaxed), 1);
		assert_eq!(
			core.test_faults.lock().wait_calls,
			vec![vec![lost_fence], vec![lost_fence]],
			"timeout retires nothing; covering DEVICE_LOST wait retires the flight"
		);
		// A repeated wait does not double-retire or re-count the flight.
		core.wait_for(prior + 1).unwrap();
		assert_eq!(core.failures.load(Ordering::Relaxed), 1);
		assert_eq!(core.test_faults.lock().wait_calls.len(), 2);
	}

	#[test]
	fn accepted_work_waits_for_covering_loss_and_respects_prefix_boundary() {
		use super::{super::instance, Device};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return;
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"prefix boundary",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		primary.wait();
		let core = primary.core();
		core.test_faults.lock().wait_calls.clear();
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };

		core.test_faults.lock().hold_polls = true;
		let mut serials = Vec::new();
		for byte in [1_u8, 2, 3] {
			primary
				.write_texture(&texture, &write, &[byte, 0, 0, 255])
				.unwrap();
			serials.push(
				core
					.submit(Vec::new(), Vec::new(), Vec::new(), None)
					.unwrap(),
			);
		}
		let fences: Vec<vk::Fence> = core
			.flights
			.lock()
			.queue
			.iter()
			.map(|flight| *flight.fence)
			.collect();
		assert_eq!(fences.len(), 3);

		// Device loss reported elsewhere must not make poll() retire flights.
		core.lose();
		core.poll();
		assert_eq!(core.flights.lock().queue.len(), 3);

		// Wait through serials[1]: timeout retires nothing, then DEVICE_LOST
		// retires only flights 0 and 1, leaving flight 2 pending.
		{
			let mut faults = core.test_faults.lock();
			faults.waits.push_back((false, Err(vk::Result::TIMEOUT)));
			faults
				.waits
				.push_back((true, Err(vk::Result::ERROR_DEVICE_LOST)));
		}
		core.wait_for(serials[1]).unwrap();
		assert_eq!(core.completed(), serials[1]);
		assert_eq!(core.flights.lock().queue.len(), 1);
		assert_eq!(core.flights.lock().queue.front().unwrap().serial, serials[2]);
		assert_eq!(core.test_faults.lock().wait_calls, vec![vec![fences[0], fences[1]], vec![
			fences[0], fences[1]
		]]);

		// Covering the final flight retires it cleanly before teardown.
		core
			.test_faults
			.lock()
			.waits
			.push_back((true, Err(vk::Result::ERROR_DEVICE_LOST)));
		core.wait_for(serials[2]).unwrap();
		assert!(core.flights.lock().queue.is_empty());
		assert_eq!(core.completed(), serials[2]);
		assert_eq!(core.test_faults.lock().wait_calls.last(), Some(&vec![fences[2]]));
	}

	#[test]
	fn healthy_wait_pins_one_fence_and_covers_prefix_if_first_loss_hits() {
		use super::{super::instance, Device};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return;
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"healthy wait",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		primary.wait();
		let core = primary.core();
		core.test_faults.lock().wait_calls.clear();
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };

		// Healthy multi-flight wait: only the target fence is passed; a timeout
		// retires nothing before the subsequent wait succeeds.
		core.test_faults.lock().hold_polls = true;
		primary
			.write_texture(&texture, &write, &[1, 0, 0, 255])
			.unwrap();
		let _s1 = core
			.submit(Vec::new(), Vec::new(), Vec::new(), None)
			.unwrap();
		primary
			.write_texture(&texture, &write, &[2, 0, 0, 255])
			.unwrap();
		let s2 = core
			.submit(Vec::new(), Vec::new(), Vec::new(), None)
			.unwrap();
		let fence_2 = *core.flights.lock().queue.back().unwrap().fence;
		{
			let mut faults = core.test_faults.lock();
			faults.hold_polls = false;
			faults.fence_status.push_back(Ok(false));
			faults.fence_status.push_back(Ok(false));
			faults.waits.push_back((false, Err(vk::Result::TIMEOUT)));
			faults.waits.push_back((true, Ok(())));
		}
		core.wait_for(s2).unwrap();
		assert!(!core.lost());
		assert!(core.flights.lock().queue.is_empty());
		assert_eq!(
			core.test_faults.lock().wait_calls,
			vec![vec![fence_2], vec![fence_2]],
			"healthy wait should pin only the target fence across timeout and completion"
		);

		// If the single-fence healthy wait is the first call to report loss,
		// earlier unretired flights must still be explicitly covered.
		{
			let mut faults = core.test_faults.lock();
			faults.wait_calls.clear();
			faults.hold_polls = true;
		}
		primary
			.write_texture(&texture, &write, &[3, 0, 0, 255])
			.unwrap();
		let _s3 = core
			.submit(Vec::new(), Vec::new(), Vec::new(), None)
			.unwrap();
		primary
			.write_texture(&texture, &write, &[4, 0, 0, 255])
			.unwrap();
		let s4 = core
			.submit(Vec::new(), Vec::new(), Vec::new(), None)
			.unwrap();
		let fences: Vec<vk::Fence> = core
			.flights
			.lock()
			.queue
			.iter()
			.map(|flight| *flight.fence)
			.collect();
		assert_eq!(fences.len(), 2);
		{
			let mut faults = core.test_faults.lock();
			faults
				.waits
				.push_back((false, Err(vk::Result::ERROR_DEVICE_LOST)));
			faults
				.waits
				.push_back((true, Err(vk::Result::ERROR_DEVICE_LOST)));
		}
		core.wait_for(s4).unwrap();
		assert!(core.lost());
		assert!(core.flights.lock().queue.is_empty());
		assert_eq!(
			core.test_faults.lock().wait_calls,
			vec![vec![fences[1]], vec![fences[0], fences[1]]],
			"first loss on target fence must loop to cover earlier prefix fences"
		);
	}

	#[test]
	fn rejected_and_indeterminate_submits_do_not_stall_later_retirement() {
		use super::{super::instance, Device};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return;
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"rejected submit",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		let pixels = [11_u8, 22, 33, 44];
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };
		primary.write_texture(&texture, &write, &pixels).unwrap();
		primary.wait();
		let core = primary.core();

		for error in [vk::Result::ERROR_OUT_OF_HOST_MEMORY, vk::Result::ERROR_OUT_OF_DEVICE_MEMORY] {
			let prior = core.submitted();
			let idles_before = core.test_faults.lock().queue_idles;
			core
				.test_faults
				.lock()
				.submits
				.push_back((false, Err(error)));
			assert!(primary.read_texture(&texture, [0, 0, 1, 1]).is_err());
			assert!(!core.lost());
			assert_eq!(core.submitted(), prior);
			assert!(core.flights.lock().queue.is_empty());
			assert_eq!(core.test_faults.lock().queue_idles, idles_before);
			assert_eq!(primary.read_texture(&texture, [0, 0, 1, 1]).unwrap(), pixels);
		}

		// Both validation errors and ERROR_UNKNOWN are indeterminate: they
		// drain the queue whether or not the driver dispatched the batch.
		for error in [vk::Result::ERROR_VALIDATION_FAILED_EXT, vk::Result::ERROR_UNKNOWN] {
			for call_real in [false, true] {
				let prior = core.submitted();
				let idles_before = core.test_faults.lock().queue_idles;
				core
					.test_faults
					.lock()
					.submits
					.push_back((call_real, Err(error)));
				assert!(primary.read_texture(&texture, [0, 0, 1, 1]).is_err());
				assert!(!core.lost());
				assert_eq!(core.submitted(), prior);
				assert!(core.flights.lock().queue.is_empty());
				assert!(core.flights.lock().unretired.is_empty());
				assert_eq!(core.test_faults.lock().queue_idles, idles_before + 1);
				assert_eq!(primary.read_texture(&texture, [0, 0, 1, 1]).unwrap(), pixels);
			}
		}
	}

	#[test]
	fn failed_indeterminate_drain_retains_batch_until_shutdown_drains_it() {
		use std::sync::Arc;

		use super::{super::instance, Device, Keep};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return;
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"failed drain",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		let pixels = [5_u8, 6, 7, 8];
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };
		primary.write_texture(&texture, &write, &pixels).unwrap();
		primary.wait();
		let core = Arc::clone(primary.core());
		let prior = core.submitted();

		{
			let mut faults = core.test_faults.lock();
			faults
				.submits
				.push_back((true, Err(vk::Result::ERROR_UNKNOWN)));
			faults
				.queue_idle_results
				.push_back(Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY));
		}
		assert!(primary.read_texture(&texture, [0, 0, 1, 1]).is_err());
		assert!(!core.lost());
		assert_eq!(core.submitted(), prior);
		assert!(core.flights.lock().queue.is_empty());

		let weak_readback = {
			let flights = core.flights.lock();
			assert_eq!(flights.unretired.len(), 1);
			let flight = &flights.unretired[0];
			assert!(
				!flights.fences.iter().any(|fence| **fence == *flight.fence),
				"unproved fence must not be recycled"
			);
			let buf = flight
				.keep
				.iter()
				.find_map(|keep| match keep {
					Keep::Buffer(buf) => Some(buf),
					_ => None,
				})
				.expect("readback buffer must stay owned until drain succeeds");
			Arc::downgrade(&buf.0)
		};
		assert_eq!(weak_readback.strong_count(), 1);

		// Ordinary submissions continue without stalling on the unretired batch.
		assert_eq!(primary.read_texture(&texture, [0, 0, 1, 1]).unwrap(), pixels);
		assert_eq!(weak_readback.strong_count(), 1);

		// Teardown drains the queue and releases the unretired batch cleanly.
		drop(texture);
		drop(primary);
		assert_eq!(weak_readback.strong_count(), 0);
		assert!(core.flights.lock().unretired.is_empty());
	}

	#[test]
	fn worker_shutdown_drains_the_device_when_its_queue_cannot() {
		use std::sync::Arc;

		use super::{super::instance, Device};
		use crate::gpu::{
			Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return;
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"worker drain",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		let pixels = [1_u8, 2, 3, 4];
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };
		primary.write_texture(&texture, &write, &pixels).unwrap();
		primary.wait();

		let worker = primary.background().unwrap();
		let core = Arc::clone(worker.core());
		{
			let mut faults = core.test_faults.lock();
			faults
				.submits
				.push_back((true, Err(vk::Result::ERROR_UNKNOWN)));
			// Both the drain after the submission and the one at shutdown fail.
			faults
				.queue_idle_results
				.extend([Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY); 2]);
		}
		assert!(worker.read_texture(&texture, [0, 0, 1, 1]).is_err());
		assert_eq!(core.flights.lock().unretired.len(), 1);

		drop(worker);
		assert!(core.flights.lock().unretired.is_empty());
		assert_eq!(primary.read_texture(&texture, [0, 0, 1, 1]).unwrap(), pixels);
	}

	/// A device and a texture to stand in for its swapchain images; `None`
	/// without a headless Vulkan driver.
	fn presenting() -> Option<(super::Device, super::Texture)> {
		use crate::gpu::{Format, TextureDesc, Uses, backend::Device as _, types::InstanceDesc};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let adapter = super::super::instance::adapters(desc).into_iter().next()?;
		let primary = super::Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"swapchain image",
			Format::Rgba8,
			[1, 1],
			Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		primary.wait();
		Some((primary, texture))
	}

	/// A semaphore with a signal nothing waits on, as an acquire leaves it.
	fn acquired(core: &super::Core) -> vk::Semaphore {
		// SAFETY: the device is live; the queue is used under its lock.
		unsafe {
			let semaphore = core
				.raw
				.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
				.unwrap();
			let signals = [semaphore];
			let info = vk::SubmitInfo::default().signal_semaphores(&signals);
			core
				.raw
				.queue_submit(*core.queue.lock(), &[info], vk::Fence::null())
				.unwrap();
			semaphore
		}
	}

	#[test]
	fn an_unpresented_acquire_outlives_its_swapchain_until_a_wait_runs() {
		use std::sync::Arc;

		use super::Swapchain;
		use crate::gpu::backend::Device as _;

		let Some((primary, texture)) = presenting() else {
			return;
		};
		let core = Arc::clone(primary.core());
		for late in [false, true] {
			let first = acquired(&core);
			let swapchain = Swapchain::windowless(&core);
			let drawable = swapchain.drawable(texture.clone(), first);
			if late {
				// The drawable goes after its surface retired the swapchain.
				core.consume(&swapchain);
				drop(swapchain);
				drop(drawable);
			} else {
				drop(drawable);
				core
					.test_faults
					.lock()
					.submits
					.push_back((false, Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY)));
				core.consume(&swapchain);
				drop(swapchain);
			}
			assert!(core.flights.lock().queue.is_empty());
			assert_eq!(core.flights.lock().orphans, [first], "late: {late}");

			// The next swapchain to go takes it along.
			let swapchain = Swapchain::windowless(&core);
			drop(swapchain.drawable(texture.clone(), acquired(&core)));
			core.test_faults.lock().hold_polls = true;
			core.consume(&swapchain);
			let weak = Arc::downgrade(&swapchain);
			drop(swapchain);
			assert!(core.flights.lock().orphans.is_empty());
			assert_eq!(core.flights.lock().queue[0].keep.len(), 3);
			assert_eq!(weak.strong_count(), 1, "the wait holds the swapchain it is for");
			core.test_faults.lock().hold_polls = false;
			primary.wait();
			assert!(core.flights.lock().queue.is_empty());
			assert_eq!(weak.strong_count(), 0);
		}
	}

	#[test]
	fn shutdown_waits_on_orphaned_acquires_unless_the_device_is_lost() {
		use std::sync::Arc;

		use super::Swapchain;

		for lost in [false, true] {
			let Some((primary, texture)) = presenting() else {
				return;
			};
			let core = Arc::clone(primary.core());
			let semaphore = acquired(&core);
			let swapchain = Swapchain::windowless(&core);
			drop(swapchain.drawable(texture, semaphore));
			if lost {
				core.lose();
			} else {
				core
					.test_faults
					.lock()
					.submits
					.push_back((false, Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)));
			}
			core.consume(&swapchain);
			drop(swapchain);
			assert_eq!(core.flights.lock().orphans, [semaphore]);

			let prior = core.submitted();
			drop(primary);
			assert!(core.flights.lock().queue.is_empty());
			if lost {
				assert_eq!(core.submitted(), prior, "a lost device is never waited on");
				assert_eq!(core.flights.lock().orphans, [semaphore]);
				// SAFETY: the loss is made up; its signal ran and nothing waits.
				unsafe {
					core.raw.device_wait_idle().unwrap();
					core.raw.destroy_semaphore(semaphore, None);
				}
			} else {
				assert_eq!(core.completed(), prior + 1);
				assert!(core.flights.lock().orphans.is_empty());
			}
		}
	}

	#[test]
	fn an_acquire_of_unknown_state_is_never_reused_or_destroyed() {
		use std::sync::Arc;

		use super::Swapchain;

		let Some((primary, texture)) = presenting() else {
			return;
		};
		let core = Arc::clone(primary.core());
		let mut unknown = Vec::new();
		for presented in [false, true] {
			for dispatched in [false, true] {
				for drained in [false, true] {
					let semaphore = acquired(&core);
					let swapchain = Swapchain::windowless(&core);
					let drawable = swapchain.drawable(texture.clone(), semaphore);
					{
						let mut faults = core.test_faults.lock();
						faults
							.submits
							.push_back((dispatched, Err(vk::Result::ERROR_UNKNOWN)));
						if !drained {
							faults
								.queue_idle_results
								.push_back(Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY));
						}
					}
					if presented {
						core
							.submit(Vec::new(), Vec::new(), Vec::new(), Some(drawable))
							.unwrap_err();
					} else {
						drop(drawable);
						core.consume(&swapchain);
					}
					let pins = if drained { 1 } else { 2 };
					assert_eq!(Arc::strong_count(&swapchain), pins, "an unproved batch pins it");
					unknown.push((swapchain, semaphore));
				}
			}
		}
		assert_eq!(core.flights.lock().unretired.len(), 4);

		drop(primary);
		assert!(core.flights.lock().unretired.is_empty());
		assert!(core.flights.lock().orphans.is_empty());
		for (swapchain, semaphore) in unknown {
			assert_eq!(Arc::strong_count(&swapchain), 1);
			assert!(swapchain.free().is_empty());
			// SAFETY: the shutdown drained the queue: no signal or wait is left.
			unsafe { core.raw.destroy_semaphore(semaphore, None) };
		}
	}

	#[test]
	fn non_loss_wait_error_returns_without_spinning_and_shutdown_drains_flight() {
		use std::sync::Arc;

		use super::{super::instance, Device, Keep};
		use crate::gpu::{
			Error, Format, TextureDesc, TextureWrite, Uses, backend::Device as _, types::InstanceDesc,
		};

		let desc = InstanceDesc { validate: true, ..InstanceDesc::default() };
		let Some(adapter) = instance::adapters(desc).into_iter().next() else {
			return;
		};
		let primary = Device::open(&adapter, Default::default()).unwrap();
		let desc = TextureDesc::new(
			"wait error",
			Format::Rgba8,
			[1, 1],
			Uses::SAMPLED | Uses::COPY_SRC | Uses::COPY_DST,
		);
		let texture = primary.texture(&desc).unwrap();
		let write = TextureWrite { at: [0, 0], size: [1, 1], layer: 0, mip: 0, stride: 4 };
		primary
			.write_texture(&texture, &write, &[9, 8, 7, 6])
			.unwrap();
		primary.wait();
		let core = Arc::clone(primary.core());
		core.test_faults.lock().wait_calls.clear();

		{
			let mut faults = core.test_faults.lock();
			faults.hold_polls = true;
			faults
				.waits
				.push_back((false, Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY)));
		}
		let err = primary.read_texture(&texture, [0, 0, 1, 1]).unwrap_err();
		assert!(matches!(err, Error::OutOfMemory(_)));
		assert!(!core.lost());
		assert_eq!(core.test_faults.lock().wait_calls.len(), 1);
		let weak_readback = {
			let flights = core.flights.lock();
			assert_eq!(
				flights.queue.len(),
				1,
				"non-loss wait error must not retire the pending flight"
			);
			let buf = flights.queue[0]
				.keep
				.iter()
				.find_map(|keep| match keep {
					Keep::Buffer(buf) => Some(buf),
					_ => None,
				})
				.unwrap();
			Arc::downgrade(&buf.0)
		};
		assert_eq!(weak_readback.strong_count(), 1);

		// Even if wait_for fails again during shutdown, shutdown falls back to
		// queue idle and retires the pending flight before Core::drop runs.
		let idles_before = {
			let mut faults = core.test_faults.lock();
			faults
				.waits
				.push_back((false, Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY)));
			faults.queue_idles
		};
		drop(texture);
		drop(primary);
		assert_eq!(core.test_faults.lock().queue_idles, idles_before + 1);
		assert_eq!(weak_readback.strong_count(), 0);
		assert!(core.flights.lock().queue.is_empty());
	}

	fn pool(id: u64) -> vk::DescriptorPool {
		vk::DescriptorPool::from_raw(id)
	}

	fn set(id: u64) -> vk::DescriptorSet {
		vk::DescriptorSet::from_raw(id)
	}

	#[test]
	fn descriptor_pools_retry_earlier_pools_before_growing() {
		let mut pools = DescriptorPools::default();
		pools.push_allocated(pool(1));
		pools.push_allocated(pool(2));

		// Pool 2 is full, pool 1 has room: tries 2 then falls back to 1.
		let mut visited = Vec::new();
		let got = pools.try_allocate(|p| {
			visited.push(p);
			if p == pool(2) {
				Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY)
			} else {
				Ok(42_u32)
			}
		});
		assert_eq!(got, Ok(Some((pool(1), 42))));
		assert_eq!(visited, [pool(2), pool(1)]);
		assert_eq!(pools.pools[0].live, 2);
		assert_eq!(pools.pools[1].live, 1);

		// When all pools are fragmented/full, returns Ok(None) so caller creates
		// a new pool.
		let none = pools.try_allocate::<u32>(|_| Err(vk::Result::ERROR_FRAGMENTED_POOL));
		assert_eq!(none, Ok(None));

		// Non-pool errors stop immediately without trying earlier pools.
		let mut visited = Vec::new();
		let err = pools.try_allocate::<u32>(|p| {
			visited.push(p);
			Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY)
		});
		assert_eq!(err, Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY));
		assert_eq!(visited, [pool(2)]);
	}

	#[test]
	fn descriptor_pools_reclaim_drained_non_last_pools_and_keep_one_warm() {
		let mut pools = DescriptorPools::default();
		pools.push_allocated(pool(1));
		pools.push_allocated(pool(2));

		// Draining pool 1 while pool 2 exists destroys pool 1.
		assert!(pools.release(pool(1), set(1)));
		assert_eq!(pools.next(pool(1)), Freeing::Sets(smallvec![set(1)]));
		assert_eq!(pools.next(pool(1)), Freeing::Pool);
		assert_eq!(pools.pools.len(), 1);
		assert_eq!(pools.pools[0].raw, pool(2));
		assert_eq!(pools.pools[0].live, 1);

		// Draining the sole remaining pool keeps it warm instead of destroying
		// it.
		assert!(pools.release(pool(2), set(2)));
		assert_eq!(pools.next(pool(2)), Freeing::Sets(smallvec![set(2)]));
		assert_eq!(pools.next(pool(2)), Freeing::Done);
		assert_eq!(pools.pools.len(), 1);
		assert_eq!(pools.pools[0].live, 0);

		// Allocating from that warm pool brings live back to 1.
		assert_eq!(pools.try_allocate(|_| Ok(7_u32)), Ok(Some((pool(2), 7))));
		assert_eq!(pools.pools[0].live, 1);

		// Unknown pool handle is a no-op.
		assert!(!pools.release(pool(99), set(3)));
	}

	#[test]
	fn a_pool_being_freed_from_takes_no_other_call_until_it_is_done() {
		let mut pools = DescriptorPools::default();
		pools.push_allocated(pool(1));
		assert_eq!(pools.try_allocate(|_| Ok(())), Ok(Some((pool(1), ()))));
		assert!(pools.release(pool(1), set(1)));
		assert_eq!(pools.next(pool(1)), Freeing::Sets(smallvec![set(1)]));

		// Another thread meanwhile: its set is left to the first, and it
		// allocates elsewhere.
		assert!(!pools.release(pool(1), set(2)));
		assert_eq!(pools.try_allocate(|_| Ok(())), Ok(None));
		pools.push_allocated(pool(2));

		assert_eq!(pools.next(pool(1)), Freeing::Sets(smallvec![set(2)]));
		assert_eq!(pools.next(pool(1)), Freeing::Pool);
		assert_eq!(pools.try_allocate(|_| Ok(())), Ok(Some((pool(2), ()))));
	}
}
