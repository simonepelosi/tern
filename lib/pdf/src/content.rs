//! PDF content-stream interpreter compiling raw page/Form operators into
//! [`OperatorList`] and raw positioned text runs for
//! [`crate::text::TextContent`].

use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use stencil_color::Rgba;
use stencil_hash::HashMap;
use stencil_math::{Affine2, Rect, Vec2};
use stencil_path::{FillRule, LineCap, LineJoin, PathBuilder};

use crate::{
	color::ColorSpace,
	error::Result,
	font::{DecodedChar, PdfFont},
	image::{decode_image_xobject, decode_inline_image},
	object::{Dict, ObjRef, Object, object_to_matrix, object_to_rect},
	ops::{
		FallbackFont, Op, OperatorList, PdfBlendMode, PdfImage, PdfPaint, PositionedGlyph,
		RenderingIntent, SoftMask, TextRenderingMode, TilingPattern,
	},
	parser::{ContentToken, parse_content_tokens},
	shading::Shading,
	text::TextChar,
	xref::XRef,
};

const MAX_GSTATE_STACK: usize = 256;
const MAX_RECURSION_DEPTH: usize = 16;
const IMAGE_CACHE_MAX_ENTRIES: usize = 64;
const IMAGE_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const IMAGE_CACHE_MAX_SINGLE_BYTES: usize = 4 * 1024 * 1024;

/// Controls which operators [`interpret_content_with_text`] executes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpretMode {
	/// Full graphics + optional text compilation.
	Full,
	/// Fast text-only extraction: skips images, inline images, shadings,
	/// patterns, soft masks, path building, and vector glyph outlining while
	/// preserving `q`/`Q`/`cm`, Form `XObjects`, and all text operators.
	TextOnly,
}

/// Document-level shared cache of parsed embedded fonts keyed by indirect
/// [`ObjRef`].
#[derive(Default)]
pub(crate) struct SharedFontCache {
	by_ref: RwLock<HashMap<ObjRef, Arc<PdfFont>>>,
}

impl SharedFontCache {
	pub(crate) fn get(&self, obj_ref: ObjRef) -> Option<Arc<PdfFont>> {
		self.by_ref.read().get(&obj_ref).cloned()
	}

	pub(crate) fn insert(&self, obj_ref: ObjRef, font: Arc<PdfFont>) -> Arc<PdfFont> {
		let mut map = self.by_ref.write();
		Arc::clone(map.entry(obj_ref).or_insert(font))
	}
}

#[derive(Default)]
struct ImageCacheInner {
	entries:     HashMap<ObjRef, (u64, Arc<PdfImage>)>,
	total_bytes: usize,
	clock:       u64,
}

/// Bounded document-level LRU cache for decoded Image `XObjects` (e.g.
/// repeated logos and watermarks), capped at 64 entries and 16 MiB.
#[derive(Default)]
pub(crate) struct SharedImageCache {
	inner: Mutex<ImageCacheInner>,
}

impl SharedImageCache {
	pub(crate) fn get(&self, obj_ref: ObjRef) -> Option<Arc<PdfImage>> {
		let mut inner = self.inner.lock();
		let next_tick = inner.clock.wrapping_add(1);
		if let Some((tick, img)) = inner.entries.get_mut(&obj_ref) {
			*tick = next_tick;
			let cloned = Arc::clone(img);
			inner.clock = next_tick;
			return Some(cloned);
		}
		None
	}

	pub(crate) fn insert(&self, obj_ref: ObjRef, img: Arc<PdfImage>) -> Arc<PdfImage> {
		let size = img.pixels.len();
		if size > IMAGE_CACHE_MAX_SINGLE_BYTES {
			return img;
		}
		let mut inner = self.inner.lock();
		let next_tick = inner.clock.wrapping_add(1);
		if let Some((tick, existing)) = inner.entries.get_mut(&obj_ref) {
			*tick = next_tick;
			let cloned = Arc::clone(existing);
			inner.clock = next_tick;
			return cloned;
		}
		while inner.entries.len() >= IMAGE_CACHE_MAX_ENTRIES
			|| inner.total_bytes.saturating_add(size) > IMAGE_CACHE_MAX_BYTES
		{
			let Some(lru_key) = inner
				.entries
				.iter()
				.min_by_key(|(_, (tick, _))| *tick)
				.map(|(&k, _)| k)
			else {
				break;
			};
			if let Some((_, evicted)) = inner.entries.remove(&lru_key) {
				inner.total_bytes = inner.total_bytes.saturating_sub(evicted.pixels.len());
			}
		}
		inner.clock = inner.clock.wrapping_add(1);
		let tick = inner.clock;
		inner.total_bytes = inner.total_bytes.saturating_add(size);
		inner.entries.insert(obj_ref, (tick, Arc::clone(&img)));
		img
	}
}

/// Counts missing mappings even for text operators with no extractable runs.
#[derive(Default)]
pub(crate) struct RawText {
	pub runs:            Vec<RawTextRun>,
	pub unmapped_glyphs: usize,
}

/// A contiguous raw text run recorded during content-stream interpretation for
/// text extraction.
#[derive(Clone, Debug)]
pub(crate) struct RawTextRun {
	pub font_name:      Arc<str>,
	pub is_vertical:    bool,
	pub font_size:      f32,
	pub transform:      Affine2,
	pub baseline_start: Vec2,
	pub baseline_end:   Vec2,
	pub baseline_dir:   Vec2,
	pub chars:          Vec<TextChar>,
}

/// Interprets a PDF content stream into a compiled [`OperatorList`].
pub fn interpret_content(
	content: &[u8],
	resources: Option<&Dict>,
	xref: &XRef,
	initial_ctm: Affine2,
) -> Result<OperatorList> {
	let (ops, _) = interpret_content_with_text(
		content,
		resources,
		xref,
		initial_ctm,
		InterpretMode::Full,
		false,
		None,
		None,
	);
	Ok(ops)
}

/// Interprets a PDF content stream into an [`OperatorList`] and/or raw
/// positioned text runs, optionally reusing document-level font and image
/// caches.
#[expect(
	clippy::too_many_arguments,
	reason = "internal interpreter entry point accepting mode and optional shared caches"
)]
pub(crate) fn interpret_content_with_text(
	content: &[u8],
	resources: Option<&Dict>,
	xref: &XRef,
	initial_ctm: Affine2,
	mode: InterpretMode,
	collect_text: bool,
	shared_fonts: Option<&SharedFontCache>,
	shared_images: Option<&SharedImageCache>,
) -> (OperatorList, RawText) {
	let mut font_cache = FontCache { shared: shared_fonts, by_key: HashMap::default() };
	let mut work = PageWork::default();
	let mut ops = OperatorList::new();
	let mut text_runs = RawText::default();
	interpret_inner(
		content,
		resources,
		xref,
		initial_ctm,
		0,
		mode,
		collect_text,
		&mut font_cache,
		shared_images,
		&mut work,
		&mut ops,
		&mut text_runs,
	);
	(ops, text_runs)
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum FontCacheKey {
	Ref(ObjRef),
	Named(usize, Arc<str>),
}

struct FontCache<'a> {
	shared: Option<&'a SharedFontCache>,
	by_key: HashMap<FontCacheKey, Arc<PdfFont>>,
}

/// Shared by all nested interpreters for one page, not by the document.
#[derive(Default)]
struct PageWork {
	by_glyph:     HashMap<(usize, u32), Arc<OperatorList>>,
	active_forms: Vec<Option<ObjRef>>,
	form_tokens:  usize,
	form_calls:   usize,
	form_bytes:   usize,
}

impl PageWork {
	const MAX_FORM_BYTES: usize = 64 << 20;
	const MAX_FORM_CALLS: usize = 262_144;
	const MAX_FORM_TOKENS: usize = 8_000_000;

	fn can_enter_form(&self, reference: Option<ObjRef>) -> bool {
		self.form_calls < Self::MAX_FORM_CALLS
			&& self.form_bytes < Self::MAX_FORM_BYTES
			&& self.form_tokens < Self::MAX_FORM_TOKENS
			&& (reference.is_none() || !self.active_forms.contains(&reference))
	}
}

struct DefaultDeviceCs {
	gray: Option<ColorSpace>,
	rgb:  Option<ColorSpace>,
	cmyk: Option<ColorSpace>,
}

impl DefaultDeviceCs {
	const fn none() -> Self {
		Self { gray: None, rgb: None, cmyk: None }
	}

	fn from_resources(resources: Option<&Dict>, xref: &XRef) -> Self {
		let Some(res) = resources else {
			return Self::none();
		};
		let Some(cs_entry) = res.get("ColorSpace") else {
			return Self::none();
		};
		let parse_default = |key: &str| -> Option<ColorSpace> {
			let obj = xref.lookup_in_dict(cs_entry, key).ok()??;
			ColorSpace::parse(&obj, resources, xref).ok()
		};
		Self {
			gray: parse_default("DefaultGray"),
			rgb:  parse_default("DefaultRGB"),
			cmyk: parse_default("DefaultCMYK"),
		}
	}
}

#[derive(Clone)]
struct GraphicsState {
	ctm:          Affine2,
	line_width:   f32,
	line_cap:     LineCap,
	line_join:    LineJoin,
	miter_limit:  f32,
	dash_array:   Arc<[f32]>,
	dash_phase:   f32,
	intent:       RenderingIntent,
	flatness:     f32,
	fill_alpha:   f32,
	stroke_alpha: f32,
	blend_mode:   PdfBlendMode,
	fill_cs:      ColorSpace,
	stroke_cs:    ColorSpace,
	fill_paint:   PdfPaint,
	stroke_paint: PdfPaint,
	// Text state (part of the PDF graphics state stack per ISO 32000-1 Table 52)
	char_space:   f32,
	word_space:   f32,
	h_scale:      f32,
	leading:      f32,
	font:         Option<Arc<PdfFont>>,
	font_name:    Arc<str>,
	font_size:    f32,
	render_mode:  TextRenderingMode,
	rise:         f32,
}

impl GraphicsState {
	fn initial(initial_ctm: Affine2) -> Self {
		Self {
			ctm:          initial_ctm,
			line_width:   1.0,
			line_cap:     LineCap::Butt,
			line_join:    LineJoin::Miter,
			miter_limit:  10.0,
			dash_array:   Arc::from([]),
			dash_phase:   0.0,
			intent:       RenderingIntent::RelativeColorimetric,
			flatness:     1.0,
			fill_alpha:   1.0,
			stroke_alpha: 1.0,
			blend_mode:   PdfBlendMode::Normal,
			fill_cs:      ColorSpace::DeviceGray,
			stroke_cs:    ColorSpace::DeviceGray,
			fill_paint:   PdfPaint::Solid(Rgba::BLACK),
			stroke_paint: PdfPaint::Solid(Rgba::BLACK),
			char_space:   0.0,
			word_space:   0.0,
			h_scale:      1.0,
			leading:      0.0,
			font:         None,
			font_name:    Arc::from(""),
			font_size:    12.0,
			render_mode:  TextRenderingMode::Fill,
			rise:         0.0,
		}
	}
}

#[expect(clippy::too_many_arguments, reason = "internal recursive interpreter state")]
fn interpret_inner(
	content: &[u8],
	resources: Option<&Dict>,
	xref: &XRef,
	initial_ctm: Affine2,
	depth: usize,
	mode: InterpretMode,
	collect_text: bool,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
	ops: &mut OperatorList,
	text_runs: &mut RawText,
) {
	if depth > MAX_RECURSION_DEPTH || content.is_empty() {
		return;
	}

	let text_only = mode == InterpretMode::TextOnly;
	let tokens = parse_content_tokens(content);
	if !work.active_forms.is_empty() {
		work.form_tokens = work.form_tokens.saturating_add(tokens.len());
	}
	let mut operands: Vec<Object> = Vec::with_capacity(16);
	let mut state = GraphicsState::initial(initial_ctm);
	let mut stack: Vec<GraphicsState> = Vec::new();
	let default_cs = if text_only {
		DefaultDeviceCs::none()
	} else {
		DefaultDeviceCs::from_resources(resources, xref)
	};

	let mut path = PathBuilder::new();
	let mut current_point: Option<Vec2> = None;
	let mut subpath_start: Option<Vec2> = None;
	let mut pending_clip: Option<FillRule> = None;

	let mut text_matrix = Affine2::IDENTITY;
	let mut text_line_matrix = Affine2::IDENTITY;

	let scope_id = resources.map_or(0usize, |d| std::ptr::from_ref(d) as usize);

	for token in tokens {
		match token {
			ContentToken::Object(obj) => {
				operands.push(obj);
			},
			ContentToken::InlineImage { dict, data } => {
				if !text_only && let Ok(img) = decode_inline_image(&dict, &data, resources, xref) {
					ops.push(Op::Image(Arc::new(img)));
				}
				operands.clear();
			},
			ContentToken::Operator(op) => {
				match op.as_str() {
					// ---- Graphics state stack & parameters ----
					"q" => {
						if stack.len() < MAX_GSTATE_STACK {
							stack.push(state.clone());
							if !text_only {
								ops.push(Op::Save);
							}
						}
					},
					"Q" => {
						if let Some(prev) = stack.pop() {
							state = prev;
							if !text_only {
								ops.push(Op::Restore);
							}
						}
					},
					"cm" => {
						if let Some([a, b, c, d, e, f]) = take_f32s::<6>(&operands) {
							let m = Affine2::from_cols_array(&[a, b, c, d, e, f]);
							state.ctm *= m;
							if !text_only {
								ops.push(Op::Transform(m));
							}
						}
					},
					"w" if !text_only => {
						if let Some(lw) = last_f32(&operands) {
							let lw = lw.max(0.0);
							state.line_width = lw;
							ops.push(Op::SetLineWidth(lw));
						}
					},
					"J" if !text_only => {
						if let Some(code) = last_i64(&operands) {
							let cap = match code {
								1 => LineCap::Round,
								2 => LineCap::Square,
								_ => LineCap::Butt,
							};
							state.line_cap = cap;
							ops.push(Op::SetLineCap(cap));
						}
					},
					"j" if !text_only => {
						if let Some(code) = last_i64(&operands) {
							let join = match code {
								1 => LineJoin::Round,
								2 => LineJoin::Bevel,
								_ => LineJoin::Miter,
							};
							state.line_join = join;
							ops.push(Op::SetLineJoin(join));
						}
					},
					"M" if !text_only => {
						if let Some(ml) = last_f32(&operands) {
							let ml = ml.max(1.0);
							state.miter_limit = ml;
							ops.push(Op::SetMiterLimit(ml));
						}
					},
					"d" if !text_only => {
						if operands.len() >= 2
							&& let Some(arr) = operands[operands.len() - 2].as_array()
							&& let Some(phase) = operands[operands.len() - 1].as_f32()
						{
							let dashes: Vec<f32> = arr
								.iter()
								.filter_map(Object::as_f32)
								.map(|v| v.max(0.0))
								.collect();
							let arc: Arc<[f32]> = Arc::from(dashes);
							state.dash_array = Arc::clone(&arc);
							state.dash_phase = phase;
							ops.push(Op::SetDash { array: arc, phase });
						}
					},
					"ri" if !text_only => {
						if let Some(name) = last_name(&operands) {
							state.intent = RenderingIntent::from_name(name);
						}
					},
					"i" if !text_only => {
						if let Some(fl) = last_f32(&operands) {
							state.flatness = fl.clamp(0.0, 100.0);
						}
					},
					"gs" => {
						if let Some(name) = last_name(&operands) {
							apply_ext_gstate(
								name,
								resources,
								xref,
								depth,
								mode,
								&mut state,
								font_cache,
								shared_images,
								work,
								ops,
							);
						}
					},

					// ---- Path construction ----
					"m" if !text_only => {
						if let Some([x, y]) = take_f32s::<2>(&operands) {
							let p = Vec2::new(x, y);
							path.move_to(p);
							current_point = Some(p);
							subpath_start = Some(p);
						}
					},
					"l" if !text_only => {
						if let Some([x, y]) = take_f32s::<2>(&operands) {
							let p = Vec2::new(x, y);
							if current_point.is_none() {
								path.move_to(p);
								subpath_start = Some(p);
							} else {
								path.line_to(p);
							}
							current_point = Some(p);
						}
					},
					"c" if !text_only => {
						if let Some([x1, y1, x2, y2, x3, y3]) = take_f32s::<6>(&operands) {
							let p3 = Vec2::new(x3, y3);
							path.cubic_to(Vec2::new(x1, y1), Vec2::new(x2, y2), p3);
							current_point = Some(p3);
						}
					},
					"v" if !text_only => {
						if let Some([x2, y2, x3, y3]) = take_f32s::<4>(&operands) {
							let c2 = Vec2::new(x2, y2);
							let p3 = Vec2::new(x3, y3);
							let c1 = current_point.unwrap_or(c2);
							path.cubic_to(c1, c2, p3);
							current_point = Some(p3);
						}
					},
					"y" if !text_only => {
						if let Some([x1, y1, x3, y3]) = take_f32s::<4>(&operands) {
							let c1 = Vec2::new(x1, y1);
							let p3 = Vec2::new(x3, y3);
							path.cubic_to(c1, p3, p3);
							current_point = Some(p3);
						}
					},
					"h" if !text_only => {
						path.close();
						current_point = subpath_start;
					},
					"re" if !text_only => {
						if let Some([x, y, w, h]) = take_f32s::<4>(&operands) {
							let p0 = Vec2::new(x, y);
							path.move_to(p0);
							path.line_to(Vec2::new(x + w, y));
							path.line_to(Vec2::new(x + w, y + h));
							path.line_to(Vec2::new(x, y + h));
							path.close();
							current_point = Some(p0);
							subpath_start = Some(p0);
						}
					},

					// ---- Clipping ----
					"W" if !text_only => pending_clip = Some(FillRule::NonZero),
					"W*" if !text_only => pending_clip = Some(FillRule::EvenOdd),

					// ---- Path painting & ending ----
					"S" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						false,
						None,
						true,
						ops,
					),
					"s" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						true,
						None,
						true,
						ops,
					),
					"f" | "F" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						false,
						Some(FillRule::NonZero),
						false,
						ops,
					),
					"f*" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						false,
						Some(FillRule::EvenOdd),
						false,
						ops,
					),
					"B" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						false,
						Some(FillRule::NonZero),
						true,
						ops,
					),
					"B*" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						false,
						Some(FillRule::EvenOdd),
						true,
						ops,
					),
					"b" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						true,
						Some(FillRule::NonZero),
						true,
						ops,
					),
					"b*" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						true,
						Some(FillRule::EvenOdd),
						true,
						ops,
					),
					"n" if !text_only => finish_path(
						&mut path,
						&mut current_point,
						&mut subpath_start,
						&mut pending_clip,
						false,
						None,
						false,
						ops,
					),

					// ---- Colors & color spaces ----
					"G" if !text_only => {
						if let Some(g) = last_f32(&operands) {
							let g = g.clamp(0.0, 1.0);
							let (cs, rgba) = if let Some(ref def) = default_cs.gray {
								(def.clone(), def.to_rgba(&[g]))
							} else {
								(ColorSpace::DeviceGray, Rgba::new(g, g, g, 1.0))
							};
							state.stroke_cs = cs;
							let paint = PdfPaint::Solid(rgba);
							state.stroke_paint = paint.clone();
							ops.push(Op::SetStrokePaint(paint));
						}
					},
					"g" if !text_only => {
						if let Some(g) = last_f32(&operands) {
							let g = g.clamp(0.0, 1.0);
							let (cs, rgba) = if let Some(ref def) = default_cs.gray {
								(def.clone(), def.to_rgba(&[g]))
							} else {
								(ColorSpace::DeviceGray, Rgba::new(g, g, g, 1.0))
							};
							state.fill_cs = cs;
							let paint = PdfPaint::Solid(rgba);
							state.fill_paint = paint.clone();
							ops.push(Op::SetFillPaint(paint));
						}
					},
					"RG" if !text_only => {
						if let Some([r, g, b]) = take_f32s::<3>(&operands) {
							let (r, g, b) = (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
							let (cs, rgba) = if let Some(ref def) = default_cs.rgb {
								(def.clone(), def.to_rgba(&[r, g, b]))
							} else {
								(ColorSpace::DeviceRgb, Rgba::new(r, g, b, 1.0))
							};
							state.stroke_cs = cs;
							let paint = PdfPaint::Solid(rgba);
							state.stroke_paint = paint.clone();
							ops.push(Op::SetStrokePaint(paint));
						}
					},
					"rg" if !text_only => {
						if let Some([r, g, b]) = take_f32s::<3>(&operands) {
							let (r, g, b) = (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
							let (cs, rgba) = if let Some(ref def) = default_cs.rgb {
								(def.clone(), def.to_rgba(&[r, g, b]))
							} else {
								(ColorSpace::DeviceRgb, Rgba::new(r, g, b, 1.0))
							};
							state.fill_cs = cs;
							let paint = PdfPaint::Solid(rgba);
							state.fill_paint = paint.clone();
							ops.push(Op::SetFillPaint(paint));
						}
					},
					"K" if !text_only => {
						if let Some([c, m, y, k]) = take_f32s::<4>(&operands) {
							let (cs, rgba) = if let Some(ref def) = default_cs.cmyk {
								(def.clone(), def.to_rgba(&[c, m, y, k]))
							} else {
								let cs = ColorSpace::DeviceCmyk;
								let rgba = cs.to_rgba(&[c, m, y, k]);
								(cs, rgba)
							};
							state.stroke_cs = cs;
							let paint = PdfPaint::Solid(rgba);
							state.stroke_paint = paint.clone();
							ops.push(Op::SetStrokePaint(paint));
						}
					},
					"k" if !text_only => {
						if let Some([c, m, y, k]) = take_f32s::<4>(&operands) {
							let (cs, rgba) = if let Some(ref def) = default_cs.cmyk {
								(def.clone(), def.to_rgba(&[c, m, y, k]))
							} else {
								let cs = ColorSpace::DeviceCmyk;
								let rgba = cs.to_rgba(&[c, m, y, k]);
								(cs, rgba)
							};
							state.fill_cs = cs;
							let paint = PdfPaint::Solid(rgba);
							state.fill_paint = paint.clone();
							ops.push(Op::SetFillPaint(paint));
						}
					},
					"CS" if !text_only => {
						if let Some(cs_obj) = operands.last()
							&& let Ok(cs) = resolve_color_space(cs_obj, resources, &default_cs, xref)
						{
							if !cs.is_pattern() {
								let def = cs.default_color();
								let paint = PdfPaint::Solid(cs.to_rgba(&def));
								state.stroke_paint = paint.clone();
								ops.push(Op::SetStrokePaint(paint));
							}
							state.stroke_cs = cs;
						}
					},
					"cs" if !text_only => {
						if let Some(cs_obj) = operands.last()
							&& let Ok(cs) = resolve_color_space(cs_obj, resources, &default_cs, xref)
						{
							if !cs.is_pattern() {
								let def = cs.default_color();
								let paint = PdfPaint::Solid(cs.to_rgba(&def));
								state.fill_paint = paint.clone();
								ops.push(Op::SetFillPaint(paint));
							}
							state.fill_cs = cs;
						}
					},
					"SC" | "SCN" if !text_only => {
						if let Some(paint) = resolve_scn_paint(
							&operands,
							&state.stroke_cs,
							resources,
							xref,
							depth,
							font_cache,
							shared_images,
							work,
						) {
							state.stroke_paint = paint.clone();
							ops.push(Op::SetStrokePaint(paint));
						}
					},
					"sc" | "scn" if !text_only => {
						if let Some(paint) = resolve_scn_paint(
							&operands,
							&state.fill_cs,
							resources,
							xref,
							depth,
							font_cache,
							shared_images,
							work,
						) {
							state.fill_paint = paint.clone();
							ops.push(Op::SetFillPaint(paint));
						}
					},

					// ---- Shading ----
					"sh" if !text_only => {
						if let Some(name) = last_name(&operands)
							&& let Some(sh_obj) = lookup_resource(resources, "Shading", name, xref)
							&& let Ok(shading) = Shading::parse(&sh_obj, resources, xref)
						{
							ops.push(Op::Shading(Arc::new(shading)));
						}
					},

					// ---- XObjects ----
					"Do" => {
						if let Some(name) = last_name(&operands) {
							execute_xobject(
								name,
								resources,
								xref,
								state.ctm,
								depth,
								mode,
								collect_text,
								font_cache,
								shared_images,
								work,
								ops,
								text_runs,
							);
						}
					},

					// ---- Text object & state ----
					"BT" => {
						text_matrix = Affine2::IDENTITY;
						text_line_matrix = Affine2::IDENTITY;
					},
					"ET" => {},
					"Tc" => {
						if let Some(v) = last_f32(&operands) {
							state.char_space = v;
						}
					},
					"Tw" => {
						if let Some(v) = last_f32(&operands) {
							state.word_space = v;
						}
					},
					"Tz" => {
						if let Some(v) = last_f32(&operands) {
							state.h_scale = v * 0.01;
						}
					},
					"TL" => {
						if let Some(v) = last_f32(&operands) {
							state.leading = v;
						}
					},
					"Tf" => {
						if operands.len() >= 2
							&& let Some(name) = operands[operands.len() - 2].as_name()
							&& let Some(size) = operands[operands.len() - 1].as_f32()
						{
							state.font_size = size;
							state.font_name = Arc::from(name);
							state.font = resolve_font(name, scope_id, resources, xref, font_cache);
							if let Some(f) = &state.font
								&& !f.name().is_empty()
							{
								state.font_name = Arc::from(f.name());
							}
						}
					},
					"Tr" => {
						if let Some(mode) = last_i64(&operands) {
							state.render_mode = TextRenderingMode::from_i64(mode);
						}
					},
					"Ts" => {
						if let Some(v) = last_f32(&operands) {
							state.rise = v;
						}
					},

					// ---- Text positioning ----
					"Td" => {
						if let Some([tx, ty]) = take_f32s::<2>(&operands) {
							text_line_matrix *= Affine2::from_translation(Vec2::new(tx, ty));
							text_matrix = text_line_matrix;
						}
					},
					"TD" => {
						if let Some([tx, ty]) = take_f32s::<2>(&operands) {
							state.leading = -ty;
							text_line_matrix *= Affine2::from_translation(Vec2::new(tx, ty));
							text_matrix = text_line_matrix;
						}
					},
					"Tm" => {
						if let Some([a, b, c, d, e, f]) = take_f32s::<6>(&operands) {
							let m = Affine2::from_cols_array(&[a, b, c, d, e, f]);
							text_matrix = m;
							text_line_matrix = m;
						}
					},
					"T*" => {
						text_line_matrix *= Affine2::from_translation(Vec2::new(0.0, -state.leading));
						text_matrix = text_line_matrix;
					},

					// ---- Text showing ----
					"Tj" => {
						if let Some(bytes) = operands.last().and_then(Object::as_bytes) {
							let mut glyphs = Vec::new();
							show_text_bytes(
								bytes,
								&state,
								&mut text_matrix,
								resources,
								xref,
								depth,
								mode,
								collect_text,
								font_cache,
								shared_images,
								work,
								&mut glyphs,
								text_runs,
							);
							if !text_only && !glyphs.is_empty() {
								ops.push(Op::ShowGlyphs {
									glyphs: Arc::from(glyphs),
									mode:   state.render_mode,
								});
							}
						}
					},
					"'" => {
						text_line_matrix *= Affine2::from_translation(Vec2::new(0.0, -state.leading));
						text_matrix = text_line_matrix;
						if let Some(bytes) = operands.last().and_then(Object::as_bytes) {
							let mut glyphs = Vec::new();
							show_text_bytes(
								bytes,
								&state,
								&mut text_matrix,
								resources,
								xref,
								depth,
								mode,
								collect_text,
								font_cache,
								shared_images,
								work,
								&mut glyphs,
								text_runs,
							);
							if !text_only && !glyphs.is_empty() {
								ops.push(Op::ShowGlyphs {
									glyphs: Arc::from(glyphs),
									mode:   state.render_mode,
								});
							}
						}
					},
					"\"" => {
						if operands.len() >= 3
							&& let Some(aw) = operands[operands.len() - 3].as_f32()
							&& let Some(ac) = operands[operands.len() - 2].as_f32()
							&& let Some(bytes) = operands[operands.len() - 1].as_bytes()
						{
							state.word_space = aw;
							state.char_space = ac;
							text_line_matrix *= Affine2::from_translation(Vec2::new(0.0, -state.leading));
							text_matrix = text_line_matrix;
							let mut glyphs = Vec::new();
							show_text_bytes(
								bytes,
								&state,
								&mut text_matrix,
								resources,
								xref,
								depth,
								mode,
								collect_text,
								font_cache,
								shared_images,
								work,
								&mut glyphs,
								text_runs,
							);
							if !text_only && !glyphs.is_empty() {
								ops.push(Op::ShowGlyphs {
									glyphs: Arc::from(glyphs),
									mode:   state.render_mode,
								});
							}
						}
					},
					"TJ" => {
						if let Some(arr) = operands.last().and_then(Object::as_array) {
							let mut glyphs = Vec::new();
							let is_vertical = state.font.as_ref().is_some_and(|f| f.is_vertical());
							for elem in arr {
								match elem {
									Object::String(bytes) => {
										show_text_bytes(
											bytes,
											&state,
											&mut text_matrix,
											resources,
											xref,
											depth,
											mode,
											collect_text,
											font_cache,
											shared_images,
											work,
											&mut glyphs,
											text_runs,
										);
									},
									num => {
										if let Some(adj) = num.as_f32() {
											if is_vertical {
												let ty = -adj * 0.001 * state.font_size;
												text_matrix *= Affine2::from_translation(Vec2::new(0.0, ty));
											} else {
												let tx = -adj * 0.001 * state.font_size * state.h_scale;
												text_matrix *= Affine2::from_translation(Vec2::new(tx, 0.0));
											}
										}
									},
								}
							}
							if !text_only && !glyphs.is_empty() {
								ops.push(Op::ShowGlyphs {
									glyphs: Arc::from(glyphs),
									mode:   state.render_mode,
								});
							}
						}
					},

					// ---- Marked content ----
					"BMC" if !text_only => {
						if let Some(tag) = last_name(&operands) {
							ops.push(Op::BeginMarkedContent(Arc::from(tag)));
						}
					},
					"BDC" if !text_only => {
						if operands.len() >= 2
							&& let Some(tag) = operands[operands.len() - 2].as_name()
						{
							ops.push(Op::BeginMarkedContent(Arc::from(tag)));
						}
					},
					"EMC" if !text_only => {
						ops.push(Op::EndMarkedContent);
					},

					// Type 3 glyph metrics (`d0`, `d1`), compatibility (`BX`/`EX`),
					// marked-content points (`MP`/`DP`), etc.
					_ => {},
				}
				operands.clear();
			},
		}
	}

	// Balance any unclosed `q` saves left by malformed streams.
	if !text_only {
		for _ in 0..stack.len() {
			ops.push(Op::Restore);
		}
	}
}

#[expect(clippy::too_many_arguments, reason = "path-ending helper")]
fn finish_path(
	path: &mut PathBuilder,
	current_point: &mut Option<Vec2>,
	subpath_start: &mut Option<Vec2>,
	pending_clip: &mut Option<FillRule>,
	close_first: bool,
	fill: Option<FillRule>,
	stroke: bool,
	ops: &mut OperatorList,
) {
	if close_first && !path.segs.is_empty() {
		path.close();
	}
	if let Some(built) = path.finish() {
		if fill.is_some() || stroke {
			ops.push(Op::DrawPath { path: built.clone(), fill, stroke });
		}
		if let Some(rule) = pending_clip.take() {
			ops.push(Op::ClipPath { path: built, rule });
		}
	} else {
		*pending_clip = None;
	}
	path.clear();
	*current_point = None;
	*subpath_start = None;
}

fn resolve_color_space(
	obj: &Object,
	resources: Option<&Dict>,
	default_cs: &DefaultDeviceCs,
	xref: &XRef,
) -> Result<ColorSpace> {
	if let Some(name) = obj.as_name() {
		match name {
			"DeviceGray" | "G" => {
				return Ok(default_cs.gray.clone().unwrap_or(ColorSpace::DeviceGray));
			},
			"DeviceRGB" | "RGB" => {
				return Ok(default_cs.rgb.clone().unwrap_or(ColorSpace::DeviceRgb));
			},
			"DeviceCMYK" | "CMYK" => {
				return Ok(default_cs.cmyk.clone().unwrap_or(ColorSpace::DeviceCmyk));
			},
			_ => {},
		}
		if let Some(found) = lookup_resource(resources, "ColorSpace", name, xref) {
			return ColorSpace::parse(&found, resources, xref);
		}
	}
	ColorSpace::parse(obj, resources, xref)
}

#[expect(
	clippy::too_many_arguments,
	reason = "pattern paint compilation needs interpreter context"
)]
fn resolve_scn_paint(
	operands: &[Object],
	cs: &ColorSpace,
	resources: Option<&Dict>,
	xref: &XRef,
	depth: usize,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
) -> Option<PdfPaint> {
	if cs.is_pattern() {
		let pat_name = operands.last()?.as_name()?;
		let pat_obj = lookup_resource(resources, "Pattern", pat_name, xref)?;
		let obj_ref = pat_obj.as_ref();
		let resolved = xref.resolve(&pat_obj).ok()?;

		let base_color = if operands.len() > 1
			&& let Some(base_cs) = cs.pattern_base()
		{
			let comps: Vec<f32> = operands[..operands.len() - 1]
				.iter()
				.filter_map(Object::as_f32)
				.collect();
			if comps.len() >= base_cs.num_components() {
				Some(base_cs.to_rgba(&comps))
			} else {
				None
			}
		} else {
			None
		};

		let pat_dict = resolved.as_dict()?;
		let pat_type = pat_dict.get_i64("PatternType").unwrap_or(1);

		if pat_type == 2 {
			let shading = Shading::parse(&resolved, resources, xref).ok()?;
			return Some(PdfPaint::Shading(Arc::new(shading)));
		}

		// Type 1 tiling pattern.
		let stream = resolved.as_stream()?;
		if !work.can_enter_form(obj_ref) {
			return None;
		}
		work.form_calls += 1;
		let bytes = xref.resolve_stream_bytes(stream, obj_ref).ok()?;
		work.form_bytes = work.form_bytes.saturating_add(bytes.len());
		let colored = pat_dict.get_i64("PaintType").unwrap_or(1) == 1;
		let bbox = pat_dict
			.get("BBox")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| object_to_rect(&o))
			.unwrap_or(Rect::new(0.0, 0.0, 1.0, 1.0));
		let x_step = pat_dict.get_f32("XStep").unwrap_or(bbox.w).abs().max(1e-4);
		let y_step = pat_dict.get_f32("YStep").unwrap_or(bbox.h).abs().max(1e-4);
		let matrix = pat_dict
			.get("Matrix")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| object_to_matrix(&o))
			.unwrap_or(Affine2::IDENTITY);
		let pat_resources = pat_dict
			.get("Resources")
			.and_then(|o| xref.resolve_dict(o).ok().flatten());

		let mut pat_ops = OperatorList::new();
		let mut ignored_text = RawText::default();
		work.active_forms.push(obj_ref);
		interpret_inner(
			&bytes,
			pat_resources.as_ref().or(resources),
			xref,
			Affine2::IDENTITY,
			depth + 1,
			InterpretMode::Full,
			false,
			font_cache,
			shared_images,
			work,
			&mut pat_ops,
			&mut ignored_text,
		);
		work.active_forms.pop();

		return Some(PdfPaint::Tiling(Arc::new(TilingPattern {
			colored,
			bbox,
			x_step,
			y_step,
			matrix,
			ops: Arc::new(pat_ops),
			color: if colored { None } else { base_color },
		})));
	}

	let comps: Vec<f32> = operands.iter().filter_map(Object::as_f32).collect();
	if comps.is_empty() {
		return None;
	}
	Some(PdfPaint::Solid(cs.to_rgba(&comps)))
}

#[expect(clippy::too_many_arguments, reason = "ExtGState application needs interpreter context")]
fn apply_ext_gstate(
	name: &str,
	resources: Option<&Dict>,
	xref: &XRef,
	depth: usize,
	mode: InterpretMode,
	state: &mut GraphicsState,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
	ops: &mut OperatorList,
) {
	let Some(gs_obj) = lookup_resource(resources, "ExtGState", name, xref) else {
		return;
	};
	let Ok(resolved) = xref.resolve(&gs_obj) else {
		return;
	};
	let Some(dict) = resolved.as_dict() else {
		return;
	};

	if let Some(font_obj) = dict.get("Font")
		&& let Ok(Some(font_arr)) = xref.resolve_array(font_obj)
		&& font_arr.len() >= 2
		&& let Some(size) = font_arr[1].as_f32()
	{
		let f_ref = font_arr[0].as_ref();
		if let Ok(Some(f_dict)) = xref.resolve_dict(&font_arr[0]) {
			let font = load_font_cached(f_ref, &f_dict, 0, "", xref, font_cache);
			state.font_size = size;
			if let Some(f) = font {
				state.font_name = Arc::from(f.name());
				state.font = Some(f);
			}
		}
	}

	if mode == InterpretMode::TextOnly {
		return;
	}

	if let Some(lw) = dict.get_f32("LW") {
		let lw = lw.max(0.0);
		state.line_width = lw;
		ops.push(Op::SetLineWidth(lw));
	}
	if let Some(lc) = dict.get_i64("LC") {
		let cap = match lc {
			1 => LineCap::Round,
			2 => LineCap::Square,
			_ => LineCap::Butt,
		};
		state.line_cap = cap;
		ops.push(Op::SetLineCap(cap));
	}
	if let Some(lj) = dict.get_i64("LJ") {
		let join = match lj {
			1 => LineJoin::Round,
			2 => LineJoin::Bevel,
			_ => LineJoin::Miter,
		};
		state.line_join = join;
		ops.push(Op::SetLineJoin(join));
	}
	if let Some(ml) = dict.get_f32("ML") {
		let ml = ml.max(1.0);
		state.miter_limit = ml;
		ops.push(Op::SetMiterLimit(ml));
	}
	if let Some(d_obj) = dict.get("D")
		&& let Ok(Some(d_arr)) = xref.resolve_array(d_obj)
		&& d_arr.len() >= 2
		&& let Ok(Some(dash_objs)) = xref.resolve_array(&d_arr[0])
		&& let Some(phase) = d_arr[1].as_f32()
	{
		let dashes: Arc<[f32]> = Arc::from(
			dash_objs
				.iter()
				.filter_map(Object::as_f32)
				.map(|v| v.max(0.0))
				.collect::<Vec<_>>(),
		);
		state.dash_array = Arc::clone(&dashes);
		state.dash_phase = phase;
		ops.push(Op::SetDash { array: dashes, phase });
	}
	if let Some(ri) = dict.get_name("RI") {
		state.intent = RenderingIntent::from_name(ri);
	}
	if let Some(fl) = dict.get_f32("FL") {
		state.flatness = fl.clamp(0.0, 100.0);
	}
	if let Some(ca_stroke) = dict.get_f32("CA") {
		let a = ca_stroke.clamp(0.0, 1.0);
		state.stroke_alpha = a;
		ops.push(Op::SetStrokeAlpha(a));
	}
	if let Some(ca_fill) = dict.get_f32("ca") {
		let a = ca_fill.clamp(0.0, 1.0);
		state.fill_alpha = a;
		ops.push(Op::SetFillAlpha(a));
	}
	if let Some(bm_obj) = dict.get("BM")
		&& let Ok(resolved) = xref.resolve(bm_obj)
	{
		let mode = match resolved.as_ref() {
			Object::Name(n) => Some(PdfBlendMode::from_name(n)),
			Object::Array(arr) => arr
				.iter()
				.find_map(|o| o.as_name().map(PdfBlendMode::from_name)),
			_ => None,
		};
		if let Some(m) = mode {
			state.blend_mode = m;
			ops.push(Op::SetBlendMode(m));
		}
	}
	if let Some(smask_obj) = dict.get("SMask")
		&& let Ok(resolved) = xref.resolve(smask_obj)
	{
		match resolved.as_ref() {
			Object::Name(n) if n.as_ref() == "None" => {
				ops.push(Op::SetSoftMask(None));
			},
			Object::Dict(sm_dict) => {
				if let Some(sm) =
					compile_soft_mask(sm_dict, resources, xref, depth, font_cache, shared_images, work)
				{
					ops.push(Op::SetSoftMask(Some(Arc::new(sm))));
				}
			},
			_ => {},
		}
	}
}

fn compile_soft_mask(
	sm_dict: &Dict,
	resources: Option<&Dict>,
	xref: &XRef,
	depth: usize,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
) -> Option<SoftMask> {
	let luminosity = sm_dict.get_name("S") == Some("Luminosity");
	let g_obj = sm_dict.get("G")?;
	let g_ref = g_obj.as_ref();
	let g_resolved = xref.resolve(g_obj).ok()?;
	let stream = g_resolved.as_stream()?;
	if !work.can_enter_form(g_ref) {
		return None;
	}
	work.form_calls += 1;
	let bytes = xref.resolve_stream_bytes(stream, g_ref).ok()?;
	work.form_bytes = work.form_bytes.saturating_add(bytes.len());

	let bbox = stream
		.dict
		.get("BBox")
		.and_then(|o| xref.resolve(o).ok())
		.and_then(|o| object_to_rect(&o))
		.unwrap_or(Rect::ZERO);
	let form_resources = stream
		.dict
		.get("Resources")
		.and_then(|o| xref.resolve_dict(o).ok().flatten());
	let backdrop = sm_dict
		.get("BC")
		.and_then(|o| xref.resolve_array(o).ok().flatten())
		.and_then(|arr| match arr.len() {
			1 => {
				let g = arr[0].as_f32()?.clamp(0.0, 1.0);
				Some(Rgba::new(g, g, g, 1.0))
			},
			3 => Some(Rgba::new(
				arr[0].as_f32()?.clamp(0.0, 1.0),
				arr[1].as_f32()?.clamp(0.0, 1.0),
				arr[2].as_f32()?.clamp(0.0, 1.0),
				1.0,
			)),
			_ => None,
		});

	let mut mask_ops = OperatorList::new();
	let mut ignored_text = RawText::default();
	work.active_forms.push(g_ref);
	interpret_inner(
		&bytes,
		form_resources.as_ref().or(resources),
		xref,
		Affine2::IDENTITY,
		depth + 1,
		InterpretMode::Full,
		false,
		font_cache,
		shared_images,
		work,
		&mut mask_ops,
		&mut ignored_text,
	);
	work.active_forms.pop();

	Some(SoftMask { luminosity, bbox, backdrop, ops: Arc::new(mask_ops) })
}

fn is_cacheable_image_dict(dict: &Dict) -> bool {
	let cs = dict.get("ColorSpace").or_else(|| dict.get("CS"));
	if let Some(Object::Name(name)) = cs {
		return matches!(
			name.as_ref(),
			"DeviceGray" | "DeviceRGB" | "DeviceCMYK" | "G" | "RGB" | "CMYK"
		);
	}
	true
}

#[expect(clippy::too_many_arguments, reason = "XObject execution carries interpreter state")]
fn execute_xobject(
	name: &str,
	resources: Option<&Dict>,
	xref: &XRef,
	ctm: Affine2,
	depth: usize,
	mode: InterpretMode,
	collect_text: bool,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
	ops: &mut OperatorList,
	text_runs: &mut RawText,
) {
	let Some(xobj_entry) = lookup_resource(resources, "XObject", name, xref) else {
		return;
	};
	let obj_ref = xobj_entry.as_ref();
	let Ok(resolved) = xref.resolve(&xobj_entry) else {
		return;
	};
	let Some(stream) = resolved.as_stream() else {
		return;
	};

	match stream.dict.get_name("Subtype") {
		Some("Image") => {
			if mode == InterpretMode::TextOnly {
				return;
			}
			let cacheable = obj_ref.filter(|_| is_cacheable_image_dict(&stream.dict));
			if let (Some(r), Some(cache)) = (cacheable, shared_images)
				&& let Some(cached) = cache.get(r)
			{
				ops.push(Op::Image(cached));
				return;
			}
			if let Ok(img) = decode_image_xobject(stream, obj_ref, resources, xref, None) {
				let arc = Arc::new(img);
				let arc = if let (Some(r), Some(cache)) = (cacheable, shared_images) {
					cache.insert(r, arc)
				} else {
					arc
				};
				ops.push(Op::Image(arc));
			}
		},
		Some("Form") => {
			if depth >= MAX_RECURSION_DEPTH || !work.can_enter_form(obj_ref) {
				return;
			}
			work.form_calls += 1;
			let Ok(bytes) = xref.resolve_stream_bytes(stream, obj_ref) else {
				return;
			};
			// Even cached streams have to be tokenized again for each call.
			work.form_bytes = work.form_bytes.saturating_add(bytes.len());
			work.active_forms.push(obj_ref);
			let matrix = stream
				.dict
				.get("Matrix")
				.and_then(|o| xref.resolve(o).ok())
				.and_then(|o| object_to_matrix(&o))
				.unwrap_or(Affine2::IDENTITY);
			let form_resources = stream
				.dict
				.get("Resources")
				.and_then(|o| xref.resolve_dict(o).ok().flatten());

			if mode == InterpretMode::Full {
				let bbox = stream
					.dict
					.get("BBox")
					.and_then(|o| xref.resolve(o).ok())
					.and_then(|o| object_to_rect(&o));
				let (isolated, knockout) = stream
					.dict
					.get("Group")
					.and_then(|o| xref.resolve_dict(o).ok().flatten())
					.map_or((false, false), |g| {
						(g.get_bool("I").unwrap_or(false), g.get_bool("K").unwrap_or(false))
					});
				ops.push(Op::BeginGroup { bbox, matrix, isolated, knockout });
			}

			let child_ctm = ctm * matrix;
			interpret_inner(
				&bytes,
				form_resources.as_ref().or(resources),
				xref,
				child_ctm,
				depth + 1,
				mode,
				collect_text,
				font_cache,
				shared_images,
				work,
				ops,
				text_runs,
			);
			if mode == InterpretMode::Full {
				ops.push(Op::EndGroup);
			}
			work.active_forms.pop();
		},
		_ => {},
	}
}

fn resolve_font(
	name: &str,
	scope_id: usize,
	resources: Option<&Dict>,
	xref: &XRef,
	font_cache: &mut FontCache<'_>,
) -> Option<Arc<PdfFont>> {
	let font_entry = lookup_resource(resources, "Font", name, xref)?;
	let obj_ref = font_entry.as_ref();
	if let Some(r) = obj_ref {
		if let Some(cached) = font_cache.by_key.get(&FontCacheKey::Ref(r)) {
			return Some(Arc::clone(cached));
		}
		if let Some(shared) = font_cache.shared
			&& let Some(cached) = shared.get(r)
		{
			font_cache
				.by_key
				.insert(FontCacheKey::Ref(r), Arc::clone(&cached));
			return Some(cached);
		}
	}
	let name_key = FontCacheKey::Named(scope_id, Arc::from(name));
	if let Some(cached) = font_cache.by_key.get(&name_key) {
		return Some(Arc::clone(cached));
	}
	let resolved = xref.resolve(&font_entry).ok()?;
	let font_dict = resolved.as_dict()?;
	load_font_cached(obj_ref, font_dict, scope_id, name, xref, font_cache)
}

fn load_font_cached(
	obj_ref: Option<ObjRef>,
	font_dict: &Dict,
	scope_id: usize,
	name: &str,
	xref: &XRef,
	font_cache: &mut FontCache<'_>,
) -> Option<Arc<PdfFont>> {
	if let Some(r) = obj_ref {
		if let Some(cached) = font_cache.by_key.get(&FontCacheKey::Ref(r)) {
			return Some(Arc::clone(cached));
		}
		if let Some(shared) = font_cache.shared
			&& let Some(cached) = shared.get(r)
		{
			font_cache
				.by_key
				.insert(FontCacheKey::Ref(r), Arc::clone(&cached));
			return Some(cached);
		}
	}
	let mut parsed = PdfFont::parse(font_dict, xref).ok()?;
	if let Some(r) = obj_ref {
		if let Some(shared) = font_cache.shared {
			parsed = shared.insert(r, parsed);
		}
		font_cache
			.by_key
			.insert(FontCacheKey::Ref(r), Arc::clone(&parsed));
	}
	if !name.is_empty() {
		font_cache
			.by_key
			.insert(FontCacheKey::Named(scope_id, Arc::from(name)), Arc::clone(&parsed));
	}
	Some(parsed)
}

#[expect(
	clippy::too_many_arguments,
	reason = "text rendering updates text_matrix and emits glyphs/runs"
)]
fn show_text_bytes(
	bytes: &[u8],
	state: &GraphicsState,
	text_matrix: &mut Affine2,
	resources: Option<&Dict>,
	xref: &XRef,
	depth: usize,
	mode: InterpretMode,
	collect_text: bool,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
	glyphs_out: &mut Vec<PositionedGlyph>,
	text_runs: &mut RawText,
) {
	let decoded: Vec<DecodedChar> = match &state.font {
		Some(font) => font.decode_string(bytes),
		None => bytes
			.iter()
			.map(|&b| DecodedChar {
				code:     u32::from(b),
				unicode:  (b as char).to_string(),
				width_em: 0.5,
				glyph_id: 0,
				is_space: b == b' ',
			})
			.collect(),
	};

	if decoded.is_empty() {
		return;
	}

	let text_only = mode == InterpretMode::TextOnly;
	let is_vertical = state.font.as_ref().is_some_and(|f| f.is_vertical());
	let is_type3 = !text_only && state.font.as_ref().is_some_and(|f| f.is_type3());
	let fallback = state
		.font
		.as_ref()
		.map_or_else(FallbackFont::default, |f| f.fallback());

	let (ascent, descent) = match &state.font {
		Some(f) => normalize_ascent_descent(f.ascent(), f.descent()),
		None => (0.85, -0.2),
	};

	let glyph_local = Affine2::from_cols_array(&[
		state.font_size * state.h_scale,
		0.0,
		0.0,
		state.font_size,
		0.0,
		state.rise,
	]);

	let start_trm = state.ctm * (*text_matrix * glyph_local);
	let baseline_start = start_trm.transform_point2(Vec2::ZERO);
	let mut run_chars: Vec<TextChar> = Vec::new();

	for ch in decoded {
		let trm = *text_matrix * glyph_local;
		let ws = if ch.is_space { state.word_space } else { 0.0 };
		let advance = if is_vertical {
			ch.width_em * state.font_size + state.char_space + ws
		} else {
			(ch.width_em * state.font_size + state.char_space + ws) * state.h_scale
		};

		if !text_only {
			let (glyph_transform, outline, type3_ops) = if is_type3 && let Some(font) = &state.font {
				let proc_ops = compile_type3_glyph(
					font,
					ch.code,
					resources,
					xref,
					depth,
					font_cache,
					shared_images,
					work,
				);
				(trm * font.font_matrix(), None, proc_ops)
			} else {
				let outline = state
					.font
					.as_ref()
					.and_then(|f| f.glyph_outline(ch.code, ch.glyph_id));
				(trm, outline, None)
			};

			glyphs_out.push(PositionedGlyph {
				code: ch.code,
				unicode: ch.unicode.clone(),
				glyph_id: ch.glyph_id,
				advance,
				transform: glyph_transform,
				outline,
				type3_ops,
				fallback,
				font_size: state.font_size,
			});
		}

		if collect_text && ch.unicode.is_empty() {
			text_runs.unmapped_glyphs += 1;
		} else if collect_text {
			let page_trm = state.ctm * trm;
			let char_count = ch.unicode.chars().count().max(1);
			let w_em = ch.width_em.max(0.01);
			let step = w_em / char_count as f32;
			let h_em = (ascent - descent).max(0.1);
			for (idx, uc) in ch.unicode.chars().enumerate() {
				let local_rect = Rect::new(idx as f32 * step, descent, step, h_em);
				let rect = local_rect.transform(&page_trm);
				run_chars.push(TextChar { ch: uc, rect });
			}
		}

		if is_vertical {
			*text_matrix *= Affine2::from_translation(Vec2::new(0.0, -advance));
		} else {
			*text_matrix *= Affine2::from_translation(Vec2::new(advance, 0.0));
		}
	}

	if collect_text && !run_chars.is_empty() {
		let end_trm = state.ctm * (*text_matrix * glyph_local);
		let baseline_end = end_trm.transform_point2(Vec2::ZERO);
		let axis_vec = start_trm.transform_vector2(Vec2::new(1.0, 0.0));
		let axis_len = axis_vec.length();
		let baseline_dir = if axis_len > 1e-6 {
			axis_vec / axis_len
		} else {
			Vec2::new(1.0, 0.0)
		};
		let font_size = start_trm
			.transform_vector2(Vec2::new(0.0, 1.0))
			.length()
			.max(axis_len)
			.max(1.0);

		text_runs.runs.push(RawTextRun {
			font_name: Arc::clone(&state.font_name),
			is_vertical,
			font_size,
			transform: start_trm,
			baseline_start,
			baseline_end,
			baseline_dir,
			chars: run_chars,
		});
	}
}

#[expect(clippy::too_many_arguments, reason = "Type 3 glyph compilation needs interpreter context")]
fn compile_type3_glyph(
	font: &Arc<PdfFont>,
	code: u32,
	parent_resources: Option<&Dict>,
	xref: &XRef,
	depth: usize,
	font_cache: &mut FontCache<'_>,
	shared_images: Option<&SharedImageCache>,
	work: &mut PageWork,
) -> Option<Arc<OperatorList>> {
	if depth >= MAX_RECURSION_DEPTH {
		return None;
	}
	let key = (Arc::as_ptr(font) as usize, code);
	if let Some(cached) = work.by_glyph.get(&key) {
		return Some(Arc::clone(cached));
	}
	let bytes = font.type3_char_proc(code)?;
	let mut ops = OperatorList::new();
	let mut ignored_text = RawText::default();
	interpret_inner(
		bytes,
		font.type3_resources().or(parent_resources),
		xref,
		Affine2::IDENTITY,
		depth + 1,
		InterpretMode::Full,
		false,
		font_cache,
		shared_images,
		work,
		&mut ops,
		&mut ignored_text,
	);
	let arc = Arc::new(ops);
	work.by_glyph.insert(key, Arc::clone(&arc));
	Some(arc)
}

fn normalize_ascent_descent(ascent: f32, descent: f32) -> (f32, f32) {
	let (mut a, mut d) = (ascent, descent);
	if a.abs() > 4.0 || d.abs() > 4.0 {
		a *= 0.001;
		d *= 0.001;
	}
	if !a.is_finite() || !d.is_finite() || a <= d {
		return (0.85, -0.2);
	}
	(a, d)
}

fn lookup_resource(
	resources: Option<&Dict>,
	category: &str,
	name: &str,
	xref: &XRef,
) -> Option<Object> {
	let res = resources?;
	let cat_obj = res.get(category)?;
	xref.lookup_in_dict(cat_obj, name).ok().flatten()
}

fn last_f32(operands: &[Object]) -> Option<f32> {
	operands.last()?.as_f32()
}

fn last_i64(operands: &[Object]) -> Option<i64> {
	operands
		.last()?
		.as_i64()
		.or_else(|| operands.last()?.as_f32().map(|v| v as i64))
}

fn last_name(operands: &[Object]) -> Option<&str> {
	operands.last()?.as_name()
}

fn take_f32s<const N: usize>(operands: &[Object]) -> Option<[f32; N]> {
	if operands.len() < N {
		return None;
	}
	let start = operands.len() - N;
	let mut out = [0.0f32; N];
	for (i, obj) in operands[start..].iter().enumerate() {
		out[i] = obj.as_f32()?;
	}
	Some(out)
}
