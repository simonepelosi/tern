//! Card metadata read from a card's text: tags, a due date and the inline
//! spans (text, code, links) left to show.

use std::{collections::HashMap, fmt::Write as _};

use crate::Date;

/// What a card's text holds: the spans to show, its tags and due date.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
	/// The text without its tag and due date tokens, whitespace collapsed.
	pub spans: Vec<Span>,
	/// Its `#tags` without the `#`, first spelling of each once, in order.
	pub tags:  Vec<String>,
	/// Its due date: `📅 YYYY-MM-DD`, `@{YYYY-MM-DD}` or `due:YYYY-MM-DD`.
	pub due:   Option<Date>,
}

/// A piece of a card's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Span {
	/// Plain text, emphasis markers (`**`, `__`) dropped.
	Text(String),
	/// A code span's content.
	Code(String),
	/// A Markdown link.
	Link {
		/// The link text.
		text: String,
		/// The destination.
		url:  String,
	},
}

impl Meta {
	/// Replaces supplied tag and due fields, preserving other text and inline
	/// Markdown.
	pub fn replace(text: &str, tags: Option<&[String]>, due: Option<Option<Date>>) -> String {
		if tags.is_none() && due.is_none() {
			return text.to_string();
		}
		let mut out = String::with_capacity(text.len());
		let mut scan = Scan::default();
		let mut i = 0;
		while i < text.len() {
			if let Some((_, end)) = scan.inline(text, i) {
				out.push_str(&text[i..end]);
				i = end;
				continue;
			}
			if text.as_bytes()[i] == b'`' {
				let len = ticks(&text[i..]);
				out.push_str(&text[i..i + len]);
				i += len;
				continue;
			}
			if (i == 0
				|| text[..i]
					.chars()
					.next_back()
					.is_some_and(char::is_whitespace))
				&& let Some(after) = token(&text[i..], &mut Self::default())
			{
				let tag = text[i..].starts_with('#');
				let end = text.len() - after.len();
				if (tag && tags.is_some()) || (!tag && due.is_some()) {
					i = end;
					continue;
				}
			}
			let c = text[i..].chars().next().expect("character boundary");
			out.push(c);
			i += c.len_utf8();
		}
		out.truncate(out.trim_end().len());
		if let Some(tags) = tags {
			for tag in tags {
				if !out.is_empty() {
					out.push(' ');
				}
				out.push('#');
				out.push_str(tag);
			}
		}
		if let Some(Some(due)) = due {
			if !out.is_empty() {
				out.push(' ');
			}
			let _ = write!(out, "due:{due}");
		}
		out
	}
}

/// Reads a card's text.
pub fn parse(text: &str) -> Meta {
	let mut meta = Meta::default();
	let bytes = text.as_bytes();
	let mut scan = Scan::default();
	let mut plain = 0;
	let mut i = 0;
	while i < bytes.len() {
		if let Some((inline, end)) = scan.inline(text, i) {
			words(text, plain, i, &mut meta);
			meta.spans.push(match inline {
				Inline::Code(code) => Span::Code(code.to_owned()),
				Inline::Link { label, url } => {
					Span::Link { text: unemphasize(label), url: url.to_owned() }
				},
			});
			i = end;
			plain = end;
		} else if bytes[i] == b'`' {
			// An unmatched run is literal as a whole: a shorter run inside it
			// opens nothing either.
			i += ticks(&text[i..]);
		} else {
			i += 1;
		}
	}
	words(text, plain, text.len(), &mut meta);
	tidy(&mut meta.spans);
	meta
}

/// Inline text borrowed until the caller decides whether to render it.
enum Inline<'a> {
	Code(&'a str),
	Link { label: &'a str, url: &'a str },
}

/// The length of the backtick run starting `text`.
fn ticks(text: &str) -> usize {
	text.bytes().take_while(|&b| b == b'`').count()
}

/// Lookahead shared by successive inline candidates in one left-to-right scan.
#[derive(Default)]
struct Scan {
	/// Last position per distinct run width, not per byte of the widest run.
	last:      HashMap<usize, usize>,
	/// A code span search reached the end of the text.
	exhausted: bool,
	/// A link destination search found no more closing parentheses.
	no_close:  bool,
}

impl Scan {
	/// The inline opening at `start` and the byte after it.
	fn inline<'a>(&mut self, text: &'a str, start: usize) -> Option<(Inline<'a>, usize)> {
		match text.as_bytes()[start] {
			b'`' => self.code(text, start),
			b'[' if !self.no_close => self.link(text, start),
			_ => None,
		}
	}

	fn code<'a>(&mut self, text: &'a str, start: usize) -> Option<(Inline<'a>, usize)> {
		let run = ticks(&text[start..]);
		// Successful searches consume everything they scan. After the first
		// failure, only search when another run of this width is known to exist.
		if self.exhausted && self.last.get(&run).is_none_or(|&at| at <= start) {
			return None;
		}
		let from = start + run;
		let mut i = from;
		while let Some(found) = text[i..].find('`') {
			let at = i + found;
			let len = ticks(&text[at..]);
			if len == run {
				let mut code = &text[from..at];
				if code.len() > 1
					&& code.starts_with(' ')
					&& code.ends_with(' ')
					&& !code.trim().is_empty()
				{
					code = &code[1..code.len() - 1];
				}
				return Some((Inline::Code(code), at + len));
			}
			if !self.exhausted {
				self.last.insert(len, at);
			}
			i = at + len;
		}
		self.exhausted = true;
		None
	}

	fn link<'a>(&mut self, text: &'a str, start: usize) -> Option<(Inline<'a>, usize)> {
		// Labels can't nest. Stop at the next opener instead of searching
		// the same suffix for a closing bracket from both.
		let close = start + 1 + text[start + 1..].find(['[', ']'])?;
		let rest = text[close..].strip_prefix("](")?;
		let Some(end) = rest.find(')') else {
			self.no_close = true;
			return None;
		};
		let url = rest[..end].split_whitespace().next()?;
		let label = &text[start + 1..close];
		Some((Inline::Link { label, url }, close + 2 + end + 1))
	}
}

/// Reads the plain text `text[start..end]`: tags and due dates come out,
/// the rest becomes a text span.
fn words(text: &str, start: usize, end: usize, meta: &mut Meta) {
	let mut rest = &text[start..end];
	let mut out = String::with_capacity(rest.len());
	let mut at_word = text[..start]
		.chars()
		.next_back()
		.is_none_or(char::is_whitespace);
	while let Some(c) = rest.chars().next() {
		if at_word && let Some(after) = token(rest, meta) {
			rest = after;
			at_word = false;
			continue;
		}
		if rest.starts_with("**") || rest.starts_with("__") {
			rest = &rest[2..];
			continue;
		}
		out.push(c);
		rest = &rest[c.len_utf8()..];
		at_word = c.is_whitespace();
	}
	if !out.is_empty() {
		meta.spans.push(Span::Text(out));
	}
}

/// Takes a tag or due date token off the start of `rest`, returning what
/// follows it.
fn token<'a>(rest: &'a str, meta: &mut Meta) -> Option<&'a str> {
	if let Some(tag) = rest.strip_prefix('#') {
		let len: usize = tag
			.chars()
			.take_while(|&c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/'))
			.map(char::len_utf8)
			.sum();
		let name = &tag[..len];
		if !name.chars().any(|c| !c.is_ascii_digit()) {
			return None;
		}
		if !meta.tags.iter().any(|t| t == name) {
			meta.tags.push(name.to_string());
		}
		return Some(&tag[len..]);
	}
	let (date, after) = if let Some(after) = rest.strip_prefix('📅') {
		let after = after.trim_start_matches(' ');
		after.split_at_checked(10)?
	} else if let Some(after) = rest.strip_prefix("@{") {
		let (date, after) = after.split_at_checked(10)?;
		(date, after.strip_prefix('}')?)
	} else if let Some((key, after)) = rest.split_at_checked(4)
		&& key.eq_ignore_ascii_case("due:")
	{
		after.split_at_checked(10)?
	} else {
		return None;
	};
	let date = Date::parse(date)?;
	meta.due.get_or_insert(date);
	Some(after)
}

/// `text` without `**` and `__` emphasis markers.
fn unemphasize(text: &str) -> String {
	text.replace("**", "").replace("__", "")
}

/// Merges adjacent text spans, collapses their whitespace and trims the
/// ends of the whole.
fn tidy(spans: &mut Vec<Span>) {
	let mut out: Vec<Span> = Vec::with_capacity(spans.len());
	for span in spans.drain(..) {
		match (out.last_mut(), span) {
			(Some(Span::Text(prev)), Span::Text(text)) => prev.push_str(&text),
			(_, span) => out.push(span),
		}
	}
	for span in &mut out {
		if let Span::Text(text) = span {
			*text = collapse(text);
		}
	}
	if let Some(Span::Text(text)) = out.first_mut() {
		*text = text.trim_start().to_string();
	}
	if let Some(Span::Text(text)) = out.last_mut() {
		text.truncate(text.trim_end().len());
	}
	out.retain(|span| !matches!(span, Span::Text(text) if text.is_empty()));
	*spans = out;
}

/// `text` with each run of whitespace made one space.
fn collapse(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut space = false;
	for c in text.chars() {
		if c.is_whitespace() {
			if !space {
				out.push(' ');
			}
			space = true;
		} else {
			out.push(c);
			space = false;
		}
	}
	out
}
