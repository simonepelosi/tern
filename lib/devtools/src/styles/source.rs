//! Rule text in a stylesheet's source: the authored declarations of the run
//! a flattened rule starts at, and the edits Styles makes to them as
//! splices of the source (the rest of the sheet keeps its text).
//!
//! The engine flattens CSS Nesting ([`stencil_ui::css::StyleRule`]): a rule
//! starts at its selector (`.a {`), or, for declarations after a nested rule
//! or inside a nested `@media`, at its first declaration. Its run is the
//! declarations from there to the block's `}` or the next nested rule.
//! Disabled declarations are comments holding one declaration
//! (`/* color: red; */`), as Chrome writes them.

use std::ops::Range;

/// One authored declaration of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authored {
	/// The property name as written.
	pub name:      String,
	/// The value as written, without `!important`.
	pub value:     String,
	/// `!important`.
	pub important: bool,
	/// Not commented out.
	pub enabled:   bool,
	/// Its bytes in the source: the declaration with its `;`, or the whole
	/// comment.
	pub span:      Range<usize>,
	/// It ends with `;`.
	pub semicolon: bool,
}

impl Authored {
	/// `name: value` with ` !important`, without `;`.
	pub fn text(&self) -> String {
		declaration(&self.name, &self.value, self.important)
	}
}

/// `name: value[ !important]`.
pub fn declaration(name: &str, value: &str, important: bool) -> String {
	if important {
		format!("{name}: {value} !important")
	} else {
		format!("{name}: {value}")
	}
}

/// A run of declarations in a sheet's source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
	/// The selector prelude (trimmed), when the run starts at its rule's
	/// selector.
	pub prelude: Option<Range<usize>>,
	/// Where the run's text begins: after `{`, or at its first declaration.
	pub start:   usize,
	/// Where it ends: the block's `}` or the next nested rule.
	pub end:     usize,
	/// Its declarations in source order, disabled ones included.
	pub decls:   Vec<Authored>,
}

/// A source edit: `range` becomes `text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Splice {
	/// Replaced bytes.
	pub range: Range<usize>,
	/// Their replacement.
	pub text:  String,
}

impl Splice {
	/// `source` with the splice applied.
	pub fn apply(&self, source: &str) -> String {
		let mut out = String::with_capacity(source.len() + self.text.len());
		out.push_str(&source[..self.range.start]);
		out.push_str(&self.text);
		out.push_str(&source[self.range.end..]);
		out
	}

	/// Where byte `offset` of the old source lands in the new one (inside
	/// the replaced bytes: at their start).
	pub fn shift(&self, offset: usize) -> usize {
		if offset <= self.range.start {
			offset
		} else if offset >= self.range.end {
			offset - self.range.len() + self.text.len()
		} else {
			self.range.start
		}
	}
}

/// The byte offset of 1-based `line` and `column` (cssparser's: UTF-16
/// code units) in `source`.
pub fn offset(source: &str, line: u32, column: u32) -> Option<usize> {
	let mut at = 0;
	for _ in 1..line {
		at += line_end(&source[at..])?;
	}
	let mut units = 1;
	for (i, c) in source[at..].char_indices() {
		if units >= column {
			return Some(at + i);
		}
		if matches!(c, '\n' | '\r' | '\x0C') {
			return None;
		}
		units += u32::try_from(c.len_utf16()).unwrap_or(1);
	}
	(units >= column).then_some(source.len())
}

/// Bytes up to and including the first line break of `text` (`\r\n`
/// counts once).
fn line_end(text: &str) -> Option<usize> {
	let b = text.as_bytes();
	let i = b
		.iter()
		.position(|&c| matches!(c, b'\n' | b'\r' | b'\x0C'))?;
	Some(if b[i] == b'\r' && b.get(i + 1) == Some(&b'\n') {
		i + 2
	} else {
		i + 1
	})
}

/// The 1-based line and column (UTF-16 units) of byte `offset`.
pub fn position(source: &str, offset: usize) -> (u32, u32) {
	let mut line = 1;
	let mut start = 0;
	while let Some(end) = line_end(&source[start..]) {
		if start + end > offset {
			break;
		}
		start += end;
		line += 1;
	}
	let column = source[start..offset.min(source.len())]
		.chars()
		.map(char::len_utf16)
		.sum::<usize>();
	(line, u32::try_from(column + 1).unwrap_or(u32::MAX))
}

/// What ends a scan at nesting depth 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
	/// `;` at this byte.
	Semicolon(usize),
	/// `{` at this byte.
	Open(usize),
	/// `}` at this byte.
	Close(usize),
	/// The end of the source.
	End,
}

/// Scans from `from` to the first `;`, `{` or `}` outside strings,
/// comments, parentheses and brackets.
fn scan(source: &str, from: usize) -> Stop {
	let b = source.as_bytes();
	let mut depth = 0usize;
	let mut i = from;
	while i < b.len() {
		match b[i] {
			b'/' if b.get(i + 1) == Some(&b'*') => {
				i = comment_end(source, i);
				continue;
			},
			q @ (b'"' | b'\'') => {
				i = string_end(b, i, q);
				continue;
			},
			b'\\' => i += 1,
			b'(' | b'[' => depth += 1,
			b')' | b']' => depth = depth.saturating_sub(1),
			b';' if depth == 0 => return Stop::Semicolon(i),
			b'{' if depth == 0 => return Stop::Open(i),
			b'}' if depth == 0 => return Stop::Close(i),
			_ => {},
		}
		i += 1;
	}
	Stop::End
}

/// The byte after the comment starting at `at` (`/*`).
fn comment_end(source: &str, at: usize) -> usize {
	source[at + 2..]
		.find("*/")
		.map_or(source.len(), |i| at + 2 + i + 2)
}

/// The byte after the string starting at `at` (quote `q`).
const fn string_end(b: &[u8], at: usize, q: u8) -> usize {
	let mut i = at + 1;
	while i < b.len() {
		match b[i] {
			b'\\' => i += 2,
			c if c == q => return i + 1,
			b'\n' => return i,
			_ => i += 1,
		}
	}
	b.len()
}

/// The run starting at byte `at`: a rule's selector or a declaration.
pub fn run(source: &str, at: usize) -> Option<Run> {
	if at > source.len() || !source.is_char_boundary(at) {
		return None;
	}
	let at = at + (source[at..].len() - source[at..].trim_start().len());
	let (prelude, start) = match scan(source, at) {
		Stop::Open(open) => {
			let text = &source[at..open];
			let trimmed = text.trim_end();
			(Some(at..at + trimmed.len()), open + 1)
		},
		// A run starting at a declaration takes the disabled ones before it.
		_ => (None, back_over_disabled(source, at)),
	};
	let mut decls = Vec::new();
	let mut i = start;
	let b = source.as_bytes();
	let end = loop {
		while i < b.len() && b[i].is_ascii_whitespace() {
			i += 1;
		}
		if i >= b.len() {
			break b.len();
		}
		if source[i..].starts_with("/*") {
			let close = comment_end(source, i);
			let body = &source[i + 2..close];
			let inner = body.strip_suffix("*/").unwrap_or(body).trim();
			if let Some(d) = disabled(inner, i..close) {
				decls.push(d);
			}
			i = close;
			continue;
		}
		if b[i] == b'}' {
			break i;
		}
		match scan(source, i) {
			Stop::Open(_) => break i,
			Stop::Semicolon(semi) => {
				if let Some(d) = parse(&source[i..semi], i..semi + 1, true) {
					decls.push(d);
				}
				i = semi + 1;
			},
			Stop::Close(close) => {
				let text = source[i..close].trim_end();
				if let Some(d) = parse(text, i..i + text.len(), false) {
					decls.push(d);
				}
				break close;
			},
			Stop::End => {
				let text = source[i..].trim_end();
				if let Some(d) = parse(text, i..i + text.len(), false) {
					decls.push(d);
				}
				break source.len();
			},
		}
	};
	Some(Run { prelude, start, end, decls })
}

/// The start of the disabled declarations (comments) right before `at`,
/// else `at`.
fn back_over_disabled(source: &str, at: usize) -> usize {
	let mut start = at;
	loop {
		let before = source[..start].trim_end();
		let Some(open) = before.strip_suffix("*/").and_then(|b| b.rfind("/*")) else {
			return start;
		};
		let inner = before[open + 2..before.len() - 2].trim();
		if disabled(inner, open..before.len()).is_none() {
			return start;
		}
		start = open;
	}
}

/// A declaration `text` (without its `;`) spanning `span`.
fn parse(text: &str, span: Range<usize>, semicolon: bool) -> Option<Authored> {
	let (name, value) = text.split_once(':')?;
	let name = name.trim();
	if name.is_empty()
		|| !name
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
	{
		return None;
	}
	let (value, important) = strip_important(value.trim());
	Some(Authored {
		name: name.to_owned(),
		value: value.to_owned(),
		important,
		enabled: true,
		span,
		semicolon,
	})
}

/// A comment's `inner` text as a disabled declaration (one declaration,
/// with or without its `;`).
fn disabled(inner: &str, span: Range<usize>) -> Option<Authored> {
	let text = inner.strip_suffix(';').unwrap_or(inner).trim_end();
	if text.contains(['{', '}', ';']) {
		return None;
	}
	let mut d = parse(text, span, true)?;
	d.enabled = false;
	Some(d)
}

/// `value` without a trailing `!important` (any case, spaces allowed after
/// `!`), and whether it had one.
pub fn strip_important(value: &str) -> (&str, bool) {
	let lower = value.to_ascii_lowercase();
	if let Some(rest) = lower.strip_suffix("important")
		&& let Some(bang) = rest.trim_end().strip_suffix('!')
	{
		return (value[..bang.len()].trim_end(), true);
	}
	(value, false)
}

impl Run {
	/// What separates declarations in this run: a line break and the
	/// indentation of its declarations (or of the rule's selector plus a
	/// tab), or a space for one-line rules.
	fn separator(&self, source: &str) -> String {
		if let Some(first) = self.decls.first() {
			let before = &source[..first.span.start];
			let line = before.rfind(['\n', '\r']).map_or_default(|i| i + 1);
			if before[line..].trim().is_empty() {
				return format!("\n{}", &before[line..]);
			}
			return " ".to_owned();
		}
		let body = &source[self.start..self.end];
		if !body.contains('\n') {
			return " ".to_owned();
		}
		let at = self.prelude.as_ref().map_or(self.start, |p| p.start);
		let line = source[..at].rfind(['\n', '\r']).map_or_default(|i| i + 1);
		let indent: String = source[line..at]
			.chars()
			.take_while(|c| *c == ' ' || *c == '\t')
			.collect();
		format!("\n{indent}\t")
	}

	/// Sets declaration `index` to `text` (`name: value[ !important]`,
	/// without `;`), enabling it; empty text removes it.
	pub fn replace(&self, source: &str, index: usize, text: &str) -> Option<Splice> {
		let d = self.decls.get(index)?;
		let text = text.trim().trim_end_matches(';').trim_end();
		if text.is_empty() {
			return Some(self.remove(source, index));
		}
		Some(Splice { range: d.span.clone(), text: format!("{text};") })
	}

	/// Removes declaration `index` with the line break and indentation
	/// before it (when it starts its line).
	fn remove(&self, source: &str, index: usize) -> Splice {
		let span = self.decls[index].span.clone();
		let before = &source[self.start..span.start];
		let lead = before.len() - before.trim_end_matches([' ', '\t']).len();
		let from = span.start - lead;
		let from = if source[..from].ends_with("\r\n") && from - 2 >= self.start {
			from - 2
		} else if (source[..from].ends_with('\n') || source[..from].ends_with('\r'))
			&& from > self.start
		{
			from - 1
		} else {
			span.start
		};
		let after = &source[span.end..];
		let trail = if from == span.start {
			after.len() - after.trim_start_matches([' ', '\t']).len()
		} else {
			0
		};
		Splice { range: from..span.end + trail, text: String::new() }
	}

	/// Comments declaration `index` out (`/* … */`) or back in.
	pub fn toggle(&self, source: &str, index: usize, on: bool) -> Option<Splice> {
		let d = self.decls.get(index)?;
		if d.enabled == on {
			return None;
		}
		let text = if on {
			format!("{};", d.text())
		} else {
			format!("/* {}; */", source[d.span.clone()].trim_end_matches(';').trim_end())
		};
		Some(Splice { range: d.span.clone(), text })
	}

	/// Inserts `text` (a declaration without `;`) before declaration
	/// `index` (`decls.len()`: after the last one).
	pub fn insert(&self, source: &str, index: usize, text: &str) -> Option<Splice> {
		let text = text.trim().trim_end_matches(';').trim_end();
		if text.is_empty() || index > self.decls.len() {
			return None;
		}
		let sep = self.separator(source);
		if let Some(d) = self.decls.get(index) {
			let at = d.span.start;
			return Some(Splice { range: at..at, text: format!("{text};{sep}") });
		}
		match self.decls.last() {
			Some(last) => {
				let at = last.span.end;
				let end = if !last.enabled && !source[..at].ends_with("*/") {
					" */"
				} else if last.semicolon {
					""
				} else {
					";"
				};
				Some(Splice { range: at..at, text: format!("{end}{sep}{text};") })
			},
			None if sep == " " => {
				Some(Splice { range: self.start..self.end, text: format!(" {text}; ") })
			},
			None => Some(Splice { range: self.start..self.start, text: format!("{sep}{text};") }),
		}
	}

	/// Replaces the rule's selector text.
	pub fn selector(&self, text: &str) -> Option<Splice> {
		let prelude = self.prelude.clone()?;
		let text = text.trim();
		(!text.is_empty()).then(|| Splice { range: prelude, text: text.to_owned() })
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::css::{self, DeclValue, Property, Stylesheet};

	use super::{Run, offset, position, run};

	/// The run of rule `i` of `source` (as the engine flattened it).
	fn run_of(source: &str, i: usize) -> Run {
		let (sheet, errors) = css::parse_stylesheet(source, "t.css");
		assert!(errors.is_empty(), "{errors:?}");
		let rule = &sheet.rules[i];
		let at = offset(source, rule.line, rule.column).expect("offset");
		run(source, at).expect("run")
	}

	/// `source` parsed (asserting it parses cleanly).
	fn parsed(source: &str) -> Stylesheet {
		let (sheet, errors) = css::parse_stylesheet(source, "t.css");
		assert!(errors.is_empty(), "{source}\n{errors:?}");
		sheet
	}

	/// `(property name, value)` of a rule's declarations.
	fn decls(sheet: &Stylesheet, i: usize) -> Vec<(String, String)> {
		sheet.rules[i]
			.declarations
			.iter()
			.map(|d| {
				let name = match &d.value {
					DeclValue::Custom { name, .. } => name.to_string(),
					_ => d.property.name().to_owned(),
				};
				(name, d.value.to_string())
			})
			.collect()
	}

	fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
		list
			.iter()
			.map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
			.collect()
	}

	#[test]
	fn offsets_and_positions_agree() {
		let src = "a{}\r\n.é {\n\tcolor: red;\n}";
		let at = offset(src, 3, 2).unwrap();
		assert_eq!(&src[at..at + 5], "color");
		assert_eq!(position(src, at), (3, 2));
		// Columns count UTF-16 units: `é` is one, though two bytes.
		let brace = offset(src, 2, 4).unwrap();
		assert_eq!(&src[brace..=brace], "{");
		assert_eq!(position(src, brace), (2, 4));
		let sheet = parsed(src);
		assert_eq!(sheet.rules.len(), 1, "the empty rule files nothing");
		assert_eq!((sheet.rules[0].line, sheet.rules[0].column), (2, 1));
	}

	#[test]
	fn changing_a_value_rewrites_only_that_declaration() {
		let src = ".a {\n\tcolor: red;\n\tpadding: 4px 8px !important;\n}\n.b { color: blue }\n";
		let r = run_of(src, 0);
		assert_eq!(r.decls.len(), 2);
		assert_eq!(r.decls[1].value, "4px 8px");
		assert!(r.decls[1].important);
		let out = r
			.replace(src, 1, "padding: 2px !important")
			.unwrap()
			.apply(src);
		assert_eq!(out, ".a {\n\tcolor: red;\n\tpadding: 2px !important;\n}\n.b { color: blue }\n");
		let sheet = parsed(&out);
		assert_eq!(sheet.rules[0].declarations.len(), 5);
		assert!(sheet.rules[0].declarations[1..].iter().all(|d| d.important));
		assert_eq!(sheet.rules[0].declarations[1].property, Property::PaddingTop);
		assert_eq!(sheet.rules[0].declarations[1].value.to_string(), "2px");
	}

	#[test]
	fn toggling_comments_out_and_back_in() {
		let src = ".a {\n\tcolor: red;\n\twidth: 3px;\n}\n";
		let r = run_of(src, 0);
		let off = r.toggle(src, 0, false).unwrap().apply(src);
		assert_eq!(off, ".a {\n\t/* color: red; */\n\twidth: 3px;\n}\n");
		assert_eq!(decls(&parsed(&off), 0), pairs(&[("width", "3px")]));
		let r = run_of(&off, 0);
		assert_eq!(r.decls.len(), 2);
		assert!(!r.decls[0].enabled);
		assert_eq!((r.decls[0].name.as_str(), r.decls[0].value.as_str()), ("color", "red"));
		let on = r.toggle(&off, 0, true).unwrap().apply(&off);
		assert_eq!(on, src);
	}

	#[test]
	fn unterminated_comments_are_consumed_to_eof() {
		for src in ["/*", "/*/", "/*€", "/*中🙂"] {
			let r = run(src, 0).unwrap();
			assert_eq!(r.start, 0, "{src}");
			assert_eq!(r.end, src.len(), "{src}");
			assert!(r.decls.is_empty(), "{src}");
		}
	}

	#[test]
	fn disabled_declarations_keep_multibyte_values_in_comments() {
		for (src, comment, expected) in [
			(
				".a { color: red; /* content: \"€\"",
				"/* content: \"€\"",
				".a { color: red; content: \"€\";",
			),
			(
				".a { color: red; /* content: \"€\" */ }",
				"/* content: \"€\" */",
				".a { color: red; content: \"€\"; }",
			),
		] {
			let r = run(src, 0).unwrap();
			assert_eq!(r.decls.len(), 2);
			assert!(r.decls[0].enabled);
			let d = &r.decls[1];
			assert!(!d.enabled);
			assert_eq!((d.name.as_str(), d.value.as_str()), ("content", "\"€\""));
			assert_eq!(&src[d.span.clone()], comment);
			assert_eq!(r.toggle(src, 1, true).unwrap().apply(src), expected);
		}
	}

	#[test]
	fn appending_after_an_unterminated_comment_keeps_the_new_declaration_enabled() {
		let src = ".a { color: red; /* opacity:0";
		let r = run(src, 0).unwrap();
		let added = r.insert(src, 2, "width: 2px").unwrap().apply(src);
		assert_eq!(added, ".a { color: red; /* opacity:0 */ width: 2px;");
		assert_eq!(decls(&parsed(&added), 0), pairs(&[("color", "#ff0000"), ("width", "2px")]));
	}

	#[test]
	fn adding_and_removing_declarations() {
		let src = ".a {\n\tcolor: red;\n}\n.b{width:1px}\n.c {}\n";
		let r = run_of(src, 0);
		let added = r.insert(src, 1, "--gap: 4px").unwrap().apply(src);
		assert_eq!(added, ".a {\n\tcolor: red;\n\t--gap: 4px;\n}\n.b{width:1px}\n.c {}\n");
		assert_eq!(decls(&parsed(&added), 0), pairs(&[("color", "#ff0000"), ("--gap", "4px")]));
		let r = run_of(&added, 1);
		let one_line = r.insert(&added, 1, "height: 2px").unwrap().apply(&added);
		assert!(one_line.contains(".b{width:1px; height: 2px;}"), "{one_line}");
		let r = run_of(&one_line, 0);
		let removed = r.replace(&one_line, 0, "").unwrap().apply(&one_line);
		assert!(removed.starts_with(".a {\n\t--gap: 4px;\n}"), "{removed}");
		// An empty rule takes its first declaration inside its braces.
		let at = removed.find(".c").unwrap();
		let r = run(&removed, at).unwrap();
		let filled = r.insert(&removed, 0, "top: 0").unwrap().apply(&removed);
		assert!(filled.ends_with(".c { top: 0; }\n"), "{filled}");
		assert_eq!(decls(&parsed(&filled), 2), pairs(&[("top", "0px")]));
	}

	#[test]
	fn nested_rules_edit_their_own_run() {
		let src = ".a {\n\tcolor: red;\n\t& .b {\n\t\tcolor: blue;\n\t}\n\twidth: 1px;\n\t@media \
		           (max-width: 600px) {\n\t\twidth: 2px;\n\t}\n}\n";
		let sheet = parsed(src);
		assert_eq!(sheet.rules.len(), 4);
		// The parent's leading run stops at the nested rule.
		let r = run_of(src, 0);
		assert_eq!(r.decls.len(), 1);
		assert!(r.prelude.is_some());
		// The nested rule's run is its own block.
		let nested = run_of(src, 1);
		assert_eq!(nested.decls[0].value, "blue");
		let out = nested.replace(src, 0, "color: green").unwrap().apply(src);
		let sheet = parsed(&out);
		assert_eq!(decls(&sheet, 0), pairs(&[("color", "#ff0000")]));
		assert_eq!(decls(&sheet, 1), pairs(&[("color", "#008000")]));
		// Declarations after the nested rule run from the first of them.
		let after = run_of(&out, 2);
		assert!(after.prelude.is_none());
		assert_eq!(after.decls.len(), 1);
		let out2 = after.insert(&out, 1, "height: 3px").unwrap().apply(&out);
		let sheet = parsed(&out2);
		assert_eq!(decls(&sheet, 2), pairs(&[("width", "1px"), ("height", "3px")]));
		// Inside the nested `@media`.
		let media = run_of(&out2, 3);
		let out3 = media.toggle(&out2, 0, false).unwrap().apply(&out2);
		let sheet = parsed(&out3);
		assert_eq!(sheet.rules.len(), 3, "the emptied @media run files nothing");
		assert_eq!(decls(&sheet, 2), pairs(&[("width", "1px"), ("height", "3px")]));
	}

	#[test]
	fn selectors_are_rewritten_in_place() {
		let src = "/* c { } */ .a, .b > i { color: red }";
		let r = run_of(src, 0);
		let out = r.selector(".z").unwrap().apply(src);
		assert_eq!(out, "/* c { } */ .z { color: red }");
		let sheet = parsed(&out);
		assert_eq!(sheet.rules[0].selectors.len(), 1);
		assert_eq!(sheet.rules[0].selectors[0].to_string(), ".z");
	}

	#[test]
	fn strings_and_functions_do_not_end_a_declaration() {
		let src =
			".a { content: \"a;}b\"; background-image: url(\"x;y.png\"); width: calc(1px + 2px) }";
		let r = run_of(src, 0);
		let names: Vec<&str> = r.decls.iter().map(|d| d.name.as_str()).collect();
		assert_eq!(names, ["content", "background-image", "width"]);
		assert!(!r.decls[2].semicolon);
	}
}
