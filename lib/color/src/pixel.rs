//! 8-bit sRGB colors: [`Rgb8`], straight-alpha [`Rgba8`] and premultiplied
//! [`PremulRgba8`].
//!
//! Each is `#[repr(transparent)]` over its byte array and [`bytemuck::Pod`],
//! so a tightly packed buffer reinterprets as a pixel slice in place
//! (`bytemuck::cast_slice::<u8, Rgba8>(&bytes)`). They print as CSS hex
//! (`#rrggbb`, `#rrggbbaa`) and [`Rgba8::parse_hex`] reads the CSS hex forms.

use std::fmt;

use bytemuck::{Pod, Zeroable};

/// An opaque sRGB color, 8 bits per channel.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Pod, Zeroable)]
pub struct Rgb8(pub [u8; 3]);

/// The ink bucket for LCD text coverage, using the top three bits of each sRGB
/// channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LcdInk([u8; 3]);

impl LcdInk {
	/// The red, green and blue pre-blend table indices, each in `0..=7`.
	pub const fn tables(self) -> [u8; 3] {
		self.0
	}
}

impl From<Rgb8> for LcdInk {
	fn from(ink: Rgb8) -> Self {
		Self(ink.0.map(|channel| channel >> 5))
	}
}

/// A straight-alpha (unassociated) sRGB color, 8 bits per channel.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Pod, Zeroable)]
pub struct Rgba8(pub [u8; 4]);

/// A premultiplied-alpha (associated) sRGB color, 8 bits per channel: each
/// color channel is at most the alpha.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Pod, Zeroable)]
pub struct PremulRgba8(pub [u8; 4]);

impl Rgb8 {
	/// Black.
	pub const BLACK: Self = Self([0; 3]);
	/// White.
	pub const WHITE: Self = Self([255; 3]);

	/// The color with channels `r`, `g`, `b`.
	#[inline]
	pub const fn new(r: u8, g: u8, b: u8) -> Self {
		Self([r, g, b])
	}

	/// The color of a `0xRRGGBB` literal (higher bits are ignored).
	#[inline]
	pub const fn from_u32(rgb: u32) -> Self {
		Self([(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8])
	}

	/// The color as a `0xRRGGBB` integer.
	#[inline]
	pub const fn to_u32(self) -> u32 {
		let [r, g, b] = self.0;
		(r as u32) << 16 | (g as u32) << 8 | b as u32
	}

	/// Red.
	#[inline]
	pub const fn r(self) -> u8 {
		self.0[0]
	}

	/// Green.
	#[inline]
	pub const fn g(self) -> u8 {
		self.0[1]
	}

	/// Blue.
	#[inline]
	pub const fn b(self) -> u8 {
		self.0[2]
	}

	/// The color with alpha `a`.
	#[inline]
	pub const fn with_alpha(self, a: u8) -> Rgba8 {
		let [r, g, b] = self.0;
		Rgba8([r, g, b, a])
	}

	/// The color, fully opaque.
	#[inline]
	pub const fn opaque(self) -> Rgba8 {
		self.with_alpha(255)
	}

	/// ITU-R BT.601 luma of the gamma-encoded channels, in `0..=1` (the
	/// lightness measure terminals use to call a theme dark).
	pub fn luma(self) -> f64 {
		let [r, g, b] = self.0.map(f64::from);
		(0.299 * r + 0.587 * g + 0.114 * b) / 255.0
	}

	/// WCAG 2 relative luminance of the color, in `0..=1`: the linear-light
	/// sRGB channels weighted by their share of `Y` (black 0, white 1).
	pub fn relative_luminance(self) -> f64 {
		let [r, g, b] = self.0.map(|c| crate::srgb_to_linear(f64::from(c) / 255.0));
		0.2126f64.mul_add(r, 0.7152f64.mul_add(g, 0.0722 * b))
	}

	/// WCAG 2 contrast ratio between the two colors, `1..=21` (either
	/// order): 4.5 is AA for body text, 3 for large text and UI marks.
	pub fn contrast(self, other: Self) -> f64 {
		let (a, b) = (self.relative_luminance(), other.relative_luminance());
		(a.max(b) + 0.05) / (a.min(b) + 0.05)
	}

	/// The color relit to read on `bg` with at least `min` WCAG contrast.
	///
	/// Unchanged when it already does; otherwise lighter on a dark background
	/// (darker on a light one) at its own hue and chroma, in the fewest of 24
	/// lightness steps that pass; white (black) when none does.
	pub fn with_contrast(self, bg: Self, min: f64) -> Self {
		const STEPS: u32 = 24;
		if self.contrast(bg) >= min {
			return self;
		}
		// Where the contrast to black equals the contrast to white.
		let dark = bg.relative_luminance() < 0.179;
		let crate::Oklch([l, c, h]) = self.to_oklch();
		for step in 1..=STEPS {
			let t = f64::from(step) / f64::from(STEPS);
			let lightness = if dark {
				(1.0 - l).mul_add(t, l)
			} else {
				l * (1.0 - t)
			};
			let candidate = Self::from_oklch(crate::Oklch([lightness, c, h]));
			if candidate.contrast(bg) >= min {
				return candidate;
			}
		}
		if dark { Self::WHITE } else { Self::BLACK }
	}

	/// The sRGB byte color of an Oklch color, its chroma reduced until it
	/// fits the sRGB gamut (CSS Color 4 gamut mapping).
	pub fn from_oklch(color: crate::Oklch) -> Self {
		crate::kitty::oklch_to_rgb8(color)
	}

	/// The color in Oklch (`[L, C, H]`, `L` in `0..=1`, hue in degrees).
	pub fn to_oklch(self) -> crate::Oklch {
		use crate::ColorSpace;
		crate::Srgb(self.0.map(|c| f64::from(c) / 255.0)).to()
	}
}

impl Rgba8 {
	/// Transparent black.
	pub const TRANSPARENT: Self = Self([0; 4]);

	/// The color with channels `r`, `g`, `b` and alpha `a`.
	#[inline]
	pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
		Self([r, g, b, a])
	}

	/// The color of a `0xRRGGBBAA` literal.
	#[inline]
	pub const fn from_u32(rgba: u32) -> Self {
		Self(rgba.to_be_bytes())
	}

	/// The color channels without alpha.
	#[inline]
	pub const fn rgb(self) -> Rgb8 {
		let [r, g, b, _] = self.0;
		Rgb8([r, g, b])
	}

	/// Alpha (255 is opaque).
	#[inline]
	pub const fn a(self) -> u8 {
		self.0[3]
	}

	/// A packed RGBA8 byte buffer (a codec's or rasterizer's output) as
	/// pixels: reinterpreted in place when the allocation holds a whole
	/// number of pixels, copied otherwise (a trailing partial pixel is
	/// zero-padded). The reverse, pixels to bytes, is `bytemuck::cast_vec`.
	pub fn vec_from_bytes(bytes: Vec<u8>) -> Vec<Self> {
		cast_vec(bytes)
	}

	/// Premultiplies the color channels by alpha, rounded.
	#[inline]
	pub const fn premultiply(self) -> PremulRgba8 {
		let [r, g, b, a] = self.0;
		PremulRgba8([mul8(r, a), mul8(g, a), mul8(b, a), a])
	}

	/// Parses CSS hex notation, `#` optional: `rgb`, `rgba`, `rrggbb` or
	/// `rrggbbaa`, either case. `None` for any other length or a non-hex
	/// digit.
	pub fn parse_hex(text: &str) -> Option<Self> {
		let digits = text.strip_prefix('#').unwrap_or(text).as_bytes();
		let digit = |i: usize| char::from(digits[i]).to_digit(16).map(|d| d as u8);
		let short = |i: usize| digit(i).map(|d| d * 0x11);
		let pair = |i: usize| Some(digit(2 * i)? << 4 | digit(2 * i + 1)?);
		Some(Self(match digits.len() {
			3 => [short(0)?, short(1)?, short(2)?, 255],
			4 => [short(0)?, short(1)?, short(2)?, short(3)?],
			6 => [pair(0)?, pair(1)?, pair(2)?, 255],
			8 => [pair(0)?, pair(1)?, pair(2)?, pair(3)?],
			_ => return None,
		}))
	}
}

impl From<Rgb8> for Rgba8 {
	#[inline]
	fn from(rgb: Rgb8) -> Self {
		rgb.opaque()
	}
}

impl PremulRgba8 {
	/// A packed premultiplied RGBA8 byte buffer (a rasterizer's output) as
	/// pixels, like [`Rgba8::vec_from_bytes`].
	pub fn vec_from_bytes(bytes: Vec<u8>) -> Vec<Self> {
		cast_vec(bytes)
	}

	/// Divides the color channels by alpha, rounded; a fully transparent
	/// pixel becomes [`Rgba8::TRANSPARENT`], and channels larger than alpha
	/// (invalid premultiplied data) saturate at 255.
	#[inline]
	pub const fn unpremultiply(self) -> Rgba8 {
		/// One channel divided by alpha `a` (`1..=254`).
		const fn un(c: u8, a: u16) -> u8 {
			let straight = (c as u16 * 255 + a / 2) / a;
			if straight > 255 { 255 } else { straight as u8 }
		}
		let [r, g, b, alpha] = self.0;
		let a = alpha as u16;
		Rgba8(match alpha {
			0 => [0; 4],
			255 => self.0,
			_ => [un(r, a), un(g, a), un(b, a), alpha],
		})
	}
}

impl fmt::Display for Rgb8 {
	/// `#rrggbb`.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let [r, g, b] = self.0;
		write!(f, "#{r:02x}{g:02x}{b:02x}")
	}
}

impl fmt::Display for Rgba8 {
	/// `#rrggbbaa`.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let [r, g, b, a] = self.0;
		write!(f, "#{r:02x}{g:02x}{b:02x}{a:02x}")
	}
}

/// `bytes` as pixels of `P`, in place when the allocation allows.
fn cast_vec<P: Pod>(bytes: Vec<u8>) -> Vec<P> {
	bytemuck::allocation::try_cast_vec(bytes)
		.unwrap_or_else(|(_, bytes)| bytemuck::allocation::pod_collect_to_vec(&bytes))
}

/// `value × factor / 255`, rounded: the product of two bytes read as
/// fractions of 255 (alpha premultiplication, CMYK ink scaling).
#[inline]
pub const fn mul8(value: u8, factor: u8) -> u8 {
	((value as u16 * factor as u16 + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn contrast_follows_wcag_and_oklch_round_trips() {
		assert!((Rgb8::WHITE.contrast(Rgb8::BLACK) - 21.0).abs() < 1e-9);
		assert!((Rgb8::BLACK.contrast(Rgb8::WHITE) - 21.0).abs() < 1e-9);
		assert!((Rgb8::from_u32(0x777777).contrast(Rgb8::from_u32(0x777777)) - 1.0).abs() < 1e-9);
		// #767676 is the lightest gray that passes AA (4.5) on white.
		assert!(Rgb8::from_u32(0x767676).contrast(Rgb8::WHITE) >= 4.5);
		assert!(Rgb8::from_u32(0x777777).contrast(Rgb8::WHITE) < 4.5);
		let red = Rgb8::from_u32(0xff0000);
		assert_eq!(Rgb8::from_oklch(red.to_oklch()), red);
		// Grays too: Oklab lightness is not linear light.
		for gray in [0x161616, 0x808080, 0xfafafa].map(Rgb8::from_u32) {
			assert_eq!(Rgb8::from_oklch(gray.to_oklch()), gray);
		}
		// Out-of-gamut chroma is reduced, not clipped per channel (#00d600).
		assert_eq!(Rgb8::from_oklch(crate::Oklch([0.7, 0.4, 150.0])), Rgb8::from_u32(0x00c248));
	}

	#[test]
	fn with_contrast_relights_only_failing_pairs() {
		let paper = Rgb8::from_u32(0xfbfbfa);
		// btop's pale yellow and lsd's light cyan, made for black.
		for fg in [0xffff87, 0x87d7ff, 0xdddddd].map(Rgb8::from_u32) {
			assert!(fg.contrast(paper) < 4.5);
			let fixed = fg.with_contrast(paper, 4.5);
			assert!(fixed.contrast(paper) >= 4.5, "{fg} → {fixed}: {:.2}", fixed.contrast(paper));
		}
		// Dark text meant for paper, shown on black, gets lighter.
		let fixed = Rgb8::from_u32(0x303050).with_contrast(Rgb8::BLACK, 4.5);
		assert!(fixed.contrast(Rgb8::BLACK) >= 4.5);
		// Passing pairs are untouched.
		for fg in [0xcf3a3f, 0x1d8a5a, 0xa86a00, 0x2f5fe0].map(Rgb8::from_u32) {
			assert_eq!(fg.with_contrast(paper, 3.0), fg);
		}
		assert_eq!(Rgb8::BLACK.with_contrast(paper, 4.5), Rgb8::BLACK);
	}

	#[test]
	fn premultiplication_rounds_and_inverts() {
		assert_eq!(Rgba8([255, 128, 1, 128]).premultiply(), PremulRgba8([128, 64, 1, 128]));
		assert_eq!(PremulRgba8([64, 32, 0, 128]).unpremultiply(), Rgba8([128, 64, 0, 128]));
		// Opaque and transparent edges; channels above alpha saturate.
		assert_eq!(PremulRgba8([10, 20, 30, 255]).unpremultiply(), Rgba8([10, 20, 30, 255]));
		assert_eq!(PremulRgba8([5, 6, 7, 0]).unpremultiply(), Rgba8::TRANSPARENT);
		assert_eq!(PremulRgba8([200, 0, 0, 100]).unpremultiply(), Rgba8([255, 0, 0, 100]));
		for a in 1..=255u8 {
			for c in [0, 1, 77, 200, 255] {
				let Rgba8([back, ..]) = Rgba8([c, 0, 0, a]).premultiply().unpremultiply();
				assert!(back.abs_diff(c) <= 255 / a / 2 + 1, "c={c} a={a} → {back}");
			}
		}
	}

	#[test]
	fn byte_buffers_become_pixels_whatever_their_capacity() {
		let pixels = [Rgba8([1, 2, 3, 4]), Rgba8([5, 6, 7, 8])];
		let exact = vec![1, 2, 3, 4, 5, 6, 7, 8];
		assert_eq!(Rgba8::vec_from_bytes(exact), pixels);
		// A capacity that is not a whole number of pixels is copied instead.
		let mut odd = Vec::with_capacity(9);
		odd.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
		assert_eq!(Rgba8::vec_from_bytes(odd), pixels);
		let partial = vec![1, 2, 3, 4, 5];
		assert_eq!(PremulRgba8::vec_from_bytes(partial), [
			PremulRgba8([1, 2, 3, 4]),
			PremulRgba8([5, 0, 0, 0])
		]);
	}

	#[test]
	fn hex_round_trips_every_css_form() {
		assert_eq!(Rgba8::parse_hex("#3a7"), Some(Rgba8([0x33, 0xaa, 0x77, 255])));
		assert_eq!(Rgba8::parse_hex("3A78"), Some(Rgba8([0x33, 0xaa, 0x77, 0x88])));
		assert_eq!(Rgba8::parse_hex("#12aBcd"), Some(Rgba8([0x12, 0xab, 0xcd, 255])));
		assert_eq!(Rgba8::parse_hex("#12abcd80"), Some(Rgba8([0x12, 0xab, 0xcd, 0x80])));
		for bad in ["", "#", "#12", "#12345", "#1234567", "#12abcg"] {
			assert_eq!(Rgba8::parse_hex(bad), None, "{bad}");
		}
		assert_eq!(Rgba8([0x12, 0xab, 0xcd, 0x80]).to_string(), "#12abcd80");
		assert_eq!(Rgb8::from_u32(0x0a_0b_0c).to_string(), "#0a0b0c");
		assert_eq!(Rgb8::from_u32(0x0a_0b_0c).to_u32(), 0x0a_0b_0c);
		assert_eq!(Rgba8::from_u32(0x0a_0b_0c_0d), Rgba8([10, 11, 12, 13]));
	}
}
