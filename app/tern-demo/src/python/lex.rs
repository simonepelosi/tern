//! Python source into tokens.

use num_bigint::BigInt;
use num_traits::Num;

use super::value::{Sym, Value};

/// A token.
#[derive(Clone)]
pub(super) enum Tok {
	Name(Sym),
	Keyword(&'static str),
	Number(Value),
	Str(String),
	Bytes(Vec<u8>),
	Format(Vec<Piece>),
	Op(&'static str),
	Newline,
	Indent,
	Dedent,
	End,
}

/// A token and where it starts.
#[derive(Clone)]
pub(super) struct Token {
	pub(super) tok:  Tok,
	pub(super) line: u32,
	pub(super) col:  u32,
	/// Its byte range in the source.
	pub(super) at:   (usize, usize),
}

/// A piece of an f-string.
#[derive(Clone)]
pub(super) enum Piece {
	Text(String),
	Field {
		/// The expression's source and the line it is on.
		source:     String,
		line:       u32,
		/// `!r`, `!s` or `!a`.
		conversion: Option<char>,
		spec:       Vec<Self>,
	},
}

/// Source that is not Python.
#[derive(Clone, Debug)]
pub(super) struct Syntax {
	pub(super) kind:    &'static str,
	pub(super) message: String,
	pub(super) line:    u32,
	pub(super) col:     u32,
	/// The source ended too early: more lines could complete it.
	pub(super) open:    bool,
}

/// The words that are not names.
pub(super) const KEYWORDS: &[&str] = &[
	"False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
	"def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
	"in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
	"with", "yield",
];

/// The operators, longest first.
const OPS: &[&str] = &[
	"**=", "//=", ">>=", "<<=", "...", "!=", "==", "<=", ">=", "->", ":=", "+=", "-=", "*=", "/=",
	"%=", "&=", "|=", "^=", "@=", "**", "//", "<<", ">>", "+", "-", "*", "/", "%", "@", "&", "|",
	"^", "~", "<", ">", "=", "(", ")", "[", "]", "{", "}", ",", ":", ".", ";",
];

/// Reads tokens.
struct Lexer<'a> {
	source:  &'a str,
	at:      usize,
	line:    u32,
	/// Where the line starts.
	start:   usize,
	indents: Vec<usize>,
	/// The brackets open here.
	open:    Vec<(char, u32, u32)>,
	out:     Vec<Token>,
}

/// The tokens of `source`, whose first line is number `line`.
pub(super) fn tokens(source: &str, line: u32) -> Result<Vec<Token>, Syntax> {
	let mut lexer =
		Lexer { source, at: 0, line, start: 0, indents: vec![0], open: Vec::new(), out: Vec::new() };
	lexer.run()?;
	Ok(lexer.out)
}

impl Lexer<'_> {
	fn rest(&self) -> &str {
		&self.source[self.at..]
	}

	fn peek(&self) -> Option<char> {
		self.rest().chars().next()
	}

	fn error(&self, message: impl Into<String>, open: bool) -> Syntax {
		self.error_at(message, self.line, self.col(self.at), open)
	}

	fn error_at(&self, message: impl Into<String>, line: u32, col: u32, open: bool) -> Syntax {
		Syntax { kind: "SyntaxError", message: message.into(), line, col, open }
	}

	fn col(&self, at: usize) -> u32 {
		self
			.source
			.get(self.start..at)
			.map_or(0, |text| text.chars().count() as u32)
	}

	fn push(&mut self, tok: Tok, from: usize) {
		let (line, col) = (self.line, self.col(from));
		self.out.push(Token { tok, line, col, at: (from, self.at) });
	}

	fn run(&mut self) -> Result<(), Syntax> {
		let mut fresh = true;
		loop {
			if fresh && self.open.is_empty() {
				if !self.indentation()? {
					break;
				}
				fresh = false;
			}
			let Some(c) = self.peek() else { break };
			let from = self.at;
			match c {
				' ' | '\t' | '\r' | '\u{c}' => self.at += 1,
				'\n' => {
					if self.open.is_empty() {
						self.push(Tok::Newline, from);
						fresh = true;
					}
					self.at += 1;
					self.line += 1;
					self.start = self.at;
				},
				'#' => self.at += self.rest().find('\n').unwrap_or(self.rest().len()),
				'\\' => {
					let after = self.rest()[1..].trim_start_matches('\r');
					if !after.starts_with('\n') {
						let open = after.is_empty();
						return Err(
							self.error("unexpected character after line continuation character", open),
						);
					}
					self.at = self.source.len() - after.len() + 1;
					self.line += 1;
					self.start = self.at;
				},
				'0'..='9' => self.number()?,
				'.' if self.rest()[1..].starts_with(|c: char| c.is_ascii_digit()) => self.number()?,
				'"' | '\'' => self.string("")?,
				c if c == '_' || c.is_alphabetic() => {
					let len = self
						.rest()
						.find(|c: char| c != '_' && !c.is_alphanumeric())
						.unwrap_or(self.rest().len());
					let word = &self.source[from..from + len];
					self.at += len;
					let prefix = word.len() <= 2
						&& word.chars().all(|c| "rbfuRBFU".contains(c))
						&& self.rest().starts_with(['"', '\'']);
					if prefix {
						let prefix = word.to_ascii_lowercase();
						self.string(&prefix)?;
					} else if let Some(word) = KEYWORDS.iter().find(|k| **k == word) {
						self.push(Tok::Keyword(word), from);
					} else {
						let name = Sym::new(word);
						self.push(Tok::Name(name), from);
					}
				},
				_ => {
					let Some(op) = OPS.iter().find(|op| self.rest().starts_with(**op)) else {
						return Err(self.error(
							if c == '!' || c == '$' || c == '?' {
								String::from("invalid syntax")
							} else {
								format!("invalid character '{c}' (U+{:04X})", c as u32)
							},
							false,
						));
					};
					self.at += op.len();
					self.bracket(op, from)?;
					self.push(Tok::Op(op), from);
				},
			}
		}
		if let Some(&(c, line, col)) = self.open.last() {
			return Err(self.error_at(format!("'{c}' was never closed"), line, col, true));
		}
		if !matches!(self.out.last(), None | Some(Token { tok: Tok::Newline, .. })) {
			self.push(Tok::Newline, self.at);
		}
		while self.indents.len() > 1 {
			self.indents.pop();
			self.push(Tok::Dedent, self.at);
		}
		self.push(Tok::End, self.at);
		Ok(())
	}

	/// Skips blank lines and turns the next line's indentation into tokens;
	/// `false` at the end.
	fn indentation(&mut self) -> Result<bool, Syntax> {
		loop {
			let rest = self.rest();
			let body = rest.trim_start_matches([' ', '\t', '\u{c}']);
			let blank = body.trim_start_matches('\r');
			if body.is_empty() {
				self.at = self.source.len();
				return Ok(false);
			}
			if blank.starts_with(['\n', '#']) {
				match body.find('\n') {
					Some(end) => {
						self.at = self.source.len() - body.len() + end + 1;
						self.line += 1;
						self.start = self.at;
						continue;
					},
					None => {
						self.at = self.source.len();
						return Ok(false);
					},
				}
			}
			let width = rest[..rest.len() - body.len()].chars().fold(0, |width, c| {
				if c == '\t' {
					width / 8 * 8 + 8
				} else {
					width + 1
				}
			});
			self.at = self.source.len() - body.len();
			let now = self.indents.last().copied().unwrap_or(0);
			if width > now {
				self.indents.push(width);
				self.push(Tok::Indent, self.at);
			} else {
				while self.indents.last().is_some_and(|&indent| indent > width) {
					self.indents.pop();
					self.push(Tok::Dedent, self.at);
				}
				if self.indents.last() != Some(&width) {
					return Err(Syntax {
						kind: "IndentationError",
						..self.error("unindent does not match any outer indentation level", false)
					});
				}
			}
			return Ok(true);
		}
	}

	/// Notes an opened or closed bracket.
	fn bracket(&mut self, op: &str, from: usize) -> Result<(), Syntax> {
		let c = op.chars().next().unwrap_or(' ');
		if op.len() > 1 {
			return Ok(());
		}
		if "([{".contains(c) {
			let col = self.col(from);
			self.open.push((c, self.line, col));
			if self.open.len() > 100 {
				return Err(self.error("too many nested parentheses", false));
			}
		} else if ")]}".contains(c) {
			let Some((open, ..)) = self.open.pop() else {
				return Err(self.error_at(
					format!("unmatched '{c}'"),
					self.line,
					self.col(from),
					false,
				));
			};
			if !matches!((open, c), ('(', ')') | ('[', ']') | ('{', '}')) {
				return Err(self.error_at(
					format!("closing parenthesis '{c}' does not match opening parenthesis '{open}'"),
					self.line,
					self.col(from),
					false,
				));
			}
		}
		Ok(())
	}

	fn number(&mut self) -> Result<(), Syntax> {
		let from = self.at;
		let bytes = self.source.as_bytes();
		let radix = match (bytes[from], bytes.get(from + 1).map(u8::to_ascii_lowercase)) {
			(b'0', Some(b'x')) => 16,
			(b'0', Some(b'o')) => 8,
			(b'0', Some(b'b')) => 2,
			_ => 10,
		};
		if radix != 10 {
			self.at += 2;
			let len = self
				.rest()
				.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
				.unwrap_or(self.rest().len());
			let digits = self.rest()[..len].replace('_', "");
			self.at += len;
			let number = BigInt::from_str_radix(&digits, radix).map_err(|_| {
				let what = match radix {
					16 => "hexadecimal",
					8 => "octal",
					_ => "binary",
				};
				self.error_at(format!("invalid {what} literal"), self.line, self.col(from), false)
			})?;
			self.push(Tok::Number(Value::int(number)), from);
			return Ok(());
		}
		let mut end = from;
		let mut float = false;
		while let Some(&b) = bytes.get(end) {
			match b {
				b'0'..=b'9' | b'_' => end += 1,
				b'.' if !float => {
					float = true;
					end += 1;
				},
				b'e' | b'E' => {
					let signed = matches!(bytes.get(end + 1), Some(b'+' | b'-'));
					if !bytes
						.get(end + 1 + usize::from(signed))
						.is_some_and(u8::is_ascii_digit)
					{
						break;
					}
					end += 1 + usize::from(signed);
					while bytes
						.get(end)
						.is_some_and(|b| b.is_ascii_digit() || *b == b'_')
					{
						end += 1;
					}
					float = true;
					break;
				},
				_ => break,
			}
		}
		let text = self.source[from..end].replace('_', "");
		self.at = end;
		if self.rest().starts_with(['j', 'J']) {
			return Err(self.error("complex numbers are not on the demo computer", false));
		}
		if self
			.rest()
			.starts_with(|c: char| c == '_' || c.is_alphabetic())
			&& !["and", "or", "if", "else", "in", "is", "for", "not"]
				.iter()
				.any(|word| self.rest().starts_with(word))
		{
			return Err(self.error_at("invalid decimal literal", self.line, self.col(from), false));
		}
		let value = if float {
			Value::Float(text.parse().unwrap_or(f64::NAN))
		} else {
			if text.len() > 1 && text.starts_with('0') && text.bytes().any(|b| b != b'0') {
				return Err(self.error_at(
					"leading zeros in decimal integer literals are not permitted; use an 0o prefix for \
					 octal integers",
					self.line,
					self.col(from),
					false,
				));
			}
			text
				.parse()
				.map(Value::Int)
				.or_else(|_| BigInt::from_str_radix(&text, 10).map(Value::int))
				.map_err(|_| self.error("invalid decimal literal", false))?
		};
		self.push(Tok::Number(value), from);
		Ok(())
	}

	/// Reads a string literal whose `prefix` is behind it.
	fn string(&mut self, prefix: &str) -> Result<(), Syntax> {
		let from = self.at - prefix.len();
		let (line, col) = (self.line, self.col(from));
		let quote = &self.source[self.at..=self.at];
		let triple = self.rest().starts_with(&quote.repeat(3));
		let close = if triple {
			quote.repeat(3)
		} else {
			quote.to_owned()
		};
		self.at += close.len();
		let raw = prefix.contains('r');
		let body = self.at;
		if prefix.contains('f') {
			let pieces = self.pieces(&close, raw, 0, (line, col))?;
			self.at += close.len();
			self
				.out
				.push(Token { tok: Tok::Format(pieces), line, col, at: (from, self.at) });
			return Ok(());
		}
		loop {
			let Some(c) = self.peek() else {
				return Err(self.unterminated(triple, (line, col)));
			};
			if self.rest().starts_with(&close) {
				break;
			}
			self.at += c.len_utf8();
			match c {
				'\\' => {
					let next = self.peek();
					self.at += next.map_or(0, char::len_utf8);
					if next == Some('\n') {
						self.line += 1;
						self.start = self.at;
					}
				},
				'\n' if !triple => {
					return Err(self.unterminated(false, (line, col)));
				},
				'\n' => {
					self.line += 1;
					self.start = self.at;
				},
				_ => {},
			}
		}
		let text = &self.source[body..self.at];
		self.at += close.len();
		let tok = if prefix.contains('b') {
			let text = if raw {
				text.to_owned()
			} else {
				unescape(text, true)
			};
			Tok::Bytes(text.chars().map(|c| c as u32 as u8).collect())
		} else {
			Tok::Str(if raw {
				text.to_owned()
			} else {
				unescape(text, false)
			})
		};
		self.out.push(Token { tok, line, col, at: (from, self.at) });
		Ok(())
	}

	fn unterminated(&self, triple: bool, (line, col): (u32, u32)) -> Syntax {
		let message = if triple {
			format!("unterminated triple-quoted string literal (detected at line {})", self.line)
		} else {
			format!("unterminated string literal (detected at line {line})")
		};
		self.error_at(message, line, col, triple)
	}

	/// The pieces of an f-string up to `close`, or of a format spec (`depth`
	/// above zero) up to its `}`.
	fn pieces(
		&mut self,
		close: &str,
		raw: bool,
		depth: usize,
		began: (u32, u32),
	) -> Result<Vec<Piece>, Syntax> {
		let mut out = Vec::new();
		let mut text = String::new();
		let flush = |text: &mut String, out: &mut Vec<Piece>| {
			if !text.is_empty() {
				let text = std::mem::take(text);
				out.push(Piece::Text(if raw { text } else { unescape(&text, false) }));
			}
		};
		loop {
			let Some(c) = self.peek() else {
				return Err(self.unterminated(close.len() == 3, began));
			};
			if self.rest().starts_with(close) || (depth > 0 && c == '}') {
				break;
			}
			if (self.rest().starts_with("{{") || self.rest().starts_with("}}")) && depth == 0 {
				self.at += 2;
				text.push(c);
				continue;
			}
			match c {
				'{' => {
					flush(&mut text, &mut out);
					self.at += 1;
					self.field(close, raw, depth, began, &mut out)?;
				},
				'}' => return Err(self.error("f-string: single '}' is not allowed", false)),
				'\\' if !raw => {
					text.push(c);
					self.at += 1;
					if let Some(next) = self.peek() {
						// A named escape's braces are the escape's.
						if next == 'N' && self.rest().starts_with("N{") {
							let end = self
								.rest()
								.find('}')
								.map_or(self.rest().len(), |end| end + 1);
							text.push_str(&self.source[self.at..self.at + end]);
							self.at += end;
							continue;
						}
						text.push(next);
						self.at += next.len_utf8();
						if next == '\n' {
							self.line += 1;
							self.start = self.at;
						}
					}
				},
				'\n' if close.len() == 1 => return Err(self.unterminated(false, began)),
				_ => {
					text.push(c);
					self.at += c.len_utf8();
					if c == '\n' {
						self.line += 1;
						self.start = self.at;
					}
				},
			}
		}
		flush(&mut text, &mut out);
		Ok(out)
	}

	/// Reads a replacement field whose `{` is behind it.
	fn field(
		&mut self,
		close: &str,
		raw: bool,
		depth: usize,
		began: (u32, u32),
		out: &mut Vec<Piece>,
	) -> Result<(), Syntax> {
		let (from, line) = (self.at, self.line);
		let mut open = 0usize;
		let mut quote: Option<String> = None;
		loop {
			let Some(c) = self.peek() else {
				return Err(self.error("f-string: expecting '}'", close.len() == 3));
			};
			if let Some(end) = &quote {
				if self.rest().starts_with(end.as_str()) {
					self.at += end.len();
					quote = None;
					continue;
				}
				if c == '\\' {
					self.at += 1;
				}
			} else {
				match c {
					'"' | '\'' => {
						let one = c.to_string();
						let three = one.repeat(3);
						let end = if self.rest().starts_with(&three) {
							three
						} else {
							one
						};
						self.at += end.len();
						quote = Some(end);
						continue;
					},
					'(' | '[' | '{' => open += 1,
					'}' | ':' if open == 0 => break,
					'!' if open == 0 && !self.rest().starts_with("!=") => break,
					')' | ']' | '}' => open = open.saturating_sub(1),
					'\n' if close.len() == 1 => {
						return Err(self.unterminated(false, began));
					},
					_ => {},
				}
			}
			if let Some(c) = self.peek() {
				self.at += c.len_utf8();
				if c == '\n' {
					self.line += 1;
					self.start = self.at;
				}
			}
		}
		let whole = &self.source[from..self.at];
		if whole.trim().is_empty() {
			return Err(self.error("f-string: valid expression required before '}'", false));
		}
		// `{value=}` shows its own source.
		let trimmed = whole.trim_end();
		let debug = trimmed.ends_with('=')
			&& !["==", "!=", "<=", ">="]
				.iter()
				.any(|op| trimmed.ends_with(op));
		let source = if debug {
			out.push(Piece::Text(whole.to_owned()));
			&trimmed[..trimmed.len() - 1]
		} else {
			whole
		}
		.to_owned();
		let mut conversion = None;
		if self.peek() == Some('!') {
			self.at += 1;
			conversion = self.peek().filter(|c| "rsa".contains(*c));
			if conversion.is_none() {
				return Err(
					self.error(
						"f-string: invalid conversion character: expected 's', 'r', or 'a'",
						false,
					),
				);
			}
			self.at += 1;
		}
		let mut spec = Vec::new();
		if self.peek() == Some(':') {
			self.at += 1;
			if depth > 1 {
				return Err(self.error("f-string: expressions nested too deeply", false));
			}
			spec = self.pieces(close, raw, depth + 1, began)?;
		} else if debug && conversion.is_none() {
			conversion = Some('r');
		}
		if self.peek() != Some('}') {
			return Err(self.error("f-string: expecting '}'", false));
		}
		self.at += 1;
		out.push(Piece::Field { source, line, conversion, spec });
		Ok(())
	}
}

/// `text` with its escapes replaced.
fn unescape(text: &str, bytes: bool) -> String {
	if !text.contains('\\') {
		return text.to_owned();
	}
	let mut out = String::with_capacity(text.len());
	let mut chars = text.chars().peekable();
	while let Some(c) = chars.next() {
		if c != '\\' {
			out.push(c);
			continue;
		}
		let Some(c) = chars.next() else {
			out.push('\\');
			break;
		};
		let mut code = |digits: usize| {
			let mut code = 0;
			for _ in 0..digits {
				let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) else {
					break;
				};
				code = code * 16 + digit;
				chars.next();
			}
			char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
		};
		match c {
			'\n' => {},
			'n' => out.push('\n'),
			't' => out.push('\t'),
			'r' => out.push('\r'),
			'a' => out.push('\u{7}'),
			'b' => out.push('\u{8}'),
			'f' => out.push('\u{c}'),
			'v' => out.push('\u{b}'),
			'\\' | '\'' | '"' => out.push(c),
			'x' => out.push(code(2)),
			'u' if !bytes => out.push(code(4)),
			'U' if !bytes => out.push(code(8)),
			'0'..='7' => {
				let mut code = c.to_digit(8).unwrap_or(0);
				for _ in 0..2 {
					let Some(digit) = chars.peek().and_then(|c| c.to_digit(8)) else {
						break;
					};
					code = code * 8 + digit;
					chars.next();
				}
				out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
			},
			_ => {
				out.push('\\');
				out.push(c);
			},
		}
	}
	out
}
