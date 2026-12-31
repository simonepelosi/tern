//! Commit-graph lanes: which column each commit sits in and the line
//! segments each row draws.
//!
//! Rules: the pinned branch's (or checked-out commit's) first-parent chain
//! keeps lane 0; a commit takes its reserved lane (with first-parent
//! conflict-stealing leftward unless a merge commit already points to it) or
//! the leftmost lane expecting it (other lanes expecting it end with an elbow
//! into its node); a commit's first parent continues its lane, further
//! parents (merges) take the leftmost free lane to the right; freed lanes are
//! reused. Colors follow lanes and cycle through [`PALETTE_LEN`] entries.
//!
//! Every row carries all the segments crossing its band, so a painter draws
//! any row on its own: lanes passing by run `Top → Bottom`, lanes ending in
//! the node run `Top → Mid` (an elbow when they come from another lane), and
//! the node's parents leave `Mid → Bottom`. A parent missing from the list
//! (history cut at a limit) keeps its lane down to the bottom edge.
//!
//! [`layout`] is one pass over the rows, O(rows × lanes): 100 000 commits of
//! a busy synthetic history (12 lanes) lay out in about 10 ms in release
//! builds (`cargo test -p stencil-git --release -- --ignored graph`).

use jiff::{Timestamp, ToSpan, tz::TimeZone};
use serde::{Deserialize, Serialize};
use stencil_hash::{HashMap, HashSet};

use crate::model::{Commit, Snapshot, Stash};

/// Distinct lane colors (`--lane-0` … in the stylesheet).
pub const PALETTE_LEN: u8 = 10;

/// Synthetic WIP-slot node classification, in strict precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WipNodeType {
	/// Unmerged conflicts exist in the working tree.
	MergeConflict,
	/// Ordinary working-tree changes, or an operation in progress.
	WorkDirChanges,
}

/// The WIP slot's node: `MergeConflict` over `WorkDirChanges`, none before the
/// first commit.
pub const fn wip_node_type(
	has_head: bool,
	has_changes: bool,
	conflict_count: usize,
	operation: bool,
) -> Option<WipNodeType> {
	if !has_head {
		None
	} else if has_changes && conflict_count > 0 {
		Some(WipNodeType::MergeConflict)
	} else if has_changes || operation {
		Some(WipNodeType::WorkDirChanges)
	} else {
		None
	}
}

/// Compacted parent commit SHAs for a synthetic WIP-slot node.
///
/// Returns `[head_sha, incoming_sha]` for [`WipNodeType::MergeConflict`]
/// (deduplicated when equal), and `[head_sha]` for
/// [`WipNodeType::WorkDirChanges`].
pub fn wip_parents<'a>(
	kind: WipNodeType,
	head: Option<&'a str>,
	incoming: Option<&'a str>,
) -> Vec<&'a str> {
	let mut parents = Vec::with_capacity(2);
	if let Some(h) = head.filter(|s| !s.is_empty()) {
		parents.push(h);
	}
	if kind == WipNodeType::MergeConflict
		&& let Some(inc) = incoming.filter(|s| !s.is_empty())
		&& !parents.contains(&inc)
	{
		parents.push(inc);
	}
	parents
}

/// One row in the commit graph display order: commits interleaved with inline
/// stashes placed directly above their base commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayRow {
	/// Index into `Snapshot::stashes`.
	Stash(usize),
	/// Index into `Snapshot::commits`.
	Commit(usize),
}

/// Interleaves `stashes` directly above their `base` commit in `commits`,
/// keeping stash order (`stash@{0}` above `stash@{1}`) when multiple stashes
/// share a base. Stashes whose `base` is not in `commits` are omitted.
pub fn interleave_stashes(commits: &[Commit], stashes: &[Stash]) -> Vec<DisplayRow> {
	let mut by_base: HashMap<&str, Vec<usize>> = HashMap::default();
	for (i, stash) in stashes.iter().enumerate() {
		if !stash.base.is_empty() {
			by_base.entry(stash.base.as_str()).or_default().push(i);
		}
	}
	let mut out = Vec::with_capacity(commits.len() + stashes.len());
	for (ci, commit) in commits.iter().enumerate() {
		if let Some(indices) = by_base.remove(commit.id.as_str()) {
			for si in indices {
				out.push(DisplayRow::Stash(si));
			}
		}
		out.push(DisplayRow::Commit(ci));
	}
	out
}

/// One display row fed into [`layout_entries`]: a real commit, an inline
/// stash, or a synthetic working-tree / conflict / warning node.
#[derive(Clone, Debug)]
pub struct Entry<'a> {
	/// Unique id for lane matching (commit/stash OID, or synthetic id).
	pub id:      &'a str,
	/// Parent commit ids, first parent first.
	pub parents: Vec<&'a str>,
	/// Author identity for avatar runs (`None` for synthetic and stash nodes).
	pub author:  Option<&'a str>,
	/// Whether outgoing parent edges render dashed (WIP, conflict, warning,
	/// stash).
	pub dashed:  bool,
	/// Pin this row to lane 0 (primary WIP / conflict / warning node).
	pub pin:     bool,
}

/// Configurable horizontal columns of the commit graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphColumn {
	/// Branch, tag and worktree chips.
	Ref,
	/// Commit lane graph.
	Graph,
	/// Commit subject and summary.
	Message,
	/// Commit author avatar and name.
	Author,
	/// Diffstat file count and stacked add/del bar.
	Changes,
	/// Commit date and time.
	Datetime,
	/// Abbreviated commit SHA.
	Sha,
}

/// Default left-to-right order of the seven graph columns.
pub const DEFAULT_COLUMN_ORDER: [GraphColumn; 7] = [
	GraphColumn::Ref,
	GraphColumn::Graph,
	GraphColumn::Message,
	GraphColumn::Author,
	GraphColumn::Changes,
	GraphColumn::Datetime,
	GraphColumn::Sha,
];

/// Static layout constraints for a [`GraphColumn`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnMeta {
	/// Narrowest width the column can shrink to (px).
	pub min_width:       f32,
	/// Default width when reset (px; `0.0` means auto-fit for `Graph`).
	pub default_width:   f32,
	/// Width at or below which the column header collapses its label to an icon
	/// (px).
	pub show_icon_width: f32,
}

impl GraphColumn {
	/// Static layout metadata for this column.
	pub const fn meta(self) -> ColumnMeta {
		match self {
			Self::Ref => {
				ColumnMeta { min_width: 32.0, default_width: 180.0, show_icon_width: 55.0 }
			},
			Self::Graph => {
				ColumnMeta { min_width: 52.0, default_width: 0.0, show_icon_width: 44.0 }
			},
			Self::Message => {
				ColumnMeta { min_width: 50.0, default_width: 420.0, show_icon_width: 55.0 }
			},
			Self::Author => {
				ColumnMeta { min_width: 32.0, default_width: 150.0, show_icon_width: 55.0 }
			},
			Self::Changes => {
				ColumnMeta { min_width: 108.0, default_width: 140.0, show_icon_width: 58.0 }
			},
			Self::Datetime => {
				ColumnMeta { min_width: 50.0, default_width: 96.0, show_icon_width: 55.0 }
			},
			Self::Sha => {
				ColumnMeta { min_width: 50.0, default_width: 78.0, show_icon_width: 50.0 }
			},
		}
	}

	/// Minimum width of this column, adding `scrollbar_w` when it is the last
	/// visible column unless doing so would exceed `max_width`.
	pub fn effective_min_width(self, is_last: bool, graph_content_w: f32, scrollbar_w: f32) -> f32 {
		let base = self.meta().min_width;
		if !is_last {
			return base;
		}
		let expanded = base + scrollbar_w.max(0.0);
		let max = self.max_width(is_last, graph_content_w);
		if expanded <= max { expanded } else { base }
	}

	/// Header icon-collapse threshold for this column, adding `scrollbar_w`
	/// when it is the last visible column unless doing so would exceed
	/// `max_width`.
	pub fn effective_show_icon_width(
		self,
		is_last: bool,
		graph_content_w: f32,
		scrollbar_w: f32,
	) -> f32 {
		let base = self.meta().show_icon_width;
		if !is_last {
			return base;
		}
		let expanded = base + scrollbar_w.max(0.0);
		let max = self.max_width(is_last, graph_content_w);
		if expanded <= max { expanded } else { base }
	}

	/// Upper width cap for this column: `Graph` is capped at `graph_content_w`
	/// except when it is the last visible column (which fills the remaining
	/// viewport).
	pub fn max_width(self, is_last: bool, graph_content_w: f32) -> f32 {
		if self == Self::Graph && !is_last {
			graph_content_w.max(self.meta().min_width)
		} else {
			f32::MAX
		}
	}

	/// Whether the header should collapse its text label to an icon at `width`.
	pub fn should_collapse_header(
		self,
		width: f32,
		is_last: bool,
		graph_content_w: f32,
		scrollbar_w: f32,
	) -> bool {
		width <= self.effective_show_icon_width(is_last, graph_content_w, scrollbar_w)
	}
}

/// Deduplicates `order` and appends any missing [`GraphColumn`]s in
/// [`DEFAULT_COLUMN_ORDER`], so all seven columns appear exactly once.
pub fn normalize_column_order(order: &[GraphColumn]) -> Vec<GraphColumn> {
	let mut out = Vec::with_capacity(DEFAULT_COLUMN_ORDER.len());
	for &col in order {
		if !out.contains(&col) {
			out.push(col);
		}
	}
	for col in DEFAULT_COLUMN_ORDER {
		if !out.contains(&col) {
			out.push(col);
		}
	}
	out
}

/// Moves `source` immediately before (`after == false`) or after
/// (`after == true`) `target` within `order`, returning a normalized seven-item
/// order.
pub fn reorder_columns(
	order: &[GraphColumn],
	source: GraphColumn,
	target: GraphColumn,
	after: bool,
) -> Vec<GraphColumn> {
	let mut next = normalize_column_order(order);
	if source == target {
		return next;
	}
	next.retain(|&c| c != source);
	if let Some(pos) = next.iter().position(|&c| c == target) {
		let at = if after { pos + 1 } else { pos };
		next.insert(at, source);
	} else {
		next.push(source);
	}
	next
}

/// Computes updated widths across visible columns when dragging column `idx`
/// toward `desired` px.
///
/// - Respects the dragged column's minimum width (including `scrollbar_w` on
///   the last visible column) and the `Graph` column's `graph_content_w` upper
///   cap (except when `Graph` is the last visible column).
/// - Growing or shrinking any column resizes only that column directly without
///   crushing trailing fixed metadata columns (`Author`, `Changes`, `Datetime`,
///   `Sha`) or inflating `Message` above its preferred width, so every drag is
///   smooth, predictable, and reversible.
pub fn redistribute_resize(
	visible: &[GraphColumn],
	initial: &[f32],
	preferred: &[f32],
	idx: usize,
	desired: f32,
	graph_content_w: f32,
	scrollbar_w: f32,
) -> Vec<f32> {
	let n = visible.len();
	let mut out = initial.to_vec();
	if n < 2 || idx + 1 >= n || initial.len() != n || preferred.len() != n {
		return out;
	}
	let min_w = visible[idx].effective_min_width(idx + 1 == n, graph_content_w, scrollbar_w);
	let max_w = visible[idx].max_width(idx + 1 == n, graph_content_w);
	let clamped = desired.clamp(min_w, max_w);
	if (clamped - initial[idx]).abs() < 0.5 {
		return out;
	}
	out[idx] = clamped;
	out
}

/// Per-commit diffstat shown in the graph's `Changes` column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStat {
	/// Files touched by the commit.
	pub files:     u32,
	/// Lines inserted.
	pub additions: u32,
	/// Lines deleted.
	pub deletions: u32,
}

impl CommitStat {
	/// Total changed lines (`additions + deletions`).
	pub const fn total(self) -> u32 {
		self.additions.saturating_add(self.deletions)
	}
}

/// Tukey IQR fence bounds computed across loaded commit diff totals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RowStatsConstraints {
	/// Lower Tukey fence clamped to the observed minimum.
	pub min: f64,
	/// Upper Tukey fence clamped to the observed maximum.
	pub max: f64,
}

/// Computes Tukey IQR outlier fences over non-zero per-commit line-change
/// totals so empty/merge commits never collapse the upper fence to zero.
pub fn row_stats_constraints(totals: &[u32]) -> RowStatsConstraints {
	let mut sorted: Vec<f64> = totals
		.iter()
		.copied()
		.filter(|&v| v > 0)
		.map(f64::from)
		.collect();
	let n = sorted.len();
	if n == 0 {
		return RowStatsConstraints { min: 0.0, max: 0.0 };
	}
	sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
	if n == 1 {
		return RowStatsConstraints { min: 0.0, max: sorted[0] };
	}
	let q1 = sorted[n / 4];
	let median = sorted[n / 2];
	let q3 = sorted[n.saturating_mul(3) / 4];
	let iqr = q3 - q1;
	let upper = median + 1.5 * iqr;
	RowStatsConstraints {
		min: sorted[0].max(median - 1.5 * iqr),
		max: if upper > 0.0 {
			sorted[n - 1].min(upper)
		} else {
			sorted[n - 1]
		},
	}
}

/// Formats a changed-file count with a `999+` cap.
pub fn format_files_count(files: u32) -> String {
	if files > 999 {
		String::from("999+")
	} else {
		files.to_string()
	}
}

/// Formats a line addition/deletion count compactly (`310`, `1.5k`, `18.4k`,
/// `1.2m`) for the hover/selected readout of the graph `Changes` column.
pub fn format_compact_delta(lines: u32) -> String {
	if lines >= 999_950 {
		format!("{:.1}m", f64::from(lines) / 1_000_000.0)
	} else if lines >= 1_000 {
		format!("{:.1}k", f64::from(lines) / 1_000.0)
	} else {
		lines.to_string()
	}
}

/// Computes log-scaled `(added_pct, deleted_pct)` fill percentages in
/// `0.0..=100.0` for the monochrome-glass `Changes` meter track.
pub fn changes_glass_bar_pcts(
	additions: u32,
	deletions: u32,
	constraints: RowStatsConstraints,
) -> (f32, f32) {
	let total = f64::from(additions) + f64::from(deletions);
	if total <= 0.0 {
		return (0.0, 0.0);
	}
	let ref_max = constraints.max.max(256.0);
	let fill = ((total + 1.0).log2() / (ref_max + 1.0).log2()).clamp(0.12, 1.0) * 100.0;
	let mut added = ((f64::from(additions) / total) * fill) as f32;
	let mut deleted = ((f64::from(deletions) / total) * fill) as f32;
	if additions > 0 && deletions > 0 {
		let min_seg = 6.0_f32.min(fill as f32 * 0.5);
		if added < min_seg {
			added = min_seg;
			deleted = (fill as f32 - added).max(min_seg);
		} else if deleted < min_seg {
			deleted = min_seg;
			added = (fill as f32 - deleted).max(min_seg);
		}
	}
	(added, deleted)
}

/// How graph commit search displays matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
	/// Highlight matching rows in place within the full graph.
	#[default]
	Normal,
	/// Show only matching commits in lane 0 (retaining each commit's lane color)
	/// with inter-row edges suppressed.
	Filter,
}

/// One distinct author entry offered by the graph's Author filter popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorEntry {
	/// Canonical lowercased filter key (email when present, else author name).
	pub key:   String,
	/// Display name.
	pub name:  String,
	/// Author email.
	pub email: String,
	/// Commits by this author in the loaded snapshot.
	pub count: usize,
}

/// Canonical lowercased filter key for `commit`'s author (email when present,
/// else name).
pub fn author_key(commit: &Commit) -> String {
	identity(commit).trim().to_lowercase()
}

/// Whether `authors` (keys as [`author_key`] makes them) has `commit`'s.
pub fn is_by<S: std::hash::BuildHasher>(
	authors: &std::collections::HashSet<String, S>,
	commit: &Commit,
) -> bool {
	let id = identity(commit).trim();
	if id.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
		authors.contains(id)
	} else {
		authors.contains(&id.to_lowercase())
	}
}

/// Unique authors across `commits`, sorted by commit count descending then
/// name ascending (case-insensitive).
pub fn unique_authors(commits: &[Commit]) -> Vec<AuthorEntry> {
	let mut map: HashMap<String, AuthorEntry> = HashMap::default();
	for commit in commits {
		let key = author_key(commit);
		if key.is_empty() {
			continue;
		}
		map.entry(key.clone())
			.and_modify(|e| {
				e.count += 1;
				if e.name.is_empty() && !commit.author.is_empty() {
					e.name.clone_from(&commit.author);
				}
			})
			.or_insert_with(|| AuthorEntry {
				key,
				name: commit.author.clone(),
				email: commit.email.clone(),
				count: 1,
			});
	}
	let mut out: Vec<AuthorEntry> = map.into_values().collect();
	out.sort_by(|a, b| {
		b.count
			.cmp(&a.count)
			.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
			.then_with(|| a.key.cmp(&b.key))
	});
	out
}

/// Whether the graph is currently in a filtered (flattened) commit list view.
pub fn is_filtered_view<S: std::hash::BuildHasher>(
	author_filter: &std::collections::HashSet<String, S>,
	search_mode: SearchMode,
	search_active: bool,
) -> bool {
	!author_filter.is_empty() || (search_mode == SearchMode::Filter && search_active)
}

/// Indices into `commits` that pass the active author filter and (when
/// `search_mode == SearchMode::Filter && search_active`) commit search hits.
///
/// `search_hits` must be sorted ascending (as produced by a linear scan over
/// `commits`).
pub fn visible_commit_indices<S: std::hash::BuildHasher>(
	commits: &[Commit],
	author_filter: &std::collections::HashSet<String, S>,
	search_hits: &[usize],
	search_mode: SearchMode,
	search_active: bool,
) -> Vec<usize> {
	let filter_search = search_mode == SearchMode::Filter && search_active;
	let filter_authors = !author_filter.is_empty();
	commits
		.iter()
		.enumerate()
		.filter(|(idx, commit)| {
			if filter_authors && !is_by(author_filter, commit) {
				return false;
			}
			if filter_search && search_hits.binary_search(idx).is_err() {
				return false;
			}
			true
		})
		.map(|(idx, _)| idx)
		.collect()
}

/// Lane geometry for a list of commits, row for row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
	/// One entry per commit.
	pub rows:  Vec<Row>,
	/// The widest row's lane count (the graph column width in lanes).
	pub width: u16,
}

/// One row's node and segments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
	/// The commit's lane.
	pub lane:     u16,
	/// The commit node's color index (`0..PALETTE_LEN`).
	pub color:    u8,
	/// Lines drawn in this row's band.
	pub segments: Vec<Segment>,
	/// First commit of a same-author run in its lane: draws the author
	/// avatar instead of a plain dot.
	pub avatar:   bool,
	/// More than one parent.
	pub merge:    bool,
}

/// A line within a row band from one lane point to another; between
/// different lanes it runs level at the node's height ([`Y::Mid`]) and turns
/// into the other lane with a rounded corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
	/// Start lane.
	pub from:   u16,
	/// Start height.
	pub from_y: Y,
	/// End lane.
	pub to:     u16,
	/// End height.
	pub to_y:   Y,
	/// Color index.
	pub color:  u8,
	/// Dashed connector (stash, WIP or merge-conflict edge).
	#[serde(default)]
	pub dashed: bool,
}

/// A height within a row band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Y {
	/// The band's top edge.
	Top,
	/// The node's center.
	Mid,
	/// The band's bottom edge.
	Bottom,
}

/// A lane while walking the rows: the commit it runs down to.
#[derive(Clone, Copy, Debug)]
struct Lane<'a> {
	/// The id the lane expects next.
	target: &'a str,
	/// Identity of the last commit drawn in the lane (avatar runs); `None`
	/// for a lane opened by a merge, stash, or synthetic node.
	author: Option<&'a str>,
	/// Whether the lane's connector draws dashed.
	dashed: bool,
}

/// Index of `commits[current]`'s first parent (`parents[0]`), if loaded.
#[must_use]
pub fn first_parent_index(commits: &[Commit], current: usize) -> Option<usize> {
	let parent = commits.get(current)?.parents.first()?;
	commits.iter().position(|c| c.id == *parent)
}

/// Index of `commits[current]`'s first non-stash child in graph order,
/// falling back to the last child if every child is a stash commit.
#[must_use]
pub fn first_child_index(commits: &[Commit], stashes: &[Stash], current: usize) -> Option<usize> {
	let target = commits.get(current)?.id.as_str();
	let mut fallback = None;
	for (i, commit) in commits.iter().enumerate() {
		if i == current || !commit.parents.iter().any(|p| p == target) {
			continue;
		}
		if !stashes.iter().any(|s| s.target == commit.id) {
			return Some(i);
		}
		fallback = Some(i);
	}
	fallback
}

/// The target commit id of the checked-out branch's configured upstream, if
/// present in `snap`.
#[must_use]
pub fn head_upstream_oid(snap: &Snapshot) -> Option<&str> {
	let current = snap.branches.iter().find(|b| b.current)?;
	let upstream = current.upstream.as_deref()?;
	snap
		.branches
		.iter()
		.find(|b| b.name == upstream && b.remote.is_some())
		.or_else(|| snap.branches.iter().find(|b| b.name == upstream))
		.map(|b| b.target.as_str())
}

/// Reservation metadata for a commit expected by one or more active lanes.
#[derive(Clone, Copy, Debug)]
struct Reservation {
	/// Preferred lane for the commit when its row arrives.
	lane:            usize,
	/// Whether a merge commit already references this commit as a parent
	/// (protects the branch's lane from first-parent conflict-stealing).
	has_merge_child: bool,
}

/// Lays out `commits` (children before parents, as `git log` lists them);
/// `head` is the checked-out commit id, whose first-parent chain is pinned
/// to lane 0 even when other branches have newer commits.
pub fn layout(commits: &[Commit], head: Option<&str>) -> Layout {
	layout_with_pin(commits, None, head)
}

/// Lays out `commits` (children before parents, as `git log` lists them).
///
/// Traces the `parents[0]` first-parent chain of `pinned` (falling back to
/// `head` when `pinned` is unset or absent from `commits`) and reserves
/// lane 0 along that entire chain.
pub fn layout_with_pin(commits: &[Commit], pinned: Option<&str>, head: Option<&str>) -> Layout {
	let entries: Vec<Entry<'_>> = commits
		.iter()
		.map(|commit| Entry {
			id:      commit.id.as_str(),
			parents: commit.parents.iter().map(String::as_str).collect(),
			author:  Some(identity(commit)),
			dashed:  false,
			pin:     false,
		})
		.collect();
	layout_entries_with_pin(&entries, pinned, head)
}

/// Lays out display rows (synthetic WIP/conflict/warning nodes, inline
/// stashes, and real commits), preserving dashed edges and pinning `head`'s
/// first-parent chain (plus any `pin` entries) to lane 0.
pub fn layout_entries(entries: &[Entry<'_>], head: Option<&str>) -> Layout {
	layout_entries_with_pin(entries, None, head)
}

/// Lays out display rows with an optional pinned branch chain on lane 0.
///
/// Traces the `parents[0]` first-parent chain of `pinned` (falling back to
/// `head` when `pinned` is unset or absent from `entries`) and reserves
/// lane 0 along that chain plus any explicit `pin` entries.
pub fn layout_entries_with_pin(
	entries: &[Entry<'_>],
	pinned: Option<&str>,
	head: Option<&str>,
) -> Layout {
	let _span = tracing::debug_span!("graph_layout", rows = entries.len()).entered();
	let primary = pinned
		.filter(|id| entries.iter().any(|e| e.id == *id))
		.or(head);
	let (trunk, trunk_set) = trunk_entries(entries, primary);
	let trunk_end = trunk.iter().rposition(|&on| on);
	let mut lanes: Vec<Option<Lane<'_>>> = Vec::new();
	let mut reservations: HashMap<&str, Reservation> = HashMap::default();
	let mut rows = Vec::with_capacity(entries.len());
	let mut width = 0;
	for (r, entry) in entries.iter().enumerate() {
		let reserved = usize::from(trunk_end.is_some_and(|end| r <= end));
		let above = lanes.len();
		let row = place(&mut lanes, &mut reservations, &trunk_set, entry, trunk[r], reserved);
		width = width
			.max(above)
			.max(lanes.len())
			.max(usize::from(row.lane) + 1);
		rows.push(row);
	}
	Layout { rows, width: lane_index(width) }
}

/// Lays out one row: picks the node's lane, collects the segments crossing
/// the band and updates `lanes` and `reservations` to what the next row sees.
fn place<'a>(
	lanes: &mut Vec<Option<Lane<'a>>>,
	reservations: &mut HashMap<&'a str, Reservation>,
	trunk_set: &HashSet<&'a str>,
	entry: &Entry<'a>,
	pinned: bool,
	reserved: usize,
) -> Row {
	let id = entry.id;
	let reservation = reservations.remove(id);
	let lane = node_lane(lanes, id, pinned, reserved, reservation);
	if lanes.len() <= lane {
		lanes.resize(lane + 1, None);
	}
	let mut segments = Vec::with_capacity(lanes.len() + entry.parents.len());
	let mut previous = None;
	for (i, slot) in lanes.iter_mut().enumerate() {
		let Some(l) = slot else { continue };
		if l.target == id {
			segments.push(segment(i, Y::Top, lane, Y::Mid, i, l.dashed));
			if i == lane {
				previous = l.author;
			}
			*slot = None;
		} else {
			segments.push(segment(i, Y::Top, i, Y::Bottom, i, l.dashed));
		}
	}
	let is_merge = entry.parents.len() > 1;
	if let Some((&first, rest)) = entry.parents.split_first() {
		lanes[lane] = Some(Lane { target: first, author: entry.author, dashed: entry.dashed });
		segments.push(segment(lane, Y::Mid, lane, Y::Bottom, lane, entry.dashed));
		if trunk_set.contains(first) {
			let prev_merge = reservations.get(first).is_some_and(|r| r.has_merge_child);
			reservations.insert(first, Reservation {
				lane:            0,
				has_merge_child: is_merge || prev_merge,
			});
		} else if let Some(existing) = reservations.get_mut(first) {
			// First-parent conflict-stealing: move an unmerged parent's
			// reservation leftward when a first-parent edge arrives from a
			// lower lane, while preserving merge-child lane ownership.
			if existing.lane > lane && !existing.has_merge_child {
				existing.lane = lane;
			}
			existing.has_merge_child |= is_merge;
		} else {
			reservations.insert(first, Reservation { lane, has_merge_child: is_merge });
		}
		for &parent in rest {
			let to = lanes
				.iter()
				.position(|l| l.is_some_and(|l| l.target == parent))
				.unwrap_or_else(|| {
					let to = free_lane(lanes, lane + 1);
					lanes[to] = Some(Lane { target: parent, author: None, dashed: entry.dashed });
					to
				});
			if let Some(l) = &mut lanes[to] {
				l.dashed &= entry.dashed;
			}
			let out = segment(lane, Y::Mid, to, Y::Bottom, to, entry.dashed);
			if !segments.iter().any(|s| {
				s.from == out.from && s.from_y == out.from_y && s.to == out.to && s.to_y == out.to_y
			}) {
				segments.push(out);
			}
			let preferred = if trunk_set.contains(parent) { 0 } else { to };
			let res = reservations
				.entry(parent)
				.or_insert(Reservation { lane: preferred, has_merge_child: true });
			res.has_merge_child = true;
		}
	}
	while lanes.pop_if(|l| l.is_none()).is_some() {}
	Row {
		lane: lane_index(lane),
		color: color(lane),
		segments,
		avatar: entry.author.is_some() && previous != entry.author,
		merge: is_merge,
	}
}

/// The node's lane: lane 0 for a trunk commit (unless lane 0 is busy with
/// another commit, which only a list out of topological order causes), else
/// its reserved lane when still targeting `id`, else the leftmost lane
/// expecting it, else the leftmost free lane from `reserved`.
fn node_lane(
	lanes: &mut Vec<Option<Lane<'_>>>,
	id: &str,
	pinned: bool,
	reserved: usize,
	reservation: Option<Reservation>,
) -> usize {
	if pinned
		&& lanes
			.first()
			.is_none_or(|l| l.is_none_or(|l| l.target == id))
	{
		return 0;
	}
	if let Some(res) = reservation
		&& lanes
			.get(res.lane)
			.is_some_and(|l| l.is_some_and(|l| l.target == id))
	{
		return res.lane;
	}
	lanes
		.iter()
		.position(|l| l.is_some_and(|l| l.target == id))
		.unwrap_or_else(|| free_lane(lanes, reserved))
}

/// The leftmost free lane at or after `start`, growing `lanes` to hold it.
fn free_lane(lanes: &mut Vec<Option<Lane<'_>>>, start: usize) -> usize {
	let at = (start..lanes.len())
		.find(|&i| lanes[i].is_none())
		.unwrap_or_else(|| lanes.len().max(start));
	if lanes.len() <= at {
		lanes.resize(at + 1, None);
	}
	at
}

/// Which rows are pinned to lane 0: explicit `pin` entries and `primary`'s
/// first-parent chain (within the list), plus the set of their ids.
fn trunk_entries<'a>(
	entries: &[Entry<'a>],
	primary: Option<&str>,
) -> (Vec<bool>, HashSet<&'a str>) {
	let mut on = vec![false; entries.len()];
	let mut set = HashSet::default();
	for (i, entry) in entries.iter().enumerate() {
		if entry.pin {
			on[i] = true;
			set.insert(entry.id);
		}
	}
	let Some(primary) = primary else {
		return (on, set);
	};
	let index: HashMap<&str, usize> = entries.iter().enumerate().map(|(i, e)| (e.id, i)).collect();
	let mut next = index.get(primary).copied();
	while let Some(i) = next.filter(|&i| !on[i]) {
		on[i] = true;
		set.insert(entries[i].id);
		next = entries[i]
			.parents
			.first()
			.and_then(|p| index.get(p))
			.copied();
	}
	(on, set)
}

/// Who a commit counts as for avatar runs: the email, or the name without
/// one.
fn identity(commit: &Commit) -> &str {
	if commit.email.is_empty() {
		&commit.author
	} else {
		&commit.email
	}
}

/// A segment between two lane points, colored like lane `color_of`.
fn segment(from: usize, from_y: Y, to: usize, to_y: Y, color_of: usize, dashed: bool) -> Segment {
	Segment {
		from: lane_index(from),
		from_y,
		to: lane_index(to),
		to_y,
		color: color(color_of),
		dashed,
	}
}

/// The palette index of `lane`.
fn color(lane: usize) -> u8 {
	u8::try_from(lane % usize::from(PALETTE_LEN)).unwrap_or(0)
}

/// `lane` as stored in a [`Row`] (saturating; no real graph is that wide).
fn lane_index(lane: usize) -> u16 {
	u16::try_from(lane).unwrap_or(u16::MAX)
}

// ------------------------------------------------------------ scroll markers

/// Semantic marker categories placed along the commit graph minimap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphMarkerType {
	/// Stash entries.
	Stash,
	/// Remote-tracking branch tips.
	Remote,
	/// Local branch tips.
	Local,
	/// Linked worktrees and checkouts.
	Worktree,
	/// Active search matches.
	SearchMatch,
	/// Pinned default branch tip.
	Pinned,
	/// Checked-out branch or working tree.
	CheckedOut,
	/// Current `HEAD` commit.
	Head,
	/// Currently selected commit(s).
	Selected,
}

/// Draw priority for [`GraphMarkerType`]: lowest priority first, `Head` and
/// `Selected` last on top.
pub const MARKER_DRAW_ORDER: [GraphMarkerType; 9] = [
	GraphMarkerType::Stash,
	GraphMarkerType::Remote,
	GraphMarkerType::Local,
	GraphMarkerType::Worktree,
	GraphMarkerType::SearchMatch,
	GraphMarkerType::Pinned,
	GraphMarkerType::CheckedOut,
	GraphMarkerType::Head,
	GraphMarkerType::Selected,
];

/// One semantic marker placed at a row index in the commit graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphMarker {
	/// Virtual item row index (`0..total_rows`).
	pub row:  usize,
	/// Semantic marker kind.
	pub kind: GraphMarkerType,
}

// ------------------------------------------------------------------ timeline

/// Relative calendar-period bucket for timeline dividers and floating headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimelineBucket {
	/// Same calendar day as `now` (or newer).
	Today,
	/// Previous calendar day relative to `now`.
	Yesterday,
	/// Earlier in the same Monday–Sunday week as `now`.
	ThisWeek,
	/// The Monday–Sunday week preceding `now`'s week.
	LastWeek,
	/// Earlier in the same calendar month as `now`.
	ThisMonth,
	/// The calendar month preceding `now`'s month.
	LastMonth,
	/// An earlier calendar month within the last 12 months (`Month YYYY`).
	MonthYear {
		/// Calendar year.
		year:  i16,
		/// Calendar month (`1..=12`).
		month: i8,
	},
	/// A calendar year 12 or more months ago (`YYYY`).
	Year(i16),
}

/// Classifies Unix timestamp `commit_secs` relative to `now_secs` in timezone
/// `tz`.
pub fn timeline_bucket(commit_secs: i64, now_secs: i64, tz: &TimeZone) -> TimelineBucket {
	let Ok(commit_ts) = Timestamp::from_second(commit_secs) else {
		return TimelineBucket::Today;
	};
	let Ok(now_ts) = Timestamp::from_second(now_secs) else {
		return TimelineBucket::Today;
	};
	let at = commit_ts.to_zoned(tz.clone()).date();
	let today = now_ts.to_zoned(tz.clone()).date();
	if at >= today {
		return TimelineBucket::Today;
	}
	let yesterday = today.checked_sub(1.days()).unwrap_or(today);
	if at == yesterday {
		return TimelineBucket::Yesterday;
	}
	let back = i64::from(today.weekday().to_monday_zero_offset());
	let this_week_start = today.checked_sub(back.days()).unwrap_or(today);
	if at >= this_week_start {
		return TimelineBucket::ThisWeek;
	}
	let last_week_start = this_week_start
		.checked_sub(7.days())
		.unwrap_or(this_week_start);
	if at >= last_week_start {
		return TimelineBucket::LastWeek;
	}
	if at.year() == today.year() && at.month() == today.month() {
		return TimelineBucket::ThisMonth;
	}
	let (prev_year, prev_month) = if today.month() == 1 {
		(today.year() - 1, 12)
	} else {
		(today.year(), today.month() - 1)
	};
	if at.year() == prev_year && at.month() == prev_month {
		return TimelineBucket::LastMonth;
	}
	let months_diff = (i32::from(today.year()) - i32::from(at.year())) * 12
		+ (i32::from(today.month()) - i32::from(at.month()));
	if months_diff < 12 {
		TimelineBucket::MonthYear { year: at.year(), month: at.month() }
	} else {
		TimelineBucket::Year(at.year())
	}
}

/// Computes one [`TimelineBucket`] per commit in `commits`.
pub fn timeline_buckets(commits: &[Commit], now_secs: i64, tz: &TimeZone) -> Vec<TimelineBucket> {
	commits
		.iter()
		.map(|c| timeline_bucket(c.time, now_secs, tz))
		.collect()
}

/// Marks bucket transitions across `buckets`: index `0` is always `None`
/// (the sticky header displays it); every subsequent row whose bucket differs
/// from the preceding row gets `Some(bucket)`.
pub fn timeline_dividers(buckets: &[TimelineBucket]) -> Vec<Option<TimelineBucket>> {
	let mut out = Vec::with_capacity(buckets.len());
	for (i, &bucket) in buckets.iter().enumerate() {
		if i > 0 && bucket != buckets[i - 1] {
			out.push(Some(bucket));
		} else {
			out.push(None);
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use std::time::Instant;

	use super::*;

	/// A commit by `a@x` with `parents`.
	fn c(id: &str, parents: &[&str]) -> Commit {
		by(id, parents, "a@x")
	}

	/// A commit by `email` with `parents`.
	fn by(id: &str, parents: &[&str], email: &str) -> Commit {
		Commit {
			id:         id.to_owned(),
			subject:    String::new(),
			summary:    String::new(),
			author:     email.to_owned(),
			email:      email.to_owned(),
			time:       0,
			parents:    parents.iter().map(|&p| p.to_owned()).collect(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		}
	}

	/// Shorthand solid segment.
	fn s(from: u16, from_y: Y, to: u16, to_y: Y, color: u8) -> Segment {
		Segment { from, from_y, to, to_y, color, dashed: false }
	}

	/// Shorthand dashed segment.
	fn sd(from: u16, from_y: Y, to: u16, to_y: Y, color: u8) -> Segment {
		Segment { from, from_y, to, to_y, color, dashed: true }
	}

	/// The node lane of every row.
	fn lanes(layout: &Layout) -> Vec<u16> {
		layout.rows.iter().map(|r| r.lane).collect()
	}

	/// Checks that each row's bottom edge meets the next row's top edge in
	/// the same lanes, and that everything fits `width`.
	fn assert_continuous(layout: &Layout) {
		let edge = |row: &Row, y: Y| {
			let mut v: Vec<u16> = row
				.segments
				.iter()
				.filter_map(|s| {
					if y == Y::Top && s.from_y == Y::Top {
						Some(s.from)
					} else if y == Y::Bottom && s.to_y == Y::Bottom {
						Some(s.to)
					} else {
						None
					}
				})
				.collect();
			v.sort_unstable();
			v.dedup();
			v
		};
		assert!(edge(&layout.rows[0], Y::Top).is_empty());
		for [a, b] in layout.rows.array_windows() {
			assert_eq!(edge(a, Y::Bottom), edge(b, Y::Top));
		}
		for row in &layout.rows {
			assert!(row.lane < layout.width);
			assert!(
				row.segments
					.iter()
					.all(|s| s.from < layout.width && s.to < layout.width)
			);
		}
	}

	#[test]
	fn linear_chain_stays_in_lane_zero() {
		let commits = [c("c", &["b"]), c("b", &["a"]), c("a", &[])];
		for head in [Some("c"), None] {
			let l = layout(&commits, head);
			assert_eq!(lanes(&l), [0, 0, 0]);
			assert_eq!(l.width, 1);
			assert_eq!(l.rows[0].segments, [s(0, Y::Mid, 0, Y::Bottom, 0)]);
			assert_eq!(l.rows[1].segments, [
				s(0, Y::Top, 0, Y::Mid, 0),
				s(0, Y::Mid, 0, Y::Bottom, 0)
			]);
			assert_eq!(l.rows[2].segments, [s(0, Y::Top, 0, Y::Mid, 0)]);
			assert_eq!(l.rows.iter().map(|r| r.avatar).collect::<Vec<_>>(), [true, false, false]);
			assert!(l.rows.iter().all(|r| !r.merge));
		}
	}

	#[test]
	fn merge_opens_a_lane_to_the_right_that_rejoins() {
		let commits = [c("m", &["a", "b"]), c("b", &["r"]), c("a", &["r"]), c("r", &[])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [0, 1, 0, 0]);
		assert_eq!(l.width, 2);
		assert!(l.rows[0].merge);
		assert_eq!(l.rows[0].segments, [
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1)
		]);
		assert_eq!(l.rows[1].segments, [
			s(0, Y::Top, 0, Y::Bottom, 0),
			s(1, Y::Top, 1, Y::Mid, 1),
			s(1, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.rows[1].color, 1);
		// The merge lane opened without an author: its first commit shows one.
		assert!(l.rows[1].avatar);
		assert_eq!(l.rows[3].segments, [s(0, Y::Top, 0, Y::Mid, 0), s(1, Y::Top, 0, Y::Mid, 1)]);
		assert_continuous(&l);
	}

	#[test]
	fn head_trunk_keeps_lane_zero_under_newer_branches() {
		let commits = [c("f2", &["f1"]), c("f1", &["r"]), c("h", &["r"]), c("r", &[])];
		let pinned = layout(&commits, Some("h"));
		assert_eq!(lanes(&pinned), [1, 1, 0, 0]);
		assert_eq!(pinned.rows[3].segments, [s(0, Y::Top, 0, Y::Mid, 0), s(1, Y::Top, 0, Y::Mid, 1)]);
		assert_continuous(&pinned);
		let free = layout(&commits, None);
		assert_eq!(lanes(&free), [0, 0, 1, 0]);
		assert_continuous(&free);
	}

	#[test]
	fn branches_sharing_a_parent_elbow_into_its_node() {
		let commits = [c("x", &["p"]), c("y", &["p"]), c("z", &["p"]), c("p", &[])];
		let l = layout(&commits, Some("x"));
		assert_eq!(lanes(&l), [0, 1, 2, 0]);
		assert_eq!(l.rows[3].segments, [
			s(0, Y::Top, 0, Y::Mid, 0),
			s(1, Y::Top, 0, Y::Mid, 1),
			s(2, Y::Top, 0, Y::Mid, 2),
		]);
		assert_eq!(l.width, 3);
		assert_continuous(&l);
	}

	#[test]
	fn octopus_merge_fans_out_one_lane_per_parent() {
		let commits =
			[c("m", &["a", "b", "c"]), c("c", &["r"]), c("b", &["r"]), c("a", &["r"]), c("r", &[])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [0, 2, 1, 0, 0]);
		assert!(l.rows[0].merge);
		assert_eq!(l.rows[0].segments, [
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1),
			s(0, Y::Mid, 2, Y::Bottom, 2),
		]);
		assert_eq!(l.width, 3);
		assert_continuous(&l);
	}

	#[test]
	fn merge_parent_already_expected_joins_that_lane() {
		// `b` is expected by lane 1 (tip `t`) when `m` merges it.
		let commits = [c("t", &["b"]), c("m", &["a", "b"]), c("b", &["a"]), c("a", &[])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [1, 0, 1, 0]);
		assert_eq!(l.rows[1].segments, [
			s(1, Y::Top, 1, Y::Bottom, 1),
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.width, 2);
		assert_continuous(&l);
	}

	#[test]
	fn missing_parents_run_to_the_bottom_edge() {
		let commits = [c("m", &["gone1", "gone2"]), c("d", &["gone3"])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [0, 2]);
		assert_eq!(l.rows[1].segments, [
			s(0, Y::Top, 0, Y::Bottom, 0),
			s(1, Y::Top, 1, Y::Bottom, 1),
			s(2, Y::Mid, 2, Y::Bottom, 2),
		]);
		assert_eq!(l.width, 3);
		assert_continuous(&l);
	}

	#[test]
	fn freed_lanes_are_reused() {
		let commits = [
			c("m2", &["m1", "f2"]),
			c("f2", &["m1"]),
			c("m1", &["a", "f1"]),
			c("f1", &["a"]),
			c("a", &[]),
			c("orphan", &[]),
		];
		let l = layout(&commits, Some("m2"));
		assert_eq!(lanes(&l), [0, 1, 0, 1, 0, 0]);
		// `f2`'s lane ends in `m1`, whose merge reopens lane 1 for `f1`.
		assert_eq!(l.rows[2].segments, [
			s(0, Y::Top, 0, Y::Mid, 0),
			s(1, Y::Top, 0, Y::Mid, 1),
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.rows[5].segments, []);
		assert_eq!(l.width, 2);
		assert_continuous(&l);
	}

	#[test]
	fn avatars_mark_same_author_runs_per_lane() {
		let commits = [
			by("c3", &["c2"], "ann"),
			by("c2", &["c1"], "ann"),
			by("c1", &["c0"], "bob"),
			by("c0", &[], "ann"),
		];
		let l = layout(&commits, Some("c3"));
		assert_eq!(l.rows.iter().map(|r| r.avatar).collect::<Vec<_>>(), [true, false, true, true]);
	}

	/// A branchy history, newest first: `branches` concurrent branches
	/// with a merge every few commits; HEAD is branch 0's tip.
	fn synthetic(n: usize, branches: usize) -> (Vec<Commit>, String) {
		let mut heads: Vec<Option<String>> = vec![None; branches];
		let mut commits = Vec::with_capacity(n);
		let mut seed = 0x2545_f491_u64;
		for i in 0..n {
			seed = seed
				.wrapping_mul(6_364_136_223_846_793_005)
				.wrapping_add(1_442_695_040_888_963_407);
			let pick = usize::try_from(seed >> 33).unwrap_or(0);
			let b = pick % branches;
			let id = format!("{i:040x}");
			let mut parents: Vec<&str> = heads[b].as_deref().into_iter().collect();
			let other = (pick / branches) % branches;
			if pick % 7 == 0 && other != b {
				parents.extend(heads[other].as_deref());
			}
			let email = if pick % 3 == 0 { "ann" } else { "bob" };
			commits.push(by(&id, &parents, email));
			heads[b] = Some(id);
		}
		commits.reverse();
		let head = heads[0].clone().unwrap_or_default();
		(commits, head)
	}

	#[test]
	fn pinned_branch_reserves_lane_zero_over_newer_head() {
		let commits = [
			c("feat2", &["feat1"]),
			c("feat1", &["base"]),
			c("main2", &["main1"]),
			c("main1", &["base"]),
			c("base", &[]),
		];
		// Pinning `main2` keeps main2 -> main1 -> base on column 0 while
		// newer HEAD (`feat2`) runs on column 1.
		let pinned = layout_with_pin(&commits, Some("main2"), Some("feat2"));
		assert_eq!(lanes(&pinned), [1, 1, 0, 0, 0]);
		assert_continuous(&pinned);

		// Missing pinned id falls back to HEAD (`feat2`).
		let fallback = layout_with_pin(&commits, Some("missing"), Some("feat2"));
		assert_eq!(lanes(&fallback), [0, 0, 1, 1, 0]);
		assert_continuous(&fallback);
	}

	#[test]
	fn pinned_branch_keeps_first_parent_chain_across_merges() {
		// `m2` merges `side` into `m1`; `m2`'s first-parent chain is
		// `m2 -> m1 -> root`, all on column 0 while `side` and `feat` stay
		// off column 0.
		let commits = [
			c("feat", &["m2"]),
			c("m2", &["m1", "side"]),
			c("side", &["root"]),
			c("m1", &["root"]),
			c("root", &[]),
		];
		let l = layout_with_pin(&commits, Some("m2"), Some("feat"));
		assert_eq!(lanes(&l), [1, 0, 1, 0, 0]);
		assert_continuous(&l);
	}

	#[test]
	fn first_parent_conflict_steals_left_unless_parent_has_merge_child() {
		// Without a merge child: `a` at lane 2 reserves `p`, then lane 1
		// frees up at `c0` and `b` at lane 1 steals `p` leftward to lane 1.
		let steal = [
			c("h", &["h0"]),
			c("c", &["c0"]),
			c("a", &["p"]),
			c("c0", &[]),
			c("b", &["p"]),
			c("p", &[]),
			c("h0", &[]),
		];
		let l = layout_with_pin(&steal, Some("h"), Some("h"));
		assert_eq!(lanes(&l), [0, 1, 2, 1, 1, 1, 0]);
		assert_continuous(&l);

		// With a merge child: `a` (merge) at lane 2 marks `p` as having a
		// merge child, so `b` at lane 1 does not steal `p`'s lane.
		let keep = [
			c("h", &["h0"]),
			c("c", &["c0"]),
			c("a", &["p", "other"]),
			c("c0", &[]),
			c("b", &["p"]),
			c("other", &[]),
			c("p", &[]),
			c("h0", &[]),
		];
		let l = layout_with_pin(&keep, Some("h"), Some("h"));
		assert_eq!(lanes(&l), [0, 1, 2, 1, 1, 3, 2, 0]);
		assert_continuous(&l);
	}

	#[test]
	fn synthetic_history_stays_continuous() {
		let (commits, head) = synthetic(5_000, 8);
		let l = layout(&commits, Some(&head));
		assert_continuous(&l);
		let pinned = l.rows.iter().zip(&commits).filter(|(_, c)| c.id == head);
		assert!(pinned.into_iter().all(|(r, _)| r.lane == 0));
		assert!(l.width >= 8 && l.width < 64, "{}", l.width);

		// Pinning an older non-HEAD branch keeps its entire first-parent
		// chain on column 0 while maintaining full segment continuity.
		let pin_tip = commits[commits.len() / 5].id.clone();
		let p = layout_with_pin(&commits, Some(&pin_tip), Some(&head));
		assert_continuous(&p);
		let mut cur = Some(pin_tip.as_str());
		let index: HashMap<&str, usize> = commits
			.iter()
			.enumerate()
			.map(|(i, c)| (c.id.as_str(), i))
			.collect();
		while let Some(id) = cur {
			let i = index[id];
			assert_eq!(p.rows[i].lane, 0, "pinned chain commit at row {i} must stay in lane 0");
			cur = commits[i]
				.parents
				.first()
				.map(String::as_str)
				.filter(|p_id| index.contains_key(p_id));
		}
	}

	#[test]
	fn wip_node_type_follows_exact_precedence() {
		assert_eq!(wip_node_type(false, true, 2, true), None);
		assert_eq!(wip_node_type(true, true, 1, true), Some(WipNodeType::MergeConflict));
		assert_eq!(wip_node_type(true, false, 1, true), Some(WipNodeType::WorkDirChanges));
		assert_eq!(wip_node_type(true, true, 0, false), Some(WipNodeType::WorkDirChanges));
		assert_eq!(wip_node_type(true, false, 0, true), Some(WipNodeType::WorkDirChanges));
		assert_eq!(wip_node_type(true, false, 0, false), None);
	}

	#[test]
	fn wip_parents_compacts_head_and_incoming_for_a_conflict() {
		assert_eq!(wip_parents(WipNodeType::MergeConflict, Some("h"), Some("m")), vec!["h", "m"]);
		// Deduplicates equal head and incoming SHAs, drops missing/empty entries.
		assert_eq!(wip_parents(WipNodeType::MergeConflict, Some("h"), Some("h")), vec!["h"]);
		assert_eq!(wip_parents(WipNodeType::MergeConflict, Some("h"), None), vec!["h"]);
		assert_eq!(wip_parents(WipNodeType::MergeConflict, None, Some("m")), vec!["m"]);
		// Ordinary WIP only connects to HEAD.
		assert_eq!(wip_parents(WipNodeType::WorkDirChanges, Some("h"), Some("m")), vec!["h"]);
	}

	#[test]
	fn inline_stashes_interleave_above_base_with_dashed_edges() {
		let commits = [c("c3", &["c2"]), c("c2", &["c1"]), c("c1", &[])];
		let stashes = [
			Stash {
				index:   0,
				message: "WIP on main: latest".into(),
				target:  "s0".into(),
				base:    "c2".into(),
				time:    20,
			},
			Stash {
				index:   1,
				message: "WIP on main: older".into(),
				target:  "s1".into(),
				base:    "c2".into(),
				time:    10,
			},
			Stash {
				index:   2,
				message: "unloaded base".into(),
				target:  "s2".into(),
				base:    "missing".into(),
				time:    5,
			},
		];
		let display = interleave_stashes(&commits, &stashes);
		assert_eq!(display, [
			DisplayRow::Commit(0),
			DisplayRow::Stash(0),
			DisplayRow::Stash(1),
			DisplayRow::Commit(1),
			DisplayRow::Commit(2),
		]);

		let entries: Vec<Entry<'_>> = display
			.iter()
			.map(|&row| match row {
				DisplayRow::Stash(si) => Entry {
					id:      stashes[si].target.as_str(),
					parents: vec![stashes[si].base.as_str()],
					author:  None,
					dashed:  true,
					pin:     false,
				},
				DisplayRow::Commit(ci) => Entry {
					id:      commits[ci].id.as_str(),
					parents: commits[ci].parents.iter().map(String::as_str).collect(),
					author:  Some(identity(&commits[ci])),
					dashed:  false,
					pin:     false,
				},
			})
			.collect();
		let l = layout_entries(&entries, Some("c3"));
		assert_eq!(lanes(&l), [0, 1, 2, 0, 0]);
		// Both stashes emit dashed edges down to `c2`, which stays on lane 0.
		assert_eq!(l.rows[1].segments, [
			s(0, Y::Top, 0, Y::Bottom, 0),
			sd(1, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.rows[2].segments, [
			s(0, Y::Top, 0, Y::Bottom, 0),
			sd(1, Y::Top, 1, Y::Bottom, 1),
			sd(2, Y::Mid, 2, Y::Bottom, 2),
		]);
		assert_eq!(l.rows[3].segments, [
			s(0, Y::Top, 0, Y::Mid, 0),
			sd(1, Y::Top, 0, Y::Mid, 1),
			sd(2, Y::Top, 0, Y::Mid, 2),
			s(0, Y::Mid, 0, Y::Bottom, 0),
		]);
		assert!(!l.rows[1].avatar && !l.rows[2].avatar);
		assert_continuous(&l);
	}

	#[test]
	fn merge_conflict_connects_head_and_incoming_with_dashed_edges() {
		let commits = [c("m", &["r"]), c("h", &["r"]), c("r", &[])];
		let parents = wip_parents(WipNodeType::MergeConflict, Some("h"), Some("m"));
		let mut entries =
			vec![Entry { id: "__wip__", parents, author: None, dashed: true, pin: true }];
		entries.extend(commits.iter().map(|commit| Entry {
			id:      commit.id.as_str(),
			parents: commit.parents.iter().map(String::as_str).collect(),
			author:  Some(identity(commit)),
			dashed:  false,
			pin:     false,
		}));
		let l = layout_entries(&entries, Some("h"));
		assert_eq!(lanes(&l), [0, 1, 0, 0]);
		// Synthetic node connects to both HEAD (lane 0) and MERGE_HEAD (lane 1)
		// via dashed edges.
		assert_eq!(l.rows[0].segments, [
			sd(0, Y::Mid, 0, Y::Bottom, 0),
			sd(0, Y::Mid, 1, Y::Bottom, 1),
		]);
		// Incoming commit receives a dashed top segment and continues solid down
		// to `r`.
		assert_eq!(l.rows[1].segments, [
			sd(0, Y::Top, 0, Y::Bottom, 0),
			sd(1, Y::Top, 1, Y::Mid, 1),
			s(1, Y::Mid, 1, Y::Bottom, 1),
		]);
		// HEAD receives a dashed top segment and continues solid down to `r`.
		assert_eq!(l.rows[2].segments, [
			sd(0, Y::Top, 0, Y::Mid, 0),
			s(1, Y::Top, 1, Y::Bottom, 1),
			s(0, Y::Mid, 0, Y::Bottom, 0),
		]);
		assert_continuous(&l);
	}

	#[test]
	#[ignore = "timing: run with --release"]
	fn hundred_thousand_commits_under_a_second() {
		let (commits, head) = synthetic(100_000, 12);
		let start = Instant::now();
		let l = layout(&commits, Some(&head));
		let took = start.elapsed();
		assert_eq!(l.rows.len(), 100_000);
		assert!(took.as_secs_f64() < 1.0, "{took:?}");
		eprintln!("100k commits laid out in {took:?}, width {}", l.width);
	}

	fn stash(target: &str, base: &str) -> Stash {
		Stash {
			index:   0,
			message: String::from("WIP"),
			target:  target.to_owned(),
			base:    base.to_owned(),
			time:    0,
		}
	}

	#[test]
	fn first_parent_follows_primary_ancestry_not_merge_side_parents() {
		let commits = [c("m", &["p0", "p1"]), c("p1", &["base"]), c("p0", &["base"]), c("base", &[])];
		assert_eq!(first_parent_index(&commits, 0), Some(2));
		assert_eq!(first_parent_index(&commits, 2), Some(3));
		assert_eq!(first_parent_index(&commits, 3), None);
		assert_eq!(first_parent_index(&commits, 99), None);

		let truncated = [c("tip", &["unloaded"])];
		assert_eq!(first_parent_index(&truncated, 0), None);
	}

	#[test]
	fn first_child_prefers_non_stash_and_falls_back_to_last_stash() {
		let commits = [c("s0", &["base"]), c("c1", &["base"]), c("c2", &["base"]), c("base", &[])];
		let stashes = [stash("s0", "base")];
		// Skips stash `s0` at index 0 and picks first non-stash child `c1` at
		// index 1.
		assert_eq!(first_child_index(&commits, &stashes, 3), Some(1));
		// Tip has no children.
		assert_eq!(first_child_index(&commits, &stashes, 0), None);

		// When all children are stashes, falls back to the last stash child.
		let only_stashes = [c("s1", &["base"]), c("s0", &["base"]), c("base", &[])];
		let all_stashes = [stash("s1", "base"), stash("s0", "base")];
		assert_eq!(first_child_index(&only_stashes, &all_stashes, 2), Some(1));
	}

	#[test]
	fn head_upstream_oid_resolves_configured_remote_tracking_branch() {
		use crate::model::Branch;

		let mut snap = Snapshot {
			branches: vec![
				Branch {
					name:     String::from("main"),
					remote:   None,
					target:   String::from("aaa"),
					upstream: Some(String::from("origin/main")),
					ahead:    1,
					behind:   0,
					gone:     false,
					current:  true,
				},
				Branch {
					name:     String::from("origin/main"),
					remote:   Some(String::from("origin")),
					target:   String::from("bbb"),
					upstream: None,
					ahead:    0,
					behind:   0,
					gone:     false,
					current:  false,
				},
			],
			..Snapshot::default()
		};
		assert_eq!(head_upstream_oid(&snap), Some("bbb"));

		snap.branches[0].upstream = None;
		assert_eq!(head_upstream_oid(&snap), None);
	}

	#[test]
	fn row_stats_constraints_clamp_tukey_outliers() {
		assert_eq!(row_stats_constraints(&[]), RowStatsConstraints { min: 0.0, max: 0.0 });
		assert_eq!(row_stats_constraints(&[7]), RowStatsConstraints { min: 0.0, max: 7.0 });
		assert_eq!(row_stats_constraints(&[40, 10, 30, 20]), RowStatsConstraints {
			min: 10.0,
			max: 40.0,
		});
		// Outlier at 100 raises q3 to 4; iqr = 4 - 2 = 2; median + 1.5*iqr = 3 +
		// 3 = 6.
		let c = row_stats_constraints(&[1, 2, 3, 4, 100]);
		assert_eq!(c.min, 1.0);
		assert_eq!(c.max, 6.0);
		// Sparse non-zero commits (>=75% zeros) must not collapse max to 0.0.
		let sparse = row_stats_constraints(&[0, 0, 0, 0, 100]);
		assert_eq!(sparse, RowStatsConstraints { min: 0.0, max: 100.0 });
		assert_eq!(row_stats_constraints(&[0, 0, 0]), RowStatsConstraints { min: 0.0, max: 0.0 });
	}

	#[test]
	fn column_order_visibility_persistence_and_resize_redistribution() {
		let defaults = crate::settings::GitSettings::default();
		assert_eq!(defaults.graph_columns_order, DEFAULT_COLUMN_ORDER);
		assert_eq!(defaults.graph_columns_visible, [
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		]);
		assert_eq!(defaults.visible_columns(), [
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		]);
		assert!(!defaults.column_visible(GraphColumn::Author));
		assert!(!defaults.column_visible(GraphColumn::Changes));

		// Partial order normalizes to all 7 columns once; drag reorder moves
		// columns.
		assert_eq!(
			normalize_column_order(&[GraphColumn::Sha, GraphColumn::Ref, GraphColumn::Sha]),
			[
				GraphColumn::Sha,
				GraphColumn::Ref,
				GraphColumn::Graph,
				GraphColumn::Message,
				GraphColumn::Author,
				GraphColumn::Changes,
				GraphColumn::Datetime,
			]
		);
		let moved = reorder_columns(&DEFAULT_COLUMN_ORDER, GraphColumn::Sha, GraphColumn::Ref, false);
		assert_eq!(moved[0], GraphColumn::Sha);
		assert_eq!(moved[1], GraphColumn::Ref);
		let moved_after =
			reorder_columns(&DEFAULT_COLUMN_ORDER, GraphColumn::Ref, GraphColumn::Sha, true);
		assert_eq!(moved_after.last(), Some(&GraphColumn::Ref));

		// Persisting order & visibility round-trips and refuses hiding the last
		// column.
		let mut settings = defaults;
		settings.graph_columns_order = moved;
		settings.set_column_visible(GraphColumn::Author, true);
		assert!(settings.column_visible(GraphColumn::Author));
		let json = serde_json::to_string(&settings).unwrap();
		let back: crate::settings::GitSettings = serde_json::from_str(&json).unwrap();
		assert_eq!(back, settings);
		for col in DEFAULT_COLUMN_ORDER {
			settings.set_column_visible(col, false);
		}
		assert_eq!(settings.visible_columns().len(), 1);

		// Resize redistribution: Graph column caps at contentWidth except when
		// last; shrinking `Ref` when `Message` is last never inflates `Message`;
		// last column reserves scrollbar_w; narrow headers collapse to icons.
		let visible = [GraphColumn::Ref, GraphColumn::Graph, GraphColumn::Message];
		let initial = [180.0, 90.0, 420.0];
		let preferred = [180.0, 90.0, 420.0];
		let capped = redistribute_resize(&visible, &initial, &preferred, 1, 260.0, 120.0, 14.0);
		assert_eq!(capped, [180.0, 120.0, 420.0]);
		let shrunk = redistribute_resize(&visible, &initial, &preferred, 0, 100.0, 120.0, 14.0);
		assert_eq!(shrunk, [100.0, 90.0, 420.0]);

		// Narrow-pane `Message` expand tracks 1:1 from 186px with zero dead
		// zone and without crushing trailing `Datetime` / `Sha`.
		let msg_vis = [
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		];
		let narrow_init = [180.0, 60.0, 186.0, 96.0, 78.0];
		let msg_pref = [180.0, 60.0, 420.0, 96.0, 78.0];
		let nudged = redistribute_resize(&msg_vis, &narrow_init, &msg_pref, 2, 200.0, 60.0, 14.0);
		assert_eq!(nudged, [180.0, 60.0, 200.0, 96.0, 78.0]);
		let widened = redistribute_resize(&msg_vis, &narrow_init, &msg_pref, 2, 780.0, 60.0, 14.0);
		assert_eq!(widened, [180.0, 60.0, 780.0, 96.0, 78.0]);
		let narrowed = redistribute_resize(&msg_vis, &msg_pref, &msg_pref, 2, 260.0, 60.0, 14.0);
		assert_eq!(narrowed, [180.0, 60.0, 260.0, 96.0, 78.0]);

		// Growing `Datetime` never crushes trailing `Sha`, and round-trip drag
		// out & back restores exact initial widths.
		let date_wide = redistribute_resize(&msg_vis, &msg_pref, &msg_pref, 3, 180.0, 60.0, 14.0);
		assert_eq!(date_wide, [180.0, 60.0, 420.0, 180.0, 78.0]);
		let date_back = redistribute_resize(&msg_vis, &date_wide, &date_wide, 3, 96.0, 60.0, 14.0);
		assert_eq!(date_back, msg_pref);
		let ref_wide = redistribute_resize(&msg_vis, &narrow_init, &msg_pref, 0, 260.0, 60.0, 14.0);
		assert_eq!(ref_wide, [260.0, 60.0, 186.0, 96.0, 78.0]);
		let ref_back = redistribute_resize(&msg_vis, &ref_wide, &msg_pref, 0, 180.0, 60.0, 14.0);
		assert_eq!(ref_back, narrow_init);
		assert_eq!(GraphColumn::Graph.max_width(true, 120.0), f32::MAX);
		assert_eq!(GraphColumn::Sha.effective_min_width(true, 120.0, 14.0), 64.0);
		assert!(GraphColumn::Author.should_collapse_header(55.0, false, 120.0, 14.0));
		assert!(!GraphColumn::Author.should_collapse_header(56.0, false, 120.0, 14.0));
	}

	#[test]
	fn author_and_search_filtering() {
		let mut c0 = by("a", &["b"], "ada@example.com");
		c0.author = String::from("Ada");
		let mut c1 = by("b", &["c"], "bob@example.com");
		c1.author = String::from("Bob");
		let mut c2 = by("c", &[], "ADA@example.com");
		c2.author = String::from("Ada");
		let commits = [c0, c1, c2];

		let authors = unique_authors(&commits);
		assert_eq!(authors.len(), 2);
		assert_eq!(authors[0].key, "ada@example.com");
		assert_eq!(authors[0].count, 2);
		assert_eq!(authors[1].key, "bob@example.com");
		assert_eq!(authors[1].count, 1);

		let mut filter = HashSet::default();
		filter.insert(String::from("ada@example.com"));
		assert!(is_filtered_view(&filter, SearchMode::Normal, false));
		assert_eq!(visible_commit_indices(&commits, &filter, &[], SearchMode::Normal, false), [0, 2]);

		// Search Normal mode does not hide non-matching commits; Filter mode
		// does.
		let empty = HashSet::default();
		assert!(!is_filtered_view(&empty, SearchMode::Normal, true));
		assert_eq!(visible_commit_indices(&commits, &empty, &[1], SearchMode::Normal, true), [
			0, 1, 2
		]);
		assert!(is_filtered_view(&empty, SearchMode::Filter, true));
		assert_eq!(visible_commit_indices(&commits, &empty, &[0, 1], SearchMode::Filter, true), [
			0, 1
		]);
		// Combined author + search filter intersects both.
		assert_eq!(visible_commit_indices(&commits, &filter, &[0, 1], SearchMode::Filter, true), [0]);
	}

	/// Unix seconds for a UTC calendar date at noon.
	fn utc_noon(year: i16, month: i8, day: i8) -> i64 {
		jiff::civil::date(year, month, day)
			.at(12, 0, 0, 0)
			.to_zoned(TimeZone::UTC)
			.unwrap()
			.timestamp()
			.as_second()
	}

	#[test]
	fn timeline_buckets_classify_relative_periods_and_dividers() {
		// Thursday, 2026-12-31 UTC: same week starts Monday 2026-12-28.
		let now = utc_noon(2026, 12, 31);
		let tz = TimeZone::UTC;

		assert_eq!(timeline_bucket(utc_noon(2027, 1, 1), now, &tz), TimelineBucket::Today);
		assert_eq!(timeline_bucket(utc_noon(2026, 12, 31), now, &tz), TimelineBucket::Today);
		assert_eq!(timeline_bucket(utc_noon(2026, 12, 30), now, &tz), TimelineBucket::Yesterday);
		assert_eq!(timeline_bucket(utc_noon(2026, 12, 28), now, &tz), TimelineBucket::ThisWeek);
		assert_eq!(timeline_bucket(utc_noon(2026, 12, 27), now, &tz), TimelineBucket::LastWeek);
		assert_eq!(timeline_bucket(utc_noon(2026, 12, 21), now, &tz), TimelineBucket::LastWeek);
		assert_eq!(timeline_bucket(utc_noon(2026, 12, 5), now, &tz), TimelineBucket::ThisMonth);
		assert_eq!(timeline_bucket(utc_noon(2026, 11, 15), now, &tz), TimelineBucket::LastMonth);
		assert_eq!(timeline_bucket(utc_noon(2026, 8, 10), now, &tz), TimelineBucket::MonthYear {
			year:  2026,
			month: 8,
		});
		assert_eq!(timeline_bucket(utc_noon(2025, 12, 20), now, &tz), TimelineBucket::Year(2025));
		assert_eq!(timeline_bucket(utc_noon(2023, 3, 1), now, &tz), TimelineBucket::Year(2023));

		// January edge case: previous month is December of prior year, and recent
		// prior-year months still use MonthYear before dropping to Year.
		let jan_now = utc_noon(2026, 1, 15);
		assert_eq!(timeline_bucket(utc_noon(2025, 12, 20), jan_now, &tz), TimelineBucket::LastMonth);
		assert_eq!(timeline_bucket(utc_noon(2025, 9, 10), jan_now, &tz), TimelineBucket::MonthYear {
			year:  2025,
			month: 9,
		});
		assert_eq!(timeline_bucket(utc_noon(2025, 1, 10), jan_now, &tz), TimelineBucket::Year(2025));

		// Dividers appear only on transitions after row 0.
		let mut commits = vec![c("a", &["b"]), c("b", &["c"]), c("c", &["d"]), c("d", &[])];
		commits[0].time = utc_noon(2026, 12, 31);
		commits[1].time = utc_noon(2026, 12, 31);
		commits[2].time = utc_noon(2026, 12, 30);
		commits[3].time = utc_noon(2026, 8, 10);
		let buckets = timeline_buckets(&commits, now, &tz);
		assert_eq!(timeline_dividers(&buckets), vec![
			None,
			None,
			Some(TimelineBucket::Yesterday),
			Some(TimelineBucket::MonthYear { year: 2026, month: 8 }),
		]);
	}
}
