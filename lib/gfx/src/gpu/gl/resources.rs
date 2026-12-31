//! The backend's handles: shared parts the device's thread fills in with
//! GL names as it makes the objects, and deletes once the last handle and
//! the last command naming them are gone.

use std::{
	num::NonZeroU32,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicU32, Ordering},
	},
};

use parking_lot::Mutex;
use smallvec::SmallVec;
use stencil_hash::HashMap;

use super::{
	conv::Kind,
	translate::{CLASSES, Class, Stage},
	watch::Watch,
	worker::{Gone, Job, Linked, Msg, Worker},
};
use crate::gpu::{
	backend::Stream,
	cache::Key,
	kept::SourceId,
	shader::Wgsl,
	types::{Blend, DepthState, Entry, Error, Format, Lap, MAX_GROUPS, Step},
};

/// Where the device's thread takes its work.
pub type Tx = flume::Sender<Msg>;

/// A GL object's name, set by the device's thread as it makes the object
/// (in the order of the work it takes, so before anything uses it).
#[derive(Debug, Default)]
pub struct Name(AtomicU32);

impl Name {
	/// The name; `None` before the object is made or when making it failed.
	pub fn get(&self) -> Option<NonZeroU32> {
		NonZeroU32::new(self.0.load(Ordering::Relaxed))
	}

	/// Sets the name.
	pub fn set(&self, name: NonZeroU32) {
		self.0.store(name.get(), Ordering::Relaxed);
	}
}

/// Sends `gone` to the device's thread, if it still runs.
fn delete(tx: &Tx, gone: Gone) {
	let _ = tx.send(Msg::Delete(gone));
}

/// A texture or renderbuffer.
#[derive(Debug)]
pub struct TextureInner {
	/// Its GL name.
	pub name:      Name,
	/// How it is stored.
	pub kind:      Kind,
	/// Its format.
	pub format:    Format,
	/// Width and height.
	pub size:      [u32; 2],
	/// Layers (1 unless an array).
	pub layers:    u32,
	/// Mip levels.
	pub mips:      u32,
	/// Samples per texel.
	pub samples:   u32,
	pub(super) tx: Tx,
}

impl Drop for TextureInner {
	fn drop(&mut self) {
		if let Some(name) = self.name.get() {
			let gone = match self.kind {
				Kind::Renderbuffer => Gone::Renderbuffer(name),
				Kind::Plain | Kind::Array => Gone::Texture(name),
			};
			delete(&self.tx, gone);
		}
	}
}

/// A texture, also its own view.
#[derive(Clone, Debug)]
pub struct GlTexture(pub(super) Arc<TextureInner>);

/// A buffer or a stream's buffer.
#[derive(Debug)]
pub struct BufferInner {
	/// Its GL name.
	pub name:      Name,
	/// Bytes.
	pub size:      u64,
	pub(super) tx: Tx,
}

impl Drop for BufferInner {
	fn drop(&mut self) {
		if let Some(name) = self.name.get() {
			delete(&self.tx, Gone::Buffer(name));
		}
	}
}

/// A buffer whose contents stay until written.
#[derive(Clone, Debug)]
pub struct GlBuffer(pub(super) Arc<BufferInner>);

/// Completed stream writes that can be reused while the worker still owns
/// other writes. Only the CPU allocations are recycled; GL owns its storage.
#[derive(Debug, Default)]
pub(super) struct StreamSpares(Mutex<SmallVec<[Vec<u8>; 4]>>);

impl StreamSpares {
	fn take(&self, len: usize) -> Vec<u8> {
		let spare = self.0.lock().pop();
		if let Some(mut bytes) = spare {
			bytes.resize(len, 0);
			bytes
		} else {
			vec![0; len]
		}
	}

	/// Returns a write's CPU allocation after the driver has consumed it.
	pub(super) fn recycle(&self, bytes: Vec<u8>) {
		const SPARE_BYTES: usize = 8 << 20;
		let mut spares = self.0.lock();
		if spares.is_empty()
			|| (spares.len() < spares.inline_size()
				&& bytes.capacity() <= SPARE_BYTES
				&& spares.iter().map(Vec::capacity).sum::<usize>() <= SPARE_BYTES - bytes.capacity())
		{
			spares.push(bytes);
		}
	}
}

/// A buffer rewritten whole before the frames that read it.
///
/// A write fills memory of the stream's own (kept between writes) that the
/// device's thread hands to the driver, which copies it into the buffer's
/// storage, orphaning what submitted work still reads: one copy, no wait.
#[derive(Debug)]
pub struct GlStream {
	pub(super) buffer: Arc<BufferInner>,
	/// CPU allocations returned by the device thread for future writes.
	pub(super) spares: Arc<StreamSpares>,
}

impl Stream for GlStream {
	fn write(&mut self, len: u64, fill: impl FnOnce(&mut [u8])) -> Result<(), Error> {
		let len = len.min(self.buffer.size) as usize;
		let mut bytes = self.spares.take(len);
		fill(&mut bytes);
		self
			.buffer
			.tx
			.send(Msg::WriteStream {
				buffer: Arc::clone(&self.buffer),
				bytes,
				spares: Arc::clone(&self.spares),
			})
			.map_err(|_| Error::Gpu(stencil_i18n::tr!("error.the_opengl_device_is_gone").into_owned()))
	}
}

/// A sampler.
#[derive(Debug)]
pub struct SamplerInner {
	/// Its GL name.
	pub name:      Name,
	pub(super) tx: Tx,
}

impl Drop for SamplerInner {
	fn drop(&mut self) {
		if let Some(name) = self.name.get() {
			delete(&self.tx, Gone::Sampler(name));
		}
	}
}

/// A sampler.
#[derive(Clone, Debug)]
pub struct GlSampler(pub(super) Arc<SamplerInner>);

/// A parsed and validated WGSL module together with its source identity and
/// in-memory translated stage cache.
#[derive(Debug)]
pub struct ShaderInner {
	/// Parsed and validated WGSL module.
	pub wgsl:   Wgsl,
	/// Stable 128-bit identity of the WGSL source text.
	pub source: SourceId,
	/// Stages already translated (or loaded from disk) for this shader.
	pub stages: Mutex<HashMap<Key, Arc<Stage>>>,
}

/// A WGSL module, translated as pipelines use it.
#[derive(Clone, Debug)]
pub struct GlShader(pub(super) Arc<ShaderInner>);

/// One group of a layout.
#[derive(Debug)]
pub struct GroupSlots {
	/// Its entries.
	pub entries: Vec<Entry>,
	/// The first binding point of each class its entries take.
	pub base:    [u8; CLASSES],
}

/// A binding layout: GL binding points for every entry.
#[derive(Debug)]
pub struct LayoutInner {
	/// The groups.
	pub groups:   Vec<GroupSlots>,
	/// Every entry's point, for the GLSL writer.
	pub bindings: naga::back::glsl::BindingMap,
}

/// A binding layout.
#[derive(Clone, Debug)]
pub struct GlLayout(pub(super) Arc<LayoutInner>);

/// One vertex buffer slot of a pipeline.
#[derive(Clone, Copy, Debug)]
pub struct Slot {
	/// Bytes from one element to the next.
	pub stride: u32,
	/// When it advances.
	pub step:   Step,
}

/// Native drivers link ahead of time. On llvmpipe the device thread links
/// only the programs the window actually draws with.
#[derive(Debug)]
pub(super) enum Program {
	Ready(Linked),
	OnBind { job: Mutex<Option<Box<Job>>>, result: OnceLock<Result<Linked, Error>> },
}

impl Program {
	/// The job is consumed once, by the device thread. Do not keep sources
	/// alive after linking, or retry a broken program on every draw.
	pub(super) fn resolve(&self, worker: &mut Worker) -> Result<&Linked, &Error> {
		match self {
			Self::Ready(linked) => Ok(linked),
			Self::OnBind { job, result } => result
				.get_or_init(|| {
					let job = job.lock().take().expect("first bind");
					worker.link(&job)
				})
				.as_ref(),
		}
	}
}

/// A program and the state its draws run under.
#[derive(Debug)]
pub struct PipelineInner {
	/// The native program or the work to link it.
	pub(super) program: Program,
	/// The value the program's first-instance uniform holds.
	pub first_value:    AtomicU32,
	/// The primitive mode.
	pub topology:       u32,
	/// The faces culled.
	pub cull:           Option<u32>,
	/// Blending.
	pub blend:          Option<Blend>,
	/// The depth test.
	pub depth:          Option<DepthState>,
	/// Alpha to coverage.
	pub coverage:       bool,
	/// Each group's first binding point per class.
	pub bases:          [[u8; CLASSES]; MAX_GROUPS],
	/// Each texture unit the program reads and the sampler point it is
	/// sampled through.
	pub pairs:          Vec<(u8, Option<u8>)>,
	/// Its vertex buffer slots.
	pub slots:          Vec<Slot>,
	pub(super) tx:      Tx,
}

impl Drop for PipelineInner {
	fn drop(&mut self) {
		let linked = match &self.program {
			Program::Ready(linked) => linked,
			Program::OnBind { result, .. } => match result.get() {
				Some(Ok(linked)) => linked,
				_ => return,
			},
		};
		delete(&self.tx, Gone::Program(linked.program, linked.vao));
	}
}

/// A render pipeline.
#[derive(Clone, Debug)]
pub struct GlPipeline(pub(super) Arc<PipelineInner>);

/// One resource of a group.
#[derive(Debug)]
pub enum Bound {
	/// A uniform block's range.
	Uniform {
		/// The buffer.
		buffer:  Arc<BufferInner>,
		/// Byte offset.
		offset:  u64,
		/// Bytes.
		size:    u64,
		/// Each bind adds an offset of its own.
		dynamic: bool,
	},
	/// A storage block's range.
	Storage {
		/// The buffer.
		buffer: Arc<BufferInner>,
		/// Byte offset.
		offset: u64,
		/// Bytes.
		size:   u64,
	},
	/// A texture.
	Texture(Arc<TextureInner>),
	/// A sampler.
	Sampler(Arc<SamplerInner>),
}

/// The resources of one group, each with its class and its index among
/// the group's entries of that class.
#[derive(Debug)]
pub struct BindingsInner {
	/// The resources, in the entries' order.
	pub entries: Vec<(Class, u8, Bound)>,
}

/// The resources of one group of a layout.
#[derive(Clone, Debug)]
pub struct GlBindings(pub(super) Arc<BindingsInner>);

/// GPU timestamps of pass boundaries.
#[derive(Clone, Debug)]
pub struct GlStopwatch(pub(super) Arc<Watch>);

impl crate::gpu::backend::Stopwatch for GlStopwatch {
	fn lap(&self, lap: u32) -> Lap {
		self.0.lap(lap)
	}
}
