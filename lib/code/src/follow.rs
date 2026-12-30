//! Following the document through its change log: carets, the display
//! map, the anchor and the frame's rows map through each change.

use std::{ops::Range, sync::Arc};

use stencil_highlight::Lines;
use stencil_textbuf::{Rope, Selection, encoding::Indent};

use crate::{
	CodeView, Document, Layout, RangeLines,
	document::{Change, Since, Splice},
};

impl CodeView {
	/// Follows document changes and lays out only when the view's inputs
	/// changed.
	pub fn show(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		// Indentation can be detected after loading without changing the text
		// version.
		let unit = match doc.meta.indent {
			Indent::Tabs => self.text.map.tab(),
			Indent::Spaces(n) => u32::from(n.max(1)),
		};
		if self.rows.seen != Some(doc.version)
			|| self.rows.stale
			|| self.rows.frame.borrow().unit != unit
		{
			self.layout(ui, doc);
		}
	}

	/// [`Self::follow`]s `doc` when it changed since the version shown. A
	/// host can change a shared document before this view's next tick (a
	/// remote edit, another block's typing): the view's carets, rows and
	/// anchor are offsets into the version shown until it follows, so every
	/// method that reads them against the text or sets ones the caller
	/// computed on the current text catches up first.
	pub(crate) fn catch_up(&mut self, doc: &Document) {
		if self.rows.seen != Some(doc.version) {
			self.follow(doc);
		}
	}

	/// Replays the document's changes since the version shown.
	pub(crate) fn follow(&mut self, doc: &Document) {
		if self.rows.seen != Some(doc.version) {
			// A jump targets a byte in the old text. Wheel travel, unlike a
			// jump, follows the mapped anchor until a caret reveal takes over.
			self.scroll.glide.clear();
			// Read-side catch-up may consume the version before show or tick
			// rebuilds the rows.
			self.rows.stale = true;
		}
		let Some(seen) = self.rows.seen else {
			self.reset(doc);
			self.sync_phantoms(false);
			return;
		};
		match doc.since(seen) {
			Since::Current => {},
			Since::Changes(changes) => {
				for (_, change) in changes {
					match change {
						Change::Edit(cs, splices) => {
							self.sels.map(cs);
							self.search.find.map_scope(cs);
							self.vim.state.on_changes(cs);
							self.diags.map(cs);
							self.inlays.map(cs);
							self.semantic.map(cs);
							self.atoms.map(cs);
							self
								.blame
								.apply_splices(splices, crate::blame::now_unix_secs());
							self.splice(splices);
							self.edit_inline_tracker(doc, splices);
						},
						Change::Append { at, len, splice } => {
							self.atoms.appended(*at..*at + *len);
							self
								.blame
								.apply_splices(std::slice::from_ref(splice), crate::blame::now_unix_secs());
							self.splice(std::slice::from_ref(splice));
						},
						Change::Reset => {
							self.search.find.drop_scope();
							self.diags.list.clear();
							self.inlays.clear();
							self.semantic.clear();
							self.blame.clear();
							self.atoms.rescan(doc.text.len());
							self.reset(doc);
						},
					}
				}
				self.sels.clamp(&doc.text);
			},
			Since::Lost => {
				self.search.find.drop_scope();
				self.diags.list.clear();
				self.inlays.clear();
				self.semantic.clear();
				self.blame.clear();
				self.atoms.rescan(doc.text.len());
				self.reset(doc);
			},
		}
		// Labels edited away or typed in, and carets a new one closed around.
		self.atoms.settle(&doc.text);
		self.snap_selections(None);
		// Stale ghost text from an earlier document version clears automatically.
		if self
			.ghost
			.active
			.as_ref()
			.is_some_and(|g| g.version != doc.version)
		{
			self.ghost.active = None;
			self.invalidate_ghost_rows_all();
		}
		// Hunks below an edit follow it until the next diff lands, and so do
		// their phantom rows.
		self.git.changes.follow(doc);
		self.text.map.drop_blank_folds(&doc.text);
		self.sync_phantoms(false);
		self.rebase_wheel();
		self.rows.seen = Some(doc.version);
	}

	/// Tells an inline view's own highlighter which of its lines `splices`
	/// replaced, and lexes short edited lines at once.
	fn edit_inline_tracker(&mut self, doc: &Document, splices: &[Splice]) {
		let lines = self.text.map.lines();
		if self.layout != Layout::Inline {
			return;
		}
		let Some(tracker) = self.highlight.tracker.as_mut() else {
			return;
		};
		let snapshot: Arc<dyn Lines> =
			Arc::new(RangeLines { text: doc.text.snapshot(), lines: lines.clone() });
		for s in splices {
			if s.at < lines.start || s.at >= lines.end {
				continue;
			}
			let at = s.at - lines.start;
			let inserted = s.inserted.min(lines.end - s.at);
			tracker.edit(Arc::clone(&snapshot), at, s.removed, inserted);
			for line in s.at..s.at + inserted {
				let range = doc.text.line_range(line);
				if range.len() <= 1_000 {
					tracker.lex_now(line - lines.start, &doc.text.text(range));
				}
			}
		}
	}

	/// Clamps the carets into `range` of `text`, each on a character
	/// boundary: a view reused for another body, or starting over on new
	/// text, has carets that no edit maps there.
	pub(crate) fn clamp_sels(&mut self, text: &Rope, range: Range<usize>) {
		self.sels.transform(|s| Selection {
			anchor: text.floor_char(s.anchor.clamp(range.start, range.end)),
			head:   text.floor_char(s.head.clamp(range.start, range.end)),
			goal:   s.goal,
		});
	}

	/// Starts over on `doc`: the map, rows and clamped carets.
	fn reset(&mut self, doc: &Document) {
		self.drop_travel();
		let lines = if self.layout == Layout::Block {
			0..doc.text.len_lines()
		} else {
			self.text.map.lines()
		};
		self.text.map.reset(lines);
		self.clamp_sels(&doc.text, 0..doc.text.len());
		self.scroll.anchor.line = self.scroll.anchor.line.min(doc.text.len_lines() - 1);
		self.scroll.anchor.sub = 0;
		self.work.measuring = None;
		self.rows.stale = true;
		self.rows.seen = Some(doc.version);
		for row in &mut self.rows.frame.borrow_mut().rows {
			row.line = usize::MAX;
		}
	}

	/// An edit's lines changed (`splices` in order, each in the lines the
	/// ones before left): the map splices them all at once, the anchor stays
	/// on its line (or the first line of what replaced it), rows below
	/// shift, rows inside re-mark.
	fn splice(&mut self, splices: &[Splice]) {
		self.text.map.splice_all(splices);
		let mut frame = self.rows.frame.borrow_mut();
		for s in splices {
			let a = &mut self.scroll.anchor;
			if a.line >= s.at + s.removed {
				a.line = a.line + s.inserted - s.removed;
			} else if a.line >= s.at {
				a.line = a.line.min((s.at + s.inserted).saturating_sub(1));
				a.sub = 0;
			}
			for row in &mut frame.rows {
				if row.line == usize::MAX {
					// Already invalidated by an earlier splice.
				} else if row.line >= s.at + s.removed {
					row.line = row.line + s.inserted - s.removed;
				} else if row.line >= s.at {
					row.line = usize::MAX;
				}
			}
		}
	}
}
