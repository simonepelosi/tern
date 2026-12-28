//! JSON validation and formatting for Edit Cell's JSON mode.
//!
//! DB4S re-serializes through `nlohmann::json`: indented with four spaces
//! when the cell is shown, compact when it is written back, keys in
//! document order unless "sort keys" is on. This parser keeps every
//! scalar exactly as typed (numbers keep their digits, strings their
//! escapes), so formatting changes only whitespace and, when asked, key
//! order. Errors carry the byte offset, line and column of the problem.

use super::Invalid;

/// How formatted JSON orders object keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keys {
	/// As in the document.
	#[default]
	Document,
	/// Sorted by their decoded text (byte order), like nlohmann's `json`.
	Sorted,
}

/// A parsed value; scalars hold their source text.
#[derive(Debug)]
enum Node {
	Scalar(String),
	Array(Vec<Self>),
	/// Members as (key source text, decoded key, value).
	Object(Vec<(String, String, Self)>),
}

/// The deepest nesting accepted (keeps the parser's recursion bounded).
const MAX_DEPTH: usize = 1000;

struct Parser<'a> {
	text:  &'a str,
	bytes: &'a [u8],
	pos:   usize,
}

impl<'a> Parser<'a> {
	fn new(text: &'a str) -> Self {
		let start = if text.starts_with('\u{FEFF}') { 3 } else { 0 };
		Self { text, bytes: text.as_bytes(), pos: start }
	}

	fn error(&self, message: impl Into<String>) -> Invalid {
		Invalid::at(self.text, self.pos, message)
	}

	fn skip_space(&mut self) {
		while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
			self.pos += 1;
		}
	}

	fn document(mut self) -> Result<Node, Invalid> {
		self.skip_space();
		let node = self.value(0)?;
		self.skip_space();
		if self.pos < self.bytes.len() {
			return Err(self.error(stencil_i18n::tr!("json.unexpected_content_after_the_json_value")));
		}
		Ok(node)
	}

	fn value(&mut self, depth: usize) -> Result<Node, Invalid> {
		if depth > MAX_DEPTH {
			return Err(self.error(stencil_i18n::tr!("data.nesting_too_deep")));
		}
		match self.bytes.get(self.pos) {
			None => {
				Err(self.error(stencil_i18n::tr!("json.unexpected_end_of_input_expected_a_value")))
			},
			Some(b'{') => self.object(depth),
			Some(b'[') => self.array(depth),
			Some(b'"') => {
				let start = self.pos;
				self.string()?;
				Ok(Node::Scalar(self.text[start..self.pos].to_owned()))
			},
			Some(b'-' | b'0'..=b'9') => self.number(),
			Some(_) => {
				for word in ["true", "false", "null"] {
					if self.text[self.pos..].starts_with(word) {
						self.pos += word.len();
						return Ok(Node::Scalar(word.to_owned()));
					}
				}
				Err(self.error(stencil_i18n::tr!("json.invalid_literal_expected_a_value")))
			},
		}
	}

	fn object(&mut self, depth: usize) -> Result<Node, Invalid> {
		self.pos += 1;
		let mut members: Vec<(String, String, Node)> = Vec::new();
		self.skip_space();
		if self.bytes.get(self.pos) == Some(&b'}') {
			self.pos += 1;
			return Ok(Node::Object(members));
		}
		loop {
			self.skip_space();
			if self.bytes.get(self.pos) != Some(&b'"') {
				return Err(self.error(stencil_i18n::tr!("json.expected_a_string_as_object_key")));
			}
			let start = self.pos;
			let key = self.string()?;
			let raw = self.text[start..self.pos].to_owned();
			self.skip_space();
			if self.bytes.get(self.pos) != Some(&b':') {
				return Err(self.error(stencil_i18n::tr!("json.expected_after_the_object_key")));
			}
			self.pos += 1;
			self.skip_space();
			let value = self.value(depth + 1)?;
			// A repeated key keeps its first place and its last value.
			match members.iter_mut().find(|m| m.1 == key) {
				Some(member) => member.2 = value,
				None => members.push((raw, key, value)),
			}
			self.skip_space();
			match self.bytes.get(self.pos) {
				Some(b',') => self.pos += 1,
				Some(b'}') => {
					self.pos += 1;
					return Ok(Node::Object(members));
				},
				_ => {
					return Err(self.error(stencil_i18n::tr!(
						"json.expected_or_after_an_object_member",
						brace = "}"
					)));
				},
			}
		}
	}

	fn array(&mut self, depth: usize) -> Result<Node, Invalid> {
		self.pos += 1;
		let mut items = Vec::new();
		self.skip_space();
		if self.bytes.get(self.pos) == Some(&b']') {
			self.pos += 1;
			return Ok(Node::Array(items));
		}
		loop {
			self.skip_space();
			items.push(self.value(depth + 1)?);
			self.skip_space();
			match self.bytes.get(self.pos) {
				Some(b',') => self.pos += 1,
				Some(b']') => {
					self.pos += 1;
					return Ok(Node::Array(items));
				},
				_ => {
					return Err(
						self.error(stencil_i18n::tr!("json.expected_or_after_an_array_element")),
					);
				},
			}
		}
	}

	/// Reads a string at `pos` (on its quote) and returns it decoded.
	fn string(&mut self) -> Result<String, Invalid> {
		self.pos += 1;
		let mut out = String::new();
		loop {
			let rest = &self.text[self.pos..];
			let Some(c) = rest.chars().next() else {
				return Err(self.error(stencil_i18n::tr!("json.unterminated_string")));
			};
			match c {
				'"' => {
					self.pos += 1;
					return Ok(out);
				},
				'\\' => {
					self.pos += 1;
					let escaped = match self.bytes.get(self.pos) {
						Some(b'"') => '"',
						Some(b'\\') => '\\',
						Some(b'/') => '/',
						Some(b'b') => '\u{8}',
						Some(b'f') => '\u{c}',
						Some(b'n') => '\n',
						Some(b'r') => '\r',
						Some(b't') => '\t',
						Some(b'u') => {
							self.pos += 1;
							out.push(self.unicode_escape()?);
							continue;
						},
						_ => {
							return Err(
								self.error(stencil_i18n::tr!("json.invalid_escape_sequence_in_string")),
							);
						},
					};
					self.pos += 1;
					out.push(escaped);
				},
				c if u32::from(c) < 0x20 => {
					return Err(
						self.error(stencil_i18n::tr!("json.control_character_in_string_must_be_escaped")),
					);
				},
				c => {
					self.pos += c.len_utf8();
					out.push(c);
				},
			}
		}
	}

	/// The four hex digits after `\u` (and a low surrogate's after a high
	/// one).
	fn unicode_escape(&mut self) -> Result<char, Invalid> {
		let high = self.hex4()?;
		if (0xd800..0xdc00).contains(&high) {
			if !self.text[self.pos..].starts_with("\\u") {
				return Err(
					self.error(stencil_i18n::tr!("json.missing_low_surrogate_after_a_high_surrogate")),
				);
			}
			self.pos += 2;
			let low = self.hex4()?;
			if !(0xdc00..0xe000).contains(&low) {
				return Err(self.error(stencil_i18n::tr!("json.invalid_low_surrogate")));
			}
			let code = 0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00);
			return char::from_u32(code)
				.ok_or_else(|| self.error(stencil_i18n::tr!("json.invalid_unicode_escape")));
		}
		char::from_u32(high)
			.ok_or_else(|| self.error(stencil_i18n::tr!("json.unpaired_low_surrogate")))
	}

	fn hex4(&mut self) -> Result<u32, Invalid> {
		let digits = self
			.text
			.get(self.pos..self.pos + 4)
			.filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
		let Some(digits) = digits else {
			return Err(self.error(stencil_i18n::tr!("json.expected_four_hex_digits_after_u")));
		};
		self.pos += 4;
		u32::from_str_radix(digits, 16)
			.map_err(|_| self.error(stencil_i18n::tr!("json.expected_four_hex_digits_after_u")))
	}

	fn number(&mut self) -> Result<Node, Invalid> {
		let start = self.pos;
		let digits = |p: &mut Self| {
			let from = p.pos;
			while p.bytes.get(p.pos).is_some_and(u8::is_ascii_digit) {
				p.pos += 1;
			}
			p.pos > from
		};
		if self.bytes.get(self.pos) == Some(&b'-') {
			self.pos += 1;
		}
		if self.bytes.get(self.pos) == Some(&b'0') {
			self.pos += 1;
		} else if !digits(self) {
			return Err(self.error(stencil_i18n::tr!("json.invalid_number_expected_a_digit")));
		}
		if self.bytes.get(self.pos) == Some(&b'.') {
			self.pos += 1;
			if !digits(self) {
				return Err(
					self.error(stencil_i18n::tr!("json.invalid_number_expected_a_digit_after")),
				);
			}
		}
		if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
			self.pos += 1;
			if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
				self.pos += 1;
			}
			if !digits(self) {
				return Err(
					self
						.error(stencil_i18n::tr!("json.invalid_number_expected_a_digit_in_the_exponent")),
				);
			}
		}
		Ok(Node::Scalar(self.text[start..self.pos].to_owned()))
	}
}

/// Whether `bytes` are one JSON document other than a bare number (what
/// Edit Cell treats as JSON).
pub fn is_document(bytes: &[u8]) -> bool {
	let Ok(text) = std::str::from_utf8(bytes) else {
		return false;
	};
	matches!(Parser::new(text).document(), Ok(node) if !is_number(&node))
}

fn is_number(node: &Node) -> bool {
	matches!(node, Node::Scalar(s) if s.starts_with(|c: char| c == '-' || c.is_ascii_digit()))
}

/// Checks `text` is valid JSON.
pub fn check(text: &str) -> Result<(), Invalid> {
	Parser::new(text).document().map(drop)
}

/// `text` indented by `indent` spaces per level (Edit Cell shows cells
/// this way; DB4S uses 4), one member or element per line.
pub fn pretty(text: &str, indent: usize, keys: Keys) -> Result<String, Invalid> {
	let mut node = Parser::new(text).document()?;
	sort(&mut node, keys);
	let mut out = String::with_capacity(text.len() * 2);
	write(&node, Some(indent), 0, &mut out);
	Ok(out)
}

/// `text` without insignificant whitespace (how Edit Cell writes JSON
/// back when auto-format is on).
pub fn compact(text: &str, keys: Keys) -> Result<String, Invalid> {
	let mut node = Parser::new(text).document()?;
	sort(&mut node, keys);
	let mut out = String::with_capacity(text.len());
	write(&node, None, 0, &mut out);
	Ok(out)
}

fn sort(node: &mut Node, keys: Keys) {
	match node {
		Node::Scalar(_) => {},
		Node::Array(items) => items.iter_mut().for_each(|n| sort(n, keys)),
		Node::Object(members) => {
			if keys == Keys::Sorted {
				members.sort_by(|a, b| a.1.cmp(&b.1));
			}
			for m in members.iter_mut() {
				sort(&mut m.2, keys);
			}
		},
	}
}

fn newline(indent: Option<usize>, depth: usize, out: &mut String) {
	if let Some(indent) = indent {
		out.push('\n');
		out.extend(std::iter::repeat_n(' ', indent * depth));
	}
}

fn write(node: &Node, indent: Option<usize>, depth: usize, out: &mut String) {
	match node {
		Node::Scalar(s) => out.push_str(s),
		Node::Array(items) if items.is_empty() => out.push_str("[]"),
		Node::Object(members) if members.is_empty() => out.push_str("{}"),
		Node::Array(items) => {
			out.push('[');
			for (i, item) in items.iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				newline(indent, depth + 1, out);
				write(item, indent, depth + 1, out);
			}
			newline(indent, depth, out);
			out.push(']');
		},
		Node::Object(members) => {
			out.push('{');
			for (i, (raw, _, value)) in members.iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				newline(indent, depth + 1, out);
				out.push_str(raw);
				out.push_str(if indent.is_some() { ": " } else { ":" });
				write(value, indent, depth + 1, out);
			}
			newline(indent, depth, out);
			out.push('}');
		},
	}
}

#[cfg(test)]
mod tests {
	use super::{Keys, check, compact, is_document, pretty};

	#[test]
	fn pretty_and_compact_keep_scalars_as_typed() {
		let text = r#" {"b": [1.50, -2e3, {}], "a": "x\u00e9\n", "c": [], "d": null} "#;
		assert_eq!(
			compact(text, Keys::Document).unwrap(),
			r#"{"b":[1.50,-2e3,{}],"a":"x\u00e9\n","c":[],"d":null}"#
		);
		assert_eq!(
			pretty(text, 4, Keys::Document).unwrap(),
			"{\n    \"b\": [\n        1.50,\n        -2e3,\n        {}\n    ],\n    \"a\": \
			 \"x\\u00e9\\n\",\n    \"c\": [],\n    \"d\": null\n}"
		);
	}

	#[test]
	fn keys_sort_by_decoded_text_and_duplicates_keep_the_last_value() {
		let text = r#"{"b": 1, "\u0061": {"z": 1, "y": 2}, "b": 3}"#;
		assert_eq!(compact(text, Keys::Sorted).unwrap(), r#"{"\u0061":{"y":2,"z":1},"b":3}"#);
		assert_eq!(compact(text, Keys::Document).unwrap(), r#"{"b":3,"\u0061":{"z":1,"y":2}}"#);
	}

	#[test]
	fn errors_point_at_the_problem() {
		let err = check("{\n  \"a\": tru\n}").unwrap_err();
		assert_eq!((err.line, err.column, err.offset), (2, 8, 9));
		let err = check("[1, 2").unwrap_err();
		assert_eq!((err.line, err.column), (1, 6));
		assert!(check("[01]").is_err());
		assert!(check("\"a\tb\"").is_err());
		assert!(check("{\"a\" 1}").is_err());
		assert!(check("1 2").is_err());
		assert!(check("").is_err());
		assert!(check("\"\\ud83d\\ude00\"").is_ok());
		assert!(check("\"\\ud83d\"").is_err());
	}

	#[test]
	fn documents_exclude_bare_numbers() {
		assert!(is_document(b"[]"));
		assert!(is_document(b"true"));
		assert!(is_document(b"\xEF\xBB\xBF{}"));
		assert!(!is_document(b"-1.5"));
		assert!(!is_document(b"abc"));
		let deep = "[".repeat(5000);
		assert!(!is_document(deep.as_bytes()));
	}
}
