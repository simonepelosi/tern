//! `MediaWiki` (`.mediawiki`, `.wiki`) to GFM Markdown converter for
//! [`crate::markup::MarkupView`].
//!
//! Converts `MediaWiki` headings, horizontal rules, apostrophe and HTML inline
//! emphasis, internal/external/file links, nested unordered/ordered/definition
//! lists, `<syntaxhighlight>`/`<source>`/`<pre>` and leading-space code blocks,
//! `{| ... |}` tables, `<blockquote>`, `<nowiki>`, HTML comments, `<ref>`
//! citations, simple `{{template|...}}` annotations and HTML entities into pure
//! CommonMark + GFM Markdown (no raw HTML) rendered natively by
//! `stencil-markdown-view`.

use std::{borrow::Cow, fmt::Write as _, path::Path};

use stencil_markdown::anchor::slug;

use crate::markup::MarkupConverter;

/// Maximum input byte length accepted by [`to_markdown`] (8 MiB).
const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum nesting depth for recursive block, list, template, and inline
/// conversion.
const MAX_DEPTH: usize = 16;

/// Maximum number of columns emitted for a `MediaWiki` table.
const MAX_TABLE_COLS: usize = 64;

/// Maximum number of `<ref>` entries collected per document.
const MAX_REFS: usize = 512;

/// `MediaWiki` (`.mediawiki`, `.wiki`) markup converter.
pub const MEDIAWIKI_CONVERTER: MarkupConverter =
	MarkupConverter { name: "mediawiki", matches, to_markdown };

/// Recognizes `.mediawiki` and `.wiki` text files (case-insensitive).
fn matches(path: &Path, head: &[u8]) -> bool {
	stencil_filetype::FileType::from_path(path) == Some(stencil_filetype::FileType::MediaWiki)
		&& !head[..head.len().min(crate::SNIFF_LEN)].contains(&0)
}

/// Converts `MediaWiki` source `bytes` into GFM Markdown.
fn to_markdown(_path: &Path, bytes: &[u8]) -> Result<String, String> {
	if bytes.len() > MAX_INPUT_BYTES {
		return Err(format!(
			"mediawiki: input size ({} bytes) exceeds {MAX_INPUT_BYTES} byte limit",
			bytes.len()
		));
	}
	if bytes.is_empty() {
		return Ok(String::new());
	}
	let decoded = String::from_utf8_lossy(bytes);
	let stripped = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
	let normalized: Cow<'_, str> = if stripped.contains('\r') {
		Cow::Owned(stripped.replace("\r\n", "\n").replace('\r', "\n"))
	} else {
		Cow::Borrowed(stripped)
	};
	let cleaned = strip_html_comments(&normalized);
	let mut conv = Converter::new();
	conv.convert_document(&cleaned);
	Ok(conv.finish())
}

// ── Comment pre-pass ─────────────────────────────────────────────────────────

/// Strips `<!-- ... -->` HTML comments while preserving literal content inside
/// `<nowiki>`, `<pre>`, `<syntaxhighlight>`, and `<source>` tags.
fn strip_html_comments(src: &str) -> String {
	if !src.contains("<!--") {
		return src.to_owned();
	}
	let mut out = String::with_capacity(src.len());
	let bytes = src.as_bytes();
	let mut pos = 0;

	while pos < bytes.len() {
		let rest = &src[pos..];
		let Some(rel_lt) = rest.find('<') else {
			out.push_str(rest);
			break;
		};
		out.push_str(&rest[..rel_lt]);
		pos += rel_lt;
		let tag_rest = &src[pos..];

		// Preserve comments verbatim inside raw/code tags.
		if let Some(verbatim_end) = match_verbatim_span(tag_rest) {
			out.push_str(&tag_rest[..verbatim_end]);
			pos += verbatim_end;
			continue;
		}

		if let Some(stripped) = tag_rest.strip_prefix("<!--") {
			let after_comment = stripped
				.find("-->")
				.map_or(tag_rest.len(), |end| 4 + end + 3);
			// If the comment occupies an entire line on its own (only horizontal
			// whitespace before `<!--` and after `-->` up to `\n`), drop the line
			// cleanly so comments inside lists or tables do not split them.
			let trailing = &tag_rest[after_comment..];
			let ws_after = trailing
				.bytes()
				.take_while(|&b| b == b' ' || b == b'\t')
				.count();
			let ends_line = trailing.as_bytes().get(ws_after).copied() == Some(b'\n');
			let line_start = out.rfind('\n').map_or(0, |n| n + 1);
			let only_ws_before = out[line_start..].bytes().all(|b| b == b' ' || b == b'\t');
			if only_ws_before && ends_line {
				out.truncate(line_start);
				pos += after_comment + ws_after + 1;
			} else {
				pos += after_comment;
			}
			continue;
		}

		out.push('<');
		pos += 1;
	}

	out
}

/// If `s` begins with a raw/verbatim tag (`<nowiki>`, `<pre>`,
/// `<syntaxhighlight>`, or `<source>`), returns the byte length up through its
/// matching closing tag (or `s.len()` if unclosed).
fn match_verbatim_span(s: &str) -> Option<usize> {
	for tag in ["nowiki", "pre", "syntaxhighlight", "source"] {
		if let Some((_, self_closing, open_end)) = parse_open_tag(s, tag) {
			if self_closing {
				return Some(open_end);
			}
			return Some(
				find_close_tag(&s[open_end..], tag)
					.map_or(s.len(), |(_, close_end)| open_end + close_end),
			);
		}
	}
	None
}

// ── Converter state ──────────────────────────────────────────────────────────

/// Stateful `MediaWiki` to GFM Markdown converter.
struct Converter {
	/// Accumulated Markdown output.
	out:        String,
	/// Collected `<ref>` citation bodies (converted inline Markdown).
	refs:       Vec<String>,
	/// Named `<ref name="...">` entries mapped to 1-based reference numbers.
	named_refs: Vec<(String, usize)>,
	/// Number of collected references already emitted via `<references/>` or
	/// `{{reflist}}`.
	flushed:    usize,
}

impl Converter {
	/// Creates an empty converter.
	const fn new() -> Self {
		Self {
			out:        String::new(),
			refs:       Vec::new(),
			named_refs: Vec::new(),
			flushed:    0,
		}
	}

	/// Consumes the converter and returns normalized Markdown output.
	fn finish(mut self) -> String {
		while self.out.ends_with("\n\n") {
			self.out.pop();
		}
		self.out
	}

	/// Converts a full `MediaWiki` document and appends any unflushed `<ref>`
	/// footnotes at the bottom.
	fn convert_document(&mut self, src: &str) {
		let lines: Vec<&str> = src.lines().collect();
		self.convert_blocks(&lines, 0);
		if self.flushed < self.refs.len() {
			if !self.out.is_empty() {
				ensure_blank_line(&mut self.out);
				self.out.push_str("---\n");
			}
			self.flush_refs();
		}
	}

	/// Emits any unflushed `<ref>` citations as a numbered list.
	fn flush_refs(&mut self) {
		if self.flushed >= self.refs.len() {
			return;
		}
		ensure_blank_line(&mut self.out);
		for idx in self.flushed..self.refs.len() {
			let num = idx + 1;
			let body = &self.refs[idx];
			let _ = writeln!(self.out, "{num}. {body}");
		}
		self.flushed = self.refs.len();
	}

	/// Registers a `<ref>` tag and returns its 1-based number when applicable.
	fn register_ref(
		&mut self,
		name: Option<&str>,
		body_raw: Option<&str>,
		depth: usize,
	) -> Option<usize> {
		let key = name
			.map(|n| n.trim().to_ascii_lowercase())
			.filter(|n| !n.is_empty());
		let body = body_raw
			.map(|raw| self.convert_inline(raw, depth + 1, false).trim().to_owned())
			.filter(|s| !s.is_empty());

		if let Some(k) = &key
			&& let Some(&(_, existing)) = self.named_refs.iter().find(|(n, _)| n == k)
		{
			if let Some(text) = body
				&& let Some(slot) = self.refs.get_mut(existing - 1)
				&& slot.is_empty()
			{
				*slot = text;
			}
			return Some(existing);
		}

		let text = body?;
		if self.refs.len() >= MAX_REFS {
			return None;
		}
		self.refs.push(text);
		let num = self.refs.len();
		if let Some(k) = key {
			self.named_refs.push((k, num));
		}
		Some(num)
	}

	/// Converts a slice of lines into Markdown blocks.
	fn convert_blocks(&mut self, lines: &[&str], depth: usize) {
		let mut i = 0;
		while i < lines.len() {
			let line = lines[i];
			let trimmed = line.trim();

			if trimmed.is_empty() || is_magic_word_line(trimmed) {
				i += 1;
				continue;
			}

			// Horizontal rule: `----` (4+ hyphens at start of line).
			if line.starts_with("----") {
				let dashes = line.bytes().take_while(|&b| b == b'-').count();
				ensure_blank_line(&mut self.out);
				self.out.push_str("---\n");
				let rest = line[dashes..].trim();
				if !rest.is_empty() {
					let converted = self.convert_inline(rest, depth, false);
					let clean = converted.trim();
					if !clean.is_empty() {
						ensure_blank_line(&mut self.out);
						self.out.push_str(clean);
						self.out.push('\n');
					}
				}
				i += 1;
				continue;
			}

			// Headings: `= H1 =` through `====== H6 ======`.
			if !line.starts_with(' ')
				&& let Some((level, inner)) = parse_heading(line)
			{
				let title = self.convert_inline(inner, depth, false);
				let title = title.trim();
				if !title.is_empty() {
					ensure_blank_line(&mut self.out);
					for _ in 0..level {
						self.out.push('#');
					}
					self.out.push(' ');
					self.out.push_str(title);
					self.out.push('\n');
				}
				i += 1;
				continue;
			}

			// Block `<syntaxhighlight>`, `<source>`, and `<pre>` tags.
			if let Some(next) = self.try_block_code_tag(lines, i, depth) {
				i = next;
				continue;
			}

			// Block `<blockquote>...</blockquote>`.
			if let Some(next) = self.try_blockquote_tag(lines, i, depth) {
				i = next;
				continue;
			}

			// Multi-line block `<nowiki>...</nowiki>`.
			if let Some(next) = self.try_block_nowiki(lines, i) {
				i = next;
				continue;
			}

			// Block `<math>...</math>`.
			if let Some(next) = self.try_block_math(lines, i) {
				i = next;
				continue;
			}

			// Block `<references/>` or `<references>...</references>`.
			if let Some(next) = self.try_block_references(lines, i) {
				i = next;
				continue;
			}

			// Block `<gallery>...</gallery>`.
			if let Some(next) = self.try_block_gallery(lines, i, depth) {
				i = next;
				continue;
			}

			// Standalone HTML `<hr>` or wrapper tags (`<div>`, `</div>`, etc.).
			if is_standalone_hr_tag(trimmed) {
				ensure_blank_line(&mut self.out);
				self.out.push_str("---\n");
				i += 1;
				continue;
			}
			if is_standalone_wrapper_tag(trimmed) {
				i += 1;
				continue;
			}

			// `MediaWiki` tables: `{| ... |}`.
			if trimmed.starts_with("{|") {
				i = self.convert_table(lines, i, depth);
				continue;
			}

			// Block-level templates (`{{...}}` occupying whole line(s)).
			if trimmed.starts_with("{{")
				&& let Some(next) = self.try_block_template(lines, i, depth)
			{
				i = next;
				continue;
			}

			// Lists: `*`, `#`, `;`, `:` at column 0.
			if is_list_line(line) {
				i = self.convert_list_block(lines, i, depth);
				continue;
			}

			// Leading-space preformatted blocks.
			if line.starts_with(' ') {
				i = self.convert_pre_block(lines, i);
				continue;
			}

			// Regular paragraph: gather consecutive non-block lines.
			let start = i;
			i += 1;
			while i < lines.len() && !starts_new_block(lines[i]) {
				i += 1;
			}
			let para = lines[start..i].join("\n");
			let converted = self.convert_inline(&para, depth, false);
			let clean = converted.trim();
			if !clean.is_empty() {
				ensure_blank_line(&mut self.out);
				self.out.push_str(clean);
				self.out.push('\n');
			}
		}
	}

	/// Tries to parse a `<syntaxhighlight>`, `<source>`, or `<pre>` block at
	/// `lines[start]`.
	fn try_block_code_tag(&mut self, lines: &[&str], start: usize, depth: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		let (tag, attrs, self_closing, open_end) =
			["syntaxhighlight", "source", "pre"]
				.into_iter()
				.find_map(|t| parse_open_tag(trimmed, t).map(|(attrs, sc, end)| (t, attrs, sc, end)))?;

		if self_closing {
			return Some(start + 1);
		}

		let lang = if tag == "pre" {
			String::new()
		} else {
			extract_attr(attrs, "lang")
				.or_else(|| extract_attr(attrs, "language"))
				.map_or_else(String::new, Cow::into_owned)
		};

		let after_open = &trimmed[open_end..];
		// Single-line form: `<pre>code</pre>` or `<syntaxhighlight
		// lang="rs">code</syntaxhighlight>`.
		if let Some((close_start, close_end)) = find_close_tag(after_open, tag) {
			let body = &after_open[..close_start];
			emit_code_block(&mut self.out, &lang, body);
			let trailing = after_open[close_end..].trim();
			if !trailing.is_empty() {
				let conv = self.convert_inline(trailing, depth, false);
				let clean = conv.trim();
				if !clean.is_empty() {
					ensure_blank_line(&mut self.out);
					self.out.push_str(clean);
					self.out.push('\n');
				}
			}
			return Some(start + 1);
		}

		// Multi-line form.
		let mut body = String::new();
		if !after_open.is_empty() {
			body.push_str(after_open);
			body.push('\n');
		}
		let mut i = start + 1;
		let mut trailing = "";
		while i < lines.len() {
			if let Some((close_start, close_end)) = find_close_tag(lines[i], tag) {
				let before_close = &lines[i][..close_start];
				if !before_close.is_empty() {
					body.push_str(before_close);
				}
				trailing = lines[i][close_end..].trim();
				i += 1;
				break;
			}
			body.push_str(lines[i]);
			body.push('\n');
			i += 1;
		}
		let trimmed_body = body.strip_suffix('\n').unwrap_or(&body);
		emit_code_block(&mut self.out, &lang, trimmed_body);

		if !trailing.is_empty() {
			let conv = self.convert_inline(trailing, depth, false);
			let clean = conv.trim();
			if !clean.is_empty() {
				ensure_blank_line(&mut self.out);
				self.out.push_str(clean);
				self.out.push('\n');
			}
		}

		Some(i)
	}

	/// Tries to parse a `<blockquote>...</blockquote>` block starting at
	/// `lines[start]`.
	fn try_blockquote_tag(&mut self, lines: &[&str], start: usize, depth: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		let (_, self_closing, open_end) = parse_open_tag(trimmed, "blockquote")?;
		if self_closing {
			return Some(start + 1);
		}

		let after_open = &trimmed[open_end..];
		let mut inner_lines: Vec<&str> = Vec::new();
		let mut next_idx = start + 1;

		if let Some((close_start, _)) = find_close_tag(after_open, "blockquote") {
			let inside = after_open[..close_start].trim();
			if !inside.is_empty() {
				inner_lines.push(inside);
			}
		} else {
			if !after_open.trim().is_empty() {
				inner_lines.push(after_open);
			}
			let mut nest = 1usize;
			while next_idx < lines.len() {
				let cur = lines[next_idx];
				let cur_trimmed = cur.trim();
				if let Some((_, sc, inner_open_end)) = parse_open_tag(cur_trimmed, "blockquote")
					&& !sc
					&& find_close_tag(&cur_trimmed[inner_open_end..], "blockquote").is_none()
				{
					nest += 1;
					inner_lines.push(cur);
					next_idx += 1;
					continue;
				}
				if let Some((close_start, _)) = find_close_tag(cur, "blockquote") {
					nest -= 1;
					if nest == 0 {
						let before = cur[..close_start].trim_end();
						if !before.is_empty() {
							inner_lines.push(before);
						}
						next_idx += 1;
						break;
					}
				}
				inner_lines.push(cur);
				next_idx += 1;
			}
		}

		let rendered = if depth < MAX_DEPTH {
			let saved = std::mem::take(&mut self.out);
			self.convert_blocks(&inner_lines, depth + 1);
			std::mem::replace(&mut self.out, saved)
		} else {
			inner_lines.join("\n")
		};

		let trimmed_rendered = rendered.trim();
		if !trimmed_rendered.is_empty() {
			ensure_blank_line(&mut self.out);
			for qline in trimmed_rendered.lines() {
				if qline.is_empty() {
					self.out.push_str(">\n");
				} else {
					self.out.push_str("> ");
					self.out.push_str(qline);
					self.out.push('\n');
				}
			}
		}
		Some(next_idx)
	}

	/// Tries to parse a multi-line `<nowiki>...</nowiki>` block starting at
	/// `lines[start]`. Single-line `<nowiki>` is handled inline.
	fn try_block_nowiki(&mut self, lines: &[&str], start: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		let (_, self_closing, open_end) = parse_open_tag(trimmed, "nowiki")?;
		if self_closing {
			return Some(start + 1);
		}
		let after_open = &trimmed[open_end..];
		if find_close_tag(after_open, "nowiki").is_some() {
			// Single-line `<nowiki>` — let paragraph/inline handle it so adjacent
			// text on the same line stays intact.
			return None;
		}
		let mut body = String::new();
		if !after_open.is_empty() {
			body.push_str(after_open);
			body.push('\n');
		}
		let mut i = start + 1;
		while i < lines.len() {
			if let Some((close_start, _)) = find_close_tag(lines[i], "nowiki") {
				body.push_str(&lines[i][..close_start]);
				i += 1;
				break;
			}
			body.push_str(lines[i]);
			body.push('\n');
			i += 1;
		}
		let clean = body.trim();
		if !clean.is_empty() {
			ensure_blank_line(&mut self.out);
			self.out.push_str(clean);
			self.out.push('\n');
		}
		Some(i)
	}

	/// Tries to parse a standalone `<math>...</math>` block starting at
	/// `lines[start]`.
	fn try_block_math(&mut self, lines: &[&str], start: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		let (_, self_closing, open_end) = parse_open_tag(trimmed, "math")?;
		if self_closing {
			return Some(start + 1);
		}
		let after_open = &trimmed[open_end..];
		if let Some((close_start, close_end)) = find_close_tag(after_open, "math") {
			if !after_open[close_end..].trim().is_empty() {
				// Inline math inside a sentence.
				return None;
			}
			let expr = after_open[..close_start].trim();
			if !expr.is_empty() {
				ensure_blank_line(&mut self.out);
				self.out.push_str("$$\n");
				self.out.push_str(expr);
				self.out.push_str("\n$$\n");
			}
			return Some(start + 1);
		}
		let mut body = String::new();
		if !after_open.trim().is_empty() {
			body.push_str(after_open.trim());
			body.push('\n');
		}
		let mut i = start + 1;
		while i < lines.len() {
			if let Some((close_start, _)) = find_close_tag(lines[i], "math") {
				let before = lines[i][..close_start].trim();
				if !before.is_empty() {
					body.push_str(before);
					body.push('\n');
				}
				i += 1;
				break;
			}
			body.push_str(lines[i]);
			body.push('\n');
			i += 1;
		}
		let expr = body.trim();
		if !expr.is_empty() {
			ensure_blank_line(&mut self.out);
			self.out.push_str("$$\n");
			self.out.push_str(expr);
			self.out.push_str("\n$$\n");
		}
		Some(i)
	}

	/// Tries to parse `<references/>` or `<references>...</references>`.
	fn try_block_references(&mut self, lines: &[&str], start: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		let (_, self_closing, open_end) = parse_open_tag(trimmed, "references")?;
		if self_closing || find_close_tag(&trimmed[open_end..], "references").is_some() {
			self.flush_refs();
			return Some(start + 1);
		}
		let mut i = start + 1;
		while i < lines.len() {
			if find_close_tag(lines[i], "references").is_some() {
				i += 1;
				break;
			}
			i += 1;
		}
		self.flush_refs();
		Some(i)
	}

	/// Tries to parse a `<gallery>...</gallery>` block into a bullet list of
	/// images.
	fn try_block_gallery(&mut self, lines: &[&str], start: usize, depth: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		let (_, self_closing, open_end) = parse_open_tag(trimmed, "gallery")?;
		if self_closing {
			return Some(start + 1);
		}
		let mut items: Vec<String> = Vec::new();
		let after_open = &trimmed[open_end..];
		let mut i = start + 1;
		if let Some((close_start, _)) = find_close_tag(after_open, "gallery") {
			let entry = after_open[..close_start].trim();
			if !entry.is_empty() {
				items.push(entry.to_owned());
			}
		} else {
			while i < lines.len() {
				if let Some((close_start, _)) = find_close_tag(lines[i], "gallery") {
					let before = lines[i][..close_start].trim();
					if !before.is_empty() {
						items.push(before.to_owned());
					}
					i += 1;
					break;
				}
				let entry = lines[i].trim();
				if !entry.is_empty() {
					items.push(entry.to_owned());
				}
				i += 1;
			}
		}
		if !items.is_empty() {
			ensure_blank_line(&mut self.out);
			for item in items {
				let rendered = self.render_file_link(&item, depth);
				if !rendered.is_empty() {
					self.out.push_str("- ");
					self.out.push_str(&rendered);
					self.out.push('\n');
				}
			}
		}
		Some(i)
	}

	/// Tries to parse a block-level `{{...}}` template (single-line or
	/// multi-line).
	fn try_block_template(&mut self, lines: &[&str], start: usize, depth: usize) -> Option<usize> {
		let trimmed = lines[start].trim();
		if !trimmed.starts_with("{{") {
			return None;
		}
		// Single-line full-line template.
		if let Some(close_end) = find_matching_braces(trimmed) {
			if close_end != trimmed.len() {
				return None;
			}
			let inner = &trimmed[2..close_end - 2];
			self.emit_block_template(inner, depth);
			return Some(start + 1);
		}
		// Multi-line template: only consume if a balanced `}}` exists ahead.
		let mut combined = String::from(trimmed);
		let mut brace_depth = count_brace_delta(trimmed);
		if brace_depth <= 0 {
			return None;
		}
		let mut i = start + 1;
		while i < lines.len() && brace_depth > 0 {
			combined.push('\n');
			combined.push_str(lines[i]);
			brace_depth += count_brace_delta(lines[i]);
			i += 1;
		}
		if brace_depth > 0 {
			// Unclosed multi-line template: do not swallow the rest of the file.
			return None;
		}
		let close_end = find_matching_braces(&combined)?;
		let inner = &combined[2..close_end - 2];
		self.emit_block_template(inner, depth);
		let trailing = combined[close_end..].trim();
		if !trailing.is_empty() {
			let conv = self.convert_inline(trailing, depth, false);
			let clean = conv.trim();
			if !clean.is_empty() {
				ensure_blank_line(&mut self.out);
				self.out.push_str(clean);
				self.out.push('\n');
			}
		}
		Some(i)
	}

	/// Renders a block-level template (`{{reflist}}`, callouts, quotes,
	/// hatnotes, or inline fallback).
	fn emit_block_template(&mut self, inner: &str, depth: usize) {
		let parts = split_top_level_pipes(inner);
		let Some(raw_name) = parts.first() else {
			return;
		};
		let name = normalize_template_name(raw_name);
		let params = &parts[1..];

		match name.as_str() {
			"reflist" | "references" => {
				self.flush_refs();
				return;
			},
			"note" | "tip" | "warning" | "important" | "caution" => {
				if let Some(text) = template_body_param(params) {
					let converted = self.convert_inline(text, depth + 1, false);
					let clean = converted.trim();
					if !clean.is_empty() {
						let tag = name.to_ascii_uppercase();
						ensure_blank_line(&mut self.out);
						let _ = writeln!(self.out, "> [!{tag}]");
						for qline in clean.lines() {
							if qline.is_empty() {
								self.out.push_str(">\n");
							} else {
								self.out.push_str("> ");
								self.out.push_str(qline);
								self.out.push('\n');
							}
						}
					}
				}
				return;
			},
			"quote" | "blockquote" | "cquote" => {
				if let Some(text) = template_named_or_pos(params, &["text", "quote", "1"], 0) {
					let converted = self.convert_inline(text, depth + 1, false);
					let clean = converted.trim();
					if !clean.is_empty() {
						ensure_blank_line(&mut self.out);
						for qline in clean.lines() {
							if qline.is_empty() {
								self.out.push_str(">\n");
							} else {
								self.out.push_str("> ");
								self.out.push_str(qline);
								self.out.push('\n');
							}
						}
						if let Some(author) =
							template_named_or_pos(params, &["author", "sign", "by", "2"], 1)
						{
							let attr = self.convert_inline(author, depth + 1, false);
							let attr = attr.trim();
							if !attr.is_empty() {
								let _ = writeln!(self.out, ">\n> — {attr}");
							}
						}
					}
				}
				return;
			},
			_ => {},
		}

		let inline = self.convert_template(inner, depth + 1, false);
		let clean = inline.trim();
		if !clean.is_empty() {
			ensure_blank_line(&mut self.out);
			self.out.push_str(clean);
			self.out.push('\n');
		}
	}

	/// Converts a leading-space preformatted block starting at `lines[start]`.
	fn convert_pre_block(&mut self, lines: &[&str], start: usize) -> usize {
		let mut i = start;
		let mut pre_lines: Vec<&str> = Vec::new();
		while i < lines.len() && lines[i].starts_with(' ') {
			pre_lines.push(&lines[i][1..]);
			i += 1;
		}
		while pre_lines.last().is_some_and(|l| l.trim().is_empty()) {
			pre_lines.pop();
		}
		if !pre_lines.is_empty() {
			let body = pre_lines.join("\n");
			emit_code_block(&mut self.out, "", &body);
		}
		i
	}

	// ── MediaWiki tables ─────────────────────────────────────────────────────

	/// Converts a `{| ... |}` `MediaWiki` table into a GFM Markdown table.
	fn convert_table(&mut self, lines: &[&str], start: usize, depth: usize) -> usize {
		let mut caption: Option<String> = None;
		let mut rows: Vec<TableRow> = Vec::new();
		let mut current = TableRow::default();
		let mut table_depth = 1usize;
		let mut i = start + 1;

		while i < lines.len() {
			let raw = lines[i];
			let trimmed = raw.trim();

			if trimmed.starts_with("{|") {
				table_depth += 1;
				i += 1;
				continue;
			}
			if trimmed.starts_with("|}") {
				table_depth -= 1;
				i += 1;
				if table_depth == 0 {
					break;
				}
				continue;
			}
			// Ignore nested table internals to keep the outer GFM table intact.
			if table_depth > 1 {
				i += 1;
				continue;
			}

			if let Some(rest) = trimmed.strip_prefix("|+") {
				let (cap_text, _) = strip_cell_attrs(rest);
				let converted = self.convert_inline(cap_text.trim(), depth, true);
				let clean = converted.trim();
				if !clean.is_empty() {
					caption = Some(clean.to_owned());
				}
			} else if trimmed.starts_with("|-") {
				if !current.cells.is_empty() {
					rows.push(std::mem::take(&mut current));
				}
			} else if let Some(rest) = trimmed.strip_prefix('!') {
				for raw_cell in split_table_cells(rest, true) {
					let (content, align) = strip_cell_attrs(raw_cell);
					if current.cells.len() < MAX_TABLE_COLS {
						current.cells.push(TableCell {
							raw: content.trim().to_owned(),
							is_header: true,
							align,
						});
					}
				}
			} else if let Some(rest) = trimmed.strip_prefix('|') {
				for raw_cell in split_table_cells(rest, false) {
					let (content, align) = strip_cell_attrs(raw_cell);
					if current.cells.len() < MAX_TABLE_COLS {
						current.cells.push(TableCell {
							raw: content.trim().to_owned(),
							is_header: false,
							align,
						});
					}
				}
			} else if !trimmed.is_empty()
				&& let Some(last) = current.cells.last_mut()
			{
				if !last.raw.is_empty() {
					last.raw.push(' ');
				}
				last.raw.push_str(trimmed);
			}

			i += 1;
		}

		if !current.cells.is_empty() {
			rows.push(current);
		}

		if let Some(cap) = caption {
			ensure_blank_line(&mut self.out);
			let _ = writeln!(self.out, "**{cap}**");
		}

		let col_count = rows
			.iter()
			.map(|r| r.cells.len())
			.max()
			.unwrap_or(0)
			.min(MAX_TABLE_COLS);
		if col_count == 0 {
			return i;
		}

		// Determine column alignments from the first aligned cell in each column.
		let mut aligns = vec![TableAlign::Left; col_count];
		for row in &rows {
			for (col, cell) in row.cells.iter().enumerate().take(col_count) {
				if aligns[col] == TableAlign::Left
					&& let Some(a) = cell.align
				{
					aligns[col] = a;
				}
			}
		}

		let first_is_header = rows
			.first()
			.is_some_and(|r| !r.cells.is_empty() && r.cells.iter().all(|c| c.is_header));

		ensure_blank_line(&mut self.out);

		// Header row.
		let body_start = if first_is_header {
			self.emit_table_row(&rows[0].cells, col_count, depth, false);
			1
		} else {
			self.out.push('|');
			for _ in 0..col_count {
				self.out.push_str("  |");
			}
			self.out.push('\n');
			0
		};

		// Delimiter row.
		self.out.push('|');
		for align in &aligns {
			self.out.push(' ');
			self.out.push_str(align.delimiter());
			self.out.push_str(" |");
		}
		self.out.push('\n');

		// Body rows.
		for row in &rows[body_start..] {
			self.emit_table_row(&row.cells, col_count, depth, true);
		}

		i
	}

	/// Emits one GFM table row padded to `col_count` columns.
	fn emit_table_row(
		&mut self,
		cells: &[TableCell],
		col_count: usize,
		depth: usize,
		bold_headers: bool,
	) {
		self.out.push('|');
		for col in 0..col_count {
			self.out.push(' ');
			if let Some(cell) = cells.get(col) {
				let converted = self.convert_inline(&cell.raw, depth, true);
				let clean = escape_table_cell(converted.trim());
				if bold_headers && cell.is_header && !clean.is_empty() {
					let _ = write!(self.out, "**{clean}**");
				} else {
					self.out.push_str(&clean);
				}
			}
			self.out.push_str(" |");
		}
		self.out.push('\n');
	}

	// ── MediaWiki lists ──────────────────────────────────────────────────────

	/// Converts a contiguous run of `*`, `#`, `;`, and `:` list lines with
	/// proper CommonMark nesting.
	fn convert_list_block(&mut self, lines: &[&str], start: usize, depth: usize) -> usize {
		ensure_blank_line(&mut self.out);
		let mut stack: Vec<ListLevel> = Vec::new();
		let mut i = start;

		while i < lines.len() && is_list_line(lines[i]) {
			let line = lines[i];
			let prefix_len = line
				.bytes()
				.take_while(|&b| is_list_sigil(b))
				.count()
				.min(MAX_DEPTH);
			let prefix = &line.as_bytes()[..prefix_len];
			let rest = line[prefix_len..].trim();
			let last_sigil = ListSigil::from_byte(prefix[prefix_len - 1]);

			match last_sigil {
				Some(ListSigil::Term) => {
					let base = &prefix[..prefix_len - 1];
					let indent = sync_list_parent(&mut stack, base);

					// Case 1: Inline `; Term : Definition`.
					if let Some((term_raw, def_raw)) = split_inline_def(rest) {
						let term = self.convert_inline(term_raw.trim(), depth, false);
						let def = self.convert_inline(def_raw.trim(), depth, false);
						push_spaces(&mut self.out, indent);
						let _ = writeln!(self.out, "- **{}**: {}", term.trim(), def.trim());
						i += 1;
						continue;
					}

					let term = self.convert_inline(rest, depth, false);
					let term = term.trim();

					// Case 2: Single `; Term` followed immediately by one matching
					// `: Definition` (with no additional sibling/nested `:` lines).
					if let Some(def_raw) = single_following_def(lines, i, base) {
						let def = self.convert_inline(def_raw, depth, false);
						push_spaces(&mut self.out, indent);
						let _ = writeln!(self.out, "- **{term}**: {}", def.trim());
						i += 2;
						continue;
					}

					// Case 3: Multi-definition or nested definition term.
					stack.push(ListLevel { sigil: ListSigil::Term, counter: 0, indent, width: 2 });
					push_spaces(&mut self.out, indent);
					let _ = writeln!(self.out, "- **{term}**");
					i += 1;
				},
				Some(ListSigil::Def) => {
					// Check if this `:` is a definition under an active `;` term.
					let term_idx = stack.iter().position(|lvl| lvl.sigil == ListSigil::Term);
					if let Some(tidx) = term_idx
						&& prefix_len > tidx
						&& prefix[..tidx]
							.iter()
							.enumerate()
							.all(|(k, &b)| ListSigil::from_byte(b) == Some(stack[k].sigil))
					{
						// Each `:` at or after `tidx` nests one level deeper under
						// the term.
						let target_depth = prefix_len;
						stack.truncate(target_depth + 1);
						while stack.len() <= target_depth {
							let parent_end = stack.last().map_or(0, |l| l.indent + l.width);
							stack.push(ListLevel {
								sigil:   ListSigil::Def,
								counter: 0,
								indent:  parent_end,
								width:   2,
							});
						}
						let indent = stack[target_depth].indent;
						let body = self.convert_inline(rest, depth, false);
						push_spaces(&mut self.out, indent);
						let _ = writeln!(self.out, "- {}", body.trim());
						i += 1;
						continue;
					}

					// Check if `:` is a continuation under a bullet/ordered item
					// (e.g. `*: text`).
					let base = &prefix[..prefix_len - 1];
					if !base.is_empty() && base.iter().all(|&b| b != b':') {
						let indent = sync_list_parent(&mut stack, base);
						let body = self.convert_inline(rest, depth, false);
						let clean = body.trim();
						if !clean.is_empty() {
							push_spaces(&mut self.out, indent);
							self.out.push_str(clean);
							self.out.push('\n');
						}
						i += 1;
						continue;
					}

					// Standalone `:` / `::` talk-page indentation -> blockquote.
					stack.clear();
					let body = self.convert_inline(rest, depth, false);
					let clean = body.trim();
					for k in 0..prefix_len {
						if k > 0 {
							self.out.push(' ');
						}
						self.out.push('>');
					}
					if !clean.is_empty() {
						self.out.push(' ');
						self.out.push_str(clean);
					}
					self.out.push('\n');
					i += 1;
				},
				Some(sigil @ (ListSigil::Bullet | ListSigil::Ordered)) => {
					let (indent, marker) = advance_list_stack(&mut stack, prefix, sigil);
					let body = self.convert_inline(rest, depth, false);
					push_spaces(&mut self.out, indent);
					self.out.push_str(&marker);
					self.out.push_str(body.trim());
					self.out.push('\n');
					i += 1;
				},
				None => {
					i += 1;
				},
			}
		}

		i
	}

	// ── Inline conversion ────────────────────────────────────────────────────

	/// Converts `MediaWiki` inline syntax (emphasis, links, images, templates,
	/// tags, entities) into GFM Markdown.
	fn convert_inline(&mut self, input: &str, depth: usize, in_table: bool) -> String {
		if depth >= MAX_DEPTH {
			return decode_entities_in_str(input);
		}
		let mut out = String::with_capacity(input.len());
		let bytes = input.as_bytes();
		let mut pos = 0;
		let mut emph = EmphState::new();

		while pos < bytes.len() {
			let b = bytes[pos];
			let rest = &input[pos..];

			match b {
				b'\n' => {
					emph.close_all(&mut out);
					if in_table {
						out.push(' ');
					} else {
						out.push('\n');
					}
					pos += 1;
				},
				b'\'' => {
					let run = rest.bytes().take_while(|&c| c == b'\'').count();
					if run == 1 {
						out.push('\'');
						pos += 1;
					} else {
						let line_rest = &rest[run..];
						let line_tail = line_rest.split('\n').next().unwrap_or("");
						let consumed_ws = emph.apply_quotes(run, &mut out, line_tail);
						pos += run + consumed_ws;
					}
				},
				b'[' => {
					if rest.starts_with("[[")
						&& let Some(end) = find_matching_double_brackets(rest)
					{
						let inner = &rest[2..end - 2];
						let after = &rest[end..];
						let (rendered, trail_len) =
							self.render_internal_link(inner, after, depth, in_table);
						out.push_str(&rendered);
						pos += end + trail_len;
					} else if !rest.starts_with("[[")
						&& let Some((rendered, consumed)) = self.try_external_link(rest, depth, in_table)
					{
						out.push_str(&rendered);
						pos += consumed;
					} else {
						out.push('[');
						pos += 1;
					}
				},
				b'{' => {
					if rest.starts_with("{{")
						&& let Some(end) = find_matching_braces(rest)
					{
						let inner = &rest[2..end - 2];
						let rendered = self.convert_template(inner, depth + 1, in_table);
						out.push_str(&rendered);
						pos += end;
					} else {
						out.push('{');
						pos += 1;
					}
				},
				b'<' => {
					if let Some((rendered, consumed)) = self.try_inline_tag(rest, depth, in_table) {
						out.push_str(&rendered);
						pos += consumed;
					} else {
						out.push('<');
						pos += 1;
					}
				},
				b'&' => {
					if let Some((decoded, consumed)) = decode_entity(rest) {
						out.push_str(&decoded);
						pos += consumed;
					} else {
						out.push('&');
						pos += 1;
					}
				},
				b'_' => {
					if let Some(consumed) = match_magic_word(rest) {
						pos += consumed;
					} else {
						out.push('_');
						pos += 1;
					}
				},
				_ => {
					let next = find_next_inline_trigger(&bytes[pos..]);
					let chunk_len = if next == 0 {
						rest.chars().next().map_or(1, char::len_utf8)
					} else {
						next
					};
					out.push_str(&input[pos..pos + chunk_len]);
					pos += chunk_len;
				},
			}
		}

		emph.close_all(&mut out);
		out
	}

	/// Renders an internal `[[...]]` link, image, category, or anchor, returning
	/// `(markdown, link_trail_bytes_consumed)`.
	fn render_internal_link(
		&mut self,
		inner: &str,
		after: &str,
		depth: usize,
		in_table: bool,
	) -> (String, usize) {
		let trimmed = inner.trim();
		if trimmed.is_empty() {
			return (String::new(), 0);
		}

		// Leading `:` forces a visible link even for `File:` / `Image:` /
		// `Category:`.
		let (forced_link, body) = match trimmed.strip_prefix(':') {
			Some(rest) => (true, rest.trim()),
			None => (false, trimmed),
		};

		if !forced_link {
			if starts_with_ignore_ascii_case(body, "file:")
				|| starts_with_ignore_ascii_case(body, "image:")
			{
				return (self.render_file_link(body, depth), 0);
			}
			if starts_with_ignore_ascii_case(body, "category:") {
				return (String::new(), 0);
			}
		}

		let (raw_target, raw_label) = match split_first_top_level_pipe(body) {
			Some((t, l)) => (t.trim(), Some(l.trim())),
			None => (body, None),
		};

		if raw_target.is_empty() {
			return (String::new(), 0);
		}

		// Consume ASCII alphabetic link trail (e.g. `[[apple]]s` -> `apples`).
		let trail_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
		let trail = &after[..trail_len];

		let base_label: String = match raw_label {
			Some("") => pipe_trick_label(raw_target).to_owned(),
			Some(l) => self.convert_inline(l, depth + 1, in_table),
			None => {
				let plain = raw_target.strip_prefix('#').unwrap_or(raw_target);
				decode_entities_in_str(plain)
			},
		};
		let mut label = base_label.trim().to_owned();
		label.push_str(trail);

		let dest = format_wiki_target(raw_target);
		let escaped_label = escape_link_label(&label);
		(format!("[{escaped_label}]({dest})"), trail_len)
	}

	/// Renders a `[[File:...]]` / `[[Image:...]]` link with alt text and
	/// caption.
	fn render_file_link(&mut self, body: &str, depth: usize) -> String {
		let parts = split_top_level_pipes(body);
		let Some(first) = parts.first() else {
			return String::new();
		};
		let first_trimmed = first.trim();
		let raw_name = strip_prefix_ignore_ascii_case(first_trimmed, "file:")
			.or_else(|| strip_prefix_ignore_ascii_case(first_trimmed, "image:"))
			.unwrap_or(first_trimmed)
			.trim();
		if raw_name.is_empty() {
			return String::new();
		}

		let mut alt_attr: Option<String> = None;
		let mut caption: Option<String> = None;

		for &param in &parts[1..] {
			let p = param.trim();
			if p.is_empty() {
				continue;
			}
			if let Some(val) = strip_prefix_ignore_ascii_case(p, "alt=") {
				let clean = decode_entities_in_str(val.trim());
				if !clean.is_empty() {
					alt_attr = Some(clean);
				}
				continue;
			}
			if is_image_option(p) {
				continue;
			}
			let rendered = self.convert_inline(p, depth + 1, true);
			let clean = rendered.trim();
			if !clean.is_empty() {
				caption = Some(clean.to_owned());
			}
		}

		let url = encode_wiki_path(raw_name);
		let alt = alt_attr
			.as_deref()
			.or(caption.as_deref())
			.unwrap_or(raw_name);
		let escaped_alt = escape_link_label(alt);

		if alt_attr.is_some()
			&& let Some(cap) = caption.as_deref()
			&& cap != alt
		{
			format!("![{escaped_alt}]({url}) *{cap}*")
		} else {
			format!("![{escaped_alt}]({url})")
		}
	}

	/// Tries to parse an external link `[https://example.com Label]` or bare
	/// `[https://example.com]`.
	fn try_external_link(
		&mut self,
		rest: &str,
		depth: usize,
		in_table: bool,
	) -> Option<(String, usize)> {
		let inner_start = rest.strip_prefix('[')?;
		if !has_external_scheme(inner_start) {
			return None;
		}
		let close_rel = find_external_link_close(inner_start)?;
		let content = inner_start[..close_rel].trim();
		let consumed = 1 + close_rel + 1;

		let split_at = content.find(|c: char| c.is_ascii_whitespace());
		match split_at {
			Some(ws) => {
				let url = &content[..ws];
				let raw_label = content[ws..].trim();
				if raw_label.is_empty() {
					Some((format!("[{url}]({url})"), consumed))
				} else {
					let label = self.convert_inline(raw_label, depth + 1, in_table);
					let escaped = escape_link_label(label.trim());
					Some((format!("[{escaped}]({url})"), consumed))
				}
			},
			None => Some((format!("[{content}]({content})"), consumed)),
		}
	}

	/// Tries to parse an inline HTML / `MediaWiki` tag at the start of `rest`.
	fn try_inline_tag(
		&mut self,
		rest: &str,
		depth: usize,
		in_table: bool,
	) -> Option<(String, usize)> {
		// `<nowiki>...</nowiki>`
		if let Some((_, self_closing, open_end)) = parse_open_tag(rest, "nowiki") {
			if self_closing {
				return Some((String::new(), open_end));
			}
			return Some(match find_close_tag(&rest[open_end..], "nowiki") {
				Some((cs, ce)) => (rest[open_end..open_end + cs].to_owned(), open_end + ce),
				None => (rest[open_end..].to_owned(), rest.len()),
			});
		}

		// `<code>...</code>` and `<tt>...</tt>`
		for tag in ["code", "tt"] {
			if let Some((_, self_closing, open_end)) = parse_open_tag(rest, tag) {
				if self_closing {
					return Some((String::new(), open_end));
				}
				let (raw, total) = match find_close_tag(&rest[open_end..], tag) {
					Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
					None => (&rest[open_end..], rest.len()),
				};
				let decoded = decode_entities_in_str(raw);
				let mut span = String::new();
				push_code_span(&mut span, &decoded);
				return Some((span, total));
			}
		}

		// Inline `<syntaxhighlight>`, `<source>`, `<pre>`.
		for tag in ["syntaxhighlight", "source", "pre"] {
			if let Some((_, self_closing, open_end)) = parse_open_tag(rest, tag) {
				if self_closing {
					return Some((String::new(), open_end));
				}
				let (raw, total) = match find_close_tag(&rest[open_end..], tag) {
					Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
					None => (&rest[open_end..], rest.len()),
				};
				let mut span = String::new();
				push_code_span(&mut span, raw.trim());
				return Some((span, total));
			}
		}

		// `<s>...</s>`, `<del>...</del>`, `<strike>...</strike>`
		for tag in ["s", "del", "strike"] {
			if let Some((_, self_closing, open_end)) = parse_open_tag(rest, tag) {
				if self_closing {
					return Some((String::new(), open_end));
				}
				let (raw, total) = match find_close_tag(&rest[open_end..], tag) {
					Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
					None => (&rest[open_end..], rest.len()),
				};
				let inner = self.convert_inline(raw, depth + 1, in_table);
				let clean = inner.trim();
				let out = if clean.is_empty() {
					String::new()
				} else {
					format!("~~{clean}~~")
				};
				return Some((out, total));
			}
		}

		// `<b>...</b>` and `<strong>...</strong>`
		for tag in ["b", "strong"] {
			if let Some((_, self_closing, open_end)) = parse_open_tag(rest, tag) {
				if self_closing {
					return Some((String::new(), open_end));
				}
				let (raw, total) = match find_close_tag(&rest[open_end..], tag) {
					Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
					None => (&rest[open_end..], rest.len()),
				};
				let inner = self.convert_inline(raw, depth + 1, in_table);
				let clean = inner.trim();
				let out = if clean.is_empty() {
					String::new()
				} else {
					format!("**{clean}**")
				};
				return Some((out, total));
			}
		}

		// `<i>...</i>` and `<em>...</em>`
		for tag in ["i", "em"] {
			if let Some((_, self_closing, open_end)) = parse_open_tag(rest, tag) {
				if self_closing {
					return Some((String::new(), open_end));
				}
				let (raw, total) = match find_close_tag(&rest[open_end..], tag) {
					Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
					None => (&rest[open_end..], rest.len()),
				};
				let inner = self.convert_inline(raw, depth + 1, in_table);
				let clean = inner.trim();
				let out = if clean.is_empty() {
					String::new()
				} else {
					format!("*{clean}*")
				};
				return Some((out, total));
			}
		}

		// `<ref ...>...</ref>` and `<ref .../>`
		if let Some((attrs, self_closing, open_end)) = parse_open_tag(rest, "ref") {
			let name = extract_attr(attrs, "name");
			if self_closing {
				let marker = self
					.register_ref(name.as_deref(), None, depth)
					.map_or_else(String::new, |n| format!("[{n}]"));
				return Some((marker, open_end));
			}
			let (raw, total) = match find_close_tag(&rest[open_end..], "ref") {
				Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
				None => (&rest[open_end..], rest.len()),
			};
			let marker = self
				.register_ref(name.as_deref(), Some(raw), depth)
				.map_or_else(String::new, |n| format!("[{n}]"));
			return Some((marker, total));
		}

		// `<math>...</math>`
		if let Some((_, self_closing, open_end)) = parse_open_tag(rest, "math") {
			if self_closing {
				return Some((String::new(), open_end));
			}
			let (raw, total) = match find_close_tag(&rest[open_end..], "math") {
				Some((cs, ce)) => (&rest[open_end..open_end + cs], open_end + ce),
				None => (&rest[open_end..], rest.len()),
			};
			let expr = raw.trim();
			let out = if expr.is_empty() {
				String::new()
			} else {
				format!("${expr}$")
			};
			return Some((out, total));
		}

		// `<br>` / `<br/>` / `<br />`
		if let Some((_, _, open_end)) = parse_open_tag(rest, "br") {
			let br = if in_table { " " } else { "  \n" };
			return Some((br.to_owned(), open_end));
		}

		// Inline `<references/>`
		if let Some((_, self_closing, open_end)) = parse_open_tag(rest, "references") {
			if self_closing {
				return Some((String::new(), open_end));
			}
			let total = find_close_tag(&rest[open_end..], "references")
				.map_or(open_end, |(_, ce)| open_end + ce);
			return Some((String::new(), total));
		}

		// Benign wrapper tags: unwrap and convert inner text.
		for tag in [
			"span",
			"small",
			"big",
			"u",
			"ins",
			"sub",
			"sup",
			"abbr",
			"font",
			"center",
			"div",
			"noinclude",
			"includeonly",
			"onlyinclude",
		] {
			if let Some((_, self_closing, open_end)) = parse_open_tag(rest, tag) {
				if self_closing {
					return Some((String::new(), open_end));
				}
				return Some(match find_close_tag(&rest[open_end..], tag) {
					Some((cs, ce)) => {
						let raw_inner = &rest[open_end..open_end + cs];
						let inner = self.convert_inline(raw_inner, depth + 1, in_table);
						(inner, open_end + ce)
					},
					None => (String::new(), open_end),
				});
			}
		}

		// Strip orphan closing tags from known HTML elements so raw HTML does not
		// leak into output.
		if let Some(close_end) = match_known_orphan_close_tag(rest) {
			return Some((String::new(), close_end));
		}

		None
	}

	/// Converts a `{{template|...}}` annotation into clean Markdown text,
	/// omitting pure metadata/maintenance templates instead of dumping raw
	/// braces.
	fn convert_template(&mut self, inner: &str, depth: usize, in_table: bool) -> String {
		if depth >= MAX_DEPTH {
			return String::new();
		}
		let parts = split_top_level_pipes(inner);
		let Some(raw_name) = parts.first() else {
			return String::new();
		};
		let name = normalize_template_name(raw_name);
		let params = &parts[1..];

		match name.as_str() {
			"ndash" | "en dash" | "--" => "\u{2013}".to_owned(),
			"mdash" | "em dash" => "\u{2014}".to_owned(),
			"!" => "|".to_owned(),
			"=" => "=".to_owned(),
			"nbsp" | "spaces" => "\u{00a0}".to_owned(),
			"code" | "mono" | "tt" | "kbd" | "var" | "samp" => {
				let Some(text) = template_body_param(params) else {
					return String::new();
				};
				let decoded = decode_entities_in_str(text.trim());
				let mut span = String::new();
				push_code_span(&mut span, &decoded);
				span
			},
			"nowrap" | "small" | "big" | "nobr" => {
				let Some(text) = template_body_param(params) else {
					return String::new();
				};
				self.convert_inline(text.trim(), depth + 1, in_table)
			},
			"lang" | "transl" => {
				let Some(text) = template_named_or_pos(params, &["text", "2"], 1) else {
					return String::new();
				};
				let rendered = self.convert_inline(text.trim(), depth + 1, in_table);
				let clean = rendered.trim();
				if clean.is_empty() {
					String::new()
				} else {
					format!("*{clean}*")
				}
			},
			"main" | "see also" | "further" => {
				let targets: Vec<String> = params
					.iter()
					.filter_map(|p| {
						let p = p.trim();
						if p.is_empty() || p.contains('=') {
							return None;
						}
						let dest = format_wiki_target(p);
						let label = escape_link_label(p);
						Some(format!("[{label}]({dest})"))
					})
					.collect();
				if targets.is_empty() {
					return String::new();
				}
				let prefix = match name.as_str() {
					"main" => "Main article",
					"see also" => "See also",
					_ => "Further information",
				};
				format!("*{prefix}: {}*", targets.join(", "))
			},
			"note" | "tip" | "warning" | "important" | "caution" => {
				let Some(text) = template_body_param(params) else {
					return String::new();
				};
				let rendered = self.convert_inline(text.trim(), depth + 1, in_table);
				let clean = rendered.trim();
				if clean.is_empty() {
					return String::new();
				}
				let label = match name.as_str() {
					"tip" => "Tip",
					"warning" => "Warning",
					"important" => "Important",
					"caution" => "Caution",
					_ => "Note",
				};
				format!("**{label}:** {clean}")
			},
			"quote" | "blockquote" | "cquote" => {
				let Some(text) = template_named_or_pos(params, &["text", "quote", "1"], 0) else {
					return String::new();
				};
				let rendered = self.convert_inline(text.trim(), depth + 1, in_table);
				let clean = rendered.trim();
				if clean.is_empty() {
					String::new()
				} else {
					format!("\"{clean}\"")
				}
			},
			n if n == "citation" || n.starts_with("cite ") => {
				self.render_cite_template(params, depth, in_table)
			},
			_ => String::new(),
		}
	}

	/// Formats a `{{cite web|...}}` / `{{citation|...}}` template cleanly.
	fn render_cite_template(&mut self, params: &[&str], depth: usize, in_table: bool) -> String {
		let title = template_named(params, &["title", "chapter"]);
		let url = template_named(params, &["url"]);
		let author = template_named(params, &["author", "last", "last1"]);
		let date = template_named(params, &["date", "year"]);

		let mut out = String::new();
		if let Some(a) = author {
			let rendered = self.convert_inline(a, depth + 1, in_table);
			let clean = rendered.trim();
			if !clean.is_empty() {
				out.push_str(clean);
			}
		}
		if let Some(t) = title {
			let rendered = self.convert_inline(t, depth + 1, in_table);
			let clean = rendered.trim();
			if !clean.is_empty() {
				if !out.is_empty() {
					out.push_str(", ");
				}
				if let Some(u) = url {
					let escaped = escape_link_label(clean);
					let _ = write!(out, "[{escaped}]({u})");
				} else {
					let _ = write!(out, "*{clean}*");
				}
			}
		} else if let Some(u) = url {
			if !out.is_empty() {
				out.push_str(", ");
			}
			let _ = write!(out, "[{u}]({u})");
		}
		if let Some(d) = date {
			let clean = decode_entities_in_str(d.trim());
			if !clean.is_empty() {
				if out.is_empty() {
					out.push_str(&clean);
				} else {
					let _ = write!(out, " ({clean})");
				}
			}
		}
		out
	}
}

// ── Apostrophe emphasis state machine ────────────────────────────────────────

/// Active apostrophe emphasis marker kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmphKind {
	/// `'''` -> `**`.
	Bold,
	/// `''` -> `*`.
	Italic,
}

impl EmphKind {
	/// Markdown emphasis delimiter for this kind.
	const fn marker(self) -> &'static str {
		match self {
			Self::Bold => "**",
			Self::Italic => "*",
		}
	}
}

/// One open emphasis span tracked in [`EmphState`].
#[derive(Clone, Copy, Debug)]
struct EmphEntry {
	/// Bold or italic.
	kind:      EmphKind,
	/// Output byte length right before the opening marker was pushed.
	start_len: usize,
	/// Output byte length right after the opening marker was pushed.
	open_len:  usize,
}

/// Two-level emphasis stack implementing `MediaWiki` `''` / `'''` / `'''''`
/// toggling with clean CommonMark nesting.
struct EmphState {
	/// Active open entries (at most 2: one bold, one italic).
	stack: [Option<EmphEntry>; 2],
	/// Number of active entries (`0..=2`).
	len:   usize,
}

impl EmphState {
	/// Creates an empty emphasis stack.
	const fn new() -> Self {
		Self { stack: [None, None], len: 0 }
	}

	/// Returns whether `kind` is currently open.
	fn has(&self, kind: EmphKind) -> bool {
		self.stack[..self.len]
			.iter()
			.any(|e| e.is_some_and(|x| x.kind == kind))
	}

	/// Pushes a new open emphasis entry and writes its Markdown marker to `out`.
	fn open(&mut self, kind: EmphKind, out: &mut String) {
		if self.len >= 2 {
			return;
		}
		let start_len = out.len();
		out.push_str(kind.marker());
		let open_len = out.len();
		self.stack[self.len] = Some(EmphEntry { kind, start_len, open_len });
		self.len += 1;
	}

	/// Closes the top emphasis entry, hoisting trailing horizontal whitespace
	/// outside the closing marker for CommonMark compliance and removing empty
	/// spans.
	fn close_top(&mut self, out: &mut String) {
		if self.len == 0 {
			return;
		}
		self.len -= 1;
		let Some(entry) = self.stack[self.len].take() else {
			return;
		};
		if out.len() <= entry.open_len {
			out.truncate(entry.start_len);
			return;
		}
		let trailing_ws = out[entry.open_len..]
			.bytes()
			.rev()
			.take_while(|&b| b == b' ' || b == b'\t')
			.count();
		if trailing_ws > 0 && out.len() - trailing_ws > entry.open_len {
			let ws = out[out.len() - trailing_ws..].to_owned();
			out.truncate(out.len() - trailing_ws);
			out.push_str(entry.kind.marker());
			out.push_str(&ws);
		} else {
			out.push_str(entry.kind.marker());
		}
	}

	/// Closes any remaining open emphasis spans at end of line or input.
	fn close_all(&mut self, out: &mut String) {
		while self.len > 0 {
			self.close_top(out);
		}
	}

	/// Applies a run of `run >= 2` apostrophes and returns how many leading
	/// spaces from `line_tail` were hoisted outside an opening marker.
	fn apply_quotes(&mut self, run: usize, out: &mut String, line_tail: &str) -> usize {
		let mut count = run;
		if count == 4 {
			out.push('\'');
			count = 3;
		} else if count > 5 {
			for _ in 0..count - 5 {
				out.push('\'');
			}
			count = 5;
		}

		// When opening a new marker immediately followed by spaces, hoist those
		// spaces before the opening marker so CommonMark recognizes emphasis.
		let leading_ws = line_tail
			.bytes()
			.take_while(|&b| b == b' ' || b == b'\t')
			.count();

		match count {
			2 => self.toggle_single(EmphKind::Italic, out, line_tail, leading_ws),
			3 => self.toggle_single(EmphKind::Bold, out, line_tail, leading_ws),
			5 => {
				if self.len == 0 {
					let hoisted = hoist_leading_ws(out, line_tail, leading_ws);
					let (first, second) = match next_quote_run(line_tail) {
						Some(3) => (EmphKind::Italic, EmphKind::Bold),
						_ => (EmphKind::Bold, EmphKind::Italic),
					};
					self.open(first, out);
					self.open(second, out);
					hoisted
				} else if self.len == 2 {
					self.close_all(out);
					0
				} else {
					// One of bold/italic is open; close it and open the other.
					let other = match self.stack[0].map(|e| e.kind) {
						Some(EmphKind::Bold) => EmphKind::Italic,
						_ => EmphKind::Bold,
					};
					self.close_top(out);
					let hoisted = hoist_leading_ws(out, line_tail, leading_ws);
					self.open(other, out);
					hoisted
				}
			},
			_ => 0,
		}
	}

	/// Toggles a single emphasis kind (`Bold` or `Italic`), maintaining proper
	/// nesting when the toggled kind is beneath the other on the stack.
	fn toggle_single(
		&mut self,
		kind: EmphKind,
		out: &mut String,
		line_tail: &str,
		leading_ws: usize,
	) -> usize {
		if !self.has(kind) {
			let hoisted = hoist_leading_ws(out, line_tail, leading_ws);
			self.open(kind, out);
			return hoisted;
		}
		if self.len > 0 && self.stack[self.len - 1].is_some_and(|e| e.kind == kind) {
			self.close_top(out);
			return 0;
		}
		// Target kind is below the other kind: close top, close target, reopen
		// top.
		let other = match kind {
			EmphKind::Bold => EmphKind::Italic,
			EmphKind::Italic => EmphKind::Bold,
		};
		self.close_top(out);
		self.close_top(out);
		let hoisted = hoist_leading_ws(out, line_tail, leading_ws);
		self.open(other, out);
		hoisted
	}
}

/// Copies leading horizontal whitespace before an opening emphasis delimiter
/// (only when non-whitespace content follows on the line).
fn hoist_leading_ws(out: &mut String, line_tail: &str, leading_ws: usize) -> usize {
	if leading_ws > 0 && leading_ws < line_tail.len() {
		out.push_str(&line_tail[..leading_ws]);
		leading_ws
	} else {
		0
	}
}

/// Peeks ahead on the current line to find the length (`2`, `3`, or `5`) of the
/// next apostrophe run, helping `'''''` choose the cleanest nesting order.
fn next_quote_run(line_tail: &str) -> Option<usize> {
	let bytes = line_tail.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'\'' {
			let run = bytes[i..].iter().take_while(|&&b| b == b'\'').count();
			if run >= 2 {
				return Some(if run == 4 { 3 } else { run.min(5) });
			}
			i += run;
		} else {
			i += 1;
		}
	}
	None
}

// ── List helpers ─────────────────────────────────────────────────────────────

/// `MediaWiki` list line sigil.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListSigil {
	/// `*` unordered bullet.
	Bullet,
	/// `#` ordered number.
	Ordered,
	/// `;` definition term.
	Term,
	/// `:` definition body or indentation.
	Def,
}

impl ListSigil {
	/// Parses a `MediaWiki` list sigil byte.
	const fn from_byte(b: u8) -> Option<Self> {
		match b {
			b'*' => Some(Self::Bullet),
			b'#' => Some(Self::Ordered),
			b';' => Some(Self::Term),
			b':' => Some(Self::Def),
			_ => None,
		}
	}

	/// Default indentation width of this sigil's Markdown marker.
	const fn default_width(self) -> usize {
		match self {
			Self::Ordered => 3,
			Self::Bullet | Self::Term | Self::Def => 2,
		}
	}
}

/// Active nesting entry for `MediaWiki` lists.
#[derive(Clone, Copy, Debug)]
struct ListLevel {
	/// Sigil at this depth.
	sigil:   ListSigil,
	/// Current 1-based item counter (used for `Ordered`).
	counter: usize,
	/// Leading space count before this level's marker.
	indent:  usize,
	/// Marker width in columns (`- ` = 2, `1. ` = 3, `10. ` = 4).
	width:   usize,
}

/// Returns whether `b` is a `MediaWiki` list prefix sigil.
const fn is_list_sigil(b: u8) -> bool {
	matches!(b, b'*' | b'#' | b';' | b':')
}

/// Returns whether `line` begins a `MediaWiki` list item.
fn is_list_line(line: &str) -> bool {
	line.as_bytes().first().copied().is_some_and(is_list_sigil)
}

/// Synchronizes `stack` to match ancestor `base` sigils and returns the
/// indentation column for a child item directly beneath `base`.
fn sync_list_parent(stack: &mut Vec<ListLevel>, base: &[u8]) -> usize {
	let mut common = 0;
	while common < stack.len()
		&& common < base.len()
		&& ListSigil::from_byte(base[common]) == Some(stack[common].sigil)
	{
		common += 1;
	}
	stack.truncate(common);
	for &b in &base[common..] {
		let Some(sigil) = ListSigil::from_byte(b) else {
			break;
		};
		let indent = stack.last().map_or(0, |l| l.indent + l.width);
		stack.push(ListLevel { sigil, counter: 0, indent, width: sigil.default_width() });
	}
	stack.last().map_or(0, |l| l.indent + l.width)
}

/// Advances `stack` for an unordered (`*`) or ordered (`#`) item at `prefix`,
/// returning `(indent_spaces, marker_string)`.
fn advance_list_stack(
	stack: &mut Vec<ListLevel>,
	prefix: &[u8],
	sigil: ListSigil,
) -> (usize, String) {
	let depth = prefix.len();
	let mut common = 0;
	while common < stack.len()
		&& common < depth
		&& ListSigil::from_byte(prefix[common]) == Some(stack[common].sigil)
	{
		common += 1;
	}

	if common == depth {
		// Continuing the exact same list level.
		stack.truncate(depth);
		let top = &mut stack[depth - 1];
		if sigil == ListSigil::Ordered {
			top.counter += 1;
			let marker = format!("{}. ", top.counter);
			top.width = marker.len();
			return (top.indent, marker);
		}
		top.width = 2;
		return (top.indent, "- ".to_owned());
	}

	// Truncate divergent tail and push missing ancestor levels.
	stack.truncate(common);
	for &b in &prefix[common..depth - 1] {
		let anc = ListSigil::from_byte(b).unwrap_or(ListSigil::Bullet);
		let indent = stack.last().map_or(0, |l| l.indent + l.width);
		stack.push(ListLevel { sigil: anc, counter: 0, indent, width: anc.default_width() });
	}

	let indent = stack.last().map_or(0, |l| l.indent + l.width);
	if sigil == ListSigil::Ordered {
		stack.push(ListLevel { sigil, counter: 1, indent, width: 3 });
		(indent, "1. ".to_owned())
	} else {
		stack.push(ListLevel { sigil, counter: 0, indent, width: 2 });
		(indent, "- ".to_owned())
	}
}

/// Splits an inline definition `; Term : Definition` on the first top-level `:`
/// outside brackets, braces, tags, and URL schemes.
fn split_inline_def(text: &str) -> Option<(&str, &str)> {
	let bytes = text.as_bytes();
	let mut i = 0;
	let mut sq = 0usize;
	let mut br = 0usize;
	let mut angle = 0usize;

	while i < bytes.len() {
		let tail = &bytes[i..];
		if tail.starts_with(b"[[") {
			sq += 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"]]") && sq > 0 {
			sq -= 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"{{") {
			br += 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"}}") && br > 0 {
			br -= 1;
			i += 2;
			continue;
		}
		if bytes[i] == b'<' {
			angle += 1;
			i += 1;
			continue;
		}
		if bytes[i] == b'>' && angle > 0 {
			angle -= 1;
			i += 1;
			continue;
		}
		if bytes[i] == b':' && sq == 0 && br == 0 && angle == 0 {
			// Do not split on URL schemes like `https://` or `mailto:`.
			let before = &bytes[..i];
			let is_mailto = before.len() >= 6
				&& before[before.len() - 6..].eq_ignore_ascii_case(b"mailto")
				&& tail.get(1).is_some_and(|b| !b.is_ascii_whitespace());
			let is_url_colon = tail.starts_with(b"://") || is_mailto;
			if !is_url_colon {
				return Some((&text[..i], &text[i + 1..]));
			}
		}
		i += 1;
	}
	None
}

/// If `lines[i]` (`; Term` at `base`) is followed by exactly one `: Definition`
/// line at the same `base` (and NOT followed by another matching `:` or nested
/// `::` line), returns the definition text.
fn single_following_def<'a>(lines: &[&'a str], i: usize, base: &[u8]) -> Option<&'a str> {
	let next = lines.get(i + 1)?;
	let next_bytes = next.as_bytes();
	if next_bytes.len() <= base.len() || &next_bytes[..base.len()] != base {
		return None;
	}
	if next_bytes[base.len()] != b':' {
		return None;
	}
	// If the next line has extra list sigils (`::`, `:*`, `:#`), use nested
	// form.
	if next_bytes
		.get(base.len() + 1)
		.copied()
		.is_some_and(is_list_sigil)
	{
		return None;
	}
	// If the line after that also begins with `base + ':'`, emit multi-def form.
	if let Some(after) = lines.get(i + 2) {
		let ab = after.as_bytes();
		if ab.len() > base.len() && &ab[..base.len()] == base && ab[base.len()] == b':' {
			return None;
		}
	}
	Some(next[base.len() + 1..].trim())
}

// ── Table helpers ────────────────────────────────────────────────────────────

/// Column alignment in a GFM Markdown table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TableAlign {
	/// Left-aligned (`---`).
	#[default]
	Left,
	/// Center-aligned (`:---:`).
	Center,
	/// Right-aligned (`---:`).
	Right,
}

impl TableAlign {
	/// GFM delimiter cell for this alignment.
	const fn delimiter(self) -> &'static str {
		match self {
			Self::Left => "---",
			Self::Center => ":---:",
			Self::Right => "---:",
		}
	}
}

/// Parsed cell in a `MediaWiki` table.
struct TableCell {
	/// Raw cell text with leading cell attributes stripped.
	raw:       String,
	/// Whether this cell came from a `!` header line.
	is_header: bool,
	/// Optional horizontal alignment extracted from cell attributes.
	align:     Option<TableAlign>,
}

/// One row of a `MediaWiki` table.
#[derive(Default)]
struct TableRow {
	/// Cells in left-to-right order.
	cells: Vec<TableCell>,
}

/// Returns whether the previous non-space byte before `idx` is `=`.
const fn preceded_by_eq(bytes: &[u8], idx: usize) -> bool {
	let mut j = idx;
	while j > 0 {
		j -= 1;
		let b = bytes[j];
		if b == b' ' || b == b'\t' {
			continue;
		}
		return b == b'=';
	}
	false
}

/// Splits an inline `MediaWiki` table line on `||` (and `!!` when `is_header`),
/// respecting `[[...]]`, `{{...}}`, `<nowiki>...</nowiki>`, and quoted strings.
fn split_table_cells(rest: &str, is_header: bool) -> Vec<&str> {
	let mut cells = Vec::new();
	let bytes = rest.as_bytes();
	let mut start = 0;
	let mut i = 0;
	let mut sq = 0usize;
	let mut br = 0usize;
	let mut quote: Option<u8> = None;

	while i < bytes.len() {
		let tail = &bytes[i..];

		if quote.is_none()
			&& bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&rest[i..])
		{
			i += skip;
			continue;
		}

		if let Some(q) = quote {
			if bytes[i] == q {
				quote = None;
			}
			i += 1;
			continue;
		}

		if sq == 0 && br == 0 && (bytes[i] == b'"' || bytes[i] == b'\'') && preceded_by_eq(bytes, i) {
			quote = Some(bytes[i]);
			i += 1;
			continue;
		}

		if tail.starts_with(b"[[") {
			sq += 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"]]") && sq > 0 {
			sq -= 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"{{") {
			br += 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"}}") && br > 0 {
			br -= 1;
			i += 2;
			continue;
		}

		if sq == 0 && br == 0 && (tail.starts_with(b"||") || (is_header && tail.starts_with(b"!!"))) {
			cells.push(&rest[start..i]);
			i += 2;
			start = i;
			continue;
		}

		i += 1;
	}
	cells.push(&rest[start..]);
	cells
}

/// Strips optional leading `MediaWiki` cell attributes (`style="..." | Cell`)
/// before a top-level single `|`, returning `(content, parsed_alignment)`.
fn strip_cell_attrs(cell: &str) -> (&str, Option<TableAlign>) {
	let bytes = cell.as_bytes();
	let mut i = 0;
	let mut sq = 0usize;
	let mut br = 0usize;
	let mut quote: Option<u8> = None;

	while i < bytes.len() {
		let tail = &bytes[i..];

		if quote.is_none()
			&& bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&cell[i..])
		{
			i += skip;
			continue;
		}

		if let Some(q) = quote {
			if bytes[i] == q {
				quote = None;
			}
			i += 1;
			continue;
		}

		if sq == 0 && br == 0 && (bytes[i] == b'"' || bytes[i] == b'\'') && preceded_by_eq(bytes, i) {
			quote = Some(bytes[i]);
			i += 1;
			continue;
		}

		if tail.starts_with(b"[[") {
			sq += 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"]]") && sq > 0 {
			sq -= 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"{{") {
			br += 1;
			i += 2;
			continue;
		}
		if tail.starts_with(b"}}") && br > 0 {
			br -= 1;
			i += 2;
			continue;
		}

		if sq == 0 && br == 0 && bytes[i] == b'|' {
			let prefix = cell[..i].trim();
			if looks_like_cell_attrs(prefix) {
				let align = parse_cell_align(prefix);
				return (&cell[i + 1..], align);
			}
			return (cell, None);
		}
		i += 1;
	}
	(cell, None)
}

/// Whether `prefix` before a table cell `|` looks like HTML/`MediaWiki` cell
/// attributes (e.g. `style="..."`, `colspan="2"`, `scope="col"`).
fn looks_like_cell_attrs(prefix: &str) -> bool {
	if prefix.is_empty() {
		return true;
	}
	if prefix.contains("[[") || prefix.contains("{{") || prefix.contains("''") {
		return false;
	}
	prefix.contains('=')
}

/// Extracts horizontal alignment from `align="..."` or
/// `style="text-align:..."`.
fn parse_cell_align(attrs: &str) -> Option<TableAlign> {
	if let Some(val) = extract_attr(attrs, "align") {
		return parse_align_keyword(&val);
	}
	if let Some(style) = extract_attr(attrs, "style") {
		for decl in style.split(';') {
			let Some((prop, val)) = decl.split_once(':') else {
				continue;
			};
			if prop.trim().eq_ignore_ascii_case("text-align") {
				return parse_align_keyword(val.trim());
			}
		}
	}
	None
}

/// Maps a CSS/HTML alignment keyword to [`TableAlign`].
fn parse_align_keyword(val: &str) -> Option<TableAlign> {
	let clean = val.trim();
	if clean.eq_ignore_ascii_case("center") {
		Some(TableAlign::Center)
	} else if clean.eq_ignore_ascii_case("right") {
		Some(TableAlign::Right)
	} else if clean.eq_ignore_ascii_case("left") {
		Some(TableAlign::Left)
	} else {
		None
	}
}

/// Escapes unescaped `|` characters and collapses line breaks for GFM table
/// cells.
fn escape_table_cell(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut prev_backslash = false;
	for ch in text.chars() {
		match ch {
			'\n' | '\r' => {
				out.push(' ');
				prev_backslash = false;
			},
			'|' if !prev_backslash => {
				out.push_str("\\|");
				prev_backslash = false;
			},
			'\\' => {
				out.push('\\');
				prev_backslash = !prev_backslash;
			},
			_ => {
				out.push(ch);
				prev_backslash = false;
			},
		}
	}
	out
}

// ── Block detection & heading helpers ────────────────────────────────────────

/// Parses a `MediaWiki` heading (`= H1 =` through `====== H6 ======`).
fn parse_heading(line: &str) -> Option<(usize, &str)> {
	let s = line.trim_end();
	if !s.starts_with('=') {
		return None;
	}
	let open = s.bytes().take_while(|&b| b == b'=').count();
	let close = s.bytes().rev().take_while(|&b| b == b'=').count();
	if open == 0 || close == 0 || open + close >= s.len() {
		return None;
	}
	let level = open.min(close).min(6);
	let inner = if open == close {
		s[open..s.len() - close].trim()
	} else {
		s[level..s.len() - level].trim()
	};
	if inner.is_empty() {
		return None;
	}
	Some((level, inner))
}

/// Returns whether `line` begins a new block construct that terminates a
/// running paragraph.
fn starts_new_block(line: &str) -> bool {
	let trimmed = line.trim();
	if trimmed.is_empty() || is_magic_word_line(trimmed) {
		return true;
	}
	if line.starts_with(' ') || line.starts_with("----") || is_list_line(line) {
		return true;
	}
	if parse_heading(line).is_some() {
		return true;
	}
	if trimmed.starts_with("{|")
		|| is_standalone_hr_tag(trimmed)
		|| is_standalone_wrapper_tag(trimmed)
	{
		return true;
	}
	for tag in ["syntaxhighlight", "source", "pre", "blockquote", "references", "gallery"] {
		if parse_open_tag(trimmed, tag).is_some() {
			return true;
		}
	}
	if let Some((_, sc, open_end)) = parse_open_tag(trimmed, "nowiki")
		&& !sc
		&& find_close_tag(&trimmed[open_end..], "nowiki").is_none()
	{
		return true;
	}
	if let Some((_, sc, open_end)) = parse_open_tag(trimmed, "math")
		&& (sc
			|| find_close_tag(&trimmed[open_end..], "math")
				.is_none_or(|(_, ce)| trimmed[open_end + ce..].trim().is_empty()))
	{
		return true;
	}
	trimmed.starts_with("{{") && find_matching_braces(trimmed).is_none_or(|end| end == trimmed.len())
}

/// Returns whether `trimmed` consists solely of `MediaWiki` behavior switches
/// such as `__TOC__` or `__NOTOC__`.
fn is_magic_word_line(trimmed: &str) -> bool {
	let mut rest = trimmed;
	let mut found = false;
	while !rest.is_empty() {
		let Some(len) = match_magic_word(rest) else {
			return false;
		};
		found = true;
		rest = rest[len..].trim_start();
	}
	found
}

/// If `s` begins with a known `MediaWiki` magic word (`__TOC__`, `__NOTOC__`,
/// etc.), returns its byte length.
fn match_magic_word(s: &str) -> Option<usize> {
	const WORDS: &[&str] = &[
		"__TOC__",
		"__NOTOC__",
		"__FORCETOC__",
		"__NOEDITSECTION__",
		"__HIDDENCAT__",
		"__NOGALLERY__",
		"__INDEX__",
		"__NOINDEX__",
		"__NEWSECTIONLINK__",
		"__NONEWSECTIONLINK__",
		"__DISAMBIG__",
	];
	for &word in WORDS {
		if starts_with_ignore_ascii_case(s, word) {
			return Some(word.len());
		}
	}
	None
}

/// Returns whether `trimmed` is a standalone `<hr>` / `<hr/>` tag.
fn is_standalone_hr_tag(trimmed: &str) -> bool {
	parse_open_tag(trimmed, "hr").is_some_and(|(_, _, end)| end == trimmed.len())
}

/// Returns whether `trimmed` is a standalone HTML wrapper tag line (`<div>`,
/// `</div>`, `<center>`, `<noinclude>`, etc.).
fn is_standalone_wrapper_tag(trimmed: &str) -> bool {
	const TAGS: &[&str] = &["div", "center", "section", "noinclude", "includeonly", "onlyinclude"];
	for &tag in TAGS {
		if parse_open_tag(trimmed, tag).is_some_and(|(_, _, end)| end == trimmed.len()) {
			return true;
		}
		if let Some((0, end)) = find_close_tag(trimmed, tag)
			&& end == trimmed.len()
		{
			return true;
		}
	}
	false
}

// ── Tag & attribute helpers ──────────────────────────────────────────────────

/// Matches `<tag_name ...>` at the start of `s` (ASCII case-insensitive),
/// returning `(attrs, is_self_closing, end_byte_offset_after_gt)`.
fn parse_open_tag<'a>(s: &'a str, tag_name: &str) -> Option<(&'a str, bool, usize)> {
	if !s.starts_with('<') {
		return None;
	}
	let after_lt = &s[1..];
	if !starts_with_ignore_ascii_case(after_lt, tag_name) {
		return None;
	}
	let after_name_idx = 1 + tag_name.len();
	let next = s.as_bytes().get(after_name_idx).copied()?;
	if !(next == b'>' || next == b'/' || next.is_ascii_whitespace()) {
		return None;
	}

	let bytes = s.as_bytes();
	let mut i = after_name_idx;
	let mut quote: Option<u8> = None;
	while i < bytes.len() {
		let b = bytes[i];
		if let Some(q) = quote {
			if b == q {
				quote = None;
			}
		} else if b == b'"' || b == b'\'' {
			quote = Some(b);
		} else if b == b'>' {
			let raw_attrs = s[after_name_idx..i].trim();
			let (attrs, self_closing) = match raw_attrs.strip_suffix('/') {
				Some(a) => (a.trim(), true),
				None => (raw_attrs, false),
			};
			return Some((attrs, self_closing, i + 1));
		}
		i += 1;
	}
	None
}

/// Finds the first closing `</tag_name>` (ASCII case-insensitive) in `s`,
/// returning `(start_offset, end_offset_after_gt)`.
fn find_close_tag(s: &str, tag_name: &str) -> Option<(usize, usize)> {
	let bytes = s.as_bytes();
	let name_len = tag_name.len();
	let mut pos = 0;

	while pos + 2 + name_len < bytes.len() {
		let rel = s[pos..].find("</")?;
		let idx = pos + rel;
		let after_slash = &s[idx + 2..];
		if starts_with_ignore_ascii_case(after_slash, tag_name) {
			let mut j = idx + 2 + name_len;
			while j < bytes.len() && bytes[j].is_ascii_whitespace() {
				j += 1;
			}
			if bytes.get(j).copied() == Some(b'>') {
				return Some((idx, j + 1));
			}
		}
		pos = idx + 2;
	}
	None
}

/// If `s` starts with an orphan closing tag for a known HTML element, returns
/// its byte length.
fn match_known_orphan_close_tag(s: &str) -> Option<usize> {
	if !s.starts_with("</") {
		return None;
	}
	const KNOWN: &[&str] = &[
		"span",
		"small",
		"big",
		"u",
		"ins",
		"sub",
		"sup",
		"abbr",
		"font",
		"center",
		"div",
		"s",
		"del",
		"strike",
		"b",
		"strong",
		"i",
		"em",
		"code",
		"tt",
		"ref",
		"references",
		"nowiki",
		"noinclude",
		"includeonly",
		"onlyinclude",
	];
	for &tag in KNOWN {
		if let Some((0, end)) = find_close_tag(s, tag) {
			return Some(end);
		}
	}
	None
}

/// If `s` begins with `<nowiki>...</nowiki>`, returns its total byte length.
fn match_nowiki_span(s: &str) -> Option<usize> {
	let (_, self_closing, open_end) = parse_open_tag(s, "nowiki")?;
	if self_closing {
		return Some(open_end);
	}
	match find_close_tag(&s[open_end..], "nowiki") {
		Some((_, close_end)) => Some(open_end + close_end),
		None => Some(s.len()),
	}
}

/// Extracts an HTML attribute value (quoted or unquoted, case-insensitive key)
/// from `attrs`.
fn extract_attr<'a>(attrs: &'a str, key: &str) -> Option<Cow<'a, str>> {
	let bytes = attrs.as_bytes();
	let mut i = 0;

	while i < bytes.len() {
		// A name ends at a `/`, so one left here would never be passed.
		while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
			i += 1;
		}
		if i >= bytes.len() {
			break;
		}
		let name_start = i;
		while i < bytes.len()
			&& !bytes[i].is_ascii_whitespace()
			&& bytes[i] != b'='
			&& bytes[i] != b'/'
		{
			i += 1;
		}
		let attr_name = &attrs[name_start..i];
		while i < bytes.len() && bytes[i].is_ascii_whitespace() {
			i += 1;
		}
		if bytes.get(i).copied() != Some(b'=') {
			continue;
		}
		i += 1;
		while i < bytes.len() && bytes[i].is_ascii_whitespace() {
			i += 1;
		}
		if i >= bytes.len() {
			break;
		}
		let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
			let q = bytes[i];
			i += 1;
			let val_start = i;
			while i < bytes.len() && bytes[i] != q {
				i += 1;
			}
			let slice = &attrs[val_start..i];
			if i < bytes.len() {
				i += 1;
			}
			slice
		} else {
			let val_start = i;
			while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
				i += 1;
			}
			&attrs[val_start..i]
		};
		if attr_name.eq_ignore_ascii_case(key) {
			if val.contains('&') {
				return Some(Cow::Owned(decode_entities_in_str(val)));
			}
			return Some(Cow::Borrowed(val));
		}
	}
	None
}

// ── Bracket, brace, pipe, link & template helpers ────────────────────────────

/// Finds the byte offset just past the matching `]]` for a `[[` starting at the
/// beginning of `s`, respecting nested `[[...]]` and `<nowiki>`.
fn find_matching_double_brackets(s: &str) -> Option<usize> {
	if !s.starts_with("[[") {
		return None;
	}
	let bytes = s.as_bytes();
	let mut i = 2;
	let mut depth = 1usize;
	while i + 1 < bytes.len() {
		let tail = &bytes[i..];
		if bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&s[i..])
		{
			i += skip;
			continue;
		}
		if tail.starts_with(b"[[") {
			depth += 1;
			if depth > MAX_DEPTH {
				return None;
			}
			i += 2;
		} else if tail.starts_with(b"]]") {
			depth -= 1;
			i += 2;
			if depth == 0 {
				return Some(i);
			}
		} else {
			i += 1;
		}
	}
	None
}

/// Finds the byte offset just past the matching `}}` for a `{{` starting at the
/// beginning of `s`, respecting nested `{{...}}` and `<nowiki>`.
fn find_matching_braces(s: &str) -> Option<usize> {
	if !s.starts_with("{{") {
		return None;
	}
	let bytes = s.as_bytes();
	let mut i = 2;
	let mut depth = 1usize;
	while i + 1 < bytes.len() {
		let tail = &bytes[i..];
		if bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&s[i..])
		{
			i += skip;
			continue;
		}
		if tail.starts_with(b"{{") {
			depth += 1;
			if depth > MAX_DEPTH {
				return None;
			}
			i += 2;
		} else if tail.starts_with(b"}}") {
			depth -= 1;
			i += 2;
			if depth == 0 {
				return Some(i);
			}
		} else {
			i += 1;
		}
	}
	None
}

/// Counts net `{{` minus `}}` brace pairs on a single line (outside
/// `<nowiki>`).
fn count_brace_delta(line: &str) -> isize {
	let bytes = line.as_bytes();
	let mut i = 0;
	let mut delta = 0isize;
	while i + 1 < bytes.len() {
		let tail = &bytes[i..];
		if bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&line[i..])
		{
			i += skip;
			continue;
		}
		if tail.starts_with(b"{{") {
			delta += 1;
			i += 2;
		} else if tail.starts_with(b"}}") {
			delta -= 1;
			i += 2;
		} else {
			i += 1;
		}
	}
	delta
}

/// Splits `s` on top-level `|` delimiters outside `[[...]]`, `{{...}}`, and
/// `<nowiki>...</nowiki>`.
fn split_top_level_pipes(s: &str) -> Vec<&str> {
	let mut parts = Vec::new();
	let bytes = s.as_bytes();
	let mut start = 0;
	let mut i = 0;
	let mut sq = 0usize;
	let mut br = 0usize;

	while i < bytes.len() {
		let tail = &bytes[i..];
		if bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&s[i..])
		{
			i += skip;
			continue;
		}
		if tail.starts_with(b"[[") {
			sq += 1;
			i += 2;
		} else if tail.starts_with(b"]]") && sq > 0 {
			sq -= 1;
			i += 2;
		} else if tail.starts_with(b"{{") {
			br += 1;
			i += 2;
		} else if tail.starts_with(b"}}") && br > 0 {
			br -= 1;
			i += 2;
		} else if bytes[i] == b'|' && sq == 0 && br == 0 {
			parts.push(&s[start..i]);
			i += 1;
			start = i;
		} else {
			i += 1;
		}
	}
	parts.push(&s[start..]);
	parts
}

/// Splits `s` at the first top-level `|` outside `[[...]]`, `{{...}}`, and
/// `<nowiki>`.
fn split_first_top_level_pipe(s: &str) -> Option<(&str, &str)> {
	let bytes = s.as_bytes();
	let mut i = 0;
	let mut sq = 0usize;
	let mut br = 0usize;
	while i < bytes.len() {
		let tail = &bytes[i..];
		if bytes[i] == b'<'
			&& let Some(skip) = match_nowiki_span(&s[i..])
		{
			i += skip;
			continue;
		}
		if tail.starts_with(b"[[") {
			sq += 1;
			i += 2;
		} else if tail.starts_with(b"]]") && sq > 0 {
			sq -= 1;
			i += 2;
		} else if tail.starts_with(b"{{") {
			br += 1;
			i += 2;
		} else if tail.starts_with(b"}}") && br > 0 {
			br -= 1;
			i += 2;
		} else if bytes[i] == b'|' && sq == 0 && br == 0 {
			return Some((&s[..i], &s[i + 1..]));
		} else {
			i += 1;
		}
	}
	None
}

/// Formats an internal wiki target (`Page Name`, `#Section`, `Page#Section`)
/// into a CommonMark-safe link destination.
fn format_wiki_target(target: &str) -> String {
	if let Some(frag) = target.strip_prefix('#') {
		return format!("#{}", slug(frag));
	}
	let (page, frag) = match target.split_once('#') {
		Some((p, f)) => (p.trim(), Some(f.trim())),
		None => (target.trim(), None),
	};
	let mut dest = encode_wiki_path(page);
	if let Some(f) = frag
		&& !f.is_empty()
	{
		dest.push('#');
		dest.push_str(&slug(f));
	}
	dest
}

/// Encodes spaces and unmatched parentheses in a wiki page or file path so
/// CommonMark parses `[label](dest)` cleanly.
fn encode_wiki_path(raw: &str) -> String {
	let mut out = String::with_capacity(raw.len());
	for ch in raw.chars() {
		match ch {
			' ' => out.push('_'),
			'<' => out.push_str("%3C"),
			'>' => out.push_str("%3E"),
			_ => out.push(ch),
		}
	}
	out
}

/// Applies the `MediaWiki` pipe trick (`[[Rust (programming language)|]]` ->
/// `Rust`, `[[Help:Contents|]]` -> `Contents`).
fn pipe_trick_label(target: &str) -> &str {
	let no_ns = target.split_once(':').map_or(target, |(_, rest)| rest);
	let no_paren = no_ns
		.find(" (")
		.filter(|_| no_ns.ends_with(')'))
		.map_or(no_ns, |idx| &no_ns[..idx]);
	no_paren.trim()
}

/// Returns whether a `[[File:...]]` parameter is a layout/sizing option rather
/// than a caption.
fn is_image_option(param: &str) -> bool {
	let lower = param.to_ascii_lowercase();
	if matches!(
		lower.as_str(),
		"thumb"
			| "thumbnail"
			| "frame"
			| "framed"
			| "frameless"
			| "border"
			| "left"
			| "right"
			| "center"
			| "centre"
			| "none"
			| "baseline"
			| "middle"
			| "sub"
			| "super"
			| "text-top"
			| "text-bottom"
			| "top"
			| "bottom"
			| "upright"
	) {
		return true;
	}
	for prefix in ["upright=", "link=", "class=", "page=", "lang=", "thumb=", "thumbnail="] {
		if lower.starts_with(prefix) {
			return true;
		}
	}
	// Size specifications: `200px`, `x150px`, `200x150px`.
	if let Some(size) = lower.strip_suffix("px")
		&& !size.is_empty()
		&& size.bytes().all(|b| b.is_ascii_digit() || b == b'x')
	{
		return true;
	}
	false
}

/// Returns whether `s` starts with an external link URL scheme.
fn has_external_scheme(s: &str) -> bool {
	const SCHEMES: &[&str] = &["https://", "http://", "ftp://", "mailto:", "irc://", "news:", "//"];
	SCHEMES
		.iter()
		.any(|scheme| starts_with_ignore_ascii_case(s, scheme))
}

/// Finds the closing `]` of an external link `[url label]` on the current line.
const fn find_external_link_close(s: &str) -> Option<usize> {
	let bytes = s.as_bytes();
	let mut i = 0;
	let mut nested = 0usize;
	while i < bytes.len() {
		let b = bytes[i];
		if b == b'\n' {
			return None;
		}
		if b == b'[' {
			nested += 1;
		} else if b == b']' {
			if nested == 0 {
				return Some(i);
			}
			nested -= 1;
		}
		i += 1;
	}
	None
}

/// Escapes `]` characters inside Markdown link/image labels.
fn escape_link_label(label: &str) -> Cow<'_, str> {
	if label.contains(']') {
		Cow::Owned(label.replace(']', "\\]"))
	} else {
		Cow::Borrowed(label)
	}
}

/// Normalizes a template name (lowercased, underscores collapsed to spaces).
fn normalize_template_name(raw: &str) -> String {
	let trimmed = raw.trim();
	trimmed
		.strip_prefix(':')
		.unwrap_or(trimmed)
		.replace('_', " ")
		.to_ascii_lowercase()
}

/// Finds a named parameter (`key=value`) in `params`.
fn template_named<'a>(params: &[&'a str], keys: &[&str]) -> Option<&'a str> {
	for &param in params {
		let Some((k, v)) = param.split_once('=') else {
			continue;
		};
		let key = k.trim();
		if keys.iter().any(|want| key.eq_ignore_ascii_case(want)) {
			let val = v.trim();
			if !val.is_empty() {
				return Some(val);
			}
		}
	}
	None
}

/// Finds a named parameter or falls back to the `pos`-th positional parameter.
fn template_named_or_pos<'a>(params: &[&'a str], keys: &[&str], pos: usize) -> Option<&'a str> {
	if let Some(val) = template_named(params, keys) {
		return Some(val);
	}
	let mut seen = 0usize;
	for &param in params {
		if param.contains('=') {
			continue;
		}
		if seen == pos {
			let val = param.trim();
			if !val.is_empty() {
				return Some(val);
			}
		}
		seen += 1;
	}
	None
}

/// Returns the primary text payload of a simple template (`1=`, `text=`, or
/// first positional argument).
fn template_body_param<'a>(params: &[&'a str]) -> Option<&'a str> {
	template_named_or_pos(params, &["1", "text", "body"], 0)
}

// ── HTML entity decoding ─────────────────────────────────────────────────────

/// Decodes a single HTML entity at the start of `s`, returning
/// `(decoded_str, bytes_consumed)`.
fn decode_entity(s: &str) -> Option<(Cow<'static, str>, usize)> {
	let after_amp = s.strip_prefix('&')?;
	let semi = after_amp
		.as_bytes()
		.iter()
		.take(16)
		.position(|&b| b == b';')?;
	let name = &after_amp[..semi];
	let consumed = 1 + semi + 1;

	if let Some(num) = name.strip_prefix('#') {
		let cp = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
			if hex.is_empty() || hex.len() > 8 {
				return None;
			}
			u32::from_str_radix(hex, 16).ok()?
		} else {
			if num.is_empty() || num.len() > 8 {
				return None;
			}
			num.parse::<u32>().ok()?
		};
		if cp == 0 {
			return None;
		}
		let ch = char::from_u32(cp)?;
		return Some((Cow::Owned(ch.to_string()), consumed));
	}

	let decoded = match name {
		"amp" | "AMP" => "&",
		"lt" | "LT" => "<",
		"gt" | "GT" => ">",
		"quot" | "QUOT" => "\"",
		"apos" => "'",
		"nbsp" => "\u{00a0}",
		"mdash" => "\u{2014}",
		"ndash" => "\u{2013}",
		"hellip" => "\u{2026}",
		"copy" | "COPY" => "\u{00a9}",
		"reg" | "REG" => "\u{00ae}",
		"trade" | "TRADE" => "\u{2122}",
		"times" => "\u{00d7}",
		"minus" => "\u{2212}",
		"plusmn" => "\u{00b1}",
		"deg" => "\u{00b0}",
		"sect" => "\u{00a7}",
		"bull" => "\u{2022}",
		"middot" => "\u{00b7}",
		"laquo" => "\u{00ab}",
		"raquo" => "\u{00bb}",
		"lsquo" => "\u{2018}",
		"rsquo" => "\u{2019}",
		"ldquo" => "\u{201c}",
		"rdquo" => "\u{201d}",
		"rarr" => "\u{2192}",
		"larr" => "\u{2190}",
		"harr" => "\u{2194}",
		_ => return None,
	};
	Some((Cow::Borrowed(decoded), consumed))
}

/// Decodes all recognized HTML entities within `s`.
fn decode_entities_in_str(s: &str) -> String {
	if !s.contains('&') {
		return s.to_owned();
	}
	let mut out = String::with_capacity(s.len());
	let bytes = s.as_bytes();
	let mut pos = 0;
	while pos < bytes.len() {
		let rest = &s[pos..];
		let Some(rel) = rest.find('&') else {
			out.push_str(rest);
			break;
		};
		out.push_str(&rest[..rel]);
		pos += rel;
		if let Some((decoded, consumed)) = decode_entity(&s[pos..]) {
			out.push_str(&decoded);
			pos += consumed;
		} else {
			out.push('&');
			pos += 1;
		}
	}
	out
}

// ── Low-level string & Markdown emission helpers ─────────────────────────────

/// Ensures a blank line separates blocks in `out` when non-empty.
fn ensure_blank_line(out: &mut String) {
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

/// Appends `count` ASCII space characters to `out`.
fn push_spaces(out: &mut String, count: usize) {
	for _ in 0..count {
		out.push(' ');
	}
}

/// Appends an inline CommonMark code span using a backtick fence longer than
/// any run inside `code`.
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
	let fence_len = max_run + 1;
	let pad = code.starts_with('`')
		|| code.ends_with('`')
		|| (code.starts_with(' ') && code.ends_with(' ') && code.bytes().any(|b| b != b' '));
	for _ in 0..fence_len {
		out.push('`');
	}
	if pad {
		out.push(' ');
	}
	out.push_str(code);
	if pad {
		out.push(' ');
	}
	for _ in 0..fence_len {
		out.push('`');
	}
}

/// Emits a fenced CommonMark code block with a backtick fence longer than any
/// backtick run inside `body`.
fn emit_code_block(out: &mut String, lang: &str, body: &str) {
	ensure_blank_line(out);
	let mut max_run = 0usize;
	let mut cur_run = 0usize;
	for b in body.bytes() {
		if b == b'`' {
			cur_run += 1;
			if cur_run > max_run {
				max_run = cur_run;
			}
		} else {
			cur_run = 0;
		}
	}
	let fence_len = max_run.max(2) + 1;
	for _ in 0..fence_len {
		out.push('`');
	}
	let clean_lang: String = lang
		.trim()
		.chars()
		.take_while(|&c| !c.is_whitespace() && c != '`')
		.collect();
	out.push_str(&clean_lang);
	out.push('\n');
	out.push_str(body);
	if !body.is_empty() && !body.ends_with('\n') {
		out.push('\n');
	}
	for _ in 0..fence_len {
		out.push('`');
	}
	out.push('\n');
}

/// ASCII case-insensitive prefix test for pure-ASCII `needle`.
fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
	haystack
		.as_bytes()
		.get(..needle.len())
		.is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle.as_bytes()))
}

/// ASCII case-insensitive prefix strip for pure-ASCII `needle`.
fn strip_prefix_ignore_ascii_case<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
	if starts_with_ignore_ascii_case(haystack, needle) {
		Some(&haystack[needle.len()..])
	} else {
		None
	}
}

/// Finds the byte index of the next inline syntax trigger character in `bytes`.
fn find_next_inline_trigger(bytes: &[u8]) -> usize {
	bytes
		.iter()
		.position(|&b| matches!(b, b'\n' | b'\'' | b'[' | b'{' | b'<' | b'&' | b'_'))
		.unwrap_or(bytes.len())
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;

	fn render(src: &str) -> String {
		(MEDIAWIKI_CONVERTER.to_markdown)(Path::new("article.mediawiki"), src.as_bytes())
			.expect("mediawiki converts")
	}

	#[test]
	fn matcher_accepts_mediawiki_and_wiki_case_insensitively() {
		assert_eq!(MEDIAWIKI_CONVERTER.name, "mediawiki");
		assert!((MEDIAWIKI_CONVERTER.matches)(Path::new("page.mediawiki"), b"= Title =\n"));
		assert!((MEDIAWIKI_CONVERTER.matches)(Path::new("page.wiki"), b""));
		assert!((MEDIAWIKI_CONVERTER.matches)(Path::new("PAGE.MEDIAWIKI"), b"hello"));
		assert!((MEDIAWIKI_CONVERTER.matches)(Path::new("NOTES.WIKI"), b"hello"));
		assert!(!(MEDIAWIKI_CONVERTER.matches)(Path::new("readme.md"), b"= Title =\n"));
		assert!(!(MEDIAWIKI_CONVERTER.matches)(Path::new("noext"), b"= Title =\n"));
		assert!(!(MEDIAWIKI_CONVERTER.matches)(Path::new("bin.wiki"), b"\x00\x01\x02"));
	}

	#[test]
	fn headings_and_horizontal_rules() {
		let src = concat!(
			"= Heading 1 =\n",
			"== Heading 2 ==\n",
			"=== Heading 3 ===\n",
			"==== Heading 4 ====   \n",
			"===== Heading 5 =====\n",
			"====== Heading 6 ======\n",
			"======= Clamped Seven =======\n",
			"=== Unbalanced ==\n",
			"----\n",
			"------\n",
		);
		let md = render(src);
		assert!(md.contains("# Heading 1\n"), "{md}");
		assert!(md.contains("## Heading 2\n"), "{md}");
		assert!(md.contains("### Heading 3\n"), "{md}");
		assert!(md.contains("#### Heading 4\n"), "{md}");
		assert!(md.contains("##### Heading 5\n"), "{md}");
		assert!(md.contains("###### Heading 6\n"), "{md}");
		assert!(md.contains("###### Clamped Seven\n"), "{md}");
		assert!(md.contains("## = Unbalanced\n"), "{md}");
		assert!(md.contains("---\n"), "{md}");
	}

	#[test]
	fn inline_emphasis_strikethrough_code_and_entities() {
		let src = "\
Here is ''italic'', '''bold''', and '''''bold italic'''''.
Also '''bold with ''both''''' and '''''both''' then italic''.
Deleted <s>old</s> and <del>removed</del>, plus <code>fn main()</code> and <tt>a &lt; b</tt>.
Entities: A &amp; B, &lt;tag&gt;, &quot;hi&quot;, a&nbsp;b, 1&ndash;2, wait&mdash;now.
Contractions: don't break it's apostrophe.
";
		let md = render(src);
		assert!(md.contains("Here is *italic*, **bold**, and ***bold italic***."), "{md}");
		assert!(md.contains("Also **bold with *both*** and ***both** then italic*."), "{md}");
		assert!(
			md.contains("Deleted ~~old~~ and ~~removed~~, plus `fn main()` and `a < b`."),
			"{md}"
		);
		assert!(
			md.contains("Entities: A & B, <tag>, \"hi\", a\u{00a0}b, 1\u{2013}2, wait\u{2014}now."),
			"{md}"
		);
		assert!(md.contains("Contractions: don't break it's apostrophe."), "{md}");
	}

	#[test]
	fn internal_external_anchor_and_file_links() {
		let src = concat!(
			"See [[Rust]] and [[Rust (programming language)|the Rust language]] and [[apple]]s.\n\n",
			"Pipe trick: [[Rust (programming language)|]].\n",
			"Anchor: [[#See Also|jump below]] and [[Main Page#History|History]].\n",
			"External: [https://example.com Example Site] and bare [https://example.org].\n",
			"Image: [[File:Architecture.png|thumb|200px|System diagram]].\n",
			"Image with alt: [[Image:Photo.jpg|alt=A sunset|Golden hour]].\n",
			"Hidden category: [[Category:Programming]].\n",
			"Visible category: [[:Category:Programming]].\n",
		);
		let md = render(src);
		assert!(
			md.contains(
				"See [Rust](Rust) and [the Rust language](Rust_(programming_language)) and \
				 [apples](apple)."
			),
			"{md}"
		);
		assert!(md.contains("Pipe trick: [Rust](Rust_(programming_language))."), "{md}");
		assert!(
			md.contains("Anchor: [jump below](#see-also) and [History](Main_Page#history)."),
			"{md}"
		);
		assert!(
			md.contains(
				"External: [Example Site](https://example.com) and bare [https://example.org](https://example.org)."
			),
			"{md}"
		);
		assert!(md.contains("![System diagram](Architecture.png)"), "{md}");
		assert!(md.contains("![A sunset](Photo.jpg) *Golden hour*"), "{md}");
		assert!(!md.contains("Hidden category: [Category:Programming]"), "{md}");
		assert!(
			md.contains("Visible category: [Category:Programming](Category:Programming)."),
			"{md}"
		);
	}

	#[test]
	fn nested_unordered_ordered_mixed_and_definition_lists() {
		let src = "\
* Alpha
** Beta
*** Gamma
** Delta
* Epsilon

# Step one
## Sub A
## Sub B
# Step two

* Setup
*# Install
*# Build

; Rust
: Systems language
; Cargo : Build tool
; Multi
: First meaning
: Second meaning
:: Nested nuance
";
		let md = render(src);
		assert!(md.contains("- Alpha\n  - Beta\n    - Gamma\n  - Delta\n- Epsilon"), "{md}");
		assert!(md.contains("1. Step one\n   1. Sub A\n   2. Sub B\n2. Step two"), "{md}");
		assert!(md.contains("- Setup\n  1. Install\n  2. Build"), "{md}");
		assert!(md.contains("- **Rust**: Systems language"), "{md}");
		assert!(md.contains("- **Cargo**: Build tool"), "{md}");
		assert!(
			md.contains("- **Multi**\n  - First meaning\n  - Second meaning\n    - Nested nuance"),
			"{md}"
		);
	}

	#[test]
	fn code_blocks_syntaxhighlight_source_pre_and_leading_space() {
		let src = "\
<syntaxhighlight lang=\"rust\">
fn main() {
    println!(\"hi\");
}
</syntaxhighlight>

<source lang='python'>
print('ok')
</source>

<pre>
raw <text> with ```ticks```
</pre>

 indented line 1
   indented line 2
";
		let md = render(src);
		assert!(md.contains("```rust\nfn main() {\n    println!(\"hi\");\n}\n```"), "{md}");
		assert!(md.contains("```python\nprint('ok')\n```"), "{md}");
		assert!(md.contains("````\nraw <text> with ```ticks```\n````"), "{md}");
		assert!(md.contains("```\nindented line 1\n  indented line 2\n```"), "{md}");
	}

	#[test]
	fn mediawiki_tables_with_caption_inline_delims_and_attributes() {
		let src = "\
{| class=\"wikitable\"
|+ City Stats
|-
! scope=\"col\" | City !! style=\"text-align:right\" \
		           | Population !! align=\"center\" | Link
|-
| style=\"font-weight:bold\" | Tokyo || align=\"right\" \
		           | 14M || [[Tokyo|Capital]]
|-
| Paris
| 2.1M
| [https://paris.fr Site]
|}
";
		let md = render(src);
		assert!(md.contains("**City Stats**"), "{md}");
		assert!(md.contains("| City | Population | Link |"), "{md}");
		assert!(md.contains("| --- | ---: | :---: |"), "{md}");
		assert!(md.contains("| Tokyo | 14M | [Capital](Tokyo) |"), "{md}");
		assert!(md.contains("| Paris | 2.1M | [Site](https://paris.fr) |"), "{md}");
	}

	#[test]
	fn blockquote_comments_nowiki_refs_and_templates() {
		let src = concat!(
			"__TOC__\n",
			"<!-- hidden full-line comment -->\n",
			"Intro<!-- inline hidden --> text",
			"<ref name=\"a\">Smith, ''Book'', 2024</ref> ",
			"and again<ref name=\"a\" />.\n\n",
			"<nowiki>'''not bold''' and [[not a link]] <!-- kept --></nowiki>\n\n",
			"<blockquote>\n",
			"Quoted '''strong''' thought.\n\n",
			"Second paragraph.\n",
			"</blockquote>\n\n",
			"{{Note|Check the logs.}}\n\n",
			"{{Main|Architecture}}\n\n",
			"{{citation needed}}\n",
			"{{cite web|title=Spec|url=https://example.com|date=2025}}\n\n",
			"<references/>\n",
		);
		let md = render(src);
		assert!(!md.contains("__TOC__"), "{md}");
		assert!(!md.contains("hidden full-line"), "{md}");
		assert!(!md.contains("inline hidden"), "{md}");
		assert!(md.contains("Intro text[1] and again[1]."), "{md}");
		assert!(md.contains("'''not bold''' and [[not a link]] <!-- kept -->"), "{md}");
		assert!(md.contains("> Quoted **strong** thought.\n>\n> Second paragraph."), "{md}");
		assert!(md.contains("> [!NOTE]\n> Check the logs."), "{md}");
		assert!(md.contains("*Main article: [Architecture](Architecture)*"), "{md}");
		assert!(!md.contains("{{citation needed}}"), "{md}");
		assert!(md.contains("[Spec](https://example.com) (2025)"), "{md}");
		assert!(md.contains("1. Smith, *Book*, 2024"), "{md}");
	}

	#[test]
	fn stray_slashes_between_tag_attributes_are_skipped() {
		assert_eq!(render("Text<ref //>.").trim(), "Text.");

		let md = render("One<ref name=\"a\">Note</ref> two<ref / name=\"a\" //>.");
		assert!(md.contains("One[1] two[1]."), "{md}");

		let md = render("<syntaxhighlight line/ lang=\"rust\">\nfn main() {}\n</syntaxhighlight>");
		assert!(md.contains("```rust\nfn main() {}\n```"), "{md}");
	}

	#[test]
	fn empty_invalid_utf8_oversized_and_adversarial_inputs() {
		// Empty input.
		let empty = (MEDIAWIKI_CONVERTER.to_markdown)(Path::new("empty.wiki"), b"")
			.expect("empty input succeeds");
		assert!(empty.is_empty());

		// Invalid UTF-8 bytes with UTF-8 BOM and CRLF.
		let bad_utf8 = b"\xef\xbb\xbf= Title =\r\n\r\n\xff\xfe '''bold'''\r\n";
		let md = (MEDIAWIKI_CONVERTER.to_markdown)(Path::new("bad.wiki"), bad_utf8)
			.expect("lossy utf8 succeeds");
		assert!(md.contains("# Title"), "{md}");
		assert!(md.contains("**bold**"), "{md}");

		// Oversized input is rejected cleanly.
		let huge = vec![b'a'; MAX_INPUT_BYTES + 1];
		assert!((MEDIAWIKI_CONVERTER.to_markdown)(Path::new("huge.wiki"), &huge).is_err());

		// Multi-byte UTF-8 across headings, emphasis, links, defs, tables,
		// templates.
		let utf8 = "\
= Café 日本語 =
'''Über''' and [[日本語|日本の記事]] and {{Note|naïve}}.

; 日本語 : 説明

{|
! 名前 !! 説明
|-
| style=\"color:red\" | café || 日本語
|}
";
		let utf8_md = render(utf8);
		assert!(utf8_md.contains("# Café 日本語"), "{utf8_md}");
		assert!(utf8_md.contains("**Über**"), "{utf8_md}");
		assert!(utf8_md.contains("[日本の記事](日本語)"), "{utf8_md}");
		assert!(utf8_md.contains("**Note:** naïve"), "{utf8_md}");
		assert!(utf8_md.contains("- **日本語**: 説明"), "{utf8_md}");
		assert!(utf8_md.contains("| café | 日本語 |"), "{utf8_md}");

		// Truncated / malformed / deeply nested inputs must never panic.
		for weird in [
			"<!-- unclosed comment",
			"<nowiki>unclosed nowiki",
			"<syntaxhighlight lang=\"rust\">\nfn main() {",
			"<blockquote>\nunclosed quote",
			"{|\n! A !! B\n|-\n| 1",
			"[[unclosed link",
			"[[日本語",
			"{{unclosed template",
			"{{日本語",
			"{{{{{{{{{{{{{{{{{{{{deep}}}}}}}}}}}}}}}}}}}}",
			"[[[[[[[[[[[[[[[[[[[[deep]]]]]]]]]]]]]]]]]]]]",
			"''''''",
			"'''unclosed bold",
			"&#9999999999999999; &#xZZZZ; &unknown; &;",
			"************************************ deep list",
		] {
			let _ = render(weird);
		}
	}
}
