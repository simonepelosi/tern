//! CSSOM §2.1 identifier and string escaping accelerated by `xutf::UnitSet`.

use std::fmt;

use xutf::{UnitSet, Utf8};

/// Bytes that require escaping inside a double-quoted CSS string.
const STRING_SPECIAL: UnitSet =
	UnitSet::from_ranges(&[0x00..=0x1f, b'"'..=b'"', b'\\'..=b'\\', 0x7f..=0x7f]);

/// Escapes the inner contents of a double-quoted CSS string without the outer
/// quotes.
pub fn serialize_string_contents(value: &str, dest: &mut impl fmt::Write) -> fmt::Result {
	let bytes = value.as_bytes();
	let mut i = 0;
	while let Some(rel) = STRING_SPECIAL.find::<Utf8>(&bytes[i..]) {
		let hit = i + rel;
		if i < hit {
			dest.write_str(&value[i..hit])?;
		}
		match bytes[hit] {
			0 => dest.write_str("\u{FFFD}")?,
			b'"' => dest.write_str(r#"\""#)?,
			b'\\' => dest.write_str(r"\\")?,
			b => write_hex_escape(b, dest)?,
		}
		i = hit + 1;
	}
	if i < bytes.len() {
		dest.write_str(&value[i..])?;
	}
	Ok(())
}

/// Writes `value` as a double-quoted, escaped CSS string literal.
pub fn serialize_string(value: &str, dest: &mut impl fmt::Write) -> fmt::Result {
	dest.write_str("\"")?;
	serialize_string_contents(value, dest)?;
	dest.write_str("\"")
}

/// Writes `value` as a CSS name (identifier payload without leading-digit
/// escaping, used for `#hash` tokens and identifier suffixes).
pub fn serialize_name(value: &str, dest: &mut impl fmt::Write) -> fmt::Result {
	let bytes = value.as_bytes();
	let mut start = 0;
	let mut i = 0;
	while i < bytes.len() {
		let b = bytes[i];
		if b >= 0x80 || b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
			i += 1;
			continue;
		}
		if start < i {
			dest.write_str(&value[start..i])?;
		}
		match b {
			0 => dest.write_str("\u{FFFD}")?,
			0x01..=0x1f | 0x7f => write_hex_escape(b, dest)?,
			_ => {
				dest.write_char('\\')?;
				dest.write_char(char::from(b))?;
			},
		}
		i += 1;
		start = i;
	}
	if start < bytes.len() {
		dest.write_str(&value[start..])?;
	}
	Ok(())
}

/// Writes `value` as a CSS identifier, escaping characters per CSSOM §2.1.
pub fn serialize_identifier(value: &str, dest: &mut impl fmt::Write) -> fmt::Result {
	if value.is_empty() {
		return Ok(());
	}
	if value == "-" {
		return dest.write_str(r"\-");
	}
	let bytes = value.as_bytes();
	let i = if bytes[0] == b'-' {
		if bytes.get(1) == Some(&b'-') {
			dest.write_str("--")?;
			2
		} else if bytes.get(1).is_some_and(u8::is_ascii_digit) {
			dest.write_str("-")?;
			write_hex_escape(bytes[1], dest)?;
			2
		} else {
			dest.write_str("-")?;
			1
		}
	} else if bytes[0].is_ascii_digit() {
		write_hex_escape(bytes[0], dest)?;
		1
	} else {
		0
	};
	serialize_name(&value[i..], dest)
}

/// Writes `\<lowercase hex> ` for an ASCII byte (`0x01..=0x7f`).
#[inline]
fn write_hex_escape(byte: u8, dest: &mut impl fmt::Write) -> fmt::Result {
	write!(dest, "\\{byte:x} ")
}

#[cfg(test)]
mod tests {
	use super::{serialize_identifier, serialize_string};

	fn ident(s: &str) -> String {
		let mut out = String::new();
		serialize_identifier(s, &mut out).unwrap();
		out
	}

	fn quoted(s: &str) -> String {
		let mut out = String::new();
		serialize_string(s, &mut out).unwrap();
		out
	}

	#[test]
	fn identifiers_follow_cssom_escaping_rules() {
		assert_eq!(ident(""), "");
		assert_eq!(ident("foo-bar_123"), "foo-bar_123");
		assert_eq!(ident("-"), r"\-");
		assert_eq!(ident("--"), "--");
		assert_eq!(ident("--0"), "--0");
		assert_eq!(ident("-0a"), r"-\30 a");
		assert_eq!(ident("0a"), r"\30 a");
		assert_eq!(ident("a:b.c/d"), r"a\:b\.c\/d");
		assert_eq!(ident("\0"), "\u{FFFD}");
		assert_eq!(ident("\x01\x1f\x7fa"), r"\1 \1f \7f a");
		assert_eq!(ident("café"), "café");
	}

	#[test]
	fn strings_escape_quotes_backslashes_controls_and_null() {
		assert_eq!(quoted("plain text"), r#""plain text""#);
		assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
		assert_eq!(quoted("a\nb\x7f\0"), "\"a\\a b\\7f \u{FFFD}\"");
	}
}
