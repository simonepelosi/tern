//! One file's diff, aligned for side-by-side display, and whole files at a
//! revision for the file view.
//!
//! Diffs come from `git diff` with every output-affecting user setting pinned
//! (no color, external drivers or textconv, `a/`/`b/` prefixes, three lines
//! of context), so the same bytes also feed line staging in
//! [`crate::lines`]. Untracked files diff against `/dev/null` through
//! `git diff --no-index`.

use std::borrow::Cow;

#[cfg(native)]
pub(crate) use exec::{
	EMPTY_TREE, diff_sides, first_parent, git_diff, is_binary, patch_under, unstaged_patch,
};
#[cfg(native)]
pub use exec::{bases, diff, file, whole, whole_sides};

use crate::{
	Encoding,
	model::{DiffRow, Hunk, Line, RowKind},
};

#[cfg(native)]
mod exec;
#[cfg(test)]
pub(crate) use exec::tests;

/// Tab stops of expanded text, in columns.
const TAB_WIDTH: usize = 4;

use stencil_diff::patch::{FilePatch, LineKind, PatchHunk, PatchLine};

/// A stretch of a hunk body: one context line, or a maximal run of changes
/// whose i-th removal pairs with its i-th addition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
	/// Index of a context line.
	Context(usize),
	/// Indices of a run's removed and added lines, each in order.
	Change {
		/// Removed lines.
		removed: Vec<usize>,
		/// Added lines.
		added:   Vec<usize>,
	},
}

/// Parses one file's raw-byte unified diff section.
pub fn parse(section: &[u8]) -> FilePatch<'_> {
	stencil_diff::patch::parse_patch_bytes(section)
		.into_iter()
		.next()
		.unwrap_or_default()
}

/// Splits `git diff` output into per-file sections at `diff ` lines.
pub fn sections(out: &[u8]) -> Vec<&[u8]> {
	let mut starts = Vec::new();
	let mut at = 0;
	for line in out.split_inclusive(|&byte| byte == b'\n') {
		if line.starts_with(b"diff ") {
			starts.push(at);
		}
		at += line.len();
	}
	if starts.first() != Some(&0) {
		starts.insert(0, 0);
	}
	let mut sections: Vec<&[u8]> = starts
		.iter()
		.zip(starts.iter().skip(1).chain([&out.len()]))
		.map(|(&start, &end)| &out[start..end])
		.collect();
	sections.retain(|section| !section.is_empty());
	sections
}

/// The section of `path` among `sections` (the one whose `diff --git`
/// line ends in `b/<path>`), else the last one; empty when there is none.
pub fn pick<'a>(sections: &[&'a [u8]], path: &str) -> &'a [u8] {
	let plain = format!("b/{path}");
	let quoted = format!("b/{path}\"");
	let first_line = |section: &[u8]| {
		section
			.split(|&byte| byte == b'\n')
			.next()
			.unwrap_or_default()
			.to_vec()
	};
	sections
		.iter()
		.find(|section| {
			let line = first_line(section);
			line.ends_with(plain.as_bytes()) || line.ends_with(quoted.as_bytes())
		})
		.or_else(|| sections.last())
		.copied()
		.unwrap_or_default()
}

/// Groups a hunk body into context lines and change runs.
pub fn blocks(lines: &[PatchLine<'_>]) -> Vec<Block> {
	let mut blocks = Vec::new();
	for (index, line) in lines.iter().enumerate() {
		match (line.kind, blocks.last_mut()) {
			(LineKind::Context, _) => blocks.push(Block::Context(index)),
			(LineKind::Removed, Some(Block::Change { removed, .. })) => removed.push(index),
			(LineKind::Added, Some(Block::Change { added, .. })) => added.push(index),
			(LineKind::Removed, _) => {
				blocks.push(Block::Change { removed: vec![index], added: Vec::new() });
			},
			(LineKind::Added, _) => {
				blocks.push(Block::Change { removed: Vec::new(), added: vec![index] });
			},
		}
	}
	blocks
}

/// Aligned rows and the hunk index of parsed `hunks`.
///
/// Each hunk gets a `Hunk` row, then context rows and each change run as
/// `Changed` pairs followed by the leftover `Deleted` or `Added` rows. Text
/// is decoded with `encoding`, stripped of a trailing CR and tab-expanded;
/// `Changed` rows carry intraline marks.
pub fn align(hunks: &[PatchHunk<'_>], encoding: Encoding) -> (Vec<DiffRow>, Vec<Hunk>) {
	let mut rows = Vec::new();
	let mut index = Vec::with_capacity(hunks.len());
	for hunk in hunks {
		index.push(Hunk {
			row:       rows.len(),
			header:    encoding.decode(hunk.header),
			old_start: hunk.old_start,
			old_lines: hunk.old_lines,
			new_start: hunk.new_start,
			new_lines: hunk.new_lines,
		});
		rows.push(DiffRow { kind: RowKind::Hunk, old: None, new: None });
		for block in blocks(&hunk.lines) {
			match block {
				Block::Context(at) => {
					let line = &hunk.lines[at];
					let (text, raw) = texts(line.text, encoding);
					rows.push(DiffRow {
						kind: RowKind::Context,
						old:  line.old.map(|no| Line {
							no,
							text: text.clone(),
							mark: None,
							raw: raw.clone(),
						}),
						new:  line.new.map(|no| Line { no, text, mark: None, raw }),
					});
				},
				Block::Change { removed, added } => {
					for pair in 0..removed.len().max(added.len()) {
						let old = removed.get(pair).map(|&at| &hunk.lines[at]);
						let new = added.get(pair).map(|&at| &hunk.lines[at]);
						rows.push(change_row(old, new, encoding));
					}
				},
			}
		}
	}
	(rows, index)
}

/// The row of one removed/added pair (either may be missing).
fn change_row(
	old: Option<&PatchLine<'_>>,
	new: Option<&PatchLine<'_>>,
	encoding: Encoding,
) -> DiffRow {
	let old_text = old.map(|line| texts(line.text, encoding));
	let new_text = new.map(|line| texts(line.text, encoding));
	let (old_mark, new_mark) = match (&old_text, &new_text) {
		(Some((old, _)), Some((new, _))) => intraline(old, new),
		_ => (None, None),
	};
	let kind = match (old, new) {
		(Some(_), Some(_)) => RowKind::Changed,
		(Some(_), None) => RowKind::Deleted,
		_ => RowKind::Added,
	};
	DiffRow {
		kind,
		old: old
			.and_then(|line| line.old)
			.zip(old_text)
			.map(|(no, (text, raw))| Line { no, text, mark: old_mark, raw }),
		new: new
			.and_then(|line| line.new)
			.zip(new_text)
			.map(|(no, (text, raw))| Line { no, text, mark: new_mark, raw }),
	}
}

/// Diff-line bytes as [`display`] text, with the decoded text itself (tabs
/// kept, [`Line::raw`]) when expanding its tabs changed it.
fn texts(bytes: &[u8], encoding: Encoding) -> (String, Option<Box<str>>) {
	let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
	let decoded = encoding.decode(bytes);
	if decoded.contains('\t') {
		(expand_tabs(&decoded).into_owned(), Some(decoded.into_boxed_str()))
	} else {
		(decoded, None)
	}
}

/// Diff-line bytes as display text: one trailing CR dropped, decoded,
/// tabs expanded.
#[cfg(native)]
pub(crate) fn display(bytes: &[u8], encoding: Encoding) -> String {
	let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
	expand_tabs(&encoding.decode(bytes)).into_owned()
}

/// The intraline marks of a paired line: old and new changed byte ranges.
pub type Marks = (Option<(usize, usize)>, Option<(usize, usize)>);

/// The differing middles of two paired lines after their common prefix and
/// suffix.
///
/// Ranges are bytes on char boundaries. A side whose middle is empty gets
/// `None`; so do both when the lines are equal or either is empty (the
/// whole line changed, nothing to single out).
pub fn intraline(old: &str, new: &str) -> Marks {
	if old.is_empty() || new.is_empty() || old == new {
		return (None, None);
	}
	let prefix: usize = old
		.chars()
		.zip(new.chars())
		.take_while(|(left, right)| left == right)
		.map(|(ch, _)| ch.len_utf8())
		.sum();
	let suffix: usize = old[prefix..]
		.chars()
		.rev()
		.zip(new[prefix..].chars().rev())
		.take_while(|(left, right)| left == right)
		.map(|(ch, _)| ch.len_utf8())
		.sum();
	let mark = |text: &str| {
		let end = text.len() - suffix;
		(end > prefix).then_some((prefix, end))
	};
	(mark(old), mark(new))
}

/// `text` with each tab replaced by spaces up to the next 4-column stop
/// (columns count chars); borrowed when there is no tab.
pub fn expand_tabs(text: &str) -> Cow<'_, str> {
	if !text.contains('\t') {
		return Cow::Borrowed(text);
	}
	let mut out = String::with_capacity(text.len() + TAB_WIDTH * 2);
	let mut column = 0;
	for ch in text.chars() {
		if ch == '\t' {
			let pad = TAB_WIDTH - column % TAB_WIDTH;
			out.extend(std::iter::repeat_n(' ', pad));
			column += pad;
		} else {
			out.push(ch);
			column += 1;
		}
	}
	Cow::Owned(out)
}

/// Decodes a file's `bytes` for the code view.
///
/// UTF-8 (a byte order mark names UTF-16; invalid UTF-8 falls back to
/// Windows-1252), or Latin-1 as Windows-1252 when that is the repository's
/// encoding. Returns the text, how it is stored and whether bytes were
/// replaced.
pub fn decode(
	bytes: &[u8],
	encoding: Encoding,
) -> (stencil_textbuf::Rope, stencil_textbuf::encoding::Meta, bool) {
	use stencil_textbuf::encoding;
	let decoded = match encoding {
		Encoding::Utf8 => encoding::decode(bytes),
		Encoding::Latin1 => encoding::decode_as(bytes, encoding::WINDOWS_1252),
	};
	(decoded.rope, decoded.meta, decoded.lossy)
}
