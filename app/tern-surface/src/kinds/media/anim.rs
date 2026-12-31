//! Animated rasters: every frame of a GIF, APNG or animated WebP is uploaded
//! once, and the painter picks the one the document clock is on (so seeking
//! and frozen timelines hold it), asking for a repaint only when the next
//! frame is due and the image is in view.

use stencil_media::Backdrop;
use stencil_ui::{Document, ImageKey, NodeId};

/// An upload's frames: one for a still.
pub(super) struct FrameSet {
	/// The view whose cache holds the upload across individual remounts.
	pub owner:  NodeId,
	/// The uploaded frames, in order.
	pub keys:   Box<[ImageKey]>,
	/// How long each frame shows, in ms (playable delays, never 0).
	pub delays: Box<[u32]>,
	/// How many times the animation plays: 0 forever.
	pub plays:  u32,
	/// What a transparent still reads on.
	pub ground: Backdrop,
}

impl FrameSet {
	/// Whether there is more than one frame to play.
	pub fn animated(&self) -> bool {
		self.keys.len() > 1
	}

	/// Releases every frame's upload.
	pub fn remove(&self, ui: &mut Document) {
		for &key in &self.keys {
			ui.release_image_for(self.owner, key);
		}
	}
}

/// The frame showing `elapsed` ms into a playback of frames lasting
/// `delays` ms, played `plays` times (0: forever), and when (ms from the
/// start) the next frame is due: `None` for a still, and from the last frame
/// of the last play on, which stays.
pub(super) fn frame_at(delays: &[u32], plays: u32, elapsed: f64) -> (usize, Option<f64>) {
	let total: f64 = delays.iter().map(|&d| f64::from(d)).sum();
	if delays.len() < 2 || total <= 0.0 {
		return (0, None);
	}
	// `max` also maps NaN to the start.
	let elapsed = elapsed.max(0.0);
	let lap = (elapsed / total).floor();
	let last = delays.len() - 1;
	if plays > 0 && lap >= f64::from(plays) {
		return (last, None);
	}
	let start = lap * total;
	let into = elapsed - start;
	let mut end = 0.0;
	for (i, &delay) in delays.iter().enumerate() {
		end += f64::from(delay);
		if into < end {
			let final_frame = i == last && plays > 0 && lap + 1.0 >= f64::from(plays);
			return (i, (!final_frame).then_some(start + end));
		}
	}
	// `into` rounded up to the lap's end: the next lap is due now.
	(last, Some(start + total))
}

#[cfg(test)]
mod tests {
	use super::frame_at;

	#[test]
	fn looping_animations_wrap_at_each_frames_delay() {
		let delays = [100, 200, 50];
		assert_eq!(frame_at(&delays, 0, 0.0), (0, Some(100.0)));
		assert_eq!(frame_at(&delays, 0, 99.9), (0, Some(100.0)));
		assert_eq!(frame_at(&delays, 0, 100.0), (1, Some(300.0)));
		assert_eq!(frame_at(&delays, 0, 349.0), (2, Some(350.0)));
		assert_eq!(frame_at(&delays, 0, 350.0), (0, Some(450.0)));
		// Hours in, the lap arithmetic stays exact.
		let lap = 350.0 * 40_000.0;
		assert_eq!(frame_at(&delays, 0, lap + 120.0), (1, Some(lap + 300.0)));
	}

	#[test]
	fn finite_plays_hold_the_last_frame() {
		let delays = [100, 200];
		// Two plays: the second play's last frame has nothing after it.
		assert_eq!(frame_at(&delays, 2, 250.0), (1, Some(300.0)));
		assert_eq!(frame_at(&delays, 2, 300.0), (0, Some(400.0)));
		assert_eq!(frame_at(&delays, 2, 450.0), (1, None));
		assert_eq!(frame_at(&delays, 2, 600.0), (1, None));
		assert_eq!(frame_at(&delays, 2, 1e9), (1, None));
		assert_eq!(frame_at(&delays, 1, 99.0), (0, Some(100.0)));
		assert_eq!(frame_at(&delays, 1, 100.0), (1, None));
	}

	#[test]
	fn stills_and_odd_clocks_show_the_first_frame() {
		assert_eq!(frame_at(&[100], 0, 500.0), (0, None));
		assert_eq!(frame_at(&[], 0, 500.0), (0, None));
		assert_eq!(frame_at(&[100, 100], 0, -40.0), (0, Some(100.0)));
		assert_eq!(frame_at(&[100, 100], 0, f64::NAN), (0, Some(100.0)));
	}
}
