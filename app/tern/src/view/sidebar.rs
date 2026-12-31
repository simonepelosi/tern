//! The sidebar: Rail's own tab bar or the vertical tab list (`vtabs`):
//! every session's tabs grouped by session, the tab filter at its foot and,
//! beside it in studio, the inbox bell ([`inbox::foot_badge`]).
//!
//! `#sidebar` shows only with vertical tabs (`html.tabs-v`, `tabs.css`); the
//! rows and the filter are `vtabs`'s.
//!
//! **Auto-hide** ([`WindowChrome::sidebar_hidden`](crate::settings::WindowChrome),
//! `html.tabs-auto`): the column tucks into an [`STRIP`]-wide strip at the
//! window's left edge and the terminals take its room. Resting the pointer
//! on the strip for [`REVEAL_MS`] slides it out over the terminals (with the
//! column's head in rail and studio, which hold the session button, the
//! account and `+` there); leaving it slides it back after [`HIDE_MS`]. It
//! also stays out while it is needed: focus in it (the filter), ⌥'s tab
//! numbers, which show once ⌥ alone has stayed down a moment
//! (`tabbar::hold_numbers`; an ⌥ chord such as ⌥⌫ ends that sooner, so
//! typing one leaves the column in), the host popover or a menu. Rail and
//! studio, whose top bar is the column's head,
//! keep a slim drag band at the top (`#tn-band`) for the window's traffic
//! lights while it hides. The slide is CSS (`tabs.css`).
//!
//! **Hide and show** ([`toggle`]: ⌘B, the palette's and the View menu's
//! Hide/Show Sidebar): hiding turns auto-hide on and showing turns it off,
//! so a hidden column still slides out from its strip, as Arc's does.
//!
//! A two-finger trackpad swipe does the same when nothing under the
//! pointer scrolled: fingers left hide the column, fingers right show it
//! ([`swipe`]). The document offers that gesture only after a horizontal
//! scroll no container took ([`SwipeKind::Scroll`]); horizontal scrollers
//! and the views that pan sideways ([`KEEPS`]) keep their edges.
//! Three-finger swipes still cycle tabs (`super::tabswipe`).

use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, ScrollPhase, SwipeDirection, SwipeKind,
	TimerId, css::Length, ui,
};

#[derive(Clone, Copy)]
struct RevealAction(bool);

use super::{
	Tern,
	edge_panel::Hover,
	hosts, inbox, menus,
	reactive::{self, Change, Phase, Reaction},
	vtabs,
};
use crate::settings::{DEFAULT_TABS_WIDTH, Layout, MAX_TABS_WIDTH, MIN_TABS_WIDTH};

/// Width of the strip an auto-hidden column leaves at the window's edge
/// (px at the frame's zoom; `--vt-strip` in `tabs.css`).
const STRIP: f32 = 8.0;
/// Width of the vertical tab column before its first layout (px at the
/// frame's zoom; `--vt-w` in `tabs.css`, which plugins may change).
const COLUMN: f32 = DEFAULT_TABS_WIDTH as f32;
/// Width of Rail's horizontal tab column before its first layout (px at the
/// frame's zoom; `--rail-w` in `layouts.css`).
const RAIL_COLUMN: f32 = 212.0;
/// How long the pointer rests on the strip before the column slides out
/// (ms): crossing the edge on the way elsewhere reveals nothing.
const REVEAL_MS: f64 = 90.0;
/// How long the pointer is away before the column slides back (ms):
/// overshooting its edge for a moment keeps it out.
const HIDE_MS: f64 = 320.0;

/// A drag of the side tab column's right edge.
#[derive(Clone, Copy, Debug)]
struct Grip {
	/// Viewport `x` where the drag started.
	x0:       f32,
	/// Column width (CSS px at the frame's zoom) when the drag started.
	w0:       f32,
	/// Live column width, kept separate from the window's saved width.
	width:    Option<u16>,
	/// Whether dragging past half [`MIN_TABS_WIDTH`] hides the column
	/// (vertical tabs while docked).
	collapse: bool,
}

/// The column's auto-hide and resize state.
#[derive(Debug, Default)]
pub struct Sidebar {
	/// The pointer's edge-reveal state.
	reveal: Hover,
	/// The pending change of the reveal state and the value it sets.
	timer:  Option<(TimerId, bool)>,
	/// Active drag of the side tab column's resize grip.
	grip:   Option<Grip>,
}

/// Mounts the tab list, the filter and studio's inbox bell into `#sidebar`,
/// and follows the pointer and focus for auto-hide.
pub fn mount(app: &mut Tern) {
	let side = tern_plugins::replica::slots::resolve(
		&app.ui,
		app.ui.body(),
		tern_plugins::replica::slots::Slot::Sidebar,
	)
	.expect("shell sidebar mount");
	vtabs::mount_list(app, side);
	let field = vtabs::mount_filter(app, side);
	inbox::foot_badge(app, field);
	mount_grip(&mut app.ui, side, "tn-vt-grip", true);
	let list = vtabs::list(app);
	app.ui
		.on_event(side, EventKind::PointerDown, move |doc, ev| {
			if ev.button == PointerButton::Secondary
				&& (ev.target == side || ev.target == list || doc.has_class(ev.target, "tn-vt-none"))
			{
				ev.prevent();
				ev.stop();
				let (x, y) = (ev.x, ev.y);
				super::defer(doc, move |app| {
					let new_session = menus::item(super::commands::Command::NewSession);
					menus::open_at(app, x, y, vec![new_session]);
				});
			}
		});
	let body = app.ui.body();
	// Tracked: the pointer only schedules a reveal (whose action presents)
	// and `sync` patches what it changes, so neither presents the window.
	app.ui.on_event(body, EventKind::PointerMove, |doc, ev| {
		let at = (ev.x, ev.y);
		super::defer_tracked(doc, move |app| pointer(app, Some(at)));
	});
	app.ui.on_event(body, EventKind::PointerLeave, |doc, _| {
		super::defer_tracked(doc, |app| pointer(app, None));
	});
	for kind in [EventKind::FocusIn, EventKind::FocusOut] {
		app.ui
			.on_event(body, kind, |doc, _| super::defer_tracked(doc, sync));
	}
	app.ui.on_action::<RevealAction>(side, |doc, act| {
		let want = act.0;
		super::defer(doc, move |app| {
			app.sidebar.timer = None;
			app.sidebar.reveal.peek = want;
			sync(app);
		});
		true
	});
	app.ui.on_event(body, EventKind::Swipe, swipe);
	sync_swipe_gate(app);
}

/// Snapshot of whether a two-finger swipe may hide or show the column,
/// mirrored on `<body>` so the swipe listener can claim `Began`
/// synchronously.
#[derive(Clone, Copy, Default)]
struct SwipeGate {
	/// A tab column and no blocking overlay (see [`swipe_free`]).
	free:    bool,
	/// The column is showing ([`hidden`]).
	shown:   bool,
	/// A swipe is under way.
	claimed: bool,
	/// Hide on commit (`true`) or show (`false`).
	hide:    bool,
}

impl SwipeGate {
	/// Whether a swipe `direction` would change the column now.
	const fn allows(self, direction: SwipeDirection) -> bool {
		self.free
			&& match direction {
				SwipeDirection::Left => self.shown,
				SwipeDirection::Right => !self.shown,
				SwipeDirection::Up | SwipeDirection::Down => false,
			}
	}
}

/// Sidebar swipes also yield to the git dialog, lightbox and Settings.
fn swipe_free(app: &Tern) -> bool {
	app.session.settings.sidebar_swipes
		&& hidden(app).is_some()
		&& super::tabswipe::overlays_clear(app)
		&& app.ui.modal_root().is_none()
		&& !super::git::dialog::is_open(app)
		&& !super::lightbox::is_open(app)
		&& !super::prefs::is_open(app)
}

/// Mirrors what a sidebar swipe may claim right now onto `<body>`.
pub(super) fn sync_swipe_gate(app: &mut Tern) {
	let body = app.ui.body();
	let prev = app.ui.state::<SwipeGate>(body).copied().unwrap_or_default();
	let free = swipe_free(app);
	let shown = hidden(app) == Some(false);
	let claimed = prev.claimed && free && shown == prev.hide;
	if prev.claimed && !claimed {
		super::sidebar_feedback::clear(&mut app.ui);
	}
	app.ui
		.set_state(body, SwipeGate { free, shown, claimed, hide: prev.hide });
}

/// Views that pan sideways without a scroller of their own, or claim the
/// swipe while they can move: git blocks, carousels, chat diffs, code views
/// and GitHub pages. A swipe over one is never the sidebar's.
const KEEPS: [&str; 5] = ["gb", "sf-carousel", "sf-diff", "ed-code", "gh"];

/// The window's two-finger swipe listener: left hides the column, right
/// shows it. A git block that already claimed the swipe (`prevent`) keeps
/// it. The document's [`stencil_ui::SwipeTuning`] decides, commits and
/// cancels; a short or flicked-back swipe leaves the column as it was.
fn swipe(doc: &mut Document, ev: &mut Event) {
	if ev.swipe_kind != SwipeKind::Scroll {
		return;
	}
	let Some(direction) = ev.swipe else {
		return;
	};
	let body = doc.body();
	let mut gate = doc.state::<SwipeGate>(body).copied().unwrap_or_default();
	if ev.phase == ScrollPhase::Began {
		// Clear any stranded claim before the checks, and persist it: a
		// later swipe must not commit a stale hide/show.
		super::sidebar_feedback::clear(doc);
		gate.claimed = false;
		doc.set_state(body, gate);
		// The scroll recognizer only checks consumed x travel. Leave a
		// diagonal scroll and an outward swipe at a local edge alone.
		if ev.is_prevented()
			|| !gate.allows(direction)
			|| doc.modal_root().is_some()
			|| doc.scroll_latched()
			|| doc
				.inclusive_ancestors(ev.target)
				.any(|n| doc.user_scrollable(n)[0] || KEEPS.iter().any(|class| doc.has_class(n, class)))
		{
			return;
		}
		gate.claimed = true;
		gate.hide = direction == SwipeDirection::Left;
		doc.set_state(body, gate);
		ev.prevent();
		super::defer(doc, sync_swipe_gate);
		return;
	}
	if !gate.claimed || ev.phase == ScrollPhase::None {
		return;
	}
	if ev.is_prevented() || matches!(ev.phase, ScrollPhase::Ended | ScrollPhase::Canceled) {
		gate.claimed = false;
		doc.set_state(body, gate);
		super::sidebar_feedback::clear(doc);
		if ev.is_prevented() {
			return;
		}
		if ev.phase == ScrollPhase::Ended {
			super::defer(doc, move |app| commit_swipe(app, gate.hide));
		}
	} else {
		super::sidebar_feedback::show(doc, gate.hide, ev.progress);
	}
	ev.prevent();
}

/// Whether hiding (`hide`) or showing the column is still the swipe's job.
fn swipe_allows(app: &Tern, hide: bool) -> bool {
	swipe_free(app) && hidden(app) == Some(!hide)
}

/// Applies a committed swipe: hide or show, unless the column already
/// moved that way.
fn commit_swipe(app: &mut Tern, hide: bool) {
	if swipe_allows(app, hide) {
		toggle(app);
	}
}

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<Sidebar>(&mut app.ui, app.regions.sidebar, ());
}

impl Reaction for Sidebar {
	type Props = ();

	const PHASE: Phase = Phase::Layout;

	fn react(app: &mut Tern, side: NodeId, (): &(), _: Change) {
		let resizable = app.session.settings.tabs_resizable;
		let html = app.ui.root();
		if !resizable && app.sidebar.grip.take().is_some() {
			app.ui.remove_class(html, "tn-vt-collapsing");
		}
		sync_width(app);
		app.ui.toggle_class(html, "tabs-resize", resizable);
		visibility(app, side);
	}
}

/// Mounts the resize grip for Rail's horizontal left column (`#tabbar`).
pub fn mount_rail_grip(doc: &mut Document, bar: NodeId) {
	mount_grip(doc, bar, "tn-rail-grip", false);
}

/// Mounts one resize grip into `parent`.
fn mount_grip(doc: &mut Document, parent: NodeId, class: &'static str, vertical: bool) {
	// The widget bar can move either drawer's edge past a stationary pointer.
	doc.observe_size(parent, |doc, node, _| {
		if let Some(pos) = doc.input().pointer() {
			super::defer_tracked(doc, move |app| {
				if autohide(app) && drawer(app) == node {
					pointer(app, Some((pos.x, pos.y)));
				}
			});
		}
	});
	let description =
		stencil_i18n::tr!("files_carly.files_mod.drag_to_resize_double_click_for_the_default_width");
	let grip = ui!(retain doc, parent =>
		<div class={class} role="separator" aria-orientation="vertical" aria-description={description}/>
	);
	if vertical {
		doc.attach_component_sheets(grip, "tn-vt-grip", &[super::tabbar::TABS]);
	}
	doc.on_event(grip, EventKind::PointerDown, move |doc, ev| {
		let (button, x, current) = (ev.button, ev.x, ev.current);
		if button != PointerButton::Primary {
			return;
		}
		ev.stop();
		ev.prevent();
		super::defer(doc, move |app| grip_down(app, x, current, vertical));
	});
	doc.on_event(grip, EventKind::PointerMove, |doc, ev| {
		let x = ev.x;
		super::defer(doc, move |app| grip_move(app, x));
	});
	doc.on_event(grip, EventKind::PointerUp, |doc, ev| {
		let current = ev.current;
		super::defer(doc, move |app| grip_up(app, current));
	});
	doc.on_event(grip, EventKind::LostPointerCapture, |doc, ev| {
		let current = ev.current;
		super::defer(doc, move |app| grip_up(app, current));
	});
	doc.on_event(grip, EventKind::PointerCancel, |doc, ev| {
		let current = ev.current;
		super::defer(doc, move |app| grip_cancel(app, current));
	});
	doc.on_event(grip, EventKind::DblClick, |doc, ev| {
		ev.stop();
		super::defer(doc, grip_dblclick);
	});
}

/// `width` (CSS px at the frame's zoom) within [`MIN_TABS_WIDTH`]…min(
/// [`MAX_TABS_WIDTH`], 45% of the window).
fn clamp_width(app: &Tern, width: u16) -> u16 {
	let vw = app.ui.viewport.w;
	let cap = if vw > 0.0 {
		let zoom = super::zoom::factor(app).max(f32::EPSILON);
		((vw * 0.45) / zoom).floor().max(f32::from(MIN_TABS_WIDTH)) as u16
	} else {
		MAX_TABS_WIDTH
	};
	width.clamp(MIN_TABS_WIDTH, MAX_TABS_WIDTH.min(cap))
}

/// The live side tab column width during a drag, or the window's saved width.
pub fn width(app: &Tern) -> Option<u16> {
	app.sidebar
		.grip
		.and_then(|g| g.width)
		.or(app.session.window_chrome().tabs_width)
}

/// Applies the side tab width to `<html>`'s `--vt-w` and `--rail-w`.
///
/// Active only while [`crate::settings::Settings::tabs_resizable`] is on,
/// clamped to the window (`None` or off clears both so CSS defaults and
/// plugin overrides take effect).
pub fn sync_width(app: &mut Tern) {
	let want = if app.session.settings.tabs_resizable {
		width(app).map(|w| clamp_width(app, w))
	} else {
		None
	};
	let html = app.ui.root();
	app.ui.memo::<Sidebar, _>(html, want, |doc, root| {
		let mut style = doc.style(root);
		match want {
			Some(px) => {
				let px = f32::from(px);
				style
					.var("--vt-w", Length::Px(px))
					.var("--rail-w", Length::Px(px));
			},
			None => {
				style.clear_var("--vt-w").clear_var("--rail-w");
			},
		}
	});
}

/// Keeps a new side tab column width (`None` resets to the layout default).
pub fn set_width(app: &mut Tern, width: Option<u16>) {
	let width = width.map(|w| clamp_width(app, w));
	app.change_chrome(|c| c.tabs_width = width);
	sync_width(app);
	app.render();
}

/// Starts dragging the side tab column's edge.
fn grip_down(app: &mut Tern, x: f32, current: NodeId, vertical: bool) {
	if !app.session.settings.tabs_resizable {
		return;
	}
	let zoom = super::zoom::factor(app).max(f32::EPSILON);
	let fallback = if vertical { COLUMN } else { RAIL_COLUMN };
	let host = if vertical {
		app.regions.sidebar
	} else {
		super::tabbar::bar(app)
	};
	let rect_w = app.ui.rect_now(host).raw().w;
	let w0 = if rect_w > 0.0 {
		rect_w / zoom
	} else {
		app.session
			.window_chrome()
			.tabs_width
			.map_or(fallback, f32::from)
	};
	app.sidebar.grip = Some(Grip { x0: x, w0, width: None, collapse: vertical && !autohide(app) });
	app.ui.set_pointer_capture(current);
	app.ui.add_class(current, "dragging");
}

/// Follows the pointer with the side tab column's edge.
fn grip_move(app: &mut Tern, x: f32) {
	let Some(grip) = app.sidebar.grip else {
		return;
	};
	let zoom = super::zoom::factor(app).max(f32::EPSILON);
	let raw = grip.w0 + (x - grip.x0) / zoom;
	// Past half the minimum the edge lets go (Finder, VS Code): the column
	// dims at its minimum and hides on release; dragging back keeps it.
	let collapsing = grip.collapse && raw < f32::from(MIN_TABS_WIDTH) / 2.0;
	let html = app.ui.root();
	app.ui.toggle_class(html, "tn-vt-collapsing", collapsing);
	let width = clamp_width(app, raw.round().max(0.0) as u16);
	app.sidebar.grip = Some(Grip { width: Some(width), ..grip });
	sync_width(app);
}

/// Ends the drag and persists the width (or hides the column when collapsed).
fn grip_up(app: &mut Tern, current: NodeId) {
	let Some(grip) = app.sidebar.grip.take() else {
		return;
	};
	app.ui.remove_class(current, "dragging");
	let html = app.ui.root();
	let collapsing = app.ui.has_class(html, "tn-vt-collapsing");
	app.ui.remove_class(html, "tn-vt-collapsing");
	if collapsing {
		// Reopening brings back the width the drag started from.
		sync_width(app);
		toggle(app);
		return;
	}
	if let Some(width) = grip.width {
		set_width(app, Some(width));
	} else {
		sync(app);
	}
}

/// Cancels an interrupted drag and restores the width it started from.
fn grip_cancel(app: &mut Tern, current: NodeId) {
	if app.sidebar.grip.take().is_none() {
		return;
	}
	app.ui.remove_class(current, "dragging");
	let html = app.ui.root();
	app.ui.remove_class(html, "tn-vt-collapsing");
	sync_width(app);
	sync(app);
}

/// Resets the side tab column to its default width.
fn grip_dblclick(app: &mut Tern) {
	if !app.session.settings.tabs_resizable {
		return;
	}
	set_width(app, None);
}

/// Rail's own bar is the whole drawer when the grouped list is off.
fn drawer(app: &Tern) -> NodeId {
	if vtabs::vertical(app) {
		app.regions.sidebar
	} else {
		super::tabbar::bar(app)
	}
}

/// Whether the window's tab column auto-hides.
fn autohide(app: &Tern) -> bool {
	hidden(app) == Some(true)
}

/// Whether the column is hidden ([`toggle`]); `None` without one (tabs
/// along the top: the View menu's Hide Sidebar is disabled).
pub fn hidden(app: &Tern) -> Option<bool> {
	vtabs::column(app).then_some(app.session.window_chrome().sidebar_hidden)
}

/// Keeps the window's column hidden or shown. Hiding hands the keys from
/// the column back to the focused block, as focus in it would hold it out.
pub fn set_hidden(app: &mut Tern, hidden: bool) {
	app.change_chrome(|c| c.sidebar_hidden = hidden);
	if hidden && focus_in(app) {
		super::stage::focus_grid(app);
	}
	sync(app);
	app.render();
}

/// Toggles the column between docked and auto-hidden, if there is one.
pub fn toggle(app: &mut Tern) {
	if let Some(hidden) = hidden(app) {
		set_hidden(app, !hidden);
	}
}

/// Whether focus is in the column (or in rail's and studio's head).
fn focus_in(app: &Tern) -> bool {
	let head = matches!(super::shell::layout(app), Some(Layout::Rail | Layout::Studio))
		.then(|| super::tabbar::bar(app));
	app.ui.focused().is_some_and(|node| {
		app.ui
			.inclusive_ancestors(node)
			.any(|n| n == app.regions.sidebar || Some(n) == head)
	})
}

/// Whether the column comes out whatever the pointer does: focus is in it
/// ([`focus_in`]), or ⌥'s tab numbers show.
fn needed(app: &Tern) -> bool {
	focus_in(app) || super::tabbar::numbers(app)
}

/// Whether the column, once out, stays out when the pointer leaves: it is
/// [`needed`], or the host popover, a menu or the New tab button's block
/// strip (opened from it) is open.
fn held(app: &Tern) -> bool {
	needed(app)
		|| app.sidebar.grip.is_some()
		|| hosts::popover_open(app)
		|| menus::is_open(app)
		|| super::addstrip::is_open(app)
}

/// Resting on the strip reveals the column. Moving below it onto the
/// widget bar counts as leaving, even at the window's left edge.
fn pointer(app: &mut Tern, at: Option<(f32, f32)>) {
	if !autohide(app) {
		return;
	}
	let showing = out(app);
	let zoom = super::zoom::factor(app);
	let side = drawer(app);
	let rect = app.ui.rect_now(side).raw();
	let x = at.and_then(|(x, y)| (y < rect.bottom()).then_some(x));
	// Ignore the slide transform so the opening drawer keeps its full width.
	let room = if rect.w > 0.0 {
		app.ui.offset_in(side, app.ui.body()).x + rect.w
	} else {
		COLUMN * zoom
	};
	app.sidebar.reveal.pointer(x, showing, STRIP * zoom, room);
	settle(app);
}

/// Schedules the change of the reveal state the pointer and the holds ask
/// for, if any, and cancels one they no longer ask for.
fn settle(app: &mut Tern) {
	let s = &app.sidebar;
	let want = s.reveal.wanted(held(app));
	let side = app.regions.sidebar;
	if want == s.reveal.peek {
		if let Some((timer, _)) = app.sidebar.timer.take() {
			app.ui.cancel_timer_for(side, timer);
		}
		return;
	}
	if app.sidebar.timer.is_some_and(|(_, to)| to == want) {
		return;
	}
	if let Some((timer, _)) = app.sidebar.timer.take() {
		app.ui.cancel_timer_for(side, timer);
	}
	let ms = if want { REVEAL_MS } else { HIDE_MS };
	let timer = app.ui.after_for(side, ms, move |doc| {
		doc.emit(side, RevealAction(want));
	});
	app.sidebar.timer = Some((timer, want));
}

/// Focus, menu and pointer changes can reveal the column between presentations.
pub fn sync(app: &mut Tern) {
	let side = app.regions.sidebar;
	visibility(app, side);
}

fn visibility(app: &mut Tern, side: NodeId) {
	sync_swipe_gate(app);
	let menu = hidden(app);
	let auto = menu == Some(true);
	let html = app.ui.root();
	let list = vtabs::vertical(app);
	// The drawer cuts through native pages for the full slide. Its separate
	// transparent header only cuts through while visible.
	app.ui.memo::<Sidebar, _>(side, (menu, list), |doc, side| {
		doc.toggle_class(html, "tabs-auto", auto);
		doc.set_native_hole(side, auto && list);
		super::defer(doc, |app| app.bar.set_bar(super::window::menu_bar(app)));
	});
	if !auto {
		app.sidebar.reveal.reset();
		if let Some((timer, _)) = app.sidebar.timer.take() {
			app.ui.cancel_timer_for(side, timer);
		}
	} else if app.sidebar.reveal.peek {
		settle(app);
	}
	let out = auto && (app.sidebar.reveal.peek || needed(app));
	ui!(patch &mut app.ui, html => <html class:tn-vt-out={out}/>);
	let head = matches!(super::shell::layout(app), Some(Layout::Rail | Layout::Studio));
	let bar = super::tabbar::bar(app);
	app.ui.set_native_hole(bar, auto && head && (!list || out));
}

/// Whether the auto-hidden column is out (automation state; `false` while
/// it does not auto-hide).
pub fn out(app: &Tern) -> bool {
	autohide(app) && (app.sidebar.reveal.peek || needed(app))
}

#[cfg(all(test, native))]
mod tests {
	use std::{path::PathBuf, rc::Rc};

	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton};

	use super::*;
	use crate::{
		session::Session,
		settings::{Layout, Settings, TabOrientation},
	};

	fn app(layout: Layout, tabs: TabOrientation) -> Tern {
		let settings = Settings { layout, tabs, tabs_resizable: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		app.ui.update(100.0);
		app
	}

	fn assert_width(app: &Tern, expected: Option<u16>) {
		assert_eq!(width(app), expected);
		assert_eq!(app.session.settings.tabs_width, expected);
	}

	fn grip(app: &Tern, selector: &str) -> NodeId {
		app.ui
			.query_all(selector)
			.expect("parses")
			.into_iter()
			.next()
			.expect("grip")
	}

	fn drag(app: &mut Tern, x0: f32, y: f32, x1: f32) {
		let button = PointerButton::Primary;
		let pointer = Pointer::MOUSE;
		let mods = Modifiers::default();
		app.ui
			.handle_input(InputEvent::PointerDown { x: x0, y, button, clicks: 1, pointer, mods });
		app.drain_deferred();
		app.ui
			.handle_input(InputEvent::PointerMove { x: x1, y, pointer, mods });
		app.drain_deferred();
		app.ui
			.handle_input(InputEvent::PointerUp { x: x1, y, button, pointer, mods });
		app.drain_deferred();
		app.ui.update(200.0);
		app.drain_deferred();
	}

	fn dblclick(app: &mut Tern, x: f32, y: f32) {
		let button = PointerButton::Primary;
		let pointer = Pointer::MOUSE;
		let mods = Modifiers::default();
		app.ui
			.handle_input(InputEvent::PointerDown { x, y, button, clicks: 2, pointer, mods });
		app.drain_deferred();
		app.ui
			.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		app.drain_deferred();
		app.ui.update(300.0);
		app.drain_deferred();
	}

	#[test]
	fn resizable_defaults_off_and_toggling_off_restores_default_without_losing_saved_width() {
		let settings =
			Settings { layout: Layout::Studio, tabs: TabOrientation::Vertical, ..Settings::default() };
		assert!(!settings.tabs_resizable, "off by default");
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		app.ui.update(100.0);

		let grip = grip(&app, ".tn-vt-grip");
		assert_eq!(app.ui.rect(grip).raw().w, 0.0, "grip hidden while setting is off");
		drag(&mut app, COLUMN, 300.0, COLUMN + 100.0);
		assert_width(&app, None);
		assert!((app.ui.rect(app.regions.sidebar).raw().w - COLUMN).abs() < 1.0);

		// Turning it on shows the grip and allows resizing.
		app.session.settings.tabs_resizable = true;
		app.render();
		app.ui.update(200.0);
		let r = app.ui.rect(grip).raw();
		assert!(r.w > 0.0, "grip shown once enabled");
		drag(&mut app, r.center().x, r.center().y, r.center().x + 84.0);
		assert_width(&app, Some(320));
		assert!((app.ui.rect(app.regions.sidebar).raw().w - 320.0).abs() < 1.0);

		// Turning it back off hides the grip and returns to the default width,
		// keeping the saved width for if the user turns it on again.
		app.session.settings.tabs_resizable = false;
		app.render();
		app.ui.update(300.0);
		assert_eq!(app.ui.rect(grip).raw().w, 0.0);
		assert_width(&app, Some(320));
		assert!((app.ui.rect(app.regions.sidebar).raw().w - COLUMN).abs() < 1.0);

		app.session.settings.tabs_resizable = true;
		app.render();
		app.ui.update(400.0);
		assert!((app.ui.rect(app.regions.sidebar).raw().w - 320.0).abs() < 1.0);
	}

	#[test]
	fn dragging_the_vertical_grip_resizes_and_double_click_resets() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let grip = grip(&app, ".tn-vt-grip");
		let r = app.ui.rect(grip).raw();
		assert!((app.ui.rect(app.regions.sidebar).raw().w - COLUMN).abs() < 1.0);

		drag(&mut app, r.center().x, r.center().y, r.center().x + 84.0);
		assert_width(&app, Some(320));
		assert!((app.ui.rect(app.regions.sidebar).raw().w - 320.0).abs() < 1.0);

		let r = app.ui.rect(grip).raw();
		dblclick(&mut app, r.center().x, r.center().y);
		assert_width(&app, None);
		assert!((app.ui.rect(app.regions.sidebar).raw().w - COLUMN).abs() < 1.0);
	}

	/// A step of the drag costs the chrome's styles, not those of every node
	/// in every open chat: the panes move beside the column with the styles
	/// they had.
	#[test]
	fn dragging_the_edge_moves_the_panes_without_restyling_their_contents() {
		let vertical = Layout::ALL.map(|layout| (layout, TabOrientation::Vertical, ".tn-vt-grip"));
		let rail = (Layout::Rail, TabOrientation::Horizontal, ".tn-rail-grip");
		for (layout, tabs, selector) in vertical.into_iter().chain([rail]) {
			let mut app = app(layout, tabs);
			let styles = |app: &Tern| {
				app.ui
					.query_all(".tn-pane *")
					.expect("parses")
					.into_iter()
					.map(|node| (node, Rc::clone(&app.ui.node(node).style().computed)))
					.collect::<Vec<_>>()
			};
			let drag_by = |app: &mut Tern, dx: f32| {
				let at = app.ui.rect(grip(app, selector)).raw().center();
				drag(app, at.x, at.y, at.x + dx);
			};
			// The terminal measures its cells at the first resize.
			drag_by(&mut app, 20.0);
			let pane = grip(&app, ".tn-pane");
			let before = styles(&app);
			assert!(!before.is_empty(), "{layout:?}: a pane is open");
			let x = app.ui.rect(pane).raw().x;

			drag_by(&mut app, 60.0);
			let moved = app.ui.rect(pane).raw().x - x;
			assert!((moved - 60.0).abs() < 1.0, "{layout:?} {tabs:?}: the pane moved {moved}px");
			for ((node, old), (same, new)) in before.iter().zip(styles(&app)) {
				assert_eq!(*node, same);
				assert!(Rc::ptr_eq(old, &new), "{layout:?} {tabs:?}: {node:?} took a new style");
			}
		}
	}

	#[test]
	fn width_clamps_to_bounds_and_window_without_losing_saved_preference() {
		let mut app = app(Layout::Tiles, TabOrientation::Vertical);
		use stencil_window::Doc;

		set_width(&mut app, Some(900));
		app.ui.update(200.0);
		assert_width(&app, Some(MAX_TABS_WIDTH));
		assert!((app.ui.rect(app.regions.sidebar).raw().w - f32::from(MAX_TABS_WIDTH)).abs() < 1.0);

		// Narrowing the window clamps the drawn column without overwriting the
		// saved setting.
		app.ui.set_viewport(700.0, 800.0, 1.0);
		app.tick(300.0);
		app.ui.update(300.0);
		assert_width(&app, Some(MAX_TABS_WIDTH));
		assert!((app.ui.rect(app.regions.sidebar).raw().w - 315.0).abs() < 1.0);

		// Widening restores the saved width.
		app.ui.set_viewport(1400.0, 800.0, 1.0);
		app.tick(400.0);
		app.ui.update(400.0);
		assert!((app.ui.rect(app.regions.sidebar).raw().w - f32::from(MAX_TABS_WIDTH)).abs() < 1.0);
	}

	#[test]
	fn dragging_tracks_pointer_under_ui_zoom() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		app.session.settings.ui_font_size = Some(crate::settings::DEFAULT_FONT * 3 / 2);
		app.render();
		app.ui.update(150.0);
		let zoom = crate::view::zoom::factor(&app);
		let grip = grip(&app, ".tn-vt-grip");
		let start_w = app.ui.rect(app.regions.sidebar).raw().w;
		let r = app.ui.rect(grip).raw();

		drag(&mut app, r.center().x, r.center().y, r.center().x + 90.0);
		let end_w = app.ui.rect(app.regions.sidebar).raw().w;
		assert!(
			(end_w - (start_w + 90.0)).abs() < 2.0,
			"rendered edge followed pointer 1:1 under zoom {zoom}: {start_w} -> {end_w}"
		);
	}

	#[test]
	fn dragging_past_half_minimum_collapses_and_restores_previous_width() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		set_width(&mut app, Some(300));
		app.ui.update(200.0);
		let grip = grip(&app, ".tn-vt-grip");
		let r = app.ui.rect(grip).raw();

		drag(&mut app, r.center().x, r.center().y, 40.0);
		assert_eq!(hidden(&app), Some(true), "collapsed to auto-hide");
		assert!(app.session.settings.tabs_autohide);
		assert_width(&app, Some(300));
	}

	#[test]
	fn sidebar_changes_only_move_this_window_and_set_defaults_for_new_windows() {
		let mut a = app(Layout::Studio, TabOrientation::Vertical);
		let mut b = app(Layout::Studio, TabOrientation::Vertical);
		set_width(&mut b, Some(280));

		let follow = |a: &Tern, b: &mut Tern| {
			// Headless windows don't publish their own saves.
			crate::settings::publish(&a.session.settings);
			assert!(b.session.follow_saved().is_some(), "the other window takes the save on");
			b.render();
			assert_eq!(hidden(b), Some(false));
			assert_eq!(width(b), Some(280));
		};

		let grip = grip(&a, ".tn-vt-grip");
		let r = a.ui.rect(grip).raw();
		drag(&mut a, r.center().x, r.center().y, r.center().x + 84.0);
		assert_width(&a, Some(320));
		follow(&a, &mut b);

		let r = a.ui.rect(grip).raw();
		drag(&mut a, r.center().x, r.center().y, 40.0);
		assert_eq!(hidden(&a), Some(true));
		assert_width(&a, Some(320));
		follow(&a, &mut b);

		toggle(&mut a);
		assert_eq!(hidden(&a), Some(false));
		toggle(&mut a);
		assert_eq!(hidden(&a), Some(true));
		follow(&a, &mut b);

		let fresh = Tern::new(Session::new(b.session.settings, PathBuf::from("/tmp"), true));
		assert_eq!(hidden(&fresh), Some(true));
		assert_width(&fresh, Some(320));
	}

	#[test]
	fn dragging_the_rail_horizontal_grip_resizes_and_double_click_resets() {
		let mut app = app(Layout::Rail, TabOrientation::Horizontal);
		let grip = grip(&app, ".tn-rail-grip");
		let bar = crate::view::tabbar::bar(&app);
		assert!((app.ui.rect(bar).raw().w - RAIL_COLUMN).abs() < 1.0);

		let r = app.ui.rect(grip).raw();
		drag(&mut app, r.center().x, r.center().y, r.center().x + 68.0);
		assert_width(&app, Some(280));
		assert!((app.ui.rect(bar).raw().w - 280.0).abs() < 1.0);

		let r = app.ui.rect(grip).raw();
		dblclick(&mut app, r.center().x, r.center().y);
		assert_width(&app, None);
		assert!((app.ui.rect(bar).raw().w - RAIL_COLUMN).abs() < 1.0);
	}

	#[test]
	fn the_widget_bar_neither_reveals_nor_holds_the_sidebar() {
		use crate::{settings::Density, widgets::Placed};

		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		app.session.settings.widgets = vec![Placed::new("cwd")];
		app.session.settings.ui_font_size = Some(crate::settings::DEFAULT_FONT * 3 / 2);
		app.session.settings.density = Density::Islands;
		set_hidden(&mut app, true);
		app.ui.update(500.0);
		let bar = crate::view::widgets::bar(&app);
		let top = app.ui.rect(bar).raw().y;
		let side = app.regions.sidebar;
		let wait = |app: &mut Tern| {
			let now = app.ui.now;
			stencil_window::update(app, now);
			stencil_window::update(app, now + 500.0);
		};
		let rest = |app: &mut Tern, y| {
			app.ui.handle_input(InputEvent::PointerMove {
				x: 2.0,
				y,
				pointer: Pointer::MOUSE,
				mods: Modifiers::default(),
			});
			app.drain_deferred();
			wait(app);
		};
		rest(&mut app, top + 8.0);
		assert!(!out(&app), "the edge beside the widgets stays inactive");
		rest(&mut app, top - 8.0);
		assert!(out(&app), "the strip above the widgets still opens the drawer");
		assert!((app.ui.rect(side).raw().bottom() - top).abs() < 1.0);
		rest(&mut app, top + 8.0);
		assert!(!out(&app), "leaving through the foot hides the drawer");

		crate::view::widgets::toggle(&mut app);
		wait(&mut app);
		assert!(out(&app), "hiding the bar exposes the strip under the pointer");
		crate::view::widgets::toggle(&mut app);
		wait(&mut app);
		assert!(!out(&app), "showing the bar hides the drawer without a pointer move");
	}

	#[test]
	fn autohide_drawer_stays_open_while_dragging_its_grip() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		app.sidebar.reveal.peek = true;
		set_hidden(&mut app, true);
		app.ui.update(200.0);
		assert!(out(&app));

		let grip = grip(&app, ".tn-vt-grip");
		let r = app.ui.rect(grip).raw();
		let button = PointerButton::Primary;
		let pointer = Pointer::MOUSE;
		let mods = Modifiers::default();
		app.ui.handle_input(InputEvent::PointerDown {
			x: r.center().x,
			y: r.center().y,
			button,
			clicks: 1,
			pointer,
			mods,
		});
		app.drain_deferred();
		app.ui.handle_input(InputEvent::PointerMove {
			x: r.center().x + 120.0,
			y: r.center().y,
			pointer,
			mods,
		});
		app.drain_deferred();
		app.ui.update(800.0);
		app.drain_deferred();
		assert!(out(&app), "drawer stayed out during drag");
		assert_eq!(width(&app), Some(356));
		assert_eq!(app.session.window_chrome().tabs_width, None);
		assert_eq!(app.session.settings.tabs_width, None);
		app.ui.handle_input(InputEvent::PointerUp {
			x: r.center().x + 120.0,
			y: r.center().y,
			button,
			pointer,
			mods,
		});
		app.drain_deferred();
		app.ui.update(900.0);
		app.drain_deferred();
		assert_width(&app, Some(356));
	}

	fn pad(dx: f32, dy: f32, phase: ScrollPhase) -> InputEvent {
		pad_at(640.0, 400.0, dx, dy, phase)
	}

	fn pad_at(x: f32, y: f32, dx: f32, dy: f32, phase: ScrollPhase) -> InputEvent {
		InputEvent::Wheel {
			x,
			y,
			dx,
			dy,
			precise: true,
			phase,
			momentum: stencil_ui::ScrollPhase::None,
			mods: Modifiers::default(),
		}
	}

	fn play(app: &mut Tern, events: &[InputEvent]) {
		for ev in events {
			app.ui.handle_input(ev.clone());
			app.drain_deferred();
		}
	}

	/// A two-finger swipe far enough to commit: fingers left (`dx > 0`) or
	/// right (`dx < 0`).
	fn swipe_x(app: &mut Tern, dx: f32) {
		use stencil_ui::ScrollPhase::{Began, Changed, Ended};
		play(app, &[
			pad(0.0, 0.0, Began),
			pad(dx.signum() * 12.0, 0.0, Changed),
			pad(dx, 0.0, Changed),
			pad(dx, 0.0, Changed),
			pad(0.0, 0.0, Ended),
		]);
	}

	#[test]
	fn rail_swipes_move_the_native_column_and_reclaim_its_space() {
		let mut app = app(Layout::Rail, TabOrientation::Horizontal);
		let bar = super::super::tabbar::bar(&app);
		let panel = app.regions.panel;
		let width = app.ui.rect(bar).raw().w;
		assert!(width > STRIP);
		swipe_x(&mut app, 90.0);
		app.ui.update(200.0);
		app.ui.update(600.0);
		assert!((app.ui.rect(panel).raw().x - STRIP).abs() < 1.0);
		assert!((app.ui.rect(bar).raw().right() - STRIP).abs() < 1.0);

		play(&mut app, &[InputEvent::PointerMove {
			x:       2.0,
			y:       300.0,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		}]);
		stencil_window::update(&mut app, 800.0);
		app.drain_deferred();
		stencil_window::update(&mut app, 1200.0);
		assert!(out(&app));
		assert!(app.ui.rect(bar).raw().x.abs() < 1.0);
		assert!((app.ui.rect(panel).raw().x - STRIP).abs() < 1.0);
		swipe_x(&mut app, -90.0);
		app.ui.update(1600.0);
		assert_eq!(hidden(&app), Some(false));
		assert!((app.ui.rect(panel).raw().x - width).abs() < 1.0);
		assert_eq!(app.session.settings.tabs, TabOrientation::Horizontal);
	}

	#[test]
	fn two_finger_swipe_left_hides_and_right_shows_the_sidebar() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		assert_eq!(hidden(&app), Some(false));

		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(true), "swipe left hides the column");

		swipe_x(&mut app, -90.0);
		assert_eq!(hidden(&app), Some(false), "swipe right shows the column");
	}

	#[test]
	fn sidebar_swipes_are_independent_of_three_finger_navigation() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		app.session.settings.sidebar_swipes = false;
		app.render();
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false));

		app.session.settings.sidebar_swipes = true;
		app.session.settings.three_finger_swipes = false;
		app.render();
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(true));

		app.session.settings.sidebar_swipes = false;
		app.render();
		swipe_x(&mut app, -90.0);
		assert_eq!(hidden(&app), Some(true));
	}

	#[test]
	fn a_short_two_finger_swipe_leaves_the_sidebar() {
		use stencil_ui::ScrollPhase::{Began, Changed, Ended};
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		// Small steps: a last step of 12px or more would flick-commit even
		// short of half the swipe distance (`SwipeTuning::flick`).
		play(&mut app, &[
			pad(0.0, 0.0, Began),
			pad(12.0, 0.0, Changed),
			pad(8.0, 0.0, Changed),
			pad(8.0, 0.0, Changed),
			pad(4.0, 0.0, Changed),
			pad(0.0, 0.0, Ended),
		]);
		assert_eq!(hidden(&app), Some(false), "short of the commit distance");
	}

	#[test]
	fn swiping_past_the_right_edge_does_not_hide_the_sidebar() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let body = app.ui.body();
		let scroller = ui!(retain &mut app.ui, body =>
			<div style="position:fixed;inset:300px 500px;overflow:auto;z-index:999">
				<div style="width:800px;height:150px"/>
			</div>
		);
		app.ui.update(200.0);
		let end = app.ui.max_scroll(scroller).x;
		assert!(end > 0.0);
		app.ui
			.scroll_to(scroller, end, 0.0, stencil_ui::ScrollBehavior::Instant);
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false));
		swipe_x(&mut app, -90.0);
		assert!(app.ui.node(scroller).scroll.x < end, "scroll back into the content");
	}

	#[test]
	fn a_diagonal_gesture_that_scrolled_vertically_stays_a_scroll() {
		use stencil_ui::ScrollPhase::{Began, Changed, Ended};

		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let body = app.ui.body();
		let scroller = ui!(retain &mut app.ui, body =>
			<div style="position:fixed;inset:300px 500px;overflow:auto;z-index:999">
				<div style="height:800px"/>
			</div>
		);
		app.ui.update(200.0);
		assert_eq!(app.ui.user_scrollable(scroller), [false, true]);
		play(&mut app, &[
			pad(0.0, 0.0, Began),
			pad(0.0, 3.0, Changed),
			pad(12.0, 0.0, Changed),
			pad(160.0, 8.0, Changed),
			pad(0.0, 0.0, Ended),
		]);
		assert!(app.ui.node(scroller).scroll.y > 3.0, "vertical travel continued");
		assert_eq!(hidden(&app), Some(false));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(true), "the next gesture starts fresh");
	}

	#[test]
	fn carousel_controls_keep_the_sidebar_from_swiping() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let body = app.ui.body();
		let carousel = ui!(retain &mut app.ui, body =>
			<div class="sf-carousel" style="position:fixed;inset:300px 500px;z-index:999">
				<button style="width:100%;height:100%">"Next"</button>
			</div>
		);
		app.ui.update(200.0);
		let hit = app.ui.hit_test(640.0, 400.0).expect("control");
		assert!(app.ui.inclusive_ancestors(hit).any(|n| n == carousel));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn a_git_block_without_history_keeps_the_swipe() {
		let dir = tempfile::tempdir().expect("empty directory");
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.session
			.open_git(stencil_git::repos::Place::local(dir.path().to_owned()));
		app.render();
		app.ui.update(500.0);
		let git = grip(&app, ".gb");
		let at = app.ui.rect(git).raw().center();
		let target = app.ui.hit_test(at.x, at.y).expect("git content");
		assert!(app.ui.inclusive_ancestors(target).any(|n| n == git));
		use stencil_ui::ScrollPhase::{Began, Changed, Ended};
		for (dx, phase) in [(0.0, Began), (12.0, Changed), (160.0, Changed), (0.0, Ended)] {
			play(&mut app, &[pad_at(at.x, at.y, dx, 0.0, phase)]);
		}
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn a_modal_toolbar_keeps_swipes_even_before_the_gate_refreshes() {
		use stencil_ui::top_layer::{InputTrap, LayerTier};

		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let body = app.ui.body();
		let modal = ui!(retain &mut app.ui, body =>
			<div style="position:fixed;inset:0">
				<button style="width:100%;height:100%">"Annotate"</button>
			</div>
		);
		app.ui
			.show_top_layer(modal, LayerTier::Modal, InputTrap::Modal);
		app.ui.update(200.0);
		let hit = app.ui.hit_test(640.0, 400.0).expect("modal toolbar");
		assert!(app.ui.inclusive_ancestors(hit).any(|n| n == modal));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn settings_blocks_sidebar_swipes() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		crate::view::prefs::open(&mut app, None);
		assert!(crate::view::prefs::is_open(&app));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn the_lightbox_blocks_sidebar_swipes() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		crate::view::lightbox::open_diagram(&mut app, "graph TD; A-->B");
		assert!(crate::view::lightbox::is_open(&app));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn a_vertical_two_finger_scroll_does_not_hide_the_sidebar() {
		use stencil_ui::ScrollPhase::{Began, Changed, Ended};
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		play(&mut app, &[
			pad(0.0, 0.0, Began),
			pad(0.0, 12.0, Changed),
			pad(0.0, 90.0, Changed),
			pad(0.0, 90.0, Changed),
			pad(0.0, 0.0, Ended),
		]);
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn swipe_left_when_hidden_and_right_when_shown_do_nothing() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		swipe_x(&mut app, -90.0);
		assert_eq!(hidden(&app), Some(false), "already showing");

		toggle(&mut app);
		assert_eq!(hidden(&app), Some(true));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(true), "already hidden");
	}

	#[test]
	fn two_finger_swipe_does_nothing_with_tabs_along_the_top() {
		let mut app = app(Layout::Studio, TabOrientation::Horizontal);
		assert_eq!(hidden(&app), None);
		swipe_x(&mut app, 90.0);
		assert!(!app.session.settings.tabs_autohide);
		assert_eq!(hidden(&app), None);
	}

	#[test]
	fn three_finger_swipe_does_not_hide_the_sidebar() {
		use stencil_ui::ScrollPhase::{Began, Changed, Ended};
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let fingers = |dx, phase| InputEvent::FingerSwipe { x: 640.0, y: 400.0, dx, dy: 0.0, phase };
		play(&mut app, &[
			fingers(0.0, Began),
			fingers(-80.0, Changed),
			fingers(-80.0, Changed),
			fingers(0.0, Ended),
		]);
		assert_eq!(hidden(&app), Some(false), "three fingers cycle tabs");
	}

	#[test]
	fn sidebar_toggle_command_still_hides_and_shows() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		crate::view::commands::Command::Sidebar.run(&mut app);
		assert_eq!(hidden(&app), Some(true));
		crate::view::commands::Command::Sidebar.run(&mut app);
		assert_eq!(hidden(&app), Some(false));
	}

	#[test]
	fn two_finger_swipe_does_not_toggle_sidebar_when_git_dialog_is_open() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let origin = crate::view::git::Origin::repo(stencil_git::repos::Place::local("/tmp".into()));
		crate::view::git::dialog::open(&mut app, &origin, crate::view::git::dialog::Form::AddRemote);
		assert!(crate::view::git::dialog::is_open(&app));
		swipe_x(&mut app, 90.0);
		assert_eq!(hidden(&app), Some(false), "swipe should not toggle when git dialog is open");
	}

	#[test]
	fn stranded_claimed_state_does_not_cause_wrong_direction_commit() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let body = app.ui.body();
		app.ui.set_state(body, SwipeGate {
			free:    true,
			shown:   true,
			claimed: true,
			hide:    true,
		});
		swipe_x(&mut app, -90.0);
		assert_eq!(hidden(&app), Some(false), "sidebar should not toggle from stranded state");
		assert!(
			!app.ui.state::<SwipeGate>(body).expect("gate").claimed,
			"a new gesture clears the stranded claim"
		);
	}

	/// A swipe whose `Began` another handler prevented still clears a
	/// stranded claim, so a later end cannot commit the stale action.
	#[test]
	fn a_prevented_began_clears_a_stranded_claim() {
		let mut app = app(Layout::Studio, TabOrientation::Vertical);
		let body = app.ui.body();
		app.ui
			.on_capture(body, stencil_ui::EventKind::Swipe, |_doc, ev| {
				if ev.phase == stencil_ui::ScrollPhase::Began {
					ev.prevent();
				}
			});
		app.ui.set_state(body, SwipeGate {
			free:    true,
			shown:   true,
			claimed: true,
			hide:    true,
		});
		swipe_x(&mut app, 90.0);
		assert!(
			!app.ui.state::<SwipeGate>(body).expect("gate").claimed,
			"a prevented Began clears the stranded claim"
		);
		assert_eq!(hidden(&app), Some(false), "no stale hide committed");
	}
}
