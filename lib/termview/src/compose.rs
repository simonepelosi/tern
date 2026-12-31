//! IME composition drawn inline, as Terminal.app and iTerm2 do: the marked
//! text laid out as cells from the terminal cursor, the way the program will
//! print it once committed (wide characters take two columns), underlined.
//! The grid paints it over the cursor row, clearing only the cells it
//! covers, and the cursor and the hidden IME field move to the IME's caret
//! inside it (the system's candidate window anchors at that field). Typing
//! the grid holds for its program ([`crate::TermPolicy::holds`]) draws
//! the same way, ahead of the marked text ([`marked`]).

use std::borrow::Cow;

use stencil_term::{Run, Screen};
use stencil_ui::input::Preedit;

/// SGR 4: marked text is underlined, as the system draws it in text views.
const UNDERLINE: &[u8] = b"\x1b[4m";

/// The text drawn at the cursor: the typing the grid holds for its program
/// (`held`) and then the IME's `preedit`, the caret at the IME's caret, else
/// after both. `None` when both are empty.
pub fn marked<'a>(held: &str, preedit: Option<&'a Preedit>) -> Option<Cow<'a, Preedit>> {
	if held.is_empty() {
		return preedit.map(Cow::Borrowed);
	}
	let shift = |(start, end): (usize, usize)| (start + held.len(), end + held.len());
	Some(Cow::Owned(match preedit {
		Some(p) => Preedit { text: format!("{held}{}", p.text), cursor: p.cursor.map(shift) },
		None => Preedit { text: held.to_owned(), cursor: None },
	}))
}

/// Marked text placed on the cursor row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composition {
	/// The viewport row it shows on.
	pub row:   u16,
	/// The first column of the composition.
	pub start: u16,
	/// Its cells as runs at their columns.
	pub runs:  Vec<Run>,
	/// The column after its last cell.
	pub end:   u16,
	/// The column of the IME's caret: where the cursor shows.
	pub caret: u16,
}

impl Composition {
	/// `preedit` laid out from cursor cell `(row, col)` on a row of `cols`
	/// columns (control characters dropped); `None` when it shows nothing.
	///
	/// It starts at the cursor unless it would run past the row's right
	/// edge (with a column left for the cursor when the caret ends it): then
	/// it moves left to end there, over the text before the cursor, and
	/// marked text wider than the whole row shows its tail. It never leaves
	/// the grid.
	pub fn lay_out(preedit: &Preedit, (row, col): (u16, u16), cols: u16) -> Option<Self> {
		let chars: Vec<(usize, char)> = preedit
			.text
			.char_indices()
			.filter(|(_, c)| !c.is_control())
			.collect();
		let caret_byte = preedit.cursor.map_or(preedit.text.len(), |c| c.1);
		let caret = chars.partition_point(|&(at, _)| at < caret_byte);
		// Printed one character at a time on a scratch row wide enough for
		// all of them, the program's way (clusters, wide characters): the
		// columns taken after each.
		let wide = u16::try_from(chars.len() * 2 + 2).unwrap_or(u16::MAX);
		let mut scratch = Screen::new(wide, 1);
		scratch.feed(UNDERLINE);
		let mut after = Vec::with_capacity(chars.len() + 1);
		after.push(0);
		let mut buf = [0; char::MAX_LEN_UTF8];
		for &(_, c) in &chars {
			scratch.feed(c.encode_utf8(&mut buf).as_bytes());
			after.push(scratch.cursor_cell().map_or_default(|(_, at)| at));
		}
		let total = after.last().copied().unwrap_or(0);
		let tail_caret = u16::from(caret == chars.len());
		// The first character shown: the tail that fits, never starting
		// inside a cluster (on a mark that takes no column).
		let mut first = 0;
		if total + tail_caret > cols {
			first = after.partition_point(|&a| a < total + tail_caret - cols);
			while first < chars.len() && after[first + 1] == after[first] {
				first += 1;
			}
			let tail: String = chars[first..].iter().map(|&(_, c)| c).collect();
			scratch = Screen::new(wide, 1);
			scratch.feed(UNDERLINE);
			scratch.feed(tail.as_bytes());
		}
		let shown = total - after[first];
		if shown == 0 {
			return None;
		}
		let start = col.min(cols.saturating_sub(shown + tail_caret));
		let mut runs = scratch.runs(0);
		for run in &mut runs {
			run.col += start;
		}
		Some(Self {
			row,
			start,
			runs,
			end: start + shown,
			caret: start + after[caret.max(first)] - after[first],
		})
	}
}

#[cfg(test)]
mod tests {
	use stencil_term::Underline;

	use super::*;

	/// `text` composing with the caret at byte `caret` (its end: `None`).
	fn preedit(text: &str, caret: Option<usize>) -> Preedit {
		Preedit { text: text.into(), cursor: caret.map(|c| (c, c)) }
	}

	/// The runs as (column, columns, text).
	fn cells(c: &Composition) -> Vec<(u16, u16, &str)> {
		c.runs
			.iter()
			.map(|r| (r.col, r.cols, r.text.as_str()))
			.collect()
	}

	#[test]
	fn marked_text_starts_at_the_cursor_wide_characters_taking_two_columns() {
		let c = Composition::lay_out(&preedit("a고", None), (3, 10), 80).expect("shown");
		assert_eq!(c.row, 3);
		assert_eq!(cells(&c), [(10, 1, "a"), (11, 2, "고")]);
		assert!(
			c.runs
				.iter()
				.all(|r| r.pen.underline == Underline::Straight)
		);
		assert_eq!((c.end, c.caret), (13, 13), "the cursor follows it");
	}

	#[test]
	fn the_cursor_shows_at_the_ime_caret_inside_it() {
		let c = Composition::lay_out(&preedit("にほん", Some(3)), (0, 4), 80).expect("shown");
		assert_eq!((c.end, c.caret), (10, 6));
	}

	#[test]
	fn marked_text_at_the_right_edge_moves_left_to_stay_on_the_row() {
		let c = Composition::lay_out(&preedit("고", None), (0, 79), 80).expect("shown");
		assert_eq!(cells(&c), [(77, 2, "고")], "a column left for the cursor");
		assert_eq!(c.caret, 79);
		let c = Composition::lay_out(&preedit("고", Some(0)), (0, 79), 80).expect("shown");
		assert_eq!(cells(&c), [(78, 2, "고")], "the caret on it: up to the edge");
	}

	#[test]
	fn marked_text_wider_than_the_row_shows_its_tail() {
		let c = Composition::lay_out(&preedit("가나다", None), (0, 2), 4).expect("shown");
		assert_eq!(cells(&c), [(1, 2, "다")]);
		assert_eq!(c.caret, 3);
		let c = Composition::lay_out(&preedit("가나다", Some(0)), (0, 0), 4).expect("shown");
		assert_eq!(c.caret, 0, "a caret before the tail shows at its start");
	}

	#[test]
	fn held_typing_draws_ahead_of_the_marked_text_the_caret_at_the_imes() {
		assert_eq!(marked("", None), None);
		let ime = preedit("にほ", Some(3));
		let both = marked("ab", Some(&ime)).expect("drawn");
		assert_eq!(*both, preedit("abにほ", Some(5)));
		let c = Composition::lay_out(&both, (0, 0), 80).expect("shown");
		assert_eq!((c.end, c.caret), (6, 4), "the caret inside the marked text");
		assert_eq!(*marked("ab", None).expect("drawn"), preedit("ab", None));
	}

	#[test]
	fn control_characters_and_empty_text_show_nothing() {
		assert_eq!(Composition::lay_out(&preedit("\n\t", None), (0, 0), 80), None);
		let c = Composition::lay_out(&preedit("a\nb", Some(2)), (0, 0), 80).expect("shown");
		assert_eq!((cells(&c), c.caret), (vec![(0, 2, "ab")], 1));
	}
}
