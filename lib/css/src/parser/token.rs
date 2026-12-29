//! CSS Syntax Level 3 tokenizer, fast IEEE-754 number parser, and SIMD-assisted
//! iterative balanced scanners (`xutf::UnitSet` / `xutf::find`).

use std::{
	borrow::{Borrow, Cow},
	fmt,
	ops::Deref,
};

use xutf::{UnitSet, Utf8};

/// A token string that borrows `&'i str` directly when unescaped and owns a
/// `String` only when CSS escape decoding or U+0000 replacement occurred.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CowStr<'i>(Cow<'i, str>);

impl<'i> CowStr<'i> {
	/// Borrows a slice of the source input without allocation.
	#[inline]
	pub const fn borrowed(s: &'i str) -> Self {
		Self(Cow::Borrowed(s))
	}

	/// Wraps an owned unescaped string without an extra `Arc` allocation.
	#[inline]
	pub const fn owned(s: String) -> Self {
		Self(Cow::Owned(s))
	}

	/// The underlying string slice.
	#[inline]
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Converts into an owned `String`, reusing the buffer if already owned.
	#[inline]
	pub fn into_owned(self) -> String {
		self.0.into_owned()
	}
}

impl Deref for CowStr<'_> {
	type Target = str;

	#[inline]
	fn deref(&self) -> &str {
		&self.0
	}
}

impl AsRef<str> for CowStr<'_> {
	#[inline]
	fn as_ref(&self) -> &str {
		&self.0
	}
}

impl Borrow<str> for CowStr<'_> {
	#[inline]
	fn borrow(&self) -> &str {
		&self.0
	}
}

impl fmt::Display for CowStr<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl fmt::Debug for CowStr<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Debug::fmt(self.as_str(), f)
	}
}

impl<'i> From<&'i str> for CowStr<'i> {
	#[inline]
	fn from(s: &'i str) -> Self {
		Self::borrowed(s)
	}
}

impl From<String> for CowStr<'_> {
	#[inline]
	fn from(s: String) -> Self {
		Self::owned(s)
	}
}

impl<'i> From<Cow<'i, str>> for CowStr<'i> {
	#[inline]
	fn from(c: Cow<'i, str>) -> Self {
		Self(c)
	}
}

impl PartialEq<str> for CowStr<'_> {
	#[inline]
	fn eq(&self, other: &str) -> bool {
		self.as_str() == other
	}
}

impl PartialEq<&str> for CowStr<'_> {
	#[inline]
	fn eq(&self, other: &&str) -> bool {
		self.as_str() == *other
	}
}

/// A CSS Syntax Level 3 token.
#[derive(Clone, Debug, PartialEq)]
pub enum Token<'i> {
	/// An identifier (`foo`, `--var`).
	Ident(CowStr<'i>),
	/// An `@`-keyword (`@media`).
	AtKeyword(CowStr<'i>),
	/// A `#` hash token whose payload does not start an identifier (`#000`).
	Hash(CowStr<'i>),
	/// A `#` hash token whose payload starts an identifier (`#fff`, `#id`).
	IDHash(CowStr<'i>),
	/// A single- or double-quoted string (`"a"`, `'b'`).
	QuotedString(CowStr<'i>),
	/// An unquoted `url(…)` token.
	UnquotedUrl(CowStr<'i>),
	/// A single-character delimiter not otherwise classified.
	Delim(char),
	/// A numeric literal (`1`, `-0.5`, `+2e3`).
	Number {
		/// Whether an explicit `+` or `-` sign appeared.
		has_sign:  bool,
		/// Value as `f32`.
		value:     f32,
		/// Clamped `i32` value when the token was an integer (no `.` or
		/// exponent).
		int_value: Option<i32>,
	},
	/// A percentage (`50%` → `unit_value = 0.5`).
	Percentage {
		/// Whether an explicit `+` or `-` sign appeared.
		has_sign:   bool,
		/// Value divided by `100.0` in `f64`, then rounded to `f32`.
		unit_value: f32,
		/// Clamped `i32` value before `%` when an integer.
		int_value:  Option<i32>,
	},
	/// A number followed by a unit identifier (`12px`, `2n-1`).
	Dimension {
		/// Whether an explicit `+` or `-` sign appeared.
		has_sign:  bool,
		/// Numeric value as `f32`.
		value:     f32,
		/// Clamped `i32` value when an integer.
		int_value: Option<i32>,
		/// Unit identifier.
		unit:      CowStr<'i>,
	},
	/// One or more CSS whitespace characters.
	WhiteSpace(&'i str),
	/// A `/* … */` comment's inner text.
	Comment(&'i str),
	/// `:`
	Colon,
	/// `;`
	Semicolon,
	/// `,`
	Comma,
	/// `~=`
	IncludeMatch,
	/// `|=`
	DashMatch,
	/// `^=`
	PrefixMatch,
	/// `$=`
	SuffixMatch,
	/// `*=`
	SubstringMatch,
	/// `<!--`
	CDO,
	/// `-->`
	CDC,
	/// A function opening (`rgb(`, `var(`).
	Function(CowStr<'i>),
	/// `(`
	ParenthesisBlock,
	/// `[`
	SquareBracketBlock,
	/// `{`
	CurlyBracketBlock,
	/// A malformed unquoted `url(…)`.
	BadUrl(CowStr<'i>),
	/// A string terminated by an unescaped newline.
	BadString(CowStr<'i>),
	/// `)`
	CloseParenthesis,
	/// `]`
	CloseSquareBracket,
	/// `}`
	CloseCurlyBracket,
}

impl Token<'_> {
	/// Serializes this token to CSS syntax.
	pub fn to_css(&self, dest: &mut impl fmt::Write) -> fmt::Result {
		use super::escape::{serialize_identifier, serialize_name, serialize_string};
		match self {
			Self::Ident(s) => serialize_identifier(s, dest),
			Self::AtKeyword(s) => {
				dest.write_str("@")?;
				serialize_identifier(s, dest)
			},
			Self::Hash(s) => {
				dest.write_str("#")?;
				serialize_name(s, dest)
			},
			Self::IDHash(s) => {
				dest.write_str("#")?;
				serialize_identifier(s, dest)
			},
			Self::QuotedString(s) => serialize_string(s, dest),
			Self::UnquotedUrl(s) => {
				dest.write_str("url(")?;
				serialize_string(s, dest)?;
				dest.write_str(")")
			},
			Self::Delim(c) => dest.write_char(*c),
			Self::Number { value, int_value, .. } => match int_value {
				Some(iv) => write!(dest, "{iv}"),
				None => write!(dest, "{value}"),
			},
			Self::Percentage { unit_value, int_value, .. } => match int_value {
				Some(iv) => write!(dest, "{iv}%"),
				None => write!(dest, "{}%", f64::from(*unit_value) * 100.0),
			},
			Self::Dimension { value, int_value, unit, .. } => {
				match int_value {
					Some(iv) => write!(dest, "{iv}")?,
					None => write!(dest, "{value}")?,
				}
				// Disambiguate scientific notation when unit starts with `e`/`E` +
				// digit or `-digit`.
				if unit.starts_with(['e', 'E'])
					&& (matches!(unit.as_bytes().get(1), Some(b'0'..=b'9'))
						|| (unit.as_bytes().get(1) == Some(&b'-')
							&& unit.as_bytes().get(2).is_some_and(u8::is_ascii_digit)))
				{
					dest.write_str("\\65 ")?;
					serialize_name(&unit[1..], dest)
				} else {
					serialize_identifier(unit, dest)
				}
			},
			Self::WhiteSpace(s) => dest.write_str(s),
			Self::Comment(s) => write!(dest, "/*{s}*/"),
			Self::Colon => dest.write_str(":"),
			Self::Semicolon => dest.write_str(";"),
			Self::Comma => dest.write_str(","),
			Self::IncludeMatch => dest.write_str("~="),
			Self::DashMatch => dest.write_str("|="),
			Self::PrefixMatch => dest.write_str("^="),
			Self::SuffixMatch => dest.write_str("$="),
			Self::SubstringMatch => dest.write_str("*="),
			Self::CDO => dest.write_str("<!--"),
			Self::CDC => dest.write_str("-->"),
			Self::Function(s) => {
				serialize_identifier(s, dest)?;
				dest.write_str("(")
			},
			Self::ParenthesisBlock => dest.write_str("("),
			Self::SquareBracketBlock => dest.write_str("["),
			Self::CurlyBracketBlock => dest.write_str("{"),
			Self::BadUrl(s) => write!(dest, "url({s})"),
			Self::BadString(s) => writeln!(dest, "\"{s}"),
			Self::CloseParenthesis => dest.write_str(")"),
			Self::CloseSquareBracket => dest.write_str("]"),
			Self::CloseCurlyBracket => dest.write_str("}"),
		}
	}

	/// Serializes this token to an owned CSS string.
	#[must_use]
	pub fn to_css_string(&self) -> String {
		let mut out = String::new();
		let _ = self.to_css(&mut out);
		out
	}

	/// Static token-kind label for allocation-free `BasicParseError`.
	#[inline]
	#[must_use]
	pub const fn kind_name(&self) -> &'static str {
		match self {
			Self::Ident(_) => "identifier",
			Self::AtKeyword(_) => "at-keyword",
			Self::Hash(_) | Self::IDHash(_) => "hash",
			Self::QuotedString(_) => "string",
			Self::UnquotedUrl(_) => "url",
			Self::Delim(_) => "delimiter",
			Self::Number { .. } => "number",
			Self::Percentage { .. } => "percentage",
			Self::Dimension { .. } => "dimension",
			Self::WhiteSpace(_) => "whitespace",
			Self::Comment(_) => "comment",
			Self::Colon => "':'",
			Self::Semicolon => "';'",
			Self::Comma => "','",
			Self::IncludeMatch => "'~='",
			Self::DashMatch => "'|='",
			Self::PrefixMatch => "'^='",
			Self::SuffixMatch => "'$='",
			Self::SubstringMatch => "'*='",
			Self::CDO => "'<!--'",
			Self::CDC => "'-->'",
			Self::Function(_) => "function",
			Self::ParenthesisBlock => "'('",
			Self::SquareBracketBlock => "'['",
			Self::CurlyBracketBlock => "'{'",
			Self::BadUrl(_) => "bad url",
			Self::BadString(_) => "bad string",
			Self::CloseParenthesis => "')'",
			Self::CloseSquareBracket => "']'",
			Self::CloseCurlyBracket => "'}'",
		}
	}
}

/// Byte class bitflags for fast ASCII/UTF-8 classification.
const CC_WS: u8 = 1 << 0;
const CC_DIGIT: u8 = 1 << 1;
const CC_IDENT_START: u8 = 1 << 2;
const CC_IDENT_CONT: u8 = 1 << 3;
const CC_NEWLINE: u8 = 1 << 4;

const CHAR_CLASS: [u8; 256] = const {
	let mut t = [0u8; 256];
	let mut b = 0usize;
	while b < 256 {
		let c = b as u8;
		let mut flags = 0u8;
		if matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
			flags |= CC_WS;
		}
		if matches!(c, b'\n' | b'\r' | 0x0c) {
			flags |= CC_NEWLINE;
		}
		if c.is_ascii_digit() {
			flags |= CC_DIGIT | CC_IDENT_CONT;
		}
		if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
			flags |= CC_IDENT_START | CC_IDENT_CONT;
		}
		if c == b'-' {
			flags |= CC_IDENT_CONT;
		}
		t[b] = flags;
		b += 1;
	}
	t
};

/// `xutf::UnitSet` for CSS whitespace (` `, `\t`, `\n`, `\r`, `\x0c`).
pub const CSS_WS: UnitSet = UnitSet::new(b" \t\n\r\x0c");
/// `xutf::UnitSet` for double-quoted string stop bytes.
const DQ_STOP: UnitSet = UnitSet::new(b"\"\\\n\r\x0c\0");
/// `xutf::UnitSet` for single-quoted string stop bytes.
const SQ_STOP: UnitSet = UnitSet::new(b"'\\\n\r\x0c\0");
/// `xutf::UnitSet` for balanced-scanner structural bytes.
const SCAN_SPECIAL_SET: UnitSet = UnitSet::new(b"\"'/\\([{}]);,!");

/// 256-byte table mirroring [`SCAN_SPECIAL_SET`] for short (<16 byte) prefixes
/// so 4–12 byte declarations don't pay SIMD setup before hitting `;`.
const SCAN_SPECIAL_BYTE: [u8; 256] = const {
	let mut t = [0u8; 256];
	t[b'"' as usize] = 1;
	t[b'\'' as usize] = 1;
	t[b'/' as usize] = 1;
	t[b'\\' as usize] = 1;
	t[b'(' as usize] = 1;
	t[b'[' as usize] = 1;
	t[b'{' as usize] = 1;
	t[b')' as usize] = 1;
	t[b']' as usize] = 1;
	t[b'}' as usize] = 1;
	t[b';' as usize] = 1;
	t[b',' as usize] = 1;
	t[b'!' as usize] = 1;
	t
};

/// Hybrid scanner: checks the first 16 bytes inline, then hands longer runs
/// to `xutf::UnitSet`'s 64-byte SIMD kernel.
#[inline(always)]
fn find_scan_special(bytes: &[u8], start: usize) -> Option<usize> {
	let len = bytes.len();
	let probe_end = (start + 16).min(len);
	let mut i = start;
	while i < probe_end {
		if SCAN_SPECIAL_BYTE[bytes[i] as usize] != 0 {
			return Some(i);
		}
		i += 1;
	}
	if i >= len {
		return None;
	}
	SCAN_SPECIAL_SET
		.find::<Utf8>(&bytes[i..])
		.map(|rel| i + rel)
}

/// Hybrid string-stop scanner: checks the first 16 bytes inline, then uses
/// `xutf::UnitSet` SIMD for long strings.
#[inline(always)]
fn find_string_stop(bytes: &[u8], start: usize, quote: u8) -> Option<usize> {
	let len = bytes.len();
	let probe_end = (start + 16).min(len);
	let mut i = start;
	while i < probe_end {
		let b = bytes[i];
		if b == quote || b == b'\\' || b == 0 || is_newline(b) {
			return Some(i);
		}
		i += 1;
	}
	if i >= len {
		return None;
	}
	let stop_set = if quote == b'"' { &DQ_STOP } else { &SQ_STOP };
	stop_set.find::<Utf8>(&bytes[i..]).map(|rel| i + rel)
}

#[inline(always)]
pub const fn is_ws(b: u8) -> bool {
	(CHAR_CLASS[b as usize] & CC_WS) != 0
}

#[inline(always)]
pub const fn is_newline(b: u8) -> bool {
	(CHAR_CLASS[b as usize] & CC_NEWLINE) != 0
}

#[inline(always)]
pub const fn is_digit(b: u8) -> bool {
	(CHAR_CLASS[b as usize] & CC_DIGIT) != 0
}

#[inline(always)]
pub const fn is_ident_start(b: u8) -> bool {
	(CHAR_CLASS[b as usize] & CC_IDENT_START) != 0
}

#[inline(always)]
pub const fn is_ident_cont(b: u8) -> bool {
	(CHAR_CLASS[b as usize] & CC_IDENT_CONT) != 0
}

#[inline(always)]
const fn hex_val(b: u8) -> Option<u32> {
	match b {
		b'0'..=b'9' => Some((b - b'0') as u32),
		b'a'..=b'f' => Some((b - b'a' + 10) as u32),
		b'A'..=b'F' => Some((b - b'A' + 10) as u32),
		_ => None,
	}
}

/// Skips CSS whitespace bytes starting at `*pos`.
#[inline]
pub const fn skip_ws(bytes: &[u8], pos: &mut usize) {
	let mut i = *pos;
	let len = bytes.len();
	while i < len && is_ws(bytes[i]) {
		i += 1;
	}
	*pos = i;
}

/// Skips CSS comments (`/* … */`) starting at `*pos` without skipping
/// whitespace.
#[inline]
pub fn skip_comments(bytes: &[u8], pos: &mut usize) {
	let mut i = *pos;
	let len = bytes.len();
	while i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
		i = skip_comment_body(bytes, i + 2);
	}
	*pos = i;
}

/// Skips CSS whitespace and `/* … */` comments starting at `*pos`.
#[inline]
pub fn skip_ws_and_comments(bytes: &[u8], pos: &mut usize) {
	let mut i = *pos;
	let len = bytes.len();
	loop {
		while i < len && is_ws(bytes[i]) {
			i += 1;
		}
		if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
			i = skip_comment_body(bytes, i + 2);
			continue;
		}
		*pos = i;
		return;
	}
}

/// Given `i` right after `/*`, returns the byte index right after `*/` (or EOF)
/// using `xutf::find`'s SIMD matcher.
#[inline]
pub fn skip_comment_body(bytes: &[u8], i: usize) -> usize {
	match xutf::find::<Utf8>(&bytes[i..], b"*/") {
		Some(rel) => i + rel + 2,
		None => bytes.len(),
	}
}

/// CSS Syntax Level 3 §4.3.8: whether `bytes[pos..]` starts a valid escape.
#[inline]
pub fn is_valid_escape(bytes: &[u8], pos: usize) -> bool {
	if bytes.get(pos) != Some(&b'\\') {
		return false;
	}
	match bytes.get(pos + 1) {
		Some(&next) => !is_newline(next),
		None => true,
	}
}

/// CSS Syntax Level 3 §4.3.9: whether `bytes[pos..]` starts an identifier
/// sequence.
#[inline]
pub fn starts_ident(bytes: &[u8], pos: usize) -> bool {
	let Some(&b0) = bytes.get(pos) else {
		return false;
	};
	if is_ident_start(b0) || b0 == 0 {
		return true;
	}
	match b0 {
		b'-' => match bytes.get(pos + 1) {
			Some(&b1) => {
				is_ident_start(b1) || b1 == b'-' || b1 == 0 || is_valid_escape(bytes, pos + 1)
			},
			None => false,
		},
		b'\\' => is_valid_escape(bytes, pos),
		_ => false,
	}
}

/// CSS Syntax Level 3 §4.3.10: whether `bytes[pos..]` starts a number.
#[inline]
pub fn starts_number(bytes: &[u8], pos: usize) -> bool {
	let Some(&b0) = bytes.get(pos) else {
		return false;
	};
	if is_digit(b0) {
		return true;
	}
	match b0 {
		b'.' => bytes.get(pos + 1).is_some_and(|&b| is_digit(b)),
		b'+' | b'-' => match bytes.get(pos + 1) {
			Some(&b1) if is_digit(b1) => true,
			Some(&b'.') => bytes.get(pos + 2).is_some_and(|&b| is_digit(b)),
			_ => false,
		},
		_ => false,
	}
}

/// Consumes an escape sequence after the leading `\` (CSS Syntax Level 3
/// §4.3.7).
pub fn consume_escape(src: &str, bytes: &[u8], pos: &mut usize) -> char {
	let mut i = *pos;
	let Some(&first) = bytes.get(i) else {
		return '\u{FFFD}';
	};
	if let Some(mut val) = hex_val(first) {
		i += 1;
		let end = (i + 5).min(bytes.len());
		while i < end {
			let Some(d) = hex_val(bytes[i]) else {
				break;
			};
			val = (val << 4) | d;
			i += 1;
		}
		if let Some(&w) = bytes.get(i)
			&& is_ws(w)
		{
			i += 1;
			if w == b'\r' && bytes.get(i) == Some(&b'\n') {
				i += 1;
			}
		}
		*pos = i;
		if val == 0 || (0xd800..=0xdfff).contains(&val) || val > 0x10_ffff {
			'\u{FFFD}'
		} else {
			char::from_u32(val).unwrap_or('\u{FFFD}')
		}
	} else if first == 0 {
		*pos = i + 1;
		'\u{FFFD}'
	} else if first < 0x80 {
		*pos = i + 1;
		char::from(first)
	} else {
		let ch = src[i..].chars().next().unwrap_or('\u{FFFD}');
		*pos = i + ch.len_utf8();
		ch
	}
}

/// Consumes a CSS identifier sequence (CSS Syntax Level 3 §4.3.12).
#[inline]
pub fn consume_ident<'i>(src: &'i str, bytes: &'i [u8], pos: &mut usize) -> CowStr<'i> {
	let start = *pos;
	let mut i = start;
	let len = bytes.len();
	while i < len && is_ident_cont(bytes[i]) {
		i += 1;
	}
	if i < len && (bytes[i] == b'\\' && is_valid_escape(bytes, i) || bytes[i] == 0) {
		*pos = i;
		return consume_ident_escaped(src, bytes, start, pos);
	}
	*pos = i;
	CowStr::borrowed(&src[start..i])
}

#[cold]
fn consume_ident_escaped<'i>(
	src: &'i str,
	bytes: &'i [u8],
	start: usize,
	pos: &mut usize,
) -> CowStr<'i> {
	let mut out = String::with_capacity((*pos - start) + 16);
	out.push_str(&src[start..*pos]);
	let len = bytes.len();
	loop {
		let chunk = *pos;
		while *pos < len && is_ident_cont(bytes[*pos]) {
			*pos += 1;
		}
		if chunk < *pos {
			out.push_str(&src[chunk..*pos]);
		}
		if *pos >= len {
			break;
		}
		match bytes[*pos] {
			0 => {
				*pos += 1;
				out.push('\u{FFFD}');
			},
			b'\\' if is_valid_escape(bytes, *pos) => {
				*pos += 1;
				out.push(consume_escape(src, bytes, pos));
			},
			_ => break,
		}
	}
	CowStr::owned(out)
}

/// Fast-path identifier scan when caller only needs to compare against
/// `expected` ASCII case-insensitively. Advances `*pos` only on match.
#[inline]
pub fn try_consume_ident_matching(
	src: &str,
	bytes: &[u8],
	pos: &mut usize,
	expected: &str,
) -> bool {
	if !starts_ident(bytes, *pos) {
		return false;
	}
	let start = *pos;
	let mut i = start;
	let len = bytes.len();
	while i < len && is_ident_cont(bytes[i]) {
		i += 1;
	}
	if i < len && (bytes[i] == b'\\' && is_valid_escape(bytes, i) || bytes[i] == 0) {
		let mut p = i;
		let decoded = consume_ident_escaped(src, bytes, start, &mut p);
		if decoded.eq_ignore_ascii_case(expected) {
			*pos = p;
			return true;
		}
		return false;
	}
	if src[start..i].eq_ignore_ascii_case(expected) {
		*pos = i;
		return true;
	}
	false
}

/// Consumes a quoted string token starting right AFTER the opening `quote` (`"`
/// or `'`).
#[inline]
pub fn consume_string<'i>(src: &'i str, bytes: &'i [u8], pos: &mut usize, quote: u8) -> Token<'i> {
	let start = *pos;
	if let Some(i) = find_string_stop(bytes, start, quote) {
		let b = bytes[i];
		if b == quote {
			*pos = i + 1;
			return Token::QuotedString(CowStr::borrowed(&src[start..i]));
		}
		if is_newline(b) {
			*pos = i;
			return Token::BadString(CowStr::borrowed(&src[start..i]));
		}
		let stop_set = if quote == b'"' { &DQ_STOP } else { &SQ_STOP };
		*pos = i;
		return consume_string_escaped(src, bytes, start, pos, quote, stop_set);
	}
	*pos = bytes.len();
	Token::QuotedString(CowStr::borrowed(&src[start..]))
}

#[cold]
fn consume_string_escaped<'i>(
	src: &'i str,
	bytes: &'i [u8],
	start: usize,
	pos: &mut usize,
	quote: u8,
	stop_set: &UnitSet,
) -> Token<'i> {
	let mut out = String::with_capacity((*pos - start) + 16);
	out.push_str(&src[start..*pos]);
	let len = bytes.len();
	while *pos < len {
		let b = bytes[*pos];
		if b == quote {
			*pos += 1;
			return Token::QuotedString(CowStr::owned(out));
		}
		if is_newline(b) {
			return Token::BadString(CowStr::owned(out));
		}
		if b == 0 {
			*pos += 1;
			out.push('\u{FFFD}');
			continue;
		}
		if b == b'\\' {
			*pos += 1;
			if *pos >= len {
				return Token::QuotedString(CowStr::owned(out));
			}
			let next = bytes[*pos];
			if is_newline(next) {
				*pos += 1;
				if next == b'\r' && bytes.get(*pos) == Some(&b'\n') {
					*pos += 1;
				}
			} else {
				out.push(consume_escape(src, bytes, pos));
			}
			continue;
		}
		let chunk = *pos;
		match stop_set.find::<Utf8>(&bytes[chunk..]) {
			Some(rel) => *pos = chunk + rel,
			None => *pos = len,
		}
		out.push_str(&src[chunk..*pos]);
	}
	Token::QuotedString(CowStr::owned(out))
}

/// Exact powers of ten in `f32` (exact up to `10^10` because `5^10 < 2^24`).
const POW10_F32: [f32; 11] = [1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10];

/// Exact powers of ten in `f64` (exact up to `10^22` because `5^22 < 2^53`).
const POW10_F64: [f64; 23] = [
	1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
	1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// Parsed CSS number components.
pub struct ParsedNumber {
	pub has_sign:  bool,
	pub value_f32: f32,
	pub value_f64: f64,
	pub int_value: Option<i32>,
}

/// Consumes a CSS number (CSS Syntax Level 3 §4.3.3). Assumes
/// `starts_number(bytes, *pos)`.
#[inline]
pub fn consume_number(src: &str, bytes: &[u8], pos: &mut usize) -> ParsedNumber {
	let start = *pos;
	let len = bytes.len();
	let mut i = start;

	let mut has_sign = false;
	let mut neg = false;
	if i < len {
		match bytes[i] {
			b'+' => {
				has_sign = true;
				i += 1;
			},
			b'-' => {
				has_sign = true;
				neg = true;
				i += 1;
			},
			_ => {},
		}
	}

	let mut mantissa: u64 = 0;
	let mut sig_digits: u32 = 0;
	let mut overflowed = false;

	while i < len && is_digit(bytes[i]) {
		let d = u64::from(bytes[i] - b'0');
		if mantissa != 0 || d != 0 {
			if sig_digits < 18 {
				mantissa = mantissa * 10 + d;
				sig_digits += 1;
			} else {
				overflowed = true;
			}
		}
		i += 1;
	}

	let mut is_int = true;
	let mut frac_digits: usize = 0;
	if i + 1 < len && bytes[i] == b'.' && is_digit(bytes[i + 1]) {
		is_int = false;
		i += 1;
		while i < len && is_digit(bytes[i]) {
			let d = u64::from(bytes[i] - b'0');
			if !overflowed {
				if mantissa != 0 || d != 0 {
					if sig_digits < 18 {
						mantissa = mantissa * 10 + d;
						sig_digits += 1;
						frac_digits += 1;
					} else {
						overflowed = true;
					}
				} else {
					frac_digits += 1;
				}
			}
			i += 1;
		}
	}

	let mut has_exp = false;
	if i < len && matches!(bytes[i], b'e' | b'E') {
		let exp_start = i + 1;
		let exp_digits = if exp_start < len && matches!(bytes[exp_start], b'+' | b'-') {
			exp_start + 1
		} else {
			exp_start
		};
		if exp_digits < len && is_digit(bytes[exp_digits]) {
			is_int = false;
			has_exp = true;
			i = exp_digits + 1;
			while i < len && is_digit(bytes[i]) {
				i += 1;
			}
		}
	}

	*pos = i;

	let int_value = if is_int {
		let clamped = if overflowed {
			if neg { i32::MIN } else { i32::MAX }
		} else if neg {
			if mantissa >= i32::MIN.unsigned_abs() as u64 {
				i32::MIN
			} else {
				-(mantissa as i32)
			}
		} else if mantissa >= i32::MAX as u64 {
			i32::MAX
		} else {
			mantissa as i32
		};
		Some(clamped)
	} else {
		None
	};

	if !has_exp && !overflowed && mantissa < (1u64 << 24) && frac_digits < POW10_F32.len() {
		let mut v32 = mantissa as f32;
		let mut v64 = mantissa as f64;
		if frac_digits != 0 {
			v32 /= POW10_F32[frac_digits];
			v64 /= POW10_F64[frac_digits];
		}
		if neg {
			v32 = -v32;
			v64 = -v64;
		}
		return ParsedNumber { has_sign, value_f32: v32, value_f64: v64, int_value };
	}

	let slice = &src[start..i];
	let value_f64 = slice.parse::<f64>().unwrap_or(0.0);
	let value_f32 = slice.parse::<f32>().unwrap_or(value_f64 as f32);
	ParsedNumber { has_sign, value_f32, value_f64, int_value }
}

/// Consumes an unquoted `url(…)` token starting after `url(` and its leading
/// whitespace (CSS Syntax Level 3 §4.3.6).
pub fn consume_unquoted_url<'i>(src: &'i str, bytes: &'i [u8], pos: &mut usize) -> Token<'i> {
	let start = *pos;
	let mut i = start;
	let len = bytes.len();

	while i < len {
		let b = bytes[i];
		if b == b')' {
			*pos = i + 1;
			return Token::UnquotedUrl(CowStr::borrowed(&src[start..i]));
		}
		if is_ws(b) {
			let url_end = i;
			skip_ws(bytes, &mut i);
			if i >= len {
				*pos = len;
				return Token::UnquotedUrl(CowStr::borrowed(&src[start..url_end]));
			}
			if bytes[i] == b')' {
				*pos = i + 1;
				return Token::UnquotedUrl(CowStr::borrowed(&src[start..url_end]));
			}
			*pos = i;
			consume_bad_url_remnants(bytes, pos);
			return Token::BadUrl(CowStr::borrowed(&src[start..(*pos).min(len)]));
		}
		if b == b'\\' || b == 0 {
			*pos = i;
			return consume_unquoted_url_escaped(src, bytes, start, pos);
		}
		if is_bad_url_byte(b) {
			*pos = i;
			consume_bad_url_remnants(bytes, pos);
			return Token::BadUrl(CowStr::borrowed(&src[start..(*pos).min(len)]));
		}
		i += 1;
	}
	*pos = len;
	Token::UnquotedUrl(CowStr::borrowed(&src[start..len]))
}

#[inline]
const fn is_bad_url_byte(b: u8) -> bool {
	matches!(b, b'"' | b'\'' | b'(' | 0x01..=0x08 | 0x0b | 0x0e..=0x1f | 0x7f)
}

#[cold]
fn consume_unquoted_url_escaped<'i>(
	src: &'i str,
	bytes: &'i [u8],
	start: usize,
	pos: &mut usize,
) -> Token<'i> {
	let mut out = String::with_capacity((*pos - start) + 16);
	out.push_str(&src[start..*pos]);
	let len = bytes.len();
	while *pos < len {
		let b = bytes[*pos];
		if b == b')' {
			*pos += 1;
			return Token::UnquotedUrl(CowStr::owned(out));
		}
		if is_ws(b) {
			skip_ws(bytes, pos);
			if *pos >= len {
				return Token::UnquotedUrl(CowStr::owned(out));
			}
			if bytes[*pos] == b')' {
				*pos += 1;
				return Token::UnquotedUrl(CowStr::owned(out));
			}
			consume_bad_url_remnants(bytes, pos);
			return Token::BadUrl(CowStr::owned(out));
		}
		if b == 0 {
			*pos += 1;
			out.push('\u{FFFD}');
			continue;
		}
		if b == b'\\' {
			if is_valid_escape(bytes, *pos) {
				*pos += 1;
				out.push(consume_escape(src, bytes, pos));
				continue;
			}
			*pos += 1;
			consume_bad_url_remnants(bytes, pos);
			return Token::BadUrl(CowStr::owned(out));
		}
		if is_bad_url_byte(b) {
			consume_bad_url_remnants(bytes, pos);
			return Token::BadUrl(CowStr::owned(out));
		}
		let chunk = *pos;
		*pos += 1;
		while *pos < len {
			let c = bytes[*pos];
			if c == b')' || is_ws(c) || c == b'\\' || c == 0 || is_bad_url_byte(c) {
				break;
			}
			*pos += 1;
		}
		out.push_str(&src[chunk..*pos]);
	}
	Token::UnquotedUrl(CowStr::owned(out))
}

/// CSS Syntax Level 3 §4.3.14: consumes through the closing `)` of a bad URL.
pub fn consume_bad_url_remnants(bytes: &[u8], pos: &mut usize) {
	let mut i = *pos;
	let len = bytes.len();
	while i < len {
		match bytes[i] {
			b')' => {
				*pos = i + 1;
				return;
			},
			b'\\' if is_valid_escape(bytes, i) => {
				i += 2;
			},
			_ => i += 1,
		}
	}
	*pos = len;
}

/// Consumes an ident-like token: `Ident`, `Function`, `UnquotedUrl`, or
/// `BadUrl`.
#[inline]
fn consume_ident_like<'i>(src: &'i str, bytes: &'i [u8], pos: &mut usize) -> Token<'i> {
	let name = consume_ident(src, bytes, pos);
	if bytes.get(*pos) == Some(&b'(') {
		*pos += 1;
		if name.eq_ignore_ascii_case("url") {
			let mut peek = *pos;
			skip_ws(bytes, &mut peek);
			if matches!(bytes.get(peek), Some(b'"' | b'\'')) {
				return Token::Function(name);
			}
			*pos = peek;
			return consume_unquoted_url(src, bytes, pos);
		}
		return Token::Function(name);
	}
	Token::Ident(name)
}

/// Consumes a numeric token: `Number`, `Percentage`, or `Dimension`.
#[inline]
fn consume_numeric<'i>(src: &'i str, bytes: &'i [u8], pos: &mut usize) -> Token<'i> {
	let n = consume_number(src, bytes, pos);
	if starts_ident(bytes, *pos) {
		let unit = consume_ident(src, bytes, pos);
		Token::Dimension { has_sign: n.has_sign, value: n.value_f32, int_value: n.int_value, unit }
	} else if bytes.get(*pos) == Some(&b'%') {
		*pos += 1;
		Token::Percentage {
			has_sign:   n.has_sign,
			unit_value: (n.value_f64 / 100.0) as f32,
			int_value:  n.int_value,
		}
	} else {
		Token::Number { has_sign: n.has_sign, value: n.value_f32, int_value: n.int_value }
	}
}

/// Reads the next CSS Syntax Level 3 token at `*pos`, including whitespace and
/// comments.
#[inline]
pub fn next_token<'i>(src: &'i str, bytes: &'i [u8], pos: &mut usize) -> Option<Token<'i>> {
	let i = *pos;
	if i >= bytes.len() {
		return None;
	}
	let b = bytes[i];
	let token = match b {
		b' ' | b'\t' | b'\n' | b'\r' | 0x0c => {
			let mut end = i + 1;
			while end < bytes.len() && is_ws(bytes[end]) {
				end += 1;
			}
			*pos = end;
			Token::WhiteSpace(&src[i..end])
		},
		b'/' if bytes.get(i + 1) == Some(&b'*') => {
			let body_start = i + 2;
			let after = skip_comment_body(bytes, body_start);
			let body_end =
				if after >= body_start + 2 && bytes[after - 2] == b'*' && bytes[after - 1] == b'/' {
					after - 2
				} else {
					after
				};
			*pos = after;
			Token::Comment(&src[body_start..body_end])
		},
		b'"' | b'\'' => {
			*pos = i + 1;
			consume_string(src, bytes, pos, b)
		},
		b':' => {
			*pos = i + 1;
			Token::Colon
		},
		b';' => {
			*pos = i + 1;
			Token::Semicolon
		},
		b',' => {
			*pos = i + 1;
			Token::Comma
		},
		b'(' => {
			*pos = i + 1;
			Token::ParenthesisBlock
		},
		b')' => {
			*pos = i + 1;
			Token::CloseParenthesis
		},
		b'[' => {
			*pos = i + 1;
			Token::SquareBracketBlock
		},
		b']' => {
			*pos = i + 1;
			Token::CloseSquareBracket
		},
		b'{' => {
			*pos = i + 1;
			Token::CurlyBracketBlock
		},
		b'}' => {
			*pos = i + 1;
			Token::CloseCurlyBracket
		},
		b'#' => {
			*pos = i + 1;
			if bytes.get(*pos).is_some_and(|&c| is_ident_cont(c) || c == 0)
				|| is_valid_escape(bytes, *pos)
			{
				let is_id = starts_ident(bytes, *pos);
				let name = consume_ident(src, bytes, pos);
				if is_id {
					Token::IDHash(name)
				} else {
					Token::Hash(name)
				}
			} else {
				Token::Delim('#')
			}
		},
		b'@' => {
			*pos = i + 1;
			if starts_ident(bytes, *pos) {
				Token::AtKeyword(consume_ident(src, bytes, pos))
			} else {
				Token::Delim('@')
			}
		},
		b'0'..=b'9' => consume_numeric(src, bytes, pos),
		b'.' => {
			if bytes.get(i + 1).is_some_and(|&c| is_digit(c)) {
				consume_numeric(src, bytes, pos)
			} else {
				*pos = i + 1;
				Token::Delim('.')
			}
		},
		b'+' => {
			if starts_number(bytes, i) {
				consume_numeric(src, bytes, pos)
			} else {
				*pos = i + 1;
				Token::Delim('+')
			}
		},
		b'-' => {
			if starts_number(bytes, i) {
				consume_numeric(src, bytes, pos)
			} else if bytes.get(i + 1..i + 3) == Some(b"->") {
				*pos = i + 3;
				Token::CDC
			} else if starts_ident(bytes, i) {
				consume_ident_like(src, bytes, pos)
			} else {
				*pos = i + 1;
				Token::Delim('-')
			}
		},
		b'<' => {
			if bytes.get(i + 1..i + 4) == Some(b"!--") {
				*pos = i + 4;
				Token::CDO
			} else {
				*pos = i + 1;
				Token::Delim('<')
			}
		},
		b'~' if bytes.get(i + 1) == Some(&b'=') => {
			*pos = i + 2;
			Token::IncludeMatch
		},
		b'|' if bytes.get(i + 1) == Some(&b'=') => {
			*pos = i + 2;
			Token::DashMatch
		},
		b'^' if bytes.get(i + 1) == Some(&b'=') => {
			*pos = i + 2;
			Token::PrefixMatch
		},
		b'$' if bytes.get(i + 1) == Some(&b'=') => {
			*pos = i + 2;
			Token::SuffixMatch
		},
		b'*' if bytes.get(i + 1) == Some(&b'=') => {
			*pos = i + 2;
			Token::SubstringMatch
		},
		b'\\' => {
			if is_valid_escape(bytes, i) {
				consume_ident_like(src, bytes, pos)
			} else {
				*pos = i + 1;
				Token::Delim('\\')
			}
		},
		b'a'..=b'z' | b'A'..=b'Z' | b'_' | 0x80..=0xff | 0 => consume_ident_like(src, bytes, pos),
		_ => {
			*pos = i + 1;
			Token::Delim(char::from(b))
		},
	};
	Some(token)
}

// ---------------------------------------------------------------------------
// Fast SIMD-assisted balanced byte scanners (zero allocation up to 64 deep)
// ---------------------------------------------------------------------------

pub const STOP_CURLY_OPEN: u8 = 1 << 0;
pub const STOP_SEMICOLON: u8 = 1 << 1;
pub const STOP_BANG: u8 = 1 << 2;
pub const STOP_COMMA: u8 = 1 << 3;
pub const STOP_CURLY_CLOSE: u8 = 1 << 4;
pub const STOP_SQUARE_CLOSE: u8 = 1 << 5;
pub const STOP_PAREN_CLOSE: u8 = 1 << 6;

pub const STOP_MASK: [u8; 256] = const {
	let mut t = [0u8; 256];
	t[b'{' as usize] = STOP_CURLY_OPEN;
	t[b';' as usize] = STOP_SEMICOLON;
	t[b'!' as usize] = STOP_BANG;
	t[b',' as usize] = STOP_COMMA;
	t[b'}' as usize] = STOP_CURLY_CLOSE;
	t[b']' as usize] = STOP_SQUARE_CLOSE;
	t[b')' as usize] = STOP_PAREN_CLOSE;
	t
};

/// Stack of expected closing bytes (`)`, `]`, `}`) with 64 inline slots and a
/// cold heap overflow only past depth 64.
struct BracketStack {
	inline:   [u8; 64],
	depth:    usize,
	overflow: Vec<u8>,
}

impl BracketStack {
	#[inline]
	const fn new(first: u8) -> Self {
		let mut inline = [0u8; 64];
		inline[0] = first;
		Self { inline, depth: 1, overflow: Vec::new() }
	}

	#[inline]
	const fn is_empty(&self) -> bool {
		self.depth == 0
	}

	#[inline]
	fn push(&mut self, close: u8) {
		if self.depth < self.inline.len() {
			self.inline[self.depth] = close;
		} else {
			self.push_overflow(close);
		}
		self.depth += 1;
	}

	#[cold]
	fn push_overflow(&mut self, close: u8) {
		self.overflow.push(close);
	}

	#[inline]
	fn pop_if_matches(&mut self, close: u8) {
		if self.depth == 0 {
			return;
		}
		if self.depth <= self.inline.len() {
			if self.inline[self.depth - 1] == close {
				self.depth -= 1;
			}
		} else if self.overflow.last() == Some(&close) {
			self.overflow.pop();
			self.depth -= 1;
		}
	}
}

/// Advances past a quoted string (`"` or `'`) starting right after the opening
/// quote using `xutf::UnitSet`.
#[inline]
fn skip_string_bytes(bytes: &[u8], mut i: usize, quote: u8) -> usize {
	let len = bytes.len();
	while let Some(hit) = find_string_stop(bytes, i, quote) {
		i = hit;
		let b = bytes[i];
		if b == quote {
			return i + 1;
		}
		if b == b'\\' {
			i += 1;
			if i < len {
				if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
					i += 2;
				} else {
					i += 1;
				}
			}
			continue;
		}
		if is_newline(b) {
			return i;
		}
		i += 1;
	}
	len
}

/// Checks whether an unquoted `url(` starts at `open_paren` and skips through
/// `)`.
#[inline]
fn try_skip_unquoted_url(bytes: &[u8], open_paren: usize) -> Option<usize> {
	if open_paren < 3 {
		return None;
	}
	if !bytes[open_paren - 3..open_paren].eq_ignore_ascii_case(b"url") {
		return None;
	}
	if open_paren > 3 {
		let prev = bytes[open_paren - 4];
		if is_ident_cont(prev) || prev == b'\\' || prev == 0 {
			return None;
		}
	}
	let mut i = open_paren + 1;
	skip_ws(bytes, &mut i);
	if matches!(bytes.get(i), Some(b'"' | b'\'')) {
		return None;
	}
	let len = bytes.len();
	while i < len {
		match bytes[i] {
			b')' => return Some(i + 1),
			b'\\' if is_valid_escape(bytes, i) => i += 2,
			_ => i += 1,
		}
	}
	Some(len)
}

/// Advances `*pos` past the matching `close_byte` (`)`, `]`, or `}`) of an
/// already-opened block.
pub fn skip_balanced_block(bytes: &[u8], pos: &mut usize, close_byte: u8) {
	let mut stack = BracketStack::new(close_byte);
	let mut i = *pos;
	let len = bytes.len();
	while let Some(hit) = find_scan_special(bytes, i) {
		i = hit;
		let b = bytes[i];
		match b {
			b'"' | b'\'' => i = skip_string_bytes(bytes, i + 1, b),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment_body(bytes, i + 2),
			b'\\' if is_valid_escape(bytes, i) => i += 2,
			b'(' => {
				if let Some(after) = try_skip_unquoted_url(bytes, i) {
					i = after;
				} else {
					stack.push(b')');
					i += 1;
				}
			},
			b'[' => {
				stack.push(b']');
				i += 1;
			},
			b'{' => {
				stack.push(b'}');
				i += 1;
			},
			b')' | b']' | b'}' => {
				stack.pop_if_matches(b);
				i += 1;
				if stack.is_empty() {
					*pos = i;
					return;
				}
			},
			_ => i += 1,
		}
	}
	*pos = len;
}

/// Advances `*pos` until a depth-0 byte matching `stop_mask` (or EOF), without
/// consuming the stopping byte.
#[inline]
pub fn skip_until_stop(bytes: &[u8], pos: &mut usize, stop_mask: u8) -> Option<u8> {
	let mut i = *pos;
	let len = bytes.len();
	while let Some(hit) = find_scan_special(bytes, i) {
		i = hit;
		let b = bytes[i];
		if (STOP_MASK[b as usize] & stop_mask) != 0 {
			*pos = i;
			return Some(b);
		}
		match b {
			b'"' | b'\'' => i = skip_string_bytes(bytes, i + 1, b),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment_body(bytes, i + 2),
			b'\\' if is_valid_escape(bytes, i) => i += 2,
			b'(' => {
				if let Some(after) = try_skip_unquoted_url(bytes, i) {
					i = after;
				} else {
					*pos = i + 1;
					return skip_until_stop_nested(bytes, pos, stop_mask, b')');
				}
			},
			b'[' => {
				*pos = i + 1;
				return skip_until_stop_nested(bytes, pos, stop_mask, b']');
			},
			b'{' => {
				*pos = i + 1;
				return skip_until_stop_nested(bytes, pos, stop_mask, b'}');
			},
			_ => i += 1,
		}
	}
	*pos = len;
	None
}

fn skip_until_stop_nested(
	bytes: &[u8],
	pos: &mut usize,
	stop_mask: u8,
	first_close: u8,
) -> Option<u8> {
	let mut stack = BracketStack::new(first_close);
	let mut i = *pos;
	let len = bytes.len();
	while let Some(hit) = find_scan_special(bytes, i) {
		i = hit;
		let b = bytes[i];
		if stack.is_empty() && (STOP_MASK[b as usize] & stop_mask) != 0 {
			*pos = i;
			return Some(b);
		}
		match b {
			b'"' | b'\'' => i = skip_string_bytes(bytes, i + 1, b),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment_body(bytes, i + 2),
			b'\\' if is_valid_escape(bytes, i) => i += 2,
			b'(' => {
				if let Some(after) = try_skip_unquoted_url(bytes, i) {
					i = after;
				} else {
					stack.push(b')');
					i += 1;
				}
			},
			b'[' => {
				stack.push(b']');
				i += 1;
			},
			b'{' => {
				stack.push(b'}');
				i += 1;
			},
			b')' | b']' | b'}' => {
				stack.pop_if_matches(b);
				i += 1;
			},
			_ => i += 1,
		}
	}
	*pos = len;
	None
}

/// Result of single-pass scanning a declaration value up to its terminator.
pub struct ScannedDeclValue {
	pub value_end:           usize,
	pub end_pos:             usize,
	pub important:           bool,
	pub stray_bang:          bool,
	pub has_curly_block:     bool,
	pub has_paren_or_escape: bool,
	pub aborted_at_curly:    bool,
}

/// SIMD ASCII case-insensitive check for `var(`, `light-dark(`, or `\`.
#[inline]
fn bytes_may_contain_deferred_fn(slice: &[u8]) -> bool {
	slice.contains(&b'\\')
		|| xutf::find_ignore_ascii_case::<Utf8>(slice, b"var(").is_some()
		|| xutf::find_ignore_ascii_case::<Utf8>(slice, b"light-dark(").is_some()
}

/// Scans a declaration value in a single byte pass up to any depth-0 byte
/// matching `stop_mask`.
#[inline]
pub fn scan_decl_value(
	src: &str,
	bytes: &[u8],
	start: usize,
	stop_mask: u8,
	abort_on_bare_curly: bool,
) -> ScannedDeclValue {
	let mut i = start;
	let len = bytes.len();
	let mut has_paren_or_escape = false;

	while let Some(hit) = find_scan_special(bytes, i) {
		i = hit;
		let b = bytes[i];
		if (STOP_MASK[b as usize] & stop_mask) != 0 {
			return ScannedDeclValue {
				value_end: i,
				end_pos: i,
				important: false,
				stray_bang: false,
				has_curly_block: false,
				has_paren_or_escape,
				aborted_at_curly: false,
			};
		}
		match b {
			b'!' => return finish_decl_bang(src, bytes, i, stop_mask, false, has_paren_or_escape),
			b'"' | b'\'' => i = skip_string_bytes(bytes, i + 1, b),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment_body(bytes, i + 2),
			b'\\' if is_valid_escape(bytes, i) => {
				has_paren_or_escape = true;
				i += 2;
			},
			b'(' => {
				has_paren_or_escape = true;
				if let Some(after) = try_skip_unquoted_url(bytes, i) {
					i = after;
				} else {
					return scan_decl_value_nested(
						src,
						bytes,
						start,
						i + 1,
						stop_mask,
						abort_on_bare_curly,
						false,
						true,
						b')',
					);
				}
			},
			b'[' => {
				return scan_decl_value_nested(
					src,
					bytes,
					start,
					i + 1,
					stop_mask,
					abort_on_bare_curly,
					false,
					has_paren_or_escape,
					b']',
				);
			},
			b'{' => {
				if abort_on_bare_curly
					&& (!has_paren_or_escape || !bytes_may_contain_deferred_fn(&bytes[start..i]))
				{
					return ScannedDeclValue {
						value_end: i,
						end_pos: i,
						important: false,
						stray_bang: false,
						has_curly_block: true,
						has_paren_or_escape,
						aborted_at_curly: true,
					};
				}
				return scan_decl_value_nested(
					src,
					bytes,
					start,
					i + 1,
					stop_mask,
					abort_on_bare_curly,
					true,
					has_paren_or_escape,
					b'}',
				);
			},
			_ => i += 1,
		}
	}

	ScannedDeclValue {
		value_end: len,
		end_pos: len,
		important: false,
		stray_bang: false,
		has_curly_block: false,
		has_paren_or_escape,
		aborted_at_curly: false,
	}
}

#[inline]
fn finish_decl_bang(
	src: &str,
	bytes: &[u8],
	bang_pos: usize,
	stop_mask: u8,
	has_curly_block: bool,
	has_paren_or_escape: bool,
) -> ScannedDeclValue {
	let len = bytes.len();
	let mut p = bang_pos + 1;
	skip_ws_and_comments(bytes, &mut p);
	if try_consume_ident_matching(src, bytes, &mut p, "important") {
		skip_ws_and_comments(bytes, &mut p);
		if p >= len || (STOP_MASK[bytes[p] as usize] & stop_mask) != 0 {
			return ScannedDeclValue {
				value_end: bang_pos,
				end_pos: p,
				important: true,
				stray_bang: false,
				has_curly_block,
				has_paren_or_escape,
				aborted_at_curly: false,
			};
		}
	}
	let mut end = bang_pos + 1;
	let _ = skip_until_stop(bytes, &mut end, stop_mask);
	ScannedDeclValue {
		value_end: bang_pos,
		end_pos: end,
		important: false,
		stray_bang: true,
		has_curly_block,
		has_paren_or_escape,
		aborted_at_curly: false,
	}
}

#[allow(
	clippy::too_many_arguments,
	reason = "internal scanner continuation sharing state from depth-0 fast path"
)]
fn scan_decl_value_nested(
	src: &str,
	bytes: &[u8],
	start: usize,
	mut i: usize,
	stop_mask: u8,
	abort_on_bare_curly: bool,
	mut has_curly_block: bool,
	mut has_paren_or_escape: bool,
	first_close: u8,
) -> ScannedDeclValue {
	let mut stack = BracketStack::new(first_close);
	let len = bytes.len();

	while let Some(hit) = find_scan_special(bytes, i) {
		i = hit;
		let b = bytes[i];
		if stack.is_empty() {
			if (STOP_MASK[b as usize] & stop_mask) != 0 {
				return ScannedDeclValue {
					value_end: i,
					end_pos: i,
					important: false,
					stray_bang: false,
					has_curly_block,
					has_paren_or_escape,
					aborted_at_curly: false,
				};
			}
			if b == b'!' {
				return finish_decl_bang(
					src,
					bytes,
					i,
					stop_mask,
					has_curly_block,
					has_paren_or_escape,
				);
			}
		}
		match b {
			b'"' | b'\'' => i = skip_string_bytes(bytes, i + 1, b),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment_body(bytes, i + 2),
			b'\\' if is_valid_escape(bytes, i) => {
				has_paren_or_escape = true;
				i += 2;
			},
			b'(' => {
				has_paren_or_escape = true;
				if let Some(after) = try_skip_unquoted_url(bytes, i) {
					i = after;
				} else {
					stack.push(b')');
					i += 1;
				}
			},
			b'[' => {
				stack.push(b']');
				i += 1;
			},
			b'{' => {
				if stack.is_empty() {
					has_curly_block = true;
					if abort_on_bare_curly
						&& (!has_paren_or_escape || !bytes_may_contain_deferred_fn(&bytes[start..i]))
					{
						return ScannedDeclValue {
							value_end: i,
							end_pos: i,
							important: false,
							stray_bang: false,
							has_curly_block: true,
							has_paren_or_escape,
							aborted_at_curly: true,
						};
					}
				}
				stack.push(b'}');
				i += 1;
			},
			b')' | b']' | b'}' => {
				stack.pop_if_matches(b);
				i += 1;
			},
			_ => i += 1,
		}
	}

	ScannedDeclValue {
		value_end: len,
		end_pos: len,
		important: false,
		stray_bang: false,
		has_curly_block,
		has_paren_or_escape,
		aborted_at_curly: false,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fast_number_matches_std_parse_bit_for_bit() {
		let samples = [
			"0",
			"-0",
			"+0",
			"0.0",
			"-0.0",
			"1",
			"-1",
			"+42",
			"1234567",
			"16777215",
			"16777216",
			"0.5",
			".5",
			"-.5",
			"+.5",
			"0.1",
			"0.12",
			"0.125",
			"0.3",
			"0.3333333",
			"0.85",
			"1.4",
			"14.5",
			"99.99",
			"0.0000001",
			"12345.6789",
			"1e3",
			"1e-3",
			"1.5e+2",
			"3.1415926535",
			"99999999999999999999",
			"-99999999999999999999",
		];
		for s in samples {
			let mut pos = 0;
			let parsed = consume_number(s, s.as_bytes(), &mut pos);
			assert_eq!(pos, s.len(), "{s}");
			let std_f32: f32 = s.parse().unwrap();
			assert_eq!(parsed.value_f32.to_bits(), std_f32.to_bits(), "f32 mismatch for {s}");
			let std_f64: f64 = s.parse().unwrap();
			assert_eq!(parsed.value_f64.to_bits(), std_f64.to_bits(), "f64 mismatch for {s}");
		}
		for k in 0..50_000u32 {
			for scale in [1u32, 10, 100, 1000] {
				let s = if scale == 1 {
					format!("{k}")
				} else {
					let whole = k / scale;
					let frac = k % scale;
					let width = match scale {
						10 => 1,
						100 => 2,
						_ => 3,
					};
					format!("{whole}.{frac:0width$}")
				};
				let mut pos = 0;
				let parsed = consume_number(&s, s.as_bytes(), &mut pos);
				let expected: f32 = s.parse().unwrap();
				assert_eq!(parsed.value_f32.to_bits(), expected.to_bits(), "{s}");
			}
		}
	}

	#[test]
	fn tokenizer_handles_escapes_urls_and_edge_tokens() {
		let mut pos = 0;
		let src = r"\31 a url(foo/bar.svg) url('a b') <!-- --> ~= |= ^= $= *= #000 #abc 1em 1e2px";
		let mut toks = Vec::new();
		while let Some(t) = next_token(src, src.as_bytes(), &mut pos) {
			if !matches!(t, Token::WhiteSpace(_)) {
				toks.push(t);
			}
		}
		assert_eq!(toks[0], Token::Ident(CowStr::from("1a")));
		assert_eq!(toks[1], Token::UnquotedUrl(CowStr::from("foo/bar.svg")));
		assert_eq!(toks[2], Token::Function(CowStr::from("url")));
		assert_eq!(toks[3], Token::QuotedString(CowStr::from("a b")));
		assert_eq!(toks[4], Token::CloseParenthesis);
		assert_eq!(toks[5], Token::CDO);
		assert_eq!(toks[6], Token::CDC);
		assert_eq!(toks[7], Token::IncludeMatch);
		assert_eq!(toks[8], Token::DashMatch);
		assert_eq!(toks[9], Token::PrefixMatch);
		assert_eq!(toks[10], Token::SuffixMatch);
		assert_eq!(toks[11], Token::SubstringMatch);
		assert_eq!(toks[12], Token::Hash(CowStr::from("000")));
		assert_eq!(toks[13], Token::IDHash(CowStr::from("abc")));
		assert_eq!(toks[14], Token::Dimension {
			has_sign:  false,
			value:     1.0,
			int_value: Some(1),
			unit:      CowStr::from("em"),
		});
		assert_eq!(toks[15], Token::Dimension {
			has_sign:  false,
			value:     100.0,
			int_value: None,
			unit:      CowStr::from("px"),
		});
	}
}
