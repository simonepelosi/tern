//! The view's host-facing accessors and settings: elements, selections,
//! focus, the caret style, font, line height, line numbers,
//! touch, wrap, tab stops and an inline view's range.

use std::{ops::Range, rc::Rc};

use stencil_kit::caret::CursorStyle;
use stencil_textbuf::Selections;
use stencil_ui::NodeId;

use crate::{Anchor, CodeView, Document, FONT_RANGE, Layout, WrapMode, paint};

/// How line numbers display in the gutter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineNumberMode {
	/// No line numbers.
	Off,
	/// 1-based absolute line numbers (`1`, `2`, `3`, …).
	#[default]
	Absolute,
	/// Distance from the primary caret's line (`0` on the caret's line).
	Relative,
	/// Absolute line number on the primary caret's line; relative distances
	/// above and below (ideal for Vim & keyboard navigation).
	Hybrid,
}

impl LineNumberMode {
	/// Whether this mode draws the line-number gutter column.
	#[must_use]
	pub const fn shows_gutter(self) -> bool {
		!matches!(self, Self::Off)
	}

	/// Cycles to the next line number mode: `Absolute -> Relative -> Hybrid ->
	/// Off -> Absolute`.
	#[must_use]
	pub const fn cycle(self) -> Self {
		match self {
			Self::Absolute => Self::Relative,
			Self::Relative => Self::Hybrid,
			Self::Hybrid => Self::Off,
			Self::Off => Self::Absolute,
		}
	}

	/// Computes the number to paint for 0-based `line`, given the primary
	/// caret's 0-based `caret_line` and `number_offset`.
	#[must_use]
	pub const fn display_number(
		self,
		line: usize,
		caret_line: usize,
		number_offset: isize,
	) -> Option<usize> {
		let abs = line as isize + 1 + number_offset;
		let abs = if abs < 0 { 0 } else { abs as usize };
		match self {
			Self::Off => None,
			Self::Absolute => Some(abs),
			Self::Relative => Some(line.abs_diff(caret_line)),
			Self::Hybrid => {
				if line == caret_line {
					Some(abs)
				} else {
					Some(line.abs_diff(caret_line))
				}
			},
		}
	}
}

/// Which whitespace characters render visibly (`·` for spaces, `→` for tabs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhitespaceMode {
	/// Never render whitespace indicators.
	None,
	/// Render whitespace inside selections (default).
	#[default]
	Selection,
	/// Render leading indentation, trailing whitespace, and multi-space runs
	/// (everything except single spaces between words).
	Boundary,
	/// Render only trailing whitespace at the end of lines.
	Trailing,
	/// Render every space and tab.
	All,
}

impl WhitespaceMode {
	/// Cycles to the next whitespace mode:
	/// `None -> Selection -> Boundary -> Trailing -> All -> None`.
	#[must_use]
	pub const fn cycle(self) -> Self {
		match self {
			Self::None => Self::Selection,
			Self::Selection => Self::Boundary,
			Self::Boundary => Self::Trailing,
			Self::Trailing => Self::All,
			Self::All => Self::None,
		}
	}

	/// Whether a whitespace character at byte offset `at` in a row (with
	/// leading indentation `0..leading_end` and trailing whitespace
	/// `trailing_start..`) should be painted.
	#[must_use]
	pub const fn should_render(
		self,
		at: usize,
		leading_end: usize,
		trailing_start: usize,
		in_selection: bool,
		adjacent_ws: bool,
	) -> bool {
		match self {
			Self::None => false,
			Self::Selection => in_selection,
			Self::Trailing => at >= trailing_start,
			Self::Boundary => at < leading_end || at >= trailing_start || adjacent_ws,
			Self::All => true,
		}
	}
}

impl CodeView {
	/// The root element (focus, measurement).
	pub const fn root(&self) -> NodeId {
		self.nodes.root
	}

	/// The painted text element (its painter draws rows, gutter and carets).
	pub const fn text_node(&self) -> NodeId {
		self.nodes.text
	}

	/// Another painter over the view's rows (a live mirror or thumbnail:
	/// it shares the rows and their placed glyphs, so it costs one more
	/// paint of rows already laid out).
	pub fn painted(&self) -> paint::TextPainted {
		paint::TextPainted(Rc::clone(&self.rows.frame))
	}

	/// The selections.
	pub const fn selections(&self) -> &Selections {
		&self.sels
	}

	/// The scroll anchor.
	pub const fn anchor(&self) -> Anchor {
		self.scroll.anchor
	}

	/// Whether soft wrap is on.
	pub const fn wraps(&self) -> bool {
		self.text.wrap.wraps()
	}

	/// Where soft wrap breaks lines.
	pub const fn wrap_mode(&self) -> WrapMode {
		self.text.wrap
	}

	/// The font size (px).
	pub const fn font(&self) -> u16 {
		self.font.size
	}

	/// Whether the view has keyboard focus.
	pub fn focused(&self, ui: &stencil_ui::Document) -> bool {
		ui.focused() == Some(self.nodes.root)
	}

	/// Makes typing replace the grapheme after each caret, never a line
	/// break (overwrite mode), or insert (the default).
	pub const fn set_overwrite(&mut self, on: bool) {
		self.carets.overwrite = on;
	}

	/// Whether typing overwrites ([`Self::set_overwrite`]).
	pub const fn overwrite(&self) -> bool {
		self.carets.overwrite
	}

	/// Gives the view keyboard focus.
	pub fn focus(&mut self, ui: &mut stencil_ui::Document) {
		if ui.focused() != Some(self.nodes.root) {
			ui.focus(self.nodes.root);
		}
		self.carets.epoch = ui.now;
	}

	/// Sets the host's caret style: its shape, blink, glide and the trails
	/// and pulses the primary caret leaves (focused).
	pub fn set_cursor(&mut self, ui: &mut stencil_ui::Document, style: CursorStyle) {
		if style != self.carets.cursor {
			self.carets.cursor = style;
			self.rows.frame.borrow_mut().shape = self.effective_cursor_shape();
			ui.mark_paint(self.nodes.text);
			// The next tick re-blinks and re-places the caret.
			let now = ui.now;
			ui.wake_at(now);
		}
	}

	/// Sets the font size; the cell is re-measured on the next tick.
	pub fn set_font(&mut self, ui: &mut stencil_ui::Document, px: u16) {
		let px = px.clamp(FONT_RANGE.0, FONT_RANGE.1);
		if px != self.font.size {
			self.font.size = px;
			self.font.metrics = None;
			self.rows.stale = true;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Sets the row height as a multiple of the font size.
	pub fn set_line_height(&mut self, ui: &mut stencil_ui::Document, factor: f32) {
		if (factor - self.font.line_height).abs() > f32::EPSILON {
			self.font.line_height = factor;
			self.font.metrics = None;
			self.rows.stale = true;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Turns line numbers on (`Absolute`) or off (`Off`).
	pub fn set_line_numbers(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		let mode = if on {
			if self.text.line_numbers.shows_gutter() {
				self.text.line_numbers
			} else {
				LineNumberMode::Absolute
			}
		} else {
			LineNumberMode::Off
		};
		self.set_line_number_mode(ui, mode);
	}

	/// Sets the gutter line-number display mode ([`LineNumberMode`]).
	pub fn set_line_number_mode(&mut self, ui: &mut stencil_ui::Document, mode: LineNumberMode) {
		if mode != self.text.line_numbers {
			self.text.line_numbers = mode;
			self.rows.stale = true;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Turns Sticky Scroll enclosing scope headers on or off.
	pub fn set_sticky_scroll(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if on != self.text.sticky_scroll {
			self.text.sticky_scroll = on;
			self.rows.stale = true;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Whether Sticky Scroll is enabled.
	pub const fn sticky_scroll(&self) -> bool {
		self.text.sticky_scroll
	}

	/// The current gutter line-number display mode.
	pub const fn line_number_mode(&self) -> LineNumberMode {
		self.text.line_numbers
	}

	/// Sets which whitespace characters draw visibly (`·` / `→`).
	pub fn set_whitespace(&mut self, ui: &mut stencil_ui::Document, mode: WhitespaceMode) {
		if mode != self.text.whitespace {
			self.text.whitespace = mode;
			self.rows.frame.borrow_mut().whitespace = mode;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// The current whitespace rendering mode.
	pub const fn whitespace(&self) -> WhitespaceMode {
		self.text.whitespace
	}

	/// Sets vertical column rulers / wrap guides (display columns, e.g. `&[80,
	/// 100]`).
	pub fn set_rulers(&mut self, ui: &mut stencil_ui::Document, rulers: &[u32]) {
		if self.text.rulers.as_slice() != rulers {
			self.text.rulers.clear();
			self.text.rulers.extend_from_slice(rulers);
			self
				.rows
				.frame
				.borrow_mut()
				.rulers
				.clone_from(&self.text.rulers);
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Configured vertical column rulers (display columns).
	pub fn rulers(&self) -> &[u32] {
		&self.text.rulers
	}

	/// Turns programming font ligatures (`->`, `=>`, `!=`, `===`, …) on or off.
	pub fn set_font_ligatures(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if self.text.ligatures != on {
			self.text.ligatures = on;
			self.rows.frame.borrow_mut().ligatures = on;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Whether programming font ligatures are enabled.
	pub const fn font_ligatures(&self) -> bool {
		self.text.ligatures
	}

	/// Numbers the first line shown `n` and the rest on from it (a hunk's
	/// first line in its file); `None`: document line `k` is `k + 1`.
	pub fn set_first_number(&mut self, ui: &mut stencil_ui::Document, n: Option<usize>) {
		if n != self.text.first_number {
			self.text.first_number = n;
			self.rows.stale = true;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// What the painter adds to `line + 1` for a line's number.
	pub(crate) fn number_offset(&self) -> isize {
		self
			.text
			.first_number
			.map_or_default(|n| n as isize - 1 - self.text.map.lines().start as isize)
	}

	/// Sets the display inset for continuation rows, without changing wrap mode
	/// or text.
	pub fn set_wrap_indent(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		indent: crate::WrapIndent,
	) {
		if self.text.map.set_wrap_indent(indent) {
			self.rewrap();
			self.layout(ui, doc);
		}
	}

	/// Whether a finger drives the view (a phone's shell): the root carries
	/// `.touch`.
	pub fn set_touch(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if self.input.touch != on {
			self.input.touch = on;
			ui.toggle_class(self.nodes.root, "touch", on);
			ui.toggle_class(self.nodes.root, "typing", on && self.carets.focused);
			if on && self.layout == Layout::Block {
				self.mount_strip(ui);
			} else {
				self.unmount_strip(ui);
				if self.input.hunk_bar.is_some() {
					self.close_hunk_bar(ui);
					self.sync_phantoms(false);
				}
			}
		}
	}

	/// Whether a finger drives the view ([`Self::set_touch`]).
	pub const fn touch(&self) -> bool {
		self.input.touch
	}

	/// Sets where soft wrap breaks lines ([`WrapMode::Never`]: off; off past
	/// the wrap tier too); the anchor line stays at the top.
	pub fn set_wrap(&mut self, ui: &mut stencil_ui::Document, doc: &Document, mode: WrapMode) {
		if mode != self.text.wrap {
			tracing::debug!(?mode, "soft wrap mode");
		}
		self.text.wrap = mode;
		if self.apply_wrap(doc) {
			self.layout(ui, doc);
		}
	}

	/// The number of display columns between tab stops.
	pub const fn tab_width(&self) -> u32 {
		self.text.map.tab()
	}

	/// Puts tab stops every `cells` cells (a host's tab size setting).
	pub fn set_tab_width(&mut self, ui: &mut stencil_ui::Document, doc: &Document, cells: u32) {
		if self.text.map.set_tab(cells) {
			self.rewrap();
			self.layout(ui, doc);
		}
	}

	/// The wrap width for the current box, or `None` when not wrapping.
	fn wrap_width(&self, doc: &Document) -> Option<u32> {
		let m = self.font.metrics?;
		(self.text.wrap.wraps() && doc.meta.tier().wrap()).then(|| {
			let text_w = self.text.size[0] - self.gutter_cols(doc) as f32 * m.w - m.w;
			(text_w / m.w).floor().max(8.0) as u32
		})
	}

	/// Applies the wrap setting and width to the map; true when rows
	/// changed.
	pub(crate) fn apply_wrap(&mut self, doc: &Document) -> bool {
		let width = self.wrap_width(doc);
		if !self.text.map.set_wrap(width, self.text.wrap) {
			return false;
		}
		self.rewrap();
		true
	}

	/// Row starts changed (wrap width or indent): measurements restart and
	/// every shown row is filled again (a kept row would keep its old text).
	fn rewrap(&mut self) {
		self.rail.marks_key = None;
		self.drop_travel();
		for row in &mut self.rows.frame.borrow_mut().rows {
			row.line = usize::MAX;
		}
		self.work.measuring = None;
		self.work.long_rows.clear();
		self.scroll.anchor.sub = 0;
		self.scroll.x = 0.0;
		self.rows.stale = true;
	}

	/// Shows `range` of the document (an inline view's lines: a code
	/// fence's body, starting at a line start); a no-op when unchanged.
	pub fn set_range(&mut self, ui: &mut stencil_ui::Document, doc: &Document, range: Range<usize>) {
		// The carets map through the edits since the version shown first:
		// clamped unmapped, they could land inside a character the edits
		// moved under them.
		self.follow(doc);
		let first = doc.text.byte_to_line(range.start.min(doc.text.len()));
		let last = doc.text.byte_to_line(range.end.min(doc.text.len()));
		let lines = first..(last + 1).max(first + 1);
		if self.text.map.lines() == lines && self.rows.seen.is_some() {
			return;
		}
		self.clear_wheel();
		self.text.map.reset(lines.clone());
		self.sync_phantoms(true);
		let (start, end) =
			(doc.text.line_to_byte(lines.start), doc.text.line_range(lines.end - 1).end);
		self.clamp_sels(&doc.text, start..end);
		self.restart_tracker(doc);
		self.rows.stale = true;
		self.layout(ui, doc);
	}

	/// Stands the rail beside the text as a column, always shown (a file's
	/// view: its changes and matches in sight), or (`false`) lays it over
	/// the text, fading in while scrolling. The text's box is the view's.
	pub fn set_railed(&self, ui: &mut stencil_ui::Document, on: bool) {
		ui.toggle_class(self.nodes.root, "railed", on);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn line_number_modes_compute_absolute_relative_and_hybrid() {
		// Caret on 0-based line 5 (1-based line 6).
		assert_eq!(LineNumberMode::Off.display_number(5, 5, 0), None);
		assert_eq!(LineNumberMode::Absolute.display_number(5, 5, 0), Some(6));
		assert_eq!(LineNumberMode::Absolute.display_number(2, 5, 0), Some(3));
		assert_eq!(LineNumberMode::Absolute.display_number(2, 5, 10), Some(13));

		assert_eq!(LineNumberMode::Relative.display_number(5, 5, 0), Some(0));
		assert_eq!(LineNumberMode::Relative.display_number(2, 5, 0), Some(3));
		assert_eq!(LineNumberMode::Relative.display_number(9, 5, 0), Some(4));

		// Hybrid shows real 1-based line on caret line, relative distances
		// elsewhere.
		assert_eq!(LineNumberMode::Hybrid.display_number(5, 5, 0), Some(6));
		assert_eq!(LineNumberMode::Hybrid.display_number(5, 5, 10), Some(16));
		assert_eq!(LineNumberMode::Hybrid.display_number(2, 5, 0), Some(3));
		assert_eq!(LineNumberMode::Hybrid.display_number(8, 5, 0), Some(3));
	}

	#[test]
	fn whitespace_modes_classify_leading_interior_trailing_and_selected() {
		// Row: "  a b  c  " -> leading_end = 2, trailing_start = 8.
		assert!(!WhitespaceMode::None.should_render(0, 2, 8, true, true));

		// Selection mode: only selected blanks.
		assert!(WhitespaceMode::Selection.should_render(3, 2, 8, true, false));
		assert!(!WhitespaceMode::Selection.should_render(0, 2, 8, false, true));

		// Trailing mode: only trailing blanks.
		assert!(!WhitespaceMode::Trailing.should_render(0, 2, 8, true, true));
		assert!(WhitespaceMode::Trailing.should_render(8, 2, 8, false, true));

		// Boundary mode: leading, trailing, and multi-space interior runs, NOT
		// single interior space.
		assert!(WhitespaceMode::Boundary.should_render(0, 2, 8, false, true));
		assert!(!WhitespaceMode::Boundary.should_render(3, 2, 8, false, false));
		assert!(WhitespaceMode::Boundary.should_render(5, 2, 8, false, true));
		assert!(WhitespaceMode::Boundary.should_render(8, 2, 8, false, true));

		// All mode: every blank.
		assert!(WhitespaceMode::All.should_render(3, 2, 8, false, false));
	}
}
