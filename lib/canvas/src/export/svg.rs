//! The SVG writer: shapes as SVG elements, mirroring what the renderer
//! draws (`render::entry` and `render::emit`) without its levels of detail.
//! Text is written as its glyphs' outlines, so the SVG draws the same in
//! every viewer without the canvas's fonts.

use std::fmt::Write as _;

use stencil_color::Rgba;
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_hash::{HashMap, HashSet};
use stencil_math::{Affine2, DAffine2, DSize, DVec2, Vec2};
use stencil_media::SvgFonts;
use stencil_path::PathBuilder;
use stencil_text::FontSystem;

use super::{ExportError, Options};
use crate::{
	doc::Doc,
	geom::{self, Blend, Cap, DRect, El, Paint},
	model::{
		Color, Dash, Form, Geo, Id, Image, Kind, Look, Polygon, Shape, Styled, TextStyle, VAlign,
	},
	render::{ARROW_LABEL_PAD, ARROW_LABEL_RADIUS, ARROW_LABEL_SIZE},
	text::{self, TextLayout},
	theme::Theme,
};

/// How many `<g>` elements groups nest in the SVG at most. Groups deeper
/// than this fold their transform and opacity into their children (the
/// opacity no longer composites as one layer), so a pathologically deep
/// document cannot exhaust an SVG reader's stack.
const MAX_DEPTH: usize = 64;

/// Decimal places for SVG coordinates.
const PRECISION: u8 = 3;
const COORDINATE_SCALE: f64 = 10_u32.pow(PRECISION as u32) as f64;

/// A written SVG and its view box.
pub(super) struct Written {
	/// The document.
	pub svg:  String,
	/// The view box, page units.
	pub view: DRect,
}

/// Writes the shapes `ids` and their descendants (everything when `None`,
/// or what meets [`Options::frame`]).
pub(super) fn write(
	doc: &Doc,
	ids: Option<&[Id]>,
	dark: bool,
	options: &Options,
	fonts: &mut FontSystem,
) -> Result<Written, ExportError> {
	let look = doc.meta().look;
	let mut w = Writer {
		doc,
		look,
		theme: Theme::new(dark),
		fonts,
		body: String::new(),
		bounds: None,
		clips: 0,
		hatches: Vec::new(),
		lifts: 0,
		glyph_path: PathBuilder::default(),
	};
	let mut met = Vec::new();
	let ids = match (ids, options.frame) {
		(None, Some(frame)) => {
			doc.query(frame, &mut met);
			Some(met.as_slice())
		},
		_ => ids,
	};
	for root in roots(doc, ids) {
		let Some(shape) = doc.shape(root) else {
			continue;
		};
		w.tree(shape, doc.transform(root), opacity(doc, shape));
	}
	let view = match (options.frame, w.bounds) {
		(Some(frame), _) => frame,
		(None, Some(bounds)) => bounds.outset(options.padding.max(0.0)),
		(None, None) => return Err(ExportError::Empty),
	};
	let mut svg = String::with_capacity(512);
	let (x, y, vw, vh) = (num(view.x), num(view.y), num(view.w), num(view.h));
	let _ = write!(
		svg,
		"<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
		 width=\"{vw}\" height=\"{vh}\" viewBox=\"{x} {y} {vw} {vh}\">"
	);
	if options.background {
		let _ = write!(svg, "<rect x=\"{x}\" y=\"{y}\" width=\"{vw}\" height=\"{vh}\"");
		paint_attr(&mut svg, "fill", w.theme.chrome.page);
		svg.push_str("/>");
	}
	let mut body = w.body;
	body.insert_str(0, &svg);
	body.push_str("</svg>");
	Ok(Written { svg: body, view })
}

/// The shapes to draw at the top, back to front: the page's children, or
/// those of `ids` without a listed ancestor (descendants come with them).
fn roots(doc: &Doc, ids: Option<&[Id]>) -> Vec<Id> {
	let Some(ids) = ids else {
		return doc.children(None).to_vec();
	};
	let listed: HashSet<Id> = ids
		.iter()
		.copied()
		.filter(|&id| doc.shape(id).is_some())
		.collect();
	// Whether a shape has a listed ancestor, memoized so deep chains cost
	// one walk in all.
	let mut covered: HashMap<Id, bool> = HashMap::default();
	let mut chain: Vec<Id> = Vec::new();
	let mut roots: Vec<Id> = Vec::new();
	for &id in &listed {
		let mut at = doc.parent(id);
		let found = loop {
			let Some(p) = at else {
				break false;
			};
			if listed.contains(&p) {
				break true;
			}
			if let Some(&known) = covered.get(&p) {
				break known;
			}
			chain.push(p);
			at = doc.parent(p);
		};
		covered.extend(chain.iter().map(|&p| (p, found)));
		chain.clear();
		if !found {
			roots.push(id);
		}
	}
	// Subtrees are contiguous in paint order, so any member's depth orders
	// them.
	roots.sort_unstable_by_key(|&id| (doc.depth(id).unwrap_or(usize::MAX), id));
	roots
}

/// A shape's opacity times its groups' (as the renderer composes it).
fn opacity(doc: &Doc, shape: &Shape) -> f32 {
	let mut alpha = shape.opacity;
	let mut parent = doc.parent(shape.id);
	while let Some(group) = parent.and_then(|p| doc.shape(p)) {
		alpha *= group.opacity;
		if alpha <= 0.0 {
			break;
		}
		parent = doc.parent(group.id);
	}
	alpha.clamp(0.0, 1.0)
}

/// A shape's local → parent transform.
fn placement(shape: &Shape) -> DAffine2 {
	DAffine2::from_translation(DVec2::new(shape.x, shape.y)) * DAffine2::from_angle(shape.rotation)
}

/// Text placed in a shape's local space.
struct Block<'t> {
	/// The laid-out text.
	layout: TextLayout,
	/// The source the layout's line ranges index.
	text:   &'t str,
	/// The style it was laid out in.
	style:  TextStyle,
	/// The layout box: its top-left and width (alignment), its height.
	rect:   DRect,
	/// Clip to this box (a label overflowing its shape).
	clip:   Option<DRect>,
	/// An arrow label's paper pill.
	pill:   Option<DRect>,
}

struct Writer<'a> {
	doc:        &'a Doc,
	look:       Look,
	theme:      Theme,
	fonts:      &'a mut FontSystem,
	body:       String,
	/// Page bounds of everything written so far.
	bounds:     Option<DRect>,
	/// Clip paths written so far (their ids).
	clips:      usize,
	/// The colors of the hatching patterns written so far (their ids).
	hatches:    Vec<Rgba>,
	/// Note shadow filters written so far (their ids).
	lifts:      usize,
	/// Reused outline buffer for the glyphs of one text line.
	glyph_path: PathBuilder,
}

impl Writer<'_> {
	/// Writes `shape` (a group with its descendants) at `m` (local → space
	/// of the enclosing element) and opacity `alpha`, walking the groups
	/// with an explicit stack however deep they nest.
	fn tree(&mut self, shape: &Shape, m: DAffine2, alpha: f32) {
		/// A shape to write at a transform, opacity and `<g>` depth, or the
		/// end of a group element.
		enum Step {
			Open(Id, DAffine2, f32, usize),
			Close,
		}
		let doc = self.doc;
		let mut stack = vec![Step::Open(shape.id, m, alpha, 0)];
		while let Some(step) = stack.pop() {
			let Step::Open(id, m, alpha, depth) = step else {
				self.body.push_str("</g>");
				continue;
			};
			let Some(shape) = doc.shape(id) else {
				continue;
			};
			if alpha <= 0.0 {
				continue;
			}
			if !matches!(shape.kind, Kind::Group) {
				self.shape(shape, m, alpha);
				continue;
			}
			let children = doc.children(Some(id));
			if children.is_empty() {
				continue;
			}
			// Children are pushed in reverse so they pop back to front.
			if depth < MAX_DEPTH {
				self.body.push_str("<g");
				transform_attr(&mut self.body, &m);
				opacity_attr(&mut self.body, alpha);
				self.body.push('>');
				stack.push(Step::Close);
				stack.extend(children.iter().rev().filter_map(|&c| {
					let child = doc.shape(c)?;
					Some(Step::Open(c, placement(child), child.opacity, depth + 1))
				}));
			} else {
				stack.extend(children.iter().rev().filter_map(|&c| {
					let child = doc.shape(c)?;
					Some(Step::Open(c, m * placement(child), alpha * child.opacity, depth))
				}));
			}
		}
	}

	/// Writes a non-group shape.
	fn shape(&mut self, shape: &Shape, m: DAffine2, alpha: f32) {
		let outline = geom::outline(shape, self.look);
		let alpha = alpha * outline.alpha;
		if alpha <= 0.0 {
			return;
		}
		let block = self.block(shape);
		let page = self.doc.transform(shape.id);
		let mut bounds = self.doc.bounds(shape.id);
		if let Some(b) = &block {
			let local = b
				.clip
				.unwrap_or_else(|| b.pill.map_or(b.rect, |p| p.union(&b.rect)));
			bounds = bounds.union(&local.transform(&page));
		}
		self.bounds = Some(self.bounds.map_or(bounds, |all| all.union(&bounds)));

		self.body.push_str("<g");
		transform_attr(&mut self.body, &m);
		opacity_attr(&mut self.body, alpha);
		match (outline.blend, self.theme.dark) {
			(Blend::Normal, _) => {},
			// As the renderer: screen keeps a highlighter visible on the
			// dark page.
			(Blend::Multiply, false) => self.body.push_str(" style=\"mix-blend-mode:multiply\""),
			(Blend::Multiply, true) => self.body.push_str(" style=\"mix-blend-mode:screen\""),
		}
		self.body.push('>');
		if let Kind::Geo(g) = &shape.kind
			&& g.form == Form::Note
		{
			self.lift(&geom::frame(shape));
		}
		let (fill, stroke) = match &shape.kind {
			Kind::Geo(g) => (g.fill, Some(g.stroke.color)),
			Kind::Polygon(p) => (p.fill, Some(p.stroke.color)),
			Kind::Curve(c) => (c.fill, Some(c.stroke.color)),
			Kind::Ink(i) => (i.fill, Some(i.color)),
			_ => (None, None),
		};
		// A part in the shape's fill color is its fill (dark tints in the
		// dark theme), unless the outline shares that color.
		let theme = self.theme;
		let resolve = |color: Color| {
			if fill == Some(color) && stroke != Some(color) {
				theme.fill(color)
			} else {
				theme.ink(color)
			}
		};
		for part in &outline.parts {
			if part.path.is_empty() {
				continue;
			}
			let hatch = match part.paint {
				Paint::Hatch(color) => Some(self.hatch(resolve(color))),
				_ => None,
			};
			self.body.push_str("<path d=\"");
			path_data(&mut self.body, &part.path);
			self.body.push('"');
			match part.paint {
				Paint::Fill(color) => {
					paint_attr(&mut self.body, "fill", resolve(color));
				},
				Paint::Note(color) => {
					paint_attr(&mut self.body, "fill", theme.note(color));
				},
				Paint::Tint(color) => {
					paint_attr(&mut self.body, "fill", theme.faint(resolve(color)));
				},
				Paint::Hatch(_) => {
					let id = hatch.unwrap_or_default();
					let _ = write!(self.body, " fill=\"url(#hatch{id})\"");
				},
				Paint::Stroke { color, width, dash, cap } => {
					self.body.push_str(" fill=\"none\"");
					paint_attr(&mut self.body, "stroke", resolve(color));
					stroke_attrs(&mut self.body, width, dash, cap);
				},
			}
			self.body.push_str("/>");
		}
		if let Kind::Image(image) = &shape.kind {
			self.image(image);
		}
		if let Some(block) = block {
			self.text(&block);
		}
		self.body.push_str("</g>");
	}

	/// The id of the pattern tile hatching in `color` ([`geom::hatch`]'s
	/// lines, [`geom::HATCH_GAP`] apart along `x + y = k·gap·√2` in the
	/// user space of the shape that fills with it), written at first use.
	fn hatch(&mut self, color: Rgba) -> usize {
		if let Some(id) = self.hatches.iter().position(|&c| c == color) {
			return id;
		}
		let id = self.hatches.len();
		self.hatches.push(color);
		// One tile holds the diagonal and the two corner pieces of the lines
		// before and after it.
		let tile = geom::HATCH_GAP * std::f64::consts::SQRT_2;
		let (s, lo, hi) = (num(tile), num(tile - 2.0), num(tile + 2.0));
		let _ = write!(
			self.body,
			"<defs><pattern id=\"hatch{id}\" width=\"{s}\" height=\"{s}\" \
			 patternUnits=\"userSpaceOnUse\"><path d=\"M0 {s}L{s} 0M-2 2L2 -2M{lo} {hi}L{hi} {lo}\" \
			 fill=\"none\""
		);
		paint_attr(&mut self.body, "stroke", color);
		stroke_attrs(&mut self.body, geom::HATCH_WIDTH, Dash::Solid, Cap::Butt);
		self.body.push_str("/></pattern></defs>");
		id
	}

	/// Writes a sticky note's shadows ([`geom::NOTE_LIFT`]) under its local
	/// box `rect`: each a black box blurred by a filter covering all it
	/// reaches, as the renderer draws them.
	fn lift(&mut self, rect: &DRect) {
		let dark = usize::from(self.theme.dark);
		for lift in geom::NOTE_LIFT {
			let id = self.lifts;
			self.lifts += 1;
			let r = rect.outset(lift.spread);
			let r = DRect { y: r.y + lift.dy, ..r };
			let area = r.outset(lift.blur * 1.5);
			let _ = write!(
				self.body,
				"<filter id=\"lift{id}\" filterUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" \
				 width=\"{}\" height=\"{}\"><feGaussianBlur stdDeviation=\"{}\"/></filter>",
				num(area.x),
				num(area.y),
				num(area.w),
				num(area.h),
				num(lift.blur * 0.5),
			);
			let _ = write!(
				self.body,
				"<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"#000\" fill-opacity=\"{}\" \
				 filter=\"url(#lift{id})\"/>",
				num(r.x),
				num(r.y),
				num(r.w),
				num(r.h),
				num(f64::from(lift.alpha[dark])),
			);
		}
	}

	/// The text `shape` shows, laid out as the renderer lays it out.
	fn block<'t>(&mut self, shape: &'t Shape) -> Option<Block<'t>> {
		let look = self.look;
		Some(match &shape.kind {
			Kind::Geo(Geo { label, .. }) | Kind::Polygon(Polygon { label, .. })
				if !label.text.trim().is_empty() =>
			{
				let area = geom::text_box(shape)?;
				let layout = text::fit(self.fonts, label.styled(), look, area.w, area.h);
				let rect = placed(&layout, area, label.style.valign);
				let clip = overflows(&layout, area).then_some(area);
				let style = match &shape.kind {
					Kind::Geo(g) if g.form == Form::Note => {
						TextStyle { color: crate::theme::note_ink(g.stroke.color), ..label.style }
					},
					_ => label.style,
				};
				Block { layout, text: &label.text, style, rect, clip, pill: None }
			},
			Kind::Text(t) if !t.text.is_empty() => {
				let area = geom::text_box(shape).unwrap_or_else(|| DRect::new(0.0, 0.0, t.w, t.h));
				let width = (!t.autosize).then_some(area.w);
				let layout = text::layout(self.fonts, t.styled(), look, width);
				let mut rect = placed(&layout, area, t.style.valign);
				if t.autosize {
					rect.w = layout.width.max(area.w);
				}
				Block { layout, text: &t.text, style: t.style, rect, clip: None, pill: None }
			},
			Kind::Arrow(a) if !a.label.trim().is_empty() => {
				let style = TextStyle {
					color: a.stroke.color,
					size: ARROW_LABEL_SIZE,
					bold: true,
					..TextStyle::default()
				};
				let label = a.label.trim();
				let layout = text::layout(self.fonts, Styled::plain(label, &style), look, None);
				let center = geom::arrow_label_at(a);
				let (w, h) = (layout.width, layout.height);
				let rect = DRect::from_center_size(center, DSize::new(w, h));
				let pill = DRect::new(
					rect.x - ARROW_LABEL_PAD.x,
					rect.y - ARROW_LABEL_PAD.y,
					rect.w + 2.0 * ARROW_LABEL_PAD.x,
					rect.h + 2.0 * ARROW_LABEL_PAD.y,
				);
				Block { layout, text: label, style, rect, clip: None, pill: Some(pill) }
			},
			_ => return None,
		})
	}

	/// Writes a picture filling the shape's box, cropped, as a `data:` URI.
	fn image(&mut self, image: &Image) {
		let Some(asset) = self.doc.asset(image.asset) else {
			// What the renderer shows for missing pixels.
			let _ = write!(
				self.body,
				"<rect width=\"{}\" height=\"{}\" rx=\"4\"",
				num(image.w),
				num(image.h)
			);
			paint_attr(&mut self.body, "fill", Rgba::new(0.5, 0.5, 0.55, 0.16));
			self.body.push_str("/>");
			return;
		};
		let (w, h) = (num(image.w), num(image.h));
		let crop = image.crop.filter(|c| c.w > 0.0 && c.h > 0.0);
		if let Some(c) = crop {
			// A nested viewport shows the crop rectangle of the natural
			// pixels, stretched to the box, and clips the rest.
			let _ = write!(
				self.body,
				"<svg width=\"{w}\" height=\"{h}\" viewBox=\"{} {} {} {}\" \
				 preserveAspectRatio=\"none\" overflow=\"hidden\">",
				num(c.x),
				num(c.y),
				num(c.w),
				num(c.h)
			);
			let _ = write!(self.body, "<image width=\"{}\" height=\"{}\"", asset.width, asset.height);
		} else {
			let _ = write!(self.body, "<image width=\"{w}\" height=\"{h}\"");
		}
		self
			.body
			.push_str(" preserveAspectRatio=\"none\" xlink:href=\"data:");
		stencil_xml::escape(&mut self.body, &asset.mime, stencil_xml::Escape::Attribute);
		self.body.push_str(";base64,");
		STANDARD.encode_string(&asset.bytes, &mut self.body);
		self.body.push_str("\"/>");
		if crop.is_some() {
			self.body.push_str("</svg>");
		}
	}

	/// Writes a text block: its pill, then its glyphs ([`Self::glyphs`]) and
	/// underlines in a group titled with the text, which keeps it accessible
	/// and searchable, clipped when it overflows.
	fn text(&mut self, block: &Block) {
		let color = self.theme.ink(block.style.color);
		if let Some(pill) = block.pill {
			let _ = write!(
				self.body,
				"<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"{}\"",
				num(pill.x),
				num(pill.y),
				num(pill.w),
				num(pill.h),
				num(ARROW_LABEL_RADIUS)
			);
			paint_attr(&mut self.body, "fill", self.theme.chrome.page);
			self.body.push_str("/>");
		}
		if let Some(clip) = block.clip {
			let id = self.clips;
			self.clips += 1;
			let _ = write!(
				self.body,
				"<clipPath id=\"clip{id}\"><rect x=\"{}\" y=\"{}\" width=\"{}\" \
				 height=\"{}\"/></clipPath><g clip-path=\"url(#clip{id})\">",
				num(clip.x),
				num(clip.y),
				num(clip.w),
				num(clip.h)
			);
		}
		self.body.push_str("<g><title>");
		for (i, line) in block.text.lines().enumerate() {
			if i > 0 {
				self.body.push('\n');
			}
			title_text(&mut self.body, line);
		}
		self.body.push_str("</title>");
		self.glyphs(block, color);
		for r in block.layout.underlines(block.rect.w) {
			let _ = write!(
				self.body,
				"<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"",
				num(block.rect.x + r.x),
				num(block.rect.y + r.y),
				num(r.w),
				num(r.h)
			);
			paint_attr(&mut self.body, "fill", color);
			self.body.push_str("/>");
		}
		self.body.push_str("</g>");
		if block.clip.is_some() {
			self.body.push_str("</g>");
		}
	}

	/// Writes positioned glyphs in paint order, batching monochrome outlines
	/// between self-painted glyphs.
	fn glyphs(&mut self, block: &Block, color: Rgba) {
		let layout = &block.layout;
		for (line, runs) in layout.shaped_lines() {
			let origin = Vec2::new(
				(block.rect.x + layout.line_x(line, block.rect.w)) as f32,
				(block.rect.y + line.baseline) as f32,
			);
			let placement = Affine2::from_translation(origin);
			for run in runs {
				if !self.fonts.vector_face_has_color(run.font) {
					self
						.fonts
						.append_glyph_outlines(run, placement, &mut self.glyph_path);
					continue;
				}
				for glyph in &run.glyphs {
					let frame = Affine2::from_translation(origin + Vec2::new(glyph.x, glyph.y));
					if let Some(ink) = SvgFonts::color_glyph(self.fonts, run.font, glyph.glyph, run.size)
					{
						self.flush_glyph_path(color);
						ink.write_svg(&mut self.body, frame, PRECISION);
					} else {
						self.fonts.outline_glyph(
							run.font,
							glyph.glyph,
							run.size,
							frame,
							&mut self.glyph_path,
						);
					}
				}
			}
			self.flush_glyph_path(color);
		}
	}

	fn flush_glyph_path(&mut self, color: Rgba) {
		if !self.glyph_path.segs.is_empty() {
			self.body.push_str("<path d=\"");
			self.glyph_path.write_d(PRECISION, &mut self.body);
			self.body.push('"');
			paint_attr(&mut self.body, "fill", color);
			self.body.push_str("/>");
			self.glyph_path.clear();
		}
	}
}

/// The layout's box inside `area`, by vertical alignment (never above the
/// area's top); the renderer's placement.
fn placed(layout: &TextLayout, area: DRect, valign: VAlign) -> DRect {
	let slack = (area.h - layout.height).max(0.0);
	let dy = match valign {
		VAlign::Top => 0.0,
		VAlign::Middle => slack * 0.5,
		VAlign::Bottom => slack,
	};
	DRect { y: area.y + dy, h: layout.height, ..area }
}

/// Whether the layout spills out of `area` (a label at the smallest size).
fn overflows(layout: &TextLayout, area: DRect) -> bool {
	layout.height > area.h + 0.5 || layout.width > area.w + 0.5
}

/// A number written rounded to `1/self.1`, in its shortest form.
#[derive(Clone, Copy)]
struct Num(f64, f64);

impl std::fmt::Display for Num {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let r = (self.0 * self.1).round() / self.1;
		// `+ 0.0` turns -0 into 0.
		write!(f, "{}", r + 0.0)
	}
}

/// `v` rounded to thousandths, shortest form.
const fn num(v: f64) -> Num {
	Num(v, COORDINATE_SCALE)
}

/// Appends ` transform="matrix(…)"` unless `m` is the identity.
fn transform_attr(out: &mut String, m: &DAffine2) {
	if *m == DAffine2::IDENTITY {
		return;
	}
	let [a, b, c, d, e, f] = m.to_cols_array();
	let n = |v: f64| Num(v, 1e6);
	let _ = write!(
		out,
		" transform=\"matrix({} {} {} {} {} {})\"",
		n(a),
		n(b),
		n(c),
		n(d),
		num(e),
		num(f)
	);
}

/// Appends ` opacity="…"` below 1.
fn opacity_attr(out: &mut String, alpha: f32) {
	if alpha < 1.0 {
		let _ = write!(out, " opacity=\"{}\"", num(f64::from(alpha)));
	}
}

/// Appends ` name="#rrggbb"` and its `-opacity` when translucent.
fn paint_attr(out: &mut String, name: &str, color: Rgba) {
	let [r, g, b, a] = color.to_rgba8().0;
	let _ = write!(out, " {name}=\"#{r:02x}{g:02x}{b:02x}\"");
	if a < 255 {
		let _ = write!(out, " {name}-opacity=\"{}\"", num(f64::from(a) / 255.0));
	}
}

/// Appends a stroke's width, caps, joins and dash (dashed `4w 2w`, dotted
/// `w 2w`, as the renderer).
fn stroke_attrs(out: &mut String, width: f32, dash: Dash, cap: Cap) {
	let w = f64::from(width);
	let _ = write!(out, " stroke-width=\"{}\"", num(w));
	match cap {
		Cap::Round => out.push_str(" stroke-linecap=\"round\" stroke-linejoin=\"round\""),
		Cap::Butt => out.push_str(" stroke-linecap=\"butt\" stroke-linejoin=\"miter\""),
	}
	let pattern = match dash {
		Dash::Solid => None,
		Dash::Dashed => Some((w * 4.0, w * 2.0)),
		Dash::Dotted => Some((w, w * 2.0)),
	};
	if let Some((on, off)) = pattern {
		let _ = write!(out, " stroke-dasharray=\"{} {}\"", num(on), num(off));
	}
}

/// Appends `path`'s SVG path data.
fn path_data(out: &mut String, path: &geom::Path) {
	let p = |v: DVec2| Pt(num(v.x), num(v.y));
	for el in &path.els {
		let _ = match *el {
			El::Move(a) => write!(out, "M{}", p(a)),
			El::Line(a) => write!(out, "L{}", p(a)),
			El::Quad(c, a) => write!(out, "Q{} {}", p(c), p(a)),
			El::Cubic(c1, c2, a) => write!(out, "C{} {} {}", p(c1), p(c2), p(a)),
			El::Close => write!(out, "Z"),
		};
	}
}

/// A point written `x y`.
struct Pt(Num, Num);

impl std::fmt::Display for Pt {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{} {}", self.0, self.1)
	}
}

/// Preserve the source title's handling of control characters.
fn title_text(out: &mut String, text: &str) {
	let mut start = 0;
	for (i, ch) in text.char_indices().filter(|(_, ch)| ch.is_control()) {
		stencil_xml::escape(out, &text[start..i], stencil_xml::Escape::Text);
		if ch == '\t' {
			out.push(' ');
		}
		start = i + ch.len_utf8();
	}
	stencil_xml::escape(out, &text[start..], stencil_xml::Escape::Text);
}
