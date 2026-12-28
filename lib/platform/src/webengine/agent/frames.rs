//! A presented page's frames as the frame channel's thread receives them
//! (macOS). The thread that reads a host's Mach channel ([`mach::receive`])
//! keeps each page's buffers and leaves each frame to the main thread
//! ([`Left`]), which hands it to the app to draw; a frame of a page with
//! nowhere to show goes back to the host at once. The host destroying a
//! buffer reaches the page's presenter from here ([`Screen::gone`]).
//!
//! A page's presentations follow one another without overlapping
//! ([`Stage`]): nothing on the channel says which one a buffer or a frame
//! belongs to, and what the host sent before it heard of a stop still
//! arrives after it.

use std::{
	collections::HashMap,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Instant,
};

use parking_lot::Mutex;

use super::mach;
use crate::mac::wpe::{Screen, Surface};

/// The presenter's key of buffer `buffer` of block `block`.
pub(super) const fn key(block: u64, buffer: u32) -> usize {
	((block as usize) << 32) | buffer as usize
}

/// A buffer the host draws a page's frames into.
pub(super) struct Buffer {
	/// When this binding arrived on the frame channel. Buffer ids start
	/// over at each presentation, even while old frames are still queued.
	announced:   Instant,
	/// The surface (a reference of the page's own).
	pub surface: Surface,
	/// Width in device px.
	pub width:   u32,
	/// Height in device px.
	pub height:  u32,
}

/// Where a page's presentation stands with its host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
	/// None is asked for, and nothing of an earlier one is to arrive.
	#[default]
	Idle,
	/// The host is asked for one: what arrives is its.
	Asked,
	/// The host is told to end it, by the stop of this number. What arrives
	/// is still its, and its buffers are the host's again: nothing of it
	/// shows or goes back. It ended with the host's `bye`, or with a fence
	/// for that stop ([`mach::fence`]) from a host that said none.
	Ending(u32),
}

/// A page's presentation, as the main thread asks for it and the frame
/// thread receives it.
#[derive(Default)]
struct Presentation {
	/// Where it stands.
	stage:   Stage,
	/// The last stop's number.
	stops:   u32,
	/// Its buffers, by their ids.
	buffers: HashMap<u32, Buffer>,
}

/// A page's frames, shared by its state on the main thread and the thread
/// its host's frames arrive on.
#[derive(Default)]
pub(super) struct Frames {
	/// Its presentation.
	presentation: Mutex<Presentation>,
	/// Where its frames show while it belongs to a web view.
	screen:       Mutex<Option<Arc<Screen>>>,
	/// Its frames show (else they go back at once).
	shown:        AtomicBool,
	/// When the navigation whose first frame is still to show committed.
	painting:     Mutex<Option<Instant>>,
}

/// The pages of a host by block, as its frame thread finds them.
pub(super) type Blocks = Arc<Mutex<HashMap<u32, Arc<Frames>>>>;

/// What the frame thread leaves to the main thread.
#[derive(Debug)]
pub(super) enum Left {
	/// The host's `hello` ([`mach::Event::Hello`]).
	Hello {
		/// The channel's version.
		version: u32,
		/// The host's process id.
		pid:     u32,
		/// The host's port, for the app's messages.
		port:    mach::Port,
	},
	/// A frame of block `block` in buffer `buffer`, received at `at`, for
	/// the main thread to show (or read).
	Frame {
		/// The block.
		block:  u32,
		/// The buffer.
		buffer: u32,
		/// When it arrived.
		at:     Instant,
	},
	/// The presentation of block `block` that the host was told to end did:
	/// the page may be presented again ([`Frames::start`]).
	Ended {
		/// The block.
		block: u32,
	},
}

/// Handles `event`, which arrived at `at`, on the frame thread: what is
/// left for the main thread, if anything.
pub(super) fn arrived(blocks: &Blocks, event: mach::Event, at: Instant) -> Option<Left> {
	let frames = |block: u32| blocks.lock().get(&block).cloned();
	match event {
		mach::Event::Hello { version, pid, port } => Some(Left::Hello { version, pid, port }),
		mach::Event::Buffer { block, buffer, width, height, port } => {
			match (frames(block), mach::surface(port)) {
				(Some(frames), Some(surface)) => {
					let mut presentation = frames.presentation.lock();
					if presentation.stage == Stage::Asked {
						let buffer_of =
							Buffer { announced: at, surface: Surface(surface), width, height };
						presentation.buffers.insert(buffer, buffer_of);
					}
				},
				(frames, surface) => tracing::debug!(
					block,
					buffer,
					page = frames.is_some(),
					surface = surface.is_some(),
					"a web page's buffer has nowhere to go"
				),
			}
			None
		},
		mach::Event::Frame { block, buffer } => {
			if let Some(frames) = frames(block) {
				frames.show(block, buffer, at)
			} else {
				// The host has it back, should it still present the block.
				mach::released(block, buffer);
				None
			}
		},
		mach::Event::Gone { block, buffer } => {
			if let Some(frames) = frames(block) {
				frames.gone(u64::from(block), buffer);
			}
			None
		},
		mach::Event::Bye { block } => frames(block)?.bye(block),
		mach::Event::Fence { block, stop } => {
			frames(block)?.end(stop).then_some(Left::Ended { block })
		},
	}
}

impl Frames {
	/// Starts a presentation: whether the host is to be asked for it now.
	/// Not while the one before is still ending: the page asks once it did
	/// ([`Left::Ended`]).
	pub(super) fn start(&self) -> bool {
		let mut presentation = self.presentation.lock();
		let idle = presentation.stage == Stage::Idle;
		if idle {
			presentation.stage = Stage::Asked;
		}
		idle
	}

	/// Stops the presentation: the number of the stop the host is to be told
	/// of; `None` when it was not asked for one since the last stop.
	pub(super) fn stop(&self) -> Option<u32> {
		let mut presentation = self.presentation.lock();
		if presentation.stage != Stage::Asked {
			return None;
		}
		presentation.stops = presentation.stops.wrapping_add(1);
		presentation.stage = Stage::Ending(presentation.stops);
		Some(presentation.stops)
	}

	/// Whether the presentation stop `stop` was for has yet to end.
	pub(super) fn ending(&self, stop: u32) -> bool {
		self.presentation.lock().stage == Stage::Ending(stop)
	}

	/// The presentation stop `stop` was for ended: whether that is news.
	pub(super) fn end(&self, stop: u32) -> bool {
		let mut presentation = self.presentation.lock();
		let ending = presentation.stage == Stage::Ending(stop);
		if ending {
			presentation.stage = Stage::Idle;
		}
		ending
	}

	/// The host says a presentation of block `block` ended: the one it was
	/// told to end, or one it ended itself.
	fn bye(&self, block: u32) -> Option<Left> {
		let mut presentation = self.presentation.lock();
		if matches!(presentation.stage, Stage::Ending(_)) {
			presentation.stage = Stage::Idle;
			return Some(Left::Ended { block });
		}
		drop(presentation);
		self.forget(u64::from(block));
		None
	}

	/// Takes the frame of block `block` in buffer `buffer`, which arrived
	/// at `at`, on the frame thread: left to the main thread to hand to the
	/// app. A frame of a page not shown, of no web view, or in a buffer
	/// unknown here goes back at once; one of a presentation the host was
	/// told to end is the host's already.
	fn show(&self, block: u32, buffer: u32, at: Instant) -> Option<Left> {
		let known = {
			let presentation = self.presentation.lock();
			if presentation.stage != Stage::Asked {
				return None;
			}
			presentation.buffers.contains_key(&buffer)
		};
		let bound = self.screen.lock().is_some();
		if !(known && bound && self.shown.load(Ordering::Acquire)) {
			mach::released(block, buffer);
			return None;
		}
		Some(Left::Frame { block, buffer, at })
	}

	/// Where its frames show from now on: the screen of the web view it
	/// belongs to, or (`None`) nowhere: its frames go back at once.
	pub(super) fn bind(&self, screen: Option<Arc<Screen>>) {
		*self.screen.lock() = screen;
	}

	/// Its frames show, or (`false`) go back at once.
	pub(super) fn set_shown(&self, shown: bool) {
		self.shown.store(shown, Ordering::Release);
	}

	/// A navigation committed at `at`: the next frame shown is its first
	/// ([`painted`](Self::painted)).
	pub(super) fn committed(&self, at: Instant) {
		*self.painting.lock() = Some(at);
	}

	/// A frame of block `block` that arrived at `at` went to the app:
	/// whether it is the first since a navigation committed.
	pub(super) fn painted(&self, block: u32, at: Instant) -> bool {
		let Some(committed) = self.painting.lock().take() else {
			return false;
		};
		let now = Instant::now();
		tracing::debug!(
			block,
			hop_us = now.duration_since(at).as_micros() as u64,
			after_commit_ms = now.duration_since(committed).as_secs_f64() * 1000.0,
			"web frame shown"
		);
		true
	}

	/// The surface and size for a frame received at `at`, while its
	/// original binding stands. Both timestamps come from the one reader.
	pub(super) fn buffer(&self, buffer: u32, at: Instant) -> Option<(Surface, u32, u32)> {
		let presentation = self.presentation.lock();
		let known = presentation
			.buffers
			.get(&buffer)
			.filter(|b| b.announced <= at)?;
		Some((Surface(known.surface.0.clone()), known.width, known.height))
	}

	/// The host destroyed buffer `buffer` of block `block`: the app may keep
	/// drawing it, and nothing hands it back.
	fn gone(&self, block: u64, buffer: u32) {
		let known = self.presentation.lock().buffers.remove(&buffer);
		if let (Some(_), Some(screen)) = (known, self.screen.lock().as_ref()) {
			screen.gone(key(block, buffer));
		}
	}

	/// The buffers of block `block`'s presentation are gone.
	pub(super) fn forget(&self, block: u64) {
		let buffers = std::mem::take(&mut self.presentation.lock().buffers);
		if let Some(screen) = self.screen.lock().as_ref() {
			for buffer in buffers.into_keys() {
				screen.gone(key(block, buffer));
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use objc2_core_foundation::{CFDictionary, CFNumber, CFType};
	use objc2_io_surface::{
		IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceHeight, kIOSurfacePixelFormat,
		kIOSurfaceWidth,
	};

	use super::*;

	const BLOCK: u32 = 3;

	/// A page of block [`BLOCK`] whose frames show.
	fn page() -> (Blocks, Arc<Frames>) {
		let frames = Arc::new(Frames::default());
		frames.bind(Some(Arc::new(Screen::default())));
		frames.set_shown(true);
		let blocks = Blocks::default();
		blocks.lock().insert(BLOCK, Arc::clone(&frames));
		(blocks, frames)
	}

	/// The host's announcement of buffer `buffer`, `width` × 1 px.
	fn buffer(buffer: u32, width: u32) -> mach::Event {
		let columns = CFNumber::new_i32(width as i32);
		let rows = CFNumber::new_i32(1);
		let bytes = CFNumber::new_i32(4);
		let bgra = CFNumber::new_i32(i32::from_be_bytes(*b"BGRA"));
		// SAFETY: immutable IOSurface framework constants.
		let keys = unsafe {
			[kIOSurfaceWidth, kIOSurfaceHeight, kIOSurfaceBytesPerElement, kIOSurfacePixelFormat]
		};
		let values: [&CFType; 4] = [&columns, &rows, &bytes, &bgra];
		let properties = CFDictionary::from_slices(&keys, &values);
		// SAFETY: the four numeric properties describe a small BGRA8 surface.
		let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }.expect("a surface");
		let port = surface.create_mach_port();
		mach::Event::Buffer { block: BLOCK, buffer, width, height: 1, port }
	}

	#[test]
	fn what_is_left_of_a_stopped_presentation_never_passes_for_the_next_one() {
		let (blocks, frames) = page();
		let mut now = Instant::now();
		let mut hear = |event| {
			now += Duration::from_millis(1);
			arrived(&blocks, event, now)
		};
		let frame = mach::Event::Frame { block: BLOCK, buffer: 1 };
		assert!(frames.start());
		assert!(hear(buffer(1, 8)).is_none());
		let Some(Left::Frame { at: before, .. }) = hear(frame) else {
			panic!("a presented page's frame shows");
		};
		assert!(frames.buffer(1, before).is_some());

		// Shown again before the host heard of the stop: it still announces
		// buffers and draws.
		assert_eq!(frames.stop(), Some(1));
		frames.forget(u64::from(BLOCK));
		assert!(!frames.start(), "the host is not asked again yet");
		assert!(hear(buffer(1, 8)).is_none());
		assert!(hear(frame).is_none());
		assert!(matches!(
			hear(mach::Event::Bye { block: BLOCK }),
			Some(Left::Ended { block: BLOCK })
		));

		assert!(frames.start());
		assert!(hear(buffer(1, 4)).is_none());
		assert!(frames.buffer(1, before).is_none(), "a frame the main thread had yet to show");
		let Some(Left::Frame { at, .. }) = hear(frame) else {
			panic!("the next presentation's frame shows");
		};
		assert_eq!(frames.buffer(1, at).map(|(_, width, _)| width), Some(4));
	}

	#[test]
	fn a_fence_ends_only_the_presentation_it_was_sent_for() {
		let (blocks, frames) = page();
		let at = Instant::now();
		let fence = |stop| arrived(&blocks, mach::Event::Fence { block: BLOCK, stop }, at);
		assert!(frames.start());
		assert_eq!(frames.stop(), Some(1));
		assert!(matches!(fence(1), Some(Left::Ended { block: BLOCK })));
		assert!(frames.start());
		assert!(fence(1).is_none());
		assert_eq!(frames.stop(), Some(2), "the next one goes on past a late fence");
		assert!(fence(1).is_none());
		assert!(frames.ending(2) && !frames.start());
		assert!(matches!(fence(2), Some(Left::Ended { block: BLOCK })));
		assert!(frames.start());
	}
}
