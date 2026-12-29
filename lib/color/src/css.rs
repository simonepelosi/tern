//! CSS colors: named colors, the `color-mix()` color spaces and
//! interpolation.
//!
//! Implements the parts of CSS Color 4 (named colors, predefined spaces,
//! Oklab/Oklch, CIE Lab/LCH, missing and powerless components, premultiplied
//! interpolation, hue interpolation) and CSS Color 5 §2 (`color-mix()`) that
//! `stencil-css`'s value parser needs. Colors keep their space and `none`
//! components as an [`AbsColor`] until they are resolved to a display
//! [`Rgba`], which gamut maps to sRGB by clipping each channel like Chrome
//! does. The space math is the crate's typed spaces ([`ColorSpace`]).
//!
//! # Example
//! ```
//! use stencil_color::{Rgb8, css};
//!
//! assert_eq!(css::named("rebeccapurple"), Some(Rgb8::from_u32(0x663399)));
//! ```

use crate::{
	ColorSpace, Hsl, Hwb, Lab, Lch, LinearSrgb, Oklab, Oklch, Rgb8, Rgba, Srgb, XyzD50, XyzD65,
};

/// All 148 CSS Color 4 §6.1 named colors (lowercase ASCII, RGB packed as
/// `0xRRGGBB`).
const NAMED_COLORS: [(&str, u32); 148] = [
	("aliceblue", 0xf0_f8ff),
	("antiquewhite", 0xfa_ebd7),
	("aqua", 0x00_ffff),
	("aquamarine", 0x7f_ffd4),
	("azure", 0xf0_ffff),
	("beige", 0xf5_f5dc),
	("bisque", 0xff_e4c4),
	("black", 0x00_0000),
	("blanchedalmond", 0xff_ebcd),
	("blue", 0x00_00ff),
	("blueviolet", 0x8a_2be2),
	("brown", 0xa5_2a2a),
	("burlywood", 0xde_b887),
	("cadetblue", 0x5f_9ea0),
	("chartreuse", 0x7f_ff00),
	("chocolate", 0xd2_691e),
	("coral", 0xff_7f50),
	("cornflowerblue", 0x64_95ed),
	("cornsilk", 0xff_f8dc),
	("crimson", 0xdc_143c),
	("cyan", 0x00_ffff),
	("darkblue", 0x00_008b),
	("darkcyan", 0x00_8b8b),
	("darkgoldenrod", 0xb8_860b),
	("darkgray", 0xa9_a9a9),
	("darkgreen", 0x00_6400),
	("darkgrey", 0xa9_a9a9),
	("darkkhaki", 0xbd_b76b),
	("darkmagenta", 0x8b_008b),
	("darkolivegreen", 0x55_6b2f),
	("darkorange", 0xff_8c00),
	("darkorchid", 0x99_32cc),
	("darkred", 0x8b_0000),
	("darksalmon", 0xe9_967a),
	("darkseagreen", 0x8f_bc8f),
	("darkslateblue", 0x48_3d8b),
	("darkslategray", 0x2f_4f4f),
	("darkslategrey", 0x2f_4f4f),
	("darkturquoise", 0x00_ced1),
	("darkviolet", 0x94_00d3),
	("deeppink", 0xff_1493),
	("deepskyblue", 0x00_bfff),
	("dimgray", 0x69_6969),
	("dimgrey", 0x69_6969),
	("dodgerblue", 0x1e_90ff),
	("firebrick", 0xb2_2222),
	("floralwhite", 0xff_faf0),
	("forestgreen", 0x22_8b22),
	("fuchsia", 0xff_00ff),
	("gainsboro", 0xdc_dcdc),
	("ghostwhite", 0xf8_f8ff),
	("gold", 0xff_d700),
	("goldenrod", 0xda_a520),
	("gray", 0x80_8080),
	("green", 0x00_8000),
	("greenyellow", 0xad_ff2f),
	("grey", 0x80_8080),
	("honeydew", 0xf0_fff0),
	("hotpink", 0xff_69b4),
	("indianred", 0xcd_5c5c),
	("indigo", 0x4b_0082),
	("ivory", 0xff_fff0),
	("khaki", 0xf0_e68c),
	("lavender", 0xe6_e6fa),
	("lavenderblush", 0xff_f0f5),
	("lawngreen", 0x7c_fc00),
	("lemonchiffon", 0xff_facd),
	("lightblue", 0xad_d8e6),
	("lightcoral", 0xf0_8080),
	("lightcyan", 0xe0_ffff),
	("lightgoldenrodyellow", 0xfa_fad2),
	("lightgray", 0xd3_d3d3),
	("lightgreen", 0x90_ee90),
	("lightgrey", 0xd3_d3d3),
	("lightpink", 0xff_b6c1),
	("lightsalmon", 0xff_a07a),
	("lightseagreen", 0x20_b2aa),
	("lightskyblue", 0x87_cefa),
	("lightslategray", 0x77_8899),
	("lightslategrey", 0x77_8899),
	("lightsteelblue", 0xb0_c4de),
	("lightyellow", 0xff_ffe0),
	("lime", 0x00_ff00),
	("limegreen", 0x32_cd32),
	("linen", 0xfa_f0e6),
	("magenta", 0xff_00ff),
	("maroon", 0x80_0000),
	("mediumaquamarine", 0x66_cdaa),
	("mediumblue", 0x00_00cd),
	("mediumorchid", 0xba_55d3),
	("mediumpurple", 0x93_70db),
	("mediumseagreen", 0x3c_b371),
	("mediumslateblue", 0x7b_68ee),
	("mediumspringgreen", 0x00_fa9a),
	("mediumturquoise", 0x48_d1cc),
	("mediumvioletred", 0xc7_1585),
	("midnightblue", 0x19_1970),
	("mintcream", 0xf5_fffa),
	("mistyrose", 0xff_e4e1),
	("moccasin", 0xff_e4b5),
	("navajowhite", 0xff_dead),
	("navy", 0x00_0080),
	("oldlace", 0xfd_f5e6),
	("olive", 0x80_8000),
	("olivedrab", 0x6b_8e23),
	("orange", 0xff_a500),
	("orangered", 0xff_4500),
	("orchid", 0xda_70d6),
	("palegoldenrod", 0xee_e8aa),
	("palegreen", 0x98_fb98),
	("paleturquoise", 0xaf_eeee),
	("palevioletred", 0xdb_7093),
	("papayawhip", 0xff_efd5),
	("peachpuff", 0xff_dab9),
	("peru", 0xcd_853f),
	("pink", 0xff_c0cb),
	("plum", 0xdd_a0dd),
	("powderblue", 0xb0_e0e6),
	("purple", 0x80_0080),
	("rebeccapurple", 0x66_3399),
	("red", 0xff_0000),
	("rosybrown", 0xbc_8f8f),
	("royalblue", 0x41_69e1),
	("saddlebrown", 0x8b_4513),
	("salmon", 0xfa_8072),
	("sandybrown", 0xf4_a460),
	("seagreen", 0x2e_8b57),
	("seashell", 0xff_f5ee),
	("sienna", 0xa0_522d),
	("silver", 0xc0_c0c0),
	("skyblue", 0x87_ceeb),
	("slateblue", 0x6a_5acd),
	("slategray", 0x70_8090),
	("slategrey", 0x70_8090),
	("snow", 0xff_fafa),
	("springgreen", 0x00_ff7f),
	("steelblue", 0x46_82b4),
	("tan", 0xd2_b48c),
	("teal", 0x00_8080),
	("thistle", 0xd8_bfd8),
	("tomato", 0xff_6347),
	("turquoise", 0x40_e0d0),
	("violet", 0xee_82ee),
	("wheat", 0xf5_deb3),
	("white", 0xff_ffff),
	("whitesmoke", 0xf5_f5f5),
	("yellow", 0xff_ff00),
	("yellowgreen", 0x9a_cd32),
];

const NAMED_EMPTY: u8 = u8::MAX;

/// Case-folding 9-bit slot hash for `bytes` of length `3..=20`.
#[inline]
const fn named_slot(bytes: &[u8]) -> usize {
	let len = bytes.len();
	let v = ((bytes[0] | 0x20) & 0x1f) as u32
		| ((((bytes[1] | 0x20) & 0x1f) as u32) << 5)
		| ((((bytes[len >> 1] | 0x20) & 0x1f) as u32) << 10)
		| ((((bytes[len - 2] | 0x20) & 0x1f) as u32) << 15)
		| ((((bytes[len - 1] | 0x20) & 0x1f) as u32) << 20)
		| ((len as u32) << 25);
	(v.wrapping_mul(0x39b2_1c97) >> 23) as usize
}

/// 512-byte open-addressed index into [`NAMED_COLORS`] with maximum probe
/// distance 1 (verified at compile time).
const NAMED_INDEX: [u8; 512] = const {
	let mut table = [NAMED_EMPTY; 512];
	let mut i = 0;
	while i < NAMED_COLORS.len() {
		let slot = named_slot(NAMED_COLORS[i].0.as_bytes());
		if table[slot] == NAMED_EMPTY {
			table[slot] = i as u8;
		} else {
			let next = (slot + 1) & 511;
			assert!(table[next] == NAMED_EMPTY, "named color probe distance exceeded 1");
			table[next] = i as u8;
		}
		i += 1;
	}
	table
};

/// The CSS named color `name` (ASCII case-insensitive); `transparent` and
/// `currentcolor` are not named colors.
#[inline]
pub fn named(name: &str) -> Option<Rgb8> {
	let bytes = name.as_bytes();
	if !(3..=20).contains(&bytes.len()) {
		return None;
	}
	let slot = named_slot(bytes);
	let first = NAMED_INDEX[slot];
	if first == NAMED_EMPTY {
		return None;
	}
	let (key, rgb) = NAMED_COLORS[first as usize];
	if key.eq_ignore_ascii_case(name) {
		return Some(Rgb8::from_u32(rgb));
	}
	let second = NAMED_INDEX[(slot + 1) & 511];
	if second != NAMED_EMPTY {
		let (key, rgb) = NAMED_COLORS[second as usize];
		if key.eq_ignore_ascii_case(name) {
			return Some(Rgb8::from_u32(rgb));
		}
	}
	None
}

/// Parses a standalone `rgb()` / `rgba()` string.
///
/// ASCII case-insensitive; comma, space or `/` separated channels as numbers in
/// `0..=255` or percentages, then an optional alpha as a number or percentage,
/// all clamped. For short color strings outside a stylesheet (computed styles,
/// `\color{rgb(…)}`); stylesheets go through `stencil-css`'s value parser.
pub fn parse_rgb(text: &str) -> Option<Rgba> {
	let text = text.trim();
	let args = ["rgba(", "rgb("].iter().find_map(|prefix| {
		text
			.get(..prefix.len())
			.filter(|head| head.eq_ignore_ascii_case(prefix))
			.map(|_| &text[prefix.len()..])
	})?;
	let parts: Vec<&str> = args
		.strip_suffix(')')?
		.split([',', ' ', '/'])
		.filter(|part| !part.is_empty())
		.collect();
	let value = |part: &str, scale: f32| {
		let value = match part.strip_suffix('%') {
			Some(percent) => percent.parse::<f32>().ok()? / 100.0,
			None => part.parse::<f32>().ok()? / scale,
		};
		value.is_finite().then_some(value)
	};
	let alpha = match parts.as_slice() {
		[_, _, _] => 1.0,
		[_, _, _, alpha] => value(alpha, 1.0)?,
		_ => return None,
	};
	let [r, g, b] = [0, 1, 2].map(|i| value(parts[i], 255.0));
	Some(Rgba::new(r?, g?, b?, alpha).clamp())
}

/// A color space usable by the color functions and `color-mix()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
	/// `srgb`: gamma-encoded sRGB, components in `0..=1`.
	Srgb,
	/// `srgb-linear`: linear-light sRGB, components in `0..=1`.
	SrgbLinear,
	/// `hsl`: hue in degrees, saturation and lightness in `0..=1`.
	Hsl,
	/// `hwb`: hue in degrees, whiteness and blackness in `0..=1`.
	Hwb,
	/// `lab`: CIE Lab (D50), `L` in `0..=100`.
	Lab,
	/// `lch`: CIE LCH (D50), `L` in `0..=100`, hue in degrees.
	Lch,
	/// `oklab`: `L` in `0..=1`.
	Oklab,
	/// `oklch`: `L` in `0..=1`, hue in degrees.
	Oklch,
	/// `xyz-d50`.
	XyzD50,
	/// `xyz` / `xyz-d65`.
	XyzD65,
}

/// Analogous-component categories (CSS Color 4 §12.2), used to carry missing
/// components across a conversion.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
	/// `r`, `x`.
	Red,
	/// `g`, `y`.
	Green,
	/// `b`, `z`.
	Blue,
	/// `L`, `l`.
	Lightness,
	/// `C`, `s`.
	Colorfulness,
	/// `H`, `h`.
	Hue,
	/// Lab-like `a`.
	OpponentA,
	/// Lab-like `b`.
	OpponentB,
	/// Components without analogues (`hwb`'s whiteness and blackness).
	Other,
}

impl Space {
	/// Looks up a `color-mix()` color space by its lowercase name.
	#[must_use]
	pub fn from_name(name: &str) -> Option<Self> {
		Some(match name {
			"srgb" => Self::Srgb,
			"srgb-linear" => Self::SrgbLinear,
			"hsl" => Self::Hsl,
			"hwb" => Self::Hwb,
			"lab" => Self::Lab,
			"lch" => Self::Lch,
			"oklab" => Self::Oklab,
			"oklch" => Self::Oklch,
			"xyz-d50" => Self::XyzD50,
			"xyz" | "xyz-d65" => Self::XyzD65,
			_ => return None,
		})
	}

	/// Index of the hue component in polar spaces.
	#[must_use]
	pub const fn hue_index(self) -> Option<usize> {
		match self {
			Self::Hsl | Self::Hwb => Some(0),
			Self::Lch | Self::Oklch => Some(2),
			_ => None,
		}
	}

	/// Analogous-component category of each component.
	const fn categories(self) -> [Category; 3] {
		use Category::{Blue, Colorfulness, Green, Hue, Lightness, OpponentA, OpponentB, Other, Red};
		match self {
			Self::Srgb | Self::SrgbLinear | Self::XyzD50 | Self::XyzD65 => [Red, Green, Blue],
			Self::Hsl => [Hue, Colorfulness, Lightness],
			Self::Hwb => [Hue, Other, Other],
			Self::Lab | Self::Oklab => [Lightness, OpponentA, OpponentB],
			Self::Lch | Self::Oklch => [Lightness, Colorfulness, Hue],
		}
	}
}

/// A `<hue-interpolation-method>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HueMethod {
	/// `shorter hue` (the default).
	#[default]
	Shorter,
	/// `longer hue`.
	Longer,
	/// `increasing hue`.
	Increasing,
	/// `decreasing hue`.
	Decreasing,
}

/// A color in a specific space; `None` components are missing (`none`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbsColor {
	/// The space `components` are expressed in.
	pub space:      Space,
	/// The three color components in the space's natural ranges.
	pub components: [Option<f32>; 3],
	/// Alpha in `0..=1`.
	pub alpha:      Option<f32>,
}

/// Chroma below which an Oklch hue is powerless.
const OKLCH_EPSILON: f64 = 2e-4;
/// Chroma below which a CIE LCH hue is powerless.
const LCH_EPSILON: f64 = 0.015;
/// Saturation (`0..=1`) below which an HSL hue is powerless; also the
/// whiteness + blackness margin below `1` for HWB.
const HSL_EPSILON: f64 = 1e-5;

impl AbsColor {
	/// Wraps a straight-alpha sRGB color.
	#[must_use]
	pub const fn from_rgba(Rgba([r, g, b, a]): Rgba) -> Self {
		Self { space: Space::Srgb, components: [Some(r), Some(g), Some(b)], alpha: Some(a) }
	}

	/// Resolves to a display color: converts to sRGB, clips each channel to
	/// `0..=1` and treats missing components (and alpha) as zero.
	#[must_use]
	pub fn to_rgba(self) -> Rgba {
		let srgb = self.convert(Space::Srgb);
		let [r, g, b] = srgb.components.map(|c| c.unwrap_or(0.0));
		Rgba::new(r, g, b, self.alpha.unwrap_or(0.0)).clamp()
	}

	/// Converts to `space`, carrying missing components to analogous
	/// components and marking powerless hues (near-zero chroma or
	/// saturation) as missing.
	#[must_use]
	pub fn convert(self, space: Space) -> Self {
		if self.space == space {
			return self;
		}
		let values = self.components.map(|c| f64::from(c.unwrap_or(0.0)));
		let converted = from_xyz_d65(space, to_xyz_d65(self.space, values));
		#[allow(clippy::cast_possible_truncation, reason = "f32 is the storage precision")]
		let mut components = converted.map(|v| Some(v as f32));
		let source = self.space.categories();
		let target = space.categories();
		for (value, category) in self.components.iter().zip(source) {
			if value.is_some() || category == Category::Other {
				continue;
			}
			if let Some(index) = target.iter().position(|&c| c == category) {
				components[index] = None;
			}
		}
		if let Some(hue) = space.hue_index()
			&& hue_is_powerless(space, converted)
		{
			components[hue] = None;
		}
		Self { space, components, alpha: self.alpha }
	}
}

/// Whether the hue of polar `values` in `space` carries no information.
fn hue_is_powerless(space: Space, values: [f64; 3]) -> bool {
	match space {
		Space::Oklch => values[1] < OKLCH_EPSILON,
		Space::Lch => values[1] < LCH_EPSILON,
		Space::Hsl => values[1] < HSL_EPSILON,
		Space::Hwb => values[1] + values[2] >= 1.0 - HSL_EPSILON,
		_ => false,
	}
}

/// Mixes two colors per CSS Color 5 `color-mix()`.
///
/// `p1`/`p2` are the optional operand percentages as fractions in `0..=1`.
/// Returns `None` when both percentages are zero (an invalid mix).
#[must_use]
pub fn mix(
	space: Space,
	hue_method: HueMethod,
	first: AbsColor,
	p1: Option<f32>,
	second: AbsColor,
	p2: Option<f32>,
) -> Option<AbsColor> {
	let (p1, p2) = match (p1, p2) {
		(None, None) => (0.5, 0.5),
		(Some(p1), None) => (p1, 1.0 - p1),
		(None, Some(p2)) => (1.0 - p2, p2),
		(Some(p1), Some(p2)) => (p1, p2),
	};
	let sum = p1 + p2;
	if sum <= 0.0 {
		return None;
	}
	let alpha_multiplier = sum.min(1.0);
	let mut mixed = interpolate(space, hue_method, first, second, p2 / sum);
	mixed.alpha = mixed.alpha.map(|a| a * alpha_multiplier);
	Some(mixed)
}

/// Premultiplied interpolation of `first`→`second` at `t` in `space`
/// (CSS Color 4 §12).
fn interpolate(
	space: Space,
	hue_method: HueMethod,
	first: AbsColor,
	second: AbsColor,
	t: f32,
) -> AbsColor {
	let mut a = first.convert(space);
	let mut b = second.convert(space);
	for (x, y) in a.components.iter_mut().zip(&mut b.components) {
		fill_missing(x, y);
	}
	fill_missing(&mut a.alpha, &mut b.alpha);
	let hue = space.hue_index();
	if let Some(h) = hue
		&& let (Some(h1), Some(h2)) = (a.components[h], b.components[h])
	{
		let (h1, h2) = fix_hues(hue_method, h1.rem_euclid(360.0), h2.rem_euclid(360.0));
		a.components[h] = Some(h1);
		b.components[h] = Some(h2);
	}
	let premultiply = |c: &mut AbsColor| {
		if let Some(alpha) = c.alpha {
			for (i, v) in c.components.iter_mut().enumerate() {
				if Some(i) != hue {
					*v = v.map(|v| v * alpha);
				}
			}
		}
	};
	premultiply(&mut a);
	premultiply(&mut b);
	let lerp = |x: Option<f32>, y: Option<f32>| Some(x? + (y? - x?) * t);
	let alpha = lerp(a.alpha, b.alpha);
	let mut components = [0, 1, 2].map(|i| lerp(a.components[i], b.components[i]));
	for (i, v) in components.iter_mut().enumerate() {
		if Some(i) == hue {
			*v = v.map(|h| h.rem_euclid(360.0));
		} else if let Some(alpha) = alpha
			&& alpha > 0.0
		{
			*v = v.map(|v| v / alpha);
		}
	}
	AbsColor { space, components, alpha }
}

/// Replaces a missing component with the other color's value.
const fn fill_missing(a: &mut Option<f32>, b: &mut Option<f32>) {
	match (*a, *b) {
		(None, Some(v)) => *a = Some(v),
		(Some(v), None) => *b = Some(v),
		_ => {},
	}
}

/// Adjusts two hues in `0..360` for `method` (CSS Color 4 §12.4).
fn fix_hues(method: HueMethod, mut h1: f32, mut h2: f32) -> (f32, f32) {
	let delta = h2 - h1;
	match method {
		HueMethod::Shorter => {
			if delta > 180.0 {
				h1 += 360.0;
			} else if delta < -180.0 {
				h2 += 360.0;
			}
		},
		HueMethod::Longer => {
			if 0.0 < delta && delta < 180.0 {
				h1 += 360.0;
			} else if -180.0 < delta && delta <= 0.0 {
				h2 += 360.0;
			}
		},
		HueMethod::Increasing => {
			if delta < 0.0 {
				h2 += 360.0;
			}
		},
		HueMethod::Decreasing => {
			if delta > 0.0 {
				h1 += 360.0;
			}
		},
	}
	(h1, h2)
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

/// Components in `space` → XYZ (D65).
fn to_xyz_d65(space: Space, v: [f64; 3]) -> XyzD65 {
	match space {
		Space::Srgb => Srgb(v).to_xyz(),
		Space::SrgbLinear => LinearSrgb(v).to_xyz(),
		Space::Hsl => Hsl(v).to_xyz(),
		Space::Hwb => Hwb(v).to_xyz(),
		Space::Lab => Lab(v).to_xyz(),
		Space::Lch => Lch(v).to_xyz(),
		Space::Oklab => Oklab(v).to_xyz(),
		Space::Oklch => Oklch(v).to_xyz(),
		Space::XyzD50 => XyzD50(v).to_xyz(),
		Space::XyzD65 => XyzD65(v),
	}
}

/// XYZ (D65) → components in `space`.
fn from_xyz_d65(space: Space, xyz: XyzD65) -> [f64; 3] {
	match space {
		Space::Srgb => Srgb::from_xyz(xyz).0,
		Space::SrgbLinear => LinearSrgb::from_xyz(xyz).0,
		Space::Hsl => Hsl::from_xyz(xyz).0,
		Space::Hwb => Hwb::from_xyz(xyz).0,
		Space::Lab => Lab::from_xyz(xyz).0,
		Space::Lch => Lch::from_xyz(xyz).0,
		Space::Oklab => Oklab::from_xyz(xyz).0,
		Space::Oklch => Oklch::from_xyz(xyz).0,
		Space::XyzD50 => XyzD50::from_xyz(xyz).0,
		Space::XyzD65 => xyz.0,
	}
}

#[cfg(test)]
mod tests {
	use super::{NAMED_COLORS, named, parse_rgb};
	use crate::{Rgb8, Rgba, Rgba8};

	#[test]
	fn named_matches_every_css_color_4_entry_case_insensitively() {
		assert_eq!(NAMED_COLORS.len(), 148);
		for &(name, rgb) in &NAMED_COLORS {
			let expected = Some(Rgb8::from_u32(rgb));
			assert_eq!(named(name), expected, "{name}");
			assert_eq!(named(&name.to_ascii_uppercase()), expected, "upper {name}");
		}
		assert_eq!(named("RebeccaPurple"), Some(Rgb8::from_u32(0x66_3399)));
		assert_eq!(named("DarkSlateGrey"), Some(Rgb8::from_u32(0x2f_4f4f)));
		assert_eq!(named("transparent"), None);
		assert_eq!(named("currentcolor"), None);
		assert_eq!(named(""), None);
		assert_eq!(named("ab"), None);
		assert_eq!(named("notacoloratallinthislist"), None);
	}

	#[test]
	fn rgb_strings_take_every_separator_and_unit() {
		assert_eq!(parse_rgb("rgb(0, 102, 255)"), Some(Rgba::from(Rgba8::from_u32(0x0066_ffff))));
		assert_eq!(parse_rgb("rgba(255, 0, 0, 0.5)"), Some(Rgba::new(1.0, 0.0, 0.0, 0.5)));
		assert_eq!(parse_rgb("RGB(255 0 0 / 25%)"), Some(Rgba::new(1.0, 0.0, 0.0, 0.25)));
		assert_eq!(parse_rgb("rgb(100%, 50%, 0%)"), Some(Rgba::new(1.0, 0.5, 0.0, 1.0)));
		assert_eq!(parse_rgb("rgb(300, 0, 0)"), Some(Rgba::new(1.0, 0.0, 0.0, 1.0)));
		for bad in
			["color(srgb 1 0 0)", "rgb(1, 2)", "rgb(1, 2, 3, 4, 5)", "rgb(a, 0, 0)", "rgb(1 2 3"]
		{
			assert_eq!(parse_rgb(bad), None, "{bad}");
		}
	}
}
