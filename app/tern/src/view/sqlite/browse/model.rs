//! A lazy model over one query's rows (DB4S `SqliteTableModel` with its
//! `RowLoader`): the Browse Data grid's and the Execute SQL results'.
//!
//! [`QueryModel::start`] runs a query on the block's engine: the first
//! page, then the row count. The grid asks for the rows it mounts
//! ([`QueryModel::need`]); pages of `chunk` rows centered on them load
//! in the background (DB4S `triggerCacheLoad`), so a table of millions
//! of rows costs what is on screen. The count goes Unknown → Partial
//! (rows seen so far) → Complete, clipped at the rows limit. Starting
//! again bumps the model's generation and tells the engine
//! ([`Engine::stale`]), so stale fetches give up without touching the
//! database; with `keep` the old
//! rows stay on screen until the new first page replaces them (a refetch
//! after an edit does not flash skeletons).
//!
//! [`QueryModel::cell`] shows a value the DB4S way: `NULL`/`BLOB` text
//! from the settings, text past the symbol limit cut with ` ...`, numbers
//! right-aligned by column affinity, image thumbnails when the preview
//! setting is on (decoded by the engine, registered with the UI by
//! [`QueryModel::take_thumbs`]).

use std::{
	borrow::Cow,
	collections::{HashMap, VecDeque},
	ops::Range,
	sync::atomic::{AtomicU32, Ordering},
	time::Duration,
};

use smallvec::SmallVec;
use stencil_db::sqlite::{
	Class, ObjectId, Value, data,
	ops::{Engine, Failed, Op, Page, Reply, Thumb, Ticket},
	rows::RowCache,
};
use stencil_kit::grid::{Cell, CellKind, GridModel, Header};
use stencil_ui::{
	Document, ImageKey, NodeId,
	gfx::{ImageData, ImageFormat},
};
use web_time::Instant;

use super::super::Inbox;
use crate::settings::sqlite::SqliteSettings;

/// The next model's id (the engine tells models' paged reads apart by it).
static NEXT_MODEL: AtomicU32 = AtomicU32::new(1);

/// Rows of a fresh start's first page the engine sends ahead of the rest
/// (a screenful and more), so they show before the whole page is read.
const AHEAD: u64 = 256;

/// Most decoded thumbnail GPU images retained per [`QueryModel`] at once.
const MAX_THUMBS: usize = 256;

/// How sure the model is of its row count (DB4S `RowCount`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowCount {
	/// Nothing known yet ("determining row count…").
	Unknown,
	/// At least this many rows (pages arrived before the count did).
	Partial(usize),
	/// Exactly this many rows (before the rows limit).
	Complete(usize),
}

/// How cells read: the Data Browser preferences that change the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
	/// Longest text shown before it is cut with ` ...` (DB4S `symbol_limit`).
	pub symbol_limit:  usize,
	/// What a `NULL` reads as.
	pub null_text:     String,
	/// What binary data reads as.
	pub blob_text:     String,
	/// Images show as thumbnails.
	pub image_preview: bool,
}

impl Display {
	/// Whether these settings give the same painted text and thumbnails.
	pub fn matches(&self, settings: &SqliteSettings) -> bool {
		self.symbol_limit
			== usize::try_from(settings.symbol_limit)
				.unwrap_or(usize::MAX)
				.max(1)
			&& self.null_text == settings.null_text
			&& self.blob_text == settings.blob_text
			&& self.image_preview == settings.image_preview
	}

	/// The display `settings` ask for.
	pub fn of(settings: &SqliteSettings) -> Self {
		Self {
			symbol_limit:  usize::try_from(settings.symbol_limit)
				.unwrap_or(usize::MAX)
				.max(1),
			null_text:     settings.null_text.clone(),
			blob_text:     settings.blob_text.clone(),
			image_preview: settings.image_preview,
		}
	}
}

impl Default for Display {
	fn default() -> Self {
		Self {
			symbol_limit:  5000,
			null_text:     String::from("NULL"),
			blob_text:     String::from("BLOB"),
			image_preview: false,
		}
	}
}

/// What a model shows: the query and how to page it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
	/// The `SELECT` paged through.
	pub sql:       String,
	/// The count query; `None` counts `sql` itself (`SELECT COUNT(*) FROM
	/// (sql)`, or by stepping for `PRAGMA`/`EXPLAIN`).
	pub count_sql: Option<String>,
	/// The relation `sql` shows every row of, unfiltered (the engine may
	/// know its count without counting).
	pub whole:     Option<ObjectId>,
	/// Leading values per row that are not columns (1 for the browse
	/// query's rowid, 0 for a plain query).
	pub offset:    usize,
	/// The text encoding to decode through (a table's setting).
	pub encoding:  Option<&'static encoding_rs::Encoding>,
	/// Rows per page (DB4S `db/prefetchsize`).
	pub chunk:     usize,
	/// Rows shown at most (DB4S `databrowser/rows_limit`, the
	/// `rows_limit` setting); past it the record label says "clipped".
	pub limit:     usize,
	/// Each column's storage class by affinity (numbers right-align);
	/// shorter than the columns (or empty): the value's own class decides.
	pub affinity:  Vec<Option<Class>>,
	/// Decode image thumbnails (the preview setting).
	pub thumbs:    bool,
}

impl Source {
	fn paging(settings: &SqliteSettings) -> (usize, usize, bool) {
		(
			usize::try_from(settings.prefetch)
				.unwrap_or(usize::MAX)
				.max(1),
			settings.rows_limit.max(1),
			settings.image_preview,
		)
	}

	/// A source paging `sql` with the defaults `settings` give.
	pub fn new(sql: String, settings: &SqliteSettings) -> Self {
		let (chunk, limit, thumbs) = Self::paging(settings);
		Self {
			sql,
			count_sql: None,
			whole: None,
			offset: 0,
			encoding: None,
			chunk,
			limit,
			affinity: Vec::new(),
			thumbs,
		}
	}
}

/// A page on its way.
struct Fetch {
	/// The rows asked for.
	range:  Range<usize>,
	/// Its op.
	ticket: Ticket,
}

/// One query's rows for a grid; see the module docs.
pub struct QueryModel {
	/// Its id with the engine.
	model:          u32,
	/// What it shows.
	source:         Option<Source>,
	/// The current generation (older paged reads are stale).
	generation:     u64,
	/// Column names (from the first page).
	columns:        Vec<String>,
	/// Declared types.
	decltypes:      Vec<Option<String>>,
	/// Loaded rows (each with `source.offset` leading values).
	cache:          RowCache<Vec<Value>>,
	/// The thumbnails of each loaded row's cells: (value in row, key).
	thumb_of:       RowCache<Vec<(usize, u64)>>,
	/// While a restart keeps the old rows on screen, their count. A count
	/// arriving for the new query belongs to `count`, even before its page.
	kept_count:     Option<RowCount>,
	/// The row count.
	count:          Option<RowCount>,
	/// Pages in flight.
	fetches:        Vec<Fetch>,
	/// A small ready page was consumed during grid binding; the ordinary
	/// poll must still publish it to the other consumers.
	grid_landed:    bool,
	/// First mounted row at the last page request, for directional read-ahead.
	last_view:      Option<usize>,
	/// The count in flight.
	counting:       Option<Ticket>,
	/// Every row is wanted once the count is known.
	want_all:       bool,
	/// The last failure.
	error:          Option<String>,
	/// Thumbnails decoded, waiting for the UI.
	new_thumbs:     Vec<(u64, Thumb)>,
	/// Registered thumbnails by key.
	thumbs:         HashMap<u64, ImageKey>,
	/// Insertion order of [`Self::thumbs`] for bounded eviction.
	thumb_order:    VecDeque<u64>,
	/// Uploaded thumbnail images awaiting UI release after a clear/reset.
	retired_thumbs: Vec<ImageKey>,
	/// When the query started.
	started:        Option<Instant>,
	/// Time to the first page.
	first_page:     Option<Duration>,
	/// Bumped whenever rows, columns or the count change.
	seq:            u64,
	/// Sorted disjoint row runs since the grid's last refresh. `None`
	/// requires a full refresh (and tracks no ranges while inactive).
	grid_rows:      Option<SmallVec<[Range<usize>; 2]>>,
}

impl Default for QueryModel {
	fn default() -> Self {
		Self {
			model:          NEXT_MODEL.fetch_add(1, Ordering::Relaxed),
			source:         None,
			generation:     0,
			columns:        Vec::new(),
			decltypes:      Vec::new(),
			cache:          RowCache::default(),
			thumb_of:       RowCache::default(),
			kept_count:     None,
			count:          None,
			fetches:        Vec::new(),
			grid_landed:    false,
			last_view:      None,
			counting:       None,
			want_all:       false,
			error:          None,
			new_thumbs:     Vec::new(),
			thumbs:         HashMap::new(),
			thumb_order:    VecDeque::new(),
			retired_thumbs: Vec::new(),
			started:        None,
			first_page:     None,
			seq:            0,
			grid_rows:      None,
		}
	}
}

impl QueryModel {
	/// An empty model (no query).
	pub fn new() -> Self {
		Self::default()
	}

	/// Shows `source`'s rows: drops what is in flight (the engine skips
	/// the older generation's queued reads), then loads the first page and
	/// counts. With `keep`, the rows shown stay until the first page
	/// arrives.
	pub fn start(&mut self, db: &dyn Engine, source: Source, keep: bool) {
		self.generation += 1;
		let generation = self.generation;
		db.stale(self.model, generation);
		self.fetches.clear();
		self.grid_landed = false;
		self.last_view = None;
		self.counting = None;
		self.want_all = false;
		self.error = None;
		self.first_page = None;
		self.started = Some(Instant::now());
		if keep
			&& self
				.source
				.as_ref()
				.is_some_and(|s| s.offset == source.offset)
		{
			self.kept_count = Some(self.count());
		} else {
			self.cache.clear();
			self.thumb_of.clear();
			self.new_thumbs.clear();
			self
				.retired_thumbs
				.extend(self.thumbs.drain().map(|(_, key)| key));
			self.thumb_order.clear();
			self.kept_count = None;
			self.columns.clear();
			self.decltypes.clear();
		}
		self.count = None;
		self.invalidate_grid();
		let first = 0..db.chunk(source.chunk);
		tracing::debug!(generation, keep, chunk = first.end, "browse query started");
		self.source = Some(source);
		// Rows kept on screen are replaced by the whole page at once, never
		// by its first rows with the rest gone.
		let ahead = self.kept_count.is_none().then_some(AHEAD);
		self.fetch(db, first, ahead);
		self.count_rows(db);
		self.seq += 1;
	}

	/// Forgets the query (nothing shows); `db`, when given, skips its
	/// queued reads. Uploaded thumbnail keys are queued for release on the
	/// next [`Self::take_thumbs`] or [`Self::release_thumbs`].
	pub fn clear(&mut self, db: Option<&dyn Engine>) {
		let generation = self.generation + 1;
		if let Some(db) = db {
			db.stale(self.model, generation);
		}
		let mut retired_thumbs = std::mem::take(&mut self.retired_thumbs);
		retired_thumbs.extend(self.thumbs.drain().map(|(_, key)| key));
		*self = Self {
			model: self.model,
			generation,
			retired_thumbs,
			seq: self.seq + 1,
			..Self::default()
		};
	}

	/// Releases every thumbnail GPU image uploaded for this model on `owner`.
	pub fn release_thumbs(&mut self, ui: &mut Document, owner: NodeId) {
		for key in self
			.retired_thumbs
			.drain(..)
			.chain(self.thumbs.drain().map(|(_, key)| key))
		{
			ui.release_image_for(owner, key);
		}
		self.thumb_order.clear();
	}

	/// Applies paging/thumbnail preferences to an already-running query.
	pub fn sync_paging(&mut self, db: &dyn Engine, settings: &SqliteSettings) {
		let Some(source) = self.source.as_mut() else {
			return;
		};
		let paging = Source::paging(settings);
		if (source.chunk, source.limit, source.thumbs) != paging {
			(source.chunk, source.limit, source.thumbs) = paging;
			let updated = source.clone();
			self.start(db, updated, true);
		}
	}

	/// Repaint every mounted row on the next grid sync. Does not advance
	/// `seq`: other readers did not acquire different data.
	pub fn invalidate_grid(&mut self) {
		self.grid_rows = None;
	}

	/// The grid needs a full refresh, even if the data sequence is unchanged.
	pub fn grid_invalidated(&self) -> bool {
		self.grid_rows.is_none()
	}

	/// Takes this grid's damage without consuming any other reader's sequence.
	pub fn take_grid_rows(&mut self) -> Option<SmallVec<[Range<usize>; 2]>> {
		self.grid_rows.replace(SmallVec::new())
	}

	fn dirty_rows(&mut self, mut rows: Range<usize>) {
		let Some(runs) = &mut self.grid_rows else {
			return;
		};
		if rows.is_empty() {
			return;
		}
		let first = runs.partition_point(|run| run.end < rows.start);
		let past = first + runs[first..].partition_point(|run| run.start <= rows.end);
		if first == past {
			runs.insert(first, rows);
		} else {
			rows.start = rows.start.min(runs[first].start);
			rows.end = rows.end.max(runs[past - 1].end);
			runs[first] = rows;
			runs.drain(first + 1..past);
		}
	}

	/// Queues the count.
	fn count_rows(&mut self, db: &dyn Engine) {
		let Some(source) = &self.source else {
			return;
		};
		self.counting = Some(db.submit(Op::Count {
			model:      self.model,
			generation: self.generation,
			sql:        source.sql.clone(),
			count_sql:  source.count_sql.clone(),
			whole:      source.whole.clone(),
		}));
	}

	/// Queues a page of `range`, its first `ahead` rows sent ahead when
	/// given.
	fn fetch(&mut self, db: &dyn Engine, range: Range<usize>, ahead: Option<u64>) {
		let Some(source) = &self.source else {
			return;
		};
		if range.is_empty() {
			return;
		}
		let ticket = db.submit(Op::Page {
			model: self.model,
			generation: self.generation,
			sql: source.sql.clone(),
			start: u64::try_from(range.start).unwrap_or(u64::MAX),
			asked: u64::try_from(range.len()).unwrap_or(u64::MAX),
			lead: u32::try_from(source.offset).unwrap_or(u32::MAX),
			encoding: source.encoding.map(|e| e.name().to_owned()),
			thumbs: source.thumbs,
			ahead,
		});
		tracing::debug!(start = range.start, rows = range.len(), "browse page queued");
		self.fetches.push(Fetch { range, ticket });
	}

	/// Takes landed pages and the count from `inbox`; whether anything
	/// changed.
	pub fn poll(&mut self, inbox: &mut Inbox) -> bool {
		std::mem::take(&mut self.grid_landed) | self.take_replies(inbox)
	}

	/// Use a completed viewport-sized read as soon as the grid asks for its
	/// rows, rather than waiting for the next poll to replace the skeletons.
	/// Never waits for a read or moves bulk, count or replacement work into
	/// input. Whether rows landed (the grid then wants a refresh).
	pub(in crate::view::sqlite) fn bind_ready(
		&mut self,
		db: Option<&dyn Engine>,
		inbox: &mut Inbox,
	) -> bool {
		let [fetch] = self.fetches.as_slice() else {
			return false;
		};
		if fetch.range.len() as u64 > AHEAD
			|| self.counting.is_some()
			|| self.kept_count.is_some()
			|| !matches!(self.count, Some(RowCount::Complete(_)))
		{
			return false;
		}
		let Some(db) = db.filter(|db| !db.busy()) else {
			return false;
		};
		inbox.fill(db);
		let landed = self.take_replies(inbox);
		self.grid_landed |= landed;
		landed
	}

	fn take_replies(&mut self, inbox: &mut Inbox) -> bool {
		let mut changed = false;
		let parts: Vec<Page> = self
			.fetches
			.iter()
			.flat_map(|fetch| inbox.take_parts(fetch.ticket))
			.collect();
		for part in parts {
			changed = true;
			self.land(part);
		}
		let mut i = 0;
		while i < self.fetches.len() {
			let Some(reply) = inbox.take_ticket(self.fetches[i].ticket) else {
				i += 1;
				continue;
			};
			self.fetches.remove(i);
			changed = true;
			match reply {
				Reply::Paged(Ok(page)) => self.land(page),
				Reply::Paged(Err(Failed::Sql(message))) => {
					tracing::warn!("browse page failed");
					self.error = Some(message);
				},
				Reply::Paged(Err(Failed::Stale)) => {},
				other => tracing::warn!(?other, "a page got an unexpected reply"),
			}
		}
		if let Some(reply) = inbox.take(&mut self.counting) {
			changed = true;
			let Reply::Counted(result) = reply else {
				tracing::warn!(?reply, "the count got an unexpected reply");
				return changed;
			};
			match result {
				Ok(n) => {
					tracing::debug!(rows = n, "browse count landed");
					self.count = Some(RowCount::Complete(usize::try_from(n).unwrap_or(usize::MAX)));
					self.seq += 1;
				},
				Err(Failed::Sql(message)) => {
					tracing::warn!("browse count failed");
					self.error = Some(message);
				},
				Err(Failed::Stale) => {},
			}
		}
		changed
	}

	/// Puts a page in the cache.
	fn land(&mut self, page: Page) {
		if self.kept_count.take().is_some() {
			self.cache.clear();
			self.thumb_of.clear();
			self.new_thumbs.clear();
			self
				.retired_thumbs
				.extend(self.thumbs.drain().map(|(_, key)| key));
			self.thumb_order.clear();
			self.invalidate_grid();
		}
		if self.first_page.is_none() {
			self.first_page = self.started.map(|s| s.elapsed());
		}
		if self.columns != page.columns || self.decltypes != page.decltypes {
			self.columns = page.columns;
			self.decltypes = page.decltypes;
			self.invalidate_grid();
		}
		let start = usize::try_from(page.start).unwrap_or(usize::MAX);
		let end = start + page.rows.len();
		let mut thumb_of: Vec<Vec<(usize, u64)>> = vec![Vec::new(); page.rows.len()];
		for (row, col, key) in page.thumb_of {
			let (row, col) = (usize::try_from(row), usize::try_from(col));
			if let (Ok(row), Ok(col)) = (row, col)
				&& let Some(cells) = thumb_of.get_mut(row)
			{
				cells.push((col, key));
			}
		}
		for (i, (row, thumbs)) in page.rows.into_iter().zip(thumb_of).enumerate() {
			self.cache.set(start + i, row);
			self.thumb_of.set(start + i, thumbs);
		}
		self.new_thumbs.extend(page.thumbs);
		self.dirty_rows(start..end);
		self.count = Some(match self.count {
			// The data ended in this page, whatever an older count said.
			_ if page.end => RowCount::Complete(end),
			Some(RowCount::Complete(n)) => RowCount::Complete(n),
			Some(RowCount::Partial(n)) => RowCount::Partial(n.max(end)),
			Some(RowCount::Unknown) | None => RowCount::Partial(end),
		});
		self.seq += 1;
	}

	/// Registers decoded thumbnails with the UI owned by `owner` (call from a
	/// sync) and releases any thumbnails retired by a clear/reset or past
	/// [`MAX_THUMBS`].
	pub fn take_thumbs(&mut self, ui: &mut Document, owner: NodeId) -> bool {
		for key in self.retired_thumbs.drain(..) {
			ui.release_image_for(owner, key);
		}
		if self.new_thumbs.is_empty() {
			return false;
		}
		for (hash, thumb) in self.new_thumbs.drain(..) {
			if let std::collections::hash_map::Entry::Vacant(slot) = self.thumbs.entry(hash) {
				let key = ui.add_image_for(owner, ImageData {
					width:  thumb.width,
					height: thumb.height,
					format: ImageFormat::Rgba8Premul,
					bytes:  thumb.bytes,
				});
				slot.insert(key);
				self.thumb_order.push_back(hash);
			} else if let Some(pos) = self.thumb_order.iter().position(|&h| h == hash) {
				self.thumb_order.remove(pos);
				self.thumb_order.push_back(hash);
			}
		}
		while self.thumbs.len() > MAX_THUMBS {
			let Some(oldest) = self.thumb_order.pop_front() else {
				break;
			};
			if let Some(key) = self.thumbs.remove(&oldest) {
				ui.release_image_for(owner, key);
			}
		}
		self.seq += 1;
		true
	}

	/// Loads what is missing around `rows` (the rows a grid mounts).
	pub fn need(&mut self, db: &dyn Engine, rows: Range<usize>) {
		let Some(source) = &self.source else {
			return;
		};
		if self.kept_count.is_some() {
			return;
		}
		let total = match self.count {
			Some(RowCount::Complete(n)) => Some(n.min(source.limit)),
			_ => None,
		};
		let chunk = db.chunk(source.chunk);
		if rows.is_empty() {
			return;
		}
		let previous = self.last_view.replace(rows.start);
		if let Some(page) = self.cache.needed(rows.clone(), chunk, total).or_else(|| {
			if !self.fetches.is_empty() {
				return None;
			}
			self.cache.prefetch(rows.clone(), previous?, chunk, total?)
		}) {
			if !self.fetches.is_empty() {
				let missing = self.cache.missing(rows);
				if self
					.fetches
					.iter()
					.any(|f| f.range.start <= missing.start && missing.end <= f.range.end)
				{
					return;
				}
			}
			self.fetch(db, page, None);
			return;
		}
		// Mounted rows whose data stays in RowCache may still miss thumbnails
		// evicted past MAX_THUMBS: reload only those visible rows' thumbnails
		// without restarting the query.
		if source.thumbs
			&& let Some(missing) = self.missing_thumb_range(rows)
			&& !self
				.fetches
				.iter()
				.any(|f| f.range.start <= missing.start && missing.end <= f.range.end)
		{
			self.fetch(db, missing, None);
		}
	}

	/// Smallest sub-range of `rows` that has a cached `thumb_of` entry whose
	/// GPU image was evicted from `thumbs` and is not already queued in
	/// `new_thumbs`.
	fn missing_thumb_range(&self, rows: Range<usize>) -> Option<Range<usize>> {
		let mut first = None;
		let mut last = 0;
		for r in rows {
			let Some(cells) = self.thumb_of.get(r) else {
				continue;
			};
			let missing = cells.iter().any(|(_, hash)| {
				!self.thumbs.contains_key(hash)
					&& !self.new_thumbs.iter().any(|(pending, _)| pending == hash)
			});
			if missing {
				first.get_or_insert(r);
				last = r;
			}
		}
		first.map(|start| start..last + 1)
	}

	/// Loads every row (DB4S `completeCache`): select all, copy all, plot.
	pub fn load_all(&mut self, db: &dyn Engine) {
		let Some(source) = &self.source else {
			return;
		};
		let (None, Some(RowCount::Complete(n))) = (self.kept_count, self.count) else {
			self.want_all = true;
			return;
		};
		let total = n.min(source.limit);
		let mut gaps = Vec::new();
		let mut at = 0;
		for run in self.cache.runs() {
			if run.start > at {
				gaps.push(at..run.start.min(total));
			}
			at = at.max(run.end);
		}
		if at < total {
			gaps.push(at..total);
		}
		let chunk = db.chunk(total.max(1));
		for gap in gaps.into_iter().filter(|g| !g.is_empty()) {
			if self
				.fetches
				.iter()
				.any(|f| f.range.start <= gap.start && gap.end <= f.range.end)
			{
				continue;
			}
			let mut at = gap.start;
			while at < gap.end {
				let end = gap.end.min(at + chunk);
				self.fetch(db, at..end, None);
				at = end;
			}
		}
	}

	/// After [`QueryModel::poll`]: starts what waited for the count.
	pub fn follow_up(&mut self, db: &dyn Engine) {
		if self.want_all
			&& self.kept_count.is_none()
			&& matches!(self.count, Some(RowCount::Complete(_)))
		{
			self.want_all = false;
			self.load_all(db);
		}
	}

	/// Whether jobs are in flight.
	pub const fn busy(&self) -> bool {
		self.grid_landed || !self.fetches.is_empty() || self.counting.is_some()
	}

	/// The last failure (SQLite's message).
	pub fn error(&self) -> Option<&str> {
		self.error.as_deref()
	}

	/// Whether a query is shown.
	pub const fn is_started(&self) -> bool {
		self.source.is_some()
	}

	/// What it shows.
	pub const fn source(&self) -> Option<&Source> {
		self.source.as_ref()
	}

	/// The rows a grid shows: the count clipped at the rows limit (rows
	/// seen so far while counting).
	pub fn rows(&self) -> usize {
		let limit = self.source.as_ref().map_or(usize::MAX, |s| s.limit);
		match self.count() {
			RowCount::Complete(n) | RowCount::Partial(n) => n.min(limit),
			RowCount::Unknown => 0,
		}
	}

	/// How sure the count is.
	pub fn count(&self) -> RowCount {
		self.kept_count.or(self.count).unwrap_or(RowCount::Unknown)
	}

	/// Whether the rows limit cut the rows shown.
	pub fn clipped(&self) -> bool {
		let limit = self.source.as_ref().map_or(usize::MAX, |s| s.limit);
		matches!(self.count(), RowCount::Complete(n) if n > limit)
	}

	/// Whether every row shown is loaded.
	pub fn complete(&self) -> bool {
		matches!(self.count(), RowCount::Complete(_)) && self.cache.loaded() >= self.rows()
	}

	/// The column names.
	pub fn columns(&self) -> &[String] {
		let offset = self.offset().min(self.columns.len());
		&self.columns[offset..]
	}

	/// The columns' declared types.
	pub fn decltypes(&self) -> &[Option<String>] {
		let offset = self.offset().min(self.decltypes.len());
		&self.decltypes[offset..]
	}

	/// Leading values per row that are not columns.
	pub fn offset(&self) -> usize {
		self.source.as_ref().map_or_default(|s| s.offset)
	}

	/// Row `r` with its leading values, if loaded.
	pub fn row(&self, r: usize) -> Option<&[Value]> {
		self.cache.get(r).map(Vec::as_slice)
	}

	/// Row `r`'s leading value `i` (the browse rowid is 0).
	pub fn lead(&self, r: usize, i: usize) -> Option<&Value> {
		self.cache.get(r)?.get(i)
	}

	/// Column `c` of row `r`, if loaded.
	pub fn value(&self, r: usize, c: usize) -> Option<&Value> {
		self.cache.get(r)?.get(self.offset() + c)
	}

	/// The loaded rows.
	pub const fn cache(&self) -> &RowCache<Vec<Value>> {
		&self.cache
	}

	/// Bumped whenever what it shows changed.
	pub const fn seq(&self) -> u64 {
		self.seq
	}

	/// Time from the start to the first page.
	pub const fn first_page(&self) -> Option<Duration> {
		self.first_page
	}

	/// Sets column `c` of row `r` (an edit shown before the refetch).
	pub fn set_value(&mut self, r: usize, c: usize, value: Value) {
		let offset = self.offset();
		if let Some(slot) = self
			.cache
			.get_mut(r)
			.and_then(|row| row.get_mut(offset + c))
		{
			*slot = value;
			if let Some(thumbs) = self.thumb_of.get_mut(r) {
				thumbs.retain(|(col, _)| *col != offset + c);
			}
			self.dirty_rows(r..r + 1);
			self.seq += 1;
		}
	}

	/// Sets row `r`'s leading value `i` (a new rowid after a key edit).
	pub fn set_lead(&mut self, r: usize, i: usize, value: Value) {
		if let Some(slot) = self.cache.get_mut(r).and_then(|row| row.get_mut(i)) {
			*slot = value;
			self.dirty_rows(r..r + 1);
			self.seq += 1;
		}
	}

	/// A local edit changes the count of the rows it edited, not the
	/// count already received for a query about to replace them.
	fn set_visible_count(&mut self, count: RowCount) {
		if let Some(kept) = &mut self.kept_count {
			*kept = count;
		} else {
			self.count = Some(count);
		}
	}

	/// Inserts `row` at `r` (a new record), counting it.
	pub fn insert_row(&mut self, r: usize, row: Vec<Value>) {
		self.invalidate_grid();
		self.cache.insert(r, row);
		self.thumb_of.insert(r, Vec::new());
		self.set_visible_count(match self.count() {
			RowCount::Complete(n) => RowCount::Complete(n + 1),
			RowCount::Partial(n) => RowCount::Partial(n + 1),
			RowCount::Unknown => RowCount::Partial(r + 1),
		});
		self.seq += 1;
	}

	/// Removes row `r` (a deleted record), uncounting it.
	pub fn erase_row(&mut self, r: usize) {
		self.invalidate_grid();
		self.cache.erase(r);
		self.thumb_of.erase(r);
		self.set_visible_count(match self.count() {
			RowCount::Complete(n) => RowCount::Complete(n.saturating_sub(1)),
			RowCount::Partial(n) => RowCount::Partial(n.saturating_sub(1)),
			RowCount::Unknown => RowCount::Unknown,
		});
		self.seq += 1;
	}

	/// Column `c`'s class by affinity, when the source gives one.
	pub fn affinity(&self, c: usize) -> Option<Class> {
		self
			.source
			.as_ref()
			.and_then(|s| s.affinity.get(c).copied().flatten())
	}

	/// Whether column `c`'s value in row `r` shows as binary.
	pub fn is_binary(&self, r: usize, c: usize) -> bool {
		let encoding = self.source.as_ref().and_then(|s| s.encoding);
		self
			.value(r, c)
			.is_some_and(|v| data::value_is_binary(v, encoding))
	}

	/// Cell (`r`, `c`) as the grid shows it (see the module docs).
	pub fn cell<'a>(&'a self, display: &'a Display, r: usize, c: usize) -> Cell<'a> {
		let value = self.value(r, c);
		let ordinary_kind = || match self.affinity(c).or_else(|| value.map(Value::class)) {
			Some(Class::Integer | Class::Real) => CellKind::Number,
			_ => CellKind::Plain,
		};
		let Some(value) = value else {
			return Cell::loading(ordinary_kind());
		};
		let encoding = self.source.as_ref().and_then(|s| s.encoding);
		match value {
			Value::Null => Cell::new(display.null_text.as_str(), CellKind::Absent),
			v if data::value_is_binary(v, encoding) => {
				let mut cell = Cell::new(display.blob_text.as_str(), CellKind::Binary);
				if display.image_preview {
					let at = self.offset() + c;
					cell.image = self
						.thumb_of
						.get(r)
						.and_then(|cells| cells.iter().find(|(col, _)| *col == at))
						.and_then(|(_, key)| self.thumbs.get(key))
						.copied();
				}
				cell
			},
			v => Cell::new(truncated(v.display_text(), display.symbol_limit), ordinary_kind()),
		}
	}

	/// The full text an inline editor starts from.
	pub fn edit_text(&self, r: usize, c: usize) -> Cow<'_, str> {
		self.value(r, c).map_or(Cow::Borrowed(""), Value::text)
	}
}

/// `text` cut after `limit` characters with ` ...` (DB4S's symbol limit).
pub fn truncated(text: Cow<'_, str>, limit: usize) -> Cow<'_, str> {
	match text.char_indices().nth(limit) {
		Some((at, _)) => Cow::Owned(format!("{} ...", &text[..at])),
		None => text,
	}
}

/// A read-only grid model over a [`QueryModel`] (the Execute SQL results).
pub struct Plain<'a> {
	/// The rows.
	pub model:   &'a QueryModel,
	/// How cells read.
	pub display: &'a Display,
}

impl GridModel for Plain<'_> {
	fn rows(&self) -> usize {
		self.model.rows()
	}

	fn columns(&self) -> usize {
		self.model.columns().len()
	}

	fn header(&self, col: usize) -> Header<'_> {
		Header::new(self.model.columns().get(col).map_or_default(String::as_str))
	}

	fn cell(&self, row: usize, col: usize) -> Cell<'_> {
		self.model.cell(self.display, row, col)
	}

	fn edit_mode(&self, _row: usize, _col: usize) -> stencil_kit::grid::EditMode {
		stencil_kit::grid::EditMode::ReadOnly
	}

	fn edit_text(&self, row: usize, col: usize) -> Cow<'_, str> {
		self.model.edit_text(row, col)
	}
}

#[cfg(test)]
mod tests {
	use stencil_db::sqlite::{Class, Db, Value};

	use super::{CellKind, Display, QueryModel, RowCount, Source, truncated};
	use crate::view::sqlite::{Inbox, memory_db};

	/// A memory database with `n` rows in `t(a)`.
	fn db(n: usize) -> Db {
		memory_db(&format!(
			"CREATE TABLE t(a); WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE \
			 i<{n}) INSERT INTO t SELECT i FROM c;"
		))
	}

	fn source(chunk: usize) -> Source {
		Source {
			sql: String::from("SELECT rowid, a FROM t"),
			count_sql: None,
			whole: None,
			offset: 1,
			encoding: None,
			chunk,
			limit: 10_000_000,
			affinity: Vec::new(),
			thumbs: false,
		}
	}

	/// Polls until nothing is in flight.
	fn settle(m: &mut QueryModel, db: &Db) {
		let mut inbox = Inbox::default();
		while m.busy() {
			db.settle();
			inbox.fill(db);
			m.poll(&mut inbox);
			m.follow_up(db);
		}
	}

	#[test]
	fn missing_cells_use_column_affinity_but_loaded_exceptions_keep_their_ink() {
		use CellKind::{Absent, Binary, Number, Plain};

		let mut model = QueryModel::new();
		model.source = Some(Source {
			offset: 0,
			affinity: vec![Some(Class::Integer), None, Some(Class::Integer), Some(Class::Real)],
			..source(1)
		});
		let display = Display::default();
		let kinds = |model: &QueryModel, loading| {
			[0, 1, 2, 3].map(|c| {
				let cell = model.cell(&display, 0, c);
				assert_eq!(cell.loading, loading);
				cell.kind
			})
		};
		assert_eq!(kinds(&model, true), [Number, Plain, Number, Number]);

		model.cache.set(0, vec![
			Value::Integer(1),
			Value::Real(2.5),
			Value::Null,
			Value::Blob(vec![0]),
		]);
		assert_eq!(kinds(&model, false), [Number, Number, Absent, Binary]);
	}

	#[test]
	fn pages_load_around_the_view_and_the_count_completes() {
		let db = db(1000);
		let mut m = QueryModel::new();
		m.start(&db, source(100), false);
		assert_eq!(m.count(), RowCount::Unknown);
		settle(&mut m, &db);
		assert_eq!(m.count(), RowCount::Complete(1000));
		assert_eq!(m.columns(), ["a"]);
		assert_eq!(m.value(99, 0), Some(&Value::Integer(100)));
		assert_eq!(m.value(500, 0), None);
		m.need(&db, 500..510);
		settle(&mut m, &db);
		assert_eq!(m.value(505, 0), Some(&Value::Integer(506)));
		assert!(!m.complete());
		m.load_all(&db);
		settle(&mut m, &db);
		assert!(m.complete());
	}

	#[test]
	fn binding_a_completed_page_preserves_the_wake_and_other_consumers_replies() {
		let db = db(200);
		let mut first = QueryModel::new();
		let mut other = QueryModel::new();
		first.start(&db, source(32), false);
		settle(&mut first, &db);
		first.need(&db, 104..112);
		other.start(&db, source(32), false);
		db.settle();

		let mut inbox = Inbox::default();
		first.bind_ready(Some(&db), &mut inbox);
		assert_eq!(first.value(104, 0), Some(&Value::Integer(105)));
		assert!(first.poll(&mut inbox), "controls must still see the arrival");
		assert!(!first.poll(&mut inbox), "publish a page only once");
		assert!(other.poll(&mut inbox));
		assert_eq!(other.count(), RowCount::Complete(200));
		assert_eq!(other.value(0, 0), Some(&Value::Integer(1)));
	}

	#[test]
	fn continuous_scroll_has_the_next_page_before_its_first_row_shows() {
		let db = db(200);
		let mut m = QueryModel::new();
		m.start(&db, source(64), false);
		settle(&mut m, &db);
		m.need(&db, 0..24);
		m.need(&db, 22..46);
		m.need(&db, 48..72); // Cross the edge while read-ahead is still in flight.
		settle(&mut m, &db);
		assert_eq!(m.value(64, 0), Some(&Value::Integer(65)));
		assert_eq!(m.value(111, 0), Some(&Value::Integer(112)));
		assert_eq!(m.value(112, 0), None);
	}

	#[test]
	fn page_damage_joins_adjacent_arrivals_without_repainting_gaps() {
		let db = db(100);
		let mut m = QueryModel::new();
		m.start(&db, source(10), false);
		settle(&mut m, &db);
		assert!(m.take_grid_rows().is_none());
		for rows in [70..80, 20..30, 30..40] {
			m.need(&db, rows);
		}
		settle(&mut m, &db);
		m.set_value(4, 0, Value::Integer(999));
		m.set_lead(30, 0, Value::Integer(888));
		let seq = m.seq();
		assert_eq!(m.take_grid_rows().unwrap().as_slice(), [4..5, 20..40, 70..80]);
		assert_eq!(m.value(4, 0), Some(&Value::Integer(999)));
		assert_eq!(m.value(40, 0), None);
		assert_eq!(m.seq(), seq, "grid consumption must not hide a change from other readers");
	}

	#[test]
	fn a_byte_capped_page_marks_only_delivered_rows_and_releases_the_suffix() {
		let db = db(100);
		let mut m = QueryModel::new();
		m.start(&db, source(10), false);
		settle(&mut m, &db);
		let _ = m.take_grid_rows();
		m.need(&db, 30..40);
		let ticket = m.fetches[0].ticket;
		db.settle();
		let mut inbox = Inbox::default();
		inbox.fill(&db);
		let Some(super::Reply::Paged(Ok(page))) = inbox.replies.get_mut(&ticket) else {
			panic!("missing page reply");
		};
		page.rows.truncate(3); // A wire byte cap, not the end of the data.
		m.poll(&mut inbox);
		assert_eq!(m.take_grid_rows().unwrap().as_slice(), [30..33]);
		m.need(&db, 30..40);
		settle(&mut m, &db);
		assert_eq!(m.take_grid_rows().unwrap().as_slice(), [33..40]);
		assert_eq!(m.value(39, 0), Some(&Value::Integer(40)));
	}

	#[test]
	fn same_shape_replacement_discards_stale_pages_even_when_the_count_lands_first() {
		let db = db(100);
		let mut m = QueryModel::new();
		m.start(&db, source(10), false);
		settle(&mut m, &db);
		m.need(&db, 50..60);
		settle(&mut m, &db);
		let _ = m.take_grid_rows();
		// Hold a successful old-generation page across the restart.
		m.need(&db, 70..80);
		db.settle();
		let mut inbox = Inbox::default();
		inbox.fill(&db);
		let mut replacement = source(10);
		replacement.sql = String::from("SELECT rowid, a * 2 AS a FROM t");
		m.start(&db, replacement, true);
		assert!(m.take_grid_rows().is_none(), "starting a new query invalidates its presentation");
		db.settle();
		inbox.fill(&db);
		let ticket = m.fetches[0].ticket;
		let first = inbox.replies.remove(&ticket).unwrap();
		m.poll(&mut inbox);
		assert_eq!(m.value(55, 0), Some(&Value::Integer(56)), "keep the old rows until replacement");
		assert_eq!(m.value(75, 0), None, "never install the stale reply");
		inbox.replies.insert(ticket, first);
		m.poll(&mut inbox);
		// One more new page before the grid syncs must not downgrade the
		// replacement to a row repaint, or the old row 55 stays on screen.
		m.need(&db, 20..30);
		settle(&mut m, &db);
		assert_eq!(m.columns(), ["a"]);
		assert_eq!(m.count(), RowCount::Complete(100));
		assert_eq!(m.value(25, 0), Some(&Value::Integer(52)));
		assert_eq!(m.value(55, 0), None);
		assert!(m.take_grid_rows().is_none());
	}

	#[test]
	fn a_first_page_lands_in_two_parts_without_a_gap() {
		let db = db(5000);
		let mut m = QueryModel::new();
		m.start(&db, source(1000), false);
		settle(&mut m, &db);
		for (row, value) in [(0, 1), (255, 256), (256, 257), (999, 1000)] {
			assert_eq!(m.value(row, 0), Some(&Value::Integer(value)), "row {row}");
		}
		assert_eq!(m.value(1000, 0), None);
		assert_eq!(m.cache().loaded(), 1000);
		assert_eq!(m.count(), RowCount::Complete(5000));
	}

	#[test]
	fn the_rows_limit_clips() {
		let db = db(30);
		let mut m = QueryModel::new();
		let mut s = source(10);
		s.limit = 20;
		m.start(&db, s, false);
		settle(&mut m, &db);
		assert_eq!(m.rows(), 20);
		assert_eq!(m.count(), RowCount::Complete(30));
		assert!(m.clipped());
	}

	#[test]
	fn a_restart_keeps_old_rows_until_its_first_page_and_drops_stale_jobs() {
		let db = db(50);
		let mut m = QueryModel::new();
		m.start(&db, source(10), false);
		settle(&mut m, &db);
		assert_eq!(m.value(0, 0), Some(&Value::Integer(1)));
		let mut s = source(10);
		s.sql = String::from("SELECT rowid, a * 2 FROM t");
		m.start(&db, s.clone(), true);
		assert_eq!(m.value(0, 0), Some(&Value::Integer(1)), "old rows stay");
		m.start(&db, s, true);
		settle(&mut m, &db);
		assert_eq!(m.value(0, 0), Some(&Value::Integer(2)));
	}

	#[test]
	fn the_symbol_limit_cuts_text() {
		assert_eq!(truncated("abcdef".into(), 3), "abc ...");
		assert_eq!(truncated("abc".into(), 3), "abc");
		assert_eq!(truncated("ééé".into(), 2), "éé ...");
	}

	#[test]
	fn thumbnails_are_bounded_and_released_on_clear_and_restart() {
		let mut ui = super::Document::new();
		let owner = ui.create(stencil_ui::Tag::Div);
		let body = ui.body();
		ui.append(body, owner);
		let mut m = QueryModel::new();
		let make_thumb = || super::Thumb { width: 1, height: 1, bytes: vec![255, 0, 0, 255] };
		for hash in 0..(super::MAX_THUMBS as u64 + 10) {
			m.new_thumbs.push((hash, make_thumb()));
		}
		assert!(m.take_thumbs(&mut ui, owner));
		assert_eq!(m.thumbs.len(), super::MAX_THUMBS);
		assert!(m.thumbs.get(&0).is_none(), "oldest thumbnails evicted past MAX_THUMBS");
		let kept = *m.thumbs.get(&(super::MAX_THUMBS as u64 + 9)).unwrap();

		// Clearing queues all uploaded keys for release on the next sync.
		m.clear(None);
		assert!(!m.take_thumbs(&mut ui, owner));
		assert!(
			!ui.release_image_for(owner, kept),
			"cleared thumbnails were already released from UI"
		);

		// Explicit release_thumbs frees uploaded keys immediately.
		m.new_thumbs.push((999, make_thumb()));
		assert!(m.take_thumbs(&mut ui, owner));
		let k = *m.thumbs.get(&999).unwrap();
		m.release_thumbs(&mut ui, owner);
		assert!(!ui.release_image_for(owner, k), "explicit release_thumbs freed the key from UI");
		assert!(m.thumbs.is_empty());
	}

	/// Scrolling back to cached rows whose thumbnails were evicted past
	/// [`MAX_THUMBS`] reloads those thumbnails without restarting the query.
	#[test]
	fn evicted_thumbnails_reload_on_scroll_back_without_restarting_query() {
		let total = super::MAX_THUMBS + 12;
		let mut sql = String::from("CREATE TABLE pics (img BLOB);");
		for i in 0..total {
			let r = (i & 0xff) as u8;
			let g = ((i >> 8) & 0xff) as u8;
			let mut png = Vec::new();
			stencil_image::encode_png(1, 1, &[stencil_color::Rgba8::new(r, g, 0xaa, 255)], &mut png)
				.expect("png");
			let hex: String = png.iter().map(|b| format!("{b:02x}")).collect();
			sql.push_str(&format!("INSERT INTO pics VALUES (X'{hex}');"));
		}
		let db = memory_db(&sql);

		let mut ui = super::Document::new();
		let owner = ui.create(stencil_ui::Tag::Div);
		let body = ui.body();
		ui.append(body, owner);

		let mut m = QueryModel::new();
		m.start(
			&db,
			Source { sql: String::from("SELECT rowid, img FROM pics"), thumbs: true, ..source(500) },
			false,
		);
		settle(&mut m, &db);
		let generation = m.generation;
		assert_eq!(m.cache().loaded(), total, "all rows are cached in RowCache");
		assert!(m.take_thumbs(&mut ui, owner));
		assert_eq!(m.thumbs.len(), super::MAX_THUMBS);

		let display = Display { image_preview: true, ..Display::default() };
		assert!(
			m.cell(&display, 0, 0).image.is_none(),
			"row 0 thumbnail was evicted past MAX_THUMBS"
		);

		// Scrolling back to row 0 while rows remain cached reloads its thumbnail
		// without restarting the query.
		m.need(&db, 0..4);
		assert!(!m.fetches.is_empty(), "missing thumbnail schedules a page fetch");
		settle(&mut m, &db);
		assert_eq!(m.generation, generation, "query was not restarted");
		assert!(m.take_thumbs(&mut ui, owner));
		assert!(
			m.cell(&display, 0, 0).image.is_some(),
			"row 0 thumbnail restored after scrolling back"
		);
		assert_eq!(m.thumbs.len(), super::MAX_THUMBS, "thumbnail cap stays enforced");
	}
}
