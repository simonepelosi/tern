//! A pen or touch contact holding the window, by the app's title bar or by a
//! bottom corner. The system's move and size loops follow the mouse, which a
//! contact handled as `WM_POINTER*` messages never becomes, so the host has
//! the window follow the contact itself. Here is the geometry, all in screen
//! px; `window` reads the contacts and places the window.

use windows_sys::Win32::Foundation::{POINT, RECT};

/// How far a contact goes from where it landed, in points, before the window
/// follows it: up to here it taps.
pub const SLOP: f64 = 10.0;

/// How far a bottom corner reaches into the client area for a finger, in
/// points; outward it takes in the frame. Fingers aiming for a corner land up
/// to 21 px inside it at scale 1, or on the border beside it, where the system
/// sizes one way only.
pub const CORNER: f64 = 24.0;

/// How long a contact may rest on a corner and still tap what is there, in
/// seconds: the document takes a longer press for a hold, which clicks nothing.
pub const TAP: f64 = 0.5;

/// A corner a finger sizes the window by. The top ones belong to what the
/// app's title bar has there (its close button).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
	/// The right edge stays where it is.
	BottomLeft,
	/// The left edge stays where it is.
	BottomRight,
}

/// The bottom corner of `client` that `at` is on: within `band` of both edges,
/// or past them on the window's frame.
pub const fn corner_at(at: POINT, client: RECT, band: i32) -> Option<Corner> {
	if at.y < client.bottom - band {
		None
	} else if at.x < client.left + band {
		Some(Corner::BottomLeft)
	} else if at.x >= client.right - band {
		Some(Corner::BottomRight)
	} else {
		None
	}
}

/// The contact holding the window.
#[derive(Clone, Copy)]
pub struct Grip {
	/// Its pointer id.
	pub id:     u32,
	/// When it landed, in seconds.
	pub since:  f64,
	/// Where it was as the window had [`Self::frame`].
	pub from:   POINT,
	/// The window's outer rect then.
	pub frame:  RECT,
	/// The work area of the display it landed on.
	pub work:   RECT,
	/// The corner it sizes the window by; `None` moves the window.
	pub corner: Option<Corner>,
	/// The window is maximized, until it restores under the contact.
	pub zoomed: bool,
	/// It went further than [`SLOP`]: the window follows it.
	pub moving: bool,
}

/// `at`, or the point of `work`, the work area of the display it is on, above
/// it: the system's loops confine the mouse there too, else the title bar would
/// end up behind the taskbar, out of reach of the next touch.
pub fn confine(at: POINT, work: RECT) -> POINT {
	POINT { x: at.x, y: at.y.min(work.bottom - 1) }
}

impl Grip {
	/// Whether it lifts at `now` having tapped what the app has in its `client`
	/// area: it landed there, on a corner, within [`TAP`], and neither it nor
	/// anything else moved the window, now at `frame`.
	pub fn tapped(&self, now: f64, frame: RECT, client: RECT) -> bool {
		let POINT { x, y } = self.from;
		self.corner.is_some()
			&& !self.moving
			&& now - self.since < TAP
			&& edges(frame) == edges(self.frame)
			&& (client.left..client.right).contains(&x)
			&& (client.top..client.bottom).contains(&y)
	}

	/// Whether the contact at `at` is more than `slop` from where it landed.
	pub fn drags(&self, at: POINT, slop: f64) -> bool {
		f64::from(at.x - self.from.x).hypot(f64::from(at.y - self.from.y)) > slop
	}

	/// The window's rect with the contact at `at`: moved as far as the contact,
	/// its title bar kept below the top of `work`, the work area there, or with
	/// the held corner moved that far and the opposite one staying, no smaller
	/// than `least` (width and height).
	pub fn frame_at(&self, at: POINT, work: RECT, least: (i32, i32)) -> RECT {
		let (dx, dy) = (at.x - self.from.x, at.y - self.from.y);
		let RECT { left, top, right, bottom } = self.frame;
		let Some(corner) = self.corner else {
			let moved = (top + dy).max(work.top);
			return RECT {
				left:   left + dx,
				top:    moved,
				right:  right + dx,
				bottom: moved + bottom - top,
			};
		};
		let bottom = (bottom + dy).max(top + least.1);
		match corner {
			Corner::BottomLeft => RECT { left: (left + dx).min(right - least.0), top, right, bottom },
			Corner::BottomRight => RECT { left, top, right: (right + dx).max(left + least.0), bottom },
		}
	}

	/// The grip on the maximized window restored to the size of `normal` under
	/// the contact at `at`: as far below its top edge as the contact landed on
	/// the maximized one, and at the same share of its width.
	pub const fn restored(&self, at: POINT, normal: RECT) -> Self {
		let (width, height) = (normal.right - normal.left, normal.bottom - normal.top);
		let share = (self.from.x - self.frame.left) * width / (self.frame.right - self.frame.left);
		let left = at.x - share;
		// A maximized window's own top edge is a border's thickness off screen.
		let top = at.y - (self.from.y - self.work.top);
		Self {
			from: at,
			frame: RECT { left, top, right: left + width, bottom: top + height },
			zoomed: false,
			..*self
		}
	}
}

/// The left, top, right and bottom of `rect`.
const fn edges(rect: RECT) -> [i32; 4] {
	[rect.left, rect.top, rect.right, rect.bottom]
}

#[cfg(test)]
mod tests {
	use super::*;

	const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1152 };
	const FRAME: RECT = RECT { left: 400, top: 200, right: 1400, bottom: 900 };
	const LEAST: (i32, i32) = (496, 368);

	fn at(x: i32, y: i32) -> POINT {
		POINT { x, y }
	}

	fn grip(from: POINT, frame: RECT, corner: Option<Corner>) -> Grip {
		Grip { id: 1, since: 7.0, from, frame, work: WORK, corner, zoomed: false, moving: true }
	}

	#[test]
	fn only_the_bottom_corners_hold_the_window_and_only_within_the_band() {
		let corner = |x, y| corner_at(at(x, y), FRAME, 20);
		assert_eq!(corner(419, 880), Some(Corner::BottomLeft));
		assert_eq!(corner(1380, 880), Some(Corner::BottomRight));
		assert_eq!(corner(393, 907), Some(Corner::BottomLeft), "on the frame around it");
		assert_eq!(corner(1407, 907), Some(Corner::BottomRight), "on the frame around it");
		assert_eq!(corner(420, 899), None, "along the bottom edge");
		assert_eq!(corner(1379, 899), None, "along the bottom edge");
		assert_eq!(corner(1399, 879), None, "along the right edge");
		assert_eq!(corner(1399, 200), None, "the close button's corner");
	}

	#[test]
	fn a_corner_stops_at_the_least_size_and_grows_again_only_from_there() {
		let grip = grip(at(1395, 895), FRAME, Some(Corner::BottomRight));
		assert_eq!(edges(grip.frame_at(at(1295, 845), WORK, LEAST)), [400, 200, 1300, 850]);
		assert_eq!(edges(grip.frame_at(at(500, 210), WORK, LEAST)), [400, 200, 896, 568]);
		// Back towards the corner it left behind: still the least size.
		assert_eq!(edges(grip.frame_at(at(880, 550), WORK, LEAST)), [400, 200, 896, 568]);
	}

	#[test]
	fn a_finger_lifting_from_a_corner_tapped_what_the_app_has_there() {
		let client = RECT { left: 408, top: 200, right: 1392, bottom: 892 };
		let landed = |from, corner| Grip { moving: false, ..grip(from, FRAME, corner) };
		let right = landed(at(1380, 880), Some(Corner::BottomRight));
		assert!(right.tapped(7.1, FRAME, client));
		assert!(landed(at(408, 891), Some(Corner::BottomLeft)).tapped(7.1, FRAME, client));
		let sized = Grip { moving: true, ..right };
		assert!(!sized.tapped(7.1, FRAME, client), "it sized the window");
		assert!(!right.tapped(7.6, FRAME, client), "it rested there");
		let zoomed = RECT { left: -8, top: -8, right: 1928, bottom: 1160 };
		assert!(!right.tapped(7.1, zoomed, client), "a shortcut maximized the window");
		let frame = landed(at(1392, 880), Some(Corner::BottomRight));
		assert!(!frame.tapped(7.1, FRAME, client), "on the frame");
		assert!(!landed(at(900, 220), None).tapped(7.1, FRAME, client), "the app heard that press");
	}

	#[test]
	fn the_left_corner_leaves_the_right_edge_where_it_is() {
		let grip = grip(at(405, 895), FRAME, Some(Corner::BottomLeft));
		assert_eq!(edges(grip.frame_at(at(305, 945), WORK, LEAST)), [300, 200, 1400, 950]);
		assert_eq!(edges(grip.frame_at(at(1390, 895), WORK, LEAST)), [904, 200, 1400, 900]);
	}

	#[test]
	fn a_moved_window_keeps_its_size_and_its_title_bar_on_the_work_area() {
		let grip = grip(at(900, 220), FRAME, None);
		assert_eq!(edges(grip.frame_at(at(800, 320), WORK, LEAST)), [300, 300, 1300, 1000]);
		assert_eq!(edges(grip.frame_at(at(900, 5), WORK, LEAST)), [400, 0, 1400, 700]);
		let taskbar = confine(at(900, 1190), WORK);
		assert_eq!(edges(grip.frame_at(taskbar, WORK, LEAST)), [400, 1131, 1400, 1831]);
	}

	/// A pen tablet spans all displays, so a pen takes the window to one above
	/// or below.
	#[test]
	fn a_pen_takes_the_window_to_the_display_above() {
		let above = RECT { left: 0, top: -1080, right: 1920, bottom: -48 };
		let grip = grip(at(900, 220), FRAME, None);
		let there = confine(at(900, -500), above);
		assert_eq!(edges(grip.frame_at(there, above, LEAST)), [400, -520, 1400, 180]);
		let taskbar = confine(at(900, -10), above);
		assert_eq!(edges(grip.frame_at(taskbar, above, LEAST)), [400, -69, 1400, 631]);
	}

	#[test]
	fn a_maximized_window_restores_under_the_contact() {
		let zoomed = RECT { left: -8, top: -8, right: 1928, bottom: 1160 };
		for x in [5, 960, 1915] {
			let grip = Grip { zoomed: true, ..grip(at(x, 25), zoomed, None) };
			let restored = grip.restored(at(x, 60), FRAME);
			assert!(!restored.zoomed);
			let [left, top, right, bottom] = edges(restored.frame);
			assert_eq!((right - left, bottom - top), (1000, 700));
			assert!((left..right).contains(&x), "{x} is on {left}..{right}");
			assert_eq!(60 - top, 25, "as far below the top edge as it landed");
			// It moves on from there.
			assert_eq!(restored.frame_at(at(x + 10, 70), WORK, LEAST).left, left + 10);
		}
	}
}
