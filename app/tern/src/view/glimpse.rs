//! The glimpse on screen (`session::glimpse`).
//!
//! It is a block centered over the
//! stage ([`RECT`]) for a look, the blocks under it dimmed
//! (`.tn-gl-scrim`, glimpse.css), its header the handle that drags it to
//! stay somewhere ([`super::panedrag`]: a pane's edge splits it there, its
//! center opens it over that pane, a corner floats it, a tab or the New
//! tab button takes it in).
//!
//! A press outside it closes it (light dismiss), except on the surface it
//! opened from ([`set_invoker`]: the Files pane, whose clicks show another
//! file in it instead) and except while it holds unsaved text, which only
//! its × or Esc close, asking first. Esc closes it from inside it and from
//! the Files pane ([`escape`]). Its header's buttons keep it beside its
//! owner or in a new tab, and its picture-in-picture button floats it
//! ([`keep`]).
//!
//! A glimpse opened by a click on a Files pane row whose hover card showed
//! grows out of the card's box ([`grow_from`], [`GROW_MS`]).
//!
//! Dragged by its header it turns see-through (`.lifted`, glimpse.css) and
//! leans after the pointer on a rubber band ([`PULL_GAIN`] of the travel at
//! first, never past [`PULL_MAX`]), easing back when the drag ends without
//! keeping it ([`release_pull`]).

use stencil_kit::motion::{Keyframe, OUT, timing};
use stencil_ui::{
	Document, EventKind, NodeId,
	anim::Fill,
	css::{Property as P, TimingFunction, Transform},
	gfx, ui,
};

use super::{Tern, file::Where, guard, panedrag::Dragged};
use crate::layout::Rect;

/// Where a glimpse sits, in fractions of the stage.
pub const RECT: Rect = Rect { x: 0.06, y: 0.045, w: 0.88, h: 0.91 };
/// How long a glimpse takes to grow out of a hover card (ms).
pub const GROW_MS: f64 = 200.0;
/// How long a glimpse takes to arrive (ms, glimpse.css `tnGlIn`).
const ARRIVE_MS: f64 = 220.0;
/// The share of the pointer's travel a dragged glimpse follows at first.
const PULL_GAIN: f32 = 0.18;
/// The farthest (px at the default font size) a dragged glimpse leans.
const PULL_MAX: f32 = 48.0;

/// The glimpse's stylesheet, registered on the stage (`.tn-stage`) its
/// scrim and panes live in (and on any other host a glimpse pane lives on,
/// such as the draft's); its foot's Esc keycap is kit's host (`kbd`).
pub(in crate::view) const GLIMPSE: stencil_ui::Sheet =
	stencil_ui::sheet!("../../styles/glimpse.css");

/// The glimpse's view state.
#[derive(Default)]
pub struct Glimpses {
	/// `.tn-gl-scrim`.
	scrim:   NodeId,
	/// The glimpse light dismiss closes: its block, view root and invoker.
	armed:   Option<(u64, NodeId, Option<NodeId>, stencil_kit::AttachedPopover)>,
	/// The glimpse last shown and when it opened.
	opened:  Option<(u64, f64)>,
	/// Where the next glimpse opens from ([`set_invoker`]).
	invoker: Option<NodeId>,
	/// The viewport box the next glimpse grows out of ([`grow_from`]).
	grow:    Option<gfx::Rect>,
	/// A dragged glimpse's lean ([`pull`]).
	pull:    Option<Pull>,
}

/// A dragged glimpse leaning after the pointer ([`pull`]).
#[derive(Clone, Copy)]
struct Pull {
	/// The glimpse's view root.
	root: NodeId,
	/// Where the drag first passed.
	from: stencil_math::Vec2,
	/// How far it leans (px).
	lean: stencil_math::Vec2,
}

impl Pull {
	/// Writes the lean as the root's inline translate.
	fn show(self, ui: &mut Document) {
		let stencil_math::Vec2 { x: dx, y: dy } = self.lean;
		ui.style(self.root)
			.set(P::Transform, Transform::translate(dx, dy));
	}
}

/// Mounts the scrim into the stage.
pub fn mount(app: &mut Tern) {
	let stage = app.stage.root();
	app.ui
		.attach_component_sheets(stage, super::stage::STAGE_HOST, &[GLIMPSE]);
	app.ui.add_component_sheet("kbd", &GLIMPSE);
	let ui = &mut app.ui;
	app.glimpse.scrim = ui!(retain ui, stage =>
		<div class="tn-gl-scrim" aria-hidden="true" on:pointerdown={|doc, ev| {
			if doc.has_class(ev.current, "terminal") {
				ev.prevent();
				ev.stop();
				super::defer(doc, |app| {
					if app.session.hide_terminal_glimpse() {
						app.render();
					}
				});
			}
		}}/>
	);
	// Capture: the panes under the drag stop its `DragOver` for themselves.
	let body = ui.body();
	ui.on_capture_event(body, EventKind::DragOver, |doc, ev| {
		let at = stencil_math::Vec2::new(ev.x, ev.y);
		super::defer(doc, move |app| pull(app, at));
	});
}

/// A drag passing over the window: a dragged glimpse leans after it.
fn pull(app: &mut Tern, at: stencil_math::Vec2) {
	let Some(g) = app.session.glimpse() else {
		return;
	};
	if app.pane_drag.dragging() != Some(Dragged::Pane(g.pane)) {
		return;
	}
	let Some(root) = app.stage.pane_root(g.pane) else {
		return;
	};
	let (root, from) = app.glimpse.pull.map_or((root, at), |p| (p.root, p.from));
	let max = PULL_MAX * super::zoom::factor(app);
	// Near-linear for small moves, saturating at `max`.
	let band = |d: f32| d.signum() * max * (1.0 - 1.0 / (1.0 + d.abs() * PULL_GAIN / max));
	let pull = Pull { root, from, lean: (at - from).map(band) };
	app.glimpse.pull = Some(pull);
	pull.show(&mut app.ui);
}

/// The drag ended (dropped, cancelled or gone): the glimpse it leaned
/// eases back ([`pull`]), or the block kept elsewhere stands where it went.
pub fn release_pull(app: &mut Tern) {
	if let Some(p) = app.glimpse.pull.take() {
		app.ui.style(p.root).clear(P::Transform);
	}
}

/// The dim under the glimpse and the summoned panes (`.tn-gl-scrim`).
pub const fn scrim(app: &Tern) -> NodeId {
	app.glimpse.scrim
}

/// The next glimpse opens from `node`, whose presses leave it open: the
/// Files pane, where a click on another file shows that one in it.
pub const fn set_invoker(app: &mut Tern, node: NodeId) {
	app.glimpse.invoker = Some(node);
}

/// The glimpse the next sync shows grows out of viewport box `from` (the
/// hover card a click on its row promoted); a sync showing none forgets
/// it.
pub const fn grow_from(app: &mut Tern, from: gfx::Rect) {
	app.glimpse.grow = Some(from);
}

/// Brings the scrim and light dismiss to the session's glimpse (at the end
/// of `stage::sync`).
pub fn sync(app: &mut Tern) {
	let shown = app
		.session
		.glimpse()
		.and_then(|g| Some((g.pane, app.stage.pane_root(g.pane)?)));
	// Writing the root's box, the stage dropped the lean: put back, or the
	// glimpse would ease home and lean out again on the next move.
	if let Some(p) = app.glimpse.pull
		&& shown.is_some_and(|(_, root)| root == p.root)
	{
		p.show(&mut app.ui);
	}
	// Summoned panes stand on the same dim (`super::summon`).
	let scrim = app.glimpse.scrim;
	let summoned = !app.session.summoned().is_empty();
	let terminal = shown.is_some_and(|(id, _)| app.session.is_terminal_glimpse(id));
	app.ui
		.toggle_class(scrim, "terminal", terminal && !summoned);
	app.ui
		.toggle_class(scrim, "on", shown.is_some() || summoned);
	// A terminal's backdrop takes the dismiss press instead of passing
	// it through to a different block, which would take the keys.
	let pending = app.glimpse.invoker.take();
	let pending = if terminal { Some(scrim) } else { pending };
	let armed = app.glimpse.armed;
	let now = app.ui.now;
	match (shown, app.glimpse.opened) {
		// Another view in the same card (an HTML file's page and its source):
		// it stands where the one before did, not arriving again.
		(Some((id, root)), Some((was, at))) if was == id => {
			if now - at > ARRIVE_MS && armed.is_some_and(|a| a.1 != root) {
				app.ui.add_class(root, "swapped");
			}
		},
		(shown, _) => app.glimpse.opened = shown.map(|(id, _)| (id, now)),
	}
	if let (Some((id, root)), Some(from)) = (shown, app.glimpse.grow.take())
		&& armed.is_none_or(|a| a.0 != id)
	{
		app.ui.after_layout(root, move |doc| {
			if doc.has_class(root, "glimpse") {
				grow(doc, root, from);
			}
		});
	}
	if let (Some((id, root)), Some((was, at, invoker, _))) = (shown, armed)
		&& (was, at) == (id, root)
		&& pending.is_none_or(|p| invoker == Some(p))
	{
		return;
	}
	// A glimpse kept somewhere (or gone) stops closing on presses outside.
	if let Some((_, _, _, handle)) = app.glimpse.armed.take() {
		handle.close(&mut app.ui);
	}
	let Some((id, root)) = shown else {
		return;
	};
	let invoker = pending.or_else(|| armed.filter(|a| a.0 == id).and_then(|a| a.2));
	let handle = super::card::dismissible(
		&mut app.ui,
		root,
		invoker,
		move |app| dismiss(app, id),
		|app| {
			escape(app);
		},
	);
	app.glimpse.armed = Some((id, root, invoker, handle));
}

/// Plays glimpse view `root` growing out of viewport box `from` into its
/// own box ([`GROW_MS`] on `--out`).
fn grow(doc: &mut Document, root: NodeId, from: gfx::Rect) {
	let to = doc.rect(root).raw();
	if to.w < 1.0 || to.h < 1.0 {
		return;
	}
	// Around the box's center (the default origin), in its own px.
	let zoom = doc.zoom_of(root);
	let d = from.center() - to.center();
	let dx = zoom.local_f64(f64::from(d.x));
	let dy = zoom.local_f64(f64::from(d.y));
	let (sx, sy) = (f64::from(from.w / to.w), f64::from(from.h / to.h));
	let keys = vec![
		Keyframe::new()
			.set(P::Transform, [
				Transform::translate(dx, dy),
				Transform::scale3d(sx as f32, sy as f32, 1.0),
			])
			.set(P::Opacity, 0.6_f32)
			.ease(OUT),
		Keyframe::new()
			.at(1.0)
			.set(P::Transform, [Transform::translate(0.0, 0.0), Transform::scale(1.0)])
			.set(P::Opacity, 1.0_f32),
	];
	doc.animate(root, keys, timing(GROW_MS, TimingFunction::Linear, Fill::Backwards));
}

/// A press outside glimpse `id`: hides the tab's terminal or closes another
/// block unless it holds unsaved text (armed again on the next sync).
fn dismiss(app: &mut Tern, id: u64) {
	let Some((_, _, invoker, handle)) = app.glimpse.armed.take_if(|a| a.0 == id) else {
		return;
	};
	handle.close(&mut app.ui);
	if app.session.glimpse().is_none_or(|g| g.pane != id) {
		return;
	}
	if !app.session.hide_terminal_glimpse() {
		app.glimpse.invoker = invoker;
		if !super::file::loses_text(app, id) {
			guard::close(app, guard::Target::Pane(id));
		}
	}
	app.render();
}

/// Glimpse Back: hides the tab's terminal or closes another Glimpse as its
/// × does (asking first when that would). False when none shows.
pub fn escape(app: &mut Tern) -> bool {
	let Some(g) = app.session.glimpse() else {
		return false;
	};
	if !app.session.hide_terminal_glimpse() {
		guard::close(app, guard::Target::Pane(g.pane));
	}
	app.render();
	true
}

/// Shows or hides the tab's terminal, handing it the keyboard on show.
pub(super) fn toggle_terminal(app: &mut Tern) {
	super::palette::close(app);
	app.session.toggle_terminal_glimpse();
	app.render();
	// Unlike passive stage sync, invoking the command takes focus even
	// from a field in another surface, such as Files.
	if let Some(g) = app.session.glimpse()
		&& app.session.is_terminal_glimpse(g.pane)
		&& let Some(grid) = app.stage.grid_handle(g.pane)
	{
		grid.focus(&mut app.ui);
	}
}

/// Whether the keys are in a canvas shown as the glimpse: a canvas reads
/// no keys, so its grid hands Esc on to close it ([`escape`]).
pub fn canvas_focused(app: &Tern) -> bool {
	let s = &app.session;
	s.glimpse().is_some_and(|g| {
		s.focus_id() == Some(g.pane)
			&& s
				.pane(g.pane)
				.and_then(|p| p.plugin.as_ref())
				.is_some_and(|p| p.kind == tern_plugins::catalog::CANVAS)
	})
}

/// Keeps the glimpse where `how` says ([`Session::keep_glimpse`]): its
/// header's Keep beside and New tab, and the picture-in-picture button.
///
/// [`Session::keep_glimpse`]: crate::session::Session::keep_glimpse
pub fn keep(app: &mut Tern, how: Where) {
	if app.session.keep_glimpse(how).is_some() {
		app.render();
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{DragOps, InputEvent, Modifiers, input::DragKinds};

	use super::*;
	use crate::view::{
		file::{self, FileRef, Open},
		panedrag,
	};

	/// A render while the glimpse is dragged (any change in the session:
	/// output, a title) leaves it leaning after the pointer, not easing home
	/// to lean out again on the next move.
	#[test]
	fn a_dragged_glimpse_keeps_its_lean_through_a_render() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("notes.txt");
		std::fs::write(&path, "text\n").expect("write");
		let settings =
			crate::settings::Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let session = crate::session::Session::new(settings, dir.path().to_path_buf(), true);
		let mut app = Tern::new(session);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let file = FileRef::local(dunce::canonicalize(&path).expect("the file"));
		let pane = file::open(&mut app, Open::new(file, Where::Glimpse)).expect("a glimpse");
		app.render();
		app.ui.update(1000.0);
		let root = app.stage.pane_root(pane).expect("the glimpse's view");
		let transform = |app: &Tern| app.ui.node(root).style().computed.get(P::Transform).clone();
		let still = transform(&app);

		panedrag::begin(&mut app, Dragged::Pane(pane));
		let (y, mods, allowed) = (400.0, Modifiers::default(), DragOps::MOVE);
		let kinds = DragKinds { text: true, ..DragKinds::default() };
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		input(&mut app, InputEvent::DragEnter { x: 700.0, y, kinds, allowed, mods });
		for x in [700.0, 640.0] {
			input(&mut app, InputEvent::DragOver { x, y, allowed, mods });
		}
		app.ui.update(2000.0);
		let leaning = transform(&app);
		assert_ne!(leaning, still, "it leans after the pointer");

		app.render();
		app.ui.update(2050.0);
		app.ui.update(3000.0);
		assert_eq!(transform(&app), leaning, "it holds the lean");
	}
}
