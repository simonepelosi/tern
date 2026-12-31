//! Inline AI Assistant: a prompt block in the code's flow above
//! the lines it rewrites, the answer streaming in as an inline diff, and
//! per-change Accept/Reject, Accept All (`⌘⏎`), Close (`Esc`) and follow-up
//! refinement.
//!
//! The prompt block takes blank phantom rows of room above the range, so the
//! code moves down for it; it runs the text's width between two hairlines:
//! the close button in the gutter, the prompt in the code font, the model and
//! one action (Transform ⏎, Stop while streaming, Accept, or Restart once the
//! prompt changed or the answer failed). A gutter band marks the range.
//!
//! While the answer streams, it is aligned against the head of the range it
//! has reached ([`reach`]): the lines after it are pending (faded, on the
//! band's faint part) rather than deleted, and new lines appear where the
//! answer is. The document stays untouched until accepted:
//! - Original lines removed or replaced are tinted red (`TINT_DEL`) with
//!   word-level diff highlights.
//! - Proposed lines render directly below them as green phantom rows
//!   (`PHANTOM_AI_ADD`, `TINT_ADD`) via [`DisplayMap`].
//! - Accepting commits all accepted hunks in a single clean undoable
//!   [`Transaction`] (`EditKind::Replace`) so `⌘Z` reverts the entire AI
//!   transform in one step and OT syncs it cleanly to the daemon hub.

use std::ops::Range;

use smallvec::SmallVec;
use stencil_icons::{Icon, IconHandle};
use stencil_textbuf::{ChangeSet, EditKind, Selection, Selections, Transaction};
use stencil_ui::{
	Event, EventKind, Key, NodeId, Tag,
	css::{Length, Property as P},
	ui,
};

use crate::{CodeAction, CodeView, Document, Layout, eol_str, git, host};

/// Maximum context bytes gathered before the selected range.
const PREFIX_CONTEXT_BYTES: usize = 3_000;
/// Maximum context bytes gathered after the selected range.
const SUFFIX_CONTEXT_BYTES: usize = 2_000;
/// Maximum Myers edit distance before collapsing into one replacement hunk.
const MAX_DIFF_EDIT: usize = 4_096;
/// Maximum lines in one hunk for word-level diffing.
const MAX_WORD_DIFF_LINES: usize = 128;
/// The prompt block's row (CSS px); its room rounds up to whole rows.
const BAR_H: f64 = 30.0;
/// The failure note under the prompt row (CSS px).
const NOTE_H: f64 = 22.0;
/// The per-change Reject/Accept bar's height (`.ed-hunk`, CSS px).
const HUNK_BAR_H: f64 = 24.0;

/// Request handed to [`CodeAction::InlineAiSubmit`] when the user submits or
/// refines an inline edit prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineAiRequest {
	/// User instruction (or follow-up refinement).
	pub prompt:         String,
	/// Original text of the targeted line range.
	pub selected_text:  String,
	/// Document byte range targeted for replacement.
	pub anchor_range:   Range<usize>,
	/// Zero-based line range targeted for replacement.
	pub anchor_lines:   Range<usize>,
	/// Surrounding code immediately before `anchor_range`.
	pub prefix_context: String,
	/// Surrounding code immediately after `anchor_range`.
	pub suffix_context: String,
	/// Language display name, if known.
	pub language:       Option<String>,
	/// Prior `(prompt, proposed_code)` turns for follow-up refinement.
	pub history:        Vec<(String, String)>,
}

/// Lifecycle state of an [`InlineAiSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineAiStatus {
	/// Prompt bar is open, awaiting user input.
	Idle,
	/// Provider is streaming chunks; diff hunks update live.
	Streaming,
	/// Response finished; user can accept/reject individual hunks or refine.
	Review,
	/// Provider reported an error; user can retry or dismiss.
	Error(String),
}

/// Resolution state of one [`AiHunk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkState {
	/// Awaiting user decision.
	Pending,
	/// Marked accepted (will be applied on commit).
	Accepted,
	/// Marked rejected (original lines kept untouched).
	Rejected,
}

/// One diff hunk between the original targeted lines and the AI's proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiHunk {
	/// Stable hunk id within the current diff pass.
	pub id:        usize,
	/// Zero-based line range within `original_lines`.
	pub old_lines: Range<usize>,
	/// Zero-based line range within `proposed_lines`.
	pub new_lines: Range<usize>,
	/// Original lines removed/replaced by this hunk.
	pub deleted:   Vec<String>,
	/// Proposed lines inserted by this hunk.
	pub inserted:  Vec<String>,
	/// Current decision state.
	pub state:     HunkState,
	/// Word-level changed byte ranges on each line of `deleted`.
	pub word_old:  Vec<git::Marks>,
	/// Word-level changed byte ranges on each line of `inserted`.
	pub word_new:  Vec<git::Marks>,
}

/// Mounted DOM nodes of the prompt block and the per-change controls.
struct BarNodes {
	/// `.ed-ai-bar`, in the room above the range.
	root:     NodeId,
	/// `<input>` prompt field.
	input:    NodeId,
	/// The model's label.
	provider: NodeId,
	/// The failure under the prompt row.
	note:     NodeId,
	/// Per-change Reject/Accept bars `(hunk_id, node)`.
	hunks:    Vec<(usize, NodeId)>,
}

/// How an original line of the range shows.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AiLine<'a> {
	/// No answer yet (open, or failed): on the band's faint part.
	Waiting,
	/// The streaming answer has not reached it: faded, on the faint part.
	Pending,
	/// Removed or replaced by an active change, with its changed words.
	Deleted(Option<&'a git::Marks>),
	/// Kept as it is.
	Kept,
}

/// Active inline AI edit session anchored to a document range.
pub struct InlineAiSession {
	/// Document byte range targeted for replacement (line-aligned).
	pub anchor_range:   Range<usize>,
	/// Zero-based line range targeted for replacement.
	pub anchor_lines:   Range<usize>,
	/// Original text snapshot of `anchor_range`.
	pub original_text:  String,
	/// Original lines (without line terminators).
	pub original_lines: Vec<String>,
	/// Hashes of `original_lines`, for diffing.
	original_hashes:    Vec<u64>,
	/// Whether `original_text` ended with a line break.
	trailing_newline:   bool,
	/// Document version when opened.
	pub base_version:   u64,
	/// Most recent submitted prompt.
	pub prompt:         String,
	/// Prior `(prompt, proposed_code)` turns for follow-up refinement.
	pub history:        Vec<(String, String)>,
	/// Current session status.
	pub status:         InlineAiStatus,
	/// Display label of the active AI model/provider.
	pub provider_label: String,
	/// Raw streamed output from the provider.
	pub streamed_raw:   String,
	/// Fence-stripped proposed code text.
	pub proposed_text:  String,
	/// Proposed lines (without line terminators).
	pub proposed_lines: Vec<String>,
	/// Live diff hunks between `original_lines` and `proposed_lines`.
	pub hunks:          Vec<AiHunk>,
	/// Original lines the answer has reached: while streaming, those after
	/// it are pending; once stopped, they stay as they are.
	pub reached:        usize,
	/// Rows of room the prompt block takes above the range.
	room:               u32,
	/// The prompt block's nodes (present while mounted).
	nodes:              Option<BarNodes>,
}

impl InlineAiSession {
	/// Creates a headless session targeting `anchor_lines` / `anchor_range`
	/// with `original_text`.
	pub fn new(
		anchor_range: Range<usize>,
		anchor_lines: Range<usize>,
		original_text: String,
		base_version: u64,
		provider_label: impl Into<String>,
	) -> Self {
		let trailing_newline = original_text.ends_with('\n') || original_text.ends_with('\r');
		let original_lines = split_lines_lossless(&original_text);
		let original_hashes = line_hashes(&original_lines);
		Self {
			anchor_range,
			anchor_lines,
			original_text,
			original_lines,
			original_hashes,
			trailing_newline,
			base_version,
			prompt: String::new(),
			history: Vec::new(),
			status: InlineAiStatus::Idle,
			provider_label: provider_label.into(),
			streamed_raw: String::new(),
			proposed_text: String::new(),
			proposed_lines: Vec::new(),
			hunks: Vec::new(),
			reached: 0,
			room: 0,
			nodes: None,
		}
	}

	/// Appends a streamed chunk and recomputes inline diff hunks live.
	pub fn push_chunk(&mut self, chunk: &str) {
		if chunk.is_empty() {
			return;
		}
		self.streamed_raw.push_str(chunk);
		self.recompute_diff();
	}

	/// Replaces the streamed output cleanly and recomputes inline diff hunks.
	pub fn set_proposed(&mut self, proposed: &str) {
		proposed.clone_into(&mut self.streamed_raw);
		self.recompute_diff();
	}

	/// Recomputes `proposed_text`, `proposed_lines`, `reached` and `hunks`
	/// from `streamed_raw`. While streaming, the answer so far is diffed
	/// against the head of the original it has [`reach`]ed, and an unfinished
	/// last line still retyping the next original line waits for its end.
	fn recompute_diff(&mut self) {
		self.proposed_text = extract_code_from_stream(&self.streamed_raw);
		self.proposed_lines = split_lines_lossless(&self.proposed_text);
		let new = line_hashes(&self.proposed_lines);
		let old = &self.original_hashes;
		if self.status != InlineAiStatus::Streaming {
			self.reached = old.len();
			self.hunks = compute_hunks(&self.original_lines, &self.proposed_lines, old, &new);
			return;
		}
		let mut shown = new.len();
		if !self.proposed_text.ends_with('\n')
			&& let Some(last) = self.proposed_lines.last()
		{
			let at = reach(old, &new[..shown - 1]);
			if self
				.original_lines
				.get(at)
				.is_some_and(|line| line.starts_with(last.as_str()))
			{
				shown -= 1;
			}
		}
		self.reached = reach(old, &new[..shown]);
		self.hunks = compute_hunks(
			&self.original_lines[..self.reached],
			&self.proposed_lines[..shown],
			&old[..self.reached],
			&new[..shown],
		);
	}

	/// Rows of the prompt block's room above document line `line`.
	pub(crate) fn room_above(&self, line: usize) -> u32 {
		if line == self.anchor_lines.start {
			self.room
		} else {
			0
		}
	}

	/// How document line `line` shows, when it is in the range.
	pub(crate) fn line(&self, line: usize) -> Option<AiLine<'_>> {
		if !self.anchor_lines.contains(&line) {
			return None;
		}
		let rel = line - self.anchor_lines.start;
		Some(match self.status {
			InlineAiStatus::Idle | InlineAiStatus::Error(_) => AiLine::Waiting,
			InlineAiStatus::Streaming if rel >= self.reached => AiLine::Pending,
			_ => self
				.hunks
				.iter()
				.find(|h| h.state != HunkState::Rejected && h.old_lines.contains(&rel))
				.map_or(AiLine::Kept, |h| AiLine::Deleted(h.word_old.get(rel - h.old_lines.start))),
		})
	}

	/// Number of hunks still in [`HunkState::Pending`].
	pub fn pending_count(&self) -> usize {
		self
			.hunks
			.iter()
			.filter(|h| h.state == HunkState::Pending)
			.count()
	}

	/// Number of hunks currently marked [`HunkState::Accepted`].
	pub fn accepted_count(&self) -> usize {
		self
			.hunks
			.iter()
			.filter(|h| h.state == HunkState::Accepted)
			.count()
	}

	/// Marks hunk `hunk_id` as accepted; returns `true` if found.
	pub fn mark_hunk_accepted(&mut self, hunk_id: usize) -> bool {
		let Some(h) = self.hunks.iter_mut().find(|h| h.id == hunk_id) else {
			return false;
		};
		h.state = HunkState::Accepted;
		true
	}

	/// Marks hunk `hunk_id` as rejected; returns `true` if found.
	pub fn mark_hunk_rejected(&mut self, hunk_id: usize) -> bool {
		let Some(h) = self.hunks.iter_mut().find(|h| h.id == hunk_id) else {
			return false;
		};
		h.state = HunkState::Rejected;
		true
	}

	/// Composes the final replacement string for `anchor_range` using `eol`.
	///
	/// When `accept_pending` is `true`, both [`HunkState::Accepted`] and
	/// [`HunkState::Pending`] hunks apply (Accept All); otherwise only
	/// explicitly [`HunkState::Accepted`] hunks apply.
	pub fn compose_result(&self, eol: &str, accept_pending: bool) -> String {
		let mut out_lines: Vec<&str> = Vec::with_capacity(self.original_lines.len() + 8);
		let mut cursor = 0usize;
		for h in &self.hunks {
			while cursor < h.old_lines.start && cursor < self.original_lines.len() {
				out_lines.push(&self.original_lines[cursor]);
				cursor += 1;
			}
			let apply =
				h.state == HunkState::Accepted || (accept_pending && h.state == HunkState::Pending);
			if apply {
				for line in &h.inserted {
					out_lines.push(line.as_str());
				}
			} else {
				for line in &h.deleted {
					out_lines.push(line.as_str());
				}
			}
			cursor = h.old_lines.end;
		}
		while cursor < self.original_lines.len() {
			out_lines.push(&self.original_lines[cursor]);
			cursor += 1;
		}
		let mut result = out_lines.join(eol);
		if self.trailing_newline && !out_lines.is_empty() {
			result.push_str(eol);
		}
		result
	}

	/// Builds a single clean undoable [`Transaction`] replacing `anchor_range`
	/// with the composed accepted hunks (`None` when the resulting text equals
	/// `original_text`).
	pub fn build_commit_transaction(
		&self,
		doc: &Document,
		before: Selections,
		now: f64,
		accept_pending: bool,
	) -> Option<Transaction> {
		let eol = eol_str(doc.meta.stored.newline);
		let replacement = self.compose_result(eol, accept_pending);
		if replacement == self.original_text {
			return None;
		}
		let doc_len = doc.text.len();
		let start = self.anchor_range.start.min(doc_len);
		let end = self.anchor_range.end.min(doc_len).max(start);
		let mut b = ChangeSet::builder(doc_len);
		b.replace(start..end, replacement.as_str());
		let changes = b.finish();
		let caret = start + replacement.len();
		let after = Selections::single(Selection::caret(caret));
		Some(Transaction { changes, before, after, kind: EditKind::Replace, at_ms: now })
	}

	/// Returns `(anchor_line, count)` pairs for green phantom inserted rows of
	/// active (non-rejected) hunks.
	pub fn phantom_rows(&self) -> Vec<(usize, u32)> {
		let mut rows = Vec::new();
		for h in &self.hunks {
			if h.state == HunkState::Rejected || h.inserted.is_empty() {
				continue;
			}
			let at = self.anchor_lines.start + h.old_lines.end;
			rows.push((at, h.inserted.len() as u32));
		}
		rows
	}

	/// Number of inline-AI inserted phantom rows anchored above `line`.
	pub fn phantoms_above(&self, line: usize) -> u32 {
		self
			.hunks
			.iter()
			.filter(|h| h.state != HunkState::Rejected && !h.inserted.is_empty())
			.filter(|h| self.anchor_lines.start + h.old_lines.end == line)
			.map(|h| h.inserted.len() as u32)
			.sum()
	}

	/// The `k`-th inline-AI inserted phantom line anchored above `line`, plus
	/// its word-level diff marks.
	pub fn phantom_line(&self, line: usize, k: u32) -> Option<(&str, Option<&git::Marks>)> {
		let mut offset = k as usize;
		for h in &self.hunks {
			if h.state == HunkState::Rejected || h.inserted.is_empty() {
				continue;
			}
			if self.anchor_lines.start + h.old_lines.end != line {
				continue;
			}
			if offset < h.inserted.len() {
				return Some((h.inserted[offset].as_str(), h.word_new.get(offset)));
			}
			offset -= h.inserted.len();
		}
		None
	}
}

/// Splits `text` into lines without their `\r\n` or `\n` terminators.
/// An empty string produces an empty `Vec`.
pub(crate) fn split_lines_lossless(text: &str) -> Vec<String> {
	if text.is_empty() {
		return Vec::new();
	}
	let trimmed = text
		.strip_suffix("\r\n")
		.or_else(|| text.strip_suffix('\n'))
		.or_else(|| text.strip_suffix('\r'))
		.unwrap_or(text);
	if trimmed.is_empty() && text.len() <= 2 {
		return vec![String::new()];
	}
	trimmed
		.split('\n')
		.map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
		.collect()
}

/// Strips optional surrounding markdown code fences from streamed AI output
/// (handles partial opening fences while streaming).
pub fn extract_code_from_stream(raw: &str) -> String {
	let trimmed_start = raw.trim_start_matches(['\r', '\n']);
	let Some(after_open) = trimmed_start.strip_prefix("```") else {
		return raw.to_owned();
	};
	// Wait until the opening fence line finishes (` ```rust\n`).
	let Some((_, body)) = after_open.split_once('\n') else {
		return String::new();
	};
	// Strip a closing ``` fence at the end when present.
	let body = body.trim_end_matches([' ', '\t']);
	if let Some(before_close) = body.strip_suffix("```") {
		let before_close = before_close
			.strip_suffix("\r\n")
			.or_else(|| before_close.strip_suffix('\n'))
			.unwrap_or(before_close);
		return before_close.to_owned();
	}
	if let Some(before_close) = body
		.strip_suffix("```\n")
		.or_else(|| body.strip_suffix("```\r\n"))
	{
		let before_close = before_close
			.strip_suffix("\r\n")
			.or_else(|| before_close.strip_suffix('\n'))
			.unwrap_or(before_close);
		return before_close.to_owned();
	}
	body.to_owned()
}

/// The lines' hashes, which the diffs compare.
fn line_hashes(lines: &[String]) -> Vec<u64> {
	lines
		.iter()
		.map(|s| stencil_hash::hash(s.as_bytes()))
		.collect()
}

/// How many lines of `old` a partial answer `new` has reached: where the
/// cheapest alignment of all of `new` against a head of `old` ends (Myers'
/// forward pass with the rest of `old` free). On a tie the longest head wins:
/// a changed line pairs with the line it replaces once a kept line follows,
/// instead of every line so far reading as new above the whole original.
/// Past [`MAX_DIFF_EDIT`] edits, as far into `old` as `new` is long.
fn reach(old: &[u64], new: &[u64]) -> usize {
	let (n, m) = (old.len() as isize, new.len() as isize);
	let snake = |mut x: isize, k: isize| {
		while x < n && x - k < m && old[x as usize] == new[(x - k) as usize] {
			x += 1;
		}
		x
	};
	let max = m.min(MAX_DIFF_EDIT as isize);
	let off = max + 1;
	// The furthest x on each diagonal k = x - y, -1 where none reaches.
	let mut v = vec![-1isize; (2 * max + 3) as usize];
	for d in 0..=max {
		let mut best: Option<isize> = None;
		for k in (-d..=d).step_by(2) {
			let x = if d == 0 {
				0
			} else {
				// From k + 1 by a new line (y + 1), from k - 1 by a deleted one (x
				// + 1).
				let down = if k < d { v[(k + 1 + off) as usize] } else { -1 };
				let right = if k > -d {
					v[(k - 1 + off) as usize]
				} else {
					-1
				};
				let down = if down >= 0 && down - k <= m { down } else { -1 };
				let right = if right >= 0 && right < n {
					right + 1
				} else {
					-1
				};
				down.max(right)
			};
			let x = if x < 0 { -1 } else { snake(x, k) };
			v[(k + off) as usize] = x;
			if x >= 0 && x - k == m {
				best = Some(best.map_or(x, |b| b.max(x)));
			}
		}
		if let Some(x) = best {
			return x as usize;
		}
	}
	old.len().min(new.len())
}

/// Computes line and word-level diff hunks between `old` and `new` lines,
/// whose hashes are `old_hashes` and `new_hashes`.
fn compute_hunks(
	old: &[String],
	new: &[String],
	old_hashes: &[u64],
	new_hashes: &[u64],
) -> Vec<AiHunk> {
	let prefix = old_hashes
		.iter()
		.zip(new_hashes)
		.take_while(|(a, b)| a == b)
		.count();
	let suffix = old_hashes[prefix..]
		.iter()
		.rev()
		.zip(new_hashes[prefix..].iter().rev())
		.take_while(|(a, b)| a == b)
		.count();
	let o_mid = &old_hashes[prefix..old_hashes.len() - suffix];
	let n_mid = &new_hashes[prefix..new_hashes.len() - suffix];
	if o_mid.is_empty() && n_mid.is_empty() {
		return Vec::new();
	}
	let mut raw: Vec<(Range<usize>, Range<usize>)> = Vec::new();
	if o_mid.is_empty() {
		raw.push((prefix..prefix, prefix..prefix + n_mid.len()));
	} else if n_mid.is_empty() {
		raw.push((prefix..prefix + o_mid.len(), prefix..prefix));
	} else if let Some(runs) = stencil_diff::myers_diff_bounded(o_mid, n_mid, MAX_DIFF_EDIT) {
		let (mut oi, mut ni) = (prefix, prefix);
		for run in runs {
			let count = run.count as usize;
			if run.removed {
				match raw.last_mut() {
					Some((ro, rn)) if ro.end == oi && rn.end == ni => {
						ro.end = oi + count;
					},
					_ => raw.push((oi..oi + count, ni..ni)),
				}
				oi += count;
			} else if run.added {
				match raw.last_mut() {
					Some((ro, rn)) if ro.end == oi && rn.end == ni => {
						rn.end = ni + count;
					},
					_ => raw.push((oi..oi, ni..ni + count)),
				}
				ni += count;
			} else {
				oi += count;
				ni += count;
			}
		}
	} else {
		raw.push((prefix..prefix + o_mid.len(), prefix..prefix + n_mid.len()));
	}

	raw.into_iter()
		.enumerate()
		.map(|(id, (old_lines, new_lines))| {
			let deleted: Vec<String> = old[old_lines.clone()].to_vec();
			let inserted: Vec<String> = new[new_lines.clone()].to_vec();
			let (word_old, word_new) = compute_word_marks(&deleted, &inserted);
			AiHunk {
				id,
				old_lines,
				new_lines,
				deleted,
				inserted,
				state: HunkState::Pending,
				word_old,
				word_new,
			}
		})
		.collect()
}

/// Computes word-level diff marks for paired deleted and inserted lines.
fn compute_word_marks(
	deleted: &[String],
	inserted: &[String],
) -> (Vec<git::Marks>, Vec<git::Marks>) {
	let mut word_old = vec![SmallVec::new(); deleted.len()];
	let mut word_new = vec![SmallVec::new(); inserted.len()];
	let pairs = deleted.len().min(inserted.len()).min(MAX_WORD_DIFF_LINES);
	for i in 0..pairs {
		let (o, n) = stencil_diff::word_ranges(&deleted[i], &inserted[i]);
		word_old[i] = o
			.into_iter()
			.map(|r| r.start as u32..r.end as u32)
			.collect();
		word_new[i] = n
			.into_iter()
			.map(|r| r.start as u32..r.end as u32)
			.collect();
	}
	(word_old, word_new)
}

/// Computes the line-aligned target range `(anchor_range, anchor_lines)` for
/// the primary selection (or current caret line when selection is empty).
fn target_range(doc: &Document, sel: Selection) -> (Range<usize>, Range<usize>) {
	let text = &doc.text;
	let range = sel.range();
	let start_line = text.byte_to_line(range.start.min(text.len()));
	let end_line = if sel.is_empty() {
		start_line + 1
	} else {
		let end = range.end.min(text.len());
		let line = text.byte_to_line(end);
		if line > start_line && text.line_to_byte(line) == end {
			line
		} else {
			line + 1
		}
	};
	let end_line = end_line.min(text.len_lines()).max(start_line + 1);
	let byte_start = text.line_to_byte(start_line);
	let last_line = end_line - 1;
	let byte_end = text.line_range(last_line).end + text.line_end_len(last_line);
	(byte_start..byte_end, start_line..end_line)
}

impl CodeView {
	/// Opens the Inline AI prompt block above the lines of the primary
	/// selection (or the caret's line), dismissing any ghost text, and
	/// scrolls it into view.
	pub fn open_inline_ai(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		provider_label: &str,
	) {
		self.catch_up(doc);
		if doc.read_only() {
			return;
		}
		self.clear_ghost_text(ui, doc);
		self.close_inline_ai(ui, doc);
		let sel = self.sels.primary();
		let (anchor_range, anchor_lines) = target_range(doc, sel);
		// The band marks the range from here on: the selection gives way to
		// a caret at its start.
		self.set_caret(ui, doc, anchor_range.start);
		let original_text = doc.text.text(anchor_range.clone()).into_owned();
		// Blank lines take new code; anything else is rewritten.
		let verb = if original_text.trim().is_empty() {
			stencil_i18n::tr!("inline_ai.generate")
		} else {
			stencil_i18n::tr!("inline_ai.transform")
		};
		let mut session = InlineAiSession::new(
			anchor_range,
			anchor_lines,
			original_text,
			doc.version,
			provider_label,
		);
		let nodes = mount_bar(ui, self.nodes.root, provider_label, &verb);
		let input = nodes.input;
		session.nodes = Some(nodes);
		self.inline_ai = Some(session);
		self.refresh_inline_ai_diff(ui, doc);
		self.reveal_inline_ai(ui, doc);
		ui.focus(input);
	}

	/// Whether an inline AI session is currently open.
	pub const fn has_inline_ai(&self) -> bool {
		self.inline_ai.is_some()
	}

	/// Current inline AI session, if open.
	pub const fn inline_ai(&self) -> Option<&InlineAiSession> {
		self.inline_ai.as_ref()
	}

	/// Updates the model label shown in the prompt block.
	pub fn set_inline_ai_provider(&mut self, ui: &mut stencil_ui::Document, label: &str) {
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		label.clone_into(&mut session.provider_label);
		if let Some(nodes) = &session.nodes {
			ui.set_text(nodes.provider, label);
		}
	}

	/// Closes the inline AI session and removes its prompt block, its room and
	/// the diff previews, returning focus to the editor.
	pub fn close_inline_ai(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some(session) = self.inline_ai.take() else {
			return;
		};
		unmount_bar(ui, session.nodes);
		self.invalidate_inline_ai_rows();
		self.sync_phantoms(true);
		self.layout(ui, doc);
		self.focus(ui);
	}

	/// Submits `prompt` for the active inline AI session (shown in its prompt
	/// field), returning the constructed [`InlineAiRequest`] for the host to
	/// dispatch.
	pub fn submit_inline_ai(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		prompt: &str,
	) -> Option<InlineAiRequest> {
		self.catch_up(doc);
		let prompt = prompt.trim();
		if prompt.is_empty() {
			return None;
		}
		let session = self.inline_ai.as_mut()?;
		// Record previous turn into follow-up history when refining.
		if !session.prompt.is_empty() && !session.proposed_text.is_empty() {
			let prev_prompt = std::mem::take(&mut session.prompt);
			let prev_code = session.proposed_text.clone();
			session.history.push((prev_prompt, prev_code));
		}
		prompt.clone_into(&mut session.prompt);
		session.status = InlineAiStatus::Streaming;
		session.streamed_raw.clear();
		session.proposed_text.clear();
		session.proposed_lines.clear();
		session.hunks.clear();
		session.reached = 0;
		if let Some(nodes) = &session.nodes
			&& ui.input_value(nodes.input) != prompt
		{
			ui.set_input_value(nodes.input, prompt);
		}
		let anchor_range = session.anchor_range.clone();
		let anchor_lines = session.anchor_lines.clone();
		let selected_text = session.original_text.clone();
		let history = session.history.clone();

		let text = &doc.text;
		let pre_start = text.floor_char(anchor_range.start.saturating_sub(PREFIX_CONTEXT_BYTES));
		let prefix_context = text
			.text(pre_start..anchor_range.start.min(text.len()))
			.into_owned();
		let suf_end = text.ceil_char((anchor_range.end + SUFFIX_CONTEXT_BYTES).min(text.len()));
		let suffix_context = text
			.text(anchor_range.end.min(text.len())..suf_end)
			.into_owned();
		let language = crate::language_name(&doc.meta.grammar());

		self.refresh_inline_ai_diff(ui, doc);
		Some(InlineAiRequest {
			prompt: prompt.to_owned(),
			selected_text,
			anchor_range,
			anchor_lines,
			prefix_context,
			suffix_context,
			language,
			history,
		})
	}

	/// Appends a streamed response chunk and updates inline diff hunks live.
	pub fn push_inline_ai_chunk(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		chunk: &str,
	) {
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		if !matches!(session.status, InlineAiStatus::Streaming) {
			return;
		}
		session.push_chunk(chunk);
		self.refresh_inline_ai_diff(ui, doc);
	}

	/// Marks streaming complete and transitions to [`InlineAiStatus::Review`].
	pub fn finish_inline_ai(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		session.status = InlineAiStatus::Review;
		session.recompute_diff();
		self.refresh_inline_ai_diff(ui, doc);
	}

	/// Stops the streaming answer where it is ([`InlineAiStatus::Review`]):
	/// its changes so far stay for review, and the lines it had not reached
	/// stay as they are.
	pub fn stop_inline_ai(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		if session.status != InlineAiStatus::Streaming {
			return;
		}
		session.status = InlineAiStatus::Review;
		self.refresh_inline_ai_diff(ui, doc);
	}

	/// Marks the active request as failed with `error`, dropping what it
	/// streamed: the range shows as it was, the error under the prompt.
	pub fn fail_inline_ai(&mut self, ui: &mut stencil_ui::Document, doc: &Document, error: &str) {
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		session.status = InlineAiStatus::Error(error.to_owned());
		session.streamed_raw.clear();
		session.proposed_text.clear();
		session.proposed_lines.clear();
		session.hunks.clear();
		self.refresh_inline_ai_diff(ui, doc);
	}

	/// Accepts a single hunk `hunk_id`. When no pending hunks remain, commits
	/// all accepted hunks in one clean undoable [`Transaction`] and closes the
	/// session.
	pub fn accept_inline_ai_hunk(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		hunk_id: usize,
	) -> Option<Transaction> {
		let all_settled = {
			let session = self.inline_ai.as_mut()?;
			if !session.mark_hunk_accepted(hunk_id) {
				return None;
			}
			session.pending_count() == 0
		};
		if all_settled {
			return self.commit_inline_ai(ui, doc, false);
		}
		self.refresh_inline_ai_diff(ui, doc);
		None
	}

	/// Rejects a single hunk `hunk_id`. When no pending hunks remain, commits
	/// any previously accepted hunks (if any) and closes the session.
	pub fn reject_inline_ai_hunk(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		hunk_id: usize,
	) -> Option<Transaction> {
		let (all_settled, any_accepted) = {
			let session = self.inline_ai.as_mut()?;
			if !session.mark_hunk_rejected(hunk_id) {
				return None;
			}
			(session.pending_count() == 0, session.accepted_count() > 0)
		};
		if all_settled {
			if any_accepted {
				return self.commit_inline_ai(ui, doc, false);
			}
			self.close_inline_ai(ui, doc);
			return None;
		}
		self.refresh_inline_ai_diff(ui, doc);
		None
	}

	/// Accepts all pending and accepted hunks in one clean undoable
	/// [`Transaction`] and closes the session.
	pub fn accept_all_inline_ai(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
	) -> Option<Transaction> {
		self.commit_inline_ai(ui, doc, true)
	}

	/// Rejects all hunks and closes the inline AI session without modifying
	/// the document.
	pub fn reject_all_inline_ai(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		self.close_inline_ai(ui, doc);
	}

	/// Applies accepted (and optionally pending) hunks as one undoable
	/// [`Transaction`], closes the prompt block, and returns the transaction.
	fn commit_inline_ai(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		accept_pending: bool,
	) -> Option<Transaction> {
		self.catch_up(doc);
		if doc.read_only() {
			self.close_inline_ai(ui, doc);
			return None;
		}
		let session = self.inline_ai.take()?;
		let tx = session.build_commit_transaction(doc, self.sels.clone(), ui.now, accept_pending);
		unmount_bar(ui, session.nodes);
		self.invalidate_inline_ai_rows();
		self.sync_phantoms(true);
		if let Some(tx) = tx {
			self.apply(ui, doc, &tx);
			self.focus(ui);
			Some(tx)
		} else {
			self.layout(ui, doc);
			self.focus(ui);
			None
		}
	}

	/// Sizes the prompt block's room for its state, refills the rows the
	/// previews touch and brings the block up to date.
	fn refresh_inline_ai_diff(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		self.size_inline_ai(ui);
		self.invalidate_inline_ai_rows();
		self.sync_phantoms(true);
		self.sync_inline_ai_ui(ui);
		self.layout(ui, doc);
	}

	/// Marks all inline-AI affected frame rows dirty for refill.
	fn invalidate_inline_ai_rows(&self) {
		for row in &mut self.rows.frame.borrow_mut().rows {
			if row.ghost.is_some() || row.tint != 0 {
				row.line = usize::MAX;
			}
		}
	}

	/// Sizes the prompt block's room: its row, and the failure under it, in
	/// whole rows of code.
	fn size_inline_ai(&mut self, ui: &mut stencil_ui::Document) {
		let Some(m) = self.font.metrics else {
			return;
		};
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		let Some(nodes) = &session.nodes else {
			return;
		};
		let note = if matches!(session.status, InlineAiStatus::Error(_)) {
			NOTE_H
		} else {
			0.0
		};
		let z = f64::from(ui.current_zoom(nodes.root));
		session.room = ((BAR_H + note) * z / f64::from(m.h)).ceil().max(1.0) as u32;
	}

	/// Brings the prompt block's state classes, failure note and per-change
	/// bars up to date.
	fn sync_inline_ai_ui(&mut self, ui: &mut stencil_ui::Document) {
		let root = self.nodes.root;
		let Some(session) = self.inline_ai.as_mut() else {
			return;
		};
		let state = match session.status {
			InlineAiStatus::Idle => "idle",
			InlineAiStatus::Streaming => "streaming",
			InlineAiStatus::Review => "review",
			InlineAiStatus::Error(_) => "error",
		};
		let reviewing = session.status == InlineAiStatus::Review;
		// One change needs no bar of its own: the block's Accept and Close are
		// it.
		let bars: Vec<usize> = if reviewing && session.hunks.len() > 1 {
			session
				.hunks
				.iter()
				.filter(|h| h.state == HunkState::Pending)
				.map(|h| h.id)
				.collect()
		} else {
			Vec::new()
		};
		let Some(nodes) = session.nodes.as_mut() else {
			return;
		};
		for name in ["idle", "streaming", "review", "error"] {
			ui.toggle_class(nodes.root, name, name == state);
		}
		ui.toggle_class(nodes.root, "none", reviewing && session.hunks.is_empty());
		let note = match &session.status {
			InlineAiStatus::Error(error) => error.as_str(),
			_ => "",
		};
		ui.set_text(nodes.note, note);
		sync_edited(ui, nodes, &session.prompt);
		for (_, node) in nodes.hunks.drain(..) {
			ui.remove(node);
		}
		for hid in bars {
			let (mut reject, mut accept) = (NodeId::default(), NodeId::default());
			let hunk_root = ui.create(Tag::Div);
			ui.append(root, hunk_root);
			ui!(patch ui, hunk_root =>
				<div class="ed-hunk ed-ai-hunk" role="toolbar" aria-label={stencil_i18n::tr!("inline_ai.change")}>
					<button ref={&mut reject} class="ed-hb quiet" title={stencil_i18n::tr!("inline_ai.reject_change")}>{stencil_i18n::tr!("inline_ai.reject")}</button>
					<button ref={&mut accept} class="ed-hb" title={stencil_i18n::tr!("inline_ai.accept_change")}>{stencil_i18n::tr!("inline_ai.accept")}</button>
				</div>
			);
			ui.on_event(hunk_root, EventKind::PointerDown, |_, ev| ev.stop());
			ui.on_event(reject, EventKind::Click, move |ui, _| hunk_reject(ui, root, hid));
			ui.on_event(accept, EventKind::Click, move |ui, _| hunk_accept(ui, root, hid));
			nodes.hunks.push((hid, hunk_root));
		}
	}

	/// Lays the prompt block over its room above the range, across the text's
	/// width with its gutter cell as wide as the gutter, and each per-change
	/// bar at its change's first row.
	pub(crate) fn place_inline_ai(&self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some(m) = self.font.metrics else {
			return;
		};
		let Some(session) = self.inline_ai.as_ref() else {
			return;
		};
		let Some(nodes) = session.nodes.as_ref() else {
			return;
		};
		let row_h = f64::from(m.h);
		let off = self.offset();
		// A line's first row after the ghost text's continuation rows.
		let first =
			|line: usize| self.text.map.top_of(line) + u64::from(self.ghost_phantoms_above(line));
		let start = session.anchor_lines.start;
		let z = f64::from(ui.current_zoom(nodes.root));
		let gutter = f64::from(self.gutter_cols(doc) as f32 * m.w);
		ui.style(nodes.root)
			.set(P::Top, (first(start) as f64).mul_add(row_h, -off) / z)
			.set(P::Height, f64::from(session.room) * row_h / z)
			.set(P::Width, f64::from(self.text.size[0]) / z)
			.var("--ed-ai-gutter", Length::Px((gutter / z) as f32));

		let last = doc.text.len_lines().saturating_sub(1);
		for &(hid, node) in &nodes.hunks {
			let Some(h) = session.hunks.iter().find(|h| h.id == hid) else {
				continue;
			};
			let line = (start + h.old_lines.start).min(last);
			// A deletion's first line, else the first inserted row.
			let row = if h.old_lines.is_empty() {
				first(line) + u64::from(session.room_above(line))
			} else {
				self.text.map.row_of(line)
			};
			let hz = f64::from(ui.current_zoom(node));
			let y = (row as f64).mul_add(row_h, -off) + (row_h - HUNK_BAR_H * hz) * 0.5;
			ui.style(node).set(P::Top, y / hz);
		}
	}

	/// Scrolls the prompt block into view, a row clear of the edge.
	fn reveal_inline_ai(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		if self.layout != Layout::Block {
			return;
		}
		let (Some(m), Some(session)) = (self.font.metrics, self.inline_ai.as_ref()) else {
			return;
		};
		let h = f64::from(m.h);
		let start = session.anchor_lines.start;
		let row = self.text.map.top_of(start) + u64::from(self.ghost_phantoms_above(start));
		let top = row as f64 * h;
		let bottom = f64::from(session.room).mul_add(h, top);
		let off = self.offset();
		let view = f64::from(self.text.size[1]);
		if top < off {
			self.set_offset(top - h);
		} else if bottom > off + view {
			self.set_offset(bottom + h - view);
		} else {
			return;
		}
		self.layout(ui, doc);
	}
}

/// Mounts the prompt block into `parent`; `verb` names what it does
/// (Transform, or Generate on blank lines).
fn mount_bar(
	ui: &mut stencil_ui::Document,
	parent: NodeId,
	provider_label: &str,
	verb: &str,
) -> BarNodes {
	let placeholder = stencil_i18n::tr!("inline_ai.placeholder", verb = verb);
	let enter = stencil_kit::named_chord(&["enter"]);
	let start = stencil_i18n::tr!("inline_ai.start_title", verb = verb, shortcut = enter.as_str());
	let stop = stencil_i18n::tr!("inline_ai.stop_title", verb = verb);
	let restart =
		stencil_i18n::tr!("inline_ai.restart_title", verb = verb, shortcut = enter.as_str());
	let accept = stencil_i18n::tr!(
		"inline_ai.accept_title",
		verb = verb,
		shortcut = stencil_kit::primary_chord("Enter").as_str()
	);
	let (mut gutter, mut close, mut input, mut provider, mut go, mut go_label) = (
		NodeId::default(),
		NodeId::default(),
		NodeId::default(),
		NodeId::default(),
		NodeId::default(),
		NodeId::default(),
	);
	let (mut stop_btn, mut restart_btn, mut accept_btn, mut note) =
		(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
	let bar_root = ui.create(Tag::Div);
	ui.append(parent, bar_root);
	ui!(patch ui, bar_root =>
		<div class="ed-ai-bar idle" role="dialog" aria-label={stencil_i18n::tr!("inline_ai.edit")}>
			<div class="ed-ai-row">
				<div ref={&mut gutter} class="ed-ai-gutter">
					<button ref={&mut close} class="ed-ai-btn" title={stencil_i18n::tr!("inline_ai.close_title")} aria-label={stencil_i18n::tr!("find.close")}/>
				</div>
				<input ref={&mut input} class="ed-ai-in"
					placeholder={placeholder}
					aria-label={stencil_i18n::tr!("inline_ai.prompt")}
					spellcheck="false"
					autocomplete="off"/>
				<span class="ed-ai-status">{stencil_i18n::tr!("inline_ai.no_changes")}</span>
				<span ref={&mut provider} class="ed-ai-model"/>
				<button ref={&mut go} class="ed-ai-go" title={start}>
					<span ref={&mut go_label}/>
				</button>
				<button ref={&mut stop_btn} class="ed-ai-btn stop" title={stop} aria-label={stencil_i18n::tr!("inline_ai.stop")}/>
				<button ref={&mut restart_btn} class="ed-ai-btn restart" title={restart} aria-label={stencil_i18n::tr!("inline_ai.restart")}/>
				<button ref={&mut accept_btn} class="ed-ai-btn accept" title={accept} aria-label={stencil_i18n::tr!("inline_ai.accept")}/>
			</div>
			<div ref={&mut note} class="ed-ai-note"/>
		</div>
	);
	let close_ico = IconHandle::mount(Icon::X, ui, close).root;
	ui.add_class(close_ico, "ed-ai-ico");
	let err_ico = IconHandle::mount(Icon::XCircle, ui, gutter).root;
	ui.add_class(err_ico, "ed-ai-err");
	ui.append_text(provider, provider_label);
	ui.append_text(go_label, verb);
	let go_ico = IconHandle::mount(Icon::CornerDownLeft, ui, go).root;
	ui.add_class(go_ico, "ed-ai-ico");
	let stop_ico = IconHandle::mount(Icon::Stop, ui, stop_btn).root;
	ui.add_class(stop_ico, "ed-ai-ico");
	let restart_ico = IconHandle::mount(Icon::Refresh, ui, restart_btn).root;
	ui.add_class(restart_ico, "ed-ai-ico");
	let accept_ico = IconHandle::mount(Icon::Check, ui, accept_btn).root;
	ui.add_class(accept_ico, "ed-ai-ico");

	ui.on_event(bar_root, EventKind::PointerDown, |_, ev| ev.stop());
	ui.on_event(close, EventKind::Click, move |ui, _| bar_cancel(ui, parent));
	ui.on_event(input, EventKind::KeyDown, move |ui, ev| bar_keydown(ui, parent, ev));
	ui.on_event(input, EventKind::Input, move |ui, _| bar_input(ui, parent));
	ui.on_event(go, EventKind::Click, move |ui, _| bar_enter(ui, parent));
	ui.on_event(stop_btn, EventKind::Click, move |ui, _| bar_stop(ui, parent));
	ui.on_event(restart_btn, EventKind::Click, move |ui, _| bar_enter(ui, parent));
	ui.on_event(accept_btn, EventKind::Click, move |ui, _| bar_accept_all(ui, parent));
	BarNodes { root: bar_root, input, provider, note, hunks: Vec::new() }
}

/// Unmounts the prompt block and any per-change bars.
fn unmount_bar(ui: &mut stencil_ui::Document, nodes: Option<BarNodes>) {
	let Some(nodes) = nodes else {
		return;
	};
	for (_, node) in nodes.hunks {
		ui.remove(node);
	}
	ui.remove(nodes.root);
}

/// Marks the block `.edited` while its prompt differs from the one answered:
/// its Accept becomes Restart.
fn sync_edited(ui: &mut stencil_ui::Document, nodes: &BarNodes, prompt: &str) {
	let edited = ui.input_value(nodes.input).trim() != prompt;
	ui.toggle_class(nodes.root, "edited", edited);
}

/// Key handling inside the prompt: ⏎ as [`bar_enter`], ⌘⏎ accepts while
/// reviewing, Esc closes and discards.
fn bar_keydown(ui: &mut stencil_ui::Document, root: NodeId, ev: &mut Event) {
	let Some(press) = ev.key_press() else {
		return;
	};
	match press.key {
		Key::Escape => {
			ev.prevent();
			ev.stop();
			bar_cancel(ui, root);
		},
		Key::Enter if press.mods.primary => {
			ev.prevent();
			ev.stop();
			let reviewing = ui
				.state::<host::CodeNode>(root)
				.and_then(|n| n.view.inline_ai.as_ref())
				.is_some_and(|s| s.status == InlineAiStatus::Review);
			if reviewing {
				bar_accept_all(ui, root);
			} else {
				bar_enter(ui, root);
			}
		},
		Key::Enter if !press.mods.shift => {
			ev.prevent();
			ev.stop();
			bar_enter(ui, root);
		},
		_ => {},
	}
}

/// Typing in the prompt: see [`sync_edited`].
fn bar_input(ui: &mut stencil_ui::Document, root: NodeId) {
	host::run_view(ui, root, |ui, view, _| {
		if let Some(session) = view.inline_ai.as_ref()
			&& let Some(nodes) = &session.nodes
		{
			sync_edited(ui, nodes, &session.prompt);
		}
	});
}

/// ⏎ and the Transform and Restart buttons: starts from the prompt while
/// open or failed; while reviewing, accepts the answer to an unchanged
/// prompt and asks again with a changed one (a follow-up). Nothing while
/// streaming.
fn bar_enter(ui: &mut stencil_ui::Document, root: NodeId) {
	let (prompt, accept) = {
		let Some(node) = ui.state::<host::CodeNode>(root) else {
			return;
		};
		let Some(session) = node.view.inline_ai.as_ref() else {
			return;
		};
		if session.status == InlineAiStatus::Streaming {
			return;
		}
		let text = session
			.nodes
			.as_ref()
			.map_or_default(|n| ui.input_value(n.input).trim().to_owned());
		let accept = session.status == InlineAiStatus::Review && text == session.prompt;
		(text, accept)
	};
	if accept {
		bar_accept_all(ui, root);
	} else {
		bar_submit(ui, root, &prompt);
	}
}

/// Submits `prompt` and emits [`CodeAction::InlineAiSubmit`].
fn bar_submit(ui: &mut stencil_ui::Document, root: NodeId, prompt: &str) {
	host::run(ui, root, |ui, view, doc, out| {
		if let Some(req) = view.submit_inline_ai(ui, doc, prompt) {
			out.push(CodeAction::InlineAiSubmit(req));
		}
	});
}

/// The Stop button: interrupts the answer, keeping what came for review.
fn bar_stop(ui: &mut stencil_ui::Document, root: NodeId) {
	ui.emit(root, CodeAction::InlineAiCancel);
	host::lend(ui, root, |ui, view, doc| {
		view.stop_inline_ai(ui, doc);
	});
}

/// Cancels streaming or rejects all and closes the prompt block.
fn bar_cancel(ui: &mut stencil_ui::Document, root: NodeId) {
	let was_streaming = ui
		.state::<host::CodeNode>(root)
		.and_then(|n| n.view.inline_ai.as_ref())
		.is_some_and(|s| matches!(s.status, InlineAiStatus::Streaming));
	if was_streaming {
		ui.emit(root, CodeAction::InlineAiCancel);
	}
	host::lend(ui, root, |ui, view, doc| {
		view.close_inline_ai(ui, doc);
	});
}

/// Accepts all hunks, commits as one undoable transaction, and emits actions.
fn bar_accept_all(ui: &mut stencil_ui::Document, root: NodeId) {
	host::run(ui, root, |ui, view, doc, out| {
		if let Some(tx) = view.accept_all_inline_ai(ui, doc) {
			out.push(CodeAction::Edited(tx));
			out.push(CodeAction::SelectionSynced);
		}
	});
}

/// Accepts one change from its bar.
fn hunk_accept(ui: &mut stencil_ui::Document, root: NodeId, hunk_id: usize) {
	host::run(ui, root, |ui, view, doc, out| {
		if let Some(tx) = view.accept_inline_ai_hunk(ui, doc, hunk_id) {
			out.push(CodeAction::Edited(tx));
			out.push(CodeAction::SelectionSynced);
		}
	});
}

/// Rejects one change from its bar.
fn hunk_reject(ui: &mut stencil_ui::Document, root: NodeId, hunk_id: usize) {
	host::run(ui, root, |ui, view, doc, out| {
		if let Some(tx) = view.reject_inline_ai_hunk(ui, doc, hunk_id) {
			out.push(CodeAction::Edited(tx));
			out.push(CodeAction::SelectionSynced);
		}
	});
}
