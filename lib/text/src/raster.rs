//! Glyph atlas keys and bitmaps; rasterization itself lives in the platform
//! backend.

#[cfg(dwrite)]
use stencil_color::LcdInk;
use stencil_color::{Rgb8, linear_to_srgb, srgb_to_linear};
use stencil_math::Rect;
use stencil_svg::{Pixels, Tree};

use crate::{backend, fonts::FontSystem};

/// How glyph edges are smoothed.
///
/// CSS `-webkit-font-smoothing`, unless `-stencil-font-thicken` asks for
/// [`FontSmoothing::Thicken`]. Honored on macOS only, as Chrome honors the
/// former; the DirectWrite and portable backends ignore both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontSmoothing {
	/// `auto` (and `subpixel-antialiased`, the same on macOS without LCD
	/// text): the platform default, CoreGraphics font smoothing.
	#[default]
	Auto,
	/// `antialiased`: grayscale antialiasing of the undilated outline.
	Antialiased,
	/// `none`: aliased, 1-bit coverage.
	None,
	/// `-stencil-font-thicken: <strength>`: CoreGraphics font smoothing
	/// dilating stems by `strength` (0, the lightest, to 255), with coverage
	/// kept as drawn.
	Thicken(u8),
}

/// CSS `-stencil-text-snap`: where [`crate::RunGlyphs::key`] puts glyph pens
/// horizontally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextSnap {
	/// `none`: quarter device pixel bins (Chrome's subpixel positioning), so
	/// spacing follows the layout exactly.
	#[default]
	None,
	/// `pixel`: the nearest whole device pixel, as terminals draw: every copy
	/// of a glyph rasterizes alike (no stem blurred across two pixels), at
	/// the cost of spacing off by up to half a pixel.
	Pixel,
}

/// How a glyph's coverage is produced; part of its [`GlyphKey`], so
/// differently rasterized copies never share an atlas entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GlyphMask {
	/// Grayscale antialiasing without font smoothing.
	#[default]
	Antialiased,
	/// Aliased coverage (0 or 255).
	Aliased,
	/// CoreGraphics font smoothing reduced to A8 through Skia's mask gamma
	/// table `0..=7` (selected by the text color's luminance).
	Smoothed(u8),
	/// Grayscale antialiasing through the backend's mask gamma table `0..=7`
	/// (selected by the text color's luminance): Chrome's A8 text on Linux.
	PreBlended(u8),
	/// CoreGraphics font smoothing at a strength (0–255), its coverage as
	/// drawn ([`FontSmoothing::Thicken`]).
	Thickened(u8),
	/// `ClearType`: the coverage of each of an LCD's color stripes in `stripes`
	/// order, each through the mask gamma table `0..=7` its own channel of the
	/// text color selects (`tables`, red, green, blue): Chrome's LCD text on
	/// Windows. Rasterized as RGBA (alpha unused); only for the variants the
	/// renderer draws over opaque backgrounds ([`GlyphKey::subpixel`]).
	#[cfg(dwrite)]
	Lcd {
		/// Gamma table indices of the red, green and blue stripes.
		tables:  [u8; 3],
		/// The stripes' order left to right.
		stripes: Stripes,
	},
}

/// The order of an LCD's color stripes left to right within each pixel.
#[cfg(dwrite)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stripes {
	/// Red, green, blue: most panels.
	Rgb,
	/// Blue, green, red.
	Bgr,
}

impl GlyphMask {
	/// The mask Chrome's Skia uses for text with `smoothing` painted in the
	/// color `rgb` (Skia ignores the alpha).
	pub fn new(smoothing: FontSmoothing, rgb: Rgb8) -> Self {
		backend::glyph_mask(smoothing, rgb)
	}

	/// The mask's 13 key bits: the mode in bits 0–2, its gamma table,
	/// strength or `ClearType` tables and stripes in bits 3–12.
	const fn bits(self) -> u64 {
		match self {
			Self::Antialiased => 0,
			Self::Aliased => 1,
			Self::Smoothed(table) => 2 | ((table as u64 & 7) << 3),
			Self::PreBlended(table) => 3 | ((table as u64 & 7) << 3),
			Self::Thickened(strength) => 4 | ((strength as u64) << 3),
			#[cfg(dwrite)]
			Self::Lcd { tables: [r, g, b], stripes } => {
				let tables = (r as u64 & 7) | ((g as u64 & 7) << 3) | ((b as u64 & 7) << 6);
				let bgr = matches!(stripes, Stripes::Bgr) as u64;
				5 | (tables << 3) | (bgr << 12)
			},
		}
	}

	/// Inverse of [`Self::bits`].
	const fn from_bits(bits: u64) -> Self {
		let value = ((bits >> 3) & 0xff) as u8;
		match bits & 7 {
			1 => Self::Aliased,
			2 => Self::Smoothed(value & 7),
			3 => Self::PreBlended(value & 7),
			4 => Self::Thickened(value),
			#[cfg(dwrite)]
			5 => Self::Lcd {
				tables:  [(bits >> 3) as u8 & 7, (bits >> 6) as u8 & 7, (bits >> 9) as u8 & 7],
				stripes: if bits & (1 << 12) == 0 {
					Stripes::Rgb
				} else {
					Stripes::Bgr
				},
			},
			_ => Self::Antialiased,
		}
	}
}

/// Atlas key of a rasterized glyph:
/// `(sized font id << 32) | (glyph id << 16) | (alpha_only << 15) | (mask << 2)
/// | x-subpixel bin`.
///
/// The sized font interns face, variation position, synthetic italic and
/// device pixel size; the mask is the [`GlyphMask`] (13 bits) and the bin is
/// `0..=3`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlyphKey(pub u64);

impl GlyphKey {
	const ALPHA_ONLY: u64 = 1 << 15;

	/// Requests only the coverage of an intrinsic color glyph from the atlas.
	/// Monochrome fonts already use the same coverage for shadows and fills.
	pub const fn alpha_only(self) -> Self {
		Self(self.0 | Self::ALPHA_ONLY)
	}

	#[cfg(feature = "gfx")]
	pub(crate) const fn wants_alpha_only(self) -> bool {
		self.0 & Self::ALPHA_ONLY != 0
	}

	/// Packs a sized font, glyph, x bin and coverage mask.
	pub const fn new(sized: u32, glyph: u16, bin: u8, mask: GlyphMask) -> Self {
		Self(((sized as u64) << 32) | ((glyph as u64) << 16) | (mask.bits() << 2) | (bin & 3) as u64)
	}

	/// Its `ClearType` variant for text in `ink` ([`GlyphMask::Lcd`]), while
	/// the system smooths text with `ClearType`: only for the grayscale text
	/// masks [`GlyphMask::new`] picks, as color glyph coverage
	/// ([`Self::alpha_only`]) has no stripes.
	#[cfg(dwrite)]
	pub fn subpixel(self, ink: LcdInk) -> Option<Self> {
		if self.0 & Self::ALPHA_ONLY != 0 || !matches!(self.mask(), GlyphMask::PreBlended(_)) {
			return None;
		}
		let mask = backend::subpixel_mask(ink)?;
		Some(Self::new(self.sized(), self.glyph(), self.bin(), mask))
	}

	/// Sized font id.
	pub const fn sized(self) -> u32 {
		(self.0 >> 32) as u32
	}

	/// Glyph id.
	pub const fn glyph(self) -> u16 {
		(self.0 >> 16) as u16
	}

	/// Horizontal subpixel bin; the glyph is drawn `bin / 4` device px right of
	/// the origin.
	pub const fn bin(self) -> u8 {
		(self.0 & 3) as u8
	}

	/// How the coverage is rasterized.
	pub const fn mask(self) -> GlyphMask {
		GlyphMask::from_bits(self.0 >> 2)
	}
}

/// A rasterized glyph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlyphBitmap {
	/// Width in device px (0 for glyphs without ink, e.g. spaces).
	pub width:  u32,
	/// Height in device px.
	pub height: u32,
	/// Left edge relative to the integer pen origin returned by
	/// [`crate::Paragraph::glyph_key`] (the bin offset is already included).
	pub left:   i32,
	/// Top edge above the baseline (positive up), in device px.
	pub top:    i32,
	/// A8 coverage, row-major, `width` bytes per row; RGBA (`4 * width`
	/// bytes per row) when `color` (premultiplied) or when its key's mask is
	/// `GlyphMask::Lcd` (stripe coverage).
	pub data:   Vec<u8>,
	/// Color glyph (emoji) in premultiplied RGBA.
	pub color:  bool,
}

/// The raster destination of a color glyph, before cropping transparent edges.
#[derive(Clone, Copy, Debug, Default)]
pub struct VectorColorBounds {
	/// Pixel origin relative to the baseline (y down).
	pub origin: [i32; 2],
	/// Width and height in device pixels, both zero for an empty color glyph.
	pub size:   [u32; 2],
}

/// The size glyphs are drawn at to measure their ink ([`FontSystem::ink`]):
/// a 64th of an em is the precision.
const INK_PX: f32 = 64.0;

/// Coverage below this (of 255) is no ink: an emoji's faint halo or a
/// rasterizer's stray edge pixel.
const INK_ALPHA: u8 = 12;

impl FontSystem {
	/// Whether an instance can draw glyphs with their own palette.
	pub fn vector_face_has_color(&self, font: u32) -> bool {
		self
			.fonts
			.get(font as usize)
			.is_some_and(|font| self.faces[font.face as usize].color)
	}

	/// Ordered, palette-painted outlines of a color glyph when its paint graph
	/// is expressible as a sequence of vector fills.
	pub fn vector_color_layers(
		&self,
		font: u32,
		glyph: u16,
		size: f32,
	) -> Option<Vec<stencil_svg::text::ColorGlyphLayer>> {
		let instance = self.fonts.get(font as usize)?;
		let face = &self.faces[instance.face as usize];
		backend::color::vector_layers(face, instance, size, glyph)
	}

	/// Selects an embedded color bitmap without decoding or scaling it.
	/// Returns the pixel dimensions, ppem on each axis, baseline-relative
	/// top-left bearing in strike pixels (y up), and a decoder that owns a
	/// share of the font data. COLR and synthetically slanted glyphs use the
	/// normal color glyph path instead.
	pub fn vector_color_strike(
		&self,
		font: u32,
		glyph: u16,
		px: f32,
	) -> Option<([u32; 2], [f32; 2], [f32; 2], impl Fn() -> Option<Pixels> + Send + Sync + use<>)>
	{
		let instance = self.fonts.get(font as usize)?;
		let face = &self.faces[instance.face as usize];
		backend::color::vector_strike(face, instance, px, glyph)
	}

	/// Measures the color raster destination without generating any pixels.
	pub fn vector_color_bounds(
		&mut self,
		font: u32,
		glyph: u16,
		px: f32,
	) -> Option<VectorColorBounds> {
		let instance = self.fonts.get(font as usize)?;
		let face = &mut self.faces[instance.face as usize];
		backend::color::vector_bounds(face, instance, px, glyph)
	}

	/// The OpenType SVG drawing of a glyph whose color form is SVG, as a
	/// document of its own in sized baseline coordinates (`px` per em, y
	/// down) and its padded extent there, for SVG text to draw as a vector
	/// image; an empty extent and tree for an empty drawing. `None` when its
	/// COLR or bitmap form comes first, or it has no SVG drawing.
	pub fn vector_color_svg(&mut self, font: u32, glyph: u16, px: f32) -> Option<(Tree, Rect)> {
		let instance = self.fonts.get(font as usize)?;
		let face = &mut self.faces[instance.face as usize];
		backend::color::svg_document(face, instance, px, glyph)
	}

	/// Draws the native bitmap or full OpenType color paint graph of a glyph
	/// at the requested pixels per em, without text smoothing; `None` for an
	/// SVG glyph ([`Self::vector_color_svg`]).
	pub fn vector_color_bitmap(&mut self, font: u32, glyph: u16, px: f32) -> Option<GlyphBitmap> {
		let instance = self.fonts.get(font as usize)?;
		let face = &mut self.faces[instance.face as usize];
		backend::color::rasterize(face, instance, px, glyph, 0)
	}

	/// Rasterizes the glyph identified by `key` with the platform backend;
	/// `None` when the key is unknown or rasterization fails.
	pub fn rasterize(&mut self, key: GlyphKey) -> Option<GlyphBitmap> {
		let sized = self.sized.get_mut(key.sized() as usize)?;
		let font = &self.fonts[sized.font as usize];
		backend::rasterize(
			&mut self.faces[font.face as usize],
			font,
			sized,
			key.glyph(),
			key.bin(),
			key.mask(),
		)
	}

	/// Where glyph `glyph` of font instance `font` (a [`crate::GlyphRun`]'s
	/// `font`) puts ink, in ems from its pen origin on the baseline:
	/// `[x, y, width, height]`, y down. Measured on the drawn glyph, color
	/// bitmaps included, so an emoji's transparent margin is no ink; an
	/// OpenType SVG glyph, which the GPU draws, on its drawing's outlines row
	/// by row (`svg_ink`). `None` for a glyph without ink. Cached per glyph.
	pub fn ink(&mut self, font: u32, glyph: u16) -> Option<Rect> {
		if let Some(&ink) = self.inks.get(&(font, glyph)) {
			return ink;
		}
		let ink = if let Some(svg) = self.svg_ink(font, glyph) {
			InkRows::of_svg(&svg).bounds()
		} else {
			let sized = self.sized_font(font, INK_PX);
			let key = GlyphKey::new(sized, glyph, 0, GlyphMask::Antialiased);
			self.rasterize(key).and_then(|bitmap| {
				let Rect { x, y, w, h } = ink_box(&bitmap)?;
				let (left, top) = (bitmap.left as f32, bitmap.top as f32);
				Some(Rect::new((left + x) / INK_PX, (y - top) / INK_PX, w / INK_PX, h / INK_PX))
			})
		};
		self.inks.insert((font, glyph), ink);
		ink
	}

	/// Where glyph `glyph` of font instance `font` puts ink between `top`
	/// and `bottom`, ems below the baseline (y down): the horizontal extent
	/// `(left, right)` in ems from its pen origin, `None` without ink in that
	/// band. An underline that skips ink (`text-decoration-skip-ink: auto`)
	/// leaves a glyph's extent across its band out. Measured row by row on
	/// the glyph drawn at [`INK_PX`] (a 64th of an em); for an OpenType SVG
	/// glyph, on the outlines of its drawing that cross each row
	/// (`svg_ink`). Cached per glyph.
	pub fn ink_across(
		&mut self,
		font: u32,
		glyph: u16,
		top: f32,
		bottom: f32,
	) -> Option<(f32, f32)> {
		if !self.ink_rows.contains_key(&(font, glyph)) {
			let rows = if let Some(svg) = self.svg_ink(font, glyph) {
				InkRows::of_svg(&svg)
			} else {
				let sized = self.sized_font(font, INK_PX);
				let key = GlyphKey::new(sized, glyph, 0, GlyphMask::Antialiased);
				self
					.rasterize(key)
					.map_or_else(InkRows::default, |bitmap| InkRows::of(&bitmap))
			};
			self.ink_rows.insert((font, glyph), rows);
		}
		self.ink_rows[&(font, glyph)].across(top, bottom)
	}

	/// The ink of `glyph`'s OpenType SVG drawing at [`INK_PX`] row by row,
	/// where SVG is its color form ([`backend::color::svg_ink`]): measured on
	/// its outlines, as the GPU draws it and no pixel is read. `None` for any
	/// other glyph, and under CoreText, which draws SVG glyphs itself.
	fn svg_ink(&mut self, font: u32, glyph: u16) -> Option<backend::svg_ink::SvgInk> {
		if cfg!(coretext) {
			return None;
		}
		let instance = self.fonts.get(font as usize)?;
		let face = &mut self.faces[instance.face as usize];
		backend::color::svg_ink(face, instance, INK_PX, glyph)
	}
}

/// A glyph's ink row by row ([`FontSystem::ink_across`]): each row's inked
/// extent, in ems from the pen origin.
#[derive(Debug, Default)]
pub struct InkRows {
	/// Rows above the baseline before the first one (the bitmap's `top`).
	top:  i32,
	/// Each row's `(left, right)` in ems; `left > right` for a row without
	/// ink.
	rows: Vec<(f32, f32)>,
}

impl InkRows {
	/// The ink rows of `bitmap`, drawn at [`INK_PX`].
	fn of(bitmap: &GlyphBitmap) -> Self {
		let (w, h) = (bitmap.width as usize, bitmap.height as usize);
		let stride = if bitmap.color { 4 } else { 1 };
		let left = bitmap.left as f32;
		let rows = (0..h)
			.map(|y| {
				let inked = |x: &usize| {
					let at = (y * w + x) * stride + stride - 1;
					bitmap.data.get(at).copied().unwrap_or(0) >= INK_ALPHA
				};
				match ((0..w).find(inked), (0..w).rev().find(inked)) {
					(Some(x0), Some(x1)) => {
						((left + x0 as f32) / INK_PX, (left + x1 as f32 + 1.0) / INK_PX)
					},
					_ => (f32::INFINITY, f32::NEG_INFINITY),
				}
			})
			.collect();
		Self { top: bitmap.top, rows }
	}

	/// The ink rows of an OpenType SVG glyph's drawing at [`INK_PX`]
	/// ([`backend::svg_ink`]).
	fn of_svg(svg: &backend::svg_ink::SvgInk) -> Self {
		let rows = svg
			.rows
			.iter()
			.map(|&(left, right)| (left / INK_PX, right / INK_PX))
			.collect();
		Self { top: -svg.first, rows }
	}

	/// The box around every row's ink, in ems (`[x, y, width, height]`, y
	/// down); `None` without ink.
	fn bounds(&self) -> Option<Rect> {
		let inked = |&(_, &(left, right)): &(usize, &(f32, f32))| left < right;
		let mut rows = self.rows.iter().enumerate().filter(inked);
		let (first, &(mut left, mut right)) = rows.next()?;
		let mut last = first;
		for (row, &(l, r)) in rows {
			(left, right, last) = (left.min(l), right.max(r), row);
		}
		let top = (first as i32 - self.top) as f32 / INK_PX;
		let bottom = (last as i32 + 1 - self.top) as f32 / INK_PX;
		Some(Rect::new(left, top, right - left, bottom - top))
	}

	/// The inked extent of the rows between `top` and `bottom` (ems below
	/// the baseline); `None` without ink there.
	fn across(&self, top: f32, bottom: f32) -> Option<(f32, f32)> {
		// Row `r` spans `[r - self.top, r + 1 - self.top]` px below the baseline.
		let first = ((top * INK_PX).floor() as i32 + self.top).max(0);
		let last = ((bottom * INK_PX).ceil() as i32 + self.top).min(self.rows.len() as i32);
		let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
		for &(left, right) in self.rows.get(first as usize..last.max(first) as usize)? {
			x0 = x0.min(left);
			x1 = x1.max(right);
		}
		(x0 < x1).then_some((x0, x1))
	}
}

/// The box around `bitmap`'s inked pixels (coverage from [`INK_ALPHA`] on),
/// in px from its top left, or `None` without any.
fn ink_box(bitmap: &GlyphBitmap) -> Option<Rect> {
	let (w, h) = (bitmap.width as usize, bitmap.height as usize);
	let stride = if bitmap.color { 4 } else { 1 };
	let alpha = |x: usize, y: usize| {
		let at = (y * w + x) * stride + stride - 1;
		bitmap.data.get(at).copied().unwrap_or(0)
	};
	let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
	for y in 0..h {
		for x in 0..w {
			if alpha(x, y) >= INK_ALPHA {
				x0 = x0.min(x);
				y0 = y0.min(y);
				x1 = x1.max(x + 1);
				y1 = y1.max(y + 1);
			}
		}
	}
	(x1 > x0 && y1 > y0).then(|| Rect::new(x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32))
}

/// The transfer curve Skia's mask gamma assumes for the device
/// (`SkColorSpaceLuminance`).
#[derive(Clone, Copy, Debug)]
pub enum DeviceGamma {
	/// The sRGB curve (`SK_GAMMA_SRGB`).
	#[cfg_attr(portable, expect(dead_code, reason = "Chrome's macOS and Windows gamma"))]
	Srgb,
	/// A power curve (`SK_GAMMA_EXPONENT`).
	#[cfg_attr(coretext, expect(dead_code, reason = "Chrome's Linux and tuned Windows gamma"))]
	Power(f32),
}

impl DeviceGamma {
	/// Encoded luminance to linear (`toLuma`).
	fn to_linear(self, v: f32) -> f32 {
		match self {
			Self::Srgb => srgb_to_linear(v),
			Self::Power(gamma) => v.powf(gamma),
		}
	}

	/// Linear luminance to encoded (`fromLuma`).
	fn to_encoded(self, v: f32) -> f32 {
		match self {
			Self::Srgb => linear_to_srgb(v),
			Self::Power(gamma) => v.powf(gamma.recip()),
		}
	}
}

/// Snaps a channel to the 3 luminance bits of `SkMaskGamma` and scales it back
/// to `0..=255` (`CanonicalColor`).
const fn canonical(c: u32) -> u32 {
	let base = (c >> 5) << 5;
	base | (base >> 3) | (base >> 6)
}

/// Skia's A8 luminance (`SkComputeLuminance`): its own 8-bit fixed-point
/// weights, kept verbatim so the gamma table choice matches Chrome's bit for
/// bit.
pub const fn luminance(r: u32, g: u32, b: u32) -> u32 {
	(r * 54 + g * 183 + b * 19) >> 8
}

/// Index of the mask gamma table Skia pre-blends with for text color `rgb`:
/// the canonical color (`MakeRecAndEffects`), scaled by `num / den` and
/// re-canonicalized (`onFilterRec`), reduced to a canonical gray
/// (`PreprocessRec` for A8), then its top 3 bits (`preBlend`).
pub fn gamma_table(rgb: Rgb8, num: u32, den: u32) -> u8 {
	let [r, g, b] = rgb
		.0
		.map(|c| canonical(canonical(u32::from(c)) * num / den));
	(canonical(luminance(r, g, b)) >> 5) as u8
}

/// Maps A8 `coverage` through the table of `tables` that `mask` selects
/// when it is [`GlyphMask::PreBlended`]; other masks keep plain coverage.
#[cfg(not(coretext))]
pub fn pre_blend(tables: &[[u8; 256]; 8], mask: GlyphMask, coverage: &mut [u8]) {
	if let GlyphMask::PreBlended(table) = mask {
		let table = &tables[usize::from(table & 7)];
		for c in coverage {
			*c = table[usize::from(*c)];
		}
	}
}

/// Skia's mask gamma pre-blend tables for the 8 canonical luminances
/// (`SkTMaskGamma_build_correcting_lut`): each boosts coverage by
/// `contrast` (tapering off as the text nears white), then maps it so a
/// gamma-space blend of the text luminance over its guessed opposite
/// background matches a blend in `gamma`'s linear space.
pub fn mask_gamma_tables(gamma: DeviceGamma, contrast: f32) -> [[u8; 256]; 8] {
	let mut tables = [[0u8; 256]; 8];
	for (index, table) in (0u32..).zip(&mut tables) {
		let src = canonical(index << 5) as f32 / 255.0;
		let dst = 1.0 - src;
		let (lin_src, lin_dst) = (gamma.to_linear(src), gamma.to_linear(dst));
		let contrast = contrast * lin_dst;
		for (i, out) in (0u8..=255).zip(table.iter_mut()) {
			let raw = f32::from(i) / 255.0;
			let a = raw + (1.0 - raw) * contrast * raw;
			let v = if (src - dst).abs() < 1.0 / 256.0 {
				a
			} else {
				let blended = gamma.to_encoded(lin_src * a + (1.0 - a) * lin_dst);
				(blended - dst) / (src - dst)
			};
			*out = (255.0 * v + 0.5).floor().clamp(0.0, 255.0) as u8;
		}
	}
	tables
}
