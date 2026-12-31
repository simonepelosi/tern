//! The Vulkan backend (Linux, Android, and Windows where Direct3D 11 lists no
//! adapter or `STENCIL_GPU_API` names it), on the system's loader through
//! `ash`, shaped for tile-based GPUs first.
//!
//! - **Recording is the encoding.** A [`Commands`] owns a command pool and its
//!   command buffer and records into it on whichever thread holds it.
//!   [`Device::submit`](crate::gpu::backend::Device::submit) is one
//!   `vkQueueSubmit` for the uploads and every recorder of a frame, waiting on
//!   the drawable's acquire semaphore, and one `vkQueuePresentKHR`. A fence per
//!   submission tells when what it named may be freed and its command pools
//!   reused.
//! - **Private renders have a separate submission lane.** Each lane owns its
//!   uploads, fences and stream serials, and every lane submits to the device's
//!   one queue under its lock. A worker's submission first flushes the
//!   foreground's pending uploads; barriers order the rest. Only the worker
//!   waits on its fence.
//! - **Every image rests in one layout** chosen by its uses (sampled ones in
//!   `SHADER_READ_ONLY_OPTIMAL`, attachments only rendered into in their
//!   attachment layout, drawables in `PRESENT_SRC_KHR`). Passes take it from
//!   there and put it back through their attachments' initial and final
//!   layouts, copies and uploads through barriers around them, so recorders
//!   recorded on several threads at once never need to know what the others
//!   did.
//! - **Passes say what a tiler needs** ([`pass`]): `Load::Clear` clears (from
//!   `UNDEFINED`), never loads; `Store::Discard` does not store; depth is
//!   cleared and never stored; a resolve is the pass's resolve attachment;
//!   [`PassDesc::area`](crate::gpu::PassDesc) is the render area, so a partial
//!   redraw loads and stores only the tiles under it; `Uses::TRANSIENT`
//!   attachments are transient images on lazily allocated memory where the
//!   device has it. Passes run as dynamic rendering where the device has it
//!   (`STENCIL_VULKAN_RENDER_PASSES=1` turns it off), else through render
//!   passes and framebuffers cached by their attachments.
//! - **Streams are rings of regions in host-visible memory the GPU reads in
//!   place** ([`stream`]): a write fills the first region no submitted work
//!   reads, so it never waits for the GPU or disturbs it, and copies once.
//!   Bindings follow a stream's current region through dynamic offsets where
//!   the device's dynamic descriptor limits allow, else through a descriptor
//!   set per region.
//! - **Bindings are descriptor sets of interned set layouts**, so bindings made
//!   for one layout's group bind to every equal group of any layout.
//! - **Device loss** anywhere marks the device lost and raises a fault; every
//!   call still returns. Swapchain semaphores of an image never presented are
//!   leaked rather than waited on once the device is lost; before that, one no
//!   submission could wait on yet outlives its swapchain until one does.
//! - **The pipeline cache outlives the launch** ([`cache`]): the driver starts
//!   from what the last launch compiled, kept in the app's shader cache.

mod cache;
mod commands;
mod conv;
mod device;
mod instance;
mod memory;
mod pass;
mod resources;
mod stopwatch;
mod stream;
mod surface;
mod translation;

pub use self::{
	commands::Commands,
	device::Device,
	instance::Adapter,
	resources::{Bindings, Buffer, Layout, Pipeline, Sampler, Shader, Texture},
	stopwatch::Stopwatch,
	stream::Stream,
	surface::{Drawable, Surface},
};
use super::{
	backend::{Backend, Wait},
	types::{Handles, InstanceDesc},
};

/// The Vulkan backend.
#[derive(Clone, Copy, Debug)]
pub struct Vulkan;

impl Handles for Vulkan {
	type Buffer = Buffer;
	type Layout = Layout;
	type Sampler = Sampler;
	type Shader = Shader;
	type Stopwatch = Stopwatch;
	type Stream = Stream;
	type Texture = Texture;
}

impl Backend for Vulkan {
	type Adapter = Adapter;
	type Bindings = Bindings;
	type Commands = Commands;
	type Device = Device;
	type Drawable = Drawable;
	type Pipeline = Pipeline;
	type Surface = Surface;

	/// Every physical device of Vulkan 1.1 or later with what the renderer
	/// binds, lavapipe included; none when no loader or driver is
	/// installed.
	fn adapters(desc: InstanceDesc) -> Wait<'static, Vec<Adapter>> {
		Box::pin(async move { instance::adapters(desc) })
	}
}
