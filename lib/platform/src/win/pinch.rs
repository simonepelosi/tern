//! The phases of a touchpad pinch. Windows reports the gesture as if by hand:
//! a Ctrl key goes down, the wheel turns one notch a step, and the key comes
//! up as the fingers lift. Here those steps become one gesture, as pinches are
//! on other hosts. Platform-independent so it is tested on every host; telling
//! the steps from a mouse's Ctrl+wheel is the Windows host's.

use crate::{Event, ScrollPhase, Vec2, conventions};

/// How long after a pinch's last step, in ms, to ask whether it is over
/// ([`Pinch::paused`]): the key's release says so sooner, but only to the
/// window with the keyboard, not to another one under the pointer. Longer than
/// steps are apart at an ordinary pace (up to 170 ms), since the key reads as
/// up all along while an elevated window has the keyboard.
pub const PAUSE_MS: u32 = 250;

/// The touchpad pinch under way over a window.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pinch {
	/// Where its last step was; `None` while there is no pinch.
	at: Option<Vec2>,
}

impl Pinch {
	/// Whether a step came since the last end.
	pub const fn under_way(self) -> bool {
		self.at.is_some()
	}

	/// A step of `notches` at `pos`. The first one also begins the pinch, by
	/// an event that scales nothing: listeners count every phase's scale.
	pub fn step(&mut self, pos: Vec2, notches: f64) -> impl Iterator<Item = Event> + use<> {
		let magnify = |delta, phase| Event::Magnify { pos, delta, phase };
		let began = self
			.at
			.replace(pos)
			.is_none()
			.then(|| magnify(0.0, ScrollPhase::Began));
		let delta = conventions::pinch_magnification(notches);
		began
			.into_iter()
			.chain([magnify(delta, ScrollPhase::Changed)])
	}

	/// The fingers lifted, or a press or another window took over: what ends
	/// the pinch, if one is under way.
	pub fn end(&mut self) -> Option<Event> {
		let pos = self.at.take()?;
		Some(Event::Magnify { pos, delta: 0.0, phase: ScrollPhase::Ended })
	}

	/// No step came for [`PAUSE_MS`]: ends the pinch unless its key is still
	/// down (`ctrl`), as it stays under slow fingers.
	pub fn paused(&mut self, ctrl: bool) -> Option<Event> {
		if ctrl { None } else { self.end() }
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The phase and scale of each of `events`.
	fn phases(events: impl IntoIterator<Item = Event>) -> Vec<(ScrollPhase, f64)> {
		events
			.into_iter()
			.map(|event| match event {
				Event::Magnify { delta, phase, .. } => (phase, 1.0 + delta),
				other => panic!("not a pinch: {other:?}"),
			})
			.collect()
	}

	#[test]
	fn a_pinch_begins_and_ends_once_and_only_its_steps_scale() {
		let mut pinch = Pinch::default();
		let mut told = Vec::new();
		for notches in [1.0, 1.0, -1.0, -1.0] {
			told.extend(phases(pinch.step(Vec2::ZERO, notches)));
		}
		told.extend(phases(pinch.end()));
		told.extend(phases(pinch.end()));
		let (order, scales): (Vec<_>, Vec<_>) = told.into_iter().unzip();
		assert_eq!(order, [
			ScrollPhase::Began,
			ScrollPhase::Changed,
			ScrollPhase::Changed,
			ScrollPhase::Changed,
			ScrollPhase::Changed,
			ScrollPhase::Ended,
		]);
		assert_eq!((scales[0], scales[5]), (1.0, 1.0));
		assert!(scales[1] > 1.0 && scales[3] < 1.0);
		let total: f64 = scales.iter().product();
		assert!((total - 1.0).abs() < 1e-12, "opposite travel undoes the zoom: {total}");
	}

	#[test]
	fn a_pause_ends_a_pinch_only_once_its_key_is_up() {
		let mut pinch = Pinch::default();
		assert_eq!(phases(pinch.paused(false)), [], "no pinch to end");
		assert_eq!(pinch.step(Vec2::ZERO, 1.0).count(), 2);
		assert_eq!(phases(pinch.paused(true)), [], "slow fingers");
		assert_eq!(pinch.step(Vec2::ZERO, 1.0).count(), 1, "still the same pinch");
		assert_eq!(phases(pinch.paused(false)), [(ScrollPhase::Ended, 1.0)]);
		assert_eq!(pinch.step(Vec2::ZERO, 1.0).count(), 2, "another one begins");
	}

	#[test]
	fn a_pinch_ends_where_its_last_step_was() {
		let mut pinch = Pinch::default();
		for x in [10.0, 30.0] {
			pinch.step(Vec2::new(x, 40.0), 1.0).for_each(drop);
		}
		assert!(matches!(pinch.end(), Some(Event::Magnify { pos, .. }) if pos.x == 30.0));
	}
}
