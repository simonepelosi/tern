//! The Windows on-screen keyboard's rules: which taps ask for it, what it
//! leaves of a window in full screen, and where a window Windows moved clear
//! of it goes back to.
//!
//! Windows brings it up by itself for a tap inside the element with the keys,
//! as UI Automation tells it, which a text box typing through a hidden field
//! is not. As it comes, Windows moves and shrinks most windows clear of it,
//! but not one in full screen; as it goes, it puts them back.
//! Platform-independent so it is tested on every host; the calls are
//! `input_pane`'s.

use crate::PointerType;

/// Whether a tap of `tapped` brings the keyboard up: a finger's, with the
/// keys going to a text field of the window (`typing`). `pressed` is what
/// pressed in the window last: an app reports a finger's tap for a menu row
/// that hands the keys back to a field too
/// (`stencil_ui::Document::raise_keyboard`), though a mouse may have picked
/// it.
pub fn wanted(tapped: PointerType, pressed: PointerType, typing: bool) -> bool {
	typing && tapped == PointerType::Touch && pressed == PointerType::Touch
}

/// A rectangle in screen px: left, top, right, bottom.
pub type Sides = [i32; 4];

/// Where the keyboard is as the `wParam` and `lParam` of a message; zeros while
/// it is away.
pub const fn packed(keyboard: Option<Sides>) -> (usize, isize) {
	const fn pair(low: i32, high: i32) -> u64 {
		low as u32 as u64 | (high as u32 as u64) << 32
	}
	match keyboard {
		Some([left, top, right, bottom]) => (pair(left, top) as usize, pair(right, bottom) as isize),
		None => (0, 0),
	}
}

/// What [`packed`] put into a message.
pub const fn unpacked(wparam: usize, lparam: isize) -> Option<Sides> {
	let (from, to) = (wparam as u64, lparam as u64);
	if from == 0 && to == 0 {
		return None;
	}
	Some([from as i32, (from >> 32) as i32, to as i32, (to >> 32) as i32])
}

/// How much of the height of a full-screen `window` a `keyboard` docked across
/// it leaves, in px. A floating one takes none.
pub const fn room(window: Sides, keyboard: Option<Sides>) -> i32 {
	let [left, top, right, bottom] = window;
	match keyboard {
		Some([from, edge, to, _]) if from <= left && right <= to && top < edge && edge < bottom => {
			edge - top
		},
		_ => bottom - top,
	}
}

/// How far above the keyboard Windows leaves the foot of a window it moved
/// clear, at most, in px: 1 at scale 1.
const GAP: i32 = 4;

/// Whether the window at `frame`, the foot of its client area at `foot`, ends
/// on `keyboard`, or under it, as one too low to shrink clear of it does.
pub const fn ends_on(frame: Sides, foot: i32, keyboard: Sides) -> bool {
	let [left, top, right, _] = frame;
	let [from, edge, to, bottom] = keyboard;
	from < right && left < to && top < bottom && foot + GAP >= edge
}

/// The position `normal` that Windows keeps for a window it moved from `home`
/// to `now`, with that undone. Its origin is the work area's, not the screen's.
/// `None` where it is not the window's own: maximized or snapped, that keeps
/// the one it had before.
pub fn undone(normal: Sides, now: Sides, home: Sides) -> Option<Sides> {
	let size = |[left, top, right, bottom]: Sides| (right - left, bottom - top);
	(size(normal) == size(now)).then(|| {
		let [left, top, right, bottom] = normal;
		[left, top + home[1] - now[1], right, bottom + home[3] - now[3]]
	})
}

/// Where a window is without the keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Home {
	/// Its frame when Windows last had not moved it.
	was:   Sides,
	/// The frame Windows then gave it.
	moved: Option<Sides>,
}

impl Home {
	/// The window's frame is `now`: where Windows puts it back to as the
	/// keyboard goes, `None` where it is there. `cleared` says whether it
	/// [`ends_on`] the keyboard, asked once of a frame between the same sides
	/// with its foot higher up: one without the keyboard under it is its
	/// user's.
	pub fn of(&mut self, now: Sides, cleared: impl FnOnce() -> bool) -> Option<Sides> {
		if self.moved != Some(now) {
			let [left, _, right, bottom] = self.was;
			let shorter = now[0] == left && now[2] == right && now[3] < bottom;
			if !shorter || !cleared() {
				*self = Self { was: now, moved: None };
				return None;
			}
			self.moved = Some(now);
		}
		Some(self.was)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A window in full screen, the keyboard docked on its display, and where
	/// Windows put another window as that came: shrunk and moved to the
	/// display's top.
	const FULL: Sides = [0, 0, 1920, 1200];
	const DOCKED: Sides = [0, 674, 1920, 1200];
	const HOME: Sides = [312, 184, 1528, 952];
	const CLEARED: Sides = [312, 0, 1528, 681];

	#[test]
	fn only_a_finger_on_a_field_asks() {
		use PointerType::{Mouse, Pen, Touch};
		assert!(wanted(Touch, Touch, true));
		assert!(!wanted(Touch, Touch, false), "no field has the keys");
		assert!(!wanted(Pen, Pen, true));
		assert!(!wanted(Mouse, Mouse, true));
		assert!(!wanted(Touch, Mouse, true), "a mouse picked the menu row");
		assert!(!wanted(Touch, Pen, true), "a pen picked the menu row");
	}

	#[test]
	fn a_keyboard_comes_out_of_its_message_as_it_went_in() {
		for keyboard in [None, Some(DOCKED), Some([-1920, -406, 0, 120])] {
			let (wparam, lparam) = packed(keyboard);
			assert_eq!(unpacked(wparam, lparam), keyboard);
		}
	}

	#[test]
	fn only_a_docked_keyboard_takes_room_from_a_full_screen_window() {
		assert_eq!(room(FULL, None), 1200);
		assert_eq!(room(FULL, Some(DOCKED)), 674);
		assert_eq!(room(FULL, Some([600, 700, 1300, 1000])), 1200, "a floating one");
		assert_eq!(room(FULL, Some([1920, 674, 3840, 1200])), 1200, "on another display");
	}

	#[test]
	fn a_window_ends_on_the_keyboard_it_was_moved_clear_of() {
		assert!(ends_on(CLEARED, 673, DOCKED));
		assert!(ends_on([312, 0, 1528, 768], 760, DOCKED), "too low to shrink any further");
		assert!(!ends_on([312, 0, 1528, 508], 500, DOCKED), "its user made it that short");
		assert!(!ends_on([2000, 0, 3000, 808], 800, DOCKED), "on the display beside");
		assert!(!ends_on([312, 1300, 1528, 2008], 2000, DOCKED), "on the one below");
	}

	#[test]
	fn full_screen_ends_where_the_window_was_without_the_keyboard() {
		// Below a taskbar at the top, 48 px high.
		let normal = [312, -48, 1528, 633];
		assert_eq!(undone(normal, CLEARED, HOME), Some([312, 136, 1528, 904]));
		assert_eq!(undone([100, 100, 900, 700], CLEARED, HOME), None, "snapped since");
	}

	#[test]
	fn a_window_moved_clear_of_the_keyboard_goes_back_home() {
		let mut home = Home::default();
		assert_eq!(home.of(HOME, || unreachable!("not shorter")), None);
		assert_eq!(home.of(CLEARED, || true), Some(HOME));
		assert_eq!(home.of(CLEARED, || unreachable!("asked once")), Some(HOME));
		assert_eq!(home.of(HOME, || unreachable!("not shorter")), None, "Windows put it back");
		assert_eq!(home.of(CLEARED, || true), Some(HOME), "it came again");
	}

	#[test]
	fn a_window_its_user_sized_stays_that_size() {
		let shorter = [312, 184, 1528, 700];
		let mut home = Home::default();
		home.of(HOME, || false);
		assert_eq!(home.of(shorter, || false), None, "there is no keyboard");
		let moved = [312, 165, 1528, 681];
		assert_eq!(home.of(moved, || true), Some(shorter), "it came since");
		assert_eq!(home.of([400, 165, 1616, 681], || true), None, "dragged along it");
	}
}
