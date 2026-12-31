//! Setting the selections and editing through them: expand and shrink,
//! goto, the status facts, copy, applying transactions and inserting text.

use std::{ops::Range, sync::Arc};

use stencil_textbuf::{ChangeSet, EditKind, Selection, Selections, Transaction};

use crate::{
	A11Y_MS, BRACKET_SCAN, COPIED_MS, CodeView, Document, Facts, Layout, LineRange, comments, edit,
	eol_str, expand, language_name, snippet,
};

impl CodeView {
	/// The bytes the view shows: the document, or an inline view's lines.
	pub(crate) fn whole(&self, doc: &Document) -> Range<usize> {
		if self.layout == Layout::Inline {
			let lines = self.text.map.lines();
			doc.text.line_to_byte(lines.start)..doc.text.line_range(lines.end - 1).end
		} else {
			0..doc.text.len()
		}
	}

	/// Expand selection (`shrink` false: every selection grows to the next
	/// larger enclosing range, [`expand`]) or shrink selection (back to the
	/// selections the last expand replaced).
	pub(crate) fn expand_selection(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		shrink: bool,
	) {
		let sels = if shrink {
			let Some(sels) = self.search.expansion.shrink(&self.sels, doc.version) else {
				return;
			};
			sels
		} else {
			let grown = {
				let quoted = |at: usize| self.quoted(doc, at);
				let string = |at: usize| self.string_at(doc, at);
				let ast_grow = |r: Range<usize>| doc.ast_expand(r);
				let scope = expand::Scope {
					text:     &doc.text,
					quoted:   &quoted,
					string:   &string,
					doc:      self.whole(doc),
					limit:    BRACKET_SCAN,
					ast_grow: Some(&ast_grow),
				};
				expand::expand(&scope, &self.sels)
			};
			self
				.search
				.expansion
				.expanded(&self.sels, &grown, doc.version);
			grown
		};
		self.set_selections(ui, doc, sels);
	}

	/// Replaces the selections (a motion, a click, find), keeping the carets
	/// on screen and restarting the blink.
	pub fn set_selections(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		sels: Selections,
	) {
		self.catch_up(doc);
		let prev = std::mem::replace(&mut self.sels, sels);
		self.sels.clamp(&doc.text);
		self.snap_selections(Some(&prev));
		self.drop_ghost_if_detached();
		if let Some(session) = &self.snippet
			&& !session.contains_selections(&self.sels)
		{
			self.snippet = None;
		}
		self.carets.epoch = ui.now;
		let head = self.sels.primary().head;
		self.reveal(ui, doc, head, false);
		self.work.a11y_due = ui.now + A11Y_MS;
	}

	/// Places a single caret at byte `at`.
	pub fn set_caret(&mut self, ui: &mut stencil_ui::Document, doc: &Document, at: usize) {
		self.set_selections(ui, doc, Selections::caret(at));
	}

	/// Goes to 1-based `line` and `col` (display column; `None`: the first
	/// non-blank), centers it and flashes it for [`FLASH_MS`](crate::FLASH_MS).
	pub fn goto(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		line: usize,
		col: Option<u32>,
	) {
		self.catch_up(doc);
		let line = line.clamp(1, doc.text.len_lines()) - 1;
		self.unfold_hiding(line);
		let row = self.text.map.row_of(line);
		let at = if let Some(c) = col {
			self
				.text
				.map
				.hit(&doc.text, row, f64::from(c.saturating_sub(1)))
		} else {
			let range = doc.text.line_range(line);
			let blanks = doc
				.text
				.chars_at(range.start)
				.take_while(|c| *c == ' ' || *c == '\t')
				.count();
			range.start + blanks.min(range.len())
		};
		self.land_at(ui, doc, line, at);
	}

	/// Reveals and flashes an exact byte position, independent of wrapping and
	/// tab width.
	pub fn goto_byte(&mut self, ui: &mut stencil_ui::Document, doc: &Document, at: usize) {
		self.catch_up(doc);
		let at = doc.text.floor_char(at.min(doc.text.len()));
		let line = doc.text.byte_to_line(at);
		self.unfold_hiding(line);
		self.land_at(ui, doc, line, at);
	}

	/// Selects `lines` whole, line breaks included as ⌘L does (clamped to the
	/// text), and centers them. The caret is at their start, where a range
	/// taller than the view shows from ([`Self::centered`]).
	pub fn goto_lines(&mut self, ui: &mut stencil_ui::Document, doc: &Document, lines: LineRange) {
		self.catch_up(doc);
		let count = doc.text.len_lines();
		let first = (lines.first as usize).clamp(1, count) - 1;
		let last = (lines.last as usize).clamp(1, count) - 1;
		self.unfold_hiding(last);
		self.unfold_hiding(first);
		let start = doc.text.line_to_byte(first);
		let end = doc.text.line_to_byte(last + 1);
		self.land(ui, doc, Selection::new(end, start));
	}

	fn land_at(&mut self, ui: &mut stencil_ui::Document, doc: &Document, line: usize, at: usize) {
		self.rows.frame.borrow_mut().flash = Some((line, ui.now));
		self.land(ui, doc, Selection::caret(at));
	}

	/// Makes `sel` the only selection and centers its caret.
	fn land(&mut self, ui: &mut stencil_ui::Document, doc: &Document, sel: Selection) {
		self.sels = Selections::single(sel);
		self.snap_selections(None);
		self.drop_ghost_if_detached();
		self.carets.epoch = ui.now;
		self.reveal(ui, doc, sel.head, true);
		self.work.a11y_due = ui.now + A11Y_MS;
	}

	/// `Ln 12, Col 4`, or `3 selections` with several; prefixed with the active
	/// Vim mode badge, pending keys, and macro indicator when Vim mode is on.
	pub fn summary(&self) -> String {
		let frame = self.rows.frame.borrow();
		let pos = if self.sels.len() > 1 {
			stencil_i18n::tr!("editor.selections", count = self.sels.len())
		} else {
			let (line, col) = frame
				.carets
				.first()
				.and_then(|c| frame.index(c.row).map(|i| (frame.rows[i].line, c.col)))
				// A row an edit re-marked has no line until it is painted again.
				.filter(|&(line, _)| line != usize::MAX)
				.unwrap_or((0, 0));
			stencil_i18n::tr!("editor.position", line = line + 1, column = col + 1)
		};
		let Some(vim) = self.vim_status() else {
			return pos;
		};
		let mut badge = String::from(vim.mode.badge());
		if !vim.pending.is_empty() {
			badge.push(' ');
			badge.push_str(&vim.pending);
		}
		if let Some(rec) = vim.recording {
			badge.push_str(" · @");
			badge.push(rec);
		}
		format!("{badge} · {pos}")
	}

	/// The status facts.
	pub fn facts(&mut self, doc: &Document) -> Facts {
		self.catch_up(doc);
		let p = self.sels.primary();
		let (line, _, col) = self.text.map.point(&doc.text, p.head);
		let selected = self
			.sels
			.iter()
			.map(|s| doc.text.byte_to_char(s.end()) - doc.text.byte_to_char(s.start()))
			.sum();
		Facts {
			line: line + 1,
			col: col + 1,
			selections: self.sels.len(),
			selected,
			eol: doc.meta.stored.eol,
			encoding: doc.meta.stored.encoding.name(),
			indent: doc.meta.indent,
			language: language_name(&doc.meta.grammar()),
			vim: self.vim_status(),
		}
	}

	/// Copies the selections (or the carets' lines) to the clipboard with a
	/// copy flash; false when there is nothing to copy.
	pub fn copy(&mut self, ui: &mut stencil_ui::Document, doc: &Document) -> bool {
		self.catch_up(doc);
		let text = edit::copied(&doc.text, &self.sels);
		if text.is_empty() {
			return false;
		}
		ui.copy(text);
		self.rows.frame.borrow_mut().copied = ui.now + COPIED_MS;
		ui.mark_paint(self.nodes.text);
		true
	}

	/// Applies a local transaction built from this view's selections: the
	/// document changes, the view follows (its own carets become the
	/// transaction's `after`), the caret stays visible. The caller tells
	/// the host ([`CodeAction::Edited`](crate::CodeAction::Edited)).
	pub fn apply(&mut self, ui: &mut stencil_ui::Document, doc: &mut Document, tx: &Transaction) {
		if let Some(session) = &mut self.snippet {
			session.map_changes(&tx.changes);
		}
		self.apply_with_snippet_mapped(ui, doc, tx);
	}

	fn apply_with_snippet_mapped(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		tx: &Transaction,
	) {
		let _span = tracing::trace_span!("code_edit").entered();
		doc.apply(tx);
		self.follow(doc);
		self.sels = tx.after.clone();
		self.sels.clamp(&doc.text);
		self.snap_selections(None);
		if let Some(session) = &self.snippet
			&& !session.contains_selections(&self.sels)
		{
			self.snippet = None;
		}
		self.after_edit(ui, doc);
	}

	/// After a change the view made: blink restarts, the caret shows, the
	/// accessibility window refreshes soon.
	pub(crate) fn after_edit(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		self.carets.epoch = ui.now;
		self.search.find.edited();
		let head = self.sels.primary().head;
		self.reveal(ui, doc, head, false);
		self.work.a11y_due = ui.now + A11Y_MS;
	}

	/// Inserts a `TextMate` / LSP snippet template at the primary selection,
	/// starting an interactive tabstop session (with mirrored tabstops, choices,
	/// and `Tab` / `⇧Tab` navigation). Ready for both LSP completions and the
	/// Command Palette.
	pub fn insert_snippet(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		body: &str,
		env: &snippet::SnippetEnv,
	) -> Option<Transaction> {
		self.catch_up(doc);
		self.replace_completion(ui, doc, self.sels.primary().range(), body, Some(env), Vec::new())
	}

	/// Replaces the completion range and applies any additional edits (such as
	/// imports) against the same snapshot in one undo step. Snippet stops are
	/// placed in the *result*, including shifts from edits before the main one.
	pub fn replace_completion(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		range: Range<usize>,
		body: &str,
		env: Option<&snippet::SnippetEnv>,
		mut other: Vec<(Range<usize>, Arc<str>)>,
	) -> Option<Transaction> {
		if doc.read_only()
			|| range.start > range.end
			|| range.end > doc.text.len()
			|| !doc.text.is_char_boundary(range.start)
			|| !doc.text.is_char_boundary(range.end)
		{
			return None;
		}
		self.catch_up(doc);
		other.sort_unstable_by_key(|(r, _)| (r.start, r.end));
		let mut base = range.start;
		let mut previous: Option<&Range<usize>> = None;
		for (r, text) in &other {
			if previous.is_some_and(|p| p.end > r.start || p == r)
				|| r.end < r.start
				|| r.end > doc.text.len()
				|| !doc.text.is_char_boundary(r.start)
				|| !doc.text.is_char_boundary(r.end)
			{
				return None;
			}
			if r.end <= range.start && *r != range {
				base = base - r.len() + text.len();
			} else if r.start < range.end || *r == range {
				return None;
			}
			previous = Some(r);
		}
		let (inserted, session, after) = if let Some(env) = env {
			let start = doc.text.line_to_byte(doc.text.byte_to_line(range.start));
			let prefix = doc.text.text(start..range.start);
			let indent = &prefix[..prefix.len() - prefix.trim_start_matches([' ', '\t']).len()];
			let expanded = snippet::expand(
				body,
				base,
				indent,
				crate::document::indent_unit(doc.meta.indent),
				eol_str(doc.meta.stored.newline),
				env,
			)?;
			let (session, after) = snippet::SnippetSession::start(expanded.groups);
			(Arc::from(expanded.text), session, after)
		} else {
			(Arc::from(body), None, Selections::caret(base + body.len()))
		};
		let i = other.partition_point(|(r, _)| r.end <= range.start);
		other.insert(i, (range, inserted));
		let changes = ChangeSet::from_edits(doc.text.len(), other).ok()?;
		let tx = Transaction {
			changes,
			before: self.sels.clone(),
			after,
			kind: EditKind::Other,
			at_ms: ui.now,
		};
		// Clear any previous session before applying so `apply` doesn't map the
		// stale one.
		self.snippet = None;
		self.apply(ui, doc, &tx);
		self.snippet = session;
		self.marks(doc);
		ui.mark_paint(self.nodes.text);
		Some(tx)
	}

	/// Whether an interactive snippet tabstop session is active.
	#[must_use]
	pub const fn snippet_active(&self) -> bool {
		self.snippet.is_some()
	}

	/// Exits active snippet tabstop mode, keeping the current carets.
	pub fn cancel_snippet(&mut self, ui: &mut stencil_ui::Document, doc: &Document) -> bool {
		if self.snippet.take().is_some() {
			self.marks(doc);
			ui.mark_paint(self.nodes.text);
			true
		} else {
			false
		}
	}

	/// Steps to the next (`back == false`, `Tab`) or previous (`back == true`,
	/// `⇧Tab`) snippet tabstop. Returns true when handled.
	pub fn snippet_step(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		back: bool,
	) -> bool {
		let Some(session) = &mut self.snippet else {
			return false;
		};
		if back {
			if let Some(sels) = session.prev() {
				self.set_selections(ui, doc, sels);
				self.marks(doc);
				ui.mark_paint(self.nodes.text);
			}
		} else {
			let (sels, finished) = session.advance();
			if finished {
				self.snippet = None;
			}
			self.set_selections(ui, doc, sels);
			self.marks(doc);
			ui.mark_paint(self.nodes.text);
		}
		true
	}

	/// Cycles to the next choice on an active choice tabstop (`${1|a,b,c|}`).
	pub fn snippet_cycle_choice(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
	) -> Option<Transaction> {
		let (changes, after) = self.snippet.as_mut()?.cycle_choice(&doc.text)?;
		let tx = Transaction {
			changes,
			before: self.sels.clone(),
			after,
			kind: EditKind::Other,
			at_ms: ui.now,
		};
		self.apply_with_snippet_mapped(ui, doc, &tx);
		Some(tx)
	}

	/// Inserts `s` at every selection (an app's insert path, host actions);
	/// returns the transaction for
	/// [`CodeAction::Edited`](crate::CodeAction::Edited), `None` when read-only.
	pub fn insert_text(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		s: &str,
	) -> Option<Transaction> {
		if doc.read_only() {
			return None;
		}
		self.catch_up(doc);
		let tx = {
			let quoted = |_: usize| false;
			let cx = self.ctx(doc, &quoted, ui.now);
			match edit::paste(&cx, s) {
				edit::Outcome::Edit(tx) => tx,
				_ => return None,
			}
		};
		self.apply(ui, doc, &tx);
		Some(tx)
	}

	/// The editing context over `doc` and the selections.
	pub(crate) fn ctx<'a>(
		&'a self,
		doc: &'a Document,
		quoted: &'a dyn Fn(usize) -> bool,
		now: f64,
	) -> edit::Ctx<'a> {
		let grammar = doc.meta.grammar();
		let comments = comments(&grammar);
		edit::Ctx {
			text: &doc.text,
			sels: &self.sels,
			unit: crate::document::indent_unit(doc.meta.indent),
			tab: self.text.map.tab(),
			eol: eol_str(doc.meta.stored.newline),
			line_cmt: comments.0,
			block: comments.1,
			tags: stencil_highlight::tags(&grammar),
			quoted,
			now,
			atoms: self.edit_atoms(),
		}
	}
}
