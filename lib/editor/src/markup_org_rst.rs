//! Org-mode (`.org`) and `reStructuredText` (`.rst`, `.rest`) converters to
//! GitHub Flavored Markdown for [`crate::markup::MarkupView`].
//!
//! Both parsers are pure-Rust, iterative (bounded nesting depth), and tolerant
//! of untrusted, malformed, or large inputs.

use std::{borrow::Cow, fmt::Write, path::Path};

use stencil_filetype::{Class, FileType};
use stencil_hash::HashMap;

use crate::markup::MarkupConverter;

/// Maximum recursive nesting depth for container blocks (quotes, admonitions)
/// and inline emphasis spans.
const MAX_DEPTH: usize = 16;

/// Markup converter for Org-mode (`.org`) documents.
pub const ORG_CONVERTER: MarkupConverter = MarkupConverter {
	name:        "org",
	matches:     matches_org,
	to_markdown: org_to_markdown_bytes,
};

/// Markup converter for `reStructuredText` (`.rst`, `.rest`) documents.
pub const RST_CONVERTER: MarkupConverter = MarkupConverter {
	name:        "rst",
	matches:     matches_rst,
	to_markdown: rst_to_markdown_bytes,
};

/// Returns whether `head` is non-binary valid UTF-8 (allowing a multibyte
/// character to be cut at [`crate::SNIFF_LEN`] when `head` is a truncated
/// prefix).
fn is_non_binary_utf8(head: &[u8]) -> bool {
	let window = &head[..head.len().min(crate::SNIFF_LEN)];
	if memchr::memchr(0, window).is_some() {
		return false;
	}
	match std::str::from_utf8(window) {
		Ok(_) => true,
		Err(e) => head.len() >= crate::SNIFF_LEN && e.error_len().is_none(),
	}
}

/// Matches `.org` files containing non-binary UTF-8.
fn matches_org(path: &Path, head: &[u8]) -> bool {
	FileType::from_path(path) == Some(FileType::Org) && is_non_binary_utf8(head)
}

/// Matches `.rst` and `.rest` files containing non-binary UTF-8.
fn matches_rst(path: &Path, head: &[u8]) -> bool {
	FileType::from_path(path) == Some(FileType::Rst) && is_non_binary_utf8(head)
}

/// Rejects binary NUL bytes and decodes `bytes` as UTF-8 (lossily replacing any
/// stray invalid byte sequences), stripping a leading UTF-8 BOM and normalizing
/// CRLF/CR line endings to LF.
fn decode_source<'a>(bytes: &'a [u8], format: &str) -> Result<Cow<'a, str>, String> {
	if memchr::memchr(0, bytes).is_some() {
		return Err(format!("{format}: binary content cannot be rendered as markup"));
	}
	let raw = String::from_utf8_lossy(bytes);
	match raw {
		Cow::Borrowed(s) => {
			let s = s.strip_prefix('\u{feff}').unwrap_or(s);
			if s.contains('\r') {
				Ok(Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n")))
			} else {
				Ok(Cow::Borrowed(s))
			}
		},
		Cow::Owned(s) => {
			let s = s.strip_prefix('\u{feff}').unwrap_or(&s);
			Ok(Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n")))
		},
	}
}

/// Converts Org-mode `bytes` to GFM Markdown.
fn org_to_markdown_bytes(_path: &Path, bytes: &[u8]) -> Result<String, String> {
	let src = decode_source(bytes, "org")?;
	Ok(org_to_markdown(&src))
}

/// Converts `reStructuredText` `bytes` to GFM Markdown.
fn rst_to_markdown_bytes(_path: &Path, bytes: &[u8]) -> Result<String, String> {
	let src = decode_source(bytes, "rst")?;
	Ok(rst_to_markdown(&src))
}

// ── Shared Markdown emission helpers ─────────────────────────────────────────

/// Ensures `out` ends with a blank line separation before emitting a new block.
fn ensure_block_sep(out: &mut String) {
	if out.is_empty() {
		return;
	}
	if !out.ends_with('\n') {
		out.push('\n');
	}
	if !out.ends_with("\n\n") {
		out.push('\n');
	}
}

/// Appends an inline CommonMark code span, picking a backtick fence longer than
/// any run inside `code` and space-padding when `code` begins or ends with a
/// backtick.
fn push_code_span(out: &mut String, code: &str) {
	let mut max_run = 0usize;
	let mut cur_run = 0usize;
	for b in code.bytes() {
		if b == b'`' {
			cur_run += 1;
			if cur_run > max_run {
				max_run = cur_run;
			}
		} else {
			cur_run = 0;
		}
	}
	let ticks = max_run + 1;
	let pad = code.starts_with('`')
		|| code.ends_with('`')
		|| (code.starts_with(' ') && code.ends_with(' ') && code.bytes().any(|b| b != b' '));
	for _ in 0..ticks {
		out.push('`');
	}
	if pad {
		out.push(' ');
	}
	out.push_str(code);
	if pad {
		out.push(' ');
	}
	for _ in 0..ticks {
		out.push('`');
	}
}

/// Computes the common leading column indentation across non-empty lines,
/// treating tabs as 4 spaces.
fn min_indent(lines: &[&str]) -> usize {
	let mut min = usize::MAX;
	for line in lines {
		if line.trim().is_empty() {
			continue;
		}
		let ind = leading_indent(line);
		if ind < min {
			min = ind;
		}
	}
	if min == usize::MAX { 0 } else { min }
}

/// Leading indentation width of `line` (tabs expanded to 4 spaces).
fn leading_indent(line: &str) -> usize {
	let mut cols = 0usize;
	for b in line.bytes() {
		match b {
			b' ' => cols += 1,
			b'\t' => cols += 4,
			_ => break,
		}
	}
	cols
}

/// Strips up to `cols` columns of leading whitespace from `line`.
fn strip_indent(line: &str, cols: usize) -> &str {
	let mut skipped = 0usize;
	for (i, b) in line.bytes().enumerate() {
		if skipped >= cols {
			return &line[i..];
		}
		match b {
			b' ' => skipped += 1,
			b'\t' => skipped += 4,
			_ => return &line[i..],
		}
	}
	""
}

/// Emits a fenced code block with optional `lang`, dedenting common leading
/// whitespace and choosing a backtick fence that cannot collide with content.
fn push_fenced_code(out: &mut String, lang: &str, lines: &[&str]) {
	ensure_block_sep(out);
	let dedent = min_indent(lines);
	let mut max_ticks = 2usize;
	for line in lines {
		let trimmed = strip_indent(line, dedent).trim_start();
		let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
		if ticks > max_ticks {
			max_ticks = ticks;
		}
	}
	let fence_len = max_ticks + 1;
	for _ in 0..fence_len {
		out.push('`');
	}
	if !lang.is_empty() {
		out.push_str(lang);
	}
	out.push('\n');
	// Trim leading and trailing completely blank lines inside fenced blocks
	// only at the outer edges if the block has content.
	for line in lines {
		if !line.trim().is_empty() {
			out.push_str(strip_indent(line, dedent));
		}
		out.push('\n');
	}
	for _ in 0..fence_len {
		out.push('`');
	}
	out.push('\n');
}

/// Escapes pipe characters and newlines inside a GFM table cell.
fn escape_table_cell(cell: &str) -> String {
	let trimmed = cell.trim();
	if !trimmed.contains('|') && !trimmed.contains('\n') {
		return trimmed.to_owned();
	}
	let mut out = String::with_capacity(trimmed.len() + 4);
	for ch in trimmed.chars() {
		match ch {
			'|' => out.push_str("\\|"),
			'\n' => out.push(' '),
			_ => out.push(ch),
		}
	}
	out
}

/// Emits a GFM pipe table from `header` and `rows`, padding short rows to the
/// widest column count.
fn push_gfm_table(out: &mut String, header: &[String], rows: &[Vec<String>]) {
	let cols = rows.iter().map(Vec::len).fold(header.len(), usize::max);
	if cols == 0 {
		return;
	}
	ensure_block_sep(out);
	let write_row = |out: &mut String, cells: &[String]| {
		out.push('|');
		for c in 0..cols {
			out.push(' ');
			if let Some(cell) = cells.get(c) {
				out.push_str(&escape_table_cell(cell));
			}
			out.push_str(" |");
		}
		out.push('\n');
	};
	write_row(out, header);
	out.push('|');
	for _ in 0..cols {
		out.push_str(" --- |");
	}
	out.push('\n');
	for row in rows {
		write_row(out, row);
	}
}

/// Emits a GFM blockquote (optionally preceded by a GFM alert header such as
/// `"[!NOTE]"`).
fn push_blockquote(out: &mut String, alert: Option<&str>, body_md: &str) {
	ensure_block_sep(out);
	if let Some(tag) = alert {
		let _ = writeln!(out, "> {tag}");
	}
	let trimmed = body_md.trim_end_matches('\n');
	if trimmed.is_empty() {
		if alert.is_none() {
			out.push_str(">\n");
		}
		return;
	}
	for line in trimmed.lines() {
		if line.is_empty() {
			out.push_str(">\n");
		} else {
			out.push_str("> ");
			out.push_str(line);
			out.push('\n');
		}
	}
}

/// Escapes parentheses and spaces in a Markdown link destination URL.
fn sanitize_link_dest(url: &str) -> Cow<'_, str> {
	let trimmed = url.trim();
	if !trimmed.contains(['(', ')', ' ', '\t']) {
		return Cow::Borrowed(trimmed);
	}
	let mut out = String::with_capacity(trimmed.len() + 6);
	for ch in trimmed.chars() {
		match ch {
			'(' => out.push_str("%28"),
			')' => out.push_str("%29"),
			' ' | '\t' => out.push_str("%20"),
			_ => out.push(ch),
		}
	}
	Cow::Owned(out)
}

/// Returns whether `path` ends with a common raster/vector image extension.
fn looks_like_image(path: &str) -> bool {
	let without_query = path.split(['?', '#']).next().unwrap_or(path);
	FileType::from_path(Path::new(without_query)).is_some_and(|kind| kind.class() == Class::Image)
}

/// Returns the byte length of a `http://`, `https://`, or `mailto:` URL
/// starting at `s`, trimming trailing sentence punctuation.
fn scan_bare_url(s: &str) -> Option<usize> {
	if !(s.starts_with("https://") || s.starts_with("http://") || s.starts_with("mailto:")) {
		return None;
	}
	let mut end = s
		.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
		.unwrap_or(s.len());
	while end > 0 {
		let last = s.as_bytes()[end - 1];
		if matches!(last, b'.' | b',' | b';' | b':' | b'!' | b'?') {
			end -= 1;
		} else if last == b')' {
			let prefix = &s[..end];
			let opens = prefix.bytes().filter(|&b| b == b'(').count();
			let closes = prefix.bytes().filter(|&b| b == b')').count();
			if closes > opens {
				end -= 1;
			} else {
				break;
			}
		} else {
			break;
		}
	}
	(end > "http://".len()).then_some(end)
}

/// Slices `s` by Unicode scalar (`char`) column range `[start_col, end_col)`.
fn slice_char_range(s: &str, start_col: usize, end_col: usize) -> &str {
	if start_col >= end_col {
		return "";
	}
	let mut start_byte = s.len();
	let mut end_byte = s.len();
	for (col, (byte_idx, _)) in s.char_indices().enumerate() {
		if col == start_col {
			start_byte = byte_idx;
		}
		if col == end_col {
			end_byte = byte_idx;
			break;
		}
	}
	if start_byte >= end_byte {
		""
	} else {
		&s[start_byte..end_byte]
	}
}

/// Slices `s` from Unicode scalar (`char`) column `start_col` to end of string.
fn slice_char_from(s: &str, start_col: usize) -> &str {
	for (col, (byte_idx, _)) in s.char_indices().enumerate() {
		if col == start_col {
			return &s[byte_idx..];
		}
	}
	""
}

// ══════════════════════════════════════════════════════════════════════════════
// Org-mode → GFM Markdown
// ══════════════════════════════════════════════════════════════════════════════

/// Metadata extracted from Org `#+KEY: value` header keywords.
#[derive(Default)]
struct OrgMeta {
	title:       Option<String>,
	subtitle:    Option<String>,
	author:      Option<String>,
	date:        Option<String>,
	description: Option<String>,
}

/// Converts an Org-mode document string into GitHub Flavored Markdown.
pub fn org_to_markdown(src: &str) -> String {
	let lines: Vec<&str> = src.lines().collect();
	let meta = collect_org_meta(&lines);
	let mut out = String::with_capacity(src.len().saturating_add(64));

	if let Some(title) = &meta.title {
		out.push_str("# ");
		out.push_str(&convert_org_inline(title, 0));
		out.push('\n');
	}
	if let Some(subtitle) = &meta.subtitle {
		ensure_block_sep(&mut out);
		out.push('*');
		out.push_str(&convert_org_inline(subtitle, 0));
		out.push_str("*\n");
	}
	let mut byline = Vec::new();
	if let Some(author) = &meta.author {
		byline.push(format!("**Author:** {}", convert_org_inline(author, 0)));
	}
	if let Some(date) = &meta.date {
		byline.push(format!("**Date:** {}", convert_org_inline(date, 0)));
	}
	if !byline.is_empty() {
		ensure_block_sep(&mut out);
		out.push_str(&byline.join(" · "));
		out.push('\n');
	}
	if let Some(desc) = &meta.description {
		ensure_block_sep(&mut out);
		out.push_str(&convert_org_inline(desc, 0));
		out.push('\n');
	}

	convert_org_blocks(&lines, &mut out, 0);
	out
}

/// Scans top-level `#+TITLE:`, `#+SUBTITLE:`, `#+AUTHOR:`, `#+DATE:`, and
/// `#+DESCRIPTION:` directives outside `#+BEGIN_*` blocks.
fn collect_org_meta(lines: &[&str]) -> OrgMeta {
	let mut meta = OrgMeta::default();
	let mut in_block: Option<String> = None;
	for &line in lines {
		let trimmed = line.trim();
		if let Some(kind) = &in_block {
			if let Some(end_kind) = parse_org_block_end(trimmed)
				&& end_kind.eq_ignore_ascii_case(kind)
			{
				in_block = None;
			}
			continue;
		}
		if let Some((kind, _)) = parse_org_block_begin(trimmed) {
			in_block = Some(kind.to_owned());
			continue;
		}
		if let Some((key, val)) = parse_org_keyword(trimmed) {
			let val = val.trim();
			if val.is_empty() {
				continue;
			}
			if key.eq_ignore_ascii_case("TITLE") {
				meta.title = Some(val.to_owned());
			} else if key.eq_ignore_ascii_case("SUBTITLE") {
				meta.subtitle = Some(val.to_owned());
			} else if key.eq_ignore_ascii_case("AUTHOR") {
				meta.author = Some(val.to_owned());
			} else if key.eq_ignore_ascii_case("DATE") {
				meta.date = Some(val.to_owned());
			} else if key.eq_ignore_ascii_case("DESCRIPTION") {
				meta.description = Some(val.to_owned());
			}
		}
	}
	meta
}

/// Parses `#+KEY: value` (excluding `#+BEGIN_*` and `#+END_*`).
fn parse_org_keyword(trimmed: &str) -> Option<(&str, &str)> {
	let rest = trimmed.strip_prefix("#+")?;
	let (key, val) = rest.split_once(':')?;
	let key = key.trim();
	if key.is_empty()
		|| key.len() > 64
		|| !key
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
	{
		return None;
	}
	if key.len() >= 6 && key[..6].eq_ignore_ascii_case("BEGIN_") {
		return None;
	}
	if key.len() >= 4 && key[..4].eq_ignore_ascii_case("END_") {
		return None;
	}
	Some((key, val))
}

/// Parses `#+BEGIN_<KIND> [args]`.
fn parse_org_block_begin(trimmed: &str) -> Option<(&str, &str)> {
	let rest = trimmed.strip_prefix("#+")?;
	if !rest.get(..6)?.eq_ignore_ascii_case("BEGIN_") {
		return None;
	}
	let after = &rest[6..];
	let end_kind = after
		.find(|c: char| c.is_whitespace())
		.unwrap_or(after.len());
	let kind = &after[..end_kind];
	if kind.is_empty() {
		return None;
	}
	let args = after[end_kind..].trim();
	Some((kind, args))
}

/// Parses `#+END_<KIND>`.
fn parse_org_block_end(trimmed: &str) -> Option<&str> {
	let rest = trimmed.strip_prefix("#+")?;
	if !rest.get(..4)?.eq_ignore_ascii_case("END_") {
		return None;
	}
	let kind = rest[4..].trim();
	(!kind.is_empty()).then_some(kind)
}

/// Returns whether `line` is an Org horizontal rule (`-----` or longer).
fn is_org_hr(trimmed: &str) -> bool {
	trimmed.len() >= 5 && trimmed.bytes().all(|b| b == b'-')
}

/// Returns whether `trimmed` is an Org comment line (`#` or `# ...`, not `#+`).
fn is_org_comment(trimmed: &str) -> bool {
	trimmed == "#" || trimmed.starts_with("# ") || trimmed.starts_with("#\t")
}

/// Returns whether `trimmed` is an Org fixed-width literal line (`:` or `:
/// ...`).
fn is_org_fixed_width(trimmed: &str) -> bool {
	trimmed == ":" || trimmed.starts_with(": ") || trimmed.starts_with(":\t")
}

/// Strips Org's comma-escape (` ,*` or ` ,#+`) inside source/example blocks.
fn unescape_org_block_line(line: &str) -> Cow<'_, str> {
	let trimmed = line.trim_start();
	if let Some(after_comma) = trimmed.strip_prefix(',')
		&& (after_comma.starts_with('*')
			|| after_comma.starts_with("#+")
			|| after_comma.starts_with(",*")
			|| after_comma.starts_with(",#+"))
	{
		let lead = line.len() - trimmed.len();
		let mut out = String::with_capacity(line.len() - 1);
		out.push_str(&line[..lead]);
		out.push_str(after_comma);
		return Cow::Owned(out);
	}
	Cow::Borrowed(line)
}

/// Returns whether `word` is a standard Org TODO state keyword.
fn is_org_todo_keyword(word: &str) -> bool {
	matches!(
		word,
		"TODO"
			| "DONE"
			| "NEXT"
			| "WAITING"
			| "WAIT"
			| "HOLD"
			| "STARTED"
			| "IN-PROGRESS"
			| "CANCELLED"
			| "CANCELED"
			| "FIXME"
			| "BUG"
			| "WIP"
	)
}

/// Parsed Org heading `(level, todo_keyword, priority, title, tags)`.
type OrgHeading<'a> = (usize, Option<&'a str>, Option<&'a str>, &'a str, Vec<&'a str>);

/// Parses an Org heading line (`*`.. at column 0 followed by space/tab).
/// Returns `(level, todo_keyword, priority, title, tags)`.
fn parse_org_heading(line: &str) -> Option<OrgHeading<'_>> {
	let stars = line.bytes().take_while(|&b| b == b'*').count();
	if stars == 0 {
		return None;
	}
	let after_stars = &line[stars..];
	if !(after_stars.starts_with(' ') || after_stars.starts_with('\t')) {
		return None;
	}
	let mut rest = after_stars.trim();

	// Optional trailing `:tag1:tag2:` group preceded by whitespace (or alone).
	let mut tags = Vec::new();
	if rest.ends_with(':') {
		let split_pos = rest.rfind(|c: char| c.is_whitespace());
		let candidate = match split_pos {
			Some(pos) => rest[pos..].trim(),
			None => rest,
		};
		if let Some(parsed) = parse_org_tags(candidate) {
			tags = parsed;
			rest = match split_pos {
				Some(pos) => rest[..pos].trim_end(),
				None => "",
			};
		}
	}

	// Optional TODO/DONE keyword.
	let mut todo = None;
	if let Some((first, tail)) = split_first_word(rest)
		&& is_org_todo_keyword(first)
	{
		todo = Some(first);
		rest = tail.trim_start();
	} else if is_org_todo_keyword(rest) {
		todo = Some(rest);
		rest = "";
	}

	// Optional priority cookie `[#A]`.
	let mut priority = None;
	if rest.len() >= 4
		&& rest.starts_with("[#")
		&& rest.as_bytes()[2].is_ascii_alphanumeric()
		&& rest.as_bytes()[3] == b']'
		&& (rest.len() == 4 || rest.as_bytes()[4].is_ascii_whitespace())
	{
		priority = Some(&rest[..4]);
		rest = rest[4..].trim_start();
	}

	Some((stars.min(6), todo, priority, rest, tags))
}

/// Splits `s` into its first whitespace-delimited word and the remainder.
fn split_first_word(s: &str) -> Option<(&str, &str)> {
	let idx = s.find(|c: char| c.is_whitespace())?;
	Some((&s[..idx], &s[idx..]))
}

/// Parses `:tag1:tag2:` where every tag segment is non-empty and uses valid
/// Org tag characters.
fn parse_org_tags(s: &str) -> Option<Vec<&str>> {
	let inner = s.strip_prefix(':')?.strip_suffix(':')?;
	if inner.is_empty() {
		return None;
	}
	let mut tags = Vec::new();
	for part in inner.split(':') {
		if part.is_empty()
			|| !part
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'#' | b'%'))
		{
			return None;
		}
		tags.push(part);
	}
	Some(tags)
}

/// Parsed Org list item marker.
struct OrgListItem<'a> {
	indent:  usize,
	ordered: Option<&'a str>,
	text:    &'a str,
}

/// Parses an Org list item (`- `, `+ `, indented `* `, `1. `, `1) `).
fn parse_org_list_item(line: &str) -> Option<OrgListItem<'_>> {
	let indent = leading_indent(line);
	let trimmed = line.trim_start();
	if let Some(rest) = trimmed
		.strip_prefix("- ")
		.or_else(|| trimmed.strip_prefix("-\t"))
	{
		return Some(OrgListItem { indent, ordered: None, text: rest });
	}
	if let Some(rest) = trimmed
		.strip_prefix("+ ")
		.or_else(|| trimmed.strip_prefix("+\t"))
	{
		return Some(OrgListItem { indent, ordered: None, text: rest });
	}
	if indent > 0
		&& let Some(rest) = trimmed
			.strip_prefix("* ")
			.or_else(|| trimmed.strip_prefix("*\t"))
	{
		return Some(OrgListItem { indent, ordered: None, text: rest });
	}
	// Ordered list: digits followed by `.` or `)` and whitespace.
	let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
	if digits > 0 && digits <= 9 {
		let after_digits = &trimmed[digits..];
		if let Some(after_delim) = after_digits
			.strip_prefix(". ")
			.or_else(|| after_digits.strip_prefix(".\t"))
			.or_else(|| after_digits.strip_prefix(") "))
			.or_else(|| after_digits.strip_prefix(")\t"))
		{
			return Some(OrgListItem { indent, ordered: Some(&trimmed[..digits]), text: after_delim });
		}
	}
	None
}

/// Returns whether `trimmed` starts an Org drawer (`:PROPERTIES:`, `:LOGBOOK:`,
/// etc.) that should be skipped if closed by `:END:`.
fn is_org_drawer_start(trimmed: &str) -> bool {
	trimmed
		.strip_prefix(':')
		.and_then(|s| s.strip_suffix(':'))
		.is_some_and(|inner| {
			!inner.is_empty()
				&& !inner.eq_ignore_ascii_case("END")
				&& inner
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
		})
}

/// Converts Org-mode block lines into GFM Markdown.
fn convert_org_blocks(lines: &[&str], out: &mut String, depth: usize) {
	if depth >= MAX_DEPTH {
		for &line in lines {
			out.push_str(line);
			out.push('\n');
		}
		return;
	}

	let mut i = 0usize;
	while i < lines.len() {
		let line = lines[i];
		let trimmed = line.trim();

		// Blank lines.
		if trimmed.is_empty() {
			i += 1;
			continue;
		}

		// Comments (`# ...`).
		if is_org_comment(trimmed) {
			i += 1;
			continue;
		}

		// Blocks (`#+BEGIN_*` .. `#+END_*`).
		if let Some((kind, args)) = parse_org_block_begin(trimmed) {
			let verbatim = kind.eq_ignore_ascii_case("SRC")
				|| kind.eq_ignore_ascii_case("EXAMPLE")
				|| kind.eq_ignore_ascii_case("EXPORT")
				|| kind.eq_ignore_ascii_case("COMMENT");
			i += 1;
			let start = i;
			let mut nesting = 1usize;
			while i < lines.len() {
				let cur = lines[i].trim();
				if !verbatim
					&& let Some((inner_kind, _)) = parse_org_block_begin(cur)
					&& inner_kind.eq_ignore_ascii_case(kind)
				{
					nesting += 1;
				} else if let Some(end_kind) = parse_org_block_end(cur)
					&& end_kind.eq_ignore_ascii_case(kind)
				{
					nesting -= 1;
					if nesting == 0 {
						break;
					}
				}
				i += 1;
			}
			let body = &lines[start..i];
			if i < lines.len() {
				i += 1; // consume `#+END_*`
			}
			emit_org_block(kind, args, body, out, depth);
			continue;
		}

		// Standalone `#+KEY: value` directives (already handled or non-body).
		if parse_org_keyword(trimmed).is_some() {
			i += 1;
			continue;
		}

		// Drawers (`:PROPERTIES:` .. `:END:`): only skip when matching `:END:`
		// exists.
		if is_org_drawer_start(trimmed)
			&& let Some(end_rel) = lines[i + 1..]
				.iter()
				.position(|l| l.trim().eq_ignore_ascii_case(":END:"))
		{
			i += end_rel + 2;
			continue;
		}

		// Horizontal rule (`-----`).
		if is_org_hr(trimmed) {
			ensure_block_sep(out);
			out.push_str("---\n");
			i += 1;
			continue;
		}

		// Headings (`*` .. `******`).
		if let Some((level, todo, priority, title, tags)) = parse_org_heading(line) {
			ensure_block_sep(out);
			for _ in 0..level {
				out.push('#');
			}
			out.push(' ');
			let mut need_space = if let Some(kw) = todo {
				push_code_span(out, kw);
				true
			} else {
				false
			};
			if let Some(pri) = priority {
				if need_space {
					out.push(' ');
				}
				push_code_span(out, pri);
				need_space = true;
			}
			if !title.is_empty() {
				if need_space {
					out.push(' ');
				}
				out.push_str(&convert_org_inline(title, 0));
				need_space = true;
			}
			for tag in tags {
				if need_space {
					out.push(' ');
				}
				push_code_span(out, tag);
				need_space = true;
			}
			out.push('\n');
			i += 1;
			continue;
		}

		// Org tables (`| ... |`).
		if trimmed.starts_with('|') {
			let start = i;
			while i < lines.len() && lines[i].trim().starts_with('|') {
				i += 1;
			}
			emit_org_table(&lines[start..i], out);
			continue;
		}

		// Fixed-width literal lines (`: ...`).
		if is_org_fixed_width(trimmed) {
			let mut fixed = Vec::new();
			while i < lines.len() && is_org_fixed_width(lines[i].trim()) {
				let t = lines[i].trim();
				let body = t
					.strip_prefix(": ")
					.or_else(|| t.strip_prefix(":\t"))
					.unwrap_or("");
				fixed.push(body);
				i += 1;
			}
			push_fenced_code(out, "", &fixed);
			continue;
		}

		// Lists & checklists.
		if parse_org_list_item(line).is_some() {
			i = emit_org_list(lines, i, out);
			continue;
		}

		// Paragraph: accumulate until blank line or next block opener.
		let mut para = Vec::new();
		while i < lines.len() {
			let cur = lines[i];
			let ct = cur.trim();
			if ct.is_empty()
				|| is_org_comment(ct)
				|| parse_org_block_begin(ct).is_some()
				|| parse_org_keyword(ct).is_some()
				|| is_org_hr(ct)
				|| parse_org_heading(cur).is_some()
				|| ct.starts_with('|')
				|| is_org_fixed_width(ct)
				|| parse_org_list_item(cur).is_some()
			{
				break;
			}
			para.push(ct);
			i += 1;
		}
		if para.is_empty() {
			// Guard against any unexpected non-advancing line.
			i += 1;
		} else {
			ensure_block_sep(out);
			for (idx, p) in para.iter().enumerate() {
				if idx > 0 {
					out.push('\n');
				}
				if let Some(before) = p.strip_suffix("\\\\") {
					out.push_str(&convert_org_inline(before.trim_end(), 0));
					out.push_str("  ");
				} else {
					out.push_str(&convert_org_inline(p, 0));
				}
			}
			out.push('\n');
		}
	}
}

/// Emits an Org `#+BEGIN_<KIND>` .. `#+END_<KIND>` block.
fn emit_org_block(kind: &str, args: &str, body: &[&str], out: &mut String, depth: usize) {
	if kind.eq_ignore_ascii_case("COMMENT") {
		return;
	}
	if kind.eq_ignore_ascii_case("SRC") {
		let lang = args
			.split_whitespace()
			.next()
			.filter(|tok| !tok.starts_with(':') && !tok.starts_with('-'))
			.unwrap_or("");
		let owned: Vec<Cow<'_, str>> = body.iter().map(|l| unescape_org_block_line(l)).collect();
		let refs: Vec<&str> = owned.iter().map(Cow::as_ref).collect();
		push_fenced_code(out, lang, &refs);
		return;
	}
	if kind.eq_ignore_ascii_case("EXAMPLE") {
		let owned: Vec<Cow<'_, str>> = body.iter().map(|l| unescape_org_block_line(l)).collect();
		let refs: Vec<&str> = owned.iter().map(Cow::as_ref).collect();
		push_fenced_code(out, "", &refs);
		return;
	}
	if kind.eq_ignore_ascii_case("QUOTE") {
		let mut inner = String::new();
		convert_org_blocks(body, &mut inner, depth + 1);
		push_blockquote(out, None, &inner);
		return;
	}
	if kind.eq_ignore_ascii_case("VERSE") {
		let mut inner = String::new();
		for (idx, line) in body.iter().enumerate() {
			if idx > 0 {
				inner.push('\n');
			}
			let t = line.trim();
			if !t.is_empty() {
				inner.push_str(&convert_org_inline(t, 0));
				inner.push_str("  ");
			}
		}
		push_blockquote(out, None, &inner);
		return;
	}
	if kind.eq_ignore_ascii_case("EXPORT") {
		let target = args.split_whitespace().next().unwrap_or("");
		if target.eq_ignore_ascii_case("markdown") || target.eq_ignore_ascii_case("md") {
			ensure_block_sep(out);
			for line in body {
				out.push_str(line);
				out.push('\n');
			}
		}
		return;
	}
	// `CENTER` and any other prose block: convert inner Org content.
	convert_org_blocks(body, out, depth + 1);
}

/// Returns whether an Org table row is a horizontal rule (`|---+---+---|`).
fn is_org_table_rule(trimmed: &str) -> bool {
	let Some(rest) = trimmed.strip_prefix('|') else {
		return false;
	};
	let mut has_dash = false;
	for b in rest.bytes() {
		match b {
			b'-' => has_dash = true,
			b'+' | b'|' | b' ' | b'\t' => {},
			_ => return false,
		}
	}
	has_dash
}

/// Converts a slice of consecutive Org table lines into a GFM pipe table.
fn emit_org_table(lines: &[&str], out: &mut String) {
	let mut data_rows: Vec<Vec<String>> = Vec::new();
	for &line in lines {
		let trimmed = line.trim();
		if is_org_table_rule(trimmed) {
			continue;
		}
		let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
		let inner = inner.strip_suffix('|').unwrap_or(inner);
		let cells: Vec<String> = inner
			.split('|')
			.map(|c| convert_org_inline(c.trim(), 0))
			.collect();
		data_rows.push(cells);
	}
	if let Some((header, body)) = data_rows.split_first() {
		push_gfm_table(out, header, body);
	}
}

/// Emits consecutive Org list items starting at `start`, returning the next
/// unconsumed line index.
fn emit_org_list(lines: &[&str], start: usize, out: &mut String) -> usize {
	ensure_block_sep(out);
	let mut indent_stack: Vec<usize> = Vec::new();
	let mut i = start;
	while i < lines.len() {
		let line = lines[i];
		let trimmed = line.trim();
		if trimmed.is_empty() {
			// Continue list across a single blank line if the next non-blank line
			// is another list item.
			let mut peek = i + 1;
			while peek < lines.len() && lines[peek].trim().is_empty() {
				peek += 1;
			}
			if peek < lines.len() && parse_org_list_item(lines[peek]).is_some() {
				i = peek;
				continue;
			}
			break;
		}
		if let Some(item) = parse_org_list_item(line) {
			while indent_stack.last().is_some_and(|&top| item.indent < top) {
				indent_stack.pop();
			}
			if indent_stack.last().copied() != Some(item.indent) {
				indent_stack.push(item.indent);
			}
			let level = indent_stack.len().saturating_sub(1);
			for _ in 0..level {
				out.push_str("  ");
			}
			if let Some(num) = item.ordered {
				out.push_str(num);
				out.push_str(". ");
			} else {
				out.push_str("- ");
			}
			// Optional Org checkbox (`[ ]`, `[X]`, `[x]`, `[-]`).
			let text = item.text;
			let body = if let Some(rest) = text.strip_prefix("[ ] ") {
				out.push_str("[ ] ");
				rest
			} else if let Some(rest) = text
				.strip_prefix("[X] ")
				.or_else(|| text.strip_prefix("[x] "))
			{
				out.push_str("[x] ");
				rest
			} else if let Some(rest) = text.strip_prefix("[-] ") {
				out.push_str("[ ] ");
				rest
			} else if text == "[ ]" || text == "[-]" {
				out.push_str("[ ]");
				""
			} else if text == "[X]" || text == "[x]" {
				out.push_str("[x]");
				""
			} else {
				text
			};
			// Optional description list term (`term :: definition`).
			if item.ordered.is_none()
				&& let Some((term, def)) = body.split_once(" :: ")
				&& !term.trim().is_empty()
			{
				out.push_str("**");
				out.push_str(&convert_org_inline(term.trim(), 0));
				out.push_str("** — ");
				out.push_str(&convert_org_inline(def.trim(), 0));
			} else if !body.is_empty() {
				out.push_str(&convert_org_inline(body, 0));
			}
			out.push('\n');
			i += 1;
			// Collect wrapped continuation lines belonging to this list item.
			while i < lines.len() {
				let next = lines[i];
				let nt = next.trim();
				if nt.is_empty()
					|| parse_org_list_item(next).is_some()
					|| parse_org_heading(next).is_some()
					|| parse_org_block_begin(nt).is_some()
					|| is_org_comment(nt)
					|| is_org_hr(nt)
					|| nt.starts_with('|')
				{
					break;
				}
				if leading_indent(next) > item.indent {
					for _ in 0..=level {
						out.push_str("  ");
					}
					out.push_str(&convert_org_inline(nt, 0));
					out.push('\n');
					i += 1;
				} else {
					break;
				}
			}
		} else {
			break;
		}
	}
	i
}

/// Valid Org-mode PRE character before an emphasis opening delimiter.
const fn is_org_pre(prev: Option<char>) -> bool {
	match prev {
		None => true,
		Some(c) => c.is_whitespace() || matches!(c, '-' | '(' | '{' | '[' | '\'' | '"'),
	}
}

/// Valid Org-mode POST character after an emphasis closing delimiter.
const fn is_org_post(next: Option<char>) -> bool {
	match next {
		None => true,
		Some(c) => {
			c.is_whitespace()
				|| matches!(
					c,
					'-' | '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | ')' | '}' | '[' | ']'
				)
		},
	}
}

/// Index into the per-delimiter no-close cache for Org emphasis markers.
const fn org_delim_slot(b: u8) -> Option<usize> {
	match b {
		b'*' => Some(0),
		b'/' => Some(1),
		b'~' => Some(2),
		b'=' => Some(3),
		b'+' => Some(4),
		b'_' => Some(5),
		_ => None,
	}
}

/// Finds the matching Org closing delimiter `delim` starting after `open_pos`,
/// honoring Org's non-whitespace border and POST rules.
fn find_org_close(s: &str, open_pos: usize, delim: u8) -> Option<usize> {
	let bytes = s.as_bytes();
	let start = open_pos + 1;
	if start >= bytes.len() {
		return None;
	}
	// First character inside emphasis must not be whitespace.
	let first_ch = s[start..].chars().next()?;
	if first_ch.is_whitespace() {
		return None;
	}
	let mut pos = start;
	while let Some(rel) = memchr::memchr(delim, &bytes[pos..]) {
		let idx = pos + rel;
		if idx > start {
			let prev_ch = s[..idx].chars().next_back();
			let next_ch = s[idx + 1..].chars().next();
			if prev_ch.is_some_and(|c| !c.is_whitespace()) && is_org_post(next_ch) {
				return Some(idx);
			}
		}
		pos = idx + 1;
	}
	None
}

/// Normalizes an Org link target (stripping `file:` prefix when present).
fn normalize_org_target(target: &str) -> &str {
	let t = target.trim();
	t.strip_prefix("file:").unwrap_or(t)
}

/// Converts Org-mode inline markup into GFM Markdown.
fn convert_org_inline(s: &str, depth: usize) -> String {
	if depth >= MAX_DEPTH || s.is_empty() {
		return s.to_owned();
	}
	let bytes = s.as_bytes();
	let mut out = String::with_capacity(s.len().saturating_add(16));
	let mut no_close = [false; 6];
	let mut no_link_close = false;
	let mut i = 0usize;

	while i < bytes.len() {
		let b = bytes[i];

		// Bare URLs: pass through untouched so `/` or `_` inside URLs are never
		// parsed as Org emphasis markers.
		if (b == b'h' || b == b'm')
			&& let Some(url_len) = scan_bare_url(&s[i..])
		{
			out.push_str(&s[i..i + url_len]);
			i += url_len;
			continue;
		}

		// Preserve inline LaTeX math `\( ... \)` verbatim for stencil-markdown.
		if b == b'\\'
			&& i + 1 < bytes.len()
			&& bytes[i + 1] == b'('
			&& let Some(end_rel) = s[i + 2..].find("\\)")
		{
			let end = i + 2 + end_rel + 2;
			out.push_str(&s[i..end]);
			i = end;
			continue;
		}

		// Org links: `[[target][description]]` or `[[target]]`.
		if b == b'[' && !no_link_close && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
			if let Some(end_rel) = s[i + 2..].find("]]") {
				let inner = &s[i + 2..i + 2 + end_rel];
				if let Some((raw_url, raw_desc)) = inner.split_once("][") {
					let url = normalize_org_target(raw_url);
					let desc = convert_org_inline(raw_desc, depth + 1);
					let dest = sanitize_link_dest(url);
					if looks_like_image(url) && desc.is_empty() {
						let _ = write!(out, "![]({dest})");
					} else {
						let _ = write!(out, "[{desc}]({dest})");
					}
				} else {
					let url = normalize_org_target(inner);
					let dest = sanitize_link_dest(url);
					if looks_like_image(url) {
						let alt = url.rsplit('/').next().unwrap_or(url);
						let _ = write!(out, "![{alt}]({dest})");
					} else {
						let _ = write!(out, "[{url}]({dest})");
					}
				}
				i = i + 2 + end_rel + 2;
				continue;
			}
			no_link_close = true;
		}

		// Org emphasis markers: `*bold*`, `/italic/`, `~code~`, `=verbatim=`,
		// `+strike+`, `_underline_`.
		if let Some(slot) = org_delim_slot(b)
			&& !no_close[slot]
		{
			let prev = s[..i].chars().next_back();
			if is_org_pre(prev) {
				if let Some(close) = find_org_close(s, i, b) {
					let inner = &s[i + 1..close];
					match b {
						b'*' => {
							out.push_str("**");
							out.push_str(&convert_org_inline(inner, depth + 1));
							out.push_str("**");
						},
						b'/' | b'_' => {
							out.push('*');
							out.push_str(&convert_org_inline(inner, depth + 1));
							out.push('*');
						},
						b'~' | b'=' => {
							push_code_span(&mut out, inner);
						},
						b'+' => {
							out.push_str("~~");
							out.push_str(&convert_org_inline(inner, depth + 1));
							out.push_str("~~");
						},
						_ => {},
					}
					i = close + 1;
					continue;
				}
				// If no closing delimiter exists anywhere later in `s`, avoid
				// rescanning O(n^2) on repeated unmatched delimiters.
				if memchr::memchr(b, &bytes[i + 1..]).is_none() {
					no_close[slot] = true;
				}
			}
		}

		let ch = s[i..].chars().next().unwrap_or(' ');
		out.push(ch);
		i += ch.len_utf8();
	}
	out
}

// ══════════════════════════════════════════════════════════════════════════════
// reStructuredText → GFM Markdown
// ══════════════════════════════════════════════════════════════════════════════

/// Valid `reStructuredText` section heading adornment characters.
const fn is_rst_adornment_char(b: u8) -> bool {
	matches!(
		b,
		b'='
			| b'-'
			| b'~'
			| b'^'
			| b'"'
			| b'\''
			| b'+'
			| b'#'
			| b'*'
			| b'`'
			| b':'
			| b'_'
			| b'<'
			| b'>'
			| b'.'
			| b'!'
			| b'$'
			| b'%'
			| b'&'
			| b'('
			| b')'
			| b','
			| b'/'
			| b';'
			| b'?'
			| b'@'
			| b'['
			| b'\\'
			| b']'
			| b'{'
			| b'|'
			| b'}'
	)
}

/// Shared state across a `reStructuredText` conversion pass.
struct RstContext {
	/// Reference link targets normalized to lowercase collapsed whitespace.
	refs:           HashMap<String, String>,
	/// Substitution definitions (`|name|` -> replacement Markdown).
	subs:           HashMap<String, String>,
	/// Heading styles `(adornment_char, has_overline)` in order of appearance.
	heading_styles: Vec<(char, bool)>,
}

impl RstContext {
	/// Returns the 1..=6 Markdown heading level for `(ch, has_overline)`,
	/// registering new styles in order of appearance.
	fn heading_level(&mut self, ch: char, has_overline: bool) -> usize {
		let key = (ch, has_overline);
		if let Some(pos) = self.heading_styles.iter().position(|&k| k == key) {
			(pos + 1).min(6)
		} else {
			self.heading_styles.push(key);
			self.heading_styles.len().min(6)
		}
	}
}

/// Normalizes a `reStructuredText` reference name (lowercased, collapsed
/// whitespace, outer backticks stripped).
fn normalize_rst_ref(name: &str) -> String {
	let trimmed = name.trim();
	let stripped = trimmed
		.strip_prefix('`')
		.and_then(|s| s.strip_suffix('`'))
		.unwrap_or(trimmed);
	let mut out = String::with_capacity(stripped.len());
	let mut in_ws = false;
	for ch in stripped.trim().chars() {
		if ch.is_whitespace() {
			if !in_ws {
				out.push(' ');
				in_ws = true;
			}
		} else {
			for lc in ch.to_lowercase() {
				out.push(lc);
			}
			in_ws = false;
		}
	}
	out
}

/// Converts a `reStructuredText` document string into GitHub Flavored Markdown.
pub fn rst_to_markdown(src: &str) -> String {
	let lines: Vec<&str> = src.lines().collect();
	let mut ctx = RstContext {
		refs:           HashMap::default(),
		subs:           HashMap::default(),
		heading_styles: Vec::new(),
	};
	collect_rst_defs(&lines, &mut ctx);

	let mut out = String::with_capacity(src.len().saturating_add(64));
	convert_rst_blocks(&lines, &mut ctx, &mut out, 0);
	out
}

/// Pre-pass collecting hyperlink targets (`.. _name: url`) and substitution
/// definitions (`.. |name| replace:: ...` / `.. |name| image:: ...`).
fn collect_rst_defs(lines: &[&str], ctx: &mut RstContext) {
	let mut i = 0usize;
	while i < lines.len() {
		let trimmed = lines[i].trim_start();
		if let Some(after) = trimmed.strip_prefix(".. ") {
			let base_indent = leading_indent(lines[i]);
			if let Some((name, url)) = parse_rst_link_target(after) {
				let mut target = url.to_owned();
				let mut j = i + 1;
				while j < lines.len() {
					let next = lines[j];
					if next.trim().is_empty() {
						break;
					}
					if leading_indent(next) > base_indent {
						target.push_str(next.trim());
						j += 1;
					} else {
						break;
					}
				}
				let norm = normalize_rst_ref(name);
				if !norm.is_empty() && !target.is_empty() {
					ctx.refs.insert(norm, target);
				}
				i = j;
				continue;
			}
			if let Some((sub_name, sub_body)) = parse_rst_substitution(after) {
				if let Some(val) = sub_body
					.strip_prefix("replace::")
					.or_else(|| sub_body.strip_prefix("unicode::"))
				{
					ctx.subs.insert(sub_name.to_owned(), val.trim().to_owned());
				} else if let Some(img) = sub_body.strip_prefix("image::") {
					let url = img.trim();
					ctx.subs.insert(
						sub_name.to_owned(),
						format!("![{sub_name}]({})", sanitize_link_dest(url)),
					);
				}
			}
		}
		i += 1;
	}
}

/// Parses `_name: url` (or `` _`name`: url ``) after `.. `.
fn parse_rst_link_target(after_dots: &str) -> Option<(&str, &str)> {
	let rest = after_dots.strip_prefix('_')?;
	if rest.starts_with('_') {
		return None;
	}
	if let Some(after_tick) = rest.strip_prefix('`') {
		let close = after_tick.find('`')?;
		let name = &after_tick[..close];
		let after_name = after_tick[close + 1..].trim_start();
		let url = after_name.strip_prefix(':')?.trim();
		return (!name.is_empty()).then_some((name, url));
	}
	// Find unescaped `:`.
	let bytes = rest.as_bytes();
	let mut idx = 0usize;
	while idx < bytes.len() {
		if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
			idx += 2;
			continue;
		}
		if bytes[idx] == b':' {
			let name = rest[..idx].trim();
			let url = rest[idx + 1..].trim();
			return (!name.is_empty()).then_some((name, url));
		}
		idx += 1;
	}
	None
}

/// Parses `|name| directive:: arg` after `.. `.
fn parse_rst_substitution(after_dots: &str) -> Option<(&str, &str)> {
	let rest = after_dots.strip_prefix('|')?;
	let close = rest.find('|')?;
	let name = rest[..close].trim();
	let body = rest[close + 1..].trim();
	if name.is_empty() || !body.contains("::") {
		return None;
	}
	Some((name, body))
}

/// Parses a `reStructuredText` directive header `name:: arg` after `.. `.
fn parse_rst_directive(after_dots: &str) -> Option<(&str, &str)> {
	let (name, arg) = after_dots.split_once("::")?;
	let name = name.trim();
	if name.is_empty()
		|| name.len() > 64
		|| !name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
	{
		return None;
	}
	Some((name, arg.trim()))
}

/// Parses a `reStructuredText` footnote/citation definition `[label] text`
/// after `.. `.
fn parse_rst_footnote(after_dots: &str) -> Option<(&str, &str)> {
	let rest = after_dots.strip_prefix('[')?;
	let close = rest.find(']')?;
	let label = &rest[..close];
	if label.is_empty() || label.len() > 32 || label.contains(char::is_whitespace) {
		return None;
	}
	let after = &rest[close + 1..];
	if after.is_empty() || after.starts_with(' ') || after.starts_with('\t') {
		Some((label, after.trim()))
	} else {
		None
	}
}

/// Returns `(adornment_char, length)` if `line` (at column 0, no internal
/// spaces) consists of `min_len` or more identical `reStructuredText`
/// adornment characters.
fn rst_adornment(line: &str, min_len: usize) -> Option<(char, usize)> {
	if line.starts_with(' ') || line.starts_with('\t') {
		return None;
	}
	let trimmed = line.trim_end();
	let bytes = trimmed.as_bytes();
	if bytes.len() < min_len {
		return None;
	}
	let first = bytes[0];
	if !is_rst_adornment_char(first) {
		return None;
	}
	if bytes.iter().all(|&b| b == first) {
		Some((char::from(first), bytes.len()))
	} else {
		None
	}
}

/// Returns whether `line` can be a `reStructuredText` heading title line.
fn can_be_rst_title(line: &str) -> bool {
	let trimmed = line.trim();
	if trimmed.is_empty() {
		return false;
	}
	if trimmed.starts_with(".. ") || trimmed == ".." {
		return false;
	}
	if parse_rst_field(line).is_some() || parse_rst_list_item(line).is_some() {
		return false;
	}
	if is_rst_grid_border(trimmed).is_some() || parse_rst_simple_border(trimmed).is_some() {
		return false;
	}
	true
}

/// Detects an overline + title + underline heading starting at `lines[i]`.
/// Returns `(adornment_char, title_str)`.
fn match_rst_overlined_heading<'a>(lines: &[&'a str], i: usize) -> Option<(char, &'a str)> {
	if i + 2 >= lines.len() {
		return None;
	}
	let (over_ch, over_len) = rst_adornment(lines[i], 3)?;
	let title_line = lines[i + 1];
	let title = title_line.trim();
	if title.is_empty() || rst_adornment(title_line, 2).is_some() {
		return None;
	}
	let (under_ch, under_len) = rst_adornment(lines[i + 2], 3)?;
	if over_ch != under_ch {
		return None;
	}
	let title_len = title.chars().count();
	if under_len < title_len && over_len < title_len {
		return None;
	}
	Some((over_ch, title))
}

/// Detects a title + underline heading starting at `lines[i]`.
/// Returns `(adornment_char, title_str)`.
fn match_rst_underlined_heading<'a>(lines: &[&'a str], i: usize) -> Option<(char, &'a str)> {
	if i + 1 >= lines.len() {
		return None;
	}
	let title_line = lines[i];
	if title_line.starts_with(' ') || title_line.starts_with('\t') || !can_be_rst_title(title_line) {
		return None;
	}
	let title = title_line.trim();
	let title_len = title.chars().count();
	let (under_ch, under_len) = rst_adornment(lines[i + 1], 2)?;
	// Reject `..` comment marker accidentally acting as underline.
	if under_ch == '.' && under_len == 2 {
		return None;
	}
	if under_len >= title_len || (title_len >= 4 && under_len + 2 >= title_len && under_len >= 3) {
		Some((under_ch, title))
	} else {
		None
	}
}

/// Parses a `reStructuredText` field list entry `:Name: value` at `line`.
/// Returns `(indent, field_name, first_line_value)`.
fn parse_rst_field(line: &str) -> Option<(usize, &str, &str)> {
	let indent = leading_indent(line);
	let trimmed = line.trim_start();
	let rest = trimmed.strip_prefix(':')?;
	if rest.is_empty() || rest.starts_with(':') || rest.starts_with(' ') {
		return None;
	}
	let bytes = rest.as_bytes();
	let mut idx = 0usize;
	while idx < bytes.len() {
		if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
			idx += 2;
			continue;
		}
		if bytes[idx] == b':' {
			let name = &rest[..idx];
			if name.is_empty() || name.ends_with(' ') {
				return None;
			}
			let after = &rest[idx + 1..];
			// Reject interpreted text roles like `:code:`x`` (followed by `` `
			// ``).
			if after.is_empty() || after.starts_with(' ') || after.starts_with('\t') {
				return Some((indent, name, after.trim()));
			}
			return None;
		}
		idx += 1;
	}
	None
}

/// Parsed `reStructuredText` list item.
struct RstListItem<'a> {
	indent:  usize,
	ordered: Option<u32>,
	auto:    bool,
	text:    &'a str,
}

/// Parses a `reStructuredText` bullet or numbered list item.
fn parse_rst_list_item(line: &str) -> Option<RstListItem<'_>> {
	let indent = leading_indent(line);
	let trimmed = line.trim_start();
	// Bullet lists (`* `, `- `, `+ `, `• `, `‣ `, `⁃ `).
	for bullet in ["* ", "*\t", "- ", "-\t", "+ ", "+\t", "• ", "‣ ", "⁃ "] {
		if let Some(rest) = trimmed.strip_prefix(bullet) {
			return Some(RstListItem { indent, ordered: None, auto: false, text: rest });
		}
	}
	// Auto-numbered (`#. `, `#) `).
	for auto in ["#. ", "#.\t", "#) ", "#)\t"] {
		if let Some(rest) = trimmed.strip_prefix(auto) {
			return Some(RstListItem { indent, ordered: Some(1), auto: true, text: rest });
		}
	}
	// Numeric (`1. `, `1) `, `(1) `).
	if let Some(after_open) = trimmed.strip_prefix('(') {
		let digits = after_open.bytes().take_while(u8::is_ascii_digit).count();
		if digits > 0 && digits <= 9 {
			let after_digits = &after_open[digits..];
			if let Some(rest) = after_digits
				.strip_prefix(") ")
				.or_else(|| after_digits.strip_prefix(")\t"))
			{
				let num = after_open[..digits].parse::<u32>().unwrap_or(1);
				return Some(RstListItem { indent, ordered: Some(num), auto: false, text: rest });
			}
		}
	}
	let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
	if digits > 0 && digits <= 9 {
		let after_digits = &trimmed[digits..];
		if let Some(rest) = after_digits
			.strip_prefix(". ")
			.or_else(|| after_digits.strip_prefix(".\t"))
			.or_else(|| after_digits.strip_prefix(") "))
			.or_else(|| after_digits.strip_prefix(")\t"))
		{
			let num = trimmed[..digits].parse::<u32>().unwrap_or(1);
			return Some(RstListItem { indent, ordered: Some(num), auto: false, text: rest });
		}
	}
	None
}

/// Checks if `trimmed` is a `reStructuredText` grid table border
/// (`+---+---+` or `+===+===+`). Returns `Some(is_header_sep)` with column
/// boundary character indices.
fn is_rst_grid_border(trimmed: &str) -> Option<(bool, Vec<usize>)> {
	if trimmed.len() < 3 || !trimmed.starts_with('+') || !trimmed.ends_with('+') {
		return None;
	}
	let mut cols = Vec::new();
	let mut has_dash = false;
	let mut has_eq = false;
	for (idx, b) in trimmed.bytes().enumerate() {
		match b {
			b'+' => cols.push(idx),
			b'-' => has_dash = true,
			b'=' => has_eq = true,
			_ => return None,
		}
	}
	if cols.len() < 2 || (!has_dash && !has_eq) || (has_dash && has_eq) {
		return None;
	}
	Some((has_eq, cols))
}

/// Checks if `trimmed` is a `reStructuredText` simple table border
/// (`===  ===  ===`). Returns column `(start_col, end_col)` spans.
fn parse_rst_simple_border(trimmed: &str) -> Option<Vec<(usize, usize)>> {
	if trimmed.len() < 3 || !trimmed.starts_with('=') || !trimmed.ends_with('=') {
		return None;
	}
	if !trimmed.bytes().all(|b| b == b'=' || b == b' ') {
		return None;
	}
	let mut spans = Vec::new();
	let bytes = trimmed.as_bytes();
	let mut i = 0usize;
	while i < bytes.len() {
		while i < bytes.len() && bytes[i] == b' ' {
			i += 1;
		}
		if i >= bytes.len() {
			break;
		}
		let start = i;
		while i < bytes.len() && bytes[i] == b'=' {
			i += 1;
		}
		spans.push((start, i));
	}
	// Simple tables require at least 2 columns so they are not confused with
	// a single-line heading underline or transition (`======`).
	(spans.len() >= 2).then_some(spans)
}

/// Returns whether `trimmed` is a simple table inner dashed separator (`---
/// ---`).
fn is_rst_simple_dash_sep(trimmed: &str) -> bool {
	!trimmed.is_empty() && trimmed.contains('-') && trimmed.bytes().all(|b| b == b'-' || b == b' ')
}

/// Collects an indented block following a directive, literal `::`, or comment
/// starting at `start`, where body lines have indentation strictly greater than
/// `parent_indent`. Returns `(body_lines, next_index)`.
fn collect_indented_block<'a>(
	lines: &[&'a str],
	start: usize,
	parent_indent: usize,
) -> (Vec<&'a str>, usize) {
	let mut body = Vec::new();
	let mut i = start;
	while i < lines.len() {
		let line = lines[i];
		if line.trim().is_empty() {
			// Include blank lines only if followed by another indented line.
			let mut peek = i + 1;
			while peek < lines.len() && lines[peek].trim().is_empty() {
				peek += 1;
			}
			if peek < lines.len() && leading_indent(lines[peek]) > parent_indent {
				for blank in &lines[i..peek] {
					body.push(*blank);
				}
				i = peek;
				continue;
			}
			break;
		}
		if leading_indent(line) > parent_indent {
			body.push(line);
			i += 1;
		} else {
			break;
		}
	}
	(body, i)
}

/// Converts `reStructuredText` block lines into GFM Markdown.
fn convert_rst_blocks(lines: &[&str], ctx: &mut RstContext, out: &mut String, depth: usize) {
	if depth >= MAX_DEPTH {
		for &line in lines {
			out.push_str(line);
			out.push('\n');
		}
		return;
	}

	let mut i = 0usize;
	while i < lines.len() {
		let line = lines[i];
		let trimmed = line.trim();

		if trimmed.is_empty() {
			i += 1;
			continue;
		}

		// Overlined section heading (`===` / `Title` / `===`).
		if let Some((ch, title)) = match_rst_overlined_heading(lines, i) {
			let level = ctx.heading_level(ch, true);
			ensure_block_sep(out);
			for _ in 0..level {
				out.push('#');
			}
			out.push(' ');
			out.push_str(&convert_rst_inline(title, ctx, 0));
			out.push('\n');
			i += 3;
			continue;
		}

		// Underlined section heading (`Title` / `===`).
		if let Some((ch, title)) = match_rst_underlined_heading(lines, i) {
			let level = ctx.heading_level(ch, false);
			ensure_block_sep(out);
			for _ in 0..level {
				out.push('#');
			}
			out.push(' ');
			out.push_str(&convert_rst_inline(title, ctx, 0));
			out.push('\n');
			i += 2;
			continue;
		}

		// Grid table (`+---+---+`).
		if is_rst_grid_border(trimmed).is_some()
			&& let Some(next_i) = emit_rst_grid_table(lines, i, ctx, out)
		{
			i = next_i;
			continue;
		}

		// Simple table (`===  ===`).
		if let Some(spans) = parse_rst_simple_border(trimmed)
			&& let Some(next_i) = emit_rst_simple_table(lines, i, &spans, ctx, out)
		{
			i = next_i;
			continue;
		}

		// Explicit markup (`.. ...`): directives, targets, substitutions,
		// footnotes, comments.
		if trimmed == ".." || trimmed.starts_with(".. ") {
			let base_indent = leading_indent(line);
			let after = trimmed.strip_prefix(".. ").unwrap_or("");
			if parse_rst_link_target(after).is_some()
				|| parse_rst_substitution(after).is_some()
				|| after.starts_with("__:")
			{
				let (_, next_i) = collect_indented_block(lines, i + 1, base_indent);
				i = next_i;
				continue;
			}
			if let Some((name, arg)) = parse_rst_directive(after) {
				let (body, next_i) = collect_indented_block(lines, i + 1, base_indent);
				emit_rst_directive(name, arg, &body, ctx, out, depth);
				i = next_i;
				continue;
			}
			if let Some((label, first_text)) = parse_rst_footnote(after) {
				let (body, next_i) = collect_indented_block(lines, i + 1, base_indent);
				ensure_block_sep(out);
				let mut full = first_text.to_owned();
				for b in body {
					let bt = b.trim();
					if !bt.is_empty() {
						if !full.is_empty() {
							full.push(' ');
						}
						full.push_str(bt);
					}
				}
				let _ = writeln!(out, "**[{label}]** {}", convert_rst_inline(&full, ctx, 0));
				i = next_i;
				continue;
			}
			// Comment block: skip `..` line and any indented continuation.
			let (_, next_i) = collect_indented_block(lines, i + 1, base_indent);
			i = next_i;
			continue;
		}

		// Standalone transition / horizontal rule (`----` of length >= 4).
		if rst_adornment(line, 4).is_some() {
			ensure_block_sep(out);
			out.push_str("---\n");
			i += 1;
			continue;
		}

		// Standalone literal block marker `::`.
		if trimmed == "::" {
			let base_indent = leading_indent(line);
			let mut next = i + 1;
			while next < lines.len() && lines[next].trim().is_empty() {
				next += 1;
			}
			if next < lines.len() && leading_indent(lines[next]) > base_indent {
				let (body, end_i) = collect_indented_block(lines, next, base_indent);
				push_fenced_code(out, "", &body);
				i = end_i;
			} else {
				i += 1;
			}
			continue;
		}

		// Field lists (`:Author: ...`).
		if parse_rst_field(line).is_some() {
			i = emit_rst_field_list(lines, i, ctx, out);
			continue;
		}

		// Bullet and numbered lists.
		if parse_rst_list_item(line).is_some() {
			i = emit_rst_list(lines, i, ctx, out);
			continue;
		}

		// Indented blockquote (indented more than column 0).
		if leading_indent(line) > 0 {
			let (body, next_i) = collect_indented_block(lines, i, 0);
			let dedent = min_indent(&body);
			let dedented: Vec<&str> = body.iter().map(|l| strip_indent(l, dedent)).collect();
			let mut inner = String::new();
			convert_rst_blocks(&dedented, ctx, &mut inner, depth + 1);
			push_blockquote(out, None, &inner);
			i = next_i;
			continue;
		}

		// Paragraph (may end with `::` introducing a literal block).
		let base_indent = leading_indent(line);
		let mut para = Vec::new();
		while i < lines.len() {
			let cur = lines[i];
			let ct = cur.trim();
			if ct.is_empty()
				|| ct == ".."
				|| ct.starts_with(".. ")
				|| match_rst_overlined_heading(lines, i).is_some()
				|| match_rst_underlined_heading(lines, i).is_some()
				|| is_rst_grid_border(ct).is_some()
				|| parse_rst_simple_border(ct).is_some()
				|| parse_rst_field(cur).is_some()
				|| parse_rst_list_item(cur).is_some()
				|| rst_adornment(cur, 4).is_some()
			{
				break;
			}
			para.push(ct);
			i += 1;
		}
		if para.is_empty() {
			i += 1;
			continue;
		}
		let mut joined = para.join(" ");
		let mut starts_literal = false;
		if joined.ends_with("::") && !joined.ends_with("\\::") {
			starts_literal = true;
			if let Some(before) = joined.strip_suffix(" ::") {
				joined = before.trim_end().to_owned();
			} else if let Some(before) = joined.strip_suffix("::") {
				joined = format!("{before}:");
			}
		}
		if !joined.is_empty() {
			ensure_block_sep(out);
			out.push_str(&convert_rst_inline(&joined, ctx, 0));
			out.push('\n');
		}
		if starts_literal {
			let mut next = i;
			while next < lines.len() && lines[next].trim().is_empty() {
				next += 1;
			}
			if next < lines.len() && leading_indent(lines[next]) > base_indent {
				let (body, end_i) = collect_indented_block(lines, next, base_indent);
				push_fenced_code(out, "", &body);
				i = end_i;
			}
		}
	}
}

/// Splits leading `:option: value` lines from a directive body.
fn split_rst_directive_options<'a>(body: &[&'a str]) -> (Vec<(&'a str, &'a str)>, Vec<&'a str>) {
	let mut opts = Vec::new();
	let mut idx = 0usize;
	while idx < body.len() {
		let line = body[idx];
		if line.trim().is_empty() {
			if !opts.is_empty() {
				idx += 1;
			}
			break;
		}
		if let Some((_, name, val)) = parse_rst_field(line) {
			opts.push((name, val));
			idx += 1;
		} else {
			break;
		}
	}
	// Skip leading blank lines before the directive content.
	while idx < body.len() && body[idx].trim().is_empty() {
		idx += 1;
	}
	(opts, body[idx..].to_vec())
}

/// Looks up a directive option value (ASCII case-insensitive).
fn rst_option<'a>(opts: &[(&'a str, &'a str)], want: &str) -> Option<&'a str> {
	opts
		.iter()
		.find(|(k, _)| k.eq_ignore_ascii_case(want))
		.map(|(_, v)| *v)
}

/// Emits a `reStructuredText` directive (`.. name:: arg`).
fn emit_rst_directive(
	name: &str,
	arg: &str,
	body: &[&str],
	ctx: &mut RstContext,
	out: &mut String,
	depth: usize,
) {
	let lower = name.to_ascii_lowercase();
	let (opts, content) = split_rst_directive_options(body);

	// Code blocks (`code-block`, `code`, `sourcecode`, `parsed-literal`).
	if matches!(lower.as_str(), "code-block" | "code" | "sourcecode" | "parsed-literal") {
		if let Some(caption) = rst_option(&opts, "caption")
			&& !caption.is_empty()
		{
			ensure_block_sep(out);
			let _ = writeln!(out, "*{}*", convert_rst_inline(caption, ctx, 0));
		}
		let lang = arg.split_whitespace().next().unwrap_or("");
		push_fenced_code(out, lang, &content);
		return;
	}

	// Admonitions mapped to GFM alerts.
	let alert = match lower.as_str() {
		"note" | "admonition" => Some("[!NOTE]"),
		"tip" | "hint" => Some("[!TIP]"),
		"important" => Some("[!IMPORTANT]"),
		"warning" | "attention" => Some("[!WARNING]"),
		"caution" | "danger" | "error" => Some("[!CAUTION]"),
		_ => None,
	};
	if let Some(tag) = alert {
		let mut inner = String::new();
		if lower == "admonition" && !arg.is_empty() {
			let _ = writeln!(inner, "**{}**", convert_rst_inline(arg, ctx, 0));
		} else if !arg.is_empty() {
			inner.push_str(&convert_rst_inline(arg, ctx, 0));
			inner.push('\n');
		}
		if !content.is_empty() {
			let dedent = min_indent(&content);
			let dedented: Vec<&str> = content.iter().map(|l| strip_indent(l, dedent)).collect();
			convert_rst_blocks(&dedented, ctx, &mut inner, depth + 1);
		}
		push_blockquote(out, Some(tag), &inner);
		return;
	}

	// Images (`.. image:: url`).
	if lower == "image" {
		let alt = rst_option(&opts, "alt").unwrap_or("");
		let dest = sanitize_link_dest(arg);
		ensure_block_sep(out);
		let _ = writeln!(out, "![{alt}]({dest})");
		return;
	}

	// Figures (`.. figure:: url` + optional caption).
	if lower == "figure" {
		let alt = rst_option(&opts, "alt").unwrap_or("");
		let dest = sanitize_link_dest(arg);
		ensure_block_sep(out);
		let _ = writeln!(out, "![{alt}]({dest})");
		if !content.is_empty() {
			let dedent = min_indent(&content);
			let caption = content
				.iter()
				.map(|l| strip_indent(l, dedent).trim())
				.filter(|l| !l.is_empty())
				.collect::<Vec<_>>()
				.join(" ");
			if !caption.is_empty() {
				ensure_block_sep(out);
				let _ = writeln!(out, "*{}*", convert_rst_inline(&caption, ctx, 0));
			}
		}
		return;
	}

	// Display math (`.. math::`).
	if lower == "math" {
		ensure_block_sep(out);
		out.push_str("$$\n");
		if !arg.is_empty() {
			out.push_str(arg);
			out.push('\n');
		}
		let dedent = min_indent(&content);
		for line in &content {
			out.push_str(strip_indent(line, dedent));
			out.push('\n');
		}
		out.push_str("$$\n");
		return;
	}

	// Quote directives (`epigraph`, `highlights`, `pull-quote`).
	if matches!(lower.as_str(), "epigraph" | "highlights" | "pull-quote") {
		let dedent = min_indent(&content);
		let dedented: Vec<&str> = content.iter().map(|l| strip_indent(l, dedent)).collect();
		let mut inner = String::new();
		convert_rst_blocks(&dedented, ctx, &mut inner, depth + 1);
		push_blockquote(out, None, &inner);
		return;
	}

	// Rubric (`.. rubric:: Heading`).
	if lower == "rubric" && !arg.is_empty() {
		ensure_block_sep(out);
		let _ = writeln!(out, "**{}**", convert_rst_inline(arg, ctx, 0));
		return;
	}

	// Sphinx `toctree`: list entries cleanly.
	if lower == "toctree" {
		if let Some(caption) = rst_option(&opts, "caption")
			&& !caption.is_empty()
		{
			ensure_block_sep(out);
			let _ = writeln!(out, "**{}**", convert_rst_inline(caption, ctx, 0));
		}
		let items: Vec<&str> = content
			.iter()
			.map(|l| l.trim())
			.filter(|l| !l.is_empty())
			.collect();
		if !items.is_empty() {
			ensure_block_sep(out);
			for item in items {
				let _ = writeln!(out, "- {}", convert_rst_inline(item, ctx, 0));
			}
		}
		return;
	}

	// Raw blocks: emit only if Markdown; skip HTML/LaTeX/meta/contents.
	if lower == "raw" {
		if arg.eq_ignore_ascii_case("markdown") || arg.eq_ignore_ascii_case("md") {
			ensure_block_sep(out);
			let dedent = min_indent(&content);
			for line in &content {
				out.push_str(strip_indent(line, dedent));
				out.push('\n');
			}
		}
		return;
	}
	if matches!(
		lower.as_str(),
		"contents"
			| "meta"
			| "index"
			| "default-role"
			| "role"
			| "sectnum"
			| "header"
			| "footer"
			| "title"
	) {
		return;
	}

	// Generic container/prose directives: render content if any.
	if !content.is_empty() {
		let dedent = min_indent(&content);
		let dedented: Vec<&str> = content.iter().map(|l| strip_indent(l, dedent)).collect();
		convert_rst_blocks(&dedented, ctx, out, depth + 1);
	}
}

/// Emits consecutive `reStructuredText` field list entries (`:Name: value`).
fn emit_rst_field_list(lines: &[&str], start: usize, ctx: &RstContext, out: &mut String) -> usize {
	ensure_block_sep(out);
	let mut i = start;
	while i < lines.len() {
		let Some((field_indent, name, first_val)) = parse_rst_field(lines[i]) else {
			break;
		};
		let mut val = first_val.to_owned();
		i += 1;
		while i < lines.len() {
			let next = lines[i];
			let nt = next.trim();
			if nt.is_empty() {
				break;
			}
			if leading_indent(next) > field_indent && parse_rst_field(next).is_none() {
				if !val.is_empty() {
					val.push(' ');
				}
				val.push_str(nt);
				i += 1;
			} else {
				break;
			}
		}
		if val.is_empty() {
			let _ = writeln!(out, "- **{}:**", convert_rst_inline(name, ctx, 0));
		} else {
			let _ = writeln!(
				out,
				"- **{}:** {}",
				convert_rst_inline(name, ctx, 0),
				convert_rst_inline(&val, ctx, 0)
			);
		}
	}
	i
}

/// Emits consecutive `reStructuredText` bullet and numbered list items.
fn emit_rst_list(lines: &[&str], start: usize, ctx: &RstContext, out: &mut String) -> usize {
	ensure_block_sep(out);
	let mut indent_stack: Vec<(usize, bool, u32)> = Vec::new();
	let mut i = start;
	while i < lines.len() {
		let line = lines[i];
		let trimmed = line.trim();
		if trimmed.is_empty() {
			let mut peek = i + 1;
			while peek < lines.len() && lines[peek].trim().is_empty() {
				peek += 1;
			}
			if peek < lines.len() && parse_rst_list_item(lines[peek]).is_some() {
				i = peek;
				continue;
			}
			break;
		}
		if let Some(item) = parse_rst_list_item(line) {
			while indent_stack
				.last()
				.is_some_and(|&(top, ..)| item.indent < top)
			{
				indent_stack.pop();
			}
			let is_ord = item.ordered.is_some();
			let num_to_emit = if let Some((top_indent, top_ord, counter)) = indent_stack.last_mut()
				&& *top_indent == item.indent
			{
				if *top_ord != is_ord {
					*top_ord = is_ord;
					*counter = item.ordered.unwrap_or(1);
					item.ordered.map(|_| *counter)
				} else if item.auto {
					*counter += 1;
					Some(*counter)
				} else if let Some(n) = item.ordered {
					*counter = n;
					Some(n)
				} else {
					None
				}
			} else {
				let init = item.ordered.unwrap_or(1);
				indent_stack.push((item.indent, is_ord, init));
				item.ordered.map(|_| init)
			};
			let level = indent_stack.len().saturating_sub(1);
			for _ in 0..level {
				out.push_str("  ");
			}
			if let Some(n) = num_to_emit {
				let _ = write!(out, "{n}. ");
			} else {
				out.push_str("- ");
			}
			out.push_str(&convert_rst_inline(item.text, ctx, 0));
			out.push('\n');
			i += 1;
			// Wrapped continuation lines indented further than the item marker.
			while i < lines.len() {
				let next = lines[i];
				let nt = next.trim();
				if nt.is_empty()
					|| parse_rst_list_item(next).is_some()
					|| parse_rst_field(next).is_some()
					|| nt.starts_with(".. ")
					|| is_rst_grid_border(nt).is_some()
					|| parse_rst_simple_border(nt).is_some()
				{
					break;
				}
				if leading_indent(next) > item.indent {
					for _ in 0..=level {
						out.push_str("  ");
					}
					out.push_str(&convert_rst_inline(nt, ctx, 0));
					out.push('\n');
					i += 1;
				} else {
					break;
				}
			}
		} else {
			break;
		}
	}
	i
}

/// Parses and emits a `reStructuredText` grid table starting at `start`.
/// Returns `Some(next_line_index)` if a valid grid table was consumed.
fn emit_rst_grid_table(
	lines: &[&str],
	start: usize,
	ctx: &RstContext,
	out: &mut String,
) -> Option<usize> {
	let (_, top_cols) = is_rst_grid_border(lines[start].trim())?;
	let num_cols = top_cols.len().checked_sub(1)?;
	if num_cols == 0 {
		return None;
	}

	let mut logical_rows: Vec<Vec<String>> = Vec::new();
	let mut current_row: Vec<String> = vec![String::new(); num_cols];
	let mut has_cell_content = false;
	let mut header_end: Option<usize> = None;

	let mut i = start + 1;
	let mut closed = false;
	while i < lines.len() {
		let trimmed = lines[i].trim();
		if let Some((is_eq, _)) = is_rst_grid_border(trimmed) {
			if has_cell_content {
				logical_rows.push(current_row);
				current_row = vec![String::new(); num_cols];
				has_cell_content = false;
			}
			if is_eq && header_end.is_none() {
				header_end = Some(logical_rows.len());
			}
			closed = true;
			i += 1;
			continue;
		}
		if trimmed.starts_with('|') && trimmed.ends_with('|') {
			has_cell_content = true;
			for c in 0..num_cols {
				let seg = slice_char_range(trimmed, top_cols[c] + 1, top_cols[c + 1]).trim();
				if !seg.is_empty() {
					if !current_row[c].is_empty() {
						current_row[c].push(' ');
					}
					current_row[c].push_str(seg);
				}
			}
			i += 1;
			continue;
		}
		break;
	}

	if has_cell_content {
		logical_rows.push(current_row);
	}
	if !closed || logical_rows.is_empty() {
		return None;
	}

	let converted: Vec<Vec<String>> = logical_rows
		.into_iter()
		.map(|row| {
			row.into_iter()
				.map(|cell| convert_rst_inline(&cell, ctx, 0))
				.collect()
		})
		.collect();

	let split = header_end.unwrap_or(1).clamp(1, converted.len());
	// Merge multi-row grid headers into one GFM header row.
	let mut header = vec![String::new(); num_cols];
	for row in &converted[..split] {
		for (c, cell) in row.iter().enumerate() {
			if !cell.is_empty() {
				if !header[c].is_empty() {
					header[c].push(' ');
				}
				header[c].push_str(cell);
			}
		}
	}
	push_gfm_table(out, &header, &converted[split..]);
	Some(i)
}

/// Parses and emits a `reStructuredText` simple table starting at `start`.
/// Returns `Some(next_line_index)` if a valid simple table was consumed.
fn emit_rst_simple_table(
	lines: &[&str],
	start: usize,
	spans: &[(usize, usize)],
	ctx: &RstContext,
	out: &mut String,
) -> Option<usize> {
	let num_cols = spans.len();
	if num_cols < 2 {
		return None;
	}
	let mut rows: Vec<Vec<String>> = Vec::new();
	let mut header_end: Option<usize> = None;
	let mut i = start + 1;
	let mut saw_closing = false;

	while i < lines.len() {
		let line = lines[i];
		let trimmed = line.trim();
		if trimmed.is_empty() {
			// A blank line ends an unclosed table unless we have not finished yet;
			// inside a closed simple table, rows can have blank lines only before
			// the closing `=== ===`, so peek ahead for another border.
			break;
		}
		if parse_rst_simple_border(trimmed).is_some() {
			i += 1;
			// Peek whether more table rows follow (this border is the header
			// separator) or this is the closing border.
			let has_more = i < lines.len()
				&& !lines[i].trim().is_empty()
				&& parse_rst_simple_border(lines[i].trim()).is_none()
				&& lines[i..].iter().take(64).any(|l| {
					let t = l.trim();
					!t.is_empty() && parse_rst_simple_border(t).is_some()
				});
			if has_more && header_end.is_none() && !rows.is_empty() {
				header_end = Some(rows.len());
				continue;
			}
			saw_closing = true;
			break;
		}
		if is_rst_simple_dash_sep(trimmed) {
			i += 1;
			continue;
		}
		let mut cells = Vec::with_capacity(num_cols);
		for (idx, &(s_col, e_col)) in spans.iter().enumerate() {
			let seg = if idx + 1 == num_cols {
				slice_char_from(line, s_col)
			} else {
				slice_char_range(line, s_col, e_col)
			};
			cells.push(seg.trim().to_owned());
		}
		// Continuation line when column 0 is empty and a previous row exists.
		if cells[0].is_empty()
			&& header_end != Some(rows.len())
			&& let Some(prev) = rows.last_mut()
		{
			for (c, text) in cells.into_iter().enumerate() {
				if !text.is_empty() {
					if !prev[c].is_empty() {
						prev[c].push(' ');
					}
					prev[c].push_str(&text);
				}
			}
		} else {
			rows.push(cells);
		}
		i += 1;
	}

	if !saw_closing || rows.is_empty() {
		return None;
	}

	let converted: Vec<Vec<String>> = rows
		.into_iter()
		.map(|row| {
			row.into_iter()
				.map(|cell| convert_rst_inline(&cell, ctx, 0))
				.collect()
		})
		.collect();

	let split = header_end.unwrap_or(1).clamp(1, converted.len());
	let mut header = vec![String::new(); num_cols];
	for row in &converted[..split] {
		for (c, cell) in row.iter().enumerate() {
			if !cell.is_empty() {
				if !header[c].is_empty() {
					header[c].push(' ');
				}
				header[c].push_str(cell);
			}
		}
	}
	push_gfm_table(out, &header, &converted[split..]);
	Some(i)
}

/// Parses a `reStructuredText` inline role (such as `` :role:`content` ``)
/// starting at `s`. Returns `(role, content, consumed_bytes)`.
fn parse_rst_role(s: &str) -> Option<(&str, &str, usize)> {
	let rest = s.strip_prefix(':')?;
	let role_end = rest.find(':')?;
	let role = &rest[..role_end];
	if role.is_empty()
		|| role.len() > 40
		|| !role
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+'))
	{
		return None;
	}
	let after_colon = &rest[role_end + 1..];
	let after_open = after_colon.strip_prefix('`')?;
	if after_open.starts_with('`') {
		return None;
	}
	let close = find_unescaped_backtick(after_open)?;
	let content = &after_open[..close];
	let consumed = 1 + role_end + 1 + 1 + close + 1;
	Some((role, content, consumed))
}

/// Finds the next unescaped single backtick in `s`.
const fn find_unescaped_backtick(s: &str) -> Option<usize> {
	let bytes = s.as_bytes();
	let mut idx = 0usize;
	while idx < bytes.len() {
		if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
			idx += 2;
			continue;
		}
		if bytes[idx] == b'`' {
			return Some(idx);
		}
		idx += 1;
	}
	None
}

/// Renders a `reStructuredText` role (such as `` :role:`content` ``) to GFM
/// Markdown.
fn format_rst_role(role: &str, content: &str, out: &mut String) {
	let lower = role.to_ascii_lowercase();
	// Strip Sphinx `~pkg.mod.Sym` shortener when displaying code identifiers.
	let (label, target) = if let Some((l, rest)) = content.split_once('<')
		&& let Some(t) = rest.strip_suffix('>')
	{
		(l.trim(), Some(t.trim()))
	} else {
		(content, None)
	};
	match lower.as_str() {
		"code" | "literal" | "file" | "command" | "envvar" | "kbd" | "option" | "samp" | "func"
		| "class" | "meth" | "mod" | "attr" | "data" | "const" | "exc" | "obj" | "c:func"
		| "c:type" | "py:func" | "py:class" | "py:meth" | "py:mod" => {
			let shown = label
				.strip_prefix('~')
				.and_then(|s| s.rsplit('.').next())
				.unwrap_or(label);
			push_code_span(out, shown);
		},
		"emphasis" | "em" | "i" => {
			out.push('*');
			out.push_str(label);
			out.push('*');
		},
		"strong" | "b" => {
			out.push_str("**");
			out.push_str(label);
			out.push_str("**");
		},
		"math" => {
			out.push('$');
			out.push_str(content);
			out.push('$');
		},
		"pep" => {
			let _ = write!(out, "PEP {content}");
		},
		"rfc" => {
			let _ = write!(out, "RFC {content}");
		},
		"ref" | "doc" | "term" => {
			if target.is_some() && !label.is_empty() {
				let _ = write!(out, "**{label}**");
			} else {
				let shown = if label.is_empty() {
					target.unwrap_or(content)
				} else {
					label
				};
				out.push_str(shown);
			}
		},
		_ => {
			push_code_span(out, if label.is_empty() { content } else { label });
		},
	}
}

/// Converts `reStructuredText` inline markup into GFM Markdown.
fn convert_rst_inline(s: &str, ctx: &RstContext, depth: usize) -> String {
	if depth >= MAX_DEPTH || s.is_empty() {
		return s.to_owned();
	}
	let bytes = s.as_bytes();
	let mut out = String::with_capacity(s.len().saturating_add(16));
	let mut no_double_tick = false;
	let mut no_single_tick = false;
	let mut no_double_star = false;
	let mut no_single_star = false;
	let mut i = 0usize;

	while i < bytes.len() {
		let b = bytes[i];

		// Backslash escape (`\*`, `` \` ``, `\_`, `\\`, `\ `).
		if b == b'\\' && i + 1 < bytes.len() {
			let next_ch = s[i + 1..].chars().next().unwrap_or(' ');
			if next_ch != ' ' {
				// Preserve Markdown escapes for Markdown-special ASCII punctuation.
				if matches!(next_ch, '*' | '_' | '`' | '[' | ']' | '\\') {
					out.push('\\');
				}
				out.push(next_ch);
			}
			i += 1 + next_ch.len_utf8();
			continue;
		}

		// Bare URLs: pass through untouched.
		if (b == b'h' || b == b'm')
			&& let Some(url_len) = scan_bare_url(&s[i..])
		{
			out.push_str(&s[i..i + url_len]);
			i += url_len;
			continue;
		}

		// Inline literal: ``` ``code`` ```.
		if b == b'`' && !no_double_tick && i + 1 < bytes.len() && bytes[i + 1] == b'`' {
			if let Some(end_rel) = s[i + 2..].find("``") {
				let inner = &s[i + 2..i + 2 + end_rel];
				push_code_span(&mut out, inner);
				i = i + 2 + end_rel + 2;
				continue;
			}
			no_double_tick = true;
		}

		// Interpreted text role: `:role:`content``.
		if b == b':'
			&& let Some((role, content, consumed)) = parse_rst_role(&s[i..])
		{
			format_rst_role(role, content, &mut out);
			i += consumed;
			continue;
		}

		// Backtick phrase: `` `text <url>`_ ``, `` `ref`_ ``, `` `text`:role: ``,
		// or default interpreted `` `text` ``.
		if b == b'`' && !no_single_tick {
			if let Some(close_rel) = find_unescaped_backtick(&s[i + 1..]) {
				let inner = &s[i + 1..i + 1 + close_rel];
				let after_pos = i + 1 + close_rel + 1;
				let after = &s[after_pos..];

				if after.starts_with('_') {
					let underscores = if after.starts_with("__") { 2 } else { 1 };
					// Inline link: `` `Label <url>`_ `` or `` `<url>`_ ``.
					if let Some(lt) = inner.rfind('<')
						&& inner.ends_with('>')
					{
						let url = inner[lt + 1..inner.len() - 1].trim();
						let label = inner[..lt].trim();
						let shown = if label.is_empty() { url } else { label };
						let dest = sanitize_link_dest(url);
						let _ = write!(out, "[{shown}]({dest})");
					} else {
						// Named phrase reference: `` `ref name`_ ``.
						let key = normalize_rst_ref(inner);
						if let Some(url) = ctx.refs.get(&key) {
							let dest = sanitize_link_dest(url);
							let _ = write!(out, "[{inner}]({dest})");
						} else {
							out.push_str(inner);
						}
					}
					i = after_pos + underscores;
					continue;
				}
				// Trailing role: `` `text`:role: ``.
				if let Some(after_colon) = after.strip_prefix(':')
					&& let Some(end_role) = after_colon.find(':')
				{
					let role = &after_colon[..end_role];
					if !role.is_empty()
						&& role.len() <= 40
						&& role
							.bytes()
							.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'+'))
					{
						format_rst_role(role, inner, &mut out);
						i = after_pos + 1 + end_role + 1;
						continue;
					}
				}
				// Default interpreted text: render as italic.
				if !inner.is_empty() {
					out.push('*');
					out.push_str(inner);
					out.push('*');
				}
				i = after_pos;
				continue;
			}
			no_single_tick = true;
		}

		// Strong emphasis: `**bold**`.
		if b == b'*' && !no_double_star && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
			if let Some(end_rel) = find_rst_double_star_close(&s[i + 2..]) {
				let inner = &s[i + 2..i + 2 + end_rel];
				out.push_str("**");
				out.push_str(&convert_rst_inline(inner, ctx, depth + 1));
				out.push_str("**");
				i = i + 2 + end_rel + 2;
				continue;
			}
			if !s[i + 2..].contains("**") {
				no_double_star = true;
			}
		}

		// Emphasis: `*italic*` (not `**`).
		if b == b'*'
			&& !no_single_star
			&& (i + 1 >= bytes.len() || bytes[i + 1] != b'*')
			&& is_org_pre(s[..i].chars().next_back())
		{
			if let Some(end_rel) = find_rst_single_star_close(&s[i + 1..]) {
				let inner = &s[i + 1..i + 1 + end_rel];
				out.push('*');
				out.push_str(&convert_rst_inline(inner, ctx, depth + 1));
				out.push('*');
				i = i + 1 + end_rel + 1;
				continue;
			}
			if memchr::memchr(b'*', &bytes[i + 1..]).is_none() {
				no_single_star = true;
			}
		}

		// Substitution reference: `|name|`.
		if b == b'|'
			&& !ctx.subs.is_empty()
			&& let Some(end_rel) = s[i + 1..].find('|')
		{
			let name = &s[i + 1..i + 1 + end_rel];
			if !name.is_empty()
				&& !name.contains('\n')
				&& let Some(replacement) = ctx.subs.get(name)
			{
				out.push_str(replacement);
				i = i + 1 + end_rel + 1;
				continue;
			}
		}

		// Footnote/citation reference: `[1]_`, `[CIT]_`.
		if b == b'['
			&& let Some(close_rel) = s[i + 1..].find("]_")
		{
			let label = &s[i + 1..i + 1 + close_rel];
			if !label.is_empty() && label.len() <= 32 && !label.contains(char::is_whitespace) {
				let _ = write!(out, "[{label}]");
				i = i + 1 + close_rel + 2;
				continue;
			}
		}

		// Single-word reference link: `Python_` or `Python__`.
		if b.is_ascii_alphanumeric()
			&& is_rst_word_start(s[..i].chars().next_back())
			&& !ctx.refs.is_empty()
		{
			let word_end = scan_rst_ref_word(s, i);
			if word_end > i && word_end < bytes.len() && bytes[word_end] == b'_' {
				let underscores = if word_end + 1 < bytes.len() && bytes[word_end + 1] == b'_' {
					2
				} else {
					1
				};
				let after_ch = s[word_end + underscores..].chars().next();
				if is_rst_word_end(after_ch) {
					let word = &s[i..word_end];
					let key = normalize_rst_ref(word);
					if let Some(url) = ctx.refs.get(&key) {
						let dest = sanitize_link_dest(url);
						let _ = write!(out, "[{word}]({dest})");
						i = word_end + underscores;
						continue;
					}
				}
			}
		}

		let ch = s[i..].chars().next().unwrap_or(' ');
		out.push(ch);
		i += ch.len_utf8();
	}
	out
}

/// Finds closing `**` in `s` where content is non-empty and not bordered by
/// whitespace.
fn find_rst_double_star_close(s: &str) -> Option<usize> {
	let first = s.chars().next()?;
	if first.is_whitespace() {
		return None;
	}
	let bytes = s.as_bytes();
	let mut pos = 0usize;
	while pos + 1 < bytes.len() {
		if bytes[pos] == b'\\' && pos + 2 < bytes.len() {
			pos += 2;
			continue;
		}
		if bytes[pos] == b'*' && bytes[pos + 1] == b'*' && pos > 0 {
			let prev = s[..pos].chars().next_back();
			if prev.is_some_and(|c| !c.is_whitespace()) {
				return Some(pos);
			}
		}
		pos += 1;
	}
	None
}

/// Finds closing single `*` in `s` where content is non-empty, not bordered by
/// whitespace, and followed by a valid boundary.
fn find_rst_single_star_close(s: &str) -> Option<usize> {
	let first = s.chars().next()?;
	if first.is_whitespace() {
		return None;
	}
	let bytes = s.as_bytes();
	let mut pos = 0usize;
	while pos < bytes.len() {
		if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
			pos += 2;
			continue;
		}
		if bytes[pos] == b'*' && pos > 0 {
			let prev = s[..pos].chars().next_back();
			let next = s[pos + 1..].chars().next();
			if prev.is_some_and(|c| !c.is_whitespace()) && is_org_post(next) {
				return Some(pos);
			}
		}
		pos += 1;
	}
	None
}

/// Whether `prev` can precede a single-word `reStructuredText` reference link.
fn is_rst_word_start(prev: Option<char>) -> bool {
	match prev {
		None => true,
		Some(c) => !c.is_alphanumeric() && c != '_',
	}
}

/// Whether `next` can follow a single-word `reStructuredText` reference link.
fn is_rst_word_end(next: Option<char>) -> bool {
	match next {
		None => true,
		Some(c) => !c.is_alphanumeric() && c != '_',
	}
}

/// Scans a single-word reference token starting at `start` (ASCII alphanumerics
/// and internal `-`, `.`, `+`).
const fn scan_rst_ref_word(s: &str, start: usize) -> usize {
	let bytes = s.as_bytes();
	let mut i = start;
	while i < bytes.len() {
		let b = bytes[i];
		if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+') {
			i += 1;
		} else {
			break;
		}
	}
	i
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use stencil_code::Kind;

	use super::*;

	// ── Converter matching & dispatch ────────────────────────────────────────

	#[test]
	fn matches_extensions_and_rejects_binary() {
		assert!((ORG_CONVERTER.matches)(Path::new("notes.org"), b"* Heading\n"));
		assert!((ORG_CONVERTER.matches)(Path::new("NOTES.ORG"), b"#+TITLE: Hi\n"));
		assert!(!(ORG_CONVERTER.matches)(Path::new("notes.rst"), b"* Heading\n"));
		assert!(!(ORG_CONVERTER.matches)(Path::new("notes.org"), b"\0binary\0"));
		assert!(!(ORG_CONVERTER.matches)(Path::new("notes.org"), &[0xff, 0xfe, 0xfd]));

		assert!((RST_CONVERTER.matches)(Path::new("README.rst"), b"Title\n=====\n"));
		assert!((RST_CONVERTER.matches)(Path::new("GUIDE.REST"), b"Title\n=====\n"));
		assert!(!(RST_CONVERTER.matches)(Path::new("notes.org"), b"Title\n=====\n"));
		assert!(!(RST_CONVERTER.matches)(Path::new("bad.rst"), b"Title\0=====\n"));

		// Truncated multibyte UTF-8 at SNIFF_LEN boundary must still match.
		let mut long_org = vec![b'a'; crate::SNIFF_LEN - 1];
		long_org.extend_from_slice("é".as_bytes()); // 2-byte UTF-8 split across 8000
		assert!((ORG_CONVERTER.matches)(Path::new("long.org"), &long_org));
		assert!((RST_CONVERTER.matches)(Path::new("long.rst"), &long_org));

		// Integration with `markup` and `sniff`.
		assert_eq!(Kind::guess(Path::new("todo.org")), Kind::Markup);
		assert_eq!(Kind::guess(Path::new("index.rst")), Kind::Markup);
		assert_eq!(Kind::guess(Path::new("spec.rest")), Kind::Markup);
		assert_eq!(crate::sniff(Path::new("todo.org"), b"* Task\n"), Kind::Markup);
		assert_eq!(crate::sniff(Path::new("todo.org"), b"\0\x01\x02"), Kind::Hex);
		assert_eq!(crate::sniff(Path::new("doc.rst"), b"Title\n=====\n"), Kind::Markup);
		assert_eq!(crate::sniff(Path::new("doc.rest"), b"\0\x01\x02"), Kind::Hex);
	}

	// ── Org-mode tests ───────────────────────────────────────────────────────

	#[test]
	fn org_metadata_and_headings_with_todo_priority_and_tags() {
		let src = "\
#+TITLE: Project Plan
#+AUTHOR: Ada Lovelace
#+DATE: 2026-04-01

* TODO [#A] Core parser :work:rust:
** DONE Subtask one :done:
*** Level 3
**** Level 4
***** Level 5
****** Level 6
******* Level 7 clamped
";
		let md = org_to_markdown(src);
		assert!(md.contains("# Project Plan\n"), "{md}");
		assert!(md.contains("**Author:** Ada Lovelace"), "{md}");
		assert!(md.contains("**Date:** 2026-04-01"), "{md}");
		assert!(md.contains("# `TODO` `[#A]` Core parser `work` `rust`\n"), "{md}");
		assert!(md.contains("## `DONE` Subtask one `done`\n"), "{md}");
		assert!(md.contains("### Level 3\n"), "{md}");
		assert!(md.contains("#### Level 4\n"), "{md}");
		assert!(md.contains("##### Level 5\n"), "{md}");
		assert!(md.contains("###### Level 6\n"), "{md}");
		assert!(md.contains("###### Level 7 clamped\n"), "{md}");
	}

	#[test]
	fn org_inline_emphasis_code_strike_and_links() {
		let src =
			"\
Paragraph with *bold*, /italic/, ~code~, =verbatim=, +strike+, and */nested/*.
Links: [[https://example.com][Example]] \
			 and [[https://rust-lang.org]] and [[file:shot.png]].Paths like foo/bar/baz and a+b+c and \
			 https://example.com/a_b/c stay intact.
";
		let md = org_to_markdown(src);
		assert!(md.contains("**bold**"), "{md}");
		assert!(md.contains("*italic*"), "{md}");
		assert!(md.contains("`code`"), "{md}");
		assert!(md.contains("`verbatim`"), "{md}");
		assert!(md.contains("~~strike~~"), "{md}");
		assert!(md.contains("***nested***"), "{md}");
		assert!(md.contains("[Example](https://example.com)"), "{md}");
		assert!(md.contains("[https://rust-lang.org](https://rust-lang.org)"), "{md}");
		assert!(md.contains("![shot.png](shot.png)"), "{md}");
		assert!(md.contains("foo/bar/baz"), "{md}");
		assert!(md.contains("a+b+c"), "{md}");
		assert!(md.contains("https://example.com/a_b/c"), "{md}");
	}

	/// A character may cross the end of `BEGIN_` or `END_`.
	#[test]
	fn org_non_ascii_directive_lines_are_text() {
		let md = org_to_markdown("#+aééé\n\n#+BEGIN_QUOTE\n#+日本語\n#+END_QUOTE\n\nDone.\n");
		assert!(md.contains("aééé"), "{md}");
		assert!(md.contains("> #+日本語"), "{md}");
		assert!(md.contains("\nDone."), "{md}");
	}

	#[test]
	fn org_blocks_lists_tables_hr_and_comments() {
		let src = "\
# This is a comment
#+BEGIN_SRC rust :results silent
  fn main() {
      println!(\"hi\");
  }
#+END_SRC

#+BEGIN_QUOTE
Quoted *wisdom* here.
#+END_QUOTE

#+BEGIN_EXAMPLE
raw *literal* text
#+END_EXAMPLE

- First item
  + [ ] Unchecked child
  + [X] Checked child
1. Ordered one
2. Ordered two

| Name  | Score |
|-------+-------|
| Alice | *10*  |
| Bob   | ~9~   |

-----

Done.
";
		let md = org_to_markdown(src);
		assert!(!md.contains("This is a comment"), "{md}");
		assert!(md.contains("```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n"), "{md}");
		assert!(md.contains("> Quoted **wisdom** here.\n"), "{md}");
		assert!(md.contains("```\nraw *literal* text\n```\n"), "{md}");
		assert!(
			md.contains("- First item\n  - [ ] Unchecked child\n  - [x] Checked child\n"),
			"{md}"
		);
		assert!(md.contains("1. Ordered one\n2. Ordered two\n"), "{md}");
		assert!(
			md.contains("| Name | Score |\n| --- | --- |\n| Alice | **10** |\n| Bob | `9` |\n"),
			"{md}"
		);
		assert!(md.contains("\n---\n"), "{md}");
		assert!(md.contains("Done.\n"), "{md}");
	}

	// ── reStructuredText tests ───────────────────────────────────────────────

	#[test]
	fn rst_headings_auto_level_mapping() {
		let src = "\
==========
Main Title
==========

Chapter One
===========

Section A
---------

Topic
~~~~~

Detail
^^^^^^

Subdetail
\"\"\"\"\"\"\"\"\"

Chapter Two
===========
";
		let md = rst_to_markdown(src);
		assert!(md.contains("# Main Title\n"), "{md}");
		assert!(md.contains("## Chapter One\n"), "{md}");
		assert!(md.contains("### Section A\n"), "{md}");
		assert!(md.contains("#### Topic\n"), "{md}");
		assert!(md.contains("##### Detail\n"), "{md}");
		assert!(md.contains("###### Subdetail\n"), "{md}");
		assert!(md.contains("## Chapter Two\n"), "{md}");
	}

	#[test]
	fn rst_inline_emphasis_literal_and_links() {
		let src = "\
Text with **bold**, *italic*, ``inline code``, and ``a `tick` b``.
Inline link `Rust \
		           <https://www.rust-lang.org>`_ and refs `Docs Guide`_ and Python_.
Role :code:`x + 1` \
		           and :math:`E = mc^2`.

.. _Docs Guide: https://docs.rs
.. _Python: https://www.python.org\
		           ";
		let md = rst_to_markdown(src);
		assert!(md.contains("**bold**"), "{md}");
		assert!(md.contains("*italic*"), "{md}");
		assert!(md.contains("`inline code`"), "{md}");
		assert!(md.contains("``a `tick` b``"), "{md}");
		assert!(md.contains("[Rust](https://www.rust-lang.org)"), "{md}");
		assert!(md.contains("[Docs Guide](https://docs.rs)"), "{md}");
		assert!(md.contains("[Python](https://www.python.org)"), "{md}");
		assert!(md.contains("`x + 1`"), "{md}");
		assert!(md.contains("$E = mc^2$"), "{md}");
		assert!(!md.contains(".. _Docs Guide"), "{md}");
	}

	#[test]
	fn rst_literal_blocks_directives_and_admonitions() {
		let src = "\
Example::

    let x = 42;
    println!(\"{x}\");

.. code-block:: python
   :linenos:

   def greet(name):
       return f\"hi {name}\"

.. note::
   Remember to run tests.

.. warning::
   Do not drop the table.

.. tip::
   Use ``cargo nextest``.

.. image:: logo.png
   :alt: Project Logo

.. figure:: arch.svg
   :alt: System Architecture

   Overview of components.
";
		let md = rst_to_markdown(src);
		assert!(md.contains("Example:\n\n```\nlet x = 42;\nprintln!(\"{x}\");\n```\n"), "{md}");
		assert!(md.contains("```python\ndef greet(name):\n    return f\"hi {name}\"\n```\n"), "{md}");
		assert!(md.contains("> [!NOTE]\n> Remember to run tests.\n"), "{md}");
		assert!(md.contains("> [!WARNING]\n> Do not drop the table.\n"), "{md}");
		assert!(md.contains("> [!TIP]\n> Use `cargo nextest`.\n"), "{md}");
		assert!(md.contains("![Project Logo](logo.png)\n"), "{md}");
		assert!(
			md.contains("![System Architecture](arch.svg)\n\n*Overview of components.*\n"),
			"{md}"
		);
	}

	#[test]
	fn rst_lists_field_lists_and_tables() {
		let src = "\
:Author: Grace Hopper
:Version: 2.0
:Notes: First line
        second line

* Bullet one
  - Nested bullet
* Bullet two

#. Auto first
#. Auto second

Simple table:

=====  =====  =======
A      B      A and B
=====  =====  =======
False  False  False
True   True   True
=====  =====  =======

Grid table:

+------------+------------+
| Café       | Value      |
+============+============+
| **Bold**   | line 1     |
|            | line 2     |
+------------+------------+
| ``code``   | done       |
+------------+------------+
";
		let md = rst_to_markdown(src);
		assert!(md.contains("- **Author:** Grace Hopper\n"), "{md}");
		assert!(md.contains("- **Version:** 2.0\n"), "{md}");
		assert!(md.contains("- **Notes:** First line second line\n"), "{md}");
		assert!(md.contains("- Bullet one\n  - Nested bullet\n- Bullet two\n"), "{md}");
		assert!(md.contains("1. Auto first\n2. Auto second\n"), "{md}");
		assert!(
			md.contains(
				"| A | B | A and B |\n| --- | --- | --- |\n| False | False | False |\n| True | True | \
				 True |\n"
			),
			"{md}"
		);
		assert!(
			md.contains(
				"| Café | Value |\n| --- | --- |\n| **Bold** | line 1 line 2 |\n| `code` | done |\n"
			),
			"{md}"
		);
	}

	// ── Edge cases: empty, malformed, binary, huge, deep ─────────────────────

	#[test]
	fn empty_malformed_binary_and_huge_inputs_never_panic() {
		// Empty inputs.
		assert_eq!(org_to_markdown(""), "");
		assert_eq!(rst_to_markdown(""), "");
		assert_eq!((ORG_CONVERTER.to_markdown)(Path::new("empty.org"), b"").expect("empty org"), "");
		assert_eq!((RST_CONVERTER.to_markdown)(Path::new("empty.rst"), b"").expect("empty rst"), "");

		// Binary inputs with NUL bytes return an Err cleanly.
		assert!((ORG_CONVERTER.to_markdown)(Path::new("bin.org"), b"\0\x01\x02\x03").is_err());
		assert!((RST_CONVERTER.to_markdown)(Path::new("bin.rst"), b"abc\0def").is_err());

		// Invalid UTF-8 without NUL decodes lossily without panicking.
		let bad_utf8 = b"* Heading \xff\xfe text\n";
		let org_lossy =
			(ORG_CONVERTER.to_markdown)(Path::new("lossy.org"), bad_utf8).expect("lossy org succeeds");
		assert!(org_lossy.contains("# Heading"), "{org_lossy}");
		let rst_lossy = (RST_CONVERTER.to_markdown)(Path::new("lossy.rst"), b"Title \xff\n======\n")
			.expect("lossy rst succeeds");
		assert!(rst_lossy.contains("# Title"), "{rst_lossy}");

		// Unclosed blocks, tables, links, delimiters.
		let malformed_org = concat!(
			"#+BEGIN_SRC rust\nfn x() {\n[[unclosed\n| a | b\n",
			"*/*~=+[[[\n:PROPERTIES:\nno end\n"
		);
		let _ = org_to_markdown(malformed_org);

		let malformed_rst = "\
Title
===
.. code-block::
.. _unclosed:
+---+---+
| unclosed grid
=====  =====
unclosed simple
``unclosed **unclosed *unclosed `unclosed :role:`unclosed
::
";
		let _ = rst_to_markdown(malformed_rst);

		// Deeply nested quotes (exceeding MAX_DEPTH).
		let mut deep_org = String::new();
		for _ in 0..64 {
			deep_org.push_str("#+BEGIN_QUOTE\n");
		}
		deep_org.push_str("core\n");
		for _ in 0..64 {
			deep_org.push_str("#+END_QUOTE\n");
		}
		let deep_org_md = org_to_markdown(&deep_org);
		assert!(deep_org_md.contains("core"));

		let mut deep_rst = String::new();
		for d in 0..64 {
			for _ in 0..d {
				deep_rst.push_str("  ");
			}
			deep_rst.push_str(".. note::\n");
		}
		let _ = rst_to_markdown(&deep_rst);

		// Huge degenerate input (thousands of unclosed delimiters) stays linear.
		let huge_stars = "* ".repeat(20_000);
		let _ = org_to_markdown(&huge_stars);
		let _ = rst_to_markdown(&huge_stars);
		let huge_unclosed = "[[*`~=+_".repeat(10_000);
		let _ = org_to_markdown(&huge_unclosed);
		let _ = rst_to_markdown(&huge_unclosed);
	}
}
