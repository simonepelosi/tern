//! Platform font backend, one per target as the build script selects it:
//! CoreText on macOS and iOS (`cfg(coretext)`), DirectWrite on Windows
//! (`cfg(dwrite)`), and everywhere else, or with the `portable` feature, the
//! installed fonts of the platform's font directories with skrifa outlines
//! rasterized by tiny-skia (`cfg(portable)`).
//!
//! Every backend exposes the same crate-private API: per-face and
//! per-sized-font handles, system family lookup, cascade fallback, 16.16
//! advances for harfrust and glyph rasterization. The DirectWrite and portable
//! backends read advances ([`advances`]) and color glyphs ([`color`]) from the
//! font bytes alike.

#[cfg(not(coretext))]
mod advances;
pub mod color;
#[cfg(coretext)]
mod coretext;
#[cfg(dwrite)]
mod dwrite;
mod outline;
#[cfg(portable)]
mod portable;
#[cfg(not(dwrite))]
mod shared;
pub mod svg_ink;

#[cfg(not(coretext))]
pub use advances::Advances;
#[cfg(coretext)]
pub use coretext::{
	Advances, FaceHandle, SizedHandle, drawable_fallback, fallback, glyph_mask, installed_families,
	installed_generation, native_outline_glyph, prefetch_families, rasterize, register_font_folder,
	system,
};
#[cfg(all(coretext, feature = "gfx"))]
pub use coretext::{prepare_raster, rasterize_prepared};
#[cfg(dwrite)]
pub use dwrite::{
	FaceHandle, Installed, SizedHandle, fallback, glyph_mask, installed_families,
	installed_generation, latin, rasterize, subpixel_mask, system,
};
#[cfg(portable)]
pub use portable::{
	FaceHandle, Installed, SizedHandle, fallback, glyph_mask, installed_families,
	installed_generation, latin, rasterize, register_font_folder, system,
};

/// Largest bitmap edge rasterized, in device px.
const MAX_EDGE: f64 = 2048.0;
/// Transparent margin around the glyph bounds before cropping, in device px.
const PAD: f64 = 2.0;
/// Horizontal shear of synthetic italic (x += `SKEW` · y, y up), like Skia.
pub const SKEW: f32 = 0.25;
