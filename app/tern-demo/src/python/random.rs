//! The Mersenne Twister, so a seed gives the numbers real Python gives.

/// How many words its state has.
const N: usize = 624;

/// MT19937.
pub(super) struct Twister {
	words: Box<[u32; N]>,
	at:    usize,
}

impl Twister {
	/// The generator `random.seed` makes of a key.
	pub(super) fn new(key: &[u32]) -> Self {
		let mut words = Box::new([0u32; N]);
		words[0] = 19_650_218;
		for i in 1..N {
			words[i] = 1_812_433_253u32
				.wrapping_mul(words[i - 1] ^ (words[i - 1] >> 30))
				.wrapping_add(i as u32);
		}
		let key = if key.is_empty() { &[0] } else { key };
		let (mut i, mut j) = (1, 0);
		for _ in 0..N.max(key.len()) {
			words[i] = (words[i] ^ (words[i - 1] ^ (words[i - 1] >> 30)).wrapping_mul(1_664_525))
				.wrapping_add(key[j])
				.wrapping_add(j as u32);
			i += 1;
			j += 1;
			if i >= N {
				words[0] = words[N - 1];
				i = 1;
			}
			if j >= key.len() {
				j = 0;
			}
		}
		for _ in 0..N - 1 {
			words[i] = (words[i] ^ (words[i - 1] ^ (words[i - 1] >> 30)).wrapping_mul(1_566_083_941))
				.wrapping_sub(i as u32);
			i += 1;
			if i >= N {
				words[0] = words[N - 1];
				i = 1;
			}
		}
		words[0] = 0x8000_0000;
		Self { words, at: N }
	}

	/// The next 32 bits.
	pub(super) fn next(&mut self) -> u32 {
		if self.at >= N {
			for i in 0..N {
				let y = (self.words[i] & 0x8000_0000) | (self.words[(i + 1) % N] & 0x7fff_ffff);
				let odd = if y & 1 == 0 { 0 } else { 0x9908_b0df };
				self.words[i] = self.words[(i + 397) % N] ^ (y >> 1) ^ odd;
			}
			self.at = 0;
		}
		let mut y = self.words[self.at];
		self.at += 1;
		y ^= y >> 11;
		y ^= (y << 7) & 0x9d2c_5680;
		y ^= (y << 15) & 0xefc6_0000;
		y ^ (y >> 18)
	}

	/// The next number of `random.random()`.
	pub(super) fn float(&mut self) -> f64 {
		let (a, b) = (self.next() >> 5, self.next() >> 6);
		(f64::from(a) * 67_108_864.0 + f64::from(b)) / 9_007_199_254_740_992.0
	}
}
