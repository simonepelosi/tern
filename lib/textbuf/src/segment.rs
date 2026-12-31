//! Grapheme, word and line boundaries and display widths, shared by every
//! text surface (fields, code view, Markdown editor) so caret motion and
//! double-click selection agree everywhere.
//!
//! Every boundary function is generic over [`Text`], implemented for `str`,
//! `String` and [`Rope`], so a field passes its `&str` and the code view its
//! rope (whose leaves are walked lazily: only a grapheme query's window that
//! spans leaves is copied).
//!
//! - Graphemes are Unicode extended grapheme clusters (UAX #29, xutf's
//!   segmenter over a bounded window around the query): combining marks, emoji
//!   modifiers and ZWJ sequences, flag pairs, Hangul syllables, Indic conjuncts
//!   and `\r\n` stay together.
//! - Words follow macOS option-arrow motion: runs of alphanumerics, `_`,
//!   combining marks and in-word apostrophes (`don't`); whitespace and
//!   punctuation are skipped by word motion and form their own runs for
//!   double-click. On macOS and iOS, runs containing CJK or Southeast Asian
//!   scripts without inter-word spaces are segmented with `CFStringTokenizer`.
//! - Subwords split a word at camelCase humps, before an acronym's last capital
//!   (`HTTP|Server`), between digits and letters and at `_`; subword motion
//!   skips the separators between, as word motion does.
//! - Lines break at `\n`, `\r\n` and a lone `\r` (see [`crate::lines`]).
//! - Widths are terminal-style cells (xutf): CJK and emoji 2, combining marks
//!   0, tabs to the next stop, other controls 1 (they are drawn as control
//!   pictures).

use std::{borrow::Cow, ops::Range};

use xutf::{GeneralCategoryGroup, Ucd};

use crate::{lines, rope::Rope};

/// Text the boundary functions can walk: a contiguous string or a rope.
pub trait Text {
	/// Length in bytes.
	fn text_len(&self) -> usize;

	/// The chunk holding byte `at` and its start (the last chunk at the
	/// end).
	fn chunk_at(&self, at: usize) -> (&str, usize);

	/// The largest char boundary `<= at` (clamped).
	fn floor_char(&self, at: usize) -> usize;

	/// The chars from char boundary `at` on.
	fn chars_from(&self, at: usize) -> impl Iterator<Item = char> + '_;

	/// The chars before char boundary `at`, nearest first.
	fn chars_until(&self, at: usize) -> impl Iterator<Item = char> + '_;

	/// The line around `at` without its terminator.
	fn line_around(&self, at: usize) -> (usize, usize);
}

impl Text for str {
	fn text_len(&self) -> usize {
		self.len()
	}

	fn chunk_at(&self, _at: usize) -> (&str, usize) {
		(self, 0)
	}

	fn floor_char(&self, at: usize) -> usize {
		self.floor_char_boundary(at)
	}

	fn chars_from(&self, at: usize) -> impl Iterator<Item = char> + '_ {
		self[at..].chars()
	}

	fn chars_until(&self, at: usize) -> impl Iterator<Item = char> + '_ {
		self[..at].chars().rev()
	}

	fn line_around(&self, at: usize) -> (usize, usize) {
		let b = self.as_bytes();
		let at = back_off_crlf(b, self.floor_char_boundary(at));
		let start = lines::last_break_before(b, at).map_or_default(|r| r.end);
		let end = lines::next_break(b, at).map_or(b.len(), |r| r.start);
		(start, end)
	}
}

impl Text for String {
	fn text_len(&self) -> usize {
		self.len()
	}

	fn chunk_at(&self, at: usize) -> (&str, usize) {
		self.as_str().chunk_at(at)
	}

	fn floor_char(&self, at: usize) -> usize {
		self.floor_char_boundary(at)
	}

	fn chars_from(&self, at: usize) -> impl Iterator<Item = char> + '_ {
		self.as_str().chars_from(at)
	}

	fn chars_until(&self, at: usize) -> impl Iterator<Item = char> + '_ {
		self.as_str().chars_until(at)
	}

	fn line_around(&self, at: usize) -> (usize, usize) {
		self.as_str().line_around(at)
	}
}

impl Text for Rope {
	fn text_len(&self) -> usize {
		self.len()
	}

	fn chunk_at(&self, at: usize) -> (&str, usize) {
		let c = self.cursor(at);
		(c.chunk(), c.offset())
	}

	fn floor_char(&self, at: usize) -> usize {
		Self::floor_char(self, at)
	}

	fn chars_from(&self, at: usize) -> impl Iterator<Item = char> + '_ {
		self.chars_at(at)
	}

	fn chars_until(&self, at: usize) -> impl Iterator<Item = char> + '_ {
		self.chars_before(at)
	}

	fn line_around(&self, at: usize) -> (usize, usize) {
		let r = self.line_range(self.byte_to_line(self.floor_char(at)));
		(r.start, r.end)
	}
}

/// `at` moved off the middle of a `\r\n` pair onto the `\r`.
const fn back_off_crlf(b: &[u8], at: usize) -> usize {
	if lines::splits_crlf(b, at) {
		at - 1
	} else {
		at
	}
}

/// Bytes a boundary query reads on either side of its offset before it
/// gives up looking for a context-free boundary: a cluster or flag run
/// longer than this is split at the window's edge.
const REACH: usize = 1024;

/// Whether chars `a` then `b` have a grapheme boundary between them whatever
/// surrounds them: two ASCII chars other than `\r\n`, or a control on either
/// side (UAX #29 GB3–GB5; no other rule joins ASCII to ASCII).
const fn breaks(a: char, b: char) -> bool {
	!(a == '\r' && b == '\n')
		&& ((a.is_ascii() && b.is_ascii()) || a.is_ascii_control() || b.is_ascii_control())
}

/// The text around char boundary `at` (`< t.text_len()`) between the
/// nearest context-free boundaries (see [`breaks`]) on either side, at most
/// [`REACH`] bytes away, and the offset it starts at. Segmenting it alone
/// finds the clusters of the whole text around `at`. Borrowed when one chunk
/// holds it.
fn window<T: Text + ?Sized>(t: &T, at: usize) -> (Cow<'_, str>, usize) {
	let mut lo = at;
	let mut next = t.chars_from(at).next();
	for c in t.chars_until(at) {
		if at - lo >= REACH || (lo < at && next.is_some_and(|n| breaks(c, n))) {
			break;
		}
		lo -= c.len_utf8();
		next = Some(c);
	}
	let mut hi = at;
	let mut prev = t.chars_until(at).next();
	for c in t.chars_from(at) {
		if hi - at >= REACH || (hi > at && prev.is_some_and(|p| breaks(p, c))) {
			break;
		}
		hi += c.len_utf8();
		prev = Some(c);
	}
	let (chunk, start) = t.chunk_at(lo);
	if hi <= start + chunk.len() {
		return (Cow::Borrowed(&chunk[lo - start..hi - start]), lo);
	}
	let mut text = String::with_capacity(hi - lo);
	let mut pos = lo;
	while pos < hi {
		let (chunk, start) = t.chunk_at(pos);
		let end = (hi - start).min(chunk.len());
		text.push_str(&chunk[pos - start..end]);
		pos = start + end;
	}
	(Cow::Owned(text), lo)
}

/// The grapheme cluster holding char boundary `at` (`< t.text_len()`).
fn cluster<T: Text + ?Sized>(t: &T, at: usize) -> Range<usize> {
	let (text, lo) = window(t, at);
	xutf::grapheme_indices_str(&text)
		.map(|(i, g)| lo + i..lo + i + g.len())
		.find(|r| r.end > at)
		.expect("the window holds `at`")
}

/// The largest char boundary `<= at` (clamped to the text).
pub fn floor_char<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	t.floor_char(at.min(t.text_len()))
}

/// The end of the grapheme cluster holding `at` (the text's end at the
/// end).
pub fn next_grapheme<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = floor_char(t, at);
	if at >= t.text_len() {
		at
	} else {
		cluster(t, at).end
	}
}

/// The start of the grapheme cluster ending at `at`, or holding it when `at`
/// is inside a cluster (0 at the start).
pub fn prev_grapheme<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = at.min(t.text_len());
	let floor = floor_char(t, at);
	if floor != at {
		return snap(t, floor);
	}
	if at == 0 {
		0
	} else {
		cluster(t, floor_char(t, at - 1)).start
	}
}

/// The largest grapheme boundary `<= at`.
pub fn snap<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = floor_char(t, at);
	if at == 0 || at >= t.text_len() {
		at
	} else {
		cluster(t, at).start
	}
}

/// Zero-width joiner.
const ZWJ: char = '\u{200D}';

/// Whether `c` belongs to the word it follows: a combining mark (variation
/// selectors included), ZWNJ, an emoji skin tone or a tag character.
fn is_mark(c: char) -> bool {
	c.general_category_group() == GeneralCategoryGroup::Mark
		|| matches!(c, '\u{200C}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}')
}

/// Character classes for word motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
	/// Whitespace.
	Space,
	/// Letters, digits, `_`, combining marks and in-word apostrophes.
	Word,
	/// Everything else.
	Punct,
}

/// Whether `c` is part of a word by itself (letters, digits, `_`, combining
/// marks, ZWJ); apostrophes count only between word chars, see
/// [`word_at`].
#[must_use]
pub fn is_word_char(c: char) -> bool {
	c.is_alphanumeric() || c == '_' || is_mark(c) || c == ZWJ
}

/// The class of `c` between `prev` and `next`.
fn class(c: char, prev: Option<char>, next: Option<char>) -> Class {
	if c.is_whitespace() {
		Class::Space
	} else if is_word_char(c)
		|| (matches!(c, '\'' | '\u{2019}')
			&& prev.is_some_and(char::is_alphanumeric)
			&& next.is_some_and(char::is_alphanumeric))
	{
		Class::Word
	} else {
		Class::Punct
	}
}

/// The smallest char boundary `>= at` (clamped).
fn ceil_char<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let len = t.text_len();
	if at >= len {
		return len;
	}
	let floor = t.floor_char(at);
	if floor == at {
		at
	} else {
		floor + t.chars_from(floor).next().map_or_default(char::len_utf8)
	}
}

/// Walks back from `at` over the run of chars accepted by `take(class)`
/// (the first non-accepted char stops it); returns where the run starts.
fn run_back<T: Text + ?Sized>(t: &T, at: usize, mut take: impl FnMut(Class) -> bool) -> usize {
	let mut back = t.chars_until(at).peekable();
	let mut next = t.chars_from(at).next();
	let mut pos = at;
	while let Some(c) = back.next() {
		if !take(class(c, back.peek().copied(), next)) {
			break;
		}
		pos -= c.len_utf8();
		next = Some(c);
	}
	pos
}

/// Walks forward from `at` over the run of chars accepted by `take(class)`.
fn run_forward<T: Text + ?Sized>(t: &T, at: usize, mut take: impl FnMut(Class) -> bool) -> usize {
	let mut fwd = t.chars_from(at).peekable();
	let mut prev = t.chars_until(at).next();
	let mut pos = at;
	while let Some(c) = fwd.next() {
		if !take(class(c, prev, fwd.peek().copied())) {
			break;
		}
		pos += c.len_utf8();
		prev = Some(c);
	}
	pos
}

/// Bytes read on each side of `focus` when segmenting a dictionary-segmented
/// word run, keeping queries on huge ropes bounded.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const WORD_REACH: usize = 4096;

/// Whether `c` belongs to a script written without spaces between words (CJK,
/// Thai, Lao, Myanmar, Khmer) that needs dictionary-based word segmentation.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const fn needs_word_segmentation(c: char) -> bool {
	matches!(
		c as u32,
		0x0E00..=0x0EFF
			| 0x1000..=0x109F
			| 0x1780..=0x17FF
			| 0x2E80..=0x33FF
			| 0x3400..=0x4DBF
			| 0x4E00..=0x9FFF
			| 0xA9E0..=0xA9FF
			| 0xAA60..=0xAA7F
			| 0xF900..=0xFAFF
			| 0xFF65..=0xFF9F
			| 0x1B000..=0x1B2FF
			| 0x20000..=0x323AF
	)
}

/// Whether `[start, end)` contains any character requiring dictionary-based
/// word segmentation.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn has_dict_script<T: Text + ?Sized>(t: &T, start: usize, end: usize) -> bool {
	let mut pos = start;
	for c in t.chars_from(start) {
		if pos >= end {
			break;
		}
		if needs_word_segmentation(c) {
			return true;
		}
		pos += c.len_utf8();
	}
	false
}

/// Extracts `[start, end)` from `t`, borrowing when one chunk holds it.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn extract_slice<T: Text + ?Sized>(t: &T, start: usize, end: usize) -> Cow<'_, str> {
	let (chunk, base) = t.chunk_at(start);
	if end <= base + chunk.len() {
		return Cow::Borrowed(&chunk[start - base..end - base]);
	}
	let mut text = String::with_capacity(end - start);
	let mut pos = start;
	while pos < end {
		let (chunk, base) = t.chunk_at(pos);
		let stop = (end - base).min(chunk.len());
		text.push_str(&chunk[pos - base..stop]);
		pos = base + stop;
	}
	Cow::Owned(text)
}

/// Clamps `[run_start, run_end)` to within [`WORD_REACH`] bytes of `focus` on
/// char boundaries.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn bounded_run<T: Text + ?Sized>(
	t: &T,
	run_start: usize,
	run_end: usize,
	focus: usize,
) -> (usize, usize) {
	let lo = floor_char(t, focus.saturating_sub(WORD_REACH)).max(run_start);
	let hi = ceil_char(t, focus.saturating_add(WORD_REACH)).min(run_end);
	(lo, hi)
}

/// Option-left: the start of the word before `at`, skipping the non-word
/// chars between.
pub fn word_left<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = ceil_char(t, at);
	let word_end = run_back(t, at, |c| c != Class::Word);
	if word_end == 0 {
		return 0;
	}
	let run_start = run_back(t, word_end, |c| c == Class::Word);
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	if has_dict_script(t, run_start, word_end) {
		let run_end = run_forward(t, word_end, |c| c == Class::Word);
		let (win_start, win_end) = bounded_run(t, run_start, run_end, word_end);
		let run = extract_slice(t, win_start, win_end);
		let rel = word_end - win_start;
		let mut last = None;
		apple::for_each_word(&run, |s, _| {
			if s < rel {
				last = Some(s);
				true
			} else {
				false
			}
		});
		if let Some(s) = last {
			return win_start + s;
		}
	}
	run_start
}

/// Option-right: the end of the word after `at`, skipping the non-word
/// chars between.
pub fn word_right<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = ceil_char(t, at);
	let word_start = run_forward(t, at, |c| c != Class::Word);
	if word_start == t.text_len() {
		return word_start;
	}
	let run_end = run_forward(t, word_start, |c| c == Class::Word);
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	if has_dict_script(t, word_start, run_end) {
		let run_start = run_back(t, word_start, |c| c == Class::Word);
		let (win_start, win_end) = bounded_run(t, run_start, run_end, word_start);
		let run = extract_slice(t, win_start, win_end);
		let rel = word_start - win_start;
		let mut found = None;
		apple::for_each_word(&run, |_, e| {
			if e > rel {
				found = Some(e);
				false
			} else {
				true
			}
		});
		if let Some(e) = found {
			return win_start + e;
		}
	}
	run_end
}

/// Byte offsets where words start in `s`, ascending: word chars after a
/// non-word char (or at the start), the stops of option-left motion.
#[must_use]
pub fn word_starts(s: &str) -> Vec<usize> {
	let mut out = Vec::new();
	let mut prev = None;
	let mut run_start = None;
	let mut it = s.char_indices().peekable();
	let flush = |out: &mut Vec<usize>, start: usize, end: usize| {
		#[cfg(any(target_os = "macos", target_os = "ios"))]
		if has_dict_script(s, start, end) {
			let before = out.len();
			apple::for_each_word(&s[start..end], |tok_start, _| {
				out.push(start + tok_start);
				true
			});
			if out.len() == before {
				out.push(start);
			}
			return;
		}
		let _ = end;
		out.push(start);
	};
	while let Some((at, c)) = it.next() {
		let cls = class(c, prev, it.peek().map(|&(_, n)| n));
		match (run_start, cls == Class::Word) {
			(None, true) => run_start = Some(at),
			(Some(start), false) => {
				flush(&mut out, start, at);
				run_start = None;
			},
			_ => {},
		}
		prev = Some(c);
	}
	if let Some(start) = run_start {
		flush(&mut out, start, s.len());
	}
	out
}

/// The alphanumeric or underscore identifier touching `at`, including a caret
/// at its end.
pub fn identifier_at<T: Text + ?Sized>(text: &T, at: usize) -> Option<Range<usize>> {
	let at = text.floor_char(at.min(text.text_len()));
	let ident = |c: &char| c.is_alphanumeric() || *c == '_';
	let before: usize = text
		.chars_until(at)
		.take_while(ident)
		.map(char::len_utf8)
		.sum();
	let after: usize = text
		.chars_from(at)
		.take_while(ident)
		.map(char::len_utf8)
		.sum();
	(before != 0 || after != 0).then_some(at - before..at + after)
}

/// The run of same-class chars around caret `at` (double-click selection);
/// a caret right after a word selects that word.
pub fn word_at<T: Text + ?Sized>(t: &T, at: usize) -> (usize, usize) {
	let len = t.text_len();
	if len == 0 {
		return (0, 0);
	}
	let mut start = ceil_char(t, at);
	if start == len {
		start = floor_char(t, len - 1);
	}
	let char_class = |pos: usize| {
		let mut fwd = t.chars_from(pos);
		let c = fwd.next().expect("a char at pos");
		(class(c, t.chars_until(pos).next(), fwd.next()), c.len_utf8())
	};
	let (mut cls, mut width) = char_class(start);
	if start > 0 && start >= at && cls != Class::Word {
		let prev = floor_char(t, start - 1);
		let (prev_cls, prev_width) = char_class(prev);
		if prev_cls == Class::Word {
			(cls, width, start) = (prev_cls, prev_width, prev);
		}
	}
	let run_start = run_back(t, start, |c| c == cls);
	let run_end = run_forward(t, start + width, |c| c == cls);
	#[cfg(any(target_os = "macos", target_os = "ios"))]
	if cls == Class::Word && has_dict_script(t, run_start, run_end) {
		let (win_start, win_end) = bounded_run(t, run_start, run_end, start);
		let run = extract_slice(t, win_start, win_end);
		let rel = start - win_start;
		let mut found = None;
		apple::for_each_word(&run, |s, e| {
			if s <= rel && rel < e {
				found = Some((win_start + s, win_start + e));
				false
			} else {
				true
			}
		});
		if let Some(span) = found {
			return span;
		}
	}
	(run_start, run_end)
}

/// What a char is to subword motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
	/// A lowercase or uncased letter.
	Lower,
	/// An uppercase letter.
	Upper,
	/// A digit.
	Digit,
	/// Belongs to the char before it: a combining mark, ZWJ or an in-word
	/// apostrophe.
	Join,
	/// Separates subwords: `_` and every non-word char (`-`, spaces, …).
	Sep,
}

/// The part `c` of class `cls` plays in a subword.
fn part(c: char, cls: Class) -> Part {
	if cls != Class::Word || c == '_' {
		Part::Sep
	} else if c.is_uppercase() {
		Part::Upper
	} else if c.is_numeric() {
		Part::Digit
	} else if is_mark(c) || c == ZWJ || matches!(c, '\'' | '\u{2019}') {
		Part::Join
	} else {
		Part::Lower
	}
}

/// Whether a subword starts at a char of part `b` after one of part `a`
/// (neither a separator nor joining), `next` following `b`: a lowercase to
/// uppercase hump (`camel|Case`), the last capital of an acronym before a
/// lowercase letter (`HTTP|Server`), and a change between digits and
/// letters (`utf|8|Decode`).
fn splits(a: Part, b: Part, next: Option<char>) -> bool {
	match (a, b) {
		(Part::Lower, Part::Upper) => true,
		(Part::Upper, Part::Upper) => next.is_some_and(char::is_lowercase),
		(Part::Digit, Part::Lower | Part::Upper) | (Part::Lower | Part::Upper, Part::Digit) => true,
		_ => false,
	}
}

/// Calls `each(start, end)` for the subwords between char boundaries
/// `from` and `to` in order (one cut at `to` ends there), until it returns
/// false. Subwords are runs of word chars split by [`splits`], `_` and
/// every non-word char.
fn subwords<T: Text + ?Sized>(
	t: &T,
	from: usize,
	to: usize,
	mut each: impl FnMut(usize, usize) -> bool,
) {
	let mut prev = t.chars_until(from).next();
	let mut it = t.chars_from(from).peekable();
	let mut pos = from;
	// The current subword's start and its last part that is not `Join`.
	let mut cur: Option<(usize, Part)> = None;
	while pos < to
		&& let Some(c) = it.next()
	{
		let next = it.peek().copied();
		let p = part(c, class(c, prev, next));
		cur = match (cur, p) {
			(None, Part::Sep) => None,
			(None, Part::Join) => Some((pos, Part::Lower)),
			(None, p) => Some((pos, p)),
			(Some((start, _)), Part::Sep) => {
				if !each(start, pos) {
					return;
				}
				None
			},
			(Some(run), Part::Join) => Some(run),
			(Some((start, last)), p) if splits(last, p, next) => {
				if !each(start, pos) {
					return;
				}
				Some((pos, p))
			},
			(Some((start, _)), p) => Some((start, p)),
		};
		pos += c.len_utf8();
		prev = Some(c);
	}
	if let Some((start, _)) = cur {
		each(start, pos);
	}
}

/// ⌃⌥←: the start of the subword before `at` (camelCase humps, acronyms,
/// digit runs, `snake_case` and `kebab-case` parts), skipping the
/// separators between.
pub fn subword_left<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = ceil_char(t, at);
	let word = word_left(t, at);
	let mut out = word;
	subwords(t, word, at, |start, _| {
		out = start;
		true
	});
	out
}

/// ⌃⌥→: the end of the subword after `at`, skipping the separators
/// between (see [`subword_left`]).
pub fn subword_right<T: Text + ?Sized>(t: &T, at: usize) -> usize {
	let at = ceil_char(t, at);
	let word = word_right(t, at);
	let mut out = word;
	subwords(t, at, word, |_, end| {
		out = end;
		false
	});
	out
}

/// The subword holding caret `at` in the run [`word_at`] picks: the one
/// starting at the caret before the one ending there, the whole word when
/// the caret sits on a separator; `None` when the run is not a word.
pub fn subword_at<T: Text + ?Sized>(t: &T, at: usize) -> Option<(usize, usize)> {
	let (a, b) = word_at(t, at);
	t.chars_from(a).next().filter(|&c| is_word_char(c))?;
	let at = ceil_char(t, at).clamp(a, b);
	let mut out = None;
	subwords(t, a, b, |start, end| {
		if start <= at && at <= end {
			out = Some((start, end));
		}
		at >= end
	});
	Some(out.unwrap_or((a, b)))
}

/// The line around `at` without its terminator (a textarea's triple-click
/// selection).
pub fn line_at<T: Text + ?Sized>(t: &T, at: usize) -> (usize, usize) {
	t.line_around(at.min(t.text_len()))
}

/// Cells `c` occupies outside tab handling: 0 for line terminators and
/// combining marks, 2 for wide (CJK, emoji), 1 for other controls (drawn as
/// control pictures).
#[must_use]
pub fn char_width(c: char) -> usize {
	match c {
		'\n' | '\r' => 0,
		c if c.is_control() => 1,
		c => xutf::width_char(c),
	}
}

/// Cells of `s` without tabs: clusters measured whole, so emoji sequences
/// count once.
#[must_use]
pub fn width(s: &str) -> usize {
	if s.chars().any(char::is_control) {
		return s.chars().map(char_width).sum();
	}
	xutf::width_str(s)
}

/// The column after a tab starting at `col`, with stops every `tab` (> 0)
/// cells.
#[must_use]
pub const fn advance_tab(col: usize, tab: usize) -> usize {
	(col / tab + 1) * tab
}

/// The column after `c` starting at `col` (tabs to the next stop of `tab`).
#[must_use]
pub fn advance(col: usize, c: char, tab: usize) -> usize {
	if c == '\t' {
		advance_tab(col, tab)
	} else {
		col + char_width(c)
	}
}

/// The column reached after `s` starting at `col`, tab stops every `tab`.
#[must_use]
pub fn columns(s: &str, col: usize, tab: usize) -> usize {
	s.split('\t').enumerate().fold(col, |col, (i, piece)| {
		let col = if i > 0 { advance_tab(col, tab) } else { col };
		col + width(piece)
	})
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(test)]
mod tests;
