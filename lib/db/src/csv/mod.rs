//! CSV: the dialect every CSV reader and writer of the crate shares, and
//! CSV and TSV files as tables.
//!
//! [`parse`] is DB4S's `CSVParser`: a byte-level state machine (normal,
//! inside quotes, after a closing quote) over UTF-8 input that hands each
//! row to a callback, trims fields when asked, accepts `\n`, `\r\n` and a
//! lone `\r` as line ends, keeps line breaks inside quotes, stops after a
//! row limit (previews) and reports progress with a chance to cancel.
//! [`Writer`] is the CSV side of DB4S's `ExportDataDialog`: a value is
//! quoted only when it contains the separator, the quote or a line-break
//! character, binary values are written as Base64.
//!
//! Import CSV, Export and the `csv` table ([`file`], native targets) all go
//! through them, so a file splits into the same rows and fields everywhere.

#[cfg(native)]
mod file;
use std::{
	io::{self, Read, Write},
	ops::Range,
};

#[cfg(native)]
pub(crate) use file::{head, open};
use serde::{Deserialize, Serialize};
use stencil_encoding::base64::{Engine as _, STANDARD};

/// How far a long operation got: `done` units (bytes, rows) out of `total`
/// when known. Long operations take `&mut dyn FnMut(Progress) -> bool`
/// and stop when it returns `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
	/// Units done.
	pub done:  u64,
	/// Units in all, when known.
	pub total: Option<u64>,
}

/// How [`parse`] reads CSV (DB4S import's Separator, Quote and Trim
/// options).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParseOptions {
	/// The field separator; `None` never splits a line.
	pub separator: Option<char>,
	/// The quote character; `None` reads quotes as data.
	pub quote:     Option<char>,
	/// Strip ASCII whitespace around every field (also inside quotes).
	pub trim:      bool,
}

impl Default for ParseOptions {
	fn default() -> Self {
		Self { separator: Some(','), quote: Some('"'), trim: true }
	}
}

/// How a parse ended (DB4S `CSVParser::ParserResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	/// The input (or the row limit) was reached.
	Success,
	/// The progress callback asked to stop.
	Cancelled,
	/// The row callback returned `false` (DB4S's parser error: the row
	/// could not be used).
	Aborted,
	/// The input ended inside quotes: wrong quote character or a malformed
	/// file. The rows before (and the unfinished last one) were delivered.
	UnexpectedEof,
}

/// One parsed row: its fields, borrowed until the callback returns.
pub struct Row<'a> {
	text:  &'a str,
	spans: &'a [Range<usize>],
	blank: bool,
}

impl<'a> Row<'a> {
	/// Whether the line was empty (only its line break), unlike a line
	/// holding an empty field such as `""`.
	pub const fn is_blank(&self) -> bool {
		self.blank
	}

	/// The number of fields.
	pub const fn len(&self) -> usize {
		self.spans.len()
	}

	/// Whether the row has no fields.
	pub const fn is_empty(&self) -> bool {
		self.spans.is_empty()
	}

	/// Field `i`.
	pub fn get(&self, i: usize) -> Option<&'a str> {
		self.spans.get(i).map(|span| &self.text[span.clone()])
	}

	/// Every field in order.
	pub fn iter(&self) -> impl Iterator<Item = &'a str> + '_ {
		self.spans.iter().map(|span| &self.text[span.clone()])
	}

	/// The fields as owned strings.
	pub fn to_vec(&self) -> Vec<String> {
		self.iter().map(str::to_owned).collect()
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
	Normal,
	InQuote,
	EndQuote,
}

/// Reads `input` in chunks with the lookahead the state machine needs.
struct Input<R> {
	reader: R,
	buf:    Vec<u8>,
	pos:    usize,
	end:    usize,
	eof:    bool,
	/// Bytes taken from the reader so far.
	read:   u64,
	/// Chunks loaded so far (progress is reported once per chunk).
	chunks: u64,
}

const CHUNK: usize = 64 * 1024;

impl<R: Read> Input<R> {
	fn new(reader: R) -> Self {
		Self { reader, buf: vec![0; CHUNK], pos: 0, end: 0, eof: false, read: 0, chunks: 0 }
	}

	/// Makes at least `n` bytes available unless the input ends first.
	fn fill(&mut self, n: usize) -> io::Result<()> {
		if self.end - self.pos >= n || self.eof {
			return Ok(());
		}
		self.buf.copy_within(self.pos..self.end, 0);
		self.end -= self.pos;
		self.pos = 0;
		while self.end < n && !self.eof {
			let got = match self.reader.read(&mut self.buf[self.end..]) {
				Ok(got) => got,
				Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
				Err(e) => return Err(e),
			};
			if got == 0 {
				self.eof = true;
			}
			self.end += got;
			self.read += u64::try_from(got).unwrap_or(u64::MAX);
			self.chunks += 1;
		}
		Ok(())
	}

	fn next(&mut self) -> io::Result<Option<u8>> {
		if self.pos == self.end {
			self.fill(CHUNK)?;
		}
		if self.pos == self.end {
			return Ok(None);
		}
		let byte = self.buf[self.pos];
		self.pos += 1;
		Ok(Some(byte))
	}

	fn peek(&mut self) -> io::Result<Option<u8>> {
		self.fill(1)?;
		Ok((self.pos < self.end).then(|| self.buf[self.pos]))
	}

	/// Consumes `rest` if the input continues with it.
	fn take(&mut self, rest: &[u8]) -> io::Result<bool> {
		if rest.is_empty() {
			return Ok(true);
		}
		self.fill(rest.len())?;
		if self.buf[self.pos..self.end].starts_with(rest) {
			self.pos += rest.len();
			Ok(true)
		} else {
			Ok(false)
		}
	}
}

/// The row being parsed: its bytes and the fields' spans in them.
#[derive(Default)]
struct Record {
	bytes:   Vec<u8>,
	spans:   Vec<Range<usize>>,
	start:   usize,
	rows:    usize,
	/// Whether the row holds anything but its line break.
	touched: bool,
}

impl Record {
	fn push(&mut self, bytes: &[u8]) {
		self.bytes.extend_from_slice(bytes);
	}

	/// Ends the current field (DB4S `addColumn`).
	fn end_field(&mut self, trim: bool) {
		let mut span = self.start..self.bytes.len();
		if trim {
			while span.start < span.end && is_c_space(self.bytes[span.start]) {
				span.start += 1;
			}
			while span.end > span.start && is_c_space(self.bytes[span.end - 1]) {
				span.end -= 1;
			}
		}
		self.spans.push(span);
		self.start = self.bytes.len();
	}

	/// Hands the row over (DB4S `addRow`); `false` when the callback
	/// refused it.
	fn emit(&mut self, on_row: &mut impl FnMut(usize, &Row<'_>) -> bool) -> bool {
		let blank = !self.touched;
		// Bytes invalid in their own fields may make a character together.
		let whole = std::str::from_utf8(&self.bytes).ok().filter(|text| {
			self
				.spans
				.iter()
				.all(|span| text.is_char_boundary(span.start) && text.is_char_boundary(span.end))
		});
		let ok = if let Some(text) = whole {
			on_row(self.rows, &Row { text, spans: &self.spans, blank })
		} else {
			// Invalid UTF-8 (input not decoded): repair each field.
			let mut text = String::with_capacity(self.bytes.len());
			let mut spans = Vec::with_capacity(self.spans.len());
			for span in &self.spans {
				let start = text.len();
				text.push_str(&String::from_utf8_lossy(&self.bytes[span.clone()]));
				spans.push(start..text.len());
			}
			on_row(self.rows, &Row { text: &text, spans: &spans, blank })
		};
		self.bytes.clear();
		self.spans.clear();
		self.start = 0;
		self.touched = false;
		self.rows += 1;
		ok
	}

	const fn has_content(&self) -> bool {
		!self.spans.is_empty() || self.bytes.len() > self.start
	}
}

/// C's `isspace` in the C locale.
const fn is_c_space(b: u8) -> bool {
	matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn utf8(c: Option<char>) -> Vec<u8> {
	c.map_or_default(|c| c.to_string().into_bytes())
}

/// Parses UTF-8 CSV from `input` (DB4S `CSVParser::parse`).
///
/// Calls `on_row(row_number, row)` for each row (0-based, header included);
/// returning `false` from it aborts. `limit` stops after that many rows
/// (previews); `progress` gets the bytes read after each chunk and cancels
/// by returning `false`. Errors are I/O errors of `input`.
pub fn parse(
	input: impl Read,
	options: &ParseOptions,
	limit: Option<usize>,
	progress: &mut dyn FnMut(u64) -> bool,
	mut on_row: impl FnMut(usize, &Row<'_>) -> bool,
) -> io::Result<Outcome> {
	let separator = utf8(options.separator);
	let quote = utf8(options.quote);
	let trim = options.trim;
	let mut input = Input::new(input);
	let mut record = Record::default();
	let mut state = State::Normal;
	let mut chunks = 0;
	let limit_reached = |record: &Record| limit.is_some_and(|limit| record.rows >= limit);

	while let Some(c) = input.next()? {
		let is_separator =
			!separator.is_empty() && c == separator[0] && input.take(&separator[1..])?;
		let is_quote =
			!is_separator && !quote.is_empty() && c == quote[0] && input.take(&quote[1..])?;
		if state != State::Normal || !matches!(c, b'\n' | b'\r') {
			record.touched = true;
		}
		let mut row_ended = false;
		match state {
			State::Normal => {
				if is_separator {
					record.end_field(trim);
				} else if is_quote {
					state = State::InQuote;
				} else if c == b'\r' {
					// `\r\n`: the `\n` ends the row.
					if input.peek()? != Some(b'\n') {
						row_ended = true;
					}
				} else if c == b'\n' {
					row_ended = true;
				} else {
					record.push(&[c]);
				}
			},
			State::InQuote => {
				if is_quote {
					state = State::EndQuote;
				} else if is_separator {
					record.push(&separator);
				} else {
					record.push(&[c]);
				}
			},
			State::EndQuote => {
				if is_quote {
					// A doubled quote is a literal one.
					state = State::InQuote;
					record.push(&quote);
				} else if is_separator {
					state = State::Normal;
					record.end_field(trim);
				} else if c == b'\n' {
					row_ended = true;
				} else if c == b'\r' {
					if input.peek()? != Some(b'\n') {
						row_ended = true;
					}
				} else {
					state = State::Normal;
					record.push(&[c]);
				}
			},
		}
		if row_ended {
			state = State::Normal;
			record.end_field(trim);
			if !record.emit(&mut on_row) {
				return Ok(Outcome::Aborted);
			}
			if limit_reached(&record) {
				return Ok(Outcome::Success);
			}
		}
		if input.chunks != chunks {
			chunks = input.chunks;
			if !progress(input.read) {
				return Ok(Outcome::Cancelled);
			}
		}
	}

	if record.has_content() {
		record.end_field(trim);
		if !record.emit(&mut on_row) {
			return Ok(Outcome::Aborted);
		}
	}
	Ok(if state == State::InQuote {
		Outcome::UnexpectedEof
	} else {
		Outcome::Success
	})
}

/// Parses all of `text` into rows of fields (clipboard data, tests).
pub fn parse_str(text: &str, options: &ParseOptions) -> (Vec<Vec<String>>, Outcome) {
	let mut rows = Vec::new();
	let outcome = parse(text.as_bytes(), options, None, &mut |_| true, |_, row| {
		rows.push(row.to_vec());
		true
	})
	.unwrap_or(Outcome::Aborted);
	(rows, outcome)
}

/// How [`Writer`] writes CSV (DB4S Export CSV options).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CsvOptions {
	/// Column names in the first line.
	pub header:    bool,
	/// The field separator; `None` writes fields back to back.
	pub separator: Option<char>,
	/// The quote character; `None` never quotes (except values containing
	/// the line break, which are double-quoted to keep the file readable).
	pub quote:     Option<char>,
	/// The line break (`\r\n` on Windows by default, else `\n`).
	pub newline:   String,
}

impl Default for CsvOptions {
	fn default() -> Self {
		Self {
			header:    true,
			separator: Some(','),
			quote:     Some('"'),
			newline:   String::from(if cfg!(windows) { "\r\n" } else { "\n" }),
		}
	}
}

/// Writes CSV rows the way DB4S's CSV export does.
pub struct Writer<W> {
	out:     W,
	options: CsvOptions,
	/// Characters that force quoting: the line break's, the separator and
	/// the quote.
	special: Vec<char>,
}

impl<W: Write> Writer<W> {
	/// A writer to `out`.
	pub fn new(out: W, options: &CsvOptions) -> Self {
		let mut special: Vec<char> = options.newline.chars().collect();
		special.extend(options.separator);
		special.extend(options.quote);
		Self { out, options: options.clone(), special }
	}

	fn needs_quotes(&self, text: &str) -> bool {
		text.chars().any(|c| self.special.contains(&c))
	}

	fn quoted(&mut self, quote: char, text: &str) -> io::Result<()> {
		let mut buf = [0; char::MAX_LEN_UTF8];
		let quote = quote.encode_utf8(&mut buf);
		let doubled = quote.repeat(2);
		write!(self.out, "{quote}{}{quote}", text.replace(&*quote, &doubled))
	}

	fn separator(&mut self, i: usize, count: usize) -> io::Result<()> {
		match self.options.separator {
			Some(sep) if i + 1 != count => write!(self.out, "{sep}"),
			_ => Ok(()),
		}
	}

	/// The header line: names quoted when they need it.
	pub fn header<S: AsRef<str>>(&mut self, names: &[S]) -> io::Result<()> {
		for (i, name) in names.iter().enumerate() {
			let name = name.as_ref();
			match self.options.quote {
				Some(quote) if self.needs_quotes(name) => self.quoted(quote, name)?,
				_ => self.out.write_all(name.as_bytes())?,
			}
			self.separator(i, names.len())?;
		}
		self.out.write_all(self.options.newline.as_bytes())
	}

	/// A data line from each value's bytes as SQLite returns them as text
	/// (`NULL` empty): binary values become Base64 (unquoted), text is
	/// quoted only when it contains a special character.
	pub fn row<B: AsRef<[u8]>>(&mut self, cells: &[B]) -> io::Result<()> {
		for (i, cell) in cells.iter().enumerate() {
			let bytes = cell.as_ref();
			match std::str::from_utf8(bytes)
				.ok()
				.filter(|_| is_text_only(bytes))
			{
				None => {
					let encoded = STANDARD.encode(bytes);
					self.out.write_all(encoded.as_bytes())?;
				},
				Some(text) => match self.options.quote {
					None if !self.options.newline.is_empty() && text.contains(&self.options.newline) => {
						self.quoted('"', text)?;
					},
					Some(quote) if self.needs_quotes(text) => self.quoted(quote, text)?,
					_ => self.out.write_all(text.as_bytes())?,
				},
			}
			self.separator(i, cells.len())?;
		}
		self.out.write_all(self.options.newline.as_bytes())
	}

	/// The underlying writer.
	pub fn into_inner(self) -> W {
		self.out
	}
}

/// Whether `bytes` are printable UTF-8 text (DB4S `isTextOnly`, full
/// test), which export writes as text rather than Base64 or hex.
pub fn is_text_only(bytes: &[u8]) -> bool {
	crate::sqlite::data::is_text_only(bytes, None, crate::sqlite::data::Check::Full)
}

#[cfg(test)]
mod tests {
	use super::{CsvOptions, Outcome, ParseOptions, Writer, parse, parse_str};

	fn rows(text: &str, options: &ParseOptions) -> Vec<Vec<String>> {
		let (rows, outcome) = parse_str(text, options);
		assert_eq!(outcome, Outcome::Success, "{text:?}");
		rows
	}

	fn opts(separator: Option<char>, quote: Option<char>, trim: bool) -> ParseOptions {
		ParseOptions { separator, quote, trim }
	}

	#[test]
	fn a_character_split_between_fields_is_repaired_in_each() {
		let mut rows = Vec::new();
		let input: &[u8] = b"\xc3,\xa9\n\xc3\xa9,\xe4\xb8, \xad\n";
		let outcome = parse(input, &opts(Some(','), None, true), None, &mut |_| true, |_, row| {
			rows.push(row.to_vec());
			true
		});
		assert_eq!(outcome.unwrap(), Outcome::Success);
		assert_eq!(rows, [vec!["\u{fffd}", "\u{fffd}"], vec!["é", "\u{fffd}", "\u{fffd}"]]);
	}

	#[test]
	fn quotes_hold_separators_line_breaks_and_doubled_quotes() {
		let o = ParseOptions::default();
		assert_eq!(rows("a,\"b,c\",\"say \"\"hi\"\"\"\n", &o), [["a", "b,c", "say \"hi\""]]);
		assert_eq!(rows("\"line\nbreak\",x\r\ny,z", &o), [["line\nbreak", "x"], ["y", "z"]]);
		// Quotes start anywhere in a field and text after a closing quote is
		// kept.
		assert_eq!(rows("ab\"c,d\"e,f", &o), [["abc,de", "f"]]);
	}

	#[test]
	fn line_ends_lf_crlf_and_lone_cr() {
		let o = ParseOptions::default();
		assert_eq!(rows("a\nb\r\nc\rd", &o), [["a"], ["b"], ["c"], ["d"]]);
		assert_eq!(rows("\"a\"\r\"b\"\r", &o), [["a"], ["b"]]);
		// Missing trailing newline still delivers the last row.
		assert_eq!(rows("1,2\n3,4", &o), [["1", "2"], ["3", "4"]]);
		// An empty line is a row with one empty field.
		assert_eq!(rows("a\n\nb\n", &o), [["a"], [""], ["b"]]);
	}

	#[test]
	fn empty_fields_and_trimming() {
		assert_eq!(rows(",,\n", &ParseOptions::default()), [["", "", ""]]);
		assert_eq!(rows(" a , \" b \" \n", &opts(Some(','), Some('"'), true)), [["a", "b"]]);
		assert_eq!(rows(" a , \" b \" \n", &opts(Some(','), Some('"'), false)), [[" a ", "  b  "]]);
	}

	#[test]
	fn other_separators_and_quotes() {
		assert_eq!(rows("a\t'b\tc'\t'it''s'\n", &opts(Some('\t'), Some('\''), true)), [[
			"a", "b\tc", "it's"
		]]);
		assert_eq!(rows("x§\"y\"§z\n", &opts(Some('§'), Some('"'), true)), [["x", "y", "z"]]);
		// Without a quote character quotes are data.
		assert_eq!(rows("\"a\",b\n", &opts(Some(','), None, true)), [["\"a\"", "b"]]);
		// Without a separator a line is one field.
		assert_eq!(rows("a,b\n", &opts(None, Some('"'), true)), [["a,b"]]);
		// A multi-byte separator's lead byte alone is data.
		assert_eq!(rows("é§b\n", &opts(Some('§'), None, true)), [["é", "b"]]);
	}

	#[test]
	fn unterminated_quote_is_unexpected_eof() {
		let (rows, outcome) = parse_str("a,\"b\nc", &ParseOptions::default());
		assert_eq!(outcome, Outcome::UnexpectedEof);
		assert_eq!(rows, [["a", "b\nc"]]);
	}

	#[test]
	fn limit_stops_and_callbacks_abort_or_cancel() {
		let mut seen = Vec::new();
		let outcome =
			parse(&b"1\n2\n3\n"[..], &ParseOptions::default(), Some(2), &mut |_| true, |n, r| {
				seen.push((n, r.to_vec()));
				true
			})
			.unwrap();
		assert_eq!(outcome, Outcome::Success);
		assert_eq!(seen, [(0, vec!["1".to_owned()]), (1, vec!["2".to_owned()])]);

		let outcome =
			parse(&b"1\n2\n"[..], &ParseOptions::default(), None, &mut |_| true, |n, _| n == 0)
				.unwrap();
		assert_eq!(outcome, Outcome::Aborted);

		let outcome =
			parse(&b"1\n"[..], &ParseOptions::default(), None, &mut |_| false, |_, _| true).unwrap();
		assert_eq!(outcome, Outcome::Cancelled);
	}

	#[test]
	fn crlf_split_across_reads() {
		// A reader that hands out one byte at a time exercises lookahead at
		// chunk boundaries.
		struct Trickle<'a>(&'a [u8]);
		impl std::io::Read for Trickle<'_> {
			fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
				let Some((first, rest)) = self.0.split_first() else {
					return Ok(0);
				};
				buf[0] = *first;
				self.0 = rest;
				Ok(1)
			}
		}
		let mut out = Vec::new();
		let o = opts(Some('§'), Some('"'), true);
		let outcome =
			parse(Trickle("a§b\r\nc§\"d\"\"\"\r\n".as_bytes()), &o, None, &mut |_| true, |_, r| {
				out.push(r.to_vec());
				true
			})
			.unwrap();
		assert_eq!(outcome, Outcome::Success);
		assert_eq!(out, [vec!["a", "b"], vec!["c", "d\""]]);
	}

	fn write(options: &CsvOptions, header: &[&str], rows: &[Vec<&[u8]>]) -> String {
		let mut w = Writer::new(Vec::new(), options);
		if options.header {
			w.header(header).unwrap();
		}
		for row in rows {
			w.row(row).unwrap();
		}
		String::from_utf8(w.into_inner()).unwrap()
	}

	#[test]
	fn writer_quotes_only_when_needed_and_base64s_binary() {
		let o = CsvOptions { newline: "\r\n".into(), ..CsvOptions::default() };
		let out = write(&o, &["id", "na,me"], &[
			vec![b"1", b"plain"],
			vec![b"2", b"a,b"],
			vec![b"3", b"say \"x\""],
			vec![b"4", b"line\nbreak"],
			vec![b"", &[0, 1, 2]],
		]);
		assert_eq!(
			out,
			"id,\"na,me\"\r\n1,plain\r\n2,\"a,b\"\r\n3,\"say \
			 \"\"x\"\"\"\r\n4,\"line\nbreak\"\r\n,AAEC\r\n"
		);
	}

	#[test]
	fn writer_without_quote_or_separator() {
		let o =
			CsvOptions { header: false, separator: None, quote: None, newline: "\n".into() };
		assert_eq!(write(&o, &[], &[vec![b"a", b"b\nc", b"d\"e"]]), "a\"b\nc\"d\"e\n");
		let o = CsvOptions {
			header:    false,
			separator: Some(';'),
			quote:     Some('\''),
			newline:   "\n".into(),
		};
		assert_eq!(write(&o, &[], &[vec![b"it's", b"x;y", b"z"]]), "'it''s';'x;y';z\n");
	}
}
