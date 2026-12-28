//! DirectWrite glyph rasterization with the setup of Skia's
//! `SkScalerContext_DW`, as Blink configures it on Windows
//! (`font_platform_data_win.cc`: antialiased, subpixel positioned, hinted,
//! embedded bitmaps allowed): grayscale coverage from
//! `IDWriteGlyphRunAnalysis` in the rendering mode Skia picks for the face
//! and size ([`mode`]), and `ClearType` stripe coverage for the variants the
//! renderer draws over opaque backgrounds while the system smooths text with
//! `ClearType` ([`subpixel_mask`]). At small sizes
//! TrueType outlines without hinting instructions use the portable backend's
//! vertical grid fitting instead. Both paths use the same Windows mask gamma
//! ([`PRE_BLEND`]). Color glyphs paint from the font bytes ([`color`]).
//! Glyphs DirectWrite gives no bounds and faces it rejects fall back to
//! unhinted outlines.

use std::{mem::ManuallyDrop, ptr, sync::LazyLock};

use skrifa::{
	FontRef, MetadataProvider, Tag,
	outline::{HintingInstance, OutlineGlyphFormat},
	raw::{TableProvider, tables::gasp::GaspRangeBehavior},
};
use smallvec::SmallVec;
use stencil_color::{LcdInk, Rgb8};
use windows::Win32::{
	Foundation::ERROR_SUCCESS,
	Graphics::{
		DirectWrite::{
			DWRITE_FONT_AXIS_TAG, DWRITE_FONT_AXIS_VALUE, DWRITE_FONT_SIMULATIONS_NONE,
			DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN, DWRITE_GRID_FIT_MODE_ENABLED, DWRITE_MATRIX,
			DWRITE_MEASURING_MODE, DWRITE_MEASURING_MODE_GDI_CLASSIC, DWRITE_MEASURING_MODE_NATURAL,
			DWRITE_RENDERING_MODE, DWRITE_RENDERING_MODE_GDI_CLASSIC, DWRITE_RENDERING_MODE_NATURAL,
			DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXT_ANTIALIAS_MODE_CLEARTYPE,
			DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE, DWRITE_TEXTURE_ALIASED_1x1,
			DWRITE_TEXTURE_CLEARTYPE_3x1, IDWriteFontFace, IDWriteFontFace5,
		},
		Gdi::{DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, EnumDisplayDevicesW},
	},
	System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW},
	UI::WindowsAndMessaging::{
		FE_FONTSMOOTHINGCLEARTYPE, FE_FONTSMOOTHINGORIENTATIONBGR, FE_FONTSMOOTHINGORIENTATIONRGB,
		SPI_GETFONTSMOOTHING, SPI_GETFONTSMOOTHINGORIENTATION, SPI_GETFONTSMOOTHINGTYPE,
		SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
	},
};
use windows_core::{HSTRING, Interface, PCWSTR};

use super::{Com, dwrite};
use crate::{
	backend::{MAX_EDGE, color, outline},
	fonts::{Face, FontInstance, SizedFont, symbolic},
	raster::{
		DeviceGamma, FontSmoothing, GlyphBitmap, GlyphMask, Stripes, gamma_table, mask_gamma_tables,
		pre_blend,
	},
};

/// Skia's upper limit for small-text grid fitting, in device pixels.
const SMALL_PX: f32 = 20.0;

/// How DirectWrite draws one font instance at one size.
struct Setup {
	/// The DirectWrite face at the instance's variation position.
	face:      Com<IDWriteFontFace>,
	/// Em size glyphs draw at, in device px.
	size:      f32,
	/// Rendering mode ([`mode`]).
	rendering: DWRITE_RENDERING_MODE,
	/// Measuring mode the glyphs draw for.
	measuring: DWRITE_MEASURING_MODE,
}

/// Chosen once per size and variation position, not per glyph or subpixel bin.
enum Rasterizer {
	Native(Setup),
	Outline(Option<HintingInstance>),
}

impl Rasterizer {
	fn new(face: &mut Face, font: &FontInstance, px: f32) -> Self {
		let data = FontRef::from_index(&face.data, face.index)
			.expect("face bytes parsed when the face was loaded");
		let (size, rendering, measuring) = mode(&data, px, font.skew == 0.0);
		// Symmetric AA leaves flat stems spread across rows if there are no
		// instructions to fit them. Keep native hints, bitmap strikes and
		// symbols; fit only the y coordinates of small unhinted text.
		if px <= SMALL_PX
			&& rendering == DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC
			&& measuring == DWRITE_MEASURING_MODE_NATURAL
			&& !face.color
			&& !hinted(&data)
			&& !symbolic(&data)
		{
			let outlines = data.outline_glyphs();
			if outlines.format() == Some(OutlineGlyphFormat::Glyf)
				&& let Ok(hinter) =
					outline::light_hinter(&mut face.platform.engine, &outlines, font, px)
			{
				return Self::Outline(Some(hinter));
			}
		}
		let Some(base) = face.platform.base(&face.data, face.index) else {
			return Self::Outline(None);
		};
		let face = instance(base, &font.variations);
		Self::Native(Setup { face: Com(face), size, rendering, measuring })
	}
}

/// Rasterizer for a sized font, created on its first atlas miss.
#[derive(Default)]
pub struct SizedHandle(Option<Rasterizer>);

/// `base` at the variation position `variations` (user-space values) from
/// its font resource (Windows 10 1709); `base` itself for a static face, or
/// before 1709, whose DirectWrite draws default instances only.
fn instance(base: &IDWriteFontFace, variations: &[(Tag, f32)]) -> IDWriteFontFace {
	let varied = || -> Option<IDWriteFontFace> {
		let face: IDWriteFontFace5 = base.cast().ok()?;
		let values: SmallVec<[DWRITE_FONT_AXIS_VALUE; 2]> = variations
			.iter()
			.map(|&(tag, value)| DWRITE_FONT_AXIS_VALUE {
				axisTag: DWRITE_FONT_AXIS_TAG(u32::from_le_bytes(tag.to_be_bytes())),
				value,
			})
			.collect();
		// SAFETY: plain calls on a live face; axes left out take their
		// defaults, as skrifa's coordinates do.
		unsafe {
			if !face.HasVariations().as_bool() {
				return None;
			}
			let face = face
				.GetFontResource()
				.ok()?
				.CreateFontFace(DWRITE_FONT_SIMULATIONS_NONE, &values)
				.ok()?;
			Some(face.into())
		}
	};
	varied().unwrap_or_else(|| base.clone())
}

/// A `gasp` table range: the sizes `min..=max` ppem share `behavior`.
struct GaspRange {
	/// Smallest ppem of the range.
	min:      i32,
	/// Largest ppem of the range.
	max:      i32,
	/// The table's version.
	version:  u16,
	/// Rendering behavior of the range.
	behavior: GaspRangeBehavior,
}

/// The `gasp` range of `font` that holds `ppem` (Skia's `get_gasp_range`).
fn gasp_range(font: &FontRef, ppem: i32) -> Option<GaspRange> {
	let gasp = font.gasp().ok()?;
	let version = gasp.version();
	if version > 1 {
		return None;
	}
	let mut min = -1;
	for range in gasp.gasp_ranges() {
		let max = i32::from(range.range_max_ppem());
		if min < ppem && ppem <= max {
			let behavior = range.range_gasp_behavior();
			return Some(GaspRange { min: min + 1, max, version, behavior });
		}
		min = max;
	}
	None
}

/// Whether `font`'s `EBLC` table has a square strike within `min..=max`
/// ppem holding more than a few glyphs (Skia's `has_bitmap_strike`, less its
/// `EBSC` check, which only bitmap-only fonts need).
fn has_bitmap_strike(font: &FontRef, (min, max): (i32, i32)) -> bool {
	let Ok(eblc) = font.eblc() else {
		return false;
	};
	(eblc.major_version(), eblc.minor_version()) == (2, 0)
		&& eblc.bitmap_sizes().iter().any(|strike| {
			let ppem = i32::from(strike.ppem_x());
			strike.ppem_x() == strike.ppem_y()
				&& (min..=max).contains(&ppem)
				&& strike.end_glyph_index().to_u32() >= strike.start_glyph_index().to_u32() + 3
		})
}

/// Whether `font` carries TrueType hinting instructions (`maxp` 1.0 with a
/// non-zero `maxSizeOfInstructions`).
fn hinted(font: &FontRef) -> bool {
	font
		.maxp()
		.ok()
		.and_then(|maxp| maxp.max_size_of_instructions())
		.is_some_and(|size| size != 0)
}

/// Skia's render size, rendering mode and measuring mode for `font` at `px`
/// device px, `axis_aligned` unless synthetic italic slants it. The GDI
/// size is `px` rounded to 1/64. An embedded bitmap strike for the size
/// (over the whole grid-fit-only `gasp` range around it) draws GDI classic
/// at the GDI size, or natural symmetric when slanted; else a version 1
/// `gasp` table's symmetric smoothing flag decides; else glyphs above 20 px
/// and fonts without TrueType hints draw natural symmetric, and the rest
/// natural (asymmetric) at the GDI size, since such fonts' hints were only
/// ever tested with GDI's `ClearType` (crbug.com/385897).
fn mode(
	font: &FontRef,
	px: f32,
	axis_aligned: bool,
) -> (f32, DWRITE_RENDERING_MODE, DWRITE_MEASURING_MODE) {
	let gdi = (px * 64.0).round() / 64.0;
	let gdi = if gdi == 0.0 { 1.0 } else { gdi };
	let ppem = gdi as i32;
	let strike = gasp_range(font, ppem)
		.filter(|range| range.behavior.bits() == GaspRangeBehavior::GASP_GRIDFIT.bits())
		.map_or((ppem, ppem), |range| (range.min, range.max));
	let (size, rendering, mut measuring) = if has_bitmap_strike(font, strike) {
		let rendering = if axis_aligned {
			DWRITE_RENDERING_MODE_GDI_CLASSIC
		} else {
			DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC
		};
		(gdi, rendering, DWRITE_MEASURING_MODE_GDI_CLASSIC)
	} else if let Some(range) =
		gasp_range(font, gdi.round() as i32).filter(|range| range.version >= 1)
	{
		let rendering = if range
			.behavior
			.contains(GaspRangeBehavior::GASP_SYMMETRIC_SMOOTHING)
		{
			DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC
		} else {
			DWRITE_RENDERING_MODE_NATURAL
		};
		(px, rendering, DWRITE_MEASURING_MODE_NATURAL)
	} else if px > SMALL_PX || !hinted(font) {
		(px, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_MEASURING_MODE_NATURAL)
	} else {
		(gdi, DWRITE_RENDERING_MODE_NATURAL, DWRITE_MEASURING_MODE_NATURAL)
	};
	// GDI measuring does not suit CBDT fonts (Skia, DirectWrite 10.0.18362).
	if measuring != DWRITE_MEASURING_MODE_NATURAL && font.table_data(Tag::new(b"CBDT")).is_some() {
		measuring = DWRITE_MEASURING_MODE_NATURAL;
	}
	(size, rendering, measuring)
}

/// Chrome's mask gamma on Windows: sRGB at contrast 1.0 (`SK_GAMMA_SRGB`,
/// `SK_GAMMA_CONTRAST=1.0`), or the `ClearType` Text Tuner's gamma and
/// contrast once the user ran it ([`cleartype_tuning`]).
static PRE_BLEND: LazyLock<[[u8; 256]; 8]> = LazyLock::new(|| {
	let (gamma, contrast) = cleartype_tuning().unwrap_or((DeviceGamma::Srgb, 1.0));
	mask_gamma_tables(gamma, contrast)
});

/// The `ClearType` Text Tuner's gamma and enhanced contrast, as DirectWrite's
/// default rendering parameters report them, when the user ran the tuner
/// for the primary display (it leaves a key for the display under
/// `HKCU\Software\Microsoft\Avalon.Graphics`); clamped like Skia's surface
/// properties, gamma below 4 (0 for sRGB) and contrast within 0–1. Chrome
/// reads the same (`ui/gfx/font_util_win.cc`).
fn cleartype_tuning() -> Option<(DeviceGamma, f32)> {
	let display = primary_display()?;
	let key = HSTRING::from(format!(r"Software\Microsoft\Avalon.Graphics\{display}"));
	let mut opened = HKEY::default();
	// SAFETY: the out pointer is a live local; the key opened is closed.
	unsafe {
		if RegOpenKeyExW(HKEY_CURRENT_USER, &key, None, KEY_READ, &raw mut opened) != ERROR_SUCCESS {
			return None;
		}
		let _ = RegCloseKey(opened);
	}
	// SAFETY: plain calls on the live factory and its parameters.
	let (gamma, contrast) = unsafe {
		let params = dwrite()?.factory.CreateRenderingParams().ok()?;
		(params.GetGamma(), params.GetEnhancedContrast())
	};
	tracing::debug!(gamma, contrast, "ClearType Text Tuner settings");
	let gamma = gamma.clamp(0.0, 4.0 - f32::EPSILON);
	let gamma = if gamma == 0.0 {
		DeviceGamma::Srgb
	} else {
		DeviceGamma::Power(gamma)
	};
	Some((gamma, contrast.clamp(0.0, 1.0)))
}

/// The primary display's device name, `DISPLAY1` of `\\.\DISPLAY1`.
fn primary_display() -> Option<String> {
	for index in 0.. {
		let mut device =
			DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
		// SAFETY: the structure is live and its size set.
		if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &raw mut device, 0) }.as_bool() {
			return None;
		}
		if device.StateFlags.contains(DISPLAY_DEVICE_PRIMARY_DEVICE) {
			let name = &device.DeviceName;
			let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
			let name = String::from_utf16_lossy(&name[..len]);
			return name.rsplit('\\').next().map(str::to_owned);
		}
	}
	None
}

/// The order of the color stripes `ClearType` draws for, while the system
/// smooths text with `ClearType` (Settings › Personalization › Fonts › Adjust
/// `ClearType` text), as Chrome's `GetFontRenderParams` reads it: `None` for
/// standard smoothing or none. Read once, as glyph keys carry it.
static CLEARTYPE: LazyLock<Option<Stripes>> = LazyLock::new(|| {
	let mut on = 0;
	let mut kind = 0;
	let mut orientation = 0;
	// SAFETY: these documented queries each write a 32-bit value (BOOL or
	// UINT) to the live local supplied for it.
	unsafe {
		font_setting(SPI_GETFONTSMOOTHING, &mut on)?;
		font_setting(SPI_GETFONTSMOOTHINGTYPE, &mut kind)?;
		if on == 0 || kind != FE_FONTSMOOTHINGCLEARTYPE {
			return None;
		}
		font_setting(SPI_GETFONTSMOOTHINGORIENTATION, &mut orientation)?;
	}
	Some(match orientation {
		FE_FONTSMOOTHINGORIENTATIONRGB => Stripes::Rgb,
		FE_FONTSMOOTHINGORIENTATIONBGR => Stripes::Bgr,
		_ => return None,
	})
});

/// # Safety
/// `action` must query a single 32-bit font smoothing setting.
unsafe fn font_setting(action: SYSTEM_PARAMETERS_INFO_ACTION, value: &mut u32) -> Option<()> {
	// SAFETY: the caller selects a 32-bit query and the output is live.
	unsafe {
		SystemParametersInfoW(
			action,
			0,
			Some(ptr::from_mut(value).cast()),
			SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
		)
	}
	.ok()
}

/// The coverage mask for text color `rgb`: antialiased coverage pre-blended
/// for its luminance like Chrome's A8 text on Windows. `smoothing` is
/// ignored, since Chrome honors `-webkit-font-smoothing` on macOS only.
pub fn glyph_mask(_smoothing: FontSmoothing, rgb: Rgb8) -> GlyphMask {
	GlyphMask::PreBlended(gamma_table(rgb, 1, 1))
}

/// The `ClearType` mask for `ink`'s LCD coverage bucket, each stripe
/// pre-blended for its own channel like Chrome's LCD text on Windows, while
/// the system smooths text with `ClearType` ([`CLEARTYPE`]).
pub fn subpixel_mask(ink: LcdInk) -> Option<GlyphMask> {
	CLEARTYPE.map(|stripes| GlyphMask::Lcd { tables: ink.tables(), stripes })
}

/// Applies the three gamma tables to RGBA stripe coverage.
fn pre_blend_stripes(tables: [u8; 3], texels: &mut [u8]) {
	let tables = tables.map(|table| &PRE_BLEND[usize::from(table & 7)]);
	for texel in texels.as_chunks_mut::<4>().0 {
		for (c, table) in texel.iter_mut().zip(tables) {
			*c = table[usize::from(*c)];
		}
	}
}

/// One glyph's raster from DirectWrite.
enum Drawn {
	/// Its coverage: A8, or RGBA stripe coverage for `ClearType`.
	Coverage(GlyphBitmap),
	/// Larger than [`MAX_EDGE`].
	TooLarge,
	/// No bounds or a failed analysis: no ink, or too large to antialias.
	Nothing,
}

/// Rasterizes `glyph` of `sized` (an instance `font` of `face`) at x-subpixel
/// `bin` as coverage mapped through Chrome's mask gamma on Windows: RGBA
/// stripe coverage for [`GlyphMask::Lcd`] (outlines DirectWrite does not
/// draw cover their stripes alike), grayscale for [`GlyphMask::PreBlended`]
/// (the masks [`glyph_mask`] never selects keep plain coverage). Color
/// glyphs of color faces paint in RGBA ([`color::rasterize`]). `None` when
/// the glyph is too large.
pub fn rasterize(
	face: &mut Face,
	font: &FontInstance,
	sized: &mut SizedFont,
	glyph: u16,
	bin: u8,
	mask: GlyphMask,
) -> Option<GlyphBitmap> {
	if face.color
		&& let Some(bitmap) = color::rasterize(face, font, sized.px, glyph, bin)
	{
		return Some(bitmap);
	}
	let stripes = match mask {
		GlyphMask::Lcd { stripes, .. } => Some(stripes),
		_ => None,
	};
	let rasterizer = sized
		.platform
		.0
		.get_or_insert_with(|| Rasterizer::new(face, font, sized.px));
	let filled = |hinter| {
		let data = FontRef::from_index(&face.data, face.index).ok()?;
		let mut bitmap =
			outline::rasterize(&data.outline_glyphs(), font, sized.px, glyph, bin, hinter)?;
		if stripes.is_some() {
			bitmap.data = bitmap.data.iter().flat_map(|&c| [c, c, c, 0]).collect();
		}
		Some(bitmap)
	};
	let mut bitmap = match rasterizer {
		Rasterizer::Native(setup) => match draw(setup, glyph, bin, font.skew, stripes) {
			Drawn::Coverage(bitmap) => bitmap,
			Drawn::TooLarge => return None,
			Drawn::Nothing => filled(None)?,
		},
		Rasterizer::Outline(hinter) => filled(hinter.as_ref())?,
	};
	match mask {
		GlyphMask::Lcd { tables, .. } => pre_blend_stripes(tables, &mut bitmap.data),
		_ => pre_blend(&PRE_BLEND, mask, &mut bitmap.data),
	}
	Some(bitmap)
}

/// `glyph` drawn by DirectWrite as `setup` says, `bin` quarter pixels right
/// of the pen and sheared for synthetic italic (`skew`): `ClearType` stripe
/// coverage in RGBA for an LCD with `stripes`, else grayscale.
fn draw(setup: &Setup, glyph: u16, bin: u8, skew: f32, stripes: Option<Stripes>) -> Drawn {
	let Some(dwrite) = dwrite() else {
		return Drawn::Nothing;
	};
	let advance = 0.0f32;
	let offset = DWRITE_GLYPH_OFFSET::default();
	let run = DWRITE_GLYPH_RUN {
		fontFace:      ManuallyDrop::new(Some(setup.face.0.clone())),
		fontEmSize:    setup.size,
		glyphCount:    1,
		glyphIndices:  &raw const glyph,
		glyphAdvances: &raw const advance,
		glyphOffsets:  &raw const offset,
		isSideways:    false.into(),
		bidiLevel:     0,
	};
	// Device space runs y down: synthetic italic shears x by minus y, and the
	// bin shifts right in quarter pixels.
	let matrix = DWRITE_MATRIX {
		m11: 1.0,
		m12: 0.0,
		m21: -skew,
		m22: 1.0,
		dx:  f32::from(bin) * 0.25,
		dy:  0.0,
	};
	let (antialias, texture, bytes) = if stripes.is_some() {
		(DWRITE_TEXT_ANTIALIAS_MODE_CLEARTYPE, DWRITE_TEXTURE_CLEARTYPE_3x1, 3)
	} else {
		(DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE, DWRITE_TEXTURE_ALIASED_1x1, 1)
	};
	// SAFETY: the run's glyph, advance and offset and the matrix are live
	// locals for the call.
	let analysis = unsafe {
		dwrite.factory.CreateGlyphRunAnalysis(
			&raw const run,
			Some(&raw const matrix),
			setup.rendering,
			setup.measuring,
			DWRITE_GRID_FIT_MODE_ENABLED,
			antialias,
			0.0,
			0.0,
		)
	};
	drop(ManuallyDrop::into_inner(run.fontFace));
	let Ok(analysis) = analysis else {
		return Drawn::Nothing;
	};
	// SAFETY: plain getter on a live analysis.
	let Ok(bounds) = (unsafe { analysis.GetAlphaTextureBounds(texture) }) else {
		return Drawn::Nothing;
	};
	// DirectWrite reports `0x80000000` bounds, or none, for glyphs it does not
	// antialias.
	if bounds.left >= bounds.right || bounds.top >= bounds.bottom {
		return Drawn::Nothing;
	}
	let width = i64::from(bounds.right) - i64::from(bounds.left);
	let height = i64::from(bounds.bottom) - i64::from(bounds.top);
	if width as f64 > MAX_EDGE || height as f64 > MAX_EDGE {
		return Drawn::TooLarge;
	}
	let pixels = (width * height) as usize;
	let mut data = vec![0; pixels * if stripes.is_some() { 4 } else { 1 }];
	// SAFETY: the buffer holds the bounds' pixels, `bytes` each.
	if unsafe {
		analysis.CreateAlphaTexture(texture, &raw const bounds, &mut data[..pixels * bytes])
	}
	.is_err()
	{
		return Drawn::Nothing;
	}
	// Widen from the end so neither channel order needs a second buffer.
	if let Some(stripes) = stripes {
		for at in (0..pixels).rev() {
			let [l, m, r] = *data[at * 3..].first_chunk::<3>().unwrap();
			let rgb = match stripes {
				Stripes::Rgb => [l, m, r, 0],
				Stripes::Bgr => [r, m, l, 0],
			};
			data.as_chunks_mut::<4>().0[at] = rgb;
		}
	}
	Drawn::Coverage(GlyphBitmap {
		width: width as u32,
		height: height as u32,
		left: bounds.left,
		top: -bounds.top,
		data,
		color: false,
	})
}
