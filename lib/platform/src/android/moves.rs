//! How long a frame waits for the finger it follows.
//!
//! Android hands a finger's moves to the activity's Java thread once per
//! vsync, and that thread passes them on to the one drawing frames. The
//! drawing thread wakes for the same vsync: starting right away, it draws
//! every frame a millisecond too early, with the finger where it was a
//! refresh ago.

use std::cell::Cell;

/// How long after its vsync a frame that something else asked for draws
/// without them (seconds). On a Pixel 10 Pro 98% come by then.
const LATEST: f64 = 0.005;
/// The same as a share of the refresh, for displays past 120 Hz. The looper
/// waits whole milliseconds: this leaves it one before the next vsync.
const SHARE: f64 = 0.6;
/// How many refreshes without a move mean that the finger rests. A touch
/// screen can report less often than the display refreshes.
const REST: f64 = 2.0;

/// The moves of the fingers on screen. All times are seconds on the host
/// clock.
#[derive(Default)]
pub struct Moves {
	/// When the newest was read, until the last finger lifts.
	read: Cell<Option<f64>>,
}

impl Moves {
	/// A move was read at `now`.
	pub fn moved(&self, now: f64) {
		self.read.set(Some(now));
	}

	/// The last finger lifted.
	pub fn ended(&self) {
		self.read.set(None);
	}

	/// How much longer than `now` the frame of the vsync at `vsync` waits for
	/// that vsync's moves; `None` when they are read, none come, or it waited
	/// long enough. Unless the frame is `asked` for already, the moves are what
	/// will ask for it: it has the whole refresh.
	///
	/// A resting finger sends no moves, so nothing waits for it. That goes by
	/// the age of the last one: the next vsync tends to come before a wait for
	/// the whole refresh runs out.
	pub fn wait(&self, vsync: f64, period: f64, asked: bool, now: f64) -> Option<f64> {
		self
			.read
			.get()
			.filter(|&read| read < vsync && read >= vsync - REST * period)?;
		let most = if asked {
			LATEST.min(SHARE * period)
		} else {
			period
		};
		let left = vsync + most - now;
		(left > 0.0).then_some(left)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const PERIOD: f64 = 1.0 / 120.0;

	#[test]
	fn a_frame_waits_for_the_moves_of_its_own_vsync() {
		let moves = Moves::default();
		assert_eq!(moves.wait(0.0, PERIOD, false, 0.0), None, "nothing moves");
		// Read just after the vsync before, or just before this one: either
		// way it says where the finger was a refresh ago.
		for read in [0.0004, PERIOD - 0.0001] {
			moves.moved(read);
			assert!(moves.wait(PERIOD, PERIOD, true, PERIOD).is_some());
		}
		moves.moved(PERIOD + 0.0005);
		assert_eq!(moves.wait(PERIOD, PERIOD, true, PERIOD + 0.0006), None);
	}

	/// The Java thread can take several milliseconds. Dropping the vsync by
	/// then would skip a refresh: the late move asks for the frame.
	#[test]
	fn only_a_frame_something_else_asked_for_goes_without_a_late_move() {
		let moves = Moves::default();
		moves.moved(0.0005);
		let late = PERIOD + LATEST + 0.0001;
		assert!(moves.wait(PERIOD, PERIOD, false, late).is_some(), "nothing else to draw");
		assert_eq!(moves.wait(PERIOD, PERIOD, true, late), None, "an animation goes on");
	}

	/// The looper asks again with each new vsync, which replaces the one held
	/// before its wait ran out.
	#[test]
	fn a_resting_finger_holds_up_nothing_at_any_refresh_rate() {
		for hz in [60.0, 90.0, 120.0, 165.0, 240.0] {
			let period = 1.0 / hz;
			for asked in [false, true] {
				let moves = Moves::default();
				moves.moved(0.0005);
				let held = (1..=20)
					.map(|n| f64::from(n) * period)
					.filter(|&vsync| moves.wait(vsync, period, asked, vsync + 0.0002).is_some())
					.count();
				assert_eq!(held, 2, "vsyncs held at {hz} Hz, asked for: {asked}");
				moves.moved(period * 20.5);
				assert!(
					moves
						.wait(period * 21.0, period, asked, period * 21.0)
						.is_some(),
					"it moves again"
				);
				moves.ended();
				assert_eq!(moves.wait(period * 21.0, period, asked, period * 21.0), None);
			}
		}
	}

	/// Whole milliseconds, rounded up, must still end before the next vsync:
	/// it would replace the frame an animation asked for.
	#[test]
	fn a_frame_asked_for_draws_within_its_refresh() {
		for hz in [60.0, 90.0, 120.0, 165.0, 240.0] {
			let period = 1.0 / hz;
			let moves = Moves::default();
			moves.moved(0.0001);
			for woken in [0.0, 0.0001, 0.0007, 0.0014] {
				let left = moves
					.wait(period, period, true, period + woken)
					.expect("the move is due");
				let drawn = woken + (left * 1000.0).ceil() / 1000.0;
				assert!(drawn < period, "drawn {drawn} after a vsync at {hz} Hz");
			}
		}
	}
}
