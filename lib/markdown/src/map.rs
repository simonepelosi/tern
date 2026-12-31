//! Source maps: where each block and each piece of rendered text of a parse
//! comes from, so a view can map a position in the rendered document to a
//! source offset and back (the editorial Markdown editor's caret model).
//!
//! [`crate::parse_mapped`] returns a [`SourceMap`] beside the [`Document`]:
//! a flat pre-order list of [`BlockSpan`]s (one per [`Block`], per list
//! item, per tab or column, and per written title of a callout, fold, tab
//! or column, in the order a tree walk meets them: a container, its title,
//! its blocks) and a flat list of [`Run`]s.
//! Offsets are `u32` byte offsets into the parsed source (chunk-local when a
//! chunk was parsed; a view adds the chunk's base).
//!
//! Invariants (property-tested over the oracle fixtures):
//!
//! - Only leaf blocks (headings, paragraphs, code, tables, math, mermaid, HTML,
//!   rules, titles) own runs, and the runs of each leaf **tile its span**: no
//!   gaps, no overlaps, in source order. Leaves follow drawing order: a pane
//!   draws its title before any content written before its opener. In that case
//!   a separate index orders runs for source lookups.
//! - The concatenated [`Run::visible`] text of a leaf's text runs (`Text`,
//!   `Escape`, `Entity`, `Pad`, `SoftBreak`) is exactly the text the renderer
//!   draws for it, in drawing order. Hidden syntax (emphasis delimiters, link
//!   brackets and targets, heading `#`s, container prefixes inside a leaf,
//!   fences) is a `Marker`; things drawn as one unit (math, images, raw HTML,
//!   swatches, diagrams) are one `Atom` each. Each construct's delimiters are
//!   separate markers, paired in [`SourceMap::pairs`].
//!
//! Positions: a caret stop is a [`Pos`] (leaf, run, offset in the run's
//! visible text). [`SourceMap::locate`] maps a source offset to one,
//! snapping out of hidden syntax to the nearest visible position on the
//! right; [`SourceMap::offset`] maps it back. [`SourceMap::walk`] resolves an
//! offset into a rendered text node that starts at a given run (the kit
//! builder's sink records which run starts each text node).
//!
//! Copying: [`SourceMap::copied`] widens the source of a rendered selection
//! so it reads as the Markdown that draws it (a heading's `#`s, a list
//! item's marker, a fence, a link's target), never cutting a construct's
//! syntax in two.
//!
//! [`Document`]: crate::Document
//! [`Block`]: crate::Block

use std::{borrow::Cow, ops::Range};

use crate::entity;

/// Where a parse's blocks and rendered text come from in its source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceMap {
	/// Blocks and list items in pre-order.
	pub blocks: Vec<BlockSpan>,
	/// Runs of all leaves, in drawing order.
	pub runs:   Vec<Run>,
	/// Delimiter pairs of the inline constructs, sorted by `open`.
	pub pairs:  Vec<Pair>,

	/// Contiguous spans of runs in source order, only for reordered panes.
	pub(crate) source_order: Vec<Range<usize>>,
}

/// The two delimiter runs of one inline construct.
///
/// Constructs: `**`…`**`, `*`…`*`,
/// `~~`…`~~`, a code span's backtick runs (with their stripped padding
/// space) or `<code>` tags, a link's `[` and its `](…)` / `][ref]` / `]`,
/// an angle autolink's `<` and `>`. Each delimiter is its own
/// [`RunKind::Marker`] run: a `***` run that closes strong and em is two
/// markers, one per construct. Links whose scheme is not allowed (drawn as
/// plain text) and images (atoms) have no pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pair {
	/// The opening delimiter's run.
	pub open:  u32,
	/// The closing delimiter's run.
	pub close: u32,
	/// The construct's mark.
	pub mark:  Marks,
}

/// One block (or list item) of a parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSpan {
	/// Source range: from the block's first byte after its container
	/// prefixes to the end of its last line (without the line ending).
	pub span:   Range<u32>,
	/// Index of the enclosing block in [`SourceMap::blocks`], or
	/// [`BlockSpan::ROOT`] at the top level.
	pub parent: u32,
	/// What the block is.
	pub kind:   BlockKind,
	/// The block's runs in [`SourceMap::runs`] (a container's range covers
	/// its descendants' runs; empty for a leaf without text, never for a
	/// leaf with a non-empty span).
	pub runs:   Range<u32>,
}

impl BlockSpan {
	/// The [`Self::parent`] of a top-level block.
	pub const ROOT: u32 = u32::MAX;
}

/// A block's kind with its syntax ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockKind {
	/// ATX or setext heading.
	Heading {
		/// Level 1..=6.
		level:  u8,
		/// The opening `#`s (ATX) or the underline (setext).
		marker: Range<u32>,
	},
	/// Paragraph.
	Paragraph,
	/// List item.
	ListItem {
		/// The bullet or number with its delimiter.
		marker: Range<u32>,
		/// The `[ ]` / `[x]` of a task item.
		task:   Option<Range<u32>>,
	},
	/// Block quote.
	Quote,
	/// Callout: a `:::KIND` directive, or a `> [!KIND]` quote (whose first
	/// line is the marker).
	Callout,
	/// `:::details` fold.
	Details,
	/// Tab group (a `:::tabs` directive, or consecutive `:::tab` ones).
	Tabs,
	/// Column group (a `:::columns` directive, or consecutive `:::column`
	/// ones).
	Columns,
	/// Card group (a `:::cards` directive, or consecutive `:::card` ones).
	Cards,
	/// `:::steps` stepper: its first list's items are the steps (a step's
	/// status marker is its item's `task`).
	Steps,
	/// `:::stats` tile set: its first list's items are the tiles, each
	/// holding title leaves for its before, value and label.
	Stats,
	/// `:::tree`: its first list's items are the nodes, a node's first
	/// paragraph its label, its first nested list its children.
	Tree,
	/// One tab, column or card.
	Pane,
	/// Inline content on a container's own line: the written title of a
	/// callout, fold, tab, column or card (its opener or marker line), or a
	/// stat tile's before, value or label.
	Title,
	/// Fenced or indented code.
	Code {
		/// The opening fence run (the indentation of indented code).
		open: Range<u32>,
		/// The info string (empty for indented code).
		info: Range<u32>,
		/// The code lines (empty at the opening line's end when there are
		/// none).
		body: Range<u32>,
	},
	/// GFM table.
	Table {
		/// Header row, delimiter row, then the body rows: each line's range.
		rows: Vec<Range<u32>>,
	},
	/// Display math.
	Math,
	/// Mermaid fence.
	Mermaid,
	/// HTML block.
	Html,
	/// Thematic break.
	Rule,
	/// Bullet or ordered list.
	List {
		/// Ordered list.
		ordered: bool,
		/// Tight list.
		tight:   bool,
	},
}

impl BlockKind {
	/// Whether blocks of this kind own runs (containers hold blocks).
	pub const fn is_leaf(&self) -> bool {
		!matches!(
			self,
			Self::ListItem { .. }
				| Self::Quote
				| Self::Callout
				| Self::Details
				| Self::Tabs
				| Self::Columns
				| Self::Cards
				| Self::Steps
				| Self::Stats
				| Self::Tree
				| Self::Pane
				| Self::List { .. }
		)
	}
}

/// A piece of a leaf's source and how it renders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
	/// Source range (never empty).
	pub src:  Range<u32>,
	/// How it renders.
	pub kind: RunKind,
}

/// How a run renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunKind {
	/// Text drawn as written, with the inline marks around it. A lone `\r`
	/// line ending (inside code) is drawn as `\n`.
	Text(Marks),
	/// Syntax that is not drawn: delimiters, brackets, link targets, heading
	/// markers, fences, container prefixes, trimmed whitespace.
	Marker,
	/// A backslash escape (`\*`): drawn without the backslash.
	Escape,
	/// A character reference (`&amp;`): drawn decoded.
	Entity,
	/// A tab that a container prefix partly consumed (inside code): drawn as
	/// that many spaces.
	Pad(u8),
	/// A line ending inside a paragraph: drawn as a space.
	SoftBreak,
	/// A hard break (two trailing spaces or `\` and the line ending, or
	/// `<br>`): drawn as a line break with no text.
	Break,
	/// A construct drawn as one unit (one caret stop).
	Atom(AtomKind),
}

/// The kind of an atom run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomKind {
	/// Inline or display math.
	Math,
	/// An image: `![…](…)`, or an `<img>` tag (its source starts with `<`).
	Image,
	/// Raw HTML (inline or a block), but for `<img>` tags.
	Html,
	/// A hex color swatch.
	Swatch,
	/// A mermaid diagram.
	Mermaid,
	/// An inline tag drawn as a pill (`[INFERENCE]`).
	Pill,
}

/// Inline marks of a text run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Marks(u8);

impl Marks {
	/// Inside a code span.
	pub const CODE: Self = Self(1 << 3);
	/// Inside `~~del~~`.
	pub const DEL: Self = Self(1 << 2);
	/// Inside `*em*`.
	pub const EM: Self = Self(1 << 1);
	/// Inside a link.
	pub const LINK: Self = Self(1 << 4);
	/// No marks.
	pub const NONE: Self = Self(0);
	/// Inside `**strong**`.
	pub const STRONG: Self = Self(1);

	/// Whether every mark of `other` is set.
	pub const fn contains(self, other: Self) -> bool {
		self.0 & other.0 == other.0
	}

	/// Both marks' union.
	#[must_use]
	pub const fn union(self, other: Self) -> Self {
		Self(self.0 | other.0)
	}

	/// Whether no mark is set.
	pub const fn is_empty(self) -> bool {
		self.0 == 0
	}

	/// The raw bits.
	pub const fn bits(self) -> u8 {
		self.0
	}
}

impl std::ops::BitOr for Marks {
	type Output = Self;

	fn bitor(self, rhs: Self) -> Self {
		self.union(rhs)
	}
}

impl std::ops::BitOrAssign for Marks {
	fn bitor_assign(&mut self, rhs: Self) {
		*self = self.union(rhs);
	}
}

/// A caret stop: `at` units into the visible text of run `run` of leaf
/// `block`.
///
/// Text runs count bytes of their visible text; an escape, entity
/// or pad is one unit per visible byte but has stops only at its ends; a
/// soft break and an atom are one unit (before, after); a hard break is a
/// stop only before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pos {
	/// Leaf index in [`SourceMap::blocks`].
	pub block: u32,
	/// Run index in [`SourceMap::runs`].
	pub run:   u32,
	/// Offset in the run's visible text.
	pub at:    u32,
}

/// Whether run `run` draws something a selection can hold: text, a soft
/// break or an atom.
fn visible(src: &str, run: &Run) -> bool {
	run.is_stop() && run.width(src) > 0
}

/// The length of `s` as a source offset.
fn len32(s: &str) -> u32 {
	u32::try_from(s.len()).expect("source offsets fit u32")
}

/// The offset of the start of the line holding source offset `at`.
fn line_start(src: &str, at: u32) -> u32 {
	src[..at as usize]
		.rfind(['\n', '\r'])
		.map_or(0, |i| len32(&src[..=i]))
}

/// `range` of `src` (runs index the source they were parsed from).
fn slice<'s>(src: &'s str, range: &Range<u32>) -> &'s str {
	&src[range.start as usize..range.end as usize]
}

impl Run {
	/// The text this run draws (empty for markers, hard breaks and atoms,
	/// which draw no text of their own).
	pub fn visible<'s>(&self, src: &'s str) -> Cow<'s, str> {
		match self.kind {
			RunKind::Text(_) => match slice(src, &self.src) {
				"\r" => Cow::Borrowed("\n"),
				s => Cow::Borrowed(s),
			},
			RunKind::Escape => Cow::Borrowed(&slice(src, &self.src)[1..]),
			RunKind::Entity => {
				entity::decode(slice(src, &self.src)).map_or(Cow::Borrowed(""), |(text, _)| text)
			},
			RunKind::Pad(n) => Cow::Borrowed(&"    "[..usize::from(n)]),
			RunKind::SoftBreak => Cow::Borrowed(" "),
			RunKind::Marker | RunKind::Break | RunKind::Atom(_) => Cow::Borrowed(""),
		}
	}

	/// The run's width in caret units (see [`Pos`]): its visible text's
	/// byte length for text, 1 for a soft break or an atom, 0 otherwise.
	pub fn width(&self, src: &str) -> u32 {
		match self.kind {
			RunKind::Text(_) => self.src.end - self.src.start,
			RunKind::Escape => self.src.end - self.src.start - 1,
			RunKind::Entity => {
				u32::try_from(self.visible(src).len()).expect("an entity decodes to a few bytes")
			},
			RunKind::Pad(n) => u32::from(n),
			RunKind::SoftBreak | RunKind::Atom(_) => 1,
			RunKind::Marker | RunKind::Break => 0,
		}
	}

	/// Whether the run has caret stops (everything but markers).
	pub const fn is_stop(&self) -> bool {
		!matches!(self.kind, RunKind::Marker)
	}

	/// Whether the run draws text (it is part of some text node).
	pub const fn is_text(&self) -> bool {
		matches!(
			self.kind,
			RunKind::Text(_)
				| RunKind::Escape
				| RunKind::Entity
				| RunKind::Pad(_)
				| RunKind::SoftBreak
		)
	}
}

impl SourceMap {
	/// The leaf owning run `run`.
	pub fn leaf_of(&self, run: u32) -> u32 {
		let after = self.blocks.partition_point(|b| b.runs.start <= run);
		let leaf = after.checked_sub(1).expect("every run belongs to a leaf");
		debug_assert!(self.blocks[leaf].runs.contains(&run));
		u32::try_from(leaf).expect("block count fits u32")
	}

	/// A caret stop on run `run`.
	fn pos(&self, run: usize, at: u32) -> Pos {
		let run = u32::try_from(run).expect("run count fits u32");
		Pos { block: self.leaf_of(run), run, at }
	}

	/// Search the full slice or the ordered spans around displaced titles.
	#[inline]
	fn search<const FORWARD: bool>(
		&self,
		before: impl Fn(&Run) -> bool,
		accept: impl Fn(&Run) -> bool,
	) -> Option<(usize, &Run)> {
		let find = |r: Range<usize>| {
			let at = r.start + self.runs[r.clone()].partition_point(&before);
			if FORWARD {
				(at..r.end).find(|&i| accept(&self.runs[i]))
			} else {
				(r.start..at).rfind(|&i| accept(&self.runs[i]))
			}
		};
		let order = &self.source_order;
		let i = if order.is_empty() {
			find(0..self.runs.len())
		} else if FORWARD {
			let i = order.partition_point(|r| before(&self.runs[r.end - 1]));
			order[i..].iter().cloned().find_map(find)
		} else {
			let i = order.partition_point(|r| before(&self.runs[r.start]));
			order[..i].iter().rev().cloned().find_map(find)
		}?;
		Some((i, &self.runs[i]))
	}

	/// First byte in the source range outside markers and gaps, or its end.
	/// Stop at the range boundary even on a line containing only markers.
	pub fn content_start(&self, range: Range<usize>) -> usize {
		self
			.search::<true>(
				|r| r.src.end as usize <= range.start,
				|r| r.is_stop() || r.src.start as usize >= range.end,
			)
			.map_or(range.end, |(_, r)| (r.src.start as usize).clamp(range.start, range.end))
	}

	/// The caret stop for source `offset`: the visible position there, or,
	/// inside hidden syntax (markers, the middle of an escape, entity or
	/// atom, between blocks), the nearest visible position on its right;
	/// past the last one, the last. At the end of a visible run the stop is
	/// on that run (text typed there joins it). `None` when nothing is
	/// visible.
	#[inline]
	pub fn locate(&self, src: &str, offset: u32) -> Option<Pos> {
		// Include a run ending at the caret, but skip past a line break.
		let stop = |r: &Run| r.is_stop() && (r.kind != RunKind::Break || r.src.start >= offset);
		let Some((i, run)) = self.search::<true>(|r| r.src.end < offset, stop) else {
			let (last, run) = self.search::<false>(|_| true, Run::is_stop)?;
			return Some(self.pos(last, run.width(src)));
		};
		if offset <= run.src.start {
			return Some(self.pos(i, 0));
		}
		match run.kind {
			RunKind::Text(_) => {
				let text = slice(src, &run.src);
				let at = text.ceil_char_boundary((offset - run.src.start) as usize);
				Some(self.pos(i, u32::try_from(at).expect("run length fits u32")))
			},
			_ => Some(self.pos(i, run.width(src))),
		}
	}

	/// The source offset of caret stop `pos` (the inverse of
	/// [`Self::locate`] on the offsets it returns).
	pub fn offset(&self, pos: Pos) -> u32 {
		let run = &self.runs[pos.run as usize];
		match run.kind {
			RunKind::Text(_) => run.src.start + pos.at.min(run.src.end - run.src.start),
			RunKind::Marker | RunKind::Break => run.src.start,
			_ if pos.at == 0 => run.src.start,
			_ => run.src.end,
		}
	}

	/// The source a copy of a rendered selection takes, `range` the source
	/// bytes under it (its ends as text positions map to the source).
	///
	/// Its ends move off hidden syntax onto the text they select (an escape,
	/// entity or atom they fall inside is taken whole), then it widens until
	/// it cuts nothing:
	///
	/// - A leaf whose text it takes from the start takes the whole first line
	///   with the leaf's syntax and its containers' prefixes (`## `, `- `, `>
	///   `); one it takes to the end takes the leaf's closing syntax.
	/// - A code block, table, display formula, diagram or HTML block is taken
	///   whole when the selection holds all its text, reaches outside it, or (a
	///   table) spans its rows; within it the text stays as written.
	/// - An inline construct (emphasis, code span, link) is taken whole,
	///   delimiters included, when the selection holds its content and more, or
	///   all of it; a part of its content stays that text.
	///
	/// Empty (at the start) when the selection draws no text.
	pub fn copied(&self, src: &str, range: Range<u32>) -> Range<u32> {
		let mut a = self.visible_from(src, range.start);
		let mut b = self.visible_to(src, range.end);
		if a >= b {
			return a..a;
		}
		// Leaves by what the selection draws: an inline construct taken
		// whole at a leaf's start does not take the leaf's line.
		for leaf in &self.blocks {
			if a < leaf.span.end && b > leaf.span.start && leaf.kind.is_leaf() {
				self.widen_to_leaf(src, leaf, &mut a, &mut b);
			}
		}
		loop {
			let was = (a, b);
			for pair in &self.pairs {
				let open = &self.runs[pair.open as usize].src;
				let close = &self.runs[pair.close as usize].src;
				let inner = open.end..close.start;
				let touches = a < inner.end && b > inner.start;
				let part = a >= inner.start && b <= inner.end && (a, b) != (inner.start, inner.end);
				if touches && !part {
					a = a.min(open.start);
					b = b.max(close.end);
				}
			}
			if (a, b) == was {
				return a..b;
			}
		}
	}

	/// Selection start `offset` moved right onto the text it selects: the
	/// start of the first visible run ending after it, or of the escape,
	/// entity, pad, soft break or atom it falls inside; the source's end
	/// when nothing visible follows.
	fn visible_from(&self, src: &str, offset: u32) -> u32 {
		let Some((_, run)) = self.search::<true>(|r| r.src.end <= offset, |r| visible(src, r)) else {
			return len32(src);
		};
		if run.src.start >= offset {
			return run.src.start;
		}
		match run.kind {
			RunKind::Text(_) => len32(&src[..src.floor_char_boundary(offset as usize)]),
			_ => run.src.start,
		}
	}

	/// Selection end `offset` moved left onto the text it selects: the end
	/// of the last visible run starting before it, or of the escape, entity,
	/// pad, soft break or atom it falls inside; 0 when nothing visible
	/// precedes it.
	fn visible_to(&self, src: &str, offset: u32) -> u32 {
		let Some((_, run)) = self.search::<false>(|r| r.src.start < offset, |r| visible(src, r))
		else {
			return 0;
		};
		if run.src.end <= offset {
			return run.src.end;
		}
		match run.kind {
			RunKind::Text(_) => len32(&src[..src.ceil_char_boundary(offset as usize)]),
			_ => run.src.end,
		}
	}

	/// Widens selection `a..b` (visible text) over `leaf`'s syntax as
	/// [`Self::copied`] describes.
	fn widen_to_leaf(&self, src: &str, leaf: &BlockSpan, a: &mut u32, b: &mut u32) {
		let runs = &self.runs[leaf.runs.start as usize..leaf.runs.end as usize];
		let (Some(first), Some(last)) =
			(runs.iter().find(|r| visible(src, r)), runs.iter().rev().find(|r| visible(src, r)))
		else {
			return;
		};
		// A code block's text may end in a line ending, drawn as an empty
		// last line: its text ends before that.
		let (start, end) = (first.src.start, last.src.end);
		let text = src[start as usize..end as usize].trim_end_matches(['\n', '\r']);
		let end = start + len32(text);
		if *a >= end || *b <= start {
			return;
		}
		// Within its text, or holding all of it.
		let inside = *a >= start && *b <= end;
		let all = *a <= start && *b >= end;
		let (from_start, to_end) = match &leaf.kind {
			BlockKind::Code { .. } | BlockKind::Math | BlockKind::Mermaid | BlockKind::Html => {
				let whole = !inside || all;
				(whole, whole)
			},
			BlockKind::Table { rows } => {
				let row = |at: u32| rows.iter().position(|row| row.contains(&at));
				let whole = !inside || all || row(*a) != row(*b - 1);
				(whole, whole)
			},
			_ => (*a <= start, *b >= end),
		};
		if from_start {
			*a = (*a).min(line_start(src, leaf.span.start));
		}
		if to_end {
			*b = (*b).max(leaf.span.end);
		}
	}

	/// The caret stop `at` bytes into a rendered text node whose text starts
	/// with run `run` (the node draws the visible text of the text runs from
	/// there on, markers between them drawing nothing). The end of one run
	/// stays on it rather than moving to the next; past the last text run,
	/// its end. `None` when no text run starts at or after `run`.
	pub fn walk(&self, src: &str, run: u32, at: u32) -> Option<Pos> {
		let mut at = at;
		let mut last = None;
		for (i, r) in self.runs.iter().enumerate().skip(run as usize) {
			if !r.is_text() {
				continue;
			}
			let width = r.width(src);
			if at <= width {
				return Some(self.pos(i, at));
			}
			at -= width;
			last = Some(self.pos(i, width));
		}
		last
	}
}
