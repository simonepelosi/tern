//! Top-level chunks and document definitions: what an incremental view
//! needs to parse a large or growing document piecewise and still render
//! it exactly as one parse would.
//!
//! [`chunk_iter`] splits a source at blank lines where a new top-level
//! block starts, never inside a construct that may hold blank lines. Each
//! chunk parses on its own to the blocks the whole parse has there, except
//! that a reference link may point at a definition in another chunk:
//! [`definitions`] collects the whole document's link reference definitions
//! (block-parsing only the chunks that can hold one), and
//! [`crate::parse_with`] / [`crate::parse_mapped`] resolve against them.

use std::{collections::HashMap, ops::Range};

use memchr::memmem;

use crate::{Options, block, directive, math, tag::HtmlBlock};

/// Splits markdown `src` into top-level block chunks; the ranges tile
/// `src` in order.
///
/// See [`chunk_iter`].
pub fn chunks(src: &str) -> Vec<Range<usize>> {
	chunk_iter(src).collect()
}

/// The top-level block chunks of `src`, lazily.
///
/// A chunk ends at a blank line followed by a line that starts a new block:
/// never inside a code fence (```` ``` ```` / `~~~`), a display-math block
/// (`$$`, `\[`) or an HTML block that runs to an end marker (`<pre>`,
/// `<script>`, `<style>`, `<textarea>`, `<!--`, `<?`, `<!X`, `<![CDATA[`) or
/// an open `:::` directive (it may hold blank lines; an unclosed one runs to
/// the end), and not before a list item or an indented continuation of a list,
/// more indented code, or a fence with no info string (omp's orphan-fence
/// repair judges such a fence by the prose line before it, so both parse
/// together). Tables and paragraphs hold no blank lines, so they stay
/// whole. Trailing blank lines belong to the chunk before them.
///
/// Every chunk start is a sync point: the scan keeps no state across it, so
/// `chunk_iter(&src[s..])` from any chunk start `s` yields the same
/// boundaries shifted by `s` (a view re-chunks from the chunk an edit
/// touched and stops at the first boundary it already had).
///
/// Streaming-stable: the split before a line is decided only once that line
/// is complete (ends in `\n`), so appending to `src` never changes any chunk
/// but the last ([`ChunkIter::eager`] splits before an unfinished one too).
pub const fn chunk_iter(src: &str) -> ChunkIter<'_> {
	ChunkIter {
		src,
		at: 0,
		start: 0,
		fence: None,
		math: None,
		html: None,
		directives: Vec::new(),
		pane: None,
		blank: false,
		list: false,
		items: Vec::new(),
		code: false,
		eager: false,
		recover_svg: false,
	}
}

/// An open code fence.
#[derive(Clone, Copy, Debug)]
struct Fence {
	/// `` ` `` or `~`.
	ch:     u8,
	/// Its length.
	len:    usize,
	/// Content column of the list item holding it (0 at the top level):
	/// its closing fence is indented `col` to `col + 3` columns, as
	/// CommonMark has it; more is code (a diff's context line ` ```` ` of
	/// an indented fence).
	col:    usize,
	/// Where a generated reply resumes after an SVG without a closer.
	resume: Option<usize>,
}

/// The iterator of [`chunk_iter`].
#[derive(Clone, Debug)]
pub struct ChunkIter<'s> {
	/// The source.
	src:         &'s str,
	/// Offset of the next line.
	at:          usize,
	/// Start of the current chunk.
	start:       usize,
	/// Inside a code fence.
	fence:       Option<Fence>,
	/// Inside a display-math block.
	math:        Option<math::Fence>,
	/// Inside an HTML block that ends at a marker.
	html:        Option<HtmlBlock>,
	/// The colons of the open directives, outermost first: openers on a
	/// line (or a list item's) of the chunk's level or a list's, closed by
	/// the closers on such a line as the block machine closes them. One
	/// missed or kept open only joins chunks a split could part.
	directives:  Vec<(usize, directive::Name)>,
	/// The `tab` / `column` directive the last non-blank line closed (at
	/// the chunk's level): one opening after blank lines joins its group.
	pane:        Option<directive::Name>,
	/// The last line was blank.
	blank:       bool,
	/// The chunk holds a list.
	list:        bool,
	/// Content columns of the chunk's open list items, outermost first.
	items:       Vec<usize>,
	/// The chunk ends in indented code.
	code:        bool,
	/// The last line splits as though it were complete.
	eager:       bool,
	/// Read model replies with omitted SVG closers.
	recover_svg: bool,
}

impl Options {
	/// Like [`chunk_iter`], using the same fence boundaries as this parse.
	pub const fn chunk_iter<'a>(&self, src: &'a str) -> ChunkIter<'a> {
		let mut iter = chunk_iter(src);
		iter.recover_svg = self.recover_svg;
		iter
	}
}

impl ChunkIter<'_> {
	/// Splits before the last line as soon as it starts a new block, line end
	/// or not, where [`chunk_iter`] waits for its `\n`: for a view that reads
	/// a stream's paragraphs one at a time (a thought's steps). An append may
	/// then change the chunk before the last too, as an unfinished line
	/// turns out to continue it (an opening fence growing into a bare one).
	#[must_use]
	pub const fn eager(mut self) -> Self {
		self.eager = true;
		self
	}
}

impl Iterator for ChunkIter<'_> {
	type Item = Range<usize>;

	fn next(&mut self) -> Option<Range<usize>> {
		let b = self.src.as_bytes();
		while self.at < b.len() {
			let begin = self.at;
			let end = memchr::memchr(b'\n', &b[begin..]).map_or(b.len(), |i| begin + i + 1);
			self.at = end;
			let complete = self.eager || b[end - 1] == b'\n';
			let body = self.src[begin..end].trim_end_matches(['\n', '\r']);
			if let Some(split) = self.line(begin, body, complete) {
				return Some(split);
			}
		}
		(self.start < b.len()).then(|| {
			let chunk = self.start..b.len();
			self.start = b.len();
			chunk
		})
	}
}

impl ChunkIter<'_> {
	/// Scans the line `body` starting at `begin`; returns the finished chunk
	/// when a new one starts at this line.
	fn line(&mut self, begin: usize, body: &str, complete: bool) -> Option<Range<usize>> {
		if let Some(fence) = self.fence {
			let indent = indent_width(body);
			let trimmed = body.trim_start();
			if fence.resume == Some(begin) {
				self.fence = None;
			} else if indent < fence.col && !trimmed.is_empty() {
				// Not blank and less indented than its list item: it leaves the
				// item and its fence (code has no lazy lines) and reads as any
				// line of the item's parent (a fence there opens anew, not in
				// the item).
				self.fence = None;
				self.leave_items(indent);
			} else {
				if indent >= fence.col
					&& indent - fence.col < 4
					&& closes_fence(trimmed, fence.ch, fence.len)
				{
					self.fence = None;
				}
				return None;
			}
		}
		if let Some(fence) = self.math {
			if fence.closes(body.trim_start_matches([' ', '\t'])) {
				self.math = None;
			}
			return None;
		}
		if let Some(kind) = self.html {
			if kind.ends_at(body) {
				self.html = None;
			}
			return None;
		}
		if body.trim().is_empty() {
			self.blank = true;
			return None;
		}
		let indent = indent_width(body);
		let trimmed = body.trim_start();
		let after_blank = self.blank;
		let mut split = None;
		if self.blank && complete {
			let bare_fence = indent < 4 && fence_open(trimmed).is_some_and(|f| f.2.is_empty());
			let continues = !self.directives.is_empty()
				|| (indent < 4
					&& self
						.pane
						.is_some_and(|pane| directive::opener(trimmed).is_some_and(|o| o.name == pane)))
				|| (self.list && (indent >= 2 || list_item(body).is_some()))
				|| (self.code && indent >= 4)
				|| bare_fence;
			if !continues && begin > self.start {
				split = Some(self.start..begin);
				self.start = begin;
				self.list = false;
				self.items.clear();
				self.code = false;
			}
		}
		self.blank = false;
		self.pane = None;
		if indent < 4
			&& let Some(m) = directive::closer(trimmed)
			&& let Some(at) = directive::target(self.directives.iter().map(|d| d.0).enumerate(), m)
		{
			if at == 0 {
				let outer = self.directives[0].1;
				self.pane = matches!(
					outer,
					directive::Name::Tab | directive::Name::Column | directive::Name::Card
				)
				.then_some(outer);
			}
			self.directives.truncate(at);
		}
		if (indent < 4 || self.list)
			&& let Some(open) = directive::opener(list_item(body).map_or(trimmed, |(_, rest)| rest))
		{
			self.directives.push((open.colons, open.name));
		}
		if indent < 4 || self.list {
			if let Some((ch, len, info)) = fence_open(trimmed) {
				// In the innermost item it is indented to the content of, else
				// at the top level: a fence interrupts a paragraph, so it is no
				// lazy line of a deeper item.
				self.leave_items(indent);
				let col = self.items.last().copied().unwrap_or(0);
				let resume = if self.recover_svg && col == 0 && self.directives.is_empty() {
					block::svg_resume(self.src, self.at, info, ch, len)
				} else {
					None
				};
				self.fence = Some(Fence { ch, len, col, resume });
				return split;
			}
			if let Some((col, rest)) = list_item(body) {
				self.leave_items(indent);
				self.items.push(col);
				// A fence opening on the item's own line (`- ```diff`).
				if let Some((ch, len, _)) = fence_open(rest) {
					self.list = true;
					self.code = false;
					self.fence = Some(Fence { ch, len, col, resume: None });
					return split;
				}
			}
			if let Some(fence) = math::Fence::open(trimmed) {
				self.math = Some(fence);
				return split;
			}
			if let Some(kind) = HtmlBlock::start(trimmed)
				&& !kind.ends_at_blank()
				&& !kind.ends_at(trimmed)
			{
				self.html = Some(kind);
				return split;
			}
		}
		if indent < 4 {
			self.code = false;
			if list_item(body).is_some() {
				self.list = true;
			}
		} else if !self.list && (after_blank || begin == self.start) {
			self.code = true;
		}
		split
	}

	/// Closes the list items a line indented `indent` columns is not in.
	fn leave_items(&mut self, indent: usize) {
		while self.items.pop_if(|col| *col > indent).is_some() {}
	}
}

/// Leading indentation in columns (tabs to the next multiple of 4).
fn indent_width(line: &str) -> usize {
	let mut w = 0;
	for b in line.bytes() {
		match b {
			b' ' => w += 1,
			b'\t' => w += 4 - w % 4,
			_ => break,
		}
	}
	w
}

/// When `line` starts a list item (`-`, `*`, `+`, `1.`, `1)`): the column
/// its content starts at and that content.
fn list_item(line: &str) -> Option<(usize, &str)> {
	let t = line.trim_start();
	let rest = if let Some(r) = t.strip_prefix(['-', '*', '+']) {
		r
	} else {
		let digits = t.bytes().take_while(u8::is_ascii_digit).count();
		if digits == 0 || digits > 9 {
			return None;
		}
		t[digits..].strip_prefix(['.', ')'])?
	};
	if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
		return None;
	}
	let marker = indent_width(line) + t.len() - rest.len();
	let content = rest.trim_start();
	// One to four spaces after the marker; five or more (or none before the
	// line end) count as one, the rest being the item's indented code.
	let gap = indent_width(rest);
	let gap = if content.is_empty() || gap > 4 {
		1
	} else {
		gap
	};
	Some((marker + gap, content))
}

/// A fence opener (```` ``` ```` or `~~~`, 3 or more): its character,
/// length and info string.
fn fence_open(trimmed: &str) -> Option<(u8, usize, &str)> {
	let ch = *trimmed
		.as_bytes()
		.first()
		.filter(|c| matches!(c, b'`' | b'~'))?;
	let n = trimmed.bytes().take_while(|&c| c == ch).count();
	let info = trimmed[n..].trim();
	// A backtick fence's info string holds no backtick.
	(n >= 3 && !(ch == b'`' && info.contains('`'))).then_some((ch, n, info))
}

/// Whether `line` closes a fence of `n` × `ch`.
fn closes_fence(line: &str, ch: u8, n: usize) -> bool {
	let t = line.trim();
	t.len() >= n && t.bytes().all(|c| c == ch)
}

/// The link reference definitions of a whole document, by normalized label
/// (the first definition of a label wins), owned so they outlive the
/// source they were read from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Definitions {
	/// Label → destination and title, decoded.
	map: HashMap<String, (String, Option<String>)>,
}

impl Definitions {
	/// Whether there are none.
	pub fn is_empty(&self) -> bool {
		self.map.is_empty()
	}

	/// How many labels are defined.
	pub fn len(&self) -> usize {
		self.map.len()
	}

	/// Adds the definitions of a later part of the document (an earlier
	/// definition of a label wins).
	pub fn append(&mut self, later: Self) {
		if self.map.is_empty() {
			self.map = later.map;
			return;
		}
		for (label, target) in later.map {
			self.map.entry(label).or_insert(target);
		}
	}

	/// The destination and title for a normalized label.
	pub(crate) fn get(&self, label: &str) -> Option<(&str, Option<&str>)> {
		self
			.map
			.get(label)
			.map(|(href, title)| (href.as_str(), title.as_deref()))
	}

	/// Records a definition unless its label is already defined.
	pub(crate) fn define(&mut self, label: String, href: String, title: Option<String>) {
		self.map.entry(label).or_insert((href, title));
	}
}

/// The link reference definitions of `src`, exactly as a whole parse finds
/// them.
///
/// The chunks ([`chunk_iter`]) that contain `]:` are block-parsed (no
/// inline parsing), the rest skipped. For one chunk it gives that
/// chunk's definitions, so a view can keep them per chunk and
/// [`Definitions::append`] them in order.
pub fn definitions(src: &str) -> Definitions {
	Options::default().definitions(src)
}

impl Options {
	/// Like [`definitions`], using the same fence boundaries as this parse.
	pub fn definitions(&self, src: &str) -> Definitions {
		let finder = memmem::Finder::new(b"]:");
		let bytes = src.as_bytes();
		let mut defs = Definitions::default();
		let Some(mut hit) = finder.find(bytes) else {
			return defs;
		};
		for chunk in self.chunk_iter(src) {
			if hit >= chunk.end {
				continue;
			}
			defs.append(block::definitions(&src[chunk.clone()], self));
			match finder.find(&bytes[chunk.end..]) {
				Some(next) => hit = chunk.end + next,
				None => break,
			}
		}
		defs
	}
}
