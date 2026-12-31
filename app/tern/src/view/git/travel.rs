//! Back and forward through a git block's selections and diff surface
//! ([`RepoSession::travel`](stencil_git::repo::RepoSession::travel)):
//! ⌘[ / ⌘], the palette's Go back / Go forward and the two-finger swipe
//! over the block.
//!
//! A swipe claims its `Began` only when there is somewhere to go that way
//! (fingers moving right go back). While the fingers move, the surface the
//! step changes follows them — the diff surface when one is open, else the
//! inspector — and a glass chevron at the block's leading edge fades in
//! with the progress. `Ended` slides the surface out, travels and lets the
//! new state arrive from the other side; `Canceled` springs back. Three
//! fingers (and discrete swipes) cycle tabs instead (`view::tabswipe`).

use stencil_git::repo::{Selection, Travel};
use stencil_ui::{
	Document, Event, EventKind, NodeId, ScrollPhase, SwipeDirection, SwipeKind,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::{dialog, view, view_mut};
use crate::view::{Tern, palette};

/// How far the following surface travels at full progress (px).
const FOLLOW_PX: f32 = 140.0;
/// The arrival classes and the `@keyframes` each runs (`git-graph.css`).
const ARRIVALS: [(&str, &str); 2] =
	[("gb-arrive-back", "gbArriveBack"), ("gb-arrive-fwd", "gbArriveFwd")];

/// The swipe chevron and the swipe in progress.
#[derive(Clone, Copy, Debug, Default)]
pub struct TravelView {
	/// `.gb-swipe`: the edge chevron in the block.
	edge:  NodeId,
	/// The claimed swipe.
	swipe: Option<Swipe>,
}

/// A claimed swipe.
#[derive(Clone, Copy, Debug)]
struct Swipe {
	/// Where it goes.
	way:    Travel,
	/// The region following the fingers (none when nothing shows the
	/// current place).
	follow: Option<NodeId>,
	/// The region moved with the fingers, so a cancel springs it back.
	moved:  bool,
}

/// Synchronous travel readiness and claim state stored on a git block root.
#[derive(Clone, Copy, Debug, Default)]
struct SwipeGate {
	back:    bool,
	forward: bool,
	claimed: bool,
}

/// Mounts git block `id`'s edge chevron and listens for swipes over the
/// block and for the end of its regions' swipe motion.
pub fn mount(app: &mut Tern, id: u64) {
	let Some(root) = view(app, id).map(|v| v.regions.root) else {
		return;
	};
	let edge = ui!(retain &mut app.ui, root =>
		<div class="gb-swipe" aria-hidden="true">
			<span class="gb-swipe-b"><i:back/></span>
			<span class="gb-swipe-f"><i:chev-r/></span>
		</div>
	);
	let ui = &mut app.ui;
	ui.set_state(root, SwipeGate::default());
	ui.on(root, EventKind::Swipe, move |doc, ev| swipe_event(doc, root, id, ev));
	let settled_ev = move |doc: &mut Document, ev: &mut Event| {
		let target = ev.target;
		let prop = ev.property;
		crate::view::defer(doc, move |app| settled(app, id, target, prop));
	};
	ui.on(root, EventKind::TransitionEnd, settled_ev);
	ui.on(root, EventKind::TransitionCancel, settled_ev);
	ui.on(root, EventKind::AnimationEnd, arrived);
	ui.on(root, EventKind::AnimationCancel, arrived);
	if let Some(view) = view_mut(app, id) {
		view.travel.edge = edge;
	}
}

/// Updates the synchronous swipe availability cached on git block `id`'s root.
pub fn sync(app: &mut Tern, id: u64) {
	let Some(root) = block_root(app, id) else {
		return;
	};
	let back = can(app, id, Travel::Back);
	let forward = can(app, id, Travel::Forward);
	if let Some(gate) = app.ui.state_mut::<SwipeGate>(root) {
		gate.back = back;
		gate.forward = forward;
	} else {
		app.ui
			.set_state(root, SwipeGate { back, forward, claimed: false });
	}
}

/// Git block `id`'s travel state.
fn state(app: &Tern, id: u64) -> TravelView {
	view(app, id).map_or_default(|v| v.travel)
}

/// Stores git block `id`'s claimed swipe.
fn set_swipe(app: &mut Tern, id: u64, swipe: Option<Swipe>) {
	if let Some(view) = view_mut(app, id) {
		view.travel.swipe = swipe;
	}
}

/// Takes git block `id`'s claimed swipe.
fn take_swipe(app: &mut Tern, id: u64) -> Option<Swipe> {
	view_mut(app, id).and_then(|v| v.travel.swipe.take())
}

/// Whether git block `id`'s repository can step `way` right now (no
/// palette or dialog over it).
pub fn can(app: &Tern, id: u64, way: Travel) -> bool {
	!palette::is_open(app)
		&& !dialog::is_open(app)
		&& super::repo(app, id).is_some_and(|r| r.can_travel(way))
}

/// Steps git block `id` `way` (⌘[ / ⌘], the palette, a committed swipe)
/// with the arrival animation; false when there is nowhere to go.
pub fn go(app: &mut Tern, id: u64, way: Travel) -> bool {
	let _span = tracing::trace_span!("git_travel", id).entered();
	if !can(app, id, way) {
		return false;
	}
	if let Some(origin) = super::Origin::block(app, id)
		&& dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::Travel { block: id, way })
	{
		app.render();
		return false;
	}
	let mut moved = false;
	super::with_repo(app, id, |repo, _| moved = repo.travel(way));
	crate::view::menus::close(app);
	app.render();
	arrive(app, id, way);
	moved
}

/// Git block `id`'s two-finger swipe listener.
fn swipe_event(doc: &mut Document, root: NodeId, id: u64, ev: &mut Event) {
	if ev.swipe_kind != SwipeKind::Scroll {
		return;
	}
	let _span = tracing::trace_span!("git_swipe", id).entered();
	let mut gate = doc.state::<SwipeGate>(root).copied().unwrap_or_default();
	match ev.phase {
		ScrollPhase::Began => {
			let way = match ev.swipe {
				Some(SwipeDirection::Right) => Travel::Back,
				Some(SwipeDirection::Left) => Travel::Forward,
				_ => return,
			};
			let allowed = match way {
				Travel::Back => gate.back,
				Travel::Forward => gate.forward,
			};
			if !allowed {
				return;
			}
			gate.claimed = true;
			doc.set_state(root, gate);
			ev.prevent();
			crate::view::defer(doc, move |app| {
				if can(app, id, way) {
					begin(app, id, way);
				} else if let Some(root) = block_root(app, id)
					&& let Some(g) = app.ui.state_mut::<SwipeGate>(root)
				{
					g.claimed = false;
				}
			});
		},
		ScrollPhase::Changed => {
			if gate.claimed {
				let progress = ev.progress;
				ev.prevent();
				crate::view::defer(doc, move |app| follow(app, id, progress));
			}
		},
		ScrollPhase::Ended => {
			if gate.claimed {
				gate.claimed = false;
				doc.set_state(root, gate);
				ev.prevent();
				crate::view::defer(doc, move |app| commit(app, id));
			}
		},
		ScrollPhase::Canceled => {
			if gate.claimed {
				gate.claimed = false;
				doc.set_state(root, gate);
				ev.prevent();
				crate::view::defer(doc, move |app| cancel(app, id));
			}
		},
		ScrollPhase::None => {},
	}
}

/// The region of git block `id` showing the current place: the diff
/// surface, else the inspector while something is selected.
fn current_region(app: &Tern, id: u64) -> Option<NodeId> {
	let repo = super::repo(app, id)?;
	let regions = view(app, id)?.regions;
	if repo.open.is_some() {
		Some(regions.surface)
	} else if repo.sel != Selection::None {
		Some(regions.inspector)
	} else {
		None
	}
}

/// The block root of git block `id`.
fn block_root(app: &Tern, id: u64) -> Option<NodeId> {
	view(app, id).map(|v| v.regions.root)
}

/// Claims a swipe over git block `id`: shows the chevron for `way`.
fn begin(app: &mut Tern, id: u64, way: Travel) {
	if let Some(old) = take_swipe(app, id) {
		settle(app, id, old);
	}
	let follow = current_region(app, id);
	let edge = state(app, id).edge;
	let root = block_root(app, id);
	let ui = &mut app.ui;
	ui.remove_class(edge, "done");
	ui.toggle_class(edge, "fwd", way == Travel::Forward);
	ui.add_class(edge, "on");
	ui.style(edge).set(P::Opacity, 0.0);
	if let Some(node) = follow {
		ui.remove_class(node, "gb-swipe-back");
		ui.add_class(node, "gb-swiping");
		if let Some(root) = root {
			ui.add_class(root, "gb-swiping");
		}
	}
	set_swipe(app, id, Some(Swipe { way, follow, moved: false }));
}

/// Moves git block `id`'s following region and chevron to `progress`
/// (`0..=1`).
fn follow(app: &mut Tern, id: u64, progress: f32) {
	let t = state(app, id);
	let Some(s) = t.swipe else {
		return;
	};
	let p = progress.clamp(0.0, 1.0);
	let sign = if s.way == Travel::Back { 1.0 } else { -1.0 };
	let edge = t.edge;
	let ui = &mut app.ui;
	// The chevron slides in from the edge and firms up at full progress.
	ui.style(edge)
		.set(P::Opacity, p)
		.set(P::Transform, Transform::translate_x(sign * p.mul_add(18.0, -18.0)));
	ui.toggle_class(edge, "ready", p >= 1.0);
	if let Some(node) = s.follow {
		// Rubber-banded: the surface lags the fingers more as it goes.
		let x = sign * FOLLOW_PX * p.mul_add(-0.35, 1.0) * p;
		ui.style(node).set(P::Transform, Transform::translate_x(x));
		set_swipe(app, id, Some(Swipe { moved: true, ..s }));
	}
}

/// The fingers lifted past the threshold: slides git block `id`'s region
/// out, travels once [`settled`], then lets the new state arrive.
fn commit(app: &mut Tern, id: u64) {
	let t = state(app, id);
	let Some(s) = t.swipe else {
		return;
	};
	hide_edge(app, id);
	let Some(node) = s.follow else {
		set_swipe(app, id, None);
		go(app, id, s.way);
		return;
	};
	let sign = if s.way == Travel::Back { 1.0 } else { -1.0 };
	let w = app.ui.rect_now(node).raw().w.max(FOLLOW_PX);
	let ui = &mut app.ui;
	ui.remove_class(node, "gb-swiping");
	ui.add_class(node, "gb-swipe-go");
	ui.style(node)
		.set(P::Transform, Transform::translate_x(sign * w * 0.5))
		.set(P::Opacity, 0.0);
}

/// The fingers lifted short of the threshold: springs git block `id`'s
/// region back ([`settled`] drops the spring once it rests). A region that
/// never moved has nothing to spring back.
fn cancel(app: &mut Tern, id: u64) {
	let Some(s) = take_swipe(app, id) else {
		return;
	};
	hide_edge(app, id);
	let Some(node) = s.follow else {
		return;
	};
	if !s.moved {
		settle(app, id, s);
		return;
	}
	let ui = &mut app.ui;
	ui.remove_class(node, "gb-swiping");
	ui.add_class(node, "gb-swipe-back");
	ui.style(node).clear(P::Transform);
}

/// Git block `id`'s listener for its transitions' ends and cancels: the
/// slide out's fade (`.gb-swipe-go`, which always runs: the region goes
/// from shown to transparent) travels, the spring back's move
/// (`.gb-swipe-back`) drops the spring (and the block's `.gb-swiping`
/// unless a swipe is claimed again). A swipe begun meanwhile cleared both
/// classes first.
fn settled(app: &mut Tern, id: u64, node: NodeId, property: Option<P>) {
	match property {
		Some(P::Opacity) if app.ui.has_class(node, "gb-swipe-go") => {
			if let Some(s) = take_swipe(app, id) {
				settle(app, id, s);
				go(app, id, s.way);
			}
		},
		Some(P::Transform) if app.ui.has_class(node, "gb-swipe-back") => {
			app.ui.remove_class(node, "gb-swipe-back");
			if state(app, id).swipe.is_none()
				&& let Some(root) = block_root(app, id)
			{
				app.ui.remove_class(root, "gb-swiping");
			}
		},
		_ => {},
	}
}

/// Fades git block `id`'s chevron out.
fn hide_edge(app: &mut Tern, id: u64) {
	let edge = state(app, id).edge;
	let ui = &mut app.ui;
	ui.add_class(edge, "done");
	ui.remove_class(edge, "on");
	ui.remove_class(edge, "ready");
	ui.style(edge).clear(P::Opacity).clear(P::Transform);
}

/// Drops the inline follow state of git block `id`'s finished swipe's
/// region.
fn settle(app: &mut Tern, id: u64, s: Swipe) {
	if let Some(node) = s.follow {
		let root = block_root(app, id);
		let ui = &mut app.ui;
		for class in ["gb-swiping", "gb-swipe-go", "gb-swipe-back"] {
			ui.remove_class(node, class);
		}
		if let Some(root) = root {
			ui.remove_class(root, "gb-swiping");
		}
		ui.style(node).clear(P::Transform).clear(P::Opacity);
	}
}

/// Slides git block `id`'s region showing the new place in from the side
/// the step came from; [`arrived`] drops the class.
fn arrive(app: &mut Tern, id: u64, way: Travel) {
	let Some(node) = current_region(app, id) else {
		return;
	};
	let class = match way {
		Travel::Back => "gb-arrive-back",
		Travel::Forward => "gb-arrive-fwd",
	};
	let ui = &mut app.ui;
	for (arrival, _) in ARRIVALS {
		ui.remove_class(node, arrival);
	}
	ui.add_class(node, class);
}

/// A git block's listener for its animations' ends and cancels: an
/// arrival that ran its course or was cut short (its region hid) drops its
/// class, so it does not play again on the next reveal.
fn arrived(doc: &mut Document, ev: &mut Event) {
	for (class, keyframes) in ARRIVALS {
		if ev.animation.as_deref() == Some(keyframes) {
			doc.remove_class(ev.target, class);
		}
	}
}
