//! Caret motion and multi-cursor operations on selections, as pure functions.
//!
//! They work over the text and the display map (visual rows: wrapped
//! lines move by row, and vertical motion keeps each caret's goal display
//! column).
//!
//! Motions follow the macOS text system: ←/→ collapse a selection to its
//! side before moving, ⌥ moves by words (the word semantics shared with
//! every text field, `stencil_textbuf::segment`), ⌃⌥ by subwords (camelCase
//! humps, `snake_case` parts), ⌘←/→ go to the visual
//! row's start (first non-blank first, then column 0) and end, ⌘↑/↓ to the
//! document's ends, ⇧ extends every motion.
//!
//! Multi-cursor: ⌘D adds the next occurrence of the primary selection (or
//! selects the word under the caret, then matches whole words
//! case-sensitively), ⌥⌘D moves the primary to the next occurrence, ⇧⌘L
//! selects every occurrence, ⌃⇧↑/↓ add a caret on the row above the
//! topmost / below the bottommost caret, ⌥⇧I puts a caret at each line end
//! of the selections, Esc collapses to the primary.
//!
//! Pointer picks: one to four clicks pick a caret, a word, a line or the
//! text ([`Unit`]); a drag or a ⇧-click grows the picked span by whole
//! units ([`pick`]); ⌥ drags pick a column box ([`column`]).

use std::ops::Range;

use smallvec::SmallVec;
use stencil_textbuf::{
	Rope, Selection, Selections,
	search::{Matcher, Query},
	segment,
};

use super::display::DisplayMap;
use crate::limits;

/// A caret motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
	/// ← one grapheme.
	Left,
	/// → one grapheme.
	Right,
	/// ⌥← to a word start.
	WordLeft,
	/// ⌥→ to a word end.
	WordRight,
	/// ⌃⌥← to a subword start (camelCase humps, `snake_case` parts).
	SubwordLeft,
	/// ⌃⌥→ to a subword end.
	SubwordRight,
	/// ⌘← the visual row's start (smart: first non-blank, then column 0).
	RowStart,
	/// ⌘→ the visual row's end.
	RowEnd,
	/// ↑ one visual row.
	Up,
	/// ↓ one visual row.
	Down,
	/// ⇞/⇟ by this many rows (negative: up), stopping on the first / last
	/// row before going on to the document's start / end.
	Page(i64),
	/// ⌘↑ the document's start.
	DocStart,
	/// ⌘↓ the document's end.
	DocEnd,
}

/// Moves every selection by `motion`; `extend` keeps the anchors.
pub fn motion(
	text: &Rope,
	map: &mut DisplayMap,
	sels: &Selections,
	motion: Motion,
	extend: bool,
) -> Selections {
	let mut out = sels.clone();
	out.transform(|sel| move_one(text, map, sel, motion, extend));
	out
}

/// One selection moved by `motion`.
fn move_one(
	text: &Rope,
	map: &mut DisplayMap,
	sel: Selection,
	motion: Motion,
	extend: bool,
) -> Selection {
	let head = sel.head;
	let collapse = !extend && !sel.is_empty();
	let (to, goal) = match motion {
		Motion::Left if collapse => (sel.start(), None),
		Motion::Right if collapse => (sel.end(), None),
		Motion::Left => (segment::prev_grapheme(text, head), None),
		Motion::Right => (segment::next_grapheme(text, head), None),
		Motion::WordLeft => (segment::word_left(text, head), None),
		Motion::WordRight => (segment::word_right(text, head), None),
		Motion::SubwordLeft => (segment::subword_left(text, head), None),
		Motion::SubwordRight => (segment::subword_right(text, head), None),
		Motion::RowStart => (row_start(text, map, head), None),
		Motion::RowEnd => (row_end(text, map, head), None),
		Motion::Up | Motion::Down | Motion::Page(_) => {
			let rows = match motion {
				Motion::Up => -1,
				Motion::Down => 1,
				Motion::Page(n) => n,
				_ => 0,
			};
			let from = if collapse {
				if rows < 0 { sel.start() } else { sel.end() }
			} else {
				head
			};
			let rows = if matches!(motion, Motion::Page(_)) {
				page_rows(text, map, from, rows)
			} else {
				rows
			};
			vertical(text, map, from, sel.goal, rows)
		},
		Motion::DocStart => (0, None),
		Motion::DocEnd => (text.len(), None),
	};
	// A motion never rests in a fold: it steps over it the way it went.
	let to = map.skip_folds(text, to, to > head);
	if extend {
		Selection { anchor: sel.anchor, head: to, goal }
	} else {
		Selection { anchor: to, head: to, goal }
	}
}

/// A page of `rows` from `from`, stopping on the first or last row at the
/// goal column; from that row it goes on to the document's start or end.
fn page_rows(text: &Rope, map: &mut DisplayMap, from: usize, rows: i64) -> i64 {
	let (_, row, _) = map.point(text, from);
	let last = map.rows().saturating_sub(1) as i64;
	let to = (row as i64 + rows).clamp(0, last);
	if to == row as i64 {
		rows
	} else {
		to - row as i64
	}
}

/// The position `rows` visual rows from `from` at the goal column (the
/// column of `from` when there is none yet); past either end: the
/// document's start or end.
pub fn vertical(
	text: &Rope,
	map: &mut DisplayMap,
	from: usize,
	goal: Option<u32>,
	rows: i64,
) -> (usize, Option<u32>) {
	let (_, row, col) = map.point(text, from);
	let goal = goal.unwrap_or(col);
	let mut target = row as i64 + rows;
	// Phantom rows (an inline diff's deleted lines) hold no text: going up
	// lands above them, going down on the line below them.
	if rows < 0 && target >= 0 && map.is_phantom(target as u64) {
		let (line, _) = map.line_of(target as u64);
		target = map.top_of(line) as i64 - 1;
	}
	if target < 0 {
		return (0, Some(goal));
	}
	if target as u64 >= map.rows() {
		return (text.len(), Some(goal));
	}
	(map.hit(text, target as u64, f64::from(goal)), Some(goal))
}

/// ⌘←: the first non-blank of the row (on a line's first row), then its
/// start.
fn row_start(text: &Rope, map: &mut DisplayMap, at: usize) -> usize {
	let (line, row, _) = map.point(text, at);
	let (_, sub) = map.line_of(row);
	let line_start = text.line_to_byte(line);
	let (start, _) = map.row(text, line, sub);
	let begin = line_start + start.byte as usize;
	if sub > 0 {
		return begin;
	}
	let range = text.line_range(line);
	let mut first = range.start;
	for c in text.chars_at(range.start) {
		if first >= range.end || !(c == ' ' || c == '\t') {
			break;
		}
		first += 1;
	}
	if at == first { begin } else { first }
}

/// ⌘→: the row's end (before a wrapped row's break).
pub(super) fn row_end(text: &Rope, map: &mut DisplayMap, at: usize) -> usize {
	let (line, row, _) = map.point(text, at);
	let (_, sub) = map.line_of(row);
	let line_start = text.line_to_byte(line);
	let (_, next) = map.row(text, line, sub);
	let last = sub + 1 >= map.line_rows(line);
	if last {
		text.line_range(line).end
	} else {
		segment::prev_grapheme(text, line_start + next)
	}
}

/// The word around the caret of `sel`, or `sel` when it selects text.
pub fn word_of(text: &Rope, sel: Selection) -> Selection {
	if !sel.is_empty() {
		return sel;
	}
	let (a, b) = segment::word_at(text, sel.head);
	Selection::new(a, b)
}

/// A literal query for `needle` (whole word, case-sensitive when the
/// needle came from expanding a caret to a word).
fn query(needle: &str, word: bool) -> Option<Matcher> {
	Matcher::new(&Query { pattern: needle.to_owned(), case: word, word, regex: false, within: None })
		.ok()
}

/// ⌘D: selects the word under the primary caret, or adds the next occurrence.
///
/// The occurrence of the primary selection after the last one (wrapping)
/// becomes primary. `word`: the first ⌘D expanded a caret to a word with no
/// word character beside it (matches whole words, case-sensitively; a word
/// inside a longer Chinese or Japanese run matches as plain text); returns it
/// for the next press.
pub fn add_next(text: &Rope, sels: &Selections, word: bool) -> (Selections, bool) {
	let primary = sels.primary();
	if primary.is_empty() {
		let w = word_of(text, primary);
		if w.is_empty() {
			return (sels.clone(), word);
		}
		let whole = crate::occur::whole_word(text, &w.range());
		let mut out: SmallVec<[Selection; 1]> = sels.iter().copied().collect();
		out[sels.primary_index()] = w;
		return (Selections::new(out, sels.primary_index()), whole);
	}
	let needle = text.text(primary.range());
	let Some(matcher) = query(&needle, word) else {
		return (sels.clone(), word);
	};
	let last = sels.iter().map(Selection::end).max().unwrap_or(0);
	let found = next_free(text, &matcher, sels, last);
	let mut out = sels.clone();
	if let Some(r) = found {
		out.push(Selection::new(r.start, r.end));
	}
	(out, word)
}

/// ⌥⌘D: replaces the primary with the next occurrence after it.
pub fn skip_next(text: &Rope, sels: &Selections, word: bool) -> (Selections, bool) {
	let primary = sels.primary();
	if primary.is_empty() {
		return add_next(text, sels, word);
	}
	let needle = text.text(primary.range());
	let Some(matcher) = query(&needle, word) else {
		return (sels.clone(), word);
	};
	let Some(r) = next_free(text, &matcher, sels, primary.end()) else {
		return (sels.clone(), word);
	};
	let mut out: SmallVec<[Selection; 1]> = sels
		.iter()
		.enumerate()
		.filter(|&(i, _)| i != sels.primary_index())
		.map(|(_, s)| *s)
		.collect();
	out.push(Selection::new(r.start, r.end));
	let last = out.len() - 1;
	(Selections::new(out, last), word)
}

/// The next match at or after `from` (wrapping past the end, as
/// `find_next` does) that no selection holds yet.
fn next_free(
	text: &Rope,
	matcher: &Matcher,
	sels: &Selections,
	from: usize,
) -> Option<Range<usize>> {
	let taken = |r: &Range<usize>| {
		sels
			.iter()
			.any(|s| s.start() == r.start && s.end() == r.end)
	};
	let mut at = from;
	let mut wrapped = false;
	// Each taken match is passed once: at most one step per selection.
	for _ in 0..=sels.len() {
		let r = matcher.find_next(text, at, false)?;
		if r.start < at {
			if wrapped {
				return None;
			}
			wrapped = true;
		}
		if wrapped && r.start >= from {
			return None;
		}
		if !taken(&r) {
			return Some(r);
		}
		at = r.end.max(r.start + 1);
	}
	None
}

/// ⇧⌘L: every occurrence of the primary selection (or the word under the
/// caret), the primary's own occurrence staying primary; at most
/// [`limits::FIND_CAP`].
pub fn select_all(text: &Rope, sels: &Selections) -> Selections {
	let primary = sels.primary();
	let target = word_of(text, primary);
	if target.is_empty() {
		return sels.clone();
	}
	let word = primary.is_empty() && crate::occur::whole_word(text, &target.range());
	let needle = text.text(target.range());
	let Some(matcher) = query(&needle, word) else {
		return sels.clone();
	};
	let out: Vec<Selection> = matcher
		.matches(text, 0..text.len())
		.take(limits::FIND_CAP)
		.map(|r| Selection::new(r.start, r.end))
		.collect();
	if out.is_empty() {
		return sels.clone();
	}
	let primary = out
		.iter()
		.position(|s| s.start() == target.start())
		.unwrap_or(0);
	Selections::new(out, primary)
}

/// ⌃⇧↑ (`down` false) / ⌃⇧↓: a caret on the row above the topmost caret
/// (below the bottommost), at its goal column.
pub fn add_caret(text: &Rope, map: &mut DisplayMap, sels: &Selections, down: bool) -> Selections {
	let edge = if down {
		sels.iter().max_by_key(|s| s.head)
	} else {
		sels.iter().min_by_key(|s| s.head)
	};
	let Some(edge) = edge.copied() else {
		return sels.clone();
	};
	let (_, row, _) = map.point(text, edge.head);
	if (!down && row == 0) || (down && row + 1 >= map.rows()) {
		return sels.clone();
	}
	let (to, goal) = vertical(text, map, edge.head, edge.goal, if down { 1 } else { -1 });
	let mut out = sels.clone();
	out.push(Selection { anchor: to, head: to, goal });
	out
}

/// ⌥⇧I: a caret at the end of every line each selection spans (the last
/// line's at the selection's end); carets stay.
pub fn line_ends(text: &Rope, sels: &Selections) -> Selections {
	let mut out: Vec<Selection> = Vec::new();
	for sel in sels {
		if sel.is_empty() {
			out.push(*sel);
			continue;
		}
		let (first, last) = (text.byte_to_line(sel.start()), text.byte_to_line(sel.end()));
		for line in first..last {
			out.push(Selection::caret(text.line_range(line).end));
		}
		out.push(Selection::caret(sel.end()));
	}
	let n = out.len().saturating_sub(1);
	Selections::new(out, n)
}

/// ⌘L: each selection becomes the whole lines it touches, line breaks
/// included (a selection ending at a line's start leaves that line out);
/// one that is whole lines already takes the next line too.
pub fn select_lines(text: &Rope, sels: &Selections) -> Selections {
	let start_of = |line: usize| {
		if line < text.len_lines() {
			text.line_to_byte(line)
		} else {
			text.len()
		}
	};
	let mut out = sels.clone();
	out.transform(|sel| {
		let first = text.byte_to_line(sel.start());
		let mut last = text.byte_to_line(sel.end());
		if last > first && text.line_to_byte(last) == sel.end() {
			last -= 1;
		}
		let start = text.line_to_byte(first);
		let mut end = start_of(last + 1);
		if !sel.is_empty() && sel.range() == (start..end) {
			end = start_of(last + 2);
		}
		Selection::new(start, end)
	});
	out
}

/// Esc: several carets collapse to the primary, a selection to its caret;
/// `None` when there was nothing to collapse (Esc goes on to the next
/// layer).
pub fn collapse(sels: &Selections) -> Option<Selections> {
	if sels.len() > 1 {
		let mut out = sels.clone();
		out.collapse_to_primary();
		return Some(out);
	}
	let p = sels.primary();
	(!p.is_empty()).then(|| Selections::single(Selection::caret(p.head)))
}

/// What a pointer selection selects by: its click count's unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
	/// Characters (a click).
	Char,
	/// Words (a double click).
	Word,
	/// Lines with their terminators (a triple click, the gutter).
	Line,
	/// The whole text (four clicks).
	All,
}

impl Unit {
	/// The unit of a press's `clicks`.
	pub const fn of_clicks(clicks: u32) -> Self {
		match clicks {
			0 | 1 => Self::Char,
			2 => Self::Word,
			3 => Self::Line,
			_ => Self::All,
		}
	}

	/// How many clicks pick by it (a ⇧-click picks by the larger of its own
	/// count and the last pick's unit).
	pub const fn clicks(self) -> u32 {
		match self {
			Self::Char => 1,
			Self::Word => 2,
			Self::Line => 3,
			Self::All => 4,
		}
	}
}

/// The span `unit` picks at byte `at`: a caret, the word, the line with its
/// terminator, the text.
pub fn unit_at(text: &Rope, unit: Unit, at: usize) -> Range<usize> {
	match unit {
		Unit::Char => at..at,
		Unit::Word => {
			let (a, b) = segment::word_at(text, at);
			a..b
		},
		Unit::Line => {
			let line = text.byte_to_line(at);
			let r = text.line_range(line);
			r.start..r.end + text.line_end_len(line)
		},
		Unit::All => 0..text.len(),
	}
}

/// A pointer selection by `unit` from span `origin` to byte `at`.
///
/// For a drag, or a ⇧-click extending one: `origin` stays selected and
/// grows by whole units toward `at`, anchored at its far side.
pub fn pick(text: &Rope, unit: Unit, origin: Selection, at: usize) -> Selection {
	let r = unit_at(text, unit, at);
	if at < origin.start() {
		Selection::new(origin.end(), r.start)
	} else {
		Selection::new(origin.start(), r.end.max(origin.end()))
	}
}

/// A column box between the (visual row, display column) corners `from`
/// and `to`: one selection per row from `from`'s column toward `to`'s, the
/// primary on `to`'s row.
pub fn column(text: &Rope, map: &mut DisplayMap, from: (u64, f64), to: (u64, f64)) -> Selections {
	let ((row0, col0), (row, col)) = (from, to);
	let last = map.rows().saturating_sub(1);
	let (lo, hi) = (row0.min(row).min(last), row0.max(row).min(last));
	let (c0, c1) = (col0.min(col), col0.max(col));
	let mut sels: Vec<Selection> = Vec::with_capacity((hi - lo + 1) as usize);
	for r in lo..=hi {
		let a = map.hit(text, r, c0);
		let b = map.hit(text, r, c1);
		let (anchor, head) = if col >= col0 { (a, b) } else { (b, a) };
		sels.push(Selection::new(anchor, head));
	}
	let primary = if row >= row0 { sels.len() - 1 } else { 0 };
	Selections::new(sels, primary)
}

/// The byte range of the bracket pair around `at` (the bracket before or
/// after the caret and its match), skipping brackets in strings and
/// comments (`quoted`) and scanning at most `limit` bytes.
pub fn bracket_pair(
	text: &Rope,
	at: usize,
	quoted: &dyn Fn(usize) -> bool,
	limit: usize,
) -> Option<(usize, usize)> {
	// Prefer the bracket after the caret, then the one before.
	let candidates = [
		text.chars_at(at).next().map(|c| (at, c)),
		text.chars_before(at).next().map(|c| (at - c.len_utf8(), c)),
	];
	for (pos, c) in candidates.into_iter().flatten() {
		let Some(other) = partner(c).filter(|_| !quoted(pos)) else {
			continue;
		};
		let found = if matches!(c, '(' | '[' | '{') {
			close_after(text, pos + 1, c, other, quoted, limit).map(|p| (pos, p))
		} else {
			open_before(text, pos, other, c, quoted, limit).map(|p| (p, pos))
		};
		if found.is_some() {
			return found;
		}
	}
	None
}

/// The bracket pair a lone caret at `at` shows: the adjacent bracket's
/// ([`bracket_pair`]), else the innermost one around it
/// ([`enclosing_pair`]).
pub fn caret_pair(
	text: &Rope,
	at: usize,
	quoted: &dyn Fn(usize) -> bool,
	limit: usize,
) -> Option<(usize, usize)> {
	bracket_pair(text, at, quoted, limit).or_else(|| enclosing_pair(text, at..at, quoted, limit))
}

/// The innermost bracket pair (opener and closer bytes) around `r`.
///
/// The opener is before `r` and the closer at or after its last byte;
/// brackets in strings and comments (`quoted`) are skipped and at most
/// `limit` bytes are scanned each way from `r.start`.
///
/// One pass each way: walking back, an opener no closer before `r.start`
/// matched is the `n`th unmatched one of its kind, and pairs with the
/// `n`th closer of its kind from `r.start` on that no opener there
/// matched; the forward walk goes only as far as the openers found ask.
pub fn enclosing_pair(
	text: &Rope,
	r: Range<usize>,
	quoted: &dyn Fn(usize) -> bool,
	limit: usize,
) -> Option<(usize, usize)> {
	const OPENERS: [char; 3] = ['(', '[', '{'];
	let kind = |c: char| OPENERS.iter().position(|&o| o == c);
	// Walking back: closers awaiting their opener, and unmatched openers
	// found, by kind.
	let mut depth = [0usize; 3];
	let mut opened = [0usize; 3];
	// Walking forward: openers awaiting their closer, and the unmatched
	// closers found, by kind.
	let mut ahead = [0usize; 3];
	let mut closers: [Vec<usize>; 3] = Default::default();
	let mut forward = text.chars_at(r.start);
	let (mut q, mut ended) = (r.start, false);
	let mut p = r.start;
	for ch in text.chars_before(r.start) {
		p -= ch.len_utf8();
		if r.start - p > limit {
			break;
		}
		let Some(other) = partner(ch).filter(|_| !quoted(p)) else {
			continue;
		};
		if let Some(k) = kind(other) {
			depth[k] += 1;
			continue;
		}
		let Some(k) = kind(ch) else {
			continue;
		};
		if depth[k] > 0 {
			depth[k] -= 1;
			continue;
		}
		let n = opened[k];
		opened[k] += 1;
		while closers[k].len() <= n && !ended {
			let Some(c) = forward.next().filter(|_| q - r.start <= limit) else {
				ended = true;
				break;
			};
			if let Some(o) = partner(c).filter(|_| !quoted(q)) {
				if let Some(j) = kind(c) {
					ahead[j] += 1;
				} else if let Some(j) = kind(o) {
					if ahead[j] > 0 {
						ahead[j] -= 1;
					} else {
						closers[j].push(q);
					}
				}
			}
			q += c.len_utf8();
		}
		if let Some(&close) = closers[k].get(n)
			&& close + 1 >= r.end
		{
			return Some((p, close));
		}
		// No closer left for any opener further out.
		if ended && closers.iter().zip(opened).all(|(c, n)| c.len() <= n) {
			return None;
		}
	}
	None
}

/// The other bracket of `( [ { ) ] }`.
pub const fn partner(c: char) -> Option<char> {
	match c {
		'(' => Some(')'),
		'[' => Some(']'),
		'{' => Some('}'),
		')' => Some('('),
		']' => Some('['),
		'}' => Some('{'),
		_ => None,
	}
}

/// The unmatched `open` before byte `end`: nested `open`/`close` pairs
/// are walked over, brackets in strings and comments (`quoted`) skipped,
/// at most `limit` bytes scanned.
pub fn open_before(
	text: &Rope,
	end: usize,
	open: char,
	close: char,
	quoted: &dyn Fn(usize) -> bool,
	limit: usize,
) -> Option<usize> {
	let mut depth = 0usize;
	let mut p = end;
	for ch in text.chars_before(end) {
		p -= ch.len_utf8();
		if end - p > limit {
			break;
		}
		if (ch != close && ch != open) || quoted(p) {
			continue;
		}
		if ch == close {
			depth += 1;
		} else {
			if depth == 0 {
				return Some(p);
			}
			depth -= 1;
		}
	}
	None
}

/// The unmatched `close` from byte `start` on (see [`open_before`]).
pub fn close_after(
	text: &Rope,
	start: usize,
	open: char,
	close: char,
	quoted: &dyn Fn(usize) -> bool,
	limit: usize,
) -> Option<usize> {
	let mut depth = 0usize;
	let mut p = start;
	for ch in text.chars_at(start) {
		if p - start > limit {
			break;
		}
		if (ch == open || ch == close) && !quoted(p) {
			if ch == open {
				depth += 1;
			} else if depth == 0 {
				return Some(p);
			} else {
				depth -= 1;
			}
		}
		p += ch.len_utf8();
	}
	None
}

#[cfg(test)]
#[expect(clippy::single_range_in_vec_init, reason = "lists of one range are the expected values")]
mod tests {
	use stencil_textbuf::Builder;

	use super::*;

	fn rope(s: &str) -> Rope {
		let mut b = Builder::new();
		b.push(s);
		b.finish()
	}

	fn map(text: &Rope) -> DisplayMap {
		DisplayMap::new(0..text.len_lines(), 4)
	}

	#[test]
	fn vertical_motion_keeps_the_goal_column_across_short_lines() {
		let text = rope("abcdef\nab\nabcdef\n");
		let mut m = map(&text);
		let sels = Selections::single(Selection::caret(5));
		let down = motion(&text, &mut m, &sels, Motion::Down, false);
		assert_eq!(down.primary().head, 9, "clamped to the short line's end");
		let down = motion(&text, &mut m, &down, Motion::Down, false);
		assert_eq!(down.primary().head, 15, "back at column 5");
		let up = motion(&text, &mut m, &Selections::single(Selection::caret(2)), Motion::Up, false);
		assert_eq!(up.primary().head, 0, "first row goes to the start");
	}

	#[test]
	fn arrows_collapse_selections_and_home_is_smart() {
		let text = rope("    let x\n");
		let mut m = map(&text);
		let sel = Selections::single(Selection::new(5, 8));
		assert_eq!(
			motion(&text, &mut m, &sel, Motion::Left, false)
				.primary()
				.head,
			5
		);
		assert_eq!(
			motion(&text, &mut m, &sel, Motion::Right, false)
				.primary()
				.head,
			8
		);
		let home =
			motion(&text, &mut m, &Selections::single(Selection::caret(8)), Motion::RowStart, false);
		assert_eq!(home.primary().head, 4);
		let home = motion(&text, &mut m, &home, Motion::RowStart, false);
		assert_eq!(home.primary().head, 0);
		let ext =
			motion(&text, &mut m, &Selections::single(Selection::caret(4)), Motion::RowEnd, true);
		assert_eq!((ext.primary().anchor, ext.primary().head), (4, 9));
	}

	#[test]
	fn add_next_occurrence_expands_then_adds_and_wraps() {
		let text = rope("foo bar foo foobar foo");
		let sels = Selections::single(Selection::caret(1));
		let (s, word) = add_next(&text, &sels, false);
		assert!(word);
		assert_eq!(s.primary().range(), 0..3);
		let (s, word) = add_next(&text, &s, word);
		assert_eq!(s.len(), 2);
		assert_eq!(s.primary().range(), 8..11, "whole words: `foobar` skipped");
		let (s, word) = add_next(&text, &s, word);
		assert_eq!(s.primary().range(), 19..22);
		// Every occurrence taken: wrapping finds nothing new.
		let (s, _) = add_next(&text, &s, word);
		assert_eq!(s.len(), 3);
		let (s, _) = skip_next(&text, &Selections::single(Selection::new(0, 3)), true);
		assert_eq!((s.len(), s.primary().range()), (1, 8..11));
	}

	#[test]
	fn select_all_occurrences_and_line_ends() {
		let text = rope("a x a\na");
		let s = select_all(&text, &Selections::single(Selection::caret(0)));
		assert_eq!(s.iter().map(|s| s.start()).collect::<Vec<_>>(), [0, 4, 6]);
		let ends = line_ends(&text, &Selections::single(Selection::new(2, 7)));
		assert_eq!(ends.iter().map(|s| s.head).collect::<Vec<_>>(), [5, 7]);
	}

	#[test]
	fn select_lines_takes_whole_lines_then_one_more() {
		let text = rope("ab\ncd\nef");
		let ranges = |s: &Selections| s.iter().map(Selection::range).collect::<Vec<_>>();
		let s = select_lines(&text, &Selections::single(Selection::caret(1)));
		assert_eq!(ranges(&s), [0..3]);
		let s = select_lines(&text, &s);
		assert_eq!(ranges(&s), [0..6], "again: one more line");
		let s = select_lines(&text, &s);
		assert_eq!(ranges(&s), [0..8], "the last line has no break");
		assert_eq!(ranges(&select_lines(&text, &s)), [0..8], "nothing past the end");
		// A selection ending at a line's start leaves that line out.
		let s = select_lines(&text, &Selections::single(Selection::new(1, 3)));
		assert_eq!(ranges(&s), [0..3]);
		// Every caret; lines that meet stay separate selections.
		let two = Selections::new([Selection::caret(0), Selection::caret(4)], 1);
		let s = select_lines(&text, &two);
		assert_eq!(ranges(&s), [0..3, 3..6]);
		assert_eq!(s.primary_index(), 1);
	}

	#[test]
	fn carets_above_and_below_and_escape() {
		let text = rope("abc\nabc\nabc\n");
		let mut m = map(&text);
		let s = add_caret(&text, &mut m, &Selections::single(Selection::caret(6)), true);
		assert_eq!(s.iter().map(|s| s.head).collect::<Vec<_>>(), [6, 10]);
		let s = add_caret(&text, &mut m, &s, false);
		assert_eq!(s.iter().map(|s| s.head).collect::<Vec<_>>(), [2, 6, 10]);
		let one = collapse(&s).expect("collapses");
		assert_eq!((one.len(), one.primary().head), (1, 2));
		assert!(collapse(&one).is_none());
	}

	#[test]
	fn brackets_match_across_nesting_and_skip_strings() {
		let text = rope("f(a[1], \")\", (b))");
		let quoted = |at: usize| (8..11).contains(&at);
		assert_eq!(bracket_pair(&text, 1, &quoted, 10_000), Some((1, 16)));
		assert_eq!(bracket_pair(&text, 17, &quoted, 10_000), Some((1, 16)));
		assert_eq!(bracket_pair(&text, 3, &quoted, 10_000), Some((3, 5)));
		assert_eq!(bracket_pair(&text, 0, &quoted, 10_000), None);
	}

	#[test]
	fn a_lone_caret_shows_the_adjacent_pair_else_the_innermost_around_it() {
		let none = |_: usize| false;
		//                0123456789012345678901
		let text = rope("f { a(b, [c]) d } (e");
		// Adjacent wins: after `(`, before `[`, after `}`.
		assert_eq!(caret_pair(&text, 6, &none, 10_000), Some((5, 12)));
		assert_eq!(caret_pair(&text, 9, &none, 10_000), Some((9, 11)));
		assert_eq!(caret_pair(&text, 17, &none, 10_000), Some((2, 16)));
		// Enclosing: the innermost pair, nested or not.
		assert_eq!(caret_pair(&text, 7, &none, 10_000), Some((5, 12)));
		assert_eq!(caret_pair(&text, 4, &none, 10_000), Some((2, 16)));
		assert_eq!(caret_pair(&text, 14, &none, 10_000), Some((2, 16)));
		// Outside every pair; after an opener that never closes.
		assert_eq!(caret_pair(&text, 1, &none, 10_000), None);
		assert_eq!(caret_pair(&text, 20, &none, 10_000), None);
	}

	#[test]
	fn the_enclosing_pair_skips_quoted_and_unbalanced_brackets() {
		// Brackets inside a string (bytes 4..9) don't pair.
		let text = rope("f(a \"(}]\" b)");
		let quoted = |at: usize| (4..9).contains(&at);
		assert_eq!(enclosing_pair(&text, 10..10, &quoted, 10_000), Some((1, 11)));
		assert_eq!(enclosing_pair(&text, 6..6, &quoted, 10_000), Some((1, 11)));
		// An opener that never closes is passed over for the pair around it.
		let text = rope("{ g( x }");
		let none = |_: usize| false;
		assert_eq!(enclosing_pair(&text, 5..5, &none, 10_000), Some((0, 7)));
		// A stray closer of another kind doesn't end the pair.
		let text = rope("[ ) x ]");
		assert_eq!(enclosing_pair(&text, 4..4, &none, 10_000), Some((0, 6)));
		// Pairs match per kind, as the adjacent bracket's do: brackets of
		// another kind between don't count.
		let text = rope("(x [ y ) z ]");
		assert_eq!(enclosing_pair(&text, 5..5, &none, 10_000), Some((3, 11)));
	}

	#[test]
	fn the_enclosing_pair_is_found_within_the_scan_bound_only() {
		let none = |_: usize| false;
		let text = rope(&format!("({})", "a".repeat(200)));
		assert_eq!(enclosing_pair(&text, 101..101, &none, 200), Some((0, 201)));
		// The opener is out of reach behind, or the closer ahead.
		assert_eq!(enclosing_pair(&text, 101..101, &none, 99), None);
		assert_eq!(enclosing_pair(&text, 50..50, &none, 120), None);
		assert_eq!(enclosing_pair(&text, 150..150, &none, 120), None);
		// A range: the closer may be its last byte, never before it.
		let text = rope("(ab)c");
		assert_eq!(enclosing_pair(&text, 1..4, &none, 10_000), Some((0, 3)));
		assert_eq!(enclosing_pair(&text, 1..5, &none, 10_000), None);
	}

	#[test]
	fn picks_grow_from_their_span_by_whole_units() {
		let text = rope("one two three\nfour five\nsix\n");
		let span = |u, at| {
			let r = unit_at(&text, u, at);
			Selection::new(r.start, r.end)
		};
		let range = |s: Selection| (s.anchor, s.head);
		// A word pick from `two`: forward to the end of `five`, back to the
		// start of `one` anchored at `two`'s end.
		let two = span(Unit::Word, 5);
		assert_eq!(range(pick(&text, Unit::Word, two, 20)), (4, 23));
		assert_eq!(range(pick(&text, Unit::Word, two, 1)), (7, 0));
		assert_eq!(range(pick(&text, Unit::Word, two, 5)), (4, 7), "inside: the span");
		// A line pick keeps whole lines, terminators included.
		let first = span(Unit::Line, 2);
		assert_eq!(range(pick(&text, Unit::Line, first, 16)), (0, 24));
		let last = span(Unit::Line, 25);
		assert_eq!(range(pick(&text, Unit::Line, last, 16)), (28, 14));
		// From a caret (⇧-double-click after a click): the caret plus the
		// clicked word.
		assert_eq!(range(pick(&text, Unit::Word, Selection::caret(9), 16)), (9, 18));
		assert_eq!(range(pick(&text, Unit::Word, Selection::caret(9), 5)), (9, 4));
		// Characters run from the anchor; everything is everything.
		assert_eq!(range(pick(&text, Unit::Char, Selection::caret(3), 0)), (3, 0));
		let all = span(Unit::All, 0);
		assert_eq!(range(pick(&text, Unit::All, all, 6)), (0, 28));
		assert_eq!(Unit::of_clicks(0), Unit::Char);
		assert_eq!(Unit::of_clicks(7), Unit::All, "four clicks and on");
	}

	#[test]
	fn column_boxes_run_from_corner_to_corner() {
		let text = rope("abcdef\nab\nabcdef\n");
		let mut m = map(&text);
		let heads = |s: &Selections| s.iter().map(|s| (s.anchor, s.head)).collect::<Vec<_>>();
		// Down and right: the short middle line clamps, the primary is last.
		let s = column(&text, &mut m, (0, 1.0), (2, 4.0));
		assert_eq!(heads(&s), [(1, 4), (8, 9), (11, 14)]);
		assert_eq!(s.primary_index(), 2);
		// Up and left: heads on the left, the primary on the top row.
		let s = column(&text, &mut m, (2, 4.0), (0, 1.0));
		assert_eq!(heads(&s), [(4, 1), (9, 8), (14, 11)]);
		assert_eq!(s.primary_index(), 0);
		// A corner past the last row stops there.
		let s = column(&text, &mut m, (2, 1.0), (1 << 50, 4.0));
		assert_eq!(heads(&s), [(11, 14), (17, 17)]);
	}
}
