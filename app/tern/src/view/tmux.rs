//! What Tern draws over a pane running plain `tmux`
//! ([`crate::session::tmux`]).
//!
//! The native surfaces of the tmux panes whose programs speak TSP (omp),
//! each an overlay grid over the cells tmux draws that pane in, and tmux's
//! status line as a native strip.
//!
//! An overlay is a [`Grid`] of the pane's mirror ([`Mirror`]) positioned
//! over the host grid's cells at exactly the tmux pane's columns and rows
//! (no padding), shown while its program draws a live surface, the host
//! grid has the size the tmux client has (a resize on its way lines
//! nothing up) and the host is not scrolled back. Its surface views run the
//! pane machinery ([`super::surface`]): synced, fitted, ticked and hidden
//! like a pane's. Overlay grids are keyless ([`Grid::set_keyless`]): the
//! keyboard stays on the host grid, whose tmux client takes the keys; a
//! press into an overlay focuses the host pane and makes its tmux pane the
//! active one ([`Session::tmux_select`]), while the pointer and the wheel go
//! to the overlay's surfaces (their actions, scrolling).
//!
//! The status strip covers tmux's status rows (Settings › Appearance ›
//! Panes › tmux status line) in the pane headers' look: the session's name
//! and its windows, the current one lit, tmux's zoom, bell and activity
//! flags marked; a click shows that window ([`Session::tmux_window`]).
//!
//! [`Mirror`]: crate::session::tmux::Mirror
//! [`Session::tmux_select`]: crate::session::Session::tmux_select
//! [`Session::tmux_window`]: crate::session::Session::tmux_window

use std::rc::Rc;

use stencil_i18n::tr;
use stencil_math::{Rect, Size, Vec2};
use stencil_termview::{Grid, GridHandle, Options, TermSource};
use stencil_ui::{
	Document, EventKind, NodeId, Tag,
	css::{Length, Property},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	surface::{self, Ask, Cx, PaneCx, Views},
};
use crate::{daemon::wire::TmuxView, session::Pane};

const TMUX: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/tmux.css");

/// Slack added to an overlay's box (px), so the whole cells its grid fits
/// ([`Grid::fit`]) are the tmux pane's however the cell's width rounds.
const SLACK: f32 = 0.25;

/// How far the status line reaches past tmux's last status cell (px): the
/// cells' background bleeds into the device pixel after them.
const BLEED: f32 = 1.0;

/// What a pane shows over its grid for the tmux client running in it.
#[derive(Default)]
pub struct Layer {
	/// One per overlay the view lists.
	overlays: Vec<Overlay>,
	/// The native status line, mounted once it first shows.
	status:   Option<NodeId>,
}

/// One overlay: a mirror's grid over the host grid's cells.
struct Overlay {
	/// The mirror's id (the grid's key).
	id:       u64,
	/// `.tn-tmux-ov`, the positioned box the grid fills.
	root:     NodeId,
	/// The mirror's grid.
	grid:     GridHandle,
	/// The mirror's terminal while it is lent to the grid's own handlers
	/// ([`Layer::lend_terms`]).
	slot:     super::stage::TermSlot,
	/// Its surfaces' views.
	surfaces: Views,
	/// It shows.
	shown:    bool,
}

impl Layer {
	/// Overlay `id`.
	fn overlay(&self, id: u64) -> Option<&Overlay> {
		self.overlays.iter().find(|o| o.id == id)
	}

	/// Overlay `id`, mutably.
	fn overlay_mut(&mut self, id: u64) -> Option<&mut Overlay> {
		self.overlays.iter_mut().find(|o| o.id == id)
	}

	/// Overlay `id`'s grid.
	pub(super) fn grid<'a>(&self, doc: &'a Document, id: u64) -> Option<&'a Grid> {
		self.overlay(id).and_then(|o| o.grid.get(doc))
	}

	/// Overlay `id`'s grid handle.
	pub(super) fn grid_handle(&self, id: u64) -> Option<GridHandle> {
		self.overlay(id).map(|o| o.grid)
	}

	/// Overlay `id`'s surface views.
	pub(super) fn surfaces(&self, id: u64) -> Option<&Views> {
		self.overlay(id).map(|o| &o.surfaces)
	}

	/// Overlay `id`'s surface views, mutably, without borrowing `Document`.
	pub(super) fn surfaces_only_mut(&mut self, id: u64) -> Option<&mut Views> {
		self.overlay_mut(id).map(|o| &mut o.surfaces)
	}

	/// Lends host pane `host`'s mirror terminals to their overlay grids, so
	/// the grids' own handlers (the wheel, presses, selection) reach them
	/// while the document dispatches, as a pane's grid does
	/// (`Stage::lend_terms`).
	pub(super) fn lend_terms(&self, host: &mut Pane) {
		let Some(tmux) = host.tmux.as_mut() else {
			return;
		};
		for overlay in &self.overlays {
			if overlay.slot.borrow().is_none()
				&& let Some(term) = tmux.mirror_mut(overlay.id).and_then(|m| m.term.take())
			{
				*overlay.slot.borrow_mut() = Some(term);
			}
		}
	}

	/// Whether `f` holds for an overlay's slot ([`Self::lend_terms`]).
	pub(super) fn lent_any(&self, f: impl Fn(&super::stage::TermSlot) -> bool) -> bool {
		self.overlays.iter().any(|overlay| f(&overlay.slot))
	}

	/// Returns the mirror terminals [`Self::lend_terms`] lent to host pane
	/// `host`.
	pub(super) fn reclaim_terms(&self, host: &mut Pane) {
		let Some(tmux) = host.tmux.as_mut() else {
			return;
		};
		for overlay in &self.overlays {
			if let Some(term) = overlay.slot.borrow_mut().take()
				&& let Some(mirror) = tmux.mirror_mut(overlay.id)
			{
				mirror.term = Some(term);
			}
		}
	}

	/// Removes every overlay and the status line.
	fn clear(&mut self, ui: &mut Document) {
		for overlay in self.overlays.drain(..) {
			ui.remove(overlay.root);
		}
		if let Some(status) = self.status.take() {
			ui.remove(status);
		}
	}
}

/// Mounts overlay `id` of host pane `host` into the host's `body`, hidden.
fn mount_overlay(ui: &mut Document, body: NodeId, host: u64, id: u64) -> Overlay {
	let root = ui.create(Tag::Div);
	ui.add_class(root, "tn-tmux-ov");
	ui.add_class(root, "off");
	ui.append(body, root);
	ui.attach_component_sheets(root, "tn-tmux", &[TMUX, super::stage::STAGE]);
	let slot = super::stage::TermSlot::default();
	let grid = GridHandle::mount(ui, root, Rc::clone(&slot) as TermSource);
	grid.with_grid(ui, |g, _| g.set_keyless(true));
	super::chat_select::listen(ui, grid.root(), id);
	// After the grid's own handlers (bubbling): its press already went to
	// the surfaces or the mirror's cells.
	ui.on_event(root, EventKind::PointerDown, move |doc, ev| {
		ev.keep_focus();
		super::defer(doc, move |app| press(app, host, id));
	});
	Overlay { id, root, grid, slot, surfaces: Views::default(), shown: false }
}

/// A press into overlay `id` of host pane `host`: the keyboard goes to the
/// host's grid (its tmux client), and the overlay's tmux pane becomes its
/// window's active pane unless it is already.
fn press(app: &mut Tern, host: u64, id: u64) {
	let Tern { ui, session, stage, .. } = app;
	if session.focus_id() == Some(host)
		&& let Some(handle) = stage.grid_handle(host)
	{
		handle.focus(ui);
	}
	let active = session
		.pane(host)
		.and_then(|p| p.tmux.as_ref()?.overlay(id))
		.is_some_and(|o| o.active);
	if !active {
		session.tmux_select(id);
	}
}

/// Reordering windows keeps the focused button and its current press.
fn status_line(ui: &mut Document, body: NodeId, host: u64, view: &TmuxView) -> NodeId {
	let windows = view.windows.iter().map(|w| {
		let title =
			tr!("stage.tmux.window", w_index = w.index, w_name = AsRef::<str>::as_ref(&w.name));
		// Current and last already show in the strip's highlight.
		let marks: String = w
			.flags
			.chars()
			.filter(|c| !matches!(c, '*' | '-'))
			.collect();
		(w.id, w, title, marks)
	});
	ui!(retain ui, body =>
		<div class="tn-tmux-st off" class:top={view.status_top}
			role="toolbar" aria-label={tr!("stage.tmux.tmux_windows")}
			on:pointerdown={|_, ev| ev.keep_focus()}>
			<span class="tn-tmux-sess" title={tr!("stage.tmux.tmux_session")}>
				<i:terminal/><span class="tn-tmux-name">{view.session.as_str()}</span>
			</span>
			<div class="tn-tmux-wins">
				for (window, w, title, marks) in windows, key = window {
					<button class="tn-tmux-win" class:on={w.active} class:bell={w.flags.contains('!')}
						class:act={w.flags.contains(['#', '~'])} class:zoom={w.flags.contains('Z')}
						title={AsRef::<str>::as_ref(&title)} aria-label={AsRef::<str>::as_ref(&title)}
						on:click={move |doc, _| super::defer(doc, move |app| app.session.tmux_window(host, window))}>
						<span class="tn-tmux-lbl">{format!("{}:{}", w.index, w.name)}</span>
						<span class="tn-tmux-fl" class:none={marks.is_empty()}>{marks}</span>
					</button>
				}
			</div>
		</div>
	)
}

/// Positions a native layer over its cells, relative to the pane body.
fn place(ui: &mut Document, node: NodeId, at: Rect) {
	ui.style(node)
		.set(Property::Left, Length::Px(at.x))
		.set(Property::Top, Length::Px(at.y))
		.set(Property::Width, Length::Px(at.w))
		.set(Property::Height, Length::Px(at.h));
}

/// The writes of host pane `pane`'s frame, its view mounted in `body`:
/// mounts the overlays its tmux client's view lists (and drops the rest),
/// gives them the host's grid `options` without padding and its `font`,
/// syncs their surfaces' views (`focused`: the host is its tab's focus;
/// an overlay's composer unfolds while it is also its tmux window's active
/// pane) and fills the status line. Where they go is [`fit`]'s.
#[expect(clippy::too_many_arguments, reason = "a pane's parts, borrowed apart")]
pub(super) fn sync(
	ui: &mut Document,
	layer: &mut Layer,
	body: NodeId,
	pane: &mut Pane,
	options: Options,
	font: u16,
	focused: bool,
	status_on: bool,
	cx: &Cx,
) {
	let host = pane.id;
	if pane.tmux.is_none() {
		layer.clear(ui);
		return;
	}
	let caption = pane.label();
	let tmux = pane.tmux.as_mut().expect("tmux client");
	layer.overlays.retain(|o| {
		let keep = tmux.overlay(o.id).is_some();
		if !keep {
			ui.remove(o.root);
		}
		keep
	});
	for id in tmux.view.overlays.iter().map(|o| o.pane) {
		if layer.overlay(id).is_none() {
			layer.overlays.push(mount_overlay(ui, body, host, id));
		}
	}
	let options = Options { padding: Vec2::ZERO, ..options };
	for overlay in &mut layer.overlays {
		let active = tmux.overlay(overlay.id).is_some_and(|o| o.active);
		let Some(term) = tmux.mirror_mut(overlay.id).and_then(|m| m.term.as_mut()) else {
			overlay.grid.with_grid(ui, |grid, ui| {
				grid.set_options(ui, options);
				grid.set_font(ui, font);
			});
			overlay.surfaces.enter(cx);
			continue;
		};
		let me = PaneCx {
			id:       overlay.id,
			dir:      pane.dir.path.clone(),
			focused:  focused && active,
			caption:  tern_surface::Caption { title: &caption, ..Default::default() },
			place:    None,
			run_code: false,
			attach:   false,
			profile:  "",
			pull:     None,
			git:      None,
			checkout: false,
		};
		overlay.grid.with_grid(ui, |grid, ui| {
			grid.set_options(ui, options);
			grid.set_font(ui, font);
			surface::sync(ui, grid, &mut overlay.surfaces, term, &me, cx);
		});
		overlay.surfaces.enter(cx);
	}
	let view = &tmux.view;
	if !status_on || view.status_rows == 0 {
		if let Some(status) = layer.status {
			ui.set_attr(status, "hidden", true);
			ui.add_class(status, "off");
		}
		return;
	}
	let status = status_line(ui, body, host, view);
	if layer.status.is_none() {
		ui.attach_component_sheets(status, "tn-tmux", &[TMUX]);
		layer.status = Some(status);
	}
	ui.remove_attr(status, "hidden");
}

/// The fits of host pane `pane`'s frame once it is laid out, after its own
/// grid (`host`, in `body`) fitted: places each overlay over the host
/// grid's cells of its tmux pane and fits it there while it shows (its
/// program draws a live surface, the host grid has the tmux client's size
/// and shows the live screen), hiding the rest (a program whose overlay
/// was shown hears it went out of sight); places the status line over
/// tmux's status rows while it shows. Asks for the window go to `asks`.
#[expect(clippy::too_many_arguments, reason = "a pane's parts, borrowed apart")]
pub(super) fn fit(
	ui: &mut Document,
	layer: &mut Layer,
	body: NodeId,
	host: &Grid,
	pane: &mut Pane,
	focused: bool,
	cx: &Cx,
	asks: &mut Vec<Ask>,
) {
	// Only a pane hosting tmux has anything to place, or a caption to name.
	if pane.tmux.is_none() {
		return;
	}
	let caption = pane.label();
	let Pane { term: host_term, tmux, .. } = pane;
	let Some(tmux) = tmux.as_mut() else {
		return;
	};
	let view = &tmux.view;
	let lined = host_term.as_ref().is_some_and(|t| {
		let s = t.screen();
		(s.cols(), s.rows()) == (view.cols, view.rows) && s.display_offset() == 0
	}) && !ui.has_class(host.root(), "scrolled");
	let cell_h = host.cell().map(|c| c.size().h).filter(|_| lined);
	let origin = ui.rect(body).raw();
	// The status line first: overlays never sit on its rows.
	if let Some(status) = layer.status
		&& ui.attr(status, "hidden").is_none()
	{
		let rows = view.status_rows;
		let row = if view.status_top {
			0
		} else {
			view.rows.saturating_sub(rows)
		};
		let rect = cell_h
			.filter(|_| rows > 0)
			.and_then(|h| Some((h, host.cell_rect(ui, row, 0, view.cols)?)));
		ui.toggle_class(status, "off", rect.is_none());
		if let Some((h, r)) = rect {
			let at = Rect::from_origin_size(
				r.origin() - origin.origin(),
				Size::new(r.w + BLEED, f32::from(rows) * h),
			);
			place(ui, status, at);
		}
	}
	for overlay in &mut layer.overlays {
		let spot = view.overlays.iter().find(|o| o.pane == overlay.id).copied();
		let term = tmux
			.mirrors
			.iter_mut()
			.find(|m| m.id == overlay.id)
			.and_then(|m| m.term.as_mut());
		let shows = cell_h
			.zip(spot)
			.zip(term)
			.filter(|(_, term)| term.screen().surfaces().live().is_some());
		let Some(((h, spot), term)) = shows else {
			if overlay.shown {
				overlay.shown = false;
				ui.add_class(overlay.root, "off");
				let hidden = tmux
					.mirrors
					.iter_mut()
					.find(|m| m.id == overlay.id)
					.and_then(|m| m.term.as_mut());
				if let Some(term) = hidden {
					surface::hide(ui, &mut overlay.surfaces, term, ui.now);
				}
			}
			continue;
		};
		let Some(r) = host.cell_rect(ui, spot.row, spot.col, spot.cols) else {
			continue;
		};
		let at = Rect::from_origin_size(
			r.origin() - origin.origin(),
			Size::new(r.w + SLACK, f32::from(spot.rows) * h + SLACK),
		);
		place(ui, overlay.root, at);
		if !overlay.shown {
			overlay.shown = true;
			ui.remove_class(overlay.root, "off");
		}
		let me = PaneCx {
			id:       overlay.id,
			dir:      pane.dir.path.clone(),
			focused:  focused && spot.active,
			caption:  tern_surface::Caption { title: &caption, ..Default::default() },
			place:    None,
			run_code: false,
			attach:   false,
			profile:  "",
			pull:     None,
			git:      None,
			checkout: false,
		};
		overlay.grid.with_grid(ui, |grid, ui| {
			surface::fit(ui, grid, &mut overlay.surfaces, term, &me, cx, asks);
		});
	}
}

/// A frame's writes for host pane `pane`'s shown overlays: steps their
/// grids (`window`: the window has key focus) and diffs their surfaces'
/// views; returns whether frames are needed.
pub(super) fn tick(
	ui: &mut Document,
	layer: &mut Layer,
	pane: &mut Pane,
	focused: bool,
	window: bool,
	cx: &Cx,
) -> bool {
	// A pane without tmux, or with no overlay showing, steps nothing: its
	// caption is not built.
	if pane.tmux.is_none() || !layer.overlays.iter().any(|o| o.shown) {
		return false;
	}
	let caption = pane.label();
	let Some(tmux) = pane.tmux.as_mut() else {
		return false;
	};
	let mut frames = false;
	for overlay in layer.overlays.iter_mut().filter(|o| o.shown) {
		let active = tmux.overlay(overlay.id).is_some_and(|o| o.active);
		let Some(term) = tmux.mirror_mut(overlay.id).and_then(|m| m.term.as_mut()) else {
			continue;
		};
		let me = PaneCx {
			id:       overlay.id,
			dir:      pane.dir.path.clone(),
			focused:  focused && active,
			caption:  tern_surface::Caption { title: &caption, ..Default::default() },
			place:    None,
			run_code: false,
			attach:   false,
			profile:  "",
			pull:     None,
			git:      None,
			checkout: false,
		};
		frames |= overlay
			.grid
			.with_grid(ui, |grid, ui| {
				let mut f = grid.tick(ui, Some(&mut *term), window);
				f |= surface::tick(ui, grid, &mut overlay.surfaces, term, &me, cx);
				f
			})
			.unwrap_or(false);
	}
	frames
}

impl Layer {
	/// Whether an overlay's views hold input their program does not have
	/// ([`surface::Views::holds_input`]).
	pub(super) fn holds_input(&self) -> bool {
		self.overlays.iter().any(|o| o.surfaces.holds_input())
	}
}

/// Host pane `pane` went out of sight: the programs of its shown overlays
/// hear it once ([`surface::hide`]). Without its tmux client (its host is
/// lost) the overlays go, as in [`sync`].
pub(super) fn hide(ui: &mut Document, layer: &mut Layer, pane: &mut Pane) {
	let Some(tmux) = pane.tmux.as_mut() else {
		layer.clear(ui);
		return;
	};
	for overlay in &mut layer.overlays {
		overlay.surfaces.leave();
		if overlay.shown
			&& let Some(term) = tmux.mirror_mut(overlay.id).and_then(|m| m.term.as_mut())
		{
			surface::hide(ui, &mut overlay.surfaces, term, ui.now);
		}
	}
}
