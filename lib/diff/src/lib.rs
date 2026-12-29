//! jsdiff-compatible diff primitives.
//!
//! The Myers O(ND) core and the line, word and structured-patch helpers
//! preserve jsdiff v9's default tie-breaking and change coalescing, so the
//! runs and hunks match what jsdiff produces for the same tokens. Line
//! helpers work on UTF-8 text and on raw bytes (text in a legacy encoding,
//! or not decoded yet) and UTF-16 code units. Word diffs classify one code
//! point at a time without requiring UTF-16 input to be well-formed.

/// Shared visual layouts for aligned diff rows.
pub mod layout;

/// Unified patch parsing, hunk headers and diffstat formatting.
pub mod patch;

#[cfg(test)]
mod patch_tests;

use std::{hash::Hash, ops::Range, rc::Rc};

use stencil_hash::HashMap;

/// A run of tokens sharing one edit classification, in forward order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
	/// Number of tokens in this run.
	pub count:   u32,
	/// True when this run exists only in the new input.
	pub added:   bool,
	/// True when this run exists only in the old input.
	pub removed: bool,
}

/// One link of a path's run chain, newest first.
struct Component {
	/// Tokens in the run.
	count:   usize,
	/// New input only.
	added:   bool,
	/// Old input only.
	removed: bool,
	/// The run before it.
	prev:    Option<Rc<Self>>,
}

// A long edit script must not recursively drop one stack frame per run.
impl Drop for Component {
	fn drop(&mut self) {
		let mut prev = self.prev.take();
		while let Some(mut component) = prev.and_then(Rc::into_inner) {
			prev = component.prev.take();
		}
	}
}

/// Frontier state for one diagonal: furthest old-position reached plus the
/// component chain that got there.
struct PathState {
	/// Last old-token index consumed (`-1` before the first).
	old_pos: isize,
	/// The newest run on this path.
	last:    Option<Rc<Component>>,
}

/// Extends `path` along its diagonal while tokens match, recording the
/// common run. Returns the new-token position (jsdiff `extractCommon`).
fn extract_common<T: PartialEq>(
	path: &mut PathState,
	new: &[T],
	old: &[T],
	diagonal: isize,
) -> isize {
	let new_len = new.len() as isize;
	let old_len = old.len() as isize;
	let mut old_pos = path.old_pos;
	let mut new_pos = old_pos - diagonal;
	let mut common = 0usize;
	while new_pos + 1 < new_len
		&& old_pos + 1 < old_len
		&& old[(old_pos + 1) as usize] == new[(new_pos + 1) as usize]
	{
		new_pos += 1;
		old_pos += 1;
		common += 1;
	}
	if common > 0 {
		path.last = Some(Rc::new(Component {
			count:   common,
			added:   false,
			removed: false,
			prev:    path.last.take(),
		}));
	}
	path.old_pos = old_pos;
	new_pos
}

/// Branches from `path` with one added or removed token (jsdiff
/// `addToPath`, which merges into the previous component when the edit kind
/// repeats).
fn add_to_path(path: &PathState, added: bool, removed: bool, old_pos_inc: isize) -> PathState {
	let last = match &path.last {
		Some(last) if last.added == added && last.removed == removed => {
			Component { count: last.count + 1, added, removed, prev: last.prev.clone() }
		},
		_ => Component { count: 1, added, removed, prev: path.last.clone() },
	};
	PathState { old_pos: path.old_pos + old_pos_inc, last: Some(Rc::new(last)) }
}

/// The winning component chain as forward-ordered runs.
fn build_runs(last: Option<Rc<Component>>) -> Vec<Run> {
	let mut runs = Vec::new();
	let mut cursor = last.as_deref();
	while let Some(component) = cursor {
		runs.push(Run {
			count:   component.count as u32,
			added:   component.added,
			removed: component.removed,
		});
		cursor = component.prev.as_deref();
	}
	runs.reverse();
	runs
}

/// Myers O(ND) diff over tokens compared for equality (interned ids, or
/// hashes).
///
/// Replicates jsdiff's default (non-`oneChangePerToken`, no timeout or
/// `maxEditLength`) execution path so the run structure is identical.
pub fn myers_diff<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Run> {
	myers_diff_bounded(old, new, usize::MAX).unwrap_or_default()
}

/// [`myers_diff`] returning `None` past `max_edit` insertions plus
/// deletions (jsdiff `maxEditLength`).
///
/// The work is O((N + M) · D), so a bound keeps two unrelated large inputs
/// from stalling the caller; the frontier is sized by the bound, not the
/// inputs.
pub fn myers_diff_bounded<T: PartialEq>(old: &[T], new: &[T], max_edit: usize) -> Option<Vec<Run>> {
	let _diff = tracing::trace_span!("diff", old_lines = old.len(), new_lines = new.len()).entered();
	let old_len = old.len() as isize;
	let new_len = new.len() as isize;
	let max_edit_len = old_len + new_len;
	let limit = max_edit_len.min(isize::try_from(max_edit).unwrap_or(isize::MAX));
	// Diagonals stay within ±`limit`, and each step reads its neighbors.
	let offset = limit + 1;
	let mut best: Vec<Option<PathState>> = Vec::new();
	best.resize_with((2 * limit + 3) as usize, || None);

	// Seed edit length 0: the content may start with common tokens.
	let mut seed = PathState { old_pos: -1, last: None };
	let seed_new_pos = extract_common(&mut seed, new, old, 0);
	if seed.old_pos + 1 >= old_len && seed_new_pos + 1 >= new_len {
		return Some(build_runs(seed.last));
	}
	best[offset as usize] = Some(seed);

	let mut min_diagonal = isize::MIN;
	let mut max_diagonal = isize::MAX;
	let mut edit_length: isize = 1;
	while edit_length <= limit {
		let mut diagonal = min_diagonal.max(-edit_length);
		while diagonal <= max_diagonal.min(edit_length) {
			let idx = (diagonal + offset) as usize;
			let remove_path = best[idx - 1].take();
			let add_path_old_pos = best[idx + 1].as_ref().map(|path| path.old_pos);
			let can_add = add_path_old_pos.is_some_and(|old_pos| {
				let add_new_pos = old_pos - diagonal;
				add_new_pos >= 0 && add_new_pos < new_len
			});
			let can_remove = remove_path
				.as_ref()
				.is_some_and(|path| path.old_pos + 1 < old_len);
			if !can_add && !can_remove {
				best[idx] = None;
				diagonal += 2;
				continue;
			}

			// Branch from the prior path whose old-text position is furthest
			// along, preferring the insertion path on ties (jsdiff order).
			let take_add = !can_remove
				|| (can_add
					&& remove_path.as_ref().is_some_and(|path| {
						add_path_old_pos.is_some_and(|add_old| path.old_pos < add_old)
					}));
			let mut base_path = match (take_add, &best[idx + 1], &remove_path) {
				(true, Some(add), _) => add_to_path(add, true, false, 0),
				(false, _, Some(remove)) => add_to_path(remove, false, true, 1),
				// `can_add` implies a live add path, `can_remove` a live
				// remove path.
				_ => unreachable!("Myers branch without a live path"),
			};
			let new_pos = extract_common(&mut base_path, new, old, diagonal);
			if base_path.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
				return Some(build_runs(base_path.last));
			}
			if base_path.old_pos + 1 >= old_len {
				max_diagonal = max_diagonal.min(diagonal - 1);
			}
			if new_pos + 1 >= new_len {
				min_diagonal = min_diagonal.max(diagonal + 1);
			}
			best[idx] = Some(base_path);
			diagonal += 2;
		}
		edit_length += 1;
	}
	None
}

/// Interns tokens as dense ids under exact equality.
pub fn intern<T: Eq + Hash>(old: &[T], new: &[T]) -> (Vec<u32>, Vec<u32>) {
	intern_keys(old.iter(), new.iter())
}

fn intern_keys<T: Eq + Hash>(
	old: impl ExactSizeIterator<Item = T>,
	new: impl ExactSizeIterator<Item = T>,
) -> (Vec<u32>, Vec<u32>) {
	let mut ids = HashMap::default();
	ids.reserve(old.len() + new.len());
	let mut assign = |token| {
		let next = ids.len() as u32;
		*ids.entry(token).or_insert(next)
	};
	(old.map(&mut assign).collect(), new.map(assign).collect())
}

/// A joined change value and its edit classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change<V> {
	/// Joined token value for this run.
	pub value:   V,
	/// Number of tokens in this run.
	pub count:   u32,
	/// True when this run exists only in the new input.
	pub added:   bool,
	/// True when this run exists only in the old input.
	pub removed: bool,
}

/// Maps runs back to values, taking common-run text from `new_tokens`.
pub fn build_changes<'a, T: ?Sized, V>(
	runs: &[Run],
	old_tokens: &[&'a T],
	new_tokens: &[&'a T],
	join: impl Fn(&[&'a T]) -> V,
) -> Vec<Change<V>> {
	let mut old_pos = 0usize;
	let mut new_pos = 0usize;
	runs
		.iter()
		.map(|run| {
			let count = run.count as usize;
			let value = if run.removed {
				let value = join(&old_tokens[old_pos..old_pos + count]);
				old_pos += count;
				value
			} else {
				let value = join(&new_tokens[new_pos..new_pos + count]);
				new_pos += count;
				if !run.added {
					old_pos += count;
				}
				value
			};
			Change { value, count: run.count, added: run.added, removed: run.removed }
		})
		.collect()
}

/// jsdiff line tokens of UTF-8 text: lines keeping their `\n`.
pub fn line_tokens(text: &str) -> Vec<&str> {
	xutf::lines_str(text, xutf::LineEnds::Lf)
		.map(|line| line.with_end())
		.collect()
}

/// jsdiff line tokens of raw bytes: lines keeping their `\n`.
pub fn line_tokens_bytes(text: &[u8]) -> Vec<&[u8]> {
	xutf::lines::<xutf::Utf8>(text, xutf::LineEnds::Lf)
		.map(|line| line.with_end())
		.collect()
}

/// jsdiff line tokens over UTF-16 code units, including unpaired surrogates.
pub fn line_tokens_utf16(text: &[u16]) -> Vec<&[u16]> {
	xutf::lines::<xutf::Utf16>(text, xutf::LineEnds::Lf)
		.map(|line| line.with_end())
		.collect()
}

/// Myers runs over already split line tokens, including owned comparison keys.
pub fn diff_line_tokens<T: Eq + Hash>(old: &[T], new: &[T]) -> Vec<Run> {
	diff_line_tokens_bounded(old, new, usize::MAX).expect("an unbounded diff always finishes")
}

/// Like [`diff_line_tokens`], but stop past `max_edit` insertions plus
/// deletions.
pub fn diff_line_tokens_bounded<T: Eq + Hash>(
	old: &[T],
	new: &[T],
	max_edit: usize,
) -> Option<Vec<Run>> {
	if old.len().abs_diff(new.len()) > max_edit {
		return None;
	}
	// Myers consumes the common prefix before branching. Trimming a suffix
	// could change which occurrence of a repeated line it keeps.
	let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
	let (old, new) = (&old[prefix..], &new[prefix..]);
	let mut runs = if old.is_empty() || new.is_empty() {
		let mut runs =
			Vec::with_capacity(usize::from(prefix != 0) + usize::from(old.len() != new.len()));
		if old.len() != new.len() {
			runs.push(Run {
				count:   (old.len() + new.len()) as u32,
				added:   old.is_empty(),
				removed: new.is_empty(),
			});
		}
		runs
	} else {
		let (old_ids, new_ids) = intern(old, new);
		myers_diff_bounded(&old_ids, &new_ids, max_edit)?
	};
	if prefix != 0 {
		runs.insert(0, Run { count: prefix as u32, added: false, removed: false });
	}
	Some(runs)
}

/// Myers runs of jsdiff line tokens.
pub fn line_runs(old: &str, new: &str) -> Vec<Run> {
	diff_line_tokens(&line_tokens(old), &line_tokens(new))
}

/// Myers runs of jsdiff line tokens over raw bytes, or `None` past
/// `max_edit` inserted plus removed lines (see [`myers_diff_bounded`]).
pub fn line_runs_bytes(old: &[u8], new: &[u8], max_edit: usize) -> Option<Vec<Run>> {
	diff_line_tokens_bounded(&line_tokens_bytes(old), &line_tokens_bytes(new), max_edit)
}

/// Concatenates string tokens.
fn concat(tokens: &[&str]) -> String {
	tokens.concat()
}

/// Line changes with jsdiff `diffLines` semantics.
pub fn line_changes(old: &str, new: &str) -> Vec<Change<String>> {
	let old_tokens = line_tokens(old);
	let new_tokens = line_tokens(new);
	let runs = diff_line_tokens(&old_tokens, &new_tokens);
	build_changes(&runs, &old_tokens, &new_tokens, concat)
}

/// One hunk of a unified diff; `L` is a formatted line or a borrowed
/// [`HunkLine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk<L = String> {
	/// 1-based first line of the hunk in the old text.
	pub old_start: u32,
	/// Number of old-text lines covered by the hunk.
	pub old_lines: u32,
	/// 1-based first line of the hunk in the new text.
	pub new_start: u32,
	/// Number of new-text lines covered by the hunk.
	pub new_lines: u32,
	/// Body lines without trailing newlines, including missing-newline markers.
	pub lines:     Vec<L>,
}

/// The unified-diff marker of a missing final newline.
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file";

/// Context lines jsdiff uses when none is given.
const DEFAULT_CONTEXT: usize = 4;

/// jsdiff-compatible unified hunks of two texts (`context` defaults to 4).
pub fn structured_patch_hunks(old: &str, new: &str, context: Option<u32>) -> Vec<Hunk> {
	let old_tokens = line_tokens(old);
	let new_tokens = line_tokens(new);
	let runs = diff_line_tokens(&old_tokens, &new_tokens);
	structured_patch_hunks_from_runs(context, &old_tokens, &new_tokens, &runs)
		.into_iter()
		.map(|hunk| Hunk {
			old_start: hunk.old_start,
			old_lines: hunk.old_lines,
			new_start: hunk.new_start,
			new_lines: hunk.new_lines,
			// Whole UTF-8 tokens behind an ASCII prefix, minus an ASCII `\n`:
			// still UTF-8.
			lines:     hunk
				.lines
				.into_iter()
				.map(String::from_utf8_lossy_owned)
				.collect(),
		})
		.collect()
}

/// A body line: `prefix` then `line`.
fn prefixed(prefix: u8, line: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(1 + line.len());
	out.push(prefix);
	out.extend_from_slice(line);
	out
}

/// jsdiff-compatible unified hunks from precomputed line runs over line
/// tokens (`&str` or `&[u8]` lines keeping their `\n`); body lines are raw
/// bytes.
pub fn structured_patch_hunks_from_runs<T: AsRef<[u8]> + ?Sized>(
	context: Option<u32>,
	old_tokens: &[&T],
	new_tokens: &[&T],
	runs: &[Run],
) -> Vec<Hunk<Vec<u8>>> {
	render_hunks(context, old_tokens, new_tokens, runs, |lines, marker, token| {
		let bytes = token.as_ref();
		if let Some(body) = bytes.strip_suffix(b"\n") {
			lines.push(prefixed(marker, body));
		} else {
			lines.push(prefixed(marker, bytes));
			lines.push(NO_NEWLINE.to_vec());
		}
	})
}

/// A line token whose final line feed can be removed without transcoding.
pub trait LineToken {
	/// The line body, or `None` when the token has no final line feed.
	fn strip_lf(&self) -> Option<&Self>;
}

impl LineToken for str {
	fn strip_lf(&self) -> Option<&Self> {
		self.strip_suffix('\n')
	}
}

impl LineToken for [u16] {
	fn strip_lf(&self) -> Option<&Self> {
		self.strip_suffix(&[u16::from(b'\n')])
	}
}

/// One borrowed row of a unified hunk, without its trailing line feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkLine<'a, T: ?Sized> {
	/// A line present in both texts.
	Context(&'a T),
	/// A line only in the old text.
	Removed(&'a T),
	/// A line only in the new text.
	Added(&'a T),
	/// Missing-newline marker for the preceding line.
	NoNewlineAtEof,
}

/// Unified hunks borrowing their rows from pre-split line tokens.
pub fn structured_patch_hunk_rows<'a, T: LineToken + ?Sized>(
	context: Option<u32>,
	old_tokens: &[&'a T],
	new_tokens: &[&'a T],
	runs: &[Run],
) -> Vec<Hunk<HunkLine<'a, T>>> {
	render_hunks(context, old_tokens, new_tokens, runs, |lines, marker, token| {
		let body = token.strip_lf();
		let text = body.unwrap_or(token);
		lines.push(match marker {
			b'+' => HunkLine::Added(text),
			b'-' => HunkLine::Removed(text),
			_ => HunkLine::Context(text),
		});
		if body.is_none() {
			lines.push(HunkLine::NoNewlineAtEof);
		}
	})
}

/// Group nearby edits and emit each row directly in the requested format.
fn render_hunks<'a, T: ?Sized, L>(
	context: Option<u32>,
	old: &[&'a T],
	new: &[&'a T],
	runs: &[Run],
	mut emit: impl FnMut(&mut Vec<L>, u8, &'a T),
) -> Vec<Hunk<L>> {
	let context = context.map_or(DEFAULT_CONTEXT, |value| value as usize);
	let mut hunks = Vec::new();
	let mut lines = Vec::new();
	let (mut old_pos, mut new_pos) = (0, 0);
	let mut start = None;
	let mut preceding = 0;
	// A zero-length common run flushes a final edit.
	let end = Run { count: 0, added: false, removed: false };
	for (i, run) in runs.iter().chain([&end]).enumerate() {
		let count = run.count as usize;
		if run.added || run.removed {
			if start.is_none() {
				let take = context.min(preceding);
				start = Some((old_pos - take, new_pos - take));
				for line in &new[new_pos - take..new_pos] {
					emit(&mut lines, b' ', line);
				}
			}
			let (marker, tokens, pos) = if run.added {
				(b'+', new, &mut new_pos)
			} else {
				(b'-', old, &mut old_pos)
			};
			for line in &tokens[*pos..*pos + count] {
				emit(&mut lines, marker, line);
			}
			*pos += count;
		} else {
			if let Some((old_start, new_start)) = start {
				let join = count <= context.saturating_mul(2) && i + 1 < runs.len();
				let take = if join { count } else { context.min(count) };
				for line in &new[new_pos..new_pos + take] {
					emit(&mut lines, b' ', line);
				}
				if !join {
					hunks.push(Hunk {
						old_start: (old_start + 1) as u32,
						old_lines: (old_pos - old_start + take) as u32,
						new_start: (new_start + 1) as u32,
						new_lines: (new_pos - new_start + take) as u32,
						lines:     std::mem::take(&mut lines),
					});
					start = None;
				}
			}
			preceding = count;
			old_pos += count;
			new_pos += count;
		}
	}
	hunks
}

// ------------------------------------------------------------- word diff

/// jsdiff's word characters (`extendedWordChars`).
pub const fn is_word_char(ch: char) -> bool {
	matches!(ch as u32,
		0x30..=0x39 // 0-9
		| 0x41..=0x5a // A-Z
		| 0x5f // _
		| 0x61..=0x7a // a-z
		| 0xad
		| 0xc0..=0xd6
		| 0xd8..=0xf6
		| 0xf8..=0x2c6
		| 0x2c8..=0x2d7
		| 0x2de..=0x2ff
		| 0x1e00..=0x1eff)
}

/// JavaScript's `\s` / `String.prototype.trim` whitespace set (`WhiteSpace`
/// + `LineTerminator` productions).
const fn is_js_whitespace(ch: char) -> bool {
	matches!(
		ch as u32,
		0x09 | 0x0a | 0x0b | 0x0c | 0x0d | 0x20 | 0xa0 | 0x1680 | 0x2000
			..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff
	)
}

/// Offsets are bytes for UTF-8 and code units for UTF-16. Only classification
/// decodes characters: equality and returned slices use the original units.
trait WordText: Eq + Hash + std::ops::Index<Range<usize>, Output = Self> {
	type Unit: Eq;
	fn units(&self) -> &[Self::Unit];
	fn characters(&self) -> impl Iterator<Item = (char, usize)>;
	fn whitespace_boundary(&self, index: usize) -> bool;
}

impl WordText for str {
	type Unit = u8;

	fn units(&self) -> &[u8] {
		self.as_bytes()
	}

	fn characters(&self) -> impl Iterator<Item = (char, usize)> {
		self.chars().map(|ch| (ch, ch.len_utf8()))
	}

	fn whitespace_boundary(&self, index: usize) -> bool {
		self.is_char_boundary(index)
	}
}

impl WordText for [u16] {
	type Unit = u16;

	fn units(&self) -> &[u16] {
		self
	}

	fn characters(&self) -> impl Iterator<Item = (char, usize)> {
		char::decode_utf16(self.iter().copied()).map(|result| {
			let ch = result.unwrap_or(char::REPLACEMENT_CHARACTER);
			(ch, ch.len_utf16())
		})
	}

	fn whitespace_boundary(&self, _: usize) -> bool {
		// All JS whitespace is in the BMP.
		true
	}
}

/// One range per word, whitespace run, or other single code point.
fn word_parts<T: WordText + ?Sized>(
	text: &T,
	is_word: fn(char) -> bool,
) -> impl Iterator<Item = (Range<usize>, bool)> {
	let mut chars = text.characters().peekable();
	let mut offset = 0;
	std::iter::from_fn(move || {
		let (ch, width) = chars.next()?;
		let start = offset;
		offset += width;
		let whitespace = is_js_whitespace(ch);
		if whitespace || is_word(ch) {
			let same = if whitespace {
				is_js_whitespace
			} else {
				is_word
			};
			while let Some((_, width)) = chars.next_if(|&(next, _)| same(next)) {
				offset += width;
			}
		}
		Some((start..offset, whitespace))
	})
}

/// Token keys exclude whitespace. The spaces between adjacent ranges belong
/// to both tokens until the patch boundaries are known.
fn word_keys<T: WordText + ?Sized>(text: &T, is_word: fn(char) -> bool) -> Vec<Range<usize>> {
	let mut keys: Vec<_> = word_parts(text, is_word)
		.filter_map(|(range, whitespace)| (!whitespace).then_some(range))
		.collect();
	if keys.is_empty() && !text.units().is_empty() {
		// A whitespace-only input is one token whose trimmed key is empty.
		keys.push(0..0);
	}
	keys
}

/// A run of adjoining word tokens, including overlapping boundary whitespace.
/// Trimming adjusts the output range; no token text has to be copied or joined.
struct WordSpan<'a, T: ?Sized> {
	text:     &'a T,
	range:    Range<usize>,
	leading:  &'a T,
	trailing: &'a T,
}

impl<'a, T: WordText + ?Sized> WordSpan<'a, T> {
	fn take(text: &'a T, keys: &[Range<usize>], pos: &mut usize, count: usize) -> Self {
		let start = pos.checked_sub(1).map_or(0, |prev| keys[prev].end);
		let leading = &text[start..keys[*pos].start];
		*pos += count;
		let end = keys.get(*pos).map_or(text.units().len(), |next| next.start);
		let trailing = &text[keys[*pos - 1].end..end];
		Self { text, range: start..end, leading, trailing }
	}
}

/// Matching UTF-8 prefixes or suffixes can end inside a multibyte space.
fn common_prefix<T: WordText + ?Sized>(a: &T, b: &T) -> usize {
	let mut n = a
		.units()
		.iter()
		.zip(b.units())
		.take_while(|(x, y)| x == y)
		.count();
	while !a.whitespace_boundary(n) {
		n -= 1;
	}
	n
}

fn common_suffix<T: WordText + ?Sized>(a: &T, b: &T) -> usize {
	let mut n = a
		.units()
		.iter()
		.rev()
		.zip(b.units().iter().rev())
		.take_while(|(x, y)| x == y)
		.count();
	while !a.whitespace_boundary(a.units().len() - n) {
		n -= 1;
	}
	n
}

/// Longest prefix of `b` that is also a suffix of `a`, via KMP. A matching
/// suffix starts with `b`'s first character and ends at `a`'s final boundary.
fn maximum_overlap<U: Eq>(a: &[U], b: &[U]) -> usize {
	let n = a.len().min(b.len());
	if n == 0 {
		return 0;
	}
	let mut failure = vec![0; n];
	let mut k = 0;
	for j in 1..n {
		while k > 0 && b[j] != b[k] {
			k = failure[k - 1];
		}
		k += usize::from(b[j] == b[k]);
		failure[j] = k;
	}
	k = 0;
	for unit in &a[a.len() - n..] {
		while k > 0 && *unit != b[k] {
			k = failure[k - 1];
		}
		k += usize::from(*unit == b[k]);
	}
	k
}

/// jsdiff `dedupeWhitespaceInChangeObjects`: assign shared whitespace to
/// exactly one side of each keep/delete/insert boundary.
fn dedupe_whitespace<T: WordText + ?Sized>(
	spans: &mut [WordSpan<'_, T>],
	before: Option<usize>,
	deletion: Option<usize>,
	insertion: Option<usize>,
	after: Option<usize>,
) {
	match (deletion, insertion) {
		(Some(del), Some(ins)) => {
			if let Some(start) = before {
				let prefix = spans[ins].leading;
				let common = common_prefix(spans[del].leading, prefix);
				spans[start].range.end -= prefix.units().len() - common;
				spans[del].range.start += common;
				spans[ins].range.start += common;
			}
			if let Some(end) = after {
				let suffix = spans[ins].trailing;
				let common = common_suffix(spans[del].trailing, suffix);
				spans[end].range.start += suffix.units().len() - common;
				spans[del].range.end -= common;
				spans[ins].range.end -= common;
			}
		},
		(None, Some(ins)) => {
			if before.is_some() {
				spans[ins].range.start += spans[ins].leading.units().len();
			}
			if let Some(end) = after {
				spans[end].range.start += spans[end].leading.units().len();
			}
		},
		(Some(del), None) => match (before, after) {
			(Some(start), Some(end)) => {
				let full = spans[end].leading;
				let prefix = common_prefix(full, spans[del].leading);
				let suffix = common_suffix(&full[prefix..full.units().len()], spans[del].trailing);
				spans[del].range.start += prefix;
				spans[del].range.end -= suffix;
				spans[end].range.start += full.units().len() - suffix;
				spans[start].range.end -= suffix;
			},
			(None, Some(end)) => {
				spans[del].range.end -=
					maximum_overlap(spans[del].trailing.units(), spans[end].leading.units());
			},
			(Some(start), None) => {
				spans[del].range.start +=
					maximum_overlap(spans[start].trailing.units(), spans[del].leading.units());
			},
			(None, None) => {},
		},
		(None, None) => {},
	}
}

fn word_changes_by<'a, T: WordText + ?Sized, V>(
	old: &'a T,
	new: &'a T,
	is_word: fn(char) -> bool,
	value: impl Fn(&'a T) -> V,
) -> Vec<Change<V>> {
	let old_keys = word_keys(old, is_word);
	let new_keys = word_keys(new, is_word);
	let (old_ids, new_ids) = intern_keys(
		old_keys.iter().map(|range| &old[range.clone()]),
		new_keys.iter().map(|range| &new[range.clone()]),
	);
	let runs = myers_diff(&old_ids, &new_ids);
	let mut spans = Vec::with_capacity(runs.len());
	let (mut old_pos, mut new_pos) = (0, 0);
	let (mut before, mut deletion, mut insertion) = (None, None, None);
	for (i, run) in runs.iter().enumerate() {
		let count = run.count as usize;
		if run.removed {
			spans.push(WordSpan::take(old, &old_keys, &mut old_pos, count));
			deletion = Some(i);
		} else {
			spans.push(WordSpan::take(new, &new_keys, &mut new_pos, count));
			if run.added {
				insertion = Some(i);
			} else {
				old_pos += count;
				dedupe_whitespace(&mut spans, before, deletion.take(), insertion.take(), Some(i));
				before = Some(i);
			}
		}
	}
	dedupe_whitespace(&mut spans, before, deletion, insertion, None);
	spans
		.into_iter()
		.zip(runs)
		.map(|(span, run)| Change {
			value:   value(&span.text[span.range]),
			count:   run.count,
			added:   run.added,
			removed: run.removed,
		})
		.collect()
}

/// Word changes with jsdiff `diffWords` semantics: tokens carry surrounding
/// whitespace, equality ignores it, and shared whitespace is deduplicated.
pub fn word_changes(old: &str, new: &str) -> Vec<Change<String>> {
	word_changes_by(old, new, is_word_char, str::to_owned)
}

/// Word changes over UTF-16 with a caller-provided word character class.
/// Unpaired surrogates classify as U+FFFD but compare and round-trip exactly.
pub fn word_changes_utf16(
	old: &[u16],
	new: &[u16],
	is_word: fn(char) -> bool,
) -> Vec<Change<Vec<u16>>> {
	word_changes_by(old, new, is_word, <[u16]>::to_vec)
}

/// Lines longer than this (bytes) get no [`emphasis`].
const EMPHASIS_MAX_BYTES: usize = 1000;

/// Word-level emphasis of removed line `old` paired with added line `new`,
/// for diff views marking changed words ([`word_changes`] underneath).
///
/// The changed byte ranges of each side, words trimmed (indentation never
/// marked) and adjacent ranges joined over whitespace; `None` when there is
/// nothing to show: identical words, a blank or too long line, or a rewrite
/// keeping under a third of the pair's word bytes (shared punctuation alone
/// pairs nothing; whole-line color says it better than marks everywhere).
pub fn emphasis(old: &str, new: &str) -> Option<[Vec<Range<usize>>; 2]> {
	if old.len() > EMPHASIS_MAX_BYTES
		|| new.len() > EMPHASIS_MAX_BYTES
		|| old.trim().is_empty()
		|| new.trim().is_empty()
	{
		return None;
	}
	let texts = [old, new];
	let mut ranges: [Vec<Range<usize>>; 2] = [Vec::new(), Vec::new()];
	let mut at = [0_usize; 2];
	for change in word_changes(old, new) {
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
			let text = texts[side];
			let found = text.get(at[side]..)?.find(word)? + at[side];
			let r = found..found + word.len();
			at[side] = r.end;
			if change.added || change.removed {
				let list = &mut ranges[side];
				match list.last_mut() {
					Some(last) if text[last.end..r.start].trim().is_empty() => last.end = r.end,
					_ => list.push(r),
				}
			}
		}
	}
	if ranges.iter().all(Vec::is_empty) {
		return None;
	}
	let [(old_words, old_kept), (new_words, new_kept)] =
		[0, 1].map(|side| word_bytes(texts[side], &ranges[side]));
	(3 * (old_kept + new_kept) >= old_words + new_words).then_some(ranges)
}

/// The bytes of `text` in words (alphanumerics and `_`), and how many of
/// them lie outside `marked` (sorted, disjoint byte ranges).
fn word_bytes(text: &str, marked: &[Range<usize>]) -> (usize, usize) {
	let mut marks = marked.iter().peekable();
	let (mut all, mut kept) = (0, 0);
	for (i, c) in text.char_indices() {
		if !(c.is_alphanumeric() || c == '_') {
			continue;
		}
		while marks.next_if(|m| m.end <= i).is_some() {}
		all += c.len_utf8();
		if marks.peek().is_none_or(|m| m.start > i) {
			kept += c.len_utf8();
		}
	}
	(all, kept)
}

/// The changed byte ranges of two versions of one line, word by word.
///
/// For intra-line highlights: both sides split into word runs, whitespace runs
/// and single other characters (jsdiff's `tokenizeIncludingWhitespace`),
/// diffed exactly, and each side's removed (old) or added (new) tokens
/// merged into ranges; changed tokens separated only by whitespace join
/// into one range. Ranges are on char boundaries, in order.
pub fn word_ranges(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
	/// Appends `range` to `out`, joining the previous range across a gap of
	/// whitespace in `text`.
	fn push(out: &mut Vec<Range<usize>>, text: &str, range: Range<usize>) {
		if let Some(last) = out.last_mut()
			&& text[last.end..range.start].chars().all(is_js_whitespace)
		{
			last.end = range.end;
			return;
		}
		out.push(range);
	}
	let old_parts: Vec<_> = word_parts(old, is_word_char)
		.map(|(range, _)| &old[range])
		.collect();
	let new_parts: Vec<_> = word_parts(new, is_word_char)
		.map(|(range, _)| &new[range])
		.collect();
	let (old_ids, new_ids) = intern(&old_parts, &new_parts);
	let runs = myers_diff(&old_ids, &new_ids);
	let (mut old_out, mut new_out) = (Vec::new(), Vec::new());
	let (mut o, mut n) = (0usize, 0usize);
	let (mut oi, mut ni) = (0usize, 0usize);
	let bytes = |parts: &[&str]| parts.iter().map(|p| p.len()).sum::<usize>();
	for run in runs {
		let count = run.count as usize;
		if run.removed {
			let len = bytes(&old_parts[oi..oi + count]);
			push(&mut old_out, old, o..o + len);
			o += len;
			oi += count;
		} else if run.added {
			let len = bytes(&new_parts[ni..ni + count]);
			push(&mut new_out, new, n..n + len);
			n += len;
			ni += count;
		} else {
			o += bytes(&old_parts[oi..oi + count]);
			n += bytes(&new_parts[ni..ni + count]);
			oi += count;
			ni += count;
		}
	}
	(old_out, new_out)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `(value, added, removed)` of each line change.
	fn lines(old: &str, new: &str) -> Vec<(String, bool, bool)> {
		line_changes(old, new)
			.into_iter()
			.map(|change| (change.value, change.added, change.removed))
			.collect()
	}

	/// `(value, added, removed)` of each word change.
	fn words(old: &str, new: &str) -> Vec<(String, bool, bool)> {
		word_changes(old, new)
			.into_iter()
			.map(|change| (change.value, change.added, change.removed))
			.collect()
	}

	#[test]
	fn line_tokens_keep_lf_terminators_and_raw_bytes() {
		assert!(line_tokens("").is_empty());
		assert_eq!(line_tokens("a\r\n\nb\r"), ["a\r\n", "\n", "b\r"]);
		assert_eq!(line_tokens_bytes(b"\xff\r\n\nb\r"), [&b"\xff\r\n"[..], &b"\n"[..], &b"b\r"[..]]);
	}

	#[test]
	fn line_tokens_accept_owned_normalized_keys() {
		use std::borrow::Cow;

		let old = [Cow::Owned("é".to_string()), Cow::Borrowed("old")];
		let new = [Cow::Borrowed("é"), Cow::Owned("new".to_string())];
		assert_eq!(diff_line_tokens(&old, &new), vec![
			Run { count: 1, added: false, removed: false },
			Run { count: 1, added: false, removed: true },
			Run { count: 1, added: true, removed: false },
		]);
	}

	#[test]
	fn line_runs_match_full_myers_across_prefix_boundaries() {
		let inputs: &[&[u32]] = &[&[], &[1], &[1, 1], &[1, 1, 2], &[1, 2, 1], &[2, 1, 1]];
		for &old in inputs {
			for &new in inputs {
				assert_eq!(diff_line_tokens(old, new), myers_diff(old, new), "{old:?} -> {new:?}");
			}
		}
	}

	#[test]
	fn line_diff_matches_the_first_of_two_repeated_trailing_lines() {
		assert_eq!(lines("head\nx\nx\n", "head\ny\nx\n"), vec![
			("head\n".into(), false, false),
			("y\n".into(), true, false),
			("x\n".into(), false, false),
			("x\n".into(), false, true),
		]);
	}

	#[test]
	fn myers_diff_coalesces_interleaved_insertions_and_deletions_across_diagonals() {
		let old = [1, 2, 3, 4, 5, 6, 7, 8];
		let new = [1, 9, 10, 4, 5, 11, 8];
		assert_eq!(myers_diff(&old, &new), vec![
			Run { count: 1, added: false, removed: false },
			Run { count: 2, added: false, removed: true },
			Run { count: 2, added: true, removed: false },
			Run { count: 2, added: false, removed: false },
			Run { count: 2, added: false, removed: true },
			Run { count: 1, added: true, removed: false },
			Run { count: 1, added: false, removed: false },
		]);
	}

	#[test]
	fn line_diff_replaces_middle_line() {
		assert_eq!(lines("a\nb\nc\n", "a\nx\nc\n"), vec![
			("a\n".into(), false, false),
			("b\n".into(), false, true),
			("x\n".into(), true, false),
			("c\n".into(), false, false),
		]);
	}

	#[test]
	fn line_diff_treats_missing_trailing_newline_as_distinct() {
		assert_eq!(lines("a\nb", "a\nb\n"), vec![
			("a\n".into(), false, false),
			("b".into(), false, true),
			("b\n".into(), true, false),
		]);
	}

	#[test]
	fn text_and_byte_line_runs_agree() {
		let (old, new) = ("a\nb\nc\nd\n", "a\nx\nc\ny\nd\n");
		assert_eq!(
			line_runs_bytes(old.as_bytes(), new.as_bytes(), usize::MAX),
			Some(line_runs(old, new))
		);
	}

	#[test]
	fn common_runs_take_values_from_new_tokens() {
		let old = String::from("same");
		let new = String::from("same");
		let old_tokens = [old.as_str()];
		let new_tokens = [new.as_str()];
		let changes = build_changes(
			&[Run { count: 1, added: false, removed: false }],
			&old_tokens,
			&new_tokens,
			|tokens| tokens[0].as_ptr(),
		);
		assert_eq!(changes[0].value, new.as_ptr());
		assert_ne!(changes[0].value, old.as_ptr());
		assert_eq!(line_changes(&old, &new)[0].value, new);
	}

	#[test]
	fn structured_patch_marks_missing_eof_newline() {
		let hunks = structured_patch_hunks("a\nb", "a\nc", Some(3));
		assert_eq!(hunks.len(), 1);
		assert_eq!(hunks[0].lines, vec![
			" a",
			"-b",
			"\\ No newline at end of file",
			"+c",
			"\\ No newline at end of file"
		]);
	}

	#[test]
	fn structured_patch_splits_distant_changes_and_joins_near_ones() {
		let text = |edit: &dyn Fn(u32) -> Option<&'static str>| -> String {
			(1..=30)
				.map(|i| edit(i).map_or_else(|| format!("{i}\n"), |s| format!("{s}\n")))
				.collect()
		};
		let old = text(&|_| None);
		let new = text(&|i| match i {
			3 => Some("three"),
			25 => Some("twenty-five"),
			_ => None,
		});
		let hunks = structured_patch_hunks(&old, &new, Some(3));
		assert_eq!(hunks.len(), 2);
		assert_eq!(
			(hunks[0].old_start, hunks[0].old_lines, hunks[0].new_start, hunks[0].new_lines),
			(1, 6, 1, 6)
		);
		assert_eq!(
			(hunks[1].old_start, hunks[1].old_lines, hunks[1].new_start, hunks[1].new_lines),
			(22, 7, 22, 7)
		);
		// Two changes six lines apart share one hunk with context 3.
		let near = text(&|i| match i {
			10 => Some("ten"),
			16 => Some("sixteen"),
			_ => None,
		});
		assert_eq!(structured_patch_hunks(&old, &near, Some(3)).len(), 1);
	}

	#[test]
	fn word_ranges_mark_changed_words_on_each_side() {
		let (old, new) = word_ranges("let total = price * 2;", "let total = cost * 3;");
		assert_eq!(old, [12..17, 20..21]);
		assert_eq!(new, [12..16, 19..20]);
		// Changed words separated by whitespace only form one range.
		let (old, new) = word_ranges("a b c", "a x y");
		assert_eq!((old.len(), new.len()), (1, 1));
		assert_eq!((old[0].clone(), new[0].clone()), (2..5, 2..5));
		assert_eq!(word_ranges("same", "same"), (vec![], vec![]));
	}

	#[test]
	fn emphasis_marks_changed_words_and_skips_rewrites() {
		let [old, new] = emphasis("return foo(a, b);", "return bar(a, b);").expect("a word changed");
		assert_eq!(&"return foo(a, b);"[old[0].clone()], "foo");
		assert_eq!(&"return bar(a, b);"[new[0].clone()], "bar");
		// A reindented line marks its changed word, never the indentation.
		let (o, n) = ("\tcall(a, b);", "\t\tcall(a, c);");
		let [old, new] = emphasis(o, n).expect("a word changed");
		assert_eq!((old.len(), &o[old[0].clone()]), (1, "b"));
		assert_eq!((new.len(), &n[new[0].clone()]), (1, "c"));
		assert_eq!(emphasis("alpha beta", "gamma delta"), None);
		assert_eq!(emphasis("\tui.reconcile(", "\t\tlet reload = Button::new();"), None);
		// Shared punctuation and one shared word do not make a pair.
		assert_eq!(
			emphasis(
				"std::iter::once((self.reload, loading, ())),",
				"IconButton::default().icon(Icon::Refresh).label(tr!(\"browser.reload\"))"
			),
			None
		);
		assert_eq!(emphasis("same", "same"), None);
	}

	#[test]
	fn word_diff_dedupes_boundary_whitespace() {
		assert_eq!(words("foo bar baz", "foo qux baz"), vec![
			("foo ".into(), false, false),
			("bar".into(), false, true),
			("qux".into(), true, false),
			(" baz".into(), false, false),
		]);
	}

	#[test]
	fn shared_whitespace_stops_at_character_boundaries() {
		assert_eq!(words("a\u{2001}old\u{2001}b", "a\u{2002}new\u{2002}b"), vec![
			("a".into(), false, false),
			("\u{2001}old\u{2001}".into(), false, true),
			("\u{2002}new\u{2002}".into(), true, false),
			("b".into(), false, false),
		]);
	}

	#[test]
	fn word_diff_ignores_whitespace_amounts_in_equality() {
		let changes = word_changes("a  b", "a b");
		assert!(
			changes
				.iter()
				.all(|change| !change.added && !change.removed)
		);
	}

	#[test]
	fn line_runs_preserve_empty_lines() {
		let runs = line_runs("a\n\nb", "a\n\nc");
		let shaped: Vec<(u32, bool, bool)> = runs
			.into_iter()
			.map(|run| (run.count, run.added, run.removed))
			.collect();
		assert_eq!(shaped, vec![(2, false, false), (1, false, true), (1, true, false)]);
	}

	#[test]
	fn multibyte_lines_diff_as_distinct_content() {
		assert_eq!(lines("a\u{e9}\n", "a\u{e8}\n"), vec![
			("a\u{e9}\n".into(), false, true),
			("a\u{e8}\n".into(), true, false),
		]);
	}

	#[test]
	fn word_scan_keeps_astral_symbol_as_one_token() {
		assert_eq!(words("a \u{1f680} b", "a \u{1f681} b"), vec![
			("a ".into(), false, false),
			("\u{1f680}".into(), false, true),
			("\u{1f681}".into(), true, false),
			(" b".into(), false, false),
		]);
	}

	#[test]
	fn bounded_myers_gives_up_past_the_edit_limit() {
		let side = |name: &str| -> String {
			(0..50).fold(String::new(), |mut out, i| {
				use std::fmt::Write as _;
				let _ = writeln!(out, "{name} {i}");
				out
			})
		};
		let (old, new) = (side("old"), side("new"));
		assert_eq!(line_runs_bytes(old.as_bytes(), new.as_bytes(), 99), None);
		let runs = line_runs_bytes(old.as_bytes(), new.as_bytes(), 100).unwrap();
		assert_eq!(runs.len(), 2);
		assert_eq!(runs.iter().map(|r| r.count).sum::<u32>(), 100);
	}
}
