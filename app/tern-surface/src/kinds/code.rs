//! `code` (`docs/src/elements/text.md`): a code block with Tern's
//! highlighter, line numbers and gutter marks.
//!
//! Props: `text`, `lang` (a language name) or `path` (its grammar by file
//! name), `numbers` (a gutter counting from `start`, default 1), `nums`
//! (each line's own number, strictly ascending, in place of `start`: a `…`
//! row goes before every line whose number does not follow the one before,
//! unless both are search matches (`accent` marks), which read as one list;
//! a list of another length or order is ignored), `marks`
//! (`[{line, tone, heat, wash, ranges}]`: `line` in the gutter's numbering;
//! the row gets a tone bar and its number in the tone, any tone but `accent`
//! a row tint, and the optional byte `ranges` (`[[start, end]…]`, e.g. search
//! matches) a stronger tint; `heat` (0–1, a score) washes the row on a ramp
//! in place of the tone's tint, `wash` (scores 0–1) runs that ramp across
//! the row in place of `heat`'s, and a mark with `heat` or `wash` but no
//! `tone` draws no bar; `accent` marks, search matches, make the block
//! `.matches`, which dims its unmarked lines and the text of its toneless
//! washed ones), `wrap` (soft-wrap instead of scrolling sideways; absent, as
//! [`crate::Env::wrap_code`] says), `preview`
//! (`{lines:N}`: clamp to the first N drawn lines),
//! `folds` (`[{from, to, label, note, tone, open, hovercard}]`: runs of lines
//! drawn as one row until opened) and `overview` (a strip of the lines over
//! the code).
//!
//! DOM: `div.sf-code[.numbers][.wrap][.clamped][.matches] >
//! div.sf-code-head (file icon + dim directory + file name; hidden without
//! `path`) + div.sf-code-map (`overview.rs`; hidden without `overview`) +
//! div.sf-code-body (scrolls sideways unless wrapping) > div.sf-code-lines >
//! (div.sf-ln[.mk][.wash][.folded][data-tone][data-heat=0..10] >
//! (span.sf-gut + span.sf-lt[> span.sf-elided]) |
//! div.sf-ln.sf-fold[.open][data-tone](role=button) > (span.sf-gut +
//! span.sf-fold-label + span.sf-fold-spark > i[data-tone]… +
//! span.sf-fold-note + span.sf-fold-act) | div.sf-ln.sf-gap(aria-hidden) >
//! span.sf-gut(`…`))…, then
//! button.sf-code-more[.open][.sf-hidden]`.
//!
//! Folds: `from`/`to` count in the gutter's numbering; one out of range, or
//! overlapping one before it, is dropped. A closed fold draws one head row in
//! place of its lines: its `label` (default `… [lines A-B]`, `… [line A]`
//! for one) in the code's face, a
//! sparkline of its lines' mark heat (error marks in their tone), its `note`
//! and an "expand" action; `tone` tints it. A primary click (or Enter) on
//! a head opens or closes its fold in place, without telling the program;
//! the open state follows the fold's first line across updates, and `open`
//! sets it for a fold not seen before. An open fold's head names its lines and
//! after them its `label`, if it has one; the lines under it draw `.folded`
//! (dimmed).
//! A find match inside a closed fold opens it. A fold with a `hovercard`
//! makes its head the host of the card the document derives for `folds.{i}`
//! ([`crate::hovercard`]).
//!
//! Wash: a washed row (`.wash`) paints the heat ramp's level
//! (`--sf-wash-N`, [`HEAT_LEVELS`] steps) for its mark's `heat`, or for a
//! mark's `wash` a gradient of levels across the row, an evenly spaced stop
//! per score from left to right (one score washes it flat). A row whose
//! levels are all 0 is not washed. `heat` alone sizes the line's overview
//! bar and its fold's sparkline.
//!
//! Overview: the strip (`overview.rs`) draws one bar per line (its mark's heat
//! and tone, whether a fold holds it) and a bracket over the lines in view,
//! which every fit moves (a fold head stands for its whole run). A primary
//! press or a drag on it centers that line's row (its closed fold's head)
//! in the nearest scroller that scrolls the code vertically.
//!
//! A preview clamps the body to N drawn lines (a wrapped line counts as
//! many) under a bottom fade when the code is taller, decided in [`clamp`]
//! from the engine's line extents: the clamped body is the line container's
//! clip, so the engine mounts only the rows it reaches, and mounts the rest
//! once the clamp lifts. "N more lines" expands the block locally ("Show
//! less" folds it again); inside a folded disclosure (card, section or tool)
//! it reads "Expand" and opens that instead, and inside an open one the
//! preview gives way ([`Cx::opened`]).
//!
//! Highlighting runs on kit's background [`Job`] over the text from its
//! first line (so multi-line constructs color right): the first
//! [`FIRST_LINES`] at once, the rest once the rows come near them (a long
//! block behind a preview highlights only what it can show). It lands per line:
//! every line keeps its highlighted spans, so rows mounted later, rows re-shown
//! after scrolling, and unchanged lines of a streaming text paint at once
//! without waiting for the next job. A changed text is lexed again from the
//! last checkpoint at or above its first changed line, or above the first line
//! whose spans have not landed yet ([`Hl::edit`]), so each update of a
//! streaming text costs the lines it touched, not the whole text.
//!
//! A row draws at most [`LINE_BYTES`] of its line ([`drawn`]); a longer
//! line ends in `span.sf-elided` counting the characters left out, and is
//! highlighted only as far as it is drawn.
//!
//! Every code block is virtual: `div.sf-code-lines` is an engine virtual
//! container of its drawn rows (`Item`: the lines outside closed folds, a
//! head per fold and a gap row where `nums` jumps), lines keyed by line index
//! and stamped with their drawn text, what their height depends on, heads by
//! a high bit (`HEAD`) and their first line, gaps by another (`GAP`) and the
//! line after them. A remounted block resumes its retained line measurements
//! ([`stencil_ui::Extents::resume`]), and a line keeps its measurement as
//! folds open and close around it. The engine picks the rows its clip
//! viewport wants and places them at their canonical offsets; [`fit`] mounts
//! exactly those rows. Unwrapped rows, fold heads and gaps are one line tall
//! (`var(--sf-lh)`); wrapped lines are estimated from their characters until
//! the engine measures them.
//!
//! The line painter and the highlight poller ([`paint_line`], [`Hl`],
//! [`Lit`], [`poll`]) are shared with the `diff` kind; the highlight poller
//! also colors `editor` code. A block that unmounts (virtualized away, or
//! its view gone) leaves its finished spans in the app-wide [`Memo`] (as a
//! `diff` does), and any view mounting the same text paints them at once
//! instead of highlighting anew.

mod overview;

use std::{
	cell::RefCell,
	fmt,
	hash::{Hash, Hasher},
	ops::Range,
	rc::{Rc, Weak},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use stencil_cache::Lru;
use stencil_hash::HashMap;
use stencil_highlight::{Checkpoint, Checkpoints, Grammar, Job, Spans};
use stencil_i18n::tr;
use stencil_term::Node;
use stencil_thread::Wake;
use stencil_ui::{
	Document, Event, EventKind, Key, NodeId, PointerButton, ScrollBehavior, Tag,
	css::{self, Length, Property},
	gfx,
};
use tern_icons::Icon;

use crate::{
	hovercard::Hover,
	kinds::{
		chips,
		layout::{self, Note},
	},
	props::Props,
	text::{self, Span},
	tokens::TONES,
	view::{self, Cx, FitWhen, Mounted, Pass, State},
};

/// Most bytes of a line a row draws.
///
/// Past it the line is cut at a character boundary. A row is a DOM run per
/// token and match, so a megabyte on one line (minified JSON in search
/// results) would otherwise stall the UI thread styling and laying it out.
pub const LINE_BYTES: usize = 4_096;

/// The part of `line` a row draws (see [`LINE_BYTES`]).
pub fn drawn(line: &str) -> &str {
	&line[..line.floor_char_boundary(LINE_BYTES)]
}

/// Lines a code block highlights before its rows reach further: a preview or
/// the first screens; the rest is highlighted once the rows come within half of
/// it.
const FIRST_LINES: usize = 512;

/// Lines of spans the [`Memo`] keeps.
const MEMO_LINES: usize = 128 * 1024;

/// Finished highlights by [`memo_key`], shared by every view on the UI
/// thread.
///
/// A `code` or `diff` block leaves its spans here as it unmounts
/// (virtualized away, or its view gone) and any block mounting the same
/// text with the same grammar paints a copy at once. Past [`MEMO_LINES`]
/// lines the least recently used go.
pub struct Memo {
	/// One spans per line, by key, weighed by lines.
	kept: Lru<u64, Vec<Spans>>,
}

thread_local! {
	/// The UI thread's [`Memo`], outliving the views.
	static MEMO: RefCell<Memo> = RefCell::new(Memo { kept: Lru::new(MEMO_LINES) });
}

impl Memo {
	/// Keeps `spans` (one per line) under `key`, replacing what it held.
	fn put(&mut self, key: u64, spans: Vec<Spans>) {
		if spans.is_empty() {
			return;
		}
		let lines = spans.len();
		if lines <= MEMO_LINES {
			self.kept.insert(key, spans, lines);
		}
	}

	/// A copy of the spans kept under `key`, now the most recently used.
	fn get(&mut self, key: u64) -> Option<Vec<Spans>> {
		self.kept.get(&key).cloned()
	}
}

/// Leaves `spans` (one per line) under `key` in the app-wide [`Memo`];
/// nothing while the thread exits.
pub fn remember(key: u64, spans: Vec<Spans>) {
	let _ = MEMO.try_with(|m| m.borrow_mut().put(key, spans));
}

/// A copy of the spans the app-wide [`Memo`] keeps under `key`.
pub fn recall(key: u64) -> Option<Vec<Spans>> {
	MEMO.try_with(|m| m.borrow_mut().get(key)).ok().flatten()
}

/// The key a [`Memo`] keeps a highlight of `content` with `grammar` under.
pub fn memo_key(grammar: &Grammar, content: impl Hash) -> u64 {
	let mut h = stencil_hash::hasher();
	grammar.hash(&mut h);
	content.hash(&mut h);
	h.finish()
}

/// Job generations: a poll only drives the job it was started for.
static GENERATION: AtomicU64 = AtomicU64::new(1);

type SharedSource = (Arc<str>, Arc<[Range<usize>]>);

/// A background highlight of up to two streams of lines (a file uses
/// stream 0; a diff its old and new side), pulled by [`poll`].
///
/// It outlives its job: a [`Self::source`] highlight keeps the job's
/// checkpoints, so [`Self::edit`] lexes a changed text from its first
/// changed line on.
pub struct Hl {
	/// The job, until it finished.
	job:     Option<Job>,
	/// Its generation.
	epoch:   u64,
	/// Per stream, the next line whose spans have not landed.
	next:    [usize; 2],
	/// Per stream, the lines pushed.
	total:   [usize; 2],
	/// [`Self::source`]'s shared text and the rows not pushed yet.
	rest:    Option<SharedSource>,
	/// Rows lexed ahead of the last one drawn ([`Self::reach`]).
	lead:    usize,
	/// Whether a [`poll`] drives it.
	polling: bool,
	/// Stream 0's checkpoints ([`Self::edit`]).
	marks:   Checkpoints,
}

impl Hl {
	/// Starts highlighting `streams` with `grammar`: each stream is a list
	/// of runs, parsed from scratch at every run boundary (diff hunks).
	pub fn start(grammar: Grammar, streams: [Vec<Vec<String>>; 2]) -> Self {
		let job = Job::start(grammar, Wake::Noop);
		let mut total = [0; 2];
		for (stream, runs) in streams.into_iter().enumerate() {
			for (k, run) in runs.into_iter().enumerate() {
				if k > 0 {
					job.reset(stream);
				}
				total[stream] += run.len();
				job.push(stream, Arc::from(run));
			}
		}
		Self {
			job: Some(job),
			epoch: GENERATION.fetch_add(1, Ordering::Relaxed),
			next: [0; 2],
			total,
			rest: None,
			lead: 0,
			polling: true,
			marks: Checkpoints::default(),
		}
	}

	/// Starts highlighting shared source rows, the first `lead` of them; the
	/// rest waits until the rows drawn come within half of `lead` of them
	/// ([`Self::reach`]).
	pub fn source(
		grammar: Grammar,
		source: Arc<str>,
		rows: Arc<[Range<usize>]>,
		lead: usize,
	) -> Self {
		let mut hl = Self {
			job: None,
			epoch: 0,
			next: [0; 2],
			total: [0; 2],
			rest: None,
			lead,
			polling: false,
			marks: Checkpoints::default(),
		};
		hl.lex(grammar, source, rows, 0);
		hl
	}

	/// Highlights the new text `source` of a [`Self::source`] highlight (same
	/// grammar) whose rows from `changed` on changed: lexing resumes at the
	/// last checkpoint at or above `changed` and the first line whose spans
	/// have not landed, as far ahead as before; the lines above keep their
	/// spans.
	pub fn edit(
		&mut self,
		grammar: Grammar,
		source: Arc<str>,
		rows: Arc<[Range<usize>]>,
		changed: usize,
	) {
		if let Some(job) = self.job.take() {
			self.marks.pull(&job);
		}
		// The dropped job's checkpoints can lie past lines whose spans it
		// published but no poll landed (the text changed again first):
		// resuming there would leave those lines plain for good.
		self.lex(grammar, source, rows, changed.min(self.next[0]));
	}

	/// Starts a job lexing `rows` from the last checkpoint at or above
	/// `changed` (the first row without one).
	fn lex(
		&mut self,
		grammar: Grammar,
		source: Arc<str>,
		rows: Arc<[Range<usize>]>,
		changed: usize,
	) {
		let from = self.marks.rewind(changed);
		let at = from.map_or(0, Checkpoint::line).min(rows.len());
		let job = Job::resumable(grammar, Wake::Noop, from);
		let first = rows.len().min(self.total[0].max(self.lead)).max(at);
		if first > at {
			let now = if at == 0 && first == rows.len() {
				Arc::clone(&rows)
			} else {
				Arc::from(&rows[at..first])
			};
			job.push_source(0, Arc::clone(&source), now);
		}
		self.rest = (first < rows.len()).then_some((source, rows));
		self.job = Some(job);
		self.epoch = GENERATION.fetch_add(1, Ordering::Relaxed);
		self.next = [at, 0];
		self.total = [first, 0];
		self.polling = true;
	}

	/// Pushes the rows not yet pushed once line `line` comes within half of
	/// the lead of them; the generation to [`poll`] when that restarts the
	/// polling.
	fn reach(&mut self, line: usize) -> Option<u64> {
		if line.saturating_add(self.lead / 2) < self.total[0] {
			return None;
		}
		let job = self.job.as_ref()?;
		let (source, rows) = self.rest.take()?;
		job.push_source(0, source, Arc::from(&rows[self.total[0]..]));
		self.total[0] = rows.len();
		(!std::mem::replace(&mut self.polling, true)).then_some(self.epoch)
	}

	/// The generation [`poll`] is started with.
	pub const fn generation(&self) -> u64 {
		self.epoch
	}

	/// Whether its job still runs (spans still arrive).
	pub const fn running(&self) -> bool {
		self.job.is_some()
	}
}

/// Kind state that receives highlighted lines from its [`Hl`].
pub trait Lit: 'static {
	/// The highlight, running or finished ([`Hl::running`]), if any.
	fn hl(&mut self) -> &mut Option<Hl>;
	/// The spans of line `line` of `stream` landed.
	fn land(&mut self, ui: &mut Document, stream: usize, line: usize, spans: Spans);
	/// One poll's lines all landed: for kinds that repaint the whole text
	/// once per batch rather than a row per line.
	fn settle(&mut self, _ui: &mut Document) {}
}

/// Pulls the landed spans of node `id`'s highlight (generation `epoch`) into
/// its state `S` once per frame until the job is done, the node is gone or
/// a newer job replaced it.
pub fn poll<S: Lit>(
	ui: &mut Document,
	rc: Weak<RefCell<State>>,
	owner: NodeId,
	id: String,
	epoch: u64,
) {
	ui.after_for(owner, 0.0, move |ui| {
		let Some(strong) = rc.upgrade() else { return };
		let again = match strong.try_borrow_mut() {
			// A sync holds the state: try again next frame.
			Err(_) => true,
			Ok(mut st) => st
				.nodes
				.get_mut(&id)
				.and_then(|m| m.state.as_mut())
				.and_then(|s| s.downcast_mut::<S>())
				.is_some_and(|s| step(ui, s, epoch)),
		};
		if again {
			poll::<S>(ui, rc, owner, id, epoch);
		}
	});
}

/// Applies what landed; whether to poll again.
pub(super) fn step<S: Lit>(ui: &mut Document, s: &mut S, epoch: u64) -> bool {
	let Some(Hl { job: Some(job), next, total, .. }) = s.hl().as_mut().filter(|h| h.epoch == epoch)
	else {
		return false;
	};
	// Read before syncing: batches published before a `false` are pulled.
	let pending = job.pending();
	job.sync();
	let mut landed = Vec::new();
	for stream in 0..2 {
		while next[stream] < total[stream] {
			let Some(spans) = job.spans(stream, next[stream]) else {
				break;
			};
			landed.push((stream, next[stream], spans.clone()));
			next[stream] += 1;
		}
	}
	let done = next == total;
	let any = !landed.is_empty();
	for (stream, line, spans) in landed {
		s.land(ui, stream, line, spans);
	}
	if any {
		s.settle(ui);
	}
	let Some(hl) = s.hl().as_mut() else {
		return false;
	};
	if !pending && !done || done && hl.rest.is_none() {
		// Finished (or no grammar): release the thread, keeping the
		// checkpoints the next edit resumes from.
		if let Some(job) = hl.job.take() {
			hl.marks.pull(&job);
		}
		return false;
	}
	if done {
		// Caught up with what was pushed: the job idles until the rows reach
		// further.
		hl.polling = false;
		return false;
	}
	true
}

/// Replaces `el`'s children with the [`drawn`] part of `line`.
///
/// Highlighted runs (`span.tk-*`) from `spans`, the byte ranges `emph`
/// (sorted) wrapped in `span.sf-em` (word-level diff emphasis, search
/// matches), then for a cut line a `span.sf-elided` counting the characters
/// left out. Ranges off char boundaries are skipped.
pub fn paint_line(
	ui: &mut Document,
	el: NodeId,
	line: &str,
	spans: Option<&Spans>,
	emph: &[Range<usize>],
) {
	let shown = drawn(line);
	let mut parts = Vec::new();
	let mut at = 0;
	for r in emph {
		let r = r.start..r.end.min(shown.len());
		if r.start < at || shown.get(r.clone()).is_none_or(str::is_empty) {
			continue;
		}
		runs(&mut parts, shown, at..r.start, spans);
		at = r.end;
		parts.push(("sf-em", r));
	}
	runs(&mut parts, shown, at..shown.len(), spans);
	if shown.len() < line.len() {
		parts.push(("sf-elided", shown.len()..line.len()));
	}
	paint_runs(ui, el, line, parts, spans);
}

/// Token identity is its starting byte and class, including the emphasis
/// boundary. Changing a run's end patches the kept text node in place.
fn paint_runs(
	ui: &mut Document,
	parent: NodeId,
	line: &str,
	parts: Vec<(&'static str, Range<usize>)>,
	spans: Option<&Spans>,
) {
	let patch = |ui: &mut Document, el, class: &str, range: &Range<usize>| match class {
		"sf-em" => {
			let mut inner = Vec::new();
			runs(&mut inner, line, range.clone(), spans);
			paint_runs(ui, el, line, inner, spans);
		},
		"sf-elided" => {
			let left = line[range.clone()].chars().count();
			ui.set_text(el, &tr!("code.more_characters", count = left));
		},
		_ => ui.set_text(el, &line[range.clone()]),
	};
	ui.reconcile_children(
		parent,
		parts
			.into_iter()
			.map(|(class, range)| (parent, (range.start, class), range)),
		|ui, _, &(_, class), range| {
			if class.is_empty() {
				return ui.create_text(&line[range.clone()]);
			}
			let el = ui.create(Tag::Span);
			ui.add_class(el, class);
			patch(ui, el, class, range);
			el
		},
		|ui, el, &(_, class), range| patch(ui, el, class, range),
	);
}

/// Splits `line[range]` into plain text and token runs.
fn runs(
	parts: &mut Vec<(&'static str, Range<usize>)>,
	line: &str,
	range: Range<usize>,
	spans: Option<&Spans>,
) {
	if range.is_empty() {
		return;
	}
	let spans = spans.map_or_default(Vec::as_slice);
	// Spans are sorted and disjoint: start at the first one reaching into
	// `range`, so painting a line's many `emph` ranges stays linear.
	let first = spans.partition_point(|(_, r)| r.end <= range.start);
	let mut at = range.start;
	for (token, r) in &spans[first..] {
		if r.start >= range.end {
			break;
		}
		let (start, end) = (r.start.max(at), r.end.min(range.end));
		if start >= end {
			continue;
		}
		if line.get(at..start).is_none() || line.get(start..end).is_none() {
			continue;
		}
		if at < start {
			parts.push(("", at..start));
		}
		parts.push((token.class(), start..end));
		at = end;
	}
	if at < range.end {
		parts.push(("", at..range.end));
	}
}

/// Shows `path` in `el` as a dim directory and a strong file name.
pub fn path_label(ui: &mut Document, el: NodeId, path: &str) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum Part {
		Dir,
		Name,
	}
	let (dir, name) = path.rsplit_once('/').map_or(("", path), |(d, n)| (d, n));
	let mut parts = Vec::with_capacity(2);
	if !dir.is_empty() {
		parts.push((el, Part::Dir, format!("{dir}/")));
	}
	parts.push((el, Part::Name, name.to_owned()));
	ui.reconcile_children(
		el,
		parts,
		|doc, p, part, text| {
			let s = doc.create(Tag::Span);
			doc.add_class(
				s,
				if matches!(part, Part::Dir) {
					"dir"
				} else {
					"name"
				},
			);
			doc.append_text(s, text);
			doc.append(p, s);
			s
		},
		|doc, s, _, text| doc.set_text(s, text),
	);
	ui.set_attr(el, "title", path.to_owned());
}

/// Puts `els` under `parent` in order, moving only what is out of place;
/// anything after them is detached.
pub fn place(ui: &mut Document, parent: NodeId, els: &[NodeId]) {
	for (i, &el) in els.iter().enumerate() {
		let at = ui.children(parent).get(i).copied();
		if at != Some(el) {
			ui.insert_before(parent, el, at);
		}
	}
	while let Some(&extra) = ui.children(parent).get(els.len()) {
		ui.detach(extra);
	}
}

/// Decimal digits of `n` (at least 1).
pub const fn digits(mut n: usize) -> usize {
	let mut d = 1;
	while n >= 10 {
		n /= 10;
		d += 1;
	}
	d
}

/// The block's fixed elements.
#[derive(Clone, Copy)]
struct Dom {
	/// The path header.
	head:  NodeId,
	/// The path label in it.
	path:  NodeId,
	/// The body: the rows' clip, clamped by a preview.
	body:  NodeId,
	/// The row container (the engine virtual container).
	lines: NodeId,
	/// The preview's "N more lines" button.
	more:  NodeId,
}

/// One source line.
struct Line {
	/// Its highlighted spans, once landed.
	spans: Option<Spans>,
	/// Bumped when text or spans change (rows compare it).
	rev:   u64,
}

/// What a line row's gutter shows.
#[derive(Clone, Debug, Default, PartialEq)]
struct Gutter {
	/// The line number (`numbers`).
	num:    Option<usize>,
	/// The mark's tone.
	tone:   Option<&'static str>,
	/// The mark's heat level ([`HEAT_LEVELS`] steps).
	heat:   Option<u8>,
	/// The mark's emphasized byte ranges.
	emph:   Vec<Range<usize>>,
	/// The line is inside an open fold.
	folded: bool,
	/// The mark's `wash`, else its `heat`.
	wash:   Option<Wash>,
}

/// Steps of the heat ramp: `data-heat` and the `--sf-wash-N` levels run
/// from 0 (none) to this.
const HEAT_LEVELS: u8 = 10;
const RAMP: [&str; HEAT_LEVELS as usize + 1] = [
	"--sf-wash-0",
	"--sf-wash-1",
	"--sf-wash-2",
	"--sf-wash-3",
	"--sf-wash-4",
	"--sf-wash-5",
	"--sf-wash-6",
	"--sf-wash-7",
	"--sf-wash-8",
	"--sf-wash-9",
	"--sf-wash-10",
];

/// Most bars a fold head's sparkline draws; a longer fold draws the hottest
/// line of each of this many runs.
const SPARK_BARS: usize = 64;

/// The bit setting a fold head's item key apart from the line keys; the
/// rest is its fold's first line.
const HEAD: u64 = 1 << 63;

/// The bit setting a gap row's item key apart from the line and head keys;
/// the rest is the line after the gap.
const GAP: u64 = 1 << 62;

/// The gutter's numbering.
#[derive(Clone, Debug, PartialEq)]
enum Numbering {
	/// Line `i` is `start + i` (`start`).
	From(usize),
	/// Line `i` is `nums[i]`, strictly ascending (`nums`).
	Each(Vec<usize>),
}

impl Default for Numbering {
	fn default() -> Self {
		Self::From(1)
	}
}

impl Numbering {
	/// `nums` when it numbers all `n` lines (one or more) in strictly
	/// ascending order, else counting from `start` (default 1). An absent
	/// `nums` reads as empty, so a block without lines counts from `start`.
	fn of(p: Props<'_>, n: usize) -> Self {
		let nums: Option<Vec<usize>> = p
			.arr("nums")
			.iter()
			.map(|v| v.as_u64().and_then(|n| usize::try_from(n).ok()))
			.collect();
		match nums {
			Some(nums) if n > 0 && nums.len() == n && nums.is_sorted_by(|a, b| a < b) => {
				Self::Each(nums)
			},
			_ => Self::From(p.count("start").unwrap_or(1)),
		}
	}

	/// Line `i`'s number.
	fn num(&self, i: usize) -> usize {
		match self {
			Self::From(start) => start + i,
			Self::Each(nums) => nums[i],
		}
	}

	/// The line numbered `num`, if one may be.
	fn index(&self, num: usize) -> Option<usize> {
		match self {
			Self::From(start) => num.checked_sub(*start),
			Self::Each(nums) => nums.binary_search(&num).ok(),
		}
	}

	/// Whether line `i`'s number does not follow the one before.
	fn jumps(&self, i: usize) -> bool {
		match self {
			Self::From(_) => false,
			Self::Each(nums) => i > 0 && nums[i] != nums[i - 1] + 1,
		}
	}
}

/// A `marks` entry.
#[derive(Clone, Debug, PartialEq)]
struct Mark {
	/// The tone; `None` for a heat-only mark.
	tone: Option<&'static str>,
	/// The heat level, 0 to [`HEAT_LEVELS`].
	heat: Option<u8>,
	/// Emphasized byte ranges, sorted.
	emph: Vec<Range<usize>>,
	/// The visible wash, including the fallback to `heat`.
	wash: Option<Wash>,
}

impl Mark {
	/// A search match: an `accent` mark.
	fn hit(&self) -> bool {
		self.tone == Some("accent")
	}
}

/// A `folds` entry.
#[derive(Clone, Debug, PartialEq)]
struct Fold {
	/// Its lines (indices).
	lines: Range<usize>,
	/// Its place in the `folds` prop: its card is the part `folds.{at}`.
	at:    usize,
	/// The head's text, as the program gave it.
	label: Option<String>,
	/// What it hides.
	note:  Vec<Span>,
	/// Its tone.
	tone:  Option<&'static str>,
	/// It has a `hovercard`.
	card:  bool,
	/// Drawn open.
	open:  bool,
}

/// What a fold head shows: redrawn when it changes.
#[derive(Clone, Debug, PartialEq)]
struct Head {
	/// The fold.
	fold:  Fold,
	/// Its first and last line in the gutter's numbering.
	nums:  (usize, usize),
	/// The sparkline: heat level and error tone per bar.
	spark: Vec<(u8, bool)>,
}

/// A drawn row of the line container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
	/// Line `i`.
	Line(usize),
	/// The head of fold `f` ([`CodeState::folds`]).
	Head(usize),
	/// The `…` row before line `i`, where the numbers jump.
	Gap(usize),
}

/// A mounted row.
struct Row {
	/// Its item's key ([`CodeState::key`]).
	key:  u64,
	/// `div.sf-ln`.
	el:   NodeId,
	/// What it draws.
	part: Part,
}

/// What a mounted row draws.
enum Part {
	/// A line.
	Line(LineRow),
	/// A fold head.
	Head(HeadRow),
	/// A gap row: a `…` that never changes.
	Gap,
}

/// A mounted line row's parts.
struct LineRow {
	/// `span.sf-gut`.
	gut:    NodeId,
	/// `span.sf-lt`.
	txt:    NodeId,
	/// The line revision painted.
	rev:    u64,
	/// The gutter drawn.
	gutter: Gutter,
}

/// A mounted fold head's parts.
struct HeadRow {
	/// `span.sf-fold-label`.
	label: NodeId,
	/// `span.sf-fold-spark`.
	spark: NodeId,
	/// `span.sf-fold-note`.
	note:  NodeId,
	/// `span.sf-fold-act`.
	act:   NodeId,
	/// What it shows.
	look:  Option<Head>,
}

/// A drawn code block.
#[derive(Default)]
struct CodeState {
	/// The node's id (its fold heads' cards are its parts).
	id:        String,
	/// Fixed elements (after the first render).
	dom:       Option<Dom>,
	/// The complete source, shared with the highlight workers.
	text:      Arc<str>,
	/// Byte ranges of its lines, without newline terminators.
	ranges:    Arc<[Range<usize>]>,
	/// Its lines.
	lines:     Vec<Line>,
	/// Revision counter.
	rev:       u64,
	/// The grammar of the running or last highlight.
	grammar:   Option<Grammar>,
	/// The running highlight.
	hl:        Option<Hl>,
	/// The path shown in the header.
	path:      Option<String>,
	/// Numbered gutter.
	numbers:   bool,
	/// The lines' numbers.
	numbering: Numbering,
	/// Marked lines (by index).
	marks:     HashMap<usize, Mark>,
	/// The folds, sorted and apart.
	folds:     Vec<Fold>,
	/// The drawn rows, in order.
	items:     Vec<Item>,
	/// The overview strip, once asked for.
	overview:  Option<overview::Overview>,
	/// The overview strip shows.
	mapped:    bool,
	/// The bars it draws, one per line (while it shows).
	strip:     Vec<overview::Bar>,
	/// The mounted items.
	window:    Range<usize>,
	/// Mounted rows, in item order (`window`).
	rows:      Vec<Row>,
	/// Wrapping and geometry (wrap width or 0, cell, line) used by the
	/// estimates.
	wrap:      bool,
	geometry:  (f32, f32, f32),
	/// Drawn lines a clamped preview shows; `None`: every line.
	preview:   Option<usize>,
	/// The user expanded a clamped preview.
	expanded:  bool,
	/// The folded disclosure the preview's button opens (last fit).
	fold:      Option<String>,
	/// The button drawn, `None` hidden.
	note:      Option<Note>,
	/// The clamp height (CSS px) last written on the body.
	clamp_px:  Option<f32>,
}

impl Lit for CodeState {
	fn hl(&mut self) -> &mut Option<Hl> {
		&mut self.hl
	}

	fn land(&mut self, ui: &mut Document, stream: usize, line: usize, spans: Spans) {
		if stream != 0 {
			return;
		}
		let Some(l) = self.lines.get_mut(line) else {
			return;
		};
		if l.spans.as_ref() == Some(&spans) {
			return;
		}
		// No spans paint what none did: a plain line stays as drawn (same
		// revision), its highlight kept for the memo.
		let plain = l.spans.is_none() && spans.is_empty();
		l.spans = Some(spans);
		if plain {
			return;
		}
		self.rev += 1;
		l.rev = self.rev;
		let Some(at) = self
			.position(line)
			.map(|p| p.wrapping_sub(self.window.start))
		else {
			return;
		};
		let l = &self.lines[line];
		if let Some(Row { part: Part::Line(row), .. }) =
			self.rows.get_mut(at).filter(|r| r.key == line as u64)
		{
			paint_line(
				ui,
				row.txt,
				&self.text[self.ranges[line].clone()],
				l.spans.as_ref(),
				&row.gutter.emph,
			);
			row.rev = l.rev;
		}
	}
}

impl CodeState {
	/// The line after the last one `window`'s rows draw (a closed fold's head
	/// draws its first line).
	fn reach_of(&self, window: &Range<usize>) -> usize {
		match window.end.checked_sub(1).and_then(|i| self.items.get(i)) {
			Some(Item::Line(i) | Item::Gap(i)) => i + 1,
			Some(Item::Head(f)) => self.folds.get(*f).map_or(0, |f| f.lines.start + 1),
			None => 0,
		}
	}

	/// The gutter of line `i`.
	fn gutter(&self, i: usize) -> Gutter {
		let num = self.numbers.then(|| self.numbering.num(i));
		let folded = self.fold_of(i).is_some();
		let Some(m) = self.marks.get(&i) else {
			return Gutter { num, folded, ..Gutter::default() };
		};
		Gutter { num, tone: m.tone, heat: m.heat, emph: m.emph.clone(), folded, wash: m.wash.clone() }
	}

	/// The fold holding line `line`.
	fn fold_of(&self, line: usize) -> Option<usize> {
		let f = self.folds.partition_point(|f| f.lines.end <= line);
		self
			.folds
			.get(f)
			.filter(|f| f.lines.contains(&line))
			.map(|_| f)
	}

	/// The engine key of `item`: a line's index, a head's [`HEAD`] and its
	/// fold's first line, a gap's [`GAP`] and the line after it.
	fn key(&self, item: Item) -> u64 {
		match item {
			Item::Line(i) => i as u64,
			Item::Head(f) => HEAD | self.folds[f].lines.start as u64,
			Item::Gap(i) => GAP | i as u64,
		}
	}

	/// The lines `item` stands for.
	fn lines_of(&self, item: Item) -> Range<usize> {
		match item {
			Item::Line(i) => i..i + 1,
			Item::Head(f) => self.folds[f].lines.clone(),
			Item::Gap(i) => i..i,
		}
	}

	/// The first item past those before line `line`'s row: earlier lines,
	/// the heads of folds starting at or before it and the gaps before them.
	fn seek(&self, line: usize) -> usize {
		self.items.partition_point(|&item| match item {
			Item::Line(i) => i < line,
			Item::Head(f) => self.folds[f].lines.start <= line,
			Item::Gap(i) => i <= line,
		})
	}

	/// The position of line `line`'s row; `None` inside a closed fold.
	fn position(&self, line: usize) -> Option<usize> {
		let p = self.seek(line);
		(self.items.get(p) == Some(&Item::Line(line))).then_some(p)
	}

	/// The position of the row showing line `line`: its own, or its closed
	/// fold's head.
	fn row_of(&self, line: usize) -> usize {
		self
			.position(line)
			.unwrap_or_else(|| self.seek(line).saturating_sub(1))
			.min(self.items.len().saturating_sub(1))
	}

	/// Whether a `…` row goes before line `i`: its number does not follow
	/// the one before, and they are not both search matches (hits with no
	/// context between them read as one list).
	fn gap_before(&self, i: usize) -> bool {
		let hit = |i| self.marks.get(&i).is_some_and(Mark::hit);
		self.numbering.jumps(i) && !(hit(i - 1) && hit(i))
	}

	/// Lays the rows out from the lines, folds and gaps; whether they
	/// changed.
	fn build_items(&mut self) -> bool {
		let n = self.lines.len();
		let mut items = Vec::with_capacity(n + self.folds.len());
		let mut at = 0;
		for (f, fold) in self.folds.iter().enumerate() {
			let first = fold.lines.start;
			items.extend(self.line_items(at..first));
			items.extend(self.gap_before(first).then_some(Item::Gap(first)));
			items.push(Item::Head(f));
			if fold.open {
				items.push(Item::Line(first));
				items.extend(self.line_items(first + 1..fold.lines.end));
			}
			at = fold.lines.end;
		}
		items.extend(self.line_items(at..n));
		let changed = items != self.items;
		self.items = items;
		changed
	}

	/// The rows of `lines`: each line, after its gap if it has one.
	fn line_items(&self, lines: Range<usize>) -> impl Iterator<Item = Item> + '_ {
		lines.flat_map(|i| {
			let gap = self.gap_before(i).then_some(Item::Gap(i));
			gap.into_iter().chain([Item::Line(i)])
		})
	}

	/// Opens or closes fold `f` and brings the rows and the engine's items
	/// up to it, mounting the rows of the items in the old window's place
	/// until the next fit mounts the ones wanted.
	fn toggle(&mut self, ui: &mut Document, hover: &mut Hover, f: usize) {
		let Some(dom) = self.dom else {
			return;
		};
		self.folds[f].open = !self.folds[f].open;
		self.build_items();
		self.sync_items(ui, dom.lines, false);
		let n = self.items.len();
		let window = self.window.start.min(n)..self.window.end.min(n);
		self.sync_rows(ui, hover, dom, window);
	}

	/// What fold `f`'s head shows.
	fn head(&self, f: usize) -> Head {
		let fold = &self.folds[f];
		let len = fold.lines.len();
		let bars = len.min(SPARK_BARS);
		let spark = (0..bars)
			.map(|b| {
				let run = fold.lines.start + b * len / bars..fold.lines.start + (b + 1) * len / bars;
				run.filter_map(|i| self.marks.get(&i))
					.fold((0_u8, false), |(heat, error), m| {
						(heat.max(m.heat.unwrap_or(0)), error || m.tone == Some("error"))
					})
			})
			.collect();
		let nums = (self.numbering.num(fold.lines.start), self.numbering.num(fold.lines.end - 1));
		Head { fold: fold.clone(), nums, spark }
	}

	/// The lines the rows in `lines`' clip viewport show (a fold head its
	/// whole run).
	fn in_view(&self, ui: &Document, lines: NodeId) -> Range<usize> {
		let Some([top, bottom]) = ui.visible_part(lines).filter(|[t, b]| b > t) else {
			return 0..0;
		};
		let first = ui.item_at(lines, top).and_then(|p| self.items.get(p));
		let last = ui
			.item_at(lines, (bottom - 0.5).max(top))
			.and_then(|p| self.items.get(p));
		match (first, last) {
			(Some(&a), Some(&b)) => self.lines_of(a).start..self.lines_of(b).end,
			_ => 0..0,
		}
	}

	/// The overview's bars: one per line.
	fn map_bars(&self) -> Vec<overview::Bar> {
		let mut bars: Vec<overview::Bar> = (0..self.lines.len())
			.map(|i| {
				let mark = self.marks.get(&i);
				let heat = mark
					.and_then(|m| m.heat)
					.map_or(0.0, |h| f32::from(h) / f32::from(HEAT_LEVELS));
				overview::Bar { heat, tone: mark.and_then(|m| m.tone), folded: false }
			})
			.collect();
		for fold in &self.folds {
			for bar in &mut bars[fold.lines.clone()] {
				bar.folded = true;
			}
		}
		bars
	}

	/// The gutter's width in px: the numbers' digits at `cell`.
	fn gutter_px(&self, cell: f32) -> f32 {
		let last = self.numbering.num(self.lines.len().saturating_sub(1));
		#[expect(clippy::cast_precision_loss, reason = "a digit count")]
		let numbers = digits(last) as f32 * cell;
		numbers
	}

	/// Takes `text`: changed lines keep only the spans over the start they
	/// share with their old text until the highlight lands, so a line growing
	/// as it streams keeps its colors. The first line that changed (the new
	/// end when lines only went), `None` for the same text.
	fn set_text(&mut self, text: &str) -> Option<usize> {
		if &*self.text == text {
			return None;
		}
		let n = xutf::UnitSet::new(b"\n").count::<xutf::Utf8>(text.as_bytes()) + 1;
		let mut ranges = Arc::<[Range<usize>]>::new_uninit_slice(n);
		let slots = Arc::get_mut(&mut ranges).expect("fresh source ranges are unique");
		let mut start = 0;
		for (slot, line) in slots.iter_mut().zip(text.split('\n')) {
			let end = start + line.len();
			slot.write(start..end);
			start = end + 1;
		}
		// SAFETY: both identical split iterators have n items, initializing every
		// range.
		let ranges = unsafe { ranges.assume_init() };
		let mut first = None;
		for (i, range) in ranges.iter().enumerate() {
			let new = &text[range.clone()];
			let old = self.ranges.get(i).map(|r| &self.text[r.clone()]);
			let unchanged = old == Some(new);
			if !unchanged {
				first.get_or_insert(i);
			}
			match self.lines.get_mut(i) {
				Some(_) if unchanged => {},
				Some(line) => {
					self.rev += 1;
					line.rev = self.rev;
					if let Some(spans) = &mut line.spans {
						let kept = old.map_or(0, |old| text::common_prefix(old, new));
						spans.retain(|(_, r)| r.end <= kept);
					}
				},
				None => {
					self.rev += 1;
					self.lines.push(Line { spans: None, rev: self.rev });
				},
			}
		}
		self.lines.truncate(n);
		self.text = Arc::from(text);
		self.ranges = ranges;
		Some(first.unwrap_or(n))
	}

	/// Brings the engine's items in `lines` up to the rows and the
	/// geometry (`changed`: the text or the rows moved): see
	/// [`Self::sync_items`].
	fn reflow(
		&mut self,
		ui: &mut Document,
		lines: NodeId,
		width: f32,
		cell: f32,
		line: f32,
		changed: bool,
	) {
		let geometry = (if self.wrap { width } else { 0.0 }, cell, line);
		let rewrapped = self.geometry != geometry;
		if !changed && !rewrapped {
			return;
		}
		self.geometry = geometry;
		self.sync_items(ui, lines, rewrapped);
	}

	/// Hands the rows to the engine as `lines`' items at the last geometry:
	/// a line keeps its laid-out extent until its revision moves or the
	/// wrap width changes (`rewrapped`); one never laid out is estimated
	/// from its characters at the wrap width (one line when not wrapping),
	/// a fold head is one line.
	fn sync_items(&self, ui: &mut Document, lines: NodeId, rewrapped: bool) {
		let (width, cell, line) = self.geometry;
		#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "columns")]
		let cols = (width / cell.max(1.0)).floor().max(1.0) as usize;
		let (text, ranges, wrap) = (&self.text, &self.ranges, self.wrap);
		let stamp = |item: Item| match item {
			Item::Line(index) => {
				let mut h = stencil_hash::hasher();
				drawn(&text[ranges[index].clone()]).hash(&mut h);
				h.finish()
			},
			Item::Head(_) | Item::Gap(_) => 0,
		};
		let estimate = |key: u64| {
			if !wrap || key & (HEAD | GAP) != 0 {
				return line;
			}
			let index = key as usize;
			let rows = drawn(&text[ranges[index].clone()])
				.chars()
				.count()
				.div_ceil(cols)
				.max(1);
			#[expect(clippy::cast_precision_loss, reason = "wrapped row counts")]
			let px = rows as f32 * line;
			px
		};
		ui.sync_items(
			lines,
			stencil_ui::ItemSelection::Stored,
			self.items.iter().map(|&item| (self.key(item), stamp(item))),
			|_, &key| estimate(key),
		);
		if rewrapped {
			ui.constrain_items(lines, width, line);
			for &item in &self.items {
				let key = self.key(item);
				ui.set_item_estimate(lines, key, estimate(key));
			}
		}
	}

	/// The line ranges cut to what rows draw ([`drawn`]), all the highlighter
	/// needs; shared as they are when no line is cut.
	fn drawn_ranges(&self) -> Arc<[Range<usize>]> {
		if self.ranges.iter().all(|r| r.len() <= LINE_BYTES) {
			return Arc::clone(&self.ranges);
		}
		self
			.ranges
			.iter()
			.map(|r| r.start..r.start + drawn(&self.text[r.clone()]).len())
			.collect()
	}

	/// The rows to mount: the engine's wanted ones for `lines`, within the
	/// items.
	fn window_wanted(&self, ui: &Document, lines: NodeId) -> Range<usize> {
		let n = self.items.len();
		let wanted = ui.wanted_items(lines);
		wanted.start.min(n)..wanted.end.min(n)
	}

	/// Mounts exactly the rows of `window` (reusing mounted ones) and
	/// refreshes the stale ones; fold heads leaving drop their card. The
	/// engine is told (and lays the container out again) only when the
	/// rows or their window changed.
	fn sync_rows(&mut self, ui: &mut Document, hover: &mut Hover, dom: Dom, window: Range<usize>) {
		let band = ui.item_band(dom.lines, window.clone());
		let mut old: HashMap<u64, Row> = std::mem::take(&mut self.rows)
			.into_iter()
			.map(|row| (row.key, row))
			.collect();
		let mut rows = Vec::with_capacity(window.len());
		for at in band.indices() {
			let item = self.items[at];
			let key = self.key(item);
			let mut row = old.remove(&key).unwrap_or_else(|| match item {
				Item::Line(_) => new_line(ui, key),
				Item::Head(_) => new_head(ui, key),
				Item::Gap(_) => new_gap(ui, key),
			});
			match (item, &mut row.part) {
				(Item::Line(i), Part::Line(line)) => self.draw_line(ui, row.el, line, i),
				(Item::Head(f), Part::Head(head)) => self.draw_head(ui, hover, row.el, head, f),
				(Item::Gap(_), Part::Gap) => {},
				_ => unreachable!("a key names one kind of row"),
			}
			rows.push(row);
		}
		for row in old.into_values() {
			if matches!(row.part, Part::Head(_)) {
				hover.forget(row.el);
			}
			ui.remove(row.el);
		}
		let order: Vec<NodeId> = rows.iter().map(|r| r.el).collect();
		band.place(ui, &order);
		for i in ui.missing_item_texts(dom.lines) {
			let text = match self.items[i] {
				Item::Line(i) => Rc::from(drawn(&self.text[self.ranges[i].clone()])),
				Item::Gap(_) | Item::Head(_) => {
					ui.exclude_item_from_copy(dom.lines, i);
					continue;
				},
			};
			ui.set_item_text(dom.lines, i, text, false);
		}
		self.rows = rows;
		self.window = window;
	}

	/// Brings line row `el` (`row`) up to line `i`.
	fn draw_line(&self, ui: &mut Document, el: NodeId, row: &mut LineRow, i: usize) {
		let line = &self.lines[i];
		let gutter = self.gutter(i);
		if row.rev != line.rev || row.gutter.emph != gutter.emph {
			paint_line(
				ui,
				row.txt,
				&self.text[self.ranges[i].clone()],
				line.spans.as_ref(),
				&gutter.emph,
			);
			row.rev = line.rev;
		}
		if row.gutter == gutter {
			return;
		}
		let num = gutter.num.map_or_default(|n| n.to_string());
		ui.set_text(row.gut, &num);
		match gutter.tone {
			Some(tone) => ui.set_attr(el, "data-tone", tone),
			None => ui.remove_attr(el, "data-tone"),
		}
		ui.toggle_class(el, "mk", gutter.tone.is_some());
		match gutter.heat {
			Some(heat) => ui.set_attr(el, "data-heat", heat.to_string()),
			None => ui.remove_attr(el, "data-heat"),
		}
		ui.toggle_class(el, "folded", gutter.folded);
		if gutter.wash != row.gutter.wash {
			ui.toggle_class(el, "wash", gutter.wash.is_some());
			let mut style = ui.style(el);
			if let Some(old) = &row.gutter.wash
				&& gutter.wash.as_ref().map(Wash::property) != Some(old.property())
			{
				style.clear(old.property());
			}
			if let Some(wash) = &gutter.wash {
				style.bind(wash.property(), wash.clone());
			}
		}
		row.gutter = gutter;
	}

	/// Brings fold head `el` (`row`) up to fold `f`, its card host with it.
	fn draw_head(
		&self,
		ui: &mut Document,
		hover: &mut Hover,
		el: NodeId,
		row: &mut HeadRow,
		f: usize,
	) {
		let look = self.head(f);
		if row.look.as_ref() == Some(&look) {
			return;
		}
		let Head { fold, nums: (from, to), spark } = &look;
		let open = fold.open;
		ui.toggle_class(el, "open", open);
		match fold.tone {
			Some(tone) => ui.set_attr(el, "data-tone", tone),
			None => ui.remove_attr(el, "data-tone"),
		}
		ui.set_attr(el, "aria-expanded", if open { "true" } else { "false" });
		// An open card keeps the title it hid and gives it back on closing.
		if !hover.silences(el) {
			let span = line_span(*from, *to, '–');
			let title = if open {
				tr!("code.hide_span", span = span.as_str())
			} else {
				tr!("code.show_span", span = span.as_str())
			};
			ui.set_attr(el, "title", title);
		}
		#[derive(Clone, Copy, PartialEq, Eq, Hash)]
		enum LabelPart {
			Says,
			Seen,
			Closed,
		}
		let mut parts = Vec::with_capacity(2);
		if open {
			let sep = if fold.label.is_some() { " · " } else { "" };
			parts.push((row.label, LabelPart::Says, format!("▾ {}{sep}", line_span(*from, *to, '–'))));
			if let Some(label) = &fold.label {
				parts.push((row.label, LabelPart::Seen, label.clone()));
			}
		} else {
			let label = fold
				.label
				.clone()
				.unwrap_or_else(|| format!("… [{}]", line_span(*from, *to, '-')));
			parts.push((row.label, LabelPart::Closed, label));
		}
		ui.reconcile_children(
			row.label,
			parts,
			|doc, p, part, text| match part {
				LabelPart::Says => {
					let s = doc.create(Tag::Span);
					doc.add_class(s, "sf-fold-says");
					doc.append_text(s, text);
					doc.append(p, s);
					s
				},
				LabelPart::Seen => {
					let s = doc.create(Tag::Span);
					doc.add_class(s, "sf-fold-seen");
					doc.append_text(s, text);
					doc.append(p, s);
					s
				},
				LabelPart::Closed => {
					let t = doc.create_text(text);
					doc.append(p, t);
					t
				},
			},
			|doc, node, _, text| doc.set_text(node, text),
		);
		if row.look.as_ref().is_none_or(|l| l.spark != *spark) {
			// Its bars by place: one keeps its element as the heat moves.
			let bars = view::keyed_rows(ui, row.spark, spark.iter().copied().enumerate(), |doc, _| {
				doc.create(Tag::I)
			});
			for (bar, (heat, error)) in bars {
				ui.style(bar)
					.var("--h", f64::from(heat) / f64::from(HEAT_LEVELS));
				if error {
					ui.set_attr(bar, "data-tone", "error");
				} else {
					ui.remove_attr(bar, "data-tone");
				}
			}
		}
		text::render(ui, row.note, &fold.note);
		ui.toggle_class(row.note, "sf-hidden", fold.note.is_empty());
		ui.set_text(
			row.act,
			&if open {
				tr!("code.collapse")
			} else {
				tr!("code.expand_2")
			},
		);
		if fold.card {
			hover.host_part(el, &self.id, &format!("folds.{}", fold.at));
		} else {
			hover.forget(el);
		}
		row.look = Some(look);
	}
}

/// A fresh, unpainted line row keyed `key`.
fn new_line(ui: &mut Document, key: u64) -> Row {
	let el = ui.create(Tag::Div);
	ui.add_class(el, "sf-ln");
	let gut = ui.create(Tag::Span);
	ui.add_class(gut, "sf-gut");
	ui.set_attr(gut, "aria-hidden", "true");
	let txt = ui.create(Tag::Span);
	ui.add_class(txt, "sf-lt");
	ui.append(el, gut);
	ui.append(el, txt);
	let line = LineRow { gut, txt, rev: 0, gutter: Gutter::default() };
	Row { key, el, part: Part::Line(line) }
}

/// A fresh, undrawn fold head keyed `key`.
fn new_head(ui: &mut Document, key: u64) -> Row {
	let el = ui.create(Tag::Div);
	ui.add_class(el, "sf-ln");
	ui.add_class(el, "sf-fold");
	ui.set_attr(el, "role", "button");
	ui.set_attr(el, "tabindex", "0");
	let part = |ui: &mut Document, class: &str| {
		let span = ui.create(Tag::Span);
		ui.add_class(span, class);
		ui.append(el, span);
		span
	};
	let gut = part(ui, "sf-gut");
	ui.set_attr(gut, "aria-hidden", "true");
	let label = part(ui, "sf-fold-label");
	let spark = part(ui, "sf-fold-spark");
	ui.set_attr(spark, "aria-hidden", "true");
	let note = part(ui, "sf-fold-note");
	let act = part(ui, "sf-fold-act");
	let head = HeadRow { label, spark, note, act, look: None };
	Row { key, el, part: Part::Head(head) }
}

/// A gap row keyed `key`: a `…` in the gutter, in line with the numbers.
fn new_gap(ui: &mut Document, key: u64) -> Row {
	let el = ui.create(Tag::Div);
	ui.add_class(el, "sf-ln");
	ui.add_class(el, "sf-gap");
	ui.set_attr(el, "aria-hidden", "true");
	let gut = ui.create(Tag::Span);
	ui.add_class(gut, "sf-gut");
	ui.append_text(gut, "…");
	ui.append(el, gut);
	Row { key, el, part: Part::Gap }
}

/// Mounts the fixed elements into `el`.
fn build(ui: &mut Document, el: NodeId) -> Dom {
	let head = ui.create(Tag::Div);
	ui.add_class(head, "sf-code-head");
	ui.add_class(head, "sf-hidden");
	chips::append_icon(ui, head, Icon::File);
	let path = ui.create(Tag::Span);
	ui.add_class(path, "sf-code-path");
	ui.append(head, path);
	let body = ui.create(Tag::Div);
	ui.add_class(body, "sf-code-body");
	let lines = ui.create(Tag::Div);
	ui.add_class(lines, "sf-code-lines");
	ui.append(body, lines);
	let more = ui.create(Tag::Button);
	ui.add_class(more, "sf-code-more");
	ui.add_class(more, "sf-hidden");
	ui.append(el, head);
	ui.append(el, body);
	ui.append(el, more);
	Dom { head, path, body, lines, more }
}

/// Hooks the preview button of code node `id`: it opens the folded
/// disclosure around the block, else expands or folds the block.
fn hook_more(cx: &mut Cx<'_>, id: &str, more: NodeId) {
	let key = id.to_owned();
	cx.on(more, EventKind::Click, move |st: &mut State, ui, ev| {
		ev.stop();
		let Some(m) = st.nodes.get_mut(&key) else {
			return;
		};
		let s = m.state::<CodeState>();
		if let Some(fold) = s.fold.clone() {
			st.toggle(ui, &fold);
			return;
		}
		s.expanded = !s.expanded;
		let open = s.expanded;
		st.refit.push(key.clone());
		st.dirty = true;
		st.folded(ui, &key, open);
	});
}

/// Hooks the fold heads in line container `lines` of code node `id`: a
/// click, Enter or Space on one opens or closes its fold.
fn hook_folds(cx: &mut Cx<'_>, id: &str, lines: NodeId) {
	let key = id.to_owned();
	cx.on(lines, EventKind::Click, move |st: &mut State, ui, ev| {
		if toggle_at(st, ui, &key, lines, ev.target) {
			ev.stop();
		}
	});
	let key = id.to_owned();
	cx.on(lines, EventKind::KeyDown, move |st: &mut State, ui, ev| {
		if matches!(ev.key, Some(Key::Enter | Key::Space))
			&& toggle_at(st, ui, &key, lines, ev.target)
		{
			ev.prevent();
			ev.stop();
		}
	});
}

/// Opens or closes the fold of the head `target` is in, if any, under
/// line container `lines` of code node `key`; whether there was one.
fn toggle_at(st: &mut State, ui: &mut Document, key: &str, lines: NodeId, target: NodeId) -> bool {
	let Some(head) = ui
		.inclusive_ancestors(target)
		.take_while(|&n| n != lines)
		.find(|&n| ui.has_class(n, "sf-fold"))
	else {
		return false;
	};
	let Some(m) = st.nodes.get_mut(key) else {
		return false;
	};
	let s = m.state::<CodeState>();
	let Some(start) = s.rows.iter().find(|r| r.el == head).map(|r| r.key & !HEAD) else {
		return false;
	};
	let Some(f) = s.folds.iter().position(|f| f.lines.start as u64 == start) else {
		return false;
	};
	s.toggle(ui, &mut st.chrome.hover, f);
	let open = s.folds[f].open;
	st.refit.push(key.to_owned());
	st.dirty = true;
	st.folded(ui, key, open);
	true
}

/// Hooks overview strip `map` of code node `id`: a primary press on it,
/// and the pointer moving on with the button down, bring the line under
/// the pointer into view.
fn hook_map(cx: &mut Cx<'_>, id: &str, map: NodeId) {
	let key = id.to_owned();
	cx.on(map, EventKind::PointerDown, move |st: &mut State, ui, ev| {
		if ev.button == PointerButton::Primary {
			scrub(st, ui, ev, &key);
		}
	});
	let key = id.to_owned();
	cx.on(map, EventKind::PointerMove, move |st: &mut State, ui, ev| {
		if ui.input().pressed() == Some(PointerButton::Primary) {
			scrub(st, ui, ev, &key);
		}
	});
}

/// Centers the row of the line under pointer event `ev` on code node
/// `key`'s overview: its own, or its closed fold's head.
fn scrub(st: &mut State, ui: &mut Document, ev: &mut Event, key: &str) {
	let Some(m) = st.nodes.get_mut(key) else {
		return;
	};
	let s = m.state::<CodeState>();
	let (Some(dom), Some(map)) = (s.dom, s.overview.as_ref()) else {
		return;
	};
	let Some(line) = map.line_at(ui, ev.x).filter(|&l| l < s.lines.len()) else {
		return;
	};
	ev.stop();
	let lines = dom.lines;
	let at = s.row_of(line);
	ui.after_layout(lines, move |ui| center_item(ui, lines, at));
	st.refit.push(key.to_owned());
	st.dirty = true;
}

/// Scrolls the nearest ancestor of virtual container `lines` that scrolls
/// vertically so its item `at` sits in the middle of it. (The code body
/// itself only scrolls sideways, so `reveal_item`, which takes the
/// nearest scroll container, would not move.)
fn center_item(ui: &mut Document, lines: NodeId, at: usize) {
	// A patch or fold may have shortened the list since the pointer event.
	if at >= ui.items_len(lines) {
		return;
	}
	let Some(scroller) = ui
		.inclusive_ancestors(lines)
		.find(|&n| ui.user_scrollable(n)[1])
	else {
		return;
	};
	let mid =
		ui.rect_now(lines).raw().y + ui.item_top(lines, at) + ui.item_extent(lines, at).px / 2.0;
	let view = ui.rect_now(scroller).raw().y + ui.client_size(scroller).h / 2.0;
	let (left, top) = {
		let s = ui.node(scroller).scroll;
		(s.x, s.y)
	};
	ui.scroll_to(scroller, left, top + mid - view, ScrollBehavior::Instant);
}

/// The tone named `name`, if Tern has it.
fn tone(name: &str) -> Option<&'static str> {
	TONES.iter().copied().find(|&t| t == name)
}

/// The heat level (0..=[`HEAT_LEVELS`]) of a score, clamped to 0–1; a
/// non-finite score is 0.
fn heat_level(score: f64) -> u8 {
	let score = if score.is_finite() {
		score.clamp(0.0, 1.0)
	} else {
		0.0
	};
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "0..=10")]
	let level = (score * f64::from(HEAT_LEVELS)).round() as u8;
	level
}

/// Keep the levels, not the colors: the row inherits its ramp from `.sf-code`.
#[derive(Clone, Debug, PartialEq)]
enum Wash {
	Flat(u8),
	Gradient(Arc<[u8]>),
}

impl Wash {
	fn new(scores: &[serde_json::Value], heat: Option<u8>) -> Option<Self> {
		let level = |v: &serde_json::Value| heat_level(v.as_f64().unwrap_or(0.0));
		let flat = match scores {
			[] => heat?,
			[v] => level(v),
			_ => {
				let levels: Arc<[u8]> = scores.iter().map(level).collect();
				return levels
					.iter()
					.any(|&l| l != 0)
					.then_some(Self::Gradient(levels));
			},
		};
		(flat != 0).then_some(Self::Flat(flat))
	}

	fn property(&self) -> Property {
		match self {
			Self::Flat(_) => Property::BackgroundColor,
			Self::Gradient(_) => Property::BackgroundImage,
		}
	}
}

impl css::Binding for Wash {
	fn resolve(&self, vars: &mut dyn css::Variables) -> Option<css::Value> {
		match self {
			Self::Flat(level) => vars.color(RAMP[usize::from(*level)]).map(css::Value::Color),
			Self::Gradient(levels) => {
				let mut stops = Vec::with_capacity(levels.len());
				for &level in levels.iter() {
					let color = vars.color(RAMP[usize::from(level)])?;
					stops.push(css::ColorStop { color, position: None });
				}
				let gradient = css::LinearGradient {
					direction:     css::LinearDirection::Angle(90.0),
					interpolation: css::GradientInterpolation::Srgb,
					repeating:     false,
					stops:         stops.into(),
				};
				Some(css::Value::Images([css::Image::Linear(gradient)].into()))
			},
		}
	}
}

impl fmt::Display for Wash {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Flat(level) => write!(f, "var({})", RAMP[usize::from(*level)]),
			Self::Gradient(levels) => {
				f.write_str("linear-gradient(90deg")?;
				for &level in levels.iter() {
					write!(f, ", var({})", RAMP[usize::from(level)])?;
				}
				f.write_str(")")
			},
		}
	}
}

/// `lines A–B` (`dash` between them), or `line A` for one line.
fn line_span(from: usize, to: usize, dash: char) -> String {
	if from == to {
		tr!("code.line", number = from)
	} else {
		tr!("code.line_range", from = from, dash = dash.to_string(), to = to)
	}
}

/// The `folds` over `n` lines numbered by `numbering`, sorted by their first
/// line: one with a bad range, past the lines or overlapping one before it
/// is dropped. A fold keeps the open state `old` drew it with at the same
/// first line; a new one takes its `open`.
fn folds(p: Props<'_>, numbering: &Numbering, n: usize, old: &[Fold]) -> Vec<Fold> {
	let mut folds: Vec<Fold> = p
		.arr("folds")
		.iter()
		.enumerate()
		.filter_map(|(at, v)| {
			let f = Props(v.as_object()?);
			let (from, to) = (f.count("from")?, f.count("to")?);
			let lines = numbering.index(from)?..numbering.index(to)? + 1;
			if lines.is_empty() || lines.end > n {
				return None;
			}
			let label = f.str("label").map(str::to_owned);
			let open = old
				.iter()
				.find(|o| o.lines.start == lines.start)
				.map_or_else(|| f.flag("open"), |o| o.open);
			Some(Fold {
				lines,
				at,
				label,
				note: f.text("note"),
				tone: f.str("tone").and_then(tone),
				card: f.obj("hovercard").is_some(),
				open,
			})
		})
		.collect();
	folds.sort_by_key(|f| f.lines.start);
	let mut end = 0;
	folds.retain(|f| {
		let apart = f.lines.start >= end;
		if apart {
			end = f.lines.end;
		}
		apart
	});
	folds
}

/// Marks by line index: `[{line, tone, heat, wash, ranges}]` with `line` in
/// `numbering`; `heat` and each `wash` score clamped to 0–1 and rounded to
/// a level ([`heat_level`]), a `wash` score that is no number reading as 0;
/// no tone reads as `accent` unless the mark has a heat or a wash, an
/// unknown one always does.
fn marks(p: Props<'_>, numbering: &Numbering) -> HashMap<usize, Mark> {
	p.arr("marks")
		.iter()
		.filter_map(|v| {
			let m = Props(v.as_object()?);
			let index = numbering.index(m.count("line")?)?;
			let heat = m.num("heat").map(heat_level);
			let scores = m.arr("wash");
			let wash = Wash::new(scores, heat);
			let tone = match m.str("tone") {
				Some(t) => Some(tone(t).unwrap_or("accent")),
				None if heat.is_some() || !scores.is_empty() => None,
				None => Some("accent"),
			};
			let mut ranges: Vec<Range<usize>> = m
				.arr("ranges")
				.iter()
				.filter_map(|r| {
					let r = r.as_array()?;
					let (s, e) = (r.first()?.as_u64()? as usize, r.get(1)?.as_u64()? as usize);
					(s < e).then_some(s..e)
				})
				.collect();
			ranges.sort_by_key(|r| r.start);
			Some((index, Mark { tone, heat, emph: ranges, wash }))
		})
		.collect()
}

/// Builds or patches a `code` node (see the module docs).
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, _pass: Pass) {
	let p = Props(node.props());
	let el = m.el;
	let ui = &mut *cx.ui;
	let s = m.state::<CodeState>();
	let fresh = s.dom.is_none();
	let dom = *s.dom.get_or_insert_with(|| build(ui, el));
	if fresh {
		node.id().clone_into(&mut s.id);
	}
	cx.st.track_items(dom.lines);
	let preview = p
		.obj("preview")
		.and_then(|v| v.count("lines"))
		.filter(|&n| n > 0);
	if preview != s.preview {
		s.preview = preview;
		s.expanded = false;
	}
	let path = p.str("path").filter(|x| !x.is_empty());
	if s.path.as_deref() != path {
		if let Some(path) = path {
			path_label(ui, dom.path, path);
		}
		ui.toggle_class(dom.head, "sf-hidden", path.is_none());
		s.path = path.map(str::to_owned);
	}
	let changed = s.set_text(p.str("text").unwrap_or_default());
	s.numbers = p.flag("numbers");
	s.numbering = Numbering::of(p, s.lines.len());
	s.marks = marks(p, &s.numbering);
	ui.toggle_class(el, "matches", s.marks.values().any(Mark::hit));
	s.folds = folds(p, &s.numbering, s.lines.len(), &s.folds);
	let restructured = s.build_items();
	let grammar = p
		.str("lang")
		.filter(|l| !l.is_empty())
		.map(|l| Grammar::Name(l.to_owned()))
		.or_else(|| path.map(|p| Grammar::Path(p.to_owned())));
	let mut started = None;
	if changed.is_some() || grammar != s.grammar {
		// The checkpoints hold this grammar's states.
		let edit = changed.filter(|_| grammar == s.grammar);
		if let Some(g) = &grammar {
			// Scrolled back in, or shown again: the spans a block of this
			// text left as it unmounted.
			let kept = fresh
				.then(|| recall(memo_key(g, &*s.text)))
				.flatten()
				.filter(|kept| kept.len() == s.lines.len());
			if let Some(kept) = kept {
				for (l, spans) in s.lines.iter_mut().zip(kept) {
					l.spans = Some(spans);
				}
				s.hl = None;
			} else {
				let (text, rows) = (Arc::clone(&s.text), s.drawn_ranges());
				match (&mut s.hl, edit) {
					(Some(hl), Some(changed)) => hl.edit(g.clone(), text, rows, changed),
					_ => s.hl = Some(Hl::source(g.clone(), text, rows, FIRST_LINES)),
				}
				started = s.hl.as_ref().map(Hl::generation);
			}
		} else if grammar != s.grammar {
			s.hl = None;
			// The grammar went away: back to plain lines.
			for l in &mut s.lines {
				if l.spans.take().is_some() {
					s.rev += 1;
					l.rev = s.rev;
				}
			}
		}
		s.grammar = grammar;
	}
	// The program's `wrap`, else the user's Wrap code setting.
	let wrap = p.bool("wrap").unwrap_or(cx.env.wrap_code);
	let rewrapped = s.wrap != wrap;
	s.wrap = wrap;
	ui.toggle_class(el, "numbers", s.numbers);
	ui.toggle_class(el, "wrap", wrap);
	let gutter = s.gutter_px(cx.env.cell.w);
	ui.style(dom.body)
		.var("--sf-gw", Length::Px(cx.st.css(gutter)));
	let width = ui.client_size(dom.lines).w;
	let width = if width > 0.0 { width } else { ui.viewport.w };
	s.reflow(
		ui,
		dom.lines,
		width - gutter,
		cx.env.cell.w,
		cx.st.line,
		changed.is_some() || restructured || rewrapped,
	);
	let window = s.window_wanted(ui, dom.lines);
	let reach = s.reach_of(&window);
	if let Some(epoch) = s.hl.as_mut().and_then(|hl| hl.reach(reach)) {
		started = Some(epoch);
	}
	s.sync_rows(ui, &mut cx.st.chrome.hover, dom, window);
	let mapped = p.flag("overview");
	let built = mapped && s.overview.is_none();
	if built {
		s.overview = Some(overview::Overview::build(ui, el, dom.body));
	}
	s.strip = if mapped { s.map_bars() } else { Vec::new() };
	if let Some(map) = s.overview.as_mut() {
		map.show(ui, mapped);
		if mapped {
			map.draw(ui, &s.strip);
		}
	}
	s.mapped = mapped;
	let map = s.overview.as_ref().map(overview::Overview::el);
	m.fit = Some(FitWhen {
		resize: true,
		scroll: true,
		box_size: true,
		items: Some(dom.lines),
		..FitWhen::default()
	});
	if fresh {
		hook_more(cx, node.id(), dom.more);
		hook_folds(cx, node.id(), dom.lines);
	}
	if let Some(map) = map.filter(|_| built) {
		hook_map(cx, node.id(), map);
	}
	// The lines' height is the engine's (measured rows, estimated ones), known
	// without a layout: clamped here, the block's first style pass has what
	// the first fit would otherwise add after it and restyle the block for.
	clamp(cx, node, m);
	if let Some(epoch) = started {
		poll::<CodeState>(cx.ui, Rc::downgrade(cx.rc), el, node.id().to_owned(), epoch);
	}
}

/// Leaves a finished highlight's spans in the app-wide [`Memo`] as the
/// block unmounts or its view goes.
pub fn unmount(m: &mut Mounted) {
	let Some(s) = m
		.state
		.as_mut()
		.and_then(|state| state.downcast_mut::<CodeState>())
		.filter(|s| s.hl.as_ref().is_none_or(|hl| !hl.running()))
	else {
		return;
	};
	let Some(g) = &s.grammar else {
		return;
	};
	let key = memo_key(g, &*s.text);
	if let Some(spans) = s.lines.iter_mut().map(|l| l.spans.take()).collect() {
		remember(key, spans);
	}
}

/// Lets go of the card hosts among node `m`'s fold heads as it goes.
pub(crate) fn unhost(hover: &mut Hover, m: &Mounted) {
	let Some(s) = m.get::<CodeState>() else {
		return;
	};
	for row in &s.rows {
		if matches!(row.part, Part::Head(_)) {
			hover.forget(row.el);
		}
	}
}

/// Clamps the body to the preview (see the module docs) before [`fit`]
/// mounts the rows the clamped body reaches. [`render`] clamps too, by the
/// same height, so a fit only changes what a measurement moved.
pub fn clamp(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let opened = cx.opened(node);
	let fold = cx.folded(node);
	let line = cx.st.line;
	let zoom = cx.st.zoom;
	let el = m.el;
	let s = m.state::<CodeState>();
	let Some(dom) = s.dom else {
		return;
	};
	s.fold = fold;
	// The lines' drawn height: measured rows, estimated ones unmounted; it
	// does not change with the clamp.
	let natural = cx.ui.items_total(dom.lines);
	let preview = s.preview.filter(|_| !opened).and_then(|n| {
		#[expect(clippy::cast_precision_loss, reason = "a small line count")]
		let px = n as f32 * line;
		layout::clamp_state(natural, px, line).map(|hidden| (px, hidden))
	});
	// Inside a folded disclosure the button opens it: the block stays clamped.
	let shut = preview.filter(|_| !s.expanded || s.fold.is_some());
	cx.ui.toggle_class(el, "clamped", shut.is_some());
	if let Some((px, _)) = shut {
		let css = px / zoom;
		if s.clamp_px != Some(css) {
			s.clamp_px = Some(css);
			cx.ui.style(dom.body).var("--sf-clamp", Length::Px(css));
		}
	}
	let note = preview.map(|(_, hidden)| match shut {
		None => Note::Less,
		Some(_) if s.fold.is_some() => Note::Open,
		Some(_) => Note::More(hidden),
	});
	if note != s.note {
		s.note = note;
		more_note(cx.ui, dom.more, note);
	}
}

/// Draws the preview button (`None` hides it).
fn more_note(ui: &mut Document, more: NodeId, note: Option<Note>) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum Part {
		Label,
		Chev,
	}
	let Some(note) = note else {
		ui.reconcile_children(
			more,
			std::iter::empty::<(NodeId, Part, ())>(),
			|_, _, _, ()| unreachable!(),
			|_, _, _, ()| {},
		);
		ui.add_class(more, "sf-hidden");
		return;
	};
	ui.remove_class(more, "sf-hidden");
	let (label, title) = match note {
		Note::Less => (tr!("code.show_less").into_owned(), tr!("code.show_fewer_lines")),
		Note::Open => (tr!("code.expand").into_owned(), tr!("code.show_all_lines")),
		Note::More(n) => (tr!("code.more_lines", count = n), tr!("code.show_all_lines")),
	};
	let open = note == Note::Less;
	ui.reconcile_children(
		more,
		[(more, Part::Label, ()), (more, Part::Chev, ())],
		|doc, p, part, ()| match part {
			Part::Label => {
				let t = doc.create_text(&label);
				doc.append(p, t);
				t
			},
			Part::Chev => {
				let chev = chips::append_icon(doc, p, Icon::Chev);
				doc.add_class(chev, "chev");
				chev
			},
		},
		|doc, node, part, ()| {
			if matches!(part, Part::Label) {
				doc.set_text(node, &label);
			}
		},
	);
	ui.toggle_class(more, "open", open);
	ui.set_attr(more, "title", title);
	ui.set_attr(more, "aria-expanded", if open { "true" } else { "false" });
}

/// Mounts the rows the engine wants for the block's line container (a
/// find target's rows while one is held) after layout, and moves the
/// overview's bracket over the lines in view.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let el = m.el;
	let s = m.state::<CodeState>();
	let Some(dom) = s.dom else {
		return;
	};
	let width = cx.ui.client_size(dom.lines).w;
	if width > 0.0 {
		let gutter = s.gutter_px(cx.env.cell.w);
		s.reflow(cx.ui, dom.lines, width - gutter, cx.env.cell.w, cx.st.line, false);
	}
	let window = s.window_wanted(cx.ui, dom.lines);
	let reach = s.reach_of(&window);
	if let Some(epoch) = s.hl.as_mut().and_then(|hl| hl.reach(reach)) {
		poll::<CodeState>(cx.ui, Rc::downgrade(cx.rc), el, node.id().to_owned(), epoch);
	}
	if window != s.window || cx.ui.items_pending(dom.lines) {
		s.sync_rows(cx.ui, &mut cx.st.chrome.hover, dom, window);
	}
	let mapped = s.mapped;
	if mapped {
		let view = s.in_view(cx.ui, dom.lines);
		if let Some(map) = s.overview.as_mut() {
			// Laid out now: its width may bucket the lines anew.
			map.draw(cx.ui, &s.strip);
			map.view(cx.ui, view);
		}
	}
	// The engine picks the wanted rows after every layout, whatever moved
	// the block's clip viewport: follow them whenever they or their extents
	// move, and the wrap width with the block's box; the overview's bracket
	// follows the clip viewport.
	m.fit = Some(FitWhen {
		resize: true,
		scroll: mapped,
		box_size: true,
		items: Some(dom.lines),
		..FitWhen::default()
	});
	if cx.ui.items_pending(dom.lines) {
		let now = cx.ui.now;
		cx.ui.wake_at(now);
	}
}

/// The mounted row drawing find occurrence `nth` of `query` and the
/// occurrence's number within it, the closed fold its line is in opened;
/// `Err` with where the row will be (viewport px) while it is not mounted:
/// the host scrolls there and the rows follow the clip viewport as ever.
/// `None` when the text holds no such occurrence.
pub(crate) fn reveal_hit(
	cx: &mut Cx<'_>,
	m: &mut Mounted,
	query: &crate::find::Query,
	nth: usize,
) -> Option<Result<(NodeId, usize), gfx::Rect>> {
	let s = m.state::<CodeState>();
	let byte = query.find_in(&s.text).nth(nth)?.start;
	let index = s
		.ranges
		.partition_point(|range| range.start <= byte)
		.saturating_sub(1);
	let dom = s.dom?;
	if let Some(f) = s.fold_of(index).filter(|&f| !s.folds[f].open) {
		s.toggle(cx.ui, &mut cx.st.chrome.hover, f);
	}
	if let Some(Row { part: Part::Line(row), .. }) =
		s.rows.iter().find(|row| row.key == index as u64)
	{
		let skipped = query.find_in(&s.text[..s.ranges[index].start]).count();
		return Some(Ok((row.txt, nth.saturating_sub(skipped))));
	}
	let at = s.row_of(index);
	let r = cx.ui.rect(dom.lines).raw();
	let top = cx.ui.item_top(dom.lines, at);
	let h = cx.ui.item_extent(dom.lines, at).px;
	Some(Err(gfx::Rect::from_origin_size(
		r.origin() + gfx::Vec2::new(0.0, top),
		gfx::Size::new(r.w, h.max(1.0)),
	)))
}

#[cfg(test)]
mod tests {
	use stencil_highlight::Token;

	use super::*;

	#[test]
	fn flat_and_gradient_washes_follow_the_inherited_ramp() {
		use stencil_ui::color::Rgba;

		let mut ui = Document::new();
		let code = ui.root();
		let flat = ui.create(Tag::Div);
		let gradient = ui.create(Tag::Div);
		ui.append(code, flat);
		ui.append(code, gradient);
		ui.style(flat)
			.bind(Property::BackgroundColor, Wash::Flat(3));
		ui.style(gradient)
			.bind(Property::BackgroundImage, Wash::Gradient(Arc::from([0, 3])));
		ui.style(code).var("--sf-wash-0", Rgba::TRANSPARENT);
		for ink in [Rgba::BLACK, Rgba::new(1.0, 0.0, 0.0, 1.0)] {
			ui.style(code).var("--sf-wash-3", ink);
			ui.resolve_styles(code);
			let flat_style = &ui.node(flat).style().computed;
			assert_eq!(flat_style.get(Property::BackgroundColor), &css::Value::Color(ink));
			let image_style = &ui.node(gradient).style().computed;
			let css::Value::Images(images) = image_style.get(Property::BackgroundImage) else {
				panic!("missing wash");
			};
			let css::Image::Linear(wash) = &images[0] else {
				panic!("expected a linear wash")
			};
			assert_eq!(wash.stops[0].color, Rgba::TRANSPARENT);
			assert_eq!(wash.stops[1].color, ink);
		}
	}

	#[test]
	fn digits_count_decimal_places() {
		assert_eq!(digits(0), 1);
		assert_eq!(digits(9), 1);
		assert_eq!(digits(10), 2);
		assert_eq!(digits(12_345), 5);
	}

	#[test]
	fn a_block_without_lines_numbers_its_gutter_from_start() {
		let mut s = CodeState::default();
		assert_eq!(s.set_text(""), None, "an empty block stays empty");
		let props = serde_json::Map::new();
		s.numbering = Numbering::of(Props(&props), s.lines.len());
		assert_eq!(s.gutter_px(10.0), 10.0);
		let serde_json::Value::Object(props) = serde_json::json!({"nums": [], "start": 7}) else {
			unreachable!()
		};
		assert_eq!(Numbering::of(Props(&props), 0).num(0), 7);
	}

	#[test]
	fn empty_spans_land_on_a_plain_line_without_a_new_revision() {
		let mut ui = Document::new();
		let mut s = CodeState::default();
		assert_eq!(s.set_text("let a;\n"), Some(0));
		let revs: Vec<u64> = s.lines.iter().map(|l| l.rev).collect();
		s.land(&mut ui, 0, 1, Spans::new());
		assert_eq!(s.lines[1].rev, revs[1], "nothing to paint anew");
		assert_eq!(s.lines[1].spans, Some(Spans::new()), "the highlight is kept");
		s.land(&mut ui, 0, 0, vec![(Token::Keyword, 0..3)]);
		assert_ne!(s.lines[0].rev, revs[0], "tokens repaint the line");
		let painted = s.lines[0].rev;
		s.land(&mut ui, 0, 0, Spans::new());
		assert_ne!(s.lines[0].rev, painted, "losing them does too");
	}

	#[test]
	fn text_updates_keep_unchanged_lines_and_their_revisions() {
		let mut s = CodeState::default();
		assert_eq!(s.set_text("a\nb\nc"), Some(0));
		let revs: Vec<u64> = s.lines.iter().map(|l| l.rev).collect();
		assert_eq!(s.set_text("a\nB\nc\nd"), Some(1), "the first changed line");
		assert_eq!(s.lines[0].rev, revs[0]);
		assert_ne!(s.lines[1].rev, revs[1]);
		assert_eq!(s.lines[2].rev, revs[2]);
		assert_eq!(s.lines.len(), 4);
		assert_eq!(s.set_text("a"), Some(1), "lines only went: the new end");
		assert_eq!(s.lines.len(), 1);
		assert_eq!(s.set_text("a"), None);
	}

	#[test]
	fn a_finished_highlight_resumes_an_edit_near_its_end() {
		let mut ui = Document::new();
		let mut s = CodeState::default();
		let text = (0..200)
			.map(|i| format!("let v{i} = {i};\n"))
			.collect::<Vec<_>>()
			.concat();
		s.set_text(&text);
		let g = Grammar::Name(String::from("rust"));
		let hl = Hl::source(g.clone(), Arc::clone(&s.text), s.drawn_ranges(), FIRST_LINES);
		let epoch = hl.generation();
		s.hl = Some(hl);
		stencil_highlight::settle();
		while step(&mut ui, &mut s, epoch) {}
		assert!(s.hl.as_ref().is_some_and(|hl| !hl.running()), "the job finished");
		// A streamed text grows its last line.
		let changed = s.set_text(&format!("{text}let tail")).expect("changed");
		assert_eq!(changed, 200);
		let (text, rows) = (Arc::clone(&s.text), s.drawn_ranges());
		let hl = s.hl.as_mut().expect("kept");
		hl.edit(g, text, rows, changed);
		assert!(hl.next[0] > changed / 2, "lexing restarted at line {}", hl.next[0]);
		assert!(hl.next[0] <= changed);
	}

	#[test]
	fn an_edit_before_a_poll_relexes_the_lines_that_never_landed() {
		let mut ui = Document::new();
		let mut s = CodeState::default();
		use std::fmt::Write as _;
		let text = (0..40).fold(String::new(), |mut t, i| {
			let _ = writeln!(t, "let v{i} = {i};");
			t
		});
		s.set_text(&text);
		let g = Grammar::Name(String::from("rust"));
		s.hl = Some(Hl::source(g.clone(), Arc::clone(&s.text), s.drawn_ranges(), FIRST_LINES));
		// The job publishes every line and a checkpoint past the first 32,
		// but the text streams on before a poll lands them.
		stencil_highlight::settle();
		let changed = s.set_text(&format!("{text}let tail")).expect("changed");
		let (text, rows) = (Arc::clone(&s.text), s.drawn_ranges());
		let hl = s.hl.as_mut().expect("kept");
		hl.edit(g, text, rows, changed);
		let epoch = hl.generation();
		stencil_highlight::settle();
		while step(&mut ui, &mut s, epoch) {}
		let plain: Vec<usize> = (0..s.lines.len())
			.filter(|&i| s.lines[i].spans.is_none())
			.collect();
		assert!(plain.is_empty(), "lines {plain:?} never got spans");
	}
}
