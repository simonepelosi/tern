//! The view's frame tick and the work it drives: the box and cell
//! measurement, background wrap measurement, the primary selection's
//! settle.

use std::ops::Range;

use smallvec::SmallVec;
use stencil_kit::rail;
use stencil_ui::{
	css::{Length, Property as P},
	gfx,
};

use crate::{
	CodeAction, CodeView, Document, Layout, Measure, Metrics, PRIMARY_MS, SETTLE_MS, edit, within,
	work,
};

impl CodeView {
	/// A frame: follows box-size changes (re-wrapping once the size holds),
	/// measures the cell, pulls highlighting and background measurement,
	/// blinks the caret, fades the scrollbar and refreshes the accessibility
	/// text. `window`: the window has key focus. True while frames are
	/// needed.
	pub fn tick(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		now: f64,
		window: bool,
	) -> bool {
		let _span = tracing::trace_span!("code_tick").entered();
		if !self.work.waker_set {
			self.work.waker = doc.waker().clone();
			self.work.waker_set = true;
			self.restart_tracker(doc);
		}
		self.carets.window = window;
		let mut dropped = false;
		if !window && self.has_ghost() {
			self.drop_ghost_quiet();
			dropped = true;
		}
		let mut relayout = self.fit(ui, doc, now);
		relayout |= dropped;
		let changed = self.rows.seen != Some(doc.version);
		if changed {
			self.follow(doc);
		}
		relayout |= changed;
		// PiP: glance hides the gutter; a morph defers work that repaints.
		let glance = within(ui, self.nodes.root, "pip-glance");
		let moving = within(ui, self.nodes.root, "pip-moving");
		if glance != self.text.glance {
			self.text.glance = glance;
			relayout = true;
		}
		if moving != self.work.moving {
			self.work.moving = moving;
			if let Some((t, _)) = self.tracker_mut(doc) {
				t.pause(moving);
			}
		}
		relayout |= self.pull_highlight(doc);
		relayout |= doc.ast_pull();
		relayout |= self.pull_measure(doc);
		relayout |= self.pull_git(ui, doc, now);
		if !moving {
			self.schedule_measure(doc);
		}
		if self.layout == Layout::Inline && !relayout && !self.rows.stale && self.band_moved(ui) {
			relayout = true;
		}
		let focused = window && self.focused(ui);
		if focused != self.carets.focused {
			self.carets.focused = focused;
			self.carets.epoch = now;
			relayout = true;
			// A finger's keyboard is up: the key strip shows.
			ui.toggle_class(self.nodes.root, "typing", self.input.touch && focused);
		}
		let measured = self.font.metrics.is_some();
		// A place asked before the first layout lands first; a reveal asked
		// after it (a key typed meanwhile) then keeps the caret in view.
		let due = self.scroll.reveal_due;
		let place = self.scroll.place_due.filter(|_| measured);
		if let Some((at, y)) = place {
			self.place(ui, doc, at, y);
			self.scroll.reveal_due = due;
		}
		let reveal = due.filter(|_| measured && self.boxed());
		if let Some(center) = reveal {
			let head = self.sels.primary().head;
			self.reveal(ui, doc, head, center);
		} else if place.is_none() && (relayout || self.rows.stale) {
			self.layout(ui, doc);
		}
		if place.is_some() || reveal.is_some() {
			// The caret is laid out only now: the host's facts (`Ln 212,
			// Col 9`) follow.
			let root = self.nodes.root;
			ui.after_for(root, 0.0, move |doc| {
				doc.emit(root, CodeAction::SelectionSynced);
			});
		}
		self.step_wheel(ui, doc, now);
		self.step_glide(ui, doc, now);
		self.step_flick(ui, doc, now);
		self.want_highlight(doc);
		self.blink(ui, now);
		self.step_caret(ui, now);
		if self.rail.until > 0.0 && now >= self.rail.until && !rail::held(ui, self.nodes.bar) {
			self.rail.until = 0.0;
			ui.remove_class(self.nodes.bar, "on");
		}
		if self.rail.until > now {
			ui.wake_at(self.rail.until);
		}
		if self.work.a11y_due > 0.0 && now >= self.work.a11y_due {
			self.work.a11y_due = 0.0;
			self.publish_text(ui, doc);
		} else if self.work.a11y_due > now {
			ui.wake_at(self.work.a11y_due);
		}
		self.settle_primary(ui, doc, now);
		let faded = self.search.find.tick(ui, now);
		if self.search.find.pull() || faded {
			self.sync_marks(ui, doc);
			if faded {
				self.layout(ui, doc);
			}
		}
		self.step_occur(ui, doc, now);
		self.report_caret(ui);
		work::drive(ui);
		false
	}

	/// Makes a focused view's selected text the primary selection
	/// ([`edit::primary`]) once its selections settle, [`PRIMARY_MS`] after
	/// their last change from any path (keys, pointer, find, edits): a held
	/// ⇧-arrow over a huge selection copies nothing until it stops, then at
	/// most [`limits::PRIMARY_BYTES`](crate::limits::PRIMARY_BYTES). Carets
	/// leave the primary selection as it was.
	fn settle_primary(&mut self, ui: &mut stencil_ui::Document, doc: &Document, now: f64) {
		if self.sels != self.work.primary_seen {
			self.work.primary_seen.clone_from(&self.sels);
			self.work.primary_due = now + PRIMARY_MS;
		}
		if self.work.primary_due > now {
			ui.wake_at(self.work.primary_due);
		} else if self.work.primary_due > 0.0 {
			self.work.primary_due = 0.0;
			if self.focused(ui)
				&& let Some(text) = edit::primary(&doc.text, &self.sels)
			{
				ui.set_primary_selection(text);
			}
		}
	}

	/// Starts measuring unmeasured lines on a worker (viewport outward:
	/// below the viewport first, then above).
	pub(crate) fn schedule_measure(&mut self, doc: &Document) {
		if !self.text.map.wraps() || self.text.pending.is_some() {
			return;
		}
		if self.work.measuring.is_some() && self.work.measured_at == doc.version {
			return;
		}
		let lines = self.text.map.lines();
		let from = self.scroll.anchor.line.max(lines.start);
		let next = self
			.text
			.map
			.next_unmeasured(from, lines.end)
			.or_else(|| self.text.map.next_unmeasured(lines.start, from));
		let Some(next) = next else {
			self.work.measuring = None;
			return;
		};
		let waker = self.work.waker.clone();
		let end = if next >= from { lines.end } else { from };
		let task = Measure {
			text: doc.text.snapshot(),
			lines: next..end,
			next,
			width: self.text.map.width(),
			tab: self.text.map.tab(),
			indent: self.text.map.wrap_indent(),
			mode: self.text.map.mode(),
		};
		self.work.measuring = Some(work::spawn(task, waker));
		self.work.measured_at = doc.version;
	}

	/// The document lines the frame's rows hold (in visual order, so by
	/// line).
	pub(crate) fn shown_lines(&self) -> Range<usize> {
		let frame = self.rows.frame.borrow();
		let mut lines = frame
			.rows
			.iter()
			.map(|r| r.line)
			.filter(|&l| l != usize::MAX);
		let first = lines.next();
		first.map_or_default(|a| a..lines.next_back().unwrap_or(a) + 1)
	}

	/// Lines `lines` break into rows elsewhere now: their rows in the frame
	/// fill again (a reused row would keep the old breaks: its text, first
	/// column and indent).
	pub(crate) fn unfill(&self, lines: &[usize]) {
		if lines.is_empty() {
			return;
		}
		for row in &mut self.rows.frame.borrow_mut().rows {
			if row.ghost.is_none() && lines.contains(&row.line) {
				row.line = usize::MAX;
			}
		}
	}

	/// Applies finished background measurements; true when rows changed.
	/// The frame's rows of a line whose rows moved fill again: they were cut
	/// where its rows broke before (stand-ins, or a guessed count).
	pub(crate) fn pull_measure(&mut self, doc: &Document) -> bool {
		if self.work.measuring.is_none() && self.work.long_rows.is_empty() {
			return false;
		}
		let mut changed = false;
		let shown = self.shown_lines();
		let mut reshaped: SmallVec<[usize; 4]> = SmallVec::new();
		if let Some(handle) = &self.work.measuring {
			// Results for an older version are dropped (lines moved).
			let current = self.work.measured_at == doc.version;
			let map = &mut self.text.map;
			let done = handle.drain(|(first, counts)| {
				if !current {
					return;
				}
				for (i, n) in counts.iter().enumerate() {
					let line = first + i;
					if map.needs_measure(line) && map.set_count(line, *n) != 0 {
						changed = true;
						if shown.contains(&line) {
							reshaped.push(line);
						}
					}
				}
			});
			if done || !current {
				self.work.measuring = None;
			}
		}
		// Row starts for an older version are dropped (the line changed or
		// moved); dropping the handle cancels the task.
		self.work.long_rows.retain(|run| run.version == doc.version);
		let mut i = 0;
		while i < self.work.long_rows.len() {
			let map = &mut self.text.map;
			let done = self.work.long_rows[i].handle.drain(|(line, starts)| {
				// New row starts reshape the line even when its count held.
				if map.set_rows(line, starts) {
					changed = true;
					if shown.contains(&line) {
						reshaped.push(line);
					}
				}
			});
			if done {
				self.work.long_rows.swap_remove(i);
			} else {
				i += 1;
			}
		}
		self.unfill(&reshaped);
		if changed {
			self.drop_travel();
			self.rows.stale = true;
		}
		changed
	}

	/// Measures the cell at the editor's font size and computed `font-family`
	/// and follows the box size; true when the layout must be redone.
	///
	/// The painted element's styled zero advance is cached by the document,
	/// including fallback, font features and font registry changes. Read the
	/// last box here; [`Self::follow_box`] follows the frame's new layout.
	fn fit(&mut self, ui: &mut stencil_ui::Document, doc: &Document, now: f64) -> bool {
		let mut changed = false;
		let text = self.nodes.text;
		ui.resolve_pending_styles(text);
		self.font.zoom = ui.node(self.nodes.root).style().computed.zoom();
		let px = f32::from(self.font.size) * self.font.zoom;
		let h = (px * self.font.line_height).round();
		let resized = self.font.metrics.is_none_or(|m| m.font != px || m.h != h);
		if resized {
			// Both are multiplied by the zoom: the row is `h` window px.
			ui.style(self.nodes.root)
				.var("--ed-fs", Length::Px(f32::from(self.font.size)))
				.var("--ed-lh", Length::Px(h / self.font.zoom));
		}
		let Some(w) = ui.terminal_cell_advance(text, px).filter(|&w| w > 0.0) else {
			return false;
		};
		let face = ui.node(text).style().computed.get(P::FontFamily);
		if resized
			|| self.font.face.as_ref() != Some(face)
			|| self.font.metrics.is_some_and(|m| m.w != w)
		{
			self.font.face = Some(face.clone());
			self.font.metrics = Some(Metrics { font: px, w, h });
			{
				let mut frame = self.rows.frame.borrow_mut();
				frame.metrics = self.font.metrics;
				frame.invalidate();
			}
			// A pinch keeps the row under the fingers where it was.
			if let Some((line, sub, y)) = self.font.zoom_anchor.take() {
				let row = self.text.map.row_of(line) + u64::from(sub);
				self.set_offset((row as f64).mul_add(f64::from(h), -f64::from(y)));
			}
			changed = true;
		}
		// A block follows its CSS box; an inline editor sets its own height
		// from the wrapped rows. Reading it back after CSS/zoom rounding
		// would leave the inline editor relaying out on every tick.
		let gfx::Size { w, h } = ui.box_size(self.nodes.text);
		let size = gfx::Vec2::new(
			w,
			if self.layout == Layout::Inline {
				self.text.size[1]
			} else {
				h
			},
		);
		// A block view the last layout gave no box was hidden then (another
		// mode, another tab): it keeps the size it had, and the layout that
		// shows it is followed as it is made.
		let hidden = self.layout == Layout::Block && (w <= 0.0 || h <= 0.0);
		if size != self.text.size && !hidden {
			let wrapping = self.text.map.wraps();
			match self.text.pending {
				_ if !wrapping || self.text.size == gfx::Vec2::ZERO => {
					self.text.size = size;
					self.text.pending = None;
					changed = true;
				},
				// The width the rows wrap at holds (only the height moved, or
				// a new width went back): nothing is left to wait for. Left
				// pending, the box would match the size and never settle it,
				// and measurement would wait on it for good.
				_ if size[0] == self.text.size[0] => {
					self.text.size = size;
					self.text.pending = None;
					changed = true;
				},
				Some((s, since)) if s == size && now - since >= SETTLE_MS && !self.work.moving => {
					self.text.size = size;
					self.text.pending = None;
					changed = true;
				},
				Some((s, _)) if s == size => ui.wake_at(now + SETTLE_MS),
				_ => {
					self.text.pending = Some((size, now));
					// Height changes apply at once; the width waits.
					if size[1] != self.text.size[1] {
						self.text.size[1] = size[1];
						changed = true;
					}
					ui.wake_at(now + SETTLE_MS);
				},
			}
		}
		if changed {
			self.drop_travel();
			self.apply_wrap(doc);
		}
		changed
	}

	/// Follows the box this frame's layout gave the view: re-wraps and
	/// refills the rows before the frame draws them, and asks for a frame
	/// so the tick carries on from there (measurement, highlighting).
	///
	/// A hidden view (no box) keeps what it had, as one that is not ticked
	/// does. A view not ticked yet has nothing to follow with: its first
	/// tick reads this layout. One waiting to reveal a place, or behind on
	/// its text, leaves the box to its next tick, which a frame is asked
	/// for.
	pub(crate) fn follow_box(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let gfx::Size { w, h } = ui.box_size(self.nodes.text);
		if !self.work.waker_set || w <= 0.0 || (self.layout == Layout::Block && h <= 0.0) {
			return;
		}
		let now = ui.now;
		if self.rows.seen != Some(doc.version)
			|| self.scroll.reveal_due.is_some()
			|| self.scroll.place_due.is_some()
		{
			ui.wake_at(now);
			return;
		}
		if self.fit(ui, doc, now) {
			self.layout(ui, doc);
			ui.wake_at(now);
		}
	}

	/// Whether every line's rows are known: unwrapped, or wrapped at a box
	/// size that held with no line left to measure and no long line's rows
	/// on a worker, so a jump or a scroll lands where it would with all of
	/// them measured.
	pub fn measured(&self) -> bool {
		let lines = self.text.map.lines();
		!self.text.map.wraps()
			|| (self.text.pending.is_none()
				&& self.work.measuring.is_none()
				&& self.work.long_rows.is_empty()
				&& self
					.text
					.map
					.next_unmeasured(lines.start, lines.end)
					.is_none())
	}

	/// Whether a new box size waits to hold before wrapping follows it (on
	/// the document clock).
	pub const fn resizing(&self) -> bool {
		self.text.pending.is_some()
	}
}
