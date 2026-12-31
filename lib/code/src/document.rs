//! The window-side replica of one open text file: [`Document`].
//!
//! The document is the truth for display and latency. Local edits apply to
//! it synchronously on the UI thread ([`Document::apply`]), remote and disk
//! edits arrive already transformed by the host's sync client
//! ([`Document::apply_remote`]), and progressive loads append chunks
//! ([`Document::append`]). Each of these bumps [`Document::version`] and
//! records the change in a short log. Views keep their own carets, anchor
//! and caches (two blocks on one file show one document with independent
//! selections), remember the version they last showed, and replay the log
//! from there in their `show` ([`Document::since`]): their carets and scroll
//! anchor map through every change, so a remote edit above the viewport
//! never moves what it shows. A view that fell behind the log (it was not
//! shown for many edits) re-clamps instead.
//!
//! What comes back to the text later (a pasted image being saved) holds its
//! place in it meanwhile ([`Document::hold`]).
//!
//! The document also owns the one highlighter of its text
//! ([`stencil_highlight::Tracker`]): every change tells it which lines
//! it replaced, so its checkpoints shift and only the edited region is
//! re-lexed; views ask it for the rows they show.

#[cfg(native)]
use std::cell::RefCell;
use std::{
	cell::Cell,
	collections::VecDeque,
	ops::Range,
	path::Path,
	rc::{Rc, Weak},
	sync::Arc,
};

use smallvec::SmallVec;
use stencil_ast::{FoldRange, Lang, OutlineSymbol, Runnable, ScopeHeader, TreeTracker};
use stencil_filetype::{FileType, SHEBANG_HEAD_BYTES};
use stencil_highlight::{Grammar, Lines, Tracker};
use stencil_textbuf::{
	Bias, ChangeSet, History, Rope, Transaction,
	encoding::{self, Indent},
	lines,
};
use stencil_thread::Wake;

use crate::{Kind, limits};

/// Changes kept for views catching up ([`Document::since`]).
const LOG: usize = 64;
/// Most lines an edit may leave for them to be lexed on the UI thread.
const LEX_NOW_LINES: usize = 4;
/// Longest line lexed on the UI thread (bytes).
const LEX_NOW_BYTES: usize = 1_000;

/// What a file is and how it is stored: everything a view needs about the
/// file besides its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMeta {
	/// The path as the host names it (for the grammar and accessible names).
	pub path:      String,
	/// What the content is.
	pub kind:      Kind,
	/// How the file is stored: encoding, byte order mark, line endings
	/// (Enter inserts the dominant one), final newline.
	pub stored:    encoding::Meta,
	/// The decode replaced invalid bytes with U+FFFD (shown underlined).
	pub lossy:     bool,
	/// A grammar chosen by the user (language picker); `None`: by path.
	pub language:  Option<String>,
	/// Why edits are refused (no write permission, a remote host that only
	/// allows viewing, a file past the editable size); `None`: editable.
	pub read_only: Option<String>,
	/// Indentation: tabs, or spaces of this width.
	pub indent:    Indent,
	/// Tab stops every this many cells.
	pub tab_width: u8,
	/// The file's size on disk in bytes (picks the [`limits::Tier`]).
	pub size:      u64,
}

impl FileMeta {
	/// Metadata for the file at `path` of `size` bytes decoded as `stored`
	/// (`lossy`: invalid bytes were replaced), editable, four-space
	/// indentation and tab stops until the host detects better.
	pub fn new(
		path: impl Into<String>,
		kind: Kind,
		size: u64,
		stored: encoding::Meta,
		lossy: bool,
	) -> Self {
		Self {
			path: path.into(),
			kind,
			stored,
			lossy,
			language: None,
			read_only: None,
			indent: Indent::Spaces(4),
			tab_width: 4,
			size,
		}
	}

	/// The size tier: which features the file gets.
	pub const fn tier(&self) -> limits::Tier {
		limits::Tier::of(self.size)
	}

	/// The grammar highlighting the file.
	pub fn grammar(&self) -> Grammar {
		self
			.language
			.clone()
			.map_or_else(|| Grammar::Path(self.path.clone()), Grammar::Name)
	}

	/// Names the language of a file its name says nothing about (`deploy`,
	/// `~/bin/backup`) from the interpreter line of its first bytes
	/// (`#!/usr/bin/env bash`); whether [`Self::language`] changed.
	pub fn detect_interpreter(&mut self, head: &[u8]) -> bool {
		if self.language.is_some() {
			return false;
		}
		let Some(language) = FileType::shebang_language(Path::new(&self.path), head) else {
			return false;
		};
		self.language = Some(language.to_owned());
		true
	}
}

/// The text of one indentation level.
pub const fn indent_unit(indent: Indent) -> &'static str {
	const SPACES: &str = "                ";
	match indent {
		Indent::Tabs => "\t",
		Indent::Spaces(n) => {
			let n = if n as usize > SPACES.len() {
				SPACES.len()
			} else {
				n as usize
			};
			SPACES.split_at(n).0
		},
	}
}

/// Lines `at..at + removed` became `inserted` lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Splice {
	/// First line replaced.
	pub at:       usize,
	/// Lines replaced.
	pub removed:  usize,
	/// Lines they became.
	pub inserted: usize,
}

/// One change in the document's log.
#[derive(Clone, Debug)]
pub enum Change {
	/// An edit (local, remote, disk reload, undo) against the previous text,
	/// with the lines each of its edits replaced — in order, each in the
	/// coordinates left by the ones before, so applying them one after the
	/// other follows the text.
	Edit(ChangeSet, SmallVec<[Splice; 2]>),
	/// A loaded chunk: `len` bytes appended at byte `at` (the old end).
	Append {
		/// The old end.
		at:     usize,
		/// Bytes appended.
		len:    usize,
		/// The old last line became these lines.
		splice: Splice,
	},
	/// The whole text was replaced without a mapping (a reopen with another
	/// encoding): views re-clamp.
	Reset,
}

/// Where a view stands relative to the document ([`Document::since`]).
pub enum Since<'a> {
	/// It already shows the current version.
	Current,
	/// The changes since its version, oldest first (with the version each
	/// produced).
	Changes(std::collections::vec_deque::Iter<'a, (u64, Change)>),
	/// Its version fell off the log: re-clamp everything.
	Lost,
}

/// A place in a [`Document`] that its edits move along with the text around it
/// ([`Document::hold`]), until this is dropped.
#[derive(Debug)]
pub struct Spot(Rc<Cell<Option<(usize, usize)>>>);

impl Spot {
	/// Its bytes in the document's text as it is now. `None` once the whole
	/// text was replaced ([`Document::reset`]).
	pub fn range(&self) -> Option<Range<usize>> {
		self.0.get().map(|(start, end)| start..end)
	}
}

/// The window-side replica of one open file (see the module docs).
pub struct Document {
	/// The text.
	pub text:    Rope,
	/// Undo history of this window's edits.
	pub history: History,
	/// What the file is and how it is stored.
	pub meta:    FileMeta,
	/// Local edit counter; bumped by every change (views compare it).
	pub version: u64,
	/// The last [`LOG`] changes with the version each produced.
	log:         VecDeque<(u64, Change)>,
	/// The places held ([`Self::hold`]).
	spots:       Vec<Weak<Cell<Option<(usize, usize)>>>>,
	/// The highlighter (`None`: plain text — no grammar applies, or the
	/// file is past the highlighting tier).
	highlight:   Option<Tracker>,
	/// Incremental tree-sitter syntax tree tracker (native targets, full tier).
	#[cfg(native)]
	ast:         Option<TreeTracker>,
	/// Cached AST query outputs for the current parsed tree version.
	#[cfg(native)]
	ast_cache:   RefCell<AstCache>,
	/// Wakes the window when background work for this document lands.
	waker:       Wake,
}

#[cfg(native)]
#[derive(Default)]
struct AstCache {
	version: Option<u64>,
	folds:   Option<Vec<FoldRange>>,
	outline: Option<Vec<OutlineSymbol>>,
}

#[cfg(native)]
impl AstCache {
	fn clear(&mut self) {
		self.version = None;
		self.folds = None;
		self.outline = None;
	}

	fn sync(&mut self, version: u64) {
		if self.version != Some(version) {
			self.clear();
			self.version = Some(version);
		}
	}
}

impl Document {
	/// A document over `text` described by `meta`; `waker` wakes the window
	/// when highlighting lands.
	pub fn new(text: Rope, meta: FileMeta, waker: &Wake) -> Self {
		let _span = tracing::debug_span!(
			"open_document",
			path = %meta.path,
			kind = ?meta.kind,
			bytes = meta.size
		)
		.entered();
		let tier = meta.tier();
		if tier != limits::Tier::Full {
			// The file view logs it for people at `info`.
			tracing::debug!(path = %meta.path, bytes = meta.size, ?tier, "document limits tier");
		}
		if meta.lossy {
			tracing::debug!(
				path = %meta.path,
				encoding = ?meta.stored,
				"invalid bytes replaced on decode"
			);
		}
		let highlight = meta.tier().highlight().then(|| {
			let wake = waker.clone();
			Tracker::start(meta.grammar(), snapshot(&text), move || wake.wake())
		});
		#[cfg(native)]
		let ast = meta.tier().folds().then(|| {
			let lang = TreeTracker::resolve_lang(meta.language.as_deref(), &meta.path);
			TreeTracker::start(lang, Some(meta.path.clone()), 0, text.snapshot(), waker.clone())
		});
		Self {
			text,
			history: History::new(),
			meta,
			version: 0,
			log: VecDeque::with_capacity(LOG),
			spots: Vec::new(),
			highlight,
			#[cfg(native)]
			ast,
			#[cfg(native)]
			ast_cache: RefCell::new(AstCache::default()),
			waker: waker.clone(),
		}
	}

	/// The window's waker (views hand it to their background work).
	pub const fn waker(&self) -> &Wake {
		&self.waker
	}

	/// Whether edits are refused.
	pub const fn read_only(&self) -> bool {
		self.meta.read_only.is_some()
	}

	/// The highlighter, when the text is highlighted.
	pub const fn highlight(&mut self) -> Option<&mut Tracker> {
		self.highlight.as_mut()
	}

	/// The highlighter, read-only.
	pub const fn highlighter(&self) -> Option<&Tracker> {
		self.highlight.as_ref()
	}

	/// The incremental tree-sitter tracker, when active (native targets, full
	/// tier).
	#[cfg(native)]
	pub const fn ast(&self) -> Option<&TreeTracker> {
		self.ast.as_ref()
	}

	/// The incremental tree-sitter tracker, mutable.
	#[cfg(native)]
	pub const fn ast_mut(&mut self) -> Option<&mut TreeTracker> {
		self.ast.as_mut()
	}

	/// Pulls finished background syntax trees into the document. Returns `true`
	/// when a newer syntax tree arrived.
	pub fn ast_pull(&mut self) -> bool {
		#[cfg(native)]
		{
			let updated = self.ast.as_mut().is_some_and(TreeTracker::pull);
			if updated {
				self.ast_cache.borrow_mut().clear();
			}
			updated
		}
		#[cfg(wasm)]
		{
			false
		}
	}

	/// The structural AST language inferred for this document, if any.
	pub fn ast_lang(&self) -> Option<Lang> {
		#[cfg(native)]
		{
			self.ast.as_ref().and_then(TreeTracker::lang)
		}
		#[cfg(wasm)]
		{
			TreeTracker::resolve_lang(self.meta.language.as_deref(), &self.meta.path)
		}
	}

	/// If this document's language uses an on-demand WebAssembly grammar that
	/// is not yet installed, returns that language.
	pub fn ast_missing_wasm_lang(&self) -> Option<Lang> {
		#[cfg(native)]
		{
			self.ast.as_ref().and_then(TreeTracker::missing_wasm_lang)
		}
		#[cfg(wasm)]
		{
			None
		}
	}

	/// Retries loading the document's grammar (e.g. after downloading a wasm
	/// grammar).
	pub fn ast_reload_grammar(&mut self) {
		#[cfg(native)]
		if let Some(ast) = &mut self.ast {
			self.ast_cache.borrow_mut().clear();
			ast.reload_grammar(self.version, &self.text);
		}
	}

	/// [`FileMeta::detect_interpreter`] over the loaded text: highlighting
	/// and the syntax tree switch to the language its interpreter line names.
	pub fn detect_interpreter(&mut self) {
		let end = self
			.text
			.floor_char(self.text.len().min(SHEBANG_HEAD_BYTES));
		let changed = self
			.meta
			.detect_interpreter(self.text.text(0..end).as_bytes());
		if !changed {
			return;
		}
		if let Some(highlight) = &mut self.highlight {
			highlight.set_grammar(self.meta.grammar());
		}
		#[cfg(native)]
		if let Some(ast) = &mut self.ast {
			let lang = TreeTracker::resolve_lang(self.meta.language.as_deref(), &self.meta.path);
			self.ast_cache.borrow_mut().clear();
			ast.set_lang(lang, self.version, &self.text);
		}
	}

	/// Borrows the cached AST fold ranges without cloning (zero allocations
	/// after the first query for the current version).
	pub fn with_ast_folds<R>(&self, f: impl FnOnce(Option<&[FoldRange]>) -> R) -> R {
		#[cfg(native)]
		{
			let Some(ast) = self.ast.as_ref() else {
				return f(None);
			};
			if ast.tree_at(self.version).is_none() {
				return f(None);
			}
			let mut cache = self.ast_cache.borrow_mut();
			cache.sync(self.version);
			if cache.folds.is_none() {
				cache.folds = ast.folds(self.version, &self.text);
			}
			f(cache.folds.as_deref())
		}
		#[cfg(wasm)]
		{
			f(None)
		}
	}

	/// Cached AST fold ranges when a fresh tree matches [`Self::version`].
	pub fn ast_folds(&self) -> Option<Vec<FoldRange>> {
		self.with_ast_folds(|folds| folds.map(<[FoldRange]>::to_vec))
	}

	/// Visits enclosing scope `(start_line, end_line)` pairs at 0-based `line`
	/// without heap allocation (for Sticky Scroll).
	pub fn for_each_ast_scope_line(&self, line: usize, visit: impl FnMut(usize, usize)) {
		#[cfg(native)]
		if let Some(ast) = self.ast.as_ref() {
			ast.for_each_scope_line(self.version, line, visit);
		}
		#[cfg(wasm)]
		{
			let _ = (line, visit);
		}
	}

	/// Returns the next strictly larger AST selection range for `range` when a
	/// fresh syntax tree is available.
	pub fn ast_expand(&self, range: Range<usize>) -> Option<Range<usize>> {
		#[cfg(native)]
		{
			self
				.ast
				.as_ref()?
				.expand_selection(self.version, &self.text, range)
		}
		#[cfg(wasm)]
		{
			let _ = range;
			None
		}
	}

	/// Enclosing structural scopes at 0-based `line` for Sticky Scroll and
	/// Symbol Breadcrumbs.
	pub fn ast_scopes(&self, line: usize) -> Vec<ScopeHeader> {
		#[cfg(native)]
		{
			self
				.ast
				.as_ref()
				.map_or_default(|ast| ast.enclosing_scopes(self.version, &self.text, line))
		}
		#[cfg(wasm)]
		{
			let _ = line;
			Vec::new()
		}
	}

	/// Cached hierarchical symbol outline when a fresh tree is available.
	pub fn ast_outline(&self) -> Option<Vec<OutlineSymbol>> {
		#[cfg(native)]
		{
			let ast = self.ast.as_ref()?;
			ast.tree_at(self.version)?;
			let mut cache = self.ast_cache.borrow_mut();
			cache.sync(self.version);
			if cache.outline.is_none() {
				cache.outline = ast.outline(self.version, &self.text);
			}
			cache.outline.clone()
		}
		#[cfg(wasm)]
		{
			None
		}
	}

	/// Borrows the pre-computed runnable targets without allocating.
	pub fn with_ast_runnables<R>(&self, f: impl FnOnce(&[Runnable]) -> R) -> R {
		#[cfg(native)]
		{
			let slice = self
				.ast
				.as_ref()
				.map_or(&[][..], |ast| ast.runnables_slice(self.version));
			f(slice)
		}
		#[cfg(wasm)]
		{
			f(&[])
		}
	}

	/// Cached runnable targets (tests, suites, benchmarks, main) when a fresh
	/// tree is available.
	pub fn ast_runnables(&self) -> Vec<Runnable> {
		self.with_ast_runnables(<[Runnable]>::to_vec)
	}

	/// Applies a local edit: the text changes, the history records it
	/// (coalescing typing runs), the highlighter learns the replaced lines.
	/// The caller tells its host ([`crate::CodeAction::Edited`]), which
	/// forwards it to its file service.
	pub fn apply(&mut self, tx: &Transaction) {
		let _span = tracing::trace_span!("edit_apply", version = self.version).entered();
		let before = self.text.snapshot();
		self.history.push(tx, &before);
		self.change(&before, &tx.changes);
	}

	/// Applies a change from elsewhere (another window, a disk reload, the
	/// hub's echo of another block), already transformed against this
	/// window's pending changes by the host's sync client. The history rebases
	/// over it, so undo keeps undoing only this window's edits.
	pub fn apply_remote(&mut self, changes: &ChangeSet) {
		tracing::debug!(version = self.version, "remote change applied");
		let before = self.text.snapshot();
		self.history.transform_all(changes);
		self.change(&before, changes);
	}

	/// Undoes the last local group and records the inverse like any edit;
	/// the caller forwards it to its host. Returns it (its `after`
	/// selections are the carets to restore).
	pub fn undo(&mut self) -> Option<Transaction> {
		let _span = tracing::trace_span!("undo").entered();
		let before = self.text.snapshot();
		let tx = self.history.undo(&mut self.text)?;
		self.record(&before, &tx.changes);
		Some(tx)
	}

	/// Redoes the last undone group (see [`Self::undo`]).
	pub fn redo(&mut self) -> Option<Transaction> {
		let _span = tracing::trace_span!("redo").entered();
		let before = self.text.snapshot();
		let tx = self.history.redo(&mut self.text)?;
		self.record(&before, &tx.changes);
		Some(tx)
	}

	/// Appends a loaded chunk (progressive loads paint before the end
	/// arrives); its leaves are shared, not copied.
	pub fn append(&mut self, chunk: Rope) {
		if chunk.is_empty() {
			return;
		}
		let _span = tracing::trace_span!("append_chunk", bytes = chunk.len()).entered();
		let at = self.text.len();
		let len = chunk.len();
		let old_last = self.text.len_lines() - 1;
		self.text.append(chunk);
		let new_last = self.text.len_lines() - 1;
		if let Some(tracker) = &mut self.highlight {
			tracker.edit(snapshot(&self.text), old_last, 1, new_last - old_last + 1);
		}
		#[cfg(native)]
		if let Some(ast) = &mut self.ast {
			ast.append(self.version + 1, at, old_last + 1, &self.text);
		}
		self.push(Change::Append {
			at,
			len,
			splice: Splice { at: old_last, removed: 1, inserted: new_last - old_last + 1 },
		});
	}

	/// Replaces the whole text without a mapping (reopened with another
	/// encoding); the history starts over.
	pub fn reset(&mut self, text: Rope) {
		tracing::debug!(bytes = text.len(), path = %self.meta.path, "document text replaced");
		let (old, new) = (self.text.len_lines(), text.len_lines());
		self.text = text;
		self.history = History::new();
		if let Some(tracker) = &mut self.highlight {
			tracker.edit(snapshot(&self.text), 0, old, new);
		}
		#[cfg(native)]
		if let Some(ast) = &mut self.ast {
			self.ast_cache.borrow_mut().clear();
			ast.reset(self.version + 1, &self.text);
		}
		for spot in self.spots.drain(..).filter_map(|spot| spot.upgrade()) {
			spot.set(None);
		}
		self.push(Change::Reset);
	}

	/// Holds the place of bytes `range`, however many edits follow. It never
	/// takes in text inserted at its end, so that text typed at a held caret
	/// comes after what goes in there.
	pub fn hold(&mut self, range: Range<usize>) -> Spot {
		let spot = Rc::new(Cell::new(Some((range.start, range.end))));
		self.spots.retain(|spot| spot.strong_count() > 0);
		self.spots.push(Rc::downgrade(&spot));
		Spot(spot)
	}

	/// The changes since `version` (a view's last shown version).
	pub fn since(&self, version: u64) -> Since<'_> {
		if version == self.version {
			return Since::Current;
		}
		match self.log.front() {
			// The first logged change produced `v`; it applies to `v - 1`.
			Some(&(first, _)) if version + 1 >= first && version < self.version => {
				let skip = (version + 1 - first) as usize;
				Since::Changes(self.log.range(skip..))
			},
			_ => Since::Lost,
		}
	}

	/// Applies `changes` to the text and records them.
	fn change(&mut self, before: &Rope, changes: &ChangeSet) {
		changes.apply(&mut self.text);
		self.record(before, changes);
	}

	/// Tells the highlighter which lines `changes` (already applied to the
	/// text, against `before`) replaced — edit by edit, so carets far apart
	/// never invalidate the lines between — lexes short edited lines at
	/// once (the typed token is colored in the same frame), and logs them.
	fn record(&mut self, before: &Rope, changes: &ChangeSet) {
		let splices = splices(before, changes);
		if let Some(tracker) = &mut self.highlight {
			let lines = snapshot(&self.text);
			for s in &splices {
				tracker.edit(Arc::clone(&lines), s.at, s.removed, s.inserted);
			}
			for s in &splices {
				if s.inserted > LEX_NOW_LINES {
					continue;
				}
				for line in s.at..s.at + s.inserted {
					if self.text.line_range(line).len() <= LEX_NOW_BYTES {
						tracker.lex_now(line, &self.text.line(line));
					}
				}
			}
		}
		#[cfg(native)]
		if let Some(ast) = &mut self.ast {
			ast.edit(self.version + 1, before, &self.text, changes);
		}
		self.spots.retain(|spot| {
			let Some(spot) = spot.upgrade() else {
				return false;
			};
			let moved = |at| changes.map(at, Bias::Before);
			spot.set(spot.get().map(|(start, end)| (moved(start), moved(end))));
			true
		});
		self.push(Change::Edit(changes.clone(), splices));
	}

	/// Bumps the version and logs `change` under it.
	fn push(&mut self, change: Change) {
		self.version += 1;
		if self.log.len() == LOG {
			self.log.pop_front();
		}
		self.log.push_back((self.version, change));
	}
}

/// The lines each edit of `changes` (against `before`) replaced, in order,
/// each shifted by the line counts the ones before changed.
pub fn splices(before: &Rope, changes: &ChangeSet) -> SmallVec<[Splice; 2]> {
	let mut out = SmallVec::new();
	let mut shift = 0isize;
	for e in changes.edits() {
		let at = before.byte_to_line(e.range.start);
		let end = before.byte_to_line(e.range.end);
		let removed = end - at + 1;
		let inserted = 1 + lines::count(e.text.as_bytes());
		out.push(Splice { at: (at as isize + shift) as usize, removed, inserted });
		shift += inserted as isize - removed as isize;
	}
	out
}

/// A rope snapshot as the highlighter's line source.
fn snapshot(text: &Rope) -> Arc<dyn Lines> {
	Arc::new(RopeLines(text.snapshot()))
}

/// [`Lines`] over an immutable rope snapshot.
struct RopeLines(Rope);

impl Lines for RopeLines {
	fn len(&self) -> usize {
		self.0.len_lines()
	}

	fn line(&self, i: usize, out: &mut String) {
		out.clear();
		out.push_str(&self.0.line(i));
	}
}

/// The byte range of lines `lines` in `text`, terminators excluded at the
/// end (for views that show a sub-range: inline code blocks).
pub fn lines_range(text: &Rope, lines: Range<usize>) -> Range<usize> {
	let last = lines.end.saturating_sub(1).max(lines.start);
	text.line_to_byte(lines.start)..text.line_range(last).end
}
