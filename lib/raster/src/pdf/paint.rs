//! PDF pattern coordinates are anchored to the initial page, not the current
//! path.

use stencil_color::Rgba;
use stencil_math::{Affine2, Rect, Vec2};
use stencil_pdf::{PdfPaint, Shading, ShadingKind, ShadingVertex, TilingPattern};
use tiny_skia::{Color, FilterQuality, Pattern, Pixmap, PixmapPaint, Shader, SpreadMode};

use super::{Ink, Limit, Painter, Result, Scratch, State, color, device, transform};

pub(super) enum Source<'a> {
	Solid(Color),
	Texture { surface: Scratch<'a, Pixmap>, to_user: Affine2, repeat: bool, alpha: f32 },
}

impl Source<'_> {
	pub(super) fn shader(&self) -> Shader<'_> {
		match self {
			Self::Solid(c) => Shader::SolidColor(*c),
			Self::Texture { surface, to_user, repeat, alpha } => Pattern::new(
				surface.value.as_ref(),
				if *repeat {
					SpreadMode::Repeat
				} else {
					SpreadMode::Pad
				},
				if *repeat {
					FilterQuality::Bilinear
				} else {
					FilterQuality::Nearest
				},
				*alpha,
				transform(*to_user),
			),
		}
	}
}

impl<'a> Painter<'a> {
	pub(super) fn source(
		&mut self,
		target: &Pixmap,
		state: &State<'a>,
		ink: &Ink,
		depth: usize,
	) -> Result<Source<'a>> {
		let alpha = ink.alpha;
		match &ink.paint {
			PdfPaint::Solid(c) => Ok(Source::Solid(color(c.fade(alpha)))),
			PdfPaint::Shading(shading) => Ok(Source::Texture {
				surface: self.shade(target, shading, state.base, true)?,
				to_user: state.matrix.inverse(),
				repeat: false,
				alpha,
			}),
			PdfPaint::Tiling(pattern) => self.pattern(state, pattern, alpha, depth),
		}
	}

	fn pattern(
		&mut self,
		state: &State<'a>,
		pattern: &TilingPattern,
		alpha: f32,
		depth: usize,
	) -> Result<Source<'a>> {
		let to_device = state.base * pattern.matrix;
		let step = Vec2::new(pattern.x_step.abs(), pattern.y_step.abs());
		let bbox = pattern.bbox;
		if bbox.is_empty() || !(step.x > 0.0 && step.y > 0.0) || !to_device.inverse().is_finite() {
			return Ok(Source::Solid(Color::TRANSPARENT));
		}
		// Rasterize one period, including the parts of neighboring cells
		// overlapping this period. Repetition then costs no operator replay.
		let width = (step.x * to_device.matrix2.x_axis.length()).ceil().max(1.0) as u32;
		let height = (step.y * to_device.matrix2.y_axis.length()).ceil().max(1.0) as u32;
		let cols = (bbox.w / step.x).ceil() as u32;
		let rows = (bbox.h / step.y).ceil() as u32;
		if cols.saturating_mul(rows) > 4096 || width > 8192 || height > 8192 {
			return Err(Limit);
		}
		let mut surface = self.pixmap(width, height)?;
		let scale = Affine2::from_scale(Vec2::new(width as f32 / step.x, height as f32 / step.y));
		let tile = scale * Affine2::from_translation(-bbox.origin());
		let tint = (!pattern.colored).then_some(pattern.color.unwrap_or(Rgba::BLACK));
		for y in (0..rows).rev() {
			for x in (0..cols).rev() {
				let offset = -Vec2::new(x as f32 * step.x, y as f32 * step.y);
				let mut cell = State::new(tile * Affine2::from_translation(offset), tint);
				if bbox.w != step.x || bbox.h != step.y {
					self.clip_rect(&surface.value, &mut cell, bbox)?;
				}
				self.run(&mut surface.value, &pattern.ops, cell, depth + 1)?;
			}
		}
		Ok(Source::Texture {
			surface,
			to_user: state.matrix.inverse() * to_device * tile.inverse(),
			repeat: true,
			alpha,
		})
	}

	pub(super) fn shade(
		&mut self,
		target: &Pixmap,
		shading: &Shading,
		base: Affine2,
		pattern: bool,
	) -> Result<Scratch<'a, Pixmap>> {
		let matrix = base * shading.matrix;
		let inverse = matrix.inverse();
		let mut surface = self.pixmap(target.width(), target.height())?;
		let dest = &mut surface.value;
		if !inverse.is_finite() {
			return Ok(surface);
		}
		if pattern && let Some(background) = shading.background {
			dest.fill(color(background));
		}
		match &shading.kind {
			ShadingKind::Axial { coords: [x0, y0, x1, y1], stops, extend, .. } => {
				let start = Vec2::new(*x0, *y0);
				let axis = Vec2::new(*x1, *y1) - start;
				let project = axis / axis.length_squared();
				gradient(dest, inverse, stops, *extend, |p| (p - start).dot(project));
			},
			ShadingKind::Radial { coords: [x0, y0, r0, x1, y1, r1], stops, extend, .. } => {
				let start = Vec2::new(*x0, *y0);
				let axis = Vec2::new(*x1, *y1) - start;
				let dr = *r1 - *r0;
				let a = axis.length_squared() - dr * dr;
				gradient(dest, inverse, stops, *extend, |p| {
					// |p - start - t*axis|² = (r0 + t*dr)². The larger
					// admissible root is painted last and therefore wins.
					let v = p - start;
					let b = v.dot(axis) + *r0 * dr;
					let c = v.length_squared() - *r0 * *r0;
					let valid = |t: f32| *r0 + t * dr >= 0.0 && (t <= 1.0 || extend[1]);
					if a == 0.0 {
						let t = c / (2.0 * b);
						return if valid(t) { t } else { f32::NAN };
					}
					let d = (b * b - a * c).sqrt().copysign(a);
					let high = (b + d) / a;
					let low = (b - d) / a;
					if valid(high) {
						high
					} else if valid(low) {
						low
					} else {
						f32::NAN
					}
				});
			},
			ShadingKind::Mesh { vertices, triangles } => {
				self.charge(triangles.len() as u64 * 64)?;
				for triangle in triangles {
					let vertices = triangle.map(|index| vertices[index as usize]);
					self.triangle(dest, matrix, vertices)?;
				}
			},
			ShadingKind::Function {
				domain: [x0, x1, y0, y1],
				matrix: domain,
				function,
				color_space,
			} => {
				// A PDF function can itself be a program. Evaluate on a fixed
				// grid and interpolate rather than executing once per output pixel.
				const N: u32 = 128;
				self.charge(u64::from(N * N) * 1024)?;
				let mut samples = self.pixmap(N, N)?;
				let step = Vec2::new((*x1 - *x0) / N as f32, (*y1 - *y0) / N as f32);
				let map = Affine2::from_translation(Vec2::new(*x0, *y0)) * Affine2::from_scale(step);
				for (i, pixel) in samples.value.data_mut().chunks_exact_mut(4).enumerate() {
					let p = map.transform_point2(center(i % N as usize, i / N as usize));
					let color = color_space.to_rgba(&function.eval(&[p.x, p.y]));
					pixel.copy_from_slice(&rgba(color));
				}
				let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() };
				dest.draw_pixmap(
					0,
					0,
					samples.value.as_ref(),
					&paint,
					transform(matrix * *domain * map),
					None,
				);
			},
		}
		if let Some(bbox) = shading.bbox {
			let mut state = State::new(matrix, None);
			self.clip_rect(dest, &mut state, bbox)?;
			if let Some(mask) = state.mask() {
				dest.apply_mask(mask);
			}
		}
		Ok(surface)
	}

	fn triangle(
		&mut self,
		dest: &mut Pixmap,
		matrix: Affine2,
		vertices: [ShadingVertex; 3],
	) -> Result {
		let [a, b, c] = vertices.map(|v| matrix.transform_point2(Vec2::from_array(v.pos)));
		let inverse = Affine2::from_cols(b - a, c - a, a).inverse();
		if !inverse.is_finite() {
			return Ok(());
		}
		let Some(bounds) = Rect::from_points([a, b, c]) else {
			return Ok(());
		};
		let bounds = bounds.intersect(&device(dest));
		if bounds.is_empty() {
			return Ok(());
		}
		let w = dest.width() as usize;
		let h = dest.height() as usize;
		let x = bounds.x.floor() as usize..(bounds.right().ceil() as usize).min(w);
		let y = bounds.y.floor() as usize..(bounds.bottom().ceil() as usize).min(h);
		self.charge(x.len() as u64 * y.len() as u64)?;
		let [a, b, c] = vertices.map(|v| v.color.0);
		for j in y {
			for i in x.clone() {
				let p = inverse.transform_point2(center(i, j));
				let z = 1.0 - p.x - p.y;
				if p.x >= -1e-5 && p.y >= -1e-5 && z >= -1e-5 {
					let color = Rgba(std::array::from_fn(|k| a[k] * z + b[k] * p.x + c[k] * p.y));
					let offset = (j * w + i) * 4;
					dest.data_mut()[offset..offset + 4].copy_from_slice(&rgba(color));
				}
			}
		}
		Ok(())
	}
}

fn center(x: usize, y: usize) -> Vec2 {
	Vec2::new(x as f32 + 0.5, y as f32 + 0.5)
}

fn rgba(c: Rgba) -> [u8; 4] {
	c.clamp().premultiply().to_premul_rgba8().0
}

fn gradient(
	dest: &mut Pixmap,
	inverse: Affine2,
	stops: &[(f32, Rgba)],
	extend: [bool; 2],
	position: impl Fn(Vec2) -> f32,
) {
	if stops.is_empty() {
		return;
	}
	let width = dest.width() as usize;
	for (index, pixel) in dest.data_mut().chunks_exact_mut(4).enumerate() {
		let t = position(inverse.transform_point2(center(index % width, index / width)));
		if !t.is_finite() || (t < 0.0 && !extend[0]) || (t > 1.0 && !extend[1]) {
			continue;
		}
		let i = stops.partition_point(|(s, _)| *s <= t);
		let (lo, a) = stops[i.saturating_sub(1)];
		let (hi, b) = stops[i.min(stops.len() - 1)];
		let value = if hi > lo {
			a.premultiply().lerp(b.premultiply(), (t - lo) / (hi - lo))
		} else {
			a.premultiply()
		};
		pixel.copy_from_slice(&value.to_premul_rgba8().0);
	}
}
