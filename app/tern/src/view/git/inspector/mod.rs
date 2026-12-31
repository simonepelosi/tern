//! A git block's inspector sheet: what the graph selection is about.
//!
//! One commit ([`detail`]: message, people, parents, conflicts, the AI
//! panel and its files; stash entries add apply / pop / drop), a range of
//! commits (the commits and their combined files), or a working tree (the
//! block's own, a linked worktree's or an ovnfs checkout's: staging and the
//! commit composer, [`super::changes`]). File lists are
//! [`super::changes::files`]'
//! (virtualized, flat or as a folder tree).
//!
//! Like the other views it keeps what it last rendered: the frame (header
//! and body) rebuilds only when its model changes and list rows only when
//! their window, marks or items change.

pub(in crate::view::git) use detail::squash_prefill;
mod detail;

use std::{fmt, rc::Rc};

pub use detail::{cancel_inline_reword, start_inline_reword};
use stencil_git::{model::WorktreeKind, repo::Selection, repos::Place, settings::InspectorDock};
use stencil_i18n::tr;
use stencil_kit::Chip;
use stencil_ui::{Document, NodeId, ui};
use tern_icons::Icon;

use super::{
	changes::{
		self, Panel, View,
		files::{self, Sheet},
	},
	ref_label,
};
use crate::view::{Tern, git};

/// Panel display mode for a commit inspector (`Details` vs `Explain`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DetailMode {
	#[default]
	Details,
	Explain,
}

/// Emitted by the inspector header controls onto `.ki-head`.
#[derive(Clone, Copy)]
enum HeadAction {
	Close(u64),
	ToggleDock,
	Step(u64, isize),
}

/// Each kind owns a separate action slot: a tree's reconciled buttons
/// must leave with the tree, not survive under a range or commit.
enum HeadActions {
	Tree,
	Commit,
	Range,
}

enum HeadContent<'a> {
	Empty,
	Subject {
		icon:     Icon,
		label:    &'a str,
		tag:      &'a str,
		close_id: Option<u64>,
		dock:     bool,
		bottom:   bool,
		actions:  HeadActions,
	},
	PhoneCommit {
		id:   u64,
		tag:  &'a str,
		step: bool,
	},
}

/// Cached [`detail::descendants`] lookup for the currently inspected commit.
struct DescendantsCache {
	snap:      usize,
	history:   u64,
	head:      Option<String>,
	commit:    String,
	no_rebase: bool,
	value:     Option<usize>,
}

/// A git block's mounted inspector.
#[derive(Default)]
pub struct Inspector {
	/// What the frame last showed (`None`: nothing mounted).
	shown: Option<Frame>,
	/// The phone and desktop expose different controls for the same selection.
	phone: bool,
	/// Whether the inspector is currently docked at the bottom (updates the
	/// `.ki-dock` toggle icon and tooltip when flipped).
	bottom: bool,
	/// Active panel mode for commits (`Details` vs `Explain`).
	pub(super) mode: DetailMode,
	/// Its header, lists and (for a working tree) composer; the repository
	/// is the one the frame shows.
	pub(in crate::view::git) panel: Panel,
	/// The commit message box.
	msg: detail::MessageBox,
	/// Cached `reword_descendants` result keyed by snapshot, `HEAD`, commit,
	/// and active-rebase state.
	descendants_cache: Option<DescendantsCache>,
}

/// An `Rc` compared by identity: a new background result is a new frame.
#[derive(Clone)]
struct Same<T>(Rc<T>);

impl<T> PartialEq for Same<T> {
	fn eq(&self, other: &Self) -> bool {
		Rc::ptr_eq(&self.0, &other.0)
	}
}

impl<T> fmt::Debug for Same<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Same({:p})", Rc::as_ptr(&self.0))
	}
}

/// What the header and body show.
#[derive(Clone, Debug, PartialEq)]
enum Frame {
	/// One commit or stash entry.
	Commit(Box<detail::CommitFrame>),
	/// Several commits.
	Range(detail::RangeFrame),
	/// A working tree.
	Tree(Box<Tree>),
}

impl Frame {
	/// Identity of the thing shown: a change of subject resets the scroll
	/// and replays the enter animation.
	fn subject(&self) -> String {
		match self {
			Self::Commit(c) => format!("c:{}", c.id),
			Self::Range(r) => format!("r:{}", r.ids.join(",")),
			Self::Tree(t) => format!("w:{}:{}", t.root.host, t.root.root.display()),
		}
	}
}

/// A working tree the inspector shows.
#[derive(Clone, Debug, PartialEq)]
struct Tree {
	/// Its repository.
	root:   Place,
	/// The name and kind of a linked worktree or an ovnfs checkout (`None`:
	/// the block's own working tree).
	linked: Option<(String, WorktreeKind)>,
	/// The branch checked out there, once read.
	branch: Option<String>,
	/// What shows of it.
	view:   View,
}

/// Mounts block `id`'s inspector header, body and footer.
pub fn mount(app: &mut Tern, id: u64) {
	let Some(host) = git::view(app, id).map(|v| v.regions.inspector) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let bottom = !phone && app.session.settings.git.inspector_dock == InspectorDock::Bottom;
	let (head, scroll, foot, _) = sheet(&mut app.ui, host, phone, None);
	detail::on_detail_action(&mut app.ui, host);
	if let Some(view) = git::view_mut(app, id) {
		view.inspector.phone = phone;
		view.inspector.bottom = bottom;
		let panel = &mut view.inspector.panel;
		panel.head = head;
		panel.lists.scroll = scroll;
		panel.foot = foot;
	}
}

fn sheet(
	doc: &mut Document,
	host: NodeId,
	phone: bool,
	frame: Option<&Frame>,
) -> (NodeId, NodeId, NodeId, Option<NodeId>) {
	let mut head = NodeId::default();
	let mut scroll = NodeId::default();
	let mut foot = NodeId::default();
	let mut bar_host = NodeId::default();
	let mut pill = None;
	ui!(retain doc, host =>
		<div class="ki" class:gp-ki={phone} class:ki-wip={matches!(frame, Some(Frame::Tree(_)))}>
			<div ref={&mut head} class="ki-head"/>
			<div ref={&mut scroll} class="ki-scroll"/>
			<div ref={&mut foot} class="ki-foot"/>
			<div ref={&mut bar_host} class="kit-bar-host"/>
			if phone && matches!(frame, Some(Frame::Commit(_))) {
				<div ref={&mut pill} class="gp-pill gp-cpill" role="toolbar"/>
			}
		</div>
	);
	let _ = stencil_kit::Scrollbar::attach(doc, bar_host, scroll);
	(head, scroll, foot, pill)
}

/// Syncs block `id`'s inspector with its repository.
pub fn sync(app: &mut Tern, id: u64) {
	let _span = tracing::trace_span!("git_inspector_sync", id).entered();
	let next = frame(app, id);
	let phone = crate::view::phone::on(app);
	let bottom = !phone && app.session.settings.git.inspector_dock == InspectorDock::Bottom;
	let root = match &next {
		Some(Frame::Tree(t)) => Some(t.root.clone()),
		_ => git::root(app, id),
	};
	let Some(view) = git::view_mut(app, id) else {
		return;
	};
	view.inspector.panel.root = root;
	if next != view.inspector.shown
		|| phone != view.inspector.phone
		|| bottom != view.inspector.bottom
	{
		let subject = |f: &Option<Frame>| f.as_ref().map(Frame::subject);
		let moved = subject(&next) != subject(&view.inspector.shown);
		rebuild(app, id, next.as_ref(), moved, phone);
		if let Some(view) = git::view_mut(app, id) {
			view.inspector.shown = next;
			view.inspector.phone = phone;
			view.inspector.bottom = bottom;
		}
	}
	let sheet = Sheet::Block(id);
	changes::sync_sheet(app, sheet);
	files::refill(app, sheet);
}

/// The frame block `id`'s selection shows now (opening a linked
/// worktree's repository to show its working tree).
fn frame(app: &mut Tern, id: u64) -> Option<Frame> {
	let own = git::root(app, id)?;
	let (detail_mode, filter) = git::view(app, id).map_or_else(
		|| (DetailMode::Details, String::new()),
		|v| (v.inspector.mode, v.inspector.panel.lists.filter.clone()),
	);
	let (frame_or_linked, new_cache) = {
		let repo = app.session.repos.get(&own)?;
		let settings = &app.session.settings.git;
		match &repo.sel {
			Selection::None => return None,
			Selection::Commits { ids, .. } if ids.len() == 1 => {
				let commit_id = &ids[0];
				let snap_ptr = Rc::as_ptr(&repo.snap) as usize;
				let history = repo.history();
				let head_oid = repo.snap.head.oid();
				let no_rebase = repo.rebase.is_none();
				let cached = git::view(app, id).and_then(|v| {
					let c = v.inspector.descendants_cache.as_ref()?;
					(c.snap == snap_ptr
						&& c.history == history
						&& c.no_rebase == no_rebase
						&& c.head.as_deref() == head_oid
						&& c.commit == *commit_id)
						.then_some(c.value)
				});
				let (descendants, new_cache) = if let Some(value) = cached {
					(value, None)
				} else {
					let value = detail::descendants(repo, commit_id);
					(
						value,
						Some(DescendantsCache {
							snap: snap_ptr,
							history,
							head: head_oid.map(str::to_owned),
							commit: commit_id.clone(),
							no_rebase,
							value,
						}),
					)
				};
				let cf = detail::frame(repo, commit_id, settings, &filter, detail_mode, descendants);
				(Ok(Frame::Commit(Box::new(cf))), new_cache)
			},
			Selection::Commits { ids, .. } => {
				(Ok(Frame::Range(detail::range_frame(repo, ids, settings, &filter))), None)
			},
			Selection::Wip => (Err(None), None),
			Selection::Worktree(path) => {
				let named = repo
					.snap
					.worktrees
					.iter()
					.find(|w| w.path == *path)
					.map_or_else(
						|| (path.display().to_string(), WorktreeKind::Linked),
						|w| (w.name.clone(), w.kind),
					);
				(Err(Some((path.clone(), named))), None)
			},
		}
	};
	if let Some(cache) = new_cache
		&& let Some(view) = git::view_mut(app, id)
	{
		view.inspector.descendants_cache = Some(cache);
	}
	let linked = match frame_or_linked {
		Ok(frame) => return Some(frame),
		Err(linked) => linked,
	};
	let (dir, linked) = match linked {
		Some((path, named)) => (Place::new(own.host, path), Some(named)),
		None => (own, None),
	};
	let (root, view) = changes::follow(app, dir, Sheet::Block(id));
	// Until the repository is read its snapshot is a placeholder (`HEAD`
	// on `main`) or the cache's.
	let branch = app
		.session
		.repos
		.get(&root)
		.filter(|r| r.ready)
		.and_then(|r| r.snap.head.branch())
		.map(str::to_owned);
	Some(Frame::Tree(Box::new(Tree { root, linked, branch, view })))
}

/// What block `id`'s inspector shows of a working tree, while it shows
/// one.
pub(in crate::view::git) fn tree_view(app: &Tern, id: u64) -> Option<&View> {
	match &git::view(app, id)?.inspector.shown {
		Some(Frame::Tree(t)) => Some(&t.view),
		_ => None,
	}
}

/// Rebuilds block `id`'s header and body for `frame`; `moved` (a new
/// subject) scrolls to the top and animates the body in, else the body
/// stays where it was scrolled.
fn rebuild(app: &mut Tern, id: u64, frame: Option<&Frame>, moved: bool, phone: bool) {
	let _span = tracing::trace_span!("git_inspector_rebuild", id).entered();
	let Some(region) = git::view(app, id).map(|v| v.regions.inspector) else {
		return;
	};
	let had_focus = holds(&app.ui, region);
	let kept = if moved {
		None
	} else {
		git::keep(&mut app.ui, region)
	};
	if moved {
		changes::composer::unmount(app, Sheet::Block(id));
	}
	let Some(view) = git::view_mut(app, id) else {
		return;
	};
	let inspector = &mut view.inspector;
	inspector.panel.clear();
	if moved {
		inspector.msg.reset();
	}
	let (head, scroll, _, pill) = sheet(&mut app.ui, region, phone, frame);
	let offset = git::KeptScroll::new(&app.ui, scroll, moved);
	app.ui.toggle_class(scroll, "enter", moved);
	match frame {
		None => {
			clear_head(&mut app.ui, head);
			changes::reconcile_slots(&mut app.ui, scroll, &[]);
		},
		Some(Frame::Commit(c)) => detail::mount(app, id, c, pill),
		Some(Frame::Range(r)) => detail::mount_range(app, id, r),
		Some(Frame::Tree(t)) => {
			let (icon, label) = match &t.linked {
				Some((name, WorktreeKind::Linked)) => {
					(Icon::Layers, std::borrow::Cow::Borrowed(name.as_str()))
				},
				Some((name, WorktreeKind::Checkout)) => {
					(ref_label::CHECKOUT, std::borrow::Cow::Borrowed(name.as_str()))
				},
				None => (Icon::Diff, tr!("git.inspector_mod.working_tree")),
			};
			let tag = t.branch.as_deref().unwrap_or_default();
			let acts = mount_head(app, id, icon, &label, tag, HeadActions::Tree);
			changes::mount_view(app, Sheet::Block(id), acts, &t.root, &t.view);
		},
	}
	offset.restore(&mut app.ui);
	super::peek::close_if_detached_or_under(app, moved.then_some(region));
	// Focus was on a part that is gone: the same control of the same
	// subject's new frame takes it, else the new frame's files, else
	// (nothing selected) the graph.
	git::refocus(&mut app.ui, region, kept);
	if had_focus && !holds(&app.ui, region) && !focus(app, id) {
		git::graph::focus(app, id);
	}
}

/// Whether keyboard focus is in `region`.
fn holds(ui: &Document, region: NodeId) -> bool {
	ui.focused()
		.is_some_and(|f| ui.contains(f) && ui.ancestors(f).any(|a| a == region))
}

/// Moves keyboard focus into block `id`'s inspector: its first file list,
/// else its first control. False when it shows nothing to focus.
pub fn focus(app: &mut Tern, id: u64) -> bool {
	let Some(region) = git::view(app, id).map(|v| v.regions.inspector) else {
		return false;
	};
	let targets = app.ui.tab_stops(region);
	let list = targets
		.iter()
		.copied()
		.find(|&n| app.ui.has_class(n, "ki-list"));
	match list.or_else(|| targets.first().copied()) {
		Some(node) => {
			stencil_kit::focus::focus(&mut app.ui, node);
			true
		},
		None => false,
	}
}

/// Clears `.ki-head` without disturbing retained template ownership.
pub fn clear_head(ui: &mut Document, head: NodeId) {
	let _ = patch_head(ui, head, HeadContent::Empty);
}

/// Mounts an eyebrow into `head`: `icon` and the `label` with its
/// `tag`, then an actions group (returned, for the caller's buttons). The
/// Changes tab's header is one too.
pub fn eyebrow(ui: &mut Document, head: NodeId, icon: Icon, label: &str, tag: &str) -> NodeId {
	patch_head(ui, head, HeadContent::Subject {
		icon,
		label,
		tag,
		close_id: None,
		dock: false,
		bottom: false,
		actions: HeadActions::Tree,
	})
}

/// Mounts block `id`'s header: the eyebrow, an actions group (returned,
/// for the caller's buttons) and the dock + close buttons.
fn mount_head(
	app: &mut Tern,
	id: u64,
	icon: Icon,
	label: &str,
	tag: &str,
	actions: HeadActions,
) -> NodeId {
	let Some(head) = git::view(app, id).map(|v| v.inspector.panel.head) else {
		return NodeId::default();
	};
	let dock = !crate::view::phone::on(app);
	let bottom = dock && app.session.settings.git.inspector_dock == InspectorDock::Bottom;
	patch_head(&mut app.ui, head, HeadContent::Subject {
		icon,
		label,
		tag,
		close_id: Some(id),
		dock,
		bottom,
		actions,
	})
}

/// Mounts block `id`'s phone commit header (`tag` and optional step buttons).
pub(super) fn mount_phone_head(app: &mut Tern, id: u64, tag: &str, step: bool) {
	let Some(head) = git::view(app, id).map(|v| v.inspector.panel.head) else {
		return;
	};
	let _ = patch_head(&mut app.ui, head, HeadContent::PhoneCommit { id, tag, step });
}

fn patch_head(ui: &mut Document, head: NodeId, content: HeadContent<'_>) -> NodeId {
	ui.on_action::<HeadAction>(head, |doc, act| {
		let act = *act;
		crate::view::defer(doc, move |app| match act {
			HeadAction::Close(id) => {
				git::with_repo(app, id, |repo, _| repo.clear_selection());
				app.render();
			},
			HeadAction::ToggleDock => {
				let dock = &mut app.session.settings.git.inspector_dock;
				*dock = match *dock {
					InspectorDock::Right => InspectorDock::Bottom,
					InspectorDock::Bottom => InspectorDock::Right,
				};
				app.session.save_settings();
				app.render();
			},
			HeadAction::Step(id, delta) => {
				git::graph::step_selection(app, id, delta);
				crate::view::touch::haptic(app, crate::view::touch::Haptic::Selection);
				app.render();
			},
		});
		true
	});
	let mut acts = NodeId::default();
	ui!(patch ui, head =>
		<div class="ki-head">
			if let HeadContent::Subject { icon, label, tag, close_id, dock, bottom, actions } = content {
				<div class="ki-eyebrow">
					<i:{icon}/>
					<span class="lbl">{label.to_owned()}</span>
					if !tag.is_empty() {
						<Chip props={Chip::default().label(tag).class("tag")}/>
					}
				</div>
				match actions {
					HeadActions::Tree => { <div ref={&mut acts} class="ki-hacts"/> },
					HeadActions::Commit => { <div ref={&mut acts} class="ki-hacts"/> },
					HeadActions::Range => { <div class="ki-hacts"/> },
				}
				if let Some(id) = close_id {
					if dock {
						<button class="icon-btn ki-dock"
							title={if bottom {
								tr!("git.toolbar.dock_details_right")
							} else {
								tr!("git.toolbar.dock_details_bottom")
							}}
							aria-label={if bottom {
								tr!("git.toolbar.dock_details_right")
							} else {
								tr!("git.toolbar.dock_details_bottom")
							}}
							on:click={HeadAction::ToggleDock}>
							if bottom { <i:dock-right/> } else { <i:dock-down/> }
						</button>
					}
					<button class="icon-btn ki-close" title={tr!("git.inspector.close_esc")}
						aria-label={tr!("git.inspector.close_inspector")}
						on:click={HeadAction::Close(id)}>
						<i:x/>
					</button>
				}
			} else if let HeadContent::PhoneCommit { id, tag, step } = content {
				<div class="gp-chead">
					<span class="gp-ctag">{tag.to_owned()}</span>
					if step {
						<button class="gp-step tp-press tp-btn"
							aria-label={tr!("git.inspector_detail.newer_commit")}
							title={tr!("git.inspector_detail.newer_commit")}
							on:click={HeadAction::Step(id, -1)}>
							<i:chev-up/>
						</button>
						<button class="gp-step tp-press tp-btn"
							aria-label={tr!("git.inspector_detail.older_commit")}
							title={tr!("git.inspector_detail.older_commit")}
							on:click={HeadAction::Step(id, 1)}>
							<i:chev/>
						</button>
					}
				</div>
			}
		</div>
	);
	acts
}
