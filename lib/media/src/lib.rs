//! App-facing SVG loading with font and image support and a lazily prepared
//! GPU drawing. One-off pixels (exports, copies) come from that drawing
//! through `stencil_ui::picture`.

mod backdrop;
mod fonts;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock, OnceLock};

pub use backdrop::Backdrop;
pub use fonts::SvgFonts;
use fonts::system_typesetter;
use stencil_image::Limits as ImageLimits;
use stencil_math::Size;
/// Why a source did not load as an SVG document.
pub use stencil_svg::Error;
/// Controls SVG parsing and resource loading.
pub use stencil_svg::Options;
/// Controls the formatting and colors of serialized SVG.
pub use stencil_svg::WriteOptions;
/// Reads an SVG's intrinsic size without building a document.
pub use stencil_svg::probe;
/// The original XML bytes of an SVG or compressed SVGZ.
pub use stencil_svg::source_bytes;
use stencil_svg::{Codec, Pixels, Tree};
#[cfg(feature = "gfx")]
/// Retained GPU drawing and its appearance and reveal controls.
pub use stencil_svg_gfx::{Look, Svg as Drawing, SvgReveal, Tint, TintPaints};

/// Adapts the app's image decoders to the SVG tree's resource interface.
#[derive(Debug)]
struct ImageCodec;

impl Codec for ImageCodec {
	fn probe(&self, bytes: &[u8]) -> Option<[u32; 2]> {
		ImageLimits::EMBEDDED.probe(bytes)
	}

	fn decode(&self, bytes: &[u8]) -> Option<Pixels> {
		ImageLimits::EMBEDDED
			.decode_premul(bytes)
			.map(|image| Pixels { width: image.width, height: image.height, data: image.pixels })
	}
}

/// Shares the bounded codec for loading raster images embedded in SVGs.
pub fn codec() -> Arc<dyn Codec> {
	static CODEC: LazyLock<Arc<dyn Codec>> = LazyLock::new(|| Arc::new(ImageCodec));
	Arc::clone(&CODEC)
}

/// An SVG document that shares its resolved tree and lazily prepared GPU
/// drawing across clones.
#[derive(Clone, Debug)]
pub struct Svg(Arc<Document>);

#[derive(Debug)]
struct Document {
	tree:     Arc<Tree>,
	#[cfg(feature = "gfx")]
	drawing:  OnceLock<Arc<Drawing>>,
	/// What it reads on, once measured ([`Backdrop::of_svg`]).
	backdrop: OnceLock<Backdrop>,
}

impl Svg {
	/// Loads an SVG with embedded images and uses the given host fonts (or
	/// system fonts) for text.
	///
	/// # Errors
	///
	/// Returns a parse error if the bytes do not describe a supported SVG.
	pub fn parse(bytes: &[u8], fonts: Option<&SvgFonts>) -> Result<Self, Error> {
		Self::parse_document(bytes, Options::default(), fonts)
	}

	/// Loads an SVG with the caller's options, supplying the app codec and any
	/// fonts needed by the markup when absent.
	///
	/// # Errors
	///
	/// Returns a parse error if the bytes do not describe a supported SVG.
	pub fn parse_with(bytes: &[u8], options: Options<'_>) -> Result<Self, Error> {
		Self::parse_document(bytes, options, None)
	}

	fn parse_document(
		bytes: &[u8],
		mut options: Options<'_>,
		fonts: Option<&SvgFonts>,
	) -> Result<Self, Error> {
		options.codec.get_or_insert_with(codec);
		if options.typesetter.is_none() {
			// A nested image can contain text even when the outer markup has
			// none. Host typesetters load their font system on first use.
			options.typesetter = fonts
				.map(SvgFonts::typesetter)
				.or_else(|| SvgFonts::needs_fonts(bytes).then(system_typesetter));
		}
		let tree = Tree::from_data(bytes, &options)?;
		Ok(Self::from_tree(Arc::new(tree)))
	}

	/// Wraps an existing resolved tree for drawing without parsing it again.
	pub fn from_tree(tree: Arc<Tree>) -> Self {
		Self(Arc::new(Document {
			tree,
			#[cfg(feature = "gfx")]
			drawing: OnceLock::new(),
			backdrop: OnceLock::new(),
		}))
	}

	/// Whether `self` and `other` are the same loaded document (clones of
	/// one load), for callers that skip work when a picture did not change.
	pub fn ptr_eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}

	/// The pixel grid of the document at `scale` pixels per CSS px, each side
	/// rounded up to at least one pixel; `None` when `scale` is not positive
	/// and finite or a side overflows. What a picture at that scale renders
	/// (`stencil_ui::picture::Picture::at_scale`).
	pub fn pixel_size(&self, scale: f32) -> Option<[u32; 2]> {
		if !(scale.is_finite() && scale > 0.0) {
			return None;
		}
		let Size { w, h } = self.size();
		let side = |css: f32| {
			let px = (f64::from(css) * f64::from(scale)).ceil();
			(px.is_finite() && px <= f64::from(u32::MAX)).then(|| (px as u32).max(1))
		};
		Some([side(w)?, side(h)?])
	}

	/// Returns the resolved tree so callers can inspect the document or share it
	/// with another renderer.
	pub fn tree(&self) -> &Arc<Tree> {
		&self.0.tree
	}

	/// Returns the intrinsic viewport size in CSS pixels for laying out the
	/// document.
	pub fn size(&self) -> Size {
		self.0.tree.size()
	}

	#[cfg(feature = "gfx")]
	/// Returns the retained GPU drawing, preparing it on the first request.
	pub fn drawing(&self) -> &Arc<Drawing> {
		self
			.0
			.drawing
			.get_or_init(|| Arc::new(Drawing::new(Arc::clone(&self.0.tree))))
	}

	/// Writes the resolved document as standalone SVG with the requested
	/// formatting.
	pub fn to_svg_string(&self, options: &WriteOptions) -> String {
		self.0.tree.to_svg_string(options)
	}
}
