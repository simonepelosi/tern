//! CoreText glyph rasterization with the setup of Skia's `SkScalerContext_Mac`
//! and `SkTypeface_Mac::onFilterRec`, as Blink configures them per
//! `-webkit-font-smoothing` (`font_platform_data_mac.mm`):
//!
//! - `antialiased`: `Edging::kAntiAlias` with hinting off, an A8 mask of
//!   CoreGraphics' undilated antialiased coverage (255 − G), no pre-blend.
//! - `auto`: `Edging::kSubpixelAntiAlias` with hinting on. Without LCD text
//!   (current macOS) Skia draws with CoreGraphics font smoothing (dilated
//!   stems), undoes CG's 2.0 coverage gamma per channel (`v² / 255`), reduces
//!   to A8 by luminance and applies the mask gamma pre-blend (sRGB, contrast
//!   0) for the text color's luminance halved.
//! - `none`: `Edging::kAlias`, a 1-bit mask of aliased CoreGraphics output.
//!
//! `-stencil-font-thicken` draws with thickening instead:
//! CoreGraphics font smoothing into an alpha-only bitmap in linear gray, the
//! fill's gray the strength (brighter dilates more), its coverage kept as
//! drawn.

use std::{
	ptr::{self, NonNull},
	sync::LazyLock,
};

use objc2_core_foundation::{CFRetained, CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
	CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
	CGTextDrawingMode, kCGColorSpaceLinearGray,
};
use objc2_core_text::{CTFont, CTFontOrientation, CTFontUIFontType};
use stencil_color::Rgb8;

use super::{Cf, derive};
use crate::{
	backend::{MAX_EDGE, PAD, color},
	fonts::{Face, FontInstance, SizedFont},
	raster::{
		DeviceGamma, FontSmoothing, GlyphBitmap, GlyphMask, gamma_table, luminance, mask_gamma_tables,
	},
};

/// What CoreGraphics font smoothing does on this system
/// (`SkCTFontSmoothBehavior`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SmoothBehavior {
	/// Smoothing changes nothing (disabled by the user).
	None,
	/// Grayscale smoothing: stems dilate (macOS 10.14+).
	Some,
	/// LCD subpixel smoothing (color fringes).
	Subpixel,
}

/// Loads the system font and the glyph the CoreText probes draw.
fn probe_glyph() -> Option<(CFRetained<CTFont>, u16)> {
	// SAFETY: plain constructor; `None` selects the current system language.
	let font = unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, 16.0, None) };
	let Some(font) = font else {
		tracing::warn!("cannot load CoreText font for smoothing probe");
		return None;
	};
	let glyph = probe_id(&font)?;
	Some((font, glyph))
}

/// Looks the `H` glyph up in `font`, the glyph the CoreText probes draw.
fn probe_id(font: &CTFont) -> Option<u16> {
	let mut glyph = 0u16;
	let ch = u16::from(b'H');
	// SAFETY: one character and one glyph slot, both live for the call.
	let found =
		unsafe { font.glyphs_for_characters(NonNull::from(&ch), NonNull::from(&mut glyph), 1) };
	if !found {
		tracing::warn!("CoreText smoothing probe glyph is missing");
		return None;
	}
	Some(glyph)
}

/// Probes CoreGraphics like `SkCTFontGetSmoothBehavior`: the same glyph drawn
/// white on black with and without smoothing, compared pixel by pixel.
static SMOOTH_BEHAVIOR: LazyLock<SmoothBehavior> = LazyLock::new(|| {
	let Some((font, glyph)) = probe_glyph() else {
		return SmoothBehavior::None;
	};
	let (Some(plain), Some(smooth)) = (probe(&font, glyph, false), probe(&font, glyph, true)) else {
		tracing::warn!("cannot create CoreGraphics smoothing probe");
		return SmoothBehavior::None;
	};
	let mut behavior = SmoothBehavior::None;
	for (a, b) in plain
		.as_chunks::<4>()
		.0
		.iter()
		.zip(smooth.as_chunks::<4>().0)
	{
		if b[0] != b[1] || b[0] != b[2] {
			return SmoothBehavior::Subpixel;
		}
		if a != b {
			behavior = SmoothBehavior::Some;
		}
	}
	behavior
});

/// Side of the smoothing probe bitmap.
const PROBE: usize = 16;

/// Draws `glyph` white on black into a `PROBE`² BGRX bitmap.
fn probe(font: &CTFont, glyph: u16, smooth: bool) -> Option<Vec<u8>> {
	let mut pixels = vec![0u8; PROBE * PROBE * 4];
	let space = CGColorSpace::new_device_rgb()?;
	let info = CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0;
	// SAFETY: `pixels` holds `PROBE * PROBE * 4` bytes and outlives the
	// context, which is dropped at the end of this function.
	let context = unsafe {
		CGBitmapContextCreate(
			pixels.as_mut_ptr().cast(),
			PROBE,
			PROBE,
			8,
			PROBE * 4,
			Some(&space),
			info,
		)
	}?;
	let c = Some(&*context);
	CGContext::set_should_smooth_fonts(c, smooth);
	CGContext::set_should_antialias(c, true);
	CGContext::set_text_drawing_mode(c, CGTextDrawingMode::Fill);
	CGContext::set_gray_fill_color(c, 1.0, 1.0);
	draw_glyph(font, glyph, CGPoint::new(0.0, 3.0), &context);
	drop(context);
	Some(pixels)
}

/// The coverage mask Skia produces for `smoothing` with text color `rgb`.
pub fn glyph_mask(smoothing: FontSmoothing, rgb: Rgb8) -> GlyphMask {
	match smoothing {
		FontSmoothing::Antialiased => GlyphMask::Antialiased,
		FontSmoothing::None => GlyphMask::Aliased,
		FontSmoothing::Thicken(strength) => GlyphMask::Thickened(strength),
		FontSmoothing::Auto => match *SMOOTH_BEHAVIOR {
			// Hinting drops to none: plain antialiased coverage, no pre-blend.
			SmoothBehavior::None => GlyphMask::Antialiased,
			SmoothBehavior::Some => GlyphMask::Smoothed(gamma_table(rgb, 1, 2)),
			SmoothBehavior::Subpixel => GlyphMask::Smoothed(gamma_table(rgb, 3, 4)),
		},
	}
}

/// Chrome's mask gamma on macOS (`SK_GAMMA_SRGB`, `SK_GAMMA_CONTRAST=0.0`).
static GAMMA_TABLES: LazyLock<[[u8; 256]; 8]> =
	LazyLock::new(|| mask_gamma_tables(DeviceGamma::Srgb, 0.0));

/// Undoes CoreGraphics' 2.0 smoothing gamma on a channel of the black-on-white
/// bitmap (`gLinearCoverageFromCGLCDValue`).
const fn linear_cg(v: u8) -> u32 {
	let v = v as u32;
	(v * v + 128) / 255
}

/// Rasterizes `glyph` of `sized` (an instance `font` of `face`) at x-subpixel
/// `bin` with coverage `mask`; `None` when CoreText fails or the glyph is too
/// large.
pub fn rasterize(
	face: &mut Face,
	font: &FontInstance,
	sized: &mut SizedFont,
	glyph: u16,
	bin: u8,
	mask: GlyphMask,
) -> Option<GlyphBitmap> {
	// A font with portable color layers doesn't need a CoreText handle.
	let _ = prepare_raster(face, font, sized);
	rasterize_prepared(face, font, sized, glyph, bin, mask)
}

/// Performs the lazy setup `sized` needs before it can be drawn: building its
/// CoreText font from `face` and `font` when the cache is empty.
pub fn prepare_raster(face: &mut Face, font: &FontInstance, sized: &mut SizedFont) -> Option<()> {
	let skew = font.skew;
	if sized.platform.0.is_none() {
		let base = face.platform.base(&face.data, face.index)?;
		let matrix =
			CGAffineTransform { a: 1.0, b: 0.0, c: f64::from(skew), d: 1.0, tx: 0.0, ty: 0.0 };
		let ct =
			derive(base, f64::from(sized.px), (skew != 0.0).then_some(&matrix), &font.variations);
		sized.platform.0 = Some(Cf(ct));
	}
	Some(())
}

/// Draws `glyph` of a previously prepared `sized` (an instance `font` of
/// `face`) at x-subpixel `bin` with coverage `mask`, without mutating caches.
pub fn rasterize_prepared(
	face: &Face,
	font: &FontInstance,
	sized: &SizedFont,
	glyph: u16,
	bin: u8,
	mask: GlyphMask,
) -> Option<GlyphBitmap> {
	if face.color
		&& let Some(bitmap) = color::rasterize_colr(face, font, sized.px, glyph, bin)
	{
		return Some(bitmap);
	}
	let ct = sized.platform.0.as_deref()?;
	let mask = if face.color {
		Mask::Color
	} else {
		match mask {
			GlyphMask::Antialiased => Mask::Antialiased,
			GlyphMask::Aliased => Mask::Aliased,
			GlyphMask::Smoothed(table) => Mask::Smoothed(&GAMMA_TABLES[usize::from(table & 7)]),
			GlyphMask::PreBlended(table) => Mask::PreBlended(&GAMMA_TABLES[usize::from(table & 7)]),
			GlyphMask::Thickened(strength) => Mask::Thickened(strength),
		}
	};
	raster_glyph(ct, glyph, bin, font.skew, mask)
}

/// Output format of one glyph raster.
#[derive(Clone, Copy)]
enum Mask {
	/// A8, antialiased without smoothing.
	Antialiased,
	/// A8 of aliased output (0 or 255).
	Aliased,
	/// A8 of smoothed output through a mask gamma table.
	Smoothed(&'static [u8; 256]),
	/// A8, antialiased without smoothing, through a mask gamma table.
	PreBlended(&'static [u8; 256]),
	/// A8 of smoothed output drawn alpha-only, the fill's gray the strength.
	Thickened(u8),
	/// Premultiplied RGBA of a color glyph.
	Color,
}

impl Mask {
	/// Bytes per pixel of the bitmap drawn: alpha alone when thickened,
	/// BGRX or BGRA otherwise.
	const fn bpp(self) -> usize {
		match self {
			Self::Thickened(_) => 1,
			_ => 4,
		}
	}

	/// Coverage (alpha for color glyphs) of one pixel ([`Mask::bpp`] bytes);
	/// the other A8 masks come from black-on-white BGRX bitmaps.
	const fn coverage(self, p: &[u8]) -> u8 {
		match self {
			Self::Color => p[3],
			Self::Thickened(_) => p[0],
			Self::Antialiased => 255 - p[1],
			Self::PreBlended(table) => table[255 - p[1] as usize],
			// `cgpixels_to_bits`: ink where the blue byte is below half.
			Self::Aliased => {
				if p[0] < 128 {
					255
				} else {
					0
				}
			},
			Self::Smoothed(table) => {
				let lum =
					luminance(255 - linear_cg(p[2]), 255 - linear_cg(p[1]), 255 - linear_cg(p[0]));
				table[lum as usize]
			},
		}
	}
}

/// Creates the bitmap context `mask` draws in over `pixels`: alpha-only in
/// linear gray for [`Mask::Thickened`], BGRA premultiplied for
/// [`Mask::Color`], BGRX otherwise.
///
/// # Safety
///
/// `pixels` must hold `width * height * mask.bpp()` bytes and outlive the
/// context.
unsafe fn bitmap_context(
	pixels: &mut [u8],
	width: usize,
	height: usize,
	mask: Mask,
) -> Option<CFRetained<CGContext>> {
	let (space, info) = match mask {
		Mask::Thickened(_) => {
			// SAFETY: a constant CoreGraphics exports, read once.
			let name = unsafe { kCGColorSpaceLinearGray };
			(CGColorSpace::with_name(Some(name))?, CGImageAlphaInfo::Only.0)
		},
		Mask::Color => (
			CGColorSpace::new_device_rgb()?,
			CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0,
		),
		_ => (
			CGColorSpace::new_device_rgb()?,
			CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0,
		),
	};
	// SAFETY: the caller guarantees the buffer size and lifetime.
	unsafe {
		CGBitmapContextCreate(
			pixels.as_mut_ptr().cast(),
			width,
			height,
			8,
			width * mask.bpp(),
			Some(&space),
			info,
		)
	}
}

/// Draws one glyph into a CoreGraphics bitmap and crops it to its ink.
fn raster_glyph(font: &CTFont, glyph: u16, bin: u8, skew: f32, mask: Mask) -> Option<GlyphBitmap> {
	let color = matches!(mask, Mask::Color);
	// SAFETY: `glyph` is a valid single-element buffer; a null rect array is
	// allowed.
	let bounds = unsafe {
		font.bounding_rects_for_glyphs(
			CTFontOrientation::Horizontal,
			NonNull::from(&glyph),
			ptr::null_mut(),
			1,
		)
	};
	if !(bounds.size.width > 0.0 && bounds.size.height > 0.0) {
		return Some(GlyphBitmap { color, ..GlyphBitmap::default() });
	}
	let (mut x0, mut x1) = (bounds.origin.x, bounds.origin.x + bounds.size.width);
	let (y0, y1) = (bounds.origin.y, bounds.origin.y + bounds.size.height);
	if skew != 0.0 {
		let skew = f64::from(skew);
		let (a, b) = (skew * y0, skew * y1);
		x0 += a.min(b).min(0.0);
		x1 += a.max(b).max(0.0);
	}
	let left = (x0 - PAD).floor();
	let right = (x1 + PAD + 1.0).ceil();
	let bottom = (y0 - PAD).floor();
	let top = (y1 + PAD).ceil();
	if right - left > MAX_EDGE || top - bottom > MAX_EDGE {
		return None;
	}
	let (width, height) = ((right - left) as usize, (top - bottom) as usize);
	let mut pixels = vec![0u8; width * height * mask.bpp()];
	{
		// SAFETY: `pixels` holds `width * height * mask.bpp()` bytes and
		// outlives the context, which is dropped at the end of this block.
		let context = unsafe { bitmap_context(&mut pixels, width, height, mask) }?;
		let c = Some(&*context);
		// The A8 masks but the thickened one read black ink off white; the
		// thickened one's alpha starts clear.
		if !matches!(mask, Mask::Color | Mask::Thickened(_)) {
			CGContext::set_rgb_fill_color(c, 1.0, 1.0, 1.0, 1.0);
			CGContext::fill_rect(
				c,
				CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width as f64, height as f64)),
			);
		}
		let smooth = matches!(mask, Mask::Smoothed(_) | Mask::Thickened(_));
		CGContext::set_allows_font_smoothing(c, smooth);
		CGContext::set_should_smooth_fonts(c, smooth);
		let antialias = !matches!(mask, Mask::Aliased);
		CGContext::set_allows_antialiasing(c, antialias);
		CGContext::set_should_antialias(c, antialias);
		CGContext::set_allows_font_subpixel_positioning(c, true);
		CGContext::set_should_subpixel_position_fonts(c, true);
		CGContext::set_allows_font_subpixel_quantization(c, false);
		CGContext::set_should_subpixel_quantize_fonts(c, false);
		CGContext::set_text_drawing_mode(c, CGTextDrawingMode::Fill);
		match mask {
			// Smoothing dilates stems by the fill's brightness.
			Mask::Thickened(strength) => {
				CGContext::set_gray_fill_color(c, f64::from(strength) / 255.0, 1.0);
			},
			_ => CGContext::set_rgb_fill_color(c, 0.0, 0.0, 0.0, 1.0),
		}
		let origin = CGPoint::new(-left + f64::from(bin) * 0.25, -bottom);
		if color {
			CGContext::set_text_matrix(c, CGAffineTransform {
				a:  1.0,
				b:  0.0,
				c:  0.0,
				d:  1.0,
				tx: 0.0,
				ty: 0.0,
			});
			// SAFETY: one glyph and one position, both live for the call.
			unsafe { font.draw_glyphs(NonNull::from(&glyph), NonNull::from(&origin), 1, &context) };
		} else {
			draw_glyph(font, glyph, origin, &context);
		}
	}
	Some(crop(&pixels, width, height, left as i32, top as i32, mask))
}

/// Draws `glyph` of `font` with its origin at `origin` through CoreGraphics.
///
/// `CTFontDrawGlyphs` puts the same pixels down, but first asks whether the
/// font writes a connected script, to find neighbours that overlap: about
/// 9 ms on each thread that draws first, for a glyph drawn alone. It stays
/// for color glyphs, which CoreGraphics does not draw.
fn draw_glyph(font: &CTFont, glyph: u16, origin: CGPoint, context: &CGContext) {
	let c = Some(context);
	// SAFETY: plain getters on a live font; a null descriptor slot is allowed.
	let (graphics, size, matrix) =
		unsafe { (font.graphics_font(ptr::null_mut()), font.size(), font.matrix()) };
	CGContext::set_font(c, Some(&graphics));
	CGContext::set_font_size(c, size);
	CGContext::set_text_matrix(c, matrix);
	// Positions are in text space, which the font's matrix slants.
	let at = CGPoint::new(origin.x - matrix.c * origin.y, origin.y);
	// SAFETY: one glyph and one position, both live for the call.
	unsafe { CGContext::show_glyphs_at_positions(c, &raw const glyph, &raw const at, 1) };
}

/// Converts the pixels `mask` drew to A8 coverage or (color glyphs) RGBA
/// and crops to the rows and columns with ink.
fn crop(
	pixels: &[u8],
	width: usize,
	height: usize,
	left: i32,
	top: i32,
	mask: Mask,
) -> GlyphBitmap {
	let color = matches!(mask, Mask::Color);
	let bpp = mask.bpp();
	let value = |x: usize, y: usize| mask.coverage(&pixels[(y * width + x) * bpp..][..bpp]);
	let (mut x0, mut y0, mut x1, mut y1) = (width, height, 0, 0);
	for y in 0..height {
		for x in 0..width {
			if value(x, y) != 0 {
				x0 = x0.min(x);
				x1 = x1.max(x + 1);
				y0 = y0.min(y);
				y1 = y1.max(y + 1);
			}
		}
	}
	if x0 >= x1 {
		return GlyphBitmap { color, ..GlyphBitmap::default() };
	}
	let (w, h) = (x1 - x0, y1 - y0);
	let mut data = Vec::with_capacity(w * h * if color { 4 } else { 1 });
	for y in y0..y1 {
		for x in x0..x1 {
			if color {
				let p = &pixels[(y * width + x) * 4..][..4];
				data.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
			} else {
				data.push(value(x, y));
			}
		}
	}
	GlyphBitmap {
		width: w as u32,
		height: h as u32,
		left: left + x0 as i32,
		top: top - y0 as i32,
		data,
		color,
	}
}

#[cfg(test)]
mod tests {
	use skrifa::Tag;

	use super::{
		super::{FaceData, FaceHandle, family_font},
		*,
	};

	/// Glyphs drawn through CoreGraphics match `CTFontDrawGlyphs` byte for
	/// byte: varied weights, synthetic slant, smoothing, subpixel positions,
	/// and system faces with other outline formats (`PingFang`'s `hvgl`).
	#[test]
	fn glyphs_match_what_coretext_draws() {
		const SIDE: usize = 96;
		let slant = CGAffineTransform { a: 1.0, b: 0.0, c: 0.25, d: 1.0, tx: 0.0, ty: 0.0 };
		let mut face = FaceHandle::default();
		let data: &'static [u8] = include_bytes!("../../../tests/fixtures/GeistVariable.ttf");
		let geist = face.base(&FaceData::from(data), 0).expect("Geist loads");
		let mut fonts = Vec::new();
		for matrix in [None, Some(&slant)] {
			for weight in [400.0, 600.0, 900.0] {
				fonts.push(derive(geist, 26.0, matrix, &[(Tag::new(b"wght"), weight)]));
			}
			for family in ["PingFang SC", "Times", "Geeza Pro", "Zapfino"] {
				if let Some(font) = family_font(family, 400.0, false, 100.0) {
					fonts.push(derive(&font, 26.0, matrix, &[]));
				}
			}
		}
		let draw = |font: &CTFont, glyph: u16, mask: Mask, x: f64, coretext: bool| {
			let mut pixels = vec![0u8; SIDE * SIDE * mask.bpp()];
			// SAFETY: `pixels` holds the bytes and outlives the context.
			let context = unsafe { bitmap_context(&mut pixels, SIDE, SIDE, mask) }.expect("a context");
			let c = Some(&*context);
			let smooth = matches!(mask, Mask::Thickened(_));
			CGContext::set_allows_font_smoothing(c, smooth);
			CGContext::set_should_smooth_fonts(c, smooth);
			CGContext::set_should_subpixel_position_fonts(c, true);
			CGContext::set_should_subpixel_quantize_fonts(c, false);
			CGContext::set_gray_fill_color(c, 0.8, 1.0);
			let origin = CGPoint::new(x, 32.0);
			if coretext {
				// SAFETY: one glyph and one position, both live for the call.
				unsafe { font.draw_glyphs(NonNull::from(&glyph), NonNull::from(&origin), 1, &context) };
			} else {
				draw_glyph(font, glyph, origin, &context);
			}
			drop(context);
			pixels
		};
		for font in &fonts {
			let mut inked = 0;
			for glyph in 1..60 {
				let x = 24.0 + f64::from(glyph % 4) * 0.25;
				for mask in [Mask::Antialiased, Mask::Thickened(200)] {
					let pixels = draw(font, glyph, mask, x, false);
					assert!(pixels == draw(font, glyph, mask, x, true), "{font:?} glyph {glyph}");
					inked += usize::from(pixels.iter().any(|&p| p != 0));
				}
			}
			assert!(inked > 20, "{font:?} drew {inked} glyphs");
		}
	}
}
