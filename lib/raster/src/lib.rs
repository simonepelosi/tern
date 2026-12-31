//! Headless document rendering. [`svg::render`], [`pdf::render`] and
//! [`pdf::render_area`] paint directly into caller-sized premultiplied RGBA
//! surfaces, without a display, GPU adapter or browser. [`parse_svg`] also
//! supplies fonts for bare hosts.

use std::sync::LazyLock;

use stencil_math::Affine2;
use stencil_media::{Svg, SvgFonts};
use stencil_svg::BlendMode;
use stencil_text::FontSystem;
use tiny_skia::{BlendMode as Blend, Transform};

mod filter;
pub mod pdf;
pub mod svg;

/// Errors that prevent a page or drawing from being rasterized.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
	/// A drawing exceeds the renderer's working surface or nesting limits.
	#[error("document exceeds the rasterizer's resource limits")]
	Limit,
	/// The page's content could not be decoded.
	#[error(transparent)]
	Pdf(#[from] stencil_pdf::PdfError),
}

/// Loads SVG or SVGZ with bounded embedded image decoding, installed fonts
/// and a bundled last resort. External image references are never fetched.
///
/// # Errors
/// Returns the parser error for malformed or oversized input.
pub fn parse_svg(bytes: &[u8]) -> Result<Svg, stencil_svg::Error> {
	static FONTS: LazyLock<SvgFonts> =
		LazyLock::new(|| SvgFonts::from_system(fonts()).with_fallback("Geist"));
	Svg::parse(bytes, Some(&FONTS))
}

fn fonts() -> FontSystem {
	let mut fonts = FontSystem::new();
	fonts
		.add_face_data("Geist", stencil_fonts_geist::GEIST.as_slice(), (100., 900.), false)
		.expect("bundled Geist font");
	fonts
}

fn transform(m: Affine2) -> Transform {
	let [sx, ky, kx, sy, tx, ty] = m.to_cols_array();
	Transform::from_row(sx, ky, kx, sy, tx, ty)
}

const fn blend(mode: BlendMode) -> Blend {
	match mode {
		BlendMode::Normal => Blend::SourceOver,
		BlendMode::PlusLighter => Blend::Plus,
		BlendMode::Multiply => Blend::Multiply,
		BlendMode::Screen => Blend::Screen,
		BlendMode::Overlay => Blend::Overlay,
		BlendMode::Darken => Blend::Darken,
		BlendMode::Lighten => Blend::Lighten,
		BlendMode::ColorDodge => Blend::ColorDodge,
		BlendMode::ColorBurn => Blend::ColorBurn,
		BlendMode::HardLight => Blend::HardLight,
		BlendMode::SoftLight => Blend::SoftLight,
		BlendMode::Difference => Blend::Difference,
		BlendMode::Exclusion => Blend::Exclusion,
		BlendMode::Hue => Blend::Hue,
		BlendMode::Saturation => Blend::Saturation,
		BlendMode::Color => Blend::Color,
		BlendMode::Luminosity => Blend::Luminosity,
	}
}
