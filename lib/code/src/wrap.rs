//! Soft wrap: how many visual rows each line takes ([`WrapMap`]) and where
//! a line's rows start ([`rows`]).
//!
//! [`WrapMap`] keeps one `u32` row count per line in chunks of about a
//! thousand lines, with a Fenwick tree over the chunk totals: row ↔ line
//! lookups and the total height are O(log n + chunk), a count change is
//! O(log n), and inserting or removing lines (an Enter, a paste) touches
//! one chunk and rebuilds the small tree — never an O(lines) pass on the
//! typing path. A bit per line records whether its count was measured at
//! the current width: unmeasured lines keep their last count as the
//! estimate (1 for lines never measured), the view measures what it shows
//! synchronously and a worker measures the rest, viewport outward, while the
//! scroll anchor keeps the viewport still as estimates are replaced.
//!
//! [`rows`] breaks a line greedily on the cell grid at the opportunities its
//! [`WrapMode`] allows (Scintilla's `SC_WRAP_*`: after whitespace, also
//! between word and punctuation characters, or at any character); a run
//! wider than the row breaks at the cell. [`WrapIndent`] sets where a
//! continuation starts, without changing the line's text or logical columns.
//!
//! The one monospace wrap of the app: the code view and the git diff
//! (the diff viewer's body) both break lines here.

use super::cells::{Clusters, advance, is_blank};

/// Where soft wrap may break a line (Scintilla's `SC_WRAP_*`, DB Browser for
/// SQLite's `editor/wrap_lines`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WrapMode {
	/// No soft wrap.
	#[default]
	Never,
	/// After whitespace and between word and punctuation characters
	/// (`SC_WRAP_WORD`).
	Word,
	/// At any character (`SC_WRAP_CHAR`).
	Character,
	/// Only after whitespace (`SC_WRAP_WHITESPACE`).
	Whitespace,
}

impl WrapMode {
	/// Whether lines wrap at all.
	pub const fn wraps(self) -> bool {
		!matches!(self, Self::Never)
	}
}

/// How continuation rows are indented on the display grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WrapIndent {
	/// Start at the text area's left edge.
	None,
	/// Match the line's leading whitespace, leaving room for text.
	Same,
	/// Add two cells to the line's indent, capped for narrow rows.
	#[default]
	Indent,
	/// Hang `key: value` continuations under the value when it fits.
	Hanging,
}

impl WrapIndent {
	fn columns(self, line: &str, width: u32, tab: u32) -> u32 {
		let mut limit = width.saturating_sub(MIN_TEXT);
		let extra = match self {
			Self::None => return 0,
			Self::Same => 0,
			Self::Indent | Self::Hanging => {
				if self == Self::Hanging
					&& let Some(col) = value_col(line, tab)
					&& col <= width / 2
				{
					return col;
				}
				limit = limit.min(width / 4);
				2
			},
		};

		let cap = limit.saturating_sub(extra);
		if cap == 0 {
			return limit;
		}
		let mut cols = 0;
		for (_, cluster) in Clusters::from(line, 0) {
			if !is_blank(cluster) {
				break;
			}
			cols += advance(cluster, cols, tab);
			if cols >= cap {
				return limit;
			}
		}
		cols + extra
	}
}

/// Whether a non-blank cluster is a word character (letters, digits, `_`,
/// anything non-ASCII) rather than punctuation.
fn is_word(cluster: &str) -> bool {
	cluster
		.chars()
		.next()
		.is_some_and(|c| c.is_alphanumeric() || c == '_' || !c.is_ascii())
}

/// The fewest cells a continuation row keeps for text: below that its
/// hanging indent goes (a narrow view breaks words otherwise).
const MIN_TEXT: u32 = 12;

/// Target lines per chunk; chunks split at twice and merge below half.
const CHUNK: usize = 1024;

/// One run of lines' row counts.
#[derive(Clone, Debug)]
struct Chunk {
	/// Rows per line.
	counts:   Vec<u32>,
	/// Measured-at-current-width bits, one per line.
	measured: Vec<u64>,
	/// Sum of `counts`.
	total:    u64,
}

impl Chunk {
	/// `n` unmeasured one-row lines.
	fn ones(n: usize) -> Self {
		Self { counts: vec![1; n], measured: vec![0; n.div_ceil(64)], total: n as u64 }
	}

	/// Whether line `i` is measured.
	fn is_measured(&self, i: usize) -> bool {
		self.measured[i / 64] >> (i % 64) & 1 == 1
	}

	/// Sets line `i`'s measured bit.
	fn set_measured(&mut self, i: usize, on: bool) {
		let bit = 1u64 << (i % 64);
		if on {
			self.measured[i / 64] |= bit;
		} else {
			self.measured[i / 64] &= !bit;
		}
	}

	/// Replaces lines `at..at + removed` with `inserted` unmeasured one-row
	/// lines, shifting the measured bits in place (no allocation beyond the
	/// chunk's own growth).
	fn splice(&mut self, at: usize, removed: usize, inserted: usize) {
		let old = self.counts.len();
		let removed_rows: u64 = self.counts[at..at + removed]
			.iter()
			.map(|&c| u64::from(c))
			.sum();
		self
			.counts
			.splice(at..at + removed, std::iter::repeat_n(1, inserted));
		let new = self.counts.len();
		self.measured.resize(new.max(old).div_ceil(64), 0);
		if inserted > removed {
			let shift = inserted - removed;
			for i in (at + removed..old).rev() {
				let on = self.is_measured(i);
				self.set_measured(i + shift, on);
			}
		} else if removed > inserted {
			let shift = removed - inserted;
			for i in at + removed..old {
				let on = self.is_measured(i);
				self.set_measured(i - shift, on);
			}
		}
		for i in at..at + inserted {
			self.set_measured(i, false);
		}
		self.measured.truncate(new.div_ceil(64));
		if let Some(last) = self.measured.last_mut()
			&& !new.is_multiple_of(64)
		{
			*last &= (1u64 << (new % 64)) - 1;
		}
		self.total = self.total - removed_rows + inserted as u64;
	}

	/// The chunk split at line `at`: `self` keeps the head.
	fn split_off(&mut self, at: usize) -> Self {
		let mut tail = Self::ones(0);
		for i in at..self.counts.len() {
			tail.push(self.counts[i], self.is_measured(i));
		}
		self.counts.truncate(at);
		self.measured.truncate(at.div_ceil(64));
		if let Some(last) = self.measured.last_mut()
			&& !at.is_multiple_of(64)
		{
			*last &= (1u64 << (at % 64)) - 1;
		}
		self.total -= tail.total;
		tail
	}

	/// Appends one line of `count` rows.
	fn push(&mut self, count: u32, measured: bool) {
		let i = self.counts.len();
		self.counts.push(count);
		if self.measured.len() < (i + 1).div_ceil(64) {
			self.measured.push(0);
		}
		self.set_measured(i, measured);
		self.total += u64::from(count);
	}

	/// Appends `other`.
	fn merge(&mut self, other: Self) {
		for (i, &count) in other.counts.iter().enumerate() {
			self.push(count, other.is_measured(i));
		}
	}
}

/// Visual rows per line (see the module docs).
#[derive(Clone, Debug)]
pub struct WrapMap {
	/// Line chunks in order.
	chunks: Vec<Chunk>,
	/// First line of each chunk.
	starts: Vec<usize>,
	/// Fenwick tree over chunk totals (1-based).
	tree:   Vec<u64>,
	/// Total lines.
	lines:  usize,
	/// Total rows.
	rows:   u64,
}

impl WrapMap {
	/// `lines` unmeasured one-row lines.
	pub fn new(lines: usize) -> Self {
		let mut chunks = Vec::with_capacity(lines.div_ceil(CHUNK).max(1));
		let mut left = lines;
		while left > 0 {
			let n = left.min(CHUNK);
			chunks.push(Chunk::ones(n));
			left -= n;
		}
		if chunks.is_empty() {
			chunks.push(Chunk::ones(0));
		}
		let mut map = Self { chunks, starts: Vec::new(), tree: Vec::new(), lines, rows: 0 };
		map.rebuild();
		map
	}

	/// Lines mapped.
	#[cfg(test)]
	pub const fn lines(&self) -> usize {
		self.lines
	}

	/// Total visual rows.
	pub const fn rows(&self) -> u64 {
		self.rows
	}

	/// Rows line `line` takes.
	pub fn count(&self, line: usize) -> u32 {
		let (c, i) = self.locate(line);
		self.chunks[c].counts[i]
	}

	/// Whether line `line` is measured at the current width.
	pub fn is_measured(&self, line: usize) -> bool {
		let (c, i) = self.locate(line);
		self.chunks[c].is_measured(i)
	}

	/// Sets line `line`'s measured row count; returns the change in total
	/// rows.
	pub fn set(&mut self, line: usize, count: u32) -> i64 {
		let (c, i) = self.locate(line);
		let chunk = &mut self.chunks[c];
		chunk.set_measured(i, true);
		let old = chunk.counts[i];
		if old == count {
			return 0;
		}
		chunk.counts[i] = count;
		let delta = i64::from(count) - i64::from(old);
		chunk.total = chunk.total.wrapping_add_signed(delta);
		self.rows = self.rows.wrapping_add_signed(delta);
		self.add(c, delta);
		delta
	}

	/// Rows before line `line` (the row index of its first row).
	pub fn row_of(&self, line: usize) -> u64 {
		let line = line.min(self.lines);
		if line == self.lines {
			return self.rows;
		}
		let (c, i) = self.locate(line);
		self.prefix(c)
			+ self.chunks[c].counts[..i]
				.iter()
				.map(|&n| u64::from(n))
				.sum::<u64>()
	}

	/// The line holding visual row `row` and the row's index within it;
	/// rows past the end clamp to the last line's last row.
	pub fn line_of(&self, row: u64) -> (usize, u32) {
		if self.lines == 0 {
			return (0, 0);
		}
		if row >= self.rows {
			let last = self.lines - 1;
			return (last, self.count(last).saturating_sub(1));
		}
		// Fenwick descent: the chunk whose rows contain `row`.
		let mut pos = 0;
		let mut left = row;
		let mut step = self.tree.len().next_power_of_two();
		while step > 0 {
			let next = pos + step;
			if next < self.tree.len() && self.tree[next] <= left {
				pos = next;
				left -= self.tree[next];
			}
			step >>= 1;
		}
		let c = pos.min(self.chunks.len() - 1);
		for (i, &n) in self.chunks[c].counts.iter().enumerate() {
			if left < u64::from(n) {
				return (self.starts[c] + i, left as u32);
			}
			left -= u64::from(n);
		}
		let last = self.lines - 1;
		(last, self.count(last).saturating_sub(1))
	}

	/// Lines `at..at + removed` became `inserted` lines, unmeasured and one
	/// row each (the caller measures the ones it shows).
	pub fn splice(&mut self, at: usize, removed: usize, inserted: usize) {
		let at = at.min(self.lines);
		let removed = removed.min(self.lines - at);
		// Remove across chunks, then insert into the chunk at `at`.
		let mut left = removed;
		while left > 0 {
			let (c, i) = self.locate(at);
			let n = left.min(self.chunks[c].counts.len() - i);
			self.chunks[c].splice(i, n, 0);
			left -= n;
			self.lines -= n;
			self.drop_empty(c);
			self.rebuild_starts();
		}
		let (c, i) = if at == self.lines {
			let c = self.chunks.len() - 1;
			(c, self.chunks[c].counts.len())
		} else {
			self.locate(at)
		};
		self.chunks[c].splice(i, 0, inserted);
		self.lines += inserted;
		self.balance(c);
		self.rebuild();
	}

	/// Marks every line unmeasured (a new width), keeping counts as
	/// estimates.
	pub fn invalidate(&mut self) {
		for chunk in &mut self.chunks {
			chunk.measured.fill(0);
		}
	}

	/// The first unmeasured line in `from..to`.
	pub fn next_unmeasured(&self, from: usize, to: usize) -> Option<usize> {
		let mut line = from;
		while line < to.min(self.lines) {
			let (c, i) = self.locate(line);
			let chunk = &self.chunks[c];
			let word = chunk.measured[i / 64] >> (i % 64);
			if word & 1 == 0 {
				return Some(line);
			}
			// Skip the run of measured bits in this word.
			let run = (!word).trailing_zeros() as usize;
			let skip = run.min(64 - i % 64).min(chunk.counts.len() - i).max(1);
			line += skip;
		}
		None
	}

	/// Chunk index and index within it of line `line` (clamped).
	fn locate(&self, line: usize) -> (usize, usize) {
		let line = line.min(self.lines.saturating_sub(1));
		let c = self
			.starts
			.partition_point(|&s| s <= line)
			.saturating_sub(1);
		(c, line - self.starts[c])
	}

	/// Rows before chunk `c`.
	fn prefix(&self, c: usize) -> u64 {
		let mut sum = 0;
		let mut i = c;
		while i > 0 {
			sum += self.tree[i];
			i &= i - 1;
		}
		sum
	}

	/// Adds `delta` rows to chunk `c` in the tree.
	fn add(&mut self, c: usize, delta: i64) {
		let mut i = c + 1;
		while i < self.tree.len() {
			self.tree[i] = self.tree[i].wrapping_add_signed(delta);
			i += i.isolate_lowest_one();
		}
	}

	/// Removes chunk `c` when empty (keeping one chunk).
	fn drop_empty(&mut self, c: usize) {
		if self.chunks[c].counts.is_empty() && self.chunks.len() > 1 {
			self.chunks.remove(c);
		}
	}

	/// Splits an oversized chunk `c` or merges an undersized one.
	fn balance(&mut self, c: usize) {
		if self.chunks[c].counts.len() > 2 * CHUNK {
			let mut at = c;
			while self.chunks[at].counts.len() > 2 * CHUNK {
				let tail = self.chunks[at].split_off(CHUNK);
				self.chunks.insert(at + 1, tail);
				at += 1;
			}
		} else if self.chunks[c].counts.len() < CHUNK / 4 && self.chunks.len() > 1 {
			let (a, b) = if c + 1 < self.chunks.len() {
				(c, c + 1)
			} else {
				(c - 1, c)
			};
			let tail = self.chunks.remove(b);
			self.chunks[a].merge(tail);
			if self.chunks[a].counts.len() > 2 * CHUNK {
				self.balance(a);
			}
		}
	}

	/// Recomputes chunk starts.
	fn rebuild_starts(&mut self) {
		self.starts.clear();
		let mut line = 0;
		for chunk in &self.chunks {
			self.starts.push(line);
			line += chunk.counts.len();
		}
	}

	/// Recomputes chunk starts, the tree and the total in O(chunks).
	fn rebuild(&mut self) {
		self.rebuild_starts();
		self.tree.clear();
		self.tree.resize(self.chunks.len() + 1, 0);
		for (c, chunk) in self.chunks.iter().enumerate() {
			self.tree[c + 1] = chunk.total;
		}
		for i in 1..self.tree.len() {
			let parent = i + i.isolate_lowest_one();
			if parent < self.tree.len() {
				self.tree[parent] += self.tree[i];
			}
		}
		self.rows = self.chunks.iter().map(|c| c.total).sum();
	}
}

/// The column a `key: value` line's value starts at (after the first `: `
/// and the blanks following it); `None` for other lines.
fn value_col(line: &str, tab: u32) -> Option<u32> {
	let k = line.find(": ")?;
	if line[..k].contains(['"', '\'', '#']) || line[..k].trim().is_empty() {
		return None;
	}
	let value = k + 1 + line[k + 1..].len() - line[k + 1..].trim_start().len();
	if value >= line.len() {
		return None;
	}
	let mut col = 0;
	for (_, cluster) in Clusters::from(&line[..value], 0) {
		col += advance(cluster, col, tab);
	}
	Some(col)
}

/// One visual row of a wrapped line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowStart {
	/// First byte of the row in its line.
	pub byte:   u32,
	/// Logical column of that byte.
	pub col:    u32,
	/// Cells the row is indented by (0 on a line's first row).
	pub indent: u32,
}

/// The rows `line` wraps into at `width` cells with tab stops every `tab`.
///
/// Calls `row` for each row's start (the first at byte 0) and returns the
/// row count. `width` 0 or [`WrapMode::Never`] means no wrap (one row).
/// `mode` picks the break opportunities; `indent` sets the continuation inset.
pub fn rows(
	line: &str,
	width: u32,
	tab: u32,
	indent: WrapIndent,
	mode: WrapMode,
	mut row: impl FnMut(RowStart),
) -> u32 {
	row(RowStart { byte: 0, col: 0, indent: 0 });
	if width == 0
		|| !mode.wraps()
		|| line.len() as u64 <= u64::from(width) && !line.contains('\t') && line.is_ascii()
	{
		return 1;
	}
	let cont = indent.columns(line, width, tab);
	let mut count = 1;
	// The current row: its start column, its indent and its available width.
	let mut row_col = 0u32;
	let mut avail = width;
	// The last break opportunity in the current row: the byte and column
	// after a run of blanks (or a word/punctuation change in word mode).
	// Character mode keeps none: the overflowing cluster starts the row.
	let mut brk: Option<(usize, u32)> = None;
	let mut col = 0u32;
	let mut prev_blank = false;
	let mut prev_word: Option<bool> = None;
	let chars = mode == WrapMode::Character;
	for (at, cluster) in Clusters::from(line, 0) {
		let blank = is_blank(cluster);
		let word = (!blank).then(|| is_word(cluster));
		if !chars && !blank && col > row_col {
			let class_change =
				mode == WrapMode::Word && !prev_blank && prev_word.is_some() && prev_word != word;
			if prev_blank || class_change {
				brk = Some((at, col));
			}
		}
		let w = advance(cluster, col, tab);
		// Blanks may hang past the edge (except when breaking anywhere);
		// anything else starts a row.
		if (chars || !blank) && col + w - row_col > avail && col > row_col {
			let (byte, start) = brk.filter(|&(_, c)| c > row_col).unwrap_or((at, col));
			row(RowStart { byte: byte as u32, col: start, indent: cont });
			count += 1;
			row_col = start;
			avail = width.saturating_sub(cont).max(1);
			brk = None;
			// The word carried over may itself be wider than a continuation
			// row: break it at the cell.
			let mut c = start;
			for (a, cl) in Clusters::from(line, byte) {
				if a >= at {
					break;
				}
				let cw = advance(cl, c, tab);
				if c + cw - row_col > avail && c > row_col {
					row(RowStart { byte: a as u32, col: c, indent: cont });
					count += 1;
					row_col = c;
				}
				c += cw;
			}
			if col + w - row_col > avail && col > row_col {
				row(RowStart { byte: at as u32, col, indent: cont });
				count += 1;
				row_col = col;
			}
		}
		col += w;
		prev_blank = blank;
		prev_word = word;
	}
	count
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A model: plain `Vec` of counts.
	fn check(map: &WrapMap, model: &[u32]) {
		assert_eq!(map.lines(), model.len());
		assert_eq!(map.rows(), model.iter().map(|&c| u64::from(c)).sum::<u64>());
		let mut row = 0u64;
		for (line, &n) in model.iter().enumerate() {
			assert_eq!(map.row_of(line), row, "row_of {line}");
			for sub in 0..n {
				assert_eq!(
					map.line_of(row + u64::from(sub)),
					(line, sub),
					"line_of {}",
					row + u64::from(sub)
				);
			}
			row += u64::from(n);
		}
	}

	#[test]
	fn row_line_round_trip_under_random_edits() {
		let mut seed = 0x2545_f491_4f6c_dd1du64;
		let mut next = move |n: usize| {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			(seed % n as u64) as usize
		};
		let mut model = vec![1u32; 5_000];
		let mut map = WrapMap::new(model.len());
		check(&map, &model);
		for step in 0..400 {
			match next(4) {
				0 | 1 => {
					let line = next(model.len());
					let n = 1 + next(7) as u32;
					map.set(line, n);
					model[line] = n;
				},
				2 => {
					let at = next(model.len() + 1);
					let removed = next(3_000).min(model.len() - at);
					let inserted = next(3_000);
					map.splice(at, removed, inserted);
					model.splice(at..at + removed, std::iter::repeat_n(1, inserted));
				},
				_ => {
					let at = next(model.len() + 1);
					let removed = next(2).min(model.len() - at);
					let inserted = 1 + next(2);
					map.splice(at, removed, inserted);
					model.splice(at..at + removed, std::iter::repeat_n(1, inserted));
				},
			}
			if step % 40 == 0 || model.len() < 50 {
				check(&map, &model);
			}
		}
		check(&map, &model);
	}

	#[test]
	fn measured_bits_follow_lines_through_splices() {
		let mut map = WrapMap::new(3_000);
		map.set(10, 3);
		map.set(2_000, 2);
		assert_eq!(map.next_unmeasured(0, 3_000), Some(0));
		assert_eq!(map.next_unmeasured(10, 3_000), Some(11));
		map.splice(5, 0, 2);
		assert!(map.is_measured(12) && map.count(12) == 3);
		assert!(map.is_measured(2_002));
		map.invalidate();
		assert!(!map.is_measured(12));
		assert_eq!(map.count(12), 3, "counts stay as estimates");
	}

	#[test]
	fn a_million_lines_splice_and_keep_rows() {
		let mut map = WrapMap::new(1_000_000);
		map.set(999_999, 4);
		assert_eq!(map.rows(), 1_000_003);
		for i in 0..1_000 {
			map.splice(500_000 + i, 0, 1);
		}
		assert_eq!(map.line_of(1_001_002), (1_000_999, 3));
	}

	fn starts(line: &str, width: u32) -> Vec<(u32, u32, u32)> {
		starts_in(line, width, WrapMode::Whitespace)
	}

	fn starts_in(line: &str, width: u32, mode: WrapMode) -> Vec<(u32, u32, u32)> {
		let mut out = Vec::new();
		let n = rows(line, width, 4, WrapIndent::Indent, mode, |r| {
			out.push((r.byte, r.col, r.indent));
		});
		assert_eq!(n as usize, out.len());
		out
	}

	#[test]
	fn property_values_hang_under_their_column() {
		let hung = |line: &str, width: u32| {
			let mut out = Vec::new();
			rows(line, width, 4, WrapIndent::Hanging, WrapMode::Whitespace, |r| {
				out.push(r.indent);
			});
			out
		};
		// "title: " is 7 cells: continuations start under the value.
		assert_eq!(hung("title: Field notes about things", 16), [0, 7, 7, 7]);
		// Not a property (no `: `, or the key is quoted): the usual indent.
		assert_eq!(hung("a very long line of words here", 12), [0, 0, 0]);
		assert_eq!(hung("a very long line of words here", 16), [0, 2]);
		assert_eq!(hung("\"k: x\": value value value value", 16)[1], 2);
		// A value column past half the row falls back too.
		assert_eq!(hung("a_really_long_key: v w x y z", 20)[1], 2);
	}

	#[test]
	fn wraps_after_blanks_and_indents_continuations() {
		assert_eq!(starts("short", 10), [(0, 0, 0)]);
		// "aaa bbb ccc" at 8: "aaa bbb " / "ccc", no indent in so narrow a
		// row.
		assert_eq!(starts("aaa bbb ccc", 8), [(0, 0, 0), (8, 8, 0)]);
		// Indented line: continuation at indent + 2, capped at a quarter of
		// the row and at the cells past MIN_TEXT.
		assert_eq!(starts("    aaaa bbbb cccc", 12), [(0, 0, 0), (9, 9, 0)]);
		assert_eq!(starts("    aaaa bbbb cccc dddd", 16), [(0, 0, 0), (14, 14, 4)]);
		assert_eq!(starts("    aaaa bbbb cccc dddd eeee", 40), [(0, 0, 0)]);
		// A word wider than the row breaks at the cell.
		assert_eq!(starts("abcdefghij", 4), [(0, 0, 0), (4, 4, 0), (8, 8, 0)]);
		// A wide character never straddles the edge.
		assert_eq!(starts("ab中", 3), [(0, 0, 0), (2, 2, 0)]);
	}

	#[test]
	fn continuation_indent_uses_tab_stops_and_leaves_room_in_narrow_rows() {
		let line = "\t aaaa bbbb cccc dddd eeee ffff gggg hhhh";
		let first_break = |width, indent| {
			let mut first = None;
			rows(line, width, 4, indent, WrapMode::Whitespace, |r| {
				if r.byte != 0 && first.is_none() {
					first = Some(r);
				}
			});
			first.expect("line wraps")
		};
		let flat = first_break(32, WrapIndent::None);
		assert_eq!(flat.indent, 0);
		assert_eq!(first_break(32, WrapIndent::Same), RowStart { indent: 5, ..flat });
		assert_eq!(first_break(32, WrapIndent::Indent), RowStart { indent: 7, ..flat });
		assert_eq!(first_break(16, WrapIndent::Same).indent, 4);
		assert_eq!(first_break(12, WrapIndent::Same).indent, 0);
	}

	#[test]
	fn four_modes_break_differently() {
		let line = "select a.bcd, efgh";
		let byte = |mode| -> Vec<u32> { starts_in(line, 10, mode).iter().map(|s| s.0).collect() };
		// Never: one row however long.
		assert_eq!(byte(WrapMode::Never), [0]);
		// Whitespace: only after blanks ("select " / "a.bcd, " / "efgh").
		assert_eq!(byte(WrapMode::Whitespace), [0, 7, 14]);
		// Word: also at word/punctuation changes ("select a." / "bcd, efgh").
		// Under MIN_TEXT cells continuations take no indent.
		assert_eq!(byte(WrapMode::Word), [0, 9]);
		// Character: at the cell, blanks included ("select a.b" / "cd, efgh").
		assert_eq!(byte(WrapMode::Character), [0, 10]);
	}

	#[test]
	fn character_mode_breaks_inside_words_and_blanks() {
		// Character breaks at cell 8 even mid-word or on a blank; whitespace
		// lets the blank hang and breaks before "b".
		assert_eq!(starts_in("aaa bbbbbccc", 8, WrapMode::Character)[1], (8, 8, 0));
		assert_eq!(starts_in("aaaaaaa  b", 8, WrapMode::Character)[1], (8, 8, 0));
		assert_eq!(starts_in("aaaaaaa  b", 8, WrapMode::Whitespace)[1], (9, 9, 0));
	}

	#[test]
	fn overlong_runs_fall_back_to_the_cell() {
		// No opportunity in "abcdefghij": every mode breaks at the cell.
		for mode in [WrapMode::Word, WrapMode::Whitespace, WrapMode::Character] {
			assert_eq!(starts_in("abcdefghij", 4, mode)[1], (4, 4, 0));
		}
	}
}
