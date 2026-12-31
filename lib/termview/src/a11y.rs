//! The grid's cells for assistive technologies: the rows its element
//! paints as one text window, one line per row, with the terminal cursor as
//! its caret (the rows element's [`stencil_ui::Painted::accessible_text`]).
//! Each draw only notes whether what it shows changed; the text is built
//! when an assistive technology reads it.

use stencil_term::Run;
use stencil_ui::{AccessibleText, Document, NodeId, gfx, input::MAX_ACCESSIBLE_TEXT};

use crate::{
	look::{cell_starts, char_cols},
	paint::Frame,
};

/// What a grid shows assistive technologies besides its frame's rows: the
/// grid notes each draw ([`Text::note`]), its document reads it.
#[derive(Default)]
pub struct Text {
	/// How many of the frame's rows are the grid's (the rest are prompt
	/// bars and an IME composition drawn over them).
	rows:       usize,
	/// The terminal cursor's (row, column) in the shown rows.
	caret:      Option<(u16, u16)>,
	/// Bumped by every draw that changed what shows.
	generation: u64,
}

impl Text {
	/// A draw left `rows` grid rows and the cursor at `caret`; `changed`
	/// when it changed the rows it shows.
	pub fn note(&mut self, rows: usize, caret: Option<(u16, u16)>, changed: bool) {
		if changed || self.rows != rows || self.caret != caret {
			self.rows = rows;
			self.caret = caret;
			self.generation = self.generation.wrapping_add(1);
		}
	}

	/// Bumped whenever [`Self::text`] would read other text.
	pub const fn generation(&self) -> u64 {
		self.generation
	}

	/// The window of text `frame`'s grid rows show, painted into `el`.
	pub fn text(&self, frame: &Frame, doc: &Document, el: NodeId) -> AccessibleText {
		let rows = &frame.rows[..self.rows.min(frame.rows.len())];
		let caret = self.caret;
		let layout = doc.node(el).layout();
		let left = layout.border.left + layout.padding.left;
		let top = layout.border.top + layout.padding.top;
		let width = (layout.width - left - layout.border.right - layout.padding.right).max(0.0);
		let h = frame.metrics.map_or(0.0, |m| m.h);
		let mut text = String::new();
		let mut chars = 0;
		let mut at = None;
		let mut line_rects = Vec::with_capacity(rows.len());
		for (r, row) in rows.iter().enumerate() {
			let start = text.len() + usize::from(r > 0);
			if r > 0 {
				text.push('\n');
			}
			let col = caret
				.filter(|&(cr, _)| usize::from(cr) == r)
				.map(|(_, c)| c);
			let caret_at = line(row.logical_runs().unwrap_or_default(), col, &mut text);
			chars += text[start..].chars().count() + 1;
			if chars > MAX_ACCESSIBLE_TEXT {
				// Whole lines only: the window ends before this one.
				text.truncate(start.saturating_sub(1));
				break;
			}
			if let Some(byte) = caret_at {
				at = Some(start + byte);
			}
			#[expect(clippy::cast_precision_loss, reason = "a visible row index")]
			let y = frame.tops.get(r).copied().unwrap_or(r as f32 * h);
			line_rects.push(gfx::Rect::new(left, top + y, width, h));
		}
		let at = at.unwrap_or(0);
		AccessibleText { text, start_line: 0, selection: (at, at), line_rects }
	}
}

/// Appends the text of a row's `runs` to `out` (blank cells as spaces,
/// trailing blanks dropped); returns the byte in it of the cell at column
/// `caret`, the line kept up to it.
fn line(runs: &[Run], caret: Option<u16>, out: &mut String) -> Option<usize> {
	let start = out.len();
	let mut col = 0;
	let mut at = None;
	let mut starts = Vec::new();
	for run in runs {
		if let Some(c) = caret
			&& at.is_none()
			&& c < run.col
		{
			at = Some(out.len() - start + usize::from(c.saturating_sub(col)));
		}
		pad(out, run.col.saturating_sub(col));
		if let Some(c) = caret
			&& at.is_none()
			&& c < run.col.saturating_add(run.cols)
		{
			cell_starts(run, &mut starts);
			let cell = usize::from((c - run.col) / char_cols(run).unwrap_or_else(|| run.cols.max(1)));
			at = Some(out.len() - start + starts.get(cell).copied().unwrap_or(run.text.len()));
		}
		out.push_str(&run.text);
		col = run.col.saturating_add(run.cols);
	}
	if let Some(c) = caret
		&& at.is_none()
	{
		pad(out, c.saturating_sub(col));
		at = Some(out.len() - start);
	}
	let kept = out[start..].trim_end().len().max(at.unwrap_or(0));
	out.truncate(start + kept);
	at
}

/// Appends `n` spaces to `out`.
fn pad(out: &mut String, n: u16) {
	out.extend(std::iter::repeat_n(' ', usize::from(n)));
}

#[cfg(test)]
mod tests {
	use stencil_term::Screen;

	use super::*;

	/// The text of row 0 of a screen fed `input`, with the caret at
	/// column `caret`.
	fn row(input: &str, caret: Option<u16>) -> (String, Option<usize>) {
		let mut screen = Screen::new(20, 2);
		screen.feed(input.as_bytes());
		let mut out = String::new();
		let at = line(&screen.runs(0), caret, &mut out);
		(out, at)
	}

	#[test]
	fn a_row_reads_as_its_text_with_the_caret_where_the_cursor_is() {
		assert_eq!(row("$ ls", None), ("$ ls".to_owned(), None));
		assert_eq!(row("$ ", Some(2)), ("$ ".to_owned(), Some(2)), "kept up to the caret");
		assert_eq!(row("a\x1b[5Gb", Some(2)), ("a   b".to_owned(), Some(2)), "blank cells");
		assert_eq!(row("日本", Some(2)), ("日本".to_owned(), Some(3)), "a wide cell's text");
	}

	#[test]
	fn a11y_text_is_logical_for_mixed_rows() {
		use stencil_ui::Tag;

		use crate::{Metrics, paint::Row};

		let mut screen = Screen::new(30, 2);
		screen.feed("שלום src/main.rs\r\nمرحبا 123".as_bytes());
		let mut frame = Frame::default();
		frame.metrics = Some(Metrics { font: 13, w: 8.0, h: 17.0, advance: 8.0 });
		frame.rows.resize_with(2, Row::default);
		for row in 0..2u16 {
			frame.rows[usize::from(row)].set(screen.runs(row));
		}
		// The rows draw reordered: row 0's Hebrew word is at its right end.
		let row = &frame.rows[0];
		assert_eq!(row.shown(0), 15);
		assert_eq!(row.shown(5), 0);
		assert!(row.reads_rtl(15));

		let mut doc = Document::new();
		let el = doc.create(Tag::Div);
		doc.append(doc.body(), el);
		doc.set_style(el, "width:300px;height:100px");
		doc.update(0.0);
		let mut text = Text::default();
		// The caret on `ם`, the fourth logical cell of row 0 (drawn at column
		// 12).
		text.note(2, Some((0, 3)), true);
		let out = text.text(&frame, &doc, el);
		assert_eq!(out.text, "שלום src/main.rs\nمرحبا 123");
		assert_eq!(out.selection, (6, 6), "the logical cell's byte offset");
		assert_eq!(out.line_rects.len(), 2);
		// A caret on row 1's `ا`, the fifth logical cell of the Arabic row.
		text.note(2, Some((1, 4)), true);
		let out = text.text(&frame, &doc, el);
		assert_eq!(out.text, "שלום src/main.rs\nمرحبا 123");
		assert_eq!(out.selection, (29, 29));
	}
}
