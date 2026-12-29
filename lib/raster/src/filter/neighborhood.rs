use stencil_math::{Vec2, Vec4};
use stencil_svg::FilterKind;

use super::{
	Grid, RenderError,
	image::{Image, Space, straight},
};

enum Pass {
	Copy,
	Gaussian { weights: [f32; 7], radius: usize },
	Boxes([usize; 3]),
	Morphology { radius: usize, erode: bool },
}

impl Pass {
	fn gaussian(sigma: f32) -> Self {
		if sigma < 0.25 {
			return Self::Copy;
		}
		if sigma <= 2. {
			let radius = (sigma * 3.).ceil() as usize;
			let mut weights = [0.; 7];
			let mut sum = 0.;
			for (i, weight) in weights[..=radius].iter_mut().enumerate() {
				*weight = (-0.5 * (i as f32 / sigma).powi(2)).exp();
				sum += if i == 0 { *weight } else { 2. * *weight };
			}
			return Self::Gaussian { weights: weights.map(|w| w / sum), radius };
		}
		// Approximate large Gaussians with three odd-width sliding boxes.
		// A box of radius r has variance r(r+1)/3. Mix the two adjacent
		// radii whose total variances bracket the requested variance.
		let lower = ((sigma * sigma + 0.25).sqrt() - 0.5).floor();
		let extra =
			(3. * (sigma * sigma - lower * (lower + 1.)) / (2. * (lower + 1.))).round() as usize;
		let r = lower as usize;
		Self::Boxes(std::array::from_fn(|i| r.saturating_add(usize::from(i < extra))))
	}

	fn run(&self, a: &mut [Vec4], b: &mut [Vec4]) {
		match *self {
			Self::Copy => {},
			Self::Gaussian { weights, radius } => {
				for (i, value) in b.iter_mut().enumerate() {
					let mut sum = a[i] * weights[0];
					for (j, weight) in weights.iter().enumerate().take(radius + 1).skip(1) {
						if j <= i {
							sum += a[i - j] * *weight;
						}
						if i + j < a.len() {
							sum += a[i + j] * *weight;
						}
					}
					*value = sum;
				}
			},
			Self::Boxes([r1, r2, r3]) => {
				box_blur(a, b, r1);
				box_blur(b, a, r2);
				box_blur(a, b, r3);
			},
			Self::Morphology { radius, erode } => extrema(a, b, radius, erode),
		}
	}
}

fn box_blur(a: &[Vec4], b: &mut [Vec4], radius: usize) {
	let weight = (2. * radius as f32 + 1.).recip();
	let r = radius.min(a.len());
	let mut sum = a[..r].iter().fold(Vec4::ZERO, |s, &px| s + px);
	for (i, value) in b.iter_mut().enumerate() {
		if i + r < a.len() {
			sum += a[i + r];
		}
		if i > r {
			sum -= a[i - r - 1];
		}
		*value = sum * weight;
	}
}

// A centered window crosses at most one block boundary. Combining a suffix
// and a prefix gives all four channel extrema in constant work per pixel.
fn extrema(a: &mut [Vec4], b: &mut [Vec4], radius: usize, erode: bool) {
	let combine = |x: Vec4, y| if erode { x.min(y) } else { x.max(y) };
	let r = radius.min(a.len());
	let width = 2 * r + 1;
	for (block, suffix) in a.chunks_mut(width).zip(b.chunks_mut(width)) {
		let last = block.len() - 1;
		suffix[last] = block[last];
		for i in (0..last).rev() {
			suffix[i] = combine(block[i], suffix[i + 1]);
		}
		for i in 1..=last {
			block[i] = combine(block[i - 1], block[i]);
		}
	}
	for i in 0..a.len() {
		a[i] = if erode && (i < r || i + r >= a.len()) {
			Vec4::ZERO
		} else if i < r {
			a[(i + r).min(a.len() - 1)]
		} else if i + r >= a.len() {
			b[i - r]
		} else {
			combine(b[i - r], a[i + r])
		};
	}
}

fn sweep(
	dst: &mut Image,
	src: &Image,
	space: Space,
	axes: [Pass; 2],
	alpha_only: bool,
) -> Result<(), RenderError> {
	let width = src.width();
	let height = src.pixmap.height() as usize;
	if matches!(axes, [Pass::Copy, Pass::Copy]) {
		dst.bytes_mut().copy_from_slice(src.bytes());
		dst.clip();
		return Ok(());
	}
	let longest = width.max(height);
	if longest > 1024 * 1024 {
		return Err(RenderError::Limit);
	}
	let mut line = vec![Vec4::ZERO; longest];
	let mut tmp = vec![Vec4::ZERO; longest];
	let mut first = true;
	for (axis, pass) in axes.iter().enumerate() {
		if matches!(pass, Pass::Copy) {
			continue;
		}
		let (count, len, step, stride) = if axis == 0 {
			(height, width, width, 1)
		} else {
			(width, height, 1, width)
		};
		let pixels = dst.bytes_mut();
		for n in 0..count {
			let start = n * step;
			for (i, value) in line[..len].iter_mut().enumerate() {
				let index = start + i * stride;
				let px = if first {
					src.bytes()[index]
				} else {
					pixels[index]
				};
				*value = if alpha_only {
					Vec4::new(0., 0., 0., px[3] as f32 / 255.)
				} else {
					space.decode(px)
				};
			}
			pass.run(&mut line[..len], &mut tmp[..len]);
			let result = if matches!(pass, Pass::Morphology { .. }) {
				&line
			} else {
				&tmp
			};
			for (i, &v) in result[..len].iter().enumerate() {
				pixels[start + i * stride] = space.encode(v);
			}
		}
		first = false;
	}
	dst.clip();
	Ok(())
}

pub(super) fn blur(
	dst: &mut Image,
	src: &Image,
	sigma: Vec2,
	space: Space,
	alpha_only: bool,
) -> Result<(), RenderError> {
	sweep(dst, src, space, sigma.to_array().map(Pass::gaussian), alpha_only)
}

pub(super) fn morphology(
	dst: &mut Image,
	src: &Image,
	radius: Vec2,
	space: Space,
	erode: bool,
) -> Result<(), RenderError> {
	let axes = radius.to_array().map(|r| match r.round() as usize {
		0 => Pass::Copy,
		radius => Pass::Morphology { radius, erode },
	});
	sweep(dst, src, space, axes, false)
}

pub(super) fn convolve(grid: &Grid, dst: &mut Image, src: &Image, space: Space, kind: &FilterKind) {
	let FilterKind::ConvolveMatrix {
		order_x,
		kernel,
		kernel_unit_length,
		divisor,
		bias,
		target_x,
		target_y,
		edge_mode,
		preserve_alpha,
		..
	} = kind
	else {
		unreachable!()
	};
	let unit = kernel_unit_length.map_or(Vec2::ONE, |[x, y]| grid.scale(x, y));
	let origin = Vec2::new(*target_x as f32, *target_y as f32);
	let order = *order_x as usize;
	dst.paint(space, |index, x, y| {
		let p = Vec2::new(x, y);
		let mut sum = Vec4::ZERO;
		// SVG rotates the coefficient matrix by 180 degrees before applying it.
		for (i, &coefficient) in kernel.iter().rev().enumerate() {
			if coefficient == 0. {
				continue;
			}
			let k = Vec2::new((i % order) as f32, (i / order) as f32);
			let tap = src.sample_in(p + (k - origin) * unit, *edge_mode, space);
			sum += (if *preserve_alpha { straight(tap) } else { tap }) * coefficient;
		}
		sum /= *divisor;
		let alpha = if *preserve_alpha {
			src.bytes()[index][3] as f32 / 255.
		} else {
			sum.w + bias
		};
		let rgb = sum.truncate() + stencil_math::Vec3::splat(bias * alpha);
		(if *preserve_alpha { rgb * alpha } else { rgb }).extend(alpha)
	});
}
