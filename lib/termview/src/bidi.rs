//! Bidirectional rows: a row's runs, read in logical order, moved to the
//! columns they show at (UAX #9). Only what is drawn moves: the screen, its
//! selection and what programs are sent keep logical columns, which
//! [`Bidi::shown`] and [`Bidi::logical`] map to and from drawn ones.
//!
//! Box-drawing and block characters stay in their columns and split the row
//! into pieces ordered on their own, so tables and split panes keep their
//! grid. A piece keeps its place: its text is reordered within the columns it
//! covers, never moved to the row's right edge.

use std::ops::Range;

use icu_properties::{CodePointMapData, props::JoiningType};
use stencil_term::Run;
use stencil_ui::text::{Direction, order_cells, strong};

use crate::{
	look::{cell_starts, char_cols},
	paint::Sprite,
};

/// Joins the letter beside it as a neighbor would (ZERO WIDTH JOINER).
const ZWJ: char = '\u{200d}';

/// Characters that end a prompt or quote an argument: left-to-right text
/// holding one before the first right-to-left letter is a command line, not
/// prose that starts with a foreign word.
const COMMAND: [char; 11] = ['$', '%', '#', '>', '❯', '➜', '›', 'λ', '"', '\'', '='];

/// How a reordered row maps to the one read from the screen.
pub struct Bidi {
	/// The runs in logical order, as read.
	pub runs: Vec<Run>,
	/// Whether each drawn run reads right to left.
	pub rtl:  Vec<bool>,
	/// The drawn column of each logical one; those past the end stay.
	columns:  Vec<u16>,
}

impl Bidi {
	/// The column logical column `col` is drawn at.
	pub fn shown(&self, col: u16) -> u16 {
		// Columns past the last cell stay.
		self.columns.get(usize::from(col)).copied().unwrap_or(col)
	}

	/// The stretches of columns (first, count) the `cols` from logical column
	/// `col` on are drawn at, left to right.
	pub fn spans(&self, col: u16, cols: u16) -> Vec<(u16, u16)> {
		let mut shown: Vec<u16> = (col..col.saturating_add(cols))
			.map(|c| self.shown(c))
			.collect();
		shown.sort_unstable();
		shown
			.chunk_by(|a, b| a + 1 == *b)
			.map(|span| (span[0], span.len() as u16))
			.collect()
	}

	/// Whether column `col` of the `drawn` runs reads right to left.
	pub fn reads_rtl(&self, drawn: &[Run], col: u16) -> bool {
		let at = drawn.partition_point(|run| run.col + run.cols <= col);
		drawn.get(at).is_some_and(|run| run.col <= col) && self.rtl[at]
	}

	/// The logical column drawn at column `col`.
	pub fn logical(&self, col: u16) -> u16 {
		self
			.columns
			.iter()
			.position(|&shown| shown == col)
			.and_then(|at| u16::try_from(at).ok())
			.unwrap_or(col)
	}
}

/// One character cell of a row.
struct Cell<'a> {
	/// The run it belongs to (`None`: a blank between runs).
	run:   Option<usize>,
	text:  &'a str,
	/// Its first logical column, and the one it is drawn at.
	col:   u16,
	shown: u16,
	cols:  u16,
	/// Its embedding level: right to left when odd.
	level: u8,
	/// Stays in its columns and parts the row there.
	fixed: bool,
}

impl Cell<'_> {
	const fn is_rtl(&self) -> bool {
		self.level % 2 == 1
	}
}

/// `runs` moved to the columns they show at, left to right, and how they map
/// to the ones read; a row without a right-to-left letter draws as it is.
pub fn reorder(runs: Vec<Run>) -> (Vec<Run>, Option<Bidi>) {
	reorder_with(runs, &[], None)
}

/// [`reorder`] keeping the columns marked in `fixed` (OSC 66 continuation
/// columns) in place, and treating columns before `input_start` as a shell
/// prompt whose command line reads left to right.
pub fn reorder_with(
	runs: Vec<Run>,
	fixed: &[bool],
	input_start: Option<u16>,
) -> (Vec<Run>, Option<Bidi>) {
	if !runs.iter().any(|run| has_rtl(&run.text)) {
		return (runs, None);
	}
	let (drawn, rtl, columns) = place(&runs, fixed, input_start);
	(drawn, Some(Bidi { runs, rtl, columns }))
}

/// `runs` at the columns they show at, whether each reads right to left, and
/// the drawn column of each logical one.
fn place(
	runs: &[Run],
	fixed: &[bool],
	input_start: Option<u16>,
) -> (Vec<Run>, Vec<bool>, Vec<u16>) {
	let mut cells = cells(runs, fixed, input_start);
	for piece in cells.chunk_by_mut(|a, b| !a.fixed && !b.fixed) {
		let blank = |cell: &Cell<'_>| cell.text.trim().is_empty();
		let from = piece.iter().position(|cell| !blank(cell)).unwrap_or(0);
		let to = piece
			.iter()
			.rposition(|cell| !blank(cell))
			.map_or(from, |at| at + 1);
		order(&mut piece[from..to], input_start.is_some());
	}
	let end = cells.last().map_or(0, |cell| cell.col + cell.cols);
	let mut columns: Vec<u16> = (0..end).collect();
	for cell in &cells {
		for i in 0..cell.cols {
			columns[usize::from(cell.col + i)] = cell.shown + i;
		}
	}
	let mut drawn = Vec::with_capacity(runs.len());
	let mut from = 0;
	for group in cells.chunk_by(|a, b| {
		a.run == b.run
			&& a.level == b.level
			&& if a.is_rtl() {
				b.shown + b.cols == a.shown
			} else {
				a.shown + a.cols == b.shown
			}
	}) {
		let range = from..from + group.len();
		from = range.end;
		if let Some(at) = group[0].run {
			let run = &runs[at];
			// A sized block goes as it is, whatever cells its text has.
			let run = if block(run) {
				run.clone()
			} else {
				piece(run, &cells, range)
			};
			drawn.push((run, group[0].is_rtl()));
		}
	}
	drawn.sort_by_key(|(run, _)| run.col);
	let (drawn, rtl) = drawn.into_iter().unzip();
	(drawn, rtl, columns)
}

/// Whether `text` holds a right-to-left letter.
fn has_rtl(text: &str) -> bool {
	// All are U+0590 or above: UTF-8 lead byte 0xD6 or more.
	text.bytes().any(|b| b >= 0xd6) && text.chars().any(is_rtl)
}

fn is_rtl(c: char) -> bool {
	strong(c) == Some(Direction::Rtl)
}

/// Whether `run` is a block of its own size (OSC 66), whose text has no cells
/// to move.
fn block(run: &Run) -> bool {
	run.multicell.is_some() || char_cols(run).is_none()
}

/// The cells of `runs`, blanks between them included.
fn cells<'a>(runs: &'a [Run], fixed: &[bool], input_start: Option<u16>) -> Vec<Cell<'a>> {
	let locked = |col: u16| {
		fixed.get(usize::from(col)).copied().unwrap_or(false)
			|| input_start.is_some_and(|start| col < start)
	};
	let mut cells = Vec::new();
	let mut starts = Vec::new();
	let mut end = 0;
	for (at, run) in runs.iter().enumerate() {
		cells.extend((end..run.col).map(|col| Cell {
			run: None,
			text: " ",
			col,
			shown: col,
			cols: 1,
			level: 0,
			fixed: locked(col),
		}));
		end = run.col + run.cols;
		let Some(cols) = char_cols(run).filter(|_| !block(run)) else {
			cells.push(Cell {
				run:   Some(at),
				text:  &run.text,
				col:   run.col,
				shown: run.col,
				cols:  run.cols,
				level: 0,
				fixed: true,
			});
			continue;
		};
		cell_starts(run, &mut starts);
		starts.push(run.text.len());
		let mut col = run.col;
		for span in starts.windows(2) {
			let text = &run.text[span[0]..span[1]];
			let fixed = text.chars().next().and_then(Sprite::of).is_some() || locked(col);
			cells.push(Cell { run: Some(at), text, col, shown: col, cols, level: 0, fixed });
			col += cols;
		}
	}
	cells
}

/// Orders `cells`, one paragraph, within the columns they cover.
fn order(cells: &mut [Cell<'_>], command: bool) {
	let mut text = String::new();
	let mut starts = vec![0];
	for cell in &*cells {
		text.push_str(cell.text);
		starts.push(u32::try_from(text.len()).unwrap_or(u32::MAX));
	}
	let Some(first) = text.find(is_rtl) else {
		return;
	};
	let order = order_cells(&text, &starts, reads_rtl(&text, first, command));
	for (cell, level) in cells.iter_mut().zip(order.levels) {
		cell.level = level;
	}
	let mut col = cells[0].col;
	for at in order.visual {
		let cell = &mut cells[at as usize];
		cell.shown = col;
		col += cell.cols;
	}
}

/// Whether `text`, whose first right-to-left letter is at byte `first`, reads
/// right to left as a whole: never for a prompt or command line, otherwise
/// when no other letter comes before that one, or when prose that only starts
/// with foreign words is mostly right to left (a wrapped line starts with any
/// word of its paragraph). `command` marks a shell's input line, which always
/// reads left to right.
fn reads_rtl(text: &str, first: usize, command: bool) -> bool {
	let ltr = |c: char| strong(c) == Some(Direction::Ltr);
	let lead = &text[..first];
	if command || lead.contains(COMMAND) {
		return false;
	}
	!lead.contains(ltr)
		|| text.chars().filter(|&c| is_rtl(c)).count() > text.chars().filter(|&c| ltr(c)).count()
}

/// The part of `run` that `cells[range]` hold, at the columns they show at.
/// Right-to-left text cut from the letters it joins (at a change of color, a
/// selection's edge) keeps its joined forms.
fn piece(run: &Run, cells: &[Cell<'_>], range: Range<usize>) -> Run {
	let part = &cells[range.clone()];
	let mut text = String::new();
	let mut clusters = Vec::with_capacity(part.len());
	let joined = |a: usize| {
		let (Some(a), Some(b)) = (cells.get(a), cells.get(a + 1)) else {
			return false;
		};
		a.is_rtl() && a.level == b.level && joins(a.text, b.text)
	};
	for (i, cell) in part.iter().enumerate() {
		clusters.push(u32::try_from(text.len()).unwrap_or(u32::MAX));
		if i == 0 && range.start > 0 && joined(range.start - 1) {
			text.push(ZWJ);
		}
		text.push_str(cell.text);
		// Lam and alef keep a cell each: a joiner between them stops the
		// ligature that would leave one of the two blank.
		let alef = |cell: &Cell<'_>| cell.text.starts_with(['ا', 'آ', 'أ', 'إ']);
		if cell.text.starts_with('ل') && part.get(i + 1).is_some_and(alef) {
			text.push(ZWJ);
		}
	}
	if joined(range.end - 1) {
		text.push(ZWJ);
	}
	let col = part.iter().map(|cell| cell.shown).min().unwrap_or(run.col);
	let cols = part.iter().map(|cell| cell.cols).sum();
	remade(run, text, clusters, col, cols)
}

/// A run of `run`'s pen, link, mark, selection and block, holding `text` in
/// `clusters` at `col` and `cols`.
pub const fn remade(run: &Run, text: String, clusters: Vec<u32>, col: u16, cols: u16) -> Run {
	Run {
		text,
		clusters,
		pen: run.pen,
		link: run.link,
		mark: run.mark,
		selected: run.selected,
		col,
		cols,
		multicell: run.multicell,
	}
}

/// Whether cell `a` joins cell `b` after it in a cursive script (Unicode's
/// `Joining_Type`): `a`'s last letter forward and `b`'s first one back.
pub(crate) fn joins(a: &str, b: &str) -> bool {
	use JoiningType as J;
	let types = CodePointMapData::<J>::new();
	// Marks lie on their letter; ZWNJ is no mark and parts the two.
	let letter = |c: &J| *c != J::Transparent;
	let before = a.chars().rev().map(|c| types.get(c)).find(letter);
	let after = b.chars().map(|c| types.get(c)).find(letter);
	matches!(before, Some(J::DualJoining | J::LeftJoining | J::JoinCausing))
		&& matches!(after, Some(J::DualJoining | J::RightJoining | J::JoinCausing))
}

#[cfg(test)]
mod tests {
	use stencil_term::{Run, Screen};

	use super::*;

	/// A row's content up to its last cell, in the columns it shows at.
	fn drawn_row(screen: &Screen, row: u16) -> String {
		let runs = screen.runs(row);
		let end = runs.iter().map(|run| run.col + run.cols).max().unwrap_or(0);
		let fixed = screen.fixed_columns_at_range(i64::from(row));
		let input = screen
			.input_start()
			.filter(|(r, _)| *r == row)
			.map(|(_, c)| c);
		let (runs, bidi) = reorder_with(runs, &fixed, input);
		let mut cells = vec![String::from(" "); usize::from(end)];
		for (at, run) in runs.iter().enumerate() {
			let rtl = bidi.as_ref().is_some_and(|bidi| bidi.rtl[at]);
			let mut starts = Vec::new();
			cell_starts(run, &mut starts);
			starts.push(run.text.len());
			let count = starts.len().saturating_sub(1);
			// Wide runs hold one character per pair of columns; sized blocks
			// (OSC 66) keep their text as it is, and text that does not fit its
			// cells stays on them one character at a time.
			let step = if block(run) {
				1
			} else {
				usize::from(char_cols(run).unwrap_or(1))
			};
			for (i, span) in starts.windows(2).enumerate() {
				let cell = if rtl { count - 1 - i } else { i };
				let col = usize::from(run.col) + cell * step;
				let Some(slot) = cells.get_mut(col) else {
					continue;
				};
				*slot = run.text[span[0]..span[1]].to_owned();
				if step > 1 {
					for slot in cells.iter_mut().skip(col + 1).take(step - 1) {
						slot.clear();
					}
				}
			}
		}
		cells.concat()
	}

	/// A row printed as `input`, trimmed at the end.
	fn drawn(input: &str) -> String {
		drawn_full(input).trim_end().to_owned()
	}

	/// A row printed as `input`, trailing blanks kept.
	fn drawn_full(input: &str) -> String {
		let mut screen = Screen::new(40, 1);
		screen.feed(input.as_bytes());
		drawn_row(&screen, 0)
	}

	/// Row `row` of `screen`, trimmed at the end.
	fn drawn_of(screen: &Screen, row: u16) -> String {
		drawn_row(screen, row).trim_end().to_owned()
	}

	#[test]
	fn rows_read_by_their_own_direction() {
		for (input, shown) in [
			("plain text", "plain text"),
			// First strong letter right to left: the row runs from its right end.
			("אב x (1.2).", ".x (1.2) בא"),
			// Mostly right-to-left prose starting with a Latin word.
			("API אבגדה", "הדגבא API"),
			// A command line keeps its place; only the argument reorders.
			("~ % ls אבגדה", "~ % ls הדגבא"),
			("git -m \"אבגדהוזחט\"", "git -m \"טחזוהדגבא\""),
			// Borders stay, each cell of a table ordered alone.
			("│ אב │ x │ גד. │", "│ בא │ x │ .דג │"),
			("  אב x", "  x בא"),
			// A block of its own size (three columns) stays; the rest reorders.
			("אב\x1b]66;w=3;ab\x07גד", "באab  דג"),
			// A block wider than its text keeps its text at its own columns,
			// even when its width is twice the text's cell count, and one
			// narrower than its text stays within the row.
			("אב\x1b]66;w=4;ab\x07גד", "באab   דג"),
			("אב\x1b]66;w=2;ab\x07גד", "באab דג"),
			("אב\x1b]66;w=1;ab\x07גד", "באabדג"),
		] {
			assert_eq!(drawn(input), shown, "{input}");
		}
	}

	#[test]
	fn letters_stay_joined_across_colors() {
		// Meem after lam-alef's alef does not join it; seen and lam do join.
		assert_eq!(drawn("س\x1b[31mل"), "\u{200d}لس\u{200d}");
		assert_eq!(drawn("ا\x1b[31mم"), "ما");
		assert_eq!(drawn("ی\u{200c}\x1b[31mم"), "می\u{200c}");
		// Punctuation of the script joins nothing.
		assert_eq!(drawn("ب\x1b[31m؟"), "؟ب");
		assert_eq!(drawn("ب\x1b[31m،"), "،ب");
	}

	#[test]
	fn columns_map_both_ways() {
		let mut screen = Screen::new(20, 1);
		screen.feed("  אב xy".as_bytes());
		let bidi = reorder(screen.runs(0)).1.expect("right to left");
		assert_eq!([2, 3, 4, 5, 6].map(|c| bidi.shown(c)), [6, 5, 4, 2, 3]);
		for col in 0..12 {
			assert_eq!(bidi.logical(bidi.shown(col)), col);
		}
	}

	#[test]
	fn a_match_across_directions_shows_in_pieces() {
		let mut screen = Screen::new(20, 1);
		screen.feed("אבגד xy".as_bytes());
		let bidi = reorder(screen.runs(0)).1.expect("right to left");
		// Drawn `xy דגבא`: `גד x` leaves out the `y` between its parts.
		assert_eq!(bidi.spans(2, 4), [(0, 1), (2, 3)]);
		assert_eq!(bidi.spans(0, 7), [(0, 7)]);
	}

	#[test]
	fn plain_rows_skip_bidi_reordering() {
		for text in ["plain text", "日本語 123 🙂", "١٢٣", "123 — (1.2)"] {
			let mut screen = Screen::new(40, 1);
			screen.feed(text.as_bytes());
			let runs = screen.runs(0);
			let (shown, bidi) = reorder(runs.clone());
			assert!(bidi.is_none(), "{text:?}");
			assert_eq!(shown, runs, "{text:?}");
		}
		let (runs, bidi) = reorder(Vec::new());
		assert!(runs.is_empty());
		assert!(bidi.is_none());
	}

	#[test]
	fn row_policy_reads_command_lines_and_prose() {
		let first_rtl = |text: &str| {
			text
				.char_indices()
				.find(|&(_, c)| is_rtl(c))
				.expect("a right-to-left letter")
				.0
		};
		for (text, rtl) in [
			("אב", true),
			("--- אב", true),
			("123 אב", true),
			("abcd שלום", false),
			("abc שלום", true),
			("API אבגדה", true),
			("ls אבגדה", true),
		] {
			assert_eq!(reads_rtl(text, first_rtl(text), false), rtl, "{text:?}");
		}
		assert!(!reads_rtl("$ אבגדה", 2, false));
		for (input, shown) in [
			("אב", "בא"),
			("שלום src/main.rs", "src/main.rs םולש"),
			("123 אב", "בא 123"),
			("abcd שלום", "abcd םולש"),
			("abc שלום", "םולש abc"),
		] {
			assert_eq!(drawn(input), shown, "{input}");
		}
		for c in ['$', '%', '#', '>', '❯', '➜', '›', 'λ', '"', '\'', '='] {
			let input = format!("{c} ls אבגדה");
			assert!(!reads_rtl(&input, first_rtl(&input), false), "{c:?}");
			assert_eq!(drawn(&input), format!("{c} ls הדגבא"), "{c:?}");
		}
	}

	#[test]
	fn fixed_cells_split_and_stay_in_columns() {
		for (input, shown) in [
			("אב│גד", "בא│דג"),
			("אב│x│גד.", "בא│x│.דג"),
			("אב█גד", "בא█דג"),
			("אב▒גד", "בא▒דג"),
			("אב▚גד", "בא▚דג"),
		] {
			assert_eq!(drawn(input), shown, "{input}");
		}
		// An OSC 66 block at the left edge keeps its columns; the text after
		// it reorders in the columns left.
		let input = "\x1b]66;w=3;ab\x07אב";
		let mut screen = Screen::new(20, 1);
		screen.feed(input.as_bytes());
		let (runs, bidi) = reorder(screen.runs(0));
		let bidi = bidi.expect("right to left");
		let block = runs
			.iter()
			.find(|run| run.multicell.is_some())
			.expect("block");
		assert_eq!((block.col, block.cols), (0, 3));
		let text = runs
			.iter()
			.find(|run| run.multicell.is_none())
			.expect("text");
		assert_eq!(text.col, 3);
		assert!(bidi.reads_rtl(&runs, 3));
		assert!(drawn(input).starts_with("ab") && drawn(input).ends_with("בא"));
		// The same block at the right edge stays past the reordered text.
		let input = "אב\x1b]66;w=3;ab\x07";
		let mut screen = Screen::new(20, 1);
		screen.feed(input.as_bytes());
		let (runs, bidi) = reorder(screen.runs(0));
		let bidi = bidi.expect("right to left");
		let block = runs
			.iter()
			.find(|run| run.multicell.is_some())
			.expect("block");
		assert_eq!((block.col, block.cols), (2, 3));
		let text = runs
			.iter()
			.find(|run| run.multicell.is_none())
			.expect("text");
		assert_eq!(text.col, 0);
		assert!(bidi.reads_rtl(&runs, 0));
		assert_eq!(drawn(input), "באab");
	}

	#[test]
	fn blank_and_gap_cells_keep_their_columns() {
		assert_eq!(drawn_full("  אב x  "), "  x בא  ");
		assert_eq!(drawn("\x1b[31mא\x1b[0m \x1b[32mב\x1b[0m"), "ב א");
		for input in ["   ", ""] {
			let mut screen = Screen::new(10, 1);
			screen.feed(input.as_bytes());
			let runs = screen.runs(0);
			let (shown, bidi) = reorder(runs.clone());
			assert!(bidi.is_none(), "{input:?}");
			assert_eq!(shown, runs, "{input:?}");
		}
		assert_eq!(drawn_full("אב  "), "בא  ");
		assert_eq!(drawn("אב  "), "בא");
	}

	#[test]
	fn wide_and_combining_cells_keep_their_place() {
		assert_eq!(drawn("אב 日本"), "日本 בא");
		let mut screen = Screen::new(20, 1);
		screen.feed("אב 日本".as_bytes());
		let bidi = reorder(screen.runs(0)).1.expect("right to left");
		for col in 0..7 {
			assert_eq!(bidi.logical(bidi.shown(col)), col, "logical {col}");
		}
		assert_eq!(bidi.shown(7), 7);
		assert_eq!(bidi.shown(20), 20);
		assert_eq!(bidi.spans(0, 2), [(5, 2)]);
		assert_eq!(bidi.spans(2, 1), [(4, 1)]);
		assert_eq!(bidi.spans(3, 4), [(0, 4)]);
		assert_eq!(drawn("א\u{05b0}ב"), "בא\u{05b0}");
		assert_eq!(drawn("م\u{064e}ر"), "رم\u{064e}");
	}

	#[test]
	fn joining_rules_and_lam_alef() {
		for (a, b) in [("ب", "ب"), ("ب", "ا"), ("ـ", "ب"), ("ب", "\u{064e}ب")] {
			assert!(joins(a, b), "{a:?} {b:?}");
		}
		for (a, b) in
			[("ا", "ب"), ("ب", "؟"), ("ب", "1"), ("a", "ب"), ("ب", "\u{200c}"), ("ب\u{200c}", "ب")]
		{
			assert!(!joins(a, b), "{a:?} {b:?}");
		}
		for le in ['ا', 'آ', 'أ', 'إ'] {
			for (input, pieces) in [(format!("ل{le}"), 1), (format!("ل\x1b[31m{le}"), 2)] {
				let mut screen = Screen::new(10, 1);
				screen.feed(input.as_bytes());
				let (runs, Some(_)) = reorder(screen.runs(0)) else {
					panic!("{input:?}: right to left");
				};
				assert_eq!(runs.len(), pieces, "{input:?}");
				assert_eq!(runs.iter().map(|run| run.cols).sum::<u16>(), 2, "{input:?}");
				let mut ordered: Vec<&Run> = runs.iter().collect();
				ordered.sort_by_key(|run| run.col);
				// Read from the right edge leftward, as the row reads.
				let reading: String = ordered.iter().rev().map(|run| run.text.as_str()).collect();
				assert_eq!(reading.replace('\u{200d}', ""), format!("ل{le}"), "{input:?}");
				assert!(reading.contains('\u{200d}'), "{input:?}");
			}
		}
		let mut screen = Screen::new(10, 1);
		screen.feed("ب\u{200d}ب".as_bytes());
		let (runs, Some(_)) = reorder(screen.runs(0)) else {
			panic!("right to left");
		};
		assert_eq!(runs.iter().map(|run| run.cols).sum::<u16>(), 2);
		let shown = drawn("ب\u{200d}ب");
		assert!(shown.contains('\u{200d}'), "{shown:?}");
		assert_eq!(shown.matches('ب').count(), 2, "{shown:?}");
	}

	#[test]
	fn spans_cover_drawn_pieces_for_any_range() {
		let mut screen = Screen::new(20, 1);
		screen.feed("  אב 日本 │ x".as_bytes());
		let (drawn, Some(bidi)) = reorder(screen.runs(0)) else {
			panic!("right to left");
		};
		let end = 13;
		assert_eq!(drawn.last().map(|run| run.col + run.cols), Some(end));
		for col in 0..end {
			assert_eq!(bidi.logical(bidi.shown(col)), col, "logical {col}");
			assert!(bidi.shown(col) < end, "shown {col}");
		}
		assert_eq!(bidi.shown(end), end);
		assert_eq!(bidi.shown(20), 20);
		assert!(bidi.spans(0, 0).is_empty());
		assert!(bidi.spans(5, 0).is_empty());
		assert_eq!(bidi.spans(0, end), [(0, end)]);
		assert_eq!(bidi.spans(0, 5), [(0, 2), (6, 3)]);
		assert_eq!(bidi.spans(1, 2), [(1, 1), (8, 1)]);
		assert_eq!(bidi.spans(2, 3), [(6, 3)]);
		assert_eq!(bidi.spans(2, 4), [(2, 1), (6, 3)]);
		assert_eq!(bidi.spans(3, 4), [(2, 2), (6, 2)]);
		assert_eq!(bidi.spans(4, 2), [(2, 1), (6, 1)]);
		assert_eq!(bidi.spans(5, 4), [(2, 4)]);
		assert_eq!(bidi.spans(6, 2), [(3, 2)]);
		assert_eq!(bidi.spans(7, 2), [(4, 2)]);
		assert_eq!(bidi.spans(8, 2), [(5, 1), (9, 1)]);
		assert_eq!(bidi.spans(8, 7), [(5, 1), (9, 6)]);
		assert_eq!(bidi.spans(9, 4), [(9, 4)]);
		assert_eq!(bidi.spans(end, 3), [(13, 3)]);
		assert_eq!(bidi.spans(20, 2), [(20, 2)]);
		for col in 0..end {
			for cols in 0..=end - col {
				let spans = bidi.spans(col, cols);
				let label = format!("spans({col}, {cols})");
				assert!(
					spans
						.iter()
						.all(|&(start, count)| count > 0 && start + count <= end),
					"{label}: within the row: {spans:?}"
				);
				assert!(
					spans
						.windows(2)
						.all(|pair| pair[0].0 + pair[0].1 < pair[1].0),
					"{label}: sorted and disjoint: {spans:?}"
				);
				// Every distinct drawn column of the range is covered once.
				let mut expect: Vec<u16> = (col..col + cols).map(|c| bidi.shown(c)).collect();
				expect.sort_unstable();
				expect.dedup();
				let total: u16 = spans.iter().map(|&(_, count)| count).sum();
				assert_eq!(total, expect.len() as u16, "{label}: {spans:?}");
				let mut covered: Vec<u16> = spans
					.iter()
					.flat_map(|&(start, count)| start..start + count)
					.collect();
				covered.sort_unstable();
				assert_eq!(covered, expect, "{label}: {spans:?}");
			}
		}
		for (col, rtl) in [
			(0, false),
			(2, false),
			(5, false),
			(6, true),
			(7, true),
			(8, true),
			(9, false),
			(10, false),
			(11, false),
			(12, false),
			(13, false),
			(20, false),
		] {
			assert_eq!(bidi.reads_rtl(&drawn, col), rtl, "column {col}");
		}
	}

	#[test]
	fn rtl_text_keeps_out_of_block_continuation_columns() {
		let mut screen = Screen::new(12, 2);
		screen.feed(b"  \x1b]66;s=2;A\x07");
		screen.feed("\x1b[2;1Hאב\x1b[2;5Hגד".as_bytes());
		let fixed = screen.fixed_columns_at_range(1);
		assert!(fixed.get(2).copied().unwrap_or(false), "{fixed:?}");
		assert!(fixed.get(3).copied().unwrap_or(false), "{fixed:?}");
		assert_eq!(drawn_of(&screen, 1), "בא  דג");
	}

	#[test]
	fn shell_command_prefix_does_not_flip_while_typing() {
		let mut screen = Screen::new(20, 3);
		screen.feed("out\r\n\x1b]133;A\x07$ \x1b]133;B\x07ls אב".as_bytes());
		assert_eq!(screen.input_start(), Some((1, 2)));
		assert_eq!(drawn_of(&screen, 1), "$ ls בא");
		screen.feed("גדה".as_bytes());
		assert_eq!(drawn_of(&screen, 1), "$ ls הדגבא");
		// Nor does one that starts right to left.
		screen.feed("\r\n\x1b]133;A\x07$ \x1b]133;B\x07אב x".as_bytes());
		assert_eq!(drawn_of(&screen, 2), "$ בא x");
		// Without a shell input boundary the prose policy still reads a
		// right-to-left-only line right to left.
		assert_eq!(drawn("ls אבגדה"), "הדגבא ls");
	}

	#[test]
	fn rows_order_independently_and_wrapped_rows_per_row() {
		let mut screen = Screen::new(8, 3);
		screen.feed("אב\r\nגד\r\n".as_bytes());
		assert_eq!(drawn_of(&screen, 0), "בא");
		assert_eq!(drawn_of(&screen, 1), "דג");
		assert_eq!(drawn_of(&screen, 2), "");

		let mut screen = Screen::new(5, 3);
		screen.feed("אבגדהוז".as_bytes());
		assert_eq!(drawn_of(&screen, 0), "הדגבא");
		assert_eq!(drawn_of(&screen, 1), "זו");

		let mut screen = Screen::new(20, 3);
		screen.feed("$ ls אבגדה\r\nשלום\r\n".as_bytes());
		assert_eq!(drawn_of(&screen, 0), "$ ls הדגבא");
		assert_eq!(drawn_of(&screen, 1), "םולש");
		assert_eq!(drawn_of(&screen, 2), "");
	}

	#[test]
	fn long_and_empty_rows() {
		let mut screen = Screen::new(1200, 1);
		screen.feed("אב".repeat(200).as_bytes());
		assert_eq!(drawn_of(&screen, 0), "בא".repeat(200));
		let (_, Some(bidi)) = reorder(screen.runs(0)) else {
			panic!("right to left");
		};
		assert_eq!(bidi.spans(0, 400), [(0, 400)]);
		for col in [0, 1, 399, 400] {
			assert_eq!(bidi.logical(bidi.shown(col)), col, "logical {col}");
		}
		assert_eq!(bidi.shown(0), 399);
		assert_eq!(bidi.shown(399), 0);
		assert_eq!(bidi.logical(0), 399);
		assert_eq!(bidi.logical(399), 0);

		for input in ["", "   ", "\r\n\r\n"] {
			let mut screen = Screen::new(10, 2);
			screen.feed(input.as_bytes());
			let runs = screen.runs(0);
			let (shown, bidi) = reorder(runs.clone());
			assert!(bidi.is_none(), "{input:?}");
			assert_eq!(shown, runs, "{input:?}");
			let _ = drawn_of(&screen, 0);
		}
	}
}
