//! Anchored overlay placement within rectangular bounds.

use crate::gfx::{Rect, Size, Vec2};

/// The side of its anchor a panel opens on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
	/// Under the anchor.
	Below,
	/// Over the anchor.
	Above,
	/// Past the anchor's left edge (a submenu with no room on the right).
	Left,
	/// Past the anchor's right edge (a submenu).
	Right,
}

impl Side {
	/// The side across the anchor.
	#[must_use]
	pub const fn opposite(self) -> Self {
		match self {
			Self::Below => Self::Above,
			Self::Above => Self::Below,
			Self::Left => Self::Right,
			Self::Right => Self::Left,
		}
	}

	/// Whether the panel opens beside the anchor rather than over or under
	/// it.
	pub const fn is_horizontal(self) -> bool {
		matches!(self, Self::Left | Self::Right)
	}
}

/// A panel's place (viewport px).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
	/// Left edge.
	pub x:     f32,
	/// Top edge.
	pub y:     f32,
	/// The most height it may take (its `max-height`; the panel scrolls
	/// beyond it).
	pub max_h: f32,
	/// The side it opened on.
	pub side:  Side,
}

impl Placement {
	/// Its top-left corner in the coordinates of an element whose viewport
	/// rect is `parent` and which is drawn at `zoom` (absolute positioning
	/// inside the column).
	pub fn local(&self, parent: Rect, zoom: f32) -> Vec2 {
		let z = if zoom > 0.0 { zoom } else { 1.0 };
		((Vec2::new(self.x, self.y) - parent.origin()) / z).round()
	}
}

/// Places a panel of natural `size` (`[width, height]`) `gap` px from
/// `anchor`, inside `bounds` less `margin` on every side, preferring
/// `prefer`.
///
/// The preferred side wins when the whole panel fits there; otherwise the
/// side with more room does. The panel's height is capped to the room on its
/// side, and it is shifted horizontally to stay inside (left-aligned with
/// the anchor when it can be). A panel wider than the bounds starts at their
/// left edge.
pub fn place(
	anchor: Rect,
	size: Size,
	bounds: Rect,
	gap: f32,
	margin: f32,
	prefer: Side,
) -> Placement {
	if prefer.is_horizontal() {
		return beside(anchor, size, bounds, gap, margin, prefer, None);
	}
	let Size { w, h } = size;
	let ym = margin.min(bounds.h / 2.0);
	let top = bounds.y + ym;
	// Bounds shorter than both margins leave no room, which rounding can turn
	// into a bottom above the top.
	let bottom = (bounds.bottom() - ym).max(top);
	let lower = (anchor.bottom() + gap).clamp(top, bottom);
	let upper = (anchor.y - gap).clamp(top, bottom);
	let below = bottom - lower;
	let above = upper - top;
	let side = match prefer {
		Side::Below if h <= below => Side::Below,
		Side::Above if h <= above => Side::Above,
		_ if below > above => Side::Below,
		_ if above > below => Side::Above,
		_ => prefer,
	};
	let (room, y) = match side {
		Side::Above => (above, upper - h.min(above)),
		_ => (below, lower),
	};
	let xm = margin.min(bounds.w / 2.0);
	let (left, right) = (bounds.x + xm, bounds.right() - xm);
	let x = if w >= right - left {
		left
	} else {
		anchor.x.clamp(left, right - w)
	};
	Placement { x, y, max_h: room, side }
}

/// Chooses a side when neither side fits a fixed-size overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
	/// Keep the preferred side.
	Prefer,
	/// Use the opposite side.
	Flip,
}

/// Places a fixed-size overlay, flipping on overflow and clamping its full box
/// to the bounds.
pub fn place_fixed(
	anchor: Rect,
	size: Size,
	bounds: Rect,
	gap: f32,
	margin: f32,
	prefer: Side,
	overflow: Overflow,
) -> Placement {
	if prefer.is_horizontal() {
		return beside(anchor, size, bounds, gap, margin, prefer, Some(overflow));
	}
	let xm = margin.min(bounds.w / 2.0);
	let ym = margin.min(bounds.h / 2.0);
	let below = bounds.bottom() - ym - anchor.bottom() - gap;
	let above = anchor.y - gap - bounds.y - ym;
	let (first, second) = if prefer == Side::Above {
		(above, below)
	} else {
		(below, above)
	};
	let keep = size.h <= first || (size.h > second && overflow == Overflow::Prefer);
	let side = if keep { prefer } else { prefer.opposite() };
	let x = anchor
		.x
		.clamp(bounds.x + xm, (bounds.right() - xm - size.w).max(bounds.x + xm));
	let (y, room) = if side == Side::Above {
		(anchor.y - gap - size.h, above)
	} else {
		(anchor.bottom() + gap, below)
	};
	let y = y.clamp(bounds.y + ym, (bounds.bottom() - ym - size.h).max(bounds.y + ym));
	Placement { x, y, max_h: room.max(0.0), side }
}

/// [`place`] (`overflow: None`: the roomier side when the preferred one is
/// short, the height capped to the bounds) and [`place_fixed`] (flip or keep
/// on overflow) for a panel opening `gap` px past the anchor's left or right
/// edge, top-aligned with it. Both clamp the whole box inside `bounds` less
/// `margin`; a panel wider than the room starts at their left edge.
fn beside(
	anchor: Rect,
	size: Size,
	bounds: Rect,
	gap: f32,
	margin: f32,
	prefer: Side,
	overflow: Option<Overflow>,
) -> Placement {
	let xm = margin.min(bounds.w / 2.0);
	let ym = margin.min(bounds.h / 2.0);
	let (lo, hi) = (bounds.x + xm, bounds.right() - xm);
	let (top, bottom) = (bounds.y + ym, bounds.bottom() - ym);
	let right = hi - anchor.right() - gap;
	let left = anchor.x - gap - lo;
	let (first, second) = if prefer == Side::Left {
		(left, right)
	} else {
		(right, left)
	};
	let keep = match overflow {
		Some(overflow) => size.w <= first || (size.w > second && overflow == Overflow::Prefer),
		None => size.w <= first || first >= second,
	};
	let side = if keep { prefer } else { prefer.opposite() };
	let x = if side == Side::Left {
		anchor.x - gap - size.w
	} else {
		anchor.right() + gap
	};
	let x = x.clamp(lo, (hi - size.w).max(lo));
	let room = (bottom - top).max(0.0);
	let h = if overflow.is_some() {
		size.h
	} else {
		size.h.min(room)
	};
	let y = anchor.y.clamp(top, (bottom - h).max(top));
	Placement { x, y, max_h: (bottom - y).max(0.0), side }
}

#[cfg(test)]
mod tests {
	use super::{Overflow, Placement, Side, place, place_fixed};
	use crate::gfx::{Rect, Size, Vec2};

	/// A 400×600 pane at (100, 50).
	const PANE: Rect = Rect::new(100.0, 50.0, 400.0, 600.0);

	/// A caret rect at (`x`, `y`).
	const fn caret(x: f32, y: f32) -> Rect {
		Rect::new(x, y, 0.0, 20.0)
	}

	#[test]
	fn opens_on_the_preferred_side_when_it_fits() {
		let p = place(caret(150.0, 100.0), Size::new(250.0, 300.0), PANE, 6.0, 8.0, Side::Below);
		assert_eq!(p, Placement { x: 150.0, y: 126.0, max_h: 516.0, side: Side::Below });
		let p = place(caret(150.0, 500.0), Size::new(250.0, 300.0), PANE, 6.0, 8.0, Side::Above);
		assert_eq!(p.side, Side::Above);
		assert_eq!(p.y + 300.0, 494.0, "it ends `gap` above the anchor");
	}

	#[test]
	fn flips_when_the_preferred_side_is_too_short() {
		// Near the pane's bottom: 104 px below, 436 above.
		let p = place(caret(150.0, 510.0), Size::new(250.0, 300.0), PANE, 6.0, 8.0, Side::Below);
		assert_eq!(p.side, Side::Above);
		assert_eq!(p.y, 510.0 - 6.0 - 300.0);
		assert!(p.y >= PANE.y + 8.0);
	}

	#[test]
	fn bounds_shorter_than_the_margins_leave_no_room() {
		let bounds = Rect::new(0.0, 1000.0, 400.0, 0.3);
		let anchor = Rect::new(10.0, 1000.0, 20.0, 20.0);
		for side in [Side::Below, Side::Above] {
			let p = place(anchor, Size::new(100.0, 100.0), bounds, 4.0, 8.0, side);
			assert_eq!(p.max_h, 0.0);
			assert!(p.y >= bounds.y && p.y <= bounds.bottom(), "{p:?}");
		}
	}

	#[test]
	fn caps_its_height_when_no_side_fits() {
		let p = place(caret(150.0, 300.0), Size::new(250.0, 1000.0), PANE, 6.0, 8.0, Side::Below);
		assert_eq!(p.side, Side::Below, "the larger side");
		assert_eq!(p.max_h, PANE.bottom() - 8.0 - (320.0 + 6.0));
		assert!(p.y + p.max_h <= PANE.bottom() - 8.0);
	}

	#[test]
	fn shifts_to_stay_inside() {
		let p = place(caret(480.0, 100.0), Size::new(250.0, 100.0), PANE, 6.0, 8.0, Side::Below);
		assert_eq!(p.x + 250.0, PANE.right() - 8.0);
		let p = place(caret(90.0, 100.0), Size::new(250.0, 100.0), PANE, 6.0, 8.0, Side::Below);
		assert_eq!(p.x, PANE.x + 8.0);
		let p = place(caret(300.0, 100.0), Size::new(900.0, 100.0), PANE, 6.0, 8.0, Side::Below);
		assert_eq!(p.x, PANE.x + 8.0, "wider than the pane: its left edge");
	}

	#[test]
	fn local_coordinates_undo_the_zoom() {
		let p = Placement { x: 210.0, y: 330.0, max_h: 100.0, side: Side::Below };
		assert_eq!(p.local(Rect::new(10.0, 30.0, 800.0, 900.0), 2.0), Vec2::new(100.0, 150.0));
	}

	#[test]
	fn surface_layer_placement() {
		let bounds = Rect::new(0.0, 0.0, 800.0, 600.0);
		let at = place(
			Rect::new(40.0, 20.0, 100.0, 17.0),
			Size::new(200.0, 120.0),
			bounds,
			4.0,
			8.0,
			Side::Below,
		);
		assert_eq!(at, Placement { x: 40.0, y: 41.0, max_h: 551.0, side: Side::Below });
		let at = place(
			Rect::new(40.0, 570.0, 2.0, 17.0),
			Size::new(200.0, 120.0),
			bounds,
			4.0,
			8.0,
			Side::Below,
		);
		assert_eq!((at.side, at.y), (Side::Above, 446.0));
		let at = place(
			Rect::new(40.0, 10.0, 100.0, 17.0),
			Size::new(200.0, 120.0),
			bounds,
			4.0,
			8.0,
			Side::Above,
		);
		assert_eq!((at.side, at.y), (Side::Below, 31.0));
		let at = place(
			Rect::new(0.0, 150.0, 10.0, 10.0),
			Size::new(100.0, 400.0),
			Rect::new(0.0, 0.0, 300.0, 300.0),
			4.0,
			8.0,
			Side::Above,
		);
		assert_eq!((at.side, at.max_h, at.y), (Side::Above, 138.0, 8.0));
		let at = place(
			Rect::new(750.0, 20.0, 10.0, 17.0),
			Size::new(200.0, 50.0),
			bounds,
			4.0,
			8.0,
			Side::Below,
		);
		assert_eq!(at.x, 592.0);
		let at = place(
			Rect::new(-30.0, 20.0, 10.0, 17.0),
			Size::new(200.0, 50.0),
			bounds,
			4.0,
			8.0,
			Side::Below,
		);
		assert_eq!(at.x, 8.0);
	}

	#[test]
	fn a_side_panel_opens_beside_flips_without_room_and_stays_on_screen() {
		let bounds = Rect::new(0.0, 0.0, 800.0, 600.0);
		let size = Size::new(200.0, 300.0);
		// Room on the right: past its edge, overlapping by a negative gap,
		// top-aligned.
		let row = Rect::new(100.0, 40.0, 180.0, 24.0);
		let at = place_fixed(row, size, bounds, -4.0, 8.0, Side::Right, Overflow::Flip);
		assert_eq!((at.side, at.x, at.y), (Side::Right, 276.0, 40.0));
		// None on the right: the left, mirrored.
		let row = Rect::new(500.0, 400.0, 180.0, 24.0);
		let at = place_fixed(row, size, bounds, -4.0, 8.0, Side::Right, Overflow::Flip);
		assert_eq!((at.side, at.x), (Side::Left, 304.0));
		assert_eq!(at.y, 292.0, "clamped up so the whole box shows");
		// Kept on its side when told, clamped inside the bounds.
		let at = place_fixed(row, size, bounds, -4.0, 8.0, Side::Right, Overflow::Prefer);
		assert_eq!((at.side, at.x), (Side::Left, 304.0), "the left fits, so it flips");
		let wide = Size::new(700.0, 40.0);
		let at = place_fixed(row, wide, bounds, 0.0, 8.0, Side::Right, Overflow::Prefer);
		assert_eq!((at.side, at.x), (Side::Right, 92.0), "neither fits: kept, clamped");
		// The fitting placer picks the roomier side and caps the height.
		let at = place(row, Size::new(200.0, 900.0), bounds, 0.0, 8.0, Side::Right);
		assert_eq!((at.side, at.y, at.max_h), (Side::Left, 8.0, 584.0));
		assert_eq!(Side::Left.opposite(), Side::Right);
	}
}
