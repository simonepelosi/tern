//! Neutral visual rows and layout for aligned diffs.

use std::ops::Range;

/// A diff row's role in the visual layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
	/// A hunk header.
	Hunk,
	/// A line common to both sides.
	Context,
	/// An addition, deletion, or aligned replacement.
	Change,
}

/// An aligned input row; hunk markers are included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Row {
	/// The row's role.
	pub kind: Kind,
	/// Whether an old line is present.
	pub old:  bool,
	/// Whether a new line is present.
	pub new:  bool,
}

/// Optional line metadata for a viewer's aligned rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line<'a> {
	/// One-based line number.
	pub number: u32,
	/// Line text.
	pub text:   &'a str,
	/// Intra-line changed byte ranges in `text`.
	pub spans:  &'a [Range<usize>],
}

/// An aligned row with the optional line metadata used to render each side.
///
/// Pass the `row` fields, in the same order, to [`unified`] or [`split`].
/// A resulting [`Vis`] can then recover this data with [`Vis::data`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowData<'a> {
	/// The neutral input to the layout algorithm.
	pub row: Row,
	/// The old-side line, if present.
	pub old: Option<Line<'a>>,
	/// The new-side line, if present.
	pub new: Option<Line<'a>>,
}

/// Unchanged lines one expand-up or expand-down step reveals.
pub const STEP: u32 = 20;

/// Which side of a diff row a unified row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
	/// The removed (old) line.
	Old,
	/// The added (new) line.
	New,
	/// Context: the line exists on both sides.
	Both,
}

/// Side order used for every contiguous unified change block.
pub const CHANGE_SIDES: [Side; 2] = [Side::Old, Side::New];

/// Visual offsets of the old and new lines within a unified change block.
///
/// The returned ranges are relative to the beginning of the block.
pub const fn unified_change(old: usize, new: usize) -> [(Side, Range<usize>); 2] {
	[(CHANGE_SIDES[0], 0..old), (CHANGE_SIDES[1], old..old + new)]
}

/// One visual row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Vis {
	/// A hunk header: its diff row and hunk index.
	Hunk {
		/// Diff row index.
		row:  usize,
		/// Zero-based index among hunk headers.
		hunk: usize,
	},
	/// Unified: one side of a diff row.
	Line {
		/// Diff row index.
		row:  usize,
		/// Which side.
		side: Side,
	},
	/// Split: both sides of a diff row.
	Pair {
		/// Diff row index.
		row: usize,
	},
	/// Whole file: a line index (0-based).
	File {
		/// Line index.
		line: usize,
	},
	/// Unchanged lines outside the hunks, folded away.
	Gap {
		/// Its first old line (1-based).
		old:   u32,
		/// Its first new line (1-based).
		new:   u32,
		/// Its lines.
		len:   u32,
		/// Lines show above it (it can expand down from them).
		above: bool,
		/// Lines show below it (it can expand up from them).
		below: bool,
	},
	/// An unchanged line outside the hunks, revealed (both sides, 1-based).
	Ctx {
		/// Old line.
		old: u32,
		/// New line.
		new: u32,
	},
	/// A row of a note the viewer shows under a line (a review comment),
	/// inserted by [`annotate`].
	Note {
		/// The note's index among the viewer's notes.
		note: usize,
		/// Which of the note's rows it is (0 first).
		line: u32,
	},
}

impl Vis {
	/// The diff row this visual row shows (none for file lines, gaps,
	/// revealed context and notes).
	pub const fn row(self) -> Option<usize> {
		match self {
			Self::Hunk { row, .. } | Self::Line { row, .. } | Self::Pair { row } => Some(row),
			Self::File { .. } | Self::Gap { .. } | Self::Ctx { .. } | Self::Note { .. } => None,
		}
	}

	/// Resolve this visual row against aligned input data in layout order.
	///
	/// File, gap, revealed-context and note rows do not correspond to an
	/// input row.
	pub fn data<'a, 'text>(self, rows: &'a [RowData<'text>]) -> Option<&'a RowData<'text>> {
		self.row().and_then(|row| rows.get(row))
	}
}

/// The visual rows of one layout and the way back from diff rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
	/// Visual rows, top to bottom.
	pub vis:   Vec<Vis>,
	/// The first visual row of every diff row (seeking, find hits).
	pub first: Vec<usize>,
}

impl Layout {
	/// Number of visual rows.
	pub const fn len(&self) -> usize {
		self.vis.len()
	}

	/// Whether there are no visual rows.
	pub const fn is_empty(&self) -> bool {
		self.vis.is_empty()
	}

	/// The visual row a diff row starts at (clamped).
	pub fn at(&self, row: usize) -> usize {
		self
			.first
			.get(row)
			.copied()
			.unwrap_or_else(|| self.vis.len().saturating_sub(1))
	}
}

/// The unified layout: context once, and within every change block all
/// removed lines first, then all added lines.
pub fn unified(rows: &[Row]) -> Layout {
	let mut vis = Vec::with_capacity(rows.len() + rows.len() / 4);
	let mut first = vec![0; rows.len()];
	let mut hunk = 0;
	let mut i = 0;
	while i < rows.len() {
		match rows[i].kind {
			Kind::Hunk => {
				first[i] = vis.len();
				vis.push(Vis::Hunk { row: i, hunk });
				hunk += 1;
				i += 1;
			},
			Kind::Context => {
				first[i] = vis.len();
				vis.push(Vis::Line { row: i, side: Side::Both });
				i += 1;
			},
			_ => {
				let end = rows[i..]
					.iter()
					.position(|r| r.kind != Kind::Change)
					.map_or(rows.len(), |n| i + n);
				for side in CHANGE_SIDES {
					for (r, row) in rows.iter().enumerate().take(end).skip(i) {
						if side == Side::Old {
							first[r] = vis.len();
						}
						let present = match side {
							Side::Old => row.old,
							Side::New => row.new,
							Side::Both => false,
						};
						if present {
							if side == Side::New && !row.old {
								first[r] = vis.len();
							}
							vis.push(Vis::Line { row: r, side });
						}
					}
				}
				i = end;
			},
		}
	}
	Layout { vis, first }
}

/// The split layout: one visual row per diff row.
pub fn split(rows: &[Row]) -> Layout {
	let mut hunk = 0;
	let vis = rows
		.iter()
		.enumerate()
		.map(|(row, r)| {
			if r.kind == Kind::Hunk {
				hunk += 1;
				Vis::Hunk { row, hunk: hunk - 1 }
			} else {
				Vis::Pair { row }
			}
		})
		.collect();
	Layout { vis, first: (0..rows.len()).collect() }
}

/// The whole-file layout of `lines` lines.
pub fn file(lines: usize) -> Layout {
	Layout { vis: (0..lines).map(|line| Vis::File { line }).collect(), first: Vec::new() }
}

/// Unchanged lines outside the hunks: before the first hunk, between two,
/// or after the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
	/// The hunk after it (the hunk count for the tail).
	pub hunk: usize,
	/// Its first old line (1-based).
	pub old:  u32,
	/// Its first new line (1-based).
	pub new:  u32,
	/// Its lines.
	pub len:  u32,
}

impl Region {
	/// Its new lines.
	pub const fn lines(&self) -> Range<u32> {
		self.new..self.new + self.len
	}
}

/// Which part of a gap a button reveals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expand {
	/// [`STEP`] lines at its bottom (up from the lines below it).
	Up,
	/// [`STEP`] lines at its top (down from the lines above it).
	Down,
	/// All of it.
	All,
}

/// The new lines revealed outside the hunks: sorted, disjoint ranges that
/// never touch (touching ones merge).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Reveal(Vec<Range<u32>>);

impl Reveal {
	/// Folds everything away again.
	pub fn clear(&mut self) {
		self.0.clear();
	}

	/// Reveals `lines`, merging the ranges it overlaps or touches; whether
	/// anything new shows.
	pub fn add(&mut self, lines: Range<u32>) -> bool {
		if lines.is_empty()
			|| self
				.0
				.iter()
				.any(|r| r.start <= lines.start && lines.end <= r.end)
		{
			return false;
		}
		let (mut start, mut end) = (lines.start, lines.end);
		self.0.retain(|r| {
			let apart = r.end < start || r.start > end;
			if !apart {
				start = start.min(r.start);
				end = end.max(r.end);
			}
			apart
		});
		let at = self.0.partition_point(|r| r.start < start);
		self.0.insert(at, start..end);
		true
	}

	/// The runs of `lines` still folded away, top to bottom.
	pub fn hidden(&self, lines: Range<u32>) -> Vec<Range<u32>> {
		let mut out = Vec::new();
		let mut at = lines.start;
		for r in &self.0 {
			if r.end <= at {
				continue;
			}
			if r.start >= lines.end {
				break;
			}
			if r.start > at {
				out.push(at..r.start);
			}
			at = r.end;
		}
		if at < lines.end {
			out.push(at..lines.end);
		}
		out
	}

	/// Reveals what `how` names of the folded run `run`.
	pub fn expand(&mut self, run: Range<u32>, how: Expand) -> bool {
		let step = (run.end - run.start).min(STEP);
		let lines = match how {
			Expand::Up => run.end - step..run.end,
			Expand::Down => run.start..run.start + step,
			Expand::All => run,
		};
		self.add(lines)
	}

	/// Reveals [`STEP`] more lines on each side of hunk `hunk`: the bottom
	/// of the folded run nearest above it, the top of the one nearest below.
	pub fn around(&mut self, regions: &[Region], hunk: usize) -> bool {
		let before = regions
			.iter()
			.find(|r| r.hunk == hunk)
			.and_then(|r| self.hidden(r.lines()).pop());
		let after = regions
			.iter()
			.find(|r| r.hunk == hunk + 1)
			.and_then(|r| self.hidden(r.lines()).into_iter().next());
		let up = before.is_some_and(|run| self.expand(run, Expand::Up));
		let down = after.is_some_and(|run| self.expand(run, Expand::Down));
		up || down
	}

	/// Whether any line of `regions` is folded away.
	pub fn hides(&self, regions: &[Region]) -> bool {
		regions.iter().any(|r| !self.hidden(r.lines()).is_empty())
	}

	/// Whether hunk `hunk` runs on into the lines around it: `regions` has
	/// some, and none next to the hunk is folded away.
	pub fn joins(&self, regions: &[Region], hunk: usize) -> bool {
		!regions.is_empty()
			&& regions
				.iter()
				.filter(|r| r.hunk == hunk || r.hunk == hunk + 1)
				.all(|r| self.hidden(r.lines()).is_empty())
	}

	/// Reveals every line of `regions`.
	pub fn all(&mut self, regions: &[Region]) {
		for r in regions {
			self.add(r.lines());
		}
	}
}

/// Adds unchanged `regions` to a unified or split diff `layout`.
///
/// Regions appear above the header of the hunk after each and at the end: lines
/// `reveal` shows as context rows, each run of the others folded into a gap
/// row.
pub fn unfold(layout: &Layout, regions: &[Region], reveal: &Reveal, hunk_count: usize) -> Layout {
	if regions.is_empty() {
		return layout.clone();
	}
	let tail = hunk_count;
	let emit = |vis: &mut Vec<Vis>, region: &Region| {
		let lines = region.lines();
		let ctx = |vis: &mut Vec<Vis>, run: Range<u32>| {
			vis.extend(run.map(|new| Vis::Ctx { old: region.old + (new - region.new), new }));
		};
		let mut at = lines.start;
		for run in reveal.hidden(lines.clone()) {
			ctx(vis, at..run.start);
			vis.push(Vis::Gap {
				old:   region.old + (run.start - region.new),
				new:   run.start,
				len:   run.end - run.start,
				above: region.hunk > 0 || run.start > lines.start,
				below: region.hunk < tail || run.end < lines.end,
			});
			at = run.end;
		}
		ctx(vis, at..lines.end);
	};
	let mut vis = Vec::with_capacity(layout.vis.len() + regions.len());
	let mut moved = Vec::with_capacity(layout.vis.len());
	let mut next = regions.iter().peekable();
	for &v in &layout.vis {
		if let Vis::Hunk { hunk, .. } = v {
			while let Some(region) = next.next_if(|r| r.hunk <= hunk) {
				emit(&mut vis, region);
			}
		}
		moved.push(vis.len());
		vis.push(v);
	}
	for region in next {
		emit(&mut vis, region);
	}
	let first = layout
		.first
		.iter()
		.map(|&at| moved.get(at).copied().unwrap_or(0))
		.collect();
	Layout { vis, first }
}

/// A note's rows to insert into a layout ([`annotate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insert {
	/// The visual row the note goes under.
	pub after: usize,
	/// The note's index among the viewer's notes.
	pub note:  usize,
	/// Its rows (at least one shows).
	pub rows:  u32,
}

/// `layout` with notes' rows ([`Vis::Note`]) under the visual rows
/// `inserts` name (sorted by [`Insert::after`]; notes under one row keep
/// their order).
///
/// And `seg`, each visual row's wrap segment, with a 0 for
/// each note row (left empty when `seg` is: no wrap). Seeks to diff rows
/// move with their rows.
pub fn annotate(layout: &Layout, seg: &[u32], inserts: &[Insert]) -> (Layout, Vec<u32>) {
	let added: usize = inserts.iter().map(|i| i.rows.max(1) as usize).sum();
	let mut vis = Vec::with_capacity(layout.vis.len() + added);
	let mut segs = Vec::with_capacity(if seg.is_empty() { 0 } else { seg.len() + added });
	let mut moved = Vec::with_capacity(layout.vis.len());
	let mut next = inserts.iter().peekable();
	for (at, &v) in layout.vis.iter().enumerate() {
		moved.push(vis.len());
		vis.push(v);
		if let Some(&s) = seg.get(at) {
			segs.push(s);
		}
		while let Some(insert) = next.next_if(|i| i.after <= at) {
			for line in 0..insert.rows.max(1) {
				vis.push(Vis::Note { note: insert.note, line });
				if !seg.is_empty() {
					segs.push(0);
				}
			}
		}
	}
	let first = layout
		.first
		.iter()
		.map(|&at| moved.get(at).copied().unwrap_or(0))
		.collect();
	(Layout { vis, first }, segs)
}

/// Wrap of `layout`.
///
/// Every visual row repeats once per row its text wraps
/// into (`rows` of each, at least one; the caller breaks the text, e.g. at
/// words with `stencil_code::wrap::rows`), with each repeat's segment index.
pub fn wrap(layout: &Layout, rows: impl Fn(Vis) -> usize) -> (Layout, Vec<u32>) {
	let mut vis = Vec::with_capacity(layout.vis.len());
	let mut seg = Vec::with_capacity(layout.vis.len());
	let mut moved = Vec::with_capacity(layout.vis.len());
	for &v in &layout.vis {
		moved.push(vis.len());
		for s in 0..rows(v).max(1) {
			vis.push(v);
			seg.push(u32::try_from(s).unwrap_or(u32::MAX));
		}
	}
	let first = layout
		.first
		.iter()
		.map(|&at| moved.get(at).copied().unwrap_or(0))
		.collect();
	(Layout { vis, first }, seg)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn change_ranges_are_relative_to_the_block() {
		assert_eq!(unified_change(2, 3), [(Side::Old, 0..2), (Side::New, 2..5)]);
		assert_eq!(unified_change(0, 1), [(Side::Old, 0..0), (Side::New, 0..1)]);
	}

	#[test]
	fn aligned_changes_keep_order_and_seek_positions() {
		let rows = [
			Row { kind: Kind::Hunk, old: false, new: false },
			Row { kind: Kind::Context, old: true, new: true },
			Row { kind: Kind::Change, old: true, new: true },
			Row { kind: Kind::Change, old: true, new: false },
			Row { kind: Kind::Change, old: false, new: true },
			Row { kind: Kind::Hunk, old: false, new: false },
		];
		let unified = unified(&rows);
		assert_eq!(unified.vis, vec![
			Vis::Hunk { row: 0, hunk: 0 },
			Vis::Line { row: 1, side: Side::Both },
			Vis::Line { row: 2, side: Side::Old },
			Vis::Line { row: 3, side: Side::Old },
			Vis::Line { row: 2, side: Side::New },
			Vis::Line { row: 4, side: Side::New },
			Vis::Hunk { row: 5, hunk: 1 },
		]);
		assert_eq!(unified.first, [0, 1, 2, 3, 5, 6]);
		let split = split(&rows);
		assert_eq!(split.vis[2], Vis::Pair { row: 2 });
		assert_eq!(split.first, [0, 1, 2, 3, 4, 5]);

		let spans = std::iter::once(1..2).collect::<Vec<_>>();
		let data = [RowData {
			row: rows[2],
			old: Some(Line { number: 7, text: "old", spans: &spans }),
			new: Some(Line { number: 8, text: "new", spans: &spans }),
		}];
		let visual = Vis::Line { row: 0, side: Side::Old };
		assert_eq!(visual.data(&data).unwrap().old.as_ref().unwrap().spans, spans);
		assert!(Vis::File { line: 0 }.data(&data).is_none());
	}

	#[test]
	fn gaps_and_reveals_shift_row_positions() {
		let rows = [Row { kind: Kind::Hunk, old: false, new: false }];
		let regions = [Region { hunk: 0, old: 1, new: 1, len: 3 }];
		let mut reveal = Reveal::default();
		reveal.add(2..3);
		let layout = unfold(&split(&rows), &regions, &reveal, 1);
		assert_eq!(layout.vis, [
			Vis::Gap { old: 1, new: 1, len: 1, above: false, below: true },
			Vis::Ctx { old: 2, new: 2 },
			Vis::Gap { old: 3, new: 3, len: 1, above: true, below: true },
			Vis::Hunk { row: 0, hunk: 0 },
		]);
		assert_eq!(layout.first, [3]);
	}

	#[test]
	fn a_hunk_joins_its_surroundings_once_both_gaps_are_open() {
		let regions = [Region { hunk: 0, old: 1, new: 1, len: 3 }, Region {
			hunk: 1,
			old:  10,
			new:  10,
			len:  40,
		}];
		let joins = |reveal: &Reveal| [0, 1].map(|hunk| reveal.joins(&regions, hunk));
		let mut reveal = Reveal::default();
		assert_eq!(joins(&reveal), [false, false]);
		reveal.add(10..49);
		assert_eq!(joins(&reveal), [false, false], "a line is still folded");
		reveal.add(49..50);
		assert_eq!(joins(&reveal), [false, true], "nothing follows the last hunk");
		reveal.all(&regions);
		assert_eq!(joins(&reveal), [true, true]);
		assert!(!reveal.joins(&[], 0), "a diff without its surroundings");
	}

	#[test]
	fn notes_go_under_their_rows_and_shift_seeks() {
		let rows = [
			Row { kind: Kind::Hunk, old: false, new: false },
			Row { kind: Kind::Context, old: true, new: true },
			Row { kind: Kind::Context, old: true, new: true },
		];
		let base = split(&rows);
		let inserts =
			[Insert { after: 1, note: 0, rows: 2 }, Insert { after: 1, note: 1, rows: 1 }, Insert {
				after: 2,
				note:  2,
				rows:  0,
			}];
		let (layout, seg) = annotate(&base, &[0, 0, 1], &inserts);
		assert_eq!(layout.vis, [
			Vis::Hunk { row: 0, hunk: 0 },
			Vis::Pair { row: 1 },
			Vis::Note { note: 0, line: 0 },
			Vis::Note { note: 0, line: 1 },
			Vis::Note { note: 1, line: 0 },
			Vis::Pair { row: 2 },
			Vis::Note { note: 2, line: 0 },
		]);
		assert_eq!(seg, [0, 0, 0, 0, 0, 1, 0]);
		assert_eq!(layout.first, [0, 1, 5]);
		let (_, seg) = annotate(&base, &[], &inserts);
		assert!(seg.is_empty(), "no wrap stays unwrapped");
	}
}
