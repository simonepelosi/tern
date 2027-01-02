//! The Files pane's Refs tab: every ref kind of the followed repository
//! ([`super::focused_root`]) at once, as a dense digest.
//!
//! Under the compact status header (Viewing / Filtering / Soloing, `N/M`
//! visible ref count, 1-click Reset) and fuzzy filter (`/` while the tab has
//! focus, supporting `<remote>/query` and `<remote>:query` remote-qualified
//! queries and `.filter-match` character highlighting), each kind is a section
//! (kit `NavGroup`: label or compact short title below 235px, count, hover
//! actions, right-click header menu, auto-hide rules for empty optional
//! sections):
//! - branches as a folder tree of 24px 5-slot rows (Detached HEAD pinned first
//!   at depth 0, checked-out branch bold with a check and propagated onto
//!   collapsed parent folders, `99+`-capped ahead/behind, linear indentation,
//!   hover `…` kebab, `Cmd/Ctrl+Click` and `Shift+Click` multi-select),
//! - remotes as one row per remote with its branches beneath in a sub-list
//!   capped at 5½ rows that scrolls inside behind a fade,
//! - tags as a chip cloud (the newest tinted),
//! - stashes as multi-selectable rows with their age,
//! - worktrees (linked ones with lock/prunable/WIP/deleting indicators, then
//!   ovnfs checkouts),
//! - submodules with 7-state Slot-1 status icons.
//!
//! `/` folder and remote collapse state persists per repository in
//! [`stencil_git::settings::GitSettings::refs_collapsed_folders`].

use std::{
	cmp::Ordering,
	ffi::OsString,
	hash::{Hash as _, Hasher as _},
	path::PathBuf,
	rc::Rc,
};

use stencil_git::{
	model::{
		Branch, Head, Oid, Operation, RefKind, RefVisibility, Snapshot, SubmoduleState, WorktreeKind,
		short,
	},
	ops::{Op, StashVerb},
	refs::{
		REF_SECTION_SHORT_TITLE_WIDTH, RefRowKind, Slot1Icon, Slot1State, SubmoduleStatus,
		ahead_behind_label, fuzzy_match, fuzzy_match_runs, parse_qualified_query,
		ref_visible_in_graph, row_indent_px, slot1_icon, supports_multi_select,
	},
	repos::Place,
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{
	DotState, MenuItem, NavGroup, NavGroupAction, NavGroupHandle, Selection, StatusDot, TreeDriver,
	TreeNav, TreeNavAction, TreeNavRow, TreeNodes, TreeSelectMode,
};
use stencil_ui::{
	Document, EventKind, Key, NodeId, PointerButton, ScrollBlock, Tag, css::Keyword, ui,
};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

use super::{
	Origin,
	dialog::Form,
	fmt,
	fold::{Keys, Probe},
	menus,
	menus::RefTarget,
	refdrag,
};
use crate::{filetree::FilesTab, view::Tern};

/// Remote branches a remote's sub-list shows before it scrolls.
const SUB_ROWS: usize = 5;

/// Rows (tag chips) a list shows before its `+N more` row, and how many
/// more each click on it shows.
pub(super) const PAGE: usize = 200;

/// Contiguous `(text, matched)` runs for `.filter-match` fuzzy highlighting.
type Runs = Vec<(String, bool)>;

/// A kind of ref: one section of the digest, named in world commands
/// (`git refs fold tags`) by its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Grammar)]
pub enum Kind {
	/// Local branches (a folder tree on `/`).
	#[op("branches")]
	Branches,
	/// Remotes with their remote-tracking branches.
	#[op("remotes")]
	Remotes,
	/// Tags.
	#[op("tags")]
	Tags,
	/// Stash entries.
	#[op("stashes")]
	Stashes,
	/// Linked worktrees and ovnfs checkouts.
	#[op("worktrees")]
	Worktrees,
	/// Submodules.
	#[op("submodules")]
	Submodules,
}

impl Kind {
	/// Every kind in digest order.
	pub const ALL: [Self; 6] =
		[Self::Branches, Self::Remotes, Self::Tags, Self::Stashes, Self::Worktrees, Self::Submodules];

	/// The persisted key (`branches`, …).
	pub const fn key(self) -> &'static str {
		match self {
			Self::Branches => "branches",
			Self::Remotes => "remotes",
			Self::Tags => "tags",
			Self::Stashes => "stashes",
			Self::Worktrees => "worktrees",
			Self::Submodules => "submodules",
		}
	}

	/// Section title.
	fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Branches => tr!("git.refs.branches"),
			Self::Remotes => tr!("git.refs.remotes"),
			Self::Tags => tr!("git.refs.tags"),
			Self::Stashes => tr!("git.refs.stashes"),
			Self::Worktrees => tr!("git.refs.worktrees"),
			Self::Submodules => tr!("git.refs.submodules"),
		}
	}

	/// Compact section title used when panel width drops below `235px`.
	fn short_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Branches => tr!("git.refs.branches_short"),
			Self::Remotes => tr!("git.refs.remotes_short"),
			Self::Worktrees => tr!("git.refs.worktrees_short"),
			Self::Submodules => tr!("git.refs.submodules_short"),
			Self::Tags | Self::Stashes => self.label(),
		}
	}

	/// Whether this section is locked visible in the section header menu.
	const fn locked_visible(self) -> bool {
		matches!(self, Self::Branches)
	}

	/// Whether this optional section auto-hides when empty.
	const fn optional(self) -> bool {
		matches!(self, Self::Tags | Self::Stashes | Self::Worktrees | Self::Submodules)
	}

	/// Whether this section supports hide-all / show-all in its header menu.
	const fn supports_visibility_bulk(self) -> bool {
		matches!(self, Self::Branches | Self::Remotes | Self::Tags | Self::Stashes)
	}

	/// Whether this section offers a hover refresh header action.
	const fn has_refresh(self) -> bool {
		matches!(self, Self::Remotes | Self::Worktrees)
	}

	/// The header primary action: icon, label, title.
	fn action(self) -> (Icon, std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>) {
		match self {
			Self::Branches => (Icon::Plus, tr!("git.refs.new_branch"), tr!("git.refs.new_branch")),
			Self::Remotes => (Icon::Plus, tr!("git.refs.add_remote"), tr!("git.refs.add_remote")),
			Self::Tags => (Icon::Plus, tr!("git.refs.new_tag"), tr!("git.refs.new_tag_at_head")),
			Self::Stashes => {
				(Icon::Plus, tr!("git.refs.stash_changes"), tr!("git.refs.stash_changes"))
			},
			Self::Worktrees => {
				(Icon::Plus, tr!("git.toolbar.add_worktree"), tr!("git.toolbar.add_worktree"))
			},
			Self::Submodules => {
				(Icon::Plus, tr!("git.toolbar.add_submodule"), tr!("git.toolbar.add_submodule"))
			},
		}
	}

	fn group(self, compact: bool) -> NavGroup {
		let label = if compact {
			self.short_label()
		} else {
			self.label()
		};
		let (icon, act_label, title) = self.action();
		NavGroup::default()
			.key(self.key())
			.label(&label)
			.action((icon, &act_label, &title))
	}
}

/// Active header status mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusMode {
	Viewing,
	Filtering,
	Soloing,
}

/// Status header projection (`Viewing` / `Filtering` / `Soloing`, `N/M`,
/// Reset).
#[derive(Clone, Debug, PartialEq, Eq)]
struct StatusBar {
	mode:    StatusMode,
	visible: usize,
	total:   usize,
}

impl StatusBar {
	const fn can_reset(&self) -> bool {
		!matches!(self.mode, StatusMode::Viewing) || self.visible != self.total
	}
}

/// Lightweight revision signature gating [`sync`] so unchanged renders and
/// terminal tab switches are an `O(1)` zero-allocation no-op.
#[derive(Clone, PartialEq, Eq)]
struct SyncSig {
	host:           NodeId,
	root:           Option<Place>,
	repo_version:   Option<u64>,
	ready:          bool,
	running_len:    usize,
	last_fetch:     Option<i64>,
	query_rev:      u64,
	closed_rev:     u64,
	fold_rev:       u64,
	selection_rev:  u64,
	more_rev:       u64,
	visibility_sig: u64,
	settings_sig:   u64,
	compact:        bool,
	i18n_rev:       u64,
	time_bucket:    i64,
}

/// Repository and user choices in the Refs tab.
#[derive(Default)]
pub struct Refs {
	/// The repository the tab last showed.
	pub(in crate::view::git) root: Option<Place>,
	/// Repository whose collapsed folders are currently mirrored in
	/// [`Self::closed`].
	loaded_root: Option<Place>,
	/// Collapsed folder keys (`b:feature`, `b:feature/ui`) and remotes
	/// (`r:origin`), persisted per repository in
	/// [`stencil_git::settings::GitSettings`].
	closed: Keys,
	/// The filter text.
	query: String,
	/// Sections folded while filtering (reset with the filter).
	shut: HashSet<Kind>,
	/// Pages past the first each list shows, by list key (`b:` branches,
	/// `r:<remote>` a remote's branches, `t:` tags).
	more: HashMap<String, usize>,
	/// Multi-selected local branch names (`Cmd/Ctrl+Click` / `Shift+Click`).
	selected_branches: HashSet<String>,
	/// Last anchor local branch name for `Shift+Click` range selection.
	branch_anchor: Option<String>,
	/// Multi-selected stash target OIDs (`Cmd/Ctrl+Click` / `Shift+Click`).
	selected_stashes: HashSet<String>,
	/// Last anchor stash target OID for `Shift+Click` range selection.
	stash_anchor: Option<String>,
	/// Flattened visible local branch names in current display order.
	visible_branches: Vec<String>,
	/// Visible stash target OIDs in current display order.
	visible_stashes: Vec<String>,
	/// Revision counter bumped on every [`Self::query`] edit.
	query_rev: u64,
	/// Revision counter bumped on every [`Self::closed`] mutation.
	closed_rev: u64,
	/// Revision counter bumped on every [`Self::shut`] mutation.
	fold_rev: u64,
	/// Revision counter bumped on every multi-selection change.
	selection_rev: u64,
	/// Revision counter bumped on every [`Self::more`] pagination change.
	more_rev: u64,
	/// Whether roving `tabindex` has been initialized on the current `list`
	/// host.
	roved: bool,
	/// Signature of the last completed [`sync`] pass.
	last_sync: Option<SyncSig>,
}

/// One section's content and header count.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Section {
	/// Header count (hits while filtering).
	count:   usize,
	/// Whether the section is visible on screen (respecting auto-hide and header
	/// menu).
	visible: bool,
	/// What it lists.
	content: Content,
}

/// What a section lists.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Content {
	/// Rows (branches, stashes, worktrees, submodules).
	Rows(Vec<Row>),
	/// Remotes, each with its branches.
	Remotes(Vec<Remote>),
	/// A chip cloud (tags).
	Chips(Vec<Chip>),
}

impl Content {
	/// Nothing to list.
	const fn is_empty(&self) -> bool {
		match self {
			Self::Rows(v) => v.is_empty(),
			Self::Remotes(v) => v.is_empty(),
			Self::Chips(v) => v.is_empty(),
		}
	}
}

/// Extra Slot-1 worktree badge (locked, prunable, or deleting).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum WorktreeBadge {
	#[default]
	None,
	Locked(Option<String>),
	Prunable,
	Deleting,
}

/// One row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
	/// What it is.
	item:           Item,
	/// Dim leading part of the label (a remote branch's folders), with highlight
	/// runs.
	dim_runs:       Runs,
	/// Primary label text, with highlight runs.
	label_runs:     Runs,
	/// Nesting depth.
	depth:          u8,
	/// Indented beneath a remote header.
	in_remote:      bool,
	/// Trailing meta.
	meta:           Meta,
	/// Checked out (or collapsed folder containing the checked-out branch).
	cur:            bool,
	/// Multi-selected row.
	selected:       bool,
	/// Hidden in the commit graph.
	hidden:         bool,
	/// Dimmed because hidden in graph or excluded while soloing.
	dimmed:         bool,
	/// Explicitly soloed.
	soloed:         bool,
	/// Pinned to column 0 in the commit graph.
	pinned:         bool,
	/// Resolved Slot-1 icon from [`slot1_icon`].
	slot1:          Slot1Icon,
	/// Visibility key toggled when clicking Slot 1 (full ref name, `f:b:<dir>`,
	/// or `rem:<remote>`).
	vis_key:        Option<String>,
	/// Optional worktree status indicator when Slot 1 is [`Slot1Icon::None`].
	worktree_badge: WorktreeBadge,
	/// Whether to render the hover `…` kebab button.
	actionable:     bool,
}

/// A remote and its branches.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Remote {
	/// Its name.
	name:   String,
	/// Its branches (hits while filtering).
	count:  usize,
	/// Its sub-list is closed.
	closed: bool,
	/// Resolved Slot-1 icon for the remote header.
	slot1:  Slot1Icon,
	/// Hidden as a whole in the commit graph.
	hidden: bool,
	/// Dimmed because hidden or excluded while soloing.
	dimmed: bool,
	/// Explicitly soloed.
	soloed: bool,
	/// Its branch rows (none when closed).
	rows:   Vec<Row>,
}

/// One chip.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Chip {
	/// What it is.
	item:       Item,
	/// Highlight runs for the tag name.
	label_runs: Runs,
	/// Tooltip (tag name + short commit OID).
	title:      String,
	/// The newest tag.
	latest:     bool,
	/// Hidden in the commit graph.
	hidden:     bool,
	/// Dimmed because hidden or excluded while soloing.
	dimmed:     bool,
	/// Explicitly soloed.
	soloed:     bool,
}

/// What a row or chip stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
	/// A collapsible folder or remote (`key` in [`Refs::closed`]).
	Folder {
		/// Collapse key (`b:feature`, `r:origin`).
		key:    String,
		/// Collapsed.
		closed: bool,
	},
	/// Detached HEAD pinned first at depth 0.
	DetachedHead {
		/// Tip commit OID.
		target: Oid,
	},
	/// A local branch.
	Branch {
		/// Full name.
		name:   String,
		/// Tip.
		target: Oid,
	},
	/// A remote-tracking branch.
	Remote {
		/// Remote name.
		remote: String,
		/// Name on the remote.
		name:   String,
		/// Tip.
		target: Oid,
	},
	/// A tag.
	Tag {
		/// Name.
		name:   String,
		/// Commit.
		target: Oid,
	},
	/// A stash entry.
	Stash {
		/// `stash@{index}`.
		index:  usize,
		/// Its commit.
		target: Oid,
	},
	/// A linked worktree or an ovnfs checkout.
	Worktree {
		/// Its root.
		path:   PathBuf,
		/// Which of the two.
		kind:   WorktreeKind,
		/// Checked-out branch name (`None` when detached).
		branch: Option<String>,
	},
	/// A submodule.
	Submodule {
		/// Its path.
		path: String,
	},
	/// The `+N more` row (chip) ending list `key` ([`Refs::more`]).
	More {
		/// The list's key.
		key: String,
	},
}

impl Item {
	/// A branch keeps its row when its tip moves. A stash follows its
	/// commit, not the stack position that changes after a pop.
	fn identity(&self) -> (std::mem::Discriminant<Self>, OsString) {
		let path = match self {
			Self::Folder { key, .. } => key.into(),
			Self::DetachedHead { .. } => OsString::from("HEAD"),
			Self::Branch { name, .. } | Self::Tag { name, .. } => name.into(),
			Self::Remote { remote, name, .. } => format!("{remote}/{name}").into(),
			Self::Stash { target, .. } => target.into(),
			Self::Worktree { path, .. } => path.as_os_str().to_owned(),
			Self::Submodule { path } | Self::More { key: path } => path.into(),
		};
		(std::mem::discriminant(self), path)
	}

	fn row_kind(&self) -> RefRowKind {
		match self {
			Self::Folder { key, .. } if key.starts_with("r:") => RefRowKind::RemoteHeader,
			Self::Folder { .. } => RefRowKind::Folder,
			Self::DetachedHead { .. } | Self::Branch { .. } => RefRowKind::LocalBranch,
			Self::Remote { .. } => RefRowKind::RemoteBranch,
			Self::Tag { .. } => RefRowKind::Tag,
			Self::Stash { .. } => RefRowKind::Stash,
			Self::Worktree { .. } => RefRowKind::Worktree,
			Self::Submodule { .. } => RefRowKind::Submodule,
			Self::More { .. } => RefRowKind::Filter,
		}
	}
}

/// A row's trailing meta.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Meta {
	/// Nothing.
	None,
	/// Plain text.
	Text(String),
	/// Ahead / behind counts (rendered with `99+` cap).
	AheadBehind(u32, u32),
	/// Upstream gone.
	Gone,
	/// Worktree trailing metadata (branch, WIP change count, deleting state).
	Worktree { branch: Option<String>, changes: usize, deleting: bool },
}

/// Foot state and which kinds have anything.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Chrome {
	/// Commits loaded (and whether more exist).
	commits: (usize, bool),
	/// The branch footer.
	card:    Option<Card>,
	/// The in-progress operation.
	op:      Option<Operation>,
	/// Kinds with something to list (remotes: any remote).
	present: [bool; 6],
}

/// The branch footer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Card {
	/// Head label.
	head:     String,
	/// Detached.
	detached: bool,
	/// Upstream name.
	upstream: Option<String>,
	/// Ahead / behind.
	ab:       (u32, u32),
	/// Operations in flight.
	running:  Vec<String>,
	/// Unix seconds of the last fetch.
	fetched:  Option<i64>,
	/// Still loading.
	loading:  bool,
}

#[derive(Clone)]
enum RefItemAction {
	Filter(String),
	ResetStatus,
	Click(Item, bool, bool),
	DblClick(Item, bool),
	Context(Item, f32, f32),
	Slot1Click(String),
	JumpPinned,
	Nav(Kind, NavGroupAction),
	SectionMenu(Kind, f32, f32),
	RefreshSection(Kind),
	Finish(Op),
}

fn handle_action(app: &mut Tern, act: &RefItemAction) -> bool {
	match act {
		RefItemAction::Filter(query) => set_query(app, query),
		RefItemAction::ResetStatus => reset_status(app),
		RefItemAction::Click(item, primary, shift) => {
			if refdrag::swallow_click(app) {
				return true;
			}
			click(app, item, *primary, *shift);
		},
		RefItemAction::DblClick(item, modified) => {
			if !*modified {
				double(app, item);
			}
		},
		RefItemAction::Context(item, x, y) => context(app, item, *x, *y),
		RefItemAction::Slot1Click(key) => toggle_slot1(app, key),
		RefItemAction::JumpPinned => {
			if let Some(origin) = origin(app) {
				super::jump_pinned(app, &origin);
			}
		},
		RefItemAction::Nav(kind, nav_act) => match *nav_act {
			NavGroupAction::Action => self::act(app, *kind),
			NavGroupAction::Toggle(folded) => fold(app, *kind, folded),
		},
		RefItemAction::SectionMenu(kind, x, y) => section_menu(app, *kind, *x, *y),
		RefItemAction::RefreshSection(kind) => refresh_section(app, *kind),
		RefItemAction::Finish(op) => finish(app, op.clone()),
	}
	true
}

/// The keyboard shortcut can focus the field outside a render pass.
struct FilterFocus(NodeId);

/// Stable per-repository settings key (`host:root`).
fn repo_key_str(root: &Place) -> String {
	format!("{}:{}", root.host, root.root.display())
}

// ------------------------------------------------------------ visibility API

/// Clears multi-selection state when confirming a batch delete/drop operation.
pub(super) fn clear_selection_for_op(app: &mut Tern, op: &Op) {
	match op {
		Op::DeleteBranches(_)
			if !app.git.refs.selected_branches.is_empty() || app.git.refs.branch_anchor.is_some() =>
		{
			app.git.refs.selected_branches.clear();
			app.git.refs.branch_anchor = None;
			app.git.refs.selection_rev = app.git.refs.selection_rev.wrapping_add(1);
		},
		Op::StashDropMany(_) | Op::StashEntry { verb: StashVerb::Drop | StashVerb::Pop, .. }
			if !app.git.refs.selected_stashes.is_empty() || app.git.refs.stash_anchor.is_some() =>
		{
			app.git.refs.selected_stashes.clear();
			app.git.refs.stash_anchor = None;
			app.git.refs.selection_rev = app.git.refs.selection_rev.wrapping_add(1);
		},
		_ => {},
	}
}

/// Toggles visibility or solo from clicking a row's Slot-1 icon, backed by
/// [`RefVisibility`] on [`crate::session::Session`].
fn toggle_slot1(app: &mut Tern, key: &str) {
	let Some(root) = app.git.refs.root.clone() else {
		return;
	};
	let origin = Origin::repo(root.clone());
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &root));
	let soloing = vis.is_soloing();
	if let Some(remote) = key.strip_prefix("rem:") {
		if soloing {
			let remote = remote.to_owned();
			super::edit_visibility(app, &origin, |v| v.toggle_solo_remote(&remote));
		} else {
			let was_hidden = vis.is_remote_hidden(remote);
			if !was_hidden {
				// Hiding an expanded remote also collapses it.
				let fold_key = format!("r:{remote}");
				app.git.refs.closed.insert(fold_key);
				app.git.refs.closed_rev = app.git.refs.closed_rev.wrapping_add(1);
				persist_closed(app);
			}
			let all_remotes: Vec<String> = app
				.session
				.repos
				.get(&root)
				.map_or_default(|r| r.snap.remotes.iter().map(|rem| rem.name.clone()).collect());
			let remote = remote.to_owned();
			super::edit_visibility(app, &origin, |v| {
				if was_hidden && v.exclude_remotes {
					v.exclude_remotes = false;
					for r in &all_remotes {
						if r != &remote && !v.exclude_remotes_by_name.iter().any(|x| x == r) {
							v.exclude_remotes_by_name.push(r.clone());
						}
					}
					v.exclude_remotes_by_name.retain(|x| x != &remote);
				} else {
					v.toggle_hide_remote(&remote);
				}
			});
		}
		return;
	}
	if let Some(folder_prefix) = key.strip_prefix("f:b:") {
		let Some((all_refs, hideable_refs, other_local_refs)) =
			app.session.repos.get(&root).map(|repo| {
				let prefix = format!("{folder_prefix}/");
				let mut all_refs = Vec::new();
				let mut hideable_refs = Vec::new();
				let mut other_local_refs = Vec::new();
				for b in &repo.snap.branches {
					if b.remote.is_none() {
						let full = b.full_name();
						if b.name.starts_with(&prefix) {
							if !b.current {
								hideable_refs.push(full.clone());
							}
							all_refs.push(full);
						} else if !b.current {
							other_local_refs.push(full);
						}
					}
				}
				(all_refs, hideable_refs, other_local_refs)
			})
		else {
			return;
		};
		if soloing {
			super::edit_visibility(app, &origin, |v| v.toggle_solo_refs(&all_refs));
		} else if !hideable_refs.is_empty() {
			super::edit_visibility(app, &origin, |v| {
				if v.exclude_heads {
					v.exclude_heads = false;
					for r in &other_local_refs {
						if !v.exclude_refs.iter().any(|x| x == r) {
							v.exclude_refs.push(r.clone());
						}
					}
					v.exclude_refs
						.retain(|r| !hideable_refs.iter().any(|k| k == r));
				} else {
					v.toggle_hide_refs(&hideable_refs);
				}
			});
		}
		return;
	}
	if soloing {
		if !key.starts_with("refs/stash/") {
			let full = key.to_owned();
			super::edit_visibility(app, &origin, |v| v.toggle_solo_ref(&full));
		}
	} else {
		let sibling_locals: Option<Vec<String>> =
			(vis.exclude_heads && key.starts_with("refs/heads/")).then(|| {
				app.session.repos.get(&root).map_or_default(|r| {
					r.snap
						.branches
						.iter()
						.filter(|b| b.remote.is_none() && !b.current)
						.map(Branch::full_name)
						.filter(|f| f != key)
						.collect()
				})
			});
		let full = key.to_owned();
		super::edit_visibility(app, &origin, |v| {
			if let Some(siblings) = sibling_locals {
				v.exclude_heads = false;
				for r in siblings {
					if !v.exclude_refs.iter().any(|x| x == &r) {
						v.exclude_refs.push(r);
					}
				}
				v.exclude_refs.retain(|r| r != &full);
			} else {
				v.toggle_hide_ref(&full);
			}
		});
	}
}

/// Loads persisted collapsed folder/remote keys when switching repositories.
fn load_closed_for_root(app: &mut Tern) {
	if app.git.refs.loaded_root == app.git.refs.root {
		return;
	}
	app.git.refs.loaded_root = app.git.refs.root.clone();
	app.git.refs.selected_branches.clear();
	app.git.refs.branch_anchor = None;
	app.git.refs.selected_stashes.clear();
	app.git.refs.stash_anchor = None;
	app.git.refs.closed = app
		.git
		.refs
		.root
		.as_ref()
		.and_then(|root| {
			let key = repo_key_str(root);
			app.session.settings.git.refs_collapsed_folders.get(&key)
		})
		.map_or_default(|keys| Keys::from_iter(keys.iter().cloned()));
	app.git.refs.closed_rev = app.git.refs.closed_rev.wrapping_add(1);
	app.git.refs.selection_rev = app.git.refs.selection_rev.wrapping_add(1);
}

/// Persists [`Refs::closed`] into
/// [`stencil_git::settings::GitSettings::refs_collapsed_folders`].
fn persist_closed(app: &mut Tern) {
	let Some(root) = app.git.refs.root.as_ref() else {
		return;
	};
	let key = repo_key_str(root);
	let sorted = app.git.refs.closed.to_sorted_vec();
	if sorted.is_empty() {
		app.session.settings.git.refs_collapsed_folders.remove(&key);
	} else {
		app.session
			.settings
			.git
			.refs_collapsed_folders
			.insert(key, sorted);
	}
	app.session.save_settings();
}

/// Mounts the digest into the Files pane's Refs tab body (the pane calls
/// this once it mounted its tab bodies).
pub fn mount(app: &mut Tern) {
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	if !app.ui.contains(host) {
		return;
	}
	let smart_visible = smart_visible_for_app(app);
	let status = status_bar(app, smart_visible.as_ref());
	digest(app, host, &status);
}

/// Projects the controls from the current repository, status header, and query.
fn digest(app: &mut Tern, host: NodeId, status: &StatusBar) -> (NodeId, NodeId) {
	let repo_session = app
		.git
		.refs
		.root
		.as_ref()
		.and_then(|root| app.session.repos.get(root));
	let repo = app.git.refs.root.is_some();
	let vis = repo_session.map(|r| &r.visibility);
	let vis_filtered = vis.is_some_and(RefVisibility::is_filtered);
	let vis_smart = vis.is_some_and(|v| v.smart_branches);
	let vis_soloing = vis.is_some_and(RefVisibility::is_soloing);
	let vis_solo_count = vis.map_or(0, RefVisibility::solo_count);
	let pin_name = vis
		.and_then(RefVisibility::pinned_display_name)
		.map(str::to_owned);
	let query = &app.git.refs.query;
	let compact = f32::from(crate::view::files::width(app)) < REF_SECTION_SHORT_TITLE_WIDTH;
	let mode_label = if vis_smart {
		tr!("git.graph.smart_branches")
	} else if vis_soloing {
		std::borrow::Cow::Owned(tr!("git.graph.soloing_count", count = vis_solo_count))
	} else if status.mode == StatusMode::Filtering {
		tr!("git.refs.status_filtering")
	} else if vis_filtered {
		tr!("git.graph.filtered_refs")
	} else {
		tr!("git.refs.status_viewing")
	};
	let reset_label = match status.mode {
		StatusMode::Soloing => tr!("git.refs.status_reset_unsolo"),
		StatusMode::Filtering => tr!("git.refs.status_reset_filter"),
		StatusMode::Viewing => tr!("git.refs.status_reset_show_all"),
	};
	let can_reset = status.can_reset();
	let has_filter_state = !query.trim().is_empty() || vis_filtered || can_reset;
	let show_status = repo && (has_filter_state || pin_name.is_some());
	let mut input = NodeId::default();
	let mut list = NodeId::default();
	let mut foot = NodeId::default();
	let body = ui!(retain &mut app.ui, host =>
		<div class="ks">
			<label class="nv-filter" class:has={!query.is_empty()} class:gone={!repo}>
				<i:funnel/>
				<input ref={&mut input} placeholder={tr!("git.refs.filter_refs")}
					aria-label={tr!("git.refs.filter_refs")} autocomplete="off" spellcheck="false"
					on:input={|doc: &mut Document, ev: &mut stencil_ui::Event| {
						let query = doc.input_value(ev.target).to_owned();
						doc.emit(ev.current, RefItemAction::Filter(query));
					}}/>
				<button class="x" aria-label={tr!("git.refs.clear_filter")}
					title={tr!("git.refs.clear_filter_esc")}
					on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
						ev.prevent();
						doc.focus(input);
						crate::view::defer(doc, clear_filter);
					}}><i:x/></button>
			</label>
			<div class="ks-status"
				class:filtering={status.mode == StatusMode::Filtering}
				class:soloing={status.mode == StatusMode::Soloing}
				class:gone={!show_status}>
				if has_filter_state {
					if vis_smart {
						<i:branch/>
					} else if vis_soloing {
						<i:crosshair/>
					} else if status.mode == StatusMode::Filtering {
						<i:funnel/>
					} else if vis_filtered {
						<i:eye-off/>
					}
					<span class="ks-mode">{mode_label}</span>
					<span class="ks-ratio">
						if status.visible == status.total {
							<span>{status.total.to_string()}</span>
						} else {
							<span class="n">{status.visible.to_string()}</span>
							<span class="sep">{"/"}</span>
							<span class="m">{status.total.to_string()}</span>
						}
					</span>
				}
				if let Some(name) = pin_name {
					<button class="btn sm ks-vis-pin"
						on:click={|doc: &mut Document, ev: &mut stencil_ui::Event| {
							doc.emit(ev.current, RefItemAction::JumpPinned);
						}}>
						<i:pin/><span>{name}</span>
					</button>
				}
				if can_reset {
					<button class="btn sm ks-reset"
						on:click={RefItemAction::ResetStatus}>
						{reset_label}
					</button>
				}
			</div>
			<nav ref={&mut list} class="ks-list" aria-label={tr!("git.refs.refs")}>
				for kind in Kind::ALL, key = kind.key() {
					<NavGroup props={kind.group(compact)} memo={(kind, compact, stencil_i18n::revision())}
						on:action={move |doc, node, action: &NavGroupAction| {
							doc.emit(node, RefItemAction::Nav(kind, *action));
							true
						}}/>
				}
			</nav>
			<div ref={&mut foot} class="ks-foot"/>
		</div>
	);
	if app.ui.state::<FilterFocus>(host).is_some() {
		return (list, foot);
	}
	app.ui.set_state(host, FilterFocus(input));
	super::menus::attach_text_field_menu(&mut app.ui, input, false);
	if !query.is_empty() {
		app.ui.set_input_value(input, query);
	}
	app.ui
		.attach_component_sheets(body, "tn-git-refs", &[super::GRAPH, super::REFS]);
	for (index, kind) in Kind::ALL.into_iter().enumerate() {
		let root = app.ui.children(list)[index];
		app.ui
			.attach_component_sheets(root, "navgroup", &[super::GRAPH, super::REFS]);
		if let Some(group) = app.ui.component_state::<NavGroup>(root).copied() {
			app.ui
				.on(group.head, EventKind::PointerDown, move |doc, ev| {
					if ev.button == PointerButton::Secondary
						|| (ev.button == PointerButton::Primary && ev.mods.secondary)
					{
						doc.emit(ev.current, RefItemAction::SectionMenu(kind, ev.x, ev.y));
						ev.prevent();
						ev.stop();
					}
				});
			if kind.has_refresh() {
				let tip = if kind == Kind::Remotes {
					tr!("git.refs.fetch_all")
				} else {
					tr!("git.refs.refresh_worktrees")
				};
				let btn = app.ui.create(Tag::Span);
				app.ui.append(group.head, btn);
				ui!(patch &mut app.ui, btn =>
					<span class="act act-refresh" role="button" aria-label={tip.as_ref()} title={tip.as_ref()}
						on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
							ev.stop();
						}}
						on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
							ev.stop();
							doc.emit(ev.current, RefItemAction::RefreshSection(kind));
						}}>
						<i:refresh/>
					</span>
				);
			}
		}
	}
	app.ui.on_action::<RefItemAction>(body, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| {
			handle_action(app, &act);
		});
		true
	});
	wire_filter(app, input, list);
	wire_keys(app, list, input);
	(list, foot)
}

fn input(app: &Tern) -> Option<NodeId> {
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	app.ui.state::<FilterFocus>(host).map(|target| target.0)
}

/// The repository the tab acts on.
fn origin(app: &Tern) -> Option<Origin> {
	app.git.refs.root.clone().map(Origin::repo)
}

/// Esc clears, then leaves the filter. Down moves into the list.
fn wire_filter(app: &mut Tern, input: NodeId, list: NodeId) {
	app.ui
		.on(input, EventKind::KeyDown, move |doc, ev| match ev.key {
			Some(Key::Escape) => {
				ev.prevent();
				ev.stop();
				crate::view::defer(doc, move |app| {
					if app.git.refs.query.is_empty() {
						// Out of the filter: to the list's row, else the focused
						// pane.
						let stop = focusables_in(&app.ui, list).into_iter().find(|&n| {
							app.ui
								.attr(n, "tabindex")
								.and_then(|v| v.text().map(|t| t == "0"))
								== Some(true)
						});
						match stop {
							Some(row) => focus(app, row),
							None => crate::view::stage::focus_grid(app),
						}
					} else {
						clear_filter(app);
					}
				});
			},
			Some(Key::Down) => {
				ev.prevent();
				ev.stop();
				let first = focusables_in(doc, list).first().copied();
				if let Some(first) = first {
					doc.focus(first);
					doc.scroll_into_view(first, ScrollBlock::Nearest);
				}
			},
			_ => {},
		});
}

/// Navigate the list's rows, chips and section titles. Up from the first
/// returns to the filter; the list is one Tab stop ([`rove`]).
fn wire_keys(app: &mut Tern, list: NodeId, input: NodeId) {
	app.ui.set_state(list, TreeNav::default());
	app.ui.set_state(list, Selection::<NodeId>::new());
	app.ui.on(list, EventKind::FocusIn, move |doc, ev| {
		rove(doc, list, Some(ev.target));
	});
	app.ui.on(list, EventKind::KeyDown, move |doc, ev| {
		let Some(key) = ev.key else {
			return;
		};
		if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
			return;
		}
		// Leave activation to the buttons and existing Git shortcuts to
		// the window. Other printable keys can drive type-ahead.
		if matches!(
			key,
			Key::Enter
				| Key::Char(
					'/' | 'j' | 'k' | 'w' | 'c' | 'r' | 'b' | 'v' | 'z' | 'e' | 's' | 'u' | 'x'
				)
		) {
			return;
		}
		let all = focusables_in(doc, list);
		let at = all.iter().position(|&n| n == ev.target);
		if matches!(key, Key::Up) && at == Some(0) {
			doc.focus(input);
			ev.prevent();
			ev.stop();
			return;
		}
		let labels: Vec<String> = all
			.iter()
			.map(|&node| {
				let label = doc
					.children(node)
					.iter()
					.copied()
					.find(|&child| doc.has_class(child, "lbl"))
					.unwrap_or(node);
				doc.text_content(label)
			})
			.collect();
		let rows: Vec<_> = all
			.iter()
			.enumerate()
			.map(|(i, &node)| {
				let depth = doc
					.attr(node, "data-ref-depth")
					.and_then(|v| v.text()?.parse::<usize>().ok())
					.unwrap_or(0);
				let expanded = doc
					.attr(node, "aria-expanded")
					.and_then(|v| v.text().map(|t| t == "true"));
				TreeNavRow {
					depth,
					has_children: expanded.is_some() && doc.has_class(node, "folder"),
					open: expanded == Some(true),
					label: &labels[i],
				}
			})
			.collect();
		let scroller = doc.closest(ev.target, ".ks-sub").unwrap_or(list);
		let driver = TreeDriver {
			root: list,
			scroller,
			stride: doc.zoom_of(list).window(24.0),
			nodes: TreeNodes::Roving(&all),
			keys: &all,
			rows: &rows,
			mode: TreeSelectMode::Cursor,
		};
		let page = driver.page(doc);
		let Some(nav) = doc.state_mut::<TreeNav>(list) else {
			return;
		};
		let action = nav.key(key, &rows, at, page, ev.time);
		let Some(mut selection) = doc.take_state::<Selection<NodeId>>(list) else {
			return;
		};
		selection.retain(|key| all.contains(key));
		if let Some(index) = at {
			selection.set_cursor(all[index]);
		}
		let action = driver.apply(doc, &mut selection, action);
		doc.set_state(list, selection);
		match action {
			TreeNavAction::Move(_) => {},
			TreeNavAction::Fold(_) => {
				if let Some(node) = at.map(|i| all[i])
					&& let Some(key) = doc
						.attr(node, "data-ref-fold")
						.and_then(|v| v.text().map(|t| t.into_owned()))
				{
					crate::view::defer(doc, move |app| {
						app.git.refs.closed.toggle(&key);
						app.git.refs.closed_rev = app.git.refs.closed_rev.wrapping_add(1);
						persist_closed(app);
						sync(app);
					});
				}
			},
			TreeNavAction::Handled => {},
			TreeNavAction::Activate | TreeNavAction::Ignored => return,
		}
		ev.prevent();
		ev.stop();
	});
}

/// The list's buttons in document order, skipping hidden sections and the
/// insides of folded ones.
fn focusables_in(doc: &Document, list: NodeId) -> Vec<NodeId> {
	let mut out = Vec::new();
	let mut stack = vec![list];
	while let Some(node) = stack.pop() {
		let folded = doc.has_class(node, "nav-items") && doc.closest(node, ".collapsed").is_some();
		if folded || doc.has_class(node, "gone") {
			continue;
		}
		if doc.matches(node, "button") {
			out.push(node);
			continue;
		}
		stack.extend(doc.children(node).iter().rev().copied());
	}
	out
}

/// Makes one of the list's buttons its Tab stop (`tabindex="0"`, the
/// others `-1`): `stop`, else the one that was, else the first.
fn rove(doc: &mut Document, list: NodeId, stop: Option<NodeId>) {
	let all = focusables_in(doc, list);
	let stop = stop
		.filter(|s| all.contains(s))
		.or_else(|| {
			all.iter().copied().find(|&n| {
				doc.attr(n, "tabindex")
					.is_some_and(|v| v.text().is_some_and(|t| t == "0"))
			})
		})
		.or_else(|| all.first().copied());
	for n in all {
		let index = if Some(n) == stop { "0" } else { "-1" };
		if !doc
			.attr(n, "tabindex")
			.is_some_and(|v| v.text().is_some_and(|t| t == index))
		{
			doc.set_attr(n, "tabindex", index);
		}
	}
}

/// Focuses `node`, scrolling it into view.
fn focus(app: &mut Tern, node: NodeId) {
	app.ui.focus(node);
	app.ui.scroll_into_view(node, ScrollBlock::Nearest);
}

/// Sets the filter text (a new filter forgets folds made during the last).
fn set_query(app: &mut Tern, text: &str) {
	if app.git.refs.query == text {
		return;
	}
	if text.trim().is_empty() || app.git.refs.query.trim().is_empty() {
		app.git.refs.shut.clear();
		app.git.refs.fold_rev = app.git.refs.fold_rev.wrapping_add(1);
	}
	text.clone_into(&mut app.git.refs.query);
	app.git.refs.query_rev = app.git.refs.query_rev.wrapping_add(1);
	sync(app);
}

/// Types `text` into the filter.
pub fn filter(app: &mut Tern, text: &str) {
	if let Some(input) = input(app) {
		app.ui.set_input_value(input, text);
	}
	set_query(app, text);
}

/// Empties the filter.
fn clear_filter(app: &mut Tern) {
	filter(app, "");
}

/// 1-click Reset action from the status header.
fn reset_status(app: &mut Tern) {
	let Some(root) = app.git.refs.root.clone() else {
		return;
	};
	let origin = Origin::repo(root.clone());
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &root));
	if vis.is_soloing() {
		super::edit_visibility(app, &origin, RefVisibility::clear_solo);
	} else if !app.git.refs.query.trim().is_empty() {
		clear_filter(app);
	} else {
		super::edit_visibility(app, &origin, RefVisibility::reset_filters);
	}
}

/// A click on section `kind`'s title folded (or unfolded) it: persisted,
/// or only for this filter while one is typed.
fn fold(app: &mut Tern, kind: Kind, folded: bool) {
	if app.git.refs.query.trim().is_empty() {
		set_folded(app, kind, folded);
	} else {
		let changed = if folded {
			app.git.refs.shut.insert(kind)
		} else {
			app.git.refs.shut.remove(&kind)
		};
		if changed {
			app.git.refs.fold_rev = app.git.refs.fold_rev.wrapping_add(1);
		}
	}
	sync(app);
}

/// Folds or unfolds section `kind` in this window.
pub fn set_folded(app: &mut Tern, kind: Kind, folded: bool) {
	app.change_chrome(|c| {
		c.refs_folded.retain(|k| k != kind.key());
		if folded {
			c.refs_folded.push(kind.key().to_owned());
		}
	});
}

/// Whether the tab (its filter or list) has keyboard focus.
pub fn has_focus(app: &Tern) -> bool {
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	app.ui
		.focused()
		.is_some_and(|f| app.ui.ancestors(f).any(|a| a == host))
}

/// `/` while the tab has focus: focuses the filter.
pub fn focus_filter(app: &mut Tern) {
	if let Some(input) = input(app) {
		app.ui.focus(input);
	}
}

/// The tab's shape for `state`: the filter, folded kinds and each section
/// (count, on screen, folded).
pub fn state(app: &Tern) -> serde_json::Value {
	let smart_visible = smart_visible_for_app(app);
	let sections: Vec<serde_json::Value> = Kind::ALL
		.into_iter()
		.map(|kind| {
			let shown = section(app, kind, smart_visible.as_ref());
			serde_json::json!({
				"kind": kind.key(),
				"count": shown.count,
				"shown": shown.visible,
				"folded": folded(app, kind),
			})
		})
		.collect();
	serde_json::json!({
		"filter": app.git.refs.query,
		"folded": app.session.window_chrome().refs_folded,
		"sections": sections,
	})
}

/// Whether section `kind` shows folded: persisted, or while filtering only
/// when folded during this filter.
fn folded(app: &Tern, kind: Kind) -> bool {
	if app.git.refs.query.trim().is_empty() {
		app.session
			.window_chrome()
			.refs_folded
			.iter()
			.any(|k| k == kind.key())
	} else {
		app.git.refs.shut.contains(&kind)
	}
}

/// Whether section `kind` is allowed to show given user visibility choices
/// and auto-hide rules for empty optional sections.
fn section_visible(app: &Tern, kind: Kind, empty: bool) -> bool {
	if app.git.refs.root.is_none() {
		return false;
	}
	let git = &app.session.settings.git;
	if !kind.locked_visible() && git.refs_hidden_sections.iter().any(|k| k == kind.key()) {
		return false;
	}
	if !empty {
		return true;
	}
	if !app.git.refs.query.trim().is_empty() {
		return false;
	}
	if !kind.optional() {
		return true;
	}
	if git.refs_shown_sections.iter().any(|k| k == kind.key()) {
		return true;
	}
	!git.refs_hide_empty_sections
}

/// Section `kind`'s primary header action.
fn act(app: &mut Tern, kind: Kind) {
	let Some(origin) = origin(app) else {
		return;
	};
	match kind {
		Kind::Branches => super::toolbar::new_branch(app, &origin),
		Kind::Remotes => super::dialog::open(app, &origin, Form::AddRemote),
		Kind::Tags => {
			let at = app.session.repos.get(&origin.root).and_then(|r| {
				r.sel
					.commit()
					.map(str::to_owned)
					.or_else(|| r.snap.head.oid().map(str::to_owned))
			});
			if let Some(at) = at {
				super::dialog::open(app, &origin, Form::CreateTag { at });
			}
		},
		Kind::Stashes => super::dialog::open(app, &origin, Form::Stash),
		Kind::Worktrees => super::dialog::open(app, &origin, Form::AddWorktree { target: None }),
		Kind::Submodules => super::dialog::open(app, &origin, Form::AddSubmodule),
	}
}

/// Section `kind`'s hover refresh action.
fn refresh_section(app: &mut Tern, kind: Kind) {
	let Some(root) = app.git.refs.root.clone() else {
		return;
	};
	match kind {
		Kind::Remotes => {
			app.session.repos.fetch(&root);
			app.render();
		},
		Kind::Worktrees => {
			app.session.repos.refresh(&root);
			app.render();
		},
		_ => {},
	}
}

/// Right-click context menu on a section header (`Smart Branches`, `Hide/Show
/// all`, `Maximize/Expand`, `Hide empty sections`, and per-section visibility
/// checkboxes with Local locked visible).
fn section_menu(app: &mut Tern, kind: Kind, x: f32, y: f32) {
	let Some(root) = app.git.refs.root.clone() else {
		return;
	};
	let origin = Origin::repo(root.clone());
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &root));
	let mut items = Vec::new();
	if matches!(kind, Kind::Branches | Kind::Remotes | Kind::Tags) {
		let smart_label = if vis.smart_branches {
			tr!("git.menus.disable_smart_branches")
		} else {
			tr!("git.menus.enable_smart_branches")
		};
		let o = origin.clone();
		items.push(
			MenuItem::new(smart_label)
				.lead(Icon::Branch)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::edit_visibility(app, &o, RefVisibility::toggle_smart_branches);
					});
				}),
		);
		items.push(MenuItem::separator());
	}
	if kind.supports_visibility_bulk()
		&& let Some(repo) = app.session.repos.get(&root)
	{
		let soloing = vis.is_soloing();
		let label_kind = kind.label().to_lowercase();
		match kind {
			Kind::Branches => {
				let hideable: Vec<String> = repo
					.snap
					.branches
					.iter()
					.filter(|b| b.remote.is_none() && !b.current)
					.map(Branch::full_name)
					.collect();
				let any_visible =
					!vis.exclude_heads && hideable.iter().any(|r| !vis.is_ref_hidden(r, None, false));
				let any_hidden =
					vis.exclude_heads || hideable.iter().any(|r| vis.is_ref_hidden(r, None, false));
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.hide_all_section", section = &label_kind))
						.lead(Icon::EyeOff)
						.disabled(soloing || !any_visible)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| v.exclude_heads = true);
							});
						}),
				);
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.show_all_section", section = &label_kind))
						.lead(Icon::Eye)
						.disabled(soloing || !any_hidden)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| {
									v.exclude_heads = false;
									v.exclude_refs.retain(|r| !r.starts_with("refs/heads/"));
								});
							});
						}),
				);
			},
			Kind::Remotes => {
				let remote_branches: Vec<(&str, String)> = repo
					.snap
					.branches
					.iter()
					.filter_map(|b| {
						let r = b.remote.as_deref()?;
						(!b.name.ends_with("/HEAD")).then(|| (r, b.full_name()))
					})
					.collect();
				let any_visible = !vis.exclude_remotes
					&& (remote_branches
						.iter()
						.any(|(r, f)| !vis.is_ref_hidden(f, Some(r), false))
						|| repo
							.snap
							.remotes
							.iter()
							.any(|r| !vis.is_remote_hidden(&r.name)));
				let any_hidden = vis.exclude_remotes
					|| !vis.exclude_remotes_by_name.is_empty()
					|| remote_branches
						.iter()
						.any(|(r, f)| vis.is_ref_hidden(f, Some(r), false));
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.hide_all_section", section = &label_kind))
						.lead(Icon::EyeOff)
						.disabled(soloing || !any_visible)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| v.exclude_remotes = true);
							});
						}),
				);
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.show_all_section", section = &label_kind))
						.lead(Icon::Eye)
						.disabled(soloing || !any_hidden)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| {
									v.exclude_remotes = false;
									v.exclude_remotes_by_name.clear();
									v.exclude_refs.retain(|r| !r.starts_with("refs/remotes/"));
								});
							});
						}),
				);
			},
			Kind::Tags => {
				let tag_refs: Vec<String> = repo.snap.tags.iter().map(|t| t.full_name()).collect();
				let any_visible =
					!vis.exclude_tags && tag_refs.iter().any(|r| !vis.is_ref_hidden(r, None, false));
				let any_hidden =
					vis.exclude_tags || tag_refs.iter().any(|r| vis.is_ref_hidden(r, None, false));
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.hide_all_section", section = &label_kind))
						.lead(Icon::EyeOff)
						.disabled(soloing || !any_visible)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| v.exclude_tags = true);
							});
						}),
				);
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.show_all_section", section = &label_kind))
						.lead(Icon::Eye)
						.disabled(soloing || !any_hidden)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| {
									v.exclude_tags = false;
									v.exclude_refs.retain(|r| !r.starts_with("refs/tags/"));
								});
							});
						}),
				);
			},
			Kind::Stashes => {
				let stash_refs: Vec<String> = repo
					.snap
					.stashes
					.iter()
					.map(|s| format!("refs/stash/{}", s.target))
					.collect();
				let any_visible = stash_refs
					.iter()
					.any(|r| !vis.is_ref_hidden(r, None, false));
				let any_hidden = stash_refs.iter().any(|r| vis.is_ref_hidden(r, None, false));
				let (o, refs) = (origin.clone(), stash_refs);
				items.push(
					MenuItem::new(tr!("git.refs.hide_all_section", section = &label_kind))
						.lead(Icon::EyeOff)
						.disabled(soloing || !any_visible)
						.on_click(move |doc| {
							let (o, refs) = (o.clone(), refs.clone());
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| {
									for r in &refs {
										if !v.exclude_refs.iter().any(|x| x == r) {
											v.exclude_refs.push(r.clone());
										}
									}
								});
							});
						}),
				);
				let o = origin.clone();
				items.push(
					MenuItem::new(tr!("git.refs.show_all_section", section = &label_kind))
						.lead(Icon::Eye)
						.disabled(soloing || !any_hidden)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, |v| {
									v.exclude_refs.retain(|r| !r.starts_with("refs/stash/"));
								});
							});
						}),
				);
			},
			Kind::Worktrees | Kind::Submodules => {},
		}
		if vis.is_filtered() {
			let o = origin.clone();
			if vis.is_soloing() {
				items.push(
					MenuItem::new(tr!("git.menus.unsolo_all"))
						.lead(Icon::Eye)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, RefVisibility::clear_solo);
							});
						}),
				);
			} else {
				items.push(
					MenuItem::new(tr!("git.menus.show_all_refs"))
						.lead(Icon::Eye)
						.on_click(move |doc| {
							let o = o.clone();
							crate::view::defer(doc, move |app| {
								super::edit_visibility(app, &o, RefVisibility::reset_filters);
							});
						}),
				);
			}
		}
		items.push(MenuItem::separator());
	}
	if let Some(pin_name) = vis.pinned_display_name() {
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.menus.jump_to_pinned_value", value = pin_name))
				.lead(Icon::Pin)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| super::jump_pinned(app, &o));
				}),
		);
		let o = origin;
		items.push(
			MenuItem::new(tr!("git.menus.unpin_from_left"))
				.lead(Icon::X)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::edit_visibility(app, &o, RefVisibility::unpin);
					});
				}),
		);
		items.push(MenuItem::separator());
	}
	let already_maximized =
		!folded(app, kind) && Kind::ALL.iter().all(|&k| k == kind || folded(app, k));
	items.push(
		MenuItem::new(tr!("git.refs.maximize_section"))
			.lead(Icon::Expand)
			.disabled(already_maximized)
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					for k in Kind::ALL {
						fold(app, k, k != kind);
					}
				});
			}),
	);
	let any_folded = Kind::ALL.iter().any(|&k| folded(app, k));
	items.push(
		MenuItem::new(tr!("git.refs.expand_all_sections"))
			.lead(Icon::Unfold)
			.disabled(!any_folded)
			.on_click(|doc| {
				crate::view::defer(doc, |app| {
					for k in Kind::ALL {
						fold(app, k, false);
					}
				});
			}),
	);
	items.push(MenuItem::separator());
	let hide_empty = app.session.settings.git.refs_hide_empty_sections;
	items.push(
		MenuItem::new(tr!("git.refs.hide_empty_sections"))
			.checked(hide_empty)
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					app.session.settings.git.refs_hide_empty_sections = !hide_empty;
					app.session.save_settings();
					sync(app);
				});
			}),
	);
	items.push(MenuItem::separator());
	let present = chrome(app).present;
	let git = &app.session.settings.git;
	for (index, k) in Kind::ALL.into_iter().enumerate() {
		let locked = k.locked_visible();
		let empty = !present[index];
		let explicitly_hidden = git.refs_hidden_sections.iter().any(|s| s == k.key());
		let explicitly_shown = git.refs_shown_sections.iter().any(|s| s == k.key());
		let shown = if locked {
			true
		} else if explicitly_hidden {
			false
		} else {
			!empty || !k.optional() || explicitly_shown || !git.refs_hide_empty_sections
		};
		items.push(
			MenuItem::new(k.label())
				.checked(shown)
				.disabled(locked)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						let git = &mut app.session.settings.git;
						let key = k.key();
						if shown {
							if !git.refs_hidden_sections.iter().any(|s| s == key) {
								git.refs_hidden_sections.push(key.to_owned());
							}
							git.refs_shown_sections.retain(|s| s != key);
						} else {
							git.refs_hidden_sections.retain(|s| s != key);
							if (k.optional() || empty) && !git.refs_shown_sections.iter().any(|s| s == key)
							{
								git.refs_shown_sections.push(key.to_owned());
							}
						}
						app.session.save_settings();
						sync(app);
					});
				}),
		);
	}
	menus::open_at(app, x, y, items);
}

// ------------------------------------------------------------------ models

/// Matches `text` against `needle` using fuzzy subsequence scoring, returning
/// `(score, runs)` for `.filter-match` rendering.
fn match_text(text: &str, needle: &str) -> Option<(i64, Runs)> {
	if needle.is_empty() {
		return Some((0, vec![(text.to_owned(), false)]));
	}
	let (score, runs) = fuzzy_match_runs(text, needle)?;
	Some((score, runs.into_iter().map(|(s, m)| (s.to_owned(), m)).collect()))
}

/// Projects matched byte runs on `<remote>/<short>` onto `<short>` alone.
fn match_remote_branch(remote: &str, short_name: &str, raw_query: &str) -> Option<(i64, Runs)> {
	if raw_query.is_empty() {
		return Some((0, vec![(short_name.to_owned(), false)]));
	}
	let qualified = parse_qualified_query(raw_query);
	let scoped = qualified
		.remote
		.filter(|r| r.eq_ignore_ascii_case(remote))
		.and_then(|_| match_text(short_name, qualified.needle));
	let full = format!("{remote}/{short_name}");
	let prefix_len = remote.len() + 1;
	let global = fuzzy_match_runs(&full, raw_query).map(|(score, runs)| {
		let mut out = Vec::new();
		let mut offset = 0usize;
		for (slice, matched) in runs {
			let end = offset + slice.len();
			if end > prefix_len {
				let start = prefix_len.saturating_sub(offset);
				let part = &slice[start..];
				if !part.is_empty() {
					out.push((part.to_owned(), matched));
				}
			}
			offset = end;
		}
		if out.is_empty() {
			out.push((short_name.to_owned(), false));
		}
		(score, out)
	});
	match (scoped, global) {
		(Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
		(Some(a), None) => Some(a),
		(None, Some(b)) => Some(b),
		(None, None) => None,
	}
}

/// Splits highlighted `runs` of `dim + leaf` into `(dim_runs, leaf_runs)` at
/// byte offset `split_at`.
fn split_runs(runs: Runs, split_at: usize) -> (Runs, Runs) {
	if split_at == 0 {
		return (Vec::new(), runs);
	}
	let mut left = Vec::new();
	let mut right = Vec::new();
	let mut offset = 0usize;
	for (text, matched) in runs {
		let end = offset + text.len();
		if end <= split_at {
			left.push((text, matched));
		} else if offset >= split_at {
			right.push((text, matched));
		} else {
			let cut = split_at - offset;
			let (a, b) = text.split_at(cut);
			if !a.is_empty() {
				left.push((a.to_owned(), matched));
			}
			if !b.is_empty() {
				right.push((b.to_owned(), matched));
			}
		}
		offset = end;
	}
	(left, right)
}

/// Allocation-free case-insensitive comparison matching `.to_lowercase()`
/// ordering for ASCII and Unicode strings.
fn cmp_ignore_case(a: &str, b: &str) -> Ordering {
	if a.is_ascii() && b.is_ascii() {
		return a
			.bytes()
			.map(|c| c.to_ascii_lowercase())
			.cmp(b.bytes().map(|c| c.to_ascii_lowercase()));
	}
	a.chars()
		.flat_map(char::to_lowercase)
		.cmp(b.chars().flat_map(char::to_lowercase))
}

/// Zero-allocation case-insensitive subsequence check (fast ASCII path,
/// falls back to [`fuzzy_match`] for non-ASCII strings).
fn matches_subseq(haystack: &str, needle: &str) -> bool {
	if needle.is_empty() {
		return true;
	}
	if !haystack.is_ascii() || !needle.is_ascii() {
		return fuzzy_match(haystack, needle).is_some();
	}
	let n = needle.as_bytes();
	let mut qi = 0usize;
	let mut want = n[0].to_ascii_lowercase();
	for &hb in haystack.as_bytes() {
		if hb.to_ascii_lowercase() == want {
			qi += 1;
			if qi == n.len() {
				return true;
			}
			want = n[qi].to_ascii_lowercase();
		}
	}
	false
}

/// Zero-allocation case-insensitive subsequence fuzzy scorer matching
/// [`fuzzy_match`] identically on ASCII inputs, falling back to [`fuzzy_match`]
/// for non-ASCII strings.
fn fuzzy_score(haystack: &str, needle: &str) -> Option<i64> {
	if needle.is_empty() {
		return Some(0);
	}
	if !haystack.is_ascii() || !needle.is_ascii() {
		return fuzzy_match(haystack, needle);
	}
	let n = needle.as_bytes();
	let mut qi = 0usize;
	let mut want = n[0].to_ascii_lowercase();
	let mut last_match: Option<usize> = None;
	let mut streak: u32 = 0;
	let mut score: i64 = 0;
	for (hi, &hb) in haystack.as_bytes().iter().enumerate() {
		if hb.to_ascii_lowercase() == want {
			streak = if last_match == Some(hi.wrapping_sub(1)) {
				streak + 1
			} else {
				1
			};
			score += 1i64 << (streak - 1).min(30);
			last_match = Some(hi);
			qi += 1;
			if qi == n.len() {
				return Some(score);
			}
			want = n[qi].to_ascii_lowercase();
		}
	}
	None
}

/// Zero-allocation scorer for `"{remote}/{short_name}"` against `needle` on
/// ASCII inputs (avoids `format!` and `Vec` allocations per remote branch).
fn fuzzy_score_joined(remote: &str, short_name: &str, needle: &str) -> Option<i64> {
	if needle.is_empty() {
		return Some(0);
	}
	if !remote.is_ascii() || !short_name.is_ascii() || !needle.is_ascii() {
		let full = format!("{remote}/{short_name}");
		return fuzzy_match(&full, needle);
	}
	let n = needle.as_bytes();
	let mut qi = 0usize;
	let mut want = n[0].to_ascii_lowercase();
	let mut last_match: Option<usize> = None;
	let mut streak: u32 = 0;
	let mut score: i64 = 0;
	for (hi, hb) in remote
		.bytes()
		.chain(std::iter::once(b'/'))
		.chain(short_name.bytes())
		.enumerate()
	{
		if hb.to_ascii_lowercase() == want {
			streak = if last_match == Some(hi.wrapping_sub(1)) {
				streak + 1
			} else {
				1
			};
			score += 1i64 << (streak - 1).min(30);
			last_match = Some(hi);
			qi += 1;
			if qi == n.len() {
				return Some(score);
			}
			want = n[qi].to_ascii_lowercase();
		}
	}
	None
}

/// Score-only remote branch matcher (avoids allocating highlight `Runs` for
/// collapsed remotes, truncated rows, and status counts).
fn score_remote_branch(remote: &str, short_name: &str, raw_query: &str) -> Option<i64> {
	if raw_query.is_empty() {
		return Some(0);
	}
	let qualified = parse_qualified_query(raw_query);
	let scoped = qualified
		.remote
		.filter(|r| r.eq_ignore_ascii_case(remote))
		.and_then(|_| fuzzy_score(short_name, qualified.needle));
	let global = fuzzy_score_joined(remote, short_name, raw_query);
	match (scoped, global) {
		(Some(a), Some(b)) => Some(a.max(b)),
		(Some(a), None) => Some(a),
		(None, Some(b)) => Some(b),
		(None, None) => None,
	}
}

/// Boolean-only remote branch matcher for status counts (zero heap allocations
/// on ASCII inputs).
fn matches_remote_branch(remote: &str, short_name: &str, raw_query: &str) -> bool {
	if raw_query.is_empty() {
		return true;
	}
	let qualified = parse_qualified_query(raw_query);
	if qualified
		.remote
		.is_some_and(|r| r.eq_ignore_ascii_case(remote))
		&& matches_subseq(short_name, qualified.needle)
	{
		return true;
	}
	fuzzy_score_joined(remote, short_name, raw_query).is_some()
}

/// In Smart Branches mode, derives the active soloed ref names from the
/// labels attached to the walked commits so rows and status counts reflect
/// what is shown in the commit graph.
pub(super) fn smart_visible_refs(snap: &Snapshot, vis: &RefVisibility) -> Option<HashSet<String>> {
	vis.smart_branches.then(|| {
		let mut set = HashSet::default();
		for c in &snap.commits {
			for r in &c.refs {
				if r.kind == RefKind::Branch {
					if r.local {
						set.insert(format!("refs/heads/{}", r.name));
					}
					for rem in &r.remotes {
						set.insert(format!("refs/remotes/{rem}/{}", r.name));
					}
				}
			}
		}
		set
	})
}

/// Computes [`smart_visible_refs`] once for the currently followed repository.
fn smart_visible_for_app(app: &Tern) -> Option<HashSet<String>> {
	let root = app.git.refs.root.as_ref()?;
	let repo = app.session.repos.get(root)?;
	smart_visible_refs(&repo.snap, &repo.visibility)
}

/// Computes the compact Viewing / Filtering / Soloing status bar counts.
fn status_bar(app: &Tern, smart_visible: Option<&HashSet<String>>) -> StatusBar {
	let Some(root) = app.git.refs.root.as_ref() else {
		return StatusBar { mode: StatusMode::Viewing, visible: 0, total: 0 };
	};
	let Some(repo) = app.session.repos.get(root) else {
		return StatusBar { mode: StatusMode::Viewing, visible: 0, total: 0 };
	};
	let snap = &repo.snap;
	let vis = &repo.visibility;
	let is_soloing = vis.is_soloing();
	let vis_filtered = vis.is_filtered();
	let q = app.git.refs.query.trim();
	let is_filtering = !q.is_empty();
	let mode = if is_soloing {
		StatusMode::Soloing
	} else if is_filtering {
		StatusMode::Filtering
	} else {
		StatusMode::Viewing
	};
	let mut total = 0usize;
	let mut visible = 0usize;
	if matches!(&snap.head, Head::Detached { .. }) {
		total += 1;
		let in_graph = if vis_filtered {
			let head_soloed = vis.is_ref_soloed("HEAD", None) || vis.smart_branches;
			ref_visible_in_graph(is_soloing, head_soloed, false)
		} else {
			true
		};
		if in_graph && (!is_filtering || matches_subseq("HEAD", q)) {
			visible += 1;
		}
	}
	for b in &snap.branches {
		if b.remote.is_none() {
			total += 1;
			let in_graph = if vis_filtered {
				let full = b.full_name();
				let is_soloed = vis.is_ref_soloed(&full, None)
					|| smart_visible.is_some_and(|set| set.contains(&full));
				let is_hidden = vis.is_ref_hidden(&full, None, b.current);
				ref_visible_in_graph(is_soloing, is_soloed, is_hidden)
			} else {
				true
			};
			if in_graph && (!is_filtering || matches_subseq(&b.name, q)) {
				visible += 1;
			}
		} else if let Some(remote) = b.remote.as_deref()
			&& !b.name.ends_with("/HEAD")
		{
			total += 1;
			let in_graph = if vis_filtered {
				let full = b.full_name();
				let is_soloed = vis.is_ref_soloed(&full, Some(remote))
					|| smart_visible.is_some_and(|set| set.contains(&full));
				let is_hidden = vis.is_ref_hidden(&full, Some(remote), false);
				ref_visible_in_graph(is_soloing, is_soloed, is_hidden)
			} else {
				true
			};
			if in_graph && (!is_filtering || matches_remote_branch(remote, b.short(), q)) {
				visible += 1;
			}
		}
	}
	for t in &snap.tags {
		total += 1;
		let in_graph = if vis_filtered {
			let full = t.full_name();
			ref_visible_in_graph(
				is_soloing,
				vis.is_ref_soloed(&full, None),
				vis.is_ref_hidden(&full, None, false),
			)
		} else {
			true
		};
		if in_graph && (!is_filtering || matches_subseq(&t.name, q)) {
			visible += 1;
		}
	}
	for s in &snap.stashes {
		total += 1;
		let in_graph = if vis_filtered {
			let full = format!("refs/stash/{}", s.target);
			ref_visible_in_graph(is_soloing, false, vis.is_ref_hidden(&full, None, false))
		} else {
			true
		};
		if in_graph && (!is_filtering || matches_subseq(stash_label_str(&s.message), q)) {
			visible += 1;
		}
	}
	StatusBar { mode, visible, total }
}

/// Section `kind` for the followed repository and filter.
fn section(app: &Tern, kind: Kind, smart_visible: Option<&HashSet<String>>) -> Section {
	let Some(root) = app.git.refs.root.as_ref() else {
		let content = match kind {
			Kind::Remotes => Content::Remotes(Vec::new()),
			Kind::Tags => Content::Chips(Vec::new()),
			_ => Content::Rows(Vec::new()),
		};
		return Section { count: 0, visible: false, content };
	};
	let Some(repo) = app.session.repos.get(root) else {
		let content = match kind {
			Kind::Remotes => Content::Remotes(Vec::new()),
			Kind::Tags => Content::Chips(Vec::new()),
			_ => Content::Rows(Vec::new()),
		};
		return Section { count: 0, visible: false, content };
	};
	let snap = &repo.snap;
	let vis = &repo.visibility;
	let is_soloing = vis.is_soloing();
	let branch_soloed = |b: &Branch| -> bool {
		let full = b.full_name();
		vis.is_ref_soloed(&full, b.remote.as_deref())
			|| smart_visible.is_some_and(|set| set.contains(&full))
	};
	let q = app.git.refs.query.trim();
	let filtering = !q.is_empty();
	let mut closed = app.git.refs.closed.probe();
	let (count, content) = match kind {
		Kind::Branches => {
			let current = snap.head.branch();
			let mut rows = Vec::new();
			let mut total_hits = 0usize;
			// Pin Detached HEAD first at depth 0.
			if let Head::Detached { oid } = &snap.head {
				let head_runs = if filtering {
					match_text("HEAD", q).map(|(_, runs)| runs)
				} else {
					Some(vec![(String::from("HEAD"), false)])
				};
				if let Some(runs) = head_runs {
					total_hits += 1;
					let is_soloed = vis.is_ref_soloed("HEAD", None) || vis.smart_branches;
					let slot1 = slot1_icon(Slot1State {
						is_left_panel_soloing: is_soloing,
						is_soloed,
						is_checked_out: true,
						..Default::default()
					});
					rows.push(Row {
						item: Item::DetachedHead { target: oid.clone() },
						dim_runs: Vec::new(),
						label_runs: runs,
						depth: 0,
						in_remote: false,
						meta: Meta::Text(short(oid).to_owned()),
						cur: true,
						selected: false,
						hidden: false,
						dimmed: !is_soloed && is_soloing,
						soloed: is_soloed,
						pinned: vis.is_pinned("HEAD"),
						slot1,
						vis_key: Some(String::from("HEAD")),
						worktree_badge: WorktreeBadge::None,
						actionable: true,
					});
				}
			}
			let matched_locals: Vec<(&Branch, i64)> = if filtering {
				snap
					.branches
					.iter()
					.filter(|b| b.remote.is_none())
					.filter_map(|b| fuzzy_score(&b.name, q).map(|score| (b, score)))
					.collect()
			} else {
				snap
					.branches
					.iter()
					.filter(|b| b.remote.is_none())
					.map(|b| (b, 0_i64))
					.collect()
			};
			let local_refs: Vec<&(&Branch, i64)> = matched_locals.iter().collect();
			total_hits += local_refs.len();
			let selected_branches = &app.git.refs.selected_branches;
			let score_fn = |entry: &(&Branch, i64)| entry.1;
			let hidden = tree(
				&local_refs,
				|entry| entry.0.name.as_str(),
				|entry| current == Some(entry.0.name.as_str()),
				|entry| {
					let b = entry.0;
					let full = b.full_name();
					(vis.is_ref_hidden(&full, None, b.current), branch_soloed(b))
				},
				filtering.then_some(&score_fn as &dyn Fn(&(&Branch, i64)) -> i64),
				is_soloing,
				"b:",
				0,
				&mut closed,
				filtering,
				limit(app, "b:"),
				&mut rows,
				&|entry, label, depth| {
					let b = entry.0;
					let is_cur = current == Some(b.name.as_str());
					let full = b.full_name();
					let is_hidden = !is_cur && vis.is_ref_hidden(&full, None, is_cur);
					let is_soloed = branch_soloed(b);
					let slot1 = slot1_icon(Slot1State {
						is_left_panel_soloing: is_soloing,
						is_soloed,
						is_checked_out: is_cur,
						is_hidden,
						..Default::default()
					});
					let label_runs = if filtering {
						let (_, full_runs) =
							match_text(&b.name, q).unwrap_or_else(|| (0, vec![(b.name.clone(), false)]));
						let prefix_len = b.name.len().saturating_sub(label.len());
						split_runs(full_runs, prefix_len).1
					} else {
						vec![(label, false)]
					};
					Row {
						item: Item::Branch { name: b.name.clone(), target: b.target.clone() },
						dim_runs: Vec::new(),
						label_runs,
						depth,
						in_remote: false,
						meta: if b.gone {
							Meta::Gone
						} else if b.ahead > 0 || b.behind > 0 {
							Meta::AheadBehind(b.ahead, b.behind)
						} else {
							Meta::None
						},
						cur: is_cur,
						selected: selected_branches.contains(&b.name),
						hidden: !is_soloing && is_hidden,
						dimmed: !is_soloed && (is_soloing || is_hidden),
						soloed: is_soloed,
						pinned: vis.is_pinned(&full),
						slot1,
						vis_key: Some(full),
						worktree_badge: WorktreeBadge::None,
						actionable: true,
					}
				},
			);
			if hidden > 0 {
				rows.push(more_row(String::from("b:"), hidden, 0, false));
			}
			(total_hits, Content::Rows(rows))
		},
		Kind::Remotes => {
			let mut remotes = Vec::new();
			let mut count = 0;
			for remote in &snap.remotes {
				let mut list: Vec<(&Branch, i64)> = if filtering {
					snap
						.branches
						.iter()
						.filter(|b| {
							b.remote.as_deref() == Some(&remote.name) && !b.name.ends_with("/HEAD")
						})
						.filter_map(|b| {
							score_remote_branch(&remote.name, b.short(), q).map(|score| (b, score))
						})
						.collect()
				} else {
					snap
						.branches
						.iter()
						.filter(|b| {
							b.remote.as_deref() == Some(&remote.name) && !b.name.ends_with("/HEAD")
						})
						.map(|b| (b, 0_i64))
						.collect()
				};
				if list.is_empty() && filtering {
					continue;
				}
				let total = list.len();
				count += total;
				let remote_hidden = vis.is_remote_hidden(&remote.name);
				let remote_soloed = vis.is_remote_soloed(&remote.name);
				let remote_slot1 = slot1_icon(Slot1State {
					is_left_panel_soloing: is_soloing,
					is_soloed: remote_soloed,
					is_hidden: remote_hidden,
					..Default::default()
				});
				// Auto-expand matching remotes when filtering.
				let is_closed = !filtering && closed.is_closed(&["r:", &remote.name]);
				let rows = if is_closed {
					Vec::new()
				} else {
					let key = format!("r:{}", remote.name);
					least(&mut list, limit(app, &key), |a, b| {
						if filtering {
							b.1.cmp(&a.1)
								.then_with(|| cmp_ignore_case(a.0.short(), b.0.short()))
						} else {
							cmp_ignore_case(a.0.short(), b.0.short())
						}
					});
					let mut rows: Vec<Row> = list
						.into_iter()
						.map(|(b, _)| {
							let name = b.short();
							let split_at = name.rfind('/').map_or(0, |i| i + 1);
							let (dim_runs, label_runs) = if filtering {
								let (_, runs) = match_remote_branch(&remote.name, name, q)
									.unwrap_or_else(|| (0, vec![(name.to_owned(), false)]));
								split_runs(runs, split_at)
							} else if split_at > 0 {
								(vec![(name[..split_at].to_owned(), false)], vec![(
									name[split_at..].to_owned(),
									false,
								)])
							} else {
								(Vec::new(), vec![(name.to_owned(), false)])
							};
							let full = b.full_name();
							let is_hidden = vis.exclude_refs.iter().any(|r| r == &full);
							let is_soloed = vis.solo_refs.iter().any(|r| r == &full)
								|| smart_visible
									.as_ref()
									.is_some_and(|set| set.contains(&full));
							let slot1 = slot1_icon(Slot1State {
								is_left_panel_soloing: is_soloing,
								is_parent_hidden: remote_hidden,
								is_parent_soloed: remote_soloed,
								is_soloed,
								is_hidden,
								..Default::default()
							});
							let effective_soloed = is_soloed || remote_soloed;
							let effective_hidden = is_hidden || remote_hidden;
							Row {
								item: Item::Remote {
									remote: remote.name.clone(),
									name:   name.to_owned(),
									target: b.target.clone(),
								},
								dim_runs,
								label_runs,
								depth: 0,
								in_remote: true,
								meta: Meta::None,
								cur: false,
								selected: false,
								hidden: !is_soloing && effective_hidden,
								dimmed: !effective_soloed && (is_soloing || effective_hidden),
								soloed: effective_soloed,
								pinned: vis.is_pinned(&full),
								slot1,
								vis_key: Some(full),
								worktree_badge: WorktreeBadge::None,
								actionable: true,
							}
						})
						.collect();
					if total > rows.len() {
						rows.push(more_row(key, total - rows.len(), 0, true));
					}
					rows
				};
				remotes.push(Remote {
					name: remote.name.clone(),
					count: total,
					closed: is_closed,
					slot1: remote_slot1,
					hidden: !is_soloing && remote_hidden,
					dimmed: !remote_soloed && (is_soloing || remote_hidden),
					soloed: remote_soloed,
					rows,
				});
			}
			(count, Content::Remotes(remotes))
		},
		Kind::Tags => {
			let newest = snap
				.tags
				.iter()
				.min_by(|a, b| version_cmp(&b.name, &a.name))
				.map(|t| t.name.as_str());
			let mut tags: Vec<(_, i64)> = if filtering {
				snap
					.tags
					.iter()
					.filter_map(|t| fuzzy_score(&t.name, q).map(|score| (t, score)))
					.collect()
			} else {
				snap.tags.iter().map(|t| (t, 0_i64)).collect()
			};
			let total = tags.len();
			least(&mut tags, limit(app, "t:"), |a, b| {
				if filtering {
					b.1.cmp(&a.1)
						.then_with(|| version_cmp(&b.0.name, &a.0.name))
				} else {
					version_cmp(&b.0.name, &a.0.name)
				}
			});
			let mut chips: Vec<Chip> = tags
				.into_iter()
				.map(|(t, _)| {
					let label_runs = if filtering {
						match_text(&t.name, q)
							.map_or_else(|| vec![(t.name.clone(), false)], |(_, runs)| runs)
					} else {
						vec![(t.name.clone(), false)]
					};
					let full = t.full_name();
					let is_hidden = vis.is_ref_hidden(&full, None, false);
					let is_soloed = vis.is_ref_soloed(&full, None);
					Chip {
						item: Item::Tag { name: t.name.clone(), target: t.target.clone() },
						label_runs,
						title: format!("{} · {}", t.name, short(&t.target)),
						latest: newest == Some(t.name.as_str()),
						hidden: !is_soloing && is_hidden,
						dimmed: !is_soloed && (is_soloing || is_hidden),
						soloed: is_soloed,
					}
				})
				.collect();
			if total > chips.len() {
				let label = more_label(total - chips.len());
				chips.push(Chip {
					item:       Item::More { key: String::from("t:") },
					title:      label.clone(),
					label_runs: vec![(label, false)],
					latest:     false,
					hidden:     false,
					dimmed:     false,
					soloed:     false,
				});
			}
			(total, Content::Chips(chips))
		},
		Kind::Stashes => {
			let now = fmt::now();
			let selected_stashes = &app.git.refs.selected_stashes;
			let mut matched: Vec<(_, i64)> = if filtering {
				snap
					.stashes
					.iter()
					.filter_map(|s| {
						let label = stash_label_str(&s.message);
						fuzzy_score(label, q).map(|score| (s, score))
					})
					.collect()
			} else {
				snap.stashes.iter().map(|s| (s, 0_i64)).collect()
			};
			if filtering {
				matched.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.index.cmp(&b.0.index)));
			}
			let rows: Vec<Row> = matched
				.into_iter()
				.map(|(s, _)| {
					let label = stash_label_str(&s.message);
					let label_runs = if filtering {
						match_text(label, q)
							.map_or_else(|| vec![(label.to_owned(), false)], |(_, runs)| runs)
					} else {
						vec![(label.to_owned(), false)]
					};
					let full = format!("refs/stash/{}", s.target);
					let is_hidden = vis.is_ref_hidden(&full, None, false);
					let slot1 =
						slot1_icon(Slot1State { can_be_hidden: false, is_hidden, ..Default::default() });
					Row {
						item: Item::Stash { index: s.index, target: s.target.clone() },
						dim_runs: Vec::new(),
						label_runs,
						depth: 0,
						in_remote: false,
						meta: Meta::Text(stencil_time::ago(now, s.time, stencil_time::Format::COMPACT)),
						cur: false,
						selected: selected_stashes.contains(&s.target),
						hidden: !is_soloing && is_hidden,
						dimmed: is_soloing || is_hidden,
						soloed: false,
						pinned: false,
						slot1,
						vis_key: None,
						worktree_badge: WorktreeBadge::None,
						actionable: true,
					}
				})
				.collect();
			(rows.len(), Content::Rows(rows))
		},
		Kind::Worktrees => {
			let rows: Vec<Row> = snap
				.worktrees
				.iter()
				.filter_map(|w| {
					let label_runs = if filtering {
						if matches_subseq(&w.name, q) {
							match_text(&w.name, q)
								.map_or_else(|| vec![(w.name.clone(), false)], |(_, runs)| runs)
						} else if w.branch.as_deref().is_some_and(|b| matches_subseq(b, q)) {
							vec![(w.name.clone(), false)]
						} else {
							return None;
						}
					} else {
						vec![(w.name.clone(), false)]
					};
					let removing = repo.removing_worktree(&w.path);
					let badge = if removing {
						WorktreeBadge::Deleting
					} else if w.prunable {
						WorktreeBadge::Prunable
					} else if w.locked {
						WorktreeBadge::Locked(w.locked_reason.clone())
					} else {
						WorktreeBadge::None
					};
					Some(Row {
						item: Item::Worktree {
							path:   w.path.clone(),
							kind:   w.kind,
							branch: w.branch.clone(),
						},
						dim_runs: Vec::new(),
						label_runs,
						depth: 0,
						in_remote: false,
						meta: Meta::Worktree {
							branch:   w.branch.clone(),
							changes:  w.changes,
							deleting: removing,
						},
						cur: false,
						selected: false,
						hidden: false,
						dimmed: removing,
						soloed: false,
						pinned: false,
						slot1: slot1_icon(Slot1State { can_be_hidden: false, ..Default::default() }),
						vis_key: None,
						worktree_badge: badge,
						actionable: true,
					})
				})
				.collect();
			(rows.len(), Content::Rows(rows))
		},
		Kind::Submodules => {
			let rows: Vec<Row> = snap
				.submodules
				.iter()
				.filter_map(|s| {
					let label_runs = if filtering {
						if !matches_subseq(&s.path, q) {
							return None;
						}
						match_text(&s.path, q)?.1
					} else {
						vec![(s.path.clone(), false)]
					};
					let status = s.detailed_status();
					let slot1 = slot1_icon(Slot1State {
						submodule: Some(status),
						can_be_hidden: false,
						..Default::default()
					});
					Some(Row {
						item: Item::Submodule { path: s.path.clone() },
						dim_runs: Vec::new(),
						label_runs,
						depth: 0,
						in_remote: false,
						meta: Meta::Text(
							match s.state {
								SubmoduleState::Current => std::borrow::Cow::Borrowed(short(&s.oid)),
								SubmoduleState::Uninitialized => tr!("git.refs.not_initialized"),
								SubmoduleState::Modified => tr!("git.refs.modified"),
								SubmoduleState::Conflicted => tr!("git.refs.conflicted"),
							}
							.into_owned(),
						),
						cur: false,
						selected: false,
						hidden: false,
						dimmed: false,
						soloed: false,
						pinned: false,
						slot1,
						vis_key: None,
						worktree_badge: WorktreeBadge::None,
						actionable: true,
					})
				})
				.collect();
			(rows.len(), Content::Rows(rows))
		},
	};
	let visible = section_visible(app, kind, content.is_empty());
	Section { count, visible, content }
}

/// A stash message without git's `On <branch>: ` prefix, or `WIP on
/// <branch>: <sha> ` for a stash without a message (borrowed slice).
fn stash_label_str(message: &str) -> &str {
	let Some((head, rest)) = message
		.split_once(": ")
		.filter(|(_, rest)| !rest.is_empty())
	else {
		return message;
	};
	if head.starts_with("On ") {
		return rest;
	}
	if !head.starts_with("WIP on ") {
		return message;
	}
	rest
		.split_once(' ')
		.filter(|(sha, subject)| {
			sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) && !subject.is_empty()
		})
		.map_or(rest, |(_, subject)| subject)
}

#[cfg(test)]
fn stash_label(message: &str) -> String {
	stash_label_str(message).to_owned()
}

/// Version-aware name order: digit runs compare as numbers, and a
/// pre-release (`v1.0.0-rc1`) sorts before its release (`v1.0.0`).
fn version_cmp(a: &str, b: &str) -> Ordering {
	let (mut x, mut y) = (a, b);
	loop {
		match (x.is_empty(), y.is_empty()) {
			(true, true) => return Ordering::Equal,
			(true, false) => {
				return if y.starts_with('-') {
					Ordering::Greater
				} else {
					Ordering::Less
				};
			},
			(false, true) => {
				return if x.starts_with('-') {
					Ordering::Less
				} else {
					Ordering::Greater
				};
			},
			(false, false) => {},
		}
		let run = |s: &str| {
			let digit = s.starts_with(|c: char| c.is_ascii_digit());
			let end = s
				.find(|c: char| c.is_ascii_digit() != digit)
				.unwrap_or(s.len());
			(digit, end)
		};
		let ((dx, ex), (dy, ey)) = (run(x), run(y));
		let (rx, ry) = (&x[..ex], &y[..ey]);
		let ord = if dx && dy {
			let (tx, ty) = (rx.trim_start_matches('0'), ry.trim_start_matches('0'));
			tx.len().cmp(&ty.len()).then_with(|| tx.cmp(ty))
		} else {
			rx.cmp(ry)
		};
		if ord != Ordering::Equal {
			return ord;
		}
		x = &x[ex..];
		y = &y[ey..];
	}
}

/// Rows list `key` shows: [`PAGE`] for its first page and each one its
/// `+N more` row opened.
fn limit(app: &Tern, key: &str) -> usize {
	PAGE * (1 + app.git.refs.more.get(key).copied().unwrap_or(0))
}

/// The `+N more` row ending list `key`, `hidden` refs past it.
fn more_row(key: String, hidden: usize, depth: u8, in_remote: bool) -> Row {
	Row {
		item: Item::More { key },
		dim_runs: Vec::new(),
		label_runs: vec![(more_label(hidden), false)],
		depth,
		in_remote,
		meta: Meta::None,
		cur: false,
		selected: false,
		hidden: false,
		dimmed: false,
		soloed: false,
		pinned: false,
		slot1: Slot1Icon::None,
		vis_key: None,
		worktree_badge: WorktreeBadge::None,
		actionable: false,
	}
}

/// The `+N more` label of an entry showing `hidden` refs past a page.
pub(super) fn more_label(hidden: usize) -> String {
	tr!("git.refs.count_more", count = hidden)
}

/// Keeps the first `n` of `items` in `cmp` order, sorted, without sorting
/// the rest.
pub(super) fn least<T>(items: &mut Vec<T>, n: usize, mut cmp: impl FnMut(&T, &T) -> Ordering) {
	if items.len() > n {
		items.select_nth_unstable_by(n, &mut cmp);
		items.truncate(n);
	}
	items.sort_by(cmp);
}

/// Returns the inclusive slice of items between `anchor` and `target` in
/// `order`.
fn range_between(order: &[String], anchor: Option<&str>, target: &str) -> Vec<String> {
	let Some(t_idx) = order.iter().position(|x| x == target) else {
		return vec![target.to_owned()];
	};
	let Some(a_idx) = anchor.and_then(|a| order.iter().position(|x| x == a)) else {
		return vec![target.to_owned()];
	};
	let (lo, hi) = if a_idx <= t_idx {
		(a_idx, t_idx)
	} else {
		(t_idx, a_idx)
	};
	order[lo..=hi].to_vec()
}

/// Appends `items` as a folder tree on `/` until `out` holds `limit` rows:
/// folders keyed `prefix + path`, leaves built by `leaf(item, label, depth)`.
/// When `expand_all` is true (active filter), all matching folders auto-expand.
/// When `score_of` is `Some`, sibling leaves and folders at each level are
/// ordered by descending max descendant score. Collapsed parent folders inherit
/// `cur = true` when a descendant is checked out.
fn tree<T>(
	items: &[&T],
	name: fn(&T) -> &str,
	is_cur: impl Fn(&T) -> bool,
	vis_of: impl Fn(&T) -> (bool, bool),
	score_of: Option<&dyn Fn(&T) -> i64>,
	is_soloing: bool,
	prefix: &str,
	depth: u8,
	closed: &mut Probe<'_>,
	expand_all: bool,
	limit: usize,
	out: &mut Vec<Row>,
	leaf: &dyn Fn(&T, String, u8) -> Row,
) -> usize {
	let mut sorted: Vec<&T> = items.to_vec();
	sorted.sort_by(|a, b| name(a).cmp(name(b)));
	nest(
		&sorted, name, &is_cur, &vis_of, score_of, is_soloing, prefix, "", depth, closed, expand_all,
		limit, out, leaf,
	)
}

/// One sibling entry at a single level of [`nest`].
enum Sibling<'a, T> {
	Leaf { item: &'a T, label: &'a str, score: i64 },
	Folder { folder: &'a str, sub: String, group: &'a [&'a T], score: i64 },
}

impl<T> Sibling<'_, T> {
	const fn score(&self) -> i64 {
		match self {
			Self::Leaf { score, .. } | Self::Folder { score, .. } => *score,
		}
	}

	const fn len(&self) -> usize {
		match self {
			Self::Leaf { .. } => 1,
			Self::Folder { group, .. } => group.len(),
		}
	}
}

/// One level of [`tree`]: names under `path` (a folder path ending in `/`
/// or empty) until `out` holds `limit` rows. Returns how many items the
/// limit left out.
fn nest<T>(
	items: &[&T],
	name: fn(&T) -> &str,
	is_cur: &dyn Fn(&T) -> bool,
	vis_of: &dyn Fn(&T) -> (bool, bool),
	score_of: Option<&dyn Fn(&T) -> i64>,
	is_soloing: bool,
	prefix: &str,
	path: &str,
	depth: u8,
	closed: &mut Probe<'_>,
	expand_all: bool,
	limit: usize,
	out: &mut Vec<Row>,
	leaf: &dyn Fn(&T, String, u8) -> Row,
) -> usize {
	let mut siblings = Vec::new();
	let mut i = 0;
	while i < items.len() {
		let rest = &name(items[i])[path.len()..];
		match rest.split_once('/') {
			None => {
				let score = score_of.map_or(0, |f| f(items[i]));
				siblings.push(Sibling::Leaf { item: items[i], label: rest, score });
				i += 1;
			},
			Some((folder, _)) => {
				let sub = format!("{path}{folder}/");
				let end = items[i..]
					.iter()
					.position(|t| !name(t).starts_with(&sub))
					.map_or(items.len(), |n| i + n);
				let group = &items[i..end];
				let score = score_of.map_or(0, |f| group.iter().map(|t| f(*t)).max().unwrap_or(0));
				siblings.push(Sibling::Folder { folder, sub, group, score });
				i = end;
			},
		}
	}
	if score_of.is_some() {
		siblings.sort_by_key(|s| std::cmp::Reverse(s.score()));
	}
	let mut hidden = 0;
	for (idx, sibling) in siblings.iter().enumerate() {
		if out.len() >= limit {
			hidden += siblings[idx..].iter().map(Sibling::len).sum::<usize>();
			return hidden;
		}
		match sibling {
			Sibling::Leaf { item, label, .. } => {
				out.push(leaf(item, (*label).to_owned(), depth));
			},
			Sibling::Folder { folder, sub, group, .. } => {
				let is_closed = !expand_all && closed.is_closed(&[prefix, path, folder]);
				let key = if expand_all {
					format!("{prefix}{path}{folder}")
				} else {
					closed.key().to_owned()
				};
				let contains_cur = group.iter().any(|t| is_cur(t));
				let all_soloed = !group.is_empty() && group.iter().all(|t| vis_of(t).1);
				let non_cur_count = group.iter().filter(|t| !is_cur(t)).count();
				let all_hidden = non_cur_count > 0 && group.iter().all(|t| is_cur(t) || vis_of(t).0);
				let slot1 = slot1_icon(Slot1State {
					is_left_panel_soloing: is_soloing,
					is_soloed: all_soloed,
					is_checked_out: is_closed && contains_cur,
					is_hidden: all_hidden,
					can_be_hidden: non_cur_count > 0,
					..Default::default()
				});
				let vis_key = format!("f:{key}");
				let actionable = key.starts_with("b:");
				out.push(Row {
					item: Item::Folder { key, closed: is_closed },
					dim_runs: Vec::new(),
					label_runs: vec![((*folder).to_owned(), false)],
					depth,
					in_remote: false,
					meta: Meta::Text(group.len().to_string()),
					cur: is_closed && contains_cur,
					selected: false,
					hidden: !is_soloing && all_hidden,
					dimmed: !all_soloed && (is_soloing || all_hidden),
					soloed: all_soloed,
					pinned: false,
					slot1,
					vis_key: Some(vis_key),
					worktree_badge: WorktreeBadge::None,
					actionable,
				});
				if !is_closed {
					hidden += nest(
						group,
						name,
						is_cur,
						vis_of,
						score_of,
						is_soloing,
						prefix,
						sub,
						depth + 1,
						closed,
						expand_all,
						limit,
						out,
						leaf,
					);
				}
			},
		}
	}
	hidden
}

/// Foot state and which kinds have anything.
fn chrome(app: &Tern) -> Chrome {
	let Some(repo) = app
		.git
		.refs
		.root
		.as_ref()
		.and_then(|root| app.session.repos.get(root))
	else {
		return Chrome { commits: (0, false), card: None, op: None, present: [false; 6] };
	};
	let snap = &repo.snap;
	let current = snap.branches.iter().find(|b| b.current);
	let (head, detached) = match &snap.head {
		Head::Branch { name, .. } => (name.clone(), false),
		Head::Detached { oid } => (short(oid).to_owned(), true),
	};
	let present = [
		snap.branches.iter().any(|b| b.remote.is_none()),
		!snap.remotes.is_empty(),
		!snap.tags.is_empty(),
		!snap.stashes.is_empty(),
		!snap.worktrees.is_empty(),
		!snap.submodules.is_empty(),
	];
	Chrome {
		commits: (snap.commits.len(), snap.has_more),
		card: Some(Card {
			head,
			detached,
			upstream: current.and_then(|b| b.upstream.clone()),
			ab: current.map_or_default(|b| (b.ahead, b.behind)),
			running: repo.running.iter().map(|p| p.label.clone()).collect(),
			fetched: repo.last_fetch,
			loading: !repo.ready,
		}),
		op: snap.operation.clone(),
		present,
	}
}

/// Marks explicitly shown or explicitly hidden sections as suppressed from
/// [`fold_line`] so only auto-hidden empty sections appear there.
fn fold_line_present(
	present: [bool; 6],
	shown_sections: &[String],
	hidden_sections: &[String],
) -> [bool; 6] {
	let mut mask = present;
	for (i, kind) in Kind::ALL.into_iter().enumerate() {
		let key = kind.key();
		if shown_sections.iter().any(|s| s == key)
			|| (!kind.locked_visible() && hidden_sections.iter().any(|s| s == key))
		{
			mask[i] = true;
		}
	}
	mask
}

/// `No stashes, worktrees or submodules` for the kinds without `present`.
fn fold_line(present: [bool; 6]) -> String {
	let empty: Vec<String> = Kind::ALL
		.iter()
		.zip(present)
		.filter(|&(_, p)| !p)
		.map(|(k, _)| k.label().to_lowercase())
		.collect();
	match empty.as_slice() {
		[] => String::new(),
		[one] => tr!("git.refs.no_one", one = one),
		[init @ .., last] => tr!("git.refs.no_value_or_last", value = init.join(", "), last = last),
	}
}

// -------------------------------------------------------------------- sync

fn hash_visibility(v: &RefVisibility) -> u64 {
	let mut h = stencil_hash::hasher();
	v.exclude_heads.hash(&mut h);
	v.exclude_remotes.hash(&mut h);
	v.exclude_tags.hash(&mut h);
	v.exclude_refs.len().hash(&mut h);
	for r in &v.exclude_refs {
		r.hash(&mut h);
	}
	v.exclude_remotes_by_name.len().hash(&mut h);
	for r in &v.exclude_remotes_by_name {
		r.hash(&mut h);
	}
	v.solo_refs.len().hash(&mut h);
	for r in &v.solo_refs {
		r.hash(&mut h);
	}
	v.solo_remotes.len().hash(&mut h);
	for r in &v.solo_remotes {
		r.hash(&mut h);
	}
	v.smart_branches.hash(&mut h);
	v.pinned_branch.hash(&mut h);
	h.finish()
}

fn hash_settings(app: &Tern) -> u64 {
	let mut h = stencil_hash::hasher();
	let git = &app.session.settings.git;
	git.refs_hide_empty_sections.hash(&mut h);
	git.refs_shown_sections.len().hash(&mut h);
	for s in &git.refs_shown_sections {
		s.hash(&mut h);
	}
	git.refs_hidden_sections.len().hash(&mut h);
	for s in &git.refs_hidden_sections {
		s.hash(&mut h);
	}
	let folded = &app.session.window_chrome().refs_folded;
	folded.len().hash(&mut h);
	for f in folded {
		f.hash(&mut h);
	}
	h.finish()
}

/// While the tab shows, follows the focused repository (opening it once)
/// and brings the tab to it: sections and foot, each only when it changed.
///
/// Hidden, it follows nothing, so moving focus between checkouts opens no
/// repository for it.
pub fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("git_refs_sync").entered();
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	if !app.ui.contains(host) {
		return;
	}
	if !crate::view::files::is_open(app) || crate::view::files::tab(app) != FilesTab::Refs {
		app.git.refs.root = None;
		app.git.refs.last_sync = None;
		return;
	}
	// Empty while the repository is found, and after a failed open (the
	// Files pane hides the tab outside a checkout).
	app.git.refs.root = super::focused_root(app).and_then(|dir| app.session.repos.open(&dir).root());
	load_closed_for_root(app);
	let compact = f32::from(crate::view::files::width(app)) < REF_SECTION_SHORT_TITLE_WIDTH;
	let i18n_rev = stencil_i18n::revision();
	let settings_sig = hash_settings(app);
	let (repo_version, ready, running_len, last_fetch, visibility_sig, time_bucket) = app
		.git
		.refs
		.root
		.as_ref()
		.and_then(|root| app.session.repos.get(root))
		.map_or((None, false, 0, None, 0, 0), |repo| {
			let bucket = if repo.last_fetch.is_some() || !repo.snap.stashes.is_empty() {
				fmt::now() / 60
			} else {
				0
			};
			(
				Some(repo.version),
				repo.ready,
				repo.running.len(),
				repo.last_fetch,
				hash_visibility(&repo.visibility),
				bucket,
			)
		});
	let unchanged = app.git.refs.last_sync.as_ref().is_some_and(|last| {
		last.host == host
			&& last.root == app.git.refs.root
			&& last.repo_version == repo_version
			&& last.ready == ready
			&& last.running_len == running_len
			&& last.last_fetch == last_fetch
			&& last.query_rev == app.git.refs.query_rev
			&& last.closed_rev == app.git.refs.closed_rev
			&& last.fold_rev == app.git.refs.fold_rev
			&& last.selection_rev == app.git.refs.selection_rev
			&& last.more_rev == app.git.refs.more_rev
			&& last.visibility_sig == visibility_sig
			&& last.settings_sig == settings_sig
			&& last.compact == compact
			&& last.i18n_rev == i18n_rev
			&& last.time_bucket == time_bucket
	});
	if unchanged {
		return;
	}
	if app
		.git
		.refs
		.last_sync
		.as_ref()
		.is_none_or(|last| last.host != host)
	{
		app.git.refs.roved = false;
	}
	app.git.refs.last_sync = Some(SyncSig {
		host,
		root: app.git.refs.root.clone(),
		repo_version,
		ready,
		running_len,
		last_fetch,
		query_rev: app.git.refs.query_rev,
		closed_rev: app.git.refs.closed_rev,
		fold_rev: app.git.refs.fold_rev,
		selection_rev: app.git.refs.selection_rev,
		more_rev: app.git.refs.more_rev,
		visibility_sig,
		settings_sig,
		compact,
		i18n_rev,
		time_bucket,
	});
	{
		let Tern { session, git, .. } = app;
		if let Some(root) = git.refs.root.as_ref()
			&& let Some(repo) = session.repos.get(root)
		{
			if !git.refs.selected_branches.is_empty() || git.refs.branch_anchor.is_some() {
				let live: HashSet<&str> = repo
					.snap
					.branches
					.iter()
					.filter(|b| b.remote.is_none())
					.map(|b| b.name.as_str())
					.collect();
				git.refs
					.selected_branches
					.retain(|n| live.contains(n.as_str()));
				if git
					.refs
					.branch_anchor
					.as_deref()
					.is_some_and(|a| !live.contains(a))
				{
					git.refs.branch_anchor = None;
				}
			}
			if !git.refs.selected_stashes.is_empty() || git.refs.stash_anchor.is_some() {
				let live: HashSet<&str> = repo
					.snap
					.stashes
					.iter()
					.map(|s| s.target.as_str())
					.collect();
				git.refs
					.selected_stashes
					.retain(|t| live.contains(t.as_str()));
				if git
					.refs
					.stash_anchor
					.as_deref()
					.is_some_and(|a| !live.contains(a))
				{
					git.refs.stash_anchor = None;
				}
			}
		}
	}
	let repo = app.git.refs.root.is_some();
	let chrome = chrome(app);
	let smart_visible = smart_visible_for_app(app);
	let status = status_bar(app, smart_visible.as_ref());
	let filtering = !app.git.refs.query.trim().is_empty();
	let mut hits = 0;
	let (list, foot) = digest(app, host, &status);
	let mut kept = None;
	let mut dom_changed = false;
	for (index, kind) in Kind::ALL.into_iter().enumerate() {
		let next = section(app, kind, smart_visible.as_ref());
		hits += next.count;
		if kind == Kind::Branches
			&& let Content::Rows(rows) = &next.content
		{
			app.git.refs.visible_branches = rows
				.iter()
				.filter_map(|r| match &r.item {
					Item::Branch { name, .. } => Some(name.clone()),
					_ => None,
				})
				.collect();
		} else if kind == Kind::Stashes
			&& let Content::Rows(rows) = &next.content
		{
			app.git.refs.visible_stashes = rows
				.iter()
				.filter_map(|r| match &r.item {
					Item::Stash { target, .. } => Some(target.clone()),
					_ => None,
				})
				.collect();
		}
		let root = app.ui.children(list)[index];
		let group = *app
			.ui
			.component_state::<NavGroup>(root)
			.expect("mounted ref section");
		if mount_section(app, group, next, list, &mut kept, i18n_rev) {
			dom_changed = true;
		}
		let fold = folded(app, kind);
		if group.collapsed(&app.ui) != fold {
			if kept.is_none() {
				kept = super::keep(&mut app.ui, list);
			}
			group.set_collapsed(&mut app.ui, fold);
			dom_changed = true;
		}
	}
	let git = &app.session.settings.git;
	let line = if repo && !filtering && git.refs_hide_empty_sections {
		fold_line(fold_line_present(
			chrome.present,
			&git.refs_shown_sections,
			&git.refs_hidden_sections,
		))
	} else {
		String::new()
	};
	let miss = repo && filtering && hits == 0;
	let query = &app.git.refs.query;
	ui!(retain &mut app.ui, list =>
		<div style="display:contents">
			<div class="nav-fold" class:gone={line.is_empty()}><span class="lbl">{line}</span></div>
			<div class="nv-empty" class:gone={!miss}>
				if miss { {tr!("git.refs.no_refs_match_value", value = query.trim())} }
			</div>
		</div>
	);
	if dom_changed || !app.git.refs.roved {
		super::refocus(&mut app.ui, list, kept);
		rove(&mut app.ui, list, None);
		app.git.refs.roved = true;
	}
	sync_chrome(&mut app.ui, foot, chrome);
	if dom_changed {
		refdrag::refresh_droppables(app);
	}
}

/// Replaces a section's content and count (hidden when not visible). Returns
/// whether the section's DOM was patched.
fn mount_section(
	app: &mut Tern,
	group: NavGroupHandle,
	section: Section,
	list: NodeId,
	kept: &mut Option<super::Kept>,
	i18n_rev: u64,
) -> bool {
	let origin = origin(app);
	let section = Rc::new(section);
	// The repo is part of the input: even identical branch names may
	// have to arm a drag from a different checkout.
	app.ui.memo::<Section, _>(
		group.root,
		(origin.clone(), Rc::clone(&section), i18n_rev),
		|doc, root| {
			if kept.is_none() {
				*kept = super::keep(doc, list);
			}
			doc.toggle_class(root, "gone", !section.visible);
			group.set_count(doc, section.count);
			match &section.content {
				Content::Rows(rows) => patch_rows(doc, group.items, origin.as_ref(), rows),
				Content::Remotes(remotes) => patch_remotes(doc, group.items, origin.as_ref(), remotes),
				Content::Chips(chips) => patch_chips(doc, group.items, origin.as_ref(), chips),
			}
		},
	)
}

fn ref_target_of(item: &Item) -> Option<RefTarget> {
	match item {
		Item::Branch { name, .. } => Some(RefTarget::branch(name.clone())),
		Item::Remote { remote, name, .. } => Some(RefTarget::branch(format!("{remote}/{name}"))),
		Item::Tag { name, .. } => Some(RefTarget::tag(name.clone())),
		Item::DetachedHead { target } => Some(RefTarget::detached(target.clone())),
		Item::Worktree { kind: WorktreeKind::Linked, branch: Some(branch), .. } => {
			Some(RefTarget::branch(branch.clone()))
		},
		Item::Folder { key, .. } if key.starts_with("r:") => {
			Some(RefTarget::remote_header(&key[2..]))
		},
		_ => None,
	}
}

/// The tooltip: the name in full (the row shows a branch's last part, and a
/// narrow pane cuts that).
fn row_title(row: &Row) -> String {
	let text = || {
		row.dim_runs
			.iter()
			.chain(&row.label_runs)
			.map(|(part, _)| part.as_str())
			.collect::<String>()
	};
	match &row.item {
		Item::Branch { name, .. } => name.clone(),
		Item::Worktree { path, kind: WorktreeKind::Checkout, .. } => tr!(
			"git.refs.ovnfs_checkout_value_value2",
			value = text(),
			value2 = stencil_i18n::Arg::display(&path.display())
		),
		_ => text(),
	}
}

fn row_icon(row: &Row) -> Icon {
	match &row.item {
		Item::Folder { .. } => Icon::Folder,
		Item::DetachedHead { .. } => Icon::Commit,
		Item::Branch { .. } => Icon::Branch,
		Item::Remote { .. } => Icon::Branch,
		Item::Tag { .. } => Icon::Tag,
		Item::Stash { .. } => Icon::Stash,
		Item::Worktree { kind, .. } => super::ref_label::icon(super::ref_label::Identity {
			kind:     stencil_git::model::RefKind::Worktree,
			local:    false,
			head:     false,
			checkout: *kind == WorktreeKind::Checkout,
		}),
		Item::Submodule { .. } => Icon::Layers,
		Item::More { .. } => Icon::More,
	}
}

fn submodule_slot1_meta(
	status: SubmoduleStatus,
) -> (Icon, &'static str, std::borrow::Cow<'static, str>) {
	match status {
		SubmoduleStatus::AddedUninitialized => {
			(Icon::Warn, "sub-warn", tr!("git.refs.sub_added_uninit"))
		},
		SubmoduleStatus::AddedInitialized => (Icon::Plus, "sub-ok", tr!("git.refs.sub_added_init")),
		SubmoduleStatus::DeletedFolder => (Icon::XCircle, "sub-bad", tr!("git.refs.sub_deleted")),
		SubmoduleStatus::Uninitialized => (Icon::Warn, "sub-warn", tr!("git.refs.not_initialized")),
		SubmoduleStatus::Dirty => (Icon::Refresh, "sub-warn", tr!("git.refs.sub_dirty")),
		SubmoduleStatus::OutOfSync => (Icon::Refresh, "sub-warn", tr!("git.refs.sub_out_of_sync")),
		SubmoduleStatus::InSync => (Icon::Check, "sub-ok", tr!("git.refs.sub_in_sync")),
	}
}

fn kebab_title(item: &Item) -> std::borrow::Cow<'static, str> {
	match item {
		Item::Branch { .. } | Item::Remote { .. } | Item::DetachedHead { .. } => {
			tr!("git.refs.branch_actions")
		},
		Item::Folder { key, .. } if key.starts_with("r:") => tr!("git.refs.remote_actions"),
		Item::Folder { .. } => tr!("git.refs.folder_actions"),
		Item::Tag { .. } => tr!("git.refs.tag_actions"),
		Item::Stash { .. } => tr!("git.refs.stash_actions"),
		Item::Worktree { .. } => tr!("git.refs.worktree_actions"),
		Item::Submodule { .. } => tr!("git.refs.submodule_actions"),
		Item::More { .. } => tr!("git.refs.branch_actions"),
	}
}

/// A row or chip keeps one current command target. A ref that moves
/// during a refresh dispatches its new tip without replacing the button.
fn bind_item(doc: &mut Document, node: NodeId, origin: Option<&Origin>, item: &Item) {
	if doc.state::<Item>(node).is_none() {
		doc.on(node, EventKind::Click, |doc, ev| {
			if let Some(item) = doc.state::<Item>(ev.current).cloned() {
				doc.emit(ev.current, RefItemAction::Click(item, ev.mods.primary, ev.mods.shift));
			}
		});
		doc.on(node, EventKind::DblClick, |doc, ev| {
			if let Some(item) = doc.state::<Item>(ev.current).cloned() {
				let modified = ev.mods.primary || ev.mods.secondary || ev.mods.shift;
				doc.emit(ev.current, RefItemAction::DblClick(item, modified));
			}
		});
		doc.on(node, EventKind::PointerDown, |doc, ev| {
			if (ev.button == PointerButton::Secondary
				|| (ev.button == PointerButton::Primary && ev.mods.secondary))
				&& let Some(item) = doc.state::<Item>(ev.current).cloned()
			{
				doc.emit(ev.current, RefItemAction::Context(item, ev.x, ev.y));
				ev.prevent();
				ev.stop();
			}
		});
	}
	doc.set_state(node, item.clone());
	if let Some(origin) = origin
		&& let Some(target) = ref_target_of(item)
	{
		refdrag::attach_doc(doc, origin, node, &target);
	} else if doc.attr(node, "data-ref").is_some() {
		doc.remove_attr(node, "data-ref");
		doc.remove_attr(node, "data-repo");
		doc.remove_attr(node, "data-tag");
		doc.remove_attr(node, "data-remotes");
		doc.remove_attr(node, "data-remote-header");
		doc.remove_attr(node, "data-detached");
	}
}

fn buttons<T>(
	doc: &mut Document,
	parent: NodeId,
	origin: Option<&Origin>,
	rows: &[T],
	item: fn(&T) -> &Item,
	patch: impl Fn(&mut Document, NodeId, &T),
) {
	let render = |doc: &mut Document, node, row: &T| {
		bind_item(doc, node, origin, item(row));
		patch(doc, node, row);
	};
	doc.reconcile_children(
		parent,
		rows.iter().map(|row| (parent, item(row).identity(), row)),
		|doc, _, _, row| {
			let node = doc.create(Tag::Button);
			render(doc, node, row);
			node
		},
		|doc, node, _, row| render(doc, node, row),
	);
}

fn patch_rows(doc: &mut Document, container: NodeId, origin: Option<&Origin>, rows: &[Row]) {
	buttons(
		doc,
		container,
		origin,
		rows,
		|row| &row.item,
		|doc, node, row| {
			let fold_key = match &row.item {
				Item::Folder { key, .. } => Some(key.as_str()),
				_ => None,
			};
			let folder = fold_key.is_some();
			let closed = matches!(row.item, Item::Folder { closed: true, .. });
			let more = matches!(row.item, Item::More { .. });
			let indent = row_indent_px(usize::from(row.depth), row.in_remote, None);
			let vis_key_solo = row.vis_key.clone();
			let vis_key_hidden = row.vis_key.clone();
			let vis_key_vis = row.vis_key.clone();
			let row_item = row.item.clone();
			let kebab_tip = kebab_title(&row.item);
			let (sub_icon, sub_class, sub_tip) = match row.slot1 {
				Slot1Icon::Submodule(status) => {
					let (icon, tone, tip) = submodule_slot1_meta(status);
					(icon, format!("s1 {tone}"), tip)
				},
				_ => (Icon::Check, String::from("s1"), std::borrow::Cow::Borrowed("")),
			};
			let solo_tip = if row.soloed {
				tr!("git.refs.stop_soloing")
			} else {
				tr!("git.refs.solo_in_graph")
			};
			let hidden_tip = tr!("git.refs.show_in_graph");
			let vis_tip = tr!("git.refs.hide_in_graph");
			let lock_tip = match &row.worktree_badge {
				WorktreeBadge::Locked(Some(r)) => tr!("git.refs.locked_reason", reason = r),
				_ => tr!("git.refs.locked").into_owned(),
			};
			ui!(patch doc, node =>
				<button class="nav-row" title={row_title(row)} class:cur={row.cur} class:sel={row.selected}
					class:dimmed={row.dimmed} class:soloed={row.soloed}
					class:vis-hidden={row.hidden} class:vis-solo={row.soloed}
					class:vis-pin={row.pinned} class:vis-dim={row.dimmed}
					class:folder={folder} class:closed={closed} class:more={more}
					style:padding-left={indent}
					data-ref-depth={(usize::from(row.depth) + usize::from(row.in_remote)).to_string()}
					aria-expanded={folder.then_some(if closed { "false" } else { "true" })}
					data-ref-fold={fold_key}>
					<span class="s1 s1-drag" aria-hidden="true"><i:crosshair/></span>
					match row.slot1 {
						Slot1Icon::Submodule(_) => {
							<span class={sub_class} title={sub_tip.as_ref()}><i:{sub_icon}/></span>
						},
						Slot1Icon::DragTarget => {
							<span class="s1 s1-cur"><i:crosshair/></span>
						},
						Slot1Icon::Blank => {
							<span class="s1 blank"/>
						},
						Slot1Icon::SoloDotCircle => {
							<span class="s1 s1-act s1-solo" class:on={row.soloed}
								role="button" aria-label={solo_tip.as_ref()} title={solo_tip.as_ref()}
								on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
								}}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									if let Some(k) = &vis_key_solo {
										doc.emit(ev.current, RefItemAction::Slot1Click(k.clone()));
									}
								}}>
								<i:circle-dashed/>
							</span>
						},
						Slot1Icon::CheckedOut => {
							<span class="s1 s1-cur" title={tr!("git.refs.checked_out")}><i:check/></span>
						},
						Slot1Icon::HiddenEyeSlash => {
							<span class="s1 s1-act s1-hidden"
								role="button" aria-label={hidden_tip.as_ref()} title={hidden_tip.as_ref()}
								on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
								}}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									if let Some(k) = &vis_key_hidden {
										doc.emit(ev.current, RefItemAction::Slot1Click(k.clone()));
									}
								}}>
								<i:eye-off/>
							</span>
						},
						Slot1Icon::VisibleEye => {
							<span class="s1 s1-act s1-vis"
								role="button" aria-label={vis_tip.as_ref()} title={vis_tip.as_ref()}
								on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
								}}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									if let Some(k) = &vis_key_vis {
										doc.emit(ev.current, RefItemAction::Slot1Click(k.clone()));
									}
								}}>
								<i:eye/>
							</span>
						},
						Slot1Icon::None => {
							match &row.worktree_badge {
								WorktreeBadge::None => {},
								WorktreeBadge::Locked(_) => {
									<span class="s1 wt-lock" title={lock_tip.as_str()}><i:lock/></span>
								},
								WorktreeBadge::Prunable => {
									<span class="s1 wt-prune" title={tr!("git.refs.prunable")}><i:scissors/></span>
								},
								WorktreeBadge::Deleting => {
									<span class="s1 wt-spin" title={tr!("git.refs.removing_worktree")}><i:refresh/></span>
								},
							}
						},
					}
					if folder { <i:chev class="fchev"/> }
					<i:{row_icon(row)}/>
					<span class="lbl">
						if !row.dim_runs.is_empty() {
							<span class="dim">
								for (i, (part, matched)) in row.dim_runs.iter().enumerate(), key = i {
									<span class:filter-match={*matched}>{part}</span>
								}
							</span>
						}
						for (i, (part, matched)) in row.label_runs.iter().enumerate(), key = i {
							<span class:filter-match={*matched}>{part}</span>
						}
					</span>
					if row.pinned { <i:pin class="vis-ico pin"/> }
					<span class="meta">
						match &row.meta {
							Meta::None => {},
							Meta::Text(t) => { {t} },
							Meta::Gone => { <span class="gone">{tr!("git.refs.gone")}</span> },
							Meta::AheadBehind(a, b) => {
								<span class="ab">
									if *a > 0 { <span class="up">{format!("↑{}", ahead_behind_label(*a))}</span> }
									if *b > 0 { <span class="dn">{format!("↓{}", ahead_behind_label(*b))}</span> }
								</span>
							},
							Meta::Worktree { branch, changes, deleting } => {
								<span class="wt-meta">
									if *deleting {
										<span class="wt-del"><i:refresh/></span>
									} else {
										if let Some(b) = branch {
											<span>{b}</span>
										} else {
											<span>{tr!("git.refs.detached")}</span>
										}
										if *changes > 0 {
											<span class="wt-wip">{changes.to_string()}</span>
										}
									}
								</span>
							},
						}
					</span>
					if row.actionable {
						<span class="kebab" role="button" aria-label={kebab_tip.as_ref()} title={kebab_tip.as_ref()}
							on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
								ev.stop();
							}}
							on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
								ev.stop();
								let r = doc.rect_now(ev.current).raw();
								doc.emit(
									ev.current,
									RefItemAction::Context(row_item.clone(), r.x, r.y + r.h),
								);
							}}>
							<i:more/>
						</span>
					}
				</button>
			);
		},
	);
}

fn patch_remotes(doc: &mut Document, items: NodeId, origin: Option<&Origin>, remotes: &[Remote]) {
	// The button and its independently scrolling subgroup are siblings.
	let entries = remotes.iter().flat_map(|remote| {
		[false, true]
			.into_iter()
			.take(if remote.rows.is_empty() { 1 } else { 2 })
			.map(move |sub| (items, (remote.name.clone(), sub), remote))
	});
	let render = |doc: &mut Document, node: NodeId, sub: bool, remote: &Remote| {
		if sub {
			let ovf = remote.rows.len() > SUB_ROWS;
			ui!(patch doc, node =>
				<div class="ks-sub" class:ovf={ovf}
					on:scroll={move |doc, ev| {
						if ovf {
							let s = ev.current;
							let end = doc.node(s).scroll[1] >= doc.max_scroll(s)[1] - 1.0;
							doc.toggle_class(s, "end", end);
						}
					}}/>
			);
			patch_rows(doc, node, origin, &remote.rows);
		} else {
			let key = format!("r:{}", remote.name);
			let item = Item::Folder { key: key.clone(), closed: remote.closed };
			bind_item(doc, node, origin, &item);
			let vk_solo = format!("rem:{}", remote.name);
			let vk_hidden = vk_solo.clone();
			let vk_vis = vk_solo.clone();
			let solo_tip = if remote.soloed {
				tr!("git.refs.stop_soloing")
			} else {
				tr!("git.refs.solo_in_graph")
			};
			let hidden_tip = tr!("git.refs.show_in_graph");
			let vis_tip = tr!("git.refs.hide_in_graph");
			let kebab_tip = tr!("git.refs.remote_actions");
			let row_item = item.clone();
			ui!(patch doc, node =>
				<button class="nav-row folder ks-remote"
					class:closed={remote.closed}
					class:dimmed={remote.dimmed}
					class:soloed={remote.soloed}
					class:vis-hidden={remote.hidden}
					class:vis-solo={remote.soloed}
					aria-expanded={if remote.closed { "false" } else { "true" }}
					data-ref-depth="0" data-ref-fold={key}>
					match remote.slot1 {
						Slot1Icon::SoloDotCircle => {
							<span class="s1 s1-act s1-solo" class:on={remote.soloed}
								role="button" aria-label={solo_tip.as_ref()} title={solo_tip.as_ref()}
								on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
								}}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									doc.emit(ev.current, RefItemAction::Slot1Click(vk_solo.clone()));
								}}>
								<i:circle-dashed/>
							</span>
						},
						Slot1Icon::HiddenEyeSlash => {
							<span class="s1 s1-act s1-hidden"
								role="button" aria-label={hidden_tip.as_ref()} title={hidden_tip.as_ref()}
								on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
								}}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									doc.emit(ev.current, RefItemAction::Slot1Click(vk_hidden.clone()));
								}}>
								<i:eye-off/>
							</span>
						},
						_ => {
							<span class="s1 s1-act s1-vis"
								role="button" aria-label={vis_tip.as_ref()} title={vis_tip.as_ref()}
								on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
								}}
								on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
									ev.stop();
									doc.emit(ev.current, RefItemAction::Slot1Click(vk_vis.clone()));
								}}>
								<i:eye/>
							</span>
						},
					}
					<i:chev class="fchev"/>
					<i:globe/>
					<span class="lbl">{&remote.name}</span>
					<span class="meta">{remote.count}</span>
					<span class="kebab" role="button" aria-label={kebab_tip.as_ref()} title={kebab_tip.as_ref()}
						on:pointerdown={|_: &mut Document, ev: &mut stencil_ui::Event| {
							ev.stop();
						}}
						on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
							ev.stop();
							let r = doc.rect_now(ev.current).raw();
							doc.emit(
								ev.current,
								RefItemAction::Context(row_item.clone(), r.x, r.y + r.h),
							);
						}}>
						<i:more/>
					</span>
				</button>
			);
		}
	};
	doc.reconcile_children(
		items,
		entries,
		|doc, _, (_, sub), remote| {
			let node = doc.create(if *sub { Tag::Div } else { Tag::Button });
			render(doc, node, *sub, remote);
			node
		},
		|doc, node, (_, sub), remote| render(doc, node, *sub, remote),
	);
}

fn patch_chips(doc: &mut Document, items: NodeId, origin: Option<&Origin>, chips: &[Chip]) {
	let cloud = ui!(retain doc, items => <div class="ks-cloud"/>);
	buttons(
		doc,
		cloud,
		origin,
		chips,
		|chip| &chip.item,
		|doc, node, chip| {
			ui!(patch doc, node =>
				<button class="ks-chip" class:latest={chip.latest}
					class:dimmed={chip.dimmed} class:soloed={chip.soloed}
					class:vis-hidden={chip.hidden} class:vis-solo={chip.soloed}
					class:vis-dim={chip.dimmed}
					class:more={matches!(chip.item, Item::More { .. })} title={&chip.title}>
					<span>
						for (i, (part, matched)) in chip.label_runs.iter().enumerate(), key = i {
							<span class:filter-match={*matched}>{part}</span>
						}
					</span>
				</button>
			);
		},
	);
}

/// A plain click: folders and remotes toggle (persisted per repo), Local
/// branches and Stashes support `Cmd/Ctrl+Click` toggle and `Shift+Click`
/// range multi-select, refs jump to their commit in a git block, stashes open
/// in its inspector, worktrees and submodules open in git blocks of their own.
fn click(app: &mut Tern, item: &Item, primary: bool, shift: bool) {
	match item {
		Item::Folder { key, .. } => {
			app.git.refs.closed.toggle(key);
			app.git.refs.closed_rev = app.git.refs.closed_rev.wrapping_add(1);
			persist_closed(app);
			sync(app);
			return;
		},
		Item::More { key } => {
			*app.git.refs.more.entry(key.clone()).or_default() += 1;
			app.git.refs.more_rev = app.git.refs.more_rev.wrapping_add(1);
			sync(app);
			return;
		},
		_ => {},
	}
	// Update multi-selection for Local Branches and Stashes.
	let multi = supports_multi_select(item.row_kind());
	match item {
		Item::Branch { name, .. } if multi => {
			app.git.refs.selected_stashes.clear();
			app.git.refs.stash_anchor = None;
			if shift {
				let range = range_between(
					&app.git.refs.visible_branches,
					app.git.refs.branch_anchor.as_deref(),
					name,
				);
				app.git.refs.selected_branches = range.into_iter().collect();
			} else if primary {
				if !app.git.refs.selected_branches.remove(name) {
					app.git.refs.selected_branches.insert(name.clone());
					app.git.refs.branch_anchor = Some(name.clone());
				}
			} else {
				app.git.refs.selected_branches.clear();
				app.git.refs.selected_branches.insert(name.clone());
				app.git.refs.branch_anchor = Some(name.clone());
			}
			app.git.refs.selection_rev = app.git.refs.selection_rev.wrapping_add(1);
			sync(app);
			if primary || shift {
				return;
			}
		},
		Item::Stash { target, .. } if multi => {
			app.git.refs.selected_branches.clear();
			app.git.refs.branch_anchor = None;
			if shift {
				let range = range_between(
					&app.git.refs.visible_stashes,
					app.git.refs.stash_anchor.as_deref(),
					target,
				);
				app.git.refs.selected_stashes = range.into_iter().collect();
			} else if primary {
				if !app.git.refs.selected_stashes.remove(target) {
					app.git.refs.selected_stashes.insert(target.clone());
					app.git.refs.stash_anchor = Some(target.clone());
				}
			} else {
				app.git.refs.selected_stashes.clear();
				app.git.refs.selected_stashes.insert(target.clone());
				app.git.refs.stash_anchor = Some(target.clone());
			}
			app.git.refs.selection_rev = app.git.refs.selection_rev.wrapping_add(1);
			sync(app);
			if primary || shift {
				return;
			}
		},
		_ => {
			if !app.git.refs.selected_branches.is_empty() || !app.git.refs.selected_stashes.is_empty()
			{
				app.git.refs.selected_branches.clear();
				app.git.refs.branch_anchor = None;
				app.git.refs.selected_stashes.clear();
				app.git.refs.stash_anchor = None;
				app.git.refs.selection_rev = app.git.refs.selection_rev.wrapping_add(1);
				sync(app);
			}
		},
	}
	let Some(root) = app.git.refs.root.clone() else {
		return;
	};
	match item {
		Item::Folder { .. } | Item::More { .. } => {},
		Item::DetachedHead { target }
		| Item::Branch { target, .. }
		| Item::Remote { target, .. }
		| Item::Tag { target, .. } => {
			let origin = Origin::repo(root.clone());
			if super::dialog::guard_unsaved(app, &origin, super::dialog::AfterUnsaved::Jump {
				target: target.clone(),
			}) {
				app.render();
				return;
			}
			if super::reveal(app, &root).is_none() {
				return;
			}
			app.session.repos.with(&root, |repo, _| {
				repo.close_file();
				repo.jump(target);
			});
			app.render();
		},
		Item::Stash { target, .. } => {
			if super::reveal(app, &root).is_none() {
				return;
			}
			app.session
				.repos
				.with(&root, |repo, _| repo.inspect(target));
			app.render();
		},
		Item::Worktree { path, .. } => go(app, &root, root.at(path.clone())),
		Item::Submodule { path } => {
			let to = stencil_files::proto::join(&root.root, path.as_bytes());
			go(app, &root, root.at(to));
		},
	}
}

/// Shows the repository at `to` (a worktree or submodule of `from`'s, on
/// its host): the tab's git block on `from` goes there in place (its Back
/// returns), else a block on it opens.
fn go(app: &mut Tern, from: &Place, to: Place) {
	if let Some(id) = super::block_for(app, from) {
		super::navigate(app, id, &to);
	} else {
		super::reveal(app, &to);
		app.render();
	}
}

/// A double click checks the ref out, applies a stash, or opens a
/// worktree/submodule.
fn double(app: &mut Tern, item: &Item) {
	let Some(origin) = origin(app) else {
		return;
	};
	match item {
		Item::Branch { name, .. } | Item::Remote { name, .. } => {
			if let Some(wt_path) = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| menus::worktree_holding_branch(&r.snap, name))
				.map(|w| w.path.clone())
			{
				go(app, &origin.root, origin.root.at(wt_path));
				return;
			}
		},
		Item::Worktree { path, .. } => {
			go(app, &origin.root, origin.root.at(path.clone()));
			return;
		},
		Item::Submodule { path } => {
			let to = stencil_files::proto::join(&origin.root.root, path.as_bytes());
			go(app, &origin.root, origin.root.at(to));
			return;
		},
		_ => {},
	}
	let op = match item {
		Item::Branch { name, .. } => Op::Checkout(name.clone()),
		Item::Remote { remote, name, .. } => Op::Checkout(format!("{remote}/{name}")),
		Item::Tag { name, .. } => Op::CheckoutDetached(name.clone()),
		Item::Stash { index, target } => {
			Op::StashEntry { verb: StashVerb::Apply, index: *index, target: target.clone() }
		},
		_ => return,
	};
	super::run(app, &origin, op);
	app.render();
}

/// Right-click (or hover kebab click): opens the single or batch ref menu.
fn context(app: &mut Tern, item: &Item, x: f32, y: f32) {
	let Some(origin) = origin(app) else {
		return;
	};
	match item {
		Item::DetachedHead { target } => menus::detached_head(app, &origin, target, x, y),
		Item::Branch { name, .. } => {
			let mut names: Vec<String> = app
				.git
				.refs
				.visible_branches
				.iter()
				.filter(|n| app.git.refs.selected_branches.contains(*n))
				.cloned()
				.collect();
			if names.len() > 1 && names.iter().any(|n| n == name) {
				names.sort();
				menus::branches_batch(app, &origin, names, x, y);
			} else {
				menus::branch(app, &origin, name, None, x, y);
			}
		},
		Item::Remote { remote, name, .. } => menus::branch(app, &origin, name, Some(remote), x, y),
		Item::Tag { name, .. } => menus::tag(app, &origin, name, x, y),
		Item::Stash { index, target } => {
			let visible_stashes: HashSet<&str> = app
				.git
				.refs
				.visible_stashes
				.iter()
				.map(String::as_str)
				.collect();
			if app.git.refs.selected_stashes.len() > 1
				&& app.git.refs.selected_stashes.contains(target)
				&& visible_stashes.contains(target.as_str())
			{
				let targets: Vec<String> = app.session.repos.get(&origin.root).map_or_default(|r| {
					r.snap
						.stashes
						.iter()
						.filter(|s| {
							app.git.refs.selected_stashes.contains(&s.target)
								&& visible_stashes.contains(s.target.as_str())
						})
						.map(|s| s.target.clone())
						.collect()
				});
				if targets.len() > 1 {
					menus::stashes_batch(app, &origin, targets, x, y);
				} else {
					menus::stash(app, &origin, *index, x, y);
				}
			} else {
				menus::stash(app, &origin, *index, x, y);
			}
		},
		Item::Worktree { path, .. } => menus::worktree(app, &origin, path, x, y),
		Item::Submodule { path } => menus::submodule(app, &origin, path, x, y),
		Item::Folder { key, .. } if key.starts_with("b:") => {
			menus::branch_folder(app, &origin, &key[2..], x, y);
		},
		Item::Folder { key, .. } if key.starts_with("r:") => {
			let remote = key[2..].to_owned();
			// Open on the web / Start PR only for a remote with a web page.
			let (remote_urls, web, head_branch) =
				app.session.repos.get(&origin.root).map_or_default(|r| {
					let entry = r.snap.remotes.iter().find(|x| x.name == remote);
					let urls = entry.map(|x| (x.url.clone(), x.push_url.clone()));
					let has_web = entry.is_some_and(|x| menus::remote_page(&x.url).is_some());
					let head = r.snap.head.branch().map(str::to_owned);
					(urls, has_web, head)
				});
			let vis = app
				.session
				.settings
				.git
				.visibility(&super::repo_settings_key(app, &origin.root));
			let soloing = vis.is_soloing();
			let remote_soloed = vis.is_remote_soloed(&remote);
			let remote_hidden = vis.is_remote_hidden(&remote);
			let mut items = vec![
				MenuItem::new(tr!("git.refs.fetch"))
					.lead(Icon::Fetch)
					.on_click({
						let (origin, remote) = (origin.clone(), remote.clone());
						move |doc| {
							let (origin, remote) = (origin.clone(), remote.clone());
							crate::view::defer(doc, move |app| {
								super::run(app, &origin, Op::FetchRemote(remote));
								app.render();
							});
						}
					}),
				MenuItem::new(tr!("git.refs.edit_remote"))
					.lead(Icon::Pen)
					.on_click({
						let (origin, remote) = (origin.clone(), remote.clone());
						move |doc| {
							let (origin, remote, urls) =
								(origin.clone(), remote.clone(), remote_urls.clone());
							crate::view::defer(doc, move |app| {
								let (url, push_url) = urls.unwrap_or_default();
								super::dialog::open(app, &origin, Form::EditRemote {
									name: remote,
									url,
									push_url,
								});
							});
						}
					}),
				MenuItem::separator(),
				MenuItem::new(if remote_soloed {
					tr!("git.menus.unsolo")
				} else {
					tr!("git.menus.solo")
				})
				.lead(Icon::Crosshair)
				.on_click({
					let (origin, remote) = (origin.clone(), remote.clone());
					move |doc| {
						let (origin, remote) = (origin.clone(), remote.clone());
						crate::view::defer(doc, move |app| {
							super::edit_visibility(app, &origin, |v| v.toggle_solo_remote(&remote));
						});
					}
				}),
				MenuItem::new(if remote_hidden {
					tr!("git.menus.show_in_graph")
				} else {
					tr!("git.menus.hide_in_graph")
				})
				.lead(if remote_hidden {
					Icon::Eye
				} else {
					Icon::EyeOff
				})
				.disabled(soloing)
				.on_click({
					let (origin, remote) = (origin.clone(), remote.clone());
					move |doc| {
						let (origin, remote) = (origin.clone(), remote.clone());
						crate::view::defer(doc, move |app| {
							if !remote_hidden {
								app.git.refs.closed.insert(format!("r:{remote}"));
								app.git.refs.closed_rev = app.git.refs.closed_rev.wrapping_add(1);
								persist_closed(app);
							}
							let all_remotes: Vec<String> =
								app.session.repos.get(&origin.root).map_or_default(|r| {
									r.snap.remotes.iter().map(|rem| rem.name.clone()).collect()
								});
							super::edit_visibility(app, &origin, |v| {
								if remote_hidden && v.exclude_remotes {
									v.exclude_remotes = false;
									for r in &all_remotes {
										if r != &remote && !v.exclude_remotes_by_name.iter().any(|x| x == r) {
											v.exclude_remotes_by_name.push(r.clone());
										}
									}
									v.exclude_remotes_by_name.retain(|x| x != &remote);
								} else {
									v.toggle_hide_remote(&remote);
								}
							});
						});
					}
				}),
			];
			if vis.is_filtered() {
				let reset_label = if soloing {
					tr!("git.menus.unsolo_all")
				} else {
					tr!("git.menus.show_all_refs")
				};
				items.push(MenuItem::new(reset_label).lead(Icon::Eye).on_click({
					let origin = origin.clone();
					move |doc| {
						let origin = origin.clone();
						crate::view::defer(doc, move |app| {
							super::edit_visibility(app, &origin, |v| {
								if soloing {
									v.clear_solo();
								} else {
									v.reset_filters();
								}
							});
						});
					}
				}));
			}
			items.push(MenuItem::separator());
			if web {
				items.push(
					MenuItem::new(tr!("git.menus.start_pull_request"))
						.lead(Icon::Globe)
						.on_click({
							let (origin, remote) = (origin.clone(), remote.clone());
							move |doc| {
								let (origin, remote, head_branch) =
									(origin.clone(), remote.clone(), head_branch.clone());
								crate::view::defer(doc, move |app| {
									menus::open_remote_pr(
										app,
										&origin,
										&remote,
										head_branch.as_deref(),
										None,
									);
								});
							}
						}),
				);
				items.push(
					MenuItem::new(tr!("git.refs.open_on_the_web"))
						.lead(Icon::Globe)
						.on_click({
							let (origin, remote) = (origin.clone(), remote.clone());
							move |doc| {
								let (origin, remote) = (origin.clone(), remote.clone());
								crate::view::defer(doc, move |app| {
									menus::open_remote(app, &origin, &remote);
								});
							}
						}),
				);
			}
			items.extend([
				MenuItem::new(tr!("git.refs.copy_url"))
					.lead(Icon::Copy)
					.on_click({
						let (root, remote) = (origin.root.clone(), remote.clone());
						move |doc| {
							let (root, remote) = (root.clone(), remote.clone());
							crate::view::defer(doc, move |app| {
								let url = app.session.repos.get(&root).and_then(|r| {
									r.snap
										.remotes
										.iter()
										.find(|x| x.name == remote)
										.map(|x| x.url.clone())
								});
								if let Some(url) = url {
									menus::copy(app, &url);
								}
							});
						}
					}),
				MenuItem::separator(),
				MenuItem::new(tr!("git.refs.remove_ellipsis"))
					.lead(Icon::Trash)
					.danger()
					.on_click(move |doc| {
						let origin = origin.clone();
						let remote = remote.clone();
						crate::view::defer(doc, move |app| {
							super::dialog::open(app, &origin, Form::Confirm {
								title:  tr!(
									"git.refs.remove_remote_remote",
									remote = stencil_i18n::Arg::display(&remote)
								),
								body:   tr!("git.refs.its_remote_tracking_branches_are_deleted")
									.into_owned(),
								action: tr!("git.refs.remove").into_owned(),
								danger: true,
								op:     Op::RemoveRemote(remote),
							});
						});
					}),
			]);
			menus::open_at(app, x, y, items);
		},
		_ => {},
	}
}

/// Syncs the operation card and the branch footer.
fn sync_chrome(doc: &mut Document, foot: NodeId, c: Chrome) {
	let op_card = c.op.map(|op| {
		let mut conflicts = op.conflicts;
		let more = conflicts.len().saturating_sub(6);
		conflicts.truncate(6);
		let title =
			tr!("git.refs.value_in_progress", value = super::fmt::capitalize(&op.kind.label()));
		(title, conflicts, more)
	});
	let branch_card = c.card.map(|k| {
		let (n, more) = c.commits;
		let commits = if more {
			tr!("git.refs.n_commits", n = n)
		} else {
			tr!("git.refs.count_plural_one_commit_other_commits", count = n)
		};
		let base = match &k.upstream {
			_ if k.detached => tr!("git.refs.detached_head"),
			Some(upstream) => std::borrow::Cow::Borrowed(upstream.as_str()),
			None => tr!("git.refs.no_upstream"),
		};
		let detail = format!("{base} · {commits}");
		let fetched = k.fetched.map_or_default(|t| {
			tr!(
				"git.refs.fetched_value",
				value = stencil_time::ago(fmt::now(), t, stencil_time::Format::COMPACT)
			)
		});
		let ab_title = tr!(
			"git.refs.value_ahead_value2_behind_fetched",
			value = k.ab.0,
			value2 = k.ab.1,
			fetched = &fetched
		);
		let running = k
			.running
			.into_iter()
			.next()
			.or_else(|| k.loading.then(|| tr!("git.refs.loading").into_owned()));
		(k.detached, k.head, k.ab, ab_title, detail, running)
	});
	ui!(patch doc, foot =>
		<div class="ks-foot">
		if let Some((title, conflicts, more)) = op_card {
			<div class="op-card">
				<div class="sc-title"><i:warn/>{title}</div>
				<ul style:display={conflicts.is_empty().then_some(Keyword::None)}>
					for path in conflicts, key = path.clone() {
						<li>{path}</li>
					}
					if more > 0 {
						<li>{more_label(more)}</li>
					}
				</ul>
				<div class="row">
					<button class="btn sm" on:click={RefItemAction::Finish(Op::Abort)}>{tr!("git.refs.abort")}</button>
					<button class="btn sm on" on:click={RefItemAction::Finish(Op::Continue)}>{tr!("git.refs.continue")}</button>
				</div>
			</div>
		}
		if let Some((detached, head, ab, ab_title, detail, running)) = branch_card {
			<div class="gb-branch">
				<div class="r1" class:detached={detached} title={head.clone()}>
					if detached { <i:commit/> } else { <i:branch/> }
					<span class="nm">{head}</span>
					if !detached {
						<span class="ab" title={ab_title}>
							<span>{format!("↑{}", ahead_behind_label(ab.0))}</span>
							<span>{format!("↓{}", ahead_behind_label(ab.1))}</span>
						</span>
					}
				</div>
				<div class="r2" title={detail.clone()}>{detail}</div>
				if let Some(label) = running {
					<div class="run">
						<StatusDot props={StatusDot::new(DotState::Live)}/>
						<span class="lbl">{label}</span>
					</div>
				}
			</div>
		}
		</div>
	);
}

/// The operation card's Abort / Continue.
fn finish(app: &mut Tern, op: Op) {
	if let Some(origin) = origin(app) {
		super::run(app, &origin, op);
		app.render();
	}
}

#[cfg(test)]
mod tests {
	use std::{cmp::Ordering, path::PathBuf};

	use stencil_git::{model::WorktreeKind, refs::Slot1Icon};

	use super::{
		Item, Keys, Meta, RefTarget, Row, WorktreeBadge, fold_line, fold_line_present, least,
		match_remote_branch, nest, range_between, ref_target_of, split_runs, stash_label, tree,
		version_cmp,
	};

	#[cfg(native)]
	#[test]
	fn folding_refs_does_not_change_another_open_window() {
		use super::{Kind, Tern, folded, set_folded};
		use crate::{session::Session, settings};

		let window = |settings| Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let mut a = window(settings::Settings::default());
		let mut b = window(settings::Settings::default());
		set_folded(&mut a, Kind::Branches, true);
		settings::publish(&a.session.settings);
		assert!(b.session.follow_saved().is_some());

		assert!(folded(&a, Kind::Branches));
		assert!(!folded(&b, Kind::Branches));
		assert!(folded(&window(a.session.settings.clone()), Kind::Branches));
	}

	fn leaf(name: &&str, label: String, depth: u8) -> Row {
		Row {
			item: Item::Tag { name: (*name).to_owned(), target: String::new() },
			dim_runs: Vec::new(),
			label_runs: vec![(label, false)],
			depth,
			in_remote: false,
			meta: Meta::None,
			cur: false,
			selected: false,
			hidden: false,
			dimmed: false,
			soloed: false,
			pinned: false,
			slot1: Slot1Icon::VisibleEye,
			vis_key: None,
			worktree_badge: WorktreeBadge::None,
			actionable: false,
		}
	}

	fn labels(rows: &[Row]) -> Vec<(String, u8)> {
		rows
			.iter()
			.map(|r| {
				let text: String = r.label_runs.iter().map(|(s, _)| s.as_str()).collect();
				(text, r.depth)
			})
			.collect()
	}

	#[test]
	fn names_nest_into_folders_and_closed_folders_hide_children() {
		let names = ["a", "feat/x", "feat/y/z", "main"];
		let items: Vec<&&str> = names.iter().collect();
		let mut out = Vec::new();
		let keys = Keys::default();
		let hidden = nest(
			&items,
			|n: &&str| *n,
			&|_| false,
			&|_| (false, false),
			None,
			false,
			"b:",
			"",
			0,
			&mut keys.probe(),
			false,
			usize::MAX,
			&mut out,
			&leaf,
		);
		assert_eq!(hidden, 0);
		assert_eq!(labels(&out), [
			("a".into(), 0),
			("feat".into(), 0),
			("x".into(), 1),
			("y".into(), 1),
			("z".into(), 2),
			("main".into(), 0)
		]);
		let closed = Keys::from_iter([String::from("b:feat")]);
		let mut out = Vec::new();
		nest(
			&items,
			|n: &&str| *n,
			&|n| *n == "feat/y/z",
			&|_| (false, false),
			None,
			false,
			"b:",
			"",
			0,
			&mut closed.probe(),
			false,
			usize::MAX,
			&mut out,
			&leaf,
		);
		assert_eq!(labels(&out), [("a".into(), 0), ("feat".into(), 0), ("main".into(), 0)]);
		assert!(matches!(&out[1].item, Item::Folder { closed: true, .. }));
		assert!(out[1].cur, "collapsed folder propagates checked-out highlight");
		assert_eq!(out[1].slot1, Slot1Icon::CheckedOut);
		assert_eq!(out[1].meta, Meta::Text(String::from("2")), "the folder counts its branches");

		// Filtering auto-expands collapsed folders.
		let mut expanded = Vec::new();
		nest(
			&items,
			|n: &&str| *n,
			&|n| *n == "feat/y/z",
			&|_| (false, false),
			None,
			false,
			"b:",
			"",
			0,
			&mut closed.probe(),
			true,
			usize::MAX,
			&mut expanded,
			&leaf,
		);
		assert_eq!(labels(&expanded), [
			("a".into(), 0),
			("feat".into(), 0),
			("x".into(), 1),
			("y".into(), 1),
			("z".into(), 2),
			("main".into(), 0)
		]);
		assert!(!expanded[1].cur, "expanded folder does not steal checked-out highlight");
	}

	#[test]
	fn filtering_orders_siblings_by_descending_fuzzy_score() {
		let entries = [
			("alpha/f-e-a-t", 4_i64),
			("beta/low", 1_i64),
			("feat", 15_i64),
			("zeta/feat", 15_i64),
			("zeta/f-e", 2_i64),
		];
		let items: Vec<&(&str, i64)> = entries.iter().collect();
		let keys = Keys::default();
		let mut out = Vec::new();
		let score_fn = |e: &(&str, i64)| e.1;
		let leaf_entry = |e: &(&str, i64), label: String, depth: u8| leaf(&e.0, label, depth);
		tree(
			&items,
			|e| e.0,
			|_| false,
			|_| (false, false),
			Some(&score_fn as &dyn Fn(&(&str, i64)) -> i64),
			false,
			"b:",
			0,
			&mut keys.probe(),
			true,
			usize::MAX,
			&mut out,
			&leaf_entry,
		);
		assert_eq!(labels(&out), [
			("feat".into(), 0),
			("zeta".into(), 0),
			("feat".into(), 1),
			("f-e".into(), 1),
			("alpha".into(), 0),
			("f-e-a-t".into(), 1),
			("beta".into(), 0),
			("low".into(), 1),
		]);
	}

	#[test]
	fn a_full_tree_counts_the_branches_it_left_out_inside_and_after_a_folder() {
		let names = ["a", "feat/x", "feat/y/z", "main"];
		let items: Vec<&&str> = names.iter().collect();
		let keys = Keys::default();
		let mut out = Vec::new();
		let hidden = nest(
			&items,
			|n: &&str| *n,
			&|_| false,
			&|_| (false, false),
			None,
			false,
			"b:",
			"",
			0,
			&mut keys.probe(),
			false,
			3,
			&mut out,
			&leaf,
		);
		assert_eq!(labels(&out), [("a".into(), 0), ("feat".into(), 0), ("x".into(), 1)]);
		assert_eq!(hidden, 2, "feat/y/z and main are left out");
		assert_eq!(out[1].meta, Meta::Text(String::from("2")), "the folder still counts all of its");
	}

	#[test]
	fn remote_qualified_query_highlights_branch_name() {
		let (_, runs) = match_remote_branch("origin", "feature/login", "origin:log").unwrap();
		assert_eq!(runs, vec![
			("feature/".into(), false),
			("log".into(), true),
			("in".into(), false),
		]);
		let (dim, leaf) = split_runs(runs, 8);
		assert_eq!(dim, vec![("feature/".into(), false)]);
		assert_eq!(leaf, vec![("log".into(), true), ("in".into(), false)]);
	}

	#[test]
	fn range_between_handles_forward_and_backward_shift_selection() {
		let order: Vec<String> = ["a", "b", "c", "d"].into_iter().map(String::from).collect();
		assert_eq!(range_between(&order, Some("b"), "d"), vec!["b", "c", "d"]);
		assert_eq!(range_between(&order, Some("d"), "b"), vec!["b", "c", "d"]);
		assert_eq!(range_between(&order, None, "c"), vec!["c"]);
	}

	#[test]
	fn least_keeps_the_first_n_in_order() {
		let mut v = vec![5, 3, 9, 1, 7, 2];
		least(&mut v, 3, Ord::cmp);
		assert_eq!(v, [1, 2, 3]);
		let mut short = vec![2, 1];
		least(&mut short, 3, Ord::cmp);
		assert_eq!(short, [1, 2]);
	}

	#[test]
	fn stash_labels_drop_the_branch_prefix() {
		assert_eq!(stash_label("On main: fix later"), "fix later");
		assert_eq!(stash_label("WIP on feature/x: 1a2b3c4 subject"), "subject");
		assert_eq!(stash_label("custom: kept"), "custom: kept");
	}

	#[test]
	fn tags_order_by_version_with_prereleases_before_releases() {
		let mut tags = vec!["v0.9.0", "v1.0.0", "v0.10.0", "v1.0.0-rc1", "v1.1.0", "v1.0.0-rc2"];
		tags.sort_by(|a, b| version_cmp(b, a));
		assert_eq!(tags, ["v1.1.0", "v1.0.0", "v1.0.0-rc2", "v1.0.0-rc1", "v0.10.0", "v0.9.0"]);
		assert_eq!(version_cmp("v01", "v1"), Ordering::Equal);
	}

	#[test]
	fn empty_kinds_fold_into_one_line() {
		let (t, f) = (true, false);
		assert_eq!(fold_line([t, t, t, f, f, f]), "No stashes, worktrees or submodules");
		assert_eq!(fold_line([t, f, t, t, t, t]), "No remotes");
		assert_eq!(fold_line([t; 6]), "");
		// Explicitly shown or hidden sections are excluded from fold_line.
		let masked =
			fold_line_present([t, t, t, f, f, f], &[String::from("stashes")], &[String::from(
				"worktrees",
			)]);
		assert_eq!(fold_line(masked), "No submodules");
	}

	#[test]
	fn ref_target_of_covers_remote_headers_detached_head_and_worktrees() {
		assert_eq!(
			ref_target_of(&Item::Branch { name: String::from("main"), target: String::from("111") }),
			Some(RefTarget::branch("main"))
		);
		assert_eq!(
			ref_target_of(&Item::Remote {
				remote: String::from("origin"),
				name:   String::from("feat"),
				target: String::from("222"),
			}),
			Some(RefTarget::branch("origin/feat"))
		);
		assert_eq!(
			ref_target_of(&Item::Tag { name: String::from("v1.0.0"), target: String::from("111") }),
			Some(RefTarget::tag("v1.0.0"))
		);
		assert_eq!(
			ref_target_of(&Item::DetachedHead { target: String::from("deadbeef") }),
			Some(RefTarget::detached("deadbeef"))
		);
		assert_eq!(
			ref_target_of(&Item::Folder { key: String::from("r:origin"), closed: false }),
			Some(RefTarget::remote_header("origin"))
		);
		assert_eq!(
			ref_target_of(&Item::Folder { key: String::from("b:feature"), closed: false }),
			None
		);
		assert_eq!(
			ref_target_of(&Item::Worktree {
				path:   PathBuf::from("/tmp/wt"),
				kind:   WorktreeKind::Linked,
				branch: Some(String::from("feat/wt")),
			}),
			Some(RefTarget::branch("feat/wt"))
		);
		assert_eq!(
			ref_target_of(&Item::Worktree {
				path:   PathBuf::from("/tmp/wt-detached"),
				kind:   WorktreeKind::Linked,
				branch: None,
			}),
			None
		);
		assert_eq!(
			ref_target_of(&Item::Worktree {
				path:   PathBuf::from("/tmp/checkout"),
				kind:   WorktreeKind::Checkout,
				branch: Some(String::from("feat")),
			}),
			None
		);
	}
}
