//! Inline content: inline element decorations (backgrounds, inset shadows,
//! borders per fragment), `::selection` highlights, glyph runs with
//! `color` / `background-clip: text`, text decorations (underlines skip
//! descender ink under `text-decoration-skip-ink: auto`, the initial value,
//! and run straight through under `none`; inherited), and text-field
//! highlights (a field behavior's ranges, in their `::highlight()`), spelling
//! marks (in `::spelling-error`),
//! carets and IME underlines. Paragraphs, decoration fragments and glyph runs
//! wholly outside the clip bounds are culled (see [`emit`]).
//!
//! What paints a paragraph is retained across builds while its content,
//! styles and layout stay ([`ParagraphPaint`]): each span's resolved paint
//! and each glyph run's atlas keys and device-snapped positions. A build
//! re-emits those by copy, recomputing only what moved: glyph keys and x
//! when the paragraph moves horizontally (or the raster scale or
//! translation changes), glyph y when it moves vertically. A paragraph
//! painted whole is emitted again from the list of its runs as painted
//! ([`Replay`]), without a walk of its lines, also where it moved up or down
//! by whole pixels: its baked glyphs move with it.

use std::{
	cell::{Ref, RefCell},
	cmp::Ordering,
	ops::Range,
	rc::Rc,
	sync::Arc,
};

use smallvec::SmallVec;
use stencil_color::{Rgba, Rgba8};
use stencil_hash::{HashMap, HashSet};
use stencil_math::{Affine2, Mat4, Vec2, Vec4};
use stencil_path::{DecorationGeometry, DecorationLine, DecorationStyle, FillRule, PathBuilder};
use stencil_svg::eval::{TextInk as SvgTextInk, TextShadow};

use super::{
	background, convert,
	emit::{self, Emitter},
	geometry::{self, BoxGeom},
	look::Look,
};
use crate::{
	ComputedStyle, Document, InlinePaintCx, NodeId, SpanMemo, Tag,
	css::{Keyword, Length, Property, Value},
	extension, gfx,
	glyphs::{CapturedGlyph, GlyphCluster, GlyphSnapshot},
	input, layout, style, text,
};

/// Shared CSS text ink for paragraphs and live SVG glyphs. Shadow entries are
/// stored frontmost first, like the CSS list.
#[derive(Clone, Debug, Default)]
pub(in crate::paint) struct TextInk {
	resolved:     SvgTextInk,
	stroke_first: bool,
}

impl TextInk {
	pub(in crate::paint) fn new(style: &ComputedStyle) -> Self {
		Self::with_color(style, style.color(Property::Color))
	}

	fn with_color(style: &ComputedStyle, color: Rgba) -> Self {
		let mut ink = Self::default();
		if let Value::Shadows(list) = style.get(Property::TextShadow) {
			let cx = style.length_context(0.0);
			ink.resolved.shadows.extend(list.iter().filter_map(|s| {
				let color = s.color.unwrap_or(color);
				if color.a() <= 0.0 {
					return None;
				}
				let offset = Vec2::new(s.x.resolve(&cx), s.y.resolve(&cx));
				let sigma = s.blur.resolve(&cx).max(0.0) * 0.5;
				(offset.is_finite() && sigma.is_finite()).then_some(TextShadow { offset, sigma, color })
			}));
		}
		let width = style.px(Property::WebkitTextStrokeWidth, 0.0);
		if width > 0.0 && width.is_finite() {
			let color = if style.is(Property::WebkitTextStrokeColor, Keyword::CurrentColor) {
				color
			} else {
				style.color(Property::WebkitTextStrokeColor)
			};
			if color.a() > 0.0 {
				ink.resolved.stroke = Some((gfx::StrokeStyle { width, ..Default::default() }, color));
				ink.stroke_first = matches!(style.get(Property::PaintOrder), Value::Keywords(list)
					if list.iter().copied().find(|&k| matches!(k, Keyword::Fill | Keyword::Stroke))
						== Some(Keyword::Stroke));
			}
		}
		ink
	}

	pub(in crate::paint) fn into_svg(self) -> SvgTextInk {
		self.resolved
	}

	pub(in crate::paint) const fn from_svg(resolved: SvgTextInk, stroke_first: bool) -> Self {
		Self { resolved, stroke_first }
	}

	pub(in crate::paint) fn stroke(&self) -> Option<(&gfx::StrokeStyle, Rgba)> {
		self
			.resolved
			.stroke
			.as_ref()
			.map(|(style, color)| (style, *color))
	}

	pub(in crate::paint) const fn stroke_first(&self) -> bool {
		self.stroke_first
	}

	pub(in crate::paint) fn stroke_pad(&self) -> f32 {
		self.resolved.stroke_pad()
	}

	pub(in crate::paint) fn has_shadows(&self) -> bool {
		!self.resolved.shadows.is_empty()
	}

	fn outsets(&self) -> gfx::Insets {
		let mut offsets = gfx::Insets::ZERO;
		for shadow in &self.resolved.shadows {
			let pad = shadow.sigma * 3.0;
			let Vec2 { x, y } = shadow.offset;
			offsets = offsets.max(gfx::Insets::new(pad - y, pad + x, pad + y, pad - x));
		}
		offsets + gfx::Insets::splat(self.stroke_pad())
	}

	/// Expands already-stroked source ink for the CSS shadow list.
	pub(in crate::paint) fn shadow_bounds(&self, source: gfx::Rect) -> gfx::Rect {
		self.resolved.shadow_bounds(source)
	}

	/// Draws a shadow of local outlines, with blur in local text units (the
	/// transform is applied after filtering). The unblurred case needs no layer.
	pub(in crate::paint) fn draw_shadows(
		&self,
		scene: &mut gfx::Scene,
		source: gfx::Rect,
		map: Affine2,
		alpha: f32,
		mut draw: impl FnMut(&mut gfx::Scene, Affine2, Rgba),
	) {
		for shadow in self.resolved.shadows.iter().rev() {
			let color = shadow.color.fade(alpha);
			let shift = Affine2::from_translation(shadow.offset);
			if shadow.sigma == 0.0 {
				draw(scene, map * shift, color);
				continue;
			}
			let mut layer = shadow_layer(source, *shadow, 1.0, color.a());
			layer.transform = layer_map(map);
			scene.push_layer(layer);
			draw(scene, shift, color.with_alpha(1.0));
			scene.pop_layer();
		}
	}

	/// Uses rendered source alpha for intrinsic color glyphs and composite SVG
	/// fill/stroke geometry. Tinting and blur both happen on the GPU.
	pub(in crate::paint) fn draw_mask_shadows(
		&self,
		e: &mut Emitter<'_>,
		source: gfx::Rect,
		map: Affine2,
		alpha: f32,
		mut draw: impl FnMut(&mut Emitter<'_>, Affine2),
	) {
		for shadow in self.resolved.shadows.iter().rev() {
			let mut layer = shadow_layer(source, *shadow, 1.0, shadow.color.a() * alpha);
			layer.transform = layer_map(map);
			let [r, g, b, _] = shadow.color.0;
			layer.filters.insert(
				0,
				gfx::Filter::ColorMatrix([
					[0.0, 0.0, 0.0, 0.0, r],
					[0.0, 0.0, 0.0, 0.0, g],
					[0.0, 0.0, 0.0, 0.0, b],
					[0.0, 0.0, 0.0, 1.0, 0.0],
				]),
			);
			e.scene.push_layer(layer);
			draw(e, Affine2::from_translation(shadow.offset));
			e.scene.pop_layer();
		}
	}

	/// Draws already-positioned atlas glyphs. Zero-radius shadows are just a
	/// tinted shifted glyph draw; blurred shadows filter a shared run mask.
	#[expect(
		clippy::too_many_arguments,
		reason = "atlas draw with a separately transformed CSS shadow"
	)]
	pub(in crate::paint) fn draw_glyph_shadows(
		&self,
		scene: &mut gfx::Scene,
		glyphs: &[gfx::GlyphInstance],
		scratch: &mut Vec<gfx::GlyphInstance>,
		source: gfx::Rect,
		scale: f32,
		raster_offset: Vec2,
		alpha: f32,
		color_face: bool,
	) {
		self.atlas_shadows(
			scene,
			source,
			scale,
			raster_offset,
			alpha,
			false,
			|scene, offset, paint| {
				shifted_glyphs(scene, glyphs, scratch, offset, paint, color_face);
			},
		);
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "shared run shadow coverage across paints and raster grids"
	)]
	fn atlas_shadows(
		&self,
		scene: &mut gfx::Scene,
		source: gfx::Rect,
		scale: f32,
		raster_offset: Vec2,
		alpha: f32,
		stroked: bool,
		mut draw: impl FnMut(&mut gfx::Scene, Vec2, &gfx::Paint),
	) {
		for shadow in self.resolved.shadows.iter().rev() {
			let color = shadow.color.fade(alpha);
			let offset = shadow.offset * scale;
			let layer = shadow.sigma > 0.0 || stroked;
			if layer {
				let mut layer = shadow_layer(source, *shadow, scale, color.a());
				layer.raster_offset = Some(raster_offset);
				scene.push_layer(layer);
			}
			let paint = gfx::Paint::Solid(if layer { color.with_alpha(1.0) } else { color });
			draw(scene, offset, &paint);
			if layer {
				scene.pop_layer();
			}
		}
	}
}

const fn layer_map(map: Affine2) -> Mat4 {
	Mat4::from_cols(
		map.matrix2.x_axis.extend(0.0).extend(0.0),
		map.matrix2.y_axis.extend(0.0).extend(0.0),
		Vec4::Z,
		map.translation.extend(0.0).extend(1.0),
	)
}

fn shadow_layer(source: gfx::Rect, shadow: TextShadow, scale: f32, alpha: f32) -> gfx::Layer {
	// This is the source extent. The renderer expands the filter's output.
	let mut layer =
		gfx::Layer::new(source.translate(shadow.offset.x * scale, shadow.offset.y * scale));
	layer.opacity = alpha;
	if shadow.sigma > 0.0 {
		layer.filters.push(gfx::Filter::Blur(shadow.sigma * scale));
	}
	layer
}

fn shifted_glyphs(
	scene: &mut gfx::Scene,
	glyphs: &[gfx::GlyphInstance],
	scratch: &mut Vec<gfx::GlyphInstance>,
	offset: Vec2,
	paint: &gfx::Paint,
	color_face: bool,
) {
	if offset == Vec2::ZERO && !color_face {
		scene.glyphs(glyphs, paint);
		return;
	}
	scratch.clear();
	scratch.extend(glyphs.iter().map(|g| gfx::GlyphInstance {
		key: if color_face {
			gfx::GlyphKey(text::GlyphKey(g.key.0).alpha_only().0)
		} else {
			g.key
		},
		x:   g.x + offset.x,
		y:   g.y + offset.y,
	}));
	scene.glyphs(scratch, paint);
}

/// Retained paragraph geometry, inline ancestors and paint. Scroll offsets
/// and the current clip are not cached.
#[derive(Clone, Debug, Default)]
pub(super) struct InlineCache {
	/// Both geometry and baked paint must describe the published layout, even
	/// if a paint runs before its content generation has caught up.
	inline_revision: u64,
	generation:      Option<u64>,
	/// Stable document structure at preparation; scroll and timed repaints
	/// can change the content generation without changing paragraph geometry.
	structure:       Option<u64>,
	paragraphs:      Vec<ParagraphInfo>,
	paint:           RefCell<Vec<ParagraphPaint>>,
	/// The content generation and structure `paint` last held at a paint.
	/// Once the layout matches, either may hold across scroll and timed paints.
	painted:         (Option<u64>, Option<u64>),
	/// What `paragraphs` read besides the inline layouts, as of a paint: they
	/// stand across repaints of the holder that change none of it (it moved,
	/// or resized where no percentage reads its width).
	reads:           Option<Reads>,
}

/// What [`ParagraphInfo::update`] reads besides the inline layouts.
#[derive(Clone, Debug)]
struct Reads {
	/// The holder's [`NodePaint::inner`](super::NodePaint::inner): its
	/// descendants' styles and boxes.
	inner: u64,
	/// The holder's computed style (held, so its address names no other).
	style: Rc<ComputedStyle>,
	/// The holder's width, when a percentage padding reads it.
	width: Option<f32>,
}

/// Conservative vertical ink bounds and decoration order of one paragraph.
#[derive(Clone, Debug, Default)]
struct ParagraphInfo {
	nodes:          Vec<NodeId>,
	/// Decoration fragments in paragraph holder coordinates, flattened so
	/// every content generation reuses the same allocation.
	rects:          Vec<gfx::Rect>,
	decorations:    Vec<Decoration>,
	/// Least top and most bottom over every line box: the bounds hold each
	/// whole box, so they hold the selection highlights painted inside them
	/// too.
	top:            f32,
	bottom:         f32,
	grow:           f32,
	/// Largest glyph reach and line height, excluding inline decorations.
	glyph_reach:    f32,
	effect_outsets: gfx::Insets,
	has_shadows:    bool,
	line_height:    f32,
	/// Line tops are finite and nondecreasing; heights finite and nonnegative.
	ordered:        bool,
	/// Whether a decoration's padding is a percentage of the holder's width.
	reads_width:    bool,
}

/// An inline element's contiguous fragment range, in decoration paint order.
#[derive(Clone, Debug)]
struct Decoration {
	node:    NodeId,
	rects:   Range<usize>,
	spill:   f32,
	/// The element's border widths and padding ([`inline_insets`]).
	widths:  gfx::Insets,
	padding: gfx::Insets,
}

/// What painted a paragraph at the last build, reused while
/// [`InlineCache::paint`] is (see the [module](self) docs).
#[derive(Clone, Debug, Default)]
struct ParagraphPaint {
	/// Whether the baked paint describes the current paragraph and styles.
	/// When invalidated, the vectors are reset (keeping their capacity) at
	/// the next paint.
	ready:       bool,
	/// Per span, resolved on first paint.
	spans:       Vec<SpanInfo>,
	/// Per span while extensions reach the document, what they memoized
	/// for [`crate::ElementExtension::run_effects`]. Each memo checks the
	/// span it was taken for, so a paint reset need not discard it.
	memos:       Vec<SpanMemo>,
	/// Resolved spans whose paint depends on where the paragraph lies
	/// (`background-clip: text`): resolved again at every paint.
	positional:  Vec<u32>,
	/// Index in `runs` of each line's first glyph run.
	line_runs:   SmallVec<[u32; 1]>,
	/// Per glyph run of the paragraph, line by line.
	runs:        SmallVec<[RunPaint; 1]>,
	/// Only runs with a nontransparent CSS stroke need a retained outline.
	strokes:     HashMap<usize, Option<RunStroke>>,
	/// Glyph instances of the baked runs, each run's contiguous.
	glyphs:      Vec<gfx::GlyphInstance>,
	/// Reused only by extensions' run effects; the static path never fills
	/// it.
	effects:     Vec<gfx::GlyphEffect>,
	/// Runs contributing to CSS shadows, regrouped by span for each shadow.
	shadow_runs: Vec<ShadowRun>,
	/// The glyph runs as the last paint emitted them, when it emitted the
	/// paragraph whole.
	replay:      Replay,
}

/// One glyph run as a paint emitted it ([`Replay::emits`]).
#[derive(Clone, Copy, Debug)]
struct Emit {
	/// Its [`RunPaint`] in [`ParagraphPaint::runs`].
	run:    u32,
	/// How many glyphs it has.
	len:    u32,
	/// Its span.
	span:   u32,
	/// Whether it joined the glyph command emitted before it.
	joined: bool,
	/// Its line in the retained layout.
	line:   u32,
	/// Where the top of its span's inline box (the baseline less
	/// [`SpanInfo::pad`]) landed in the scene ([`inline_top`]) when its
	/// glyphs' y were baked.
	top:    f32,
}

/// Raster and vertical snapping parameters a [`Replay`] is valid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReplayAt {
	dx:  u32,
	env: super::PaintEnvKey,
}

impl ReplayAt {
	fn new(e: &Emitter<'_>, dx: f32) -> Self {
		Self { dx: dx.to_bits(), env: e.env(e.scale, e.offset, e.snap) }
	}
}

/// The glyph commands of a paragraph the last paint emitted whole: every
/// line, no run culled, none shaped by a capture, a field's highlights or a
/// reaching extension or painted in duotone, no span painted by where the
/// paragraph lies.
///
/// [`ParagraphPaint::emit_whole`] emits them again without walking the
/// paragraph's lines, where a walk would emit the same. They hold while the
/// paragraph's retained paint does ([`ParagraphPaint::prepare`] drops them
/// with it) at the raster and snapping origin `at` names. Vertical scrolling
/// can keep the runs and glyph keys, re-snapping only the y coordinates.
#[derive(Clone, Debug, Default)]
struct Replay {
	/// The raster scale, raster offsets and vertical snapping origin the
	/// last whole paint was emitted at; `None` while there is nothing to emit
	/// again.
	at:    Option<ReplayAt>,
	/// Paragraph vertical origin `dy` at which `Emit::top` was last checked.
	dy:    f32,
	/// The runs in paint order.
	emits: SmallVec<[Emit; 1]>,
	/// The bounds of the runs' line boxes from the paragraph's origin: while
	/// they lie inside the clips' bounds no run is culled.
	ink:   gfx::Rect,
	/// The last whole paint emitted it where the one before had.
	still: bool,
	/// Its commands as emitted at `(at, dy)`, spliced into the emitter's
	/// scene while neither changes. Kept only once it has been emitted in
	/// place twice ([`Self::still`]): a paragraph that keeps moving (a scroll)
	/// emits into the frame's scene directly, allocating nothing.
	scene: Option<Arc<gfx::Scene>>,
}

impl Replay {
	fn clear(&mut self) {
		self.at = None;
		self.still = false;
		self.scene = None;
		self.emits.clear();
	}
}

#[derive(Clone, Copy, Debug)]
struct ShadowRun {
	run:        usize,
	len:        usize,
	span:       usize,
	line:       u32,
	bounds:     gfx::Rect,
	base:       f32,
	color_face: bool,
}

/// A glyph run's baked instances in [`ParagraphPaint::glyphs`] and what
/// they were baked for.
#[derive(Clone, Copy, Debug)]
struct RunPaint {
	/// First instance; [`RunPaint::UNBAKED`] until the run first paints.
	start: u32,
	/// Bits of the paragraph's left edge, raster scale and raster x offset,
	/// the coverage mask and the pen snapping the keys and x were computed
	/// with.
	x:     Option<([u32; 3], text::GlyphMask, text::TextSnap)>,
	/// Bits of the snapped inline-box top, span top padding, raster scale
	/// and raster y offset the y were computed with.
	y:     Option<[u32; 4]>,
}

impl RunPaint {
	/// No instances yet.
	const UNBAKED: Self = Self { start: u32::MAX, x: None, y: None };
}

#[derive(Clone, Debug)]
struct RunStroke {
	path:   gfx::Path,
	stroke: gfx::PreparedStroke,
}

impl RunStroke {
	fn new(
		fonts: &mut text::FontSystem,
		run: &text::GlyphRun,
		style: &gfx::StrokeStyle,
	) -> Option<Self> {
		Some(Self::from_path(fonts.glyph_run_path(run)?, style))
	}

	fn from_path(path: gfx::Path, style: &gfx::StrokeStyle) -> Self {
		let stroke = gfx::prepare_stroke(&path, style);
		Self { path, stroke }
	}

	fn draw(&self, scene: &mut gfx::Scene, origin: Vec2, paint: &gfx::Paint) {
		scene.stroke_prepared(&self.path, &self.stroke, Affine2::from_translation(origin), paint);
	}
}

impl ParagraphPaint {
	/// Resets invalidated paint against the published paragraph. Otherwise
	/// marks the [`Self::positional`] spans for resolving again.
	fn prepare(&mut self, inline: &layout::InlineLayout, reaching: bool) {
		// Reach can change without a relayout or a paint invalidation.
		let count = if reaching { inline.spans.len() } else { 0 };
		if self.memos.len() != count {
			self.memos.resize(count, SpanMemo::default());
		}
		if self.ready {
			for si in self.positional.drain(..) {
				self.spans[si as usize].ready = false;
			}
			return;
		}
		self.spans.clear();
		// A label needs just two large slots (holder and text). Use
		// amortized growth only if the paragraph later gains spans.
		if self.spans.capacity() == 0 {
			self.spans.reserve_exact(inline.spans.len());
		}
		self
			.spans
			.resize_with(inline.spans.len(), SpanInfo::default);
		self.positional.clear();
		self.line_runs.clear();
		self.runs.clear();
		self.strokes.clear();
		self.glyphs.clear();
		self.shadow_runs.clear();
		self.replay.clear();
		let total_runs: usize = inline.paragraph.lines.iter().map(|l| l.runs.len()).sum();
		let total_glyphs: usize = inline
			.paragraph
			.lines
			.iter()
			.flat_map(|l| &l.runs)
			.map(|r| r.glyphs.len())
			.sum();
		self.line_runs.reserve(inline.paragraph.lines.len());
		self.runs.reserve(total_runs);
		self.glyphs.reserve(total_glyphs);
		for line in &inline.paragraph.lines {
			self.line_runs.push(self.runs.len() as u32);
			self
				.runs
				.resize(self.runs.len() + line.runs.len(), RunPaint::UNBAKED);
		}
		self.ready = true;
	}

	/// Replays a whole paragraph while its x coordinates and raster are
	/// unchanged. A vertical move re-snaps glyph heights exactly as a fresh
	/// paint would, without revisiting run culling, styling or glyph keys.
	fn emit_whole(
		&mut self,
		e: &mut Emitter<'_>,
		inline: &layout::InlineLayout,
		delta: gfx::Vec2,
		view: Option<gfx::Rect>,
	) -> bool {
		let (dx, dy) = (delta.x, delta.y);
		let Self { spans, positional, line_runs, runs, glyphs, replay, .. } = self;
		let (scale, off, snap) = (e.scale, e.offset, e.snap);
		let oy = off.y;
		let at = ReplayAt::new(e, dx);
		if replay.at != Some(at) || !positional.is_empty() {
			return false;
		}
		let ink = replay.ink;
		let shows_whole = view.is_none_or(|v| {
			v.x <= dx + ink.x
				&& dx + ink.right() <= v.right()
				&& v.y <= dy + ink.y
				&& dy + ink.bottom() <= v.bottom()
		});
		if !shows_whole {
			return false;
		}
		let moved = dy != replay.dy;
		if moved {
			replay.scene = None;
			replay.still = false;
		} else if let Some(cached) = &replay.scene {
			e.scene.append_cached(cached);
			return true;
		} else if let [emit] = &replay.emits[..]
			&& emit.len <= 16
			&& !spans[emit.span as usize].has_lines
			&& let Some(paint @ gfx::Paint::Solid(_)) = &spans[emit.span as usize].paint
		{
			// Copy a short label's single command straight into the frame.
			// Retaining and indexing a scene would dwarf its glyphs.
			let start = runs[emit.run as usize].start as usize;
			e.scene.glyphs(&glyphs[start..][..emit.len as usize], paint);
			return true;
		}
		let keep = !moved && std::mem::replace(&mut replay.still, true);
		let mut kept = keep.then(|| gfx::Scene::new(Rgba8::TRANSPARENT));
		let doc_scale = e.doc.scale;
		let scene = kept.as_mut().unwrap_or(&mut *e.scene);
		for emit in &mut replay.emits {
			let info = &spans[emit.span as usize];
			let Some(paint) = &info.paint else {
				continue;
			};
			let at = emit.run as usize;
			let run = layout_run(inline, line_runs, emit.line, at);
			let bake = &mut runs[at];
			let out = &mut glyphs[bake.start as usize..][..emit.len as usize];
			if moved {
				let line = emit.line as usize;
				let layout = &inline.paragraph.lines[line];
				let top =
					inline_top(dy + layout.baseline + run.baseline_shift, info.pad, snap[1], doc_scale);
				let key = [top.to_bits(), info.pad.to_bits(), scale.to_bits(), oy.to_bits()];
				if bake.y != Some(key) {
					let base = top + info.pad;
					for (out, glyph) in out.iter_mut().zip(&run.glyphs) {
						out.y = emit::snap_raster(base + glyph.y, scale, oy);
					}
					bake.y = Some(key);
				}
				emit.top = top;
			}
			let base = emit.top + info.pad;
			if info.has_lines {
				draw_line_decorations(
					scene,
					e.fonts,
					(scale, oy),
					info,
					run,
					dx,
					base,
					Some(true),
					None,
				);
			}
			if emit.joined {
				scene.extend_glyphs(out, paint);
			} else {
				scene.glyphs(out, paint);
			}
			if info.has_lines {
				draw_line_decorations(
					scene,
					e.fonts,
					(scale, oy),
					info,
					run,
					dx,
					base,
					Some(false),
					None,
				);
			}
		}
		replay.dy = dy;
		if let Some(kept) = kept {
			let kept = Arc::new(kept);
			e.scene.append_cached(&kept);
			replay.scene = Some(kept);
		}
		true
	}
}

impl ParagraphInfo {
	fn update(&mut self, doc: &Document, root: NodeId, inline: &layout::InlineLayout) {
		inline_elements(doc, root, inline, &mut self.nodes);
		let (mut top, mut bottom, mut grow) = (f32::INFINITY, f32::NEG_INFINITY, 0.0_f32);
		let (mut previous, mut height) = (f32::NEG_INFINITY, 0.0_f32);
		self.ordered = true;
		let vertical = inline.paragraph.writing_mode.is_vertical();
		self.ordered &= !vertical;
		for line in &inline.paragraph.lines {
			self.ordered &= line.y.is_finite()
				&& line.y >= previous
				&& line.height.is_finite()
				&& line.height >= 0.0;
			previous = line.y;
			height = height.max(line.height);
			if vertical {
				top = top.min(0.0);
				bottom = bottom.max(line.width);
			} else {
				top = top.min(line.y.min(line.y + line.height));
				bottom = bottom.max(line.y.max(line.y + line.height));
			}
			for run in &line.runs {
				if vertical {
					top = top.min(run.x);
					bottom = bottom.max(run.x + run.width);
				}
				grow = grow.max(reach(run.size));
			}
		}
		self.effect_outsets = gfx::Insets::ZERO;
		self.has_shadows = false;
		for &span in &inline.spans {
			let style = span_style_id(doc, root, span);
			let computed = &doc.node(style).style.computed;
			let ink = TextInk::with_color(computed, span_color(doc, root, span, computed));
			self.effect_outsets = self.effect_outsets.max(ink.outsets());
			self.has_shadows |= ink.has_shadows();
		}
		grow += self.effect_outsets.top.max(self.effect_outsets.bottom);
		self.glyph_reach = grow;
		self.line_height = height;
		self.rects.clear();
		self.decorations.clear();
		self.reads_width = false;
		let percent_base = doc.node(root).layout.width;
		for &el in &self.nodes {
			let en = doc.node(el);
			let style = &*en.style.computed;
			if convert::hidden(style) || !decorated(style) {
				continue;
			}
			// Fragments reach past the content area by the padding and border.
			let (widths, padding) = inline_insets(style, percent_base);
			self.reads_width |= reads_percent_base(style);
			let edges = padding.vertical() + widths.vertical();
			let spill = Look::of_node(en).spill as f32;
			grow = grow.max(edges + spill + reach(style.font_size()));
			let start = self.rects.len();
			self.rects.extend(inline.span_rects(el));
			if vertical {
				for r in &self.rects[start..] {
					top = top.min(r.y - inline.origin.y);
					bottom = bottom.max(r.bottom() - inline.origin.y);
				}
			}
			self.decorations.push(Decoration {
				node: el,
				rects: start..self.rects.len(),
				spill,
				widths,
				padding,
			});
		}
		self.top = top;
		self.bottom = bottom;
		self.grow = grow;
	}

	/// Conservative glyph-only line range. Selection rectangles and inline
	/// decorations are painted separately: their ink need not follow glyphs.
	/// A common height/reach makes both searches monotonic even when adjacent
	/// line boxes have different heights or overlap.
	fn lines(&self, para: &text::Paragraph, dy: f32, view: Option<gfx::Rect>) -> Range<usize> {
		let Some(view) = view.filter(|_| self.ordered && dy.is_finite()) else {
			return 0..para.lines.len();
		};
		// Extra reach keeps this coarse search outside the exact per-run
		// bounds, including their slightly different floating-point sums.
		let grow = self.glyph_reach + REACH;
		let start = para
			.lines
			.partition_point(|line| dy + line.y + self.line_height + grow < view.y);
		let end = para.lines.partition_point(|line| {
			view.bottom().partial_cmp(&(dy + line.y - grow)) != Some(Ordering::Less)
		});
		start.min(end)..end
	}

	/// Whether the paragraph at vertical origin `y` may paint inside `view`:
	/// some line box, and so any selection highlight inside it, intersects
	/// the view.
	fn shows(&self, y: f32, view: gfx::Rect) -> bool {
		self.top <= self.bottom
			&& !(y + self.bottom + self.grow < view.y || view.bottom() < y + self.top - self.grow)
	}
}

/// Shares preparation between the box preflight and paragraph paint. Every
/// caller checks the published layout: a hit test can see a reshaped paragraph
/// first, or an immediate capture can paint it before the next build.
///
/// For an unchanged layout, non-paint callers reuse geometry by structure
/// alone and leave the retained paint for the next paint to judge.
fn prepared(doc: &Document, root: NodeId, painting: bool) -> Ref<'_, InlineCache> {
	let n = doc.node(root);
	let cell = n.paint.inline.get_or_init(Box::default);
	let generation = Some(n.paint.generation);
	let structure = (!doc.styles.dirty && !doc.layout.dirty).then(|| doc.structure_generation());
	let holds = |(g, s): (Option<u64>, Option<u64>)| {
		(painting && g == generation) || (structure.is_some() && s == structure)
	};
	let cached = cell.borrow();
	let same_layout = cached.inline_revision == n.layout.inline_revision;
	// A capture paints before pending repaints reach `inner`; a text field's
	// spans take its placeholder's color while it shows.
	let kept = painting
		&& doc.paint.flagged.is_empty()
		&& !n.tag().is_some_and(Tag::is_text_field)
		&& cached.reads.as_ref().is_some_and(|reads| {
			reads.inner == n.paint.inner
				&& Rc::ptr_eq(&reads.style, &n.style.computed)
				&& reads.width.is_none_or(|width| width == n.layout.width)
		});
	let current = same_layout && (holds((cached.generation, cached.structure)) || kept);
	let baked = same_layout && (!painting || holds(cached.painted));
	if current && baked {
		return cached;
	}
	drop(cached);
	let mut cached = cell.borrow_mut();
	let count = usize::from(n.layout.inline.is_some()) + n.layout.anonymous.len();
	let InlineCache {
		inline_revision,
		generation: built,
		structure: at,
		paragraphs,
		paint,
		painted,
		reads,
	} = &mut *cached;
	// Exact capacity: most holders have one paragraph, which amortized
	// growth would give room for four.
	if !current {
		paragraphs.reserve_exact(count.saturating_sub(paragraphs.len()));
		paragraphs.resize_with(count, ParagraphInfo::default);
		for (info, inline) in paragraphs.iter_mut().zip(
			n.layout
				.inline
				.as_deref()
				.into_iter()
				.chain(&n.layout.anonymous),
		) {
			info.update(doc, root, inline);
		}
		*inline_revision = n.layout.inline_revision;
		*built = generation;
		*at = structure;
		*reads = painting.then(|| Reads {
			inner: n.paint.inner,
			style: Rc::clone(&n.style.computed),
			width: paragraphs
				.iter()
				.any(|info| info.reads_width)
				.then_some(n.layout.width),
		});
	} else if kept {
		*built = generation;
	}
	// Nothing baked yet: the first paint sizes the vector ([`paint_inline`]),
	// so content only measured for its extent (scrolled away) holds none.
	let paint = paint.get_mut();
	if !paint.is_empty() && (!baked || paint.len() != count) {
		paint.reserve_exact(count.saturating_sub(paint.len()));
		paint.resize_with(count, ParagraphPaint::default);
		for p in paint {
			p.ready = false;
		}
	}
	if painting {
		*painted = (generation, structure);
	}
	drop(cached);
	cell.borrow()
}

/// Diameter of a spelling mark's dots (CSS px).
const SPELLING_DOT: f32 = 2.0;
/// Distance between the starts of consecutive spelling dots (CSS px).
const SPELLING_PITCH: f32 = 3.0;

/// Least distance glyphs may paint outside their run's advance and line box,
/// CSS px ([`reach`]).
const REACH: f32 = 64.0;

/// How far glyphs of font size `size` and their text decorations may paint
/// outside their run's advance and line box, CSS px: tall ascenders and
/// descenders, stacked marks, italic overhangs.
fn reach(size: f32) -> f32 {
	REACH.max(2.0 * size)
}

/// Paint data of one span of a paragraph ([`resolve`]).
#[derive(Clone, Debug, Default)]
struct SpanInfo {
	/// Whether this slot has been resolved.
	ready:      bool,
	/// Whether `paint` and `mask` depend on where the paragraph lies
	/// (`background-clip: text` on the span or an ancestor).
	positional: bool,
	/// Text paint (color or `background-clip: text` gradient).
	paint:      Option<gfx::Paint>,
	/// Glyph coverage mask (`-webkit-font-smoothing` and paint luminance).
	mask:       text::GlyphMask,
	ink:        TextInk,
	alpha:      f32,
	/// Where glyph pens land (`-stencil-text-snap`).
	text_snap:  text::TextSnap,
	/// `visibility: hidden`.
	hidden:     bool,
	/// Lines painted by this span, carrying the originating element's styles.
	lines:      [Option<LineDecoration>; 3],
	/// Whether any entry in `lines` is `Some`.
	has_lines:  bool,
	/// `text-decoration-skip-ink: auto`: the underline skips descenders.
	skip_ink:   bool,
	/// Metrics of the span's primary font when decorated.
	metrics:    text::FontMetrics,
	/// Padding-top + border-top of the innermost padded inline box around
	/// the span, whose snapped top its glyphs follow ([`inline_top`]).
	pad:        f32,
}

#[derive(Clone, Copy, Debug)]
struct LineDecoration {
	color: Rgba,
	style: DecorationStyle,
}

/// Paints the inline content of IFC root `root` whose border box is at
/// `origin` (`g` is its box geometry), culling what lies wholly outside
/// `view` (clip bounds in the same space).
pub fn paint_inline(
	e: &mut Emitter<'_>,
	root: NodeId,
	origin: stencil_math::Vec2,
	g: &BoxGeom,
	view: Option<gfx::Rect>,
) {
	let doc = e.doc;
	let n = doc.node(root);
	let is_field = n.tag().is_some_and(Tag::is_text_field);
	// An input scrolls its line by `scroll_x`; a textarea is a scroll
	// container.
	let scroll = if n.tag() == Some(Tag::Input) {
		input::input_scroll(n.input.scroll_x, style::text_writing_mode(&n.style.computed))
	} else {
		n.painted_scroll(doc.scale)
	};
	let bx = origin[0] - scroll.x;
	let by = origin[1] - scroll.y;
	let cache = prepared(doc, root, true);
	let mut paints = cache.paint.borrow_mut();
	let count = cache.paragraphs.len();
	if paints.len() != count {
		let missing = count.saturating_sub(paints.len());
		paints.reserve_exact(missing);
		paints.resize_with(count, ParagraphPaint::default);
	}
	for ((inline, info), baked) in n
		.layout
		.inline
		.as_deref()
		.into_iter()
		.chain(&n.layout.anonymous)
		.zip(&cache.paragraphs)
		.zip(paints.iter_mut())
	{
		paragraph(e, root, inline, info, baked, bx, by, g, view);
	}
	if doc.extensions.reach() != 0 {
		extension::paint_inline(&mut InlinePaintCx {
			scene: &mut *e.scene,
			fonts: &mut *e.fonts,
			doc,
			root,
			origin: gfx::Vec2::new(bx, by),
			scale: e.scale,
			offset: e.offset,
			now: e.now,
			capture_root: e.capture.and_then(emit::Capture::root),
		});
	}
	if is_field
		&& !matches!(e.capture, Some(emit::Capture::Only(subject)) if !subject.field_overlays)
		&& let Some(inline) = &n.layout.inline
	{
		spelling_marks(e, root, inline, bx, by);
		field_overlays(e, root, inline, bx, by);
	}
}

/// Whether the inline content of IFC root `root` (not a text field), whose
/// border box is at `origin`, may paint inside `view`: some paragraph
/// [`ParagraphInfo::shows`] in it. The bounds hold every line box, so they
/// cover the selection highlights inside them.
pub fn may_paint(
	e: &Emitter<'_>,
	root: NodeId,
	origin: stencil_math::Vec2,
	view: gfx::Rect,
) -> bool {
	if extension::affects_subtree(e.doc, root) {
		return true;
	}
	let doc = e.doc;
	let n = doc.node(root);
	let by = origin[1] - n.painted_scroll(doc.scale)[1];
	let cache = prepared(doc, root, true);
	n.layout
		.inline
		.as_deref()
		.into_iter()
		.chain(&n.layout.anonymous)
		.zip(&cache.paragraphs)
		.any(|(inline, info)| info.shows(by + inline.origin[1], view))
}

/// Vertical extent `[top, bottom]` the inline content of IFC root `root` may
/// paint over, relative to its border box before its own scroll offset: the
/// union of its paragraphs' [`ParagraphInfo::shows`] bounds, which hold
/// every line box and so the selection highlights inside them. Empty
/// (`top > bottom`) without lines, infinite when some bound is not finite.
pub fn extent(doc: &Document, root: NodeId) -> [f32; 2] {
	if extension::affects_subtree(doc, root) {
		return [f32::NEG_INFINITY, f32::INFINITY];
	}
	let n = doc.node(root);
	let cache = prepared(doc, root, true);
	let mut out = [f32::INFINITY, f32::NEG_INFINITY];
	for (inline, info) in n
		.layout
		.inline
		.as_deref()
		.into_iter()
		.chain(&n.layout.anonymous)
		.zip(&cache.paragraphs)
	{
		if inline.paragraph.lines.is_empty() || info.top > info.bottom {
			continue;
		}
		let y = inline.origin[1];
		let [top, bottom] = [y + info.top - info.grow, y + info.bottom + info.grow];
		if !(top.is_finite() && bottom.is_finite()) {
			return [f32::NEG_INFINITY, f32::INFINITY];
		}
		out = [out[0].min(top), out[1].max(bottom)];
	}
	out
}

/// Styled glyph ink outside the ordinary paragraph boxes, in scrolled holder
/// coordinates. Used for damage and to size groups before they are painted.
pub(super) fn effect_extent(doc: &Document, root: NodeId) -> Option<gfx::Rect> {
	let n = doc.node(root);
	if n.layout.inline.is_none() && n.layout.anonymous.is_empty() {
		return None;
	}
	let scroll = if n.tag() == Some(Tag::Input) {
		input::input_scroll(n.input.scroll_x, style::text_writing_mode(&n.style.computed))
	} else {
		n.painted_scroll(doc.scale)
	};
	let cache = prepared(doc, root, true);
	n.layout
		.inline
		.as_deref()
		.into_iter()
		.chain(&n.layout.anonymous)
		.zip(&cache.paragraphs)
		.filter(|(_, info)| info.effect_outsets != gfx::Insets::ZERO && info.top <= info.bottom)
		.map(|(inline, info)| {
			let para = &inline.paragraph;
			let width = if para.writing_mode.is_vertical() {
				para.height
			} else {
				para
					.lines
					.iter()
					.map(|line| line.width)
					.fold(para.width, f32::max)
			};
			let reach =
				(info.glyph_reach - info.effect_outsets.top.max(info.effect_outsets.bottom)).max(0.0);
			let left = if para.writing_mode.is_vertical() {
				para
					.physical_rect(gfx::Rect::new(0.0, 0.0, 0.0, para.height))
					.x
			} else {
				0.0
			};
			gfx::Rect::new(
				inline.origin.x - scroll.x + left,
				inline.origin.y - scroll.y + info.top,
				width,
				info.bottom - info.top,
			)
			.outset(reach)
			.outset_by(&info.effect_outsets)
		})
		.reduce(|a, b| a.union(&b))
}

/// The text node of IFC root `root` (border box at `(bx, by)`, scroll
/// applied) whose fragment on some line
/// ([`layout::InlineLayout::span_rects`]) holds point `p`: the last in span
/// order, of the last paragraph holding one. Skips paragraphs whose retained
/// bounds miss `p` and looks only at the lines near it.
pub fn hit_span(doc: &Document, root: NodeId, bx: f32, by: f32, p: gfx::Vec2) -> Option<NodeId> {
	let n = doc.node(root);
	let cache = prepared(doc, root, false);
	let probe = gfx::Rect::new(p.x, p.y, 0.01, 0.01);
	// Each text span's fragment on the current line.
	let mut boxes: SmallVec<[(u32, gfx::Rect); 32]> = SmallVec::new();
	let mut hit = None;
	for (inline, info) in n
		.layout
		.inline
		.as_deref()
		.into_iter()
		.chain(&n.layout.anonymous)
		.zip(&cache.paragraphs)
	{
		let para = &inline.paragraph;
		let dy = by + inline.origin[1];
		if para.lines.is_empty() || !info.shows(dy, probe) {
			continue;
		}
		let (ox, oy) = (inline.origin.x, inline.origin.y);
		let mut best: Option<u32> = None;
		for line in info.lines(para, dy, Some(probe)) {
			boxes.clear();
			for (span, r) in para.stop_boxes(line) {
				let text = inline
					.spans
					.get(span as usize)
					.is_some_and(|&s| s != root && doc.node(s).is_text());
				if !text {
					continue;
				}
				match boxes.iter_mut().rfind(|(s, _)| *s == span) {
					Some((_, cur)) => *cur = cur.union(&r),
					None => boxes.push((span, r)),
				}
			}
			for &(span, r) in &boxes {
				let r = r.translate(ox, oy).translate(bx, by);
				if r.intersects(&probe) && best.is_none_or(|b| span > b) {
					best = Some(span);
				}
			}
		}
		if let Some(span) = best {
			hit = inline.spans.get(span as usize).copied();
		}
	}
	hit
}

/// Paints one paragraph whose holder border box is at `(bx, by)`, culling
/// what lies wholly outside `view`: the paragraph (its selection highlights
/// are in its line boxes), decoration fragments and glyph runs.
/// Spans and glyph runs are resolved and baked into `baked` on first paint
/// and re-emitted from it while they hold (see the [module](self) docs).
fn paragraph(
	e: &mut Emitter<'_>,
	root: NodeId,
	inline: &layout::InlineLayout,
	info: &ParagraphInfo,
	baked: &mut ParagraphPaint,
	bx: f32,
	by: f32,
	g: &BoxGeom,
	view: Option<gfx::Rect>,
) {
	let para = &inline.paragraph;
	if para.lines.is_empty() {
		return;
	}
	// Effects may move glyphs in from outside the ordinary paragraph bounds.
	// Scene clips still apply; only this coarse pre-effect culling is disabled.
	let affected = extension::affects_subtree(e.doc, root);
	let view = view.filter(|_| !affected);
	let dx = bx + inline.origin[0];
	let dy = by + inline.origin[1];
	if let Some(v) = view
		&& !info.shows(dy, v)
	{
		e.mark_culled();
		return;
	}
	baked.prepare(inline, e.doc.extensions.reach() != 0);
	if !info.decorations.is_empty() {
		decorate_inline(e, info, para.writing_mode.is_vertical(), bx, by, view);
	}
	let doc = e.doc;
	let highlighted = highlighted(doc, root, inline);
	if !e.outside_capture(root) {
		for atoms in &highlighted {
			atoms.backgrounds(e, para, dx, dy);
		}
		selections(e, root, inline, dx, dy);
	}
	if para.writing_mode.is_vertical() {
		vertical_paragraph(
			e,
			root,
			inline,
			baked,
			Vec2::new(bx, by),
			g,
			view,
			(&highlighted, info.has_shadows),
		);
		return;
	}
	// Every run paints as baked whatever the paint: no line or run is left
	// to cull, and no capture, custom highlight or reaching extension (whose
	// run effects come with `affects_subtree`) picks or reshapes runs.
	let plain_base = !affected
		&& highlighted.is_empty()
		&& e.capture.is_none()
		&& !info.has_shadows
		&& info.effect_outsets == gfx::Insets::ZERO;
	if plain_base && baked.emit_whole(e, inline, gfx::Vec2::new(dx, dy), view) {
		return;
	}
	let lines = info.lines(para, dy, view);
	let all_lines = lines == (0..para.lines.len());
	if !all_lines {
		e.mark_culled();
	}
	let plain = plain_base && all_lines;
	let snap = e.snap;
	let pen = RunPen::new(e, dx);
	if info.has_shadows {
		paragraph_shadows(e, root, inline, baked, &lines, g, Vec2::new(bx, by), dy, view, &pen);
	}
	let ParagraphPaint {
		spans,
		memos,
		positional,
		line_runs,
		runs,
		strokes,
		glyphs,
		effects,
		replay,
		..
	} = baked;
	replay.clear();
	// Whether the walk emits the paragraph whole, for the next paint to
	// emit again ([`Replay`]), and the bounds of what it emits.
	let mut whole = plain;
	let mut ink: Option<gfx::Rect> = None;
	for li in lines {
		let line = &para.lines[li];
		let exact = dy + line.baseline;
		let first = line_runs[li] as usize;
		// Whether the last command is a glyph run of this line the next one
		// may join (nothing painted between them).
		let mut joined = false;
		for (ri, run) in line.runs.iter().enumerate() {
			let si = run.span as usize;
			if si >= spans.len() || run.glyphs.is_empty() {
				continue;
			}
			if e
				.capture
				.is_some_and(|capture| capture.excludes(doc, inline.spans[si]))
			{
				continue;
			}
			if let Some(v) = view {
				let ink = gfx::Rect::new(dx + run.x, dy + line.y, run.width, line.height);
				if emit::outside(&ink.outset(reach(run.size)).outset_by(&info.effect_outsets), &v) {
					e.mark_culled();
					whole = false;
					continue;
				}
			}
			if !spans[si].ready {
				spans[si] = resolve(doc, e.fonts, root, inline, si, gfx::Vec2::new(bx, by), g, snap);
				if spans[si].positional {
					positional.push(si as u32);
				}
			}
			let info = &spans[si];
			if info.hidden {
				continue;
			}
			let top = inline_top(exact + run.baseline_shift, info.pad, snap[1], e.doc.scale);
			let base = top + info.pad;
			if line_decorations(e, info, run, dx, base, true) {
				joined = false;
			}
			let at = first + ri;
			let bake = &mut runs[at];
			let stroke = info.ink.stroke().and_then(|(style, color)| {
				let cached = strokes
					.entry(at)
					.or_insert_with(|| RunStroke::new(e.fonts, run, style));
				cached
					.as_ref()
					.map(|stroke| (stroke, gfx::Paint::Solid(color.fade(info.alpha))))
			});
			let origin = Vec2::new(dx, e.snap_y(base));
			if info.ink.stroke_first()
				&& let Some((stroke, paint)) = &stroke
			{
				stroke.draw(e.scene, origin, paint);
				joined = false;
			}
			let Some(paint) = &info.paint else {
				if !info.ink.stroke_first()
					&& let Some((stroke, paint)) = &stroke
				{
					stroke.draw(e.scene, origin, paint);
					joined = false;
				}
				if line_decorations(e, info, run, dx, base, false) {
					joined = false;
				}
				whole &= info.lines.iter().all(Option::is_none);
				continue;
			};
			let out = pen.bake(e, para, run, bake, glyphs, info, top);
			// Color glyphs in vibrant ink paint in duotone, a layer of their
			// own: no command joins across it, and no replay holds it.
			let duotone = e.open_duotone(run.font);
			if duotone {
				joined = false;
				whole = false;
			}
			if !memos.is_empty()
				&& extension::run_effects(
					doc,
					root,
					inline.spans[si],
					&mut memos[si],
					run,
					Affine2::from_translation(
						inline.origin + Vec2::Y * (line.baseline + run.baseline_shift),
					),
					effects,
				) {
				e.scene.glyphs_effects(out, effects, paint);
				joined = false;
				whole = false;
			} else if let Some(atoms) = highlighted.iter().find(|h| h.span == run.span) {
				// The run splits where ranges start and end, each part in its
				// paint and that paint's mask, as a span of its own would be.
				let mut at = 0;
				while at < out.len() {
					let atom = atoms.at(run.glyphs[at].cluster);
					let end = (at + 1..out.len())
						.find(|&i| atoms.at(run.glyphs[i].cluster) != atom)
						.unwrap_or(out.len());
					let part = &out[at..end];
					match atom.map(|i| &atoms.looks[i]) {
						Some(Tint { color: Some(color), mask, .. }) => {
							let paint = gfx::Paint::Solid(color.fade(info.alpha));
							match mask.filter(|&mask| mask != info.mask) {
								Some(mask) => {
									let part = pen.masked(e, para, run, at, part, mask, info.text_snap);
									e.scene.glyphs(&part, &paint);
								},
								None => e.scene.glyphs(part, &paint),
							}
						},
						_ => e.scene.glyphs(part, paint),
					}
					at = end;
				}
				joined = false;
			} else {
				if whole {
					replay.emits.push(Emit {
						run: (first + ri) as u32,
						len: run.glyphs.len() as u32,
						span: run.span,
						joined,
						line: li as u32,
						top,
					});
					let box_ = gfx::Rect::new(run.x, line.y, run.width, line.height);
					ink = Some(ink.map_or(box_, |i| i.union(&box_)));
				}
				if joined {
					e.scene.extend_glyphs(out, paint);
				} else {
					e.scene.glyphs(out, paint);
				}
				joined = true;
			}
			if duotone {
				e.scene.pop_layer();
				joined = false;
			}
			if !info.ink.stroke_first()
				&& let Some((stroke, paint)) = &stroke
			{
				stroke.draw(e.scene, origin, paint);
				joined = false;
			}
			if line_decorations(e, info, run, dx, base, false) {
				joined = false;
			}
		}
	}
	if whole && positional.is_empty() {
		replay.at = Some(ReplayAt::new(e, dx));
		replay.dy = dy;
		replay.ink = ink.unwrap_or_default();
	}
}

/// The glyph atlas remains in the font's coordinate system. A sideways
/// run rotates once, when composited, while a vertical font run already
/// has physical origins and is drawn directly.
fn vertical_paragraph(
	e: &mut Emitter<'_>,
	root: NodeId,
	inline: &layout::InlineLayout,
	baked: &mut ParagraphPaint,
	holder: Vec2,
	g: &BoxGeom,
	view: Option<gfx::Rect>,
	(highlighted, has_shadows): (&[Highlighted<'_>], bool),
) {
	let doc = e.doc;
	let para = &inline.paragraph;
	let origin = holder + inline.origin;
	let ParagraphPaint {
		spans, memos, positional, line_runs, runs, strokes, glyphs, effects, ..
	} = baked;
	let block = if para.writing_mode == text::WritingMode::VerticalRl {
		-Vec2::X
	} else {
		Vec2::X
	};
	for shadows in [true, false] {
		if shadows && !has_shadows {
			continue;
		}
		for (li, line) in para.lines.iter().enumerate() {
			let first = line_runs[li] as usize;
			for (ri, run) in line.runs.iter().enumerate() {
				let si = run.span as usize;
				let Some(info) = spans.get_mut(si) else {
					continue;
				};
				if run.glyphs.is_empty()
					|| e
						.capture
						.is_some_and(|capture| capture.excludes(doc, inline.spans[si]))
				{
					continue;
				}
				if !info.ready {
					*info = resolve(doc, e.fonts, root, inline, si, holder, g, e.snap);
					if info.positional {
						positional.push(si as u32);
					}
				}
				if info.hidden || (shadows && !info.ink.has_shadows()) {
					continue;
				}
				let bounds = para
					.physical_rect(gfx::Rect::new(run.x, line.y, run.width, line.height))
					.outset(reach(run.size) + info.ink.stroke_pad())
					+ origin;
				if view.is_some_and(|view| emit::outside(&bounds.outset_by(&info.ink.outsets()), &view))
				{
					e.mark_culled();
					continue;
				}
				let base = line.baseline + run.baseline_shift;
				let sideways = !run.upright;
				let at = origin + para.physical_point(run.x, base);
				let transform = sideways.then(|| {
					Affine2::from_cols(Vec2::Y, -Vec2::X, Vec2::new(e.snap_x(at.x), e.snap_y(at.y)))
				});
				let local =
					gfx::Rect::new(0.0, -run.size, run.width, run.size * 2.0).outset(reach(run.size));
				let scale = e.scale;
				let at = first + ri;
				let bake = &mut runs[at];
				let positioned = bake_vertical(e, para, line, run, bake, glyphs, info, origin);
				let stroke = info.ink.stroke().and_then(|(style, color)| {
					let cached = strokes.entry(at).or_insert_with(|| {
						Some(RunStroke::from_path(vertical_outline(e.fonts, para, line, run)?, style))
					});
					cached
						.as_ref()
						.map(|stroke| (stroke, gfx::Paint::Solid(color.fade(info.alpha))))
				});
				if shadows {
					let color = e.fonts.vector_face_has_color(run.font);
					let decorations = info.lines.iter().any(Option::is_some);
					let stroked = stroke.is_some();
					info.ink.atlas_shadows(
						e.scene,
						bounds,
						1.0,
						e.offset,
						info.alpha,
						stroked || decorations,
						|scene, offset, paint| {
							if let Some(mut map) = transform {
								map.translation += offset;
								vertical_layer(scene, local, map, scale, |scene| {
									shifted_glyphs(scene, positioned, e.glyphs, Vec2::ZERO, paint, color);
								});
							} else {
								shifted_glyphs(scene, positioned, e.glyphs, offset, paint, color);
							}
							if let Some((stroke, _)) = &stroke {
								stroke.draw(scene, origin + offset, paint);
							}
							if decorations {
								vertical_decorations(
									scene,
									e.fonts,
									scale,
									para,
									info,
									line,
									run,
									origin + offset,
									None,
									Some(paint),
								);
							}
						},
					);
					continue;
				}
				vertical_decorations(
					e.scene,
					e.fonts,
					scale,
					para,
					info,
					line,
					run,
					origin,
					Some(true),
					None,
				);
				let draw_stroke = |scene: &mut gfx::Scene| {
					if let Some((stroke, paint)) = &stroke {
						stroke.draw(scene, origin, paint);
					}
				};
				if info.ink.stroke_first() {
					draw_stroke(e.scene);
				}
				if let Some(paint) = &info.paint {
					let map = Affine2::from_cols(
						Vec2::Y,
						block,
						inline.origin + para.physical_point(0.0, base),
					);
					let has_effects = !memos.is_empty()
						&& extension::run_effects(
							doc,
							root,
							inline.spans[si],
							&mut memos[si],
							run,
							map,
							effects,
						);
					if has_effects && sideways {
						for effect in effects.iter_mut() {
							*effect = effect.clockwise_local();
						}
					}
					let duotone = e.open_duotone(run.font);
					let atoms = highlighted.iter().find(|h| h.span == run.span);
					let mut start = 0;
					while start < positioned.len() {
						let highlight;
						let (end, paint) = if let Some(atoms) = atoms {
							let atom = atoms.at(run.glyphs[start].cluster);
							let end = (start + 1..positioned.len())
								.find(|&i| atoms.at(run.glyphs[i].cluster) != atom)
								.unwrap_or(positioned.len());
							let color = atom.and_then(|i| atoms.looks[i].color);
							highlight = color.map(|c| gfx::Paint::Solid(c.fade(info.alpha)));
							(end, highlight.as_ref().unwrap_or(paint))
						} else {
							(positioned.len(), paint)
						};
						let fx = if has_effects {
							effects.get(start..).unwrap_or_default()
						} else {
							&[]
						};
						let fx = &fx[..fx.len().min(end - start)];
						if let Some(map) = transform {
							let ink = fx.iter().fold(local, |ink, effect| {
								let growth = reach(run.size)
									* (effect.scale.abs().max_element() - 1.0).max(0.0)
									+ effect.blur.max(0.0) * 3.0;
								let moved = local.outset(growth) + effect.offset;
								ink.union(&moved)
							});
							vertical_layer(e.scene, ink, map, scale, |scene| {
								if matches!(paint, gfx::Paint::Solid(_)) {
									scene.glyphs_effects(&positioned[start..end], fx, paint);
								} else {
									let paint = paint.clockwise_local(-map.translation);
									scene.glyphs_effects(&positioned[start..end], fx, &paint);
								}
							});
						} else {
							e.scene.glyphs_effects(&positioned[start..end], fx, paint);
						}
						start = end;
					}
					if duotone {
						e.scene.pop_layer();
					}
				}
				if !info.ink.stroke_first() {
					draw_stroke(e.scene);
				}
				vertical_decorations(
					e.scene,
					e.fonts,
					scale,
					para,
					info,
					line,
					run,
					origin,
					Some(false),
					None,
				);
			}
		}
	}
}

fn bake_vertical<'a>(
	e: &mut Emitter<'_>,
	para: &text::Paragraph,
	line: &text::Line,
	run: &text::GlyphRun,
	bake: &mut RunPaint,
	glyphs: &'a mut Vec<gfx::GlyphInstance>,
	info: &SpanInfo,
	origin: Vec2,
) -> &'a [gfx::GlyphInstance] {
	if bake.start == RunPaint::UNBAKED.start {
		bake.start = glyphs.len() as u32;
		glyphs.resize(glyphs.len() + run.glyphs.len(), gfx::GlyphInstance {
			key: gfx::GlyphKey(0),
			x:   0.0,
			y:   0.0,
		});
	}
	let out = &mut glyphs[bake.start as usize..][..run.glyphs.len()];
	let (at, off) = if run.upright {
		(origin, e.offset)
	} else {
		(Vec2::ZERO, Vec2::ZERO)
	};
	let scale = e.scale;
	let x_key = ([at.x.to_bits(), scale.to_bits(), off.x.to_bits()], info.mask, info.text_snap);
	let y_key = [at.y.to_bits(), scale.to_bits(), off.y.to_bits(), 0];
	if bake.x != Some(x_key) {
		let keys = para.run_glyphs(e.fonts, run, info.mask, info.text_snap, scale);
		for (out, glyph) in out.iter_mut().zip(&run.glyphs) {
			let x = if run.upright {
				at.x + para.glyph_position(line, run, glyph).x
			} else {
				glyph.x - run.x
			};
			let (key, x) = keys.key(glyph, x * scale + off.x);
			out.key = gfx::GlyphKey(key.0);
			out.x = (x - off.x) / scale;
		}
		bake.x = Some(x_key);
	}
	if bake.y != Some(y_key) {
		let sign = if para.writing_mode == text::WritingMode::VerticalRl {
			1.0
		} else {
			-1.0
		};
		for (out, glyph) in out.iter_mut().zip(&run.glyphs) {
			let y = if run.upright {
				at.y + glyph.x
			} else {
				sign * glyph.y
			};
			out.y = emit::snap_raster(y, scale, off.y);
		}
		bake.y = Some(y_key);
	}
	out
}

fn vertical_layer(
	scene: &mut gfx::Scene,
	bounds: gfx::Rect,
	map: Affine2,
	scale: f32,
	draw: impl FnOnce(&mut gfx::Scene),
) {
	let mut layer = gfx::Layer::new(bounds);
	layer.transform = layer_map(map);
	layer.set_raster_grid(scale, Vec2::ZERO);
	scene.push_layer(layer);
	draw(scene);
	scene.pop_layer();
}

fn vertical_outline(
	fonts: &mut text::FontSystem,
	para: &text::Paragraph,
	line: &text::Line,
	run: &text::GlyphRun,
) -> Option<gfx::Path> {
	let mut path = PathBuilder::new();
	let basis = if run.upright {
		Affine2::IDENTITY
	} else {
		Affine2::from_cols(Vec2::Y, -Vec2::X, Vec2::ZERO)
	};
	let unmap = basis.inverse();
	fonts.append_glyph_outlines_with(
		run,
		basis,
		|glyph| unmap.transform_point2(para.glyph_position(line, run, glyph)),
		&mut path,
	);
	path.finish()
}

fn vertical_decorations(
	scene: &mut gfx::Scene,
	fonts: &mut text::FontSystem,
	scale: f32,
	para: &text::Paragraph,
	info: &SpanInfo,
	line: &text::Line,
	run: &text::GlyphRun,
	origin: Vec2,
	before: Option<bool>,
	tint: Option<&gfx::Paint>,
) {
	let metrics = &info.metrics;
	let center = line.baseline
		+ run.baseline_shift
		+ if run.upright {
			0.0
		} else {
			let offset = (metrics.descent - metrics.ascent) * 0.5;
			if para.writing_mode == text::WritingMode::VerticalRl {
				offset
			} else {
				-offset
			}
		};
	let half = f32::midpoint(metrics.ascent, metrics.descent);
	let thickness = emit::snap(metrics.underline_thickness.max(1.0 / scale), scale);
	let sign = if para.writing_mode == text::WritingMode::VerticalRl {
		-1.0
	} else {
		1.0
	};
	for kind in DecorationLine::ALL {
		if before.is_some_and(|before| kind.before_glyphs() != before) {
			continue;
		}
		let Some(decoration) = info.lines[kind as usize] else {
			continue;
		};
		let side = match kind {
			DecorationLine::Underline => half,
			DecorationLine::Overline => -half,
			DecorationLine::LineThrough => 0.0,
		};
		let block = center + side - thickness * 0.5;
		let Some(geometry) =
			DecorationGeometry::new(decoration.style, run.width, thickness * 0.5, thickness)
		else {
			continue;
		};
		let band = geometry.band();
		let color = gfx::Paint::Solid(decoration.color);
		let paint = tint.unwrap_or(&color);
		let map =
			Affine2::from_cols(Vec2::Y, Vec2::X * sign, para.physical_point(run.x, block) + origin);
		let mut gaps: SmallVec<[(f32, f32); 8]> = SmallVec::new();
		if kind == DecorationLine::Underline && info.skip_ink {
			let low = block + band.y;
			let high = block + band.bottom();
			let base = line.baseline + run.baseline_shift;
			if run.upright {
				for glyph in &run.glyphs {
					let Some(ink) = fonts.ink(run.font, glyph.glyph) else {
						continue;
					};
					let a = base + glyph.y + sign * ink.x * run.size;
					let b = base + glyph.y + sign * ink.right() * run.size;
					if low < a.max(b) && a.min(b) < high {
						gaps.push((
							glyph.x - run.x + ink.y * run.size - thickness,
							glyph.x - run.x + ink.bottom() * run.size + thickness,
						));
					}
				}
				gaps.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
			} else {
				let local_y = -sign;
				// For vertical-lr the sideways glyph's y grows toward block-start.
				let (a, b) = ((low - base) * local_y, (high - base) * local_y);
				gaps.extend(underline_gaps(fonts, run, -run.x, a.min(b), a.max(b), thickness, local_y));
			}
		}
		draw_decoration(scene, &geometry, map, gaps, paint);
	}
}

struct RunPen {
	dx:    f32,
	scale: f32,
	off:   Vec2,
	x_at:  [u32; 3],
}

impl RunPen {
	const fn new(e: &Emitter<'_>, dx: f32) -> Self {
		let (scale, off) = (e.scale, e.offset);
		Self { dx, scale, off, x_at: [dx.to_bits(), scale.to_bits(), off.x.to_bits()] }
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "persistent glyph atlas instances and snapping inputs"
	)]
	fn bake<'a>(
		&self,
		e: &mut Emitter<'_>,
		para: &text::Paragraph,
		run: &text::GlyphRun,
		bake: &mut RunPaint,
		glyphs: &'a mut Vec<gfx::GlyphInstance>,
		info: &SpanInfo,
		top: f32,
	) -> &'a [gfx::GlyphInstance] {
		if bake.start == RunPaint::UNBAKED.start {
			bake.start = glyphs.len() as u32;
			glyphs.resize(glyphs.len() + run.glyphs.len(), gfx::GlyphInstance {
				key: gfx::GlyphKey(0),
				x:   0.0,
				y:   0.0,
			});
		}
		let out = &mut glyphs[bake.start as usize..][..run.glyphs.len()];
		let (scale, ox, oy) = (self.scale, self.off.x, self.off.y);
		let keyed = (self.x_at, info.mask, info.text_snap);
		if bake.x != Some(keyed) {
			let run_glyphs = para.run_glyphs(e.fonts, run, info.mask, info.text_snap, scale);
			for (out, glyph) in out.iter_mut().zip(&run.glyphs) {
				let (key, pen) = run_glyphs.key(glyph, (self.dx + glyph.x) * scale + ox);
				out.key = gfx::GlyphKey(key.0);
				out.x = (pen - ox) / scale;
			}
			bake.x = Some(keyed);
		}
		let y_key = [top.to_bits(), info.pad.to_bits(), scale.to_bits(), oy.to_bits()];
		if bake.y != Some(y_key) {
			for (out, glyph) in out.iter_mut().zip(&run.glyphs) {
				out.y = e.snap_y(top + info.pad + glyph.y);
			}
			bake.y = Some(y_key);
		}
		out
	}

	/// The glyphs `part` of `run`, from its glyph `at` on, as [`Self::bake`]
	/// places them, rastered for `mask`.
	#[expect(clippy::too_many_arguments, reason = "the inputs of a baked run")]
	fn masked(
		&self,
		e: &mut Emitter<'_>,
		para: &text::Paragraph,
		run: &text::GlyphRun,
		at: usize,
		part: &[gfx::GlyphInstance],
		mask: text::GlyphMask,
		snap: text::TextSnap,
	) -> SmallVec<[gfx::GlyphInstance; 32]> {
		let (scale, ox) = (self.scale, self.off.x);
		let keys = para.run_glyphs(e.fonts, run, mask, snap, scale);
		part
			.iter()
			.zip(&run.glyphs[at..])
			.map(|(out, glyph)| {
				let (key, pen) = keys.key(glyph, (self.dx + glyph.x) * scale + ox);
				gfx::GlyphInstance { key: gfx::GlyphKey(key.0), x: (pen - ox) / scale, y: out.y }
			})
			.collect()
	}
}

/// Shadow lists paint before foreground ink. The list belongs to a span, not
/// to the fallback font runs that make it up; their masks share each blur.
#[expect(
	clippy::too_many_arguments,
	reason = "same paragraph layout, clip and raster context as foreground emission"
)]
fn paragraph_shadows(
	e: &mut Emitter<'_>,
	root: NodeId,
	inline: &layout::InlineLayout,
	baked: &mut ParagraphPaint,
	lines: &Range<usize>,
	g: &BoxGeom,
	holder: Vec2,
	dy: f32,
	view: Option<gfx::Rect>,
	pen: &RunPen,
) {
	let doc = e.doc;
	let para = &inline.paragraph;
	let ParagraphPaint { spans, positional, line_runs, runs, strokes, glyphs, shadow_runs, .. } =
		baked;
	shadow_runs.clear();
	for li in lines.clone() {
		let line = &para.lines[li];
		let first = line_runs[li] as usize;
		for (ri, run) in line.runs.iter().enumerate() {
			let si = run.span as usize;
			let Some(info) = spans.get_mut(si) else {
				continue;
			};
			if run.glyphs.is_empty()
				|| e
					.capture
					.is_some_and(|capture| capture.excludes(doc, inline.spans[si]))
			{
				continue;
			}
			if !info.ready {
				*info = resolve(doc, e.fonts, root, inline, si, holder, g, e.snap);
				if info.positional {
					positional.push(si as u32);
				}
			}
			if !info.ink.has_shadows() || info.hidden || info.alpha <= 0.0 {
				continue;
			}
			let bounds = gfx::Rect::new(pen.dx + run.x, dy + line.y, run.width, line.height)
				.outset(reach(run.size) + info.ink.stroke_pad());
			if view.is_some_and(|view| emit::outside(&info.ink.shadow_bounds(bounds), &view)) {
				e.mark_culled();
				continue;
			}
			let top =
				inline_top(dy + line.baseline + run.baseline_shift, info.pad, e.snap[1], doc.scale);
			let bake = &mut runs[first + ri];
			pen.bake(e, para, run, bake, glyphs, info, top);
			if let Some((stroke, _)) = info.ink.stroke() {
				strokes
					.entry(first + ri)
					.or_insert_with(|| RunStroke::new(e.fonts, run, stroke));
			}
			shadow_runs.push(ShadowRun {
				run: first + ri,
				len: run.glyphs.len(),
				span: si,
				line: li as u32,
				bounds,
				base: top + info.pad,
				color_face: e.fonts.vector_face_has_color(run.font),
			});
		}
	}
	for group in shadow_runs.chunk_by(|a, b| a.span == b.span) {
		let info = &spans[group[0].span];
		let bounds = group[1..]
			.iter()
			.fold(group[0].bounds, |b, run| b.union(&run.bounds));
		let stroked = !strokes.is_empty()
			&& group
				.iter()
				.any(|run| strokes.get(&run.run).is_some_and(Option::is_some));
		let decorations = info.lines.iter().any(Option::is_some);
		let raster = (e.scale, e.offset.y);
		info.ink.atlas_shadows(
			e.scene,
			bounds,
			1.0,
			e.offset,
			info.alpha,
			stroked || decorations,
			|scene, offset, paint| {
				for run in group {
					let bake = &runs[run.run];
					let out = &glyphs[bake.start as usize..][..run.len];
					shifted_glyphs(scene, out, e.glyphs, offset, paint, run.color_face);
					if stroked && let Some(Some(stroke)) = strokes.get(&run.run) {
						let baseline = emit::snap_raster(run.base, raster.0, raster.1);
						stroke.draw(scene, Vec2::new(pen.dx, baseline) + offset, paint);
					}
					if decorations {
						let layout = layout_run(inline, line_runs, run.line, run.run);
						draw_line_decorations(
							scene,
							e.fonts,
							raster,
							info,
							layout,
							pen.dx,
							run.base,
							None,
							Some((offset, paint)),
						);
					}
				}
			},
		);
	}
}

/// Glyph run `at` (of all the paragraph's runs, in line order) of line
/// `line` of `inline`, `line_runs` the index of each line's first run.
fn layout_run<'a>(
	inline: &'a layout::InlineLayout,
	line_runs: &[u32],
	line: u32,
	at: usize,
) -> &'a text::GlyphRun {
	let line = line as usize;
	&inline.paragraph.lines[line].runs[at - line_runs[line] as usize]
}

/// Where the top of a span's inline box, the baseline `exact` less the
/// box's top padding and border `pad`, lands in the scene: its glyphs paint
/// `pad` below it, their y then snapped to device pixels
/// ([`Emitter::snap_y`]). A padded inline box's top snaps to whole device px
/// from the snapping origin `origin` like its background, which its text keeps
/// its place in. Any other text keeps its exact baseline and snaps to device
/// pixels alone, as Blink rounds a text fragment's top to the layout unit (a
/// device pixel): never further than half a device pixel from where layout
/// put it.
fn inline_top(exact: f32, pad: f32, origin: f32, scale: f32) -> f32 {
	if pad > 0.0 {
		geometry::snap_from(exact - pad, origin, scale)
	} else {
		exact
	}
}

/// Paints one layer of the run's decorations. Only the underline skips ink.
fn line_decorations(
	e: &mut Emitter<'_>,
	info: &SpanInfo,
	run: &text::GlyphRun,
	dx: f32,
	base: f32,
	before: bool,
) -> bool {
	if !info.has_lines {
		return false;
	}
	draw_line_decorations(
		e.scene,
		e.fonts,
		(e.scale, e.offset.y),
		info,
		run,
		dx,
		base,
		Some(before),
		None,
	)
}

#[expect(
	clippy::too_many_arguments,
	reason = "shared line coverage for foreground and the shadow source"
)]
fn draw_line_decorations(
	scene: &mut gfx::Scene,
	fonts: &mut text::FontSystem,
	raster: (f32, f32),
	info: &SpanInfo,
	run: &text::GlyphRun,
	dx: f32,
	base: f32,
	before: Option<bool>,
	tint: Option<(Vec2, &gfx::Paint)>,
) -> bool {
	let mut painted = false;
	let x = dx + run.x;
	let width = run.width;
	let metrics = &info.metrics;
	let scale = raster.0;
	for line in DecorationLine::ALL {
		if before.is_some_and(|before| line.before_glyphs() != before) {
			continue;
		}
		let Some(decoration) = info.lines[line as usize] else {
			continue;
		};
		let thickness =
			emit::snap(metrics.underline_thickness.max(1.0 / scale), scale).max(1.0 / scale);
		let offset = match line {
			DecorationLine::Underline => metrics.underline_offset,
			DecorationLine::Overline => -metrics.ascent - thickness * 0.5,
			DecorationLine::LineThrough => -metrics.x_height * 0.5 - thickness * 0.5,
		};
		let top = emit::snap_raster(base + offset, scale, raster.1);
		let Some(geometry) =
			DecorationGeometry::new(decoration.style, width, thickness * 0.5, thickness)
		else {
			continue;
		};
		let band = geometry.band();
		let gaps = if line == DecorationLine::Underline && info.skip_ink {
			underline_gaps(
				fonts,
				run,
				dx,
				top - base + band.y,
				top - base + band.bottom(),
				thickness,
				1.0,
			)
		} else {
			SmallVec::new()
		};
		let paint = gfx::Paint::Solid(decoration.color);
		let (shift, paint) = tint.unwrap_or((Vec2::ZERO, &paint));
		let origin = Vec2::new(x, top) + shift;
		painted |= draw_decoration(
			scene,
			&geometry,
			Affine2::from_translation(origin),
			gaps.into_iter().map(|(a, b)| (a - x, b - x)),
			paint,
		);
	}
	painted
}

fn draw_decoration(
	scene: &mut gfx::Scene,
	geometry: &DecorationGeometry,
	map: Affine2,
	gaps: impl IntoIterator<Item = (f32, f32)>,
	paint: &gfx::Paint,
) -> bool {
	let mut painted = false;
	let band = geometry.band();
	let mut path = PathBuilder::new();
	let mut from = band.x;
	for (a, b) in gaps
		.into_iter()
		.chain(std::iter::once((band.right(), band.right())))
	{
		let visible = from..a.min(band.right());
		if visible.end > visible.start {
			if let Some(rect) = geometry.solid_rect(visible.clone()) {
				let rect = if map.matrix2 == Affine2::IDENTITY.matrix2 {
					rect + map.translation
				} else {
					rect.transform(&map)
				};
				scene.fill(rect, gfx::Radii::ZERO, paint);
				painted = true;
			} else {
				geometry.append_slice(visible, Affine2::IDENTITY, &mut path);
			}
		}
		from = from.max(b);
		if from >= band.right() {
			break;
		}
	}
	if let Some(path) = path.finish() {
		scene.fill_path(&path, FillRule::NonZero, map, paint);
		painted = true;
	}
	painted
}

/// Where an underline from `top` to `bottom` (px below the baseline) skips
/// the ink of `run`'s glyphs (`text-decoration-skip-ink: auto`): each
/// glyph's ink across the band, widened by `clearance` either side, in
/// scene x (the paragraph's left edge at `dx`), sorted and merged.
fn underline_gaps(
	fonts: &mut text::FontSystem,
	run: &text::GlyphRun,
	dx: f32,
	top: f32,
	bottom: f32,
	clearance: f32,
	glyph_y_scale: f32,
) -> SmallVec<[(f32, f32); 8]> {
	let mut gaps: SmallVec<[(f32, f32); 8]> = SmallVec::new();
	if run.size <= 0.0 {
		return gaps;
	}
	for glyph in &run.glyphs {
		let y = glyph_y_scale * glyph.y;
		let (band_top, band_bottom) = ((top - y) / run.size, (bottom - y) / run.size);
		if let Some((left, right)) = fonts.ink_across(run.font, glyph.glyph, band_top, band_bottom) {
			let pen = dx + glyph.x;
			gaps.push((pen + left * run.size - clearance, pen + right * run.size + clearance));
		}
	}
	gaps.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
	let mut merged: SmallVec<[(f32, f32); 8]> = SmallVec::new();
	for (start, end) in gaps {
		match merged.last_mut() {
			Some(last) if start <= last.1 => last.1 = last.1.max(end),
			_ => merged.push((start, end)),
		}
	}
	merged
}

/// The ranges of one of a paragraph's spans painted in custom highlights
/// ([`crate::TextHighlight`]), each in its `::highlight()` style.
struct Highlighted<'a> {
	/// The span, by its index in the paragraph.
	span:  u32,
	/// The ranges, in text order.
	atoms: &'a [crate::TextHighlight],
	/// Where a field's preedit is spliced into the shown text, and its length.
	caret: usize,
	shift: usize,
	/// How each range paints.
	looks: SmallVec<[Tint; 8]>,
}

/// How a highlighted range paints.
struct Tint {
	/// Its glyphs' color (`None`: the text's own).
	color: Option<Rgba>,
	back:  Rgba,
	/// The coverage mask its color takes, as text of that color has
	/// (`None`: the text's own; a field's ranges keep it).
	mask:  Option<text::GlyphMask>,
}

/// The highlighted spans of paragraph `inline`, which `root` lays out.
fn highlighted<'a>(
	doc: &'a Document,
	root: NodeId,
	inline: &layout::InlineLayout,
) -> SmallVec<[Highlighted<'a>; 1]> {
	let n = doc.node(root);
	if n.tag().is_some_and(Tag::is_text_field) {
		return Highlighted::new(doc, root, 0, doc.field_highlights(root))
			.into_iter()
			.collect();
	}
	if doc.text_highlights.is_empty() {
		return SmallVec::new();
	}
	inline
		.spans
		.iter()
		.enumerate()
		.filter_map(|(span, &text)| {
			Highlighted::new(doc, text, span as u32, doc.text_highlights(text))
		})
		.collect()
}

impl<'a> Highlighted<'a> {
	/// `atoms` of span `span`, the text of `node` (a field, or a text node);
	/// `None` when there are none or no highlight style of theirs changes how
	/// they paint.
	fn new(
		doc: &'a Document,
		node: NodeId,
		span: u32,
		atoms: &'a [crate::TextHighlight],
	) -> Option<Self> {
		if atoms.is_empty() {
			return None;
		}
		let n = doc.node(node);
		let field = !n.is_text();
		let host = doc
			.inclusive_ancestors(node)
			.map(|id| doc.node(id))
			.find(|n| field || !n.style.pseudo.highlights.is_empty())?;
		let looks: SmallVec<[Tint; 8]> = atoms
			.iter()
			.map(|atom| {
				let Some((_, style)) = host
					.style
					.pseudo
					.highlights
					.iter()
					.find(|(h, _)| *h == atom.highlight)
				else {
					return Tint { color: None, back: Rgba::TRANSPARENT, mask: None };
				};
				let color = match style.get(Property::Color) {
					Value::Color(c) => Some(*c),
					_ => None,
				};
				let mask = color
					.filter(|_| !field)
					.map(|c| convert::glyph_mask(&n.style.computed, &gfx::Paint::Solid(c)));
				Tint { color, back: style.color(Property::BackgroundColor), mask }
			})
			.collect();
		if looks
			.iter()
			.all(|look| look.color.is_none() && look.back.a() <= 0.0)
		{
			return None;
		}
		let field = n.input.field();
		Some(Self {
			span,
			atoms,
			caret: field.caret,
			shift: field.preedit.as_ref().map_or_default(|p| p.text.len()),
			looks,
		})
	}

	/// The atom whose glyph cluster sits at shown byte offset `cluster`, if
	/// any (the preedit is no atom's).
	fn at(&self, cluster: u32) -> Option<usize> {
		let at = cluster as usize;
		let at = if at >= self.caret + self.shift {
			at - self.shift
		} else if at >= self.caret && self.shift > 0 {
			return None;
		} else {
			at
		};
		self.atoms.iter().position(|a| a.range.contains(&at))
	}

	/// Paints the highlight backgrounds of the atoms, under the selection's,
	/// with the paragraph at `(dx, dy)`.
	fn backgrounds(&self, e: &mut Emitter<'_>, para: &text::Paragraph, dx: f32, dy: f32) {
		let display = |at: usize| if at > self.caret { at + self.shift } else { at };
		for (atom, &Tint { back, .. }) in self.atoms.iter().zip(&self.looks) {
			if back.a() <= 0.0 {
				continue;
			}
			let (from, to) = (display(atom.range.start), display(atom.range.end));
			for r in para.selection_rects((self.span, from), (self.span, to)) {
				e.scene
					.fill(r.translate(dx, dy), gfx::Radii::ZERO, &gfx::Paint::Solid(back));
			}
		}
	}
}

/// [`Document::capture_glyphs`].
pub fn capture_glyphs(doc: &mut Document, target: NodeId) -> GlyphSnapshot {
	let anchor = if doc.node(target).layout.has_box {
		target
	} else {
		layout::inline_layout(doc, target).map_or_else(
			|| {
				doc.inclusive_ancestors(target)
					.find(|&id| doc.node(id).layout.has_box)
					.unwrap_or(target)
			},
			|(owner, _)| owner,
		)
	};
	let mut holders = Vec::new();
	let mut seen = HashSet::default();
	if let Some((holder, _)) = layout::inline_layout(doc, target) {
		holders.push(holder);
		seen.insert(holder);
	}
	let mut stack = vec![target];
	while let Some(id) = stack.pop() {
		let node = doc.node(id);
		if (node.layout.inline.is_some() || !node.layout.anonymous.is_empty()) && seen.insert(id) {
			holders.push(id);
		}
		stack.extend(node.children.iter().rev().copied());
	}
	let mut snapshot =
		GlyphSnapshot { anchor, clusters: Vec::new(), lookup: HashMap::default(), len: 0 };
	let mut fonts = std::mem::take(&mut doc.fonts);
	for holder in holders {
		let relative = doc.relative_origin(holder, anchor);
		let geom = BoxGeom::of(doc, holder, relative, stencil_math::Vec2::ZERO, doc.scale);
		let n = doc.node(holder);
		for inline in n
			.layout
			.inline
			.as_deref()
			.into_iter()
			.chain(&n.layout.anonymous)
		{
			for line in &inline.paragraph.lines {
				for run in &line.runs {
					let Some(&span) = inline.spans.get(run.span as usize) else {
						continue;
					};
					if !doc.inclusive_ancestors(span).any(|id| id == target) {
						continue;
					}
					let info = resolve(
						doc,
						&mut fonts,
						holder,
						inline,
						run.span as usize,
						relative,
						&geom,
						stencil_math::Vec2::ZERO,
					);
					if info.hidden {
						continue;
					}
					let Some(paint) = info.paint else {
						continue;
					};
					let paint = Rc::new(paint);
					// A secret field's glyphs are masks, one per character.
					let secret = doc.is_secret(span);
					let source = match &doc.node(span).kind {
						crate::NodeKind::Text(value) => value.as_str(),
						_ if doc.node(span).tag().is_some_and(Tag::is_text_field) => {
							doc.node(span).input.field().value.as_str()
						},
						_ => "",
					};
					// Cluster IDs are source byte offsets, even when visual bidi
					// order decreases. A sorted boundary list also includes the
					// complete multi-grapheme range of a ligature.
					let mut boundaries: Vec<_> = run.glyphs.iter().map(|g| g.cluster as usize).collect();
					boundaries.push(run.text_range.end);
					boundaries.sort_unstable();
					boundaries.dedup();
					for glyph in &run.glyphs {
						let start = glyph.cluster as usize;
						let end = boundaries
							.get(boundaries.partition_point(|&b| b <= start))
							.copied()
							.unwrap_or(run.text_range.end);
						let key = (span, glyph.cluster);
						let ci = if let Some(&ci) = snapshot.lookup.get(&key) {
							ci
						} else {
							let ci = snapshot.clusters.len();
							snapshot.lookup.insert(key, ci);
							snapshot.clusters.push(GlyphCluster {
								node:   span,
								source: start..end,
								text:   if secret {
									crate::a11y::text::MASK.to_string()
								} else {
									source.get(start..end).unwrap_or("").to_owned()
								},
								first:  snapshot.len,
								glyphs: Vec::new(),
							});
							ci
						};
						snapshot.clusters[ci].glyphs.push(CapturedGlyph {
							glyph:        *glyph,
							font:         run.font,
							size:         run.size,
							at:           relative
								+ inline.origin
								+ inline.paragraph.glyph_position(line, run, glyph),
							sideways:     inline.paragraph.writing_mode.is_vertical() && !run.upright,
							mask:         info.mask,
							text_snap:    info.text_snap,
							paint:        Rc::clone(&paint),
							paint_offset: stencil_math::Vec2::ZERO,
							effect:       gfx::GlyphEffect::default(),
						});
						snapshot.len += 1;
					}
				}
			}
		}
	}
	doc.fonts = fonts;
	snapshot
}

/// Whether text-field `root` is showing its placeholder.
fn showing_placeholder(doc: &Document, root: NodeId) -> bool {
	let n = doc.node(root);
	n.tag().is_some_and(Tag::is_text_field)
		&& n.input.field().value.is_empty()
		&& n.input.field().preedit.is_none()
		&& doc.attr(root, "placeholder").is_some()
}

fn span_style_id(doc: &Document, root: NodeId, span: NodeId) -> NodeId {
	let node = doc.node(span);
	if node.is_text() {
		node.parent.unwrap_or(root)
	} else {
		span
	}
}

fn span_color(doc: &Document, root: NodeId, span: NodeId, style: &ComputedStyle) -> Rgba {
	let color = style.color(Property::Color);
	if span == root && showing_placeholder(doc, root) {
		doc.node(root)
			.style
			.pseudo
			.placeholder
			.as_ref()
			.map_or_else(|| color.fade(0.5), |p| p.color(Property::Color))
	} else {
		color
	}
}

/// Resolves paint data of span `si` (style, decorations propagated from
/// inline ancestors, inline opacity, `background-clip: text`) of paragraph
/// `inline` whose holder border box is at `holder`, snapped from `snap`.
fn resolve(
	doc: &Document,
	fonts: &mut text::FontSystem,
	root: NodeId,
	inline: &layout::InlineLayout,
	si: usize,
	holder: gfx::Vec2,
	g: &BoxGeom,
	snap: stencil_math::Vec2,
) -> SpanInfo {
	let span = inline.spans[si];
	let style_of = span_style_id(doc, root, span);
	let own = &*doc.node(style_of).style.computed;
	let color = span_color(doc, root, span, own);
	let mut alpha = 1.0;
	let mut decorations = [None; 3];
	let mut clip_paint = None;
	let mut positional = false;
	let mut pad = None;
	let percent_base = doc.node(root).layout.width;
	let mut at = Some(style_of);
	while let Some(el) = at {
		let es = &*doc.node(el).style.computed;
		if pad.is_none() && el != root && !doc.node(el).layout.has_box {
			let top = es.px(Property::PaddingTop, percent_base)
				+ border_width(es, Property::BorderTopWidth, Property::BorderTopStyle);
			if top != 0.0 {
				pad = Some(top);
			}
		}
		if let Value::Keywords(lines) = es.get(Property::TextDecorationLine) {
			let decoration = LineDecoration {
				color: es.color(Property::TextDecorationColor),
				style: es
					.keyword(Property::TextDecorationStyle)
					.and_then(|keyword| keyword.name().parse().ok())
					.unwrap_or_default(),
			};
			for k in lines.iter() {
				let line = match k {
					Keyword::Underline => DecorationLine::Underline,
					Keyword::Overline => DecorationLine::Overline,
					Keyword::LineThrough => DecorationLine::LineThrough,
					_ => continue,
				};
				decorations[line as usize].get_or_insert(decoration);
			}
		}
		if clip_paint.is_none() && background::clips_to_text(es) {
			positional = true;
			clip_paint = if el == root {
				background::text_paint(es, g)
			} else if !doc.node(el).layout.has_box {
				inline.span_rects(el).next().and_then(|r| {
					let border = r + holder;
					let (widths, padding) = inline_insets(es, percent_base);
					background::text_paint(
						es,
						&inline_geom(es, border, widths, padding, snap, doc.scale),
					)
				})
			} else {
				None
			};
		}
		if el == root {
			break;
		}
		alpha *= convert::opacity(es);
		at = doc.parent(el);
	}
	// Blink draws `background-clip: text` as a black text clip.
	let luminance = if clip_paint.is_some() {
		Rgba::new(0.0, 0.0, 0.0, 1.0)
	} else {
		color
	};
	let mask = convert::glyph_mask(own, &gfx::Paint::Solid(luminance));
	let paint = clip_paint.or_else(|| {
		let c = color.fade(alpha);
		(c.a() > 0.0).then_some(gfx::Paint::Solid(c))
	});
	let lines = decorations.map(|decoration| {
		decoration.and_then(|mut decoration| {
			decoration.color = decoration.color.fade(alpha);
			(decoration.color.a() > 0.0).then_some(decoration)
		})
	});
	let has_lines = lines.iter().any(Option::is_some);
	let metrics = if has_lines {
		fonts.metrics(&style::text_style(own))
	} else {
		text::FontMetrics::default()
	};
	SpanInfo {
		ready: true,
		positional,
		paint,
		mask,
		ink: TextInk::with_color(own, color),
		alpha,
		text_snap: style::text_snap(own),
		hidden: convert::hidden(own),
		lines,
		has_lines,
		skip_ink: own.keyword(Property::TextDecorationSkipInk) != Some(Keyword::None),
		metrics,
		pad: pad.unwrap_or(0.0),
	}
}

/// The used width of a border side: `width` unless side style `style` is
/// `none` or `hidden`.
fn border_width(style: &ComputedStyle, width: Property, side: Property) -> f32 {
	if matches!(style.keyword(side), Some(Keyword::None | Keyword::Hidden) | None) {
		0.0
	} else {
		style.px(width, 0.0)
	}
}

/// Border widths and padding `[t, r, b, l]` of inline element `style`, its
/// percentages against `percent_base`.
///
/// [`reads_percent_base`] tells whether `percent_base` matters.
fn inline_insets(style: &ComputedStyle, percent_base: f32) -> (gfx::Insets, gfx::Insets) {
	(
		gfx::Insets::new(
			border_width(style, Property::BorderTopWidth, Property::BorderTopStyle),
			border_width(style, Property::BorderRightWidth, Property::BorderRightStyle),
			border_width(style, Property::BorderBottomWidth, Property::BorderBottomStyle),
			border_width(style, Property::BorderLeftWidth, Property::BorderLeftStyle),
		),
		gfx::Insets::new(
			style.px(Property::PaddingTop, percent_base),
			style.px(Property::PaddingRight, percent_base),
			style.px(Property::PaddingBottom, percent_base),
			style.px(Property::PaddingLeft, percent_base),
		),
	)
}

/// Whether [`inline_insets`] of `style` reads its percent base: a padding
/// not resolved to px (a percentage, or a `calc()` holding one).
fn reads_percent_base(style: &ComputedStyle) -> bool {
	[Property::PaddingTop, Property::PaddingRight, Property::PaddingBottom, Property::PaddingLeft]
		.into_iter()
		.any(|p| matches!(style.get(p), Value::Length(l) if !matches!(l, Length::Px(_))))
}

/// Box geometry of an inline fragment `border`, pixel-snapped from `at`,
/// with the element's border `widths` and `padding` ([`inline_insets`]).
fn inline_geom(
	style: &ComputedStyle,
	border: gfx::Rect,
	widths: gfx::Insets,
	padding: gfx::Insets,
	at: stencil_math::Vec2,
	scale: f32,
) -> BoxGeom {
	let border = geometry::snap_rect(border, at, scale);
	BoxGeom {
		border,
		radii: convert::radii(style, border.w, border.h),
		widths,
		padding,
		lines: None,
	}
}

/// Whether an inline element paints any box decoration.
fn decorated(style: &ComputedStyle) -> bool {
	style.color(Property::BackgroundColor).a() > 0.0
		|| matches!(style.get(Property::BackgroundImage), Value::Images(l) if l.iter().any(|i| *i != crate::css::Image::None))
		|| !convert::shadows(style).is_empty()
		|| [
			Property::BorderTopStyle,
			Property::BorderRightStyle,
			Property::BorderBottomStyle,
			Property::BorderLeftStyle,
		]
		.iter()
		.any(|p| !matches!(style.keyword(*p), Some(Keyword::None | Keyword::Hidden) | None))
}

/// Lists the inline elements of paragraph `inline` of IFC root `root` (the
/// ancestors of its spans below `root` generating no box of their own)
/// into `nodes`, outermost first.
fn inline_elements(
	doc: &Document,
	root: NodeId,
	inline: &layout::InlineLayout,
	nodes: &mut Vec<NodeId>,
) {
	nodes.clear();
	// The ancestors below `root` of the previous span (itself when not text),
	// outermost first. Spans come in tree order, so the ancestors of a span
	// listed before are those it shares with the previous one: the walk up
	// stops at the first of these, in a few steps.
	let mut open: SmallVec<[NodeId; 16]> = SmallVec::new();
	let mut fresh: SmallVec<[NodeId; 16]> = SmallVec::new();
	for &span in &inline.spans {
		let sn = doc.node(span);
		let mut at = if sn.is_text() { sn.parent } else { Some(span) };
		let mut kept = 0;
		while let Some(el) = at {
			if el == root {
				break;
			}
			if let Some(i) = open.iter().rposition(|&o| o == el) {
				kept = i + 1;
				break;
			}
			fresh.push(el);
			at = doc.node(el).parent;
		}
		open.truncate(kept);
		for &el in fresh.iter().rev() {
			open.push(el);
			if !doc.node(el).layout.has_box {
				nodes.push(el);
			}
		}
		fresh.clear();
	}
}

/// Paints backgrounds, shadows and borders of the inline elements of the
/// paragraph, outermost first, one box per retained line fragment, but for
/// fragments wholly outside `view`.
fn decorate_inline(
	e: &mut Emitter<'_>,
	info: &ParagraphInfo,
	vertical: bool,
	bx: f32,
	by: f32,
	view: Option<gfx::Rect>,
) {
	let doc = e.doc;
	for decoration in &info.decorations {
		if e.outside_capture(decoration.node) {
			continue;
		}
		let style = &*doc.node(decoration.node).style.computed;
		let rects = &info.rects[decoration.rects.clone()];
		for (i, r) in rects.iter().enumerate() {
			let border = r.translate(bx, by);
			if view.is_some_and(|v| emit::outside(&border.outset(decoration.spill), &v)) {
				e.mark_culled();
				continue;
			}
			let mut geo =
				inline_geom(style, border, decoration.widths, decoration.padding, e.snap, e.doc.scale);
			slice(&mut geo, vertical, i > 0, i + 1 < rects.len());
			emit::paint_decorations(e, decoration.node, style, &geo, true);
		}
	}
}

/// Cuts line fragment `geo` of an inline element at the sides where lines
/// broke it, as `box-decoration-break: slice` (the initial value) does: no
/// border, padding or rounded corner there. `start` and `end` say whether
/// the line-start and line-end sides were cut: left and right in horizontal
/// text, top and bottom in vertical. Fragments come one per line, so all
/// but the first are cut at the start and all but the last at the end.
const fn slice(geo: &mut BoxGeom, vertical: bool, start: bool, end: bool) {
	let BoxGeom { widths, padding, radii, .. } = geo;
	let z = Vec2::ZERO;
	if vertical {
		if start {
			(widths.top, padding.top, radii.tl, radii.tr) = (0.0, 0.0, z, z);
		}
		if end {
			(widths.bottom, padding.bottom, radii.bl, radii.br) = (0.0, 0.0, z, z);
		}
	} else {
		if start {
			(widths.left, padding.left, radii.tl, radii.bl) = (0.0, 0.0, z, z);
		}
		if end {
			(widths.right, padding.right, radii.tr, radii.br) = (0.0, 0.0, z, z);
		}
	}
}

/// The `::selection` background for text styled by element `el`.
fn selection_color(e: &Emitter<'_>, el: NodeId) -> Rgba {
	let n = e.doc.node(el);
	n.style
		.pseudo
		.selection
		.as_ref()
		.map(|s| s.color(Property::BackgroundColor))
		.filter(|c| c.a() > 0.0)
		.unwrap_or_else(|| convert::accent(&n.style.computed, 0.22))
}

/// Paints document selection highlights over text spans, and the focused
/// field's selection.
fn selections(e: &mut Emitter<'_>, root: NodeId, inline: &layout::InlineLayout, dx: f32, dy: f32) {
	let doc = e.doc;
	let para = &inline.paragraph;
	let n = doc.node(root);
	if n.tag().is_some_and(Tag::is_text_field) {
		let field = n.input.field();
		// The host's text interaction draws the selection of a field it
		// edits.
		if doc.input.focused != Some(root)
			|| field.anchor == field.caret
			|| showing_placeholder(doc, root)
			|| doc.host_interacts(root)
		{
			return;
		}
		let color = selection_color(e, root);
		for r in para.selection_rects((0, field.anchor), (0, field.caret)) {
			e.scene
				.fill(r.translate(dx, dy), gfx::Radii::ZERO, &gfx::Paint::Solid(color));
		}
		return;
	}
	let Some(bounds) = e.selection.as_ref() else {
		return;
	};
	let (start, end) = bounds.ends();
	let single = (start.node == end.node).then_some(start.node);
	if single.is_none() && bounds.excludes_subtree(doc, root) {
		return;
	}
	for (i, &span) in inline.spans.iter().enumerate() {
		if single.is_some_and(|node| node != span) {
			continue;
		}
		let sn = doc.node(span);
		if !sn.is_text() {
			continue;
		}
		let Some((a, b)) = bounds.range_in(doc, span) else {
			continue;
		};
		if a >= b {
			continue;
		}
		let color = selection_color(e, sn.parent.unwrap_or(root));
		for r in para.selection_rects((i as u32, a), (i as u32, b)) {
			e.scene
				.fill(r.translate(dx, dy), gfx::Radii::ZERO, &gfx::Paint::Solid(color));
		}
	}
}

/// Paints the misspelled words of text field `root`
/// ([`input::spelling`]): a row of dots under each, just below the baseline
/// (kept inside the line box), in the `text-decoration-color` of its
/// `::spelling-error`.
fn spelling_marks(
	e: &mut Emitter<'_>,
	root: NodeId,
	inline: &layout::InlineLayout,
	bx: f32,
	by: f32,
) {
	let doc = e.doc;
	let ranges = input::spelling::shown(doc, root);
	if ranges.is_empty() {
		return;
	}
	let n = doc.node(root);
	let style = &*n.style.computed;
	let color = n
		.style
		.pseudo
		.spelling_error
		.as_ref()
		.map_or(input::spelling::MARK_COLOR, |s| s.color(Property::TextDecorationColor));
	let paint = gfx::Paint::Solid(color);
	let metrics = e.fonts.metrics(&style::text_style(style));
	let para = &inline.paragraph;
	let (dx, dy) = (bx + inline.origin[0], by + inline.origin[1]);
	// The paragraph shows the value with the preedit spliced in at the caret.
	let field = n.input.field();
	let (caret, shift) = (field.caret, field.preedit.as_ref().map_or_default(|p| p.text.len()));
	let display = |at: usize| if at > caret { at + shift } else { at };
	for range in ranges {
		for r in para.logical_selection_rects((0, display(range.start)), (0, display(range.end))) {
			let mid = r.center().y;
			let Some(line) = para
				.lines
				.iter()
				.find(|l| mid >= l.y && mid < l.y + l.height)
			else {
				continue;
			};
			let top = (line.baseline + metrics.underline_offset)
				.min(line.y + line.height - SPELLING_DOT)
				.max(line.baseline);
			let count = ((r.w + SPELLING_PITCH - SPELLING_DOT) / SPELLING_PITCH)
				.floor()
				.max(1.0);
			let span = (count - 1.0).mul_add(SPELLING_PITCH, SPELLING_DOT);
			let start = r.x + (r.w - span) * 0.5;
			for i in 0..count as u32 {
				let dot = para
					.physical_rect(gfx::Rect::new(
						(i as f32).mul_add(SPELLING_PITCH, start),
						top,
						SPELLING_DOT,
						SPELLING_DOT,
					))
					.translate(dx, dy);
				e.scene
					.fill(dot, gfx::Radii::all(SPELLING_DOT * 0.5), &paint);
			}
		}
	}
}

/// Paints the caret (blinking) and IME underline of a focused text field. A
/// caret that changes with time paints in a layer of the document's caret
/// slot ([`super::PaintState::caret_slot`]): its blink and fade steps push
/// the slot's opacity instead of recording the field again.
fn field_overlays(
	e: &mut Emitter<'_>,
	root: NodeId,
	inline: &layout::InlineLayout,
	bx: f32,
	by: f32,
) {
	let doc = e.doc;
	if doc.input.focused != Some(root) {
		return;
	}
	let n = doc.node(root);
	let style = &*n.style.computed;
	let para = &inline.paragraph;
	let (dx, dy) = (bx + inline.origin[0], by + inline.origin[1]);
	let text_color = style.color(Property::Color);
	let field = n.input.field();
	let mut caret = field.caret;
	if let Some(p) = &field.preedit {
		let end = field.caret + p.text.len();
		for r in para.logical_selection_rects((0, field.caret), (0, end)) {
			let mut line = para
				.physical_rect(gfx::Rect::new(r.x, r.bottom() - 2.0, r.w, 1.0))
				.translate(dx, dy);
			if para.writing_mode.is_vertical() {
				line.x = e.snap_x(line.x);
			} else {
				line.y = e.snap_y(line.y);
			}
			e.scene
				.fill(line, gfx::Radii::ZERO, &gfx::Paint::Solid(text_color));
		}
		caret += p.cursor.map_or(p.text.len(), |c| c.1);
	}
	// A side render samples this instant without publishing a new owner
	// for the window's live blink slot.
	let Some((opacity, blinks)) = input::caret_paint(doc, root) else {
		if e.capture.is_none() {
			doc.paint.caret_painted(root, false);
		}
		return;
	};
	let slot = doc
		.paint
		.caret_slot()
		.filter(|_| blinks && e.capture.is_none());
	if e.capture.is_none() {
		doc.paint.caret_painted(root, slot.is_some());
	}
	let color = input::caret_color(style);
	let mut r = para.caret_rect(0, caret, 1.0).translate(dx, dy);
	if para.writing_mode.is_vertical() {
		r.y = e.snap_y(r.y);
	} else {
		r.x = e.snap_x(r.x);
	}
	let Some(slot) = slot else {
		if opacity > 0.0 {
			e.scene
				.fill(r, gfx::Radii::ZERO, &gfx::Paint::Solid(color.fade(opacity)));
		}
		return;
	};
	// On the texel grid of the layer around it, so it copies 1:1.
	let mut layer = gfx::Layer::new(r.outset(1.0));
	layer.opacity = opacity;
	layer.slot = Some(slot);
	layer.set_raster_grid(e.scale, e.offset);
	e.scene.push_layer(layer);
	e.scene.fill(r, gfx::Radii::ZERO, &gfx::Paint::Solid(color));
	e.scene.pop_layer();
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{TextHighlight, css::HighlightName};

	/// A field showing a transparent placeholder casts no text shadow; its
	/// value, the same text, casts the field's: the bounds grow to hold it.
	#[test]
	fn field_bounds_follow_the_placeholder_giving_way_to_the_same_value() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(200.0, 200.0, 1.0);
		let errors = doc.add_sheet(
			"field.css",
			"
			body { margin: 0; }
			input { font: 16px/20px sans-serif; color: black; text-shadow: 0 90px; }
			input::placeholder { color: transparent; }
		",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let field = doc.create(Tag::Input);
		doc.set_attr(field, "placeholder", "A");
		doc.append(doc.body(), field);
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let shown = extent(&doc, field);
		doc.set_input_value(field, "A");
		doc.update(16.0);
		doc.scene(&gpu, &mut renderer);
		let typed = extent(&doc, field);
		assert!(typed[1] >= shown[1] + 90.0, "the shadow reaches past {typed:?} from {shown:?}");
	}

	/// A paragraph's bounds stand while its holder only moves, and follow a
	/// span restyled in a frame that moves the holder too.
	#[test]
	fn paragraph_bounds_follow_a_restyled_span_of_a_moved_holder() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(200.0, 200.0, 1.0);
		let errors = doc.add_sheet(
			"bounds.css",
			"
			body { margin: 0; }
			.gap { height: 10px; }
			.gap.tall { height: 30px; }
			.p { font: 16px/20px sans-serif; }
			.far { text-shadow: 0 90px red; }
		",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let gap = doc.create(Tag::Div);
		doc.add_class(gap, "gap");
		doc.append(doc.body(), gap);
		let p = doc.create(Tag::Div);
		doc.add_class(p, "p");
		doc.append(doc.body(), p);
		doc.append_text(p, "Some words ");
		let span = doc.create(Tag::Span);
		doc.append(p, span);
		doc.append_text(span, "here");
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let near = extent(&doc, p);
		doc.add_class(gap, "tall");
		doc.update(16.0);
		doc.scene(&gpu, &mut renderer);
		assert_eq!(extent(&doc, p), near, "moving the holder keeps its bounds");
		doc.toggle_class(gap, "tall", false);
		doc.add_class(span, "far");
		doc.update(32.0);
		doc.scene(&gpu, &mut renderer);
		let far = extent(&doc, p);
		assert!(far[1] >= near[1] + 90.0, "the shadow reaches past {far:?} from {near:?}");
	}

	#[test]
	fn shadow_list_paints_front_to_back_and_extends_a_retained_text_fragment() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(160.0, 60.0, 1.0);
		let errors = doc.add_sheet(
			"shadow.css",
			"
			body { margin: 0; background: white; }
			.text { width: 32px; font: 28px/35px sans-serif; color: green;
				text-shadow: 60px 0 red, 60px 0 blue, 100px 0 5px currentColor; }
		",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let text = doc.create(Tag::Div);
		doc.add_class(text, "text");
		doc.append(doc.body(), text);
		let span = doc.create(Tag::Span);
		doc.append(text, span);
		doc.append_text(span, "H");
		doc.set_retention(text, crate::Retention::FRAGMENT);
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let (scene, glyphs) = doc.last_frame();
		let image = renderer.render_to_image(&gpu, scene, glyphs, 160, 60, 1.0, Rgba::WHITE);
		let region_has = |x: Range<usize>, predicate: fn([u8; 4]) -> bool| {
			image
				.pixels
				.as_chunks::<160>()
				.0
				.iter()
				.any(|line| line[x.clone()].iter().any(|pixel| predicate(pixel.0)))
		};
		assert!(region_has(60..90, |[r, g, b, _]| r > 200 && g < 80 && b < 80));
		assert!(!region_has(60..90, |[r, g, b, _]| b > 200 && r < 80 && g < 80));
		assert!(
			region_has(100..140, |[r, g, b, _]| g > r.saturating_add(12) && g > b.saturating_add(12))
		);
	}

	#[test]
	fn text_stroke_defaults_to_over_the_fill_but_can_paint_under_it() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(160.0, 60.0, 1.0);
		let errors = doc.add_sheet(
			"stroke.css",
			"
			body { margin: 0; background: white; }
			.text { position: absolute; top: 0; font: 40px/54px sans-serif;
				color: blue; -webkit-text-stroke: 6px red; }
			.first { left: 10px; }
			.second { left: 90px; paint-order: markers stroke fill; }
		",
		);
		assert!(errors.is_empty(), "{errors:?}");
		for class in ["first", "second"] {
			let text = doc.create(Tag::Div);
			doc.add_class(text, "text");
			doc.add_class(text, class);
			doc.append(doc.body(), text);
			doc.append_text(text, "H");
		}
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let (scene, glyphs) = doc.last_frame();
		let image = renderer.render_to_image(&gpu, scene, glyphs, 160, 60, 1.0, Rgba::WHITE);
		let blues = |x: Range<usize>| {
			image
				.pixels
				.as_chunks::<160>()
				.0
				.iter()
				.flat_map(|line| line[x.clone()].iter())
				.filter(|pixel| {
					let [r, g, b, _] = pixel.0;
					b > 200 && r < 100 && g < 100
				})
				.count()
		};
		assert!(blues(80..160) > blues(0..80));
	}

	/// Ordinary text highlighted by range looks as it does with a span of the
	/// color for each range: dimmed as its element is, and in the new colors
	/// once the highlights' styles change.
	#[test]
	fn highlighted_ranges_paint_as_spans_of_their_colors() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(200.0, 60.0, 2.0);
		let errors = doc.add_sheet(
			"t.css",
			"body{margin:0;font:14px/20px monospace;color:#222;background:#fff}
			 .line{white-space:pre-wrap} .dim{opacity:.5}
			 .code{--kw:#b00;--num:#fd6} .code.night{--kw:#0a0;--num:#00f}
			 .code::highlight(kw){color:var(--kw)} .code::highlight(num){color:var(--num)}
			 .kw{color:var(--kw)} .num{color:var(--num)}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let code = doc.create(Tag::Div);
		doc.add_class(code, "code");
		doc.append(doc.body(), code);
		let line = doc.create(Tag::Div);
		doc.add_class(line, "line");
		doc.append(code, line);
		let ranges = [(0..3, "kw"), (8..10, "num"), (12..14, "num")];
		let draw = |doc: &mut Document, spans: bool| {
			doc.set_text(line, "");
			let mut at = 0;
			// The second line's worth is dimmed.
			for (text, dim) in [("for x = 42", false), ("; 17 end", true)] {
				let part = doc.create(Tag::Span);
				doc.toggle_class(part, "dim", dim);
				doc.append(line, part);
				let end = at + text.len();
				if spans {
					let mut from = at;
					for (range, class) in ranges.iter().filter(|(r, _)| (at..end).contains(&r.start)) {
						doc.append_text(part, &text[from - at..range.start - at]);
						let span = doc.create(Tag::Span);
						doc.add_class(span, class);
						doc.set_text(span, &text[range.start - at..range.end - at]);
						doc.append(part, span);
						from = range.end;
					}
					doc.append_text(part, &text[from - at..]);
				} else {
					doc.set_text(part, text);
					let within = ranges.iter().filter(|(r, _)| (at..end).contains(&r.start));
					let ranges = within.map(|(range, name)| TextHighlight {
						range:     range.start - at..range.end - at,
						highlight: HighlightName::new(name),
					});
					doc.set_text_highlights(part, ranges.collect());
				}
				at = end;
			}
		};
		let mut render = |doc: &mut Document| {
			doc.update(0.0);
			doc.scene(&gpu, &mut renderer);
			let (scene, glyphs) = doc.last_frame();
			renderer
				.render_to_image(&gpu, scene, glyphs, 400, 120, 2.0, Rgba::WHITE)
				.pixels
		};
		draw(&mut doc, true);
		let day = render(&mut doc);
		doc.add_class(code, "night");
		let night = render(&mut doc);
		assert!(day != night, "the colors show");

		doc.remove_class(code, "night");
		draw(&mut doc, false);
		assert!(render(&mut doc) == day, "highlights look like spans");
		doc.add_class(code, "night");
		assert!(render(&mut doc) == night, "and follow a change of their colors");
	}

	/// A blinking caret's steps push its slot's opacity: no recording or
	/// emit, and each frame renders like a full paint of the same moment.
	#[test]
	fn a_blinking_caret_steps_through_its_slot_without_a_record() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(120.0, 40.0, 1.0);
		let errors = doc.add_sheet("t.css", "body{margin:0;font:14px/20px sans-serif}");
		assert!(errors.is_empty(), "{errors:?}");
		let pane = doc.create(Tag::Div);
		doc.append(doc.body(), pane);
		let field = doc.create(Tag::Input);
		doc.append(pane, field);
		doc.set_retention(pane, crate::Retention::FRAGMENT);
		doc.focus(field);
		let render = |doc: &mut Document, renderer: &mut gfx::Renderer| {
			let (scene, glyphs) = doc.last_frame();
			renderer.render_to_image(&gpu, scene, glyphs, 120, 40, 1.0, Rgba::WHITE)
		};
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let shown = render(&mut doc, &mut renderer);
		let mut kept = doc.fragment(pane).expect("the pane is recorded");
		doc.paint_counts = Default::default();
		for (t, on) in [(500.0, false), (1000.0, true), (1500.0, false)] {
			doc.update(t);
			assert!(doc.paint.flagged.is_empty(), "t={t}: the blink flags nothing");
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			assert_eq!((counts.recorded, counts.reused), (0, 0), "t={t}: nothing is emitted");
			let now = doc.fragment(pane).expect("still recorded");
			assert!(std::sync::Arc::ptr_eq(&kept, &now), "t={t}: the recording is kept");
			let slotted = render(&mut doc, &mut renderer);
			assert_eq!(slotted.pixels == shown.pixels, on, "t={t}: the caret shows {on}");
			doc.mark_repaint(field);
			doc.scene(&gpu, &mut renderer);
			let full = render(&mut doc, &mut renderer);
			assert_eq!(slotted.pixels, full.pixels, "t={t}: as a full paint of the moment");
			kept = doc.fragment(pane).expect("recorded again");
			doc.paint_counts = Default::default();
		}
	}

	/// Text whose baseline lands between CSS px paints on the device pixel
	/// nearest it, not up to half a CSS px off: at 2x, capitals trimmed to
	/// `cap alphabetic` end their ink within a device pixel's half of the
	/// trimmed box's bottom (the baseline) at every fraction of a px.
	#[test]
	fn text_baselines_snap_to_device_pixels() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		for top in [10.0, 10.2, 10.4, 10.6, 10.8] {
			let mut doc = Document::new();
			doc.set_viewport(80.0, 50.0, 2.0);
			let errors = doc.add_sheet(
				"t.css",
				&format!(
					"body{{margin:0;font:20px/20px sans-serif;color:black}}
					.t{{position:absolute;left:4px;top:{top}px;text-box:trim-both cap alphabetic}}"
				),
			);
			assert!(errors.is_empty(), "{errors:?}");
			let t = doc.create(Tag::Div);
			doc.add_class(t, "t");
			doc.append(doc.body(), t);
			doc.append_text(t, "HHH");
			doc.update(0.0);
			let baseline = doc.rect(t).raw().bottom();
			doc.scene(&gpu, &mut renderer);
			let (scene, glyphs) = doc.last_frame();
			let image = renderer.render_to_image(&gpu, scene, glyphs, 160, 100, 2.0, Rgba::WHITE);
			// The bottom edge of the ink: the last row at least half covered.
			let inked = |row: u32| {
				let pixels = &image.pixels[(row * image.width) as usize..][..image.width as usize];
				pixels.iter().any(|p| p.0[0] < 128)
			};
			let last = (0..image.height)
				.rev()
				.find(|&row| inked(row))
				.expect("the capitals paint");
			let bottom = (last + 1) as f32 / 2.0;
			assert!(
				(bottom - baseline).abs() <= 0.25 + 1e-3,
				"top {top}px: ink ends at {bottom}, the baseline is at {baseline}"
			);
		}
	}

	/// A horizontal glide must not move an icon or a trimmed label up or
	/// down when the animation takes a layer, releases it, or paints inline.
	#[test]
	fn horizontal_translation_preserves_ink_rows() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		for scale in [1.0, 2.0] {
			let mut doc = Document::new();
			doc.set_viewport(80.0, 40.0, scale);
			let errors = doc.add_sheet(
				"glide.css",
				"body{margin:0;color:black;font:16px/16px sans-serif}
				.mover{position:absolute;top:10.3px;left:4px;width:20px;height:20px}
				.icon{position:absolute;top:.3px;width:10px;height:10px;background:black}
				.label{left:32px;width:auto;height:auto;text-box:trim-both cap alphabetic}
				.moving{animation:glide 1s linear}
				@keyframes glide{from{translate:8px 0px}to{translate:0px 0px}}
				.shifted{transform:translateX(4px)}",
			);
			assert!(errors.is_empty(), "{errors:?}");
			let icon = doc.create(Tag::Div);
			let label = doc.create(Tag::Div);
			for node in [icon, label] {
				doc.add_class(node, "mover");
				doc.add_class(node, "moving");
				doc.append(doc.body(), node);
			}
			let mark = doc.create(Tag::Div);
			doc.add_class(mark, "icon");
			doc.append(icon, mark);
			doc.add_class(label, "label");
			doc.append_text(label, "Hg");

			let mut ink = |doc: &mut Document, time| {
				doc.update(time);
				doc.scene(&gpu, &mut renderer);
				let (scene, glyphs) = doc.last_frame();
				let image = renderer.render_to_image(
					&gpu,
					scene,
					glyphs,
					(80.0 * scale) as u32,
					(40.0 * scale) as u32,
					scale,
					Rgba::WHITE,
				);
				[(0, 28), (28, 80)].map(|(left, right)| {
					let columns = (left as f32 * scale) as u32..(right as f32 * scale) as u32;
					let mut rows = (0..image.height)
						.filter(|&y| columns.clone().any(|x| image.pixel(x, y).0[0] < 128));
					let first = rows.next().expect("the icon and label both paint");
					(first, rows.next_back().unwrap_or(first))
				})
			};
			doc.update(0.0);
			let moving = ink(&mut doc, 500.0);
			let settled = ink(&mut doc, 1000.0);
			for node in [icon, label] {
				doc.add_class(node, "shifted");
			}
			let shifted = ink(&mut doc, 1010.0);
			assert_eq!(moving, settled, "composited translation at {scale}x");
			assert_eq!(shifted, settled, "inline translation at {scale}x");
		}
	}

	/// `text-decoration-skip-ink: auto` (initial) breaks an underline where
	/// descenders cross it; `none` draws it through in one piece.
	#[test]
	fn underlines_skip_descender_ink_unless_told_not_to() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(240.0, 40.0, 1.0);
		let errors = doc.add_sheet(
			"t.css",
			"body{margin:0;font:20px/30px sans-serif;color:black}
			.u{text-decoration:underline #00f}
			.through{text-decoration-skip-ink:none}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let para = doc.create(Tag::Div);
		doc.add_class(para, "u");
		doc.append(doc.body(), para);
		doc.append_text(para, "gypsy jumpy");
		doc.flush();
		let blue = doc
			.node(para)
			.style
			.computed
			.color(Property::TextDecorationColor);
		let blue = format!("{:?}", gfx::Paint::Solid(blue));
		let mut pieces = |doc: &mut Document, now: f64| {
			doc.update(now);
			doc.scene(&gpu, &mut renderer);
			format!("{:?}", doc.paint.scene).matches(&blue).count()
		};
		let skipping = pieces(&mut doc, 0.0);
		assert!(skipping > 2, "the underline breaks around g, y, p and j: {skipping} pieces");
		doc.add_class(para, "through");
		assert_eq!(pieces(&mut doc, 16.0), 1, "skip-ink: none draws one line");
		assert_eq!(
			doc.node(para)
				.style
				.computed
				.keyword(Property::TextDecorationSkipInk),
			Some(Keyword::None)
		);
	}

	#[test]
	fn double_overline_paints_two_rules_over_transparent_text() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(180.0, 60.0, 2.0);
		let errors = doc.add_sheet(
			"t.css",
			"body{margin:0;font:28px/56px sans-serif;color:transparent}
			.rule{text-decoration:overline double red}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let para = doc.create(Tag::Div);
		doc.add_class(para, "rule");
		doc.append(doc.body(), para);
		doc.append_text(para, "overline");
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let (scene, glyphs) = doc.last_frame();
		let image = renderer.render_to_image(&gpu, scene, glyphs, 360, 120, 2.0, Rgba::WHITE);
		let mut previous = false;
		let mut rules = 0;
		for row in image.pixels.chunks_exact(image.width as usize) {
			let [r, g, b, _] = row[24].0;
			let red = r > 200 && g < 128 && b < 128;
			rules += usize::from(red && !previous);
			previous = red;
		}
		assert_eq!(rules, 2, "two distinct red rules across the text advance");
	}

	/// A hit test rebuilding a paragraph's bounds before the next paint
	/// leaves its retained paint for that paint to judge: a span restyled in
	/// between paints in its new color.
	#[test]
	fn retained_text_paint_resolves_again_after_a_hit_test_rebuilds_its_paragraph() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(200.0, 40.0, 1.0);
		let errors = doc.add_sheet("t.css", "body{margin:0;font:14px/20px sans-serif;color:black}");
		assert!(errors.is_empty(), "{errors:?}");
		let para = doc.create(Tag::Div);
		doc.append(doc.body(), para);
		let span = doc.create(Tag::Span);
		doc.append(para, span);
		doc.append_text(span, "hover");
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		doc.style(span).text(Property::Color, "#f00");
		doc.flush();
		let _ = hit_span(&doc, para, 0.0, 0.0, stencil_math::Vec2::new(4.0, 10.0));
		doc.update(16.0);
		doc.scene(&gpu, &mut renderer);
		let red = gfx::Paint::Solid(doc.node(span).style.computed.color(Property::Color));
		assert!(
			format!("{:?}", doc.paint.scene).contains(&format!("{red:?}")),
			"the restyled span paints in its new color"
		);
	}

	#[test]
	fn immediate_capture_rebakes_reshaped_inline_text() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		for stroke in [false, true] {
			let mut doc = Document::new();
			doc.set_viewport(128.0, 60.0, 1.0);
			let errors = doc.add_sheet(
				"reshape.css",
				"body{margin:0}
				.text{width:128px;height:60px;font:32px/44px monospace;letter-spacing:8px}
				.stroke{-webkit-text-stroke:2px red}",
			);
			assert!(errors.is_empty(), "{errors:?}");
			let para = doc.create(Tag::Div);
			doc.add_class(para, "text");
			if stroke {
				doc.add_class(para, "stroke");
			}
			doc.append(doc.body(), para);
			let source = doc.append_text(para, "I");
			doc.update(0.0);
			doc.scene(&gpu, &mut renderer);

			// Publish the new run without building a frame. A hit test sees the
			// new bounds, and a space capture paints before generations advance.
			let generation = doc.node(para).paint.generation;
			doc.set_text(source, "II");
			doc.flush();
			assert_eq!(doc.node(para).paint.generation, generation);
			let inline = doc.node(para).layout.inline.as_ref().unwrap();
			assert_eq!(inline.spans.len(), 2);
			let [line] = &inline.paragraph.lines[..] else {
				panic!("expected one line")
			};
			let [run] = &line.runs[..] else {
				panic!("expected one run")
			};
			assert_eq!(run.glyphs.len(), 2);
			assert_eq!(hit_span(&doc, para, 0.0, 0.0, Vec2::new(4.0, 10.0)), Some(source));
			let capture = doc
				.capture_subtree_in(para, para, &gpu, &mut renderer)
				.unwrap();
			let [w, h] = capture.snapshot.info().unwrap().pixel_size;
			let mut scene = gfx::Scene::new(Rgba8::TRANSPARENT);
			assert!(capture.snapshot.draw(
				&mut scene,
				gfx::Rect::new(0.0, 0.0, w as f32, h as f32),
				1.0
			));
			let image =
				renderer.render_to_image(&gpu, &scene, &mut doc.fonts, w, h, 1.0, Rgba::TRANSPARENT);
			let mut previous = false;
			let mut glyphs = 0;
			let mut strokes = 0;
			for x in 0..w {
				let ink = (0..h).any(|y| image.pixel(x, y).0[3] > 128);
				if ink && !previous {
					glyphs += 1;
					strokes += u32::from(
						(x..w)
							.take_while(|&x| (0..h).any(|y| image.pixel(x, y).0[3] > 128))
							.any(|x| {
								(0..h).any(|y| {
									let [r, g, b, a] = image.pixel(x, y).0;
									a > 128 && r > 192 && g < 64 && b < 64
								})
							}),
					);
				}
				previous = ink;
			}
			assert_eq!(glyphs, 2, "both reshaped glyphs appear in the capture");
			assert_eq!(strokes, if stroke { 2 } else { 0 }, "the outline matches each glyph");
		}
	}

	#[test]
	fn whole_replay_drops_a_removed_bidi_run() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(128.0, 60.0, 1.0);
		let errors = doc
			.add_sheet("replay.css", "body{margin:0}div{font:32px/44px monospace;letter-spacing:8px}");
		assert!(errors.is_empty(), "{errors:?}");
		let para = doc.create(Tag::Div);
		doc.append(doc.body(), para);
		let source = doc.append_text(para, "I\u{05d0}");
		doc.update(0.0);
		let inline = doc.node(para).layout.inline.as_ref().unwrap();
		let [first, _] = &inline.paragraph.lines[0].runs[..] else {
			panic!("expected separate LTR and RTL runs")
		};
		let split = first.width as u32;

		// Paint the paragraph directly: a subtree capture disables whole replay,
		// and building a new frame would advance the paint generation.
		let mut paint = |doc: &mut Document| {
			let mut scene = gfx::Scene::new(Rgba8::TRANSPARENT);
			let mut fonts = std::mem::take(&mut doc.fonts);
			let g = BoxGeom::of(doc, para, Vec2::ZERO, Vec2::ZERO, 1.0);
			paint_inline(
				&mut Emitter::new(
					doc,
					&mut scene,
					&mut fonts,
					&gpu,
					&mut renderer,
					&mut Default::default(),
					1,
					&mut Default::default(),
				),
				para,
				Vec2::ZERO,
				&g,
				None,
			);
			doc.fonts = fonts;
			let image =
				renderer.render_to_image(&gpu, &scene, &mut doc.fonts, 128, 60, 1.0, Rgba::TRANSPARENT);
			let ink = |mut xs: std::ops::Range<u32>| {
				xs.any(|x| (0..60).any(|y| image.pixel(x, y).0[3] > 128))
			};
			(ink(0..split), ink(split..128))
		};
		assert_eq!(paint(&mut doc), (true, true));
		doc.set_text(source, "I");
		doc.flush();
		assert_eq!(paint(&mut doc), (true, false));
	}

	/// Scrolled glyphs and their decorations raster as on a fresh paint.
	#[test]
	fn scrolled_text_matches_a_fresh_paint() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut fresh_renderer = gfx::Renderer::new(&gpu);
		let setup = |doc: &mut Document| {
			doc.set_viewport(400.0, 200.0, 2.0);
			let errors = doc.add_sheet(
				"t.css",
				"body{margin:0;font:14px/20px sans-serif}
				.port{width:300px;height:120px;overflow:auto}
				.text{width:600px;height:300px;margin:40px;text-decoration:underline}",
			);
			assert!(errors.is_empty(), "{errors:?}");
			let port = doc.create(Tag::Div);
			doc.add_class(port, "port");
			doc.append(doc.body(), port);
			let para = doc.create(Tag::Div);
			doc.add_class(para, "text");
			doc.append_text(para, "scrolled inline replay");
			doc.append(port, para);
			port
		};
		let mut doc = Document::new();
		let port = setup(&mut doc);
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);

		let paint = |doc: &mut Document, renderer: &mut gfx::Renderer| {
			doc.scene(&gpu, renderer);
			let (scene, glyphs) = doc.last_frame();
			renderer.render_to_image(&gpu, scene, glyphs, 800, 400, 2.0, Rgba::WHITE)
		};
		let mut before = paint(&mut doc, &mut renderer).pixels;
		for (t, sx, sy) in [(16.0, 12.0, 0.0), (32.0, 12.0, 15.0), (48.0, 12.0, 31.75)] {
			doc.set_scroll(port, sx, sy);
			doc.update(t);
			let shown = paint(&mut doc, &mut renderer).pixels;
			assert!(shown != before, "scroll ({sx}, {sy}) did not move the paint");

			let mut fresh = Document::new();
			let fport = setup(&mut fresh);
			fresh.update(0.0);
			fresh.set_scroll(fport, sx, sy);
			fresh.update(t);
			let expected = paint(&mut fresh, &mut fresh_renderer).pixels;
			assert!(shown == expected, "scroll ({sx}, {sy}) differs from fresh paint");
			before = shown;
		}
	}

	/// A cached whole-paragraph replay scene splices identically on repeated
	/// static paints, invalidates on vertical scroll, and invalidates on
	/// span restyle.
	#[test]
	fn replay_scene_cache_invalidates_on_move_and_restyle() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(300.0, 120.0, 1.0);
		let errors = doc.add_sheet(
			"t.css",
			"body{margin:0;font:14px/20px sans-serif;color:#111}
			.port{width:300px;height:120px;overflow:auto}
			.text{height:300px;margin:10px}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let port = doc.create(Tag::Div);
		doc.add_class(port, "port");
		doc.append(doc.body(), port);
		let para = doc.create(Tag::Div);
		doc.add_class(para, "text");
		let span = doc.create(Tag::Span);
		doc.append_text(span, "cached replay scene");
		doc.append(para, span);
		doc.append(port, para);
		doc.update(0.0);

		let render = |doc: &mut Document, renderer: &mut gfx::Renderer| {
			doc.scene(&gpu, renderer);
			let (scene, glyphs) = doc.last_frame();
			renderer
				.render_to_image(&gpu, scene, glyphs, 300, 120, 1.0, Rgba::WHITE)
				.pixels
		};
		// First paint builds `Replay`; second populates `Replay::scene`; third
		// splices it.
		let first = render(&mut doc, &mut renderer);
		let second = render(&mut doc, &mut renderer);
		let third = render(&mut doc, &mut renderer);
		assert!(first == second && second == third, "static replay matches initial paint");

		// Vertical scroll must rebuild `Replay::scene` at the new y.
		doc.set_scroll(port, 0.0, 18.0);
		doc.update(16.0);
		let scrolled = render(&mut doc, &mut renderer);
		assert!(scrolled != third, "vertical scroll invalidated cached replay scene");

		// Restyling a span must drop `Replay::scene` and paint the new color.
		doc.style(span).text(Property::Color, "#e00");
		doc.update(32.0);
		let restyled = render(&mut doc, &mut renderer);
		assert!(restyled != scrolled, "span restyle invalidated cached replay scene");
	}

	/// An inline element broken across lines draws its start border on the
	/// first line only and its end border on the last, as Chrome slices it.
	#[test]
	fn wrapped_inline_box_is_sliced_at_the_line_break() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(120.0, 80.0, 1.0);
		let errors = doc.add_sheet(
			"slice.css",
			"
			body { margin: 0; background: white; }
			.p { width: 100px; font: 20px/40px sans-serif; }
			.s { background: blue; border: solid red; border-width: 0 8px; border-radius: 10px; }
			.b { display: inline-block; width: 80px; height: 20px; }
		",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let p = doc.create(Tag::Div);
		doc.add_class(p, "p");
		doc.append(doc.body(), p);
		let s = doc.create(Tag::Span);
		doc.add_class(s, "s");
		doc.append(p, s);
		for _ in 0..2 {
			let b = doc.create(Tag::Span);
			doc.add_class(b, "b");
			doc.append(s, b);
		}
		doc.update(0.0);
		doc.scene(&gpu, &mut renderer);
		let (scene, glyphs) = doc.last_frame();
		let image = renderer.render_to_image(&gpu, scene, glyphs, 120, 80, 1.0, Rgba::WHITE);
		let rows = image.pixels.as_chunks::<120>().0;
		let red = |lines: Range<usize>, x: Range<usize>| {
			rows[lines].iter().any(|line| {
				line[x.clone()].iter().any(|pixel| {
					let [r, g, b, _] = pixel.0;
					r > 200 && g < 80 && b < 80
				})
			})
		};
		// Line one holds the start edge (0..8) and the first box (8..88);
		// line two the second box (0..80) and the end edge (80..88).
		assert!(red(0..40, 2..6), "start border on the first line");
		assert!(!red(0..40, 82..86), "no end border where the first line breaks");
		assert!(!red(40..80, 2..6), "no start border where the second line resumes");
		assert!(red(40..80, 82..86), "end border on the last line");
	}
}
