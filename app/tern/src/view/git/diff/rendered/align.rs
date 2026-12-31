//! What changed between two Markdown sources, block by block: the steps a
//! rendered diff draws ([`align`]).
//!
//! Both sides are parsed with their source maps
//! ([`stencil_markdown::parse_mapped`]); each level of blocks (the top level,
//! then the children of a list, list item or quote) is diffed by the blocks'
//! source text. Blocks equal on both sides are [`Step::Same`]. In a run of
//! changed blocks, blocks of the same kind pair up by how many words they
//! share; a pair of lists, list items or quotes nests ([`Step::Nested`]) so
//! one edited item marks that item, not its whole list; any other pair is
//! [`Step::Changed`], with the changed words of prose, or the changed lines of
//! code and tables, as [`Detail`]. Unpaired blocks are [`Step::Removed`] or
//! [`Step::Added`].
//!
//! Each removed word or line also has its place on the new side ([`Edit::at`],
//! [`LineEdit::at`]): where a view drawing one document with both versions'
//! words in it (removed ones struck where they stood) puts it.

use std::{mem::discriminant, ops::Range};

use stencil_diff::{emphasis, myers_diff, myers_diff_bounded, word_changes};
use stencil_hash::HashMap;
use stencil_markdown::{BlockKind, BlockSpan, SourceMap};

/// Pairing a run of changed blocks by their words compares every removed
/// block with every added one; past this many comparisons same-kind blocks
/// pair in order instead ([`pair_kinds`]).
const PAIR_BUDGET: usize = 4096;

/// Past [`PAIR_BUDGET`], the most kind changes a run's in-order pairing
/// works around; past this many its blocks pair none (removed, then added).
const KIND_EDITS: usize = 256;

/// Blocks sharing fewer of their words than this (Dice coefficient) do not
/// pair: one is removed and the other added.
const PAIR_MIN: f32 = 0.3;

/// One side of a diff: its source and source map, with each block's
/// children.
pub struct Side<'a> {
	/// The Markdown source.
	pub src:  &'a str,
	/// Its parse's source map.
	pub map:  &'a SourceMap,
	/// The top-level blocks.
	top:      Vec<u32>,
	/// Each block's children, by block index.
	children: Vec<Vec<u32>>,
}

impl<'a> Side<'a> {
	/// `src` with `map`, its parse's source map.
	pub fn new(src: &'a str, map: &'a SourceMap) -> Self {
		let mut top = Vec::new();
		let mut children = vec![Vec::new(); map.blocks.len()];
		for (i, block) in map.blocks.iter().enumerate() {
			let i = u32::try_from(i).unwrap_or(u32::MAX);
			match children.get_mut(block.parent as usize) {
				Some(kids) if block.parent != BlockSpan::ROOT => kids.push(i),
				_ => top.push(i),
			}
		}
		Self { src, map, top, children }
	}

	/// The top-level blocks, in order.
	pub fn top(&self) -> &[u32] {
		&self.top
	}

	/// Block `i`'s span and kind.
	pub fn block(&self, i: u32) -> &BlockSpan {
		&self.map.blocks[i as usize]
	}

	/// Block `i`'s children, in order.
	fn children(&self, i: u32) -> &[u32] {
		&self.children[i as usize]
	}

	/// Block `i`'s source text.
	fn text(&self, i: u32) -> &'a str {
		let span = &self.block(i).span;
		self
			.src
			.get(span.start as usize..span.end as usize)
			.unwrap_or_default()
	}

	/// What block `i` is compared by: its source text, a list item's
	/// without its bullet or number (renumbering an ordered list changes
	/// no item).
	fn key(&self, i: u32) -> &'a str {
		let block = self.block(i);
		match &block.kind {
			BlockKind::ListItem { marker, .. } => self
				.src
				.get(marker.end as usize..block.span.end.max(marker.end) as usize)
				.unwrap_or_default()
				.trim_start(),
			_ => self.text(i),
		}
	}

	/// The first byte of text drawn from source bytes `range` (a line of a
	/// code block or table): what finds its row in a rendered view.
	pub fn text_in(&self, range: &Range<usize>) -> Option<usize> {
		// Only a leaf's own runs are sure to be in source order.
		let leaf = self.map.blocks.iter().find(|b| {
			b.kind.is_leaf()
				&& (b.span.start as usize) < range.end
				&& range.start < b.span.end as usize
		})?;
		let runs = &self.map.runs[leaf.runs.start as usize..leaf.runs.end as usize];
		let from = runs.partition_point(|run| (run.src.end as usize) <= range.start);
		runs[from..]
			.iter()
			.take_while(|run| (run.src.start as usize) < range.end)
			.find(|run| matches!(run.kind, stencil_markdown::RunKind::Text(_)))
			.map(|run| (run.src.start as usize).max(range.start))
	}

	/// The first byte of the text block `i` (or its first descendant)
	/// draws: what finds its element in a rendered view. `None` for blocks
	/// drawing no text.
	pub fn first_text(&self, i: u32) -> Option<usize> {
		let runs = &self.block(i).runs;
		self.map.runs[runs.start as usize..runs.end as usize]
			.iter()
			.find(|run| matches!(run.kind, stencil_markdown::RunKind::Text(_)))
			.map(|run| run.src.start as usize)
	}
}

/// How a changed pair of blocks differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detail {
	/// Throughout (a rewrite, or a block without words or lines to mark).
	Whole,
	/// In some words of prose.
	Words(Edit),
	/// In some lines of a code block or table.
	Lines(LineEdit),
}

/// The words changed between two texts, as source bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
	/// The old side's removed words and the new side's added words.
	pub ranges: [Vec<Range<usize>>; 2],
	/// Each removed range's place on the new side: the byte it was removed
	/// before (the next word kept or added after it, else the text's end).
	pub at:     Vec<usize>,
}

/// The lines changed between two code blocks or tables, as source bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineEdit {
	/// The lines only on the old side and only on the new side.
	pub ranges: [Vec<Range<usize>>; 2],
	/// Each old-only line's place among the new side's lines (`None`: it
	/// has none).
	pub at:     Vec<Option<Place>>,
	/// A table's rows edited in place (their cells kept): their words.
	pub rows:   Vec<Edit>,
}

/// A line's place among another side's lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
	/// Before this line.
	Before(Range<usize>),
	/// After this line, the last.
	After(Range<usize>),
}

/// One step of a rendered diff; blocks are indices into the sides' source
/// maps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
	/// The same on both sides.
	Same {
		/// The old block.
		old: u32,
		/// The new block.
		new: u32,
	},
	/// Only on the old side.
	Removed(u32),
	/// Only on the new side.
	Added(u32),
	/// Edited in place.
	Changed {
		/// The old block.
		old:    u32,
		/// The new block.
		new:    u32,
		/// What changed.
		detail: Detail,
	},
	/// A list, list item or quote on both sides whose children changed.
	Nested {
		/// The old block.
		old:   u32,
		/// The new block.
		new:   u32,
		/// Its children's steps.
		steps: Vec<Self>,
	},
}

impl Step {
	/// Whether the step shows a change.
	pub const fn changes(&self) -> bool {
		!matches!(self, Self::Same { .. })
	}
}

/// The steps from `old`'s top-level blocks to `new`'s.
pub fn align(old: &Side<'_>, new: &Side<'_>) -> Vec<Step> {
	level(old, old.top(), new, new.top())
}

/// The steps from blocks `a` of `old` to blocks `b` of `new` (siblings).
fn level(old: &Side<'_>, a: &[u32], new: &Side<'_>, b: &[u32]) -> Vec<Step> {
	let keys_a: Vec<&str> = a.iter().map(|&i| old.key(i)).collect();
	let keys_b: Vec<&str> = b.iter().map(|&i| new.key(i)).collect();
	let (ids_a, ids_b) = stencil_diff::intern(&keys_a, &keys_b);
	let mut steps = Vec::new();
	let (mut i, mut j) = (0, 0);
	let (mut removed, mut added) = (Vec::new(), Vec::new());
	for run in myers_diff(&ids_a, &ids_b) {
		let count = run.count as usize;
		if run.removed {
			removed.extend_from_slice(&a[i..i + count]);
			i += count;
		} else if run.added {
			added.extend_from_slice(&b[j..j + count]);
			j += count;
		} else {
			replace(old, &mut removed, new, &mut added, &mut steps);
			steps.extend((0..count).map(|k| Step::Same { old: a[i + k], new: b[j + k] }));
			i += count;
			j += count;
		}
	}
	replace(old, &mut removed, new, &mut added, &mut steps);
	steps
}

/// Appends the steps for a run of changed blocks: `removed` of `old`
/// replaced by `added` of `new` (both drained).
fn replace(
	old: &Side<'_>,
	removed: &mut Vec<u32>,
	new: &Side<'_>,
	added: &mut Vec<u32>,
	steps: &mut Vec<Step>,
) {
	if removed.is_empty() && added.is_empty() {
		return;
	}
	for (o, n) in pair(old, removed, new, added) {
		steps.push(match (o, n) {
			(Some(o), Some(n)) => changed(old, o, new, n),
			(Some(o), None) => Step::Removed(o),
			(None, Some(n)) => Step::Added(n),
			(None, None) => continue,
		});
	}
	removed.clear();
	added.clear();
}

/// The step for block `o` of `old` paired with block `n` of `new` (the same
/// kind, different text).
fn changed(old: &Side<'_>, o: u32, new: &Side<'_>, n: u32) -> Step {
	let (bo, bn) = (old.block(o), new.block(n));
	let nests =
		matches!(bo.kind, BlockKind::List { .. } | BlockKind::ListItem { .. } | BlockKind::Quote);
	if nests {
		let steps = level(old, old.children(o), new, new.children(n));
		// Only the container's own syntax changed (a bullet's character, a
		// list turned ordered): the whole of it did.
		if steps.iter().any(Step::changes) {
			return Step::Nested { old: o, new: n, steps };
		}
		return Step::Changed { old: o, new: n, detail: Detail::Whole };
	}
	let detail = match (&bo.kind, &bn.kind) {
		(BlockKind::Paragraph | BlockKind::Heading { .. }, _) => {
			let (a, b) = (old.text(o), new.text(n));
			edit(a, bo.span.start as usize, b, bn.span.start as usize)
				.map_or(Detail::Whole, Detail::Words)
		},
		(BlockKind::Code { body: a, .. }, BlockKind::Code { body: b, .. }) => {
			lines(old.src, std::slice::from_ref(a), new.src, std::slice::from_ref(b), false)
		},
		(BlockKind::Table { rows: a }, BlockKind::Table { rows: b }) => {
			lines(old.src, a, new.src, b, true)
		},
		_ => Detail::Whole,
	};
	Step::Changed { old: o, new: n, detail }
}

/// The words changed from `a` to `b`, texts at source bytes `sa` and `sb`
/// ([`emphasis`]), each removed run placed before the next word kept or
/// added after it; `None` for a rewrite or nothing to mark.
fn edit(a: &str, sa: usize, b: &str, sb: usize) -> Option<Edit> {
	let [ra, rb] = emphasis(a, b)?;
	// Walked as `emphasis` walks the words: each removed word's byte in `a`
	// with the end of the last word of `b` before it.
	let texts = [a, b];
	let mut at = [0_usize; 2];
	let mut removed = Vec::new();
	for change in word_changes(a, b) {
		let word = change.value.trim();
		if word.is_empty() {
			continue;
		}
		let sides: &[usize] = if change.added {
			&[1]
		} else if change.removed {
			&[0]
		} else {
			&[0, 1]
		};
		for &side in sides {
			let found = texts[side].get(at[side]..)?.find(word)? + at[side];
			if change.removed {
				removed.push((found, at[1]));
			}
			at[side] = found + word.len();
		}
	}
	let next_word = |from: usize| {
		b.get(from..)
			.and_then(|rest| rest.find(|c: char| !c.is_whitespace()))
			.map_or(b.len(), |i| from + i)
	};
	let places = ra
		.iter()
		.map(|r| {
			let after = removed
				.iter()
				.find(|&&(start, _)| start == r.start)
				.map_or(b.len(), |&(_, end)| end);
			next_word(after) + sb
		})
		.collect();
	let shift = |ranges: Vec<Range<usize>>, by: usize| {
		ranges
			.into_iter()
			.map(|r| r.start + by..r.end + by)
			.collect()
	};
	Some(Edit { ranges: [shift(ra, sa), shift(rb, sb)], at: places })
}

/// The changed lines between source `ranges` of `a` and of `b` (each range
/// one or more lines), as [`Detail::Lines`]: removed lines placed before the
/// first line added in their stead, else the next kept one, else after the
/// last; with `rows` (a table), a removed row and the row added in its
/// place with the same cells pair as a row edited by word. [`Detail::Whole`]
/// when no line differs (only a fence or the info string did).
fn lines(a: &str, ra: &[Range<u32>], b: &str, rb: &[Range<u32>], rows: bool) -> Detail {
	/// Each line of `ranges` of `src`: its text and source bytes.
	fn split<'s>(src: &'s str, ranges: &[Range<u32>]) -> Vec<(&'s str, Range<usize>)> {
		let mut out = Vec::new();
		for r in ranges {
			let (start, end) = (r.start as usize, r.end as usize);
			let Some(text) = src.get(start..end) else {
				continue;
			};
			let mut at = start;
			for line in text.split('\n') {
				out.push((line.trim_end_matches('\r'), at..at + line.len()));
				at += line.len() + 1;
			}
		}
		out
	}
	let (la, lb) = (split(a, ra), split(b, rb));
	let ta: Vec<&str> = la.iter().map(|l| l.0).collect();
	let tb: Vec<&str> = lb.iter().map(|l| l.0).collect();
	// The place before new line `k` (after the last past them).
	let place = |k: usize| match lb.get(k) {
		Some(l) => Some(Place::Before(l.1.clone())),
		None => lb.last().map(|l| Place::After(l.1.clone())),
	};
	let mut out =
		LineEdit { ranges: [Vec::new(), Vec::new()], at: Vec::new(), rows: Vec::new() };
	// Each run of changed lines between kept ones: the removed and added
	// lines (indices), then the next kept new line.
	let mut flush = |removed: &mut Vec<usize>, added: &mut Vec<usize>, next: usize| {
		for (k, &r) in removed.iter().enumerate() {
			let partner = added.get(k).copied();
			let row = partner
				.filter(|_| rows)
				.filter(|&n| la[r].0.matches('|').count() == lb[n].0.matches('|').count())
				.and_then(|n| edit(la[r].0, la[r].1.start, lb[n].0, lb[n].1.start));
			if let Some(row) = row {
				out.rows.push(row);
				continue;
			}
			out.ranges[0].push(la[r].1.clone());
			// A row goes before its replacement; code lines go together
			// before the first line added.
			let before = if rows {
				partner.unwrap_or(next)
			} else {
				added.first().copied().unwrap_or(next)
			};
			out.at.push(place(before));
			if let Some(n) = partner.filter(|_| rows) {
				out.ranges[1].push(lb[n].1.clone());
			}
		}
		let skip = if rows { removed.len() } else { 0 };
		out.ranges[1].extend(added.iter().skip(skip).map(|&n| lb[n].1.clone()));
		removed.clear();
		added.clear();
	};
	let (mut removed, mut added) = (Vec::new(), Vec::new());
	let (mut i, mut j) = (0, 0);
	for run in myers_diff(&ta, &tb) {
		let count = run.count as usize;
		if run.removed {
			removed.extend(i..i + count);
			i += count;
		} else if run.added {
			added.extend(j..j + count);
			j += count;
		} else {
			flush(&mut removed, &mut added, j);
			i += count;
			j += count;
		}
	}
	flush(&mut removed, &mut added, j);
	out.ranges[1].sort_by_key(|r| r.start);
	if out.ranges.iter().all(Vec::is_empty) && out.rows.is_empty() {
		Detail::Whole
	} else {
		Detail::Lines(out)
	}
}

/// Pairs blocks `removed` of `old` with blocks `added` of `new`, in order:
/// each pair the same kind sharing enough words, the best pairing by
/// shared words overall; unpaired blocks alone, removed before added
/// where both fall between the same pairs.
fn pair(
	old: &Side<'_>,
	removed: &[u32],
	new: &Side<'_>,
	added: &[u32],
) -> Vec<(Option<u32>, Option<u32>)> {
	let (m, n) = (removed.len(), added.len());
	if m * n > PAIR_BUDGET {
		return pair_kinds(old, removed, new, added);
	}
	let same_kind =
		|o: u32, a: u32| discriminant(&old.block(o).kind) == discriminant(&new.block(a).kind);
	let wa: Vec<Words> = removed.iter().map(|&o| Words::of(old.key(o))).collect();
	let wb: Vec<Words> = added.iter().map(|&a| Words::of(new.key(a))).collect();
	let score = |i: usize, j: usize| {
		if !same_kind(removed[i], added[j]) {
			return None;
		}
		let s = wa[i].dice(&wb[j]);
		// Blocks without words (rules, images, empty items) pair by kind.
		(s >= PAIR_MIN || (wa[i].total == 0 && wb[j].total == 0)).then_some(s.max(PAIR_MIN))
	};
	// best[i][j]: the best total score pairing removed[i..] with added[j..].
	let mut best = vec![0.0_f32; (m + 1) * (n + 1)];
	let at = |i: usize, j: usize| i * (n + 1) + j;
	for i in (0..m).rev() {
		for j in (0..n).rev() {
			let mut v = best[at(i + 1, j)].max(best[at(i, j + 1)]);
			if let Some(s) = score(i, j) {
				v = v.max(s + best[at(i + 1, j + 1)]);
			}
			best[at(i, j)] = v;
		}
	}
	let mut out = Vec::with_capacity(m.max(n));
	let (mut i, mut j) = (0, 0);
	while i < m || j < n {
		if i < m && j < n {
			if let Some(s) = score(i, j)
				&& best[at(i, j)] == s + best[at(i + 1, j + 1)]
			{
				out.push((Some(removed[i]), Some(added[j])));
				i += 1;
				j += 1;
				continue;
			}
			if best[at(i, j)] == best[at(i + 1, j)] {
				out.push((Some(removed[i]), None));
				i += 1;
			} else {
				out.push((None, Some(added[j])));
				j += 1;
			}
		} else if i < m {
			out.push((Some(removed[i]), None));
			i += 1;
		} else {
			out.push((None, Some(added[j])));
			j += 1;
		}
	}
	out
}

/// [`pair`] past [`PAIR_BUDGET`], in time linear in the run while its kinds
/// mostly line up: blocks of the same kind pair in order, as many as can (a
/// diff of the two runs' kinds); past [`KIND_EDITS`] kind changes none do.
/// Unpaired blocks go alone, removed before added where both fall between
/// the same pairs.
fn pair_kinds(
	old: &Side<'_>,
	removed: &[u32],
	new: &Side<'_>,
	added: &[u32],
) -> Vec<(Option<u32>, Option<u32>)> {
	let kinds_a: Vec<_> = removed
		.iter()
		.map(|&o| discriminant(&old.block(o).kind))
		.collect();
	let kinds_b: Vec<_> = added
		.iter()
		.map(|&a| discriminant(&new.block(a).kind))
		.collect();
	let mut out = Vec::with_capacity(removed.len().max(added.len()));
	let Some(runs) = myers_diff_bounded(&kinds_a, &kinds_b, KIND_EDITS) else {
		out.extend(removed.iter().map(|&o| (Some(o), None)));
		out.extend(added.iter().map(|&a| (None, Some(a))));
		return out;
	};
	// Added blocks wait for the pair after them, behind the removed ones.
	let (mut i, mut j, mut waiting) = (0, 0, Vec::new());
	for run in runs {
		let count = run.count as usize;
		if run.removed {
			out.extend(removed[i..i + count].iter().map(|&o| (Some(o), None)));
			i += count;
		} else if run.added {
			waiting.extend(added[j..j + count].iter().map(|&a| (None, Some(a))));
			j += count;
		} else {
			out.append(&mut waiting);
			out.extend((0..count).map(|k| (Some(removed[i + k]), Some(added[j + k]))));
			i += count;
			j += count;
		}
	}
	out.append(&mut waiting);
	out
}

/// A text's words (runs of letters, digits and `_`), counted.
struct Words<'a> {
	/// Each word's count.
	counts: HashMap<&'a str, u32>,
	/// All words.
	total:  u32,
}

impl<'a> Words<'a> {
	/// The words of `text`.
	fn of(text: &'a str) -> Self {
		let mut counts = HashMap::default();
		let mut total = 0;
		for word in text
			.split(|c: char| !(c.is_alphanumeric() || c == '_'))
			.filter(|w| !w.is_empty())
		{
			*counts.entry(word).or_insert(0) += 1;
			total += 1;
		}
		Self { counts, total }
	}

	/// The share of words the two texts have in common (Dice: twice the
	/// shared words over all words), 0 when either has none.
	fn dice(&self, other: &Self) -> f32 {
		if self.total == 0 || other.total == 0 {
			return 0.0;
		}
		let shared: u32 = self
			.counts
			.iter()
			.map(|(w, &c)| c.min(other.counts.get(w).copied().unwrap_or(0)))
			.sum();
		2.0 * shared as f32 / (self.total + other.total) as f32
	}
}

#[cfg(test)]
mod tests {
	use stencil_markdown::{Definitions, Options, parse_mapped};

	use super::*;

	/// The steps from `a` to `b`, with each block named by its source text.
	fn steps(a: &str, b: &str) -> Vec<String> {
		let opts = Options::default();
		let defs = Definitions::default();
		let (_, ma) = parse_mapped(a, &opts, &defs);
		let (_, mb) = parse_mapped(b, &opts, &defs);
		let (sa, sb) = (Side::new(a, &ma), Side::new(b, &mb));
		let mut out = Vec::new();
		describe(&sa, &sb, &align(&sa, &sb), 0, &mut out);
		out
	}

	fn describe(a: &Side<'_>, b: &Side<'_>, steps: &[Step], depth: usize, out: &mut Vec<String>) {
		let pad = "  ".repeat(depth);
		for step in steps {
			match step {
				Step::Same { new, .. } => out.push(format!("{pad}= {}", b.key(*new))),
				Step::Removed(o) => out.push(format!("{pad}- {}", a.key(*o))),
				Step::Added(n) => out.push(format!("{pad}+ {}", b.key(*n))),
				Step::Changed { old, new, detail } => {
					let pick = |src: &str, r: &[Range<usize>]| {
						r.iter()
							.map(|r| src[r.clone()].to_owned())
							.collect::<Vec<_>>()
							.join("|")
					};
					// Each removed run's place: the word it goes before.
					let words = |e: &Edit| {
						let before = e
							.at
							.iter()
							.map(|&at| b.src[at..].split_whitespace().next().unwrap_or_default())
							.collect::<Vec<_>>()
							.join("|");
						format!(
							"[{}] -> [{}] before [{before}]",
							pick(a.src, &e.ranges[0]),
							pick(b.src, &e.ranges[1])
						)
					};
					let detail = match detail {
						Detail::Whole => String::from("whole"),
						Detail::Words(e) => words(e),
						Detail::Lines(l) => {
							let places = l
								.at
								.iter()
								.map(|p| match p {
									Some(Place::Before(r)) => format!("before {}", &b.src[r.clone()]),
									Some(Place::After(r)) => format!("after {}", &b.src[r.clone()]),
									None => String::from("nowhere"),
								})
								.collect::<Vec<_>>()
								.join("|");
							let rows = l.rows.iter().map(words).collect::<Vec<_>>().join(", ");
							format!(
								"[{}] -> [{}] at [{places}] rows [{rows}]",
								pick(a.src, &l.ranges[0]),
								pick(b.src, &l.ranges[1])
							)
						},
					};
					out.push(format!("{pad}~ {} => {} {detail}", a.key(*old), b.key(*new)));
				},
				Step::Nested { new, steps, .. } => {
					out.push(format!("{pad}> {}", b.key(*new).lines().next().unwrap_or_default()));
					describe(a, b, steps, depth + 1, out);
				},
			}
		}
	}

	#[test]
	fn an_edited_paragraph_marks_its_changed_words() {
		assert_eq!(
			steps(
				"# Install\n\nRun the installer from the repo root.\n",
				"# Install\n\nRun the script from the repo root.\n",
			),
			[
				"= # Install",
				"~ Run the installer from the repo root. => Run the script from the repo root. \
				 [installer] -> [script] before [script]",
			],
		);
	}

	#[test]
	fn a_wholesale_edit_past_the_pairing_budget_pairs_blocks_in_order() {
		// Every paragraph edited: one run of 70 removed and 70 added blocks,
		// 4,900 comparisons (past the budget).
		let doc = |word: &str| {
			(0..70)
				.map(|i| format!("Line {i} says {word} today\n\n"))
				.collect::<Vec<_>>()
				.concat()
		};
		let out = steps(&doc("hello"), &doc("goodbye"));
		assert_eq!(out.len(), 70, "{out:?}");
		assert!(out.iter().all(|step| step.starts_with("~ ")), "{out:?}");
		assert_eq!(
			out[3],
			"~ Line 3 says hello today => Line 3 says goodbye today [hello] -> [goodbye] before \
			 [goodbye]"
		);
	}

	#[test]
	fn an_item_added_to_a_list_marks_that_item_only() {
		assert_eq!(steps("- one\n- two\n- three\n", "- one\n- two\n- two and a half\n- three\n"), [
			"> - one",
			"  = one",
			"  = two",
			"  + two and a half",
			"  = three"
		],);
	}

	#[test]
	fn renumbering_an_ordered_list_changes_no_item() {
		assert_eq!(steps("1. alpha\n2. gamma\n", "1. alpha\n2. beta\n3. gamma\n"), [
			"> 1. alpha",
			"  = alpha",
			"  + beta",
			"  = gamma"
		],);
	}

	#[test]
	fn a_paragraph_inserted_before_an_edited_one_pairs_the_edit() {
		assert_eq!(
			steps(
				"Keep this.\n\nThe quick brown fox jumps over the lazy dog.\n",
				"Keep this.\n\nA brand new paragraph here.\n\nThe quick brown fox leaps over the lazy \
				 dog.\n",
			),
			[
				"= Keep this.",
				"+ A brand new paragraph here.",
				"~ The quick brown fox jumps over the lazy dog. => The quick brown fox leaps over the \
				 lazy dog. [jumps] -> [leaps] before [leaps]",
			],
		);
	}

	#[test]
	fn a_changed_code_block_marks_its_changed_lines() {
		assert_eq!(steps("```sh\nmake\nmake install\n```\n", "```sh\nmake\njust install\n```\n"), [
			"~ ```sh\nmake\nmake install\n``` => ```sh\nmake\njust install\n``` [make install] -> \
			 [just install] at [before just install] rows []"
		],);
	}

	#[test]
	fn a_removed_word_goes_before_the_next_word_kept() {
		assert_eq!(steps("Run the installer from the root.\n", "Run from the root.\n"), [
			"~ Run the installer from the root. => Run from the root. [the installer] -> [] before \
			 [from]"
		],);
	}

	#[test]
	fn words_removed_at_the_end_go_at_the_end() {
		assert_eq!(steps("Exports to CSV\n", "Exports\n"), [
			"~ Exports to CSV => Exports [to CSV] -> [] before []"
		],);
	}

	#[test]
	fn a_table_row_edited_in_place_marks_its_words() {
		assert_eq!(
			steps(
				"| Command | Does |\n| --- | --- |\n| `up` | Starts the tracker |\n",
				"| Command | Does |\n| --- | --- |\n| `up` | Launches the tracker |\n",
			),
			["~ | Command | Does |\n| --- | --- |\n| `up` | Starts the tracker | => | Command | \
			  Does |\n| --- | --- |\n| `up` | Launches the tracker | [] -> [] at [] rows [[Starts] \
			  -> [Launches] before [Launches]]"],
		);
	}

	#[test]
	fn a_removed_table_row_goes_where_it_stood() {
		assert_eq!(
			steps(
				"| Name | N |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n| gamma | 3 |\n",
				"| Name | N |\n| --- | --- |\n| alpha | 1 |\n| gamma | 3 |\n",
			),
			["~ | Name | N |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n| gamma | 3 | => | Name | \
			  N |\n| --- | --- |\n| alpha | 1 |\n| gamma | 3 | [| beta | 2 |] -> [] at [before | \
			  gamma | 3 |] rows []"],
		);
	}

	#[test]
	fn unrelated_blocks_are_removed_and_added() {
		assert_eq!(steps("Alpha beta gamma.\n\n---\n", "Something else entirely.\n\n---\n"), [
			"- Alpha beta gamma.",
			"+ Something else entirely.",
			"= ---"
		],);
	}

	#[test]
	fn a_changed_bullet_alone_changes_the_whole_list() {
		assert_eq!(steps("- a\n- b\n", "* a\n* b\n"), ["~ - a\n- b => * a\n* b whole"]);
	}
}
