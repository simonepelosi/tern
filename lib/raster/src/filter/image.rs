use stencil_color::{Rgb8, linear_to_srgb, srgb_to_linear};
use stencil_math::{Rect, Vec2, Vec3, Vec4};
use stencil_svg::{Color, EdgeMode};
use tiny_skia::Pixmap;

use super::{Grid, RenderError};

#[derive(Clone, Copy)]
pub(super) struct Bounds {
	pub left:   usize,
	pub top:    usize,
	pub right:  usize,
	pub bottom: usize,
}

impl Bounds {
	pub fn full(grid: &Grid) -> Self {
		Self { left: 0, top: 0, right: grid.width as usize, bottom: grid.height as usize }
	}

	pub fn new(grid: &Grid, rect: Rect) -> Self {
		let t = grid.local;
		let left = ((t.sx * rect.x + t.tx).floor() as usize).min(grid.width as usize);
		let top = ((t.sy * rect.y + t.ty).floor() as usize).min(grid.height as usize);
		let right = ((t.sx * rect.right() + t.tx).ceil() as usize).min(grid.width as usize);
		let bottom = ((t.sy * rect.bottom() + t.ty).ceil() as usize).min(grid.height as usize);
		if rect.is_empty() {
			Self { left, top, right: left, bottom: top }
		} else {
			Self { left, top, right, bottom }
		}
	}

	pub fn empty(self) -> bool {
		self.right <= self.left || self.bottom <= self.top
	}
}

#[derive(Clone, Copy)]
pub(super) struct Space(pub bool);

pub(super) fn straight(c: Vec4) -> Vec4 {
	if c.w > 0. {
		(c.truncate() / c.w).extend(c.w)
	} else {
		Vec4::ZERO
	}
}

pub(super) fn premul(c: Vec4) -> Vec4 {
	let c = c.clamp(Vec4::ZERO, Vec4::ONE);
	(c.truncate() * c.w).extend(c.w)
}

pub(super) fn unpack(px: [u8; 4]) -> Vec4 {
	Vec4::from_array(px.map(f32::from)) * (1. / 255.)
}

pub(super) fn pack(c: Vec4) -> [u8; 4] {
	let a = c.w.clamp(0., 1.);
	(c.clamp(Vec4::ZERO, Vec4::splat(a)) * 255. + Vec4::splat(0.5))
		.to_array()
		.map(|v| v as u8)
}

impl Space {
	pub const SRGB: Self = Self(false);

	pub fn ink(self, color: Color, alpha: f32) -> Vec4 {
		let rgb = Vec3::from_array(color.resolve(Rgb8::BLACK).0.map(f32::from)) * (1. / 255.);
		let rgb = if self.0 { rgb.map(srgb_to_linear) } else { rgb };
		(rgb * alpha).extend(alpha)
	}

	pub fn decode(self, px: [u8; 4]) -> Vec4 {
		let c = unpack(px);
		if self.0 && px[3] != 0 {
			((c.truncate() / c.w).map(srgb_to_linear) * c.w).extend(c.w)
		} else {
			c
		}
	}

	pub fn encode(self, c: Vec4) -> [u8; 4] {
		let a = c.w.clamp(0., 1.);
		if self.0 && a > 0. {
			let rgb = (c.truncate() / a).clamp(Vec3::ZERO, Vec3::ONE);
			pack((rgb.map(linear_to_srgb) * a).extend(a))
		} else {
			pack(c)
		}
	}

	pub fn load(self, image: &Image, i: usize) -> Vec4 {
		self.decode(image.bytes()[i])
	}
}

pub(super) struct Image {
	pub pixmap: Pixmap,
	pub bounds: Bounds,
}

impl Image {
	pub fn new(grid: &Grid, bounds: Bounds) -> Result<Self, RenderError> {
		let pixmap = Pixmap::new(grid.width, grid.height).ok_or(RenderError::Limit)?;
		Ok(Self { pixmap, bounds })
	}

	pub fn width(&self) -> usize {
		self.pixmap.width() as usize
	}

	pub fn bytes(&self) -> &[[u8; 4]] {
		self.pixmap.data().as_chunks().0
	}

	pub fn bytes_mut(&mut self) -> &mut [[u8; 4]] {
		self.pixmap.data_mut().as_chunks_mut().0
	}

	pub fn paint(&mut self, space: Space, mut f: impl FnMut(usize, f32, f32) -> Vec4) {
		let b = self.bounds;
		let w = self.width();
		let pixels = self.bytes_mut();
		for y in b.top..b.bottom {
			for x in b.left..b.right {
				let index = y * w + x;
				pixels[index] = space.encode(f(index, x as f32, y as f32));
			}
		}
	}

	pub fn fill(&mut self, ink: Vec4) {
		let b = self.bounds;
		let w = self.width();
		let px = pack(ink);
		let pixels = self.bytes_mut();
		for y in b.top..b.bottom {
			pixels[y * w + b.left..y * w + b.right].fill(px);
		}
	}

	pub fn clip(&mut self) {
		let b = self.bounds;
		let w = self.width();
		let pixels = self.bytes_mut();
		pixels[..b.top * w].fill([0; 4]);
		pixels[b.bottom * w..].fill([0; 4]);
		if b.left > 0 || b.right < w {
			for row in pixels[b.top * w..b.bottom * w].chunks_exact_mut(w) {
				row[..b.left].fill([0; 4]);
				row[b.right..].fill([0; 4]);
			}
		}
	}

	pub fn texel(&self, x: i64, y: i64, edge: EdgeMode, space: Space) -> Vec4 {
		let b = self.bounds;
		if b.empty() {
			return Vec4::ZERO;
		}
		let wrap = |v: i64, lo: usize, hi: usize| {
			let n = (hi - lo) as i64;
			let offset = v.saturating_sub(lo as i64);
			let k = match edge {
				EdgeMode::None | EdgeMode::Duplicate => offset.clamp(0, n - 1),
				EdgeMode::Wrap => offset.rem_euclid(n),
				EdgeMode::Mirror => {
					let k = offset.rem_euclid(2 * n);
					k.min(2 * n - 1 - k)
				},
			};
			lo + k as usize
		};
		let (x, y) = if (b.left as i64..b.right as i64).contains(&x)
			&& (b.top as i64..b.bottom as i64).contains(&y)
		{
			(x as usize, y as usize)
		} else if edge == EdgeMode::None {
			return Vec4::ZERO;
		} else {
			(wrap(x, b.left, b.right), wrap(y, b.top, b.bottom))
		};
		space.load(self, y * self.width() + x)
	}

	pub fn sample(&self, p: Vec2) -> Vec4 {
		self.sample_in(p, EdgeMode::None, Space::SRGB)
	}

	pub fn sample_in(&self, p: Vec2, edge: EdgeMode, space: Space) -> Vec4 {
		let base = p.floor();
		let delta = p - base;
		let x = base.x as i64;
		let y = base.y as i64;
		let row = |y| {
			let a = self.texel(x, y, edge, space);
			if delta.x == 0. {
				a
			} else {
				a.lerp(self.texel(x.saturating_add(1), y, edge, space), delta.x)
			}
		};
		let top = row(y);
		if delta.y == 0. {
			top
		} else {
			top.lerp(row(y.saturating_add(1)), delta.y)
		}
	}
}
