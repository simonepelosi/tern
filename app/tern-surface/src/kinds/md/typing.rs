//! Typing out a streaming `md` node's source (hello feature `pace`): the
//! arriving text shows at a steady pace instead of in the jumps its
//! `append`s make, so a program sends text as it arrives and never paces it
//! itself.
//!
//! A [`Typing`] steps on the document's [`STEP_HZ`] grid
//! ([`crate::View::tick`] wakes the frames): each full step shows at least
//! [`MIN_STEP`] graphemes and an eighth of the backlog, so a burst is caught
//! up within about a second while a slow stream reads as typing (omp's
//! terminal render types at the same pace). Steps are measured in time, not
//! frames: a step that comes late shows what the missed ones would have.
//!
//! A step never stops where the cut draws something the text won't
//! ([`settle`]): a link or image destination, a math span or a table row is
//! shown whole once it arrived, rather than as raw source that turns into
//! a link, a formula or a reflowed table a few frames later.

use std::ops::Range;

use stencil_markdown::{Math, backtick_runs, escaped};
use stencil_term::surface::{Derived, EpochId};

/// The paced repaint grid; elapsed time, not the grid, sets how much to show.
const STEP_HZ: f64 = 30.0;
const STEP_MS: f64 = 1000.0 / STEP_HZ;
/// Fewest graphemes a step shows.
const MIN_STEP: f64 = 3.0;
/// The share of the backlog a step shows.
const CATCH_UP: f64 = 1.0 / 8.0;
/// How early (ms) a frame may come and still take a due step: frame clocks
/// round.
const EARLY_MS: f64 = 1.0;
/// Math openers [`math_end`] tries back from the cut: the formula being
/// shown almost always opened at the last one.
const MATH_TRIES: usize = 3;

/// How far a streaming `md` node has typed its source out.
#[derive(Debug)]
pub struct Typing {
	/// Bytes shown, valid only for this revision of the source.
	shown: Derived<usize>,
	/// Document time (ms) of the last step.
	at:    f64,
	/// Graphemes owed to the next step (less than one).
	carry: f64,
	/// The next step's deadline while the source runs on past `shown`.
	next:  Option<f64>,
}

impl Typing {
	/// Typing that shows `shown` bytes as of `now`; [`Self::retarget`] tells
	/// it the source.
	pub fn new(epoch: EpochId, initial: usize, now: f64) -> Self {
		let mut shown = Derived::default();
		shown.set(epoch, initial);
		Self { shown, at: now, carry: 0.0, next: None }
	}

	/// When the next step is due (document ms); `None` while the whole
	/// source shows.
	pub fn due(&self) -> Option<f64> {
		self.next
	}

	/// Whether a step is due at `now`.
	pub fn ready(&self, now: f64) -> bool {
		self.due().is_some_and(|due| now + EARLY_MS >= due)
	}

	/// Whether `self` already shows `len` bytes of `epoch` with nothing left
	/// to type out.
	pub fn settled(&self, epoch: EpochId, len: usize) -> bool {
		self.next.is_none() && self.shown.get(epoch) == Some(&len)
	}

	/// Carries only a validated prefix into the new revision. When a node
	/// remounts without its old source, round the old cut down against the
	/// new source instead. A different instance cannot carry a cut at all.
	fn retarget(&mut self, epoch: EpochId, source: &str, kept: Option<usize>, now: f64) -> usize {
		let shown = *self.shown.update(epoch, |old| {
			source.floor_char_boundary(old.unwrap_or(0).min(kept.unwrap_or(source.len())))
		});
		if shown == source.len() {
			self.next = None;
		} else if self.next.is_none() {
			self.at = now - STEP_MS;
			self.carry = 0.0;
			self.next = Some(now);
		}
		shown
	}

	/// Shows `len` bytes of this revision's source at once (its whole, or
	/// what [`streamed`] shows of it) and types nothing until it grows.
	pub fn finish(&mut self, epoch: EpochId, len: usize) {
		self.shown.set(epoch, len);
		self.next = None;
		self.carry = 0.0;
	}

	/// Shows more of `source` when a step is due at `now` ([`Self::due`]),
	/// the cut [`settle`]d (`math`: the math the source typesets). Returns
	/// the validated number of bytes now showing.
	pub fn step(
		&mut self,
		epoch: EpochId,
		source: &str,
		kept: Option<usize>,
		now: f64,
		math: Math,
	) -> usize {
		let shown = self.retarget(epoch, source, kept, now);
		if !self.ready(now) {
			return shown;
		}
		let steps = (now - self.at) / STEP_MS;
		self.at = now;
		// Don't ask for a tick again if this frame already took it early.
		self.next = Some(stencil_ui::anim::grid_after(now + EARLY_MS, STEP_HZ));
		let rest = &source[shown..];
		// An ASCII byte is a grapheme of its own, but for `\r` before `\n`.
		let ascii = rest.bytes().all(|b| b.is_ascii() && b != b'\r');
		let backlog = if ascii {
			rest.len()
		} else {
			xutf::graphemes_str(rest).count()
		};
		let caught = backlog as f64 * (1.0 - (1.0 - CATCH_UP).powf(steps));
		let owed = (MIN_STEP * steps).max(caught) + self.carry;
		// Time differences round: a whole step owes its 3, not 2.999….
		let whole = (owed + 1e-9).floor();
		self.carry = (owed - whole).max(0.0);
		let n = (whole as usize).min(backlog);
		if n == 0 {
			return shown;
		}
		let cut = if ascii {
			shown + n
		} else {
			xutf::grapheme_indices_str(rest)
				.nth(n)
				.map_or(source.len(), |(at, _)| shown + at)
		};
		let settled = settle(source, cut, math).max(shown);
		if settled == source.len() {
			self.finish(epoch, settled);
		} else {
			self.shown.set(epoch, settled);
			// Held at a line of markers still arriving ([`marks`]): nothing
			// more shows until the source grows, which retargets.
			if settled < cut {
				self.next = None;
			}
		}
		settled
	}
}

/// `cut` (a byte offset into `source`, on a character boundary) moved on
/// past what a cut there draws otherwise than the text will, once that
/// arrived: to the end of a link or image destination, of a math span
/// (`math`: the math the source typesets), of a table row (the delimiter
/// row's, under the header) or of a line's block markers; or back to the
/// start of a line of markers still arriving ([`marks`]).
fn settle(source: &str, mut cut: usize, math: Math) -> usize {
	loop {
		let end = row_end(source, cut)
			.or_else(|| inline_end(source, cut, math))
			.filter(|&end| end > cut)
			.unwrap_or_else(|| marks(source, cut));
		if end <= cut {
			return end;
		}
		cut = end;
	}
}

/// How much of a streaming `source` shows when nothing types it out
/// (Reduce Motion, a view out of sight, a stream first drawn mid-way): all
/// of it but a last line of block markers still arriving ([`marks`]).
pub fn streamed(source: &str) -> usize {
	marks(source, source.len())
}

/// Whether `c` can only mark a block at a line's start so far: a fence run,
/// a bullet, a heading's hashes, a quote's sign, a setext underline or a
/// rule, or the indentation before them.
const fn mark(c: char) -> bool {
	matches!(c, '`' | '~' | '-' | '=' | '*' | '_' | '+' | '#' | '>' | ' ' | '\t')
}

/// `cut` moved off a line that so far holds only block markers ([`mark`]),
/// which draws otherwise than the text will: a closing fence still arriving
/// as one more code line, a bullet under a paragraph as its setext
/// underline, which makes it a heading. It moves on through the line's
/// first word, or past its newline when the line is markers alone (a whole
/// fence or rule), once that arrived; while neither has, back to the line's
/// start. Elsewhere it stays.
fn marks(source: &str, cut: usize) -> usize {
	let start = source[..cut].rfind('\n').map_or(0, |at| at + 1);
	if start == cut || !source[start..cut].chars().all(mark) {
		return cut;
	}
	match source[cut..].char_indices().find(|&(_, c)| !mark(c)) {
		Some((at, '\n')) => cut + at + 1,
		Some((at, c)) => cut + at + c.len_utf8(),
		None => start,
	}
}

/// The end of the link destination or math span `cut` is in, within its
/// paragraph (a span cannot cross a blank line).
fn inline_end(source: &str, cut: usize, math: Math) -> Option<usize> {
	let start = source[..cut].rfind("\n\n").map_or(0, |at| at + 2);
	let end = source[cut..]
		.find("\n\n")
		.map_or(source.len(), |at| cut + at);
	let text = &source[start..end];
	let code = Code::of(text);
	let at = cut - start;
	let found = link_end(text, at, &code).or_else(|| math_end(text, at, &code, math))?;
	Some(start + found)
}

/// The end of the link or image destination `cut` is in (past its `)`, or
/// right before its `(`), once it closed: a destination draws nothing, and
/// until it closes the link draws as raw text.
fn link_end(text: &str, cut: usize, code: &Code) -> Option<usize> {
	let b = text.as_bytes();
	let dest = if text[..cut].ends_with(']') && text[cut..].starts_with('(') {
		cut - 1
	} else {
		text[..cut].rfind("](")?
	};
	// `<…>` destinations and titles are not followed.
	if escaped(b, dest) || b.get(dest + 2) == Some(&b'<') {
		return None;
	}
	let label = label_start(b, dest)?;
	if !code.prose(label) || !code.prose(dest) {
		return None;
	}
	let mut depth = 1_usize;
	let mut at = dest + 2;
	while at < b.len() {
		match b[at] {
			b'\\' => at += 1,
			b'(' => depth += 1,
			b')' => {
				depth -= 1;
				if depth == 0 {
					// Closed before the cut: the cut is past it.
					return (at >= cut).then_some(at + 1);
				}
			},
			b' ' | b'\t' | b'\n' | b'\r' => return None,
			_ => {},
		}
		at += 1;
	}
	None
}

/// The `[` opening the label that the `]` at `close` ends, nested brackets
/// skipped.
fn label_start(b: &[u8], close: usize) -> Option<usize> {
	let mut nested = 0_usize;
	for at in (0..close).rev() {
		match b[at] {
			b']' if !escaped(b, at) => nested += 1,
			b'[' if !escaped(b, at) => {
				if nested == 0 {
					return Some(at);
				}
				nested -= 1;
			},
			_ => {},
		}
	}
	None
}

/// The end of the math span `math` reads that `cut` is in ([`Math::span`]),
/// once it closed: until then its TeX draws as raw text.
fn math_end(text: &str, cut: usize, code: &Code, math: Math) -> Option<usize> {
	if math == Math::Off {
		return None;
	}
	let b = text.as_bytes();
	let mut from = cut;
	let mut tries = 0;
	while tries < MATH_TRIES {
		let at = (0..from).rev().find(|&at| {
			b[at] == b'$' || (b[at] == b'\\' && matches!(b.get(at + 1), Some(b'(' | b'[')))
		})?;
		from = at;
		// The second `$` of a `$$` opener opens nothing itself.
		if b[at] == b'$' && at > 0 && b[at - 1] == b'$' {
			continue;
		}
		tries += 1;
		if escaped(b, at) || !code.prose(at) {
			continue;
		}
		if let Some(span) = math.span(text, at)
			&& span.end > cut
		{
			return Some(span.end);
		}
	}
	None
}

/// The end of the table line `cut` is in (past its newline; the delimiter
/// row's, when it is the header), once that line arrived whole: the table
/// sizes its columns by every row it has, so a row growing cell by cell
/// would reflow it at every step.
fn row_end(source: &str, cut: usize) -> Option<usize> {
	let start = source[..cut].rfind('\n').map_or(0, |at| at + 1);
	if start == cut {
		return None;
	}
	let end = line_end(source, cut)?;
	let line = &source[start..end - 1];
	if has_pipe(line)
		&& let Some(next) = line_end(source, end)
		&& delimiter_row(&source[end..next - 1])
	{
		return Some(next);
	}
	if delimiter_row(line) {
		return line_above(source, start)
			.is_some_and(|(_, above)| has_pipe(above))
			.then_some(end);
	}
	// A body row: the pipe lines over it reach a delimiter row under a header.
	let mut at = start;
	while let Some((above_start, above)) = line_above(source, at) {
		if delimiter_row(above) {
			return line_above(source, above_start)
				.is_some_and(|(_, header)| has_pipe(header))
				.then_some(end);
		}
		if !has_pipe(above) {
			return None;
		}
		at = above_start;
	}
	None
}

/// The offset past the newline ending the line `from` is in.
fn line_end(source: &str, from: usize) -> Option<usize> {
	source[from..].find('\n').map(|at| from + at + 1)
}

/// The start and text (no newline) of the line above the one starting at
/// `start`.
fn line_above(source: &str, start: usize) -> Option<(usize, &str)> {
	let end = start.checked_sub(1)?;
	let above = source[..end].rfind('\n').map_or(0, |at| at + 1);
	Some((above, &source[above..end]))
}

/// Whether `line` holds an unescaped `|`: a GFM table row needs no outer
/// pipes.
fn has_pipe(line: &str) -> bool {
	let b = line.as_bytes();
	(0..b.len()).any(|at| b[at] == b'|' && !escaped(b, at))
}

/// Whether `line` is a GFM delimiter row (`| --- | :-: |`, `--- | ---`):
/// cells of dashes with optional colons, after any blockquote markers.
/// Without a leading pipe it needs an inner one: a lone `---` is a rule.
fn delimiter_row(line: &str) -> bool {
	let line = line.trim_start_matches([' ', '\t', '>']).trim_ascii_end();
	let (lead, cells) = line
		.strip_prefix('|')
		.map_or((false, line), |rest| (true, rest));
	let cells = cells.strip_suffix('|').unwrap_or(cells);
	let mut count = 0;
	for cell in cells.split('|') {
		let cell = cell.trim_matches([' ', '\t']);
		let cell = cell.strip_prefix(':').unwrap_or(cell);
		let cell = cell.strip_suffix(':').unwrap_or(cell);
		if cell.is_empty() || cell.bytes().any(|c| c != b'-') {
			return false;
		}
		count += 1;
	}
	lead || count > 1
}

/// Where a paragraph's text is code: its closed code spans, and everything
/// from a backtick run nothing closes (a span still arriving).
struct Code {
	/// Closed code spans, backticks included.
	spans: Vec<Range<usize>>,
	/// Start of the unclosed run; the text's length when there is none.
	open:  usize,
}

impl Code {
	/// The code of `text`.
	fn of(text: &str) -> Self {
		let mut spans = Vec::new();
		for run in backtick_runs(text) {
			if run.body.is_none() {
				return Self { spans, open: run.span.start };
			}
			spans.push(run.span);
		}
		Self { spans, open: text.len() }
	}

	/// Whether `at` is prose: outside every code span and before any still
	/// open.
	fn prose(&self, at: usize) -> bool {
		at < self.open && !self.spans.iter().any(|span| span.contains(&at))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `text` typed on `frames` frames `every` ms apart from 0: what shows
	/// after each.
	fn typed(text: &str, every: f64, frames: u32) -> Vec<String> {
		let epoch = EpochId::new(stencil_term::surface::InstanceUid::fresh(), 1);
		let mut typing = Typing::new(epoch, 0, 0.0);
		(0..frames)
			.map(|k| {
				let cut = typing.step(epoch, text, None, f64::from(k) * every, Math::On);
				text[..cut].to_owned()
			})
			.collect()
	}

	#[test]
	fn a_burst_types_out_fast_then_catches_up_and_stops() {
		let text = "word ".repeat(120);
		let shown = typed(&text, STEP_MS, 60);
		// The first step is due at once: an eighth of the 600 graphemes.
		assert_eq!(shown[0].len(), 75);
		let done = shown
			.iter()
			.position(|s| s.len() == text.len())
			.expect("caught up");
		assert!((24..40).contains(&done), "a burst catches up in about a second: {done} steps");
		// Each step shows at least three graphemes until it has all of them.
		for [a, b] in shown[..=done].array_windows() {
			assert!(b.len() >= a.len() + 3 || b.len() == text.len());
		}
	}

	#[test]
	fn late_frames_show_what_the_missed_steps_would_have() {
		let text = "word ".repeat(120);
		let paced = typed(&text, STEP_MS, 24);
		let late = typed(&text, 2.0 * STEP_MS, 12);
		// Give or take a grapheme of rounding per step.
		for (k, shown) in late.iter().enumerate() {
			let on_time = &paced[2 * k];
			assert!(
				shown.len().abs_diff(on_time.len()) <= 3,
				"frame {k}: {} vs {}",
				shown.len(),
				on_time.len()
			);
		}
		// More frames than steps: a frame between two steps shows nothing new.
		let fast = typed(&text, STEP_MS / 4.0, 8);
		assert_eq!(fast[3], fast[0]);
		assert_eq!(fast[4], paced[1]);
	}

	#[test]
	fn staggered_streams_join_the_grid_without_borrowing_text_from_the_next_step() {
		let epoch = EpochId::new(stencil_term::surface::InstanceUid::fresh(), 1);
		let text = "abcdefghijklmnopqrst";
		// Three graphemes immediately, then 90/s from each arrival.
		for (first, at_tick, at_100) in [(5.0, 5, 11), (17.0, 4, 10)] {
			let mut typing = Typing::new(epoch, 0, first);
			assert_eq!(typing.step(epoch, text, None, first, Math::On), 3);
			assert_eq!(typing.due(), Some(STEP_MS));
			let early = STEP_MS - 0.5;
			let shown = typing.step(epoch, text, None, early, Math::On);
			assert_eq!(shown, at_tick);
			assert_eq!(typing.due(), Some(2.0 * STEP_MS));
			assert_eq!(typing.step(epoch, text, None, STEP_MS, Math::On), shown);
			assert_eq!(typing.step(epoch, text, None, 100.0, Math::On), at_100);
		}
	}

	#[test]
	fn a_step_counts_graphemes_not_bytes() {
		let family = "👨\u{200d}👩\u{200d}👧";
		let text = format!("{family}é漢字{family}{family}");
		let epoch = EpochId::new(stencil_term::surface::InstanceUid::fresh(), 1);
		let mut typing = Typing::new(epoch, 0, 0.0);
		let cut = typing.step(epoch, &text, None, 0.0, Math::On);
		// Three clusters: the family whole, é and 漢.
		assert_eq!(&text[..cut], format!("{family}é漢"));
	}

	#[test]
	fn retargeting_drops_what_no_longer_reads_as_shown_and_a_lull_shows_at_once() {
		let instance = stencil_term::surface::InstanceUid::fresh();
		let (first, next) = (EpochId::new(instance, 1), EpochId::new(instance, 2));
		let mut typing = Typing::new(first, 0, 0.0);
		typing.step(first, "see)", None, 0.0, Math::On);
		let cut = typing.step(first, "see)", None, 100.0, Math::On);
		assert_eq!((cut, typing.due()), (4, None), "caught up, nothing due");
		// The closer it showed was rewritten: what still matches stays.
		assert_eq!(typing.retarget(next, "seeab)", Some(3), 500.0), 3);
		assert_eq!(
			typing.step(next, "seeab)", None, 490.0, Math::On),
			3,
			"nothing is due before the text came"
		);
		assert_eq!(
			typing.step(next, "seeab)", None, 500.0, Math::On),
			6,
			"text after a lull shows on its frame"
		);
	}

	#[test]
	fn a_cut_in_a_link_or_image_destination_shows_it_whole() {
		let text = "See [the docs](https://x.io/a_(b)) and ![img](p.png) now";
		for cut in [text.find("(https").expect("dest"), text.find("x.io").expect("in dest")] {
			assert_eq!(&text[..settle(text, cut, Math::On)], "See [the docs](https://x.io/a_(b))");
		}
		let cut = text.find(".png").expect("in image");
		assert_eq!(
			&text[..settle(text, cut, Math::On)],
			"See [the docs](https://x.io/a_(b)) and ![img](p.png)"
		);
		// Still arriving, or no link at all: the cut stays.
		let open = "See [the docs](https://x.io/a";
		assert_eq!(settle(open, open.len() - 3, Math::On), open.len() - 3);
		for text in ["a `[x](y.z)` code span", "an escaped \\[x](y.z) label", "a title [x](y \"t\")"]
		{
			let cut = text.find('y').expect("y") + 1;
			assert_eq!(settle(text, cut, Math::On), cut, "{text}");
		}
	}

	#[test]
	fn a_cut_in_a_math_span_shows_it_whole_unless_math_is_off() {
		let shell = "R=$HOME/a=$HOME";
		assert_eq!(settle(shell, 4, Math::Strict), 4, "a thought's shell is no formula");
		let text = "Then $x^2 + y^2$ and $$\\frac{a}{b}$$ and \\(z\\) cost $5 and $6.";
		for (inside, whole) in [
			("^2 +", "Then $x^2 + y^2$"),
			("frac", "Then $x^2 + y^2$ and $$\\frac{a}{b}$$"),
			("z\\)", "Then $x^2 + y^2$ and $$\\frac{a}{b}$$ and \\(z\\)"),
		] {
			let cut = text.find(inside).expect("in the text");
			assert_eq!(&text[..settle(text, cut, Math::On)], whole);
			assert_eq!(&text[..settle(text, cut, Math::Strict)], whole, "as a thought's");
			assert_eq!(settle(text, cut, Math::Off), cut, "no math, no formula");
		}
		let price = text.find("5 and").expect("price");
		assert_eq!(settle(text, price, Math::On), price, "a price is no formula");
	}

	// Regression: a closing fence streamed as "``" then "`" drew one more
	// code line for a step, then took it away: the transcript jumped up a
	// line, then back down.
	#[test]
	fn a_line_of_block_markers_shows_once_its_word_or_end_came() {
		let fence = "```rust\nfn main() {}\n``";
		assert_eq!(
			&fence[..settle(fence, fence.len(), Math::On)],
			"```rust\nfn main() {}\n",
			"a fence still arriving draws no code line"
		);
		let text = "```rust\nfn main() {}\n```\n\nSteps:\n- run it\n";
		let closing = text.find("``\n\n").expect("closing fence");
		assert_eq!(&text[..settle(text, closing, Math::On)], "```rust\nfn main() {}\n```\n");
		let bullet = text.find("- run").expect("bullet") + 1;
		assert_eq!(
			&text[..settle(text, bullet, Math::On)],
			"```rust\nfn main() {}\n```\n\nSteps:\n- r",
			"a bullet comes with its first word, never alone under its paragraph"
		);
		// Text, or nothing of the line yet, stays.
		let prose = "Use `code` and - dashes";
		assert_eq!(settle(prose, 5, Math::On), 5);
		assert_eq!(settle(prose, prose.find('-').expect("dash") + 1, Math::On), 16);
		let start = text.find("- run").expect("bullet");
		assert_eq!(settle(text, start, Math::On), start);
	}

	#[test]
	fn a_stream_shown_at_once_leaves_out_a_line_of_markers_still_arriving() {
		assert_eq!(streamed("```rust\nfn main() {}\n``"), 21, "the fence waits");
		assert_eq!(streamed("Steps:\n-"), 7, "so does a bullet");
		for whole in ["```rust\nfn main() {}\n```\n", "Steps:\n- r", "Steps:\n", "`code` here"] {
			assert_eq!(streamed(whole), whole.len(), "{whole}");
		}
	}

	#[test]
	fn typing_held_at_a_fence_still_arriving_waits_for_the_source() {
		let instance = stencil_term::surface::InstanceUid::fresh();
		let (first, next) = (EpochId::new(instance, 1), EpochId::new(instance, 2));
		let mut typing = Typing::new(first, 0, 0.0);
		let cut = typing.step(first, "a\n``", None, 0.0, Math::On);
		assert_eq!(cut, 2, "the fence waits");
		assert_eq!(typing.due(), None, "and asks for no frames meanwhile");
		let source = "a\n```\nb";
		let cut = typing.step(next, source, Some(4), 100.0, Math::On);
		assert_eq!(&source[..cut], "a\n```\n", "the whole fence once its line ended");
	}

	#[test]
	fn a_cut_in_a_table_shows_its_row_whole() {
		let text = "Intro\n\n| a | b |\n| - | - |\n| 1 | 2 |\n| 3 | 4\n";
		let at = |s: &str| text.find(s).expect("in the table");
		let shown = |cut: usize| &text[..settle(text, cut, Math::On)];
		assert_eq!(
			shown(at("a |")),
			"Intro\n\n| a | b |\n| - | - |\n",
			"the header takes its delimiter row"
		);
		assert_eq!(shown(at("- | - |") + 1), "Intro\n\n| a | b |\n| - | - |\n");
		assert_eq!(shown(at("1 |")), "Intro\n\n| a | b |\n| - | - |\n| 1 | 2 |\n");
		assert_eq!(shown(at("3 |")), text, "a row ends with its newline");
		// A row still arriving, prose with a pipe, and a line start stay.
		let open = "| a |\n| - |\n| 1 | 2";
		assert_eq!(settle(open, open.len() - 2, Math::On), open.len() - 2);
		let prose = "a | b\nc | d\n";
		assert_eq!(settle(prose, 2, Math::On), 2);
		assert_eq!(settle(text, at("| 1"), Math::On), at("| 1"));
	}
}
