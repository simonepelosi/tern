//! Dragging a branch or tag onto another, in the Refs tab's rows and the
//! git blocks' graph chips.
//!
//! A press on a ref arms the drag; past a few pixels a glass ghost follows
//! the pointer (holding its capture), the ref under it lights up, and the
//! drop opens [`super::menus::drop_ref`] (merge, rebase, fast-forward).
//! Releasing anywhere else, on a ref of another repository, Esc, the window
//! losing focus, the host canceling the press and the ghost losing the
//! pointer cancel: the ghost fades out.
//!
//! Only the press is handled on the source element. Moves and the release
//! are followed at the document ([`install`]): Refs rows and graph chips
//! re-render when the repository refreshes, taking the pressed element and
//! its implicit capture with them, and the events then reach whatever is
//! under the pointer.
//!
//! Any element with `data-ref` (and `data-tag` for tags) is a drop target
//! of the repository in its `data-repo`; [`attach`] makes one draggable
//! too.

use stencil_git::{
	model::{RefVisibility, Snapshot},
	refs::ref_visible_in_graph,
};
use stencil_hash::{HashMap, HashSet};
use stencil_kit::drag::{self, Arm, AutoScroll, Axis};
use stencil_math::Vec2;
use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, Tag, Zoom, css::Property as P, ui,
};
use tern_icons::Icon;

use super::{
	Origin,
	menus::{self, RefTarget},
};
use crate::view::Tern;

/// Pointer travel (px) before a press becomes a drag.
const THRESHOLD: f32 = 5.0;
/// How long a canceled drag's ghost fades out (ms, `.drag-ghost.out`).
const FADE_MS: f64 = 140.0;
/// Minimum scroll travel (local CSS px) during edge-scroll before re-scanning
/// mounted `[data-ref]` targets for `.droppable` styling.
const SCROLL_REFRESH_STRIDE: f32 = 24.0;
/// Separator for `data-remotes` DOM attributes (ASCII unit separator cannot
/// appear in valid git ref names).
const REMOTES_SEP: char = '\x1f';

/// A press or drag in progress.
#[derive(Debug)]
pub struct RefDrag {
	/// The repository (and block) the dragged ref belongs to.
	origin:        Origin,
	/// Cached `repo_key(&origin)` for zero-allocation DOM attribute matching.
	repo_key:      String,
	/// The dragged ref.
	source:        RefTarget,
	/// Whether the press originated inside an open `.kg-ref-pop` popover.
	from_popover:  bool,
	/// Where the press started.
	arm:           Arm,
	/// The ghost, once dragging.
	ghost:         Option<NodeId>,
	/// Effective zoom cached once when the drag ghost mounts.
	zoom:          Zoom,
	/// Owned drop-eligibility index (including `smart_visible_refs`), built
	/// once on drag start and invalidated only when `repo.version` changes.
	drop_index:    Option<DropIndex>,
	/// `RepoSession::version` for which `drop_index` was constructed.
	repo_version:  Option<u64>,
	/// Cached static DOM scope roots (this repo's graphs + open Refs tab).
	scopes:        Vec<NodeId>,
	/// The highlighted drop target.
	over:          Option<NodeId>,
	/// Valid drop targets marked with `.droppable` while dragging.
	droppables:    Vec<NodeId>,
	/// Pointer and scroller for edge scrolling.
	pointer:       Vec2,
	/// Scroll target.
	scroller:      Option<NodeId>,
	/// Last `(scroller, scroll_y)` at which `refresh_droppables` ran.
	last_scroll_y: Option<(NodeId, f32)>,
	/// Edge-scroll state.
	scroll:        AutoScroll,
}

/// Emitted when a pointer press arms a ref drag from document-only markup.
#[derive(Clone)]
struct RefDragArm {
	origin:       Origin,
	source:       RefTarget,
	point:        Vec2,
	from_popover: bool,
}

/// Installs the document-level drag listeners.
///
/// Moves and the release on `<body>` (wherever they land), a canceled
/// press and a lost capture at the root, and any press clearing the
/// previous drag's swallowed click (seen on its way down: graph chips keep
/// their presses to themselves).
pub fn install(app: &mut Tern) {
	let body = app.ui.body();
	let root = app.ui.root();
	app.ui.on_capture(body, EventKind::PointerDown, |doc, _| {
		crate::view::defer_tracked(doc, |app| app.git.dragged = false);
	});
	app.ui.on_action::<RefDragArm>(body, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| {
			cancel(app);
			let key = repo_key(&act.origin);
			app.git.drag = Some(RefDrag {
				origin:        act.origin,
				repo_key:      key,
				source:        act.source,
				from_popover:  act.from_popover,
				arm:           Arm::new(act.point, THRESHOLD, Axis::Both),
				ghost:         None,
				zoom:          Zoom::NONE,
				drop_index:    None,
				repo_version:  None,
				scopes:        Vec::new(),
				over:          None,
				droppables:    Vec::new(),
				pointer:       act.point,
				scroller:      None,
				last_scroll_y: None,
				scroll:        AutoScroll::default(),
			});
		});
		true
	});
	app.ui.on(body, EventKind::PointerMove, |doc, ev| {
		let (x, y) = (ev.x, ev.y);
		if doc.has_class(ev.target, "drag-ghost") {
			ev.prevent();
		}
		// Every pointer move in the window: the drag patches its ghost and
		// highlight itself, and nothing else changes without one.
		crate::view::defer_tracked(doc, move |app| drag_move(app, x, y));
	});
	app.ui.on(body, EventKind::PointerUp, |doc, ev| {
		if ev.button != PointerButton::Primary {
			return;
		}
		let (x, y) = (ev.x, ev.y);
		crate::view::defer(doc, move |app| drag_end(app, x, y));
	});
	app.ui.on(root, EventKind::PointerCancel, |doc, _| {
		crate::view::defer(doc, |app| {
			cancel(app);
		});
	});
	// Before the drag starts the press target may go (the drag carries on);
	// once it runs, the ghost holds the pointer and losing it cancels.
	app.ui.on(root, EventKind::LostPointerCapture, |doc, _| {
		crate::view::defer(doc, |app| {
			if app.git.drag.as_ref().is_some_and(|d| d.ghost.is_some()) {
				cancel(app);
			}
		});
	});
}

/// `origin`'s repository as a ref node's `data-repo`: its host and root.
pub(super) fn repo_key(origin: &Origin) -> String {
	format!("{}:{}", origin.root.host, origin.root.root.display())
}

/// Encodes coalesced remote-branch names into a `data-remotes` attribute value.
pub(super) fn encode_remotes(remotes: &[String]) -> Option<String> {
	if remotes.is_empty() {
		return None;
	}
	let mut out = String::new();
	for (i, r) in remotes.iter().enumerate() {
		if i > 0 {
			out.push(REMOTES_SEP);
		}
		out.push_str(r);
	}
	Some(out)
}

/// Decodes a `data-remotes` attribute value back into remote-branch names.
fn decode_remotes(raw: &str) -> Vec<String> {
	raw.split(REMOTES_SEP)
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
		.collect()
}

/// Whether `node` is an interactive ref element (neither a propagated ghost
/// ref nor inside a WIP row).
fn is_interactive_ref_node(doc: &Document, node: NodeId) -> bool {
	!doc.has_class(node, "kg-ref-ghost")
		&& doc.closest(node, ".kg-chips.ghost").is_none()
		&& doc.closest(node, ".kg-row.wip").is_none()
}

/// Whether `node` is hidden or excluded by solo filtering (Refs rows / chips /
/// remote headers marked `.hidden`, `.vis-hidden`, `.dimmed`, or `.vis-dim`).
fn is_hidden_or_dimmed(doc: &Document, node: NodeId) -> bool {
	doc.has_class(node, "hidden")
		|| doc.has_class(node, "vis-hidden")
		|| doc.has_class(node, "dimmed")
		|| doc.has_class(node, "vis-dim")
}

/// Arms a ref drag from a document-only pointer-down handler.
pub(super) fn arm_doc(doc: &mut Document, ev: &Event, origin: &Origin, target: &RefTarget) {
	if ev.button == PointerButton::Primary
		&& !ev.mods.secondary
		&& !target.name.is_empty()
		&& !target.remote_header
		&& doc.attr(ev.current, "data-ref").is_some()
		&& doc.attr(ev.current, "data-remote-header").is_none()
		&& is_interactive_ref_node(doc, ev.current)
	{
		let from_popover = doc.closest(ev.current, ".kg-ref-pop").is_some();
		doc.emit(ev.current, RefDragArm {
			origin: origin.clone(),
			source: target.clone(),
			point: Vec2::new(ev.x, ev.y),
			from_popover,
		});
	}
}

/// Makes `node` a draggable ref of `origin`'s repository and a drop target
/// using only [`Document`] access (for retained `ui!(patch ...)` renders).
///
/// Remote header targets (`target.remote_header`) are wired as drop targets
/// only (not draggable sources).
pub fn attach_doc(doc: &mut Document, origin: &Origin, node: NodeId, target: &RefTarget) {
	doc.patch_attr(node, "data-ref", target.name.as_str());
	doc.patch_attr(node, "data-repo", repo_key(origin));
	if target.tag {
		doc.patch_attr(node, "data-tag", true);
	} else {
		doc.remove_attr(node, "data-tag");
	}
	if let Some(remotes) = encode_remotes(&target.remotes) {
		doc.patch_attr(node, "data-remotes", remotes);
	} else {
		doc.remove_attr(node, "data-remotes");
	}
	if target.remote_header {
		doc.patch_attr(node, "data-remote-header", "1");
	} else {
		doc.remove_attr(node, "data-remote-header");
	}
	if target.detached {
		doc.patch_attr(node, "data-detached", "1");
	} else {
		doc.remove_attr(node, "data-detached");
	}
	if !target.remote_header {
		let source = target.clone();
		let origin = origin.clone();
		doc.bind_event::<RefDragArm, _>(node, EventKind::PointerDown, move |doc, ev| {
			arm_doc(doc, ev, &origin, &source);
		});
	}
}

/// Makes `node` a draggable ref of `origin`'s repository and a drop target.
pub fn attach(app: &mut Tern, origin: &Origin, node: NodeId, target: &RefTarget) {
	attach_doc(&mut app.ui, origin, node, target);
}

/// Whether a drag just ended on this press (the click that follows is not
/// a click on the row).
pub fn swallow_click(app: &mut Tern) -> bool {
	std::mem::take(&mut app.git.dragged)
}

/// Cancels the press or drag in progress; returns whether a ghost was
/// showing.
///
/// Esc, the window losing focus, a canceled press and the ghost losing the
/// pointer land here: the highlight goes, the ghost fades out and the
/// release that follows clicks nothing.
pub fn cancel(app: &mut Tern) -> bool {
	let Some(drag) = app.git.drag.take() else {
		return false;
	};
	let moving = drag.ghost.is_some();
	finish(app, drag::Finish::Cancel(drag), Vec2::ZERO);
	moving
}

/// Ensures the active drag's cached [`DropIndex`] (including its precomputed
/// `smart_visible_refs`) matches the repository's current `version`,
/// rebuilding only on drag start or when repository state changes.
fn ensure_drop_index(app: &mut Tern) {
	let Tern { git, session, .. } = app;
	let Some(drag) = git.drag.as_mut() else {
		return;
	};
	let repo = session.repos.get(&drag.origin.root);
	let current = repo.map(|r| r.version);
	if drag.repo_version == current && (drag.drop_index.is_some() || current.is_none()) {
		return;
	}
	drag.repo_version = current;
	drag.drop_index = repo.map(|r| DropIndex::new(&r.snap, Some(&r.visibility), &drag.source));
}

/// Collects static DOM scope roots (this repository's mounted graphs and the
/// Files pane's Refs tab when open) once at drag start.
fn collect_repo_scopes(app: &Tern, origin: &Origin) -> Vec<NodeId> {
	let mut scopes = Vec::new();
	if let Some(id) = origin.block
		&& let Some(v) = super::view(app, id)
		&& app.ui.contains(v.regions.graph)
	{
		scopes.push(v.regions.graph);
	}
	for id in super::blocks(app) {
		if super::root(app, id).as_ref() == Some(&origin.root)
			&& let Some(v) = super::view(app, id)
			&& app.ui.contains(v.regions.graph)
			&& !scopes.contains(&v.regions.graph)
		{
			scopes.push(v.regions.graph);
		}
	}
	if crate::view::files::is_open(app)
		&& crate::view::files::tab(app) == crate::filetree::FilesTab::Refs
	{
		let refs_host = crate::view::files::tab_body(app, crate::filetree::FilesTab::Refs);
		if app.ui.contains(refs_host) {
			scopes.push(refs_host);
		}
	}
	scopes
}

/// Follows the pointer: starts the drag past the threshold (the ghost takes
/// the pointer capture), moves the ghost, highlights the ref under the
/// pointer. A drag whose release never came (the button is up) cancels.
fn drag_move(app: &mut Tern, x: f32, y: f32) {
	if app.git.drag.is_none() {
		return;
	}
	if app.ui.input().pressed() != Some(PointerButton::Primary) {
		cancel(app);
		return;
	}
	let (block_id, needs_ghost) = {
		let Some(drag) = &mut app.git.drag else {
			return;
		};
		if drag.ghost.is_none() && !drag.arm.advance(Vec2::new(x, y)) {
			return;
		}
		(drag.origin.block, drag.ghost.is_none())
	};
	let _span = tracing::trace_span!("git_ref_drag", id = block_id).entered();
	if needs_ghost {
		let (origin, from_popover, name, tag, detached) = {
			let Some(drag) = app.git.drag.as_ref() else {
				return;
			};
			let name = if drag.source.detached {
				format!("HEAD ({})", stencil_git::model::short(&drag.source.name))
			} else {
				drag.source.name.clone()
			};
			(drag.origin.clone(), drag.from_popover, name, drag.source.tag, drag.source.detached)
		};
		if from_popover {
			super::graph::close_ref_popover_every(app);
		}
		let body = app.ui.body();
		let ghost = app.ui.create(Tag::Div);
		app.ui.append(body, ghost);
		ui!(patch &mut app.ui, ghost =>
			<div class="drag-ghost">
				if detached { <i:commit/> } else if tag { <i:tag/> } else { <i:branch/> }
				<span>{name}</span>
			</div>
		);
		app.ui
			.attach_component_sheets(ghost, "tn-git-drag", &[super::GRAPH]);
		drag::capture(&mut app.ui, ghost);
		let zoom = app.ui.zoom_of(ghost);
		let scopes = collect_repo_scopes(app, &origin);
		if let Some(drag) = &mut app.git.drag {
			drag.ghost = Some(ghost);
			drag.zoom = zoom;
			drag.scopes = scopes;
		}
		ensure_drop_index(app);
		let Tern { ui, git, .. } = app;
		if let Some(drag) = git.drag.as_mut() {
			drag.droppables = mark_droppables_in(ui, drag);
		}
	} else {
		ensure_drop_index(app);
	}
	let open_popover = {
		let Tern { ui, git, .. } = app;
		let Some(drag) = git.drag.as_mut() else {
			return;
		};
		if let Some(ghost) = drag.ghost {
			// Window px, in the ghost's zoomed px (`--tn-zoom`), using cached
			// zoom.
			let z = drag.zoom;
			ui.style(ghost)
				.set(P::Left, z.local(x + 12.0))
				.set(P::Top, z.local(y + 10.0));
		}
		let over = target_node_at(ui, &drag.repo_key, &drag.source, drag.drop_index.as_ref(), x, y);
		if over != drag.over {
			if let Some(prev) = drag.over
				&& ui.contains(prev)
			{
				ui.remove_class(prev, "drop-target");
			}
			if let Some(new) = over {
				ui.add_class(new, "drop-target");
			}
			drag.over = over;
		}
		more_at_in(ui, &drag.repo_key, x, y).filter(|(_, commit, _)| {
			drag
				.drop_index
				.as_ref()
				.and_then(|idx| idx.source_oid.as_deref())
				!= Some(commit.as_str())
		})
	};
	if let Some((block, commit, anchor)) = open_popover {
		super::graph::open_ref_popover_for_drag(app, block, &commit, anchor);
	}
	edge_scroll(app, Vec2::new(x, y));
}

/// Tracks the scrollable list under the pointer and schedules an edge tick.
fn edge_scroll(app: &mut Tern, point: Vec2) {
	let Tern { ui, git, .. } = app;
	let Some(d) = git.drag.as_mut() else {
		return;
	};
	let zoom = d.zoom.factor();
	let scroller = ui.hit_test(point.x, point.y).and_then(|hit| {
		[".ks-sub", ".ks-list", ".kg-scroll"]
			.into_iter()
			.filter_map(|selector| ui.closest(hit, selector))
			.find(|&node| ui.max_scroll(node)[1] > 0.0)
	});
	let scroll = scroller.and_then(|node| {
		let rect = ui.rect_now(node).raw();
		let speed = drag::edge_speed(point.y, rect.y, rect.h, zoom, 24.0, 14.0);
		(speed != 0.0).then_some((node, speed))
	});
	d.pointer = point;
	d.scroller = scroll.map(|(node, _)| node);
	let (owner, speed) = scroll.unwrap_or_else(|| (ui.root(), 0.0));
	d.scroll.update(ui, owner, speed, |doc| {
		crate::view::defer(doc, scroll_tick);
	});
}

/// Scrolls the hovered list and updates its highlighted ref.
fn scroll_tick(app: &mut Tern) {
	let (node, point, speed) = {
		let Some(d) = app.git.drag.as_mut() else {
			return;
		};
		let speed = d.scroll.tick();
		let Some(node) = d.scroller else {
			return;
		};
		(node, d.pointer, speed)
	};
	if speed == 0.0 || !app.ui.contains(node) {
		return;
	}
	let before_y = app.ui.node(node).scroll.y;
	drag::scroll(&mut app.ui, node, speed);
	let after_y = app.ui.node(node).scroll.y;
	drag_move(app, point.x, point.y);
	if (after_y - before_y).abs() < 0.5 {
		return;
	}
	let should_refresh = app
		.git
		.drag
		.as_ref()
		.is_some_and(|d| match d.last_scroll_y {
			Some((prev_node, prev_y)) if prev_node == node => {
				(after_y - prev_y).abs() >= SCROLL_REFRESH_STRIDE * d.zoom.factor()
			},
			_ => true,
		});
	if should_refresh {
		if let Some(d) = app.git.drag.as_mut() {
			d.last_scroll_y = Some((node, after_y));
		}
		refresh_droppables(app);
	}
}

/// Re-applies `.droppable` across mounted ref targets if a ref drag is active
/// (e.g. after rows mount during virtual scroll, refresh mid-drag, or a
/// `.kg-ref-pop` popover opens).
pub(super) fn refresh_droppables(app: &mut Tern) {
	if app.git.drag.as_ref().is_none_or(|d| d.ghost.is_none()) {
		return;
	}
	ensure_drop_index(app);
	let Tern { ui, git, .. } = app;
	let Some(drag) = git.drag.as_mut() else {
		return;
	};
	let old = std::mem::take(&mut drag.droppables);
	let next = mark_droppables_in(ui, drag);
	if !old.is_empty() {
		let next_set: HashSet<NodeId> = next.iter().copied().collect();
		for node in old {
			if !next_set.contains(&node) && ui.contains(node) {
				ui.remove_class(node, "droppable");
			}
		}
	}
	drag.droppables = next;
}

/// Ends the press: a drag released over another ref of its repository
/// opens the drop menu, anywhere else it cancels.
fn drag_end(app: &mut Tern, x: f32, y: f32) {
	if app.git.drag.as_ref().is_some_and(|d| d.ghost.is_some()) {
		ensure_drop_index(app);
	}
	let Some(drag) = app.git.drag.take() else {
		return;
	};
	finish(app, drag::Finish::Commit(drag), Vec2::new(x, y));
}

/// Dispatches ref drop and cancellation through the shared lifecycle.
fn finish(app: &mut Tern, outcome: drag::Finish<RefDrag>, point: Vec2) {
	drag::finish(app, outcome, move |app, drag| commit(app, drag, point), cancel_press, None);
}

/// Clears a canceled ref drag.
fn cancel_press(app: &mut Tern, drag: RefDrag) {
	let mut scroll = drag.scroll;
	scroll.stop(&mut app.ui);
	clear_droppables(app, &drag.droppables);
	let RefDrag { ghost: Some(ghost), over, .. } = drag else {
		return;
	};
	app.git.dragged = true;
	unhighlight(app, over);
	super::graph::close_ref_popover_every(app);
	app.ui.release_pointer_capture();
	fade_out(app, ghost);
}

/// Opens the ref drop menu for a valid target.
fn commit(app: &mut Tern, drag: RefDrag, point: Vec2) {
	let mut scroll = drag.scroll;
	scroll.stop(&mut app.ui);
	clear_droppables(app, &drag.droppables);
	let RefDrag { origin, repo_key, source, drop_index, ghost: Some(ghost), over, .. } = drag else {
		return;
	};
	let _span = tracing::trace_span!("git_ref_drop", id = origin.block).entered();
	app.git.dragged = true;
	unhighlight(app, over);
	let target = target_at(app, &repo_key, point.x, point.y).filter(|(_, t)| {
		!source.name.is_empty()
			&& !t.name.is_empty()
			&& !source.remote_header
			&& !same_ref_identity(&source, t)
			&& drop_index.as_ref().is_none_or(|idx| idx.allows(&source, t))
	});
	super::graph::close_ref_popover_every(app);
	match target {
		Some((_, target)) => {
			app.ui.remove(ghost);
			super::menus::drop_ref(app, &origin, &source, &target, point.x, point.y);
		},
		None => fade_out(app, ghost),
	}
}

/// Whether `a` and `b` denote the same logical ref target (ignoring coalesced
/// remote lists so dragging `main` from Refs onto coalesced `main +
/// origin/main` in the graph is still recognized as a self-drop).
fn same_ref_identity(a: &RefTarget, b: &RefTarget) -> bool {
	a.tag == b.tag
		&& a.remote_header == b.remote_header
		&& a.detached == b.detached
		&& a.name == b.name
}

/// Resolves the commit OID that `target` points to in `snap` (`None` for
/// remote headers or unresolved names).
fn ref_oid<'a>(snap: &'a Snapshot, target: &'a RefTarget) -> Option<&'a str> {
	if target.remote_header {
		return None;
	}
	if target.detached {
		return (!target.name.is_empty())
			.then_some(target.name.as_str())
			.or_else(|| snap.head.oid());
	}
	if target.tag {
		snap
			.tags
			.iter()
			.find(|t| t.name == target.name)
			.map(|t| t.target.as_str())
	} else {
		snap
			.branches
			.iter()
			.find(|b| b.name == target.name)
			.map(|b| b.target.as_str())
	}
}

/// Whether `target` is visible in the graph under `vis` (returns `true`
/// whenever no visibility filter is active).
#[cfg(test)]
fn is_target_visible(snap: &Snapshot, vis: &RefVisibility, target: &RefTarget) -> bool {
	if !vis.is_filtered() {
		return true;
	}
	if target.remote_header {
		return ref_visible_in_graph(
			vis.is_soloing(),
			vis.is_remote_soloed(&target.name),
			vis.is_remote_hidden(&target.name),
		);
	}
	if target.detached {
		let soloed = vis.is_ref_soloed("HEAD", None) || vis.smart_branches;
		return ref_visible_in_graph(vis.is_soloing(), soloed, false);
	}
	if target.tag {
		return snap
			.tags
			.iter()
			.find(|t| t.name == target.name)
			.is_none_or(|t| vis.is_tag_visible(t));
	}
	let smart_set = super::refs::smart_visible_refs(snap, vis);
	let branch_visible = |name: &str| {
		snap
			.branches
			.iter()
			.find(|b| b.name == name)
			.is_none_or(|b| vis.is_branch_visible(b, smart_set.as_ref()))
	};
	branch_visible(&target.name) || target.remotes.iter().any(|r| branch_visible(r))
}

/// Lightweight borrowed view of a mounted `[data-ref]` target node for
/// zero-allocation eligibility checks in [`DropIndex::allows_candidate`].
#[derive(Clone, Copy)]
struct DropCandidate<'a> {
	name:          &'a str,
	tag:           bool,
	remotes:       Option<&'a str>,
	remote_header: bool,
	detached:      bool,
}

/// Owned, pre-indexed drop eligibility context built once at drag start (and
/// invalidated only when `RepoSession::version` changes) so both
/// [`mark_droppables_in`] and [`drag_move`] run in O(1) per node without
/// recomputing `smart_visible_refs`.
#[derive(Debug)]
struct DropIndex {
	locals:                HashSet<String>,
	remotes:               HashSet<String>,
	remote_with_web:       HashSet<String>,
	branch_oids:           HashMap<String, String>,
	tag_oids:              HashMap<String, String>,
	head_oid:              Option<String>,
	hidden_branches:       HashSet<String>,
	hidden_tags:           HashSet<String>,
	hidden_remote_headers: HashSet<String>,
	detached_visible:      bool,
	source_oid:            Option<String>,
	source_local:          bool,
	source_remote:         bool,
}

impl DropIndex {
	fn new(snap: &Snapshot, vis: Option<&RefVisibility>, source: &RefTarget) -> Self {
		let mut locals = HashSet::default();
		let mut branch_oids = HashMap::default();
		let remotes: HashSet<String> = snap.remotes.iter().map(|r| r.name.clone()).collect();
		let web_remotes: HashSet<&str> = snap
			.remotes
			.iter()
			.filter(|r| menus::remote_page(&r.url).is_some())
			.map(|r| r.name.as_str())
			.collect();
		let mut remote_with_web = HashSet::default();
		let mut source_remote = false;
		for b in &snap.branches {
			branch_oids.insert(b.name.clone(), b.target.clone());
			if let Some(remote) = b.remote.as_deref() {
				if !source.tag && !source.remote_header && !source.detached && b.name == source.name {
					source_remote = true;
				}
				if web_remotes.contains(remote) {
					remote_with_web.insert(b.name.clone());
				}
			} else {
				locals.insert(b.name.clone());
			}
		}
		let tag_oids: HashMap<String, String> = snap
			.tags
			.iter()
			.map(|t| (t.name.clone(), t.target.clone()))
			.collect();
		let mut hidden_branches = HashSet::default();
		let mut hidden_tags = HashSet::default();
		let mut hidden_remote_headers = HashSet::default();
		let detached_visible = if let Some(vis) = vis.filter(|v| v.is_filtered()) {
			let smart_set = super::refs::smart_visible_refs(snap, vis);
			for b in &snap.branches {
				if !vis.is_branch_visible(b, smart_set.as_ref()) {
					hidden_branches.insert(b.name.clone());
				}
			}
			for t in &snap.tags {
				if !vis.is_tag_visible(t) {
					hidden_tags.insert(t.name.clone());
				}
			}
			for r in &snap.remotes {
				if !ref_visible_in_graph(
					vis.is_soloing(),
					vis.is_remote_soloed(&r.name),
					vis.is_remote_hidden(&r.name),
				) {
					hidden_remote_headers.insert(r.name.clone());
				}
			}
			let soloed = vis.is_ref_soloed("HEAD", None) || vis.smart_branches;
			ref_visible_in_graph(vis.is_soloing(), soloed, false)
		} else {
			true
		};
		let source_oid = ref_oid(snap, source).map(str::to_owned);
		let source_local = !source.tag
			&& !source.remote_header
			&& !source.detached
			&& locals.contains(source.name.as_str());
		Self {
			locals,
			remotes,
			remote_with_web,
			branch_oids,
			tag_oids,
			head_oid: snap.head.oid().map(str::to_owned),
			hidden_branches,
			hidden_tags,
			hidden_remote_headers,
			detached_visible,
			source_oid,
			source_local,
			source_remote,
		}
	}

	fn allows_candidate(&self, source: &RefTarget, target: DropCandidate<'_>) -> bool {
		if source.name.is_empty()
			|| target.name.is_empty()
			|| source.remote_header
			|| (source.tag == target.tag
				&& source.remote_header == target.remote_header
				&& source.detached == target.detached
				&& source.name == target.name)
		{
			return false;
		}
		if target.remote_header {
			if self.hidden_remote_headers.contains(target.name) {
				return false;
			}
			return self.source_local && self.remotes.contains(target.name);
		}
		if target.detached {
			if !self.detached_visible {
				return false;
			}
		} else if target.tag {
			if self.hidden_tags.contains(target.name) {
				return false;
			}
		} else if self.hidden_branches.contains(target.name) {
			let any_visible_remote = target.remotes.is_some_and(|raw| {
				raw.split(REMOTES_SEP)
					.any(|r| !r.is_empty() && !self.hidden_branches.contains(r))
			});
			if !any_visible_remote {
				return false;
			}
		}
		let target_oid = if target.detached {
			Some(target.name)
				.filter(|s| !s.is_empty())
				.or(self.head_oid.as_deref())
		} else if target.tag {
			self.tag_oids.get(target.name).map(String::as_str)
		} else {
			self.branch_oids.get(target.name).map(String::as_str)
		};
		if let (Some(src_oid), Some(dst_oid)) = (self.source_oid.as_deref(), target_oid)
			&& src_oid == dst_oid
		{
			return false;
		}
		if target.detached {
			return self.source_local;
		}
		let target_local = !target.tag && self.locals.contains(target.name);
		if target_local || self.source_local {
			return true;
		}
		if source.tag || target.tag || source.detached || !self.source_remote {
			return false;
		}
		self.remote_with_web.contains(target.name)
			|| target.remotes.is_some_and(|raw| {
				raw.split(REMOTES_SEP)
					.any(|r| !r.is_empty() && self.remote_with_web.contains(r))
			})
	}

	fn allows(&self, source: &RefTarget, target: &RefTarget) -> bool {
		let encoded = encode_remotes(&target.remotes);
		self.allows_candidate(source, DropCandidate {
			name:          &target.name,
			tag:           target.tag,
			remotes:       encoded.as_deref(),
			remote_header: target.remote_header,
			detached:      target.detached,
		})
	}
}

/// Pure eligibility predicate verified against [`DropIndex::allows`] in tests.
#[cfg(test)]
fn can_drop_in_snap(snap: &Snapshot, source: &RefTarget, target: &RefTarget) -> bool {
	if source.name.is_empty()
		|| target.name.is_empty()
		|| source.remote_header
		|| same_ref_identity(source, target)
	{
		return false;
	}
	if !target.remote_header
		&& let (Some(src_oid), Some(dst_oid)) = (ref_oid(snap, source), ref_oid(snap, target))
		&& src_oid == dst_oid
	{
		return false;
	}
	let is_local = |r: &RefTarget| {
		!r.tag
			&& !r.remote_header
			&& !r.detached
			&& snap
				.branches
				.iter()
				.any(|b| b.remote.is_none() && b.name == r.name)
	};
	let source_local = is_local(source);
	if target.remote_header {
		return source_local && snap.remotes.iter().any(|r| r.name == target.name);
	}
	if target.detached {
		return source_local;
	}
	let target_local = is_local(target);
	if target_local || source_local {
		return true;
	}
	if source.tag || target.tag || source.detached {
		return false;
	}
	let source_remote = snap
		.branches
		.iter()
		.any(|b| b.remote.is_some() && b.name == source.name);
	if !source_remote {
		return false;
	}
	let has_web_remote = |branch_name: &str| {
		snap
			.branches
			.iter()
			.find(|b| b.remote.is_some() && b.name == branch_name)
			.and_then(|b| b.remote.as_deref())
			.is_some_and(|rn| {
				snap
					.remotes
					.iter()
					.any(|r| r.name == rn && menus::remote_page(&r.url).is_some())
			})
	};
	has_web_remote(&target.name) || target.remotes.iter().any(|r| has_web_remote(r))
}

/// Broadcasts `.droppable` across cached repo scopes (plus any open
/// `.kg-ref-pop` popover) using the drag's cached [`DropIndex`].
fn mark_droppables_in(ui: &mut Document, drag: &RefDrag) -> Vec<NodeId> {
	let mut scopes: Vec<NodeId> = drag
		.scopes
		.iter()
		.copied()
		.filter(|&scope| ui.contains(scope))
		.collect();
	let body = ui.body();
	for &child in ui.children(body) {
		if ui.has_class(child, "kg-ref-pop") && !scopes.contains(&child) {
			scopes.push(child);
		}
	}
	let mut nodes = Vec::new();
	if scopes.is_empty() {
		if let Ok(found) = ui.query_all("[data-ref]") {
			nodes = found;
		}
	} else {
		for scope in scopes {
			if let Ok(found) = ui.query_all_in(scope, "[data-ref]") {
				nodes.extend(found);
			}
		}
	}
	let repo = drag.repo_key.as_str();
	let source = &drag.source;
	let drop_index = drag.drop_index.as_ref();
	let mut marked = Vec::new();
	for node in nodes {
		if !is_interactive_ref_node(ui, node) || is_hidden_or_dimmed(ui, node) {
			continue;
		}
		let matches_repo = ui
			.attr(node, "data-repo")
			.and_then(|v| v.text().map(|t| t == repo))
			== Some(true);
		if !matches_repo {
			continue;
		}
		let tag = ui.attr(node, "data-tag").is_some();
		let remote_header = ui.attr(node, "data-remote-header").is_some();
		let detached = ui.attr(node, "data-detached").is_some();
		let droppable = {
			let Some(name_attr) = ui.attr(node, "data-ref") else {
				continue;
			};
			let Some(name) = name_attr.text() else {
				continue;
			};
			let remotes_attr = ui.attr(node, "data-remotes").and_then(|v| v.text());
			if name.is_empty()
				|| source.name.is_empty()
				|| source.remote_header
				|| (source.tag == tag
					&& source.remote_header == remote_header
					&& source.detached == detached
					&& source.name == name.as_ref())
			{
				false
			} else if let Some(index) = drop_index {
				index.allows_candidate(source, DropCandidate {
					name: name.as_ref(),
					tag,
					remotes: remotes_attr.as_deref(),
					remote_header,
					detached,
				})
			} else {
				true
			}
		};
		if droppable {
			if !ui.has_class(node, "droppable") {
				ui.add_class(node, "droppable");
			}
			marked.push(node);
		}
	}
	marked
}

/// Clears `.droppable` from every previously highlighted drop target.
fn clear_droppables(app: &mut Tern, droppables: &[NodeId]) {
	for &node in droppables {
		if app.ui.contains(node) {
			app.ui.remove_class(node, "droppable");
		}
	}
}

/// Clears the drop-target highlight from `over` (when it is still there).
fn unhighlight(app: &mut Tern, over: Option<NodeId>) {
	if let Some(over) = over
		&& app.ui.contains(over)
	{
		app.ui.remove_class(over, "drop-target");
	}
}

/// Removes a canceled drag's ghost after its fade.
fn fade_out(app: &mut Tern, ghost: NodeId) {
	app.ui.add_class(ghost, "out");
	app.ui.after_for(ghost, FADE_MS, move |doc| {
		if doc.contains(ghost) {
			doc.remove(ghost);
		}
	});
}

/// The eligible ref element of `repo_key` under viewport point (`x`, `y`),
/// checked directly against the cached [`DropIndex`] with zero allocations and
/// zero layout flushes.
fn target_node_at(
	ui: &mut Document,
	repo_key: &str,
	source: &RefTarget,
	drop_index: Option<&DropIndex>,
	x: f32,
	y: f32,
) -> Option<NodeId> {
	drag::target(ui, Vec2::new(x, y), |ui, hit| {
		let node = ui
			.inclusive_ancestors(hit)
			.find(|&n| ui.attr(n, "data-ref").is_some())?;
		if !is_interactive_ref_node(ui, node) || is_hidden_or_dimmed(ui, node) {
			return None;
		}
		if ui.attr(node, "data-repo")?.text()?.as_ref() != repo_key {
			return None;
		}
		let name = ui.attr(node, "data-ref")?.text()?;
		if name.is_empty() || source.name.is_empty() || source.remote_header {
			return None;
		}
		let tag = ui.attr(node, "data-tag").is_some();
		let remote_header = ui.attr(node, "data-remote-header").is_some();
		let detached = ui.attr(node, "data-detached").is_some();
		if source.tag == tag
			&& source.remote_header == remote_header
			&& source.detached == detached
			&& source.name == name.as_ref()
		{
			return None;
		}
		let remotes = ui.attr(node, "data-remotes").and_then(|v| v.text());
		let allowed = drop_index.is_none_or(|idx| {
			idx.allows_candidate(source, DropCandidate {
				name: name.as_ref(),
				tag,
				remotes: remotes.as_deref(),
				remote_header,
				detached,
			})
		});
		allowed.then_some(node)
	})
}

/// The ref element of `repo_key` under viewport point (`x`, `y`) and its
/// decoded [`RefTarget`] (called once on drop).
fn target_at(app: &mut Tern, repo_key: &str, x: f32, y: f32) -> Option<(NodeId, RefTarget)> {
	drag::target(&mut app.ui, Vec2::new(x, y), |ui, hit| {
		let node = ui
			.inclusive_ancestors(hit)
			.find(|&n| ui.attr(n, "data-ref").is_some())?;
		if !is_interactive_ref_node(ui, node) || is_hidden_or_dimmed(ui, node) {
			return None;
		}
		if ui.attr(node, "data-repo")?.text()?.as_ref() != repo_key {
			return None;
		}
		let name = ui.attr(node, "data-ref")?.text()?.into_owned();
		if name.is_empty() {
			return None;
		}
		let tag = ui.attr(node, "data-tag").is_some();
		let remote_header = ui.attr(node, "data-remote-header").is_some();
		let detached = ui.attr(node, "data-detached").is_some();
		let remotes = ui
			.attr(node, "data-remotes")
			.and_then(|v| v.text().map(|t| decode_remotes(t.as_ref())))
			.unwrap_or_default();
		Some((node, RefTarget { name, tag, remotes, remote_header, detached }))
	})
}

/// The collapsed `+N` ref overflow chip of `repo_key` under viewport point
/// (`x`, `y`), returning `(block_id, commit_sha, chip_node)`.
fn more_at_in(ui: &mut Document, repo_key: &str, x: f32, y: f32) -> Option<(u64, String, NodeId)> {
	drag::target(ui, Vec2::new(x, y), |ui, hit| {
		let node = ui
			.inclusive_ancestors(hit)
			.find(|&n| ui.attr(n, "data-more-commit").is_some())?;
		if ui.attr(node, "data-repo")?.text()?.as_ref() != repo_key {
			return None;
		}
		let commit = ui.attr(node, "data-more-commit")?.text()?.into_owned();
		let block = ui
			.attr(node, "data-more-block")?
			.text()?
			.parse::<u64>()
			.ok()?;
		Some((block, commit, node))
	})
}

#[cfg(test)]
mod tests {
	use stencil_git::model::{Branch, Head, Remote, Tag as GitTag};

	use super::*;

	fn branch(name: &str, remote: Option<&str>, target: &str, current: bool) -> Branch {
		Branch {
			name: name.to_owned(),
			remote: remote.map(str::to_owned),
			target: target.to_owned(),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone: false,
			current,
		}
	}

	fn sample_snap() -> Snapshot {
		Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(String::from("1111111")) },
			branches: vec![
				branch("main", None, "1111111", true),
				branch("colocated", None, "1111111", false),
				branch("feature", None, "3333333", false),
				branch("origin/main", Some("origin"), "1111111", false),
				branch("origin/feat", Some("origin"), "4444444", false),
				branch("backup/main", Some("backup"), "5555555", false),
			],
			tags: vec![
				GitTag {
					name:      String::from("v1.0.0"),
					target:    String::from("1111111"),
					annotated: false,
					subject:   None,
				},
				GitTag {
					name:      String::from("v2.0.0"),
					target:    String::from("2222222"),
					annotated: true,
					subject:   Some(String::from("Release 2.0")),
				},
			],
			remotes: vec![
				Remote {
					name:     String::from("origin"),
					url:      String::from("https://github.com/acme/repo.git"),
					push_url: None,
				},
				Remote {
					name:     String::from("backup"),
					url:      String::from("/tmp/backup.git"),
					push_url: None,
				},
			],
			..Snapshot::default()
		}
	}

	#[test]
	fn drop_rules_match_index_across_all_target_kinds() {
		let snap = sample_snap();
		let refs = [
			RefTarget::branch("main"),
			RefTarget::branch("colocated"),
			RefTarget::branch("feature"),
			RefTarget::coalesced("main", vec![String::from("origin/main")]),
			RefTarget::branch("origin/main"),
			RefTarget::branch("origin/feat"),
			RefTarget::branch("backup/main"),
			RefTarget::coalesced("backup/main", vec![
				String::from("backup/main"),
				String::from("origin/main"),
			]),
			RefTarget::tag("v1.0.0"),
			RefTarget::tag("v2.0.0"),
			RefTarget::remote_header("origin"),
			RefTarget::remote_header("backup"),
			RefTarget::remote_header("unknown"),
			RefTarget::detached("2222222"),
			RefTarget::detached("1111111"),
		];
		for src in &refs {
			let idx = DropIndex::new(&snap, None, src);
			for dst in &refs {
				assert_eq!(
					can_drop_in_snap(&snap, src, dst),
					idx.allows(src, dst),
					"mismatch for {src:?} -> {dst:?}"
				);
			}
		}

		// Non-HEAD local branch onto tag at different commit is allowed.
		assert!(can_drop_in_snap(&snap, &RefTarget::branch("feature"), &RefTarget::tag("v1.0.0")));
		// HEAD local branch onto tag at different commit is allowed.
		assert!(can_drop_in_snap(&snap, &RefTarget::branch("main"), &RefTarget::tag("v2.0.0")));
		// Hosted remote branch onto hosted remote branch (different commits) is
		// allowed (Start PR).
		assert!(can_drop_in_snap(
			&snap,
			&RefTarget::branch("origin/feat"),
			&RefTarget::branch("origin/main"),
		));
		// Remote branch onto non-hosted local path remote is disallowed.
		assert!(!can_drop_in_snap(
			&snap,
			&RefTarget::branch("origin/feat"),
			&RefTarget::branch("backup/main"),
		));
		// Self-drop is disallowed.
		assert!(!can_drop_in_snap(
			&snap,
			&RefTarget::branch("origin/main"),
			&RefTarget::branch("origin/main"),
		));
		// Tag onto tag and remote onto tag are disallowed.
		assert!(!can_drop_in_snap(&snap, &RefTarget::tag("v1.0.0"), &RefTarget::tag("v2.0.0")));
		assert!(!can_drop_in_snap(
			&snap,
			&RefTarget::branch("origin/main"),
			&RefTarget::tag("v2.0.0")
		));
		assert!(!can_drop_in_snap(
			&snap,
			&RefTarget::tag("v2.0.0"),
			&RefTarget::branch("origin/main")
		));
	}

	#[test]
	fn same_sha_drops_are_rejected_except_remote_header() {
		let snap = sample_snap();
		let main = RefTarget::branch("main");
		// Co-located local branch on the same commit is rejected.
		assert!(!can_drop_in_snap(&snap, &main, &RefTarget::branch("colocated")));
		// Local -> remote tracking branch on the same commit is rejected.
		assert!(!can_drop_in_snap(&snap, &main, &RefTarget::branch("origin/main")));
		// Local -> tag on the same commit is rejected.
		assert!(!can_drop_in_snap(&snap, &main, &RefTarget::tag("v1.0.0")));
		// Local -> detached HEAD on the same commit is rejected.
		assert!(!can_drop_in_snap(&snap, &main, &RefTarget::detached("1111111")));
		// Local -> remote header is ALWAYS valid for push even when origin/main
		// is at the same SHA.
		assert!(can_drop_in_snap(&snap, &main, &RefTarget::remote_header("origin")));
	}

	#[test]
	fn local_to_remote_header_and_detached_and_coalesced() {
		let snap = sample_snap();
		let main = RefTarget::branch("main");
		let feature = RefTarget::branch("feature");
		let origin_hdr = RefTarget::remote_header("origin");
		let detached_other = RefTarget::detached("2222222");
		let coalesced_main = RefTarget::coalesced("main", vec![String::from("origin/main")]);

		// Local -> RemoteHeader: valid for configured remotes only.
		assert!(can_drop_in_snap(&snap, &main, &origin_hdr));
		assert!(can_drop_in_snap(&snap, &feature, &RefTarget::remote_header("backup")));
		assert!(!can_drop_in_snap(&snap, &main, &RefTarget::remote_header("nonexistent")));
		// Remote / tag / detached -> RemoteHeader are rejected; RemoteHeader
		// cannot be source.
		assert!(!can_drop_in_snap(&snap, &RefTarget::branch("origin/feat"), &origin_hdr));
		assert!(!can_drop_in_snap(&snap, &RefTarget::tag("v2.0.0"), &origin_hdr));
		assert!(!can_drop_in_snap(&snap, &detached_other, &origin_hdr));
		assert!(!can_drop_in_snap(&snap, &origin_hdr, &feature));

		// Local -> Detached (different commit) is valid; remote/tag -> Detached
		// rejected.
		assert!(can_drop_in_snap(&snap, &main, &detached_other));
		assert!(!can_drop_in_snap(&snap, &RefTarget::branch("origin/feat"), &detached_other));
		assert!(!can_drop_in_snap(&snap, &RefTarget::tag("v1.0.0"), &detached_other));
		// Detached -> Local (different commit) is valid for fast-forward/merge.
		assert!(can_drop_in_snap(&snap, &detached_other, &main));

		// Local -> Coalesced Local+Remote: valid for different commit, rejected
		// for self/same SHA.
		assert!(can_drop_in_snap(&snap, &feature, &coalesced_main));
		assert!(!can_drop_in_snap(&snap, &main, &coalesced_main));
		assert!(!can_drop_in_snap(&snap, &RefTarget::branch("colocated"), &coalesced_main));

		// Remote -> multi-remote coalesced chip with one hosted remote allows PR
		// drop.
		let coalesced_multi = RefTarget::coalesced("backup/main", vec![
			String::from("backup/main"),
			String::from("origin/main"),
		]);
		assert!(can_drop_in_snap(&snap, &RefTarget::branch("origin/feat"), &coalesced_multi));
	}

	#[test]
	fn visibility_filters_exclude_hidden_and_unsoloed_targets() {
		let snap = sample_snap();
		let main = RefTarget::branch("main");
		let feature = RefTarget::branch("feature");
		let origin_hdr = RefTarget::remote_header("origin");
		let backup_hdr = RefTarget::remote_header("backup");
		let tag_v2 = RefTarget::tag("v2.0.0");

		// Explicitly hidden branch & remote are excluded in both DropIndex and
		// is_target_visible.
		let mut vis = RefVisibility::default();
		vis.exclude_refs.push(String::from("refs/heads/feature"));
		vis.exclude_remotes_by_name.push(String::from("backup"));
		vis.exclude_tags = true;
		let idx = DropIndex::new(&snap, Some(&vis), &main);
		assert!(!is_target_visible(&snap, &vis, &feature));
		assert!(!idx.allows(&main, &feature));
		assert!(!is_target_visible(&snap, &vis, &backup_hdr));
		assert!(!idx.allows(&main, &backup_hdr));
		assert!(!is_target_visible(&snap, &vis, &tag_v2));
		assert!(!idx.allows(&main, &tag_v2));
		assert!(is_target_visible(&snap, &vis, &origin_hdr));
		assert!(idx.allows(&main, &origin_hdr));

		// Soloing main excludes feature and remote headers that aren't soloed.
		let mut solo = RefVisibility::default();
		solo.solo_refs.push(String::from("refs/heads/main"));
		let idx_solo = DropIndex::new(&snap, Some(&solo), &feature);
		assert!(is_target_visible(&snap, &solo, &main));
		assert!(idx_solo.allows(&feature, &main));
		assert!(!is_target_visible(&snap, &solo, &origin_hdr));
		assert!(!idx_solo.allows(&feature, &origin_hdr));
		assert!(!is_target_visible(&snap, &solo, &RefTarget::detached("2222222")));
		assert!(!idx_solo.allows(&feature, &RefTarget::detached("2222222")));
	}

	#[test]
	fn remotes_attr_round_trips_unit_separator() {
		assert_eq!(encode_remotes(&[]), None);
		let list = vec![String::from("origin/feat,1"), String::from("upstream/feat,1")];
		let encoded = encode_remotes(&list).expect("non-empty");
		assert_eq!(decode_remotes(&encoded), list);
	}
}
