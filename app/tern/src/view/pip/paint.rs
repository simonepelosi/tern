//! The cards on the stage: mounted and wired, synced to the plan, styled, and
//! put at rest.

use stencil_i18n::tr;

use super::*;

/// Mounts the drag guides and the stash tabs' host into the stage, and the
/// document-level listeners.
pub fn mount(app: &mut Tern) {
	let stage = app.stage.root();
	app.ui
		.attach_component_sheets(stage, super::super::stage::STAGE_HOST, &[PIP]);
	app.ui
		.add_component_sheet(stencil_kit::components::browser::BROWSER_HOST, &PIP);
	let ui = &mut app.ui;
	let mut hot = NodeId::default();
	let guides = ui!(retain ui, stage =>
		<div class="tn-pip-guides" aria-hidden="true">
			<i class="tn-pip-g tl"/><i class="tn-pip-g tr"/>
			<i class="tn-pip-g bl"/><i class="tn-pip-g br"/>
			<i ref={&mut hot} class="tn-pip-g hot"/>
		</div>
	);
	app.pip.guides = guides;
	app.pip.hot = hot;
	app.pip.tabs = ui!(retain ui, stage => <div class="tn-pip-tabs"/>);
	let body = app.ui.body();
	// Every move in the window: tracked, as `body_move` toggles the classes
	// it changes itself and an idle sweep must not present the window.
	app.ui.on_event(body, EventKind::PointerMove, |doc, ev| {
		let (x, y, alt) = (ev.x, ev.y, ev.mods.alt);
		crate::view::defer_tracked(doc, move |app| body_move(app, x, y, alt));
	});
}

/// Wires pane `id`'s view (`root`): pressing, dragging, double-clicking,
/// hovering and pinching it act on it while it floats (and do nothing
/// while it is a split pane), plus its resize grips.
pub fn attach(ui: &mut Document, root: NodeId, id: u64) {
	crate::view::card::pane(ui, root, crate::view::card::PaneActions {
		beside: |app| crate::view::glimpse::keep(app, crate::view::file::Where::Beside),
		tab:    |app| crate::view::glimpse::keep(app, crate::view::file::Where::Tab),
		later:  |app| {
			crate::view::summon::escape(app);
		},
		visit:  crate::view::summon::visit,
	});
	wire(ui, root, id);
}

/// Present on the grip that owns a resize, from press through release.
struct SizingGrip;

fn is_lifted(app: &Tern, id: u64) -> bool {
	app.pip
		.drag
		.as_ref()
		.is_some_and(|d| d.pane == id && d.lifted)
}

pub(super) fn wire(ui: &mut Document, root: NodeId, id: u64) {
	crate::view::card::interactions(ui, root, id, crate::view::card::Interactions {
		press: |app, id, ev| {
			let menu = app.menus.root();
			press(app, id, ev, false);
			if app.menus.root() != menu || is_lifted(app, id) {
				app.edited();
			}
		},
		drag: |app, id, ev| {
			let lifted = is_lifted(app, id);
			drag_move(app, id, ev);
			// Lifting changes the deck and which cards fit. From then on
			// only the held transform and guides follow the pointer.
			if !lifted && is_lifted(app, id) {
				app.edited();
			}
		},
		release,
		cancel: |app, id| {
			let Some(d) = app.pip.drag.as_ref().filter(|d| d.pane == id) else {
				return;
			};
			if d.lifted {
				app.edited();
			} else {
				app.ui.remove_class(d.root, "pip-lift");
			}
			cancel(app, id);
		},
		double_click: dblclick,
		enter: |app, id| hover(app, Some(id)),
		leave: |app, id| {
			unaim(app, id);
			if app.pip.hover == Some(id) {
				hover(app, None);
			}
		},
		magnify: pinch,
	});
	for (axis, axes, label) in [
		("c", (true, true), tr!("blocks.pip.resize_picture_in_picture")),
		("x", (true, false), tr!("blocks.pip.resize_picture_in_picture_width")),
		("y", (false, true), tr!("blocks.pip.resize_picture_in_picture_height")),
	] {
		// Each grip needs its own hit target and drag handlers. A retained
		// root here would reuse one node for all three iterations.
		let grip = ui.create(stencil_ui::Tag::Div);
		ui.append(root, grip);
		ui!(patch ui, grip => <div class="tn-pip-grip" aria-label={label}/>);
		ui.add_class(grip, axis);
		ui.on_event(grip, EventKind::PointerDown, move |doc, ev| {
			if ev.button != PointerButton::Primary {
				return;
			}
			doc.set_state(ev.current, SizingGrip);
			ev.stop();
			ev.prevent();
			let mut ev = ev.clone();
			crate::view::defer_tracked(doc, move |app| grip_press(app, id, axes, &mut ev));
		});
		ui.on_event(grip, EventKind::PointerMove, move |doc, ev| {
			if doc.state::<SizingGrip>(ev.current).is_none() {
				return;
			}
			ev.stop();
			let mut ev = ev.clone();
			crate::view::defer_tracked(doc, move |app| grip_move(app, id, &mut ev));
		});
		for kind in [EventKind::PointerUp, EventKind::PointerCancel, EventKind::LostPointerCapture] {
			ui.on_event(grip, kind, move |doc, ev| {
				if kind == EventKind::PointerUp && ev.button != PointerButton::Primary {
					return;
				}
				if doc.take_state::<SizingGrip>(ev.current).is_some() {
					crate::view::defer_tracked(doc, move |app| grip_release(app, id));
				}
			});
		}
	}
}

/// Tree panes that became `PiPs` since `before` (the stage's last rects):
/// they pop out from there.
pub fn note_popped(app: &mut Tern, before: &[(u64, Rect)]) {
	let Some(tab) = app.session.tab() else {
		return;
	};
	app.pip.popped = before
		.iter()
		.filter(|(id, _)| tab.pip(*id).is_some() && !app.pip.laid.iter().any(|p| p.pane == *id))
		.copied()
		.collect();
	// A popped browser block's page keeps the size it had in the split.
	let gfx::Size { w: sw, h: sh } = app.ui.box_size(app.stage.root());
	for (id, r) in app.pip.popped.clone() {
		let page = app
			.stage
			.registered::<stencil_kit::browser::Browser>(id)
			.and_then(|web| web.page(&app.ui));
		if let Some(page) = page {
			let gfx::Size { w: pw, h: ph } = app.ui.box_size(page);
			let size = if pw > 0.0 && ph > 0.0 {
				Size::new(pw, ph)
			} else {
				Size::new(r.w * sw, r.h * sh)
			};
			app.session.set_pip_natural(id, size);
			// A tall page lands as a portrait card of the usual footprint.
			let want = app.session.pip(id).map(|p| p.size);
			if let Some(card) = aspect(app, id, Mode::Glance)
				.zip(want)
				.and_then(|(a, want)| a.by_area(want))
			{
				app.session.resize_pip(id, card, false);
			}
		}
	}
}

/// `PiPs` laid out last that are tree panes of the active tab now (docked):
/// the stage leaves their entrance to [`sync`], which reveals them from
/// where they floated.
pub fn docked(app: &Tern) -> Vec<u64> {
	let Some(tab) = app.session.tab() else {
		return Vec::new();
	};
	app.pip
		.laid
		.iter()
		.filter(|p| tab.root.contains(p.pane))
		.map(|p| p.pane)
		.collect()
}

/// Applies [`plan`]'s layout after the stage laid out its panes.
///
/// Styles and classes, then the motion from where each card showed to where it
/// rests (`motion`: the stage's own rearrangement runs this many ms, which
/// `PiPs` follow), the stash tabs and the deck chips.
pub fn sync(app: &mut Tern, motion: Option<f64>) {
	let _span = tracing::trace_span!("pip_sync").entered();
	let placed = std::mem::take(&mut app.pip.next);
	let tabs = std::mem::take(&mut app.pip.next_tabs);
	let prev = std::mem::take(&mut app.pip.laid);
	let size = app.pip.stage;
	let resized = app.pip.booted && size != app.pip.stage_seen;
	let live = app.stage.dividing() || resized || !app.pip.booted;
	let now = app.ui.now;
	app.pip.flights.retain(|f| now < f.t0 + f.ms);
	// Docked: revealed from where they floated into their split rect.
	let docked = docked_now(app, &prev);
	for p in &placed {
		let Some(root) = app.stage.pane_root(p.pane) else {
			continue;
		};
		write_style(app, root, p);
		classes(app, root, p);
		if app.pip.drag.as_ref().is_some_and(|d| d.pane == p.pane) {
			continue;
		}
		let before = prev.iter().find(|b| b.pane == p.pane);
		let caught = app.pip.landing.filter(|l| l.pane == p.pane);
		if let Some(l) = caught {
			app.pip.landing = None;
			fly(app, root, p, l.from, l.v, landing());
			continue;
		}
		match before {
			Some(b) if b.mode != p.mode && !live => morph_size(app, root, b, p),
			Some(b) if b.bx != p.bx && !live => {
				let from = visual(app, b);
				match motion {
					Some(ms) => ease(app, root, p, from, ms),
					None if b.corner != p.corner || b.owner != p.owner => {
						fly(app, root, p, from, DVec2::new(0.0, 0.0), landing());
					},
					None => fly(app, root, p, from, DVec2::new(0.0, 0.0), STACK),
				}
			},
			Some(_) => rest(app, root, p),
			None if !app.pip.booted || live => rest(app, root, p),
			None => arrive(app, root, p),
		}
	}
	for b in &prev {
		if placed.iter().any(|p| p.pane == b.pane) || app.pip.exits.iter().any(|e| e.pane == b.pane) {
			continue;
		}
		if docked.contains(&b.pane) {
			dock_reveal(app, b);
		} else if app.session.is_pip(b.pane) {
			leave(app, b, &tabs);
		}
	}
	hover(app, app.pip.hover);
	sync_tabs(app, &tabs, &prev);
	sync_chips(app, &placed);
	app.pip.laid = placed;
	app.pip.tabs_laid = tabs;
	app.pip.stage_seen = size;
	app.pip.booted = true;
	app.pip.popped.clear();
	app.pip.unstash = None;
	let dragging = app.pip.drag.as_ref().is_some_and(|d| d.lifted);
	app.ui.toggle_class(app.pip.guides, "on", dragging);
}

/// The `PiPs` of `prev` docked since (tree panes of the active tab now).
pub(super) fn docked_now(app: &Tern, prev: &[Placed]) -> Vec<u64> {
	let Some(tab) = app.session.tab() else {
		return Vec::new();
	};
	prev
		.iter()
		.filter(|p| tab.root.contains(p.pane))
		.map(|p| p.pane)
		.collect()
}

/// Writes `PiP` `p`'s box and z-order when they changed.
pub(super) fn write_style(app: &mut Tern, root: NodeId, p: &Placed) {
	let hold = app
		.pip
		.morphs
		.iter()
		.find(|m| m.pane == p.pane)
		.and_then(|m| m.hold);
	let bx = hold.unwrap_or(p.bx);
	let s = box_style(bx, &p.frame, p.corner, app.pip.stage).with(Property::ZIndex, p.z);
	let s = page_vars(app, s, bx, p);
	let styles = &mut app.pip.styles;
	let changed = match styles.iter_mut().find(|(id, ..)| *id == p.pane) {
		Some((_, key, _)) if *key == s => false,
		Some((_, key, _)) => {
			key.clone_from(&s);
			true
		},
		None => {
			styles.push((p.pane, s.clone(), None));
			true
		},
	};
	if changed {
		app.ui.set_style(root, s);
		// The inline transform went with the old declarations.
		if let Some(entry) = app.pip.styles.iter_mut().find(|(id, ..)| *id == p.pane) {
			entry.2 = None;
		}
		// A held card keeps following the pointer.
		if let Some(d) = app
			.pip
			.drag
			.as_ref()
			.filter(|d| d.pane == p.pane && d.lifted)
		{
			let t = d.transform.clone();
			app.ui.style(root).set(Property::Transform, t);
		}
	}
}

/// The room (CSS px) a browser `PiP` card at `bx` leaves its page in `mode`:
/// inside the hairline (`EDGE` on its sides and bottom), under the strip and,
/// unless glancing, the toolbar.
pub(super) fn page_room(app: &Tern, bx: gfx::Rect, mode: Mode) -> Size {
	let bar = if mode == Mode::Glance { 0.0 } else { KIT_BAR };
	let top = (STRIP + bar) * crate::view::zoom::factor(app);
	Size::new((bx.w - 2.0 * EDGE).max(1.0), (bx.h - top - EDGE).max(1.0))
}

/// The size (CSS px) expanded browser `PiP` `pane`'s page lays out at: its
/// card's room ([`page_vars`]). `None` while it is no expanded browser `PiP`;
/// automation's `state` reports it as the page's size.
pub(in crate::view) fn expanded_page(app: &Tern, pane: u64) -> Option<Size> {
	app.stage
		.registered::<stencil_kit::browser::Browser>(pane)?;
	let p = app
		.pip
		.laid
		.iter()
		.find(|p| p.pane == pane && p.mode == Mode::Expanded)?;
	let room = page_room(app, p.bx, p.mode);
	Some(room.round())
}

/// A browser `PiP`'s page variables for its card at `bx`. Glancing or
/// focused, the page keeps its layout size ([`natural`]: no reflow as the
/// card grows, shrinks or moves) and is scaled to fit inside the card's
/// room ([`page_room`]); the scale is snapped so the page spans whole device
/// px (its edges sit on pixels) and written exactly (shortest round trip).
/// Expanded, the page lays out at the room itself, as a docked block fills
/// its split. Its bottom corners round like the card's (`--pip-pr`, in the
/// page's own px). A held box (a morph) keeps them too, or the page slot
/// would collapse and relayout the page.
pub(super) fn page_vars(app: &Tern, s: InlineStyle, bx: gfx::Rect, p: &Placed) -> InlineStyle {
	let Some(natural) = natural(app, p.pane) else {
		return s;
	};
	let room = page_room(app, bx, p.mode);
	let ((nw, nh), scale) = if p.mode == Mode::Expanded {
		((room.w, room.h), 1.0)
	} else {
		let (nw, nh) = (natural.w, natural.h);
		let fit = (room.w / nw).min(room.h / nh);
		let px = nw * app.ui.scale.max(1.0);
		((natural.w, natural.h), ((fit * px + 1e-3).floor() / px).max(0.05))
	};
	let pr = (p.frame.r - EDGE).max(0.0) / scale;
	s.with_var("--pip-nw", Length::Px(nw.round()))
		.with_var("--pip-nh", Length::Px(nh.round()))
		.with_var("--pip-s", scale)
		.with_var("--pip-pr", Length::Px(pr))
		.with_var("--pip-edge", Length::Px(EDGE))
}

/// Marks card `root`'s resize grips as holes in its own native page, or
/// unmarks them.
fn cut_grips(ui: &mut Document, root: NodeId, cut: bool) {
	let grips: Vec<NodeId> = ui
		.children(root)
		.iter()
		.copied()
		.filter(|&n| ui.has_class(n, "tn-pip-grip"))
		.collect();
	for grip in grips {
		ui.set_native_hole(grip, cut);
	}
}

/// Toggles `PiP` `p`'s classes and names it for assistive technology.
pub(super) fn classes(app: &mut Tern, root: NodeId, p: &Placed) {
	let ui = &mut app.ui;
	ui.toggle_class(root, "pip", true);
	ui.toggle_class(root, "pip-glance", p.mode == Mode::Glance);
	ui.toggle_class(root, "pip-focus", p.mode != Mode::Glance);
	ui.toggle_class(root, "pip-expanded", p.mode == Mode::Expanded);
	ui.toggle_class(root, "pip-r", p.corner.right());
	ui.toggle_class(root, "pip-b", p.corner.bottom());
	ui.toggle_class(root, "pip-peek", matches!(p.deck, Deck::Peek(_)));
	ui.toggle_class(root, "pip-hidden", p.deck == Deck::Hidden);
	ui.toggle_class(root, "pip-stage", p.frame.stage);
	ui.toggle_class(root, "pip-guest", p.guest.is_some());
	let see = app.pip.see == Some(p.pane);
	let dodge = app.pip.dodge.is_some_and(|(d, _)| d == p.pane);
	ui.toggle_class(root, "pip-see", see);
	ui.toggle_class(root, "pip-dodge", dodge);
	ui.toggle_class(root, "pip-typing", app.pip.typing);
	// A PiP over a page cuts its way through it: a native page draws above
	// the document, so a terminal or file card would not show, nor a page
	// card's strip, toolbar and edge (its own page paints after the card and
	// is not cut). Faded to see through (⌥ or typing), it leaves the page
	// under it whole.
	app.ui.set_native_hole(root, !see && !dodge);
	// A focused page takes presses, so its grips must be cut out of it; a
	// glancing page lets presses through, and a cut would only show a bare
	// strip.
	cut_grips(&mut app.ui, root, p.mode != Mode::Glance);
	let name = app.session.pane(p.pane).map_or_default(|x| x.label());
	let owner = app
		.session
		.pane(p.guest.unwrap_or(p.owner))
		.map_or_default(|x| x.label());
	let place = if p.guest.is_some() { "from" } else { "over" };
	let away = if p.guest.is_some() {
		" in another tab"
	} else {
		""
	};
	let label = format!("{name}, {}, {place} {owner}{away}", p.corner.label());
	let ui = &mut app.ui;
	ui.set_attr(root, "role", "group");
	ui.set_attr(root, "aria-roledescription", tr!("blocks.pip.picture_in_picture"));
	ui.set_attr(root, "aria-label", label);
}

/// Takes pane `root` (floating no longer, or never) back to a split pane's
/// look: no `PiP` classes, no transform, no z-order.
pub fn unfloat(app: &mut Tern, root: NodeId, id: u64) {
	app.pip.styles.retain(|(pane, ..)| *pane != id);
	app.pip.leans.retain(|l| l.pane != id);
	let ui = &mut app.ui;
	for class in [
		"pip",
		"pip-glance",
		"pip-focus",
		"pip-expanded",
		"pip-r",
		"pip-b",
		"pip-peek",
		"pip-hidden",
		"pip-stage",
		"pip-see",
		"pip-dodge",
		"pip-typing",
		"pip-moving",
		"pip-lift",
		"pip-armed",
		"pip-dragging",
	] {
		ui.remove_class(root, class);
	}
	ui.remove_attr(root, "role");
	ui.remove_attr(root, "aria-roledescription");
	ui.set_native_hole(root, false);
	cut_grips(ui, root, false);
}

/// Where card `b` shows now: its box plus whatever flight moves it.
pub(super) fn visual(app: &Tern, b: &Placed) -> gfx::Rect {
	let d = offset_now(app, b.pane);
	b.bx + d.as_vec2()
}

/// Pane `pane`'s flight offset (and velocity) at `now`.
pub(super) fn flight_state(f: &Flight, now: f64) -> (DVec2, DVec2) {
	let t = ((now - f.t0) / 1000.0).max(0.0);
	if let Some(p) = f.spring {
		let (x, vx) = p.eval(f.x0.x - f.end.x, f.v0.x, t);
		let (y, vy) = p.eval(f.x0.y - f.end.y, f.v0.y, t);
		(DVec2::new(x, y) + f.end, DVec2::new(vx, vy))
	} else {
		// `--out` is close to a cubic ease-out.
		let q = (t * 1000.0 / f.ms).clamp(0.0, 1.0);
		let left = (1.0 - q).powi(3);
		(f.x0 * left, DVec2::ZERO)
	}
}

/// Pane `pane`'s current flight offset (0 at rest).
pub(super) fn offset_now(app: &Tern, pane: u64) -> DVec2 {
	app.pip
		.flights
		.iter()
		.rfind(|f| f.pane == pane)
		.map_or_default(|f| {
			let (offset, _) = flight_state(f, app.ui.now);
			offset
		})
}

/// Cancels pane `pane`'s flights and drops its lean (the motion that
/// follows owns its transform); returns where the latest flight had it
/// (offset and velocity).
pub(super) fn catch(app: &mut Tern, pane: u64) -> Option<(DVec2, DVec2)> {
	app.pip.leans.retain(|l| l.pane != pane);
	let now = app.ui.now;
	let mut caught = None;
	let flights = std::mem::take(&mut app.pip.flights);
	for f in flights {
		if f.pane == pane {
			caught = Some(flight_state(&f, now));
			app.ui.anim_cancel(f.anim);
		} else {
			app.pip.flights.push(f);
		}
	}
	caught
}

/// Shows card `p` at rest with tilt `tilt`.
pub(super) fn rest_with(app: &mut Tern, root: NodeId, p: &Placed, tilt: (f32, f32)) {
	let value = transform_of(DVec2::ZERO, tilt, peek_of(p.deck, p.corner.bottom()));
	if let Some((_, _, cached)) = app.pip.styles.iter_mut().find(|(id, ..)| *id == p.pane) {
		if cached.as_ref() == Some(&value) {
			return;
		}
		*cached = Some(value.clone());
	}
	app.ui.style(root).set(Property::Transform, value);
}

/// Shows card `p` at rest (leaning toward the pointer, when it does).
pub(super) fn rest(app: &mut Tern, root: NodeId, p: &Placed) {
	rest_with(app, root, p, leaned(app, p.pane, rest_tilt(p)));
}

/// Whether card `p` rests in its box, free to lean: a whole glance card no
/// flight, morph or exit carries.
pub(super) fn calm(app: &Tern, p: &Placed) -> bool {
	let now = app.ui.now;
	p.mode == Mode::Glance
		&& p.deck == Deck::Whole
		&& !app
			.pip
			.flights
			.iter()
			.any(|f| f.pane == p.pane && now < f.t0 + f.ms)
		&& !app.pip.morphs.iter().any(|m| m.pane == p.pane)
		&& !app.pip.exits.iter().any(|e| e.pane == p.pane)
}
