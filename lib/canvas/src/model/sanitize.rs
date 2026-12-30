//! Bringing records that come from outside into the ranges the rest of the
//! crate is built for.
//!
//! JSON carries any finite number, `f32` fields turn the ones beyond
//! `f32`'s range into infinities, and importers read whatever another
//! program wrote. A document that decodes must still lay out, render,
//! export and serialize back, so every record entering from outside (a
//! decoded [`Snapshot`](super::Snapshot) or [`Change`](super::Change), a
//! `.stx` or Freeform import, a pasted clip) passes through [`shapes`] or
//! [`shape`], which are deterministic (every replica sanitizing the same
//! record gets the same record) and leave values inside the ranges as they
//! are:
//!
//! - Positions, local points, box sizes, crops, arrow bends, waypoints and
//!   anchors: within ± [`MAX_COORD`]; not finite: `0`.
//! - Rotation and ink nib angles: any finite angle; not finite: `0`, a round
//!   tip for a nib.
//! - Opacity, ink pressure, smoothing and streamline: `0..=1`; not finite: `1`
//!   for opacity, `0.5` for the others.
//! - Ink thinning: `-1..=1`; not finite: `0.5`.
//! - Stroke widths, ink sizes and head sizes: 0 to [`MAX_WIDTH`]; not finite:
//!   `2` for a stroke, `4` for ink, the stroke's for a head.
//! - Font sizes: [`MIN_FONT`] to [`MAX_FONT`]; not finite: `18`.
//! - Bold words: inside their text on char boundaries, in order and apart; none
//!   where the whole text is bold.
//! - Arrow label positions: `0..=1`; not finite: `0.5`.
//! - A label's growth of its box or polygon (`grown`): `0` up to the shape's
//!   extent on each axis; not finite: `0`.
//! - Point lists (ink, polygons, curves): at most [`MAX_POINTS`], line and
//!   arrow waypoints at most [`MAX_WAYPOINTS`]; longer ones decimated evenly
//!   keeping the first and last point; an ink point with a non-finite
//!   coordinate is dropped.

use std::sync::Arc;

use stencil_math::DVec2;

use super::{Heads, InkPoint, Kind, Label, Shape, Stroke, TextStyle};

/// The largest coordinate or size magnitude, page or local units.
pub const MAX_COORD: f64 = 1e9;
/// The widest stroke, ink stroke or arrowhead, page units.
pub const MAX_WIDTH: f32 = 1024.0;
/// The smallest font size.
pub const MIN_FONT: f32 = 1.0;
/// The largest font size.
pub const MAX_FONT: f32 = 1024.0;
/// The most points one shape keeps.
pub const MAX_POINTS: usize = 20_000;
/// The most waypoints a line or arrow keeps: each has a handle, and a
/// spline runs through every one.
pub const MAX_WAYPOINTS: usize = 1_000;

/// Sanitizes every shape in place; see the [module docs](self).
pub fn shapes(shapes: &mut [Shape]) {
	shapes.iter_mut().for_each(shape);
}

/// Sanitizes one shape in place; see the [module docs](self).
pub fn shape(shape: &mut Shape) {
	shape.x = coord(shape.x);
	shape.y = coord(shape.y);
	shape.rotation = finite_or(shape.rotation, 0.0);
	shape.opacity = unit(shape.opacity, 1.0);
	match &mut shape.kind {
		Kind::Geo(g) => {
			g.w = coord(g.w);
			g.h = coord(g.h);
			g.grown = grown(g.grown, DVec2::new(g.w.abs(), g.h.abs()));
			stroke(&mut g.stroke);
			label(&mut g.label);
		},
		Kind::Line(l) => {
			l.start = point(l.start);
			l.end = point(l.end);
			points(&mut l.waypoints, MAX_WAYPOINTS);
			stroke(&mut l.stroke);
			heads(&mut l.heads);
		},
		Kind::Arrow(a) => {
			for end in [&mut a.start, &mut a.end] {
				end.point = point(end.point);
				if let Some(bind) = &mut end.bind {
					bind.anchor = point(bind.anchor);
				}
			}
			a.bend = a.bend.map(point);
			points(&mut a.waypoints, MAX_WAYPOINTS);
			a.label_at = finite_or(a.label_at, 0.5).clamp(0.0, 1.0);
			stroke(&mut a.stroke);
			heads(&mut a.heads);
		},
		Kind::Polygon(p) => {
			points(&mut p.points, MAX_POINTS);
			let (lo, hi) = p
				.points
				.iter()
				.fold((DVec2::INFINITY, DVec2::NEG_INFINITY), |(lo, hi), &q| (lo.min(q), hi.max(q)));
			p.grown = grown(p.grown, (hi - lo).max(DVec2::ZERO));
			stroke(&mut p.stroke);
			label(&mut p.label);
		},
		Kind::Curve(c) => {
			points(&mut c.points, MAX_POINTS);
			stroke(&mut c.stroke);
		},
		Kind::Ink(ink) => {
			ink.size = width(ink.size, 4.0);
			ink.thinning = finite_or(ink.thinning, 0.5).clamp(-1.0, 1.0);
			ink.smoothing = unit(ink.smoothing, 0.5);
			ink.streamline = unit(ink.streamline, 0.5);
			ink.nib = ink.nib.filter(|angle| angle.is_finite());
			// The highlighter's strokes never close into a filled loop.
			ink.closed &= ink.pen == crate::model::Pen::Ink;
			ink_points(&mut ink.points);
		},
		Kind::Text(t) => {
			t.w = coord(t.w);
			t.h = coord(t.h);
			text_style(&mut t.style);
			t.bold.sanitize(&t.text, &mut t.style);
		},
		Kind::Image(i) => {
			i.w = coord(i.w);
			i.h = coord(i.h);
			if let Some(c) = &mut i.crop {
				c.x = coord(c.x);
				c.y = coord(c.y);
				c.w = coord(c.w);
				c.h = coord(c.h);
			}
		},
		Kind::Group => {},
	}
}

/// A coordinate or size: clamped to ± [`MAX_COORD`], `0` when not finite.
#[must_use]
pub fn coord(v: f64) -> f64 {
	finite_or(v, 0.0).clamp(-MAX_COORD, MAX_COORD)
}

/// A label's growth of a shape `extent` big: `0..=extent` per axis, `0`
/// when not finite.
fn grown(g: DVec2, extent: DVec2) -> DVec2 {
	DVec2::new(finite_or(g.x, 0.0), finite_or(g.y, 0.0)).clamp(DVec2::ZERO, extent)
}

fn point(p: DVec2) -> DVec2 {
	p.map(coord)
}

fn finite_or<T: Into<f64> + Copy>(v: T, default: T) -> T {
	if v.into().is_finite() { v } else { default }
}

fn unit(v: f32, default: f32) -> f32 {
	finite_or(v, default).clamp(0.0, 1.0)
}

fn width(v: f32, default: f32) -> f32 {
	finite_or(v, default).clamp(0.0, MAX_WIDTH)
}

fn stroke(s: &mut Stroke) {
	s.width = width(s.width, Stroke::default().width);
}

fn heads(h: &mut Heads) {
	h.size = h
		.size
		.filter(|s| s.is_finite())
		.map(|s| s.clamp(0.0, MAX_WIDTH));
}

fn label(l: &mut Label) {
	text_style(&mut l.style);
	l.bold.sanitize(&l.text, &mut l.style);
}

fn text_style(s: &mut TextStyle) {
	s.size = finite_or(s.size, TextStyle::default().size).clamp(MIN_FONT, MAX_FONT);
}

fn points(list: &mut Vec<DVec2>, max: usize) {
	if list.len() > max {
		*list = decimate(list, max);
	}
	for p in list.iter_mut() {
		*p = point(*p);
	}
}

fn ink_points(list: &mut Arc<[InkPoint]>) {
	let max = MAX_COORD as f32;
	let fine =
		|p: &InkPoint| p.x.abs() <= max && p.y.abs() <= max && (0.0..=1.0).contains(&p.pressure);
	if list.len() <= MAX_POINTS && list.iter().all(fine) {
		return;
	}
	let kept: Vec<InkPoint> = list
		.iter()
		.filter(|p| p.x.is_finite() && p.y.is_finite())
		.map(|p| InkPoint {
			x:        p.x.clamp(-max, max),
			y:        p.y.clamp(-max, max),
			pressure: unit(p.pressure, 0.5),
		})
		.collect();
	*list = if kept.len() > MAX_POINTS {
		Arc::from(decimate(&kept, MAX_POINTS))
	} else {
		Arc::from(kept)
	};
}

/// `max` of `list`'s items, evenly spaced, first and last kept.
fn decimate<T: Copy>(list: &[T], max: usize) -> Vec<T> {
	let last = list.len() - 1;
	(0..max).map(|i| list[i * last / (max - 1)]).collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::{BoldSpans, Color, Form, Geo, Id, Ink, ZIndex};

	fn ink(points: Vec<InkPoint>) -> Shape {
		Shape::new(
			Id(1),
			ZIndex::first(),
			Kind::Ink(Ink {
				pen:        crate::model::Pen::Ink,
				color:      Color::default(),
				size:       f32::INFINITY,
				points:     Arc::from(points),
				pressure:   crate::model::Pressure::Real,
				thinning:   -3.0,
				smoothing:  f32::NAN,
				streamline: 0.3,
				easing:     crate::model::Easing::Pen,
				nib:        Some(f32::NAN),
				closed:     false,
				fill:       None,
				fill_style: Default::default(),
			}),
		)
	}

	#[test]
	fn out_of_range_values_clamp_and_in_range_ones_stay() {
		let mut geo = Shape::new(
			Id(2),
			ZIndex::first(),
			Kind::Geo(Geo {
				form:       Form::Rect,
				w:          1e20,
				h:          -5.0,
				stroke:     Stroke { width: f32::INFINITY, ..Stroke::default() },
				fill:       None,
				label:      Label {
					text:  "x".into(),
					style: TextStyle { size: 1e10, ..TextStyle::default() },
					bold:  BoldSpans::NONE,
				},
				fill_style: Default::default(),
				grown:      DVec2::ZERO,
			}),
		);
		geo.x = f64::NAN;
		geo.y = -1e300;
		geo.opacity = 7.0;
		shape(&mut geo);
		assert_eq!((geo.x, geo.y, geo.opacity), (0.0, -MAX_COORD, 1.0));
		let Kind::Geo(g) = &geo.kind else {
			unreachable!()
		};
		assert_eq!((g.w, g.h, g.stroke.width, g.label.style.size), (MAX_COORD, -5.0, 2.0, MAX_FONT));

		let before = Shape { x: 12.5, y: -3.0, ..geo.clone() };
		let mut after = before.clone();
		shape(&mut after);
		assert_eq!(after, before, "in-range records are untouched");
	}

	#[test]
	fn ink_drops_non_finite_points_and_decimates_long_strokes() {
		let mut short = ink(vec![
			InkPoint { x: 0.0, y: 0.0, pressure: 2.0 },
			InkPoint { x: f32::NAN, y: 0.0, pressure: 0.5 },
			InkPoint { x: 1e30, y: 1.0, pressure: f32::INFINITY },
		]);
		shape(&mut short);
		let Kind::Ink(i) = &short.kind else {
			unreachable!()
		};
		assert_eq!(&*i.points, [InkPoint { x: 0.0, y: 0.0, pressure: 1.0 }, InkPoint {
			x:        MAX_COORD as f32,
			y:        1.0,
			pressure: 0.5,
		}]);
		assert_eq!((i.size, i.thinning, i.smoothing, i.streamline), (4.0, -1.0, 0.5, 0.3));
		assert_eq!(i.nib, None, "a nonsense nib is a round tip");

		let n = MAX_POINTS * 3 + 7;
		let long: Vec<InkPoint> = (0..n)
			.map(|k| InkPoint { x: k as f32, y: 0.0, pressure: 0.5 })
			.collect();
		let mut long = ink(long);
		shape(&mut long);
		let Kind::Ink(i) = &long.kind else {
			unreachable!()
		};
		assert_eq!(i.points.len(), MAX_POINTS);
		assert_eq!((i.points[0].x, i.points[MAX_POINTS - 1].x), (0.0, (n - 1) as f32));
		assert!(i.points.is_sorted_by(|a, b| a.x < b.x), "order is kept");
	}
}
