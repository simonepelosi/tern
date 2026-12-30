//! Incremental background tree-sitter parse tracker: [`TreeTracker`].
//!
//! Each open code document owns a [`TreeTracker`] (when its size is within the
//! full-tier limit). Local and remote edits translate their
//! [`stencil_textbuf::ChangeSet`] into exact [`tree_sitter::InputEdit`]s and
//! queue them alongside a cheap [`Rope::snapshot`] on the shared user pool.
//! A parse job coalesces bursts of edits while applying every `InputEdit` in
//! order to the previous tree, so incremental re-parses reuse unchanged
//! subtrees. An idle document holds its tree, not a thread.
//!
//! The UI pulls finished trees via [`TreeTracker::pull`].

#[cfg(native)]
use std::{
	path::Path,
	sync::{Arc, Weak},
};

#[cfg(native)]
use parking_lot::Mutex;
use stencil_textbuf::{ChangeSet, Rope};
use stencil_thread::Wake;
#[cfg(native)]
use tree_sitter::{InputEdit, Point, Tree};

use crate::Lang;

/// A completed parse delivered from the background worker.
#[cfg(native)]
#[derive(Debug)]
pub struct ParsedTree {
	/// Document version this tree was parsed for.
	pub version:   u64,
	/// Language grammar used.
	pub lang:      Lang,
	/// The parsed tree-sitter syntax tree.
	pub tree:      Tree,
	/// Runnable targets pre-computed on the background worker.
	pub runnables: Vec<crate::Runnable>,
}

#[cfg(native)]
enum WorkerMsg {
	/// Full re-parse of a snapshot (initial load, reset, or language switch).
	Full { version: u64, lang: Option<Lang>, text: Rope },
	/// Incremental edit(s) applied against the previous snapshot.
	Edit { version: u64, text: Rope, edits: Vec<InputEdit> },
	/// Retry loading the current language's grammar (e.g. after a wasm grammar
	/// finished downloading).
	ReloadGrammar { version: u64, text: Rope },
}

/// Incremental background syntax tree tracker for one editable document.
pub struct TreeTracker {
	lang:    Option<Lang>,
	#[cfg(native)]
	tx:      flume::Sender<WorkerMsg>,
	#[cfg(native)]
	rx:      flume::Receiver<ParsedTree>,
	#[cfg(native)]
	current: Option<ParsedTree>,
	#[cfg(native)]
	idle:    Arc<Mutex<Option<Worker>>>,
}

impl TreeTracker {
	/// Starts a background parse tracker for `lang` over `text` at `version`.
	/// `waker` is triggered whenever a new syntax tree finishes parsing.
	pub fn start(
		lang: Option<Lang>,
		path: Option<String>,
		version: u64,
		text: Rope,
		waker: Wake,
	) -> Self {
		#[cfg(native)]
		{
			let (tx, commands) = flume::unbounded();
			let (results, rx) = flume::unbounded();
			let idle = Arc::new(Mutex::new(Some(Worker {
				commands,
				results,
				waker,
				path,
				lang: None,
				language: None,
				tree: None,
			})));
			let tracker = Self { lang, tx, rx, current: None, idle };
			if lang.is_some() {
				tracker.queue(WorkerMsg::Full { version, lang, text });
			}
			tracker
		}
		#[cfg(wasm)]
		{
			let _ = (path, version, text, waker);
			Self { lang }
		}
	}

	#[cfg(native)]
	fn queue(&self, msg: WorkerMsg) {
		if self.tx.send(msg).is_err() {
			return;
		}
		let worker = self.idle.lock().take();
		if let Some(worker) = worker {
			worker.schedule(Arc::downgrade(&self.idle));
		}
	}

	/// Resolves the language from an explicit override or a file path.
	pub fn resolve_lang(language_override: Option<&str>, path: &str) -> Option<Lang> {
		if let Some(name) = language_override
			&& let Some(lang) = Lang::from_alias(name)
		{
			return Some(lang);
		}
		Lang::from_path(std::path::Path::new(path))
	}

	/// The language currently tracked, if recognized.
	pub const fn lang(&self) -> Option<Lang> {
		self.lang
	}

	/// If the tracked language needs a WebAssembly grammar that is not yet
	/// installed on disk, returns that language.
	pub fn missing_wasm_lang(&self) -> Option<Lang> {
		#[cfg(native)]
		{
			self
				.lang
				.filter(|l| l.wasm_grammar().is_some() && !l.is_available())
		}
		#[cfg(wasm)]
		{
			None
		}
	}

	/// Records an incremental [`ChangeSet`] applied to `before` producing
	/// `after` at `version`.
	pub fn edit(&mut self, version: u64, before: &Rope, after: &Rope, changes: &ChangeSet) {
		#[cfg(native)]
		{
			if self.lang.is_none() {
				return;
			}
			let edits = changeset_to_input_edits(before, changes);
			self.queue(WorkerMsg::Edit { version, text: after.snapshot(), edits });
		}
		#[cfg(wasm)]
		{
			let _ = (version, before, after, changes);
		}
	}

	/// Records an append of `len` bytes at `old_end` producing `after` at
	/// `version`.
	pub fn append(&mut self, version: u64, before_end: usize, before_lines: usize, after: &Rope) {
		#[cfg(native)]
		{
			if self.lang.is_none() {
				return;
			}
			let start_row = before_lines.saturating_sub(1);
			let start_col = before_end.saturating_sub(after.line_to_byte(start_row));
			let new_end_byte = after.len();
			let new_end_row = after.len_lines().saturating_sub(1);
			let new_end_col = new_end_byte.saturating_sub(after.line_to_byte(new_end_row));
			let edit = InputEdit {
				start_byte: before_end,
				old_end_byte: before_end,
				new_end_byte,
				start_position: Point::new(start_row, start_col),
				old_end_position: Point::new(start_row, start_col),
				new_end_position: Point::new(new_end_row, new_end_col),
			};
			self.queue(WorkerMsg::Edit { version, text: after.snapshot(), edits: vec![edit] });
		}
		#[cfg(wasm)]
		{
			let _ = (version, before_end, before_lines, after);
		}
	}

	/// Replaces the entire text (e.g. reopen with a different encoding).
	pub fn reset(&mut self, version: u64, text: &Rope) {
		#[cfg(native)]
		{
			self.current = None;
			self.queue(WorkerMsg::Full { version, lang: self.lang, text: text.snapshot() });
		}
		#[cfg(wasm)]
		{
			let _ = (version, text);
		}
	}

	/// Switches the tracked language and schedules a full re-parse.
	pub fn set_lang(&mut self, lang: Option<Lang>, version: u64, text: &Rope) {
		if self.lang == lang {
			return;
		}
		self.lang = lang;
		#[cfg(native)]
		{
			self.current = None;
			self.queue(WorkerMsg::Full { version, lang, text: text.snapshot() });
		}
		#[cfg(wasm)]
		{
			let _ = (version, text);
		}
	}

	/// Triggers a re-parse after a missing WebAssembly grammar has been
	/// downloaded and installed.
	pub fn reload_grammar(&mut self, version: u64, text: &Rope) {
		#[cfg(native)]
		{
			self.queue(WorkerMsg::ReloadGrammar { version, text: text.snapshot() });
		}
		#[cfg(wasm)]
		{
			let _ = (version, text);
		}
	}

	/// Drains any newly finished trees from the worker. Returns `true` if the
	/// current tree was updated.
	pub fn pull(&mut self) -> bool {
		#[cfg(native)]
		{
			let mut updated = false;
			while let Ok(parsed) = self.rx.try_recv() {
				if self
					.current
					.as_ref()
					.is_none_or(|c| parsed.version >= c.version)
				{
					self.current = Some(parsed);
					updated = true;
				}
			}
			updated
		}
		#[cfg(wasm)]
		{
			false
		}
	}

	/// Blocks until a tree for at least `version` arrives (or `timeout`
	/// elapses). Intended for tests and synchronous queries.
	#[cfg(native)]
	pub fn wait_for(&mut self, version: u64, timeout: std::time::Duration) -> bool {
		if self.current.as_ref().is_some_and(|c| c.version >= version) {
			return true;
		}
		let deadline = std::time::Instant::now() + timeout;
		loop {
			if self.pull() && self.current.as_ref().is_some_and(|c| c.version >= version) {
				return true;
			}
			let now = std::time::Instant::now();
			if now >= deadline {
				return false;
			}
			match self.rx.recv_deadline(deadline) {
				Ok(parsed) => {
					if self
						.current
						.as_ref()
						.is_none_or(|c| parsed.version >= c.version)
					{
						self.current = Some(parsed);
					}
					if self.current.as_ref().is_some_and(|c| c.version >= version) {
						return true;
					}
				},
				Err(_) => return false,
			}
		}
	}

	/// The latest parsed syntax tree, regardless of whether it matches the
	/// current document version.
	#[cfg(native)]
	pub const fn tree(&self) -> Option<&ParsedTree> {
		self.current.as_ref()
	}

	/// The parsed syntax tree only when it matches `version` exactly.
	#[cfg(native)]
	pub fn tree_at(&self, version: u64) -> Option<&ParsedTree> {
		self.current.as_ref().filter(|t| t.version == version)
	}

	/// Computes AST fold ranges if a fresh tree is available for `version`.
	pub fn folds(&self, version: u64, text: &Rope) -> Option<Vec<crate::FoldRange>> {
		#[cfg(native)]
		{
			let parsed = self.tree_at(version)?;
			Some(crate::folds(&parsed.tree, text))
		}
		#[cfg(wasm)]
		{
			let _ = (version, text);
			None
		}
	}

	/// Computes the next larger AST selection range if a fresh tree is
	/// available for `version`.
	pub fn expand_selection(
		&self,
		version: u64,
		text: &Rope,
		range: std::ops::Range<usize>,
	) -> Option<std::ops::Range<usize>> {
		#[cfg(native)]
		{
			let parsed = self.tree_at(version)?;
			crate::expand_selection(&parsed.tree, text, range)
		}
		#[cfg(wasm)]
		{
			let _ = (version, text, range);
			None
		}
	}

	/// Zero-allocation enclosing scope line visitor for Sticky Scroll.
	pub fn for_each_scope_line(&self, version: u64, line: usize, visit: impl FnMut(usize, usize)) {
		#[cfg(native)]
		if let Some(parsed) = self.tree_at(version) {
			crate::scopes::enclosing_scope_lines(&parsed.tree, line, visit);
		}
		#[cfg(wasm)]
		{
			let _ = (version, line, visit);
		}
	}

	/// Computes the enclosing scope headers at 0-based `line` for Sticky
	/// Scroll and Symbol Breadcrumbs.
	pub fn enclosing_scopes(
		&self,
		version: u64,
		text: &Rope,
		line: usize,
	) -> Vec<crate::ScopeHeader> {
		#[cfg(native)]
		{
			let Some(parsed) = self.tree_at(version) else {
				return Vec::new();
			};
			crate::enclosing_scopes(&parsed.tree, text, line)
		}
		#[cfg(wasm)]
		{
			let _ = (version, text, line);
			Vec::new()
		}
	}

	/// Computes the hierarchical symbol outline if a fresh tree is available.
	pub fn outline(&self, version: u64, text: &Rope) -> Option<Vec<crate::OutlineSymbol>> {
		#[cfg(native)]
		{
			let parsed = self.tree_at(version)?;
			Some(crate::outline(&parsed.tree, text, parsed.lang))
		}
		#[cfg(wasm)]
		{
			let _ = (version, text);
			None
		}
	}

	/// Borrows the pre-computed runnable targets for `version` with zero
	/// allocations on the calling thread.
	pub fn runnables_slice(&self, version: u64) -> &[crate::Runnable] {
		#[cfg(native)]
		{
			self
				.tree_at(version)
				.map_or(&[], |parsed| parsed.runnables.as_slice())
		}
		#[cfg(wasm)]
		{
			let _ = version;
			&[]
		}
	}

	/// Computes runnable tests, suites, benchmarks, and entry points if a
	/// fresh tree is available.
	pub fn runnables(
		&self,
		version: u64,
		text: &Rope,
		file_path: Option<&str>,
	) -> Vec<crate::Runnable> {
		#[cfg(native)]
		{
			let Some(parsed) = self.tree_at(version) else {
				return Vec::new();
			};
			if file_path.is_none() {
				return parsed.runnables.clone();
			}
			crate::runnables(&parsed.tree, text, parsed.lang, file_path.map(Path::new))
		}
		#[cfg(wasm)]
		{
			let _ = (version, text, file_path);
			Vec::new()
		}
	}
}

/// Converts a [`ChangeSet`] (against `before`) into a sequence of
/// [`InputEdit`]s in ascending order, each adjusted for the byte and row/column
/// shifts caused by preceding edits in the same change set.
#[cfg(native)]
pub fn changeset_to_input_edits(before: &Rope, changes: &ChangeSet) -> Vec<InputEdit> {
	let mut edits = Vec::with_capacity(changes.edits().len());
	let mut byte_shift: isize = 0;
	let mut row_shift: isize = 0;
	// Track column shift on the line where the previous edit ended, in case
	// two edits fall on the same original line.
	let mut last_orig_end_row: Option<usize> = None;
	let mut same_line_col_shift: isize = 0;

	for edit in changes.edits() {
		let orig_start = edit.range.start;
		let orig_end = edit.range.end;
		let orig_start_row = before.byte_to_line(orig_start);
		let orig_start_col = orig_start - before.line_to_byte(orig_start_row);
		let orig_end_row = before.byte_to_line(orig_end);
		let orig_end_col = orig_end - before.line_to_byte(orig_end_row);

		let start_byte = (orig_start as isize + byte_shift) as usize;
		let old_end_byte = (orig_end as isize + byte_shift) as usize;
		let new_end_byte = start_byte + edit.text.len();

		let start_row = (orig_start_row as isize + row_shift) as usize;
		let start_col = if last_orig_end_row == Some(orig_start_row) {
			(orig_start_col as isize + same_line_col_shift) as usize
		} else {
			orig_start_col
		};
		let old_end_row = (orig_end_row as isize + row_shift) as usize;
		let old_end_col = if last_orig_end_row == Some(orig_end_row) {
			(orig_end_col as isize + same_line_col_shift) as usize
		} else {
			orig_end_col
		};

		let start_position = Point::new(start_row, start_col);
		let old_end_position = Point::new(old_end_row, old_end_col);
		let new_end_position = advance_point(start_position, edit.text.as_bytes());

		edits.push(InputEdit {
			start_byte,
			old_end_byte,
			new_end_byte,
			start_position,
			old_end_position,
			new_end_position,
		});

		byte_shift += edit.text.len() as isize - (orig_end - orig_start) as isize;
		row_shift += new_end_position.row as isize - old_end_position.row as isize;
		if new_end_position.row == old_end_position.row && last_orig_end_row == Some(orig_end_row) {
			same_line_col_shift += new_end_position.column as isize - old_end_position.column as isize;
		} else {
			same_line_col_shift = new_end_position.column as isize - orig_end_col as isize;
		}
		last_orig_end_row = Some(orig_end_row);
	}
	edits
}

#[cfg(native)]
fn advance_point(mut point: Point, bytes: &[u8]) -> Point {
	for &b in bytes {
		if b == b'\n' {
			point.row += 1;
			point.column = 0;
		} else {
			point.column += 1;
		}
	}
	point
}

#[cfg(native)]
struct Worker {
	commands: flume::Receiver<WorkerMsg>,
	results:  flume::Sender<ParsedTree>,
	waker:    Wake,
	path:     Option<String>,
	lang:     Option<Lang>,
	language: Option<tree_sitter::Language>,
	tree:     Option<Tree>,
}

#[cfg(native)]
impl Worker {
	fn schedule(mut self, idle: Weak<Mutex<Option<Self>>>) {
		stencil_thread::pool(stencil_thread::Qos::User).spawn(move || {
			if self.commands.is_disconnected() {
				return;
			}
			self.parse_pending();
			let Some(slot) = idle.upgrade() else { return };
			{
				// Producers send before taking this lock. Either this job sees
				// their input or they find the parser parked here.
				let mut parked = slot.lock();
				if self.commands.is_empty() {
					*parked = Some(self);
					return;
				}
			}
			self.schedule(idle);
		});
	}

	fn load_grammar(&mut self) {
		self.language = self.lang.and_then(|lang| match lang.grammar().load() {
			Ok(language) => Some(language),
			Err(crate::GrammarError::NotInstalled { .. }) => None,
			Err(err) => {
				tracing::warn!(language = lang.canonical_name(), %err, "failed to load grammar");
				None
			},
		});
	}

	fn parse_pending(&mut self) {
		let mut pending = None;
		// Coalesce snapshots without skipping edits to the retained tree.
		while let Ok(msg) = self.commands.try_recv() {
			pending = Some(match msg {
				WorkerMsg::Full { version, lang, text } => {
					if self.lang != lang {
						self.lang = lang;
						self.load_grammar();
					}
					self.tree = None;
					(version, text)
				},
				WorkerMsg::ReloadGrammar { version, text } => {
					self.load_grammar();
					self.tree = None;
					(version, text)
				},
				WorkerMsg::Edit { version, text, edits } => {
					if let Some(tree) = self.tree.as_mut() {
						for edit in &edits {
							tree.edit(edit);
						}
					}
					(version, text)
				},
			});
		}

		let (Some(lang), Some(language), Some((version, text))) =
			(self.lang, self.language.as_ref(), pending)
		else {
			return;
		};

		let _span = tracing::trace_span!(
			"ast_parse",
			lang = lang.canonical_name(),
			version,
			bytes = text.len(),
			incremental = self.tree.is_some()
		)
		.entered();

		match crate::grammar::parse_rope(language, &text, self.tree.as_ref()) {
			Ok(Some(tree)) => {
				let runnables =
					crate::runnables(&tree, &text, lang, self.path.as_deref().map(Path::new));
				self.tree = Some(tree.clone());
				if self
					.results
					.send(ParsedTree { version, lang, tree, runnables })
					.is_ok()
				{
					self.waker.wake();
				}
			},
			Ok(None) => {},
			Err(err) => {
				tracing::warn!(lang = lang.canonical_name(), %err, "tree-sitter parse failed");
				self.tree = None;
			},
		}
	}
}
