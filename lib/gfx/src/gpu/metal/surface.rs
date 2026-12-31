//! Presenting a window's frames ([`Surface`], [`Drawable`]): on macOS through
//! the pool of surfaces shown on a sublayer of its `CAMetalLayer`
//! ([`super::pool`]), on iOS through the layer's own drawables.

#[cfg(target_os = "macos")]
use std::time::Duration;
use std::{
	ffi::c_void,
	fmt,
	ptr::NonNull,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use objc2::{ClassType, Message, rc::autoreleasepool, runtime::ProtocolObject};
#[cfg(target_os = "ios")]
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_foundation::NSObjectProtocol;
use objc2_metal::MTLCommandBuffer;
#[cfg(target_os = "ios")]
use objc2_metal::{MTLDrawable, MTLPixelFormat};
#[cfg(target_os = "ios")]
use objc2_quartz_core::CAMetalDrawable;
use objc2_quartz_core::CAMetalLayer;
use parking_lot::{Condvar, Mutex};

use super::{Metal, Obj, device::Shared, done::Done, resources::Texture};
#[cfg(target_os = "macos")]
use crate::presentation::DisplayMonitor;
use crate::{
	PresentationMode,
	gpu::{
		backend,
		types::{Acquired, Error, Format, Pacing, SurfaceCaps, SurfaceConfig},
	},
};

/// A window's `CAMetalLayer` presenting its frames.
pub struct Surface {
	shared: Arc<Shared>,
	layer:  Arc<Layer>,
	mode:   PresentationMode,
	#[cfg(target_os = "macos")]
	tiled:  bool,
}

/// Shared by the surface, its drawables and their pending presents.
struct Layer {
	raw:       Obj<CAMetalLayer>,
	/// The surfaces frames show through; the layer itself never presents.
	#[cfg(target_os = "macos")]
	pool:      Arc<super::pool::Pool>,
	/// A frame was presented. Until then the window counts as shown, so its
	/// first frame presents whether or not the window shows yet.
	presented: AtomicBool,
	/// Command buffers whose scheduled handler presents. Their completion
	/// handlers release these counts even on a GPU error.
	pending:   Mutex<usize>,
	idle:      Condvar,
}

impl Layer {
	fn wait_for_presents(&self) {
		let mut pending = self.pending.lock();
		while *pending != 0 {
			self.idle.wait(&mut pending);
		}
	}
}

/// Held in the command buffer's existing completion handler, by which time
/// its scheduled handler has finished presenting on Metal's thread.
pub(super) struct PendingPresent(Arc<Layer>);

impl Drop for PendingPresent {
	fn drop(&mut self) {
		let mut pending = self.0.pending.lock();
		*pending -= 1;
		if *pending == 0 {
			self.0.idle.notify_all();
		}
	}
}

impl crate::gpu::Surface<Metal> {
	/// The mode inherited by each acquired drawable.
	pub(crate) const fn presentation_mode(&self) -> PresentationMode {
		self.raw.mode
	}

	/// Hand the layer to its next owner only once both asynchronous stages
	/// (courier submission and Metal scheduling) have finished presenting.
	pub(crate) fn set_presentation_mode(
		&mut self,
		next: PresentationMode,
		settle_courier: impl FnOnce(),
	) {
		let layer = &self.raw.layer;
		let previous = self.raw.mode;
		self.raw.mode = previous.transition(
			next,
			|| {
				settle_courier();
				layer.wait_for_presents();
			},
			|mode| {
				tracing::debug!(?previous, ?mode, "Metal presentation mode changed");
				layer
					.raw
					.setPresentsWithTransaction(mode == PresentationMode::SyncTransaction);
			},
		);
	}

	/// The courier has submitted its frame. Wait for the presents already
	/// handed to Metal before enabling Core Animation transactions.
	pub(crate) fn wait_for_presents(&self) {
		self.raw.layer.wait_for_presents();
	}

	#[cfg(target_os = "macos")]
	pub(crate) const fn tiled(&self) -> bool {
		self.raw.tiled
	}

	#[cfg(target_os = "macos")]
	pub(crate) const fn set_tiled(&mut self, tiled: bool) {
		self.raw.tiled = tiled;
	}

	#[cfg(target_os = "macos")]
	pub(crate) fn reset_backing(&self) {
		self.raw.layer.pool.reset_backing();
	}

	/// Lets go of the buffers not on screen
	/// ([`super::pool::Pool::release_spares`]).
	#[cfg(target_os = "macos")]
	pub(crate) fn release_spares(&self) {
		self.raw.layer.pool.release_spares();
	}

	/// The window's presentation measurements.
	#[cfg(target_os = "macos")]
	pub(crate) fn display_monitor(&self) -> DisplayMonitor {
		self.raw.layer.pool.monitor()
	}

	/// Accounts for the frames the window server showed since the last call
	/// ([`super::pool::Pool::observe`]).
	#[cfg(target_os = "macos")]
	pub(crate) fn observe_presentation(&self, vsync: f64) {
		self.raw.layer.pool.observe(vsync);
	}
}

impl fmt::Debug for Surface {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Surface")
			.field("layer", &self.layer.raw)
			.finish_non_exhaustive()
	}
}

impl Surface {
	/// A surface presenting to the `CAMetalLayer` at `layer`.
	///
	/// # Safety
	/// `layer` is a live `CAMetalLayer` that outlives the surface.
	pub(super) unsafe fn new(shared: &Arc<Shared>, layer: NonNull<c_void>) -> Result<Self, Error> {
		// SAFETY: the caller's contract: a live layer.
		let layer = unsafe { layer.cast::<CAMetalLayer>().as_ref() };
		if !layer.isKindOfClass(CAMetalLayer::class()) {
			return Err(Error::CreateSurface(
				stencil_i18n::tr!("error.the_layer_is_not_a_cametallayer").into_owned(),
			));
		}
		Ok(Self {
			shared: Arc::clone(shared),
			mode: PresentationMode::for_resize(layer.presentsWithTransaction()),
			#[cfg(target_os = "macos")]
			tiled: false,
			layer: Arc::new(Layer {
				raw: Obj(layer.retain()),
				#[cfg(target_os = "macos")]
				pool: super::pool::Pool::new(layer),
				presented: AtomicBool::new(false),
				pending: Mutex::new(0),
				idle: Condvar::new(),
			}),
		})
	}

	/// Whether the window showing the layer is occluded (macOS): frames
	/// presented to an occluded window never show. Only once the layer
	/// presented, so the window's first frame goes out regardless.
	#[cfg(target_os = "macos")]
	fn occluded(&self) -> bool {
		if !self.layer.presented.load(Ordering::Relaxed) {
			return false;
		}
		/// `NSWindowOcclusionStateVisible`.
		const VISIBLE: usize = 1 << 1;
		autoreleasepool(|_| {
			// The first layer up with a delegate is the view backing it.
			use objc2::rc::Retained;
			let mut layer = Some(Retained::into_super(Retained::clone(&self.layer.raw.0)));
			while let Some(current) = layer {
				if let Some(delegate) = current.delegate() {
					// Another kind of delegate (not a view) leaves the window
					// unknown: never occluded.
					if !delegate.respondsToSelector(objc2::sel!(window)) {
						return false;
					}
					// SAFETY: a layer's delegate that answers `window` is its
					// `NSView`, whose `window` is an `NSWindow` or nil.
					let window: Option<Retained<objc2::runtime::NSObject>> =
						unsafe { objc2::msg_send![&*delegate, window] };
					return window.is_some_and(|window| {
						// SAFETY: `occlusionState` is an `NSUInteger` of
						// `NSWindow`.
						let state: usize = unsafe { objc2::msg_send![&*window, occlusionState] };
						state & VISIBLE == 0
					});
				}
				layer = current.superlayer();
			}
			false
		})
	}

	#[cfg(not(target_os = "macos"))]
	const fn occluded(&self) -> bool {
		false
	}
}

impl backend::Surface<Metal> for Surface {
	fn caps(&self) -> SurfaceCaps {
		SurfaceCaps {
			// A CAMetalLayer takes BGRA, not RGBA, among 8-bit formats; the
			// pool's surfaces are BGRA like it.
			formats:     vec![Format::Bgra8],
			// The window server shows the newest contents at each refresh
			// (macOS); iOS drawables always wait for one.
			pacings:     vec![Pacing::Fifo],
			translucent: true,
		}
	}

	fn configure(&mut self, config: &SurfaceConfig) -> Result<(), Error> {
		// Old frames present with the old configuration.
		self.layer.wait_for_presents();
		let layer = &self.layer.raw;
		debug_assert_eq!(config.format, Format::Bgra8, "Apple presents BGRA");
		layer.setOpaque(config.opaque);
		// Tag the parent as well as macOS's IOSurfaces. AppKit can replace
		// the backing color space independently of a pixel-size change.
		// SAFETY: immutable CoreGraphics color-space name constant.
		let srgb = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
			.ok_or_else(|| Error::CreateSurface("sRGB color space unavailable".into()))?;
		layer.setColorspace(Some(&srgb));
		#[cfg(target_os = "macos")]
		self.layer.pool.configure(config, layer);
		#[cfg(target_os = "ios")]
		{
			let [width, height] = config.size;
			layer.setDevice(Some(&self.shared.raw));
			layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
			// Drawables are only rendered into: the fastest kind.
			layer.setFramebufferOnly(true);
			layer.setMaximumDrawableCount((config.latency + 1).clamp(2, 3) as usize);
			layer.setDrawableSize(CGSize::new(f64::from(width), f64::from(height)));
			// A drawable within a second, or none: never a frozen thread.
			layer.setAllowsNextDrawableTimeout(true);
		}
		Ok(())
	}

	#[cfg(target_os = "macos")]
	fn buffer_free(&self) -> bool {
		self.layer.pool.available()
	}

	fn acquire(&mut self) -> Acquired<Drawable> {
		if self.occluded() {
			return Acquired::Occluded;
		}
		#[cfg(target_os = "macos")]
		return match self.layer.pool.lease(&self.shared) {
			Ok(Some(mut lease)) => {
				lease.tiled = self.tiled;
				Acquired::Ready(Drawable {
					texture: lease.texture(),
					raw:     lease,
					layer:   Arc::clone(&self.layer),
					mode:    self.mode,
				})
			},
			Ok(None) => Acquired::Timeout,
			Err(error) => {
				self.shared.faults.raise(error);
				Acquired::Lost
			},
		};
		#[cfg(target_os = "ios")]
		autoreleasepool(|_| {
			let Some(drawable) = self.layer.raw.nextDrawable() else {
				return Acquired::Timeout;
			};
			let texture = Texture::from_raw(Obj(drawable.texture()), Format::Bgra8);
			Acquired::Ready(Drawable {
				raw: Obj(ProtocolObject::from_retained(drawable)),
				texture,
				layer: Arc::clone(&self.layer),
				mode: self.mode,
			})
		})
	}
}

impl Drop for Surface {
	fn drop(&mut self) {
		// The owner can reuse the layer and enable transactions on it as
		// soon as the surface is gone.
		self.layer.wait_for_presents();
		#[cfg(target_os = "macos")]
		self.layer.pool.remove();
	}
}

/// One frame's target: rendered into, then presented by a submission.
pub struct Drawable {
	/// The pool surface it renders into.
	#[cfg(target_os = "macos")]
	raw:     super::pool::Lease,
	/// The layer's drawable.
	#[cfg(target_os = "ios")]
	raw:     Obj<ProtocolObject<dyn MTLDrawable>>,
	texture: Texture,
	layer:   Arc<Layer>,
	mode:    PresentationMode,
}

/// Longest the thread committing a window's Core Animation transaction waits
/// for Metal to schedule the frame shown inside it (live resize, a display
/// change): Metal schedules within a millisecond unless the GPU is backed up
/// or hung, when the frame shows from its scheduled handler instead.
#[cfg(target_os = "macos")]
const NEST_WAIT: Duration = Duration::from_millis(250);

/// A frame to show inside the window's Core Animation transaction, on the
/// thread committing it, once its command buffer is scheduled.
#[cfg(target_os = "macos")]
pub(super) struct Scheduled(super::pool::Nest);

/// A frame to show inside the window's Core Animation transaction, on the
/// thread committing it, once its command buffer is scheduled.
#[cfg(target_os = "ios")]
pub(super) struct Scheduled(Obj<ProtocolObject<dyn MTLDrawable>>);

impl Scheduled {
	/// On macOS waits at most [`NEST_WAIT`] for the command buffer to be
	/// scheduled; on iOS the caller waited for it.
	pub(super) fn present(self) {
		#[cfg(target_os = "macos")]
		if !self.0.publish(NEST_WAIT) {
			tracing::debug!(
				wait_ms = NEST_WAIT.as_millis(),
				"Metal had not scheduled the frame: it shows outside the window's transaction"
			);
		}
		#[cfg(target_os = "ios")]
		self.0.present();
	}
}

impl fmt::Debug for Drawable {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Drawable")
			.field("texture", &self.texture)
			.finish_non_exhaustive()
	}
}

impl Drawable {
	/// Queues a normal present before commit (from the command buffer's
	/// scheduled handler), or returns the frame for the calling thread to
	/// present inside its Core Animation transaction.
	pub(super) fn prepare_present(
		self,
		buffer: &ProtocolObject<dyn MTLCommandBuffer>,
		done: &mut Done,
	) -> Option<Scheduled> {
		self.layer.presented.store(true, Ordering::Relaxed);
		if self.mode == PresentationMode::SyncTransaction {
			#[cfg(target_os = "macos")]
			return Some(Scheduled(self.raw.nest_when_scheduled(buffer)));
			#[cfg(target_os = "ios")]
			return Some(Scheduled(self.raw));
		}
		*self.layer.pending.lock() += 1;
		done.present = Some(PendingPresent(self.layer));
		#[cfg(target_os = "macos")]
		self.raw.publish_when_scheduled(buffer);
		#[cfg(target_os = "ios")]
		buffer.presentDrawable(&self.raw);
		None
	}
}

#[cfg(target_os = "macos")]
impl crate::gpu::Drawable<Metal> {
	/// What this particular drawable lacks after `set_damage`.
	pub(crate) fn repair_area(&mut self) -> Option<crate::gpu::Repair> {
		self.raw.raw.repair_area()
	}
}

impl backend::Drawable<Metal> for Drawable {
	fn texture(&self) -> Texture {
		self.texture.clone()
	}

	#[cfg(target_os = "macos")]
	fn set_damage(&mut self, damage: Option<Vec<[u32; 4]>>) {
		self.raw.set_damage(damage);
	}
}
