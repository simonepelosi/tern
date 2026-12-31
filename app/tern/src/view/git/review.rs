//! Reviews of changes in a git block.
//!
//! A review is a git block reading changes file after file
//! ([`GitBlock::review`](crate::session::git::GitBlock::review)): one side
//! of the working tree's, the unstaged or the staged, or what a branch, a
//! pull request, a commit or a range of them holds
//! ([`GitBlock::source`](crate::session::git::GitBlock::source)).
//!
//! A click on the Branch widget (palette › Review changes, [`toggle`])
//! opens one on the focused pane's checkout as the tab's glimpse
//! (`view::glimpse`): over the blocks, which dim under it, closing on Esc or
//! a press outside it. A commit's or branch's menu in a git block opens
//! one on that commit (the commits selected with it) or branch ([`open`]).
//! The diff surface ([`super::diff`]) fills its left; its right is a sheet
//! with the source switcher at its top (the working tree; the checked-out
//! branch against its base, and its pull request when `gh` knows one,
//! [`crate::pulls`]; a recent commit), the side switch (Unstaged | Staged,
//! with their file counts) while it reads the working tree, and the files
//! (the inspector's lists, [`super::changes::files`]). No
//! graph, toolbar, commit composer or bulk staging: a review reads,
//! staging the working tree as it goes.
//!
//! A source is read by the repository's worker
//! (`RepoSession::read_review`): a branch from its merge base with the
//! branch it is compared with (its pull request's base, else the default
//! branch), as a pull request shows it; again whenever a ref moved, so a
//! branch gaining commits shows them.
//!
//! A file shows while the review has one ([`sync`]): the first when the
//! review opens or what it reads switches, and when the open one leaves
//! (staged by S, discarded, committed elsewhere) the one that took its
//! place. Each lands the diff's line cursor on its first change.
//!
//! Keys (`keys::git`) with focus on the diff: ↓ ↑ (J K) move the line
//! cursor ([`step_line`]), on into the next or previous file past either
//! end; ⌥↓ ⌥↑ and ⌃↓ ⌃↑ the next or previous change ([`step_change`]), on
//! into the adjacent file likewise; ] [ the next or previous file
//! ([`step_file`]); S stages (U unstages) the picked lines, else the file.
//! Only the review's files are stepped through. A press on the list opens
//! its file and gives the diff the keys again.
//!
//! Comments: C (or a line's comment button, or the picked-lines bar's
//! Comment) writes one on the picked lines, else the cursor's line; it
//! shows under them with Edit and Delete ([`super::diff`]'s comments). V
//! (or a list row's check) marks the file reviewed, until its change is
//! another one: the list shows the marks and the comment counts, the sheet
//! how many files are reviewed. Both belong to what the review reads (a
//! branch by name) in the repository, kept across restarts
//! ([`crate::reviews`]), read again as a review opens.
//!
//! The open file is the repository's, which every view of it shares: a
//! review moves it only while it has focus, so one kept beside another git
//! block on the same repository leaves that block's file be until it is
//! used again, and a review that ends puts back the file the repository
//! had open before it ([`end`]), unless that moved on since.
//!
//! DOM, in the block's `.gb-inspector` (the block is `.gb.review`,
//! git.css; the sheet's rules in git-inspector.css):
//!
//! ```text
//! div.ki.gr
//!   div.gr-srcs    the source switcher (button.gr-src)
//!   div.ki-head    the side switch (.ki-seg.gr-side) or the file count · path / tree
//!   div.ki-scroll  counts · reviewed · the files
//! ```
//!
//! and `div.gr-empty` over the center, its card while there is no file.

use std::{
	collections::BTreeMap,
	fmt::Write as _,
	path::Path,
	rc::{Rc, Weak},
};

use stencil_git::{
	model::{DiffRequest, ReviewDetail, ReviewSource, Scope, Snapshot, WorkingFile, short},
	repo::{Open, OpenMode, RepoSession, adjacent},
	repos::Place,
	settings::FileListMode,
};
use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_kit::{Empty, MenuItem, Segmented, SegmentedAction, ToastLevel};
use stencil_ui::{Document, NodeId, Tag, ui};
use tern_icons::Icon;

use super::{
	GitView,
	changes::{
		self,
		files::{self, Entry, ListKind, Sheet},
		wip,
	},
	diff::{self, Land, Step},
	menus,
};
use crate::{
	pathlink,
	plugins::ops::agents,
	reviews::{self, Part},
	session::{
		Pane,
		file::Where,
		git::annotations::{Source as AnnotationSource, WorktreeSide},
		hosts,
	},
	view::{
		Tern,
		file::send::{self, shown},
		git, guard, stage,
	},
};

#[derive(Clone, Copy)]
enum ReviewAction {
	SourceMenu(u64, NodeId),
	SetSide(u64, Side),
	AskAgent(u64),
}

fn on_review_action(doc: &mut Document, node: NodeId) {
	doc.on_action::<ReviewAction>(node, |doc, act| {
		let act = *act;
		crate::view::defer(doc, move |app| {
			handle_action(app, &act);
		});
		true
	});
}

fn handle_action(app: &mut Tern, act: &ReviewAction) -> bool {
	match act {
		ReviewAction::SourceMenu(id, anchor) => source_menu(app, *id, *anchor),
		ReviewAction::SetSide(id, side) => set_side(app, *id, *side),
		ReviewAction::AskAgent(id) => request_edits(app, *id),
	}
	true
}

/// Recent commits the source switcher offers.
const COMMITS: usize = 12;

/// The side of the working tree a review reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Side {
	/// The changes not staged yet.
	#[default]
	Unstaged,
	/// The staged changes.
	Staged,
}

impl Side {
	/// Its diff scope.
	const fn scope(self) -> Scope {
		match self {
			Self::Unstaged => Scope::Unstaged,
			Self::Staged => Scope::Staged,
		}
	}

	/// The switch's value for it.
	const fn value(self) -> &'static str {
		match self {
			Self::Unstaged => "unstaged",
			Self::Staged => "staged",
		}
	}
}

/// What a review reads now.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reading {
	/// A side of the working tree.
	Side(Side),
	/// What a source holds.
	Source(ReviewSource),
}

/// A review's view state (its block's [`GitView::review`](super::GitView)).
#[derive(Default)]
pub struct Review {
	/// The working tree's side read; `None` until the repository was read
	/// (then the unstaged side, or the staged one when only it has
	/// changes).
	side:   Option<Side>,
	/// The open file's place in the review's files: the file that takes
	/// that place shows when it leaves.
	at:     usize,
	/// The file (path and side) last seen open: another one lands the
	/// cursor afresh.
	seen:   Option<(String, Scope)>,
	/// What the repository had open when the review first read it.
	before: Option<Before>,
	/// The source last asked of the repository and its refs then
	/// ([`Snapshot::refs_sig`](stencil_git::model::Snapshot::refs_sig)):
	/// asked again once a ref moved.
	asked:  Option<(ReviewSource, u64)>,
	/// What the sheet last showed.
	shown:  Option<Frame>,
}

/// What a review's repository had open before the review: what its end
/// puts back.
#[derive(Clone, Debug)]
enum Before {
	/// No file.
	Closed,
	/// This file and its trees, in this mode.
	Open(DiffRequest, OpenMode),
}

/// A review that ended ([`ending`]), for [`end`].
pub struct Ending {
	/// Its repository.
	root:   Place,
	/// The file (path and side) it left open.
	left:   Option<(String, Scope)>,
	/// What the repository had open before it.
	before: Before,
}

/// What the sheet shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Frame {
	/// What the review reads.
	reading:      Reading,
	/// The source's files once read ([`Reading::Source`]).
	detail:       Option<Rc<ReviewDetail>>,
	/// Why the source could not be read.
	error:        Option<String>,
	/// Fingerprint of the working tree's status (0 for a source).
	status:       u64,
	/// Files on each side of the working tree: unstaged, staged.
	counts:       (usize, usize),
	/// Active file-list display mode.
	mode:         FileListMode,
	/// Sort flat file lists by file name.
	sort_by_name: bool,
	/// Files marked reviewed.
	read:         usize,
	/// Comments on what it reads.
	notes:        usize,
	/// The checked-out branch's pull request (its number), when `gh`
	/// knows one.
	pull:         Option<u64>,
}

impl Frame {
	/// Files it reads.
	fn count(&self) -> usize {
		match &self.reading {
			Reading::Side(Side::Unstaged) => self.counts.0,
			Reading::Side(Side::Staged) => self.counts.1,
			Reading::Source(_) => self.detail.as_ref().map_or(0, |d| d.files.len()),
		}
	}
}

/// Whether git block `id` is a review.
pub fn is(app: &Tern, id: u64) -> bool {
	app.session
		.pane(id)
		.and_then(Pane::git)
		.is_some_and(|g| g.review)
}

/// What a review shows, for plugins: `cx.git:review` answers it, and
/// `review_changed` fires when it differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Showing {
	/// Its repository.
	pub root:   Place,
	/// What it reads (`None`: the working tree).
	pub source: Option<ReviewSource>,
	/// The side of the working tree its files are from (`None`: it reads a
	/// [`Self::source`]).
	pub side:   Option<&'static str>,
	/// The open file, once the source is read.
	pub path:   Option<String>,
	/// Its files marked reviewed.
	pub viewed: Rc<[String]>,
}

/// What a review last showed, for `review_changed` ([`watch`]).
pub struct Watched {
	/// What it showed.
	pub shown: Showing,
	/// What its [`Showing::viewed`] was read from.
	read:      ReadFrom,
}

/// What the files marked reviewed are read from: they stay the same while
/// it does. Weak, so it keeps no old snapshot alive.
struct ReadFrom {
	/// [`reviews::Reviews::rev`].
	marks:  u64,
	/// The repository's snapshot, with the working tree's files.
	snap:   Option<Weak<Snapshot>>,
	/// The files of the source its review read.
	detail: Option<Weak<ReviewDetail>>,
}

impl PartialEq for ReadFrom {
	fn eq(&self, other: &Self) -> bool {
		fn same<T>(a: Option<&Weak<T>>, b: Option<&Weak<T>>) -> bool {
			match (a, b) {
				(Some(a), Some(b)) => a.ptr_eq(b),
				(None, None) => true,
				_ => false,
			}
		}
		self.marks == other.marks
			&& same(self.snap.as_ref(), other.snap.as_ref())
			&& same(self.detail.as_ref(), other.detail.as_ref())
	}
}

/// What git block `id` shows, when it is a review.
pub fn showing(app: &Tern, id: u64) -> Option<Showing> {
	showing_with(app, id, None)
}

/// [`showing`], taking the files marked reviewed from `kept` while it is of
/// the same source and side (the caller knows that nothing else moved).
fn showing_with(app: &Tern, id: u64, kept: Option<&Showing>) -> Option<Showing> {
	if !is(app, id) {
		return None;
	}
	let scope = scope_of(app, id);
	// A source just switched to is still being read: the file open until
	// then is the last one's.
	let open = git::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.filter(|o| scope.as_ref() == Some(home(o)));
	let source = source_of(app, id);
	let side = source.is_none().then(|| side(app, id).value());
	let viewed = match kept {
		Some(kept) if kept.source == source && kept.side == side => Rc::clone(&kept.viewed),
		_ => scope
			.map_or_default(|scope| reviewed(app, id, &scope))
			.into(),
	};
	Some(Showing {
		root: git::root(app, id)?,
		source,
		side,
		path: open.map(|o| o.request.path.clone()),
		viewed,
	})
}

/// The picked lines of review `id`, else the line cursor's, in the file
/// `shown` names. None while its diff shows rendered: the rows, with their
/// picks and cursor, are hidden then.
pub fn lines(app: &Tern, id: u64, shown: &Showing) -> Option<reviews::Lines> {
	shown.path.as_ref()?;
	if diff::rendered::shown(app, id) {
		return None;
	}
	diff::target(app, id)
}

/// What every review of a local repository shows, those of hidden tabs too.
///
/// Runs with every render of the git views, so the files marked reviewed
/// are read again only when what they come from moved since `before`.
pub fn watch(app: &Tern, before: &BTreeMap<u64, Watched>) -> BTreeMap<u64, Watched> {
	git::mounted(app)
		.into_iter()
		.filter(|&id| hosts::host_of(id) == hosts::LOCAL)
		.filter_map(|id| {
			let repo = git::repo(app, id);
			let read = ReadFrom {
				marks:  app.session.reviews.rev(),
				snap:   repo.map(|r| Rc::downgrade(&r.snap)),
				detail: repo
					.and_then(|r| r.review(&source_of(app, id)?)?.detail.as_ref())
					.map(Rc::downgrade),
			};
			let kept = before.get(&id).filter(|w| w.read == read);
			let shown = showing_with(app, id, kept.map(|w| &w.shown))?;
			Some((id, Watched { shown, read }))
		})
		.collect()
}

/// Opens a review of the focused pane's checkout over the tab, or closes
/// the review showing: the Branch widget's click, palette › Review changes.
///
/// Outside a checkout a toast says why, as New git block's does.
pub fn toggle(app: &mut Tern) {
	if let Some(g) = app.session.glimpse().filter(|g| is(app, g.pane)) {
		guard::close(app, guard::Target::Pane(g.pane));
		app.render();
		return;
	}
	match git::checkout(app) {
		Some(Ok(root)) => {
			app.session.review_git(root, None);
		},
		Some(Err(error)) => git::refuse(app, error),
		None => return,
	}
	app.render();
}

/// Mounts review `id`'s sheet into its inspector region and the empty
/// side's card over its center; the inspector's panel takes the sheet's
/// head and scroller, so its file lists work as the inspector's do.
pub fn mount(app: &mut Tern, id: u64) {
	let Some(regions) = git::view(app, id).map(|v| v.regions) else {
		return;
	};
	let (head, scroll) = sheet(&mut app.ui, regions.inspector, None);
	on_review_action(&mut app.ui, regions.inspector);
	empty(&mut app.ui, regions.surface, None);
	if let Some(view) = git::view_mut(app, id) {
		view.inspector.panel.head = head;
		view.inspector.panel.lists.scroll = scroll;
	}
}

fn sheet(
	doc: &mut Document,
	host: NodeId,
	source: Option<(u64, Icon, &str, &str)>,
) -> (NodeId, NodeId) {
	let mut head = NodeId::default();
	let mut scroll = NodeId::default();
	let mut bar_host = NodeId::default();
	ui!(retain doc, host =>
		<div class="ki gr" role="region" aria-label={tr!("git.review.files_to_review")}>
			<div class="gr-srcs">
				if let Some((id, icon, label, more)) = source {
					<button class="gr-src" title={tr!("git.review.what_to_review")} aria-haspopup="menu"
						on:click={move |doc: &mut Document, ev| doc.emit(ev.current, ReviewAction::SourceMenu(id, ev.current))}>
						<span class="gr-src-ic"><i:{icon}/></span>
						<span class="gr-src-t">
							<span class="gr-src-l">{label}</span>
							<span class="gr-src-d">{more}</span>
						</span>
						<i:chev class="gr-src-chev"/>
					</button>
				}
			</div>
			<div ref={&mut head} class="ki-head"/>
			<div ref={&mut scroll} class="ki-scroll"/>
			<div ref={&mut bar_host} class="kit-bar-host"/>
		</div>
	);
	let _ = stencil_kit::Scrollbar::attach(doc, bar_host, scroll);
	(head, scroll)
}

/// Reviews `source` (`None`: the working tree) in `root`'s repository: in
/// the review over the tab when it shows that repository, else in a new one
/// (a commit's or branch's menu's Review).
pub fn open(app: &mut Tern, root: &Place, source: Option<ReviewSource>) {
	let shown = app
		.session
		.glimpse()
		.map(|g| g.pane)
		.filter(|&id| is(app, id) && git::root(app, id).as_ref() == Some(root));
	if let Some(id) = shown {
		set_source(app, id, source);
	} else {
		app.session.review_git(root.clone(), source);
		app.render();
	}
}

/// Shows working-tree file `request` in the review of `root`'s working tree
/// glimpsed over the tab, on the side the file is from: where a click on a
/// Changes tab row goes while that review is up, instead of a diff glimpsed
/// in its place. False, nothing changed, without such a review.
pub(in crate::view::git) fn show(
	app: &mut Tern,
	root: &Place,
	request: &DiffRequest,
	mode: OpenMode,
) -> bool {
	let Some(side) = [Side::Unstaged, Side::Staged]
		.into_iter()
		.find(|side| side.scope() == request.scope)
	else {
		return false;
	};
	let Some(id) = app.session.glimpse().map(|g| g.pane).filter(|&id| {
		is(app, id) && source_of(app, id).is_none() && git::root(app, id).as_ref() == Some(root)
	}) else {
		return false;
	};
	if let Some(view) = git::view_mut(app, id) {
		view.review.side = Some(side);
	}
	git::with_repo(app, id, |repo, _| repo.open_file(request.clone(), mode));
	diff::focus(app, id);
	app.render();
	true
}

/// Shows branch review `source` of the checkout at `root` in a tab.
///
/// A tab holding a review of that branch already turns to `source`'s base,
/// named `name` when given; else a new one opens in the session of pane
/// `near` ([`Session::review_git_in_tab`]). Without `focus` what the window
/// shows stays, a glimpse included. The review's id; `None` when the window
/// has no session on `root`'s host.
///
/// [`Session::review_git_in_tab`]: crate::session::Session::review_git_in_tab
pub fn open_in_tab(
	app: &mut Tern,
	root: Place,
	source: ReviewSource,
	near: Option<u64>,
	name: Option<&str>,
	focus: bool,
) -> Option<u64> {
	let id = if let Some(id) = tab_reviewing(app, &root, &source) {
		if source_of(app, id).as_ref() != Some(&source) {
			app.session.set_review_source(id, Some(source));
			if let Some(view) = git::view_mut(app, id) {
				view.review.at = 0;
			}
		}
		id
	} else {
		app.session.review_git_in_tab(root, source, near)?
	};
	if name.is_some()
		&& let Some(at) = app.session.tab_of(id)
	{
		app.session.name_tab(app.session.tabs[at].id, name);
	}
	if focus {
		app.session.focus(id);
	}
	app.render();
	Some(id)
}

/// The review a tab holds (no glimpse) of the branch `source` compares, in
/// the checkout at `root`.
fn tab_reviewing(app: &Tern, root: &Place, source: &ReviewSource) -> Option<u64> {
	let ReviewSource::Branch { tip, .. } = source else {
		return None;
	};
	app.session.panes.iter().map(|pane| pane.id).find(|&id| {
		matches!(source_of(app, id), Some(ReviewSource::Branch { tip: held, .. }) if held == *tip)
			&& git::root(app, id).as_ref() == Some(root)
			&& app.session.tab_of(id).is_some()
			&& !app.session.is_glimpse(id)
	})
}

/// The sources the reviews of the checkout at `root` read.
fn sources(app: &Tern, root: &Place) -> Vec<ReviewSource> {
	app.session
		.panes
		.iter()
		.filter(|pane| git::root(app, pane.id).as_ref() == Some(root))
		.filter_map(|pane| pane.git()?.source.clone())
		.collect()
}

/// Syncs review `id` with its repository once it was read: picks the side,
/// asks for its source's files, keeps a file open while the review has
/// focus ([`follow`]), and rebuilds the sheet when its files changed.
pub fn sync(app: &mut Tern, id: u64) {
	let _span = tracing::trace_span!("git_review_sync", id).entered();
	let Some(root) = git::root(app, id) else {
		return;
	};
	let source = source_of(app, id);
	let Some(repo) = app.session.repos.get(&root).filter(|r| r.ready) else {
		return;
	};
	let unread = git::view(app, id).is_some_and(|v| v.review.before.is_none());
	let before = unread.then(|| {
		repo.open.as_ref().map_or(Before::Closed, |o| {
			let mut request = o.request.clone();
			if o.mode != OpenMode::History {
				request.scope = o.home.clone();
			}
			Before::Open(request, o.mode)
		})
	});
	let working = &repo.snap.working;
	let counts = (working.unstaged().count(), working.staged().count());
	let status = wip::fingerprint(working);
	let refs = repo.snap.refs_sig;
	let read = source.as_ref().and_then(|s| repo.review(s));
	let unasked = read.is_none();
	let (detail, error) = read.map_or((None, None), |r| (r.detail.clone(), r.error.clone()));
	let pull = repo
		.snap
		.head
		.branch()
		.and_then(|branch| app.session.pulls.get(&root.root, branch))
		.map(|p| p.number);
	let mode = app.session.settings.git.file_list_mode();
	let sort_by_name = app.session.settings.git.file_sort_by_name;
	let focused = app.session.focus_id() == Some(id);
	let Some(view) = git::view_mut(app, id) else {
		return;
	};
	if before.is_some() {
		view.review.before = before;
	}
	let side = *view
		.review
		.side
		.get_or_insert(if counts.0 == 0 && counts.1 > 0 {
			Side::Staged
		} else {
			Side::Unstaged
		});
	view.inspector.panel.root = Some(root.clone());
	let ask = source.clone().filter(|s| {
		unasked
			|| view
				.review
				.asked
				.as_ref()
				.is_none_or(|(a, at)| a != s || *at != refs)
	});
	if let Some(s) = &ask {
		view.review.asked = Some((s.clone(), refs));
	}
	if let Some(s) = ask {
		let sources = sources(app, &root);
		app.session.repos.with(&root, |repo, _| {
			repo.keep_reviews(|read| sources.contains(read));
			repo.read_review(s);
		});
	}
	if unread {
		let host = crate::filetree::host_identity(&app.session, root.host);
		app.session.reviews.open(&root, &host);
	}
	prune(app, id);
	if focused {
		follow(app, id);
	}
	let read = scope_of(app, id).map_or(0, |scope| reviewed(app, id, &scope).len());
	let notes = comment_counts(app, id).iter().map(|&(_, n)| n).sum();
	let (reading, status) = match source {
		Some(source) => (Reading::Source(source), 0),
		None => (Reading::Side(side), status),
	};
	let next =
		Frame { reading, detail, error, status, counts, mode, sort_by_name, read, notes, pull };
	let shown = git::view(app, id).and_then(|v| v.review.shown.as_ref());
	if shown != Some(&next) {
		let moved = shown.is_none_or(|s| s.reading != next.reading);
		rebuild(app, id, &next, moved);
		if let Some(view) = git::view_mut(app, id) {
			view.review.shown = Some(next);
		}
	}
	files::refill(app, Sheet::Block(id));
}

/// What review `id` reads instead of the working tree.
fn source_of(app: &Tern, id: u64) -> Option<ReviewSource> {
	app.session
		.pane(id)
		.and_then(Pane::git)
		.and_then(|g| g.source.clone())
}

/// What review `id`'s notes belong to ([`crate::reviews::Source`]).
pub(in crate::view::git) fn notes_source(app: &Tern, id: u64) -> reviews::Source {
	reviews::Source::of(source_of(app, id).as_ref())
}

/// What the source switcher currently selects, regardless of the open file.
pub(super) fn annotation_selection<'a>(
	app: &Tern,
	id: u64,
	source: Option<&'a ReviewSource>,
) -> AnnotationSource<&'a str> {
	match source {
		Some(source) => AnnotationSource::from_review(source),
		None => AnnotationSource::Worktree(Some(match side(app, id) {
			Side::Unstaged => WorktreeSide::Unstaged,
			Side::Staged => WorktreeSide::Staged,
		})),
	}
}

/// The selection only supplies a source to surfaces comparing its trees.
pub(super) fn annotation_scope<'a>(
	app: &Tern,
	id: u64,
	source: Option<&'a ReviewSource>,
	scope: &'a Scope,
) -> Option<AnnotationSource<&'a str>> {
	let selected = annotation_selection(app, id, source);
	match source {
		Some(source @ ReviewSource::Branch { .. }) => {
			(detail_of(app, id, source).is_some_and(|d| d.scope == *scope)).then_some(selected)
		},
		_ => (AnnotationSource::from_scope(scope) == Some(selected)).then_some(selected),
	}
}

/// What `source` holds, once review `id`'s repository read it.
fn detail_of<'a>(app: &'a Tern, id: u64, source: &ReviewSource) -> Option<&'a Rc<ReviewDetail>> {
	git::repo(app, id)?.review(source)?.detail.as_ref()
}

/// The trees review `id`'s files open in: its side's, else its source's
/// once read.
fn scope_of(app: &Tern, id: u64) -> Option<Scope> {
	match source_of(app, id) {
		None => Some(side(app, id).scope()),
		Some(source) => detail_of(app, id, &source).map(|d| d.scope.clone()),
	}
}

/// The files review `id` steps through, by path: its side's, else its
/// source's once read.
fn files_of(app: &Tern, id: u64) -> Vec<DiffRequest> {
	let Some(repo) = git::repo(app, id) else {
		return Vec::new();
	};
	let Some(source) = source_of(app, id) else {
		return repo.working_files(&side(app, id).scope());
	};
	let Some(d) = detail_of(app, id, &source) else {
		return Vec::new();
	};
	let mut files: Vec<DiffRequest> = d
		.files
		.iter()
		.map(|f| DiffRequest {
			path:       f.path.clone(),
			old_path:   f.old_path.clone(),
			scope:      d.scope.clone(),
			whitespace: Default::default(),
		})
		.collect();
	files.sort_by(|a, b| a.path.cmp(&b.path));
	files
}

/// The trees file `open` was opened in, whichever commit its history shows.
fn home(open: &Open) -> &Scope {
	if open.mode == OpenMode::History {
		&open.home
	} else {
		&open.request.scope
	}
}

/// Keeps one of review `id`'s files open: the open one while it is among
/// them (or shows its history), else the one at its place (the first
/// when the review opens or what it reads switches), none without files;
/// nothing while a source is being read. A file the review sees open for
/// the first time lands the cursor on its first change, unless the step
/// that opened it asked for another landing.
fn follow(app: &mut Tern, id: u64) {
	let Some(scope) = scope_of(app, id) else {
		return;
	};
	let files = files_of(app, id);
	let Some(repo) = git::repo(app, id) else {
		return;
	};
	let shown = repo.open.as_ref().and_then(|o| {
		files
			.iter()
			.position(|f| f.path == o.request.path)
			.filter(|_| *home(o) == scope)
	});
	let open = repo.open.is_some();
	let at = git::view(app, id).map_or(0, |v| v.review.at);
	match shown {
		Some(at) => set_at(app, id, at),
		None if files.is_empty() => {
			if open {
				git::with_repo(app, id, |repo, _| repo.close_file());
			}
		},
		None => {
			let at = at.min(files.len() - 1);
			let request = files[at].clone();
			git::with_repo(app, id, |repo, _| repo.open_file(request, OpenMode::Diff));
			set_at(app, id, at);
		},
	}
	let owner = git::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.map(|o| (o.request.path.clone(), o.request.scope.clone()));
	let Some(view) = git::view_mut(app, id) else {
		return;
	};
	if view.review.seen == owner {
		return;
	}
	view.review.seen.clone_from(&owner);
	if owner.is_some() && !diff::landing(app, id) {
		diff::land(app, id, Land::Change(0));
	}
}

/// The files with a change in `scope` as a review reading `source` (`None`:
/// the working tree) sees them in `repo`, each with that change's stamp
/// (`WorkingFile::stamp`, `FileChange::stamp`).
fn stamps(repo: &RepoSession, source: Option<&ReviewSource>, scope: &Scope) -> Vec<(String, u64)> {
	let Some(source) = source else {
		return repo
			.snap
			.working
			.files
			.iter()
			.filter(|f| changes(f, scope))
			.map(|f| (f.path.clone(), f.stamp(scope)))
			.collect();
	};
	repo
		.review(source)
		.and_then(|r| r.detail.as_ref())
		.filter(|d| d.scope == *scope)
		.map_or_default(|d| d.files.iter().map(|f| (f.path.clone(), f.stamp)).collect())
}

/// Whether working-tree file `f` has a change in `scope`.
const fn changes(f: &WorkingFile, scope: &Scope) -> bool {
	match scope {
		Scope::Unstaged => f.unstaged.is_some(),
		Scope::Staged => f.staged.is_some(),
		Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. } => false,
	}
}

/// Drops review `id`'s reviewed marks whose change is gone or another one
/// since: on both sides of the working tree, or on its source once read.
fn prune(app: &mut Tern, id: u64) {
	let Some(root) = git::root(app, id) else {
		return;
	};
	let source = source_of(app, id);
	let Some(repo) = app.session.repos.get(&root) else {
		return;
	};
	let scopes = match &source {
		None => vec![Scope::Unstaged, Scope::Staged],
		Some(s) => match detail_of(app, id, s) {
			Some(d) => vec![d.scope.clone()],
			None => return,
		},
	};
	let parts: Vec<(Part, Vec<(String, u64)>)> = scopes
		.iter()
		.map(|scope| (Part::of(source.as_ref(), scope), stamps(repo, source.as_ref(), scope)))
		.collect();
	app.session.reviews.change(&root, |notes| {
		let mut changed = false;
		for (part, files) in &parts {
			let stamp = |path: &str| files.iter().find(|(p, _)| p == path).map(|&(_, s)| s);
			changed |= notes.prune(part, stamp);
		}
		changed
	});
}

/// The files of review `id` marked reviewed in `scope`.
pub(in crate::view::git) fn reviewed(app: &Tern, id: u64, scope: &Scope) -> Vec<String> {
	let source = source_of(app, id);
	let (Some(root), Some(repo)) = (git::root(app, id), git::repo(app, id)) else {
		return Vec::new();
	};
	let Some(notes) = app.session.reviews.get(&root) else {
		return Vec::new();
	};
	let part = Part::of(source.as_ref(), scope);
	stamps(repo, source.as_ref(), scope)
		.into_iter()
		.filter(|(path, stamp)| notes.is_read(path, &part, *stamp))
		.map(|(path, _)| path)
		.collect()
}

/// The comments of what review `id` reads, per file: `(path, count)`.
pub(in crate::view::git) fn comment_counts(app: &Tern, id: u64) -> Vec<(String, usize)> {
	let source = notes_source(app, id);
	let Some(notes) = git::root(app, id).and_then(|root| app.session.reviews.get(&root)) else {
		return Vec::new();
	};
	let mut counts: Vec<(String, usize)> = Vec::new();
	for c in notes.comments.iter().filter(|c| c.source == source) {
		match counts.iter_mut().find(|(path, _)| *path == c.path) {
			Some((_, n)) => *n += 1,
			None => counts.push((c.path.clone(), 1)),
		}
	}
	counts
}

/// A list row's check (or V): marks files `paths` reviewed in what review
/// `id` reads, or no longer when every one already is.
pub fn toggle_read(app: &mut Tern, id: u64, paths: &[String]) {
	let (Some(scope), Some(root)) = (scope_of(app, id), git::root(app, id)) else {
		return;
	};
	let source = source_of(app, id);
	let Some(repo) = git::repo(app, id) else {
		return;
	};
	let wanted: HashSet<&str> = paths.iter().map(String::as_str).collect();
	let stamped: Vec<(String, u64)> = stamps(repo, source.as_ref(), &scope)
		.into_iter()
		.filter(|(p, _)| wanted.contains(p.as_str()))
		.collect();
	if stamped.is_empty() {
		return;
	}
	let part = Part::of(source.as_ref(), &scope);
	let read = app
		.session
		.reviews
		.get(&root)
		.is_some_and(|n| stamped.iter().all(|(p, stamp)| n.is_read(p, &part, *stamp)));
	app.session.reviews.change(&root, |n| {
		stamped
			.iter()
			.fold(false, |changed, (p, stamp)| n.set_read(p, &part, *stamp, !read) | changed)
	});
	app.render();
}

/// V: marks the file review `id` shows reviewed, or no longer.
pub fn toggle_open_read(app: &mut Tern, id: u64) {
	let Some(path) = git::repo(app, id)
		.and_then(|r| r.open.as_ref())
		.map(|o| o.request.path.clone())
	else {
		return;
	};
	toggle_read(app, id, &[path]);
}

/// What ending review `view` puts back ([`end`]); `None` for a block that
/// is no review, or one that never read its repository.
pub fn ending(view: &GitView) -> Option<Ending> {
	let before = view.review.before.clone()?;
	Some(Ending { root: view.root.clone(), left: view.review.seen.clone(), before })
}

/// Puts back the file `e`'s repository had open before the review, when the
/// one the review left open still is (nothing else moved it since).
pub fn end(app: &mut Tern, e: Ending) {
	app.session.repos.with(&e.root, |repo, _| {
		let open = repo
			.open
			.as_ref()
			.map(|o| (o.request.path.clone(), o.request.scope.clone()));
		if open != e.left {
			return;
		}
		match e.before {
			Before::Closed if repo.open.is_some() => repo.close_file(),
			Before::Closed => {},
			Before::Open(request, mode) => repo.open_file(request, mode),
		}
	});
}

/// The agent block an ask from repository `root` goes to: of the
/// session's running agents (the one focused most recently first,
/// [`send::targets`]), the first on its host working in it.
fn agent_for(app: &Tern, root: &Place) -> Option<u64> {
	send::targets(app).into_iter().find(|&pane| {
		hosts::host_of(pane) == root.host
			&& app
				.session
				.pane(pane)
				.is_some_and(|p| pathlink::below(&p.dir.path, &root.root).is_some())
	})
}

/// Sends `prompt` (written for an agent working in the directory it is
/// given) from review `id` to an agent in its repository: the one working
/// there ([`agent_for`]) as its next message, else a new one (Settings'
/// agent command) started in the repository's root with it as its first.
/// A review over the tab stays, as a block beside it; the agent takes
/// focus. Why it could not, a toast says.
pub(in crate::view::git) fn ask_agent(
	app: &mut Tern,
	id: u64,
	prompt: impl FnOnce(&Path) -> String,
) {
	let Some(root) = git::root(app, id) else {
		return;
	};
	let agent = agent_for(app, &root);
	let cwd = agent
		.and_then(|pane| app.session.pane(pane))
		.map_or_else(|| root.root.clone(), |p| p.dir.path.clone());
	let text = prompt(cwd.as_path());
	if app.session.glimpse().is_some_and(|g| g.pane == id) {
		app.session.keep_glimpse(Where::Default);
	}
	let sent = match agent {
		Some(pane) => agents::submit(app, pane, &text).map(|()| pane),
		None => agents::start(app, cwd, None, text, None, false),
	};
	match sent {
		Ok(pane) => {
			tracing::debug!(id, pane, new = agent.is_none(), "review asked an agent");
			app.session.focus(pane);
			app.render();
			stage::focus_grid(app);
		},
		Err(error) => {
			tracing::warn!(id, error = %error, "review could not ask an agent");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("git.review.couldn_t_ask_the_agent"),
				&error,
			);
			app.render();
		},
	}
}

/// Send comments to agent (the sheet's button): asks an agent in review
/// `id`'s repository to address every comment on what the review reads, as
/// one review ([`ask_agent`]).
fn request_edits(app: &mut Tern, id: u64) {
	let Some(root) = git::root(app, id) else {
		return;
	};
	let source = notes_source(app, id);
	let mut comments: Vec<reviews::Comment> = app.session.reviews.get(&root).map_or_default(|n| {
		n.comments
			.iter()
			.filter(|c| c.source == source)
			.cloned()
			.collect()
	});
	if comments.is_empty() {
		return;
	}
	comments.sort_by(|a, b| {
		a.path.cmp(&b.path).then_with(|| {
			a.lines
				.as_ref()
				.map(|l| l.start)
				.cmp(&b.lines.as_ref().map(|l| l.start))
		})
	});
	let what = match &source {
		reviews::Source::Worktree => tr!("git.review.my_uncommitted_changes").into_owned(),
		reviews::Source::Branch { name } => tr!("git.review.branch_name", name = name),
		reviews::Source::Commit { id: commit } => {
			tr!("git.review.commit_value", value = short(commit))
		},
		reviews::Source::Range { oldest, newest } => {
			tr!("git.review.commits_value_value2", value = short(oldest), value2 = short(newest))
		},
	};
	tracing::debug!(id, comments = comments.len(), "review comments sent to an agent");
	ask_agent(app, id, move |cwd| edits_prompt(&what, &comments, &root, cwd));
}

/// The prompt asking an agent working in `cwd` to address `comments` on
/// `what` in repository `root`: each with its file, its lines (old ones
/// are removed lines), its last line's text and what it says.
fn edits_prompt(what: &str, comments: &[reviews::Comment], root: &Place, cwd: &Path) -> String {
	let mut out = format!(
		"Please address my review comments on {what}: change the code to resolve each, then tell me \
		 what you changed.\n"
	);
	for (i, c) in comments.iter().enumerate() {
		let path = stencil_files::proto::join(&root.root, c.path.as_bytes());
		let path = shown(&path, root.host, root.host, cwd);
		let _ = write!(out, "\n{}. {} ", i + 1, path.display());
		if let Some(l) = &c.lines {
			let side = match l.side {
				reviews::Side::Old => "old",
				reviews::Side::New => "new",
			};
			let lines = if l.start == l.end {
				tr!("git.review.side_line_value", side = side, value = l.end)
			} else {
				tr!("git.review.side_lines_value_value3", side = side, value = l.start, value3 = l.end)
			};
			let _ = writeln!(out, "({lines}):");
			if !l.quote.trim().is_empty() {
				let _ = writeln!(out, "   > {}", l.quote.trim());
			}
		} else {
			out.push_str("(whole file):\n");
		}
		for line in c.text.lines() {
			let _ = writeln!(out, "   {line}");
		}
	}
	out
}

#[test]
fn whole_file_review_prompt() {
	let root = Place::local("/repo".into());
	let comment = reviews::Comment {
		id:     1,
		source: reviews::Source::Worktree,
		path:   "logo.png".into(),
		lines:  None,
		text:   "Use a transparent background".into(),
		at:     1,
	};
	let saved = serde_json::to_string(&comment).unwrap();
	let restored = serde_json::from_str(&saved).unwrap();
	let prompt = edits_prompt("my changes", &[restored], &root, &root.root);
	assert!(prompt.ends_with("\n1. logo.png (whole file):\n   Use a transparent background\n"));
}

/// Remembers the open file's place `at` in review `id`'s files.
fn set_at(app: &mut Tern, id: u64, at: usize) {
	if let Some(view) = git::view_mut(app, id) {
		view.review.at = at;
	}
}

/// The side of the working tree review `id` reads (or would).
fn side(app: &Tern, id: u64) -> Side {
	git::view(app, id)
		.and_then(|v| v.review.side)
		.unwrap_or_default()
}

/// Shows `side` in review `id` (the switch): its first file, the diff
/// taking the keys.
fn set_side(app: &mut Tern, id: u64, side: Side) {
	let Some(view) = git::view_mut(app, id) else {
		return;
	};
	if view.review.side == Some(side) {
		return;
	}
	view.review.side = Some(side);
	view.review.at = 0;
	follow(app, id);
	diff::focus(app, id);
	app.render();
}

/// Has review `id` read `source` (`None`: the working tree; the source
/// switcher): its first file once read, the diff taking the keys.
fn set_source(app: &mut Tern, id: u64, source: Option<ReviewSource>) {
	if source_of(app, id) == source {
		return;
	}
	app.session.set_review_source(id, source);
	if let Some(view) = git::view_mut(app, id) {
		view.review.at = 0;
		view.review.asked = None;
	}
	app.render();
	diff::focus(app, id);
}

/// The pull request of the branch review `id`'s repository has checked out,
/// when `gh` knows one: its number, its title and the source reviewing it
/// (against its base, `origin`'s copy of it when there is one).
fn pull_request(app: &Tern, id: u64) -> Option<(u64, String, ReviewSource)> {
	let root = git::root(app, id)?;
	let repo = git::repo(app, id)?;
	let branch = repo.snap.head.branch()?;
	let pull = app.session.pulls.get(&root.root, branch)?;
	let base = (!pull.base.is_empty()).then(|| {
		repo
			.snap
			.branches
			.iter()
			.find(|b| b.remote.as_deref() == Some("origin") && b.short() == pull.base)
			.map_or_else(|| pull.base.clone(), |b| b.name.clone())
	});
	let source = ReviewSource::Branch { tip: branch.to_owned(), base };
	Some((pull.number, pull.title.clone(), source))
}

/// The source switcher's menu under `anchor`: the working tree, the
/// checked-out branch against its base, its pull request, recent commits,
/// and what the review reads now when none of those.
fn source_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(repo) = git::repo(app, id) else {
		return;
	};
	let now = source_of(app, id);
	let pick = |source: Option<ReviewSource>| {
		move |doc: &mut Document| {
			let source = source.clone();
			crate::view::defer(doc, move |app| set_source(app, id, source));
		}
	};
	let mut items = vec![
		MenuItem::new(tr!("git.review.working_tree"))
			.lead(Icon::Diff)
			.detail(tr!("git.review.unstaged_and_staged_changes"))
			.radio(now.is_none())
			.on_click(pick(None)),
	];
	let mut offered = vec![None];
	if let Some(branch) = repo.snap.head.branch() {
		let source = ReviewSource::Branch { tip: branch.to_owned(), base: None };
		items.push(
			MenuItem::new(tr!(
				"git.review.branch_branch",
				branch = stencil_i18n::Arg::display(&branch)
			))
			.lead(Icon::Branch)
			.detail(tr!("git.review.since_it_left_the_default_branch"))
			.radio(now.as_ref() == Some(&source))
			.on_click(pick(Some(source.clone()))),
		);
		offered.push(Some(source));
	}
	if let Some((number, title, source)) = pull_request(app, id) {
		items.push(
			MenuItem::new(tr!("git.review.pull_request_number", number = number))
				.lead(Icon::Merge)
				.detail(title)
				.radio(now.as_ref() == Some(&source))
				.on_click(pick(Some(source.clone()))),
		);
		offered.push(Some(source));
	}
	let commits: Vec<(String, String)> = repo
		.snap
		.commits
		.iter()
		.take(COMMITS)
		.map(|c| (c.id.clone(), c.subject.clone()))
		.collect();
	if !commits.is_empty() {
		items.push(MenuItem::section(tr!("git.review.commits")));
	}
	for (commit, subject) in commits {
		let source = ReviewSource::Commit(commit.clone());
		items.push(
			MenuItem::new(subject)
				.lead(Icon::Commit)
				.sub(short(&commit).to_owned())
				.radio(now.as_ref() == Some(&source))
				.on_click(pick(Some(source.clone()))),
		);
		offered.push(Some(source));
	}
	// A range, an older commit or another branch picked in a git block.
	if !offered.contains(&now) {
		let (icon, label, detail) = source_label(app, id);
		items.insert(1, MenuItem::new(label).lead(icon).detail(detail).radio(true));
	}
	menus::toggle_below(app, anchor, items);
}

/// What review `id` reads, as its switcher names it: an icon, a label and
/// a line saying more.
fn source_label(app: &Tern, id: u64) -> (Icon, String, String) {
	let Some(source) = source_of(app, id) else {
		return (
			Icon::Diff,
			tr!("git.review.working_tree").into_owned(),
			tr!("git.review.unstaged_and_staged_changes").into_owned(),
		);
	};
	let detail = detail_of(app, id, &source);
	let commits = detail
		.map(|d| tr!("git.review.count_plural_one_commit_other_commits", count = d.commits as usize));
	match &source {
		ReviewSource::Branch { tip, .. } => {
			let pull = pull_request(app, id).filter(|(_, _, s)| *s == source);
			let base = detail.and_then(|d| d.base.clone());
			let more = match (base, commits) {
				(Some(base), Some(commits)) => {
					tr!("git.review.commits_since_base", commits = &commits, base = &base)
				},
				_ => tr!("git.review.since_it_left_its_base_branch").into_owned(),
			};
			match pull {
				Some((number, ..)) => {
					(Icon::Merge, tr!("git.review.pull_request_number", number = number), more)
				},
				None => (Icon::Branch, tr!("git.review.branch_tip", tip = tip), more),
			}
		},
		ReviewSource::Commit(commit) => {
			let subject = git::repo(app, id)
				.and_then(|r| r.snap.commits.iter().find(|c| c.id == *commit))
				.map_or_default(|c| c.subject.clone());
			(Icon::Commit, tr!("git.review.commit_value_2", value = short(commit)), subject)
		},
		ReviewSource::Range { oldest, newest } => (
			Icon::History,
			tr!("git.review.commits_value_value2_2", value = short(oldest), value2 = short(newest)),
			commits.unwrap_or_default(),
		),
	}
}

/// Gives review `id` the keys: its diff while a file shows, else its
/// sheet's first control (the side switch).
pub fn focus(app: &mut Tern, id: u64) {
	if git::repo(app, id).is_some_and(|r| r.open.is_some()) {
		diff::focus(app, id);
		return;
	}
	let Some(sheet) = git::view(app, id).map(|v| v.regions.inspector) else {
		return;
	};
	if let Some(&first) = app.ui.tab_stops(sheet).first() {
		stencil_kit::focus::focus(&mut app.ui, first);
	}
}

/// ↓ / ↑: moves review `id`'s line cursor a line; past either end of the
/// rows, on to the next file's first row or the previous one's last.
pub fn step_line(app: &mut Tern, id: u64, delta: isize) {
	match diff::move_cursor(app, id, delta) {
		Step::Moved => app.render(),
		Step::Waiting => {},
		Step::Off => {
			let edge = if delta > 0 { Land::Top } else { Land::Bottom };
			go_file(app, id, delta.signum(), edge);
			app.render();
		},
	}
}

/// ⌃↓ / ⌃↑ (⌥↓ / ⌥↑, the header's arrows): review `id`'s next or previous
/// change after (before) the line cursor, on into the adjacent file's
/// first (last) at either end.
pub fn step_change(app: &mut Tern, id: u64, delta: isize) {
	change(app, id, delta, None);
}

/// `]` / `[`: review `id`'s next or previous file on its side, the cursor
/// on its first change.
pub fn step_file(app: &mut Tern, id: u64, delta: isize) {
	go_file(app, id, delta, Land::Change(0));
	app.render();
}

/// Steps review `id` to the change `delta` (its sign) from the line
/// cursor's (else the current hunk), landing the cursor at `edge` (`None`:
/// the change's first line); past either end, the adjacent file's last or
/// first change. Nothing while the open diff loads.
fn change(app: &mut Tern, id: u64, delta: isize, edge: Option<Land>) {
	let Some(open) = git::repo(app, id).and_then(|r| r.open.as_ref()) else {
		return;
	};
	let doc = open.diff();
	let (hunks, current) = (doc.map(|d| d.hunks.len()), open.hunk);
	if hunks.is_none() && !diff::decided(app, id) {
		return;
	}
	let from = match diff::cursor_hunk(app, id) {
		Some(Some(h)) => h.cast_signed(),
		Some(None) => -1,
		None => current.cast_signed(),
	};
	let to = from + delta.signum();
	if to < 0 {
		go_file(app, id, -1, edge.unwrap_or(Land::LastChange));
	} else if to.cast_unsigned() >= hunks.unwrap_or(0) {
		go_file(app, id, 1, edge.unwrap_or(Land::Change(0)));
	} else {
		let hunk = to.cast_unsigned();
		git::with_repo(app, id, |repo, _| {
			if let Some(open) = &mut repo.open {
				open.hunk = hunk;
			}
		});
		diff::land(app, id, edge.unwrap_or(Land::Change(hunk)));
	}
	app.render();
}

/// Opens the file `delta` away among review `id`'s files (from nowhere,
/// the first), its cursor landing at `land`; false past either end.
fn go_file(app: &mut Tern, id: u64, delta: isize, land: Land) -> bool {
	let files = files_of(app, id);
	let Some(repo) = git::repo(app, id) else {
		return false;
	};
	let at = repo.open.as_ref().and_then(|o| {
		files
			.iter()
			.position(|f| f.path == o.request.path && f.scope == o.request.scope)
	});
	let Some(next) = adjacent(at, files.len(), delta) else {
		return false;
	};
	let request = files[next].clone();
	let last = matches!(land, Land::Bottom | Land::LastChange);
	git::with_repo(app, id, |repo, _| {
		repo.open_file(request, OpenMode::Diff);
		if let Some(open) = &mut repo.open {
			open.land_last = last;
		}
	});
	set_at(app, id, next);
	diff::land(app, id, land);
	true
}

/// Rebuilds review `id`'s sheet for `f`: the source switcher, the side
/// switch (or the file count), the counts and files, the keys and the card
/// while there is no file; `moved` (another side or source) scrolls the
/// list to the top, else it stays where it was scrolled.
fn rebuild(app: &mut Tern, id: u64, f: &Frame, moved: bool) {
	let _span = tracing::trace_span!("git_review_rebuild", id).entered();
	let Some(view) = git::view(app, id) else {
		return;
	};
	let regions = view.regions;
	let kept = if moved {
		None
	} else {
		git::keep(&mut app.ui, regions.inspector)
	};
	let (icon, label, more) = source_label(app, id);
	let (head, scroll) = sheet(&mut app.ui, regions.inspector, Some((id, icon, &label, &more)));
	let offset = git::KeptScroll::new(&app.ui, scroll, moved);
	if let Some(view) = git::view_mut(app, id) {
		view.inspector.panel.clear();
	}
	let sides = match &f.reading {
		Reading::Side(side) => Some(
			Segmented::default()
				.option(Side::Unstaged.value(), tr!("git.review.unstaged"))
				.option(Side::Staged.value(), tr!("git.review.staged"))
				.value(side.value())
				.class("ki-seg gr-side"),
		),
		Reading::Source(_) => None,
	};
	let mut side_seg = None;
	let mut mode_slot = NodeId::default();
	ui!(patch &mut app.ui, head =>
		<div class="ki-head">
			if let Some(props) = sides {
				<Segmented ref={&mut side_seg} props={props} aria-label={tr!("git.review.side")}
					on:action={move |doc, node, act: &SegmentedAction| {
						let SegmentedAction::Select(value) = act;
						let side = if value == Side::Staged.value() {
							Side::Staged
						} else {
							Side::Unstaged
						};
						doc.emit(node, ReviewAction::SetSide(id, side));
						true
					}}/>
			} else {
				<span class="gr-files">{tr!("git.review.files")}<span class="gr-n">{f.count().to_string()}</span></span>
			}
			<span class="grow"/>
			<span ref={&mut mode_slot}/>
		</div>
	);
	if let Some(seg) = side_seg {
		sync_side_counts(&mut app.ui, seg, f.counts);
	}
	files::mount_mode(app, mode_slot, true);
	let (entries, list) = match &f.reading {
		Reading::Side(side) => {
			let entries = git::repo(app, id).map_or_default(|r| entries(r, *side));
			(entries, ListKind::of(&side.scope()))
		},
		Reading::Source(_) => match &f.detail {
			Some(d) => (d.files.iter().map(Entry::committed).collect(), ListKind::of(&d.scope)),
			None => (Vec::new(), ListKind::Unstaged),
		},
	};
	if entries.is_empty() {
		changes::reconcile_slots(&mut app.ui, scroll, &[]);
	} else {
		let slots = changes::reconcile_slots(&mut app.ui, scroll, &[
			("review_sum", Tag::Section),
			("review_list", Tag::Div),
		]);
		let sum_sec = slots[0];
		let mut counts_slot = NodeId::default();
		let ask_label = (f.notes > 0).then(|| tr!("git.review.send_count_to_agent", count = f.notes));
		ui!(patch &mut app.ui, sum_sec =>
			<section class="ki-sec gr-sum">
				<div ref={&mut counts_slot} class="ki-counts"/>
				<div class="gr-read" class:all={f.read == f.count()}>
					<i:check/>{tr!("git.review.value_of_value2_reviewed", value = f.read, value2 = f.count())}
				</div>
				if let Some(ask_label) = ask_label {
					<button class="btn sm gr-ask" title={tr!("git.review.ask_an_agent_in_this_repository")}
						on:click={ReviewAction::AskAgent(id)}>
						<i:sparkle/>{ask_label}
					</button>
				}
			</section>
		);
		files::mount_counts(app, counts_slot, &entries, None);
		files::mount(app, Sheet::Block(id), slots[1], list, entries);
	}
	offset.restore(&mut app.ui);
	empty(&mut app.ui, regions.surface, empty_card(f, &label));
	git::refocus(&mut app.ui, regions.inspector, kept);
}

/// Updates the file count badges (`.gr-n`) on the side switch `Segmented`
/// buttons.
fn sync_side_counts(ui: &mut Document, seg: NodeId, counts: (usize, usize)) {
	// The track's thumb comes before its two segment buttons.
	let first = ui.patch_cursor(seg) + 1;
	for (index, (label, count)) in
		[(tr!("git.review.unstaged"), counts.0), (tr!("git.review.staged"), counts.1)]
			.into_iter()
			.enumerate()
	{
		let button = ui.children(seg)[first + index];
		ui!(retain ui, button => <span class="gr-n">{count.to_string()}</span>);
		ui.set_attr(
			button,
			"aria-label",
			format!("{label}, {}", tr!("git.review.count_plural_one_file_other_files", count = count)),
		);
	}
}

/// The files on `side` of `repo`'s working tree, as its list shows them.
fn entries(repo: &RepoSession, side: Side) -> Vec<Entry> {
	repo
		.snap
		.working
		.files
		.iter()
		.filter_map(|w| match side {
			Side::Unstaged => w.unstaged.map(|c| Entry::working(w, c, w.unstaged_stat)),
			Side::Staged => w.staged.map(|c| Entry::working(w, c, w.staged_stat)),
		})
		.collect()
}

/// The card for `f` while it has no file (`label` names its source).
fn empty_card(f: &Frame, label: &str) -> Option<Empty> {
	(f.count() == 0).then(|| {
		let (icon, title, body) = match &f.reading {
			Reading::Side(Side::Unstaged) if f.counts.1 > 0 => (
				Icon::Check,
				tr!("git.review.no_unstaged_changes").into_owned(),
				tr!("git.review.count_staged", count = f.counts.1),
			),
			Reading::Side(Side::Unstaged) => (
				Icon::Check,
				tr!("git.review.no_unstaged_changes").into_owned(),
				tr!("git.review.the_working_tree_is_clean").into_owned(),
			),
			Reading::Side(Side::Staged) => (
				Icon::Check,
				tr!("git.review.nothing_staged").into_owned(),
				tr!("git.review.files_you_stage_show_here").into_owned(),
			),
			Reading::Source(_) => match (&f.error, &f.detail) {
				(Some(error), _) => {
					(Icon::Warn, tr!("git.review.can_t_review_label", label = label), error.clone())
				},
				(None, None) => {
					(Icon::History, tr!("git.review.reading_label", label = label), String::new())
				},
				(None, Some(_)) => (
					Icon::Check,
					tr!("git.review.no_changes").into_owned(),
					tr!("git.review.label_changes_no_files", label = label),
				),
			},
		};
		Empty::default()
			.icon(icon)
			.title(title)
			.body(body)
			.skin(stencil_kit::EmptySkin {
				root: "ki-empty",
				icon: "ring",
				title: "t",
				body: "s",
				..Default::default()
			})
	})
}

fn empty(doc: &mut Document, surface: NodeId, card: Option<Empty>) {
	let Some(center) = doc.parent(surface) else {
		return;
	};
	ui!(retain doc, center =>
		<div class="gr-empty" class:on={card.is_some()}>
			if let Some(props) = card {
				<Empty props={props}/>
			}
		</div>
	);
}

#[cfg(test)]
mod tests {
	use std::{
		path::Path,
		process::Command,
		time::{Duration, Instant},
	};

	use super::*;
	use crate::{
		plugins::{load_entry, plugin_strings, reload_one, run_action, watches_reviews},
		session::Session,
		settings::Settings,
	};

	/// Runs `git args` in `dir`.
	fn git(dir: &Path, args: &[&str]) {
		let out = Command::new("git")
			.args(args)
			.current_dir(dir)
			.output()
			.expect("git runs");
		assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
	}

	/// Makes `dir` a checkout with `a.txt`, `b.txt` and `c.txt` committed
	/// and edited since.
	fn checkout(dir: &Path) {
		git(dir, &["init", "-q", "-b", "main"]);
		git(dir, &["config", "user.name", "Test"]);
		git(dir, &["config", "user.email", "test@example.com"]);
		git(dir, &["config", "commit.gpgsign", "false"]);
		for name in ["a.txt", "b.txt", "c.txt"] {
			std::fs::write(dir.join(name), "one\n").expect("write");
		}
		git(dir, &["add", "-A"]);
		git(dir, &["commit", "-q", "-m", "first"]);
		for name in ["a.txt", "b.txt", "c.txt"] {
			std::fs::write(dir.join(name), "two\n").expect("write");
		}
	}

	/// A window on a [`checkout`] in `dir`.
	fn reviewing_app(dir: &Path) -> Tern {
		checkout(dir);
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, dir.to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1440.0, 900.0, 1.0);
		app
	}

	/// Opens the review of `app`'s checkout: its id.
	fn open_review(app: &mut Tern) -> u64 {
		toggle(app);
		let id = app.session.glimpse().expect("the review glimpses").pane;
		assert!(is(app, id));
		id
	}

	/// A window reviewing a [`checkout`] in `dir`: the review's id.
	fn reviewing(dir: &Path) -> (Tern, u64) {
		let mut app = reviewing_app(dir);
		let id = open_review(&mut app);
		(app, id)
	}

	/// Polls background results until `done` holds.
	fn settle(app: &mut Tern, done: impl Fn(&Tern) -> bool) {
		let start = Instant::now();
		while !done(app) {
			assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for the worker");
			std::thread::sleep(Duration::from_millis(10));
			app.poll();
			app.render();
		}
	}

	/// The file and side review `id` shows.
	fn shown(app: &Tern, id: u64) -> Option<(String, Scope)> {
		let open = git::repo(app, id)?.open.as_ref()?;
		Some((open.request.path.clone(), open.request.scope.clone()))
	}

	#[cfg(desktop)]
	#[test]
	fn guarded_annotations_follow_the_review_selection_not_the_retained_diff() {
		use crate::plugins::{
			cx,
			ops::{Caller, lua_id},
		};

		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		settle(&mut app, |app| shown(app, id) == Some(("a.txt".into(), Scope::Unstaged)));
		let head = git::repo(&app, id)
			.unwrap()
			.snap
			.head
			.oid()
			.unwrap()
			.to_owned();
		let commit = Scope::Commit(head.clone());

		let lua = mlua::Lua::new();
		lua.globals().set("pane", lua_id(id)).unwrap();
		lua.globals().set("commit", head.as_str()).unwrap();
		let caller = Caller::Plugin(String::from("review-test"));
		let run = |app: &mut Tern, src: &str| {
			cx::scoped(&lua, app, &caller, |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(src).exec()
			})
			.unwrap();
		};
		let visible = |app: &Tern, scope: &Scope| {
			let marks = &app.session.pane(id).unwrap().git_annotations;
			let source = git::annotation_scope(app, id, scope);
			(
				marks
					.badges("a.txt", source)
					.map(|(_, badge, _)| badge.to_owned())
					.collect::<Vec<_>>(),
				marks
					.notes("a.txt", source)
					.map(|(_, note)| (note.from, note.title.clone()))
					.collect::<Vec<_>>(),
			)
		};

		run(
			&mut app,
			r#"
			worktree = {
				source = {kind = "worktree", side = "unstaged"},
				files = {["a.txt"] = {badge = "work"}},
				notes = {{id = "note", path = "a.txt", side = "new", from = 1, to = 2,
					title = "Check range", text = "Review these lines."}},
			}
			assert(cx.git:annotate(pane, worktree))
		"#,
		);
		assert_eq!(
			visible(&app, &Scope::Unstaged),
			(vec![String::from("work")], vec![(Some(1), Some(String::from("Check range")))],)
		);

		// Just the selection changes. The worker hasn't replaced the open diff.
		app.session
			.set_review_source(id, Some(ReviewSource::Commit(head.clone())));
		assert_eq!(shown(&app, id).unwrap().1, Scope::Unstaged);
		let version = app.session.version;
		run(
			&mut app,
			r#"
			assert(not cx.git:annotate(pane, {source = worktree.source}))
		"#,
		);
		assert_eq!(app.session.version, version);
		assert_eq!(visible(&app, &Scope::Unstaged), Default::default());
		app.session.set_review_source(id, None);
		assert_eq!(visible(&app, &Scope::Unstaged).0, ["work"]);

		// Changing just the side also rejects an unstaged result, even if its
		// diff is retained.
		git::view_mut(&mut app, id).unwrap().review.side = Some(Side::Staged);
		assert_eq!(shown(&app, id).unwrap().1, Scope::Unstaged);
		run(
			&mut app,
			r#"
			assert(not cx.git:annotate(pane, worktree))
			assert(cx.git:annotate(pane, {
				source = {kind = "worktree"},
				files = {["a.txt"] = {badge = "index"}},
			}))
		"#,
		);
		assert_eq!(visible(&app, &Scope::Unstaged), Default::default());
		assert_eq!(visible(&app, &Scope::Staged).0, ["index"]);

		app.session
			.set_review_source(id, Some(ReviewSource::Commit(head)));
		run(
			&mut app,
			r#"
			assert(cx.git:annotate(pane, {
				source = {kind = "commit", commit = commit},
				files = {["a.txt"] = {badge = "commit"}},
			}))
		"#,
		);
		assert_eq!(visible(&app, &commit).0, ["commit"]);
		assert_eq!(visible(&app, &Scope::Staged), Default::default());
	}

	#[test]
	fn regular_git_uses_the_open_home_scope_then_the_inspector_selection() {
		use stencil_git::repo::Selection;

		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, review) = reviewing(dir.path());
		settle(&mut app, |app| shown(app, review).is_some());
		let id = app
			.session
			.new_git(git::root(&app, review).unwrap(), Where::Tab);
		let repo = git::repo_mut(&mut app, id).unwrap();
		let head = repo.snap.head.oid().unwrap().to_owned();
		let open = repo.open.as_mut().unwrap();
		open.request.scope = Scope::Commit(head.clone());
		open.mode = OpenMode::History;
		assert_eq!(
			git::annotation_selection(&app, id),
			Some(AnnotationSource::Worktree(Some(WorktreeSide::Unstaged))),
		);

		let repo = git::repo_mut(&mut app, id).unwrap();
		repo.close_file();
		repo.sel = Selection::Wip;
		assert_eq!(git::annotation_selection(&app, id), Some(AnnotationSource::Worktree(None)));
		assert_eq!(
			git::annotation_scope(&app, id, &Scope::Staged),
			Some(AnnotationSource::Worktree(Some(WorktreeSide::Staged))),
		);

		git::repo_mut(&mut app, id).unwrap().sel =
			Selection::Commits { ids: vec![head.clone()], anchor: head.clone() };
		assert_eq!(
			git::annotation_selection(&app, id),
			Some(AnnotationSource::Commit(head.as_str()))
		);
	}

	#[test]
	fn a_file_that_leaves_the_side_hands_its_place_to_the_next() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		let unstaged = |path: &str| Some((path.to_owned(), Scope::Unstaged));
		settle(&mut app, |app| shown(app, id) == unstaged("a.txt"));
		step_file(&mut app, id, 1);
		assert_eq!(shown(&app, id), unstaged("b.txt"));

		// Staged elsewhere, b leaves the unstaged side: c takes its place.
		git(dir.path(), &["add", "b.txt"]);
		let root = git::root(&app, id).expect("a repository");
		app.session.repos.refresh(&root);
		settle(&mut app, |app| shown(app, id) == unstaged("c.txt"));

		// Only the side is stepped through: past c is no file, though b is
		// staged.
		step_file(&mut app, id, 1);
		assert_eq!(shown(&app, id), unstaged("c.txt"));
		step_file(&mut app, id, -1);
		assert_eq!(shown(&app, id), unstaged("a.txt"));
	}

	/// Runs `code` with `cx` over `app` and `pane` set to `id`.
	fn lua(app: &mut Tern, id: u64, code: &str) {
		use crate::plugins::{cx::scoped, ops::Caller};

		let lua = mlua::Lua::new();
		scoped(&lua, app, &Caller::Plugin("probe".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.globals().set("pane", id)?;
			lua.load(code).exec()
		})
		.unwrap_or_else(|error| panic!("{error}"));
	}

	#[test]
	fn plugins_read_the_open_file_picked_lines_and_viewed_files() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		let root = git::root(&app, id).expect("a repository");
		std::fs::write(dir.path().join("a.txt"), "two\nthree\n").expect("write");
		app.session.repos.refresh(&root);
		settle(&mut app, |app| {
			git::repo(app, id)
				.and_then(|r| r.open.as_ref()?.doc.as_ref())
				.is_some_and(|d| {
					d.request.path == "a.txt"
						&& d
							.rows
							.iter()
							.any(|r| r.new.as_ref().is_some_and(|l| l.no == 2))
				})
		});
		toggle_read(&mut app, id, &["b.txt".to_owned()]);
		let rows = git::repo(&app, id)
			.and_then(|r| r.open.as_ref()?.doc.as_ref())
			.expect("a diff")
			.rows
			.len();
		let repo = app.session.repos.get_mut(&root).expect("a repository");
		repo.pick_row(0, false, false);
		repo.pick_row(rows - 1, true, false);
		app.render();
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			assert(r.repo ~= "")
			assert(r.source.kind == "worktree" and r.source.side == "unstaged")
			assert(r.path == "a.txt")
			assert(r.lines.side == "new" and r.lines.from == 1 and r.lines.to == 2)
			assert(r.lines.quote == "three")
			assert(#r.viewed == 1 and r.viewed[1] == "b.txt")
		"#,
		);

		// The next file has no picked lines of its own: the cursor's.
		step_file(&mut app, id, 1);
		settle(&mut app, |app| reads(app, id, "b.txt", &Scope::Unstaged));
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			assert(r.path == "b.txt")
			assert(r.lines.from == 1 and r.lines.to == 1, "the cursor's line")
			assert(r.lines.quote == (if r.lines.side == "old" then "one" else "two"))
		"#,
		);
	}

	/// Whether review `id` shows the loaded diff of `path` in `scope`.
	fn reads(app: &Tern, id: u64, path: &str, scope: &Scope) -> bool {
		git::repo(app, id)
			.and_then(|r| r.open.as_ref()?.doc.as_ref())
			.is_some_and(|d| d.request.path == path && d.request.scope == *scope)
			&& !diff::landing(app, id)
	}

	#[cfg(desktop)]
	#[test]
	fn quoted_plugin_notes_follow_the_nearest_line_until_it_is_gone() {
		let dir = tempfile::tempdir().unwrap();
		let mut app = reviewing_app(dir.path());
		let file = dir.path().join("a.txt");
		std::fs::write(&file, "start\nlock\nbefore\nlock\nafter\n").unwrap();
		let id = app
			.session
			.review_git(Place::local(dir.path().into()), None);
		let root = git::root(&app, id).unwrap();
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Unstaged));
		lua(
			&mut app,
			id,
			r#"
			assert(cx.git:annotate(pane, {notes = {
				{id = "check", path = "a.txt", side = "new", from = 3, to = 4,
				 quote = "lock", text = "Check this.", tone = "success"},
			}, files = {["a.txt"] = {badge = "1", tone = "warning"}}}))
		"#,
		);
		let check = |app: &mut Tern, start, end, stale| {
			app.render();
			// Let the window bind the virtual rows requested during layout.
			stencil_window::update(app, 0.0);
			let lines = app.ui.query_all(".kd-ap-lines").unwrap();
			assert_eq!(lines.len(), 1);
			assert_eq!(app.ui.text_content(lines[0]), reviews::Lines::lines_label(start, end));
			assert_eq!(!app.ui.query_all(".kd-ap-text .kd-no").unwrap().is_empty(), stale);
		};
		check(&mut app, 3, 4, false);
		assert!(!app.ui.query_all(".kd-ap-text.ok").unwrap().is_empty());
		assert!(!app.ui.query_all(".ki-badge.warn").unwrap().is_empty());

		let rewrite = |app: &mut Tern, text: &str| {
			std::fs::write(&file, text).unwrap();
			app.session.repos.refresh(&root);
			settle(app, |app| {
				git::repo(app, id)
					.and_then(|r| r.open.as_ref()?.doc.as_ref())
					.is_some_and(|doc| {
						doc.rows
							.iter()
							.filter_map(|r| r.new.as_ref().map(|l| l.text.as_str()))
							.eq(text.lines())
					})
			});
		};
		// The first "lock" is farther away than the second.
		rewrite(&mut app, "start\nlock\ninserted\nbefore\nlock\nafter\n");
		check(&mut app, 4, 5, false);
		rewrite(&mut app, "start\nnext\nbefore\nreplacement\nafter\n");
		check(&mut app, 3, 4, true);
	}

	#[test]
	fn plugins_read_no_lines_from_a_file_without_a_text_diff() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		std::fs::write(dir.path().join("a.txt"), b"\0\x01\x02").expect("write");
		let root = git::root(&app, id).expect("a repository");
		app.session.repos.refresh(&root);
		settle(&mut app, |app| {
			git::repo(app, id)
				.and_then(|r| r.open.as_ref()?.doc.as_ref())
				.is_some_and(|d| d.request.path == "a.txt" && d.binary)
		});
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			assert(r.path == "a.txt" and r.lines == nil)
		"#,
		);
	}

	#[test]
	fn plugins_read_no_lines_from_a_rendered_markdown_diff() {
		let dir = tempfile::tempdir().expect("a directory");
		let mut app = reviewing_app(dir.path());
		std::fs::write(dir.path().join("a.md"), "# One\n\nText.\n").expect("write");
		app.session.settings.git.diff_markdown_rendered = true;
		let id = open_review(&mut app);
		let start = Instant::now();
		while !(diff::rendered::shown(&app, id) && diff::target(&app, id).is_some()) {
			assert!(start.elapsed() < Duration::from_secs(20), "the diff did not render");
			std::thread::sleep(Duration::from_millis(10));
			app.poll();
			app.render();
			app.ui.update(0.0);
		}
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			assert(r.path == "a.md" and r.lines == nil, "the rows' cursor is hidden")
		"#,
		);

		app.session.settings.git.diff_markdown_rendered = false;
		app.render();
		settle(&mut app, |app| !diff::rendered::shown(app, id));
		lua(&mut app, id, "assert(cx.git:review(pane).lines.from == 1)");
	}

	#[test]
	fn enter_clicks_the_plugin_note_the_line_cursor_is_on() {
		let dir = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		load_entry(
			&mut app,
			probe.path(),
			"probe",
			r#"
			heard = {}
			tern.on("annotation", function(ev)
				table.insert(heard, `{ev.id} {ev.act} {ev.path}`)
				return true
			end)
		"#,
		);
		settle(&mut app, |app| {
			reads(app, id, "a.txt", &Scope::Unstaged) && diff::target(app, id).is_some()
		});
		app.ui.update(0.0);
		let enter = |app: &mut Tern| {
			app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
				key:      stencil_ui::Key::Enter,
				mods:     Default::default(),
				repeat:   false,
				physical: Default::default(),
			});
			app.drain_deferred();
		};
		lua(
			&mut app,
			id,
			r#"
			assert(cx.git:annotate(pane, {notes = {
				{id = "late", path = "a.txt", side = "new", to = 1, text = "Check this."},
			}}))
		"#,
		);
		app.render();
		app.ui.update(0.0);
		diff::focus(&mut app, id);
		enter(&mut app);
		assert_eq!(plugin_strings(&app, "heard"), [""; 0], "the cursor is on code");

		// Rows of a note hold no line.
		while diff::target(&app, id).is_some() {
			step_line(&mut app, id, 1);
		}
		assert_eq!(shown(&app, id).map(|(path, _)| path).as_deref(), Some("a.txt"));
		enter(&mut app);
		assert_eq!(plugin_strings(&app, "heard"), ["late click a.txt"]);

		// A note put before it does not take the cursor.
		lua(
			&mut app,
			id,
			r#"
			local function note(id)
				return {id = id, path = "a.txt", side = "new", to = 1, text = "Check this."}
			end
			assert(cx.git:annotate(pane, {notes = {note("first"), note("late")}}))
		"#,
		);
		app.render();
		enter(&mut app);
		assert_eq!(plugin_strings(&app, "heard"), ["late click a.txt"; 2]);

		// Without its note the cursor is back on the line.
		lua(&mut app, id, "assert(cx.git:annotate(pane, {}))");
		app.render();
		assert_eq!(diff::target(&app, id).map(|l| l.start), Some(1));
	}

	#[test]
	fn plugins_read_no_lines_from_a_files_history() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Unstaged));
		let root = git::root(&app, id).expect("a repository");
		let repo = app.session.repos.get_mut(&root).expect("a repository");
		repo.set_mode(OpenMode::History);
		let commits = |app: &Tern| {
			let open = git::repo(app, id)?.open.as_ref()?;
			open.history.as_ref()?.first().map(|c| c.id.clone())
		};
		settle(&mut app, |app| commits(app).is_some());
		let commit = commits(&app).expect("a commit");
		let repo = app.session.repos.get_mut(&root).expect("a repository");
		repo.pick_history(&commit);
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Commit(commit.clone())));
		let repo = app.session.repos.get_mut(&root).expect("a repository");
		let rows = repo
			.open
			.as_ref()
			.and_then(|o| o.doc.as_ref())
			.expect("a diff")
			.rows
			.len();
		repo.pick_row(0, false, false);
		repo.pick_row(rows - 1, true, false);
		app.render();
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			assert(r.source.kind == "worktree" and r.path == "a.txt")
			assert(r.lines == nil, "a commit's lines are not the review's")
		"#,
		);
	}

	#[test]
	fn plugins_read_the_file_and_lines_of_the_source_they_are_told() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		let root = git::root(&app, id).expect("a repository");
		git(dir.path(), &["checkout", "-q", "-b", "feature"]);
		git(dir.path(), &["commit", "-q", "-am", "edit"]);
		std::fs::write(dir.path().join("a.txt"), "three\n").expect("write");
		app.session.repos.refresh(&root);
		settle(&mut app, |app| {
			reads(app, id, "a.txt", &Scope::Unstaged)
				&& diff::target(app, id).is_some()
				&& files_of(app, id).len() == 1
		});

		let branch =
			ReviewSource::Branch { tip: String::from("feature"), base: Some(String::from("main")) };
		set_source(&mut app, id, Some(branch));
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			local s = r.source
			assert(s.kind == "branch" and s.tip == "feature" and s.base == "main" and s.side == nil)
			assert(r.path == nil and r.lines == nil, "the branch is not read yet")
			assert(cx.git:review(999999) == nil, "no such pane")
		"#,
		);
		settle(&mut app, |app| {
			let scope = shown(app, id).map(|(_, scope)| scope);
			scope.is_some_and(|scope| {
				matches!(scope, Scope::Compare { .. }) && reads(app, id, "a.txt", &scope)
			})
		});
		lua(
			&mut app,
			id,
			r#"
			local r = cx.git:review(pane)
			assert(r.source.kind == "branch" and r.path == "a.txt")
			assert(r.lines.from == 1 and r.lines.to == 1)
			assert(r.lines.quote == (if r.lines.side == "old" then "one" else "two"))
		"#,
		);

		let plain = app
			.session
			.new_git(root, crate::session::file::Where::Beside);
		lua(&mut app, plain, r#"assert(cx.git:review(pane) == nil, "not a review")"#);
	}

	#[test]
	fn a_key_the_user_gives_a_plugin_command_comes_before_the_file_list() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		settle(&mut app, |app| shown(app, id).is_some());
		let plugin = tempfile::tempdir().expect("a directory");
		crate::plugins::load_entry(
			&mut app,
			plugin.path(),
			"probe",
			r#"
			local tern = require("tern")
			tern.command({id = "mark", title = "Mark", block = "git",
				run = function(cx) cx:toast("info", "marked") end})
		"#,
		);
		assert!(crate::view::git::inspector::focus(&mut app, id));
		let list = app.ui.focused().expect("the file list");
		assert!(app.ui.has_class(list, "ki-list"));
		let press = |app: &mut Tern| {
			crate::view::keys::apply(app);
			app.render();
			crate::view::keys::publish(app);
			app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
				key:      stencil_ui::Key::Char('j'),
				mods:     stencil_ui::Modifiers::default(),
				repeat:   false,
				physical: Default::default(),
			});
			app.drain_deferred();
			app.render();
			let ui = &app.ui;
			ui.children(ui.body())
				.iter()
				.any(|&node| ui.has_class(node, "toast") && ui.text_content(node) == "marked")
		};
		assert!(!press(&mut app), "J is the list's");
		app.session
			.settings
			.keybinds
			.insert("j".into(), crate::settings::Binding::One("plugin.probe.mark".into()));
		app.ui.focus(list);
		assert!(press(&mut app), "the user's choice comes first");
	}

	#[test]
	fn a_branch_review_reads_its_files_since_its_base() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		let root = git::root(&app, id).expect("a repository");
		// The edits go into a commit of a branch off main.
		git(dir.path(), &["checkout", "-q", "-b", "feature"]);
		git(dir.path(), &["commit", "-q", "-am", "edit"]);
		app.session.repos.refresh(&root);
		let branch = ReviewSource::Branch { tip: String::from("feature"), base: None };
		set_source(&mut app, id, Some(branch));
		settle(&mut app, |app| {
			shown(app, id)
				.is_some_and(|(path, scope)| path == "a.txt" && matches!(scope, Scope::Compare { .. }))
		});
		let files: Vec<String> = files_of(&app, id).into_iter().map(|f| f.path).collect();
		assert_eq!(files, ["a.txt", "b.txt", "c.txt"]);
		step_file(&mut app, id, 1);
		assert_eq!(shown(&app, id).map(|(path, _)| path).as_deref(), Some("b.txt"));
	}

	/// Marking a file reviewed rebuilds the sheet; its list stays where it
	/// was scrolled.
	#[test]
	fn marking_a_file_reviewed_keeps_the_scroll() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		for i in 0..80 {
			std::fs::write(dir.path().join(format!("f{i:02}.txt")), "x\n").expect("write");
		}
		let root = git::root(&app, id).expect("a repository");
		app.session.repos.refresh(&root);
		settle(&mut app, |app| files_of(app, id).len() == 83 && shown(app, id).is_some());
		app.render();
		let scroll = git::view(&app, id)
			.expect("the block")
			.inspector
			.panel
			.lists
			.scroll;
		app.ui
			.scroll_to(scroll, 0.0, 600.0, stencil_ui::ScrollBehavior::Instant);
		app.render();
		assert_eq!(app.ui.node(scroll).scroll[1], 600.0, "the sheet scrolls");

		toggle_read(&mut app, id, &["f40.txt".to_owned()]);
		app.render();
		assert_eq!(reviewed(&app, id, &Scope::Unstaged), ["f40.txt"]);
		assert_eq!(app.ui.node(scroll).scroll[1], 600.0);
	}

	#[test]
	fn a_reviewed_file_is_unmarked_once_it_changes_again() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		let unstaged = |path: &str| Some((path.to_owned(), Scope::Unstaged));
		settle(&mut app, |app| shown(app, id) == unstaged("a.txt"));
		let root = git::root(&app, id).expect("a repository");
		toggle_open_read(&mut app, id);
		assert_eq!(reviewed(&app, id, &Scope::Unstaged), ["a.txt"]);

		// Written again: another change to review.
		std::fs::write(dir.path().join("a.txt"), "three\n").expect("write");
		app.session.repos.refresh(&root);
		settle(&mut app, |app| reviewed(app, id, &Scope::Unstaged).is_empty());
		assert!(
			app.session
				.reviews
				.get(&root)
				.is_some_and(|n| n.read.is_empty()),
			"the stale mark is gone"
		);
	}

	/// Makes a plugin that writes down what a review shows on every
	/// `review_changed` the only one of `app`, listening from now on.
	fn listen(app: &mut Tern, dir: &Path) {
		load_entry(
			app,
			dir,
			"probe",
			r#"
			heard = {}
			tern.on("review_changed", function(ev, cx)
				local r = cx.git:review(ev.pane)
				table.insert(heard, string.format("%d %s/%s %s %d", ev.pane, r.source.kind,
					r.source.side or "-", r.path or "-", #r.viewed))
			end)
		"#,
		);
		app.poll();
	}

	/// What [`listen`]'s plugin heard since `from`, once no more comes.
	fn heard(app: &mut Tern, from: usize) -> Vec<String> {
		for _ in 0..10 {
			std::thread::sleep(Duration::from_millis(10));
			app.poll();
			app.render();
		}
		app.poll();
		plugin_strings(app, "heard").split_off(from)
	}

	#[test]
	fn a_review_tells_plugins_when_it_shows_something_else() {
		let dir = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let mut app = reviewing_app(dir.path());
		// The branch adds d.txt; b.txt is staged, a.txt and c.txt are not.
		git(dir.path(), &["checkout", "-q", "-b", "feature"]);
		std::fs::write(dir.path().join("d.txt"), "one\n").expect("write");
		git(dir.path(), &["add", "d.txt"]);
		git(dir.path(), &["commit", "-q", "-m", "second"]);
		git(dir.path(), &["add", "b.txt"]);
		listen(&mut app, probe.path());

		let id = open_review(&mut app);
		settle(&mut app, |app| shown(app, id).is_some());
		let opened = heard(&mut app, 0);
		assert_eq!(opened.last(), Some(&format!("{id} worktree/unstaged a.txt 0")));

		let mut from = opened.len();
		let mut news = |app: &mut Tern| {
			let news = heard(app, from);
			from += news.len();
			news
		};
		step_file(&mut app, id, 1);
		assert_eq!(news(&mut app), [format!("{id} worktree/unstaged c.txt 0")]);
		toggle_open_read(&mut app, id);
		assert_eq!(news(&mut app), [format!("{id} worktree/unstaged c.txt 1")]);
		toggle_open_read(&mut app, id);
		assert_eq!(news(&mut app), [format!("{id} worktree/unstaged c.txt 0")]);
		set_side(&mut app, id, Side::Staged);
		assert_eq!(news(&mut app), [format!("{id} worktree/staged b.txt 0")]);

		let branch =
			ReviewSource::Branch { tip: String::from("feature"), base: Some(String::from("main")) };
		set_source(&mut app, id, Some(branch));
		app.poll();
		settle(&mut app, |app| {
			shown(app, id).is_some_and(|(_, scope)| matches!(scope, Scope::Compare { .. }))
		});
		assert_eq!(news(&mut app).last(), Some(&format!("{id} branch/- d.txt 0")));
	}

	#[test]
	fn a_review_stays_silent_for_the_cursor_and_picked_lines() {
		let dir = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		listen(&mut app, probe.path());
		settle(&mut app, |app| {
			reads(app, id, "a.txt", &Scope::Unstaged) && diff::target(app, id).is_some()
		});
		let from = heard(&mut app, 0).len();

		let cursor = diff::target(&app, id);
		step_line(&mut app, id, 1);
		assert_ne!(diff::target(&app, id), cursor, "the cursor moved");
		assert_eq!(shown(&app, id).map(|(path, _)| path).as_deref(), Some("a.txt"));
		let root = git::root(&app, id).expect("a repository");
		let repo = app.session.repos.get_mut(&root).expect("a repository");
		repo.pick_row(0, false, false);
		repo.pick_row(1, true, false);
		app.render();
		assert_eq!(heard(&mut app, from), [""; 0]);
	}

	#[test]
	fn a_plugin_that_starts_to_listen_hears_only_later_changes() {
		let dir = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Unstaged));
		listen(&mut app, probe.path());
		assert_eq!(heard(&mut app, 0), [""; 0]);
		step_file(&mut app, id, 1);
		assert_eq!(heard(&mut app, 0), [format!("{id} worktree/unstaged b.txt 0")]);
	}

	/// The change comes right after the command, with no poll between them.
	#[test]
	fn a_listener_a_command_adds_hears_the_very_next_change() {
		let dir = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Unstaged));
		load_entry(
			&mut app,
			probe.path(),
			"probe",
			r#"
			heard = {}
			tern.command({id = "listen", title = "Listen", run = function()
				tern.on("review_changed", function(ev, cx)
					table.insert(heard, tostring(#cx.git:review(ev.pane).viewed))
				end)
			end})
		"#,
		);
		assert!(run_action(&mut app, "plugin.probe.listen"));
		toggle_open_read(&mut app, id);
		assert_eq!(heard(&mut app, 0), ["1"]);
	}

	#[test]
	fn the_watch_reads_the_reviewed_files_again_only_when_they_can_differ() {
		let dir = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		settle(&mut app, |app| {
			reads(app, id, "a.txt", &Scope::Unstaged) && diff::target(app, id).is_some()
		});
		toggle_open_read(&mut app, id);
		let marked = watch(&app, &BTreeMap::new());
		assert_eq!(*marked[&id].shown.viewed, ["a.txt"]);

		step_line(&mut app, id, 1);
		let moved = watch(&app, &marked);
		assert!(Rc::ptr_eq(&moved[&id].shown.viewed, &marked[&id].shown.viewed), "read again");

		set_side(&mut app, id, Side::Staged);
		assert!(watch(&app, &moved)[&id].shown.viewed.is_empty(), "another side");
		set_side(&mut app, id, Side::Unstaged);
		toggle_read(&mut app, id, &["b.txt".to_owned()]);
		assert_eq!(*watch(&app, &moved)[&id].shown.viewed, ["a.txt", "b.txt"]);

		// An edit makes a mark stale: the snapshot moved, not the marks.
		let marked = watch(&app, &moved);
		std::fs::write(dir.path().join("a.txt"), "three\n").expect("write");
		let root = git::root(&app, id).expect("a repository");
		app.session
			.repos
			.get_mut(&root)
			.expect("a repository")
			.refresh();
		settle(&mut app, |app| *watch(app, &marked)[&id].shown.viewed == ["b.txt"]);
	}

	/// The changed review is in a hidden tab: those are compared too.
	#[test]
	fn changes_before_a_frame_are_one_event_per_review() {
		let dir = tempfile::tempdir().expect("a directory");
		let other = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let (mut app, _) = reviewing(dir.path());
		let id = app.session.keep_glimpse(Where::Tab).expect("the review");
		app.render();
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Unstaged));
		checkout(other.path());
		app.session.new_tab_in(other.path().to_path_buf());
		app.render();
		let beside = app
			.session
			.review_git(Place::local(other.path().to_path_buf()), None);
		app.render();
		settle(&mut app, |app| reads(app, beside, "a.txt", &Scope::Unstaged));
		listen(&mut app, probe.path());
		assert_eq!(heard(&mut app, 0), [""; 0]);

		toggle_read(&mut app, id, &["a.txt".to_owned()]);
		toggle_read(&mut app, id, &["b.txt".to_owned()]);
		assert_eq!(heard(&mut app, 0), [format!("{id} worktree/unstaged a.txt 2")]);
	}

	#[test]
	fn reviews_are_not_compared_while_no_plugin_listens() {
		let dir = tempfile::tempdir().expect("a directory");
		let probe = tempfile::tempdir().expect("a directory");
		let (mut app, id) = reviewing(dir.path());
		listen(&mut app, probe.path());
		assert!(watches_reviews(&app));
		// Its package is not installed, so reloading it only drops it.
		reload_one(&mut app, "probe");
		assert!(!watches_reviews(&app));
		settle(&mut app, |app| reads(app, id, "a.txt", &Scope::Unstaged));
		step_file(&mut app, id, 1);
		assert!(!watches_reviews(&app));
	}
}
