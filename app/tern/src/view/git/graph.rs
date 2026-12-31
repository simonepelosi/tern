//! A git block's commit graph: search bar, resizable column header and the
//! virtualized history.
//!
//! The history is one scroller over a uniform virtual container: the engine
//! mounts only the rows in (and near) the view, so 100 000 commits cost the
//! same DOM as forty. A mounted row keeps its element while it stays in the
//! window; it refills in place when what it shows changes.
//!
//! Rows, top to bottom: the working-tree rows (the main worktree when
//! dirty, then every linked worktree and ovnfs checkout with changes, each
//! tied to its `HEAD`
//! row by a dashed line), the commits (ref chips, lanes, message, author,
//! date, SHA) and a footer (paging, end of history, the empty and loading
//! states). Selecting a working-tree row shows its staging and commit
//! composer in the inspector ([`super::changes`]); double-clicking a linked
//! worktree's takes the block to it. Each commit row paints its own band of
//! lanes from
//! [`stencil_git::graph::Row`]: a line between lanes runs horizontally at
//! the node's height and turns into the other lane's vertical with a
//! rounded corner; dots, hollow merge rings, avatars at the start of an
//! author's run, a halo of its lane's color on `HEAD` and a hairline ring on
//! unpushed commits; the message cell opens with the lane's bar.
//!
//! Keyboard: the history scroller is the block's focus home (one Tab stop,
//! `role="grid"`). J/K ↓/↑ and Space are the window's git keys; on the
//! focused list Home / End select the newest / oldest loaded commit, `PgUp` /
//! `PgDn` move a page and ⏎ moves focus into the inspector (Esc there comes
//! back). Esc in the search field closes it, focus returning to the list.

use std::{
	cell::{Cell, RefCell},
	path::{Path, PathBuf},
	rc::Rc,
	time::Duration,
};

use jiff::civil::Date;
use stencil_color::{Rgb8, Rgba};
use stencil_git::{
	graph::{
		AuthorEntry, DEFAULT_COLUMN_ORDER, DisplayRow, Entry, GraphColumn, GraphMarker,
		GraphMarkerType, Layout, MARKER_DRAW_ORDER, RowStatsConstraints, SearchMode, Segment,
		TimelineBucket, WipNodeType, Y, format_files_count, interleave_stashes,
		layout_entries_with_pin, redistribute_resize, reorder_columns, timeline_buckets,
		timeline_dividers, unique_authors,
	},
	model::{
		Branch, Commit, DiffCounts, Head, OperationKind, RefKind, RefLabel, RefVisibility, Snapshot,
		Stash, WorktreeKind, short,
	},
	ops::Op,
	repo::{CommitStatsCache, RepoSession, Selection},
	repos::Place,
	settings::{DateFormat, GraphDensity},
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{Empty, MenuItem, Theme};
use stencil_math::Vec2;
use stencil_ui::{
	Code, Document, EditCommand, Event, EventKind, InputEvent, ItemSelection, Items, Key, NodeId,
	PaintCx, Painted, PointerButton, PointerType, RetainedComponent, ScrollBehavior, ScrollBlock,
	Tag, TimerId,
	css::{Length, Property as P, Transform},
	gfx,
	top_layer::{InputTrap, KeyScope, LayerTier},
	ui,
};
use tern_icons::Icon;

use super::{
	Origin, avatar::AuthorAvatar, code, dialog, fmt, menus, menus::RefTarget, peek, ref_label,
	refdrag,
};
use crate::view::{Tern, stage::Stage, touch::Haptic};

/// Row height (px).
const ROW_H: f32 = 24.0;
/// Row height on the phone (px): two lines, the subject over its refs,
/// SHA and author (`.gp .kg-row` in `git-repo-phone.css`).
const PHONE_ROW_H: f32 = 62.0;
/// How much larger the lanes draw on the phone (`.gp .kg-lanes`'s zoom).
const PHONE_LANES: f32 = 1.25;
/// The widest the lanes draw on the phone, as a share of the screen's
/// width: past it they are cut and fade (`.kg.clip`), so the subjects keep
/// their room in a repository of many branches.
const PHONE_LANES_SHARE: f32 = 0.3;
/// Room the phone's second line keeps beside the ref chips for the SHA and
/// author (px).
const PHONE_META_W: f32 = 150.0;
/// The widest the lanes column sizes itself (px); dragging goes further.
const AUTO_LANES_MAX: f32 = 320.0;
/// Minimum opacity of a commit node clamped into a horizontal edge gutter.
const COMMIT_NODE_MIN_ALPHA: f32 = 0.5;
/// Quarter-circle elbow radius in Rich mode (px; matches Tern's original lane
/// curve geometry).
const RICH_ELBOW_R: f32 = 6.0;
/// Quarter-circle elbow radius in Compact mode (px).
const COMPACT_ELBOW_R: f32 = 4.0;
/// Commit dot radius in Rich mode (px).
const DOT_R: f32 = 5.0;
/// Inset of a commit row's lane band from the row's top and bottom (px;
/// `.kg-streak` matches it).
const BAND_INSET: f32 = 3.0;
/// Working-tree node radius in Rich mode (px).
const WIP_R: f32 = 4.5;
/// Merge-conflict hollow dotted circle radius (px; `12px` diameter).
const CONFLICT_R: f32 = 6.0;
/// Dash pattern of working-tree, conflict and stash connectors (a period
/// dividing [`ROW_H`] keeps vertical dashes continuous across rows).
const DASH: [f32; 2] = [2.6, 2.2];
/// Default Branch/Tag column width (px).
const REFS_DEFAULT: f32 = 180.0;
/// Narrowest Branch/Tag column (px).
const REFS_MIN: f32 = 32.0;
/// Width at or below which ref chips collapse to icon-only (px).
const REFS_NARROW_W: f32 = 55.0;
/// Width of an icon-only ref chip when narrow-collapsed (px).
const CHIP_NARROW_W: f32 = 22.0;
/// Hover / context-menu lock duration for the ref stack popover (ms).
const REF_POPOVER_LOCK_MS: f64 = 250.0;
/// Delay before unrelated-row dimming engages (ms, driven via `ui.now`).
const DIM_DELAY_MS: f64 = 1000.0;
/// Minimum width of the inline WIP commit summary input (px; fits the full
/// `"Commit summary"` placeholder plus horizontal padding without clipping).
const WIP_INPUT_MIN_W: f32 = 136.0;
/// Estimated per-character width for auto-growing the inline WIP input (px).
const WIP_INPUT_CHAR_W: f32 = 7.2;
/// Trailing breathing room inside the auto-growing inline WIP input (px).
const WIP_INPUT_PAD_W: f32 = 35.0;
/// Narrowest lanes column in Rich mode (px; fits the "Graph" heading and
/// matches Tern's original lane column minimum).
const LANES_MIN_RICH: f32 = 52.0;
/// Narrowest lanes column in Compact mode (px).
const LANES_MIN_COMPACT: f32 = 45.0;
/// Narrowest message column (px).
const MSG_MIN: f32 = 160.0;
/// Default Author column width (px).
const AUTHOR_DEFAULT: f32 = 150.0;
/// Author column width threshold at or below which the cell collapses to
/// circular avatar-only mode (px).
const AUTHOR_AVATAR_ONLY_MAX: f32 = 36.0;
/// Maximum cached row lane geometry entries before clearing on long scroll.
const LANE_CACHE_LIMIT: usize = 512;
/// Date column width (px).
const DATE_W: f32 = 96.0;
/// SHA column width (px).
const SHA_W: f32 = 78.0;
/// Horizontal padding inside the Branch/Tag cell (px).
const REFS_PAD: f32 = 14.0;
/// Gap between chips (px).
const CHIP_GAP: f32 = 4.0;
/// Width reserved for the `+N` chip (px).
const MORE_W: f32 = 30.0;
/// Narrowest a chip measures ([`Chip::width`] of an empty name, px).
const CHIP_MIN_W: f32 = 26.0;
/// Hidden refs the `+N` chip's tooltip names before counting the rest.
const MORE_TITLE_NAMES: usize = 10;
/// Hidden refs the `+N` chip's menu lists at a time.
const MORE_MENU_REFS: usize = 50;
/// Skeleton rows while the first snapshot loads.
const SKELETON_ROWS: usize = 14;
/// Footer height under the history (paging, end of history) (px).
const FOOT_H: f32 = 56.0;
/// Footer height of the empty-repository card (px).
const EMPTY_H: f32 = 280.0;
/// Width reserved on the last visible column for the vertical scrollbar (px).
const SCROLLBAR_RESERVE: f32 = 14.0;
/// Horizontal pointer travel (px) before a header press starts reordering.
const COL_DRAG_THRESHOLD: f32 = 5.0;
/// Extra rows above and below the viewport included in async diffstat batches.
const STATS_OVERSCAN: usize = 24;
/// Page alignment (rows) for quantizing async diffstat viewport requests.
const STATS_PAGE_ROWS: usize = 64;
/// Initial visible commit count requested for diffstats before scroll settles.
const STATS_INITIAL_WINDOW: usize = 60;
/// Fixed column order used on phone rows.
const PHONE_COLUMN_ORDER: [GraphColumn; 6] = [
	GraphColumn::Ref,
	GraphColumn::Graph,
	GraphColumn::Message,
	GraphColumn::Author,
	GraphColumn::Datetime,
	GraphColumn::Sha,
];
/// Gap between the Author filter popover and viewport edges (px).
const POP_EDGE: f32 = 8.0;
/// Gap between the Author filter popover and its header button (px).
const POP_GAP: f32 = 4.0;

/// CSS class for a graph column's header and row cells.
const fn col_class(col: GraphColumn) -> &'static str {
	match col {
		GraphColumn::Ref => "kg-refs",
		GraphColumn::Graph => "kg-lanes",
		GraphColumn::Message => "kg-msg",
		GraphColumn::Author => "kg-author",
		GraphColumn::Changes => "kg-changes",
		GraphColumn::Datetime => "kg-date",
		GraphColumn::Sha => "kg-sha",
	}
}

/// Static CSS class string for a graph row cell (`"kg-c <col_class>"`).
const fn col_cell_class(col: GraphColumn) -> &'static str {
	match col {
		GraphColumn::Ref => "kg-c kg-refs",
		GraphColumn::Graph => "kg-c kg-lanes",
		GraphColumn::Message => "kg-c kg-msg",
		GraphColumn::Author => "kg-c kg-author",
		GraphColumn::Changes => "kg-c kg-changes",
		GraphColumn::Datetime => "kg-c kg-date",
		GraphColumn::Sha => "kg-c kg-sha",
	}
}

/// Icon shown when a graph column header collapses below its `show_icon_width`.
const fn col_icon(col: GraphColumn) -> Icon {
	match col {
		GraphColumn::Ref => Icon::Branch,
		GraphColumn::Graph => Icon::Commit,
		GraphColumn::Message => Icon::Message,
		GraphColumn::Author => Icon::User,
		GraphColumn::Changes => Icon::Diff,
		GraphColumn::Datetime => Icon::Clock,
		GraphColumn::Sha => Icon::Hash,
	}
}

/// Localized header label for a graph column.
fn col_label(col: GraphColumn) -> std::borrow::Cow<'static, str> {
	match col {
		GraphColumn::Ref => tr!("git.graph.branch_tag"),
		GraphColumn::Graph => tr!("git.graph.graph"),
		GraphColumn::Message => tr!("git.graph.commit_message"),
		GraphColumn::Author => tr!("git.graph.author"),
		GraphColumn::Changes => tr!("git.graph.changes"),
		GraphColumn::Datetime => tr!("git.graph.date"),
		GraphColumn::Sha => tr!("git.graph.sha"),
	}
}

/// Number of horizontal lanes in the scrollbar minimap rail (`0` = left, `1` =
/// middle, `2` = right).
const GRAPH_SCROLL_MARKER_LANES: usize = 3;
/// Distance from the bottom of the commit list (px) at which older history is
/// requested.
const GRAPH_ROW_LAZY_LOAD_COMMITS_OFFSET: f32 = 1400.0;
/// Refresh interval for relative timeline bucket boundaries (15 minutes, in
/// ms).
const TIMELINE_REFRESH_MS: f64 = 900_000.0;
/// Minimum height of the minimap viewport thumb (px).
const MINIMAP_THUMB_MIN_H: f32 = 20.0;

/// Lane colors in the light theme (`--lane-N` in `git-graph.css`).
const LANES_LIGHT: [Rgb8; 10] = [
	Rgb8::from_u32(0x3d_6fff),
	Rgb8::from_u32(0xa8_6af4),
	Rgb8::from_u32(0x2f_ae74),
	Rgb8::from_u32(0xe8_552d),
	Rgb8::from_u32(0x16_a3c4),
	Rgb8::from_u32(0xd9_8a0b),
	Rgb8::from_u32(0xe0_457b),
	Rgb8::from_u32(0x5b_8c2a),
	Rgb8::from_u32(0x7c_5cff),
	Rgb8::from_u32(0xb0_703a),
];
/// Lane colors in the dark theme.
const LANES_DARK: [Rgb8; 10] = [
	Rgb8::from_u32(0x5b_8dff),
	Rgb8::from_u32(0xb9_8cff),
	Rgb8::from_u32(0x3e_cf8e),
	Rgb8::from_u32(0xff_7a4d),
	Rgb8::from_u32(0x35_c7e6),
	Rgb8::from_u32(0xf5_b13d),
	Rgb8::from_u32(0xff_6b9e),
	Rgb8::from_u32(0x8f_cf4f),
	Rgb8::from_u32(0x9d_86ff),
	Rgb8::from_u32(0xd9_9a62),
];

/// Lane color `i` (cycling the palette) for the light or dark theme, as
/// the lane painter and the `--lane-N` custom properties use it.
pub fn lane_color(i: u8, dark: bool) -> Rgba {
	let palette = if dark { &LANES_DARK } else { &LANES_LIGHT };
	palette[usize::from(i) % palette.len()].into()
}

/// Inline ref creation kind (branch or tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateRefKind {
	/// Create a local branch at the target commit.
	Branch,
	/// Create a lightweight tag at the target commit.
	Tag,
}

/// Edge where [`FloatingCreateRefNode`] docks when the target commit scrolls
/// out of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FloatEdge {
	Top,
	Bottom,
}

/// Active inline ref creation state on a commit row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CreateRef {
	sha:   String,
	kind:  CreateRefKind,
	value: String,
	edge:  Option<FloatEdge>,
}

/// Active frosted-glass ref stack popover anchored to a collapsed `+N` chip.
#[derive(Clone, Debug)]
struct RefPopover {
	commit:      String,
	anchor:      NodeId,
	pop:         NodeId,
	/// Document timestamp (`ui.now`) before which hover-leave will not close
	/// the popover (set on context menu and initial open).
	lock_until:  f64,
	close_timer: Option<TimerId>,
}

/// What triggered delayed unrelated-row dimming.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DimTrigger {
	/// Pointer hovering a ref chip.
	RefHover { commit: String, name: String },
	/// Single selected commit is a merge commit (`parents.len() > 1`).
	MergeFocus { commit: String },
	/// Holding `Meta`/`Ctrl` while a single commit is selected.
	ModifierHold { commit: String },
}

/// Pre-resolved dimming focus computed once per [`RowSource`] so
/// [`RowSource::is_dimmed`] runs in O(1) with zero scans or allocations per
/// row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DimFocus {
	/// Keep `target` and any commit carrying ref `name` (direct or ghost).
	Ref { target: String, name: String },
	/// Keep `target` and its direct parents.
	Parents { target: String, parents: Vec<String> },
}

impl DimFocus {
	/// Resolves `trigger` once in O(1) using `commit_index` and `ghost_source`.
	fn resolve(
		trigger: &DimTrigger,
		commits: &[Commit],
		commit_index: &HashMap<String, usize>,
		ghost_source: &[Option<u32>],
		pinned: Option<&str>,
	) -> Option<Self> {
		match trigger {
			DimTrigger::RefHover { commit, name } => {
				Some(Self::Ref { target: commit.clone(), name: name.clone() })
			},
			DimTrigger::MergeFocus { commit } => {
				let &idx = commit_index.get(commit)?;
				let merge = commits.get(idx)?;
				Some(Self::Parents { target: commit.clone(), parents: merge.parents.clone() })
			},
			DimTrigger::ModifierHold { commit } => {
				let &idx = commit_index.get(commit)?;
				let sel_commit = commits.get(idx)?;
				let primary_ref = sel_commit
					.refs
					.iter()
					.min_by(|a, b| ref_label::cmp_ref_group(a, b, pinned))
					.map(|r| r.name.clone())
					.or_else(|| ghost_ref(commits, ghost_source, idx, pinned).map(|r| r.name.clone()));
				Some(match primary_ref {
					Some(name) => Self::Ref { target: commit.clone(), name },
					None => {
						Self::Parents { target: commit.clone(), parents: sel_commit.parents.clone() }
					},
				})
			},
		}
	}
}

/// Delayed row-dimming state (1s delay via `ui.now` timer).
#[derive(Default)]
struct DimState {
	trigger: Option<DimTrigger>,
	engaged: bool,
	timer:   Option<TimerId>,
	/// User is currently holding `Meta`/`Ctrl` alone.
	mod_key: bool,
}

/// Diff-type badge categories in strict `InlineWorkDirSummary` display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffSummaryKind {
	Modified,
	Added,
	Deleted,
	Renamed,
}

impl DiffSummaryKind {
	const fn class(self) -> &'static str {
		match self {
			Self::Modified => "cnt-mod",
			Self::Added => "cnt-add",
			Self::Deleted => "cnt-del",
			Self::Renamed => "cnt-ren",
		}
	}

	const fn glyph(self) -> &'static str {
		match self {
			Self::Modified => "M",
			Self::Added => "+",
			Self::Deleted => "−",
			Self::Renamed => "R",
		}
	}
}

/// Returns non-zero `(kind, count)` entries in strict `InlineWorkDirSummary`
/// order: modified (orange), added (green), deleted (red), renamed (blue).
fn inline_summary_items(counts: DiffCounts) -> Vec<(DiffSummaryKind, usize)> {
	[
		(DiffSummaryKind::Modified, counts.modified),
		(DiffSummaryKind::Added, counts.added),
		(DiffSummaryKind::Deleted, counts.deleted),
		(DiffSummaryKind::Renamed, counts.renamed),
	]
	.into_iter()
	.filter(|&(_, n)| n > 0)
	.collect()
}

/// Strips whitespace from an inline ref-name input.
fn format_ref_shorthand(raw: &str) -> String {
	raw.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Resolves whether a target row index has scrolled above or below the visible
/// item window `[start, end)`.
const fn resolve_floating_edge(
	target_item: usize,
	visible_start: usize,
	visible_end: usize,
) -> Option<FloatEdge> {
	if visible_end <= visible_start {
		return None;
	}
	if target_item < visible_start {
		Some(FloatEdge::Top)
	} else if target_item >= visible_end {
		Some(FloatEdge::Bottom)
	} else {
		None
	}
}

/// Computes the auto-growing width (px) for `WorkDirMessageInput`.
#[expect(clippy::cast_precision_loss, reason = "short commit summaries")]
fn wip_input_width(text: &str) -> f32 {
	(text.chars().count() as f32 * WIP_INPUT_CHAR_W + WIP_INPUT_PAD_W).max(WIP_INPUT_MIN_W)
}

/// Cached upstream metadata `(ahead, behind, upstream_name)` for local
/// branches, keyed by short branch name.
type LocalBranchMeta = HashMap<String, (u32, u32, Option<String>)>;

/// Builds [`LocalBranchMeta`] once per snapshot for O(1) ref-chip enrichment.
fn build_local_branch_meta(branches: &[Branch]) -> LocalBranchMeta {
	branches
		.iter()
		.filter(|b| b.remote.is_none())
		.map(|b| (b.name.clone(), (b.ahead, b.behind, b.upstream.clone())))
		.collect()
}

/// Propagates the originating commit row of reachable child refs down to
/// ref-less ancestor commits, preferring the lowest `(parent_index_score,
/// row_entered)` tuple.
fn compute_ghost_sources(commits: &[Commit], index: &HashMap<String, usize>) -> Vec<Option<u32>> {
	let mut best: Vec<Option<(usize, u32)>> = vec![None; commits.len()];
	for (row, commit) in commits.iter().enumerate() {
		let source = if commit.refs.is_empty() {
			best[row]
		} else {
			u32::try_from(row).ok().map(|r| (0usize, r))
		};
		let Some((base_score, entered)) = source else {
			continue;
		};
		for (p_idx, parent) in commit.parents.iter().enumerate() {
			let Some(&p_row) = index.get(parent.as_str()) else {
				continue;
			};
			if !commits[p_row].refs.is_empty() {
				continue;
			}
			let score = if commit.refs.is_empty() {
				base_score.max(p_idx)
			} else {
				p_idx
			};
			let replace = match best[p_row] {
				Some((old_score, old_entered)) => (score, entered) < (old_score, old_entered),
				None => true,
			};
			if replace {
				best[p_row] = Some((score, entered));
			}
		}
	}
	best
		.into_iter()
		.enumerate()
		.map(|(row, entry)| {
			commits[row]
				.refs
				.is_empty()
				.then(|| entry.map(|(_, src)| src))
				.flatten()
		})
		.collect()
}

/// Returns the propagated ghost [`RefLabel`] for commit `row`, if any.
fn ghost_ref<'a>(
	commits: &'a [Commit],
	ghost_source: &[Option<u32>],
	row: usize,
	pinned: Option<&str>,
) -> Option<&'a RefLabel> {
	let src = ghost_source.get(row).copied().flatten()? as usize;
	commits
		.get(src)?
		.refs
		.iter()
		.min_by(|a, b| ref_label::cmp_ref_group(a, b, pinned))
}

/// Cached author entry with pre-lowercased search keys for fast popover
/// filtering.
struct CachedAuthor {
	entry:       AuthorEntry,
	name_lower:  String,
	email_lower: String,
}

/// FNV-1a mixer for lightweight allocation-free change signatures.
const fn fnv_u64(mut h: u64, v: u64) -> u64 {
	h ^= v;
	h.wrapping_mul(0x0000_0100_0000_01b3)
}

/// FNV-1a byte mixer for lightweight allocation-free change signatures.
fn fnv_bytes(mut h: u64, bytes: &[u8]) -> u64 {
	for &b in bytes {
		h ^= u64::from(b);
		h = h.wrapping_mul(0x0000_0100_0000_01b3);
	}
	fnv_u64(h, 0xff)
}

/// Lightweight O(working + worktrees) signature of the inputs to
/// [`wips_with_index`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkingSig {
	node_type:      Option<WipNodeType>,
	op_kind:        Option<OperationKind>,
	staged:         usize,
	unstaged:       usize,
	conflicts:      usize,
	diff_counts:    DiffCounts,
	parents_hash:   u64,
	worktrees_hash: u64,
}

impl WorkingSig {
	fn of(snap: &Snapshot) -> Self {
		const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
		let node_type = snap.wip_node_type();
		let (op_kind, staged, unstaged, conflicts, diff_counts, parents_hash) = if node_type.is_some()
		{
			let op = snap.operation.as_ref();
			let mut ph = FNV_OFFSET;
			for oid in snap.wip_parents() {
				ph = fnv_bytes(ph, oid.as_bytes());
			}
			(
				op.map(|o| o.kind),
				snap.working.staged().count(),
				snap.working.unstaged().count(),
				snap.conflict_count(),
				DiffCounts::from_working(&snap.working),
				ph,
			)
		} else {
			(None, 0, 0, 0, DiffCounts::default(), FNV_OFFSET)
		};
		let mut wh = FNV_OFFSET;
		for wt in snap.worktrees.iter().filter(|w| w.changes > 0) {
			wh = fnv_bytes(wh, wt.path.as_os_str().as_encoded_bytes());
			wh = fnv_u64(wh, match wt.kind {
				WorktreeKind::Linked => 1,
				WorktreeKind::Checkout => 2,
			});
			wh = fnv_bytes(wh, wt.name.as_bytes());
			wh = fnv_u64(wh, wt.changes as u64);
			wh = fnv_u64(wh, wt.diff_counts.modified as u64);
			wh = fnv_u64(wh, wt.diff_counts.added as u64);
			wh = fnv_u64(wh, wt.diff_counts.deleted as u64);
			wh = fnv_u64(wh, wt.diff_counts.renamed as u64);
			if let Some(head) = wt.head.as_deref() {
				wh = fnv_bytes(wh, head.as_bytes());
			} else {
				wh = fnv_u64(wh, 0);
			}
		}
		Self {
			node_type,
			op_kind,
			staged,
			unstaged,
			conflicts,
			diff_counts,
			parents_hash,
			worktrees_hash: wh,
		}
	}
}

/// Allocation-free checkable signature of active author and search-filter
/// state on a [`RepoSession`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FilterKey {
	authors:      Vec<String>,
	search_query: Option<(String, usize)>,
}

impl FilterKey {
	fn matches(&self, repo: &RepoSession) -> bool {
		if self.authors.len() != repo.author_filter.len() {
			return false;
		}
		if !self.authors.iter().all(|k| repo.author_filter.contains(k)) {
			return false;
		}
		let active_search = repo
			.search
			.as_ref()
			.filter(|s| s.mode == SearchMode::Filter && !s.query.trim().is_empty());
		match (&self.search_query, active_search) {
			(None, None) => true,
			(Some((q, n)), Some(s)) => *q == s.query && *n == s.hits.len(),
			_ => false,
		}
	}

	fn from_repo(repo: &RepoSession) -> Self {
		let authors: Vec<String> = repo.author_filter.iter().cloned().collect();
		let search_query = repo
			.search
			.as_ref()
			.filter(|s| s.mode == SearchMode::Filter && !s.query.trim().is_empty())
			.map(|s| (s.query.clone(), s.hits.len()));
		Self { authors, search_query }
	}
}

/// A git block's mounted graph.
#[derive(Default)]
pub struct Graph {
	/// `.kg`, the graph root.
	root:                NodeId,
	/// Mounted rows.
	slots:               Vec<Slot>,
	/// What the rows show.
	model:               Option<Model>,
	/// Bumped when history, the repository, the columns or the
	/// working-tree rows' placement change: every slot refills.
	epoch:               u64,
	/// Bumped when only the working-tree rows' labels or counts change
	/// (every poll while files are edited): those rows refill, commit rows
	/// keep their nodes, so a click in progress on one is not lost.
	labels:              u64,
	/// Last applied [`RepoSession::stats_version`] (tracked independently from
	/// [`Model`] so arriving diffstats only patch `.kg-changes` cells).
	stats_version:       u64,
	/// Last quantized diffstat page
	/// `(history, epoch, stats_evictions, show_changes, start, end)` already
	/// scanned for missing commit diffstats.
	stats_page:          Option<(u64, u64, u64, bool, usize, usize)>,
	/// The lane painters draw dark-theme colors.
	dark:                Rc<Cell<bool>>,
	/// The lane painters' active density (`Rich` or `Compact`).
	density:             Rc<Cell<GraphDensity>>,
	/// Cached per-row lane path geometry keyed by `(row_index, lanes_width,
	/// density, dark)`.
	lane_cache:          Rc<RefCell<LaneCache>>,
	/// A column grip being dragged.
	resize:              Option<Resize>,
	/// Whether a column width change during [`Self::resize`] deferred a full
	/// row refill until [`grip_up`].
	resize_needs_refill: bool,
	/// A column header being dragged horizontally to reorder.
	col_drag:            Option<ColDrag>,
	/// Open Author filter popover anchored to the Author column header.
	author_pop:          Option<AuthorPop>,
	/// History revision [`Self::authors_cache`] was built from.
	authors_history:     u64,
	/// Cached unique authors with pre-lowercased search keys for the Author
	/// filter popover.
	authors_cache:       Vec<CachedAuthor>,
	/// The rows are the phone's (two lines, no bands): the lane painters
	/// read it.
	phone:               Rc<Cell<bool>>,
	/// Active frosted-glass `+N` ref stack popover.
	ref_popover:         Option<RefPopover>,
	/// Active inline / floating create-ref input.
	create_ref:          Option<CreateRef>,
	/// Delayed row-dimming state (ref hover, merge focus, Meta/Ctrl hold).
	dim:                 DimState,
	/// Last applied date format settings (changes refill commit rows).
	date_fmt:            Option<(DateFormat, String)>,
	/// Shared state painted by the 3-lane scrollbar minimap rail.
	minimap:             Rc<RefCell<MinimapState>>,
	/// Last memoized key used to populate [`Self::minimap`]'s markers.
	minimap_key:         Option<MinimapKey>,
	/// Shared state for the sticky relative-period timeline overlay.
	timeline_overlay:    Rc<RefCell<TimelineOverlay>>,
	/// `ui.now` (ms) when timeline buckets were last computed.
	timeline_at:         Option<f64>,
	/// Pending 15-minute timeline refresh timer anchored to `root`.
	timeline_timer:      Option<TimerId>,
	/// History revision the cached timeline buckets correspond to.
	timeline_history:    u64,
	/// Epoch the cached per-item timeline dividers correspond to.
	timeline_epoch:      u64,
	/// Cached relative period bucket per commit row.
	timeline_buckets:    Rc<Vec<TimelineBucket>>,
	/// Cached divider transitions per virtual item row (`Model::items`).
	timeline_dividers:   Rc<Vec<Option<TimelineBucket>>>,
	/// Coalesces multiple per-frame [`unmount_row`] callbacks into one.
	unmount_pending:     Rc<Cell<bool>>,
	/// Last `.kg-sig` anchor that opened/hovered a signature popover so
	/// [`unmount_row`] only calls `peek::close_detached` when detached.
	sig_hover_anchor:    Rc<Cell<Option<NodeId>>>,
	/// The phone's pages ([`super::pages`]).
	pub(super) pages:    super::pages::State,
}

/// Memoization key for [`sync_minimap`] so unchanged `app.render()` calls skip
/// marker collection and repainting.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MinimapKey {
	history:         u64,
	epoch:           u64,
	items_len:       usize,
	has_loader:      bool,
	foot_h_bits:     u32,
	sel:             Selection,
	search_hits_len: usize,
	search_cur:      Option<usize>,
	pinned:          String,
	dark:            bool,
	phone:           bool,
}

/// Shared state painted by the 3-lane scrollbar minimap rail.
#[derive(Default)]
struct MinimapState {
	/// Dark-theme palette active.
	dark:            bool,
	/// Phone layout active (minimap stays hidden on phone).
	phone:           bool,
	/// Total virtualized items (`Model::items` + optional `+1` loader row).
	total_rows:      usize,
	/// Row height (local px).
	row_height:      f32,
	/// Total scrollable content height including `.kg-foot` (local px).
	content_height:  f32,
	/// Current vertical scroll offset (local px).
	scroll_top:      f32,
	/// Current scroller viewport height (local px).
	viewport_height: f32,
	/// Semantic markers ordered by [`MARKER_DRAW_ORDER`].
	markers:         Vec<GraphMarker>,
	/// Whether the pointer is currently dragging along the rail.
	dragging:        bool,
}

/// Shared state read by the scroller to update the floating timeline badge.
#[derive(Default)]
struct TimelineOverlay {
	/// Row height (local px).
	row_height:   f32,
	/// Phone layout active (badge hidden on phone).
	phone:        bool,
	/// Relative period bucket per virtual item row (`Model::items`).
	item_buckets: Rc<Vec<Option<TimelineBucket>>>,
}

/// One mounted virtual row.
#[derive(Clone, Copy, Debug)]
struct Slot {
	/// The item it shows.
	item: usize,
	/// `.kg-row`.
	root: NodeId,
}

/// The row's last content revision; commit rows ignore label-only updates.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Filled(u64, u64);

/// The last [`RepoSession::stats_version`] patched into a mounted row's
/// `.kg-changes` cell.
#[derive(Clone, Copy, PartialEq, Eq)]
struct StatsFilled(u64);

/// A row's selection, search and dimming classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RowState {
	/// Selected.
	sel:    bool,
	/// Selected, as the rows above and below are (a contiguous run draws
	/// one plate).
	run:    (bool, bool),
	/// The selection's anchor (the keyboard ring's row).
	anchor: bool,
	/// A search hit.
	hit:    bool,
	/// The current search hit.
	cur:    bool,
	/// Unrelated to the active hover/merge/modifier focus (fades after 1s).
	dimmed: bool,
	/// In the phone's range span: whether it is its newest and its oldest
	/// row.
	pick:   Option<(bool, bool)>,
}

/// One row in the graph's display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphItem {
	/// Index into [`Model::wips`].
	Wip(usize),
	/// Index into `Snapshot::stashes`.
	Stash(usize),
	/// Index into `Snapshot::commits`.
	Commit(usize),
}

/// What the rows show; a change refills every row.
///
/// Status updates (the working tree changing on every poll) only change
/// [`Self::wips`]: refilling rows then would replace the nodes under a press
/// in progress and lose its click.
struct Model {
	/// The snapshot [`Self::items`] and [`Self::commit_index`] index. Clicks
	/// and menus resolve against it: the repository may already hold a newer
	/// one whose commits sit at other rows.
	snap:              Rc<Snapshot>,
	/// [`RepoSession::history`](stencil_git::repo::RepoSession::history)
	/// the rows were built from.
	history:           u64,
	/// Pinned branch full ref name the row chips were ordered for.
	pinned:            Option<String>,
	/// Active author/search-filter signature this model was built from.
	filter_key:        FilterKey,
	/// Working-tree and linked-worktree signature this model's `wips` were
	/// built from.
	working_sig:       WorkingSig,
	/// Main working-tree composer summary this model's `wips` were built from.
	composer_summary:  String,
	/// Whether inline stash rows were interleaved into [`Self::items`]
	/// (`true` on desktop, `false` on phone where stashes live in Refs).
	include_stashes:   bool,
	/// Working-tree rows on top (empty while the commit list is filtered).
	wips:              Vec<Wip>,
	/// O(1) commit OID -> index in `Snapshot::commits`.
	commit_index:      Rc<HashMap<String, usize>>,
	/// O(1) local branch short name -> `(ahead, behind, upstream)`.
	local_branch_meta: Rc<LocalBranchMeta>,
	/// Compact originating commit row of propagated ghost refs per commit row.
	ghost_source:      Rc<Vec<Option<u32>>>,
	/// Display rows (WIPs, inline stashes, and commits) in order.
	items:             Rc<Vec<GraphItem>>,
	/// Display layout for [`Self::items`], row for row.
	layout:            Rc<Layout>,
	/// Maps each commit index in `Snapshot::commits` to its index in
	/// [`Self::items`] (`None` when hidden by an active author/search filter).
	commit_item:       Vec<Option<usize>>,
	/// When filtered by author or search-filter mode, the visible indices into
	/// `snap.commits` in graph order.
	visible:           Option<Rc<Vec<usize>>>,
}

impl Model {
	/// What item row `item` stands for.
	fn target(&self, item: usize) -> Option<Target> {
		match self.items.get(item).copied()? {
			GraphItem::Wip(wi) => self.wips.get(wi).map(|w| Target::Wip(w.linked.clone())),
			GraphItem::Stash(si) => self
				.snap
				.stashes
				.get(si)
				.map(|s| Target::Stash { index: s.index, target: s.target.clone() }),
			GraphItem::Commit(ci) => self
				.snap
				.commits
				.get(ci)
				.map(|c| Target::Commit(c.id.clone())),
		}
	}

	/// The index of commit `commit` in [`Self::snap`] and the commit.
	fn commit(&self, commit: &str) -> Option<(usize, &Commit)> {
		let &row = self.commit_index.get(commit)?;
		self.snap.commits.get(row).map(|c| (row, c))
	}
}

/// A working-tree row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wip {
	/// The root of a linked worktree or an ovnfs checkout (`None` for the
	/// main working tree).
	linked:      Option<PathBuf>,
	/// What `linked` is.
	kind:        WorktreeKind,
	/// Synthetic WIP-slot kind for the main working tree (`None` for linked
	/// worktrees).
	node_type:   Option<WipNodeType>,
	/// Active operation kind, if any (for conflict copy).
	op_kind:     Option<OperationKind>,
	/// Current branch name (`None` when detached) for the muted conflict ref
	/// pill.
	branch:      Option<String>,
	/// The worktree name (linked) or the composer summary (main).
	name:        String,
	/// Staged paths (main) or changed paths (linked).
	staged:      usize,
	/// Unstaged paths (main).
	unstaged:    usize,
	/// Conflicted paths (main).
	conflicts:   usize,
	/// Per-change-type counts (`modified`, `added`, `deleted`, `renamed`).
	diff_counts: DiffCounts,
	/// Loaded parent commit SHAs this row connects to with dashed edges.
	parents:     Vec<String>,
}

impl Wip {
	/// Whether `other` sits where this row does (same worktree, synthetic
	/// kind, and parent links): the connectors crossing commit rows are the
	/// same.
	fn placed_like(&self, other: &Self) -> bool {
		self.linked == other.linked
			&& self.node_type == other.node_type
			&& self.parents == other.parents
	}
}

/// Column widths, order and visibility.
#[derive(Clone, Debug, PartialEq)]
struct Cols {
	/// Visible columns in left-to-right display order.
	visible:          Vec<GraphColumn>,
	/// Current width (px) of each visible column, parallel to [`Self::visible`].
	widths:           Vec<f32>,
	/// Unconstrained content width of the `Graph` lanes column (px).
	graph_content_w:  f32,
	/// The lanes are wider than the `Graph` column's width and clamp off-screen
	/// nodes into edge gutters.
	clipped:          bool,
	/// Last-column vertical scrollbar reserve (px).
	scrollbar_w:      f32,
	/// Author column collapsed to circular avatars only.
	author_compact:   bool,
	/// Whether `Message` has an explicit user-resized width (else auto-fit).
	message_explicit: bool,
	/// Active graph lane/node density.
	density:          GraphDensity,
}

impl Cols {
	/// Current width of `col`, or its default width when hidden.
	fn width_of(&self, col: GraphColumn) -> f32 {
		self
			.visible
			.iter()
			.position(|&c| c == col)
			.and_then(|i| self.widths.get(i).copied())
			.unwrap_or_else(|| match col {
				GraphColumn::Graph => self.graph_content_w.min(AUTO_LANES_MAX),
				other => other.meta().default_width,
			})
	}

	/// Whether `col` is currently visible.
	fn shows(&self, col: GraphColumn) -> bool {
		self.visible.contains(&col)
	}

	/// The narrowest row before the graph scrolls sideways: an auto-fit
	/// `Message` column gives way down to its minimum width first, while an
	/// explicitly resized `Message` column counts its full width so dragging
	/// tracks 1:1 from any starting width with no dead zone or snap cliff.
	fn total(&self) -> f32 {
		let n = self.visible.len();
		self
			.visible
			.iter()
			.zip(&self.widths)
			.enumerate()
			.map(|(i, (&col, &w))| {
				if col == GraphColumn::Message && !self.message_explicit {
					col.effective_min_width(i + 1 == n, self.graph_content_w, self.scrollbar_w)
						.max(MSG_MIN)
				} else {
					w
				}
			})
			.sum()
	}
}

/// A grip drag in progress: the column, initial widths, pointer x and zoom.
#[derive(Clone, Debug, PartialEq)]
struct Resize {
	/// Which column.
	col:              GraphColumn,
	/// Its index in [`Self::visible`].
	idx:              usize,
	/// Visible columns at press.
	visible:          Vec<GraphColumn>,
	/// Initial widths of all visible columns at press (px at the graph's zoom).
	initial:          Vec<f32>,
	/// Persisted preferred widths of all visible columns snapshotted at press.
	preferred:        Vec<f32>,
	/// Whether `graph_column_width` was `None` (auto-fit) at press.
	graph_was_auto:   bool,
	/// Whether `message_column_width` was `None` (auto-fit) at press.
	message_was_auto: bool,
	/// Pointer x at press.
	x0:               f32,
	/// The graph's zoom at press.
	z:                stencil_ui::Zoom,
}

/// Horizontal column-header drag-to-reorder state.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ColDrag {
	/// Column being dragged.
	col:    GraphColumn,
	/// Pointer x at press.
	x0:     f32,
	/// Drag has passed [`COL_DRAG_THRESHOLD`].
	active: bool,
	/// Hovered destination `(column, drop_after)`.
	target: Option<(GraphColumn, bool)>,
}

/// Uniform row height for the virtualized Author filter popover list (px).
const AF_ROW_H: f32 = 38.0;
/// Maximum viewport height for the virtualized Author filter popover list (px).
const AF_LIST_MAX_H: f32 = 248.0;

/// Open Author filter popover anchored to the Author column header.
#[derive(Clone, Debug)]
struct AuthorPop {
	/// The `.pop.kg-af-pop` layer node.
	layer:     NodeId,
	/// The Author column header filter button that opened the popover.
	anchor:    NodeId,
	/// The search input inside the popover.
	input:     NodeId,
	/// The virtualized `.kg-af-list` container inside the popover.
	list:      NodeId,
	/// Current search query filtering the author list inside the popover.
	query:     String,
	/// Current filtered author entries backing the virtual list.
	authors:   Rc<Vec<AuthorEntry>>,
	/// Last rendered author row count, used to reposition a top-flipped popover
	/// when filtering changes its height.
	row_count: Option<usize>,
}

/// What the footer under the rows shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Foot {
	/// Nothing (no repository, or desktop paging handled by the `+1`
	/// virtualized row).
	None,
	/// Shimmering placeholder rows (first load).
	Skeleton,
	/// No commits yet.
	Empty {
		/// The working tree has changes to commit.
		dirty:  bool,
		/// `HEAD` points to an unborn branch (fresh `git init`).
		unborn: bool,
	},
	/// The active ref visibility filter matched no commits.
	VisibilityEmpty {
		/// Solo mode (or Smart Branches) is active.
		soloing: bool,
	},
	/// Commits exist, but none pass the active author/search filter.
	FilteredEmpty {
		/// Older unloaded history may still contain matching commits.
		has_more: bool,
	},
	/// Older history is loading (phone footer).
	Loading,
	/// More history exists; a button pages it in (phone footer).
	More,
	/// The first commit is loaded.
	End {
		/// Visible commits shown.
		shown:    usize,
		/// Total loaded commits.
		total:    usize,
		/// Whether an author or search filter is active.
		filtered: bool,
	},
}

impl Foot {
	fn for_repo(repo: Option<&RepoSession>, visible_len: Option<usize>, phone: bool) -> Self {
		let Some(repo) = repo else {
			return Self::None;
		};
		let snap = &repo.snap;
		if snap.commits.is_empty() {
			if !repo.ready {
				Self::Skeleton
			} else if !phone && repo.visibility.is_filtered() {
				Self::VisibilityEmpty { soloing: repo.visibility.is_soloing() }
			} else {
				Self::Empty { dirty: snap.working.is_dirty(), unborn: snap.is_unborn() }
			}
		} else if repo.loading_more() {
			if phone
				|| (repo.is_graph_filtered()
					&& visible_len.unwrap_or_else(|| repo.visible_commits().len()) == 0)
			{
				Self::Loading
			} else {
				Self::None
			}
		} else if !phone
			&& repo.is_graph_filtered()
			&& visible_len.unwrap_or_else(|| repo.visible_commits().len()) == 0
		{
			Self::FilteredEmpty { has_more: repo.can_load_more() }
		} else if repo.can_load_more() {
			if phone { Self::More } else { Self::None }
		} else if !phone && repo.is_graph_filtered() {
			Self::End {
				shown:    visible_len.unwrap_or_else(|| repo.visible_commits().len()),
				total:    snap.commits.len(),
				filtered: true,
			}
		} else if let Some(shown) = visible_len {
			Self::End { shown, total: snap.commits.len(), filtered: shown != snap.commits.len() }
		} else {
			Self::End { shown: snap.commits.len(), total: snap.commits.len(), filtered: false }
		}
	}

	/// The footer's height.
	#[expect(clippy::cast_precision_loss, reason = "a small row count")]
	fn height(&self) -> f32 {
		match self {
			Self::None => 0.0,
			Self::Skeleton => SKELETON_ROWS as f32 * ROW_H,
			Self::Empty { .. } | Self::VisibilityEmpty { .. } => EMPTY_H,
			Self::FilteredEmpty { .. } | Self::Loading | Self::More | Self::End { .. } => FOOT_H,
		}
	}
}

/// A ref chip on a commit row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Chip {
	/// What it stands for.
	kind:     ChipKind,
	/// Short name.
	name:     String,
	/// Remotes carrying the branch at this commit.
	remotes:  Vec<String>,
	/// The checked-out branch or detached `HEAD`.
	head:     bool,
	/// Pinned to column 0.
	pinned:   bool,
	/// Commits ahead of upstream (local branches only).
	ahead:    u32,
	/// Commits behind upstream (local branches only).
	behind:   u32,
	/// Configured upstream name (`origin/main`), if any.
	upstream: Option<String>,
	/// Propagated ghost ref from a descendant commit.
	ghost:    bool,
}

/// The kind of a [`Chip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChipKind {
	/// A local branch (maybe with remote-tracking twins).
	Local,
	/// Remote-tracking branches only.
	Remote,
	/// A tag.
	Tag,
	/// A linked worktree's `HEAD`.
	Worktree,
	/// An ovnfs checkout's `HEAD`.
	Checkout,
	/// A detached `HEAD`.
	Detached,
}

impl ChipKind {
	/// The chip of a working tree of `kind`.
	const fn of(kind: WorktreeKind) -> Self {
		match kind {
			WorktreeKind::Linked => Self::Worktree,
			WorktreeKind::Checkout => Self::Checkout,
		}
	}

	/// The chip kind of `label`.
	const fn of_label(label: &RefLabel) -> Self {
		match label.kind {
			RefKind::Branch if label.local => Self::Local,
			RefKind::Branch => Self::Remote,
			RefKind::Tag => Self::Tag,
			RefKind::Worktree if label.checkout => Self::Checkout,
			RefKind::Worktree => Self::Worktree,
			RefKind::Head => Self::Detached,
		}
	}
}

impl Chip {
	/// The chip for `label` (without branch upstream metadata).
	fn of(label: &RefLabel, pinned: Option<&str>) -> Self {
		Self {
			kind:     ChipKind::of_label(label),
			name:     label.name.clone(),
			remotes:  label.remotes.clone(),
			head:     label.head,
			pinned:   ref_label::label_is_pinned(label, pinned),
			ahead:    0,
			behind:   0,
			upstream: None,
			ghost:    false,
		}
	}

	/// The chip for `label`, enriched with O(1) upstream ahead/behind metadata
	/// from `meta` when it represents a non-ghost local branch.
	fn of_with_meta(
		label: &RefLabel,
		meta: &LocalBranchMeta,
		ghost: bool,
		pinned: Option<&str>,
	) -> Self {
		let mut chip = Self::of(label, pinned);
		chip.ghost = ghost;
		if ghost {
			// A propagated ghost ref on an ancestor commit is not checked out.
			chip.head = false;
		}
		if !ghost
			&& chip.kind == ChipKind::Local
			&& let Some((ahead, behind, upstream)) = meta.get(&chip.name)
		{
			chip.ahead = *ahead;
			chip.behind = *behind;
			chip.upstream.clone_from(upstream);
		}
		chip
	}

	/// Whether this chip carries a non-zero upstream ahead/behind badge.
	const fn has_upstream_badge(&self) -> bool {
		matches!(self.kind, ChipKind::Local) && !self.ghost && (self.ahead > 0 || self.behind > 0)
	}

	/// Tooltip for the upstream ahead/behind badge: what a double click on it
	/// does ([`upstream_sync`]).
	fn upstream_title(&self) -> String {
		let upstream = self.upstream.as_deref().unwrap_or("upstream");
		match (self.behind > 0, self.ahead > 0) {
			(true, true) if !self.head => tr!(
				"git.graph.upstream_behind_ahead_checkout",
				behind = self.behind,
				ahead = self.ahead,
				upstream = upstream
			),
			(true, true) => tr!(
				"git.graph.upstream_behind_ahead_pull",
				behind = self.behind,
				ahead = self.ahead,
				upstream = upstream
			),
			(true, false) => {
				tr!("git.graph.upstream_behind_pull", behind = self.behind, upstream = upstream)
			},
			(false, true) => {
				tr!("git.graph.upstream_ahead_push", ahead = self.ahead, upstream = upstream)
			},
			(false, false) => String::new(),
		}
	}

	/// The ref it names for checkout, menus and drags (`origin/x` for a
	/// remote-only branch).
	fn target(&self) -> String {
		match (self.kind, self.remotes.first()) {
			(ChipKind::Remote, Some(remote)) => format!("{remote}/{}", self.name),
			_ => self.name.clone(),
		}
	}

	/// The ref target for dragging (`None` for checkouts, detached worktrees,
	/// and propagated ghost refs).
	fn drag_target(&self, commit: &str, snap: &Snapshot) -> Option<RefTarget> {
		if self.ghost {
			return None;
		}
		let full_remotes = || {
			self
				.remotes
				.iter()
				.map(|r| format!("{r}/{}", self.name))
				.collect::<Vec<_>>()
		};
		match self.kind {
			ChipKind::Local => {
				if self.remotes.is_empty() {
					Some(RefTarget::branch(self.target()))
				} else {
					Some(RefTarget::coalesced(self.target(), full_remotes()))
				}
			},
			ChipKind::Remote => Some(RefTarget::coalesced(self.target(), full_remotes())),
			ChipKind::Tag => Some(RefTarget::tag(self.name.clone())),
			ChipKind::Detached => Some(RefTarget::detached(commit)),
			ChipKind::Worktree => snap
				.worktrees
				.iter()
				.find(|w| w.kind == WorktreeKind::Linked && w.name == self.name)
				.and_then(|w| w.branch.as_deref())
				.map(RefTarget::branch),
			ChipKind::Checkout => None,
		}
	}

	/// Its icon (a pin glyph when pinned and not the checked-out `HEAD`).
	const fn icon(&self) -> Icon {
		if !self.ghost && self.pinned && !self.head {
			return Icon::Pin;
		}
		let (kind, local) = match self.kind {
			ChipKind::Local => (RefKind::Branch, true),
			ChipKind::Remote => (RefKind::Branch, false),
			ChipKind::Tag => (RefKind::Tag, false),
			ChipKind::Worktree | ChipKind::Checkout => (RefKind::Worktree, false),
			ChipKind::Detached => (RefKind::Head, false),
		};
		ref_label::icon(ref_label::Identity {
			kind,
			local,
			head: self.head && !self.ghost,
			checkout: matches!(self.kind, ChipKind::Checkout),
		})
	}

	/// Its CSS kind class.
	const fn class(&self) -> &'static str {
		match self.kind {
			ChipKind::Local => "br",
			ChipKind::Remote => "rm",
			ChipKind::Tag => "tg",
			ChipKind::Worktree | ChipKind::Checkout => "wt",
			ChipKind::Detached => "hd",
		}
	}

	/// The tooltip.
	fn title(&self) -> String {
		let remotes = || {
			self
				.remotes
				.iter()
				.map(|r| format!("{r}/{}", self.name))
				.collect::<Vec<_>>()
				.join(", ")
		};
		match self.kind {
			ChipKind::Local if self.remotes.is_empty() => {
				tr!("git.graph.value_double_click_to_check_out", value = &self.name)
			},
			ChipKind::Local => tr!(
				"git.graph.value_value2_double_click_to_check",
				value = &self.name,
				value2 = remotes()
			),
			ChipKind::Remote => tr!("git.graph.value_double_click_to_check_out", value = remotes()),
			ChipKind::Tag => tr!("git.graph.tag_value_double_click_to_check", value = &self.name),
			ChipKind::Worktree => {
				tr!("git.graph.worktree_value_double_click_to_open", value = &self.name)
			},
			ChipKind::Checkout => {
				tr!("git.graph.ovnfs_checkout_value_double_click_to", value = &self.name)
			},
			ChipKind::Detached => tr!("git.graph.detached_head").into_owned(),
		}
	}

	/// Estimated rendered width (px) for fitting chips into the column.
	#[expect(clippy::cast_precision_loss, reason = "short names")]
	fn width(&self) -> f32 {
		let text = self.name.chars().count() as f32 * 6.0;
		let badge = match self.kind {
			ChipKind::Local if !self.remotes.is_empty() => {
				17.0 + if self.remotes.len() > 1 { 8.0 } else { 0.0 }
			},
			ChipKind::Remote if self.remotes.len() > 1 => 14.0,
			_ => 0.0,
		};
		let upstream = if self.has_upstream_badge() {
			14.0
				+ if self.ahead > 0 && self.behind > 0 {
					28.0
				} else {
					14.0
				}
		} else {
			0.0
		};
		26.0 + text + badge + upstream
	}

	/// Estimated rendered width accounting for narrow icon-only collapse.
	fn width_in(&self, narrow: bool) -> f32 {
		if narrow { CHIP_NARROW_W } else { self.width() }
	}
}

/// Chips a row measures in `avail` px: one more than fit at their
/// narrowest, so none past them can show.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a small count")]
fn chip_scan(avail: f32) -> usize {
	(avail.max(0.0) / (CHIP_MIN_W + CHIP_GAP)) as usize + 1
}

/// How many chips of a row of `total` show in `avail` px, given the
/// `widths` of its first ones: all when `widths` holds them all and they
/// fit, else as many as fit beside a `+N` chip of `more` px (at least one,
/// which then ellipsizes).
fn fit_chips(widths: &[f32], total: usize, avail: f32, gap: f32, more: f32) -> usize {
	let sum: f32 = widths.iter().sum::<f32>() + gap * px(widths.len().saturating_sub(1));
	if widths.len() == total && sum <= avail {
		return total;
	}
	let mut used = more;
	let mut n = 0;
	for w in widths {
		used += w + gap;
		if used > avail {
			break;
		}
		n += 1;
	}
	n.max(1).min(widths.len())
}

/// The `+N` chip's tooltip: the first [`MORE_TITLE_NAMES`] of the
/// `hidden` chips (`count` in all), then how many more.
fn more_title(hidden: &[Chip], count: usize) -> String {
	let names: Vec<String> = hidden
		.iter()
		.take(MORE_TITLE_NAMES)
		.map(Chip::target)
		.collect();
	let value = names.join(", ");
	if count > names.len() {
		tr!("git.graph.value_and_count_more", value = value, count = count - names.len())
	} else {
		value
	}
}

/// Vertical geometry class for a scrollbar minimap marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MarkerShape {
	/// Tall block (`5..=20` px).
	Block,
	/// Medium full-width line (`2..=4` px).
	FullLine,
	/// Crisp thin line (`1..=2` px).
	ThinLine,
}

/// Relative scale and clamped heights (px) of a [`MarkerShape`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct MarkerShapeMetadata {
	/// Fraction of a scaled row height.
	height_scale: f32,
	/// Minimum rendered height (px).
	min_height:   f32,
	/// Maximum rendered height (px).
	max_height:   f32,
}

/// Returns the sizing parameters for `shape`.
const fn marker_shape_metadata(shape: MarkerShape) -> MarkerShapeMetadata {
	match shape {
		MarkerShape::Block => {
			MarkerShapeMetadata { height_scale: 1.0, min_height: 5.0, max_height: 20.0 }
		},
		MarkerShape::FullLine => {
			MarkerShapeMetadata { height_scale: 0.5, min_height: 2.0, max_height: 4.0 }
		},
		MarkerShape::ThinLine => {
			MarkerShapeMetadata { height_scale: 0.25, min_height: 1.0, max_height: 2.0 }
		},
	}
}

/// Static lane and shape metadata for a [`GraphMarkerType`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MarkerMetadata {
	/// Contiguous horizontal lanes (`0` = left, `1` = middle, `2` = right).
	lanes: &'static [u8],
	/// Height sizing class.
	shape: MarkerShape,
}

/// Returns the lane placement and shape class for `marker`.
const fn marker_metadata(marker: GraphMarkerType) -> MarkerMetadata {
	match marker {
		GraphMarkerType::Stash => MarkerMetadata { lanes: &[0], shape: MarkerShape::Block },
		GraphMarkerType::Remote => MarkerMetadata { lanes: &[2], shape: MarkerShape::Block },
		GraphMarkerType::Local => MarkerMetadata { lanes: &[0], shape: MarkerShape::Block },
		GraphMarkerType::Worktree => MarkerMetadata { lanes: &[2], shape: MarkerShape::Block },
		GraphMarkerType::SearchMatch => MarkerMetadata { lanes: &[1], shape: MarkerShape::ThinLine },
		GraphMarkerType::Pinned => MarkerMetadata { lanes: &[1, 2], shape: MarkerShape::Block },
		GraphMarkerType::CheckedOut => MarkerMetadata { lanes: &[0, 1], shape: MarkerShape::Block },
		GraphMarkerType::Head => MarkerMetadata { lanes: &[0, 1], shape: MarkerShape::Block },
		GraphMarkerType::Selected => {
			MarkerMetadata { lanes: &[0, 1, 2], shape: MarkerShape::FullLine }
		},
	}
}

/// Pixel rectangle occupied by a single marker on the minimap rail (local px).
#[derive(Clone, Copy, Debug, PartialEq)]
struct MarkerRect {
	/// Left offset inside the rail (px).
	x:      f32,
	/// Top offset inside the rail (px).
	y:      f32,
	/// Marker width spanning its assigned lanes (px).
	width:  f32,
	/// Clamped marker height (px).
	height: f32,
}

/// Computes the local-px rectangle for `marker` at `row_index` out of
/// `total_rows` on a minimap rail `rail_width` wide and `viewport_height`
/// tall, centered on the row band midpoint and clamped inside
/// `[0.0, (viewport_height - h).max(0.0)]`.
fn marker_rect(
	marker: GraphMarkerType,
	row_index: usize,
	total_rows: usize,
	viewport_height: f32,
	rail_width: f32,
) -> MarkerRect {
	if total_rows == 0 || viewport_height <= 0.0 || rail_width <= 0.0 {
		return MarkerRect { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
	}
	let meta = marker_metadata(marker);
	let shape = marker_shape_metadata(meta.shape);
	let raw_h = (viewport_height / total_rows as f32) * shape.height_scale;
	let h = raw_h
		.clamp(shape.min_height, shape.max_height)
		.min(viewport_height);
	let mid = ((row_index as f32 + 0.5) / total_rows as f32) * viewport_height;
	let y = (mid - 0.5 * h).clamp(0.0, (viewport_height - h).max(0.0));
	let lane_width = rail_width / GRAPH_SCROLL_MARKER_LANES as f32;
	let x = f32::from(meta.lanes[0]) * lane_width;
	let width = lane_width * meta.lanes.len() as f32;
	MarkerRect { x, y, width, height: h }
}

/// Maps a local pointer coordinate `y` along a minimap track `track_height`
/// tall to the corresponding virtual row index in `0..total_rows`.
#[cfg(test)]
fn minimap_row_from_y(y: f32, total_rows: usize, track_height: f32) -> usize {
	if total_rows == 0 || track_height <= 0.0 {
		return 0;
	}
	let frac = (y / track_height).clamp(0.0, 1.0);
	let idx = (frac * total_rows as f32).floor() as usize;
	idx.min(total_rows - 1)
}

/// Maps a local pointer coordinate `y` along a minimap track `track_height`
/// tall to a clamped vertical `scroll_top` that centers the targeted commit
/// row across the full `content_height`.
fn minimap_scroll_top(y: f32, track_height: f32, content_height: f32, viewport_height: f32) -> f32 {
	let max_scroll = (content_height - viewport_height).max(0.0);
	if track_height <= 0.0 || max_scroll <= 0.0 {
		return 0.0;
	}
	let frac = (y / track_height).clamp(0.0, 1.0);
	(frac * content_height - viewport_height * 0.5).clamp(0.0, max_scroll)
}

/// How a programmatic commit jump aligns the target row vertically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollAlignment {
	/// Target is within one viewport of the visible range: minimal scroll.
	Auto,
	/// Target is more than one viewport away (or viewport is tiny): centered.
	Center,
}

/// Target vertical scroll offset and chosen alignment for a programmatic jump.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScrollTarget {
	/// New vertical scroll offset in px (clamped `>= 0.0`).
	top:       f32,
	/// Whether the jump uses minimal (`Auto`) or centered (`Center`) alignment.
	alignment: ScrollAlignment,
}

/// Computes where to scroll vertically to bring the row at `target_top`
/// (`row_height` tall) into a viewport `viewport_height` tall scrolled to
/// `scroll_top`.
///
/// Returns `None` when the row is already fully visible. Rows within one
/// viewport of the visible range scroll minimally (`ScrollAlignment::Auto`);
/// farther rows center vertically (`ScrollAlignment::Center`).
fn scroll_to_row(
	target_top: f32,
	row_height: f32,
	scroll_top: f32,
	viewport_height: f32,
) -> Option<ScrollTarget> {
	if viewport_height <= 0.0 || row_height <= 0.0 {
		return None;
	}
	if target_top >= scroll_top && target_top + row_height <= scroll_top + viewport_height {
		return None;
	}
	let far = target_top + row_height < scroll_top - viewport_height
		|| target_top > scroll_top + 2.0 * viewport_height;
	if far || viewport_height < row_height * 3.0 {
		return Some(ScrollTarget {
			top:       (target_top + row_height * 0.5 - viewport_height * 0.5).max(0.0),
			alignment: ScrollAlignment::Center,
		});
	}
	let top = if target_top < scroll_top {
		target_top - row_height
	} else {
		target_top + 2.0 * row_height - viewport_height
	};
	Some(ScrollTarget { top: top.max(0.0), alignment: ScrollAlignment::Auto })
}

/// Computes a new horizontal scroll offset to center `lane_x` when lanes
/// overflow `viewport_width` (`content_width > viewport_width`).
///
/// Returns `None` when there is no horizontal overflow or `lane_x` already lies
/// comfortably inside
/// `[scroll_left + edge_margin, scroll_left + viewport_width - edge_margin]`.
fn horizontal_lane_scroll(
	lane_x: f32,
	scroll_left: f32,
	viewport_width: f32,
	content_width: f32,
	edge_margin: f32,
) -> Option<f32> {
	let max_scroll = content_width - viewport_width;
	if viewport_width <= 0.0 || max_scroll <= 0.5 {
		return None;
	}
	let margin = edge_margin.clamp(0.0, viewport_width * 0.25);
	if lane_x >= scroll_left + margin && lane_x <= scroll_left + viewport_width - margin {
		return None;
	}
	let centered = (lane_x - viewport_width * 0.5).clamp(0.0, max_scroll);
	if (centered - scroll_left).abs() < 0.5 {
		None
	} else {
		Some(centered)
	}
}

/// Whether scrolling to `(scroll_top, viewport_height)` inside a list
/// `content_height` px tall should trigger lazy loading of older commits
/// (within [`GRAPH_ROW_LAZY_LOAD_COMMITS_OFFSET`] px of the bottom).
const fn should_lazy_load(
	scroll_top: f32,
	viewport_height: f32,
	content_height: f32,
	can_load_more: bool,
	loading_more: bool,
) -> bool {
	can_load_more
		&& !loading_more
		&& content_height > 0.0
		&& scroll_top + viewport_height >= content_height - GRAPH_ROW_LAZY_LOAD_COMMITS_OFFSET
}

/// Localized display label for a [`TimelineBucket`].
fn timeline_label(bucket: TimelineBucket) -> String {
	match bucket {
		TimelineBucket::Today => tr!("git.graph.timeline_today").into_owned(),
		TimelineBucket::Yesterday => tr!("git.graph.timeline_yesterday").into_owned(),
		TimelineBucket::ThisWeek => tr!("git.graph.timeline_this_week").into_owned(),
		TimelineBucket::LastWeek => tr!("git.graph.timeline_last_week").into_owned(),
		TimelineBucket::ThisMonth => tr!("git.graph.timeline_this_month").into_owned(),
		TimelineBucket::LastMonth => tr!("git.graph.timeline_last_month").into_owned(),
		TimelineBucket::MonthYear { year, month } => Date::new(year, month, 1)
			.map_or_else(|_| format!("{year}-{month:02}"), stencil_time::date::month_year),
		TimelineBucket::Year(year) => year.to_string(),
	}
}

/// Updates the floating top-of-viewport timeline badge for `scroll_top` (local
/// px).
fn update_timeline_badge(
	doc: &mut Document,
	badge: NodeId,
	overlay: &RefCell<TimelineOverlay>,
	scroll_top: f32,
) {
	if !doc.contains(badge) {
		return;
	}
	let st = overlay.borrow();
	if st.phone || st.item_buckets.is_empty() || st.row_height <= 0.0 {
		doc.toggle_class(badge, "on", false);
		return;
	}
	let top_item = (scroll_top.max(0.0) / st.row_height).floor() as usize;
	let idx = top_item.min(st.item_buckets.len() - 1);
	let Some(bucket) = st.item_buckets[idx..]
		.iter()
		.copied()
		.flatten()
		.next()
		.or_else(|| {
			st.item_buckets[..idx]
				.iter()
				.rev()
				.copied()
				.flatten()
				.next()
		})
	else {
		doc.toggle_class(badge, "on", false);
		return;
	};
	drop(st);
	let show = scroll_top > 1.0;
	doc.toggle_class(badge, "on", show);
	doc.memo::<TimelineBucket, _>(badge, bucket, |doc, node| {
		doc.set_text(node, &timeline_label(bucket));
	});
}

/// Reads `node`'s last computed zoom without flushing layout.
fn cached_zoom(doc: &Document, node: NodeId) -> stencil_ui::Zoom {
	let z = if doc.contains(node) {
		doc.node(node).style().computed.zoom()
	} else {
		1.0
	};
	stencil_ui::Zoom::new(if z > 0.01 { z } else { 1.0 }).at_least(0.01)
}

/// Jumps the scroller to center the commit row under `pointer_y` (window px)
/// on the 3-lane minimap rail.
fn jump_minimap(
	doc: &mut Document,
	scroller: NodeId,
	minimap: NodeId,
	state: &RefCell<MinimapState>,
	pointer_y: f32,
) {
	if !doc.contains(scroller) || !doc.contains(minimap) {
		return;
	}
	let z = cached_zoom(doc, scroller);
	let track = doc.rect_now(minimap).raw();
	let local_y = z.local(pointer_y - track.y);
	let track_h = z.local(track.h);
	let vp_h = z.local(doc.rect_now(scroller).raw().h);
	let max_y = z.local(doc.max_scroll(scroller).y);
	let (content_h, left) = {
		let st = state.borrow();
		let ch = if max_y > 0.0 {
			max_y + vp_h
		} else {
			st.content_height
				.max(st.total_rows as f32 * st.row_height.max(ROW_H))
		};
		(ch, doc.node(scroller).scroll.x)
	};
	let target_top = minimap_scroll_top(local_y, track_h, content_h, vp_h);
	{
		let mut st = state.borrow_mut();
		st.scroll_top = target_top;
		st.viewport_height = vp_h;
		st.content_height = content_h;
	}
	doc.scroll_to(scroller, left, z.window(target_top), ScrollBehavior::Instant);
	doc.mark_paint(minimap);
}

/// `usize` → px.
#[expect(clippy::cast_precision_loss, reason = "row counts stay far below 2^24")]
const fn px(n: usize) -> f32 {
	n as f32
}

/// Git block `id`'s graph.
fn graph(stage: &Stage, id: u64) -> Option<&Graph> {
	stage
		.registered::<crate::view::git::GitView>(id)
		.map(|v| &v.graph)
}

/// Git block `id`'s graph, mutably (borrowing only the stage, so the
/// document stays usable beside it).
fn graph_mut(stage: &mut Stage, id: u64) -> Option<&mut Graph> {
	stage
		.registered_mut::<crate::view::git::GitView>(id)
		.map(|v| &mut v.graph)
}

/// Mounted row `item` of git block `id`'s graph.
fn slot(app: &Tern, id: u64, item: usize) -> Option<Slot> {
	graph(&app.stage, id).and_then(|g| g.slots.iter().find(|s| s.item == item).copied())
}

/// Installs document-level graph listeners (holding `Meta`/`Ctrl` dims
/// unrelated rows while a single commit is selected; clicking outside cancels
/// an active inline create-ref form).
/// Tracks whether any git block currently has an active inline/floating
/// create-ref input so the global `body` `PointerDown` listener does zero
/// wakeups when inactive.
struct CreateRefActive(Rc<Cell<bool>>);

/// Updates the body-level [`CreateRefActive`] gate from all mounted git blocks.
fn sync_create_ref_active(app: &Tern) {
	let active = super::mounted(app)
		.into_iter()
		.any(|id| graph(&app.stage, id).is_some_and(|g| g.create_ref.is_some()));
	let body = app.ui.body();
	if let Some(flag) = app.ui.state::<CreateRefActive>(body) {
		flag.0.set(active);
	}
}

/// Last [`Composer::stamp`] applied to a mounted `.kg-wip-in` element.
struct WipInputStamp(u64);

/// Installs document-level listeners for delayed `Meta`/`Ctrl` dimming and
/// outside-click cancellation of inline ref creation.
pub(in crate::view::git) fn install(app: &mut Tern) {
	let body = app.ui.body();
	let any_mod_active = Rc::new(Cell::new(false));
	let create_ref_active = Rc::new(Cell::new(false));
	app.ui
		.set_state(body, CreateRefActive(Rc::clone(&create_ref_active)));
	let mod_down = Rc::clone(&any_mod_active);
	app.ui.on(body, EventKind::KeyDown, move |doc, ev| {
		let is_mod = matches!(
			ev.key,
			Some(Key::Other(
				Code::MetaLeft | Code::MetaRight | Code::ControlLeft | Code::ControlRight
			))
		);
		if !is_mod && !mod_down.get() {
			return;
		}
		// Only engage modifier-hold dimming when the key event targets a git
		// block (`.gb`), avoiding wakeups on terminal/editor tabs.
		let in_git = doc.closest(ev.target, ".gb").is_some();
		if !in_git && !mod_down.get() {
			return;
		}
		let typing = doc
			.focused()
			.is_some_and(|n| matches!(doc.node(n).tag(), Some(Tag::Input | Tag::Textarea)));
		let next_mod = is_mod && in_git && !typing;
		if next_mod == mod_down.get() {
			return;
		}
		mod_down.set(next_mod);
		crate::view::defer_tracked(doc, move |app| {
			if next_mod {
				let Some(pane) = app.session.focused() else {
					return;
				};
				if pane.git().is_none() {
					return;
				}
				set_dim_modifier(app, pane.id, true);
			} else {
				for id in super::mounted(app) {
					set_dim_modifier(app, id, false);
				}
			}
		});
	});
	let mod_up = Rc::clone(&any_mod_active);
	app.ui.on(body, EventKind::KeyUp, move |doc, ev| {
		if !mod_up.get() {
			return;
		}
		let is_mod = matches!(
			ev.key,
			Some(Key::Other(
				Code::MetaLeft | Code::MetaRight | Code::ControlLeft | Code::ControlRight
			))
		);
		if is_mod && mod_up.replace(false) {
			crate::view::defer_tracked(doc, |app| {
				for id in super::mounted(app) {
					set_dim_modifier(app, id, false);
				}
			});
		}
	});
	app.ui.on(body, EventKind::FocusOut, move |doc, _| {
		if any_mod_active.replace(false) {
			crate::view::defer_tracked(doc, |app| {
				for id in super::mounted(app) {
					set_dim_modifier(app, id, false);
				}
			});
		}
	});
	app.ui.on(body, EventKind::PointerDown, move |doc, ev| {
		if !create_ref_active.get() {
			return;
		}
		let inside_create = doc
			.closest(ev.target, ".kg-create-ref, .kg-create-ref-float")
			.is_some();
		if !inside_create {
			crate::view::defer_tracked(doc, |app| {
				for id in super::mounted(app) {
					if graph(&app.stage, id).is_some_and(|g| g.create_ref.is_some()) {
						cancel_create_ref(app, id, false);
					}
				}
			});
		}
	});
}

/// Cancels any pending 15-minute timeline refresh timer on git block `id`.
fn clear_timeline_timer(app: &mut Tern, id: u64) {
	let cancel =
		graph_mut(&mut app.stage, id).and_then(|g| g.timeline_timer.take().map(|t| (g.root, t)));
	if let Some((root, timer)) = cancel {
		app.ui.cancel_timer_for(root, timer);
	}
}

/// Returns whether git block `id` is currently visible in the active tab and
/// mounted in the document without a `hidden` ancestor.
fn is_block_visible(app: &Tern, id: u64, root: NodeId) -> bool {
	if !app.ui.contains(root) {
		return false;
	}
	let tab_visible = app
		.session
		.tab()
		.is_some_and(|tab| tab.visible().contains(&id));
	if !tab_visible {
		return false;
	}
	!app
		.ui
		.inclusive_ancestors(root)
		.any(|n| app.ui.attr(n, "hidden").is_some())
}

/// Cleans up transient popovers and cancels periodic/delayed timers when git
/// block `id` is hidden or switched away from.
pub fn on_hide(app: &mut Tern, id: u64) {
	close_author_popover(app, id);
	close_ref_popover(app, id);
	clear_dim_timer(app, id);
	clear_timeline_timer(app, id);
	let had_sig = graph_mut(&mut app.stage, id).is_some_and(|g| {
		g.dim.mod_key = false;
		g.dim.trigger = None;
		g.dim.engaged = false;
		g.sig_hover_anchor.take().is_some()
	});
	if had_sig {
		peek::close_detached(app);
	}
}

/// Cleans up floating overlays and timers when git block `id` detaches.
pub(in crate::view::git) fn detach(app: &mut Tern, id: u64) {
	close_ref_popover(app, id);
	clear_dim_timer(app, id);
	clear_timeline_timer(app, id);
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.create_ref = None;
		g.dim.trigger = None;
		g.dim.engaged = false;
		g.dim.mod_key = false;
		g.sig_hover_anchor.set(None);
		g.unmount_pending.set(false);
	}
	sync_create_ref_active(app);
}

/// Closes inline ref creation or the ref stack popover on Escape; returns
/// whether anything closed.
pub fn escape(app: &mut Tern, id: u64) -> bool {
	clear_ref_hover_dim(app, id);
	if graph(&app.stage, id).is_some_and(|g| g.create_ref.is_some()) {
		cancel_create_ref(app, id, true);
		return true;
	}
	if graph(&app.stage, id).is_some_and(|g| g.ref_popover.is_some()) {
		close_ref_popover(app, id);
		return true;
	}
	close_author_popover(app, id)
}

/// Starts inline ref creation (`CreateRefNode` / `FloatingCreateRefNode`) on
/// commit `sha` in git block `id`.
pub fn start_create_ref(app: &mut Tern, id: u64, sha: &str, kind: CreateRefKind) {
	close_ref_popover(app, id);
	super::with_repo(app, id, |repo, _| {
		repo.jump(sha);
	});
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.create_ref =
			Some(CreateRef { sha: sha.to_owned(), kind, value: String::new(), edge: None });
		g.epoch += 1;
	}
	sync_create_ref_active(app);
	app.render();
	focus_create_ref(app, id);
}

/// Opens the frosted-glass ref stack popover while dragging a ref over a
/// collapsed `+N` overflow chip.
pub(in crate::view::git) fn open_ref_popover_for_drag(
	app: &mut Tern,
	id: u64,
	commit: &str,
	anchor: NodeId,
) {
	if graph(&app.stage, id)
		.and_then(|g| g.ref_popover.as_ref())
		.is_some_and(|p| p.commit == commit)
	{
		return;
	}
	open_ref_popover(app, id, anchor, commit);
	refdrag::refresh_droppables(app);
}

/// Closes any open ref stack popovers across every mounted git block.
pub(in crate::view::git) fn close_ref_popover_every(app: &mut Tern) {
	for id in super::mounted(app) {
		close_ref_popover(app, id);
	}
}

/// Syncs the primary WIP row's inline summary input across every mounted git
/// block on `root` without stealing focus (updating `model.wips`, `RowSource`,
/// and any mounted `.kg-wip-in` value + width).
pub(in crate::view::git) fn sync_wip_summary_every(app: &mut Tern, root: &Place) {
	let Some((summary, stamp)) = app
		.session
		.repos
		.get(root)
		.map(|r| (r.composer.summary.clone(), r.composer.stamp))
	else {
		return;
	};
	for id in super::mounted(app) {
		if super::root(app, id).as_ref() != Some(root) {
			continue;
		}
		let update = graph_mut(&mut app.stage, id).and_then(|g| {
			let model = g.model.as_mut()?;
			model.composer_summary.clone_from(&summary);
			let wip_idx = model.wips.iter().position(|w| w.linked.is_none())?;
			let changed = model.wips[wip_idx].name != summary;
			if changed {
				model.wips[wip_idx].name.clone_from(&summary);
				g.labels += 1;
			}
			let item_idx = model
				.items
				.iter()
				.position(|&it| it == GraphItem::Wip(wip_idx))?;
			let slot_root = g.slots.iter().find(|s| s.item == item_idx).map(|s| s.root);
			Some((Rc::new(model.wips.clone()), g.epoch, g.labels, slot_root, changed))
		});
		let Some((next_wips, epoch, labels, slot_root, changed)) = update else {
			continue;
		};
		if let Some(HistoryHandle { rows, .. }) = history(app, id)
			&& let Some(src) = app.ui.state_mut::<RowSource>(rows)
		{
			src.wips = next_wips;
			src.labels = labels;
			src.wip_stamp = stamp;
		}
		if let Some(row) = slot_root
			&& app.ui.contains(row)
		{
			if let Some(input) = app
				.ui
				.query_all_in(row, ".kg-wip-in")
				.ok()
				.and_then(|v| v.into_iter().next())
			{
				let stamp_changed = app
					.ui
					.state::<WipInputStamp>(input)
					.is_none_or(|s| s.0 != stamp);
				if stamp_changed || app.ui.focused() != Some(input) {
					if app.ui.input_value(input) != summary {
						app.ui.set_input_value(input, &summary);
					}
					app.ui
						.style(input)
						.set(P::Width, Length::Px(wip_input_width(&summary)));
				}
				app.ui.set_state(input, WipInputStamp(stamp));
				app.ui.set_state(row, Filled(epoch, labels));
			} else if changed {
				refresh(app, id);
			}
		}
	}
}

// ------------------------------------------------------------------- mount

/// Typed actions emitted by controls inside [`Graph`].
#[derive(Clone)]
enum GraphAction {
	OpenSearch,
	Search,
	ToggleSearchMode,
	StepSearch(isize),
	CloseSearch,
	SelectMainWip,
	CreateInitialCommit,
	LoadMore,
	ChipClick(String),
	ChipSelect {
		commit: String,
		extend: bool,
		toggle: bool,
	},
	ChipOpen(Chip),
	ChipMenu {
		chip:   Chip,
		commit: String,
		x:      f32,
		y:      f32,
	},
	UpstreamSync {
		branch:  String,
		ahead:   u32,
		behind:  u32,
		is_head: bool,
	},
	RefHover {
		commit: String,
		name:   String,
	},
	RefLeave,
	MoreHover {
		anchor: NodeId,
		commit: String,
	},
	MoreLeave,
	/// The `+N` chip's menu: commit `commit`'s refs past the first `skip`.
	MoreMenu {
		anchor: NodeId,
		commit: String,
		skip:   usize,
	},
	JumpPinned,
	UnpinBranch,
	ClearSolo,
	ResetVisibility,
	VisibilityMenu(NodeId),
	CreateRefInput(String),
	CreateRefSubmit,
	CreateRefCancel,
	WipSummaryInput(String),
	WipCommit {
		push: bool,
	},
	OpenWorktree(PathBuf),
}

/// Handles a [`GraphAction`] for git block `id`.
fn on_action(app: &mut Tern, id: u64, action: &GraphAction) {
	match action {
		GraphAction::OpenSearch => {
			super::with_repo(app, id, |repo, _| repo.open_search());
			app.render();
			focus_search(app, id);
		},
		GraphAction::Search => {
			let (Some(HistoryHandle { input, .. }), Some(root)) =
				(history(app, id), super::root(app, id))
			else {
				return;
			};
			let query = app.ui.input_value(input);
			app.session
				.repos
				.with(&root, |repo, _| repo.set_search(query));
			app.render();
		},
		GraphAction::ToggleSearchMode => {
			if crate::view::phone::on(app) {
				return;
			}
			super::with_repo(app, id, |repo, _| repo.toggle_search_mode());
			app.render();
		},
		GraphAction::StepSearch(delta) => step_search(app, id, *delta),
		GraphAction::CloseSearch => close_search(app, id),
		GraphAction::SelectMainWip => select_tree(app, id, None),
		GraphAction::CreateInitialCommit => {
			super::with_repo(app, id, |repo, notes| {
				if repo.can_commit() {
					repo.commit(false, notes);
				} else {
					repo.run(Op::InitialCommit { summary: String::from("Initial commit") }, notes);
				}
			});
			app.render();
		},
		GraphAction::LoadMore => {
			super::with_repo(app, id, |repo, _| repo.load_more());
			app.render();
		},
		GraphAction::ChipClick(target) => {
			if refdrag::swallow_click(app) {
				return;
			}
			if let Some(origin) = Origin::block(app, id)
				&& super::dialog::guard_unsaved(app, &origin, super::dialog::AfterUnsaved::Jump {
					target: target.clone(),
				}) {
				app.render();
				return;
			}
			super::with_repo(app, id, |repo, _| {
				repo.close_file();
				repo.jump(target);
			});
			app.render();
		},
		GraphAction::ChipSelect { commit, extend, toggle } => {
			super::with_repo(app, id, |repo, _| {
				repo.select_commit(commit, *extend, *toggle);
			});
			app.render();
		},
		GraphAction::ChipOpen(chip) => {
			close_ref_popover(app, id);
			chip_open(app, id, chip);
		},
		GraphAction::ChipMenu { chip, commit, x, y } => {
			lock_ref_popover(app, id);
			crate::view::touch::haptic(app, Haptic::Medium);
			chip_menu(app, id, chip, commit, *x, *y);
		},
		GraphAction::UpstreamSync { branch, ahead, behind, is_head } => {
			close_ref_popover(app, id);
			upstream_sync(app, id, branch, *ahead, *behind, *is_head);
		},
		GraphAction::RefHover { commit, name } => {
			set_dim_trigger(
				app,
				id,
				Some(DimTrigger::RefHover { commit: commit.clone(), name: name.clone() }),
			);
		},
		GraphAction::RefLeave => clear_ref_hover_dim(app, id),
		GraphAction::MoreHover { anchor, commit } => {
			open_ref_popover(app, id, *anchor, commit);
		},
		GraphAction::MoreLeave => {
			schedule_close_ref_popover(app, id);
		},
		GraphAction::MoreMenu { anchor, commit, skip } => {
			more_menu(app, id, *anchor, commit, *skip);
		},
		GraphAction::JumpPinned => {
			if let Some(origin) = Origin::block(app, id) {
				super::jump_pinned(app, &origin);
			}
		},
		GraphAction::UnpinBranch => {
			if let Some(origin) = Origin::block(app, id) {
				super::edit_visibility(app, &origin, RefVisibility::unpin);
			}
		},
		GraphAction::ClearSolo => {
			if let Some(origin) = Origin::block(app, id) {
				super::edit_visibility(app, &origin, RefVisibility::clear_solo);
			}
		},
		GraphAction::ResetVisibility => {
			if let Some(origin) = Origin::block(app, id) {
				super::edit_visibility(app, &origin, RefVisibility::reset_filters);
			}
		},
		GraphAction::VisibilityMenu(anchor) => {
			if let Some(origin) = Origin::block(app, id) {
				menus::visibility(app, &origin, *anchor);
			}
		},
		GraphAction::CreateRefInput(raw) => update_create_ref_input(app, id, raw),
		GraphAction::CreateRefSubmit => submit_create_ref(app, id),
		GraphAction::CreateRefCancel => cancel_create_ref(app, id, true),
		GraphAction::WipSummaryInput(text) => {
			if let Some(root) = super::root(app, id) {
				app.session
					.repos
					.with(&root, |repo, _| repo.set_summary(text));
				sync_wip_summary_every(app, &root);
			}
			super::changes::composer::sync_every(app);
		},
		GraphAction::WipCommit { push } => {
			if let Some(root) = super::root(app, id) {
				app.session
					.repos
					.with(&root, |repo, notes| repo.commit(*push, notes));
			}
			app.render();
		},
		GraphAction::OpenWorktree(path) => open_worktree(app, id, path),
	}
}

/// The native list owns its virtual geometry and the two keyboard focus
/// destinations. Header motion is local to the scroller's event binding.
struct History;

#[derive(Clone, Copy, Default)]
struct HistoryHandle {
	input:    NodeId,
	track:    NodeId,
	scroller: NodeId,
	rows:     NodeId,
	float_in: Option<NodeId>,
	minimap:  NodeId,
	timeline: NodeId,
	bar:      Option<stencil_kit::ScrollbarHandle>,
}

struct HistoryProps<'a> {
	id:               u64,
	repo:             Option<&'a RepoSession>,
	visible_len:      Option<usize>,
	phone:            bool,
	create_ref:       Option<CreateRef>,
	dim_active:       bool,
	minimap_state:    Rc<RefCell<MinimapState>>,
	timeline_overlay: Rc<RefCell<TimelineOverlay>>,
	unmount_pending:  Rc<Cell<bool>>,
	sig_hover_anchor: Rc<Cell<Option<NodeId>>>,
}

impl RetainedComponent for History {
	type Action = GraphAction;
	type Props<'a> = HistoryProps<'a>;
	type State = HistoryHandle;

	fn mount(
		doc: &mut Document,
		parent: NodeId,
		props: HistoryProps<'_>,
	) -> (NodeId, HistoryHandle) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		let mut handle = HistoryHandle::default();
		history_view(doc, root, &mut handle, props, true);
		(root, handle)
	}

	fn patch(doc: &mut Document, root: NodeId, handle: &mut HistoryHandle, props: HistoryProps<'_>) {
		history_view(doc, root, handle, props, false);
	}
}

fn history(app: &Tern, id: u64) -> Option<HistoryHandle> {
	app.ui
		.component_state::<History>(graph(&app.stage, id)?.root)
		.copied()
}

fn project(app: &mut Tern, id: u64) {
	let phone = crate::view::phone::on(app);
	let Some(view) = app.stage.registered_mut::<super::GitView>(id) else {
		return;
	};
	let visible_len = view
		.graph
		.model
		.as_ref()
		.and_then(|m| m.visible.as_deref().map(Vec::len));
	let props = HistoryProps {
		id,
		repo: app.session.repos.get(&view.root),
		visible_len,
		phone,
		create_ref: view.graph.create_ref.clone(),
		dim_active: view.graph.dim.engaged,
		minimap_state: Rc::clone(&view.graph.minimap),
		timeline_overlay: Rc::clone(&view.graph.timeline_overlay),
		unmount_pending: Rc::clone(&view.graph.unmount_pending),
		sig_hover_anchor: Rc::clone(&view.graph.sig_hover_anchor),
	};
	view.graph.root = ui!(retain &mut app.ui, view.regions.graph =>
		<History props={props} on:action={move |doc, _, action: &GraphAction| {
			let hover = matches!(
				action,
				GraphAction::RefHover { .. }
					| GraphAction::RefLeave
					| GraphAction::MoreHover { .. }
					| GraphAction::MoreLeave
			);
			let action = action.clone();
			// The pointer crosses many chips on its way: what hovering shows
			// draws itself, without presenting every view.
			if hover {
				crate::view::defer_tracked(doc, move |app| on_action(app, id, &action));
			} else {
				crate::view::defer(doc, move |app| on_action(app, id, &action));
			}
			true
		}}/>
	);
	let dark = app.theme == Theme::Dark;
	view.graph.dark.set(dark);
	view.graph.minimap.borrow_mut().dark = dark;
}

fn history_view(
	ui: &mut Document,
	root: NodeId,
	handle: &mut HistoryHandle,
	HistoryProps {
		id,
		repo,
		visible_len,
		phone,
		create_ref,
		dim_active,
		minimap_state,
		timeline_overlay,
		unmount_pending,
		sig_hover_anchor,
	}: HistoryProps<'_>,
	mount: bool,
) {
	let search = repo.and_then(|r| r.search.as_ref());
	let opening = search.is_some() && !ui.has_class(root, "searching");
	let active = search.filter(|s| !s.query.trim().is_empty());
	let filter_mode = !phone && search.is_some_and(|s| s.mode == SearchMode::Filter);
	let search_dim = active.is_some() && !filter_mode;
	let no_matches = active.is_some_and(|s| s.hits.is_empty());
	let count = match active {
		Some(_) if no_matches => tr!("git.graph.no_matches").into_owned(),
		Some(s) => tr!("git.graph.value_of_count", value = s.cur + 1, count = s.hits.len()),
		None => String::new(),
	};
	let vis = (!phone).then(|| repo.map(|r| &r.visibility)).flatten();
	let vis_active = vis.is_some_and(RefVisibility::is_active);
	let vis_filtered = vis.is_some_and(RefVisibility::is_filtered);
	let vis_smart = vis.is_some_and(|v| v.smart_branches);
	let vis_soloing = vis.is_some_and(RefVisibility::is_soloing);
	let vis_solo_count = vis.map_or(0, RefVisibility::solo_count);
	let pin_name = vis
		.and_then(RefVisibility::pinned_display_name)
		.map(str::to_owned);
	let filter_title = if filter_mode {
		tr!("git.graph.show_all_commits")
	} else {
		tr!("git.graph.filter_matching_commits")
	};
	let creating_ref = create_ref.is_some();
	let float_create = create_ref.as_ref().filter(|_| !phone).and_then(|c| {
		c.edge.map(|edge| {
			let invalid = !c.value.is_empty() && dialog::ref_name_error(&c.value).is_some();
			let err = if invalid {
				dialog::ref_name_error(&c.value).map(std::borrow::Cow::into_owned)
			} else {
				None
			};
			let placeholder = match c.kind {
				CreateRefKind::Branch => tr!("git.graph.enter_branch_name"),
				CreateRefKind::Tag => tr!("git.graph.enter_tag_name"),
			};
			(edge, c.kind, invalid, err, placeholder)
		})
	});
	let mut input = NodeId::default();
	let mut head = NodeId::default();
	let mut track = NodeId::default();
	let mut scroller = NodeId::default();
	let mut rows = NodeId::default();
	let mut foot = NodeId::default();
	let mut timeline = NodeId::default();
	let mut minimap = NodeId::default();
	let mut bar_host = NodeId::default();
	let mut float_in = None;
	let show_minimap = {
		let mut st = minimap_state.borrow_mut();
		st.phone = phone;
		!phone
			&& if st.viewport_height > 0.0 {
				st.content_height > st.viewport_height + 0.5
			} else {
				st.total_rows > 25
			}
	};
	ui!(patch ui, root =>
		<div class="kg" class:searching={search.is_some()} class:filtered={vis_active}
			class:search-dim={search_dim} class:creating-ref={creating_ref}
			class:dim-active={dim_active} class:has-minimap={show_minimap}>
			<button class="kg-find"
				title={super::titled(&tr!("git.graph.find_commits"), crate::view::keymap::GitKey::Find)}
				on:click={GraphAction::OpenSearch}>
				<i:search/><span>{tr!("git.graph.find_commits")}</span>
			</button>
			<div class="kg-search">
				<i:search/>
				<input ref={&mut input}
					placeholder={tr!("git.graph.search_commits_by_message_author_or")}
					autocomplete="off" spellcheck="false"
					on:pointerdown={|doc: &mut Document, ev: &mut Event| on_text_field_context(doc, ev)}
					on:input={GraphAction::Search}
					on:keydown={|doc: &mut Document, ev: &mut Event| on_search_key(doc, ev)}/>
				<span class="kg-count" class:none={no_matches}>{count}</span>
				if !phone {
					<button class="icon-btn kg-filter-btn" class:on={filter_mode}
						aria-pressed={filter_mode.to_string()}
						title={filter_title}
						aria-label={tr!("git.graph.filter_matching_commits")}
						on:click={GraphAction::ToggleSearchMode}><i:funnel/></button>
				}
				<button class="icon-btn"
					title={super::spelled(&tr!("git.graph.previous_match"), "shift+enter")}
					aria-label={tr!("git.graph.previous_match")}
					on:click={GraphAction::StepSearch(-1)}><i:chev-up/></button>
				<button class="icon-btn"
					title={super::spelled(&tr!("git.graph.next_match"), "enter")}
					aria-label={tr!("git.graph.next_match")}
					on:click={GraphAction::StepSearch(1)}><i:chev/></button>
				<button class="icon-btn"
					title={tr!("git.graph.close_esc")}
					aria-label={tr!("git.graph.close_search")}
					on:click={GraphAction::CloseSearch}><i:x/></button>
			</div>
			if !phone {
				<div class="kg-vis" class:gone={!vis_active}>
					if vis_filtered {
						<span class="kg-vis-status" class:soloing={vis_soloing}>
							if vis_smart {
								<i:sparkle/><span>{tr!("git.graph.smart_branches")}</span>
							} else if vis_soloing {
								<i:crosshair/><span>{tr!("git.graph.soloing_count", count = vis_solo_count)}</span>
							} else {
								<i:eye-off/><span>{tr!("git.graph.filtered_refs")}</span>
							}
						</span>
						<button class="btn sm kg-vis-reset"
							on:click={if vis_soloing { GraphAction::ClearSolo } else { GraphAction::ResetVisibility }}>
							{if vis_soloing { tr!("git.graph.unsolo_all") } else { tr!("git.graph.show_all") }}
						</button>
					}
					if let Some(name) = pin_name {
						<span class="kg-vis-pin-group">
							<button class="btn sm kg-vis-pin" on:click={GraphAction::JumpPinned}>
								<i:pin/><span>{name}</span>
							</button>
							<button class="icon-btn kg-vis-unpin"
								aria-label={tr!("git.graph.unpin_branch")}
								title={tr!("git.graph.unpin_branch")}
								on:click={GraphAction::UnpinBranch}><i:x/></button>
						</span>
					}
				</div>
			}
			<div ref={&mut head} class="kg-head">
				<div ref={&mut track} class="kg-track"/>
				if !phone {
					<button class="icon-btn kg-h-btn kg-head-gear"
						title={tr!("git.graph.column_settings")}
						aria-label={tr!("git.graph.column_settings")}
						on:pointerdown={|_, ev: &mut Event| ev.stop()}
						on:click={move |doc: &mut Document, ev: &mut Event| {
							ev.stop();
							let anchor = ev.current;
							crate::view::defer(doc, move |app| {
								header_menu_below(app, id, anchor);
							});
						}}><i:columns-cog/></button>
				}
			</div>
			<div class="kg-stage">
				<div ref={&mut scroller} class="kg-scroll" tabindex="0" role="grid"
					aria-label={tr!("git.graph.commit_history")}>
					<div ref={&mut rows} class="kg-rows"/>
					<div ref={&mut foot} class="kg-foot"/>
				</div>
				<div ref={&mut timeline} class="kg-timeline-badge" hidden={phone} aria-hidden="true"/>
				<div ref={&mut minimap} class="kg-minimap" hidden={phone}
					aria-label={tr!("git.graph.minimap")}/>
			</div>
			if let Some((edge, kind, invalid, err, placeholder)) = float_create {
				<div class="kg-create-ref-float" class:top={edge == FloatEdge::Top}
					class:bottom={edge == FloatEdge::Bottom} class:invalid={invalid}
					on:pointerdown={|_, ev: &mut Event| ev.stop()}>
					<i:{match kind { CreateRefKind::Branch => Icon::Branch, CreateRefKind::Tag => Icon::Tag }}/>
					<input ref={&mut float_in} class="kg-create-ref-in"
						placeholder={placeholder} autocomplete="off" spellcheck="false"
						aria-invalid={invalid.then_some("true")}
						on:pointerdown={|doc: &mut Document, ev: &mut Event| on_text_field_context(doc, ev)}
						on:input={move |doc: &mut Document, ev: &mut Event| {
							let v = doc.input_value(ev.current).to_owned();
							doc.emit(ev.current, GraphAction::CreateRefInput(v));
						}}
						on:keydown={|doc: &mut Document, ev: &mut Event| on_create_ref_key(doc, ev)}/>
					if invalid {
						<span class="kg-create-ref-err" title={err}><i:warn/></span>
					}
				</div>
			}
			<div ref={&mut bar_host} class="kit-bar-host"/>
		</div>
	);
	if let (Some(node), Some(c)) = (float_in, create_ref.as_ref())
		&& ui.input_value(node) != c.value
	{
		ui.set_input_value(node, &c.value);
	}
	if opening && let Some(s) = search {
		ui.set_input_value(input, &s.query);
	}
	let next = Foot::for_repo(repo, visible_len, phone);
	ui.memo::<Foot, _>(foot, next, |doc, node| set_foot(doc, node, next));
	handle.input = input;
	handle.track = track;
	handle.scroller = scroller;
	handle.rows = rows;
	handle.float_in = float_in;
	handle.minimap = minimap;
	handle.timeline = timeline;
	if !mount {
		if let Some(bar) = handle.bar {
			bar.set_never(ui, !phone);
		}
		return;
	}
	let bar = stencil_kit::Scrollbar::attach(ui, bar_host, scroller).observe_content(ui, rows);
	bar.set_never(ui, !phone);
	handle.bar = Some(bar);

	ui.set_painted(minimap, Minimap { state: Rc::clone(&minimap_state) });
	let mm_down = Rc::clone(&minimap_state);
	ui.on(minimap, EventKind::PointerDown, move |doc, ev| {
		if ev.button != PointerButton::Primary {
			return;
		}
		ev.prevent();
		ev.stop();
		doc.set_pointer_capture(minimap);
		mm_down.borrow_mut().dragging = true;
		jump_minimap(doc, scroller, minimap, &mm_down, ev.y);
	});
	let mm_move = Rc::clone(&minimap_state);
	ui.on(minimap, EventKind::PointerMove, move |doc, ev| {
		if !mm_move.borrow().dragging || doc.input().pressed() != Some(PointerButton::Primary) {
			return;
		}
		ev.prevent();
		ev.stop();
		jump_minimap(doc, scroller, minimap, &mm_move, ev.y);
	});
	for kind in [EventKind::PointerUp, EventKind::PointerCancel, EventKind::LostPointerCapture] {
		let mm_up = Rc::clone(&minimap_state);
		ui.on(minimap, kind, move |doc, _| {
			let was = {
				let mut st = mm_up.borrow_mut();
				std::mem::take(&mut st.dragging)
			};
			if was {
				doc.release_pointer_capture();
				doc.mark_paint(minimap);
			}
		});
	}
	ui.on(minimap, EventKind::Wheel, move |doc, ev| {
		if ev.mods.primary || ev.mods.secondary || !doc.contains(scroller) {
			return;
		}
		ev.prevent();
		ev.stop();
		let at = doc.node(scroller).scroll;
		let to = (at.y + ev.delta.y).clamp(0.0, doc.max_scroll(scroller).y);
		doc.scroll_to(scroller, at.x, to, ScrollBehavior::Instant);
	});
	let mm_resize = Rc::clone(&minimap_state);
	ui.observe_size(scroller, move |doc, node, _| {
		if !doc.contains(node) {
			return;
		}
		let z = cached_zoom(doc, node);
		let vp_h = z.local(doc.rect_now(node).raw().h);
		let top = z.local(doc.node(node).scroll.y);
		let max_y = z.local(doc.max_scroll(node).y);
		let show = {
			let mut st = mm_resize.borrow_mut();
			st.viewport_height = vp_h;
			st.scroll_top = top;
			if max_y > 0.0 {
				st.content_height = max_y + vp_h;
			}
			vp_h > 0.0 && !st.phone && st.content_height > vp_h + 0.5
		};
		if doc.contains(root) {
			doc.toggle_class(root, "has-minimap", show);
		}
		if show && doc.contains(minimap) {
			doc.mark_paint(minimap);
		}
	});

	// Prevent middle-mouse default scroll/paste on the graph container.
	ui.on(root, EventKind::PointerDown, |_, ev| {
		if ev.button == PointerButton::Auxiliary {
			ev.prevent();
			ev.stop();
		}
	});
	// Right-click anywhere on the graph header opens the column context menu.
	ui.on(head, EventKind::PointerDown, move |doc, ev| {
		if ev.button == PointerButton::Secondary
			|| (ev.button == PointerButton::Primary && ev.mods.secondary)
		{
			ev.prevent();
			ev.stop();
			let (x, y) = (ev.x, ev.y);
			crate::view::defer(doc, move |app| header_menu(app, id, x, y));
		}
	});
	ui.on(scroller, EventKind::KeyDown, move |doc, ev| on_list_key(doc, id, ev));
	let mm_scroll = Rc::clone(&minimap_state);
	let tl_scroll = Rc::clone(&timeline_overlay);
	ui.on(scroller, EventKind::Scroll, move |doc, _| {
		let scroll = doc.node(scroller).scroll;
		let z = cached_zoom(doc, scroller);
		let x = z.local(-scroll.x);
		let top = z.local(scroll.y);
		let vp_h = z.local(doc.rect_now(scroller).raw().h);
		let max_y = z.local(doc.max_scroll(scroller).y);
		doc.style(track)
			.set(P::Transform, Transform::translate_x(x));
		doc.toggle_class(root, "scrolled", scroll.y > 1.0);
		let range = doc.wanted_items(rows);
		{
			let mut st = mm_scroll.borrow_mut();
			st.scroll_top = top;
			st.viewport_height = vp_h;
			if max_y > 0.0 {
				st.content_height = max_y + vp_h;
			}
		}
		if doc.contains(minimap) {
			doc.mark_paint(minimap);
		}
		update_timeline_badge(doc, timeline, &tl_scroll, top);
		// Paging in and diffstat loading render themselves.
		crate::view::defer_tracked(doc, move |app| on_scroll(app, id, range, top, vp_h));
	});
	let rich = GraphModeConstants::for_density(GraphDensity::Rich);
	ui.style(root)
		.var("--kg-phone-row", Length::Px(PHONE_ROW_H))
		.var("--kg-phone-lanes", PHONE_LANES)
		.var("--kg-lane0", Length::Px(rich.column_center_x(0)))
		.var("--kg-line", Length::Px(rich.line_width))
		.var("--kg-av-r", Length::Px(rich.avatar_diameter / 2.0))
		.var("--kg-av-ring", Length::Px(rich.line_width))
		.var("--kg-stash-sz", Length::Px(rich.node_diameter))
		.var("--kg-wt-sz", Length::Px(WIP_R * 2.0))
		.var("--kg-band-inset", Length::Px(BAND_INSET));
	ui.set_uniform_items(
		rows,
		stencil_ui::ItemSelection::Widget,
		0,
		if phone { PHONE_ROW_H } else { ROW_H },
	);
	ui.set_items(rows, Items {
		mount:   Box::new(move |doc, item| mount_row(doc, id, rows, item)),
		unmount: Box::new(move |doc, _, el| {
			unmount_row(doc, id, el, &unmount_pending, &sig_hover_anchor);
		}),
	});
}

/// Builds the (detached) row slot of item `item` of git block `id`'s graph
/// and fills it from the [`RowSource`] [`refresh`] published on `rows`, so a
/// row scrolled into view shows its commit in the same frame.
fn mount_row(doc: &mut Document, id: u64, rows: NodeId, item: usize) -> NodeId {
	let row = doc.create(Tag::Div);
	doc.add_class(row, "kg-row");
	doc.on(row, EventKind::Click, move |doc, ev| {
		let touch = ev.pointer.kind == PointerType::Touch;
		let extend = ev.mods.shift;
		let toggle = ev.mods.primary;
		crate::view::defer(doc, move |app| row_click(app, id, item, touch, extend, toggle));
	});
	doc.on(row, EventKind::PointerDown, move |doc, ev| {
		if ev.button == PointerButton::Secondary
			|| (ev.button == PointerButton::Primary && ev.mods.secondary)
		{
			ev.prevent();
			ev.stop();
			let (x, y) = (ev.x, ev.y);
			crate::view::defer(doc, move |app| row_menu(app, id, item, x, y));
		} else if ev.button == PointerButton::Primary && ev.pointer.kind != PointerType::Touch {
			let extend = ev.mods.shift;
			let toggle = ev.mods.primary;
			crate::view::defer(doc, move |app| {
				if !crate::view::phone::on(app) {
					row_press(app, id, item, extend, toggle);
				}
			});
		}
	});
	doc.on(row, EventKind::DblClick, move |doc, _| {
		crate::view::defer(doc, move |app| row_open(app, id, item));
	});
	doc.on(row, EventKind::ForceClick, move |doc, ev| {
		let commit = !doc.has_class(row, "wip") && !doc.has_class(row, "stash");
		if commit {
			ev.prevent();
			ev.stop();
		}
		let x = ev.x;
		crate::view::defer(doc, move |app| row_peek(app, id, item, x));
	});
	let avatar = doc
		.state::<RowSource>(rows)
		.cloned()
		.and_then(|src| fill_row(doc, &src, row, item));
	// Bookkeeping only: the row already shows its item.
	crate::view::defer_tracked(doc, move |app| {
		if !app.ui.contains(row) {
			return;
		}
		if let Some(email) = avatar {
			app.git.avatars.request(&app.session.repos, &email);
		}
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.slots.push(Slot { item, root: row });
		}
	});
	row
}

/// Fills row `root` with item `item` of `src` and applies its state classes
/// unless it already shows them; returns the author whose picture it wants.
fn fill_row(doc: &mut Document, src: &RowSource, root: NodeId, item: usize) -> Option<String> {
	if item >= src.total_items() {
		return None;
	}
	let key = src.filled(item);
	let mut avatar = None;
	if doc.state::<Filled>(root) != Some(&key) {
		avatar = fill(doc, src, root, item);
		doc.set_state(root, key);
		doc.set_state(root, StatsFilled(src.stats_version));
	} else if src.show_changes
		&& doc.state::<StatsFilled>(root) != Some(&StatsFilled(src.stats_version))
	{
		patch_changes_cell(doc, src, root, item);
		doc.set_state(root, StatsFilled(src.stats_version));
	}
	apply_state(doc, root, src.state(item));
	avatar
}

/// Releases git block `id`'s row `el`, coalescing per-frame slot cleanup and
/// only invoking [`peek::close_detached`] when a tracked hover/signature anchor
/// was actually detached.
fn unmount_row(
	doc: &mut Document,
	id: u64,
	el: NodeId,
	unmount_pending: &Rc<Cell<bool>>,
	sig_hover_anchor: &Rc<Cell<Option<NodeId>>>,
) {
	doc.remove(el);
	if unmount_pending.replace(true) {
		return;
	}
	let pending = Rc::clone(unmount_pending);
	let sig_anchor = Rc::clone(sig_hover_anchor);
	crate::view::defer_tracked(doc, move |app| {
		pending.set(false);
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.slots.retain(|s| app.ui.contains(s.root));
		}
		clear_ref_hover_dim(app, id);
		if graph(&app.stage, id)
			.and_then(|g| g.ref_popover.as_ref())
			.is_some_and(|p| !app.ui.contains(p.anchor))
		{
			close_ref_popover(app, id);
		}
		if let Some(anchor) = sig_anchor.get()
			&& !app.ui.contains(anchor)
		{
			sig_anchor.set(None);
			peek::close_detached(app);
		}
	});
}

// -------------------------------------------------------------------- sync

/// Syncs git block `id`'s graph with its repository.
pub fn sync(app: &mut Tern, id: u64) {
	sync_phone(app, id);
	sync_model(app, id);
	sync_dim_from_selection(app, id);
	project(app, id);
	sync_cols(app, id);
	sync_timeline(app, id);
	refresh(app, id);
	sync_header(app, id);
	sync_minimap(app, id);
	reveal(app, id);
	sync_author_popover(app, id);
}

/// Repaints every mounted row's `.kg-lanes` cell.
fn repaint_lanes(app: &mut Tern, id: u64) {
	let Some(g) = graph(&app.stage, id) else {
		return;
	};
	let cells: Vec<NodeId> = g
		.slots
		.iter()
		.filter_map(|slot| {
			app.ui
				.children(slot.root)
				.iter()
				.copied()
				.find(|&c| app.ui.has_class(c, "kg-lanes"))
		})
		.collect();
	for lanes in cells {
		app.ui.mark_paint(lanes);
	}
}

/// Follows the phone shell coming or going: clears desktop-only graph filters
/// (author filter and search Filter mode) on phone so phone History never
/// inherits hidden commits it has no toggle to clear, refills rows for the
/// phone's two-line layout, and repaints lanes.
fn sync_phone(app: &mut Tern, id: u64) {
	let on = crate::view::phone::on(app);
	if on {
		close_author_popover(app, id);
		super::with_repo(app, id, |repo, _| {
			if repo.has_author_filter() {
				repo.clear_author_filter();
			}
			if repo
				.search
				.as_ref()
				.is_some_and(|s| s.mode == SearchMode::Filter)
			{
				repo.set_search_mode(SearchMode::Normal);
			}
		});
	}
	let Some(g) = graph_mut(&mut app.stage, id) else {
		return;
	};
	if g.phone.get() == on {
		return;
	}
	g.phone.set(on);
	g.lane_cache.borrow_mut().clear();
	g.epoch += 1;
	repaint_lanes(app, id);
}

/// Repaints git block `id`'s lanes and minimap after a theme switch.
pub fn theme_changed(app: &mut Tern, id: u64) {
	let dark = app.theme == Theme::Dark;
	let minimap = history(app, id).map(|h| h.minimap);
	let Some(g) = graph_mut(&mut app.stage, id) else {
		return;
	};
	g.dark.set(dark);
	g.minimap.borrow_mut().dark = dark;
	if let Some(key) = &mut g.minimap_key {
		key.dark = dark;
	}
	g.lane_cache.borrow_mut().clear();
	repaint_lanes(app, id);
	if let Some(node) = minimap
		&& app.ui.contains(node)
	{
		app.ui.mark_paint(node);
	}
}

/// Puts keyboard focus on git block `id`'s commit list (its rows' keys
/// are the window's git keys: J/K ↓/↑, Space; [`list_key`] the rest).
pub fn focus(app: &mut Tern, id: u64) {
	if let Some(HistoryHandle { scroller, .. }) = history(app, id) {
		stencil_kit::focus::focus(&mut app.ui, scroller);
	}
}

/// Moves the single commit selection `delta` rows over the displayed commit
/// list (respecting active author/search filters and backend visibility).
pub fn step_selection(app: &mut Tern, id: u64, delta: isize) {
	super::with_repo(app, id, |repo, _| repo.step(delta));
}

/// Keys on the focused commit list besides the window's git keys: Home /
/// End select the newest / oldest loaded commit, `PgUp` / `PgDn` move a page,
/// ⏎ moves focus into the inspector.
fn on_list_key(doc: &mut Document, id: u64, ev: &mut Event) {
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt || ev.target != ev.current {
		return;
	}
	let page = ((doc.local_rect(ev.current).raw().h / ROW_H) as isize - 1).max(1);
	let delta = match ev.key {
		Some(Key::Home) => Some(-isize::MAX),
		Some(Key::End) => Some(isize::MAX),
		Some(Key::PageUp) => Some(-page),
		Some(Key::PageDown) => Some(page),
		Some(Key::Enter) => None,
		_ => return,
	};
	ev.prevent();
	ev.stop();
	crate::view::defer(doc, move |app| match delta {
		Some(delta) => {
			step_selection(app, id, delta);
			app.render();
		},
		None => {
			let _ = super::inspector::focus(app, id);
		},
	});
}

/// Focuses git block `id`'s graph search field.
pub fn focus_search(app: &mut Tern, id: u64) {
	if let Some(HistoryHandle { input, .. }) = history(app, id) {
		stencil_kit::focus::focus(&mut app.ui, input);
	}
}

/// Narrowest lanes column for `density`.
const fn lanes_min(density: GraphDensity) -> f32 {
	match density {
		GraphDensity::Rich => LANES_MIN_RICH,
		GraphDensity::Compact => LANES_MIN_COMPACT,
	}
}

/// Unconstrained content width (px) needed for `lanes` lanes at `density`.
const fn lanes_content_width(lanes: u16, density: GraphDensity) -> f32 {
	GraphModeConstants::for_density(density)
		.content_width(lanes)
		.max(lanes_min(density))
}

/// The lanes column width that fits `lanes` lanes automatically at `density`.
const fn auto_lanes(lanes: u16, density: GraphDensity) -> f32 {
	lanes_content_width(lanes, density).clamp(lanes_min(density), AUTO_LANES_MAX)
}

/// The column widths, order and visibility that settings and git block `id`'s
/// lane count ask for.
fn cols(app: &Tern, id: u64) -> Cols {
	let s = &app.session.settings.git;
	let phone = crate::view::phone::on(app);
	let density = if phone {
		GraphDensity::Rich
	} else {
		s.graph_density
	};
	let lane_count = graph(&app.stage, id)
		.and_then(|g| g.model.as_ref())
		.map(|m| m.layout.width)
		.or_else(|| super::repo(app, id).map(|r| r.snap.layout.width))
		.unwrap_or(1)
		.max(1);
	let content_w = lanes_content_width(lane_count, density);
	let auto = auto_lanes(lane_count, density);
	let min_lanes = lanes_min(density);
	if phone {
		// Phone keeps its fixed two-line layout untouched.
		let lanes = auto.min((app.ui.viewport.w * PHONE_LANES_SHARE / PHONE_LANES).max(min_lanes));
		let mut visible = vec![GraphColumn::Ref, GraphColumn::Graph, GraphColumn::Message];
		let mut widths = vec![
			s.ref_column_width.max(REFS_MIN),
			lanes,
			s.message_column_width
				.unwrap_or_else(|| GraphColumn::Message.meta().default_width)
				.max(MSG_MIN),
		];
		if s.column_visible(GraphColumn::Author) {
			visible.push(GraphColumn::Author);
			widths.push(AUTHOR_DEFAULT);
		}
		if s.column_visible(GraphColumn::Datetime) {
			visible.push(GraphColumn::Datetime);
			widths.push(DATE_W);
		}
		if s.column_visible(GraphColumn::Sha) {
			visible.push(GraphColumn::Sha);
			widths.push(SHA_W);
		}
		return Cols {
			visible,
			widths,
			graph_content_w: content_w,
			clipped: lane_count > 1 && lanes < content_w,
			scrollbar_w: 0.0,
			author_compact: false,
			message_explicit: false,
			density,
		};
	}
	let visible = s.visible_columns();
	let n = visible.len();
	let scrollbar_w = SCROLLBAR_RESERVE;
	let widths: Vec<f32> = visible
		.iter()
		.enumerate()
		.map(|(i, &col)| {
			let is_last = i + 1 == n;
			let max_w = if col == GraphColumn::Graph && !is_last {
				content_w.max(min_lanes)
			} else {
				col.max_width(is_last, content_w)
			};
			let min_w = if col == GraphColumn::Graph {
				let expanded = min_lanes + scrollbar_w;
				if is_last && expanded <= max_w {
					expanded
				} else {
					min_lanes
				}
			} else {
				col.effective_min_width(is_last, content_w, scrollbar_w)
			};
			let raw = match col {
				GraphColumn::Graph => s.graph_column_width.unwrap_or(auto),
				GraphColumn::Author if s.author_avatar_only => AUTHOR_AVATAR_ONLY_MAX,
				other => s
					.column_width(other)
					.unwrap_or_else(|| other.meta().default_width),
			};
			raw.clamp(min_w, max_w)
		})
		.collect();
	let lanes_w = visible
		.iter()
		.position(|&c| c == GraphColumn::Graph)
		.map_or(auto, |i| widths[i]);
	let author_w = visible
		.iter()
		.position(|&c| c == GraphColumn::Author)
		.map_or(AUTHOR_DEFAULT, |i| widths[i]);
	let author_compact = s.author_avatar_only || author_w <= AUTHOR_AVATAR_ONLY_MAX;
	Cols {
		visible,
		widths,
		graph_content_w: content_w,
		clipped: lane_count > 1 && lanes_w < content_w,
		scrollbar_w,
		author_compact,
		message_explicit: s.message_column_width.is_some(),
		density,
	}
}

/// Applies git block `id`'s column widths and visibility as custom
/// properties and classes.
fn sync_cols(app: &mut Tern, id: u64) {
	let phone = crate::view::phone::on(app);
	let next = cols(app, id);
	let date_fmt =
		(app.session.settings.git.date_format, app.session.settings.git.date_format_custom.clone());
	let Some(g) = graph_mut(&mut app.stage, id) else {
		return;
	};
	if g.date_fmt.as_ref() != Some(&date_fmt) {
		g.date_fmt = Some(date_fmt);
		g.epoch += 1;
	}
	let root = g.root;
	let ui = &mut app.ui;
	let old = ui.state::<Rc<Cols>>(root).cloned();
	if old.as_deref() == Some(&next) {
		return;
	}
	let mode = GraphModeConstants::for_density(next.density);
	ui.style(root)
		.var("--kg-refs", Length::Px(next.width_of(GraphColumn::Ref)))
		.var("--kg-lanes", Length::Px(next.width_of(GraphColumn::Graph)))
		.var("--kg-msg", Length::Px(next.width_of(GraphColumn::Message)))
		.var(
			"--kg-msg-min",
			Length::Px(if next.message_explicit {
				GraphColumn::Message.meta().min_width
			} else {
				MSG_MIN
			}),
		)
		.var("--kg-author", Length::Px(next.width_of(GraphColumn::Author)))
		.var("--kg-changes", Length::Px(next.width_of(GraphColumn::Changes)))
		.var("--kg-date", Length::Px(next.width_of(GraphColumn::Datetime)))
		.var("--kg-sha", Length::Px(next.width_of(GraphColumn::Sha)))
		.var("--kg-min", Length::Px(next.total()))
		.var("--kg-lane0", Length::Px(mode.column_center_x(0)))
		.var("--kg-line", Length::Px(mode.line_width))
		.var("--kg-av-r", Length::Px(mode.avatar_diameter / 2.0))
		.var("--kg-av-ring", Length::Px(mode.line_width))
		.var("--kg-stash-sz", Length::Px(mode.node_diameter))
		.var("--kg-wt-sz", Length::Px(if mode.is_compact { 8.0 } else { WIP_R * 2.0 }));
	ui.toggle_class(root, "no-author", !next.shows(GraphColumn::Author));
	ui.toggle_class(root, "author-compact", next.author_compact);
	ui.toggle_class(root, "no-changes", !next.shows(GraphColumn::Changes));
	ui.toggle_class(root, "no-date", !next.shows(GraphColumn::Datetime));
	ui.toggle_class(root, "no-sha", !next.shows(GraphColumn::Sha));
	ui.toggle_class(root, "clip", next.clipped);
	ui.toggle_class(root, "refs-narrow", !phone && next.width_of(GraphColumn::Ref) <= REFS_NARROW_W);
	let density = next.density;
	let refill = old.as_deref().is_some_and(|c| {
		c.visible != next.visible
			|| (c.width_of(GraphColumn::Ref) - next.width_of(GraphColumn::Ref)).abs() > 0.5
			|| (c.width_of(GraphColumn::Graph) - next.width_of(GraphColumn::Graph)).abs() > 0.5
			|| c.density != next.density
			|| c.author_compact != next.author_compact
	});
	ui.set_state(root, Rc::new(next));
	g.density.set(density);
	if refill {
		if g.resize.is_some() {
			g.resize_needs_refill = true;
		} else {
			g.lane_cache.borrow_mut().clear();
			g.epoch += 1;
		}
	}
}

/// Cached header inputs so `.kg-track` only re-patches when header state
/// changes.
#[derive(Clone, PartialEq)]
struct HeaderState {
	cols:                 Rc<Cols>,
	vis_active:           bool,
	author_filter_active: bool,
	drag_col:             Option<GraphColumn>,
	drop_target:          Option<(GraphColumn, bool)>,
}

/// Patches `.kg-track`'s column header cells in configured order with resize
/// grips, drag-to-reorder listeners, icon collapse, visibility, filter and
/// settings icons.
fn sync_header(app: &mut Tern, id: u64) {
	if crate::view::phone::on(app) {
		return;
	}
	let Some(HistoryHandle { track, .. }) = history(app, id) else {
		return;
	};
	let Some(g) = graph(&app.stage, id) else {
		return;
	};
	let root = g.root;
	let Some(cols) = app.ui.state::<Rc<Cols>>(root).cloned() else {
		return;
	};
	let (vis_active, author_filter_active) = super::repo(app, id)
		.map_or((false, false), |r| (r.visibility.is_active(), r.has_author_filter()));
	let (drag_col, drop_target) = g
		.col_drag
		.filter(|d| d.active)
		.map_or((None, None), |d| (Some(d.col), d.target));
	let next = HeaderState { cols, vis_active, author_filter_active, drag_col, drop_target };
	app.ui
		.memo::<HeaderState, _>(track, next.clone(), |doc, track_node| {
			let n = next.cols.visible.len();
			let items: Vec<_> = next
				.cols
				.visible
				.iter()
				.zip(&next.cols.widths)
				.enumerate()
				.map(|(idx, (&col, &w))| {
					let is_last = idx + 1 == n;
					let collapsed = col.should_collapse_header(
						w,
						is_last,
						next.cols.graph_content_w,
						next.cols.scrollbar_w,
					);
					let show_vis_btn = col == GraphColumn::Ref;
					let show_author_btn = col == GraphColumn::Author;
					let has_acts = show_vis_btn || show_author_btn;
					(idx, col, is_last, collapsed, show_vis_btn, show_author_btn, has_acts)
				})
				.collect();
			ui!(patch doc, track_node =>
				<div class="kg-track">
					for (idx, col, is_last, collapsed, show_vis_btn, show_author_btn, has_acts) in items, key = col {
						<div class={format!("kg-h {}", col_class(col))}
							class:collapsed={collapsed}
							class:last={is_last}
							class:dragging={next.drag_col == Some(col)}
							class:drop-left={next.drop_target == Some((col, false))}
							class:drop-right={next.drop_target == Some((col, true))}
							title={collapsed.then(|| col_label(col))}
							on:pointerdown={move |doc: &mut Document, ev: &mut Event| {
								col_drag_down(doc, id, ev, col);
							}}
							on:pointermove={move |doc: &mut Document, ev: &mut Event| {
								col_drag_move(doc, id, track_node, ev);
							}}
							on:pointerup={move |doc: &mut Document, ev: &mut Event| {
								col_drag_up(doc, id, ev, false);
							}}
							on:pointercancel={move |doc: &mut Document, ev: &mut Event| {
								col_drag_up(doc, id, ev, true);
							}}
							on:lostpointercapture={move |doc: &mut Document, ev: &mut Event| {
								col_drag_up(doc, id, ev, true);
							}}>
							if !collapsed {
								<span class="kg-hl">{col_label(col)}</span>
							} else if !has_acts {
								<span class="kg-h-ic" title={col_label(col)}><i:{col_icon(col)}/></span>
							}
							if has_acts {
								<span class="kg-h-acts">
									if show_vis_btn {
										<button class="icon-btn kg-vis-opts" class:on={next.vis_active}
											aria-label={tr!("git.graph.ref_visibility")}
											title={tr!("git.graph.ref_visibility")}
											on:pointerdown={|_, ev: &mut Event| ev.stop()}
											on:click={|doc: &mut Document, ev: &mut Event| {
												ev.stop();
												doc.emit(ev.current, GraphAction::VisibilityMenu(ev.current));
											}}><i:funnel/></button>
									}
									if show_author_btn {
										<button class="icon-btn kg-h-btn"
											class:active={next.author_filter_active}
											title={tr!("git.graph.filter_by_author")}
											aria-label={tr!("git.graph.filter_by_author")}
											on:pointerdown={|_, ev: &mut Event| ev.stop()}
											on:click={move |doc: &mut Document, ev: &mut Event| {
												ev.stop();
												let anchor = ev.current;
												crate::view::defer(doc, move |app| {
													toggle_author_popover(app, id, anchor);
												});
											}}><i:funnel/></button>
									}
								</span>
							}
							if !is_last {
								<span class="kg-grip"
									on:pointerdown={move |doc: &mut Document, ev: &mut Event| {
										grip_down(doc, id, root, ev, col, idx);
									}}
									on:pointermove={move |doc: &mut Document, ev: &mut Event| {
										grip_move(doc, id, ev);
									}}
									on:pointerup={move |doc: &mut Document, ev: &mut Event| {
										grip_up(doc, id, ev);
									}}
									on:pointercancel={move |doc: &mut Document, ev: &mut Event| {
										grip_up(doc, id, ev);
									}}
									on:lostpointercapture={move |doc: &mut Document, ev: &mut Event| {
										grip_up(doc, id, ev);
									}}
									on:dblclick={move |doc: &mut Document, ev: &mut Event| {
										ev.stop();
										crate::view::defer(doc, move |app| reset_col(app, col));
									}}/>
							}
						</div>
					}
				</div>
			);
		});
}

/// The working-tree rows of `snap` (main first, then linked worktrees),
/// obeying `MergeConflict > WorkDirChanges`.
fn wips_with_index(
	snap: &Snapshot,
	summary: &str,
	commit_index: Option<&HashMap<String, usize>>,
) -> Vec<Wip> {
	let node_type = snap.wip_node_type();
	let has_dirty_wt = snap.worktrees.iter().any(|w| w.changes > 0);
	if node_type.is_none() && !has_dirty_wt {
		return Vec::new();
	}
	let has_commit = |oid: &str| match commit_index {
		Some(idx) => idx.contains_key(oid),
		None => snap.commits.iter().any(|c| c.id == oid),
	};
	let mut out = Vec::new();
	let working = &snap.working;
	if let Some(node_type) = node_type {
		let parents = snap
			.wip_parents()
			.into_iter()
			.filter(|oid| has_commit(oid))
			.map(str::to_owned)
			.collect();
		let op = snap.operation.as_ref();
		out.push(Wip {
			linked: None,
			kind: WorktreeKind::Linked,
			node_type: Some(node_type),
			op_kind: op.map(|o| o.kind),
			branch: snap.head.branch().map(str::to_owned),
			name: summary.to_owned(),
			staged: working.staged().count(),
			unstaged: working.unstaged().count(),
			conflicts: snap.conflict_count(),
			diff_counts: DiffCounts::from_working(working),
			parents,
		});
	}
	for wt in snap.worktrees.iter().filter(|w| w.changes > 0) {
		let parents = wt
			.head
			.as_deref()
			.filter(|oid| has_commit(oid))
			.map_or_default(|oid| vec![oid.to_owned()]);
		out.push(Wip {
			linked: Some(wt.path.clone()),
			kind: wt.kind,
			node_type: None,
			op_kind: None,
			branch: None,
			name: wt.name.clone(),
			staged: wt.changes,
			unstaged: 0,
			conflicts: 0,
			diff_counts: wt.diff_counts,
			parents,
		});
	}
	out
}

#[cfg(test)]
fn wips(snap: &Snapshot, summary: &str) -> Vec<Wip> {
	wips_with_index(snap, summary, None)
}

/// Builds the display items, commit-index map, and unified lane layout
/// (WIP/conflict/warning rows, inline stashes, and commits, or filtered
/// commits when an author or search filter is active).
fn build_model(
	snap: &Rc<Snapshot>,
	history: u64,
	pinned: Option<String>,
	pinned_oid: Option<&str>,
	filter_key: FilterKey,
	working_sig: WorkingSig,
	composer_summary: String,
	include_stashes: bool,
	wips: Vec<Wip>,
	visible: Option<Rc<Vec<usize>>>,
) -> Model {
	let commit_index: HashMap<String, usize> = snap
		.commits
		.iter()
		.enumerate()
		.map(|(i, c)| (c.id.clone(), i))
		.collect();
	let local_branch_meta = Rc::new(build_local_branch_meta(&snap.branches));
	let ghost_source = Rc::new(compute_ghost_sources(&snap.commits, &commit_index));
	let commit_index = Rc::new(commit_index);
	let mut commit_item = vec![None; snap.commits.len()];
	if let Some(vis) = &visible {
		let mut items = Vec::with_capacity(vis.len());
		for &ci in vis.iter() {
			if ci < commit_item.len() {
				commit_item[ci] = Some(items.len());
				items.push(GraphItem::Commit(ci));
			}
		}
		return Model {
			snap: Rc::clone(snap),
			history,
			pinned,
			filter_key,
			working_sig,
			composer_summary,
			include_stashes,
			wips,
			commit_index,
			local_branch_meta,
			ghost_source,
			items: Rc::new(items),
			layout: Rc::new(Layout::default()),
			commit_item,
			visible,
		};
	}
	let stashes = if include_stashes {
		snap.stashes.as_slice()
	} else {
		&[]
	};
	let display = interleave_stashes(&snap.commits, stashes);
	let mut items = Vec::with_capacity(wips.len() + display.len());
	for i in 0..wips.len() {
		items.push(GraphItem::Wip(i));
	}
	for row in display {
		match row {
			DisplayRow::Stash(si) => items.push(GraphItem::Stash(si)),
			DisplayRow::Commit(ci) => {
				commit_item[ci] = Some(items.len());
				items.push(GraphItem::Commit(ci));
			},
		}
	}
	let pin_main_wip = pinned_oid.is_none() || pinned_oid == snap.head.oid();
	let layout = {
		let wip_ids: Vec<String> = (0..wips.len()).map(|i| format!("__wip:{i}")).collect();
		let entries: Vec<Entry<'_>> = items
			.iter()
			.map(|&item| match item {
				GraphItem::Wip(i) => {
					let w = &wips[i];
					Entry {
						id:      wip_ids[i].as_str(),
						parents: w.parents.iter().map(String::as_str).collect(),
						author:  None,
						dashed:  true,
						pin:     w.linked.is_none() && pin_main_wip,
					}
				},
				GraphItem::Stash(si) => {
					let s = &snap.stashes[si];
					Entry {
						id:      s.target.as_str(),
						parents: vec![s.base.as_str()],
						author:  None,
						dashed:  true,
						pin:     false,
					}
				},
				GraphItem::Commit(ci) => {
					let c = &snap.commits[ci];
					let author = if c.email.is_empty() {
						c.author.as_str()
					} else {
						c.email.as_str()
					};
					Entry {
						id:      c.id.as_str(),
						parents: c.parents.iter().map(String::as_str).collect(),
						author:  Some(author),
						dashed:  false,
						pin:     false,
					}
				},
			})
			.collect();
		layout_entries_with_pin(&entries, pinned_oid, snap.head.oid())
	};
	Model {
		snap: Rc::clone(snap),
		history,
		pinned,
		filter_key,
		working_sig,
		composer_summary,
		include_stashes,
		wips,
		commit_index,
		local_branch_meta,
		ghost_source,
		items: Rc::new(items),
		layout: Rc::new(layout),
		commit_item,
		visible,
	}
}

/// Rebuilds git block `id`'s model when the snapshot, filter or working-tree
/// rows changed (decoupled from `stats_version` so arriving diffstats never
/// re-lay out the graph).
fn sync_model(app: &mut Tern, id: u64) {
	let _span = tracing::trace_span!("graph_model", id).entered();
	let phone = crate::view::phone::on(app);
	let include_stashes = !phone;
	let Some(repo) = super::repo(app, id) else {
		if let Some(g) = graph_mut(&mut app.stage, id)
			&& g.model.take().is_some()
		{
			g.authors_cache.clear();
			g.authors_history = 0;
			g.stats_page = None;
			g.epoch += 1;
			g.lane_cache.borrow_mut().sync_epoch(g.epoch);
		}
		return;
	};
	let history = repo.history();
	let pinned_ref = (!phone)
		.then_some(repo.visibility.pinned_branch.as_deref())
		.flatten();
	let working_sig = WorkingSig::of(&repo.snap);
	let summary_ref = repo.composer.summary.as_str();
	let (unchanged, reuse_visible, reuse_index) = graph(&app.stage, id)
		.and_then(|g| g.model.as_ref())
		.map_or((false, None, None), |m| {
			let same_history = m.history == history;
			let same_filter = same_history
				&& if phone {
					m.filter_key == FilterKey::default()
				} else {
					m.filter_key.matches(repo)
				};
			let unchanged = same_filter
				&& m.pinned.as_deref() == pinned_ref
				&& m.working_sig == working_sig
				&& m.composer_summary == summary_ref
				&& m.include_stashes == include_stashes;
			let reuse_visible = same_filter.then(|| m.visible.clone());
			let reuse_index = same_history.then(|| Rc::clone(&m.commit_index));
			(unchanged, reuse_visible, reuse_index)
		});
	let snap = Rc::clone(&repo.snap);
	if unchanged {
		if let Some(model) = graph_mut(&mut app.stage, id).and_then(|g| g.model.as_mut()) {
			model.snap = snap;
		}
		return;
	}
	let filtered = !phone && repo.is_graph_filtered();
	let filter_key = if phone {
		FilterKey::default()
	} else {
		FilterKey::from_repo(repo)
	};
	let next_visible =
		reuse_visible.unwrap_or_else(|| filtered.then(|| Rc::new(repo.visible_commits())));
	let next_wips = if filtered {
		Vec::new()
	} else {
		wips_with_index(&snap, summary_ref, reuse_index.as_deref())
	};
	let pinned = pinned_ref.map(str::to_owned);
	let pinned_oid = (!phone)
		.then(|| repo.pinned_oid().map(str::to_owned))
		.flatten();
	let composer_summary = repo.composer.summary.clone();
	let Some(g) = graph_mut(&mut app.stage, id) else {
		return;
	};
	let placed = g.model.as_ref().is_some_and(|m| {
		m.history == history
			&& m.pinned == pinned
			&& m.visible == next_visible
			&& m.include_stashes == include_stashes
			&& m.wips.len() == next_wips.len()
			&& m.wips.iter().zip(&next_wips).all(|(a, b)| a.placed_like(b))
	});
	if placed {
		if let Some(model) = &mut g.model {
			let wips_changed = model.wips != next_wips;
			model.snap = snap;
			model.filter_key = filter_key;
			model.working_sig = working_sig;
			model.composer_summary = composer_summary;
			if wips_changed {
				model.wips = next_wips;
				g.labels += 1;
			}
		}
		return;
	}
	g.model = Some(build_model(
		&snap,
		history,
		pinned,
		pinned_oid.as_deref(),
		filter_key,
		working_sig,
		composer_summary,
		include_stashes,
		next_wips,
		next_visible,
	));
	g.epoch += 1;
	g.lane_cache.borrow_mut().sync_epoch(g.epoch);
}

/// Recomputes relative timeline buckets and divider transitions mapped over
/// [`Model::items`] when history, items, or 15 minutes (`ui.now`) change, and
/// keeps the 15-minute refresh timer armed.
fn sync_timeline(app: &mut Tern, id: u64) {
	let now_ms = app.ui.now;
	let phone = crate::view::phone::on(app);
	let Some(repo) = (!phone).then(|| super::repo(app, id)).flatten() else {
		let (cancel, overlay) = if let Some(g) = graph_mut(&mut app.stage, id) {
			if !g.timeline_buckets.is_empty() || !g.timeline_dividers.is_empty() {
				g.timeline_buckets = Rc::default();
				g.timeline_dividers = Rc::default();
				g.timeline_at = None;
				g.timeline_history = 0;
				g.timeline_epoch = 0;
				g.epoch += 1;
			}
			let cancel = g.timeline_timer.take().map(|t| (g.root, t));
			{
				let mut ov = g.timeline_overlay.borrow_mut();
				ov.item_buckets = Rc::default();
				ov.phone = phone;
				ov.row_height = if phone { PHONE_ROW_H } else { ROW_H };
			}
			(cancel, Some(Rc::clone(&g.timeline_overlay)))
		} else {
			(None, None)
		};
		if let Some((root, timer)) = cancel {
			app.ui.cancel_timer_for(root, timer);
		}
		if let (Some(HistoryHandle { timeline, .. }), Some(overlay)) = (history(app, id), overlay) {
			update_timeline_badge(&mut app.ui, timeline, &overlay, 0.0);
		}
		return;
	};
	let rev = repo.history();
	let commits_len = repo.snap.commits.len();
	let needs_buckets = graph(&app.stage, id).is_some_and(|g| {
		g.timeline_history != rev
			|| g.timeline_buckets.len() != commits_len
			|| g
				.timeline_at
				.is_none_or(|at| now_ms - at >= TIMELINE_REFRESH_MS)
	});
	if needs_buckets {
		let now_secs = fmt::now();
		let tz = fmt::zone();
		let buckets = timeline_buckets(&repo.snap.commits, now_secs, &tz);
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.timeline_buckets = Rc::new(buckets);
			g.timeline_at = Some(now_ms);
			g.timeline_history = rev;
		}
	}
	let handle = history(app, id);
	let (root, overlay, need_timer) = {
		let Some(g) = graph_mut(&mut app.stage, id) else {
			return;
		};
		let items_len = g.model.as_ref().map_or(0, |m| m.items.len());
		let needs_items =
			needs_buckets || g.timeline_epoch != g.epoch || g.timeline_dividers.len() != items_len;
		if needs_items {
			let (item_buckets, item_dividers) = if let Some(model) = g.model.as_ref() {
				let commit_buckets = &g.timeline_buckets;
				let visible_buckets: Vec<TimelineBucket> = model
					.items
					.iter()
					.filter_map(|&it| match it {
						GraphItem::Commit(ci) => commit_buckets.get(ci).copied(),
						GraphItem::Wip(_) | GraphItem::Stash(_) => None,
					})
					.collect();
				let mut div_iter = timeline_dividers(&visible_buckets).into_iter();
				let mut buckets_out = Vec::with_capacity(model.items.len());
				let mut dividers_out = Vec::with_capacity(model.items.len());
				for &it in model.items.iter() {
					match it {
						GraphItem::Commit(ci) => {
							let b = commit_buckets.get(ci).copied();
							buckets_out.push(b);
							dividers_out.push(b.and_then(|_| div_iter.next().flatten()));
						},
						GraphItem::Wip(_) | GraphItem::Stash(_) => {
							buckets_out.push(None);
							dividers_out.push(None);
						},
					}
				}
				(Rc::new(buckets_out), dividers_out)
			} else {
				(Rc::default(), Vec::new())
			};
			let changed = *g.timeline_dividers != item_dividers;
			g.timeline_dividers = Rc::new(item_dividers);
			if changed {
				g.epoch += 1;
			}
			g.timeline_epoch = g.epoch;
			g.timeline_overlay.borrow_mut().item_buckets = item_buckets;
		}
		{
			let mut ov = g.timeline_overlay.borrow_mut();
			ov.row_height = if phone { PHONE_ROW_H } else { ROW_H };
			ov.phone = phone;
		}
		(g.root, Rc::clone(&g.timeline_overlay), g.timeline_timer.is_none())
	};
	if let Some(HistoryHandle { scroller, timeline, .. }) = handle
		&& app.ui.contains(scroller)
	{
		let z = stencil_ui::Zoom::new(crate::view::zoom::factor(app)).at_least(0.01);
		let top = z.local(app.ui.node(scroller).scroll.y);
		update_timeline_badge(&mut app.ui, timeline, &overlay, top);
	}
	if need_timer && app.ui.contains(root) {
		let timer = app.ui.after_for(root, TIMELINE_REFRESH_MS, move |doc| {
			crate::view::defer_tracked(doc, move |app| on_timeline_tick(app, id));
		});
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.timeline_timer = Some(timer);
		}
	}
}

/// Fires every 15 minutes (`ui.now`) to refresh relative timeline labels;
/// skips work when git block `id` is hidden (re-armed on the next visible
/// `sync()`).
fn on_timeline_tick(app: &mut Tern, id: u64) {
	let Some(root) = graph_mut(&mut app.stage, id).map(|g| {
		g.timeline_timer = None;
		g.timeline_at = None;
		g.root
	}) else {
		return;
	};
	if !is_block_visible(app, id, root) {
		return;
	}
	sync_timeline(app, id);
	refresh(app, id);
}

/// Collects all 9 semantic scrollbar minimap marker kinds mapped over
/// [`Model::items`] in [`MARKER_DRAW_ORDER`].
fn collect_markers(repo: &RepoSession, model: &Model, default_branch: &str) -> Vec<GraphMarker> {
	let snap = &repo.snap;
	let commit_item_row = |oid: &str| {
		model
			.commit_index
			.get(oid)
			.and_then(|&ci| model.commit_item.get(ci).copied().flatten())
	};
	let mut stash_row: HashMap<&str, usize> = HashMap::default();
	let mut stashes = Vec::new();
	let mut remotes = Vec::new();
	let mut locals = Vec::new();
	let mut worktrees = Vec::new();
	let mut main_wip_row = None;

	for (item_idx, &item) in model.items.iter().enumerate() {
		match item {
			GraphItem::Wip(wi) => {
				if let Some(w) = model.wips.get(wi) {
					if w.linked.is_some() {
						worktrees.push(item_idx);
					} else {
						main_wip_row = Some(item_idx);
					}
				}
			},
			GraphItem::Stash(si) => {
				stashes.push(item_idx);
				if let Some(s) = snap.stashes.get(si) {
					stash_row.insert(s.target.as_str(), item_idx);
				}
			},
			GraphItem::Commit(ci) => {
				let Some(c) = snap.commits.get(ci) else {
					continue;
				};
				if c.refs.is_empty() {
					continue;
				}
				let mut has_remote = false;
				let mut has_local = false;
				let mut has_worktree = false;
				for r in &c.refs {
					match r.kind {
						RefKind::Branch => {
							if r.local {
								has_local = true;
							}
							if !r.remotes.is_empty() {
								has_remote = true;
							}
						},
						RefKind::Worktree => has_worktree = true,
						RefKind::Tag | RefKind::Head => {},
					}
				}
				if has_remote {
					remotes.push(item_idx);
				}
				if has_local {
					locals.push(item_idx);
				}
				if has_worktree {
					worktrees.push(item_idx);
				}
			},
		}
	}

	// Fallback for stashes not mounted as inline rows (e.g. filtered view).
	if stash_row.is_empty() {
		for s in &snap.stashes {
			if let Some(row) =
				commit_item_row(s.target.as_str()).or_else(|| commit_item_row(s.base.as_str()))
			{
				stashes.push(row);
			}
		}
	}

	for wt in &snap.worktrees {
		if let Some(head) = wt.head.as_deref()
			&& let Some(row) = commit_item_row(head)
		{
			worktrees.push(row);
		}
	}

	let mut search_matches: Vec<usize> = repo.search.as_ref().map_or_else(Vec::new, |s| {
		s.hits
			.iter()
			.filter_map(|&ci| model.commit_item.get(ci).copied().flatten())
			.collect()
	});

	let mut pinned = Vec::new();
	if let Some(oid) = repo.pinned_oid() {
		if let Some(row) = commit_item_row(oid) {
			pinned.push(row);
		}
	} else if repo.visibility.pinned_branch.is_none() && !default_branch.is_empty() {
		for b in &snap.branches {
			if b.remote.is_none()
				&& b.name == default_branch
				&& let Some(row) = commit_item_row(b.target.as_str())
			{
				pinned.push(row);
			}
		}
	}

	let mut checked_out = Vec::new();
	if let Some(row) = main_wip_row {
		checked_out.push(row);
	}
	if let Head::Branch { oid: Some(oid), .. } = &snap.head
		&& let Some(row) = commit_item_row(oid.as_str())
	{
		checked_out.push(row);
	}

	let mut head = Vec::new();
	if let Some(oid) = snap.head.oid()
		&& let Some(row) = commit_item_row(oid)
	{
		head.push(row);
	}

	let mut selected = Vec::new();
	match &repo.sel {
		Selection::Commits { ids, .. } => {
			for id in ids {
				if let Some(row) =
					commit_item_row(id.as_str()).or_else(|| stash_row.get(id.as_str()).copied())
				{
					selected.push(row);
				}
			}
		},
		Selection::Wip => {
			if let Some(row) = main_wip_row {
				selected.push(row);
			}
		},
		Selection::Worktree(root) => {
			for (item_idx, &item) in model.items.iter().enumerate() {
				if let GraphItem::Wip(wi) = item
					&& model
						.wips
						.get(wi)
						.is_some_and(|w| w.linked.as_deref() == Some(root.as_path()))
				{
					selected.push(item_idx);
					break;
				}
			}
		},
		Selection::None => {},
	}

	let mut out = Vec::new();
	for kind in MARKER_DRAW_ORDER {
		let bucket = match kind {
			GraphMarkerType::Stash => &mut stashes,
			GraphMarkerType::Remote => &mut remotes,
			GraphMarkerType::Local => &mut locals,
			GraphMarkerType::Worktree => &mut worktrees,
			GraphMarkerType::SearchMatch => &mut search_matches,
			GraphMarkerType::Pinned => &mut pinned,
			GraphMarkerType::CheckedOut => &mut checked_out,
			GraphMarkerType::Head => &mut head,
			GraphMarkerType::Selected => &mut selected,
		};
		bucket.sort_unstable();
		bucket.dedup();
		for &row in bucket.iter() {
			out.push(GraphMarker { row, kind });
		}
	}
	out
}

/// Syncs the 3-lane scrollbar minimap state and schedules a repaint only when
/// its memoized inputs changed.
fn sync_minimap(app: &mut Tern, id: u64) {
	let Some(HistoryHandle { scroller, minimap, .. }) = history(app, id) else {
		return;
	};
	let dark = app.theme == Theme::Dark;
	let phone = crate::view::phone::on(app);
	let default_branch = app.session.settings.git.default_branch_name.clone();
	let row_h = if phone { PHONE_ROW_H } else { ROW_H };
	let (scroll_top, vp_h) = if app.ui.contains(scroller) {
		let z = stencil_ui::Zoom::new(crate::view::zoom::factor(app)).at_least(0.01);
		let top = z.local(app.ui.node(scroller).scroll.y);
		let h = z.local(app.ui.rect_now(scroller).raw().h);
		(top, h)
	} else {
		(0.0, 0.0)
	};
	let next = match (super::repo(app, id), graph(&app.stage, id)) {
		(Some(repo), Some(g)) => {
			let items_len = g.model.as_ref().map_or(0, |m| m.items.len());
			let visible_len = g
				.model
				.as_ref()
				.and_then(|m| m.visible.as_deref().map(Vec::len));
			let has_loader = !phone && items_len > 0 && (repo.loading_more() || repo.can_load_more());
			let foot_h = Foot::for_repo(Some(repo), visible_len, phone).height();
			let (search_hits_len, search_cur) = repo
				.search
				.as_ref()
				.map_or((0, None), |s| (s.hits.len(), Some(s.cur)));
			let pinned = repo
				.visibility
				.pinned_branch
				.clone()
				.unwrap_or_else(|| default_branch.clone());
			let key = MinimapKey {
				history: repo.history(),
				epoch: g.epoch,
				items_len,
				has_loader,
				foot_h_bits: foot_h.to_bits(),
				sel: repo.sel.clone(),
				search_hits_len,
				search_cur,
				pinned,
				dark,
				phone,
			};
			if g.minimap_key.as_ref() == Some(&key) {
				let root = g.root;
				let (show, changed) = {
					let mut st = g.minimap.borrow_mut();
					let vp_changed = (st.viewport_height - vp_h).abs() > 0.5
						|| (st.scroll_top - scroll_top).abs() > 0.5
						|| st.phone != phone;
					st.phone = phone;
					st.viewport_height = vp_h;
					st.scroll_top = scroll_top;
					let show = !phone
						&& (if vp_h > 0.0 {
							st.content_height > vp_h + 0.5
						} else {
							st.total_rows > 25
						});
					(show, vp_changed)
				};
				if changed {
					if app.ui.contains(root) {
						app.ui.toggle_class(root, "has-minimap", show);
					}
					if app.ui.contains(minimap) && show {
						app.ui.mark_paint(minimap);
					}
				}
				return;
			}
			let total = items_len + usize::from(has_loader);
			let markers = g
				.model
				.as_ref()
				.map_or_else(Vec::new, |m| collect_markers(repo, m, &default_branch));
			Some((key, total, total as f32 * row_h + foot_h, markers))
		},
		_ => None,
	};
	let Some(g) = graph_mut(&mut app.stage, id) else {
		return;
	};
	let root = g.root;
	let show_minimap = if let Some((key, total_rows, content_height, markers)) = next {
		g.minimap_key = Some(key);
		let mut st = g.minimap.borrow_mut();
		st.dark = dark;
		st.phone = phone;
		st.total_rows = total_rows;
		st.row_height = row_h;
		st.content_height = content_height;
		st.scroll_top = scroll_top;
		st.viewport_height = vp_h;
		st.markers = markers;
		!phone
			&& (if vp_h > 0.0 {
				content_height > vp_h + 0.5
			} else {
				total_rows > 25
			})
	} else {
		let was_populated = g.minimap_key.take().is_some();
		let mut st = g.minimap.borrow_mut();
		let had_rows = st.total_rows > 0 || !st.markers.is_empty();
		st.dark = dark;
		st.phone = phone;
		st.total_rows = 0;
		st.row_height = row_h;
		st.content_height = 0.0;
		st.scroll_top = 0.0;
		st.viewport_height = vp_h;
		st.markers.clear();
		if !was_populated && !had_rows {
			return;
		}
		false
	};
	if app.ui.contains(root) {
		app.ui.toggle_class(root, "has-minimap", show_minimap);
	}
	if app.ui.contains(minimap) && show_minimap {
		app.ui.mark_paint(minimap);
	}
}

/// Sizes and projects the history footer when its content changes.
fn set_foot(doc: &mut Document, node: NodeId, foot: Foot) {
	doc.style(node).set(P::Height, foot.height());
	let is_skel = matches!(&foot, Foot::Skeleton);
	let is_empty = matches!(&foot, Foot::Empty { .. } | Foot::VisibilityEmpty { .. });
	let is_paging =
		matches!(&foot, Foot::FilteredEmpty { .. } | Foot::Loading | Foot::More | Foot::End { .. });
	let (dirty, unborn) = match &foot {
		Foot::Empty { dirty, unborn } => (*dirty, *unborn),
		_ => (false, false),
	};
	let filtered_soloing = match &foot {
		Foot::VisibilityEmpty { soloing } => Some(*soloing),
		_ => None,
	};
	let end_counts = match &foot {
		Foot::End { shown, total, filtered } => Some((*shown, *total, *filtered)),
		_ => None,
	};
	let skeleton = (0..SKELETON_ROWS).map(|i| {
		let refs = if i.is_multiple_of(4) {
			(i * 37 % 50) + 44
		} else {
			0
		};
		(i, [refs, (i * 53 % 160) + 160, (i * 29 % 40) + 70])
	});
	let mut empty_node = None;
	ui!(patch doc, node =>
		<div class="kg-foot" class:skeleton={is_skel} class:empty={is_empty} class:paging={is_paging}>
			match &foot {
				Foot::None => {},
				Foot::Skeleton => {
					for (i, widths) in skeleton, key = i {
						<div class="kg-sk" style:animation-delay={Duration::from_millis(i as u64 * 70)}>
							<span class="sk-refs"><span class="sk-bar" style:width={widths[0]}/></span>
							<span class="sk-lane"><span class="sk-dot"/></span>
							<span class="sk-msg"><span class="sk-bar" style:width={widths[1]}/></span>
							<span class="sk-bar sk-end" style:width={widths[2]}/>
						</div>
					}
				},
				Foot::Empty { .. } => {
					<Empty ref={&mut empty_node} icon={Icon::Commit}
						title={tr!("git.graph.no_commits_yet")}
						body={if unborn && !dirty {
							tr!("git.graph.empty_repo_body")
						} else {
							tr!("git.graph.stage_files_and_write_a_message")
						}}
						skin={stencil_kit::EmptySkin {
							root: "kg-empty",
							icon: "kg-empty-mark",
							title: "kg-empty-t",
							body: "kg-empty-s",
							..Default::default()
						}}/>
				},
				Foot::VisibilityEmpty { .. } => {
					<Empty ref={&mut empty_node} icon={Icon::EyeOff}
						title={tr!("git.graph.no_commits_match_filter")}
						body={tr!("git.graph.no_commits_match_filter_body")}
						skin={stencil_kit::EmptySkin {
							root: "kg-empty",
							icon: "kg-empty-mark",
							title: "kg-empty-t",
							body: "kg-empty-s",
							..Default::default()
						}}/>
				},
				Foot::FilteredEmpty { has_more } => {
					<div class="kg-note end">{tr!("git.graph.no_filtered_commits")}</div>
					if *has_more {
						<button class="btn sm kg-more" on:click={GraphAction::LoadMore}>
							<i:download/>{tr!("git.graph.load_more_commits")}
						</button>
					}
				},
				Foot::Loading => {
					<div class="kg-note"><span class="kg-spin"/>{tr!("git.graph.loading_older_commits")}</div>
				},
				Foot::More => {
					<button class="btn sm kg-more" on:click={GraphAction::LoadMore}>
						<i:download/>{tr!("git.graph.load_more_commits")}
					</button>
				},
				Foot::End { .. } => {
					if let Some((shown, total, filtered)) = end_counts {
						<div class="kg-note end">
							<span class="kg-end-dot"/>
							if filtered {
								{tr!("git.graph.beginning_of_history_filtered_count", shown = shown, count = total)}
							} else {
								{tr!("git.graph.beginning_of_history_count", count = total)}
							}
						</div>
					}
				},
			}
		</div>
	);
	if let Some(empty) = empty_node
		&& let Some(actions) = doc.component_state::<Empty>(empty).map(|s| s.actions)
	{
		if let Some(soloing) = filtered_soloing {
			let (label, action) = if soloing {
				(tr!("git.graph.unsolo_all"), GraphAction::ClearSolo)
			} else {
				(tr!("git.graph.show_all"), GraphAction::ResetVisibility)
			};
			ui!(patch doc, actions =>
				<div>
					<button class="btn sm" on:click={action}>
						<i:eye/>{label}
					</button>
				</div>
			);
		} else {
			ui!(patch doc, actions =>
				<div class="kg-empty-acts">
					if dirty {
						<button class="btn sm accent" on:click={GraphAction::SelectMainWip}>
							<i:diff/>{tr!("git.graph.review_changes")}
						</button>
						if unborn {
							<button class="btn sm" on:click={GraphAction::CreateInitialCommit}>
								<i:commit/>{tr!("git.graph.create_initial_commit")}
							</button>
						}
					} else if unborn {
						<button class="btn sm accent" on:click={GraphAction::CreateInitialCommit}>
							<i:commit/>{tr!("git.graph.create_initial_commit")}
						</button>
					} else {
						<button class="btn sm accent" disabled={true}
							title={tr!("git.graph.the_working_tree_is_clean")}
							on:click={GraphAction::SelectMainWip}>
							<i:diff/>{tr!("git.graph.review_changes")}
						</button>
					}
				</div>
			);
		}
	}
}

/// Scrolls a row the repository asked to reveal into git block `id`'s
/// view (the first block on the repository to sync takes the request),
/// aligning near rows minimally (`Auto`), centering far rows (`Center`),
/// and horizontally centering the target commit's lane when the table
/// overflows horizontally.
fn reveal(app: &mut Tern, id: u64) {
	let Some(row) = super::repo_mut(app, id).and_then(|r| r.reveal.take()) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let dark = app.theme == Theme::Dark;
	let col_spec = cols(app, id);
	let Some(g) = graph(&app.stage, id) else {
		return;
	};
	let Some(model) = g.model.as_ref() else {
		return;
	};
	let Some(item_index) = model.commit_item.get(row).copied().flatten() else {
		return;
	};
	let (lane, total_lanes) = if model.visible.is_some() {
		(Some(0), 1)
	} else {
		(model.layout.rows.get(item_index).map(|l| l.lane), model.layout.width.max(1))
	};
	let Some(HistoryHandle { scroller, rows, .. }) = history(app, id) else {
		return;
	};
	let row_h = if phone { PHONE_ROW_H } else { ROW_H };
	let mode = GraphModeConstants::for_density(col_spec.density);
	let graph_left: Option<f32> = col_spec
		.visible
		.iter()
		.position(|&c| c == GraphColumn::Graph)
		.map(|idx| col_spec.widths[..idx].iter().sum());
	let target_x = if phone {
		None
	} else {
		lane.zip(graph_left).map(|(l, left_x)| {
			let gutter = GutterGeometry::compute(
				col_spec.density,
				col_spec.width_of(GraphColumn::Graph),
				total_lanes,
				0.0,
				dark,
			);
			left_x + clamp_gutter_x(&gutter, l).center_x(mode)
		})
	};
	let edge_margin = mode.column_width;
	app.ui.after_layout(scroller, move |doc| {
		if !doc.contains(scroller) || !doc.contains(rows) {
			return;
		}
		let z = doc.zoom_of(scroller);
		let rect = doc.rect_now(scroller).raw();
		let height = z.local(rect.h);
		let width = z.local(rect.w);
		let (left, top) = {
			let s = doc.node(scroller).scroll;
			(s.x, s.y)
		};
		let y = z.local(doc.item_top(rows, item_index));
		let vertical = scroll_to_row(y, row_h, z.local(top), height);
		let max_x = z.local(doc.max_scroll(scroller).x);
		let horizontal = target_x.and_then(|tx| {
			horizontal_lane_scroll(tx, z.local(left), width, width + max_x, edge_margin)
		});
		if vertical.is_none() && horizontal.is_none() {
			return;
		}
		let new_left = horizontal.map_or(left, |x| z.window(x));
		let (new_top, behavior) = match vertical {
			Some(t) => (z.window(t.top), match t.alignment {
				ScrollAlignment::Auto => ScrollBehavior::Smooth,
				ScrollAlignment::Center => ScrollBehavior::Instant,
			}),
			None => (top, ScrollBehavior::Smooth),
		};
		doc.scroll_to(scroller, new_left, new_top, behavior);
	});
}

/// Triggers lazy loading of older commits within `1400px` of the bottom,
/// requests async diffstats for visible commits when the `Changes` column is
/// shown, clears transient ref-hover dimming / popover, and docks/undocks
/// `FloatingCreateRefNode` when its target row scrolls out of view.
fn on_scroll(
	app: &mut Tern,
	id: u64,
	range: std::ops::Range<usize>,
	scroll_top: f32,
	viewport_height: f32,
) {
	clear_ref_hover_dim(app, id);
	close_ref_popover(app, id);
	request_visible_stats(app, id, range.clone());
	let mut dock_changed = false;
	if let Some(g) = graph_mut(&mut app.stage, id)
		&& let Some(create) = &mut g.create_ref
	{
		let next_edge = g
			.model
			.as_ref()
			.and_then(|m| {
				let &ci = m.commit_index.get(&create.sha)?;
				m.commit_item.get(ci).copied().flatten()
			})
			.and_then(|item| resolve_floating_edge(item, range.start, range.end));
		if create.edge != next_edge {
			create.edge = next_edge;
			g.epoch += 1;
			dock_changed = true;
		}
	}
	if dock_changed {
		project(app, id);
		refresh(app, id);
		focus_create_ref(app, id);
	}
	if !app.session.settings.git.lazy_load_commits {
		return;
	}
	let Some(g) = graph(&app.stage, id) else {
		return;
	};
	let Some(model) = g.model.as_ref() else {
		return;
	};
	let Some(repo) = super::repo(app, id) else {
		return;
	};
	let row_h = if crate::view::phone::on(app) {
		PHONE_ROW_H
	} else {
		ROW_H
	};
	let content_h = model.items.len() as f32 * row_h;
	if should_lazy_load(
		scroll_top,
		viewport_height,
		content_h,
		repo.can_load_more(),
		repo.loading_more(),
	) {
		super::with_repo(app, id, |repo, _| repo.load_more());
		app.render();
	}
}

/// Requests diffstats asynchronously for commits in (and around) `range` when
/// the `Changes` column is visible on desktop, quantized to aligned
/// [`STATS_PAGE_ROWS`]-row pages so scrolling within a page or repeated renders
/// do zero work.
fn request_visible_stats(app: &mut Tern, id: u64, range: std::ops::Range<usize>) {
	let show_changes = !crate::view::phone::on(app)
		&& app
			.session
			.settings
			.git
			.column_visible(GraphColumn::Changes);
	if !show_changes {
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.stats_page = None;
		}
		return;
	}
	let Some((page_key, ids)) = (|| {
		let g = graph(&app.stage, id)?;
		let model = g.model.as_ref()?;
		let repo = super::repo(app, id)?;
		if repo.snap.commits.is_empty() {
			return None;
		}
		let count = model.items.len();
		let raw_start = range.start.saturating_sub(STATS_OVERSCAN).min(count);
		let raw_end = range.end.saturating_add(STATS_OVERSCAN).min(count);
		if raw_start >= raw_end {
			return None;
		}
		let start = (raw_start / STATS_PAGE_ROWS) * STATS_PAGE_ROWS;
		let end = raw_end
			.div_ceil(STATS_PAGE_ROWS)
			.saturating_mul(STATS_PAGE_ROWS)
			.min(count);
		let page_key = (repo.history(), g.epoch, repo.stats_evictions, true, start, end);
		if g.stats_page == Some(page_key) {
			return None;
		}
		// If we already scanned this exact page and only `stats_evictions`
		// changed while batches are still draining, wait until in-flight
		// batches settle before re-requesting evicted commits so we never
		// self-evict active queue entries.
		if repo.stats_loading
			&& matches!(
				g.stats_page,
				Some((h, e, _, true, s, end_p))
					if h == repo.history() && e == g.epoch && s == start && end_p == end
			) {
			return None;
		}
		let ids: Vec<String> = model.items[start..end]
			.iter()
			.filter_map(|&item| match item {
				GraphItem::Commit(idx) => repo.snap.commits.get(idx),
				GraphItem::Wip(_) | GraphItem::Stash(_) => None,
			})
			.filter(|c| repo.needs_commit_stats(&c.id))
			.map(|c| c.id.clone())
			.collect();
		Some((page_key, ids))
	})() else {
		return;
	};
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.stats_page = Some(page_key);
	}
	if ids.is_empty() {
		return;
	}
	super::with_repo(app, id, |repo, _| repo.request_commit_stats(ids));
}

/// What every row fills itself from, published on the rows host by
/// [`refresh`]: a row the list mounts while scrolling fills in the same
/// document pass ([`mount_row`]), without waiting for the app.
#[derive(Clone)]
struct RowSource {
	block_id:           u64,
	history:            u64,
	stats_version:      u64,
	stats_evictions:    u64,
	snap:               Rc<Snapshot>,
	wips:               Rc<Vec<Wip>>,
	items:              Rc<Vec<GraphItem>>,
	layout:             Rc<Layout>,
	local_branch_meta:  Rc<LocalBranchMeta>,
	ghost_source:       Rc<Vec<Option<u32>>>,
	cols:               Option<Rc<Cols>>,
	now_secs:           i64,
	/// Full ref name pinned to column 0 (for chip priority & icon).
	pinned:             Option<String>,
	/// When filtered, the visible indices into `snap.commits`.
	visible:            Option<Rc<Vec<usize>>>,
	/// Cached per-commit diffstats for the `Changes` column.
	commit_stats:       Rc<RefCell<CommitStatsCache>>,
	/// Tukey IQR bounds across loaded diffstats.
	stats_constraints:  RowStatsConstraints,
	/// [`Graph::epoch`] and [`Graph::labels`] the rows fill at.
	epoch:              u64,
	labels:             u64,
	/// The phone's two-line rows.
	phone:              bool,
	show_author:        bool,
	show_changes:       bool,
	show_date:          bool,
	date_format:        DateFormat,
	date_format_custom: String,
	wip_stamp:          u64,
	origin:             Option<Origin>,
	images:             super::avatar::Images,
	/// The lane painters' theme, density, geometry cache and row shape.
	dark:               Rc<Cell<bool>>,
	density:            Rc<Cell<GraphDensity>>,
	lane_cache:         Rc<RefCell<LaneCache>>,
	phone_rows:         Rc<Cell<bool>>,
	/// Timeline divider transitions per virtual item row (`Model::items`).
	dividers:           Rc<Vec<Option<TimelineBucket>>>,
	/// Tracks the last `.kg-sig` anchor that opened/hovered a signature
	/// popover so [`unmount_row`] avoids unnecessary `peek::close_detached`.
	sig_hover_anchor:   Rc<Cell<Option<NodeId>>>,
	/// Whether a `+1` loading footer row is appended to the virtualized list.
	has_loader:         bool,
	/// Whether an older history page is currently in flight.
	loading_more:       bool,
	create_ref:         Option<CreateRef>,
	marks:              Rc<RowMarks>,
}

/// Which working-tree row is selected, if any.
#[derive(Default)]
enum SelectedTree {
	#[default]
	None,
	Own,
	Linked(PathBuf),
}

/// The selection, search, dimming and range picks the rows' state classes
/// follow.
#[derive(Default)]
struct RowMarks {
	/// Selected commits and the selection's anchor.
	ids:       HashSet<String>,
	anchor:    Option<String>,
	/// The selected working tree: own or a linked worktree.
	tree:      SelectedTree,
	/// Search hits and the current one (commit rows).
	hits:      Vec<usize>,
	cur:       Option<usize>,
	/// Pre-resolved delayed-dimming focus (when engaged).
	dim_focus: Option<DimFocus>,
	/// The phone's range picks, in order.
	picks:     Vec<String>,
}

impl RowSource {
	/// Git block `id`'s rows as its repository shows them now.
	fn of(app: &Tern, id: u64) -> Option<Self> {
		let view = app.stage.registered::<super::GitView>(id)?;
		let repo = app.session.repos.get(&view.root)?;
		let g = &view.graph;
		let (ids, anchor, tree) = match &repo.sel {
			Selection::Commits { ids, anchor, .. } => {
				(ids.iter().cloned().collect(), Some(anchor.clone()), SelectedTree::None)
			},
			Selection::Wip => (HashSet::default(), None, SelectedTree::Own),
			Selection::Worktree(root) => {
				(HashSet::default(), None, SelectedTree::Linked(root.clone()))
			},
			Selection::None => (HashSet::default(), None, SelectedTree::None),
		};
		let (hits, cur) = repo
			.search
			.as_ref()
			.map_or_default(|s| (s.hits.clone(), s.hits.get(s.cur).copied()));
		let phone = crate::view::phone::on(app);
		let (snap, wips, items, layout, commit_index, local_branch_meta, ghost_source, visible) =
			g.model.as_ref().map_or_else(
				|| {
					(
						Rc::clone(&repo.snap),
						Rc::new(Vec::new()),
						Rc::new(Vec::new()),
						Rc::new(Layout::default()),
						Rc::new(HashMap::default()),
						Rc::new(HashMap::default()),
						Rc::new(Vec::new()),
						None,
					)
				},
				|m| {
					(
						Rc::clone(&m.snap),
						Rc::new(m.wips.clone()),
						Rc::clone(&m.items),
						Rc::clone(&m.layout),
						Rc::clone(&m.commit_index),
						Rc::clone(&m.local_branch_meta),
						Rc::clone(&m.ghost_source),
						m.visible.clone(),
					)
				},
			);
		let show_author = app.session.settings.git.column_visible(GraphColumn::Author) || phone;
		let show_changes = !phone
			&& app
				.session
				.settings
				.git
				.column_visible(GraphColumn::Changes);
		let show_date = app
			.session
			.settings
			.git
			.column_visible(GraphColumn::Datetime);
		let cols = app.ui.state::<Rc<Cols>>(g.root).cloned();
		let commit_stats = Rc::clone(&repo.commit_stats);
		let pinned = (!phone)
			.then(|| repo.visibility.pinned_branch.clone())
			.flatten();
		let dim_focus = (!phone && g.dim.engaged)
			.then_some(g.dim.trigger.as_ref())
			.flatten()
			.and_then(|trigger| {
				DimFocus::resolve(
					trigger,
					&snap.commits,
					&commit_index,
					&ghost_source,
					pinned.as_deref(),
				)
			});
		let loading_more = repo.loading_more();
		let has_loader = !phone && !items.is_empty() && (loading_more || repo.can_load_more());
		Some(Self {
			block_id: id,
			history: repo.history(),
			stats_version: repo.stats_version(),
			stats_evictions: repo.stats_evictions,
			snap,
			wips,
			items,
			layout,
			local_branch_meta,
			ghost_source,
			cols,
			now_secs: if show_date { fmt::now() } else { 0 },
			pinned,
			visible,
			commit_stats,
			stats_constraints: repo.stats_constraints,
			epoch: g.epoch,
			labels: g.labels,
			phone,
			show_author,
			show_changes,
			show_date,
			date_format: app.session.settings.git.date_format,
			date_format_custom: app.session.settings.git.date_format_custom.clone(),
			wip_stamp: repo.composer.stamp,
			origin: Origin::block(app, id),
			images: app.git.avatars.images(),
			dark: Rc::clone(&g.dark),
			density: Rc::clone(&g.density),
			lane_cache: Rc::clone(&g.lane_cache),
			phone_rows: Rc::clone(&g.phone),
			dividers: Rc::clone(&g.timeline_dividers),
			sig_hover_anchor: Rc::clone(&g.sig_hover_anchor),
			has_loader,
			loading_more,
			create_ref: g.create_ref.clone(),
			marks: Rc::new(RowMarks {
				ids,
				anchor,
				tree,
				hits,
				cur,
				dim_focus,
				picks: super::pages::picked(app, id),
			}),
		})
	}

	/// Whether the commit list is filtered (lanes flattened to column 0).
	const fn filtered(&self) -> bool {
		self.visible.is_some()
	}

	/// Total virtualized rows (`Model::items` + optional `+1` loader).
	fn total_items(&self) -> usize {
		self.items.len() + usize::from(self.has_loader)
	}

	/// Whether `item` is the `+1` loading footer row.
	fn is_loader(&self, item: usize) -> bool {
		self.has_loader && item == self.items.len()
	}

	/// The content revision item `item` fills at; commit and stash rows ignore
	/// label-only updates, and the `+1` loader row tracks `loading_more`.
	fn filled(&self, item: usize) -> Filled {
		Filled(
			self.epoch,
			if matches!(self.items.get(item), Some(GraphItem::Wip(_))) {
				self.labels
			} else if self.is_loader(item) {
				u64::from(self.loading_more)
			} else {
				0
			},
		)
	}

	/// Whether commit `row` (`commit`) should be dimmed under the pre-resolved
	/// [`DimFocus`] (O(1) per row, zero scans or allocations).
	fn is_dimmed(&self, row: usize, commit: &Commit) -> bool {
		let Some(focus) = &self.marks.dim_focus else {
			return false;
		};
		match focus {
			DimFocus::Ref { target, name } => {
				commit.id != *target
					&& !commit.refs.iter().any(|r| r.name == *name)
					&& ghost_ref(&self.snap.commits, &self.ghost_source, row, self.pinned.as_deref())
						.is_none_or(|r| r.name != *name)
			},
			DimFocus::Parents { target, parents } => {
				commit.id != *target && !parents.iter().any(|p| p == &commit.id)
			},
		}
	}

	/// Item `item`'s selection, search and dimming classes.
	fn state(&self, item: usize) -> RowState {
		if self.is_loader(item) {
			return RowState::default();
		}
		let m = &*self.marks;
		match self.items.get(item).copied() {
			Some(GraphItem::Wip(wi)) => {
				let sel = self.wips.get(wi).is_some_and(|w| match &m.tree {
					SelectedTree::None => false,
					SelectedTree::Own => w.linked.is_none(),
					SelectedTree::Linked(root) => w.linked.as_ref() == Some(root),
				});
				RowState {
					sel,
					run: (false, false),
					anchor: sel,
					hit: false,
					cur: false,
					dimmed: m.dim_focus.is_some() && !sel,
					pick: None,
				}
			},
			Some(GraphItem::Stash(si)) => {
				let id = self.snap.stashes.get(si).map_or("", |s| s.target.as_str());
				let sel = !id.is_empty() && m.ids.contains(id);
				RowState {
					sel,
					run: (false, false),
					anchor: sel && m.anchor.as_deref() == Some(id),
					hit: false,
					cur: false,
					dimmed: m.dim_focus.is_some() && !sel,
					pick: None,
				}
			},
			Some(GraphItem::Commit(row)) => {
				let commits = &self.snap.commits;
				let commit = commits.get(row);
				let id = commit.map_or_default(|c| c.id.as_str());
				let at = m.picks.iter().position(|p| p == id);
				let sel = m.ids.contains(id);
				let selected = |at: Option<usize>| {
					at.and_then(|at| self.items.get(at))
						.and_then(|it| match it {
							GraphItem::Commit(ci) => commits.get(*ci).map(|c| c.id.as_str()),
							_ => None,
						})
						.is_some_and(|id| m.ids.contains(id))
				};
				let dimmed = commit.is_some_and(|c| self.is_dimmed(row, c));
				RowState {
					sel,
					run: (sel && selected(item.checked_sub(1)), sel && selected(item.checked_add(1))),
					anchor: sel && m.anchor.as_deref() == Some(id),
					hit: m.hits.binary_search(&row).is_ok(),
					cur: m.cur == Some(row),
					dimmed,
					pick: at.map(|i| (i == 0, i + 1 == m.picks.len())),
				}
			},
			None => RowState::default(),
		}
	}
}

/// Selection state shared between [`apply_state`] and the row's lane painter
/// so the lane-tinted row streak brightens immediately when selection moves.
struct RowSelected(Rc<Cell<bool>>);

/// Toggles `.sel`, `.hit`, `.cur`, `.dimmed` and the pick classes on row
/// `root`.
fn apply_state(doc: &mut Document, root: NodeId, state: RowState) {
	doc.memo::<RowState, _>(root, state, |doc, row| {
		ui!(patch doc, row =>
			<div class:sel={state.sel} class:sel-up={state.run.0} class:sel-down={state.run.1}
				class:anchor={state.anchor} class:hit={state.hit} class:cur={state.cur}
				class:dimmed={state.dimmed}
				class:gp-pick={state.pick.is_some()} class:gp-pick-top={state.pick.is_some_and(|p| p.0)}
				class:gp-pick-end={state.pick.is_some_and(|p| p.1)}/>
		);
		if let Some(lanes) = doc
			.children(row)
			.iter()
			.copied()
			.find(|&c| doc.has_class(c, "kg-lanes"))
		{
			let changed = doc
				.state::<RowSelected>(lanes)
				.is_some_and(|flag| flag.0.replace(state.sel) != state.sel);
			if changed {
				doc.mark_paint(lanes);
			}
		}
	});
}

/// Sizes git block `id`'s rows, publishes what they fill from, refills the
/// mounted ones whose content changed and updates their state classes.
fn refresh(app: &mut Tern, id: u64) {
	let _span = tracing::trace_span!("graph_refresh", id).entered();
	let Some(HistoryHandle { rows, .. }) = history(app, id) else {
		return;
	};
	// `.gb-graph` carries --tn-zoom. Reading the computed zoom here would
	// flush the entire window's layout in the middle of every presentation.
	let row_h = if crate::view::phone::on(app) {
		PHONE_ROW_H
	} else {
		ROW_H
	};
	let stride = row_h * crate::view::zoom::factor(app);
	let Some(src) = RowSource::of(app, id) else {
		let _ = app.ui.take_state::<RowSource>(rows);
		app.ui
			.set_uniform_items(rows, stencil_ui::ItemSelection::Widget, 0, stride);
		return;
	};
	let total = src.total_items();
	app.ui.set_state(rows, src.clone());
	app.ui
		.set_uniform_items(rows, stencil_ui::ItemSelection::Widget, total, stride);
	let stats_changed = graph_mut(&mut app.stage, id).is_some_and(|g| {
		let changed = g.stats_version != src.stats_version;
		g.stats_version = src.stats_version;
		if !src.show_changes {
			g.stats_page = None;
		}
		changed
	});
	let need_stats = src.show_changes
		&& total > src.wips.len()
		&& graph(&app.stage, id).is_some_and(|g| {
			!matches!(
				g.stats_page,
				Some((h, e, ev, true, _, _))
					if h == src.history && e == src.epoch && ev == src.stats_evictions
			)
		});
	if need_stats {
		let visible = app.ui.visible_items(rows);
		let range = if visible.is_empty() {
			0..total.min(src.wips.len() + STATS_INITIAL_WINDOW)
		} else {
			visible
		};
		request_visible_stats(app, id, range);
	}
	let Some(graph) = graph(&app.stage, id) else {
		return;
	};
	for slot in &graph.slots {
		if !app.ui.contains(slot.root) {
			continue;
		}
		if stats_changed
			&& src.show_changes
			&& app.ui.state::<Filled>(slot.root) == Some(&src.filled(slot.item))
			&& app.ui.state::<StatsFilled>(slot.root) != Some(&StatsFilled(src.stats_version))
		{
			patch_changes_cell(&mut app.ui, &src, slot.root, slot.item);
			app.ui.set_state(slot.root, StatsFilled(src.stats_version));
		}
		if let Some(email) = fill_row(&mut app.ui, &src, slot.root, slot.item) {
			app.git.avatars.request(&app.session.repos, &email);
		}
	}
	refdrag::refresh_droppables(app);
}

// -------------------------------------------------------------------- rows

/// Patches only the `.kg-changes` cell of a mounted commit row in place when
/// async diffstats arrive, without rebuilding the rest of the row or graph.
fn patch_changes_cell(doc: &mut Document, src: &RowSource, root: NodeId, item: usize) {
	if !src.show_changes {
		return;
	}
	let Some(GraphItem::Commit(row)) = src.items.get(item).copied() else {
		return;
	};
	let Some(commit) = src.snap.commits.get(row) else {
		return;
	};
	let Some(changes_cell) = doc
		.children(root)
		.iter()
		.copied()
		.find(|&c| doc.has_class(c, "kg-changes"))
	else {
		return;
	};
	let changes = src.commit_stats.borrow().get(&commit.id).map(|stat| {
		let (added_pct, deleted_pct) = stencil_git::graph::changes_glass_bar_pcts(
			stat.additions,
			stat.deletions,
			src.stats_constraints,
		);
		ChangesFill {
			files: format_files_count(stat.files),
			added_text: (stat.additions > 0)
				.then(|| format!("+{}", stencil_git::graph::format_compact_delta(stat.additions))),
			deleted_text: (stat.deletions > 0)
				.then(|| format!("-{}", stencil_git::graph::format_compact_delta(stat.deletions))),
			added_pct,
			deleted_pct,
			title: tr!(
				"git.graph.changes_summary",
				files = stat.files,
				additions = stat.additions,
				deletions = stat.deletions
			),
		}
	});
	ui!(patch doc, changes_cell =>
		<div class="kg-c kg-changes">
			if let Some(ch) = &changes {
				<span class="kg-ch-meta" class:has-delta={ch.added_text.is_some() || ch.deleted_text.is_some()}
					title={ch.title.clone()}>
					<span class="kg-ch-files">{ch.files.clone()}</span>
					if ch.added_text.is_some() || ch.deleted_text.is_some() {
						<span class="kg-ch-delta">
							if let Some(add) = &ch.added_text {
								<span class="kg-ch-dadd">{add.clone()}</span>
							}
							if let Some(del) = &ch.deleted_text {
								<span class="kg-ch-ddel">{del.clone()}</span>
							}
						</span>
					}
				</span>
				<span class="kg-ch-track"
					class:empty={ch.added_pct == 0.0 && ch.deleted_pct == 0.0}
					title={ch.title.clone()}>
					if ch.added_pct > 0.0 {
						<span class="kg-ch-add" style:width={Length::Percent(ch.added_pct)}/>
					}
					if ch.deleted_pct > 0.0 {
						<span class="kg-ch-del" style:width={Length::Percent(ch.deleted_pct)}/>
					}
				</span>
			} else {
				<span class="kg-ch-pend"/>
			}
		</div>
	);
}

/// Fills row `root` with item `item` of `src` (a working-tree row, inline
/// stash, commit, or the `+1` loading footer row) and paints its lanes;
/// returns the author whose picture it wants.
fn fill(doc: &mut Document, src: &RowSource, root: NodeId, item: usize) -> Option<String> {
	let on_phone = src.phone;
	if src.is_loader(item) {
		ui!(patch doc, root =>
			<div class="kg-row loader" class:wip={false} class:merge-conflict={false}
				class:stash={false} class:local={false}
				class:tl-div={false} title={Option::<String>::None}>
				<div class="kg-loader">
					if src.loading_more {
						<div class="kg-note"><span class="kg-spin"/>{tr!("git.graph.loading_older_commits")}</div>
					} else {
						<button class="btn sm kg-more" on:click={GraphAction::LoadMore}>
							<i:download/>{tr!("git.graph.load_more_commits")}
						</button>
					}
				</div>
			</div>
		);
		return None;
	}
	let snap = &*src.snap;
	let filtered = src.filtered();
	let row_layout = (!filtered).then(|| src.layout.rows.get(item)).flatten();
	let (lane, color) = if filtered {
		let c = src
			.items
			.get(item)
			.and_then(|it| match it {
				GraphItem::Commit(ci) => snap.layout.rows.get(*ci).map(|l| l.color),
				_ => None,
			})
			.unwrap_or(0);
		(0, c)
	} else {
		row_layout.map_or_default(|l| (l.lane, l.color))
	};
	let segments = if filtered {
		Vec::new()
	} else {
		row_layout.map_or_default(|l| l.segments.clone())
	};
	let cols = src.cols.as_deref();
	let max_lanes = if filtered { 1 } else { src.layout.width.max(1) };
	let density = if on_phone {
		GraphDensity::Rich
	} else {
		cols.map_or_else(|| src.density.get(), |c| c.density)
	};
	let mode = GraphModeConstants::for_density(density);
	let lanes_w =
		cols.map_or_else(|| auto_lanes(max_lanes, density), |c| c.width_of(GraphColumn::Graph));
	let author_compact = cols.is_some_and(|c| c.author_compact);
	let gutter = GutterGeometry::compute(density, lanes_w, max_lanes, 0.0, src.dark.get());
	let order: &[GraphColumn] = if on_phone {
		&PHONE_COLUMN_ORDER
	} else {
		cols.map_or(DEFAULT_COLUMN_ORDER.as_slice(), |c| c.visible.as_slice())
	};
	let ref_left_of_graph = order
		.windows(2)
		.any(|w| w == [GraphColumn::Ref, GraphColumn::Graph]);
	let mut wip_val = None;
	let mut create_val = None;
	let (wip_fill, stash_fill, mut commit_fill, paint, row_title, local, want) = match src
		.items
		.get(item)
		.copied()?
	{
		GraphItem::Wip(wi) => {
			let wip = src.wips.get(wi)?;
			let active_wt = wip.linked.is_some() && !on_phone;
			let kind = match wip.node_type {
				Some(WipNodeType::MergeConflict) => NodeKind::Conflict,
				_ if active_wt => NodeKind::ActiveWip,
				_ => NodeKind::Wip,
			};
			let has_ref_link = !on_phone && wip.node_type == Some(WipNodeType::MergeConflict);
			let paint = RowPaint {
				segments,
				node: Some(Node { lane, color, kind, head: false, local: false }),
				refs: has_ref_link && ref_left_of_graph,
				max_lanes,
			};
			let clamped = if on_phone {
				ClampedNode { left: gutter.abs_left(lane), opacity: 1.0 }
			} else {
				clamp_gutter_x(&gutter, lane)
			};
			let summary_items = inline_summary_items(wip.diff_counts);
			let (row_title, fill) = match (wip.node_type, &wip.linked) {
				(Some(WipNodeType::MergeConflict), _) => {
					let conflict_branch = Some(match &wip.branch {
						Some(name) => (Icon::Branch, name.clone()),
						None => (Icon::Commit, String::from("HEAD")),
					});
					let conflict_msg =
						if let (Some(OperationKind::Merge), Some(branch)) = (wip.op_kind, &wip.branch) {
							tr!(
								"git.graph.merge_conflict_count_into_branch",
								count = wip.conflicts,
								branch = branch.as_str()
							)
						} else {
							tr!("git.graph.file_conflict_count", count = wip.conflicts)
						};
					(None, WipFill {
						wip,
						color,
						chip: None,
						icon: None,
						label: String::new(),
						linked_title: String::new(),
						conflict_branch,
						conflict_msg: Some(conflict_msg),
						input_width: WIP_INPUT_MIN_W,
						summary_items,
						open_path: None,
						wt_ring_left: None,
					})
				},
				(_, None) => {
					let label = if wip.name.trim().is_empty() {
						tr!("git.graph.working_tree").into_owned()
					} else {
						wip.name.clone()
					};
					let input_width = wip_input_width(&wip.name);
					wip_val = Some(wip.name.clone());
					(Some(tr!("git.graph.working_tree_click_to_review_and")), WipFill {
						wip,
						color,
						chip: None,
						icon: None,
						label,
						linked_title: String::new(),
						conflict_branch: None,
						conflict_msg: None,
						input_width,
						summary_items,
						open_path: None,
						wt_ring_left: None,
					})
				},
				(_, Some(path)) => {
					let chip = Chip {
						kind:     ChipKind::of(wip.kind),
						name:     wip.name.clone(),
						remotes:  Vec::new(),
						head:     false,
						pinned:   false,
						ahead:    0,
						behind:   0,
						upstream: None,
						ghost:    false,
					};
					let (icon, what) = (chip.icon(), noun(wip.kind));
					let title = tr!(
						"git.graph.value_click_to_review_and_commit",
						value = stencil_i18n::Arg::display(&path.display()),
						what = &what
					);
					(Some(std::borrow::Cow::Owned(title)), WipFill {
						wip,
						color,
						chip: Some(chip),
						icon: Some(icon),
						label: String::new(),
						linked_title: tr!("git.graph.uncommitted_changes_in_value", value = &wip.name),
						conflict_branch: None,
						conflict_msg: None,
						input_width: WIP_INPUT_MIN_W,
						summary_items,
						open_path: Some(path.clone()),
						wt_ring_left: active_wt
							.then(|| clamped.center_x(mode) - if mode.is_compact { 4.0 } else { WIP_R }),
					})
				},
			};
			(Some(fill), None, None, paint, row_title, false, None)
		},
		GraphItem::Stash(si) => {
			let stash = snap.stashes.get(si)?;
			let paint = RowPaint {
				segments,
				node: Some(Node { lane, color, kind: NodeKind::Stash, head: false, local: false }),
				refs: false,
				max_lanes,
			};
			let clamped = if on_phone {
				ClampedNode { left: gutter.abs_left(lane), opacity: 1.0 }
			} else {
				clamp_gutter_x(&gutter, lane)
			};
			let (date_short, date_full) = if src.show_date {
				(
					fmt::commit_date(stash.time, src.now_secs, src.date_format, &src.date_format_custom),
					Some(fmt::date(stash.time)),
				)
			} else {
				(String::new(), None)
			};
			let fill = StashFill {
				stash,
				color,
				node_left: clamped.center_x(mode) - mode.node_diameter / 2.0,
				date_short,
				date_full,
				label: format!("stash@{{{}}}", stash.index),
			};
			(None, Some(fill), None, paint, None, false, None)
		},
		GraphItem::Commit(row) => {
			let commit = snap.commits.get(row)?;
			let head = snap.head.oid() == Some(commit.id.as_str());
			let commit_layout = row_layout.or_else(|| snap.layout.rows.get(row));
			// Filtered rows render standalone without continuous lane runs, so
			// Rich mode keeps each filtered row's author initials avatar visible.
			let avatar = !mode.is_compact && (filtered || commit_layout.is_some_and(|l| l.avatar));
			let kind = if avatar {
				NodeKind::Avatar
			} else if commit_layout.is_some_and(|l| l.merge) {
				NodeKind::Merge
			} else {
				NodeKind::Dot
			};
			let show_author = src.show_author;
			let want = (avatar || show_author).then(|| commit.email.clone());
			let images = src.images.clone();
			let inline_create = src
				.create_ref
				.as_ref()
				.filter(|c| !on_phone && c.sha == commit.id && c.edge.is_none())
				.map(|c| {
					create_val = Some(c.value.clone());
					let err = (!c.value.is_empty())
						.then(|| dialog::ref_name_error(&c.value).map(std::borrow::Cow::into_owned))
						.flatten();
					let placeholder = match c.kind {
						CreateRefKind::Branch => tr!("git.graph.enter_branch_name"),
						CreateRefKind::Tag => tr!("git.graph.enter_tag_name"),
					};
					InlineCreateFill {
						icon: match c.kind {
							CreateRefKind::Branch => Icon::Branch,
							CreateRefKind::Tag => Icon::Tag,
						},
						invalid: err.is_some(),
						err,
						placeholder,
					}
				});
			let has_chips = !commit.refs.is_empty();
			let refs_w = cols.map_or(REFS_DEFAULT, |c| c.width_of(GraphColumn::Ref));
			let narrow = !on_phone && refs_w <= REFS_NARROW_W;
			let avail = if on_phone {
				let lanes =
					cols.map_or(LANES_MIN_RICH, |c| c.width_of(GraphColumn::Graph)) * PHONE_LANES;
				doc.viewport.w - lanes - PHONE_META_W
			} else {
				(refs_w - REFS_PAD).max(CHIP_NARROW_W)
			};
			// Only the chips that can show, and the tooltip's names past them.
			let scan = chip_scan(avail);
			let pinned = src.pinned.as_deref();
			let total_groups = commit.refs.len();
			let mut all_chips: Vec<Chip> =
				ref_label::ordered_groups(&commit.refs, pinned, scan + MORE_TITLE_NAMES)
					.into_iter()
					.map(|r| {
						if on_phone {
							Chip::of(r, pinned)
						} else {
							Chip::of_with_meta(r, &src.local_branch_meta, false, pinned)
						}
					})
					.collect();
			let widths: Vec<f32> = all_chips
				.iter()
				.take(scan)
				.map(|c| c.width_in(narrow))
				.collect();
			let shown_n = if has_chips {
				fit_chips(&widths, total_groups, avail, CHIP_GAP, MORE_W)
			} else {
				0
			};
			let hidden = all_chips.split_off(shown_n);
			let hidden_len = total_groups - shown_n;
			let more_title = more_title(&hidden, hidden_len);
			let ghost_chip = if !has_chips && !on_phone && inline_create.is_none() {
				ghost_ref(&snap.commits, &src.ghost_source, row, pinned)
					.map(|r| Chip::of_with_meta(r, &src.local_branch_meta, true, pinned))
			} else {
				None
			};
			let origin = src.origin.clone();
			let repo_key = origin.as_ref().map(refdrag::repo_key);
			let paint = RowPaint {
				segments,
				node: Some(Node { lane, color, kind, head, local: commit.local }),
				refs: (has_chips || inline_create.is_some()) && ref_left_of_graph,
				max_lanes,
			};
			let row_title = commit
				.local
				.then(|| tr!("git.graph.not_pushed_to_any_remote"));
			let chips = all_chips
				.iter()
				.enumerate()
				.map(|(ci, chip)| {
					let badge = match chip.kind {
						ChipKind::Local => !chip.remotes.is_empty(),
						ChipKind::Remote => chip.remotes.len() > 1,
						_ => false,
					};
					ChipCell {
						ci,
						upstream_title: chip.upstream_title(),
						up_branch: chip.name.clone(),
						up_ahead: chip.ahead,
						up_behind: chip.behind,
						up_head: chip.head,
						hover_commit: commit.id.clone(),
						hover_name: chip.name.clone(),
						select_commit: commit.id.clone(),
						chip: chip.clone(),
						drag_target: chip.drag_target(&commit.id, snap),
						origin: origin.clone(),
						commit: commit.id.clone(),
						click_commit: commit.id.clone(),
						menu: chip.clone(),
						open: chip.clone(),
						badge,
					}
				})
				.collect();
			let clamped = if on_phone {
				ClampedNode { left: gutter.abs_left(lane), opacity: 1.0 }
			} else {
				clamp_gutter_x(&gutter, lane)
			};
			let timeline_divider = !on_phone && src.dividers.get(item).copied().flatten().is_some();
			let (date_short, date_full) = if src.show_date {
				(
					fmt::commit_date(
						commit.time,
						src.now_secs,
						src.date_format,
						&src.date_format_custom,
					),
					Some(fmt::date(commit.time)),
				)
			} else {
				(String::new(), None)
			};
			let fill = CommitFill {
				commit,
				color,
				head,
				has_chips,
				ref_left_of_graph,
				chips,
				ghost_chip,
				inline_create,
				hidden_len,
				more_skip: shown_n,
				more_title,
				more_commit: commit.id.clone(),
				more_hover_commit: commit.id.clone(),
				more_block: src.block_id.to_string(),
				repo_key,
				avatar: avatar.then(|| {
					let class = format!("kg-av l{}{}", color % 10, if head { " head" } else { "" });
					(class, clamped.center_x(mode) - mode.avatar_diameter / 2.0, clamped.opacity)
				}),
				show_author,
				author_compact,
				images,
				date_short,
				date_full,
				sha: short(&commit.id).to_owned(),
				timeline_divider,
			};
			(None, None, Some(fill), paint, row_title, commit.local, want)
		},
	};
	let mut subject_cell: Option<NodeId> = None;
	let mut summary_cell: Option<NodeId> = None;
	let mut wip_input: Option<NodeId> = None;
	let mut create_input: Option<NodeId> = None;
	let commit = commit_fill.as_ref().map(|c| c.commit);
	let stash_ref = stash_fill.as_ref().map(|s| s.stash);
	let wip_row = wip_fill.is_some();
	let wip_has_msg = order.contains(&GraphColumn::Message);
	let merge_conflict = wip_fill
		.as_ref()
		.is_some_and(|w| w.wip.node_type == Some(WipNodeType::MergeConflict));
	let stash_row = stash_fill.is_some();
	let has_tl_div = commit_fill.as_ref().is_some_and(|c| c.timeline_divider);
	let mut ref_chips = commit_fill.as_mut().map(|c| std::mem::take(&mut c.chips));
	let mut ghost_chip = commit_fill.as_mut().and_then(|c| c.ghost_chip.take());
	let mut inline_create = commit_fill.as_mut().and_then(|c| c.inline_create.take());
	let mut more_info = commit_fill.as_mut().filter(|c| c.hidden_len > 0).map(|c| {
		(
			std::mem::take(&mut c.more_title),
			std::mem::take(&mut c.more_commit),
			std::mem::take(&mut c.more_hover_commit),
			std::mem::take(&mut c.more_block),
			c.more_skip,
			c.hidden_len,
		)
	});
	// One site for every row kind: a slot whose item turns between working-tree,
	// stash and commit drops the previous kind's cells.
	ui!(patch doc, root =>
		<div class="kg-row" class:loader={false} class:wip={wip_row} class:merge-conflict={merge_conflict}
			class:stash={stash_row} class:local={local} class:tl-div={has_tl_div} title={row_title}>
			if let Some(w) = &wip_fill {
				if wip_has_msg {
					for col in order.iter().copied(), key = col {
						<div class={col_cell_class(col)} title={Option::<String>::None}>
							match col {
								GraphColumn::Ref => {
									if !on_phone && let Some((icon, name)) = &w.conflict_branch {
										<div class="kg-chips">
											<span class={format!("kg-chip muted l{}", w.color)}>
												<i:{*icon}/>
												<span class="nm">{name.clone()}</span>
											</span>
										</div>
										if ref_left_of_graph {
											<span class={format!("kg-ref-line kg-link l{}", w.color)}/>
										}
									} else if !on_phone && let Some(chip) = &w.chip {
										<div class="kg-chips">
											<span class={format!("kg-chip {} l{}", chip.class(), w.color)}
												class:head={chip.head} title={chip.title()}>
												<i:{chip.icon()}/>
												<span class="nm">{chip.name.clone()}</span>
											</span>
										</div>
									}
								},
								GraphColumn::Graph => {
									if let Some(left) = w.wt_ring_left {
										<span class={format!("kg-wt-ring l{}", w.color)} style:left={left}/>
									}
								},
								GraphColumn::Message => {
									if let Some(msg) = &w.conflict_msg {
										<span class="kg-warn-ic"><i:warn/></span>
										<span class="kg-subj">{msg.clone()}</span>
									} else if w.wip.linked.is_none() {
										<span class="kg-wip-ic"><i:pen/></span>
										if on_phone {
											<span class="kg-subj">{w.label.clone()}</span>
										} else {
											<input ref={&mut wip_input} class="kg-wip-in"
												style:width={w.input_width}
												placeholder={tr!("git.graph.wip_message_placeholder")}
												autocomplete="off" spellcheck="false"
												on:pointerdown={|doc: &mut Document, ev: &mut Event| {
													if ev.button == PointerButton::Primary && !ev.mods.secondary {
														ev.stop();
														doc.emit(ev.current, GraphAction::SelectMainWip);
													} else {
														on_text_field_context(doc, ev);
													}
												}}
												on:click={|_, ev: &mut Event| ev.stop()}
												on:dblclick={|_, ev: &mut Event| ev.stop()}
												on:input={|doc: &mut Document, ev: &mut Event| {
													let v = doc.input_value(ev.current).to_owned();
													doc.style(ev.current)
														.set(P::Width, Length::Px(wip_input_width(&v)));
													doc.emit(ev.current, GraphAction::WipSummaryInput(v));
												}}
												on:keydown={|doc: &mut Document, ev: &mut Event| on_wip_input_key(doc, ev)}/>
										}
										<span class="kg-counts">
											if w.wip.conflicts > 0 {
												<span class="cnt cf">{tr!("git.graph.count_plural_one_conflict_other_conflicts", count = w.wip.conflicts)}</span>
											}
											if !on_phone && !w.summary_items.is_empty() {
												for &(kind, n) in &w.summary_items, key = kind as u8 {
													<span class={format!("cnt {}", kind.class())}>{format!("{}{n}", kind.glyph())}</span>
												}
											} else {
												if w.wip.staged > 0 {
													<span class="cnt st">{tr!("git.graph.value_staged", value = w.wip.staged)}</span>
												}
												if w.wip.unstaged > 0 {
													<span class="cnt un">{tr!("git.graph.value_unstaged", value = w.wip.unstaged)}</span>
												}
											}
										</span>
									} else {
										if let Some(icon) = w.icon {
											<span class="kg-wip-ic wt"><i:{icon}/></span>
										}
										<span class="kg-subj">{w.linked_title.clone()}</span>
										<span class="kg-counts">
											if on_phone && let Some(chip) = &w.chip {
												<div class="kg-chips">
													<span class={format!("kg-chip {} l{}", chip.class(), w.color)}
														class:head={chip.head} title={chip.title()}>
														<i:{chip.icon()}/>
														<span class="nm">{chip.name.clone()}</span>
													</span>
												</div>
											}
											if !on_phone && !w.summary_items.is_empty() {
												for &(kind, n) in &w.summary_items, key = kind as u8 {
													<span class={format!("cnt {}", kind.class())}>{format!("{}{n}", kind.glyph())}</span>
												}
											} else {
												<span class="cnt wt">{tr!("git.graph.count_plural_one_change_other_changes", count = w.wip.staged)}</span>
											}
										</span>
										if !on_phone && let Some(open_path) = w.open_path.clone() {
											<button class="btn sm kg-wt-open"
												on:pointerdown={|_, ev: &mut Event| ev.stop()}
												on:dblclick={|_, ev: &mut Event| ev.stop()}
												on:click={move |doc: &mut Document, ev: &mut Event| {
													ev.stop();
													doc.emit(ev.current, GraphAction::OpenWorktree(open_path.clone()));
												}}>{tr!("git.graph.open_worktree")}</button>
										}
									}
								},
								GraphColumn::Author
								| GraphColumn::Changes
								| GraphColumn::Datetime
								| GraphColumn::Sha => {},
							}
						</div>
					}
				} else {
					for col in order.iter().copied().filter(|&c| matches!(c, GraphColumn::Ref | GraphColumn::Graph)), key = col {
						<div class={col_cell_class(col)} title={Option::<String>::None}>
							if col == GraphColumn::Ref {
								if !on_phone && let Some((icon, name)) = &w.conflict_branch {
									<div class="kg-chips">
										<span class={format!("kg-chip muted l{}", w.color)}>
											<i:{*icon}/>
											<span class="nm">{name.clone()}</span>
										</span>
									</div>
									if ref_left_of_graph {
										<span class={format!("kg-ref-line kg-link l{}", w.color)}/>
									}
								} else if !on_phone && let Some(chip) = &w.chip {
									<div class="kg-chips">
										<span class={format!("kg-chip {} l{}", chip.class(), w.color)}
											class:head={chip.head} title={chip.title()}>
											<i:{chip.icon()}/>
											<span class="nm">{chip.name.clone()}</span>
										</span>
									</div>
								}
							} else if col == GraphColumn::Graph
								&& let Some(left) = w.wt_ring_left
							{
								<span class={format!("kg-wt-ring l{}", w.color)} style:left={left}/>
							}
						</div>
					}
					<div class="kg-c kg-wip-body" title={Option::<String>::None}>
						if let Some(msg) = &w.conflict_msg {
							<span class="kg-warn-ic"><i:warn/></span>
							<span class="kg-subj">{msg.clone()}</span>
						} else if w.wip.linked.is_none() {
							<span class="kg-wip-ic"><i:pen/></span>
							if on_phone {
								<span class="kg-subj">{w.label.clone()}</span>
							} else {
								<input ref={&mut wip_input} class="kg-wip-in"
									style:width={w.input_width}
									placeholder={tr!("git.graph.wip_message_placeholder")}
									autocomplete="off" spellcheck="false"
									on:pointerdown={|doc: &mut Document, ev: &mut Event| {
										if ev.button == PointerButton::Primary && !ev.mods.secondary {
											ev.stop();
											doc.emit(ev.current, GraphAction::SelectMainWip);
										} else {
											on_text_field_context(doc, ev);
										}
									}}
									on:click={|_, ev: &mut Event| ev.stop()}
									on:dblclick={|_, ev: &mut Event| ev.stop()}
									on:input={|doc: &mut Document, ev: &mut Event| {
										let v = doc.input_value(ev.current).to_owned();
										doc.style(ev.current)
											.set(P::Width, Length::Px(wip_input_width(&v)));
										doc.emit(ev.current, GraphAction::WipSummaryInput(v));
									}}
									on:keydown={|doc: &mut Document, ev: &mut Event| on_wip_input_key(doc, ev)}/>
							}
							<span class="kg-counts">
								if w.wip.conflicts > 0 {
									<span class="cnt cf">{tr!("git.graph.count_plural_one_conflict_other_conflicts", count = w.wip.conflicts)}</span>
								}
								if !on_phone && !w.summary_items.is_empty() {
									for &(kind, n) in &w.summary_items, key = kind as u8 {
										<span class={format!("cnt {}", kind.class())}>{format!("{}{n}", kind.glyph())}</span>
									}
								} else {
									if w.wip.staged > 0 {
										<span class="cnt st">{tr!("git.graph.value_staged", value = w.wip.staged)}</span>
									}
									if w.wip.unstaged > 0 {
										<span class="cnt un">{tr!("git.graph.value_unstaged", value = w.wip.unstaged)}</span>
									}
								}
							</span>
						} else {
							if let Some(icon) = w.icon {
								<span class="kg-wip-ic wt"><i:{icon}/></span>
							}
							<span class="kg-subj">{w.linked_title.clone()}</span>
							<span class="kg-counts">
								if on_phone && let Some(chip) = &w.chip {
									<div class="kg-chips">
										<span class={format!("kg-chip {} l{}", chip.class(), w.color)}
											class:head={chip.head} title={chip.title()}>
											<i:{chip.icon()}/>
											<span class="nm">{chip.name.clone()}</span>
										</span>
									</div>
								}
								if !on_phone && !w.summary_items.is_empty() {
									for &(kind, n) in &w.summary_items, key = kind as u8 {
										<span class={format!("cnt {}", kind.class())}>{format!("{}{n}", kind.glyph())}</span>
									}
								} else {
									<span class="cnt wt">{tr!("git.graph.count_plural_one_change_other_changes", count = w.wip.staged)}</span>
								}
							</span>
							if !on_phone && let Some(open_path) = w.open_path.clone() {
								<button class="btn sm kg-wt-open"
									on:pointerdown={|_, ev: &mut Event| ev.stop()}
									on:dblclick={|_, ev: &mut Event| ev.stop()}
									on:click={move |doc: &mut Document, ev: &mut Event| {
										ev.stop();
										doc.emit(ev.current, GraphAction::OpenWorktree(open_path.clone()));
									}}>{tr!("git.graph.open_worktree")}</button>
							}
						}
					</div>
				}
			} else if let Some(s) = &stash_fill {
				for col in order.iter().copied(), key = col {
					<div class={col_cell_class(col)}
						title={(col == GraphColumn::Datetime).then(|| s.date_full.clone()).flatten()}>
						match col {
							GraphColumn::Graph => {
								<span class={format!("kg-stash-node l{}", s.color)} style:left={s.node_left}><i:stash/></span>
							},
							GraphColumn::Message => {
								if !on_phone {
									<span class={format!("kg-streak l{}", s.color)}/>
								}
								<span ref={&mut subject_cell} class="kg-subj"/>
							},
							GraphColumn::Datetime => {
								{s.date_short.clone()}
							},
							GraphColumn::Sha => {
								{s.label.clone()}
							},
							GraphColumn::Ref | GraphColumn::Author | GraphColumn::Changes => {},
						}
					</div>
				}
			} else if let Some(c) = &commit_fill {
				for col in order.iter().copied(), key = col {
					<div class={col_cell_class(col)}
						title={match col {
							GraphColumn::Datetime => c.date_full.clone(),
							GraphColumn::Author if c.author_compact => Some(c.commit.author.clone()),
							_ => None,
						}}>
						match col {
							GraphColumn::Ref => {
								if let Some(ic) = inline_create.take() {
									<div class="kg-create-ref" class:invalid={ic.invalid}
										on:pointerdown={|_, ev: &mut Event| ev.stop()}
										on:click={|_, ev: &mut Event| ev.stop()}>
										<i:{ic.icon}/>
										<input ref={&mut create_input} class="kg-create-ref-in"
											placeholder={ic.placeholder} autocomplete="off" spellcheck="false"
											aria-invalid={ic.invalid.then_some("true")}
											on:pointerdown={|doc: &mut Document, ev: &mut Event| on_text_field_context(doc, ev)}
											on:input={|doc: &mut Document, ev: &mut Event| {
												let v = doc.input_value(ev.current).to_owned();
												doc.emit(ev.current, GraphAction::CreateRefInput(v));
											}}
											on:keydown={|doc: &mut Document, ev: &mut Event| on_create_ref_key(doc, ev)}/>
										if ic.invalid {
											<span class="kg-create-ref-err" title={ic.err}><i:warn/></span>
										}
									</div>
									if c.ref_left_of_graph {
										<span class={format!("kg-ref-line kg-link l{}", c.color)} class:head={c.head}/>
									}
								} else if c.has_chips {
									<div class="kg-chips">
										if let Some(chips) = ref_chips.take() {
											for cell in chips, key = cell.ci {
												<span class={format!("kg-chip {} l{}", cell.chip.class(), c.color)}
													class:head={cell.chip.head} class:pinned={cell.chip.pinned} title={cell.chip.title()}
													data-ref={cell.drag_target.as_ref().map(|t| t.name.clone())}
													data-repo={(cell.drag_target.is_some() || c.hidden_len > 0).then(|| c.repo_key.clone()).flatten()}
													data-tag={cell.drag_target.as_ref().filter(|t| t.tag).map(|_| true)}
													data-remotes={cell.drag_target.as_ref().and_then(|t| refdrag::encode_remotes(&t.remotes))}
													data-remote-header={cell.drag_target.as_ref().filter(|t| t.remote_header).map(|_| "1")}
													data-detached={cell.drag_target.as_ref().filter(|t| t.detached).map(|_| "1")}
													data-more-commit={(c.hidden_len > 0).then(|| c.more_commit.clone())}
													data-more-block={(c.hidden_len > 0).then(|| c.more_block.clone())}
													on:pointerenter={move |doc: &mut Document, ev: &mut Event| {
														doc.emit(ev.current, GraphAction::RefHover {
															commit: cell.hover_commit.clone(),
															name:   cell.hover_name.clone(),
														});
													}}
													on:pointerleave={|doc: &mut Document, ev: &mut Event| {
														doc.emit(ev.current, GraphAction::RefLeave);
													}}
													on:pointerdown={move |doc: &mut Document, ev: &mut Event| {
														if ev.button == PointerButton::Secondary
															|| (ev.button == PointerButton::Primary && ev.mods.secondary)
														{
															ev.prevent();
															ev.stop();
															doc.emit(ev.current, GraphAction::ChipMenu {
																chip:   cell.menu.clone(),
																commit: cell.commit.clone(),
																x:      ev.x,
																y:      ev.y,
															});
														} else if ev.button == PointerButton::Primary
															&& (ev.mods.shift || ev.mods.primary)
														{
															ev.stop();
															doc.emit(ev.current, GraphAction::ChipSelect {
																commit: cell.select_commit.clone(),
																extend: ev.mods.shift,
																toggle: ev.mods.primary,
															});
														} else if ev.button == PointerButton::Primary {
															ev.stop();
															if let (Some(origin), Some(target)) =
																(&cell.origin, &cell.drag_target)
															{
																refdrag::arm_doc(doc, ev, origin, target);
															}
														}
													}}
													on:click={move |doc: &mut Document, ev: &mut Event| {
														ev.stop();
														if ev.mods.shift || ev.mods.primary {
															return;
														}
														doc.emit(ev.current, GraphAction::ChipClick(cell.click_commit.clone()));
													}}
													on:dblclick={move |doc: &mut Document, ev: &mut Event| {
														ev.stop();
														doc.emit(ev.current, GraphAction::ChipOpen(cell.open.clone()));
													}}>
													<i:{cell.chip.icon()}/>
													<span class="nm">{cell.chip.name.clone()}</span>
													if cell.badge {
														<span class="rb" class:count-only={cell.chip.kind == ChipKind::Remote}>
															<i:globe/>
															if cell.chip.remotes.len() > 1 {
																<span class="n">{cell.chip.remotes.len()}</span>
															}
														</span>
													}
													if cell.chip.has_upstream_badge() {
														<span class="kg-up" title={cell.upstream_title.clone()}
															on:pointerdown={|_, ev: &mut Event| ev.stop()}
															on:click={|_, ev: &mut Event| ev.stop()}
															on:dblclick={move |doc: &mut Document, ev: &mut Event| {
																ev.stop();
																doc.emit(ev.current, GraphAction::UpstreamSync {
																	branch:  cell.up_branch.clone(),
																	ahead:   cell.up_ahead,
																	behind:  cell.up_behind,
																	is_head: cell.up_head,
																});
															}}>
															if cell.up_behind > 0 {
																<span class="kg-up-b">{format!("↓{}", ref_label::cap_count(cell.up_behind))}</span>
															}
															if cell.up_ahead > 0 {
																<span class="kg-up-a">{format!("↑{}", ref_label::cap_count(cell.up_ahead))}</span>
															}
														</span>
													}
												</span>
											}
										}
										if let Some((
											more_title,
											more_commit,
											more_hover_commit,
											more_block,
											more_skip,
											hidden_len,
										)) = more_info.take()
										{
											<span class="kg-chip more" title={more_title}
												data-more-commit={more_commit.clone()}
												data-more-block={more_block}
												data-repo={c.repo_key.clone()}
												on:pointerdown={|_, ev: &mut Event| ev.stop()}
												on:pointerenter={move |doc: &mut Document, ev: &mut Event| {
													doc.emit(ev.current, GraphAction::MoreHover {
														anchor: ev.current,
														commit: more_hover_commit.clone(),
													});
												}}
												on:pointerleave={|doc: &mut Document, ev: &mut Event| {
													doc.emit(ev.current, GraphAction::MoreLeave);
												}}
												on:click={move |doc: &mut Document, ev: &mut Event| {
													ev.stop();
													doc.emit(ev.current, GraphAction::MoreMenu {
														anchor: ev.current,
														commit: more_commit.clone(),
														skip:   more_skip,
													});
												}}>{format!("+{hidden_len}")}</span>
										}
									</div>
									if c.ref_left_of_graph {
										<span class={format!("kg-ref-line kg-link l{}", c.color)} class:head={c.head}/>
									}
								} else if let Some(gchip) = ghost_chip.take() {
									<div class="kg-chips ghost">
										<span class={format!("kg-chip kg-ref-ghost {} l{}", gchip.class(), c.color)}>
											<i:{gchip.icon()}/>
											<span class="nm">{gchip.name}</span>
										</span>
									</div>
								}
							},
							GraphColumn::Graph => {
								if let Some((class, left, opacity)) = &c.avatar {
									<AuthorAvatar name={c.commit.author.clone()} email={c.commit.email.clone()}
										class={class.clone()} style:left={*left} style:opacity={*opacity}
										images={c.images.clone()}
										co_authors={c.commit.co_authors.clone()}/>
								}
							},
							GraphColumn::Message => {
								if !on_phone {
									<span class={format!("kg-streak l{}", c.color)}/>
								}
								if !on_phone && let Some(sig) = c.commit.signature.as_deref() {
									<button class={format!("git-sig kg-sig {}", peek::sig_tone(sig.status))}
										aria-label={peek::sig_title(sig.status)}
										title={peek::sig_title(sig.status)}
										on:pointerdown={|_, ev: &mut Event| {
											if ev.button == PointerButton::Primary && !ev.mods.secondary {
												ev.stop();
											}
										}}
										on:click={{
											let sig = sig.clone();
											let sig_anchor = Rc::clone(&src.sig_hover_anchor);
											move |doc: &mut Document, ev: &mut Event| {
												ev.stop();
												let anchor = ev.current;
												sig_anchor.set(Some(anchor));
												let sig = sig.clone();
												crate::view::defer(doc, move |app| peek::open_signature(app, anchor, &sig));
											}
										}}
										on:pointerenter={{
											let sig = sig.clone();
											let sig_anchor = Rc::clone(&src.sig_hover_anchor);
											move |doc: &mut Document, ev: &mut Event| {
												let anchor = ev.current;
												sig_anchor.set(Some(anchor));
												let sig = sig.clone();
												crate::view::defer_tracked(doc, move |app| {
													peek::hover_signature(app, anchor, sig);
												});
											}
										}}
										on:pointerleave={|doc: &mut Document, ev: &mut Event| {
											let anchor = ev.current;
											crate::view::defer_tracked(doc, move |app| {
												peek::leave_signature(app, anchor);
											});
										}}>
										<i:{peek::sig_icon(sig.status)}/>
									</button>
								}
								<span ref={&mut subject_cell} class="kg-subj"/>
								if !c.commit.summary.is_empty() {
									<span ref={&mut summary_cell} class="kg-sum"/>
								}
							},
							GraphColumn::Author => {
								if c.show_author {
									<AuthorAvatar name={c.commit.author.clone()} email={c.commit.email.clone()}
										class={if c.author_compact { "" } else { "sm" }} images={c.images.clone()}
										co_authors={c.commit.co_authors.clone()}/>
									if !c.author_compact {
										<span class="nm">{c.commit.author.clone()}</span>
									}
								}
							},
							GraphColumn::Changes => {},
							GraphColumn::Datetime => {
								{c.date_short.clone()}
							},
							GraphColumn::Sha => {
								{c.sha.clone()}
							},
						}
					</div>
				}
			}
		</div>
	);
	if let (Some(node), Some(val)) = (wip_input, wip_val) {
		let stamp_changed = doc
			.state::<WipInputStamp>(node)
			.is_none_or(|s| s.0 != src.wip_stamp);
		if (stamp_changed || doc.focused() != Some(node)) && doc.input_value(node) != val {
			doc.set_input_value(node, &val);
			doc.style(node)
				.set(P::Width, Length::Px(wip_input_width(&val)));
		}
		doc.set_state(node, WipInputStamp(src.wip_stamp));
	}
	if let (Some(node), Some(val)) = (create_input, create_val)
		&& doc.focused() != Some(node)
		&& doc.input_value(node) != val
	{
		doc.set_input_value(node, &val);
	}
	if let Some(commit) = commit {
		if let Some(subject_cell) = subject_cell {
			code::set_text(doc, subject_cell, &commit.subject);
		}
		if !commit.summary.is_empty()
			&& let Some(summary_cell) = summary_cell
		{
			code::set_text(doc, summary_cell, &commit.summary);
		}
		if src.show_changes {
			patch_changes_cell(doc, src, root, item);
		}
	} else if let Some(stash) = stash_ref
		&& let Some(subject_cell) = subject_cell
	{
		code::set_text(doc, subject_cell, &stash.message);
	}
	if let Some(lanes_cell) = doc
		.children(root)
		.iter()
		.copied()
		.find(|&n| doc.has_class(n, "kg-lanes"))
	{
		let selected = Rc::new(Cell::new(src.state(item).sel));
		doc.set_state(lanes_cell, RowSelected(Rc::clone(&selected)));
		doc.set_painted(lanes_cell, Lanes {
			item,
			paint,
			dark: Rc::clone(&src.dark),
			density: Rc::clone(&src.density),
			phone: Rc::clone(&src.phone_rows),
			selected,
			cache: Rc::clone(&src.lane_cache),
		});
	}

	want
}

/// Rendered `Changes` cell data for a commit row (monochrome glass bar at
/// rest, tinted add/del bar and compact delta readout on hover or selection).
struct ChangesFill {
	files:        String,
	added_text:   Option<String>,
	deleted_text: Option<String>,
	added_pct:    f32,
	deleted_pct:  f32,
	title:        String,
}

/// A working-tree row's content ([`fill`]).
struct WipFill<'a> {
	wip:             &'a Wip,
	color:           u8,
	/// A linked worktree's chip and icon.
	chip:            Option<Chip>,
	icon:            Option<Icon>,
	/// The main working tree's label (phone fallback).
	label:           String,
	/// A linked worktree's label.
	linked_title:    String,
	/// Muted ref pill for a `merge-conflict-node`.
	conflict_branch: Option<(Icon, String)>,
	/// Conflict count message for a `merge-conflict-node`.
	conflict_msg:    Option<String>,
	/// Auto-growing width of the main WIP inline message input.
	input_width:     f32,
	/// Ordered `InlineWorkDirSummary` diff-type counts.
	summary_items:   Vec<(DiffSummaryKind, usize)>,
	/// Linked worktree path for the inline `Open` button.
	open_path:       Option<PathBuf>,
	/// Left offset (px) for the animated dashed status ring on secondary
	/// worktrees.
	wt_ring_left:    Option<f32>,
}

/// Inline ref creation form mounted inside `.kg-refs` on the target commit row.
struct InlineCreateFill {
	icon:        Icon,
	invalid:     bool,
	err:         Option<String>,
	placeholder: std::borrow::Cow<'static, str>,
}

/// An inline stash row's content ([`fill`]).
struct StashFill<'a> {
	stash:      &'a Stash,
	color:      u8,
	node_left:  f32,
	date_short: String,
	date_full:  Option<String>,
	label:      String,
}

/// One shown ref chip of a commit row, with what its listeners own.
struct ChipCell {
	ci:             usize,
	chip:           Chip,
	drag_target:    Option<RefTarget>,
	origin:         Option<Origin>,
	commit:         String,
	click_commit:   String,
	select_commit:  String,
	hover_commit:   String,
	hover_name:     String,
	menu:           Chip,
	open:           Chip,
	badge:          bool,
	upstream_title: String,
	up_branch:      String,
	up_ahead:       u32,
	up_behind:      u32,
	up_head:        bool,
}

/// A commit row's content ([`fill`]).
struct CommitFill<'a> {
	commit:            &'a stencil_git::model::Commit,
	color:             u8,
	head:              bool,
	has_chips:         bool,
	ref_left_of_graph: bool,
	chips:             Vec<ChipCell>,
	ghost_chip:        Option<Chip>,
	inline_create:     Option<InlineCreateFill>,
	/// Refs past the shown chips.
	hidden_len:        usize,
	/// Shown chips (the `+N` menu lists the refs past them).
	more_skip:         usize,
	more_title:        String,
	more_commit:       String,
	more_hover_commit: String,
	more_block:        String,
	repo_key:          Option<String>,
	avatar:            Option<(String, f32, f32)>,
	show_author:       bool,
	author_compact:    bool,
	images:            super::avatar::Images,
	date_short:        String,
	date_full:         Option<String>,
	sha:               String,
	timeline_divider:  bool,
}

/// What the UI calls a working tree of `kind`.
fn noun(kind: WorktreeKind) -> std::borrow::Cow<'static, str> {
	match kind {
		WorktreeKind::Linked => tr!("git.graph.worktree"),
		WorktreeKind::Checkout => tr!("git.graph.checkout"),
	}
}

/// Double-click on a chip in git block `id`: checks the branch or tag out
/// (nothing for the checked-out branch: only its ahead/behind badge pushes or
/// pulls), opens the worktree or checkout.
fn chip_open(app: &mut Tern, id: u64, chip: &Chip) {
	if chip.kind == ChipKind::Local && chip.head {
		return;
	}
	if matches!(chip.kind, ChipKind::Local | ChipKind::Remote)
		&& let Some(path) = super::repo(app, id)
			.and_then(|r| menus::worktree_holding_branch(&r.snap, &chip.name))
			.map(|w| w.path.clone())
	{
		open_worktree(app, id, &path);
		return;
	}
	let op = match chip.kind {
		ChipKind::Local | ChipKind::Remote => Op::Checkout(chip.target()),
		ChipKind::Tag => Op::CheckoutDetached(chip.name.clone()),
		ChipKind::Worktree | ChipKind::Checkout => {
			if let Some((_, path)) = worktree(app, id, chip) {
				open_worktree(app, id, &path);
			}
			return;
		},
		ChipKind::Detached => return,
	};
	if let Some(origin) = Origin::block(app, id) {
		super::run(app, &origin, op);
	}
	app.render();
}

/// Pulls or pushes in response to double-clicking an upstream ahead/behind
/// badge: pulls when behind, else pushes when ahead. A branch that is not
/// checked out is fast-forwarded or pushed where it is; one that diverged
/// from its upstream is checked out, to be integrated there.
fn upstream_sync(app: &mut Tern, id: u64, branch: &str, ahead: u32, behind: u32, is_head: bool) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	let upstream = super::repo(app, id).and_then(|r| {
		r.snap
			.branches
			.iter()
			.find(|b| b.remote.is_none() && b.name == branch)
			.and_then(|b| b.upstream.clone())
	});
	let op = if behind > 0 {
		if is_head {
			Op::Pull(app.session.settings.git.pull_mode)
		} else {
			if let Some(path) = super::repo(app, id)
				.and_then(|r| menus::worktree_holding_branch(&r.snap, branch))
				.map(|w| w.path.clone())
			{
				open_worktree(app, id, &path);
				return;
			}
			match upstream {
				Some(source) if ahead == 0 => Op::FastForwardTo { source, target: branch.to_owned() },
				_ => Op::Checkout(branch.to_owned()),
			}
		}
	} else if ahead > 0 {
		if is_head {
			Op::Push { force: false }
		} else {
			let Some((remote, remote_branch)) = upstream.and_then(|upstream| {
				super::repo(app, id)?
					.snap
					.branches
					.iter()
					.filter(|b| b.name == upstream)
					.find_map(|b| Some((b.remote.clone()?, b.short().to_owned())))
			}) else {
				return;
			};
			Op::PushBranch { local: branch.to_owned(), remote, remote_branch }
		}
	} else {
		return;
	};
	super::run(app, &origin, op);
	app.render();
}

/// The kind and root of the linked worktree or ovnfs checkout `chip` names
/// in git block `id`'s repository.
fn worktree(app: &Tern, id: u64, chip: &Chip) -> Option<(WorktreeKind, PathBuf)> {
	super::repo(app, id).and_then(|r| {
		r.snap
			.worktrees
			.iter()
			.find(|w| ChipKind::of(w.kind) == chip.kind && w.name == chip.name)
			.map(|w| (w.kind, w.path.clone()))
	})
}

/// Takes git block `id` to the linked worktree or ovnfs checkout at `path`,
/// in place (its toolbar's Back returns).
fn open_worktree(app: &mut Tern, id: u64, path: &Path) {
	let to = stencil_git::repos::Place::new(crate::session::hosts::host_of(id), path.to_path_buf());
	super::navigate(app, id, &to);
}

/// Right-click on a chip in git block `id`: the ref's menu.
fn chip_menu(app: &mut Tern, id: u64, chip: &Chip, commit: &str, x: f32, y: f32) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	match chip.kind {
		ChipKind::Local => menus::branch(app, &origin, &chip.name, None, x, y),
		ChipKind::Remote if chip.remotes.len() > 1 => {
			let items: Vec<MenuItem> = chip
				.remotes
				.iter()
				.map(|remote| {
					let (origin, name, remote) = (origin.clone(), chip.name.clone(), remote.clone());
					let label = format!("{remote}/{name}");
					MenuItem::new(label).lead(Icon::Globe).on_click(move |doc| {
						let (origin, name, remote) = (origin.clone(), name.clone(), remote.clone());
						crate::view::defer(doc, move |app| {
							menus::branch(app, &origin, &name, Some(&remote), x, y);
						});
					})
				})
				.collect();
			menus::open_at(app, x, y, items);
		},
		ChipKind::Remote => {
			let remote = chip.remotes.first().cloned().unwrap_or_default();
			menus::branch(app, &origin, &chip.name, Some(&remote), x, y);
		},
		ChipKind::Tag => menus::tag(app, &origin, &chip.name, x, y),
		ChipKind::Worktree | ChipKind::Checkout => {
			if let Some((_, path)) = worktree(app, id, chip) {
				menus::worktree(app, &origin, &path, x, y);
			}
		},
		ChipKind::Detached => {
			let oid = if commit.is_empty() {
				super::repo(app, id).and_then(|r| r.snap.head.oid().map(str::to_owned))
			} else {
				Some(commit.to_owned())
			};
			if let Some(oid) = oid {
				menus::detached_head(app, &origin, &oid, x, y);
			}
		},
	}
}

/// Opens the frosted-glass vertical ref-group stack popover (`RefPopover`)
/// anchored to `+N` chip `anchor` for `commit` (100-group cap, strict sort,
/// 250ms hover/context-menu lock via `ui.now`).
fn open_ref_popover(app: &mut Tern, id: u64, anchor: NodeId, commit: &str) {
	if crate::view::phone::on(app) || !app.ui.contains(anchor) {
		return;
	}
	if let Some(g) = graph_mut(&mut app.stage, id)
		&& let Some(pop) = &mut g.ref_popover
		&& pop.commit == commit
	{
		if let Some(timer) = pop.close_timer.take() {
			let pop_node = pop.pop;
			app.ui.cancel_timer_for(pop_node, timer);
		}
		pop.lock_until = app.ui.now + REF_POPOVER_LOCK_MS;
		return;
	}
	close_ref_popover(app, id);
	let Some((chips, color, snap)) = graph(&app.stage, id)
		.and_then(|g| g.model.as_ref())
		.and_then(|m| {
			let (row, c) = m.commit(commit)?;
			let color = m.snap.layout.rows.get(row).map_or(0, |l| l.color);
			let pinned = m.pinned.as_deref();
			let chips: Vec<Chip> =
				ref_label::ordered_groups(&c.refs, pinned, ref_label::MAX_REF_GROUPS)
					.into_iter()
					.map(|r| Chip::of_with_meta(r, &m.local_branch_meta, false, pinned))
					.collect();
			Some((chips, color, Rc::clone(&m.snap)))
		})
	else {
		return;
	};
	if chips.is_empty() {
		return;
	}
	let origin = Origin::block(app, id);
	let repo_key = origin.as_ref().map(refdrag::repo_key);
	let body = app.ui.body();
	let pop = app.ui.create(Tag::Div);
	app.ui.append(body, pop);
	app.ui
		.attach_component_sheets(pop, "tn-git-ref-pop", &[super::GRAPH]);
	let anchor_rect = app.ui.rect_now(anchor).raw();
	let cells: Vec<ChipCell> = chips
		.iter()
		.enumerate()
		.map(|(ci, chip)| {
			let badge = match chip.kind {
				ChipKind::Local => !chip.remotes.is_empty(),
				ChipKind::Remote => chip.remotes.len() > 1,
				_ => false,
			};
			ChipCell {
				ci,
				upstream_title: chip.upstream_title(),
				up_branch: chip.name.clone(),
				up_ahead: chip.ahead,
				up_behind: chip.behind,
				up_head: chip.head,
				hover_commit: commit.to_owned(),
				hover_name: chip.name.clone(),
				select_commit: commit.to_owned(),
				chip: chip.clone(),
				drag_target: chip.drag_target(commit, &snap),
				origin: origin.clone(),
				commit: commit.to_owned(),
				click_commit: commit.to_owned(),
				menu: chip.clone(),
				open: chip.clone(),
				badge,
			}
		})
		.collect();
	let commit_for_action = commit.to_owned();
	ui!(patch &mut app.ui, pop =>
		<div class="pop kg-ref-pop" role="group" aria-label={tr!("git.graph.branch_tag")}
			on:pointerenter={move |doc: &mut Document, _| {
				crate::view::defer_tracked(doc, move |app| lock_ref_popover(app, id));
			}}
			on:pointerleave={move |doc: &mut Document, _| {
				crate::view::defer_tracked(doc, move |app| schedule_close_ref_popover(app, id));
			}}>
			for cell in cells, key = cell.ci {
				<span class={format!("kg-chip {} l{}", cell.chip.class(), color)}
					class:head={cell.chip.head} class:pinned={cell.chip.pinned} title={cell.chip.title()}
					data-ref={cell.drag_target.as_ref().map(|t| t.name.clone())}
					data-repo={cell.drag_target.as_ref().and_then(|_| repo_key.clone())}
					data-tag={cell.drag_target.as_ref().filter(|t| t.tag).map(|_| true)}
					data-remotes={cell.drag_target.as_ref().and_then(|t| refdrag::encode_remotes(&t.remotes))}
					data-remote-header={cell.drag_target.as_ref().filter(|t| t.remote_header).map(|_| "1")}
					data-detached={cell.drag_target.as_ref().filter(|t| t.detached).map(|_| "1")}
					on:pointerenter={move |doc: &mut Document, _| {
						let (commit, name) = (cell.hover_commit.clone(), cell.hover_name.clone());
						crate::view::defer_tracked(doc, move |app| {
							on_action(app, id, &GraphAction::RefHover { commit, name });
						});
					}}
					on:pointerleave={move |doc: &mut Document, _| {
						crate::view::defer_tracked(doc, move |app| {
							on_action(app, id, &GraphAction::RefLeave);
						});
					}}
					on:pointerdown={move |doc: &mut Document, ev: &mut Event| {
						if ev.button == PointerButton::Secondary
							|| (ev.button == PointerButton::Primary && ev.mods.secondary)
						{
							ev.prevent();
							ev.stop();
							let (chip, commit, x, y) =
								(cell.menu.clone(), cell.commit.clone(), ev.x, ev.y);
							crate::view::defer(doc, move |app| {
								on_action(app, id, &GraphAction::ChipMenu { chip, commit, x, y });
							});
						} else if ev.button == PointerButton::Primary
							&& (ev.mods.shift || ev.mods.primary)
						{
							ev.stop();
							let (commit, extend, toggle) =
								(cell.select_commit.clone(), ev.mods.shift, ev.mods.primary);
							crate::view::defer(doc, move |app| {
								on_action(app, id, &GraphAction::ChipSelect { commit, extend, toggle });
							});
						} else if ev.button == PointerButton::Primary {
							ev.stop();
							if let (Some(origin), Some(target)) = (&cell.origin, &cell.drag_target) {
								refdrag::arm_doc(doc, ev, origin, target);
							}
						}
					}}
					on:click={move |doc: &mut Document, ev: &mut Event| {
						ev.stop();
						if ev.mods.shift || ev.mods.primary {
							return;
						}
						let commit = cell.click_commit.clone();
						crate::view::defer(doc, move |app| {
							on_action(app, id, &GraphAction::ChipClick(commit));
						});
					}}
					on:dblclick={move |doc: &mut Document, ev: &mut Event| {
						ev.stop();
						let chip = cell.open.clone();
						crate::view::defer(doc, move |app| {
							on_action(app, id, &GraphAction::ChipOpen(chip));
						});
					}}>
					<i:{cell.chip.icon()}/>
					<span class="nm">{cell.chip.name.clone()}</span>
					if cell.badge {
						<span class="rb" class:count-only={cell.chip.kind == ChipKind::Remote}>
							<i:globe/>
							if cell.chip.remotes.len() > 1 {
								<span class="n">{cell.chip.remotes.len()}</span>
							}
						</span>
					}
					if cell.chip.has_upstream_badge() {
						<span class="kg-up" title={cell.upstream_title.clone()}
							on:pointerdown={|_, ev: &mut Event| ev.stop()}
							on:click={|_, ev: &mut Event| ev.stop()}
							on:dblclick={move |doc: &mut Document, ev: &mut Event| {
								ev.stop();
								let action = GraphAction::UpstreamSync {
									branch:  cell.up_branch.clone(),
									ahead:   cell.up_ahead,
									behind:  cell.up_behind,
									is_head: cell.up_head,
								};
								crate::view::defer(doc, move |app| on_action(app, id, &action));
							}}>
							if cell.up_behind > 0 {
								<span class="kg-up-b">{format!("↓{}", ref_label::cap_count(cell.up_behind))}</span>
							}
							if cell.up_ahead > 0 {
								<span class="kg-up-a">{format!("↑{}", ref_label::cap_count(cell.up_ahead))}</span>
							}
						</span>
					}
				</span>
			}
		</div>
	);
	let z = app.ui.zoom_of(pop);
	let edge = z.window(8.0);
	let gap = z.window(4.0);
	let gfx::Size { w, h } = app.ui.viewport;
	let pop_w = z.window(220.0);
	let max_h = 320.0_f32;
	let left = anchor_rect.x.min(w - edge - pop_w).max(edge);
	let below_top = anchor_rect.y + anchor_rect.h + gap;
	let below = (h - edge - below_top).max(0.0);
	let above = (anchor_rect.y - gap - edge).max(0.0);
	let (side, inset, room) = if below >= z.window(120.0) || below >= above {
		(P::Top, below_top, below)
	} else {
		(P::Bottom, h - anchor_rect.y + gap, above)
	};
	app.ui
		.style(pop)
		.set(P::Left, z.local(left))
		.set(side, z.local(inset))
		.set(P::MaxHeight, z.local(room).clamp(80.0, max_h));
	app.ui
		.show_top_layer(pop, LayerTier::Popover, InputTrap::None);
	app.ui.set_layer_key_scope(pop, KeyScope::Passive);
	app.ui.set_layer_light_dismiss(pop, Some(anchor));
	app.ui.on_layer_dismiss(pop, move |doc| {
		crate::view::defer_tracked(doc, move |app| {
			if graph(&app.stage, id)
				.and_then(|g| g.ref_popover.as_ref())
				.is_some_and(|p| p.pop == pop)
			{
				close_ref_popover(app, id);
			}
		});
	});
	let lock_until = app.ui.now + REF_POPOVER_LOCK_MS;
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.ref_popover =
			Some(RefPopover { commit: commit_for_action, anchor, pop, lock_until, close_timer: None });
	}
}

/// Extends the ref stack popover's 250ms lock (on hover entry or context menu)
/// and cancels any scheduled close timer.
fn lock_ref_popover(app: &mut Tern, id: u64) {
	let now = app.ui.now;
	let cancel = graph_mut(&mut app.stage, id).and_then(|g| {
		let pop = g.ref_popover.as_mut()?;
		pop.lock_until = now + REF_POPOVER_LOCK_MS;
		pop.close_timer.take().map(|t| (pop.pop, t))
	});
	if let Some((node, timer)) = cancel {
		app.ui.cancel_timer_for(node, timer);
	}
}

/// Schedules closing the ref stack popover after the hover/context-menu lock
/// window expires (via `ui.now`).
fn schedule_close_ref_popover(app: &mut Tern, id: u64) {
	let now = app.ui.now;
	let Some((pop_node, wait, old_timer)) = graph_mut(&mut app.stage, id).and_then(|g| {
		let pop = g.ref_popover.as_mut()?;
		let wait = (pop.lock_until - now).max(REF_POPOVER_LOCK_MS);
		Some((pop.pop, wait, pop.close_timer.take()))
	}) else {
		return;
	};
	if let Some(timer) = old_timer {
		app.ui.cancel_timer_for(pop_node, timer);
	}
	let timer = app.ui.after_for(pop_node, wait, move |doc| {
		crate::view::defer_tracked(doc, move |app| {
			let still_locked = graph(&app.stage, id)
				.and_then(|g| g.ref_popover.as_ref())
				.is_some_and(|p| p.pop == pop_node && app.ui.now < p.lock_until);
			if still_locked {
				schedule_close_ref_popover(app, id);
			} else if graph(&app.stage, id)
				.and_then(|g| g.ref_popover.as_ref())
				.is_some_and(|p| p.pop == pop_node)
			{
				close_ref_popover(app, id);
			}
		});
	});
	if let Some(g) = graph_mut(&mut app.stage, id)
		&& let Some(pop) = &mut g.ref_popover
		&& pop.pop == pop_node
	{
		pop.close_timer = Some(timer);
	}
}

/// Immediately closes any active ref stack popover on git block `id`.
fn close_ref_popover(app: &mut Tern, id: u64) {
	let Some(pop) = graph_mut(&mut app.stage, id).and_then(|g| g.ref_popover.take()) else {
		return;
	};
	if let Some(timer) = pop.close_timer {
		app.ui.cancel_timer_for(pop.pop, timer);
	}
	if app.ui.contains(pop.pop) {
		app.ui.hide_top_layer(pop.pop);
		app.ui.remove(pop.pop);
	}
	clear_ref_hover_dim(app, id);
}

/// The `+N` chip's menu in git block `id`: commit `commit`'s refs past the
/// first `skip` ([`MORE_MENU_REFS`] of them, each opening its own menu,
/// then a `+N more` item listing the next ones), then the commit's
/// actions.
fn more_menu(app: &mut Tern, id: u64, anchor: NodeId, commit: &str, skip: usize) {
	close_ref_popover(app, id);
	let Some((page, rest)) = graph(&app.stage, id)
		.and_then(|g| g.model.as_ref())
		.and_then(|m| {
			let (_, c) = m.commit(commit)?;
			let pinned = m.pinned.as_deref();
			let page: Vec<Chip> = ref_label::ordered_groups(&c.refs, pinned, skip + MORE_MENU_REFS)
				.into_iter()
				.skip(skip)
				.map(|r| Chip::of(r, pinned))
				.collect();
			let rest = c.refs.len().saturating_sub(skip + page.len());
			Some((page, rest))
		})
	else {
		return;
	};
	let r = app.ui.rect_now(anchor).raw();
	let (x, y) = (r.x, r.y + r.h + 6.0);
	let next = skip + page.len();
	let mut items: Vec<MenuItem> = page
		.iter()
		.map(|chip| {
			let (c, commit_id) = (chip.clone(), commit.to_owned());
			MenuItem::new(chip.target())
				.lead(chip.icon())
				.on_click(move |doc| {
					let (c, commit_id) = (c.clone(), commit_id.clone());
					crate::view::defer(doc, move |app| chip_menu(app, id, &c, &commit_id, x, y));
				})
		})
		.collect();
	if rest > 0 {
		let commit = commit.to_owned();
		items.push(
			MenuItem::new(super::refs::more_label(rest))
				.lead(Icon::More)
				.on_click(move |doc| {
					let commit = commit.clone();
					crate::view::defer(doc, move |app| {
						crate::view::menus::close(app);
						more_menu(app, id, anchor, &commit, next);
					});
				}),
		);
	}
	items.push(MenuItem::separator());
	let commit = commit.to_owned();
	items.push(
		MenuItem::new(tr!("git.graph.commit_actions"))
			.lead(Icon::Commit)
			.on_click(move |doc| {
				let commit = commit.clone();
				crate::view::defer(doc, move |app| {
					if let Some(origin) = Origin::block(app, id) {
						menus::commit(app, &origin, &commit, x, y);
					}
				});
			}),
	);
	menus::toggle_below(app, anchor, items);
}

// ------------------------------------------------------------ create-ref

/// Keys inside the inline / floating create-ref input: `Enter` submits,
/// `Escape` cancels, non-chord keys stop graph navigation shortcuts.
fn on_create_ref_key(doc: &mut Document, ev: &mut Event) {
	match ev.key {
		Some(Key::Enter) => {
			ev.prevent();
			ev.stop();
			doc.emit(ev.current, GraphAction::CreateRefSubmit);
		},
		Some(Key::Escape) => {
			ev.prevent();
			ev.stop();
			doc.emit(ev.current, GraphAction::CreateRefCancel);
		},
		_ => {
			if !ev.mods.primary && !ev.mods.secondary {
				ev.stop();
			}
		},
	}
}

/// Sanitizes inline create-ref input (strips whitespace) and updates live
/// validation state.
fn update_create_ref_input(app: &mut Tern, id: u64, raw: &str) {
	let clean = format_ref_shorthand(raw);
	let mut validation_changed = false;
	let mut needs_refresh = false;
	let changed = graph_mut(&mut app.stage, id).is_some_and(|g| {
		let Some(create) = &mut g.create_ref else {
			return false;
		};
		let prev_err = (!create.value.is_empty())
			.then(|| dialog::ref_name_error(&create.value))
			.flatten();
		let next_err = (!clean.is_empty())
			.then(|| dialog::ref_name_error(&clean))
			.flatten();
		let diff = create.value != clean;
		validation_changed = prev_err != next_err;
		create.value.clone_from(&clean);
		if validation_changed && create.edge.is_none() {
			g.epoch += 1;
			needs_refresh = true;
		}
		diff || raw != clean
	});
	if !changed {
		return;
	}
	if let Some(focused) = app.ui.focused()
		&& app.ui.has_class(focused, "kg-create-ref-in")
		&& app.ui.input_value(focused) != clean
	{
		app.ui.set_input_value(focused, &clean);
	}
	if validation_changed {
		project(app, id);
		if needs_refresh {
			refresh(app, id);
		}
	}
}

/// Submits the active inline / floating create-ref input if valid.
fn submit_create_ref(app: &mut Tern, id: u64) {
	let Some(create) = graph(&app.stage, id).and_then(|g| g.create_ref.clone()) else {
		return;
	};
	let name = format_ref_shorthand(&create.value);
	if name.is_empty() || dialog::ref_name_error(&name).is_some() {
		return;
	}
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.create_ref = None;
		g.epoch += 1;
	}
	sync_create_ref_active(app);
	if let Some(origin) = Origin::block(app, id) {
		let op = match create.kind {
			CreateRefKind::Branch => Op::CreateBranch { name, at: Some(create.sha) },
			CreateRefKind::Tag => Op::CreateTag { name, at: create.sha, message: None },
		};
		super::run(app, &origin, op);
	}
	app.render();
	focus(app, id);
}

/// Cancels the active inline / floating create-ref input.
fn cancel_create_ref(app: &mut Tern, id: u64, restore_focus: bool) {
	let had = graph_mut(&mut app.stage, id).is_some_and(|g| {
		let had = g.create_ref.take().is_some();
		if had {
			g.epoch += 1;
		}
		had
	});
	if had {
		sync_create_ref_active(app);
		app.render();
		if restore_focus {
			focus(app, id);
		}
	}
}

/// Focuses the active inline or floating create-ref `<input>` in git block
/// `id`.
fn focus_create_ref(app: &mut Tern, id: u64) {
	if let Some(HistoryHandle { float_in: Some(node), .. }) = history(app, id)
		&& app.ui.contains(node)
	{
		stencil_kit::focus::focus(&mut app.ui, node);
		return;
	}
	let Some(sha) = graph(&app.stage, id)
		.and_then(|g| g.create_ref.as_ref())
		.map(|c| c.sha.clone())
	else {
		return;
	};
	if let Some(row) = row_of(app, id, &sha)
		&& let Some(input) = app
			.ui
			.query_all_in(row, ".kg-create-ref-in")
			.ok()
			.and_then(|v| v.into_iter().next())
	{
		stencil_kit::focus::focus(&mut app.ui, input);
	}
}

// ------------------------------------------------------------- wip input

/// Keys inside the inline `WorkDirMessageInput` on the primary WIP row:
/// `Cmd/Ctrl+Enter` commits (`Shift+Cmd/Ctrl+Enter` commits & pushes),
/// `Escape` returns focus to the commit list, and non-chord keys stop graph
/// navigation shortcuts while typing.
fn on_wip_input_key(doc: &mut Document, ev: &mut Event) {
	match ev.key {
		Some(Key::Enter) if ev.mods.primary || ev.mods.secondary => {
			ev.prevent();
			ev.stop();
			doc.emit(ev.current, GraphAction::WipCommit { push: ev.mods.shift });
		},
		Some(Key::Escape) => {
			ev.prevent();
			ev.stop();
			if let Some(scroller) = doc.closest(ev.current, ".kg-scroll") {
				stencil_kit::focus::focus(doc, scroller);
			}
		},
		_ => {
			if !ev.mods.primary && !ev.mods.secondary {
				ev.stop();
			}
		},
	}
}

// ----------------------------------------------------------- row dimming

/// Clears an active `RefHover` dimming trigger (canceling any pending 1s
/// timer and restoring normal opacity if engaged) before deriving any
/// fallback dimming trigger from the current selection.
fn clear_ref_hover_dim(app: &mut Tern, id: u64) {
	if graph(&app.stage, id)
		.and_then(|g| g.dim.trigger.as_ref())
		.is_some_and(|t| matches!(t, DimTrigger::RefHover { .. }))
	{
		set_dim_trigger(app, id, None);
		sync_dim_from_selection(app, id);
	}
}

/// Tracks whether the user is holding `Meta`/`Ctrl` alone on git block `id`
/// to engage delayed unrelated-row dimming for the selected commit.
fn set_dim_modifier(app: &mut Tern, id: u64, down: bool) {
	let changed = graph_mut(&mut app.stage, id).is_some_and(|g| {
		if g.dim.mod_key == down {
			return false;
		}
		g.dim.mod_key = down;
		true
	});
	if changed {
		sync_dim_from_selection(app, id);
	}
}

/// Derives the non-hover dimming trigger from the current selection (merge
/// commit focus or holding `Meta`/`Ctrl` on a single selected commit).
fn sync_dim_from_selection(app: &mut Tern, id: u64) {
	if graph(&app.stage, id)
		.and_then(|g| g.dim.trigger.as_ref())
		.is_some_and(|t| matches!(t, DimTrigger::RefHover { .. }))
	{
		return;
	}
	let mod_key = graph(&app.stage, id).is_some_and(|g| g.dim.mod_key);
	let next = super::repo(app, id).and_then(|repo| {
		let Selection::Commits { ids, .. } = &repo.sel else {
			return None;
		};
		if ids.len() != 1 {
			return None;
		}
		let sha = &ids[0];
		let commit = graph(&app.stage, id)
			.and_then(|g| g.model.as_ref())
			.filter(|m| m.history == repo.history())
			.and_then(|m| m.commit_index.get(sha).copied())
			.and_then(|i| repo.snap.commits.get(i))
			.or_else(|| repo.snap.commits.iter().find(|c| c.id == *sha))?;
		if commit.parents.len() > 1 {
			Some(DimTrigger::MergeFocus { commit: sha.clone() })
		} else if mod_key {
			Some(DimTrigger::ModifierHold { commit: sha.clone() })
		} else {
			None
		}
	});
	set_dim_trigger(app, id, next);
}

/// Arms or clears the 1-second delayed dimming timer (`ui.after_for` /
/// `ui.now`) for `next`.
fn set_dim_trigger(app: &mut Tern, id: u64, next: Option<DimTrigger>) {
	if crate::view::phone::on(app) {
		clear_dim_timer(app, id);
		let was_engaged = graph_mut(&mut app.stage, id).is_some_and(|g| {
			g.dim.trigger = None;
			std::mem::replace(&mut g.dim.engaged, false)
		});
		if was_engaged {
			project(app, id);
			refresh(app, id);
		}
		return;
	}
	let unchanged = graph(&app.stage, id).is_some_and(|g| g.dim.trigger == next);
	if unchanged {
		return;
	}
	clear_dim_timer(app, id);
	let was_engaged = graph(&app.stage, id).is_some_and(|g| g.dim.engaged);
	let Some(root) = graph_mut(&mut app.stage, id).map(|g| {
		g.dim.trigger.clone_from(&next);
		g.dim.engaged = false;
		g.root
	}) else {
		return;
	};
	if was_engaged {
		project(app, id);
		refresh(app, id);
	}
	let Some(expected) = next else {
		return;
	};
	if !app.ui.contains(root) {
		return;
	}
	let timer = app.ui.after_for(root, DIM_DELAY_MS, move |doc| {
		let expected = expected.clone();
		crate::view::defer_tracked(doc, move |app| {
			let should_engage = graph_mut(&mut app.stage, id).is_some_and(|g| {
				g.dim.timer = None;
				if g.dim.trigger.as_ref() == Some(&expected) {
					g.dim.engaged = true;
					true
				} else {
					false
				}
			});
			if should_engage {
				project(app, id);
				refresh(app, id);
			}
		});
	});
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.dim.timer = Some(timer);
	}
}

/// Cancels any pending dimming timer on git block `id`.
fn clear_dim_timer(app: &mut Tern, id: u64) {
	let cancel = graph_mut(&mut app.stage, id).and_then(|g| g.dim.timer.take().map(|t| (g.root, t)));
	if let Some((root, timer)) = cancel {
		app.ui.cancel_timer_for(root, timer);
	}
}

/// Selects a working tree of git block `id` for its inspector: the linked
/// worktree at root `linked`, else the block's own.
fn select_tree(app: &mut Tern, id: u64, linked: Option<PathBuf>) {
	super::with_repo(app, id, |repo, _| match linked {
		Some(root) => repo.select_worktree(root),
		None => repo.select_wip(),
	});
	app.render();
}

/// A click on item row `item` of git block `id`: handles the phone's range
/// tap mode and touch/phone tap selection (desktop pointer selection happens
/// immediately on `PointerDown` in [`row_press`]).
fn row_click(app: &mut Tern, id: u64, item: usize, touch: bool, extend: bool, toggle: bool) {
	if refdrag::swallow_click(app) {
		return;
	}
	if super::pages::ranging(app, id) {
		if let Some(Target::Commit(commit)) = target(app, id, item) {
			super::pages::range_tap(app, id, &commit);
		}
		return;
	}
	if touch || crate::view::phone::on(app) {
		row_press(app, id, item, extend, toggle);
	}
}

/// A primary press (`PointerDown`, LMB) on item row `item` of git block `id`:
/// immediately selects its commit (Shift uses backtrack-contract range math,
/// ⌘/Ctrl toggles) or working tree, so selection is responsive and status
/// refreshes cannot swallow clicks.
fn row_press(app: &mut Tern, id: u64, item: usize, extend: bool, toggle: bool) {
	if super::pages::ranging(app, id) {
		return;
	}
	match target(app, id, item) {
		Some(Target::Commit(commit)) => {
			super::with_repo(app, id, |repo, _| repo.select_commit(&commit, extend, toggle));
			app.render();
		},
		Some(Target::Stash { target, .. }) => {
			super::with_repo(app, id, |repo, _| repo.inspect(&target));
			app.render();
		},
		Some(Target::Wip(linked)) => select_tree(app, id, linked),
		None => {},
	}
}

/// A double-click on item row `item` of git block `id`: the row of a linked
/// worktree or an ovnfs checkout takes the block to it.
fn row_open(app: &mut Tern, id: u64, item: usize) {
	if let Some(Target::Wip(Some(root))) = target(app, id, item) {
		open_worktree(app, id, &root);
	}
}

/// Right-click on item row `item` of git block `id`: selects an
/// unselected commit or stash and opens its menu, or selects a working tree.
fn row_menu(app: &mut Tern, id: u64, item: usize, x: f32, y: f32) {
	let phone = crate::view::phone::on(app);
	match target(app, id, item) {
		// On the phone a long press lifts the commit's peek over its
		// actions; tapping the peek opens its page.
		Some(Target::Commit(commit)) if phone => {
			if let Some(s) = slot(app, id, item) {
				super::peek::open_phone(app, id, &commit, s.root);
			}
		},
		Some(Target::Commit(commit)) => {
			let selected = super::repo(app, id).is_some_and(|r| r.sel.contains(&commit));
			if !selected {
				super::with_repo(app, id, |repo, _| repo.select_commit(&commit, false, false));
				app.render();
			}
			if let Some(origin) = Origin::block(app, id) {
				menus::commit(app, &origin, &commit, x, y);
			}
		},
		// On the phone a long press opens the native phone stash menu at the
		// touch point instead of pushing the stash page underneath a desktop
		// context popover.
		Some(Target::Stash { index, .. }) if phone => {
			super::pages::hold_stash(app, id, index, Vec2::new(x, y));
		},
		Some(Target::Stash { index, target }) => {
			let selected = super::repo(app, id).is_some_and(|r| r.sel.contains(&target));
			if !selected {
				super::with_repo(app, id, |repo, _| repo.inspect(&target));
				app.render();
			}
			if let Some(origin) = Origin::block(app, id) {
				menus::stash(app, &origin, index, x, y);
			}
		},
		Some(Target::Wip(linked)) => {
			let linked_path = linked.clone();
			select_tree(app, id, linked);
			if !phone {
				wip_menu(app, id, linked_path, x, y);
			}
		},
		None => {},
	}
}

/// Context menu for a primary or linked-worktree WIP row in git block `id`.
fn wip_menu(app: &mut Tern, id: u64, linked: Option<PathBuf>, x: f32, y: f32) {
	if let Some(path) = linked {
		if let Some(origin) = Origin::block(app, id) {
			menus::worktree(app, &origin, &path, x, y);
		}
		return;
	}
	let (Some(origin), Some((has_staged, unstaged_paths, dirty))) = (
		Origin::block(app, id),
		super::repo(app, id).map(|r| {
			let has_staged = r.snap.working.files.iter().any(|f| f.staged.is_some());
			let unstaged_paths: Vec<String> = r
				.snap
				.working
				.files
				.iter()
				.filter(|f| f.unstaged.is_some())
				.map(|f| f.path.clone())
				.collect();
			let dirty = r.snap.working.is_dirty();
			(has_staged, unstaged_paths, dirty)
		}),
	) else {
		return;
	};
	let mut items = Vec::new();
	if !unstaged_paths.is_empty() {
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.changes_wip.stage_all"))
				.lead(Icon::Plus)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::run(app, &o, Op::StageAll);
						app.render();
					});
				}),
		);
	}
	if has_staged {
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.changes_wip.unstage_all"))
				.lead(Icon::Minus)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::run(app, &o, Op::UnstageAll);
						app.render();
					});
				}),
		);
	}
	if dirty {
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.toolbar.stash_changes"))
				.lead(Icon::Stash)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::run(app, &o, Op::Stash(None));
						app.render();
					});
				}),
		);
	}
	if !unstaged_paths.is_empty() {
		if !items.is_empty() {
			items.push(MenuItem::separator());
		}
		let (o, paths) = (origin, unstaged_paths);
		items.push(
			MenuItem::new(tr!("git.menus.reset_discard_all"))
				.lead(Icon::Trash)
				.danger()
				.on_click(move |doc| {
					let (o, paths) = (o.clone(), paths.clone());
					crate::view::defer(doc, move |app| {
						super::changes::confirm_discard(app, &o, &paths);
					});
				}),
		);
	}
	menus::open_at(app, x, y, items);
}

/// Force click on item row `item` of git block `id` (or a ref chip on
/// it): peeks at its commit; the release then does not click.
fn row_peek(app: &mut Tern, id: u64, item: usize, x: f32) {
	let Some(s) = slot(app, id, item) else {
		return;
	};
	if let Some(Target::Commit(commit)) = target(app, id, item) {
		let _ = super::peek::open(app, id, &commit, s.root, x);
	}
}

/// The mounted row of commit `commit` in git block `id`'s graph, if it is
/// in the window.
pub fn row_of(app: &Tern, id: u64, commit: &str) -> Option<NodeId> {
	graph(&app.stage, id)?
		.slots
		.iter()
		.find_map(|s| match target(app, id, s.item) {
			Some(Target::Commit(c)) if c == commit => Some(s.root),
			Some(Target::Stash { target, .. }) if target == commit => Some(s.root),
			_ => None,
		})
}

/// What an item row stands for.
enum Target {
	/// A commit id.
	Commit(String),
	/// An inline stash entry (`stash@{index}` and its commit OID).
	Stash { index: usize, target: String },
	/// A working tree (`Some` root for a linked one).
	Wip(Option<PathBuf>),
}

/// What item row `item` of git block `id` stands for, as the row shows it
/// (not as a snapshot that arrived since would number it).
fn target(app: &Tern, id: u64, item: usize) -> Option<Target> {
	graph(&app.stage, id)?.model.as_ref()?.target(item)
}

// ------------------------------------------------------------------ search

/// Keys in the graph's search field: Enter / ↓ next, ⇧Enter / ↑
/// previous, Esc closes.
fn on_search_key(doc: &mut Document, ev: &mut Event) {
	let action = match (&ev.key, ev.mods.shift) {
		(Some(Key::Enter), false) | (Some(Key::Down), _) => GraphAction::StepSearch(1),
		(Some(Key::Enter), true) | (Some(Key::Up), _) => GraphAction::StepSearch(-1),
		(Some(Key::Escape), _) => GraphAction::CloseSearch,
		_ => return,
	};
	ev.stop();
	ev.prevent();
	doc.emit(ev.current, action);
}

/// Moves to the next or previous hit in git block `id`'s repository.
fn step_search(app: &mut Tern, id: u64, delta: isize) {
	super::with_repo(app, id, |repo, _| repo.search_step(delta));
	app.render();
}

/// Closes git block `id`'s search; focus in its bar goes to the commit
/// list.
pub fn close_search(app: &mut Tern, id: u64) {
	super::with_repo(app, id, |repo, _| repo.close_search());
	let in_bar = history(app, id)
		.and_then(|h| app.ui.parent(h.input))
		.is_some_and(|bar| {
			app.ui
				.focused()
				.is_some_and(|f| app.ui.ancestors(f).any(|a| a == bar))
		});
	app.render();
	if in_bar {
		focus(app, id);
	}
}

// ----------------------------------------------------------------- columns

/// Builds the graph header context / settings gear menu items.
fn header_menu_items(app: &Tern) -> Vec<MenuItem> {
	let s = &app.session.settings.git;
	let visible_count = s.visible_columns().len();
	let density = s.graph_density;
	let avatar_only = s.author_avatar_only;
	let mut items = Vec::with_capacity(DEFAULT_COLUMN_ORDER.len() + 10);
	items.push(MenuItem::section(tr!("git.graph.columns")));
	for col in DEFAULT_COLUMN_ORDER {
		let on = s.column_visible(col);
		let only_one = visible_count <= 1 && on;
		items.push(
			MenuItem::new(col_label(col))
				.checked(on)
				.disabled(only_one)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						let cur = app.session.settings.git.column_visible(col);
						app.session.settings.git.set_column_visible(col, !cur);
						app.session.save_settings();
						app.render();
					});
				}),
		);
	}
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("git.graph.menu_density_rich"))
			.checked(density == GraphDensity::Rich)
			.on_click(|doc| {
				crate::view::defer(doc, |app| {
					app.session.settings.git.graph_density = GraphDensity::Rich;
					app.session.save_settings();
					app.render();
				});
			}),
	);
	items.push(
		MenuItem::new(tr!("git.graph.menu_density_compact"))
			.checked(density == GraphDensity::Compact)
			.on_click(|doc| {
				crate::view::defer(doc, |app| {
					app.session.settings.git.graph_density = GraphDensity::Compact;
					app.session.save_settings();
					app.render();
				});
			}),
	);
	items.push(
		MenuItem::new(tr!("git.graph.menu_author_avatar_only"))
			.checked(avatar_only)
			.on_click(|doc| {
				crate::view::defer(doc, |app| {
					let cur = app.session.settings.git.author_avatar_only;
					app.session.settings.git.author_avatar_only = !cur;
					app.session.save_settings();
					app.render();
				});
			}),
	);
	items.push(MenuItem::separator());
	items.push(MenuItem::new(tr!("git.graph.reset_column_widths")).on_click(|doc| {
		crate::view::defer(doc, |app| {
			app.session.settings.git.reset_column_widths();
			app.session.save_settings();
			app.render();
		});
	}));
	items.push(MenuItem::new(tr!("git.graph.reset_column_order")).on_click(|doc| {
		crate::view::defer(doc, |app| {
			app.session.settings.git.reset_column_order();
			app.session.save_settings();
			app.render();
		});
	}));
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("git.graph.git_preferences"))
			.lead(Icon::Gear)
			.on_click(|doc| {
				crate::view::defer(doc, |app| {
					crate::view::prefs::open(app, Some(crate::view::prefs::Page::Git));
				});
			}),
	);
	items
}

/// Secondary-press handler for editable text `<input>` elements in the git
/// views: focuses the field and opens the standard Cut / Copy / Paste / Select
/// All context menu without bubbling to parent rows.
pub(super) fn on_text_field_context(doc: &mut Document, ev: &mut Event) {
	let context = ev.button == PointerButton::Secondary
		|| (cfg!(target_os = "macos") && ev.button == PointerButton::Primary && ev.mods.secondary);
	if !context {
		return;
	}
	ev.prevent();
	ev.stop();
	let node = ev.current;
	let (x, y) = (ev.x, ev.y);
	doc.focus(node);
	crate::view::defer(doc, move |app| {
		if !crate::view::phone::on(app) {
			open_field_menu(app, node, x, y);
		}
	});
}

/// Standard editable text context menu (`Cut`, `Copy`, `Paste`, `Select All`)
/// for an `<input>` node.
fn open_field_menu(app: &mut Tern, node: NodeId, x: f32, y: f32) {
	if !app.ui.contains(node) {
		return;
	}
	let input = app.ui.node(node).input();
	let value = input.value();
	let (start, end) = (input.anchor().min(input.caret()), input.anchor().max(input.caret()));
	let has_sel = start != end;
	let has_text = !value.is_empty();
	let all_selected = has_text && start == 0 && end == value.len();

	let run = move |label: &str, icon: Icon, keys: &str, cmd: EditCommand, disabled: bool| {
		MenuItem::new(label)
			.lead(icon)
			.sub(crate::view::menus::spelled(keys))
			.disabled(disabled)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if app.ui.contains(node) {
						app.ui.focus(node);
						app.ui.handle_input(InputEvent::Command(cmd));
					}
				});
			})
	};
	let items = vec![
		run(&tr!("core.menus.cut"), Icon::Scissors, "cmd+x", EditCommand::Cut, !has_sel),
		run(&tr!("core.menus.copy"), Icon::Copy, "cmd+c", EditCommand::Copy, !has_sel),
		MenuItem::new(tr!("core.menus.paste"))
			.lead(Icon::Clipboard)
			.sub(crate::view::menus::spelled("cmd+v"))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if app.ui.contains(node) {
						app.ui.focus(node);
						app.input.paste = Some(crate::view::Paste::Text);
					}
				});
			}),
		MenuItem::separator(),
		run(
			&tr!("core.menus.select_all"),
			Icon::Selection,
			"cmd+a",
			EditCommand::SelectAll,
			!has_text || all_selected,
		),
	];
	menus::open_at(app, x, y, items);
}

/// Opens the graph header right-click context menu at viewport `(x, y)`.
fn header_menu(app: &mut Tern, id: u64, x: f32, y: f32) {
	close_author_popover(app, id);
	let items = header_menu_items(app);
	let _ = menus::open_at(app, x, y, items);
}

/// Opens (or toggles) the graph header settings menu below `anchor`.
fn header_menu_below(app: &mut Tern, id: u64, anchor: NodeId) {
	close_author_popover(app, id);
	let items = header_menu_items(app);
	menus::toggle_below(app, anchor, items);
}

/// Starts dragging a column grip of git block `id`.
fn grip_down(
	doc: &mut Document,
	id: u64,
	root: NodeId,
	ev: &mut Event,
	col: GraphColumn,
	idx: usize,
) {
	if ev.button != PointerButton::Primary {
		return;
	}
	let Some(cell) = doc.parent(ev.current) else {
		return;
	};
	let Some(track) = doc.parent(cell) else {
		return;
	};
	// Widths are px at the graph's zoom; the pointer moves in window px.
	let z = doc.zoom_of(cell);
	let initial: Vec<f32> = doc
		.children(track)
		.iter()
		.map(|&child| z.local(doc.rect_now(child).raw().w).round())
		.collect();
	let visible = doc
		.state::<Rc<Cols>>(root)
		.map_or_default(|c| c.visible.clone());
	if visible.len() != initial.len() || idx + 1 >= visible.len() {
		return;
	}
	let x0 = ev.x;
	let grip = ev.current;
	doc.set_pointer_capture(grip);
	doc.add_class(grip, "dragging");
	doc.add_class(root, "resizing");
	ev.prevent();
	ev.stop();
	crate::view::defer(doc, move |app| {
		let lane_count = super::repo(app, id).map_or(1, |repo| repo.snap.layout.width.max(1));
		let s = &app.session.settings.git;
		let auto = auto_lanes(lane_count, s.graph_density);
		let graph_was_auto = s.graph_column_width.is_none();
		let message_was_auto = s.message_column_width.is_none();
		let preferred: Vec<f32> = visible
			.iter()
			.map(|&c| match c {
				GraphColumn::Graph => s.graph_column_width.unwrap_or(auto),
				other => s
					.column_width(other)
					.unwrap_or_else(|| other.meta().default_width),
			})
			.collect();
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.resize = Some(Resize {
				col,
				idx,
				visible,
				initial,
				preferred,
				graph_was_auto,
				message_was_auto,
				x0,
				z,
			});
		}
	});
}

/// Resizes the column under git block `id`'s held grip with `Graph`
/// `contentWidth` cap and last-column scrollbar reserve.
fn grip_move(doc: &mut Document, id: u64, ev: &Event) {
	if !doc.has_class(ev.current, "dragging")
		|| doc.input().pressed() != Some(PointerButton::Primary)
	{
		return;
	}
	let x = ev.x;
	crate::view::defer(doc, move |app| {
		let Some(r) = graph(&app.stage, id).and_then(|g| g.resize.clone()) else {
			return;
		};
		let lane_count = super::repo(app, id).map_or(1, |repo| repo.snap.layout.width.max(1));
		let content_w = lanes_content_width(lane_count, app.session.settings.git.graph_density);
		let desired = (r.initial[r.idx] + r.z.local(x - r.x0)).round();
		let widths = redistribute_resize(
			&r.visible,
			&r.initial,
			&r.preferred,
			r.idx,
			desired,
			content_w,
			SCROLLBAR_RESERVE,
		);
		let s = &mut app.session.settings.git;
		for ((&col, &w), &orig) in r.visible.iter().zip(&widths).zip(&r.initial) {
			let rounded = w.round();
			if col == GraphColumn::Graph
				&& r.col != GraphColumn::Graph
				&& r.graph_was_auto
				&& (rounded - orig).abs() < 0.5
			{
				if s.graph_column_width.is_some() {
					s.set_column_width(col, None);
				}
				continue;
			}
			if col == GraphColumn::Message && r.col != GraphColumn::Message && r.message_was_auto {
				if s.message_column_width.is_some() {
					s.set_column_width(col, None);
				}
				continue;
			}
			let current = s.column_width(col);
			if current.is_some_and(|cur| (rounded - cur).abs() < 0.5)
				|| (current.is_none() && (rounded - orig).abs() < 0.5)
			{
				continue;
			}
			if col == GraphColumn::Author && r.col == GraphColumn::Author {
				s.author_avatar_only = false;
			}
			s.set_column_width(col, Some(rounded));
		}
		sync_cols(app, id);
		sync_header(app, id);
	});
}

/// Ends git block `id`'s grip drag and persists the widths (every graph
/// takes them at the render).
fn grip_up(doc: &mut Document, id: u64, ev: &Event) {
	let grip = ev.current;
	crate::view::defer(doc, move |app| {
		if app.ui.contains(grip) {
			app.ui.remove_class(grip, "dragging");
		}
		let Some(g) = graph_mut(&mut app.stage, id) else {
			return;
		};
		let root = g.root;
		let active = g.resize.take().is_some();
		let needs_refill = std::mem::take(&mut g.resize_needs_refill);
		if needs_refill {
			g.lane_cache.borrow_mut().clear();
			g.epoch += 1;
		}
		app.ui.remove_class(root, "resizing");
		if !active {
			return;
		}
		app.session.save_settings();
		app.render();
	});
}

/// Double-click on a grip: back to the default width (`Graph` and `Message`:
/// auto-fit), in every graph.
fn reset_col(app: &mut Tern, col: GraphColumn) {
	let s = &mut app.session.settings.git;
	s.set_column_width(col, None);
	if col == GraphColumn::Author {
		s.author_avatar_only = false;
	}
	app.session.save_settings();
	app.render();
}

/// Begins a potential horizontal drag-to-reorder on column header `col`.
fn col_drag_down(doc: &mut Document, id: u64, ev: &mut Event, col: GraphColumn) {
	if ev.button != PointerButton::Primary || ev.mods.secondary {
		return;
	}
	if doc.closest(ev.target, ".kg-grip,button").is_some() {
		return;
	}
	let x0 = ev.x;
	doc.set_pointer_capture(ev.current);
	ev.prevent();
	crate::view::defer(doc, move |app| {
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.col_drag = Some(ColDrag { col, x0, active: false, target: None });
		}
	});
}

/// Updates the active column-header drag insertion indicator (`.drop-left` /
/// `.drop-right`).
fn col_drag_move(doc: &mut Document, id: u64, track: NodeId, ev: &Event) {
	if doc.input().pressed() != Some(PointerButton::Primary) {
		return;
	}
	let x = ev.x;
	let boxes: Vec<(f32, f32)> = doc
		.children(track)
		.iter()
		.map(|&child| {
			let r = doc.rect_now(child).raw();
			(r.x, r.x + r.w)
		})
		.collect();
	crate::view::defer(doc, move |app| {
		let Some(g) = graph_mut(&mut app.stage, id) else {
			return;
		};
		let Some(drag) = &mut g.col_drag else {
			return;
		};
		let mut activated = false;
		if !drag.active {
			if (x - drag.x0).abs() < COL_DRAG_THRESHOLD {
				return;
			}
			drag.active = true;
			activated = true;
			app.ui.add_class(g.root, "col-dragging");
		}
		let visible = app
			.ui
			.state::<Rc<Cols>>(g.root)
			.map_or_default(|c| c.visible.clone());
		let mut next_target = None;
		if visible.len() == boxes.len() && !visible.is_empty() {
			let mut hovered = None;
			for (i, &(left, right)) in boxes.iter().enumerate() {
				if x >= left && x <= right {
					hovered = Some((i, left, right));
					break;
				}
			}
			let (idx, left, right) = hovered.unwrap_or_else(|| {
				if x < boxes[0].0 {
					(0, boxes[0].0, boxes[0].1)
				} else {
					let last = boxes.len() - 1;
					(last, boxes[last].0, boxes[last].1)
				}
			});
			let dest = visible[idx];
			if dest != drag.col {
				let mid = f32::midpoint(left, right);
				next_target = Some((dest, x >= mid));
			}
		}
		let changed = drag.target != next_target;
		drag.target = next_target;
		if activated || changed {
			sync_header(app, id);
		}
	});
}

/// Finishes or cancels a column-header drag-to-reorder and persists the new
/// order when dropped on another column.
fn col_drag_up(doc: &mut Document, id: u64, _ev: &Event, cancelled: bool) {
	crate::view::defer(doc, move |app| {
		let Some(g) = graph_mut(&mut app.stage, id) else {
			return;
		};
		let Some(drag) = g.col_drag.take() else {
			return;
		};
		let root = g.root;
		app.ui.remove_class(root, "col-dragging");
		if !cancelled
			&& drag.active
			&& let Some((target, after)) = drag.target
		{
			let next =
				reorder_columns(&app.session.settings.git.graph_columns_order, drag.col, target, after);
			app.session.settings.git.graph_columns_order = next;
			app.session.save_settings();
			app.render();
		} else {
			sync_header(app, id);
		}
	});
}

// ---------------------------------------------------------- author popover

/// Closes git block `id`'s Author filter popover if open.
pub fn close_author_popover(app: &mut Tern, id: u64) -> bool {
	let Some(pop) = graph_mut(&mut app.stage, id).and_then(|g| g.author_pop.take()) else {
		return false;
	};
	if app.ui.contains(pop.layer) {
		app.ui.hide_top_layer(pop.layer);
		app.ui.remove(pop.layer);
		return true;
	}
	false
}

/// Opens or closes the searchable multi-select Author filter popover anchored
/// to the Author column header's filter button `anchor`.
fn toggle_author_popover(app: &mut Tern, id: u64, anchor: NodeId) {
	crate::view::menus::close(app);
	super::peek::close(app);
	if close_author_popover(app, id) {
		return;
	}
	let body = app.ui.body();
	let layer = app.ui.create(Tag::Div);
	app.ui.append(body, layer);
	app.ui
		.attach_component_sheets(layer, "tn-git-author-pop", &[super::GRAPH]);
	app.ui.on_layer_dismiss(layer, move |doc| {
		crate::view::defer(doc, move |app| {
			close_author_popover(app, id);
		});
	});
	if let Some(g) = graph_mut(&mut app.stage, id) {
		g.author_pop = Some(AuthorPop {
			layer,
			anchor,
			input: NodeId::default(),
			list: NodeId::default(),
			query: String::new(),
			authors: Rc::default(),
			row_count: None,
		});
	}
	sync_author_popover(app, id);
	let input = graph(&app.stage, id)
		.and_then(|g| g.author_pop.as_ref())
		.map(|p| p.input);
	app.ui.after_layout(layer, move |doc| {
		place_author_popover(doc, layer, anchor);
		if let Some(input) = input
			&& doc.contains(input)
		{
			stencil_kit::focus::focus(doc, input);
		}
		crate::view::defer_tracked(doc, move |app| {
			request_author_popover_avatars(app, id);
		});
	});
}

/// Requests avatar fetches only for the currently mounted/wanted rows of git
/// block `id`'s virtualized Author filter popover (never eagerly for every
/// loaded author).
fn request_author_popover_avatars(app: &Tern, id: u64) {
	let Some((list, authors)) = graph(&app.stage, id)
		.and_then(|g| g.author_pop.as_ref())
		.map(|p| (p.list, Rc::clone(&p.authors)))
	else {
		return;
	};
	if !app.ui.contains(list) || authors.is_empty() {
		return;
	}
	let wanted = app.ui.wanted_items(list);
	let end = wanted.end.min(authors.len());
	let start = wanted.start.min(end);
	for entry in &authors[start..end] {
		if !entry.email.is_empty() {
			app.git.avatars.request(&app.session.repos, &entry.email);
		}
	}
}

/// Moves keyboard focus to virtualized author row `index` inside `list`,
/// pinning and revealing it first if off-screen.
fn focus_author_row(doc: &mut Document, list: NodeId, index: usize) {
	if !doc.contains(list) {
		return;
	}
	doc.pin_item(list, Some(index));
	doc.reveal_item(list, index, ScrollBlock::Nearest);
	let idx_str = index.to_string();
	let find_btn = |doc: &Document, list: NodeId, idx_str: &str| {
		doc.children(list).iter().copied().find(|&child| {
			doc.attr(child, "data-idx")
				.and_then(|v| v.text())
				.is_some_and(|t| t == idx_str)
		})
	};
	if let Some(btn) = find_btn(doc, list, &idx_str) {
		stencil_kit::focus::focus(doc, btn);
		return;
	}
	doc.after_layout(list, move |doc| {
		if !doc.contains(list) {
			return;
		}
		if let Some(btn) = doc.children(list).iter().copied().find(|&child| {
			doc.attr(child, "data-idx")
				.and_then(|v| v.text())
				.is_some_and(|t| t == idx_str)
		}) {
			stencil_kit::focus::focus(doc, btn);
		}
	});
}

/// Positions the Author filter popover under `anchor` (flipping above when
/// needed), clamped inside the viewport.
fn place_author_popover(doc: &mut Document, pop: NodeId, anchor: NodeId) {
	if !doc.contains(pop) || !doc.contains(anchor) {
		return;
	}
	let a = doc.rect_now(anchor).raw();
	let size = doc.box_size(pop);
	let (w, h) = (size.w, size.h);
	let (vw, vh) = (doc.viewport.w, doc.viewport.h);
	let left = (a.x + a.w - w).min(vw - w - POP_EDGE).max(POP_EDGE);
	let below = a.y + a.h + POP_GAP;
	let top = if below + h > vh - POP_EDGE {
		(a.y - POP_GAP - h).max(POP_EDGE)
	} else {
		below
	};
	let z = doc.zoom_of(pop);
	doc.style(pop)
		.set(P::Left, z.local(left))
		.set(P::Top, z.local(top));
}

/// Refreshes the open Author filter popover's virtualized author list and
/// clear state, caching [`unique_authors`] per history revision.
fn sync_author_popover(app: &mut Tern, id: u64) {
	let Some(pop) = graph(&app.stage, id).and_then(|g| g.author_pop.clone()) else {
		return;
	};
	if !app.ui.contains(pop.layer) {
		if let Some(g) = graph_mut(&mut app.stage, id) {
			g.author_pop = None;
		}
		return;
	}
	if !app.ui.contains(pop.anchor)
		|| crate::view::phone::on(app)
		|| !app.session.settings.git.column_visible(GraphColumn::Author)
	{
		close_author_popover(app, id);
		return;
	}
	let Some((history, selected, commits_non_empty)) = super::repo(app, id)
		.map(|r| (r.history(), Rc::new(r.author_filter.clone()), !r.snap.commits.is_empty()))
	else {
		close_author_popover(app, id);
		return;
	};
	let needs_cache = graph(&app.stage, id).is_some_and(|g| {
		g.authors_history != history || (g.authors_cache.is_empty() && commits_non_empty)
	});
	if needs_cache
		&& let Some(fresh) = super::repo(app, id).map(|r| {
			unique_authors(&r.snap.commits)
				.into_iter()
				.map(|entry| {
					let name_lower = entry.name.to_lowercase();
					let email_lower = entry.email.to_lowercase();
					CachedAuthor { entry, name_lower, email_lower }
				})
				.collect::<Vec<_>>()
		})
		&& let Some(g) = graph_mut(&mut app.stage, id)
	{
		g.authors_cache = fresh;
		g.authors_history = history;
	}
	let needle = pop.query.trim().to_lowercase();
	let authors: Rc<Vec<AuthorEntry>> = Rc::new(graph(&app.stage, id).map_or_default(|g| {
		g.authors_cache
			.iter()
			.filter(|cached| {
				needle.is_empty()
					|| cached.name_lower.contains(&needle)
					|| cached.email_lower.contains(&needle)
			})
			.map(|cached| cached.entry.clone())
			.collect()
	}));
	let has_filter = !selected.is_empty();
	let images = app.git.avatars.images();
	let layer = pop.layer;
	let row_count = authors.len();
	#[expect(clippy::cast_precision_loss, reason = "popover row count fits comfortably in f32")]
	let list_h = (row_count as f32 * AF_ROW_H).min(AF_LIST_MAX_H);
	let row_authors = Rc::clone(&authors);
	let row_selected = Rc::clone(&selected);
	let row_images = Rc::clone(&images);
	let mut input = NodeId::default();
	let mut list: Option<NodeId> = None;
	ui!(patch &mut app.ui, layer =>
		<layer class="pop kg-af-pop" role="dialog" tier={LayerTier::Popover} dismiss={Some(pop.anchor)}
			aria-label={tr!("git.graph.filter_by_author")}
			on:keydown={move |doc: &mut Document, ev: &mut Event| {
				if ev.key == Some(Key::Escape) {
					ev.prevent();
					ev.stop();
					crate::view::defer(doc, move |app| {
						close_author_popover(app, id);
						focus(app, id);
					});
				}
			}}>
			<div class="kg-af-head">
				<input ref={&mut input} class="kg-af-in"
					placeholder={tr!("git.graph.filter_authors")}
					autocomplete="off" spellcheck="false"
					on:pointerdown={|doc: &mut Document, ev: &mut Event| on_text_field_context(doc, ev)}
					on:input={move |doc: &mut Document, ev: &mut Event| {
						let q = doc.input_value(ev.current).to_owned();
						crate::view::defer(doc, move |app| {
							if let Some(p) = graph_mut(&mut app.stage, id).and_then(|g| g.author_pop.as_mut()) {
								p.query = q;
							}
							sync_author_popover(app, id);
						});
					}}
					on:keydown={move |doc: &mut Document, ev: &mut Event| {
						if ev.key == Some(Key::Down) && row_count > 0 {
							ev.prevent();
							ev.stop();
							crate::view::defer(doc, move |app| {
								if let Some(list) = graph(&app.stage, id).and_then(|g| g.author_pop.as_ref()).map(|p| p.list) {
									focus_author_row(&mut app.ui, list, 0);
								}
							});
						}
					}}/>
				<button class="btn sm kg-af-clear" disabled={!has_filter}
					on:click={move |doc: &mut Document, ev: &mut Event| {
						ev.stop();
						crate::view::defer(doc, move |app| {
							super::with_repo(app, id, |repo, _| repo.clear_author_filter());
							app.render();
						});
					}}>{tr!("git.graph.clear_filter")}</button>
			</div>
			if row_count == 0 {
				<div class="kg-af-empty">{tr!("git.graph.no_matching_authors")}</div>
			} else {
				<VirtualList ref={&mut list} class="kg-af-list" role="menu"
					style:height={Length::Px(list_h)}
					selection={ItemSelection::Widget}
					rows={authors.iter().enumerate().map(|(i, a)| {
						let on = selected.contains(&a.key);
						let has_img = !a.email.is_empty() && images.borrow().contains_key(&a.email);
						(i as u64, stencil_hash::hash((&a.key, &a.name, &a.email, a.count, on, has_img)))
					})}
					estimate={|_, _| AF_ROW_H}
					on:scroll={move |doc: &mut Document, _| {
						crate::view::defer_tracked(doc, move |app| {
							request_author_popover_avatars(app, id);
						});
					}}>
					|index, _key| <button class="kg-af-row"
						class:on={row_selected.contains(&row_authors[index].key)}
						role="menuitemcheckbox"
						aria-checked={row_selected.contains(&row_authors[index].key).to_string()}
						data-idx={index.to_string()}
						on:click={move |doc: &mut Document, ev: &mut Event| {
							ev.stop();
							crate::view::defer(doc, move |app| {
								let Some(key) = graph(&app.stage, id)
									.and_then(|g| g.author_pop.as_ref())
									.and_then(|p| p.authors.get(index))
									.map(|a| a.key.clone())
								else {
									return;
								};
								super::with_repo(app, id, |repo, _| repo.toggle_author_filter(&key));
								app.render();
							});
						}}
						on:keydown={move |doc: &mut Document, ev: &mut Event| {
							let next = match ev.key {
								Some(Key::Down) => (index + 1 < row_count).then_some(index + 1),
								Some(Key::Up) if index == 0 => {
									ev.prevent();
									ev.stop();
									crate::view::defer(doc, move |app| {
										if let Some(inp) = graph(&app.stage, id).and_then(|g| g.author_pop.as_ref()).map(|p| p.input)
											&& app.ui.contains(inp)
										{
											stencil_kit::focus::focus(&mut app.ui, inp);
										}
									});
									return;
								},
								Some(Key::Up) => Some(index - 1),
								Some(Key::Home) => Some(0),
								Some(Key::End) => row_count.checked_sub(1),
								_ => None,
							};
							if let Some(next) = next {
								ev.prevent();
								ev.stop();
								crate::view::defer(doc, move |app| {
									if let Some(list) = graph(&app.stage, id).and_then(|g| g.author_pop.as_ref()).map(|p| p.list) {
										focus_author_row(&mut app.ui, list, next);
									}
								});
							}
						}}>
						<span class="kg-af-chk">
							if row_selected.contains(&row_authors[index].key) {
								<i:check/>
							}
						</span>
						<AuthorAvatar name={row_authors[index].name.clone()} email={row_authors[index].email.clone()}
							class="sm" images={Rc::clone(&row_images)}/>
						<span class="kg-af-who">
							<span class="nm">{if row_authors[index].name.is_empty() { row_authors[index].email.clone() } else { row_authors[index].name.clone() }}</span>
							if !row_authors[index].email.is_empty() {
								<span class="em">{row_authors[index].email.clone()}</span>
							}
						</span>
						<span class="kg-af-cnt">{row_authors[index].count}</span>
					</button>
				</VirtualList>
			}
		</layer>
	);
	let count_changed = pop.row_count.is_some_and(|prev| prev != row_count);
	let list_node = list.unwrap_or_default();
	if let Some(p) = graph_mut(&mut app.stage, id).and_then(|g| g.author_pop.as_mut()) {
		p.input = input;
		p.list = list_node;
		p.authors = authors;
		p.row_count = Some(row_count);
	}
	if count_changed {
		let anchor = pop.anchor;
		app.ui.after_layout(layer, move |doc| {
			place_author_popover(doc, layer, anchor);
			crate::view::defer_tracked(doc, move |app| {
				request_author_popover_avatars(app, id);
			});
		});
	} else if row_count > 0 {
		app.ui.after_layout(layer, move |doc| {
			crate::view::defer_tracked(doc, move |app| {
				request_author_popover_avatars(app, id);
			});
		});
	}
}

// ------------------------------------------------------------------ lanes

/// Geometry constants for one [`GraphDensity`] mode.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GraphModeConstants {
	/// Whether compact mode is active.
	is_compact:          bool,
	/// Lane edge stroke width (px).
	line_width:          f32,
	/// Left/right edge gutter width for clamped off-screen nodes (px).
	gutter_width:        f32,
	/// Left padding inside the lanes column (px).
	padding_left:        f32,
	/// Right padding inside the lanes column (px).
	padding_right:       f32,
	/// Horizontal distance between adjacent lane centers (px).
	column_width:        f32,
	/// Outer commit node diameter (px).
	node_diameter:       f32,
	/// Outer merge node diameter (px).
	merge_node_diameter: f32,
	/// Inner author avatar diameter (`node_diameter - 2 * line_width`, px).
	avatar_diameter:     f32,
	/// Quarter-circle elbow radius where a line turns between lanes (px).
	elbow_radius:        f32,
}

impl GraphModeConstants {
	/// Returns the lane, node and gutter metrics for `density`.
	const fn for_density(density: GraphDensity) -> Self {
		let compact = matches!(density, GraphDensity::Compact);
		let line_width = if compact { 1.0 } else { 2.0 };
		let gutter_width = if compact { 10.0 } else { 24.0 };
		let padding_left = if compact { 4.0 } else { 8.0 };
		let padding_right = if compact { 4.0 } else { 8.0 };
		let column_width = if compact { 10.0 } else { 18.0 };
		let node_diameter = if compact { column_width } else { 20.0 };
		let merge_node_diameter = if compact { column_width } else { DOT_R * 2.0 };
		let avatar_diameter = node_diameter - 2.0 * line_width;
		let elbow_radius = if compact {
			COMPACT_ELBOW_R
		} else {
			RICH_ELBOW_R
		};
		Self {
			is_compact: compact,
			line_width,
			gutter_width,
			padding_left,
			padding_right,
			column_width,
			node_diameter,
			merge_node_diameter,
			avatar_diameter,
			elbow_radius,
		}
	}

	/// Left edge X of `lane` within the lanes content space (no baked left
	/// gutter when horizontal lane scrolling is absent).
	const fn column_left_x(&self, lane: u16) -> f32 {
		self.padding_left + (lane as f32) * self.column_width
	}

	/// Center X coordinate of `lane` within the lanes content space.
	const fn column_center_x(&self, lane: u16) -> f32 {
		self.column_left_x(lane) + self.column_width / 2.0
	}

	/// Total horizontal content width required to show `max_columns` lanes
	/// without clamping.
	const fn content_width(&self, max_columns: u16) -> f32 {
		let cols = if max_columns == 0 { 1 } else { max_columns };
		self.padding_left + (cols as f32) * self.column_width + self.padding_right
	}
}

/// Horizontal edge-gutter clamping and shadow state for a lanes viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GutterGeometry {
	/// Active graph density.
	density:            GraphDensity,
	/// Visible lanes column width (px).
	zone_width:         f32,
	/// Widest lane count in the graph (`>= 1`).
	max_columns:        u16,
	/// Horizontal scroll offset inside the lanes content (px).
	scroll_left:        f32,
	/// `0..=1` blend into single-column centering when `zone_width` is very
	/// narrow.
	single_col_factor:  f32,
	/// `0..=1.5` factor controlling how far the right gutter retracts as
	/// `zone_width` approaches the rightmost lane.
	right_slide_out:    f32,
	/// Width of the left edge gutter (px).
	left_gutter_width:  f32,
	/// Width of the right edge gutter (px).
	right_gutter_width: f32,
	/// Opacity of the left edge gutter drop shadow (theme-weighted).
	left_shadow_alpha:  f32,
	/// Opacity of the right edge gutter drop shadow (theme-weighted).
	right_shadow_alpha: f32,
}

/// Clamped viewport position and edge-fade alpha of a commit node.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ClampedNode {
	/// Node column left edge relative to the visible lanes viewport (px).
	left:    f32,
	/// Opacity fade in `[COMMIT_NODE_MIN_ALPHA, 1.0]`.
	opacity: f32,
}

impl ClampedNode {
	/// Node center X relative to the visible lanes viewport (px).
	const fn center_x(self, mode: GraphModeConstants) -> f32 {
		self.left + mode.column_width / 2.0
	}
}

impl GutterGeometry {
	/// Computes gutter widths, clamping factors and theme-weighted edge shadow
	/// opacities (`dark` uses full weight `1.0`, light theme uses `0.5`).
	fn compute(
		density: GraphDensity,
		zone_width: f32,
		max_columns: u16,
		scroll_left: f32,
		dark: bool,
	) -> Self {
		let mode = GraphModeConstants::for_density(density);
		let col_w = mode.column_width;
		let gutter_w = mode.gutter_width;
		let pad_r = mode.padding_right;
		let max_cols = max_columns.max(1);
		let overhang = (mode.node_diameter - col_w).max(0.0) * 0.5;
		let rightmost_edge = mode.column_left_x(max_cols - 1) + col_w + overhang;
		let left_overflow = scroll_left > 0.0;
		let right_overflow = max_cols > 1 && rightmost_edge > zone_width + scroll_left;
		let gutters = if left_overflow {
			2.0 * gutter_w + pad_r
		} else {
			mode.padding_left + gutter_w + pad_r
		};
		let single_col_factor = if !left_overflow && !right_overflow {
			0.0
		} else {
			(1.0 - (zone_width - gutters) / col_w).clamp(0.0, 1.0)
		};
		let right_slide_out = if right_overflow {
			(1.0 - (rightmost_edge - (zone_width + scroll_left)) / col_w).clamp(0.0, 1.0)
				+ single_col_factor / 2.0
		} else {
			1.0
		};
		let left_gutter_width = if left_overflow {
			gutter_w + (gutter_w / 2.0) * single_col_factor
		} else {
			0.0
		};
		let right_gutter_width = if right_overflow {
			((1.0 - right_slide_out) * gutter_w).max(0.0)
		} else {
			0.0
		};
		let opacity_factor = if dark { 1.0 } else { 0.5 };
		let shadow = |a: f32, b: f32| (0.4 * (1.0 - a.max(b))).max(0.0);
		let left_alpha = if left_overflow {
			opacity_factor * shadow(single_col_factor, (1.0 - scroll_left / col_w).clamp(0.0, 1.0))
		} else {
			0.0
		};
		let right_alpha = if right_overflow {
			opacity_factor * shadow(single_col_factor, right_slide_out)
		} else {
			0.0
		};
		Self {
			density,
			zone_width,
			max_columns: max_cols,
			scroll_left,
			single_col_factor,
			right_slide_out,
			left_gutter_width,
			right_gutter_width,
			left_shadow_alpha: left_alpha,
			right_shadow_alpha: right_alpha,
		}
	}

	/// Whether lanes overflow past the left edge due to horizontal scroll.
	const fn has_left_overflow(&self) -> bool {
		self.scroll_left > 0.0
	}

	/// Whether lanes overflow past the right edge of the lanes viewport.
	const fn has_right_overflow(&self) -> bool {
		if self.max_columns <= 1 {
			return false;
		}
		let mode = GraphModeConstants::for_density(self.density);
		let overhang = (mode.node_diameter - mode.column_width).max(0.0) * 0.5;
		self.abs_left(self.max_columns - 1) + mode.column_width + overhang
			> self.zone_width + self.scroll_left
	}

	/// Whether any edge gutter clips lanes in this viewport.
	const fn is_clipped(&self) -> bool {
		self.has_left_overflow() || self.has_right_overflow()
	}

	/// Unclamped content-space left X of `lane`.
	const fn abs_left(&self, lane: u16) -> f32 {
		GraphModeConstants::for_density(self.density).column_left_x(lane)
	}

	/// Minimum clamped node left X in content coordinates.
	const fn min_node_offset(&self) -> f32 {
		let mode = GraphModeConstants::for_density(self.density);
		if self.scroll_left <= 0.0 {
			mode.padding_left
		} else {
			(1.0 - self.single_col_factor) * (self.scroll_left + mode.padding_left)
				+ self.single_col_factor * (self.scroll_left + mode.gutter_width)
		}
	}

	/// Maximum clamped node left X in content coordinates, bounded so right-
	/// clamped nodes and HEAD halos stay inside `zone_width`.
	const fn max_node_offset(&self) -> f32 {
		let mode = GraphModeConstants::for_density(self.density);
		let bound = self.zone_width + self.scroll_left - mode.column_width - mode.padding_right;
		let raw = (1.0 - self.single_col_factor)
			* (self.zone_width + self.scroll_left + (mode.padding_right - mode.gutter_width))
			+ self.single_col_factor * (self.scroll_left + mode.padding_left);
		if raw < bound { raw } else { bound }
	}

	/// Clamped content-space left X for a node in `lane`.
	fn node_offset(&self, lane: u16) -> f32 {
		let mut x = self.abs_left(lane);
		if self.has_left_overflow() {
			x = x.max(self.min_node_offset());
		}
		if self.has_right_overflow() {
			let min = self.min_node_offset();
			let max = self.max_node_offset();
			let hi = if min <= max { max } else { min };
			x = x.min(hi);
		}
		x
	}

	/// Edge-fade alpha in `[COMMIT_NODE_MIN_ALPHA, 1.0]` for a node in `lane`.
	fn node_opacity(&self, lane: u16) -> f32 {
		if !self.is_clipped() {
			return 1.0;
		}
		let mode = GraphModeConstants::for_density(self.density);
		let abs = self.abs_left(lane);
		let left_dist = if self.has_left_overflow() {
			abs - (self.scroll_left + mode.padding_left)
		} else {
			f32::INFINITY
		};
		let right_dist = if self.has_right_overflow() {
			let max_node_left =
				self.scroll_left + (self.zone_width - mode.column_width - mode.padding_right);
			max_node_left + mode.column_width
				- (abs + mode.gutter_width * (1.0 - self.right_slide_out).max(0.0))
		} else {
			f32::INFINITY
		};
		let factor = ((left_dist.min(right_dist) / (mode.gutter_width / 2.0))
			.max(self.single_col_factor))
		.clamp(0.0, 1.0);
		(COMMIT_NODE_MIN_ALPHA + (1.0 - COMMIT_NODE_MIN_ALPHA) * factor)
			.clamp(COMMIT_NODE_MIN_ALPHA, 1.0)
	}
}

/// Clamps a commit node in `lane` into the visible left/right edge gutters of
/// `gutter` and computes its viewport X coordinate and smooth edge alpha.
fn clamp_gutter_x(gutter: &GutterGeometry, lane: u16) -> ClampedNode {
	let clamped_abs = gutter.node_offset(lane);
	let left = clamped_abs - gutter.scroll_left;
	let opacity = gutter.node_opacity(lane);
	ClampedNode { left, opacity }
}

/// What one row's lane painter draws.
#[derive(Clone, Debug, Default, PartialEq)]
struct RowPaint {
	/// Lane segments from the layout (solid commit edges and dashed
	/// working-tree / conflict / stash edges).
	segments:  Vec<Segment>,
	/// The row's node.
	node:      Option<Node>,
	/// The row has ref chips (a connector runs to the node).
	refs:      bool,
	/// Widest lane count in the current snapshot (for edge-gutter clamping).
	max_lanes: u16,
}

/// A row's node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Node {
	/// Its lane.
	lane:  u16,
	/// Its color index.
	color: u8,
	/// How it draws.
	kind:  NodeKind,
	/// The checked-out commit (a halo in its lane's color).
	head:  bool,
	/// Unpushed (a hairline ring).
	local: bool,
}

/// How a node draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
	/// A filled dot.
	Dot,
	/// A hollow ring (merge commits).
	Merge,
	/// Under the author's avatar (a DOM disc).
	Avatar,
	/// A dashed hollow ring (working tree).
	Wip,
	/// A hollow `12px` `2px` dotted circle (merge conflict).
	Conflict,
	/// Under an inline stash square (a DOM `22px` dotted square).
	Stash,
	/// Secondary active worktree: clears the lane connector for the CSS
	/// animated dashed status ring (`.kg-wt-ring`).
	ActiveWip,
}

impl NodeKind {
	/// How far lines stop short of the node center for `mode`.
	const fn clearance(self, mode: GraphModeConstants) -> f32 {
		match self {
			Self::Dot => 0.0,
			Self::Merge => mode.merge_node_diameter / 2.0,
			Self::Avatar => mode.avatar_diameter / 2.0,
			Self::Wip | Self::ActiveWip => {
				if mode.is_compact {
					4.0
				} else {
					WIP_R
				}
			},
			Self::Conflict => CONFLICT_R,
			Self::Stash => (mode.node_diameter / 2.0 - mode.line_width).max(0.0),
		}
	}

	/// The node's outer radius as drawn (an avatar's includes its ring).
	const fn rim(self, mode: GraphModeConstants) -> f32 {
		match self {
			Self::Dot => {
				if mode.is_compact {
					mode.node_diameter / 2.0
				} else {
					DOT_R
				}
			},
			Self::Merge => mode.merge_node_diameter / 2.0,
			Self::Avatar => mode.node_diameter / 2.0,
			Self::Wip | Self::ActiveWip => {
				if mode.is_compact {
					4.0
				} else {
					WIP_R
				}
			},
			Self::Conflict => CONFLICT_R,
			Self::Stash => mode.node_diameter / 2.0,
		}
	}
}

/// Cache key for one row's precomputed lane path geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LaneCacheKey {
	/// Virtual row index (`item`).
	row_index:   usize,
	/// Lanes column width quantized to whole logical pixels.
	lanes_width: u32,
	/// Active graph density (`Rich` or `Compact`).
	density:     GraphDensity,
	/// Dark theme active.
	dark:        bool,
	/// Phone row shape active.
	phone:       bool,
}

/// Precomputed lane path geometry for one row in local logical pixels
/// (relative to the lanes cell's top-left corner, before zoom scaling).
#[derive(Clone, Debug, PartialEq)]
struct CachedRowGeometry {
	/// Density constants used to build this row.
	mode:     GraphModeConstants,
	/// Edge-gutter clamping and theme-weighted drop shadow state.
	gutter:   GutterGeometry,
	/// Clamped node descriptor and viewport X/opacity.
	node:     Option<(Node, ClampedNode)>,
	/// Precomputed lane polylines (straight first, then turning), colors and
	/// whether each edge renders dashed.
	segments: Vec<(Vec<Vec2>, Rgba, bool)>,
	/// Horizontal ref-line segment `(end_x, width, color)` inside the lanes
	/// cell.
	ref_line: Option<(f32, f32, Rgba)>,
}

/// Bounded 2-generation per-graph cache of [`CachedRowGeometry`], invalidated
/// on snapshot, resize, density and theme changes.
#[derive(Default)]
struct LaneCache {
	epoch:    u64,
	current:  HashMap<LaneCacheKey, Rc<CachedRowGeometry>>,
	previous: HashMap<LaneCacheKey, Rc<CachedRowGeometry>>,
}

impl LaneCache {
	/// Drops stale entries when the graph's layout/snapshot epoch advances.
	fn sync_epoch(&mut self, epoch: u64) {
		if self.epoch != epoch {
			self.epoch = epoch;
			self.clear();
		}
	}

	/// Clears all cached geometry immediately (on resize, density or theme
	/// switch).
	fn clear(&mut self) {
		self.current.clear();
		self.previous.clear();
	}

	#[cfg(test)]
	fn is_empty(&self) -> bool {
		self.current.is_empty() && self.previous.is_empty()
	}

	/// Returns cached geometry for `key` (promoting hits from `previous` into
	/// `current`) or builds and caches it; when `current` reaches half of
	/// [`LANE_CACHE_LIMIT`], rotates `current` into `previous` instead of
	/// suffering a full-cache clear cliff.
	fn get_or_build(
		&mut self,
		key: LaneCacheKey,
		build: impl FnOnce() -> CachedRowGeometry,
	) -> Rc<CachedRowGeometry> {
		if let Some(hit) = self.current.get(&key) {
			return Rc::clone(hit);
		}
		if let Some(hit) = self.previous.remove(&key) {
			if self.current.len() >= LANE_CACHE_LIMIT / 2 {
				std::mem::swap(&mut self.current, &mut self.previous);
				self.current.clear();
			}
			self.current.insert(key, Rc::clone(&hit));
			return hit;
		}
		if self.current.len() >= LANE_CACHE_LIMIT / 2 {
			std::mem::swap(&mut self.current, &mut self.previous);
			self.current.clear();
		}
		let built = Rc::new(build());
		self.current.insert(key, Rc::clone(&built));
		built
	}
}

/// Builds one row's local-px lane polylines, clamped node coordinates and
/// edge-gutter geometry for `(lanes_w, density, dark, phone)`.
fn build_row_geometry(
	paint: &RowPaint,
	row_h: f32,
	lanes_w: f32,
	density: GraphDensity,
	dark: bool,
	phone: bool,
) -> CachedRowGeometry {
	let mode = GraphModeConstants::for_density(density);
	let gutter = GutterGeometry::compute(density, lanes_w, paint.max_lanes.max(1), 0.0, dark);
	let at = |lane: u16, y: Y| Vec2::new(mode.column_center_x(lane), band_y(y, 0.0, row_h));
	let node = paint.node.map(|n| {
		let clamped = if phone {
			ClampedNode { left: gutter.abs_left(n.lane), opacity: 1.0 }
		} else {
			clamp_gutter_x(&gutter, n.lane)
		};
		(n, clamped)
	});
	// Trim segments around the unclamped lane center so a clamped off-screen
	// node floating in the gutter never punches a hole in unrelated lanes.
	let raw_center = paint.node.map(|n| at(n.lane, Y::Mid));
	let clearance = paint.node.map_or(0.0, |n| n.kind.clearance(mode));
	let mut segments = Vec::with_capacity(paint.segments.len());
	let straight = paint.segments.iter().filter(|s| s.from == s.to);
	let turning = paint.segments.iter().filter(|s| s.from != s.to);
	for seg in straight.chain(turning) {
		let (a, b) = (at(seg.from, seg.from_y), at(seg.to, seg.to_y));
		let mut points = if seg.from == seg.to {
			vec![a, b]
		} else if seg.to_y == Y::Mid {
			elbow(b, a, mode.elbow_radius)
		} else {
			elbow(a, b, mode.elbow_radius)
		};
		if let Some(c) = raw_center {
			trim(&mut points, c, clearance);
		}
		if points.len() >= 2 {
			segments.push((points, lane_color(seg.color, dark), seg.dashed));
		}
	}
	let ref_line = if paint.refs && !phone {
		node.and_then(|(n, c)| {
			let end = c.center_x(mode) - (n.kind.rim(mode) + 2.0);
			(end > 2.0).then(|| {
				let (width, alpha) = if n.head { (2.0, 1.0) } else { (1.0, 0.25) };
				(end, width, lane_color(n.color, dark).fade(alpha))
			})
		})
	} else {
		None
	};
	CachedRowGeometry { mode, gutter, node, segments, ref_line }
}

/// A row's lanes, sharing the graph's theme, density and row-geometry cache.
struct Lanes {
	item:     usize,
	paint:    RowPaint,
	dark:     Rc<Cell<bool>>,
	density:  Rc<Cell<GraphDensity>>,
	/// The phone's rows: no band, no connector to the chips.
	phone:    Rc<Cell<bool>>,
	/// Whether the row is selected (controls lane-tinted streak intensity).
	selected: Rc<Cell<bool>>,
	cache:    Rc<RefCell<LaneCache>>,
}

impl Painted for Lanes {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		paint_row(
			cx,
			self.item,
			&self.paint,
			self.dark.get(),
			self.density.get(),
			self.phone.get(),
			self.selected.get(),
			&self.cache,
		);
	}

	/// Bands overlap the neighboring rows by half a pixel.
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		None
	}
}

/// The 3-lane scrollbar minimap rail painted alongside the commit graph.
struct Minimap {
	state: Rc<RefCell<MinimapState>>,
}

impl Painted for Minimap {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let rect = cx.content.raw();
		let z = cx.style.zoom();
		if rect.w <= 1.0 || rect.h <= 1.0 || z <= 0.0 {
			return;
		}
		let st = self.state.borrow();
		if st.total_rows == 0 {
			return;
		}
		let scene = &mut *cx.scene;
		// Hide the minimap completely whenever the entire commit history fits
		// inside the viewport without scrolling — stretching a handful of rows
		// across empty viewport height draws disconnected bars in blank space.
		let local_w = rect.w / z;
		let local_h = rect.h / z;
		let rows_h = st.total_rows as f32 * st.row_height.max(ROW_H);
		let content_h = st.content_height.max(rows_h);
		let vp_h = if st.viewport_height > 0.0 {
			st.viewport_height
		} else {
			local_h
		};
		if content_h <= local_h.max(vp_h) + 0.5 {
			return;
		}
		scene.push_clip(gfx::Rect::new(rect.x, rect.y, rect.w, rect.h), gfx::Radii::ZERO);

		// Subtle viewport thumb behind the semantic markers, tracking the full
		// scrollable height (rows + footer).
		{
			let thumb_h =
				((vp_h / content_h) * rect.h).clamp((MINIMAP_THUMB_MIN_H * z).min(rect.h), rect.h);
			let max_scroll = (content_h - vp_h).max(1.0);
			let frac = (st.scroll_top / max_scroll).clamp(0.0, 1.0);
			let thumb_y = rect.y + frac * (rect.h - thumb_h);
			let base = if st.dark {
				Rgba::from(Rgb8::from_u32(0xff_ffff))
			} else {
				Rgba::from(Rgb8::from_u32(0x00_0000))
			};
			let alpha = match (st.dark, st.dragging) {
				(true, true) => 0.22,
				(true, false) => 0.12,
				(false, true) => 0.16,
				(false, false) => 0.09,
			};
			let thumb_rect = gfx::Rect::new(rect.x, thumb_y, rect.w, thumb_h);
			scene.fill(thumb_rect, gfx::Radii::all(2.0 * z), &gfx::Paint::Solid(base.fade(alpha)));
			let edge = gfx::Paint::Solid(base.fade(if st.dark { 0.24 } else { 0.18 }));
			scene.fill(gfx::Rect::new(rect.x, thumb_y, rect.w, z), gfx::Radii::ZERO, &edge);
			scene.fill(
				gfx::Rect::new(rect.x, (thumb_y + thumb_h - z).max(thumb_y), rect.w, z),
				gfx::Radii::ZERO,
				&edge,
			);
		}

		// All 9 semantic marker categories in MARKER_DRAW_ORDER, sized in local
		// CSS px and scaled by zoom into scene px. Markers of the same kind are
		// sorted by row; coalesce overlapping/adjacent vertical pixel spans so
		// large search result sets emit at most ~viewport_height fills.
		let rows_track_h = if content_h > 0.0 {
			local_h * (rows_h / content_h).min(1.0)
		} else {
			local_h
		};
		let radii = gfx::Radii::all(0.75 * z);
		let mut active: Option<(GraphMarkerType, f32, f32, f32, f32)> = None;
		let flush = |scene: &mut gfx::Scene, band: (GraphMarkerType, f32, f32, f32, f32)| {
			let (kind, x, y0, y1, w) = band;
			scene.fill(
				gfx::Rect::new(x, y0, w, (y1 - y0).max(0.0)),
				radii,
				&gfx::Paint::Solid(marker_color(kind, st.dark)),
			);
		};
		for m in &st.markers {
			let mr = marker_rect(m.kind, m.row, st.total_rows, rows_track_h, local_w);
			if mr.width <= 0.0 || mr.height <= 0.0 {
				continue;
			}
			let mw = mr.width * z;
			let mh = mr.height * z;
			let mx = rect.x + mr.x * z;
			let my = (rect.y + mr.y * z).clamp(rect.y, (rect.y + rect.h - mh).max(rect.y));
			let my1 = my + mh;
			match active {
				Some((cur_kind, cur_x, cur_y0, cur_y1, cur_w))
					if cur_kind == m.kind && my <= cur_y1 + 0.25 && my1 >= cur_y0 - 0.25 =>
				{
					active = Some((cur_kind, cur_x, cur_y0.min(my), cur_y1.max(my1), cur_w));
				},
				prev => {
					if let Some(band) = prev {
						flush(scene, band);
					}
					active = Some((m.kind, mx, my, my1, mw));
				},
			}
		}
		if let Some(band) = active {
			flush(scene, band);
		}

		scene.pop_clip();
	}
}

/// Theme-aware fill color for each [`GraphMarkerType`] on the minimap rail.
fn marker_color(kind: GraphMarkerType, dark: bool) -> Rgba {
	let rgb = match (kind, dark) {
		(GraphMarkerType::Stash, false) => Rgb8::from_u32(0xb8_45c4),
		(GraphMarkerType::Stash, true) => Rgb8::from_u32(0xef_8df7),
		(GraphMarkerType::Remote, false) => Rgb8::from_u32(0xd9_8a0b),
		(GraphMarkerType::Remote, true) => Rgb8::from_u32(0xf5_b13d),
		(GraphMarkerType::Local, false) => Rgb8::from_u32(0xe8_552d),
		(GraphMarkerType::Local, true) => Rgb8::from_u32(0xff_7a4d),
		(GraphMarkerType::Worktree, false) => Rgb8::from_u32(0x16_a3c4),
		(GraphMarkerType::Worktree, true) => Rgb8::from_u32(0x35_c7e6),
		(GraphMarkerType::SearchMatch, false) => Rgb8::from_u32(0xc4_9a00),
		(GraphMarkerType::SearchMatch, true) => Rgb8::from_u32(0xe8_d44d),
		(GraphMarkerType::Pinned, false) => Rgb8::from_u32(0xa8_6af4),
		(GraphMarkerType::Pinned, true) => Rgb8::from_u32(0xb9_8cff),
		(GraphMarkerType::CheckedOut, false) => Rgb8::from_u32(0x2f_ae74),
		(GraphMarkerType::CheckedOut, true) => Rgb8::from_u32(0x3e_cf8e),
		(GraphMarkerType::Head, false) => Rgb8::from_u32(0x1f_9d55),
		(GraphMarkerType::Head, true) => Rgb8::from_u32(0x4a_de80),
		(GraphMarkerType::Selected, false) => Rgb8::from_u32(0x3d_6fff),
		(GraphMarkerType::Selected, true) => Rgb8::from_u32(0x5b_8dff),
	};
	Rgba::from(rgb)
}

/// The y of height `y` in a row band `h` window px tall starting at `top`
/// (edges overlap the neighbors by half a pixel so bands join without
/// seams).
fn band_y(y: Y, top: f32, h: f32) -> f32 {
	match y {
		Y::Top => top - 0.5,
		Y::Mid => top + h / 2.0,
		Y::Bottom => top + h + 0.5,
	}
}

/// Points from `node`, a point at the node's height, to `lane`, a point on
/// another lane's vertical: a straight line when they share a lane or a
/// height, else an elbow: horizontal from `node`, then a quarter circle of
/// radius up to `r` into `lane`'s vertical.
fn elbow(node: Vec2, lane: Vec2, r: f32) -> Vec<Vec2> {
	let d = lane - node;
	if d.x.abs() < 0.01 || d.y.abs() < 0.01 {
		return vec![node, lane];
	}
	let r = r.min(d.x.abs()).min(d.y.abs());
	let (sx, sy) = (d.x.signum(), d.y.signum());
	// The corner's center: `r` short of the lane, `r` past the node's height.
	let c = Vec2::new(lane.x - sx * r, node.y + sy * r);
	let steps: u8 = 12;
	let mut points = Vec::with_capacity(usize::from(steps) + 3);
	points.push(node);
	points.extend((0..=steps).map(|i| {
		let a = std::f32::consts::FRAC_PI_2 * f32::from(i) / f32::from(steps);
		Vec2::new(c.x + sx * r * a.sin(), c.y - sy * r * a.cos())
	}));
	points.push(lane);
	// A corner as wide as the gap starts at `node` (or ends at `lane`).
	points.dedup_by(|a, b| (*a - *b).abs().max_element() < 1e-3);
	points
}

/// Shortens `points` at either end where they lie inside the disc of
/// radius `r` around `c` (lines stop at a hollow node's rim).
fn trim(points: &mut Vec<Vec2>, c: Vec2, r: f32) {
	if r <= 0.0 {
		return;
	}
	let dist = |p: Vec2| p.distance(c);
	let inside = |p: Vec2| dist(p) < r;
	let cut = |outer: Vec2, inner: Vec2| {
		let (d0, d1) = (dist(outer), dist(inner));
		let t = if (d0 - d1).abs() < f32::EPSILON {
			0.0
		} else {
			(d0 - r) / (d0 - d1)
		};
		outer + (inner - outer) * t
	};
	if points.last().is_some_and(|&p| inside(p)) {
		while points.len() >= 2 && inside(points[points.len() - 2]) {
			points.pop();
		}
		let n = points.len();
		if n < 2 {
			points.clear();
			return;
		}
		points[n - 1] = cut(points[n - 2], points[n - 1]);
	}
	if points.first().is_some_and(|&p| inside(p)) {
		while points.len() >= 2 && inside(points[1]) {
			points.remove(0);
		}
		if points.len() < 2 {
			points.clear();
			return;
		}
		points[0] = cut(points[1], points[0]);
	}
}

/// A filled disc.
fn disc(scene: &mut gfx::Scene, c: Vec2, r: f32, color: Rgba) {
	scene.fill(
		gfx::Rect::from_center_size(c, gfx::Size::new(2.0 * r, 2.0 * r)),
		gfx::Radii::all(r),
		&gfx::Paint::Solid(color),
	);
}

/// A solid circle outline of centerline radius `r` and thickness `width`,
/// rendered via [`gfx::Scene::ring`] without polyline allocations.
fn solid_ring(scene: &mut gfx::Scene, c: Vec2, r: f32, width: f32, color: Rgba) {
	let outer = r + width * 0.5;
	scene.ring(
		gfx::Rect::from_center_size(c, gfx::Size::new(2.0 * outer, 2.0 * outer)),
		gfx::Radii::all(outer),
		width,
		&gfx::Paint::Solid(color),
	);
}

/// A circle outline (`dash` for dashed) of radius `r` (stroke centered on
/// it).
fn circle(
	scene: &mut gfx::Scene,
	c: Vec2,
	r: f32,
	width: f32,
	color: Rgba,
	dash: Option<gfx::Dash>,
) {
	let n: u8 = 48;
	let points: Vec<gfx::Vec2> = (0..=n)
		.map(|i| {
			let a = std::f32::consts::TAU * f32::from(i) / f32::from(n) - std::f32::consts::FRAC_PI_2;
			c + gfx::Vec2::new(r * a.cos(), r * a.sin())
		})
		.collect();
	scene.stroke(&points, width, &gfx::Paint::Solid(color), dash, true);
}

/// Translucent lane-tinted streak alpha in the lanes column (matches
/// `.kg-streak` in `git-graph.css`).
const fn streak_alpha(selected: bool, dark: bool) -> f32 {
	match (selected, dark) {
		(true, true) => 0.18,
		(true, false) => 0.14,
		(false, true) => 0.08,
		(false, false) => 0.06,
	}
}

/// Paints one row band of lanes using cached per-row geometry. The geometry
/// constants are px at the graph's zoom (`--tn-zoom`), the scene is in window
/// px: every cached point and width is scaled by the cell's zoom.
fn paint_row(
	cx: &mut PaintCx<'_>,
	item: usize,
	paint: &RowPaint,
	dark: bool,
	density: GraphDensity,
	phone: bool,
	selected: bool,
	cache: &RefCell<LaneCache>,
) {
	let rect = cx.content.raw();
	let z = cx.style.zoom();
	let (x0, top) = (rect.x, rect.y);
	let h = rect.h;
	let local_w = (rect.w / z).max(1.0);
	let local_h = (rect.h / z).max(1.0);
	let density = if phone { GraphDensity::Rich } else { density };
	let key =
		LaneCacheKey { row_index: item, lanes_width: local_w.round() as u32, density, dark, phone };
	let geom = cache
		.borrow_mut()
		.get_or_build(key, || build_row_geometry(paint, local_h, local_w, density, dark, phone));
	let scene = &mut *cx.scene;
	scene.push_clip(gfx::Rect::new(rect.x, rect.y - 1.0, rect.w, rect.h + 2.0), gfx::Radii::ZERO);

	let right_gutter = (!phone
		&& geom.gutter.is_clipped()
		&& geom.gutter.right_shadow_alpha > 0.0
		&& geom.gutter.right_gutter_width > 0.0)
		.then(|| {
			let rw = (geom.gutter.right_gutter_width * z).min(rect.w * 0.5);
			(x0 + rect.w - rw, rw)
		});

	// Subtle lane-tinted row streak extending rightward from the commit node
	// to the message cell (desktop commit rows only). When a right edge gutter
	// is drawn, stop at `gx` so the pre-veil and post-veil regions stay
	// disjoint and never double-alpha.
	if !phone
		&& let Some((n, clamped)) = geom.node
		&& !matches!(n.kind, NodeKind::Wip | NodeKind::Conflict)
	{
		let sx = x0 + clamped.center_x(geom.mode) * z;
		let end = right_gutter.map_or(rect.x + rect.w, |(gx, _)| gx);
		let sw = (end - sx).max(0.0);
		if sw > 0.0 {
			let inset = BAND_INSET * z;
			let color = lane_color(n.color, dark).fade(streak_alpha(selected, dark));
			scene.fill(
				gfx::Rect::new(sx, top + inset, sw, (h - 2.0 * inset).max(0.0)),
				gfx::Radii::ZERO,
				&gfx::Paint::Solid(color),
			);
		}
	}
	// Horizontal ref-line continuation from `.kg-refs` to the commit node.
	if let Some((end, width, color)) = geom.ref_line {
		let mid_y = top + h / 2.0;
		scene.stroke(
			&[gfx::Vec2::new(x0, mid_y), gfx::Vec2::new(x0 + end * z, mid_y)],
			width * z,
			&gfx::Paint::Solid(color),
			None,
			false,
		);
	}

	// Cached lane edges (straight lanes first, then elbows over them; solid
	// commit edges and dashed working-tree / conflict / stash connectors).
	let line_w = geom.mode.line_width * z;
	let dash_w = (if geom.mode.is_compact { 1.0 } else { 1.5 }) * z;
	let pattern = DASH.map(|d| d * z);
	let period = pattern[0] + pattern[1];
	let mut scaled = Vec::new();
	for (pts, color, dashed) in &geom.segments {
		scaled.clear();
		scaled.extend(
			pts.iter()
				.map(|p| gfx::Vec2::new(x0 + p.x * z, top + p.y * z)),
		);
		if *dashed {
			let dash = gfx::Dash {
				pattern: pattern.to_vec(),
				offset:  (scaled[0].y - top).rem_euclid(period),
			};
			scene.stroke(&scaled, dash_w, &gfx::Paint::Solid(color.fade(0.8)), Some(dash), true);
		} else {
			scene.stroke(&scaled, line_w, &gfx::Paint::Solid(*color), None, true);
		}
	}

	// Translucent left/right edge gutters with theme-weighted edge shadow when
	// the lanes column is narrower than the graph's lane content width.
	if !phone && geom.gutter.is_clipped() {
		let veil = if dark {
			Rgba::BLACK.with_alpha(0.32)
		} else {
			Rgba::WHITE.with_alpha(0.55)
		};
		let shadow_w = 10.0 * z;
		if geom.gutter.left_shadow_alpha > 0.0 && geom.gutter.left_gutter_width > 0.0 {
			let lw = (geom.gutter.left_gutter_width * z).min(rect.w * 0.5);
			scene.fill(gfx::Rect::new(x0, top, lw, h), gfx::Radii::ZERO, &gfx::Paint::Solid(veil));
			let grad = gfx::Gradient::new(
				gfx::GradientGeometry::Linear {
					start: gfx::Vec2::ZERO,
					end:   gfx::Vec2::new(shadow_w, 0.0),
				},
				[
					gfx::Stop {
						offset: 0.0,
						color:  Rgba::BLACK.with_alpha(geom.gutter.left_shadow_alpha),
					},
					gfx::Stop { offset: 1.0, color: Rgba::TRANSPARENT },
				],
			);
			scene.fill(
				gfx::Rect::new(x0 + lw, top, shadow_w, h),
				gfx::Radii::ZERO,
				&gfx::Paint::Gradient(grad),
			);
		}
		if let Some((gx, rw)) = right_gutter {
			let grad = gfx::Gradient::new(
				gfx::GradientGeometry::Linear {
					start: gfx::Vec2::ZERO,
					end:   gfx::Vec2::new(shadow_w, 0.0),
				},
				[gfx::Stop { offset: 0.0, color: Rgba::TRANSPARENT }, gfx::Stop {
					offset: 1.0,
					color:  Rgba::BLACK.with_alpha(geom.gutter.right_shadow_alpha),
				}],
			);
			scene.fill(
				gfx::Rect::new(gx - shadow_w, top, shadow_w, h),
				gfx::Radii::ZERO,
				&gfx::Paint::Gradient(grad),
			);
			scene.fill(gfx::Rect::new(gx, top, rw, h), gfx::Radii::ZERO, &gfx::Paint::Solid(veil));
			if let Some((n, clamped)) = geom.node
				&& !matches!(n.kind, NodeKind::Wip | NodeKind::Conflict)
			{
				let sx = x0 + clamped.center_x(geom.mode) * z;
				let rx = gx.max(sx);
				let streak_w = (rect.x + rect.w - rx).max(0.0);
				if streak_w > 0.0 {
					let inset = BAND_INSET * z;
					let color = lane_color(n.color, dark).fade(streak_alpha(selected, dark));
					scene.fill(
						gfx::Rect::new(rx, top + inset, streak_w, (h - 2.0 * inset).max(0.0)),
						gfx::Radii::ZERO,
						&gfx::Paint::Solid(color),
					);
				}
			}
		}
	}

	// The commit node (drawn above any edge gutter, faded smoothly when
	// clamped).
	if let Some((n, clamped)) = geom.node {
		let c = gfx::Vec2::new(x0 + clamped.center_x(geom.mode) * z, top + h / 2.0);
		let color = lane_color(n.color, dark).fade(clamped.opacity);
		let rim = n.kind.rim(geom.mode);
		if n.head {
			let r = (rim + 2.5) * z;
			disc(scene, c, r, color.fade(if dark { 0.26 } else { 0.16 }));
		}
		match n.kind {
			NodeKind::Dot => {
				let r = if geom.mode.is_compact {
					(geom.mode.node_diameter / 2.0 - 0.5) * z
				} else {
					DOT_R * z
				};
				disc(scene, c, r, color);
			},
			NodeKind::Merge => {
				let r = (geom.mode.merge_node_diameter / 2.0) * z;
				scene.ring(
					gfx::Rect::from_center_size(c, gfx::Size::new(2.0 * r, 2.0 * r)),
					gfx::Radii::all(r),
					geom.mode.line_width * z,
					&gfx::Paint::Solid(color),
				);
			},
			NodeKind::Avatar | NodeKind::Stash | NodeKind::ActiveWip => {},
			NodeKind::Wip => {
				let stroke_w = if geom.mode.is_compact { 1.0 } else { 1.5 };
				let dash = gfx::Dash { pattern: vec![2.4 * z, 1.9 * z], offset: 0.0 };
				circle(scene, c, (rim - stroke_w / 2.0) * z, stroke_w * z, color, Some(dash));
			},
			NodeKind::Conflict => {
				let dash = gfx::Dash { pattern: vec![2.0 * z, 2.0 * z], offset: 0.0 };
				circle(scene, c, (CONFLICT_R - 1.0) * z, 2.0 * z, color, Some(dash));
			},
		}
		if n.head && n.kind != NodeKind::Avatar {
			solid_ring(scene, c, (rim + 2.5) * z, z, color.fade(0.55));
		}
		// Not pushed yet: a solid hairline ring offset 2px (a dashed one
		// aliases at this size).
		if n.local && !n.head {
			solid_ring(scene, c, (rim + 2.0) * z, z, color.fade(0.45));
		}
	}
	scene.pop_clip();
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A branch label.
	fn label(kind: RefKind, name: &str, local: bool, remotes: &[&str], head: bool) -> RefLabel {
		RefLabel {
			kind,
			name: name.into(),
			local,
			remotes: remotes.iter().map(|r| (*r).to_owned()).collect(),
			head,
			checkout: false,
		}
	}

	#[test]
	fn reveal_leaves_visible_rows_alone() {
		assert_eq!(scroll_to_row(280.0, ROW_H, 0.0, 560.0), None);
		assert_eq!(scroll_to_row(0.0, ROW_H, 0.0, 560.0), None);
	}

	#[test]
	fn reveal_slides_near_rows_and_centers_far_ones() {
		// Just below the view: slides so the row sits a row above the edge.
		let t = scroll_to_row(560.0, ROW_H, 0.0, 560.0).unwrap();
		assert_eq!(t.alignment, ScrollAlignment::Auto);
		assert!((t.top - (560.0 + 2.0 * ROW_H - 560.0)).abs() < 0.01);
		// Just above: one row of context above it.
		let t = scroll_to_row(1000.0, ROW_H, 1010.0, 560.0).unwrap();
		assert_eq!(t.alignment, ScrollAlignment::Auto);
		assert!((t.top - (1000.0 - ROW_H)).abs() < 0.01);
		// Far away: centered, instantly.
		let t = scroll_to_row(28_000.0, ROW_H, 0.0, 560.0).unwrap();
		assert_eq!(t.alignment, ScrollAlignment::Center);
		assert!((t.top - (28_000.0 + ROW_H / 2.0 - 280.0)).abs() < 0.01);
		// Never above the top.
		assert_eq!(
			scroll_to_row(0.0, ROW_H, 5000.0, 560.0),
			Some(ScrollTarget { top: 0.0, alignment: ScrollAlignment::Center })
		);
	}

	#[test]
	fn marker_rect_covers_all_nine_types_and_shapes() {
		assert_eq!(MARKER_DRAW_ORDER.len(), 9);
		let rail_w = 12.0; // 4.0px per lane (3 × 4px)
		let vp_h = 560.0;
		let total_rows = 200;
		let row_idx = 100;
		let expected_mid = ((row_idx as f32 + 0.5) / total_rows as f32) * vp_h;

		let expected: [(GraphMarkerType, f32, f32, f32, f32); 9] = [
			// (marker, expected x, expected w, min_h, max_h)
			(GraphMarkerType::Stash, 0.0, 4.0, 5.0, 20.0),
			(GraphMarkerType::Remote, 8.0, 4.0, 5.0, 20.0),
			(GraphMarkerType::Local, 0.0, 4.0, 5.0, 20.0),
			(GraphMarkerType::Worktree, 8.0, 4.0, 5.0, 20.0),
			(GraphMarkerType::SearchMatch, 4.0, 4.0, 1.0, 2.0),
			(GraphMarkerType::Pinned, 4.0, 8.0, 5.0, 20.0),
			(GraphMarkerType::CheckedOut, 0.0, 8.0, 5.0, 20.0),
			(GraphMarkerType::Head, 0.0, 8.0, 5.0, 20.0),
			(GraphMarkerType::Selected, 0.0, 12.0, 2.0, 4.0),
		];

		for (kind, exp_x, exp_w, min_h, max_h) in expected {
			let r = marker_rect(kind, row_idx, total_rows, vp_h, rail_w);
			assert!((r.x - exp_x).abs() < 1e-4, "{kind:?} x: {}", r.x);
			assert!((r.width - exp_w).abs() < 1e-4, "{kind:?} w: {}", r.width);
			assert!(
				r.height >= min_h && r.height <= max_h,
				"{kind:?} h: {} not in {min_h}..={max_h}",
				r.height
			);
			// Exact row-midpoint centering without double-subtracting 0.5 * h.
			assert!(
				((r.y + r.height * 0.5) - expected_mid).abs() < 1e-4,
				"{kind:?} center {} != {expected_mid}",
				r.y + r.height * 0.5
			);
		}

		// Tiny repo clamps to shape max_height and centers exactly on row 0
		// midpoint.
		let tall_block = marker_rect(GraphMarkerType::Head, 0, 2, 600.0, rail_w);
		assert!((tall_block.height - 20.0).abs() < 1e-4);
		assert!(((tall_block.y + tall_block.height * 0.5) - 150.0).abs() < 1e-4);
		let tall_full = marker_rect(GraphMarkerType::Selected, 0, 2, 600.0, rail_w);
		assert!((tall_full.height - 4.0).abs() < 1e-4);
		assert!(((tall_full.y + tall_full.height * 0.5) - 150.0).abs() < 1e-4);
		let tall_thin = marker_rect(GraphMarkerType::SearchMatch, 0, 2, 600.0, rail_w);
		assert!((tall_thin.height - 2.0).abs() < 1e-4);
		assert!(((tall_thin.y + tall_thin.height * 0.5) - 150.0).abs() < 1e-4);

		// Huge repo clamps to shape min_height and clamps extreme edges inside
		// [0, vp_h].
		let tiny_block = marker_rect(GraphMarkerType::Local, 500, 10_000, 400.0, rail_w);
		assert!((tiny_block.height - 5.0).abs() < 1e-4);
		let tiny_full = marker_rect(GraphMarkerType::Selected, 500, 10_000, 400.0, rail_w);
		assert!((tiny_full.height - 2.0).abs() < 1e-4);
		let tiny_thin = marker_rect(GraphMarkerType::SearchMatch, 500, 10_000, 400.0, rail_w);
		assert!((tiny_thin.height - 1.0).abs() < 1e-4);

		let top_edge = marker_rect(GraphMarkerType::Head, 0, 10_000, 400.0, rail_w);
		assert!((top_edge.y - 0.0).abs() < 1e-4);
		let bottom_edge = marker_rect(GraphMarkerType::Head, 9_999, 10_000, 400.0, rail_w);
		assert!(((bottom_edge.y + bottom_edge.height) - 400.0).abs() < 1e-4);

		// Degenerate dimensions yield an empty rect.
		assert_eq!(marker_rect(GraphMarkerType::Head, 0, 0, vp_h, rail_w), MarkerRect {
			x:      0.0,
			y:      0.0,
			width:  0.0,
			height: 0.0,
		});
		assert_eq!(marker_rect(GraphMarkerType::Head, 0, 10, 0.0, rail_w).width, 0.0);
		assert_eq!(marker_rect(GraphMarkerType::Head, 0, 10, vp_h, 0.0).height, 0.0);
	}

	#[test]
	fn minimap_pointer_mapping_clamps_to_valid_rows_and_scroll() {
		assert_eq!(minimap_row_from_y(-10.0, 100, 500.0), 0);
		assert_eq!(minimap_row_from_y(250.0, 100, 500.0), 50);
		assert_eq!(minimap_row_from_y(600.0, 100, 500.0), 99);
		assert_eq!(minimap_row_from_y(50.0, 0, 500.0), 0);

		assert!((minimap_scroll_top(0.0, 500.0, 2400.0, 500.0) - 0.0).abs() < 1e-4);
		assert!((minimap_scroll_top(250.0, 500.0, 2400.0, 500.0) - 950.0).abs() < 1e-4);
		assert!((minimap_scroll_top(500.0, 500.0, 2400.0, 500.0) - 1900.0).abs() < 1e-4);
		// Includes footer height when reaching bottom of scrollable content.
		assert!(
			(minimap_scroll_top(500.0, 500.0, 2400.0 + FOOT_H, 500.0) - (1900.0 + FOOT_H)).abs()
				< 1e-4
		);
		// Non-overflowing list stays at 0.
		assert!((minimap_scroll_top(200.0, 500.0, 300.0, 500.0) - 0.0).abs() < 1e-4);
	}

	#[test]
	fn horizontal_lane_scroll_centers_only_overflowing_lanes() {
		// No horizontal overflow.
		assert_eq!(horizontal_lane_scroll(120.0, 0.0, 320.0, 240.0, 18.0), None);
		// Lane already comfortably inside viewport.
		assert_eq!(horizontal_lane_scroll(120.0, 0.0, 320.0, 600.0, 18.0), None);
		// Off-screen right -> centers lane horizontally (400 - 160 = 240 <
		// max_scroll 280).
		let right = horizontal_lane_scroll(400.0, 0.0, 320.0, 600.0, 18.0).unwrap();
		assert!((right - (400.0 - 160.0)).abs() < 1e-4);
		// Far right -> clamped to max_scroll (280).
		let clamped = horizontal_lane_scroll(580.0, 0.0, 320.0, 600.0, 18.0).unwrap();
		assert!((clamped - 280.0).abs() < 1e-4);
		// Off-screen left -> centers / clamps to 0.
		let left = horizontal_lane_scroll(20.0, 200.0, 320.0, 600.0, 18.0).unwrap();
		assert!((left - 0.0).abs() < 1e-4);
	}

	#[test]
	fn lazy_load_triggers_within_1400px_of_bottom() {
		let content = 5000.0;
		let vp = 600.0;
		// 5000 - 1400 = 3600; bottom edge = scroll_top + 600.
		assert!(!should_lazy_load(2999.0, vp, content, true, false));
		assert!(should_lazy_load(3000.0, vp, content, true, false));
		assert!(!should_lazy_load(4400.0, vp, content, false, false));
		assert!(!should_lazy_load(4400.0, vp, content, true, true));
	}

	#[test]
	fn chips_fit_or_collapse_into_more() {
		assert_eq!(fit_chips(&[], 0, 100.0, 4.0, 30.0), 0);
		assert_eq!(fit_chips(&[40.0, 40.0], 2, 84.0, 4.0, 30.0), 2);
		// 40 + 4 + 40 + 4 + 30 > 100: one chip and +1.
		assert_eq!(fit_chips(&[40.0, 40.0, 40.0], 3, 100.0, 4.0, 30.0), 1);
		assert_eq!(fit_chips(&[30.0, 30.0, 30.0, 30.0], 4, 110.0, 4.0, 30.0), 2);
		// A single chip wider than the column still shows (ellipsized).
		assert_eq!(fit_chips(&[400.0], 1, 100.0, 4.0, 30.0), 1);
		assert_eq!(fit_chips(&[400.0, 20.0], 2, 100.0, 4.0, 30.0), 1);
		// Unmeasured chips remain: the measured ones that would all fit
		// leave room for the +N chip.
		assert_eq!(fit_chips(&[40.0, 40.0], 3, 84.0, 4.0, 30.0), 1);
	}

	#[test]
	fn a_row_measures_only_the_chips_that_can_show() {
		for avail in [0.0, 29.0, 30.0, 333.0, 1200.0] {
			let scan = chip_scan(avail);
			let narrowest = vec![CHIP_MIN_W; scan];
			// Far more refs than measured: the measured ones never all show.
			let shown = fit_chips(&narrowest, 60_000, avail, CHIP_GAP, MORE_W);
			assert!(shown < scan || scan == 1, "{avail}: {shown} of {scan}");
			let all = vec![CHIP_MIN_W; 60_000];
			assert_eq!(shown, fit_chips(&all, 60_000, avail, CHIP_GAP, MORE_W), "{avail}");
		}
	}

	#[test]
	fn more_title_names_a_few_and_counts_the_rest() {
		let chip =
			|i: usize| Chip::of(&label(RefKind::Tag, &format!("v{i}"), false, &[], false), None);
		let few: Vec<Chip> = (0..MORE_TITLE_NAMES).map(chip).collect();
		assert_eq!(
			more_title(&few, MORE_TITLE_NAMES),
			few.iter().map(Chip::target).collect::<Vec<_>>().join(", ")
		);
		let title = more_title(&few, 60_000);
		assert!(title.starts_with("v0, v1, "), "{title}");
		assert!(title.contains(&(60_000 - MORE_TITLE_NAMES).to_string()), "{title}");
		assert!(!title.contains(&format!("v{MORE_TITLE_NAMES}")), "{title}");
	}

	#[test]
	fn chips_put_head_first_then_pinned_branches_remotes_tags_worktrees() {
		let refs = [
			RefLabel { checkout: true, ..label(RefKind::Worktree, "agent", false, &[], false) },
			label(RefKind::Tag, "v1", false, &[], false),
			label(RefKind::Worktree, "wt", false, &[], false),
			label(RefKind::Branch, "feature", false, &["origin"], false),
			label(RefKind::Branch, "dev", true, &[], false),
			label(RefKind::Branch, "main", true, &["origin"], true),
		];
		let order: Vec<(ChipKind, &str)> = ref_label::ordered_groups(&refs, None, usize::MAX)
			.into_iter()
			.map(|r| (ChipKind::of_label(r), r.name.as_str()))
			.collect();
		assert_eq!(order, [
			(ChipKind::Local, "main"),
			(ChipKind::Checkout, "agent"),
			(ChipKind::Worktree, "wt"),
			(ChipKind::Local, "dev"),
			(ChipKind::Remote, "feature"),
			(ChipKind::Tag, "v1"),
		]);

		let pinned = Some("refs/remotes/origin/feature");
		let pinned_order: Vec<(ChipKind, &str)> =
			ref_label::ordered_groups(&refs, pinned, usize::MAX)
				.into_iter()
				.map(|r| (ChipKind::of_label(r), r.name.as_str()))
				.collect();
		assert_eq!(pinned_order[0], (ChipKind::Local, "main"));
		assert_eq!(pinned_order[1], (ChipKind::Remote, "feature"));
		let pinned_chip = Chip::of(&refs[3], pinned);
		assert!(pinned_chip.pinned);
		assert_eq!(pinned_chip.icon(), Icon::Pin);
	}

	#[test]
	fn inline_work_dir_summary_preserves_strict_order_and_omits_zeros() {
		assert_eq!(
			inline_summary_items(DiffCounts { modified: 3, added: 1, deleted: 4, renamed: 2 }),
			vec![
				(DiffSummaryKind::Modified, 3),
				(DiffSummaryKind::Added, 1),
				(DiffSummaryKind::Deleted, 4),
				(DiffSummaryKind::Renamed, 2),
			]
		);
		assert_eq!(
			inline_summary_items(DiffCounts { modified: 0, added: 5, deleted: 0, renamed: 1 }),
			vec![(DiffSummaryKind::Added, 5), (DiffSummaryKind::Renamed, 1)]
		);
		assert!(inline_summary_items(DiffCounts::default()).is_empty());
	}

	#[test]
	fn create_ref_helpers_strip_whitespace_and_dock_floating_edges() {
		assert_eq!(format_ref_shorthand("  feat/my branch\t1 "), "feat/mybranch1");
		assert_eq!(resolve_floating_edge(2, 5, 20), Some(FloatEdge::Top));
		assert_eq!(resolve_floating_edge(25, 5, 20), Some(FloatEdge::Bottom));
		assert_eq!(resolve_floating_edge(10, 5, 20), None);
		assert_eq!(resolve_floating_edge(5, 5, 5), None);
	}

	#[test]
	fn ghost_refs_propagate_down_to_refless_ancestors() {
		let make = |id: &str, parents: &[&str], refs: Vec<RefLabel>| Commit {
			id: id.to_owned(),
			subject: String::new(),
			summary: String::new(),
			author: String::new(),
			email: String::new(),
			time: 0,
			parents: parents.iter().map(|p| (*p).to_owned()).collect(),
			refs,
			local: false,
			signature: None,
			co_authors: Vec::new(),
		};
		let commits = vec![
			make("c3", &["c2"], vec![label(RefKind::Branch, "main", true, &[], true)]),
			make("c2", &["c1"], Vec::new()),
			make("c1", &[], Vec::new()),
		];
		let index: HashMap<String, usize> = commits
			.iter()
			.enumerate()
			.map(|(i, c)| (c.id.clone(), i))
			.collect();
		let ghosts = compute_ghost_sources(&commits, &index);
		assert_eq!(ghosts[0], None);
		assert_eq!(ghost_ref(&commits, &ghosts, 0, None), None);
		assert_eq!(ghost_ref(&commits, &ghosts, 1, None).map(|r| r.name.as_str()), Some("main"));
		assert_eq!(ghost_ref(&commits, &ghosts, 2, None).map(|r| r.name.as_str()), Some("main"));
	}

	#[test]
	fn wip_input_width_and_narrow_chip_width_respect_bounds() {
		assert!((wip_input_width("") - WIP_INPUT_MIN_W).abs() < 0.01);
		assert!(wip_input_width("a very long commit summary message here") > WIP_INPUT_MIN_W);
		let chip =
			Chip::of(&label(RefKind::Branch, "feature/long-branch-name", true, &[], false), None);
		assert!((chip.width_in(true) - CHIP_NARROW_W).abs() < 0.01);
		assert!(chip.width_in(false) > CHIP_NARROW_W);
	}

	#[test]
	fn remote_only_chips_target_the_remote_branch() {
		let chip =
			Chip::of(&label(RefKind::Branch, "feature", false, &["upstream", "origin"], false), None);
		assert_eq!(chip.target(), "upstream/feature");
		let local = Chip::of(&label(RefKind::Branch, "feature", true, &["origin"], false), None);
		assert_eq!(local.target(), "feature");
	}

	#[test]
	fn elbows_run_level_from_the_node_and_turn_into_the_lane() {
		// Down and right: level out of the node, a 6 px corner, down the lane.
		let points = elbow(Vec2::new(0.0, 0.0), Vec2::new(40.0, 12.0), 6.0);
		assert_eq!(points.first(), Some(&Vec2::new(0.0, 0.0)));
		assert_eq!(points.last(), Some(&Vec2::new(40.0, 12.0)));
		assert!((points[1].x - 34.0).abs() < 1e-3 && points[1].y.abs() < 1e-3, "{points:?}");
		let turn = points[points.len() - 2];
		assert!((turn.x - 40.0).abs() < 1e-3 && (turn.y - 6.0).abs() < 1e-3, "{points:?}");
		// The corner is a quarter circle around (34, 6), and the line never
		// doubles back.
		for p in &points[1..points.len() - 1] {
			assert!(((p.x - 34.0).hypot(p.y - 6.0) - 6.0).abs() < 1e-3, "{p:?}");
		}
		assert!(
			points
				.array_windows()
				.all(|[a, b]| b.x >= a.x && b.y >= a.y)
		);
		// Right and up (a lane from the right ending in the node).
		let points = elbow(Vec2::new(0.0, 0.0), Vec2::new(18.0, -12.0), 6.0);
		assert!((points[1].x - 12.0).abs() < 1e-3, "{points:?}");
		assert!(
			points
				.array_windows()
				.all(|[a, b]| b.x >= a.x && b.y <= a.y)
		);
		// The corner shrinks to the room there is, with no repeated points.
		let tight = elbow(Vec2::new(0.0, 0.0), Vec2::new(4.0, 12.0), 6.0);
		assert_eq!(tight.first(), Some(&Vec2::new(0.0, 0.0)));
		assert!(tight.array_windows().all(|[a, b]| a != b), "{tight:?}");
		// One lane: a straight line.
		assert_eq!(elbow(Vec2::new(10.0, 0.0), Vec2::new(10.0, 14.0), 6.0), vec![
			Vec2::new(10.0, 0.0),
			Vec2::new(10.0, 14.0)
		]);
	}

	#[test]
	fn trim_stops_lines_at_the_rim() {
		let mut line = vec![Vec2::new(0.0, -14.0), Vec2::new(0.0, 0.0)];
		trim(&mut line, Vec2::new(0.0, 0.0), 4.0);
		assert_eq!(line.len(), 2);
		assert!((line[1].y + 4.0).abs() < 0.01, "{line:?}");
		let mut out = vec![Vec2::new(0.0, 0.0), Vec2::new(0.0, 14.0)];
		trim(&mut out, Vec2::new(0.0, 0.0), 4.0);
		assert!((out[0].y - 4.0).abs() < 0.01, "{out:?}");
		let mut turned = elbow(Vec2::new(0.0, 0.0), Vec2::new(40.0, -14.0), 6.0);
		trim(&mut turned, Vec2::new(0.0, 0.0), 10.0);
		let start = turned[0];
		assert!((start.x - 10.0).abs() < 0.01 && start.y.abs() < 0.01, "{start:?}");
		// Lines away from the node are untouched; a line inside vanishes.
		let mut away = vec![Vec2::new(20.0, -14.0), Vec2::new(20.0, 14.0)];
		trim(&mut away, Vec2::new(0.0, 0.0), 4.0);
		assert_eq!(away, vec![Vec2::new(20.0, -14.0), Vec2::new(20.0, 14.0)]);
		let mut inside = vec![Vec2::new(0.0, -1.0), Vec2::new(0.0, 1.0)];
		trim(&mut inside, Vec2::new(0.0, 0.0), 4.0);
		assert!(inside.is_empty());
	}

	#[test]
	fn build_model_maps_commits_around_wips_and_inline_stashes() {
		let commit = |id: &str, parents: &[&str]| stencil_git::model::Commit {
			id:         id.into(),
			subject:    String::new(),
			summary:    String::new(),
			author:     "a".into(),
			email:      "a@x".into(),
			time:       0,
			parents:    parents.iter().map(|&p| p.into()).collect(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		};
		let snap = Rc::new(Snapshot {
			head: stencil_git::model::Head::Branch { name: "main".into(), oid: Some("c2".into()) },
			commits: vec![commit("c2", &["c1"]), commit("c1", &[])],
			stashes: vec![Stash {
				index:   0,
				message: "WIP on main: stash".into(),
				target:  "s0".into(),
				base:    "c1".into(),
				time:    10,
			}],
			working: stencil_git::model::Working {
				files: vec![stencil_git::model::WorkingFile {
					path:           "a.txt".into(),
					old_path:       None,
					staged:         Some(stencil_git::model::Change::Modified),
					unstaged:       None,
					staged_stat:    None,
					unstaged_stat:  None,
					conflict:       None,
					staged_stamp:   0,
					unstaged_stamp: 0,
				}],
			},
			..Snapshot::default()
		});
		let model = build_model(
			&snap,
			1,
			None,
			None,
			FilterKey::default(),
			WorkingSig::of(&snap),
			String::new(),
			true,
			wips(&snap, ""),
			None,
		);
		assert_eq!(*model.items, [
			GraphItem::Wip(0),
			GraphItem::Commit(0),
			GraphItem::Stash(0),
			GraphItem::Commit(1),
		]);
		assert_eq!(model.commit_item, [Some(1), Some(3)]);
		// WIP and stash outgoing edges are dashed; commit edges are solid.
		assert!(model.layout.rows[0].segments.iter().all(|s| s.dashed));
		assert!(model.layout.rows[2].segments.iter().any(|s| s.dashed));
	}

	#[test]
	fn lane_colors_cycle_the_palette_per_theme() {
		assert_eq!(lane_color(0, false), Rgba::from_u32(0x3d_6fff));
		assert_eq!(lane_color(0, true), Rgba::from_u32(0x5b_8dff));
		assert_eq!(lane_color(12, false), lane_color(2, false));
	}

	#[test]
	fn lane_cache_hits_and_invalidates_on_resize_density_theme_and_epoch() {
		let paint = RowPaint {
			segments:  vec![
				Segment {
					from:   0,
					from_y: Y::Top,
					to:     0,
					to_y:   Y::Bottom,
					color:  0,
					dashed: false,
				},
				Segment {
					from:   0,
					from_y: Y::Mid,
					to:     4,
					to_y:   Y::Bottom,
					color:  4,
					dashed: false,
				},
			],
			node:      Some(Node {
				lane:  4,
				color: 4,
				kind:  NodeKind::Merge,
				head:  true,
				local: false,
			}),
			refs:      true,
			max_lanes: 6,
		};
		let mut cache = LaneCache::default();
		let builds = Cell::new(0usize);
		let fetch = |cache: &mut LaneCache, width: u32, density: GraphDensity, dark: bool| {
			let key = LaneCacheKey { row_index: 3, lanes_width: width, density, dark, phone: false };
			cache.get_or_build(key, || {
				builds.set(builds.get() + 1);
				build_row_geometry(&paint, ROW_H, width as f32, density, dark, false)
			})
		};

		let first = fetch(&mut cache, 100, GraphDensity::Rich, true);
		let hit = fetch(&mut cache, 100, GraphDensity::Rich, true);
		assert!(Rc::ptr_eq(&first, &hit), "identical key reuses cached geometry");
		assert_eq!(builds.get(), 1);
		// Lane 4 is off-screen at 100px width in Rich mode: clamped into right
		// gutter.
		let (_, clamped) = first.node.expect("commit node");
		assert!((first.gutter.node_offset(4) - first.gutter.abs_left(4)).abs() > 0.01);
		assert!(clamped.center_x(first.mode) <= 100.0);
		assert!((COMMIT_NODE_MIN_ALPHA..=1.0).contains(&clamped.opacity));
		// Active HEAD ref-line thickens to 2px at full opacity.
		let (_, ref_w, ref_color) = first.ref_line.expect("ref line");
		assert_eq!(ref_w, 2.0);
		assert_eq!(ref_color.a(), 1.0);

		// Width change (resize) misses cache and rebuilds.
		let resized = fetch(&mut cache, 220, GraphDensity::Rich, true);
		assert!(!Rc::ptr_eq(&first, &resized));
		assert_eq!(builds.get(), 2);
		assert!((resized.gutter.node_offset(4) - resized.gutter.abs_left(4)).abs() < 0.01);

		// Density change misses cache and switches to Compact metrics.
		let compact = fetch(&mut cache, 100, GraphDensity::Compact, true);
		assert_eq!(builds.get(), 3);
		assert!(compact.mode.is_compact);
		assert_eq!(compact.mode.line_width, 1.0);

		// Theme change misses cache and halves gutter shadow alpha in light mode.
		let light = fetch(&mut cache, 100, GraphDensity::Rich, false);
		assert_eq!(builds.get(), 4);
		assert!(
			(first.gutter.right_shadow_alpha - 2.0 * light.gutter.right_shadow_alpha).abs() < 1e-5
		);

		// Epoch advance (new snapshot) invalidates all entries.
		cache.sync_epoch(2);
		assert!(cache.is_empty());
		let rebuilt = fetch(&mut cache, 100, GraphDensity::Rich, true);
		assert!(!Rc::ptr_eq(&first, &rebuilt));
		assert_eq!(builds.get(), 5);

		// 2-generation rotation keeps recent entries warm in `previous` instead
		// of dropping the entire cache at once.
		cache.clear();
		for row_index in 0..=(LANE_CACHE_LIMIT / 2) {
			let key = LaneCacheKey {
				row_index,
				lanes_width: 100,
				density: GraphDensity::Rich,
				dark: true,
				phone: false,
			};
			let _ = cache.get_or_build(key, || {
				build_row_geometry(&paint, ROW_H, 100.0, GraphDensity::Rich, true, false)
			});
		}
		assert!(!cache.previous.is_empty());
		let before_promote = builds.get();
		let warm_key = LaneCacheKey {
			row_index:   0,
			lanes_width: 100,
			density:     GraphDensity::Rich,
			dark:        true,
			phone:       false,
		};
		let _ = cache.get_or_build(warm_key, || {
			builds.set(builds.get() + 1);
			build_row_geometry(&paint, ROW_H, 100.0, GraphDensity::Rich, true, false)
		});
		assert_eq!(
			builds.get(),
			before_promote,
			"previous-generation entry promotes without rebuild"
		);
	}

	#[test]
	fn graph_density_metrics_and_toggle() {
		assert_eq!(GraphDensity::default(), GraphDensity::Rich);
		assert_eq!(GraphDensity::Rich.toggle(), GraphDensity::Compact);
		assert_eq!(GraphDensity::Compact.toggle(), GraphDensity::Rich);

		let rich = GraphModeConstants::for_density(GraphDensity::Rich);
		assert!(!rich.is_compact);
		assert_eq!(rich.column_width, 18.0);
		assert_eq!(rich.node_diameter, 20.0);
		assert_eq!(rich.merge_node_diameter, 10.0);
		assert_eq!(rich.avatar_diameter, 16.0);
		assert_eq!(rich.line_width, 2.0);
		assert_eq!(rich.gutter_width, 24.0);
		assert_eq!(rich.column_left_x(0), 8.0);
		assert_eq!(rich.column_center_x(0), 17.0);
		assert_eq!(rich.column_center_x(1), 35.0);
		assert_eq!(rich.content_width(1), 34.0);

		let compact = GraphModeConstants::for_density(GraphDensity::Compact);
		assert!(compact.is_compact);
		assert_eq!(compact.column_width, 10.0);
		assert_eq!(compact.node_diameter, 10.0);
		assert_eq!(compact.merge_node_diameter, 10.0);
		assert_eq!(compact.avatar_diameter, 8.0);
		assert_eq!(compact.line_width, 1.0);
		assert_eq!(compact.gutter_width, 10.0);
		assert_eq!(compact.column_left_x(0), 4.0);
		assert_eq!(compact.column_center_x(0), 9.0);
		assert_eq!(compact.column_center_x(1), 19.0);
		assert_eq!(compact.content_width(1), 18.0);
	}

	#[test]
	fn single_lane_and_fitting_graphs_suppress_right_gutter_and_fade() {
		// 1-lane graph at minimum Rich width (52px): no right gutter, no clip,
		// full opacity on lane 0.
		let single = GutterGeometry::compute(GraphDensity::Rich, 52.0, 1, 0.0, true);
		assert_eq!(single.right_gutter_width, 0.0);
		assert_eq!(single.right_shadow_alpha, 0.0);
		assert!(!single.is_clipped());
		assert_eq!(single.node_opacity(0), 1.0);
		let node0 = clamp_gutter_x(&single, 0);
		assert_eq!(node0.left, single.abs_left(0));
		assert_eq!(node0.opacity, 1.0);

		// Multi-lane graph whose rightmost lane fits inside zone_width +
		// scroll_left also suppresses right gutter and edge-fade.
		let rich = GraphModeConstants::for_density(GraphDensity::Rich);
		let overhang = (rich.node_diameter - rich.column_width).max(0.0) * 0.5;
		let fit_w = single.abs_left(2) + rich.column_width + overhang;
		let fitting = GutterGeometry::compute(GraphDensity::Rich, fit_w, 3, 0.0, true);
		assert_eq!(fitting.right_gutter_width, 0.0);
		assert_eq!(fitting.right_shadow_alpha, 0.0);
		assert!(!fitting.is_clipped());
		for lane in 0..3 {
			assert_eq!(fitting.node_opacity(lane), 1.0);
		}
	}

	#[test]
	fn no_left_gutter_without_scroll_and_compact_clamp_stays_in_bounds() {
		// Without horizontal scroll, lane 0 keeps normal left padding so phone
		// 2-lane repos stay unclipped and unshifted.
		let rich = GraphModeConstants::for_density(GraphDensity::Rich);
		let phone_budget = 390.0 * PHONE_LANES_SHARE / PHONE_LANES;
		assert!(rich.content_width(2) <= phone_budget);
		let two_lane = GutterGeometry::compute(GraphDensity::Rich, phone_budget, 2, 0.0, true);
		assert_eq!(two_lane.left_gutter_width, 0.0);
		assert_eq!(two_lane.left_shadow_alpha, 0.0);
		assert!(!two_lane.is_clipped());
		assert_eq!(clamp_gutter_x(&two_lane, 0).left, rich.padding_left);
		assert_eq!(two_lane.node_opacity(0), 1.0);
		assert_eq!(two_lane.node_opacity(1), 1.0);

		// Right-clamped Compact nodes and HEAD halos stay completely inside
		// zone_width.
		let compact_mode = GraphModeConstants::for_density(GraphDensity::Compact);
		let compact = GutterGeometry::compute(GraphDensity::Compact, 45.0, 8, 0.0, true);
		let expected_max = compact.zone_width + compact.scroll_left
			- compact_mode.column_width
			- compact_mode.padding_right;
		assert!(compact.max_node_offset() <= expected_max);
		let clamped = clamp_gutter_x(&compact, 7);
		let cx = clamped.center_x(compact_mode);
		assert!(cx + compact_mode.node_diameter / 2.0 <= compact.zone_width);
		// HEAD halo disc (`rim + 2.5`) plus 1px ring (`+0.5`) stays inside
		// `zone_width`.
		let head_outer = NodeKind::Dot.rim(compact_mode) + 3.0;
		assert!(cx + head_outer <= compact.zone_width);
		assert_eq!(clamped.opacity, COMMIT_NODE_MIN_ALPHA);
	}

	#[test]
	fn clamp_gutter_x_bounds_alpha_and_theme_shadows() {
		let rich = GraphModeConstants::for_density(GraphDensity::Rich);
		let dark = GutterGeometry::compute(GraphDensity::Rich, 100.0, 8, 0.0, true);
		let light = GutterGeometry::compute(GraphDensity::Rich, 100.0, 8, 0.0, false);
		assert!(dark.is_clipped());
		assert_eq!(dark.left_gutter_width, 0.0);
		assert_eq!(dark.right_gutter_width, 24.0);
		assert!((dark.right_shadow_alpha - 0.4).abs() < 1e-5);
		assert!((dark.right_shadow_alpha - 2.0 * light.right_shadow_alpha).abs() < 1e-5);
		assert_eq!(dark.left_shadow_alpha, 0.0);

		// Lane 0 is unobstructed: unclamped at full opacity.
		let visible = clamp_gutter_x(&dark, 0);
		assert_eq!(visible.left, dark.abs_left(0));
		assert_eq!(visible.center_x(rich), 17.0);
		assert_eq!(visible.opacity, 1.0);

		// Far-right lane clamps into the right edge gutter and fades to min 0.5.
		let far_right = clamp_gutter_x(&dark, 7);
		assert!(far_right.left < dark.abs_left(7));
		assert!(far_right.center_x(rich) + rich.node_diameter / 2.0 <= dark.zone_width);
		assert_eq!(far_right.opacity, COMMIT_NODE_MIN_ALPHA);

		// Horizontal scroll activates the left gutter shadow and clamps lane 0
		// left.
		let scrolled = GutterGeometry::compute(GraphDensity::Rich, 100.0, 8, 60.0, true);
		assert!(scrolled.left_shadow_alpha > 0.0);
		assert_eq!(scrolled.left_gutter_width, 24.0);
		let far_left = clamp_gutter_x(&scrolled, 0);
		assert!(far_left.left >= 0.0);
		assert!((scrolled.node_offset(0) - scrolled.abs_left(0)).abs() > 0.01);
		assert!((COMMIT_NODE_MIN_ALPHA..=1.0).contains(&far_left.opacity));

		// Tiny viewport widths never panic and keep opacity within bounds.
		let tiny = GutterGeometry::compute(GraphDensity::Rich, 12.0, 4, 0.0, false);
		let tiny_node = clamp_gutter_x(&tiny, 3);
		assert!((COMMIT_NODE_MIN_ALPHA..=1.0).contains(&tiny_node.opacity));
	}

	#[test]
	fn chip_drag_target_handles_coalesced_detached_and_worktree_chips() {
		let snap = Snapshot {
			worktrees: vec![
				stencil_git::model::Worktree {
					name:          String::from("wt-feat"),
					path:          PathBuf::from("/tmp/wt-feat"),
					branch:        Some(String::from("feat/wt")),
					head:          Some(String::from("aaaa111")),
					changes:       0,
					diff_counts:   DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Linked,
				},
				stencil_git::model::Worktree {
					name:          String::from("wt-detached"),
					path:          PathBuf::from("/tmp/wt-detached"),
					branch:        None,
					head:          Some(String::from("bbbb222")),
					changes:       0,
					diff_counts:   DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Linked,
				},
			],
			..Snapshot::default()
		};
		let mk = |kind: ChipKind, name: &str, remotes: &[&str], ghost: bool| Chip {
			kind,
			name: name.to_owned(),
			remotes: remotes.iter().map(|s| (*s).to_owned()).collect(),
			head: false,
			pinned: false,
			ahead: 0,
			behind: 0,
			upstream: None,
			ghost,
		};

		// Plain local branch.
		assert_eq!(
			mk(ChipKind::Local, "dev", &[], false).drag_target("111", &snap),
			Some(RefTarget::branch("dev"))
		);
		// Coalesced local + remote branch carries full remote-branch names.
		assert_eq!(
			mk(ChipKind::Local, "main", &["origin", "upstream"], false).drag_target("111", &snap),
			Some(RefTarget::coalesced("main", vec![
				String::from("origin/main"),
				String::from("upstream/main"),
			]))
		);
		// Multi-remote chip preserves all coalesced remotes.
		assert_eq!(
			mk(ChipKind::Remote, "release", &["origin", "mirror"], false).drag_target("111", &snap),
			Some(RefTarget::coalesced("origin/release", vec![
				String::from("origin/release"),
				String::from("mirror/release"),
			]))
		);
		// Tag chip.
		assert_eq!(
			mk(ChipKind::Tag, "v1.0.0", &[], false).drag_target("111", &snap),
			Some(RefTarget::tag("v1.0.0"))
		);
		// Detached HEAD chip resolves to its commit OID.
		assert_eq!(
			mk(ChipKind::Detached, "HEAD", &[], false).drag_target("deadbeef", &snap),
			Some(RefTarget::detached("deadbeef"))
		);
		// Linked worktree holding a named branch targets that branch; detached
		// worktree yields None.
		assert_eq!(
			mk(ChipKind::Worktree, "wt-feat", &[], false).drag_target("aaaa111", &snap),
			Some(RefTarget::branch("feat/wt"))
		);
		assert_eq!(
			mk(ChipKind::Worktree, "wt-detached", &[], false).drag_target("bbbb222", &snap),
			None
		);
		// Propagated ghost chips are never drag targets.
		assert_eq!(mk(ChipKind::Local, "main", &["origin"], true).drag_target("111", &snap), None);
	}

	#[test]
	fn cols_total_auto_fit_vs_explicit_message_has_no_dead_zone_or_cliff() {
		let visible = vec![
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		];
		let mk = |msg_w: f32, explicit: bool| Cols {
			visible:          visible.clone(),
			widths:           vec![180.0, 60.0, msg_w, 96.0, 78.0],
			graph_content_w:  60.0,
			clipped:          false,
			scrollbar_w:      SCROLLBAR_RESERVE,
			author_compact:   false,
			message_explicit: explicit,
			density:          GraphDensity::Rich,
		};
		// Auto-fit Message contributes its narrowest width, not 420px.
		let fixed_sum = 180.0 + 60.0 + 96.0 + 78.0;
		assert_eq!(mk(420.0, false).total(), fixed_sum + MSG_MIN);
		// Explicit Message counts its exact width at every value (1:1 from 187px
		// across 420px upward — zero dead zone, zero cliff).
		for w in [120.0, 187.0, 250.0, 420.0, 421.0, 600.0] {
			assert_eq!(mk(w, true).total(), fixed_sum + w);
		}
	}
}
