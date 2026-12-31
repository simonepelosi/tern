//! Diagnostics: ranges of a code view's text a host marks with a severity
//! and a message (a SQL error, invalid JSON), drawn as squiggles under the
//! text ([`super::paint`]) and explained in a small note under the range
//! while the primary caret is inside it or the pointer rests over it.
//!
//! The host sets them ([`super::CodeView::set_diagnostics`]); they follow
//! later edits (their ranges map through each change) until the host sets
//! new ones.

use std::ops::Range;

use stencil_textbuf::{Bias, ChangeSet, Rope};
use stencil_ui::css::Property as P;

use crate::{CodeView, Document};

/// How bad a diagnostic is: its squiggle's and note's tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Severity {
	/// Something is wrong (`--ed-diag-error`).
	Error,
	/// Something may be wrong (`--ed-diag-warn`).
	Warning,
	/// A remark (`--ed-diag-info`).
	Info,
	/// A subtle hint (`--ed-diag-hint`).
	Hint,
}

impl Severity {
	/// Its paint code in [`super::paint::Row::diags`].
	pub const fn code(self) -> u8 {
		match self {
			Self::Error => 0,
			Self::Warning => 1,
			Self::Info => 2,
			Self::Hint => 3,
		}
	}

	/// Its class on the note.
	const fn class(self) -> &'static str {
		match self {
			Self::Error => "error",
			Self::Warning => "warn",
			Self::Info | Self::Hint => "info",
		}
	}
}

/// One marked range of the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
	/// Document bytes it covers (an empty range marks the character at its
	/// start).
	pub range:    Range<usize>,
	/// How bad it is.
	pub severity: Severity,
	/// What is wrong, shown in the note.
	pub message:  String,
}

impl Diagnostic {
	/// An error over `range`.
	pub fn error(range: Range<usize>, message: impl Into<String>) -> Self {
		Self { range, severity: Severity::Error, message: message.into() }
	}

	/// Whether byte `at` falls in it (its end included, so a caret right
	/// after the marked text still names it).
	pub fn touches(&self, at: usize) -> bool {
		self.range.start <= at && at <= self.range.end.max(self.range.start + 1)
	}
}

/// A view's diagnostics and the note explaining one.
#[derive(Debug, Default)]
pub struct Diagnostics {
	/// The diagnostics, by start.
	pub list:  Vec<Diagnostic>,
	/// The one under the pointer.
	pub hover: Option<usize>,
	/// The note: which diagnostic it explains and its element.
	pub note:  Option<(usize, stencil_ui::NodeId)>,
}

impl Diagnostics {
	/// Replaces the list (sorted by start; ranges clamped to `text` and
	/// widened to whole characters).
	pub fn set(&mut self, mut list: Vec<Diagnostic>, text: &Rope) {
		for d in &mut list {
			d.range.start = text.floor_char(d.range.start);
			d.range.end = text.ceil_char(d.range.end).max(d.range.start);
		}
		list.sort_by_key(|d| d.range.start);
		self.list = list;
		self.hover = None;
	}

	/// Maps the ranges through an edit.
	pub fn map(&mut self, changes: &ChangeSet) {
		for d in &mut self.list {
			let start = changes.map(d.range.start, Bias::After);
			let end = changes.map(d.range.end, Bias::Before).max(start);
			d.range = start..end;
		}
	}

	/// The diagnostic the note explains: the hovered one, else the first
	/// one the caret at `caret` touches.
	pub fn shown(&self, caret: usize) -> Option<usize> {
		self
			.hover
			.or_else(|| self.list.iter().position(|d| d.touches(caret)))
	}

	/// The diagnostic covering byte `at` (the pointer), if any.
	pub fn at(&self, at: usize) -> Option<usize> {
		self
			.list
			.iter()
			.position(|d| d.range.start <= at && at < d.range.end.max(d.range.start + 1))
	}

	/// The note element's class for diagnostic `i`.
	pub fn note_class(&self, i: usize) -> &'static str {
		self.list.get(i).map_or("error", |d| d.severity.class())
	}
}

impl CodeView {
	/// Replaces the view's diagnostics with `list` (document byte ranges;
	/// empty clears them): squiggles under their text, and a note with the
	/// message while the primary caret is in one or the pointer rests on
	/// it. They follow later edits until the next call.
	pub fn set_diagnostics(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		list: Vec<Diagnostic>,
	) {
		self.catch_up(doc);
		self.diags.set(list, &doc.text);
		self.close_note(ui);
		self.layout(ui, doc);
	}

	/// The view's diagnostics, their ranges mapped through the edits since
	/// they were set.
	pub fn diagnostics(&self) -> &[Diagnostic] {
		&self.diags.list
	}

	/// The message of the diagnostic the note shows now, if any (hosts'
	/// automation state).
	pub fn diagnostic_note(&self) -> Option<&str> {
		let (i, _) = self.diags.note?;
		self.diags.list.get(i).map(|d| d.message.as_str())
	}

	/// Jumps to the next (`backward == false`, F8) or previous (`true`, ⇧F8)
	/// diagnostic in the view, wrapping around the ends of the document.
	/// Returns `true` when the caret moved to a diagnostic.
	pub fn step_diagnostic(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		backward: bool,
	) -> bool {
		self.catch_up(doc);
		if self.diags.list.is_empty() {
			return false;
		}
		let head = self.sels.primary().head;
		let target = if backward {
			self
				.diags
				.list
				.iter()
				.rev()
				.find(|d| d.range.start < head)
				.or_else(|| self.diags.list.last())
		} else {
			self
				.diags
				.list
				.iter()
				.find(|d| d.range.start > head)
				.or_else(|| self.diags.list.first())
		};
		let Some(at) = target.map(|d| d.range.start) else {
			return false;
		};
		self.goto_diagnostic(ui, doc, at)
	}

	/// Moves the primary caret to diagnostic byte `at`, glides scroll to center
	/// it, flashes its line, and opens its diagnostic note.
	pub(crate) fn goto_diagnostic(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		at: usize,
	) -> bool {
		let at = at.min(doc.text.len());
		let from = self.offset();
		self.sels = stencil_textbuf::Selections::caret(at);
		self.drop_ghost_if_detached();
		self.diags.hover = None;
		self.reveal(ui, doc, at, true);
		self.glide_from(ui, doc, from, at);
		let line = doc.text.byte_to_line(at);
		self.rows.frame.borrow_mut().flash = Some((line, ui.now));
		self.layout(ui, doc);
		self.sync_note(ui, doc);
		true
	}

	/// The pointer rests over diagnostic `i` (`None`: over none).
	pub(crate) fn hover_diagnostic(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		i: Option<usize>,
	) {
		if self.diags.hover == i {
			return;
		}
		self.diags.hover = i;
		self.sync_note(ui, doc);
	}

	/// Shows the note of the diagnostic the caret or the pointer is on (or
	/// none), under the start of its range.
	pub(crate) fn sync_note(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let want = if self.carets.focused || self.diags.hover.is_some() {
			self.diags.shown(self.sels.primary().head)
		} else {
			None
		};
		if want != self.diags.note.map(|(i, _)| i) {
			self.close_note(ui);
			if let Some(i) = want {
				let class = self.diags.note_class(i);
				let message = self.diags.list[i].message.clone();
				let node = stencil_kit::mount_tooltip(ui, self.nodes.root, &message);
				ui.add_class(node, "ed-diag");
				ui.add_class(node, class);
				self.diags.note = Some((i, node));
			}
		}
		self.place_note(ui, doc);
	}

	/// Removes the diagnostic note.
	fn close_note(&mut self, ui: &mut stencil_ui::Document) {
		if let Some((_, node)) = self.diags.note.take() {
			ui.remove(node);
		}
	}

	/// Keeps the note clear of its diagnostic's text as the view scrolls:
	/// under the range's last row, or above its first row when the measured
	/// bubble would overflow the bottom; left-aligned with the range's first
	/// character and kept inside the view.
	fn place_note(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let _span = tracing::trace_span!("place_note").entered();
		let (Some((i, node)), Some(m)) = (self.diags.note, self.font.metrics) else {
			return;
		};
		let Some(d) = self.diags.list.get(i) else {
			self.close_note(ui);
			return;
		};
		let len = doc.text.len();
		let start = d.range.start.min(len);
		// A range ending at a line's start covers nothing on that line.
		let mut end = d.range.end.clamp(start, len);
		let end_line = doc.text.byte_to_line(end);
		if end > start
			&& end_line > doc.text.byte_to_line(start)
			&& doc.text.line_to_byte(end_line) == end
		{
			end -= 1;
		}
		let (_, first, col) = self.text.map.point(&doc.text, start);
		let frame = self.rows.frame.borrow();
		let col = frame
			.index(first)
			.map_or(col, |i| frame.rows[i].visual_col_glyph(col));
		let (_, last, _) = self.text.map.point(&doc.text, end);
		let row_h = f64::from(m.h);
		let (offset, over) = (self.offset(), f64::from(self.scroll.band.over));
		let row_top = |row: u64| (row as f64).mul_add(row_h, -offset) + over;
		let size = ui.rect(node).raw();
		// Not laid out yet: assume two rows.
		let (note_w, note_h) = if size.h > 0.0 {
			(f64::from(size.w), f64::from(size.h))
		} else {
			(0.0, row_h * 2.0)
		};
		let view_w = f64::from(self.text.size[0]);
		let view_h = f64::from(self.text.size[1]);
		let below = row_top(last) + row_h + 2.0;
		let above = row_top(first) - 2.0 - note_h;
		let y = if below + note_h > view_h && above >= 0.0 {
			ui.add_class(node, "above");
			above
		} else {
			ui.remove_class(node, "above");
			below
		};
		let gutter = f64::from(self.gutter_cols(doc) as f32 * m.w);
		let x = f64::from(col as f32 * m.w) + gutter - self.scroll.x;
		let x = x.min(view_w - note_w - 4.0).max(gutter);
		// Window px into the note's style: over its zoom.
		let z = f64::from(ui.current_zoom(node));
		ui.style(node).set(P::Top, y / z).set(P::Left, x / z);
	}
}

#[cfg(test)]
mod tests {
	use stencil_textbuf::ChangeSet;

	use super::*;

	#[test]
	fn ranges_follow_edits_before_and_inside_them() {
		let text = "SELECT * FROM nope;";
		let mut d = Diagnostics::default();
		d.set(vec![Diagnostic::error(14..18, "no such table: nope")], &Rope::from(text));
		// Insert two bytes at the start: the range shifts.
		let cs = ChangeSet::insert(text.len(), 0, "  ");
		d.map(&cs);
		assert_eq!(d.list[0].range, 16..20);
		// Delete the whole marked word: the range collapses, not inverts.
		let cs = ChangeSet::delete(text.len() + 2, 16..20);
		d.map(&cs);
		assert_eq!(d.list[0].range, 16..16);
	}

	#[test]
	fn the_caret_names_the_diagnostic_it_touches_and_hover_wins() {
		let mut d = Diagnostics::default();
		let text = Rope::from("a".repeat(20).as_str());
		d.set(vec![Diagnostic::error(10..12, "b"), Diagnostic::error(0..4, "a")], &text);
		assert_eq!(d.list[0].message, "a", "sorted by start");
		assert_eq!(d.shown(4), Some(0), "the end touches");
		assert_eq!(d.shown(6), None);
		assert_eq!(d.at(4), None, "the pointer needs to be over the text");
		d.hover = Some(1);
		assert_eq!(d.shown(2), Some(1));
	}

	#[test]
	fn ranges_clamp_to_the_text_and_whole_characters() {
		let mut d = Diagnostics::default();
		let text = Rope::from("{é中}");
		d.set(vec![Diagnostic::error(30..40, "x")], &text);
		assert_eq!(d.list[0].range, 7..7);
		d.set(vec![Diagnostic::error(1..2, "x"), Diagnostic::error(4..5, "y")], &text);
		assert_eq!(d.list[0].range, 1..3);
		assert_eq!(d.list[1].range, 3..6);
	}
}
