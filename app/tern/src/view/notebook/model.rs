//! A notebook block's cells as the view edits them: one [`Cell`] per
//! notebook cell (its text in an editor [`Document`], its outputs as runs
//! append to them, its run state), the selection, and the undo stack of
//! cell operations.
//!
//! Text edits live in each cell's document history; everything that adds,
//! removes, reorders or rewrites whole cells (insert, delete, move, merge,
//! split, type change, paste, clear outputs) is an [`Op`] on the model's
//! own stack, so command mode's Z / ⇧Z undo it. An op replaces a run of
//! cells with snapshots ([`Saved`]) or moves a run; its inverse is the same
//! shape, so undo and redo are one function.

use std::{
	cell::RefCell,
	collections::{BTreeMap, VecDeque},
	ops::{Deref, DerefMut, Range},
	rc::Rc,
	time::Duration,
};

use serde_json::{Map, Value};
use stencil_code::{Document, FileMeta, Kind};
use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_notebook::{Cell as NbCell, CellKind, MimeBundle, Notebook, outputs::Outputs};
use stencil_textbuf::{Rope, encoding};

/// Most cell operations kept for undo.
const UNDO_DEPTH: usize = 200;

/// Where a cell's run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
	/// Not queued.
	Idle,
	/// Waiting for the kernel (or for the cells before it).
	Queued,
	/// Running since the instant the kernel started it.
	Running(web_time::Instant),
}

/// Counts cells made from snapshots, so views tell a rebuilt cell (a new
/// document) from the one they mounted.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Folds `x` into the digest `acc` (a cache's stamp of cells' contents).
pub const fn mix(acc: u64, x: u64) -> u64 {
	(acc.rotate_left(5) ^ x).wrapping_mul(0x517c_c1b7_2722_0a95)
}

/// Hands out [`Cells::rev`] values, unique across every model.
static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The cells in order, with a key index and a revision that change only
/// through [`Model`] (insert, remove, move, rebuild); a slice view lets the
/// rest of the view read and edit a cell's contents, never the list.
#[derive(Default)]
pub struct Cells {
	/// The cells.
	list: Vec<Cell>,
	/// Each cell's position, by key.
	at:   HashMap<u32, usize>,
	/// Changes whenever the set, order or build of the cells does.
	rev:  u64,
}

impl Cells {
	/// Rebuilds the key index and takes a new revision after the list
	/// changed.
	fn reindex(&mut self) {
		self.at.clear();
		self
			.at
			.extend(self.list.iter().enumerate().map(|(i, c)| (c.key, i)));
		self.rev = REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
	}

	/// The revision of the list's structure: equal revisions mean the same
	/// cells (keys and builds) in the same order.
	pub const fn rev(&self) -> u64 {
		self.rev
	}

	/// The index of the cell keyed `key`.
	pub fn position(&self, key: u32) -> Option<usize> {
		self.at.get(&key).copied()
	}
}

impl Deref for Cells {
	type Target = [Cell];

	fn deref(&self) -> &[Cell] {
		&self.list
	}
}

impl DerefMut for Cells {
	fn deref_mut(&mut self) -> &mut [Cell] {
		&mut self.list
	}
}

impl<'a> IntoIterator for &'a Cells {
	type IntoIter = std::slice::Iter<'a, Cell>;
	type Item = &'a Cell;

	fn into_iter(self) -> Self::IntoIter {
		self.list.iter()
	}
}

impl<'a> IntoIterator for &'a mut Cells {
	type IntoIter = std::slice::IterMut<'a, Cell>;
	type Item = &'a mut Cell;

	fn into_iter(self) -> Self::IntoIter {
		self.list.iter_mut()
	}
}

/// One cell.
pub struct Cell {
	/// Which build of the cell this is: a new document gets a new one.
	pub generation:  u64,
	/// Its key: stable while the view lives (editor ids and DOM follow it).
	pub key:         u32,
	/// Its nbformat id.
	pub id:          String,
	/// Code, markdown or raw.
	pub kind:        CellKind,
	/// Its source.
	pub doc:         Rc<RefCell<Document>>,
	/// Cell metadata, verbatim.
	pub metadata:    Map<String, Value>,
	/// Markdown and raw cells' attachments.
	pub attachments: Option<BTreeMap<String, MimeBundle>>,
	/// A code cell's execution count.
	pub count:       Option<u32>,
	/// A code cell's outputs.
	pub outputs:     Outputs,
	/// Its run.
	pub run:         Run,
	/// How long its last run took.
	pub took:        Option<Duration>,
	/// The document version last saved or loaded.
	pub saved:       u64,
	/// A markdown cell shows rendered, a raw cell its plain text (not their
	/// editors).
	pub rendered:    bool,
	/// Line numbers, when toggled for this cell (`None`: the setting).
	pub numbers:     Option<bool>,
}

/// A cell as an operation keeps it.
#[derive(Clone, Debug)]
pub struct Saved {
	/// Its key.
	pub key:  u32,
	/// Everything the file keeps of it.
	pub cell: NbCell,
	/// Its last run's duration.
	pub took: Option<Duration>,
}

/// The selection: the active cell and the other end of the range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
	/// The active cell (the cursor).
	pub active: u32,
	/// The other end of the selected range.
	pub anchor: u32,
}

/// A cell operation (its inverse is one too).
#[derive(Clone, Debug)]
pub enum Op {
	/// Cells `at..at + before.len()` become `after`.
	Replace {
		/// Where.
		at:     usize,
		/// The cells replaced.
		before: Vec<Saved>,
		/// The cells they become.
		after:  Vec<Saved>,
		/// The selection before.
		was:    Selection,
		/// The selection after.
		is:     Selection,
	},
	/// The notebook's metadata becomes this (the Properties sheet).
	Metadata(Map<String, Value>),
	/// Cells `from..from + len` move so the first lands at `to`.
	Move {
		/// The run's first index.
		from: usize,
		/// Its length.
		len:  usize,
		/// Its first index after.
		to:   usize,
	},
}

/// A notebook's cells, selection and cell undo stack.
pub struct Model {
	/// Major format version.
	pub nbformat:  u32,
	/// Minor format version.
	pub minor:     u32,
	/// Notebook metadata, verbatim.
	pub metadata:  Map<String, Value>,
	/// The cells in order.
	pub cells:     Cells,
	/// The selection.
	pub selection: Selection,
	/// The next free key.
	next_key:      u32,
	/// Undone by Z.
	undo:          VecDeque<Op>,
	/// Redone by ⇧Z.
	redo:          Vec<Op>,
	/// Cells were added, removed, rewritten or ran since the last save.
	pub changed:   bool,
	/// Cell operations done, undone and redone, and cells collapsed or
	/// expanded.
	ops:           u64,
	/// Wakes the window when a document's highlighting lands.
	waker:         stencil_thread::Wake,
}

/// A cell document of `kind` holding `text`: Python, Markdown or plain,
/// four-space indents.
pub fn document(kind: CellKind, text: &str, waker: &stencil_thread::Wake) -> Document {
	let path = match kind {
		CellKind::Code => "cell.py",
		CellKind::Markdown => "cell.md",
		CellKind::Raw => "cell.txt",
	};
	named_document(path, text, waker)
}

/// A document holding `text`, highlighted as file name `path` says
/// (`cell.py`, `metadata.json`), four-space indents.
pub fn named_document(path: &str, text: &str, waker: &stencil_thread::Wake) -> Document {
	let size = u64::try_from(text.len()).unwrap_or(u64::MAX);
	let mut meta = FileMeta::new(path, Kind::Code, size, encoding::Meta::default(), false);
	meta.indent = encoding::Indent::Spaces(4);
	meta.tab_width = 4;
	Document::new(Rope::from(text), meta, waker)
}

/// The level of the first ATX heading in markdown `source` (1–6).
pub fn heading_level(source: &str) -> Option<u8> {
	let mut fenced = false;
	for line in source.lines() {
		let trimmed = line.trim_start();
		if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
			fenced = !fenced;
			continue;
		}
		if fenced || line.len() - trimmed.len() > 3 {
			continue;
		}
		let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
		if (1..=6).contains(&hashes) {
			let rest = &trimmed[hashes..];
			if rest.is_empty() || rest.starts_with([' ', '\t']) {
				return u8::try_from(hashes).ok();
			}
		}
	}
	None
}

/// Markdown `source` with its first line a level-`level` heading (Jupyter's
/// 1–6 keys): existing hashes replaced.
pub fn with_heading(source: &str, level: u8) -> String {
	let (first, rest) = source
		.split_once('\n')
		.map_or((source, None), |(a, b)| (a, Some(b)));
	let text = first.trim_start_matches('#').trim_start();
	let mut out = "#".repeat(usize::from(level.clamp(1, 6)));
	out.push(' ');
	out.push_str(text);
	if let Some(rest) = rest {
		out.push('\n');
		out.push_str(rest);
	}
	out
}

/// Jupyter's split: `text` cut at byte offsets `at` (sorted), each part
/// without its leading and trailing newlines. A cut at either end makes an
/// empty part there, as `JupyterLab` splitting with the caret at the start
/// (or end) of a cell leaves an empty cell above (or below).
pub fn split_text(text: &str, at: &[usize]) -> Vec<String> {
	let mut cuts = vec![0];
	cuts.extend(at.iter().map(|&a| a.min(text.len())));
	cuts.push(text.len());
	cuts
		.array_windows()
		.map(|&[a, b]| text[a..b].trim_matches('\n').to_owned())
		.collect()
}

impl Cell {
	/// The source.
	pub fn source(&self) -> String {
		self.doc.borrow().text.to_string()
	}

	/// The cell as the file keeps it.
	pub fn to_nb(&self) -> NbCell {
		NbCell {
			id:              self.id.clone(),
			kind:            self.kind,
			source:          self.source(),
			metadata:        self.metadata.clone(),
			attachments:     self.attachments.clone(),
			execution_count: if self.kind == CellKind::Code {
				self.count
			} else {
				None
			},
			outputs:         if self.kind == CellKind::Code {
				self.outputs.to_vec()
			} else {
				Vec::new()
			},
		}
	}

	/// The cell as an operation keeps it.
	pub fn save(&self) -> Saved {
		Saved { key: self.key, cell: self.to_nb(), took: self.took }
	}

	/// Whether its text changed since it was saved or loaded.
	pub fn edited(&self) -> bool {
		self.doc.borrow().version != self.saved
	}

	/// Whether its input is collapsed (`jupyter.source_hidden`).
	pub fn input_hidden(&self) -> bool {
		jupyter_flag(&self.metadata, "source_hidden")
	}

	/// Whether its outputs are collapsed (`jupyter.outputs_hidden`, or the
	/// legacy `collapsed`).
	pub fn output_hidden(&self) -> bool {
		jupyter_flag(&self.metadata, "outputs_hidden")
			|| self.metadata.get("collapsed").and_then(Value::as_bool) == Some(true)
	}

	/// Collapses or expands its input.
	pub fn set_input_hidden(&mut self, on: bool) {
		set_jupyter_flag(&mut self.metadata, "source_hidden", on);
	}

	/// Collapses or expands its outputs (both spellings, as `JupyterLab`
	/// writes them).
	pub fn set_output_hidden(&mut self, on: bool) {
		set_jupyter_flag(&mut self.metadata, "outputs_hidden", on);
		if on {
			self
				.metadata
				.insert(String::from("collapsed"), Value::Bool(true));
		} else {
			self.metadata.remove("collapsed");
		}
	}

	/// Its `scrolled` metadata (`None`: automatic).
	pub fn scrolled(&self) -> Option<bool> {
		self.metadata.get("scrolled").and_then(Value::as_bool)
	}

	/// Its tags.
	pub fn tags(&self) -> Vec<String> {
		self
			.metadata
			.get("tags")
			.and_then(Value::as_array)
			.map_or_default(|tags| {
				tags
					.iter()
					.filter_map(Value::as_str)
					.map(str::to_owned)
					.collect()
			})
	}

	/// The level of the heading it starts a section with (markdown).
	pub fn heading(&self) -> Option<u8> {
		(self.kind == CellKind::Markdown)
			.then(|| heading_level(&self.source()))
			.flatten()
	}

	/// Whether its heading section is collapsed
	/// (`jp-MarkdownHeadingCollapsed`).
	pub fn heading_collapsed(&self) -> bool {
		self
			.metadata
			.get("jp-MarkdownHeadingCollapsed")
			.and_then(Value::as_bool)
			== Some(true)
	}

	/// Collapses or expands its heading section.
	pub fn set_heading_collapsed(&mut self, on: bool) {
		if on {
			self.metadata.insert(
				tr!("blocks.notebook.jp_markdownheadingcollapsed").into_owned(),
				Value::Bool(true),
			);
		} else {
			self.metadata.remove("jp-MarkdownHeadingCollapsed");
		}
	}
}

/// `metadata.jupyter.<key>` is true.
fn jupyter_flag(metadata: &Map<String, Value>, key: &str) -> bool {
	metadata
		.get("jupyter")
		.and_then(|j| j.get(key))
		.and_then(Value::as_bool)
		== Some(true)
}

/// Sets `metadata.jupyter.<key>`, dropping it (and an emptied `jupyter`)
/// when off.
fn set_jupyter_flag(metadata: &mut Map<String, Value>, key: &str, on: bool) {
	let jupyter = metadata
		.entry("jupyter")
		.or_insert_with(|| Value::Object(Map::new()));
	if let Value::Object(j) = jupyter {
		if on {
			j.insert(key.to_owned(), Value::Bool(true));
		} else {
			j.remove(key);
		}
		if j.is_empty() {
			metadata.remove("jupyter");
		}
	}
}

impl Model {
	/// The model of `nb`.
	pub fn new(nb: Notebook, waker: &stencil_thread::Wake) -> Self {
		let mut model = Self {
			nbformat:  nb.nbformat,
			minor:     nb.nbformat_minor,
			metadata:  nb.metadata,
			cells:     Cells::default(),
			selection: Selection::default(),
			next_key:  1,
			undo:      VecDeque::new(),
			redo:      Vec::new(),
			changed:   false,
			ops:       0,
			waker:     waker.clone(),
		};
		for cell in nb.cells {
			let key = model.fresh_key();
			let cell = model.cell(Saved { key, cell, took: None });
			model.cells.list.push(cell);
		}
		model.cells.reindex();
		if let Some(first) = model.cells.first() {
			model.selection = Selection { active: first.key, anchor: first.key };
		}
		model
	}

	/// The notebook to write.
	pub fn to_notebook(&self) -> Notebook {
		Notebook {
			nbformat:       self.nbformat,
			nbformat_minor: self.minor,
			metadata:       self.metadata.clone(),
			cells:          self.cells.iter().map(Cell::to_nb).collect(),
		}
	}

	/// A key no cell has.
	pub const fn fresh_key(&mut self) -> u32 {
		let key = self.next_key;
		self.next_key += 1;
		key
	}

	/// A live cell from a snapshot.
	fn cell(&self, saved: Saved) -> Cell {
		let Saved { key, cell, took } = saved;
		let doc = document(cell.kind, &cell.source, &self.waker);
		let saved_version = doc.version;
		Cell {
			generation: GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
			key,
			id: cell.id,
			kind: cell.kind,
			doc: Rc::new(RefCell::new(doc)),
			metadata: cell.metadata,
			attachments: cell.attachments,
			count: cell.execution_count,
			outputs: Outputs::new(cell.outputs),
			run: Run::Idle,
			took,
			saved: saved_version,
			rendered: cell.kind != CellKind::Code,
			numbers: None,
		}
	}

	/// A new cell's snapshot: `kind` holding `source`, a fresh key and id.
	pub fn blank(&mut self, kind: CellKind, source: &str) -> Saved {
		let mut cell = NbCell::new(kind);
		source.clone_into(&mut cell.source);
		Saved { key: self.fresh_key(), cell, took: None }
	}

	/// `saved` as a new cell (pasted, duplicated): a fresh key and id.
	pub fn copy_of(&mut self, cell: &NbCell) -> Saved {
		let mut cell = cell.clone();
		cell.id = stencil_notebook::nbformat::new_cell_id();
		Saved { key: self.fresh_key(), cell, took: None }
	}

	/// The index of the cell keyed `key`.
	pub fn index(&self, key: u32) -> Option<usize> {
		self.cells.position(key)
	}

	/// The cell keyed `key`.
	pub fn get(&self, key: u32) -> Option<&Cell> {
		self.cells.list.get(self.cells.position(key)?)
	}

	/// The cell keyed `key`, mutably.
	pub fn get_mut(&mut self, key: u32) -> Option<&mut Cell> {
		let at = self.cells.position(key)?;
		self.cells.list.get_mut(at)
	}

	/// The active cell's index.
	pub fn active(&self) -> Option<usize> {
		self.index(self.selection.active)
	}

	/// The selected cells' indices (a contiguous run).
	pub fn selected(&self) -> Range<usize> {
		let (Some(a), Some(b)) =
			(self.index(self.selection.active), self.index(self.selection.anchor))
		else {
			return self.active().map_or_default(|a| a..a + 1);
		};
		a.min(b)..a.max(b) + 1
	}

	/// The selected cells' keys, in order.
	pub fn selected_keys(&self) -> Vec<u32> {
		self.cells[self.selected()].iter().map(|c| c.key).collect()
	}

	/// Selects the cell at `index` alone (clamped).
	pub fn select(&mut self, index: usize) {
		if let Some(cell) = self
			.cells
			.get(index.min(self.cells.len().saturating_sub(1)))
		{
			self.selection = Selection { active: cell.key, anchor: cell.key };
		}
	}

	/// Moves the active cell to `index`, the anchor staying (a range).
	pub fn extend(&mut self, index: usize) {
		if let Some(cell) = self
			.cells
			.get(index.min(self.cells.len().saturating_sub(1)))
		{
			self.selection.active = cell.key;
		}
	}

	/// Whether there are unsaved changes.
	pub fn dirty(&self) -> bool {
		self.changed || self.cells.iter().any(Cell::edited)
	}

	/// A digest of what its user edits: it changes with every edit of a cell
	/// and every cell operation, not with what a run puts out.
	pub fn stamp(&self) -> u64 {
		let list = mix(self.cells.rev(), self.ops);
		self
			.cells
			.iter()
			.fold(list, |acc, cell| mix(mix(acc, u64::from(cell.key)), cell.doc.borrow().version))
	}

	/// Its user changed something saved with it other than through an [`Op`]
	/// or a cell's text: what a cell collapses.
	pub const fn touched(&mut self) {
		self.changed = true;
		self.ops += 1;
	}

	/// Everything is as saved.
	pub fn mark_saved(&mut self) {
		self.changed = false;
		for cell in &mut self.cells {
			cell.saved = cell.doc.borrow().version;
		}
	}

	/// Whether Z has something to undo.
	pub const fn can_undo(&self) -> bool {
		!self.undo.is_empty()
	}

	/// Whether ⇧Z has something to redo.
	pub const fn can_redo(&self) -> bool {
		!self.redo.is_empty()
	}

	/// Does `op` and records it for undo (dropping the redo stack).
	pub fn perform(&mut self, op: Op) {
		let inverse = self.apply(op);
		self.undo.push_back(inverse);
		if self.undo.len() > UNDO_DEPTH {
			self.undo.pop_front();
		}
		self.redo.clear();
		self.changed = true;
		self.ops += 1;
	}

	/// Undoes the last cell operation; whether there was one.
	pub fn undo(&mut self) -> bool {
		let Some(op) = self.undo.pop_back() else {
			return false;
		};
		let inverse = self.apply(op);
		self.redo.push(inverse);
		self.changed = true;
		self.ops += 1;
		true
	}

	/// Redoes the last undone cell operation; whether there was one.
	pub fn redo(&mut self) -> bool {
		let Some(op) = self.redo.pop() else {
			return false;
		};
		let inverse = self.apply(op);
		self.undo.push_back(inverse);
		self.changed = true;
		self.ops += 1;
		true
	}

	/// Applies `op`; returns its inverse.
	fn apply(&mut self, op: Op) -> Op {
		match op {
			Op::Replace { at, before, after, was, is } => {
				let at = at.min(self.cells.len());
				let end = (at + before.len()).min(self.cells.len());
				let mut old: Vec<Cell> = self.cells.list.drain(at..end).collect();
				let removed: Vec<Saved> = old.iter().map(Cell::save).collect();
				let fresh: Vec<Cell> = after
					.iter()
					.cloned()
					.map(|s| {
						// A cell whose text and kind stay keeps its document
						// (its history, its editor) and its run.
						let same = old.iter().position(|c| {
							c.key == s.key
								&& c.kind == s.cell.kind
								&& c.doc.borrow().text == s.cell.source.as_str()
						});
						match same {
							Some(i) => {
								let mut cell = old.swap_remove(i);
								cell.id = s.cell.id;
								cell.metadata = s.cell.metadata;
								cell.attachments = s.cell.attachments;
								cell.count = s.cell.execution_count;
								cell.outputs = Outputs::new(s.cell.outputs);
								cell.took = s.took;
								cell
							},
							None => self.cell(s),
						}
					})
					.collect();
				self.cells.list.splice(at..at, fresh);
				self.cells.reindex();
				self.next_key = self
					.next_key
					.max(after.iter().map(|s| s.key + 1).max().unwrap_or(0));
				self.selection = is;
				self.fix_selection();
				Op::Replace { at, before: after, after: removed, was: is, is: was }
			},
			Op::Metadata(after) => Op::Metadata(std::mem::replace(&mut self.metadata, after)),
			Op::Move { from, len, to } => {
				let n = self.cells.len();
				let from = from.min(n);
				let len = len.min(n - from);
				let moved: Vec<Cell> = self.cells.list.drain(from..from + len).collect();
				let to = to.min(self.cells.len());
				self.cells.list.splice(to..to, moved);
				self.cells.reindex();
				Op::Move { from: to, len, to: from }
			},
		}
	}

	/// Keeps the selection on cells that exist.
	fn fix_selection(&mut self) {
		let has = |key: u32| self.cells.position(key).is_some();
		if !has(self.selection.active) {
			let first = self.cells.first().map_or_default(|c| c.key);
			self.selection.active = first;
		}
		if !has(self.selection.anchor) {
			self.selection.anchor = self.selection.active;
		}
	}

	/// Sets the notebook's metadata (undoable); whether it changed.
	pub fn set_metadata(&mut self, after: Map<String, Value>) -> bool {
		if after == self.metadata {
			return false;
		}
		self.perform(Op::Metadata(after));
		true
	}

	/// Replaces cells `range` with `after`, selecting `is` (undoable).
	pub fn replace(&mut self, range: Range<usize>, after: Vec<Saved>, is: Selection) {
		let before = self.cells[range.clone()].iter().map(Cell::save).collect();
		let was = self.selection;
		self.perform(Op::Replace { at: range.start, before, after, was, is });
	}

	/// Inserts `cells` at `at` and selects the first (undoable).
	pub fn insert(&mut self, at: usize, cells: Vec<Saved>) {
		let Some(first) = cells.first().map(|s| s.key) else {
			return;
		};
		let last = cells.last().map_or(first, |s| s.key);
		let at = at.min(self.cells.len());
		self.replace(at..at, cells, Selection { active: first, anchor: last });
	}

	/// Deletes cells `range` (undoable); the cell after them (else before)
	/// becomes selected. An emptied notebook stays empty.
	pub fn delete(&mut self, range: Range<usize>) {
		let next = self
			.cells
			.get(range.end)
			.or_else(|| range.start.checked_sub(1).and_then(|i| self.cells.get(i)))
			.map_or_default(|c| c.key);
		self.replace(range, Vec::new(), Selection { active: next, anchor: next });
	}

	/// Moves cells `range` by `delta` places (undoable); whether they moved.
	pub fn shift(&mut self, range: Range<usize>, delta: isize) -> bool {
		let n = self.cells.len();
		let to = range.start.checked_add_signed(delta);
		match to {
			Some(to) if to + range.len() <= n && to != range.start && !range.is_empty() => {
				self.perform(Op::Move { from: range.start, len: range.len(), to });
				true
			},
			_ => false,
		}
	}

	/// Merges cells `range` into one: sources joined by a blank line, the
	/// first cell's kind and metadata, attachments combined, outputs
	/// cleared (`JupyterLab`'s merge).
	pub fn merge(&mut self, range: Range<usize>) {
		if range.len() < 2 {
			return;
		}
		let first = &self.cells[range.start];
		let mut cell = first.to_nb();
		cell.source = self.cells[range.clone()]
			.iter()
			.map(Cell::source)
			.collect::<Vec<_>>()
			.join("\n\n");
		let mut attachments = BTreeMap::new();
		for c in &self.cells[range.clone()] {
			if let Some(a) = &c.attachments {
				attachments.extend(a.clone());
			}
		}
		cell.attachments = (!attachments.is_empty()).then_some(attachments);
		cell.outputs.clear();
		cell.execution_count = None;
		let key = first.key;
		self.replace(range, vec![Saved { key, cell, took: None }], Selection {
			active: key,
			anchor: key,
		});
	}

	/// Splits cell `index` at byte offsets `at` (`JupyterLab`'s split: each
	/// part trimmed of leading and trailing newlines, the last keeping the
	/// key and outputs); returns the last part's key.
	pub fn split(&mut self, index: usize, at: &[usize]) -> Option<u32> {
		let cell = self.cells.get(index)?;
		let parts = split_text(&cell.source(), at);
		if parts.len() < 2 {
			return None;
		}
		let (original, key, took) = (cell.to_nb(), cell.key, cell.took);
		let n = parts.len();
		let mut after = Vec::with_capacity(n);
		for (i, text) in parts.into_iter().enumerate() {
			let last = i + 1 == n;
			let mut part = original.clone();
			part.source = text;
			if last {
				after.push(Saved { key, cell: part, took });
			} else {
				part.id = stencil_notebook::nbformat::new_cell_id();
				part.outputs.clear();
				part.execution_count = None;
				let fresh = self.fresh_key();
				after.push(Saved { key: fresh, cell: part, took: None });
			}
		}
		self.replace(index..index + 1, after, Selection { active: key, anchor: key });
		Some(key)
	}

	/// Turns cells `range` into `kind` (outputs and counts go when they
	/// stop being code); whether any changed.
	pub fn set_kind(&mut self, range: Range<usize>, kind: CellKind) -> bool {
		if self.cells[range.clone()].iter().all(|c| c.kind == kind) {
			return false;
		}
		let after = self.cells[range.clone()]
			.iter()
			.map(|c| {
				let mut saved = c.save();
				saved.cell.kind = kind;
				if kind != CellKind::Code {
					saved.cell.outputs.clear();
					saved.cell.execution_count = None;
				}
				if kind == CellKind::Code {
					saved.cell.attachments = None;
				}
				saved
			})
			.collect();
		let is = self.selection;
		self.replace(range, after, is);
		true
	}

	/// Rewrites cells `range` through `edit` (given each cell's key: heading
	/// levels, cleared outputs) as one undoable operation.
	pub fn rewrite(&mut self, range: Range<usize>, edit: impl Fn(u32, &mut NbCell)) {
		let after = self.cells[range.clone()]
			.iter()
			.map(|c| {
				let mut saved = c.save();
				edit(c.key, &mut saved.cell);
				saved
			})
			.collect();
		let is = self.selection;
		self.replace(range, after, is);
	}

	/// Clears the outputs and counts of the cells keyed `keys` (undoable);
	/// whether any had some.
	pub fn clear_outputs(&mut self, keys: &[u32]) -> bool {
		let indices: Vec<usize> = keys
			.iter()
			.filter_map(|&k| self.index(k))
			.filter(|&i| {
				let c = &self.cells[i];
				c.kind == CellKind::Code && (!c.outputs.is_empty() || c.count.is_some())
			})
			.collect();
		let (Some(&lo), Some(&hi)) = (indices.iter().min(), indices.iter().max()) else {
			return false;
		};
		let cleared: Vec<u32> = indices.iter().map(|&i| self.cells[i].key).collect();
		self.rewrite(lo..hi + 1, |key, cell| {
			if cleared.contains(&key) {
				cell.outputs.clear();
				cell.execution_count = None;
			}
		});
		true
	}
}

#[cfg(test)]
mod tests {
	use stencil_notebook::{CellKind, Notebook};

	use super::{Model, heading_level, split_text, with_heading};

	fn model(sources: &[&str]) -> Model {
		let mut nb = Notebook::new();
		nb.cells = sources
			.iter()
			.map(|s| {
				let mut c = stencil_notebook::Cell::new(CellKind::Code);
				c.source = (*s).to_owned();
				c
			})
			.collect();
		Model::new(nb, &stencil_thread::Wake::Noop)
	}

	fn sources(m: &Model) -> Vec<String> {
		m.cells.iter().map(super::Cell::source).collect()
	}

	#[test]
	fn cell_operations_undo_and_redo_in_order() {
		let mut m = model(&["a", "b", "c"]);
		m.merge(0..2);
		assert_eq!(sources(&m), ["a\n\nb", "c"]);
		m.shift(1..2, -1);
		assert_eq!(sources(&m), ["c", "a\n\nb"]);
		m.delete(0..1);
		assert_eq!(sources(&m), ["a\n\nb"]);
		assert!(m.undo() && m.undo());
		assert_eq!(sources(&m), ["a\n\nb", "c"]);
		assert!(m.redo());
		assert_eq!(sources(&m), ["c", "a\n\nb"]);
		assert!(m.undo() && m.undo());
		assert_eq!(sources(&m), ["a", "b", "c"]);
		assert!(!m.undo(), "nothing left");
	}

	#[test]
	fn split_keeps_the_key_and_outputs_on_the_last_part() {
		let mut m = model(&["x = 1\n\ny = 2\n"]);
		let key = m.cells[0].key;
		let last = m.split(0, &[6]).expect("split");
		assert_eq!(last, key);
		assert_eq!(sources(&m), ["x = 1", "y = 2"]);
		assert_ne!(m.cells[0].key, key);
		assert_eq!(m.cells[1].key, key);
		assert_eq!(split_text("ab", &[0]), ["", "ab"]);
	}

	#[test]
	fn clearing_outputs_leaves_other_cells_alone() {
		let mut m = model(&["a", "b", "c"]);
		for c in &mut m.cells {
			c.count = Some(1);
		}
		let keys = [m.cells[0].key, m.cells[2].key];
		assert!(m.clear_outputs(&keys));
		let counts: Vec<Option<u32>> = m.cells.iter().map(|c| c.count).collect();
		assert_eq!(counts, [None, Some(1), None]);
		assert!(m.undo());
		assert!(m.cells.iter().all(|c| c.count == Some(1)));
	}

	#[test]
	fn headings_are_found_and_set() {
		assert_eq!(heading_level("## Data\ntext"), Some(2));
		assert_eq!(heading_level("```\n# not\n```\n### yes"), Some(3));
		assert_eq!(heading_level("#nospace"), None);
		assert_eq!(with_heading("## Old\nbody", 3), "### Old\nbody");
		assert_eq!(with_heading("plain", 1), "# plain");
	}
}
