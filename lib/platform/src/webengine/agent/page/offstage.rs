//! A driven block needs presentation only while it shows. For a thumbnail
//! use the host's one-shot `capture`: it paints the current document even
//! with composition suppressed, owns its buffers and restores suppression
//! on success, failure or timeout. This is not a frame shown to the user.

use std::{
	cell::Cell,
	rc::Rc,
	time::{Duration, Instant},
};

use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier, MainThreadBound};
use objc2::MainThreadMarker;
use serde_json::{Value as Json, json};
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_image::{Format, Limits};

use super::{Answer, Inner, Page, SCALES};
use crate::{WebViewEvent, WebViewSnapshot, dispatch::Post as _};

/// The host waits up to four seconds for a viewport capture. Bound the
/// whole request too, including queueing, decoding and any retake.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
	#[default]
	Normal,
	/// Wait for the old screen's surfaces. If the page comes back early,
	/// restart with the latest visibility (even a static page needs a new
	/// first frame after the screen was retired).
	Draining {
		restore: Option<bool>,
	},
	Stopped,
}

#[derive(Debug, PartialEq)]
enum Completion {
	Drop,
	Retake,
	Report(WebViewEvent),
}

#[derive(Default)]
pub(super) struct Offstage {
	stage:    Cell<Stage>,
	/// At most one outstanding request. Its start also identifies late
	/// answers from a prior request after the page moved on.
	asked:    Cell<Option<Instant>>,
	revision: Cell<u64>,
}

impl Offstage {
	pub(super) fn active(&self) -> bool {
		self.stage.get() != Stage::Normal
	}

	pub(super) fn defer_visibility(&self, visible: bool) -> bool {
		if let Stage::Draining { restore: Some(_) } = self.stage.get() {
			self.stage.set(Stage::Draining { restore: Some(visible) });
		}
		self.active()
	}

	pub(super) fn reset(&self) {
		self.stage.set(Stage::Normal);
		self.cancel();
	}

	/// Leaves the offstage mode: whether a still was asked for that will not
	/// come.
	fn restore(&self, visible: bool) -> bool {
		if matches!(self.stage.get(), Stage::Draining { .. }) {
			self.stage.set(Stage::Draining { restore: Some(visible) });
		} else {
			self.stage.set(Stage::Normal);
		}
		self.cancel()
	}

	const fn drained(&self) -> Option<Stage> {
		let Stage::Draining { restore } = self.stage.get() else {
			return None;
		};
		Some(self.stage.replace(if restore.is_some() {
			Stage::Normal
		} else {
			Stage::Stopped
		}))
	}

	/// Keep demand across navigation and resize, but discard the old pixels.
	pub(super) fn invalidate(&self) {
		self.revision.set(self.revision.get().wrapping_add(1));
	}

	/// Drops the still asked for: whether one was, whose waiter is to hear
	/// that it will not come.
	pub(super) fn cancel(&self) -> bool {
		self.asked.take().is_some()
	}

	fn request(&self, now: Instant) -> bool {
		if self
			.asked
			.get()
			.is_some_and(|at| now.duration_since(at) < PATIENCE)
		{
			// A new preview can follow an in-page change with no navigation
			// event. Share one retake, not the earlier request's pixels.
			self.invalidate();
			return false;
		}
		self.asked.set(Some(now));
		true
	}

	fn finish(
		&self,
		at: Instant,
		revision: u64,
		now: Instant,
		still: Option<WebViewSnapshot>,
	) -> Completion {
		if self.asked.get() != Some(at) {
			return Completion::Drop;
		}
		let expired = now.duration_since(at) >= PATIENCE;
		if !expired && self.revision.get() != revision {
			return Completion::Retake;
		}
		self.cancel();
		Completion::Report(
			still
				.filter(|_| !expired)
				.map_or(WebViewEvent::SnapshotFailed, WebViewEvent::Snapshot),
		)
	}
}

impl Page {
	/// Sets whether the page runs offstage. Stopping presentation gives the
	/// host back even buffers in use by the GPU, so first stop taking new
	/// frames and wait for the screen to release the ones it holds. Returns
	/// whether a still asked for offstage will not come: the caller reports
	/// it ([`WebViewEvent::SnapshotFailed`]).
	pub(crate) fn offstage(&self, active: bool, visible: bool, drained: bool) -> bool {
		let state = &self.inner.offstage;
		if active {
			self.inner.frames.set_shown(false);
			if drained {
				state.stage.set(Stage::Stopped);
				self.inner.show(false);
			} else {
				state.stage.set(Stage::Draining { restore: None });
			}
			false
		} else {
			let unanswered = state.restore(visible);
			if drained {
				// The presenter may just have learned that the host destroyed
				// the last buffer. No further release is owed in that case.
				self.drained();
			}
			self.set_visible(visible);
			unanswered
		}
	}

	/// The app no longer holds any of the presentation's buffers.
	pub(crate) fn drained(&self) {
		let state = &self.inner.offstage;
		let Some(Stage::Draining { restore }) = state.drained() else {
			return;
		};
		self.inner.show(false);
		if let Some(visible) = restore {
			self.inner.show(visible);
		} else if let Some(at) = state.asked.get() {
			self.inner.capture_still(at);
		}
	}

	/// Handles a request for a native still, or leaves it to the presenter
	/// if the page has a screen.
	pub(crate) fn snapshot_offstage(&self) -> bool {
		let state = &self.inner.offstage;
		if !matches!(state.stage.get(), Stage::Stopped | Stage::Draining { restore: None }) {
			return false;
		}
		let at = Instant::now();
		if state.request(at) && state.stage.get() == Stage::Stopped {
			self.inner.capture_still(at);
		}
		true
	}
}

impl Inner {
	/// The page is gone or failed: a still asked for offstage never comes.
	pub(super) fn drop_still(&self) {
		if self.offstage.cancel() {
			self.report(WebViewEvent::SnapshotFailed);
		}
	}

	fn finish_still(self: &Rc<Self>, at: Instant, revision: u64, still: Option<WebViewSnapshot>) {
		match self.offstage.finish(at, revision, Instant::now(), still) {
			Completion::Drop => {},
			Completion::Retake => self.capture_still(at),
			Completion::Report(event) => self.report(event),
		}
	}

	fn capture_still(self: &Rc<Self>, at: Instant) {
		let revision = self.offstage.revision.get();
		if at.elapsed() >= PATIENCE {
			self.finish_still(at, revision, None);
			return;
		}
		let this = Rc::downgrade(self);
		let captured = move |answer: Answer| {
			let Some(page) = this
				.upgrade()
				.filter(|p| p.offstage.asked.get() == Some(at))
			else {
				return;
			};
			// Don't decode an answer we already know cannot be used.
			if page.offstage.revision.get() != revision || at.elapsed() >= PATIENCE {
				page.finish_still(at, revision, None);
				return;
			}
			let Ok(answer) = answer else {
				page.finish_still(at, revision, None);
				return;
			};
			let mtm = MainThreadMarker::new().expect("the main thread hears the host");
			let target = MainThreadBound::new(this, mtm);
			DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
				DispatchQoS::UserInitiated,
			))
			.post(move || {
				let still = decode(&answer);
				DispatchQueue::main().post(move || {
					let mtm = MainThreadMarker::new().expect("the main queue");
					let Some(page) = target.into_inner(mtm).upgrade() else {
						return;
					};
					page.finish_still(at, revision, still);
				});
			});
		};
		let scale = self.scale.get().clamp(SCALES.0, SCALES.1);
		self.send("capture", json!({ "format": "png", "scale": scale }), Some(Box::new(captured)));
	}
}

fn decode(answer: &Json) -> Option<WebViewSnapshot> {
	let bytes = STANDARD.decode(answer.get("data")?.as_str()?).ok()?;
	// The host's largest frame is 16384 device pixels on a side.
	let limits = Limits { side: 16384, pixels: 16384 * 16384 };
	let image = stencil_image::decode(Format::Png, &bytes, limits)
		.ok()?
		.premultiply();
	Some(WebViewSnapshot { width: image.width, height: image.height, rgba: image.into_bytes() })
}

#[cfg(test)]
mod tests {
	use stencil_color::Rgba8;

	use super::*;

	fn pixel() -> WebViewSnapshot {
		WebViewSnapshot { width: 1, height: 1, rgba: vec![255; 4] }
	}

	#[test]
	fn overlapping_previews_retake_after_in_page_changes_without_parallel_captures() {
		let state = Offstage::default();
		let at = Instant::now();
		assert!(state.request(at));
		let later = at + Duration::from_millis(320);
		assert!(!state.request(later));
		assert!(!state.request(later));
		assert_eq!(state.finish(at, 0, later, Some(pixel())), Completion::Retake);
		assert_eq!(
			state.finish(at, state.revision.get(), later, Some(pixel())),
			Completion::Report(WebViewEvent::Snapshot(pixel()))
		);
	}

	#[test]
	fn a_failed_still_releases_the_waiter_and_allows_an_immediate_retry() {
		let state = Offstage::default();
		let at = Instant::now();
		assert!(state.request(at));
		assert_eq!(state.finish(at, 0, at, None), Completion::Report(WebViewEvent::SnapshotFailed));
		assert!(state.request(at + Duration::from_millis(1)));
		assert_eq!(state.finish(at, 0, at, Some(pixel())), Completion::Drop);
	}

	#[test]
	fn a_still_crossing_navigation_cannot_publish_the_previous_page() {
		let state = Offstage::default();
		let at = Instant::now();
		assert!(state.request(at));
		let old = state.revision.get();
		state.invalidate();
		assert_eq!(state.finish(at, old, at, Some(pixel())), Completion::Retake);
		assert_eq!(
			state.finish(at, state.revision.get(), at, Some(pixel())),
			Completion::Report(WebViewEvent::Snapshot(pixel()))
		);
		assert_eq!(state.finish(at, old, at, None), Completion::Drop);
	}

	#[test]
	fn late_answers_cannot_consume_new_demand_or_follow_a_closed_page() {
		let state = Offstage::default();
		let at = Instant::now();
		let next = at + PATIENCE;
		assert!(state.request(at));
		assert_eq!(
			state.finish(at, 0, next, Some(pixel())),
			Completion::Report(WebViewEvent::SnapshotFailed)
		);
		assert!(state.request(next));
		assert_eq!(state.finish(at, 0, next, None), Completion::Drop);
		state.reset();
		assert_eq!(state.finish(next, 0, next, Some(pixel())), Completion::Drop);
	}

	#[test]
	fn restoring_during_gpu_retirement_waits_for_the_last_release() {
		let state = Offstage::default();
		state.stage.set(Stage::Draining { restore: None });
		let at = Instant::now();
		assert!(state.request(at));
		assert!(state.restore(false), "the still asked for does not come");
		assert!(state.defer_visibility(true));
		assert_eq!(state.drained(), Some(Stage::Draining { restore: Some(true) }));
		assert!(!state.active());
		assert_eq!(state.drained(), None);
		assert_eq!(state.finish(at, 0, at, Some(pixel())), Completion::Drop);
	}

	#[test]
	fn hidden_release_cancels_captures_and_does_not_stop_the_next_presentation() {
		for stage in [Stage::Stopped, Stage::Draining { restore: None }] {
			let state = Offstage::default();
			state.stage.set(stage);
			let at = Instant::now();
			assert!(state.request(at));
			assert!(state.restore(false), "the still asked for does not come");
			if stage != Stage::Stopped {
				assert_eq!(state.drained(), Some(Stage::Draining { restore: Some(false) }));
			}
			assert_eq!(state.finish(at, 0, at, Some(pixel())), Completion::Drop);
			assert!(!state.defer_visibility(true));
		}
	}

	#[test]
	fn hosted_stills_are_premultiplied_and_bad_images_are_dropped() {
		let mut png = Vec::new();
		stencil_image::encode_png(2, 1, &[Rgba8([200, 100, 0, 128]); 2], &mut png).unwrap();
		let still = decode(&json!({ "data": STANDARD.encode(&png) })).unwrap();
		assert_eq!((still.width, still.height), (2, 1));
		assert_eq!(still.rgba, [100, 50, 0, 128, 100, 50, 0, 128]);
		assert!(decode(&json!({ "data": "AQID" })).is_none());
	}
}
