//! The display model: which line every visual row of the diff surface
//! shows, for the unified, split and whole-file layouts, plus the pure
//! helpers the renderer needs (row text, find-hit ranges)
//! and the unchanged lines outside the hunks ([`Region`]), folded into gap
//! rows until revealed ([`Reveal`], [`unfold`]).

use std::{cmp::Reverse, collections::BTreeMap};

use stencil_code::{WrapIndent, WrapMode, wrap};
use stencil_diff::layout::{self, Kind, Layout, Region, Reveal, Row, Side, Vis};
use stencil_git::model::{DiffDoc, DiffRow, Line, RowKind};

use crate::reviews;

/// Whether a diff row is a change (pickable, staged by line).
pub const fn is_change(kind: RowKind) -> bool {
	matches!(kind, RowKind::Changed | RowKind::Added | RowKind::Deleted)
}

/// Convert the git rows into neutral aligned layout inputs.
fn rows(doc: &DiffDoc) -> Vec<Row> {
	doc.rows
		.iter()
		.map(|row| Row {
			kind: match row.kind {
				RowKind::Hunk => Kind::Hunk,
				RowKind::Context => Kind::Context,
				_ => Kind::Change,
			},
			old:  row.old.is_some(),
			new:  row.new.is_some(),
		})
		.collect()
}

/// The unified layout, with removed lines before added lines.
pub fn unified(doc: &DiffDoc) -> Layout {
	layout::unified(&rows(doc))
}

/// The split layout, with one visual row per diff row.
pub fn split(doc: &DiffDoc) -> Layout {
	layout::split(&rows(doc))
}

/// The rows of the hunk whose header is diff row `header`: up to the next
/// header or the end.
pub fn hunk_rows(doc: &DiffDoc, header: usize) -> std::ops::Range<usize> {
	let start = header + 1;
	let end = doc.rows[start.min(doc.rows.len())..]
		.iter()
		.position(|r| r.kind == RowKind::Hunk)
		.map_or(doc.rows.len(), |n| start + n);
	start..end
}

/// Rows visual row `v` of `doc` wraps into at `cols` cells ([`wrap_rows`];
/// a pair, its taller side's).
pub fn vis_rows(doc: &DiffDoc, v: Vis, cols: usize) -> usize {
	let rows = |l: &Option<Line>| l.as_ref().map_or(1, |l| wrap_rows(&l.text, cols));
	match v {
		Vis::Line { row, side: Side::Old } => rows(&doc.rows[row].old),
		Vis::Line { row, .. } => rows(&doc.rows[row].new),
		Vis::Pair { row } => rows(&doc.rows[row].old).max(rows(&doc.rows[row].new)),
		Vis::Hunk { .. }
		| Vis::File { .. }
		| Vis::Gap { .. }
		| Vis::Ctx { .. }
		| Vis::Note { .. } => 1,
	}
}

/// The unchanged regions of `doc` between its hunks and the ends of its
/// sides (`old_len` and `new_len` lines), from the hunks' headers. A hunk
/// that adds or removes nothing on a side starts after the line its
/// header names, as git writes it. Adjacent hunks leave no region.
pub fn regions(doc: &DiffDoc, old_len: u32, new_len: u32) -> Vec<Region> {
	if doc.hunks.is_empty() {
		return Vec::new();
	}
	let mut out = Vec::with_capacity(doc.hunks.len() + 1);
	let mut push = |hunk, (old, new): (u32, u32), (old_end, new_end): (u32, u32)| {
		let len = old_end.saturating_sub(old).min(new_end.saturating_sub(new));
		if len > 0 {
			out.push(Region { hunk, old, new, len });
		}
	};
	let mut next = (1, 1);
	for (i, h) in doc.hunks.iter().enumerate() {
		let first =
			(h.old_start + u32::from(h.old_lines == 0), h.new_start + u32::from(h.new_lines == 0));
		push(i, next, first);
		next = (first.0 + h.old_lines, first.1 + h.new_lines);
	}
	push(doc.hunks.len(), next, (old_len + 1, new_len + 1));
	out
}

/// The unchanged regions `doc`'s hunk headers alone tell of: before each
/// hunk. What follows the last one takes the sides' lengths ([`regions`]).
pub fn regions_between(doc: &DiffDoc) -> Vec<Region> {
	let Some(last) = doc.hunks.last() else {
		return Vec::new();
	};
	let end = |start: u32, lines: u32| (start + lines).saturating_sub(u32::from(lines > 0));
	regions(doc, end(last.old_start, last.old_lines), end(last.new_start, last.new_lines))
}

/// The whole old side of `doc`, read back from its whole `new` side: the
/// lines between the hunks are the same on both. `None` when `new` is too
/// short to be the side the diff was made from.
pub fn old_side(doc: &DiffDoc, new: &[String]) -> Option<Vec<String>> {
	let mut old = Vec::with_capacity(new.len());
	let mut at = 0;
	for hunk in &doc.hunks {
		let start = (hunk.new_start + u32::from(hunk.new_lines == 0)).checked_sub(1)? as usize;
		old.extend_from_slice(new.get(at..start)?);
		let rows = &doc.rows[hunk_rows(doc, hunk.row)];
		old.extend(
			rows
				.iter()
				.filter_map(|r| r.old.as_ref())
				.map(|l| l.text.clone()),
		);
		at = start + hunk.new_lines as usize;
	}
	old.extend_from_slice(new.get(at..)?);
	Some(old)
}

/// Whether every line of `doc` reads as its side does (`old` and `new` give
/// line `i`, 0-based), so the sides can show the lines around the hunks.
/// A context row needs one side: ignoring whitespace, git prints one text
/// for both. Sides that went through a filter or are LFS pointers differ.
pub fn agrees<'a>(
	doc: &DiffDoc,
	old: impl Fn(usize) -> Option<&'a str>,
	new: impl Fn(usize) -> Option<&'a str>,
) -> bool {
	let on = |side: &dyn Fn(usize) -> Option<&'a str>, line: &Option<Line>| {
		line.as_ref().is_none_or(|l| {
			(l.no as usize)
				.checked_sub(1)
				.and_then(side)
				.is_some_and(|t| t == l.text)
		})
	};
	doc.rows.iter().all(|r| match r.kind {
		RowKind::Hunk => true,
		RowKind::Context => on(&old, &r.old) || on(&new, &r.new),
		_ => on(&old, &r.old) && on(&new, &r.new),
	})
}

/// Insert neutral unchanged regions into a git diff's visual layout.
pub fn unfold(doc: &DiffDoc, layout: &Layout, regions: &[Region], reveal: &Reveal) -> Layout {
	layout::unfold(layout, regions, reveal, doc.hunks.len())
}

/// Tab stops in a diff's text (the code view's default).
const TAB: u32 = 4;

/// Rows `text` wraps into at `cols` cells: the code view's word wrap
/// ([`wrap::rows`]) with the default continuation indent.
pub fn wrap_rows(text: &str, cols: usize) -> usize {
	let cols = u32::try_from(cols.max(8)).unwrap_or(u32::MAX);
	wrap::rows(text, cols, TAB, WrapIndent::Indent, WrapMode::Whitespace, |_| {}) as usize
}

/// The byte range of `text` its wrapped row `seg` shows at `cols` cells
/// ([`wrap_rows`]), and that row's hanging indent in cells (0 on the first
/// row); an empty range at the end past its last row.
pub fn segment(text: &str, cols: usize, seg: usize) -> (std::ops::Range<usize>, u32) {
	let cols = u32::try_from(cols.max(8)).unwrap_or(u32::MAX);
	let mut start = None;
	let mut end = text.len();
	let mut i = 0;
	wrap::rows(text, cols, TAB, WrapIndent::Indent, WrapMode::Whitespace, |r| {
		if i == seg {
			start = Some((r.byte as usize, r.indent));
		} else if i == seg + 1 {
			end = r.byte as usize;
		}
		i += 1;
	});
	start.map_or((text.len()..text.len(), 0), |(at, indent)| (at..end, indent))
}

/// The text a picked row copies as: the new side for additions, changes
/// and context, the old side for deletions.
pub fn row_text(row: &DiffRow) -> Option<&str> {
	match row.kind {
		RowKind::Hunk => None,
		RowKind::Deleted => row.old.as_ref().map(|l| l.text.as_str()),
		_ => row
			.new
			.as_ref()
			.or(row.old.as_ref())
			.map(|l| l.text.as_str()),
	}
}

/// Byte ranges of case-insensitive occurrences of `query` in `text`
/// (non-overlapping, left to right).
pub fn find_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
	let mut out = Vec::new();
	if query.is_empty() {
		return out;
	}
	let mut at = 0;
	while at < text.len() {
		if let Some(len) = match_len(&text[at..], query) {
			out.push((at, at + len));
			at += len.max(1);
		} else {
			at += text[at..].chars().next().map_or(1, char::len_utf8);
		}
	}
	out
}

/// The byte length of the prefix of `text` equal to `query` ignoring case.
fn match_len(text: &str, query: &str) -> Option<usize> {
	let mut t = text.char_indices();
	for q in query.chars() {
		let (_, c) = t.next()?;
		if c != q && !c.to_lowercase().eq(q.to_lowercase()) {
			return None;
		}
	}
	Some(t.offset())
}

/// The text of `doc`'s lines on the old (0) and new (1) side, by line
/// number: what a comment's line is found by while the whole sides are
/// not there.
pub fn known_lines(doc: &DiffDoc) -> [BTreeMap<u32, &str>; 2] {
	let mut known = [BTreeMap::new(), BTreeMap::new()];
	for row in &doc.rows {
		for (side, line) in [&row.old, &row.new].into_iter().enumerate() {
			if let Some(line) = line {
				known[side].insert(line.no, line.text.as_str());
			}
		}
	}
	known
}

/// The (first) line on `side` visual row `v` of `doc` shows: a folded
/// gap's first; `None` for rows without one there.
pub fn side_line(doc: &DiffDoc, v: Vis, side: reviews::Side) -> Option<u32> {
	let new = side == reviews::Side::New;
	let of = |row: usize| {
		let r = doc.rows.get(row)?;
		let line = if new { r.new.as_ref() } else { r.old.as_ref() };
		line.map(|l| l.no)
	};
	match v {
		Vis::Line { row, side: shows } => {
			let on = if new {
				shows != Side::Old
			} else {
				shows != Side::New
			};
			on.then(|| of(row)).flatten()
		},
		Vis::Pair { row } => of(row),
		Vis::Ctx { old, new: n } | Vis::Gap { old, new: n, .. } => Some(if new { n } else { old }),
		Vis::Hunk { .. } | Vis::File { .. } | Vis::Note { .. } => None,
	}
}

/// The last visual row of `layout` showing a line up to `line` on `side`
/// (a folded gap that holds it, when hidden): what a comment on it goes
/// under.
pub fn row_of(doc: &DiffDoc, layout: &Layout, side: reviews::Side, line: u32) -> usize {
	layout
		.vis
		.iter()
		.rposition(|&v| side_line(doc, v, side).is_some_and(|no| no <= line))
		.unwrap_or(0)
}

/// The lines above a match that tell it from the same text elsewhere.
const CONTEXT: usize = 3;

/// The line (of `known`, one side's lines by number) nearest to where code
/// that has changed since used to be: `code` is what it read, down to the
/// line in question, which was line `was` then.
///
/// That line itself is looked for first, as it was or rewritten in part,
/// then the ones above it, last to first; of equal finds the one under the
/// same lines wins, then the closest. A line of a few signs (`}`) counts only
/// under the same line as before. `None` when nothing of `code` is left.
pub fn relocate(known: &BTreeMap<u32, &str>, code: &[String], was: u32) -> Option<u32> {
	code.iter().enumerate().rev().find_map(|(i, text)| {
		let back = u32::try_from(code.len() - 1 - i).unwrap_or(u32::MAX);
		let at = was.saturating_sub(back);
		let bare = text.trim().len() < 4;
		known
			.iter()
			.filter_map(|(&no, &line)| {
				let same = line == text;
				if !same && (bare || !alike(line, text)) {
					return None;
				}
				let under = code[..i]
					.iter()
					.rev()
					.take(CONTEXT)
					.zip((1..no).rev())
					.take_while(|&(above, no)| known.get(&no).is_some_and(|line| line == above))
					.count();
				(!bare || under > 0).then_some(((same, under, Reverse(no.abs_diff(at))), no))
			})
			.max()
			.map(|(_, no)| no)
	})
}

/// Whether two lines read as one edited in place: most of the longer is the
/// start and the end they share.
fn alike(a: &str, b: &str) -> bool {
	let (a, b) = (a.trim().as_bytes(), b.trim().as_bytes());
	let start = a.iter().zip(b).take_while(|(a, b)| a == b).count();
	let end = a[start..]
		.iter()
		.rev()
		.zip(b[start..].iter().rev())
		.take_while(|(a, b)| a == b)
		.count();
	(start + end) * 5 >= a.len().max(b.len()) * 3
}

/// Resolves exact plugin note anchors to their last visual segment. A
/// folded gap or an absent side never stands in for another line.
pub fn note_anchors(
	doc: &DiffDoc,
	layout: &Layout,
	notes: impl Iterator<Item = (reviews::Side, u32)>,
) -> [BTreeMap<u32, Option<usize>>; 2] {
	let mut anchors: [BTreeMap<_, _>; 2] = Default::default();
	for (side, line) in notes {
		anchors[usize::from(side == reviews::Side::New)].insert(line, None);
	}
	let mut remaining = anchors.iter().map(BTreeMap::len).sum::<usize>();
	for (at, &vis) in layout.vis.iter().enumerate().rev() {
		if matches!(vis, Vis::Gap { .. }) {
			continue;
		}
		for (side, anchors) in [reviews::Side::Old, reviews::Side::New]
			.into_iter()
			.zip(&mut anchors)
		{
			if let Some(line) = side_line(doc, vis, side)
				&& let Some(slot @ None) = anchors.get_mut(&line)
			{
				*slot = Some(at);
				remaining -= 1;
			}
		}
		if remaining == 0 {
			break;
		}
	}
	anchors
}

/// Whether visual row `v` of `doc` shows one of lines `start..=end` on
/// `side` (folded gaps show none).
pub fn on_lines(doc: &DiffDoc, v: Vis, side: reviews::Side, start: u32, end: u32) -> bool {
	!matches!(v, Vis::Gap { .. })
		&& side_line(doc, v, side).is_some_and(|no| (start..=end).contains(&no))
}

/// A comment's `text` broken into rows of at most `cols` characters: at
/// its line breaks, and after the last space that fits (mid-word when
/// none does).
pub fn wrap_note(text: &str, cols: usize) -> Vec<String> {
	let cols = cols.max(1);
	let text = text.replace('\t', "    ");
	let mut out = Vec::new();
	for line in text.trim_end().split('\n') {
		let mut rest = line.trim_end();
		while rest.chars().count() > cols {
			let cut = rest
				.char_indices()
				.nth(cols)
				.map_or(rest.len(), |(at, _)| at);
			// A space right past the row ends it there.
			let at = if rest[cut..].starts_with(' ') {
				cut + 1
			} else {
				rest[..cut]
					.rfind(' ')
					.filter(|&space| space > 0)
					.map_or(cut, |space| space + 1)
			};
			out.push(rest[..at].trim_end().to_owned());
			rest = &rest[at..];
		}
		out.push(rest.to_owned());
	}
	out
}

#[cfg(test)]
mod tests {
	use stencil_diff::layout::{Expand, wrap};
	use stencil_git::model::{DiffRequest, Hunk, Line, Scope};

	use super::*;

	/// A line numbered `no` reading `text`.
	fn line(no: u32, text: &str) -> Line {
		Line { no, text: text.to_owned(), mark: None, raw: None }
	}

	/// A doc with one hunk: context, a replacement, a pure deletion, a pure
	/// addition, context.
	fn doc() -> DiffDoc {
		let row = |kind, old, new| DiffRow { kind, old, new };
		DiffDoc {
			request:   DiffRequest {
				path:       "a.rs".into(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			old_label: "index".into(),
			new_label: "worktree".into(),
			rows:      vec![
				row(RowKind::Hunk, None, None),
				row(RowKind::Context, Some(line(1, "a")), Some(line(1, "a"))),
				row(RowKind::Changed, Some(line(2, "b")), Some(line(2, "B"))),
				row(RowKind::Deleted, Some(line(3, "c")), None),
				row(RowKind::Added, None, Some(line(3, "d"))),
				row(RowKind::Context, Some(line(4, "e")), Some(line(4, "e"))),
			],
			hunks:     vec![Hunk {
				row:       0,
				header:    "@@ -1,4 +1,4 @@".into(),
				old_start: 1,
				old_lines: 4,
				new_start: 1,
				new_lines: 4,
			}],
			binary:    false,
			adds:      2,
			dels:      2,
			patchable: true,
			assets:    None,
		}
	}

	#[test]
	fn wrapping_repeats_rows_per_segment_and_keeps_seeks() {
		let base = unified(&doc());
		// The removed half of row 2 wraps to three rows at 8 columns; every
		// other line fits in one.
		let rows = |v: Vis| {
			if v == (Vis::Line { row: 2, side: Side::Old }) {
				3
			} else {
				1
			}
		};
		let (layout, seg) = wrap(&base, rows);
		assert_eq!(layout.len(), base.len() + 2);
		assert_eq!(seg, [0, 0, 0, 1, 2, 0, 0, 0, 0]);
		assert_eq!(layout.first, vec![0, 1, 2, 5, 7, 8]);
		// Breaks after a blank, never inside a word; a word wider than the
		// row breaks at the cell. Continuations hang two cells in, but never
		// leave fewer than the code view's 12 cells of text.
		assert_eq!(segment("alpha beta gamma", 12, 0), (0..11, 0));
		assert_eq!(segment("alpha beta gamma", 12, 1), (11..16, 0));
		assert_eq!(segment("alpha beta gamma delta", 16, 1), (17..22, 2));
		assert_eq!(wrap_rows("alpha beta gamma", 12), 2);
		assert_eq!(segment("abcdefghijkl", 8, 1).0, 8..12);
		assert_eq!(segment("short", 8, 1), (5..5, 0));
	}

	/// A doc of `hunks` hunks, each `(old_start, old_lines, new_start,
	/// new_lines)`: a header row and one row per line, its context and
	/// changes not modeled.
	fn hunked(hunks: &[(u32, u32, u32, u32)]) -> DiffDoc {
		let mut d = doc();
		d.rows.clear();
		d.hunks.clear();
		for &(old_start, old_lines, new_start, new_lines) in hunks {
			d.hunks.push(Hunk {
				row: d.rows.len(),
				header: format!("@@ -{old_start},{old_lines} +{new_start},{new_lines} @@"),
				old_start,
				old_lines,
				new_start,
				new_lines,
			});
			d.rows
				.push(DiffRow { kind: RowKind::Hunk, old: None, new: None });
			for i in 0..old_lines.max(new_lines) {
				let old = (i < old_lines).then(|| line(old_start + i, "o"));
				let new = (i < new_lines).then(|| line(new_start + i, "n"));
				d.rows.push(DiffRow { kind: RowKind::Changed, old, new });
			}
		}
		d
	}

	/// The old side reads back from the new one through hunks that replace,
	/// only remove and only add lines, and what their headers tell of the
	/// lines between them is what the whole sides say.
	#[test]
	fn the_old_side_reads_back_from_the_new_one() {
		let patch = "--- a/f\n+++ b/f\n@@ -2,2 +2,1 @@\n b\n-c\n@@ -5,0 +5,2 @@\n+x\n+y\n";
		let mut d = doc();
		let parsed = stencil_git::diff::parse(patch.as_bytes());
		(d.rows, d.hunks) = stencil_git::diff::align(&parsed.hunks, stencil_git::Encoding::Utf8);
		let side = |text: &str| text.chars().map(String::from).collect::<Vec<_>>();
		let (old, new) = (side("abcdef"), side("abdexyf"));
		assert_eq!(old_side(&d, &new).as_ref(), Some(&old));
		assert_eq!(old_side(&d, &new[..1]), None, "a side too short for the diff");
		let between = regions_between(&d);
		assert_eq!(between, [Region { hunk: 0, old: 1, new: 1, len: 1 }, Region {
			hunk: 1,
			old:  4,
			new:  3,
			len:  2,
		}]);
		let whole = regions(&d, 6, 7);
		assert_eq!(whole[..2], between);
		assert_eq!(whole[2..], [Region { hunk: 2, old: 6, new: 7, len: 1 }]);
	}

	#[test]
	fn changed_code_is_found_near_what_is_left_of_it() {
		let text = [
			"fn a() {",
			"\tinit();",
			"}",
			"static PACKAGES: LazyLock<Mutex<Packages>> = LazyLock::new(Mutex::default);",
			"fn b() {",
			"\tinit();",
			"}",
		];
		let known: BTreeMap<u32, &str> = (10..).zip(text).collect();
		let find = |code: &[&str], was| {
			let code: Vec<String> = code.iter().map(|&l| l.to_owned()).collect();
			relocate(&known, &code, was)
		};
		// Moved: the same line, told from its twin by what is above it, else
		// by distance.
		assert_eq!(find(&["fn b() {", "\tinit();"], 11), Some(15));
		assert_eq!(find(&["\tinit();"], 40), Some(15));
		assert_eq!(find(&["\tinit();"], 2), Some(11));
		// Rewritten in place.
		let was =
			"static PACKAGES: LazyLock<Mutex<HashMap<String, Icon>>> = LazyLock::new(Mutex::default);";
		assert_eq!(find(&["/// Icons.", was], 90), Some(13));
		// Gone: the nearest line above it that is left.
		assert_eq!(find(&["fn b() {", "\tcheck_everything_twice();"], 90), Some(14));
		// A lone brace is no evidence, one under the same line is.
		assert_eq!(find(&["\tnothing_like_it();", "}"], 12), None);
		assert_eq!(find(&["\tinit();", "}"], 16), Some(16));
		assert_eq!(find(&[], 12), None);
	}

	#[test]
	fn regions_cover_the_lines_between_and_around_hunks() {
		// 40 lines; old 10–12 became new 10–13, old 30–31 new 31–32.
		let d = hunked(&[(10, 3, 10, 4), (30, 2, 31, 2)]);
		assert_eq!(regions(&d, 40, 41), vec![
			Region { hunk: 0, old: 1, new: 1, len: 9 },
			Region { hunk: 1, old: 13, new: 14, len: 17 },
			Region { hunk: 2, old: 32, new: 33, len: 9 },
		]);
		// Adjacent hunks and hunks at either end of the file leave nothing.
		let d = hunked(&[(1, 2, 1, 2), (3, 1, 3, 1)]);
		assert_eq!(regions(&d, 3, 3), vec![]);
		// A pure addition after old line 5 and a pure deletion of the last line.
		let d = hunked(&[(5, 0, 6, 2), (9, 1, 10, 0)]);
		assert_eq!(regions(&d, 9, 10), vec![Region { hunk: 0, old: 1, new: 1, len: 5 }, Region {
			hunk: 1,
			old:  6,
			new:  8,
			len:  3,
		},]);
	}

	#[test]
	fn folded_regions_become_gaps_around_revealed_context() {
		let d = hunked(&[(10, 1, 10, 1), (60, 1, 60, 1)]);
		let r = regions(&d, 65, 65);
		let base = unified(&d);
		let gap = |new: u32, len: u32, above, below| Vis::Gap { old: new, new, len, above, below };
		let mut reveal = Reveal::default();
		let all = unfold(&d, &base, &r, &reveal);
		assert_eq!(all.vis, vec![
			gap(1, 9, false, true),
			Vis::Hunk { row: 0, hunk: 0 },
			Vis::Line { row: 1, side: Side::Old },
			Vis::Line { row: 1, side: Side::New },
			gap(11, 49, true, true),
			Vis::Hunk { row: 2, hunk: 1 },
			Vis::Line { row: 3, side: Side::Old },
			Vis::Line { row: 3, side: Side::New },
			gap(61, 5, true, false),
		]);
		assert_eq!(all.first, vec![1, 2, 5, 6], "diff rows seek past the gaps");

		// Expanding the middle gap down then up leaves the run between.
		let middle = 11..60;
		assert!(reveal.expand(middle.clone(), Expand::Down));
		assert!(reveal.expand(reveal.hidden(middle.clone())[0].clone(), Expand::Up));
		assert_eq!(reveal.hidden(middle.clone()), vec![31..40]);
		let some = unfold(&d, &base, &r, &reveal);
		let ctx: Vec<u32> = some
			.vis
			.iter()
			.filter_map(|v| match v {
				Vis::Ctx { new, .. } => Some(*new),
				_ => None,
			})
			.collect();
		assert_eq!(ctx, (11..31).chain(40..60).collect::<Vec<_>>());
		assert!(some.vis.contains(&gap(31, 9, true, true)));
		// The rest of the run merges both reveals into one: no gap is left.
		assert!(reveal.expand(31..40, Expand::Up));
		assert!(reveal.hidden(11..60).is_empty());
		assert!(reveal.hidden(middle).is_empty());
		assert!(!reveal.add(12..20), "nothing new");
	}

	#[test]
	fn around_and_all_reveal_both_sides_of_a_hunk() {
		let d = hunked(&[(30, 1, 30, 1), (80, 1, 80, 1)]);
		let r = regions(&d, 100, 100);
		let mut reveal = Reveal::default();
		assert!(reveal.around(&r, 0));
		assert_eq!(reveal.hidden(1..80), vec![1..10, 30..31, 51..80]);
		assert!(reveal.around(&r, 0), "again: 20 more each way");
		assert_eq!(reveal.hidden(1..80), vec![30..31, 71..80]);
		assert!(reveal.hides(&r));
		reveal.all(&r);
		assert!(!reveal.hides(&r));
		assert_eq!(reveal.hidden(1..101), vec![30..31, 80..81]);
		// Around the last hunk: the tail region below it.
		let mut reveal = Reveal::default();
		assert!(reveal.around(&r, 1));
		assert_eq!(reveal.hidden(1..101), vec![1..60, 80..81]);
	}

	#[test]
	fn sides_agree_unless_a_line_differs() {
		let d = doc();
		let old = ["a", "b", "c", "e"];
		let new = ["a", "B", "d", "e"];
		assert!(agrees(&d, |i| old.get(i).copied(), |i| new.get(i).copied()));
		let filtered = ["a", "b", "x", "e"];
		assert!(!agrees(&d, |i| filtered.get(i).copied(), |i| new.get(i).copied()));
		// Context needs only one side (git prints one text ignoring whitespace).
		let spaced = ["  a", "b", "c", "e"];
		assert!(agrees(&d, |i| spaced.get(i).copied(), |i| new.get(i).copied()));
		assert!(!agrees(&d, |i| old.get(i).copied(), |_| None));
	}

	#[test]
	fn unified_lists_removed_lines_before_added_ones() {
		let layout = unified(&doc());
		let line = |row, side| Vis::Line { row, side };
		assert_eq!(layout.vis, vec![
			Vis::Hunk { row: 0, hunk: 0 },
			line(1, Side::Both),
			line(2, Side::Old),
			line(3, Side::Old),
			line(2, Side::New),
			line(4, Side::New),
			line(5, Side::Both),
		]);
		// A replacement starts at its removed half; a pure addition at its
		// added line.
		assert_eq!(layout.first, vec![0, 1, 2, 3, 5, 6]);
	}

	#[test]
	fn split_is_one_row_per_diff_row() {
		let layout = split(&doc());
		assert_eq!(layout.len(), 6);
		assert_eq!(layout.vis[0], Vis::Hunk { row: 0, hunk: 0 });
		assert_eq!(layout.at(4), 4);
		assert_eq!(layout.at(99), 5);
	}

	#[test]
	fn hunk_rows_stop_at_the_next_header() {
		let mut d = doc();
		d.rows
			.insert(3, DiffRow { kind: RowKind::Hunk, old: None, new: None });
		assert_eq!(hunk_rows(&d, 0), 1..3);
		assert_eq!(hunk_rows(&d, 3), 4..7);
	}

	#[test]
	fn copied_text_takes_the_side_that_has_the_line() {
		let d = doc();
		let texts: Vec<_> = d.rows.iter().map(row_text).collect();
		assert_eq!(texts, vec![None, Some("a"), Some("B"), Some("c"), Some("d"), Some("e")]);
	}

	#[test]
	fn find_is_case_insensitive_and_non_overlapping() {
		assert_eq!(find_ranges("Foo foo FOO", "foo"), vec![(0, 3), (4, 7), (8, 11)]);
		assert_eq!(find_ranges("aaaa", "aa"), vec![(0, 2), (2, 4)]);
		assert_eq!(find_ranges("ÉtÉ été", "été"), vec![(0, 5), (6, 11)]);
		assert!(find_ranges("abc", "").is_empty());
		assert!(find_ranges("ab", "abc").is_empty());
	}

	#[test]
	fn a_comment_goes_under_the_last_row_of_its_line_on_its_side() {
		let d = doc();
		let layout = unified(&d);
		let under = |side, end| {
			layout
				.vis
				.iter()
				.rposition(|&v| side_line(&d, v, side).is_some_and(|no| no <= end))
		};
		// New line 2 (the changed line's new half) comes after the removed
		// lines; old line 3 (removed) before the added ones.
		assert_eq!(under(reviews::Side::New, 2), Some(4));
		assert_eq!(under(reviews::Side::Old, 3), Some(3));
		assert_eq!(under(reviews::Side::New, 4), Some(6));
		assert!(on_lines(&d, layout.vis[5], reviews::Side::New, 2, 3));
		assert!(!on_lines(&d, layout.vis[5], reviews::Side::Old, 2, 3));
	}

	#[test]
	fn plugin_notes_follow_exact_sides_and_last_wraps_but_not_folded_gaps() {
		use reviews::Side::{New, Old};

		let d = doc();
		let layout = unified(&d);
		let anchors = [(Old, 2), (New, 2), (New, 5), (New, 6), (New, 99)];
		let (mut wrapped, _) = wrap(&layout, |vis| {
			if side_line(&d, vis, Old) == Some(2) {
				3
			} else {
				1
			}
		});
		wrapped
			.vis
			.push(Vis::Gap { old: 5, new: 5, len: 2, above: true, below: false });
		wrapped.vis.push(Vis::Ctx { old: 7, new: 6 });
		let [old, new] = note_anchors(&d, &wrapped, anchors.into_iter());
		assert_eq!(old[&2], Some(4));
		assert_eq!(new[&2], Some(6));
		assert_eq!(new[&5], None);
		assert_eq!(new[&6], Some(10));
		assert_eq!(new[&99], None);

		let [old, new] = note_anchors(&d, &split(&d), anchors.into_iter());
		assert_eq!(old[&2], Some(2));
		assert_eq!(new[&2], old[&2]);
	}

	#[test]
	fn comment_text_wraps_at_spaces_and_mid_word_only_when_it_must() {
		assert_eq!(wrap_note("one two three", 7), ["one two", "three"]);
		assert_eq!(wrap_note("abcdefghij", 4), ["abcd", "efgh", "ij"]);
		assert_eq!(wrap_note("a\n\nb\n", 10), ["a", "", "b"]);
	}
}
