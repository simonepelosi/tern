//! One open repository: its worker, the latest snapshot and everything the
//! views select, open and edit in it.
//!
//! Handlers call methods here; the git work runs on the repository's
//! [`Engine`] (its [`Worker`] here, or a remote host's) and comes back
//! through [`RepoSession::apply`]. Every
//! background result carries its job's ticket, and results for anything but
//! the latest request of their kind are dropped, so a slow answer never
//! overwrites a newer one.

use std::{
	cell::RefCell,
	collections::{BTreeSet, VecDeque},
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
	time::Duration,
};

use serde_json::Value;
use stencil_hash::{HashMap, HashMap as FastHashMap, HashSet};
use stencil_i18n::tr;
use web_time::Instant;

use crate::{
	Encoding, GitConfig,
	ai::{Ai, AiConflictHunk, AiConflictResolution, AiTask, Gateway},
	ai_stage,
	asset::Blob,
	blame::BlameFile,
	diff::FindMatcher,
	graph::{
		self, CommitStat, RowStatsConstraints, SearchMode, is_filtered_view, row_stats_constraints,
		visible_commit_indices,
	},
	merge::{BinarySelection, ConflictKind, MergeDoc, MergeHunk, SaveChoice},
	model::{
		Change, Commit, CommitDetail, DiffDoc, DiffRequest, DiffRow, FileDoc, LineSel, Oid, Progress,
		RangeDetail, Record, RefVisibility, RepoPrefs, Rev, ReviewDetail, ReviewSource, RowKind,
		Scope, Signature, Snapshot, UntrustedRepo, Update, Whitespace, Working, WorkingFile,
	},
	notes::{Level, Notes},
	ops::{AuthInput, AuthPromptKind, Op, Outcome, StashVerb},
	rebase::{RebaseMode, RebaseOperation, RebaseSession, RebaseStep},
	repos::Place as RepoPlace,
	undo::{UndoGuard, preview_redo, preview_undo},
	worker::{Engine, Event, Job, Peeked},
};
#[cfg(desktop)]
use crate::{Repo, worker::Worker};

/// Maximum decoded file contents kept in [`RepoSession`]'s in-memory LRU cache
/// for rapid file switching.
pub const FILE_CONTENT_CACHE_SIZE: usize = 100;

/// Hard byte budget across all entries in [`FileContentCache`] (32 MiB).
pub const FILE_CONTENT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Single decoded files larger than this (8 MiB) are skipped by
/// [`FileContentCache`].
const FILE_CONTENT_CACHE_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;

/// Maximum cached commit signature verifications kept per [`RepoSession`].
const SIGNATURE_CACHE_LIMIT: usize = 512;

/// Maximum cached [`CommitDetail`] entries kept per [`RepoSession`] so
/// stepping back and forth across commits avoids redundant worker round-trips.
const DETAIL_CACHE_LIMIT: usize = 128;

/// The most changed files of a [`CommitDetail`] worth keeping in that cache.
const DETAIL_CACHE_FILES: usize = 2_000;

/// Maximum per-commit diffstats entries kept in [`CommitStatsCache`].
pub const COMMIT_STATS_CACHE_LIMIT: usize = 4_096;

/// Bounded FIFO cache of per-commit diffstats for the graph's `Changes` column.
///
/// Stored behind `Rc<RefCell<CommitStatsCache>>` on [`RepoSession`] so
/// incoming [`Event::CommitStats`] and [`Event::Detail`] updates mutate in
/// place without deep-cloning the map via `Rc::make_mut` while graph rows hold
/// a shared `Rc` handle.
#[derive(Clone, Debug, Default)]
pub struct CommitStatsCache {
	entries: FastHashMap<Oid, CommitStat>,
	order:   VecDeque<Oid>,
}

impl CommitStatsCache {
	/// Looks up cached diffstats for `oid`.
	#[must_use]
	pub fn get(&self, oid: &str) -> Option<CommitStat> {
		self.entries.get(oid).copied()
	}

	/// Whether `oid` is present in the cache.
	#[must_use]
	pub fn contains_key(&self, oid: &str) -> bool {
		self.entries.contains_key(oid)
	}

	/// Number of cached commit diffstat entries.
	#[must_use]
	pub fn len(&self) -> usize {
		self.entries.len()
	}

	/// Whether the cache is empty.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.entries.is_empty()
	}

	/// Inserts `(oid, stat)` in place, evicting the oldest entry if the cache
	/// has reached [`COMMIT_STATS_CACHE_LIMIT`]. Returns the previous value if
	/// `oid` was already cached.
	pub fn insert(&mut self, oid: Oid, stat: CommitStat) -> Option<CommitStat> {
		if let Some(existing) = self.entries.get_mut(&oid) {
			return Some(std::mem::replace(existing, stat));
		}
		while self.entries.len() >= COMMIT_STATS_CACHE_LIMIT {
			let Some(oldest) = self.order.pop_front() else {
				break;
			};
			self.entries.remove(&oldest);
		}
		self.order.push_back(oid.clone());
		self.entries.insert(oid, stat);
		None
	}

	/// Iterates over all cached [`CommitStat`] values.
	pub fn values(&self) -> impl Iterator<Item = &CommitStat> {
		self.entries.values()
	}

	/// Removes all cached entries.
	pub fn clear(&mut self) {
		self.entries.clear();
		self.order.clear();
	}
}

/// Estimates the in-memory byte footprint of one decoded [`FileDoc`].
fn file_doc_bytes(doc: &FileDoc) -> usize {
	let content = if doc.binary {
		doc.text.len()
	} else {
		doc.text
			.len()
			.max(usize::try_from(doc.size).unwrap_or(usize::MAX))
	};
	let base_index = doc
		.bases
		.index
		.as_ref()
		.map_or(0, stencil_textbuf::Rope::len);
	let base_head = doc
		.bases
		.head
		.as_ref()
		.map_or(0, stencil_textbuf::Rope::len);
	content
		.saturating_add(base_index)
		.saturating_add(base_head)
		.saturating_add(doc.path.len())
}

/// Cache key for one decoded whole-file view.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileCacheKey {
	/// Repository-relative path.
	pub path:     String,
	/// Diff scope (`Unstaged`, `Staged`, `Commit`, etc.).
	pub scope:    Scope,
	/// Text encoding used to decode the file.
	pub encoding: Encoding,
}

/// Bounded LRU cache of decoded [`FileDoc`] contents (up to `capacity`
/// entries and [`FILE_CONTENT_CACHE_MAX_BYTES`] total bytes).
#[derive(Clone, Debug)]
pub struct FileContentCache {
	capacity:    usize,
	max_bytes:   usize,
	total_bytes: usize,
	entries:     HashMap<FileCacheKey, (Rc<FileDoc>, usize)>,
	order:       VecDeque<FileCacheKey>,
}

impl Default for FileContentCache {
	fn default() -> Self {
		Self::new(FILE_CONTENT_CACHE_SIZE)
	}
}

impl FileContentCache {
	/// Empty cache holding at most `capacity` entries and
	/// [`FILE_CONTENT_CACHE_MAX_BYTES`] total bytes.
	pub fn new(capacity: usize) -> Self {
		Self {
			capacity:    capacity.max(1),
			max_bytes:   FILE_CONTENT_CACHE_MAX_BYTES,
			total_bytes: 0,
			entries:     HashMap::default(),
			order:       VecDeque::new(),
		}
	}

	/// Number of cached files.
	pub fn len(&self) -> usize {
		self.entries.len()
	}

	/// Whether the cache has no entries.
	pub fn is_empty(&self) -> bool {
		self.entries.is_empty()
	}

	/// Estimated bytes currently retained across cached entries.
	#[must_use]
	pub const fn total_bytes(&self) -> usize {
		self.total_bytes
	}

	/// Looks up `key`, promoting it to most-recently-used on hit.
	pub fn get(&mut self, key: &FileCacheKey) -> Option<Rc<FileDoc>> {
		let doc = self.entries.get(key).map(|(doc, _)| Rc::clone(doc))?;
		self.touch(key);
		Some(doc)
	}

	/// Inserts `doc` under `key`, skipping files larger than 8 MiB and
	/// evicting least-recently-used entries past `capacity` or the 32 MiB
	/// byte budget.
	pub fn insert(&mut self, key: FileCacheKey, doc: Rc<FileDoc>) {
		let bytes = file_doc_bytes(&doc);
		if bytes > FILE_CONTENT_CACHE_MAX_ENTRY_BYTES {
			if let Some((_, old_bytes)) = self.entries.remove(&key) {
				self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
				if let Some(pos) = self.order.iter().position(|k| k == &key) {
					self.order.remove(pos);
				}
			}
			return;
		}
		if let Some((slot, old_bytes)) = self.entries.get_mut(&key) {
			self.total_bytes = self
				.total_bytes
				.saturating_sub(*old_bytes)
				.saturating_add(bytes);
			*slot = doc;
			*old_bytes = bytes;
			self.touch(&key);
			while self.total_bytes > self.max_bytes && self.entries.len() > 1 {
				let Some(oldest) = self.order.pop_front() else {
					break;
				};
				if oldest == key {
					self.order.push_back(oldest);
					break;
				}
				if let Some((_, removed)) = self.entries.remove(&oldest) {
					self.total_bytes = self.total_bytes.saturating_sub(removed);
				}
			}
			return;
		}
		while self.entries.len() >= self.capacity
			|| (self.total_bytes.saturating_add(bytes) > self.max_bytes && !self.entries.is_empty())
		{
			let Some(oldest) = self.order.pop_front() else {
				break;
			};
			if let Some((_, removed)) = self.entries.remove(&oldest) {
				self.total_bytes = self.total_bytes.saturating_sub(removed);
			}
		}
		self.entries.insert(key.clone(), (doc, bytes));
		self.total_bytes = self.total_bytes.saturating_add(bytes);
		self.order.push_back(key);
	}

	/// Drops every cached entry for `path` (after an edit or encoding change).
	pub fn invalidate_path(&mut self, path: &str) {
		let mut removed_bytes = 0usize;
		self.entries.retain(|k, (_, bytes)| {
			if k.path == path {
				removed_bytes = removed_bytes.saturating_add(*bytes);
				false
			} else {
				true
			}
		});
		self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
		self.order.retain(|k| k.path != path);
	}

	/// Drops cached working-tree entries (`Unstaged` / `Staged`), keeping
	/// immutable commit entries.
	pub fn invalidate_working(&mut self) {
		let keep = |k: &FileCacheKey| !matches!(k.scope, Scope::Unstaged | Scope::Staged);
		let mut removed_bytes = 0usize;
		self.entries.retain(|k, (_, bytes)| {
			if keep(k) {
				true
			} else {
				removed_bytes = removed_bytes.saturating_add(*bytes);
				false
			}
		});
		self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
		self.order.retain(keep);
	}

	/// Clears the entire cache.
	pub fn clear(&mut self) {
		self.entries.clear();
		self.order.clear();
		self.total_bytes = 0;
	}

	fn touch(&mut self, key: &FileCacheKey) {
		if let Some(pos) = self.order.iter().position(|k| k == key) {
			self.order.remove(pos);
		}
		self.order.push_back(key.clone());
	}
}

/// Back / forward entries kept per repository ([`RepoSession::travel`]).
const NAV_DEPTH: usize = 50;

/// How many times its own cost periodic polls rest after a refresh.
///
/// After a refresh that took `t` (asked to answered), polls leave the
/// repository be for `t × POLL_REST` ([`RepoSession::poll_due`]), so they
/// keep its worker busy at most a fifth of the time (a `git status` taking
/// 2 s, every 10 s), leaving the rest for diffs and operations. The spacing
/// the Files pane and the terminal's git marks give their status runs.
pub const POLL_REST: u32 = 4;

/// The status reads a repository applied ([`RepoSession::status_read`]).
///
/// Another view of its working tree follows it to show the same read (the
/// Files pane, which lends its status runs to an open repository).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusRead {
	/// How many landed: each snapshot (not a provisional one), each status,
	/// changed or not, and each failed refresh.
	pub count:  u64,
	/// How long the last answered refresh took, asked to answered.
	pub took:   Duration,
	/// When the last one landed.
	pub at:     Option<Instant>,
	/// The last one failed: the snapshot holds the read before.
	pub failed: bool,
}

/// How a working-tree file counts in a [`stencil_vcs::WorktreeSummary`] and
/// shows in the Files pane: a conflict, then untracked, then unstaged
/// changes over staged ones.
fn file_status(f: &WorkingFile) -> stencil_vcs::FileStatus {
	use stencil_vcs::FileStatus;

	match (f.staged, f.unstaged) {
		(Some(Change::Conflicted), _) | (_, Some(Change::Conflicted)) => FileStatus::Conflicted,
		(_, Some(Change::Untracked)) => FileStatus::Untracked,
		(_, Some(_)) => FileStatus::Modified,
		_ => FileStatus::Staged,
	}
}

/// History rows requested first.
pub const FIRST_PAGE: usize = 500;
/// The most history rows ever requested.
pub const MAX_LIMIT: usize = 100_000;

/// A direction through the selection and diff surface history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Travel {
	/// To where the user was before (⌘[, swipe right).
	Back,
	/// Undo a step back (⌘], swipe left).
	Forward,
}

/// Where the user was: the selection and the file open in the diff surface
/// (its home trees, whitespace-neutral) with its mode.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
	/// The selection.
	sel:  Selection,
	/// The open file and how it showed.
	open: Option<(DiffRequest, OpenMode)>,
}

/// The bounded back / forward stacks of [`Place`]s, newest last.
#[derive(Clone, Debug, Default)]
struct Nav {
	/// Places to go back to.
	back:      Vec<Place>,
	/// Places stepped back from.
	forward:   Vec<Place>,
	/// The newest step left for a graph search hit: further hits replace
	/// the current place instead of adding steps.
	searching: bool,
}

impl Nav {
	/// The stack `way` pops from.
	const fn stack(&self, way: Travel) -> &Vec<Place> {
		match way {
			Travel::Back => &self.back,
			Travel::Forward => &self.forward,
		}
	}
}

/// What the inspector shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
	/// Nothing selected.
	#[default]
	None,
	/// The working tree (the WIP row).
	Wip,
	/// A linked worktree's working tree (its WIP row), by root.
	Worktree(PathBuf),
	/// One or more commits, newest first (graph order); the anchor is the
	/// last plainly clicked one (Shift extends from it).
	Commits {
		/// Selected ids in graph order.
		ids:    Vec<Oid>,
		/// Range anchor.
		anchor: Oid,
	},
}

impl Selection {
	/// The single selected commit.
	pub fn commit(&self) -> Option<&str> {
		match self {
			Self::Commits { ids, .. } if ids.len() == 1 => Some(&ids[0]),
			_ => None,
		}
	}

	/// Whether `id` is selected.
	pub fn contains(&self, id: &str) -> bool {
		matches!(self, Self::Commits { ids, .. } if ids.iter().any(|i| i == id))
	}
}

/// Computes the next sorted commit selection indices for a Shift-click.
///
/// Replaces the active range `[anchor..=last_focused]` with
/// `[anchor..=target]` so backtracking contracts, crossing `anchor` pivots,
/// and unrelated `Cmd`-selected commits outside the active range stay intact.
pub fn shift_select_indices(
	selected: &[usize],
	anchor: usize,
	last_focused: usize,
	target: usize,
) -> Vec<usize> {
	let mut set: BTreeSet<usize> = selected.iter().copied().collect();
	if set.is_empty() {
		return vec![target];
	}
	let (prev_lo, prev_hi) = (anchor.min(last_focused), anchor.max(last_focused));
	for k in prev_lo..=prev_hi {
		set.remove(&k);
	}
	let (next_lo, next_hi) = (anchor.min(target), anchor.max(target));
	for k in next_lo..=next_hi {
		set.insert(k);
	}
	set.into_iter().collect()
}

/// What the diff surface shows for the open file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenMode {
	/// The change.
	#[default]
	Diff,
	/// The whole file at the new side's revision.
	File,
	/// Commits touching the file; picking one shows its change.
	History,
}

/// Find-in-diff state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSearch {
	/// The query.
	pub query: String,
	/// Match Case toggle.
	pub case:  bool,
	/// Whole Word toggle.
	pub word:  bool,
	/// Regular Expression toggle.
	pub regex: bool,
	/// Matching row indices.
	pub hits:  Vec<usize>,
	/// Index into `hits`.
	pub cur:   usize,
}

/// One side's lines of a streamed diff, in the chunks they arrived in
/// (shared with the highlighter without copying).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lines {
	/// The chunks, in order.
	chunks: Vec<Arc<[String]>>,
	/// Index of each chunk's first line.
	starts: Vec<usize>,
	/// Lines in all chunks.
	len:    usize,
}

impl Lines {
	/// Line count.
	pub const fn len(&self) -> usize {
		self.len
	}

	/// No lines yet.
	pub const fn is_empty(&self) -> bool {
		self.len == 0
	}

	/// Line `i`.
	pub fn get(&self, i: usize) -> Option<&str> {
		let chunk = self
			.starts
			.partition_point(|&start| start <= i)
			.checked_sub(1)?;
		self.chunks[chunk]
			.get(i - self.starts[chunk])
			.map(String::as_str)
	}

	/// The chunks, in order.
	pub fn chunks(&self) -> &[Arc<[String]>] {
		&self.chunks
	}

	/// Appends `lines` (which start at line `offset`, the current length).
	fn extend(&mut self, offset: usize, lines: Vec<String>) {
		debug_assert_eq!(offset, self.len, "stream updates append");
		if lines.is_empty() {
			return;
		}
		self.starts.push(self.len);
		self.len += lines.len();
		self.chunks.push(Arc::from(lines));
	}
}

impl From<Vec<String>> for Lines {
	fn from(lines: Vec<String>) -> Self {
		let mut out = Self::default();
		out.extend(0, lines);
		out
	}
}

/// Both sides of the open file's diff as they stream in from the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sides {
	/// The diff job they belong to.
	pub ticket:   u64,
	/// Which run of that job streamed them: a job asked again (a remote
	/// engine reopened after a reconnect) streams from the start.
	pub run:      u32,
	/// Old side lines so far.
	pub old:      Lines,
	/// New side lines so far.
	pub new:      Lines,
	/// Loading state.
	pub progress: Progress,
	/// The open doc was aligned from these sides (same job).
	pub doc:      bool,
}

impl Sides {
	/// The job and run the lines came from: what was built from them
	/// starts over when it changes.
	pub const fn key(&self) -> (u64, u32) {
		(self.ticket, self.run)
	}

	/// Applies job `ticket`'s `update`: a new job's first update starts
	/// over, and so does one that does not continue the lines so far (the
	/// job streams again from the start, as after a reconnect).
	fn apply(this: &mut Option<Self>, ticket: u64, update: Update) {
		let run = match this {
			Some(sides) if sides.ticket == ticket => {
				let behind = update.old_offset < sides.old.len() || update.new_offset < sides.new.len();
				behind.then(|| sides.run.wrapping_add(1))
			},
			_ => Some(0),
		};
		if let Some(run) = run {
			*this = Some(Self {
				ticket,
				run,
				old: Lines::default(),
				new: Lines::default(),
				progress: Progress::default(),
				doc: false,
			});
		}
		let Some(sides) = this else {
			return;
		};
		sides.old.extend(update.old_offset, update.old_lines);
		sides.new.extend(update.new_offset, update.new_lines);
		sides.progress = update.progress;
	}
}

/// The file open in the diff surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
	/// Which file and trees.
	pub request:         DiffRequest,
	/// Diff, whole file or history.
	pub mode:            OpenMode,
	/// Mode shown before switching to History (so layered close returns to it).
	pub prev_mode:       Option<OpenMode>,
	/// The loaded diff.
	pub doc:             Option<Arc<DiffDoc>>,
	/// The loaded file.
	pub file:            Option<Rc<FileDoc>>,
	/// Both sides of the file whole, for a diff drawn from them (a rendered
	/// Markdown diff, [`RepoSession::load_whole_file`]), or why they could
	/// not be read (the diff stands).
	pub whole:           Option<Result<Rc<FileDoc>, String>>,
	/// The latest diff's sides as they stream in (a provisional view until
	/// `doc` arrives; full-file highlighting context after).
	pub sides:           Option<Sides>,
	/// The file's history (History mode).
	pub history:         Option<Rc<Vec<Commit>>>,
	/// Per-commit change kind for [`Self::history`], parallel to it.
	pub history_changes: Rc<Vec<Option<Change>>>,
	/// Per-commit `(path, old_path)` for [`Self::history`], parallel to it.
	pub history_paths:   Rc<Vec<(String, Option<String>)>>,
	/// Older commits remain beyond [`Self::history`].
	pub history_more:    bool,
	/// The history commit shown (History mode).
	pub picked:          Option<Oid>,
	/// Loaded per-line blame for [`Self::request`]'s path at the given rev.
	pub blame:           Option<(Rev, Arc<BlameFile>)>,
	/// Revision for which blame has already been requested or loaded.
	pub blame_requested: Option<Rev>,
	/// Current hunk index (hunk navigation, minimap highlight).
	pub hunk:            usize,
	/// Row the view should scroll to next (taken by the view).
	pub seek:            Option<usize>,
	/// Rows picked for line staging.
	pub rows:            BTreeSet<usize>,
	/// Last picked row (Shift-click extends from it).
	pub anchor:          Option<usize>,
	/// Find-in-diff (open when `Some`).
	pub search:          Option<DiffSearch>,
	/// The doc failed to load.
	pub error:           Option<String>,
	/// The trees Diff and File modes compare (History picks replace
	/// `request.scope` with the picked commit).
	pub home:            Scope,
	/// The path Diff and File modes show (History picks across renames replace
	/// `request.path` with the commit's historical path).
	pub home_path:       String,
	/// The rename source path for Diff and File modes.
	pub home_old_path:   Option<String>,
	/// Land on the last hunk once the diff loads (stepping back from the
	/// next file's first hunk).
	pub land_last:       bool,
	/// The view holds unsaved edits of it: a status neither closes it nor
	/// moves it to its other scope.
	pub held:            bool,
}

impl Open {
	/// The revision [`Self::request`] blames (its new side).
	#[must_use]
	pub fn blame_rev(&self) -> Rev {
		match &self.request.scope {
			Scope::Unstaged => Rev::Worktree,
			Scope::Staged => Rev::Index,
			Scope::Commit(id) => Rev::Commit(id.clone()),
			Scope::Range { newest, .. } => Rev::Commit(newest.clone()),
			Scope::Compare { tip, .. } => Rev::Commit(tip.clone()),
		}
	}

	/// Loaded blame for [`Self::blame_rev`], if already fetched and non-empty.
	#[must_use]
	pub fn blame_for_rev(&self) -> Option<&Arc<BlameFile>> {
		let want = self.blame_rev();
		self
			.blame
			.as_ref()
			.filter(|(rev, blame)| *rev == want && !blame.lines.is_empty())
			.map(|(_, blame)| blame)
	}

	/// Historical `(path, old_path)` for `id` in [`Self::history_paths`],
	/// falling back to `(home_path, None)` when unavailable or empty.
	fn history_path_for(&self, id: &str) -> (String, Option<String>) {
		self
			.history
			.as_deref()
			.and_then(|commits| commits.iter().position(|c| c.id == id))
			.and_then(|idx| self.history_paths.get(idx))
			.filter(|(path, _)| !path.is_empty())
			.map_or_else(
				|| (self.home_path.clone(), None),
				|(path, old_path)| (path.clone(), old_path.clone()),
			)
	}

	/// A fresh surface for `request`.
	fn new(request: DiffRequest, mode: OpenMode) -> Self {
		Self {
			home: request.scope.clone(),
			home_path: request.path.clone(),
			home_old_path: request.old_path.clone(),
			request,
			mode,
			prev_mode: None,
			doc: None,
			file: None,
			whole: None,
			sides: None,
			history: None,
			history_changes: Rc::default(),
			history_paths: Rc::default(),
			history_more: false,
			picked: None,
			blame: None,
			blame_requested: None,
			hunk: 0,
			seek: None,
			rows: BTreeSet::new(),
			anchor: None,
			search: None,
			error: None,
			land_last: false,
			held: false,
		}
	}

	/// The diff to show and act on: `doc` once it diffs the requested file
	/// and trees, under any whitespace mode. A whitespace change keeps the
	/// previous mode's diff up until its replacement arrives, rather than
	/// dropping the view to a loading state for what is often the same diff.
	pub fn diff(&self) -> Option<&Arc<DiffDoc>> {
		let request = &self.request;
		self.doc.as_ref().filter(|d| {
			d.request.path == request.path
				&& d.request.old_path == request.old_path
				&& d.request.scope == request.scope
		})
	}

	/// The picked rows as line selections (changed rows only).
	pub fn line_selection(&self) -> Vec<LineSel> {
		let Some(doc) = &self.doc else {
			return Vec::new();
		};
		self
			.rows
			.iter()
			.filter_map(|&i| doc.rows.get(i))
			.filter(|row| matches!(row.kind, RowKind::Added | RowKind::Deleted | RowKind::Changed))
			.map(DiffRow::pick)
			.collect()
	}
}

/// Graph search state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
	/// The query.
	pub query: String,
	/// Matching commit rows.
	pub hits:  Vec<usize>,
	/// Index into `hits`.
	pub cur:   usize,
	/// Highlight matches in place (`Normal`) or filter to matching commits
	/// (`Filter`).
	pub mode:  SearchMode,
}

/// The commit composer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composer {
	/// Subject line.
	pub summary:   String,
	/// Body.
	pub body:      String,
	/// Amend `HEAD`.
	pub amend:     bool,
	/// Bypass pre-commit and commit-msg hooks (`--no-verify`).
	pub no_verify: bool,
	/// Explicit GPG signing override (`None`: follow repo `commit.gpgsign` /
	/// global config).
	pub gpg_sign:  Option<bool>,
	/// Draft identity; prefill, AI and commit completion start a fresh draft.
	pub stamp:     u64,
}

/// The kind of change each working-tree list shows alone (`None`: every
/// kind), picked from the list's counts ([`RepoSession::toggle_only`]),
/// while the list has that kind and another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Only {
	/// The unstaged list's.
	pub unstaged: Option<Change>,
	/// The staged list's.
	pub staged:   Option<Change>,
}

/// An AI answer in the inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiPanel {
	/// What was asked.
	pub task:   AiAsk,
	/// The commit it is about (`None` for the working tree).
	pub commit: Option<Oid>,
	/// Progress or result.
	pub state:  AiState,
}

/// What the AI was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiAsk {
	/// Explain a published commit.
	Explain,
	/// Rewrite an unpushed commit's message.
	Recompose,
	/// Write a message for the staged changes.
	Compose,
	/// Write a concise message for working-tree changes to stash.
	StashMessage,
}

/// Progress of an [`AiPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiState {
	/// Waiting for the patch or the model.
	Loading,
	/// Prose (Explain).
	Text(String),
	/// A proposed message (Recompose).
	Message {
		/// Subject.
		summary: String,
		/// Body.
		body:    String,
	},
	/// It failed (why, for display).
	Failed(String),
}

/// A patch the AI asked for, as [`RepoSession::poll`] hands it on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiPatch {
	/// Which trees.
	pub scope:  Scope,
	/// The patch, truncated for prompts.
	pub text:   String,
	/// The worktree root's `AGENTS.md` (Explain only, when present).
	pub agents: Option<String>,
}

/// An operation in flight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
	/// Its ticket.
	pub ticket:          u64,
	/// Spinner label (`Pushing…`).
	pub label:           String,
	/// Target worktree root when removing a worktree (`Op::WorktreeRemove`).
	pub worktree_remove: Option<PathBuf>,
}

/// Behaviorally relevant kind of an operation in flight, independent of its
/// display label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingKind {
	/// Staging, unstaging or discarding changes.
	Worktree,
	/// Fetching remotes.
	Fetch,
	/// Pulling from the upstream.
	Pull,
	/// Pushing a branch.
	Push,
	/// Pushing a tag.
	PushTag,
	/// Committing or amending without updating the push control.
	Commit,
	/// Committing and pushing in one operation.
	CommitAndPush,
	/// Running repository maintenance (`git maintenance run` / `git gc`).
	Maintenance,
	/// Undoing or redoing a journal record.
	UndoRedo,
	/// Rebasing a branch.
	Rebase,
	/// Deleting one or more branches.
	DestructiveBatch,
}

/// An operation that failed because git needed interactive credentials or a
/// key/signing passphrase, queued for the UI to prompt and retry once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthPrompt {
	/// The failed operation to retry once credentials are provided.
	pub op:     Op,
	/// What kind of credential or passphrase git asked for.
	pub kind:   AuthPromptKind,
	/// Git's error line, for context.
	pub detail: String,
}

/// A non-fast-forward push rejection queued for the UI to offer a recovery
/// prompt (pull & push vs force push with lease).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushRejected {
	/// The rejected push operation.
	pub op:     Op,
	/// Git's rejection output.
	pub detail: String,
}

/// Whether git's push error output indicates a non-fast-forward or remote-ref
/// rejection.
fn is_non_fast_forward_push_error(error: &str) -> bool {
	let lower = error.to_ascii_lowercase();
	lower.contains("non-fast-forward")
		|| lower.contains("fetch first")
		|| lower.contains("updates were rejected")
		|| lower.contains("stale info")
}

impl PendingKind {
	const fn of(op: &Op) -> Option<Self> {
		Some(match op {
			Op::Stage(_)
			| Op::Unstage(_)
			| Op::StageAll
			| Op::UnstageAll
			| Op::StageHunk { .. }
			| Op::StageLines { .. }
			| Op::UnstageLines { .. }
			| Op::DiscardLines { .. }
			| Op::StageSelection { .. }
			| Op::Discard(_)
			| Op::RestoreFilesFromCommit { .. }
			| Op::UnstageAndDiscard(_)
			| Op::MarkConflicted(_)
			| Op::DeleteFiles(_)
			| Op::IgnoreMany(_)
			| Op::ApplyPatch(_)
			| Op::Untrack(_)
			| Op::SaveConflictResolution { .. }
			| Op::TakeConflictSide { .. }
			| Op::MarkAllResolved => Self::Worktree,
			Op::Fetch { .. } | Op::FetchRemote(_) | Op::Deepen(_) | Op::Unshallow => Self::Fetch,
			Op::Pull(_) => Self::Pull,
			Op::Push { .. } | Op::PushBranch { .. } => Self::Push,
			Op::PushTag { .. } | Op::PushTagAll(_) => Self::PushTag,
			Op::Commit { amend: false, push: true, .. } => Self::CommitAndPush,
			Op::Commit { .. } | Op::InitialCommit { .. } | Op::SubmoduleCommit { .. } => Self::Commit,
			Op::Maintenance => Self::Maintenance,
			Op::Undo(_) | Op::Redo(_) => Self::UndoRedo,
			Op::Rebase(_) | Op::RebaseOnto { .. } | Op::DropCommits(_) => Self::Rebase,
			Op::DeleteBranches(_) | Op::DeleteRemoteBranch { .. } | Op::DeleteBranchBoth { .. } => {
				Self::DestructiveBatch
			},
			_ => return None,
		})
	}
}

/// A review source as asked for and read ([`RepoSession::read_review`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRead {
	/// What was asked for.
	pub source: ReviewSource,
	/// What it holds, once read (the last read's while it is read again).
	pub detail: Option<Rc<ReviewDetail>>,
	/// Why it could not be read.
	pub error:  Option<String>,
	/// Its latest read.
	ticket:     u64,
}

/// A branch comparison a command waits on ([`RepoSession::compare_branch`]).
struct Comparison {
	/// The refresh that reads which branch is checked out, naming it.
	ticket: u64,
	/// What the branch is compared with.
	base:   Option<String>,
	/// How far it is.
	step:   Compare,
}

/// A [`Comparison`]'s step.
enum Compare {
	/// `HEAD` is being read.
	Head,
	/// The source is being read by this ticket's [`Job::Review`].
	Source(u64, ReviewSource),
	/// The source, once read, or why there is none.
	Done(Result<ReviewSource, String>),
}

/// Latest ticket per request kind.
#[derive(Clone, Copy, Debug, Default)]
struct Tickets {
	/// Snapshot or refresh.
	snapshot:    u64,
	/// Commit detail.
	detail:      u64,
	/// Range detail.
	range:       u64,
	/// Open diff.
	diff:        u64,
	/// Open file.
	file:        u64,
	/// Open file's both sides whole.
	whole:       u64,
	/// Previewed file.
	peek:        u64,
	/// File history.
	history:     u64,
	/// Per-line blame.
	blame:       u64,
	/// Patch for the AI.
	patch:       u64,
	/// `HEAD` message for amend.
	head:        u64,
	/// Repository preferences.
	prefs:       u64,
	/// The latest auto-fetch: notes only its failure.
	fetch:       u64,
	/// Per-commit diffstats for the graph's `Changes` column.
	stats:       u64,
	/// Interactive rebase / cherry-pick commit enumeration.
	rebase_plan: u64,
	/// Open 3-way merge conflict document.
	merge:       u64,
}

/// Progress of AI conflict auto-resolution in [`MergeSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeAiState {
	/// Request in flight.
	Loading,
	/// Completed (summaries stored on [`MergeSession::ai_summaries`]).
	Ready,
	/// Failed with an error message.
	Failed(String),
}

/// Active 3-way merge conflict resolver session for one conflicted file.
#[derive(Clone, Debug)]
pub struct MergeSession {
	/// Repository-relative path being resolved.
	pub path:                 String,
	/// Parsed conflict document once loaded.
	pub doc:                  Option<MergeDoc>,
	/// Load error if stages could not be read.
	pub error:                Option<String>,
	/// Zero-based index of the active conflict chunk (`wrap_conflict_index`).
	pub current_conflict:     usize,
	/// Exclusive selection for image/binary conflicts.
	pub binary_selection:     BinarySelection,
	/// AI auto-resolve status.
	pub ai_state:             Option<MergeAiState>,
	/// In-flight AI conflict resolution gateway ticket (validated on arrival
	/// and canceled when switching or closing conflicts).
	pub(crate) ai_ticket:     Option<u64>,
	/// Per-hunk AI explanations and confidence scores.
	pub ai_summaries:         Vec<AiConflictResolution>,
	/// Pre-AI snapshot of text hunks for targeted AI Reset.
	pub pre_ai_hunks:         Option<Vec<MergeHunk>>,
	/// Whether the right-hand AI Merge Summary pane is collapsed.
	pub ai_summary_collapsed: bool,
	/// Queued AI conflict request waiting for [`crate::repos::Repos`] to post.
	pub(crate) pending_ai:    Option<AiTask>,
	/// Incremented only when a conflict document loads (tracks GPU image
	/// preview lifetime independently of interactive picks).
	pub doc_gen:              u64,
	/// Incremented only on document load, Reset, or AI apply — never on
	/// `EditChunk` — so inline Output editors keep caret/undo/IME state.
	pub reset_epoch:          u64,
	/// Bumped whenever interactive picks or edits mutate the document.
	pub stamp:                u64,
	/// The path is no longer unmerged (resolved, continued or aborted
	/// elsewhere) while picks were unsaved: they stay to be read or copied, but
	/// have nothing to be saved into.
	pub gone:                 bool,
	/// The path's status stamps (stages, worktree file) the document goes with.
	seen:                     Option<(u64, u64)>,
}

impl MergeSession {
	/// Creates a fresh loading session for `path`.
	pub const fn loading(path: String) -> Self {
		Self {
			path,
			doc: None,
			error: None,
			current_conflict: 0,
			binary_selection: BinarySelection::None,
			ai_state: None,
			ai_ticket: None,
			ai_summaries: Vec::new(),
			pre_ai_hunks: None,
			ai_summary_collapsed: false,
			pending_ai: None,
			doc_gen: 0,
			reset_epoch: 0,
			stamp: 1,
			gone: false,
			seen: None,
		}
	}

	/// Whether it holds picks or edits no save has written yet.
	pub fn is_dirty(&self) -> bool {
		self.binary_selection != BinarySelection::None
			|| self.doc.as_ref().is_some_and(|doc| {
				matches!(&doc.kind, ConflictKind::Text { hunks } if hunks.iter().any(|hunk| {
					matches!(hunk, MergeHunk::Conflict(chunk) if !chunk.has_unresolved_conflict())
				}))
			})
	}

	/// Whether an AI merge summary is available to display.
	pub const fn has_ai_summary(&self) -> bool {
		!self.ai_summaries.is_empty()
	}
}

/// One open repository.
pub struct RepoSession {
	/// Worktree root (on [`Self::host`]).
	pub root:              PathBuf,
	/// The host it is on ([`crate::repos::LOCAL`]: this machine's slot).
	pub host:              u8,
	/// Where its jobs run.
	worker:                Box<dyn Engine>,
	/// The latest snapshot (provisional until `ready`). Replace it with
	/// [`Self::set_snapshot`]; status updates change `working` and
	/// `operation` in place.
	pub snap:              Rc<Snapshot>,
	/// Bumped by every [`Self::set_snapshot`], never by status updates: what
	/// the history rows show changes only when it does.
	history:               u64,
	/// A complete snapshot arrived; mutations are allowed.
	pub ready:             bool,
	/// History rows requested.
	pub limit:             usize,
	/// What is selected.
	pub sel:               Selection,
	/// Commit detail fetch was deferred during rapid keyboard repeat.
	detail_deferred:       bool,
	/// Last focused commit id (used by Shift-click backtrack-contract range
	/// selection).
	last_focused:          Option<Oid>,
	/// The selected commit's detail.
	pub detail:            Option<Rc<CommitDetail>>,
	/// The selected range's detail.
	pub range:             Option<Rc<RangeDetail>>,
	/// The review sources read ([`Self::read_review`]), one each: reviews of
	/// different branches keep their files beside each other.
	reviews:               Vec<ReviewRead>,
	/// "View all files" in the commit detail.
	pub all_files:         bool,
	/// The diff surface.
	pub open:              Option<Open>,
	/// The 3-way merge conflict resolver (desktop).
	pub merge:             Option<MergeSession>,
	/// Resolvers closed with unsaved picks, which come back with their file.
	parked:                Vec<MergeSession>,
	/// Conflict documents loaded, numbering [`MergeSession::doc_gen`].
	merge_loads:           u64,
	/// Another file's diff read for a preview ([`Self::peek_file`]).
	pub peek:              Option<Peek>,
	/// Graph search (open when `Some`).
	pub search:            Option<Search>,
	/// Active graph author filter (canonical lowercased author keys).
	pub author_filter:     HashSet<String>,
	/// Cached per-commit diffstats for the graph's `Changes` column (bounded
	/// and mutated in place so views sharing the `Rc` never trigger map clones).
	pub commit_stats:      Rc<RefCell<CommitStatsCache>>,
	/// Tukey IQR bounds across loaded [`Self::commit_stats`].
	pub stats_constraints: RowStatsConstraints,
	/// A commit diffstats batch is currently in flight.
	pub stats_loading:     bool,
	/// Bumped whenever [`Self::commit_stats`] changes.
	stats_version:         u64,
	/// Bumped whenever a [`Job::CommitStats`] batch is evicted as superseded
	/// so the graph view re-requests visible missing OIDs on the next render.
	pub stats_evictions:   u64,
	/// Commit ids in currently in-flight [`Job::CommitStats`] batches.
	stats_in_flight:       HashSet<Oid>,
	/// Per-ticket OID batches currently in flight for [`Job::CommitStats`].
	stats_batches:         HashMap<u64, Vec<Oid>>,
	/// Commit ids whose diffstats batch failed (skipped until snapshot/reload).
	stats_failed:          HashSet<Oid>,
	/// Set when the host daemon is too old to serve [`Job::CommitStats`].
	stats_unsupported:     bool,
	/// That the host daemon is too old to serve [`Job::Blame`] was shown.
	blame_noted:           bool,
	/// Graph row the view should scroll to next (taken by the view).
	pub reveal:            Option<usize>,
	/// The commit composer.
	pub composer:          Composer,
	/// Working-tree paths checked for "Stage selected".
	pub checked:           BTreeSet<String>,
	/// The kind of change each working-tree list shows alone.
	pub only:              Only,
	/// Undo journal, newest last.
	pub undo:              Vec<Record>,
	/// Redo journal, newest last.
	pub redo:              Vec<Record>,
	/// Operations in flight.
	pub running:           Vec<Pending>,
	pending_kinds:         Vec<(u64, PendingKind)>,
	/// Completion listeners for operations requested by automation.
	observers:             Vec<(u64, flume::Sender<Result<String, String>>)>,
	/// LFS and sparse checkout state (Preferences › Repository).
	pub prefs:             Option<RepoPrefs>,
	/// The AI answer shown in the inspector.
	pub ai:                Option<AiPanel>,
	/// Unix seconds of the last successful fetch.
	pub last_fetch:        Option<i64>,
	/// Bumped on every change the views render.
	pub version:           u64,
	/// How diffs treat whitespace (every opened diff asks with it).
	pub whitespace:        Whitespace,
	/// Active graph ref visibility and pinned-branch state.
	pub visibility:        RefVisibility,
	/// AI staging in progress or its last outcome (the WIP banner).
	pub staging:           Option<AiStaging>,
	/// Active interactive rebase or cherry-pick session.
	pub rebase:            Option<RebaseSession>,
	/// The plan being run and its operation's ticket.
	rebase_run:            Option<(u64, RebaseSession)>,
	/// The plan whose run failed, until a status read tells whether git stopped
	/// in the middle of it or it can be shown again.
	rebase_failed:         Option<RebaseSession>,
	/// Monotonic counter assigning unique IDs to each [`RebaseSession`].
	rebase_seq:            u64,
	/// Compose asked with nothing staged: its patch is requested once the
	/// Stage all it started finishes.
	compose_after_stage:   bool,
	/// Pending commit waiting for `Op::StageAll` (`Cmd+Shift+Enter`).
	commit_after_stage:    Option<Op>,
	/// Last auto-populated commit template / pending merge message, so clearing
	/// the composer does not immediately re-fill it on the next poll.
	applied_template:      Option<(String, String)>,
	/// The composer's message is `HEAD`'s, filled in for an amend.
	head_filled:           bool,
	/// Last message [`Self::propose_message`] filled in.
	proposed:              Option<(String, String)>,
	/// AI staging tickets whose answers are no longer wanted
	/// ([`Self::take_canceled`]).
	canceled:              Vec<u64>,
	/// Back / forward history of selections and open files.
	nav:                   Nav,
	/// Latest tickets.
	tickets:               Tickets,
	/// Stored file reads by ticket ([`Self::read_blob`]): `None` until their
	/// answer arrived.
	blobs:                 HashMap<u64, Option<Blob>>,
	/// Branch comparisons not taken yet ([`Self::compare_branch`]).
	comparisons:           Vec<Comparison>,
	/// The newest [`Self::refresh`] not answered yet: its ticket and when it
	/// was asked.
	refreshing:            Option<(u64, Instant)>,
	/// Polls leave the repository be until then ([`POLL_REST`]).
	rest_until:            Option<Instant>,
	/// The status reads applied ([`Self::status_read`]).
	read:                  StatusRead,
	/// Repository-wide text encoding from the last [`Self::configure`].
	default_encoding:      Encoding,
	/// Configured GPG program override from the last [`Self::configure`].
	gpg_program:           String,
	/// Per-file text encoding overrides (toolbar selector).
	file_encodings:        HashMap<String, Encoding>,
	/// 100-file decoded content LRU cache for rapid file switching.
	file_cache:            FileContentCache,
	/// Bounded cache of verified commit signatures by OID (off-critical-path).
	signatures:            FastHashMap<Oid, Option<Signature>>,
	/// Bounded cache of immutable [`CommitDetail`] snapshots for instant
	/// back/forward and arrow-key revisiting.
	detail_cache:          FastHashMap<Oid, Rc<CommitDetail>>,
	/// Structured dubious-ownership error when git refused to read this
	/// repository (`safe.directory`).
	pub untrusted:         Option<UntrustedRepo>,
	/// Pending interactive auth or passphrase prompt from a failed operation.
	auth_prompt:           Option<AuthPrompt>,
	/// Pending non-fast-forward push rejection for recovery UI.
	push_rejected:         Option<PushRejected>,
}

/// AI-assisted staging of the working tree ([`crate::ai_stage`]).
pub struct AiStaging {
	/// What the user asked to stage.
	pub instruction: String,
	/// The run's latest progress line.
	pub progress:    String,
	/// The outcome once finished (`Err`: why it failed).
	pub done:        Option<Result<ai_stage::Outcome, String>>,
	/// While its units are read: their job's ticket and the model to ask.
	reading:         Option<(u64, Ai)>,
	/// The judgments, once the units arrived (until decided).
	judge:           Option<ai_stage::Judge>,
	/// While the accepted units are staged: the op's ticket and the outcome
	/// it reports once it succeeds.
	applying:        Option<(u64, ai_stage::Outcome)>,
}

/// A file's diff read beside the open one ([`RepoSession::peek_file`]): the
/// phone's long-press sheet previews its first hunk.
pub struct Peek {
	/// What was asked for.
	pub request:     DiffRequest,
	/// The diff, once read.
	pub doc:         Option<Arc<DiffDoc>>,
	/// Why it could not be read.
	pub error:       Option<String>,
	/// Its engine reads no previews (a remote host's older Tern): the asker
	/// shows what it knows instead, with no error.
	pub unsupported: bool,
}

impl AiStaging {
	/// Whether the run is still going.
	pub const fn running(&self) -> bool {
		self.reading.is_some() || self.judge.is_some() || self.applying.is_some()
	}

	/// A banner state without a run behind it (screenshots): `done: None`
	/// shows `progress` as if it were running.
	pub const fn shown(
		instruction: String,
		progress: String,
		done: Option<Result<ai_stage::Outcome, String>>,
	) -> Self {
		Self { instruction, progress, done, reading: None, judge: None, applying: None }
	}
}

impl RepoSession {
	/// Opens `root` (already resolved to a toplevel) and starts loading it.
	#[cfg(desktop)]
	pub fn open(
		root: PathBuf,
		config: GitConfig,
		cache_dir: Option<PathBuf>,
		waker: &stencil_thread::Later,
		visibility: RefVisibility,
	) -> Self {
		let default_encoding = config.encoding;
		let gpg_program = config.gpg_program.clone();
		let repo = Repo { root: root.clone(), config };
		let worker = Worker::spawn(
			repo,
			cache_dir,
			FIRST_PAGE,
			visibility.clone(),
			stencil_thread::Wake::Later(waker.clone()),
		);
		let mut session = Self::with_engine(RepoPlace::local(root), Box::new(worker), visibility);
		session.default_encoding = default_encoding;
		session.gpg_program = gpg_program;
		session
	}

	/// The repository at `place` (a worktree root there), whose jobs run on
	/// `worker` ([`Job::Open`] is submitted here).
	pub fn with_engine(
		place: RepoPlace,
		worker: Box<dyn Engine>,
		visibility: RefVisibility,
	) -> Self {
		let RepoPlace { host, root } = place;
		let snapshot = worker.submit(Job::Open);
		let name = root
			.file_name()
			.map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned());
		let snap = Snapshot { path: root.clone(), name, ..Snapshot::default() };
		Self {
			root,
			host,
			worker,
			snap: Rc::new(snap),
			history: 0,
			ready: false,
			limit: FIRST_PAGE,
			sel: Selection::None,
			detail_deferred: false,
			last_focused: None,
			detail: None,
			range: None,
			reviews: Vec::new(),
			all_files: false,
			open: None,
			merge: None,
			parked: Vec::new(),
			merge_loads: 0,
			peek: None,
			search: None,
			author_filter: HashSet::default(),
			commit_stats: Rc::new(RefCell::new(CommitStatsCache::default())),
			stats_constraints: RowStatsConstraints::default(),
			stats_loading: false,
			stats_version: 0,
			stats_evictions: 0,
			stats_in_flight: HashSet::default(),
			stats_batches: HashMap::default(),
			stats_failed: HashSet::default(),
			stats_unsupported: false,
			blame_noted: false,
			reveal: None,
			composer: Composer::default(),
			checked: BTreeSet::new(),
			only: Only::default(),
			undo: Vec::new(),
			redo: Vec::new(),
			running: Vec::new(),
			pending_kinds: Vec::new(),
			observers: Vec::new(),
			prefs: None,
			ai: None,
			last_fetch: None,
			version: 1,
			whitespace: Whitespace::Exact,
			visibility,
			staging: None,
			rebase: None,
			rebase_run: None,
			rebase_failed: None,
			rebase_seq: 0,
			compose_after_stage: false,
			commit_after_stage: None,
			applied_template: None,
			head_filled: false,
			proposed: None,
			canceled: Vec::new(),
			nav: Nav::default(),
			tickets: Tickets { snapshot, ..Tickets::default() },
			blobs: HashMap::default(),
			comparisons: Vec::new(),
			refreshing: None,
			rest_until: None,
			read: StatusRead::default(),
			default_encoding: Encoding::default(),
			gpg_program: String::new(),
			file_encodings: HashMap::default(),
			file_cache: FileContentCache::default(),
			signatures: FastHashMap::default(),
			detail_cache: FastHashMap::default(),
			untrusted: None,
			auth_prompt: None,
			push_rejected: None,
		}
	}

	/// Where it is: its host and root.
	pub fn location(&self) -> RepoPlace {
		RepoPlace::new(self.host, self.root.clone())
	}

	/// Sends new call settings to the worker.
	pub fn configure(&mut self, config: GitConfig) {
		if self.default_encoding != config.encoding {
			self.default_encoding = config.encoding;
			self.file_cache.clear();
		}
		if self.gpg_program != config.gpg_program {
			self.gpg_program.clone_from(&config.gpg_program);
			self.signatures.clear();
			self.detail_cache.clear();
		}
		self.worker.submit(Job::Configure(config));
	}

	/// Active encoding for `path`: its per-file override, else the repository
	/// default.
	pub fn encoding_for(&self, path: &str) -> Encoding {
		self
			.file_encodings
			.get(path)
			.copied()
			.unwrap_or(self.default_encoding)
	}

	/// Sets a per-file encoding override (`None` restores the repository
	/// default) and reloads the open file if it matches `path`.
	pub fn set_file_encoding(&mut self, path: String, encoding: Option<Encoding>) {
		let prev = self.file_encodings.get(&path).copied();
		if prev == encoding {
			return;
		}
		match encoding {
			Some(enc) => {
				self.file_encodings.insert(path.clone(), enc);
			},
			None => {
				self.file_encodings.remove(&path);
			},
		}
		self.file_cache.invalidate_path(&path);
		self
			.worker
			.submit(Job::SetFileEncoding { path: path.clone(), encoding });
		if let Some(open) = &self.open
			&& open.request.path == path
		{
			let req = open.request.clone();
			let mode = open.mode;
			self.load_open(req, mode, true);
		}
		self.touch();
	}

	/// Drops cached content for `path` (e.g., after an inline save).
	pub fn invalidate_file_cache(&mut self, path: &str) {
		self.file_cache.invalidate_path(path);
	}

	/// Updates the commit-graph ref visibility and pinned-branch state, asking
	/// the worker for a snapshot laid out by it.
	pub fn set_visibility(&mut self, visibility: RefVisibility) {
		if self.visibility == visibility {
			return;
		}
		self.visibility = visibility.clone();
		self.tickets.snapshot = self.worker.submit(Job::SetVisibility(Box::new(visibility)));
		self.touch();
	}

	/// The tip commit id of the pinned branch, when pinned and present in the
	/// snapshot.
	pub fn pinned_oid(&self) -> Option<&str> {
		self
			.visibility
			.pinned_oid(&self.snap.head, &self.snap.branches, &self.snap.tags)
	}

	/// Selects and scrolls the graph to the pinned branch's tip commit.
	pub fn jump_pinned(&mut self) -> bool {
		let Some(oid) = self.pinned_oid().map(str::to_owned) else {
			return false;
		};
		self.jump(&oid);
		true
	}

	/// Starts reading stored file `spec` (`<rev>:<repo-relative path>`,
	/// `:0:<path>` for the index) where the repository is, LFS pointers
	/// resolved there; its answer arrives through [`Self::take_blob`] (the
	/// repositories' waker fires). Media viewers call it for a revision's
	/// file and a 3D model's siblings.
	pub fn read_blob(&mut self, spec: String) -> u64 {
		let ticket = self.worker.submit(Job::Blob { spec });
		self.blobs.insert(ticket, None);
		ticket
	}

	/// The answer to [`Self::read_blob`]'s `ticket`, once it arrived (taken
	/// once).
	pub fn take_blob(&mut self, ticket: u64) -> Option<Blob> {
		if !matches!(self.blobs.get(&ticket), Some(Some(_))) {
			return None;
		}
		self.blobs.remove(&ticket).flatten()
	}

	/// Forgets [`Self::read_blob`]'s `ticket`: its asker went (a viewer
	/// closed), so its answer is dropped when it comes instead of kept.
	pub fn cancel_blob(&mut self, ticket: u64) {
		self.blobs.remove(&ticket);
	}

	/// Starts reading `request`'s diff off the UI thread with the open
	/// file's loader, leaving the open file be; it lands in [`Self::peek`]
	/// (replacing any earlier preview).
	pub fn peek_file(&mut self, request: DiffRequest) {
		self.tickets.peek = self.worker.submit(Job::Peek(request.clone()));
		self.peek = Some(Peek { request, doc: None, error: None, unsupported: false });
		self.touch();
	}

	/// Whether a snapshot read after job `ticket` applied: for a mutation
	/// (its ticket is in [`Self::running`] while it runs), the refresh the
	/// worker reads after it, so the views show what it changed.
	pub const fn read_after(&self, ticket: u64) -> bool {
		self.tickets.snapshot >= ticket
	}

	/// Drops the preview (its sheet closed); a late answer is ignored.
	pub fn close_peek(&mut self) {
		if self.peek.take().is_some() {
			self.tickets.peek = 0;
			self.touch();
		}
	}

	/// Marks the views dirty.
	const fn touch(&mut self) {
		self.version += 1;
	}

	/// Applies every queued worker event; returns the patches the AI asked
	/// for, which the session forwards to the provider.
	pub fn poll(&mut self, notes: &mut Notes, quiet: Quiet) -> Vec<AiPatch> {
		let mut patches = Vec::new();
		for (ticket, event) in self.worker.drain() {
			let read = match &event {
				Event::Status { .. } => Some(Ok(())),
				Event::Snapshot(snap) if !snap.provisional => Some(Ok(())),
				Event::Failed { what, error }
					if matches!(&**what, "refresh" | "status" | "snapshot") =>
				{
					Some(Err(error.clone()))
				},
				_ => None,
			};
			if let Some(patch) = self.apply(ticket, event, notes, quiet) {
				patches.push(patch);
			}
			if let Some(read) = read {
				self.head_read(ticket, &read);
			}
		}
		patches
	}

	/// Reads the source of each [`Comparison`] whose refresh the read of
	/// `ticket` answers, now that the snapshot has the branch checked out; a
	/// read that failed ends it.
	fn head_read(&mut self, ticket: u64, read: &Result<(), String>) {
		for comparison in &mut self.comparisons {
			if !matches!(comparison.step, Compare::Head) || ticket < comparison.ticket {
				continue;
			}
			comparison.step = match (read, self.snap.head.branch()) {
				(Err(error), _) => Compare::Done(Err(error.clone())),
				(Ok(()), None) => Compare::Done(Err(tr!("error.review-detached-head").into_owned())),
				(Ok(()), Some(tip)) => {
					let source =
						ReviewSource::Branch { tip: tip.to_owned(), base: comparison.base.take() };
					Compare::Source(self.worker.submit(Job::Review(source.clone())), source)
				},
			};
			self.version += 1;
		}
	}

	/// Ends the [`Comparison`] whose source `ticket` reads, with `error` when
	/// it could not; false when `ticket` is no comparison's.
	fn compared(&mut self, ticket: u64, error: Option<&str>) -> bool {
		for comparison in &mut self.comparisons {
			if let Compare::Source(asked, source) = &comparison.step
				&& *asked == ticket
			{
				comparison.step = Compare::Done(match error {
					Some(error) => Err(error.to_owned()),
					None => Ok(source.clone()),
				});
				self.version += 1;
				return true;
			}
		}
		false
	}

	/// Applies one worker event (see the module docs for ticket rules).
	fn apply(
		&mut self,
		ticket: u64,
		event: Event,
		notes: &mut Notes,
		quiet: Quiet,
	) -> Option<AiPatch> {
		let _span = tracing::trace_span!("repo_event", ticket).entered();
		if matches!(&event, Event::Status { .. })
			|| matches!(&event, Event::Snapshot(s) if !s.provisional)
		{
			self.refresh_answered(ticket, Instant::now());
		}
		if let Event::Failed { what, .. } = &event
			&& matches!(&**what, "refresh" | "status" | "snapshot")
		{
			self.refresh_answered(ticket, Instant::now());
			self.read_landed(true);
		}
		match event {
			Event::Snapshot(snap) => {
				// A reconnect replays Open with its original ticket. Never
				// replace live status with a preview, even under the same ticket.
				if snap.provisional && (self.ready || ticket < self.tickets.snapshot) {
					return None;
				}
				tracing::debug!(
					ticket,
					commits = snap.commits.len(),
					has_more = snap.has_more,
					provisional = snap.provisional,
					"snapshot applied"
				);
				self.tickets.snapshot = self.tickets.snapshot.max(ticket);
				self.ready |= !snap.provisional;
				self.untrusted = None;
				if !snap.provisional {
					self.read_landed(false);
				}
				let changed = !snap.provisional && self.open_changed(&snap.working);
				let head_changed = !snap.provisional && self.snap.head != snap.head;
				if !snap.provisional {
					self.file_cache.invalidate_working();
				}
				self.set_snapshot(Rc::from(snap));
				if head_changed
					&& let Some(open) = &mut self.open
					&& matches!(open.blame_rev(), Rev::Worktree | Rev::Index)
				{
					// Keep stale blame painted until the fresh read arrives so
					// the gutter does not collapse and re-expand.
					open.blame_requested = None;
					self.tickets.blame = 0;
				}
				self.after_snapshot(changed, notes);
			},
			Event::Worktree { path, changes, diff_counts } => {
				let index = self.snap.worktrees.iter().position(|tree| {
					tree.kind == crate::model::WorktreeKind::Linked
						&& tree.path == path
						&& (tree.changes != changes || tree.diff_counts != diff_counts)
				})?;
				let tree = &mut Rc::make_mut(&mut self.snap).worktrees[index];
				tree.changes = changes;
				tree.diff_counts = diff_counts;
			},
			Event::Status { working, operation, commit_template } => {
				if ticket < self.tickets.snapshot {
					return None;
				}
				self.untrusted = None;
				self.read_landed(false);
				if self.snap.working == working
					&& self.snap.operation == operation
					&& self.snap.commit_template == commit_template
				{
					self.restore_rebase();
					return None;
				}
				let changed = self.open_changed(&working);
				self.file_cache.invalidate_working();
				let snap = Rc::make_mut(&mut self.snap);
				snap.working = working;
				snap.operation = operation;
				snap.commit_template = commit_template;
				self.after_status(changed);
				self.restore_rebase();
				self.apply_commit_template();
			},
			Event::Detail(mut detail) => {
				if ticket != self.tickets.detail {
					return None;
				}
				if !self.commit_stats.borrow().contains_key(&detail.id) {
					let stat = CommitStat {
						files:     u32::try_from(detail.files.len()).unwrap_or(u32::MAX),
						additions: detail
							.files
							.iter()
							.fold(0_u32, |a, f| a.saturating_add(f.adds)),
						deletions: detail
							.files
							.iter()
							.fold(0_u32, |a, f| a.saturating_add(f.dels)),
					};
					self.stats_failed.remove(&detail.id);
					self.stats_in_flight.remove(&detail.id);
					self
						.commit_stats
						.borrow_mut()
						.insert(detail.id.clone(), stat);
					self.recompute_stats_constraints();
				}
				if detail.signature.is_none() {
					if let Some(cached) = self.signatures.get(&detail.id) {
						detail.signature.clone_from(cached);
					} else {
						self
							.worker
							.submit(Job::VerifySignature { id: detail.id.clone() });
					}
				}
				let rc: Rc<CommitDetail> = Rc::from(detail);
				// A whole tree or a huge change is read again rather than kept.
				if rc.tree.is_none() && rc.files.len() <= DETAIL_CACHE_FILES {
					if self.detail_cache.len() >= DETAIL_CACHE_LIMIT
						&& !self.detail_cache.contains_key(&rc.id)
					{
						self.detail_cache.clear();
					}
					self.detail_cache.insert(rc.id.clone(), Rc::clone(&rc));
				}
				self.detail = Some(rc);
			},
			Event::Range(range) => {
				if ticket != self.tickets.range {
					return None;
				}
				self.range = Some(Rc::from(range));
			},
			Event::Review(detail) => {
				if self.compared(ticket, None) {
					return None;
				}
				let review = self.reviews.iter_mut().find(|r| r.ticket == ticket)?;
				review.detail = Some(Rc::from(detail));
				review.error = None;
			},
			Event::DiffStream(update) => {
				let open = self.open.as_mut().filter(|_| ticket == self.tickets.diff)?;
				Sides::apply(&mut open.sides, ticket, *update);
			},
			Event::Diff(doc) => {
				let open = self.open.as_mut().filter(|_| ticket == self.tickets.diff)?;
				if let Some(sides) = &mut open.sides {
					sides.doc = sides.ticket == ticket;
				}
				let rows = doc.rows.len();
				open.rows.retain(|&r| r < rows);
				open.hunk = open.hunk.min(doc.hunks.len().saturating_sub(1));
				if std::mem::take(&mut open.land_last)
					&& let Some(last) = doc.hunks.last()
				{
					open.hunk = doc.hunks.len() - 1;
					open.seek = Some(last.row);
				}
				open.error = None;
				open.whole = None;
				self.tickets.whole = 0;
				open.doc = Some(Arc::from(doc));
				if let Some(search) = &mut open.search {
					search.hits = diff_hits_with(
						open.doc.as_deref(),
						&search.query,
						search.case,
						search.word,
						search.regex,
					);
					search.cur = search.cur.min(search.hits.len().saturating_sub(1));
				}
			},
			Event::Peek(peeked) => {
				let peek = self.peek.as_mut().filter(|_| ticket == self.tickets.peek)?;
				peek.error = None;
				match peeked {
					Peeked::Doc(doc) => peek.doc = Some(Arc::from(doc)),
					Peeked::Unsupported => peek.unsupported = true,
				}
			},
			Event::File(file) => {
				if ticket != self.tickets.file {
					return None;
				}
				let (path, scope) = {
					let open = self.open.as_ref()?;
					if file.path != open.request.path || file.rev != rev_of(&open.request.scope) {
						return None;
					}
					(open.request.path.clone(), open.request.scope.clone())
				};
				let encoding = self.encoding_for(&path);
				let doc = Rc::from(file);
				self
					.file_cache
					.insert(FileCacheKey { path, scope, encoding }, Rc::clone(&doc));
				let open = self.open.as_mut()?;
				open.error = None;
				open.file = Some(doc);
			},
			Event::WholeSides(file) => {
				let open = self
					.open
					.as_mut()
					.filter(|o| ticket == self.tickets.whole && o.request.path == file.path)?;
				open.whole = Some(Ok(Rc::from(file)));
			},
			Event::FileHistory { path, commits, changes, paths, has_more } => {
				let open = self
					.open
					.as_mut()
					.filter(|o| ticket == self.tickets.history && o.home_path == path)?;
				let newest = commits.first().map(|c| c.id.clone());
				let pick = open.mode == OpenMode::History && open.picked.is_none();
				open.history = Some(Rc::new(commits));
				open.history_changes = Rc::new(changes);
				open.history_paths = Rc::new(paths);
				open.history_more = has_more;
				// History mode shows the newest change until another is picked.
				if pick && let Some(id) = newest {
					self.pick_history(&id);
				}
			},
			Event::Blame { path, rev, blame } => {
				let open = self.open.as_mut().filter(|o| {
					ticket == self.tickets.blame && o.request.path == path && rev == o.blame_rev()
				})?;
				open.blame = Some((rev, Arc::from(*blame)));
				self.tickets.blame = 0;
			},
			Event::Patch { scope, text, agents } => {
				if ticket != self.tickets.patch {
					return None;
				}
				return Some(AiPatch { scope, text, agents });
			},
			Event::HeadMessage { subject, body } => {
				if ticket != self.tickets.head {
					return None;
				}
				if self.composer.amend
					&& (self.composer.summary.is_empty() || self.composer_matches_template())
				{
					self.composer.summary = subject;
					self.composer.body = body;
					self.composer.stamp += 1;
					self.head_filled = true;
				}
			},
			Event::RepoPrefs(prefs) => {
				if ticket != self.tickets.prefs {
					return None;
				}
				self.tickets.prefs = 0;
				self.prefs = Some(prefs);
			},
			Event::Done { op, result } => self.done(ticket, op, result, notes, quiet),
			Event::StageUnits(units) => {
				let staging = self
					.staging
					.as_mut()
					.filter(|s| s.reading.as_ref().is_some_and(|(t, _)| *t == ticket))?;
				let (_, ai) = staging.reading.take()?;
				match units {
					Ok(units) => {
						tracing::debug!(
							units = units.units.len(),
							files = units.paths.len(),
							"ai staging judging"
						);
						let judge = ai_stage::Judge::new(staging.instruction.clone(), ai, units);
						judge.progress().clone_into(&mut staging.progress);
						staging.judge = Some(judge);
					},
					Err(error) => {
						tracing::warn!(error = %error, "ai staging could not read the changes");
						notes.push(Level::Error, tr!("ai-stage.failed"), error.clone());
						staging.done = Some(Err(error));
					},
				}
			},
			Event::Failed { what, error } => {
				if let Some(slot) = self.blobs.get_mut(&ticket) {
					*slot = Some(Blob::Failed(error));
					return None;
				}
				if self.compared(ticket, Some(&error)) {
					return None;
				}
				self.failed(ticket, &what, &error, notes);
			},
			// Viewers take it; nothing the git views render changed.
			Event::Blob { blob, .. } => {
				if let Some(slot) = self.blobs.get_mut(&ticket) {
					*slot = Some(blob);
				}
				return None;
			},
			Event::CommitStats(entries) => {
				self.stats_unsupported = false;
				let mut changed = false;
				{
					let mut stats = self.commit_stats.borrow_mut();
					for (oid, stat) in entries {
						self.stats_failed.remove(&oid);
						self.stats_in_flight.remove(&oid);
						if stats.insert(oid, stat) != Some(stat) {
							changed = true;
						}
					}
					if let Some(batch) = self.stats_batches.remove(&ticket) {
						for oid in batch {
							self.stats_in_flight.remove(&oid);
							if !stats.contains_key(&oid) {
								stats.insert(oid, CommitStat::default());
								changed = true;
							}
						}
					}
				}
				if self.stats_batches.is_empty() {
					self.stats_in_flight.clear();
					self.stats_loading = false;
				}
				if changed {
					self.recompute_stats_constraints();
				}
			},
			Event::RebasePlan(result) => {
				if ticket != self.tickets.rebase_plan {
					return None;
				}
				self.apply_rebase_plan(result, notes);
			},
			Event::MergeConflict(doc) => {
				let merge = self
					.merge
					.as_mut()
					.filter(|m| ticket == self.tickets.merge && m.path == doc.path)?;
				let mut doc = *doc;
				self.merge_loads += 1;
				merge.error = None;
				merge.gone = false;
				merge.seen = conflict_stamps(&self.snap.working, &doc.path);
				merge.doc_gen = self.merge_loads;
				merge.reset_epoch += 1;
				merge.stamp += 1;
				if let Some(at) = self.parked.iter().position(|m| m.path == doc.path) {
					let kept = self.parked.swap_remove(at);
					match kept.doc {
						Some(old) if old.stamp.stages == doc.stamp.stages => {
							doc = MergeDoc { stamp: doc.stamp, edited: doc.edited, ..old };
							merge.current_conflict = kept.current_conflict;
							merge.binary_selection = kept.binary_selection;
							merge.ai_state = kept.ai_state;
							merge.ai_summaries = kept.ai_summaries;
							merge.pre_ai_hunks = kept.pre_ai_hunks;
							merge.ai_summary_collapsed = kept.ai_summary_collapsed;
						},
						_ => notes.push(
							Level::Info,
							tr!("merge.picks-outdated", path = &doc.path),
							tr!("merge.picks-outdated-detail"),
						),
					}
				}
				merge.doc = Some(doc);
			},
			Event::Signature { id, signature } => {
				if self.signatures.len() >= SIGNATURE_CACHE_LIMIT && !self.signatures.contains_key(&id)
				{
					self.signatures.clear();
				}
				self.signatures.insert(id.clone(), signature.clone());
				if let Some(cached) = self.detail_cache.get_mut(&id)
					&& cached.signature != signature
				{
					Rc::make_mut(cached).signature.clone_from(&signature);
				}
				if let Some(current) = self.detail.as_mut()
					&& current.id == id
				{
					if current.signature == signature {
						return None;
					}
					Rc::make_mut(current).signature = signature;
				} else {
					return None;
				}
			},
		}
		self.touch();
		None
	}

	/// A background read failed: surfaces it where it was asked for.
	fn failed(&mut self, ticket: u64, what: &str, error: &str, notes: &mut Notes) {
		if let Some(info) = crate::model::detect_untrusted_repo(error, &self.root) {
			self.untrusted = Some(info);
			return;
		}
		let t = self.tickets;
		if ticket == t.prefs && t.prefs != 0 {
			self.tickets.prefs = 0;
		}
		if what == "merge conflict" {
			if ticket == t.merge
				&& let Some(merge) = &mut self.merge
			{
				merge.error = Some(error.to_owned());
				merge.stamp += 1;
			}
			return;
		}
		if let Some(peek) = self.peek.as_mut().filter(|_| ticket == t.peek) {
			peek.error = Some(error.to_owned());
			return;
		}
		if what == "commit stats" {
			let batch = self.stats_batches.remove(&ticket);
			if error == "unsupported" {
				self.stats_unsupported = true;
				self.stats_batches.clear();
				self.stats_in_flight.clear();
				self.stats_failed.clear();
				self.stats_loading = false;
			} else if error == "superseded" {
				// Evicted from the LIFO utility queue while scrolling fast:
				// release the OIDs without marking them permanently failed so
				// scrolling back re-requests them cleanly.
				if let Some(oids) = batch {
					for oid in oids {
						self.stats_in_flight.remove(&oid);
					}
				}
				self.stats_evictions += 1;
				if self.stats_batches.is_empty() {
					self.stats_in_flight.clear();
					self.stats_loading = false;
				}
			} else {
				if let Some(oids) = batch {
					for oid in oids {
						self.stats_in_flight.remove(&oid);
						self.stats_failed.insert(oid);
					}
				} else if ticket == self.tickets.stats {
					self.stats_failed.extend(self.stats_in_flight.drain());
				}
				if self.stats_batches.is_empty() {
					self.stats_in_flight.clear();
					self.stats_loading = false;
				}
			}
			return;
		}
		if what == "whole sides" {
			// What was drawn from them shows the rows instead; the diff
			// stands (and an older read's failure is moot).
			if let Some(open) = self.open.as_mut().filter(|_| ticket == t.whole) {
				open.whole = Some(Err(error.to_owned()));
			}
			return;
		}
		if matches!(what, "blame" | "blame unsupported") {
			if let Some(open) = self.open.as_mut().filter(|_| ticket == t.blame) {
				open.blame = None;
				self.tickets.blame = 0;
				if what == "blame unsupported" && !std::mem::replace(&mut self.blame_noted, true) {
					notes.push(Level::Info, tr!("repo.load-blame-failed"), error);
				}
			}
			tracing::debug!(error, "git blame unavailable");
			return;
		}
		if what == "verify signature" {
			tracing::debug!(error, "git signature verification unavailable");
			return;
		}
		if let Some(open) = &mut self.open
			&& (ticket == t.diff || ticket == t.file || ticket == t.history)
		{
			open.error = Some(error.to_owned());
			return;
		}
		if let Some(review) = self.reviews.iter_mut().find(|r| r.ticket == ticket) {
			review.error = Some(error.to_owned());
			return;
		}
		if ticket == t.rebase_plan {
			self.rebase = None;
			notes.push(Level::Error, tr!("repo.rebase-load-failed"), error);
			return;
		}
		if ticket == t.patch
			&& let Some(ai) = &mut self.ai
		{
			ai.state = AiState::Failed(error.to_owned());
			return;
		}
		let title = match what {
			"detail" => tr!("repo.load-detail-failed").into_owned(),
			"range" | "batch" => tr!("repo.load-range-failed").into_owned(),
			"review" => tr!("repo.load-review-failed").into_owned(),
			"peek" => tr!("repo.load-peek-failed").into_owned(),
			"file" => tr!("repo.load-file-failed").into_owned(),
			"file history" => tr!("repo.load-file-history-failed").into_owned(),
			"patch" => tr!("repo.load-patch-failed").into_owned(),
			"head message" => tr!("repo.load-head-message-failed").into_owned(),
			"repository preferences" => tr!("repo.load-repository-preferences-failed").into_owned(),
			"snapshot" => tr!("repo.load-snapshot-failed").into_owned(),
			"status" => tr!("repo.load-status-failed").into_owned(),
			"refresh" => tr!("repo.load-refresh-failed").into_owned(),
			"diff" => tr!("repo.load-diff-failed").into_owned(),
			_ => tr!("repo.load-other-failed", what = what),
		};
		notes.push(Level::Error, title, error);
	}

	/// An operation finished.
	fn done(
		&mut self,
		ticket: u64,
		op: Op,
		result: Result<Outcome, String>,
		notes: &mut Notes,
		quiet: Quiet,
	) {
		self.running.retain(|p| p.ticket != ticket);
		self.pending_kinds.retain(|(id, _)| *id != ticket);
		if let Some(staging) = &mut self.staging
			&& let Some((_, outcome)) = staging.applying.take_if(|(id, _)| *id == ticket)
		{
			staging.done = Some(result.as_ref().map(|_| outcome).map_err(Clone::clone));
		}
		let plan = self.rebase_run.take_if(|(id, _)| *id == ticket);
		if let Some(at) = self.observers.iter().position(|(id, _)| *id == ticket) {
			let (_, sender) = self.observers.swap_remove(at);
			let answer = result
				.as_ref()
				.map(|outcome| outcome.message.clone())
				.map_err(Clone::clone);
			let _ = sender.send(answer);
		}
		match result {
			Ok(outcome) => {
				match (&op, outcome.record) {
					(Op::Undo(record), _) => self.redo.push(record.clone()),
					(Op::Redo(record), _) => self.undo.push(record.clone()),
					(_, Some(record)) => {
						self.undo.push(record);
						self.redo.clear();
					},
					(_, None) => {},
				}
				match &op {
					Op::Commit { summary, body, .. } => {
						// A message typed since (hooks take their time) is the next
						// commit's.
						let sent =
							self.composer.summary.trim() == *summary && self.composer.body.trim() == *body;
						if sent {
							self.clear_message();
							self.applied_template = None;
						}
						self.composer.amend = false;
						self.composer.no_verify = false;
						self.head_filled = false;
						self.checked.clear();
					},
					Op::Stash(Some(message)) | Op::StashFiles { message: Some(message), .. }
						if self.composer.summary.trim() == message =>
					{
						self.composer.summary.clear();
						self.composer.stamp += 1;
					},
					Op::Reword { .. } | Op::RewordCommit { .. } => self.ai = None,
					Op::Fetch { .. } | Op::FetchRemote(_) | Op::Pull(_) => {
						self.last_fetch = Some(jiff::Timestamp::now().as_second());
					},
					Op::StageHunk { path, .. } => {
						// The index moved under the edited file: fresh bases.
						if let Some(open) = self
							.open
							.as_ref()
							.filter(|o| o.request.path == *path && o.mode == OpenMode::File)
						{
							let request = open.request.clone();
							self.load_open(request, OpenMode::File, true);
						}
					},
					Op::StageLines { .. } | Op::UnstageLines { .. } | Op::DiscardLines { .. } => {
						if let Some(open) = &mut self.open {
							open.rows.clear();
							open.anchor = None;
						}
					},
					Op::LfsTrack(_) | Op::LfsUntrack(_) | Op::SparseSet(_) | Op::SparseDisable => {
						self.load_prefs();
					},
					Op::StageAll => {
						if std::mem::take(&mut self.compose_after_stage) {
							self.tickets.patch = self
								.worker
								.submit(Job::Patch { scope: Scope::Staged, agents: false });
						}
						if let Some(commit_op) = self.commit_after_stage.take() {
							self.run(commit_op, notes);
						}
					},
					Op::SaveConflictResolution { path, stage: true, .. }
					| Op::TakeConflictSide { path, .. } => {
						self.parked.retain(|m| m.path != *path);
						if self.merge.as_ref().is_some_and(|m| m.path == *path) {
							self.discard_conflict();
						}
					},
					Op::Abort => {
						self.parked.clear();
						self.discard_conflict();
					},
					// Run again after its passphrase was asked for: the plan the
					// failure brought back is done.
					Op::InteractiveRebase { steps, .. } | Op::InteractiveCherryPick { steps } => {
						self.rebase.take_if(|plan| plan.plan_steps() == *steps);
						self
							.rebase_failed
							.take_if(|plan| plan.plan_steps() == *steps);
					},
					Op::Deepen(_) | Op::Unshallow | Op::Maintenance => {
						self.detail_cache.clear();
					},
					_ => {},
				}
				if quiet.success || ticket == self.tickets.fetch {
					return;
				}
				if let Some(commit) = outcome.commit {
					notes.committed(
						RepoPlace::new(self.host, self.root.clone()),
						outcome.message,
						commit,
					);
				} else {
					let level = if outcome.unchanged {
						Level::Info
					} else {
						Level::Success
					};
					notes.push(level, outcome.message, "");
				}
			},
			Err(error) => {
				if let Some((_, plan)) = plan {
					self.rebase_failed = Some(plan);
				}
				match &op {
					// Still to be undone (or redone) once what stopped it is gone.
					Op::Undo(record) => self.undo.push(record.clone()),
					Op::Redo(record) => self.redo.push(record.clone()),
					Op::StageAll => self.commit_after_stage = None,
					_ => {},
				}
				if matches!(op, Op::StageAll)
					&& std::mem::take(&mut self.compose_after_stage)
					&& let Some(ai) = &mut self.ai
				{
					ai.state = AiState::Failed(error.clone());
				}
				if !matches!(op, Op::Undo(_) | Op::Redo(_))
					&& ticket != self.tickets.fetch
					&& let Some(kind) = crate::ops::classify_auth_error(&error)
				{
					self.auth_prompt = Some(AuthPrompt { op, kind, detail: error });
					return;
				}
				let recoverable_push = match &op {
					Op::Push { force: false } => true,
					Op::PushBranch { local, remote, remote_branch } => {
						self.snap.head.branch() == Some(local.as_str())
							&& self
								.snap
								.branches
								.iter()
								.find(|b| b.remote.is_none() && b.name == *local)
								.is_some_and(|branch| {
									let target = format!("{remote}/{remote_branch}");
									branch.upstream.as_deref() == Some(target.as_str())
										|| (branch.upstream.is_none()
											&& local == remote_branch
											&& (remote == "origin" || self.snap.remotes.len() == 1))
								})
					},
					_ => false,
				};
				if recoverable_push && is_non_fast_forward_push_error(&error) {
					self.push_rejected = Some(PushRejected { op, detail: error });
					return;
				}
				if !quiet.failure {
					notes.push(
						Level::Error,
						tr!("repo.operation-failed", operation = op_label(&op)),
						error,
					);
				}
			},
		}
	}

	/// The graph can render a preview before [`Self::ready`] permits writes.
	pub fn has_snapshot(&self) -> bool {
		self.ready || self.snap.provisional
	}

	/// Replaces the whole snapshot (history, refs and status).
	pub fn set_snapshot(&mut self, snap: Rc<Snapshot>) {
		self.snap = snap;
		self.history += 1;
		self.stats_failed.clear();
	}

	/// Changes with every [`Self::set_snapshot`] and only then: equal values
	/// mean the commits, their layout and every ref are unchanged, whatever
	/// happened to the working tree.
	pub const fn history(&self) -> u64 {
		self.history
	}

	/// Keeps selection, detail and the open diff consistent with a new
	/// snapshot; `changed`: the open file's status entry changed
	/// ([`Self::open_changed`]).
	fn after_snapshot(&mut self, changed: bool, notes: &mut Notes) {
		self.recompute_search_hits();
		// A truncated or history-only preview can't tell us a selected
		// commit or an open working-tree file is gone.
		if self.snap.provisional {
			return;
		}
		if self.rebase.as_ref().is_some_and(|r| {
			r.mode == RebaseMode::Rebase && r.head_oid.as_deref() != self.snap.head.oid()
		}) {
			if self.rebase.take().is_some_and(|r| r.is_modified()) {
				notes.push(
					Level::Info,
					tr!("repo.rebase-outdated"),
					tr!("repo.rebase-outdated-detail"),
				);
			}
			self.tickets.rebase_plan = 0;
		}
		if let Selection::Commits { ids, anchor } = &mut self.sel {
			let snap = &self.snap;
			ids.retain(|id| {
				snap.has_more
					|| snap.commits.iter().any(|c| &c.id == id)
					|| snap.stashes.iter().any(|s| &s.target == id)
			});
			if ids.is_empty() {
				self.sel = Selection::None;
				self.detail = None;
				self.range = None;
			} else if !ids.contains(anchor) {
				anchor.clone_from(&ids[0]);
			}
		}
		self.after_status(changed);
		self.restore_rebase();
		self.apply_commit_template();
	}

	/// Shows the plan whose run failed again, unless git stopped in the middle
	/// of it or the branch it was made for moved on.
	fn restore_rebase(&mut self) {
		let Some(mut plan) = self.rebase_failed.take() else {
			return;
		};
		let fits =
			plan.mode == RebaseMode::CherryPick || plan.head_oid.as_deref() == self.snap.head.oid();
		if fits && self.snap.operation.is_none() && self.rebase.is_none() {
			plan.version += 1;
			self.rebase = Some(plan);
			self.touch();
		}
	}

	/// Keeps the conflict resolver in step with the new status: reads the
	/// document again when the path's stages or its file changed (a rebase went
	/// on to its next commit), closes it when the path is no longer unmerged,
	/// or marks it [`MergeSession::gone`] while it holds unsaved picks.
	fn follow_conflicts(&mut self) {
		let working = &self.snap.working;
		self
			.parked
			.retain(|m| conflict_stamps(working, &m.path).is_some());
		// One still loading is about to tell for itself.
		let Some(merge) = self
			.merge
			.as_mut()
			.filter(|m| m.doc.is_some() || m.error.is_some())
		else {
			return;
		};
		match conflict_stamps(working, &merge.path) {
			None if merge.is_dirty() => {
				if !merge.gone {
					merge.gone = true;
					merge.stamp += 1;
				}
			},
			None => self.close_conflict(),
			Some(now) if merge.gone || merge.seen.is_some_and(|seen| seen != now) => {
				let path = merge.path.clone();
				self.close_conflict();
				self.load_conflict(path);
			},
			Some(now) => merge.seen = Some(now),
		}
	}

	/// Whether the open working-tree file's status entry in `working` differs
	/// from the current one, or carries no stamp for the open scope (a host
	/// running an older Tern), so a change to its content cannot be ruled
	/// out. False when no working-tree diff is open.
	fn open_changed(&self, working: &Working) -> bool {
		let Some(open) = &self.open else {
			return false;
		};
		let scope = &open.request.scope;
		if !matches!(scope, Scope::Staged | Scope::Unstaged) {
			return false;
		}
		let path = &open.request.path;
		let new = working.files.iter().find(|f| &f.path == path);
		let old = self.snap.working.files.iter().find(|f| &f.path == path);
		new != old || new.is_some_and(|f| f.stamp(scope) == 0)
	}

	/// Keeps a working-tree diff in step with the new status: reloads it
	/// when its file's entry `changed` ([`Self::open_changed`]), switches it
	/// to the other scope when its own emptied, closes it when its file left
	/// the status. Shows every kind again in a list left without the one it
	/// showed alone, or with it alone.
	fn after_status(&mut self, changed: bool) {
		let files = &self.snap.working.files;
		self.checked.retain(|p| files.iter().any(|f| &f.path == p));
		self.follow_conflicts();
		let files = &self.snap.working.files;
		let keeps = |kind: Change, side: fn(&WorkingFile) -> Option<Change>| {
			let mut kinds = files.iter().filter_map(side);
			kinds.clone().any(|c| c == kind) && kinds.any(|c| c != kind)
		};
		self.only.unstaged = self.only.unstaged.filter(|&k| keeps(k, |f| f.unstaged));
		self.only.staged = self.only.staged.filter(|&k| keeps(k, |f| f.staged));
		let Some(open) = &self.open else {
			return;
		};
		let scope = open.request.scope.clone();
		if !matches!(scope, Scope::Staged | Scope::Unstaged) {
			return;
		}
		if open.held {
			if changed {
				let (request, mode) = (open.request.clone(), open.mode);
				self.load_open(request, mode, true);
			}
			return;
		}
		let file = self
			.snap
			.working
			.files
			.iter()
			.find(|f| f.path == open.request.path);
		let (staged, unstaged) = file.map_or_default(|f| (f.staged.is_some(), f.unstaged.is_some()));
		let next = match scope {
			Scope::Staged if staged => Some(Scope::Staged),
			Scope::Unstaged if unstaged => Some(Scope::Unstaged),
			_ if staged => Some(Scope::Staged),
			_ if unstaged => Some(Scope::Unstaged),
			_ => None,
		};
		match next {
			Some(next) if next == scope && !changed => {},
			Some(scope) => {
				let mode = open.mode;
				let mut request = open.request.clone();
				request.scope = scope;
				self.load_open(request, mode, true);
			},
			None => {
				self.open = None;
				self.tickets.blame = 0;
			},
		}
	}

	// ---------------------------------------------------------------- reads

	/// Re-reads status (and history when refs moved), whatever an earlier
	/// refresh costs: window focus, a finished command, a manual refresh.
	/// Periodic polls ask [`Self::poll_due`] first.
	pub fn refresh(&mut self) {
		self.ask_refresh();
	}

	/// [`Self::refresh`], returning its ticket.
	fn ask_refresh(&mut self) -> u64 {
		let ticket = self.worker.submit(Job::Refresh);
		self.refreshing = Some((ticket, Instant::now()));
		ticket
	}

	/// Starts comparing the branch checked out now with `base` (`None`: the
	/// branch it is compared with by default), for a command that waits on it:
	/// reads `HEAD` again, which may have moved since the last snapshot, then
	/// the comparison. The answer goes to [`Self::take_comparison`] and to no
	/// review.
	pub fn compare_branch(&mut self, base: Option<String>) -> u64 {
		let ticket = self.ask_refresh();
		self
			.comparisons
			.push(Comparison { ticket, base, step: Compare::Head });
		ticket
	}

	/// The answer to [`Self::compare_branch`]'s `ticket` once it is there
	/// (taken once): the source comparing the branch, which can be read, or
	/// why there is none.
	pub fn take_comparison(&mut self, ticket: u64) -> Option<Result<ReviewSource, String>> {
		let at = self
			.comparisons
			.iter()
			.position(|c| c.ticket == ticket && matches!(c.step, Compare::Done(_)))?;
		match self.comparisons.swap_remove(at).step {
			Compare::Done(answer) => Some(answer),
			Compare::Head | Compare::Source(..) => None,
		}
	}

	/// Whether a periodic poll may refresh it at `now`: no refresh is
	/// unanswered, and it rested [`POLL_REST`] times the last one's duration
	/// since that one was answered.
	pub fn poll_due(&self, now: Instant) -> bool {
		self.refreshing.is_none() && self.rest_until.is_none_or(|until| now >= until)
	}

	/// Notes an event answering a refresh with `ticket` at `now`: the worker
	/// answers a run of queued refreshes once, with the newest ticket, so it
	/// answers every refresh asked up to `ticket`.
	fn refresh_answered(&mut self, ticket: u64, now: Instant) {
		let Some((asked, at)) = self.refreshing.filter(|&(asked, _)| ticket >= asked) else {
			return;
		};
		let took = now.saturating_duration_since(at);
		tracing::trace!(ticket = asked, took_ms = took.as_millis(), "refresh answered");
		self.refreshing = None;
		self.rest_until = Some(now + took * POLL_REST);
		self.read.took = took;
	}

	/// Counts a status read that landed, or `failed` ([`Self::status_read`]).
	fn read_landed(&mut self, failed: bool) {
		self.read.count += 1;
		self.read.at = Some(Instant::now());
		self.read.failed = failed;
	}

	/// The status reads applied so far: their number moves with each one
	/// that landed (the working tree in [`Self::snap`] may be unchanged).
	pub const fn status_read(&self) -> StatusRead {
		self.read
	}

	/// The working tree as [`stencil_vcs::git::GitRepo::status`] reports it,
	/// from the latest snapshot: what the Files pane shows of a repository
	/// whose status runs it lends here. This read lists every untracked file
	/// (where `git status` alone collapses a wholly untracked folder, so the
	/// untracked count may be higher) and a rename as one path.
	pub fn worktree_status(&self) -> stencil_vcs::WorktreeStatus {
		let entries = self
			.snap
			.working
			.files
			.iter()
			.map(|f| stencil_vcs::PathStatus {
				path:   f.path.clone().into_bytes(),
				status: file_status(f),
				dir:    false,
			})
			.collect();
		stencil_vcs::WorktreeStatus { summary: self.worktree_summary(), entries }
	}

	/// The branch and change counts of [`Self::worktree_status`], without
	/// listing the files: what the pane headers show of a repository a git
	/// view keeps reading.
	pub fn worktree_summary(&self) -> stencil_vcs::WorktreeSummary {
		use stencil_vcs::{FileStatus, WorktreeSummary};

		let snap = &self.snap;
		let branch = snap.head.branch();
		let tracking = branch.and_then(|name| {
			snap
				.branches
				.iter()
				.find(|b| b.remote.is_none() && b.name == name)
		});
		let mut summary = WorktreeSummary {
			branch: branch.map(str::to_owned),
			commit: snap.head.oid().map(str::to_owned),
			upstream: tracking.and_then(|b| b.upstream.clone()),
			ahead: tracking.map_or(0, |b| b.ahead),
			behind: tracking.map_or(0, |b| b.behind),
			..WorktreeSummary::default()
		};
		for f in &snap.working.files {
			match file_status(f) {
				FileStatus::Conflicted => summary.conflicted += 1,
				FileStatus::Untracked => summary.untracked += 1,
				_ => {
					summary.staged += u32::from(f.staged.is_some());
					summary.modified += u32::from(f.unstaged.is_some());
				},
			}
		}
		summary
	}

	/// Explicit reload: re-read the graph and all worktrees even when refs
	/// match.
	pub fn reload(&mut self) {
		self.stats_failed.clear();
		self.stats_unsupported = false;
		self.tickets.snapshot = self
			.worker
			.submit(Job::Snapshot { limit: self.snap.limit.max(FIRST_PAGE) });
	}

	/// Doubles the history limit (graph paging), up to [`MAX_LIMIT`].
	///
	/// No-ops while a page is already in flight or when no older commits
	/// remain.
	pub fn load_more(&mut self) {
		if !self.can_load_more() {
			return;
		}
		self.limit = (self.limit * 2).min(MAX_LIMIT);
		self.tickets.snapshot = self.worker.submit(Job::Snapshot { limit: self.limit });
		self.touch();
	}

	/// Whether an older history page can be requested right now.
	pub fn can_load_more(&self) -> bool {
		self.snap.has_more && self.limit < MAX_LIMIT && !self.loading_more()
	}

	/// Whether a history page is loading.
	pub fn loading_more(&self) -> bool {
		self.snap.commits.len() < self.limit && self.snap.has_more
	}

	/// Loads LFS and sparse checkout state.
	pub fn load_prefs(&mut self) {
		self.tickets.prefs = self.worker.submit(Job::RepoPrefs);
	}

	/// Loads LFS and sparse checkout state when not already loaded or in flight.
	pub fn ensure_prefs(&mut self) {
		if self.prefs.is_none() && self.tickets.prefs == 0 {
			self.load_prefs();
		}
	}

	// ------------------------------------------------------------ selection

	/// Selects the working tree.
	pub fn select_wip(&mut self) {
		self.select_tree(Selection::Wip);
		self.apply_commit_template();
	}

	/// Selects the working tree of the linked worktree at `root`.
	pub fn select_worktree(&mut self, root: PathBuf) {
		self.select_tree(Selection::Worktree(root));
	}

	/// Selects a working tree (`sel`), dropping the commit detail.
	fn select_tree(&mut self, sel: Selection) {
		let before = self.place();
		self.sel = sel;
		self.detail_deferred = false;
		self.last_focused = None;
		self.detail = None;
		self.range = None;
		self.ai = None;
		self.touch();
		self.record(before);
	}

	/// Clears the selection (closes the inspector).
	pub fn clear_selection(&mut self) {
		let before = self.place();
		self.unselect();
		self.record(before);
	}

	/// Clears the selection without recording a history step.
	fn unselect(&mut self) {
		self.sel = Selection::None;
		self.detail_deferred = false;
		self.last_focused = None;
		self.detail = None;
		self.range = None;
		self.ai = None;
		self.touch();
	}

	/// Clicks commit `id`: plain selects it, `extend` (Shift) selects or
	/// contracts the graph range relative to the last focused commit, `toggle`
	/// (⌘) adds or removes it.
	pub fn select_commit(&mut self, id: &str, extend: bool, toggle: bool) {
		let before = self.place();
		self.pick_commit(id, extend, toggle);
		self.record(before);
	}

	/// [`Self::select_commit`] without recording a history step.
	fn pick_commit(&mut self, id: &str, extend: bool, toggle: bool) {
		let index = |id: &str| self.snap.commits.iter().position(|c| c.id == id);
		let ids = match (&self.sel, extend, toggle) {
			(Selection::Commits { ids, anchor }, true, _) => {
				let next_ids: Vec<Oid> = if self.is_graph_filtered() {
					let visible = self.visible_commits();
					let pos = |target: &str| {
						visible
							.iter()
							.position(|&i| self.snap.commits[i].id == target)
					};
					let (Some(anchor_idx), Some(target_idx)) = (pos(anchor), pos(id)) else {
						return self.pick_commit(id, false, false);
					};
					let last_idx = self
						.last_focused
						.as_deref()
						.and_then(pos)
						.unwrap_or(anchor_idx);
					let chosen: HashSet<&str> = ids.iter().map(String::as_str).collect();
					let current: Vec<usize> = visible
						.iter()
						.enumerate()
						.filter(|&(_, &i)| chosen.contains(self.snap.commits[i].id.as_str()))
						.map(|(at, _)| at)
						.collect();
					shift_select_indices(&current, anchor_idx, last_idx, target_idx)
						.into_iter()
						.filter_map(|v_idx| visible.get(v_idx).and_then(|&ci| self.snap.commits.get(ci)))
						.map(|c| c.id.clone())
						.collect()
				} else {
					let (Some(anchor_idx), Some(target_idx)) = (index(anchor), index(id)) else {
						return self.pick_commit(id, false, false);
					};
					let last_idx = self
						.last_focused
						.as_deref()
						.and_then(index)
						.unwrap_or(anchor_idx);
					let chosen: HashSet<&str> = ids.iter().map(String::as_str).collect();
					let current: Vec<usize> = self
						.snap
						.commits
						.iter()
						.enumerate()
						.filter(|(_, c)| chosen.contains(c.id.as_str()))
						.map(|(at, _)| at)
						.collect();
					shift_select_indices(&current, anchor_idx, last_idx, target_idx)
						.into_iter()
						.filter_map(|i| self.snap.commits.get(i).map(|c| c.id.clone()))
						.collect()
				};
				self.sel = Selection::Commits { ids: next_ids, anchor: anchor.clone() };
				self.last_focused = Some(id.to_owned());
				None
			},
			(Selection::Commits { ids, anchor }, false, true) => {
				let mut ids = ids.clone();
				if let Some(at) = ids.iter().position(|i| i == id) {
					ids.remove(at);
					if ids.is_empty() {
						return self.unselect();
					}
					let next_anchor = if anchor != id && ids.contains(anchor) {
						anchor.clone()
					} else {
						let target_idx = index(id).unwrap_or(0);
						ids.iter()
							.min_by_key(|i| index(i).unwrap_or(usize::MAX).abs_diff(target_idx))
							.cloned()
							.unwrap_or_else(|| ids[0].clone())
					};
					let next_focused = self
						.last_focused
						.as_ref()
						.filter(|&lf| lf.as_str() != id && ids.contains(lf))
						.cloned()
						.unwrap_or_else(|| next_anchor.clone());
					self.sel = Selection::Commits { ids, anchor: next_anchor };
					self.last_focused = Some(next_focused);
					None
				} else {
					ids.push(id.to_owned());
					ids.sort_by_cached_key(|i| index(i).unwrap_or(usize::MAX));
					Some(ids)
				}
			},
			_ => Some(vec![id.to_owned()]),
		};
		if let Some(ids) = ids {
			if ids.is_empty() {
				return self.unselect();
			}
			self.sel = Selection::Commits { ids, anchor: id.to_owned() };
			self.last_focused = Some(id.to_owned());
		}
		self.ai = None;
		self.detail_deferred = false;
		self.load_selection();
		self.touch();
	}

	/// Moves the single selection to `id` without requesting commit detail yet,
	/// keeping selection highlight instant during rapid keyboard repeats.
	fn pick_commit_deferred(&mut self, id: &str) {
		self.sel = Selection::Commits { ids: vec![id.to_owned()], anchor: id.to_owned() };
		self.ai = None;
		self.detail_deferred = true;
		self.touch();
	}

	/// Fetches commit detail for the current selection if a fast navigation
	/// step deferred it.
	pub fn flush_selection_detail(&mut self) {
		if self.detail_deferred {
			self.detail_deferred = false;
			self.load_selection();
			self.touch();
		}
	}

	/// Whether a commit detail request is currently deferred.
	#[must_use]
	pub const fn detail_deferred(&self) -> bool {
		self.detail_deferred
	}

	/// Whether `ids` (newest first, length >= 2) are contiguous in the loaded
	/// commit graph.
	pub fn is_contiguous_selection(&self, ids: &[Oid]) -> bool {
		if ids.len() < 2 {
			return false;
		}
		let commits = &self.snap.commits;
		commits
			.iter()
			.position(|c| c.id == ids[0])
			.and_then(|at| commits.get(at..at + ids.len()))
			.is_some_and(|run| run.iter().zip(ids).all(|(c, id)| c.id == *id))
	}

	/// Whether `ids` (newest first) form a linear non-merge chain ending at
	/// `HEAD` with a parent commit and a clean working tree, suitable for
	/// squashing into one commit.
	pub fn can_squash_selection(&self, ids: &[Oid]) -> bool {
		if ids.len() < 2
			|| self.snap.working.is_dirty()
			|| self.snap.head.oid() != Some(ids[0].as_str())
		{
			return false;
		}
		let find = |id: &str| self.snap.commits.iter().find(|c| c.id == id);
		for pair in ids.windows(2) {
			let Some(commit) = find(&pair[0]) else {
				return false;
			};
			if commit.parents.len() != 1 || commit.parents[0] != pair[1] {
				return false;
			}
		}
		find(&ids[ids.len() - 1]).is_some_and(|oldest| oldest.parents.len() == 1)
	}

	/// Requests the detail (one commit) or range/batch detail (several) of the
	/// selection.
	fn load_selection(&mut self) {
		let Selection::Commits { ids, .. } = &self.sel else {
			return;
		};
		if let [id] = ids.as_slice() {
			if self
				.detail
				.as_ref()
				.is_some_and(|d| &d.id == id && (d.tree.is_some() || !self.all_files))
			{
				return;
			}
			if let Some(cached) = self
				.detail_cache
				.get(id)
				.filter(|d| d.tree.is_some() || !self.all_files)
				.cloned()
			{
				self.range = None;
				self.tickets.detail = 0;
				if cached.signature.is_none() && !self.signatures.contains_key(id) {
					self.worker.submit(Job::VerifySignature { id: id.clone() });
				}
				self.detail = Some(cached);
				return;
			}
			self.range = None;
			self.tickets.detail = self
				.worker
				.submit(Job::Detail { id: id.clone(), tree: self.all_files });
		} else if self.is_contiguous_selection(ids) {
			let (newest, oldest) = (ids[0].clone(), ids[ids.len() - 1].clone());
			if self
				.range
				.as_ref()
				.is_some_and(|r| r.ids.is_empty() && r.newest == newest && r.oldest == oldest)
			{
				return;
			}
			self.detail = None;
			self.tickets.range = self.worker.submit(Job::Range { oldest, newest });
		} else {
			if self.range.as_ref().is_some_and(|r| r.ids == *ids) {
				return;
			}
			self.detail = None;
			self.tickets.range = self.worker.submit(Job::Batch { ids: ids.clone() });
		}
	}

	/// Reads what review `source` holds into [`Self::review`] (again: a
	/// branch's tip may have moved), the files read before for the same
	/// source showing until it lands.
	pub fn read_review(&mut self, source: ReviewSource) {
		let ticket = self.worker.submit(Job::Review(source.clone()));
		if let Some(review) = self.reviews.iter_mut().find(|r| r.source == source) {
			review.ticket = ticket;
			review.error = None;
		} else {
			self
				.reviews
				.push(ReviewRead { source, detail: None, error: None, ticket });
		}
		self.touch();
	}

	/// What was read of review `source`, once asked for
	/// ([`Self::read_review`]).
	pub fn review(&self, source: &ReviewSource) -> Option<&ReviewRead> {
		self.reviews.iter().find(|r| r.source == *source)
	}

	/// Whether every review source asked for was read, or could not be.
	pub fn reviews_read(&self) -> bool {
		self
			.reviews
			.iter()
			.all(|r| r.detail.is_some() || r.error.is_some())
	}

	/// Forgets the review sources `keep` says no review reads.
	pub fn keep_reviews(&mut self, keep: impl Fn(&ReviewSource) -> bool) {
		self.reviews.retain(|r| keep(&r.source));
	}

	/// Selects a commit outside the graph (a stash entry) to show its
	/// detail.
	pub fn inspect(&mut self, id: &str) {
		let before = self.place();
		self.sel = Selection::Commits { ids: vec![id.to_owned()], anchor: id.to_owned() };
		self.last_focused = Some(id.to_owned());
		self.ai = None;
		self.detail_deferred = false;
		self.load_selection();
		self.touch();
		self.record(before);
	}

	/// Selects `id` and scrolls the graph to it, paging history in when it
	/// is not loaded yet.
	pub fn jump(&mut self, id: &str) {
		match self
			.snap
			.commits
			.iter()
			.position(|c| c.id == id || c.id.starts_with(id))
		{
			Some(row) => {
				let id = self.snap.commits[row].id.clone();
				self.select_commit(&id, false, false);
				self.reveal = Some(row);
			},
			None => self.load_more(),
		}
		self.touch();
	}

	/// Moves the single selection `delta` rows (J/K, ↑/↓ in the graph).
	pub fn step(&mut self, delta: isize) {
		self.step_inner(delta, false);
	}

	/// Moves the single selection `delta` rows while deferring the heavy commit
	/// detail request until [`Self::flush_selection_detail`] runs.
	pub fn step_deferred(&mut self, delta: isize) {
		self.step_inner(delta, true);
	}

	fn step_inner(&mut self, delta: isize, defer_detail: bool) {
		let commits = &self.snap.commits;
		if commits.is_empty() {
			return;
		}
		if self.is_graph_filtered() {
			let visible = self.visible_commits();
			if visible.is_empty() {
				return;
			}
			let current = match &self.sel {
				Selection::Commits { anchor, .. } => {
					visible.iter().position(|&i| &commits[i].id == anchor)
				},
				_ => None,
			};
			let next_pos =
				current.map_or_default(|at| at.saturating_add_signed(delta).min(visible.len() - 1));
			let row = visible[next_pos];
			let id = commits[row].id.clone();
			if defer_detail {
				let before = self.place();
				self.pick_commit_deferred(&id);
				self.record(before);
			} else {
				self.select_commit(&id, false, false);
			}
			self.reveal = Some(row);
			return;
		}
		let current = self.selected_commit_index();
		let next =
			current.map_or_default(|at| at.saturating_add_signed(delta).min(commits.len() - 1));
		let id = commits[next].id.clone();
		if defer_detail {
			let before = self.place();
			self.pick_commit_deferred(&id);
			self.record(before);
		} else {
			self.select_commit(&id, false, false);
		}
		self.reveal = Some(next);
	}

	/// Index of the current selection's anchor commit in [`Snapshot::commits`].
	fn selected_commit_index(&self) -> Option<usize> {
		match &self.sel {
			Selection::Commits { anchor, .. } => {
				self.snap.commits.iter().position(|c| &c.id == anchor)
			},
			_ => None,
		}
	}

	/// Jumps to the selected commit's first parent (`parents[0]`), or loads
	/// more history if the parent is not loaded yet.
	pub fn step_first_parent(&mut self) {
		let commits = &self.snap.commits;
		if commits.is_empty() {
			return;
		}
		let Some(current) = self.selected_commit_index() else {
			self.jump_first_commit();
			return;
		};
		if let Some(parent_row) = graph::first_parent_index(commits, current) {
			let id = commits[parent_row].id.clone();
			self.select_commit(&id, false, false);
			self.reveal = Some(parent_row);
		} else if !commits[current].parents.is_empty() && self.snap.has_more {
			self.load_more();
		}
	}

	/// Jumps to the selected commit's first non-stash child in graph order.
	pub fn step_first_child(&mut self) {
		let commits = &self.snap.commits;
		if commits.is_empty() {
			return;
		}
		let Some(current) = self.selected_commit_index() else {
			self.jump_first_commit();
			return;
		};
		if let Some(child_row) = graph::first_child_index(commits, &self.snap.stashes, current) {
			let id = commits[child_row].id.clone();
			self.select_commit(&id, false, false);
			self.reveal = Some(child_row);
		}
	}

	/// Jumps to the `HEAD` commit in the graph.
	pub fn jump_head(&mut self) {
		if let Some(oid) = self.snap.head.oid().map(str::to_owned) {
			self.jump(&oid);
		}
	}

	/// Jumps to `HEAD`'s configured upstream commit, if present.
	pub fn jump_head_upstream(&mut self) {
		if let Some(oid) = graph::head_upstream_oid(&self.snap).map(str::to_owned) {
			self.jump(&oid);
		}
	}

	/// Jumps to the first (newest) loaded commit in the graph.
	pub fn jump_first_commit(&mut self) {
		if let Some(first) = self.snap.commits.first() {
			let id = first.id.clone();
			self.select_commit(&id, false, false);
			self.reveal = Some(0);
		}
	}

	/// Jumps to the last (oldest) loaded commit in the graph.
	pub fn jump_last_commit(&mut self) {
		let last = self.snap.commits.len().saturating_sub(1);
		if let Some(commit) = self.snap.commits.get(last) {
			let id = commit.id.clone();
			self.select_commit(&id, false, false);
			self.reveal = Some(last);
		}
	}

	/// Toggles "View all files" (reloads the detail with the tree).
	pub fn toggle_all_files(&mut self) {
		self.all_files = !self.all_files;
		self.load_selection();
		self.touch();
	}

	/// Checks working-tree `paths` for "Stage selected", or unchecks them
	/// when every one already is.
	pub fn toggle_checked(&mut self, paths: &[String]) {
		if paths.iter().all(|p| self.checked.contains(p)) {
			for p in paths {
				self.checked.remove(p);
			}
		} else {
			for p in paths {
				if !self.checked.contains(p) {
					self.checked.insert(p.clone());
				}
			}
		}
		self.touch();
	}

	/// Shows only `kind` changes in the working tree's `scope` list
	/// ([`Scope::Unstaged`] or [`Scope::Staged`]), or every kind again when
	/// it shows only `kind` already.
	pub fn toggle_only(&mut self, scope: &Scope, kind: Change) {
		let only = match scope {
			Scope::Unstaged => &mut self.only.unstaged,
			Scope::Staged => &mut self.only.staged,
			Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. } => return,
		};
		*only = (*only != Some(kind)).then_some(kind);
		self.touch();
	}

	// ---------------------------------------------------------- back / forward

	/// Where the user is now.
	fn place(&self) -> Place {
		Place {
			sel:  self.sel.clone(),
			open: self.open.as_ref().map(|o| {
				let mut request = o.request.clone();
				request.path.clone_from(&o.home_path);
				request.old_path.clone_from(&o.home_old_path);
				request.scope.clone_from(&o.home);
				request.whitespace = Whitespace::Exact;
				(request, o.mode)
			}),
		}
	}

	/// Records `before` as a back step when the user moved away from it:
	/// the forward stack clears, repeats collapse and the oldest step goes
	/// past [`NAV_DEPTH`].
	fn record(&mut self, before: Place) {
		if before == self.place() {
			return;
		}
		self.nav.searching = false;
		self.nav.forward.clear();
		if self.nav.back.last() != Some(&before) {
			self.nav.back.push(before);
			if self.nav.back.len() > NAV_DEPTH {
				self.nav.back.remove(0);
			}
		}
	}

	/// Whether `place` differs from `here` and its selection still exists.
	fn can_visit(&self, place: &Place, here: &Place) -> bool {
		place != here
			&& match &place.sel {
				Selection::Commits { ids, .. } => ids.iter().any(|id| self.has_commit(id)),
				_ => true,
			}
	}

	/// Whether commit `id` is loaded (or may be, while history continues).
	fn has_commit(&self, id: &str) -> bool {
		let snap = &self.snap;
		snap.has_more
			|| snap.commits.iter().any(|c| c.id == id)
			|| snap.stashes.iter().any(|s| s.target == id)
	}

	/// Whether there is somewhere to go `way`.
	pub fn can_travel(&self, way: Travel) -> bool {
		let here = self.place();
		self.nav.stack(way).iter().any(|p| self.can_visit(p, &here))
	}

	/// Goes back or forward one step, skipping steps that no longer exist;
	/// false when there is nowhere to go.
	pub fn travel(&mut self, way: Travel) -> bool {
		let here = self.place();
		let (mut from, mut to) = match way {
			Travel::Back => {
				(std::mem::take(&mut self.nav.back), std::mem::take(&mut self.nav.forward))
			},
			Travel::Forward => {
				(std::mem::take(&mut self.nav.forward), std::mem::take(&mut self.nav.back))
			},
		};
		let mut next = None;
		while let Some(place) = from.pop() {
			if self.can_visit(&place, &here) {
				next = Some(place);
				break;
			}
		}
		if next.is_some() {
			to.push(here);
		}
		(self.nav.back, self.nav.forward) = match way {
			Travel::Back => (from, to),
			Travel::Forward => (to, from),
		};
		let Some(place) = next else {
			return false;
		};
		self.nav.searching = false;
		self.visit(place);
		true
	}

	/// Restores `place`: its selection (dropping commits that are gone,
	/// revealing the anchor in the graph) and its open file.
	fn visit(&mut self, place: Place) {
		self.ai = None;
		self.close_conflict();
		match place.sel {
			Selection::Commits { mut ids, mut anchor } => {
				ids.retain(|id| self.has_commit(id));
				if !ids.contains(&anchor) {
					anchor.clone_from(&ids[0]);
				}
				self.reveal = self.snap.commits.iter().position(|c| c.id == anchor);
				self.sel = Selection::Commits { ids, anchor };
				self.load_selection();
			},
			sel => {
				self.sel = sel;
				self.detail = None;
				self.range = None;
			},
		}
		let now = self.place().open;
		match place.open {
			Some(open) if now.as_ref() == Some(&open) => {},
			Some((mut request, mode)) => {
				request.whitespace = self.whitespace;
				self.load_open(request, mode, false);
				self.after_status(false);
			},
			None => {
				self.open = None;
				self.tickets.blame = 0;
			},
		}
		self.touch();
	}

	// --------------------------------------------------------------- search

	/// Recomputes [`Search::hits`] for the current query and active author
	/// filter.
	fn recompute_search_hits(&mut self) {
		let Some(search) = &mut self.search else {
			return;
		};
		let mut hits = graph_hits(&self.snap.commits, &search.query);
		if !self.author_filter.is_empty() {
			let commits = &self.snap.commits;
			let filter = &self.author_filter;
			hits.retain(|&idx| commits.get(idx).is_some_and(|c| graph::is_by(filter, c)));
		}
		search.hits = hits;
		search.cur = search.cur.min(search.hits.len().saturating_sub(1));
	}

	/// Opens graph search (or keeps it open).
	pub fn open_search(&mut self) {
		if self.search.is_none() {
			self.search = Some(Search::default());
			self.touch();
		}
	}

	/// Asks the graph to scroll the selected commit's anchor back into view.
	fn reveal_selected(&mut self) {
		if let Selection::Commits { anchor, .. } = &self.sel
			&& let Some(row) = self.snap.commits.iter().position(|c| &c.id == anchor)
		{
			self.reveal = Some(row);
		}
	}

	/// Closes graph search.
	pub fn close_search(&mut self) {
		self.search = None;
		self.reveal_selected();
		self.touch();
	}

	/// Sets the graph search query and jumps to the first hit.
	pub fn set_search(&mut self, query: &str) {
		let mode = self.search.as_ref().map_or_default(|s| s.mode);
		self.search = Some(Search { query: query.to_owned(), hits: Vec::new(), cur: 0, mode });
		self.recompute_search_hits();
		self.show_hit();
	}

	/// Sets how graph search displays matches (`Normal` highlight vs `Filter`
	/// list).
	pub fn set_search_mode(&mut self, mode: SearchMode) {
		let Some(search) = &mut self.search else {
			return;
		};
		if search.mode == mode {
			return;
		}
		search.mode = mode;
		let has_hits = !search.hits.is_empty();
		if mode == SearchMode::Filter && has_hits {
			self.show_hit();
		} else {
			self.reveal_selected();
			self.touch();
		}
	}

	/// Toggles between `Normal` highlight and `Filter` list search modes.
	pub fn toggle_search_mode(&mut self) {
		let Some(next) = self.search.as_ref().map(|s| match s.mode {
			SearchMode::Normal => SearchMode::Filter,
			SearchMode::Filter => SearchMode::Normal,
		}) else {
			return;
		};
		self.set_search_mode(next);
	}

	/// Toggles author filter membership for canonical author key `key`.
	pub fn toggle_author_filter(&mut self, key: &str) {
		let key = key.trim().to_lowercase();
		if key.is_empty() {
			return;
		}
		if !self.author_filter.remove(&key) {
			self.author_filter.insert(key);
		}
		self.recompute_search_hits();
		self.reveal_selected();
		self.touch();
	}

	/// Clears every active graph author filter.
	pub fn clear_author_filter(&mut self) {
		if self.author_filter.is_empty() {
			return;
		}
		self.author_filter.clear();
		self.recompute_search_hits();
		self.reveal_selected();
		self.touch();
	}

	/// Whether at least one author filter is active.
	pub fn has_author_filter(&self) -> bool {
		!self.author_filter.is_empty()
	}

	/// Whether the graph commit list is currently filtered by author or search
	/// filter mode.
	pub fn is_graph_filtered(&self) -> bool {
		let (mode, active) = self
			.search
			.as_ref()
			.map_or((SearchMode::Normal, false), |s| (s.mode, !s.query.trim().is_empty()));
		is_filtered_view(&self.author_filter, mode, active)
	}

	/// Commit indices into [`Snapshot::commits`] currently visible in the graph
	/// under active author and search filters.
	pub fn visible_commits(&self) -> Vec<usize> {
		let (hits, mode, active) = self
			.search
			.as_ref()
			.map_or((&[][..], SearchMode::Normal, false), |s| {
				(s.hits.as_slice(), s.mode, !s.query.trim().is_empty())
			});
		visible_commit_indices(&self.snap.commits, &self.author_filter, hits, mode, active)
	}

	/// Revision counter bumped whenever [`Self::commit_stats`] changes.
	pub const fn stats_version(&self) -> u64 {
		self.stats_version
	}

	/// Whether diffstats for `oid` should be requested.
	pub fn needs_commit_stats(&self, oid: &str) -> bool {
		!self.stats_unsupported
			&& !self.commit_stats.borrow().contains_key(oid)
			&& !self.stats_failed.contains(oid)
	}

	/// Requests per-commit diffstats for any commit ids in `ids` not already
	/// cached, failed, or already in flight, chunked into bounded viewport
	/// slices so initial batches land quickly without saturating git.
	pub fn request_commit_stats(&mut self, ids: Vec<Oid>) {
		const COMMIT_STATS_BATCH_SIZE: usize = 32;

		if self.stats_unsupported {
			return;
		}
		let mut missing: Vec<Oid> = Vec::new();
		let mut seen = HashSet::default();
		{
			let stats = self.commit_stats.borrow();
			for id in ids {
				if !stats.contains_key(&id)
					&& !self.stats_failed.contains(&id)
					&& !self.stats_in_flight.contains(&id)
					&& seen.insert(id.clone())
				{
					missing.push(id);
				}
			}
		}
		if missing.is_empty() {
			return;
		}
		for id in &missing {
			self.stats_in_flight.insert(id.clone());
		}
		for chunk in missing.chunks(COMMIT_STATS_BATCH_SIZE) {
			let batch = chunk.to_vec();
			let ticket = self.worker.submit(Job::CommitStats { ids: batch.clone() });
			self.tickets.stats = ticket;
			self.stats_batches.insert(ticket, batch);
		}
		self.stats_loading = true;
		self.touch();
	}

	/// Recomputes Tukey IQR fences over a bounded sample of cached commit
	/// diffstats (capped at `1024` entries out of the `≤ 4096` cache) and bumps
	/// [`Self::stats_version`] so visible rows pick up newly loaded diffstats.
	fn recompute_stats_constraints(&mut self) {
		const SAMPLE_LIMIT: usize = 1_024;
		let totals: Vec<u32> = {
			let stats = self.commit_stats.borrow();
			let len = stats.len();
			if len <= SAMPLE_LIMIT {
				stats.values().map(|s| s.total()).collect()
			} else {
				let step = (len / SAMPLE_LIMIT).max(1);
				stats
					.values()
					.step_by(step)
					.take(SAMPLE_LIMIT)
					.map(|s| s.total())
					.collect()
			}
		};
		self.stats_constraints = row_stats_constraints(&totals);
		self.stats_version += 1;
	}

	/// Moves to the next (`1`) or previous (`-1`) hit, wrapping.
	pub fn search_step(&mut self, delta: isize) {
		let Some(search) = &mut self.search else {
			return;
		};
		if search.hits.is_empty() {
			return;
		}
		let n = search.hits.len();
		search.cur = (search.cur as isize + delta).rem_euclid(n as isize) as usize;
		self.show_hit();
	}

	/// Selects and reveals the current hit.
	fn show_hit(&mut self) {
		let hit = self
			.search
			.as_ref()
			.and_then(|s| s.hits.get(s.cur).copied());
		if let Some(row) = hit {
			// One step back leaves the whole search, not each hit typed past.
			let before = self.place();
			let id = self.snap.commits[row].id.clone();
			self.pick_commit(&id, false, false);
			self.reveal = Some(row);
			if !self.nav.searching && before != self.place() {
				self.record(before);
				self.nav.searching = true;
			}
		}
		self.touch();
	}

	// ----------------------------------------------------------------- diff

	/// Opens a file's diff (or its whole file / history, per `mode`), with
	/// the session's whitespace mode.
	pub fn open_file(&mut self, mut request: DiffRequest, mode: OpenMode) {
		let before = self.place();
		self.close_conflict();
		request.whitespace = self.whitespace;
		self.load_open(request, mode, false);
		self.touch();
		self.record(before);
	}

	// -------------------------------------------------------- merge conflict

	/// Whether `path` is currently unmerged (conflicted) in the working tree.
	pub fn is_conflicted(&self, path: &str) -> bool {
		self.snap.working.files.iter().any(|f| {
			f.path == path
				&& (f.staged == Some(Change::Conflicted) || f.unstaged == Some(Change::Conflicted))
		})
	}

	/// Opens the 3-way merge conflict resolver for conflicted `path`.
	pub fn open_conflict(&mut self, path: &str) {
		self.open = None;
		self.tickets.blame = 0;
		self.close_conflict();
		self.load_conflict(path.to_owned());
	}

	/// Reads the conflict of `path` into a fresh resolver.
	fn load_conflict(&mut self, path: String) {
		self.merge = Some(MergeSession::loading(path.clone()));
		self.tickets.merge = self.worker.submit(Job::MergeConflict { path });
		self.touch();
	}

	/// Closes the 3-way merge conflict resolver. Unsaved picks are kept and
	/// come back with the file while its conflict stays the same.
	pub fn close_conflict(&mut self) {
		let Some(mut old) = self.merge.take() else {
			return;
		};
		self.canceled.extend(old.ai_ticket.take());
		if old.is_dirty() {
			old.pending_ai = None;
			if old.ai_state == Some(MergeAiState::Loading) {
				old.ai_state = old.has_ai_summary().then_some(MergeAiState::Ready);
			}
			self.parked.push(old);
		}
		self.touch();
	}

	/// Closes the conflict resolver without keeping its picks (discarded by
	/// the user, or saved).
	pub fn discard_conflict(&mut self) {
		if let Some(old) = self.merge.take() {
			self.canceled.extend(old.ai_ticket);
			self.touch();
		}
	}

	/// Paths of the conflicts whose picks are not saved, open and closed.
	pub fn unsaved_conflicts(&self) -> impl Iterator<Item = &str> {
		self
			.merge
			.iter()
			.filter(|m| m.is_dirty())
			.chain(&self.parked)
			.map(|m| m.path.as_str())
	}

	/// Whether dropping the session would lose work: unsaved conflict picks, or
	/// a rebase plan that was changed or is running.
	pub fn has_unsaved(&self) -> bool {
		self.unsaved_conflicts().next().is_some()
			|| self.rebase.as_ref().is_some_and(RebaseSession::is_modified)
			|| self.rebase_run.is_some()
			|| self.rebase_failed.is_some()
	}

	/// Mutates the open [`MergeSession`] and bumps its stamp + repository
	/// version.
	pub fn update_merge(&mut self, f: impl FnOnce(&mut MergeSession)) {
		if let Some(merge) = &mut self.merge {
			f(merge);
			merge.stamp += 1;
			self.touch();
		}
	}

	/// Queues an AI auto-resolve request for the open text merge conflict.
	pub fn ask_ai_resolve_conflict(&mut self) -> bool {
		let Some(merge) = &mut self.merge else {
			return false;
		};
		if matches!(merge.ai_state, Some(MergeAiState::Loading)) {
			return false;
		}
		let Some(doc) = &merge.doc else {
			return false;
		};
		let ConflictKind::Text { hunks } = &doc.kind else {
			return false;
		};
		let mut ai_hunks = Vec::new();
		let mut conflict_idx = 0usize;
		for (i, hunk) in hunks.iter().enumerate() {
			if let MergeHunk::Conflict(chunk) = hunk {
				let context_before = i
					.checked_sub(1)
					.and_then(|p| match &hunks[p] {
						MergeHunk::Common(lines) => {
							let start = lines.len().saturating_sub(8);
							Some(lines[start..].join("\n"))
						},
						MergeHunk::Conflict(_) => None,
					})
					.unwrap_or_default();
				let context_after = hunks
					.get(i + 1)
					.and_then(|n| match n {
						MergeHunk::Common(lines) => {
							let end = lines.len().min(8);
							Some(lines[..end].join("\n"))
						},
						MergeHunk::Conflict(_) => None,
					})
					.unwrap_or_default();
				ai_hunks.push(AiConflictHunk {
					index: conflict_idx,
					ancestor: chunk.ancestor_lines.join("\n"),
					head: chunk.left_lines.join("\n"),
					incoming: chunk.right_lines.join("\n"),
					context_before,
					context_after,
				});
				conflict_idx += 1;
			}
		}
		if ai_hunks.is_empty() {
			return false;
		}
		merge.ai_state = Some(MergeAiState::Loading);
		merge.pending_ai = Some(AiTask::ResolveConflict {
			path:        doc.path.clone(),
			left_label:  doc.left.label.clone(),
			right_label: doc.right.label.clone(),
			hunks:       ai_hunks,
		});
		merge.stamp += 1;
		self.touch();
		true
	}

	/// Takes any queued AI merge conflict `(path, task)` to post to the host's
	/// gateway.
	pub(crate) fn take_pending_merge_ai(&mut self) -> Option<(String, AiTask)> {
		let merge = self.merge.as_mut()?;
		let task = merge.pending_ai.take()?;
		Some((merge.path.clone(), task))
	}

	/// Records the gateway `ticket` for an in-flight AI merge conflict request
	/// on `path`.
	pub(crate) fn set_merge_ai_ticket(&mut self, path: &str, ticket: u64) {
		if let Some(merge) = &mut self.merge
			&& merge.path == path
		{
			merge.ai_ticket = Some(ticket);
		}
	}

	/// Applies the AI conflict resolution result to the open [`MergeSession`]
	/// only when both `path` and `ticket` match the active request.
	///
	/// Preserves any conflict hunks the user already edited or resolved before
	/// or while the AI request was in flight, applying AI resolutions only to
	/// still-unresolved hunks.
	pub fn apply_ai_conflict_result(
		&mut self,
		ticket: Option<u64>,
		path: &str,
		result: Result<Vec<AiConflictResolution>, String>,
	) {
		let Some(merge) = &mut self.merge else {
			return;
		};
		if merge.path != path || merge.ai_ticket != ticket {
			return;
		}
		merge.ai_ticket = None;
		match result {
			Ok(resolutions) => {
				let mut applied = Vec::new();
				if let Some(doc) = &mut merge.doc {
					let applicable: Vec<usize> = resolutions
						.iter()
						.enumerate()
						.filter_map(|(idx, res)| {
							doc.conflict(res.conflict_index)
								.is_some_and(crate::merge::ConflictChunk::has_unresolved_conflict)
								.then_some(idx)
						})
						.collect();
					if !applicable.is_empty() {
						if merge.pre_ai_hunks.is_none()
							&& let ConflictKind::Text { hunks } = &doc.kind
						{
							merge.pre_ai_hunks = Some(hunks.clone());
						}
						for idx in applicable {
							let res = &resolutions[idx];
							if let Some(chunk) = doc.conflict_mut(res.conflict_index)
								&& chunk.has_unresolved_conflict()
							{
								let lines = crate::merge::split_lines(&res.resolved_code);
								chunk.apply_ai_resolution(&lines);
								applied.push(res.clone());
							}
						}
					}
				}
				if applied.is_empty() {
					merge.ai_state = merge.has_ai_summary().then_some(MergeAiState::Ready);
				} else {
					for res in applied {
						merge
							.ai_summaries
							.retain(|item| item.conflict_index != res.conflict_index);
						merge.ai_summaries.push(res);
					}
					merge.ai_summaries.sort_by_key(|item| item.conflict_index);
					merge.ai_state = Some(MergeAiState::Ready);
					merge.ai_summary_collapsed = false;
					merge.reset_epoch += 1;
				}
			},
			Err(error) => {
				merge.pre_ai_hunks = None;
				merge.ai_state = Some(MergeAiState::Failed(error));
			},
		}
		merge.stamp += 1;
		self.touch();
	}

	/// Resets the merge output: restores pre-AI hunks when AI resolved, else
	/// resets all hunks.
	pub fn reset_merge(&mut self) {
		let Some(merge) = &mut self.merge else {
			return;
		};
		if let Some(ticket) = merge.ai_ticket.take() {
			self.canceled.push(ticket);
		}
		merge.pending_ai = None;
		if let Some(pre_ai) = merge.pre_ai_hunks.take() {
			if let Some(doc) = &mut merge.doc
				&& let ConflictKind::Text { hunks } = &mut doc.kind
			{
				*hunks = pre_ai;
			}
			merge.ai_summaries.clear();
			merge.ai_state = None;
		} else if let Some(doc) = &mut merge.doc {
			doc.reset_all();
			merge.binary_selection = BinarySelection::None;
		}
		merge.reset_epoch += 1;
		merge.stamp += 1;
		self.touch();
	}

	/// Resets a single conflict hunk back to unresolved and removes its AI
	/// summary card.
	pub fn reset_merge_conflict(&mut self, conflict_idx: usize) {
		let Some(merge) = &mut self.merge else {
			return;
		};
		if let Some(doc) = &mut merge.doc {
			doc.reset_conflict(conflict_idx);
		}
		merge
			.ai_summaries
			.retain(|item| item.conflict_index != conflict_idx);
		merge.reset_epoch += 1;
		merge.stamp += 1;
		self.touch();
	}

	/// Saves and stages the open conflict using `choice` (for text) or
	/// `Op::TakeConflictSide` (for image/binary, extracting directly from git
	/// stages so mode bits and large files are preserved).
	pub fn save_merge(&mut self, choice: SaveChoice, notes: &mut Notes) -> bool {
		let Some(merge) = &self.merge else {
			return false;
		};
		let Some(doc) = &merge.doc else {
			return false;
		};
		match &doc.kind {
			ConflictKind::Image { ancestor, left, right }
			| ConflictKind::Binary { ancestor, left, right } => {
				let side = match merge.binary_selection {
					BinarySelection::Left if left.is_some() => Some(crate::merge::ConflictSide::Ours),
					BinarySelection::Right if right.is_some() => {
						Some(crate::merge::ConflictSide::Theirs)
					},
					BinarySelection::None if ancestor.is_some() => {
						Some(crate::merge::ConflictSide::Base)
					},
					_ => None,
				};
				if let Some(side) = side {
					let path = doc.path.clone();
					self.run(Op::TakeConflictSide { path, side }, notes);
					true
				} else {
					notes.push(
						Level::Error,
						tr!("merge.save-failed"),
						tr!("error.merge-cannot-save-conflicts"),
					);
					false
				}
			},
			_ => match doc.render_bytes(choice, merge.binary_selection) {
				Ok(content) => {
					let path = doc.path.clone();
					let stage = choice != SaveChoice::CreateConflictChunks;
					let expected = doc.stamp.clone();
					self.run(Op::SaveConflictResolution { path, content, stage, expected }, notes);
					true
				},
				Err(err) => {
					let msg = match err {
						crate::merge::SaveError::CannotSaveWithConflicts => {
							tr!("error.merge-cannot-save-conflicts")
						},
						crate::merge::SaveError::CannotSolveWithInAppMerge => {
							tr!("error.merge-mixed-binary-text")
						},
						crate::merge::SaveError::Unencodable => tr!("error.merge-unencodable"),
					};
					notes.push(Level::Error, tr!("merge.save-failed"), msg);
					false
				},
			},
		}
	}

	/// Sets how diffs treat whitespace and reloads the open diff with it.
	pub fn set_whitespace(&mut self, whitespace: Whitespace) {
		if self.whitespace == whitespace {
			return;
		}
		self.whitespace = whitespace;
		if let Some(open) = &self.open
			&& open.mode != OpenMode::File
		{
			let mut request = open.request.clone();
			request.whitespace = whitespace;
			let mode = open.mode;
			self.load_open(request, mode, true);
		}
		self.touch();
	}

	/// The files `]` / `[` step through for the open file's scope, in the
	/// inspector's order: the unstaged then the staged working-tree files,
	/// or the selected commit's (range's) files, or a review source's, each
	/// by path.
	pub fn file_list(&self) -> Vec<DiffRequest> {
		let Some(open) = &self.open else {
			return Vec::new();
		};
		let whitespace = self.whitespace;
		let request = |path: &str, old_path: Option<&String>, scope: Scope| DiffRequest {
			path: path.to_owned(),
			old_path: old_path.cloned(),
			scope,
			whitespace,
		};
		let committed = |files: &[crate::model::FileChange], scope: &Scope| {
			let mut files: Vec<DiffRequest> = files
				.iter()
				.map(|f| request(&f.path, f.old_path.as_ref(), scope.clone()))
				.collect();
			files.sort_by(|a, b| a.path.cmp(&b.path));
			files
		};
		let reviewed = |scope: &Scope| {
			self
				.reviews
				.iter()
				.filter_map(|r| r.detail.as_ref())
				.find(|d| d.scope == *scope)
				.map(|d| committed(&d.files, scope))
		};
		match &open.home {
			Scope::Staged | Scope::Unstaged => {
				let mut files = self.working_files(&Scope::Unstaged);
				files.extend(self.working_files(&Scope::Staged));
				files
			},
			scope @ Scope::Commit(id) => self
				.detail
				.as_ref()
				.filter(|d| &d.id == id)
				.map(|d| committed(&d.files, scope))
				.or_else(|| reviewed(scope))
				.unwrap_or_default(),
			scope @ Scope::Range { oldest, newest } => self
				.range
				.as_ref()
				.filter(|r| &r.oldest == oldest && &r.newest == newest)
				.map(|r| committed(&r.files, scope))
				.or_else(|| reviewed(scope))
				.unwrap_or_default(),
			scope @ Scope::Compare { .. } => reviewed(scope).unwrap_or_default(),
		}
	}

	/// The working-tree files with a change on side `scope` (`Unstaged` or
	/// `Staged`; any other scope has none), by path: what that side's list
	/// shows.
	pub fn working_files(&self, scope: &Scope) -> Vec<DiffRequest> {
		let staged = match scope {
			Scope::Staged => true,
			Scope::Unstaged => false,
			Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. } => return Vec::new(),
		};
		let mut files: Vec<DiffRequest> = self
			.snap
			.working
			.files
			.iter()
			.filter(|f| {
				if staged {
					f.staged.is_some()
				} else {
					f.unstaged.is_some()
				}
			})
			.map(|f| DiffRequest {
				path:       f.path.clone(),
				old_path:   f.old_path.clone().filter(|_| staged),
				scope:      scope.clone(),
				whitespace: self.whitespace,
			})
			.collect();
		files.sort_by(|a, b| a.path.cmp(&b.path));
		files
	}

	/// Shows the next (`1`) or previous (`-1`) file of [`Self::file_list`]
	/// (`last`: landing on its last hunk); false at either end.
	pub fn step_file(&mut self, delta: isize, last: bool) -> bool {
		let Some(open) = &self.open else {
			return false;
		};
		let files = self.file_list();
		let at = files
			.iter()
			.position(|f| f.path == open.home_path && f.scope == open.home);
		let Some(next) = adjacent(at, files.len(), delta) else {
			return false;
		};
		let request = files[next].clone();
		self.open_file(request, OpenMode::Diff);
		if let Some(open) = &mut self.open {
			open.land_last = last;
		}
		true
	}

	/// Alt+↓ / Alt+↑: the next or previous hunk, rolling into the adjacent
	/// file at either end (landing on its first or last hunk).
	pub fn hunk_or_file(&mut self, delta: isize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let hunks = open.diff().map_or_default(|d| d.hunks.len());
		match hunk_move(open.hunk, hunks, delta) {
			HunkMove::To(hunk) => {
				open.hunk = hunk;
				open.seek = open.doc.as_ref().map(|d| d.hunks[hunk].row);
				self.touch();
			},
			HunkMove::Prev => {
				self.step_file(-1, true);
			},
			HunkMove::Next => {
				self.step_file(1, false);
			},
		}
	}

	/// Makes hunk `hunk` of the open diff current and scrolls the view to it
	/// (a press on its band in the minimap); nothing for a hunk it lacks.
	pub fn go_hunk(&mut self, hunk: usize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(row) = open.diff().and_then(|d| d.hunks.get(hunk)).map(|h| h.row) else {
			return;
		};
		open.hunk = hunk;
		open.seek = Some(row);
		self.touch();
	}

	/// Loads what `mode` shows for `request`; `keep` preserves the scroll
	/// position, picks and search of a reload of the same file.
	fn load_open(&mut self, request: DiffRequest, mode: OpenMode, keep: bool) {
		let same = self
			.open
			.as_ref()
			.is_some_and(|o| o.home_path == request.path);
		let mut open = match self.open.take() {
			Some(mut open) if keep => {
				let prev_rev = open.blame_rev();
				let prev_path = open.request.path.clone();
				open.request = request;
				open.mode = mode;
				let new_rev = open.blame_rev();
				if new_rev != prev_rev || open.request.path != prev_path {
					open.blame = None;
					open.blame_requested = None;
					self.tickets.blame = 0;
				} else if matches!(new_rev, Rev::Worktree | Rev::Index) {
					// Keep the previous blame painted while the fresh read runs
					// so the gutter does not flicker on working-tree reloads.
					open.blame_requested = None;
					self.tickets.blame = 0;
				}
				open
			},
			Some(old) if same => {
				let prev_rev = old.blame_rev();
				let prev_path = old.request.path.clone();
				let mut open = Open::new(request, mode);
				open.history = old.history;
				open.history_changes = old.history_changes;
				open.history_paths = old.history_paths;
				open.history_more = old.history_more;
				open.search = old.search;
				if open.blame_rev() == prev_rev
					&& open.request.path == prev_path
					&& !matches!(open.blame_rev(), Rev::Worktree | Rev::Index)
				{
					open.blame = old.blame;
					open.blame_requested = old.blame_requested;
				} else {
					self.tickets.blame = 0;
				}
				open
			},
			_ => {
				self.tickets.blame = 0;
				Open::new(request, mode)
			},
		};
		if self.prefs.is_none() && self.tickets.prefs == 0 {
			self.load_prefs();
		}
		match mode {
			OpenMode::Diff => {
				self.tickets.diff = self.worker.submit(Job::Diff(open.request.clone()));
			},
			OpenMode::File => {
				let key = FileCacheKey {
					path:     open.request.path.clone(),
					scope:    open.request.scope.clone(),
					encoding: self.encoding_for(&open.request.path),
				};
				if !keep && let Some(cached) = self.file_cache.get(&key) {
					self.tickets.file = 0;
					open.error = None;
					open.file = Some(cached);
				} else {
					self.tickets.file = self.worker.submit(Job::File(open.request.clone()));
				}
			},
			OpenMode::History => {
				if open.history.is_none() {
					self.tickets.history = self
						.worker
						.submit(Job::FileHistory { path: open.home_path.clone() });
				}
				if open.picked.is_some() {
					self.tickets.diff = self.worker.submit(Job::Diff(open.request.clone()));
				}
			},
		}
		if !keep {
			open.seek = Some(0);
		}
		self.open = Some(open);
	}

	/// Reads the open file's whole text at its new side, with the versions it
	/// is compared with ([`FileDoc::bases`]), into [`Open::whole`] whatever
	/// the mode shows: a diff drawn from the whole sides (a rendered Markdown
	/// diff) reads them there. A new side the file is missing from (a deleted
	/// file) is empty; a failure stays there, apart from the diff's own.
	pub fn load_whole_file(&mut self) {
		let Some(open) = &mut self.open else {
			return;
		};
		open.whole = None;
		self.tickets.whole = self.worker.submit(Job::WholeSides(open.request.clone()));
	}

	/// Closes the diff surface.
	pub fn close_file(&mut self) {
		let before = self.place();
		self.open = None;
		self.tickets.file = 0;
		self.tickets.diff = 0;
		self.tickets.whole = 0;
		self.tickets.blame = 0;
		self.touch();
		self.record(before);
	}

	/// Closes the topmost open file surface layer: if File History was opened
	/// on top of Diff or File mode, returns to that mode; otherwise closes the
	/// file surface back to the graph. Returns `false` when no file is open.
	pub fn close_layer(&mut self) -> bool {
		let Some(open) = &self.open else {
			return false;
		};
		if open.mode == OpenMode::History
			&& let Some(prev) = open.prev_mode
		{
			self.set_mode(prev);
			return true;
		}
		self.close_file();
		true
	}

	/// Switches the open file between diff, whole file and history.
	pub fn set_mode(&mut self, mode: OpenMode) {
		let Some(open) = &self.open else {
			return;
		};
		if open.mode == mode {
			return;
		}
		let prev = open.mode;
		let mut request = open.request.clone();
		if mode != OpenMode::History {
			request.scope = open.home.clone();
			request.path.clone_from(&open.home_path);
			request.old_path.clone_from(&open.home_old_path);
		} else if let Some(id) = &open.picked {
			request.scope = Scope::Commit(id.clone());
			let (path, old_path) = open.history_path_for(id);
			request.path = path;
			request.old_path = old_path;
		}
		self.load_open(request, mode, true);
		if let Some(open) = &mut self.open {
			open.prev_mode = (mode == OpenMode::History).then_some(prev);
		}
		self.touch();
	}

	/// Flips a working-tree diff between its staged and unstaged side.
	pub fn toggle_scope(&mut self) {
		let Some(open) = &self.open else {
			return;
		};
		let scope = match open.request.scope {
			Scope::Staged => Scope::Unstaged,
			Scope::Unstaged => Scope::Staged,
			_ => return,
		};
		let file = self
			.snap
			.working
			.files
			.iter()
			.find(|f| f.path == open.request.path);
		let has = file.is_some_and(|f| match scope {
			Scope::Staged => f.staged.is_some(),
			_ => f.unstaged.is_some(),
		});
		if !has {
			return;
		}
		let mut request = open.request.clone();
		request.scope = scope;
		let mode = open.mode;
		self.load_open(request, mode, false);
		self.touch();
	}

	/// Picks a history commit: shows the file's change in it.
	pub fn pick_history(&mut self, id: &str) {
		let Some(open) = &mut self.open else {
			return;
		};
		let (path, old_path) = open.history_path_for(id);
		open.picked = Some(id.to_owned());
		open.request.scope = Scope::Commit(id.to_owned());
		open.request.path = path;
		open.request.old_path = old_path;
		open.doc = None;
		open.sides = None;
		open.blame = None;
		open.blame_requested = None;
		self.tickets.blame = 0;
		open.seek = Some(0);
		self.tickets.diff = self.worker.submit(Job::Diff(open.request.clone()));
		self.touch();
	}

	/// Steps the picked commit in File History by `delta` rows (`1` older,
	/// `-1` newer), clamped to the loaded history bounds. Returns `true` if
	/// the picked commit changed.
	pub fn step_history(&mut self, delta: isize) -> bool {
		let next_id = {
			let Some(open) = &self.open else {
				return false;
			};
			let Some(commits) = open.history.as_deref() else {
				return false;
			};
			if commits.is_empty() {
				return false;
			}
			let current = open
				.picked
				.as_deref()
				.and_then(|id| commits.iter().position(|c| c.id == id));
			let next = match current {
				Some(at) => at.saturating_add_signed(delta).min(commits.len() - 1),
				None => 0,
			};
			if current == Some(next) {
				return false;
			}
			commits[next].id.clone()
		};
		self.pick_history(&next_id);
		true
	}

	/// Requests per-line blame for the currently open file at its active
	/// revision if not already requested or loaded.
	pub fn load_blame(&mut self) {
		let Some(open) = &mut self.open else {
			return;
		};
		let rev = open.blame_rev();
		if open.blame_requested.as_ref() == Some(&rev) {
			return;
		}
		open.blame_requested = Some(rev.clone());
		self.tickets.blame = self
			.worker
			.submit(Job::Blame { path: open.request.path.clone(), rev });
	}

	/// Whether a blame request for the open file is currently in flight.
	#[must_use]
	pub const fn blame_in_flight(&self) -> bool {
		self.tickets.blame != 0
	}

	/// Moves to the next (`1`) or previous (`-1`) hunk, wrapping.
	pub fn hunk_step(&mut self, delta: isize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(doc) = &open.doc else {
			return;
		};
		if doc.hunks.is_empty() {
			return;
		}
		let n = doc.hunks.len() as isize;
		open.hunk = (open.hunk as isize + delta).rem_euclid(n) as usize;
		open.seek = Some(doc.hunks[open.hunk].row);
		self.touch();
	}

	/// Scrolls the diff to `row` (minimap click), updating the current hunk.
	pub fn seek(&mut self, row: usize) {
		let Some(open) = &mut self.open else {
			return;
		};
		if let Some(doc) = &open.doc {
			open.hunk = doc.hunks.iter().rposition(|h| h.row <= row).unwrap_or(0);
		}
		open.seek = Some(row);
		self.touch();
	}

	/// Picks diff rows for line staging: plain replaces the pick, `extend`
	/// adds the range from the anchor, `toggle` flips one row.
	pub fn pick_row(&mut self, row: usize, extend: bool, toggle: bool) {
		let Some(open) = &mut self.open else {
			return;
		};
		match (open.anchor, extend) {
			(Some(anchor), true) => {
				open.rows.extend(anchor.min(row)..=anchor.max(row));
			},
			_ if toggle => {
				if !open.rows.remove(&row) {
					open.rows.insert(row);
				}
				open.anchor = Some(row);
			},
			_ => {
				open.rows = BTreeSet::from([row]);
				open.anchor = Some(row);
			},
		}
		self.touch();
	}

	/// Clears the row pick.
	pub fn clear_rows(&mut self) {
		if let Some(open) = &mut self.open {
			open.rows.clear();
			open.anchor = None;
			self.touch();
		}
	}

	/// Opens, updates or closes (`None`) find-in-diff, preserving active search
	/// toggles (`case`, `word`, `regex`).
	pub fn set_diff_search(&mut self, query: Option<&str>) {
		let Some(open) = &mut self.open else {
			return;
		};
		let (case, word, regex) = open
			.search
			.as_ref()
			.map_or((false, false, false), |s| (s.case, s.word, s.regex));
		open.search = query.map(|q| {
			let hits = diff_hits_with(open.doc.as_deref(), q, case, word, regex);
			DiffSearch { query: q.to_owned(), case, word, regex, hits, cur: 0 }
		});
		if let Some(&row) = open.search.as_ref().and_then(|s| s.hits.first()) {
			open.seek = Some(row);
		}
		self.touch();
	}

	/// Updates find-in-diff matching options (`case`, `word`, `regex`) and
	/// recomputes hits.
	pub fn set_diff_search_options(&mut self, case: bool, word: bool, regex: bool) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(search) = &mut open.search else {
			return;
		};
		if (search.case, search.word, search.regex) == (case, word, regex) {
			return;
		}
		search.case = case;
		search.word = word;
		search.regex = regex;
		search.hits = diff_hits_with(open.doc.as_deref(), &search.query, case, word, regex);
		search.cur = 0;
		if let Some(&row) = search.hits.first() {
			open.seek = Some(row);
		}
		self.touch();
	}

	/// Moves find-in-diff to the next or previous hit, wrapping.
	pub fn diff_search_step(&mut self, delta: isize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(search) = &mut open.search else {
			return;
		};
		if search.hits.is_empty() {
			return;
		}
		let n = search.hits.len() as isize;
		search.cur = (search.cur as isize + delta).rem_euclid(n) as usize;
		open.seek = Some(search.hits[search.cur]);
		self.touch();
	}

	/// Makes find-in-diff hit `hit` current and scrolls the view to it (a
	/// press on its tick in the minimap); nothing for a hit it lacks.
	pub fn go_diff_hit(&mut self, hit: usize) {
		let Some(open) = &mut self.open else {
			return;
		};
		let Some(search) = &mut open.search else {
			return;
		};
		let Some(&row) = search.hits.get(hit) else {
			return;
		};
		search.cur = hit;
		open.seek = Some(row);
		self.touch();
	}

	// ------------------------------------------------------------- composer

	/// Edits the composer's subject.
	pub fn set_summary(&mut self, text: &str) {
		text.clone_into(&mut self.composer.summary);
		self.touch();
	}

	/// Edits the composer's body.
	pub fn set_body(&mut self, text: &str) {
		text.clone_into(&mut self.composer.body);
		self.touch();
	}

	/// Replaces the composer's body and bumps the draft stamp so mounted inputs
	/// mirror programmatic insertions (such as `Co-authored-by:` completion).
	pub fn replace_body(&mut self, text: &str) {
		text.clone_into(&mut self.composer.body);
		self.composer.stamp += 1;
		self.touch();
	}

	/// Toggles `--no-verify` for the next commit.
	pub const fn toggle_no_verify(&mut self) {
		self.composer.no_verify = !self.composer.no_verify;
		self.touch();
	}

	/// Whether commits will be GPG-signed, combining the composer override,
	/// repo `commit.gpgsign`, and global preference `global_sign`.
	pub fn effective_gpg_sign(&self, global_sign: bool) -> bool {
		self
			.composer
			.gpg_sign
			.unwrap_or(self.snap.commit_gpgsign || global_sign)
	}

	/// Toggles explicit GPG signing for commits in this repository session.
	pub fn toggle_gpg_sign(&mut self, global_sign: bool) {
		let next = !self.effective_gpg_sign(global_sign);
		self.composer.gpg_sign = Some(next);
		self.touch();
	}

	/// Whether the composer currently holds unmodified text from
	/// [`Self::applied_template`].
	fn composer_matches_template(&self) -> bool {
		self
			.applied_template
			.as_ref()
			.is_some_and(|(s, b)| self.composer.summary == *s && self.composer.body == *b)
	}

	/// Pre-populates the composer from a pending merge/squash message or
	/// `commit.template` while the draft is empty.
	fn apply_commit_template(&mut self) {
		if self.snap.commit_template != self.applied_template {
			// The merge it was for ended, or another began.
			if !self.composer.amend && self.composer_matches_template() {
				self.clear_message();
				self.touch();
			}
			self.applied_template = None;
		}
		if !self.ready
			|| self.applied_template.is_some()
			|| self.composer.amend
			|| !self.composer.summary.is_empty()
			|| !self.composer.body.is_empty()
		{
			return;
		}
		let Some((summary, body)) = &self.snap.commit_template else {
			return;
		};
		self.composer.summary.clone_from(summary);
		self.composer.body.clone_from(body);
		self.composer.stamp += 1;
		self.applied_template.clone_from(&self.snap.commit_template);
		self.touch();
	}

	/// Empties the composer's message.
	fn clear_message(&mut self) {
		self.composer.summary.clear();
		self.composer.body.clear();
		self.composer.stamp += 1;
	}

	/// Fills the composer with a proposed message for the user to review; false
	/// (nothing changed) when it holds text the user wrote. An unedited earlier
	/// proposal or template is replaced.
	pub fn propose_message(&mut self, summary: String, body: String, amend: bool) -> bool {
		let c = &self.composer;
		let blank = !c.amend && c.summary.trim().is_empty() && c.body.trim().is_empty();
		let proposed = self
			.proposed
			.as_ref()
			.is_some_and(|(s, b)| c.summary == *s && c.body == *b);
		if !blank && !proposed && !self.composer_matches_template() {
			return false;
		}
		self.select_wip();
		self.tickets.head = 0;
		self.composer.summary.clone_from(&summary);
		self.composer.body.clone_from(&body);
		self.composer.amend = amend;
		self.composer.stamp += 1;
		self.head_filled = false;
		self.proposed = Some((summary, body));
		self.touch();
		true
	}

	/// Toggles amend; turning it on with an empty composer (or an unmodified
	/// template) prefills `HEAD`'s message.
	pub fn toggle_amend(&mut self) {
		self.composer.amend = !self.composer.amend;
		if self.composer.amend
			&& (self.composer.summary.is_empty() || self.composer_matches_template())
		{
			self.tickets.head = self.worker.submit(Job::HeadMessage);
		} else if !self.composer.amend {
			self.tickets.head = 0;
			// Only what was filled in goes; a message typed before or meanwhile
			// is the user's.
			if std::mem::take(&mut self.head_filled) {
				self.clear_message();
				self.applied_template = None;
				self.apply_commit_template();
			}
		}
		self.touch();
	}

	/// Whether the composer can commit (staged changes, clean in-progress merge,
	/// or amend, and a subject).
	pub fn can_commit(&self) -> bool {
		let clean_merge = self.snap.operation.as_ref().is_some_and(|op| {
			op.kind == crate::model::OperationKind::Merge && op.conflicts.is_empty()
		});
		!self.composer.summary.trim().is_empty()
			&& (self.composer.amend || clean_merge || self.snap.working.staged().next().is_some())
	}

	/// Whether the composer can stage all changes and commit.
	pub fn can_commit_all(&self) -> bool {
		!self.composer.summary.trim().is_empty()
			&& (self.composer.amend || self.snap.working.is_dirty())
	}

	/// Commits the composer (and pushes when `push`).
	pub fn commit(&mut self, push: bool, notes: &mut Notes) {
		if !self.can_commit() {
			return;
		}
		let c = &self.composer;
		let op = Op::Commit {
			summary: c.summary.trim().to_owned(),
			body: c.body.trim().to_owned(),
			amend: c.amend,
			push,
			no_verify: c.no_verify,
			gpg_sign: c.gpg_sign,
		};
		self.run(op, notes);
	}

	/// Stages every unstaged change (if any) and then commits the composer.
	pub fn commit_all(&mut self, notes: &mut Notes) {
		if !self.can_commit_all() {
			return;
		}
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		let c = &self.composer;
		let op = Op::Commit {
			summary:   c.summary.trim().to_owned(),
			body:      c.body.trim().to_owned(),
			amend:     c.amend,
			push:      false,
			no_verify: c.no_verify,
			gpg_sign:  c.gpg_sign,
		};
		if self.snap.working.unstaged().next().is_some() {
			self.commit_after_stage = Some(op);
			self.run(Op::StageAll, notes);
		} else {
			self.run(op, notes);
		}
	}

	// ------------------------------------------------------------------- ai

	/// Asks the AI about the selected commit: recompose when unpushed,
	/// explain otherwise. Returns false when nothing is selected.
	pub fn ask_ai_commit(&mut self) -> bool {
		let Some(id) = self.sel.commit().map(str::to_owned) else {
			return false;
		};
		let local = self
			.snap
			.commits
			.iter()
			.find(|c| c.id == id)
			.is_some_and(|c| c.local);
		let task = if local {
			AiAsk::Recompose
		} else {
			AiAsk::Explain
		};
		self.ask_ai_commit_task(id, task)
	}

	/// Explicitly asks the AI to explain the selected commit (even if local),
	/// used by the Explain panel mode.
	pub fn ask_ai_explain(&mut self) -> bool {
		let Some(id) = self.sel.commit().map(str::to_owned) else {
			return false;
		};
		self.ask_ai_commit_task(id, AiAsk::Explain)
	}

	fn ask_ai_commit_task(&mut self, id: Oid, task: AiAsk) -> bool {
		self.ai = Some(AiPanel { task, commit: Some(id.clone()), state: AiState::Loading });
		// Only Explain reads the project's AGENTS.md; a message rewrite stays on
		// the patch.
		let agents = task == AiAsk::Explain;
		self.tickets.patch = self
			.worker
			.submit(Job::Patch { scope: Scope::Commit(id), agents });
		self.touch();
		true
	}

	/// Asks the AI for a concise stash message describing the working-tree
	/// changes.
	pub fn ask_ai_stash(&mut self, notes: &mut Notes) {
		if !self.snap.working.is_dirty() {
			notes.push(Level::Info, tr!("repo.nothing-to-stash"), tr!("repo.clean-tree"));
			return;
		}
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		let scope = if self.snap.working.unstaged().next().is_some() {
			Scope::Unstaged
		} else {
			Scope::Staged
		};
		self.ai =
			Some(AiPanel { task: AiAsk::StashMessage, commit: None, state: AiState::Loading });
		self.tickets.patch = self.worker.submit(Job::Patch { scope, agents: false });
		self.touch();
	}

	/// Asks the AI for a message for the staged changes; with nothing
	/// staged, stages everything first (the empty commit form of `omp git`).
	pub fn ask_ai_compose(&mut self, notes: &mut Notes) {
		let staged = self.snap.working.staged().next().is_some();
		if !staged && !self.snap.working.is_dirty() {
			notes.push(Level::Info, tr!("repo.nothing-to-commit"), tr!("repo.clean-tree"));
			return;
		}
		if !staged && !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		self.ai = Some(AiPanel { task: AiAsk::Compose, commit: None, state: AiState::Loading });
		if staged {
			self.tickets.patch = self
				.worker
				.submit(Job::Patch { scope: Scope::Staged, agents: false });
		} else {
			self.compose_after_stage = true;
			self.run(Op::StageAll, notes);
		}
		self.touch();
	}

	/// Starts AI-assisted staging of the unstaged changes against
	/// `instruction` (conflicted files are skipped), asking `ai`'s model:
	/// the engine reads their units where the repository is
	/// ([`Job::StageUnits`]), then [`Self::step_ai_stage`] judges them.
	pub fn ai_stage(&mut self, instruction: &str, ai: Ai, notes: &mut Notes) {
		let instruction = instruction.trim();
		if instruction.is_empty() || self.staging.as_ref().is_some_and(AiStaging::running) {
			return;
		}
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		let (mut tracked, mut untracked) = (Vec::new(), Vec::new());
		for file in self.snap.working.unstaged() {
			match file.unstaged {
				Some(Change::Untracked) => untracked.push(file.path.clone()),
				Some(Change::Conflicted) | None => {},
				Some(_) => tracked.push(file.path.clone()),
			}
		}
		if tracked.is_empty() && untracked.is_empty() {
			notes.push(Level::Info, tr!("ai-stage.no-unstaged"), "");
			return;
		}
		tracing::debug!(tracked = tracked.len(), untracked = untracked.len(), "ai staging started");
		self.dismiss_ai_stage();
		let ticket = self.worker.submit(Job::StageUnits { tracked, untracked });
		self.staging = Some(AiStaging {
			instruction: instruction.to_owned(),
			progress:    tr!("ai-stage.reading").into_owned(),
			done:        None,
			reading:     Some((ticket, ai)),
			judge:       None,
			applying:    None,
		});
		self.touch();
	}

	/// Stops a running AI staging (its judgments in flight are canceled), or
	/// dismisses a finished one's outcome.
	pub fn dismiss_ai_stage(&mut self) {
		if let Some(judge) = self.staging.take().and_then(|s| s.judge) {
			self.canceled.extend(judge.tickets());
		}
		self.touch();
	}

	/// The AI staging tickets whose answers are no longer wanted, for the
	/// gateway to cancel.
	pub fn take_canceled(&mut self) -> Vec<u64> {
		std::mem::take(&mut self.canceled)
	}

	/// Steps AI staging's judgments with `answers` (it takes its own) from
	/// the repository host's `gateway` (`Err`: why that host has none),
	/// numbering new posts from `tickets`; a decided run stages what it
	/// accepted and finishes with that op. Returns whether anything changed.
	pub fn step_ai_stage(
		&mut self,
		gateway: Result<&dyn Gateway, &str>,
		tickets: &mut u64,
		answers: &mut Vec<(u64, Result<Value, String>)>,
		notes: &mut Notes,
	) -> bool {
		let Some(staging) = &mut self.staging else {
			return false;
		};
		let Some(judge) = &mut staging.judge else {
			return false;
		};
		let decided = match gateway {
			Ok(gateway) => judge.step(gateway, tickets, answers),
			Err(why) => Some(Err(why.to_owned())),
		};
		let mut changed = judge.progress() != staging.progress;
		if changed {
			judge.progress().clone_into(&mut staging.progress);
		}
		let mut stage = None;
		if let Some(result) = decided {
			changed = true;
			staging.judge = None;
			match result {
				Ok(plan) => {
					tracing::debug!(
						matched_files = plan.outcome.matched_files,
						staged_hunks = plan.outcome.staged_hunks,
						whole_files = plan.outcome.whole_files,
						"ai staging planned"
					);
					match plan.op {
						None => {
							notes.push(Level::Info, plan.outcome.message(&staging.instruction), "");
							staging.done = Some(Ok(plan.outcome));
						},
						Some(op) => {
							staging.progress = tr!("ai-stage.staging").into_owned();
							stage = Some((op, plan.outcome));
						},
					}
				},
				Err(error) => {
					tracing::warn!(error = %error, "ai staging failed");
					notes.push(Level::Error, tr!("ai-stage.failed"), error.clone());
					staging.done = Some(Err(error));
				},
			}
		}
		// `ai_stage` refuses to start unready, and `ready` never resets.
		if let Some((op, outcome)) = stage {
			let ticket = self.submit(op, None);
			if let Some(staging) = &mut self.staging {
				staging.applying = Some((ticket, outcome));
			}
		}
		if changed {
			self.touch();
		}
		changed
	}

	/// Applies an AI result to the panel (or the composer / rebase plan).
	pub fn ai_result(&mut self, state: AiState) {
		let Some(ai) = &mut self.ai else {
			return;
		};
		if matches!(ai.task, AiAsk::Compose | AiAsk::StashMessage)
			&& let AiState::Message { summary, body } = &state
		{
			self.composer.summary.clone_from(summary);
			if ai.task == AiAsk::Compose {
				self.composer.body.clone_from(body);
			}
			self.composer.stamp += 1;
			self.ai = None;
		} else {
			ai.state = state;
		}
		self.touch();
	}

	/// Dismisses the AI panel.
	pub fn dismiss_ai(&mut self) {
		self.ai = None;
		self.touch();
	}

	// -------------------------------------------------- interactive rebase

	/// Lane color index for `oid` from the latest graph layout (0 when unknown).
	fn lane_of(&self, oid: Option<&str>) -> u8 {
		let Some(oid) = oid else {
			return 0;
		};
		self
			.snap
			.commits
			.iter()
			.position(|c| c.id == oid)
			.and_then(|i| self.snap.layout.rows.get(i))
			.map_or(0, |r| r.color)
	}

	/// Starts an Interactive Rebase session enumerating `<base>..HEAD` (or all
	/// commits when `base` is `None`).
	pub fn start_interactive_rebase(
		&mut self,
		base: Option<String>,
		base_label: String,
		auto_stash: bool,
	) {
		let head_oid = self.snap.head.oid().map(str::to_owned);
		let head_branch = self.snap.head.branch().map(str::to_owned);
		let head_lane = self.lane_of(head_oid.as_deref());
		let base_oid = base.as_deref().and_then(|b| {
			self
				.snap
				.branches
				.iter()
				.find(|br| br.name == b || br.short() == b)
				.map(|br| br.target.as_str())
				.or(Some(b))
		});
		let base_lane = self.lane_of(base_oid);
		let base_str = base.clone().unwrap_or_default();
		self.open = None;
		self.tickets.blame = 0;
		self.rebase_seq += 1;
		self.rebase = Some(RebaseSession::new_loading(
			self.rebase_seq,
			RebaseMode::Rebase,
			base_str,
			head_oid,
			head_branch,
			base_label,
			head_lane,
			base_lane,
			auto_stash,
		));
		self.tickets.rebase_plan =
			self
				.worker
				.submit(Job::RebasePlan { mode: RebaseMode::Rebase, base, shas: Vec::new() });
		self.touch();
	}

	/// Starts an Interactive Cherry-Pick session for `shas` (ordered
	/// oldest-first).
	pub fn start_interactive_cherry_pick(&mut self, shas: Vec<Oid>) {
		if shas.is_empty() {
			return;
		}
		let head_branch = self.snap.head.branch().map(str::to_owned);
		let head_lane = self.lane_of(self.snap.head.oid());
		let base_label = head_branch.clone().unwrap_or_else(|| {
			self
				.snap
				.head
				.oid()
				.map_or_else(|| String::from("HEAD"), |o| crate::model::short(o).to_owned())
		});
		self.open = None;
		self.tickets.blame = 0;
		self.rebase_seq += 1;
		self.rebase = Some(RebaseSession::new_loading(
			self.rebase_seq,
			RebaseMode::CherryPick,
			String::from("HEAD"),
			None,
			head_branch,
			base_label,
			head_lane,
			head_lane,
			false,
		));
		self.tickets.rebase_plan =
			self
				.worker
				.submit(Job::RebasePlan { mode: RebaseMode::CherryPick, base: None, shas });
		self.touch();
	}

	/// Hydrates enumerated steps from [`Event::RebasePlan`].
	fn apply_rebase_plan(&mut self, result: Result<Vec<RebaseStep>, String>, notes: &mut Notes) {
		match result {
			Ok(mut steps) => {
				if steps.is_empty() {
					self.rebase = None;
					notes.push(Level::Info, tr!("repo.rebase-no-commits"), "");
					return;
				}
				for step in &mut steps {
					step.lane = self.lane_of(Some(&step.sha));
				}
				let first_sha = steps[0].sha.clone();
				if let Some(rebase) = &mut self.rebase {
					rebase.set_steps(steps);
					self.pick_commit(&first_sha, false, false);
				}
			},
			Err(error) => {
				self.rebase = None;
				notes.push(Level::Error, tr!("repo.rebase-load-failed"), error);
			},
		}
	}

	/// Cancels and closes the active interactive rebase panel.
	pub fn cancel_rebase(&mut self) {
		self.tickets.rebase_plan = 0;
		if self.rebase.take().is_some() {
			self.touch();
		}
	}

	/// Selects `sha` in the interactive rebase panel and syncs the right
	/// Commit Detail panel for real repository commits.
	pub fn select_rebase_sha(&mut self, sha: &str) {
		let selected = self.rebase.as_mut().is_some_and(|r| r.select_sha(sha));
		if selected {
			self.pick_commit(sha, false, false);
		} else {
			self.touch();
		}
	}

	/// Steps selection in the interactive rebase panel visually by `delta`
	/// (`+1` older/down, `-1` newer/up) and syncs Commit Detail.
	pub fn step_rebase_selection(&mut self, delta: isize) {
		let next = self.rebase.as_mut().and_then(|r| r.step_selection(delta));
		if let Some(sha) = next {
			self.pick_commit(&sha, false, false);
		}
	}

	/// Mutates the active [`RebaseSession`] and marks the repository dirty.
	pub fn edit_rebase<R>(&mut self, f: impl FnOnce(&mut RebaseSession) -> R) -> Option<R> {
		let out = self.rebase.as_mut().map(f)?;
		self.touch();
		Some(out)
	}

	/// Changes the operation of the selected commit in the rebase panel.
	pub fn set_selected_rebase_op(&mut self, op: RebaseOperation, notes: &mut Notes) -> bool {
		let res = self.rebase.as_mut().and_then(|r| {
			let idx = r.selected_index()?;
			Some(r.change_operation(idx, op))
		});
		match res {
			Some(Ok(())) => {
				self.touch();
				true
			},
			Some(Err(_)) => {
				notes.push(Level::Error, tr!("repo.rebase-step-failed"), "");
				self.touch();
				false
			},
			None => false,
		}
	}

	/// Runs the active interactive rebase or cherry-pick plan and closes the
	/// panel; it comes back if the run fails before git changed anything.
	pub fn commit_rebase(&mut self, notes: &mut Notes) {
		let Some(session) = self.rebase.as_ref().filter(|r| !r.loading) else {
			return;
		};
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		if session.steps.iter().all(|s| s.operation.is_drop()) {
			notes.push(Level::Error, tr!("repo.rebase-step-failed"), "");
			return;
		}
		let steps = session.plan_steps();
		let op = match session.mode {
			RebaseMode::Rebase => Op::InteractiveRebase {
				base: (!session.base.trim().is_empty()).then(|| session.base.clone()),
				steps,
				auto_stash: session.auto_stash,
				expected_head: session.head_oid.clone(),
			},
			RebaseMode::CherryPick => Op::InteractiveCherryPick { steps },
		};
		let plan = self.rebase.take();
		self.tickets.rebase_plan = 0;
		let ticket = self.submit(op, None);
		self.rebase_run = plan.map(|plan| (ticket, plan));
	}

	// ---------------------------------------------------------------- ops

	/// Runs `op` on the worker (refused while the snapshot is provisional).
	pub fn run(&mut self, op: Op, notes: &mut Notes) {
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		self.submit(op, None);
	}

	/// Retries `op` once with ephemeral credentials or passphrase on the worker.
	pub fn run_with_auth(&mut self, op: Op, auth: AuthInput, notes: &mut Notes) {
		if !self.ready {
			notes.push(Level::Info, tr!("repo.still-loading"), tr!("repo.try-again"));
			return;
		}
		self.submit(op, Some(auth));
	}

	/// Takes the pending auth or passphrase prompt, if any.
	pub const fn take_auth_prompt(&mut self) -> Option<AuthPrompt> {
		self.auth_prompt.take()
	}

	/// Takes the pending non-fast-forward push rejection, if any.
	pub const fn take_push_rejected(&mut self) -> Option<PushRejected> {
		self.push_rejected.take()
	}

	/// Clears a previously recorded dubious-ownership error after trusting.
	pub fn clear_untrusted(&mut self) {
		if self.untrusted.take().is_some() {
			self.touch();
		}
	}

	/// Whether repository maintenance is currently running.
	pub fn maintenance_pending(&self) -> bool {
		self
			.pending_kinds
			.iter()
			.any(|(_, kind)| *kind == PendingKind::Maintenance)
	}

	/// Queues a mutation on the shared worker and reports its actual completion.
	pub fn run_observed(
		&mut self,
		op: Op,
	) -> Result<flume::Receiver<Result<String, String>>, String> {
		if !self.ready {
			return Err(tr!("error.repo-loading").into_owned());
		}
		let (sender, receiver) = flume::unbounded();
		let ticket = self.submit(op, None);
		self.observers.push((ticket, sender));
		Ok(receiver)
	}

	/// Fetches every remote on its own (the auto-fetch clock): it spins like
	/// [`Self::run`], but only a failure leaves a note. The caller checks
	/// `ready`.
	pub fn auto_fetch(&mut self, prune: bool) {
		self.tickets.fetch = self.submit(Op::Fetch { prune }, None);
	}

	/// Queues `op` (with `auth`'s credentials) behind a spinner; returns its
	/// ticket.
	fn submit(&mut self, op: Op, auth: Option<AuthInput>) -> u64 {
		let label = tr!("repo.operation-pending", operation = op_label(&op));
		let kind = PendingKind::of(&op);
		let worktree_remove = match &op {
			Op::WorktreeRemove { path, .. } | Op::WorktreeRemoveWithBranch { path, .. } => {
				Some(path.clone())
			},
			_ => None,
		};
		let ticket = self.worker.submit(match auth {
			Some(auth) => Job::OpWithAuth { op, auth },
			None => Job::Op(op),
		});
		if let Some(kind) = kind {
			self.pending_kinds.push((ticket, kind));
		}
		self
			.running
			.push(Pending { ticket, label, worktree_remove });
		self.touch();
		ticket
	}

	/// Whether a removal is in flight for the linked worktree at `path`.
	pub fn removing_worktree(&self, path: &Path) -> bool {
		self
			.running
			.iter()
			.any(|p| p.worktree_remove.as_deref() == Some(path))
	}

	/// The kind of a pending operation relevant to UI controls, if any.
	pub fn pending_kind(&self, ticket: u64) -> Option<PendingKind> {
		self
			.pending_kinds
			.iter()
			.find(|(id, _)| *id == ticket)
			.map(|(_, kind)| *kind)
	}

	pub(crate) fn fetch_pending(&self) -> bool {
		self
			.pending_kinds
			.iter()
			.any(|(_, kind)| *kind == PendingKind::Fetch)
	}

	/// Safety guard determining whether undo and redo may currently execute.
	#[must_use]
	pub fn undo_guard(&self) -> UndoGuard {
		let interactive_rebase_in_progress = self
			.pending_kinds
			.iter()
			.any(|(_, kind)| *kind == PendingKind::Rebase);
		let destructive_batch_in_progress = self
			.pending_kinds
			.iter()
			.any(|(_, kind)| matches!(kind, PendingKind::DestructiveBatch | PendingKind::UndoRedo));
		UndoGuard {
			repo_open: self.ready,
			operation_in_progress: self.snap.operation.is_some(),
			interactive_rebase_in_progress,
			destructive_batch_in_progress,
		}
	}

	/// Whether an undo entry is available and permitted by [`Self::undo_guard`].
	#[must_use]
	pub fn can_undo(&self) -> bool {
		!self.undo.is_empty() && self.undo_guard().allows_undo_redo()
	}

	/// Whether a redo entry is available and permitted by [`Self::undo_guard`].
	#[must_use]
	pub fn can_redo(&self) -> bool {
		!self.redo.is_empty() && self.undo_guard().allows_undo_redo()
	}

	/// Concise human-readable description of the next undo entry, if any.
	#[must_use]
	pub fn undo_preview(&self) -> Option<String> {
		self.undo.last().map(preview_undo)
	}

	/// Concise human-readable description of the next redo entry, if any.
	#[must_use]
	pub fn redo_preview(&self) -> Option<String> {
		self.redo.last().map(preview_redo)
	}

	/// Undoes the newest journal record.
	pub fn undo(&mut self, notes: &mut Notes) {
		if !self.undo_guard().allows_undo_redo() {
			return;
		}
		if let Some(record) = self.undo.pop() {
			self.run(Op::Undo(record), notes);
		}
	}

	/// Redoes the newest undone record.
	pub fn redo(&mut self, notes: &mut Notes) {
		if !self.undo_guard().allows_undo_redo() {
			return;
		}
		if let Some(record) = self.redo.pop() {
			self.run(Op::Redo(record), notes);
		}
	}

	/// Stages or unstages the picked diff rows, or discards them (refused
	/// while whitespace is ignored: the rows are not git's own diff).
	pub fn apply_rows(&mut self, action: RowAction, notes: &mut Notes) {
		let Some(open) = &self.open else {
			return;
		};
		if open.doc.as_ref().is_some_and(|d| !d.patchable) {
			notes.push(Level::Info, tr!("repo.lines-whitespace"), tr!("repo.lines-whitespace-detail"));
			return;
		}
		let lines = open.line_selection();
		if lines.is_empty() {
			return;
		}
		let path = open.request.path.clone();
		let op = match action {
			RowAction::Stage => Op::StageLines { path, lines },
			RowAction::Unstage => Op::UnstageLines { path, lines },
			RowAction::Discard => Op::DiscardLines { path, lines },
		};
		self.run(op, notes);
	}

	/// Stages, unstages, or discards one change row in 1 click without
	/// disturbing the current picked-row selection.
	pub fn apply_single_row(&mut self, row: usize, action: RowAction, notes: &mut Notes) {
		let Some(open) = &self.open else {
			return;
		};
		let Some(doc) = open.doc.as_deref() else {
			return;
		};
		if !doc.patchable {
			notes.push(Level::Info, tr!("repo.lines-whitespace"), tr!("repo.lines-whitespace-detail"));
			return;
		}
		let Some(diff_row) = doc.rows.get(row) else {
			return;
		};
		if !matches!(diff_row.kind, RowKind::Added | RowKind::Deleted | RowKind::Changed) {
			return;
		}
		let lines = vec![diff_row.pick()];
		let path = open.request.path.clone();
		let op = match action {
			RowAction::Stage => Op::StageLines { path, lines },
			RowAction::Unstage => Op::UnstageLines { path, lines },
			RowAction::Discard => Op::DiscardLines { path, lines },
		};
		self.run(op, notes);
	}
}

/// What to do with picked diff rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
	/// Stage them.
	Stage,
	/// Unstage them.
	Unstage,
	/// Revert them in the worktree.
	Discard,
}

/// Which results stay silent (Preferences › Notifications).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quiet {
	/// No success notes.
	pub success: bool,
	/// No failure notes.
	pub failure: bool,
}

/// Where a hunk step lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkMove {
	/// This hunk of the same file.
	To(usize),
	/// Before the first hunk: the previous file.
	Prev,
	/// Past the last hunk: the next file.
	Next,
}

/// A step of `delta` from hunk `cur` of `count`: within the file, or off
/// either end (a file without hunks always rolls over).
pub const fn hunk_move(cur: usize, count: usize, delta: isize) -> HunkMove {
	let to = cur as isize + delta;
	if count == 0 {
		return if delta < 0 {
			HunkMove::Prev
		} else {
			HunkMove::Next
		};
	}
	if to < 0 {
		HunkMove::Prev
	} else if to as usize >= count {
		HunkMove::Next
	} else {
		HunkMove::To(to as usize)
	}
}

/// The index `delta` steps from `at` in a list of `len` (`None` off either
/// end); from nowhere only a forward step lands, on the first.
pub fn adjacent(at: Option<usize>, len: usize, delta: isize) -> Option<usize> {
	let to = at.map_or(if delta > 0 { 0 } else { -1 }, |at| at as isize + delta);
	(0..len as isize).contains(&to).then_some(to as usize)
}

/// The rows of the hunk whose header is diff row `header`: up to the next
/// header or the end.
pub fn hunk_rows(doc: &DiffDoc, header: usize) -> std::ops::Range<usize> {
	let start = (header + 1).min(doc.rows.len());
	let end = doc.rows[start..]
		.iter()
		.position(|r| r.kind == RowKind::Hunk)
		.map_or(doc.rows.len(), |n| start + n);
	start..end
}

/// The file revision the whole-file view shows for a diff scope.
pub fn rev_of(scope: &Scope) -> Rev {
	match scope {
		Scope::Unstaged => Rev::Worktree,
		Scope::Staged => Rev::Index,
		Scope::Commit(id) => Rev::Commit(id.clone()),
		Scope::Range { newest, .. } => Rev::Commit(newest.clone()),
		Scope::Compare { tip, .. } => Rev::Commit(tip.clone()),
	}
}

/// Graph rows whose subject, author or id match `query` (case-insensitive;
/// ids by prefix).
pub fn graph_hits(commits: &[Commit], query: &str) -> Vec<usize> {
	let q = query.trim().to_lowercase();
	if q.is_empty() {
		return Vec::new();
	}
	commits
		.iter()
		.enumerate()
		.filter(|(_, c)| {
			c.id.starts_with(&q)
				|| c.subject.to_lowercase().contains(&q)
				|| c.author.to_lowercase().contains(&q)
		})
		.map(|(i, _)| i)
		.collect()
}

/// Diff rows whose old or new text matches `query` with explicit Match Case,
/// Whole Word, and Regular Expression options.
pub fn diff_hits_with(
	doc: Option<&DiffDoc>,
	query: &str,
	case: bool,
	word: bool,
	regex: bool,
) -> Vec<usize> {
	let (Some(doc), Some(matcher)) = (doc, FindMatcher::new(query, case, word, regex)) else {
		return Vec::new();
	};
	let has =
		|line: &Option<crate::model::Line>| line.as_ref().is_some_and(|l| matcher.is_match(&l.text));
	doc.rows
		.iter()
		.enumerate()
		.filter(|(_, row)| has(&row.old) || has(&row.new))
		.map(|(i, _)| i)
		.collect()
}

/// A short verb phrase for `op` (spinners and failure notes).
pub fn op_label(op: &Op) -> String {
	match op {
		Op::Stage(p) if p.len() == 1 => tr!("op.stage-file", path = file_name(&p[0])),
		Op::Stage(_) => tr!("op.stage-files").into_owned(),
		Op::Unstage(p) if p.len() == 1 => tr!("op.unstage-file", path = file_name(&p[0])),
		Op::Unstage(_) => tr!("op.unstage-files").into_owned(),
		Op::StageAll => tr!("op.stage-all").into_owned(),
		Op::UnstageAll => tr!("op.unstage-all").into_owned(),
		Op::StageHunk { .. } => tr!("op.stage-hunk").into_owned(),
		Op::StageLines { .. } => tr!("op.stage-lines").into_owned(),
		Op::UnstageLines { .. } => tr!("op.unstage-lines").into_owned(),
		Op::DiscardLines { .. } => tr!("op.discard-lines").into_owned(),
		Op::StageSelection { .. } => tr!("op.stage-selection").into_owned(),
		Op::Discard(_) => tr!("op.discard").into_owned(),
		Op::DeleteFile(p) => tr!("op.delete-file", path = file_name(p)),
		Op::StashFile(p) => tr!("op.stash-file", path = file_name(p)),
		Op::StashFiles { paths, .. } => tr!("op.stash-files", count = paths.len()),
		Op::Ignore(p) => tr!("op.ignore", pattern = p),
		Op::Commit { amend: true, .. } => tr!("op.amend").into_owned(),
		Op::Commit { push: true, .. } => tr!("op.commit-push").into_owned(),
		Op::Commit { .. } => tr!("op.commit").into_owned(),
		Op::Reword { .. } => tr!("op.reword").into_owned(),
		Op::RewordCommit { sha, .. } => tr!("op.reword-commit", id = crate::model::short(sha)),
		Op::Checkout(b) | Op::CheckoutDetached(b) => {
			tr!("op.checkout", target = crate::model::short(b))
		},
		Op::CreateBranch { name, .. } => tr!("op.create-branch", name = name),
		Op::RenameBranch { from, .. } => tr!("op.rename-branch", from = from),
		Op::DeleteBranches(b) if b.len() == 1 => tr!("op.delete-branch", name = &b[0]),
		Op::DeleteBranches(b) => tr!("op.delete-branches", count = b.len()),
		Op::DeleteRemoteBranch { remote, name } => {
			tr!("op.delete-remote-branch", remote = remote, name = name)
		},
		Op::FastForward(b) => tr!("op.fast-forward", target = b),
		Op::FastForwardTo { target, .. } => tr!("op.fast-forward-to", target = target),
		Op::Merge(b) => tr!("op.merge", target = b),
		Op::MergeInto { source, target } => tr!("op.merge-into", source = source, target = target),
		Op::Rebase(b) => tr!("op.rebase", target = b),
		Op::RebaseOnto { source, target } => tr!("op.rebase-onto", source = source, target = target),
		Op::InteractiveRebase { .. } => tr!("op.interactive-rebase").into_owned(),
		Op::CherryPick(id) => tr!("op.cherry-pick", id = crate::model::short(id)),
		Op::CherryPickMany(ids) => tr!("op.cherry-pick-many", count = ids.len()),
		Op::Squash { .. } => tr!("op.squash").into_owned(),
		Op::InteractiveCherryPick { .. } => tr!("op.interactive-cherry-pick").into_owned(),
		Op::Revert(id) => tr!("op.revert", id = crate::model::short(id)),
		Op::Reset { mode, .. } => tr!("op.reset", mode = mode.as_str()),
		Op::CreateTag { name, .. } => tr!("op.create-tag", name = name),
		Op::DeleteTag(t) => tr!("op.delete-tag", name = t),
		Op::PushTag { name, .. } => tr!("op.push-tag", name = name),
		Op::Stash(_) => tr!("op.stash").into_owned(),
		Op::StashPop(_) => tr!("op.stash-pop").into_owned(),
		Op::StashApply(_) => tr!("op.stash-apply").into_owned(),
		Op::StashDrop(_) => tr!("op.stash-drop").into_owned(),
		Op::StashEntry { verb: StashVerb::Pop, .. } => tr!("op.stash-pop").into_owned(),
		Op::StashEntry { verb: StashVerb::Apply, .. } => tr!("op.stash-apply").into_owned(),
		Op::StashEntry { verb: StashVerb::Drop, .. } => tr!("op.stash-drop").into_owned(),
		Op::StashDropMany(indices) => tr!("op.stash-drop-many", count = indices.len()),
		Op::Fetch { .. } => tr!("op.fetch").into_owned(),
		Op::Pull(_) => tr!("op.pull").into_owned(),
		Op::Push { .. } => tr!("op.push").into_owned(),
		Op::PushBranch { local, remote, .. } => {
			tr!("op.push-branch", branch = local, remote = remote)
		},
		Op::AddRemote { name, .. } => tr!("op.add-remote", name = name),
		Op::RemoveRemote(name) => tr!("op.remove-remote", name = name),
		Op::SavePatch { .. } | Op::SaveChanges { .. } => tr!("op.save-patch").into_owned(),
		Op::Continue => tr!("op.continue").into_owned(),
		Op::Skip => tr!("op.skip").into_owned(),
		Op::Abort => tr!("op.abort").into_owned(),
		Op::SaveConflictResolution { path, .. } => {
			tr!("op.save-conflict", path = file_name(path))
		},
		Op::TakeConflictSide { path, .. } => {
			tr!("op.resolve-conflict", path = file_name(path))
		},
		Op::MarkAllResolved => tr!("op.mark-all-resolved").into_owned(),
		Op::Lfs(op) => tr!("op.lfs", command = op.as_str()),
		Op::LfsTrack(p) => tr!("op.lfs-track", pattern = p),
		Op::LfsUntrack(p) => tr!("op.lfs-untrack", pattern = p),
		Op::Untrack(p) if p.len() == 1 => tr!("op.untrack-file", path = file_name(&p[0])),
		Op::Untrack(p) => tr!("op.untrack-files", count = p.len()),
		Op::SparseSet(_) => tr!("op.sparse").into_owned(),
		Op::SparseDisable => tr!("op.sparse-disable").into_owned(),
		Op::SubmoduleUseHead(_) => tr!("op.submodule-use-head").into_owned(),
		Op::InitialCommit { .. } => tr!("op.initial-commit").into_owned(),
		Op::Maintenance => tr!("op.maintenance").into_owned(),
		Op::Deepen(n) => tr!("op.deepen", count = *n),
		Op::Unshallow => tr!("op.unshallow").into_owned(),
		Op::SubmoduleAdd { path, .. } => tr!("op.submodule-add", path = path),
		Op::SubmoduleInit(_) => tr!("op.submodule-init").into_owned(),
		Op::SubmoduleUpdate { .. } => tr!("op.submodule-update").into_owned(),
		Op::SubmoduleSync(_) => tr!("op.submodule-sync").into_owned(),
		Op::WorktreeAdd { .. } => tr!("op.worktree-add").into_owned(),
		Op::WorktreeLock { .. } => tr!("op.worktree-lock").into_owned(),
		Op::WorktreeUnlock(_) => tr!("op.worktree-unlock").into_owned(),
		Op::WorktreePrune => tr!("op.worktree-prune").into_owned(),
		Op::WorktreeRemove { .. } => tr!("op.worktree-remove").into_owned(),
		Op::WorktreeRemoveWithBranch { branch, .. } => {
			tr!("op.worktree-remove-with-branch", branch = branch)
		},
		Op::FetchRemote(remote) => tr!("op.fetch-remote", remote = remote),
		Op::EditRemote { name, .. } => tr!("op.edit-remote", name = name),
		Op::SetUpstream { branch, upstream } => {
			if upstream.is_some() {
				tr!("op.set-upstream", branch = branch)
			} else {
				tr!("op.unset-upstream", branch = branch)
			}
		},
		Op::DeleteBranchBoth { name, remote, .. } => {
			tr!("op.delete-branch-both", name = name, remote = remote)
		},
		Op::PushTagAll(name) => tr!("op.push-tag-all", name = name),
		Op::DeleteTagRemote { remote, name } => {
			tr!("op.delete-tag-remote", name = name, remote = remote)
		},
		Op::DeleteTagAllRemotes(name) => tr!("op.delete-tag-all-remotes", name = name),
		Op::AnnotateTag { name, .. } => tr!("op.annotate-tag", name = name),
		Op::EditStashMessage { .. } => tr!("op.edit-stash-message").into_owned(),
		Op::CreateBranchFromStash { name, .. } => tr!("op.create-branch-from-stash", name = name),
		Op::DropCommits(ids) => tr!("op.drop-commits", count = ids.len()),
		Op::SubmoduleDiscard(path) => tr!("op.submodule-discard", path = path),
		Op::SubmoduleRemove(path) => tr!("op.submodule-remove", path = path),
		Op::ApplyPatch(_) => tr!("op.apply-patch").into_owned(),
		Op::DeleteFiles(paths) => tr!("op.delete-files", count = paths.len()),
		Op::IgnoreMany(_) => tr!("op.ignore-many").into_owned(),
		Op::RestoreFilesFromCommit { paths, .. } if paths.len() == 1 => {
			tr!("op.restore-file", path = file_name(&paths[0]))
		},
		Op::RestoreFilesFromCommit { paths, .. } => tr!("op.restore-files", count = paths.len()),
		Op::UnstageAndDiscard(_) => tr!("op.discard").into_owned(),
		Op::MarkConflicted(paths) if paths.len() == 1 => {
			tr!("op.mark-conflicted-file", path = file_name(&paths[0]))
		},
		Op::MarkConflicted(paths) => tr!("op.mark-conflicted", count = paths.len()),
		Op::SubmoduleEditUrl { path, .. } => tr!("op.submodule-edit-url", path = path),
		Op::SubmoduleCommit { path, .. } => tr!("op.submodule-commit", path = path),
		Op::Undo(_) => tr!("op.undo").into_owned(),
		Op::Redo(_) => tr!("op.redo").into_owned(),
	}
}

/// The status stamps of `path`'s stages and file while it is unmerged.
fn conflict_stamps(working: &Working, path: &str) -> Option<(u64, u64)> {
	working
		.files
		.iter()
		.find(|f| f.path == path && f.staged == Some(Change::Conflicted))
		.map(|f| (f.staged_stamp, f.unstaged_stamp))
}

/// The last path segment.
fn file_name(path: &str) -> &str {
	path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
	use std::{
		cell::{Cell, RefCell},
		path::{Path, PathBuf},
		process::Command,
		rc::Rc,
		sync::Arc,
		time::{Duration, Instant},
	};

	use super::{
		FILE_CONTENT_CACHE_SIZE, FileCacheKey, FileContentCache, HunkMove, NAV_DEPTH, Open, OpenMode,
		Quiet, RepoPlace, RepoSession, SearchMode, Selection, Travel, adjacent, diff_hits_with,
		graph_hits, hunk_move, shift_select_indices,
	};
	use crate::{
		Encoding, GitConfig,
		model::{
			Change, Commit, DiffDoc, DiffRequest, DiffRow, FileDoc, Line, RefVisibility, Rev,
			ReviewDetail, ReviewSource, RowKind, Scope, Snapshot, Working, WorkingFile,
		},
		notes::{Level, Notes},
		ops::Op,
		worker::{Engine, Event, Job},
	};

	/// An engine that keeps the jobs it is given and answers with the
	/// events a test queues.
	#[derive(Clone, Default)]
	struct Script(Rc<ScriptState>);

	/// What a [`Script`] and its test share.
	#[derive(Default)]
	struct ScriptState {
		/// The last ticket given.
		ticket: Cell<u64>,
		/// Every job submitted, oldest first.
		jobs:   RefCell<Vec<Job>>,
		/// Events not drained yet.
		events: RefCell<Vec<(u64, Event)>>,
	}

	impl Engine for Script {
		fn submit(&self, job: Job) -> u64 {
			self.0.ticket.set(self.0.ticket.get() + 1);
			self.0.jobs.borrow_mut().push(job);
			self.0.ticket.get()
		}

		fn drain(&self) -> Vec<(u64, Event)> {
			self.0.events.take()
		}
	}

	impl Script {
		/// A session on this engine (its `Open` job gets ticket 1).
		fn session(&self) -> RepoSession {
			let place = RepoPlace::local(PathBuf::from("/scripted"));
			RepoSession::with_engine(place, Box::new(self.clone()), RefVisibility::default())
		}

		/// Delivers `event` for `ticket` to `s`.
		fn answer(&self, s: &mut RepoSession, ticket: u64, event: Event) {
			self.0.events.borrow_mut().push((ticket, event));
			s.poll(&mut Notes::default(), Quiet::default());
		}

		/// The diff requests submitted so far.
		fn diffs(&self) -> Vec<DiffRequest> {
			let jobs = self.0.jobs.borrow();
			jobs
				.iter()
				.filter_map(|j| match j {
					Job::Diff(request) => Some(request.clone()),
					_ => None,
				})
				.collect()
		}

		/// How many refreshes were submitted so far.
		fn refreshes(&self) -> usize {
			self
				.0
				.jobs
				.borrow()
				.iter()
				.filter(|j| matches!(j, Job::Refresh))
				.count()
		}
	}

	/// A status event of `files`.
	fn status(files: Vec<WorkingFile>) -> Event {
		Event::Status {
			working:         Working { files },
			operation:       None,
			commit_template: None,
		}
	}

	/// A complete snapshot with `branch` checked out.
	fn on_branch(branch: &str) -> Event {
		let head = crate::model::Head::Branch { name: branch.into(), oid: Some("abc".into()) };
		Event::Snapshot(Box::new(Snapshot { head, ..Snapshot::default() }))
	}

	/// Branch `tip` compared with `develop`.
	fn since_develop(tip: &str) -> ReviewSource {
		ReviewSource::Branch { tip: tip.into(), base: Some("develop".into()) }
	}

	/// What the worker read of `source`.
	fn read_of(source: &ReviewSource) -> Event {
		Event::Review(Box::new(ReviewDetail {
			source:  source.clone(),
			scope:   Scope::Staged,
			base:    None,
			commits: 1,
			files:   Vec::new(),
		}))
	}

	#[test]
	fn a_branch_comparison_reads_head_again_and_answers_for_the_branch_it_finds() {
		let script = Script::default();
		let mut s = script.session();
		script.answer(&mut s, 1, on_branch("feature"));
		let ticket = s.compare_branch(Some("develop".into()));
		assert_eq!(ticket, 2, "a refresh of its own");
		// A read asked for before it may hold the branch left since.
		script.answer(&mut s, 1, on_branch("feature"));
		assert!(
			!script
				.0
				.jobs
				.borrow()
				.iter()
				.any(|j| matches!(j, Job::Review(_)))
		);
		script.answer(&mut s, 2, on_branch("other"));
		let source = since_develop("other");
		assert_eq!(script.0.jobs.borrow().last(), Some(&Job::Review(source.clone())));
		assert_eq!(s.take_comparison(ticket), None, "its base is still unread");
		script.answer(&mut s, 3, read_of(&source));
		assert_eq!(s.take_comparison(ticket), Some(Ok(source.clone())));
		assert_eq!(s.take_comparison(ticket), None, "taken once");
		assert!(s.review(&source).is_none(), "no review reads it");
	}

	#[test]
	fn a_branch_comparison_ends_with_the_read_that_failed() {
		let failed = |what: &'static str| Event::Failed { what: what.into(), error: what.into() };
		let script = Script::default();
		let mut s = script.session();
		// The repository was found but its first snapshot fails.
		let unread = s.compare_branch(None);
		script.answer(&mut s, 2, failed("snapshot"));
		assert_eq!(s.take_comparison(unread), Some(Err("snapshot".into())));

		let bad_base = s.compare_branch(Some("typo".into()));
		script.answer(&mut s, 3, on_branch("feature"));
		script.answer(&mut s, 4, failed("review"));
		assert_eq!(s.take_comparison(bad_base), Some(Err("review".into())));

		let detached = s.compare_branch(None);
		let head = crate::model::Head::Detached { oid: "abc".into() };
		let snap = Snapshot { head, ..Snapshot::default() };
		script.answer(&mut s, 5, Event::Snapshot(Box::new(snap)));
		let answer = s.take_comparison(detached).expect("answered");
		assert!(answer.is_err_and(|e| e.contains("detached")));
	}

	#[test]
	fn reviews_of_two_branches_keep_their_files_beside_each_other() {
		let script = Script::default();
		let mut s = script.session();
		script.answer(&mut s, 1, on_branch("one"));
		let (one, two) = (since_develop("one"), since_develop("two"));
		s.read_review(one.clone());
		s.read_review(two.clone());
		script.answer(&mut s, 3, read_of(&two));
		assert!(!s.reviews_read());
		script.answer(&mut s, 2, read_of(&one));
		assert!(s.reviews_read());
		for source in [&one, &two] {
			let detail = s.review(source).and_then(|r| r.detail.as_ref());
			assert_eq!(detail.map(|d| &d.source), Some(source));
		}
		s.keep_reviews(|source| *source == two);
		assert!(s.review(&one).is_none() && s.review(&two).is_some());
	}

	#[test]
	fn the_working_tree_reads_as_git_status_counts_it_and_every_read_counts() {
		use stencil_vcs::FileStatus;

		use crate::model::{Branch, Head};

		let script = Script::default();
		let mut s = script.session();
		let snap = Snapshot {
			head: Head::Branch { name: "main".into(), oid: Some("abc".into()) },
			branches: vec![Branch {
				name:     "main".into(),
				remote:   None,
				target:   "abc".into(),
				upstream: Some("origin/main".into()),
				ahead:    2,
				behind:   1,
				gone:     false,
				current:  true,
			}],
			..Snapshot::default()
		};
		script.answer(&mut s, 1, Event::Snapshot(Box::new(snap)));
		let side = |path: &str, staged, unstaged| WorkingFile { staged, unstaged, ..edited(path, 1) };
		let files = vec![
			side("both.rs", Some(Change::Modified), Some(Change::Modified)),
			side("staged.rs", Some(Change::Added), None),
			side("new.txt", None, Some(Change::Untracked)),
			side("clash.rs", Some(Change::Conflicted), Some(Change::Conflicted)),
		];
		script.answer(&mut s, 2, status(files.clone()));
		// The same status again still counts: the Files pane's ask waits on it.
		script.answer(&mut s, 3, status(files));
		assert_eq!(s.status_read().count, 3);
		let read = s.worktree_status();
		let sum = &read.summary;
		assert_eq!(
			(sum.branch.as_deref(), sum.commit.as_deref(), sum.upstream.as_deref()),
			(Some("main"), Some("abc"), Some("origin/main"))
		);
		assert_eq!((sum.ahead, sum.behind), (2, 1));
		assert_eq!(
			(sum.staged, sum.modified, sum.untracked, sum.conflicted),
			(2, 1, 1, 1),
			"each side of a change counts once; a conflict on neither"
		);
		let statuses: Vec<_> = read
			.entries
			.iter()
			.map(|e| (String::from_utf8_lossy(&e.path).into_owned(), e.status))
			.collect();
		assert_eq!(statuses, vec![
			("both.rs".to_owned(), FileStatus::Modified),
			("staged.rs".to_owned(), FileStatus::Staged),
			("new.txt".to_owned(), FileStatus::Untracked),
			("clash.rs".to_owned(), FileStatus::Conflicted),
		]);
	}

	/// A worktree edit of `path`, its content stamped `stamp`.
	fn edited(path: &str, stamp: u64) -> WorkingFile {
		WorkingFile {
			path:           path.to_owned(),
			old_path:       None,
			staged:         None,
			unstaged:       Some(Change::Modified),
			staged_stat:    None,
			unstaged_stat:  Some((1, 1)),
			conflict:       None,
			staged_stamp:   1,
			unstaged_stamp: stamp,
		}
	}

	/// A throwaway repository, deleted on drop.
	struct TempRepo(PathBuf);

	impl TempRepo {
		/// `git init` with an identity and `commits` commits of `f<i>.txt`.
		fn new(name: &str, commits: usize) -> Self {
			let dir = std::env::temp_dir().join(format!("git-session-{name}-{}", std::process::id()));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(&dir).expect("temp dir");
			let repo = Self(dir);
			repo.git(&["init", "-q", "-b", "main"]);
			repo.git(&["config", "user.name", "Ada"]);
			repo.git(&["config", "user.email", "ada@example.com"]);
			repo.git(&["config", "commit.gpgsign", "false"]);
			for i in 0..commits {
				repo.write(&format!("f{i}.txt"), &format!("{i}\n"));
				repo.git(&["add", "-A"]);
				repo.git(&["commit", "-q", "-m", &format!("commit {i}")]);
			}
			repo
		}

		/// Runs git in the repository.
		fn git(&self, args: &[&str]) -> String {
			let out = Command::new("git")
				.arg("-C")
				.arg(&self.0)
				.args(args)
				.output()
				.expect("git");
			assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
			String::from_utf8_lossy(&out.stdout).trim().to_owned()
		}

		/// Writes a file.
		fn write(&self, path: &str, text: &str) {
			std::fs::write(self.0.join(path), text).expect("write");
		}

		/// The root.
		fn path(&self) -> &Path {
			&self.0
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// Opens `repo` and waits for its real snapshot.
	fn open(repo: &TempRepo) -> (RepoSession, Notes) {
		let mut session = RepoSession::open(
			repo.path().to_path_buf(),
			GitConfig::default(),
			None,
			&stencil_thread::Later::default(),
			RefVisibility::default(),
		);
		let mut notes = Notes::default();
		settle(&mut session, &mut notes, |s| s.ready);
		(session, notes)
	}

	/// Polls until `done` (panics after 15 s).
	fn settle(session: &mut RepoSession, notes: &mut Notes, done: impl Fn(&RepoSession) -> bool) {
		let start = Instant::now();
		while !done(session) {
			assert!(start.elapsed() < Duration::from_secs(15), "timed out; notes: {notes:?}");
			session.poll(notes, Quiet::default());
			std::thread::sleep(Duration::from_millis(15));
		}
	}

	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn linked_edits_and_reverts_update_without_moving_history() {
		let repo = TempRepo::new("linked", 1);
		let (mut s, mut notes) = open(&repo);
		// A detached checkout changes neither the branch list nor this HEAD.
		repo.git(&["worktree", "add", "-q", "--detach", "linked"]);
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.worktrees.len() == 1);
		let history = s.history();
		assert_eq!(s.snap.worktrees[0].changes, 0);

		repo.write("linked/f0.txt", "edited\n");
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes == 1);
		repo.write("linked/extra", "new\n");
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes == 2);
		repo.write("linked/f0.txt", "0\n");
		std::fs::remove_file(repo.path().join("linked/extra")).unwrap();
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes == 0);
		assert_eq!(s.history(), history);

		repo.git(&["worktree", "remove", "linked"]);
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.worktrees.is_empty());
	}

	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn linked_worktrees_past_the_watched_ones_are_counted_but_update_on_reload() {
		let repo = TempRepo::new("watched", 1);
		let trees = crate::worker::WATCHED_WORKTREES + 1;
		for i in 0..trees {
			repo.git(&["worktree", "add", "-q", "--detach", &format!("wt{i}")]);
			repo.write(&format!("wt{i}/f0.txt"), "edited\n");
		}
		// wt0 last saw git activity long ago: the one left unwatched.
		let admin = repo.path().join(".git/worktrees/wt0");
		for name in ["index", "HEAD"] {
			let file = std::fs::File::options()
				.write(true)
				.open(admin.join(name))
				.unwrap();
			file
				.set_modified(std::time::SystemTime::UNIX_EPOCH)
				.unwrap();
		}
		let changes = |s: &RepoSession, name: &str| {
			s.snap
				.worktrees
				.iter()
				.find(|w| w.path.ends_with(name))
				.map(|w| w.changes)
		};
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| {
			s.snap.worktrees.len() == trees && s.snap.worktrees.iter().all(|w| w.changes == 1)
		});

		repo.write("wt0/f0.txt", "0\n");
		repo.write("wt1/f0.txt", "0\n");
		settle(&mut s, &mut notes, |s| changes(s, "wt1") == Some(0));
		assert_eq!(changes(&s, "wt0"), Some(1), "an unwatched worktree waits for a full read");
		s.reload();
		settle(&mut s, &mut notes, |s| changes(s, "wt0") == Some(0));
	}

	#[test]
	fn manual_reload_recounts_index_only_changes_in_linked_worktrees() {
		let repo = TempRepo::new("linked-index", 1);
		repo.git(&["worktree", "add", "-q", "-b", "other", "linked"]);
		repo.git(&["-C", "linked", "rm", "-q", "--cached", "f0.txt"]);
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| s.snap.worktrees[0].changes > 0);
		let history = s.history();
		repo.git(&["-C", "linked", "reset", "-q", "HEAD"]);
		s.reload();
		settle(&mut s, &mut notes, |s| s.history() > history && s.snap.worktrees[0].changes == 0);
		assert_eq!(s.snap.worktrees[0].branch.as_deref(), Some("other"));
	}

	#[test]
	fn a_list_shows_one_kind_alone_only_while_it_has_another() {
		let repo = TempRepo::new("only", 2);
		let (mut s, mut notes) = open(&repo);
		repo.write("f0.txt", "changed\n");
		repo.write("f1.txt", "changed\n");
		repo.write("new.txt", "new\n");
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.working.unstaged().count() == 3);
		s.toggle_only(&Scope::Unstaged, Change::Untracked);
		let picked = vec![String::from("f0.txt"), String::from("new.txt")];
		s.run(Op::Stage(picked), &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 2);
		assert_eq!(s.only.unstaged, None, "no untracked file is left unstaged");
		// Staged: modified and added; unstaged: modified, then untracked too.
		s.toggle_only(&Scope::Staged, Change::Added);
		s.toggle_only(&Scope::Unstaged, Change::Modified);
		repo.write("new2.txt", "new\n");
		s.refresh();
		settle(&mut s, &mut notes, |s| s.snap.working.unstaged().count() == 2);
		assert_eq!((s.only.unstaged, s.only.staged), (Some(Change::Modified), Some(Change::Added)));
		s.run(Op::Stage(vec![String::from("new2.txt")]), &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 3);
		assert_eq!(s.only.unstaged, None, "the modified file is all the list has left");
	}

	#[test]
	fn observed_git_mutations_report_errors_and_keep_journal_and_refresh() {
		let repo = TempRepo::new("observed", 1);
		let (mut s, mut notes) = open(&repo);
		repo.write("f0.txt", "changed\n");
		let staged = s
			.run_observed(Op::Stage(vec![String::from("f0.txt")]))
			.unwrap();
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert!(staged.recv().unwrap().is_ok());
		let committed = s
			.run_observed(Op::Commit {
				summary:   String::from("automation"),
				body:      String::new(),
				amend:     false,
				push:      false,
				no_verify: false,
				gpg_sign:  None,
			})
			.unwrap();
		settle(&mut s, &mut notes, |s| {
			s.running.is_empty()
				&& s
					.snap
					.commits
					.first()
					.is_some_and(|c| c.subject == "automation")
		});
		assert!(committed.recv().unwrap().is_ok());
		assert_eq!(s.undo.len(), 1);
		assert!(s.snap.working.files.is_empty());
		let failed = s
			.run_observed(Op::Checkout(String::from("no-such-branch")))
			.unwrap();
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert!(failed.recv().unwrap().is_err());
		assert_eq!(s.undo.len(), 1);
		s.ready = false;
		assert!(s.run_observed(Op::StageAll).is_err());
	}

	#[test]
	fn a_repository_read_before_the_window_wires_its_wake_still_loads() {
		for commits in [2, 0] {
			let repo = TempRepo::new(&format!("boot-{commits}"), commits);
			// Headless boot: the worker reads an uncached repository before the
			// driver wires its wake, and the driver polls only when woken.
			let cache = repo.path().join(".git/git-cache");
			let waker = stencil_thread::Later::default();
			let mut session = RepoSession::open(
				repo.path().to_path_buf(),
				GitConfig::default(),
				Some(cache.clone()),
				&waker,
				RefVisibility::default(),
			);
			// The cache is written after the snapshot event (and its wake).
			let cached = || {
				std::fs::read_dir(cache.join("snapshots-v1")).is_ok_and(|entries| {
					entries
						.flatten()
						.any(|e| e.path().extension().is_some_and(|x| x == "json"))
				})
			};
			let start = Instant::now();
			while !cached() {
				assert!(start.elapsed() < Duration::from_secs(15), "no snapshot was read");
				std::thread::sleep(Duration::from_millis(5));
			}
			let (wake, wakes) = flume::unbounded();
			waker.set(stencil_thread::Wake::Channel(wake));
			assert!(
				wakes.recv_timeout(Duration::from_secs(5)).is_ok(),
				"the boot-time snapshot never woke the window"
			);
			let mut notes = Notes::default();
			session.poll(&mut notes, Quiet::default());
			assert!(session.ready, "notes: {notes:?}");
			assert_eq!(session.snap.commits.len(), commits);
		}
	}

	#[test]
	fn hunk_steps_stay_in_the_file_until_its_ends() {
		assert_eq!(hunk_move(0, 3, 1), HunkMove::To(1));
		assert_eq!(hunk_move(2, 3, -1), HunkMove::To(1));
		assert_eq!(hunk_move(2, 3, 1), HunkMove::Next);
		assert_eq!(hunk_move(0, 3, -1), HunkMove::Prev);
		// A file without hunks (binary, image) always rolls over.
		assert_eq!(hunk_move(0, 0, 1), HunkMove::Next);
		assert_eq!(hunk_move(0, 0, -1), HunkMove::Prev);
		assert_eq!(adjacent(Some(1), 3, 1), Some(2));
		assert_eq!(adjacent(Some(2), 3, 1), None);
		assert_eq!(adjacent(Some(0), 3, -1), None);
		assert_eq!(adjacent(None, 3, 1), Some(0));
		assert_eq!(adjacent(None, 3, -1), None);
	}

	#[test]
	fn hunk_steps_roll_into_the_adjacent_file_and_whitespace_reloads() {
		let repo = TempRepo::new("roll", 0);
		let lines = |edit: Option<(usize, &str)>| -> String {
			(1..=20)
				.map(|n| match edit {
					Some((at, text)) if at == n => format!("{text}\n"),
					_ => format!("{n}\n"),
				})
				.collect()
		};
		repo.write("a.txt", &lines(None));
		repo.write("b.txt", &lines(None));
		repo.git(&["add", "-A"]);
		repo.git(&["commit", "-q", "-m", "base"]);
		repo.write("a.txt", &lines(Some((2, "two"))).replace("19\n", "nineteen\n"));
		repo.write("b.txt", &lines(Some((10, "  10"))));
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| s.snap.working.files.len() == 2);
		let request = |path: &str| DiffRequest {
			path:       path.to_owned(),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		let loaded = |path: &'static str, hunks: usize| {
			move |s: &RepoSession| {
				s.open.as_ref().is_some_and(|o| {
					o.request.path == path
						&& o
							.doc
							.as_ref()
							.is_some_and(|d| d.request == o.request && d.hunks.len() == hunks)
				})
			}
		};
		s.open_file(request("a.txt"), OpenMode::Diff);
		settle(&mut s, &mut notes, loaded("a.txt", 2));
		s.hunk_or_file(1);
		assert_eq!(s.open.as_ref().map(|o| o.hunk), Some(1));
		// Past the last hunk: the next file, on its first hunk.
		s.hunk_or_file(1);
		settle(&mut s, &mut notes, loaded("b.txt", 1));
		assert_eq!(s.open.as_ref().map(|o| o.hunk), Some(0));
		// Before the first hunk: back to a.txt, landing on its last hunk.
		s.hunk_or_file(-1);
		settle(&mut s, &mut notes, loaded("a.txt", 2));
		assert_eq!(s.open.as_ref().map(|o| o.hunk), Some(1));
		assert!(!s.step_file(-1, false), "a.txt is the first file");
		// b.txt only changed indentation: ignoring whitespace empties it.
		assert!(s.step_file(1, false));
		settle(&mut s, &mut notes, loaded("b.txt", 1));
		s.set_whitespace(crate::model::Whitespace::IgnoreSpace);
		assert_eq!(
			s.open.as_ref().and_then(Open::diff).map(|d| d.hunks.len()),
			Some(1),
			"the exact diff shows until the whitespace-blind one arrives"
		);
		settle(&mut s, &mut notes, loaded("b.txt", 0));
		let doc = s.open.as_ref().and_then(|o| o.doc.clone()).expect("doc");
		assert!(!doc.patchable, "whitespace-blind rows are not stageable");
	}

	#[test]
	fn a_deleted_files_whole_sides_read_beside_its_diff() {
		let repo = TempRepo::new("deleted", 1);
		std::fs::remove_file(repo.path().join("f0.txt")).expect("remove");
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| !s.snap.working.files.is_empty());
		s.open_file(
			DiffRequest {
				path:       String::from("f0.txt"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		s.load_whole_file();
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.whole.is_some()));
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.error, None, "the diff stands");
		let file = open.whole.clone().expect("answered").expect("read");
		assert_eq!(file.text.to_string(), "", "the missing new side is empty");
		assert_eq!(
			file
				.bases
				.index
				.as_ref()
				.map(ToString::to_string)
				.as_deref(),
			Some("0\n")
		);
	}

	#[test]
	fn a_failed_whole_sides_read_leaves_the_diff_standing() {
		let script = Script::default();
		let mut s = script.session();
		s.open_file(
			DiffRequest {
				path:       String::from("guide.md"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		s.load_whole_file();
		let ticket = script.0.ticket.get();
		let failed = Event::Failed { what: "whole sides".into(), error: String::from("gone") };
		script.answer(&mut s, ticket, failed);
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.error, None, "the diff stands");
		assert_eq!(open.whole, Some(Err(String::from("gone"))));
	}

	#[test]
	fn selection_extends_and_toggles_in_graph_order() {
		let repo = TempRepo::new("select", 4);
		let (mut s, _) = open(&repo);
		let ids: Vec<String> = s.snap.commits.iter().map(|c| c.id.clone()).collect();
		assert_eq!(ids.len(), 4);
		s.select_commit(&ids[1], false, false);
		s.select_commit(&ids[3], true, false);
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &ids[1..=3] && anchor == &ids[1])
		);
		s.select_commit(&ids[0], false, true);
		assert!(matches!(&s.sel, Selection::Commits { ids: got, .. } if got == &ids));
		s.select_commit(&ids[2], false, true);
		let expect = [ids[0].clone(), ids[1].clone(), ids[3].clone()];
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &expect && anchor == &ids[0])
		);
		s.step(1);
		assert_eq!(s.sel.commit(), Some(ids[1].as_str()), "step moves from the anchor");
	}

	#[test]
	fn shift_select_indices_extends_backtracks_and_pivots() {
		// Extend downward from 1 -> 4.
		assert_eq!(shift_select_indices(&[1], 1, 1, 4), vec![1, 2, 3, 4]);
		// Backtrack upward toward anchor (4 -> 2): contracts instead of growing.
		assert_eq!(shift_select_indices(&[1, 2, 3, 4], 1, 4, 2), vec![1, 2]);
		// Backtrack all the way to anchor (2 -> 1).
		assert_eq!(shift_select_indices(&[1, 2], 1, 2, 1), vec![1]);
		// Pivot past anchor upward (from [1, 2, 3] anchored at 1, focused at 3 ->
		// target 0).
		assert_eq!(shift_select_indices(&[1, 2, 3], 1, 3, 0), vec![0, 1]);
		// Extend upward from 3 -> 1, then backtrack downward (1 -> 2).
		assert_eq!(shift_select_indices(&[3], 3, 3, 1), vec![1, 2, 3]);
		assert_eq!(shift_select_indices(&[1, 2, 3], 3, 1, 2), vec![2, 3]);
		// Pivot past anchor downward (from [1, 2] anchored at 2, focused at 1 ->
		// target 4).
		assert_eq!(shift_select_indices(&[1, 2], 2, 1, 4), vec![2, 3, 4]);
		// Discontiguous Cmd-click + Shift-click preserves unrelated selected
		// indices.
		assert_eq!(shift_select_indices(&[0, 3], 3, 3, 5), vec![0, 3, 4, 5]);
		assert_eq!(shift_select_indices(&[0, 3, 4, 5], 3, 5, 4), vec![0, 3, 4]);
		assert_eq!(shift_select_indices(&[0, 3, 4], 3, 4, 2), vec![0, 2, 3]);
	}

	#[test]
	fn shift_click_contracts_when_backtracking_in_repo_session() {
		let repo = TempRepo::new("shift-contract", 6);
		let (mut s, _) = open(&repo);
		let ids: Vec<String> = s.snap.commits.iter().map(|c| c.id.clone()).collect();
		assert_eq!(ids.len(), 6);
		s.select_commit(&ids[1], false, false);
		s.select_commit(&ids[4], true, false);
		assert!(matches!(&s.sel, Selection::Commits { ids: got, .. } if got == &ids[1..=4]));
		// Shift-click back toward anchor contracts to [1..=2].
		s.select_commit(&ids[2], true, false);
		assert!(matches!(&s.sel, Selection::Commits { ids: got, .. } if got == &ids[1..=2]));
		// Shift-click across anchor to 0 pivots to [0..=1].
		s.select_commit(&ids[0], true, false);
		assert!(matches!(&s.sel, Selection::Commits { ids: got, .. } if got == &ids[0..=1]));

		// Discontiguous Cmd-click + Shift-click keeps unrelated commits and never
		// sets anchor/last_focused to a Cmd-deselected commit.
		s.select_commit(&ids[0], false, false);
		s.select_commit(&ids[3], false, true);
		s.select_commit(&ids[5], true, false);
		let expect = [ids[0].clone(), ids[3].clone(), ids[4].clone(), ids[5].clone()];
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &expect && anchor == &ids[3])
		);
		s.select_commit(&ids[4], true, false);
		let expect = [ids[0].clone(), ids[3].clone(), ids[4].clone()];
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &expect && anchor == &ids[3])
		);
		// Cmd-deselecting a non-anchor commit keeps the existing anchor.
		s.select_commit(&ids[4], false, true);
		let expect = [ids[0].clone(), ids[3].clone()];
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &expect && anchor == &ids[3])
		);
		// Cmd-deselecting the anchor moves anchor to a remaining selected commit.
		s.select_commit(&ids[3], false, true);
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &ids[0..=0] && anchor == &ids[0])
		);
		s.select_commit(&ids[2], true, false);
		assert!(
			matches!(&s.sel, Selection::Commits { ids: got, anchor } if got == &ids[0..=2] && anchor == &ids[0])
		);
	}

	#[test]
	fn back_and_forward_retrace_selections_and_the_diff_surface() {
		let repo = TempRepo::new("travel", 3);
		repo.write("f0.txt", "changed\n");
		let (mut s, mut notes) = open(&repo);
		settle(&mut s, &mut notes, |s| !s.snap.working.files.is_empty());
		let ids: Vec<String> = s.snap.commits.iter().map(|c| c.id.clone()).collect();
		assert!(!s.can_travel(Travel::Back) && !s.travel(Travel::Back), "nowhere to go yet");
		s.select_commit(&ids[0], false, false);
		s.select_commit(&ids[1], false, false);
		s.select_wip();
		let request = DiffRequest {
			path:       String::from("f0.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		// Back closes the diff, keeping the working tree selected.
		assert!(s.travel(Travel::Back));
		assert!(s.open.is_none());
		assert_eq!(s.sel, Selection::Wip);
		assert!(s.travel(Travel::Back));
		assert_eq!(s.sel.commit(), Some(ids[1].as_str()));
		assert_eq!(s.reveal, Some(1), "the graph scrolls to the restored commit");
		// Forward reopens what back left.
		assert!(s.can_travel(Travel::Forward));
		assert!(s.travel(Travel::Forward) && s.travel(Travel::Forward));
		assert_eq!(s.open.as_ref().map(|o| o.request.path.as_str()), Some("f0.txt"));
		assert!(!s.can_travel(Travel::Forward));
		// A new step after going back drops the forward trail.
		assert!(s.travel(Travel::Back));
		s.select_commit(&ids[2], false, false);
		assert!(!s.can_travel(Travel::Forward));
		// A search's hits are one step; the stack stays bounded.
		s.open_search();
		s.set_search("commit 1");
		s.set_search("commit");
		assert_eq!(s.sel.commit(), Some(ids[0].as_str()));
		assert!(s.travel(Travel::Back));
		assert_eq!(s.sel.commit(), Some(ids[2].as_str()), "back skips the search hits");
		for _ in 0..NAV_DEPTH * 2 {
			s.step(1);
			s.step(-1);
		}
		let mut steps = 0;
		while s.travel(Travel::Back) {
			steps += 1;
		}
		assert_eq!(steps, NAV_DEPTH);
	}

	#[test]
	fn commit_clears_the_composer_and_undo_redo_move_head() {
		let repo = TempRepo::new("commit", 1);
		let (mut s, mut notes) = open(&repo);
		let before = repo.git(&["rev-parse", "HEAD"]);
		repo.write("new.txt", "hello\n");
		s.run(Op::Stage(vec![String::from("new.txt")]), &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert!(!s.can_commit(), "no subject yet");
		s.set_summary("add new");
		assert!(s.can_commit());
		s.commit(false, &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && !s.snap.working.is_dirty());
		assert!(s.composer.summary.is_empty());
		assert_eq!(s.undo.len(), 1);
		assert_ne!(repo.git(&["rev-parse", "HEAD"]), before);
		s.undo(&mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert_eq!(repo.git(&["rev-parse", "HEAD"]), before);
		assert_eq!((s.undo.len(), s.redo.len()), (0, 1));
		s.redo(&mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && !s.snap.working.is_dirty());
		assert_eq!((s.undo.len(), s.redo.len()), (1, 0));
	}

	#[test]
	fn an_open_unstaged_diff_follows_its_file_into_the_index() {
		let repo = TempRepo::new("follow", 1);
		repo.write("f0.txt", "changed\n");
		let (mut s, mut notes) = open(&repo);
		let request = DiffRequest {
			path:       String::from("f0.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		s.run(Op::Stage(vec![String::from("f0.txt")]), &mut notes);
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.request.scope == Scope::Staged
					&& o
						.doc
						.as_ref()
						.is_some_and(|d| d.request.scope == Scope::Staged)
			})
		});
		s.run(
			Op::Reset { to: repo.git(&["rev-parse", "HEAD"]), mode: crate::model::ResetMode::Hard },
			&mut notes,
		);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.open.is_none());
	}

	#[test]
	fn a_mutation_is_read_after_once_the_refresh_it_runs_applies() {
		let repo = TempRepo::new("read-after", 1);
		let (mut s, mut notes) = open(&repo);
		let done = s
			.run_observed(Op::CreateBranch { name: String::from("topic"), at: None })
			.expect("ready");
		let ticket = s.running.last().expect("running").ticket;
		assert!(!s.read_after(ticket));
		settle(&mut s, &mut notes, |s| s.read_after(ticket));
		assert!(done.try_recv().is_ok_and(|r| r.is_ok()));
		assert!(s.snap.branches.iter().any(|b| b.name == "topic"));
	}

	#[test]
	fn a_peeked_diff_loads_beside_the_open_file_and_keeps_only_the_latest() {
		let repo = TempRepo::new("peek", 3);
		repo.write("f0.txt", "changed\n");
		repo.write("f1.txt", "peeked\n");
		repo.write("f2.txt", "also\n");
		let (mut s, mut notes) = open(&repo);
		let request = |path: &str| DiffRequest {
			path:       String::from(path),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request("f0.txt"), OpenMode::Diff);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		s.peek_file(request("f2.txt"));
		s.peek_file(request("f1.txt"));
		settle(&mut s, &mut notes, |s| s.peek.as_ref().is_some_and(|p| p.doc.is_some()));
		let peek = s.peek.as_ref().expect("peek");
		let doc = peek.doc.as_deref().expect("doc");
		assert_eq!((peek.request.path.as_str(), doc.request.path.as_str()), ("f1.txt", "f1.txt"));
		let hunk = doc.hunks.first().expect("a hunk");
		let added: Vec<_> = doc.rows[hunk.row + 1..]
			.iter()
			.filter_map(|r| r.new.as_ref().map(|l| l.text.as_str()))
			.collect();
		assert_eq!(added, ["peeked"]);
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.request.path, "f0.txt", "the open file stays");
		s.close_peek();
		assert!(s.peek.is_none());
	}

	/// `+`/`-` lines of `git diff --cached`.
	fn cached_changes(repo: &TempRepo) -> Vec<String> {
		repo
			.git(&["diff", "--cached", "--no-color"])
			.lines()
			.filter(|l| {
				(l.starts_with('+') || l.starts_with('-'))
					&& !l.starts_with("+++")
					&& !l.starts_with("---")
			})
			.map(str::to_owned)
			.collect()
	}

	#[test]
	fn picked_rows_stage_exactly_their_lines() {
		let repo = TempRepo::new("pick", 0);
		repo.write("f.txt", "l1\nl2\nl3\nl4\nl5\nl6\nl7\n");
		repo.git(&["add", "-A"]);
		repo.git(&["commit", "-q", "-m", "base"]);
		repo.write("f.txt", "l1\nL2\nl3\nl4\nnew\nl5\nl7\n");
		let (mut s, mut notes) = open(&repo);
		let request = DiffRequest {
			path:       String::from("f.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		settle(&mut s, &mut notes, |s| s.open.as_ref().is_some_and(|o| o.doc.is_some()));
		let doc = s.open.as_ref().and_then(|o| o.doc.clone()).expect("doc");
		let find = |kind| doc.rows.iter().position(|r| r.kind == kind).expect("row");
		let (changed, added) = (find(RowKind::Changed), find(RowKind::Added));
		s.pick_row(changed, false, false);
		s.pick_row(added, false, true);
		s.apply_rows(super::RowAction::Stage, &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty() && s.snap.working.staged().count() == 1);
		assert_eq!(
			cached_changes(&repo),
			["-l2", "+L2", "+new"],
			"the deletion of l6 stays unstaged"
		);
		assert!(s.open.as_ref().is_some_and(|o| o.rows.is_empty()), "applying clears the pick");
	}

	#[test]
	fn history_shows_the_newest_change_and_diff_mode_returns_home() {
		let repo = TempRepo::new("history", 1);
		repo.write("f0.txt", "0\n1\n");
		repo.git(&["commit", "-q", "-am", "grow f0"]);
		let newest = repo.git(&["rev-parse", "HEAD"]);
		repo.write("f0.txt", "0\n1\n2\n");
		let (mut s, mut notes) = open(&repo);
		let request = DiffRequest {
			path:       String::from("f0.txt"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::History);
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.doc
					.as_ref()
					.is_some_and(|d| d.request.scope == Scope::Commit(newest.clone()))
			})
		});
		let open = s.open.as_ref().expect("open");
		assert_eq!(open.history.as_ref().map(|h| h.len()), Some(2));
		assert_eq!(open.picked.as_deref(), Some(newest.as_str()));
		s.set_mode(OpenMode::Diff);
		assert_eq!(s.open.as_ref().map(|o| o.request.scope.clone()), Some(Scope::Unstaged));
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.doc
					.as_ref()
					.is_some_and(|d| d.request.scope == Scope::Unstaged)
			})
		});
	}

	#[test]
	fn auto_fetch_notes_only_failure_while_a_requested_fetch_reports() {
		let origin = TempRepo::new("fetch-origin", 1);
		let repo = TempRepo::new("fetch", 1);
		repo.git(&["remote", "add", "origin", &origin.path().to_string_lossy()]);
		let (mut s, mut notes) = open(&repo);
		notes.take_fresh();
		let levels = |notes: &mut Notes| -> Vec<Level> {
			notes.take_fresh().into_iter().map(|n| n.level).collect()
		};

		s.auto_fetch(false);
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert!(s.last_fetch.is_some(), "the auto-fetch ran");
		assert_eq!(levels(&mut notes), Vec::<Level>::new());

		s.run(Op::Fetch { prune: false }, &mut notes);
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert_eq!(levels(&mut notes), [Level::Success]);

		repo.git(&["remote", "set-url", "origin", "/nonexistent/origin"]);
		s.auto_fetch(false);
		settle(&mut s, &mut notes, |s| s.running.is_empty());
		assert_eq!(levels(&mut notes), [Level::Error]);
	}

	fn commit(id: &str, subject: &str, author: &str) -> Commit {
		Commit {
			id:         id.to_owned(),
			subject:    subject.to_owned(),
			summary:    String::new(),
			author:     author.to_owned(),
			email:      String::new(),
			time:       0,
			parents:    Vec::new(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		}
	}

	#[test]
	fn graph_search_matches_subject_author_and_id_prefix() {
		let commits = [
			commit("abc123", "Fix the Parser", "Ada"),
			commit("def456", "docs", "Grace Hopper"),
			commit("0abc00", "chore", "Linus"),
		];
		assert_eq!(graph_hits(&commits, "parser"), [0]);
		assert_eq!(graph_hits(&commits, "hopper"), [1]);
		assert_eq!(graph_hits(&commits, "abc"), [0]);
		assert!(graph_hits(&commits, "  ").is_empty());
	}

	#[test]
	fn diff_search_looks_at_both_sides() {
		let line = |no, text: &str| {
			Some(Line { no, text: text.to_owned(), mark: None, marks: Vec::new(), raw: None })
		};
		let doc = DiffDoc {
			request:     DiffRequest {
				path:       "a".into(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			old_label:   String::new(),
			new_label:   String::new(),
			rows:        vec![
				DiffRow { kind: RowKind::Context, old: line(1, "alpha"), new: line(1, "alpha") },
				DiffRow { kind: RowKind::Changed, old: line(2, "Beta"), new: line(2, "gamma") },
				DiffRow { kind: RowKind::Added, old: None, new: line(3, "BETA two") },
			],
			hunks:       Vec::new(),
			binary:      false,
			adds:        1,
			dels:        0,
			patchable:   true,
			assets:      None,
			mode_change: None,
			submodule:   None,
		};
		assert_eq!(diff_hits_with(Some(&doc), "beta", false, false, false), [1, 2]);
		assert_eq!(diff_hits_with(Some(&doc), "Beta", true, false, false), [1]);
		assert_eq!(diff_hits_with(Some(&doc), "BETA", true, true, false), [2]);
		assert_eq!(diff_hits_with(Some(&doc), "^gam", false, false, true), [1]);
		assert!(diff_hits_with(Some(&doc), "", false, false, false).is_empty());
		assert!(diff_hits_with(None, "beta", false, false, false).is_empty());
	}

	/// A diff job asked again after a reconnect streams from the start
	/// under the same ticket: its lines replace those that came, under a
	/// new run, instead of appending to them.
	#[test]
	fn a_diff_streamed_again_starts_its_sides_over() {
		use super::Sides;
		use crate::model::Update;

		let update = |old: &[&str], old_offset, new: &[&str], new_offset| Update {
			old_offset,
			old_lines: old.iter().map(|l| (*l).to_owned()).collect(),
			new_offset,
			new_lines: new.iter().map(|l| (*l).to_owned()).collect(),
			progress: Default::default(),
		};
		let shape = |sides: &Option<Sides>| {
			let s = sides.as_ref().expect("sides");
			(s.key(), s.old.len(), s.new.len())
		};
		let mut sides = None;
		Sides::apply(&mut sides, 7, update(&["a"], 0, &["a", "b"], 0));
		Sides::apply(&mut sides, 7, update(&["c"], 1, &[], 2));
		assert_eq!(shape(&sides), ((7, 0), 2, 2));

		Sides::apply(&mut sides, 7, update(&["a"], 0, &["A"], 0));
		assert_eq!(shape(&sides), ((7, 1), 1, 1), "the lost run's lines are gone");
		assert_eq!(sides.as_ref().and_then(|s| s.new.get(0)), Some("A"));
		Sides::apply(&mut sides, 7, update(&[], 1, &["B"], 1));
		assert_eq!(shape(&sides), ((7, 1), 1, 2), "the new run continues");

		Sides::apply(&mut sides, 8, update(&["x"], 0, &[], 0));
		assert_eq!(shape(&sides), ((8, 0), 1, 0), "a new job starts over");
	}

	#[test]
	fn blob_reads_answer_their_ticket_once_and_canceled_ones_never() {
		use crate::asset::Blob;

		let repo = TempRepo::new("blob", 1);
		let (mut s, mut notes) = open(&repo);
		let canceled = s.read_blob(String::from("HEAD:f0.txt"));
		let read = s.read_blob(String::from("HEAD:f0.txt"));
		let missing = s.read_blob(String::from("HEAD:nope.txt"));
		s.cancel_blob(canceled);
		let version = s.version;
		let start = Instant::now();
		let (mut got, mut gone) = (None, None);
		while got.is_none() || gone.is_none() {
			assert!(start.elapsed() < Duration::from_secs(15), "timed out; notes: {notes:?}");
			s.poll(&mut notes, Quiet::default());
			got = got.or_else(|| s.take_blob(read));
			gone = gone.or_else(|| s.take_blob(missing));
			std::thread::sleep(Duration::from_millis(15));
		}
		assert_eq!(got, Some(Blob::Bytes { bytes: Arc::from(&b"0\n"[..]), lfs: None }));
		assert_eq!(gone, Some(Blob::Missing));
		assert_eq!((s.take_blob(read), s.take_blob(canceled)), (None, None));
		assert_eq!(s.version, version, "blob answers render nothing");
	}

	#[test]
	fn polls_wait_for_the_refresh_answer_then_rest_after_its_cost() {
		let script = Script::default();
		let mut s = script.session();
		let start = Instant::now();
		assert!(s.poll_due(start), "nothing asked yet");

		s.refresh();
		let first = script.0.ticket.get();
		assert!(!s.poll_due(start + Duration::from_secs(600)), "its refresh is unanswered");
		script.answer(&mut s, first - 1, status(Vec::new()));
		let failed = Event::Failed { what: "diff".into(), error: String::from("x") };
		script.answer(&mut s, first + 1, failed);
		assert!(!s.poll_due(start + Duration::from_secs(600)), "an older or unrelated answer");

		s.refresh();
		assert_eq!(script.refreshes(), 2, "an explicit refresh never waits");
		let merged = script.0.ticket.get();
		script.answer(&mut s, first, status(Vec::new()));
		assert!(!s.poll_due(start + Duration::from_secs(600)), "the newer refresh is unanswered");

		// The run answered once with the newest ticket, asked a second ago.
		let asked = Instant::now()
			.checked_sub(Duration::from_secs(1))
			.expect("a second after boot");
		s.refreshing = Some((merged, asked));
		script.answer(&mut s, merged, status(Vec::new()));
		let rest = s.rest_until.expect("answered");
		assert!(rest >= asked + Duration::from_secs(1) * (1 + super::POLL_REST));
		let before = rest
			.checked_sub(Duration::from_millis(1))
			.expect("after asking");
		assert!(!s.poll_due(before), "still resting");
		assert!(s.poll_due(rest));

		// The worker's own refresh (ticket 0) leaves ours waiting; a newer
		// refresh's answer clears it, a failed one too.
		s.refresh();
		let ours = script.0.ticket.get();
		script.answer(&mut s, 0, status(Vec::new()));
		assert!(s.refreshing.is_some(), "ours is still queued");
		let failed = Event::Failed { what: "status".into(), error: String::from("x") };
		script.answer(&mut s, ours + 3, failed);
		assert!(s.refreshing.is_none());
	}

	#[test]
	fn a_preview_keeps_a_pending_diff_but_never_supersedes_live_status() {
		let script = Script::default();
		let mut s = script.session();
		s.open_file(
			DiffRequest {
				path:       String::from("a"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		let preview =
			|| Event::Snapshot(Box::new(Snapshot { provisional: true, ..Snapshot::default() }));
		script.answer(&mut s, 1, preview());
		assert!(s.has_snapshot() && s.open.is_some());
		assert!(s.run_observed(Op::StageAll).is_err());
		assert_eq!(s.status_read().count, 0);

		let working = Working { files: vec![edited("a", 10)] };
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { working, ..Snapshot::default() })),
		);
		script.answer(&mut s, 1, preview());
		assert!(s.ready && s.open.is_some());
		assert_eq!(s.snap.working.files[0].path, "a");
		assert_eq!(s.status_read().count, 1);
	}

	#[test]
	fn an_open_diff_reloads_only_when_its_own_entry_changes() {
		let script = Script::default();
		let mut s = script.session();
		let working = Working { files: vec![edited("a", 10), edited("b", 20)] };
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { working, ..Snapshot::default() })),
		);
		let request = DiffRequest {
			path:       String::from("a"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(request, OpenMode::Diff);
		assert_eq!(script.diffs().len(), 1);

		script.answer(&mut s, 1, status(vec![edited("a", 10), edited("b", 21)]));
		assert_eq!(script.diffs().len(), 1, "only another file changed");

		script.answer(&mut s, 1, status(vec![edited("a", 11), edited("b", 21)]));
		assert_eq!(script.diffs().len(), 2, "its content changed");

		let staged = WorkingFile {
			staged: Some(Change::Modified),
			unstaged: None,
			staged_stamp: 5,
			..edited("a", 0)
		};
		script.answer(&mut s, 1, status(vec![staged, edited("b", 21)]));
		let diffs = script.diffs();
		assert_eq!(diffs.len(), 3, "its side emptied");
		assert_eq!(diffs[2].scope, Scope::Staged);
		assert_eq!(s.open.as_ref().map(|o| &o.request.scope), Some(&Scope::Staged));

		script.answer(&mut s, 1, status(vec![edited("b", 21)]));
		assert!(s.open.is_none(), "its file left the status");
		assert_eq!(script.diffs().len(), 3);
	}

	#[test]
	fn step_history_clamps_at_bounds_and_load_blame_tracks_rev() {
		let script = Script::default();
		let mut s = script.session();
		let req = DiffRequest {
			path:       String::from("a.rs"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(req, OpenMode::History);
		// Empty / unloaded history does not move.
		assert!(!s.step_history(1));
		assert!(!s.step_history(-1));

		let mk = |id: &str| Commit {
			id:         id.to_owned(),
			subject:    id.to_owned(),
			summary:    String::new(),
			author:     String::from("A"),
			email:      String::from("a@x"),
			time:       1,
			parents:    Vec::new(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		};
		let ticket = s.tickets.history;
		script.answer(&mut s, ticket, Event::FileHistory {
			path:     String::from("a.rs"),
			commits:  vec![mk("c1"), mk("c2"), mk("c3")],
			changes:  vec![Some(Change::Modified), Some(Change::Renamed), Some(Change::Added)],
			paths:    Vec::new(),
			has_more: false,
		});
		assert_eq!(s.open.as_ref().and_then(|o| o.picked.as_deref()), Some("c1"));
		// Clamped at top.
		assert!(!s.step_history(-1));
		// Step down through c2 -> c3, then clamped at bottom.
		assert!(s.step_history(1));
		assert_eq!(s.open.as_ref().and_then(|o| o.picked.as_deref()), Some("c2"));
		assert!(s.step_history(1));
		assert_eq!(s.open.as_ref().and_then(|o| o.picked.as_deref()), Some("c3"));
		assert!(!s.step_history(1));
		// Step back up.
		assert!(s.step_history(-1));
		assert_eq!(s.open.as_ref().and_then(|o| o.picked.as_deref()), Some("c2"));

		// Request blame at c2; duplicate call is a no-op until rev changes.
		s.load_blame();
		let blame_ticket = s.tickets.blame;
		assert_eq!(
			s.open.as_ref().and_then(|o| o.blame_requested.clone()),
			Some(crate::model::Rev::Commit(String::from("c2")))
		);
		s.load_blame();
		assert_eq!(s.tickets.blame, blame_ticket);

		// Picking another commit resets blame_requested so blame reloads at c1.
		assert!(s.step_history(-1));
		assert!(
			s.open
				.as_ref()
				.and_then(|o| o.blame_requested.as_ref())
				.is_none()
		);
		s.load_blame();
		assert_ne!(s.tickets.blame, blame_ticket);
	}

	fn test_commit(id: &str, parents: &[&str]) -> Commit {
		Commit {
			id:         id.to_owned(),
			subject:    id.to_owned(),
			summary:    String::new(),
			author:     String::from("Ann"),
			email:      String::from("ann@example.com"),
			time:       0,
			parents:    parents.iter().map(|p| (*p).to_owned()).collect(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		}
	}

	#[test]
	fn deferred_step_defers_detail_job_until_flushed() {
		let script = Script::default();
		let mut s = script.session();
		let commits =
			vec![test_commit("c2", &["c1"]), test_commit("c1", &["c0"]), test_commit("c0", &[])];
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { commits, ..Snapshot::default() })),
		);
		let detail_jobs = || {
			script
				.0
				.jobs
				.borrow()
				.iter()
				.filter(|j| matches!(j, Job::Detail { .. }))
				.count()
		};

		s.step_deferred(1);
		s.step_deferred(1);
		assert_eq!(s.sel.commit(), Some("c1"));
		assert!(s.detail_deferred());
		assert_eq!(detail_jobs(), 0, "rapid repeats do not submit detail jobs");

		s.flush_selection_detail();
		assert!(!s.detail_deferred());
		assert_eq!(detail_jobs(), 1, "flushing requests detail for the final selection");
	}

	#[test]
	fn topological_and_quick_navigation_jump_correctly() {
		use crate::model::{Branch, Head, Stash};

		let script = Script::default();
		let mut s = script.session();
		let commits = vec![
			test_commit("stash0", &["head"]),
			test_commit("merge", &["head", "side"]),
			test_commit("side", &["base"]),
			test_commit("head", &["base"]),
			test_commit("upstream", &["base"]),
			test_commit("base", &[]),
		];
		let snap = Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(String::from("head")) },
			branches: vec![
				Branch {
					name:     String::from("main"),
					remote:   None,
					target:   String::from("head"),
					upstream: Some(String::from("origin/main")),
					ahead:    1,
					behind:   1,
					gone:     false,
					current:  true,
				},
				Branch {
					name:     String::from("origin/main"),
					remote:   Some(String::from("origin")),
					target:   String::from("upstream"),
					upstream: None,
					ahead:    0,
					behind:   0,
					gone:     false,
					current:  false,
				},
			],
			stashes: vec![Stash {
				index:   0,
				message: String::from("WIP"),
				target:  String::from("stash0"),
				base:    String::from("head"),
				time:    0,
			}],
			commits,
			..Snapshot::default()
		};
		script.answer(&mut s, 1, Event::Snapshot(Box::new(snap)));

		s.jump_head();
		assert_eq!(s.sel.commit(), Some("head"));

		// First non-stash child of `head` is `merge` (skipping `stash0`).
		s.step_first_child();
		assert_eq!(s.sel.commit(), Some("merge"));

		// First parent of `merge` is `head` (parents[0]), not `side`
		// (parents[1]).
		s.step_first_parent();
		assert_eq!(s.sel.commit(), Some("head"));

		s.jump_head_upstream();
		assert_eq!(s.sel.commit(), Some("upstream"));

		s.jump_first_commit();
		assert_eq!(s.sel.commit(), Some("stash0"));

		s.jump_last_commit();
		assert_eq!(s.sel.commit(), Some("base"));
	}

	#[test]
	fn close_layer_unwinds_history_then_diff_then_returns_false() {
		let script = Script::default();
		let mut s = script.session();
		let req = DiffRequest {
			path:       String::from("a.rs"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		s.open_file(req, OpenMode::Diff);
		s.set_mode(OpenMode::History);
		assert_eq!(s.open.as_ref().map(|o| o.mode), Some(OpenMode::History));

		assert!(s.close_layer(), "tier 1 closes history back to diff");
		assert_eq!(s.open.as_ref().map(|o| o.mode), Some(OpenMode::Diff));

		assert!(s.close_layer(), "tier 2 closes diff back to graph");
		assert!(s.open.is_none());

		assert!(!s.close_layer(), "tier 3 falls through to pane close");
	}

	#[test]
	fn undo_guard_blocks_undo_and_redo_during_rebase_or_before_ready() {
		use crate::model::{Operation, OperationKind, Record, ResetMode};

		let script = Script::default();
		let mut s = script.session();
		let rec = Record::Head {
			before: String::from("1111111111111111111111111111111111111111"),
			after:  String::from("2222222222222222222222222222222222222222"),
			mode:   ResetMode::Soft,
			label:  String::from("commit"),
		};
		s.undo.push(rec.clone());
		s.redo.push(rec);

		// Not ready yet: blocked.
		assert!(!s.can_undo());
		assert!(!s.can_redo());
		s.undo(&mut Notes::default());
		assert_eq!(s.undo.len(), 1, "undo entry stays untouched while blocked");

		// Ready, but rebase operation in progress: blocked.
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot {
				operation: Some(Operation {
					kind:      OperationKind::Rebase,
					conflicts: Vec::new(),
					incoming:  None,
				}),
				..Snapshot::default()
			})),
		);
		assert!(!s.can_undo());
		assert!(!s.can_redo());
		assert!(s.undo_guard().rebase_in_progress());
		s.redo(&mut Notes::default());
		assert_eq!(s.redo.len(), 1, "redo entry stays untouched during rebase");

		// Rebase cleared: allowed.
		script.answer(&mut s, 1, status(Vec::new()));
		assert!(s.can_undo());
		assert!(s.can_redo());
		stencil_i18n::with_locale(stencil_i18n::Locale::EN, || {
			assert_eq!(s.undo_preview().as_deref(), Some("Undo commit (1111111)"));
			assert_eq!(s.redo_preview().as_deref(), Some("Redo commit (2222222)"));
		});
	}

	#[test]
	fn file_content_cache_evicts_least_recently_used_past_100() {
		let mut cache = FileContentCache::default();
		let make_doc = |i: usize| {
			Rc::new(FileDoc {
				path:   format!("f{i}.rs"),
				rev:    Rev::Commit("abc1234".into()),
				text:   stencil_textbuf::Rope::from(format!("line {i}\n").as_str()),
				stored: stencil_textbuf::encoding::Meta::default(),
				lossy:  false,
				binary: false,
				size:   8,
				bases:  crate::model::FileBases::default(),
			})
		};
		let key = |i: usize| FileCacheKey {
			path:     format!("f{i}.rs"),
			scope:    Scope::Commit("abc1234".into()),
			encoding: Encoding::Utf8,
		};
		for i in 0..FILE_CONTENT_CACHE_SIZE {
			cache.insert(key(i), make_doc(i));
		}
		assert_eq!(cache.len(), FILE_CONTENT_CACHE_SIZE);
		// Touch f0 so f1 becomes the least recently used entry.
		assert!(cache.get(&key(0)).is_some());
		cache.insert(key(FILE_CONTENT_CACHE_SIZE), make_doc(FILE_CONTENT_CACHE_SIZE));
		assert_eq!(cache.len(), FILE_CONTENT_CACHE_SIZE);
		assert!(cache.get(&key(0)).is_some(), "recently read entry stays cached");
		assert!(cache.get(&key(1)).is_none(), "least recently used entry was evicted");
		assert!(cache.get(&key(FILE_CONTENT_CACHE_SIZE)).is_some());

		// Working-tree invalidation keeps immutable commit entries.
		let wip_key = FileCacheKey {
			path:     "wip.rs".into(),
			scope:    Scope::Unstaged,
			encoding: Encoding::Utf8,
		};
		cache.insert(wip_key.clone(), make_doc(999));
		cache.invalidate_working();
		assert!(cache.get(&wip_key).is_none());
		assert!(cache.get(&key(0)).is_some());
	}

	#[test]
	fn stale_file_event_after_cache_hit_is_ignored_and_does_not_poison_cache() {
		let script = Script::default();
		let mut s = script.session();
		let scope = Scope::Commit(String::from("abc1234"));
		let req = |path: &str| DiffRequest {
			path:       path.to_owned(),
			old_path:   None,
			scope:      scope.clone(),
			whitespace: Default::default(),
		};
		let file_doc = |path: &str, body: &str| FileDoc {
			path:   path.to_owned(),
			rev:    Rev::Commit(String::from("abc1234")),
			text:   stencil_textbuf::Rope::from(body),
			stored: stencil_textbuf::encoding::Meta::default(),
			lossy:  false,
			binary: false,
			size:   body.len() as u64,
			bases:  crate::model::FileBases::default(),
		};

		// Populate cache with a.rs.
		s.open_file(req("a.rs"), OpenMode::File);
		let ticket_a = script.0.ticket.get();
		script.answer(&mut s, ticket_a, Event::File(Box::new(file_doc("a.rs", "alpha\n"))));
		assert_eq!(
			s.open
				.as_ref()
				.and_then(|o| o.file.as_ref())
				.map(|f| f.path.as_str()),
			Some("a.rs")
		);

		// Open b.rs (cache miss -> Job::File ticket_b is in-flight).
		s.open_file(req("b.rs"), OpenMode::File);
		let ticket_b = script.0.ticket.get();
		assert!(ticket_b > ticket_a);

		// Immediately switch back to cached a.rs -> cache hit must invalidate
		// ticket_b.
		s.open_file(req("a.rs"), OpenMode::File);
		assert_eq!(
			s.open
				.as_ref()
				.and_then(|o| o.file.as_ref())
				.map(|f| f.path.as_str()),
			Some("a.rs")
		);

		// Late Event::File for b.rs arrives under ticket_b.
		script.answer(&mut s, ticket_b, Event::File(Box::new(file_doc("b.rs", "beta\n"))));

		// Open file stays a.rs and cache for a.rs is not poisoned with b.rs.
		let shown = s
			.open
			.as_ref()
			.and_then(|o| o.file.as_ref())
			.expect("a.rs stays shown");
		assert_eq!(shown.path, "a.rs");
		assert_eq!(shown.text.to_string(), "alpha\n");

		let key_a = FileCacheKey {
			path:     String::from("a.rs"),
			scope:    scope.clone(),
			encoding: Encoding::Utf8,
		};
		let key_b = FileCacheKey { path: String::from("b.rs"), scope, encoding: Encoding::Utf8 };
		let cached_a = s.file_cache.get(&key_a).expect("a.rs still cached");
		assert_eq!(cached_a.path, "a.rs");
		assert_eq!(cached_a.text.to_string(), "alpha\n");
		assert!(s.file_cache.get(&key_b).is_none(), "stale b.rs event was ignored");
	}

	#[test]
	fn untrusted_read_auth_prompt_and_maintenance_pending_track_session_state() {
		let script = Script::default();
		let mut s = script.session();
		let mut notes = Notes::default();
		script.answer(&mut s, 1, Event::Snapshot(Box::default()));
		assert!(s.ready);
		assert!(s.untrusted.is_none());

		// Dubious ownership failure records structured untrusted state; a fresh
		// snapshot clears it.
		script.answer(&mut s, 2, Event::Failed {
			what:  "snapshot".into(),
			error: String::from(
				"fatal: detected dubious ownership in repository at '/srv/other/repo'",
			),
		});
		assert_eq!(
			s.untrusted.as_ref().map(|u| u.path.as_path()),
			Some(Path::new("/srv/other/repo"))
		);
		script.answer(&mut s, 3, Event::Snapshot(Box::default()));
		assert!(s.untrusted.is_none());

		// Background auto-fetch auth failures do not hijack focus with a modal
		// prompt.
		s.auto_fetch(false);
		let bg_ticket = s.running.last().expect("auto_fetch op").ticket;
		script.0.events.borrow_mut().push((bg_ticket, Event::Done {
			op:     Op::Fetch { prune: false },
			result: Err(String::from(
				"fatal: Authentication failed for 'https://github.com/org/repo.git/'",
			)),
		}));
		s.poll(&mut notes, Quiet::default());
		assert!(s.take_auth_prompt().is_none(), "auto-fetch must not queue modal auth prompt");
		assert!(!notes.take_fresh().is_empty(), "auto-fetch auth failure still surfaces note");

		// Auth failure queues a structured prompt and run_with_auth submits
		// Job::OpWithAuth.
		s.run(Op::Fetch { prune: false }, &mut notes);
		let ticket = s.running.last().expect("running op").ticket;
		script.0.events.borrow_mut().push((ticket, Event::Done {
			op:     Op::Fetch { prune: false },
			result: Err(String::from(
				"fatal: Authentication failed for 'https://github.com/org/repo.git/'",
			)),
		}));
		s.poll(&mut notes, Quiet::default());
		let prompt = s.take_auth_prompt().expect("auth prompt queued");
		assert_eq!(prompt.op, Op::Fetch { prune: false });
		assert_eq!(prompt.kind, crate::ops::AuthPromptKind::Credentials {
			host:          Some(String::from("https://github.com/org/repo.git/")),
			password_only: false,
		});
		assert!(notes.take_fresh().is_empty(), "auth prompt suppresses redundant error toast");

		s.run_with_auth(
			prompt.op,
			crate::ops::AuthInput {
				kind:     prompt.kind,
				username: String::from("user"),
				secret:   String::from("token"),
			},
			&mut notes,
		);
		assert!(matches!(script.0.jobs.borrow().last(), Some(Job::OpWithAuth { .. })));

		// Maintenance tracks PendingKind::Maintenance while in flight.
		assert!(!s.maintenance_pending());
		s.run(Op::Maintenance, &mut notes);
		assert!(s.maintenance_pending());
		let m_ticket = s.running.last().expect("maintenance op").ticket;
		script.answer(&mut s, m_ticket, Event::Done {
			op:     Op::Maintenance,
			result: Ok(crate::ops::Outcome {
				message:   String::from("Repository maintenance complete"),
				record:    None,
				commit:    None,
				unchanged: false,
			}),
		});
		assert!(!s.maintenance_pending());
	}

	#[test]
	fn ref_visibility_enforces_solo_over_hide_and_never_hides_checked_out_head() {
		use crate::model::Branch;

		let branch = |name: &str, remote: Option<&str>, current: bool| Branch {
			name: name.to_owned(),
			remote: remote.map(str::to_owned),
			target: String::from("a"),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone: false,
			current,
		};
		let main = branch("main", None, true);
		let feat = branch("feat", None, false);
		let origin_feat = branch("origin/feat", Some("origin"), false);

		let mut vis = RefVisibility {
			exclude_heads: true,
			exclude_remotes: true,
			exclude_refs: vec![String::from("refs/heads/main")],
			..RefVisibility::default()
		};
		// Checked-out `main` is never hidden by type or explicit exclusion.
		assert!(vis.is_branch_visible(&main, None));
		assert!(!vis.is_branch_visible(&feat, None));
		assert!(!vis.is_branch_visible(&origin_feat, None));

		// Soloing `feat` overrides hiding for `feat` and hides non-soloed `main`.
		vis.toggle_solo_ref("refs/heads/feat");
		assert!(vis.is_soloing());
		assert!(vis.is_branch_visible(&feat, None));
		assert!(!vis.is_branch_visible(&main, None));
		assert!(!vis.is_branch_visible(&origin_feat, None));

		// Clearing solo preserves underlying hide filters and pinned branch.
		vis.toggle_pin("refs/heads/main");
		vis.exclude_tags = true;
		vis.toggle_hide_remote("origin");
		vis.clear_solo();
		assert!(!vis.is_soloing());
		assert!(vis.is_filtered(), "hide filters remain active after clear_solo");
		assert!(vis.exclude_heads);
		assert!(vis.exclude_remotes);
		assert!(vis.exclude_tags);
		assert!(vis.exclude_refs.iter().any(|r| r == "refs/heads/main"));
		assert!(vis.exclude_remotes_by_name.iter().any(|r| r == "origin"));
		assert!(!vis.is_branch_visible(&feat, None));
		assert!(vis.is_branch_visible(&main, None));
		assert_eq!(vis.pinned_branch.as_deref(), Some("refs/heads/main"));

		// Resetting filters clears hiding while preserving the pinned branch.
		vis.reset_filters();
		assert!(!vis.is_filtered());
		assert_eq!(vis.pinned_branch.as_deref(), Some("refs/heads/main"));
		assert_eq!(vis.pinned_display_name(), Some("main"));
	}

	#[test]
	fn set_visibility_submits_job_and_jump_pinned_selects_branch_tip() {
		use crate::model::{Branch, Head};

		let script = Script::default();
		let mut s = script.session();
		let snap = Snapshot {
			head: Head::Branch { name: String::from("feat"), oid: Some(String::from("b")) },
			branches: vec![
				Branch {
					name:     String::from("main"),
					remote:   None,
					target:   String::from("a"),
					upstream: None,
					ahead:    0,
					behind:   0,
					gone:     false,
					current:  false,
				},
				Branch {
					name:     String::from("feat"),
					remote:   None,
					target:   String::from("b"),
					upstream: None,
					ahead:    0,
					behind:   0,
					gone:     false,
					current:  true,
				},
			],
			commits: vec![commit("b", "feat", "Ada"), commit("a", "main", "Ada")],
			..Snapshot::default()
		};
		script.answer(&mut s, 1, Event::Snapshot(Box::new(snap)));

		let vis = RefVisibility {
			pinned_branch: Some(String::from("refs/heads/main")),
			..RefVisibility::default()
		};
		s.set_visibility(vis.clone());
		assert_eq!(s.visibility, vis);
		assert_eq!(s.pinned_oid(), Some("a"));
		assert!(s.jump_pinned());
		assert_eq!(s.sel.commit(), Some("a"));
		assert_eq!(s.reveal, Some(1));
		// The worker lays the graph out again, by the pin as by a filter.
		let filtered = RefVisibility { exclude_tags: true, ..vis.clone() };
		assert!(
			script
				.0
				.jobs
				.borrow()
				.iter()
				.any(|job| matches!(job, Job::SetVisibility(v) if **v == vis))
		);
		s.set_visibility(filtered.clone());
		assert!(
			script
				.0
				.jobs
				.borrow()
				.iter()
				.any(|job| matches!(job, Job::SetVisibility(v) if **v == filtered))
		);
	}

	#[test]
	fn commit_stats_failures_do_not_retry_until_snapshot_or_reload() {
		let script = Script::default();
		let mut s = script.session();
		let stats_jobs = |script: &Script| -> usize {
			script
				.0
				.jobs
				.borrow()
				.iter()
				.filter(|j| matches!(j, Job::CommitStats { .. }))
				.count()
		};
		let oid_a = String::from("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
		let oid_b = String::from("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

		s.request_commit_stats(vec![oid_a.clone()]);
		assert!(s.stats_loading);
		assert_eq!(stats_jobs(&script), 1);
		let ticket = script.0.ticket.get();
		script.answer(&mut s, ticket, Event::Failed {
			what:  "commit stats".into(),
			error: String::from("git failed"),
		});
		assert!(!s.stats_loading);
		assert!(!s.needs_commit_stats(&oid_a));
		assert!(s.needs_commit_stats(&oid_b));
		// Re-requesting the failed OID does not loop.
		s.request_commit_stats(vec![oid_a.clone()]);
		assert!(!s.stats_loading);
		assert_eq!(stats_jobs(&script), 1);

		// A new snapshot clears per-OID failures.
		s.set_snapshot(Rc::new(Snapshot::default()));
		assert!(s.needs_commit_stats(&oid_a));
		s.request_commit_stats(vec![oid_a.clone()]);
		assert_eq!(stats_jobs(&script), 2);
		let ticket = script.0.ticket.get();
		script.answer(&mut s, ticket, Event::Failed {
			what:  "commit stats".into(),
			error: String::from("unsupported"),
		});
		assert!(!s.stats_loading);
		assert!(!s.needs_commit_stats(&oid_a));
		assert!(!s.needs_commit_stats(&oid_b));
		s.request_commit_stats(vec![oid_b.clone()]);
		assert_eq!(stats_jobs(&script), 2);

		// Reload clears unsupported state so upgraded daemons can serve stats.
		s.reload();
		assert!(s.needs_commit_stats(&oid_b));
		s.request_commit_stats(vec![oid_b]);
		assert_eq!(stats_jobs(&script), 3);
	}

	#[test]
	fn filter_and_search_mode_changes_preserve_selection_reveal() {
		let script = Script::default();
		let mut s = script.session();
		let mut c0 = commit("a", "first", "Ada");
		c0.email = String::from("ada@example.com");
		let mut c1 = commit("b", "second match", "Bob");
		c1.email = String::from("bob@example.com");
		let mut c2 = commit("c", "third", "Ada");
		c2.email = String::from("ada@example.com");
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { commits: vec![c0, c1, c2], ..Snapshot::default() })),
		);
		s.select_commit("c", false, false);
		s.reveal = None;

		s.open_search();
		s.set_search("match");
		assert_eq!(s.reveal.take(), Some(1));

		s.select_commit("c", false, false);
		s.reveal = None;
		s.toggle_search_mode();
		assert_eq!(s.reveal.take(), Some(1), "entering Filter mode reveals current hit");

		s.toggle_search_mode();
		assert_eq!(s.reveal.take(), Some(1), "leaving Filter mode reveals selected commit");

		s.set_search_mode(SearchMode::Filter);
		assert_eq!(s.reveal.take(), Some(1));
		s.close_search();
		assert_eq!(s.reveal.take(), Some(1), "closing search reveals selected commit");

		s.select_commit("c", false, false);
		s.reveal = None;
		s.toggle_author_filter("ada@example.com");
		assert_eq!(s.reveal.take(), Some(2));
		s.clear_author_filter();
		assert_eq!(s.reveal.take(), Some(2), "clearing author filter reveals selected commit");
	}

	#[test]
	fn request_commit_stats_chunks_large_batches() {
		let script = Script::default();
		let mut s = script.session();
		let ids: Vec<String> = (0..70).map(|i| format!("{i:040x}")).collect();
		s.request_commit_stats(ids);
		let sizes: Vec<usize> = script
			.0
			.jobs
			.borrow()
			.iter()
			.filter_map(|job| match job {
				Job::CommitStats { ids } => Some(ids.len()),
				_ => None,
			})
			.collect();
		assert_eq!(sizes, vec![32, 32, 6]);
	}

	#[test]
	fn commit_stats_cache_mutates_in_place_and_evicts_oldest_beyond_limit() {
		use super::{COMMIT_STATS_CACHE_LIMIT, CommitStat, Oid};
		let script = Script::default();
		let mut s = script.session();
		// Hold an extra Rc clone like the graph view's RowSource does.
		let shared = Rc::clone(&s.commit_stats);
		let oid0 = format!("{:040x}", 0usize);
		let oid_last = format!("{COMMIT_STATS_CACHE_LIMIT:040x}");
		let entries: Vec<(Oid, CommitStat)> = (0..=COMMIT_STATS_CACHE_LIMIT)
			.map(|i| {
				(format!("{i:040x}"), CommitStat {
					files:     1,
					additions: u32::try_from(i).unwrap_or(u32::MAX),
					deletions: 0,
				})
			})
			.collect();
		script.answer(&mut s, 1, Event::CommitStats(entries));

		// In-place mutation: view's Rc points to the exact same allocation.
		assert!(Rc::ptr_eq(&shared, &s.commit_stats));
		let cache = shared.borrow();
		assert_eq!(cache.len(), COMMIT_STATS_CACHE_LIMIT);
		assert!(!cache.contains_key(&oid0), "oldest entry evicted once cap reached");
		assert_eq!(
			cache.get(&oid_last),
			Some(CommitStat {
				files:     1,
				additions: u32::try_from(COMMIT_STATS_CACHE_LIMIT).unwrap_or(u32::MAX),
				deletions: 0,
			})
		);
	}

	#[test]
	fn push_rejected_queues_recovery_prompt_for_non_fast_forward() {
		let script = Script::default();
		let mut s = script.session();
		let mut notes = Notes::default();
		script.answer(&mut s, 1, Event::Snapshot(Box::default()));
		s.run(Op::Push { force: false }, &mut notes);
		let ticket = script.0.ticket.get();
		script.0.events.borrow_mut().push((ticket, Event::Done {
			op:     Op::Push { force: false },
			result: Err(String::from(
				"! [rejected] main -> main (non-fast-forward)\nerror: failed to push some refs",
			)),
		}));
		s.poll(&mut notes, Quiet::default());
		let rejected = s.take_push_rejected().expect("push rejection queued");
		assert_eq!(rejected.op, Op::Push { force: false });
		assert!(rejected.detail.contains("non-fast-forward"));
		assert!(s.take_push_rejected().is_none());
		assert!(notes.take_fresh().is_empty(), "recovery prompt suppresses duplicate error toast");

		// Op::PushBranch targeting a non-HEAD branch or non-upstream remote does
		// NOT queue PushRejected (so Pull & Retry cannot pull the wrong branch),
		// falling through to a normal error toast instead.
		let other_branch = Op::PushBranch {
			local:         String::from("feature"),
			remote:        String::from("upstream"),
			remote_branch: String::from("feature"),
		};
		s.run(other_branch.clone(), &mut notes);
		let ticket = script.0.ticket.get();
		script.0.events.borrow_mut().push((ticket, Event::Done {
			op:     other_branch,
			result: Err(String::from(
				"! [rejected] feature -> feature (non-fast-forward)\nerror: failed to push some refs",
			)),
		}));
		s.poll(&mut notes, Quiet::default());
		assert!(s.take_push_rejected().is_none(), "non-HEAD PushBranch must not queue HEAD recovery");
		assert!(!notes.take_fresh().is_empty(), "non-HEAD PushBranch failure reports normal toast");

		// Op::PushBranch targeting HEAD's own configured upstream queues
		// PushRejected so drag-and-drop branch pushes offer Pull & Retry / Force
		// Push.
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot {
				head: crate::model::Head::Branch {
					name: String::from("feature"),
					oid:  Some(String::from("1111111")),
				},
				branches: vec![crate::model::Branch {
					name:     String::from("feature"),
					remote:   None,
					target:   String::from("1111111"),
					upstream: Some(String::from("upstream/feature")),
					ahead:    1,
					behind:   1,
					gone:     false,
					current:  true,
				}],
				..Snapshot::default()
			})),
		);
		let push_branch = Op::PushBranch {
			local:         String::from("feature"),
			remote:        String::from("upstream"),
			remote_branch: String::from("feature"),
		};
		s.run(push_branch.clone(), &mut notes);
		let ticket = script.0.ticket.get();
		script.0.events.borrow_mut().push((ticket, Event::Done {
			op:     push_branch.clone(),
			result: Err(String::from(
				"! [rejected] feature -> feature (non-fast-forward)\nerror: failed to push some refs",
			)),
		}));
		s.poll(&mut notes, Quiet::default());
		let rejected_branch = s
			.take_push_rejected()
			.expect("PushBranch non-FF error on HEAD upstream queues recovery prompt");
		assert_eq!(rejected_branch.op, push_branch);
		assert!(rejected_branch.detail.contains("non-fast-forward"));
		assert!(notes.take_fresh().is_empty(), "PushBranch recovery suppresses duplicate toast");

		// Force push errors never re-queue PushRejected.
		s.run(Op::Push { force: true }, &mut notes);
		let ticket = script.0.ticket.get();
		script.0.events.borrow_mut().push((ticket, Event::Done {
			op:     Op::Push { force: true },
			result: Err(String::from(
				"! [rejected] main -> main (stale info)\nerror: failed to push some refs",
			)),
		}));
		s.poll(&mut notes, Quiet::default());
		assert!(s.take_push_rejected().is_none());
		assert!(!notes.take_fresh().is_empty(), "forced push failure reports normal toast");
	}

	#[test]
	fn async_signature_verification_caches_and_updates_open_detail() {
		use crate::model::SignatureStatus;

		let script = Script::default();
		let mut s = script.session();
		let mut notes = Notes::default();
		let commits = vec![test_commit("aaa", &["bbb"]), test_commit("bbb", &[])];
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { commits, ..Snapshot::default() })),
		);

		let make_detail = |id: &str| crate::model::CommitDetail {
			id:              id.to_owned(),
			subject:         format!("commit {id}"),
			body:            String::new(),
			author:          String::from("Ada"),
			email:           String::from("ada@example.com"),
			time:            0,
			committer:       String::from("Ada"),
			committer_email: String::from("ada@example.com"),
			commit_time:     0,
			parents:         Vec::new(),
			files:           Vec::new(),
			tree:            None,
			conflicts:       Vec::new(),
			signature:       None,
			co_authors:      Vec::new(),
		};

		// Selecting commit `aaa` submits Detail; delivering Detail dispatches
		// VerifySignature off the critical path.
		s.select_commit("aaa", false, false);
		let detail_ticket = script.0.ticket.get();
		script.answer(&mut s, detail_ticket, Event::Detail(Box::new(make_detail("aaa"))));
		assert_eq!(
			script.0.jobs.borrow().last(),
			Some(&Job::VerifySignature { id: String::from("aaa") })
		);
		let sig_ticket = script.0.ticket.get();
		let sig = crate::model::Signature {
			status:      SignatureStatus::Good,
			signer:      String::from("Ada Lovelace"),
			key_id:      String::from("ABCDEF0123456789"),
			fingerprint: String::from("0123456789ABCDEF0123456789ABCDEF01234567"),
		};
		let version_before = s.version;
		script
			.0
			.events
			.borrow_mut()
			.push((sig_ticket, Event::Signature {
				id:        String::from("aaa"),
				signature: Some(sig.clone()),
			}));
		s.poll(&mut notes, Quiet::default());
		assert_eq!(s.detail.as_ref().and_then(|d| d.signature.as_ref()), Some(&sig));
		assert!(s.version > version_before, "verified signature updates open detail version");

		// Unsigned commit `bbb`: Event::Signature(None) caches None without
		// bumping version unnecessarily.
		s.select_commit("bbb", false, false);
		let b_detail_ticket = script.0.ticket.get();
		script.answer(&mut s, b_detail_ticket, Event::Detail(Box::new(make_detail("bbb"))));
		let b_sig_ticket = script.0.ticket.get();
		let v_unsigned = s.version;
		script
			.0
			.events
			.borrow_mut()
			.push((b_sig_ticket, Event::Signature {
				id:        String::from("bbb"),
				signature: None,
			}));
		s.poll(&mut notes, Quiet::default());
		assert_eq!(s.version, v_unsigned, "unsigned signature result skips redundant repaint");

		// Revisiting `aaa` hits both detail_cache and signatures cache with
		// zero new Detail or VerifySignature jobs.
		let jobs_before = script.0.jobs.borrow().len();
		s.select_commit("aaa", false, false);
		assert_eq!(script.0.jobs.borrow().len(), jobs_before);
		assert_eq!(s.detail.as_ref().and_then(|d| d.signature.as_ref()), Some(&sig));
	}

	#[test]
	fn snapshot_head_change_clears_worktree_and_index_blame_but_keeps_commit_blame() {
		let script = Script::default();
		let mut s = script.session();
		let h1 =
			crate::model::Head::Branch { name: String::from("main"), oid: Some("a".repeat(40)) };
		let h2 =
			crate::model::Head::Branch { name: String::from("main"), oid: Some("b".repeat(40)) };
		let working = Working {
			files: vec![WorkingFile {
				staged: Some(Change::Modified),
				staged_stamp: 7,
				..edited("a.rs", 10)
			}],
		};
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { head: h1.clone(), working, ..Snapshot::default() })),
		);

		let sample_blame = || {
			Box::new(crate::blame::BlameFile {
				commits:     vec![crate::blame::BlameCommit {
					sha:         "a".repeat(40),
					author:      String::from("Ada"),
					author_mail: String::from("ada@x"),
					author_time: 100,
					summary:     String::from("init"),
					uncommitted: false,
				}],
				lines:       vec![crate::blame::BlameLine {
					commit_idx: 0,
					orig_line:  1,
					final_line: 1,
				}],
				time_bounds: Some((100, 100)),
			})
		};

		// Worktree blame stays painted (stale) when the working tree reloads
		// (`keep == true`) or HEAD moves in a non-provisional snapshot, while
		// `blame_requested` and `tickets.blame` clear so `load_blame()`
		// re-requests.
		s.open_file(
			DiffRequest {
				path:       String::from("a.rs"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		s.load_blame();
		let t_wt = s.tickets.blame;
		assert!(s.blame_in_flight());
		script.answer(&mut s, t_wt, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Worktree,
			blame: sample_blame(),
		});
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_some());
		assert!(!s.blame_in_flight());

		// Working-tree status change triggers `load_open(..., keep = true)`:
		// keep stale blame painted, clear `blame_requested` and ticket.
		let working_edited = Working {
			files: vec![WorkingFile {
				staged: Some(Change::Modified),
				staged_stamp: 7,
				..edited("a.rs", 11)
			}],
		};
		script.answer(&mut s, 2, Event::Status {
			working:         working_edited.clone(),
			operation:       None,
			commit_template: None,
		});
		let open = s.open.as_ref().unwrap();
		assert!(open.blame_for_rev().is_some());
		assert!(open.blame_requested.is_none());
		assert_eq!(s.tickets.blame, 0);
		s.load_blame();
		let t_wt_reload = s.tickets.blame;
		assert_ne!(t_wt_reload, 0);
		assert_ne!(t_wt_reload, t_wt);
		script.answer(&mut s, t_wt_reload, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Worktree,
			blame: sample_blame(),
		});
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_some());

		// A provisional snapshot must not invalidate blame_requested.
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot {
				head: h2.clone(),
				working: working_edited.clone(),
				provisional: true,
				..Snapshot::default()
			})),
		);
		let open = s.open.as_ref().unwrap();
		assert!(open.blame_for_rev().is_some());
		assert_eq!(open.blame_requested, Some(Rev::Worktree));

		// Non-provisional snapshot with new HEAD keeps stale worktree blame
		// painted while clearing `blame_requested` and ticket so `load_blame()`
		// re-requests.
		script.answer(
			&mut s,
			3,
			Event::Snapshot(Box::new(Snapshot {
				head: h2.clone(),
				working: working_edited.clone(),
				..Snapshot::default()
			})),
		);
		let open = s.open.as_ref().unwrap();
		assert!(open.blame_for_rev().is_some());
		assert!(open.blame_requested.is_none());
		assert_eq!(s.tickets.blame, 0);
		// Re-requesting blame and receiving `Event::Failed` drops the stale
		// gutter.
		s.load_blame();
		let t_wt_fail = s.tickets.blame;
		assert_ne!(t_wt_fail, 0);
		script.answer(&mut s, t_wt_fail, Event::Failed {
			what:  "blame".into(),
			error: String::from("gone"),
		});
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_none());

		// Index blame also stays painted when HEAD moves, clearing only
		// `blame_requested` and ticket.
		s.open_file(
			DiffRequest {
				path:       String::from("a.rs"),
				old_path:   None,
				scope:      Scope::Staged,
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		s.load_blame();
		let t_idx = s.tickets.blame;
		script.answer(&mut s, t_idx, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Index,
			blame: sample_blame(),
		});
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_some());
		script.answer(
			&mut s,
			4,
			Event::Snapshot(Box::new(Snapshot {
				head: h1,
				working: working_edited.clone(),
				..Snapshot::default()
			})),
		);
		let open = s.open.as_ref().unwrap();
		assert!(open.blame_for_rev().is_some());
		assert!(open.blame_requested.is_none());
		assert_eq!(s.tickets.blame, 0);
		s.load_blame();
		assert_ne!(s.tickets.blame, 0);

		// Immutable commit blame is preserved (including `blame_requested`)
		// when HEAD moves.
		let cid = "c".repeat(40);
		s.open_file(
			DiffRequest {
				path:       String::from("a.rs"),
				old_path:   None,
				scope:      Scope::Commit(cid.clone()),
				whitespace: Default::default(),
			},
			OpenMode::Diff,
		);
		s.load_blame();
		let t_commit = s.tickets.blame;
		script.answer(&mut s, t_commit, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Commit(cid.clone()),
			blame: sample_blame(),
		});
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_some());
		assert_eq!(s.tickets.blame, 0);
		script.answer(
			&mut s,
			5,
			Event::Snapshot(Box::new(Snapshot {
				head: h2,
				working: working_edited,
				..Snapshot::default()
			})),
		);
		let open = s.open.as_ref().unwrap();
		assert!(open.blame_for_rev().is_some());
		assert_eq!(open.blame_requested, Some(Rev::Commit(cid)));
		s.load_blame();
		assert_eq!(s.tickets.blame, 0);
	}

	#[test]
	fn stale_blame_answers_are_dropped() {
		let script = Script::default();
		let mut s = script.session();
		let working = Working {
			files: vec![WorkingFile {
				staged: Some(Change::Modified),
				staged_stamp: 1,
				..edited("a.rs", 1)
			}],
		};
		script.answer(
			&mut s,
			1,
			Event::Snapshot(Box::new(Snapshot { working, ..Snapshot::default() })),
		);

		let blame_payload = || {
			Box::new(crate::blame::BlameFile {
				commits:     vec![crate::blame::BlameCommit {
					sha:         "a".repeat(40),
					author:      String::from("Ada"),
					author_mail: String::from("ada@x"),
					author_time: 100,
					summary:     String::from("init"),
					uncommitted: false,
				}],
				lines:       vec![crate::blame::BlameLine {
					commit_idx: 0,
					orig_line:  1,
					final_line: 1,
				}],
				time_bounds: Some((100, 100)),
			})
		};

		let req_unstaged = DiffRequest {
			path:       String::from("a.rs"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};

		// 1. close_file resets tickets.blame so a stale answer is dropped.
		s.open_file(req_unstaged.clone(), OpenMode::Diff);
		s.load_blame();
		let t_close = s.tickets.blame;
		assert_ne!(t_close, 0);
		s.close_file();
		assert_eq!(s.tickets.blame, 0);
		s.open_file(req_unstaged.clone(), OpenMode::Diff);
		script.answer(&mut s, t_close, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Worktree,
			blame: blame_payload(),
		});
		assert!(s.open.as_ref().unwrap().blame.is_none());

		// 2. load_open clearing blame resets tickets.blame (e.g. scope toggle).
		s.load_blame();
		let t_load = s.tickets.blame;
		assert_ne!(t_load, 0);
		s.toggle_scope();
		assert_eq!(s.tickets.blame, 0);
		assert_eq!(s.open.as_ref().unwrap().blame_rev(), Rev::Index);
		script.answer(&mut s, t_load, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Index,
			blame: blame_payload(),
		});
		assert!(s.open.as_ref().unwrap().blame.is_none());

		// 3. Event::Blame with matching ticket and path but wrong rev is dropped.
		s.load_blame();
		let t_rev = s.tickets.blame;
		script.answer(&mut s, t_rev, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Worktree,
			blame: blame_payload(),
		});
		assert!(s.open.as_ref().unwrap().blame.is_none());
		script.answer(&mut s, t_rev, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Index,
			blame: blame_payload(),
		});
		assert!(s.open.as_ref().unwrap().blame.is_some());

		// 4. pick_history resets tickets.blame so a stale answer is dropped.
		s.open_file(req_unstaged, OpenMode::History);
		let mk = |id: &str| Commit {
			id:         id.to_owned(),
			subject:    id.to_owned(),
			summary:    String::new(),
			author:     String::from("A"),
			email:      String::from("a@x"),
			time:       1,
			parents:    Vec::new(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		};
		let hist_ticket = s.tickets.history;
		script.answer(&mut s, hist_ticket, Event::FileHistory {
			path:     String::from("a.rs"),
			commits:  vec![mk("c1"), mk("c2")],
			changes:  vec![Some(Change::Modified), Some(Change::Added)],
			paths:    Vec::new(),
			has_more: false,
		});
		s.load_blame();
		let t_hist = s.tickets.blame;
		assert_ne!(t_hist, 0);
		s.pick_history("c2");
		assert_eq!(s.tickets.blame, 0);
		script.answer(&mut s, t_hist, Event::Blame {
			path:  String::from("a.rs"),
			rev:   Rev::Commit(String::from("c2")),
			blame: blame_payload(),
		});
		assert!(s.open.as_ref().unwrap().blame.is_none());

		// 5. Failed or empty blame answers keep blame_for_rev() as None so the UI
		//    does not reserve a blank gutter, while blame_requested prevents
		//    re-requesting until the file or HEAD changes.
		s.load_blame();
		let t_fail = s.tickets.blame;
		assert_ne!(t_fail, 0);
		script.answer(&mut s, t_fail, Event::Failed {
			what:  "blame".into(),
			error: String::from("untracked"),
		});
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_none());
		assert_eq!(s.open.as_ref().unwrap().blame_requested, Some(Rev::Commit(String::from("c2"))));
		assert_eq!(s.tickets.blame, 0);
		s.load_blame();
		assert_eq!(s.tickets.blame, 0);

		// Empty BlameFile (e.g. binary/oversized staged blob) also yields None.
		s.open.as_mut().unwrap().blame =
			Some((Rev::Commit(String::from("c2")), Arc::new(crate::blame::BlameFile::default())));
		assert!(s.open.as_ref().unwrap().blame_for_rev().is_none());
	}

	#[test]
	fn history_follows_renames_for_diff_blame_and_mode_restore() {
		let repo = TempRepo::new("history-rename-blame", 0);
		let base = "line one\nline two\nline three\nline four\n";
		repo.write("old.txt", base);
		repo.git(&["add", "old.txt"]);
		repo.git(&["commit", "-q", "-m", "c1 create old"]);
		let c1 = repo.git(&["rev-parse", "HEAD"]);

		let v2 = format!("{base}line five\n");
		repo.write("old.txt", &v2);
		repo.git(&["add", "old.txt"]);
		repo.git(&["commit", "-q", "-m", "c2 edit old"]);
		let c2 = repo.git(&["rev-parse", "HEAD"]);

		repo.git(&["mv", "old.txt", "new.txt"]);
		repo.git(&["commit", "-q", "-m", "c3 rename old to new"]);
		let c3 = repo.git(&["rev-parse", "HEAD"]);

		let v4 = format!("{v2}line six\n");
		repo.write("new.txt", &v4);
		repo.git(&["add", "new.txt"]);
		repo.git(&["commit", "-q", "-m", "c4 edit new"]);
		let c4 = repo.git(&["rev-parse", "HEAD"]);

		let git_repo = crate::Repo::open(repo.path(), GitConfig::default()).unwrap();

		// 1. file_history_detail returns exact per-commit (path, old_path).
		let hist = crate::read::file_history_detail(&git_repo, "new.txt", 10).unwrap();
		let ids: Vec<&str> = hist.commits.iter().map(|c| c.id.as_str()).collect();
		assert_eq!(ids, [c4.as_str(), c3.as_str(), c2.as_str(), c1.as_str()]);
		assert_eq!(hist.paths, [
			(String::from("new.txt"), None),
			(String::from("new.txt"), Some(String::from("old.txt"))),
			(String::from("old.txt"), None),
			(String::from("old.txt"), None),
		]);

		// 2. diff for c2 using ("old.txt", None) returns non-empty diff rows.
		let diff_c2 = crate::diff::diff(&git_repo, &DiffRequest {
			path:       String::from("old.txt"),
			old_path:   None,
			scope:      Scope::Commit(c2.clone()),
			whitespace: Default::default(),
		})
		.unwrap();
		assert!(!diff_c2.rows.is_empty());
		assert_eq!(diff_c2.adds, 1);

		// 3. diff for c3 using ("new.txt", Some("old.txt")) recognizes the pure
		//    rename (not a full add).
		let diff_c3 = crate::diff::diff(&git_repo, &DiffRequest {
			path:       String::from("new.txt"),
			old_path:   Some(String::from("old.txt")),
			scope:      Scope::Commit(c3.clone()),
			whitespace: Default::default(),
		})
		.unwrap();
		assert_eq!(diff_c3.adds, 0);
		assert_eq!(diff_c3.dels, 0);

		// 4. blame_at("old.txt", &Rev::Commit(c2)) succeeds with non-empty lines.
		let blame_c2 = git_repo
			.blame_at("old.txt", &Rev::Commit(c2.clone()))
			.unwrap();
		assert_eq!(blame_c2.lines.len(), 5);

		// 5. RepoSession::pick_history updates open.request.path/old_path for c3
		//    and c2, blame loads for c2, and set_mode(OpenMode::Diff) restores
		//    home_path.
		repo.write("new.txt", &format!("{v4}unstaged\n"));
		let (mut s, mut notes) = open(&repo);
		s.open_file(
			DiffRequest {
				path:       String::from("new.txt"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			OpenMode::History,
		);
		settle(&mut s, &mut notes, |s| {
			s.open
				.as_ref()
				.is_some_and(|o| o.history.is_some() && o.picked.as_deref() == Some(c4.as_str()))
		});
		let open_state = s.open.as_ref().unwrap();
		assert_eq!(open_state.request.path, "new.txt");
		assert_eq!(open_state.request.old_path, None);

		s.pick_history(&c3);
		let open_state = s.open.as_ref().unwrap();
		assert_eq!(open_state.request.path, "new.txt");
		assert_eq!(open_state.request.old_path.as_deref(), Some("old.txt"));

		s.pick_history(&c2);
		let open_state = s.open.as_ref().unwrap();
		assert_eq!(open_state.request.path, "old.txt");
		assert_eq!(open_state.request.old_path, None);
		s.load_blame();
		settle(&mut s, &mut notes, |s| {
			s.open.as_ref().is_some_and(|o| {
				o.doc.as_ref().is_some_and(|d| !d.rows.is_empty())
					&& o.blame_for_rev().is_some_and(|b| b.lines.len() == 5)
			})
		});

		s.set_mode(OpenMode::Diff);
		let open_state = s.open.as_ref().unwrap();
		assert_eq!(open_state.request.path, "new.txt");
		assert_eq!(open_state.request.old_path, None);
		assert_eq!(open_state.request.scope, Scope::Unstaged);
	}

	#[test]
	fn filtered_range_selection_never_pulls_hidden_commit_files_into_inspector() {
		let repo = TempRepo::new("filtered-range", 0);
		let commit_as = |file: &str, body: &str, msg: &str, name: &str, email: &str| {
			repo.write(file, body);
			repo.git(&["add", "-A"]);
			repo.git(&[
				"-c",
				&format!("user.name={name}"),
				"-c",
				&format!("user.email={email}"),
				"commit",
				"-q",
				"-m",
				msg,
			]);
			repo.git(&["rev-parse", "HEAD"])
		};
		let c_oid = commit_as("c.txt", "c\n", "commit C", "Ada", "ada@example.com");
		let _b_oid = commit_as("b_only.txt", "secret\n", "commit B", "Bob", "bob@example.com");
		let a_oid = commit_as("a.txt", "a\n", "commit A", "Ada", "ada@example.com");
		let a2_oid = commit_as("a2.txt", "a2\n", "commit A2", "Ada", "ada@example.com");

		let (mut s, mut notes) = open(&repo);
		assert_eq!(s.snap.commits.len(), 4);
		s.toggle_author_filter("ada@example.com");
		assert_eq!(s.visible_commits(), vec![0, 1, 3]);

		// Contiguous visible commits (A2, A) form a valid range whose diff
		// contains only their files and never touches hidden B's `b_only.txt`.
		s.select_commit(&a2_oid, false, false);
		s.select_commit(&a_oid, true, false);
		settle(&mut s, &mut notes, |s| s.range.is_some());
		assert!(
			matches!(&s.sel, Selection::Commits { ids, .. } if ids == &[a2_oid.clone(), a_oid.clone()])
		);
		let range_files: Vec<&str> = s
			.range
			.as_ref()
			.unwrap()
			.files
			.iter()
			.map(|f| f.path.as_str())
			.collect();
		assert!(range_files.contains(&"a2.txt") && range_files.contains(&"a.txt"));
		assert!(!range_files.contains(&"b_only.txt"));

		// Spanning hidden commit B (A -> C) uses non-contiguous Batch detail
		// for `[a_oid, c_oid]` and never pulls hidden `b_only.txt` into the
		// inspector.
		s.select_commit(&a_oid, false, false);
		s.select_commit(&c_oid, true, false);
		settle(&mut s, &mut notes, |s| {
			s.range
				.as_ref()
				.is_some_and(|r| r.ids == [a_oid.clone(), c_oid.clone()])
		});
		assert!(
			matches!(&s.sel, Selection::Commits { ids, .. } if ids == &[a_oid.clone(), c_oid.clone()])
		);
		let batch_files: Vec<&str> = s
			.range
			.as_ref()
			.unwrap()
			.files
			.iter()
			.map(|f| f.path.as_str())
			.collect();
		assert!(batch_files.contains(&"a.txt") && batch_files.contains(&"c.txt"));
		assert!(!batch_files.contains(&"b_only.txt"));
	}

	#[test]
	fn rebase_session_invalidates_on_head_change_and_ignores_stale_plan_replies() {
		use crate::model::Head;

		let script = Script::default();
		let mut s = script.session();
		let mut notes = Notes::default();
		let snap_with_head = |oid: &str, provisional: bool| {
			Event::Snapshot(Box::new(Snapshot {
				head: Head::Branch { name: String::from("feat"), oid: Some(oid.to_owned()) },
				provisional,
				..Snapshot::default()
			}))
		};
		let deliver = |s: &mut RepoSession, ticket: u64, event: Event, notes: &mut Notes| {
			script.0.events.borrow_mut().push((ticket, event));
			s.poll(notes, Quiet::default());
		};

		deliver(&mut s, 1, snap_with_head("aaa", false), &mut notes);
		s.start_interactive_rebase(Some(String::from("main")), String::from("main"), false);
		let plan_ticket = s.tickets.rebase_plan;
		assert_ne!(plan_ticket, 0);
		assert_eq!(s.rebase.as_ref().and_then(|r| r.head_oid.as_deref()), Some("aaa"));
		let first_id = s.rebase.as_ref().unwrap().session_id;

		// Provisional snapshot with a different HEAD must not cancel.
		deliver(&mut s, 1, snap_with_head("bbb", true), &mut notes);
		assert!(s.rebase.is_some());

		// Non-provisional snapshot with the same HEAD keeps the session.
		deliver(&mut s, 1, snap_with_head("aaa", false), &mut notes);
		assert!(s.rebase.is_some());

		// Non-provisional snapshot with a moved HEAD invalidates the session
		// and clears `tickets.rebase_plan` so late replies are ignored silently.
		deliver(&mut s, 1, snap_with_head("bbb", false), &mut notes);
		assert!(s.rebase.is_none());
		assert_eq!(s.tickets.rebase_plan, 0);
		deliver(&mut s, plan_ticket, Event::RebasePlan(Err(String::from("late err"))), &mut notes);
		assert_eq!(notes.pending(), 0, "stale RebasePlan reply must not toast");

		// Explicit cancel also clears `tickets.rebase_plan`, and starting a new
		// session assigns a strictly higher monotonic `session_id`.
		s.start_interactive_rebase(Some(String::from("main")), String::from("main"), false);
		let second_ticket = s.tickets.rebase_plan;
		let second_id = s.rebase.as_ref().unwrap().session_id;
		assert!(second_id > first_id);
		s.cancel_rebase();
		assert_eq!(s.tickets.rebase_plan, 0);
		deliver(&mut s, second_ticket, Event::RebasePlan(Err(String::from("late err"))), &mut notes);
		assert_eq!(notes.pending(), 0, "canceled RebasePlan reply must not toast");

		// Commit clears `tickets.rebase_plan` and passes captured
		// `expected_head`.
		s.start_interactive_rebase(Some(String::from("main")), String::from("main"), false);
		let third_ticket = s.tickets.rebase_plan;
		deliver(
			&mut s,
			third_ticket,
			Event::RebasePlan(Ok(vec![crate::rebase::RebaseStep::new("ccc", "commit c")])),
			&mut notes,
		);
		s.commit_rebase(&mut notes);
		assert_eq!(s.tickets.rebase_plan, 0);
		assert!(s.rebase.is_none());
		let submitted_op = script.0.jobs.borrow().iter().rev().find_map(|j| match j {
			Job::Op(op) => Some(op.clone()),
			_ => None,
		});
		assert!(matches!(
			&submitted_op,
			Some(Op::InteractiveRebase { expected_head: Some(h), .. }) if h == "bbb"
		));

		// A run git refused gives the plan back once the status tells that it
		// did not stop midway.
		let ticket = script.0.ticket.get();
		let result = Err(String::from("the working tree is dirty"));
		deliver(&mut s, ticket, Event::Done { op: submitted_op.unwrap(), result }, &mut notes);
		assert!(s.rebase.is_none() && s.has_unsaved());
		deliver(&mut s, ticket, status(Vec::new()), &mut notes);
		assert_eq!(s.rebase.as_ref().map(|r| r.steps.len()), Some(1));
	}

	#[test]
	fn merge_conflict_failure_bumps_stamp_and_drops_stale_tickets() {
		let script = Script::default();
		let mut s = script.session();
		let mut notes = Notes::default();

		s.open_conflict("a.txt");
		let first_ticket = script.0.ticket.get();
		let stamp_before = s.merge.as_ref().unwrap().stamp;

		// Switch to another conflict so first_ticket becomes stale.
		s.open_conflict("b.txt");
		let second_ticket = script.0.ticket.get();
		let stamp_b = s.merge.as_ref().unwrap().stamp;

		// Stale ticket failure must be silently dropped without error or toast.
		script
			.0
			.events
			.borrow_mut()
			.push((first_ticket, Event::Failed {
				what:  "merge conflict".into(),
				error: String::from("stale boom"),
			}));
		s.poll(&mut notes, Quiet::default());
		let merge = s.merge.as_ref().unwrap();
		assert_eq!(merge.path, "b.txt");
		assert_eq!(merge.error, None);
		assert_eq!(merge.stamp, stamp_b);
		assert!(notes.take_fresh().is_empty(), "stale merge failure must not toast");

		// Active ticket failure sets merge.error, bumps stamp, and does not
		// toast.
		script
			.0
			.events
			.borrow_mut()
			.push((second_ticket, Event::Failed {
				what:  "merge conflict".into(),
				error: String::from("cannot read stage"),
			}));
		s.poll(&mut notes, Quiet::default());
		let merge = s.merge.as_ref().unwrap();
		assert_eq!(merge.error.as_deref(), Some("cannot read stage"));
		assert!(merge.stamp > stamp_b && merge.stamp > stamp_before);
		assert!(notes.take_fresh().is_empty(), "active merge failure surfaces inline, not toast");
	}

	/// A document of `path` with two conflicts, read from `stages`.
	fn two_conflicts(path: &str, stages: [&str; 3]) -> crate::merge::MergeDoc {
		use crate::merge::{
			ConflictChunk, ConflictKind, ConflictStamp, LineEnding, MergeDoc, MergeHunk, SideMeta,
		};

		let chunk = |n: u8| {
			MergeHunk::Conflict(ConflictChunk {
				left_lines: vec![format!("ours{n}")],
				right_lines: vec![format!("theirs{n}")],
				ancestor_lines: vec![format!("base{n}")],
				..ConflictChunk::default()
			})
		};
		MergeDoc {
			path:          path.to_owned(),
			left:          SideMeta::default(),
			right:         SideMeta::default(),
			kind:          ConflictKind::Text { hunks: vec![chunk(0), chunk(1)] },
			eol:           LineEnding::Lf,
			encoding:      Encoding::Utf8,
			final_newline: true,
			operation:     None,
			stamp:         ConflictStamp {
				stages:   stages.map(|oid| Some(oid.to_owned())),
				worktree: None,
			},
			edited:        false,
		}
	}

	/// The status entry of unmerged `path`, whose stages are `stages`.
	fn unmerged(path: &str, stages: u64) -> WorkingFile {
		WorkingFile {
			staged: Some(Change::Conflicted),
			unstaged: Some(Change::Conflicted),
			staged_stamp: stages,
			..edited(path, 0)
		}
	}

	/// The composer only ever clears what was filled in or committed.
	#[test]
	fn a_typed_message_survives_amend_a_finished_commit_and_a_proposal() {
		let script = Script::default();
		let mut s = script.session();
		let merge = |template: Option<&str>| {
			Event::Snapshot(Box::new(Snapshot {
				commit_template: template.map(|t| (t.to_owned(), String::new())),
				..Snapshot::default()
			}))
		};
		let commit = |summary: &str| Event::Done {
			op:     Op::Commit {
				summary:   summary.to_owned(),
				body:      String::new(),
				amend:     false,
				push:      false,
				no_verify: false,
				gpg_sign:  None,
			},
			result: Ok(crate::ops::Outcome {
				message:   String::new(),
				record:    None,
				commit:    None,
				unchanged: false,
			}),
		};
		script.answer(&mut s, 1, merge(Some("Merge branch 'x'")));
		assert_eq!(s.composer.summary, "Merge branch 'x'");
		script.answer(&mut s, 1, merge(None));
		assert_eq!(s.composer.summary, "", "the aborted merge took its message along");

		s.set_summary("typed");
		s.toggle_amend();
		s.toggle_amend();
		assert_eq!(s.composer.summary, "typed");
		assert!(!s.propose_message(String::from("proposed"), String::new(), false));
		script.answer(&mut s, 2, commit("the one before"));
		assert_eq!(s.composer.summary, "typed");
		script.answer(&mut s, 3, commit("typed"));
		assert_eq!(s.composer.summary, "");
		assert!(s.propose_message(String::from("first"), String::new(), false));
		assert!(s.propose_message(String::from("second"), String::new(), false));
		assert_eq!(s.composer.summary, "second");
	}

	/// Unsaved picks outlive leaving the file and the end of its conflict, and
	/// never land on another conflict of the same path.
	#[test]
	fn unsaved_conflict_picks_are_kept_until_they_no_longer_fit() {
		use crate::merge::Diff3Side;

		let script = Script::default();
		let mut s = script.session();
		script.answer(&mut s, 1, Event::Snapshot(Box::default()));
		script.answer(&mut s, 1, status(vec![unmerged("a.txt", 1), unmerged("b.txt", 2)]));
		let load = |s: &mut RepoSession, path: &str, stages: [&str; 3]| {
			let ticket = script.0.ticket.get();
			script.answer(s, ticket, Event::MergeConflict(Box::new(two_conflicts(path, stages))));
		};
		let picked = |s: &RepoSession| {
			s.merge
				.as_ref()
				.and_then(|m| m.doc.as_ref())
				.and_then(|d| d.conflict(0))
				.is_some_and(|c| c.is_side_fully_taken(Diff3Side::Right))
		};

		s.open_conflict("a.txt");
		load(&mut s, "a.txt", ["1", "2", "3"]);
		s.update_merge(|m| {
			let doc = m.doc.as_mut().unwrap();
			doc.conflict_mut(0).unwrap().take_chunk(Diff3Side::Right);
		});
		s.open_conflict("b.txt");
		load(&mut s, "b.txt", ["4", "5", "6"]);
		assert_eq!(s.unsaved_conflicts().collect::<Vec<_>>(), ["a.txt"]);
		s.open_conflict("a.txt");
		load(&mut s, "a.txt", ["1", "2", "3"]);
		assert!(picked(&s), "the picks come back with the file");

		// Resolved elsewhere: the picks stay to be seen.
		script.answer(&mut s, 2, status(vec![unmerged("b.txt", 2)]));
		assert!(s.merge.as_ref().unwrap().gone && picked(&s));

		// The rebase went on to a commit with another conflict in the file.
		script.answer(&mut s, 3, status(vec![unmerged("a.txt", 7)]));
		load(&mut s, "a.txt", ["7", "8", "9"]);
		assert!(!s.merge.as_ref().unwrap().gone && !picked(&s));
		assert_eq!(s.unsaved_conflicts().count(), 0);

		// Nothing unsaved: it closes with its conflict.
		script.answer(&mut s, 4, status(Vec::new()));
		assert!(s.merge.is_none());
	}

	#[test]
	fn ai_conflict_result_preserves_in_flight_manual_edits_and_clears_pre_ai_on_err() {
		use super::{AiConflictResolution, MergeAiState};
		use crate::merge::SaveChoice;

		let script = Script::default();
		let mut s = script.session();
		script.answer(&mut s, 1, Event::Snapshot(Box::default()));
		s.open_conflict("a.txt");
		let ticket = script.0.ticket.get();

		let doc = two_conflicts("a.txt", ["1", "2", "3"]);
		script.answer(&mut s, ticket, Event::MergeConflict(Box::new(doc)));

		// Start AI resolve; while it is in flight, user manually edits hunk 0.
		assert!(s.ask_ai_resolve_conflict());
		let (path, _task) = s.take_pending_merge_ai().unwrap();
		assert_eq!(path, "a.txt");
		s.set_merge_ai_ticket("a.txt", 42);
		s.update_merge(|m| {
			m.doc
				.as_mut()
				.unwrap()
				.conflict_mut(0)
				.unwrap()
				.edit_output(vec![String::from("manual0")]);
		});

		// AI replies with resolutions for both hunks: hunk 0's manual edit must
		// survive, while unresolved hunk 1 receives the AI resolution.
		s.apply_ai_conflict_result(
			Some(42),
			"a.txt",
			Ok(vec![
				AiConflictResolution {
					conflict_index: 0,
					resolved_code:  String::from("ai0"),
					confidence:     90,
					explanation:    String::from("ai hunk 0"),
				},
				AiConflictResolution {
					conflict_index: 1,
					resolved_code:  String::from("ai1"),
					confidence:     95,
					explanation:    String::from("ai hunk 1"),
				},
			]),
		);
		let merge = s.merge.as_ref().unwrap();
		let d = merge.doc.as_ref().unwrap();
		assert_eq!(d.conflict(0).unwrap().output_display(), vec![String::from("manual0")]);
		assert_eq!(d.conflict(1).unwrap().output_display(), vec![String::from("ai1")]);
		assert_eq!(merge.ai_summaries.len(), 1);
		assert_eq!(merge.ai_summaries[0].conflict_index, 1);
		assert!(merge.pre_ai_hunks.is_some());

		// Reset restores pre-AI hunks, keeping the manual edit on hunk 0 and
		// resetting hunk 1 back to unresolved.
		s.reset_merge();
		let d = s.merge.as_ref().unwrap().doc.as_ref().unwrap();
		assert_eq!(d.conflict(0).unwrap().output_display(), vec![String::from("manual0")]);
		assert!(d.conflict(1).unwrap().has_unresolved_conflict());

		// A subsequent AI failure must clear pre_ai_hunks and record the error.
		assert!(s.ask_ai_resolve_conflict());
		let _ = s.take_pending_merge_ai().unwrap();
		s.set_merge_ai_ticket("a.txt", 43);
		s.update_merge(|m| {
			m.pre_ai_hunks = Some(Vec::new());
		});
		s.apply_ai_conflict_result(Some(43), "a.txt", Err(String::from("gateway failed")));
		let merge = s.merge.as_ref().unwrap();
		assert!(merge.pre_ai_hunks.is_none());
		assert_eq!(merge.ai_state, Some(MergeAiState::Failed(String::from("gateway failed"))));

		// save_merge with CreateConflictChunks passes stage: false and what the
		// document was read from.
		let mut notes = Notes::default();
		assert!(s.save_merge(SaveChoice::CreateConflictChunks, &mut notes));
		let last_job = script.0.jobs.borrow().last().cloned();
		assert!(
			matches!(
				last_job,
				Some(Job::Op(Op::SaveConflictResolution { ref path, stage: false, ref expected, .. }))
					if path == "a.txt" && expected.stages[0].as_deref() == Some("1")
			),
			"expected SaveConflictResolution with stage=false, got {last_job:?}"
		);
	}

	#[test]
	fn superseded_commit_stats_increments_evictions_and_releases_in_flight() {
		let script = Script::default();
		let mut s = script.session();
		let stats_jobs = |script: &Script| {
			script
				.0
				.jobs
				.borrow()
				.iter()
				.filter(|j| matches!(j, Job::CommitStats { .. }))
				.count()
		};
		let oid_a = String::from("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
		let oid_b = String::from("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

		assert_eq!(s.stats_evictions, 0);
		s.request_commit_stats(vec![oid_a.clone(), oid_b.clone()]);
		assert!(s.stats_loading);
		assert!(s.stats_in_flight.contains(&oid_a));
		assert!(s.stats_in_flight.contains(&oid_b));
		assert_eq!(stats_jobs(&script), 1);

		let ticket = script.0.ticket.get();
		script.answer(&mut s, ticket, Event::Failed {
			what:  "commit stats".into(),
			error: String::from("superseded"),
		});
		assert_eq!(s.stats_evictions, 1);
		assert!(!s.stats_loading);
		assert!(!s.stats_in_flight.contains(&oid_a));
		assert!(!s.stats_in_flight.contains(&oid_b));
		assert!(s.needs_commit_stats(&oid_a));
		assert!(s.needs_commit_stats(&oid_b));

		// Evicted OIDs are immediately eligible for re-request.
		s.request_commit_stats(vec![oid_a.clone()]);
		assert_eq!(stats_jobs(&script), 2);
		assert!(s.stats_in_flight.contains(&oid_a));

		// Permanent failures do not bump `stats_evictions`.
		let ticket2 = script.0.ticket.get();
		script.answer(&mut s, ticket2, Event::Failed {
			what:  "commit stats".into(),
			error: String::from("git failed"),
		});
		assert_eq!(s.stats_evictions, 1);
		assert!(!s.stats_in_flight.contains(&oid_a));
		assert!(!s.needs_commit_stats(&oid_a));
	}
}
