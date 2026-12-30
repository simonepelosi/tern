//! Drops GPU resources away from the thread that draws.
//!
//! Dropping the last handle of a texture, a buffer or bindings calls the
//! driver, which can sit in that call for seconds: short of memory, the pages
//! it keeps of a resource unused for a while were swapped out. No frame needs
//! what was let go of, so none should wait for it to be gone.

#[cfg(native)]
use std::any::Any;

#[cfg(native)]
use parking_lot::Mutex;
#[cfg(native)]
use stencil_thread::{Qos, blocking};

#[cfg(native)]
use crate::DeviceUse;
use crate::gpu::Sendable;

/// What waits to be dropped, and whether a thread is dropping it.
#[cfg(native)]
struct Discarded {
	waiting:  Vec<Box<dyn Any + Send>>,
	/// One thread drops everything, so a driver stuck in one call holds up
	/// one thread rather than another for every frame that discards.
	dropping: bool,
}

#[cfg(native)]
static DISCARDED: Mutex<Discarded> =
	Mutex::new(Discarded { waiting: Vec::new(), dropping: false });

/// Drops `resources` on a background thread (where they were made on wasm32,
/// whose GPU objects belong to the page's thread).
pub fn discard<T: Sendable + 'static>(resources: impl IntoIterator<Item = T>) {
	let resources: Vec<T> = resources.into_iter().collect();
	if resources.is_empty() {
		return;
	}
	#[cfg(native)]
	{
		let mut discarded = DISCARDED.lock();
		discarded.waiting.push(Box::new(resources));
		if std::mem::replace(&mut discarded.dropping, true) {
			return;
		}
		drop(discarded);
		let device_use = DeviceUse::begin();
		let run = move || {
			drop_waiting();
			// The device's last handle may have been among them.
			drop(device_use);
		};
		if let Err(error) = blocking::run(Qos::Utility, run) {
			tracing::debug!(%error, "no thread to drop GPU resources on");
			drop_waiting();
		}
	}
}

/// Drops what waits until nothing does.
#[cfg(native)]
fn drop_waiting() {
	loop {
		let waiting = {
			let mut discarded = DISCARDED.lock();
			if discarded.waiting.is_empty() {
				discarded.dropping = false;
				return;
			}
			std::mem::take(&mut discarded.waiting)
		};
		#[cfg(any(target_os = "macos", target_os = "ios"))]
		objc2::rc::autoreleasepool(|_| drop(waiting));
		#[cfg(not(any(target_os = "macos", target_os = "ios")))]
		drop(waiting);
	}
}
