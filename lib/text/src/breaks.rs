//! CSS white-space processing and UAX #14 break opportunities.

use std::borrow::Cow;

use unicode_linebreak::BreakOpportunity;

use crate::{
	fonts::TextTransform,
	hidden::{self, HiddenText},
	layout::WhiteSpace,
};

/// Line break opportunity after a grapheme cluster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Break {
	/// No break allowed.
	#[default]
	None,
	/// Soft wrap opportunity.
	Allowed,
	/// Forced break.
	Mandatory,
}

/// Whether `ch` is CSS document white space collapsed by `white-space: normal`.
const fn collapsible(ch: char) -> bool {
	matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

/// Whether `ch` continues a word for `text-transform: capitalize` (letters,
/// digits, combining marks and in-word apostrophes, like ICU word breaking of
/// `don't`).
fn continues_word(ch: char) -> bool {
	ch.is_alphanumeric()
		|| matches!(ch, '\'' | '\u{2019}' | '_')
		|| matches!(ch as u32, 0x300..=0x36f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff)
}

/// Appends `ch` (from source byte `at`) to `out` with `text-transform`
/// applied, mapping every output byte back to `at`.
fn push(out: &mut String, map: &mut Vec<u32>, at: usize, ch: char, transform: TextTransform) {
	let before = out.len();
	match transform {
		TextTransform::None => out.push(ch),
		TextTransform::Uppercase => out.extend(ch.to_uppercase()),
		TextTransform::Lowercase => out.extend(ch.to_lowercase()),
		TextTransform::Capitalize => {
			// Titlecase is uppercase for every letter except a few digraphs.
			let word_start = out
				.chars()
				.next_back()
				.is_none_or(|prev| !continues_word(prev));
			if word_start && ch.is_alphabetic() {
				out.extend(ch.to_uppercase());
			} else {
				out.push(ch);
			}
		},
	}
	map.extend(std::iter::repeat_n(at as u32, out.len() - before));
}

/// Appends a span to the paragraph, borrowing unchanged text until a second
/// span contributes. Only transformed or marked spans need a source-byte map;
/// returns the start of this span's entries in `map` when present.
pub fn process<'a>(
	text: &'a str,
	mode: WhiteSpace,
	transform: TextTransform,
	hidden: HiddenText,
	out: &mut Cow<'a, str>,
	map: &mut Vec<u32>,
	prev_space: &mut bool,
) -> Option<usize> {
	if text.is_empty() {
		return None;
	}
	let collapse = matches!(mode, WhiteSpace::Normal | WhiteSpace::NoWrap);
	let unchanged = || {
		if !collapse {
			return !text.contains('\r');
		}
		let mut space = *prev_space;
		for byte in text.bytes() {
			if matches!(byte, b'\r' | b'\n' | b'\t' | 0x0c) || (space && byte == b' ') {
				return false;
			}
			space = byte == b' ';
		}
		true
	};
	let marks = hidden != HiddenText::Normal && text.contains(hidden::is_hidden);
	if transform == TextTransform::None && !marks && unchanged() {
		*prev_space = collapse && text.ends_with(' ');
		if out.is_empty() {
			*out = Cow::Borrowed(text);
		} else {
			out.to_mut().push_str(text);
		}
		return None;
	}
	let start = map.len();
	let out = out.to_mut();
	let put = |out: &mut String, map: &mut Vec<u32>, at: usize, ch: char| {
		if marks && hidden::is_hidden(ch) {
			let before = out.len();
			hidden::push(out, ch, &text[at + ch.len_utf8()..], hidden);
			map.extend(std::iter::repeat_n(at as u32, out.len() - before));
		} else {
			push(out, map, at, ch, transform);
		}
	};
	out.reserve(text.len());
	map.reserve(text.len());
	match mode {
		WhiteSpace::Normal | WhiteSpace::NoWrap => {
			for (at, ch) in text.char_indices() {
				// A form feed collapses, but where hidden text shows it is a
				// marker.
				if collapsible(ch) && !(marks && hidden::is_hidden(ch)) {
					if !*prev_space {
						out.push(' ');
						map.push(at as u32);
						*prev_space = true;
					}
				} else {
					put(out, map, at, ch);
					*prev_space = false;
				}
			}
		},
		WhiteSpace::Pre | WhiteSpace::PreWrap => {
			let mut chars = text.char_indices().peekable();
			while let Some((at, ch)) = chars.next() {
				let ch = match ch {
					'\r' if chars.peek().is_some_and(|&(_, next)| next == '\n') => continue,
					'\r' => '\n',
					ch => ch,
				};
				put(out, map, at, ch);
			}
			*prev_space = false;
		},
	}
	Some(start)
}

/// The BK, CR, LF and NL classes of UAX #14.
pub const FORCED: [char; 7] = ['\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'];

/// Calls `mark(byte_offset, break)` for every break opportunity before the
/// end of `text` (the break is *before* `byte_offset`), following Blink's
/// `LazyLineBreakIterator` for `word-break: normal`: a break after every run
/// of spaces, Blink's fast pair table for Latin-1 (with its ASCII tailoring,
/// e.g. no break after `/` or before `/`), and UAX #14 (ICU's role) for the
/// rest. Where Blink's table breaks around hyphens against UAX #14, UAX #14
/// wins: never before a `-` (LB21), nor after a word-initial `-` before a
/// letter (`LB20a`), nor between `-` and a digit unless the hyphen follows an
/// alphanumeric (LB25's minus sign, with Blink's `ABCD-1234` tailoring).
pub fn opportunities(text: &str, mut mark: impl FnMut(usize, Break)) {
	let mut uax = unicode_linebreak::linebreaks(text).peekable();
	let (mut last, mut last_last) = (None::<char>, None::<char>);
	for (at, ch) in text.char_indices() {
		if let Some(prev) = last {
			// The Latin pair rules usually decide on their own. Advance the
			// Unicode iterator only when a pair actually needs its context.
			let brk = pair_break(last_last, prev, ch, || {
				while let Some((pos, opportunity)) = uax.next_if(|&(pos, _)| pos <= at) {
					if pos == at {
						return match opportunity {
							BreakOpportunity::Mandatory => Break::Mandatory,
							BreakOpportunity::Allowed => Break::Allowed,
						};
					}
				}
				Break::None
			});
			if brk != Break::None {
				mark(at, brk);
			}
		}
		last_last = last;
		last = Some(ch);
	}
}

/// Blink's breakable spaces (`LazyLineBreakIterator::IsBreakableSpace`).
const fn breakable_space(ch: char) -> bool {
	matches!(ch, ' ' | '\t' | '\n')
}

/// Break opportunity between `last` and `ch` (`last_last` before them) given
/// the UAX #14 result `uax` at that position.
fn pair_break(last_last: Option<char>, last: char, ch: char, uax: impl FnOnce() -> Break) -> Break {
	if FORCED.contains(&last) {
		return uax();
	}
	// `BreakSpaceType::kAfterSpaceRun`.
	if breakable_space(ch) {
		return Break::None;
	}
	if breakable_space(last) {
		return Break::Allowed;
	}
	// `ShouldBreakFast`.
	let (a, b) = (u32::from(last), u32::from(ch));
	if a < 0x21 || b < 0x21 {
		return Break::None;
	}
	// UAX #14 LB21 (`× HY`): never before a hyphen-minus, so `--x`, `a--b`
	// and `x-` keep their hyphens with what precedes them (Blink's table
	// breaks between two of them: `var(-` / `-out)`).
	if ch == '-' {
		return Break::None;
	}
	if last == '-' {
		// LB20a: nor after a word-initial hyphen before a letter (`-x`).
		if last_last.is_none_or(breakable_space) && ch.is_alphabetic() {
			return Break::None;
		}
		if b > 0x7f {
			return uax();
		}
		if ch.is_ascii_digit() {
			// A minus sign unless it follows an alphanumeric ('ABCD-1234').
			return if last_last.is_some_and(|c| c.is_ascii_alphanumeric()) {
				Break::Allowed
			} else {
				Break::None
			};
		}
	}
	if a <= 0xff && b <= 0xff {
		let can = if a <= 0x7f && b <= 0x7f {
			ascii_pair(last, ch)
		} else {
			isolated_pair(last, ch)
		};
		return if can { Break::Allowed } else { Break::None };
	}
	uax()
}

/// Blink's `LineBreakData::FillAscii` table for printable ASCII pairs: breaks
/// before opening brackets and after `-` / `?`, never before closing
/// punctuation or after letters, digits and a few symbols.
const fn ascii_pair(a: char, b: char) -> bool {
	if matches!(
		a,
		'$' | '\'' | '(' | '/' | '0'..='9' | '<' | '@' | 'A'..='Z' | '[' | '^'..='`' | 'a'..='z' | '{' | '\x7f'
	) {
		return false;
	}
	if matches!(b, '!' | ')' | ',' | '.' | '/' | ':' | ';' | '?' | ']' | '}') {
		return false;
	}
	if a == '?' && matches!(b, '"' | '\'') {
		return false;
	}
	if a == '-' && (b == '$' || b.is_ascii_digit()) {
		return false;
	}
	matches!(b, '(' | '<' | '[' | '{') || matches!(a, '-' | '?')
}

/// Latin-1 pairs outside printable ASCII: the UAX #14 result for the two
/// characters alone (Blink precomputes ICU on isolated pairs).
fn isolated_pair(a: char, b: char) -> bool {
	let mut buf = [0u8; 2 * char::MAX_LEN_UTF8];
	let first = a.encode_utf8(&mut buf).len();
	let second = b.encode_utf8(&mut buf[first..]).len();
	let Ok(pair) = std::str::from_utf8(&buf[..first + second]) else {
		return false;
	};
	unicode_linebreak::linebreaks(pair).any(|(pos, _)| pos == first)
}

#[cfg(test)]
mod tests {
	use super::{Break, opportunities};

	/// Byte offsets `text` may break before.
	fn breaks(text: &str) -> Vec<usize> {
		let mut at = Vec::new();
		opportunities(text, |offset, brk| {
			if brk == Break::Allowed {
				at.push(offset);
			}
		});
		at
	}

	#[test]
	fn hyphens_follow_uax14() {
		// LB21: never before a hyphen; a break may follow the last one.
		assert_eq!(breaks("var(--ease-out)"), [6, 11]);
		assert_eq!(breaks("a--b"), [3]);
		assert_eq!(breaks("x-"), Vec::<usize>::new());
		// LB20a: a word-initial hyphen stays with its word.
		assert_eq!(breaks("-x"), Vec::<usize>::new());
		assert_eq!(breaks("a -x"), [2]);
		// LB25: a minus sign stays with its number; Blink breaks
		// `ABCD-1234` after the hyphen.
		assert_eq!(breaks("-1"), Vec::<usize>::new());
		assert_eq!(breaks("a -1"), [2]);
		assert_eq!(breaks("ABCD-1234"), [5]);
		// Spaces still break; a break may follow `--` (only a single
		// word-initial hyphen glues to its letter).
		assert_eq!(breaks("--a --b"), [2, 4, 6]);
	}
}
