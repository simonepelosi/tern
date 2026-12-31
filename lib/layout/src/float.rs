//! Floats (CSS 2.1 §9.5): the floats placed in one block formatting context
//! ([`FloatContext`]) and a box's view of them ([`Floats`]).
//!
//! The root of a block formatting context owns its [`FloatContext`]; block
//! layout hands each in-flow child taking part in it a [`Floats`] at the
//! child's border-box origin ([`crate::Bfc::Parent`]), through which the
//! child places its floats, shortens its line boxes, clears and keeps boxes
//! establishing formatting contexts beside them. Every coordinate a
//! [`Floats`] takes or gives is relative to its box's border box.

use crate::{
	geometry::{Point, Size},
	style::{Clear, Float},
};

/// Below this, lengths count as equal.
const EPSILON: f32 = 1.0 / 128.0;

/// The height a zero-height band counts as: a line or float placed where a
/// float begins sits beside it.
const MIN_BAND: f32 = 1.0 / 64.0;

/// A placed float's margin box, in its context's coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Placed {
	/// A left float (else a right one).
	left: bool,
	/// Left margin edge.
	x0:   f32,
	/// Top margin edge.
	y0:   f32,
	/// Right margin edge.
	x1:   f32,
	/// Bottom margin edge.
	y1:   f32,
}

impl Placed {
	/// Whether the float is beside the band `[y, y + height)`.
	fn beside(&self, y: f32, height: f32) -> bool {
		self.y1 > y && self.y0 < y + height.max(MIN_BAND)
	}
}

/// The floats of one block formatting context, margin boxes in the
/// coordinates of its root's border box.
#[derive(Clone, Debug)]
pub struct FloatContext {
	/// Floats in placement (document) order.
	floats: Vec<Placed>,
	/// The top of the last float placed: no later float goes above it
	/// (CSS 2.1 §9.5.1 rule 5).
	floor:  f32,
	/// Whether a layout read a float since the last [`Floats::mark`].
	read:   bool,
}

impl Default for FloatContext {
	fn default() -> Self {
		Self::new()
	}
}

impl FloatContext {
	/// A context without floats.
	pub const fn new() -> Self {
		Self { floats: Vec::new(), floor: f32::NEG_INFINITY, read: false }
	}

	/// The view of the context's root, whose border box its coordinates are
	/// relative to.
	pub const fn view(&mut self) -> Floats<'_> {
		Floats { context: self, origin: Point::ZERO, reflected: false }
	}
}

/// What a context held when [`Floats::mark`] was taken.
#[derive(Clone, Copy, Debug)]
pub struct FloatMark {
	/// How many floats were placed.
	len:   usize,
	/// [`FloatContext::floor`].
	floor: f32,
	/// [`FloatContext::read`].
	read:  bool,
}

/// A box's view of the floats of the block formatting context it takes
/// part in: positions relative to its border box.
#[derive(Debug)]
pub struct Floats<'a> {
	/// The context.
	context:   &'a mut FloatContext,
	/// The box's border-box origin in the context's coordinates.
	origin:    Point<f32>,
	/// This box's inline axis is opposite to the context root's.
	reflected: bool,
}

impl Floats<'_> {
	/// The view of a box whose border box is at `offset` in this one's.
	pub const fn at(&mut self, offset: Point<f32>) -> Floats<'_> {
		let origin = Point { x: self.inline_at(offset.x), y: self.origin.y + offset.y };
		Floats { context: self.context, origin, reflected: self.reflected }
	}

	/// The same box seen from the other inline edge.
	#[must_use]
	pub const fn reverse_inline(mut self, width: f32) -> Self {
		self.origin.x = self.inline_at(width);
		self.reflected = !self.reflected;
		self
	}

	const fn inline_at(&self, x: f32) -> f32 {
		if self.reflected {
			self.origin.x - x
		} else {
			self.origin.x + x
		}
	}

	const fn inline_edges(&self, left: f32, right: f32) -> (f32, f32) {
		if self.reflected {
			(self.inline_at(right), self.inline_at(left))
		} else {
			(self.inline_at(left), self.inline_at(right))
		}
	}

	const fn clear_side(&self, side: Clear) -> Clear {
		match (self.reflected, side) {
			(true, Clear::Left) => Clear::Right,
			(true, Clear::Right) => Clear::Left,
			(_, side) => side,
		}
	}

	/// Whether no float was placed.
	pub const fn is_empty(&self) -> bool {
		self.context.floats.is_empty()
	}

	/// Whether a float reaches below `y`: content from there down may have
	/// to make room for it.
	pub fn reaches_below(&self, y: f32) -> bool {
		let y = y + self.origin.y;
		self.context.floats.iter().any(|f| f.y1 > y + EPSILON)
	}

	/// The part of `[left, right]` no float takes beside the band
	/// `[top, top + height)`: where a line box or a box establishing a
	/// formatting context fits.
	pub fn band(&mut self, top: f32, height: f32, left: f32, right: f32) -> (f32, f32) {
		let (left, right) = self.inline_edges(left, right);
		let (left, right) = self.band_at(top + self.origin.y, height, left, right);
		if self.reflected {
			(self.origin.x - right, self.origin.x - left)
		} else {
			(left - self.origin.x, right - self.origin.x)
		}
	}

	/// [`Self::band`] in the context's coordinates.
	fn band_at(&mut self, y: f32, height: f32, mut left: f32, mut right: f32) -> (f32, f32) {
		for f in &self.context.floats {
			if !f.beside(y, height) {
				continue;
			}
			self.context.read = true;
			if f.left {
				left = left.max(f.x1);
			} else {
				right = right.min(f.x0);
			}
		}
		(left, right)
	}

	/// The nearest bottom edge below `top` of the floats beside the band
	/// `[top, top + height)`: where the band next widens. `None` when no
	/// float is beside it.
	pub fn next_edge(&mut self, top: f32, height: f32) -> Option<f32> {
		let edge = self.next_edge_at(top + self.origin.y, height)?;
		let local = edge - self.origin.y;
		// Subtracting a distant origin can round the edge back into the
		// float, even to `top` itself. Round up only when the next band
		// would still see this float in the context's coordinates.
		Some(if local + self.origin.y < edge {
			local.next_up()
		} else {
			local
		})
	}

	/// [`Self::next_edge`] in the context's coordinates.
	fn next_edge_at(&mut self, y: f32, height: f32) -> Option<f32> {
		let edge = self
			.context
			.floats
			.iter()
			.filter(|f| f.beside(y, height))
			.map(|f| f.y1)
			.reduce(f32::min);
		self.context.read |= edge.is_some();
		edge
	}

	/// The lowest bottom margin edge of the floats `clear` clears: where
	/// a box clearing them may begin at the earliest. `None` without such a
	/// float.
	pub fn clearance(&mut self, clear: Clear) -> Option<f32> {
		self
			.clearance_at(self.clear_side(clear))
			.map(|y| y - self.origin.y)
	}

	/// [`Self::clearance`] in the context's coordinates.
	fn clearance_at(&mut self, clear: Clear) -> Option<f32> {
		let bottom = self
			.context
			.floats
			.iter()
			.filter(|f| clear.clears(f.left))
			.map(|f| f.y1)
			.reduce(f32::max);
		self.context.read |= bottom.is_some();
		bottom
	}

	/// The lowest bottom margin edge of all floats: how far a formatting
	/// context root's auto height reaches to contain them (CSS 2.1
	/// §10.6.7).
	pub fn bottom(&self) -> Option<f32> {
		self
			.context
			.floats
			.iter()
			.map(|f| f.y1)
			.reduce(f32::max)
			.map(|y| y - self.origin.y)
	}

	/// Places a float of margin-box `size` on `side` of a containing block
	/// spanning `[left, right]` (CSS 2.1 §9.5.1): no higher than `top`, an
	/// earlier float or what `clear` clears, then as high and as far to its
	/// side as the floats beside it let it fit; one too wide for any room
	/// goes below them. Returns its margin box's top-left corner.
	pub fn place(
		&mut self,
		side: Float,
		size: Size<f32>,
		top: f32,
		left: f32,
		right: f32,
		clear: Clear,
	) -> Point<f32> {
		let origin = self.origin;
		let (left, right) = self.inline_edges(left, right);
		let mut y = (top + origin.y).max(self.context.floor);
		if let Some(clearance) = self.clearance_at(self.clear_side(clear)) {
			y = y.max(clearance);
		}
		let is_left = (side != Float::Right) != self.reflected;
		let x = loop {
			let (free_left, free_right) = self.band_at(y, size.height, left, right);
			let fits = free_right - free_left + EPSILON >= size.width;
			let next = if fits {
				None
			} else {
				self.next_edge_at(y, size.height)
			};
			match next {
				Some(next) => y = next,
				None if is_left => break free_left,
				None => break free_right - size.width,
			}
		};
		self.context.floats.push(Placed {
			left: is_left,
			x0:   x,
			y0:   y,
			x1:   x + size.width,
			y1:   y + size.height,
		});
		self.context.floor = y;
		let x = if self.reflected {
			origin.x - x - size.width
		} else {
			x - origin.x
		};
		Point { x, y: y - origin.y }
	}

	/// Starts watching what a layout does with the floats
	/// ([`Self::used_since`]); every mark ends with [`Self::finish`].
	pub const fn mark(&mut self) -> FloatMark {
		let context = &mut *self.context;
		let mark =
			FloatMark { len: context.floats.len(), floor: context.floor, read: context.read };
		context.read = false;
		mark
	}

	/// Whether, since `mark`, a layout placed a float or read one (a band
	/// a float narrowed, an edge, a clearance): its result depends on the
	/// floats.
	pub const fn used_since(&self, mark: FloatMark) -> bool {
		self.context.read || self.context.floats.len() != mark.len
	}

	/// Drops the floats placed since `mark`, to lay the same content out
	/// again.
	pub fn rewind(&mut self, mark: FloatMark) {
		self.context.floats.truncate(mark.len);
		self.context.floor = mark.floor;
	}

	/// Ends watching from `mark`: reads since count for any outer mark.
	pub const fn finish(&mut self, mark: FloatMark) {
		self.context.read |= mark.read;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A margin box of `width` × `height`.
	const fn size(width: f32, height: f32) -> Size<f32> {
		Size { width, height }
	}

	#[test]
	fn floats_go_side_by_side_then_below_when_there_is_no_room() {
		let mut context = FloatContext::new();
		let mut floats = context.view();
		let a = floats.place(Float::Left, size(100.0, 50.0), 0.0, 0.0, 300.0, Clear::None);
		let b = floats.place(Float::Right, size(100.0, 30.0), 0.0, 0.0, 300.0, Clear::None);
		let c = floats.place(Float::Left, size(100.0, 20.0), 0.0, 0.0, 300.0, Clear::None);
		assert_eq!((a.x, a.y), (0.0, 0.0));
		assert_eq!((b.x, b.y), (200.0, 0.0));
		assert_eq!((c.x, c.y), (100.0, 0.0), "fits between the two");
		let d = floats.place(Float::Left, size(150.0, 10.0), 0.0, 0.0, 300.0, Clear::None);
		assert_eq!((d.x, d.y), (100.0, 30.0), "below the right float, beside the first");
		assert_eq!(floats.band(0.0, 10.0, 0.0, 300.0), (200.0, 200.0));
		assert_eq!(floats.band(40.0, 10.0, 0.0, 300.0), (100.0, 300.0));
		assert_eq!(floats.band(50.0, 10.0, 0.0, 300.0), (0.0, 300.0));
		assert_eq!(floats.next_edge(0.0, 10.0), Some(20.0));
		assert_eq!(floats.clearance(Clear::Right), Some(30.0));
		assert_eq!(floats.clearance(Clear::Both), Some(50.0));
		assert_eq!(floats.bottom(), Some(50.0));
	}

	#[test]
	fn a_translated_edge_opens_the_band_even_when_rounded_down() {
		let mut context = FloatContext::new();
		let mut root = context.view();
		root.place(Float::Left, size(80.0, 0.5), 0.0, 0.0, 100.0, Clear::None);
		root.place(Float::Right, size(20.0, 1.25), 0.0, 0.0, 100.0, Clear::None);
		let origin = 16_777_216.0;
		let mut child = root.at(Point { x: 0.0, y: origin });
		let first = child.next_edge(-origin, 10.0).unwrap();
		assert_eq!(child.band(first, 10.0, 0.0, 100.0), (0.0, 80.0));
		let second = child.next_edge(first, 10.0).unwrap();
		assert_eq!(child.band(second, 10.0, 0.0, 100.0), (0.0, 100.0));
		assert_eq!(child.next_edge(second, 10.0), None);
	}

	#[test]
	fn a_view_is_relative_to_its_box_and_a_rewind_forgets_its_floats() {
		let mut context = FloatContext::new();
		let mut root = context.view();
		root.place(Float::Left, size(50.0, 40.0), 0.0, 0.0, 200.0, Clear::None);
		let mut child = root.at(Point { x: 10.0, y: 20.0 });
		assert_eq!(child.band(0.0, 10.0, 0.0, 180.0), (40.0, 180.0));
		assert!(child.reaches_below(10.0) && !child.reaches_below(20.0));
		let mark = child.mark();
		assert!(!child.used_since(mark));
		let placed = child.place(Float::Right, size(30.0, 10.0), 0.0, 0.0, 180.0, Clear::Left);
		assert_eq!((placed.x, placed.y), (150.0, 20.0), "cleared below the left float");
		assert!(child.used_since(mark));
		child.rewind(mark);
		child.finish(mark);
		assert_eq!(root.bottom(), Some(40.0));
	}
}
