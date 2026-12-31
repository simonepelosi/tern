//! Scroll geometry (the anchor as an offset, the content's height and
//! width, the gutter) and moving it: reveals, jumps gliding to their place,
//! placing a byte at a height, restoring an anchor.

use smallvec::SmallVec;
use stencil_ui::{NodeId, ScrollBehavior};

use crate::{
	Anchor, CodeHandle, CodeView, Document, Layout, MARGIN_COLS, MARGIN_ROWS, display::DisplayMap,
	paint, sticky::MAX_STICKY_LINES,
};

impl CodeHandle {
	/// Reveals the focused inline editor's caret in its scrolling page.
	/// Call on selection changes and when the page's viewport resizes, not
	/// when it scrolls: the user can still scroll away from the caret.
	pub fn reveal_in_page(ui: &mut stencil_ui::Document, page: NodeId) {
		let Some(root) = ui.focused() else {
			return;
		};
		let code = Self::from_root(root);
		if !code
			.view(ui)
			.is_some_and(|view| view.layout == Layout::Inline)
			|| !ui.inclusive_ancestors(root).any(|node| node == page)
		{
			return;
		}
		let Some(caret) = code
			.with(ui, |ui, view, doc| view.caret_box(ui, doc))
			.flatten()
		else {
			return;
		};
		let port = ui.rect(page).raw();
		let margin = ((port.h - caret.h) * 0.5).clamp(0.0, 24.0);
		let delta = if caret.y < port.y + margin {
			caret.y - port.y - margin
		} else if caret.y + caret.h > port.y + port.h - margin {
			caret.y + caret.h - (port.y + port.h - margin)
		} else {
			return;
		};
		let offset = ui.node(page).scroll;
		ui.scroll_to(page, offset.x, offset.y + delta, ScrollBehavior::Instant);
	}
}

impl CodeView {
	/// Row height (px).
	pub(crate) fn row_h(&self) -> f64 {
		f64::from(self.font.metrics.map_or(17.0, |m| m.h))
	}

	/// The visual row at the viewport's top.
	pub(crate) fn anchor_row(&self) -> u64 {
		let line = self.scroll.anchor.line;
		let map = &self.text.map;
		let top = map.top_of(line);
		// span_of stores deletions below EOF on the last line too.
		let span = if line + 1 == map.lines().end {
			map.rows().saturating_sub(top)
		} else {
			u64::from(map.phantoms_above(line)) + u64::from(map.line_rows(line))
		};
		top + u64::from(self.scroll.anchor.sub).min(span.saturating_sub(1))
	}

	/// The scroll offset from the top (px, f64).
	pub fn offset(&self) -> f64 {
		(self.anchor_row() as f64).mul_add(self.row_h(), f64::from(self.scroll.anchor.px))
	}

	/// Total content height (px): every row, plus half a viewport so the
	/// last line can scroll up from the bottom edge.
	pub fn total(&self) -> f64 {
		let rows = (self.text.map.rows() as f64) * self.row_h();
		let view = f64::from(self.text.size[1]);
		if rows > view {
			rows + (view * 0.5).floor()
		} else {
			rows
		}
	}

	/// The largest scroll offset.
	pub(crate) fn max_offset(&self) -> f64 {
		(self.total() - f64::from(self.text.size[1])).max(0.0)
	}

	/// Scrolls to offset `off` (px from the top, clamped).
	pub(crate) fn set_offset(&mut self, off: f64) {
		let h = self.row_h();
		let off = off.clamp(0.0, self.max_offset());
		let row = (off / h).floor();
		let (line, sub) = self.text.map.span_of(row as u64);
		self.scroll.anchor = Anchor { line, sub, px: (off - row * h) as f32 };
	}

	/// The widest line (cells), for horizontal scrolling.
	fn content_cols(doc: &Document) -> f64 {
		let (_, chars) = doc.text.longest_line();
		f64::from(chars) + 2.0
	}

	/// The largest horizontal offset (px).
	pub(crate) fn max_x(&self, doc: &Document) -> f64 {
		let Some(m) = self.font.metrics else {
			return 0.0;
		};
		let mut cols = if self.text.map.wraps() {
			0.0
		} else {
			Self::content_cols(doc)
		};
		// Wrapping follows the document, not transient hints. A row whose
		// labels push its tail past the viewport can still scroll sideways.
		if !self.inlays.list.is_empty() {
			for row in &self.rows.frame.borrow().rows {
				if row.hinted_end > 0 && row.line != usize::MAX {
					let mut end = row.hinted_end;
					if row.chip.is_some() {
						end += paint::CLOSER_COL + crate::fold::cols(&row.closer, self.text.map.tab());
					}
					cols = cols.max(f64::from(end) + 2.0);
				}
			}
		}
		let text_w = f64::from(self.text.size[0] - self.gutter_cols(doc) as f32 * m.w);
		(cols * f64::from(m.w) - text_w.max(0.0)).max(0.0)
	}

	/// Gutter width in cells: blame lane, numbers and padding; without
	/// numbers, 0 unless a blame or git lane needs it.
	pub(crate) fn gutter_cols(&self, doc: &Document) -> u32 {
		if self.text.glance {
			return 0;
		}
		let blame = self.blame_gutter_cols();
		if !self.text.line_numbers.shows_gutter() {
			return if blame > 0 {
				blame + paint::GUTTER_PAD
			} else if self.lane_only() {
				paint::GUTTER_LEAD + paint::GUTTER_PAD
			} else {
				0
			};
		}
		let last = match self.layout {
			Layout::Block => doc.text.len_lines(),
			Layout::Inline => self.text.map.lines().end,
		};
		blame + paint::gutter_cols((last as isize + self.number_offset()).max(0) as usize)
	}

	/// Turns the jump that just centered byte `at` into a glide from offset
	/// `from`: the view goes back there and glides to `at`'s centered place
	/// on the document's smooth-scroll curve, finding it again every frame
	/// as rows on the way are measured. The goto flash the jump lit holds
	/// until the view lands. An inline view and a jump in place stay where
	/// the jump put them.
	pub(crate) fn glide_from(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		from: f64,
		at: usize,
	) {
		let to = self.offset();
		if self.layout == Layout::Inline || (to - from).abs() < 1.0 {
			return;
		}
		let now = ui.now;
		self.scroll.glide_at = at;
		self.scroll.glide.start(from, to, now);
		if let Some(end) = self.scroll.glide.end()
			&& let Some((_, start)) = &mut self.rows.frame.borrow_mut().flash
			&& *start == now
		{
			*start = end;
		}
		self.set_offset(from);
		self.layout(ui, doc);
		ui.wake_at(now);
	}

	/// The offset that centers byte `at`'s row (px, clamped), as a centered
	/// reveal scrolls; with the caret there, the rows selected down from it
	/// ([`Self::goto_lines`]), from the first when they do not all fit.
	pub(crate) fn centered(&mut self, doc: &Document, at: usize) -> f64 {
		let h = self.row_h();
		let at = at.min(doc.text.len());
		let first = doc.text.byte_to_line(at);
		let sel = self.sels.primary();
		let ranged = sel.is_backward() && sel.head == at;
		let last = if ranged {
			// The break ending the last line selected starts no row of its own.
			doc.text.byte_to_line(sel.end() - 1)
		} else {
			first
		};
		self.measure_around(doc, first, last);
		let (_, row, _) = self.text.map.point(&doc.text, at);
		let rows = if ranged {
			let (_, bottom, _) = self
				.text
				.map
				.point(&doc.text, doc.text.line_range(last).end);
			bottom - row + 1
		} else {
			1
		};
		let view = f64::from(self.text.size[1]);
		// Sticky Scroll covers the top rows.
		let margin = (MAX_STICKY_LINES as f64 * h).min((view - h) * 0.5);
		let above = ((rows as f64).mul_add(-h, view) * 0.5).max(margin);
		(row as f64)
			.mul_add(h, -above)
			.clamp(0.0, self.max_offset())
	}

	/// Measures the wraps of the lines a view centered on `first..=last`
	/// shows: those lines, and the ones over them. A line not measured yet
	/// counts as one row; the rest of its rows, once it shows, would push the
	/// place down, off the screen below long lines.
	fn measure_around(&mut self, doc: &Document, first: usize, last: usize) {
		let view = (f64::from(self.text.size[1]) / self.row_h()).ceil() as u64;
		let map = &mut self.text.map;
		if !map.wraps() {
			return;
		}
		let mut reshaped: SmallVec<[usize; 4]> = SmallVec::new();
		let mut measure = |map: &mut DisplayMap, line: usize| {
			if map.measure(&doc.text, line) != 0 {
				reshaped.push(line);
			}
		};
		let mut row = map.row_of(first);
		let end = row + view;
		while row < end.min(map.rows())
			&& let Some(line) = map.line_to_wrap(row).filter(|&line| line <= last)
		{
			measure(map, line);
			row = map.row_of(line) + u64::from(map.line_rows(line));
		}
		let mut top = map.top_of(first);
		while top > 0
			&& map.top_of(first) - top < view / 2
			&& let Some(line) = map.line_to_wrap(top - 1)
		{
			measure(map, line);
			top = map.top_of(line);
		}
		self.unfill(&reshaped);
	}

	/// The primary caret's line, visual row and display column.
	pub(crate) fn caret_point(&mut self, doc: &Document) -> (usize, u64, u32) {
		self.text.map.point(&doc.text, self.sels.primary().head)
	}

	/// The top and bottom (viewport px) of the row holding byte `at`, when
	/// on screen.
	pub(crate) fn row_viewport(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		at: usize,
	) -> Option<(f32, f32)> {
		let m = self.font.metrics?;
		let (_, row, _) = self.text.map.point(&doc.text, at);
		let y = (row as f64).mul_add(f64::from(m.h), -self.offset());
		if y < -f64::from(m.h) || y > f64::from(self.text.size[1]) {
			return None;
		}
		let origin = ui.rect(self.nodes.text).raw();
		Some((origin.y + y as f32, origin.y + y as f32 + m.h))
	}

	/// Scrolls so byte `at` is visible with a margin of rows and columns;
	/// `center`: put its row mid-viewport. An inline view never scrolls
	/// vertically (its host's page does) but keeps the column in view.
	/// Either way it lays out at once, so an edit or a caret move shows this
	/// frame. Before the first layout it waits for it ([`CodeView::tick`]);
	/// every caller reveals the primary caret.
	pub fn reveal(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		at: usize,
		center: bool,
	) {
		self.catch_up(doc);
		self.clear_wheel();
		// A caret revealed inside a fold unfolds it (find, go to line, git
		// changes).
		if self.unfold_hiding(doc.text.byte_to_line(at.min(doc.text.len()))) {
			self.sync_marks(ui, doc);
		}
		let Some(m) = self.font.metrics.filter(|_| self.boxed()) else {
			self.scroll.reveal_due = Some(center);
			return;
		};
		self.scroll.reveal_due = None;
		let (line, row, mut col) = self.text.map.point(&doc.text, at);
		if self.layout == Layout::Block {
			let h = f64::from(m.h);
			let y = row as f64 * h;
			let off = self.offset();
			let view = f64::from(self.text.size[1]);
			if center {
				let to = self.centered(doc, at);
				self.set_offset(to);
			} else {
				let margin = (MARGIN_ROWS * h).min((view - h) * 0.5).max(0.0);
				if y < off + margin {
					self.set_offset(y - margin);
				} else if y + h > off + view - margin {
					self.set_offset(y + h + margin - view);
				}
			}
		}
		if !self.inlays.list.is_empty() {
			// The target need not be in the old frame. A caret at the
			// anchor stays before all hints at that byte.
			let sub = (row - self.text.map.row_of(line)) as u32;
			let (start, _) = self.text.map.row(&doc.text, line, sub);
			let first = doc.text.line_to_byte(line) + start.byte as usize;
			let from = self.inlays.list.partition_point(|h| h.byte < first);
			for hint in self.inlays.list[from..].iter().take_while(|h| h.byte < at) {
				col += hint.cells();
			}
		}
		if !self.text.map.wraps() || !self.inlays.list.is_empty() || self.scroll.x > 0.0 {
			let old = self.scroll.x;
			let x = f64::from(col as f32 * m.w);
			let text_w = f64::from(self.text.size[0] - self.gutter_cols(doc) as f32 * m.w);
			let margin = f64::from(MARGIN_COLS * m.w);
			if x < self.scroll.x + margin {
				self.scroll.x = (x - margin).max(0.0);
			} else if x > self.scroll.x + text_w - margin {
				self.scroll.x = x - text_w + margin;
			}
			if self.scroll.x != old {
				self.invalidate_windows();
			}
		}
		self.layout(ui, doc);
	}

	/// Where the view stands for the Rendered ↔ Source toggle (⌘E): the
	/// primary caret when its row is on screen, else the top visible line's
	/// start; with that row's top below the viewport's top (px, negative:
	/// above). Both views address text by source offset.
	pub fn source_anchor(&mut self, doc: &Document) -> (usize, f32) {
		self.catch_up(doc);
		let Some(m) = self.font.metrics else {
			return (doc.text.line_to_byte(self.scroll.anchor.line), 0.0);
		};
		let h = f64::from(m.h);
		let head = self.sels.primary().head;
		let (_, row, _) = self.text.map.point(&doc.text, head);
		let y = (row as f64).mul_add(h, -self.offset());
		if y >= 0.0 && y + h <= f64::from(self.text.size[1]) {
			return (head, y as f32);
		}
		let top = doc.text.line_to_byte(self.scroll.anchor.line);
		(
			top,
			-(f64::from(self.scroll.anchor.sub).mul_add(h, f64::from(self.scroll.anchor.px))) as f32,
		)
	}

	/// Whether the view has the box it reveals in: its first tick measures the
	/// cell, but can come ahead of its first layout. An inline view takes its
	/// height from its rows.
	pub(crate) fn boxed(&self) -> bool {
		self.layout == Layout::Inline || self.text.size[1] > 0.0
	}

	/// Whether the view has laid out (its row metrics are known): only
	/// then can it scroll ([`CodeView::place`] waits for it).
	pub const fn laid_out(&self) -> bool {
		self.font.metrics.is_some()
	}

	/// Scrolls so byte `at`'s row top sits `y` px below the viewport's top,
	/// snapped to device pixels so the toggle holds the line to ±0 px. An
	/// `at` taken from an older text (a position saved before edits landed)
	/// is clamped to the text and to the start of the character it is in.
	/// Before the first layout it waits for it ([`CodeView::tick`]) and
	/// replaces a reveal asked before it: the place is where the view opens.
	pub fn place(&mut self, ui: &mut stencil_ui::Document, doc: &Document, at: usize, y: f32) {
		self.catch_up(doc);
		self.clear_wheel();
		self.scroll.reveal_due = None;
		let Some(m) = self.font.metrics else {
			self.scroll.place_due = Some((at, y));
			return;
		};
		self.scroll.place_due = None;
		let (_, row, _) = self.text.map.point(&doc.text, doc.text.floor_char(at));
		let scale = f64::from(ui.scale.max(1.0));
		let target = (row as f64).mul_add(f64::from(m.h), -f64::from(y));
		self.set_offset((target * scale).round() / scale);
		self.layout(ui, doc);
	}

	/// Restores a saved anchor (a reopened block).
	pub fn set_anchor(&mut self, ui: &mut stencil_ui::Document, doc: &Document, anchor: Anchor) {
		self.catch_up(doc);
		self.clear_wheel();
		self.scroll.anchor = Anchor {
			line: anchor.line.min(doc.text.len_lines() - 1),
			sub:  anchor.sub,
			px:   anchor.px.max(0.0),
		};
		self.layout(ui, doc);
	}
}
