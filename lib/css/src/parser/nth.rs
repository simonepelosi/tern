//! CSS Syntax Level 3 §6 `An+B` microsyntax parser (`:nth-child(…)` etc.).

use super::{BasicParseError, Parser, Token};

/// Parses an `An+B` expression, stopping before any trailing tokens (such as
/// `of <selector-list>`).
pub fn parse_nth(input: &mut Parser<'_>) -> Result<(i32, i32), BasicParseError> {
	match input.next_owned()? {
		Token::Number { int_value: Some(b), .. } => Ok((0, b)),
		Token::Dimension { int_value: Some(a), unit, .. } => parse_n_suffix(input, a, &unit),
		Token::Ident(ident) => {
			if ident.eq_ignore_ascii_case("even") {
				Ok((2, 0))
			} else if ident.eq_ignore_ascii_case("odd") {
				Ok((2, 1))
			} else if let Some(rest) = ident.strip_prefix('-') {
				parse_n_suffix(input, -1, rest)
			} else {
				parse_n_suffix(input, 1, &ident)
			}
		},
		Token::Delim('+') => match input.next_including_whitespace_owned()? {
			Token::Ident(ident) => parse_n_suffix(input, 1, &ident),
			other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
		},
		other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
	}
}

/// Handles the `n`, `n-`, or `n-<digits>` part after `a` has been read.
fn parse_n_suffix(
	input: &mut Parser<'_>,
	a: i32,
	unit: &str,
) -> Result<(i32, i32), BasicParseError> {
	let Some(rest) = unit.strip_prefix(['n', 'N']) else {
		return Err(BasicParseError::UnexpectedToken("identifier"));
	};
	if rest.is_empty() {
		let b = parse_optional_b(input)?;
		return Ok((a, b));
	}
	if rest == "-" {
		let b = parse_unsigned_integer(input)?;
		return Ok((a, b.saturating_neg()));
	}
	if let Some(digits) = rest.strip_prefix('-')
		&& !digits.is_empty()
		&& digits.bytes().all(|b| b.is_ascii_digit())
	{
		return Ok((a, parse_digits_neg(digits)));
	}
	Err(BasicParseError::UnexpectedToken("identifier"))
}

/// Parses an optional `+ B` / `- B` / `+B` / `-B` offset after `An`.
fn parse_optional_b(input: &mut Parser<'_>) -> Result<i32, BasicParseError> {
	let state = input.state();
	let Ok(token) = input.next_owned() else {
		return Ok(0);
	};
	match token {
		Token::Number { has_sign: true, int_value: Some(b), .. } => Ok(b),
		Token::Delim('+') => parse_unsigned_integer(input),
		Token::Delim('-') => parse_unsigned_integer(input).map(i32::saturating_neg),
		_ => {
			input.reset(&state);
			Ok(0)
		},
	}
}

/// Parses an unsigned integer token (`!has_sign`).
fn parse_unsigned_integer(input: &mut Parser<'_>) -> Result<i32, BasicParseError> {
	match input.next_owned()? {
		Token::Number { has_sign: false, int_value: Some(v), .. } => Ok(v),
		other => Err(BasicParseError::UnexpectedToken(other.kind_name())),
	}
}

/// Parses ASCII digits into a negated `i32` (saturating to `i32::MIN`).
fn parse_digits_neg(digits: &str) -> i32 {
	let mut acc: u64 = 0;
	for b in digits.bytes() {
		acc = acc.saturating_mul(10).saturating_add(u64::from(b - b'0'));
		if acc >= i32::MIN.unsigned_abs() as u64 {
			return i32::MIN;
		}
	}
	-(acc as i32)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn nth(s: &str) -> Result<(i32, i32), BasicParseError> {
		let mut p = Parser::new(s);
		let res = parse_nth(&mut p)?;
		p.expect_exhausted()?;
		Ok(res)
	}

	#[test]
	fn parses_every_valid_an_plus_b_form() {
		let cases = [
			("odd", (2, 1)),
			("ODD", (2, 1)),
			("even", (2, 0)),
			("Even", (2, 0)),
			("3", (0, 3)),
			("+3", (0, 3)),
			("-3", (0, -3)),
			("0", (0, 0)),
			("n", (1, 0)),
			("+n", (1, 0)),
			("-n", (-1, 0)),
			("2n", (2, 0)),
			("+2n", (2, 0)),
			("-2n", (-2, 0)),
			("0n", (0, 0)),
			("2n+1", (2, 1)),
			("2n+ 1", (2, 1)),
			("2n + 1", (2, 1)),
			("2n +1", (2, 1)),
			("2n-1", (2, -1)),
			("2n - 1", (2, -1)),
			("2n -1", (2, -1)),
			("2n- 1", (2, -1)),
			("+n- 2", (1, -2)),
			("-n+6", (-1, 6)),
			("-n- 3", (-1, -3)),
			("-n-3", (-1, -3)),
			("+3n-2", (3, -2)),
			("3n + 0", (3, 0)),
			("0n+5", (0, 5)),
		];
		for (src, expected) in cases {
			assert_eq!(nth(src), Ok(expected), "{src}");
		}
	}

	#[test]
	fn rejects_malformed_an_plus_b_forms() {
		for bad in [
			"", "2x", "2.5n", "1.5", "+ n", "2n + -1", "2n - -1", "2n +-1", "2n -+1", "2n+ -1", "2n-",
			"n-a", "2n-1px",
		] {
			assert!(nth(bad).is_err(), "should fail: {bad}");
		}
	}

	#[test]
	fn leaves_trailing_of_selector_unread() {
		let mut p = Parser::new("2n+1 of .a");
		assert_eq!(parse_nth(&mut p), Ok((2, 1)));
		assert!(p.expect_ident_matching("of").is_ok());
	}
}
