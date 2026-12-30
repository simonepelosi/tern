//! The bridge between the tree and the file's text (the contract's
//! "source of truth while editing is the tree"): [`Source`] knows where
//! every top-level block of the document sits in the Markdown, so
//!
//! - an editor transaction becomes the few text edits that re-write only the
//!   top-level blocks it touched ([`Source::write_tr`]): every other block, and
//!   the separators around the touched ones while they still separate them the
//!   same way, keep their bytes;
//! - an outside text change (Source mode, undo, a remote edit, a reload)
//!   re-reads only the top-level blocks it touched, widened to the parser's
//!   chunk sync points ([`crate::chunk_iter`]) so a fence or HTML block
//!   re-reads whole, and swaps them into the tree with one [`Step::Replace`]
//!   ([`Source::read_edits`]);
//! - a tree position and a source offset map both ways ([`Source::offset_of`],
//!   [`Source::pos_of`]).
//!
//! # Separators
//!
//! The bytes between two top-level blocks are kept while they still
//! separate the new neighbours as the writer would: the writer puts one line
//! ending between two empty paragraphs and a blank line between anything
//! else (nothing before the first block; after the last, the document's
//! final line ending, or one line ending after an empty paragraph). A kept
//! separator must sit between blocks of the same emptiness on either side
//! as before (the empty-paragraph conventions count the empty lines), and
//! one without a blank line must still be a line the right block can
//! follow on (`follows`: a heading after a heading, a list interrupting a
//! paragraph). Separators holding anything but whitespace (link reference
//! definitions) are always kept. A list written right before another list of
//! its type and marker takes the other marker (as the whole-document writer
//! does), so the untouched list after a re-written run is re-written too
//! when they would join.
//!
//! # Index
//!
//! The spans are stored as each block's separator length and span length in
//! a Fenwick tree, so the offset of a block and the block at an offset take
//! O(log n), and a re-written block shifts every block after it in
//! O(log n). Inserting or removing top-level blocks rebuilds the tree
//! (O(n) integer adds, as the document's own top-level fragment does).
//! Each block also records whether a chunk starts at it (a sync point) and
//! what its bytes hold that reaches past it (`Reach`).
//!
//! # Whole re-reads
//!
//! A part of a document parses on its own as the whole does there only
//! while nothing reaches across it, so [`Source::read_edits`] re-reads the
//! whole document (O(document), for rare documents and edits) when:
//!
//! - an edit adds, removes or changes a link reference definition (every
//!   reference resolves against the whole document's);
//! - the document or the re-read region has a bare fence left open after
//!   pairing its fences, which omp's orphan-fence repair may drop by what comes
//!   anywhere before and after it; or an edit changes the region's fence lines
//!   (pairing is document-wide; the index then re-pairs them), or its
//!   display-math delimiter lines (`$$`, `\[`, `\]`);
//! - the document has a lone `\r` line ending (chunks end lines at `\n` only,
//!   the parser at either).
//!
//! Otherwise the region is read with the chunk after it, which must read as
//! before; while it does not (something the edit opened runs on), it joins
//! the region and the next chunk is read too. On the writing side, when new
//! fence lines would leave a bare fence unpaired in a document that had none,
//! or an edit in a document with one changes whether the repair drops it, the
//! whole document is written (unchanged blocks from their sources, so the
//! edits stay small).

use std::{borrow::Cow, ops::Range};

use memchr::memmem;

use super::{
	Style, line_end, line_start, next_line,
	parse::{Anchor, front_matter, parse, parse_anchored, parse_part},
	write::{follows, is_empty, source_stands, write_run, write_run_ending},
};
use crate::{
	AtomKind, BlockKind, Definitions, Run, RunKind, SourceMap,
	block::{drops_orphan_fence, may_drop_orphan_fence},
	chunk_iter, definitions,
	edit::{
		model::{Attrs, Fence, Fragment, Node, NodeType, Slice},
		transform::{Mappable, Mapping, Step, Transform},
	},
};

#[cfg(test)]
mod tests;

/// A replacement of a byte range of the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
	/// The bytes replaced (offsets into the source before the edits).
	pub range: Range<usize>,
	/// What replaces them.
	pub text:  String,
}

/// What a piece of source holds that reaches past its own blocks: link
/// reference definitions (every reference resolves against the whole
/// document's) and fence lines (omp's orphan-fence repair pairs the
/// fences of the whole document, see `block::orphan_fence`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Reach {
	/// It holds `]:` (it may define a link reference).
	defs:    bool,
	/// Its fence lines (up to three spaces, three or more backticks or
	/// tildes), as the orphan-fence repair counts them.
	fences:  u32,
	/// Its lines opening or closing display math (`$$`, `\[`, `\]` first),
	/// which pair across chunks as fences do.
	math:    u32,
	/// Its lone `\r` line endings ([`chunk_iter`] ends lines at `\n` only,
	/// the parser at either).
	lone_cr: u32,
}

impl Reach {
	/// What `s` holds.
	fn of(s: &str) -> Self {
		let mut out = Self {
			defs:    memmem::find(s.as_bytes(), b"]:").is_some(),
			fences:  0,
			math:    0,
			lone_cr: 0,
		};
		out.fences = fence_lines(s).count() as u32;
		out.math = math_lines(s).count() as u32;
		let b = s.as_bytes();
		out.lone_cr = memchr::memchr_iter(b'\r', b)
			.filter(|&k| b.get(k + 1) != Some(&b'\n'))
			.count() as u32;
		out
	}

	/// Both together.
	const fn and(self, other: Self) -> Self {
		Self {
			defs:    self.defs || other.defs,
			fences:  self.fences + other.fences,
			math:    self.math + other.math,
			lone_cr: self.lone_cr + other.lone_cr,
		}
	}
}

/// The fence lines of `s` as the orphan-fence repair reads them (up to three
/// spaces, then three or more backticks or tildes), lines ending at `\n`,
/// `\r\n` or `\r`.
fn fence_lines(s: &str) -> impl Iterator<Item = &str> {
	s.split(['\n', '\r']).filter(|line| {
		let rest = line.trim_start_matches(' ');
		line.len() - rest.len() <= 3
			&& rest.as_bytes().first().is_some_and(|&ch| {
				matches!(ch, b'`' | b'~') && rest.bytes().take_while(|&c| c == ch).count() >= 3
			})
	})
}

/// The lines of `s` that may open or close display math: up to three
/// spaces, then `$$`, `\[` or `\]`.
fn math_lines(s: &str) -> impl Iterator<Item = &str> {
	s.split(['\n', '\r']).filter(|line| {
		let rest = line.trim_start_matches(' ');
		line.len() - rest.len() <= 3
			&& (rest.starts_with("$$") || rest.starts_with("\\[") || rest.starts_with("\\]"))
	})
}

/// One top-level block's place in the source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Entry {
	/// Bytes between the previous block's end (or the source's start) and
	/// this block's start.
	lead:       usize,
	/// The span's length.
	len:        usize,
	/// A [`chunk_iter`] chunk starts where the block starts (a sync point of
	/// the parser: the source from there parses on its own).
	sync:       bool,
	/// What the separator before it holds.
	lead_holds: Reach,
	/// What its span holds.
	span_holds: Reach,
}

/// The top-level spans: [`Entry`]s with a Fenwick tree over `lead + len`.
#[derive(Clone, Debug)]
struct Index {
	/// The blocks in order.
	entries:    Vec<Entry>,
	/// Fenwick tree (1-based) over each entry's `lead + len`.
	tree:       Vec<usize>,
	/// Bytes after the last block's end.
	tail:       usize,
	/// What the tail holds.
	tail_holds: Reach,
}

impl Index {
	/// An index over `entries`.
	fn new(entries: Vec<Entry>, tail: usize, tail_holds: Reach) -> Self {
		let mut index = Self { entries, tree: Vec::new(), tail, tail_holds };
		index.build();
		index
	}

	/// Rebuilds the Fenwick tree (O(n)).
	fn build(&mut self) {
		let n = self.entries.len();
		self.tree.clear();
		self.tree.resize(n + 1, 0);
		for (i, e) in self.entries.iter().enumerate() {
			let k = i + 1;
			self.tree[k] += e.lead + e.len;
			let parent = k + k.isolate_lowest_one();
			if parent <= n {
				let v = self.tree[k];
				self.tree[parent] += v;
			}
		}
	}

	/// How many blocks there are.
	const fn len(&self) -> usize {
		self.entries.len()
	}

	/// The sum of `lead + len` of the first `i` blocks: the end of block
	/// `i - 1` (0 for none).
	fn prefix(&self, i: usize) -> usize {
		let mut k = i;
		let mut sum = 0;
		while k > 0 {
			sum += self.tree[k];
			k &= k - 1;
		}
		sum
	}

	/// Where block `i` starts.
	fn start(&self, i: usize) -> usize {
		self.prefix(i) + self.entries[i].lead
	}

	/// Where block `i` ends.
	fn end(&self, i: usize) -> usize {
		self.prefix(i + 1)
	}

	/// The source's length.
	fn total(&self) -> usize {
		self.prefix(self.len()) + self.tail
	}

	/// The first block ending at or after `off` (the block holding `off`,
	/// or the one after the separator holding it); the block count when
	/// `off` is past the last block's end.
	fn after(&self, off: usize) -> usize {
		let n = self.len();
		let mut at = 0;
		let mut rem = off;
		let mut step = n.isolate_highest_one();
		while step > 0 {
			let k = at + step;
			if k <= n && self.tree[k] < rem {
				at = k;
				rem -= self.tree[k];
			}
			step >>= 1;
		}
		at
	}

	/// Sets entry `i` (O(log n)).
	fn set(&mut self, i: usize, e: Entry) {
		let old = self.entries[i];
		self.entries[i] = e;
		let (add, sub) = (e.lead + e.len, old.lead + old.len);
		let mut k = i + 1;
		while k < self.tree.len() {
			self.tree[k] = self.tree[k] + add - sub;
			k += k.isolate_lowest_one();
		}
	}

	/// Replaces entries `range` with `new` (O(log n) each when the count
	/// stays, a rebuild when it changes).
	fn splice(&mut self, range: Range<usize>, new: Vec<Entry>) {
		if new.len() == range.len() {
			for (i, e) in range.zip(new) {
				self.set(i, e);
			}
		} else {
			self.entries.splice(range, new);
			self.build();
		}
	}
}

/// The entries of blocks at `spans` (offsets into `src`, ascending, all
/// after `from`, the previous block's end), not sync points; and the end of
/// the last.
fn entries_of(src: &str, from: usize, spans: &[Range<usize>]) -> (Vec<Entry>, usize) {
	let mut at = from;
	let mut out = Vec::with_capacity(spans.len());
	for s in spans {
		out.push(Entry {
			lead:       s.start - at,
			len:        s.len(),
			sync:       false,
			lead_holds: Reach::of(&src[at..s.start]),
			span_holds: Reach::of(&src[s.clone()]),
		});
		at = s.end;
	}
	(out, at)
}

/// Marks as sync points the entries (spans `spans`) whose start is one of
/// `starts` (ascending), and only those.
fn mark_sync(entries: &mut [Entry], spans: &[Range<usize>], starts: &[usize]) {
	let mut k = 0;
	for (e, s) in entries.iter_mut().zip(spans) {
		while k < starts.len() && starts[k] < s.start {
			k += 1;
		}
		e.sync = starts.get(k) == Some(&s.start);
	}
}

/// Which way a block counts for separators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
	/// The document's start or end.
	Edge,
	/// An empty paragraph (its empty line).
	Empty,
	/// Anything else.
	Block,
}

/// How `node` (none: the document's edge) counts for separators.
fn side(node: Option<&Node>) -> Side {
	match node {
		None => Side::Edge,
		Some(n) if is_empty(n) => Side::Empty,
		Some(_) => Side::Block,
	}
}

/// Whether `s` is only whitespace (blank lines).
fn blank(s: &str) -> bool {
	s.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
}

/// Whether separator `s` (a line ending, then whole lines) holds a blank
/// line: more than one line ending.
fn holds_blank_line(s: &str) -> bool {
	xutf::lines_str(s, xutf::LineEnds::Universal)
		.filter(|line| !line.end().is_empty())
		.nth(1)
		.is_some()
}

/// `s` without its first line ending.
fn after_first_eol(s: &str) -> &str {
	s.strip_prefix("\r\n")
		.or_else(|| s.strip_prefix(['\n', '\r']))
		.unwrap_or(s)
}

/// Whether child `i` of the top level `content` keeps its bytes where it
/// is: anything but a code block whose source the writer would not reuse
/// there (a fence the document's end closed with blocks after it, indented
/// code right after a list).
fn stands(content: &Fragment, i: usize) -> bool {
	let node = content.child(i);
	if node.kind() != NodeType::CodeBlock || node.source().is_none() {
		return true;
	}
	// The writer's: the last block that is not an empty paragraph.
	let after_list = content
		.iter()
		.take(i)
		.rev()
		.find(|n| !is_empty(n))
		.is_some_and(|n| list_marker(n).is_some());
	let fenced = !matches!(node.attrs(), Attrs::Code { fence: Fence::Indented, .. });
	(fenced && i + 1 == content.child_count()) || source_stands(node, after_list)
}

/// Whether `line` could be a table's delimiter row: nothing but pipes,
/// dashes, colons and blanks, with a dash.
fn delimiter_like(line: &str) -> bool {
	line.contains('-')
		&& line
			.bytes()
			.all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

/// A list's type and marker (bullet or delimiter), as the writer tells
/// lists that would join apart.
fn list_marker(node: &Node) -> Option<(NodeType, u8)> {
	match node.attrs() {
		Attrs::BulletList { bullet, .. } => Some((node.kind(), *bullet)),
		Attrs::OrderedList { delim, .. } => Some((node.kind(), *delim)),
		_ => None,
	}
}

/// One re-written run of top-level blocks.
#[derive(Debug)]
struct Patch {
	/// The old bytes replaced: from the end of the untouched block before
	/// the run (or the source's start) to the start of the one after it (or
	/// the source's end).
	old:    Range<usize>,
	/// The new bytes.
	text:   String,
	/// The old blocks replaced (indices).
	blocks: Range<usize>,
	/// The new blocks (indices into the new document).
	nodes:  Range<usize>,
	/// The new blocks' spans in [`Self::text`].
	spans:  Vec<Range<usize>>,
	/// The first byte of [`Self::text`] that differs from the old bytes.
	diff:   usize,
}

/// The source after a set of [`Patch`]es, read by new offsets.
struct Patched<'a> {
	/// The new source's pieces in order: old text between patches and the
	/// patches' texts, each with its new offset.
	pieces: Vec<(usize, &'a str)>,
	/// The new length.
	len:    usize,
}

impl<'a> Patched<'a> {
	/// `src` after `patches` (ascending).
	fn new(src: &'a str, patches: &'a [Patch]) -> Self {
		let mut pieces = Vec::with_capacity(patches.len() * 2 + 1);
		let (mut old_at, mut len) = (0, 0);
		for p in patches {
			for text in [&src[old_at..p.old.start], p.text.as_str()] {
				pieces.push((len, text));
				len += text.len();
			}
			old_at = p.old.end;
		}
		let rest = &src[old_at..];
		pieces.push((len, rest));
		Self { pieces, len: len + rest.len() }
	}

	/// The pieces from the one holding new offset `from` on.
	fn pieces_from(&self, from: usize) -> &[(usize, &'a str)] {
		let first = self
			.pieces
			.partition_point(|(at, text)| at + text.len() <= from);
		&self.pieces[first..]
	}

	/// `range` of the new source.
	fn slice(&self, range: Range<usize>) -> Cow<'a, str> {
		let mut parts: Vec<&'a str> = Vec::new();
		for &(at, text) in self.pieces_from(range.start) {
			if at >= range.end {
				break;
			}
			let r = clip(at..at + text.len(), &range);
			if !r.is_empty() {
				parts.push(&text[r.start - at..r.end - at]);
			}
		}
		match parts.as_slice() {
			[] => Cow::Borrowed(""),
			[one] => Cow::Borrowed(one),
			many => Cow::Owned(many.concat()),
		}
	}

	/// Where the line holding new offset `from` ends, after its `\n`
	/// (`None` when it has none).
	fn line_after(&self, from: usize) -> Option<usize> {
		for &(at, text) in self.pieces_from(from) {
			let skip = from.saturating_sub(at);
			if let Some(k) = memchr::memchr(b'\n', &text.as_bytes()[skip..]) {
				return Some(at + skip + k + 1);
			}
		}
		None
	}
}

/// `a` clipped to `b` (an empty range at `a`'s start or end when they do
/// not meet).
fn clip(a: Range<usize>, b: &Range<usize>) -> Range<usize> {
	let start = a.start.max(b.start).min(a.end);
	let end = a.end.min(b.end).max(start);
	start..end
}

/// Whether the first line of `text`, as [`chunk_iter`] reads lines (to a
/// `\n`), ends within `text`.
fn line_done(text: &str) -> bool {
	memchr::memchr(b'\n', text.as_bytes()).is_some()
}

/// Where a document's blocks after its front matter parse from: the line
/// after the front matter's closing fence, or the start.
fn rest_of(src: &str, front: Option<Range<usize>>) -> usize {
	front.map_or_default(|span| {
		memchr::memchr(b'\n', &src.as_bytes()[span.end..]).map_or(src.len(), |k| span.end + k + 1)
	})
}

/// The ptr-unchanged runs between two documents: pairs of child ranges of
/// `before` and `after` whose children changed, in order; everything
/// between runs is the same nodes. `mapping` (before → after) realigns the
/// documents after a changed run.
fn diff(before: &Node, after: &Node, mapping: &Mapping) -> Vec<(Range<usize>, Range<usize>)> {
	let (old, new) = (before.content(), after.content());
	let (nb, na) = (old.child_count(), new.child_count());
	let mut inverse: Option<Inverse> = None;
	let mut runs = Vec::new();
	let (mut i, mut j, mut pos) = (0, 0, 0);
	while i < nb && j < na {
		if old.child(i).ptr_eq(new.child(j)) {
			pos += new.child(j).node_size();
			i += 1;
			j += 1;
			continue;
		}
		let (i0, j0) = (i, j);
		let inv = inverse.get_or_insert_with(|| Inverse::new(mapping));
		let mut found = None;
		let (mut jj, mut pa) = (j, pos);
		while jj < na {
			let pb = inv.map(pa);
			if pb <= old.size() {
				let (ii, at) = old.find_index(pb);
				if at == pb && ii >= i0 && ii < nb && old.child(ii).ptr_eq(new.child(jj)) {
					found = Some((ii, jj, pa));
					break;
				}
			}
			pa += new.child(jj).node_size();
			jj += 1;
		}
		if let Some((ii, jj, pa)) = found {
			runs.push((i0..ii, j0..jj));
			(i, j, pos) = (ii, jj, pa);
		} else {
			(i, j) = (nb, na);
			runs.push((i0..nb, j0..na));
		}
	}
	if i < nb || j < na {
		runs.push((i..nb, j..na));
	}
	runs
}

/// A transaction's mapping backwards, looked up by binary search when one
/// map holds it all: a replace-all's holds every match.
struct Inverse {
	/// The inverse mapping.
	mapping: Mapping,
	/// The new ranges of a lone map, ascending, each with how far the
	/// positions after it move.
	ranges:  Vec<(Range<usize>, isize)>,
}

impl Inverse {
	/// The inverse of `mapping`.
	fn new(mapping: &Mapping) -> Self {
		let mapping = mapping.invert();
		let mut ranges = Vec::new();
		if let [map] = mapping.maps() {
			map.for_each(|start, end, _, to| ranges.push((start..end, to as isize - end as isize)));
		}
		Self { mapping, ranges }
	}

	/// The old position of `pos` (after what was deleted there).
	fn map(&self, pos: usize) -> usize {
		if self.ranges.is_empty() {
			return self.mapping.map(pos, 1);
		}
		let i = self.ranges.partition_point(|(r, _)| r.end < pos);
		if self.ranges.get(i).is_some_and(|(r, _)| r.start <= pos) {
			return self.mapping.map(pos, 1);
		}
		let moved = i.checked_sub(1).map_or(0, |i| self.ranges[i].1);
		pos.strict_add_signed(moved)
	}
}

/// A document's top-level spans, conventions and link reference
/// definitions: what syncing its tree with its text needs.
#[derive(Debug)]
pub struct Source {
	/// The document's conventions.
	style:   Style,
	/// The top-level spans.
	index:   Index,
	/// The whole document's link reference definitions.
	defs:    Definitions,
	/// The document's lone `\r` line endings (see [`Reach::lone_cr`]).
	lone_cr: u32,
	/// The orphan-fence repair may drop a line of the document (after its
	/// front matter): a bare fence stays open after pairing its fences.
	orphans: bool,
	/// Bytes parsed, written or scanned (tests assert work stays local).
	#[cfg(test)]
	work:    std::cell::Cell<usize>,
}

impl Source {
	/// Parses `src` into a document and its source index.
	pub fn open(src: &str) -> (Node, Self) {
		let parsed = parse(src);
		let (mut entries, end) = entries_of(src, 0, &parsed.blocks);
		let front = (parsed.doc.first_child().map(Node::kind) == Some(NodeType::FrontMatter))
			.then(|| parsed.blocks[0].clone());
		let rest = rest_of(src, front);
		let starts: Vec<usize> = std::iter::once(rest)
			.chain(chunk_iter(&src[rest..]).skip(1).map(|c| c.start + rest))
			.collect();
		mark_sync(&mut entries, &parsed.blocks, &starts);
		let index = Index::new(entries, src.len() - end, Reach::of(&src[end..]));
		let lone_cr = index
			.entries
			.iter()
			.fold(index.tail_holds.lone_cr, |n, e| n + e.lead_holds.lone_cr + e.span_holds.lone_cr);
		let source = Self {
			lone_cr,
			orphans: may_drop_orphan_fence(&src[rest..]),
			style: parsed.style,
			index,
			defs: definitions(&src[rest..]),
			#[cfg(test)]
			work: std::cell::Cell::new(0),
		};
		(parsed.doc, source)
	}

	/// The document's conventions.
	pub const fn style(&self) -> &Style {
		&self.style
	}

	/// The source's length.
	pub fn len(&self) -> usize {
		self.index.total()
	}

	/// Whether the source is empty.
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// Counts `n` bytes of work.
	#[cfg(test)]
	fn count(&self, n: usize) {
		self.work.update(|work| work + n);
	}

	/// Counts `n` bytes of work (in tests).
	#[cfg(not(test))]
	#[allow(clippy::unused_self, reason = "work is counted in tests only")]
	const fn count(&self, _: usize) {}

	/// The span of top-level block `i`.
	fn span(&self, i: usize) -> Range<usize> {
		let start = self.index.start(i);
		start..start + self.index.entries[i].len
	}

	/// The text edits that turn `src` (the text this index describes,
	/// holding `before`) into the Markdown of `after`, the document a
	/// transaction made of `before` (`mapping`: its steps' maps).
	///
	/// Only the top-level blocks the transaction changed (by identity) are
	/// written, with `write_run` (unchanged textblocks inside them keep
	/// their sources); the separators around them are kept as the module
	/// docs say. The edits are ascending, non-overlapping ranges of `src`,
	/// trimmed to the bytes that differ; the index then describes the new
	/// text.
	pub fn write_tr(
		&mut self,
		before: &Node,
		after: &Node,
		mapping: &Mapping,
		src: &str,
	) -> Vec<TextEdit> {
		let _span = tracing::trace_span!("markdown_edit_write_tr").entered();
		debug_assert_eq!(before.child_count(), self.index.len(), "the index describes `before`");
		debug_assert_eq!(src.len(), self.index.total(), "the index describes `src`");
		if before.ptr_eq(after) {
			return Vec::new();
		}
		// A document of one empty paragraph may be a blank one (spaces on its
		// lines, no empty-paragraph convention): write it whole.
		let runs = if before.child_count() == 1 && before.first_child().is_some_and(is_empty) {
			vec![(0..1, 0..after.child_count())]
		} else {
			diff(before, after, mapping)
		};
		let mut patches = self.patches(before, after, src, runs);
		// The orphan-fence repair reads the whole text: new fence lines next
		// to untouched ones may leave a bare fence unpaired, and in a document
		// with one, an edit anywhere (a heading after it deleted) may decide
		// it differently. Then the whole document is written (sources keep
		// the bytes; a dropped fence is in no block).
		let fences = || {
			patches
				.iter()
				.any(|p| !fence_lines(&src[p.old.clone()]).eq(fence_lines(&p.text)))
		};
		if self.orphans || fences() {
			let mut text = String::with_capacity(src.len());
			let mut at = 0;
			for p in &patches {
				text.push_str(&src[at..p.old.start]);
				text.push_str(&p.text);
				at = p.old.end;
			}
			text.push_str(&src[at..]);
			self.count(text.len());
			let rest = front_matter(&text).map_or_default(|f| f.rest);
			let whole = if self.orphans {
				let was = front_matter(src).map_or_default(|f| f.rest);
				drops_orphan_fence(&src[was..]) != drops_orphan_fence(&text[rest..])
			} else {
				may_drop_orphan_fence(&text[rest..])
			};
			if whole {
				let all = vec![(0..before.child_count(), 0..after.child_count())];
				patches = self.patches(before, after, src, all);
			}
		}
		let mut edits = Vec::with_capacity(patches.len());
		for p in &patches {
			let old = &src[p.old.clone()];
			if old != p.text {
				let (pre, suf) = trim(old, &p.text);
				edits.push(TextEdit {
					range: p.old.start + pre..p.old.end - suf,
					text:  p.text[pre..p.text.len() - suf].to_owned(),
				});
			}
		}
		self.apply(after, src, &patches);
		edits
	}

	/// Plans the re-written runs.
	fn patches(
		&self,
		before: &Node,
		after: &Node,
		src: &str,
		runs: Vec<(Range<usize>, Range<usize>)>,
	) -> Vec<Patch> {
		let new = after.content();
		let na = new.child_count();
		let mut out: Vec<Patch> = Vec::with_capacity(runs.len());
		let mut runs = runs.into_iter().peekable();
		while let Some((mut b, mut a)) = runs.next() {
			loop {
				// Untouched code whose source stops reading back as it next to
				// the run: a fence the document's end closed, now followed by
				// blocks; indented code a list now precedes.
				if a.start > 0 && a.start < na && !stands(new, a.start - 1) {
					a.start -= 1;
					b.start -= 1;
				}
				if a.end < na && a.end > 0 && !stands(new, a.end) {
					a.end += 1;
					b.end += 1;
					continue;
				}
				if let Some(prev) = out.pop_if(|p| p.nodes.end >= a.start) {
					(a.start, b.start) = (prev.nodes.start, prev.blocks.start);
					continue;
				}
				let (text, spans, list) = self.write_nodes(after, a.clone());
				let (text, spans) = self.keep_between(before, after, src, &b, &a, text, spans);
				// The untouched list after the run joins a list it ends with:
				// re-write it with the other marker.
				let mut k = a.end;
				while k < na && is_empty(new.child(k)) {
					k += 1;
				}
				// A run right after (only empty paragraphs between) is written
				// with this one: its first list's marker depends on this one's
				// last.
				let next = runs.peek().is_some_and(|(_, nr)| nr.start <= k);
				// An untouched block after it that is indented (its first line)
				// would continue the list the run ends with, whose items' content
				// column the writer may have moved.
				let indented = || {
					let s = self.index.start(b.end + (k - a.end));
					src[line_start(src, s)..].starts_with([' ', '\t'])
				};
				let joins = k < na
					&& list.is_some()
					&& (list_marker(new.child(k)) == list || (!next && indented()));
				if next || joins {
					// Blocks up to `k` are untouched unless a run holds them.
					let reach = if next {
						k
					} else {
						b.end += k + 1 - a.end;
						a.end = k + 1;
						a.end
					};
					while let Some((nb, nr)) = runs.next_if(|(_, nr)| nr.start <= reach) {
						b.end = nb.end;
						a.end = nr.end;
					}
					continue;
				}
				out.push(self.patch(before, after, src, b, a, text, spans));
				break;
			}
		}
		out
	}

	/// Writes the new blocks `a` of `after` after the block before them;
	/// their text, spans and the list a next block would join.
	fn write_nodes(
		&self,
		after: &Node,
		a: Range<usize>,
	) -> (String, Vec<Range<usize>>, Option<(NodeType, u8)>) {
		let new = after.content();
		let mut p = a.start;
		while p > 0 && is_empty(new.child(p - 1)) {
			p -= 1;
		}
		let prev = p.checked_sub(1).map(|i| new.child(i));
		let ends = a.end == new.child_count();
		let nodes: Vec<Node> = a.map(|j| new.child(j).clone()).collect();
		let mut text = String::new();
		let (spans, list) = if ends {
			write_run_ending(prev, &nodes, &self.style, &mut text)
		} else {
			write_run(prev, &nodes, &self.style, &mut text)
		};
		self.count(text.len());
		(text, spans, list)
	}

	/// Puts the separators old blocks `b` of `before` had between them back
	/// into `run`, the text (spans `spans`) of as many new blocks `a` of
	/// `after`, where they still separate them.
	#[expect(clippy::too_many_arguments, reason = "one run's whole description")]
	fn keep_between(
		&self,
		before: &Node,
		after: &Node,
		src: &str,
		b: &Range<usize>,
		a: &Range<usize>,
		run: String,
		spans: Vec<Range<usize>>,
	) -> (String, Vec<Range<usize>>) {
		if a.len() != b.len() || a.len() < 2 {
			return (run, spans);
		}
		let ends_line = |t: &str| t.ends_with(['\n', '\r']);
		let (old, new) = (before.content(), after.content());
		let mut text = String::with_capacity(run.len());
		let mut kept = Vec::with_capacity(spans.len());
		let mut at = 0;
		for (k, span) in spans.iter().enumerate() {
			let written = &run[at..span.start];
			let sep = k.checked_sub(1).and_then(|p| {
				let end = self.index.end(b.start + p);
				if ends_line(&run[..at]) != ends_line(&src[..end]) {
					return None;
				}
				// The spaces around it were the old blocks', as in `patch`.
				let sep = src[end..self.index.start(b.start + k)].trim_matches([' ', '\t']);
				let (l0, r0) = (old.child(b.start + p), old.child(b.start + k));
				let (l, r) = (Some(new.child(a.start + p)), Some(new.child(a.start + k)));
				let r_line = &run[span.start..line_end(&run, span.start)];
				let sep = self.keep(sep, (side(Some(l0)), side(Some(r0))), l, r, r_line)?;
				Some(self.pad(sep, l, r))
			});
			text.push_str(sep.as_deref().unwrap_or(written));
			let start = text.len();
			text.push_str(&run[span.clone()]);
			kept.push(start..text.len());
			at = span.end;
		}
		text.push_str(&run[at..]);
		(text, kept)
	}

	/// Separator `sep` between `l` and `r`: one holding definitions keeps a
	/// blank line next to an empty paragraph (the empty line between blank
	/// lines it is).
	fn pad(&self, sep: Cow<'_, str>, l: Option<&Node>, r: Option<&Node>) -> String {
		let eol = self.style.eol;
		let mut out = sep.into_owned();
		if !blank(&out) {
			if side(r) == Side::Empty && !(out.ends_with("\n\n") || out.ends_with("\n\r\n")) {
				out.push_str(eol);
			}
			if side(l) == Side::Empty && !after_first_eol(&out).starts_with(['\n', '\r']) {
				out.insert_str(0, eol);
			}
		}
		out
	}

	/// The patch re-writing old blocks `b` of `before` as new blocks `a` of
	/// `after` (written as `run`, spans `spans`), separators chosen.
	#[expect(clippy::too_many_arguments, reason = "one run's whole description")]
	fn patch(
		&self,
		before: &Node,
		after: &Node,
		src: &str,
		b: Range<usize>,
		a: Range<usize>,
		run: String,
		spans: Vec<Range<usize>>,
	) -> Patch {
		let (old, new) = (before.content(), after.content());
		let (nb, na) = (old.child_count(), new.child_count());
		let from = if b.start > 0 {
			self.index.end(b.start - 1)
		} else {
			0
		};
		let to = if b.end < nb {
			self.index.start(b.end)
		} else {
			self.index.total()
		};
		let l = b.start.checked_sub(1).map(|i| old.child(i));
		let r = (b.end < nb).then(|| old.child(b.end));
		let (nl, nr) =
			(a.start.checked_sub(1).map(|i| new.child(i)), (a.end < na).then(|| new.child(a.end)));
		let (first, last) = (
			(!a.is_empty()).then(|| new.child(a.start)),
			(!a.is_empty()).then(|| new.child(a.end - 1)),
		);
		// Whether the text before each separator already ends its last line
		// (a block whose last line is empty, as code a container closes).
		let ends_line = |t: &str| t.ends_with(['\n', '\r']);
		let l_open = ends_line(&src[..from]);
		let r_open = if a.is_empty() {
			l_open
		} else {
			ends_line(&run)
		};
		// The first lines of the blocks after the separators.
		let run_line = spans
			.first()
			.map_or_default(|s| &run[s.start..line_end(&run, s.start)]);
		let r_line = &src[to..line_end(src, to)];
		let (left, right): (Cow<'_, str>, Cow<'_, str>) = if nb == 1 && is_empty(old.child(0)) {
			// A blank document's separators follow no convention.
			(self.writer_sep(nl, first, false), self.writer_sep(last, nr, r_open))
		} else if b.is_empty() {
			let s = &src[from..to];
			let class = (side(l), side(r));
			match self.keep(s, class, nl, first, run_line) {
				Some(kept) => (kept, self.writer_sep(last, nr, r_open)),
				None => (
					self.writer_sep(nl, first, l_open),
					self.choose(&[(s, class)], last, nr, r_open, r_line),
				),
			}
		} else {
			let s_l = &src[from..self.index.start(b.start)];
			// Spaces ending the last old block's line outside its span (an
			// empty item's `- `) go with it.
			let s_r = src[self.index.end(b.end - 1)..to].trim_start_matches([' ', '\t']);
			let c_l = (side(l), side(Some(old.child(b.start))));
			let c_r = (side(Some(old.child(b.end - 1))), side(r));
			if a.is_empty() {
				let sep = match (blank(s_l), blank(s_r)) {
					(false, false) => Cow::Owned(format!("{s_l}{}", after_first_eol(s_r))),
					(false, true) => Cow::Borrowed(s_l),
					(true, false) => Cow::Borrowed(s_r),
					(true, true) => self.choose(&[(s_l, c_l), (s_r, c_r)], nl, nr, l_open, r_line),
				};
				(sep, Cow::Borrowed(""))
			} else {
				(
					self.choose(&[(s_l, c_l)], nl, first, l_open, run_line),
					self.choose(&[(s_r, c_r)], last, nr, r_open, r_line),
				)
			}
		};
		// Nothing but kept syntax (definitions) opens the document: its blank
		// lines would read as empty paragraphs.
		let left = match left {
			Cow::Borrowed(s) if nl.is_none() && !blank(s) => {
				let k = s.find(|c: char| !c.is_ascii_whitespace()).unwrap_or(0);
				Cow::Borrowed(&s[line_start(s, k)..])
			},
			other => other,
		};
		// The indentation an old block kept outside its span (an ATX
		// heading's) is not the written block's.
		let left = match left {
			Cow::Borrowed(s) if first.is_some() => Cow::Borrowed(s.trim_end_matches([' ', '\t'])),
			other => other,
		};
		// Nor are the spaces an old block's last line ended with outside its
		// span (an empty item's `- `): they would end the written one's.
		let right = match right {
			Cow::Borrowed(s) if last.is_some() => Cow::Borrowed(s.trim_start_matches([' ', '\t'])),
			other => other,
		};
		let (left, right) = match (blank(&left), blank(&right)) {
			(true, true) => (left, right),
			_ => (
				Cow::Owned(self.pad(left, nl, first.or(nr))),
				Cow::Owned(self.pad(right, last.or(nl), nr)),
			),
		};
		// The untouched block after keeps the indentation it had outside its
		// span (an ATX heading's), whichever separator comes before it now.
		let indent = &src[line_start(src, to)..to];
		let indent = if r.is_some() && indent.bytes().all(|b| b == b' ' || b == b'\t') {
			indent
		} else {
			""
		};
		let reindent =
			|sep: Cow<'_, str>| -> String { format!("{}{indent}", sep.trim_end_matches([' ', '\t'])) };
		let (left, right) = if r.is_none() {
			(left, right)
		} else if a.is_empty() {
			(Cow::Owned(reindent(left)), right)
		} else {
			(left, Cow::Owned(reindent(right)))
		};
		let mut text = String::with_capacity(left.len() + run.len() + right.len());
		text.push_str(&left);
		text.push_str(&run);
		text.push_str(&right);
		let shift = left.len();
		let spans = spans
			.into_iter()
			.map(|s| s.start + shift..s.end + shift)
			.collect();
		let diff = trim(&src[from..to], &text).0;
		Patch { old: from..to, text, blocks: b, nodes: a, spans, diff }
	}

	/// The first of `candidates` (old separators with the sides they were
	/// between) that still separates `l` and `r`, or the writer's
	/// separator (`open`: the text before it ends its last line).
	fn choose<'s>(
		&self,
		candidates: &[(&'s str, (Side, Side))],
		l: Option<&Node>,
		r: Option<&Node>,
		open: bool,
		r_line: &str,
	) -> Cow<'s, str> {
		candidates
			.iter()
			.find_map(|&(s, class)| self.keep(s, class, l, r, r_line))
			.unwrap_or_else(|| self.writer_sep(l, r, open))
	}

	/// `s` (an old separator between sides `class`) when it still separates
	/// `l` and `r` (`r_line`: the first line `r` is written on).
	fn keep<'s>(
		&self,
		s: &'s str,
		class: (Side, Side),
		l: Option<&Node>,
		r: Option<&Node>,
		r_line: &str,
	) -> Option<Cow<'s, str>> {
		let now = (side(l), side(r));
		// Empty paragraphs are empty lines between lines ending at once.
		let lines_only = || s.bytes().all(|b| b == b'\n' || b == b'\r');
		let ok = !blank(s)
			|| (class == now
				&& match (l, r) {
					// Right after a line, a line that reads as a table's
					// delimiter row makes that line a table header.
					(Some(l), Some(r)) if now == (Side::Block, Side::Block) => {
						holds_blank_line(s) || (follows(l, r) && !delimiter_like(r_line))
					},
					_ if now.0 == Side::Empty || now.1 == Side::Empty => lines_only(),
					_ => true,
				});
		if !ok {
			return None;
		}
		// Kept definitions stay, but the blank lines before them count as
		// empty paragraphs after the block before: when that block turned
		// from an empty paragraph to another block or back, they are the
		// writer's (its line ending and one blank line) again.
		if !blank(s)
			&& class.0 != now.0
			&& class.0 != Side::Edge
			&& now.0 != Side::Edge
			&& let Some(text) = s.find(|c: char| !c.is_ascii_whitespace())
		{
			let line = line_start(s, text);
			if s[..line].contains(['\n', '\r']) {
				return Some(Cow::Owned(format!("{}{}", self.style.eol.repeat(2), &s[line..])));
			}
		}
		Some(Cow::Borrowed(s))
	}

	/// The separator the writer puts between `l` and `r` (none: the
	/// document's edge). `open`: the text before it ends its last line (a
	/// block whose last line is empty), whose line ending the writer does
	/// not repeat.
	fn writer_sep(&self, l: Option<&Node>, r: Option<&Node>, open: bool) -> Cow<'static, str> {
		let eol = self.style.eol;
		let open = open && side(l) == Side::Block;
		match (side(l), side(r)) {
			(Side::Edge, _) => Cow::Borrowed(""),
			(Side::Empty, Side::Edge) => Cow::Borrowed(eol),
			(Side::Block, Side::Edge) => Cow::Borrowed(if self.style.final_eol && !open {
				eol
			} else {
				""
			}),
			(Side::Empty, Side::Empty) => Cow::Borrowed(eol),
			_ if open => Cow::Borrowed(eol),
			_ => Cow::Owned(eol.repeat(2)),
		}
	}

	/// Updates the index for applied `patches` (of `src`, making `after`).
	fn apply(&mut self, after: &Node, src: &str, patches: &[Patch]) {
		// Spans, back to front so earlier indices hold.
		for p in patches.iter().rev() {
			let (entries, end) = entries_of(&p.text, 0, &p.spans);
			self.replace_entries(p.blocks.clone(), entries, &p.text[end..]);
		}
		// Sync points, front to back.
		let text = Patched::new(src, patches);
		debug_assert_eq!(after.child_count(), self.index.len());
		debug_assert_eq!(text.len, self.index.total());
		// The conventions follow the text (an empty paragraph written last
		// ends a text that had no final line ending with one).
		self.style.final_eol = text
			.pieces
			.iter()
			.rev()
			.find_map(|(_, t)| t.as_bytes().last())
			.is_some_and(|b| matches!(b, b'\n' | b'\r'));
		let front =
			(after.first_child().map(Node::kind) == Some(NodeType::FrontMatter)).then_some(());
		let mut shift: isize = 0;
		for p in patches {
			let at = (p.old.start as isize + shift) as usize;
			self.resync(&text, front.is_some(), p.nodes.clone(), at + p.diff);
			shift += p.text.len() as isize - p.old.len() as isize;
		}
		// Fence lines changed: re-pair them.
		if patches
			.iter()
			.any(|p| !fence_lines(&src[p.old.clone()]).eq(fence_lines(&p.text)))
		{
			let rest = match front {
				Some(()) if self.index.len() > 0 => {
					text.line_after(self.index.end(0)).unwrap_or(text.len)
				},
				_ => 0,
			};
			let whole = text.slice(rest..text.len);
			self.count(whole.len());
			self.orphans = may_drop_orphan_fence(&whole);
		}
	}

	/// Re-derives the sync points after new blocks `nodes` (indices)
	/// were written into `text`, its first changed byte at `edit`: scans
	/// chunks from the last sync point before the change to the first
	/// chunk start after it that falls on a block that was a sync point.
	fn resync(&mut self, text: &Patched<'_>, front: bool, nodes: Range<usize>, edit: usize) {
		let n = self.index.len();
		let mut at = None;
		let mut i = nodes.start;
		while i > 0 {
			i -= 1;
			if self.index.entries[i].sync {
				let s = self.index.start(i);
				if s < edit && text.line_after(s).is_some_and(|e| e <= edit) {
					at = Some(s);
					break;
				}
			}
		}
		let mut at = at.unwrap_or_else(|| {
			if front && n > 0 {
				text.line_after(self.index.end(0)).unwrap_or(text.len)
			} else {
				0
			}
		});
		let mut k = nodes.end;
		loop {
			while k < n && !self.index.entries[k].sync {
				k += 1;
			}
			let stop = if k < n {
				text.line_after(self.index.start(k)).unwrap_or(text.len)
			} else {
				text.len
			};
			let window = text.slice(at..stop);
			self.count(window.len());
			let starts: Vec<usize> = std::iter::once(at)
				.chain(
					chunk_iter(&window)
						.map(|c| c.end + at)
						.filter(|&e| e < stop),
				)
				.collect();
			let mut j = self.index.after(at);
			while j < n {
				let s = self.index.start(j);
				if s >= stop {
					break;
				}
				self.index.entries[j].sync = starts.binary_search(&s).is_ok();
				j += 1;
			}
			if k >= n || self.index.entries[k].sync {
				break;
			}
			at = starts.last().copied().unwrap_or(at);
			k += 1;
		}
	}

	/// Reads text edits into `tr`: `edits` are ascending, non-overlapping
	/// ranges of the old text (the one this index and `tr.doc()` describe),
	/// each replaced by the given byte count, making `new_src`.
	///
	/// Re-reads the affected parser chunks and applies one replace step
	/// (blocks that read back the same, sources included, stay). The index
	/// changes only after that step succeeds. If the old pair disagrees or the
	/// step cannot land exactly the indexed blocks, returns a fresh pair from
	/// `new_src` instead, leaving the transform and index alone.
	#[must_use]
	pub fn read_edits(
		&mut self,
		tr: &mut Transform,
		edits: &[(Range<usize>, usize)],
		new_src: &str,
	) -> Option<(Node, Self)> {
		let _span = tracing::trace_span!("markdown_edit_read_edits", edits = edits.len()).entered();
		let doc = tr.doc();
		let n = self.index.len();
		let old_len = self.index.total();
		let delta = edits
			.iter()
			.map(|(r, len)| *len as isize - r.len() as isize)
			.sum::<isize>();
		if doc.child_count() != n || old_len.checked_add_signed(delta) != Some(new_src.len()) {
			tracing::warn!("outside change's text and tree do not match the source index");
			return Some(Self::open(new_src));
		}
		let (first, last) = (edits.first()?, edits.last()?);
		let (o1, o2) = (first.0.start, last.0.end);
		let n2 = (o2 as isize + delta) as usize;
		let old_front = doc.first_child().map(Node::kind) == Some(NodeType::FrontMatter);
		let (mut ia, mut a) = self.sync_before(new_src, o1).unwrap_or((0, 0));
		let new_front = (a == 0 || !old_front && new_src.starts_with("---"))
			.then(|| front_matter(new_src))
			.flatten();
		if new_front.is_some() {
			(ia, a) = (0, 0);
		}
		let (mut b, mut ib, mut starts) =
			self.sync_after(new_src, a, new_front.as_ref().map_or(a, |f| f.rest), n2, delta);
		// Definitions or fence lines changed in the region (or fence lines
		// chunking does not read as fences, anywhere) may change how blocks
		// elsewhere read: re-read everything then.
		let held = self.held(ia, ib, a == 0);
		let holds = Reach::of(&new_src[a..b]);
		let mut shift: isize = 0;
		let fence_touched = edits.iter().any(|(r, len)| {
			let start = (r.start as isize + shift) as usize;
			shift += *len as isize - r.len() as isize;
			let lines = line_start(new_src, start)..line_end(new_src, start + len);
			let touched = Reach::of(&new_src[lines]);
			touched.fences > 0 || touched.math > 0
		});
		// The orphan-fence repair reads lines by the whole text's fences:
		// while it may drop one (in the document or the region), no part
		// parses on its own. Lone `\r`s end lines chunks do not end.
		let defs = (held.defs || holds.defs)
			.then(|| {
				let rest = front_matter(new_src).map_or_default(|f| f.rest);
				self.count(new_src.len());
				definitions(&new_src[rest..])
			})
			.filter(|defs| defs != &self.defs);
		let whole = self.orphans
			|| held.fences != holds.fences
			|| held.math != holds.math
			|| fence_touched
			|| self.lone_cr > 0
			|| holds.lone_cr > 0
			|| defs.is_some()
			|| may_drop_orphan_fence(&new_src[a..b]);
		if whole && (a, b) != (0, new_src.len()) {
			let rest = front_matter(new_src).map_or_default(|f| f.rest);
			self.count(new_src.len());
			(ia, a, ib, b) = (0, 0, n, new_src.len());
			starts = std::iter::once(rest)
				.chain(
					chunk_iter(&new_src[rest..])
						.map(|c| c.end + rest)
						.filter(|&e| e < new_src.len()),
				)
				.collect();
		}
		// Re-read, with the chunk after the region: while the edit changes how
		// that chunk reads (something the region opened runs on), it joins
		// the region and the next one is read too.
		let (mut nodes, mut spans) = loop {
			let (b2, ib2, more) = if b == new_src.len() {
				(b, ib, Vec::new())
			} else {
				self.sync_after(new_src, b, b, b + 1, delta)
			};
			let (nodes, mut spans) = parse_part(
				&new_src[a..b2],
				defs.as_ref().unwrap_or(&self.defs),
				a == 0,
				b2 == new_src.len(),
			);
			self.count(b2 - a);
			for s in &mut spans {
				*s = s.start + a..s.end + a;
			}
			if b2 == b {
				break (nodes, spans);
			}
			let k = spans.partition_point(|s| s.start < b);
			let unchanged = nodes.len() - k == ib2 - ib
				&& (ib..ib2).zip(k..).all(|(i, j)| {
					*doc.child(i) == nodes[j]
						&& self.index.start(i) as isize + delta == spans[j].start as isize
				});
			starts.extend(more);
			(b, ib) = (b2, ib2);
			if unchanged {
				break (nodes, spans);
			}
		};
		let doc_end = b == new_src.len();
		if a == 0 && doc_end && nodes.is_empty() {
			nodes.push(empty_paragraph());
			spans.push(0..0);
		}
		// Which old blocks read back the same (sources included; a block
		// without one, written by the writer, when the edits missed it).
		let olds: Vec<Range<usize>> = (ia..ib).map(|i| self.span(i)).collect();
		let missed = |r: &Range<usize>| r.end < o1 || r.start > o2;
		let same = |k: usize, node: &Node| {
			let old = doc.child(ia + k);
			old == node
				&& (old.source() == node.source() || (old.source().is_none() && missed(&olds[k])))
		};
		let (m, k) = (ib - ia, nodes.len());
		let mut pre = 0;
		while pre < m.min(k) && same(pre, &nodes[pre]) {
			pre += 1;
		}
		let mut suf = 0;
		while suf < m.min(k) - pre && same(m - 1 - suf, &nodes[k - 1 - suf]) {
			suf += 1;
		}
		let prev_end = if ia > 0 { self.index.end(ia - 1) } else { 0 };
		let (mut entries, end) = entries_of(new_src, prev_end, &spans);
		mark_sync(&mut entries, &spans, &starts);
		// Land the tree before committing the corresponding index splice.
		let checkpoint = tr.steps().len();
		if pre + suf != m || pre + suf != k {
			let content = doc.content();
			let from = content.offset(ia + pre);
			let to = content.offset(ib - suf);
			nodes.truncate(k - suf);
			drop(nodes.drain(..pre));
			let step = Step::replace(from, to, Slice::new(Fragment::from_vec(nodes), 0, 0));
			if let Err(e) = tr.step(step) {
				tracing::warn!("outside change did not apply to the tree: {e}");
				return Some(Self::open(new_src));
			}
		}
		if tr.doc().child_count() != n - m + entries.len() {
			tracing::warn!("outside change produced a different block count than its source");
			tr.truncate(checkpoint);
			return Some(Self::open(new_src));
		}
		self.replace_entries(ia..ib, entries, &new_src[end..b]);
		debug_assert_eq!(self.index.total(), new_src.len());
		if let Some(defs) = defs {
			self.defs = defs;
		}
		if a == 0 && doc_end {
			let rest = front_matter(new_src).map_or_default(|f| f.rest);
			self.orphans = may_drop_orphan_fence(&new_src[rest..]);
		}
		// All conventions are scanned on the first load; later edits only
		// change whether the text ends with a line ending.
		if old_len == 0 {
			self.count(new_src.len());
			self.style = parse(new_src).style;
		} else {
			self.style.final_eol = new_src.ends_with(['\n', '\r']);
		}
		None
	}

	/// What the old source held from block `ia` (from the source's start
	/// when `head`) to the start of block `ib` (the end when none).
	fn held(&self, ia: usize, ib: usize, head: bool) -> Reach {
		let entries = &self.index.entries;
		let mut out = entries
			.get(ib)
			.map_or(self.index.tail_holds, |e| e.lead_holds);
		for (i, e) in entries[ia..ib].iter().enumerate() {
			out = out.and(e.span_holds);
			if i > 0 || head {
				out = out.and(e.lead_holds);
			}
		}
		out
	}

	/// Replaces the entries of blocks `range` with `entries`, `rest` being
	/// the new separator after them (before the block after `range`, or the
	/// tail).
	fn replace_entries(&mut self, range: Range<usize>, mut entries: Vec<Entry>, rest: &str) {
		let n = self.index.len();
		let holds = Reach::of(rest);
		let gone = self.index.entries[range.clone()]
			.iter()
			.fold(0, |k, e| k + e.lead_holds.lone_cr + e.span_holds.lone_cr);
		let came = entries
			.iter()
			.fold(holds.lone_cr, |k, e| k + e.lead_holds.lone_cr + e.span_holds.lone_cr);
		if range.end < n {
			let mut r = self.index.entries[range.end];
			self.lone_cr = self.lone_cr - gone - r.lead_holds.lone_cr + came;
			r.lead = rest.len();
			r.lead_holds = holds;
			entries.push(r);
			self.index.splice(range.start..range.end + 1, entries);
		} else {
			self.lone_cr = self.lone_cr - gone - self.index.tail_holds.lone_cr + came;
			self.index.splice(range, entries);
			self.index.tail = rest.len();
			self.index.tail_holds = holds;
		}
	}

	/// The last sync point before `edit` whose line the edits leave whole:
	/// a sync point block whose first line ends before `edit` (its
	/// index and start).
	fn sync_before(&self, new_src: &str, edit: usize) -> Option<(usize, usize)> {
		let mut i = self.index.after(edit).min(self.index.len());
		while i > 0 {
			i -= 1;
			if self.index.entries[i].sync {
				let s = self.index.start(i);
				if s < edit && line_done(&new_src[s..edit]) {
					return Some((i, s));
				}
			}
		}
		None
	}

	/// Scans chunks of `new_src` from sync point `from` (region start `a`)
	/// to the first chunk start at or after `n2` that falls on an old block
	/// that was a sync point (shifted by `delta`): that start (or the end), the
	/// old block's index (or the block count) and the chunk starts in
	/// between.
	fn sync_after(
		&self,
		new_src: &str,
		a: usize,
		from: usize,
		n2: usize,
		delta: isize,
	) -> (usize, usize, Vec<usize>) {
		let n = self.index.len();
		debug_assert!(a == 0 || a == from, "only front matter moves the scan's start");
		let mut starts = vec![from];
		let mut scanned = from;
		for chunk in chunk_iter(&new_src[from..]) {
			let e = chunk.end + from;
			scanned = e;
			if e >= new_src.len() {
				break;
			}
			if e >= n2 {
				let old = (e as isize - delta) as usize;
				let j = self.index.after(old);
				if j < n && self.index.start(j) == old && self.index.entries[j].sync {
					self.count(e - from);
					return (e, j, starts);
				}
			}
			starts.push(e);
		}
		self.count(scanned - from);
		(new_src.len(), n, starts)
	}
}

/// Caret mapping.
impl Source {
	/// The source offset of document position `pos` (in `doc`, the document
	/// this index describes): inside text, the byte the caret sits before
	/// (at the end of a run of text, its end, before any syntax closing it);
	/// elsewhere, the offset of the nearest caret position after it (the
	/// last one at the end).
	pub fn offset_of(&self, doc: &Node, pos: usize) -> usize {
		let content = doc.content();
		let n = content.child_count();
		if n == 0 {
			return 0;
		}
		let (mut i, mut start) = content.find_index(pos.min(content.size()));
		if i == n {
			i = n - 1;
			start = content.offset(i);
		}
		let node = content.child(i);
		let rel = pos.min(content.size()) - start;
		let text = self.block_text(node);
		self.count(text.len());
		let blocks = self.textblocks(node, &text);
		let inner = if let Some(tb) = blocks
			.iter()
			.find(|t| t.start <= rel && rel <= t.start + t.size)
		{
			seg_offset(&tb.segs, rel - tb.start, tb.extent.end)
		} else if let Some(tb) = blocks.iter().find(|t| t.start > rel) {
			seg_offset(&tb.segs, 0, tb.extent.start)
		} else if let Some(tb) = blocks.last() {
			seg_offset(&tb.segs, tb.size, tb.extent.end)
		} else if rel == 0 {
			0
		} else {
			text.len()
		};
		self.index.start(i) + inner
	}

	/// The document position of source offset `offset` (see
	/// [`Self::offset_of`], its inverse on caret positions): inside text, the
	/// caret before the byte there; on hidden syntax (markers, prefixes,
	/// fences, separators), the nearest caret position after it (the last
	/// one past the end).
	pub fn pos_of(&self, doc: &Node, offset: usize) -> usize {
		let content = doc.content();
		let n = content.child_count();
		if n == 0 {
			return 0;
		}
		let i = self.index.after(offset.min(self.index.total()));
		let (i, o) = if i >= n {
			(n - 1, usize::MAX)
		} else {
			(i, offset.saturating_sub(self.index.start(i)))
		};
		let node = content.child(i);
		let text = self.block_text(node);
		self.count(text.len());
		let o = o.min(text.len());
		let blocks = self.textblocks(node, &text);
		let inner = if let Some(tb) = blocks
			.iter()
			.find(|t| t.extent.start <= o && o <= t.extent.end)
		{
			tb.start + seg_pos(&text, &tb.segs, o).min(tb.size)
		} else if let Some(tb) = blocks.iter().find(|t| t.extent.start > o) {
			tb.start
		} else if let Some(tb) = blocks.last() {
			tb.start + tb.size
		} else {
			0
		};
		content.offset(i) + inner
	}

	/// The Markdown of top-level block `node` as the source holds it: its
	/// source (an ATX heading's after its `#`s), or what the writer makes
	/// of it.
	fn block_text<'n>(&self, node: &'n Node) -> Cow<'n, str> {
		match (node.source(), node.attrs()) {
			(Some(src), Attrs::Heading { level, setext: false }) => {
				Cow::Owned(format!("{}{src}", "#".repeat(usize::from(*level))))
			},
			(Some(src), _) => Cow::Borrowed(src),
			(None, _) => {
				let mut out = String::new();
				write_run(None, std::slice::from_ref(node), &self.style, &mut out);
				Cow::Owned(out)
			},
		}
	}

	/// The textblocks of top-level block `node` (written as `text`) with
	/// their caret pieces, in document order.
	fn textblocks(&self, node: &Node, text: &str) -> Vec<Textblock> {
		if node.kind() == NodeType::FrontMatter {
			let body = next_line(text, 0);
			return vec![Textblock {
				start:  1,
				size:   node.content().size(),
				segs:   line_segs(text, body, &node.text_content()),
				extent: 0..text.len(),
			}];
		}
		if node.kind() == NodeType::HtmlBlock {
			// Its text is its source, whatever that reads as: typed into, it
			// can read as several blocks until the text is read again.
			return vec![Textblock {
				start:  1,
				size:   node.content().size(),
				segs:   line_segs(text, 0, &node.text_content()),
				extent: 0..text.len(),
			}];
		}
		if is_empty(node) {
			return vec![Textblock { start: 1, size: 0, segs: vec![point(0)], extent: 0..0 }];
		}
		let mut tree: Vec<(Node, usize)> = Vec::new();
		if node.is_textblock() {
			tree.push((node.clone(), 1));
		} else {
			node.descendants(&mut |kid, pos, _, _| {
				if kid.is_textblock() {
					tree.push((kid.clone(), pos + 2));
					false
				} else {
					true
				}
			});
		}
		let (_, map, anchors) = parse_anchored(text, &self.defs);
		debug_assert_eq!(anchors.len(), tree.len(), "one anchor per textblock of {node:?}");
		tree
			.into_iter()
			.enumerate()
			.map(|(k, (tb, start))| {
				let size = tb.content().size();
				let (segs, extent) = match anchors.get(k) {
					Some(anchor) => segments(text, &map, anchor, &tb),
					None => (Vec::new(), text.len()..text.len()),
				};
				Textblock { start, size, segs, extent }
			})
			.collect()
	}
}

/// A textblock of a top-level block, for caret mapping.
struct Textblock {
	/// Where its content starts (relative to the top-level block's start).
	start:  usize,
	/// Its content's size.
	size:   usize,
	/// How its source draws its content.
	segs:   Vec<Seg>,
	/// The source it takes (offsets into the top-level block's text).
	extent: Range<usize>,
}

/// How a piece of source draws content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
	/// Byte for byte.
	Text,
	/// As one unit: carets only at its ends.
	Atom,
	/// Not at all (syntax).
	Hidden,
}

/// A piece of a textblock's source: content positions `u..u + w`
/// (relative to the textblock's content) drawn by source bytes `s..e`.
#[derive(Clone, Copy, Debug)]
struct Seg {
	/// First content position.
	u:    usize,
	/// Content positions drawn.
	w:    usize,
	/// Source start.
	s:    usize,
	/// Source end.
	e:    usize,
	/// How.
	unit: Unit,
}

/// The caret of an empty textblock at source offset `at`.
const fn point(at: usize) -> Seg {
	Seg { u: 0, w: 0, s: at, e: at, unit: Unit::Text }
}

/// The caret pieces and source extent of textblock `node`, anchored at
/// `anchor` in the parse `map` of `text`.
fn segments(text: &str, map: &SourceMap, anchor: &Anchor, node: &Node) -> (Vec<Seg>, Range<usize>) {
	match anchor {
		Anchor::Empty(at) => (vec![point(*at)], *at..*at),
		Anchor::Cell(range) => {
			let lo = map
				.runs
				.partition_point(|r| (r.src.start as usize) < range.start);
			let runs = map.runs[lo..]
				.iter()
				.take_while(|r| r.src.end as usize <= range.end);
			let segs = run_segs(text, runs);
			let segs = if segs.is_empty() {
				vec![point(range.start)]
			} else {
				segs
			};
			(segs, range.clone())
		},
		Anchor::Leaf(i) => {
			let leaf = &map.blocks[*i];
			let span = leaf.span.start as usize..leaf.span.end as usize;
			if node.kind() == NodeType::CodeBlock {
				let code = node.text_content();
				let body = match &leaf.kind {
					BlockKind::Code { body, .. } if code.is_empty() => body.start as usize,
					BlockKind::Code { body, .. } => line_start(text, body.start as usize),
					_ if matches!(node.attrs(), Attrs::Code { fence: Fence::Indented, .. }) => {
						span.start
					},
					_ => next_line(text, span.start),
				};
				return (line_segs(text, body, &code), span);
			}
			if node.kind() == NodeType::HtmlBlock {
				let body = line_start(text, span.start);
				return (line_segs(text, body, &node.text_content()), span);
			}
			let runs = &map.runs[leaf.runs.start as usize..leaf.runs.end as usize];
			(run_segs(text, runs.iter()), span)
		},
	}
}

/// The caret pieces of inline runs.
fn run_segs<'r>(text: &str, runs: impl Iterator<Item = &'r Run>) -> Vec<Seg> {
	let mut u = 0;
	runs
		.map(|run| {
			let (s, e) = (run.src.start as usize, run.src.end as usize);
			let (w, unit) = match run.kind {
				// Raw HTML is text in the tree (html-marked), its source.
				RunKind::Text(_)
				| RunKind::Atom(AtomKind::Swatch | AtomKind::Html | AtomKind::Pill) => (e - s, Unit::Text),
				RunKind::Escape | RunKind::Entity | RunKind::Pad(_) => {
					(run.width(text) as usize, Unit::Atom)
				},
				RunKind::SoftBreak | RunKind::Break | RunKind::Atom(_) => (1, Unit::Atom),
				RunKind::Marker => (0, Unit::Hidden),
			};
			let seg = Seg { u, w, s, e, unit };
			u += w;
			seg
		})
		.collect()
}

/// The caret pieces of code `code` written from line `body` of `text` on,
/// one source line per line of code (container prefixes before each).
fn line_segs(text: &str, body: usize, code: &str) -> Vec<Seg> {
	if code.is_empty() {
		return vec![point(body)];
	}
	let mut segs = Vec::new();
	let mut u = 0;
	let mut ls = body;
	for (k, line) in code.split('\n').enumerate() {
		let (line, cr) = match line.strip_suffix('\r') {
			Some(l) => (l, 1),
			None => (line, 0),
		};
		if k > 0 {
			let prev = segs.last().map_or(ls, |s: &Seg| s.e);
			segs.push(Seg { u, w: 1, s: prev, e: ls, unit: Unit::Atom });
			u += 1;
		}
		let le = line_end(text, ls.min(text.len()));
		let src = &text[ls.min(le)..le];
		let prefix = src.len().saturating_sub(line.len());
		if prefix > 0 {
			segs.push(Seg { u, w: 0, s: ls, e: ls + prefix, unit: Unit::Hidden });
		}
		let s = ls + prefix;
		segs.push(Seg { u, w: line.len(), s, e: (s + line.len()).min(le).max(s), unit: Unit::Text });
		u += line.len();
		if cr > 0 {
			// A `\r` the code keeps: drawn by the line ending's first byte.
			segs.push(Seg { u, w: 1, s: le, e: (le + 1).min(text.len()), unit: Unit::Atom });
			u += 1;
		}
		ls = next_line(text, le);
	}
	segs
}

/// The source offset of content position `r` in `segs` (`fallback` when
/// nothing is drawn): the first drawn piece holding it, byte for byte in
/// text; an atom's start at its start, else its end.
fn seg_offset(segs: &[Seg], r: usize, fallback: usize) -> usize {
	for s in segs {
		if s.unit != Unit::Hidden && s.u <= r && r <= s.u + s.w {
			return match s.unit {
				Unit::Text => (s.s + (r - s.u)).min(s.e),
				_ if r == s.u => s.s,
				_ => s.e,
			};
		}
	}
	segs
		.iter()
		.rev()
		.find(|s| s.unit != Unit::Hidden)
		.map_or(fallback, |s| s.e)
}

/// The content position of source offset `o` in `segs` (of `text`): inside
/// text, the caret before that byte (on a char boundary, rounding up); at an
/// atom's start or end, there; inside hidden syntax or an atom, the next
/// caret after it.
fn seg_pos(text: &str, segs: &[Seg], o: usize) -> usize {
	let mut last = 0;
	for s in segs {
		if s.s > o {
			return s.u;
		}
		match s.unit {
			Unit::Hidden if o < s.e => return s.u,
			Unit::Text if o <= s.e => {
				let at = text.ceil_char_boundary(o).min(s.e);
				return s.u + (at - s.s).min(s.w);
			},
			Unit::Atom if o <= s.e => return if o == s.s { s.u } else { s.u + s.w },
			_ => {},
		}
		last = s.u + s.w;
	}
	last
}

/// An empty paragraph as the parser makes it.
fn empty_paragraph() -> Node {
	NodeType::Paragraph
		.create(None, Fragment::empty(), crate::edit::model::MarkSet::none())
		.with_source(std::sync::Arc::from(""))
}

/// The common prefix and suffix lengths of `a` and `b` (not overlapping,
/// on char boundaries).
fn trim(a: &str, b: &str) -> (usize, usize) {
	let (x, y) = (a.as_bytes(), b.as_bytes());
	let mut pre = x.iter().zip(y).take_while(|(p, q)| p == q).count();
	while !a.is_char_boundary(pre) || !b.is_char_boundary(pre) {
		pre -= 1;
	}
	let max = x.len().min(y.len()) - pre;
	let mut suf = x
		.iter()
		.rev()
		.zip(y.iter().rev())
		.take(max)
		.take_while(|(p, q)| p == q)
		.count();
	while !a.is_char_boundary(x.len() - suf) || !b.is_char_boundary(y.len() - suf) {
		suf -= 1;
	}
	(pre, suf)
}
