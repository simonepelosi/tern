use stencil_math::{Vec2, Vec4};

use super::image::premul;

// Gradient components are packed across RGBA so all four noise fields use
// the same permutation lookups, interpolation weights and lattice coordinates.
pub(super) struct Noise {
	permutation: [u8; 256],
	gradients:   [[Vec4; 2]; 256],
	frequency:   Vec2,
	period:      Vec2,
	octaves:     u32,
	fractal:     bool,
}

impl Noise {
	pub fn new(
		seed: i32,
		mut frequency: Vec2,
		tile: Option<Vec2>,
		octaves: u32,
		fractal: bool,
	) -> Self {
		// The SVG turbulence algorithm specifies this exact Park–Miller sequence.
		const MODULUS: i64 = 2_147_483_647;
		let mut state = i64::from(seed);
		state = if state <= 0 {
			1 - state % (MODULUS - 1)
		} else {
			state.min(MODULUS - 1)
		};
		let mut random = || {
			state = state * 16807 % MODULUS;
			state as usize
		};
		let mut gradients = [[Vec4::ZERO; 2]; 256];
		for channel in 0..4 {
			for gradient in &mut gradients {
				let mut component = || (random() % 512) as f32 - 256.;
				let v = Vec2::new(component(), component()).normalize_or_zero();
				gradient[0][channel] = v.x;
				gradient[1][channel] = v.y;
			}
		}
		let mut permutation = std::array::from_fn(|i| i as u8);
		for i in (1..256).rev() {
			permutation.swap(i, random() % 256);
		}
		let mut period = Vec2::ZERO;
		if let Some(tile) = tile {
			for axis in 0..2 {
				let count = frequency[axis] * tile[axis];
				if count > 0. {
					let low = count.floor();
					let high = count.ceil();
					let cells = if count / low < high / count {
						low
					} else {
						high
					};
					period[axis] = cells;
					frequency[axis] = cells / tile[axis];
				}
			}
		}
		// After nine octaves the amplitude is below one storage unit.
		Self { permutation, gradients, frequency, period, octaves: octaves.min(9), fractal }
	}

	fn field(&self, p: Vec2, period: Vec2) -> Vec4 {
		let base = p.floor();
		let t = p - base;
		let fade = t * t * (Vec2::splat(3.) - t * 2.);
		let lattice = |i: f32, period: f32| {
			let cell = if period > 0. { i.rem_euclid(period) } else { i };
			(cell as i64 & 255) as usize
		};
		let left = self.permutation[lattice(base.x, period.x)] as usize;
		let right = self.permutation[lattice(base.x + 1., period.x)] as usize;
		let row = |j: f32| {
			let y = lattice(base.y + j, period.y);
			let dot = |x: usize, dx: f32| {
				let [gx, gy] = self.gradients[self.permutation[(x + y) & 255] as usize];
				gx * dx + gy * (t.y - j)
			};
			dot(left, t.x).lerp(dot(right, t.x - 1.), fade.x)
		};
		row(0.).lerp(row(1.), fade.y)
	}

	pub fn at(&self, p: Vec2) -> Vec4 {
		let mut at = p * self.frequency;
		let mut period = self.period;
		let mut sum = Vec4::ZERO;
		let mut weight = 1.;
		for _ in 0..self.octaves {
			let value = self.field(at, period);
			sum += (if self.fractal { value } else { value.abs() }) * weight;
			at *= 2.;
			period *= 2.;
			weight *= 0.5;
		}
		premul(if self.fractal {
			(sum + Vec4::ONE) * 0.5
		} else {
			sum
		})
	}
}
