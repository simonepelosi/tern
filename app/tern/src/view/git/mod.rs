//! Git blocks: a repository's commit graph, commit inspector and diff
//! surface in a pane among the terminals, and the Files pane's Changes and
//! Refs tabs.
//!
//! A git block ([`GitBlock`](crate::session::git::GitBlock)) shows the
//! repository at its root: the graph ([`graph`]) with the inspector sheet
//! beside it ([`inspector`]: the selected commits, or the selected working
//! tree's staging and commit composer, [`changes`]) and the diff surface
//! expanded over the graph ([`diff`], the whole file at a revision in
//! [`editor`]), under its toolbar ([`toolbar`]: branch, fetch, pull, push,
//! stash, undo), a row across the top of the block. Back / forward
//! through selections and diffs is [`travel`], the commit peek [`peek`],
//! dragging refs onto each other [`refdrag`].
//!
//! A review ([`review`]) is a git block of its own kind: one side of the
//! working tree's changes, its diff surface beside that side's files, over
//! the tab as a glimpse (the Branch widget's click).
//!
//! Any other git block glimpsed over the tab (a click on a file in the
//! Changes tab with no git block in the tab) shows just its diff surface
//! while a file is open: no toolbar, no inspector ([`sync_layout`]); they
//! come back once the file closes or the glimpse is kept.
//!
//! The Files pane's Changes tab shows the working tree too ([`changes`]),
//! and the ref digest is its Refs tab ([`refs`]); both follow the focused
//! block's repository, else the focused pane's checkout
//! ([`focused_root`]). Form dialogs ([`dialog`]), context menus
//! ([`menus`]) and the palette's git rows ([`palette`]) act on a repository
//! ([`Origin`]).
//!
//! State: one [`RepoSession`] per repository in [`Session::repos`]
//! (shared by every block and tab showing it); each block's mounted view is
//! a [`GitView`] in the stage; what all of them share is [`Git`].
//!
//! Reads: the repositories on screen re-read their status as the window
//! takes focus, after a command finishes and every [`POLL_MS`] while it has
//! focus. The one holding the Files pane's root is the exception: the pane
//! lends it its `git status` runs, and its engine's watcher refreshes it on
//! every change ([`crate::filetree::lend`]), so focus and finished commands
//! go through that engine and the periodic poll only fills a
//! [`WATCHED_POLL`] silence. The others on this machine get a file watch of
//! their own where one sees every change ([`crate::gitwatch`]): a change
//! refreshes them ([`refresh_changed`]), and they too are polled only after
//! a [`WATCHED_POLL`] silence.
//!
//! Keyboard: a block's commit list is its focus home ([`focus`]); the
//! graph's, inspector's and file lists' keys are in their modules, the
//! window-level git keys in `view/keys/git.rs`. Transients (dialogs, the
//! peek, menus) return focus where they found it
//! ([`return_focus`](super::stage::return_focus)).
//!
//! [`Session::repos`]: crate::session::Session::repos

pub mod avatar;
pub mod changes;
mod code;
pub mod dialog;
pub mod diff;
pub mod editor;
pub mod fmt;
mod fold;
mod folders;
pub mod graph;
pub mod inspector;
pub mod menus;
pub mod merge;
pub mod pages;
pub mod palette;
pub(in crate::view) mod patch_view;
pub mod pathpick;
pub mod peek;
pub mod prompt;
pub mod rebase;
mod ref_label;
pub mod refdrag;
pub mod refs;
pub mod review;
#[cfg(native)]
mod roots;
pub mod toolbar;
pub mod travel;

#[cfg(native)]
use std::cell::RefCell;
use std::{fmt::Write as _, time::Duration};

use stencil_git::{
	model::{Oid, PullMode, Scope},
	notes::Notes,
	ops::{Op, Outcome, StashVerb},
	repo::{RepoSession, Selection},
	repos::{Located, Opening, Place},
	settings::GitSettings,
};
use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_kit::{Empty, Theme, ToastLevel};
use stencil_math::Vec2;
use stencil_ui::{Document, NodeId, ScrollBehavior, Sheet, TimerId, css::Length, sheet, ui};
use tern_icons::Icon;
use web_time::Instant;

use super::{
	Tern,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
};
use crate::{
	plugins::GitInput,
	session::{Pane, Toast, git::annotations::Source},
};

const PANE: Sheet = sheet!("../../../styles/git.css");
const GRAPH: Sheet = sheet!("../../../styles/git-graph.css");
const REBASE: Sheet = sheet!("../../../styles/git-rebase.css");
const INSPECTOR: Sheet = sheet!("../../../styles/git-inspector.css");
const CODE: Sheet = sheet!("../../../styles/git-code.css");
const DIFF: Sheet = sheet!("../../../styles/git-diff.css", rail);
const MERGE: Sheet = sheet!("../../../styles/git-merge.css");
const REFS: Sheet = sheet!("../../../styles/git-refs.css");
pub(in crate::view) const DIALOG: Sheet = sheet!("../../../styles/git-dialog.css");
pub(in crate::view) const PREFS: Sheet = sheet!("../../../styles/git-prefs.css");
const PHONE: Sheet = sheet!("../../../styles/git-phone.css");
const REPO_PHONE: Sheet = sheet!("../../../styles/git-repo-phone.css");
const PHONE_SKINS: &[Sheet] = &[PHONE, REPO_PHONE, CODE];

/// Narrowest inspector (px).
const INSPECTOR_MIN: f32 = 280.0;
/// Widest inspector as a fraction of the block.
const INSPECTOR_MAX: f32 = 0.6;
/// Shortest bottom-docked inspector (px).
const INSPECTOR_MIN_H: f32 = 220.0;
/// Tallest bottom-docked inspector as a fraction of the block.
const INSPECTOR_MAX_H: f32 = 0.7;
/// How often the repositories on screen re-read their status while the
/// window has focus (ms), at the most: a repository whose refresh is
/// unanswered, or still resting after a slow one
/// ([`stencil_git::repo::POLL_REST`]), sits a tick out.
const POLL_MS: f64 = 2500.0;
/// How long after its last status read a watched repository (the one the
/// Files pane lends its runs to, [`crate::filetree::lend`], or one with a
/// watch of its own, [`crate::gitwatch`]) is polled anyway: a watch misses
/// the change counts of its ovnfs checkouts elsewhere.
const WATCHED_POLL: Duration = Duration::from_secs(30);
/// How soon a watched repository that changed while its last refresh still
/// rested is looked at again (ms).
#[cfg(native)]
const WATCH_RETRY_MS: f64 = 250.0;
/// How often the auto-fetch clocks are checked (ms).
const AUTO_FETCH_CHECK_MS: f64 = 30_000.0;
/// Rapid key-step window (ms): commit steps arriving faster than this (or as
/// host auto-repeats) defer heavy commit-detail RPCs until key release.
const NAV_DEFER_WINDOW_MS: f64 = 80.0;
/// Fallback delay (ms) to flush a deferred commit-detail fetch if a keyup is
/// missed (e.g. window loses focus while a key is held).
const NAV_FLUSH_DELAY_MS: f64 = 120.0;

/// What every git block and the Files tabs share.
#[derive(Default)]
pub struct Git {
	/// Author pictures.
	pub avatars:          avatar::Avatars,
	/// The open form dialog.
	pub dialog:           dialog::Dialog,
	/// The open commit peek.
	pub peek:             peek::PeekView,
	/// A branch or tag being pressed or dragged.
	pub drag:             Option<refdrag::RefDrag>,
	/// A ref drag just ended (swallows the click that follows).
	pub dragged:          bool,
	/// The Files pane's Changes tab.
	pub changes:          changes::Changes,
	/// The Files pane's Refs tab.
	pub refs:             refs::Refs,
	/// A [`GitTimer::Watched`] is on its way.
	#[cfg(native)]
	watch_retry:          bool,
	/// The [`focused_root`] lookup in a local pane's directory.
	#[cfg(native)]
	root:                 RefCell<roots::Lookup>,
	/// Phone merges and branch deletes waiting to land, each then offering
	/// its Undo toast ([`run_undoable`]).
	undoable:             Vec<Undoable>,
	/// The phone's folder picker sheet, while open.
	folders:              Option<folders::Folders>,
	/// Pending periodic status poll timer, armed only while focused with
	/// visible repositories on screen.
	poll_timer:           Option<TimerId>,
	/// Pending auto-fetch check timer, armed only while auto-fetch is enabled
	/// and at least one repository or local fast-forward target exists.
	fetch_timer:          Option<TimerId>,
	/// Whether the window was occluded on the last [`sync_timers`].
	hidden:               bool,
	/// Command-palette frecency scores (frequency + exponential recency decay).
	pub frecency:         palette::Frecency,
	/// Document time (`ui.now`, ms) of the last keyboard commit-step action.
	nav_step_at:          f64,
	/// Generation counter for the fallback detail-flush timer.
	nav_flush_gen:        u64,
	/// Pending fallback detail-flush timer (cancelled on next step or flush).
	nav_flush_timer:      Option<TimerId>,
	/// Repository currently holding a deferred commit-detail fetch.
	nav_deferred:         Option<Place>,
	/// Git block IDs visible on the previous [`Reaction::react`] pass (used to
	/// close floating popovers when a block transitions visible -> hidden).
	visible_blocks:       Vec<u64>,
	/// Pending commit OID to inspect on a git block once its navigated
	/// repository finishes opening (e.g. `Open Implied Commit` on a submodule).
	pending_inspect:      HashMap<u64, Oid>,
	/// Observed branch pushes waiting to succeed before opening a PR URL.
	pending_pr_opens:     Vec<(OpResultRx, String)>,
	/// Observed pulls waiting to succeed before retrying a rejected push.
	pending_push_retries: Vec<PendingPushRetry>,
	/// Detached external merge tool processes waiting to finish.
	pending_merge_tools:  Vec<PendingMergeTool>,
	/// What external diff tools still open say when they fail.
	pending_diff_tools:   Vec<flume::Receiver<String>>,
}

/// Channel delivering the result of an observed git operation.
type OpResultRx = flume::Receiver<Result<String, String>>;

/// Pull-then-retry-push continuation waiting for an observed pull to finish,
/// with the branch it pushes.
type PendingPushRetry = (Origin, OpResultRx, Op, Option<String>);

/// Detached external merge tool process waiting to finish.
type PendingMergeTool = (Place, String, flume::Receiver<Result<Outcome, String>>);

impl Git {
	/// Whether a commit-detail fetch was deferred during rapid graph stepping.
	#[must_use]
	pub const fn has_deferred_detail(&self) -> bool {
		self.nav_deferred.is_some()
	}
}

/// An operation [`run_undoable`] started, until it lands.
struct Undoable {
	/// Its repository.
	root:     Place,
	/// Answers when it finished ([`RepoSession::run_observed`]).
	done:     flume::Receiver<Result<String, String>>,
	/// The toast's text once it succeeded (`Merged x into main`); `None`:
	/// the Undo itself, which offers nothing.
	text:     Option<String>,
	/// Its job's ticket: it lands once a snapshot read after it applied
	/// ([`RepoSession::read_after`]).
	ticket:   u64,
	/// Its undo journal's length then: the record it makes goes there.
	depth:    usize,
	/// It finished; it lands once the refresh after it applied too.
	answered: bool,
}

/// Where a git block's parts mount.
#[derive(Clone, Copy, Debug, Default)]
pub struct Regions {
	/// `.gb`: the block body's content.
	pub root:      NodeId,
	/// `.gb-graph`: where the graph mounts.
	pub graph:     NodeId,
	/// `.gb-rebase`: where the interactive rebase panel mounts (over the graph).
	pub rebase:    NodeId,
	/// `.gb-surface`: where the diff surface mounts (over the graph).
	pub surface:   NodeId,
	/// `.gb-inspector`: the right sheet.
	pub inspector: NodeId,
}

/// The inspector grip being dragged: pointer coordinate and size at the press.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grip {
	/// Pointer x (Right dock) or y (Bottom dock) at the press.
	origin: f32,
	/// Inspector width or height at the press.
	size0:  f32,
	/// Whether dragging the bottom-docked horizontal splitter.
	bottom: bool,
}

/// One git block's mounted view.
pub struct GitView {
	/// The block (pane) id.
	pub id:         u64,
	/// The repository it shows (its host and root).
	pub root:       Place,
	/// Mount points.
	pub regions:    Regions,
	/// The commit graph.
	pub graph:      graph::Graph,
	/// The interactive rebase and cherry-pick panel.
	pub rebase:     rebase::RebasePanel,
	/// The inspector sheet.
	pub inspector:  inspector::Inspector,
	/// The diff surface.
	pub diff:       diff::Diff,
	/// The desktop 3-way merge conflict resolver.
	pub merge:      merge::MergeView,
	/// The whole file at a revision.
	pub editor:     editor::Editors,
	/// The back / forward swipe.
	pub travel:     travel::TravelView,
	/// A review's side, its sheet and the file it reads.
	pub review:     review::Review,
	/// Inline toolbar prompt queue (non-blocking branch/tag/rename prompts).
	pub prompts:    prompt::PromptQueue,
	/// 1000ms-delayed bottom activity bar for long-running operations.
	pub activity:   prompt::ActivityBar,
	/// Top toolbar cache.
	pub toolbar:    toolbar::Toolbar,
	/// The inspector grip being dragged.
	pub grip:       Option<Grip>,
	/// Cached WSL cross-filesystem warning for [`Self::root`], keyed by
	/// `stencil_i18n::revision()`.
	cross_fs_cache: Option<(u64, Option<String>)>,
	/// The repository's controls have mounted in the stage.
	mounted:        bool,
	/// The error the repository failed to open with, shown on the state
	/// card.
	failed:         Option<String>,
}

impl GitView {
	/// Why the repository could not open (the state card says so).
	pub fn failed(&self) -> Option<&str> {
		self.failed.as_deref()
	}
}

/// Which repository an action concerns and the git block it came from, if
/// any: menus, dialogs, palette rows and the Files tabs act on a
/// repository; only some need a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
	/// The repository (its host and root).
	pub root:  Place,
	/// The git block it came from.
	pub block: Option<u64>,
}

impl Origin {
	/// Git block `id`'s repository, from that block.
	pub fn block(app: &Tern, id: u64) -> Option<Self> {
		root(app, id).map(|root| Self { root, block: Some(id) })
	}

	/// The repository at `root`, from no block.
	pub const fn repo(root: Place) -> Self {
		Self { root, block: None }
	}

	/// The repository as a plugin's button there sees it.
	pub fn plugin_input(&self, app: &Tern) -> GitInput {
		GitInput {
			pane:  self.block,
			root:  self.root.root.to_string_lossy().into_owned(),
			host:  app
				.session
				.host(self.root.host)
				.map_or_default(|h| h.name.clone()),
			path:  None,
			lines: None,
		}
	}
}

/// A git block's parts borrowed at once, for code that renders.
pub struct Parts<'a> {
	/// The document.
	pub ui:       &'a mut Document,
	/// The block's view.
	pub view:     &'a mut GitView,
	/// Its repository, once open.
	pub repo:     Option<&'a mut RepoSession>,
	/// The notifications operations report to.
	pub notes:    &'a mut Notes,
	/// The git preferences.
	pub settings: &'a GitSettings,
	/// What every block shares.
	pub git:      &'a mut Git,
	/// The applied theme.
	pub theme:    Theme,
}

/// The git block's stage registration. A review that ends with the block
/// puts back the file its repository had open before it.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.git().is_some(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(tern_icons::Icon::Branch, "git");
		let id = cx.pane.id;
		let block = cx.pane.git().expect("a git block");
		let root = Place::new(crate::session::hosts::host_of(id), block.root.clone());
		Box::new(mount_block(cx.ui, cx.slots.body, id, root))
	},
	sync:    None,
	detach:  Some(|app, id| {
		rebase::cancel_drag(app, id);
		app.git.pending_inspect.remove(&id);
		let root = view(app, id).map(|v| v.regions.root);
		peek::close_if_detached_or_under(app, root);
		graph::close_author_popover(app, id);
		graph::detach(app, id);
		merge::on_hide(app, id);
		if let Some(ending) = app.stage.registered::<GitView>(id).and_then(review::ending) {
			review::end(app, ending);
		}
	}),
	focus:   Some(focus),
	// Its file view fits as a file block's does.
	fit:     Some(|app, id| {
		let Tern { ui, stage, .. } = app;
		if let Some(git) = stage.registered_mut::<GitView>(id) {
			git.editor.fit(ui);
		}
	}),
	head:    None,
	phone:   None,
};

/// Mounts git block `id`'s skeleton into its pane `body`; the parts mount
/// when the repository opens.
fn mount_block(ui: &mut Document, body: NodeId, id: u64, root: Place) -> GitView {
	let _span = tracing::trace_span!("git_mount", id).entered();
	let root_node = ui!(retain ui, body => <div/>);
	let (regions, _) = block_frame(ui, root_node, id, Layout::default());
	ui.attach_component_sheets(root_node, "tn-git", &[
		PANE,
		GRAPH,
		REBASE,
		INSPECTOR,
		super::diff::SHEET,
		DIFF,
		super::comment::SHEET,
		MERGE,
		PHONE,
		REPO_PHONE,
		CODE,
	]);
	pages::install(ui, root_node, id);
	GitView {
		id,
		root,
		regions,
		graph: graph::Graph::default(),
		rebase: rebase::RebasePanel::default(),
		inspector: inspector::Inspector::default(),
		diff: diff::Diff::default(),
		merge: merge::MergeView::new(),
		editor: editor::Editors::default(),
		travel: travel::TravelView::default(),
		review: review::Review::default(),
		prompts: prompt::PromptQueue::default(),
		activity: prompt::ActivityBar::default(),
		toolbar: toolbar::Toolbar::default(),
		grip: None,
		cross_fs_cache: None,
		mounted: false,
		failed: None,
	}
}

/// Gives git block `id` the keys: its diff or commit list takes focus
/// unless a visible control in the block already holds it (the block's part of
/// [`stage::focus_grid`](super::stage::focus_grid)).
pub fn focus(app: &mut Tern, id: u64) {
	let Some(regions) = view(app, id).map(|v| &v.regions) else {
		return;
	};
	let phone = super::phone::on(app);
	let merge_open = !phone && repo(app, id).is_some_and(|r| r.merge.is_some());
	let open = merge_open || repo(app, id).is_some_and(|r| r.open.is_some());
	let rebasing = !phone && repo(app, id).is_some_and(|r| r.rebase.is_some());
	if app.ui.focused().is_some_and(|f| {
		app.ui.ancestors(f).any(|a| a == regions.root)
			&& !((open || rebasing) && app.ui.ancestors(f).any(|a| a == regions.graph))
	}) {
		return;
	}
	if review::is(app, id) {
		review::focus(app, id);
	} else if merge_open {
		merge::focus(app, id);
	} else if open {
		diff::focus(app, id);
	} else if rebasing {
		rebase::focus(app, id);
	} else {
		graph::focus(app, id);
	}
}

/// The control under a region that had focus before the region rebuilt
/// ([`keep`], [`refocus`]).
pub struct Kept {
	/// Its place among the region's focusables.
	index: usize,
	/// Its `aria-label`, else its text.
	name:  String,
}

/// The name [`refocus`] finds a control by again.
fn control_name(ui: &Document, node: NodeId) -> String {
	ui.attr(node, "aria-label")
		.and_then(|v| v.text().map(|t| t.into_owned()))
		.unwrap_or_else(|| ui.text_content(node))
}

/// Remembers the focused control under `region` (`None` when focus is
/// elsewhere), before `region` is cleared and rebuilt.
pub fn keep(ui: &mut Document, region: NodeId) -> Option<Kept> {
	let focused = ui.focused()?;
	if !ui.inclusive_ancestors(focused).any(|a| a == region) {
		return None;
	}
	let index = ui.tab_stops(region).iter().position(|&n| n == focused)?;
	Some(Kept { index, name: control_name(ui, focused) })
}

/// Puts focus back on the rebuilt `region`'s control `kept` was.
///
/// That is the one with its name, else the one at its place, so a control
/// that rebuilds its own row keeps the keyboard. The view stays put: the
/// user moved nothing (a tall list taking focus back would scroll to its
/// top).
pub fn refocus(ui: &mut Document, region: NodeId, kept: Option<Kept>) {
	let Some(kept) = kept else {
		return;
	};
	if ui
		.focused()
		.is_some_and(|f| ui.contains(f) && ui.is_attached(f))
	{
		return;
	}
	let all = ui.tab_stops(region);
	let same = all
		.iter()
		.copied()
		.find(|&n| control_name(ui, n) == kept.name);
	let near = all
		.get(kept.index.min(all.len().saturating_sub(1)))
		.copied();
	if let Some(node) = same.or(near) {
		ui.focus(node);
	}
}

/// A scroller's offset kept across a rebuild of its content: a layout
/// while the content is half built (a file list reading its zoom) clamps
/// the offset, so a sheet would jump to its top on every refresh.
pub struct KeptScroll {
	/// The scroller.
	node: NodeId,
	/// Its offset before the rebuild; the top for a new subject.
	at:   Vec2,
}

impl KeptScroll {
	/// Remembers where `node` is scrolled before its content is cleared;
	/// `moved` (a new subject) starts it at the top instead.
	pub fn new(ui: &Document, node: NodeId, moved: bool) -> Self {
		let at = if moved {
			Vec2::ZERO
		} else {
			ui.node(node).scroll
		};
		Self { node, at }
	}

	/// Scrolls the rebuilt content back where it was (as far as it still
	/// reaches).
	pub fn restore(self, ui: &mut Document) {
		let [left, top] = self.at.to_array();
		ui.scroll_to(self.node, left, top, ScrollBehavior::Instant);
	}
}

/// Repository clocks follow the window's stage, not one particular tab.
#[derive(Clone, Copy)]
enum GitTimer {
	Poll,
	AutoFetch,
	/// Flushes a deferred commit-detail fetch if generation matches.
	FlushDetail(u64),
	/// A watched repository changed while its last refresh rested.
	#[cfg(native)]
	Watched,
}

/// Installs the window-wide repository owner. Files tabs mount with the
/// Files pane; transient surfaces mount when opened.
pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.stage.root();
	reactive::install::<Git>(&mut app.ui, owner, ());
	app.subscribe(owner, &[Capability::Git, Capability::Files], poll);
	// The kit controls are hosts in their own right. Their Git rules are
	// scoped to the surrounding pane, inspector, peek or phone sheet.
	let mut skins = |host, sheets: &[Sheet]| {
		for sheet in sheets {
			let errors = app.ui.add_component_sheet(host, sheet);
			debug_assert!(errors.is_empty(), "{}: {errors:?}", sheet.name);
		}
	};
	skins("empty", &[PANE, GRAPH, INSPECTOR, super::diff::SHEET, DIFF, PHONE]);
	skins("segmented", &[PANE, INSPECTOR, super::diff::SHEET, DIFF, PHONE, REPO_PHONE]);
	skins("avatar", &[GRAPH, REBASE, REPO_PHONE]);
	skins("field", &[INSPECTOR, REBASE, PHONE]);
	refdrag::install(app);
	graph::install(app);
	app.ui.on_action::<GitTimer>(owner, |doc, act| {
		let act = *act;
		// Periodic: a poll's results arrive by the Git service, and a fetch
		// check renders itself.
		crate::view::defer_tracked(doc, move |app| match act {
			GitTimer::Poll => {
				app.git.poll_timer = None;
				if app.session.window_focused && !app.ui.occluded() {
					poll_shown(app);
				}
				sync_timers(app);
			},
			GitTimer::AutoFetch => {
				app.git.fetch_timer = None;
				let fetching = app.session.repos.auto_fetch();
				#[cfg(desktop)]
				app.session.fast_forward();
				if fetching {
					app.render();
				}
				sync_timers(app);
			},
			GitTimer::FlushDetail(seq) => {
				if seq == app.git.nav_flush_gen {
					app.git.nav_flush_timer = None;
					flush_deferred_detail(app);
				}
			},
			#[cfg(native)]
			GitTimer::Watched => {
				app.git.watch_retry = false;
				refresh_changed(app);
			},
		});
		true
	});
	sync_timers(app);
}

/// The visible git blocks, in mount order. Hidden tab views retain their
/// mounted state but perform no sync, layout or periodic work.
pub(super) fn blocks(app: &Tern) -> Vec<u64> {
	let visible = app.session.tab().map_or_default(|tab| tab.visible());
	app.stage
		.registered_entries::<GitView>()
		.filter_map(|(id, _)| visible.contains(&id).then_some(id))
		.collect()
}

/// Every mounted git block, in mount order, those of hidden tabs too.
pub(in crate::view::git) fn mounted(app: &Tern) -> Vec<u64> {
	app.stage.registered_ids::<crate::view::git::GitView>()
}

impl Reaction for Git {
	type Props = ();

	const PHASE: Phase = Phase::Details;

	fn react(app: &mut Tern, _: NodeId, (): &(), _: Change) {
		let _span = tracing::trace_span!("git_sync").entered();
		let visible = blocks(app);
		let prev_visible = std::mem::take(&mut app.git.visible_blocks);
		let mut any_hidden = false;
		for id in prev_visible {
			if !visible.contains(&id) {
				any_hidden = true;
				let root = view(app, id).map(|v| v.regions.root);
				peek::close_if_detached_or_under(app, root);
				graph::on_hide(app, id);
				merge::on_hide(app, id);
			}
		}
		if any_hidden {
			graph::close_ref_popover_every(app);
		}
		app.git.visible_blocks.clone_from(&visible);
		for &id in &visible {
			present_block(app, id);
		}
		changes::sync(app);
		changes::sync_peek(app);
		refs::sync(app);
		dialog::sync(app);
		if !dialog::is_open(app)
			&& let Some((place, prompt)) = app.session.repos.take_next_auth_prompt()
		{
			dialog::open(app, &Origin::repo(place), dialog::Form::AuthPrompt {
				op:     prompt.op,
				kind:   prompt.kind,
				detail: prompt.detail,
			});
		}
		if !dialog::is_open(app)
			&& let Some((place, rejected)) = app.session.repos.take_next_push_rejected()
		{
			prompt::open(
				app,
				&Origin::repo(place),
				prompt::PromptRequest::push_rejected(rejected.op, rejected.detail),
			);
		}
		avatar::sync(app);
		let mut active = sheet_roots(app, &visible);
		active.extend(visible.iter().filter_map(|&id| root(app, id)));
		active.sort();
		active.dedup();
		app.session.repos.set_active(&active);
		crate::filetree::lend::shown(&mut app.session, &active);
		#[cfg(native)]
		sync_watches(app, &active);
		// Hidden inspectors keep linked worktrees and composer drafts.
		let mut retained = sheet_roots(app, &mounted(app));
		retained.extend(super::prefs::git::retained_root(app));
		#[cfg(native)]
		retained.extend(app.opens.reviewing().cloned());
		app.session.retain_repos(&retained);
		sync_timers(app);
		#[cfg(native)]
		crate::plugins::reviews_rendered(app);
	}
}

fn present_block(app: &mut Tern, id: u64) {
	retarget(app, id);
	open_repo(app, id);
	if view(app, id).is_some_and(|v| v.failed.is_some()) {
		app.git.pending_inspect.remove(&id);
	} else if let Some(root) = root(app, id)
		&& app.session.repos.get(&root).is_some()
		&& let Some(oid) = app.git.pending_inspect.remove(&id)
	{
		app.session.repos.with(&root, |repo, _| repo.inspect(&oid));
	}
	let Some(block) = view(app, id) else {
		return;
	};
	let reviews = review::is(app, id);
	if !block.mounted && block.failed.is_none() {
		if let Some(view) = view_mut(app, id) {
			view.mounted = true;
		}
		if reviews {
			review::mount(app, id);
		} else {
			inspector::mount(app, id);
		}
		rebase::mount(app, id);
		diff::mount(app, id);
		merge::mount(app, id);
		travel::mount(app, id);
	}
	let Some(tools) = sync_layout(app, id) else {
		return;
	};
	pages::sync(app, id, tools);
	toolbar::sync(app, id, tools);
	prompt::sync_overlay(app, id, tools);
	// Reviews still need the graph's focus and history machinery.
	graph::sync(app, id);
	rebase::sync(app, id);
	// Before the diff: a review opens the file it shows next.
	if reviews {
		review::sync(app, id);
	} else {
		inspector::sync(app, id);
	}
	diff::sync(app, id);
	merge::sync(app, id);
	travel::sync(app, id);
}

/// The repositories the Files pane's Changes and Refs tabs and the
/// inspectors of `blocks` opened beside the blocks' own (a linked
/// worktree's working tree; roots as the repositories resolved them, which
/// may differ from the followed directory's spelling through symlinks).
fn sheet_roots(app: &Tern, blocks: &[u64]) -> Vec<Place> {
	let inspectors = blocks
		.iter()
		.filter_map(|&id| view(app, id)?.inspector.panel.root.clone());
	[&app.git.changes.panel.root, &app.git.refs.root]
		.into_iter()
		.flatten()
		.cloned()
		.chain(inspectors)
		.collect()
}

/// Mounts block `id`'s view afresh when its block went to another
/// repository ([`navigate`], [`back`], another window) since it mounted.
fn retarget(app: &mut Tern, id: u64) {
	let (Some(want), Some(old)) =
		(root(app, id), view(app, id).map(|v| (v.root.clone(), v.regions.root)))
	else {
		return;
	};
	if old.0 == want {
		return;
	}
	rebase::cancel_drag(app, id);
	let old = old.1;
	let Some(body) = app.ui.parent(old) else {
		return;
	};
	graph::close_author_popover(app, id);
	graph::detach(app, id);
	app.ui.remove(old);
	let fresh = mount_block(&mut app.ui, body, id, want);
	// First in the body: the cards and the veil stack over it.
	let first = app.ui.children(body).first().copied();
	app.ui.insert_before(body, fresh.regions.root, first);
	if let Some(view) = view_mut(app, id) {
		*view = fresh;
	}
}

/// Takes git block `id` to the repository at `root` (a linked worktree),
/// in place; its toolbar's Back returns.
pub fn navigate(app: &mut Tern, id: u64, root: &Place) {
	navigate_and_inspect(app, id, root, None);
}

/// Takes git block `id` to the repository at `root` in place, optionally
/// inspecting `commit` immediately or as soon as the repository finishes
/// opening at its canonical root.
pub fn navigate_and_inspect(app: &mut Tern, id: u64, root: &Place, commit: Option<Oid>) {
	let Ok(resolved) = block_root(app, root) else {
		return;
	};
	if let Some(origin) = Origin::block(app, id)
		&& origin.root != resolved
		&& editor::is_dirty(app, id)
		&& dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::OpenSubmodule {
			block:  id,
			place:  root.clone(),
			commit: commit.clone(),
		}) {
		return;
	}
	app.session.navigate_git(id, resolved.root.clone());
	app.session.focus(id);
	if let Some(oid) = commit {
		if app.session.repos.get(&resolved).is_some() {
			app.git.pending_inspect.remove(&id);
			app.session
				.repos
				.with(&resolved, |repo, _| repo.inspect(&oid));
		} else {
			app.git.pending_inspect.insert(id, oid);
		}
	} else {
		app.git.pending_inspect.remove(&id);
	}
	app.render();
}

/// Takes git block `id` back to the repository it showed before
/// [`navigate`].
pub fn back(app: &mut Tern, id: u64) {
	if let Some(origin) = Origin::block(app, id)
		&& editor::is_dirty(app, id)
		&& dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::GitBack { block: id })
	{
		return;
	}
	app.git.pending_inspect.remove(&id);
	app.session.git_back(id);
	app.render();
}

/// Where a block on `dir` goes: its repository's root once known, else
/// `dir` itself while its worktree is found (the block moves to the root
/// then, [`open_repo`]).
///
/// # Errors
/// `dir` is known not to be in a repository: why.
pub fn block_root(app: &mut Tern, dir: &Place) -> Result<Place, String> {
	match app.session.repos.open(dir) {
		Opening::Open(root) => Ok(root),
		Opening::Finding => Ok(dir.clone()),
		Opening::Failed(error) => Err(error),
	}
}

/// Opens block `id`'s repository in the session's repositories unless it
/// is open; a block opened on a directory inside a worktree, or spelled
/// through a symlink, moves to the worktree's root once it is found. A
/// failure stays on the block's card until the repositories look again
/// (its host's link came back or changed, the user asked again).
fn open_repo(app: &mut Tern, id: u64) {
	let Some(view) = view(app, id) else {
		return;
	};
	if app.session.repos.get(&view.root).is_some() {
		if view.failed.is_some()
			&& let Some(view) = view_mut(app, id)
		{
			view.failed = None;
		}
		return;
	}
	let root = view.root.clone();
	let failed = view.failed.clone();
	let opening = app.session.repos.open(&root);
	match &opening {
		Opening::Open(found) if *found != root => {
			app.session.resolve_git(id, found.root.clone());
			retarget(app, id);
		},
		Opening::Open(_) => {
			tracing::debug!(id, path = %root.root.display(), "repository attached to the git block");
		},
		Opening::Finding => {},
		Opening::Failed(error) if failed.as_ref() != Some(error) => {
			let path = root.root.display();
			tracing::warn!(id, path = %path, error = %error, "cannot attach the repository");
		},
		Opening::Failed(_) => {},
	}
	let error = match opening {
		Opening::Failed(error) => Some(error),
		Opening::Open(_) | Opening::Finding => None,
	};
	if failed != error
		&& let Some(view) = view_mut(app, id)
	{
		view.failed = error;
	}
}

#[derive(Default)]
struct Layout<'a> {
	reviews:   bool,
	only:      bool,
	inspector: bool,
	rebase:    bool,
	bottom:    bool,
	resizing:  bool,
	surface:   bool,
	activity:  Option<String>,
	cross_fs:  Option<String>,
	loading:   Option<String>,
	error:     Option<&'a str>,
	untrusted: Option<(Place, std::path::PathBuf)>,
}

/// Projects the block's layout and returns the toolbar parent for this pass.
fn sync_layout(app: &mut Tern, id: u64) -> Option<NodeId> {
	let _span = tracing::trace_span!("git_layout", id).entered();
	let phone = super::phone::on(app);
	let width = app.session.settings.git.inspector_width;
	let height = app.session.settings.git.inspector_height;
	let bottom = !phone
		&& app.session.settings.git.inspector_dock == stencil_git::settings::InspectorDock::Bottom;
	let now_ms = app.ui.now;
	let (
		root,
		wait_ms,
		activity,
		cross_fs,
		reviews,
		only,
		inspector,
		rebase,
		surface,
		loading,
		error,
		untrusted,
		mounted,
		resizing,
	) = {
		let Tern { session, stage, .. } = app;
		let view = stage.registered_mut::<GitView>(id)?;
		let repo = session.repos.get(&view.root);
		let reviews = session
			.pane(id)
			.and_then(Pane::git)
			.is_some_and(|g| g.review);
		let surface = repo.is_some_and(|r| r.open.is_some() || (!phone && r.merge.is_some()));
		let rebase = !phone && !reviews && !surface && repo.is_some_and(|r| r.rebase.is_some());
		// A glimpse showing a file shows the file alone.
		let only = surface && !reviews && session.is_glimpse(id);
		let inspector = reviews || (!only && repo.is_some_and(|r| r.sel != Selection::None));
		let (wait_ms, activity) = if phone {
			// Clear hover/visibility state on phone so a previously hovered
			// desktop bar cannot revive as a stuck ghost bar upon returning.
			view.activity.reset();
			(None, None)
		} else {
			let running_label = repo
				.and_then(|r| r.running.first())
				.map(|p| p.label.clone());
			let wait_ms = view.activity.sync(now_ms, running_label.as_deref());
			let activity = view.activity.visible.then(|| view.activity.label.clone());
			(wait_ms, activity)
		};
		let i18n_rev = stencil_i18n::revision();
		let cross_fs = match &view.cross_fs_cache {
			Some((rev, cached)) if *rev == i18n_rev => cached.clone(),
			_ => {
				let computed = if crate::session::hosts::on_this_machine(view.root.host) {
					stencil_git::diagnostics::wsl_cross_fs_warning(
						&view.root.root,
						stencil_git::diagnostics::is_wsl_env(),
					)
					.map(|w| w.detail)
				} else {
					None
				};
				view.cross_fs_cache = Some((i18n_rev, computed.clone()));
				computed
			},
		};
		let untrusted = view
			.failed()
			.and_then(|err| stencil_git::model::detect_untrusted_repo(err, &view.root.root))
			.map(|u| (view.root.clone(), u.path))
			.or_else(|| {
				repo
					.and_then(|r| r.untrusted.as_ref())
					.map(|u| (view.root.clone(), u.path.clone()))
			});
		let error = view
			.failed()
			.or_else(|| repo.and_then(|r| r.untrusted.as_ref().map(|u| u.message.as_str())))
			.map(str::to_owned);
		// Reviews have no graph and need the live working tree to pick a file.
		let loading =
			error.is_none() && repo.is_none_or(|r| if reviews { !r.ready } else { !r.has_snapshot() });
		let loading_path = loading.then(|| fmt::root(&view.root));
		let resizing = view.grip.is_some();
		(
			view.regions.root,
			wait_ms,
			activity,
			cross_fs,
			reviews,
			only,
			inspector,
			rebase,
			surface,
			loading_path,
			error,
			untrusted,
			view.mounted,
			resizing,
		)
	};
	if let Some(delay) = wait_ms {
		app.ui.after_for(root, delay, move |doc| {
			crate::view::defer(doc, move |app| {
				if let Some(v) = view_mut(app, id) {
					v.activity.timer_fired();
				}
				sync_layout(app, id);
			});
		});
	}
	app.ui.style(root).var("--insp", Length::Px(width));
	app.ui.style(root).var("--insp-h", Length::Px(height));
	let (_, tools) = block_frame(&mut app.ui, root, id, Layout {
		reviews,
		only,
		inspector,
		rebase,
		bottom: bottom && !reviews,
		resizing,
		surface,
		activity,
		cross_fs,
		loading,
		error: error.as_deref(),
		untrusted,
	});
	mounted.then_some(tools)
}

/// Only the independently mounted graph, surface and inspector need slots
/// outside the frame's projection. The loading and failure cards belong here.
fn block_frame(ui: &mut Document, root: NodeId, id: u64, layout: Layout<'_>) -> (Regions, NodeId) {
	// Irregular subject widths, as commit subjects are.
	const SKEL_WIDTHS: [f32; 12] =
		[62.0, 48.0, 71.0, 35.0, 58.0, 44.0, 66.0, 27.0, 53.0, 69.0, 40.0, 57.0];
	let mut tools = NodeId::default();
	let mut regions = Regions { root, ..Default::default() };
	ui!(patch ui, root =>
		<div class="gb" class:review={layout.reviews} class:surface-only={layout.only}
			class:insp-open={layout.inspector} class:insp-bottom={layout.bottom}
			class:resizing={layout.resizing} class:rebase-open={layout.rebase}
			class:surface-open={layout.surface}
			class:stated={layout.error.is_some()} class:loading={layout.loading.is_some()}>
			<div ref={&mut tools} class="gb-tools" role="toolbar" aria-label="Git"/>
			if let Some(warn) = &layout.cross_fs {
				<div class="gb-crossfs" role="status">
					<i:warn/>
					<span>{warn.as_str()}</span>
				</div>
			}
			<div class="gb-main">
				<section class="gb-center">
					<div ref={&mut regions.graph} class="gb-graph"/>
					<div ref={&mut regions.rebase} class="gb-rebase"/>
					<div ref={&mut regions.surface} class="gb-surface"/>
				</section>
				<div class="gb-grip" title={tr!("git.mod.drag_to_resize")}
					on:pointerdown={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
						let (x0, y0) = (ev.x, ev.y);
						ev.prevent();
						ev.stop();
						doc.set_pointer_capture(ev.current);
						doc.add_class(ev.current, "dragging");
						crate::view::defer(doc, move |app| grip_start(app, id, x0, y0));
					}}
					on:pointermove={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
						let (x, y) = (ev.x, ev.y);
						// Every hover moves here; the drag patches the frame itself.
						crate::view::defer_tracked(doc, move |app| grip_drag(app, id, x, y));
					}}
					on:pointerup={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
						let target = ev.current;
						crate::view::defer(doc, move |app| grip_end(app, id, target));
					}}/>
				<aside ref={&mut regions.inspector} class="gb-inspector"/>
			</div>
			if let Some(label) = &layout.activity {
				<div class="gb-activity" role="status" aria-live="polite"
					on:pointerenter={move |doc: &mut Document, _| {
						crate::view::defer(doc, move |app| {
							if let Some(v) = view_mut(app, id) {
								v.activity.set_hovered(true);
							}
						});
					}}
					on:pointerleave={move |doc: &mut Document, _| {
						crate::view::defer(doc, move |app| {
							if view_mut(app, id).is_some_and(|v| v.activity.set_hovered(false)) {
								sync_layout(app, id);
							}
						});
					}}>
					<span class="gb-act-lbl gb-working">{label.as_str()}</span>
				</div>
			}
			<div class="gb-state">
				if let Some(path) = layout.loading {
					<div class="gb-skel-path">{path}</div>
					for (i, w) in SKEL_WIDTHS.into_iter().enumerate(), key = i {
						<div class="gb-skel" style:--w={Length::Percent(w)}>
							<span class="sk-dot"/><span class="sk-bar"/><span class="sk-l"/>
						</div>
					}
				} else if let Some(error) = layout.error {
					<div class="gb-failed">
						if let Some((dir, safe_path)) = layout.untrusted {
							<Empty icon={tern_icons::Icon::ShieldAlert}
								title={tr!("git.mod.untrusted_repository")}
								body={error.to_owned()}
								skin={stencil_kit::EmptySkin {
									root: "gb-card",
									title: "gb-card-t",
									body: "gb-card-s",
									..Default::default()
								}}/>
							<div class="gb-failed-acts">
								<button class="btn sm accent" on:click={move |ui, _| {
									let dir = dir.clone();
									let safe_path = safe_path.clone();
									crate::view::defer(ui, move |app| {
										app.session.repos.trust_repository(&dir, safe_path, false);
										app.render();
									});
								}}>
									{tr!("git.dialog.trust_repository")}
								</button>
								<button class="btn sm" on:click={move |ui, _| {
									crate::view::defer(ui, move |app| {
										crate::view::guard::close(app, crate::view::guard::Target::Pane(id));
									});
								}}>
									{tr!("git.diff_head.close")}
								</button>
							</div>
						} else {
							<Empty title={cannot_open()} body={error.to_owned()}
								skin={stencil_kit::EmptySkin {
									root: "gb-card",
									title: "gb-card-t",
									body: "gb-card-s",
									..Default::default()
								}}/>
							// Without a pane header there is no other close control
							// on the block.
							<button class="btn sm" on:click={move |ui, _| {
								crate::view::defer(ui, move |app| {
									crate::view::guard::close(app, crate::view::guard::Target::Pane(id));
								});
							}}>
								{tr!("git.diff_head.close")}
							</button>
						}
					</div>
				}
			</div>
		</div>
	);
	(regions, tools)
}

/// Applies background results the views poll for (streamed diffs, media
/// viewers' sibling files, author pictures, undoable operations landing).
pub fn poll(app: &mut Tern) {
	let _span = tracing::trace_span!("git_poll").entered();
	#[cfg(native)]
	if app
		.git
		.root
		.get_mut()
		.poll(app.session.checkout_epoch(), Instant::now())
		&& (super::palette::is_open(app) || super::phone_search::is_open(app))
	{
		// The palette may have opened before its repository was known.
		palette::prepare(app);
	}
	for id in blocks(app) {
		diff::poll(app, id);
	}
	editor::poll(app);
	pathpick::poll(app);
	folders::poll(app);
	poll_undoable(app);
	poll_pr_opens(app);
	poll_push_retries(app);
	poll_merge_tools(app);
	poll_diff_tools(app);
	#[cfg(native)]
	refresh_changed(app);
	if app.git.avatars.poll(&mut app.ui, &app.session.repos) {
		app.render();
	}
}

/// Watches the repositories `shown` on this machine but the one the Files
/// pane lends its runs to, whose engine watches it ([`crate::gitwatch`]).
#[cfg(native)]
fn sync_watches(app: &mut Tern, shown: &[Place]) {
	use crate::session::hosts;

	let lent = crate::filetree::lend::lent_to(&app.session).cloned();
	let roots: Vec<Place> = shown
		.iter()
		.filter(|place| {
			place.host == hosts::LOCAL
				&& hosts::on_this_machine(place.host)
				&& lent.as_ref() != Some(*place)
		})
		.cloned()
		.collect();
	let wake = app.session.waker_for(Capability::Git);
	app.session.gitwatch.sync(&roots, &wake);
}

/// Refreshes the watched repositories that changed once their last refresh
/// rested ([`crate::gitwatch::Watches::due`]); looks again in
/// [`WATCH_RETRY_MS`] while one has not.
#[cfg(native)]
fn refresh_changed(app: &mut Tern) {
	let due = app.session.gitwatch.due(&app.session.repos, Instant::now());
	for root in &due {
		app.session.repos.refresh(root);
	}
	if app.session.gitwatch.waiting() && !app.git.watch_retry {
		app.git.watch_retry = true;
		let owner = app.stage.root();
		app.ui.after_for(owner, WATCH_RETRY_MS, move |doc| {
			doc.emit(owner, GitTimer::Watched);
		});
	}
}

/// Advances per-frame work (file view caret blink, media playback);
/// returns whether another frame is wanted.
pub fn tick(app: &mut Tern, now_ms: f64) -> bool {
	let _span = tracing::trace_span!("git_tick").entered();
	if app.git.hidden != app.ui.occluded() {
		sync_timers(app);
	}
	let mut more = false;
	for id in blocks(app) {
		more |= editor::tick(app, id, now_ms);
		more |= diff::media::tick(app, id, now_ms);
	}
	more
}

/// Before the window brings the native side in step: fits the diff
/// surfaces to their size.
pub fn host_sync(app: &mut Tern) {
	let _span = tracing::trace_span!("git_host_sync").entered();
	for id in blocks(app) {
		diff::refit(app, id);
	}
}

/// The theme changed: the graphs repaint their lanes.
pub fn theme_changed(app: &mut Tern) {
	let ids: Vec<_> = app.stage.registered_ids::<crate::view::git::GitView>();
	for id in ids {
		graph::theme_changed(app, id);
	}
}

/// The window gained or lost key focus: re-read the repositories on screen,
/// or cancel a ref drag.
pub fn window_focus(app: &mut Tern, focused: bool) {
	if focused {
		refresh_shown(app);
	} else {
		refdrag::cancel(app);
		for id in mounted(app) {
			rebase::cancel_drag(app, id);
		}
	}
	sync_timers(app);
}

/// The repositories the blocks, their inspectors and the Files tabs show.
fn shown_roots(app: &Tern) -> Vec<Place> {
	let visible = blocks(app);
	let mut roots: Vec<Place> = visible.iter().filter_map(|&id| root(app, id)).collect();
	roots.extend(sheet_roots(app, &visible));
	roots.sort();
	roots.dedup();
	roots
}

/// Re-reads the repositories on screen now, but the one the Files pane
/// lends its status runs to: the window's focus asks its engine, which
/// refreshes it ([`crate::filetree::refresh_status`]).
fn refresh_shown(app: &mut Tern) {
	let lent = crate::filetree::lend::lent_to(&app.session).cloned();
	for root in shown_roots(app) {
		if lent.as_ref() != Some(&root) {
			app.session.repos.refresh(&root);
		}
	}
}

/// Re-reads the repositories on screen a periodic poll may read now
/// ([`stencil_git::repo::RepoSession::poll_due`]); a watched one (lent to
/// the Files pane's engine, or with a watch of its own) only once
/// [`WATCHED_POLL`] passed without a read.
fn poll_shown(app: &mut Tern) {
	let now = Instant::now();
	let lent = crate::filetree::lend::lent_to(&app.session).cloned();
	for root in shown_roots(app) {
		let Some(repo) = app.session.repos.get(&root) else {
			continue;
		};
		#[cfg(native)]
		let watched = lent.as_ref() == Some(&root) || app.session.gitwatch.covers(&root);
		#[cfg(not(native))]
		let watched = lent.as_ref() == Some(&root);
		let unwatched = !watched
			|| repo
				.status_read()
				.at
				.is_none_or(|at| now.saturating_duration_since(at) >= WATCHED_POLL);
		if unwatched && repo.poll_due(now) {
			app.session.repos.refresh(&root);
		}
	}
}

/// Moves the commit selection by `delta` rows, deferring the heavy commit
/// detail fetch while keys repeat rapidly so selection highlighting stays
/// instant with zero input lag.
pub(in crate::view) fn step_commit(app: &mut Tern, origin: &Origin, delta: isize, repeat: bool) {
	if app
		.git
		.nav_deferred
		.as_ref()
		.is_some_and(|prev| prev != &origin.root)
	{
		flush_deferred_detail(app);
	}
	let now = app.ui.now;
	let rapid =
		repeat || (app.git.nav_step_at > 0.0 && now - app.git.nav_step_at < NAV_DEFER_WINDOW_MS);
	app.git.nav_step_at = now;
	if rapid {
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.step_deferred(delta));
		app.git.nav_deferred = Some(origin.root.clone());
		app.git.nav_flush_gen = app.git.nav_flush_gen.wrapping_add(1);
		let seq = app.git.nav_flush_gen;
		let owner = app.stage.root();
		if let Some(prev) = app.git.nav_flush_timer.take() {
			app.ui.cancel_timer_for(owner, prev);
		}
		let timer = app.ui.after_for(owner, NAV_FLUSH_DELAY_MS, move |doc| {
			doc.emit(owner, GitTimer::FlushDetail(seq));
		});
		app.git.nav_flush_timer = Some(timer);
	} else {
		app.git.nav_deferred = None;
		app.git.nav_flush_gen = app.git.nav_flush_gen.wrapping_add(1);
		if let Some(prev) = app.git.nav_flush_timer.take() {
			let owner = app.stage.root();
			app.ui.cancel_timer_for(owner, prev);
		}
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.step(delta));
	}
}

/// Flushes any commit-detail request deferred during rapid graph stepping
/// (called on keyup or fallback timer).
pub(in crate::view) fn flush_deferred_detail(app: &mut Tern) {
	if let Some(prev) = app.git.nav_flush_timer.take() {
		let owner = app.stage.root();
		app.ui.cancel_timer_for(owner, prev);
	}
	let Some(root) = app.git.nav_deferred.take() else {
		return;
	};
	app.git.nav_flush_gen = app.git.nav_flush_gen.wrapping_add(1);
	app.session
		.repos
		.with(&root, |repo, _| repo.flush_selection_detail());
	app.render();
}

/// Arms or cancels the periodic Git poll and auto-fetch timers so an idle,
/// blurred, occluded, or git-less window stays completely timer-free.
fn sync_timers(app: &mut Tern) {
	let owner = app.stage.root();
	let hidden = app.ui.occluded();
	app.git.hidden = hidden;
	let want_poll = app.session.window_focused && !hidden && !shown_roots(app).is_empty();
	if want_poll {
		if app.git.poll_timer.is_none() {
			app.git.poll_timer = Some(app.ui.after_for(owner, POLL_MS, move |doc| {
				doc.emit(owner, GitTimer::Poll);
			}));
		}
	} else if let Some(timer) = app.git.poll_timer.take() {
		app.ui.cancel_timer_for(owner, timer);
	}

	let git_settings = app.session.repos.settings();
	let has_repos = app.session.repos.roots().next().is_some();
	#[cfg(desktop)]
	let want_ff = git_settings.fast_forward_default && !app.session.panes.is_empty();
	#[cfg(not(desktop))]
	let want_ff = false;
	let want_fetch = git_settings.auto_fetch_minutes > 0 && (has_repos || want_ff);
	if want_fetch {
		if app.git.fetch_timer.is_none() {
			app.git.fetch_timer = Some(app.ui.after_for(owner, AUTO_FETCH_CHECK_MS, move |doc| {
				doc.emit(owner, GitTimer::AutoFetch);
			}));
		}
	} else if let Some(timer) = app.git.fetch_timer.take() {
		app.ui.cancel_timer_for(owner, timer);
	}
}

/// Starts dragging block `id`'s inspector grip.
fn grip_start(app: &mut Tern, id: u64, x0: f32, y0: f32) {
	let reviews = app
		.session
		.pane(id)
		.and_then(Pane::git)
		.is_some_and(|g| g.review);
	let bottom = !crate::view::phone::on(app)
		&& !reviews
		&& app.session.settings.git.inspector_dock == stencil_git::settings::InspectorDock::Bottom;
	let (origin, size0) = if bottom {
		(y0, app.session.settings.git.inspector_height)
	} else {
		(x0, app.session.settings.git.inspector_width)
	};
	let Some(view) = view_mut(app, id) else {
		return;
	};
	view.grip = Some(Grip { origin, size0, bottom });
	sync_layout(app, id);
}

/// Follows the pointer while block `id`'s grip is held.
fn grip_drag(app: &mut Tern, id: u64, x: f32, y: f32) {
	let Some(view) = view(app, id) else {
		return;
	};
	let (Some(Grip { origin, size0, bottom }), root) = (view.grip, view.regions.root) else {
		return;
	};
	let block = app.ui.rect_now(root).raw();
	if bottom {
		let max = (block.h * INSPECTOR_MAX_H).max(INSPECTOR_MIN_H);
		app.session.settings.git.inspector_height =
			(size0 + origin - y).clamp(INSPECTOR_MIN_H, max).round();
	} else {
		let max = (block.w * INSPECTOR_MAX).max(INSPECTOR_MIN);
		app.session.settings.git.inspector_width =
			(size0 + origin - x).clamp(INSPECTOR_MIN, max).round();
	}
	sync_layout(app, id);
}

/// Ends block `id`'s grip drag and keeps the width.
fn grip_end(app: &mut Tern, id: u64, target: NodeId) {
	if view_mut(app, id).and_then(|v| v.grip.take()).is_none() {
		return;
	}
	app.ui.remove_class(target, "dragging");
	app.session.save_settings();
	app.render();
}

/// Shows a git block on the focused pane's checkout (New git block): the
/// tab's block on it, else a new one beside.
///
/// Outside a checkout, or when it cannot open, a toast says why
/// ([`checkout`], [`refuse`]).
pub fn open(app: &mut Tern) {
	match checkout(app) {
		Some(Ok(root)) => {
			let id = block_for(app, &root).unwrap_or_else(|| app.session.open_git(root));
			app.session.focus(id);
		},
		Some(Err(error)) => refuse(app, error),
		None => return,
	}
	app.render();
}

/// The repository a block opened from the focused pane shows: a git
/// block's own, else the checkout the pane's directory is in, looked up
/// afresh (a checkout made outside Tern a moment ago is not reported
/// missing). On a remote host (the pane's, or the attached host its shell
/// reported its directory on) the checkout is found there: the pane's
/// directory stands in until its worktree's root is known. Asking again
/// looks again where an earlier answer failed. `None` without a focused
/// pane.
///
/// # Errors
/// The directory is not in a checkout, or its repository cannot open:
/// why, naming the directory looked in.
fn checkout(app: &mut Tern) -> Option<Result<Place, String>> {
	let pane = app.session.focused()?;
	let is_block = pane.git().is_some();
	let dir = if is_block {
		root(app, pane.id)
			.ok_or_else(|| tr!("git.mod.the_git_block_shows_no_repository").into_owned())
	} else {
		pane_dir(app)
	};
	Some(dir.and_then(|dir| {
		#[cfg(native)]
		let dir = if crate::session::hosts::on_this_machine(dir.host) && !is_block {
			// An explicit Open or Review must answer now, even when the last
			// negative lookup predates a `git init` in another window.
			let root = app
				.git
				.root
				.get_mut()
				.open(&dir.root, app.session.checkout_epoch());
			root.map(Place::local).ok_or_else(|| {
				tr!(
					"git.mod.value_is_not_inside_a_git",
					value = stencil_i18n::Arg::display(&dir.root.display())
				)
			})?
		} else {
			dir
		};
		app.session.repos.retry(&dir);
		block_root(app, &dir)
	}))
}

/// Says why no block opens on the focused pane's checkout ([`checkout`]'s
/// `error`): the phone's no-repository page, else a toast.
fn refuse(app: &mut Tern, error: String) {
	tracing::info!(error = %error, "no git block for the focused pane");
	if let Ok(dir) = pane_dir(app) {
		if let Some(untrusted) = stencil_git::model::detect_untrusted_repo(&error, &dir.root) {
			dialog::open(app, &Origin::repo(dir.clone()), dialog::Form::TrustRepo {
				dir,
				path: untrusted.path,
				open_block: true,
			});
			app.render();
			return;
		}
		if pages::no_repo(app, &dir) {
			app.render();
			return;
		}
	}
	app.session.out.toast(Toast {
		level: ToastLevel::Info,
		text:  cannot_open().into_owned(),
		sub:   error,
		pane:  None,
	});
}

/// The title of a git block, toast or tab that could not open its
/// repository (the reason says which directory, and why).
pub fn cannot_open() -> std::borrow::Cow<'static, str> {
	tr!("git.mod.cannot_open_the_repository")
}

/// Where the focused pane's directory is: on the pane's host, or, when its
/// shell reported a directory on another machine (OSC 7 over ssh), on the
/// attached host that machine is.
///
/// # Errors
/// That machine is not attached to Tern, or no pane has focus.
pub fn pane_dir(app: &Tern) -> Result<Place, String> {
	let pane = app
		.session
		.focused()
		.ok_or_else(|| tr!("git.mod.no_pane_has_focus").into_owned())?;
	Ok(Place::new(pane_host(app, pane)?, pane.dir.path.clone()))
}

/// The host of `pane`'s directory, as [`pane_dir`] finds it.
///
/// # Errors
/// The machine its shell reported is not attached to Tern.
pub(super) fn pane_host(app: &Tern, pane: &Pane) -> Result<crate::session::hosts::HostId, String> {
	use crate::session::hosts;

	let Some(name) = pane.dir.host.as_deref() else {
		return Ok(hosts::host_of(pane.id));
	};
	let attached = app.session.hosts();
	attached
		.iter()
		.find(|host| hosts::names_machine_of(attached, host.id, name))
		.map(|host| host.id)
		.ok_or_else(|| {
			tr!(
				"git.mod.unattached_host",
				path = stencil_i18n::Arg::display(&pane.dir.path.display()),
				host = name
			)
		})
}

/// Git block `id`'s view.
pub fn view(app: &Tern, id: u64) -> Option<&GitView> {
	app.stage.registered::<crate::view::git::GitView>(id)
}

/// Git block `id`'s view, mutably.
pub fn view_mut(app: &mut Tern, id: u64) -> Option<&mut GitView> {
	app.stage.registered_mut::<crate::view::git::GitView>(id)
}

/// The repository git block `id` shows: its root on the block's host.
pub fn root(app: &Tern, id: u64) -> Option<Place> {
	let block = app.session.pane(id)?.git()?;
	Some(Place::new(crate::session::hosts::host_of(id), block.root.clone()))
}

/// The repository git block `id` shows, once open.
pub fn repo(app: &Tern, id: u64) -> Option<&RepoSession> {
	app.session.repos.get(&root(app, id)?)
}

/// The source against which a plugin submission is checked. A review's
/// selection wins even while the old file remains open. Ordinary Git blocks
/// use the open file's home diff, then the inspector's selection.
pub(crate) fn annotation_selection(app: &Tern, id: u64) -> Option<Source<&str>> {
	let block = app.session.pane(id)?.git()?;
	if block.review {
		return Some(review::annotation_selection(app, id, block.source.as_ref()));
	}
	let repo = repo(app, id)?;
	if let Some(open) = &repo.open {
		return Source::from_scope(&open.home);
	}
	match &repo.sel {
		Selection::Wip => Some(Source::Worktree(None)),
		Selection::Commits { ids, .. } => match ids.as_slice() {
			[] => None,
			[commit] => Some(Source::Commit(commit)),
			[newest, .., oldest] => Some(Source::Range { oldest, newest }),
		},
		Selection::None | Selection::Worktree(_) => None,
	}
}

/// The source actually shown by an ordinary diff or file list with `scope`.
/// During a review switch an old scope may still be on screen; it must not
/// inherit guarded annotations from either selection. History diffs should
/// pass `None` to the annotation store instead of calling this helper.
pub(crate) fn annotation_scope<'a>(
	app: &'a Tern,
	id: u64,
	scope: &'a Scope,
) -> Option<Source<&'a str>> {
	let block = app.session.pane(id)?.git()?;
	if block.review {
		review::annotation_scope(app, id, block.source.as_ref(), scope)
	} else {
		Source::from_scope(scope)
	}
}

/// The repository git block `id` shows, mutably.
pub fn repo_mut(app: &mut Tern, id: u64) -> Option<&mut RepoSession> {
	let root = root(app, id)?;
	app.session.repos.get_mut(&root)
}

/// Runs `f` on git block `id`'s repository and the notifications.
pub fn with_repo(app: &mut Tern, id: u64, f: impl FnOnce(&mut RepoSession, &mut Notes)) {
	if let Some(root) = root(app, id) {
		app.session.repos.with(&root, f);
	}
}

/// Finds in block `id`'s open diff, else searches its graph.
pub fn find(app: &mut Tern, id: u64) {
	if repo(app, id).is_some_and(|r| r.open.is_some()) {
		diff::open_search(app, id);
	} else {
		with_repo(app, id, |repo, _| repo.open_search());
		app.render();
		graph::focus_search(app, id);
	}
}

/// The phone's levels above where git block `id` is ([`super::phone_nav`]).
///
/// Root first: a selection (the inspector: the working tree's Changes or the
/// commits) lies over its segment (History or Refs) and the pages it was
/// pushed from ([`pages::levels`]: a branch page, a commit whose parent it
/// is, a range), the file open on the diff surface over that selection's
/// list, else over the History.
pub fn phone_crumbs(app: &Tern, id: u64) -> Vec<super::phone_nav::Crumb> {
	let Some(repo) = repo(app, id) else {
		return Vec::new();
	};
	let picked = match &repo.sel {
		Selection::None => None,
		Selection::Wip | Selection::Worktree(_) => Some(tr!("git.mod.changes").into_owned()),
		Selection::Commits { ids, .. } => Some(match ids.as_slice() {
			[one] => stencil_git::model::short(one).to_owned(),
			many => tr!("git.mod.count_commits", count = many.len()),
		}),
	};
	let mut crumbs = pages::levels(app, id);
	if repo.open.is_some()
		&& let Some(list) = picked
	{
		crumbs.push(list);
	}
	crumbs
		.into_iter()
		.map(|label| super::phone_nav::Crumb { label })
		.collect()
}

/// Goes up `levels` of git block `id`'s [`phone_crumbs`]: closes the diff
/// surface, then goes back through the pages under it ([`pages::pop`]).
pub fn phone_pop(app: &mut Tern, id: u64, levels: usize) {
	let mut left = levels;
	with_repo(app, id, |repo, _| {
		if left > 0 && repo.open.is_some() {
			repo.close_file();
			left -= 1;
		}
	});
	pages::pop(app, id, left);
	app.render();
}

/// The phone's top bar title over git block `id`'s pushed pages, and the
/// line under it.
///
/// They are the working tree's Changes over its branch (`⎇ main ↑2`), or
/// a working-tree diff's file name (a tap on it opens the changed-files
/// sheet, [`phone_title_press`]) over its directory and place among its
/// side's files (`src/ · 1 of 3`). `None` elsewhere (the tab's title shows).
pub fn phone_title(app: &Tern, id: u64) -> Option<(String, String)> {
	let repo = repo(app, id)?;
	if let Some(open) = &repo.open {
		if !matches!(open.home, Scope::Staged | Scope::Unstaged) {
			return None;
		}
		let (dir, name) = fmt::split_path(&open.request.path);
		let staged = open.request.scope == Scope::Staged;
		let side = repo.snap.working.files.iter().filter(|f| {
			if staged {
				f.staged.is_some()
			} else {
				f.unstaged.is_some()
			}
		});
		let (mut at, mut of) = (0, 0);
		for f in side {
			of += 1;
			if f.path < open.request.path {
				at += 1;
			}
		}
		let dir = if dir.is_empty() { "./" } else { dir };
		let sub = if of > 0 {
			tr!("git.mod.dir_value_of_of", dir = dir, value = at + 1, of = of)
		} else {
			dir.to_owned()
		};
		return Some((name.to_owned(), sub));
	}
	matches!(repo.sel, Selection::Wip | Selection::Worktree(_))
		.then(|| (tr!("git.mod.changes").into_owned(), branch_line(repo)))
}

/// A tap on the top bar's title over git block `id`: over a working-tree
/// diff it opens the changed-files sheet; false elsewhere.
pub fn phone_title_press(app: &mut Tern, id: u64) -> bool {
	let diffing = repo(app, id)
		.and_then(|r| r.open.as_ref())
		.is_some_and(|o| matches!(o.home, Scope::Staged | Scope::Unstaged));
	if diffing {
		diff::files_sheet(app, id);
	}
	diffing
}

/// `⎇ main ↑2 ↓1`: the checked-out branch (or the detached commit) and how
/// far it is from its upstream.
pub fn branch_line(repo: &RepoSession) -> String {
	let snap = &repo.snap;
	let Some(name) = snap.head.branch() else {
		return format!(
			"⎇ {}",
			snap.head.oid().map_or_else(
				|| tr!("git.mod.detached"),
				|oid| std::borrow::Cow::Borrowed(stencil_git::model::short(oid))
			)
		);
	};
	let mut line = format!("⎇ {name}");
	if let Some(b) = snap.branches.iter().find(|b| b.current) {
		if b.ahead > 0 {
			let _ = write!(line, " ↑{}", b.ahead);
		}
		if b.behind > 0 {
			let _ = write!(line, " ↓{}", b.behind);
		}
	}
	line
}

/// Runs `op` in `origin`'s repository, prompting first if a dirty inline-edited
/// file would be affected by a checkout or destructive/worktree-mutating op.
pub fn run(app: &mut Tern, origin: &Origin, op: Op) {
	if matches!(
		op,
		Op::Checkout(_)
			| Op::CheckoutDetached(_)
			| Op::CreateBranch { .. }
			| Op::Discard(_)
			| Op::DiscardLines { .. }
			| Op::Reset { .. }
			| Op::Stash(_)
			| Op::StashFile(_)
			| Op::StashFiles { .. }
			| Op::StashPop(_)
			| Op::StashApply(_)
			| Op::StashEntry { verb: StashVerb::Pop | StashVerb::Apply, .. }
			| Op::CreateBranchFromStash { .. }
			| Op::Pull(_)
			| Op::Merge(_)
			| Op::MergeInto { .. }
			| Op::Rebase(_)
			| Op::RebaseOnto { .. }
			| Op::DeleteFile(_)
			| Op::DeleteFiles(_)
			| Op::RestoreFilesFromCommit { .. }
			| Op::UnstageAndDiscard(_)
			| Op::MarkConflicted(_)
			| Op::DropCommits(_)
			| Op::CherryPick(_)
			| Op::CherryPickMany(_)
			| Op::RewordCommit { .. }
			| Op::ApplyPatch(_)
			| Op::Revert(_)
			| Op::FastForward(_)
			| Op::FastForwardTo { .. }
	) && dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::RunOp(op.clone()))
	{
		app.render();
		return;
	}
	refs::clear_selection_for_op(app, &op);
	app.session.repos.run(&origin.root, op);
}

/// Pulls `origin`'s repository with optional `mode`, prompting first if a
/// dirty inline-edited file exists.
pub fn pull(app: &mut Tern, origin: &Origin, mode: Option<PullMode>) {
	if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::Pull(mode)) {
		app.render();
		return;
	}
	app.session.repos.pull(&origin.root, mode);
}

/// Runs `op` (a merge or a branch delete on the phone) in `origin`'s
/// repository.
///
/// Once it lands, an Undo toast saying `text` offers to reverse
/// it through the undo journal: the record it made resets to the commit
/// before a merge (`ORIG_HEAD`) or recreates deleted branches at their tips.
/// A failure leaves only git's error note.
pub fn run_undoable(app: &mut Tern, origin: &Origin, op: Op, text: String) {
	observe(app, &origin.root, Some(text), |_| Some(op));
}

/// Runs the op `pick` chooses in `root`'s repository (if any) and keeps
/// watching it until it lands ([`poll_undoable`]); `text` is the Undo
/// toast to offer then.
fn observe(
	app: &mut Tern,
	root: &Place,
	text: Option<String>,
	pick: impl FnOnce(&mut RepoSession) -> Option<Op>,
) {
	let mut done = None;
	app.session.repos.with(root, |repo, notes| {
		let Some(op) = pick(repo) else {
			return;
		};
		match repo.run_observed(op) {
			Ok(rx) => {
				let ticket = repo.running.last().map_or(0, |p| p.ticket);
				done = Some((rx, ticket, repo.undo.len()));
			},
			Err(_) => notes.push(
				stencil_git::notes::Level::Info,
				tr!("git.mod.still_loading_the_repository"),
				tr!("git.mod.try_again_in_a_moment"),
			),
		}
	});
	if let Some((done, ticket, depth)) = done {
		let root = root.clone();
		app.git
			.undoable
			.push(Undoable { root, done, text, ticket, depth, answered: false });
	}
}

/// Submits `op` observed on `origin.root` and opens `url` in the browser only
/// if the operation completes with `Ok(_)`.
pub(in crate::view::git) fn push_and_open_link(
	app: &mut Tern,
	origin: &Origin,
	op: Op,
	url: String,
) {
	let mut rx = None;
	app.session
		.repos
		.with(&origin.root, |repo, notes| match repo.run_observed(op) {
			Ok(receiver) => rx = Some(receiver),
			Err(err) => notes.push(stencil_git::notes::Level::Info, err, String::new()),
		});
	if let Some(receiver) = rx {
		app.git.pending_pr_opens.push((receiver, url));
	}
	app.render();
}

/// The branch checked out in `origin`'s repository.
fn head_branch(app: &Tern, origin: &Origin) -> Option<String> {
	let repo = app.session.repos.get(&origin.root)?;
	repo.snap.head.branch().map(str::to_owned)
}

/// Queues a pull-then-retry-push continuation to fire once `rx` completes with
/// `Ok(_)`.
pub(in crate::view::git) fn queue_push_retry(
	app: &mut Tern,
	origin: Origin,
	rx: flume::Receiver<Result<String, String>>,
	op: Op,
) {
	let branch = head_branch(app, &origin);
	app.git.pending_push_retries.push((origin, rx, op, branch));
}

/// Opens PR links whose observed branch push succeeded.
fn poll_pr_opens(app: &mut Tern) {
	let mut open_urls = Vec::new();
	app.git
		.pending_pr_opens
		.retain(|(rx, url)| match rx.try_recv() {
			Ok(Ok(_)) => {
				open_urls.push(url.clone());
				false
			},
			Ok(Err(_)) | Err(flume::TryRecvError::Disconnected) => false,
			Err(flume::TryRecvError::Empty) => true,
		});
	for url in open_urls {
		crate::view::browser::open_link(app, &url);
	}
}

/// Retries rejected pushes whose observed pull succeeded, unless another
/// branch was checked out meanwhile: a push takes the one that is.
fn poll_push_retries(app: &mut Tern) {
	let mut ready = Vec::new();
	app.git
		.pending_push_retries
		.retain(|(origin, rx, op, branch)| match rx.try_recv() {
			Ok(Ok(_)) => {
				ready.push((origin.clone(), op.clone(), branch.clone()));
				false
			},
			Ok(Err(_)) | Err(flume::TryRecvError::Disconnected) => false,
			Err(flume::TryRecvError::Empty) => true,
		});
	if !ready.is_empty() {
		for (origin, op, branch) in ready {
			if head_branch(app, &origin) == branch {
				run(app, &origin, op);
			}
		}
		app.render();
	}
}

/// Delivers outcomes from finished external merge tool processes.
fn poll_merge_tools(app: &mut Tern) {
	let mut finished = Vec::new();
	app.git
		.pending_merge_tools
		.retain(|(root, path, rx)| match rx.try_recv() {
			Ok(result) => {
				finished.push((root.clone(), path.clone(), result));
				false
			},
			Err(flume::TryRecvError::Disconnected) => false,
			Err(flume::TryRecvError::Empty) => true,
		});
	if finished.is_empty() {
		return;
	}
	for (root, path, result) in finished {
		match result {
			Ok(outcome) => {
				let level = if outcome.unchanged {
					stencil_git::notes::Level::Info
				} else {
					stencil_git::notes::Level::Success
				};
				app.session
					.repos
					.notes
					.push(level, outcome.message, String::new());
				if !outcome.unchanged
					&& let Some(repo) = app.session.repos.get_mut(&root)
					&& repo.merge.as_ref().is_some_and(|m| m.path == path)
				{
					repo.discard_conflict();
				}
			},
			Err(err_msg) => {
				app.session.repos.notes.push(
					stencil_git::notes::Level::Error,
					tr!("git.merge.external_merge_tool").into_owned(),
					err_msg,
				);
			},
		}
		app.session.repos.refresh(&root);
	}
	app.render();
}

/// Notes the external diff tools that failed.
fn poll_diff_tools(app: &mut Tern) {
	let mut failed = Vec::new();
	app.git
		.pending_diff_tools
		.retain(|failure| match failure.try_recv() {
			Ok(error) => {
				failed.push(error);
				false
			},
			Err(flume::TryRecvError::Disconnected) => false,
			Err(flume::TryRecvError::Empty) => true,
		});
	if failed.is_empty() {
		return;
	}
	for error in failed {
		app.session.repos.notes.push(
			stencil_git::notes::Level::Error,
			tr!("git.menus.could_not_open_the_what", what = &tr!("git.menus.diff_tool")),
			error,
		);
	}
	app.render();
}

/// Whether an operation [`run_undoable`] started (or its Undo) is still
/// running: `git wait` waits for it to land.
pub const fn landing(app: &Tern) -> bool {
	!app.git.undoable.is_empty()
}

/// Offers the Undo toast of each [`run_undoable`] operation that landed:
/// its Undo takes the record it journaled back out and reverses it.
fn poll_undoable(app: &mut Tern) {
	let mut landed = Vec::new();
	let repos = &app.session.repos;
	app.git.undoable.retain_mut(|u| {
		if !u.answered {
			match u.done.try_recv() {
				Ok(Ok(_)) => {
					u.answered = true;
					if let Some(text) = u.text.take() {
						// Nothing journaled (a merge already up to date):
						// nothing moved, nothing to undo.
						let Some(record) = repos
							.get(&u.root)
							.and_then(|r| r.undo.get(u.depth).cloned())
						else {
							return false;
						};
						landed.push((u.root.clone(), text, record));
					}
				},
				Ok(Err(_)) | Err(flume::TryRecvError::Disconnected) => return false,
				Err(flume::TryRecvError::Empty) => return true,
			}
		}
		// It lands with the snapshot the worker reads after it.
		repos.get(&u.root).is_some_and(|r| !r.read_after(u.ticket))
	});
	for (root, text, record) in landed {
		crate::view::phone_sheet::undo_toast(app, &text, move |app: &mut Tern| {
			let record = record.clone();
			observe(app, &root, None, |repo| {
				if !repo.undo_guard().allows_undo_redo() {
					return None;
				}
				// Later changes stay journaled; this one leaves the journal as
				// it is reversed (Redo then replays it).
				let at = repo.undo.iter().rposition(|r| *r == record)?;
				Some(Op::Undo(repo.undo.remove(at)))
			});
			app.render();
		});
		app.render();
	}
}

/// The repository the Files pane's Changes and Refs tabs follow.
///
/// The focused git block's, else the checkout holding the focused pane's
/// directory. Discovery runs off the UI thread, on the directory's host.
/// A new directory shows no repository until it answers.
pub fn focused_root(app: &Tern) -> Option<Place> {
	followed(app).0
}

/// The current answer and whether discovery is still in flight. A pending
/// recheck can keep showing the previous answer for this directory.
fn followed(app: &Tern) -> (Option<Place>, bool) {
	let Some(pane) = app.session.focused() else {
		return (None, false);
	};
	if pane.git().is_some() {
		return (root(app, pane.id), false);
	}
	let Ok(host) = pane_host(app, pane) else {
		return (None, false);
	};
	#[cfg(native)]
	if crate::session::hosts::on_this_machine(host) {
		let mut lookup = app.git.root.borrow_mut();
		let root = lookup.focused(&pane.dir.path, app.session.checkout_epoch(), || {
			app.service_wake(Capability::Git)
		});
		return (root.map(Place::local), lookup.pending());
	}
	match app
		.session
		.repos
		.locate(&Place::new(host, pane.dir.path.clone()))
	{
		Located::At(root) => (Some(root), false),
		Located::Finding => (None, true),
		Located::Outside(_) => (None, false),
	}
}

/// `git wait` without a block and `files page` wait for discovery, then
/// for the followed repository's first read. A miss or failure is final.
pub(super) fn focused_settled(app: &Tern) -> bool {
	let (root, finding) = followed(app);
	if finding {
		return false;
	}
	let Some(root) = root else { return true };
	if let Some(repo) = app.session.repos.holding(&root) {
		return repo.ready || repo.status_read().failed;
	}
	// A .git entry can be present without naming a valid repository.
	matches!(app.session.repos.locate(&root), Located::Outside(_))
}

/// A git block on `root` in the active tab, the focused one first.
pub fn block_for(app: &Tern, root: &Place) -> Option<u64> {
	app.session.git_blocks(root).first().copied()
}

/// A git block on `root` to show something in: the active tab's, else a
/// new one beside the focused pane. `None` when `root` is known not to be a
/// repository.
pub fn reveal(app: &mut Tern, root: &Place) -> Option<u64> {
	let root = block_root(app, root).ok()?;
	if let Some(id) = block_for(app, &root) {
		return Some(id);
	}
	let focus = app.session.focus_id();
	let id = app.session.open_git(root);
	// The new block shows beside; the pane the request came from keeps
	// focus.
	if let Some(focus) = focus {
		app.session.focus(focus);
	}
	Some(id)
}

/// Stable per-repository settings key for `root`: the local path on
/// [`stencil_git::repos::LOCAL`], or `"{host_address}:{path}"` for remote
/// hosts keyed by their stable address.
pub(super) fn repo_settings_key(app: &Tern, root: &Place) -> String {
	let host_key = (root.host != stencil_git::repos::LOCAL)
		.then(|| {
			app.session
				.host(root.host)
				.map(crate::session::hosts::Host::address)
		})
		.flatten();
	root.settings_key(host_key)
}

/// Updates `origin`'s persisted graph ref visibility and pinned-branch state,
/// pushes it to the repository session and re-renders.
pub fn edit_visibility(
	app: &mut Tern,
	origin: &Origin,
	edit: impl FnOnce(&mut stencil_git::model::RefVisibility),
) {
	let key = repo_settings_key(app, &origin.root);
	let mut vis = app.session.settings.git.visibility(&key);
	edit(&mut vis);
	app.session.settings.git.set_visibility(&key, vis);
	app.session.save_settings();
	app.render();
}

/// Reveals a git block on `origin`'s repository and jumps to its pinned branch.
pub fn jump_pinned(app: &mut Tern, origin: &Origin) {
	if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::JumpPinned) {
		return;
	}
	if origin.block.is_none() {
		let _ = reveal(app, &origin.root);
	}
	app.session.repos.with(&origin.root, |repo, _| {
		repo.close_file();
		let _ = repo.jump_pinned();
	});
	app.render();
}

/// Git block `id`'s parts borrowed at once.
pub fn parts(app: &mut Tern, id: u64) -> Option<Parts<'_>> {
	let Tern { ui, session, stage, git, theme, .. } = app;
	let view = stage.registered_mut::<crate::view::git::GitView>(id)?;
	let settings = &session.settings.git;
	let (repo, notes) = session.repos.split(&view.root);
	Some(Parts { ui, view, repo, notes, settings, git, theme: *theme })
}

/// `title` followed by the keys that run git key `key` as the keymap in
/// effect labels them (`Undo  ⌘Z`, `Undo  Ctrl+Z`); just `title` when none.
pub fn titled(title: &str, key: super::keymap::GitKey) -> String {
	keyed(title, &super::keymap::shown_label(&super::keymap::Action::Git(key)))
}

/// `title` followed by a view's own fixed chord `spelled` as keybinds spell
/// it (`cmd+f`), labelled for the keyboard in effect.
pub fn spelled(title: &str, spelled: &str) -> String {
	keyed(title, &super::keymap::chord_label(spelled))
}

/// `title` and `keys` two spaces apart; just `title` when `keys` is empty.
fn keyed(title: &str, keys: &str) -> String {
	if keys.is_empty() {
		title.to_owned()
	} else {
		format!("{title}  {keys}")
	}
}

#[cfg(test)]
mod tests {
	use std::{path::PathBuf, process::Command};

	use super::*;

	/// A session whose first pane works in `cwd`, and its window.
	fn app_in(cwd: PathBuf) -> Tern {
		Tern::new(crate::session::Session::new(crate::settings::Settings::default(), cwd, true))
	}

	/// `git init` in `dir`.
	fn init(dir: &std::path::Path) {
		let status = Command::new("git")
			.args(["init", "-q"])
			.current_dir(dir)
			.status()
			.expect("git runs");
		assert!(status.success());
	}

	#[cfg(unix)]
	#[test]
	fn a_pane_in_a_symlink_into_a_checkout_opens_its_repository() {
		let home = tempfile::tempdir().expect("a directory");
		let repo = home.path().join("monorepo");
		std::fs::create_dir_all(repo.join("projects/app")).expect("directories");
		init(&repo);
		// `cd ~/app` through `~/app -> ~/monorepo/projects/app`: the shell
		// reports the link, whose parents hold no `.git`.
		let link = home.path().join("app");
		std::os::unix::fs::symlink(repo.join("projects/app"), &link).expect("a link");
		let mut app = app_in(link);
		open(&mut app);
		let root = Place::local(dunce::canonicalize(&repo).expect("its real path"));
		assert!(
			block_for(&app, &root).is_some(),
			"no block; toasts: {:?}",
			app.session.out.take_toasts()
		);
	}

	#[cfg(native)]
	#[test]
	fn waiting_for_a_plain_folder_stops_only_after_the_lookup_reports_a_miss() {
		let home = tempfile::tempdir().unwrap();
		let mut app = app_in(home.path().to_owned());
		let cwd = home.path().join("plain");
		std::fs::create_dir(&cwd).unwrap();
		let pane = app.session.focus_id().unwrap();
		app.session
			.pane_mut(pane)
			.unwrap()
			.dir
			.path
			.clone_from(&cwd);
		let (tx, wake) = flume::bounded(1);
		let epoch = app.session.checkout_epoch();
		assert_eq!(
			app.git
				.root
				.get_mut()
				.focused(&cwd, epoch, || stencil_thread::Wake::Channel(tx)),
			None
		);
		assert!(!focused_settled(&app), "no answer yet, not a miss");
		wake.recv_timeout(Duration::from_secs(5)).unwrap();
		poll(&mut app);
		assert!(focused_settled(&app), "no repository to wait for");
		assert_eq!(focused_root(&app), None);
	}

	#[test]
	fn a_directory_on_a_machine_not_attached_is_never_looked_up_here() {
		let dir = tempfile::tempdir().expect("a directory");
		init(dir.path());
		let mut app = app_in(dir.path().to_path_buf());
		let pane = app.session.focus_id().expect("a pane");
		// The shell reported it over ssh, from a machine Tern is not
		// attached to: the same path here is another directory.
		app.session.pane_mut(pane).expect("the pane").dir.host = Some(String::from("devbox.invalid"));
		let why = pane_dir(&app).expect_err("not a directory here");
		assert!(why.contains("devbox.invalid"), "names the machine: {why}");
		assert_eq!(focused_root(&app), None, "the Files tabs do not follow it here either");
		open(&mut app);
		let here = Place::local(dunce::canonicalize(dir.path()).expect("its real path"));
		assert!(block_for(&app, &here).is_none(), "opened this machine's checkout");
	}

	#[test]
	fn auto_fetch_timer_is_a_noop_without_due_repositories() {
		let dir = tempfile::tempdir().expect("a directory");
		let mut app = app_in(dir.path().to_path_buf());
		app.render();
		assert!(
			!app.session.repos.auto_fetch(),
			"no repository is due to auto-fetch when none is open"
		);
		assert!(
			app.git.poll_timer.is_none(),
			"no periodic git poll timer runs when no git view is shown"
		);
		assert!(
			app.git.fetch_timer.is_none(),
			"no periodic auto-fetch timer runs when auto-fetch is disabled or no repos are open"
		);
	}

	#[test]
	fn git_poll_timer_cancels_on_blur_and_occlusion() {
		let dir = tempfile::tempdir().expect("a directory");
		init(dir.path());
		let mut app = app_in(dir.path().to_path_buf());
		app.session.window_focused = true;
		app.render();
		assert!(app.git.poll_timer.is_none(), "no poll timer without visible git views");

		open(&mut app);
		app.render();
		assert!(app.git.poll_timer.is_some(), "poll timer arms while a git block is visible");

		stencil_window::Doc::window_focus(&mut app, false);
		assert!(app.git.poll_timer.is_none(), "blurring cancels the poll timer");

		stencil_window::Doc::window_focus(&mut app, true);
		assert!(app.git.poll_timer.is_some(), "refocusing re-arms the poll timer");

		app.ui.set_occluded(true);
		tick(&mut app, 16.0);
		assert!(app.git.poll_timer.is_none(), "occlusion cancels the poll timer");

		app.ui.set_occluded(false);
		tick(&mut app, 32.0);
		assert!(app.git.poll_timer.is_some(), "returning from occlusion re-arms the poll timer");
	}

	#[test]
	fn git_auto_fetch_timer_arms_only_when_needed() {
		let dir = tempfile::tempdir().expect("a directory");
		let mut app = app_in(dir.path().to_path_buf());
		app.session.window_focused = true;
		app.render();
		assert!(app.git.fetch_timer.is_none(), "no auto-fetch timer by default");

		app.session.settings.git.auto_fetch_minutes = 5;
		let git_cfg = app.session.settings.git.clone();
		app.session.repos.configure(&git_cfg);
		app.render();
		assert!(
			app.git.fetch_timer.is_none(),
			"no auto-fetch timer when fast-forward is off and no repos are open"
		);

		app.session.settings.git.fast_forward_default = true;
		let git_cfg = app.session.settings.git.clone();
		app.session.repos.configure(&git_cfg);
		app.render();
		#[cfg(desktop)]
		assert!(
			app.git.fetch_timer.is_some(),
			"auto-fetch timer arms when fast-forward and interval are active"
		);

		app.session.settings.git.auto_fetch_minutes = 0;
		let git_cfg = app.session.settings.git.clone();
		app.session.repos.configure(&git_cfg);
		app.render();
		assert!(app.git.fetch_timer.is_none(), "disabling auto-fetch cancels timer");
	}

	/// The window's `n`th element matching `selector`, once there is one.
	fn shown(app: &mut Tern, selector: &str, n: usize) -> NodeId {
		let start = std::time::Instant::now();
		loop {
			app.poll();
			app.render();
			// A frame mounts the list's rows.
			app.ui.update(app.ui.now + 100.0);
			app.ui.run_callbacks();
			app.drain_deferred();
			if let Some(&node) = app.ui.query_all(selector).expect("a selector").get(n) {
				return node;
			}
			assert!(start.elapsed() < Duration::from_secs(20), "no {selector} shows");
			std::thread::sleep(Duration::from_millis(10));
		}
	}

	/// What element `node` shows: its text, each chip in brackets.
	fn drawn(app: &Tern, node: NodeId) -> String {
		app.ui
			.children(node)
			.iter()
			.map(|&kid| {
				let text = app.ui.text_content(kid);
				if app.ui.has_class(kid, "git-code") {
					format!("[{text}]")
				} else {
					text
				}
			})
			.collect()
	}

	/// What `clicks` clicks at the start of element `node` copy.
	fn copied(app: &mut Tern, node: NodeId, clicks: u32) -> String {
		use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton};

		let rect = app.ui.rect(node).raw();
		// Past a chip's left padding.
		let (x, y) = (rect.x + 6.0, rect.y + 6.0);
		let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
		app.ui
			.handle_input(InputEvent::PointerDown { x, y, button, clicks, pointer, mods });
		app.ui
			.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		stencil_ui::input::selection_text(&app.ui)
	}

	#[test]
	fn a_commit_message_draws_code_spans_as_chips_that_copy_with_their_backticks() {
		let dir = tempfile::tempdir().expect("a directory");
		init(dir.path());
		let commit = |message: &[&str], date: &str| {
			let mut git = Command::new("git");
			git.args(["-c", "user.name=T", "-c", "user.email=t@e.invalid", "commit", "-q"])
				.args(["--allow-empty", "--no-gpg-sign"])
				.env("GIT_COMMITTER_DATE", date)
				.current_dir(dir.path());
			for part in message {
				git.args(["-m", part]);
			}
			assert!(git.status().expect("git runs").success());
		};
		commit(&["`init` the repository"], "2026-01-01T10:00:00Z");
		commit(
			&[
				"fix: handle `None`",
				"Calls `locate` once, not ` twice.",
				"```\nlet a = `b`;\n```\nSpans `two\nlines`.",
				"- Don't close `foo\n- bar `baz` here",
				"- drop the ` key\n- add the ` key\n- a `wrapped\n  span`",
			],
			"2026-01-02T10:00:00Z",
		);
		let mut app = app_in(dir.path().to_path_buf());
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1440.0, 900.0, 1.0);
		open(&mut app);

		let subject = shown(&mut app, ".kg-row .kg-subj", 0);
		assert_eq!(drawn(&app, subject), "fix: handle [None]");
		let summary = shown(&mut app, ".kg-row .kg-sum", 0);
		assert_eq!(drawn(&app, summary), "Calls [locate] once, not ` twice.");

		let root = Place::local(dunce::canonicalize(dir.path()).expect("its real path"));
		let newest = app.session.repos.get(&root).expect("open").snap.commits[0]
			.id
			.clone();
		app.session
			.repos
			.with(&root, |repo, _| repo.select_commit(&newest, false, false));
		// The row's summary stands in until the whole message is read, which
		// brings the second chip.
		shown(&mut app, ".ki-body > .git-code", 3);
		let body = shown(&mut app, ".ki-body", 0);
		assert_eq!(
			drawn(&app, body),
			"Calls [locate] once, not ` twice.\n\n```\nlet a = `b`;\n```\nSpans [two\nlines].\n\n- \
			 Don't close `foo\n- bar [baz] here\n\n- drop the ` key\n- add the ` key\n- a [wrapped\n  \
			 span]"
		);
		let title = shown(&mut app, ".ki-subject", 0);
		assert_eq!(drawn(&app, title), "fix: handle [None]");
		app.ui.update(app.ui.now + 1000.0);
		// A chip copies with its backticks, by itself too.
		assert_eq!(copied(&mut app, title, 3), "fix: handle `None`");
		let chip = app.ui.children(title)[1];
		assert_eq!(copied(&mut app, chip, 2), "`None`");

		let id = block_for(&app, &root).expect("its block");
		let row = shown(&mut app, ".kg-row", 0);
		assert!(peek::open(&mut app, id, &newest, row, 100.0), "the commit is loaded");
		let card = shown(&mut app, ".kpk-subj", 0);
		assert_eq!(drawn(&app, card), "fix: handle [None]");
		peek::close(&mut app);

		// Refilling a row with the text it shows keeps its nodes.
		let nodes = app.ui.children(subject).to_vec();
		app.session.repos.with(&root, |repo, _| {
			repo.set_snapshot(std::rc::Rc::new((*repo.snap).clone()));
		});
		app.render();
		assert_eq!(app.ui.children(subject), nodes);

		// The row that showed the chips takes the next commit's plain text.
		app.session.repos.with(&root, |repo, _| {
			let mut snap = (*repo.snap).clone();
			snap.commits[0].subject = "plain again".into();
			snap.commits[0].summary = "no ticks".into();
			repo.set_snapshot(std::rc::Rc::new(snap));
		});
		app.render();
		assert_eq!(drawn(&app, subject), "plain again");
		assert_eq!(drawn(&app, summary), "no ticks");
		assert_eq!(app.ui.text_content(subject), "plain again");

		let oldest = app.session.repos.get(&root).expect("open").snap.commits[1]
			.id
			.clone();
		app.session
			.repos
			.with(&root, |repo, _| repo.select_commit(&oldest, false, false));
		shown(&mut app, ".ki-subject > .git-code", 0);
		let title = shown(&mut app, ".ki-subject", 0);
		assert_eq!(drawn(&app, title), "[init] the repository");
		app.ui.update(app.ui.now + 1000.0);
		assert_eq!(copied(&mut app, title, 3), "`init` the repository");
		assert_eq!(copied(&mut app, title, 2), "`init`");

		// The range list draws them too.
		app.session
			.repos
			.with(&root, |repo, _| repo.select_commit(&newest, true, false));
		let row = shown(&mut app, ".ki-crow .s", 1);
		assert_eq!(drawn(&app, row), "[init] the repository");
	}
}
