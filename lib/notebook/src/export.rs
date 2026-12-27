//! Notebooks written as other documents, laid out as `jupyter nbconvert`
//! lays them out:
//!
//! - [`python`]: the `--to script` Python file (nbconvert's `PythonExporter`
//!   with `IPython` installed: `# In[n]:` headers, Markdown as `#` comments,
//!   magics and shell escapes rewritten to `get_ipython()` calls the way
//!   `IPython`'s input transformer rewrites them).
//! - [`markdown`]: the `--to markdown` document (`MarkdownExporter`), images
//!   and attachments extracted to files beside it.
//! - [`html`]: a self-contained static page (a compact layout of its own, not
//!   nbconvert's lab template): Markdown rendered, images inlined as data URIs,
//!   ANSI output colored.

use std::{collections::BTreeMap, fmt::Write as _};

use serde_json::{Map, Value};
use stencil_encoding::base64::{Engine as _, STANDARD, decode_lenient};
use stencil_filetype::FileType;
use stencil_markdown::{Block, Options};

use crate::{
	Cell, CellKind, MimeBundle, Notebook, Output, Stream,
	ansi::{self, Color},
	media::{Destination, Export, Kind},
	nbformat::split_lines,
};

// ---------------------------------------------------------------------------
// Shared

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
	match value {
		Value::Null => false,
		Value::Bool(b) => *b,
		Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
		Value::String(s) => !s.is_empty(),
		Value::Array(a) => !a.is_empty(),
		Value::Object(o) => !o.is_empty(),
	}
}

/// Whether the cell's source is left out of exports
/// (`metadata.transient.remove_source`).
fn removes_source(cell: &Cell) -> bool {
	cell
		.metadata
		.get("transient")
		.and_then(|t| t.get("remove_source"))
		.is_some_and(truthy)
}

/// A raw cell's `raw_mimetype` (`""` when unset).
fn raw_mimetype(cell: &Cell) -> &str {
	cell
		.metadata
		.get("raw_mimetype")
		.and_then(Value::as_str)
		.unwrap_or_default()
}

/// Python's `str.isspace` for one character.
fn py_space(c: char) -> bool {
	c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// A bundle entry as text: strings (and lists of strings) as they are, other
/// JSON serialized.
fn data_text(data: &MimeBundle, mime: &str) -> Option<String> {
	data
		.text(mime)
		.or_else(|| data.get(mime).map(Value::to_string))
}

/// Python's `repr` of a string.
fn py_repr(text: &str) -> String {
	let quote = if text.contains('\'') && !text.contains('"') {
		'"'
	} else {
		'\''
	};
	let mut out = String::with_capacity(text.len() + 2);
	out.push(quote);
	for c in text.chars() {
		match c {
			'\\' => out.push_str("\\\\"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if c == quote => {
				out.push('\\');
				out.push(c);
			},
			c if !py_printable(c) => {
				let code = u32::from(c);
				let _ = match code {
					0..=0xff => write!(out, "\\x{code:02x}"),
					0x100..=0xffff => write!(out, "\\u{code:04x}"),
					_ => write!(out, "\\U{code:08x}"),
				};
			},
			c => out.push(c),
		}
	}
	out.push(quote);
	out
}

/// Python's `str.isprintable` for one character: not a control, format,
/// separator (but the space) or unassigned character. Covers the controls,
/// separators and the format characters that turn up in text.
const fn py_printable(c: char) -> bool {
	!(c.is_control()
		|| matches!(
			c,
			'\u{a0}'
				| '\u{ad}' | '\u{1680}'
				| '\u{2000}'..='\u{200f}'
				| '\u{2028}'..='\u{202f}'
				| '\u{205f}'..='\u{2064}'
				| '\u{3000}' | '\u{feff}'
				| '\u{fff9}'..='\u{fffb}'
		))
}

// ---------------------------------------------------------------------------
// Python script

/// The notebook as a Python script, as `jupyter nbconvert --to script`
/// writes it.
///
/// A shebang and coding line, each code cell under `# In[n]:` with `IPython`
/// syntax rewritten to plain Python, Markdown cells as `# ` comments, raw
/// cells for Python (`raw_mimetype` `text/x-python` or none) verbatim.
pub fn python(nb: &Notebook) -> String {
	let mut out = String::from("#!/usr/bin/env python\n# coding: utf-8\n");
	for cell in &nb.cells {
		if removes_source(cell) {
			continue;
		}
		match cell.kind {
			CellKind::Code => {
				out.push_str("\n# In[");
				match cell.execution_count {
					Some(count) if count > 0 => {
						let _ = write!(out, "{count}");
					},
					_ => out.push(' '),
				}
				out.push_str("]:\n\n\n");
				out.push_str(&ipython_to_python(&cell.source));
				out.push('\n');
			},
			CellKind::Markdown => {
				out.push_str("\n# ");
				out.push_str(&cell.source.replace('\n', "\n# "));
				out.push('\n');
			},
			CellKind::Raw => {
				if Export::Python.includes_raw(raw_mimetype(cell)) {
					out.push_str(&cell.source);
				}
			},
		}
	}
	out
}

/// A code cell's source as `IPython`'s `TransformerManager.transform_cell`
/// leaves it: a final newline, leading blank lines removed and the rest
/// dedented (`textwrap.dedent`: whitespace-only lines emptied),
/// `>>>`/`In [n]:` prompts stripped, a `%%` cell magic, then
/// line magics, shell escapes (`!`, `!!`, `x = !cmd`), `x = %magic`, help
/// (`obj?`, `?obj`) and the `,`/`;`/`/` autocall escapes rewritten.
fn ipython_to_python(source: &str) -> String {
	let mut cell = source.to_owned();
	if !cell.ends_with('\n') {
		cell.push('\n');
	}
	let lines: Vec<&str> = split_lines(&cell).collect();
	let first = lines
		.iter()
		.position(|l| !l.is_empty() && !l.chars().all(py_space))
		.unwrap_or(0);
	let mut lines: Vec<String> = split_lines(&dedent(&lines[first..].concat()))
		.map(str::to_owned)
		.collect();
	if lines.is_empty() {
		return String::new();
	}
	strip_prompts(&mut lines, classic_prompt, |l| l.starts_with(">>>") && prompt_end(&l[3..]));
	strip_prompts(&mut lines, ipython_prompt, |l| in_prompt(l).is_some());
	if let Some(call) = cell_magic(&lines) {
		return call;
	}
	token_transforms(&lines)
}

/// `IPython`'s `PromptStripper`: when the first line starts with a prompt
/// (`initial`) or the second with a continuation prompt, the prompt of
/// every line is removed.
fn strip_prompts(
	lines: &mut [String],
	prompt: fn(&str) -> Option<usize>,
	initial: fn(&str) -> bool,
) {
	if !(initial(&lines[0]) || lines.get(1).is_some_and(|l| prompt(l).is_some())) {
		return;
	}
	for line in lines {
		if let Some(len) = prompt(line) {
			line.drain(..len);
		}
	}
}

/// Whether the text after a 3-character classic prompt is ` …` or the end
/// (`( |$)`).
fn prompt_end(rest: &str) -> bool {
	rest.starts_with(' ') || rest.is_empty() || rest == "\n"
}

/// The length of a `>>> ` / `... ` prompt starting the line.
fn classic_prompt(line: &str) -> Option<usize> {
	if !(line.starts_with(">>>") || line.starts_with("...")) {
		return None;
	}
	let rest = &line[3..];
	if rest.starts_with(' ') {
		Some(4)
	} else if prompt_end(rest) {
		Some(3)
	} else {
		None
	}
}

/// The length of an `In [n]: ` prompt starting the line.
fn in_prompt(line: &str) -> Option<usize> {
	let rest = line.strip_prefix("In [")?;
	let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
	(digits > 0 && rest[digits..].starts_with("]: ")).then_some(4 + digits + 3)
}

/// The length of an `In [n]: ` or `   ...: ` prompt starting the line.
fn ipython_prompt(line: &str) -> Option<usize> {
	if let Some(len) = in_prompt(line) {
		return Some(len);
	}
	let space = line.len() - line.trim_start_matches(py_space).len();
	let rest = &line[space..];
	let dots = rest.bytes().take_while(|b| *b == b'.').count();
	if dots < 3 || !rest[dots..].starts_with(':') {
		return None;
	}
	let end = space + dots + 1;
	Some(if line[end..].starts_with(' ') {
		end + 1
	} else {
		end
	})
}

/// A `%%magic args` first line: the whole cell as one `run_cell_magic` call.
fn cell_magic(lines: &[String]) -> Option<String> {
	let first = lines[0].strip_prefix("%%")?;
	let word = first.chars().take_while(|c| is_word(*c)).count();
	if word > 0 && first.chars().nth(word) == Some('?') {
		return None;
	}
	let header = first.trim_end_matches(py_space);
	let (name, args) = header.split_once(' ').unwrap_or((header, ""));
	let body: String = lines[1..].concat();
	Some(format!(
		"get_ipython().run_cell_magic({}, {}, {})\n",
		py_repr(name),
		py_repr(args),
		py_repr(&body)
	))
}

/// A regex `\w` character.
fn is_word(c: char) -> bool {
	c.is_alphanumeric() || c == '_'
}

/// What scanning one physical line found.
#[derive(Default)]
struct LineInfo {
	/// Byte index of the first character, when the line starts outside a
	/// string and isn't blank or a comment.
	first:     Option<usize>,
	/// Byte index of the last code character outside strings and comments.
	last:      Option<usize>,
	/// Byte index of the first top-level assignment `=`.
	assign:    Option<usize>,
	/// A comment ends the line.
	comment:   bool,
	/// The line ends with a `\` continuation.
	backslash: bool,
}

/// Bracket and triple-quote state carried across physical lines.
#[derive(Default)]
struct Lexer {
	depth:  usize,
	triple: Option<char>,
}

impl Lexer {
	/// Scans a physical line, updating the carried state.
	fn scan(&mut self, line: &str) -> LineInfo {
		let mut info = LineInfo::default();
		let chars: Vec<(usize, char)> = line.char_indices().collect();
		let mut k = 0;
		if let Some(quote) = self.triple {
			match close_string(&chars, 0, quote, true) {
				Some(end) => {
					self.triple = None;
					info.last = Some(chars[end].0);
					k = end + 1;
				},
				None => return info,
			}
		}
		let starts_clean = k == 0 && self.depth == 0;
		while k < chars.len() {
			let (i, c) = chars[k];
			match c {
				'#' => {
					info.comment = true;
					break;
				},
				'\'' | '"' => {
					let triple = chars.get(k + 1).map(|p| p.1) == Some(c)
						&& chars.get(k + 2).map(|p| p.1) == Some(c);
					let from = if triple { k + 3 } else { k + 1 };
					if starts_clean && info.first.is_none() {
						info.first = Some(i);
					}
					let Some(end) = close_string(&chars, from, c, triple) else {
						if triple {
							self.triple = Some(c);
						}
						return info;
					};
					info.last = Some(chars[end].0);
					k = end + 1;
					continue;
				},
				'(' | '[' | '{' => self.depth += 1,
				')' | ']' | '}' => self.depth = self.depth.saturating_sub(1),
				'=' if self.depth == 0 && info.assign.is_none() => {
					let prev = k.checked_sub(1).map(|p| chars[p].1);
					let next = chars.get(k + 1).map(|p| p.1);
					if !prev.is_some_and(|p| "=!<>+-*/%&|^@:".contains(p)) && next != Some('=') {
						info.assign = Some(i);
					}
				},
				'\\'
					if chars[k + 1..].iter().all(|p| matches!(p.1, '\r' | '\n'))
						&& k + 1 < chars.len() =>
				{
					info.backslash = true;
					break;
				},
				_ => {},
			}
			if !py_space(c) {
				if starts_clean && info.first.is_none() {
					info.first = Some(i);
				}
				info.last = Some(i);
			}
			k += 1;
		}
		info
	}
}

/// The index of the closing quote of a string whose body starts at `from`.
fn close_string(chars: &[(usize, char)], from: usize, quote: char, triple: bool) -> Option<usize> {
	let mut k = from;
	while k < chars.len() {
		match chars[k].1 {
			'\\' => k += 2,
			c if c == quote => {
				if !triple {
					return Some(k);
				}
				if chars.get(k + 1).map(|p| p.1) == Some(quote)
					&& chars.get(k + 2).map(|p| p.1) == Some(quote)
				{
					return Some(k + 2);
				}
				k += 1;
			},
			'\n' if !triple => return None,
			_ => k += 1,
		}
	}
	None
}

/// `IPython`'s token transforms, logical line by logical line.
fn token_transforms(lines: &[String]) -> String {
	let mut out = String::new();
	let mut lexer = Lexer::default();
	let mut i = 0;
	while i < lines.len() {
		let mut infos = Vec::new();
		let mut j = i;
		loop {
			let info = lexer.scan(&lines[j]);
			let more = lexer.depth > 0 || lexer.triple.is_some() || info.backslash;
			infos.push(info);
			if !more || j + 1 == lines.len() {
				break;
			}
			j += 1;
		}
		lexer = Lexer::default();
		let logical = &lines[i..=j];
		let consumed = match transform(logical, &infos) {
			Some((line, consumed)) => {
				out.push_str(&line);
				consumed
			},
			None => 0,
		};
		for line in &logical[consumed..] {
			out.push_str(line);
		}
		i = j + 1;
	}
	out
}

/// The rewrite of one logical line, if `IPython` rewrites it, and how many of
/// its physical lines the rewrite replaces.
fn transform(lines: &[String], infos: &[LineInfo]) -> Option<(String, usize)> {
	let col = infos[0].first?;
	let first = &lines[0];
	let indent = &first[..col];
	// `obj?` (HelpEnd sorts first: same position, higher priority).
	if let Some(q_line) = infos.iter().rposition(|info| info.last.is_some())
		&& !infos[q_line].comment
		&& let Some(q) = infos[q_line].last
		&& lines[q_line][q..].starts_with('?')
		&& (q_line > 0 || q > col)
	{
		let piece: String = lines[..=q_line].concat();
		if let Some((target, esc)) = help_end(&piece[col..]) {
			return Some((format!("{indent}{}\n", help_call(target, esc)), q_line + 1));
		}
	}
	let end = continued_end(lines);
	// `!cmd`, `%magic`, `?obj`, `,f a b`, `;f a b`, `/f a b`.
	if let Some(escape) = first[col..]
		.chars()
		.next()
		.filter(|c| "!?%,;/".contains(*c))
	{
		let line = assemble(lines, col, end);
		let (escape, content) = if line.starts_with("!!") || line.starts_with("??") {
			(&line[..2], &line[2..])
		} else {
			(&line[..escape.len_utf8()], &line[escape.len_utf8()..])
		};
		let (name, args) = content.split_once(' ').unwrap_or((content, ""));
		let call = match escape {
			"!" => Some(format!("get_ipython().system({})", py_repr(content))),
			"!!" => Some(format!("get_ipython().getoutput({})", py_repr(content))),
			"?" | "??" if content.is_empty() => Some("get_ipython().show_usage()".to_owned()),
			"?" | "??" => Some(help_call(content, escape)),
			"%" => Some(format!("get_ipython().run_line_magic({}, {})", py_repr(name), py_repr(args))),
			"," => Some(format!(
				"{name}(\"{}\")",
				args.split_whitespace().collect::<Vec<_>>().join("\", \"")
			)),
			";" => Some(format!("{name}(\"{args}\")")),
			"/" if !name.is_empty() => {
				Some(format!("{name}({})", args.split_whitespace().collect::<Vec<_>>().join(", ")))
			},
			_ => None,
		};
		if let Some(call) = call {
			return Some((format!("{indent}{call}\n"), end + 1));
		}
	}
	// `x = %magic args`, `x = !cmd`.
	let assign = infos[0].assign?;
	if first.trim_matches(py_space).starts_with('=') {
		return None;
	}
	let after = &first[assign + 1..];
	let at = assign + 1 + (after.len() - after.trim_start_matches([' ', '\t']).len());
	let rest = &first[at..];
	let magic = rest
		.strip_prefix('%')
		.and_then(|r| r.chars().next())
		.is_some_and(|c| c.is_alphabetic() || c == '_');
	if !magic && !rest.starts_with('!') {
		return None;
	}
	let rhs = assemble(lines, at, end);
	let call = if magic {
		let magic = &rhs[1..];
		let (name, args) = magic.split_once(' ').unwrap_or((magic, ""));
		format!("get_ipython().run_line_magic({}, {})", py_repr(name), py_repr(args))
	} else {
		format!("get_ipython().getoutput({})", py_repr(&rhs[1..]))
	};
	Some((format!("{}{call}\n", &first[..at]), end + 1))
}

/// The last physical line of a `\`-continued line starting at `lines[0]`.
fn continued_end(lines: &[String]) -> usize {
	let mut end = 0;
	while lines[end].ends_with("\\\n") && end + 1 < lines.len() {
		end += 1;
	}
	end
}

/// `IPython`'s `assemble_continued_line`: the line from `col` with its
/// `\`-continuations joined by spaces, trailing whitespace removed.
fn assemble(lines: &[String], col: usize, end: usize) -> String {
	let mut parts: Vec<&str> = vec![&lines[0][col..]];
	parts.extend(lines[1..=end].iter().map(String::as_str));
	let last = parts.len() - 1;
	parts
		.iter()
		.enumerate()
		.map(|(k, part)| {
			let part = part.trim_end_matches(py_space);
			if k < last {
				let mut chars = part.chars();
				chars.next_back();
				chars.as_str()
			} else {
				part
			}
		})
		.collect::<Vec<_>>()
		.join(" ")
}

/// The target and `?`/`??` of a trailing help request, as `IPython`'s
/// `_help_end_re` (`(%{0,2}name(.name|[n])*)(\?\??)$`) finds them.
fn help_end(content: &str) -> Option<(&str, &str)> {
	let content = content.strip_suffix('\n').unwrap_or(content);
	for esc in ["??", "?"] {
		let Some(body) = content.strip_suffix(esc) else {
			continue;
		};
		let starts = body.char_indices().map(|(i, _)| i);
		if let Some(start) = starts.into_iter().find(|i| help_target(&body[*i..])) {
			return Some((&body[start..], esc));
		}
	}
	None
}

/// Whether `text` is all one help target: up to two `%`, a name, then
/// `.name` or `[integer]` parts.
fn help_target(text: &str) -> bool {
	let name_char = |c: char| is_word(c) || c == '*';
	let name = |s: &str| -> Option<usize> {
		let first = s.chars().next()?;
		if !name_char(first) || first.is_numeric() {
			return None;
		}
		Some(
			s.char_indices()
				.find(|(_, c)| !name_char(*c))
				.map_or(s.len(), |(i, _)| i),
		)
	};
	let mut rest = text;
	for _ in 0..2 {
		rest = rest.strip_prefix('%').unwrap_or(rest);
	}
	let Some(len) = name(rest) else { return false };
	rest = &rest[len..];
	while !rest.is_empty() {
		if let Some(after) = rest.strip_prefix('.') {
			let Some(len) = name(after) else { return false };
			rest = &after[len..];
		} else if let Some(after) = rest.strip_prefix('[') {
			let after = after.strip_prefix('-').unwrap_or(after);
			let digits = after.bytes().take_while(u8::is_ascii_digit).count();
			if digits == 0 || !after[digits..].starts_with(']') {
				return false;
			}
			rest = &after[digits + 1..];
		} else {
			return false;
		}
	}
	true
}

/// `IPython`'s `_make_help_call`.
fn help_call(target: &str, esc: &str) -> String {
	let method = if esc == "??" {
		"pinfo2"
	} else if target.contains('*') {
		"psearch"
	} else {
		"pinfo"
	};
	format!("get_ipython().run_line_magic({}, {})", py_repr(method), py_repr(target))
}

// ---------------------------------------------------------------------------
// Markdown

/// `%%magic` languages fences are labeled with (`HighlightMagicsPreprocessor`).
const MAGIC_LANGUAGES: &[(&str, &str)] = &[
	("%%R", "r"),
	("%%bash", "bash"),
	("%%cython", "cython"),
	("%%javascript", "javascript"),
	("%%julia", "julia"),
	("%%latex", "latex"),
	("%%octave", "octave"),
	("%%perl", "perl"),
	("%%ruby", "ruby"),
	("%%sh", "sh"),
	("%%sql", "sql"),
];

/// The notebook as Markdown, as `jupyter nbconvert --to markdown` writes it,
/// and the files it links.
///
/// Images of outputs are saved as
/// `<stem>_files/output_<cell>_<n>.<ext>` and attachments as
/// `<stem>_files/<name>` (paths relative to the document). Code is fenced
/// with the notebook's language, text outputs are indented four spaces, HTML
/// and Markdown outputs are passed through, tracebacks are stripped of ANSI.
pub fn markdown(nb: &Notebook, stem: &str) -> (String, Vec<(String, Vec<u8>)>) {
	let dir = format!("{stem}_files");
	let mut files: Vec<(String, Vec<u8>)> = Vec::new();
	let mut out = String::new();
	let language = nb
		.metadata
		.get("language_info")
		.and_then(|info| info.get("name"));
	for (index, cell) in nb.cells.iter().enumerate() {
		let source = extract_attachments(cell, &dir, &mut files);
		match cell.kind {
			CellKind::Code => {
				if !removes_source(cell) {
					out.push_str("\n\n```");
					if let Some(language) = magic_language(&cell.source) {
						out.push_str(language);
					} else if let Some(language) = cell.metadata.get("magics_language").or(language) {
						match language {
							Value::String(language) => out.push_str(language),
							other => out.push_str(&other.to_string()),
						}
					}
					out.push('\n');
					out.push_str(&source);
					out.push_str("\n```\n");
				}
				for (n, output) in cell.outputs.iter().enumerate() {
					markdown_output(&mut out, output, index, n, &dir, &mut files);
				}
			},
			CellKind::Markdown => {
				if !removes_source(cell) {
					out.push('\n');
					out.push_str(&source);
					out.push('\n');
				}
			},
			CellKind::Raw => {
				if !removes_source(cell) && Export::Markdown.includes_raw(raw_mimetype(cell)) {
					out.push_str(&source);
				}
			},
		}
	}
	(out.trim_start_matches(['\r', '\n']).to_owned(), files)
}

/// Adds a file and returns its unique path for the Markdown link.
fn add_file<'a>(
	files: &'a mut Vec<(String, Vec<u8>)>,
	dir: &str,
	name: &str,
	bytes: Vec<u8>,
) -> &'a str {
	let index = files.len();
	let mut n = index;
	let mut path = format!("{dir}/{name}");
	while files
		.iter()
		.any(|(other, _)| other.eq_ignore_ascii_case(&path))
	{
		n += 1;
		path = format!("{dir}/{n}-{name}");
	}
	files.push((path, bytes));
	&files[index].0
}

/// Extracts a single safe filename component, rejecting path separators,
/// traversal, NUL bytes, Windows drive prefixes and device names.
fn sanitize_export_filename(raw: &str) -> Option<&str> {
	let base = raw.rsplit(['/', '\\']).next()?;
	let stem = base.split('.').next()?.trim_ascii_end();
	let port = stem
		.as_bytes()
		.split_first_chunk::<3>()
		.is_some_and(|(kind, digit)| {
			(kind.eq_ignore_ascii_case(b"COM") || kind.eq_ignore_ascii_case(b"LPT"))
				&& matches!(digit, [b'0'..=b'9'] | [0xc2, 0xb9 | 0xb2 | 0xb3])
		});
	if base.is_empty()
		|| base.ends_with([' ', '.'])
		|| base.contains('\0')
		|| base.contains(':')
		|| port
		|| ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
			.iter()
			.any(|device| stem.eq_ignore_ascii_case(device))
	{
		return None;
	}
	Some(base)
}

/// Saves a cell's attachments under `dir` and points its `attachment:`
/// references at them (`ExtractAttachmentsPreprocessor`).
fn extract_attachments(cell: &Cell, dir: &str, files: &mut Vec<(String, Vec<u8>)>) -> String {
	let mut source = cell.source.clone();
	for (name, bundle) in cell.attachments.iter().flatten().rev() {
		if name.is_empty() {
			continue;
		}
		let Some(data) = bundle.attachment_key().and_then(|key| bundle.text(key)) else {
			continue;
		};
		let file = sanitize_export_filename(name).unwrap_or("attachment");
		let path = add_file(files, dir, file, decode_lenient(data.as_bytes()));
		source = source.replace(&format!("attachment:{name}"), &path_url(path));
	}
	source
}

/// The language a `%%bash`-style first line selects.
fn magic_language(source: &str) -> Option<&'static str> {
	let rest = source.trim_start_matches(py_space);
	MAGIC_LANGUAGES.iter().find_map(|(magic, language)| {
		rest
			.strip_prefix(magic)
			.filter(|after| after.starts_with(py_space))
			.map(|_| *language)
	})
}

/// One output in the Markdown export's layout.
fn markdown_output(
	out: &mut String,
	output: &Output,
	cell: usize,
	index: usize,
	dir: &str,
	files: &mut Vec<(String, Vec<u8>)>,
) {
	match output {
		Output::Stream { text, .. } => {
			out.push('\n');
			out.push_str(&indent(text));
			out.push('\n');
		},
		Output::Error { traceback, .. } => {
			out.push('\n');
			for line in traceback {
				out.push('\n');
				out.push_str(&strip_ansi(&indent(line)));
				out.push('\n');
			}
			out.push('\n');
		},
		Output::DisplayData { data, metadata, .. } => {
			let names = extract_output(data, metadata, cell, index, dir, files);
			out.push('\n');
			markdown_data(out, data, &names);
			out.push('\n');
		},
		Output::ExecuteResult { data, metadata, .. } => {
			let names = extract_output(data, metadata, cell, index, dir, files);
			out.push_str("\n\n\n");
			markdown_data(out, data, &names);
			out.push_str("\n\n");
		},
	}
}

/// Saves an output's images as files; returns their paths by MIME type.
fn extract_output<'a>(
	data: &'a MimeBundle,
	metadata: &Map<String, Value>,
	cell: usize,
	index: usize,
	dir: &str,
	files: &mut Vec<(String, Vec<u8>)>,
) -> BTreeMap<&'a str, String> {
	let mut names = BTreeMap::new();
	for (mime, file) in data.extracted() {
		let ext = file.extension().expect("extracted formats have extensions");
		let bytes = match &data.0[mime] {
			Value::String(text) if file == FileType::Svg => text.as_bytes().to_vec(),
			Value::String(text) => decode_lenient(text.as_bytes()),
			other => other.to_string().into_bytes(),
		};
		let name = match metadata
			.get("filename")
			.and_then(Value::as_str)
			.and_then(sanitize_export_filename)
		{
			Some(name)
				if name
					.strip_suffix(ext)
					.is_some_and(|stem| stem.ends_with('.')) =>
			{
				name.to_owned()
			},
			Some(name) => format!("{name}.{ext}"),
			None => format!("output_{cell}_{index}.{ext}"),
		};
		let path = add_file(files, dir, &name, bytes);
		names.insert(mime, path.to_owned());
	}
	names
}

/// The best representation of an output's data in the Markdown export.
fn markdown_data(out: &mut String, data: &MimeBundle, names: &BTreeMap<&str, String>) {
	let choice = data.choose(Destination::Markdown);
	let Some((mime, kind)) = choice.show else {
		return;
	};
	let image = |out: &mut String, alt: &str| {
		let url = names.get(mime).map_or_default(|path| path_url(path));
		let _ = write!(out, "\n    \n![{alt}]({url})\n    \n");
	};
	match kind {
		Kind::Image(FileType::Jpeg) => image(out, "jpeg"),
		Kind::Image(file) => image(out, file.extension().expect("exported images have extensions")),
		_ => {
			let text = data_text(data, mime).unwrap_or_default();
			out.push('\n');
			match kind {
				Kind::Html => out.push_str(&dedent(&text)),
				Kind::Plain => out.push_str(&indent(&text)),
				_ => out.push_str(&text),
			}
			out.push('\n');
		},
	}
}

/// nbconvert's `indent` filter: four spaces before every line; a final
/// empty line stays unindented.
fn indent(text: &str) -> String {
	let mut out = String::with_capacity(text.len() + 16);
	out.push_str("    ");
	for c in text.chars() {
		out.push(c);
		if c == '\n' {
			out.push_str("    ");
		}
	}
	if out.ends_with("\n    ") {
		out.truncate(out.len() - 4);
	}
	out
}

/// nbconvert's `strip_ansi`: removes `ESC [ … final` sequences (the
/// shortest run up to a byte in `@`–`~`, within the line).
fn strip_ansi(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find("\x1b[") {
		let body = &rest[at + 2..];
		let end = body
			.char_indices()
			.take_while(|(_, c)| *c != '\n')
			.find(|(_, c)| ('@'..='~').contains(c));
		let Some((k, c)) = end else {
			out.push_str(&rest[..=at]);
			rest = &rest[at + 1..];
			continue;
		};
		out.push_str(&rest[..at]);
		rest = &body[k + c.len_utf8()..];
	}
	out.push_str(rest);
	out
}

/// Python's `textwrap.dedent`: the common leading spaces and tabs of the
/// non-blank lines removed, blank lines emptied.
fn dedent(text: &str) -> String {
	let blank = |line: &str| line.chars().all(py_space);
	let mut margin: Option<&str> = None;
	for line in text.split('\n').filter(|l| !blank(l)) {
		let lead = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
		margin = Some(match margin {
			None => lead,
			Some(m) => {
				let common = m
					.bytes()
					.zip(lead.bytes())
					.take_while(|(a, b)| a == b)
					.count();
				&m[..common]
			},
		});
	}
	let margin = margin.map_or_default(str::len);
	text
		.split('\n')
		.map(|line| if blank(line) { "" } else { &line[margin..] })
		.collect::<Vec<_>>()
		.join("\n")
}

/// nbconvert's `path2url`: each path component percent-encoded.
fn path_url(path: &str) -> String {
	let mut out = String::with_capacity(path.len());
	for b in path.bytes() {
		if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'-' | b'~') {
			out.push(char::from(b));
		} else {
			let _ = write!(out, "%{b:02X}");
		}
	}
	out
}

// ---------------------------------------------------------------------------
// HTML

/// The page's style sheet.
const CSS: &str = include_str!("../styles/export.css");

/// The notebook as a self-contained static HTML page titled `title`.
pub fn html(nb: &Notebook, title: &str) -> String {
	let mut out = String::with_capacity(16 * 1024);
	out.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
	out.push_str(
		"<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>",
	);
	escape(&mut out, title);
	out.push_str("</title>\n<style>\n");
	out.push_str(CSS);
	out.push_str("</style>\n</head>\n<body>\n<main>\n");
	for cell in &nb.cells {
		html_cell(&mut out, cell);
	}
	out.push_str("</main>\n</body>\n</html>\n");
	out
}

/// Appends `text` HTML-escaped.
fn escape(out: &mut String, text: &str) {
	for c in text.chars() {
		match c {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' => out.push_str("&quot;"),
			'\'' => out.push_str("&#39;"),
			c => out.push(c),
		}
	}
}

/// One cell of the page.
fn html_cell(out: &mut String, cell: &Cell) {
	let kind = cell.kind.name();
	out.push_str("<section class=\"cell ");
	out.push_str(kind);
	out.push_str("\" id=\"cell-");
	escape(out, &cell.id);
	out.push_str("\">\n");
	match cell.kind {
		CellKind::Code => {
			if !removes_source(cell) {
				out.push_str("<div class=\"prompt\">");
				let count = prompt_count(cell.execution_count);
				push_prompt(out, &stencil_i18n::tr!("export.input_prompt", count = count));
				out.push_str("</div><pre class=\"source\"><code>");
				escape(out, &cell.source);
				out.push_str("</code></pre>\n");
			}
			for output in &cell.outputs {
				html_output(out, output);
			}
		},
		CellKind::Markdown => {
			if !removes_source(cell) {
				out.push_str("<div class=\"markdown\">\n");
				markdown_html(out, &cell.source, cell.attachments.as_ref());
				out.push_str("</div>\n");
			}
		},
		CellKind::Raw => {
			if !removes_source(cell) {
				if Export::Html.includes_raw(raw_mimetype(cell)) {
					out.push_str("<div class=\"raw\">");
					out.push_str(&cell.source);
					out.push_str("</div>\n");
				} else {
					out.push_str("<pre class=\"raw\">");
					escape(out, &cell.source);
					out.push_str("</pre>\n");
				}
			}
		},
	}
	out.push_str("</section>\n");
}

/// An execution count inside a prompt (a blank when there is none).
fn prompt_count(count: Option<u32>) -> stencil_i18n::Arg<'static> {
	count.map_or_else(|| "\u{a0}".into(), Into::into)
}

/// Escape a translated prompt, keeping nbconvert's nonbreaking spaces.
fn push_prompt(out: &mut String, prompt: &str) {
	for (i, part) in prompt.split('\u{a0}').enumerate() {
		if i != 0 {
			out.push_str("&nbsp;");
		}
		escape(out, part);
	}
}

/// Markdown rendered as HTML: HTML blocks pass through, `attachment:`
/// references become data URIs.
fn markdown_html(
	out: &mut String,
	source: &str,
	attachments: Option<&BTreeMap<String, MimeBundle>>,
) {
	let mut source = source.to_owned();
	for (name, bundle) in attachments.into_iter().flatten() {
		let Some(mime) = bundle.attachment_key() else {
			continue;
		};
		let Some(data) = bundle.text(mime) else {
			continue;
		};
		let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
		source = source.replace(&format!("attachment:{name}"), &format!("data:{mime};base64,{data}"));
	}
	let doc = stencil_markdown::parse(&source, &Options::default());
	for block in &doc.blocks {
		match block {
			Block::Html(raw) => out.push_str(raw),
			block => out.push_str(&stencil_markdown::html::render_block(block)),
		}
		out.push('\n');
	}
}

/// One output row of the page.
fn html_output(out: &mut String, output: &Output) {
	out.push_str("<div class=\"prompt\">");
	if let Output::ExecuteResult { count, .. } = output {
		let count = prompt_count(*count);
		push_prompt(out, &stencil_i18n::tr!("export.output_prompt", count = count));
	}
	out.push_str("</div><div class=\"output\">");
	match output {
		Output::Stream { name, text } => {
			out.push_str(match name {
				Stream::Stdout => "<pre class=\"stream\">",
				Stream::Stderr => "<pre class=\"stream stderr\">",
			});
			ansi_html(out, text);
			out.push_str("</pre>");
		},
		Output::Error { traceback, .. } => {
			out.push_str("<pre class=\"error\">");
			ansi_html(out, &traceback.join("\n"));
			out.push_str("</pre>");
		},
		Output::DisplayData { data, metadata, .. } | Output::ExecuteResult { data, metadata, .. } => {
			html_data(out, data, metadata);
		},
	}
	out.push_str("</div>\n");
}

/// The best static representation of an output's data.
fn html_data(out: &mut String, data: &MimeBundle, metadata: &Map<String, Value>) {
	let choice = data.choose(Destination::Html);
	let Some((mime, kind)) = choice.show else {
		return;
	};
	match kind {
		Kind::Html => out.push_str(&data.text(mime).unwrap_or_default()),
		Kind::Image(file) => {
			let text = data.text(mime).unwrap_or_default();
			let encoded = if file == FileType::Svg {
				STANDARD.encode(text.as_bytes())
			} else {
				text.chars().filter(|c| !c.is_ascii_whitespace()).collect()
			};
			let _ = write!(out, "<img src=\"data:{};base64,{encoded}\"", file.mime());
			if let Some(size) = metadata.get(mime) {
				for key in ["width", "height"] {
					if let Some(n) = size.get(key).and_then(Value::as_f64) {
						let _ = write!(out, " {key}=\"{n}\"");
					}
				}
			}
			out.push_str(" alt=\"\">");
		},
		Kind::Markdown => {
			out.push_str("<div class=\"markdown\">");
			markdown_html(out, &data.text(mime).unwrap_or_default(), None);
			out.push_str("</div>");
		},
		Kind::Json => {
			out.push_str("<pre>");
			let json = data
				.get(mime)
				.map(|v| serde_json::to_string_pretty(v).unwrap_or_default());
			escape(out, &json.unwrap_or_default());
			out.push_str("</pre>");
		},
		_ => {
			out.push_str("<pre>");
			ansi_html(out, &data_text(data, mime).unwrap_or_default());
			out.push_str("</pre>");
		},
	}
}

/// ANSI-colored text as escaped HTML with styled spans.
fn ansi_html(out: &mut String, text: &str) {
	for span in ansi::parse(text) {
		let style = span.style;
		let (fg, bg) = if style.inverse {
			(
				Some(style.bg.map_or_else(|| "var(--bg)".to_owned(), css_color)),
				Some(style.fg.map_or_else(|| "var(--fg)".to_owned(), css_color)),
			)
		} else {
			(style.fg.map(css_color), style.bg.map(css_color))
		};
		let mut css = String::new();
		if let Some(fg) = fg {
			let _ = write!(css, "color:{fg};");
		}
		if let Some(bg) = bg {
			let _ = write!(css, "background-color:{bg};");
		}
		if style.bold {
			css.push_str("font-weight:bold;");
		}
		if style.dim {
			css.push_str("opacity:.6;");
		}
		if style.italic {
			css.push_str("font-style:italic;");
		}
		match (style.underline, style.strike) {
			(true, true) => css.push_str("text-decoration:underline line-through;"),
			(true, false) => css.push_str("text-decoration:underline;"),
			(false, true) => css.push_str("text-decoration:line-through;"),
			(false, false) => {},
		}
		if css.is_empty() {
			escape(out, &span.text);
		} else {
			let _ = write!(out, "<span style=\"{css}\">");
			escape(out, &span.text);
			out.push_str("</span>");
		}
	}
}

/// `JupyterLab`'s ANSI palette for the 16 standard and bright colors.
const PALETTE: [&str; 16] = [
	"#3e424d", "#e75c58", "#00a250", "#ddb62b", "#208ffb", "#d160c4", "#60c6c8", "#c5c1b4",
	"#282c36", "#b22b31", "#007427", "#b27d12", "#0065ca", "#a03196", "#258f8f", "#a1a6b2",
];

/// A color as CSS: the palette, the xterm 6×6×6 cube and gray ramp, or RGB.
fn css_color(color: Color) -> String {
	match color {
		Color::Indexed(n @ 0..=15) => PALETTE[usize::from(n)].to_owned(),
		Color::Indexed(n @ 16..=231) => {
			let n = n - 16;
			let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
			format!("#{:02x}{:02x}{:02x}", level(n / 36), level(n / 6 % 6), level(n % 6))
		},
		Color::Indexed(n) => {
			let v = 8 + (n - 232) * 10;
			format!("#{v:02x}{v:02x}{v:02x}")
		},
		Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
	}
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;

	fn varied() -> Notebook {
		Notebook::parse(include_str!("../tests/fixtures/varied.ipynb")).unwrap()
	}

	#[test]
	fn python_matches_nbconvert() {
		assert_eq!(python(&varied()), include_str!("../tests/fixtures/varied.py"));
	}

	#[test]
	fn markdown_matches_nbconvert() {
		let (text, files) = markdown(&varied(), "varied");
		assert_eq!(text, include_str!("../tests/fixtures/varied.md"));
		let mut names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
		names.sort_unstable();
		let expected: Vec<&str> = include_str!("../tests/fixtures/varied.md.files")
			.lines()
			.collect();
		assert_eq!(names, expected);
		for (name, bytes) in &files {
			if Path::new(name)
				.extension()
				.is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
			{
				assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "{name}");
			} else {
				assert!(bytes.starts_with(b"<?xml"), "{name}");
			}
		}
	}

	#[test]
	fn exported_files_stay_in_their_folder_and_apart() {
		let nb = Notebook::parse(
			r#"{"nbformat":4,"nbformat_minor":5,"metadata":{},"cells":[
			{"id":"a","cell_type":"code","execution_count":1,"metadata":{},"source":"","outputs":[
			{"output_type":"display_data","metadata":{"filename":"../../one/plot.png"},"data":{"image/png":"b25l"}},
			{"output_type":"display_data","metadata":{"filename":"..\\two\\Plot.png"},"data":{"image/png":"dHdv"}},
			{"output_type":"display_data","metadata":{"filename":"NUL.png"},"data":{"image/png":"bnVs"}}]},
			{"id":"b","cell_type":"markdown","metadata":{},"source":"![up](attachment:../../plot.png)",
			"attachments":{"../../plot.png":{"image/png":"dXA="}}}]}"#,
		)
		.unwrap();
		let (text, files) = markdown(&nb, "n");
		let bytes: Vec<&[u8]> = files.iter().map(|(_, bytes)| bytes.as_slice()).collect();
		assert_eq!(bytes, [b"one".as_slice(), b"two", b"nul", b"up"]);
		let mut seen = Vec::new();
		for (path, _) in &files {
			let name = path
				.strip_prefix("n_files/")
				.expect("inside the export's folder");
			assert!(!name.contains(['/', '\\']) && name != "..", "{path}");
			assert!(!name.to_ascii_lowercase().starts_with("nul"), "{path}");
			assert!(!seen.contains(&path.to_ascii_lowercase()), "{path} is written twice");
			seen.push(path.to_ascii_lowercase());
			assert!(text.contains(&format!("({path})")), "{path} is not linked in {text}");
		}
	}

	#[test]
	fn ipython_syntax_is_rewritten_like_ipython() {
		let cases = [
			("x = 1", "x = 1\n"),
			("\n  \n  a\n  b", "a\nb\n"),
			(">>> a\n... b\n", "a\nb\n"),
			("In [1]: x\n   ...: y", "x\ny\n"),
			("obj.attr?", "get_ipython().run_line_magic('pinfo', 'obj.attr')\n"),
			("x??", "get_ipython().run_line_magic('pinfo2', 'x')\n"),
			("a[0]?", "get_ipython().run_line_magic('pinfo', 'a[0]')\n"),
			("np.*load*?", "get_ipython().run_line_magic('psearch', 'np.*load*')\n"),
			("%time?", "get_ipython().run_line_magic('pinfo', '%time')\n"),
			("?", "get_ipython().show_usage()\n"),
			("%%time\n", "get_ipython().run_cell_magic('time', '', '')\n"),
			("if x:\n    y = !ls\n", "if x:\n    y = get_ipython().getoutput('ls')\n"),
			("x = (1,\n%a)\n", "x = (1,\n%a)\n"),
			(
				"s = \"\"\"\n%not\n\"\"\"\n%yes",
				"s = \"\"\"\n%not\n\"\"\"\nget_ipython().run_line_magic('yes', '')\n",
			),
			("a = 1 \\\n!b", "a = 1 \\\n!b\n"),
			("!echo \\\n more", "get_ipython().system('echo   more')\n"),
			("x == %y", "x == %y\n"),
			("print('%s' % x)  # !no", "print('%s' % x)  # !no\n"),
			(",f a b", "f(\"a\", \"b\")\n"),
			("/f a b", "f(a, b)\n"),
			("x? # c", "x? # c\n"),
			("  %time x\n  y", "get_ipython().run_line_magic('time', 'x')\ny\n"),
			(
				"for i in x:\n    %time f(i)\n",
				"for i in x:\n    get_ipython().run_line_magic('time', 'f(i)')\n",
			),
			("y = %who_ls str", "y = get_ipython().run_line_magic('who_ls', 'str')\n"),
			("z = 5 if a else b?", "get_ipython().run_line_magic('pinfo', 'b')\n"),
			("?x", "get_ipython().run_line_magic('pinfo', 'x')\n"),
			("f(a=1)\n%m", "f(a=1)\nget_ipython().run_line_magic('m', '')\n"),
			// The cell is dedented as a whole; whitespace-only lines empty.
			("def f():\n    x\n    \n    y", "def f():\n    x\n\n    y\n"),
			("  a\n    b\n  \n", "a\n  b\n\n"),
			("x = 1\n\u{c}\ny\n", "x = 1\n\ny\n"),
		];
		for (source, expected) in cases {
			assert_eq!(ipython_to_python(source), expected, "{source:?}");
		}
	}

	#[test]
	fn python_repr() {
		assert_eq!(py_repr("a'b"), "\"a'b\"");
		assert_eq!(py_repr("a'b\"c\n\t\\"), "'a\\'b\"c\\n\\t\\\\'");
		assert_eq!(py_repr("é\u{0}\u{7f}\u{a0}\u{2028}🧪"), "'é\\x00\\x7f\\xa0\\u2028🧪'");
	}

	#[test]
	fn text_helpers_match_python() {
		assert_eq!(indent("a\nb\n"), "    a\n    b\n");
		assert_eq!(indent("a\n\nb"), "    a\n    \n    b");
		assert_eq!(dedent("  a\n\n    b\n  \n"), "a\n\n  b\n\n");
		assert_eq!(dedent("\ta\n  b"), "\ta\n  b");
		assert_eq!(strip_ansi("\x1b[31mred\x1b[0m \x1b[1;32mok\x1b"), "red ok\x1b");
		assert_eq!(path_url("a b/ü.png"), "a%20b/%C3%BC.png");
	}

	#[test]
	fn html_page_is_self_contained() {
		let page = html(&varied(), "Vari<ed>");
		assert!(page.starts_with("<!DOCTYPE html>"));
		assert!(page.contains("<title>Vari&lt;ed&gt;</title>"));
		// Markdown rendered, attachments inlined.
		assert!(page.contains("<h1>Title ✨</h1>"));
		assert!(page.contains("src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAAC"));
		// HTML outputs pass through, images inline, ANSI colored.
		assert!(page.contains("<table border=\"1\" class=\"dataframe\">"));
		assert!(page.contains("<img src=\"data:image/png;base64,iVBOR"));
		assert!(page.contains("width=\"400\" height=\"300\""));
		assert!(page.contains("<img src=\"data:image/svg+xml;base64,"));
		assert!(page.contains("<span style=\"color:#e75c58;\">ZeroDivisionError</span>"));
		assert!(page.contains("<pre class=\"stream stderr\">err\n</pre>"));
		assert!(page.contains("Out[2]:"));
		assert!(!page.contains('\x1b'));
		assert!(!page.contains("src=\"http"));
	}

	#[test]
	fn ansi_colors_as_css() {
		assert_eq!(css_color(Color::Indexed(196)), "#ff0000");
		assert_eq!(css_color(Color::Indexed(16)), "#000000");
		assert_eq!(css_color(Color::Indexed(244)), "#808080");
		let mut out = String::new();
		ansi_html(&mut out, "\x1b[7m<x>\x1b[0m");
		assert_eq!(
			out,
			"<span style=\"color:var(--bg);background-color:var(--fg);\">&lt;x&gt;</span>"
		);
	}
}
