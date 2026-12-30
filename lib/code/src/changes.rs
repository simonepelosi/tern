//! The view's git changes: the bases and diffs the host sets, hunks shown
//! inline as phantom rows or in the gutter lane, stepping between them, and
//! the hunk hover bar and peek.

use stencil_icons::{Icon, IconHandle};
use stencil_textbuf::{ChangeSet, EditKind, Rope, Transaction};
use stencil_ui::{
	EventKind, NodeId, Tag,
	css::Property as P,
	top_layer::{InputTrap, LayerTier},
	ui,
};

use crate::{CodeView, Document, Slot, git, host, input};

impl CodeView {
	/// Sets the stored versions git markers compare against (the index and
	/// `HEAD`, from the host's repository; [`git::pick_first`] picks one);
	/// `None` removes the markers.
	pub fn set_git_bases(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		bases: Option<git::Bases>,
	) {
		self.catch_up(doc);
		self.git.changes.set_bases(bases);
		self.rail.marks_key = None;
		if !self.git.changes.active() {
			self.close_peek(ui);
			self.close_hover(ui);
		}
		self.sync_phantoms(true);
		self.apply_wrap(doc);
		self.layout(ui, doc);
	}

	/// Shows `hunks` of the text against `base`: a diff the host already
	/// has (a review's hunk), taken as it is ([`git::Changes::set_diff`]).
	pub fn set_git_diff(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		base: Rope,
		hunks: Vec<git::Hunk>,
	) {
		self.catch_up(doc);
		self.git.changes.set_diff(doc, base, hunks);
		self.rail.marks_key = None;
		self.close_peek(ui);
		self.close_hover(ui);
		self.sync_phantoms(true);
		self.layout(ui, doc);
	}

	/// Shows every hunk's base lines inline by default (`on`), not only
	/// deletions' (a review shows what a change removed); the git marker
	/// still hides and shows them per hunk.
	pub fn set_old_lines_open(&mut self, ui: &mut stencil_ui::Document, doc: &Document, on: bool) {
		if on == self.git.old_open {
			return;
		}
		self.git.old_open = on;
		self.git.flipped.clear();
		self.sync_phantoms(true);
		self.layout(ui, doc);
	}

	/// The baseline the git markers compare with ("vs index" / "vs HEAD"
	/// in the block's chrome); `None` without changes.
	pub const fn git_baseline(&self) -> Option<git::Baseline> {
		self.git.changes.baseline()
	}

	/// Whether git changes show inline (else the gutter lane alone).
	pub const fn git_inline(&self) -> bool {
		self.git.inline
	}

	/// Shows git changes inline, or in the gutter lane alone: there a
	/// change's old lines and what can be done with it open from its marker
	/// ([`Self::open_peek`]), and the pointer over its text brings up no
	/// hover bar.
	pub fn set_git_inline(&mut self, ui: &mut stencil_ui::Document, doc: &Document, on: bool) {
		if on == self.git.inline {
			return;
		}
		self.git.inline = on;
		self.close_hover(ui);
		self.close_peek(ui);
		self.close_hunk_bar(ui);
		self.sync_phantoms(true);
		self.apply_wrap(doc);
		self.layout(ui, doc);
	}

	/// Whether the gutter lane is all that shows the git changes, so the
	/// gutter keeps room for it without line numbers.
	pub(crate) const fn lane_only(&self) -> bool {
		!self.git.inline && self.git.changes.active()
	}

	/// Whether the inline diff shows now: on and not capped.
	pub(crate) const fn inline_shown(&self) -> bool {
		self.git.inline && !self.git.changes.capped()
	}

	/// Whether hunk `h` shows its base lines as phantom rows.
	pub(crate) fn expanded(&self, h: &git::Hunk) -> bool {
		let open = self.git.old_open || h.kind == git::Kind::Deleted;
		!h.old.is_empty() && (open != self.git.flipped.contains(&h.old.start))
	}

	/// Puts the expanded hunks' base lines, multi-line ghost continuation rows,
	/// the inline AI prompt block's room and its inserted preview lines in the
	/// display map as phantom rows, keeping the anchor's text row still;
	/// `refill`: the phantom rows shown are refilled even when their places
	/// held.
	pub(crate) fn sync_phantoms(&mut self, refill: bool) {
		let before = self.text.map.phantoms_above(self.scroll.anchor.line);
		let mut rows: Vec<(usize, u32)> = if self.inline_shown() {
			self
				.git
				.changes
				.hunks()
				.iter()
				.filter(|h| self.expanded(h))
				.map(git::phantom_rows)
				.collect()
		} else {
			Vec::new()
		};
		// Multi-line ghost continuation rows below the caret line.
		if let Some(ghost_rows) = self.ghost_phantom_rows() {
			rows.push(ghost_rows);
		}
		// The inline AI prompt block's room above its range, and its inserted
		// preview rows.
		if let Some(ai) = &self.inline_ai {
			rows.push((ai.anchor_lines.start, ai.room_above(ai.anchor_lines.start)));
			rows.extend(ai.phantom_rows());
		}
		// A finger's hunk bar takes its room as blank phantom rows.
		if let Some(room) = self.bar_room() {
			rows.push(room);
		}
		rows.sort_by_key(|&(line, _)| line);
		let changed = self.text.map.set_phantoms(rows);
		if changed {
			self.rail.marks_key = None;
			let after = self.text.map.phantoms_above(self.scroll.anchor.line);
			let a = &mut self.scroll.anchor;
			a.sub = if a.sub >= before {
				a.sub - before + after
			} else {
				a.sub.min(after)
			};
			self.rebase_wheel();
		}
		if changed || refill {
			for row in &mut self.rows.frame.borrow_mut().rows {
				if row.ghost.is_some() {
					row.line = usize::MAX;
				}
			}
			self.rows.stale = true;
		}
	}

	/// Whether hunk `i`'s old lines show and hide inline (its marker folds
	/// them rather than opening the peek).
	pub(crate) fn folds_old(&self, i: usize) -> bool {
		self.inline_shown()
			&& self
				.git
				.changes
				.hunks()
				.get(i)
				.is_some_and(|h| !h.old.is_empty())
	}

	/// Shows or hides hunk `i`'s base lines inline.
	pub fn toggle_old_lines(&mut self, ui: &mut stencil_ui::Document, doc: &Document, i: usize) {
		let Some(key) = self
			.git
			.changes
			.hunks()
			.get(i)
			.filter(|h| !h.old.is_empty())
			.map(|h| h.old.start)
		else {
			return;
		};
		match self.git.flipped.iter().position(|&k| k == key) {
			Some(at) => {
				self.git.flipped.swap_remove(at);
			},
			None => self.git.flipped.push(key),
		}
		self.sync_phantoms(false);
		self.layout(ui, doc);
		self.refresh_hover(ui, doc);
	}

	/// Moves the caret to the next change after it (`back`: the one before),
	/// wrapping around, centered with the goto flash, gliding there; false
	/// without changes.
	pub fn step_change(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		back: bool,
	) -> bool {
		let line = doc.text.byte_to_line(self.sels.primary().head);
		let Some(target) = git::step(self.git.changes.hunks(), line, doc.text.len_lines() - 1, back)
		else {
			return false;
		};
		self.goto_gliding(ui, doc, target);
		true
	}

	/// Moves the caret to git change `k` (the first non-blank of its first
	/// line), centered with the goto flash, gliding there; false without
	/// that change.
	pub fn goto_change(&mut self, ui: &mut stencil_ui::Document, doc: &Document, k: usize) -> bool {
		let last = doc.text.len_lines() - 1;
		let Some(line) = self
			.git
			.changes
			.hunks()
			.get(k)
			.map(|h| h.new.start.min(last))
		else {
			return false;
		};
		self.goto_gliding(ui, doc, line);
		true
	}

	/// [`Self::goto`] 0-based `line`, gliding there ([`Self::glide_from`]).
	fn goto_gliding(&mut self, ui: &mut stencil_ui::Document, doc: &Document, line: usize) {
		let from = self.offset();
		self.goto(ui, doc, line + 1, None);
		self.glide_from(ui, doc, from, self.sels.primary().head);
	}

	/// The edit reverting hunk `i` to its base lines.
	pub fn revert_change(&self, doc: &Document, i: usize) -> Option<ChangeSet> {
		self
			.git
			.changes
			.revert(&doc.text, self.git.changes.hunks().get(i)?)
	}

	/// The patch staging hunk `i` ([`git::stage_patch`]; `None` when it
	/// cannot be staged).
	pub fn stage_change(&self, doc: &Document, i: usize) -> Option<String> {
		self
			.git
			.changes
			.stage_patch(&doc.text, self.git.changes.hunks().get(i)?)
	}

	/// The index of the hunk with key `key` ((first text line, first base
	/// line), as the hover bar names it).
	pub(crate) fn hunk_by_key(&self, key: (usize, usize)) -> Option<usize> {
		self
			.git
			.changes
			.hunks()
			.iter()
			.position(|h| (h.new.start, h.old.start) == key)
	}

	/// The hunk shown on visual row `row` (a phantom row's hunk, or the
	/// hunk marking the row's line).
	pub(crate) fn hunk_on_row(&self, row: u64) -> Option<usize> {
		match self.text.map.slot(row) {
			Slot::Phantom(line, _) => git::above(self.git.changes.hunks(), line),
			Slot::Text(line, _) => git::find(self.git.changes.hunks(), line),
		}
	}

	/// Shows the hover bar of hunk `i` (`None`: hides it): Revert, Stage
	/// when the host stages, and the deleted lines' toggle inline.
	pub fn hover_hunk(&mut self, ui: &mut stencil_ui::Document, doc: &Document, i: Option<usize>) {
		let key = i
			.and_then(|i| self.git.changes.hunks().get(i))
			.map(|h| (h.new.start, h.old.start));
		if key == self.git.hover.as_ref().map(|h| h.0) {
			return;
		}
		self.close_hover(ui);
		let (Some(key), Some(i)) = (key, i) else {
			return;
		};
		let h = self.git.changes.hunks()[i].clone();
		let root = self.nodes.root;
		let hover_root = ui.create(Tag::Div);
		ui.append(root, hover_root);
		ui!(patch ui, hover_root =>
			<div class="ed-hunk" role="toolbar" aria-label={stencil_i18n::tr!("changes.change")}/>
		);
		ui.on_event(hover_root, EventKind::PointerDown, |_, ev| ev.stop());
		if self.inline_shown() && !h.old.is_empty() {
			let shown = self.expanded(&h);
			let title = if shown {
				stencil_i18n::tr!("changes.hide_title")
			} else {
				stencil_i18n::tr!("changes.show_title")
			};
			let b = ui.create(Tag::Button);
			ui.add_class(b, "ed-hb");
			ui.add_class(b, "quiet");
			ui.set_attr(b, "title", title);
			ui.append_text(
				b,
				&if shown {
					stencil_i18n::tr!("changes.hide_old")
				} else {
					stencil_i18n::tr!("changes.show_old")
				},
			);
			ui.append(hover_root, b);
			ui.on_event(b, EventKind::Click, move |ui, _| input::toggle_key(ui, root, key));
		}
		if self.git.changes.can_stage() {
			let b = ui.create(Tag::Button);
			ui.add_class(b, "ed-hb");
			ui.set_attr(b, "title", stencil_i18n::tr!("changes.stage_title"));
			ui.append_text(b, &stencil_i18n::tr!("changes.stage"));
			ui.append(hover_root, b);
			ui.on_event(b, EventKind::Click, move |ui, _| input::stage_key(ui, root, key));
		}
		if !doc.read_only() {
			let b = ui.create(Tag::Button);
			ui.add_class(b, "ed-hb");
			ui.set_attr(b, "title", stencil_i18n::tr!("changes.revert_title"));
			ui.append_text(b, &stencil_i18n::tr!("changes.revert"));
			ui.append(hover_root, b);
			ui.on_event(b, EventKind::Click, move |ui, _| input::revert_key(ui, root, key));
		}
		self.git.hover = Some((key, hover_root));
		self.place_hover(ui, doc);
	}

	/// Removes the hunk hover bar.
	pub(crate) fn close_hover(&mut self, ui: &mut stencil_ui::Document) {
		if let Some((_, node)) = self.git.hover.take() {
			ui.remove(node);
		}
	}

	/// Rebuilds the hover bar for its hunk (its buttons changed).
	fn refresh_hover(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some((key, _)) = self.git.hover else {
			return;
		};
		self.close_hover(ui);
		let i = self.hunk_by_key(key);
		self.hover_hunk(ui, doc, i);
	}

	/// Keeps the hover bar on its hunk as the view scrolls: centered on the
	/// hunk's first row, held at the top edge while the rest of the hunk
	/// is still in view.
	pub(crate) fn place_hover(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		/// The bar's height (px, `.ed-hunk`).
		const BAR_H: f64 = 24.0;
		let Some((key, node)) = self.git.hover else {
			return;
		};
		let (Some(m), Some(i)) = (self.font.metrics, self.hunk_by_key(key)) else {
			self.close_hover(ui);
			return;
		};
		let h = &self.git.changes.hunks()[i];
		let last = doc.text.len_lines() - 1;
		let line = h.new.start.min(last);
		let top = if self.expanded(h) && self.inline_shown() {
			self.text.map.top_of(line)
		} else {
			self.text.map.row_of(line)
		};
		let end_line = h.new.end.max(h.new.start + 1).min(last + 1) - 1;
		let end = self.text.map.row_of(end_line) + u64::from(self.text.map.line_rows(end_line));
		// The bar's px are its own CSS px: window px are those times its zoom.
		let z = f64::from(ui.current_zoom(node));
		let bar_h = BAR_H * z;
		let row_h = f64::from(m.h);
		let first = (top as f64).mul_add(row_h, -self.offset()) + (row_h - bar_h) * 0.5;
		let floor = (end as f64).mul_add(row_h, -self.offset()) - bar_h;
		let y = first.max(floor.min(2.0));
		ui.style(node).set(P::Top, y / z);
	}

	/// The hunks against the git base (for the host's status or navigation).
	pub fn hunks(&self) -> &[git::Hunk] {
		self.git.changes.hunks()
	}

	/// The git changes (baseline, hunks, changed lines).
	pub const fn changes(&self) -> &git::Changes {
		&self.git.changes
	}

	/// Opens the peek of the hunk at document line `line`: the base's old
	/// lines under it, with "Stage" when the host stages and "Revert
	/// change". Input outside it closes it
	/// ([`stencil_ui::Document::set_layer_light_dismiss`]).
	pub fn open_peek(&mut self, ui: &mut stencil_ui::Document, doc: &Document, line: usize) {
		self.close_peek(ui);
		let (Some(base), Some(hunk)) =
			(self.git.changes.base(), git::at(self.git.changes.hunks(), line).cloned())
		else {
			return;
		};
		let root = self.nodes.root;
		let key = (hunk.new.start, hunk.old.start);
		let can_stage = self.git.changes.can_stage();
		let kind = match hunk.kind {
			git::Kind::Added => stencil_i18n::tr!("changes.added"),
			git::Kind::Modified => stencil_i18n::tr!("changes.modified"),
			git::Kind::Deleted => stencil_i18n::tr!("changes.deleted"),
		};
		let (mut lines, mut kind_el, mut revert, mut close) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let peek_root = ui.create(Tag::Div);
		ui.append(root, peek_root);
		ui!(patch ui, peek_root =>
			<div class="ed-peek" role="dialog" aria-label={stencil_i18n::tr!("changes.change")}>
				<div ref={&mut lines} class="ed-peek-lines"/>
				<div class="ed-peek-bar">
					<span ref={&mut kind_el} class="ed-peek-kind"/>
					<span class="sp"/>
					if can_stage {
						<button class="ed-hb" title={stencil_i18n::tr!("changes.stage_title")}
							on:click={move |ui, _| input::stage_key(ui, root, key)}>{stencil_i18n::tr!("changes.stage")}</button>
					}
					<button ref={&mut revert} class="ed-hb" title={stencil_i18n::tr!("changes.revert_change")}/>
					<button ref={&mut close} class="ed-fb" title={stencil_i18n::tr!("find.close_title")} aria-label={stencil_i18n::tr!("find.close")}/>
				</div>
			</div>
		);
		ui.append_text(kind_el, &kind);
		ui.append_text(revert, &stencil_i18n::tr!("changes.revert_change"));
		IconHandle::mount(Icon::X, ui, close);
		ui.on_event(peek_root, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(revert, EventKind::Click, move |ui, _| input::revert(ui, root));
		ui.on_event(close, EventKind::Click, move |ui, _| {
			host::run_view(ui, root, |ui, view, _| view.close_peek(ui));
		});
		const MAX_LINES: usize = 200;
		if hunk.old.is_empty() {
			let el = ui.create(Tag::Div);
			ui.add_class(el, "ed-peek-l");
			ui.add_class(el, "none");
			ui.append_text(el, &stencil_i18n::tr!("changes.empty"));
			ui.append(lines, el);
		}
		for line in hunk.old.clone().take(MAX_LINES) {
			let text = base.line(line);
			let text: &str = &text;
			let el = ui.create(Tag::Div);
			ui.add_class(el, "ed-peek-l");
			ui.append_text(el, text);
			ui.append(lines, el);
		}
		self.git.peek = Some((hunk, peek_root));
		self.place_peek(ui, doc);
		ui.show_top_layer(peek_root, LayerTier::Popover, InputTrap::None);
		ui.set_layer_light_dismiss(peek_root, None);
		ui.on_event(peek_root, EventKind::Dismiss, move |ui, ev| {
			if ev.target == peek_root {
				ev.prevent();
				host::run_view(ui, root, |ui, view, _| view.close_peek(ui));
			}
		});
	}

	/// Closes the hunk peek.
	pub fn close_peek(&mut self, ui: &mut stencil_ui::Document) {
		if let Some((_, node)) = self.git.peek.take() {
			ui.hide_top_layer(node);
			ui.remove(node);
		}
	}

	/// Keeps the peek under its hunk as the view scrolls.
	pub(crate) fn place_peek(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some((hunk, node)) = &self.git.peek else {
			return;
		};
		let (node, deleted, new) = (*node, hunk.kind == git::Kind::Deleted, hunk.new.clone());
		let line = new.end.max(new.start + 1).min(doc.text.len_lines()) - 1;
		let below = if deleted { new.start } else { line };
		let at = doc
			.text
			.line_range(below.min(doc.text.len_lines() - 1))
			.start;
		let root = ui.rect(self.nodes.root).raw();
		let y = self
			.row_viewport(ui, doc, at)
			.map_or(-10_000.0, |(top, bottom)| {
				let edge = if deleted { top } else { bottom };
				edge - root.y
			});
		let z = ui.current_zoom(node);
		ui.style(node).set(P::Top, y / z);
	}

	/// Reverts the peeked hunk to the base's lines (one undoable edit);
	/// returns the transaction for the host.
	pub fn revert_hunk(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
	) -> Option<Transaction> {
		let (hunk, _) = self.git.peek.clone()?;
		let changes = self.git.changes.revert(&doc.text, &hunk)?;
		let after = self.sels.mapped(&changes);
		let tx = Transaction {
			changes,
			before: self.sels.clone(),
			after,
			kind: EditKind::Replace,
			at_ms: ui.now,
		};
		self.close_peek(ui);
		self.apply(ui, doc, &tx);
		Some(tx)
	}

	/// Starts or finishes the git diff: debounced after edits, on a worker,
	/// Full tier only. True when new hunks landed.
	pub(crate) fn pull_git(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		now: f64,
	) -> bool {
		let pull = self.git.changes.pull(doc, now);
		if let Some(at) = pull.wake_at {
			ui.wake_at(at);
		}
		if pull.landed {
			self.rail.marks_key = None;
			self.sync_phantoms(true);
		}
		pull.landed
	}
}
