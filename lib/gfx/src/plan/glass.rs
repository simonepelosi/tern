//! Liquid glass planning ([`Filter::Glass`], `shaders/glass.wgsl`): a
//! batch's atlas blurred once at low resolution, then one scissored draw
//! per region reading the sharp atlas and that blur through the region's
//! own plane mapping, shape and size.

use super::*;
use crate::Glass;

/// A backdrop region's geometry, as the glass over it needs it.
#[derive(Clone, Copy, Debug)]
pub(super) struct GlassShape {
	/// Data row of its shape (local px, the interior).
	pub(super) row:    u32,
	/// Its largest corner radius, local px.
	pub(super) radius: f32,
	/// Its short side, local px.
	pub(super) short:  f32,
	/// Guaranteed-interior rect `[x0, y0, x1, y1]` (local px) where distance to
	/// the boundary is `>= max(band, 16.0)`; inverted when disabled.
	pub(super) inner:  [f32; 4],
}

/// One region of a glass batch ([`Canvas::glass`]).
pub(super) struct GlassSlot {
	/// The region's plane mapping, its texel 0 at the atlas's.
	pub(super) space:   DispSpace,
	/// Its texels in the atlas, `[x, y, w, h]`.
	pub(super) rect:    [u32; 4],
	/// The texels the composite can sample ([`BackdropJob::sampled`]), all a
	/// glass pass that comes last draws.
	pub(super) scissor: [u32; 4],
	pub(super) shape:   GlassShape,
}

impl Canvas {
	/// Pushes the geometry glass over `layer` reads: the layer's shape
	/// set, else `shape` rounded by `radii` (local px).
	pub(super) fn glass_shape(&mut self, layer: &Layer, shape: Rect, radii: Radii) -> GlassShape {
		let corner = |rect: &Rect, radii: &Radii| {
			let r = radii.clamped(rect);
			[r.tl, r.tr, r.br, r.bl]
				.into_iter()
				.map(|c| c.x.min(c.y))
				.fold(0.0_f32, f32::max)
		};
		match &layer.shape {
			Some(set) => {
				let interior = ShapeSet { stroke: None, ..set.clone() };
				let radius = set
					.drawn()
					.map(|s| corner(&s.rect, &s.radii))
					.fold(0.0_f32, f32::max);
				let bounds = set.bounds();
				GlassShape {
					row: self.push_shape(&interior, Vec2::ZERO),
					radius,
					short: bounds.w.min(bounds.h),
					inner: [1.0, 1.0, -1.0, -1.0],
				}
			},
			None => {
				let r = radii.clamped(&shape);
				let radius = corner(&shape, &radii);
				// `16.0` mirrors the rim-bead cutoff in `glass.wgsl`. For a
				// circular corner of radius `R`, a point inset by `d` along both
				// axes is at distance `(sqrt(2) - 1) * R + sqrt(2) * (d - R)` ->
				// safe inset `(1 - 1/sqrt(2)) * R + reach / sqrt(2) ≈ 0.293 * R +
				// 0.708 * reach`.
				let reach = Glass::band(radius).max(16.0);
				let max_r = [r.tl, r.tr, r.br, r.bl]
					.into_iter()
					.map(|c| c.x.max(c.y))
					.fold(0.0_f32, f32::max);
				let inset = reach.max(0.293 * max_r + 0.708 * reach) + 0.5;
				let inner = if shape.w > 2.0 * inset && shape.h > 2.0 * inset {
					[shape.x + inset, shape.y + inset, shape.right() - inset, shape.bottom() - inset]
				} else {
					[1.0, 1.0, -1.0, -1.0]
				};
				GlassShape {
					row: self.push_rrect_shape(shape, r),
					radius,
					short: shape.w.min(shape.h),
					inner,
				}
			},
		}
	}

	/// Plans `glass` over every slot of `src` (an atlas of extent `ext`,
	/// `scale` device px per logical px): the atlas's wide blur at low
	/// resolution, then the glass pass drawing each slot. With `release`,
	/// the blur returns to the pool once read.
	pub(super) fn glass(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		src: Tex,
		ext: [u32; 2],
		glass: &Glass,
		slots: &[GlassSlot],
		scale: f32,
		ops: &mut Vec<Op>,
		release: bool,
		tight: bool,
	) -> Tex {
		let faces: Vec<_> = slots
			.iter()
			.map(|slot| glass.face(slot.shape.short))
			.collect();
		let frosted = faces.iter().all(|f| f.tone[0] == 0.0 && f.tone[1] == 0.0);
		let sigma = glass.sigma() * scale;
		let (src_use, ext_use, folded) = if release && frosted {
			match self.fold_downsample(sh, device, src, ext, sigma, ops) {
				Some((t, w, f)) => (t, w, f as f32),
				None => (src, ext, 1.0),
			}
		} else {
			(src, ext, 1.0)
		};
		let (wide, _, blur_factor) =
			self.blur_low(sh, device, src_use, ext_use, sigma / folded, true, ops, release);
		let factor = blur_factor * folded;
		let target = Tex::Pool(self.acquire(sh, device, ext[0], ext[1]));
		let draws = slots
			.iter()
			.zip(&faces)
			.map(|(slot, face)| {
				let mut light = face.light;
				light[1] = Glass::band(slot.shape.radius);
				let [x, y, w, h] = slot.rect;
				let mut p = FParams::new(fmode::CUSTOM);
				p.row = slot.shape.row;
				slot.space.write(&mut p, scale, ext);
				p.v[0] = face.tone;
				p.v[1] = face.tint;
				p.v[2] = light;
				p.v[3] = [x as f32, y as f32, (x + w) as f32, (y + h) as f32];
				p.v[4] = [factor, face.cap, 0.0, 0.0];
				p.v[7] = slot.shape.inner;
				(self.push_fparams(p), if tight { slot.scissor } else { slot.rect })
			})
			.collect();
		ops.push(Op::Glass { target, extent: ext, src: src_use, aux: wide, slots: draws });
		if release && wide != src_use {
			self.release(wide);
		}
		if release && src_use != src {
			self.release(src_use);
		}
		target
	}
}
