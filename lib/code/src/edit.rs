//! Editing operations as pure functions over the text, the selections and the
//! file's [`Ctx`].
//!
//! Each returns the [`Transaction`] to apply (one change set for every
//! caret, the carets after it), or a caret move when nothing changes
//! (typing over a closer).
//! The view applies the result to its document; these functions never touch
//! the UI, so they are tested directly.
//!
//! Semantics:
//!
//! - Typing replaces every selection; brackets and quotes auto-close when the
//!   caret is not inside a string or comment token and the next character is a
//!   blank, a closer or the line's end (quotes also not after a word
//!   character), wrap a non-empty selection, and are typed over when the next
//!   character is the closer. A `)` `]` `}` typed after nothing but blanks on
//!   its line takes the indentation of its opener's line.
//! - In languages with tags (HTML, Markdown, XML, JSX), the `>` finishing an
//!   opening tag adds its closing tag after the caret, and `/` typed after `<`
//!   completes the closing tag of the element still open ([`tags`]); not inside
//!   a string or comment.
//! - In overwrite mode ([`overwrite`]) each typed grapheme replaces the one
//!   after the caret, never a line break; nothing auto-closes.
//! - ⌫/⌦ delete a grapheme (⌫ inside an empty pair deletes both; in a line's
//!   leading spaces, back to the previous indent stop), ⌥ a word, ⌃⌥ a subword,
//!   ⌘⌫ to the line start (at column 0: the line break before).
//! - ⌃K deletes to the line's end (at its end: the line break) and returns what
//!   it deleted, one piece per selection ([`kill`]); presses that follow each
//!   other append to those pieces ([`append_kill`]). ⌃Y inserts them, one per
//!   selection when the counts match, else all of them joined with newlines at
//!   each ([`yank`]).
//! - ⌃J joins each selection's lines (a caret's line with the next): each line
//!   break with the blanks around it becomes one space, none before `)` `]` `}`
//!   or a blank line or after nothing but blanks; the carets go to the last
//!   join of their block ([`join_lines`]).
//! - ⌘⏎ / ⌥⌘⏎ open a line below / above each selection's last / first line,
//!   leaving the line itself whole: below indented as ⏎ at the line's end
//!   would, above as the line (a level more before a closer); the carets go to
//!   the new lines ([`open_line`]).
//! - ⏎ keeps the indentation, adds a level after `{ ( [ :` and splits `{|}`
//!   into three lines; it inserts the file's line ending.
//! - Tab inserts an indent unit at a caret (to the next multiple for spaces),
//!   indents the lines of a selection; ⇧Tab outdents.
//! - ⌥↑/↓ move the selected lines; ⌥⇧↑/↓ duplicate them.
//! - ⌘/ toggles the grammar's line comment (block comment when the grammar has
//!   only that).
//! - Pasting N lines into N carets puts one line at each; pasted line endings
//!   become the file's.
//! - A dragged selection drops as one undo step, moved or copied, selected
//!   where it landed ([`drop_text`]).

use std::{ops::Range, sync::Arc};

use smallvec::SmallVec;
use stencil_highlight::Tags;
use stencil_textbuf::{Bias, ChangeSet, EditKind, Rope, Selection, Selections, Transaction};

use super::{
	BRACKET_SCAN,
	cells::{Clusters, advance},
	select,
	tags::{self, Completion},
};
use crate::limits;

/// What the operations need besides the text and the selections.
pub struct Ctx<'a> {
	/// The text.
	pub text:     &'a Rope,
	/// The selections before.
	pub sels:     &'a Selections,
	/// One indentation level.
	pub unit:     &'a str,
	/// Tab stops every this many cells.
	pub tab:      u32,
	/// The line ending Enter inserts.
	pub eol:      &'a str,
	/// The grammar's line comment token.
	pub line_cmt: Option<&'a str>,
	/// The grammar's block comment tokens.
	pub block:    Option<(&'a str, &'a str)>,
	/// The grammar's tags, which close as they're typed.
	pub tags:     Option<Tags>,
	/// Whether byte `at` sits inside a string or comment token.
	pub quoted:   &'a dyn Fn(usize) -> bool,
	/// The time (ms) the edit happens at.
	pub now:      f64,
	/// The atoms an edit takes whole ([`crate::CodeView::set_atoms`]);
	/// `None` without any.
	pub atoms:    Option<&'a crate::atom::Atoms>,
}

/// What an operation produced.
#[derive(Debug, PartialEq)]
pub enum Outcome {
	/// An edit to apply.
	Edit(Transaction),
	/// Only the carets move.
	Move(Selections),
	/// Nothing to do.
	None,
}

impl Ctx<'_> {
	/// A transaction of `changes` from the current selections to `after`.
	fn tx(&self, changes: ChangeSet, after: Selections, kind: EditKind) -> Outcome {
		if changes.is_empty() {
			return if after.same_ranges(self.sels) {
				Outcome::None
			} else {
				Outcome::Move(after)
			};
		}
		Outcome::Edit(Transaction {
			changes,
			before: self.sels.clone(),
			after,
			kind,
			at_ms: self.now,
		})
	}

	/// The char at byte `at` (`None` at the end or a line break).
	fn char_at(&self, at: usize) -> Option<char> {
		self
			.text
			.chars_at(at)
			.next()
			.filter(|&c| c != '\n' && c != '\r')
	}

	/// The char before byte `at`.
	fn char_before(&self, at: usize) -> Option<char> {
		self
			.text
			.chars_before(at)
			.next()
			.filter(|&c| c != '\n' && c != '\r')
	}

	/// `r` widened over every atom it reaches into.
	fn widen(&self, r: Range<usize>) -> Range<usize> {
		match self.atoms {
			Some(a) => a.widen(r),
			None => r,
		}
	}

	/// `at`, or the nearer edge of the atom it falls inside.
	fn outside(&self, at: usize) -> usize {
		self.atoms.map_or(at, |a| a.outside(at))
	}

	/// The primary index.
	const fn primary(&self) -> usize {
		self.sels.primary_index()
	}

	/// Whether caret `at` sits inside a string or comment: the bytes on both
	/// sides of it do.
	fn in_literal(&self, at: usize) -> bool {
		(self.quoted)(at) && at > 0 && (self.quoted)(at - 1)
	}
}

/// The closer of an auto-closing opener.
const fn closer(c: char) -> Option<char> {
	match c {
		'(' => Some(')'),
		'[' => Some(']'),
		'{' => Some('}'),
		'"' => Some('"'),
		'\'' => Some('\''),
		'`' => Some('`'),
		_ => None,
	}
}

/// Whether `c` closes a pair.
const fn is_closer(c: char) -> bool {
	matches!(c, ')' | ']' | '}' | '"' | '\'' | '`')
}

/// Whether `c` belongs to a word (quotes after it are apostrophes).
fn is_word(c: char) -> bool {
	c.is_alphanumeric() || c == '_'
}

/// Types `s` at every selection (see the module docs for pairs).
pub fn insert(cx: &Ctx<'_>, s: &str) -> Outcome {
	let typed = single_char(s);
	// Typing over a closer: every caret sits before it.
	if let Some(c) = typed
		&& is_closer(c)
		&& cx
			.sels
			.iter()
			.all(|sel| sel.is_empty() && cx.char_at(sel.head) == Some(c))
	{
		let mut after = cx.sels.clone();
		after.transform(|sel| Selection::caret(sel.head + c.len_utf8()));
		return Outcome::Move(after);
	}
	let pair = typed.and_then(|c| closer(c).map(|close| (c, close)));
	let mut b = ChangeSet::builder(cx.text.len());
	let mut carets: SmallVec<[Selection; 1]> = SmallVec::new();
	let mut shift = 0isize;
	let mut last_end = 0;
	for sel in cx.sels {
		let r = cx.widen(sel.range());
		let at = |pos: usize| (pos as isize + shift) as usize;
		let prev_end = std::mem::replace(&mut last_end, r.end);
		match pair {
			// Wrap a selection in the pair.
			Some((open, close)) if !sel.is_empty() => {
				let (o, c) = (open.len_utf8(), close.len_utf8());
				b.insert(r.start, open.encode_utf8(&mut [0; char::MAX_LEN_UTF8]).to_owned());
				b.insert(r.end, close.encode_utf8(&mut [0; char::MAX_LEN_UTF8]).to_owned());
				carets.push(
					Selection::new(at(r.start) + o, at(r.end) + o)
						.with_range(at(r.start) + o, at(r.end) + o),
				);
				shift += (o + c) as isize;
			},
			Some((open, close)) if pairs_here(cx, r.start, open) => {
				let mut both = String::with_capacity(8);
				both.push(open);
				both.push(close);
				b.replace(r.clone(), both);
				carets.push(Selection::caret(at(r.start) + open.len_utf8()));
				shift += (open.len_utf8() + close.len_utf8()) as isize - r.len() as isize;
			},
			_ => {
				// A closer after nothing but blanks takes its opener's indentation.
				let lone_closer = typed
					.filter(|_| sel.is_empty())
					.and_then(|c| closer_indent(cx, r.start, c));
				let (start, mut typed_text) = match lone_closer {
					Some((line, mut indent)) if line >= prev_end => {
						indent.push_str(s);
						(line, indent)
					},
					_ => (r.start, s.to_owned()),
				};
				let completion = typed
					.zip(cx.tags)
					.filter(|_| sel.is_empty() && !cx.in_literal(r.start))
					.and_then(|(c, t)| tags::typed(cx.text, r.start, c, t, BRACKET_SCAN));
				let (start, typed_text, caret) = match completion {
					// `/` typed over the closing tag after the caret: the `<` goes.
					Some(Completion::Over(len)) if r.start > prev_end => {
						(r.start - 1, String::new(), len)
					},
					Some(Completion::Before(name)) => {
						typed_text.push_str(&name);
						let caret = typed_text.len();
						(start, typed_text, caret)
					},
					Some(Completion::After(closing)) => {
						let caret = typed_text.len();
						typed_text.push_str(&closing);
						(start, typed_text, caret)
					},
					Some(Completion::Over(_)) | None => {
						let caret = typed_text.len();
						(start, typed_text, caret)
					},
				};
				let len = typed_text.len();
				b.replace(start..r.end, typed_text);
				carets.push(Selection::caret(at(start) + caret));
				shift += len as isize - (r.end - start) as isize;
			},
		}
	}
	let changes = b.finish();
	cx.tx(changes, Selections::new(carets, cx.primary()), EditKind::Insert)
}

/// For closer `c` typed at caret `at` after nothing but blanks on its line:
/// the line's start and the indentation of the line holding the matching
/// opener. `None` for other chars, inside a string or comment, when no
/// opener is found within [`BRACKET_SCAN`] bytes, or when the indentation
/// already matches.
fn closer_indent(cx: &Ctx<'_>, at: usize, c: char) -> Option<(usize, String)> {
	if !matches!(c, ')' | ']' | '}') || cx.in_literal(at) {
		return None;
	}
	let blanks = indentation(cx.text, at);
	if blanks.end != at {
		return None;
	}
	let open = select::partner(c)?;
	let o = select::open_before(cx.text, blanks.start, open, c, cx.quoted, BRACKET_SCAN)?;
	let indent = cx.text.text(indentation(cx.text, o)).into_owned();
	(cx.text.text(blanks.clone()) != indent.as_str()).then_some((blanks.start, indent))
}

/// Whether typing `open` at caret `at` should insert the pair.
fn pairs_here(cx: &Ctx<'_>, at: usize, open: char) -> bool {
	if cx.in_literal(at) {
		return false;
	}
	let next_ok = cx
		.char_at(at)
		.is_none_or(|c| c.is_whitespace() || matches!(c, ')' | ']' | '}' | ',' | ';' | ':'));
	let quote = matches!(open, '"' | '\'' | '`');
	next_ok && !(quote && cx.char_before(at).is_some_and(|c| is_word(c) || c == open))
}

/// Types `s` in overwrite mode; nothing auto-closes.
///
/// Each caret replaces as many graphemes after it as `s` holds, stopping at
/// the line's end (a line break is never typed over, so text past it doesn't
/// move up); a selection is replaced as by [`insert`].
pub fn overwrite(cx: &Ctx<'_>, s: &str) -> Outcome {
	let count = graphemes(s);
	let mut b = ChangeSet::builder(cx.text.len());
	let mut carets: SmallVec<[Selection; 1]> = SmallVec::new();
	let mut shift = 0isize;
	let mut last_end = 0;
	for sel in cx.sels {
		let mut r = sel.range();
		if sel.is_empty() {
			for _ in 0..count {
				if cx.char_at(r.end).is_none() {
					break;
				}
				r.end = stencil_textbuf::segment::next_grapheme(cx.text, r.end);
			}
		}
		let mut r = cx.widen(r);
		// Neighboring carets may reach into each other: clip.
		r.start = r.start.max(last_end);
		r.end = r.end.max(r.start);
		last_end = r.end;
		b.replace(r.clone(), s.to_owned());
		carets.push(Selection::caret((r.start as isize + shift) as usize + s.len()));
		shift += s.len() as isize - r.len() as isize;
	}
	cx.tx(b.finish(), Selections::new(carets, cx.primary()), EditKind::Insert)
}

/// How many grapheme clusters `s` holds.
fn graphemes(s: &str) -> usize {
	let (mut n, mut at) = (0, 0);
	while at < s.len() {
		at = stencil_textbuf::segment::next_grapheme(s, at);
		n += 1;
	}
	n
}

/// The one char `s` holds.
fn single_char(s: &str) -> Option<char> {
	let mut chars = s.chars();
	let c = chars.next()?;
	chars.next().is_none().then_some(c)
}

/// How far a deletion reaches from a caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
	/// One grapheme (`prev`/`next` boundaries given by the caller).
	Grapheme,
	/// A word.
	Word,
	/// A subword (⌃⌥⌫ / ⌃⌥⌦: camelCase humps, `snake_case` parts).
	Subword,
	/// To the line's start (⌘⌫).
	LineStart,
	/// To the line's end (⌃K).
	LineEnd,
}

/// Deletes backward (`forward` false) or forward from every caret by
/// `reach`; selections delete themselves. `step(at, forward, reach)` gives
/// the boundary a caret reaches.
pub fn delete(
	cx: &Ctx<'_>,
	forward: bool,
	reach: Reach,
	step: &dyn Fn(usize, bool, Reach) -> usize,
) -> Outcome {
	remove(cx, &deletions(cx, forward, reach, step))
}

/// ⌃K: deletes forward to every caret's line end ([`Reach::LineEnd`] by
/// `step`, as [`delete`]) and returns what each selection lost, in order.
pub fn kill(
	cx: &Ctx<'_>,
	step: &dyn Fn(usize, bool, Reach) -> usize,
) -> (Outcome, SmallVec<[String; 1]>) {
	let ranges = deletions(cx, true, Reach::LineEnd, step);
	let pieces = ranges
		.iter()
		.map(|r| cx.text.text(r.clone()).into_owned())
		.collect();
	(remove(cx, &ranges), pieces)
}

/// The kill buffer after `killed` follows the kill that left `pieces`:
/// piece by piece when both came from as many carets, else everything
/// killed, in order, as one piece.
pub fn append_kill(
	mut pieces: SmallVec<[String; 1]>,
	killed: SmallVec<[String; 1]>,
) -> SmallVec<[String; 1]> {
	if pieces.len() == killed.len() {
		for (piece, more) in pieces.iter_mut().zip(&killed) {
			piece.push_str(more);
		}
		return pieces;
	}
	let mut one = pieces.join("\n");
	one.push_str(&killed.join("\n"));
	smallvec::smallvec![one]
}

/// ⌃Y: inserts the kill buffer's `pieces` over every selection, one each
/// when there are as many, else all of them joined with newlines at each;
/// line endings become the file's.
pub fn yank(cx: &Ctx<'_>, pieces: &[String]) -> Outcome {
	if pieces.is_empty() {
		return Outcome::None;
	}
	if pieces.len() == cx.sels.len() {
		return replace_each(cx, EditKind::Paste, |i| normalize_eol(&pieces[i], cx.eol));
	}
	let whole: Arc<str> = Arc::from(normalize_eol(&pieces.join("\n"), cx.eol));
	replace_each(cx, EditKind::Paste, |_| Arc::clone(&whole))
}

/// Replaces each selection `i` by `text(i)`, a caret after each insertion,
/// as one edit of `kind`.
fn replace_each<T: AsRef<str> + Into<Arc<str>>>(
	cx: &Ctx<'_>,
	kind: EditKind,
	text: impl Fn(usize) -> T,
) -> Outcome {
	let mut b = ChangeSet::builder(cx.text.len());
	let mut carets: SmallVec<[Selection; 1]> = SmallVec::new();
	let mut shift = 0isize;
	let mut last_end = 0;
	for (i, sel) in cx.sels.iter().enumerate() {
		let mut r = cx.widen(sel.range());
		// Widened neighbors may overlap: clip.
		r.start = r.start.max(last_end);
		r.end = r.end.max(r.start);
		last_end = r.end;
		let s = text(i);
		let len = s.as_ref().len();
		b.replace(r.clone(), s);
		carets.push(Selection::caret((r.start as isize + shift) as usize + len));
		shift += len as isize - r.len() as isize;
	}
	cx.tx(b.finish(), Selections::new(carets, cx.primary()), kind)
}

/// The range each selection's deletion takes ([`delete`]): the selection
/// itself, else from its caret by `reach`; neighbors clipped so none
/// overlap.
fn deletions(
	cx: &Ctx<'_>,
	forward: bool,
	reach: Reach,
	step: &dyn Fn(usize, bool, Reach) -> usize,
) -> SmallVec<[Range<usize>; 1]> {
	let mut out = SmallVec::new();
	let mut last_end = 0;
	for sel in cx.sels {
		let mut r = sel.range();
		if sel.is_empty() {
			let to = if !forward
				&& reach == Reach::Grapheme
				&& let Some(stop) = indent_stop(cx, sel.head)
			{
				stop
			} else {
				step(sel.head, forward, reach)
			};
			r = if forward {
				sel.head..to.max(sel.head)
			} else {
				to.min(sel.head)..sel.head
			};
			// ⌫ inside an empty auto-closed pair takes the closer too.
			if !forward
				&& reach == Reach::Grapheme
				&& r.len() == 1
				&& let (Some(open), Some(next)) = (cx.char_at(r.start), cx.char_at(sel.head))
				&& closer(open) == Some(next)
			{
				r.end += next.len_utf8();
			}
		}
		let mut r = cx.widen(r);
		// Deletions of neighboring carets may overlap: clip.
		r.start = r.start.max(last_end);
		r.end = r.end.max(r.start);
		last_end = r.end;
		out.push(r);
	}
	out
}

/// Deletes `ranges` (ascending and disjoint, one per selection), a caret
/// where each was.
fn remove(cx: &Ctx<'_>, ranges: &[Range<usize>]) -> Outcome {
	let mut b = ChangeSet::builder(cx.text.len());
	let mut carets: SmallVec<[Selection; 1]> = SmallVec::new();
	let mut shift = 0isize;
	for r in ranges {
		b.delete(r.clone());
		carets.push(Selection::caret((r.start as isize + shift) as usize));
		shift -= r.len() as isize;
	}
	cx.tx(b.finish(), Selections::new(carets, cx.primary()), EditKind::Delete)
}

/// Where ⌫ at caret `at` in a line's leading spaces reaches: the previous
/// multiple of the indent width, never past a tab. `None` past the leading
/// blanks, at column 0 or after a tab (one grapheme goes).
fn indent_stop(cx: &Ctx<'_>, at: usize) -> Option<usize> {
	let blanks = indentation(cx.text, at);
	if blanks.end != at || at == blanks.start || cx.char_before(at) != Some(' ') {
		return None;
	}
	let tab = cx.tab.max(1) as usize;
	let width = if cx.unit.starts_with('\t') {
		tab
	} else {
		cx.unit.len().max(1)
	};
	let mut col = stencil_textbuf::segment::columns(&cx.text.text(blanks), 0, tab);
	let target = (col - 1) / width * width;
	let mut stop = at;
	for c in cx.text.chars_before(at) {
		if c != ' ' || col <= target {
			break;
		}
		stop -= 1;
		col -= 1;
	}
	Some(stop)
}

/// The indentation (leading blanks) of the line holding `at`, up to `at`.
fn indentation(text: &Rope, at: usize) -> Range<usize> {
	let start = text.line_to_byte(text.byte_to_line(at));
	let mut end = start;
	for c in text.chars_at(start) {
		if end >= at || !(c == ' ' || c == '\t') {
			break;
		}
		end += 1;
	}
	start..end
}

/// ⏎ at every selection (see the module docs).
pub fn newline(cx: &Ctx<'_>) -> Outcome {
	let mut b = ChangeSet::builder(cx.text.len());
	let mut carets: SmallVec<[Selection; 1]> = SmallVec::new();
	let mut shift = 0isize;
	for sel in cx.sels {
		let r = cx.widen(sel.range());
		let ind = indentation(cx.text, r.start);
		let indent = cx.text.text(ind);
		// The char before the caret, skipping blanks.
		let before = cx
			.text
			.chars_before(r.start)
			.find(|&c| c != ' ' && c != '\t');
		let before = before.filter(|&c| c != '\n' && c != '\r');
		let opens = before.is_some_and(opens_block);
		let after = cx.char_at(r.end);
		let splits = opens && before.and_then(closer).is_some() && after == before.and_then(closer);
		let mut s = String::with_capacity(cx.eol.len() * 2 + indent.len() * 2 + cx.unit.len());
		s.push_str(cx.eol);
		s.push_str(&indent);
		if opens {
			s.push_str(cx.unit);
		}
		let caret = s.len();
		if splits {
			s.push_str(cx.eol);
			s.push_str(&indent);
		}
		let len = s.len();
		b.replace(r.clone(), s);
		carets.push(Selection::caret((r.start as isize + shift) as usize + caret));
		shift += len as isize - r.len() as isize;
	}
	cx.tx(b.finish(), Selections::new(carets, cx.primary()), EditKind::Insert)
}

/// Whether ⏎ after `c` (the last non-blank before the caret) indents a level.
const fn opens_block(c: char) -> bool {
	matches!(c, '{' | '(' | '[' | ':')
}

/// The indentation ⏎ at the end of line `line` gives the line after it:
/// the line's own, a level more after an opener.
fn indent_after(cx: &Ctx<'_>, line: usize) -> String {
	let text = cx.text;
	let last = text
		.chars_before(text.line_range(line).end)
		.find(|&c| c != ' ' && c != '\t')
		.filter(|&c| c != '\n' && c != '\r');
	let mut indent = text.text(leading(text, line)).into_owned();
	if last.is_some_and(opens_block) {
		indent.push_str(cx.unit);
	}
	indent
}

/// ⌘⏎ (`above` false) / ⌥⌘⏎: opens a line below each selection's last line
/// (above its first), leaving that line whole.
///
/// The carets go to the new lines. Below takes the indentation ⏎ at the
/// line's end would; above, the line's own, a level more when it starts with
/// a closer.
pub fn open_line(cx: &Ctx<'_>, above: bool) -> Outcome {
	let text = cx.text;
	let mut b = ChangeSet::builder(text.len());
	let mut carets: SmallVec<[Selection; 1]> = SmallVec::new();
	let mut shift = 0isize;
	// The last insertion point and the caret it got (selections on one line
	// share a new line).
	let mut opened: Option<(usize, usize)> = None;
	for sel in cx.sels {
		let lines = touched(text, sel);
		let at = if above {
			text.line_to_byte(lines.start)
		} else {
			text.line_range(lines.end - 1).end
		};
		if let Some((prev, caret)) = opened
			&& prev == at
		{
			carets.push(Selection::caret(caret));
			continue;
		}
		let mut s = String::with_capacity(cx.eol.len() + cx.unit.len() * 4);
		let offset = if above {
			let lead = leading(text, lines.start);
			s.push_str(&text.text(lead.clone()));
			if matches!(text.chars_at(lead.end).next(), Some(')' | ']' | '}')) {
				s.push_str(cx.unit);
			}
			let offset = s.len();
			s.push_str(cx.eol);
			offset
		} else {
			s.push_str(cx.eol);
			s.push_str(&indent_after(cx, lines.end - 1));
			s.len()
		};
		let caret = (at as isize + shift) as usize + offset;
		shift += s.len() as isize;
		b.insert(at, s);
		carets.push(Selection::caret(caret));
		opened = Some((at, caret));
	}
	cx.tx(b.finish(), Selections::new(carets, cx.primary()), EditKind::Insert)
}

/// ⌃J: joins each selection's lines, a caret's line with the next (see the
/// module docs).
pub fn join_lines(cx: &Ctx<'_>) -> Outcome {
	let text = cx.text;
	let last = text.len_lines() - 1;
	// Lines `first..=end` joining into one, merged where they meet.
	let mut blocks: SmallVec<[(usize, usize); 4]> = SmallVec::new();
	for sel in cx.sels {
		let lines = touched(text, sel);
		let end = (lines.end - 1).max(lines.start + 1).min(last);
		match blocks.last_mut() {
			Some(block) if lines.start <= block.1 => block.1 = block.1.max(end),
			_ => blocks.push((lines.start, end)),
		}
	}
	let mut b = ChangeSet::builder(text.len());
	// Each block's last join: where its line was cut.
	let mut joins: SmallVec<[Option<usize>; 4]> = SmallVec::new();
	for &(first, end) in &blocks {
		// Whether the joined line has anything but blanks so far.
		let mut words = false;
		let mut join = None;
		for line in first..end {
			let range = text.line_range(line);
			let blank = leading(text, line).end == range.end;
			words |= !blank;
			// After the line's last non-blank; a blank line keeps its blanks
			// (the join before took them, or they are the first line's).
			let mut cut = range.end;
			if !blank {
				for c in text.chars_before(range.end) {
					if c != ' ' && c != '\t' {
						break;
					}
					cut -= 1;
				}
			}
			let next = leading(text, line + 1);
			let next_blank = next.end == text.line_range(line + 1).end;
			let closes = matches!(text.chars_at(next.end).next(), Some(')' | ']' | '}'));
			let space = if words && !next_blank && !closes {
				" "
			} else {
				""
			};
			b.replace(cut..next.end, space);
			join = Some(cut);
		}
		joins.push(join);
	}
	let changes = b.finish();
	let mut after = cx.sels.clone();
	let mut block = 0;
	after.transform(|sel| {
		let line = text.byte_to_line(sel.start());
		while blocks[block].1 < line {
			block += 1;
		}
		match joins[block] {
			Some(cut) => Selection::caret(changes.map(cut, Bias::Before)),
			None => Selection {
				anchor: changes.map(sel.anchor, Bias::After),
				head:   changes.map(sel.head, Bias::After),
				goal:   None,
			},
		}
	});
	cx.tx(changes, after, EditKind::Replace)
}

/// The document lines a selection touches (a selection ending at a line's
/// start leaves that line out).
fn touched(text: &Rope, sel: &Selection) -> Range<usize> {
	let first = text.byte_to_line(sel.start());
	let mut last = text.byte_to_line(sel.end());
	if last > first && text.line_to_byte(last) == sel.end() {
		last -= 1;
	}
	first..last + 1
}

/// Merged blocks of lines the selections touch, in order.
fn blocks(cx: &Ctx<'_>) -> SmallVec<[Range<usize>; 4]> {
	let mut out: SmallVec<[Range<usize>; 4]> = SmallVec::new();
	for sel in cx.sels {
		let lines = touched(cx.text, sel);
		match out.last_mut() {
			Some(last) if lines.start <= last.end => last.end = last.end.max(lines.end),
			_ => out.push(lines),
		}
	}
	out
}

/// Tab (`outdent` false) or ⇧Tab: indent a caret's position, or indent /
/// outdent every touched line.
pub fn indent(cx: &Ctx<'_>, outdent: bool) -> Outcome {
	if !outdent && cx.sels.iter().all(Selection::is_empty) {
		let mut b = ChangeSet::builder(cx.text.len());
		for sel in cx.sels {
			let unit = if cx.unit == "\t" {
				"\t".to_owned()
			} else {
				// Spaces to the next multiple of the unit.
				let width = (cx.unit.len() as u32).max(1);
				let start = cx.text.line_to_byte(cx.text.byte_to_line(sel.head));
				let col = display_col(&cx.text.text(start..sel.head), cx.tab);
				" ".repeat((width - col % width) as usize)
			};
			b.insert(sel.head, unit);
		}
		let changes = b.finish();
		let mut after = cx.sels.clone();
		after.map(&changes);
		return cx.tx(changes, after, EditKind::Insert);
	}
	let mut b = ChangeSet::builder(cx.text.len());
	for lines in blocks(cx) {
		for line in lines {
			let start = cx.text.line_to_byte(line);
			let range = cx.text.line_range(line);
			if outdent {
				let lead = leading(cx.text, line);
				let s = cx.text.text(lead);
				let n = if s.starts_with('\t') {
					1
				} else {
					s.bytes()
						.take_while(|&b| b == b' ')
						.count()
						.min(cx.unit.len().max(1))
				};
				if n > 0 {
					b.delete(start..start + n);
				}
			} else if !range.is_empty() {
				b.insert(start, cx.unit.to_owned());
			}
		}
	}
	let changes = b.finish();
	// Selections grow with their lines: a caret at a line's start moves
	// with the indent.
	let mut after = cx.sels.clone();
	after.transform(|sel| {
		let bias_a = Bias::After;
		Selection {
			anchor: changes.map(sel.anchor, bias_a),
			head:   changes.map(sel.head, Bias::After),
			goal:   None,
		}
	});
	cx.tx(changes, after, EditKind::Replace)
}

/// The leading blanks of line `line`.
fn leading(text: &Rope, line: usize) -> Range<usize> {
	let range = text.line_range(line);
	let mut end = range.start;
	for c in text.chars_at(range.start) {
		if end >= range.end || !(c == ' ' || c == '\t') {
			break;
		}
		end += c.len_utf8();
	}
	range.start..end
}

/// Display columns `s` covers (tabs expanded).
fn display_col(s: &str, tab: u32) -> u32 {
	let mut col = 0;
	for (_, cluster) in Clusters::from(s, 0) {
		col += advance(cluster, col, tab);
	}
	col
}

/// ⌥↑ (`down` false) / ⌥↓: moves each block of touched lines past its
/// neighbor.
pub fn move_lines(cx: &Ctx<'_>, down: bool) -> Outcome {
	let text = cx.text;
	let last = text.len_lines() - 1;
	let blocks = blocks(cx);
	if blocks
		.iter()
		.any(|b| if down { b.end > last } else { b.start == 0 })
	{
		return Outcome::None;
	}
	let mut b = ChangeSet::builder(text.len());
	let mut moves: SmallVec<[(Range<usize>, Range<usize>); 4]> = SmallVec::new();
	let mut shift = 0isize;
	for lines in &blocks {
		let (a, z) = if down {
			(lines.start, lines.end)
		} else {
			(lines.start - 1, lines.end - 1)
		};
		let block = whole_lines(text, lines.start, lines.end - 1);
		let other = text.line(if down { z } else { a });
		let span = text.line_to_byte(a)..text.line_range(z).end;
		// Earlier swaps can change the byte length in a mixed-EOL file.
		let base = span.start.saturating_add_signed(shift);
		let (moved, to, eol) = if down {
			(join(cx, &other, &block), base + other.len() + cx.eol.len(), text.line_end_len(z))
		} else {
			(join(cx, &block, &other), base, cx.eol.len())
		};
		let from = text.line_to_byte(lines.start);
		moves.push((from..from + block.len(), to..to + block.len() + eol));
		shift += moved.len() as isize - span.len() as isize;
		b.replace(span, moved);
	}
	let changes = b.finish();
	let mut after = cx.sels.clone();
	let mut i = 0;
	after.transform(|sel| {
		while i + 1 < moves.len() && moves[i + 1].0.start <= sel.start() {
			i += 1;
		}
		let (from, to) = &moves[i];
		// A whole-line selection follows the new terminator, if any.
		let map = |pos| {
			if pos > from.end {
				to.end
			} else {
				to.start + (pos - from.start)
			}
		};
		sel.with_range(map(sel.start()), map(sel.end()))
	});
	cx.tx(changes, after, EditKind::Replace)
}

/// Lines `a..=z` without the last terminator.
fn whole_lines(text: &Rope, a: usize, z: usize) -> String {
	text
		.text(text.line_to_byte(a)..text.line_range(z).end)
		.into_owned()
}

/// `first`, the file's line ending, `second`.
fn join(cx: &Ctx<'_>, first: &str, second: &str) -> String {
	let mut s = String::with_capacity(first.len() + second.len() + cx.eol.len());
	s.push_str(first);
	s.push_str(cx.eol);
	s.push_str(second);
	s
}

/// ⌥⇧↑ (`down` false) / ⌥⇧↓: duplicates each block of touched lines; the
/// selections end on the lower copy for ↓, the upper for ↑.
pub fn duplicate_lines(cx: &Ctx<'_>, down: bool) -> Outcome {
	let text = cx.text;
	let mut b = ChangeSet::builder(text.len());
	// Each block: its byte span and the bytes its copy adds.
	let mut added: SmallVec<[(Range<usize>, usize); 4]> = SmallVec::new();
	for lines in blocks(cx) {
		let block = whole_lines(text, lines.start, lines.end - 1);
		let start = text.line_to_byte(lines.start);
		let end = text.line_range(lines.end - 1).end;
		let mut s = String::with_capacity(block.len() + cx.eol.len());
		s.push_str(cx.eol);
		s.push_str(&block);
		added.push((start..end, s.len()));
		b.insert(end, s);
	}
	let changes = b.finish();
	let mut after = cx.sels.clone();
	after.transform(|sel| {
		let map = |pos: usize| {
			let mut out = pos;
			for (span, n) in &added {
				// Blocks before shift it; its own block moves it to the copy
				// on ↓ (the copy goes below).
				if span.end < pos || (down && span.contains(&pos)) || (down && span.end == pos) {
					out += n;
				}
			}
			out
		};
		Selection { anchor: map(sel.anchor), head: map(sel.head), goal: sel.goal }
	});
	cx.tx(changes, after, EditKind::Replace)
}

/// ⌘/: toggles line comments on the touched lines (block comments around
/// each selection when the grammar has no line comment).
pub fn toggle_comment(cx: &Ctx<'_>) -> Outcome {
	let text = cx.text;
	let mut b = ChangeSet::builder(text.len());
	if let Some(token) = cx.line_cmt {
		for lines in blocks(cx) {
			// Commented when every non-blank line starts with the token.
			let mut all = true;
			let mut min_indent = usize::MAX;
			let mut any = false;
			for line in lines.clone() {
				let lead = leading(text, line);
				let range = text.line_range(line);
				if lead.end == range.end {
					continue;
				}
				any = true;
				min_indent = min_indent.min(lead.len());
				if !text.text(lead.end..range.end).starts_with(token) {
					all = false;
				}
			}
			if !any {
				continue;
			}
			for line in lines {
				let lead = leading(text, line);
				let range = text.line_range(line);
				if lead.end == range.end {
					continue;
				}
				if all {
					let rest = text.text(lead.end..range.end);
					let n = token.len() + usize::from(rest[token.len()..].starts_with(' '));
					b.delete(lead.end..lead.end + n);
				} else {
					let mut s = String::with_capacity(token.len() + 1);
					s.push_str(token);
					s.push(' ');
					b.insert(range.start + min_indent, s);
				}
			}
		}
	} else if let Some((open, close)) = cx.block {
		// Expanding carets to lines can overlap other targets. Merge those,
		// but map the original selections through the edits below.
		let mut targets = cx.sels.clone();
		targets.transform(|sel| {
			if sel.is_empty() {
				let line = text.byte_to_line(sel.head);
				Selection::new(leading(text, line).end, text.line_range(line).end)
			} else {
				sel
			}
		});
		for target in &targets {
			let r = target.range();
			let s = text.text(r.clone());
			let inner = s.trim();
			if let Some(body) = inner.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
				let start = r.start + (s.len() - s.trim_start().len());
				let end = start + inner.len();
				// A single padding space belongs to the opener only.
				let left = usize::from(body.starts_with(' '));
				let right = usize::from(body[left..].ends_with(' '));
				b.delete(start..start + open.len() + left);
				b.delete(end - close.len() - right..end);
			} else {
				b.insert(r.start, format!("{open} "));
				b.insert(r.end, format!(" {close}"));
			}
		}
	} else {
		return Outcome::None;
	}
	let changes = b.finish();
	let mut after = cx.sels.clone();
	after.map(&changes);
	cx.tx(changes, after, EditKind::Replace)
}

/// Converts every line ending of `s` to `eol`.
pub fn normalize_eol(s: &str, eol: &str) -> String {
	let mut out = String::with_capacity(s.len());
	let mut rest = s;
	while let Some(i) = rest.find(['\r', '\n']) {
		out.push_str(&rest[..i]);
		out.push_str(eol);
		let skip = if rest[i..].starts_with("\r\n") { 2 } else { 1 };
		rest = &rest[i + skip..];
	}
	out.push_str(rest);
	out
}

/// Pastes `s` (see the module docs: N lines into N carets distribute).
pub fn paste(cx: &Ctx<'_>, s: &str) -> Outcome {
	let s = normalize_eol(s, cx.eol);
	let n = cx.sels.len();
	let body = s.strip_suffix(cx.eol).unwrap_or(&s);
	let lines: SmallVec<[&str; 8]> = if n > 1 {
		body.split(cx.eol).collect()
	} else {
		SmallVec::new()
	};
	if n > 1 && lines.len() == n {
		return replace_each(cx, EditKind::Paste, |i| lines[i]);
	}
	let piece: Arc<str> = Arc::from(s.as_str());
	replace_each(cx, EditKind::Paste, |_| Arc::clone(&piece))
}

/// The text ⌘C copies: the selections joined with newlines; with only
/// carets, their whole lines (terminators included), each once.
pub fn copied(text: &Rope, sels: &Selections) -> String {
	let mut out = String::new();
	if sels.iter().any(|s| !s.is_empty()) {
		for (i, sel) in sels.iter().filter(|s| !s.is_empty()).enumerate() {
			if i > 0 {
				out.push('\n');
			}
			out.push_str(&text.text(sel.range()));
		}
		return out;
	}
	let mut last = None;
	for sel in sels {
		let line = text.byte_to_line(sel.head);
		if last == Some(line) {
			continue;
		}
		last = Some(line);
		let r = text.line_range(line);
		out.push_str(&text.text(r.start..r.end + text.line_end_len(line)));
		if text.line_end_len(line) == 0 {
			out.push('\n');
		}
	}
	out
}

/// The text the selections offer as the primary selection (what a middle
/// click pastes): the non-empty selections as ⌘C copies them; `None` with
/// only carets or past [`limits::PRIMARY_BYTES`] selected.
pub fn primary(text: &Rope, sels: &Selections) -> Option<String> {
	let bytes: usize = sels.iter().map(|s| s.range().len()).sum();
	(bytes > 0 && bytes <= limits::PRIMARY_BYTES).then(|| copied(text, sels))
}

/// ⌘X: deletes the selections; with only carets, their whole lines.
pub fn cut(cx: &Ctx<'_>) -> Outcome {
	if cx.sels.iter().any(|s| !s.is_empty()) {
		return delete(cx, false, Reach::Grapheme, &|at, _, _| at);
	}
	let text = cx.text;
	let mut b = ChangeSet::builder(text.len());
	let mut last = None;
	for sel in cx.sels {
		let line = text.byte_to_line(sel.head);
		if last == Some(line) {
			continue;
		}
		let r = text.line_range(line);
		let eol = text.line_end_len(line);
		// The last line takes the preceding break only if still available.
		let start = if eol == 0 && line > 0 && last != Some(line - 1) {
			text.line_range(line - 1).end
		} else {
			r.start
		};
		b.delete(start..r.end + eol);
		last = Some(line);
	}
	let changes = b.finish();
	let mut after = cx.sels.clone();
	after.transform(|sel| Selection::caret(changes.map(sel.head, Bias::Before)));
	cx.tx(changes, after, EditKind::Delete)
}

/// The save-time fixes `.editorconfig` asks for, as one undoable edit.
///
/// Applied before writing: `trim` deletes trailing blanks on
/// every line (`trim_trailing_whitespace`); `final_newline` makes the text
/// end with one line break (`Some(true)`, inserting `eol` when missing) or
/// with none (`Some(false)`, removing the trailing breaks)
/// (`insert_final_newline`). `None` when nothing changes; the selections
/// map through it.
pub fn prepare_save(
	text: &Rope,
	sels: &Selections,
	trim: bool,
	final_newline: Option<bool>,
	eol: &str,
	now: f64,
) -> Option<Transaction> {
	// Ranges to delete, ascending, touching ones merged by the builder.
	let mut cuts: SmallVec<[Range<usize>; 16]> = SmallVec::new();
	if trim {
		for (start, line) in text.lines_at(0) {
			let kept = line.trim_end_matches([' ', '\t']).len();
			if kept < line.len() {
				cuts.push(start + kept..start + line.len());
			}
		}
	}
	let len = text.len();
	let mut b = ChangeSet::builder(len);
	match final_newline {
		Some(true) => {
			for r in &cuts {
				b.delete(r.clone());
			}
			// Touching edits merge: a trimmed last line and the new break
			// become one replacement.
			if len > 0 && !matches!(text.chars_before(len).next(), Some('\n' | '\r')) {
				b.insert(len, eol.to_owned());
			}
		},
		Some(false) => {
			// Every break at the end goes (with blanks between them when
			// trimming).
			let mut start = len;
			for c in text.chars_before(len) {
				match c {
					'\n' | '\r' => start -= 1,
					' ' | '\t' if trim => start -= 1,
					_ => break,
				}
			}
			for r in cuts.iter().filter(|r| r.start < start) {
				b.delete(r.start..r.end.min(start));
			}
			b.delete(start..len);
		},
		None => {
			for r in &cuts {
				b.delete(r.clone());
			}
		},
	}
	let changes = b.finish();
	if changes.is_empty() {
		return None;
	}
	let after = sels.mapped(&changes);
	Some(Transaction { changes, before: sels.clone(), after, kind: EditKind::Replace, at_ms: now })
}

/// A replace-all change set (one undo group) as a transaction; the
/// selections map through it.
pub fn replace_all(cx: &Ctx<'_>, changes: ChangeSet) -> Outcome {
	let mut after = cx.sels.clone();
	after.map(&changes);
	cx.tx(changes, after, EditKind::Replace)
}

/// Drops the primary selection's text at byte `to`: moved, or copied with
/// `copy`, as one undo step.
///
/// The dropped text is selected after and the other selections go; a drop
/// on the selection itself (its ends included) does nothing.
pub fn drop_text(cx: &Ctx<'_>, to: usize, copy: bool) -> Outcome {
	let from = cx.sels.primary().range();
	let to = cx.outside(to);
	if from.is_empty() || (from.start..=from.end).contains(&to) {
		return Outcome::None;
	}
	let s = cx.text.text(from.clone()).into_owned();
	let n = s.len();
	let mut b = ChangeSet::builder(cx.text.len());
	let at = if to < from.start {
		b.insert(to, s);
		if !copy {
			b.delete(from);
		}
		to
	} else {
		if !copy {
			b.delete(from);
		}
		b.insert(to, s);
		if copy { to } else { to - n }
	};
	cx.tx(b.finish(), Selections::single(Selection::new(at, at + n)), EditKind::Paste)
}

#[cfg(test)]
mod tests {
	use stencil_textbuf::Builder;

	use super::*;

	/// Text with carets marked `|` and selections `[…]`.
	fn parse(marked: &str) -> (Rope, Selections) {
		let mut text = String::new();
		let mut sels = Vec::new();
		let mut open = None;
		for c in marked.chars() {
			match c {
				'|' => sels.push(Selection::caret(text.len())),
				'[' => open = Some(text.len()),
				']' => sels.push(Selection::new(open.take().unwrap_or(0), text.len())),
				c => text.push(c),
			}
		}
		let mut b = Builder::new();
		b.push(&text);
		(b.finish(), Selections::new(sels, 0))
	}

	/// The text with the selections marked back in.
	fn show(text: &Rope, sels: &Selections) -> String {
		let s = text.text(0..text.len()).into_owned();
		let mut marks: Vec<(usize, char)> = Vec::new();
		for sel in sels {
			if sel.is_empty() {
				marks.push((sel.head, '|'));
			} else {
				marks.push((sel.start(), '['));
				marks.push((sel.end(), ']'));
			}
		}
		marks.sort_by_key(|&(at, c)| (at, c != ']'));
		let mut out = String::new();
		let mut last = 0;
		for (at, c) in marks {
			out.push_str(&s[last..at]);
			out.push(c);
			last = at;
		}
		out.push_str(&s[last..]);
		out
	}

	fn run(marked: &str, op: impl Fn(&Ctx<'_>) -> Outcome) -> String {
		run_with(marked, None, None, op)
	}

	fn run_with(
		marked: &str,
		line_cmt: Option<&str>,
		tags: Option<Tags>,
		op: impl Fn(&Ctx<'_>) -> Outcome,
	) -> String {
		let (mut text, sels) = parse(marked);
		let quoted = |_: usize| false;
		let cx = Ctx {
			text: &text,
			sels: &sels,
			unit: "    ",
			tab: 4,
			eol: "\n",
			line_cmt,
			block: None,
			tags,
			quoted: &quoted,
			now: 0.0,
			atoms: None,
		};
		match op(&cx) {
			Outcome::Edit(tx) => {
				tx.changes.apply(&mut text);
				show(&text, &tx.after)
			},
			Outcome::Move(after) => show(&text, &after),
			Outcome::None => show(&text, &sels),
		}
	}

	#[test]
	fn brackets_auto_close_wrap_and_type_over() {
		assert_eq!(run("f|", |cx| insert(cx, "(")), "f(|)");
		assert_eq!(run("f(|)", |cx| insert(cx, ")")), "f()|");
		assert_eq!(run("[ab]", |cx| insert(cx, "{")), "{[ab]}");
		// Before a word: no pair.
		assert_eq!(run("|x", |cx| insert(cx, "(")), "(|x");
		// A quote after a word character is an apostrophe.
		assert_eq!(run("don|", |cx| insert(cx, "'")), "don'|");
		assert_eq!(run("say |", |cx| insert(cx, "\"")), "say \"|\"");
		// Multi-caret typing.
		assert_eq!(run("a| b| c|", |cx| insert(cx, "x")), "ax| bx| cx|");
	}

	#[test]
	fn typed_tags_close_around_every_caret() {
		let html = |m: &str, s: &str| run_with(m, None, Some(Tags::Html), |cx| insert(cx, s));
		// `>` closes after the caret; `/` after `<` completes before it.
		assert_eq!(html("<div| <b|", ">"), "<div>|</div> <b>|</b>");
		assert_eq!(html("<p>x<|", "/"), "<p>x</p>|");
		assert_eq!(html("<p>x<|</p> <b>y<|</b>", "/"), "<p>x</p>| <b>y</b>|");
		// Without tags, or replacing a selection, `>` is just typed.
		assert_eq!(run("<div|", |cx| insert(cx, ">")), "<div>|");
		assert_eq!(html("<div[ x]", ">"), "<div>|");
	}

	#[test]
	fn overwrite_replaces_graphemes_up_to_the_line_end() {
		assert_eq!(run("a|bc", |cx| overwrite(cx, "x")), "ax|c");
		assert_eq!(run("a|bc", |cx| overwrite(cx, "xy")), "axy|");
		// At the line's end it inserts; the next line stays put.
		assert_eq!(run("ab|\ncd", |cx| overwrite(cx, "x")), "abx|\ncd");
		assert_eq!(run("a|b\ncd", |cx| overwrite(cx, "xyz")), "axyz|\ncd");
		assert_eq!(run("a|b\r\ncd", |cx| overwrite(cx, "xy")), "axy|\r\ncd");
		assert_eq!(run("ab|", |cx| overwrite(cx, "x")), "abx|");
		// A grapheme cluster is typed over whole.
		assert_eq!(run("|e\u{301}f", |cx| overwrite(cx, "x")), "x|f");
		// Openers don't pair; closers don't skip.
		assert_eq!(run("|ab", |cx| overwrite(cx, "(")), "(|b");
		// A selection is replaced like typing.
		assert_eq!(run("[ab]c", |cx| overwrite(cx, "x")), "x|c");
		// Every caret.
		assert_eq!(run("|ab |cd", |cx| overwrite(cx, "x")), "x|b x|d");
	}

	#[test]
	fn no_pairs_inside_strings_or_comments() {
		let (text, sels) = parse("\"ab|\"");
		let quoted = |at: usize| (1..4).contains(&at);
		let cx = Ctx {
			text:     &text,
			sels:     &sels,
			unit:     "    ",
			tab:      4,
			eol:      "\n",
			line_cmt: None,
			block:    None,
			tags:     None,
			quoted:   &quoted,
			now:      0.0,
			atoms:    None,
		};
		let Outcome::Edit(tx) = insert(&cx, "(") else {
			panic!("an edit");
		};
		let mut t = text.clone();
		tx.changes.apply(&mut t);
		assert_eq!(show(&t, &tx.after), "\"ab(|\"");
	}

	fn grapheme(text: &Rope) -> impl Fn(usize, bool, Reach) -> usize + '_ {
		move |at, fwd, _| {
			if fwd {
				text.chars_at(at).next().map_or(at, |c| at + c.len_utf8())
			} else {
				text
					.chars_before(at)
					.next()
					.map_or(at, |c| at - c.len_utf8())
			}
		}
	}

	#[test]
	fn backspace_takes_empty_pairs_and_merges_neighboring_carets() {
		let (text, _) = parse("f(|)");
		assert_eq!(run("f(|)", |cx| delete(cx, false, Reach::Grapheme, &grapheme(&text))), "f|");
		let (text, _) = parse("ab|c|");
		assert_eq!(run("ab|c|", |cx| delete(cx, false, Reach::Grapheme, &grapheme(&text))), "a|");
	}

	#[test]
	fn backspace_in_leading_spaces_goes_to_the_previous_indent_stop() {
		let bs = |m: &str| {
			let (text, _) = parse(m);
			run(m, |cx| delete(cx, false, Reach::Grapheme, &grapheme(&text)))
		};
		assert_eq!(bs("        |x"), "    |x");
		assert_eq!(bs("      |x"), "    |x");
		assert_eq!(bs("    |x"), "|x");
		assert_eq!(bs(" |x"), "|x");
		assert_eq!(bs("|x"), "|x");
		// Spaces after a tab stop at it; a tab goes alone.
		assert_eq!(bs("\t  |x"), "\t|x");
		assert_eq!(bs("  \t|x"), "  |x");
		// Past the leading blanks: one grapheme.
		assert_eq!(bs("    ab  |"), "    ab |");
		assert_eq!(bs("    a|  b"), "    |  b");
		// Every caret.
		assert_eq!(bs("        |a\n      |b"), "    |a\n    |b");
	}

	#[test]
	fn closer_on_a_blank_line_takes_its_openers_indentation() {
		let close = |m: &str, c: &str| run(m, |cx| insert(cx, c));
		assert_eq!(close("fn f() {\n    x\n    |", "}"), "fn f() {\n    x\n}|");
		assert_eq!(close("{\n    (\n        a\n        |", ")"), "{\n    (\n        a\n    )|");
		assert_eq!(close("    {\n|", "}"), "    {\n    }|", "column 0 indents");
		assert_eq!(close("{\n  {}\n  |", "}"), "{\n  {}\n}|", "inner pairs are skipped");
		// One undo step, every caret.
		assert_eq!(close("{\n    |\n    |", "}"), "{\n}|\n}|");
		// Text before the caret, no opener, another kind: typed as is.
		assert_eq!(close("{\n    x|", "}"), "{\n    x}|");
		assert_eq!(close("    |", "}"), "    }|");
		assert_eq!(close("{\n    |", ")"), "{\n    )|");
		// Typing over an auto-closed closer still moves past it.
		assert_eq!(close("{\n    |}", "}"), "{\n    }|");
		let (text, sels) = parse("{\n    |");
		let quoted = |_: usize| true;
		let cx = Ctx {
			text:     &text,
			sels:     &sels,
			unit:     "    ",
			tab:      4,
			eol:      "\n",
			line_cmt: None,
			block:    None,
			tags:     None,
			quoted:   &quoted,
			now:      0.0,
			atoms:    None,
		};
		let Outcome::Edit(tx) = insert(&cx, "}") else {
			panic!("an edit");
		};
		let mut t = text.clone();
		tx.changes.apply(&mut t);
		assert_eq!(show(&t, &tx.after), "{\n    }|", "inside a string or comment: as typed");
	}

	#[test]
	fn subword_deletes_reach_the_hump() {
		let sub = |m: &str, forward: bool| {
			let (text, _) = parse(m);
			run(m, |cx| {
				delete(cx, forward, Reach::Subword, &|at, fwd, _| {
					if fwd {
						stencil_textbuf::segment::subword_right(&text, at)
					} else {
						stencil_textbuf::segment::subword_left(&text, at)
					}
				})
			})
		};
		assert_eq!(sub("parseHttp|Server", false), "parse|Server");
		assert_eq!(sub("parse|HttpServer", true), "parse|Server");
		assert_eq!(sub("snake_case|", false), "snake_|");
	}

	#[test]
	fn enter_keeps_indentation_and_splits_braces() {
		assert_eq!(run("    let x|", newline), "    let x\n    |");
		assert_eq!(run("fn f() {|}", newline), "fn f() {\n    |\n}");
		assert_eq!(run("  if x:|", newline), "  if x:\n      |");
	}

	#[test]
	fn tab_indents_carets_to_the_unit_and_lines_of_selections() {
		assert_eq!(run("ab|", |cx| indent(cx, false)), "ab  |");
		assert_eq!(run("ab|", |cx| indent(&Ctx { unit: "", ..*cx }, false)), "ab |");
		assert_eq!(run("[a\nb]\nc", |cx| indent(cx, false)), "    [a\n    b]\nc");
		assert_eq!(run("      |x", |cx| indent(cx, true)), "  |x");
		// A selection ending at a line's start leaves that line alone.
		assert_eq!(run("[a\n]b", |cx| indent(cx, false)), "    [a\n]b");
	}

	#[test]
	fn moving_lines_keeps_carets_and_selections_with_mixed_line_endings() {
		let up = |cx: &Ctx<'_>| move_lines(&Ctx { eol: "\r\n", ..*cx }, false);
		assert_eq!(run("a\n|b\r\né", up), "|b\r\na\r\né");
		assert_eq!(run("a\n|b\r\n中\r\n|d", up), "|b\r\na\r\n|d\r\n中");
		assert_eq!(run("|a\r\nb\n中|\nd", |cx| move_lines(cx, true)), "b\n|a\nd\n中|");
		assert_eq!(run("[a\r\n]b\nc", |cx| move_lines(cx, true)), "b\n[a\n]c");
	}

	#[test]
	fn lines_move_and_duplicate_with_their_selections() {
		assert_eq!(run("a\nb|\nc", |cx| move_lines(cx, false)), "b|\na\nc");
		assert_eq!(run("a|\nb\nc", |cx| move_lines(cx, true)), "b\na|\nc");
		assert_eq!(run("a|\nb", |cx| move_lines(cx, false)), "a|\nb");
		assert_eq!(run("a\nb|", |cx| move_lines(cx, true)), "a\nb|");
		// Onto the last, empty line: the selection's end stays in the text.
		assert_eq!(run("[\n]", |cx| move_lines(cx, true)), "\n|");
		assert_eq!(run("a|b\nc", |cx| duplicate_lines(cx, true)), "ab\na|b\nc");
		assert_eq!(run("a|b\nc", |cx| duplicate_lines(cx, false)), "a|b\nab\nc");
	}

	#[test]
	fn comments_toggle_at_the_block_indent() {
		let with = |m: &str| run_with(m, Some("//"), None, toggle_comment);
		// The selection stays on the text; the tokens go before it.
		assert_eq!(with("  [a\n    b]"), "  // [a\n  //   b]");
		assert_eq!(with("  // a|\n"), "  a|\n");
		// Mixed lines comment all; blank lines stay blank.
		assert_eq!(with("[// a\n\nb]"), "// [// a\n\n// b]");
		assert_eq!(run("a|", toggle_comment), "a|");
	}

	fn block_comment(marked: &str, tokens: (&str, &str)) -> String {
		run(marked, |cx| toggle_comment(&Ctx { block: Some(tokens), ..*cx }))
	}

	#[test]
	fn empty_block_comments_remove_padding_once() {
		assert_eq!(block_comment("|/* */", ("/*", "*/")), "|");
		assert_eq!(block_comment("  <!-- |-->  ", ("<!--", "-->")), "  |  ");
		assert_eq!(block_comment("|/**/", ("/*", "*/")), "|");
		assert_eq!(block_comment("/* |  */", ("/*", "*/")), "| ");
	}

	#[test]
	fn block_comments_toggle_overlapping_targets_once() {
		let css = |m: &str| block_comment(m, ("/*", "*/"));
		assert_eq!(css("|a |b"), "/* |a |b */");
		assert_eq!(css("/* |a |b */"), "|a |b");
		assert_eq!(css("  [a] |b"), "  /* [a] |b */");
		assert_eq!(css("[a][b]"), "/* [a] *//* [b] */");
	}

	#[test]
	fn paste_distributes_one_line_per_caret() {
		assert_eq!(run("a|\nb|\nc|", |cx| paste(cx, "1\n2\n3\n")), "a1|\nb2|\nc3|");
		assert_eq!(run("a|\nb|", |cx| paste(cx, "x\ny\nz")), "ax\ny\nz|\nbx\ny\nz|");
		assert_eq!(run("|", |cx| paste(cx, "a\r\nb")), "a\nb|");
	}

	#[test]
	fn copy_and_cut_without_selection_take_whole_lines() {
		let (text, sels) = parse("a|\nb\nc|");
		assert_eq!(copied(&text, &sels), "a\nc\n");
		assert_eq!(run("a\nb|\nc", cut), "a\n|c");
		assert_eq!(run("a\nb|", cut), "a|");
		let (text, sels) = parse("|foo\n|bar");
		assert_eq!(copied(&text, &sels), "foo\nbar\n");
		assert_eq!(run("|foo\n|bar", cut), "|");
		assert_eq!(run("keep\r\n|foo\r\n|bar", cut), "keep\r\n|");
	}

	#[test]
	fn primary_selection_skips_carets_and_huge_selections() {
		let (text, sels) = parse("[ab]|c [d]");
		assert_eq!(primary(&text, &sels).as_deref(), Some("ab\nd"));
		let (text, sels) = parse("a|\nb|");
		assert_eq!(primary(&text, &sels), None, "carets offer nothing");
		let mut b = Builder::new();
		b.push(&"x".repeat(limits::PRIMARY_BYTES + 1));
		let huge = b.finish();
		let all = Selections::single(Selection::new(0, huge.len()));
		assert_eq!(primary(&huge, &all), None);
		let cap = Selections::single(Selection::new(1, huge.len()));
		assert_eq!(primary(&huge, &cap).map(|s| s.len()), Some(limits::PRIMARY_BYTES));
	}

	#[test]
	fn dropped_text_moves_or_copies_as_one_edit() {
		assert_eq!(run("[ab]cd", |cx| drop_text(cx, 4, false)), "cd[ab]");
		assert_eq!(run("ab[cd]", |cx| drop_text(cx, 0, false)), "[cd]ab");
		assert_eq!(run("[ab]cd", |cx| drop_text(cx, 3, true)), "abc[ab]d");
		assert_eq!(run("ab[cd]", |cx| drop_text(cx, 1, true)), "a[cd]bcd");
		// On the selection, its ends included: nothing.
		for to in 1..=3 {
			assert_eq!(run("a[bc]d", |cx| drop_text(cx, to, false)), "a[bc]d");
		}
		// The primary selection moves; the others go.
		assert_eq!(run("[ab] x[y]", |cx| drop_text(cx, 3, false)), " [ab]xy");
	}

	/// ⌃K's reach: the line's end, at the end its break.
	fn line_end(text: &Rope) -> impl Fn(usize, bool, Reach) -> usize + '_ {
		move |at, _, _| {
			let line = text.byte_to_line(at);
			let end = text.line_range(line).end;
			if at == end {
				end + text.line_end_len(line)
			} else {
				end
			}
		}
	}

	#[test]
	fn kill_keeps_one_piece_per_caret_and_presses_append() {
		let killed = std::cell::RefCell::new(SmallVec::<[String; 1]>::new());
		let kill_in = |m: &str| {
			let (text, _) = parse(m);
			run(m, |cx| {
				let (outcome, pieces) = kill(cx, &line_end(&text));
				*killed.borrow_mut() = pieces;
				outcome
			})
		};
		assert_eq!(kill_in("a|bc\nd|e\nf"), "a|\nd|\nf");
		assert_eq!(killed.borrow().as_slice(), ["bc", "e"]);
		// At the line's end: the line break.
		assert_eq!(kill_in("ab|\r\ncd"), "ab|cd");
		assert_eq!(killed.borrow().as_slice(), ["\r\n"]);
		// A selection kills itself.
		assert_eq!(kill_in("a[bc]d"), "a|d");
		assert_eq!(killed.borrow().as_slice(), ["bc"]);
		// Following presses add to each caret's piece; another caret count
		// makes one piece of everything, in order.
		let first: SmallVec<[String; 1]> = smallvec::smallvec!["bc".into(), "e".into()];
		let more: SmallVec<[String; 1]> = smallvec::smallvec!["\n".into(), "\n".into()];
		assert_eq!(append_kill(first.clone(), more).as_slice(), ["bc\n", "e\n"]);
		let one: SmallVec<[String; 1]> = smallvec::smallvec!["x".into()];
		assert_eq!(append_kill(first, one).as_slice(), ["bc\nex"]);
	}

	#[test]
	fn yank_distributes_pieces_over_as_many_carets() {
		let pieces = |p: &[&str]| p.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
		let two = pieces(&["1", "2\r\n"]);
		assert_eq!(run("x|\ny|", |cx| yank(cx, &two)), "x1|\ny2\n|");
		// Other counts: everything at every caret.
		assert_eq!(run("x|", |cx| yank(cx, &two)), "x1\n2\n|");
		assert_eq!(run("[ab]c", |cx| yank(cx, &pieces(&["z"]))), "z|c");
		assert_eq!(run("a|", |cx| yank(cx, &[])), "a|", "an empty buffer yanks nothing");
	}

	#[test]
	fn join_lines_leaves_one_space_where_each_break_was() {
		assert_eq!(run("a|\n    b", join_lines), "a| b");
		assert_eq!(run("a  |\n\t b c", join_lines), "a| b c");
		// None before a closer or a blank line.
		assert_eq!(run("foo(|\n)", join_lines), "foo(|)");
		assert_eq!(run("x|\n\ny", join_lines), "x|\ny");
		// A selection joins every line it touches; the caret goes to the
		// last join.
		assert_eq!(run("[a\n  b\n  c]", join_lines), "a b| c");
		assert_eq!(run("[a\n\nb]", join_lines), "a| b");
		assert_eq!(run("[a\n]b\nc", join_lines), "a| b\nc", "a selection ending at a line's start");
		// Every caret, one undo step; the last line has nothing to join.
		assert_eq!(run("a|\nb\nc|\nd", join_lines), "a| b\nc| d");
		assert_eq!(run("a\nb|", join_lines), "a\nb|");
	}

	#[test]
	fn open_line_indents_like_enter_without_splitting() {
		let below = |m: &str| run(m, |cx| open_line(cx, false));
		let above = |m: &str| run(m, |cx| open_line(cx, true));
		assert_eq!(below("    let| x"), "    let x\n    |");
		assert_eq!(below("i|f x {\n}"), "if x {\n    |\n}");
		assert_eq!(below("a|b|"), "ab\n|", "carets on one line share it");
		assert_eq!(above("fn f() {\n    x|\n}"), "fn f() {\n    |\n    x\n}");
		assert_eq!(above("{\n}|"), "{\n    |\n}", "a level more above a closer");
		assert_eq!(above("|a\nb|"), "|\na\n|\nb");
	}
}
