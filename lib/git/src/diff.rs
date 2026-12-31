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
pub use exec::{bases, diff, file, whole, whole_sides};
#[cfg(native)]
pub(crate) use exec::{diff_sides, first_parent, git_diff, is_binary, patch_under, unstaged_patch};

/// The empty tree: the base of a root commit.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

use crate::{
	Encoding,
	model::{DiffRow, Hunk, Line, ModeChange, RowKind, SubmoduleDiff},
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
	let mut scratch = IntralineScratch::default();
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
							marks: Vec::new(),
							raw: raw.clone(),
						}),
						new:  line
							.new
							.map(|no| Line { no, text, mark: None, marks: Vec::new(), raw }),
					});
				},
				Block::Change { removed, added } => {
					for pair in 0..removed.len().max(added.len()) {
						let old = removed.get(pair).map(|&at| &hunk.lines[at]);
						let new = added.get(pair).map(|&at| &hunk.lines[at]);
						rows.push(change_row(old, new, encoding, &mut scratch));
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
	scratch: &mut IntralineScratch,
) -> DiffRow {
	let old_text = old.map(|line| texts(line.text, encoding));
	let new_text = new.map(|line| texts(line.text, encoding));
	let (old_marks, new_marks) = match (&old_text, &new_text) {
		(Some((old, _)), Some((new, _))) => intraline_tokens_with_scratch(old, new, scratch),
		_ => (Vec::new(), Vec::new()),
	};
	let old_mark = bounding_span(&old_marks);
	let new_mark = bounding_span(&new_marks);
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
			.map(|(no, (text, raw))| Line { no, text, mark: old_mark, marks: old_marks, raw }),
		new: new
			.and_then(|line| line.new)
			.zip(new_text)
			.map(|(no, (text, raw))| Line { no, text, mark: new_mark, marks: new_marks, raw }),
	}
}

/// Bounding `(start, end)` span covering `ranges`, or `None` when empty.
fn bounding_span(ranges: &[(usize, usize)]) -> Option<(usize, usize)> {
	let first = ranges.first()?;
	let last = ranges.last()?;
	(last.1 > first.0).then_some((first.0, last.1))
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

/// Reusable scratch buffers for [`intraline_tokens_with_scratch`], eliminating
/// per-row token, hash, and DP table allocations across [`align`].
#[derive(Default)]
struct IntralineScratch {
	ot: Vec<(usize, usize)>,
	nt: Vec<(usize, usize)>,
	oh: Vec<u64>,
	nh: Vec<u64>,
	dp: Vec<u16>,
}

/// Maximum DP cell budget for token-level LCS (`u16` table: <= 32 KiB).
const INTRALINE_DP_MAX_CELLS: usize = 16_384;

/// Byte-range highlight spans `(start, end)` for one side of an intraline diff.
pub type IntralineMarks = Vec<(usize, usize)>;

/// Token/word-level intraline diff between two paired lines.
///
/// Splits both lines into word, whitespace, and punctuation tokens, trims
/// common leading and trailing tokens, and runs LCS over the remaining middle
/// so unchanged tokens between multiple edits stay unmarked. Falls back to
/// [`intraline`] when the differing middle is very large.
pub fn intraline_tokens(old: &str, new: &str) -> (IntralineMarks, IntralineMarks) {
	let mut scratch = IntralineScratch::default();
	intraline_tokens_with_scratch(old, new, &mut scratch)
}

/// Token/word-level intraline diff reusing `scratch` across rows.
fn intraline_tokens_with_scratch(
	old: &str,
	new: &str,
	scratch: &mut IntralineScratch,
) -> (IntralineMarks, IntralineMarks) {
	if old.is_empty() || new.is_empty() || old == new {
		return (Vec::new(), Vec::new());
	}
	tokenize_intraline_into(old, &mut scratch.ot);
	tokenize_intraline_into(new, &mut scratch.nt);
	let ot = &scratch.ot;
	let nt = &scratch.nt;
	let mut prefix = 0;
	while prefix < ot.len()
		&& prefix < nt.len()
		&& old[ot[prefix].0..ot[prefix].1] == new[nt[prefix].0..nt[prefix].1]
	{
		prefix += 1;
	}
	let mut suffix = 0;
	while prefix + suffix < ot.len()
		&& prefix + suffix < nt.len()
		&& old[ot[ot.len() - 1 - suffix].0..ot[ot.len() - 1 - suffix].1]
			== new[nt[nt.len() - 1 - suffix].0..nt[nt.len() - 1 - suffix].1]
	{
		suffix += 1;
	}
	let om = &ot[prefix..ot.len() - suffix];
	let nm = &nt[prefix..nt.len() - suffix];
	if om.is_empty() && nm.is_empty() {
		return (Vec::new(), Vec::new());
	}
	if om.is_empty() {
		let mut new_marks = Vec::new();
		for &range in nm {
			push_merged(&mut new_marks, range);
		}
		return (Vec::new(), new_marks);
	}
	if nm.is_empty() {
		let mut old_marks = Vec::new();
		for &range in om {
			push_merged(&mut old_marks, range);
		}
		return (old_marks, Vec::new());
	}
	// Single replaced token: refine to char-level when the two tokens share
	// most of their text (e.g. `foo` -> `foO`, `café` -> `cafe`), otherwise
	// highlight the whole changed word/token.
	if om.len() == 1 && nm.len() == 1 {
		let (oa, oz) = om[0];
		let (na, nz) = nm[0];
		let os = &old[oa..oz];
		let ns = &new[na..nz];
		let (o_char, n_char) = intraline(os, ns);
		let shared_old = o_char.map_or(os.len(), |(a, z)| os.len() - (z - a));
		let shared_new = n_char.map_or(ns.len(), |(a, z)| ns.len() - (z - a));
		let max_len = os.len().max(ns.len());
		if shared_old.max(shared_new) * 2 >= max_len {
			let old_out = o_char.map_or_else(Vec::new, |(a, z)| vec![(oa + a, oa + z)]);
			let new_out = n_char.map_or_else(Vec::new, |(a, z)| vec![(na + a, na + z)]);
			return (old_out, new_out);
		}
		return (vec![(oa, oz)], vec![(na, nz)]);
	}
	let m = om.len();
	let n = nm.len();
	// Cap DP table size and skip highly asymmetric middles for long/minified
	// lines.
	if m.saturating_mul(n) > INTRALINE_DP_MAX_CELLS || m.max(n) > 4 * m.min(n) {
		let (o, n) = intraline(old, new);
		return (o.into_iter().collect(), n.into_iter().collect());
	}
	scratch.oh.clear();
	scratch.oh.extend(
		om.iter()
			.map(|&(a, z)| stencil_hash::stable_hash(&old.as_bytes()[a..z])),
	);
	scratch.nh.clear();
	scratch.nh.extend(
		nm.iter()
			.map(|&(a, z)| stencil_hash::stable_hash(&new.as_bytes()[a..z])),
	);
	let oh = &scratch.oh;
	let nh = &scratch.nh;
	let stride = n + 1;
	scratch.dp.clear();
	scratch.dp.resize((m + 1) * stride, 0);
	let dp = &mut scratch.dp;
	for i in (0..m).rev() {
		let o_hash = oh[i];
		let row = i * stride;
		let next_row = (i + 1) * stride;
		for j in (0..n).rev() {
			dp[row + j] = if o_hash == nh[j] {
				dp[next_row + j + 1] + 1
			} else {
				dp[next_row + j].max(dp[row + j + 1])
			};
		}
	}
	let mut old_marks = Vec::new();
	let mut new_marks = Vec::new();
	let (mut i, mut j) = (0, 0);
	while i < m && j < n {
		if oh[i] == nh[j] && old[om[i].0..om[i].1] == new[nm[j].0..nm[j].1] {
			i += 1;
			j += 1;
		} else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
			push_merged(&mut old_marks, om[i]);
			i += 1;
		} else {
			push_merged(&mut new_marks, nm[j]);
			j += 1;
		}
	}
	while i < m {
		push_merged(&mut old_marks, om[i]);
		i += 1;
	}
	while j < n {
		push_merged(&mut new_marks, nm[j]);
		j += 1;
	}
	(old_marks, new_marks)
}

/// Appends `range`, merging with the previous range when contiguous.
fn push_merged(out: &mut Vec<(usize, usize)>, range: (usize, usize)) {
	if range.0 >= range.1 {
		return;
	}
	if let Some(last) = out.last_mut()
		&& last.1 == range.0
	{
		last.1 = range.1;
	} else {
		out.push(range);
	}
}

/// Splits `text` into word, whitespace, and punctuation token byte ranges,
/// reusing `tokens`.
fn tokenize_intraline_into(text: &str, tokens: &mut Vec<(usize, usize)>) {
	tokens.clear();
	let mut chars = text.char_indices().peekable();
	while let Some((start, ch)) = chars.next() {
		let end = if ch.is_alphanumeric() || ch == '_' {
			let mut end = start + ch.len_utf8();
			while let Some(&(at, next)) = chars.peek() {
				if next.is_alphanumeric() || next == '_' {
					end = at + next.len_utf8();
					chars.next();
				} else {
					break;
				}
			}
			end
		} else if ch.is_whitespace() {
			let mut end = start + ch.len_utf8();
			while let Some(&(at, next)) = chars.peek() {
				if next.is_whitespace() {
					end = at + next.len_utf8();
					chars.next();
				} else {
					break;
				}
			}
			end
		} else {
			start + ch.len_utf8()
		};
		tokens.push((start, end));
	}
}

/// Parses `old mode <octal>` and `new mode <octal>` lines from a diff header.
pub fn parse_mode_change(header: &[&[u8]]) -> Option<ModeChange> {
	let mut old = None;
	let mut new = None;
	for &line in header {
		let line = line.strip_suffix(b"\r").unwrap_or(line);
		if let Some(rest) = line.strip_prefix(b"old mode ") {
			let mode = std::str::from_utf8(rest).ok()?.trim();
			if !mode.is_empty() {
				old = Some(mode.to_owned());
			}
		} else if let Some(rest) = line.strip_prefix(b"new mode ") {
			let mode = std::str::from_utf8(rest).ok()?.trim();
			if !mode.is_empty() {
				new = Some(mode.to_owned());
			}
		}
	}
	let (old, new) = (old?, new?);
	(old != new).then_some(ModeChange { old, new })
}

/// Detects a submodule gitlink diff (`Subproject commit <old>` → `<new>`)
/// from a patch's header lines and aligned rows.
pub fn parse_submodule_diff(header: &[&[u8]], rows: &[DiffRow]) -> Option<SubmoduleDiff> {
	let gitlink_header = header.iter().any(|&line| {
		let line = line.strip_suffix(b"\r").unwrap_or(line);
		line.ends_with(b" 160000")
			|| line.starts_with(b"old mode 160000")
			|| line.starts_with(b"new mode 160000")
			|| line.starts_with(b"new file mode 160000")
			|| line.starts_with(b"deleted file mode 160000")
	});
	let mut old = None;
	let mut new = None;
	let mut dirty = false;
	let mut any_non_hunk = false;
	let mut all_subproject = true;
	let parse_subproject = |text: &str| -> Option<(String, bool)> {
		let rest = text.strip_prefix("Subproject commit ")?.trim();
		let (oid, is_dirty) = match rest.strip_suffix("-dirty") {
			Some(oid) => (oid, true),
			None => (rest, false),
		};
		let valid = oid.len() >= 7 && oid.bytes().all(|b| b.is_ascii_hexdigit());
		valid.then(|| (oid.to_owned(), is_dirty))
	};
	for row in rows {
		if row.kind == RowKind::Hunk {
			continue;
		}
		any_non_hunk = true;
		if let Some(line) = &row.old {
			if let Some((oid, is_dirty)) = parse_subproject(&line.text) {
				old = Some(oid);
				dirty |= is_dirty;
			} else {
				all_subproject = false;
			}
		}
		if let Some(line) = &row.new {
			if let Some((oid, is_dirty)) = parse_subproject(&line.text) {
				new = Some(oid);
				dirty |= is_dirty;
			} else {
				all_subproject = false;
			}
		}
	}
	if any_non_hunk && all_subproject && (gitlink_header || old.is_some() || new.is_some()) {
		Some(SubmoduleDiff { old, new, dirty })
	} else {
		None
	}
}

/// Maximum compiled regex NFA size for find-in-diff queries (2 MiB).
const FIND_REGEX_SIZE_LIMIT: usize = 2 * 1024 * 1024;

/// Precompiled find-in-diff matcher reused across every row of a diff search
/// or paint pass.
#[derive(Clone, Debug)]
pub struct FindMatcher {
	re:   regex::Regex,
	word: bool,
}

impl FindMatcher {
	/// Compiles `query` with `case` (Match Case), `word` (Whole Word), and
	/// `regex` (Regular Expression). Returns `None` when `query` is empty,
	/// invalid, or exceeds [`FIND_REGEX_SIZE_LIMIT`].
	pub fn new(query: &str, case: bool, word: bool, regex: bool) -> Option<Self> {
		if query.is_empty() {
			return None;
		}
		let pattern = if regex {
			Cow::Borrowed(query)
		} else {
			Cow::Owned(regex::escape(query))
		};
		let re = regex::RegexBuilder::new(&pattern)
			.case_insensitive(!case)
			.size_limit(FIND_REGEX_SIZE_LIMIT)
			.build()
			.ok()?;
		Some(Self { re, word })
	}

	/// Whether `text` has at least one match.
	pub fn is_match(&self, text: &str) -> bool {
		if text.is_empty() {
			return false;
		}
		if !self.word {
			return self.re.is_match(text);
		}
		!self.find_ranges(text).is_empty()
	}

	/// Non-overlapping byte ranges matching in `text`.
	pub fn find_ranges(&self, text: &str) -> Vec<(usize, usize)> {
		if text.is_empty() {
			return Vec::new();
		}
		let is_boundary = |start: usize, end: usize| -> bool {
			if !self.word {
				return true;
			}
			let before = text[..start].chars().next_back();
			let first = text[start..end].chars().next();
			let last = text[start..end].chars().next_back();
			let after = text[end..].chars().next();
			let left_ok = !(before.is_some_and(stencil_textbuf::segment::is_word_char)
				&& first.is_some_and(stencil_textbuf::segment::is_word_char));
			let right_ok = !(last.is_some_and(stencil_textbuf::segment::is_word_char)
				&& after.is_some_and(stencil_textbuf::segment::is_word_char));
			left_ok && right_ok
		};
		let mut out = Vec::new();
		let mut at = 0;
		while at <= text.len() {
			let Some(m) = self.re.find_at(text, at) else {
				break;
			};
			let (start, end) = (m.start(), m.end());
			if start == end {
				let Some(ch) = text[start..].chars().next() else {
					break;
				};
				at = start + ch.len_utf8();
				continue;
			}
			if is_boundary(start, end) {
				out.push((start, end));
				at = end;
			} else {
				let Some(ch) = text[start..].chars().next() else {
					break;
				};
				at = start + ch.len_utf8();
			}
		}
		out
	}
}

/// Non-overlapping byte ranges matching `query` in `text`, respecting
/// `case` (Match Case), `word` (Whole Word), and `regex` (Regular Expression).
///
/// Invalid regex patterns return an empty `Vec`.
pub fn find_line_ranges(
	text: &str,
	query: &str,
	case: bool,
	word: bool,
	regex: bool,
) -> Vec<(usize, usize)> {
	FindMatcher::new(query, case, word, regex)
		.map_or_else(Vec::new, |matcher| matcher.find_ranges(text))
}

/// Decodes a file's `bytes` for the code view.
///
/// UTF-8 (a byte order mark names UTF-16; invalid UTF-8 falls back to
/// Windows-1252), or the explicit [`Encoding`] chosen for the repository or
/// file. Returns the text, how it is stored and whether bytes were replaced.
pub fn decode(
	bytes: &[u8],
	encoding: Encoding,
) -> (stencil_textbuf::Rope, stencil_textbuf::encoding::Meta, bool) {
	use stencil_textbuf::encoding;
	let decoded = match encoding {
		Encoding::Utf8 => encoding::decode(bytes),
		Encoding::Latin1 | Encoding::Windows1252 => {
			encoding::decode_as(bytes, encoding::WINDOWS_1252)
		},
		Encoding::Utf16Le => encoding::decode_as(bytes, encoding::UTF_16LE),
		Encoding::Utf16Be => encoding::decode_as(bytes, encoding::UTF_16BE),
	};
	(decoded.rope, decoded.meta, decoded.lossy)
}
