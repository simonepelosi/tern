//! `diff` (`docs/src/elements/text.md`): a native diff with word-level
//! emphasis and syntax highlighting.
//!
//! Input is a unified diff in `text` (`@@ -a,b +c,d @@` hunks; `diff
//! --git`, `---`/`+++` and `index` headers are tolerated and name the file;
//! text with no hunk header at all reads as one hunk of `+`/`-`/` ` lines)
//! or `hunks: [{oldStart, newStart, lines}]`. `path` (else the file the
//! headers name) picks the grammar with `lang`; the block draws no header of
//! its own (the enclosing card's head names the file). `mode`: `unified`,
//! `split` (old | new columns, the missing side of an unpaired line left
//! blank) or absent/`auto`: the user's Edits setting ([`Env::split_diffs`]:
//! off, unified; on, the block's container query selects the layout that
//! [`fit`] uses for virtual rows: side by side once the block is wide
//! enough and each half holds the widest row unwrapped, `--sf-diff-cells`
//! its cells, and no longer `stream`ing). `stream`: the diff is still
//! arriving, so auto keeps it unified until it ends. `wrap` (absent:
//! `true`): a long line wraps inside its row, so its tint spans the row it
//! fills; `false` keeps every row one line tall and the lines scroll
//! sideways together (sideways wheel or Shift+wheel, [`pan`]): one offset
//! (`--sf-dx` on the block) shifts the text of every row and both halves
//! while the numbers and markers stay.
//!
//! [`Env::split_diffs`]: crate::Env::split_diffs
//!
//! Paired removed/added lines (the i-th `-` and i-th `+` of one change
//! block) get word-level emphasis ([`stencil_diff::emphasis`]). Both sides
//! highlight on kit's background job (stream 0 the old side, stream 1 the
//! new, restarting at every hunk); spans are kept per line, so switching
//! modes repaints without re-highlighting.
//!
//! A new `text` or `hunks` (a diff streaming in) redraws only what changed:
//! each side's lines the old and new diff share (their common head and tail,
//! by text) keep their spans and cells, renumbered and re-emphasized in
//! place, and the rows drawing only such lines stay ([`DiffState::renew`]),
//! so a streamed line restyles and lays out its own row, not the whole diff.
//!
//! DOM: `div.sf-diff[.auto|.split][.nowrap] > div.sf-diff-body > rows`. Rows:
//! `div.sf-dsep` (between hunks: `⋯ N unchanged lines`, then `span.fn` with the
//! enclosing function the `@@` header names) and, unified,
//! `div.sf-dl.{ctx|add|del} > span.sf-dg (number: the old one on a removed
//! line, the new one otherwise) + span.sf-dm (marker) + span.sf-dt (text,
//! `span.sf-em` for emphasis; unwrapped, the text in `span.sf-dx` inside
//! it, `span.sf-dt` its clip)`; split, `div.sf-dr > div.sf-dl.half` ×2, the
//! same cells per side (`.nil` for the blank side).
//!
//! Every diff is virtual: `div.sf-diff-body` is an engine virtual container
//! of the layout's rows, each keyed by what it draws ([`Line::key`], in the
//! model's line indices) and stamped with its text, so only the rows near
//! the clip viewport are built (a diff of thousands of lines mounts, styles
//! and leaves as a screenful does). [`fit`] mounts exactly the rows the
//! engine wants; one never laid out stands in at its wrapped lines' height
//! ([`DiffState::estimate`]).

use std::{
	fmt::NumBuffer,
	hash::{Hash, Hasher},
	ops::Range,
	rc::Rc,
};

use serde_json::{Map, Value};
use stencil_hash::HashMap;
use stencil_highlight::{Grammar, Spans};
use stencil_i18n::tr;
use stencil_term::{
	Node,
	surface::{Derived, EpochId, InstanceUid},
};
use stencil_ui::{Document, Event, EventKind, NodeId, Tag, css::Length, gfx};

use crate::{
	find::Query,
	kinds::code::{self, Hl, Lit},
	props::Props,
	view::{self, Cx, FitWhen, Mounted, Pass, State},
};

/// The vertical margins (CSS px) of a fold row (`.sf-dsep`), for row
/// height estimates.
const SEP_MARGINS: f32 = 6.0;
/// The cells of a row besides its number's and text's (the marker and the
/// text box's padding), for wrapped height estimates.
const ROW_CELLS: usize = 2;
/// Item key bits ([`Line::key`]): a fold row, a unified line, a split pair
/// and a split pair of a change.
const KEY_SEP: u64 = 1 << 62;
const KEY_ONE: u64 = 1 << 61;
const KEY_PAIR: u64 = 1 << 60;
const KEY_CHANGE: u64 = 1 << 59;
/// The right padding (CSS px) of a line's text box (`.sf-dt`), kept past
/// the widest line's end when the lines scroll sideways.
const PAN_PAD: f32 = 12.0;

/// What a diff line does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
	/// Unchanged context.
	Ctx,
	/// Added (`+`).
	Add,
	/// Removed (`-`).
	Del,
}

/// One hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
	/// First old line (1-based).
	pub old_start: usize,
	/// First new line (1-based).
	pub new_start: usize,
	/// The header's trailing context (`fn main() {`), may be empty.
	pub head:      String,
	/// The lines, markers stripped.
	pub lines:     Vec<(Op, String)>,
}

/// A parsed unified diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Patch {
	/// The file the headers name (`+++ b/…`, else `--- a/…`, else `diff
	/// --git`), `None` without headers or for `/dev/null` only.
	pub path:  Option<String>,
	/// The hunks.
	pub hunks: Vec<Hunk>,
}

/// A hunk body line by its marker (an empty line is empty context).
pub(crate) fn classify(line: &str) -> Option<(Op, &str)> {
	let op = match line.as_bytes().first() {
		None => return Some((Op::Ctx, "")),
		Some(b' ') => Op::Ctx,
		Some(b'+') => Op::Add,
		Some(b'-') => Op::Del,
		Some(_) => return None,
	};
	Some((op, &line[1..]))
}

/// A marked line outside a counted hunk: unknown markers read as context.
fn marked(line: &str) -> (Op, String) {
	classify(line).map_or_else(|| (Op::Ctx, line.to_owned()), |(op, t)| (op, t.to_owned()))
}

/// One file's parsed hunk as the surface's owned rendering model.
pub(crate) fn recorded_hunk(hunk: &stencil_diff::patch::PatchHunk<'_>) -> Hunk {
	use stencil_diff::patch::LineKind;

	Hunk {
		old_start: usize::try_from(hunk.old_start).unwrap_or(usize::MAX),
		new_start: usize::try_from(hunk.new_start).unwrap_or(usize::MAX),
		head:      std::str::from_utf8(hunk.context())
			.unwrap_or_default()
			.trim()
			.to_owned(),
		lines:     hunk
			.lines
			.iter()
			.map(|line| {
				let op = match line.kind {
					LineKind::Context => Op::Ctx,
					LineKind::Added => Op::Add,
					LineKind::Removed => Op::Del,
				};
				(op, String::from_utf8_lossy(line.text).into_owned())
			})
			.collect(),
	}
}

/// Adapts shared parsed hunks to the surface's rendering model.
pub fn parse(text: &str) -> Patch {
	use stencil_diff::patch::parse_patch;
	let files = parse_patch(text);
	let path = files
		.iter()
		.find_map(|file| file.path.as_deref())
		.map(|path| String::from_utf8_lossy(path).into_owned());
	let mut hunks: Vec<Hunk> = files
		.iter()
		.flat_map(|file| &file.hunks)
		.map(|parsed| {
			// A zero-length unified range names the line *before* the gap.
			// Direct hunks already use the first line on both sides.
			let mut h = recorded_hunk(parsed);
			if parsed.old_lines == 0 {
				h.old_start = h.old_start.saturating_add(1);
			}
			if parsed.new_lines == 0 {
				h.new_start = h.new_start.saturating_add(1);
			}
			h
		})
		.collect();
	if hunks.is_empty() {
		let lines: Vec<_> = text
			.lines()
			.filter(|line| {
				!["diff --git ", "index ", "--- a/", "+++ b/", "--- /dev/null", "+++ /dev/null"]
					.iter()
					.any(|prefix| line.starts_with(prefix))
			})
			.map(marked)
			.collect();
		if !lines.is_empty() {
			hunks.push(Hunk { old_start: 1, new_start: 1, head: String::new(), lines });
		}
	}
	Patch { path, hunks }
}

/// The `hunks` prop: `[{oldStart, newStart, lines}]`, each line with its
/// marker.
pub fn from_hunks(values: &[Value]) -> Vec<Hunk> {
	values
		.iter()
		.filter_map(|v| {
			let h = Props(v.as_object()?);
			let lines = h
				.arr("lines")
				.iter()
				.filter_map(Value::as_str)
				.filter(|l| !l.starts_with('\\'))
				.map(marked)
				.collect();
			Some(Hunk {
				old_start: h.count("oldStart").unwrap_or(1),
				new_start: h.count("newStart").unwrap_or(1),
				head: String::new(),
				lines,
			})
		})
		.collect()
}

/// One line of one side.
struct SideLine {
	/// Its text.
	text:  String,
	/// Its line number.
	num:   usize,
	/// Word emphasis.
	emph:  Vec<Range<usize>>,
	/// Highlighted spans, once landed.
	spans: Option<Spans>,
	/// The cells showing it, when drawn.
	cells: Option<Cells>,
}

/// A drawn line's number and text elements.
#[derive(Clone, Copy)]
struct Cells {
	/// `span.sf-dg`.
	num:  NodeId,
	/// The element holding the text: `span.sf-dt`, or unwrapped its
	/// `span.sf-dx`.
	text: NodeId,
}

/// Where each of `old`'s lines is in `new`: the lines of their longest
/// common head and tail (by text; a streamed change edits one stretch),
/// `None` for those between.
fn carried(old: &[SideLine], new: &[SideLine]) -> Vec<Option<usize>> {
	let head = old
		.iter()
		.zip(new)
		.take_while(|(a, b)| a.text == b.text)
		.count();
	let room = old.len().min(new.len()) - head;
	let tail = old
		.iter()
		.rev()
		.zip(new.iter().rev())
		.take(room)
		.take_while(|(a, b)| a.text == b.text)
		.count();
	(0..old.len())
		.map(|i| {
			if i < head {
				Some(i)
			} else if i >= old.len() - tail {
				Some(i + new.len() - old.len())
			} else {
				None
			}
		})
		.collect()
}

/// A diff row, by side-line index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
	/// A recorded patch's hunk range.
	Header(usize),
	/// A break between runs of recorded lines.
	Sep(usize),
	/// Context: old and new line.
	Ctx(usize, usize),
	/// Aligned removed and added lines of a change block.
	Change(Option<usize>, Option<usize>),
}

/// The render-ready diff.
#[derive(Default)]
struct Model {
	/// Old (0) and new (1) side lines.
	sides:   [Vec<SideLine>; 2],
	/// Aligned rows, including fold markers between hunks.
	rows:    Vec<Row>,
	/// Per hunk, the count of lines omitted before it. Transcript previews
	/// suppress the leading gap.
	gaps:    Vec<usize>,
	/// Per hunk, the header's trailing context (`fn main() {`).
	heads:   Vec<String>,
	/// Full `@@` ranges for a recorded review; transcript previews use fold rows
	/// alone.
	headers: Vec<String>,
	/// Selected hunk in a review.
	current: usize,
	/// Largest actual line number, even when successive patches revisit earlier
	/// lines.
	max_num: usize,
	/// Per side, each hunk's line range (highlight runs).
	runs:    [Vec<Range<usize>>; 2],
}

impl Model {
	/// Adds a line to `side`; returns its index.
	fn push(&mut self, side: usize, text: &str, num: usize) -> usize {
		self.sides[side].push(SideLine {
			text: text.to_owned(),
			num,
			emph: Vec::new(),
			spans: None,
			cells: None,
		});
		self.sides[side].len() - 1
	}

	/// The model of `hunks`.
	fn of(hunks: &[Hunk]) -> Self {
		Self::build(hunks, false)
	}

	fn build(hunks: &[Hunk], recorded: bool) -> Self {
		let mut m = Self::default();
		let mut end = [0; 2];
		for h in hunks {
			if recorded && h.lines.is_empty() {
				continue;
			}
			let k = m.heads.len();
			let starts = [m.sides[0].len(), m.sides[1].len()];
			// Line numbers carry the position: between hunks a quiet fold
			// marker counts the unchanged lines skipped.
			let mut num = [h.old_start, h.new_start];
			let header_at = m.rows.len();
			m.heads.push(h.head.clone());
			if !recorded && k > 0 {
				m.rows.push(Row::Sep(k));
			}
			if recorded {
				m.rows.push(Row::Header(k));
			}
			let mut i = 0;
			while i < h.lines.len() {
				if h.lines[i].0 == Op::Ctx {
					let text = &h.lines[i].1;
					let (o, n) = (m.push(0, text, num[0]), m.push(1, text, num[1]));
					num = num.map(|n| n.saturating_add(1));
					m.rows.push(Row::Ctx(o, n));
					i += 1;
					continue;
				}
				let end = h.lines[i..]
					.iter()
					.position(|(op, _)| *op == Op::Ctx)
					.map_or(h.lines.len(), |p| i + p);
				let block = &h.lines[i..end];
				let mut dels = Vec::new();
				for (_, text) in block.iter().filter(|(op, _)| *op == Op::Del) {
					let o = m.push(0, text, num[0]);
					num[0] = num[0].saturating_add(1);
					dels.push(o);
				}
				let mut adds = Vec::new();
				for (_, text) in block.iter().filter(|(op, _)| *op == Op::Add) {
					let n = m.push(1, text, num[1]);
					num[1] = num[1].saturating_add(1);
					adds.push(n);
				}
				for (&o, &n) in dels.iter().zip(&adds) {
					if let Some([eo, en]) =
						stencil_diff::emphasis(&m.sides[0][o].text, &m.sides[1][n].text)
					{
						m.sides[0][o].emph = eo;
						m.sides[1][n].emph = en;
					}
				}
				for j in 0..dels.len().max(adds.len()) {
					m.rows
						.push(Row::Change(dels.get(j).copied(), adds.get(j).copied()));
				}
				i = end;
			}
			if recorded {
				let counts = [0, 1].map(|s| m.sides[s].len() - starts[s]);
				// A zero-length range starts *after* its line; a nonempty one
				// starts at it.
				let starts = [h.old_start, h.new_start];
				let before = [0, 1].map(|s| starts[s].saturating_sub(usize::from(counts[s] > 0)));
				let skipped = [0, 1].map(|s| before[s].saturating_sub(end[s]));
				// Successive calls can edit unrelated or overlapping ranges.
				// Announce an omission only when both sides leave the same number
				// of lines unshown.
				let gap = if skipped[0] == skipped[1] {
					skipped[0]
				} else {
					0
				};
				m.gaps.push(gap);
				if gap > 0 {
					m.rows.insert(header_at, Row::Sep(k));
				}
				m.headers.push(format!(
					"@@ -{},{} +{},{} @@",
					h.old_start, counts[0], h.new_start, counts[1]
				));
				end = [0, 1].map(|s| before[s].saturating_add(counts[s]));
			} else {
				m.gaps.push(if k == 0 {
					0
				} else {
					h.old_start.saturating_sub(end[0])
				});
				end = num;
			}
			m.runs[0].push(starts[0]..m.sides[0].len());
			m.runs[1].push(starts[1]..m.sides[1].len());
			for (side, start) in starts.into_iter().enumerate() {
				if let Some(last) = m.sides[side][start..].last() {
					m.max_num = m.max_num.max(last.num);
				}
			}
		}
		m
	}

	/// Lex only the recorded text, restarting the grammar at each hunk boundary.
	fn highlight(&self, grammar: Grammar) -> Hl {
		let streams = [0, 1].map(|side| {
			self.runs[side]
				.iter()
				.map(|r| {
					self.sides[side][r.clone()]
						.iter()
						.map(|l| code::drawn(&l.text).to_owned())
						.collect()
				})
				.collect()
		});
		Hl::start(grammar, streams)
	}

	/// The [`code::Memo`] key of its highlight with `grammar`: each side's
	/// runs of drawn lines.
	fn key(&self, grammar: &Grammar) -> u64 {
		let [old, new] = self.sides.each_ref().map(|side| {
			side
				.iter()
				.map(|l| code::drawn(&l.text))
				.collect::<Vec<_>>()
		});
		code::memo_key(grammar, (&self.runs, old, new))
	}

	/// Row `line`'s content stamp: the texts it draws (a fold row its gap
	/// and head), what its height follows.
	fn stamp(&self, line: Line) -> u64 {
		let mut h = stencil_hash::hasher();
		if let Line::Sep(k) | Line::Header(k) = line {
			(self.gaps.get(k), self.heads.get(k)).hash(&mut h);
		}
		for (side, i) in line.lines().into_iter().flatten() {
			code::drawn(&self.sides[side][i].text).hash(&mut h);
		}
		h.finish()
	}

	/// The widest line number.
	fn max_num(&self) -> usize {
		self.max_num.max(1)
	}
}

/// The block's fixed elements.
#[derive(Clone, Copy)]
struct Dom {
	/// The rows' container.
	body: NodeId,
}

/// The drawn source (`text`, `hunks`).
type Source = (Option<String>, Option<Value>);

/// A drawn diff.
#[derive(Default)]
struct DiffState {
	/// Fixed elements.
	dom:      Option<Dom>,
	/// The source the model is of.
	source:   Source,
	/// The model.
	model:    Model,
	/// The path the headers named.
	parsed:   Option<String>,
	/// The path shown.
	path:     Option<String>,
	/// The grammar of the running or last highlight.
	grammar:  Option<Grammar>,
	/// The running highlight.
	hl:       Option<Hl>,
	/// Explicit or preferred layout; `None` follows the container query.
	mode:     Option<bool>,
	/// The layout drawn (`None`: none yet).
	split:    Option<bool>,
	/// Whether the rows drawn wrap long lines (`None`: none drawn yet).
	wrap:     Option<bool>,
	/// Unwrapped: the lines' sideways offset (CSS px, `--sf-dx`).
	dx:       f32,
	/// The widest line, in cells: what a split half must hold
	/// (`--sf-diff-cells`) and, unwrapped, where the sideways scroll stops.
	widest:   usize,
	/// Unwrapped: a cell's width (CSS px).
	cell:     f32,
	/// Unwrapped: a line's text box (`span.sf-dt`) width, as last measured
	/// under the pointer (CSS px).
	view:     f32,
	/// Columns per tab stop the rows were drawn with ([`Env::tab_width`]).
	///
	/// [`Env::tab_width`]: crate::Env::tab_width
	tab:      usize,
	/// What the rows' height estimates read ([`Self::estimate`]).
	geometry: Geometry,
	/// The layout must be taken again ([`draw`]): a new model, a new layout
	/// or rows discarded.
	stale:    bool,
	/// The layout's rows, in order: the engine's items of `dom.body`.
	layout:   Derived<Vec<Line>>,
	/// The revision of the model that these line indices can index.
	epoch:    Option<EpochId>,
	/// The items mounted (`rows`).
	window:   Range<usize>,
	/// The rows mounted, in item order (`window`): what each shows (in the
	/// model's line indices) and its element.
	rows:     Vec<(Line, NodeId)>,
	/// The node's `actions.line`; `None`: lines are not clickable.
	line_act: Option<String>,
}

/// What a row's height estimate reads ([`DiffState::estimate`]), in
/// window px.
#[derive(Clone, Copy, Default, PartialEq)]
struct Geometry {
	/// The body's width rows wrap in (0 unwrapped: a line per row).
	width: f32,
	/// A cell's width.
	cell:  f32,
	/// A line's height.
	line:  f32,
	/// A fold row's margins.
	sep:   f32,
}

impl DiffState {
	/// Only the layout indexing the current model. An auto layout may not
	/// have been chosen yet, or a new model may be awaiting layout.
	fn lines(&self) -> &[Line] {
		self
			.epoch
			.and_then(|epoch| self.layout.get(epoch))
			.map_or(&[], Vec::as_slice)
	}

	/// Takes `model` for the drawn one ([`Self::model`]): each side's lines
	/// both share ([`carried`]) keep their spans and cells (their number and
	/// emphasis repainted where those changed), and the rows drawing only such
	/// lines are kept for [`draw`] in the new model's indices; the others are
	/// removed. The layout, in the old model's indices, goes until [`draw`]
	/// takes it again: nothing reads it meanwhile ([`Self::set_geometry`]).
	fn renew(&mut self, ui: &mut Document, model: Model) {
		self.layout.clear();
		self.stale = true;
		let old = std::mem::replace(&mut self.model, model);
		let new = &mut self.model;
		let maps = [0, 1].map(|side| carried(&old.sides[side], &new.sides[side]));
		for (side, lines) in old.sides.into_iter().enumerate() {
			for (line, &at) in lines.into_iter().zip(&maps[side]) {
				let Some(n) = at else {
					continue;
				};
				let to = &mut new.sides[side][n];
				to.spans = line.spans;
				let Some(cells) = line.cells else {
					continue;
				};
				if to.num != line.num {
					ui.set_text(cells.num, to.num.format_into(&mut NumBuffer::new()));
				}
				if to.emph != line.emph {
					code::paint_line(ui, cells.text, &to.text, to.spans.as_ref(), &to.emph);
				}
				to.cells = Some(cells);
			}
		}
		let map = |side: usize, i: usize| maps[side][i];
		for (line, el) in std::mem::take(&mut self.rows) {
			let moved = match line {
				Line::Empty => Some(line),
				// A recorded review's rows: rebuilt rather than guessed at.
				Line::Header(_) | Line::ReviewCtx(..) => None,
				Line::Sep(k) => {
					let same =
						new.gaps.get(k) == old.gaps.get(k) && new.heads.get(k) == old.heads.get(k);
					same.then_some(line)
				},
				Line::One(class, side, i) => map(side, i).map(|n| Line::One(class, side, n)),
				Line::Ctx(o, n) => map(0, o).zip(map(1, n)).map(|(o, n)| Line::Ctx(o, n)),
				Line::Pair(change, o, n) => match (o.map(|o| map(0, o)), n.map(|n| map(1, n))) {
					(Some(None), _) | (_, Some(None)) => None,
					(o, n) => Some(Line::Pair(change, o.flatten(), n.flatten())),
				},
			};
			if let Some(line) = moved {
				self.rows.push((line, el));
				continue;
			}
			// Lines it drew that carried over point into it: it goes.
			for (side, i) in line.lines().into_iter().flatten() {
				if let Some(n) = map(side, i) {
					new.sides[side][n].cells = None;
				}
			}
			ui.remove(el);
		}
	}

	/// Removes every mounted row: the next [`draw`] builds them anew, for
	/// what changed every row's look (the tab width, the grammar).
	fn discard(&mut self, ui: &mut Document) {
		for (_, el) in self.rows.drain(..) {
			ui.remove(el);
		}
		if let Some(dom) = self.dom {
			ui.set_mounted_items(dom.body, 0, &[]);
		}
		self.window = 0..0;
		for l in self.model.sides.iter_mut().flatten() {
			l.cells = None;
		}
		self.stale = true;
	}

	/// The height row `line` stands in at until laid out: a line per row
	/// unwrapped, else its text's wrapped lines at the body's width (a
	/// split half's for a pair, the taller half's); a fold row its line and
	/// margins.
	fn estimate(&self, line: Line) -> f32 {
		let g = self.geometry;
		let rows = match line {
			Line::Empty | Line::Header(_) => 1,
			Line::Sep(_) => {
				return g.line
					+ if self.model.headers.is_empty() {
						g.sep
					} else {
						0.0
					};
			},
			Line::One(..) | Line::Ctx(..) | Line::ReviewCtx(..) | Line::Pair(..)
				if g.width <= 0.0 || g.cell <= 0.0 =>
			{
				1
			},
			Line::One(..) | Line::Ctx(..) | Line::ReviewCtx(..) | Line::Pair(..) => {
				let halves = if matches!(line, Line::Pair(..)) {
					2.0
				} else {
					1.0
				};
				#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "columns")]
				let cells = (g.width / halves / g.cell).floor().max(0.0) as usize;
				let digits = code::digits(self.model.max_num());
				let gutters = if self.model.headers.is_empty() {
					digits + ROW_CELLS
				} else {
					// The review has a 34px minimum gutter (two in unified), a
					// 20px marker and 14px trailing padding, per
					// work-review-patch.css.
					#[expect(clippy::cast_precision_loss, reason = "digit count")]
					let gutter = (digits as f32 * g.cell + 16.0).max(34.0);
					#[expect(
						clippy::cast_sign_loss,
						clippy::cast_possible_truncation,
						reason = "column count"
					)]
					let chrome = ((gutter * (2.0 / halves) + 34.0) / g.cell).ceil() as usize;
					chrome
				};
				let cols = cells.saturating_sub(gutters).max(1);
				line
					.lines()
					.into_iter()
					.flatten()
					.map(|(side, i)| {
						width(code::drawn(&self.model.sides[side][i].text), self.tab)
							.div_ceil(cols)
							.max(1)
					})
					.max()
					.unwrap_or(1)
			},
		};
		#[expect(clippy::cast_precision_loss, reason = "wrapped row counts")]
		let px = rows as f32 * g.line;
		px
	}

	/// Takes `geometry` for the estimates: a change estimates every row
	/// again (laid-out rows keep their extents, inexact until laid out
	/// again).
	fn set_geometry(&mut self, ui: &mut Document, body: NodeId, geometry: Geometry) {
		if self.geometry == geometry {
			return;
		}
		self.geometry = geometry;
		ui.constrain_items(body, geometry.width, geometry.line);
		for &line in self.lines() {
			ui.set_item_estimate(body, line.key(), self.estimate(line));
		}
	}

	/// Hands the layout's rows to the engine as `body`'s items: a row keeps
	/// its laid-out extent until its text changes; one never laid out is
	/// estimated ([`Self::estimate`]).
	fn sync_items(&self, ui: &mut Document, body: NodeId) {
		let lines = self.lines();
		ui.sync_items(
			body,
			stencil_ui::ItemSelection::Stored,
			lines
				.iter()
				.map(|&line| (line.key(), self.model.stamp(line))),
			|i, _| self.estimate(lines[i]),
		);
	}

	/// The rows to mount: the engine's wanted ones for `body`, within the
	/// layout.
	fn window_wanted(&self, ui: &stencil_ui::Document, body: NodeId) -> Range<usize> {
		let n = self.lines().len();
		let wanted = ui.wanted_items(body);
		wanted.start.min(n)..wanted.end.min(n)
	}

	/// Mounts exactly the rows of `window` (reusing mounted ones that still
	/// show what they should, building the rest). The engine is told (and
	/// lays the body out again) only when the rows or their window changed.
	/// Without a layout of the current model (a new model or rows discarded
	/// since, the demand arriving before the next [`draw`]) it mounts
	/// nothing and leaves the layout due: rows are never read off a layout
	/// of another revision.
	fn sync_rows(&mut self, ui: &mut stencil_ui::Document, dom: Dom, window: Range<usize>) {
		let look = Look { tab: self.tab, wrap: self.wrap.unwrap_or(true) };
		let Some(lines) = self.epoch.and_then(|epoch| self.layout.get(epoch)) else {
			self.stale = true;
			return;
		};
		let band = ui.item_band(dom.body, window.clone());
		let wanted = || band.indices().map(|i| lines[i]);
		let mut kept: HashMap<Line, NodeId> = std::mem::take(&mut self.rows).into_iter().collect();
		let reused: Vec<Option<NodeId>> = wanted().map(|l| kept.remove(&l)).collect();
		let m = &mut self.model;
		// Gone before any row is built: a line a new row draws may have been
		// drawn by one of these.
		for (gone, el) in kept {
			for (side, i) in gone.lines().into_iter().flatten() {
				m.sides[side][i].cells = None;
			}
			ui.remove(el);
		}
		let els: Vec<NodeId> = wanted()
			.zip(reused)
			.map(|(l, el)| el.unwrap_or_else(|| build_row(ui, m, l, look)))
			.collect();
		band.place(ui, &els);
		for i in ui.missing_item_texts(dom.body) {
			let text = match lines[i] {
				Line::Empty => Rc::from(tr!("diff.no_changes").as_ref()),
				Line::Header(h) => Rc::from(format!("{}{}", m.headers[h], m.heads[h])),
				Line::Sep(h) if !m.headers.is_empty() => {
					Rc::from(format!("⋯  {}", tr!("work_review_patch.lines", count = m.gaps[h])))
				},
				Line::Sep(_) => {
					ui.exclude_item_from_copy(dom.body, i);
					continue;
				},
				Line::One(_, side, k) => Rc::from(code::drawn(&m.sides[side][k].text)),
				Line::Ctx(_, k) | Line::ReviewCtx(_, k) => Rc::from(code::drawn(&m.sides[1][k].text)),
				Line::Pair(_, a, b) => match (a, b) {
					(Some(a), Some(b)) => Rc::from(format!(
						"{}\n{}",
						code::drawn(&m.sides[0][a].text),
						code::drawn(&m.sides[1][b].text)
					)),
					(Some(a), None) => Rc::from(code::drawn(&m.sides[0][a].text)),
					(None, Some(b)) => Rc::from(code::drawn(&m.sides[1][b].text)),
					(None, None) => Rc::from(""),
				},
			};
			ui.set_item_text(dom.body, i, text, false);
		}
		self.rows = wanted().zip(els).collect();
		self.window = window;
	}
}

impl Lit for DiffState {
	fn hl(&mut self) -> &mut Option<Hl> {
		&mut self.hl
	}

	fn land(&mut self, ui: &mut Document, stream: usize, line: usize, spans: Spans) {
		let Some(l) = self
			.model
			.sides
			.get_mut(stream)
			.and_then(|s| s.get_mut(line))
		else {
			return;
		};
		if l.spans.as_ref() == Some(&spans) {
			return;
		}
		l.spans = Some(spans);
		if let Some(cells) = l.cells {
			code::paint_line(ui, cells.text, &l.text, l.spans.as_ref(), &l.emph);
		}
	}
}

/// Appends a `tag` with `class` to `parent`.
fn el(ui: &mut stencil_ui::Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let e = ui.create(tag);
	ui.add_class(e, class);
	ui.append(parent, e);
	e
}

/// Mounts the fixed elements into `root`.
fn build(ui: &mut Document, root: NodeId) -> Dom {
	let body = el(ui, root, Tag::Div, "sf-diff-body");
	Dom { body }
}

/// How rows draw: tab stops every `tab` columns, long lines wrapping or
/// not.
#[derive(Clone, Copy)]
struct Look {
	/// Columns per tab stop.
	tab:  usize,
	/// Long lines wrap.
	wrap: bool,
}

/// One aligned number cell, left blank when the line exists only on the other
/// side.
fn gutter(ui: &mut stencil_ui::Document, row: NodeId, num: Option<usize>) -> NodeId {
	let g = el(ui, row, Tag::Span, "sf-dg");
	ui.set_attr(g, "aria-hidden", "true");
	if let Some(n) = num {
		ui.append_text(g, n.format_into(&mut NumBuffer::new()));
	}
	g
}

/// A single numbered gutter, or the two aligned old/new gutters of a unified
/// review.
enum Gutters {
	Single,
	Old,
	New(Option<usize>),
}

/// Draws the line's numbers, marker and text, returning its retained cells.
fn cells(
	ui: &mut stencil_ui::Document,
	row: NodeId,
	marker: &str,
	line: &SideLine,
	look: Look,
	gutters: Gutters,
) -> Cells {
	let Look { tab, wrap } = look;
	if let Gutters::New(old) = gutters {
		gutter(ui, row, old);
	}
	let g = gutter(ui, row, Some(line.num));
	if matches!(gutters, Gutters::Old) {
		gutter(ui, row, None);
	}
	let m = el(ui, row, Tag::Span, "sf-dm");
	ui.set_attr(m, "aria-hidden", "true");
	ui.append_text(m, marker);
	let mut t = el(ui, row, Tag::Span, "sf-dt");
	if !wrap {
		t = el(ui, t, Tag::Span, "sf-dx");
	}
	code::paint_line(ui, t, &line.text, line.spans.as_ref(), &line.emph);
	// Changed lines: faint guides every indent unit through the leading
	// whitespace (omp's `····` dots).
	if marker != " "
		&& let Some((width, unit)) = indent(&line.text, tab)
	{
		ui.add_class(t, "ind");
		ui.style(t).var("--ind", width).var("--ind-unit", unit);
	}
	Cells { num: g, text: t }
}

/// The leading whitespace of `text` in cells (a tab advances to the next
/// stop of every `tab` cells) and its indent unit (`tab` with tabs, 4 for a
/// multiple of 4 spaces, else 2); `None` without any.
fn indent(text: &str, tab: usize) -> Option<(usize, usize)> {
	let (mut width, mut tabs) = (0, false);
	for b in text.bytes() {
		match b {
			b' ' => width += 1,
			b'\t' => {
				width = (width / tab + 1) * tab;
				tabs = true;
			},
			_ => break,
		}
	}
	let unit = if tabs {
		tab
	} else if width.is_multiple_of(4) {
		4
	} else {
		2
	};
	(width >= 2).then_some((width, unit))
}

/// The fold row between two hunks: `⋯ N unchanged lines` (just `⋯` when the
/// gap is unknown or empty), and the enclosing function on the right.
fn sep(ui: &mut stencil_ui::Document, gap: usize, head: &str) -> NodeId {
	let row = ui.create(Tag::Div);
	ui.add_class(row, "sf-dsep");
	ui.set_attr(row, "aria-hidden", "true");
	ui.append_text(row, &gap_label(gap));
	if !head.is_empty() {
		let f = el(ui, row, Tag::Span, "fn");
		ui.append_text(f, head);
	}
	row
}

fn gap_label(gap: usize) -> String {
	match gap {
		0 => String::from("⋯"),
		1 => tr!("page.diff_gap", count = 1),
		n => tr!("diff.unchanged_lines", count = n),
	}
}

/// One side of a split row: `(side, line)` or the hatched empty side.
fn half(
	ui: &mut stencil_ui::Document,
	row: NodeId,
	model: &mut Model,
	at: Option<(usize, usize)>,
	class: &str,
	look: Look,
) {
	let h = el(ui, row, Tag::Div, "sf-dl");
	ui.add_class(h, "half");
	let Some((side, i)) = at else {
		ui.add_class(h, "nil");
		ui.set_attr(h, "aria-hidden", "true");
		return;
	};
	ui.add_class(h, class);
	let c = cells(ui, h, marker(class), &model.sides[side][i], look, Gutters::Single);
	model.sides[side][i].cells = Some(c);
}

/// The marker cell of a line of class `class` (`add`, `del`, `ctx`).
fn marker(class: &str) -> &'static str {
	match class {
		"add" => "+",
		"del" => "−",
		_ => " ",
	}
}

/// One DOM row of a layout.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Line {
	/// A recorded hunk range (not a fold).
	Header(usize),
	/// A unified recorded context line, showing both numbers.
	ReviewCtx(usize, usize),
	/// "No changes", for a diff without rows.
	Empty,
	/// Hunk `n`'s fold row.
	Sep(usize),
	/// Unified: line `.2` of side `.1`, class `.0` (`del`, `add`; a
	/// [`Line::Ctx`] draws as `ctx`).
	One(&'static str, usize, usize),
	/// Unified: a context line, old `.0` and new `.1`, numbered by its new
	/// line.
	Ctx(usize, usize),
	/// Split: the old and new halves (`None`: the blank side), a change
	/// (`del` | `add`) or context.
	Pair(bool, Option<usize>, Option<usize>),
}

impl Line {
	/// The row's engine item key: what it draws, in the model's line
	/// indices (unique within a layout).
	fn key(self) -> u64 {
		let at = |i: Option<usize>| i.map_or(0, |i| i as u64 + 1);
		match self {
			Self::Empty => 0,
			Self::Sep(k) => KEY_SEP | k as u64,
			Self::Header(k) => (1 << 58) | k as u64,
			Self::Ctx(_, n) | Self::ReviewCtx(_, n) => KEY_ONE | (1 << 40) | n as u64,
			Self::One(_, side, i) => KEY_ONE | ((side as u64) << 40) | i as u64,
			Self::Pair(change, o, n) => {
				KEY_PAIR | if change { KEY_CHANGE } else { 0 } | (at(o) << 29) | at(n)
			},
		}
	}

	/// The `(side, index)` of the lines the row draws.
	fn lines(self) -> [Option<(usize, usize)>; 2] {
		match self {
			Self::Empty | Self::Sep(_) | Self::Header(_) => [None, None],
			Self::Ctx(_, n) | Self::ReviewCtx(_, n) => [Some((1, n)), None],
			Self::One(_, side, i) => [Some((side, i)), None],
			Self::Pair(_, o, n) => [o.map(|o| (0, o)), n.map(|n| (1, n))],
		}
	}
}

/// Maps the shared visual layout to the surface's retained DOM row keys.
fn lines(model: &Model, split: bool) -> Vec<Line> {
	use stencil_diff::layout::{self, Kind, Side, Vis};

	let rows = &model.rows;
	let input: Vec<_> = rows
		.iter()
		.map(|row| match row {
			Row::Sep(_) | Row::Header(_) => layout::Row { kind: Kind::Hunk, old: false, new: false },
			Row::Ctx(..) => layout::Row { kind: Kind::Context, old: true, new: true },
			Row::Change(old, new) => {
				layout::Row { kind: Kind::Change, old: old.is_some(), new: new.is_some() }
			},
		})
		.collect();
	let layout = if split {
		layout::split(&input)
	} else {
		layout::unified(&input)
	};
	// The layout only names rows of its input, each as what it is; a visual
	// row that names none (or none of that shape) draws nothing rather than
	// a line of another row.
	layout
		.vis
		.into_iter()
		.filter_map(|vis| match vis {
			Vis::Hunk { row, .. } => match rows.get(row)? {
				&Row::Sep(k) => Some(Line::Sep(k)),
				&Row::Header(k) => Some(Line::Header(k)),
				_ => None,
			},
			Vis::Line { row, side } => match (*rows.get(row)?, side) {
				(Row::Ctx(o, n), _) if !model.headers.is_empty() => Some(Line::ReviewCtx(o, n)),
				(Row::Ctx(o, n), _) => Some(Line::Ctx(o, n)),
				(Row::Change(Some(o), _), Side::Old) => Some(Line::One("del", 0, o)),
				(Row::Change(_, Some(n)), Side::New) => Some(Line::One("add", 1, n)),
				_ => None,
			},
			Vis::Pair { row } => match *rows.get(row)? {
				Row::Ctx(o, n) => Some(Line::Pair(false, Some(o), Some(n))),
				Row::Change(o, n) => Some(Line::Pair(true, o, n)),
				Row::Sep(_) | Row::Header(_) => None,
			},
			_ => None,
		})
		.collect()
}

/// Builds the row drawing `line` (detached: [`DiffState::sync_rows`] places
/// it), recording its cells on the lines it draws.
fn build_row(ui: &mut stencil_ui::Document, m: &mut Model, line: Line, look: Look) -> NodeId {
	let row = |ui: &mut stencil_ui::Document, class: &str| {
		let r = ui.create(Tag::Div);
		ui.add_class(r, class);
		r
	};
	match line {
		Line::Empty => {
			let r = row(ui, "sf-diff-empty");
			ui.append_text(r, &tr!("diff.no_changes"));
			r
		},
		Line::Header(h) => {
			let r = row(ui, "sf-wr-hunk");
			ui.toggle_class(r, "cur", h == m.current);
			let range = el(ui, r, Tag::Span, "kd-hh");
			ui.append_text(range, &m.headers[h]);
			if !m.heads[h].is_empty() {
				let context = el(ui, r, Tag::Span, "kd-hx");
				ui.append_text(context, &m.heads[h]);
			}
			r
		},
		Line::Sep(h) if !m.headers.is_empty() => {
			let r = row(ui, "sf-wr-gap");
			ui.append_text(r, &format!("⋯  {}", tr!("work_review_patch.lines", count = m.gaps[h])));
			r
		},
		Line::ReviewCtx(o, n) => {
			let r = row(ui, "sf-dl");
			ui.add_class(r, "ctx");
			let c = cells(ui, r, " ", &m.sides[1][n], look, Gutters::New(Some(m.sides[0][o].num)));
			m.sides[1][n].cells = Some(c);
			r
		},
		Line::Sep(h) => sep(ui, m.gaps[h], &m.heads[h]),
		Line::Ctx(_, n) => build_row(ui, m, Line::One("ctx", 1, n), look),
		Line::One(class, side, i) => {
			let r = row(ui, "sf-dl");
			ui.add_class(r, class);
			let gutters = if m.headers.is_empty() {
				Gutters::Single
			} else if side == 0 {
				Gutters::Old
			} else {
				Gutters::New(None)
			};
			let c = cells(ui, r, marker(class), &m.sides[side][i], look, gutters);
			m.sides[side][i].cells = Some(c);
			r
		},
		Line::Pair(change, o, n) => {
			let (old, new) = if change {
				("del", "add")
			} else {
				("ctx", "ctx")
			};
			let r = row(ui, "sf-dr");
			half(ui, r, m, o.map(|o| (0, o)), old, look);
			half(ui, r, m, n.map(|n| (1, n)), new, look);
			r
		},
	}
}

/// Takes the rows of the unified or split layout as the body's items and
/// mounts the window the engine last wanted of them: rows still showing
/// what they should ([`DiffState::renew`]) stay, the rest are built.
fn draw(ui: &mut Document, s: &mut DiffState, dom: Dom, split: bool) {
	if !s.stale && s.split == Some(split) {
		return;
	}
	let mut layout = lines(&s.model, split);
	if layout.is_empty() {
		layout.push(Line::Empty);
	}
	// A model drawn before it was given a revision gets an identity of its
	// own, which no other model's layout can carry.
	let epoch = *s
		.epoch
		.get_or_insert_with(|| EpochId::new(InstanceUid::fresh(), 0));
	s.layout.set(epoch, layout);
	s.sync_items(ui, dom.body);
	s.split = Some(split);
	s.stale = false;
	let window = s.window_wanted(ui, dom.body);
	s.sync_rows(ui, dom, window);
}

/// The text element drawing find occurrence `nth` of `query` and the
/// occurrence's number within it, counted in the lines' drawn text in row
/// order (the last occurrence when the text holds fewer); `Err` with where
/// its row will be (viewport px) while it is not mounted: the host scrolls
/// there and the rows follow the clip viewport as ever. `None` when the
/// lines hold no occurrence.
pub(crate) fn reveal_hit(
	cx: &mut Cx<'_>,
	node: &Node,
	m: &Mounted,
	query: &Query,
	nth: usize,
) -> Option<Result<(NodeId, usize), gfx::Rect>> {
	let s = m.get::<DiffState>()?;
	let body = s.dom?.body;
	let (mut before, mut last) = (0, None);
	let mut target = None;
	'rows: for (at, line) in s.layout.get(cx.doc().node_epoch(node))?.iter().enumerate() {
		for (side, i) in line.lines().into_iter().flatten() {
			let n = query
				.find_in(code::drawn(&s.model.sides[side][i].text))
				.count();
			if n == 0 {
				continue;
			}
			if nth < before + n {
				target = Some((at, side, i, nth - before));
				break 'rows;
			}
			last = Some((at, side, i, n - 1));
			before += n;
		}
	}
	let (at, side, i, nth) = target.or(last)?;
	if let Some(cells) = s.model.sides[side][i].cells {
		return Some(Ok((cells.text, nth)));
	}
	let r = cx.ui.rect(body).raw();
	let top = cx.ui.item_top(body, at);
	let h = cx.ui.item_extent(body, at).px;
	Some(Err(gfx::Rect::from_origin_size(
		r.origin() + gfx::Vec2::new(0.0, top),
		gfx::Size::new(r.w, h.max(1.0)),
	)))
}

/// Builds or patches a `diff` node (see the module docs). What it derives
/// is keyed by the node's revision ([`DiffState::epoch`]), not by why it is
/// called.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, _pass: Pass) {
	sync(cx, node, m);
}

/// Brings the model, look and layout up to the node's revision.
fn sync(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let epoch = cx.doc().node_epoch(node);
	let p = Props(node.props());
	let root = m.el;
	let ui = &mut *cx.ui;
	let s = m.state::<DiffState>();
	let fresh = s.dom.is_none();
	let new_revision = s.epoch != Some(epoch);
	if !new_revision && !cx.st.look.force {
		return;
	}
	s.epoch = Some(epoch);
	s.stale |= new_revision;
	s.line_act = p
		.obj("actions")
		.and_then(|a| a.str("line"))
		.map(str::to_owned);
	ui.toggle_class(root, "sf-line-act", s.line_act.is_some());
	let dom = *s.dom.get_or_insert_with(|| build(ui, root));
	cx.st.track_items(dom.body);
	let (text, hunks) = (p.str("text"), p.get("hunks").filter(|h| h.is_array()));
	let changed = new_revision && (text != s.source.0.as_deref() || hunks != s.source.1.as_ref());
	if changed {
		let source: Source = (text.map(str::to_owned), hunks.cloned());
		let (parsed, hunks) = match &source {
			(_, Some(Value::Array(hunks))) => (None, from_hunks(hunks)),
			(text, _) => {
				let patch = parse(text.as_deref().unwrap_or_default());
				(patch.path, patch.hunks)
			},
		};
		s.renew(ui, Model::of(&hunks));
		s.parsed = parsed;
		s.source = source;
	}
	let tab = usize::from(cx.env.tab_width.max(1));
	if s.tab != tab {
		s.tab = tab;
		s.discard(ui);
	}
	let wrap = p.bool("wrap").unwrap_or(true);
	if s.wrap != Some(wrap) {
		s.wrap = Some(wrap);
		ui.toggle_class(root, "nowrap", !wrap);
		s.dx = 0.0;
		ui.style(root).var("--sf-dx", Length::Px(0.0));
		s.discard(ui);
	}
	if s.stale || changed {
		s.widest = s
			.model
			.sides
			.iter()
			.flatten()
			.map(|l| width(code::drawn(&l.text), tab))
			.max()
			.unwrap_or(0);
		// Auto lays the rows side by side only where a half holds the widest
		// one unwrapped (content.css).
		#[expect(clippy::cast_precision_loss, reason = "a line's cells")]
		let cells = (s.widest + code::digits(s.model.max_num()) + ROW_CELLS) as f32;
		ui.style(root).var("--sf-diff-cells", cells);
	}
	s.cell = cx.st.css(cx.env.cell.w);
	let width = ui.client_size(dom.body).w;
	let width = if width > 0.0 { width } else { ui.viewport.w };
	s.set_geometry(ui, dom.body, geometry(cx.st, cx.env.cell.w, width, wrap));
	// The path only picks the grammar: the enclosing card's head names it.
	s.path = p
		.str("path")
		.filter(|x| !x.is_empty())
		.map(str::to_owned)
		.or_else(|| s.parsed.clone());
	let grammar = p
		.str("lang")
		.filter(|l| !l.is_empty())
		.map(|l| Grammar::Name(l.to_owned()))
		.or_else(|| s.path.clone().map(Grammar::Path));
	let mut started = None;
	if changed || grammar != s.grammar {
		s.hl = None;
		if grammar != s.grammar {
			// Another grammar: the spans carried and the rows showing them are
			// stale.
			for l in s.model.sides.iter_mut().flatten() {
				l.spans = None;
			}
			s.discard(ui);
		}
		// Scrolled back in, or shown again: the spans a block of these lines
		// left as it unmounted.
		let kept = grammar
			.as_ref()
			.filter(|_| fresh)
			.and_then(|g| code::recall(s.model.key(g)))
			.filter(|kept| kept.len() == s.model.sides.iter().map(Vec::len).sum::<usize>());
		if let Some(kept) = kept {
			for (l, spans) in s.model.sides.iter_mut().flatten().zip(kept) {
				l.spans = Some(spans);
			}
		} else if let Some(g) = &grammar {
			let hl = s.model.highlight(g.clone());
			started = Some(hl.generation());
			s.hl = Some(hl);
		}
		s.grammar = grammar;
	}
	#[expect(clippy::cast_precision_loss, reason = "a digit count")]
	let gutter = code::digits(s.model.max_num()) as f32 * cx.env.cell.w;
	ui.style(dom.body)
		.var("--sf-gw", Length::Px(cx.st.css(gutter)));
	s.mode = match p.str("mode") {
		Some("unified") => Some(false),
		Some("split") => Some(true),
		// Absent or `auto`: the user's Edits setting (Env::split_diffs).
		_ => (!cx.env.split_diffs).then_some(false),
	};
	ui.toggle_class(root, "auto", s.mode.is_none());
	ui.toggle_class(root, "split", s.mode == Some(true));
	// Auto keeps a diff still arriving unified (content.css): its lines so
	// far cannot tell whether side by side will fit.
	ui.toggle_class(root, "streaming", p.flag("stream"));
	// Auto needs the body's resolved style, not the previous row layout.
	if let Some(split) = s.mode {
		draw(ui, s, dom, split);
	}
	// Follow the engine's wanted rows, their extents and the wrap width.
	m.fit =
		Some(FitWhen { resize: true, box_size: true, items: Some(dom.body), ..FitWhen::default() });
	if fresh {
		let key = node.id().to_owned();
		cx.on(root, EventKind::Wheel, move |st: &mut State, ui, ev| {
			if let Some(m) = st.nodes.get_mut(&key) {
				pan(ui, m.el, m.state::<DiffState>(), ev);
			}
		});
		// Captured: a line's action goes ahead of the diff's own `click`.
		let key = node.id().to_owned();
		cx.on_capture(root, EventKind::Click, move |st: &mut State, ui, ev| {
			let opted = st
				.nodes
				.get_mut(&key)
				.is_some_and(|m| m.state::<DiffState>().line_act.is_some());
			if !opted || st.link_click(ui, ev).is_some() || view::click_selected(ui) {
				return;
			}
			let Some(m) = st.nodes.get_mut(&key) else {
				return;
			};
			let root = m.el;
			let Some((act, fields)) = line_click(ui, root, m.state::<DiffState>(), ev) else {
				return;
			};
			ev.stop();
			view::queue_line(st, ui, &key, &act, fields, ev.mods);
		});
	}
	if let Some(epoch) = started {
		code::poll::<DiffState>(cx.ui, Rc::downgrade(cx.rc), root, node.id().to_owned(), epoch);
	}
}

/// The `actions.line` act and the line fields (`side`, `old`, `new`) of a
/// click on a line (`docs/src/elements/text.md`). `None` off a line, on a
/// blank split half, or without `actions.line`.
fn line_click(
	ui: &Document,
	root: NodeId,
	s: &DiffState,
	ev: &Event,
) -> Option<(String, Map<String, Value>)> {
	let act = s.line_act.as_ref()?;
	let dl = ui
		.inclusive_ancestors(ev.target)
		.take_while(|&n| n != root)
		.find(|&n| ui.has_class(n, "sf-dl"))?;
	if ui.has_class(dl, "nil") {
		return None;
	}
	let (row, half) = if ui.has_class(dl, "half") {
		let row = ui.parent(dl)?;
		(row, ui.children(row).iter().position(|&c| c == dl))
	} else {
		(dl, None)
	};
	let line = s.rows.iter().find(|&&(_, n)| n == row)?.0;
	let num = |side: usize, i: usize| s.model.sides[side][i].num;
	let (side, old, new) = match (line, half) {
		(Line::One(_, 0, o), _) => ("old", Some(num(0, o)), None),
		(Line::One(_, _, n), _) => ("new", None, Some(num(1, n))),
		(Line::Ctx(o, n) | Line::ReviewCtx(o, n), _) => ("new", Some(num(0, o)), Some(num(1, n))),
		(Line::Pair(false, Some(o), Some(n)), Some(h)) => {
			(if h == 0 { "old" } else { "new" }, Some(num(0, o)), Some(num(1, n)))
		},
		(Line::Pair(true, Some(o), _), Some(0)) => ("old", Some(num(0, o)), None),
		(Line::Pair(true, _, Some(n)), Some(1)) => ("new", None, Some(num(1, n))),
		_ => return None,
	};
	let mut fields = Map::new();
	fields.insert("side".into(), side.into());
	if let Some(old) = old {
		fields.insert("old".into(), old.into());
	}
	if let Some(new) = new {
		fields.insert("new".into(), new.into());
	}
	Some((act.clone(), fields))
}

/// The cells `text` takes, a tab advancing to the next stop of every `tab`.
fn width(text: &str, tab: usize) -> usize {
	text.chars().fold(0, |w, c| {
		if c == '\t' {
			(w / tab + 1) * tab
		} else {
			w + 1
		}
	})
}

/// Unwrapped: a sideways wheel (or Shift+wheel) over the block at `root`
/// shifts every row's text by the same offset, up to the widest line's end.
/// A sideways scroll the lines cannot take (at either end) is left alone, so
/// it can become a back / forward swipe; a vertical one scrolls as ever.
fn pan(ui: &mut Document, root: NodeId, s: &mut DiffState, ev: &mut Event) {
	if s.wrap != Some(false) {
		return;
	}
	let (dx, dy) = (ev.delta.x, ev.delta.y);
	let sideways = dx != 0.0;
	let dx = if ev.mods.shift && dx == 0.0 { dy } else { dx };
	if dx == 0.0 || (dx.abs() < dy.abs() && !ev.mods.shift) {
		return;
	}
	// The text box under the pointer (each row's is as wide in a layout).
	let mut at = Some(ev.target);
	while let Some(n) = at.filter(|&n| n != root) {
		if ui.has_class(n, "sf-dl") && !ui.has_class(n, "nil") {
			if let Some(&t) = ui.children(n).last() {
				s.view = ui.client_size(t).w;
			}
			break;
		}
		at = ui.parent(n);
	}
	if s.view <= 0.0 {
		return;
	}
	// The text box's right padding stays past the widest line's end.
	#[expect(clippy::cast_precision_loss, reason = "a line's cells")]
	let max = (s.widest as f32).mul_add(s.cell, PAN_PAD - s.view).max(0.0);
	let x = (s.dx + dx).clamp(0.0, max);
	if (x - s.dx).abs() < 0.5 {
		if !sideways {
			ev.prevent();
		}
		return;
	}
	ev.prevent();
	s.dx = x;
	ui.style(root).var("--sf-dx", Length::Px(x));
}

/// Mount an immutable unified patch in an ordinary document, without a protocol
/// node.
pub fn mount_patch(
	ui: &mut Document,
	root: NodeId,
	source: &str,
	font: u16,
	size: gfx::Size,
	tab: u8,
) {
	use std::cell::RefCell;
	let patch = parse(source);
	let dom = build(ui, root);
	let (cell, line) = (size.w, size.h);
	let tab = tab.max(1);
	ui.add_class(root, "sf-region");
	ui.add_class(root, "sf-diff");
	ui.style(root)
		.var("--sf-fs", Length::Px(f32::from(font)))
		.var("--sf-cw", Length::Px(cell))
		.var("--sf-lh", Length::Px(line))
		.var("--sf-tab", tab);
	let model = Model::of(&patch.hunks);
	let hl = patch.path.map(|path| model.highlight(Grammar::Path(path)));
	let mut s = DiffState {
		dom: Some(dom),
		model,
		hl,
		cell,
		tab: usize::from(tab),
		wrap: Some(true),
		geometry: Geometry { cell, line, width: 0.0, sep: SEP_MARGINS },
		epoch: Some(EpochId::new(InstanceUid::fresh(), 0)),
		..Default::default()
	};
	ui.style(dom.body)
		.var("--sf-gw", Length::Px(code::digits(s.model.max_num()) as f32 * cell));
	draw(ui, &mut s, dom, false);
	let state = Rc::new(RefCell::new(s));
	let rows = state.clone();
	ui.on_item_demand(dom.body, move |doc, _| {
		let mut s = rows.borrow_mut();
		let width = doc.box_size(dom.body).w;
		if width > 0.0 {
			s.set_geometry(doc, dom.body, Geometry { cell, line, width, sep: SEP_MARGINS });
		}
		let window = s.window_wanted(doc, dom.body);
		if window != s.window || doc.items_pending(dom.body) {
			s.sync_rows(doc, dom, window);
		}
	});
	// Demand belongs to the container. A pending syntax job does not keep a
	// detached patch (or its text) alive.
	let epoch = state
		.borrow()
		.hl
		.as_ref()
		.filter(|h| h.running())
		.map(Hl::generation);
	if let Some(epoch) = epoch {
		let weak = Rc::downgrade(&state);
		ui.on_refresh(move |doc| {
			weak
				.upgrade()
				.is_none_or(|s| !code::step(doc, &mut *s.borrow_mut(), epoch))
		});
	}
}

/// One file's frozen patch in a local review. It shares the transcript's word
/// emphasis, hunk layout and virtual rows, but never looks up a program node.
pub(crate) struct RecordedDiff {
	root:    NodeId,
	dom:     Dom,
	data:    DiffState,
	/// Visual row index per hunk in the current layout, including unmounted
	/// headers.
	anchors: Vec<usize>,
}

impl RecordedDiff {
	/// Mounts the row container of the file at `path`, changed by `hunks`,
	/// into `root` and starts its highlight; [`Self::fit`] mounts the rows.
	pub(crate) fn new(cx: &mut Cx<'_>, root: NodeId, path: &str, hunks: &[Hunk]) -> Self {
		let dom = build(cx.ui, root);
		cx.st.track_items(dom.body);
		let model = Model::build(hunks, true);
		let hl = (!model.headers.is_empty()).then(|| model.highlight(Grammar::Path(path.to_owned())));
		Self {
			root,
			dom,
			data: DiffState {
				dom: Some(dom),
				model,
				hl,
				wrap: Some(true),
				epoch: Some(EpochId::new(InstanceUid::fresh(), 0)),
				stale: true,
				..Default::default()
			},
			anchors: Vec::new(),
		}
	}

	pub(crate) fn highlight_pending(&self) -> bool {
		self.data.hl.as_ref().is_some_and(Hl::running)
	}

	/// Marks `hunk`'s header as the current one.
	pub(crate) fn set_current(&mut self, ui: &mut Document, hunk: usize) {
		let old = self.data.model.current;
		if hunk != old {
			if let Some(el) = self
				.anchors
				.get(old)
				.and_then(|&i| ui.item_element(self.dom.body, i))
			{
				ui.remove_class(el, "cur");
			}
			self.data.model.current = hunk;
			if let Some(el) = self
				.anchors
				.get(hunk)
				.and_then(|&i| ui.item_element(self.dom.body, i))
			{
				ui.add_class(el, "cur");
			}
		}
	}

	/// Where `hunk`'s header starts (px below the first row): estimated for
	/// rows never laid out, 0 before the first [`Self::fit`].
	pub(crate) fn hunk_top(&self, ui: &Document, hunk: usize) -> f32 {
		self
			.anchors
			.get(hunk)
			.map_or(0.0, |&row| ui.item_top(self.dom.body, row))
	}

	/// The hunk showing `y` px below the first row.
	pub(crate) fn hunk_at(&self, ui: &Document, y: f32) -> usize {
		self
			.anchors
			.partition_point(|&row| ui.item_top(self.dom.body, row) <= y)
			.saturating_sub(1)
	}

	fn index_hunks(&mut self) {
		self.anchors.clear();
		self.anchors.extend(
			self
				.data
				.lines()
				.iter()
				.enumerate()
				.filter_map(|(i, row)| matches!(row, Line::Header(_)).then_some(i)),
		);
	}

	/// Follows the selected layout and the viewport; spans land on the same
	/// virtual rows as in the transcript, even if a line was offscreen when
	/// lexed.
	pub(crate) fn fit(&mut self, cx: &mut Cx<'_>, split: bool) {
		let s = &mut self.data;
		if s.model.rows.is_empty() {
			return;
		}
		let tab = usize::from(cx.env.tab_width.max(1));
		if s.tab != tab {
			s.tab = tab;
			s.discard(cx.ui);
		}
		let cell = cx.st.css(cx.env.cell.w);
		if s.stale || s.cell != cell {
			s.cell = cell;
			#[expect(clippy::cast_precision_loss, reason = "a digit count")]
			let gutter = code::digits(s.model.max_num()) as f32 * cell;
			cx.ui
				.style(self.dom.body)
				.var("--sf-gw", Length::Px(gutter));
		}
		let layout_changed = s.stale || s.split != Some(split);
		fit_rows(cx, s, self.dom, split);
		if let Some(epoch) = s.hl.as_ref().filter(|h| h.running()).map(Hl::generation)
			&& code::step(cx.ui, s, epoch)
		{
			let now = cx.ui.now;
			cx.ui.wake_at(now);
		}
		if layout_changed {
			cx.ui.toggle_class(self.root, "split", split);
			self.index_hunks();
		}
	}
}

/// Split pairs and unified lines have different item identities, order and
/// extents. Project the body's CSS layout into the virtual row model.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	// A fit before the walk drew this revision (the host laid out a frame
	// the sync has not reached) takes the model first: the rows it fits
	// are never those of an older revision.
	if m
		.get::<DiffState>()
		.is_none_or(|s| s.epoch != Some(cx.doc().node_epoch(node)))
	{
		sync(cx, node, m);
	}
	let s = m.state::<DiffState>();
	let Some(dom) = s.dom else {
		return;
	};
	let split = s.mode.unwrap_or_else(|| {
		cx.ui
			.node(dom.body)
			.style()
			.computed
			.var("--sf-diff-layout")
			.is_some_and(|layout| layout.trim() == "split")
	});
	fit_rows(cx, s, dom, split);
}

fn fit_rows(cx: &mut Cx<'_>, s: &mut DiffState, dom: Dom, split: bool) {
	let width = cx.ui.client_size(dom.body).w;
	if width > 0.0 {
		let wrap = s.wrap.unwrap_or(true);
		s.set_geometry(cx.ui, dom.body, geometry(cx.st, cx.env.cell.w, width, wrap));
	}
	draw(cx.ui, s, dom, split);
	let window = s.window_wanted(cx.ui, dom.body);
	if window != s.window || cx.ui.items_pending(dom.body) {
		s.sync_rows(cx.ui, dom, window);
	}
	if cx.ui.items_pending(dom.body) {
		let now = cx.ui.now;
		cx.ui.wake_at(now);
	}
}

/// The estimates' [`Geometry`] for a body `width` px wide, rows wrapping
/// (`wrap`) or not, at the view's cell width `cell` and line.
fn geometry(st: &State, cell: f32, width: f32, wrap: bool) -> Geometry {
	Geometry {
		width: if wrap { width } else { 0.0 },
		cell,
		line: st.line,
		sep: SEP_MARGINS * st.zoom,
	}
}

/// Whether the mounted diff still has syntax spans arriving.
pub(crate) fn highlight_pending(m: &Mounted) -> bool {
	m.get::<DiffState>()
		.is_some_and(|s| s.hl.as_ref().is_some_and(Hl::running))
}

/// Leaves a finished highlight's spans in the app-wide [`code::Memo`] as the
/// block unmounts or its view goes.
pub fn unmount(m: &mut Mounted) {
	let Some(s) = m
		.state
		.as_mut()
		.and_then(|state| state.downcast_mut::<DiffState>())
		.filter(|s| s.hl.as_ref().is_none_or(|hl| !hl.running()))
	else {
		return;
	};
	let Some(g) = &s.grammar else {
		return;
	};
	let key = s.model.key(g);
	let spans = s
		.model
		.sides
		.iter_mut()
		.flatten()
		.map(|l| l.spans.take())
		.collect();
	if let Some(spans) = spans {
		code::remember(key, spans);
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	/// `(op, text)` pairs of a hunk.
	fn lines(h: &Hunk) -> Vec<(Op, &str)> {
		h.lines.iter().map(|(op, t)| (*op, t.as_str())).collect()
	}

	#[test]
	fn git_diffs_parse_paths_hunks_and_counts() {
		let text = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ \
		            b/src/a.rs\n@@ -1,3 +1,3 @@ fn main() {\n a\n-b\n+B\n c\n@@ -10 +10,2 @@\n \
		            x\n+y\n\\ No newline at end of file\n";
		let patch = parse(text);
		assert_eq!(patch.path.as_deref(), Some("src/a.rs"));
		assert_eq!(patch.hunks.len(), 2);
		let h = &patch.hunks[0];
		assert_eq!((h.old_start, h.new_start, h.head.as_str()), (1, 1, "fn main() {"));
		assert_eq!(lines(h), [(Op::Ctx, "a"), (Op::Del, "b"), (Op::Add, "B"), (Op::Ctx, "c")]);
		assert_eq!(lines(&patch.hunks[1]), [(Op::Ctx, "x"), (Op::Add, "y")]);
		assert_eq!(patch.hunks[1].old_start, 10);
	}

	#[test]
	fn hunk_counts_keep_header_lookalikes_as_content() {
		// `--- x` inside a hunk is a removed `-- x` line, not a header.
		let patch = parse("@@ -1,2 +1 @@\n--- x\n a\n");
		assert_eq!(lines(&patch.hunks[0]), [(Op::Del, "-- x"), (Op::Ctx, "a")]);
		assert_eq!(patch.path, None);
	}

	#[test]
	fn new_files_take_the_new_path_and_hunkless_text_is_one_hunk() {
		let patch = parse("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hi\n");
		assert_eq!(patch.path.as_deref(), Some("new.txt"));
		assert_eq!(lines(&patch.hunks[0]), [(Op::Add, "hi")]);
		let bare = parse("-old\n+new\n same\n");
		assert_eq!(bare.hunks.len(), 1);
		assert_eq!(lines(&bare.hunks[0]), [(Op::Del, "old"), (Op::Add, "new"), (Op::Ctx, "same")]);
	}

	#[test]
	fn hunks_prop_reads_marked_lines() {
		let direct = from_hunks(
			json!([
			{"oldStart":1,"newStart":1,"lines":["-old"]},
			{"oldStart":5,"newStart":4,"lines":["+insert"]}
			])
			.as_array()
			.unwrap(),
		);
		assert_eq!((direct[0].new_start, direct[1].old_start), (1, 5));
		assert_eq!(Model::of(&direct).gaps, [0, 3]);
		let hunks = from_hunks(
			json!([{"oldStart": 4, "newStart": 5, "lines": [" a", "-b", "+c"]}])
				.as_array()
				.unwrap(),
		);
		assert_eq!((hunks[0].old_start, hunks[0].new_start), (4, 5));
		assert_eq!(lines(&hunks[0]), [(Op::Ctx, "a"), (Op::Del, "b"), (Op::Add, "c")]);
	}

	#[test]
	fn model_numbers_lines_and_pairs_emphasis_in_change_blocks() {
		let patch = parse("@@ -3,3 +3,3 @@\n keep\n-let a = 1;\n+let b = 1;\n tail\n");
		let m = Model::of(&patch.hunks);
		assert_eq!(m.rows, [Row::Ctx(0, 0), Row::Change(Some(1), Some(1)), Row::Ctx(2, 2)]);
		assert_eq!(m.sides[0].iter().map(|l| l.num).collect::<Vec<_>>(), [3, 4, 5]);
		assert_eq!(m.sides[0][1].emph, vec![4..5]);
		assert_eq!(m.sides[1][1].emph, vec![4..5]);
	}

	#[test]
	fn visual_layout_preserves_change_order_and_pairs_unequal_sides() {
		let patch =
			parse("@@ -1,4 +1,3 @@\n a\n-old 1\n-old 2\n+new 1\n z\n@@ -10 +9,2 @@\n x\n+y\n");
		let m = Model::of(&patch.hunks);
		let unified = super::lines(&m, false);
		assert!(matches!(unified.as_slice(), [
			Line::Ctx(0, 0),
			Line::One("del", 0, 1),
			Line::One("del", 0, 2),
			Line::One("add", 1, 1),
			Line::Ctx(3, 2),
			Line::Sep(1),
			Line::Ctx(4, 3),
			Line::One("add", 1, 4),
		]));
		let split = super::lines(&m, true);
		assert!(matches!(split.as_slice(), [
			Line::Pair(false, Some(0), Some(0)),
			Line::Pair(true, Some(1), Some(1)),
			Line::Pair(true, Some(2), None),
			Line::Pair(false, Some(3), Some(2)),
			Line::Sep(1),
			Line::Pair(false, Some(4), Some(3)),
			Line::Pair(true, None, Some(4)),
		]));
	}

	#[test]
	fn successive_recorded_edits_keep_their_own_numbers_and_headers() {
		let files = stencil_diff::patch::parse_patch(
			"@@ -10240 +10240 @@ first\n-old\n+middle\n@@ -3,0 +4 @@ earlier\n+new\n",
		);
		let hunks: Vec<_> = files
			.iter()
			.flat_map(|file| &file.hunks)
			.map(recorded_hunk)
			.collect();
		let m = Model::build(&hunks, true);
		assert_eq!(m.max_num(), 10240);
		assert_eq!(m.headers, ["@@ -10240,1 +10240,1 @@", "@@ -3,0 +4,1 @@"]);
		assert_eq!(m.gaps, [10239, 0]);
		assert!(matches!(super::lines(&m, false).as_slice(), [
			Line::Sep(0),
			Line::Header(0),
			Line::One("del", 0, 0),
			Line::One("add", 1, 0),
			Line::Header(1),
			Line::One("add", 1, 1)
		]));
		assert!(matches!(super::lines(&m, true).as_slice(), [
			Line::Sep(0),
			Line::Header(0),
			Line::Pair(true, Some(0), Some(0)),
			Line::Header(1),
			Line::Pair(true, None, Some(1))
		]));
	}

	#[test]
	fn hunks_after_the_first_fold_the_skipped_lines() {
		let patch = parse("@@ -3,2 +3,2 @@\n a\n-b\n+B\n@@ -10,1 +10,2 @@\n x\n+y\n");
		let m = Model::of(&patch.hunks);
		assert_eq!(m.rows.iter().filter(|r| matches!(r, Row::Sep(_))).count(), 1);
		assert!(matches!(m.rows[2], Row::Sep(1)));
		assert_eq!(m.gaps[1], 5);

		let patch = parse("@@ -1 +0,0 @@\n-old\n@@ -4,0 +4 @@\n+insert\n@@ -7 +7 @@\n-a\n+b\n");
		assert_eq!(Model::of(&patch.hunks).gaps, [0, 3, 2]);
	}

	#[test]
	fn lines_carry_over_by_their_common_head_and_tail() {
		let side = |texts: &[&str]| -> Vec<SideLine> {
			texts
				.iter()
				.map(|&text| SideLine {
					text:  text.to_owned(),
					num:   0,
					emph:  Vec::new(),
					spans: None,
					cells: None,
				})
				.collect()
		};
		// A line streamed in: the lines around it carry over.
		assert_eq!(carried(&side(&["a", "b", "z"]), &side(&["a", "b", "c", "z"])), [
			Some(0),
			Some(1),
			Some(3)
		]);
		// The line being typed grew: only it is new.
		assert_eq!(carried(&side(&["a", "b", "z"]), &side(&["a", "bc", "z"])), [
			Some(0),
			None,
			Some(2)
		]);
		// Repeated lines carry once: no two old lines take the same new one.
		assert_eq!(carried(&side(&["x", "x"]), &side(&["x"])), [Some(0), None]);
		assert_eq!(carried(&side(&["x"]), &side(&["x", "x"])), [Some(0)]);
	}

	#[test]
	fn rows_asked_for_before_a_new_models_layout_wait_for_it() {
		let mut ui = Document::new();
		let root = ui.create(Tag::Div);
		let page = ui.body();
		ui.append(page, root);
		let dom = build(&mut ui, root);
		let mut s = DiffState { dom: Some(dom), wrap: Some(true), ..Default::default() };
		s.renew(&mut ui, Model::of(&parse("-a\n+b\n c\n").hunks));
		draw(&mut ui, &mut s, dom, false);
		let drawn = s.lines().len();
		assert!(drawn > 0 && !s.stale, "the first model is laid out");
		// The next revision's model is taken, its layout not drawn yet: a
		// redraw cut short before the rows it derives exist.
		s.epoch = s.epoch.and_then(EpochId::next);
		s.renew(&mut ui, Model::of(&parse("-a\n+b\n+d\n c\n e\n").hunks));
		assert!(s.lines().is_empty(), "the old layout indexes no line of the new model");
		// The engine asks for the rows it had: none are read off the old
		// layout, and the layout stays due.
		s.sync_rows(&mut ui, dom, 0..drawn);
		assert!(s.rows.is_empty() && s.stale);
		draw(&mut ui, &mut s, dom, false);
		assert!(!s.stale);
		assert_eq!(s.lines().len(), super::lines(&s.model, false).len().max(1));
	}
}
