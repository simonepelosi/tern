//! Grammar errors borrow the input, so a failed alternative only records its
//! cause. The public extension API owns errors that can outlive its parser.

use std::fmt;

use crate::{
	i18n::{t, tf},
	parser::{CowStr, ParseError, Token},
};

/// The result of parsing a component in a registered grammar.
pub type PResult<T> = Result<T, ParseError<GrammarError>>;

/// A custom error returned by a registered grammar.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct GrammarError(Cause<'static>);

/// Builds a custom error for an extension grammar with an already owned
/// message.
pub fn invalid<T>(message: impl Into<String>) -> PResult<T> {
	Err(ParseError::custom(GrammarError(Cause::Message(message.into()))))
}

/// A built-in grammar result whose diagnostics can borrow the input.
pub type ResultAt<'i, T> = Result<T, ParseError<Cause<'i>>>;

/// A token fragment owned by a returned extension error. Short fragments such
/// as CSS keywords and units fit inline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fragment {
	Inline { bytes: [u8; 23], len: u8 },
	Owned(String),
}

impl From<&str> for Fragment {
	fn from(text: &str) -> Self {
		let mut bytes = [0; 23];
		if let Some(dst) = bytes.get_mut(..text.len()) {
			dst.copy_from_slice(text.as_bytes());
			Self::Inline { bytes, len: text.len() as u8 }
		} else {
			Self::Owned(text.to_owned())
		}
	}
}

impl Fragment {
	fn as_str(&self) -> &str {
		match self {
			Self::Inline { bytes, len } => std::str::from_utf8(&bytes[..usize::from(*len)])
				.expect("inline fragments are copied from strings"),
			Self::Owned(s) => s,
		}
	}
}

/// Raw text for a diagnostic argument, optionally folded on display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Text<'i> {
	Borrowed(&'i str),
	Owned(String),
	Token(CowStr<'i>),
	Lowercase(CowStr<'i>),
	Fragment(Fragment, bool),
}

impl<'i> From<&'i str> for Text<'i> {
	fn from(value: &'i str) -> Self {
		Self::Borrowed(value)
	}
}

impl From<String> for Text<'_> {
	fn from(value: String) -> Self {
		Self::Owned(value)
	}
}

impl<'i> From<CowStr<'i>> for Text<'i> {
	fn from(value: CowStr<'i>) -> Self {
		Self::Token(value)
	}
}

impl Text<'_> {
	fn with_str<R>(&self, f: impl FnOnce(&str) -> R) -> R {
		match self {
			Self::Borrowed(s) => f(s),
			Self::Owned(s) => f(s),
			Self::Token(s) => f(s),
			Self::Lowercase(s) => f(&s.to_ascii_lowercase()),
			Self::Fragment(s, true) => f(&s.as_str().to_ascii_lowercase()),
			Self::Fragment(s, false) => f(s.as_str()),
		}
	}

	fn into_owned(self) -> Text<'static> {
		match self {
			Self::Borrowed(s) => Text::Fragment(s.into(), false),
			Self::Owned(s) => Text::Owned(s),
			Self::Token(s) => Text::Fragment(s.as_ref().into(), false),
			Self::Lowercase(s) => Text::Fragment(s.as_ref().into(), true),
			Self::Fragment(s, lowercase) => Text::Fragment(s, lowercase),
		}
	}
}

/// The data needed to display a grammar failure.
#[derive(Clone, Debug, PartialEq)]
pub enum Cause<'i> {
	Message(String),
	Literal(&'static str),
	Key(&'static str),
	Argument(&'static (&'static str, &'static str), Text<'i>),
	MathFunction(&'static str, Text<'i>),
	GridSpan(i32),
	Thickening(i32),
	Unexpected(Token<'i>),
	UnexpectedRaw(&'static str, Fragment),
	UnexpectedDimension {
		has_sign:  bool,
		value:     f32,
		int_value: Option<i32>,
		unit:      Fragment,
	},
}

impl fmt::Display for Cause<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Message(s) => f.write_str(s),
			Self::Literal(s) => f.write_str(s),
			Self::Key(key) => f.write_str(&t(key)),
			Self::Argument((key, arg), value) => {
				value.with_str(|s| f.write_str(&tf(key, &[(*arg, s.into())])))
			},
			Self::MathFunction(detail, name) => name.with_str(|name| {
				f.write_str(&stencil_i18n::tr!(
					"error.unsupported_math_function_2",
					detail = *detail,
					name = name
				))
			}),
			Self::GridSpan(n) => {
				f.write_str(&stencil_i18n::tr!("error.a_grid_line_span_must_be_1_65535", n = *n))
			},
			Self::Thickening(strength) => f.write_str(&stencil_i18n::tr!(
				"error.thickening_strength_is_outside_0_255",
				strength = strength.to_string()
			)),
			Self::Unexpected(token) => {
				f.write_str(&stencil_i18n::tr!("error.unexpected", token = format!("{token:?}")))
			},
			Self::UnexpectedRaw(kind, text) => f.write_str(&stencil_i18n::tr!(
				"error.unexpected",
				token = format!("{kind}({:?})", text.as_str())
			)),
			Self::UnexpectedDimension { has_sign, value, int_value, unit } => {
				let token = Token::Dimension {
					has_sign:  *has_sign,
					value:     *value,
					int_value: *int_value,
					unit:      unit.as_str().into(),
				};
				f.write_str(&stencil_i18n::tr!("error.unexpected", token = format!("{token:?}")))
			},
		}
	}
}

impl From<GrammarError> for Cause<'_> {
	fn from(error: GrammarError) -> Self {
		error.0
	}
}

impl From<Cause<'_>> for GrammarError {
	fn from(cause: Cause<'_>) -> Self {
		use Cause::*;
		Self(match cause {
			Message(message) => Message(message),
			Literal(message) => Literal(message),
			Key(key) => Key(key),
			Argument(message, value) => Argument(message, value.into_owned()),
			MathFunction(detail, name) => MathFunction(detail, name.into_owned()),
			GridSpan(n) => GridSpan(n),
			Thickening(strength) => Thickening(strength),
			Unexpected(token) => own_token(token),
			UnexpectedRaw(kind, text) => UnexpectedRaw(kind, text),
			UnexpectedDimension { has_sign, value, int_value, unit } => {
				UnexpectedDimension { has_sign, value, int_value, unit }
			},
		})
	}
}

fn own_token(token: Token<'_>) -> Cause<'static> {
	use Token::*;

	macro_rules! fragment {
		($kind:ident, $s:expr) => {
			return Cause::UnexpectedRaw(stringify!($kind), Fragment::from($s))
		};
	}

	Cause::Unexpected(match token {
		Ident(s) => fragment!(Ident, s.as_ref()),
		AtKeyword(s) => fragment!(AtKeyword, s.as_ref()),
		Hash(s) => fragment!(Hash, s.as_ref()),
		IDHash(s) => fragment!(IDHash, s.as_ref()),
		QuotedString(s) => fragment!(QuotedString, s.as_ref()),
		UnquotedUrl(s) => fragment!(UnquotedUrl, s.as_ref()),
		Function(s) => fragment!(Function, s.as_ref()),
		BadUrl(s) => fragment!(BadUrl, s.as_ref()),
		BadString(s) => fragment!(BadString, s.as_ref()),
		WhiteSpace(s) => fragment!(WhiteSpace, s),
		Comment(s) => fragment!(Comment, s),
		Dimension { has_sign, value, int_value, unit } => {
			return Cause::UnexpectedDimension {
				has_sign,
				value,
				int_value,
				unit: unit.as_ref().into(),
			};
		},
		Number { has_sign, value, int_value } => Number { has_sign, value, int_value },
		Percentage { has_sign, unit_value, int_value } => {
			Percentage { has_sign, unit_value, int_value }
		},
		Delim(c) => Delim(c),
		Colon => Colon,
		Semicolon => Semicolon,
		Comma => Comma,
		IncludeMatch => IncludeMatch,
		DashMatch => DashMatch,
		PrefixMatch => PrefixMatch,
		SuffixMatch => SuffixMatch,
		SubstringMatch => SubstringMatch,
		CDO => CDO,
		CDC => CDC,
		ParenthesisBlock => ParenthesisBlock,
		SquareBracketBlock => SquareBracketBlock,
		CurlyBracketBlock => CurlyBracketBlock,
		CloseParenthesis => CloseParenthesis,
		CloseSquareBracket => CloseSquareBracket,
		CloseCurlyBracket => CloseCurlyBracket,
	})
}

macro_rules! reject {
	($key:literal $(,)?) => {
		Err($crate::parser::ParseError::custom($crate::diagnostic::Cause::Key($key)))
	};
	($key:literal, $arg:ident = $text:expr $(,)?) => {
		Err($crate::parser::ParseError::custom($crate::diagnostic::Cause::Argument(
			&($key, stringify!($arg)),
			$crate::diagnostic::Text::from($text),
		)))
	};
}
pub(crate) use reject;

/// Records the token that did not fit the active grammar.
pub fn unexpected<T>(token: Token<'_>) -> ResultAt<'_, T> {
	Err(ParseError::custom(Cause::Unexpected(token)))
}

#[cfg(test)]
mod tests {
	use crate::parser::Token;

	#[test]
	fn unexpected_token_message() {
		stencil_i18n::with_locale(stencil_i18n::Locale::EN, || {
			let error = super::unexpected::<()>(Token::Ident("bogus".into())).unwrap_err();
			assert_eq!(error.to_string(), "unexpected Ident(\"bogus\")");
			assert_eq!(error.into::<super::GrammarError>().to_string(), "unexpected Ident(\"bogus\")");
		});
	}
}
