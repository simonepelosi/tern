//! Find and replace over a rope: literal search across leaf seams,
//! line-by-line regex, whole-word filtering, streaming and cancellation.
//!
//! Literal, case-sensitive patterns run `memchr::memmem` over each leaf in
//! place; a match crossing a leaf seam is found in a small window of
//! `len - 1` bytes on either side, gathered into a reused buffer. Case-
//! insensitive literals run the same scheme with an escaped `(?i)` regex
//! (Unicode simple case folding, so a match may be longer than the pattern;
//! the seam window covers four bytes per pattern char). Regexes run
//! `regex` per line with the whole line as context (`^`, `$`, `\b`
//! and look-around see the line), so a pattern that names a line break is
//! rejected ([`SearchError::Multiline`]); empty matches are skipped.
//!
//! Matches are the greedy, leftmost, non-overlapping sequence a single scan
//! from the start would find. Whole-word matching keeps a match only when
//! both edges are word boundaries in the [`segment`](crate::segment) sense;
//! a rejected match resumes one char later.
//!
//! [`Matcher::find_all`] streams results in batches of [`BATCH`] up to a cap
//! (the UI's is [`MAX_MATCHES`]) and polls a cancel flag at least every 64
//! leaves or 256 lines, so a cancel lands within well under 10 ms.

use std::{
	borrow::Cow,
	fmt,
	ops::Range,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use memchr::memmem;
use regex::{Regex, RegexBuilder, bytes};

use crate::{
	change::ChangeSet,
	rope::{Cursor, Lines, Rope},
	segment::is_word_char,
};

/// Matches per streamed batch.
pub const BATCH: usize = 1000;

/// The UI's cap on marked matches.
pub const MAX_MATCHES: usize = 100_000;

/// Leaves between cancel polls.
const POLL_LEAVES: usize = 64;

/// Lines between cancel polls.
const POLL_LINES: usize = 256;

/// What to look for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Query {
	/// The text or regex.
	pub pattern: String,
	/// Match case exactly.
	pub case:    bool,
	/// Whole words only.
	pub word:    bool,
	/// `pattern` is a regex.
	pub regex:   bool,
	/// Only inside this byte range (find in selection).
	pub within:  Option<Range<usize>>,
}

/// Why a query cannot run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchError {
	/// The regex names a line break (`\n`, `\r`); matching runs per line.
	Multiline,
	/// The regex does not compile.
	Regex(String),
}

impl fmt::Display for SearchError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Multiline => f.write_str(&stencil_i18n::tr!("search.multiline")),
			Self::Regex(e) => f.write_str(e),
		}
	}
}

impl std::error::Error for SearchError {}

/// How a [`Matcher::find_all`] run ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
	/// Matches reported.
	pub count:    usize,
	/// Stopped at the cap (there may be more).
	pub capped:   bool,
	/// Stopped by the cancel flag.
	pub canceled: bool,
}

/// The engine behind a matcher.
#[derive(Clone, Debug)]
#[cfg_attr(
	target_arch = "x86_64",
	expect(
		clippy::large_enum_variant,
		reason = "memchr's AVX2 finder; one engine per compiled query, not worth a box"
	)
)]
enum Engine {
	/// Empty pattern: nothing matches.
	Empty,
	/// Exact bytes.
	Literal(memmem::Finder<'static>),
	/// A case-folded literal; matches are at most `max_len` bytes.
	Folded {
		/// The escaped `(?i)` pattern.
		re:      bytes::Regex,
		/// Longest possible match.
		max_len: usize,
	},
	/// A regex, run per line. Not `bytes`, where `(?-u)` could match part of a
	/// char.
	Regex(Regex),
}

/// A compiled [`Query`].
#[derive(Clone, Debug)]
pub struct Matcher {
	/// The engine.
	engine: Engine,
	/// Whole words only.
	word:   bool,
	/// Search range limit.
	within: Option<Range<usize>>,
}

/// Whether a regex pattern names a line break.
fn names_break(pattern: &str) -> bool {
	let mut chars = pattern.chars();
	while let Some(c) = chars.next() {
		match c {
			'\n' | '\r' => return true,
			'\\' if matches!(chars.next(), Some('n' | 'r')) => return true,
			_ => {},
		}
	}
	false
}

impl Matcher {
	/// Compiles `query`.
	///
	/// # Errors
	///
	/// [`SearchError::Multiline`] or [`SearchError::Regex`].
	pub fn new(query: &Query) -> Result<Self, SearchError> {
		let p = query.pattern.as_str();
		let engine = if p.is_empty() {
			Engine::Empty
		} else if query.regex {
			if names_break(p) {
				return Err(SearchError::Multiline);
			}
			let re = RegexBuilder::new(p)
				.case_insensitive(!query.case)
				.build()
				.map_err(|e| SearchError::Regex(e.to_string()))?;
			Engine::Regex(re)
		} else if query.case || !p.chars().any(|c| c.is_lowercase() || c.is_uppercase()) {
			Engine::Literal(memmem::Finder::new(p.as_bytes()).into_owned())
		} else {
			let re = bytes::RegexBuilder::new(&regex::escape(p))
				.case_insensitive(true)
				.build()
				.map_err(|e| SearchError::Regex(e.to_string()))?;
			Engine::Folded { re, max_len: p.chars().count() * 4 }
		};
		Ok(Self { engine, word: query.word, within: query.within.clone() })
	}

	/// Longest possible match of a chunked engine.
	fn max_len(&self) -> usize {
		match &self.engine {
			Engine::Literal(f) => f.needle().len(),
			Engine::Folded { max_len, .. } => *max_len,
			Engine::Empty | Engine::Regex(_) => 0,
		}
	}

	/// The first match in `hay` starting at or after `from` (chunked
	/// engines).
	fn find_bytes(&self, hay: &[u8], from: usize) -> Option<Range<usize>> {
		match &self.engine {
			Engine::Literal(f) => f
				.find(&hay[from..])
				.map(|at| from + at..from + at + f.needle().len()),
			Engine::Folded { re, .. } => re.find_at(hay, from).map(|m| m.range()),
			Engine::Empty | Engine::Regex(_) => None,
		}
	}

	/// The search range clamped to `text`.
	fn range(&self, text: &Rope) -> Range<usize> {
		let len = text.len();
		self
			.within
			.clone()
			.map_or(0..len, |r| r.start.min(len)..r.end.min(len))
	}

	/// Matches inside `range` (clamped to the query's `within`), in order.
	#[must_use]
	pub fn matches<'a>(&'a self, text: &'a Rope, range: Range<usize>) -> Matches<'a> {
		self.matches_polled(text, range, None)
	}

	/// [`Matcher::matches`] that stops when `cancel` is set.
	fn matches_polled<'a>(
		&'a self,
		text: &'a Rope,
		range: Range<usize>,
		cancel: Option<&'a AtomicBool>,
	) -> Matches<'a> {
		let limit = self.range(text);
		let from = text.floor_char(range.start.max(limit.start));
		let bound = range.end.min(limit.end);
		let state = match &self.engine {
			Engine::Empty => State::Done,
			_ if from >= bound => State::Done,
			Engine::Regex(_) => {
				let line = text.byte_to_line(from);
				State::Lines { lines: text.lines_at(line), cur: None }
			},
			_ => State::Chunks { cursor: text.cursor(from), buf: Vec::new() },
		};
		Matches { m: self, text, from, bound, cancel, canceled: false, state }
	}

	/// Streams every match (in order) to `on_batch` in batches of
	/// [`BATCH`], stopping after `cap` matches or when `cancel` is set.
	pub fn find_all(
		&self,
		text: &Rope,
		cap: usize,
		cancel: &AtomicBool,
		mut on_batch: impl FnMut(&[Range<usize>]),
	) -> Found {
		let _search = tracing::trace_span!("search", bytes = text.len(), cap).entered();
		let mut found = Found::default();
		let mut batch = Vec::with_capacity(BATCH);
		let mut it = self.matches_polled(text, 0..text.len(), Some(cancel));
		while found.count < cap {
			let Some(m) = it.next() else { break };
			batch.push(m);
			found.count += 1;
			if batch.len() == BATCH {
				on_batch(&batch);
				batch.clear();
			}
		}
		if !batch.is_empty() {
			on_batch(&batch);
		}
		found.capped = found.count == cap && it.next().is_some();
		found.canceled = it.canceled;
		found
	}

	/// The next match: forward, the first starting at or after `from`;
	/// backward, the last ending at or before `from`. Wraps around the
	/// search range once.
	#[must_use]
	pub fn find_next(&self, text: &Rope, from: usize, backwards: bool) -> Option<Range<usize>> {
		let r = self.range(text);
		if backwards {
			self
				.find_before(text, from.min(r.end))
				.or_else(|| self.find_before(text, r.end))
		} else {
			self
				.matches(text, from..r.end)
				.next()
				.or_else(|| self.matches(text, r.clone()).next())
		}
	}

	/// The last match ending at or before `at`.
	fn find_before(&self, text: &Rope, at: usize) -> Option<Range<usize>> {
		let lo = self.range(text).start;
		if let Engine::Regex(_) = self.engine {
			let first = text.byte_to_line(lo);
			// A regex matches inside one line, and the lines after this step's
			// line had no match in the steps before it, so each step reads
			// its own line only.
			let mut end = at;
			for line in (first..=text.byte_to_line(at)).rev() {
				let start = text.line_to_byte(line).max(lo);
				if let Some(m) = self.matches(text, start..end).last() {
					return Some(m);
				}
				if start <= lo {
					break;
				}
				end = start;
			}
			return None;
		}
		// Windows growing backwards; each scan is forward.
		let mut window = 64 << 10;
		loop {
			let start = text.floor_char(at.saturating_sub(window).max(lo));
			if let Some(m) = self.matches(text, start..at).last() {
				return Some(m);
			}
			if start <= lo {
				return None;
			}
			window *= 4;
		}
	}

	/// Appends the replacement for match `m` to `out`: the template as is
	/// for literal queries; for regexes the template with `$1`, `${name}`
	/// expanded from the match re-run on its line (so anchors and
	/// look-around see the same context).
	pub fn expand(&self, text: &Rope, m: Range<usize>, template: &str, out: &mut String) {
		let Engine::Regex(re) = &self.engine else {
			out.push_str(template);
			return;
		};
		let line = text.byte_to_line(m.start);
		let start = text.line_to_byte(line);
		let hay = text.line(line);
		let caps = re.captures_at(&hay, m.start - start);
		let Some(caps) = caps.filter(|c| {
			c.get(0)
				.is_some_and(|g| g.range() == (m.start - start..m.end - start))
		}) else {
			out.push_str(template);
			return;
		};
		caps.expand(template, out);
	}

	/// One change replacing every match with `template` (one undo group);
	/// `None` when canceled. Literal replacements share one `Arc<str>`.
	#[must_use]
	pub fn replace_all(
		&self,
		text: &Rope,
		template: &str,
		cancel: &AtomicBool,
	) -> Option<ChangeSet> {
		let expands = matches!(self.engine, Engine::Regex(_)) && template.contains('$');
		let shared: Arc<str> = Arc::from(template);
		let mut b = ChangeSet::builder(text.len());
		let mut it = self.matches_polled(text, 0..text.len(), Some(cancel));
		let mut scratch = String::new();
		for m in it.by_ref() {
			if expands {
				scratch.clear();
				self.expand(text, m.clone(), template, &mut scratch);
				b.replace(m, scratch.as_str());
			} else {
				b.replace(m, shared.clone());
			}
		}
		(!it.canceled).then(|| b.finish())
	}
}

/// Compiles `query` and streams its matches, see [`Matcher::find_all`].
///
/// # Errors
///
/// As [`Matcher::new`].
pub fn find_all(
	text: &Rope,
	query: &Query,
	cap: usize,
	cancel: &AtomicBool,
	on_batch: impl FnMut(&[Range<usize>]),
) -> Result<Found, SearchError> {
	Ok(Matcher::new(query)?.find_all(text, cap, cancel, on_batch))
}

/// Compiles `query` and finds the next match, see [`Matcher::find_next`].
///
/// # Errors
///
/// As [`Matcher::new`].
pub fn find_next(
	text: &Rope,
	query: &Query,
	from: usize,
	backwards: bool,
) -> Result<Option<Range<usize>>, SearchError> {
	Ok(Matcher::new(query)?.find_next(text, from, backwards))
}

/// Scan state of [`Matches`].
enum State<'a> {
	/// Chunked engines: on the leaf holding `from`, with a seam buffer.
	Chunks {
		/// The leaf walk.
		cursor: Cursor<'a>,
		/// Bytes around a seam.
		buf:    Vec<u8>,
	},
	/// Regex: line by line.
	Lines {
		/// The line walk.
		lines: Lines<'a>,
		/// The current line.
		cur:   Option<(usize, Cow<'a, str>)>,
	},
	/// Nothing more.
	Done,
}

/// Matches in order, see [`Matcher::matches`].
pub struct Matches<'a> {
	/// The matcher.
	m:        &'a Matcher,
	/// The text.
	text:     &'a Rope,
	/// Next match starts at or after this.
	from:     usize,
	/// Matches end at or before this.
	bound:    usize,
	/// Stop flag.
	cancel:   Option<&'a AtomicBool>,
	/// Stopped by `cancel`.
	canceled: bool,
	/// Scan state.
	state:    State<'a>,
}

impl Matches<'_> {
	/// Whether `cancel` is set (recording it).
	fn poll(&mut self) -> bool {
		if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
			self.canceled = true;
		}
		self.canceled
	}

	/// The next raw match (before the word filter).
	fn raw(&mut self) -> Option<Range<usize>> {
		match self.state {
			State::Chunks { .. } => self.next_chunked(),
			State::Lines { .. } => self.next_line_match(),
			State::Done => None,
		}
	}

	/// Chunked engines: the leftmost match at or after `from`.
	fn next_chunked(&mut self) -> Option<Range<usize>> {
		let (m, text, len) = (self.m, self.text, self.text.len());
		let max_len = m.max_len();
		let mut leaves = 0usize;
		loop {
			let State::Chunks { cursor, buf } = &mut self.state else {
				unreachable!("chunked")
			};
			let chunk = cursor.chunk();
			let off = cursor.offset();
			let leaf_end = off + chunk.len();
			if self.from >= self.bound {
				return None;
			}
			if self.from >= leaf_end && leaf_end < len {
				cursor.next_leaf();
				continue;
			}
			let interior = m
				.find_bytes(chunk.as_bytes(), self.from - off)
				.map(|r| r.start + off..r.end + off);
			let has_next = leaf_end < len && leaf_end < self.bound;
			let seam = if has_next
				&& interior
					.as_ref()
					.is_none_or(|i| i.start + max_len > leaf_end)
			{
				seam_match(m, text, buf, self.from, leaf_end)
			} else {
				None
			};
			let best = match (interior, seam) {
				(Some(i), Some(s)) => Some(if s.start < i.start { s } else { i }),
				(i, s) => i.or(s),
			};
			if let Some(found) = best {
				return (found.end <= self.bound).then_some(found);
			}
			if !has_next {
				return None;
			}
			cursor.next_leaf();
			self.from = self.from.max(cursor.offset());
			leaves += 1;
			if leaves.is_multiple_of(POLL_LEAVES) && self.poll() {
				return None;
			}
		}
	}

	/// Regex: the leftmost non-empty match at or after `from`, line by line.
	fn next_line_match(&mut self) -> Option<Range<usize>> {
		let Engine::Regex(re) = &self.m.engine else {
			unreachable!("regex")
		};
		let mut lines = 0usize;
		loop {
			if self.from >= self.bound {
				return None;
			}
			let State::Lines { lines: walk, cur } = &mut self.state else {
				unreachable!("lines")
			};
			if cur.as_ref().is_none_or(|(ls, t)| ls + t.len() < self.from) {
				*cur = walk.next();
				if cur.is_none() {
					return None;
				}
				let poll = lines.is_multiple_of(POLL_LINES);
				lines += 1;
				if poll && self.poll() {
					return None;
				}
				continue;
			}
			let (ls, line) = cur.as_ref().expect("a line");
			let ls = *ls;
			if ls >= self.bound {
				return None;
			}
			let hay: &str = line;
			let mut at = self.from.saturating_sub(ls);
			let found = loop {
				match re.find_at(hay, at) {
					Some(m) if m.is_empty() => {
						if m.start() >= hay.len() {
							break None;
						}
						at = m.start() + line[m.start()..].chars().next().map_or(1, char::len_utf8);
					},
					other => break other.map(|m| ls + m.start()..ls + m.end()),
				}
			};
			match found {
				Some(r) => return (r.end <= self.bound).then_some(r),
				None => self.from = ls + hay.len() + 1,
			}
		}
	}

	/// Whether match `m` has word boundaries at both edges.
	fn whole_word(&self, m: &Range<usize>) -> bool {
		let t = self.text;
		let edge = |out: Option<char>, inside: Option<char>| {
			!(out.is_some_and(is_word_char) && inside.is_some_and(is_word_char))
		};
		edge(t.chars_before(m.start).next(), t.chars_at(m.start).next())
			&& edge(t.chars_at(m.end).next(), t.chars_before(m.end).next())
	}
}

/// A match crossing seam `p` (starting at or after `from`), found in the
/// bytes within `max_len - 1` of it.
fn seam_match(
	m: &Matcher,
	text: &Rope,
	buf: &mut Vec<u8>,
	from: usize,
	p: usize,
) -> Option<Range<usize>> {
	let reach = m.max_len().checked_sub(1).filter(|&r| r > 0)?;
	// Matches start on char boundaries at or after `from`.
	let base = text.ceil_char(p.saturating_sub(reach).max(from));
	if base >= p {
		return None;
	}
	let end = text.ceil_char((p + reach).min(text.len()));
	buf.clear();
	for chunk in text.chunks_in(base..end) {
		buf.extend_from_slice(chunk.as_bytes());
	}
	let mut at = 0;
	while let Some(r) = m.find_bytes(buf, at) {
		let (s, e) = (base + r.start, base + r.end);
		if s >= p {
			return None;
		}
		if e > p {
			return Some(s..e);
		}
		at = r.start + 1;
		while at < buf.len() && buf[at] & 0xc0 == 0x80 {
			at += 1;
		}
	}
	None
}

impl Iterator for Matches<'_> {
	type Item = Range<usize>;

	fn next(&mut self) -> Option<Range<usize>> {
		loop {
			let Some(m) = self.raw() else {
				self.state = State::Done;
				return None;
			};
			if self.m.word && !self.whole_word(&m) {
				self.from = m.start + self.text.chars_at(m.start).next().map_or(1, char::len_utf8);
				continue;
			}
			self.from = m.end;
			return Some(m);
		}
	}
}

#[cfg(test)]
mod tests;
