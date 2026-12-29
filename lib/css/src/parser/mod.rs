//! Clean-room CSS Syntax Level 3 tokenizer and parser.
//!
//! - Zero-allocation `Copy` [`BasicParseError`] via `thiserror` and static
//!   token-kind strings (`&'static str`).
//! - SIMD line/column location via `xutf::UnitSet` and `xutf::transcoded_len`,
//!   evaluated lazily on a monotonic cursor only when a rule start or error
//!   asks for it.
//! - Direct fast-path `expect_*` and single-pass declaration scanning without
//!   constructing intermediate `Token` values.

mod escape;
mod nth;
pub mod token;

use std::{cell::Cell, ops::BitOr};

use xutf::{UnitSet, Utf8, Utf16};

use self::token::{
	STOP_BANG, STOP_COMMA, STOP_CURLY_CLOSE, STOP_CURLY_OPEN, STOP_MASK, STOP_PAREN_CLOSE,
	STOP_SEMICOLON, STOP_SQUARE_CLOSE, consume_ident, consume_number, consume_string, next_token,
	scan_decl_value, skip_balanced_block, skip_comments, skip_until_stop, skip_ws,
	skip_ws_and_comments, starts_ident, starts_number, try_consume_ident_matching,
};
pub use self::{
	escape::{serialize_identifier, serialize_name, serialize_string, serialize_string_contents},
	nth::parse_nth,
	token::{CowStr, Token},
};

/// A byte offset in the parser's source string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourcePosition(pub(crate) usize);

impl SourcePosition {
	/// Byte offset from the start of the root input string.
	#[inline]
	#[must_use]
	pub const fn byte_index(self) -> usize {
		self.0
	}
}

/// 0-based line and 1-based UTF-16 code-unit column in the root source string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLocation {
	/// 0-based line index.
	pub line:   u32,
	/// 1-based UTF-16 column index.
	pub column: u32,
}

/// Delimiter set that stops a sub-parser (bitmask).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delimiter {
	pub(crate) bits: u8,
}

impl Delimiter {
	/// `!`
	pub const BANG: Self = Self { bits: STOP_BANG };
	/// `}`
	pub const CLOSE_CURLY_BRACKET: Self = Self { bits: STOP_CURLY_CLOSE };
	/// `)`
	pub const CLOSE_PARENTHESIS: Self = Self { bits: STOP_PAREN_CLOSE };
	/// `]`
	pub const CLOSE_SQUARE_BRACKET: Self = Self { bits: STOP_SQUARE_CLOSE };
	/// `,`
	pub const COMMA: Self = Self { bits: STOP_COMMA };
	/// `{`
	pub const CURLY_BRACKET_BLOCK: Self = Self { bits: STOP_CURLY_OPEN };
	/// No stop delimiters.
	pub const NONE: Self = Self { bits: 0 };
	/// `;`
	pub const SEMICOLON: Self = Self { bits: STOP_SEMICOLON };

	#[inline]
	const fn from_block(block: BlockType) -> Self {
		match block {
			BlockType::Parenthesis => Self::CLOSE_PARENTHESIS,
			BlockType::SquareBracket => Self::CLOSE_SQUARE_BRACKET,
			BlockType::CurlyBracket => Self::CLOSE_CURLY_BRACKET,
		}
	}
}

impl BitOr for Delimiter {
	type Output = Self;

	#[inline]
	fn bitor(self, rhs: Self) -> Self {
		Self { bits: self.bits | rhs.bits }
	}
}

/// Pending block opened by the immediately preceding token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockType {
	Parenthesis,
	SquareBracket,
	CurlyBracket,
}

impl BlockType {
	#[inline]
	const fn close_byte(self) -> u8 {
		match self {
			Self::Parenthesis => b')',
			Self::SquareBracket => b']',
			Self::CurlyBracket => b'}',
		}
	}

	#[inline]
	const fn from_token(token: &Token<'_>) -> Option<Self> {
		match token {
			Token::Function(_) | Token::ParenthesisBlock => Some(Self::Parenthesis),
			Token::SquareBracketBlock => Some(Self::SquareBracket),
			Token::CurlyBracketBlock => Some(Self::CurlyBracket),
			_ => None,
		}
	}
}

/// Compact saved cursor for backtracking (`Parser::state` / `Parser::reset`).
#[derive(Clone, Copy, Debug)]
pub struct ParserState {
	pos:         usize,
	at_start_of: Option<BlockType>,
}

impl ParserState {
	/// Byte position where this state was captured.
	#[inline]
	#[must_use]
	pub const fn position(&self) -> SourcePosition {
		SourcePosition(self.pos)
	}
}

/// Built-in syntax error produced by [`Parser`] primitives.
///
/// `Copy` with static descriptions so failed `try_parse` probes allocate
/// nothing and emit zero drop glue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BasicParseError {
	/// Reached EOF or the active stop delimiter before reading a token.
	#[error("unexpected end of input")]
	EndOfInput,
	/// Encountered a token that did not match the expected syntax.
	#[error("unexpected {0}")]
	UnexpectedToken(&'static str),
	/// An unknown or misplaced `@`-rule.
	#[error("invalid at-rule")]
	AtRuleInvalid,
	/// An invalid `@`-rule block body.
	#[error("invalid at-rule body")]
	AtRuleBodyInvalid,
	/// An invalid qualified rule.
	#[error("invalid qualified rule")]
	QualifiedRuleInvalid,
}

/// Either a built-in syntax error or a grammar-specific custom error `E`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseError<E> {
	/// A tokenizer / low-level syntax error.
	#[error(transparent)]
	Basic(#[from] BasicParseError),
	/// A grammar-level diagnostic error.
	#[error(transparent)]
	Custom(E),
}

impl<E> ParseError<E> {
	/// Wraps a grammar-level custom error.
	#[inline]
	pub const fn custom(error: E) -> Self {
		Self::Custom(error)
	}

	/// Maps the custom error payload into `T`.
	#[inline]
	pub fn into<T>(self) -> ParseError<T>
	where
		E: Into<T>,
	{
		match self {
			Self::Basic(b) => ParseError::Basic(b),
			Self::Custom(e) => ParseError::Custom(e.into()),
		}
	}
}

/// Single-pass scanned declaration value returned by
/// [`Parser::scan_raw_declaration_value`].
pub struct RawDeclValue<'i> {
	pub raw:                 &'i str,
	pub important:           bool,
	pub has_curly_block:     bool,
	pub has_paren_or_escape: bool,
	pub aborted_at_curly:    bool,
}

const LF_SET: UnitSet = UnitSet::new(b"\n");
const CR_FF_SET: UnitSet = UnitSet::new(b"\r\x0c");

/// Monotonic `(byte_pos, line_0based, line_start_byte)` cursor backed by
/// `xutf::UnitSet` SIMD counting and `xutf::transcoded_len` UTF-16 columns.
#[derive(Clone, Copy)]
struct LineCursor {
	pos:        usize,
	line:       u32,
	line_start: usize,
	/// `0` = unchecked, `1` = LF-only file, `2` = contains CR or FF.
	cr_ff:      u8,
}

impl LineCursor {
	const ZERO: Self = Self { pos: 0, line: 0, line_start: 0, cr_ff: 0 };

	#[inline]
	fn locate(&mut self, bytes: &[u8], target: usize) -> SourceLocation {
		let target = target.min(bytes.len());
		if self.cr_ff == 0 {
			self.cr_ff = if CR_FF_SET.find::<Utf8>(bytes).is_some() {
				2
			} else {
				1
			};
		}
		let rewind = target < self.pos;
		let (start_i, start_line, mut line_start) = if rewind {
			(0, 0, 0)
		} else {
			(self.pos, self.line, self.line_start)
		};

		let span = &bytes[start_i..target];
		let mut line = start_line;
		if self.cr_ff == 2 {
			let (exact_line, exact_start) =
				Self::locate_cr_ff(bytes, start_i, target, start_line, line_start);
			line = exact_line;
			line_start = exact_start;
		} else {
			let delta = LF_SET.count::<Utf8>(span) as u32;
			if delta != 0 {
				line += delta;
				// Most CSS rules sit a few indentation bytes after `\n`; scan
				// up to 16 bytes backwards inline before calling SIMD `rfind`.
				let back_limit = target.saturating_sub(16).max(start_i);
				let mut j = target;
				let mut found = false;
				while j > back_limit {
					j -= 1;
					if bytes[j] == b'\n' {
						line_start = j + 1;
						found = true;
						break;
					}
				}
				if !found && let Some(rel) = LF_SET.rfind::<Utf8>(&bytes[start_i..back_limit]) {
					line_start = start_i + rel + 1;
				}
			}
		}

		// Never clobber a forward cursor with a backwards error lookup.
		if !rewind {
			self.pos = target;
			self.line = line;
			self.line_start = line_start;
		}

		let col_slice = &bytes[line_start..target];
		let column = if col_slice.len() <= 16 && col_slice.iter().all(|&b| b < 0x80) {
			col_slice.len() as u32 + 1
		} else {
			xutf::transcoded_len::<Utf8, Utf16>(col_slice) as u32 + 1
		};
		SourceLocation { line, column }
	}

	#[cold]
	const fn locate_cr_ff(
		bytes: &[u8],
		mut i: usize,
		target: usize,
		mut line: u32,
		mut line_start: usize,
	) -> (u32, usize) {
		while i < target {
			let b = bytes[i];
			if b == b'\n' || b == 0x0c {
				line += 1;
				i += 1;
				line_start = i;
			} else if b == b'\r' {
				line += 1;
				i += 1;
				if i < bytes.len() && bytes[i] == b'\n' && i <= target {
					i += 1;
				}
				line_start = i;
			} else {
				i += 1;
			}
		}
		(line, line_start)
	}
}

/// CSS Syntax Level 3 tokenizer and parser.
pub struct Parser<'i> {
	src:         &'i str,
	pos:         usize,
	stop_before: Delimiter,
	at_start_of: Option<BlockType>,
	last_token:  Option<Token<'i>>,
	line_cursor: Cell<LineCursor>,
}

impl<'i> Parser<'i> {
	/// Creates a parser reading `input` from byte 0.
	#[inline]
	#[must_use]
	pub const fn new(input: &'i str) -> Self {
		Self {
			src:         input,
			pos:         0,
			stop_before: Delimiter::NONE,
			at_start_of: None,
			last_token:  None,
			line_cursor: Cell::new(LineCursor::ZERO),
		}
	}

	#[inline]
	pub(crate) const fn bytes(&self) -> &'i [u8] {
		self.src.as_bytes()
	}

	#[inline]
	pub(crate) const fn advance_one(&mut self) {
		self.pos += 1;
	}

	#[inline]
	pub(crate) const fn advance_by(&mut self, n: usize) {
		self.pos += n;
	}

	#[inline]
	pub(crate) const fn open_curly_block(&mut self) {
		self.pos += 1;
		self.at_start_of = Some(BlockType::CurlyBracket);
	}

	/// Current byte position in the root source string.
	#[inline]
	#[must_use]
	pub const fn position(&self) -> SourcePosition {
		SourcePosition(self.pos)
	}

	/// 0-based line and 1-based UTF-16 column at `pos`.
	#[inline]
	#[must_use]
	pub(crate) fn source_location_at(&self, pos: SourcePosition) -> SourceLocation {
		let mut cursor = self.line_cursor.get();
		let loc = cursor.locate(self.src.as_bytes(), pos.0);
		self.line_cursor.set(cursor);
		loc
	}

	/// 0-based line and 1-based UTF-16 column at the current position.
	#[inline]
	#[must_use]
	pub fn current_source_location(&self) -> SourceLocation {
		self.source_location_at(self.position())
	}

	/// The source text in `range`.
	#[inline]
	#[must_use]
	pub fn slice(&self, range: std::ops::Range<SourcePosition>) -> &'i str {
		&self.src[range.start.0..range.end.0]
	}

	/// The source text from `start` to the current position.
	#[inline]
	#[must_use]
	pub fn slice_from(&self, start: SourcePosition) -> &'i str {
		&self.src[start.0..self.pos]
	}

	/// Captures the current cursor so [`Self::reset`] can rewind to it.
	#[inline]
	#[must_use]
	pub const fn state(&self) -> ParserState {
		ParserState { pos: self.pos, at_start_of: self.at_start_of }
	}

	/// Rewinds the parser to a previously captured [`ParserState`].
	#[inline]
	pub const fn reset(&mut self, state: &ParserState) {
		self.pos = state.pos;
		self.at_start_of = state.at_start_of;
	}

	/// If the previous token opened a block that was not entered via
	/// [`Self::parse_nested_block`], skips that entire block.
	#[inline]
	pub(crate) fn skip_open_block(&mut self) {
		if let Some(block) = self.at_start_of.take() {
			skip_balanced_block(self.src.as_bytes(), &mut self.pos, block.close_byte());
		}
	}

	/// Returns the byte at `self.pos` if in scope (caller already skipped
	/// ws/comments).
	#[inline]
	pub(crate) fn peek_current_in_scope(&self) -> Option<u8> {
		let b = *self.src.as_bytes().get(self.pos)?;
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			None
		} else {
			Some(b)
		}
	}

	/// Returns the next byte in scope after skipping ws/comments.
	#[inline]
	pub(crate) fn peek_byte_in_scope(&mut self) -> Option<u8> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let b = *bytes.get(self.pos)?;
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			None
		} else {
			Some(b)
		}
	}

	/// Whether the next non-whitespace/comment byte could start a CSS-wide
	/// keyword (`inherit`, `initial`, `unset`, or an escaped identifier).
	#[inline]
	pub(crate) fn starts_with_css_wide_hint(&self) -> bool {
		let bytes = self.src.as_bytes();
		let mut p = self.pos;
		if let Some(block) = self.at_start_of {
			skip_balanced_block(bytes, &mut p, block.close_byte());
		}
		skip_ws_and_comments(bytes, &mut p);
		matches!(bytes.get(p), Some(b'i' | b'I' | b'u' | b'U' | b'\\'))
	}

	/// Consumes an `@keyword` if one starts right at the current position.
	#[inline]
	pub(crate) fn try_take_at_keyword(&mut self) -> Option<CowStr<'i>> {
		let bytes = self.src.as_bytes();
		if bytes.get(self.pos) == Some(&b'@') && starts_ident(bytes, self.pos + 1) {
			self.pos += 1;
			Some(consume_ident(self.src, bytes, &mut self.pos))
		} else {
			None
		}
	}

	/// If the current position starts with `<ident> <ws/comment>* ':'`, consumes
	/// the ident and colon and returns the ident; otherwise leaves the cursor
	/// unchanged and returns `None`.
	#[inline]
	pub(crate) fn try_take_ident_before_colon(&mut self) -> Option<CowStr<'i>> {
		let bytes = self.src.as_bytes();
		let start = self.pos;
		let b0 = *bytes.get(start)?;
		if token::is_ident_start(b0) {
			let mut i = start + 1;
			let len = bytes.len();
			while i < len && token::is_ident_cont(bytes[i]) {
				i += 1;
			}
			if let Some(&next) = bytes.get(i) {
				if next == b':' {
					self.pos = i + 1;
					return Some(CowStr::borrowed(&self.src[start..i]));
				}
				if next != b'\\' && next != 0 {
					let mut p = i;
					skip_ws_and_comments(bytes, &mut p);
					if bytes.get(p) == Some(&b':') {
						self.pos = p + 1;
						return Some(CowStr::borrowed(&self.src[start..i]));
					}
					return None;
				}
			} else {
				return None;
			}
		} else if b0 != b'-' && b0 != b'\\' && b0 != 0 {
			return None;
		}
		if !starts_ident(bytes, start) || (b0 == b'-' && bytes.get(start..start + 3) == Some(b"-->"))
		{
			return None;
		}
		let mut end = start;
		let name = consume_ident(self.src, bytes, &mut end);
		let mut p = end;
		skip_ws_and_comments(bytes, &mut p);
		if bytes.get(p) == Some(&b':') {
			self.pos = p + 1;
			Some(name)
		} else {
			None
		}
	}

	/// Skips to after the next depth-0 `;` (stopping before `}` or outer stop).
	#[inline]
	pub(crate) fn skip_to_after_semicolon(&mut self, stop_curly_close: bool) {
		self.skip_open_block();
		let extra = if stop_curly_close {
			STOP_CURLY_CLOSE
		} else {
			0
		};
		let stop = skip_until_stop(
			self.src.as_bytes(),
			&mut self.pos,
			self.stop_before.bits | STOP_SEMICOLON | extra,
		);
		if stop == Some(b';') {
			self.pos += 1;
		}
	}

	/// Skips whitespace and comments at the current position.
	#[inline]
	pub fn skip_whitespace(&mut self) {
		self.skip_open_block();
		skip_ws_and_comments(self.src.as_bytes(), &mut self.pos);
	}

	/// Whether no more non-whitespace/non-comment tokens remain in the current
	/// scope. Does not modify the parser position.
	#[inline]
	pub fn is_exhausted(&mut self) -> bool {
		let bytes = self.src.as_bytes();
		let mut p = self.pos;
		if let Some(block) = self.at_start_of {
			skip_balanced_block(bytes, &mut p, block.close_byte());
		}
		skip_ws_and_comments(bytes, &mut p);
		match bytes.get(p) {
			None => true,
			Some(&b) => (STOP_MASK[b as usize] & self.stop_before.bits) != 0,
		}
	}

	/// Succeeds only when no tokens remain in the current scope.
	#[inline]
	pub fn expect_exhausted(&mut self) -> Result<(), BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Ok(());
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Ok(());
		}
		let mut err_pos = self.pos;
		match next_token(self.src, bytes, &mut err_pos) {
			Some(tok) => Err(BasicParseError::UnexpectedToken(tok.kind_name())),
			None => Ok(()),
		}
	}

	/// Reads the next raw token directly (for flat iterative token walkers like
	/// `tokens_contain` and `rewrite_urls` that visit inside blocks without
	/// recursion).
	#[inline]
	pub(crate) fn next_raw_token(&mut self) -> Option<Token<'i>> {
		next_token(self.src, self.src.as_bytes(), &mut self.pos)
	}

	/// Reads the next token by value without caching in `last_token`.
	#[inline]
	pub(crate) fn next_owned(&mut self) -> Result<Token<'i>, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		let token = next_token(self.src, bytes, &mut self.pos).ok_or(BasicParseError::EndOfInput)?;
		self.at_start_of = BlockType::from_token(&token);
		Ok(token)
	}

	/// Reads the next token by value, preserving whitespace while skipping
	/// comments.
	#[inline]
	pub(crate) fn next_including_whitespace_owned(&mut self) -> Result<Token<'i>, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		let token = next_token(self.src, bytes, &mut self.pos).ok_or(BasicParseError::EndOfInput)?;
		self.at_start_of = BlockType::from_token(&token);
		Ok(token)
	}

	/// Reads the next token, skipping whitespace and comments.
	#[inline]
	#[allow(
		clippy::should_implement_trait,
		reason = "CSS parser cursor returning borrowed token slices, not Iterator"
	)]
	pub fn next(&mut self) -> Result<&Token<'i>, BasicParseError> {
		let token = self.next_owned()?;
		Ok(self.last_token.insert(token))
	}

	/// Reads the next token, preserving whitespace tokens while skipping
	/// comments.
	#[inline]
	pub fn next_including_whitespace(&mut self) -> Result<&Token<'i>, BasicParseError> {
		let token = self.next_including_whitespace_owned()?;
		Ok(self.last_token.insert(token))
	}

	/// Reads the next token, preserving both whitespace and comments.
	#[inline]
	pub fn next_including_whitespace_and_comments(&mut self) -> Result<&Token<'i>, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		let token = next_token(self.src, bytes, &mut self.pos).ok_or(BasicParseError::EndOfInput)?;
		self.at_start_of = BlockType::from_token(&token);
		Ok(self.last_token.insert(token))
	}

	/// Runs `thing`, rewinding the parser on `Err`.
	#[inline]
	pub fn try_parse<F, T, E>(&mut self, thing: F) -> Result<T, E>
	where
		F: FnOnce(&mut Self) -> Result<T, E>,
	{
		let state = self.state();
		let result = thing(self);
		if result.is_err() {
			self.reset(&state);
		}
		result
	}

	/// Runs `parse` and requires the entire current scope to be consumed.
	#[inline]
	pub fn parse_entirely<F, T, E>(&mut self, parse: F) -> Result<T, ParseError<E>>
	where
		F: FnOnce(&mut Self) -> Result<T, ParseError<E>>,
	{
		let result = parse(self)?;
		self.expect_exhausted()?;
		Ok(result)
	}

	/// Parses the contents of the block opened by the immediately preceding
	/// `Function`, `ParenthesisBlock`, `SquareBracketBlock`, or
	/// `CurlyBracketBlock` token, consuming through the matching closing token.
	#[inline]
	pub fn parse_nested_block<F, T, E>(&mut self, parse: F) -> Result<T, ParseError<E>>
	where
		F: FnOnce(&mut Self) -> Result<T, ParseError<E>>,
	{
		let block = self
			.at_start_of
			.take()
			.expect("parse_nested_block called without an immediately preceding block token");
		let close_byte = block.close_byte();
		let mut nested = Self {
			src:         self.src,
			pos:         self.pos,
			stop_before: Delimiter::from_block(block),
			at_start_of: None,
			last_token:  None,
			line_cursor: Cell::new(self.line_cursor.get()),
		};
		let mut result = parse(&mut nested);
		nested.skip_open_block();
		let bytes = self.src.as_bytes();
		if result.is_ok() {
			if let Err(e) = nested.expect_exhausted() {
				result = Err(e.into());
				let stop = skip_until_stop(bytes, &mut nested.pos, nested.stop_before.bits);
				if stop == Some(close_byte) {
					nested.pos += 1;
				}
			} else if bytes.get(nested.pos) == Some(&close_byte) {
				nested.pos += 1;
			}
		} else {
			let stop = skip_until_stop(bytes, &mut nested.pos, nested.stop_before.bits);
			if stop == Some(close_byte) {
				nested.pos += 1;
			}
		}
		self.pos = nested.pos;
		self.line_cursor.set(nested.line_cursor.get());
		result
	}

	/// Parses a sub-slice stopping right before any unnested token matching
	/// `delimiters`, without consuming the delimiter.
	#[inline]
	pub fn parse_until_before<F, T, E>(
		&mut self,
		delimiters: Delimiter,
		parse: F,
	) -> Result<T, ParseError<E>>
	where
		F: FnOnce(&mut Self) -> Result<T, ParseError<E>>,
	{
		self.skip_open_block();
		let mut sub = Self {
			src:         self.src,
			pos:         self.pos,
			stop_before: self.stop_before | delimiters,
			at_start_of: None,
			last_token:  None,
			line_cursor: Cell::new(self.line_cursor.get()),
		};
		let mut result = parse(&mut sub);
		sub.skip_open_block();
		if result.is_ok() {
			if let Err(e) = sub.expect_exhausted() {
				result = Err(e.into());
				let _ = skip_until_stop(self.src.as_bytes(), &mut sub.pos, sub.stop_before.bits);
			}
		} else {
			let _ = skip_until_stop(self.src.as_bytes(), &mut sub.pos, sub.stop_before.bits);
		}
		self.pos = sub.pos;
		self.line_cursor.set(sub.line_cursor.get());
		result
	}

	/// Like [`Self::parse_until_before`], additionally consuming the matched
	/// delimiter from `delimiters` (never an outer stop delimiter).
	#[inline]
	pub fn parse_until_after<F, T, E>(
		&mut self,
		delimiters: Delimiter,
		parse: F,
	) -> Result<T, ParseError<E>>
	where
		F: FnOnce(&mut Self) -> Result<T, ParseError<E>>,
	{
		let result = self.parse_until_before(delimiters, parse);
		if let Some(&b) = self.src.as_bytes().get(self.pos)
			&& (STOP_MASK[b as usize] & delimiters.bits) != 0
		{
			self.pos += 1;
			if b == b'{' {
				self.at_start_of = Some(BlockType::CurlyBracket);
			}
		}
		result
	}

	/// Scans one declaration value directly in the active rule body (stopping
	/// at `;`, `}` when `stop_curly_close`, or outer stop) in a single pass.
	#[inline]
	pub(crate) fn scan_raw_declaration_value(
		&mut self,
		stop_mask_extra: u8,
		abort_on_bare_curly: bool,
	) -> Result<RawDeclValue<'i>, crate::diagnostic::Cause<'i>> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let start = self.pos;
		let stop_mask = self.stop_before.bits | stop_mask_extra;
		let scanned = scan_decl_value(self.src, bytes, start, stop_mask, abort_on_bare_curly);
		self.pos = scanned.end_pos;
		if scanned.aborted_at_curly {
			return Ok(RawDeclValue {
				raw:                 "",
				important:           false,
				has_curly_block:     true,
				has_paren_or_escape: scanned.has_paren_or_escape,
				aborted_at_curly:    true,
			});
		}
		if scanned.stray_bang {
			return Err(crate::diagnostic::Cause::Key("error.unexpected_in_value"));
		}
		let trimmed_len = token::CSS_WS
			.trim_end::<Utf8>(&bytes[start..scanned.value_end])
			.len();
		let raw = &self.src[start..start + trimmed_len];
		Ok(RawDeclValue {
			raw,
			important: scanned.important,
			has_curly_block: scanned.has_curly_block,
			has_paren_or_escape: scanned.has_paren_or_escape,
			aborted_at_curly: false,
		})
	}

	/// Parses a non-empty comma-separated list of items.
	#[inline]
	pub fn parse_comma_separated<F, T, E>(
		&mut self,
		mut parse_one: F,
	) -> Result<Vec<T>, ParseError<E>>
	where
		F: FnMut(&mut Self) -> Result<T, ParseError<E>>,
	{
		let mut values = Vec::with_capacity(1);
		loop {
			self.skip_whitespace();
			values.push(self.parse_until_before(Delimiter::COMMA, &mut parse_one)?);
			if self.src.as_bytes().get(self.pos) == Some(&b',') {
				self.pos += 1;
			} else {
				return Ok(values);
			}
		}
	}

	// -----------------------------------------------------------------------
	// Fast direct `expect_*` primitives
	// -----------------------------------------------------------------------

	/// Expects an identifier and returns a borrow to it.
	#[inline]
	pub fn expect_ident(&mut self) -> Result<&CowStr<'i>, BasicParseError> {
		match self.next()? {
			Token::Ident(s) => Ok(s),
			other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
		}
	}

	/// Expects an identifier and returns it owned/borrowed without caching.
	#[inline]
	pub fn expect_ident_cloned(&mut self) -> Result<CowStr<'i>, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if starts_ident(bytes, self.pos)
			&& !(b == b'-'
				&& (starts_number(bytes, self.pos)
					|| bytes.get(self.pos + 1..self.pos + 3) == Some(b"->")))
		{
			let saved = self.pos;
			let ident = consume_ident(self.src, bytes, &mut self.pos);
			if bytes.get(self.pos) != Some(&b'(') {
				return Ok(ident);
			}
			self.pos = saved;
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(Token::Ident(s)) => Ok(s),
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects an identifier matching `expected` ASCII case-insensitively.
	#[inline]
	pub fn expect_ident_matching(&mut self, expected: &str) -> Result<(), BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if starts_ident(bytes, self.pos)
			&& !(b == b'-'
				&& (starts_number(bytes, self.pos)
					|| bytes.get(self.pos + 1..self.pos + 3) == Some(b"->")))
		{
			let saved = self.pos;
			if try_consume_ident_matching(self.src, bytes, &mut self.pos, expected)
				&& bytes.get(self.pos) != Some(&b'(')
			{
				return Ok(());
			}
			self.pos = saved;
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(Token::Ident(s)) if s.eq_ignore_ascii_case(expected) => Ok(()),
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects either an identifier or a quoted string.
	#[inline]
	pub fn expect_ident_or_string(&mut self) -> Result<&CowStr<'i>, BasicParseError> {
		match self.next()? {
			Token::Ident(s) | Token::QuotedString(s) => Ok(s),
			other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
		}
	}

	/// Expects a quoted string and returns a borrow to it.
	#[inline]
	pub fn expect_string(&mut self) -> Result<&CowStr<'i>, BasicParseError> {
		match self.next()? {
			Token::QuotedString(s) => Ok(s),
			other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
		}
	}

	/// Expects a quoted string and returns it without touching `last_token`.
	#[inline]
	pub fn expect_string_cloned(&mut self) -> Result<CowStr<'i>, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if b == b'"' || b == b'\'' {
			self.pos += 1;
			return match consume_string(self.src, bytes, &mut self.pos, b) {
				Token::QuotedString(s) => Ok(s),
				other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
			};
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects a `url(…)` token (unquoted or quoted `url("…")`).
	#[inline]
	pub fn expect_url(&mut self) -> Result<CowStr<'i>, BasicParseError> {
		match self.next_owned()? {
			Token::UnquotedUrl(url) => Ok(url),
			Token::Function(name) if name.eq_ignore_ascii_case("url") => self
				.parse_nested_block(|i| i.expect_string_cloned().map_err(ParseError::<()>::from))
				.map_err(|e| match e {
					ParseError::Basic(b) => b,
					ParseError::Custom(()) => BasicParseError::EndOfInput,
				}),
			other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
		}
	}

	/// Expects a function token (`name(`) and returns a borrow to its name.
	#[inline]
	pub fn expect_function(&mut self) -> Result<&CowStr<'i>, BasicParseError> {
		match self.next()? {
			Token::Function(name) => Ok(name),
			other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
		}
	}

	/// Expects a function token whose name matches `expected` ASCII
	/// case-insensitively.
	#[inline]
	pub fn expect_function_matching(&mut self, expected: &str) -> Result<(), BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if starts_ident(bytes, self.pos)
			&& !(b == b'-'
				&& (starts_number(bytes, self.pos)
					|| bytes.get(self.pos + 1..self.pos + 3) == Some(b"->")))
		{
			let saved = self.pos;
			if try_consume_ident_matching(self.src, bytes, &mut self.pos, expected)
				&& bytes.get(self.pos) == Some(&b'(')
			{
				if expected.eq_ignore_ascii_case("url") {
					let mut peek = self.pos + 1;
					skip_ws(bytes, &mut peek);
					if matches!(bytes.get(peek), Some(b'"' | b'\'')) {
						self.pos += 1;
						self.at_start_of = Some(BlockType::Parenthesis);
						return Ok(());
					}
					self.pos = saved;
				} else {
					self.pos += 1;
					self.at_start_of = Some(BlockType::Parenthesis);
					return Ok(());
				}
			} else {
				self.pos = saved;
			}
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(Token::Function(s)) if s.eq_ignore_ascii_case(expected) => {
				self.at_start_of = Some(BlockType::Parenthesis);
				Ok(())
			},
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects a bare `<number>` token.
	#[inline]
	pub fn expect_number(&mut self) -> Result<f32, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if starts_number(bytes, self.pos) {
			let saved = self.pos;
			let n = consume_number(self.src, bytes, &mut self.pos);
			if !starts_ident(bytes, self.pos) && bytes.get(self.pos) != Some(&b'%') {
				return Ok(n.value_f32);
			}
			self.pos = saved;
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects a bare `<integer>` token.
	#[inline]
	pub fn expect_integer(&mut self) -> Result<i32, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if starts_number(bytes, self.pos) {
			let saved = self.pos;
			let n = consume_number(self.src, bytes, &mut self.pos);
			if let Some(iv) = n.int_value
				&& !starts_ident(bytes, self.pos)
				&& bytes.get(self.pos) != Some(&b'%')
			{
				return Ok(iv);
			}
			self.pos = saved;
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects a `<percentage>` token and returns its unit fraction (`50%` →
	/// `0.5`).
	#[inline]
	pub fn expect_percentage(&mut self) -> Result<f32, BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if starts_number(bytes, self.pos) {
			let saved = self.pos;
			let n = consume_number(self.src, bytes, &mut self.pos);
			if bytes.get(self.pos) == Some(&b'%') {
				self.pos += 1;
				return Ok((n.value_f64 / 100.0) as f32);
			}
			self.pos = saved;
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	/// Expects `:`.
	#[inline]
	pub fn expect_colon(&mut self) -> Result<(), BasicParseError> {
		self.expect_single_byte(b':')
	}

	/// Expects `,`.
	#[inline]
	pub fn expect_comma(&mut self) -> Result<(), BasicParseError> {
		self.expect_single_byte(b',')
	}

	/// Expects `;`.
	#[inline]
	pub fn expect_semicolon(&mut self) -> Result<(), BasicParseError> {
		self.expect_single_byte(b';')
	}

	/// Expects `(` and marks a parenthesis block open for
	/// [`Self::parse_nested_block`].
	#[inline]
	pub fn expect_parenthesis_block(&mut self) -> Result<(), BasicParseError> {
		self.expect_single_byte(b'(')?;
		self.at_start_of = Some(BlockType::Parenthesis);
		Ok(())
	}

	/// Expects `Token::Delim(expected)`.
	#[inline]
	pub fn expect_delim(&mut self, expected: char) -> Result<(), BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if expected.is_ascii() {
			let target = expected as u8;
			if b == target
				&& match target {
					b'/' => bytes.get(self.pos + 1) != Some(&b'*'),
					b'=' | b'>' | b'&' | b'?' | b'!' | b'%' => true,
					b'<' => bytes.get(self.pos + 1..self.pos + 4) != Some(b"!--"),
					b'*' | b'~' | b'|' | b'^' | b'$' => bytes.get(self.pos + 1) != Some(&b'='),
					b'.' => !bytes.get(self.pos + 1).is_some_and(|&c| token::is_digit(c)),
					b'+' => !starts_number(bytes, self.pos),
					b'-' => {
						!starts_number(bytes, self.pos)
							&& bytes.get(self.pos + 1..self.pos + 3) != Some(b"->")
							&& !starts_ident(bytes, self.pos)
					},
					_ => false,
				} {
				self.pos += 1;
				return Ok(());
			}
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(Token::Delim(c)) if c == expected => Ok(()),
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}

	#[inline]
	fn expect_single_byte(&mut self, expected: u8) -> Result<(), BasicParseError> {
		self.skip_open_block();
		let bytes = self.src.as_bytes();
		skip_ws_and_comments(bytes, &mut self.pos);
		let Some(&b) = bytes.get(self.pos) else {
			return Err(BasicParseError::EndOfInput);
		};
		if (STOP_MASK[b as usize] & self.stop_before.bits) != 0 {
			return Err(BasicParseError::EndOfInput);
		}
		if b == expected {
			self.pos += 1;
			return Ok(());
		}
		match next_token(self.src, bytes, &mut self.pos) {
			Some(other) => {
				self.at_start_of = BlockType::from_token(&other);
				Err(BasicParseError::UnexpectedToken(other.kind_name()))
			},
			None => Err(BasicParseError::EndOfInput),
		}
	}
}

/// Parses `!important` (optional whitespace/comments between `!` and
/// `important`).
#[inline]
pub fn parse_important(input: &mut Parser<'_>) -> Result<(), BasicParseError> {
	input.expect_delim('!')?;
	input.expect_ident_matching("important")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn lazy_source_location_handles_lf_crlf_ff_and_utf16() {
		let src = "a\nb\r\nc\x0c😀x";
		let p = Parser::new(src);
		assert_eq!(p.source_location_at(SourcePosition(0)), SourceLocation { line: 0, column: 1 });
		assert_eq!(p.source_location_at(SourcePosition(2)), SourceLocation { line: 1, column: 1 });
		assert_eq!(p.source_location_at(SourcePosition(5)), SourceLocation { line: 2, column: 1 });
		assert_eq!(p.source_location_at(SourcePosition(7)), SourceLocation { line: 3, column: 1 });
		assert_eq!(p.source_location_at(SourcePosition(11)), SourceLocation { line: 3, column: 3 });
		assert_eq!(p.source_location_at(SourcePosition(2)), SourceLocation { line: 1, column: 1 });
	}
}
