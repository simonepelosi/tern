//! Comments on a PDF's rendered pages: the passage picked for one (the text
//! selection, or a box dragged around a figure, an equation or a table) and
//! the marks over the passages commented on.
//!
//! Everything here is in PDF page space, so a passage and its marks hold
//! across zoom, rotation and reopening the same file. The host keeps the
//! comments; it is asked for one with
//! [`EditorAction::Comment`](crate::host::EditorAction::Comment) and hands
//! their marks back ([`PdfView::set_marks`]).

use stencil_math::{Rect, Vec2};
use stencil_pdf::PdfDocument;
use stencil_ui::{Cursor, Document, ScrollBehavior};

use super::{CLICK_SLOP_PX, PageHighlight, PdfView, TextPos};

/// A rectangle on one page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdfSpan {
	/// 0-based page index.
	pub page: usize,
	/// The rectangle in PDF page coordinates.
	pub rect: Rect,
}

/// What a comment would be on ([`PdfView::passage`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PdfPassage {
	/// Where it is, in page order.
	pub spans:  Vec<PdfSpan>,
	/// Its text (empty for a box around a picture).
	pub text:   String,
	/// Whether it is a box dragged on the page rather than selected text.
	pub region: bool,
}

/// A passage commented on.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfMark {
	/// The host's id for its comment
	/// ([`EditorAction::OpenComment`](crate::host::EditorAction::OpenComment)).
	pub id:      u64,
	/// Where it is.
	pub spans:   Vec<PdfSpan>,
	/// Whether its comment is open.
	pub current: bool,
}

/// The box around a passage.
#[derive(Default)]
pub(super) struct Region {
	/// The next drag on a page draws one (the toolbar's Comment, pressed with
	/// nothing selected).
	armed: bool,
	/// Where the drag drawing it started, in canvas px.
	from:  Option<Vec2>,
	/// The box as drawn so far.
	span:  Option<PdfSpan>,
}

impl PdfView {
	/// The open document, for rendering a passage off the UI thread.
	pub const fn document(&self) -> Option<&PdfDocument> {
		self.doc.as_ref()
	}

	/// The hash of the open file's bytes: a passage kept with another stamp
	/// may no longer be where it was.
	pub fn stamp(&self) -> Option<u64> {
		self.doc.as_ref().map(|_| self.stamp)
	}

	/// The passage picked for a comment: the box, else the selected text.
	pub fn passage(&self) -> Option<PdfPassage> {
		if let Some(span) = self.region.span.filter(|_| self.region.from.is_none()) {
			return Some(PdfPassage { spans: vec![span], text: self.text_in(span), region: true });
		}
		let text = self.copy_selection().filter(|t| !t.trim().is_empty())?;
		Some(PdfPassage { spans: self.selected_spans(), text, region: false })
	}

	/// Drops the picked passage, once its comment is written or given up.
	pub fn clear_passage(&mut self, ui: &mut Document) {
		self.clear_selection(ui);
		self.clear_region(ui);
	}

	/// Shows `marks` over the pages, in place of the ones before.
	pub fn set_marks(&mut self, ui: &mut Document, marks: Vec<PdfMark>) {
		if self.marks == marks {
			return;
		}
		self.marks = marks;
		self.rebuild_mark_rects();
		ui.mark_paint(self.canvas);
	}

	/// Scrolls smoothly to `span`, a third of the way down the view.
	pub fn reveal(&mut self, ui: &mut Document, span: PdfSpan) {
		let y = {
			let scene = self.scene.borrow();
			let Some(slot) = scene.pages.get(span.page) else {
				return;
			};
			let vp = slot.viewport(self.scale, self.rotation);
			(vp.convert_to_viewport_rect(span.rect).y - self.viewport.h * 0.35).max(0.0)
		};
		let x = ui.node(self.scroll).scroll.x;
		ui.scroll_to(self.scroll, x, y, ScrollBehavior::Smooth);
		self.set_current_page(ui, span.page);
		self.pages_dirty = true;
		self.queue_visible_pages();
		ui.mark_paint(self.canvas);
	}

	/// The toolbar's Comment: whether to ask the host for one on the picked
	/// passage; without one the next drag draws a box to comment on (pressed
	/// again: no longer).
	pub(super) fn comment_pressed(&mut self, ui: &mut Document) -> bool {
		let picked = self.passage().is_some();
		if !picked {
			self.arm_region(ui, !self.region.armed);
		}
		picked
	}

	fn arm_region(&mut self, ui: &mut Document, on: bool) {
		self.region.armed = on;
		if let Some(button) = self.comment_btn {
			ui.toggle_class(button, "on", on);
			ui.set_attr(button, "aria-pressed", if on { "true" } else { "false" });
		}
		self.set_canvas_cursor(ui, on.then_some(Cursor::Crosshair));
	}

	/// Whether a drag from here (`alt`: ⌥ held) draws a box.
	pub(super) const fn draws_region(&self, alt: bool) -> bool {
		self.comment_btn.is_some() && (self.region.armed || alt)
	}

	/// Whether a box around a passage is drawn.
	pub(super) const fn has_region(&self) -> bool {
		self.region.span.is_some()
	}

	/// Whether the next drag draws a box.
	pub(super) const fn region_armed(&self) -> bool {
		self.region.armed
	}

	/// Whether a box is being drawn.
	pub(super) const fn drawing_region(&self) -> bool {
		self.region.from.is_some()
	}

	/// Starts a box at canvas point `at`; none off the pages.
	pub(super) fn begin_region(&mut self, ui: &mut Document, at: Vec2) {
		let Some((page, _)) = self.hit_page(at.x, at.y) else {
			return;
		};
		self.clear_selection(ui);
		self.region.from = Some(at);
		self.region.span = Some(PdfSpan { page, rect: Rect::ZERO });
		ui.set_pointer_capture(self.canvas);
	}

	/// Draws the box on to canvas point `at`, held to its page.
	pub(super) fn drag_region(&mut self, ui: &mut Document, at: Vec2) {
		let (Some(from), Some(span)) = (self.region.from, &mut self.region.span) else {
			return;
		};
		{
			let scene = self.scene.borrow();
			let Some(slot) = scene.pages.get(span.page) else {
				return;
			};
			let vp = slot.viewport(self.scale, self.rotation);
			let drawn = Rect::from_corners(from, at).intersect(&slot.rect);
			span.rect = drawn.transform(&vp.transform.inverse());
		}
		self.rebuild_region_rect();
		ui.mark_paint(self.canvas);
	}

	/// Ends the box; whether there is one to ask the host for a comment on
	/// (one no bigger than a click is dropped).
	pub(super) fn end_region(&mut self, ui: &mut Document, at: Vec2) -> bool {
		self.drag_region(ui, at);
		ui.release_pointer_capture();
		self.region.from = None;
		self.arm_region(ui, false);
		let drawn = self.scene.borrow().region.map(|r| r.rect);
		let picked = drawn.is_some_and(|r| r.w > CLICK_SLOP_PX && r.h > CLICK_SLOP_PX);
		if !picked {
			self.clear_region(ui);
		}
		picked
	}

	/// Drops the box, drawn or armed; whether there was one.
	pub(super) fn clear_region(&mut self, ui: &mut Document) -> bool {
		let had = self.region.armed || self.region.span.is_some();
		if self.region.from.take().is_some() {
			ui.release_pointer_capture();
		}
		if self.region.armed {
			self.arm_region(ui, false);
		}
		self.region.span = None;
		if self.scene.borrow_mut().region.take().is_some() {
			ui.mark_paint(self.canvas);
		}
		had
	}

	/// The comment whose mark is under canvas point `(cx, cy)`, the last
	/// written on top.
	pub(super) fn hit_mark(&self, cx: f32, cy: f32) -> Option<u64> {
		let (page, [x, y]) = self.hit_page(cx, cy)?;
		let at = Vec2::new(x, y);
		self
			.marks
			.iter()
			.rev()
			.find(|m| {
				m.spans
					.iter()
					.any(|s| s.page == page && s.rect.contains(at))
			})
			.map(|m| m.id)
	}

	/// The page rectangles the text selection covers, one per text run.
	pub(super) fn selected_spans(&self) -> Vec<PdfSpan> {
		let mut spans = Vec::new();
		let Some((a, b)) = self.selection else {
			return spans;
		};
		let (start, end) = if a <= b { (a, b) } else { (b, a) };
		for page in start.page..=end.page {
			let Some(tc) = self.text_cache.get(&page) else {
				continue;
			};
			for (item_idx, item) in tc.items.iter().enumerate() {
				let Some(last) = item.chars.len().checked_sub(1) else {
					continue;
				};
				let at = |ch| TextPos { page, item: item_idx, ch };
				if at(last) < start || at(0) > end {
					continue;
				}
				let first = if at(0) < start { start.ch } else { 0 };
				let last = if at(last) > end { end.ch } else { last };
				let rect = item.chars[first..=last]
					.iter()
					.map(|c| c.rect)
					.reduce(|all, r| all.union(&r));
				spans.extend(rect.map(|rect| PdfSpan { page, rect }));
			}
		}
		spans
	}

	/// The text whose characters are centered in `span`, line by line.
	fn text_in(&self, span: PdfSpan) -> String {
		let mut out = String::new();
		let Some(tc) = self.text_cache.get(&span.page) else {
			return out;
		};
		for item in &tc.items {
			out.extend(
				item
					.chars
					.iter()
					.filter(|c| span.rect.contains(c.rect.center()))
					.map(|c| c.ch),
			);
			if item.has_eol && !out.is_empty() && !out.ends_with('\n') {
				out.push('\n');
			}
		}
		out.truncate(out.trim_end().len());
		out
	}

	/// Recomputes every highlight's canvas rectangles after the pages were
	/// laid out anew.
	pub(super) fn rebuild_highlights(&self) {
		self.rebuild_selection_rects();
		self.rebuild_match_rects();
		self.rebuild_mark_rects();
		self.rebuild_region_rect();
	}

	/// `span` on the canvas; `None` off the pages.
	fn highlight(&self, span: PdfSpan, current: bool) -> Option<PageHighlight> {
		let scene = self.scene.borrow();
		let vp = scene
			.pages
			.get(span.page)?
			.viewport(self.scale, self.rotation);
		let rect = vp.convert_to_viewport_rect(span.rect);
		(!rect.is_empty()).then_some(PageHighlight { page: span.page, rect, current })
	}

	/// Recomputes the marks' canvas rectangles.
	fn rebuild_mark_rects(&self) {
		let mut rects: Vec<PageHighlight> = self
			.marks
			.iter()
			.flat_map(|m| m.spans.iter().map(|&s| (s, m.current)))
			.filter_map(|(span, current)| self.highlight(span, current))
			.collect();
		// The painter looks a page's rectangles up by binary search.
		rects.sort_by_key(|r| r.page);
		self.scene.borrow_mut().mark_rects = rects;
	}

	/// Recomputes the selection's canvas rectangles.
	pub(super) fn rebuild_selection_rects(&self) {
		let rects = self
			.selected_spans()
			.into_iter()
			.filter_map(|span| self.highlight(span, false))
			.collect();
		self.scene.borrow_mut().selection_rects = rects;
	}

	/// Recomputes the box's canvas rectangle.
	fn rebuild_region_rect(&self) {
		let rect = self.region.span.and_then(|s| self.highlight(s, false));
		self.scene.borrow_mut().region = rect;
	}
}
