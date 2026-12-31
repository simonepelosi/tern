//! The Agent Inspector's place in the window: the column at the stage's
//! right edge beside omp's chat, its width and when it shows. What it shows
//! is [`super::inspector`]'s.
//!
//! The column (`.tn-inspector`) hangs just outside the stage (`left:100%`,
//! the Files pane's mirror, `stage.css`) and the stage gives up its width
//! as an inline `margin-right` ([`super::stage::make_room`]), so it keeps
//! the stage's top and bottom under every layout's bars and the panes'
//! percentages lay out beside it. A Files pane on the right stands beyond
//! it: the inspector stays beside its chat, and Files stays put as the
//! inspector folds.
//! The host stays empty for [`super::inspector::sync`] to fill; its resize
//! edge is a sibling (`.tn-insp-grip`): dragged to change the width,
//! double-clicked back to the default, ← and → while it has the keys.
//!
//! **When it shows.** The window's Agent Inspector toggle turns it on
//! (off by default: Settings › Appearance › Programs, the palette). While
//! on, it shows if the focused pane is an omp chat with the tray
//! ([`super::inspector::available`], where the tab bar offers to hide it)
//! and the chat keeps at least [`MIN_INSPECTOR_CHAT`] beside the narrowest
//! inspector ([`fit`]). Folded anywhere else (the phone shell, an embedded
//! or quick terminal, a block that is no omp chat, a narrow window), the
//! toggle and width stay as they are and it comes back as the context does.
//! The width is what the user asked for; a narrower window narrows the
//! column without changing it.
//!
//! **When it renders.** [`Dock`]'s reaction runs after the stage on every
//! presentation and on screen-only ones too (omp's tray arrives as output),
//! and once the stage's size settles ([`stage_resized`]); while the column
//! shows, each of them calls [`super::inspector::sync`], which keeps what
//! did not change. Folding never takes the keys from the grid; it gives
//! them back when they were in the column.

use stencil_kit::motion::{flip_spring, presented};
use stencil_ui::{
	EventKind, Key, NodeId, PointerButton,
	anim::{AnimId, Fill},
	css::Property as P,
	gfx::Rect,
	ui,
};

use super::{
	Tern,
	reactive::{self, Change, Phase, Reaction},
};
use crate::settings::{DEFAULT_INSPECTOR_WIDTH, INSPECTOR_WIDTH_RANGE, MIN_INSPECTOR_CHAT};

/// How far one ← or → on the resize edge moves it (px).
const KEY_STEP: i16 = 16;

/// A drag of the column's left edge.
#[derive(Clone, Copy, Debug)]
struct Grip {
	/// Viewport `x` where the drag started.
	x0:    f32,
	/// The column's width when the drag started (px).
	w0:    u16,
	/// The width asked for before the drag.
	prev:  u16,
	/// The width asked for by the current drag.
	width: u16,
}

impl Grip {
	/// The width to keep once the drag ends with the column `reached` wide:
	/// what it shows (a drag past the chat's room stops there), or the width
	/// asked for before when it did not move, which a narrow window may show
	/// narrower.
	const fn keeps(self, reached: u16) -> u16 {
		if reached == self.w0 {
			self.prev
		} else {
			reached
		}
	}
}

/// The column's nodes and the room it takes.
#[derive(Debug, Default)]
pub struct Dock {
	/// `.tn-inspector`, the host [`super::inspector::sync`] fills.
	host:   NodeId,
	/// `.tn-insp-grip`, the resize edge beside it.
	grip:   NodeId,
	/// The stage's width without the column (px, as last laid out; 0 before
	/// the first layout).
	full:   f32,
	/// The room the column takes (px; 0 while folded) and the pane it shows.
	shown:  Option<(u64, u16)>,
	/// Active drag of the resize edge.
	drag:   Option<Grip>,
	/// The travel of the column and its resize edge beside a Files pane
	/// sliding on the right ([`ride`]).
	travel: [Option<AnimId>; 2],
}

impl Reaction for Dock {
	type Props = ();

	const PHASE: Phase = Phase::Details;
	const SCREENS: bool = true;

	fn react(app: &mut Tern, _: NodeId, (): &(), _: Change) {
		sync(app);
	}
}

/// Mounts the empty host and its resize edge into the stage and installs
/// the reaction that places them.
pub(in crate::view) fn install(app: &mut Tern) {
	let stage = app.stage.root();
	let doc = &mut app.ui;
	let host = ui!(retain doc, stage => <div class="tn-inspector"/>);
	let description =
		stencil_i18n::tr!("files_carly.files_mod.drag_to_resize_double_click_for_the_default_width");
	let label = stencil_i18n::tr!("prefs.appearance.agent_inspector");
	let (min, max) = INSPECTOR_WIDTH_RANGE;
	let grip = ui!(retain doc, stage =>
		<div class="tn-insp-grip" role="separator" tabindex="0" aria-orientation="vertical"
			aria-label={label} aria-description={description}
			aria-valuemin={u32::from(min)} aria-valuemax={u32::from(max)}/>
	);
	doc.on_event(grip, EventKind::PointerDown, |doc, ev| {
		let (button, x, current) = (ev.button, ev.x, ev.current);
		if button != PointerButton::Primary {
			return;
		}
		ev.stop();
		ev.prevent();
		super::defer(doc, move |app| grip_down(app, x, current));
	});
	doc.on_event(grip, EventKind::PointerMove, |doc, ev| {
		let x = ev.x;
		super::defer(doc, move |app| grip_move(app, x));
	});
	for kind in [EventKind::PointerUp, EventKind::LostPointerCapture] {
		doc.on_event(grip, kind, |doc, ev| {
			let current = ev.current;
			super::defer(doc, move |app| grip_up(app, current, false));
		});
	}
	doc.on_event(grip, EventKind::PointerCancel, |doc, ev| {
		let current = ev.current;
		super::defer(doc, move |app| grip_up(app, current, true));
	});
	doc.on_event(grip, EventKind::DblClick, |doc, ev| {
		ev.stop();
		super::defer(doc, |app| set_width(app, DEFAULT_INSPECTOR_WIDTH));
	});
	doc.on_event(grip, EventKind::KeyDown, |doc, ev| {
		// The edge sits at the column's left: ← widens it.
		let step = match ev.key {
			Some(Key::Left) => KEY_STEP,
			Some(Key::Right) => -KEY_STEP,
			Some(Key::Home) => {
				ev.prevent();
				ev.stop();
				super::defer(doc, |app| set_width(app, DEFAULT_INSPECTOR_WIDTH));
				return;
			},
			_ => return,
		};
		ev.prevent();
		ev.stop();
		super::defer(doc, move |app| {
			let asked = app.session.window_chrome().inspector_width;
			let shown = app.insp_dock.shown.map_or(asked, |(_, w)| w);
			set_width(app, stepped(asked, shown, step));
		});
	});
	app.insp_dock = Dock { host, grip, ..Dock::default() };
	reactive::install::<Dock>(&mut app.ui, stage, ());
}

/// Whether the window can show the column at all: a desktop window's own
/// stage, never the phone shell, an embedded terminal or the quick
/// terminal's card (the palette lists the command only here).
pub fn supported(app: &Tern) -> bool {
	super::shell::layout(app).is_some() && !app.is_quick()
}

/// The room the column takes beside the stage (px; 0 while folded).
pub fn room(app: &Tern) -> f32 {
	app.insp_dock.shown.map_or(0.0, |(_, w)| f32::from(w))
}

/// Where the column shows (viewport px), a travel under way ([`ride`])
/// ending there; `None` while folded.
pub fn stand(app: &mut Tern) -> Option<Rect> {
	app.insp_dock.shown?;
	let host = app.insp_dock.host;
	let shown = presented(&app.ui, host).map(|p| p.rect);
	for anim in std::mem::take(&mut app.insp_dock.travel)
		.into_iter()
		.flatten()
	{
		app.ui.anim_cancel(anim);
	}
	Some(shown.unwrap_or_else(|| app.ui.rect(host).raw()))
}

/// Has the column and its resize edge travel from where the column stood
/// (`from`, [`stand`]) into their place over `ms`.
///
/// On the spring of the stage's panes beside them: a Files pane on the right
/// took its room beyond the column or gave it back.
pub fn ride(app: &mut Tern, from: Rect, ms: f64) {
	let Dock { host, grip, .. } = app.insp_dock;
	let dx = from.x - app.ui.rect(host).raw().x;
	let spring = super::stage::glide_spring(ms);
	app.insp_dock.travel = [host, grip].map(|node| {
		let to = app.ui.rect(node).raw();
		flip_spring(&mut app.ui, node, to.translate(dx, 0.0), to, spring, Fill::None)
			.map(|(anim, _)| anim)
	});
}

/// Whether keyboard focus is in the column or on its resize edge.
pub fn has_focus(app: &Tern) -> bool {
	let Dock { host, grip, .. } = app.insp_dock;
	app.ui
		.focused()
		.is_some_and(|f| f == grip || f == host || app.ui.ancestors(f).any(|a| a == host))
}

/// Turns the column on or off and saves it (the palette's Show/Hide Agent
/// Inspector, the tab bar's toggle, the inspector's own close button).
pub fn toggle(app: &mut Tern) {
	app.change_chrome(|c| c.agent_inspector = !c.agent_inspector);
	sync(app);
	app.render();
}

/// What the toggles do now: "Hide Agent Inspector" while it is on.
pub fn toggle_label(app: &Tern) -> std::borrow::Cow<'static, str> {
	if app.session.window_chrome().agent_inspector {
		stencil_i18n::tr!("core.inspector_dock.hide")
	} else {
		stencil_i18n::tr!("core.inspector_dock.show")
	}
}

/// The stage's size settled ([`super::stage`]'s fit): its width with the
/// column's room put back is what the column and the chat share.
pub fn stage_resized(app: &mut Tern, size: stencil_ui::gfx::Size) {
	let full = size.w + room(app);
	if (full - app.insp_dock.full).abs() < 0.5 {
		return;
	}
	app.insp_dock.full = full;
	sync(app);
}

/// The width (px) the column takes beside a stage `full` px wide without
/// it, whose chat pane spans `share` of the stage, for the width `want`
/// the user asked for: `want` within [`INSPECTOR_WIDTH_RANGE`], narrowed so
/// the chat keeps [`MIN_INSPECTOR_CHAT`]; `None` when even the narrowest
/// column would leave the chat less (the column folds).
///
/// The panes keep their shares of the stage as it narrows: the chat is
/// `share × (full − width)` wide beside the column.
fn fit(want: u16, full: f32, share: f32) -> Option<u16> {
	let (min, max) = INSPECTOR_WIDTH_RANGE;
	if !(full.is_finite() && share.is_finite() && share > 0.0) {
		return None;
	}
	let room = full - f32::from(MIN_INSPECTOR_CHAT) / share.min(1.0);
	if room < f32::from(min) {
		return None;
	}
	let cap = room.floor().min(f32::from(max)) as u16;
	Some(want.clamp(min, max).min(cap))
}

/// The width requested by the current drag, or the window's saved width.
fn asked_width(app: &Tern) -> u16 {
	app.insp_dock
		.drag
		.map_or(app.session.window_chrome().inspector_width, |g| g.width)
}

/// The pane the column shows for and its width, or `None` where it folds.
/// Reads the tray only while the toggle is on.
fn wanted(app: &Tern) -> Option<(u64, u16)> {
	if !app.session.window_chrome().agent_inspector || !supported(app) || app.insp_dock.full <= 0.0 {
		return None;
	}
	let pane = app.session.focus_id()?;
	let share = super::stage::width_share(app, pane)?;
	if !super::inspector::available(app, pane) {
		return None;
	}
	fit(asked_width(app), app.insp_dock.full, share).map(|w| (pane, w))
}

/// Places the column where it is wanted, then has it render.
fn sync(app: &mut Tern) {
	let want = wanted(app);
	if app.insp_dock.shown != want {
		place(app, want);
	}
	sync_toggles(app);
	if let Some((pane, _)) = want {
		let host = app.insp_dock.host;
		super::inspector::sync(app, host, pane);
	}
}

/// Gives the column its room beside the stage (`None`: folds it).
fn place(app: &mut Tern, want: Option<(u64, u16)>) {
	let Dock { host, grip, .. } = app.insp_dock;
	let was_room = app.insp_dock.shown.map(|(_, w)| w);
	let room = want.map(|(_, w)| w);
	let folds = want.is_none() && was_room.is_some();
	// The keys go back to the grid only when they were in the column.
	let refocus = folds && has_focus(app);
	if let Some((previous, _)) = app.insp_dock.shown
		&& want.is_none_or(|(pane, _)| pane != previous)
		&& let Some(term) = app.session.pane(previous).and_then(|p| p.term.as_ref())
		&& let Some(view) = app
			.stage
			.surfaces_only_mut(previous)
			.and_then(|v| v.live_mut(term))
	{
		view.compact_tray(&mut app.ui, false);
	}
	app.insp_dock.shown = want;
	if room != was_room {
		super::stage::make_room(app);
		if let Some(w) = room {
			app.ui.style(host).set(P::Width, f32::from(w));
			app.ui.set_attr(grip, "aria-valuenow", u32::from(w));
		}
	}
	let on = want.is_some();
	app.ui.toggle_class(host, "on", on);
	app.ui.toggle_class(grip, "on", on);
	if folds {
		super::inspector::hide(&mut app.ui, host);
	}
	if !on && app.insp_dock.drag.take().is_some() {
		app.ui.remove_class(grip, "dragging");
		let html = app.ui.root();
		app.ui.remove_class(html, "tn-insp-drag");
	}
	if refocus {
		app.ui.blur();
		super::stage::focus_grid(app);
	}
}

/// Shows the tab bar's hide button while the setting is on and the focused
/// pane is an omp chat the column can stand beside.
fn sync_toggles(app: &mut Tern) {
	let offered = app.session.window_chrome().agent_inspector
		&& supported(app)
		&& app
			.session
			.focus_id()
			.is_some_and(|pane| super::inspector::available(app, pane));
	let bar = super::tabbar::bar(app);
	app.ui
		.memo::<Dock, _>(bar, (offered, stencil_i18n::revision()), |doc, bar| {
			let label = stencil_i18n::tr!("core.inspector_dock.hide");
			for button in doc
				.query_all_in(bar, ".tn-insp-t")
				.expect("Agent Inspector toggle selector")
			{
				doc.toggle_class(button, "offered", offered);
				ui!(patch doc, button =>
					<button title={label.as_ref()} aria-label={label.as_ref()}/>
				);
			}
		});
}

/// The width one arrow key asks for, `step` from the one `shown`. Widening
/// a column a narrow window already holds back keeps the wider one `asked`.
fn stepped(asked: u16, shown: u16, step: i16) -> u16 {
	let to = shown.saturating_add_signed(step);
	if step > 0 { to.max(asked) } else { to }
}

/// Keeps a new width (within [`INSPECTOR_WIDTH_RANGE`]) and places the
/// column at it, as far as the chat beside it lets it.
pub(in crate::view) fn set_width(app: &mut Tern, width: u16) {
	let width = width.clamp(INSPECTOR_WIDTH_RANGE.0, INSPECTOR_WIDTH_RANGE.1);
	app.change_chrome(|c| c.inspector_width = width);
	sync(app);
	app.render();
}

/// Starts dragging the column's edge.
fn grip_down(app: &mut Tern, x: f32, current: NodeId) {
	let Some((_, w)) = app.insp_dock.shown else {
		return;
	};
	let width = app.session.window_chrome().inspector_width;
	app.insp_dock.drag = Some(Grip { x0: x, w0: w, prev: width, width });
	app.ui.set_pointer_capture(current);
	app.ui.add_class(current, "dragging");
	let html = app.ui.root();
	app.ui.add_class(html, "tn-insp-drag");
}

/// Follows the pointer with the column's edge: dragging left widens it, as
/// far as the chat beside it lets it.
fn grip_move(app: &mut Tern, x: f32) {
	let Some(grip) = app.insp_dock.drag else {
		return;
	};
	// A float casts saturating: a drag past either end stops at the range.
	let width = (f32::from(grip.w0) + (grip.x0 - x)).round() as u16;
	let width = width.clamp(INSPECTOR_WIDTH_RANGE.0, INSPECTOR_WIDTH_RANGE.1);
	app.insp_dock.drag = Some(Grip { width, ..grip });
	let want = wanted(app);
	// A drag never folds the column: past what the chat allows it stops.
	if let Some((pane, _)) = want
		&& app.insp_dock.shown != want
	{
		place(app, want);
		let host = app.insp_dock.host;
		super::inspector::sync(app, host, pane);
	}
}

/// Ends the drag, keeping the width it reached (`cancel`: the width it
/// started from).
fn grip_up(app: &mut Tern, current: NodeId, cancel: bool) {
	let Some(grip) = app.insp_dock.drag.take() else {
		return;
	};
	app.ui.remove_class(current, "dragging");
	let html = app.ui.root();
	app.ui.remove_class(html, "tn-insp-drag");
	if cancel {
		sync(app);
		app.render();
	} else {
		let reached = app.insp_dock.shown.map_or(grip.w0, |(_, w)| w);
		set_width(app, grip.keeps(reached));
	}
}

#[cfg(test)]
mod tests {
	use super::{Grip, KEY_STEP, fit, stepped};
	use crate::settings::{DEFAULT_INSPECTOR_WIDTH, INSPECTOR_WIDTH_RANGE, MIN_INSPECTOR_CHAT};

	const MIN: u16 = INSPECTOR_WIDTH_RANGE.0;
	const MAX: u16 = INSPECTOR_WIDTH_RANGE.1;

	#[test]
	fn a_wide_stage_takes_the_asked_width_within_the_range() {
		assert_eq!(fit(DEFAULT_INSPECTOR_WIDTH, 1600.0, 1.0), Some(DEFAULT_INSPECTOR_WIDTH));
		assert_eq!(fit(900, 3000.0, 1.0), Some(MAX));
		assert_eq!(fit(100, 3000.0, 1.0), Some(MIN));
	}

	#[test]
	fn the_chat_keeps_its_minimum_and_the_column_narrows_first() {
		let full = f32::from(MIN_INSPECTOR_CHAT + 300);
		let w = fit(DEFAULT_INSPECTOR_WIDTH, full, 1.0).expect("room for the narrowest column");
		assert_eq!(w, 300);
		assert!(full - f32::from(w) >= f32::from(MIN_INSPECTOR_CHAT));
	}

	#[test]
	fn too_narrow_a_stage_folds_the_column() {
		let full = f32::from(MIN_INSPECTOR_CHAT + MIN) - 1.0;
		assert_eq!(fit(DEFAULT_INSPECTOR_WIDTH, full, 1.0), None);
		assert_eq!(fit(DEFAULT_INSPECTOR_WIDTH, f32::from(MIN_INSPECTOR_CHAT + MIN), 1.0), Some(MIN));
	}

	#[test]
	fn a_split_chat_needs_the_stage_wider_by_its_share() {
		// Half the stage: the chat is (full − w) / 2.
		let full = 1600.0;
		let w = fit(MAX, full, 0.5).expect("room beside a half-width chat");
		assert!((full - f32::from(w)) / 2.0 >= f32::from(MIN_INSPECTOR_CHAT));
		assert_eq!(fit(MAX, 1100.0, 0.5), None);
	}

	#[test]
	fn a_window_holding_the_column_back_keeps_the_width_asked_for() {
		// Asked for 480, shown 300: a press on the edge that moves nothing
		// and ← change neither; a drag and → take what is shown.
		let grip = Grip { x0: 900.0, w0: 300, prev: 480, width: 480 };
		assert_eq!(grip.keeps(300), 480);
		assert_eq!(grip.keeps(290), 290);
		assert_eq!(stepped(480, 300, KEY_STEP), 480);
		assert_eq!(stepped(480, 300, -KEY_STEP), 284);
		assert_eq!(stepped(300, 300, KEY_STEP), 316);
	}

	#[test]
	fn an_unmeasured_stage_or_pane_folds_the_column() {
		assert_eq!(fit(DEFAULT_INSPECTOR_WIDTH, f32::NAN, 1.0), None);
		assert_eq!(fit(DEFAULT_INSPECTOR_WIDTH, 2000.0, 0.0), None);
	}
}
