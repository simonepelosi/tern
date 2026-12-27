//! Grid geometry, pure math: where columns sit ([`Columns`]: shown order,
//! frozen leading columns, x edges, the scrolled column window and hits)
//! and how rows map to scroll offsets ([`Rows`]: the engine's virtual
//! container mapping, scaled past [`stencil_ui::MAX_EXTENT`]).

use std::ops::Range;

/// Narrowest column a drag or the app can set, in CSS px.
pub const MIN_WIDTH: f32 = 24.0;

/// Distance from a header edge, in CSS px, at which a press resizes.
pub const EDGE: f32 = 4.0;

/// `n` as a float (counts stay far below 2⁵³).
#[expect(clippy::cast_precision_loss, reason = "counts stay below 2^53")]
pub const fn float(n: usize) -> f64 {
	n as f64
}

/// A non-negative float rounded down to an index (saturating).
#[expect(
	clippy::cast_possible_truncation,
	clippy::cast_sign_loss,
	reason = "saturating float-to-index conversion is the intent"
)]
pub const fn index(x: f64) -> usize {
	x as usize
}

/// A px value as `f32` for layout.
#[expect(clippy::cast_possible_truncation, reason = "layout works in f32 px")]
pub const fn px(x: f64) -> f32 {
	x as f32
}

/// Horizontal layout: the shown columns in order and their edges.
///
/// Content x runs from 0 at the row header's left; the row header is
/// `head` wide, then the shown columns follow in model order, the first
/// `frozen` of them inside the sticky frozen part.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Columns {
	/// Model column of each shown position (ascending).
	pub shown:  Vec<usize>,
	/// Left edge of each shown position, plus the content's right edge
	/// (`shown.len() + 1` entries).
	pub x:      Vec<f32>,
	/// Shown positions in the frozen part.
	pub frozen: usize,
	/// Row header width (0 when there is none).
	pub head:   f32,
}

/// What a horizontal position hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitX {
	/// The row header.
	Head,
	/// Shown position `p`.
	Col(usize),
	/// Past the last column.
	Past,
}

impl Columns {
	/// Lays out `widths` (per model column) with `hidden` columns left
	/// out, the first `frozen` model columns frozen and a row header
	/// `head` px wide.
	pub fn new(widths: &[f32], hidden: &[bool], frozen: usize, head: f32) -> Self {
		let mut shown = Vec::with_capacity(widths.len());
		let mut x = Vec::with_capacity(widths.len() + 1);
		let mut at = head;
		let mut fz = 0;
		for (col, &w) in widths.iter().enumerate() {
			if hidden.get(col).copied().unwrap_or(false) {
				continue;
			}
			if col < frozen {
				fz += 1;
			}
			shown.push(col);
			x.push(at);
			at += w.max(MIN_WIDTH);
		}
		x.push(at);
		Self { shown, x, frozen: fz, head }
	}

	/// The content width (the row header and every shown column).
	pub fn width(&self) -> f32 {
		self.x.last().copied().unwrap_or(self.head)
	}

	/// The right edge of the sticky part (row header and frozen columns).
	pub fn sticky(&self) -> f32 {
		self.x.get(self.frozen).copied().unwrap_or(self.head)
	}

	/// Width of shown position `p`.
	pub fn w(&self, p: usize) -> f32 {
		self.x[p + 1] - self.x[p]
	}

	/// The shown position of model column `col` (or of the nearest shown
	/// column after it, else the last).
	pub fn pos(&self, col: usize) -> Option<usize> {
		if self.shown.is_empty() {
			return None;
		}
		Some(
			self
				.shown
				.partition_point(|&c| c < col)
				.min(self.shown.len() - 1),
		)
	}

	/// The exact shown position of `col` (`None` when hidden).
	pub fn pos_exact(&self, col: usize) -> Option<usize> {
		self.shown.binary_search(&col).ok()
	}

	/// The scrollable positions intersecting a `client` px wide viewport
	/// scrolled to `left`, widened by `overscan` px each side.
	pub fn window(&self, left: f32, client: f32, overscan: f32) -> Range<usize> {
		let n = self.shown.len();
		if self.frozen >= n {
			return n..n;
		}
		let from = left + self.sticky() - overscan;
		let to = left + client + overscan;
		// First position whose right edge passes `from`, last whose left
		// edge is before `to`.
		let start = self.x[1..=n]
			.partition_point(|&r| r <= from)
			.max(self.frozen);
		let end = self.x[..n].partition_point(|&l| l < to).max(start);
		start..end
	}

	/// What viewport x `local` (from the grid's left) hits with the
	/// content scrolled to `left`: the sticky part first, then content.
	pub fn hit(&self, local: f32, left: f32) -> HitX {
		if local < self.head {
			return HitX::Head;
		}
		let x = if local < self.sticky() {
			local
		} else {
			local + left
		};
		let n = self.shown.len();
		let p = self.x[1..=n].partition_point(|&r| r <= x);
		if p >= n { HitX::Past } else { HitX::Col(p) }
	}

	/// The position whose right edge viewport x `local` is within
	/// [`EDGE`] px of (a header resize grip), content scrolled to `left`.
	/// Frozen edges win inside the sticky part; scrolled edges under it
	/// don't count.
	pub fn edge(&self, local: f32, left: f32) -> Option<usize> {
		let near = |p: usize, at: f32| (self.x[p + 1] - at).abs() <= EDGE;
		if let Some(p) = (0..self.frozen).find(|&p| near(p, local)) {
			return Some(p);
		}
		if local < self.sticky() - EDGE {
			return None;
		}
		let x = local + left;
		let n = self.shown.len();
		let p = self.x[1..=n].partition_point(|&r| r < x - EDGE);
		(p >= self.frozen && p < n && near(p, x)).then_some(p)
	}

	/// The scroll left that shows position `p` whole beside the sticky
	/// part (as little a move as possible), for a `client` px wide view at
	/// `left`. Frozen positions never scroll.
	pub fn reveal(&self, p: usize, left: f32, client: f32) -> f32 {
		if p < self.frozen || p >= self.shown.len() {
			return left;
		}
		let (l, r) = (self.x[p], self.x[p + 1]);
		let room = client - self.sticky();
		if l - left < self.sticky() || r - l > room {
			l - self.sticky()
		} else if r - left > client {
			r - client
		} else {
			left
		}
		.max(0.0)
	}
}

/// Vertical layout: `count` rows `stride` px apart in the rows' virtual
/// container, which starts `head` px down the scroll content (under the
/// sticky header), seen through a `view` px tall scrollport.
///
/// It mirrors how the engine places a uniform virtual container
/// (`stencil_ui::items`): past `cap` px of rows (the engine's
/// [`stencil_ui::MAX_EXTENT`] in the grid's px) the rows map onto a `cap`
/// px scroll range. Scrolled `real` px past the rows' start, the
/// scrollport's top shows row px `real × scale` and the rows in view lie
/// end to end from there, so the last row ends at the bottom at the end
/// of the range. What scrolls before and after the rows (the header,
/// padding) keeps its px. Below the cap, `scale` is 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rows {
	/// Row count.
	pub count:  usize,
	/// Row pitch in CSS px.
	pub stride: f32,
	/// Header height in CSS px (sticky, above the rows).
	pub head:   f32,
	/// Scrollport height in CSS px (header included).
	pub view:   f32,
	/// Row px per scrolled px.
	scale:      f64,
	/// Scrolled px the scale holds for, from the rows' start.
	reach:      f64,
}

impl Rows {
	/// The layout of `count` rows `stride` px apart under a `head` px
	/// header in a `view` px scrollport, mapped past `cap` px.
	pub fn new(count: usize, stride: f32, head: f32, view: f32, cap: f32) -> Self {
		let total = float(count) * f64::from(stride);
		let (cap, v) = (f64::from(cap), f64::from(view));
		let (scale, reach) = if total > cap && cap > v {
			((total - v) / (cap - v), cap - v)
		} else {
			(1.0, f64::INFINITY)
		};
		Self { count, stride, head, view, scale, reach }
	}

	/// Row px per scrolled px (1 unless the rows pass the cap).
	pub const fn scale(&self) -> f64 {
		self.scale
	}

	/// The row px at the scrollport's top at scroll offset `offset`
	/// (negative while the header's part of the content shows).
	pub fn virt(&self, offset: f32) -> f64 {
		let real = f64::from(offset - self.head);
		let scaled = real.clamp(0.0, self.reach);
		scaled.mul_add(self.scale, real - scaled)
	}

	/// Rows intersecting the part of the scrollport under the header at
	/// `offset`.
	pub fn visible(&self, offset: f32) -> Range<usize> {
		let virt = self.virt(offset);
		let stride = f64::from(self.stride);
		let first = index(((virt + f64::from(self.head)) / stride).max(0.0)).min(self.count);
		let end =
			index(((virt + f64::from(self.view)) / stride).ceil().max(0.0)).clamp(first, self.count);
		first..end
	}

	/// The row at scrollport y `local` (from the grid's top), clamped to
	/// the rows.
	pub fn at(&self, local: f32, offset: f32) -> Option<usize> {
		if self.count == 0 {
			return None;
		}
		let y = self.virt(offset) + f64::from(local);
		Some(index((y / f64::from(self.stride)).max(0.0)).min(self.count - 1))
	}

	/// Scrollport y of `row`'s top at `offset`.
	pub fn y(&self, row: usize, offset: f32) -> f32 {
		px(float(row).mul_add(f64::from(self.stride), -self.virt(offset)))
	}

	/// Whole rows per page (PgUp/PgDn) under the header.
	pub fn page(&self) -> usize {
		index(f64::from(self.view - self.head) / f64::from(self.stride)).max(1)
	}

	/// The scroll offset showing `row` whole under the header (as little a
	/// move as possible from `offset`, or centered).
	pub fn reveal(&self, row: usize, offset: f32, center: bool) -> f32 {
		let (stride, head, view) =
			(f64::from(self.stride), f64::from(self.head), f64::from(self.view));
		let top = float(row) * stride;
		let y = top - self.virt(offset);
		let target = if center {
			head + (view - head - stride) / 2.0
		} else if y < head {
			head
		} else if y + stride > view {
			view - stride
		} else {
			return offset;
		};
		// The row px the scrollport's top must show, back to scrolled px.
		let at = top - target;
		let scaled = (at / self.scale).clamp(0.0, self.reach);
		let real = scaled + scaled.mul_add(-self.scale, at);
		px((head + real).max(0.0))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn cols() -> Columns {
		// Row header 40; columns 100, 50 (hidden), 80, 120, 60; first two
		// model columns frozen (so one shown frozen column).
		Columns::new(&[100.0, 50.0, 80.0, 120.0, 60.0], &[false, true, false, false, false], 2, 40.0)
	}

	#[test]
	fn hidden_columns_leave_the_layout_and_frozen_counts_shown_ones() {
		let c = cols();
		assert_eq!(c.shown, [0, 2, 3, 4]);
		assert_eq!(c.x, [40.0, 140.0, 220.0, 340.0, 400.0]);
		assert_eq!(c.frozen, 1);
		assert_eq!(c.sticky(), 140.0);
		assert_eq!(c.width(), 400.0);
		assert_eq!(c.pos(1), Some(1), "hidden → the next shown");
		assert_eq!(c.pos_exact(1), None);
	}

	#[test]
	fn window_holds_the_scrolled_columns_beside_the_sticky_part() {
		let c = cols();
		// 200 px client at 0: sticky to 140, content 140..200 → position 1.
		assert_eq!(c.window(0.0, 200.0, 0.0), 1..2);
		// Scrolled 100: visible content 240..300 → position 2 (220..340).
		assert_eq!(c.window(100.0, 200.0, 0.0), 2..3);
		// Overscan reaches a neighbor each side.
		assert_eq!(c.window(100.0, 200.0, 50.0), 1..4);
		let all_frozen = Columns::new(&[50.0], &[], 5, 0.0);
		assert_eq!(all_frozen.window(0.0, 300.0, 0.0), 1..1);
	}

	#[test]
	fn hits_see_the_sticky_part_over_scrolled_content() {
		let c = cols();
		assert_eq!(c.hit(10.0, 100.0), HitX::Head);
		assert_eq!(c.hit(120.0, 100.0), HitX::Col(0), "frozen stays put");
		assert_eq!(c.hit(150.0, 100.0), HitX::Col(2), "250 in content");
		assert_eq!(c.hit(390.0, 100.0), HitX::Past);
		assert_eq!(c.edge(139.0, 100.0), Some(0));
		assert_eq!(c.edge(242.0, 100.0), Some(2), "342 ≈ 340");
		assert_eq!(c.edge(200.0, 100.0), None);
		// Scrolled edges hidden under the sticky part don't count.
		assert_eq!(c.edge(122.0, 100.0), None);
	}

	#[test]
	fn reveal_scrolls_columns_clear_of_the_sticky_part() {
		let c = cols();
		assert_eq!(c.reveal(2, 100.0, 200.0), 80.0, "left edge beside sticky");
		assert_eq!(c.reveal(3, 0.0, 200.0), 200.0, "right edge at the view's");
		assert_eq!(c.reveal(1, 0.0, 300.0), 0.0, "already whole");
		assert_eq!(c.reveal(0, 50.0, 200.0), 50.0, "frozen never scrolls");
	}

	#[test]
	fn rows_map_linearly_onto_the_capped_scroll_range() {
		let (head, view, cap) = (30.0, 600.0, 16_777_216.0);
		let rows = Rows::new(1_000_000, 24.0, head, view, cap);
		assert!(rows.scale() > 1.0);
		// The end of the scroll range shows the last row at the bottom.
		let max = head + cap - view;
		let vis = rows.visible(max);
		assert_eq!(vis.end, 1_000_000);
		assert_eq!(vis.len(), 24);
		assert_eq!(rows.at(view - 1.0, max), Some(999_999));
		assert!((rows.y(999_999, max) - (view - 24.0)).abs() < 0.01);
		// Past it (padding under the rows), they move up px for px.
		assert!((rows.y(999_999, max + 84.0) - (view - 24.0 - 84.0)).abs() < 0.01);
		assert_eq!(rows.visible(max + 84.0).start, 999_979);
		let end = rows.reveal(999_999, 0.0, true);
		assert!((rows.y(999_999, end) - 303.0).abs() <= 1.0, "centered, at {end}");
		assert_eq!(rows.at(head, 0.0), Some(0));
		// Revealing a deep row lands it whole under the header.
		let off = rows.reveal(654_321, 0.0, false);
		let y = rows.y(654_321, off);
		assert!(y >= head - 0.5 && y + 24.0 <= view + 0.5, "at {y}");
		let mid = rows.reveal(654_321, 0.0, true);
		let v = rows.visible(mid);
		assert!(v.start + 10 <= 654_321 && 654_321 + 10 <= v.end, "{v:?}");
	}

	#[test]
	fn small_tables_scroll_one_to_one() {
		let rows = Rows::new(100, 26.0, 30.0, 300.0, 16_777_216.0);
		assert_eq!(rows.scale(), 1.0);
		assert_eq!(rows.visible(52.0), 2..13);
		assert_eq!(rows.at(31.0, 52.0), Some(2));
		assert_eq!(rows.reveal(1, 52.0, false), 26.0);
		assert_eq!(rows.reveal(20, 52.0, false), 276.0);
		assert_eq!(rows.reveal(5, 52.0, false), 52.0);
		assert_eq!(rows.page(), 10);
	}
}
