//! The marks on the frame's rows: selections, carets, current lines, find
//! matches, occurrences, git tints and word marks, diagnostics, bracket
//! boxes, the ⌘-hovered link and the drop caret.

use std::ops::Range;

use smallvec::SmallVec;

use crate::{
	CodeView, Document, DragMode, Layout,
	cells::{Clusters, advance},
	git,
	inline_ai::AiLine,
	paint::{self, Caret, Frame, Row, source_cells},
};

impl CodeView {
	/// Selections, carets, current lines, find marks, the selection's
	/// occurrences, bracket boxes, the ⌘-hovered link and the drop caret
	/// for the rows.
	pub(crate) fn marks(&self, doc: &Document) {
		let text = &doc.text;
		let tab = self.text.map.tab();
		let mut frame = self.rows.frame.borrow_mut();
		let focused = self.carets.focused;
		let first = frame.first;
		let visible = self.search.find.visible();
		let current_hit = self.search.find.current();
		// Under the selection itself it would only darken it.
		let scope = self
			.search
			.find
			.scope()
			.filter(|scope| *scope != self.sels.primary().range());
		let occur = self.search.occur.visible();
		let own = self.sels.primary().range();
		let any_selected = self.sels.iter().any(|s| !s.is_empty());
		let hunks = self.git.changes.hunks();
		let inline = self.inline_shown();
		let snippet_stops = self
			.snippet
			.as_ref()
			.map_or_else(Vec::new, crate::snippet::SnippetSession::visual_stops);
		let drop_at = match self.input.drag.as_ref().map(|d| d.mode) {
			Some(DragMode::Move(at)) => at,
			_ => None,
		};
		let Frame {
			rows,
			carets,
			current,
			lines,
			brackets,
			link,
			drop,
			primary_line,
			inline_blame,
			..
		} = &mut *frame;
		carets.clear();
		current.clear();
		lines.clear();
		brackets.clear();
		link.clear();
		*drop = None;
		*inline_blame = None;
		let primary_doc_line = text.byte_to_line(self.sels.primary().head.min(text.len()));
		*primary_line = primary_doc_line;
		let primary = self.sels.primary_index();
		let now_secs = if (self.blame.inline || self.blame.gutter) && !self.blame.entries.is_empty() {
			crate::blame::now_unix_secs()
		} else {
			0
		};
		let gutter_blame =
			self.blame.gutter && self.layout == Layout::Block && !self.blame.entries.is_empty();
		let mut primary_last_row: Option<(u64, u32)> = None;
		// Word marks (byte ranges of a line) as display columns of a row.
		let word_cols = |row: &mut Row, line_start: usize, marks: Option<&git::Marks>| {
			row.words.clear();
			let extra = row
				.preedit
				.or(row.ghost_inline)
				.map_or_default(|(a, b)| (b - a) as usize);
			let len = row.text.len() - extra;
			for r in marks.into_iter().flatten() {
				let (a, b) = ((r.start as usize).max(row.byte0), (r.end as usize).min(row.byte0 + len));
				if a >= b {
					continue;
				}
				let ca = Self::col_in_row(row, line_start, line_start + a, tab).unwrap_or(row.x0);
				let cb = Self::col_in_row(row, line_start, line_start + b, tab).unwrap_or(ca);
				row.words
					.extend(source_cells(&row.inlays, row.inlay_prefix, ca, cb));
			}
		};
		for (i, row) in rows.iter_mut().enumerate() {
			row.sel.clear();
			row.scope.clear();
			row.marks.clear();
			row.occur.clear();
			row.diags.clear();
			row.fade = false;
			row.diag_gutter = 0;
			row.atoms.clear();
			row.snippets.clear();
			row.blame_label.clear();
			row.blame_heat = None;
			if row.line == usize::MAX {
				continue;
			}
			// Phantom rows hold no text: no carets, selections or finds.
			if let Some(k) = row.ghost {
				match row.phantom_kind {
					paint::PHANTOM_COMPLETION | paint::PHANTOM_ROOM => {
						row.git = 0;
						row.tint = 0;
						row.words.clear();
						continue;
					},
					paint::PHANTOM_AI_ADD => {
						let ai = self.inline_ai.as_ref();
						let skip = self.ghost_phantoms_above(row.line)
							+ ai.map_or(0, |ai| ai.room_above(row.line));
						row.git = paint::GIT_AI;
						row.tint = paint::TINT_ADD;
						let marks = ai
							.and_then(|ai| ai.phantom_line(row.line, k.saturating_sub(skip)))
							.and_then(|(_, m)| m);
						word_cols(row, 0, marks);
						continue;
					},
					_ => {
						let ghost_n = self.ghost_phantoms_above(row.line);
						let ai_n = self
							.inline_ai
							.as_ref()
							.map_or(0, |ai| ai.room_above(row.line) + ai.phantoms_above(row.line));
						let room = self.room_rows(row.line);
						let skip = ghost_n + ai_n + room;
						if k < skip {
							continue;
						}
						let k = k - skip;
						row.git = paint::GIT_PHANTOM;
						row.tint = paint::TINT_DEL;
						let marks = git::above(hunks, row.line)
							.and_then(|h| self.git.changes.words(h))
							.and_then(|w| w.old.get(k as usize));
						word_cols(row, 0, marks);
						continue;
					},
				}
			}
			let ai = self.inline_ai.as_ref().and_then(|ai| ai.line(row.line));
			let at = git::find(hunks, row.line);
			let h = at.map(|i| &hunks[i]);
			let range = text.line_range(row.line);
			let line_start = range.start;
			let line_end = range.end;
			if let Some(ai) = ai {
				// The assistant's band over its range, faint where the
				// answer hasn't reached; the text faded there while it streams.
				row.fade = matches!(ai, AiLine::Pending);
				row.git = match ai {
					AiLine::Waiting | AiLine::Pending => paint::GIT_AI_WAIT,
					AiLine::Deleted(_) | AiLine::Kept => paint::GIT_AI,
				};
				let words = match ai {
					AiLine::Deleted(words) => {
						row.tint = paint::TINT_DEL;
						words
					},
					_ => {
						row.tint = 0;
						None
					},
				};
				word_cols(row, line_start, words);
			} else {
				row.git = match h.map(|h| h.kind) {
					Some(git::Kind::Deleted)
						if row.sub == 0 && !(inline && h.is_some_and(|h| self.expanded(h))) =>
					{
						paint::GIT_DEL
					},
					Some(git::Kind::Deleted) | None => 0,
					Some(git::Kind::Added) => paint::GIT_ADD,
					Some(git::Kind::Modified) => paint::GIT_MOD,
				};
				row.tint = match h.map(|h| h.kind) {
					Some(git::Kind::Added) if inline => paint::TINT_ADD,
					Some(git::Kind::Modified) if inline => paint::TINT_MOD,
					_ => 0,
				};
				let marks = match (at, h) {
					(Some(i), Some(h)) if inline && h.kind == git::Kind::Modified => self
						.git
						.changes
						.words(i)
						.and_then(|w| w.new.get(row.line - h.new.start)),
					_ => None,
				};
				word_cols(row, line_start, marks);
			}
			let row_start = line_start + row.byte0;
			let extra = row
				.preedit
				.or(row.ghost_inline)
				.map_or_default(|(a, b)| (b - a) as usize);
			let text_len = row.text.len() - extra;
			let row_end = row_start + text_len;
			let at_end = row_end == line_end;
			let vis_row = first + i as u64;
			// Convert the clipped document range to source columns once, then
			// split its paint at hints. Endpoints alone would tint the hints too.
			let cols = |row: &Row, m: &Range<usize>| {
				let at = |byte| Self::col_in_row(row, line_start, byte, tab).unwrap_or(row.x0);
				(at(m.start.max(row_start)), at(m.end.min(row_end)))
			};
			let hints = &row.inlays;
			let prefix = row.inlay_prefix;
			let spans = |a, b| source_cells(hints, prefix, a, b);
			// A selected range's runs on this row.
			let runs = |row: &Row, r: &Range<usize>| {
				let mut out = SmallVec::<[(u32, u32, bool); 2]>::new();
				if !r.is_empty() && r.start <= row_end && r.end > row_start {
					let (a, b) = cols(row, r);
					let eol = at_end && r.end > line_end;
					// The selected newline's half-cell follows even an end-of-line
					// hint.
					let end = eol.then(|| row.visual_col_glyph(b));
					for (start, stop) in spans(a, b + u32::from(eol)) {
						let newline = end.is_some_and(|col| stop > col);
						out.push((start, stop - u32::from(newline), newline));
					}
				}
				out
			};
			// A search scope tints text cells, not the selection's half-cell
			// markers for newlines.
			if let Some(scope) = &scope
				&& scope.start < row_end
				&& scope.end > row_start
			{
				let (a, b) = cols(row, scope);
				row.scope.extend(spans(a, b));
			}
			for (k, sel) in self.sels.iter().enumerate() {
				row.sel.extend(runs(row, &sel.range()));
				// A caret at a wrapped row's break belongs to the next row.
				// An inline view (a Markdown code block) shows none
				// unless it has focus: the document's caret is elsewhere.
				let head = sel.head;
				let on_row = (focused || self.layout != Layout::Inline)
					&& head >= row_start
					&& (head < row_end || (head == row_end && at_end));
				if on_row && let Some(col) = Self::col_in_row(row, line_start, head, tab) {
					let col = if k == primary && row.preedit.is_some() {
						row.visual_col_glyph(col) + self.preedit_caret(row, col)
					} else {
						row.visual_col_caret(col)
					};
					let caret = Caret { row: vis_row, col };
					if k == primary {
						carets.insert(0, caret);
					} else {
						carets.push(caret);
					}
					if !current.contains(&row.line) {
						current.push(row.line);
					}
					if focused && !any_selected {
						lines.push(vis_row);
					}
				}
			}
			if let Some(r) = &self.input.link
				&& r.start < row_end
				&& r.end > row_start
			{
				let (a, b) = cols(row, r);
				link.extend(spans(a, b).map(|(a, b)| (vis_row, a, b)));
			}
			if let Some(at) = drop_at
				&& at >= row_start
				&& (at < row_end || (at == row_end && at_end))
				&& let Some(col) = Self::col_in_row(row, line_start, at, tab)
			{
				*drop = Some(Caret { row: vis_row, col: row.visual_col_caret(col) });
			}
			// Continuation rows of a current line are current too.
			if focused && !any_selected && current.contains(&row.line) && !lines.contains(&vis_row) {
				lines.push(vis_row);
			}
			for d in &self.diags.list {
				// Track highest severity (lowest code + 1) for the line's gutter
				// dot.
				if row.sub == 0
					&& d.range.start <= line_end
					&& d.range.end.max(d.range.start + 1) > line_start
				{
					let sev = d.severity.code() + 1;
					if row.diag_gutter == 0 || sev < row.diag_gutter {
						row.diag_gutter = sev;
					}
				}
				// An empty range marks one character (or the line end).
				let end = d.range.end.max(d.range.start + 1);
				if end <= row_start || d.range.start > row_end || (d.range.start == row_end && !at_end)
				{
					continue;
				}
				let (a, b) = cols(row, &(d.range.start..end));
				row.diags
					.extend(spans(a, b.max(a + 1)).map(|(a, b)| (a, b, d.severity.code())));
			}
			let found = &self.atoms.found;
			let from = found.partition_point(|f| f.range.end <= row_start);
			for f in found[from..].iter().take_while(|f| f.range.start < row_end) {
				let (a, b) = cols(row, &f.range);
				let kind = self.atoms.list[f.atom].kind.code();
				row.atoms.extend(spans(a, b).map(|(a, b)| (a, b, kind)));
			}
			for m in visible {
				if m.end > row_start && m.start < row_end {
					let (a, b) = cols(row, m);
					let current = current_hit.as_ref() == Some(m);
					row.marks.extend(spans(a, b).map(|(a, b)| (a, b, current)));
				}
			}
			for m in occur {
				if *m != own && m.end > row_start && m.start < row_end {
					let (a, b) = cols(row, m);
					row.occur.extend(spans(a, b));
				}
			}
			for (r, active) in &snippet_stops {
				if r.end < row_start || r.start > row_end {
					continue;
				}
				if r.is_empty() {
					if r.start >= row_start
						&& (r.start < row_end || (r.start == row_end && at_end))
						&& let Some(a) = Self::col_in_row(row, line_start, r.start, tab)
					{
						let a = row.visual_col_glyph(a);
						row.snippets.push((a, a, *active));
					}
				} else {
					let (a, b) = cols(row, r);
					row.snippets
						.extend(spans(a, b).map(|(a, b)| (a, b, *active)));
				}
			}
			// Gutter blame heat & hunk label.
			if gutter_blame
				&& row.sub == 0
				&& let Some(entry) = self.blame.line(row.line)
			{
				row.blame_heat = Some((self.blame.heat(entry), entry.uncommitted));
				let hunk_start = row.line == 0
					|| i == 0
					|| self
						.blame
						.line(row.line - 1)
						.is_none_or(|prev| !prev.same_hunk(entry));
				if hunk_start {
					let max_cols = crate::blame::BLAME_GUTTER_COLS.saturating_sub(2) as usize;
					row.blame_label = crate::blame::format_gutter(entry, now_secs, max_cols);
				}
			}
			// Track the end column of the primary caret's line for inline blame.
			if self.blame.inline && row.line == primary_doc_line && at_end && row.chip.is_none() {
				let mut col = row.col0;
				for (_, cluster) in Clusters::from(&row.text, 0) {
					col += advance(cluster, col, tab);
				}
				let end_col = row.visual_col_glyph(col - row.col0 + row.x0);
				primary_last_row = Some((vis_row, end_col));
			}
		}
		if self.blame.inline
			&& self.layout == Layout::Block
			&& !self.blame.entries.is_empty()
			&& let Some((vis_row, end_col)) = primary_last_row
			&& let Some(entry) = self.blame.line(primary_doc_line)
		{
			let text = crate::blame::format_inline(entry, now_secs);
			*inline_blame = Some((vis_row, end_col + 3, text));
		}
		// The bracket pair at or around a lone caret.
		if self.sels.len() == 1
			&& !any_selected
			&& doc.meta.tier().brackets()
			&& let Some((a, b)) = self.caret_pair(doc, self.sels.primary().head)
		{
			for at in [a, b] {
				let line = text.byte_to_line(at);
				let line_start = text.line_to_byte(line);
				for (i, row) in rows.iter().enumerate() {
					if row.line == line
						&& let Some(col) = Self::col_in_row(row, line_start, at, tab)
						&& at < line_start + row.byte0 + row.text.len()
					{
						brackets.push((first + i as u64, row.visual_col_glyph(col), 1));
						break;
					}
				}
			}
		}
		frame.focused = focused;
	}

	/// Display columns of the composition before its caret (the IME's own
	/// caret sits inside the composition).
	fn preedit_caret(&self, row: &Row, at: u32) -> u32 {
		let (Some((pre, cursor)), Some(_)) = (&self.input.preedit, row.preedit) else {
			return 0;
		};
		let upto = cursor.map_or(pre.len(), |(s, _)| pre.floor_char_boundary(s));
		let start = row.col0 + (at - row.x0);
		let mut col = start;
		let tab = self.text.map.tab();
		for (_, cluster) in Clusters::from(&pre[..upto], 0) {
			col += advance(cluster, col, tab);
		}
		col - start
	}
}
