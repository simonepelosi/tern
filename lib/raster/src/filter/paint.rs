use stencil_math::{Vec3, Vec4};
use stencil_svg::{CompositeOperator, FilterKind, LightSource, TransferFunction};
use tiny_skia::{BlendMode, Pixmap, PixmapPaint, Transform};

use super::{
	Grid, RenderError,
	image::{Image, Space, pack, unpack},
};

pub(super) fn composite(a: Vec4, b: Vec4, op: CompositeOperator) -> Vec4 {
	match op {
		CompositeOperator::Over => a + b * (1. - a.w),
		CompositeOperator::In => a * b.w,
		CompositeOperator::Out => a * (1. - b.w),
		CompositeOperator::Atop => a * b.w + b * (1. - a.w),
		CompositeOperator::Xor => a * (1. - b.w) + b * (1. - a.w),
		CompositeOperator::Lighter => a + b,
		CompositeOperator::Arithmetic { k1, k2, k3, k4 } => {
			a * b * k1 + a * k2 + b * k3 + Vec4::splat(k4)
		},
	}
}

pub(super) fn transfer(f: &TransferFunction, c: f32) -> f32 {
	match f {
		TransferFunction::Identity => c,
		TransferFunction::Table(v) if v.len() >= 2 => {
			let t = c * (v.len() - 1) as f32;
			let i = (t as usize).min(v.len() - 2);
			v[i] + (v[i + 1] - v[i]) * (t - i as f32)
		},
		TransferFunction::Discrete(v) if !v.is_empty() => {
			v[((c * v.len() as f32) as usize).min(v.len() - 1)]
		},
		TransferFunction::Table(_) | TransferFunction::Discrete(_) => c,
		TransferFunction::Linear { slope, intercept } => c * slope + intercept,
		TransferFunction::Gamma { amplitude, exponent, offset } => {
			c.powf(*exponent) * amplitude + offset
		},
	}
}

pub(super) fn blend(
	dst: &mut Image,
	src: &Image,
	backdrop: &Image,
	space: Space,
	blend_mode: BlendMode,
) -> Result<(), RenderError> {
	let linear;
	let source = if space.0 {
		let mut pixmap =
			Pixmap::new(src.pixmap.width(), src.pixmap.height()).ok_or(RenderError::Limit)?;
		for (i, px) in pixmap
			.data_mut()
			.as_chunks_mut::<4>()
			.0
			.iter_mut()
			.enumerate()
		{
			*px = pack(space.load(src, i));
		}
		for (i, px) in dst.bytes_mut().iter_mut().enumerate() {
			*px = pack(space.load(backdrop, i));
		}
		linear = pixmap;
		&linear
	} else {
		dst.bytes_mut().copy_from_slice(backdrop.bytes());
		&src.pixmap
	};
	let paint = PixmapPaint { blend_mode, ..PixmapPaint::default() };
	dst.pixmap
		.draw_pixmap(0, 0, source.as_ref(), &paint, Transform::identity(), None);
	if space.0 {
		for px in dst.bytes_mut() {
			*px = space.encode(unpack(*px));
		}
	}
	dst.clip();
	Ok(())
}

// SVG's boundary-specific Sobel kernels are central or one-sided differences
// smoothed along the perpendicular axis by the available part of [1, 2, 1].
fn normal(src: &Image, x: usize, y: usize, height: f32, grid: &Grid) -> Vec3 {
	if height == 0. {
		return Vec3::Z;
	}
	let b = src.bounds;
	if x < b.left || x >= b.right || y < b.top || y >= b.bottom {
		return Vec3::Z;
	}
	let l = x.saturating_sub(1).max(b.left);
	let r = (x + 1).min(b.right - 1);
	let t = y.saturating_sub(1).max(b.top);
	let d = (y + 1).min(b.bottom - 1);
	let alpha = |x: usize, y: usize| f32::from(src.bytes()[y * src.width() + x][3]);
	let mut dx = 0.;
	let mut dy = 0.;
	for j in t..=d {
		dx += (alpha(r, j) - alpha(l, j)) * if j == y { 2. } else { 1. };
	}
	for i in l..=r {
		dy += (alpha(i, d) - alpha(i, t)) * if i == x { 2. } else { 1. };
	}
	let nx = (r - l) as f32;
	let ny = (d - t) as f32;
	let k = -2. * height / 255.;
	Vec3::new(
		k * grid.local.sx * dx / (nx.max(1.) * (ny + 2.)),
		k * grid.local.sy * dy / (ny.max(1.) * (nx + 2.)),
		1.,
	)
	.normalize_or_zero()
}

pub(super) fn lighting(grid: &Grid, dst: &mut Image, src: &Image, space: Space, kind: &FilterKind) {
	let (surface, coefficient, power, color, light) = match *kind {
		FilterKind::DiffuseLighting {
			surface_scale,
			diffuse_constant,
			lighting_color,
			light_source,
			..
		} => (surface_scale, diffuse_constant, None, lighting_color, light_source),
		FilterKind::SpecularLighting {
			surface_scale,
			specular_constant,
			specular_exponent,
			lighting_color,
			light_source,
			..
		} => (surface_scale, specular_constant, Some(specular_exponent), lighting_color, light_source),
		_ => unreachable!(),
	};
	let rgb = space.ink(color, 1.).truncate();
	let mut spot = None;
	let source = match light {
		LightSource::Distant { azimuth, elevation } => {
			let (sa, ca) = azimuth.to_radians().sin_cos();
			let (se, ce) = elevation.to_radians().sin_cos();
			Vec3::new(ca * ce, sa * ce, se)
		},
		LightSource::Point { x, y, z } => Vec3::new(x, y, z),
		LightSource::Spot {
			x,
			y,
			z,
			points_at_x,
			points_at_y,
			points_at_z,
			specular_exponent,
			limiting_cone_angle,
		} => {
			let position = Vec3::new(x, y, z);
			let aim =
				(position - Vec3::new(points_at_x, points_at_y, points_at_z)).normalize_or_zero();
			let limit = limiting_cone_angle.map_or(0., |angle| angle.to_radians().cos());
			spot = Some((aim, limit, specular_exponent));
			position
		},
	};
	let ts = grid.local;
	dst.paint(space, |i, x, y| {
		let n = normal(src, x as usize, y as usize, surface, grid);
		let l = if matches!(light, LightSource::Distant { .. }) {
			source
		} else {
			let z = surface * f32::from(src.bytes()[i][3]) / 255.;
			(source - Vec3::new((x - ts.tx) / ts.sx, (y - ts.ty) / ts.sy, z)).normalize_or_zero()
		};
		let mut intensity = if let Some(power) = power {
			let half = (l + Vec3::Z).normalize_or_zero();
			if l == Vec3::ZERO && power > 0. {
				0.
			} else {
				n.dot(half).clamp(0., 1.).powf(power)
			}
		} else {
			n.dot(l).max(0.)
		} * coefficient;
		if let Some((aim, limit, focus)) = spot {
			let cosine = l.dot(aim).min(1.);
			intensity *= if cosine > 0. && cosine >= limit {
				cosine.powf(focus)
			} else {
				0.
			};
		}
		let lit = (rgb * intensity).clamp(Vec3::ZERO, Vec3::ONE);
		lit.extend(if power.is_some() {
			lit.max_element()
		} else {
			1.
		})
	});
}
