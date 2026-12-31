//! A git block on the phone: the repository as a stack of pages.
//!
//! The block's root is one of two segments under a History | Refs switch
//! (`.gp-top`, in the toolbar's region): History is the graph
//! ([`super::graph`], two-line rows with the lanes as a gutter), Refs a
//! full-width digest of every ref kind under one filter (`.gp-refs`, in the
//! graph's region): branches (folders fold), stashes, tags and remotes,
//! each a touch row. A thumb-zone sync bar floats at the foot (`.gp-bar`):
//! the branch (it opens the branch switcher), Pull (a long press picks its
//! mode), Push (the white primary while commits wait to go up) and ⋯, the
//! repository's actions.
//!
//! Every object pushes its own page. A commit, stash or range is the
//! block's selection, shown full width in the inspector
//! ([`super::inspector`]); a branch is a page of its own here (`.gp-page`):
//! what is only on it, what is only on the checked-out branch, and a pill
//! to check it out or merge it. Pages stack: a commit's parent, a range's
//! commit or a branch page's commit push over the page they came from, and
//! Back ([`super::phone_pop`]) returns to it. [`levels`] names what lies
//! under the top page for the phone's Back.
//!
//! Select (History) enters range mode: tap the first and the last commit of
//! a span, the lanes staying beside the checks; the bar then copies the
//! range or opens its page.
//!
//! A long press opens an object's grouped action menu ([`menu`]; on a
//! commit, under its peek card), and what cannot be undone confirms in a
//! bottom action sheet naming its exact scope, with the safer choice beside
//! it ([`confirm`]).
//!
//! Phone shell only: on the desktop nothing here mounts.

use std::{fmt::Write as _, rc::Rc};

use stencil_git::{
	model::{
		Branch, Commit, Head, Oid, PullMode, ResetMode, Snapshot, Tag as GitTag, WorktreeKind, short,
	},
	ops::{Op, StashVerb},
	repo::{PendingKind, Selection},
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_ui::{Document, Event, EventKind, NodeId, PointerButton, Tag, gfx, ui};
use tern_icons::Icon;

use super::{
	Origin,
	avatar::{AuthorAvatar, Images},
	code,
	dialog::Form,
	fmt, menus,
};
use crate::view::{
	Tern,
	phone_sheet::{self, Detent, Row, Spec},
	touch::{self, Haptic},
};

/// The two roots of a git block on the phone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
	/// The commit graph.
	#[default]
	History,
	/// Branches, stashes, tags and remotes.
	Refs,
}

impl Tab {
	/// Back's name for it.
	fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::History => tr!("git.pages.history"),
			Self::Refs => tr!("git.pages.refs"),
		}
	}
}

/// A branch a page shows: local, or remote-tracking on `remote`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRef {
	/// Its short name (`main`, `feature/lanes`).
	pub name:   String,
	/// The remote of a remote-tracking branch.
	pub remote: Option<String>,
}

impl BranchRef {
	/// A local branch.
	pub fn local(name: &str) -> Self {
		Self { name: name.to_owned(), remote: None }
	}

	/// What git calls it (`origin/main` for a remote-tracking one).
	pub fn full(&self) -> String {
		match &self.remote {
			Some(r) if !self.name.starts_with(&format!("{r}/")) => format!("{r}/{}", self.name),
			_ => self.name.clone(),
		}
	}
}

/// The phone pages of one git block (a field of its graph).
#[derive(Default)]
pub struct State {
	/// Which root shows.
	pub(super) tab:   Tab,
	/// Range mode: the commits tapped so far (first, then last).
	pub(super) range: Option<Vec<Oid>>,
	/// Selections under the shown one, oldest first: Back restores them.
	stack:            Vec<Vec<Oid>>,
	/// The branch page over Refs.
	branch:           Option<BranchRef>,
	/// The refs digest's filter.
	filter:           String,
	/// Folded branch folders and remotes (by name) and sections.
	folded:           HashSet<String>,
	/// Pages past the first each refs list shows, by list key (`b`
	/// branches, `t` tags, `r:<remote>` a remote's branches).
	more:             HashMap<String, usize>,
	/// Operations that were running at the last sync (their end plays a
	/// haptic).
	busy:             Vec<u64>,
}

#[derive(Clone)]
enum PagesAction {
	Tab(Tab),
	StartRange,
	EndRange,
	Branch,
	Pull,
	HoldPull(gfx::Rect),
	Push,
	More,
	CopyRange,
	ViewRange,
	Filter(String),
	Fold(String),
	/// Shows the next page of refs list `key` ([`State::more`]).
	MoreRefs(String),
	OpenForm(Form),
	OpenBranch(BranchRef),
	HoldBranch(BranchRef, Vec2),
	PopStash {
		index:  usize,
		target: Oid,
	},
	Inspect(Oid),
	HoldStash(usize, Vec2),
	Jump(Oid),
	HoldTag(String, Vec2),
	PushCommit(String),
	ShowInHistory(Option<Oid>),
	Checkout(String),
	Merge(String, String),
	HoldBranchMore(BranchRef, gfx::Rect),
}

fn state(app: &Tern, id: u64) -> Option<&State> {
	super::view(app, id).map(|v| &v.graph.pages)
}

fn state_mut(app: &mut Tern, id: u64) -> Option<&mut State> {
	super::view_mut(app, id).map(|v| &mut v.graph.pages)
}

/// Whether git block `id` shows History's commits (not Refs, a branch
/// page or range mode's taps): what the graph's rows do on a tap.
pub fn ranging(app: &Tern, id: u64) -> bool {
	phone(app) && state(app, id).is_some_and(|s| s.range.is_some())
}

/// The phone shell is on.
const fn phone(app: &Tern) -> bool {
	crate::view::phone::on(app)
}

// ------------------------------------------------------------------ levels

/// What a stacked selection is called (`abaa79b`, `3 commits`).
fn sel_label(ids: &[Oid]) -> String {
	match ids {
		[one] => short(one).to_owned(),
		many => tr!("git.pages.count_commits", count = many.len()),
	}
}

/// The levels under git block `id`'s top page, root first: the segment,
/// the branch page under a selection, then the stacked selections. Empty at
/// a root.
pub fn levels(app: &Tern, id: u64) -> Vec<String> {
	let Some(repo) = super::repo(app, id) else {
		return Vec::new();
	};
	let s = state(app, id);
	let tab = s.map_or_default(|s| s.tab);
	let branch = s.and_then(|s| s.branch.as_ref());
	let paged = repo.sel != Selection::None || repo.open.is_some();
	if !paged && branch.is_none() {
		return Vec::new();
	}
	let mut out = vec![String::from(tab.label())];
	if paged {
		if let Some(b) = branch {
			out.push(b.full());
		}
		if let Some(s) = s {
			out.extend(s.stack.iter().map(|ids| sel_label(ids)));
		}
	}
	out
}

/// Goes up `levels` of git block `id`'s pages below an open file: the
/// selection (back to the one under it, else to the root or the branch
/// page), then the branch page.
pub fn pop(app: &mut Tern, id: u64, levels: usize) {
	for _ in 0..levels {
		let selected = super::repo(app, id).is_some_and(|r| r.sel != Selection::None);
		if selected {
			let under = state_mut(app, id).and_then(|s| s.stack.pop());
			super::with_repo(app, id, |repo, _| match &under {
				Some(ids) => select_ids(repo, ids),
				None => repo.clear_selection(),
			});
		} else if let Some(s) = state_mut(app, id).filter(|s| s.branch.is_some()) {
			s.branch = None;
		} else {
			break;
		}
	}
	app.render();
}

/// Selects `ids` (one commit, or a span of graph rows) in `repo`.
fn select_ids(repo: &mut stencil_git::repo::RepoSession, ids: &[Oid]) {
	match ids {
		[] => repo.clear_selection(),
		[one] if !repo.snap.commits.iter().any(|c| &c.id == one) => repo.inspect(one),
		[one] => repo.select_commit(one, false, false),
		[first, .., last] => {
			repo.select_commit(first, false, false);
			repo.select_commit(last, true, false);
		},
	}
}

/// Pushes the page of commit `commit` over git block `id`'s current one:
/// what shows now (a commit or range) stays under it, for Back.
pub fn push_commit(app: &mut Tern, id: u64, commit: &str) {
	let under = super::repo(app, id).and_then(|r| match &r.sel {
		Selection::Commits { ids, .. } => Some(ids.clone()),
		_ => None,
	});
	if let (Some(ids), Some(s)) = (under, state_mut(app, id)) {
		s.stack.push(ids);
	}
	super::with_repo(app, id, |repo, _| repo.jump(commit));
	app.render();
}

// -------------------------------------------------------------------- sync

/// What the header and the bar show.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Bar {
	tab:   Tab,
	/// Refs count.
	refs:  usize,
	/// Branch name (detached: the short SHA) and whether detached.
	head:  Option<(String, bool)>,
	/// Ahead / behind.
	ab:    (u32, u32),
	/// Only a complete snapshot allows repository actions.
	ready: bool,
	/// Running: fetch, pull, push.
	busy:  (bool, bool, bool),
	/// Range mode's picks.
	range: Option<Vec<Oid>>,
	/// The span the picks cover (newest first).
	span:  Vec<Oid>,
	/// A page covers the root.
	paged: bool,
}

/// One action boundary for the block's lifetime, including shell changes.
pub(super) fn install(doc: &mut Document, root: NodeId, id: u64) {
	doc.on_action::<PagesAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| handle_action(app, id, &action));
		true
	});
}

/// Mounts the phone controls and pages on shell entry, releases them on exit.
pub(super) fn sync(app: &mut Tern, id: u64, tools: NodeId) {
	let Some(regions) = super::view(app, id).map(|v| v.regions) else {
		return;
	};
	let on = phone(app);
	let mounted = app.ui.has_class(regions.root, "gp");
	if !on && !mounted {
		return;
	}
	app.ui.toggle_class(regions.root, "gp", on);
	// The desktop toolbar and graph own their own retained roots. These
	// patches own only the phone siblings, released together on shell exit.
	let mut top = NodeId::default();
	let mut bar = NodeId::default();
	let mut range = NodeId::default();
	ui!(patch &mut app.ui, tools =>
		<div>
			if on {
				<div ref={&mut top}/>
				<div ref={&mut bar}/>
				<div ref={&mut range}/>
			}
		</div>
	);
	if on {
		sync_busy(app, id);
		sync_bar(app, id, top, bar, range);
	} else {
		for class in ["gp-refs-on", "gp-paged", "gp-ranging", "gp-range-in"] {
			app.ui.remove_class(regions.root, class);
		}
		if let Some(s) = state_mut(app, id) {
			s.range = None;
			s.filter.clear();
			s.more.clear();
		}
	}
	sync_content(app, id);
}

/// Filtering or folding changes the digest, not the toolbar or the graph.
fn sync_content(app: &mut Tern, id: u64) {
	let Some(host) = super::view(app, id).map(|v| v.regions.graph) else {
		return;
	};
	let on = phone(app);
	let branch = if on { page_model(app, id) } else { None };
	let mut list = NodeId::default();
	let mut page = NodeId::default();
	let mut pill = NodeId::default();
	ui!(patch &mut app.ui, host =>
		<div>
			if on {
				<div class="gp-refs" role="region" aria-label={tr!("git.pages.refs")}>
					<label class="gp-filter">
						<i:search/>
						<input placeholder={tr!("git.pages.filter_branches_tags_stashes")}
							autocomplete="off" spellcheck="false"
							aria-label={tr!("git.pages.filter_refs")}
							on:input={move |doc: &mut Document, ev| {
								let text = doc.input_value(ev.target).to_owned();
								doc.emit(ev.current, PagesAction::Filter(text));
							}}/>
					</label>
					<div ref={&mut list} class="gp-list"/>
				</div>
				for m in branch.iter(), key = m.branch.full() {
					<div style="display:contents">
						<div ref={&mut page} class="gp-page" role="region" aria-label={tr!("git.pages.branch")}/>
						<div ref={&mut pill}/>
					</div>
				}
			}
		</div>
	);
	if on {
		if branch.is_none()
			&& let Some(s) = state_mut(app, id)
		{
			// A deleted or renamed branch returns to Refs.
			s.branch = None;
		}
		sync_refs(app, id, list);
		if let Some(m) = branch {
			for c in m.here.iter().chain(&m.there) {
				app.git.avatars.request(&app.session.repos, &c.email);
			}
			let images = app.git.avatars.images();
			patch_page(&mut app.ui, page, pill, &images, &m);
		}
	}
}

/// Dispatches a [`PagesAction`] emitted inside git block `id`'s phone pages.
fn handle_action(app: &mut Tern, id: u64, action: &PagesAction) {
	match action {
		PagesAction::Tab(tab) => set_tab(app, id, *tab),
		PagesAction::StartRange => start_range(app, id, None),
		PagesAction::EndRange => end_range(app, id),
		PagesAction::Branch => act(app, id, branch_switcher),
		PagesAction::Pull => act(app, id, |app, o| {
			super::pull(app, o, None);
			app.render();
		}),
		PagesAction::HoldPull(rect) => hold_pull(app, id, *rect),
		PagesAction::Push => act(app, id, |app, o| {
			super::run(app, o, Op::Push { force: false });
			app.render();
		}),
		PagesAction::More => act(app, id, actions_sheet),
		PagesAction::CopyRange => copy_range(app, id),
		PagesAction::ViewRange => view_range(app, id),
		PagesAction::Filter(text) => {
			if let Some(s) = state_mut(app, id) {
				s.filter = text.clone();
			}
			sync_content(app, id);
		},
		PagesAction::Fold(key) => fold(app, id, key),
		PagesAction::MoreRefs(key) => {
			if let Some(s) = state_mut(app, id) {
				*s.more.entry(key.clone()).or_default() += 1;
			}
			sync_content(app, id);
		},
		PagesAction::OpenForm(form) => {
			let form = match form {
				Form::CreateTag { .. } => {
					let Some(at) =
						super::repo(app, id).and_then(|r| r.snap.head.oid().map(str::to_owned))
					else {
						return;
					};
					Form::CreateTag { at }
				},
				other => other.clone(),
			};
			act(app, id, |app, o| super::dialog::open(app, o, form));
		},
		PagesAction::OpenBranch(branch) => open_branch(app, id, branch.clone()),
		PagesAction::HoldBranch(branch, point) => {
			let groups = branch_actions(app, id, branch);
			touch::haptic(app, Haptic::Medium);
			menu(app, Anchor::Point(*point), None, groups);
		},
		PagesAction::PopStash { index, target } => {
			let op = Op::StashEntry { verb: StashVerb::Pop, index: *index, target: target.clone() };
			act(app, id, |app, o| super::run(app, o, op));
			touch::haptic(app, Haptic::Success);
			app.render();
		},
		PagesAction::Inspect(target) => {
			super::with_repo(app, id, |repo, _| repo.inspect(target));
			app.render();
		},
		PagesAction::HoldStash(index, point) => hold_stash(app, id, *index, *point),
		PagesAction::Jump(target) => {
			super::with_repo(app, id, |repo, _| repo.jump(target));
			app.render();
		},
		PagesAction::HoldTag(name, point) => {
			let groups = tag_actions(app, id, name);
			touch::haptic(app, Haptic::Medium);
			menu(app, Anchor::Point(*point), None, groups);
		},
		PagesAction::PushCommit(to) => push_commit(app, id, to),
		PagesAction::ShowInHistory(tip) => {
			if let Some(s) = state_mut(app, id) {
				s.branch = None;
				s.tab = Tab::History;
			}
			if let Some(tip) = tip {
				super::with_repo(app, id, |repo, _| {
					repo.jump(tip);
					repo.clear_selection();
				});
			}
			app.render();
		},
		PagesAction::Checkout(name) => checkout(app, id, name),
		PagesAction::Merge(full, into) => {
			act(app, id, |app, o| {
				let text = tr!(
					"git.pages.merged_value_into_into",
					value = full,
					into = stencil_i18n::Arg::display(into)
				);
				super::run_undoable(app, o, Op::Merge(full.clone()), text);
			});
			touch::haptic(app, Haptic::Success);
			app.render();
		},
		PagesAction::HoldBranchMore(branch, rect) => {
			let groups = branch_actions(app, id, branch);
			menu(app, Anchor::Above(*rect), None, groups);
		},
	}
}

/// Runs `f` with git block `id`'s repository, from that block.
fn act(app: &mut Tern, id: u64, f: impl FnOnce(&mut Tern, &Origin)) {
	if let Some(origin) = Origin::block(app, id) {
		f(app, &origin);
	}
}

/// Plays a success haptic as each sync operation of git block `id` lands.
fn sync_busy(app: &mut Tern, id: u64) {
	let now: Vec<u64> = super::repo(app, id).map_or_default(|r| {
		r.running
			.iter()
			.filter(|p| {
				matches!(
					r.pending_kind(p.ticket),
					Some(
						PendingKind::Fetch | PendingKind::Pull | PendingKind::Push | PendingKind::PushTag
					)
				)
			})
			.map(|p| p.ticket)
			.collect()
	});
	let Some(s) = state_mut(app, id) else {
		return;
	};
	let landed = s.busy.iter().any(|ticket| !now.contains(ticket));
	s.busy = now;
	if landed {
		touch::haptic(app, Haptic::Success);
	}
}

/// The span range mode's picks cover in git block `id`'s graph, newest
/// first.
fn span(app: &Tern, id: u64, picks: &[Oid]) -> Vec<Oid> {
	let Some(repo) = super::repo(app, id) else {
		return Vec::new();
	};
	let rows: Vec<usize> = picks
		.iter()
		.filter_map(|p| repo.snap.commits.iter().position(|c| &c.id == p))
		.collect();
	match (rows.iter().min(), rows.iter().max()) {
		(Some(&lo), Some(&hi)) => repo.snap.commits[lo..=hi]
			.iter()
			.map(|c| c.id.clone())
			.collect(),
		_ => Vec::new(),
	}
}

/// The commits git block `id`'s range mode marks (its span).
pub fn picked(app: &Tern, id: u64) -> Vec<Oid> {
	match state(app, id).and_then(|s| s.range.as_ref()) {
		Some(picks) => span(app, id, picks),
		None => Vec::new(),
	}
}

/// What git block `id`'s header and bar show now.
fn bar_model(app: &Tern, id: u64) -> Option<Bar> {
	let repo = super::repo(app, id)?;
	let s = state(app, id)?;
	let head = Some(match &repo.snap.head {
		Head::Branch { name, .. } => (name.clone(), false),
		Head::Detached { oid } => (short(oid).to_owned(), true),
	});
	let ab = repo
		.snap
		.branches
		.iter()
		.find(|b| b.current)
		.map_or_default(|b| (b.ahead, b.behind));
	let refs = repo
		.snap
		.branches
		.iter()
		.filter(|b| b.remote.is_none())
		.count()
		+ repo.snap.tags.len()
		+ repo.snap.stashes.len()
		+ repo.snap.remotes.len();
	let range = s.range.clone();
	let span = range.as_deref().map_or_default(|p| span(app, id, p));
	let paged = repo.sel != Selection::None || repo.open.is_some() || s.branch.is_some();
	Some(Bar {
		tab: s.tab,
		refs,
		head,
		ab,
		ready: repo.ready,
		busy: super::toolbar::sync_running(repo),
		range,
		span,
		paged,
	})
}

/// How long range mode's slide-in lasts (ms; git-repo-phone.css
/// `gpRangeIn`).
const RANGE_IN_MS: f64 = 500.0;

/// Syncs git block `id`'s header and bar.
fn sync_bar(app: &mut Tern, id: u64, top: NodeId, bar: NodeId, range: NodeId) {
	let Some(next) = bar_model(app, id) else {
		return;
	};
	let root = super::view(app, id).map(|v| v.regions.root);
	let doc = &mut app.ui;
	if let Some(root) = root {
		doc.toggle_class(root, "gp-refs-on", next.tab == Tab::Refs);
		doc.toggle_class(root, "gp-paged", next.paged);
		let entering = next.range.is_some() && !doc.has_class(root, "gp-ranging");
		doc.toggle_class(root, "gp-ranging", next.range.is_some());
		// Range mode slides the rows' content in once (git-repo-phone.css
		// `.gp-range-in`); rows mounted afterwards don't replay it.
		if entering {
			doc.add_class(root, "gp-range-in");
			doc.after_for(root, RANGE_IN_MS, move |doc| {
				if doc.contains(root) {
					doc.remove_class(root, "gp-range-in");
				}
			});
		}
	}
	let ranging = next.range.is_some();
	let count = next.span.len();
	let picks_len = next.range.as_deref().map_or(0, |p| p.len());
	let rhead_label = match (picks_len, count) {
		(0, _) => tr!("git.pages.tap_the_first_commit").into_owned(),
		(1, _) => tr!("git.pages.tap_the_last_commit").into_owned(),
		(_, n) => tr!("git.pages.n_selected", n = stencil_i18n::Arg::display(&n)),
	};
	let rhead_span = match next.span.as_slice() {
		[newest, .., oldest] => format!("{}..{}", short(oldest), short(newest)),
		[one] => short(one).to_owned(),
		[] => String::new(),
	};
	let ready = count > 1;
	let view_label = if ready {
		tr!("git.pages.view_count_commits", count = count)
	} else {
		tr!("git.pages.view_commits").into_owned()
	};
	ui!(patch doc, top =>
		<div class="gp-top">
			<div class="gp-seg" class:refs={next.tab == Tab::Refs} class:gone={ranging}
				role="tablist" aria-label={tr!("git.pages.repository")}>
				<span class="gp-thumb" aria-hidden="true"/>
				<button class="gp-tab" role="tab" data-tab="history"
					aria-selected={if next.tab != Tab::Refs { "true" } else { "false" }}
					on:click={PagesAction::Tab(Tab::History)}>{tr!("git.pages.history")}</button>
				<button class="gp-tab" role="tab" data-tab="refs"
					aria-selected={if next.tab == Tab::Refs { "true" } else { "false" }}
					on:click={PagesAction::Tab(Tab::Refs)}>
					{tr!("git.pages.refs")}<span class="gp-n" class:gone={next.refs == 0}>{next.refs.to_string()}</span>
				</button>
			</div>
			<button class="gp-select tp-press tp-btn" class:gone={next.tab != Tab::History || ranging}
				title={tr!("git.pages.select_a_range_of_commits")}
				on:click={PagesAction::StartRange}>{tr!("git.pages.select")}</button>
			<div class="gp-rhead" hidden={!ranging}>
				<b class="gp-rn">{rhead_label}</b>
				<span class="gp-rspan">{rhead_span}</span>
				<button class="gp-cancel tp-press tp-btn"
					on:click={PagesAction::EndRange}>{tr!("git.pages.cancel")}</button>
			</div>
		</div>
	);
	let branch_label = next.head.as_ref().map_or_else(
		|| tr!("git.pages.switch_branch").into_owned(),
		|(name, _)| {
			tr!("git.pages.branch_name_switch_branch", name = stencil_i18n::Arg::display(name))
		},
	);
	ui!(patch doc, bar =>
		<div class="gp-bar" role="toolbar" aria-label={tr!("git.pages.sync")} hidden={ranging}>
			<button class="gp-b gp-branch tp-press tp-btn" disabled={!next.ready}
				class:detached={next.head.as_ref().is_some_and(|(_, d)| *d)}
				title={tr!("git.pages.switch_branch")}
				aria-label={branch_label}
				on:click={PagesAction::Branch}>
				if let Some((name, _)) = &next.head {
					<i:branch/>
					<span class="nm">{name.clone()}</span>
					if next.ab.0 > 0 {
						<span class="ab">{format!("↑{}", next.ab.0)}</span>
					}
				}
			</button>
			<button class="gp-b gp-pull tp-press tp-btn" disabled={!next.ready}
				class:busy={next.busy.1}
				title={tr!("git.pages.pull_hold_for_its_mode")}
				on:click={PagesAction::Pull}
				on:pointerdown={|doc: &mut Document, ev| {
					if is_hold(ev) {
						ev.prevent();
						ev.stop();
						let rect = doc.rect_now(ev.current).raw();
						doc.emit(ev.current, PagesAction::HoldPull(rect));
					}
				}}>
				<span class="gp-ic"><i:pull/></span>
				<span class="lb">{tr!("git.pages.pull")}</span>
				if next.ab.1 > 0 {
					<span class="gp-c">{next.ab.1.to_string()}</span>
				}
			</button>
			<button class="gp-b gp-push tp-press tp-btn" disabled={!next.ready}
				class:busy={next.busy.2}
				class:primary={next.ab.0 > 0}
				title={tr!("git.pages.push")}
				aria-label={tr!("git.pages.push_value_commits", value = next.ab.0)}
				on:click={PagesAction::Push}>
				<span class="gp-ic"><i:push/></span>
				<span class="lb">{tr!("git.pages.push")}</span>
				if next.ab.0 > 0 {
					<span class="gp-c">{next.ab.0.to_string()}</span>
				}
			</button>
			<button class="gp-b gp-more tp-press tp-btn" disabled={!next.ready}
				aria-label={tr!("git.pages.repository_actions")}
				title={tr!("git.pages.repository_actions")}
				on:click={PagesAction::More}><i:more/></button>
		</div>
	);
	ui!(patch doc, range =>
		<div class="gp-rbar" role="toolbar" aria-label={tr!("git.pages.range")} hidden={!ranging}>
			<button class="gp-b gp-copy tp-press tp-btn" disabled={count == 0}
				on:click={PagesAction::CopyRange}><i:copy/>{tr!("git.pages.copy_range")}</button>
			<button class="gp-b gp-view tp-press tp-btn" disabled={!ready}
				on:click={PagesAction::ViewRange}><i:layers/><span class="gp-vl">{view_label}</span></button>
		</div>
	);
}

/// Switches git block `id` to `tab`.
fn set_tab(app: &mut Tern, id: u64, tab: Tab) {
	let Some(s) = state_mut(app, id) else {
		return;
	};
	if s.tab == tab {
		return;
	}
	s.tab = tab;
	s.range = None;
	touch::haptic(app, Haptic::Selection);
	app.render();
}

/// Long press on Pull: its mode menu.
fn hold_pull(app: &mut Tern, id: u64, rect: gfx::Rect) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	let current = app.session.settings.git.pull_mode;
	let acts = PullMode::ALL
		.into_iter()
		.map(|mode| {
			let o = origin.clone();
			let icon = if mode == current {
				Icon::Check
			} else {
				Icon::Pull
			};
			Act::new(mode.label(), icon, move |app| {
				touch::haptic(app, Haptic::Selection);
				app.session.settings.git.pull_mode = mode;
				app.session.save_settings();
				super::pull(app, &o, Some(mode));
				app.render();
			})
		})
		.collect();
	touch::haptic(app, Haptic::Medium);
	menu(app, Anchor::Above(rect), None, vec![acts]);
}

// --------------------------------------------------------------- range mode

/// Enters range mode in git block `id`, `first` already picked (Select
/// range from here).
pub fn start_range(app: &mut Tern, id: u64, first: Option<Oid>) {
	let Some(s) = state_mut(app, id) else {
		return;
	};
	s.tab = Tab::History;
	s.range = Some(first.into_iter().collect());
	if super::repo(app, id).is_some_and(|r| r.sel != Selection::None) {
		super::with_repo(app, id, |repo, _| repo.clear_selection());
	}
	app.render();
}

/// Leaves range mode.
fn end_range(app: &mut Tern, id: u64) {
	if let Some(s) = state_mut(app, id) {
		s.range = None;
	}
	app.render();
}

/// A tap on commit `commit` in range mode: the first, then the last of the
/// span (a third tap starts over from it).
pub fn range_tap(app: &mut Tern, id: u64, commit: &str) {
	let Some(picks) = state_mut(app, id).and_then(|s| s.range.as_mut()) else {
		return;
	};
	if picks.len() >= 2 {
		picks.clear();
	}
	picks.push(commit.to_owned());
	let closed = picks.len() == 2;
	touch::haptic(
		app,
		if closed {
			Haptic::Light
		} else {
			Haptic::Selection
		},
	);
	app.render();
}

/// Copies the range (`oldest..newest`).
fn copy_range(app: &mut Tern, id: u64) {
	let span = picked(app, id);
	let text = match span.as_slice() {
		[newest, .., oldest] => format!("{oldest}..{newest}"),
		[one] => one.clone(),
		[] => return,
	};
	menus::copy(app, &text);
	touch::haptic(app, Haptic::Success);
}

/// Opens the range's page.
fn view_range(app: &mut Tern, id: u64) {
	let span = picked(app, id);
	if span.len() < 2 {
		return;
	}
	if let Some(s) = state_mut(app, id) {
		s.range = None;
		s.stack.clear();
	}
	super::with_repo(app, id, |repo, _| select_ids(repo, &span));
	app.render();
}

// --------------------------------------------------------------------- refs

/// One row of the refs digest.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RefRow {
	/// A branch folder (its prefix, its branch count, folded).
	Folder(String, usize, bool),
	/// A local branch.
	Branch {
		name:     String,
		target:   Oid,
		current:  bool,
		upstream: Option<String>,
		ab:       (u32, u32),
		gone:     bool,
		nested:   bool,
	},
	/// A stash entry.
	Stash { index: usize, message: String, target: Oid, on: String },
	/// A tag (the newest is tinted).
	Tag { name: String, target: Oid, date: Option<i64>, newest: bool },
	/// A remote, with its branch count, folded.
	Remote { name: String, url: String, branches: usize, folded: bool },
	/// A remote's branch.
	RemoteBranch { remote: String, name: String, target: Oid },
	/// A linked worktree, or an ovnfs checkout (`checkout`).
	Worktree { name: String, path: String, checkout: bool },
	/// The `+N more` row ending refs list `key` ([`State::more`]), `hidden`
	/// refs past it.
	More { key: String, hidden: usize },
}

/// One section of the digest.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RefSection {
	kind:   &'static str,
	title:  std::borrow::Cow<'static, str>,
	count:  usize,
	folded: bool,
	rows:   Vec<RefRow>,
}

/// What the digest shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RefsModel {
	sections: Vec<RefSection>,
	/// Kinds with nothing in them, folded into one line.
	empty:    Vec<std::borrow::Cow<'static, str>>,
	/// Filtering.
	filtered: bool,
}

/// One entry of the branches list before it becomes rows.
enum BranchEntry<'a> {
	/// A folder (`feature/`), its matching branch count and folded.
	Folder(&'a str, usize, bool),
	/// A local branch, maybe inside a folder.
	Branch(&'a Branch, bool),
}

impl BranchEntry<'_> {
	/// Display order, as the mock reads: the current branch, then plain
	/// names, then folders, each with its branches.
	fn order(&self) -> (u8, &str) {
		match self {
			Self::Branch(b, _) if b.current => (0, ""),
			Self::Branch(b, false) => (1, &b.name),
			Self::Folder(f, ..) => (2, f),
			Self::Branch(b, true) => (2, &b.name),
		}
	}
}

/// The rows of `entries` (in [`BranchEntry::order`]) until `limit` rows,
/// then a `+N more` row (key `b`) when branches remain.
fn branch_rows(entries: &[BranchEntry<'_>], limit: usize) -> Vec<RefRow> {
	let mut rows = Vec::new();
	let mut hidden = 0;
	for e in entries {
		if rows.len() >= limit {
			hidden += usize::from(matches!(e, BranchEntry::Branch(..)));
			continue;
		}
		rows.push(match e {
			BranchEntry::Folder(f, n, folded) => RefRow::Folder((*f).to_owned(), *n, *folded),
			BranchEntry::Branch(b, nested) => RefRow::Branch {
				name:     b.name.clone(),
				target:   b.target.clone(),
				current:  b.current,
				upstream: b.upstream.clone(),
				ab:       (b.ahead, b.behind),
				gone:     b.gone,
				nested:   *nested,
			},
		});
	}
	if hidden > 0 {
		rows.push(RefRow::More { key: String::from("b"), hidden });
	}
	rows
}

/// Up to `limit` of `items` as rows by `row`, then a `+N more` row for
/// list `key` when more remain.
fn paged_rows<T>(
	items: impl Iterator<Item = T>,
	limit: usize,
	key: impl FnOnce() -> String,
	mut row: impl FnMut(T) -> RefRow,
) -> Vec<RefRow> {
	let mut rows = Vec::new();
	let mut hidden = 0;
	for item in items {
		if rows.len() < limit {
			rows.push(row(item));
		} else {
			hidden += 1;
		}
	}
	if hidden > 0 {
		rows.push(RefRow::More { key: key(), hidden });
	}
	rows
}

/// The digest of git block `id`. Branches, tags and each remote's
/// branches show [`super::refs::PAGE`] refs a page, as the Refs tab does.
fn refs_model(app: &Tern, id: u64) -> Option<RefsModel> {
	let repo = super::repo(app, id)?;
	let s = state(app, id)?;
	let snap = &repo.snap;
	let q = s.filter.trim().to_lowercase();
	let hit = |t: &str| q.is_empty() || t.to_lowercase().contains(&q);
	let folded = |k: &str| s.folded.contains(k) && q.is_empty();
	let limit = |key: &str| super::refs::PAGE * (1 + s.more.get(key).copied().unwrap_or(0));
	let mut sections = Vec::new();
	let mut empty = Vec::new();

	// Branches, one level of folders.
	let local: Vec<&Branch> = snap
		.branches
		.iter()
		.filter(|b| b.remote.is_none() && hit(&b.name))
		.collect();
	let mut folders: HashMap<&str, usize> = HashMap::default();
	for b in &local {
		if let Some(i) = b.name.find('/') {
			*folders.entry(&b.name[..=i]).or_default() += 1;
		}
	}
	let rows = if folded("sec:branches") {
		Vec::new()
	} else {
		let shut: HashSet<&str> = folders
			.keys()
			.copied()
			.filter(|f| folded(&format!("dir:{f}")))
			.collect();
		let mut entries: Vec<BranchEntry<'_>> = folders
			.iter()
			.map(|(f, n)| BranchEntry::Folder(f, *n, shut.contains(f)))
			.collect();
		entries.extend(local.iter().filter_map(|b| {
			let folder = b.name.find('/').map(|i| &b.name[..=i]);
			(!folder.is_some_and(|f| shut.contains(f)))
				.then_some(BranchEntry::Branch(b, folder.is_some()))
		}));
		entries.sort_by(|a, b| a.order().cmp(&b.order()));
		branch_rows(&entries, limit("b"))
	};
	push_section(
		&mut sections,
		&mut empty,
		"branches",
		tr!("git.pages.branches"),
		snap.branches.iter().filter(|b| b.remote.is_none()).count(),
		folded("sec:branches"),
		rows,
	);

	let rows = snap
		.stashes
		.iter()
		.filter(|st| hit(&st.message) || hit(&format!("stash@{{{}}}", st.index)))
		.map(|st| {
			let (on, message) = split_stash(&st.message);
			RefRow::Stash { index: st.index, message, target: st.target.clone(), on }
		})
		.collect();
	push_section(
		&mut sections,
		&mut empty,
		"stashes",
		tr!("git.pages.stashes"),
		snap.stashes.len(),
		folded("sec:stashes"),
		rows,
	);

	let rows = if folded("sec:tags") || snap.tags.is_empty() {
		Vec::new()
	} else {
		let times: HashMap<&str, i64> = snap
			.commits
			.iter()
			.map(|c| (c.id.as_str(), c.time))
			.collect();
		let time_of = |oid: &str| times.get(oid).copied();
		// Newest first, ties in listing order.
		let order = |&(i, t): &(usize, &GitTag)| {
			(std::cmp::Reverse(time_of(&t.target).unwrap_or_default()), i)
		};
		let newest = snap
			.tags
			.iter()
			.enumerate()
			.min_by_key(order)
			.map(|(i, _)| i);
		let mut tags: Vec<_> = snap
			.tags
			.iter()
			.enumerate()
			.filter(|(_, t)| hit(&t.name))
			.collect();
		let total = tags.len();
		super::refs::least(&mut tags, limit("t"), |a, b| order(a).cmp(&order(b)));
		let mut rows: Vec<RefRow> = tags
			.iter()
			.map(|&(i, t)| RefRow::Tag {
				name:   t.name.clone(),
				target: t.target.clone(),
				date:   time_of(&t.target),
				newest: Some(i) == newest,
			})
			.collect();
		if total > rows.len() {
			rows.push(RefRow::More { key: String::from("t"), hidden: total - rows.len() });
		}
		rows
	};
	push_section(
		&mut sections,
		&mut empty,
		"tags",
		tr!("git.pages.tags"),
		snap.tags.len(),
		folded("sec:tags"),
		rows,
	);

	let mut rows = Vec::new();
	for r in snap.remotes.iter().filter(|_| !folded("sec:remotes")) {
		let of_remote = || {
			snap
				.branches
				.iter()
				.filter(|b| b.remote.as_deref() == Some(r.name.as_str()) && b.name != "HEAD")
		};
		let remote_hit = hit(&r.name);
		let shut = !s.folded.contains(&format!("open:{}", r.name)) && q.is_empty();
		let mut count = 0;
		let mut any = remote_hit;
		for b in of_remote() {
			count += 1;
			any = any || hit(&b.name);
		}
		if !any {
			continue;
		}
		rows.push(RefRow::Remote {
			name:     r.name.clone(),
			url:      r.url.clone(),
			branches: count,
			folded:   shut,
		});
		if !shut {
			rows.extend(paged_rows(
				of_remote().filter(|b| remote_hit || hit(&b.name)),
				limit(&format!("r:{}", r.name)),
				|| format!("r:{}", r.name),
				|b| RefRow::RemoteBranch {
					remote: r.name.clone(),
					name:   b.name.clone(),
					target: b.target.clone(),
				},
			));
		}
	}
	push_section(
		&mut sections,
		&mut empty,
		"remotes",
		tr!("git.pages.remotes"),
		snap.remotes.len(),
		folded("sec:remotes"),
		rows,
	);

	let rows = snap
		.worktrees
		.iter()
		.filter(|w| hit(&w.name))
		.map(|w| RefRow::Worktree {
			name:     w.name.clone(),
			path:     w.path.display().to_string(),
			checkout: w.kind == WorktreeKind::Checkout,
		})
		.collect();
	push_section(
		&mut sections,
		&mut empty,
		"worktrees",
		tr!("git.pages.worktrees"),
		snap.worktrees.len(),
		false,
		rows,
	);
	if snap.submodules.is_empty() {
		empty.push(tr!("git.pages.empty_submodules"));
	}
	Some(RefsModel { sections, empty, filtered: !q.is_empty() })
}

/// Adds a section, or names its kind among the empty ones.
fn push_section(
	sections: &mut Vec<RefSection>,
	empty: &mut Vec<std::borrow::Cow<'static, str>>,
	kind: &'static str,
	title: impl Into<std::borrow::Cow<'static, str>>,
	count: usize,
	folded: bool,
	rows: Vec<RefRow>,
) {
	if count == 0 {
		empty.push(match kind {
			"branches" => tr!("git.pages.empty_branches"),
			"stashes" => tr!("git.pages.empty_stashes"),
			"tags" => tr!("git.pages.empty_tags"),
			"remotes" => tr!("git.pages.empty_remotes"),
			"worktrees" => tr!("git.pages.empty_worktrees"),
			_ => kind.into(),
		});
		return;
	}
	sections.push(RefSection { kind, title: title.into(), count, folded, rows });
}

/// A stash message's branch and text: `On main: Try fuzzy matching` →
/// (`main`, `Try fuzzy matching`); `WIP on main: abaa79b Explain…` keeps
/// the subject.
fn split_stash(message: &str) -> (String, String) {
	let rest = message
		.strip_prefix("WIP on ")
		.or_else(|| message.strip_prefix("On "));
	match rest.and_then(|r| r.split_once(": ")) {
		Some((branch, text)) => (branch.to_owned(), text.to_owned()),
		None => (String::new(), message.to_owned()),
	}
}

/// Key for one [`RefRow`] inside its section card.
fn ref_row_key(row: &RefRow) -> String {
	match row {
		RefRow::Folder(prefix, ..) => format!("dir:{prefix}"),
		RefRow::Branch { name, .. } => format!("br:{name}"),
		RefRow::Stash { target, .. } => format!("st:{target}"),
		RefRow::Tag { name, .. } => format!("tg:{name}"),
		RefRow::Remote { name, .. } => format!("rm:{name}"),
		RefRow::RemoteBranch { remote, name, .. } => format!("rb:{remote}/{name}"),
		RefRow::Worktree { path, .. } => format!("wt:{path}"),
		RefRow::More { key, .. } => format!("more:{key}"),
	}
}

/// Rebuilds git block `id`'s refs digest when it changed.
fn sync_refs(app: &mut Tern, id: u64, list: NodeId) {
	let Some(next) = refs_model(app, id).map(Rc::new) else {
		return;
	};
	let empty_line = (!next.empty.is_empty() && !next.filtered)
		.then(|| tr!("git.pages.no_value", value = next.empty.join(" · ")));
	let doc = &mut app.ui;
	ui!(patch doc, list =>
		<div class="gp-list" memo={Rc::clone(&next)}>
			for sec in next.sections.iter().filter(|s| !(next.filtered && s.rows.is_empty())), key = sec.kind {
				<section class="gp-sec" class:folded={sec.folded} data-kind={sec.kind}>
					<header class="gp-sh">
						<button class="gp-shb tp-press"
							aria-expanded={if sec.folded { "false" } else { "true" }}
							on:click={PagesAction::Fold(format!("sec:{}", sec.kind))}>
							<span class="gp-tw"><i:chev/></span>
							<span class="t">{sec.title.as_ref()}</span>
							<span class="gp-n">{sec.count.to_string()}</span>
						</button>
						if let Some((label, form)) = add_ref(sec.kind) {
							<button class="gp-add tp-press tp-btn"
								aria-label={label.clone()} title={label}
								on:click={PagesAction::OpenForm(form)}><i:plus/></button>
						}
					</header>
					{|doc, parent| ref_card(doc, parent, sec)}
				</section>
			}
			if let Some(line) = empty_line {
				<div class="gp-none">{line}</div>
			}
		</div>
	);
}

fn add_ref(kind: &str) -> Option<(std::borrow::Cow<'static, str>, Form)> {
	match kind {
		"branches" => Some((tr!("git.pages.new_branch"), Form::CreateBranch { at: None })),
		"stashes" => Some((tr!("git.pages.stash_changes"), Form::Stash)),
		"tags" => {
			Some((tr!("git.pages.new_tag_at_head"), Form::CreateTag { at: String::from("HEAD") }))
		},
		"remotes" => Some((tr!("git.pages.add_remote"), Form::AddRemote)),
		_ => None,
	}
}

fn ref_card(doc: &mut Document, parent: NodeId, sec: &RefSection) -> NodeId {
	let card = ui!(retain doc, parent => <div class="gp-card"/>);
	let rows = if sec.folded {
		&[][..]
	} else {
		sec.rows.as_slice()
	};
	doc.reconcile_children(
		card,
		rows.iter().map(|row| (card, ref_row_key(row), row)),
		|doc, _, _, row| {
			let node = doc.create(match row {
				RefRow::Stash { .. } | RefRow::Worktree { .. } => Tag::Div,
				_ => Tag::Button,
			});
			patch_ref(doc, node, row);
			node
		},
		|doc, node, _, row| patch_ref(doc, node, row),
	);
	card
}

fn patch_ref(doc: &mut Document, node: NodeId, row: &RefRow) {
	match row {
		RefRow::Folder(prefix, n, folded) => {
			ui!(patch doc, node =>
				<button class="gp-row gp-dir tp-press" class:folded={*folded}
					aria-expanded={if *folded { "false" } else { "true" }}
					on:click={PagesAction::Fold(format!("dir:{prefix}"))}>
					<span class="gp-tw"><i:chev/></span>
					<span class="gp-ri"><i:folder/></span>
					<span class="gp-nm">{prefix}</span>
					<span class="gp-n">{n.to_string()}</span>
				</button>
			);
		},
		RefRow::Branch { name, target, current, upstream, ab, gone, nested } => {
			let track = match (upstream, gone) {
				(_, true) => tr!("git.pages.upstream_gone").into_owned(),
				(Some(u), false) => tr!("git.pages.tracks_u", u = stencil_i18n::Arg::display(u)),
				(None, false) => tr!("git.pages.local").into_owned(),
			};
			let mut counts = String::new();
			if ab.0 > 0 {
				let _ = write!(counts, "↑{}", ab.0);
			}
			if ab.1 > 0 {
				if !counts.is_empty() {
					counts.push(' ');
				}
				let _ = write!(counts, "↓{}", ab.1);
			}
			let (dir, leaf) = leaf_parts(name);
			let branch = BranchRef::local(name);
			ui!(patch doc, node =>
				<button class="gp-row gp-brow tp-press" class:cur={*current} class:nested={*nested}
					on:click={PagesAction::OpenBranch(branch.clone())}
					on:pointerdown={move |doc, ev| hold_branch(doc, ev, &branch)}>
					<span class="gp-ri">
						if *current { <i:check/> } else { <i:branch/> }
					</span>
					<span class="gp-two">
						<span class="gp-nm">
							if let Some(dir) = dir { <span class="dim">{dir}</span> }
							<span class="lf">{leaf}</span>
						</span>
						<span class="gp-sub">{format!("{} · {track}", short(target))}</span>
					</span>
					if !counts.is_empty() { <span class="gp-ab">{counts}</span> }
					<span class="gp-chev"><i:chev-r/></span>
				</button>
			);
		},
		RefRow::Stash { index, message, target, on } => {
			let index = *index;
			let stash = format!("stash@{{{index}}}");
			let sub = if on.is_empty() {
				stash
			} else {
				tr!("git.pages.stash_on_branch", stash = stash, branch = on)
			};
			let popped = target.clone();
			ui!(patch doc, node =>
				<div class="gp-row gp-stash tp-press" role="button" tabindex="0"
					on:click={PagesAction::Inspect(target.clone())}
					on:pointerdown={move |doc, ev| {
						if is_hold(ev) {
							ev.prevent();
							ev.stop();
							doc.emit(ev.current, PagesAction::HoldStash(index, Vec2::new(ev.x, ev.y)));
						}
					}}>
					<span class="gp-ri ok"><i:stash/></span>
					<span class="gp-two">
						<span class="gp-nm">{message}</span>
						<span class="gp-sub">{sub}</span>
					</span>
					<button class="gp-mini tp-press tp-btn" title={tr!("git.pages.apply_and_drop_this_stash")}
						on:click={move |doc, ev| {
							ev.stop();
							doc.emit(ev.current, PagesAction::PopStash { index, target: popped.clone() });
						}}>{tr!("git.pages.pop")}</button>
					<span class="gp-chev"><i:chev-r/></span>
				</div>
			);
		},
		RefRow::Tag { name, target, date, newest } => {
			let when = date.map(|d| format!(" · {}", fmt::short_date(d, fmt::now())));
			let latest = if *newest {
				tr!("git.pages.latest")
			} else {
				"".into()
			};
			let sub = format!("{}{latest}{}", short(target), when.unwrap_or_default());
			let tag = name.clone();
			ui!(patch doc, node =>
				<button class="gp-row gp-tag tp-press" on:click={PagesAction::Jump(target.clone())}
					on:pointerdown={move |doc, ev| {
						if is_hold(ev) {
							ev.prevent();
							ev.stop();
							doc.emit(ev.current, PagesAction::HoldTag(tag.clone(), Vec2::new(ev.x, ev.y)));
						}
					}}>
					<span class="gp-chip tg" class:new={*newest}><i:tag/>{name}</span>
					<span class="gp-sub">{sub}</span>
					<span class="gp-chev"><i:chev-r/></span>
				</button>
			);
		},
		RefRow::Remote { name, url, branches, folded } => {
			ui!(patch doc, node =>
				<button class="gp-row gp-remote tp-press" class:folded={*folded}
					aria-expanded={if *folded { "false" } else { "true" }}
					on:click={PagesAction::Fold(format!("open:{name}"))}>
					<span class="gp-chip rm"><i:globe/>{name}</span>
					<span class="gp-sub">{format!("{} · {}", short_url(url), tr!("git.pages.count_plural_one_branch_other_branches", count = *branches))}</span>
					<span class="gp-tw"><i:chev/></span>
				</button>
			);
		},
		RefRow::RemoteBranch { remote, name, target } => {
			let prefix = (!name.starts_with(&format!("{remote}/"))).then(|| format!("{remote}/"));
			let (dir, leaf) = leaf_parts(name);
			let branch = BranchRef { name: name.clone(), remote: Some(remote.clone()) };
			ui!(patch doc, node =>
				<button class="gp-row gp-brow nested tp-press"
					on:click={PagesAction::OpenBranch(branch.clone())}
					on:pointerdown={move |doc, ev| hold_branch(doc, ev, &branch)}>
					<span class="gp-ri"><i:globe/></span>
					<span class="gp-two">
						<span class="gp-nm">
							if let Some(prefix) = prefix { <span class="dim">{prefix}</span> }
							if let Some(dir) = dir { <span class="dim">{dir}</span> }
							<span class="lf">{leaf}</span>
						</span>
						<span class="gp-sub">{short(target)}</span>
					</span>
					<span class="gp-chev"><i:chev-r/></span>
				</button>
			);
		},
		RefRow::More { key, hidden } => {
			ui!(patch doc, node =>
				<button class="gp-row gp-mref tp-press" class:nested={key.starts_with("r:")}
					on:click={PagesAction::MoreRefs(key.clone())}>
					<span class="gp-nm">{super::refs::more_label(*hidden)}</span>
				</button>
			);
		},
		RefRow::Worktree { name, path, checkout } => {
			let icon = if *checkout {
				super::ref_label::CHECKOUT
			} else {
				Icon::Layers
			};
			ui!(patch doc, node =>
				<div class="gp-row gp-wt">
					<span class="gp-ri"><i:{icon} aria-hidden="true"/></span>
					<span class="gp-two">
						<span class="gp-nm">{name}</span>
						<span class="gp-sub">{path}</span>
					</span>
				</div>
			);
		},
	}
}

fn hold_branch(doc: &mut Document, ev: &mut Event, branch: &BranchRef) {
	if is_hold(ev) {
		ev.prevent();
		ev.stop();
		doc.emit(ev.current, PagesAction::HoldBranch(branch.clone(), Vec2::new(ev.x, ev.y)));
	}
}

/// Folds or unfolds `key` (a section, a branch folder, a remote).
fn fold(app: &mut Tern, id: u64, key: &str) {
	if let Some(s) = state_mut(app, id)
		&& !s.folded.remove(key)
	{
		s.folded.insert(key.to_owned());
	}
	sync_content(app, id);
}

/// Splits a ref `name` into its dim directory prefix (`"feature/"`) and strong
/// leaf.
fn leaf_parts(name: &str) -> (Option<String>, String) {
	match name.rsplit_once('/') {
		Some((dir, leaf)) => (Some(format!("{dir}/")), leaf.to_owned()),
		None => (None, name.to_owned()),
	}
}

/// Whether a pointer down is a long press (a touch's long press arrives as
/// a secondary press) or a right click.
fn is_hold(ev: &Event) -> bool {
	ev.button == PointerButton::Secondary
		|| (ev.button == PointerButton::Primary && ev.mods.secondary)
}

/// `github.com/owner/repo` for a remote URL.
fn short_url(url: &str) -> String {
	let s = url
		.trim_end_matches(".git")
		.trim_start_matches("https://")
		.trim_start_matches("http://")
		.trim_start_matches("ssh://")
		.trim_start_matches("git@");
	s.replacen(':', "/", 1)
}

// -------------------------------------------------------------- branch page

/// What the branch page shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PageModel {
	branch:   BranchRef,
	/// It is checked out.
	current:  bool,
	/// Its upstream, or None (local only).
	upstream: Option<String>,
	/// The checked-out branch's name.
	head:     String,
	/// Its tip.
	tip:      Option<Oid>,
	/// Commits only on it (graph order).
	here:     Vec<Commit>,
	/// Commits only on the checked-out branch.
	there:    Vec<Commit>,
	/// Where the two meet.
	base:     Option<Oid>,
	/// Its newest commit's time.
	last:     Option<i64>,
}

/// Most commits each side of the branch page lists.
const PAGE_ROWS: usize = 50;

/// Pushes branch `b`'s page in git block `id`.
pub fn open_branch(app: &mut Tern, id: u64, b: BranchRef) {
	if let Some(s) = state_mut(app, id) {
		s.branch = Some(b);
		s.tab = Tab::Refs;
	}
	if super::repo(app, id).is_some_and(|r| r.sel != Selection::None) {
		super::with_repo(app, id, |repo, _| repo.clear_selection());
	}
	app.render();
}

/// The rows reachable from `tip` among `commits` (by `index` of id).
fn reach(commits: &[Commit], index: &HashMap<&str, usize>, tip: &str) -> HashSet<usize> {
	let mut seen = HashSet::default();
	let mut todo: Vec<usize> = index.get(tip).copied().into_iter().collect();
	while let Some(i) = todo.pop() {
		if !seen.insert(i) {
			continue;
		}
		for p in &commits[i].parents {
			if let Some(&j) = index.get(p.as_str()) {
				todo.push(j);
			}
		}
	}
	seen
}

/// How a commit stands to the checked-out one ([`lineage`]): which of
/// merge, rebase and fast-forward onto it would move HEAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Lineage {
	/// It is in HEAD's history (HEAD itself included): merging it or
	/// rebasing onto it changes nothing.
	pub merged: bool,
	/// HEAD is in its history and short of it: a fast-forward reaches it.
	pub ahead:  bool,
}

impl Lineage {
	/// Unknown (a commit past the loaded history): every move is offered.
	pub const UNKNOWN: Self = Self { merged: false, ahead: true };
}

/// How commit `tip` stands to HEAD among `snap`'s loaded commits.
pub(super) fn lineage(snap: &Snapshot, tip: &str) -> Lineage {
	let Some(head) = snap.head.oid() else {
		return Lineage::UNKNOWN;
	};
	if head == tip {
		return Lineage { merged: true, ahead: false };
	}
	let index: HashMap<&str, usize> = snap
		.commits
		.iter()
		.enumerate()
		.map(|(i, c)| (c.id.as_str(), i))
		.collect();
	let (Some(&h), Some(&t)) = (index.get(head), index.get(tip)) else {
		return Lineage::UNKNOWN;
	};
	Lineage {
		merged: reach(&snap.commits, &index, head).contains(&t),
		ahead:  reach(&snap.commits, &index, tip).contains(&h),
	}
}

/// The branch page of git block `id`, while one shows.
fn page_model(app: &Tern, id: u64) -> Option<PageModel> {
	let b = state(app, id)?.branch.clone()?;
	let repo = super::repo(app, id)?;
	let snap = &repo.snap;
	let found = snap
		.branches
		.iter()
		.find(|x| x.name == b.name && x.remote == b.remote)?;
	let head = snap.head.branch().unwrap_or("HEAD").to_owned();
	let commits = &snap.commits;
	let index: HashMap<&str, usize> = commits
		.iter()
		.enumerate()
		.map(|(i, c)| (c.id.as_str(), i))
		.collect();
	let mine = reach(commits, &index, &found.target);
	let theirs = snap
		.head
		.oid()
		.map_or_default(|h| reach(commits, &index, h));
	let pick = |a: &HashSet<usize>, b: &HashSet<usize>| {
		let mut rows: Vec<usize> = a.difference(b).copied().collect();
		rows.sort_unstable();
		rows
			.into_iter()
			.take(PAGE_ROWS)
			.map(|i| commits[i].clone())
			.collect::<Vec<_>>()
	};
	let base = mine
		.intersection(&theirs)
		.min()
		.map(|&i| commits[i].id.clone());
	Some(PageModel {
		current: found.current,
		upstream: found.upstream.clone(),
		head,
		tip: Some(found.target.clone()),
		here: pick(&mine, &theirs),
		there: pick(&theirs, &mine),
		base,
		last: index.get(found.target.as_str()).map(|&i| commits[i].time),
		branch: b,
	})
}

/// Patches the branch page and the pill floating outside its scroll.
fn patch_page(doc: &mut Document, page: NodeId, pill: NodeId, images: &Images, m: &PageModel) {
	let full = m.branch.full();
	let now = fmt::now();
	let state_chip = match (&m.branch.remote, m.current, &m.upstream) {
		(Some(_), ..) => tr!("git.pages.remote").into_owned(),
		(None, true, _) => tr!("git.pages.checked_out").into_owned(),
		(None, false, Some(u)) => tr!("git.pages.tracks_u", u = stencil_i18n::Arg::display(&u)),
		(None, false, None) => tr!("git.pages.local_only").into_owned(),
	};
	let (title_dir, title_leaf) = leaf_parts(&full);
	let sections: Vec<(String, &[Commit])> = if m.current {
		Vec::new()
	} else {
		vec![
			(tr!("git.pages.only_on_full", full = stencil_i18n::Arg::display(&full)), &m.here),
			(tr!("git.pages.only_on_value", value = &m.head), &m.there),
		]
	};
	let tip_sub = m
		.tip
		.as_deref()
		.map_or_default(|t| tr!("git.pages.tip_value", value = short(t)));
	ui!(patch doc, page =>
		<div class="gp-page" role="region" aria-label={tr!("git.pages.branch")}>
			<div class="gp-pbody">
				<div class="gp-chips">
					<span class="gp-chip br"><i:branch/>{full.clone()}</span>
					<span class="gp-chip st">{state_chip}</span>
				</div>
				<h1 class="gp-title">
					if let Some(dir) = title_dir {
						<span class="dim">{dir}</span>
					}
					<span class="lf">{title_leaf}</span>
				</h1>
				<p class="gp-lead">
					if let Some(base) = &m.base {
						<span>{tr!("git.pages.branched_from")}</span>
						<button class="gp-shalink" on:click={PagesAction::PushCommit(base.clone())}>
							{short(base).to_owned()}
						</button>
					}
					if let Some(t) = m.last {
						<span>{tr!("git.pages.sep_last_commit_value", sep = if m.base.is_some() { " · " } else { "" }, value = fmt::short_date(t, now))}</span>
					}
				</p>
				<div>
					for (i, (title, commits)) in sections.into_iter().enumerate(), key = i {
						<section class="gp-psec">
							<h3 class="gp-ph">{title}<span class="gp-n">{commits.len().to_string()}</span></h3>
							<div class="gp-plist">
								if commits.is_empty() {
									<div class="gp-pnone">{tr!("git.pages.nothing")}</div>
								} else {
									for c in commits, key = c.id.clone() {
										<button class="gp-prow gp-crow tp-press" title={c.subject.clone()}
											on:click={PagesAction::PushCommit(c.id.clone())}>
											<span class="gp-av">
												<AuthorAvatar name={c.author.clone()} email={c.email.clone()}
													class="md" images={images.clone()}/>
											</span>
											<span class="gp-two">
												<code::Subject props={("gp-nm", c.subject.as_str())}/>
												<span class="gp-sub">{format!("{} · {} · {}", short(&c.id), c.author, fmt::short_date(c.time, now))}</span>
											</span>
											<span class="gp-chev"><i:chev-r/></span>
										</button>
									}
								}
							</div>
						</section>
					}
					<section class="gp-psec">
						<h3 class="gp-ph">{tr!("git.pages.shared_history")}</h3>
						<button class="gp-prow tp-press" on:click={PagesAction::ShowInHistory(m.tip.clone())}>
							<span class="gp-ri"><i:layers/></span>
							<span class="gp-two">
								<span class="gp-nm">{tr!("git.pages.show_in_history")}</span>
								<span class="gp-sub">{tip_sub}</span>
							</span>
							<span class="gp-chev"><i:chev-r/></span>
						</button>
					</section>
				</div>
			</div>
		</div>
	);
	// The pill: Checkout · Merge into <head> · ⋯.
	// The pill floats over the page from the graph's region, clear of its
	// scroll.
	let branch = m.branch.clone();
	ui!(patch doc, pill =>
		<div class="gp-pill gp-bpill gp-tools" role="toolbar"
			aria-label={tr!("git.pages.full_actions", full = stencil_i18n::Arg::display(&full))}>
			if !m.current {
				<button class="gp-b gp-prim tp-press tp-btn"
					on:click={PagesAction::Checkout(full.clone())}>
					<i:check/><span>{tr!("git.pages.checkout")}</span>
				</button>
				<button class="gp-b tp-press tp-btn"
					on:click={PagesAction::Merge(full.clone(), m.head.clone())}>
					<i:merge/><span>{tr!("git.pages.merge_into_value", value = &m.head)}</span>
				</button>
			}
			<button class="gp-b gp-dots tp-press tp-btn"
				aria-label={tr!("git.pages.more_for_full", full = stencil_i18n::Arg::display(&full))}
				title={tr!("git.pages.more")}
				on:click={move |doc: &mut Document, ev| {
					let rect = doc.rect_now(ev.current).raw();
					doc.emit(ev.current, PagesAction::HoldBranchMore(branch.clone(), rect));
				}}><i:more/></button>
		</div>
	);
}

/// Checks out `name` (a branch, or a remote branch: git makes the local
/// one), with a success haptic.
fn checkout(app: &mut Tern, id: u64, name: &str) {
	let name = name.to_owned();
	act(app, id, |app, o| super::run(app, o, Op::Checkout(name)));
	touch::haptic(app, Haptic::Success);
	app.render();
}

// -------------------------------------------------------------------- menus

/// One action of a phone menu.
pub struct Act {
	/// Its label (names its target: “Reset main here”).
	label:  String,
	/// Its icon.
	icon:   Icon,
	/// A dim note at its end (a SHA, a mode).
	note:   Option<String>,
	/// The destructive tone.
	bad:    bool,
	/// What it does.
	run:    Option<Run>,
	/// Choices it unfolds into in place (Reset's modes).
	unfold: Vec<Self>,
}

impl Act {
	/// An action labeled `label` doing `f`.
	pub fn new(label: impl Into<String>, icon: Icon, f: impl Fn(&mut Tern) + 'static) -> Self {
		Self {
			label: label.into(),
			icon,
			note: None,
			bad: false,
			run: Some(Rc::new(f)),
			unfold: Vec::new(),
		}
	}

	/// An action unfolding into `choices`.
	pub fn unfold(label: impl Into<String>, icon: Icon, choices: Vec<Self>) -> Self {
		Self { label: label.into(), icon, note: None, bad: false, run: None, unfold: choices }
	}

	/// A note at its end.
	#[must_use]
	pub fn note(mut self, note: impl Into<String>) -> Self {
		self.note = Some(note.into());
		self
	}

	/// The destructive tone.
	#[must_use]
	pub const fn bad(mut self) -> Self {
		self.bad = true;
		self
	}
}

/// Where a menu opens.
#[derive(Clone, Copy, Debug)]
pub enum Anchor {
	/// Under a peek card at the top of the screen.
	Peek,
	/// Above (or under, without room) the control at this rect, its trailing
	/// edges aligned as far as the menu stays on screen.
	Above(gfx::Rect),
	/// By a finger at this point.
	Point(Vec2),
}

/// Closes an open menu or confirm sheet; returns whether one was open.
pub fn close_layer(app: &mut Tern) -> bool {
	let open = app.ui.query_all(".gp-layer").unwrap_or_default();
	let any = !open.is_empty();
	for node in open {
		app.ui.remove(node);
	}
	any
}

/// A card a menu shows over its actions (a commit's peek), built into the
/// menu's stack.
pub type Card = Box<dyn FnOnce(&mut Tern, NodeId)>;

#[derive(Clone)]
enum LayerAction {
	Close,
}

/// Opens a phone menu of `groups` (hairline gaps between them) at
/// `anchor`, `card` (a peek) above it; a press outside closes it.
pub fn menu(app: &mut Tern, anchor: Anchor, card: Option<Card>, groups: Vec<Vec<Act>>) {
	close_layer(app);
	crate::view::menus::close(app);
	let body = app.ui.body();
	let root = app.ui.create(Tag::Div);
	app.ui.append(body, root);
	app.ui
		.attach_component_sheets(root, "tn-git-layer", super::PHONE_SKINS);
	let mut stack = NodeId::default();
	ui!(patch &mut app.ui, root =>
		<div class="gp-layer gp-mlayer">
			<div class="gp-dim" on:click={LayerAction::Close}/>
			<div ref={&mut stack} class="gp-stack"/>
		</div>
	);
	if let Some(card) = card {
		card(app, stack);
	}
	let menu_el = app.ui.create(Tag::Div);
	app.ui.append(stack, menu_el);
	ui!(patch &mut app.ui, menu_el => <div class="gp-menu" role="menu"/>);
	for group in groups {
		if group.is_empty() {
			continue;
		}
		let g = app.ui.create(Tag::Div);
		app.ui.append(menu_el, g);
		ui!(patch &mut app.ui, g => <div class="gp-mg" role="group"/>);
		for a in group {
			mount_act(app, g, a);
		}
	}
	place_menu(app, root, stack, anchor);
	if let Some(first) = app.ui.tab_stops(menu_el).first() {
		app.ui.focus(*first);
	}
	app.ui.on_action::<LayerAction>(root, |doc, _| {
		crate::view::defer(doc, move |app| {
			close_layer(app);
		});
		true
	});
	app.ui.on(root, EventKind::KeyDown, |doc, ev| {
		if ev.key == Some(stencil_ui::Key::Escape) {
			ev.prevent();
			crate::view::defer(doc, move |app| {
				close_layer(app);
			});
		}
	});
}

/// Mounts action `a` into menu group `g`.
fn mount_act(app: &mut Tern, g: NodeId, a: Act) {
	let ui = &mut app.ui;
	let el = ui.create(Tag::Button);
	ui.append(g, el);
	let has_unfold = !a.unfold.is_empty();
	let expanded = has_unfold.then_some("false");
	ui!(patch ui, el =>
		<button class="gp-mi tp-press" class:bad={a.bad} role="menuitem" aria-expanded={expanded}>
			<i:{a.icon} aria-hidden="true"/>
			<span class="lb">{a.label}</span>
			if let Some(note) = a.note {
				<span class="nt">{note}</span>
			}
			if has_unfold {
				<span class="gp-tw"><i:chev-r/></span>
			}
		</button>
	);
	if has_unfold {
		let sub = ui.create(Tag::Div);
		ui.append(g, sub);
		let mut inner = NodeId::default();
		ui!(patch ui, sub => <div class="gp-unfold"><div ref={&mut inner} class="gp-ui"/></div>);
		for choice in a.unfold {
			mount_act(app, inner, choice);
		}
		app.ui.on(el, EventKind::Click, move |doc, _| {
			let open = !doc.has_class(sub, "open");
			doc.toggle_class(sub, "open", open);
			doc.toggle_class(el, "open", open);
			doc.set_attr(el, "aria-expanded", if open { "true" } else { "false" });
			crate::view::defer(doc, move |app| {
				touch::haptic(app, Haptic::Selection);
			});
		});
		return;
	}
	if let Some(f) = a.run {
		app.ui.on(el, EventKind::Click, move |doc, _| {
			let f = Rc::clone(&f);
			crate::view::defer(doc, move |app| {
				close_layer(app);
				f(app);
			});
		});
	}
}

/// Positions a menu's stack for `anchor`: anchored by the edge nearest the
/// control or finger, so it needs no measuring before its first layout.
fn place_menu(app: &mut Tern, layer: NodeId, stack: NodeId, anchor: Anchor) {
	use stencil_ui::css::Property as P;
	let (vw, vh) = (app.ui.viewport.w, app.ui.viewport.h);
	let edge = 12.0;
	let width = (vw - 2.0 * edge).min(300.0);
	let style = |app: &mut Tern, side: P, v: f32| {
		app.ui.style(stack).set(side, v);
	};
	match anchor {
		Anchor::Peek => {
			app.ui.add_class(layer, "peeking");
		},
		Anchor::Above(r) => {
			style(app, P::Right, (vw - (r.x + r.w)).clamp(edge, (vw - width - edge).max(edge)));
			if r.y > vh / 2.0 {
				style(app, P::Bottom, vh - r.y + 8.0);
			} else {
				style(app, P::Top, r.y + r.h + 8.0);
			}
		},
		Anchor::Point(p) => {
			style(app, P::Left, (p.x - width / 2.0).clamp(edge, (vw - width - edge).max(edge)));
			if p.y > vh / 2.0 {
				style(app, P::Bottom, vh - p.y + 12.0);
			} else {
				style(app, P::Top, p.y + 12.0);
			}
		},
	}
}

/// The actions on branch `b` of git block `id` (its long press, its
/// page's ⋯): check out, merge, rebase, fast-forward; make, rename, copy;
/// delete.
pub fn branch_actions(app: &Tern, id: u64, b: &BranchRef) -> Vec<Vec<Act>> {
	let Some(origin) = Origin::block(app, id) else {
		return Vec::new();
	};
	branch_actions_for(app, &origin, b, Some(id))
}

/// [`branch_actions`] for `origin`'s repository from any surface (the
/// Files pane's Branches page): `block` is the git block whose branch page
/// a delete closes, if any.
pub fn branch_actions_for(
	app: &Tern,
	origin: &Origin,
	b: &BranchRef,
	block: Option<u64>,
) -> Vec<Vec<Act>> {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return Vec::new();
	};
	let snap = &repo.snap;
	let head = snap.head.branch().unwrap_or("HEAD").to_owned();
	let full = b.full();
	let found = snap
		.branches
		.iter()
		.find(|x| x.name == b.name && x.remote == b.remote);
	let current = found.is_some_and(|x| x.current) && b.remote.is_none();
	let tip = found.map(|x| x.target.clone());
	let run = |op: Op| {
		let o = origin.clone();
		move |app: &mut Tern| {
			super::run(app, &o, op.clone());
			touch::haptic(app, Haptic::Success);
			app.render();
		}
	};
	// Merge, rebase and fast-forward show only where they would move HEAD.
	let stand = tip
		.as_deref()
		.map_or(Lineage::UNKNOWN, |t| lineage(snap, t));
	let mut first = Vec::new();
	if !current {
		first.push(Act::new(tr!("git.pages.checkout"), Icon::Check, run(Op::Checkout(full.clone()))));
		if !stand.merged {
			first.push(Act::new(
				tr!("git.pages.merge_into_head", head = stencil_i18n::Arg::display(&head)),
				Icon::Merge,
				merge(origin, &full, &head),
			));
			first.push(Act::new(
				tr!("git.pages.rebase_head_onto_it", head = stencil_i18n::Arg::display(&head)),
				Icon::Rebase,
				run(Op::Rebase(full.clone())),
			));
		}
		if stand.ahead {
			first.push(Act::new(
				tr!("git.pages.fast_forward_head_to_it", head = stencil_i18n::Arg::display(&head)),
				Icon::Push,
				run(Op::FastForward(full.clone())),
			));
		}
	}
	let mut second = Vec::new();
	{
		let (o, at) = (origin.clone(), tip);
		second.push(Act::new(tr!("git.pages.create_branch_here"), Icon::Branch, move |app| {
			super::dialog::open(app, &o, Form::CreateBranch { at: at.clone() });
		}));
	}
	if b.remote.is_none() {
		let (o, n) = (origin.clone(), b.name.clone());
		second.push(Act::new(tr!("git.pages.rename"), Icon::Pen, move |app| {
			super::dialog::open(app, &o, Form::RenameBranch { name: n.clone() });
		}));
	}
	{
		let f = full;
		second
			.push(Act::new(tr!("git.pages.copy_name"), Icon::Copy, move |app| menus::copy(app, &f)));
	}
	let mut third = Vec::new();
	if b.remote.is_none() && !current {
		let (o, n) = (origin.clone(), b.name.clone());
		third.push(
			Act::new(tr!("git.pages.delete"), Icon::Trash, move |app| {
				let op = Op::DeleteBranches(vec![n.clone()]);
				super::run_undoable(
					app,
					&o,
					op,
					tr!("git.pages.deleted_n", n = stencil_i18n::Arg::display(&n)),
				);
				if let Some(id) = block
					&& let Some(s) = state_mut(app, id)
					&& s
						.branch
						.as_ref()
						.is_some_and(|b| b.remote.is_none() && b.name == n)
				{
					s.branch = None;
				}
				touch::haptic(app, Haptic::Success);
				app.render();
			})
			.bad(),
		);
	} else if let Some(r) = &b.remote {
		let (o, r, n) = (origin.clone(), r.clone(), b.name.clone());
		third.push(
			Act::new(
				tr!("git.pages.delete_on_r", r = stencil_i18n::Arg::display(&r)),
				Icon::Trash,
				move |app| {
					let op = Op::DeleteRemoteBranch { remote: r.clone(), name: n.clone() };
					confirm(app, Confirm {
						title:  tr!(
							"git.pages.delete_r_n",
							r = stencil_i18n::Arg::display(&r),
							n = stencil_i18n::Arg::display(&n)
						),
						body:   tr!(
							"git.pages.runs_git_push_r_delete_n",
							r = stencil_i18n::Arg::display(&r),
							n = stencil_i18n::Arg::display(&n)
						),
						lines:  Vec::new(),
						action: tr!(
							"git.pages.delete_r_n_2",
							r = stencil_i18n::Arg::display(&r),
							n = stencil_i18n::Arg::display(&n)
						),
						op:     (o.clone(), op),
						safer:  None,
					});
				},
			)
			.bad(),
		);
	}
	vec![first, second, third]
}

/// Merges `rev` into `head` in `origin`'s repository, offering Undo once it
/// lands.
fn merge(origin: &Origin, rev: &str, head: &str) -> impl Fn(&mut Tern) + 'static {
	let (o, rev, text) = (
		origin.clone(),
		rev.to_owned(),
		tr!(
			"git.pages.merged_rev_into_head",
			rev = stencil_i18n::Arg::display(&rev),
			head = stencil_i18n::Arg::display(&head)
		),
	);
	move |app: &mut Tern| {
		super::run_undoable(app, &o, Op::Merge(rev.clone()), text.clone());
		touch::haptic(app, Haptic::Success);
		app.render();
	}
}

/// The actions on tag `name`.
fn tag_actions(app: &Tern, id: u64, name: &str) -> Vec<Vec<Act>> {
	let Some(origin) = Origin::block(app, id) else {
		return Vec::new();
	};
	let Some(repo) = super::repo(app, id) else {
		return Vec::new();
	};
	let snap = &repo.snap;
	let remotes: Vec<String> = snap.remotes.iter().map(|r| r.name.clone()).collect();
	let target = snap
		.tags
		.iter()
		.find(|t| t.name == name)
		.map(|t| t.target.as_str());
	let run = |op: Op| {
		let o = origin.clone();
		move |app: &mut Tern| {
			super::run(app, &o, op.clone());
			touch::haptic(app, Haptic::Success);
			app.render();
		}
	};
	let n = name.to_owned();
	let head = snap.head.branch().unwrap_or("HEAD").to_owned();
	let mut first = Vec::new();
	// Checkout hides where HEAD is detached at the tag, Merge where HEAD
	// already holds it.
	let detached_here = matches!(&snap.head, Head::Detached { oid } if Some(oid.as_str()) == target);
	if !detached_here {
		first.push(Act::new(
			tr!("git.pages.checkout"),
			Icon::Tag,
			run(Op::CheckoutDetached(n.clone())),
		));
	}
	if !target.is_some_and(|t| lineage(snap, t).merged) {
		first.push(Act::new(
			tr!("git.pages.merge_into_current_branch"),
			Icon::Merge,
			merge(&origin, &n, &head),
		));
	}
	// One remote: Push to it; several: Push to, unfolding into them.
	let mut pushes: Vec<Act> = remotes
		.into_iter()
		.map(|r| {
			let label = if snap.remotes.len() > 1 {
				r.clone()
			} else {
				tr!("git.pages.push_to_r", r = stencil_i18n::Arg::display(&r))
			};
			Act::new(label, Icon::Push, run(Op::PushTag { remote: r, name: n.clone() }))
		})
		.collect();
	if pushes.len() > 1 {
		first.push(Act::unfold(tr!("git.pages.push_to"), Icon::Push, pushes));
	} else {
		first.append(&mut pushes);
	}
	let copy = n.clone();
	vec![
		first,
		vec![Act::new(tr!("git.pages.copy_name"), Icon::Copy, move |app| menus::copy(app, &copy))],
		vec![Act::new(tr!("git.pages.delete"), Icon::Trash, run(Op::DeleteTag(n))).bad()],
	]
}

/// Opens the phone action menu for stash `index` at `point` (used by both the
/// Refs list and inline stash rows in the graph).
pub(super) fn hold_stash(app: &mut Tern, id: u64, index: usize, point: Vec2) {
	let groups = stash_actions(app, id, index);
	touch::haptic(app, Haptic::Medium);
	menu(app, Anchor::Point(point), None, groups);
}

/// The commit of stash `index`.
fn stash_target(app: &Tern, id: u64, index: usize) -> Option<Oid> {
	let stashes = &super::repo(app, id)?.snap.stashes;
	stashes
		.iter()
		.find(|s| s.index == index)
		.map(|s| s.target.clone())
}

/// The actions on stash `index`.
fn stash_actions(app: &Tern, id: u64, index: usize) -> Vec<Vec<Act>> {
	let (Some(origin), Some(target)) = (Origin::block(app, id), stash_target(app, id, index)) else {
		return Vec::new();
	};
	let run = |verb: StashVerb| {
		let op = Op::StashEntry { verb, index, target: target.clone() };
		let o = origin.clone();
		move |app: &mut Tern| {
			super::run(app, &o, op.clone());
			touch::haptic(app, Haptic::Success);
			app.render();
		}
	};
	vec![
		vec![
			Act::new(tr!("git.pages.apply"), Icon::Download, run(StashVerb::Apply)),
			Act::new(tr!("git.pages.pop"), Icon::Rewind, run(StashVerb::Pop)),
		],
		vec![
			Act::new(tr!("git.pages.drop"), Icon::Trash, move |app| {
				// Its index moves when another stash comes or goes.
				let index = super::repo(app, id)
					.and_then(|r| r.snap.stashes.iter().find(|s| s.target == target))
					.map(|s| s.index);
				if let Some(index) = index {
					drop_stash(app, id, index);
				}
			})
			.bad(),
		],
	]
}

/// The commit actions of commit `commit` in git block `id`, grouped: make
/// refs, rewrite, copy and share.
pub fn commit_actions(app: &Tern, id: u64, commit: &str) -> Vec<Vec<Act>> {
	let (Some(origin), Some(repo)) = (Origin::block(app, id), super::repo(app, id)) else {
		return Vec::new();
	};
	let is_head = repo.snap.head.oid() == Some(commit);
	let branch = repo.snap.head.branch().unwrap_or("HEAD").to_owned();
	let c = commit.to_owned();
	let run = |op: Op| {
		let o = origin.clone();
		move |app: &mut Tern| {
			super::run(app, &o, op.clone());
			touch::haptic(app, Haptic::Success);
			app.render();
		}
	};
	let open = |form: Form| {
		let o = origin.clone();
		move |app: &mut Tern| super::dialog::open(app, &o, form.clone())
	};
	let mut make = Vec::new();
	// The checked-out commit has no Checkout.
	if !is_head {
		make.push(Act::new(
			tr!("git.pages.checkout"),
			Icon::Commit,
			run(Op::CheckoutDetached(c.clone())),
		));
	}
	make.extend([
		Act::new(
			tr!("git.pages.create_branch_here"),
			Icon::Branch,
			open(Form::CreateBranch { at: Some(c.clone()) }),
		),
		Act::new(
			tr!("git.pages.create_tag_here"),
			Icon::Tag,
			open(Form::CreateTag { at: c.clone() }),
		),
	]);
	let mut rewrite = Vec::new();
	if is_head {
		let o = origin.clone();
		rewrite.push(Act::new(tr!("git.pages.edit_message"), Icon::Pen, move |app| {
			super::dialog::edit_message(app, &o);
		}));
	}
	// HEAD itself is already on its branch: no cherry-pick, no soft reset.
	if !is_head {
		rewrite.push(Act::new(
			tr!("git.pages.cherry_pick"),
			Icon::Cherry,
			run(Op::CherryPick(c.clone())),
		));
	}
	rewrite.push(Act::new(tr!("git.pages.revert"), Icon::Revert, run(Op::Revert(c.clone()))));
	let hard = c.clone();
	let mut modes = Vec::new();
	if !is_head {
		modes.push(
			Act::new(
				tr!("git.pages.keep_all_changes"),
				Icon::Check,
				run(Op::Reset { to: c.clone(), mode: ResetMode::Soft }),
			)
			.note("soft"),
		);
	}
	modes.extend([
		Act::new(
			tr!("git.pages.keep_working_copy"),
			Icon::File,
			run(Op::Reset { to: c.clone(), mode: ResetMode::Mixed }),
		)
		.note("mixed"),
		Act::new(tr!("git.pages.discard_all_changes"), Icon::Trash, move |app| {
			reset_hard(app, id, &hard);
		})
		.note("hard")
		.bad(),
	]);
	rewrite.push(Act::unfold(
		tr!("git.pages.reset_branch_here", branch = stencil_i18n::Arg::display(&branch)),
		Icon::Rewind,
		modes,
	));
	let share = vec![
		{
			let c = c.clone();
			Act::new(tr!("git.pages.select_range_from_here"), Icon::Check, move |app| {
				start_range(app, id, Some(c.clone()));
			})
		},
		{
			let c = c.clone();
			Act::new(tr!("git.pages.copy_sha"), Icon::Hash, move |app| {
				menus::copy(app, &c);
				touch::haptic(app, Haptic::Success);
			})
			.note(short(commit).to_owned())
		},
		Act::new(
			tr!("git.pages.save_as_patch"),
			Icon::Download,
			open(Form::SavePatch { id: c.clone() }),
		),
		{
			let o = origin.clone();
			Act::new(tr!("git.pages.explain_with_ai"), Icon::Sparkle, move |app| {
				app.session
					.repos
					.with(&o.root, |repo, _| repo.select_commit(&c, false, false));
				app.session.repos.ask_ai_commit(&o.root);
				app.render();
			})
		},
	];
	vec![make, rewrite, share]
}

// ----------------------------------------------------------------- confirms

/// A line of a confirm's scope: a file and what happens to it.
#[derive(Clone, Debug)]
pub struct ScopeLine {
	/// Status letter (`M`, `A`, `D`, `?`).
	pub letter: &'static str,
	/// Its path.
	pub path:   String,
	/// Lines added and removed.
	pub stat:   Option<(u32, u32)>,
	/// Its state, dim after it (`staged`, `untracked`).
	pub note:   Option<std::borrow::Cow<'static, str>>,
}

/// What a destructive confirm asks.
pub struct Confirm {
	/// The question, naming the target.
	pub title:  String,
	/// The consequence, in a sentence or two.
	pub body:   String,
	/// The exact scope.
	pub lines:  Vec<ScopeLine>,
	/// The red action, named in full.
	pub action: String,
	/// What it runs.
	pub op:     (Origin, Op),
	/// The safer neighbor: its label and what it runs.
	pub safer:  Option<(String, Op)>,
}

/// Opens a destructive confirm as a bottom action sheet: the question, its
/// consequence and scope, the red action, the safer choice under it and
/// Cancel apart (a warning haptic as it rises).
pub fn confirm(app: &mut Tern, c: Confirm) {
	close_layer(app);
	crate::view::menus::close(app);
	let body = app.ui.body();
	let Confirm { title, body: text, lines, action, op, safer } = c;
	let root = app.ui.create(Tag::Div);
	app.ui.append(body, root);
	app.ui
		.attach_component_sheets(root, "tn-git-layer", super::PHONE_SKINS);
	let mut go = NodeId::default();
	let mut alt = NodeId::default();
	let mut cancel = NodeId::default();
	let safer_label = safer.as_ref().map(|(label, _)| label.clone());
	ui!(patch &mut app.ui, root =>
		<div class="gp-layer gp-confirm" role="alertdialog" aria-label={title.clone()}>
			<div class="gp-dim" on:click={LayerAction::Close}/>
			<div class="gp-sheet">
				<div class="gp-cgroup">
					<div class="gp-cq">
						<h2 class="gp-ct">{title}</h2>
						<p class="gp-cb">{text}</p>
						if !lines.is_empty() {
							<div class="gp-scope">
								for (i, l) in lines.into_iter().enumerate(), key = i {
									<div class={format!("gp-sl {}", l.letter)}>
										<span class="gp-st">{l.letter}</span>
										<span class="p">{l.path}</span>
										if let Some((a, d)) = l.stat {
											if a > 0 {
												<span class="add">{format!("+{a}")}</span>
											}
											if d > 0 {
												<span class="del">{format!("−{d}")}</span>
											}
										}
										if let Some(note) = l.note {
											<span class="nt">{note}</span>
										}
									</div>
								}
							</div>
						}
					</div>
					<button ref={&mut go} class="gp-ca bad tp-press">{action}</button>
					if let Some(label) = safer_label {
						<div>
							<button ref={&mut alt} class="gp-ca tp-press">{label}</button>
						</div>
					}
				</div>
				<button ref={&mut cancel} class="gp-ca gp-cancelb tp-press"
					on:click={LayerAction::Close}>{tr!("git.pages.cancel")}</button>
			</div>
		</div>
	);
	let (o, run) = op.clone();
	app.ui.on(go, EventKind::Click, move |doc, _| {
		let o = o.clone();
		let run = run.clone();
		crate::view::defer(doc, move |app| {
			close_layer(app);
			super::run(app, &o, run);
			touch::haptic(app, Haptic::Success);
			app.render();
		});
	});
	if let Some((_, run)) = safer {
		let o = op.0;
		app.ui.on(alt, EventKind::Click, move |doc, _| {
			let o = o.clone();
			let run = run.clone();
			crate::view::defer(doc, move |app| {
				close_layer(app);
				super::run(app, &o, run);
				touch::haptic(app, Haptic::Success);
				app.render();
			});
		});
	}
	app.ui.focus(cancel);
	app.ui.on_action::<LayerAction>(root, |doc, _| {
		crate::view::defer(doc, move |app| {
			close_layer(app);
		});
		true
	});
	app.ui.on(root, EventKind::KeyDown, |doc, ev| {
		if ev.key == Some(stencil_ui::Key::Escape) {
			ev.prevent();
			crate::view::defer(doc, move |app| {
				close_layer(app);
			});
		}
	});
	touch::haptic(app, Haptic::Warning);
}

/// The working tree's changes a hard reset deletes, as scope lines.
fn working_lines(repo: &stencil_git::repo::RepoSession) -> Vec<ScopeLine> {
	repo
		.snap
		.working
		.files
		.iter()
		.map(|f| {
			let change = f.unstaged.or(f.staged);
			let untracked = f.staged.is_none()
				&& f
					.unstaged
					.is_some_and(|c| c == stencil_git::model::Change::Added);
			let stat = match (f.staged_stat, f.unstaged_stat) {
				(Some(a), Some(b)) => Some((a.0 + b.0, a.1 + b.1)),
				(a, b) => a.or(b),
			};
			ScopeLine {
				letter: change.map_or("M", |c| c.marker()),
				path: f.path.clone(),
				stat,
				note: if untracked {
					Some(tr!("git.pages.untracked"))
				} else if f.staged.is_some() && f.unstaged.is_none() {
					Some(tr!("git.pages.staged"))
				} else {
					None
				},
			}
		})
		.collect()
}

/// Confirms a hard reset of the checked-out branch to `to`, listing what it
/// deletes, with Reset, keep my changes beside it.
pub fn reset_hard(app: &mut Tern, id: u64, to: &str) {
	let (Some(origin), Some(repo)) = (Origin::block(app, id), super::repo(app, id)) else {
		return;
	};
	let branch = repo.snap.head.branch().unwrap_or("HEAD").to_owned();
	let lines = working_lines(repo);
	let index = |c: &str| repo.snap.commits.iter().position(|x| x.id == c);
	let back = match (repo.snap.head.oid().and_then(index), index(to)) {
		(Some(h), Some(t)) if t > h => Some(t - h),
		_ => None,
	};
	let moves = back.map_or_else(
		|| {
			tr!(
				"git.pages.branch_moves_to_value",
				branch = stencil_i18n::Arg::display(&branch),
				value = short(to)
			)
		},
		|n| {
			tr!(
				"git.pages.branch_moves_back_count_undo_can",
				branch = stencil_i18n::Arg::display(&branch),
				count = n
			)
		},
	);
	let (title, body, action) = if lines.is_empty() {
		(
			tr!(
				"git.pages.reset_branch_to_value",
				branch = stencil_i18n::Arg::display(&branch),
				value = short(to)
			),
			moves,
			tr!(
				"git.pages.reset_branch_to_value_2",
				branch = stencil_i18n::Arg::display(&branch),
				value = short(to)
			),
		)
	} else {
		(
			tr!(
				"git.pages.reset_branch_to_value_and_discard",
				branch = stencil_i18n::Arg::display(&branch),
				value = short(to)
			),
			tr!("git.pages.moves_these_uncommitted_changes_are_deleted", moves = &moves),
			tr!("git.pages.discard_count_and_reset", count = lines.len()),
		)
	};
	confirm(app, Confirm {
		title,
		body,
		lines,
		action,
		op: (origin, Op::Reset { to: to.to_owned(), mode: ResetMode::Hard }),
		safer: Some((tr!("git.pages.reset_keep_my_changes").into_owned(), Op::Reset {
			to:   to.to_owned(),
			mode: ResetMode::Mixed,
		})),
	});
}

/// Confirms dropping stash `index`, naming its message and files, with Pop
/// as the safer choice.
pub fn drop_stash(app: &mut Tern, id: u64, index: usize) {
	let (Some(origin), Some(repo)) = (Origin::block(app, id), super::repo(app, id)) else {
		return;
	};
	let Some(stash) = repo.snap.stashes.iter().find(|s| s.index == index) else {
		return;
	};
	let target = stash.target.clone();
	let entry = move |verb| Op::StashEntry { verb, index, target: target.clone() };
	let (on, message) = split_stash(&stash.message);
	let lines = repo
		.detail
		.as_ref()
		.filter(|d| d.id == stash.target)
		.map_or_default(|d| {
			d.files
				.iter()
				.map(|f| ScopeLine {
					letter: f.change.marker(),
					path:   f.path.clone(),
					stat:   Some((f.adds, f.dels)),
					note:   None,
				})
				.collect()
		});
	let on = if on.is_empty() {
		String::new()
	} else {
		tr!("git.pages.stashed_on_on", on = stencil_i18n::Arg::display(&on))
	};
	confirm(app, Confirm {
		title: tr!("git.pages.drop_stash_2", stash = format!("stash@{{{index}}}")),
		body: tr!(
			"git.pages.message_on_dropping_deletes_it_for",
			message = stencil_i18n::Arg::display(&message),
			on = stencil_i18n::Arg::display(&on)
		),
		lines,
		action: tr!("git.pages.drop_stash", stash = format!("stash@{{{index}}}")),
		op: (origin, entry(StashVerb::Drop)),
		safer: Some((tr!("git.pages.apply_then_drop_pop").into_owned(), entry(StashVerb::Pop))),
	});
}

/// What a sheet row does when tapped.
type Run = Rc<dyn Fn(&mut Tern)>;

// ------------------------------------------------------------------- sheets

/// The branch switcher (the bar's branch, a sheet at Medium).
///
/// One field finds or creates a branch (a name with no match offers “Create …
/// from main”); a tap selects a row (a selection tick), and the white primary
/// names what it will do (“Checkout lanes”). New branch in its foot opens
/// the form. Done or a swipe down closes it.
pub fn branch_switcher(app: &mut Tern, origin: &Origin) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let head = repo.snap.head.branch().unwrap_or("HEAD").to_owned();
	let ab = repo
		.snap
		.branches
		.iter()
		.find(|b| b.current)
		.map_or_default(|b| (b.ahead, b.behind));
	let mut sub = tr!(
		"git.pages.value_on_head",
		value = &repo.snap.name,
		head = stencil_i18n::Arg::display(&head)
	);
	if ab.0 > 0 {
		let _ = write!(sub, " ↑{}", ab.0);
	}
	let origin = origin.clone();
	phone_sheet::open(
		app,
		Spec::new(tr!("git.pages.branches"))
			.skins(super::PHONE_SKINS)
			.sub(sub)
			.at(Detent::Medium)
			.class("gp-bsheet"),
		move |app, parts| {
			let bs = app.ui.create(Tag::Div);
			app.ui.append(parts.page, bs);
			let mut list = NodeId::default();
			ui!(patch &mut app.ui, bs =>
				<div class="gp-bs">
					<label class="gp-filter">
						<i:search/>
						<input placeholder={tr!("git.pages.find_or_create_a_branch")}
							autocomplete="off" spellcheck="false"
							aria-label={tr!("git.pages.find_or_create_a_branch")}
							on:input={move |doc: &mut Document, ev| {
								let q = doc.input_value(ev.target).to_owned();
								doc.emit(ev.current, SwitcherAction::Filter(q));
							}}/>
					</label>
					<div ref={&mut list} class="gp-bslist" role="listbox"
						aria-label={tr!("git.pages.branches")}/>
				</div>
			);
			let foot = parts.foot;
			let quiet = app.ui.create(Tag::Button);
			app.ui.append(foot, quiet);
			ui!(patch &mut app.ui, quiet =>
				<button class="gp-bsnew tp-press tp-btn"><i:plus/>{tr!("git.pages.new_branch")}</button>
			);
			let switcher: Rc<std::cell::RefCell<SwitcherState>> = Rc::default();
			{
				let o = origin.clone();
				app.ui.on(quiet, EventKind::Click, move |doc, _| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::CreateBranch { at: None });
					});
				});
			}
			let (o, st) = (origin.clone(), Rc::clone(&switcher));
			let go = phone_sheet::primary(&mut app.ui, foot, &tr!("git.pages.checkout"), move |doc| {
				let Some(name) = st.borrow().picked.clone() else {
					return;
				};
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					super::run(app, &o, Op::Checkout(name));
					touch::haptic(app, Haptic::Success);
					app.render();
				});
			});
			fill_switcher(app, &origin, list, go, &switcher);
			let (o, st) = (origin, switcher);
			app.ui.on_action::<SwitcherAction>(bs, move |doc, act| {
				let act = act.clone();
				let o = o.clone();
				let st = Rc::clone(&st);
				crate::view::defer(doc, move |app| match act {
					SwitcherAction::Filter(q) => {
						st.borrow_mut().query = q;
						fill_switcher(app, &o, list, go, &st);
					},
					SwitcherAction::Pick(name) => {
						st.borrow_mut().picked = Some(name);
						fill_switcher(app, &o, list, go, &st);
						touch::haptic(app, Haptic::Selection);
					},
					SwitcherAction::Create(name) => {
						phone_sheet::close(app);
						super::run(app, &o, Op::CreateBranch { name: name.clone(), at: None });
						super::run(app, &o, Op::Checkout(name));
						touch::haptic(app, Haptic::Success);
						app.render();
					},
				});
				true
			});
		},
	);
}

#[derive(Default)]
struct SwitcherState {
	query:  String,
	picked: Option<String>,
}

#[derive(Clone)]
enum SwitcherAction {
	Filter(String),
	Pick(String),
	Create(String),
}

enum SwitcherEntry {
	Create { name: String, head: String },
	Header { title: String, count: usize },
	Row { full: String, local: bool, current: bool, note: String },
}

impl SwitcherEntry {
	fn key(&self) -> String {
		match self {
			Self::Create { .. } => String::from("!create"),
			Self::Header { title, .. } => format!("h:{title}"),
			Self::Row { full, .. } => format!("r:{full}"),
		}
	}
}

/// A switcher group: its title and its rows (label, branch, current, note).
type BranchGroup = (String, Vec<(String, String, bool, String)>);

/// Fills the branch switcher's `list` for its current query: local branches,
/// then each remote's; a name nothing matches offers to create it.
fn fill_switcher(
	app: &mut Tern,
	origin: &Origin,
	list: NodeId,
	go: NodeId,
	state: &Rc<std::cell::RefCell<SwitcherState>>,
) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let st = state.borrow();
	let q = st.query.as_str();
	let ql = q.trim().to_lowercase();
	let hit = |n: &str| ql.is_empty() || n.to_lowercase().contains(&ql);
	let head = repo.snap.head.branch().unwrap_or("HEAD").to_owned();
	let mut groups: Vec<BranchGroup> = Vec::new();
	let local: Vec<_> = repo
		.snap
		.branches
		.iter()
		.filter(|b| b.remote.is_none() && hit(&b.name))
		.map(|b| {
			let note = match (b.ahead, b.behind, &b.upstream) {
				(0, 0, Some(_)) => tr!("git.pages.synced").into_owned(),
				(a, d, Some(_)) => format!("↑{a} ↓{d}"),
				(_, _, None) => tr!("git.pages.local").into_owned(),
			};
			(b.name.clone(), b.name.clone(), b.current, note)
		})
		.collect();
	groups.push((tr!("git.pages.local_2").into_owned(), local));
	for r in &repo.snap.remotes {
		let rows: Vec<_> = repo
			.snap
			.branches
			.iter()
			.filter(|b| b.remote.as_deref() == Some(r.name.as_str()) && b.name != "HEAD")
			.map(|b| {
				let full = if b.name.starts_with(&format!("{}/", r.name)) {
					b.name.clone()
				} else {
					format!("{}/{}", r.name, b.name)
				};
				(full, String::new(), false, String::new())
			})
			.filter(|row| hit(&row.0))
			.collect();
		groups.push((r.name.clone(), rows));
	}
	let exact = repo.snap.branches.iter().any(|b| b.name == q.trim());
	let create = q.trim().replace(' ', "-");
	let mut entries = Vec::new();
	if !create.is_empty() && !exact && super::dialog::ref_name_error(&create).is_none() {
		entries.push(SwitcherEntry::Create { name: create, head });
	}
	for (title, rows) in groups {
		if rows.is_empty() {
			continue;
		}
		entries.push(SwitcherEntry::Header { title, count: rows.len() });
		for (full, leaf, current, note) in rows {
			entries.push(SwitcherEntry::Row { full, local: !leaf.is_empty(), current, note });
		}
	}
	let picked = st.picked.clone();
	drop(st);
	let render = |doc: &mut Document, node: NodeId, entry: &SwitcherEntry| match entry {
		SwitcherEntry::Create { name, head } => {
			ui!(patch doc, node =>
				<button class="gp-bsrow gp-bscreate tp-press"
					on:click={SwitcherAction::Create(name.clone())}>
					<i:plus/>
					<span class="gp-nm">{tr!("git.pages.create_create_from_head", create = stencil_i18n::Arg::display(name), head = stencil_i18n::Arg::display(head))}</span>
				</button>
			);
		},
		SwitcherEntry::Header { title, count } => {
			ui!(patch doc, node =>
				<h3 class="gp-bsh">{title}<span class="gp-n">{*count}</span></h3>
			);
		},
		SwitcherEntry::Row { full, local, current, note } => {
			let (dir, leaf) = leaf_parts(full);
			let current = *current;
			let sel = !current && picked.as_deref() == Some(full.as_str());
			let full = full.clone();
			ui!(patch doc, node =>
				<button class="gp-bsrow tp-press" class:cur={current} class:sel={sel}
					role="option" aria-selected={if sel { "true" } else { "false" }}
					on:click={move |doc, ev| {
						if !current {
							doc.emit(ev.current, SwitcherAction::Pick(full.clone()));
						}
					}}>
					<span class="gp-ri">
						if current { <i:check/> } else if *local { <i:branch/> } else { <i:globe/> }
					</span>
					<span class="gp-nm">
						if let Some(dir) = dir { <span class="dim">{dir}</span> }
						<span class="lf">{leaf}</span>
					</span>
					<span class="gp-sub">{note}</span>
				</button>
			);
		},
	};
	app.ui.reconcile_children(
		list,
		entries.into_iter().map(|entry| (list, entry.key(), entry)),
		|doc, _, _, entry| {
			let node = doc.create(if matches!(entry, SwitcherEntry::Header { .. }) {
				Tag::H3
			} else {
				Tag::Button
			});
			render(doc, node, entry);
			node
		},
		|doc, node, _, entry| render(doc, node, entry),
	);
	let ui = &mut app.ui;
	match picked {
		Some(name) => {
			let leaf = name.rsplit('/').next().unwrap_or(&name).to_owned();
			ui.set_text(go, &tr!("git.pages.checkout_leaf", leaf = stencil_i18n::Arg::display(&leaf)));
			ui.remove_attr(go, "disabled");
			ui.add_class(go, "on");
		},
		None => {
			ui.set_attr(go, "disabled", true);
		},
	}
}

/// The repository's actions (the bar's ⋯, a sheet at Large): Fetch all,
/// New branch, Stash and a named Undo as tiles; the pull strategy as a
/// four-way segment; then tag, remote, LFS, a terminal here, clone or
/// create, and Force push with lease in red, which confirms naming what it
/// overwrites.
fn actions_sheet(app: &mut Tern, origin: &Origin) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let snap = &repo.snap;
	let head = snap.head.branch().unwrap_or("HEAD").to_owned();
	let ab = snap
		.branches
		.iter()
		.find(|b| b.current)
		.map_or_default(|b| (b.ahead, b.behind));
	let upstream = snap
		.branches
		.iter()
		.find(|b| b.current)
		.and_then(|b| b.upstream.clone());
	let sub = tr!(
		"git.pages.value_head_value3_ahead_value4_behind",
		value = &snap.name,
		head = stencil_i18n::Arg::display(&head),
		value3 = ab.0,
		value4 = ab.1
	);
	let remotes = snap.remotes.len();
	let dirty = snap.working.files.len();
	let can_undo = repo.can_undo();
	let undo_meta = if can_undo {
		repo
			.undo
			.last()
			.map(|r| r.undo_label().trim_start_matches("Undid ").to_owned())
	} else if repo.undo_guard().rebase_in_progress() && !repo.undo.is_empty() {
		Some(tr!("git.toolbar.undo_blocked_rebase").into_owned())
	} else {
		None
	};
	let head_oid = snap.head.oid().map(str::to_owned);
	let origin = origin.clone();
	phone_sheet::open(
		app,
		Spec::new(tr!("git.pages.repository_actions"))
			.skins(super::PHONE_SKINS)
			.sub(sub)
			.class("gp-asheet")
			.at(Detent::Medium),
		move |app, parts| {
			let page = parts.page;
			let tiles = phone_sheet::tiles(&mut app.ui, page);
			let o = origin.clone();
			phone_sheet::Tile::new(tr!("git.pages.fetch_all"), Icon::Fetch)
				.meta(tr!("git.pages.count_plural_one_remote_other_remotes", count = remotes))
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						app.session.repos.fetch(&o.root);
						app.render();
					});
				})
				.mount(&mut app.ui, tiles);
			let o = origin.clone();
			phone_sheet::Tile::new(tr!("git.pages.new_branch_2"), Icon::Branch)
				.meta(tr!("git.pages.from_head", head = stencil_i18n::Arg::display(&head)))
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::CreateBranch { at: None });
					});
				})
				.mount(&mut app.ui, tiles);
			let o = origin.clone();
			phone_sheet::Tile::new(tr!("git.pages.stash"), Icon::Stash)
				.meta(tr!("git.pages.count_plural_one_changed_file_other", count = dirty))
				.disabled(dirty == 0)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::Stash);
					});
				})
				.mount(&mut app.ui, tiles);
			let o = origin.clone();
			phone_sheet::Tile::new(tr!("git.pages.undo"), Icon::Undo)
				.meta(
					undo_meta
						.clone()
						.unwrap_or_else(|| tr!("git.pages.nothing_to_undo").into_owned()),
				)
				.disabled(!can_undo)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::toolbar::undo(app, &o);
						touch::haptic(app, Haptic::Success);
					});
				})
				.mount(&mut app.ui, tiles);
			// The pull strategy.
			phone_sheet::section(&mut app.ui, page, &tr!("git.pages.pull_integration_strategy"));
			let seg = app.ui.create(Tag::Div);
			app.ui.append(page, seg);
			let patch_pull_seg = |doc: &mut Document, seg: NodeId, current: PullMode| {
				ui!(patch doc, seg =>
					<div class="gp-pseg" role="radiogroup"
						aria-label={tr!("git.pages.pull_integration_strategy")}>
						for mode in PullMode::ALL, key = mode.label() {
							<button class="gp-pm tp-press" class:on={mode == current}
								role="radio" aria-checked={if mode == current { "true" } else { "false" }}
								title={mode.label()}
								on:click={mode}>{match mode {
									PullMode::FetchAll => tr!("git.toolbar.fetch_short"),
									PullMode::FastForward => tr!("git.pages.fast_fwd"),
									PullMode::FastForwardOnly => tr!("git.pages.ff_only"),
									PullMode::Merge => tr!("git.pages.merge"),
									PullMode::Rebase => tr!("git.pages.rebase"),
								}}</button>
						}
					</div>
				);
			};
			patch_pull_seg(&mut app.ui, seg, app.session.settings.git.pull_mode);
			app.ui.on_action::<PullMode>(seg, move |doc, &mode| {
				patch_pull_seg(doc, seg, mode);
				crate::view::defer(doc, move |app| {
					app.session.settings.git.pull_mode = mode;
					app.session.save_settings();
					touch::haptic(app, Haptic::Selection);
				});
				true
			});
			// The rest.
			let group = phone_sheet::group(&mut app.ui, page, &tr!("git.pages.repository"));
			let o = origin.clone();
			let at = head_oid.clone();
			Row::new(tr!("git.pages.create_tag_at_head"))
				.icon(Icon::Tag)
				.value(at.as_deref().map_or_default(|h| short(h).to_owned()))
				.disabled(at.is_none())
				.on_click(move |doc| {
					let Some(at) = at.clone() else {
						return;
					};
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::CreateTag { at });
					});
				})
				.mount(&mut app.ui, group);
			let o = origin.clone();
			Row::new(tr!("git.pages.add_remote_2"))
				.icon(Icon::Globe)
				.value(tr!("git.pages.github_url"))
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::AddRemote);
					});
				})
				.mount(&mut app.ui, group);
			let o = origin.clone();
			Row::new(tr!("git.pages.git_lfs"))
				.icon(Icon::Database)
				.value(tr!("git.pages.pull_push_prune"))
				.chevron()
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| lfs_page(app, &o));
				})
				.mount(&mut app.ui, group);
			let o = origin.clone();
			Row::new(tr!("git.pages.open_terminal_here"))
				.icon(Icon::Terminal)
				.value(
					o.root
						.root
						.file_name()
						.map_or_default(|n| n.to_string_lossy().into_owned()),
				)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						app.session.new_tab_in(o.root.root);
						app.render();
					});
				})
				.mount(&mut app.ui, group);
			let o = origin.clone();
			Row::new(tr!("git.pages.clone_or_create_repository"))
				.icon(Icon::Download)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::Clone);
					});
				})
				.mount(&mut app.ui, group);
			let o = origin.clone();
			let target = upstream.clone().unwrap_or_else(|| format!("origin/{head}"));
			Row::new(tr!("git.pages.force_push_with_lease"))
				.icon(Icon::Push)
				.value(if ab.0 > 0 {
					format!("↑{}", ab.0)
				} else {
					String::new()
				})
				.destructive()
				.on_click(move |doc| {
					let o = o.clone();
					let target = target.clone();
					let head = head.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						confirm(app, Confirm {
							title:  tr!("git.pages.force_push_to_target", target = &target),
							body:   tr!("git.pages.force_push_warning", target = &target, head = &head),
							lines:  Vec::new(),
							action: tr!("git.pages.force_push_to_target_2", target = &target),
							op:     (o, Op::Push { force: true }),
							safer:  Some((tr!("git.pages.push_normally").into_owned(), Op::Push {
								force: false,
							})),
						});
					});
				})
				.mount(&mut app.ui, group);
		},
	);
}

/// On the phone, Git asked for in a folder that isn't a repository.
///
/// A sheet says so, with the white Create repository and a quiet Clone
/// repository…; returns false off the phone (a toast says why there).
pub fn no_repo(app: &mut Tern, dir: &stencil_git::repos::Place) -> bool {
	if !phone(app) {
		return false;
	}
	let origin = Origin::repo(dir.clone());
	let shown = fmt::root(dir);
	phone_sheet::open(
		app,
		Spec::new(tr!("git.pages.no_repository_here"))
			.skins(super::PHONE_SKINS)
			.at(Detent::Medium)
			.class("gp-norepo"),
		move |app, parts| {
			let empty = app.ui.create(Tag::Div);
			app.ui.append(parts.page, empty);
			ui!(patch &mut app.ui, empty =>
				<div class="gp-empty">
					<span class="gp-ering"><i:branch/></span>
					<p class="gp-etext"><span>{shown}</span>{tr!("git.pages.isn_t_tracked_by_git_yet")}</p>
				</div>
			);
			let o = origin.clone();
			phone_sheet::primary(
				&mut app.ui,
				parts.foot,
				&tr!("git.pages.create_repository"),
				move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::dialog::open(app, &o, Form::InitRepo);
					});
				},
			);
			let clone_btn = app.ui.create(Tag::Button);
			app.ui.append(parts.foot, clone_btn);
			ui!(patch &mut app.ui, clone_btn =>
				<button class="gp-bsnew tp-press tp-btn"><i:download/>{tr!("git.pages.clone_repository")}</button>
			);
			let o = origin;
			app.ui.on(clone_btn, EventKind::Click, move |doc, _| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					super::dialog::open(app, &o, Form::Clone);
				});
			});
		},
	);
	true
}

/// The actions sheet's Git LFS page: pull, push, prune and the rest.
fn lfs_page(app: &mut Tern, origin: &Origin) {
	let origin = origin.clone();
	phone_sheet::push(app, tr!("git.pages.git_lfs"), move |app, page| {
		let group = phone_sheet::group(&mut app.ui, page, &tr!("git.pages.git_lfs"));
		for lfs in stencil_git::model::LfsOp::ALL {
			let o = origin.clone();
			Row::new(format!("LFS {}", lfs.as_str()))
				.icon(Icon::Database)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::run(app, &o, Op::Lfs(lfs));
						app.render();
					});
				})
				.mount(&mut app.ui, group);
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	fn local(name: &str, current: bool) -> Branch {
		Branch {
			name: name.to_owned(),
			remote: None,
			target: "0".repeat(40),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone: false,
			current,
		}
	}

	fn more(rows: &[RefRow]) -> Option<(&str, usize)> {
		match rows.last() {
			Some(RefRow::More { key, hidden }) => Some((key.as_str(), *hidden)),
			_ => None,
		}
	}

	#[test]
	fn a_list_at_its_limit_shows_no_more_row() {
		let row = |i: usize| RefRow::Tag {
			name:   i.to_string(),
			target: String::new(),
			date:   None,
			newest: false,
		};
		let at = paged_rows(0..3, 3, || String::from("t"), row);
		assert_eq!((at.len(), more(&at)), (3, None));
		let past = paged_rows(0..5, 3, || String::from("t"), row);
		assert_eq!((past.len(), more(&past)), (4, Some(("t", 2))));
	}

	#[test]
	fn branch_pages_count_folders_as_rows_and_hide_only_branches() {
		let (main, b, x, y) =
			(local("main", true), local("b", false), local("f/x", false), local("f/y", false));
		let mut entries = vec![
			BranchEntry::Branch(&y, true),
			BranchEntry::Branch(&b, false),
			BranchEntry::Folder("f/", 2, false),
			BranchEntry::Branch(&main, false),
			BranchEntry::Branch(&x, true),
		];
		entries.sort_by(|a, b| a.order().cmp(&b.order()));
		let names = |rows: &[RefRow]| -> Vec<String> {
			rows
				.iter()
				.map(|r| match r {
					RefRow::Folder(f, ..) => f.clone(),
					RefRow::Branch { name, .. } => name.clone(),
					_ => String::from("+"),
				})
				.collect()
		};
		let all = branch_rows(&entries, 5);
		assert_eq!(names(&all), ["main", "b", "f/", "f/x", "f/y"], "current, plain, then folders");
		let cut = branch_rows(&entries, 3);
		assert_eq!(names(&cut), ["main", "b", "f/", "+"]);
		assert_eq!(more(&cut), Some(("b", 2)), "the folder's two branches, not its row");
	}
}
