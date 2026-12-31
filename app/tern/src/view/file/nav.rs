//! Workspace-wide global navigation jump history (`⌃-` back, `⌃⇧-` forward,
//! and Vim `⌃O` / `⌃I`).
//!
//! Records jumps across files and line locations on file opens, Go to Line,
//! Search match opens, Symbol jumps, and large Vim motions (`gg`, `G`, `/`,
//! `%`, marks). Byte offsets are remapped through [`ChangeSet`] edits and
//! adjacent entries within the same region collapse so micro-jumps never spam
//! the stack.

use stencil_textbuf::{Bias, ChangeSet, Rope};

use super::*;
use crate::session::file::line_mode;

/// Maximum number of entries kept in the global jump stack.
const MAX_JUMPS: usize = 128;

/// Line distance within the same file under which adjacent jump entries
/// collapse.
const COLLAPSE_LINES: u32 = 5;

/// One recorded location in the global jump stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpSpot {
	/// File containing the location.
	pub file:   FileRef,
	/// Byte offset in the file's text (remapped through edits).
	pub offset: usize,
	/// Cached 0-based line (fallback when the file is currently closed).
	pub line:   u32,
	/// Cached 0-based byte column (fallback when the file is currently closed).
	pub col:    u32,
	/// The view showed lines. Going back to a picture or a diagram names none,
	/// which would open its source ([`line_mode`]).
	pub lines:  bool,
}

/// Workspace-wide back/forward jump stack.
#[derive(Clone, Debug, Default)]
pub struct JumpHistory {
	/// Chronological entries (`0..entries.len()`).
	entries: Vec<JumpSpot>,
	/// Cursor index in `0..=entries.len()`.
	/// `cursor == entries.len()` means we are at the live tip (no forward
	/// stack).
	cursor:  usize,
	/// Guard flag set while executing a back/forward jump so opening/goto does
	/// not re-record.
	jumping: bool,
}

impl JumpHistory {
	/// Records `spot` on the jump stack, truncating any forward history.
	///
	/// Adjacent entries in the same file within [`COLLAPSE_LINES`] lines
	/// collapse into the latest position.
	pub fn record(&mut self, spot: JumpSpot) {
		if self.jumping {
			return;
		}
		if self.cursor < self.entries.len() {
			self.entries.truncate(self.cursor);
		}
		if let Some(last) = self.entries.last_mut()
			&& last.file == spot.file
			&& last.line.abs_diff(spot.line) <= COLLAPSE_LINES
		{
			*last = spot;
			self.cursor = self.entries.len();
			return;
		}
		self.entries.push(spot);
		if self.entries.len() > MAX_JUMPS {
			let drop_n = self.entries.len() - MAX_JUMPS;
			self.entries.drain(0..drop_n);
		}
		self.cursor = self.entries.len();
	}

	/// Whether stepping backward is possible.
	#[must_use]
	pub const fn can_back(&self) -> bool {
		self.cursor > 0
	}

	/// Whether stepping forward is possible.
	#[must_use]
	pub const fn can_forward(&self) -> bool {
		self.cursor + 1 < self.entries.len()
	}

	/// Steps backward from `current`, returning the destination [`JumpSpot`].
	///
	/// If at the live tip (`cursor == entries.len()`), saves `current` as the
	/// forward anchor so [`Self::forward`] returns to it cleanly.
	pub fn back(&mut self, current: Option<JumpSpot>) -> Option<JumpSpot> {
		if self.entries.is_empty() || self.cursor == 0 {
			return None;
		}
		if self.cursor == self.entries.len()
			&& let Some(cur) = current
		{
			let same_as_last = self.entries.last().is_some_and(|last| {
				last.file == cur.file && last.line.abs_diff(cur.line) <= COLLAPSE_LINES
			});
			if !same_as_last {
				self.entries.push(cur);
				// `cursor` now points at the pushed current entry (index `len -
				// 1`).
			} else if self.cursor >= 2 {
				self.cursor -= 1;
			} else {
				return None;
			}
		}
		if self.cursor == 0 {
			return None;
		}
		self.cursor -= 1;
		self.entries.get(self.cursor).cloned()
	}

	/// Steps forward in the jump stack, returning the destination [`JumpSpot`].
	pub fn forward(&mut self) -> Option<JumpSpot> {
		if self.cursor + 1 >= self.entries.len() {
			return None;
		}
		self.cursor += 1;
		self.entries.get(self.cursor).cloned()
	}

	/// Moves to the nearest entry in `file` that way, as stepping there from
	/// `current` would; stays put without one.
	pub fn seek(&mut self, mut current: Option<JumpSpot>, forward: bool, file: &FileRef) {
		let mut to = self.clone();
		while let Some(spot) = if forward {
			to.forward()
		} else {
			to.back(current.take())
		} {
			if spot.file == *file {
				*self = to;
				return;
			}
		}
	}

	/// Remaps every entry belonging to `file` through `changes` and refreshes
	/// its `line`/`col`.
	pub fn remap(&mut self, file: &FileRef, changes: &ChangeSet, text: &Rope) {
		if changes.is_empty() {
			return;
		}
		for spot in &mut self.entries {
			if &spot.file == file {
				let mut mapper = changes.mapper();
				let mapped = mapper.map(spot.offset, Bias::Before).min(text.len());
				spot.offset = text.floor_char(mapped);
				let pt = text.byte_to_point(spot.offset);
				spot.line = pt.line;
				spot.col = pt.col;
			}
		}
	}

	/// Updates stored paths when `from` is renamed or moved to `to` (file or
	/// directory).
	pub fn follow_rename(&mut self, from: &FileRef, to: &FileRef) {
		for spot in &mut self.entries {
			if spot.file.host != from.host {
				continue;
			}
			if spot.file.path == from.path {
				spot.file = to.clone();
			} else if let Ok(rest) = spot.file.path.strip_prefix(&from.path) {
				spot.file = FileRef { host: to.host, path: to.path.join(rest) };
			}
		}
	}

	/// Current entries (for tests and inspection).
	#[cfg(test)]
	pub fn entries(&self) -> &[JumpSpot] {
		&self.entries
	}
}

/// Captures the currently focused file block's location as a [`JumpSpot`].
pub(super) fn current_spot(app: &Tern) -> Option<JumpSpot> {
	let id = focused(app)?;
	spot_of(app, id, None)
}

/// Captures block `id`'s location (at `override_offset` if given, else primary
/// caret).
pub(super) fn spot_of(app: &Tern, id: u64, override_offset: Option<usize>) -> Option<JumpSpot> {
	let block = app.session.pane(id).and_then(Pane::file)?;
	let file = block.file.clone();
	let lines = line_mode(block.kind, &file.path, block.mode, 1.into()) == block.mode;
	let doc = app.files.doc_of_block(id).and_then(|d| d.text.as_ref());
	let offset = override_offset.or_else(|| {
		code_handle(app, id)
			.and_then(|c| c.view(&app.ui))
			.map(|c| c.selections().primary().head)
	});
	match (doc, offset) {
		(Some(text), Some(at)) => {
			let text = text.borrow();
			let at = text.text.floor_char(at.min(text.text.len()));
			let pt = text.text.byte_to_point(at);
			Some(JumpSpot { file, offset: at, line: pt.line, col: pt.col, lines })
		},
		_ => Some(JumpSpot { file, offset: offset.unwrap_or(0), line: 0, col: 0, lines }),
	}
}

/// Records the currently focused file block's location before a jump or file
/// open.
pub fn record_current(app: &mut Tern) {
	if let Some(spot) = current_spot(app) {
		app.files.jumps.record(spot);
	}
}

/// Records byte `offset` in block `id` into the global jump list.
pub fn record_offset(app: &mut Tern, id: u64, offset: usize) {
	if let Some(spot) = spot_of(app, id, Some(offset)) {
		app.files.jumps.record(spot);
	}
}

/// Remaps jump list offsets for document `doc_id` after edits.
pub fn remap_doc(app: &mut Tern, doc_id: u64, changes: &ChangeSet) {
	let Some((file, text)) = app
		.files
		.doc(doc_id)
		.and_then(|d| Some((d.file.clone(), d.text.clone()?)))
	else {
		return;
	};
	let text = text.borrow();
	app.files.jumps.remap(&file, changes, &text.text);
}

/// Steps backward (`forward == false`: `⌃-` / Vim `⌃O`) or forward (`⌃⇧-` / Vim
/// `⌃I`) in the workspace-wide jump history, and past its end in the focused
/// block's own (its toolbar's ‹ ›). Returns `true` if navigation occurred.
pub fn step(app: &mut Tern, forward: bool) -> bool {
	let cur = current_spot(app);
	let target = if forward {
		app.files.jumps.forward()
	} else {
		app.files.jumps.back(cur)
	};
	let block = focused(app);
	let Some(spot) = target else {
		return block.is_some_and(|id| super::editor_host::history(app, id, forward));
	};
	app.files.jumps.jumping = true;
	// A jump to the file ‹ or › would show takes that step, so the buttons
	// go on from there. Opening it would count as a new file: Back would
	// return to the file just left and Forward would have nowhere to go.
	if let Some(id) = block
		&& app
			.session
			.pane(id)
			.and_then(Pane::file)
			.is_some_and(|b| b.neighbor(forward) == Some(&spot.file))
		&& app.session.blocks_showing(&spot.file).is_empty()
	{
		app.session.file_history(id, forward);
	}
	let opened_id = open(app, Open {
		file: spot.file.clone(),
		line: spot.lines.then(|| (spot.line + 1).into()),
		col:  Some(spot.col + 1),
		how:  Where::Default,
	});
	if let Some(id) = opened_id {
		// If the document is already loaded, place the caret at the exact
		// remapped byte offset.
		let doc = app
			.files
			.doc_of(&spot.file)
			.filter(|d| d.load == Load::Ready)
			.and_then(|d| d.text.clone());
		if let (Some(code), Some(doc)) = (code_handle(app, id), doc) {
			let doc = doc.borrow();
			let at = doc.text.floor_char(spot.offset.min(doc.text.len()));
			let line = doc.text.byte_to_line(at);
			let col = doc.text.byte_to_point(at).col;
			code.with_view(&mut app.ui, |ui, code| code.goto(ui, &doc, line + 1, Some(col + 1)));
			drop(doc);
			super::code_host::selection_changed(app, id);
		}
	}
	app.files.jumps.jumping = false;
	opened_id.is_some()
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;

	fn spot(path: &str, offset: usize, line: u32, col: u32) -> JumpSpot {
		JumpSpot { file: FileRef::local(PathBuf::from(path)), offset, line, col, lines: true }
	}

	#[test]
	fn jump_list_back_forward_and_truncation() {
		let mut h = JumpHistory::default();
		h.record(spot("/a.rs", 0, 0, 0));
		h.record(spot("/a.rs", 200, 20, 4));
		h.record(spot("/b.rs", 50, 5, 2));

		// Back from current spot at /c.rs line 10 saves /c.rs and returns /b.rs.
		let b1 = h.back(Some(spot("/c.rs", 100, 10, 0))).expect("back 1");
		assert_eq!(b1.file.path, PathBuf::from("/b.rs"));
		let b2 = h.back(None).expect("back 2");
		assert_eq!(b2.line, 20);
		let b3 = h.back(None).expect("back 3");
		assert_eq!(b3.line, 0);
		assert!(h.back(None).is_none());

		// Forward steps back up to /c.rs.
		assert_eq!(h.forward().unwrap().line, 20);
		assert_eq!(h.forward().unwrap().file.path, PathBuf::from("/b.rs"));
		assert_eq!(h.forward().unwrap().file.path, PathBuf::from("/c.rs"));
		assert!(h.forward().is_none());

		// Stepping back and recording a new jump truncates forward entries.
		h.back(None);
		h.record(spot("/d.rs", 10, 1, 0));
		assert!(h.forward().is_none());
		assert_eq!(h.entries().last().unwrap().file.path, PathBuf::from("/d.rs"));
	}

	#[test]
	fn keys_and_toolbar_buttons_walk_the_same_files() {
		use crate::{session::Session, settings::Settings, view::file::editor_host::history};

		let dir = tempfile::tempdir().unwrap();
		let files = ["1.rs", "2.rs", "3.rs"].map(|name| FileRef::local(dir.path().join(name)));
		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_path_buf(), true));
		let mut id = 0;
		for file in &files {
			id = open(&mut app, Open::new(file.clone(), Where::Default)).unwrap();
		}
		let at = |app: &Tern| {
			let block = app.session.pane(id).and_then(Pane::file).unwrap();
			let n = files.iter().position(|f| *f == block.file).unwrap() + 1;
			(n, block.back.len(), block.forward.len())
		};
		assert_eq!(at(&app), (3, 2, 0));
		// The keys light the buttons as the buttons do.
		assert!(step(&mut app, false));
		assert_eq!(at(&app), (2, 1, 1));
		assert!(history(&mut app, id, true));
		assert_eq!(at(&app), (3, 2, 0));
		// The keys take over from the buttons.
		assert!(history(&mut app, id, false) && history(&mut app, id, false));
		assert_eq!(at(&app), (1, 0, 2));
		for file in [2, 3] {
			assert!(step(&mut app, true));
			assert_eq!(at(&app).0, file);
		}
		assert_eq!(at(&app), (3, 2, 0));
		assert_eq!(app.session.blocks_showing(&files[2]), [id], "all in one block");
	}

	#[test]
	fn adjacent_same_region_entries_collapse() {
		let mut h = JumpHistory::default();
		h.record(spot("/a.rs", 10, 10, 0));
		h.record(spot("/a.rs", 25, 12, 3)); // within COLLAPSE_LINES (5) -> collapses!
		assert_eq!(h.entries().len(), 1);
		assert_eq!(h.entries()[0].line, 12);

		h.record(spot("/a.rs", 300, 40, 0)); // far jump -> pushes new entry
		assert_eq!(h.entries().len(), 2);
	}

	#[test]
	fn offsets_remap_through_edits_and_follow_renames() {
		let mut rope = Rope::from("line 0\nline 1\nline 2\nline 3\n");
		let file = FileRef::local(PathBuf::from("/src/lib.rs"));
		let mut h = JumpHistory::default();
		// Record at start of "line 2" (offset 14, line 2, col 0).
		h.record(JumpSpot { file: file.clone(), offset: 14, line: 2, col: 0, lines: true });

		// Insert two lines before offset 14.
		let cs = ChangeSet::insert(rope.len(), 0, "added 1\nadded 2\n");
		rope.apply(&cs);
		h.remap(&file, &cs, &rope);

		assert_eq!(h.entries()[0].offset, 14 + 16);
		assert_eq!(h.entries()[0].line, 4);
		assert_eq!(h.entries()[0].col, 0);

		// Follow directory rename.
		let from = FileRef::local(PathBuf::from("/src"));
		let to = FileRef::local(PathBuf::from("/crates/app/src"));
		h.follow_rename(&from, &to);
		assert_eq!(h.entries()[0].file.path, PathBuf::from("/crates/app/src/lib.rs"));
	}
}
