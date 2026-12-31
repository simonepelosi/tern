//! Inline ghost-text edit predictions at the primary caret.
//!
//! A [`GhostText`] holds one or more completion candidates anchored at the
//! primary caret's byte offset and document version:
//! - The first line of the active candidate renders inline after the caret in
//!   muted ghost ink (`--ed-ghost`), visually pushing trailing characters on
//!   that row right without altering document bytes.
//! - Any subsequent lines render as phantom continuation rows directly below
//!   the caret line (including past the last line of the document) without
//!   shifting document line numbers.
//! - Typing characters that match the active ghost text's prefix seamlessly
//!   shrinks the ghost text instead of clearing or flickering it.
//! - `Tab` accepts the full ghost text as one undoable [`Transaction`]; `⌥→` /
//!   `⌘→` accepts the next word; `⌥]` / `⌥[` cycles alternatives; `Esc`
//!   dismisses it.

use stencil_textbuf::{ChangeSet, EditKind, Selection, Selections, Transaction};

use crate::{CodeView, Document, eol_str};

/// Active ghost-text completion anchored at the primary caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhostText {
	/// Document byte offset where the completion inserts.
	pub anchor:      usize,
	/// Zero-based document line of [`Self::anchor`].
	pub anchor_line: usize,
	/// Document version the anchor matches.
	pub version:     u64,
	/// Non-empty completion candidates (LF line endings).
	pub candidates:  Vec<String>,
	/// Index of the active candidate in [`Self::candidates`].
	pub active:      usize,
}

/// Outcome of advancing ghost text against newly typed characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advance {
	/// The typed text matched a strict prefix; ghost text shrank in place.
	Shrank,
	/// The typed text completed the entire ghost text; it can be cleared.
	Consumed,
	/// The typed text did not match any candidate; ghost text should clear.
	Mismatch,
}

impl GhostText {
	/// Builds a [`GhostText`] anchored at `(anchor, anchor_line, version)` from
	/// `candidates`. Empty candidates are discarded; returns `None` when none
	/// remain.
	pub fn new(
		anchor: usize,
		anchor_line: usize,
		version: u64,
		candidates: Vec<String>,
	) -> Option<Self> {
		let mut cleaned = Vec::with_capacity(candidates.len());
		for cand in candidates {
			let normalized = normalize_lf(&cand);
			if !normalized.is_empty() && !cleaned.contains(&normalized) {
				cleaned.push(normalized);
			}
		}
		if cleaned.is_empty() {
			return None;
		}
		Some(Self { anchor, anchor_line, version, candidates: cleaned, active: 0 })
	}

	/// The active candidate's full remaining text.
	pub fn text(&self) -> &str {
		&self.candidates[self.active]
	}

	/// The first line of the active candidate (rendered inline at the caret).
	pub fn inline_line(&self) -> &str {
		let text = self.text();
		text.split_once('\n').map_or(text, |(head, _)| head)
	}

	/// Continuation lines after the first newline (rendered as phantom rows
	/// below the caret line).
	pub fn continuation_lines(&self) -> impl Iterator<Item = &str> {
		let rest = self.text().split_once('\n').map(|(_, tail)| tail);
		rest.into_iter().flat_map(|tail| tail.split('\n'))
	}

	/// Number of phantom continuation rows below the caret line.
	pub fn continuation_count(&self) -> u32 {
		let text = self.text();
		text.bytes().filter(|&b| b == b'\n').count() as u32
	}

	/// Number of completion candidates.
	pub const fn candidate_count(&self) -> usize {
		self.candidates.len()
	}

	/// Zero-based index of the active candidate.
	pub const fn active_index(&self) -> usize {
		self.active
	}

	/// Cycles to the next (`forward`) or previous candidate; returns `true`
	/// when the active candidate changed.
	pub const fn cycle(&mut self, forward: bool) -> bool {
		let len = self.candidates.len();
		if len <= 1 {
			return false;
		}
		self.active = if forward {
			(self.active + 1) % len
		} else {
			(self.active + len - 1) % len
		};
		true
	}

	/// Byte length of the next word-acceptance chunk from the active candidate.
	///
	/// Accepts leading horizontal whitespace (or a single leading newline plus
	/// indentation) together with the next word or punctuation run so every
	/// `⌥→` / `⌘→` step visibly advances the accepted completion.
	pub fn next_word_len(&self) -> usize {
		next_word_prefix_len(self.text())
	}

	/// Advances the ghost text when the user types `typed` at `self.anchor`,
	/// moving the anchor to `(new_anchor, new_line)` at `new_version`.
	pub fn advance_prefix(
		&mut self,
		typed: &str,
		new_anchor: usize,
		new_line: usize,
		new_version: u64,
	) -> Advance {
		let typed = normalize_lf(typed);
		if typed.is_empty() {
			return Advance::Shrank;
		}
		if self.candidates[self.active].starts_with(&typed) {
			let active_rest = self.candidates[self.active][typed.len()..].to_owned();
			if active_rest.is_empty() {
				return Advance::Consumed;
			}
			let mut next = Vec::with_capacity(self.candidates.len());
			let mut next_active = 0;
			for (idx, cand) in self.candidates.iter().enumerate() {
				if let Some(rest) = cand.strip_prefix(&typed)
					&& !rest.is_empty()
				{
					if idx == self.active {
						next_active = next.len();
					}
					if !next.iter().any(|existing: &String| existing == rest) {
						next.push(rest.to_owned());
					}
				}
			}
			self.candidates = next;
			self.active = next_active.min(self.candidates.len().saturating_sub(1));
			self.anchor = new_anchor;
			self.anchor_line = new_line;
			self.version = new_version;
			return Advance::Shrank;
		}
		// Check if any alternative candidate matches the typed prefix.
		let mut next = Vec::new();
		let mut exact = false;
		for cand in &self.candidates {
			if let Some(rest) = cand.strip_prefix(&typed) {
				if rest.is_empty() {
					exact = true;
				} else if !next.iter().any(|existing: &String| existing == rest) {
					next.push(rest.to_owned());
				}
			}
		}
		if !next.is_empty() {
			self.candidates = next;
			self.active = 0;
			self.anchor = new_anchor;
			self.anchor_line = new_line;
			self.version = new_version;
			Advance::Shrank
		} else if exact {
			Advance::Consumed
		} else {
			Advance::Mismatch
		}
	}

	/// Checks whether `typed` matches a prefix of at least one candidate.
	pub fn matches_prefix(&self, typed: &str) -> bool {
		let typed = normalize_lf(typed);
		if typed.is_empty() {
			return false;
		}
		self.candidates.iter().any(|cand| cand.starts_with(&typed))
	}
}

/// Normalizes CRLF and CR line endings to LF for consistent internal slicing.
fn normalize_lf(s: &str) -> String {
	if !s.contains('\r') {
		return s.to_owned();
	}
	let mut out = String::with_capacity(s.len());
	let mut chars = s.chars().peekable();
	while let Some(ch) = chars.next() {
		if ch == '\r' {
			if chars.peek() == Some(&'\n') {
				let _ = chars.next();
			}
			out.push('\n');
		} else {
			out.push(ch);
		}
	}
	out
}

/// Converts LF line endings in `s` to `eol` when inserting into a document.
fn apply_eol(s: &str, eol: &str) -> String {
	if eol == "\n" || !s.contains('\n') {
		return s.to_owned();
	}
	s.replace('\n', eol)
}

/// Byte length of the next word-acceptance chunk in `text`.
pub(crate) fn next_word_prefix_len(text: &str) -> usize {
	if text.is_empty() {
		return 0;
	}
	// Consume at most one leading newline, then horizontal whitespace.
	let mut idx = usize::from(text.as_bytes().first() == Some(&b'\n'));
	for (off, ch) in text[idx..].char_indices() {
		if ch == ' ' || ch == '\t' {
			idx += ch.len_utf8();
		} else {
			let _ = off;
			break;
		}
	}
	if idx >= text.len() {
		return text.len();
	}
	let rest = &text[idx..];
	let Some(first) = rest.chars().next() else {
		return idx;
	};
	if first == '\n' {
		// Stop before a second newline if we already consumed something.
		return if idx > 0 { idx } else { 1 };
	}
	if is_word_char(first) {
		for ch in rest.chars() {
			if is_word_char(ch) {
				idx += ch.len_utf8();
			} else {
				break;
			}
		}
	} else {
		for ch in rest.chars() {
			if ch == '\n' || ch == ' ' || ch == '\t' || is_word_char(ch) {
				break;
			}
			idx += ch.len_utf8();
		}
	}
	idx
}

fn is_word_char(ch: char) -> bool {
	ch.is_alphanumeric() || ch == '_'
}

/// Ghost-text state owned by a [`CodeView`].
#[derive(Clone, Debug, Default)]
pub(crate) struct GhostState {
	/// Active ghost completion, if any.
	pub active: Option<GhostText>,
}

impl CodeView {
	/// Shows `text` as inline ghost text at the primary caret (`None` or empty
	/// clears it). Does nothing if the view has multiple selections, a non-empty
	/// primary selection, or is read-only.
	pub fn set_ghost_text(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		text: Option<&str>,
	) {
		match text {
			Some(s) if !s.is_empty() => {
				self.set_ghost_candidates(ui, doc, vec![s.to_owned()]);
			},
			_ => {
				self.clear_ghost_text(ui, doc);
			},
		}
	}

	/// Shows one or more ghost-text completion candidates at the primary caret
	/// (the first is active; `⌥]` / `⌥[` cycles through them).
	pub fn set_ghost_candidates(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		candidates: Vec<String>,
	) {
		self.catch_up(doc);
		if doc.read_only() || self.sels.len() != 1 || !self.sels.primary().is_empty() {
			self.clear_ghost_text(ui, doc);
			return;
		}
		let anchor = self.sels.primary().head;
		let anchor_line = doc.text.byte_to_line(anchor.min(doc.text.len()));
		let next = GhostText::new(anchor, anchor_line, doc.version, candidates);
		if self.ghost.active == next {
			return;
		}
		let old_anchor = self.ghost.active.as_ref().map(|g| g.anchor);
		self.ghost.active = next;
		self.refresh_ghost(ui, doc, old_anchor);
	}

	/// The active ghost-text suggestion, if any.
	pub fn ghost_text(&self) -> Option<&str> {
		self.ghost.active.as_ref().map(GhostText::text)
	}

	/// The active [`GhostText`] metadata (candidates, active index, anchor).
	pub const fn ghost_state(&self) -> Option<&GhostText> {
		self.ghost.active.as_ref()
	}

	/// Whether ghost text is currently visible.
	pub fn has_ghost(&self) -> bool {
		self.ghost_attached()
	}

	/// Whether the active ghost text still belongs to a single empty caret at
	/// its anchor.
	pub(crate) fn ghost_attached(&self) -> bool {
		let Some(ghost) = self.ghost.active.as_ref() else {
			return false;
		};
		self.sels.len() == 1
			&& self.sels.primary().is_empty()
			&& self.sels.primary().head == ghost.anchor
	}

	/// Drops ghost text whose caret moved away without going through
	/// [`Self::set_selections`] (direct jumps, diagnostic navigation, Select
	/// All).
	pub(crate) fn drop_ghost_if_detached(&mut self) {
		if self.ghost.active.is_some() && !self.ghost_attached() {
			self.drop_ghost_quiet();
		}
	}

	/// Whether an IME composition (preedit) is active.
	pub const fn has_preedit(&self) -> bool {
		self.input.preedit.is_some()
	}

	/// Dismisses active ghost text; returns `true` when there was one.
	pub fn clear_ghost_text(&mut self, ui: &mut stencil_ui::Document, doc: &Document) -> bool {
		let Some(old) = self.ghost.active.take() else {
			return false;
		};
		self.refresh_ghost(ui, doc, Some(old.anchor));
		true
	}

	/// Drops ghost text without laying out (used during `follow` or selection
	/// changes that already trigger a layout).
	pub(crate) fn drop_ghost_quiet(&mut self) {
		if self.ghost.active.take().is_some() {
			self.invalidate_ghost_rows_all();
			self.sync_phantoms(true);
		}
	}

	/// Cycles through alternative ghost-text candidates (`forward`: `⌥]`,
	/// backward: `⌥[`). Returns `true` when the active candidate changed.
	pub fn cycle_ghost_text(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		forward: bool,
	) -> bool {
		let Some(ghost) = self.ghost.active.as_mut() else {
			return false;
		};
		let anchor = ghost.anchor;
		if !ghost.cycle(forward) {
			return false;
		}
		self.refresh_ghost(ui, doc, Some(anchor));
		true
	}

	/// Accepts the entire active ghost-text completion as one undoable
	/// [`Transaction`], returning it for [`crate::CodeAction::Edited`].
	pub fn accept_ghost_text(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
	) -> Option<Transaction> {
		self.catch_up(doc);
		if doc.read_only() {
			return None;
		}
		if !self.ghost_attached() {
			self.drop_ghost_if_detached();
			return None;
		}
		let ghost = self.ghost.active.take()?;
		let text = apply_eol(ghost.text(), eol_str(doc.meta.stored.newline));
		let anchor = ghost.anchor.min(doc.text.len());
		let before = self.sels.clone();
		let mut b = ChangeSet::builder(doc.text.len());
		b.insert(anchor, text.as_str());
		let changes = b.finish();
		let end = anchor + text.len();
		let after = Selections::single(Selection::caret(end));
		let tx = Transaction { changes, before, after, kind: EditKind::Other, at_ms: ui.now };
		self.invalidate_ghost_rows_all();
		self.apply(ui, doc, &tx);
		Some(tx)
	}

	/// Accepts the next word of the active ghost-text completion as one
	/// undoable [`Transaction`], shrinking the remaining ghost text in place.
	pub fn accept_ghost_word(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
	) -> Option<Transaction> {
		self.catch_up(doc);
		if doc.read_only() {
			return None;
		}
		if !self.ghost_attached() {
			self.drop_ghost_if_detached();
			return None;
		}
		let ghost = self.ghost.active.as_ref()?;
		let chunk_len = ghost.next_word_len();
		if chunk_len == 0 {
			return None;
		}
		let chunk_lf = ghost.text()[..chunk_len].to_owned();
		let insert = apply_eol(&chunk_lf, eol_str(doc.meta.stored.newline));
		let anchor = ghost.anchor.min(doc.text.len());
		let before = self.sels.clone();
		let mut b = ChangeSet::builder(doc.text.len());
		b.insert(anchor, insert.as_str());
		let changes = b.finish();
		let end = anchor + insert.len();
		let after = Selections::single(Selection::caret(end));
		let tx = Transaction { changes, before, after, kind: EditKind::Other, at_ms: ui.now };
		// Take ghost across `apply` so `follow()` does not discard it, then
		// advance it.
		let mut kept = self.ghost.active.take();
		self.invalidate_ghost_rows_all();
		self.apply(ui, doc, &tx);
		if let Some(mut g) = kept.take() {
			let new_line = doc.text.byte_to_line(end.min(doc.text.len()));
			match g.advance_prefix(&chunk_lf, end, new_line, doc.version) {
				Advance::Shrank => {
					self.ghost.active = Some(g);
					self.refresh_ghost(ui, doc, Some(end));
				},
				Advance::Consumed | Advance::Mismatch => {},
			}
		}
		Some(tx)
	}

	/// Inline ghost suffix for `line`, when active ghost text sits on `line`
	/// and IME composition is not active: `(anchor_byte, inline_first_line)`.
	pub(crate) fn ghost_inline_for_line(
		&self,
		doc: &Document,
		line: usize,
	) -> Option<(usize, &str)> {
		if self.input.preedit.is_some() || self.inline_ai.is_some() || !self.ghost_attached() {
			return None;
		}
		let ghost = self.ghost.active.as_ref()?;
		if ghost.version != doc.version || ghost.anchor > doc.text.len() {
			return None;
		}
		if doc.text.byte_to_line(ghost.anchor) != line {
			return None;
		}
		let inline = ghost.inline_line();
		(!inline.is_empty()).then_some((ghost.anchor, inline))
	}

	/// Phantom continuation rows for the active ghost text:
	/// `(line_after_anchor, continuation_line_count)`.
	pub(crate) fn ghost_phantom_rows(&self) -> Option<(usize, u32)> {
		if self.input.preedit.is_some() || self.inline_ai.is_some() || !self.ghost_attached() {
			return None;
		}
		let ghost = self.ghost.active.as_ref()?;
		let count = ghost.continuation_count();
		if count == 0 {
			return None;
		}
		Some((ghost.anchor_line + 1, count))
	}

	/// Number of ghost continuation phantom rows anchored above `line`.
	pub(crate) fn ghost_phantoms_above(&self, line: usize) -> u32 {
		self
			.ghost_phantom_rows()
			.filter(|&(at, _)| at == line)
			.map_or(0, |(_, n)| n)
	}

	/// The `k`-th ghost continuation line anchored above `line`.
	pub(crate) fn ghost_continuation_text(&self, line: usize, k: u32) -> Option<&str> {
		let (at, _) = self.ghost_phantom_rows()?;
		if at != line {
			return None;
		}
		self
			.ghost
			.active
			.as_ref()?
			.continuation_lines()
			.nth(k as usize)
	}

	/// Invalidates affected rows, syncs display-map phantoms, and lays out.
	pub(crate) fn refresh_ghost(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		old_anchor: Option<usize>,
	) {
		let new_line = self.ghost.active.as_ref().map(|g| g.anchor_line);
		let old_line = old_anchor.map(|a| doc.text.byte_to_line(a.min(doc.text.len())));
		for row in &mut self.rows.frame.borrow_mut().rows {
			if row.ghost_inline.is_some()
				|| row.ghost.is_some()
				|| Some(row.line) == new_line
				|| Some(row.line) == old_line
			{
				row.line = usize::MAX;
			}
		}
		self.sync_phantoms(true);
		self.layout(ui, doc);
	}

	/// Invalidates any frame row currently holding inline or continuation ghost
	/// text.
	pub(crate) fn invalidate_ghost_rows_all(&self) {
		for row in &mut self.rows.frame.borrow_mut().rows {
			if row.ghost_inline.is_some() || row.ghost.is_some() {
				row.line = usize::MAX;
			}
		}
	}
}
