//! Backdrop sensing ([`Layer::sense`](crate::Layer::sense)): statistics of
//! what lies under a layer, computed on the GPU from the backdrop its
//! `backdrop-filter` reads, and read back a few bytes at a time off the
//! frame's thread.
//!
//! # Pipeline
//!
//! - **Planning.** A sensing layer reads its backdrop like a backdrop filter
//!   does: the same region (its backdrop shape's bounds, else its bounds), the
//!   same source (the parent's pixels so far, composed through see-through
//!   layers up to the backdrop root) and the same result key. Its request rides
//!   on that backdrop job, so it is sensed again only when the job is
//!   recomputed: something under the region, the region itself or the request
//!   changed. A layer with no backdrop filter plans a job with no filter chain
//!   and no composite, for the request alone.
//!
//!   A backdrop filter reads only up to its backdrop root: the nearest
//!   isolating layer (opacity, filters, mask, blend) or the fragment canvas
//!   it is drawn in, whose content composites over what lies behind it only
//!   later. Where that content is transparent (glyphs of a terminal whose
//!   panel is painted outside the root), a sense takes the frame's
//!   background to lie behind it, opaque (`Shared::sense_under`: the scene's
//!   [`Scene::ground`](crate::Scene::ground) composited over the clear color of
//!   the frame or side render and unpremultiplied when the composite itself is
//!   translucent, so a light glass window does not read as black): the glyphs
//!   alone would read as their own color. What an ancestor paints behind the
//!   root in another color than the background is not seen.
//! - **Encoding.** Where the job's batch runs, one draw of the filter shader
//!   per request (`fmode::SENSE`) reduces the source region, point-sampled at
//!   the centers of a grid of at most 32 × 32 cells, to two texels of the
//!   canvas's sense row (`Tex::Sense`, one target per plan that senses).
//! - **Reading back.** A window frame keeps its rows until presentation, even
//!   if it submitted its drawing passes ahead. Replacing it cancels its rows; a
//!   paced producer can request the final backdrop again. After presentation
//!   (or an offscreen render) the reader thread reads the row
//!   ([`gpu::Device::read_texture`], which waits for that work) and delivers
//!   each request's [`BackdropStats`] to its [`SenseSink`], a frame or two
//!   after the frame that sensed.
//!
//! Every request planned is delivered exactly once, with `None` when it was
//! dropped unencoded or the read failed, so [`SenseSink::pending`] always
//! returns to zero: a headless driver awaits it before it shoots.
//!
//! # Backends
//!
//! The reduction is a WGSL filter draw and runs wherever the renderer does.
//! Reading back needs [`gpu::Device::read_texture`], which blocks, so it
//! exists off the web: Metal, Direct3D 11, Vulkan and OpenGL. In the browser
//! (WebGPU), whose reads resolve on the page's thread, layers are not sensed
//! and their sinks never hear back. Direct3D 11 records its copy under the
//! immediate-context lock and waits on a fence outside it, so the reader
//! thread never stalls the window's frame uploads; on OpenGL the GL thread
//! still waits for the frame that sensed.

#[cfg(native)]
use std::sync::LazyLock;
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::renderer::Target;
#[cfg(native)]
use crate::{device_use::DeviceUse, gpu};

/// Statistics of a backdrop: what lies under a sensing layer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackdropStats {
	/// Mean color, opaque sRGB: the average of the sampled colors, each
	/// over the frame's background (in the sRGB encoding the renderer blends
	/// in, so a wide blur of the backdrop shows about this color).
	pub color:     [u8; 3],
	/// Mean relative luminance (linear light, Rec. 709 weights), 0 to 1.
	pub luminance: f32,
	/// Standard deviation of relative luminance across the region, 0 to
	/// 0.5: near 0 over a flat backdrop, high over text or detail.
	pub spread:    f32,
}

impl BackdropStats {
	/// Decodes a request's two texels (RGBA8, as `fmode::SENSE` writes them):
	/// the mean color with alpha 255, then spread and luminance. `None` when
	/// the read failed (zeros).
	#[cfg(any(native, test))]
	pub(crate) fn decode(texels: [u8; 8]) -> Option<Self> {
		let [r, g, b, alpha, spread, luminance, ..] = texels;
		(alpha > 0).then(|| Self {
			color:     [r, g, b],
			luminance: f32::from(luminance) / 255.0,
			spread:    f32::from(spread) / 255.0,
		})
	}
}

/// One delivery: what the backdrop of the layer its producer named `id`
/// shows (`None`: nothing could be read).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sensed {
	/// [`Sense::id`] of the request.
	pub id:    u64,
	/// The statistics.
	pub stats: Option<BackdropStats>,
}

/// Where a producer hears what its sensing layers' backdrops show.
///
/// A delivery callback, run on the reader thread (or wherever an
/// undelivered request is dropped), and the count of requests still to
/// deliver.
#[derive(Clone)]
pub struct SenseSink(Arc<Sink>);

struct Sink {
	deliver:  Box<dyn Fn(Sensed) + Send + Sync>,
	pending:  AtomicUsize,
	deferred: AtomicBool,
	retry:    Option<Box<dyn Fn(u64) + Send + Sync>>,
}

impl SenseSink {
	/// A sink calling `deliver` once per request planned for it.
	pub fn new(deliver: impl Fn(Sensed) + Send + Sync + 'static) -> Self {
		Self(Arc::new(Sink {
			deliver:  Box::new(deliver),
			pending:  AtomicUsize::new(0),
			deferred: AtomicBool::new(false),
			retry:    None,
		}))
	}

	/// A sink whose owner can defer live samples. `retry` is told which layer
	/// to request again when sampling resumes or an unshown frame is replaced.
	pub fn paced(
		deliver: impl Fn(Sensed) + Send + Sync + 'static,
		retry: impl Fn(u64) + Send + Sync + 'static,
	) -> Self {
		Self(Arc::new(Sink {
			deliver:  Box::new(deliver),
			pending:  AtomicUsize::new(0),
			deferred: AtomicBool::new(false),
			retry:    Some(Box::new(retry)),
		}))
	}

	/// Defers changed backdrop reads in window frames of a [`Self::paced`]
	/// sink. Offscreen reads are never deferred.
	pub fn defer(&self, defer: bool) {
		self.0.deferred.store(defer, Ordering::Relaxed);
	}

	pub(crate) fn samples(&self, id: u64) -> bool {
		if self.0.deferred.load(Ordering::Relaxed)
			&& let Some(retry) = &self.0.retry
		{
			retry(id);
			false
		} else {
			true
		}
	}

	/// Requests planned and not delivered yet. A delivery runs before its
	/// request stops counting, so once this reads 0 every delivery ran.
	pub fn pending(&self) -> usize {
		self.0.pending.load(Ordering::Acquire)
	}
}

impl std::fmt::Debug for SenseSink {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SenseSink")
			.field("pending", &self.pending())
			.finish_non_exhaustive()
	}
}

/// A layer's request to have its backdrop sensed ([`Layer::sense`]): the
/// producer's name for it and where the statistics go.
///
/// [`Layer::sense`]: crate::Layer::sense
#[derive(Clone, Debug)]
pub struct Sense {
	/// The producer's name for the request, handed back in [`Sensed::id`].
	pub id:       u64,
	/// Changed by a producer reissuing a deferred request, even if the
	/// backdrop itself has held still in the meantime.
	pub revision: u64,
	/// Where the statistics go.
	pub sink:     SenseSink,
}

impl PartialEq for Sense {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
			&& self.revision == other.revision
			&& Arc::ptr_eq(&self.sink.0, &other.sink.0)
	}
}

/// One planned request: counts as pending from its planning, delivers when
/// dropped (its statistics once read, `None` otherwise).
#[derive(Debug)]
pub struct Ticket {
	id:    u64,
	sink:  SenseSink,
	stats: Option<BackdropStats>,
}

impl Ticket {
	pub(crate) fn new(sense: &Sense) -> Self {
		sense.sink.0.pending.fetch_add(1, Ordering::AcqRel);
		Self { id: sense.id, sink: sense.sink.clone(), stats: None }
	}
}

impl Drop for Ticket {
	fn drop(&mut self) {
		(self.sink.0.deliver)(Sensed { id: self.id, stats: self.stats });
		self.sink.0.pending.fetch_sub(1, Ordering::AcqRel);
	}
}

/// A sense row shared by its canvas and the batch that reads it.
#[cfg(native)]
pub type SenseTarget = Arc<Target>;
/// A sense row shared by its canvas and its batch (no readback on the web).
#[cfg(wasm)]
pub type SenseTarget = std::rc::Rc<Target>;

/// A plan's sense row once encoded: the target its requests' draws wrote,
/// two texels per ticket in order.
#[derive(Debug)]
#[cfg_attr(
	wasm,
	expect(
		dead_code,
		reason = "the browser reads no row back: a batch dropped delivers its tickets"
	)
)]
pub struct SenseBatch {
	pub(crate) target:  SenseTarget,
	pub(crate) tickets: Vec<Ticket>,
}

/// A window frame was replaced or refused a drawable. Never read its rows;
/// allow a paced producer to sample the final backdrop instead. Dropping
/// the tickets still delivers each exactly once.
pub fn discard(batches: &mut Vec<SenseBatch>) {
	for batch in batches.drain(..) {
		for ticket in &batch.tickets {
			if let Some(retry) = &ticket.sink.0.retry {
				retry(ticket.id);
			}
		}
	}
}

/// Rows for the reader thread to read. Its fields drop in order: the use
/// ends once the device is let go, which can destroy it.
#[cfg(native)]
struct Job {
	batches:     Vec<SenseBatch>,
	device:      gpu::Device,
	_device_use: DeviceUse,
}

/// The reader thread's queue, started by the first readback; `None` if the
/// thread could not start.
#[cfg(native)]
static READER: LazyLock<Option<flume::Sender<Job>>> = LazyLock::new(|| {
	let (tx, rx) = flume::unbounded::<Job>();
	stencil_thread::Builder::new("gfx-sense", stencil_thread::Qos::User)
		.spawn(move || {
			for job in &rx {
				for batch in job.batches {
					read(&job.device, batch);
				}
			}
		})
		.inspect_err(|err| tracing::warn!(%err, "cannot start the backdrop sense reader"))
		.ok()
		.map(|_| tx)
});

/// Reads `batches` back once the work submitted so far has run, on the
/// reader thread, and delivers their tickets. Called right after the
/// submission holding their draws.
#[cfg(native)]
pub fn read_back(device: &gpu::Device, batches: Vec<SenseBatch>) {
	// Without the thread the tickets drop here, delivering nothing.
	if let Some(tx) = &*READER {
		let _ = tx.send(Job { batches, device: device.clone(), _device_use: DeviceUse::begin() });
	}
}

/// Reads one batch's row and delivers its tickets.
#[cfg(native)]
fn read(device: &gpu::Device, batch: SenseBatch) {
	let SenseBatch { target, mut tickets } = batch;
	let n = u32::try_from(tickets.len() * 2).unwrap_or(u32::MAX);
	let _span = tracing::trace_span!("sense_readback", requests = tickets.len()).entered();
	let texels = device.read_texture(&target.texture, [0, 0, n, 1]);
	for (ticket, texels) in tickets.iter_mut().zip(texels.as_chunks::<8>().0) {
		ticket.stats = BackdropStats::decode(*texels);
	}
}

#[cfg(test)]
mod tests {
	use parking_lot::Mutex;

	use super::*;

	#[test]
	fn decodes_color_luminance_and_spread() {
		let stats = BackdropStats::decode([200, 100, 50, 255, 31, 102, 0, 255]).unwrap();
		assert_eq!(stats.color, [200, 100, 50]);
		assert!((stats.spread - 31.0 / 255.0).abs() < 1e-6);
		assert!((stats.luminance - 0.4).abs() < 1e-6);
		assert_eq!(BackdropStats::decode([0; 8]), None, "a failed read tells nothing");
	}

	#[test]
	fn every_ticket_delivers_once_before_it_stops_counting() {
		let got = Arc::new(Mutex::new(Vec::new()));
		let sink = {
			let got = Arc::clone(&got);
			SenseSink::new(move |s| got.lock().push(s.id))
		};
		let sense = Sense { id: 7, revision: 0, sink: sink.clone() };
		let a = Ticket::new(&sense);
		let b = Ticket::new(&Sense { id: 8, ..sense });
		assert_eq!(sink.pending(), 2);
		drop(a);
		assert_eq!(sink.pending(), 1);
		drop(b);
		assert_eq!(sink.pending(), 0);
		assert_eq!(*got.lock(), [7, 8]);
	}
}
