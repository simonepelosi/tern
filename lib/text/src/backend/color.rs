//! Color glyphs from the font's paint tables as premultiplied
//! RGBA for the color atlas: COLRv0/v1 paint graphs drawn with tiny-skia
//! (palette 0, the foreground color black like CoreText's emoji), embedded
//! PNG or BGRA bitmaps (CBDT, sbix) scaled to the size. OpenType SVG
//! documents never reach the CPU: `svg_slot` lays one out for the GPU to
//! draw into the atlas, [`svg_document`] for SVG text (`currentColor` black
//! too).
//!
//! A glyph in several color tables takes COLR (v1 before v0), then a bitmap,
//! then SVG. Chrome draws COLR and bitmap strikes on every platform but never
//! SVG glyphs (crbug.com/40336440), so SVG only replaces the monochrome
//! outline Chrome would draw and every glyph Chrome colors matches it;
//! bitmaps before SVG is also FreeType's order.

use std::sync::{Arc, LazyLock};

use skrifa::{
	FontRef, GlyphId, MetadataProvider, Tag,
	bitmap::{BitmapData, BitmapGlyph, Origin},
	color::{Brush, Color, ColorGlyph, ColorPainter, ColorStop, CompositeMode, Extend},
	instance::{LocationRef, Size},
	outline::{DrawSettings, OutlineGlyphCollection},
	raw::{TableProvider, types::BoundingBox},
};
use smallvec::SmallVec;
use stencil_color::{PremulRgba8, Rgb8};
use stencil_image::Limits;
use stencil_math::{Affine2, Vec2};
use stencil_path::PathBuilder as VectorPathBuilder;
use stencil_svg::{
	BaseGradient, Codec, Color as SvgColor, Fill, Group, LinearGradient as SvgLinearGradient, Node,
	Options, Paint as SvgPaint, Pixels, RadialGradient as SvgRadialGradient,
	SpreadMethod as SvgSpreadMethod, Stop, Tree, decompress_svgz, text::ColorGlyphLayer,
};
use stencil_xml as xml;
use tiny_skia::{
	BlendMode, FillRule, FilterQuality, GradientStop, IntSize, LinearGradient, Mask, Paint, Path,
	PathBuilder, Pixmap, PixmapPaint, Point, RadialGradient, Rect, Shader, SpreadMode,
	SweepGradient, Transform,
};

use super::{MAX_EDGE, PAD, outline::PathPen, svg_ink::SvgInk};
use crate::{
	fonts::{Face, FontInstance},
	outline::Pen,
	raster::{GlyphBitmap, VectorColorBounds},
};

/// CPAL index standing for the text's foreground color.
const FOREGROUND: u16 = 0xffff;

/// Parsed SVG documents a face keeps: emoji fonts hold one document per
/// glyph, laid out again at every size and subpixel bin.
const SVG_DOCS: usize = 8;

/// Gives glyph SVGs access to embedded raster data without resolving external
/// URLs.
#[derive(Debug)]
struct SvgImageCodec;

impl Codec for SvgImageCodec {
	fn probe(&self, bytes: &[u8]) -> Option<[u32; 2]> {
		Limits::EMBEDDED.probe(bytes)
	}

	fn decode(&self, bytes: &[u8]) -> Option<Pixels> {
		let image = Limits::EMBEDDED.decode_premul(bytes)?;
		Some(Pixels { width: image.width, height: image.height, data: image.pixels })
	}
}

static SVG_IMAGE_CODEC: LazyLock<Arc<dyn Codec>> = LazyLock::new(|| Arc::new(SvgImageCodec));

/// The parsed OpenType SVG documents of a face by offset in its `SVG `
/// table (several glyphs may share one), at most [`SVG_DOCS`], the most
/// recently used last. A document that fails to parse is kept as `None`.
#[derive(Default)]
pub struct SvgDocs(Vec<(u32, Option<SvgDoc>)>);

impl SvgDocs {
	/// The document at `offset`, parsed by `parse` on a miss.
	fn get(&mut self, offset: u32, parse: impl FnOnce() -> Option<SvgDoc>) -> Option<&SvgDoc> {
		if let Some(i) = self.0.iter().position(|&(key, _)| key == offset) {
			let entry = self.0.remove(i);
			self.0.push(entry);
		} else {
			if self.0.len() == SVG_DOCS {
				self.0.remove(0);
			}
			self.0.push((offset, parse()));
		}
		self.0.last().and_then(|(_, doc)| doc.as_ref())
	}
}

/// A parsed OpenType SVG document.
pub struct SvgDoc {
	/// The glyph document in canvas coordinates.
	tree:  Tree,
	/// Canvas units (what stencil-svg maps the root `viewBox` onto) to font
	/// units per axis.
	scale: Vec2,
}

impl SvgDoc {
	/// Parses a document of the `SVG ` table, gzip-compressed or not, for a
	/// face of `upem` units per em. Like Skia's OpenType SVG decoder, the
	/// root viewport is the em square unless `width`/`height` give it in
	/// font units, and a `viewBox` maps onto that viewport; without a
	/// `viewBox` one user unit is one font unit. Images load from data URLs
	/// only, never from files. `currentColor` is black, as the glyph draws
	/// the same in every text color.
	fn parse(bytes: &[u8], upem: f32) -> Option<Self> {
		let inflated;
		let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
			inflated = decompress_svgz(bytes).ok()?;
			&inflated[..]
		} else {
			bytes
		};
		let text = std::str::from_utf8(bytes).ok()?;
		let xml_options = xml::ParsingOptions { allow_dtd: true, ..Default::default() };
		let xml = xml::Document::parse_with_options(text, xml_options).ok()?;
		let options = Options {
			codec: Some(Arc::clone(&SVG_IMAGE_CODEC)),
			current_color: Some(Rgb8::BLACK),
			..Options::default()
		};
		let tree = Tree::from_xml(&xml, &options).ok()?;
		let root = xml.root_element();
		// stencil-svg maps a viewBox onto `width`/`height`, or onto its own size
		// when they are missing or percentages.
		let scale = if has_view_box(root.attribute("viewBox")) {
			let size = tree.size();
			Vec2::new(
				viewport_scale(root.attribute("width"), size.w, upem),
				viewport_scale(root.attribute("height"), size.h, upem),
			)
		} else {
			Vec2::ONE
		};
		Some(Self { tree, scale })
	}
}

/// Whether `view_box` is one stencil-svg applies: four numbers, positive size.
fn has_view_box(view_box: Option<&str>) -> bool {
	let Some(view_box) = view_box else {
		return false;
	};
	let numbers: Vec<f32> = view_box
		.split(|c: char| c.is_whitespace() || c == ',')
		.filter(|part| !part.is_empty())
		.map_while(|part| part.parse().ok())
		.collect();
	matches!(numbers[..], [_, _, w, h] if w > 0.0 && h > 0.0)
}

/// The factor from `size`, the canvas extent stencil-svg gave one axis of a
/// `viewBox` document, to the viewport in font units: a `width`/`height`
/// `length` in user units is the canvas extent itself; a missing one is
/// the em square, a percentage that share of it.
fn viewport_scale(length: Option<&str>, size: f32, upem: f32) -> f32 {
	let share = match length.map(str::trim) {
		None => 1.0,
		Some(length) => match length.strip_suffix('%') {
			Some(percent) => percent.trim().parse::<f32>().map_or(1.0, |p| p / 100.0),
			None => return 1.0,
		},
	};
	upem * share / size
}

/// Retains the outline geometry and palettes of COLR paint graphs that can be
/// represented by SVG fills. Sweep gradients, clipping intersections and
/// destination-dependent composites still use the full color painter.
pub fn vector_layers(
	face: &Face,
	instance: &FontInstance,
	size: f32,
	glyph: u16,
) -> Option<Vec<ColorGlyphLayer>> {
	let font = FontRef::from_index(&face.data, face.index).ok()?;
	let glyph = font.color_glyphs().get(GlyphId::from(glyph))?;
	let location = LocationRef::new(&instance.coords);
	let scale = size / face.upem;
	let skew = instance.skew;
	let basis = Affine2::from_cols_array(&[scale, 0.0, skew * scale, -scale, 0.0, 0.0]);
	let outlines = font.outline_glyphs();
	let palettes = font.color_palettes();
	let palette = palettes.get(0);
	let mut painter = VectorPainter {
		outlines: &outlines,
		location,
		colors: palette.as_ref().map_or_default(|palette| palette.colors()),
		transforms: smallvec::smallvec![basis],
		clips: SmallVec::new(),
		layers: Vec::new(),
		supported: true,
	};
	glyph.paint(location, &mut painter).ok()?;
	painter.supported.then_some(painter.layers)
}

enum VectorClip {
	Glyph(GlyphId, Affine2),
	Box(stencil_math::Rect),
}

struct VectorPainter<'a> {
	outlines:   &'a OutlineGlyphCollection<'a>,
	location:   LocationRef<'a>,
	colors:     &'a [Color],
	transforms: SmallVec<[Affine2; 4]>,
	clips:      SmallVec<[VectorClip; 2]>,
	layers:     Vec<ColorGlyphLayer>,
	supported:  bool,
}

impl VectorPainter<'_> {
	fn transform(&self) -> Affine2 {
		*self
			.transforms
			.last()
			.expect("a vector glyph has a baseline transform")
	}

	fn color(&self, index: u16, alpha: f32) -> (SvgColor, f32) {
		let (rgb, palette_alpha) = self
			.colors
			.get(usize::from(index))
			.filter(|_| index != FOREGROUND)
			.map_or((Rgb8::BLACK, 255), |color| {
				(Rgb8::new(color.red, color.green, color.blue), color.alpha)
			});
		(SvgColor::Rgb(rgb), f32::from(palette_alpha) * (1.0 / 255.0) * alpha.clamp(0.0, 1.0))
	}

	fn add(&mut self, glyph: GlyphId, outline: Affine2, brush: Brush<'_>, transform: Affine2) {
		if !self.supported {
			return;
		}
		let Some(glyph) = self.outlines.get(glyph) else {
			return;
		};
		let mut path = VectorPathBuilder::default();
		if glyph
			.draw(DrawSettings::unhinted(Size::unscaled(), self.location), &mut Pen {
				sink:    &mut path,
				to_path: outline,
			})
			.is_err()
		{
			self.supported = false;
			return;
		}
		let Some(path) = path.finish() else { return };
		let bounds = path.tight_bounds();
		for clip in &self.clips {
			if let VectorClip::Box(rect) = clip
				&& (bounds.x < rect.x
					|| bounds.y < rect.y
					|| bounds.x + bounds.w > rect.x + rect.w
					|| bounds.y + bounds.h > rect.y + rect.h)
			{
				self.supported = false;
				return;
			}
		}
		let base = |stops: &[ColorStop], extend| BaseGradient {
			id: String::new(),
			transform,
			color_interpolation: stencil_svg::ColorInterpolation::SRGB,
			spread_method: match extend {
				Extend::Repeat => SvgSpreadMethod::Repeat,
				Extend::Reflect => SvgSpreadMethod::Reflect,
				_ => SvgSpreadMethod::Pad,
			},
			stops: stops
				.iter()
				.map(|stop| {
					let (color, opacity) = self.color(stop.palette_index, stop.alpha);
					Stop { offset: stop.offset, color, opacity }
				})
				.collect(),
		};
		let (paint, opacity) = match brush {
			Brush::Solid { palette_index, alpha } => {
				let (color, opacity) = self.color(palette_index, alpha);
				(SvgPaint::Color(color), opacity)
			},
			Brush::LinearGradient { p0, p1, color_stops, extend } => (
				SvgPaint::LinearGradient(Arc::new(SvgLinearGradient {
					base: base(color_stops, extend),
					x1:   p0.x,
					y1:   p0.y,
					x2:   p1.x,
					y2:   p1.y,
				})),
				1.0,
			),
			Brush::RadialGradient { c0, r0, c1, r1, color_stops, extend } if r1 > r0 => (
				SvgPaint::RadialGradient(Arc::new(SvgRadialGradient {
					base: base(color_stops, extend),
					fx:   c0.x,
					fy:   c0.y,
					fr:   r0.max(0.0),
					cx:   c1.x,
					cy:   c1.y,
					r:    r1,
				})),
				1.0,
			),
			_ => {
				self.supported = false;
				return;
			},
		};
		self
			.layers
			.push(ColorGlyphLayer { path, fill: Fill { paint, opacity, rule: Default::default() } });
	}
}

const fn vector_transform(transform: skrifa::color::Transform) -> Affine2 {
	Affine2::from_cols_array(&[
		transform.xx,
		transform.yx,
		transform.xy,
		transform.yy,
		transform.dx,
		transform.dy,
	])
}

impl ColorPainter for VectorPainter<'_> {
	fn push_transform(&mut self, transform: skrifa::color::Transform) {
		self
			.transforms
			.push(self.transform() * vector_transform(transform));
	}

	fn pop_transform(&mut self) {
		self.transforms.pop();
	}

	fn push_clip_glyph(&mut self, glyph: GlyphId) {
		self.clips.push(VectorClip::Glyph(glyph, self.transform()));
	}

	fn push_clip_box(&mut self, clip: BoundingBox<f32>) {
		let transform = self.transform();
		if transform.matrix2.x_axis.y != 0.0 || transform.matrix2.y_axis.x != 0.0 {
			self.supported = false;
		}
		let rect = stencil_math::Rect::new(
			clip.x_min,
			clip.y_min,
			clip.x_max - clip.x_min,
			clip.y_max - clip.y_min,
		);
		self.clips.push(VectorClip::Box(rect.transform(&transform)));
	}

	fn pop_clip(&mut self) {
		self.clips.pop();
	}

	fn fill(&mut self, brush: Brush<'_>) {
		let mut outlines = self.clips.iter().filter_map(|clip| match *clip {
			VectorClip::Glyph(glyph, transform) => Some((glyph, transform)),
			VectorClip::Box(_) => None,
		});
		if let Some((glyph, outline)) = outlines.next()
			&& outlines.next().is_none()
		{
			self.add(glyph, outline, brush, self.transform());
		} else {
			self.supported = false;
		}
	}

	fn fill_glyph(
		&mut self,
		glyph: GlyphId,
		brush_transform: Option<skrifa::color::Transform>,
		brush: Brush<'_>,
	) {
		if self
			.clips
			.iter()
			.any(|clip| matches!(clip, VectorClip::Glyph(..)))
		{
			self.supported = false;
			return;
		}
		let transform = self.transform();
		self.add(
			glyph,
			transform,
			brush,
			transform * brush_transform.map_or(Affine2::IDENTITY, vector_transform),
		);
	}

	fn push_layer(&mut self, composite_mode: CompositeMode) {
		self.supported &= matches!(composite_mode, CompositeMode::SrcOver);
	}

	fn pop_layer_with_mode(&mut self, composite_mode: CompositeMode) {
		self.supported &= matches!(composite_mode, CompositeMode::SrcOver);
	}
}

/// Rasterizes the color form of `glyph` (COLR paint graph, else embedded
/// bitmap) of `font` at `px` device px and x-subpixel `bin`; `None` when the
/// glyph has neither (an SVG glyph draws on the GPU, `svg_slot`; anything
/// else draws its outline, as an SVG glyph does where it is measured on the
/// CPU) or is too large.
pub fn rasterize(
	face: &Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
	bin: u8,
) -> Option<GlyphBitmap> {
	color_raster::<Draw>(face, font, px, glyph, bin, ColorSource::All)
}

/// CoreText draws bitmap and SVG glyphs itself but can return an empty or
/// monochrome base outline for a COLR glyph loaded from font data.
#[cfg(coretext)]
pub(super) fn rasterize_colr(
	face: &Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
	bin: u8,
) -> Option<GlyphBitmap> {
	color_raster::<Draw>(face, font, px, glyph, bin, ColorSource::Colr)
}

/// Selects an axis-aligned strike and retains the exact encoded payload.
pub fn vector_strike(
	face: &Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
) -> Option<([u32; 2], [f32; 2], [f32; 2], impl Fn() -> Option<Pixels> + Send + Sync + use<>)> {
	// The SVG image placement is a rectangle; the ordinary color rasterizer
	// applies synthetic italic to its image before handing it to that caller.
	if font.skew != 0.0 {
		return None;
	}
	let font = FontRef::from_index(&face.data, face.index).ok()?;
	let id = GlyphId::from(glyph);
	if font.color_glyphs().get(id).is_some() {
		return None;
	}
	let strike = font.bitmap_strikes().glyph_for_size(Size::new(px), id)?;
	let (size, ppem, bearing, encoded) = intrinsic_bitmap(&strike, face.upem)?;
	// Skrifa borrows the bitmap bytes directly from the font. Keep a range
	// into that shared allocation, not a copy or a second strike lookup.
	let range = face.data.subslice_range(encoded.bytes)?;
	let format = encoded.format;
	let data = face.data.clone();
	let decode = move || {
		let encoded = EncodedStrike { format, bytes: &data[range] };
		let image = encoded.decode(size)?;
		Some(Pixels {
			width:  image.width(),
			height: image.height(),
			data:   PremulRgba8::vec_from_bytes(image.take()),
		})
	};
	Some((size, ppem, bearing, decode))
}

/// Measures the raster destination without decoding a strike or painting a
/// glyph.
pub fn vector_bounds(
	face: &Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
) -> Option<VectorColorBounds> {
	color_raster::<Measure>(face, font, px, glyph, 0, ColorSource::All)
}

trait RasterMode {
	type Glyph;

	fn empty() -> Self::Glyph;

	fn strike(
		glyph: &BitmapGlyph,
		units: f32,
		px: f32,
		skew: f32,
		shift: f32,
	) -> Option<Self::Glyph>;

	fn canvas(
		canvas: GlyphCanvas,
		paint: impl FnOnce(GlyphCanvas) -> Option<GlyphBitmap>,
	) -> Option<Self::Glyph>;
}

struct Measure;

impl RasterMode for Measure {
	type Glyph = VectorColorBounds;

	fn empty() -> Self::Glyph {
		VectorColorBounds::default()
	}

	fn strike(
		glyph: &BitmapGlyph,
		units: f32,
		px: f32,
		skew: f32,
		shift: f32,
	) -> Option<Self::Glyph> {
		bitmap_bounds(glyph, units, px, skew, shift)
	}

	fn canvas(
		canvas: GlyphCanvas,
		_: impl FnOnce(GlyphCanvas) -> Option<GlyphBitmap>,
	) -> Option<Self::Glyph> {
		Some(canvas.bounds(0))
	}
}

struct Draw;

impl RasterMode for Draw {
	type Glyph = GlyphBitmap;

	fn empty() -> Self::Glyph {
		GlyphBitmap { color: true, ..GlyphBitmap::default() }
	}

	fn strike(
		glyph: &BitmapGlyph,
		units: f32,
		px: f32,
		skew: f32,
		shift: f32,
	) -> Option<Self::Glyph> {
		bitmap(glyph, units, px, skew, shift)
	}

	fn canvas(
		canvas: GlyphCanvas,
		paint: impl FnOnce(GlyphCanvas) -> Option<GlyphBitmap>,
	) -> Option<Self::Glyph> {
		paint(canvas)
	}
}

#[derive(PartialEq, Eq)]
enum ColorSource {
	All,
	#[cfg(coretext)]
	Colr,
}

fn color_raster<M: RasterMode>(
	face: &Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
	bin: u8,
	source: ColorSource,
) -> Option<M::Glyph> {
	let font_ref = FontRef::from_index(&face.data, face.index).ok()?;
	let id = GlyphId::from(glyph);
	let skew = font.skew;
	let shift = f32::from(bin) * 0.25;
	if let Some(color) = font_ref.color_glyphs().get(id) {
		let location = LocationRef::new(&font.coords);
		return colr::<M>(&font_ref, &color, location, px / face.upem, skew, shift);
	}
	if source != ColorSource::All {
		return None;
	}
	let strike = font_ref
		.bitmap_strikes()
		.glyph_for_size(Size::new(px), id)?;
	M::strike(&strike, px / face.upem, px, skew, shift)
}

/// An OpenType SVG color glyph laid out for a raster of its own
/// ([`svg_slot`]).
#[cfg(all(feature = "gfx", not(coretext)))]
pub struct SvgSlot {
	/// Raster left minus pen x, device px.
	pub left: i32,
	/// Baseline to raster top (positive up), device px.
	pub top:  i32,
	/// Raster width and height, device px; zero for an empty drawing.
	pub size: [u32; 2],
	/// The glyph alone, its canvas the raster: one user unit per device px.
	pub tree: Tree,
}

/// `glyph`'s OpenType SVG drawing laid out for the glyph atlas at `px`
/// device px and x-subpixel `bin`, where its color form is SVG (no COLR
/// glyph, no bitmap at `px`): the raster padded around its ink like a COLR
/// one, for the GPU to draw (`FontSystem`'s `GlyphSource::scene`). `None`
/// for any other glyph, and one too large (its outline draws instead).
#[cfg(all(feature = "gfx", not(coretext)))]
pub fn svg_slot(
	face: &mut Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
	bin: u8,
) -> Option<SvgSlot> {
	let skew = font.skew;
	let shift = f32::from(bin) * 0.25;
	let upem = face.upem;
	let source = svg_source(face, px, GlyphId::from(glyph))?;
	let to_device = font_to_px(px / upem, skew, shift);
	let Some(bounds) = source.bounds(to_device) else {
		let tree = Tree { size: stencil_math::Size::ZERO, root: Group::default() };
		return Some(SvgSlot { left: 0, top: 0, size: [0; 2], tree });
	};
	let frame = canvas(Rect::from_ltrb(bounds.x, bounds.y, bounds.right(), bounds.bottom())?)?;
	let [left, top] = frame.origin;
	let [width, height] = frame.size;
	let to_canvas = Affine2::from_translation(-Vec2::new(left, top)) * to_device;
	let tree = source.tree(to_canvas, stencil_math::Size::new(width as f32, height as f32));
	Some(SvgSlot { left: left as i32, top: -top as i32, size: frame.size, tree })
}

/// `glyph`'s OpenType SVG drawing as a document of its own for SVG text,
/// where its color form is SVG: user units are sized baseline coordinates
/// (`px` per em, y down, the origin the pen, synthetic italic applied) moved
/// so the canvas starts at the returned extent's origin. The extent is the
/// drawing's bounds padded by a pixel of a raster at
/// `px.clamp(64, 512)` px, so its edges antialias inside an image's clip;
/// empty, with an empty tree, for an empty drawing. `None` for any other
/// glyph.
pub fn svg_document(
	face: &mut Face,
	font: &FontInstance,
	px: f32,
	glyph: u16,
) -> Option<(Tree, stencil_math::Rect)> {
	let upem = face.upem;
	let source = svg_source(face, px, GlyphId::from(glyph))?;
	let to_px = font_to_px(px / upem, font.skew, 0.0);
	let Some(bounds) = source.bounds(to_px) else {
		let tree = Tree { size: stencil_math::Size::ZERO, root: Group::default() };
		return Some((tree, stencil_math::Rect::ZERO));
	};
	let pad = px / px.clamp(64.0, 512.0);
	let extent = stencil_math::Rect::new(
		bounds.x - pad,
		bounds.y - pad,
		bounds.w + 2.0 * pad,
		bounds.h + 2.0 * pad,
	);
	let to_canvas = Affine2::from_translation(-extent.origin()) * to_px;
	Some((source.tree(to_canvas, extent.size()), extent))
}

/// Where `glyph`'s OpenType SVG drawing puts ink at `px` px per em, where
/// its color form is SVG (as [`svg_slot`] draws it, at bin 0): row by row,
/// measured on its shapes' outlines ([`SvgInk`]). No rows for an empty
/// drawing; `None` for any other glyph.
pub fn svg_ink(face: &mut Face, font: &FontInstance, px: f32, glyph: u16) -> Option<SvgInk> {
	let upem = face.upem;
	let source = svg_source(face, px, GlyphId::from(glyph))?;
	let to_font = font_to_px(px / upem, font.skew, 0.0);
	let Some(bounds) = source.bounds(to_font) else {
		return Some(SvgInk::default());
	};
	let _ = Rect::from_xywh(bounds.x, bounds.y, bounds.w, bounds.h).and_then(canvas)?;
	let to_px = to_font * Affine2::from_scale(source.doc.scale);
	Some(match source.node {
		None => SvgInk::of_group(&source.doc.tree.root, to_px, bounds),
		Some(node) => SvgInk::of(node, to_px, bounds),
	})
}

/// Font units (y down) to px around the pen at `scale` px per unit, `shift`
/// px right; synthetic italic shears x by the glyph-space (y up) height.
fn font_to_px(scale: f32, skew: f32, shift: f32) -> Affine2 {
	Affine2::from_cols_array(&[scale, 0.0, -skew * scale, scale, shift, 0.0])
}

/// An OpenType SVG glyph's drawing in its parsed document.
struct SvgSource<'a> {
	doc:  &'a SvgDoc,
	/// The `glyph{id}` element; `None` for the whole document, which
	/// describes only this glyph.
	node: Option<&'a Node>,
}

/// The SVG drawing of glyph `id` of `face` at `px`, where SVG is its color
/// form: the face draws color, and the glyph has no COLR paint graph and no
/// bitmap at `px` ([`color_raster`]'s order). Its document is parsed into
/// the face's [`SvgDocs`] on a miss.
fn svg_source(face: &mut Face, px: f32, id: GlyphId) -> Option<SvgSource<'_>> {
	if !face.color {
		return None;
	}
	let font = FontRef::from_index(&face.data, face.index).ok()?;
	if font.color_glyphs().get(id).is_some()
		|| font
			.bitmap_strikes()
			.glyph_for_size(Size::new(px), id)
			.is_some()
	{
		return None;
	}
	let table = font.svg().ok()?;
	let list = table.svg_document_list().ok()?;
	let records = list.document_records();
	let record = &records[records
		.binary_search_by(|record| {
			if record.start_glyph_id().to_u32() > id.to_u32() {
				std::cmp::Ordering::Greater
			} else if record.end_glyph_id().to_u32() < id.to_u32() {
				std::cmp::Ordering::Less
			} else {
				std::cmp::Ordering::Equal
			}
		})
		.ok()?];
	let whole = record.start_glyph_id() == record.end_glyph_id();
	// Document offsets count from the document list.
	let offset = table
		.svg_document_list_offset()
		.to_u32()
		.checked_add(record.svg_doc_offset())?;
	let bytes = font
		.table_data(Tag::new(b"SVG "))?
		.as_bytes()
		.get(offset as usize..)?
		.get(..record.svg_doc_length() as usize)?;
	let upem = face.upem;
	let doc = face.svg.get(offset, || SvgDoc::parse(bytes, upem))?;
	match doc.tree.node_by_id(&format!("glyph{}", id.to_u32())) {
		Some(node) => Some(SvgSource { doc, node: Some(node) }),
		None if whole => Some(SvgSource { doc, node: None }),
		None => None,
	}
}

impl SvgSource<'_> {
	/// Its compositing bounds through `to_px` (font units to px), `None`
	/// when it draws nothing.
	fn bounds(&self, to_px: Affine2) -> Option<stencil_math::Rect> {
		let bounds = match self.node {
			Some(node) => node.abs_layer_bounding_box(),
			None => self.doc.tree.root.abs_layer_bounding_box,
		}?;
		let to_px = to_px * Affine2::from_scale(self.doc.scale);
		Some(bounds.transform(&to_px)).filter(|rect| !rect.is_empty())
	}

	/// A tree of `size` drawing it alone as its document places it, with its
	/// own effects and its ancestors' transforms but not their effects;
	/// `to_canvas` maps font units (y down) to the tree's canvas.
	fn tree(&self, to_canvas: Affine2, size: stencil_math::Size) -> Tree {
		let to_canvas = to_canvas * Affine2::from_scale(self.doc.scale);
		let root = match self.node {
			None => placed_group(&self.doc.tree.root, to_canvas),
			Some(Node::Group(group)) => placed_group(group, to_canvas),
			Some(node) => {
				let transform = to_canvas * node.abs_transform();
				let local = node.stroke_bounding_box();
				Group {
					transform,
					abs_transform: transform,
					bounding_box: node.bounding_box(),
					abs_bounding_box: node.bounding_box().transform(&transform),
					stroke_bounding_box: local,
					layer_bounding_box: local,
					abs_layer_bounding_box: Some(local.transform(&transform)),
					children: vec![node.clone()],
					..Group::default()
				}
			},
		};
		Tree { size, root }
	}
}

/// `group` as the root of a tree whose canvas `to_canvas` maps the
/// document onto: its own effects stay, its ancestors' transforms join its
/// own.
fn placed_group(group: &Group, to_canvas: Affine2) -> Group {
	let transform = to_canvas * group.abs_transform;
	Group {
		transform,
		abs_transform: transform,
		abs_bounding_box: group.bounding_box.transform(&transform),
		abs_layer_bounding_box: Some(group.layer_bounding_box.transform(&transform)),
		..group.clone()
	}
}

/// Measures or paints a COLR glyph at `scale` device px per font unit.
fn colr<M: RasterMode>(
	font: &FontRef,
	glyph: &ColorGlyph,
	location: LocationRef,
	scale: f32,
	skew: f32,
	shift: f32,
) -> Option<M::Glyph> {
	// Font units (y up) to device px (y down) around the pen; synthetic
	// italic shears x by the glyph-space y.
	let to_device = Transform::from_row(scale, 0.0, skew * scale, -scale, shift, 0.0);
	let mut outlines = None;
	let bounds = if let Some(clip) = glyph.bounding_box(location, Size::unscaled()) {
		box_rect(clip)?.transform(to_device)?
	} else {
		let outlines = outlines.insert(font.outline_glyphs());
		let mut bounds = Bounds { outlines, location, transforms: vec![to_device], rect: None };
		glyph.paint(location, &mut bounds).ok()?;
		let Some(rect) = bounds.rect else {
			return Some(M::empty());
		};
		rect
	};
	M::canvas(canvas(bounds)?, |frame| {
		let [left, top] = frame.origin;
		let [width, height] = frame.size;
		let outlines = outlines.unwrap_or_else(|| font.outline_glyphs());
		let palettes = font.color_palettes();
		let palette = palettes.get(0);
		let mut painter = Painter {
			outlines: &outlines,
			location,
			colors: palette.as_ref().map_or_default(|palette| palette.colors()),
			transforms: vec![to_device.post_translate(-left, -top)],
			clips: vec![None],
			layers: vec![Pixmap::new(width, height)?],
		};
		glyph.paint(location, &mut painter).ok()?;
		Some(frame.crop(painter.layers.swap_remove(0).take()))
	})
}

/// Draws an embedded bitmap glyph, scaled from its strike's ppem to `px`.
#[derive(Clone, Copy)]
enum StrikeFormat {
	Png,
	Bgra,
}

struct EncodedStrike<'a> {
	format: StrikeFormat,
	bytes:  &'a [u8],
}

impl<'a> EncodedStrike<'a> {
	const fn new(data: &BitmapData<'a>) -> Option<Self> {
		match data {
			BitmapData::Png(bytes) => Some(Self { format: StrikeFormat::Png, bytes }),
			BitmapData::Bgra(bytes) => Some(Self { format: StrikeFormat::Bgra, bytes }),
			BitmapData::Mask(_) => None,
		}
	}

	fn size(&self, glyph: &BitmapGlyph) -> Option<[u32; 2]> {
		match self.format {
			StrikeFormat::Png => {
				// Use IHDR, not necessarily the bitmap table's metrics.
				let [w, h] = self.bytes.get(16..24)?.as_chunks::<4>().0 else {
					return None;
				};
				Some([u32::from_be_bytes(*w), u32::from_be_bytes(*h)])
			},
			StrikeFormat::Bgra => Some([glyph.width, glyph.height]),
		}
	}

	fn decode(&self, [width, height]: [u32; 2]) -> Option<Pixmap> {
		match self.format {
			StrikeFormat::Png => Pixmap::decode_png(self.bytes).ok(),
			StrikeFormat::Bgra => {
				let size = IntSize::from_wh(width, height)?;
				let rgba = self
					.bytes
					.as_chunks::<4>()
					.0
					.iter()
					.flat_map(|&[b, g, r, a]| [r, g, b, a])
					.collect();
				Pixmap::from_vec(rgba, size)
			},
		}
	}
}

fn intrinsic_bitmap<'a>(
	glyph: &BitmapGlyph<'a>,
	upem: f32,
) -> Option<([u32; 2], [f32; 2], [f32; 2], EncodedStrike<'a>)> {
	let encoded = EncodedStrike::new(&glyph.data)?;
	let size = encoded.size(glyph)?;
	let ppem = [glyph.ppem_x, glyph.ppem_y];
	if size.contains(&0) || ppem.into_iter().any(|extent| extent <= 0.0) {
		return None;
	}
	let bearing = bitmap_bearing(glyph, size[1], ppem.map(|extent| extent / upem), [1.0; 2]);
	Some((size, ppem, bearing, encoded))
}

fn bitmap(glyph: &BitmapGlyph, units: f32, px: f32, skew: f32, shift: f32) -> Option<GlyphBitmap> {
	let encoded = EncodedStrike::new(&glyph.data)?;
	let mut image = encoded.decode([glyph.width, glyph.height])?;
	let (to_device, bounds, factor) =
		bitmap_frame(glyph, [image.width(), image.height()], units, px, skew, shift)?;
	let frame = canvas(bounds)?;
	let [x0, y0] = frame.origin;
	let [width, height] = frame.size;
	if factor >= 2 {
		image = downsample(&image, factor)?;
	}
	let mut pixmap = Pixmap::new(width, height)?;
	let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..PixmapPaint::default() };
	pixmap.draw_pixmap(0, 0, image.as_ref(), &paint, to_device.post_translate(-x0, -y0), None);
	Some(frame.crop(pixmap.take()))
}

fn bitmap_bounds(
	glyph: &BitmapGlyph,
	units: f32,
	px: f32,
	skew: f32,
	shift: f32,
) -> Option<VectorColorBounds> {
	let size = EncodedStrike::new(&glyph.data)?.size(glyph)?;
	let (_, bounds, _) = bitmap_frame(glyph, size, units, px, skew, shift)?;
	Some(canvas(bounds)?.bounds(PAD as u32))
}

/// Top-left bearing (y up), with each bearing expressed in the output units.
fn bitmap_bearing(
	glyph: &BitmapGlyph,
	height: u32,
	[ux, uy]: [f32; 2],
	[sx, sy]: [f32; 2],
) -> [f32; 2] {
	let left = glyph.bearing_x * ux + glyph.inner_bearing_x * sx;
	let mut top = glyph.bearing_y * uy + glyph.inner_bearing_y * sy;
	if glyph.placement_origin == Origin::BottomLeft {
		top += height as f32 * sy;
	}
	[left, top]
}

fn bitmap_frame(
	glyph: &BitmapGlyph,
	[mut width, mut height]: [u32; 2],
	units: f32,
	px: f32,
	skew: f32,
	shift: f32,
) -> Option<(Transform, Rect, u32)> {
	let (mut sx, mut sy) = (px / glyph.ppem_x, px / glyph.ppem_y);
	let [left, top] = bitmap_bearing(glyph, height, [units; 2], [sx, sy]);
	// Emoji strikes are 109–160 ppem: box-filter whole factors first so the
	// filtered scale below never skips source pixels.
	let factor = (1.0 / sx.max(sy)).floor();
	if factor >= 2.0 {
		width = width.div_ceil(factor as u32);
		height = height.div_ceil(factor as u32);
		sx *= factor;
		sy *= factor;
	}
	// Image pixels (y down from the image's top) to device px around the pen.
	let to_device = Transform::from_row(sx, 0.0, -skew * sy, sy, left + skew * top + shift, -top);
	let bounds = Rect::from_xywh(0.0, 0.0, width as f32, height as f32)?.transform(to_device)?;
	Some((to_device, bounds, factor as u32))
}

/// `image` shrunk by a whole `factor`, every output pixel the mean of its
/// `factor`² source pixels (premultiplied, so the mean is exact).
fn downsample(image: &Pixmap, factor: u32) -> Option<Pixmap> {
	let (w, h) = (image.width().div_ceil(factor), image.height().div_ceil(factor));
	let mut out = Pixmap::new(w, h)?;
	let (src, stride) = (image.data(), image.width() as usize * 4);
	let area = u64::from(factor) * u64::from(factor);
	for (i, pixel) in out.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
		let (ox, oy) = ((i as u32 % w) * factor, (i as u32 / w) * factor);
		let mut sum = [0u64; 4];
		for y in oy..oy.saturating_add(factor).min(image.height()) {
			let row = &src[y as usize * stride..][..stride];
			for x in ox..ox.saturating_add(factor).min(image.width()) {
				let p = &row[x as usize * 4..][..4];
				for (total, &channel) in sum.iter_mut().zip(p) {
					*total += u64::from(channel);
				}
			}
		}
		for (channel, total) in pixel.iter_mut().zip(sum) {
			*channel = ((total + area / 2) / area) as u8;
		}
	}
	Some(out)
}

#[derive(Clone, Copy)]
struct GlyphCanvas {
	origin: [f32; 2],
	size:   [u32; 2],
}

impl GlyphCanvas {
	fn bounds(self, inset: u32) -> VectorColorBounds {
		VectorColorBounds {
			origin: self.origin.map(|pos| pos as i32 + inset as i32),
			size:   self.size.map(|extent| extent - 2 * inset),
		}
	}

	fn crop(self, pixels: Vec<u8>) -> GlyphBitmap {
		let [left, top] = self.origin;
		crop(pixels, self.size[0] as usize, left as i32, -top as i32)
	}
}

/// Integer canvas around device `bounds` with [`PAD`]; `None` past
/// [`MAX_EDGE`].
fn canvas(bounds: Rect) -> Option<GlyphCanvas> {
	let left = (f64::from(bounds.left()) - PAD).floor();
	let right = (f64::from(bounds.right()) + PAD).ceil();
	let top = (f64::from(bounds.top()) - PAD).floor();
	let bottom = (f64::from(bounds.bottom()) + PAD).ceil();
	if right - left > MAX_EDGE || bottom - top > MAX_EDGE {
		return None;
	}
	Some(GlyphCanvas {
		origin: [left as f32, top as f32],
		size:   [(right - left) as u32, (bottom - top) as u32],
	})
}

/// Crops premultiplied RGBA `pixels` (`width` px per row, top-left at
/// `left`/`top` with `top` positive up) to the pixels with alpha.
fn crop(mut pixels: Vec<u8>, width: usize, left: i32, top: i32) -> GlyphBitmap {
	let (mut x0, mut y0, mut x1, mut y1) = (width, usize::MAX, 0, 0);
	for (y, row) in pixels.chunks_exact(width * 4).enumerate() {
		let pixels = row.as_chunks::<4>().0;
		if let Some(first) = pixels.iter().position(|p| p[3] != 0) {
			let last = pixels.iter().rposition(|p| p[3] != 0).unwrap_or(first);
			x0 = x0.min(first);
			x1 = x1.max(last + 1);
			y0 = y0.min(y);
			y1 = y + 1;
		}
	}
	if x0 >= x1 {
		return GlyphBitmap { color: true, ..GlyphBitmap::default() };
	}
	let stride = width * 4;
	let row_size = (x1 - x0) * 4;
	let start = y0 * stride + x0 * 4;
	if start != 0 || row_size != stride {
		for row in 0..y1 - y0 {
			let at = start + row * stride;
			pixels.copy_within(at..at + row_size, row * row_size);
		}
	}
	pixels.truncate(row_size * (y1 - y0));
	GlyphBitmap {
		width:  (x1 - x0) as u32,
		height: (y1 - y0) as u32,
		left:   left + x0 as i32,
		top:    top - y0 as i32,
		data:   pixels,
		color:  true,
	}
}

/// A COLR transform as a tiny-skia one.
fn affine(t: skrifa::color::Transform) -> Transform {
	Transform::from_row(t.xx, t.yx, t.xy, t.yy, t.dx, t.dy)
}

/// A clip box as a rectangle (font units).
fn box_rect(clip: BoundingBox<f32>) -> Option<Rect> {
	Rect::from_ltrb(clip.x_min, clip.y_min, clip.x_max, clip.y_max)
}

/// Outline of glyph `id` in font units at `location`.
fn glyph_path(
	outlines: &OutlineGlyphCollection,
	location: LocationRef,
	id: GlyphId,
) -> Option<Path> {
	let outline = outlines.get(id)?;
	let mut pen = PathPen(PathBuilder::new());
	outline
		.draw(DrawSettings::unhinted(Size::unscaled(), location), &mut pen)
		.ok()?;
	pen.0.finish()
}

/// Device bounds of a COLR glyph without a clip box: the union of every
/// clip and filled glyph under its transform.
struct Bounds<'a> {
	/// Outlines the paint graph clips and fills with.
	outlines:   &'a OutlineGlyphCollection<'a>,
	/// Variation position.
	location:   LocationRef<'a>,
	/// Transform stack (font units to device px), never empty.
	transforms: Vec<Transform>,
	/// Union so far.
	rect:       Option<Rect>,
}

impl Bounds<'_> {
	/// Adds `rect` (in the current transform's space).
	fn add(&mut self, rect: Rect) {
		let current = *self.transforms.last().expect("base transform");
		let Some(rect) = rect.transform(current) else {
			return;
		};
		self.rect = Some(match self.rect {
			Some(union) => Rect::from_ltrb(
				union.left().min(rect.left()),
				union.top().min(rect.top()),
				union.right().max(rect.right()),
				union.bottom().max(rect.bottom()),
			)
			.unwrap_or(union),
			None => rect,
		});
	}

	/// Adds glyph `id`'s outline bounds.
	fn add_glyph(&mut self, id: GlyphId) {
		if let Some(path) = glyph_path(self.outlines, self.location, id) {
			self.add(path.bounds());
		}
	}
}

impl ColorPainter for Bounds<'_> {
	fn push_transform(&mut self, transform: skrifa::color::Transform) {
		let current = *self.transforms.last().expect("base transform");
		self.transforms.push(current.pre_concat(affine(transform)));
	}

	fn pop_transform(&mut self) {
		if self.transforms.len() > 1 {
			self.transforms.pop();
		}
	}

	fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
		self.add_glyph(glyph_id);
	}

	fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
		if let Some(rect) = box_rect(clip_box) {
			self.add(rect);
		}
	}

	fn pop_clip(&mut self) {}

	fn fill(&mut self, _brush: Brush<'_>) {}

	fn fill_glyph(
		&mut self,
		glyph_id: GlyphId,
		_brush_transform: Option<skrifa::color::Transform>,
		_brush: Brush<'_>,
	) {
		self.add_glyph(glyph_id);
	}

	fn push_layer(&mut self, _composite_mode: CompositeMode) {}
}

/// Draws a COLR paint graph into a pixmap with a transform stack, clip masks
/// and compositing layers.
struct Painter<'a> {
	/// Outlines the paint graph clips and fills with.
	outlines:   &'a OutlineGlyphCollection<'a>,
	/// Variation position.
	location:   LocationRef<'a>,
	/// CPAL palette 0.
	colors:     &'a [Color],
	/// Transform stack (font units to canvas px), never empty.
	transforms: Vec<Transform>,
	/// Clip stack (`None`: unclipped), never empty.
	clips:      Vec<Option<Mask>>,
	/// Layer stack, never empty; the first is the result.
	layers:     Vec<Pixmap>,
}

impl Painter<'_> {
	/// Current transform.
	fn transform(&self) -> Transform {
		*self.transforms.last().expect("base transform")
	}

	/// Current clip.
	fn clip(&self) -> Option<&Mask> {
		self.clips.last().and_then(Option::as_ref)
	}

	/// Palette color `index` (or the foreground) with `alpha` applied.
	fn color(&self, index: u16, alpha: f32) -> tiny_skia::Color {
		let (r, g, b, a) = match self.colors.get(usize::from(index)) {
			Some(c) if index != FOREGROUND => (c.red, c.green, c.blue, c.alpha),
			_ => (0, 0, 0, 255),
		};
		let mut color = tiny_skia::Color::from_rgba8(r, g, b, a);
		color.apply_opacity(alpha.clamp(0.0, 1.0));
		color
	}

	/// Gradient stops of a color line.
	fn stops(&self, stops: &[ColorStop]) -> Vec<GradientStop> {
		stops
			.iter()
			.map(|stop| GradientStop::new(stop.offset, self.color(stop.palette_index, stop.alpha)))
			.collect()
	}

	/// Paint for `brush` with its geometry under `transform`; `None` for a
	/// degenerate gradient, which draws nothing.
	fn paint(&self, brush: &Brush, transform: Transform) -> Option<Paint<'static>> {
		let point = |p: skrifa::raw::types::Point<f32>| Point::from_xy(p.x, p.y);
		let spread = |extend: &Extend| match extend {
			Extend::Repeat => SpreadMode::Repeat,
			Extend::Reflect => SpreadMode::Reflect,
			_ => SpreadMode::Pad,
		};
		let shader = match brush {
			Brush::Solid { palette_index, alpha } => {
				Shader::SolidColor(self.color(*palette_index, *alpha))
			},
			Brush::LinearGradient { p0, p1, color_stops, extend } => LinearGradient::new(
				point(*p0),
				point(*p1),
				self.stops(color_stops),
				spread(extend),
				transform,
			)?,
			// Negative radii (from stop normalization) are clamped rather than
			// truncating the color line at zero.
			Brush::RadialGradient { c0, r0, c1, r1, color_stops, extend } => RadialGradient::new(
				point(*c0),
				r0.max(0.0),
				point(*c1),
				r1.max(0.0),
				self.stops(color_stops),
				spread(extend),
				transform,
			)?,
			Brush::SweepGradient { c0, start_angle, end_angle, color_stops, extend } => {
				SweepGradient::new(
					point(*c0),
					*start_angle,
					*end_angle,
					self.stops(color_stops),
					spread(extend),
					transform,
				)?
			},
		};
		Some(Paint { shader, anti_alias: true, ..Paint::default() })
	}

	/// Intersects the current clip with `path` (font units; `None` clips
	/// everything).
	fn push_clip(&mut self, path: Option<Path>) {
		let (width, height) = (self.layers[0].width(), self.layers[0].height());
		let transform = self.transform();
		let mask = match (self.clip().cloned(), path) {
			(Some(mut mask), Some(path)) => {
				mask.intersect_path(&path, FillRule::Winding, true, transform);
				Some(mask)
			},
			(None, Some(path)) => Mask::new(width, height).map(|mut mask| {
				mask.fill_path(&path, FillRule::Winding, true, transform);
				mask
			}),
			(_, None) => Mask::new(width, height),
		};
		self.clips.push(mask);
	}
}

impl ColorPainter for Painter<'_> {
	fn push_transform(&mut self, transform: skrifa::color::Transform) {
		let current = self.transform();
		self.transforms.push(current.pre_concat(affine(transform)));
	}

	fn pop_transform(&mut self) {
		if self.transforms.len() > 1 {
			self.transforms.pop();
		}
	}

	fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
		let path = glyph_path(self.outlines, self.location, glyph_id);
		self.push_clip(path);
	}

	fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
		let path = box_rect(clip_box).map(PathBuilder::from_rect);
		self.push_clip(path);
	}

	fn pop_clip(&mut self) {
		if self.clips.len() > 1 {
			self.clips.pop();
		}
	}

	fn fill(&mut self, brush: Brush<'_>) {
		let Some(paint) = self.paint(&brush, self.transform()) else {
			return;
		};
		let clip = self.clips.last().and_then(Option::as_ref);
		let layer = self.layers.last_mut().expect("base layer");
		let Some(rect) = Rect::from_xywh(0.0, 0.0, layer.width() as f32, layer.height() as f32)
		else {
			return;
		};
		layer.fill_rect(rect, &paint, Transform::identity(), clip);
	}

	fn fill_glyph(
		&mut self,
		glyph_id: GlyphId,
		brush_transform: Option<skrifa::color::Transform>,
		brush: Brush<'_>,
	) {
		let Some(path) = glyph_path(self.outlines, self.location, glyph_id) else {
			return;
		};
		// `fill_path` maps the shader by the path's transform too, so the
		// shader carries only the brush's own transform within the glyph.
		let brush_space = brush_transform.map_or_else(Transform::identity, affine);
		let Some(paint) = self.paint(&brush, brush_space) else {
			return;
		};
		let transform = self.transform();
		let clip = self.clips.last().and_then(Option::as_ref);
		let layer = self.layers.last_mut().expect("base layer");
		layer.fill_path(&path, &paint, FillRule::Winding, transform, clip);
	}

	fn push_layer(&mut self, _composite_mode: CompositeMode) {
		let (width, height) = (self.layers[0].width(), self.layers[0].height());
		if let Some(layer) = Pixmap::new(width, height) {
			self.layers.push(layer);
		}
	}

	fn pop_layer_with_mode(&mut self, composite_mode: CompositeMode) {
		if self.layers.len() < 2 {
			return;
		}
		let Some(top) = self.layers.pop() else {
			return;
		};
		let paint = PixmapPaint { blend_mode: blend(composite_mode), ..PixmapPaint::default() };
		let clip = self.clips.last().and_then(Option::as_ref);
		let layer = self.layers.last_mut().expect("base layer");
		layer.draw_pixmap(0, 0, top.as_ref(), &paint, Transform::identity(), clip);
	}
}

/// tiny-skia's blend mode for a COLR composite mode.
const fn blend(mode: CompositeMode) -> BlendMode {
	match mode {
		CompositeMode::Clear => BlendMode::Clear,
		CompositeMode::Src => BlendMode::Source,
		CompositeMode::Dest => BlendMode::Destination,
		CompositeMode::DestOver => BlendMode::DestinationOver,
		CompositeMode::SrcIn => BlendMode::SourceIn,
		CompositeMode::DestIn => BlendMode::DestinationIn,
		CompositeMode::SrcOut => BlendMode::SourceOut,
		CompositeMode::DestOut => BlendMode::DestinationOut,
		CompositeMode::SrcAtop => BlendMode::SourceAtop,
		CompositeMode::DestAtop => BlendMode::DestinationAtop,
		CompositeMode::Xor => BlendMode::Xor,
		CompositeMode::Plus => BlendMode::Plus,
		CompositeMode::Screen => BlendMode::Screen,
		CompositeMode::Overlay => BlendMode::Overlay,
		CompositeMode::Darken => BlendMode::Darken,
		CompositeMode::Lighten => BlendMode::Lighten,
		CompositeMode::ColorDodge => BlendMode::ColorDodge,
		CompositeMode::ColorBurn => BlendMode::ColorBurn,
		CompositeMode::HardLight => BlendMode::HardLight,
		CompositeMode::SoftLight => BlendMode::SoftLight,
		CompositeMode::Difference => BlendMode::Difference,
		CompositeMode::Exclusion => BlendMode::Exclusion,
		CompositeMode::Multiply => BlendMode::Multiply,
		CompositeMode::HslHue => BlendMode::Hue,
		CompositeMode::HslSaturation => BlendMode::Saturation,
		CompositeMode::HslColor => BlendMode::Color,
		CompositeMode::HslLuminosity => BlendMode::Luminosity,
		_ => BlendMode::SourceOver,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn subpixel_strike_keeps_the_whole_filter_footprint() {
		let strike = BitmapGlyph {
			data:             BitmapData::Bgra(&[0, 0, 255, 255]),
			bearing_x:        0.0,
			bearing_y:        0.0,
			inner_bearing_x:  1.0,
			inner_bearing_y:  0.0,
			ppem_x:           128.0,
			ppem_y:           128.0,
			width:            1,
			height:           1,
			advance:          None,
			placement_origin: Origin::TopLeft,
		};
		// One opaque pixel in a 65,536² box rounds to transparent.
		let px = 128.0 / 65_536.0;
		let tiny = bitmap(&strike, px / 128.0, px, 0.0, 0.0).unwrap();
		assert_eq!([tiny.width, tiny.height], [0, 0]);

		// At half scale the box spans x = 0.5..1.5. Shift it onto one
		// device pixel to read its quarter coverage without interpolation.
		let bounds = bitmap_bounds(&strike, 0.5, 64.0, 0.0, 0.0).unwrap();
		assert_eq!(bounds.size, [2, 1]);
		let aligned = bitmap(&strike, 0.5, 64.0, 0.0, 0.5).unwrap();
		assert_eq!(aligned.data, [64, 0, 0, 64]);
	}

	#[test]
	fn png_strike_extent_does_not_depend_on_decoding_or_alpha_crop() {
		let mut image = Pixmap::new(4, 4).unwrap();
		image.data_mut()[20..24].copy_from_slice(&[255, 0, 0, 255]);
		let png = image.encode_png().unwrap();
		let strike = BitmapGlyph {
			data:             BitmapData::Png(&png[..24]),
			bearing_x:        2.0,
			bearing_y:        -8.0,
			inner_bearing_x:  1.0,
			inner_bearing_y:  2.0,
			ppem_x:           16.0,
			ppem_y:           16.0,
			width:            0,
			height:           0,
			advance:          None,
			placement_origin: Origin::BottomLeft,
		};
		let VectorColorBounds { origin, size } = bitmap_bounds(&strike, 1.0, 16.0, 0.0, 0.0)
			.expect("PNG dimensions and bearings are available without the image data");
		assert_eq!(origin, [3, 2]);
		assert_eq!(size, [4, 4]);

		let (size, ppem, bearing, source) = intrinsic_bitmap(&strike, 128.0).unwrap();
		assert_eq!(size, [4, 4]);
		assert_eq!(ppem, [16.0; 2]);
		assert_eq!(bearing, [1.25, 5.0]);
		assert!(source.decode(size).is_none(), "metrics do not require a complete PNG");

		let strike = BitmapGlyph { data: BitmapData::Png(&png), ..strike };
		let (size, _, _, source) = intrinsic_bitmap(&strike, 128.0).unwrap();
		assert_eq!(source.decode(size).unwrap().data(), image.data());
		let bitmap = bitmap(&strike, 1.0, 16.0, 0.0, 0.0).unwrap();
		assert_eq!([bitmap.left, -bitmap.top], [4, 3]);
		assert_eq!([bitmap.width, bitmap.height], [1, 1]);
		assert_eq!(bitmap.data, [255, 0, 0, 255]);
	}

	#[test]
	fn top_left_color_strike_preserves_anisotropic_ppem_and_premultiplied_bytes() {
		let strike = BitmapGlyph {
			data:             BitmapData::Bgra(&[12, 34, 56, 128, 50, 20, 10, 64]),
			bearing_x:        0.0,
			bearing_y:        0.0,
			inner_bearing_x:  -3.0,
			inner_bearing_y:  1.0,
			ppem_x:           16.0,
			ppem_y:           12.0,
			width:            2,
			height:           1,
			advance:          None,
			placement_origin: Origin::TopLeft,
		};
		let (size, ppem, bearing, source) = intrinsic_bitmap(&strike, 128.0).unwrap();
		assert_eq!(size, [2, 1]);
		assert_eq!(ppem, [16.0, 12.0]);
		assert_eq!(bearing, [-3.0, 1.0]);
		assert_eq!(source.decode(size).unwrap().data(), [56, 34, 12, 128, 10, 20, 50, 64]);
	}
}
