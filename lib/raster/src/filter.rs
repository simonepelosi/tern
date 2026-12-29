//! SVG filters run in the filtered element's axes, on a pixel grid at device
//! resolution. Intermediate images store premultiplied sRGB; operations that
//! combine colors decode into their own working space before doing arithmetic.

use std::collections::HashMap;

use stencil_math::{Rect, Vec2, Vec4};
use stencil_svg::{
	ColorInterpolation, Filter, FilterImageKind, FilterInput, FilterKind, FilterPrimitive,
	MorphologyOperator, TurbulenceKind,
};
use tiny_skia::{Color, FilterQuality, Pixmap, PixmapPaint, Transform};

use self::image::{Bounds, Image, Space, straight};
use crate::RenderError;

mod image;
mod neighborhood;
mod noise;
mod paint;
#[cfg(test)]
mod tests;

// Limits cover live planes (including temporary planes), not the sum of all
// allocations. A long chain of single-input operations only needs two planes.
const MAX_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_WORK: u64 = 512 * 1024 * 1024;
const MAX_EDGES: usize = 65536;

struct Grid {
	width:  u32,
	height: u32,
	local:  Transform,
	device: Transform,
}

impl Grid {
	fn new(rect: Rect, ts: Transform, target: &Pixmap) -> Result<Option<Self>, RenderError> {
		let Some(inverse) = ts.invert() else {
			return Ok(None);
		};
		let sx = ts.sx.hypot(ts.ky);
		let sy = ts.kx.hypot(ts.sy);
		let viewport =
			tiny_skia::Rect::from_xywh(0., 0., target.width() as f32, target.height() as f32)
				.and_then(|r| r.transform(inverse))
				.ok_or(RenderError::Limit)?;
		let rect = rect.intersect(&Rect::new(
			viewport.x(),
			viewport.y(),
			viewport.width(),
			viewport.height(),
		));
		if rect.is_empty() {
			return Ok(None);
		}
		// Preserve subpixel translation. In the common scale/translation case
		// both copies between device and filter space are integer translations.
		let aligned = ts.sx > 0. && ts.sy > 0. && ts.kx == 0. && ts.ky == 0.;
		let (tx, ty) = if aligned { (ts.tx, ts.ty) } else { (0., 0.) };
		let x = (rect.x * sx + tx).floor();
		let y = (rect.y * sy + ty).floor();
		let width = ((rect.right() * sx + tx).ceil() - x) as u32;
		let height = ((rect.bottom() * sy + ty).ceil() - y) as u32;
		if width == 0 || height == 0 {
			return Ok(None);
		}
		if u64::from(width) * u64::from(height) > MAX_PIXELS {
			return Err(RenderError::Limit);
		}
		let local = Transform::from_row(sx, 0., 0., sy, tx - x, ty - y);
		let device = if aligned {
			Transform::from_translate(x, y)
		} else {
			ts.pre_concat(local.invert().ok_or(RenderError::Limit)?)
		};
		Ok(Some(Self { width, height, local, device }))
	}

	fn scale(&self, x: f32, y: f32) -> Vec2 {
		Vec2::new(x * self.local.sx, y * self.local.sy)
	}

	fn draw(src: &Pixmap, dst: &mut Pixmap, transform: Transform) {
		let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };
		dst.draw_pixmap(0, 0, src.as_ref(), &paint, transform, None);
	}
}

const GRAPHIC: usize = 0;
const ALPHA: usize = 1;
const FIRST: usize = 2;

fn inputs(kind: &FilterKind, mut visit: impl FnMut(&FilterInput)) {
	use FilterKind::*;
	match kind {
		Blend { input1, input2, .. }
		| Composite { input1, input2, .. }
		| DisplacementMap { input1, input2, .. } => {
			visit(input1);
			visit(input2);
		},
		ColorMatrix { input, .. }
		| ComponentTransfer { input, .. }
		| ConvolveMatrix { input, .. }
		| DiffuseLighting { input, .. }
		| SpecularLighting { input, .. }
		| DropShadow { input, .. }
		| GaussianBlur { input, .. }
		| Morphology { input, .. }
		| Offset { input, .. }
		| Tile { input } => visit(input),
		Merge { inputs } => inputs.iter().for_each(visit),
		Flood { .. } | Image { .. } | Turbulence { .. } => {},
	}
}

#[derive(Default)]
struct Slot {
	inputs: std::ops::Range<usize>,
	uses:   usize,
	image:  Option<Image>,
}

pub(crate) fn apply(
	filter: &Filter,
	ts: Transform,
	target: &mut Pixmap,
) -> Result<(), RenderError> {
	let Some(grid) = Grid::new(filter.rect, ts, target)? else {
		target.fill(Color::TRANSPARENT);
		return Ok(());
	};
	if filter.primitives.is_empty() {
		target.fill(Color::TRANSPARENT);
		return Ok(());
	}
	if filter.primitives.len() > MAX_EDGES {
		return Err(RenderError::Limit);
	}
	let count = FIRST + filter.primitives.len();
	let mut slots: Vec<_> = (0..count).map(|_| Slot::default()).collect();
	let mut names = HashMap::new();
	let mut edges = Vec::new();
	for (i, p) in filter.primitives.iter().enumerate() {
		let index = i + FIRST;
		let start = edges.len();
		inputs(&p.kind, |input| {
			if edges.len() <= MAX_EDGES {
				edges.push(match input {
					FilterInput::SourceGraphic => GRAPHIC,
					FilterInput::SourceAlpha => ALPHA,
					FilterInput::Reference(name) => names
						.get(name.as_str())
						.copied()
						.unwrap_or(if i == 0 { GRAPHIC } else { index - 1 }),
				});
			}
		});
		if edges.len() > MAX_EDGES {
			return Err(RenderError::Limit);
		}
		slots[index].inputs = start..edges.len();
		if !p.result.is_empty() {
			names.insert(p.result.as_str(), index);
		}
	}
	slots[count - 1].uses = 1;
	for i in (FIRST..count).rev() {
		if slots[i].uses != 0 {
			for &index in &edges[slots[i].inputs.clone()] {
				slots[index].uses += 1;
			}
		}
	}
	let area = u64::from(grid.width) * u64::from(grid.height);
	let mut live = 0_u64;
	let mut work = 0_u64;
	for i in 0..count {
		if slots[i].uses == 0 {
			continue;
		}
		let indices = &edges[slots[i].inputs.clone()];
		let primitive = i.checked_sub(FIRST).map(|n| &filter.primitives[n]);
		let (scratch, cost) = match primitive.map(|p| &p.kind) {
			Some(
				FilterKind::GaussianBlur { .. }
				| FilterKind::DropShadow { .. }
				| FilterKind::Morphology { .. },
			) => (1, 6),
			Some(FilterKind::Blend { .. }) => (1, 2),
			Some(FilterKind::ConvolveMatrix { kernel, .. }) => (0, kernel.len() as u64),
			Some(FilterKind::Turbulence { num_octaves, .. }) => {
				(0, u64::from((*num_octaves).min(9)) * 4)
			},
			Some(FilterKind::DiffuseLighting { .. } | FilterKind::SpecularLighting { .. }) => (0, 9),
			_ => (0, indices.len().max(1) as u64),
		};
		live += 1;
		work = work.saturating_add(area.saturating_mul(cost));
		if (live + scratch) * area > MAX_PIXELS || work > MAX_WORK {
			return Err(RenderError::Limit);
		}
		let bounds = primitive.map_or_else(|| Bounds::full(&grid), |p| Bounds::new(&grid, p.rect));
		let mut dst = Image::new(&grid, bounds)?;
		if let Some(p) = primitive {
			if !bounds.empty() {
				evaluate(&grid, p, &mut dst, indices, &slots)?;
			}
		} else {
			Grid::draw(target, &mut dst.pixmap, grid.device.invert().ok_or(RenderError::Limit)?);
			if i == ALPHA {
				for px in dst.bytes_mut() {
					*px = [0, 0, 0, px[3]];
				}
			}
		}
		for &index in indices {
			slots[index].uses -= 1;
			if slots[index].uses == 0 {
				slots[index].image = None;
				live -= 1;
			}
		}
		slots[i].image = Some(dst);
	}
	let result = slots[count - 1].image.as_ref().unwrap();
	target.fill(Color::TRANSPARENT);
	Grid::draw(&result.pixmap, target, grid.device);
	Ok(())
}

fn evaluate(
	grid: &Grid,
	p: &FilterPrimitive,
	dst: &mut Image,
	indices: &[usize],
	slots: &[Slot],
) -> Result<(), RenderError> {
	use FilterKind::*;
	let input = |i: usize| slots[indices[i]].image.as_ref().unwrap();
	let space = Space(p.color_interpolation == ColorInterpolation::LinearRGB);
	match &p.kind {
		Flood { color, opacity } => {
			let ink = Space::SRGB.ink(*color, *opacity);
			dst.fill(ink);
		},
		Image { data, aspect, rendering_mode } => {
			match data {
				FilterImageKind::Use(group) => crate::svg::render_group(
					group,
					grid.local.pre_translate(p.rect.x, p.rect.y),
					&mut dst.pixmap,
				)?,
				FilterImageKind::Image(image) => crate::svg::render_image(
					image,
					p.rect,
					*aspect,
					*rendering_mode,
					grid.local,
					&mut dst.pixmap,
				)?,
			}
			dst.clip();
		},
		Blend { mode, .. } => paint::blend(dst, input(0), input(1), space, crate::blend(*mode))?,
		Composite { operator, .. } => dst.paint(space, |i, _, _| {
			paint::composite(space.load(input(0), i), space.load(input(1), i), *operator)
		}),
		Merge { .. } => dst.paint(space, |i, _, _| {
			let mut sum = Vec4::ZERO;
			for n in (0..indices.len()).rev() {
				sum += space.load(input(n), i) * (1. - sum.w);
				if sum.w >= 1. {
					break;
				}
			}
			sum
		}),
		ColorMatrix { kind, .. } => {
			let rows = kind.rows();
			dst.paint(space, |i, _, _| {
				let c = straight(space.load(input(0), i));
				let rgba = rows.map(|[r, g, b, a, bias]| Vec4::new(r, g, b, a).dot(c) + bias);
				image::premul(Vec4::from_array(rgba))
			});
		},
		ComponentTransfer { func_r, func_g, func_b, func_a, .. } => {
			let funcs = [func_r, func_g, func_b, func_a];
			dst.paint(space, |i, _, _| {
				let rgba = straight(space.load(input(0), i)).to_array();
				image::premul(Vec4::from_array(std::array::from_fn(|j| {
					paint::transfer(funcs[j], rgba[j])
				})))
			});
		},
		Offset { dx, dy, .. } => {
			let delta = grid.scale(*dx, *dy);
			dst.paint(Space::SRGB, |_, x, y| input(0).sample(Vec2::new(x, y) - delta));
		},
		Tile { .. } => dst.paint(Space::SRGB, |_, x, y| {
			input(0).texel(x as i64, y as i64, stencil_svg::EdgeMode::Wrap, Space::SRGB)
		}),
		DisplacementMap { x_channel, y_channel, scale, .. } => {
			let scale = grid.scale(*scale, *scale);
			dst.paint(Space::SRGB, |i, x, y| {
				let map = straight(space.load(input(1), i)).to_array();
				let delta =
					Vec2::new(map[*x_channel as usize], map[*y_channel as usize]) - Vec2::splat(0.5);
				input(0).sample(Vec2::new(x, y) + delta * scale)
			});
		},
		GaussianBlur { std_dev_x, std_dev_y, .. } | DropShadow { std_dev_x, std_dev_y, .. } => {
			let sigma = grid.scale(*std_dev_x, *std_dev_y);
			if let DropShadow { dx, dy, color, opacity, .. } = p.kind {
				let mut blur = self::image::Image::new(grid, Bounds::full(grid))?;
				neighborhood::blur(&mut blur, input(0), sigma, Space::SRGB, true)?;
				let delta = grid.scale(dx, dy);
				let ink = space.ink(color, opacity);
				dst.paint(space, |i, x, y| {
					let src = space.load(input(0), i);
					src + ink * (blur.sample(Vec2::new(x, y) - delta).w * (1. - src.w))
				});
			} else {
				neighborhood::blur(dst, input(0), sigma, space, false)?;
			}
		},
		Morphology { operator, radius_x, radius_y, .. } => neighborhood::morphology(
			dst,
			input(0),
			grid.scale(*radius_x, *radius_y),
			space,
			*operator == MorphologyOperator::Erode,
		)?,
		ConvolveMatrix { .. } => neighborhood::convolve(grid, dst, input(0), space, &p.kind),
		DiffuseLighting { .. } | SpecularLighting { .. } => {
			paint::lighting(grid, dst, input(0), space, &p.kind)
		},
		Turbulence { base_frequency_x, base_frequency_y, num_octaves, seed, stitch_tiles, kind } => {
			let freq = Vec2::new(*base_frequency_x, *base_frequency_y);
			let noise = noise::Noise::new(
				*seed,
				freq,
				(*stitch_tiles).then_some(Vec2::new(p.rect.w, p.rect.h)),
				*num_octaves,
				*kind == TurbulenceKind::FractalNoise,
			);
			let origin = Vec2::new(grid.local.tx, grid.local.ty);
			let unit = Vec2::ONE / grid.scale(1., 1.);
			dst.paint(space, |_, x, y| {
				noise.at((Vec2::new(x, y) + Vec2::splat(0.5) - origin) * unit + Vec2::splat(0.5))
			});
		},
	}
	Ok(())
}
