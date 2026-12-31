//! Images whose texels belong to someone else ([`ExternalImage`]): an
//! engine's GPU buffer drawn without a copy, and the books a renderer keeps
//! of those it imported until each goes back ([`Externals`]).
//!
//! A renderer that lets go of an imported image (removed, or its last lease
//! dropped) cannot hand it back at once: command buffers committed before
//! may still sample it, and frames recorded before may not even be
//! committed yet (one with the courier, one drawn and not presented). So
//! the image waits unstamped until the renderer has no such frame, is then
//! stamped with the serial of the last command buffer committed, and goes
//! back once every command buffer up to that serial completed.

use std::{collections::VecDeque, fmt};

use objc2_core_foundation::CFRetained;
use objc2_io_surface::IOSurfaceRef;
use stencil_hash::HashMap;

use crate::{gpu, renderer::ImageEntry};

/// An image whose texels belong to someone else (an engine's GPU buffer),
/// drawn without a copy and handed back once the GPU no longer reads it.
pub struct ExternalImage {
	surface: IoSurface,
	size:    [u32; 2],
	/// Runs as the image is dropped, unless imported first.
	release: Release,
}

impl ExternalImage {
	/// `surface`: a 32-bit premultiplied BGRA `IOSurface`, top row first.
	/// `release` runs once, on the thread that owns the renderer: after the
	/// renderer let go of the image and every GPU submission that may read it
	/// completed, or at once when the image is dropped without being imported.
	#[must_use]
	pub fn iosurface(
		surface: CFRetained<IOSurfaceRef>,
		release: impl FnOnce() + Send + 'static,
	) -> Self {
		let size = [surface.width(), surface.height()].map(|n| u32::try_from(n).unwrap_or(u32::MAX));
		Self { surface: IoSurface(surface), size, release: Release(Some(Box::new(release))) }
	}

	/// Width and height in texels.
	#[must_use]
	pub const fn size(&self) -> [u32; 2] {
		self.size
	}

	/// Its surface, its size and its release, for an import.
	pub(crate) fn into_parts(self) -> (IoSurface, [u32; 2], Release) {
		let Self { surface, size, release } = self;
		(surface, size, release)
	}
}

impl fmt::Debug for ExternalImage {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("ExternalImage")
			.field("size", &self.size)
			.finish_non_exhaustive()
	}
}

/// An `IOSurface`, retained.
pub struct IoSurface(CFRetained<IOSurfaceRef>);

impl IoSurface {
	/// The surface.
	pub(crate) fn get(&self) -> &IOSurfaceRef {
		&self.0
	}
}

// SAFETY: an `IOSurface` is a kernel object whose retain, release and
// property reads are thread-safe; nothing here locks or writes its memory.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see the safety comment")]
unsafe impl Send for IoSurface {}
// SAFETY: as for `Send`.
unsafe impl Sync for IoSurface {}

/// What hands an external image back to its owner: runs once, when dropped.
pub struct Release(Option<Box<dyn FnOnce() + Send>>);

// SAFETY: the closure is only reached through `&mut self` (in `drop`),
// never through a shared reference, so sharing `&Release` shares nothing.
unsafe impl Sync for Release {}

impl Drop for Release {
	fn drop(&mut self) {
		if let Some(release) = self.0.take() {
			release();
		}
	}
}

/// An imported image the renderer still registers: its surface, held while
/// the image's texture may read its memory, and what hands it back, dropped
/// in that order.
type Owned = (IoSurface, Release);

/// An imported image the renderer let go of: its texture and bindings, then
/// its [`Owned`], dropped in that order.
type Retired = (ImageEntry, Owned);

/// The images a renderer imported ([`crate::Renderer::import_image`]) and
/// those it let go of, until their owners have them back. Dropping it waits
/// for the GPU when any is left, then hands them all back.
pub struct Externals {
	device:    gpu::Device,
	/// The images registered, by image id.
	live:      HashMap<u64, Owned>,
	/// Let go of while frames recorded before may not be committed yet.
	unstamped: Vec<Retired>,
	/// Let go of, each after the serial of the last command buffer that may
	/// read it, ascending.
	stamped:   VecDeque<(u64, Retired)>,
	/// Last serial a hidden window already arranged a wake for.
	waiting:   Option<u64>,
}

impl Externals {
	/// The books of a renderer on `device`, empty.
	pub(crate) fn new(device: &gpu::Device) -> Self {
		Self {
			device:    device.clone(),
			live:      HashMap::default(),
			unstamped: Vec::new(),
			stamped:   VecDeque::new(),
			waiting:   None,
		}
	}

	/// Registers image `id`, made over `surface`, which `release` hands back.
	pub(crate) fn import(&mut self, id: u64, surface: IoSurface, release: Release) {
		self.live.insert(id, (surface, release));
	}

	/// Whether image `id` is an imported one, which nothing writes.
	pub(crate) fn owns(&self, id: u64) -> bool {
		self.live.contains_key(&id)
	}

	/// Takes `entry`, image `id`'s, which the renderer let go of, when the
	/// image was imported: it goes back once no GPU work may read it.
	/// Returns any other image's entry.
	pub(crate) fn retire(&mut self, id: u64, entry: ImageEntry) -> Option<ImageEntry> {
		let Some(owned) = self.live.remove(&id) else {
			return Some(entry);
		};
		self.unstamped.push((entry, owned));
		None
	}

	/// Stamps the images let go of with the serial of the last command
	/// buffer committed. Only once every frame the renderer recorded so far
	/// is committed: none is with the courier or drawn and unsubmitted.
	pub(crate) fn stamp(&mut self) {
		if self.unstamped.is_empty() {
			return;
		}
		let serial = self.device.committed();
		self
			.stamped
			.extend(self.unstamped.drain(..).map(|retired| (serial, retired)));
	}

	/// After a window left the screen there may be no next frame to poll
	/// the final fence. Wait on a worker, then wake the renderer's owner
	/// to run the releases there as usual. `frame`: the serial of a frame
	/// the owner waits for as well.
	pub(crate) fn when_idle(
		&mut self,
		frame: Option<u64>,
		wake: impl FnOnce() + Send + 'static,
	) -> bool {
		let images = self.stamped.back().map(|&(serial, _)| serial);
		let Some(serial) = images.max(frame) else {
			return false;
		};
		if self.waiting.replace(serial) == Some(serial) {
			return true;
		}
		let device = self.device.clone();
		stencil_thread::pool(stencil_thread::Qos::Utility).spawn(move || {
			device.finish_background();
			wake();
		});
		true
	}

	/// Hands back the stamped images whose command buffers all completed.
	pub(crate) fn poll(&mut self) {
		if self.stamped.is_empty() {
			return;
		}
		let completed = self.device.completed();
		while self
			.stamped
			.front()
			.is_some_and(|&(serial, _)| serial <= completed)
		{
			self.stamped.pop_front();
		}
		if self.stamped.is_empty() {
			self.waiting = None;
		}
	}
}

impl Drop for Externals {
	fn drop(&mut self) {
		if self.live.is_empty() && self.unstamped.is_empty() && self.stamped.is_empty() {
			return;
		}
		// The renderer landed its courier: every frame that may read them is
		// committed, or was dropped unsubmitted.
		self.device.wait();
	}
}

impl fmt::Debug for Externals {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Externals")
			.field("live", &self.live.len())
			.field("unstamped", &self.unstamped.len())
			.field("stamped", &self.stamped.len())
			.finish_non_exhaustive()
	}
}

#[cfg(test)]
#[test]
fn a_late_retirement_at_the_completed_serial_needs_no_second_wake() {
	use std::{sync::Arc, time::Duration};

	use objc2_core_foundation::{CFDictionary, CFNumber, CFType};
	use objc2_io_surface::{
		kIOSurfaceBytesPerElement, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
	};
	use parking_lot::{Condvar, Mutex};

	let Ok(gpu) = crate::Gpu::new() else {
		return;
	};
	let mut renderer = crate::Renderer::new(&gpu);
	let side = CFNumber::new_i32(1);
	let bytes = CFNumber::new_i32(4);
	let bgra = CFNumber::new_i32(i32::from_be_bytes(*b"BGRA"));
	// SAFETY: immutable IOSurface framework constants.
	let keys = unsafe {
		[kIOSurfaceWidth, kIOSurfaceHeight, kIOSurfaceBytesPerElement, kIOSurfacePixelFormat]
	};
	let values: [&CFType; 4] = [&side, &side, &bytes, &bgra];
	let properties = CFDictionary::from_slices(&keys, &values);
	// SAFETY: the four numeric properties describe a single BGRA8 pixel.
	let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }.unwrap();
	let returned = Arc::new(Mutex::new(Vec::new()));
	let [first, late] = [1, 2].map(|n| {
		let out = Arc::clone(&returned);
		let image = ExternalImage::iosurface(surface.clone(), move || out.lock().push(n));
		renderer.import_image(&gpu, image)
	});

	// Separate stamping from polling so the wake is armed even on an idle GPU.
	gpu.device.finish_background();
	let serial = gpu.device.committed();
	let sh = crate::renderer::shared_mut(&mut renderer.sh);
	let entry = sh.images.remove(&first.0).unwrap();
	assert!(sh.externals.retire(first.0, entry).is_none());
	sh.externals.stamp();
	let signal = Arc::new((Mutex::new(false), Condvar::new()));
	let notify = Arc::clone(&signal);
	assert!(sh.externals.when_idle(None, move || {
		*notify.0.lock() = true;
		notify.1.notify_one();
	}));
	let mut woke = signal.0.lock();
	if !*woke {
		assert!(
			!signal
				.1
				.wait_for(&mut woke, Duration::from_secs(5))
				.timed_out()
		);
	}
	assert!(*woke);
	assert!(returned.lock().is_empty(), "only the owner releases the image");
	sh.externals.poll();
	assert_eq!(&*returned.lock(), &[1]);
	assert_eq!(sh.externals.waiting, None);

	renderer.remove_image(late);
	assert_eq!(gpu.device.committed(), serial);
	assert_eq!(&*returned.lock(), &[1, 2]);
	assert!(!renderer.when_gpu_idle(|| unreachable!()));
}
