//! The palette's git rows: commands on the focused repository, its
//! branches and loaded commits, and the diff surface's commands while a
//! file is open.
//!
//! They list while [`super::focused_root`] names a repository (Clone
//! repository… and Create repository… always): a few of each group in the
//! palette's All scope, every branch and loaded commit in its Git scope
//! (the toolbar's branch crumb opens it: [`branches`]).
//! The palette opens the focused repository when nothing showed it yet
//! ([`prepare`]).
//!
//! [`Context`] is a borrowed snapshot of the repository the rows read;
//! [`search`] turns it, a [`Scope`] and the typed query into ranked
//! [`Section`]s of [`Item`]s, which the palette lists among its own rows
//! ([`Listed`]). Choosing an item runs its [`Action`] on the repository's
//! [`Origin`] ([`run`]); actions are plain data so the registry can be
//! tested. Actions that show something in a git block (a diff, a commit,
//! the graph's search) use the focused block, else reveal one
//! ([`super::reveal`]).

use std::borrow::Cow;

use stencil_git::{
	model::{
		Branch, Commit, DiffRequest, Head, LfsOp, Oid, OperationKind, PullMode, RefVisibility,
		ResetMode, Scope as DiffScope, Snapshot, WorkingFile,
	},
	notes::{Level, Notes},
	ops::Op,
	repo::{OpenMode, RepoSession, RowAction, Selection, Travel},
	repos::Place,
	settings::GraphDensity,
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_textbuf::fuzzy::long_match;
use stencil_ui::{NodeId, Shortcut, ui};
use tern_icons::Icon;

use super::{
	Origin, changes, dialog, dialog::Form, diff::Zoom, editor, graph, menus, toolbar, travel,
};
use crate::view::{
	Tern,
	commands::Command,
	keymap::{self, GitKey},
	palette::{FIT, Field, Scope, rate, rate_row},
	prefs,
};

/// Most loaded commits the Commits group scans per keystroke (newest
/// first).
const COMMIT_SCAN: usize = 20_000;
/// Most rows a scoped list shows (bounds the DOM for huge ref lists).
const SCOPED_CAP: usize = 300;
/// Score of a commit whose id starts with the typed hex prefix: above any
/// match in a text.
const SHA_SCORE: f64 = 4.0 * FIT;
/// Half-life for frecency recency decay (7 days, in seconds).
const FRECENCY_HALF_LIFE_SECS: f64 = 7.0 * 86_400.0;

/// Frequency + recency entry for one palette command or branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrecencyEntry {
	count:     u32,
	last_used: i64,
}

/// Session frecency tracker for git palette ranking (exponential decay over
/// [`FRECENCY_HALF_LIFE_SECS`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frecency {
	entries: HashMap<String, FrecencyEntry>,
}

/// Maximum entries kept in [`Frecency`] so long-lived sessions never grow
/// unboundedly.
const FRECENCY_MAX_ENTRIES: usize = 256;

impl Frecency {
	/// Records one activation of `key` at Unix timestamp `now`.
	pub fn record(&mut self, key: &str, now: i64) {
		if !self.entries.contains_key(key) && self.entries.len() >= FRECENCY_MAX_ENTRIES {
			// Evict the entry with the lowest decayed boost (tie-break oldest).
			if let Some(evict) = self
				.entries
				.iter()
				.min_by(|(_, a), (_, b)| {
					let sa = Self::score(**a, now);
					let sb = Self::score(**b, now);
					sa.total_cmp(&sb)
						.then_with(|| a.last_used.cmp(&b.last_used))
				})
				.map(|(k, _)| k.clone())
			{
				self.entries.remove(&evict);
			}
		}
		let entry = self
			.entries
			.entry(key.to_owned())
			.or_insert(FrecencyEntry { count: 0, last_used: now });
		entry.count = entry.count.saturating_add(1);
		entry.last_used = entry.last_used.max(now);
	}

	fn score(entry: FrecencyEntry, now: i64) -> f64 {
		let age_secs = (now - entry.last_used).max(0) as f64;
		let decay = 0.5_f64.powf(age_secs / FRECENCY_HALF_LIFE_SECS);
		f64::from(entry.count).ln_1p() * 4.0 * decay
	}

	/// Computes the additive ranking boost for `key` at Unix timestamp `now`.
	#[must_use]
	pub fn boost(&self, key: &str, now: i64) -> f64 {
		let Some(entry) = self.entries.get(key) else {
			return 0.0;
		};
		Self::score(*entry, now)
	}
}

/// Detects the live `SEARCH_COMMITS` domain prefix (`commits:`, `commit:`, `#`)
/// and returns the commit sub-query when present.
#[must_use]
pub fn parse_commit_search_domain(query: &str) -> Option<&str> {
	let q = query.trim_start();
	for prefix in ["commits:", "commit:", "#"] {
		if let Some(rest) = q.strip_prefix(prefix) {
			return Some(rest.trim());
		}
		if q
			.get(..prefix.len())
			.is_some_and(|head| head.eq_ignore_ascii_case(prefix))
		{
			return Some(q[prefix.len()..].trim());
		}
	}
	None
}

/// A palette section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
	/// Diff surface commands (the editor variant), while a diff is open.
	Editor,
	/// Git commands.
	Commands,
	/// Branches to check out.
	Branches,
	/// Loaded commits to jump to.
	Commits,
}

impl Group {
	/// The section header (the palette groups its rows by it).
	pub fn title(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Editor => tr!("git.palette.diff"),
			Self::Commands => "Git".into(),
			Self::Branches => tr!("git.palette.branches"),
			Self::Commits => tr!("git.palette.commits"),
		}
	}

	/// Rows shown in `scope`, with or without a query. The All scope lists
	/// every command, as it does the palette's own, and a few refs and
	/// commits (their scopes list the rest).
	const fn cap(self, scope: Scope, querying: bool) -> usize {
		match (scope, querying) {
			(Scope::All, false) => match self {
				Self::Editor | Self::Commands => SCOPED_CAP,
				Self::Branches | Self::Commits => 5,
			},
			(Scope::All, true) => match self {
				Self::Editor | Self::Commands => SCOPED_CAP,
				Self::Branches => 8,
				Self::Commits => 10,
			},
			_ => SCOPED_CAP,
		}
	}
}

/// What leads a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lead {
	/// An icon tile.
	Icon(Icon),
	/// The author's avatar.
	Avatar {
		/// Author name.
		name:  String,
		/// Author email.
		email: String,
	},
}

/// What trails a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hint {
	/// Nothing.
	None,
	/// The keys the keymap runs this keymap action by (rebindable).
	Keys(keymap::Action),
	/// A view's own fixed chord, spelled as keybinds spell it
	/// (`cmd+enter`).
	Chord(&'static str),
	/// Dim text (`current`, `3d ago`).
	Text(String),
}

/// What choosing an item does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
	/// Next hunk in the open diff.
	NextChange,
	/// Previous hunk in the open diff.
	PrevChange,
	/// Next changed file in the open diff's list.
	NextFile,
	/// Previous changed file in the open diff's list.
	PrevFile,
	/// Wrap (or stop wrapping) long diff lines.
	ToggleWrap,
	/// Cycle diff whitespace handling.
	CycleWhitespace,
	/// Show a Markdown diff rendered, or its source lines again.
	ToggleRendered,
	/// Show or hide inline git blame in the diff / file / history surface.
	ToggleBlame,
	/// Toggle syntax highlighting in diff views.
	ToggleSyntaxHighlight,
	/// Reveal more unchanged lines around the current hunk.
	ExpandContext,
	/// Reveal every unchanged line, or fold them again.
	AllContext,
	/// Stage the unstaged changes a description matches, with AI.
	AiStage,
	/// Flip split / unified diffs.
	ToggleSplit,
	/// Show the open file (or the current context's first file) in a mode.
	View(OpenMode),
	/// Flip the open file between history and diff.
	ToggleHistory,
	/// Close the diff surface.
	CloseDiff,
	/// Step the diff text size.
	Zoom(Zoom),
	/// Back or forward through selections and opened diffs.
	Travel(Travel),
	/// Find in the open diff.
	FindInDiff,
	/// Stage (`true`) or unstage the open working-tree file.
	StageOpen(bool),
	/// Open the open file in the external editor.
	#[cfg(desktop)]
	EditOpen,
	/// Open the open diff in the external diff tool.
	#[cfg(desktop)]
	ExternalDiff,
	/// Edit the open working-tree file inline.
	EditFile,
	/// Stage, unstage or discard the picked diff rows.
	Rows(RowAction),
	/// Commit the composer (and push).
	Commit {
		/// Push afterwards.
		push: bool,
	},
	/// The new-branch form.
	CreateBranch,
	/// Fetch every remote.
	Fetch,
	/// Pull (the preferred mode when `None`).
	Pull(Option<PullMode>),
	/// Push the current branch.
	Push,
	/// Force-push the current branch with lease (confirmed).
	ForcePush,
	/// Stage every change.
	StageAll,
	/// Unstage everything.
	UnstageAll,
	/// Stash every change.
	Stash,
	/// Stash with a message (form).
	StashMessage,
	/// Pop the newest stash.
	PopStash,
	/// Apply the newest stash, keeping it.
	ApplyStash,
	/// Toggle amend in the composer.
	ToggleAmend,
	/// Path list / tree in file lists.
	TogglePathTree,
	/// Switch the commit graph between Rich and Compact density.
	ToggleGraphDensity,
	/// Select the working tree (the Files pane's Changes tab).
	SelectWip,
	/// Undo the newest operation.
	Undo,
	/// Redo the newest undone operation.
	Redo,
	/// Open a shell block in the repository.
	OpenTerminal,
	/// Open the repository in the external editor.
	#[cfg(desktop)]
	ExternalEditor,
	/// Search the graph.
	SearchCommits,
	/// Explain (or recompose) the selected commit with AI.
	ExplainAi,
	/// Write a message for the staged changes with AI.
	ComposeAi,
	/// Open Interactive Rebase onto `base` (`None` for root).
	InteractiveRebase {
		/// Base ref or commit OID.
		base:  Option<String>,
		/// Display label for `base`.
		label: String,
	},
	/// Open Interactive Cherry-Pick for the selected commit(s).
	InteractiveCherryPick(Vec<Oid>),
	/// Open inline historical commit reword on a commit.
	RewordCommit(Oid),
	/// The add-remote form.
	AddRemote,
	/// Continue the in-progress operation.
	Continue,
	/// Abort the in-progress operation.
	Abort,
	/// Check out the selected commit (detached).
	CheckoutCommit(Oid),
	/// New branch at the selected commit.
	BranchHere(Oid),
	/// New tag at the selected commit.
	TagHere(Oid),
	/// Cherry-pick the selected commit.
	CherryPick(Oid),
	/// Revert the selected commit.
	Revert(Oid),
	/// Reset the current branch to the selected commit (hard is confirmed).
	Reset(Oid, ResetMode),
	/// Rewrite `HEAD`'s message (form).
	EditMessage,
	/// Copy a commit id.
	CopySha(Oid),
	/// Copy the current branch name.
	CopyBranch(String),
	/// Save the selected commit as a patch (form).
	SavePatch(Oid),
	/// A `git lfs` subcommand.
	Lfs(LfsOp),
	/// Optimize the repository (`git maintenance run` / `git gc --auto`).
	Maintenance,
	/// Re-read the repository.
	Refresh,
	/// Select `HEAD` in the graph.
	JumpHead,
	/// Toggle Smart Branches mode for the commit graph.
	ToggleSmartBranches,
	/// Solo (or unsolo) the currently checked-out branch.
	ToggleSoloHead(String),
	/// Clear soloing and Smart Branches, keeping any underlying hide filters.
	ClearSolo,
	/// Reset all hide/solo/Smart Branches graph visibility filters.
	ResetVisibility,
	/// Pin (or unpin) `full_ref` to column 0 of the commit graph.
	TogglePin(String),
	/// Jump to the pinned branch's tip commit.
	JumpPinned,
	/// Clear the pinned branch.
	UnpinBranch,
	/// The clone form.
	CloneRepo,
	/// The create-repository form.
	InitRepo,
	/// Open Preferences › Git.
	Prefs,
	/// List another palette scope.
	Scope(Scope),
	/// Check out a branch (`origin/x` makes a tracking branch).
	Checkout(String),
	/// Select a commit and scroll the graph to it.
	Jump(Oid),
	/// Open the Branch Cleanup wizard (merged / gone branches).
	BranchCleanup,
	/// Deepen a shallow repository (`git fetch --deepen=<n>`).
	Deepen(u32),
	/// Unshallow a shallow repository (`git fetch --unshallow`).
	Unshallow,
	/// Open the Add Submodule dialog.
	AddSubmodule,
	/// Update all submodules (`--init --recursive`).
	UpdateSubmodules,
	/// Sync submodule URLs.
	SyncSubmodules,
	/// Open the Add Worktree dialog.
	AddWorktree,
	/// Prune stale worktree metadata.
	PruneWorktrees,
	/// Toggle Right vs Bottom inspector dock.
	ToggleDock,
}

impl Action {
	/// Stable frecency key for this action (omits transient commit OIDs).
	fn frecency_key(&self) -> Option<String> {
		Some(match self {
			Self::Checkout(name) => format!("branch:{name}"),
			Self::Fetch => String::from("cmd:fetch"),
			Self::Pull(mode) => format!("cmd:pull:{mode:?}"),
			Self::Push => String::from("cmd:push"),
			Self::ForcePush => String::from("cmd:force_push"),
			Self::Commit { push } => format!("cmd:commit:{push}"),
			Self::CreateBranch => String::from("cmd:create_branch"),
			Self::StageAll => String::from("cmd:stage_all"),
			Self::UnstageAll => String::from("cmd:unstage_all"),
			Self::Stash => String::from("cmd:stash"),
			Self::StashMessage => String::from("cmd:stash_msg"),
			Self::PopStash => String::from("cmd:pop_stash"),
			Self::ApplyStash => String::from("cmd:apply_stash"),
			Self::SelectWip => String::from("cmd:select_wip"),
			Self::Undo => String::from("cmd:undo"),
			Self::Redo => String::from("cmd:redo"),
			Self::SearchCommits => String::from("cmd:search_commits"),
			Self::ExplainAi => String::from("cmd:explain_ai"),
			Self::ComposeAi => String::from("cmd:compose_ai"),
			Self::AiStage => String::from("cmd:ai_stage"),
			Self::AddRemote => String::from("cmd:add_remote"),
			Self::BranchCleanup => String::from("cmd:branch_cleanup"),
			Self::Deepen(_) => String::from("cmd:deepen"),
			Self::Unshallow => String::from("cmd:unshallow"),
			Self::AddSubmodule => String::from("cmd:add_submodule"),
			Self::UpdateSubmodules => String::from("cmd:update_submodules"),
			Self::SyncSubmodules => String::from("cmd:sync_submodules"),
			Self::AddWorktree => String::from("cmd:add_worktree"),
			Self::PruneWorktrees => String::from("cmd:prune_worktrees"),
			Self::ToggleDock => String::from("cmd:toggle_dock"),
			Self::Refresh => String::from("cmd:refresh"),
			Self::JumpHead => String::from("cmd:jump_head"),
			Self::CloneRepo => String::from("cmd:clone"),
			Self::InitRepo => String::from("cmd:init"),
			Self::Prefs => String::from("cmd:prefs"),
			_ => return None,
		})
	}
}

/// One palette row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
	/// Its section.
	pub group:    Group,
	/// Fuzzy-matched, highlighted label.
	pub label:    String,
	/// Secondary text, matched when the label is not.
	pub sub:      Option<String>,
	/// Extra words matched last (synonyms, the git command name).
	pub keywords: &'static str,
	/// Leading visual.
	pub lead:     Lead,
	/// Trailing hint.
	pub hint:     Hint,
	/// Destructive (tinted).
	pub danger:   bool,
	/// What choosing it does.
	pub action:   Action,
}

impl Item {
	/// An item with an icon and no sub, hint or keywords.
	fn new(group: Group, label: impl Into<String>, icon: Icon, action: Action) -> Self {
		Self {
			group,
			label: label.into(),
			sub: None,
			keywords: "",
			lead: Lead::Icon(icon),
			hint: Hint::None,
			danger: false,
			action,
		}
	}

	/// Sets the sub text.
	fn sub(mut self, sub: impl Into<String>) -> Self {
		self.sub = Some(sub.into());
		self
	}

	/// Sets the keywords.
	const fn keys(mut self, keywords: &'static str) -> Self {
		self.keywords = keywords;
		self
	}

	/// Shows the keys of git keymap action `key`.
	fn kbd(mut self, key: GitKey) -> Self {
		self.hint = Hint::Keys(keymap::Action::Git(key));
		self
	}

	/// Shows the keys of palette command `command`.
	fn command(mut self, command: Command) -> Self {
		self.hint = Hint::Keys(keymap::Action::Run(command));
		self
	}

	/// Shows a view's own fixed chord.
	fn chord(mut self, spelled: &'static str) -> Self {
		self.hint = Hint::Chord(spelled);
		self
	}

	/// Sets a text hint.
	fn note(mut self, text: impl Into<String>) -> Self {
		self.hint = Hint::Text(text.into());
		self
	}

	/// Marks it destructive.
	const fn danger(mut self) -> Self {
		self.danger = true;
		self
	}

	/// The icon the palette's row tile shows (avatars replace it:
	/// [`decorate`]).
	pub const fn icon(&self) -> Icon {
		match self.lead {
			Lead::Icon(icon) => icon,
			Lead::Avatar { .. } => Icon::Commit,
		}
	}
}

/// A ranked item: the item and its highlighted label chars.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
	/// The item.
	pub item:  Item,
	/// Rank (higher first).
	pub score: f64,
	/// Label char indices to highlight.
	pub marks: Vec<usize>,
}

/// One shown section.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
	/// Which.
	pub group: Group,
	/// Shown rows, best first while querying.
	pub hits:  Vec<Hit>,
	/// Matches beyond the shown rows.
	pub more:  usize,
}

/// The rows the palette lists now: its `Action::Git(n)` rows are
/// `hits[n]`; `more` counts each group's matches beyond them.
#[derive(Debug, Default)]
pub struct Listed {
	/// The listed rows, in listing order.
	pub hits: Vec<Hit>,
	/// Matches beyond the shown rows, per group.
	pub more: Vec<(Group, usize)>,
}

/// The open diff, as the editor commands see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenCtx {
	/// Diff, file or history.
	pub mode:      OpenMode,
	/// Working-tree side (`Some(true)` staged, `Some(false)` unstaged).
	pub wip:       Option<bool>,
	/// Rows are picked (line staging).
	pub picked:    bool,
	/// The diff has hunks to step through.
	pub has_hunk:  bool,
	/// The working-tree file can be edited (in a file block).
	pub can_edit:  bool,
	/// A Markdown file's diff, which can show rendered.
	pub markdown:  bool,
	/// Inline blame is available for the open file (not media, binary, or
	/// rendered Markdown).
	pub can_blame: bool,
}

/// The focused repository, as the palette sees it.
#[derive(Clone, Debug)]
pub struct RepoCtx<'a> {
	/// `HEAD`.
	pub head:       &'a Head,
	/// Local and remote-tracking branches.
	pub branches:   &'a [Branch],
	/// Loaded commits, newest first.
	pub commits:    &'a [Commit],
	/// Changed working-tree files.
	pub files:      &'a [WorkingFile],
	/// Stash entries.
	pub stashes:    usize,
	/// An in-progress merge / rebase / cherry-pick / revert.
	pub operation:  Option<OperationKind>,
	/// The open diff.
	pub open:       Option<OpenCtx>,
	/// The single selected commit.
	pub selected:   Option<&'a str>,
	/// The composer amends.
	pub amend:      bool,
	/// Label of the operation undo would revert.
	pub undo:       Option<String>,
	/// Label of the operation redo would re-apply.
	pub redo:       Option<String>,
	/// There is a selection or diff to go back to.
	pub back:       bool,
	/// There is a step back to undo.
	pub forward:    bool,
	/// The file View diff / View file / File history open without a diff
	/// open (the first changed file, or the selected commit's first file).
	pub file:       Option<DiffRequest>,
	/// Active graph ref visibility and pinned-branch state.
	pub visibility: &'a RefVisibility,
	/// The repository is a shallow clone (`Deepen` / `Unshallow` available).
	pub shallow:    bool,
	/// The repository is on this machine: the external editor opens it.
	#[cfg(desktop)]
	pub here:       bool,
}

/// Everything the git rows list, borrowed from the app.
#[derive(Clone, Debug)]
pub struct Context<'a> {
	/// The focused repository, once open.
	pub repo:    Option<RepoCtx<'a>>,
	/// Diffs render side by side.
	pub split:   bool,
	/// Inline git blame is shown in the diff / file / history surface.
	pub blame:   bool,
	/// File lists render as trees.
	pub tree:    bool,
	/// Commit graph lane density.
	pub density: GraphDensity,
	/// Whether the app is currently in phone mode (desktop-only commands
	/// hidden).
	pub phone:   bool,
	/// Unix seconds (for ages).
	pub now:     i64,
}

/// The ranked sections for `query` in `scope`.
pub fn search(ctx: &Context<'_>, scope: Scope, query: &str) -> Vec<Section> {
	search_with_frecency(ctx, scope, query, None)
}

/// The ranked sections for `query` in `scope`, applying optional [`Frecency`]
/// boosts and handling the live `SEARCH_COMMITS` domain prefix (`commits:`,
/// `#`).
pub fn search_with_frecency(
	ctx: &Context<'_>,
	scope: Scope,
	query: &str,
	frecency: Option<&Frecency>,
) -> Vec<Section> {
	let _span = tracing::trace_span!("git_palette_search").entered();
	let q = query.trim();
	if matches!(scope, Scope::All | Scope::Git)
		&& let Some(commit_q) = parse_commit_search_domain(q)
	{
		let cap = SCOPED_CAP;
		let (hits, total) = commits(ctx, commit_q, cap);
		if hits.is_empty() {
			return Vec::new();
		}
		let more = total.saturating_sub(cap);
		return vec![Section { group: Group::Commits, hits, more }];
	}
	let querying = !q.is_empty();
	let groups: &[Group] = match scope {
		Scope::All => &[Group::Editor, Group::Commands, Group::Branches, Group::Commits],
		Scope::Commands => &[Group::Editor, Group::Commands],
		Scope::Git => &[Group::Branches, Group::Commits],
		_ => &[],
	};
	groups
		.iter()
		.filter_map(|&group| {
			let cap = group.cap(scope, querying);
			let (mut hits, total) = match group {
				Group::Editor => counted(rank(editor_items(ctx), q)),
				Group::Commands => {
					let mut hits = rank(commands(ctx, q), q);
					apply_frecency(&mut hits, frecency, ctx.now, querying);
					counted(hits)
				},
				Group::Branches => branch_hits(ctx, q, cap, frecency),
				Group::Commits => commits(ctx, q, cap),
			};
			if hits.is_empty() {
				return None;
			}
			let more = total.saturating_sub(cap);
			hits.truncate(cap);
			Some(Section { group, hits, more })
		})
		.collect()
}

/// Applies frecency boost to ranked hits and re-sorts stably when any hit
/// received a boost.
fn apply_frecency(hits: &mut [Hit], frecency: Option<&Frecency>, now: i64, querying: bool) {
	let Some(frecency) = frecency else {
		return;
	};
	let mut boosted = false;
	for hit in hits.iter_mut() {
		if let Some(key) = hit.item.action.frecency_key() {
			let bonus = frecency.boost(&key, now);
			if bonus > 0.0 {
				hit.score += bonus;
				boosted = true;
			}
		}
	}
	if boosted && querying {
		hits.sort_by(|a, b| b.score.total_cmp(&a.score));
	}
}

/// [`long_match`] of `query` in a commit subject or author, a little under
/// a short label with the same hits so commands stay first.
fn long_hit(query: &str, text: &str, field: Field) -> Option<(f64, Vec<usize>)> {
	long_match(query, text).map(|m| (rate(&m, text, field) - 0.5, m.hits))
}

/// Hits with how many match: all of them.
fn counted(hits: Vec<Hit>) -> (Vec<Hit>, usize) {
	let total = hits.len();
	(hits, total)
}

/// Matches `query` against an item: the label (highlighted), the sub line
/// and the keywords.
fn score(item: &Item, query: &str) -> Option<(f64, Vec<usize>)> {
	score_parts(query, &item.label, item.sub.as_deref(), item.keywords)
}

/// [`score`] of an item with this label, sub line and keywords.
fn score_parts(
	query: &str,
	label: &str,
	sub: Option<&str>,
	keywords: &str,
) -> Option<(f64, Vec<usize>)> {
	let sub = sub.map(|s| (s, Field::Detail));
	rate_row(query, label, sub.into_iter().chain([(keywords, Field::Keyword)]))
}

/// Keeps the items matching `query`, best first (registry order breaks
/// ties and orders everything without a query).
fn rank(items: Vec<Item>, query: &str) -> Vec<Hit> {
	let mut hits: Vec<Hit> = items
		.into_iter()
		.filter_map(|item| {
			let (score, marks) = score(&item, query)?;
			Some(Hit { item, score, marks })
		})
		.collect();
	if !query.is_empty() {
		hits.sort_by(|a, b| b.score.total_cmp(&a.score));
	}
	hits
}

/// The editor variant: diff-surface commands while a diff is open.
fn editor_items(ctx: &Context<'_>) -> Vec<Item> {
	let Some(open) = ctx.repo.as_ref().and_then(|r| r.open) else {
		return Vec::new();
	};
	let g = Group::Editor;
	let mut items = Vec::new();
	if open.has_hunk {
		items.push(
			Item::new(g, tr!("git.palette.next_change"), Icon::Chev, Action::NextChange)
				.kbd(GitKey::NextHunk)
				.keys("hunk down"),
		);
		items.push(
			Item::new(g, tr!("git.palette.previous_change"), Icon::ChevUp, Action::PrevChange)
				.kbd(GitKey::PrevHunk)
				.keys("hunk up"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.next_file"), Icon::ChevR, Action::NextFile)
			.kbd(GitKey::NextFile)
			.keys("file down"),
	);
	items.push(
		Item::new(g, tr!("git.palette.previous_file"), Icon::Back, Action::PrevFile)
			.kbd(GitKey::PrevFile)
			.keys("file up"),
	);
	if open.mode != OpenMode::History {
		items.push(
			Item::new(g, tr!("git.palette.toggle_line_wrap"), Icon::Type, Action::ToggleWrap)
				.kbd(GitKey::Wrap)
				.keys("wrap long lines"),
		);
		items.push(
			Item::new(
				g,
				tr!("git.palette.cycle_whitespace_handling"),
				Icon::Funnel,
				Action::CycleWhitespace,
			)
			.kbd(GitKey::Whitespace)
			.keys("ignore whitespace formatting imports"),
		);
		items.push(
			Item::new(
				g,
				tr!("git.palette.toggle_syntax_highlighting"),
				Icon::Code,
				Action::ToggleSyntaxHighlight,
			)
			.keys("syntax highlight color code plain"),
		);
	}
	if open.markdown {
		items.push(
			Item::new(
				g,
				tr!("git.palette.toggle_rendered_markdown"),
				Icon::Eye,
				Action::ToggleRendered,
			)
			.keys("markdown rendered render preview source raw"),
		);
	}
	if open.mode != OpenMode::File {
		items.push(
			Item::new(g, tr!("git.palette.expand_context"), Icon::Unfold, Action::ExpandContext)
				.kbd(GitKey::ExpandContext)
				.keys("show more unchanged lines around the change"),
		);
		items.push(
			Item::new(
				g,
				tr!("git.palette.toggle_all_unchanged_lines"),
				Icon::Unfold,
				Action::AllContext,
			)
			.kbd(GitKey::AllContext)
			.keys("expand collapse fold unfold full context"),
		);
	}
	let (split_label, split_icon) = if ctx.split {
		(tr!("git.palette.unified_view"), Icon::Unified)
	} else {
		(tr!("git.palette.split_view"), Icon::Split)
	};
	items.push(
		Item::new(g, split_label, split_icon, Action::ToggleSplit)
			.keys("toggle split view side by side layout"),
	);
	if open.mode != OpenMode::Diff {
		items.push(
			Item::new(g, tr!("git.palette.view_diff"), Icon::Diff, Action::View(OpenMode::Diff))
				.keys("toggle diff view"),
		);
	}
	if open.mode != OpenMode::File {
		items.push(
			Item::new(g, tr!("git.palette.view_file"), Icon::File, Action::View(OpenMode::File))
				.keys("toggle file view whole"),
		);
	}
	let history = if open.mode == OpenMode::History {
		tr!("git.palette.hide_file_history")
	} else {
		tr!("git.palette.file_history")
	};
	items.push(
		Item::new(g, history, Icon::History, Action::ToggleHistory)
			.kbd(GitKey::FileHistory)
			.keys("toggle file history log"),
	);
	if !ctx.phone && open.can_blame {
		let blame_label = if ctx.blame {
			tr!("git.palette.hide_blame")
		} else {
			tr!("git.palette.show_blame")
		};
		items.push(
			Item::new(g, blame_label, Icon::Commit, Action::ToggleBlame)
				.keys("toggle git blame annotate author line"),
		);
	}
	let find = if open.mode == OpenMode::File {
		tr!("git.palette.find_in_file")
	} else {
		tr!("git.palette.find_in_diff")
	};
	items.push(
		Item::new(g, find, Icon::Search, Action::FindInDiff)
			.kbd(GitKey::Find)
			.keys("search"),
	);
	if open.can_edit {
		items.push(
			Item::new(g, tr!("git.palette.edit_file"), Icon::Pen, Action::EditFile)
				.kbd(GitKey::Edit)
				.keys("change modify write text"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.larger_text"), Icon::Plus, Action::Zoom(Zoom::In))
			.command(Command::FontUp)
			.keys("zoom in font size bigger pinch"),
	);
	items.push(
		Item::new(g, tr!("git.palette.smaller_text"), Icon::Minus, Action::Zoom(Zoom::Out))
			.command(Command::FontDown)
			.keys("zoom out font size pinch"),
	);
	items.push(
		Item::new(g, tr!("git.palette.default_text_size"), Icon::Type, Action::Zoom(Zoom::Reset))
			.command(Command::FontReset)
			.keys("zoom reset actual font size"),
	);
	match open.wip {
		Some(false) => {
			if open.picked {
				items.push(
					Item::new(
						g,
						tr!("git.palette.stage_selected_lines"),
						Icon::Plus,
						Action::Rows(RowAction::Stage),
					)
					.kbd(GitKey::Stage)
					.keys("add hunk"),
				);
				items.push(
					Item::new(
						g,
						tr!("git.palette.discard_selected_lines"),
						Icon::Trash,
						Action::Rows(RowAction::Discard),
					)
					.kbd(GitKey::DiscardLines)
					.danger()
					.keys("revert"),
				);
			}
			items.push(
				Item::new(g, tr!("git.palette.stage_file"), Icon::Plus, Action::StageOpen(true))
					.keys("add"),
			);
		},
		Some(true) => {
			if open.picked {
				items.push(
					Item::new(
						g,
						tr!("git.palette.unstage_selected_lines"),
						Icon::Minus,
						Action::Rows(RowAction::Unstage),
					)
					.kbd(GitKey::Stage),
				);
			}
			items.push(Item::new(
				g,
				tr!("git.palette.unstage_file"),
				Icon::Minus,
				Action::StageOpen(false),
			));
		},
		None => {},
	}
	#[cfg(desktop)]
	if ctx.repo.as_ref().is_some_and(|r| r.here) {
		if open.mode != OpenMode::History {
			items.push(
				Item::new(
					g,
					tr!("git.palette.open_in_external_diff_tool"),
					Icon::Diff,
					Action::ExternalDiff,
				)
				.kbd(GitKey::ExternalDiff)
				.keys("difftool meld opendiff compare external"),
			);
		}
		items.push(
			Item::new(
				g,
				tr!("git.palette.open_file_in_external_editor"),
				Icon::Open,
				Action::EditOpen,
			)
			.keys("code"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.close_diff"), Icon::X, Action::CloseDiff).chord("escape"),
	);
	items
}

/// Git commands in suggestion order; only those that apply now.
fn commands(ctx: &Context<'_>, query: &str) -> Vec<Item> {
	let g = Group::Commands;
	let mut items = Vec::new();
	if let Some(repo) = &ctx.repo {
		repo_commands(ctx, repo, query, &mut items);
	}
	items.extend([
		Item::new(g, tr!("git.palette.clone_repository"), Icon::Download, Action::CloneRepo)
			.keys("git clone url"),
		Item::new(g, tr!("git.palette.create_repository"), Icon::Plus, Action::InitRepo)
			.keys("init new"),
	]);
	items
}

/// Commands that need a repository.
fn repo_commands(ctx: &Context<'_>, repo: &RepoCtx<'_>, query: &str, items: &mut Vec<Item>) {
	let g = Group::Commands;
	let staged = repo.files.iter().filter(|f| f.staged.is_some()).count();
	let unstaged = repo.files.iter().filter(|f| f.unstaged.is_some()).count();
	let branch = repo.head.branch();
	items.push(
		Item::new(g, tr!("git.palette.fetch_all"), Icon::Fetch, Action::Fetch)
			.keys("fetch all remotes sync update"),
	);
	items.push(
		Item::new(g, tr!("git.palette.pull"), Icon::Pull, Action::Pull(None))
			.keys("sync download merge integrate"),
	);
	items.push(
		Item::new(g, tr!("git.palette.push"), Icon::Push, Action::Push).keys("upload publish sync"),
	);
	if staged > 0 || repo.amend {
		let label = if repo.amend {
			tr!("git.palette.amend_last_commit")
		} else {
			tr!("git.palette.commit")
		};
		items.push(
			Item::new(g, label, Icon::Commit, Action::Commit { push: false })
				.sub(tr!("git.palette.staged_staged", staged = staged))
				.chord("cmd+enter")
				.keys("commit staged changes"),
		);
		items.push(Item::new(g, tr!("git.palette.commit_and_push"), Icon::Push, Action::Commit {
			push: true,
		}));
	}
	if unstaged > 0 {
		items.push(
			Item::new(g, tr!("git.palette.stage_all_changes"), Icon::Plus, Action::StageAll)
				.sub(tr!("git.palette.unstaged_unstaged", unstaged = unstaged))
				.keys("add all"),
		);
	}
	if staged > 0 {
		items.push(
			Item::new(g, tr!("git.palette.unstage_all_changes"), Icon::Minus, Action::UnstageAll)
				.sub(tr!("git.palette.staged_staged", staged = staged)),
		);
	}
	if !repo.files.is_empty() {
		items.push(
			Item::new(g, tr!("git.palette.stash_changes"), Icon::Stash, Action::Stash)
				.keys("stash push save shelve wip"),
		);
		items.push(
			Item::new(
				g,
				tr!("git.palette.stash_changes_with_message"),
				Icon::Stash,
				Action::StashMessage,
			)
			.keys("shelve save wip"),
		);
	}
	if repo.stashes > 0 {
		items.push(
			Item::new(g, tr!("git.palette.pop_stash"), Icon::Stash, Action::PopStash)
				.sub("stash@{0}")
				.keys("stash pop apply drop unshelve restore"),
		);
		items.push(
			Item::new(g, tr!("git.palette.apply_stash"), Icon::Stash, Action::ApplyStash)
				.sub("stash@{0}")
				.keys("keep unshelve restore"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.create_branch"), Icon::Branch, Action::CreateBranch)
			.kbd(GitKey::NewBranch)
			.keys("new branch"),
	);
	items.push(
		Item::new(g, tr!("git.palette.switch_branch"), Icon::Branch, Action::Scope(Scope::Git))
			.keys("checkout"),
	);
	items.push(
		Item::new(
			g,
			tr!("git.palette.view_working_directory_changes"),
			Icon::Diff,
			Action::SelectWip,
		)
		.kbd(GitKey::SelectWip)
		.keys("wip working tree status"),
	);
	if repo.open.is_none() && repo.file.is_some() {
		items.push(Item::new(
			g,
			tr!("git.palette.view_diff"),
			Icon::Diff,
			Action::View(OpenMode::Diff),
		));
		items.push(Item::new(
			g,
			tr!("git.palette.view_file"),
			Icon::File,
			Action::View(OpenMode::File),
		));
		items.push(
			Item::new(g, tr!("git.palette.file_history"), Icon::History, Action::ToggleHistory)
				.kbd(GitKey::FileHistory)
				.keys("toggle file history"),
		);
	}
	let amend = if repo.amend {
		tr!("git.palette.stop_amending")
	} else {
		tr!("git.palette.amend_last_commit_2")
	};
	items.push(Item::new(g, amend, Icon::Pen, Action::ToggleAmend).keys("toggle amend"));
	let tree = if ctx.tree {
		tr!("git.palette.show_files_as_list")
	} else {
		tr!("git.palette.show_files_as_tree")
	};
	items.push(Item::new(g, tree, Icon::Tree, Action::TogglePathTree).keys("toggle path tree"));
	if !ctx.phone {
		let density = match ctx.density {
			GraphDensity::Rich => tr!("git.palette.compact_graph_density"),
			GraphDensity::Compact => tr!("git.palette.rich_graph_density"),
		};
		items.push(
			Item::new(g, density, Icon::Commit, Action::ToggleGraphDensity)
				.keys("toggle graph density mode rich compact lanes"),
		);
	}
	if let Some(label) = &repo.undo {
		items.push(
			Item::new(g, tr!("git.palette.undo_label", label = label), Icon::Undo, Action::Undo)
				.kbd(GitKey::Undo),
		);
	}
	if let Some(label) = &repo.redo {
		items.push(
			Item::new(g, tr!("git.palette.redo_label", label = label), Icon::Redo, Action::Redo)
				.kbd(GitKey::Redo),
		);
	}
	if repo.back {
		items.push(
			Item::new(g, tr!("git.palette.go_back"), Icon::Back, Action::Travel(Travel::Back))
				.kbd(GitKey::Back)
				.keys("previous selection history navigate swipe"),
		);
	}
	if repo.forward {
		items.push(
			Item::new(g, tr!("git.palette.go_forward"), Icon::ChevR, Action::Travel(Travel::Forward))
				.kbd(GitKey::Forward)
				.keys("next selection history navigate swipe"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.open_terminal_here"), Icon::Terminal, Action::OpenTerminal)
			.keys("shell console external"),
	);
	items.push(
		Item::new(g, tr!("git.palette.search_commits"), Icon::Search, Action::SearchCommits)
			.kbd(GitKey::Find)
			.keys("find graph"),
	);
	if let Some(id) = repo.selected {
		selected_commands(repo, id, query, ctx.phone, items);
	}
	if staged > 0 {
		items.push(
			Item::new(
				g,
				tr!("git.palette.compose_commit_message_with_ai"),
				Icon::Sparkle,
				Action::ComposeAi,
			)
			.keys("ai write"),
		);
	}
	if unstaged > 0 {
		items.push(
			Item::new(g, tr!("git.palette.stage_with_ai"), Icon::Wand, Action::AiStage)
				.keys("ai filter select stage"),
		);
	}
	if let Some(op) = repo.operation {
		let op = op.label();
		items.push(
			Item::new(g, tr!("git.palette.continue_op", op = &op), Icon::Play, Action::Continue)
				.keys("resume"),
		);
		items.push(
			Item::new(g, tr!("git.palette.abort_op", op = &op), Icon::Stop, Action::Abort)
				.danger()
				.keys("cancel"),
		);
	}
	for mode in [PullMode::FastForwardOnly, PullMode::Merge, PullMode::Rebase, PullMode::FastForward]
	{
		items.push(
			Item::new(
				g,
				tr!("git.palette.pull_value", value = mode.label()),
				Icon::Pull,
				Action::Pull(Some(mode)),
			)
			.keys("sync download integrate"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.force_push_with_lease"), Icon::Push, Action::ForcePush)
			.danger()
			.keys("push force overwrite"),
	);
	items.push(
		Item::new(g, tr!("git.palette.add_remote"), Icon::Globe, Action::AddRemote)
			.keys("github gitea url upstream origin"),
	);
	items.push(
		Item::new(g, tr!("git.toolbar.clean_up_branches"), Icon::Trash, Action::BranchCleanup)
			.keys("prune merged gone delete stale cleanup branches"),
	);
	if repo.shallow {
		items.push(
			Item::new(g, tr!("git.toolbar.deepen_history"), Icon::Download, Action::Deepen(50))
				.keys("shallow fetch depth more history"),
		);
		items.push(
			Item::new(g, tr!("git.toolbar.unshallow_repository"), Icon::Download, Action::Unshallow)
				.keys("shallow full history fetch"),
		);
	}
	items.push(
		Item::new(g, tr!("git.toolbar.add_submodule"), Icon::Layers, Action::AddSubmodule)
			.keys("submodule nested repo"),
	);
	items.push(
		Item::new(g, tr!("git.toolbar.update_submodules"), Icon::Download, Action::UpdateSubmodules)
			.keys("submodule init recursive"),
	);
	items.push(
		Item::new(g, tr!("git.toolbar.sync_submodules"), Icon::Refresh, Action::SyncSubmodules)
			.keys("submodule url sync"),
	);
	items.push(
		Item::new(g, tr!("git.toolbar.add_worktree"), Icon::Folder, Action::AddWorktree)
			.keys("worktree checkout linked"),
	);
	items.push(
		Item::new(g, tr!("git.toolbar.prune_worktrees"), Icon::Trash, Action::PruneWorktrees)
			.keys("worktree clean prune"),
	);
	if !ctx.phone {
		items.push(
			Item::new(g, tr!("git.palette.toggle_detail_dock"), Icon::DockDown, Action::ToggleDock)
				.keys("inspector panel right bottom layout dock"),
		);
	}
	#[cfg(desktop)]
	if repo.here {
		items.push(
			Item::new(
				g,
				tr!("git.palette.open_in_external_editor"),
				Icon::Open,
				Action::ExternalEditor,
			)
			.keys("code"),
		);
	}
	for lfs in LfsOp::ALL {
		items.push(
			Item::new(
				g,
				tr!("git.palette.lfs_value", value = lfs.as_str()),
				Icon::Database,
				Action::Lfs(lfs),
			)
			.keys("large files git-lfs"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.lfs_track_or_untrack_patterns"), Icon::Database, Action::Prefs)
			.keys("large files"),
	);
	items.push(Item::new(g, tr!("git.palette.sparse_checkout"), Icon::Funnel, Action::Prefs));
	items.push(
		Item::new(g, tr!("git.palette.jump_to_head"), Icon::Commit, Action::JumpHead)
			.keys("reveal current"),
	);
	if !ctx.phone {
		let vis = repo.visibility;
		items.push(
			Item::new(
				g,
				if vis.smart_branches {
					tr!("git.palette.disable_smart_branches")
				} else {
					tr!("git.palette.enable_smart_branches")
				},
				Icon::Sparkle,
				Action::ToggleSmartBranches,
			)
			.keys("filter solo visibility smart branches graph"),
		);
		if let Some(name) = branch {
			let full = format!("refs/heads/{name}");
			let soloed = vis.solo_refs.iter().any(|r| r == &full);
			items.push(
				Item::new(
					g,
					if soloed {
						tr!("git.palette.unsolo_current_branch")
					} else {
						tr!("git.palette.solo_current_branch")
					},
					Icon::Crosshair,
					Action::ToggleSoloHead(full.clone()),
				)
				.sub(name.to_owned())
				.keys("visibility filter graph"),
			);
			let pinned = vis.is_pinned(&full);
			items.push(
				Item::new(
					g,
					if pinned {
						tr!("git.palette.unpin_current_branch")
					} else {
						tr!("git.palette.pin_current_branch_to_left")
					},
					Icon::Pin,
					Action::TogglePin(full),
				)
				.sub(name.to_owned())
				.keys("pin left column graph"),
			);
		}
		if let Some(pin_name) = vis.pinned_display_name() {
			items.push(
				Item::new(g, tr!("git.palette.jump_to_pinned_branch"), Icon::Pin, Action::JumpPinned)
					.sub(pin_name.to_owned())
					.keys("reveal pinned left"),
			);
			if branch.is_none_or(|b| vis.pinned_branch.as_deref() != Some(&format!("refs/heads/{b}")))
			{
				items.push(
					Item::new(g, tr!("git.palette.unpin_pinned_branch"), Icon::X, Action::UnpinBranch)
						.sub(pin_name.to_owned())
						.keys("pin left"),
				);
			}
		}
		if vis.is_filtered() {
			let (label, action) = if vis.is_soloing() {
				(tr!("git.palette.unsolo_all_refs"), Action::ClearSolo)
			} else {
				(tr!("git.palette.show_all_refs"), Action::ResetVisibility)
			};
			items.push(
				Item::new(g, label, Icon::Eye, action).keys("visibility reset unhide filter graph"),
			);
		}
	}
	if let Some(name) = branch {
		items.push(
			Item::new(
				g,
				tr!("git.palette.copy_branch_name"),
				Icon::Copy,
				Action::CopyBranch(name.to_owned()),
			)
			.sub(name.to_owned()),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.refresh_repository"), Icon::Bolt, Action::Refresh)
			.keys("reload status"),
	);
	items.push(
		Item::new(g, tr!("git.palette.perform_repo_maintenance"), Icon::Wrench, Action::Maintenance)
			.keys("gc optimize prune pack maintenance"),
	);
	items.push(
		Item::new(g, tr!("git.palette.git_preferences"), Icon::Sliders, Action::Prefs)
			.keys("settings options profiles identity ssh signing ai"),
	);
}

/// Commands on the single selected commit.
fn selected_commands(
	repo: &RepoCtx<'_>,
	id: &str,
	query: &str,
	phone: bool,
	items: &mut Vec<Item>,
) {
	let g = Group::Commands;
	let short = stencil_git::model::short(id).to_owned();
	let oid = || id.to_owned();
	let is_head = repo.head.oid() == Some(id);
	let branch = repo.head.branch().unwrap_or("HEAD");
	items.push(
		Item::new(g, tr!("git.palette.explain_commit_with_ai"), Icon::Sparkle, Action::ExplainAi)
			.sub(short.clone())
			.keys("ai"),
	);
	items.push(
		Item::new(
			g,
			tr!("git.palette.checkout_this_commit"),
			Icon::Commit,
			Action::CheckoutCommit(oid()),
		)
		.sub(short.clone())
		.keys("detach"),
	);
	items.push(
		Item::new(g, tr!("git.palette.create_branch_here"), Icon::Branch, Action::BranchHere(oid()))
			.sub(short.clone()),
	);
	items.push(
		Item::new(g, tr!("git.palette.create_tag_here"), Icon::Tag, Action::TagHere(oid()))
			.sub(short.clone()),
	);
	items.push(
		Item::new(g, tr!("git.palette.cherry_pick_commit"), Icon::Cherry, Action::CherryPick(oid()))
			.sub(short.clone()),
	);
	if !is_head {
		if !phone {
			items.push(
				Item::new(
					g,
					tr!("git.rebase.interactive_cherry_pick"),
					Icon::Cherry,
					Action::InteractiveCherryPick(vec![oid()]),
				)
				.sub(short.clone())
				.keys("cherry-pick interactive rebase"),
			);
		}
		if !phone && let Some(h) = repo.head.oid() {
			let rebase_label =
				tr!("git.rebase.interactive_rebase_onto", branch = branch, target = short.as_str());
			let reword_label = tr!("git.rebase.reword_commit");
			let rebase_keys = "interactive rebase squash reorder reword drop";
			let reword_keys = "reword edit message historical";
			let matches_query = query.is_empty()
				|| score_parts(query, &rebase_label, Some(short.as_str()), rebase_keys).is_some()
				|| score_parts(query, &reword_label, Some(short.as_str()), reword_keys).is_some();
			if matches_query && menus::linear_since(repo.commits, h, id) {
				items.push(
					Item::new(g, rebase_label, Icon::Rebase, Action::InteractiveRebase {
						base:  Some(oid()),
						label: short.clone(),
					})
					.sub(short.clone())
					.keys(rebase_keys),
				);
				if repo
					.commits
					.iter()
					.any(|c| c.id == id && c.parents.len() < 2)
				{
					items.push(
						Item::new(g, reword_label, Icon::Pen, Action::RewordCommit(oid()))
							.sub(short.clone())
							.keys(reword_keys),
					);
				}
			}
		}
	}
	items.push(
		Item::new(g, tr!("git.palette.revert_commit"), Icon::Revert, Action::Revert(oid()))
			.sub(short.clone()),
	);
	for (mode, what) in [
		(ResetMode::Soft, tr!("git.palette.keep_all_changes")),
		(ResetMode::Mixed, tr!("git.palette.keep_working_copy")),
		(ResetMode::Hard, tr!("git.palette.discard_all_changes")),
	] {
		let item = Item::new(
			g,
			tr!("git.palette.reset_branch_here_what", branch = branch, what = what),
			Icon::Rewind,
			Action::Reset(oid(), mode),
		)
		.sub(format!("{} {short}", mode.as_str()))
		.keys("reset");
		items.push(if mode == ResetMode::Hard {
			item.danger()
		} else {
			item
		});
	}
	if is_head {
		items.push(
			Item::new(g, tr!("git.palette.edit_commit_message"), Icon::Pen, Action::EditMessage)
				.keys("reword"),
		);
	}
	items.push(
		Item::new(g, tr!("git.palette.copy_commit_sha"), Icon::Hash, Action::CopySha(oid()))
			.sub(short.clone())
			.keys("id hash"),
	);
	items.push(
		Item::new(
			g,
			tr!("git.palette.save_commit_as_patch"),
			Icon::Download,
			Action::SavePatch(oid()),
		)
		.sub(short),
	);
}

/// A branch the Branches group offers.
#[derive(Clone, Copy)]
enum BranchItem<'a> {
	/// A local branch.
	Local(&'a Branch),
	/// A remote branch without a local namesake.
	Remote(&'a Branch),
}

impl<'a> BranchItem<'a> {
	/// Its label, sub line and keywords, as its [`Item`] has them.
	fn parts(self) -> (&'a str, Option<&'a str>, &'static str) {
		match self {
			Self::Local(b) => (b.name.as_str(), b.upstream.as_deref(), "checkout switch"),
			Self::Remote(b) => (b.name.as_str(), None, "checkout track remote"),
		}
	}

	/// Additive frecency boost for this branch checkout action.
	fn frecency_bonus(self, frecency: Option<&Frecency>, now: i64) -> f64 {
		let Some(frecency) = frecency else {
			return 0.0;
		};
		if frecency.entries.is_empty() {
			return 0.0;
		}
		let name = match self {
			Self::Local(b) if b.current => return 0.0,
			Self::Local(b) | Self::Remote(b) => b.name.as_str(),
		};
		frecency.boost(&format!("branch:{name}"), now)
	}

	/// Its row.
	fn item(self) -> Item {
		let g = Group::Branches;
		match self {
			Self::Local(b) => {
				let mut item = if b.current {
					Item::new(g, b.name.clone(), Icon::Check, Action::Jump(b.target.clone()))
						.note(tr!("git.palette.current"))
				} else {
					Item::new(g, b.name.clone(), Icon::Branch, Action::Checkout(b.name.clone()))
				};
				if let Some(up) = &b.upstream {
					item = item.sub(up.clone());
				}
				if !b.current && (b.ahead > 0 || b.behind > 0) {
					item = item.note(ahead_behind(b.ahead, b.behind));
				}
				item.keys("checkout switch")
			},
			Self::Remote(b) => {
				Item::new(g, b.name.clone(), Icon::Globe, Action::Checkout(b.name.clone()))
					.note(tr!("git.palette.remote"))
					.keys("checkout track remote")
			},
		}
	}
}

/// The Branches group in registry order: the current branch, the other
/// local branches, then remote branches without a local namesake.
fn branch_list(branches: &[Branch]) -> impl Iterator<Item = BranchItem<'_>> {
	let locals: HashSet<&str> = branches
		.iter()
		.filter(|b| b.remote.is_none())
		.map(|b| b.name.as_str())
		.collect();
	let local = |current: bool| {
		branches
			.iter()
			.filter(move |b| b.remote.is_none() && b.current == current)
			.map(BranchItem::Local)
	};
	let remote = branches
		.iter()
		.filter(move |b| b.remote.is_some() && b.short() != "HEAD" && !locals.contains(b.short()))
		.map(BranchItem::Remote);
	local(true).chain(local(false)).chain(remote)
}

/// The Branches group's best `cap` hits for `query` (as [`rank`] orders
/// them) and how many match. Only the hits that show become [`Item`]s, so a
/// keystroke over tens of thousands of remote branches scores them without
/// building a row for each.
fn branch_hits(
	ctx: &Context<'_>,
	query: &str,
	cap: usize,
	frecency: Option<&Frecency>,
) -> (Vec<Hit>, usize) {
	let Some(repo) = &ctx.repo else {
		return (Vec::new(), 0);
	};
	let list = branch_list(repo.branches);
	if query.is_empty() {
		let mut hits = Vec::new();
		let mut total = 0;
		for b in list {
			if hits.len() < cap {
				let score = b.frecency_bonus(frecency, ctx.now);
				hits.push(Hit { item: b.item(), score, marks: Vec::new() });
			}
			total += 1;
		}
		return (hits, total);
	}
	let mut found: Vec<(f64, usize, Vec<usize>, BranchItem<'_>)> = list
		.enumerate()
		.filter_map(|(i, b)| {
			let (label, sub, keywords) = b.parts();
			let (score, marks) = score_parts(query, label, sub, keywords)?;
			let score = score + b.frecency_bonus(frecency, ctx.now);
			Some((score, i, marks, b))
		})
		.collect();
	let total = found.len();
	super::refs::least(&mut found, cap, |a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
	let hits = found
		.into_iter()
		.map(|(score, _, marks, b)| Hit { item: b.item(), score, marks })
		.collect();
	(hits, total)
}

/// `↑2 ↓1`.
fn ahead_behind(ahead: u32, behind: u32) -> String {
	match (ahead, behind) {
		(0, b) => format!("↓{b}"),
		(a, 0) => format!("↑{a}"),
		(a, b) => format!("↑{a} ↓{b}"),
	}
}

/// Loaded commits matching `query`: an id prefix, else the subject, else
/// the author; the newest few without a query. Only the top `cap` matches
/// materialize [`Item`]s so typing in the palette never allocates thousands of
/// unused commit items.
fn commits(ctx: &Context<'_>, query: &str, cap: usize) -> (Vec<Hit>, usize) {
	let Some(repo) = &ctx.repo else {
		return (Vec::new(), 0);
	};
	let scanned = repo.commits.len().min(COMMIT_SCAN);
	let scan = &repo.commits[..scanned];
	if query.is_empty() {
		let total = scanned.min(SCOPED_CAP);
		let hits = scan
			.iter()
			.take(cap.min(SCOPED_CAP))
			.map(|c| Hit { item: commit_item(ctx, c), score: 0.0, marks: Vec::new() })
			.collect();
		return (hits, total);
	}
	let hex = query.len() >= 4 && query.chars().all(|c| c.is_ascii_hexdigit());
	let prefix = hex.then(|| query.to_ascii_lowercase());
	let mut found: Vec<(f64, usize, Vec<usize>)> = Vec::new();
	for (i, c) in scan.iter().enumerate() {
		if let Some(prefix) = prefix.as_deref()
			&& c.id.starts_with(prefix)
		{
			found.push((SHA_SCORE, i, Vec::new()));
		} else if let Some((score, marks)) = long_hit(query, &c.subject, Field::Label) {
			found.push((score, i, marks));
		} else if let Some((score, _)) = long_hit(query, &c.author, Field::Detail) {
			found.push((score, i, Vec::new()));
		}
	}
	let total = found.len();
	super::refs::least(&mut found, cap, |a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
	let hits = found
		.into_iter()
		.map(|(score, i, marks)| Hit { item: commit_item(ctx, &scan[i]), score, marks })
		.collect();
	(hits, total)
}

/// A commit row: subject, `sha · author`, age.
fn commit_item(ctx: &Context<'_>, c: &Commit) -> Item {
	let mut item =
		Item::new(Group::Commits, c.subject.clone(), Icon::Commit, Action::Jump(c.id.clone()))
			.sub(format!("{} · {}", c.short(), c.author))
			.note(stencil_time::ago(ctx.now, c.time, stencil_time::Format::COMPACT));
	item.lead = Lead::Avatar { name: c.author.clone(), email: c.email.clone() };
	item
}

// ---------------------------------------------------------------- the app

/// The repository the rows act on: [`super::focused_root`]'s, from the
/// focused git block when it shows it, else from a git block drawn on it
/// in the active tab.
pub fn origin(app: &Tern) -> Option<Origin> {
	let root = super::focused_root(app)?;
	let focused = app
		.session
		.focused()
		.filter(|p| super::root(app, p.id).as_ref() == Some(&root))
		.map(|p| p.id);
	let block = focused.or_else(|| super::block_for(app, &root));
	Some(Origin { root, block })
}

/// Opens the focused repository when nothing showed it yet, so its rows
/// list once it is read (the palette opens).
pub fn prepare(app: &mut Tern) {
	if let Some(root) = super::focused_root(app)
		&& app.session.repos.get(&root).is_none()
	{
		app.session.repos.open(&root);
	}
}

/// Version of what the rows show: bumps whenever a repository changes.
pub const fn version(app: &Tern) -> u64 {
	app.session.repos.version
}

/// Opens the palette's Git scope, branches first, on `origin`'s repository
/// (the toolbar's branch crumb).
pub fn branches(app: &mut Tern, origin: &Origin) {
	if let Some(id) = origin.block {
		app.session.focus(id);
	}
	crate::view::palette::open_scope(app, Scope::Git);
}

/// The ranked sections the palette lists for `query` in `scope`.
pub fn rows(app: &Tern, scope: Scope, query: &str) -> Vec<Section> {
	let origin = origin(app);
	let repo = origin
		.as_ref()
		.and_then(|o| Some((o, app.session.repos.get(&o.root)?)));
	let git = &app.session.settings.git;
	let ctx = Context {
		repo:    repo.map(|(o, r)| repo_context(app, o, r)),
		split:   git.diff_split,
		blame:   git.diff_blame,
		tree:    git.path_tree,
		density: git.graph_density,
		phone:   crate::view::phone::on(app),
		now:     super::fmt::now(),
	};
	search_with_frecency(&ctx, scope, query, Some(&app.git.frecency))
}

/// The palette's view of repository `repo` at `origin`.
fn repo_context<'a>(app: &Tern, origin: &Origin, repo: &'a RepoSession) -> RepoCtx<'a> {
	let open = repo.open.as_ref().map(|o| {
		let doc = o.diff();
		let md_on = super::diff::rendered::on(app)
			&& origin.block.map_or_else(
				|| super::diff::rendered::renders(o),
				|id| super::diff::rendered::offered(app, id),
			);
		let can_blame = !crate::view::phone::on(app)
			&& doc.and_then(|d| d.assets.as_deref()).is_none()
			&& !md_on
			&& !doc.is_some_and(|d| d.binary)
			&& !o.file.as_ref().is_some_and(|f| f.binary)
			&& origin
				.block
				.is_none_or(|id| super::diff::body::blame_fits(app, id, o));
		OpenCtx {
			mode: o.mode,
			wip: match o.request.scope {
				DiffScope::Staged => Some(true),
				DiffScope::Unstaged => Some(false),
				_ => None,
			},
			picked: !o.rows.is_empty(),
			has_hunk: if o.mode == OpenMode::File {
				origin
					.block
					.and_then(|id| editor::counts(app, id))
					.is_some_and(|(_, changes)| changes > 0)
			} else {
				doc.is_some_and(|d| !d.hunks.is_empty())
			},
			can_edit: o.home == DiffScope::Unstaged
				&& o.mode != OpenMode::History
				&& editor::can_edit(app, origin, &o.request.path),
			markdown: super::diff::rendered::renders(o),
			can_blame,
		}
	});
	RepoCtx {
		head: &repo.snap.head,
		branches: &repo.snap.branches,
		commits: &repo.snap.commits,
		files: &repo.snap.working.files,
		stashes: repo.snap.stashes.len(),
		operation: repo.snap.operation.as_ref().map(|o| o.kind),
		open,
		selected: repo.sel.commit(),
		amend: repo.composer.amend,
		undo: if repo.can_undo() {
			repo.undo.last().map(|x| x.undo_label())
		} else {
			None
		},
		redo: if repo.can_redo() {
			repo.redo.last().map(|x| x.redo_label())
		} else {
			None
		},
		back: repo.can_travel(Travel::Back),
		forward: repo.can_travel(Travel::Forward),
		file: context_file(repo),
		visibility: &repo.visibility,
		shallow: repo.snap.shallow,
		#[cfg(desktop)]
		here: menus::here(origin),
	}
}

/// The file View diff / View file / File history open when no diff is
/// open: the selected commit's first file, else the first changed file.
pub fn context_file(repo: &RepoSession) -> Option<DiffRequest> {
	if let (Some(id), Some(detail)) = (repo.sel.commit(), &repo.detail)
		&& detail.id == id
		&& let Some(f) = detail.files.first()
	{
		return Some(DiffRequest {
			path:       f.path.clone(),
			old_path:   f.old_path.clone(),
			scope:      DiffScope::Commit(id.to_owned()),
			whitespace: Default::default(),
		});
	}
	let f = repo.snap.working.files.first()?;
	let scope = if f.unstaged.is_some() {
		DiffScope::Unstaged
	} else {
		DiffScope::Staged
	};
	Some(DiffRequest {
		path: f.path.clone(),
		old_path: f.old_path.clone(),
		scope,
		whitespace: Default::default(),
	})
}

/// The keycaps a row's hint shows (empty for text hints, which
/// [`decorate`] adds).
pub fn keys(hint: &Hint) -> Vec<Cow<'static, str>> {
	match hint {
		Hint::Keys(action) => keymap::shown_caps(action),
		Hint::Chord(spelled) => spelled
			.parse::<Shortcut>()
			.map_or_default(|chord| keymap::caps(&[chord])),
		Hint::None | Hint::Text(_) => Vec::new(),
	}
}

/// What a listed hit's palette row draws beyond its option ([`dress`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dress {
	/// The author whose avatar takes the icon tile's place: name, email.
	pub avatar: Option<(String, String)>,
	/// A trailing text hint.
	pub hint:   Option<String>,
}

/// Listed hit `n`'s palette row [`Dress`], read as the palette lists it.
pub fn dress(app: &Tern, n: usize) -> Dress {
	let git = app.palette.git.borrow();
	let Some(item) = git.hits.get(n).map(|h| &h.item) else {
		return Dress::default();
	};
	Dress {
		avatar: match &item.lead {
			Lead::Icon(_) => None,
			Lead::Avatar { name, email } => Some((name.clone(), email.clone())),
		},
		hint:   match &item.hint {
			Hint::Text(text) => Some(text.clone()),
			_ => None,
		},
	}
}

/// Puts `name`'s avatar in place of palette row icon tile `tile`.
pub fn avatar(app: &mut Tern, tile: NodeId, name: &str, email: &str) {
	app.git.avatars.request(&app.session.repos, email);
	let images = app.git.avatars.images();
	ui!(patch &mut app.ui, tile =>
		<span class="tn-pl-avatar">
			<super::avatar::AuthorAvatar name={name} email={email} class="sm" images={images}/>
		</span>
	);
}

// ---------------------------------------------------------------- actions

/// The git block to show `origin`'s repository in: its own, else one
/// revealed on it.
fn block(app: &mut Tern, origin: &Origin) -> Option<u64> {
	origin
		.block
		.filter(|&id| super::view(app, id).is_some())
		.or_else(|| super::reveal(app, &origin.root))
}

/// Runs `f` on `origin`'s repository and the notifications.
fn with(app: &mut Tern, origin: &Origin, f: impl FnOnce(&mut RepoSession, &mut Notes)) {
	app.session.repos.with(&origin.root, f);
}

/// Opens `request` in `mode` in a git block (selecting the working tree
/// for its scopes), guarding unsaved inline edits.
fn open_file(app: &mut Tern, origin: &Origin, request: DiffRequest, mode: OpenMode) {
	if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::OpenFile {
		request: request.clone(),
		mode,
	}) {
		return;
	}
	block(app, origin);
	let wip = matches!(request.scope, DiffScope::Staged | DiffScope::Unstaged);
	with(app, origin, |repo, _| {
		if wip && repo.sel != Selection::Wip {
			repo.select_wip();
		}
		repo.open_file(request, mode);
	});
}

/// Shows the open file in `mode`, or opens the context file in it.
fn view(app: &mut Tern, origin: &Origin, mode: OpenMode) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	if let Some(open_mode) = repo.open.as_ref().map(|o| o.mode) {
		if open_mode != mode
			&& dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::SetMode(mode))
		{
			return;
		}
		block(app, origin);
		with(app, origin, |repo, _| repo.set_mode(mode));
	} else if let Some(request) = context_file(repo) {
		open_file(app, origin, request, mode);
	}
}

/// The open file's path and scope.
fn open_path(app: &Tern, origin: &Origin) -> Option<(String, Option<String>, DiffScope)> {
	let open = app.session.repos.get(&origin.root)?.open.as_ref()?;
	let r = &open.request;
	Some((r.path.clone(), r.old_path.clone(), r.scope.clone()))
}

/// Steps `origin`'s open diff to its next (`1`) or previous (`-1`) change:
/// a rendered Markdown diff's marked changes, as its header steps them,
/// else the hunks, wrapping.
fn step_change(app: &mut Tern, origin: &Origin, delta: isize) {
	if let Some(id) = origin
		.block
		.filter(|&id| super::diff::rendered::shown(app, id))
	{
		super::diff::hunk(app, id, delta);
		return;
	}
	with(app, origin, |repo, _| repo.hunk_step(delta));
}

/// Runs `f` with the git block showing `origin`'s open diff.
fn in_block(app: &mut Tern, origin: &Origin, f: impl FnOnce(&mut Tern, u64)) {
	if let Some(id) = block(app, origin) {
		f(app, id);
	}
}

/// Selects the working tree and shows it ([`changes::show`]).
fn show_wip(app: &mut Tern, origin: &Origin) {
	if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::ShowWip) {
		return;
	}
	with(app, origin, |repo, _| {
		repo.close_file();
		repo.select_wip();
	});
	changes::show(app, origin);
}

/// Runs a chosen palette action on the focused repository.
pub fn choose(app: &mut Tern, action: Action) {
	if let Some(key) = action.frecency_key() {
		app.git.frecency.record(&key, super::fmt::now());
	}
	match action {
		Action::CloneRepo | Action::InitRepo => {
			// Repositories are made on the focused repository's or pane's
			// host, beside it.
			use crate::session::hosts;
			let place = super::focused_root(app)
				.or_else(|| {
					let pane = app.session.focused()?;
					Some(Place::new(hosts::host_of(pane.id), pane.dir.path.clone()))
				})
				.unwrap_or_else(|| Place::local(crate::session::home_dir()));
			let form = if action == Action::CloneRepo {
				Form::Clone
			} else {
				Form::InitRepo
			};
			dialog::open(app, &Origin::repo(place), form);
		},
		Action::Scope(scope) => crate::view::palette::open_scope(app, scope),
		action => {
			if let Some(origin) = origin(app) {
				run(app, &origin, action);
			}
		},
	}
	app.render();
}

/// Runs `action` on `origin`'s repository.
pub fn run(app: &mut Tern, origin: &Origin, action: Action) {
	let git = |app: &mut Tern, op: Op| super::run(app, origin, op);
	match action {
		Action::NextChange => step_change(app, origin, 1),
		Action::PrevChange => step_change(app, origin, -1),
		Action::NextFile => in_block(app, origin, |app, id| super::diff::step_file(app, id, 1)),
		Action::PrevFile => in_block(app, origin, |app, id| super::diff::step_file(app, id, -1)),
		Action::ToggleWrap => crate::view::diff::toggle_wrap(app),
		Action::CycleWhitespace => in_block(app, origin, super::diff::cycle_whitespace),
		Action::ToggleRendered => in_block(app, origin, super::diff::rendered::toggle),
		Action::ToggleBlame => in_block(app, origin, super::diff::toggle_blame),
		Action::ToggleSyntaxHighlight => crate::view::diff::toggle_syntax_highlight(app),
		Action::ExpandContext => in_block(app, origin, super::diff::expand_context),
		Action::AllContext => in_block(app, origin, super::diff::toggle_all_context),
		Action::AiStage => {
			with(app, origin, |repo, _| repo.select_wip());
			dialog::open(app, origin, Form::AiStage);
		},
		Action::ToggleSplit => {
			let git = &mut app.session.settings.git;
			git.diff_split = !git.diff_split;
			app.session.save_settings();
		},
		Action::View(mode) => view(app, origin, mode),
		Action::ToggleHistory => {
			let history = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| r.open.as_ref())
				.is_some_and(|o| o.mode == OpenMode::History);
			view(
				app,
				origin,
				if history {
					OpenMode::Diff
				} else {
					OpenMode::History
				},
			);
		},
		Action::CloseDiff => {
			if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::CloseFile) {
				return;
			}
			with(app, origin, |repo, _| repo.close_file());
		},
		Action::Zoom(step) => in_block(app, origin, |app, id| super::diff::zoom(app, id, step)),
		Action::Travel(way) => in_block(app, origin, |app, id| {
			travel::go(app, id, way);
		}),
		Action::FindInDiff => in_block(app, origin, super::diff::open_search),
		Action::StageOpen(stage) => {
			if let Some((path, old, _)) = open_path(app, origin) {
				let op = if stage {
					Op::Stage(vec![path])
				} else {
					Op::Unstage(std::iter::once(path).chain(old).collect())
				};
				git(app, op);
			}
		},
		#[cfg(desktop)]
		Action::EditOpen => {
			if let Some((path, ..)) = open_path(app, origin) {
				menus::external_editor(app, origin, Some(&path));
			}
		},
		#[cfg(desktop)]
		Action::ExternalDiff => {
			if let Some((path, ..)) = open_path(app, origin) {
				menus::external_diff(app, origin, &path);
			}
		},
		Action::EditFile => {
			if let Some(id) = origin.block.filter(|&id| super::view(app, id).is_some()) {
				editor::start_inline(app, id);
			} else if let Some((path, ..)) = open_path(app, origin) {
				editor::start(app, origin, &path);
			}
		},
		Action::Rows(RowAction::Discard) => dialog::open(app, origin, Form::DiscardRows),
		Action::Rows(action) => with(app, origin, |repo, notes| repo.apply_rows(action, notes)),
		Action::Commit { push } => commit(app, origin, push),
		Action::CreateBranch => toolbar::new_branch(app, origin),
		Action::Fetch => app.session.repos.fetch(&origin.root),
		Action::Pull(mode) => super::pull(app, origin, mode),
		Action::Push => git(app, Op::Push { force: false }),
		Action::ForcePush => dialog::open(app, origin, Form::Confirm {
			title:  tr!("git.palette.force_push").into_owned(),
			body:   tr!("git.palette.force_push_warning").into_owned(),
			action: tr!("git.palette.force_push_2").into_owned(),
			danger: true,
			op:     Op::Push { force: true },
		}),
		Action::StageAll => git(app, Op::StageAll),
		Action::UnstageAll => git(app, Op::UnstageAll),
		Action::Stash => git(app, Op::Stash(None)),
		Action::StashMessage => dialog::open(app, origin, Form::Stash),
		Action::PopStash => git(app, Op::StashPop(0)),
		Action::ApplyStash => git(app, Op::StashApply(0)),
		Action::ToggleAmend => {
			with(app, origin, |repo, _| {
				repo.select_wip();
				repo.toggle_amend();
			});
			changes::show(app, origin);
		},
		Action::TogglePathTree => {
			let git = &mut app.session.settings.git;
			git.path_tree = !git.path_tree;
			app.session.save_settings();
		},
		Action::ToggleGraphDensity => {
			let git = &mut app.session.settings.git;
			git.graph_density = git.graph_density.toggle();
			app.session.save_settings();
		},
		Action::SelectWip => show_wip(app, origin),
		Action::Undo => toolbar::undo(app, origin),
		Action::Redo => toolbar::redo(app, origin),
		Action::OpenTerminal => menus::external_terminal(app, origin, None),
		#[cfg(desktop)]
		Action::ExternalEditor => menus::external_editor(app, origin, None),
		Action::SearchCommits => in_block(app, origin, |app, id| {
			if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::CloseFile) {
				return;
			}
			with(app, origin, |repo, _| {
				repo.close_file();
				repo.open_search();
			});
			app.render();
			graph::focus_search(app, id);
		}),
		Action::ExplainAi => {
			block(app, origin);
			app.session.repos.ask_ai_commit(&origin.root);
		},
		Action::ComposeAi => {
			with(app, origin, |repo, _| repo.select_wip());
			changes::show(app, origin);
			app.session.repos.ask_ai_compose(&origin.root);
		},
		Action::InteractiveRebase { base, label } => {
			super::rebase::start_interactive(app, origin, base, label);
		},
		Action::InteractiveCherryPick(shas) => {
			super::rebase::start_cherry_pick(app, origin, shas);
		},
		Action::RewordCommit(id) => {
			if crate::view::phone::on(app) {
				return;
			}
			block(app, origin);
			with(app, origin, |repo, _| repo.select_commit(&id, false, false));
			app.render();
			let block_id = origin.block.or_else(|| {
				super::mounted(app)
					.into_iter()
					.find(|&bid| super::root(app, bid).as_ref() == Some(&origin.root))
			});
			if let Some(bid) = block_id {
				super::inspector::start_inline_reword(app, bid);
			}
		},
		Action::AddRemote => dialog::open(app, origin, Form::AddRemote),
		Action::Continue => git(app, Op::Continue),
		Action::Abort => git(app, Op::Abort),
		Action::CheckoutCommit(id) => git(app, Op::CheckoutDetached(id)),
		Action::BranchHere(id) => {
			super::prompt::open(app, origin, super::prompt::PromptRequest::create_branch(Some(id)));
		},
		Action::TagHere(id) => {
			super::prompt::open(app, origin, super::prompt::PromptRequest::create_tag(id));
		},
		Action::CherryPick(id) => git(app, Op::CherryPick(id)),
		Action::Revert(id) => git(app, Op::Revert(id)),
		Action::Reset(to, ResetMode::Hard) => {
			let head = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| r.snap.head.branch())
				.unwrap_or("HEAD")
				.to_owned();
			dialog::open(app, origin, Form::Confirm {
				title:  tr!(
					"git.menus.reset_hard_title",
					branch = &head,
					commit = stencil_git::model::short(&to)
				),
				body:   tr!("git.palette.every_uncommitted_change_in_the_working").into_owned(),
				action: tr!("git.palette.reset_hard_2").into_owned(),
				danger: true,
				op:     Op::Reset { to, mode: ResetMode::Hard },
			});
		},
		Action::Reset(to, mode) => git(app, Op::Reset { to, mode }),
		Action::EditMessage => {
			dialog::edit_message(app, origin);
		},
		Action::CopySha(id) => menus::copy(app, &id),
		Action::CopyBranch(name) => menus::copy(app, &name),
		Action::SavePatch(id) => dialog::open(app, origin, Form::SavePatch { id }),
		Action::Lfs(op) => git(app, Op::Lfs(op)),
		Action::Maintenance => {
			let can_run = app
				.session
				.repos
				.get(&origin.root)
				.is_some_and(|repo| repo.ready && !repo.maintenance_pending());
			if can_run {
				app.session.repos.notes.push(
					Level::Info,
					tr!("git.palette.running_repo_maintenance"),
					tr!("git.palette.optimizing_repo_detail"),
				);
				git(app, Op::Maintenance);
			}
		},
		Action::Refresh => app.session.repos.reload(&origin.root),
		Action::JumpHead => {
			let head = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| r.snap.head.oid().map(str::to_owned));
			if let Some(id) = head {
				jump(app, origin, &id);
			}
		},
		Action::ToggleSmartBranches => {
			super::edit_visibility(app, origin, RefVisibility::toggle_smart_branches);
		},
		Action::ToggleSoloHead(full_ref) => {
			super::edit_visibility(app, origin, |v| v.toggle_solo_ref(&full_ref));
		},
		Action::ClearSolo => {
			super::edit_visibility(app, origin, RefVisibility::clear_solo);
		},
		Action::ResetVisibility => {
			super::edit_visibility(app, origin, RefVisibility::reset_filters);
		},
		Action::TogglePin(full_ref) => {
			super::edit_visibility(app, origin, |v| v.toggle_pin(&full_ref));
		},
		Action::JumpPinned => super::jump_pinned(app, origin),
		Action::UnpinBranch => {
			super::edit_visibility(app, origin, RefVisibility::unpin);
		},
		Action::CloneRepo => dialog::open(app, origin, Form::Clone),
		Action::InitRepo => dialog::open(app, origin, Form::InitRepo),
		Action::Prefs => prefs::open(app, Some(prefs::Page::Git)),
		Action::Scope(scope) => crate::view::palette::open_scope(app, scope),
		Action::Checkout(name) => {
			if let Some(path) = app
				.session
				.repos
				.get(&origin.root)
				.and_then(|r| checkout_worktree_path(&r.snap, &name))
			{
				menus::open_worktree(app, &origin.root, &path);
			} else {
				git(app, Op::Checkout(name));
			}
		},
		Action::Jump(id) => jump(app, origin, &id),
		Action::BranchCleanup => dialog::open(app, origin, Form::BranchCleanup),
		Action::Deepen(n) => git(app, Op::Deepen(n)),
		Action::Unshallow => git(app, Op::Unshallow),
		Action::AddSubmodule => dialog::open(app, origin, Form::AddSubmodule),
		Action::UpdateSubmodules => {
			git(app, Op::SubmoduleUpdate { path: None, init: true, recursive: true });
		},
		Action::SyncSubmodules => git(app, Op::SubmoduleSync(None)),
		Action::AddWorktree => dialog::open(app, origin, Form::AddWorktree { target: None }),
		Action::PruneWorktrees => git(app, Op::WorktreePrune),
		Action::ToggleDock => {
			let dock = &mut app.session.settings.git.inspector_dock;
			*dock = match *dock {
				stencil_git::settings::InspectorDock::Right => {
					stencil_git::settings::InspectorDock::Bottom
				},
				stencil_git::settings::InspectorDock::Bottom => {
					stencil_git::settings::InspectorDock::Right
				},
			};
			app.session.save_settings();
		},
	}
}

/// Resolves the linked worktree path holding the local branch corresponding to
/// `name` (either a local branch name or a remote branch like `origin/feat`).
fn checkout_worktree_path(snap: &Snapshot, name: &str) -> Option<std::path::PathBuf> {
	let short = snap
		.branches
		.iter()
		.find(|b| b.name == name)
		.map_or(name, Branch::short);
	menus::worktree_holding_branch(snap, short).map(|w| w.path.clone())
}

/// Selects commit `id` and scrolls a git block's graph to it.
fn jump(app: &mut Tern, origin: &Origin, id: &str) {
	if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::Jump { target: id.to_owned() }) {
		return;
	}
	block(app, origin);
	with(app, origin, |repo, _| {
		repo.close_file();
		repo.jump(id);
	});
}

/// Commits the composer, or shows the working tree with a hint when it
/// cannot commit yet.
fn commit(app: &mut Tern, origin: &Origin, push: bool) {
	let ready = app
		.session
		.repos
		.get(&origin.root)
		.is_some_and(RepoSession::can_commit);
	if ready {
		with(app, origin, |repo, notes| repo.commit(push, notes));
		return;
	}
	if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::ShowWip) {
		return;
	}
	with(app, origin, |repo, _| repo.close_file());
	changes::focus_composer(app, origin);
	let detail =
		tr!("git.palette.then_run_commit_again_or_press", value = keymap::chord_label("cmd+enter"));
	app.session.repos.notes.push(
		Level::Info,
		tr!("git.palette.write_a_commit_summary_first"),
		detail,
	);
}

#[cfg(test)]
mod tests {
	use stencil_git::model::Change;

	use super::*;

	fn branch(name: &str, remote: Option<&str>, current: bool) -> Branch {
		Branch {
			name: name.to_owned(),
			remote: remote.map(str::to_owned),
			target: format!("{:0>40}", name.len()),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone: false,
			current,
		}
	}

	fn commit(id: &str, subject: &str, author: &str) -> Commit {
		Commit {
			id:         id.to_owned(),
			subject:    subject.to_owned(),
			author:     author.to_owned(),
			summary:    String::new(),
			email:      format!("{author}@example.com"),
			time:       0,
			parents:    Vec::new(),
			refs:       Vec::new(),
			local:      false,
			signature:  None,
			co_authors: Vec::new(),
		}
	}

	struct Fixture {
		head:       Head,
		branches:   Vec<Branch>,
		commits:    Vec<Commit>,
		files:      Vec<WorkingFile>,
		visibility: RefVisibility,
	}

	impl Fixture {
		fn new() -> Self {
			Self {
				head:       Head::Branch { name: String::from("main"), oid: Some("a".repeat(40)) },
				branches:   vec![
					branch("main", None, true),
					branch("feature/login", None, false),
					branch("origin/main", Some("origin"), false),
					branch("origin/release", Some("origin"), false),
				],
				commits:    vec![
					commit(&format!("abcd{}", "1".repeat(36)), "Fix login redirect", "Ada"),
					commit(&format!("ef01{}", "2".repeat(36)), "Add palette", "Grace"),
					commit(&format!("9876{}", "3".repeat(36)), "Refactor fetch loop", "Linus"),
				],
				files:      vec![
					WorkingFile {
						path:           String::from("src/main.rs"),
						old_path:       None,
						staged:         Some(Change::Modified),
						unstaged:       None,
						staged_stat:    None,
						unstaged_stat:  None,
						conflict:       None,
						staged_stamp:   0,
						unstaged_stamp: 0,
					},
					WorkingFile {
						path:           String::from("README.md"),
						old_path:       None,
						staged:         None,
						unstaged:       Some(Change::Untracked),
						staged_stat:    None,
						unstaged_stat:  None,
						conflict:       None,
						staged_stamp:   0,
						unstaged_stamp: 0,
					},
				],
				visibility: RefVisibility::default(),
			}
		}

		fn ctx(&self, open: Option<OpenCtx>) -> Context<'_> {
			Context {
				repo:    Some(RepoCtx {
					head: &self.head,
					branches: &self.branches,
					commits: &self.commits,
					files: &self.files,
					stashes: 0,
					operation: None,
					open,
					selected: None,
					amend: false,
					undo: None,
					redo: None,
					back: false,
					forward: false,
					file: None,
					visibility: &self.visibility,
					here: true,
					shallow: false,
				}),
				split:   false,
				blame:   false,
				tree:    false,
				density: GraphDensity::Rich,
				phone:   false,
				now:     0,
			}
		}
	}

	fn labels(sections: &[Section], group: Group) -> Vec<String> {
		sections
			.iter()
			.filter(|s| s.group == group)
			.flat_map(|s| s.hits.iter().map(|h| h.item.label.clone()))
			.collect()
	}

	fn all_labels(ctx: &Context<'_>, scope: Scope) -> Vec<String> {
		search(ctx, scope, "")
			.into_iter()
			.flat_map(|s| s.hits)
			.map(|h| h.item.label)
			.collect()
	}

	#[test]
	fn commands_list_what_applies_to_the_repository() {
		let f = Fixture::new();
		let ctx = f.ctx(None);
		let sections = search(&ctx, Scope::All, "");
		let labels = labels(&sections, Group::Commands);
		for want in [
			"Fetch all",
			"Pull",
			"Push",
			"Commit",
			"Stage all changes",
			"Unstage all changes",
			"Stash changes",
			"Create branch…",
			"View working directory changes",
			"Amend last commit…",
			"Show files as tree",
			"Compact graph density",
			"Open terminal here",
			"Open in external editor",
			"Clone repository…",
			"Create repository…",
		] {
			assert!(labels.iter().any(|l| l == want), "missing {want}: {labels:?}");
		}
		assert!(!labels.iter().any(|l| l == "Pop stash"), "no stash to pop");
		assert!(!labels.iter().any(|l| l.starts_with("Continue")), "no operation in progress");
	}

	#[test]
	fn editor_variant_leads_while_a_diff_is_open() {
		let f = Fixture::new();
		let open = OpenCtx {
			mode:      OpenMode::Diff,
			wip:       Some(false),
			picked:    false,
			has_hunk:  true,
			can_edit:  true,
			markdown:  false,
			can_blame: true,
		};
		let ctx = f.ctx(Some(open));
		let sections = search(&ctx, Scope::All, "");
		assert_eq!(sections[0].group, Group::Editor);
		let editor = labels(&sections, Group::Editor);
		for want in [
			"Next change",
			"Previous change",
			"Split view",
			"View file",
			"File history",
			"Edit file",
			"Stage file",
			"Close diff",
		] {
			assert!(editor.iter().any(|l| l == want), "missing {want}: {editor:?}");
		}
		assert!(!editor.iter().any(|l| l == "View diff"), "already in diff mode");
		assert!(
			search(&f.ctx(None), Scope::All, "")
				.iter()
				.all(|s| s.group != Group::Editor)
		);
	}

	#[test]
	fn the_git_scope_lists_branches_then_commits() {
		let f = Fixture::new();
		let ctx = f.ctx(None);
		let sections = search(&ctx, Scope::Git, "");
		let groups: Vec<Group> = sections.iter().map(|s| s.group).collect();
		assert_eq!(groups, [Group::Branches, Group::Commits]);
		let branches: Vec<&str> = sections[0]
			.hits
			.iter()
			.map(|h| h.item.label.as_str())
			.collect();
		// Current first, then other locals, then remote-only branches;
		// origin/main has a local namesake and is folded into it.
		assert_eq!(branches, ["main", "feature/login", "origin/release"]);
		assert!(search(&ctx, Scope::Sessions, "").is_empty(), "the palette's own scopes");
	}

	#[test]
	fn query_ranks_best_match_first() {
		let f = Fixture::new();
		let ctx = f.ctx(None);
		// A branch and a commit subject both hold "login" at a word start.
		let sections = search(&ctx, Scope::All, "login");
		assert_eq!(labels(&sections, Group::Branches)[0], "feature/login");
		assert_eq!(labels(&sections, Group::Commits), ["Fix login redirect"]);
		let commits = sections
			.iter()
			.find(|s| s.group == Group::Commits)
			.expect("commits");
		assert_eq!(commits.hits[0].marks, [4, 5, 6, 7, 8]);
		let branches = sections
			.iter()
			.find(|s| s.group == Group::Branches)
			.expect("branches");
		assert!(branches.hits[0].score > commits.hits[0].score, "the short label wins");
		// Typing a command's name ranks the command over a commit that
		// mentions it.
		let fetch = search(&ctx, Scope::All, "fetch");
		let command = fetch
			.iter()
			.find(|s| s.group == Group::Commands)
			.expect("commands");
		assert_eq!(command.hits[0].item.action, Action::Fetch);
		assert_eq!(command.hits[0].marks, [0, 1, 2, 3, 4]);
		let best_commit = fetch
			.iter()
			.find(|s| s.group == Group::Commits)
			.map_or(f64::MIN, |s| s.hits[0].score);
		assert!(command.hits[0].score > best_commit);
	}

	#[test]
	fn keywords_and_sub_match_without_highlights() {
		let f = Fixture::new();
		let ctx = f.ctx(None);
		// "remotes" only appears in Fetch all's keywords.
		let hits: Vec<Hit> = search(&ctx, Scope::All, "remotes")
			.into_iter()
			.filter(|s| s.group == Group::Commands)
			.flat_map(|s| s.hits)
			.collect();
		assert!(
			hits
				.iter()
				.any(|h| h.item.label == "Fetch all" && h.marks.is_empty())
		);
		assert!(hits.iter().all(|h| h.item.label != "Push"));
	}

	#[test]
	fn commits_match_by_sha_prefix_subject_and_author() {
		let f = Fixture::new();
		let ctx = f.ctx(None);
		let by_sha = search(&ctx, Scope::Git, "ef01");
		assert_eq!(by_sha[0].hits[0].item.label, "Add palette");
		assert_eq!(by_sha[0].hits[0].item.action, Action::Jump(f.commits[1].id.clone()));
		let by_author = search(&ctx, Scope::Git, "linus");
		assert_eq!(by_author[0].hits[0].item.label, "Refactor fetch loop");
		assert!(by_author[0].hits[0].marks.is_empty());
	}

	#[test]
	fn scattered_subsequences_in_long_texts_do_not_match() {
		let mut f = Fixture::new();
		f.commits.push(commit(
			&"c".repeat(40),
			"feat(git): bound cached repository snapshots",
			"Ada",
		));
		let ctx = f.ctx(None);
		let fetch: Vec<String> = search(&ctx, Scope::Git, "fetch")
			.into_iter()
			.flat_map(|s| s.hits)
			.map(|h| h.item.label)
			.collect();
		assert_eq!(fetch, ["Refactor fetch loop"]);
	}

	#[test]
	fn all_scope_caps_refs_and_commits_and_counts_the_rest() {
		let mut f = Fixture::new();
		f.commits = (0..40)
			.map(|i| commit(&format!("{i:040x}"), &format!("Change {i}"), "Ada"))
			.collect();
		let ctx = f.ctx(None);
		let sections = search(&ctx, Scope::All, "");
		let commits = sections
			.iter()
			.find(|s| s.group == Group::Commits)
			.expect("commits section");
		assert_eq!(commits.hits.len(), 5);
		assert_eq!(commits.more, 35);
		let commands = sections
			.iter()
			.find(|s| s.group == Group::Commands)
			.expect("commands section");
		assert_eq!(commands.more, 0, "every command lists");
		let scoped = search(&ctx, Scope::Git, "");
		let commits = scoped
			.iter()
			.find(|s| s.group == Group::Commits)
			.expect("commits section");
		assert_eq!(commits.hits.len(), 40);
		assert_eq!(commits.more, 0);
	}

	#[test]
	fn selected_commit_and_operation_commands_appear_when_they_apply() {
		let f = Fixture::new();
		let mut ctx = f.ctx(None);
		if let Some(repo) = &mut ctx.repo {
			repo.selected = Some(f.commits[0].id.as_str());
			repo.operation = Some(stencil_git::model::OperationKind::Rebase);
			repo.stashes = 2;
		}
		let labels = labels(&search(&ctx, Scope::All, ""), Group::Commands);
		for want in [
			"Cherry-pick commit",
			"Revert commit",
			"Continue rebase",
			"Abort rebase",
			"Pop stash",
			"Explain commit with AI",
		] {
			assert!(labels.iter().any(|l| l == want), "missing {want}");
		}
		assert!(!labels.iter().any(|l| l == "Edit commit message…"), "selection is not HEAD");
	}

	#[test]
	fn no_repository_keeps_clone_and_create_only() {
		let ctx = Context {
			repo:    None,
			split:   false,
			blame:   false,
			tree:    false,
			density: GraphDensity::Rich,
			phone:   false,
			now:     0,
		};
		let labels = all_labels(&ctx, Scope::All);
		assert_eq!(labels, ["Clone repository…", "Create repository…"]);
		assert!(search(&ctx, Scope::Git, "").is_empty());
	}

	#[test]
	fn graph_density_command_flips_label_with_setting() {
		let f = Fixture::new();
		let mut ctx = f.ctx(None);
		let rich_labels = labels(&search(&ctx, Scope::Commands, "density"), Group::Commands);
		assert!(rich_labels.iter().any(|l| l == "Compact graph density"), "{rich_labels:?}");
		ctx.density = GraphDensity::Compact;
		let compact_labels = labels(&search(&ctx, Scope::Commands, "density"), Group::Commands);
		assert!(compact_labels.iter().any(|l| l == "Rich graph density"), "{compact_labels:?}");
	}

	/// The Branches section as every branch made into a row, ranked and
	/// cut: what [`branch_hits`] must keep showing.
	fn branches_by_ranking_all(
		branches: &[Branch],
		query: &str,
		cap: usize,
	) -> (Vec<String>, usize) {
		let local: Vec<&Branch> = branches.iter().filter(|b| b.remote.is_none()).collect();
		let mut ordered = local.clone();
		ordered.sort_by_key(|b| !b.current);
		let mut items: Vec<Item> = ordered
			.into_iter()
			.map(|b| BranchItem::Local(b).item())
			.collect();
		items.extend(
			branches
				.iter()
				.filter(|b| b.remote.is_some())
				.filter(|b| b.short() != "HEAD" && !local.iter().any(|l| l.name == b.short()))
				.map(|b| BranchItem::Remote(b).item()),
		);
		let hits = rank(items, query);
		let total = hits.len();
		(hits.into_iter().take(cap).map(|h| h.item.label).collect(), total)
	}

	#[test]
	fn branch_hits_rank_as_building_every_row_did() {
		let mut f = Fixture::new();
		f.branches = vec![
			branch("dev", None, false),
			branch("main", None, true),
			branch("feature/login", None, false),
			branch("origin/HEAD", Some("origin"), false),
			branch("origin/main", Some("origin"), false),
			branch("origin/dev", Some("origin"), false),
		];
		// Equal scores past the cut: the tie keeps registry order.
		for i in 0..40 {
			f.branches
				.push(branch(&format!("origin/topic-{i:02}"), Some("origin"), false));
		}
		f.branches
			.push(branch("upstream/login", Some("upstream"), false));
		let ctx = f.ctx(None);
		for (query, cap) in [("", 5), ("", 300), ("topic", 8), ("login", 8), ("tpc1", 3), ("zzz", 8)]
		{
			let (hits, total) = branch_hits(&ctx, query, cap, None);
			let labels: Vec<String> = hits.into_iter().map(|h| h.item.label).collect();
			assert_eq!((labels, total), branches_by_ranking_all(&f.branches, query, cap), "{query:?}");
		}
		let (hits, _) = branch_hits(&ctx, "", 300, None);
		let labels: Vec<&str> = hits.iter().map(|h| h.item.label.as_str()).collect();
		assert_eq!(
			labels[..4],
			["main", "dev", "feature/login", "origin/topic-00"],
			"no remote twin, no HEAD"
		);
	}

	#[test]
	fn branch_section_counts_the_matches_past_its_rows() {
		let mut f = Fixture::new();
		f.branches = (0..8)
			.map(|i| branch(&format!("origin/t{i}"), Some("origin"), false))
			.collect();
		// Exactly the All scope's 8 rows while typing: nothing more.
		let at_cap = search(&f.ctx(None), Scope::All, "t");
		let sec = at_cap
			.iter()
			.find(|s| s.group == Group::Branches)
			.expect("branches");
		assert_eq!((sec.hits.len(), sec.more), (8, 0));
		f.branches.push(branch("origin/t8", Some("origin"), false));
		let past = search(&f.ctx(None), Scope::All, "t");
		let sec = past
			.iter()
			.find(|s| s.group == Group::Branches)
			.expect("branches");
		assert_eq!((sec.hits.len(), sec.more), (8, 1));
	}

	#[test]
	fn frecency_decays_over_time_and_boosts_frequent_commands() {
		let mut frec = Frecency::default();
		let t0 = 1_700_000_000;
		assert_eq!(frec.boost("cmd:push", t0), 0.0);
		frec.record("cmd:push", t0);
		let b1 = frec.boost("cmd:push", t0);
		frec.record("cmd:push", t0);
		frec.record("cmd:push", t0);
		let b3 = frec.boost("cmd:push", t0);
		assert!(b3 > b1 && b1 > 0.0, "higher count boosts higher");

		// After one 7-day half-life, boost halves.
		let after_week = frec.boost("cmd:push", t0 + 7 * 86_400);
		assert!((after_week - b3 * 0.5).abs() < 1e-6);

		// Among commands found by a shared synonym, a frequently used one comes
		// first; a command named by the query stays above them.
		let f = Fixture::new();
		let mut ctx = f.ctx(None);
		ctx.now = t0;
		let mut frec2 = Frecency::default();
		for _ in 0..10 {
			frec2.record("cmd:push", t0);
		}
		let sections = search_with_frecency(&ctx, Scope::Commands, "sync", Some(&frec2));
		let cmds = &sections[0].hits;
		assert_eq!(cmds[0].item.action, Action::SyncSubmodules);
		assert_eq!(cmds[1].item.action, Action::Push);
	}

	#[test]
	fn live_search_commits_domain_and_shallow_cleanup_commands() {
		let f = Fixture::new();
		let mut ctx = f.ctx(None);
		if let Some(repo) = &mut ctx.repo {
			repo.shallow = true;
		}
		assert_eq!(parse_commit_search_domain("commits: login"), Some("login"));
		assert_eq!(parse_commit_search_domain("#ef01"), Some("ef01"));
		assert_eq!(parse_commit_search_domain("fetch"), None);

		// Live SEARCH_COMMITS prefix scopes strictly to Group::Commits.
		let secs = search(&ctx, Scope::All, "commits: login");
		assert_eq!(secs.len(), 1);
		assert_eq!(secs[0].group, Group::Commits);
		assert_eq!(secs[0].hits[0].item.label, "Fix login redirect");

		// Synonym keyword ("shelve") finds Stash changes.
		let shelve = search(&ctx, Scope::Commands, "shelve");
		assert!(
			shelve[0]
				.hits
				.iter()
				.any(|h| h.item.action == Action::Stash)
		);

		// Shallow & cleanup commands appear when applicable.
		let cmds = labels(&search(&ctx, Scope::Commands, ""), Group::Commands);
		assert!(cmds.iter().any(|l| l == "Clean up branches…"));
		assert!(cmds.iter().any(|l| l == "Deepen history (+50)"));
		assert!(cmds.iter().any(|l| l == "Unshallow repository"));
	}

	#[test]
	fn checkout_worktree_path_matches_local_and_remote_branch_names() {
		let snap = Snapshot {
			branches: vec![
				Branch {
					name:     String::from("feat/wt"),
					remote:   None,
					target:   String::from("111"),
					upstream: Some(String::from("origin/feat/wt")),
					ahead:    0,
					behind:   0,
					gone:     false,
					current:  false,
				},
				Branch {
					name:     String::from("origin/feat/wt"),
					remote:   Some(String::from("origin")),
					target:   String::from("111"),
					upstream: None,
					ahead:    0,
					behind:   0,
					gone:     false,
					current:  false,
				},
			],
			worktrees: vec![stencil_git::model::Worktree {
				name:          String::from("wt-feat"),
				path:          std::path::PathBuf::from("/tmp/wt-feat"),
				branch:        Some(String::from("feat/wt")),
				head:          Some(String::from("111")),
				changes:       0,
				diff_counts:   stencil_git::model::DiffCounts::default(),
				locked:        false,
				locked_reason: None,
				prunable:      false,
				kind:          stencil_git::model::WorktreeKind::Linked,
			}],
			..Snapshot::default()
		};
		assert_eq!(
			checkout_worktree_path(&snap, "feat/wt"),
			Some(std::path::PathBuf::from("/tmp/wt-feat"))
		);
		assert_eq!(
			checkout_worktree_path(&snap, "origin/feat/wt"),
			Some(std::path::PathBuf::from("/tmp/wt-feat"))
		);
		assert_eq!(checkout_worktree_path(&snap, "other"), None);
	}
}
