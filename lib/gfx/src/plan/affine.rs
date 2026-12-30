//! Layers that only rotate or skew their content, drawn through the
//! transform: their boxes and paths land in the parent as paths whose
//! coverage follows the transformed geometry, as a browser draws a rotated
//! element, instead of a raster resampled at an angle (which blurs every
//! edge by up to a texel).

use smallvec::SmallVec;

use super::*;
use crate::{Edges, FillRule, Path, PathBuilder};

/// Most drawing commands a layer folds through its transform: a larger one
/// keeps its raster, which a change of transform composites again without
/// planning its content.
const MOST_DRAWS: usize = 32;

/// `d(p) = a·x + b·y + c`: a side's distance in from its outer edge in
/// multiples of its width (the border shader's side ownership).
type Distance = [f32; 3];

impl Canvas {
	/// The local → `parent` px map of `layer` (the command at `at`, landing
	/// through `m` with `opacity`) when it draws the same straight into
	/// `parent` through it, without a raster: a layer whose transform
	/// rotates or skews (no perspective; translations and axis-aligned
	/// scales keep their raster, which lands on the parent's texels), that
	/// nothing composites as a group (opaque, unfiltered, unmasked, normal
	/// blend, no backdrop read) and whose content is at most [`MOST_DRAWS`]
	/// round-cornered fills, rings, solid borders and paths under clips of
	/// the same kinds. A border with sides of several colors folds when its
	/// side colors can be painted over its most common one; one with a
	/// translucent or clear side over another color keeps its raster.
	pub(super) fn affine_folded(
		&self,
		cx: &Cx<'_>,
		parent: &Surf,
		layer: &Layer,
		m: &Mat4,
		opacity: f32,
		at: usize,
	) -> Option<Affine2> {
		let plain = opacity >= 1.0
			&& parent.alpha >= 1.0
			&& layer.filters.is_empty()
			&& !layer.reads_backdrop()
			&& layer.mask.is_none()
			&& layer.output_clip.is_none()
			&& layer.shape.is_none()
			&& layer.blend == BlendMode::Normal
			&& !self.damage.hashes.backdrop_below[at]
			&& layer.clip.as_ref().is_none_or(|(_, radii)| round(radii))
			&& crate::raster::turns(m);
		if !plain {
			return None;
		}
		let map = Affine2::from_cols(
			m.x_axis.truncate().truncate(),
			m.y_axis.truncate().truncate(),
			m.w_axis.truncate().truncate(),
		);
		if !map.is_finite() || map.matrix2.determinant().abs() <= 1e-6 {
			return None;
		}
		let mut read = cx.scene.reader();
		let end = self.damage.hashes.end[at];
		if !matches!(read(end - 1).1, Cmd::PopLayer) {
			return None;
		}
		let mut draws = 0;
		for i in at + 1..end - 1 {
			let (scene, cmd) = read(i);
			let drawn = match cmd {
				Cmd::PushClip(_, radii) => {
					if !round(radii) {
						return None;
					}
					continue;
				},
				Cmd::PushPathClip { .. } | Cmd::PopClip => continue,
				Cmd::Fill { radii, paint, .. } => round(&radii.get(scene)) && painted(scene, *paint),
				Cmd::Ring { radii, paint, .. } => round(&radii.get(scene)) && painted(scene, *paint),
				Cmd::Border { radii, style, .. } => {
					let (widths, colors, styles) = scene.data.border(*style);
					round(radii)
						&& styles.iter().all(|s| *s == LineStyle::Solid)
						&& sides(widths, colors).is_some()
				},
				Cmd::FillPath { paint, .. } | Cmd::StrokePath { paint, .. } => painted(scene, *paint),
				_ => false,
			};
			draws += 1;
			if !drawn || draws > MOST_DRAWS {
				return None;
			}
		}
		Some(map)
	}

	/// Plans `layer`, which [`Self::affine_folded`] found to draw the same
	/// through `map` (its local px into `parent`'s), as part of `parent`:
	/// its commands (up to its pop) as paths through `map`, under its bounds
	/// and clip. Their items are told apart by the map and the layer's
	/// anchor, which their own hashes (relative to the anchor) leave out.
	pub(super) fn plan_affine(
		&mut self,
		cx: &Cx<'_>,
		sh: &Shared,
		cursor: &mut usize,
		parent: &mut Surf,
		layer: &Layer,
		map: Affine2,
	) {
		let clips = parent.clips.len();
		let first = self.surfaces.items.get(parent.depth).map_or(0, Vec::len);
		let how = hash_of(&(map.to_cols_array(), crate::damage::anchor(layer)));
		let end = self.damage.hashes.end[*cursor - 1];
		let mut read = cx.scene.reader();
		// What a raster would leave out: content past the layer's bounds and
		// clip. Content within its bounds (all a producer's ink usually is)
		// needs no clip there.
		let inside = (*cursor..end - 1).all(|i| {
			let (scene, cmd) = read(i);
			let rect = match cmd {
				Cmd::Fill { rect, .. } | Cmd::Ring { rect, .. } | Cmd::Border { rect, .. } => *rect,
				Cmd::FillPath { path, .. } => {
					let (path, transform) = scene.data.path(*path);
					path.bounds().transform(transform)
				},
				Cmd::StrokePath { .. } => return false,
				_ => return true,
			};
			layer.bounds.contains_rect(&rect)
		});
		if !inside {
			self.affine_clip(parent, map, layer.bounds, Radii::ZERO, how);
		}
		if let Some((rect, radii)) = layer.clip {
			self.affine_clip(parent, map, rect, radii, how);
		}
		while *cursor < end {
			let at = *cursor;
			*cursor += 1;
			let (scene, cmd) = read(at);
			parent.pending = None;
			let hash = self.damage.hashes.command(at);
			match cmd {
				Cmd::PopLayer => break,
				Cmd::PushClip(rect, radii) => self.affine_clip(parent, map, *rect, *radii, how),
				Cmd::PopClip => {
					parent.clips.pop();
				},
				Cmd::PushPathClip { path, rule, edges } => {
					let (path, transform) = scene.data.path(*path);
					self.path_clip(parent, path, (*rule, *edges), map * *transform, mix(hash, how));
				},
				Cmd::Fill { rect, radii, paint } => {
					paint.with(scene, |p| {
						self.affine_ring(sh, parent, map, *rect, radii.get(scene), Insets::ZERO, p);
					});
				},
				Cmd::Ring { rect, radii, width, paint } => {
					if *width > 0.0 {
						paint.with(scene, |p| {
							let widths = Insets::splat(*width);
							self.affine_ring(sh, parent, map, *rect, radii.get(scene), widths, p);
						});
					}
				},
				Cmd::Border { rect, radii, style } => {
					let (widths, colors, _) = *scene.data.border(*style);
					self.affine_border(sh, parent, map, *rect, *radii, widths, colors, how);
				},
				Cmd::FillPath { path, rule, edges, paint } => {
					let (path, transform) = scene.data.path(*path);
					paint.with(scene, |p| {
						self.path_prim(sh, parent, path, (*rule, *edges), None, map * *transform, p);
					});
				},
				Cmd::StrokePath { path, stroke, edges, paint } => {
					let (path, transform) = scene.data.path(*path);
					let stroke = scene.data.stroke(*stroke);
					paint.with(scene, |p| {
						let coverage = (FillRule::NonZero, *edges);
						self.path_prim(sh, parent, path, coverage, Some(stroke), map * *transform, p);
					});
				},
				_ => unreachable!("affine_folded admits only these commands"),
			}
			if !matches!(cmd, Cmd::PushClip(..) | Cmd::PopClip | Cmd::PushPathClip { .. }) {
				self.finish_item(sh, parent, mix(hash, how));
			}
		}
		parent.clips.truncate(clips);
		parent.pending = None;
		if let Some(items) = self.surfaces.items.get_mut(parent.depth) {
			for (_, hash) in items.iter_mut().skip(first) {
				*hash = mix(*hash, how);
			}
		}
	}

	/// Pushes the rounded rect `rect` (local px) through `map` as a clip.
	fn affine_clip(&mut self, surf: &mut Surf, map: Affine2, rect: Rect, radii: Radii, how: u64) {
		let mut b = PathBuilder::new();
		rrect_contour(&mut b, Vec2::ZERO, rect.size(), &radii.clamped(&rect));
		let Some(shape) = b.finish().filter(|_| !rect.is_empty()) else {
			// Nothing shows inside an empty clip.
			self.push_clip(surf, Rect::default(), Radii::ZERO);
			return;
		};
		let placed = map * Affine2::from_translation(rect.origin());
		let hash = mix(how, hash_of(&(rect, radii)));
		self.path_clip(surf, &shape, (FillRule::NonZero, Edges::Smooth), placed, hash);
	}

	/// Fills the rounded rect `rect` (local px) through `map` with `paint`,
	/// or (with `widths`) the ring between it and its inset by them. Paths
	/// lie in the rect's px from its origin, which is where a box paint's
	/// coordinates start.
	fn affine_ring(
		&mut self,
		sh: &Shared,
		surf: &mut Surf,
		map: Affine2,
		rect: Rect,
		radii: Radii,
		widths: Insets,
		paint: &Paint,
	) {
		let Some(path) = ring_path(rect, radii, widths) else {
			return;
		};
		let placed = map * Affine2::from_translation(rect.origin());
		self.path_prim(sh, surf, &path, (FillRule::EvenOdd, Edges::Smooth), None, placed, paint);
	}

	/// A solid border of per-side `colors` through `map`: one ring in a
	/// single color, else the ring in its most common color under a clip to
	/// the border box, then each other color's ring over it under a clip to
	/// the sides it owns (the border shader's ownership: the side whose
	/// width-normalized distance in is smallest), bounded by the border box.
	/// Over the base, colors meet across the corner diagonals as the shader
	/// mixes them; the box clips thin the ring where it meets a tilted box
	/// edge (a circle's four tangent points), as a browser's per-side
	/// clips do.
	#[expect(clippy::too_many_arguments, reason = "a border command's fields")]
	fn affine_border(
		&mut self,
		sh: &Shared,
		surf: &mut Surf,
		map: Affine2,
		rect: Rect,
		radii: Radii,
		widths: Insets,
		colors: [Rgba; 4],
		how: u64,
	) {
		let Some((base, others)) = sides(&widths, &colors) else {
			return;
		};
		if others.is_empty() {
			self.affine_ring(sh, surf, map, rect, radii, widths, &Paint::Solid(base));
			return;
		}
		let placed = map * Affine2::from_translation(rect.origin());
		let size = rect.size();
		let local = Rect::from_origin_size(Vec2::ZERO, size);
		let clips = surf.clips.len();
		if base.a() > 0.0 {
			if let Some(boxed) = PathBuilder::from_rect(local) {
				let hash = mix(how, hash_of(&rect));
				self.path_clip(surf, &boxed, (FillRule::NonZero, Edges::Smooth), placed, hash);
			}
			self.affine_ring(sh, surf, map, rect, radii, widths, &Paint::Solid(base));
			surf.clips.truncate(clips);
		}
		let w = widths.to_array();
		let drawn: SmallVec<[usize; 4]> = (0..4).filter(|&s| w[s] > 0.0).collect();
		let distance = |side: usize| -> Distance {
			match side {
				0 => [0.0, 1.0 / w[0], 0.0],
				1 => [-1.0 / w[1], 0.0, size.w / w[1]],
				2 => [0.0, -1.0 / w[2], size.h / w[2]],
				_ => [1.0 / w[3], 0.0, 0.0],
			}
		};
		for color in others {
			// One contour per side of this color: shared edges cancel out.
			let mut b = PathBuilder::new();
			for &side in drawn.iter().filter(|&&s| colors[s] == color) {
				let mut wedge: SmallVec<[Vec2; 8]> = local.corners().into_iter().collect();
				let own = distance(side);
				for &other in drawn.iter().filter(|&&o| o != side) {
					let d = distance(other);
					wedge = clip_half_plane(&wedge, [own[0] - d[0], own[1] - d[1], own[2] - d[2]]);
				}
				if wedge.len() >= 3 {
					b.push_polyline(&wedge, true);
				}
			}
			let Some(wedges) = b.finish() else {
				continue;
			};
			let hash = mix(how, hash_of(&(rect, color)));
			self.path_clip(surf, &wedges, (FillRule::NonZero, Edges::Smooth), placed, hash);
			self.affine_ring(sh, surf, map, rect, radii, widths, &Paint::Solid(color));
			surf.clips.truncate(clips);
		}
	}
}

/// Circular or elliptical corners (no superellipse), which a path draws.
fn round(radii: &Radii) -> bool {
	radii.is_zero() || radii.drawn_exponent() == 2.0
}

/// A paint a path evaluates in the space it draws in.
fn painted(scene: &Scene, paint: crate::scene::PaintRef) -> bool {
	paint.with(scene, |p| matches!(p, Paint::Solid(_) | Paint::Gradient(_)))
}

/// A solid border's drawn side colors as its most common one and the
/// others that show, which paint over it; `None` when one of those is
/// translucent or clear over a base that shows (over-painting would let the
/// base show through it).
fn sides(widths: &Insets, colors: &[Rgba; 4]) -> Option<(Rgba, SmallVec<[Rgba; 3]>)> {
	let w = widths.to_array();
	let drawn = || (0..4).filter(|&s| w[s] > 0.0).map(|s| colors[s]);
	let base = drawn().max_by_key(|c| drawn().filter(|o| o == c).count())?;
	let mut others: SmallVec<[Rgba; 3]> = SmallVec::new();
	for c in drawn() {
		if c == base || others.contains(&c) {
			continue;
		}
		if c.a() < 1.0 && base.a() > 0.0 {
			return None;
		}
		if c.a() > 0.0 {
			others.push(c);
		}
	}
	Some((base, others))
}

/// The ring between the rounded rect at the origin of `rect`'s size and its
/// inset by `widths` (all of it for zero widths), as an even-odd path.
fn ring_path(rect: Rect, radii: Radii, widths: Insets) -> Option<Path> {
	let size = rect.size();
	let local = Rect::from_origin_size(Vec2::ZERO, size);
	let radii = radii.clamped(&local);
	let mut b = PathBuilder::new();
	rrect_contour(&mut b, Vec2::ZERO, size, &radii);
	if widths != Insets::ZERO {
		let inner =
			Size::new(size.w - widths.left - widths.right, size.h - widths.top - widths.bottom);
		if inner.w > 0.0 && inner.h > 0.0 {
			let at = Vec2::new(widths.left, widths.top);
			rrect_contour(&mut b, at, inner, &radii.inset(widths));
		}
	}
	b.finish()
}

/// Appends the closed rounded rect of `size` at `at` with `radii` (already
/// clamped), clockwise from the top left.
fn rrect_contour(b: &mut PathBuilder, at: Vec2, size: Size, radii: &Radii) {
	/// Control distance of a quarter ellipse as a cubic, per radius.
	const KAPPA: f32 = 0.552_284_8;
	let Size { w, h } = size;
	let Radii { tl, tr, br, bl, .. } = *radii;
	let k = 1.0 - KAPPA;
	let p = |x: f32, y: f32| at + Vec2::new(x, y);
	b.move_to(p(tl.x, 0.0));
	b.line_to(p(w - tr.x, 0.0));
	if tr != Vec2::ZERO {
		b.cubic_to(p(w - tr.x * k, 0.0), p(w, tr.y * k), p(w, tr.y));
	}
	b.line_to(p(w, h - br.y));
	if br != Vec2::ZERO {
		b.cubic_to(p(w, h - br.y * k), p(w - br.x * k, h), p(w - br.x, h));
	}
	b.line_to(p(bl.x, h));
	if bl != Vec2::ZERO {
		b.cubic_to(p(bl.x * k, h), p(0.0, h - bl.y * k), p(0.0, h - bl.y));
	}
	b.line_to(p(0.0, tl.y));
	if tl != Vec2::ZERO {
		b.cubic_to(p(0.0, tl.y * k), p(tl.x * k, 0.0), p(tl.x, 0.0));
	}
	b.close();
}

/// The part of convex polygon `points` where `a·x + b·y + c <= 0`
/// (Sutherland–Hodgman against one half-plane).
fn clip_half_plane(points: &[Vec2], [a, b, c]: [f32; 3]) -> SmallVec<[Vec2; 8]> {
	let f = |p: Vec2| a * p.x + b * p.y + c;
	let mut out = SmallVec::new();
	for (i, &p) in points.iter().enumerate() {
		let q = points[(i + 1) % points.len()];
		let (fp, fq) = (f(p), f(q));
		if fp <= 0.0 {
			out.push(p);
		}
		if (fp <= 0.0) != (fq <= 0.0) {
			out.push(p + (q - p) * (fp / (fp - fq)));
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_side_owns_the_wedge_between_its_corner_diagonals() {
		// A 20×20 box with 2 px sides: the top side owns the triangle down to
		// the center between the diagonals through its outer corners.
		let size = Size::new(20.0, 20.0);
		let square: SmallVec<[Vec2; 8]> = Rect::from_origin_size(Vec2::ZERO, size)
			.corners()
			.into_iter()
			.collect();
		let top = [0.0, 0.5, 0.0];
		let others = [[-0.5, 0.0, 10.0], [0.0, -0.5, 10.0], [0.5, 0.0, 0.0]];
		let wedge = others
			.iter()
			.fold(square, |w, d| clip_half_plane(&w, [top[0] - d[0], top[1] - d[1], top[2] - d[2]]));
		let mut points: Vec<[f32; 2]> = wedge.iter().map(|p| [p.x, p.y]).collect();
		points.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
		points.dedup();
		assert_eq!(points, [[0.0, 0.0], [10.0, 10.0], [20.0, 0.0]]);
	}
}
