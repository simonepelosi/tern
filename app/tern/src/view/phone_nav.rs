//! The phone's one back rule: where a pane is, and the way up.
//!
//! A pane is at its root or in a child page its kind pushed over it (a git
//! block's selection over its History, the file open on its diff surface
//! over the list it came from; omp's subagent over its parent). Each kind
//! names the levels above where it is ([`crumbs`], root first: the git
//! block's [`super::git::phone_crumbs`], the omp chat's
//! [`super::surface::phone_crumbs`]) and goes up them ([`pop`]).
//!
//! The phone shell ([`super::phone`]) reads them for the focused pane:
//!
//! - At the pane's root the top bar's leading button is the Deck, which opens
//!   the drawer, and a finger pulls the drawer in from the left edge.
//! - In a child page it is Back, named for the level above (`‹ Changes`): a tap
//!   goes up one level ([`back`]), the parent arriving from the left. A finger
//!   from the left edge pulls the page off to the right, following 1:1 over a
//!   chip naming where it goes ([`edge_down`]); past halfway (a light impact)
//!   or flung, it pops; short of it, it springs back.
//! - Holding Back (a long press, or a secondary click) lists every level above,
//!   the nearest first, and Workspace, which opens the drawer ([`hold`]; a
//!   medium impact).
//! - Android's Back goes up a level, and at the root opens the drawer
//!   ([`super::phone::back`]).

use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, TimerId,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	edge_panel::Drag,
	menus,
	touch::{self, Haptic},
};
use crate::session::Body;

/// How fast a released edge pop must move to commit however far it went,
/// or to spring back however far (px/ms).
const FLING: f32 = 0.35;
/// How long the popped page takes to leave off the right edge before its
/// parent arrives (ms; `#panel.ph-settle` in `phone.css`).
const LEAVE_MS: f64 = 180.0;
/// How long a page springing back takes to rest (ms; `#panel.ph-settle`).
const SETTLE_MS: f64 = 600.0;
/// The arrivals the shell runs (`phone.css`): a parent page's and the
/// leading button's.
const ARRIVALS: [(&str, &str); 2] = [("ph-pop-in", "phPopIn"), ("ph-in", "phNavIn")];

/// A level above where a pane is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
	/// What it is called (Back's label: `‹ Changes`).
	pub label: String,
}

/// The edge pop's state (a field of [`super::phone::Phone`]).
#[derive(Default)]
pub struct Nav {
	/// `#tn-ph-pop`: the chip under the page naming where an edge pop goes.
	chip: NodeId,
	/// The edge pop in progress: the page follows the finger.
	drag: Option<Drag>,
	/// The drag is past halfway (a slow release pops): the light impact
	/// played as it crossed.
	past: bool,
}

/// The panel's current transition, including the handoff to Tern after a leave.
enum Motion {
	Pending(TimerId),
	Pop,
}

/// A block's [`crumbs`] and [`pop`].
pub type Levels = (fn(&Tern, u64) -> Vec<Crumb>, fn(&mut Tern, u64, usize));

/// How a block without levels of its own goes back: as a file's page, to
/// the pane it was opened over (an HTML file's browser block, a notebook).
const COVERING: Levels = (super::file::phone_crumbs, super::file::phone_pop);

/// The [`super::block::Factory::phone`] of pane `pane`'s block, else
/// [`COVERING`].
fn levels_of(app: &Tern, pane: u64) -> Levels {
	app.session
		.pane(pane)
		.and_then(|p| super::block::factory(&app.session, p)?.phone)
		.unwrap_or(COVERING)
}

/// The levels above where pane `pane` is, root first; empty at its root.
pub fn crumbs(app: &Tern, pane: u64) -> Vec<Crumb> {
	match app.session.pane(pane).map(|p| &p.body) {
		_ if super::files::phone::covers(app, pane) => super::files::phone::phone_crumbs(app, pane),
		Some(Body::Git(_)) => super::git::phone_crumbs(app, pane),
		Some(Body::Program) => super::surface::phone_crumbs(app, pane),
		Some(Body::Sqlite(_)) => super::sqlite::phone::phone_crumbs(app, pane),
		Some(Body::Profile(_)) => super::profiler::phone_crumbs(app, pane),
		Some(Body::File(_)) => super::file::phone_crumbs(app, pane),
		_ => levels_of(app, pane).0(app, pane),
	}
}

/// Goes up `levels` of pane `pane`'s [`crumbs`] (past the root: to it).
pub fn pop(app: &mut Tern, pane: u64, levels: usize) {
	if levels == 0 {
		return;
	}
	let pop: fn(&mut Tern, u64, usize) = match app.session.pane(pane).map(|p| &p.body) {
		_ if super::files::phone::covers(app, pane) => super::files::phone::phone_pop,
		Some(Body::Git(_)) => super::git::phone_pop,
		Some(Body::Program) => super::surface::phone_pop,
		Some(Body::Sqlite(_)) => super::sqlite::phone::phone_pop,
		Some(Body::Profile(_)) => super::profiler::phone_pop,
		Some(Body::File(_)) => super::file::phone_pop,
		_ => levels_of(app, pane).1,
	};
	pop(app, pane, levels);
}

/// The levels above where the focused pane is (the one the phone shows).
pub fn here(app: &Tern) -> Vec<Crumb> {
	app.session
		.focus_id()
		.map_or_else(Vec::new, |id| crumbs(app, id))
}

/// Mounts the edge pop's chip into the window card `win` (under the
/// pane) and listens for the arrivals' ends on the pane and the top bar
/// `top`.
pub fn mount(app: &mut Tern, win: NodeId, top: NodeId) {
	let ui = &mut app.ui;
	let nav = &mut app.phone_ui.bar.nav;
	nav.chip = ui!(retain ui, win =>
		<div id="tn-ph-pop" aria-hidden="true"/>
	);
	for node in [app.regions.panel, top] {
		app.ui.on(node, EventKind::AnimationEnd, arrived);
		app.ui.on(node, EventKind::AnimationCancel, arrived);
	}
}

/// An arrival ran its course or was cut short: drops its class, so it
/// doesn't play again when the node shows next.
fn arrived(doc: &mut Document, ev: &mut Event) {
	for (class, keyframes) in ARRIVALS {
		if ev.animation.as_deref() == Some(keyframes) {
			doc.remove_class(ev.target, class);
		}
	}
}

/// Back: the focused pane goes up one level, its parent arriving from the
/// left; false at its root.
pub fn back(app: &mut Tern) -> bool {
	go(app, 1)
}

/// The focused pane goes up `levels`, the parent arriving; false at its
/// root.
fn go(app: &mut Tern, levels: usize) -> bool {
	let Some(id) = app.session.focus_id() else {
		return false;
	};
	if crumbs(app, id).is_empty() {
		return false;
	}
	cancel(app);
	pop(app, id, levels);
	app.ui.add_class(app.regions.panel, "ph-pop-in");
	true
}

/// A press on Back: a secondary one (what a long press sends) holds it
/// ([`hold`]).
pub fn back_press(app: &mut Tern, ev: &mut Event) {
	if ev.button == PointerButton::Secondary {
		ev.prevent();
		ev.stop();
		hold(app, ev.current);
	}
}

/// Holding Back (`anchor`): every level above, the nearest first, then
/// Workspace, which opens the drawer; a second hold closes it.
pub fn hold(app: &mut Tern, anchor: NodeId) {
	let above = here(app);
	if above.is_empty() {
		return;
	}
	let mut items = Vec::with_capacity(above.len() + 2);
	for (up, crumb) in above.into_iter().rev().enumerate() {
		items.push(
			MenuItem::new(crumb.label)
				.lead(Icon::Back)
				.on_click(move |doc| {
					super::defer(doc, move |app| {
						go(app, up + 1);
					});
				}),
		);
	}
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("phone.nav.workspace"))
			.lead(Icon::AlignLeft)
			.on_click(|doc| super::defer(doc, super::phone::open)),
	);
	if menus::toggle_below(app, anchor, items).is_some() {
		touch::haptic(app, Haptic::Medium);
	}
}

/// A press on the left edge in a child page: the page follows the finger
/// off to the right; false at the pane's root (the edge pulls the drawer).
pub fn edge_down(app: &mut Tern, ev: &mut Event) -> bool {
	let Some(parent) = here(app).pop() else {
		return false;
	};
	ev.prevent();
	app.ui.set_pointer_capture(ev.current);
	menus::close(app);
	cancel(app);
	let width = app.ui.viewport.w.max(1.0);
	app.phone_ui.bar.nav.drag = Some(Drag::new(0.0, ev.x, width, ev.time));
	app.phone_ui.bar.nav.past = false;
	let panel = app.regions.panel;
	let chip = app.phone_ui.bar.nav.chip;
	let ui = &mut app.ui;
	ui.remove_class(panel, "ph-pop-in");
	ui.add_class(panel, "ph-popping");
	ui!(patch ui, chip =>
		<div class:ready={false}><i:back/><span class="ph-pop-l">{parent.label}</span></div>
	);
	true
}

/// The finger moving on the edge: the page follows it, the chip firms up
/// past halfway with a light impact; false without an edge pop.
pub fn edge_move(app: &mut Tern, ev: &Event) -> bool {
	let Some(mut drag) = app.phone_ui.bar.nav.drag else {
		return false;
	};
	drag.follow(ev.x, ev.time);
	app.phone_ui.bar.nav.drag = Some(drag);
	let past = drag.at >= 0.5;
	let crossed = past && !app.phone_ui.bar.nav.past;
	app.phone_ui.bar.nav.past = past;
	let panel = app.regions.panel;
	let chip = app.phone_ui.bar.nav.chip;
	let ui = &mut app.ui;
	ui.style(panel)
		.set(P::Transform, Transform::translate_x(drag.at * drag.width));
	// The chip comes out from under the page's edge, firm once it pops.
	ui.style(chip)
		.set(P::Opacity, (drag.at * 4.0).min(1.0))
		.set(P::Transform, Transform::translate_x((drag.at * 4.0).min(1.0).mul_add(12.0, -12.0)));
	ui.toggle_class(chip, "ready", past);
	if crossed {
		touch::haptic(app, Haptic::Light);
	}
	true
}

/// The finger let go: past halfway or flung right, the page leaves and its
/// parent arrives; else it springs back. False without an edge pop.
pub fn edge_up(app: &mut Tern) -> bool {
	let Some(drag) = app.phone_ui.bar.nav.drag.take() else {
		return false;
	};
	if drag.settles_open(FLING) {
		leave(app, drag.width);
	} else {
		settle(app);
	}
	true
}

/// The system took the pointer: the page springs back. False without an
/// edge pop.
pub fn edge_cancel(app: &mut Tern) -> bool {
	if app.phone_ui.bar.nav.drag.take().is_none() {
		return false;
	}
	settle(app);
	true
}

/// A new gesture, Back by another route, or leaving the phone shell
/// interrupts the panel's motion, even after the finger has lifted.
pub fn cancel(app: &mut Tern) {
	let panel = app.regions.panel;
	let nav = &mut app.phone_ui.bar.nav;
	let doc = &mut app.ui;
	let motion = doc.take_state::<Motion>(panel);
	if nav.drag.take().is_none() && motion.is_none() {
		return;
	}
	if let Some(Motion::Pending(timer)) = motion {
		doc.cancel_timer_for(panel, timer);
	}
	doc.remove_class(panel, "ph-popping");
	doc.remove_class(panel, "ph-settle");
	doc.style(panel).clear(P::Transform);
	doc.style(nav.chip).clear(P::Opacity).clear(P::Transform);
	doc.remove_class(nav.chip, "ready");
}

/// The popped page slides off the right edge (`width` px), then the
/// focused pane goes up a level and the parent arrives.
fn leave(app: &mut Tern, width: f32) {
	let pane = app.session.focus_id();
	let panel = app.regions.panel;
	let ui = &mut app.ui;
	ui.remove_class(panel, "ph-popping");
	ui.add_class(panel, "ph-settle");
	ui.style(panel)
		.set(P::Transform, Transform::translate_x(width));
	let timer = ui.after_for(panel, LEAVE_MS, move |doc| {
		doc.set_state(panel, Motion::Pop);
		super::defer(doc, move |app| {
			if app.regions.panel != panel
				|| !matches!(app.ui.state::<Motion>(panel), Some(Motion::Pop))
			{
				return;
			}
			if app.session.focus_id() != pane || !go(app, 1) {
				cancel(app);
			}
		});
	});
	ui.set_state(panel, Motion::Pending(timer));
}

/// The page springs back over its parent's chip.
fn settle(app: &mut Tern) {
	let panel = app.regions.panel;
	let chip = app.phone_ui.bar.nav.chip;
	let ui = &mut app.ui;
	ui.remove_class(panel, "ph-popping");
	ui.add_class(panel, "ph-settle");
	ui.style(panel).clear(P::Transform);
	ui.style(chip).clear(P::Opacity).clear(P::Transform);
	ui.remove_class(chip, "ready");
	let timer = ui.after_for(panel, SETTLE_MS, move |doc| {
		let _ = doc.take_state::<Motion>(panel);
		doc.remove_class(panel, "ph-settle");
	});
	ui.set_state(panel, Motion::Pending(timer));
}
