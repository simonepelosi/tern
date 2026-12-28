//! Raster decode jobs in the shared user pool (`stencil_thread::pool`).
//!
//! A queued pool job owns only a weak handle, so dropping a view or its
//! last pending image releases queued source bytes immediately. A running
//! decoder cannot be interrupted inside a codec, but drops its pixels
//! instead of publishing after cancellation. wasm runs a job when the
//! deferred UI poll takes it.

use std::sync::Arc;

use parking_lot::Mutex;
#[cfg(native)]
use stencil_thread::Qos;

use super::Cut;

/// Premultiplied decoded frames, ready for a UI-thread upload.
type Raster = super::Decoded;

/// Source and result, shared with one pool job.
struct State {
	bytes:    Option<Arc<[u8]>>,
	/// What it decodes to ([`super::decode`]).
	cut:      Cut,
	/// The longest side it decodes to.
	side:     u32,
	#[expect(clippy::option_option, reason = "outer: finished; inner: decode succeeded")]
	result:   Option<Option<Raster>>,
	canceled: bool,
}

/// The pool job's shared state; no UI handles cross threads.
struct Shared(Mutex<State>);

impl Shared {
	/// Decodes without holding the result lock.
	fn run(&self) {
		let (bytes, cut, side) = {
			let mut state = self.0.lock();
			if state.canceled {
				return;
			}
			(state.bytes.take(), state.cut, state.side)
		};
		let Some(bytes) = bytes else { return };
		let _span = tracing::trace_span!("surface_image_decode", bytes = bytes.len()).entered();
		let decoded = super::decode(&bytes, cut, side);
		self.finish(decoded);
	}

	/// Publishes pixels or a real failure only while the handle is alive.
	fn finish(&self, result: Option<Raster>) {
		let mut state = self.0.lock();
		if !state.canceled {
			state.bytes = None;
			state.result = Some(result);
		}
	}
}

/// A cancel-on-drop decode handle.
pub(super) struct Job(Arc<Shared>);

impl Job {
	/// Queues shared source bytes to decode to their `cut`, at most `side` px
	/// a side; never decodes in this call.
	pub(super) fn start(bytes: Arc<[u8]>, cut: Cut, side: u32) -> Self {
		let shared = Arc::new(Shared(Mutex::new(State {
			bytes: Some(bytes),
			cut,
			side,
			result: None,
			canceled: false,
		})));
		#[cfg(native)]
		{
			let job = Arc::downgrade(&shared);
			// The user waits for the image to show.
			stencil_thread::pool(Qos::User).spawn(move || {
				// An abandoned job needs no work.
				if let Some(shared) = job.upgrade() {
					let _running = Running(&shared);
					shared.run();
				}
			});
		}
		Self(shared)
	}

	/// Keeps a decoded result pending until the frame can upload it. Failures
	/// cost no upload and are always delivered.
	#[expect(clippy::option_option, reason = "outer: finished; inner: decode succeeded")]
	pub(super) fn take_if(&self, ready: impl FnOnce(&Raster) -> bool) -> Option<Option<Raster>> {
		#[cfg(wasm)]
		self.0.run();
		self
			.0
			.0
			.lock()
			.result
			.take_if(|result| result.as_ref().is_none_or(ready))
	}
}

impl Drop for Job {
	fn drop(&mut self) {
		let mut state = self.0.0.lock();
		state.canceled = true;
		state.bytes = None;
		state.result = None;
	}
}

/// A codec panic must not leave its image loading forever.
#[cfg(native)]
struct Running<'a>(&'a Shared);

#[cfg(native)]
impl Drop for Running<'_> {
	fn drop(&mut self) {
		if std::thread::panicking() {
			self.0.finish(None);
		}
	}
}
