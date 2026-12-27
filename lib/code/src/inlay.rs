//! Inline inlay hints: muted type and parameter annotations rendered inside
//! code rows without disturbing logical caret or selection column mapping.

use std::ops::Range;

use stencil_textbuf::{Bias, ChangeSet};
use stencil_ui::gfx;

use crate::{
	CodeView, Document,
	cells::{Clusters, width},
};

/// Kind of an inline inlay hint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum InlayKind {
	/// Type annotation (e.g. `: usize`).
	Type,
	/// Parameter name annotation (e.g. `count:`).
	Parameter,
	/// Any other hint.
	#[default]
	Other,
}

impl InlayKind {
	/// Paint code stored in [`super::paint::RowInlay::kind`].
	#[must_use]
	pub const fn code(self) -> u8 {
		match self {
			Self::Type => 1,
			Self::Parameter => 2,
			Self::Other => 0,
		}
	}
}

/// Documentation for one part of an inlay label, or for the whole label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlayTooltip {
	/// UTF-8 bytes in the unpadded label. The first matching range wins.
	pub range:    Range<usize>,
	/// Documentation supplied with this hint.
	pub markdown: String,
}

/// A symbol or inlay under the pointer, anchored to its painted cells.
pub struct CodeHover<'a> {
	/// Document byte to query if the hint didn't supply its own documentation.
	pub byte:     usize,
	/// Viewport bounds of the hover target.
	pub rect:     gfx::Rect,
	/// An inlay's own documentation, when available.
	pub markdown: Option<&'a str>,
}

/// One inline inlay hint anchored at a UTF-8 byte offset in the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlayHint {
	/// Document byte offset where the hint appears.
	pub byte:          usize,
	/// Display label text (e.g. `": usize"` or `"name:"`).
	pub label:         String,
	/// Hint kind (Type / Parameter / Other).
	pub kind:          InlayKind,
	/// Insert a leading space before the hint label.
	pub padding_left:  bool,
	/// Insert a trailing space after the hint label.
	pub padding_right: bool,
	/// Label-part documentation, followed by any whole-hint fallback.
	pub tooltips:      Vec<InlayTooltip>,
}

impl InlayHint {
	/// Width on the same cell grid the painter uses for the label.
	pub(crate) fn cells(&self) -> u32 {
		label_cells(&self.label) + u32::from(self.padding_left) + u32::from(self.padding_right)
	}

	/// The uninterrupted run of cells at `cell` with the same documentation.
	pub(crate) fn tooltip(&self, cell: u32, cells: u32) -> (Range<u32>, Option<&str>) {
		let mut span = 0..cells;
		let pad = u32::from(self.padding_left);
		for tooltip in &self.tooltips {
			let start = if tooltip.range.start == 0 {
				0
			} else {
				pad + label_cells(&self.label[..tooltip.range.start])
			};
			let end = if tooltip.range.end == self.label.len() {
				cells
			} else {
				pad + label_cells(&self.label[..tooltip.range.end])
			};
			if cell < start {
				span.end = span.end.min(start);
			} else if cell >= end {
				span.start = span.start.max(end);
			} else {
				return (span.start.max(start)..span.end.min(end), Some(&tooltip.markdown));
			}
		}
		(span, None)
	}

	/// Formatted text rendered in cells (including optional padding spaces).
	#[must_use]
	pub fn display_text(&self) -> String {
		let mut out = String::with_capacity(self.label.len() + 2);
		if self.padding_left {
			out.push(' ');
		}
		out.push_str(&self.label);
		if self.padding_right {
			out.push(' ');
		}
		out
	}
}

fn label_cells(label: &str) -> u32 {
	Clusters::from(label, 0).map(|(_, c)| width(c).max(1)).sum()
}

/// A view's active inlay hints, sorted by byte offset and mapped through edits.
#[derive(Debug, Default)]
pub struct InlayHints {
	/// Sorted hints by `byte`.
	pub list: Vec<InlayHint>,
}

impl InlayHints {
	/// Replaces the hint list (sorted by byte offset; positions clamped to
	/// `len`, tooltips whose range does not fit their label dropped).
	pub fn set(&mut self, mut list: Vec<InlayHint>, len: usize) {
		for h in &mut list {
			h.byte = h.byte.min(len);
			h.tooltips
				.retain(|t| h.label.get(t.range.clone()).is_some());
		}
		list.retain(|h| !h.label.is_empty());
		list.sort_by_key(|h| h.byte);
		self.list = list;
	}

	/// Maps hint positions through an edit so hints stay anchored until
	/// refreshed.
	pub fn map(&mut self, changes: &ChangeSet) {
		for h in &mut self.list {
			h.byte = changes.map(h.byte, Bias::After);
		}
	}

	/// Clears all hints.
	pub fn clear(&mut self) {
		self.list.clear();
	}
}

impl CodeView {
	/// Replaces the view's inline inlay hints (empty clears them).
	pub fn set_inlay_hints(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		list: Vec<InlayHint>,
	) {
		self.catch_up(doc);
		self.inlays.set(list, doc.text.len());
		// Filled rows cache both placement and indices into the previous list.
		for row in &mut self.rows.frame.borrow_mut().rows {
			if row.ghost.is_none() {
				row.line = usize::MAX;
			}
		}
		self.layout(ui, doc);
	}

	/// Returns the view's current inlay hints.
	#[must_use]
	pub fn inlay_hints(&self) -> &[InlayHint] {
		&self.inlays.list
	}
}

#[cfg(test)]
mod tests {
	use stencil_textbuf::ChangeSet;

	use super::*;
	use crate::paint::{Row, RowInlay};

	#[test]
	fn hints_follow_edits_before_them() {
		let mut hints = InlayHints::default();
		hints.set(
			vec![InlayHint {
				byte:          5,
				label:         ": i32".into(),
				kind:          InlayKind::Type,
				padding_left:  false,
				padding_right: false,
				tooltips:      Vec::new(),
			}],
			20,
		);
		let cs = ChangeSet::insert(20, 0, "  ");
		hints.map(&cs);
		assert_eq!(hints.list[0].byte, 7);
	}

	#[test]
	fn tooltips_that_do_not_fit_their_label_are_dropped() {
		let tooltip = |range| InlayTooltip { range, markdown: "doc".into() };
		let mut hints = InlayHints::default();
		hints.set(
			vec![InlayHint {
				byte:          0,
				label:         ": →".into(),
				kind:          InlayKind::Type,
				padding_left:  false,
				padding_right: false,
				tooltips:      vec![tooltip(3..5), tooltip(2..9), tooltip(2..5)],
			}],
			0,
		);
		assert_eq!(hints.list[0].tooltips, [tooltip(2..5)]);
	}

	#[test]
	fn visual_and_logical_column_mapping_stays_consistent() {
		let mut row = Row::default();
		// Logical line: `let x = foo(1);`
		// Hint 1 at logical col 5 (`: i32`, width 5) -> visual cols 5..10
		// Hint 2 at logical col 12 (`n: `, width 3)  -> visual cols 17..20
		row.inlays
			.push(RowInlay { index: 0, col: 5, width: 5, text: ": i32".into(), kind: 1 });
		row.inlays
			.push(RowInlay { index: 1, col: 12, width: 3, text: "n: ".into(), kind: 2 });

		// Glyphs at or after a hint shift right; caret right at a hint stays
		// before it.
		assert_eq!(row.visual_col_glyph(4), 4);
		assert_eq!(row.visual_col_caret(5), 5);
		assert_eq!(row.visual_col_glyph(5), 10);
		assert_eq!(row.visual_col_caret(6), 11);
		assert_eq!(row.visual_col_caret(12), 17);
		assert_eq!(row.visual_col_glyph(12), 20);
		assert_eq!(row.visual_col_caret(13), 21);

		// Pointer hit-testing maps visual columns back to exact logical columns.
		assert!((row.logical_col(3.5) - 3.5).abs() < 1e-6);
		// Clicking anywhere inside hint 1 (visual 5..10) snaps to logical col 5.
		assert!((row.logical_col(7.2) - 5.0).abs() < 1e-6);
		// Clicking after hint 1 (visual 11.0) maps to logical 6.0.
		assert!((row.logical_col(11.0) - 6.0).abs() < 1e-6);
		// Clicking inside hint 2 (visual 17..20) snaps to logical col 12.
		assert!((row.logical_col(18.5) - 12.0).abs() < 1e-6);
		// Clicking after hint 2 (visual 21.0) maps to logical 13.0.
		assert!((row.logical_col(21.0) - 13.0).abs() < 1e-6);
	}
}
