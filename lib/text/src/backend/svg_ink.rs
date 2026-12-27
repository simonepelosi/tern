//! Where an OpenType SVG glyph's drawing puts ink, measured on its geometry:
//! the GPU draws these glyphs and nothing reads their pixels back.
//!
//! Every shape's outline (its fill, its stroke's outline, an image's
//! rectangle, a filtered group's filter region) is flattened in device px
//! and cut into pixel rows; a row's ink is the x extent of the outlines
//! crossing it deeper than a pixel scan's ink threshold. Clip paths and
//! masks narrow their group's rows to their own geometry's. What a pixel
//! scan would leave out can stay in (faint pixels beside a sharp corner,
//! transparent paint, a mask's dark parts), so the ink is a superset of the
//! drawn pixels', most rows within a pixel of them.

use stencil_math::{Affine2, Rect, Vec2};
use stencil_path::{Path, PathBuilder, Polylines, StrokeStyle};
use stencil_svg::{ClipPath, Group, Mask, Node};
use tiny_skia::PathSegment;

/// How far a flattened curve may stray from the curve, px.
const TOLERANCE: f32 = 1.0 / 16.0;

/// The coverage a pixel scan counts as ink (`raster::INK_ALPHA` of 255):
/// geometry reaching less than this far into a pixel row inks none of it.
const FAINT: f32 = 12.0 / 255.0;

/// A drawing's ink per pixel row ([`super::color::svg_ink`]): row `i`
/// spans `y` from `first + i` to `first + i + 1` px below the baseline.
#[derive(Clone, Debug, Default)]
pub struct SvgInk {
	/// The first row's top, px below the baseline (y down).
	pub first: i32,
	/// Each row's inked `(left, right)` in px from the pen; `left > right`
	/// for a row without ink.
	pub rows:  Vec<(f32, f32)>,
}

/// A row without ink.
const EMPTY: (f32, f32) = (f32::INFINITY, f32::NEG_INFINITY);

/// Maximum row count allocated for a single SVG glyph ink pass.
const MAX_INK_ROWS: usize = 8_192;

fn row_span(bounds: Rect) -> (i32, usize) {
	if !bounds.y.is_finite() || !bounds.h.is_finite() || bounds.h <= 0.0 {
		return (0, 0);
	}
	let first = bounds.y.floor() as i64;
	let last = bounds.bottom().ceil() as i64;
	let count = last.saturating_sub(first).clamp(0, MAX_INK_ROWS as i64) as usize;
	(first.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32, count)
}

impl SvgInk {
	/// The ink of `node` through `to_px` (document units to px) in the rows
	/// `bounds` (px) covers: its own effects apply, its ancestors' do not.
	pub(super) fn of(node: &Node, to_px: Affine2, bounds: Rect) -> Self {
		let (first, count) = row_span(bounds);
		let mut ink = Self { first, rows: vec![EMPTY; count] };
		ink.node(node, to_px);
		ink
	}

	/// [`Self::of`] a whole group (a document's root).
	pub(super) fn of_group(group: &Group, to_px: Affine2, bounds: Rect) -> Self {
		let (first, count) = row_span(bounds);
		let mut ink = Self { first, rows: vec![EMPTY; count] };
		ink.group(group, to_px);
		ink
	}

	/// The same rows, without ink.
	fn blank(&self) -> Self {
		Self { first: self.first, rows: vec![EMPTY; self.rows.len()] }
	}

	fn node(&mut self, node: &Node, to_px: Affine2) {
		match node {
			Node::Group(group) => self.group(group, to_px),
			Node::Path(path) if path.visible => {
				let m = to_px * path.abs_transform;
				if path.fill.as_ref().is_some_and(|fill| fill.opacity > 0.0) {
					self.path(&path.data, m);
				}
				if let Some(stroke) = path.stroke.as_ref().filter(|stroke| stroke.opacity > 0.0)
					&& let Some(outline) = stroke_outline(&path.data, &stroke.style, m)
				{
					self.path(&outline, m);
				}
			},
			Node::Path(_) => {},
			Node::Image(image) => {
				if image.visible {
					self.quad(image.bounding_box, to_px * image.abs_transform);
				}
			},
			Node::Text(text) => self.group(&text.flattened, to_px),
		}
	}

	fn group(&mut self, group: &Group, to_px: Affine2) {
		if group.opacity <= 0.0 {
			return;
		}
		if !group.filters.is_empty() {
			// A filter may paint anywhere in its region (a blur's halo, a
			// flood): no outline says less.
			if let Some(region) = group.abs_layer_bounding_box {
				self.quad(region, to_px);
			}
			return;
		}
		if group.clip_path.is_none() && group.mask.is_none() {
			for child in &group.children {
				self.node(child, to_px);
			}
			return;
		}
		let mut inner = self.blank();
		for child in &group.children {
			inner.node(child, to_px);
		}
		// Clips and masks are in the group's own units.
		let local = to_px * group.abs_transform;
		if let Some(clip) = &group.clip_path {
			inner.intersect(&self.clip(clip, local));
		}
		if let Some(mask) = &group.mask {
			inner.intersect(&self.mask(mask, local));
		}
		self.union(&inner);
	}

	/// The rows `clip` lets through, `local` mapping its group's units to px.
	fn clip(&self, clip: &ClipPath, local: Affine2) -> Self {
		let mut rows = self.blank();
		rows.clip_group(&clip.root, local * clip.transform);
		if let Some(parent) = &clip.clip_path {
			rows.intersect(&self.clip(parent, local));
		}
		rows
	}

	/// A clip's shapes: their geometry, whatever their paint.
	fn clip_group(&mut self, group: &Group, to_px: Affine2) {
		let mut inner = self.blank();
		for child in &group.children {
			match child {
				Node::Group(child) => inner.clip_group(child, to_px),
				Node::Path(path) if path.visible => inner.path(&path.data, to_px * path.abs_transform),
				Node::Text(text) => inner.clip_group(&text.flattened, to_px),
				Node::Path(_) | Node::Image(_) => {},
			}
		}
		if let Some(clip) = &group.clip_path {
			inner.intersect(&self.clip(clip, to_px * group.abs_transform));
		}
		self.union(&inner);
	}

	/// The rows `mask` lets through: its region where its content draws,
	/// `local` mapping its group's units to px.
	fn mask(&self, mask: &Mask, local: Affine2) -> Self {
		let mut rows = self.blank();
		rows.quad(mask.rect, local);
		let mut content = self.blank();
		content.group(&mask.root, local);
		rows.intersect(&content);
		if let Some(parent) = &mask.mask {
			rows.intersect(&self.mask(parent, local));
		}
		rows
	}

	/// Adds `path`'s outline through `m`, each subpath closed.
	fn path(&mut self, path: &Path, m: Affine2) {
		let Some(path) = path.transformed(&m) else {
			return;
		};
		let mut lines = Polylines::default();
		path.flatten(TOLERANCE, &mut lines);
		for &range in &lines.ranges {
			let points = lines.points(range);
			if let (Some(&first), Some(&last)) = (points.first(), points.last())
				&& points.len() > 1
			{
				for &[a, b] in points.array_windows() {
					self.segment(a, b);
				}
				self.segment(last, first);
			}
		}
	}

	/// Adds `rect` through `m`: an image, a region.
	fn quad(&mut self, rect: Rect, m: Affine2) {
		let [a, b, c, d] = [
			Vec2::new(rect.x, rect.y),
			Vec2::new(rect.right(), rect.y),
			Vec2::new(rect.right(), rect.bottom()),
			Vec2::new(rect.x, rect.bottom()),
		]
		.map(|p| m.transform_point2(p));
		for (p, q) in [(a, b), (b, c), (c, d), (d, a)] {
			self.segment(p, q);
		}
	}

	/// Widens every row segment `a`–`b` (px) crosses to its part there.
	fn segment(&mut self, a: Vec2, b: Vec2) {
		let (top, bottom) = (a.y.min(b.y), a.y.max(b.y));
		if !(top.is_finite() && bottom.is_finite() && a.x.is_finite() && b.x.is_finite()) {
			return;
		}
		let start = (top.floor() as i32 - self.first).max(0);
		let end = (bottom.ceil() as i32 - self.first).min(self.rows.len() as i32);
		let x_at = |y: f32| {
			if a.y == b.y {
				return a.x;
			}
			let t = ((y - a.y) / (b.y - a.y)).clamp(0.0, 1.0);
			a.x + (b.x - a.x) * t
		};
		for row in start..end {
			// What reaches less than `FAINT` into a row covers none of its
			// pixels that much: a scan would see no ink there.
			let y0 = (self.first + row) as f32 + FAINT;
			let y1 = (self.first + row + 1) as f32 - FAINT;
			if bottom < y0 || top > y1 {
				continue;
			}
			let (x0, x1) = if a.y == b.y {
				(a.x, b.x)
			} else {
				(x_at(y0), x_at(y1))
			};
			let ink = &mut self.rows[row as usize];
			ink.0 = ink.0.min(x0.min(x1));
			ink.1 = ink.1.max(x0.max(x1));
		}
	}

	/// Narrows each row to its part inside `other`'s (the same rows).
	fn intersect(&mut self, other: &Self) {
		for (row, &(left, right)) in self.rows.iter_mut().zip(&other.rows) {
			*row = if row.0 <= row.1 && left <= right {
				(row.0.max(left), row.1.min(right))
			} else {
				EMPTY
			};
		}
	}

	/// Widens each row to cover `other`'s too (the same rows).
	fn union(&mut self, other: &Self) {
		for (row, &(left, right)) in self.rows.iter_mut().zip(&other.rows) {
			*row = (row.0.min(left), row.1.max(right));
		}
	}
}

/// The outline of `path` stroked with `style` in its own units, dashes
/// included, made as finely as `m` (to px) magnifies it; `None` when it
/// draws nothing.
fn stroke_outline(path: &Path, style: &StrokeStyle, m: Affine2) -> Option<Path> {
	let scale = m.matrix2.x_axis.length().max(m.matrix2.y_axis.length());
	let stroke = style.skia_stroke();
	let source = path.skia_outline()?;
	// The stroker ignores the dash: cut the path into dashes first, as the
	// renderer does.
	let outline = match &stroke.dash {
		Some(dash) => source.dash(dash, scale)?.stroke(&stroke, scale)?,
		None => source.stroke(&stroke, scale)?,
	};
	let point = |p: tiny_skia::Point| Vec2::new(p.x, p.y);
	let mut builder = PathBuilder::with_capacity(outline.len());
	for segment in outline.segments() {
		match segment {
			PathSegment::MoveTo(p) => builder.move_to(point(p)),
			PathSegment::LineTo(p) => builder.line_to(point(p)),
			PathSegment::QuadTo(c, p) => builder.quad_to(point(c), point(p)),
			PathSegment::CubicTo(c1, c2, p) => builder.cubic_to(point(c1), point(c2), point(p)),
			PathSegment::Close => builder.close(),
		}
	}
	builder.finish()
}

#[cfg(test)]
mod tests {
	use stencil_math::{Affine2, Rect};
	use stencil_svg::{Options, Tree};

	use super::SvgInk;

	/// The ink of `svg` at its own units (1 px each).
	fn ink(svg: &str) -> SvgInk {
		let tree = Tree::from_str(svg, &Options::default()).expect("parses");
		let bounds = Rect::new(0.0, 0.0, tree.size.w, tree.size.h);
		SvgInk::of_group(&tree.root, Affine2::IDENTITY, bounds)
	}

	fn row(ink: &SvgInk, y: i32) -> (f32, f32) {
		ink.rows[(y - ink.first) as usize]
	}

	#[test]
	fn a_circle_s_rows_follow_its_curve() {
		let ink = ink(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><circle cx="20" cy="20" r="16"/></svg>"#,
		);
		let (left, right) = row(&ink, 19);
		assert!((left - 4.0).abs() < 0.1 && (right - 36.0).abs() < 0.1, "{left}..{right}");
		// Near the top a row is a short chord, not the circle's box.
		let (left, right) = row(&ink, 4);
		assert!(left > 12.0 && right < 28.0, "{left}..{right}");
		assert!(row(&ink, 2).0 > row(&ink, 2).1, "nothing above the circle");
	}

	#[test]
	fn strokes_count_their_outline_and_clips_cut_rows() {
		let stroked = ink(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><path d="M10 20H30" stroke="black" stroke-width="6"/></svg>"#,
		);
		assert_eq!(row(&stroked, 17), (10.0, 30.0));
		assert!(row(&stroked, 16).0 > row(&stroked, 16).1, "butt ends add nothing above");
		let dashed = ink(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><path d="M10 20H40" stroke="black" stroke-width="6" stroke-dasharray="5 5"/></svg>"#,
		);
		assert_eq!(row(&dashed, 17), (10.0, 35.0), "the last dash ends at 35");
		let clipped = ink(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><clipPath id="c"><rect x="15" width="10" height="40"/></clipPath><rect width="40" height="40" clip-path="url(#c)"/></svg>"#,
		);
		assert_eq!(row(&clipped, 10), (15.0, 25.0));
		let hidden = ink(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><rect width="40" height="40" fill-opacity="0"/></svg>"#,
		);
		assert!(hidden.rows.iter().all(|&(left, right)| left > right), "no ink");
	}
}
