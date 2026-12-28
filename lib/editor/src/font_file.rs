//! Native font inspector (`Kind::Font`, `Mode::Font`).
//!
//! Parses TTF, OTF, TTC, OTC, WOFF 1.0, and WOFF 2.0 files via [`woff`] and
//! `skrifa`, extracts font metadata, metrics, variable axes, and glyph
//! inventories, and builds live GPU vector outlines for [`FontView`].

mod view;
pub mod woff;

use std::sync::Arc;

use skrifa::{
	FontRef, GlyphId, MetadataProvider as _, Tag,
	instance::{LocationRef, Size},
	outline::{DrawSettings, OutlinePen},
	raw::{FileRef, TableProvider as _},
	string::StringId,
};
use stencil_gfx::{Path, PathBuilder};
use stencil_math::{Affine2, Vec2};
pub use view::FontView;
pub use woff::{ContainerFormat, FontDecodeError};

/// Maximum faces inspected from a single font collection.
const MAX_FACES: usize = 256;

/// Errors produced when inspecting a font file.
#[derive(Debug, thiserror::Error)]
pub enum FontError {
	/// Container unpacking (WOFF/WOFF2) failed.
	#[error("{0}")]
	Decode(#[from] FontDecodeError),
	/// `skrifa` could not parse the SFNT/TTC structure.
	#[error("invalid font tables: {0}")]
	Parse(String),
	/// The file contained no readable font faces.
	#[error("font contains no readable faces")]
	Empty,
}

/// One variable-font design axis (`fvar`).
#[derive(Clone, Debug, PartialEq)]
pub struct AxisInfo {
	/// 4-byte OpenType axis tag (e.g. `*b"wght"`).
	pub tag:     [u8; 4],
	/// Printable 4-character axis tag string (e.g. `"wght"`).
	pub tag_str: String,
	/// Human-readable axis name (from `name` table or standard fallback).
	pub name:    String,
	/// Minimum axis value.
	pub min:     f32,
	/// Default axis value.
	pub default: f32,
	/// Maximum axis value.
	pub max:     f32,
}

/// One glyph in a font face's glyph inventory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlyphEntry {
	/// Glyph index (`0..glyph_count`).
	pub id:        u32,
	/// First Unicode scalar value mapped to this glyph in `cmap`, if any.
	pub codepoint: Option<char>,
	/// Glyph name from `post` or `CFF`, if available.
	pub name:      Option<String>,
}

/// Extracted metadata, metrics, variation axes, and glyphs for one font face.
#[derive(Clone, Debug)]
pub struct FontFaceInfo {
	/// 0-based face index inside the SFNT/TTC container.
	pub index:           u32,
	/// Typographic or family name.
	pub family:          String,
	/// Typographic or subfamily style name.
	pub subfamily:       String,
	/// Full font name.
	pub full_name:       String,
	/// PostScript name.
	pub postscript_name: String,
	/// Version string.
	pub version:         String,
	/// Designer name.
	pub designer:        String,
	/// Manufacturer / foundry name.
	pub manufacturer:    String,
	/// License description.
	pub license:         String,
	/// Copyright notice.
	pub copyright:       String,
	/// Units per EM (`head.unitsPerEm`).
	pub upem:            u16,
	/// Unscaled ascender.
	pub ascender:        f32,
	/// Unscaled descender.
	pub descender:       f32,
	/// Unscaled line gap (leading).
	pub line_gap:        f32,
	/// Unscaled cap height, if present.
	pub cap_height:      Option<f32>,
	/// Unscaled x-height, if present.
	pub x_height:        Option<f32>,
	/// Total glyph count (`maxp.numGlyphs`).
	pub glyph_count:     u32,
	/// True when the face uses CFF or CFF2 outlines instead of TrueType `glyf`.
	pub is_cff:          bool,
	/// Variable font axes (empty for static fonts).
	pub axes:            Vec<AxisInfo>,
	/// All glyphs in the face (`0..glyph_count`).
	pub glyphs:          Vec<GlyphEntry>,
}

impl FontFaceInfo {
	/// Concise display label for the face picker and hero heading.
	pub fn display_label(&self) -> String {
		if !self.family.is_empty() && !self.subfamily.is_empty() {
			format!("{} — {}", self.family, self.subfamily)
		} else if !self.full_name.is_empty() {
			self.full_name.clone()
		} else if !self.family.is_empty() {
			self.family.clone()
		} else {
			format!("Face {}", self.index + 1)
		}
	}

	/// Format badge label taking both container and outline type into account.
	pub const fn format_label(&self, container: ContainerFormat) -> &'static str {
		match container {
			ContainerFormat::Woff => "WOFF",
			ContainerFormat::Woff2 => "WOFF2",
			ContainerFormat::Collection => "Collection",
			ContainerFormat::OpenTypeCff => "OpenType CFF",
			ContainerFormat::TrueType if self.is_cff => "OpenType CFF",
			ContainerFormat::TrueType => "TrueType",
		}
	}
}

/// Parsed font file ready for interactive inspection and live outline drawing.
#[derive(Clone, Debug)]
pub struct FontDocument {
	/// Original file container format.
	pub format: ContainerFormat,
	/// Unpacked SFNT/TTC bytes kept in memory for instant live variation
	/// updates.
	pub sfnt:   Arc<[u8]>,
	/// Every face contained in the file (1 for single fonts, >= 1 for TTC/OTC).
	pub faces:  Vec<FontFaceInfo>,
}

/// Parses raw font bytes (TTF, OTF, TTC, OTC, WOFF, WOFF2) into a
/// [`FontDocument`].
pub fn parse(bytes: &[u8]) -> Result<FontDocument, FontError> {
	let _span = tracing::debug_span!("font_parse", bytes = bytes.len()).entered();
	let decoded = woff::decode_font(bytes)?;
	let sfnt: Arc<[u8]> = Arc::from(decoded.sfnt);
	let file = FileRef::new(&sfnt).map_err(|err| FontError::Parse(err.to_string()))?;

	let mut faces = Vec::new();
	for (idx, face_res) in file.fonts().take(MAX_FACES).enumerate() {
		let Ok(font) = face_res else {
			continue;
		};
		faces.push(inspect_face(&font, idx as u32));
	}
	if faces.is_empty() {
		return Err(FontError::Empty);
	}
	Ok(FontDocument { format: decoded.format, sfnt, faces })
}

/// Extracts all names, metrics, axes, and glyph inventory from one `FontRef`.
fn inspect_face(font: &FontRef<'_>, index: u32) -> FontFaceInfo {
	let name_of = |ids: &[StringId]| -> String {
		ids.iter()
			.find_map(|&id| font.localized_strings(id).english_or_first())
			.map(|s| s.to_string().trim().to_owned())
			.filter(|s| !s.is_empty())
			.unwrap_or_default()
	};

	let family = name_of(&[StringId::TYPOGRAPHIC_FAMILY_NAME, StringId::FAMILY_NAME]);
	let subfamily = name_of(&[StringId::TYPOGRAPHIC_SUBFAMILY_NAME, StringId::SUBFAMILY_NAME]);
	let full_name = name_of(&[StringId::FULL_NAME]);
	let postscript_name = name_of(&[StringId::POSTSCRIPT_NAME]);
	let version = name_of(&[StringId::VERSION_STRING]);
	let designer = name_of(&[StringId::DESIGNER]);
	let manufacturer = name_of(&[StringId::MANUFACTURER]);
	let license = name_of(&[StringId::LICENSE_DESCRIPTION]);
	let copyright = name_of(&[StringId::COPYRIGHT_NOTICE]);

	let metrics = font.metrics(Size::unscaled(), LocationRef::default());
	let upem = if metrics.units_per_em > 0 {
		metrics.units_per_em
	} else {
		1000
	};
	let glyph_count = u32::from(metrics.glyph_count);
	let is_cff = font.cff().is_ok() || font.cff2().is_ok();

	let axes: Vec<AxisInfo> = font
		.axes()
		.iter()
		.map(|axis| {
			let tag = axis.tag().to_be_bytes();
			let tag_str = String::from_utf8_lossy(&tag).into_owned();
			let name = font
				.localized_strings(axis.name_id())
				.english_or_first()
				.map(|s| s.to_string().trim().to_owned())
				.filter(|s| !s.is_empty())
				.unwrap_or_else(|| fallback_axis_name(&tag_str).to_owned());
			AxisInfo {
				tag,
				tag_str,
				name,
				min: axis.min_value(),
				default: axis.default_value(),
				max: axis.max_value(),
			}
		})
		.collect();

	// Map glyph IDs to their lowest Unicode scalar value in `cmap`.
	let mut codepoints: Vec<Option<char>> = vec![None; glyph_count as usize];
	for (cp, gid) in font.charmap().mappings() {
		let g = gid.to_u32() as usize;
		if let (Some(slot), Some(ch)) = (codepoints.get_mut(g), char::from_u32(cp))
			&& slot.is_none_or(|prev| ch < prev)
		{
			*slot = Some(ch);
		}
	}

	let names = font.glyph_names();
	let mut glyphs = Vec::with_capacity(glyph_count as usize);
	for id in 0..glyph_count {
		let name = names
			.get(GlyphId::new(id))
			.map(|n| n.as_str().to_owned())
			.filter(|s| !s.is_empty());
		glyphs.push(GlyphEntry { id, codepoint: codepoints[id as usize], name });
	}

	FontFaceInfo {
		index,
		family,
		subfamily,
		full_name,
		postscript_name,
		version,
		designer,
		manufacturer,
		license,
		copyright,
		upem,
		ascender: metrics.ascent,
		descender: metrics.descent,
		line_gap: metrics.leading,
		cap_height: metrics.cap_height,
		x_height: metrics.x_height,
		glyph_count,
		is_cff,
		axes,
		glyphs,
	}
}

/// Human-readable fallback label for standard registered OpenType axis tags.
fn fallback_axis_name(tag: &str) -> &str {
	match tag {
		"wght" => "Weight",
		"wdth" => "Width",
		"opsz" => "Optical Size",
		"slnt" => "Slant",
		"ital" => "Italic",
		"GRAD" => "Grade",
		_ => tag,
	}
}

// ------------------------------------------------------ live outline helpers

/// Pen bridging `skrifa::outline::OutlinePen` into `stencil_gfx::PathBuilder`
/// with an affine transform (flipping Y-up font coordinates to Y-down screen
/// space).
pub struct OutlineBuildPen<'a> {
	/// Target GPU path builder.
	pub builder:   &'a mut PathBuilder,
	/// Transform from outline space to destination coordinates.
	pub transform: Affine2,
}

impl OutlinePen for OutlineBuildPen<'_> {
	fn move_to(&mut self, x: f32, y: f32) {
		self
			.builder
			.move_to(self.transform.transform_point2(Vec2::new(x, y)));
	}

	fn line_to(&mut self, x: f32, y: f32) {
		self
			.builder
			.line_to(self.transform.transform_point2(Vec2::new(x, y)));
	}

	fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
		let c = self.transform.transform_point2(Vec2::new(cx0, cy0));
		let p = self.transform.transform_point2(Vec2::new(x, y));
		self.builder.quad_to(c, p);
	}

	fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
		let c0 = self.transform.transform_point2(Vec2::new(cx0, cy0));
		let c1 = self.transform.transform_point2(Vec2::new(cx1, cy1));
		let p = self.transform.transform_point2(Vec2::new(x, y));
		self.builder.cubic_to(c0, c1, p);
	}

	fn close(&mut self) {
		self.builder.close();
	}
}

/// Typographic guide positions for one wrapped line in [`SampleLayout`].
#[derive(Clone, Copy, Debug)]
pub struct SampleLineMetrics {
	/// Baseline Y offset relative to the specimen canvas top (CSS px).
	pub baseline_y: f32,
	/// Cap-height Y offset (CSS px).
	pub cap_y:      f32,
	/// Descender Y offset (CSS px).
	pub desc_y:     f32,
}

/// Built vector path and vertical guide lines for the live sample specimen.
#[derive(Clone, Debug)]
pub struct SampleLayout {
	/// Combined GPU path of all glyphs in the sample text, in local canvas px.
	pub path:        Option<Path>,
	/// Total laid-out height (CSS px).
	pub height:      f32,
	/// Per-line baseline / cap / descender guide coordinates.
	pub lines:       Vec<SampleLineMetrics>,
	/// Number of glyphs emitted into `path`.
	pub glyph_count: usize,
}

/// Builds a single glyph's outline fitted inside a `(width, height)` cell at
/// the given variable axis coordinates.
pub fn build_glyph_cell_outline(
	sfnt: &[u8],
	face_index: u32,
	glyph_id: u32,
	width: f32,
	height: f32,
	variations: &[([u8; 4], f32)],
) -> Option<Path> {
	let font = FontRef::from_index(sfnt, face_index).ok()?;
	let location = font
		.axes()
		.location(variations.iter().map(|&(tag, v)| (Tag::new(&tag), v)));
	let loc = LocationRef::new(location.coords());
	let outlines = font.outline_glyphs();
	let outline = outlines.get(GlyphId::new(glyph_id))?;

	// Draw unscaled first so we can fit any glyph cleanly into the cell box.
	let mut raw_builder = PathBuilder::new();
	let flip_y = Affine2::from_cols_array(&[1.0, 0.0, 0.0, -1.0, 0.0, 0.0]);
	let mut pen = OutlineBuildPen { builder: &mut raw_builder, transform: flip_y };
	outline
		.draw(DrawSettings::unhinted(Size::unscaled(), loc), &mut pen)
		.ok()?;
	let raw = raw_builder.finish()?;
	let bounds = raw.bounds();
	if bounds.w <= 0.0 || bounds.h <= 0.0 {
		return None;
	}

	let metrics = font.metrics(Size::unscaled(), loc);
	let upem = f32::from(metrics.units_per_em.max(1));
	let em_height = (metrics.ascent - metrics.descent).max(upem);
	let pad = 6.0;
	let avail_w = (width - pad * 2.0).max(8.0);
	let avail_h = (height - pad * 2.0).max(8.0);

	// Nominal scale based on font EM height, clamped so oversized glyphs fit.
	let nom_scale = (avail_h / em_height).min(avail_w / upem);
	let fit_scale = (avail_w / bounds.w).min(avail_h / bounds.h);
	let scale = nom_scale.min(fit_scale);

	let drawn_w = bounds.w * scale;
	let drawn_h = bounds.h * scale;
	let tx = (width - drawn_w) * 0.5 - bounds.x * scale;
	let ty = (height - drawn_h) * 0.5 - bounds.y * scale;

	let xform = Affine2::from_cols_array(&[scale, 0.0, 0.0, -scale, tx, ty]);
	let mut fitted = PathBuilder::new();
	let mut pen = OutlineBuildPen { builder: &mut fitted, transform: xform };
	outline
		.draw(DrawSettings::unhinted(Size::unscaled(), loc), &mut pen)
		.ok()?;
	fitted.finish()
}

/// Builds a single glyph's outline at `size_px` with `variations` (used by
/// unit tests and outline inspection).
pub fn build_glyph_outline(
	sfnt: &[u8],
	face_index: u32,
	glyph_id: u32,
	size_px: f32,
	variations: &[([u8; 4], f32)],
) -> Option<Path> {
	let font = FontRef::from_index(sfnt, face_index).ok()?;
	let location = font
		.axes()
		.location(variations.iter().map(|&(tag, v)| (Tag::new(&tag), v)));
	let loc = LocationRef::new(location.coords());
	let outline = font.outline_glyphs().get(GlyphId::new(glyph_id))?;
	let mut builder = PathBuilder::new();
	let flip_y = Affine2::from_cols_array(&[1.0, 0.0, 0.0, -1.0, 0.0, 0.0]);
	let mut pen = OutlineBuildPen { builder: &mut builder, transform: flip_y };
	outline
		.draw(DrawSettings::unhinted(Size::new(size_px), loc), &mut pen)
		.ok()?;
	builder.finish()
}

/// Lays out and outlines `text` at `size_px` wrapped to `max_width`, applying
/// live variable axis `variations`.
pub fn build_sample_layout(
	sfnt: &[u8],
	face_index: u32,
	text: &str,
	size_px: f32,
	max_width: f32,
	variations: &[([u8; 4], f32)],
) -> SampleLayout {
	let Ok(font) = FontRef::from_index(sfnt, face_index) else {
		return SampleLayout {
			path:        None,
			height:      size_px * 1.4,
			lines:       Vec::new(),
			glyph_count: 0,
		};
	};
	let location = font
		.axes()
		.location(variations.iter().map(|&(tag, v)| (Tag::new(&tag), v)));
	let loc = LocationRef::new(location.coords());
	let size = Size::new(size_px.max(8.0));
	let metrics = font.metrics(size, loc);
	let glyph_metrics = font.glyph_metrics(size, loc);
	let charmap = font.charmap();
	let outlines = font.outline_glyphs();

	let ascent = if metrics.ascent > 0.0 {
		metrics.ascent
	} else {
		size_px * 0.8
	};
	let descent = if metrics.descent < 0.0 {
		-metrics.descent
	} else {
		size_px * 0.2
	};
	let cap = metrics
		.cap_height
		.filter(|&h| h > 0.0)
		.unwrap_or(ascent * 0.85);
	let line_height = (ascent + descent + metrics.leading.max(0.0)).max(size_px * 1.25);

	let pad_x = 12.0;
	let pad_y = 14.0;
	let wrap_w = (max_width - pad_x * 2.0).max(size_px * 2.0);

	// Break into wrapped lines respecting explicit newlines and word boundaries.
	let mut wrapped_lines: Vec<Vec<(GlyphId, f32)>> = Vec::new();
	let mut current_line: Vec<(GlyphId, f32)> = Vec::new();
	let mut cur_w = 0.0f32;

	for raw_line in text.split('\n') {
		if !current_line.is_empty() {
			wrapped_lines.push(std::mem::take(&mut current_line));
			cur_w = 0.0;
		}
		for ch in raw_line.chars() {
			let gid = charmap.map(ch).unwrap_or(GlyphId::NOTDEF);
			let adv = glyph_metrics.advance_width(gid).unwrap_or(size_px * 0.5);
			if cur_w + adv > wrap_w && !current_line.is_empty() {
				wrapped_lines.push(std::mem::take(&mut current_line));
				cur_w = 0.0;
			}
			current_line.push((gid, adv));
			cur_w += adv;
		}
		wrapped_lines.push(std::mem::take(&mut current_line));
		cur_w = 0.0;
	}
	if wrapped_lines.is_empty() {
		wrapped_lines.push(Vec::new());
	}

	let mut builder = PathBuilder::new();
	let mut lines_meta = Vec::with_capacity(wrapped_lines.len());
	let mut glyph_count = 0usize;

	for (line_idx, glyphs) in wrapped_lines.iter().enumerate() {
		let baseline_y = pad_y + ascent + line_idx as f32 * line_height;
		lines_meta.push(SampleLineMetrics {
			baseline_y,
			cap_y: baseline_y - cap,
			desc_y: baseline_y + descent,
		});
		let mut pen_x = pad_x;
		for &(gid, adv) in glyphs {
			if let Some(outline) = outlines.get(gid) {
				let xform = Affine2::from_cols_array(&[1.0, 0.0, 0.0, -1.0, pen_x, baseline_y]);
				let mut pen = OutlineBuildPen { builder: &mut builder, transform: xform };
				if outline
					.draw(DrawSettings::unhinted(size, loc), &mut pen)
					.is_ok()
				{
					glyph_count += 1;
				}
			}
			pen_x += adv;
		}
	}

	let total_height =
		(pad_y * 2.0 + wrapped_lines.len() as f32 * line_height).max(size_px * 1.4 + pad_y * 2.0);
	SampleLayout { path: builder.finish(), height: total_height, lines: lines_meta, glyph_count }
}

#[cfg(test)]
mod tests {
	use super::*;

	fn bundled_font(name: &str) -> Vec<u8> {
		let path = stencil_checkout::crate_dir!()
			.join("../theme-geist/fonts")
			.join(name);
		std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
	}

	#[test]
	fn parses_ttf_extracts_names_metrics_axes_and_glyphs() {
		let ttf = bundled_font("GeistVariable.ttf");
		let doc = parse(&ttf).expect("GeistVariable.ttf parses");
		assert_eq!(doc.format, ContainerFormat::TrueType);
		assert_eq!(doc.faces.len(), 1);
		let face = &doc.faces[0];
		assert!(face.family.contains("Geist"), "family = {:?}", face.family);
		assert!(face.upem > 0);
		assert!(face.ascender > 0.0);
		assert!(face.glyph_count > 100);
		assert_eq!(face.glyphs.len(), face.glyph_count as usize);
		assert!(face.glyphs.iter().any(|g| g.codepoint == Some('A')), "charmap should include 'A'");
		let wght = face
			.axes
			.iter()
			.find(|a| a.tag == *b"wght")
			.expect("GeistVariable has wght axis");
		assert!(wght.min < wght.max);
		assert!(wght.default >= wght.min && wght.default <= wght.max);
	}

	#[test]
	fn variable_axis_updates_glyph_outlines_live() {
		let ttf = bundled_font("GeistVariable.ttf");
		let doc = parse(&ttf).expect("parses");
		let face = &doc.faces[0];
		let wght = face.axes.iter().find(|a| a.tag == *b"wght").unwrap();
		let gid_h = face
			.glyphs
			.iter()
			.find(|g| g.codepoint == Some('H'))
			.expect("glyph for 'H'")
			.id;

		let thin = build_glyph_outline(&doc.sfnt, 0, gid_h, 64.0, &[(*b"wght", wght.min)])
			.expect("thin outline");
		let bold = build_glyph_outline(&doc.sfnt, 0, gid_h, 64.0, &[(*b"wght", wght.max)])
			.expect("bold outline");
		assert_ne!(
			thin.bounds(),
			bold.bounds(),
			"varying wght from {} to {} must change rendered outline",
			wght.min,
			wght.max
		);

		let sample =
			build_sample_layout(&doc.sfnt, 0, "Hello 123", 48.0, 400.0, &[(*b"wght", wght.max)]);
		assert!(sample.path.is_some());
		assert!(sample.glyph_count >= 8);
		assert!(!sample.lines.is_empty());
	}

	#[test]
	fn enumerates_ttc_collection_faces() {
		let regular = bundled_font("GeistVariable.ttf");
		let italic = bundled_font("GeistItalicVariable.ttf");
		let ttc = woff::test_util::pack_ttc(&regular, &italic);

		let doc = parse(&ttc).expect("TTC collection parses");
		assert_eq!(doc.format, ContainerFormat::Collection);
		assert_eq!(doc.faces.len(), 2);
		assert_eq!(doc.faces[0].index, 0);
		assert_eq!(doc.faces[1].index, 1);
		assert!(doc.faces[0].glyph_count > 100);
		assert!(doc.faces[1].glyph_count > 100);
		assert_ne!(doc.faces[0].postscript_name, doc.faces[1].postscript_name);
	}

	#[test]
	fn decodes_woff1_container_to_valid_sfnt() {
		let ttf = bundled_font("Excalifont-Regular.ttf");
		let orig = parse(&ttf).expect("original TTF parses");
		let woff1 = woff::test_util::pack_woff1(&ttf);
		assert_eq!(&woff1[..4], b"wOFF");

		let unpacked = parse(&woff1).expect("WOFF 1.0 decodes and parses");
		assert_eq!(unpacked.format, ContainerFormat::Woff);
		assert_eq!(unpacked.faces.len(), 1);
		assert_eq!(unpacked.faces[0].family, orig.faces[0].family);
		assert_eq!(unpacked.faces[0].glyph_count, orig.faces[0].glyph_count);
		assert_eq!(unpacked.faces[0].upem, orig.faces[0].upem);

		let gid_a = unpacked.faces[0]
			.glyphs
			.iter()
			.find(|g| g.codepoint == Some('A'))
			.unwrap()
			.id;
		let path = build_glyph_outline(&unpacked.sfnt, 0, gid_a, 48.0, &[]);
		assert!(path.is_some(), "unpacked WOFF 1.0 glyph outline renders");
	}

	#[test]
	fn decodes_woff2_brotli_and_transformed_glyf_loca_hmtx() {
		// 1. Full real variable font wrapped in Brotli WOFF2.
		let ttf = bundled_font("GeistVariable.ttf");
		let orig = parse(&ttf).expect("original TTF parses");
		let woff2_full = woff::test_util::pack_woff2_untransformed(&ttf);
		assert_eq!(&woff2_full[..4], b"wOF2");
		let doc_full = parse(&woff2_full).expect("full WOFF2 decodes");
		assert_eq!(doc_full.format, ContainerFormat::Woff2);
		assert_eq!(doc_full.faces[0].family, orig.faces[0].family);
		assert_eq!(doc_full.faces[0].glyph_count, orig.faces[0].glyph_count);
		assert_eq!(doc_full.faces[0].axes.len(), orig.faces[0].axes.len());

		// 2. Transformed glyf + loca + hmtx WOFF2 reconstruction.
		let woff2_xform = woff::test_util::synthetic_transformed_woff2();
		let doc = parse(&woff2_xform).expect("transformed WOFF2 reconstructs cleanly");
		assert_eq!(doc.format, ContainerFormat::Woff2);
		assert_eq!(doc.faces.len(), 1);
		let face = &doc.faces[0];
		assert_eq!(face.family, "SynthWoff2");
		assert_eq!(face.glyph_count, 2);
		assert_eq!(face.upem, 1000);
		let glyph_a = face
			.glyphs
			.iter()
			.find(|g| g.codepoint == Some('A'))
			.expect("'A' mapped in transformed WOFF2");
		assert_eq!(glyph_a.id, 1);

		let outline = build_glyph_outline(&doc.sfnt, 0, glyph_a.id, 100.0, &[])
			.expect("reconstructed triangle outline renders via skrifa");
		let bounds = outline.bounds();
		assert!((bounds.x - 10.0).abs() < 1.0, "x = {}", bounds.x);
		assert!((bounds.w - 50.0).abs() < 1.0, "w = {}", bounds.w);
		assert!((bounds.h - 70.0).abs() < 1.0, "h = {}", bounds.h);

		// Verify transformed hmtx advance width was reconstructed too.
		let font_ref = FontRef::from_index(&doc.sfnt, 0).unwrap();
		let gm = font_ref.glyph_metrics(Size::unscaled(), LocationRef::default());
		assert_eq!(gm.advance_width(GlyphId::new(1)), Some(700.0));
	}

	#[test]
	fn rejects_truncated_corrupt_and_oversized_inputs_without_panicking() {
		assert!(parse(b"").is_err());
		assert!(parse(b"wOFF").is_err());
		assert!(parse(b"wOF2").is_err());
		assert!(parse(b"OTTO\0\0").is_err());
		assert!(parse(b"ttcf\0\x01\0\0").is_err());
		assert!(parse(b"not a font file at all").is_err());

		// Oversized WOFF1 header (> 64 MiB).
		let mut big_woff1 = vec![0u8; 44];
		big_woff1[0..4].copy_from_slice(b"wOFF");
		big_woff1[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
		big_woff1[12..14].copy_from_slice(&1u16.to_be_bytes());
		big_woff1[16..20].copy_from_slice(&(128u32 * 1024 * 1024).to_be_bytes());
		assert!(matches!(parse(&big_woff1), Err(FontError::Decode(FontDecodeError::TooLarge(_)))));

		// Oversized WOFF2 header (> 64 MiB).
		let mut big_woff2 = vec![0u8; 48];
		big_woff2[0..4].copy_from_slice(b"wOF2");
		big_woff2[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
		big_woff2[12..14].copy_from_slice(&1u16.to_be_bytes());
		big_woff2[16..20].copy_from_slice(&(128u32 * 1024 * 1024).to_be_bytes());
		assert!(matches!(parse(&big_woff2), Err(FontError::Decode(FontDecodeError::TooLarge(_)))));

		// Truncated real WOFF1 & WOFF2.
		let ttf = bundled_font("Excalifont-Regular.ttf");
		let woff1 = woff::test_util::pack_woff1(&ttf);
		assert!(parse(&woff1[..woff1.len() / 2]).is_err());
		let woff2 = woff::test_util::synthetic_transformed_woff2();
		assert!(parse(&woff2[..woff2.len() - 4]).is_err());
	}
}
