//! What the display did with a window's frames ([`DisplayMonitor`]).
//!
//! A window's presentation path records when each frame was acquired and
//! when the display showed it. iOS reads the `presentedTime` of the layer's
//! drawables. macOS presents through its own surfaces, for which the window
//! server reports no time: there each refresh that showed a new frame is
//! estimated from the surface it released ([`DisplayStats::estimated`]).
//! Readers open independent [`DisplayCapture`]s, so resetting a perf
//! collection leaves a profile or a `perf mark` on the same window alone.

use std::{
	collections::{BTreeMap, VecDeque},
	sync::Arc,
};

use parking_lot::Mutex;

/// A window's presentation stream: frames acquired, frames shown.
#[derive(Debug, Clone)]
pub struct DisplayMonitor {
	inner:     Arc<Mutex<Measurements>>,
	estimated: bool,
}

#[derive(Debug, Default)]
struct Measurements {
	hz:         f64,
	/// Monotonic capture ID; acquisitions belong only to captures already open.
	generation: u64,
	/// Normally FIFO. A dropped frame can complete out of order: identify it
	/// by the id its presentation path gave it.
	pending:    VecDeque<(usize, f64, f64, u64)>,
	captures:   Vec<Capture>,
}

#[derive(Debug)]
struct Capture {
	id:       u64,
	stats:    DisplayStats,
	previous: Option<(f64, f64, u32)>,
	profile:  bool,
}

/// What the display did with the frames acquired during a collection.
#[derive(Debug, Clone, Default)]
pub struct DisplayStats {
	/// Frames actually shown, including the first after each idle break.
	pub frames_shown:    u64,
	/// Frames the display discarded unshown.
	pub display_dropped: u64,
	/// Refreshes between successive shown frames in continuous runs (less
	/// than 30 ms apart, or 4½ refreshes on a slower display).
	pub refreshes:       u64,
	/// Continuous shown intervals spanning one, two, or at least three
	/// refreshes.
	pub shown_intervals: [u64; 3],
	/// Acquisition-to-glass latency in vsync boundaries.
	pub glass_latency:   BTreeMap<u32, u64>,
	/// Changes in latency between successive shown frames.
	pub latency_changes: u64,
	/// Shown times are estimated from released surfaces (macOS), not
	/// reported by the display.
	pub estimated:       bool,
}

/// The continuous shown interval (ms, `None` after a break) and the glass
/// latency (refreshes) of a frame a profile capture counted, for its counter
/// tracks.
pub type ShownCounters = (Option<f64>, u32);

impl DisplayMonitor {
	/// A monitor for one window; `estimated` when its shown times are
	/// inferred rather than reported.
	pub fn new(estimated: bool) -> Self {
		Self { inner: Arc::default(), estimated }
	}

	/// Stable per-window identifier, also the `drawable shown` trace's `layer`.
	pub fn id(&self) -> usize {
		Arc::as_ptr(&self.inner).addr()
	}

	/// Updates the refresh used for subsequent acquisitions after a display
	/// change.
	pub fn set_refresh_hz(&self, hz: f64) {
		self.inner.lock().hz = hz;
	}

	/// Starts an independent window of measurements. A profile may record
	/// the continuous shown interval (ms) and glass latency (refreshes) live.
	pub fn capture(&self, profile: bool) -> DisplayCapture {
		let mut m = self.inner.lock();
		m.generation += 1;
		let id = m.generation;
		let stats = DisplayStats { estimated: self.estimated, ..DisplayStats::default() };
		m.captures
			.push(Capture { id, stats, previous: None, profile });
		DisplayCapture { monitor: self.clone(), id }
	}

	/// Whether a capture is open, so frames need recording.
	pub fn collecting(&self) -> bool {
		!self.inner.lock().captures.is_empty()
	}

	/// Whether frames acquired during a capture still await their showing.
	pub fn pending(&self) -> bool {
		!self.inner.lock().pending.is_empty()
	}

	/// Records frame `frame` acquired at `at` (`CACurrentMediaTime` seconds)
	/// while a capture is open.
	pub fn acquired(&self, frame: usize, at: f64) {
		let mut m = self.inner.lock();
		if !m.captures.is_empty() {
			let (hz, generation) = (m.hz, m.generation);
			m.pending.push_back((frame, at, hz, generation));
		}
	}

	/// Records frame `frame` shown at `at`, or discarded unshown when `at` is
	/// zero; a frame acquired outside every capture is ignored. Returns the
	/// counters a profile capture took for it.
	pub fn shown(&self, frame: usize, at: f64) -> Option<ShownCounters> {
		self.inner.lock().finish(frame, at)
	}

	/// Leaves frame `frame` out of the measurements: nothing tells whether
	/// it was shown.
	#[cfg(target_os = "macos")]
	pub(crate) fn forget(&self, frame: usize) {
		self.inner.lock().pending.retain(|p| p.0 != frame);
	}
}

impl Measurements {
	fn finish(&mut self, frame: usize, shown: f64) -> Option<ShownCounters> {
		let i = self.pending.iter().position(|p| p.0 == frame)?;
		let (_, acquired, hz, generation) = self.pending.remove(i)?;
		let mut counters = None;
		for capture in self.captures.iter_mut().filter(|c| c.id <= generation) {
			if shown == 0.0 {
				capture.stats.display_dropped += 1;
				continue;
			}
			let s = &mut capture.stats;
			// Tolerate a 5%-of-period timestamp offset at the scan boundary,
			// as in the trace-based commit-to-glass analysis.
			let latency = ((shown - acquired) * hz - 0.05).ceil() as u32;
			*s.glass_latency.entry(latency).or_default() += 1;
			s.frames_shown += 1;
			let interval =
				capture
					.previous
					.replace((shown, hz, latency))
					.and_then(|(at, old_hz, l)| {
						s.latency_changes += u64::from(l != latency);
						let gap = shown - at;
						if hz != old_hz || !(0.0..0.030_f64.max(4.5 / hz)).contains(&gap) {
							return None;
						}
						let n = (gap * hz).round() as u32;
						if n == 0 {
							return None;
						}
						s.refreshes += u64::from(n);
						s.shown_intervals[(n.min(3) - 1) as usize] += 1;
						Some(gap * 1000.0)
					});
			if capture.profile {
				counters = Some((interval, latency));
			}
		}
		counters
	}
}

/// One measurement interval; dropping it stops its collection.
#[derive(Debug)]
pub struct DisplayCapture {
	monitor: DisplayMonitor,
	id:      u64,
}

impl DisplayCapture {
	/// The window ([`DisplayMonitor::id`]) this capture collects from.
	pub fn layer(&self) -> usize {
		self.monitor.id()
	}

	/// The shown frames' statistics as of this call.
	pub fn stats(&self) -> DisplayStats {
		self
			.monitor
			.inner
			.lock()
			.captures
			.iter()
			.find(|c| c.id == self.id)
			.expect("a live capture is registered")
			.stats
			.clone()
	}
}

impl Drop for DisplayCapture {
	fn drop(&mut self) {
		self
			.monitor
			.inner
			.lock()
			.captures
			.retain(|c| c.id != self.id);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn two_of_three_at_three_refreshes_to_glass() {
		let monitor = DisplayMonitor::new(false);
		monitor.set_refresh_hz(165.0);
		let capture = monitor.capture(false);
		for tick in (0..=300).filter(|tick| tick % 3 != 2) {
			let v = f64::from(tick) / 165.0;
			monitor.acquired(1, v + 0.001);
			monitor.shown(1, v + 3.0 / 165.0);
		}
		let stats = capture.stats();
		assert_eq!(stats.frames_shown, 201);
		assert_eq!(stats.refreshes, 300);
		assert_eq!(stats.shown_intervals, [100, 100, 0]);
		assert_eq!(stats.glass_latency, BTreeMap::from([(3, 201)]));
		assert_eq!(stats.latency_changes, 0);
	}

	#[test]
	fn in_flight_frames_and_drops_do_not_shift_the_pairs() {
		let monitor = DisplayMonitor::new(false);
		monitor.set_refresh_hz(100.0);
		let old = monitor.capture(false);
		monitor.acquired(1, 0.001);
		let fresh = monitor.capture(false);
		monitor.acquired(2, 0.011);
		monitor.shown(1, 0.020); // Before the new collection.
		monitor.acquired(3, 0.021);
		monitor.shown(3, 0.0); // Returned before the older one.
		monitor.shown(2, 0.040);
		monitor.acquired(4, 0.041);
		monitor.shown(4, 0.060);
		assert_eq!(old.stats().frames_shown, 3);
		let stats = fresh.stats();
		assert_eq!(stats.display_dropped, 1);
		assert_eq!(stats.frames_shown, 2);
		assert_eq!(stats.glass_latency, BTreeMap::from([(2, 1), (3, 1)]));
		assert_eq!(stats.latency_changes, 1);
		assert_eq!(stats.shown_intervals, [0, 1, 0]);
	}
}
