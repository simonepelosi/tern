//! The PDF stage painter ([`PdfStagePainted`]): draws the continuous vertical
//! stack of PDF pages with viewport culling, retained GPU fragments per page,
//! subtle page card elevation shadows, loading paper placeholders, search match
//! highlights, text selection rectangles, and accessible text for screen
//! readers.

use std::{cell::RefCell, hash::Hasher as _, rc::Rc, sync::Arc};

use stencil_color::Rgba;
use stencil_math::{Mat4, Rect, Size, Vec2, Vec4};
use stencil_pdf::{PageViewport, TextContent, ViewportParams};
use stencil_pdf_gfx::PdfDrawing;
use stencil_ui::{
	AccessibleText, Document, NodeId, PaintCx, Painted, VarColor,
	gfx::{self, Layer, Radii, Shadow},
};

/// Corner radius of each rendered PDF paper card (CSS px).
const PAGE_RADIUS: f32 = 2.0;
/// Extra culling margin around each page for its drop shadow (CSS px).
const SHADOW_MARGIN: f32 = 18.0;
/// Maximum height (CSS px) of a single retained GPU page fragment before
/// splitting into vertical strips to avoid GPU `max_texture_size` downscaling
/// and off-screen over-rasterization at high zoom.
const STRIP_HEIGHT: f32 = 1024.0;
/// Maximum number of characters exported to assistive technologies per frame.
const MAX_A11Y_CHARS: usize = 32_768;

/// Transient GPU preview zoom state during active pinch or `Ctrl/Cmd+Wheel`
/// gestures.
///
/// While active, DOM layout (`.ed-pdf-canvas` size) and retained page
/// fragments remain at [`PdfScene::scale`], while [`PdfStagePainted`] scales
/// the pages smoothly on the GPU around the cursor anchor.
#[derive(Clone, Copy, Debug)]
pub struct LiveZoom {
	/// Target visual scale factor (CSS px per PDF point).
	pub scale:       f32,
	/// Anchored point in committed `.ed-pdf-canvas` local coordinates.
	pub anchor_doc:  Vec2,
	/// Anchored point in `.ed-pdf-scroll` viewport coordinates.
	pub anchor_view: Vec2,
	/// Document timestamp (ms) when the gesture settles and commits.
	pub settle_at:   f64,
}

/// One page slot in the continuous stack.
pub struct PageSlot {
	/// Page rectangle in `.ed-pdf-canvas` local CSS px.
	pub rect:             Rect,
	/// Page view box in PDF points (unrotated).
	pub view_box:         Rect,
	/// Page intrinsic `/Rotate` in degrees (`0`, `90`, `180`, `270`).
	pub intrinsic_rotate: i32,
	/// Unrotated visual size in PDF points (after intrinsic `/Rotate`).
	pub base_size:        Size,
	/// Cached GPU drawing, when rendered.
	pub drawing:          Option<Arc<PdfDrawing>>,
	/// Bumped whenever `drawing` changes for this page.
	pub drawing_gen:      u64,
	/// Extracted text content for accessible text, selection, and search.
	pub text:             Option<Arc<TextContent>>,
}

impl PageSlot {
	/// Builds the [`PageViewport`] mapping PDF page space to `.ed-pdf-canvas`
	/// local CSS px for `scale` and `user_rotation`.
	pub fn viewport(&self, scale: f32, user_rotation: i32) -> PageViewport {
		PageViewport::new(self.view_box, self.intrinsic_rotate, ViewportParams {
			scale,
			rotation: user_rotation,
			offset_x: self.rect.x,
			offset_y: self.rect.y,
			dont_flip: false,
		})
	}
}

/// One highlight rectangle on a specific page in canvas local coordinates.
#[derive(Clone, Copy, Debug)]
pub struct PageHighlight {
	/// 0-based page index.
	pub page:    usize,
	/// Highlight rectangle in `.ed-pdf-canvas` local coordinates.
	pub rect:    Rect,
	/// Whether this is the active (current) search match.
	pub current: bool,
}

/// State shared between [`super::PdfView`] and [`PdfStagePainted`].
#[derive(Default)]
pub struct PdfScene {
	/// Unique id of the currently loaded document (folds into retained fragment
	/// versions).
	pub doc_id:          u64,
	/// Owning `.ed-pdf-scroll` node for live scroll/viewport queries during
	/// paint.
	pub scroll_node:     Option<NodeId>,
	/// Committed zoom scale factor (CSS px per PDF point) at which pages and
	/// retained fragments are laid out.
	pub scale:           f32,
	/// Active GPU preview zoom during live pinch / `Ctrl/Cmd+Wheel` gestures.
	pub live_zoom:       Option<LiveZoom>,
	/// Additional clockwise rotation in degrees (`0`, `90`, `180`, `270`).
	pub rotation:        i32,
	/// Pages in document order.
	pub pages:           Vec<PageSlot>,
	/// Text selection rectangles in canvas local coordinates (sorted by page).
	pub selection_rects: Vec<PageHighlight>,
	/// Search match highlight rectangles in canvas local coordinates (sorted by
	/// page).
	pub match_rects:     Vec<PageHighlight>,
	/// The passages commented on, in canvas local coordinates (sorted by page;
	/// `current`: its comment is open).
	pub mark_rects:      Vec<PageHighlight>,
	/// The box drawn around a passage to comment on.
	pub region:          Option<PageHighlight>,
	/// Opacity multiplier for search highlights (`0.0..=1.0`, for fade-out).
	pub find_alpha:      f32,
	/// Current 0-based page index (for accessible text prioritization).
	pub current_page:    usize,
	/// Generation counter for [`Painted::accessible_generation`].
	pub a11y_gen:        u64,
}

/// Shared handle to the stage scene.
pub type Shared = Rc<RefCell<PdfScene>>;

/// Painted content of `.ed-pdf-canvas`, rendering the visible PDF pages.
pub struct PdfStagePainted {
	/// Shared scene state updated by [`super::PdfView`].
	scene:  Shared,
	/// Cached CSS token colors:
	/// `[paper_bg, page_border, page_shadow, selection, hit, hit_current,
	/// note, note_current, region]`.
	tokens: [VarColor; 9],
}

impl PdfStagePainted {
	/// Creates a stage painter backed by `scene`.
	pub fn new(scene: &Shared) -> Self {
		Self { scene: Rc::clone(scene), tokens: Default::default() }
	}
}

impl Painted for PdfStagePainted {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let scene = self.scene.borrow();
		if scene.pages.is_empty() {
			return;
		}

		let [
			paper_tok,
			border_tok,
			shadow_tok,
			sel_tok,
			hit_tok,
			cur_tok,
			note_tok,
			note_cur_tok,
			region_tok,
		] = &mut self.tokens;
		let read_color = |tok: &mut VarColor, name: &str, fallback: Rgba| {
			tok.sync(cx.style, name);
			tok.get(fallback)
		};

		let paper_bg = read_color(paper_tok, "--ed-pdf-page-bg", Rgba::WHITE);
		let border_color =
			read_color(border_tok, "--ed-pdf-page-border", Rgba::new(0.0, 0.0, 0.0, 0.10));
		let shadow_color =
			read_color(shadow_tok, "--ed-pdf-page-shadow", Rgba::new(0.0, 0.0, 0.0, 0.14));
		let sel_color = read_color(sel_tok, "--ed-pdf-sel", Rgba::new(0.16, 0.48, 0.96, 0.28));
		let hit_color = read_color(hit_tok, "--ed-pdf-hit", Rgba::new(0.96, 0.72, 0.10, 0.34));
		let cur_color = read_color(cur_tok, "--ed-pdf-hit-cur", Rgba::new(0.98, 0.56, 0.06, 0.56));
		let note_color = read_color(note_tok, "--ed-note", Rgba::new(0.91, 0.33, 0.18, 0.16));
		let note_cur_color =
			read_color(note_cur_tok, "--ed-note-cur", Rgba::new(0.91, 0.33, 0.18, 0.30));
		let region_color =
			read_color(region_tok, "--ed-pdf-region", Rgba::new(0.91, 0.33, 0.18, 1.0));

		let origin = cx.content.raw().origin();
		let radii = Radii::all(PAGE_RADIUS);
		let shadow = Shadow {
			offset: Vec2::new(0.0, 2.0),
			blur:   10.0,
			spread: 0.0,
			color:  shadow_color,
			inset:  false,
		};

		let show_matches = scene.find_alpha > 0.0 && !scene.match_rects.is_empty();
		let has_selection = !scene.selection_rects.is_empty();
		let hit_paint = gfx::Paint::Solid(hit_color.with_alpha(hit_color.a() * scene.find_alpha));
		let cur_paint = gfx::Paint::Solid(cur_color.with_alpha(cur_color.a() * scene.find_alpha));
		let sel_paint = gfx::Paint::Solid(sel_color);

		// Read live scroll position and viewport height for O(log N) visible-page
		// slicing and live GPU preview zoom anchoring.
		let scroll_info = scene.scroll_node.map(|node| {
			let sn = cx.doc.node(node);
			let z = sn.style().computed.zoom().max(0.01);
			(sn.scroll, sn.layout().height / z)
		});
		let scroll = scroll_info.map_or(Vec2::ZERO, |(s, _)| s);

		// Pure-GPU preview transform while a pinch / Ctrl+Wheel gesture is live:
		// keeps DOM layout and retained page fragments at `scene.scale` and
		// scales smoothly around the pointer at 120fps.
		let live_xform = scene.live_zoom.and_then(|live| {
			let committed = scene.scale.max(1e-4);
			let ratio = live.scale / committed;
			if !ratio.is_finite() || ratio <= 0.0 || (ratio - 1.0).abs() <= 1e-4 {
				return None;
			}
			let pivot_doc = live.anchor_doc;
			let target_doc = scroll + live.anchor_view;
			let pivot_scene = origin + pivot_doc;
			let target_scene = origin + target_doc;
			let translate_scene = target_scene - pivot_scene * ratio;
			Some((ratio, pivot_doc, target_doc, translate_scene))
		});

		let to_screen = |r: Rect| -> Rect {
			match live_xform {
				Some((ratio, _, _, t)) => {
					Rect::new(r.x * ratio + t.x, r.y * ratio + t.y, r.w * ratio, r.h * ratio)
				},
				None => r,
			}
		};

		let (first_page, end_page) = match scroll_info {
			Some((s, vp_h)) if vp_h > 1.0 => {
				let view_top = s.y - SHADOW_MARGIN;
				let view_bot = s.y + vp_h + SHADOW_MARGIN;
				let (inv_top, inv_bot) = match live_xform {
					Some((ratio, pivot_doc, target_doc, _)) => (
						pivot_doc.y + (view_top - target_doc.y) / ratio,
						pivot_doc.y + (view_bot - target_doc.y) / ratio,
					),
					None => (view_top, view_bot),
				};
				let lo = scene
					.pages
					.partition_point(|p| p.rect.bottom() + SHADOW_MARGIN < inv_top);
				let hi = scene
					.pages
					.partition_point(|p| p.rect.y - SHADOW_MARGIN <= inv_bot);
				(lo, hi)
			},
			_ => (0, scene.pages.len()),
		};

		if let Some((ratio, _, _, t)) = live_xform {
			let mut layer = Layer::new(cx.content.raw().outset(SHADOW_MARGIN));
			layer.transform = Mat4::from_cols(
				Vec4::new(ratio, 0.0, 0.0, 0.0),
				Vec4::new(0.0, ratio, 0.0, 0.0),
				Vec4::Z,
				Vec4::new(t.x, t.y, 0.0, 1.0),
			);
			layer.raster_scale = Some(cx.scale);
			layer.raster_hold = true;
			cx.scene.push_layer(layer);
		}

		for page_idx in first_page..end_page {
			let page = &scene.pages[page_idx];
			let rect = page.rect.translate(origin.x, origin.y);
			let cull = rect.outset(SHADOW_MARGIN);
			if !cx.in_view(stencil_ui::PxRect::new(to_screen(cull))) {
				continue;
			}

			// Elevation shadow behind the paper card.
			cx.scene.shadow(rect, radii, &shadow);

			if let Some(drawing) = &page.drawing {
				let mut h = stencil_hash::hasher();
				h.write_u64(scene.doc_id);
				h.write_u64(page.drawing_gen);
				h.write_i32(scene.rotation);
				h.write_u32(scene.scale.to_bits());
				let version = h.finish();

				let page_local = page.rect;
				let base_size = page.base_size;
				let scale = scene.scale;
				let rotation = scene.rotation;

				let num_strips = if rect.h > STRIP_HEIGHT {
					(rect.h / STRIP_HEIGHT).ceil() as usize
				} else {
					1
				};

				for strip_idx in 0..num_strips {
					let y_off = strip_idx as f32 * STRIP_HEIGHT;
					let strip_h = (rect.h - y_off).min(STRIP_HEIGHT);
					if strip_h <= 0.0 {
						continue;
					}
					let strip_rect = Rect::new(rect.x, rect.y + y_off, rect.w, strip_h);
					if !cx.in_view(stencil_ui::PxRect::new(to_screen(strip_rect))) {
						continue;
					}

					let key = ((page_idx as u64) << 16) | ((strip_idx as u64) + 1);
					let drawing = Arc::clone(drawing);
					let dpr = cx.scale;
					let [x0, y0] = [strip_rect.x, strip_rect.y].map(|v| (v * dpr).floor() / dpr);
					let [x1, y1] =
						[strip_rect.right(), strip_rect.bottom()].map(|v| (v * dpr).ceil() / dpr);
					let strip_clip = Rect::new(0.0, 0.0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));

					cx.retained(key, version, stencil_ui::PxRect::new(strip_rect), |rcx| {
						let local = page_local.translate(rcx.content.raw().x, rcx.content.raw().y);
						rcx.scene.push_clip(strip_clip, Radii::ZERO);
						rcx.scene.push_clip(local, radii);
						if rotation == 0 {
							drawing.draw(rcx.scene, local);
						} else {
							let unrot_w = base_size.w * scale;
							let unrot_h = base_size.h * scale;
							let unrot_rect = Rect::new(0.0, 0.0, unrot_w, unrot_h);
							let mut layer = Layer::new(unrot_rect);
							layer.transform = rotation_transform(rotation, local);
							rcx.scene.push_layer(layer);
							drawing.draw(rcx.scene, unrot_rect);
							rcx.scene.pop_layer();
						}
						rcx.scene.pop_clip();
						rcx.scene.pop_clip();
					});
				}
			} else {
				// Loading placeholder paper card.
				cx.scene.fill(rect, radii, &gfx::Paint::Solid(paper_bg));
			}

			// Subtle hairline border around the page card.
			cx.scene
				.ring(rect, radii, 1.0, &gfx::Paint::Solid(border_color));

			// Passages commented on (O(log C) lookup).
			let start = scene.mark_rects.partition_point(|hl| hl.page < page_idx);
			for hl in scene.mark_rects[start..]
				.iter()
				.take_while(|hl| hl.page == page_idx)
			{
				let ink = if hl.current {
					note_cur_color
				} else {
					note_color
				};
				let r = hl.rect.translate(origin.x, origin.y);
				cx.scene.fill(r, Radii::all(2.0), &gfx::Paint::Solid(ink));
			}
			if let Some(hl) = scene.region.filter(|hl| hl.page == page_idx) {
				let r = hl.rect.translate(origin.x, origin.y);
				cx.scene
					.fill(r, Radii::all(2.0), &gfx::Paint::Solid(note_color));
				cx.scene
					.ring(r, Radii::all(2.0), 1.0, &gfx::Paint::Solid(region_color));
			}

			// Search match highlights on this page (O(log M) lookup).
			if show_matches {
				let start = scene.match_rects.partition_point(|hl| hl.page < page_idx);
				for hl in &scene.match_rects[start..] {
					if hl.page != page_idx {
						break;
					}
					let r = hl.rect.translate(origin.x, origin.y);
					let paint = if hl.current { &cur_paint } else { &hit_paint };
					cx.scene.fill(r, Radii::all(2.0), paint);
				}
			}

			// Text selection rectangles on this page (O(log S) lookup).
			if has_selection {
				let start = scene
					.selection_rects
					.partition_point(|hl| hl.page < page_idx);
				for hl in &scene.selection_rects[start..] {
					if hl.page != page_idx {
						break;
					}
					let r = hl.rect.translate(origin.x, origin.y);
					cx.scene.fill(r, Radii::all(1.5), &sel_paint);
				}
			}
		}

		if live_xform.is_some() {
			cx.scene.pop_layer();
		}
	}

	fn accessible_generation(&self) -> Option<u64> {
		let scene = self.scene.borrow();
		if scene.pages.is_empty() {
			None
		} else {
			Some(scene.a11y_gen)
		}
	}

	fn accessible_text(&self, _doc: &Document, _node: NodeId) -> AccessibleText {
		let scene = self.scene.borrow();
		if scene.pages.is_empty() {
			return AccessibleText::default();
		}

		// Expose the current page (and immediate neighbors if loaded) so screen
		// readers can read the visible document without overwhelming AccessKit.
		let start = scene.current_page.saturating_sub(1);
		let end = (scene.current_page + 2).min(scene.pages.len());

		let mut text = String::new();
		let mut line_rects = Vec::new();
		let mut cur_line_rect: Option<Rect> = None;

		for page in &scene.pages[start..end] {
			let Some(tc) = &page.text else {
				continue;
			};
			let vp = page.viewport(scene.scale, scene.rotation);
			for (i, item) in tc.items.iter().enumerate() {
				if text.len() + item.str.len() + 2 > MAX_A11Y_CHARS {
					break;
				}
				text.push_str(&item.str);
				let r = vp.convert_to_viewport_rect(item.bbox);
				cur_line_rect = Some(match cur_line_rect {
					Some(prev) => prev.union(&r),
					None => r,
				});
				if item.has_eol || i + 1 == tc.items.len() {
					line_rects.push(cur_line_rect.take().unwrap_or(page.rect));
					text.push('\n');
				}
			}
		}
		if text.ends_with('\n') {
			text.pop();
		}

		AccessibleText { text, start_line: start, selection: (0, 0), line_rects }
	}
}

/// Builds an exact axis-aligned 90°/180°/270° clockwise rotation transform
/// mapping `[0..unrot_w, 0..unrot_h]` onto `local` in y-down screen
/// coordinates.
fn rotation_transform(rotation: i32, local: Rect) -> Mat4 {
	match rotation.rem_euclid(360) {
		90 => Mat4::from_cols(
			Vec4::new(0.0, 1.0, 0.0, 0.0),
			Vec4::new(-1.0, 0.0, 0.0, 0.0),
			Vec4::Z,
			Vec4::new(local.x + local.w, local.y, 0.0, 1.0),
		),
		180 => Mat4::from_cols(
			Vec4::new(-1.0, 0.0, 0.0, 0.0),
			Vec4::new(0.0, -1.0, 0.0, 0.0),
			Vec4::Z,
			Vec4::new(local.x + local.w, local.y + local.h, 0.0, 1.0),
		),
		270 => Mat4::from_cols(
			Vec4::new(0.0, -1.0, 0.0, 0.0),
			Vec4::new(1.0, 0.0, 0.0, 0.0),
			Vec4::Z,
			Vec4::new(local.x, local.y + local.h, 0.0, 1.0),
		),
		_ => Mat4::from_cols(Vec4::X, Vec4::Y, Vec4::Z, Vec4::new(local.x, local.y, 0.0, 1.0)),
	}
}
