//! Positions menus and the palette family in [`Layout::Dock`]. The renderer
//! joins their ink to the dock's capsule through `-stencil-bridge` in
//! `dock.css`.

use stencil_math::Vec2;
use stencil_ui::{Document, NodeId, css::Length, gfx::Rect};

use super::{Tern, palette, picker, tabbar, theme_picker};
use crate::settings::Layout;

/// The narrowest the palette's card stands (px at the default font size).
const SHEET_MIN: f32 = 600.0;

/// How wide the palette's and the pickers' cards stand on `dock` (window
/// px; `zoom`: the frame's): as wide as the dock, their sides running
/// straight into its ends, unless that leaves a list too little room. Then
/// [`SHEET_MIN`], which a dock that narrow ends at least its own height
/// inside of on either side: room for the card's corner and a fillet.
fn sheet_width(dock: Rect, zoom: f32) -> f32 {
	let min = SHEET_MIN * zoom;
	if dock.w + 2.0 * dock.h >= min {
		dock.w
	} else {
		min
	}
}

/// `--dock-anchor` of a sheet `width` wide whose left edge is at `left`:
/// where along its foot `x` lies (the control that opened it, window px),
/// where the shared panel attaches to the capsule (`dock.css`).
pub fn anchor(x: f32, left: f32, width: f32) -> Length {
	Length::Percent(((x - left) / width.max(1.0)).clamp(0.0, 1.0) * 100.0)
}

/// Seats popover `root` on the dock when a dock control (`invoker`) or a
/// press on the dock (`x`, `y`) opened it; returns whether it seated.
///
/// The popover stands on the dock's top edge (`.docked`), its left edge at
/// the control's or the press's, kept over the dock's flat top or on one of
/// its ends (never part-way round the capsule's corner), with `--dock-anchor`
/// aimed at the invoker's center. A tab still sliding over
/// ([`tabbar::shift`]) counts as where it comes to rest, so the popover
/// doesn't follow it there. The island presents the box above the control on
/// a short neck; one taller than the available room stays where it opened.
pub fn seat(app: &mut Tern, root: NodeId, invoker: Option<NodeId>, x: f32, y: f32) -> bool {
	use stencil_ui::top_layer::{Anchor, AnchorPlacement, AnchorSizing};
	if super::shell::layout(app) != Some(Layout::Dock) {
		return false;
	}
	let edge = tabbar::strip(app);
	let dock = app.ui.rect_now(edge).raw();
	let from = invoker.map_or_else(
		|| x >= dock.x && x < dock.right() && y >= dock.y && y < dock.bottom(),
		|n| app.ui.closest(n, "#tabbar").is_some(),
	);
	if !from {
		return false;
	}
	if invoker.is_none() {
		let zoom = app.ui.node(root).style().computed.zoom();
		app.ui
			.style(root)
			.var("--dock-control-width", Length::Px(dock.h * 0.7 / zoom));
	}
	let sliding = invoker
		.map(|n| (n, tabbar::shift(app, n)))
		.filter(|&(_, by)| by != Vec2::ZERO);
	let (anchor, control) = match sliding {
		Some((tab, by)) => (Anchor::Rect(app.ui.rect_now(tab).translate(-by)), None),
		None => (Anchor::Point([x, y].into()), invoker),
	};
	app.ui.observe_layer_anchor(root, seated);
	app.ui.set_layer_anchor_sizing(
		root,
		Some(AnchorPlacement {
			anchor,
			prefer: stencil_ui::placement::Side::Below,
			gap: 0.0,
			margin: 8.0,
		}),
		AnchorSizing::Joined { edge, control, ceiling: None, stretch: false, min_room: 0.0 },
	);
	true
}

/// Layout publishes the join's material and transform origin, not new box
/// constraints.
fn seated(doc: &mut Document, root: NodeId, at: stencil_ui::top_layer::AnchorGeometry) {
	doc.toggle_class(root, "docked", at.joined);
	if doc.has_class(root, "tn-hp")
		&& let Some(back) = doc.parent(root)
	{
		doc.toggle_class(back, "seated", at.joined);
	}
	if !at.joined {
		return;
	}
	doc.style(root)
		.var("--dock-anchor", anchor(at.reference.center().x, at.bounds.x, at.bounds.w));
	if at.reference.w > 0.0 {
		doc.style(root)
			.var("--dock-control-width", Length::Px(at.reference.w / at.zoom));
	}
}

/// Moves the palette, picker and theme picker query rows (`.ck-top`) out of
/// `.cmdk` into their layer while docked, and back otherwise.
///
/// Outside `.cmdk` the row stays in the dock's command field while the
/// shared panel moves from one control to the next.
pub fn sync_queries(app: &mut Tern) {
	let docked = super::shell::layout(app) == Some(Layout::Dock);
	let dock_keys = docked.then(|| tabbar::strip(app));
	let items = [
		palette::query_parts(app).map(|(l, c, t)| (l, c, t, docked)),
		Some({
			let (l, c, t) = picker::query_parts(app);
			(l, c, t, docked && !app.ui.has_class(l, "anchored"))
		}),
		Some({
			let (l, c, t) = theme_picker::query_parts(app);
			(l, c, t, docked)
		}),
	];
	let ui = &mut app.ui;
	for (layer, card, top, detach) in items.into_iter().flatten() {
		if !ui.contains(layer) || !ui.contains(card) || !ui.contains(top) {
			continue;
		}
		ui.set_layer_accessory(layer, dock_keys);
		if detach {
			if ui.parent(top) != Some(layer) {
				ui.append(layer, top);
			}
		} else if ui.parent(top) != Some(card) {
			let first = ui.children(card).first().copied();
			ui.insert_before(card, top, first);
		}
	}
}

/// After layout, updates the palette card geometry and the capsule's chrome.
pub fn fit(app: &mut Tern) {
	sync_queries(app);
	let strip = tabbar::strip(app);
	let bar = tabbar::bar(app);
	let dock = app.ui.rect_now(strip).raw();
	let active = super::shell::layout(app) == Some(Layout::Dock) && !dock.is_empty();
	let query = active
		&& (palette::is_open(app)
			|| theme_picker::is_open(app)
			|| (picker::is_open(app) && !app.ui.has_class(picker::root(app), "anchored")));
	let joined = active && stencil_effects::bridge::is_joined(&app.ui, strip);
	app.ui.toggle_class(bar, "tn-joined", joined);
	app.ui.toggle_class(bar, "tn-query", query);
	if !active {
		return;
	}
	let field = app.ui.rect_now(tabbar::command_field(app)).raw();
	let width = sheet_width(dock, super::zoom::factor(app));
	let layers = [
		palette::query_parts(app).map(|p| p.0),
		Some(picker::query_parts(app).0),
		Some(theme_picker::query_parts(app).0),
	];
	// Each layer owns its geometry. A picker mounted at a stationary dock
	// must receive the current measurements even if its siblings have them.
	struct QueryGeometry;
	let left = dock.x + (dock.w - width) * 0.5;
	for layer in layers.into_iter().flatten() {
		app.ui
			.memo::<QueryGeometry, _>(layer, (field, left, width), |doc, layer| {
				doc.style(layer)
					.var("--dock-cmd-x", Length::Px(field.x))
					.var("--dock-cmd-y", Length::Px(field.y))
					.var("--dock-cmd-w", Length::Px(field.w))
					.var("--dock-cmd-h", Length::Px(field.h))
					.var("--dock-sheet-w", Length::Px(width))
					// The card stands centered on the dock and rises out of the field.
					.var("--dock-anchor", anchor(field.x + field.w * 0.5, left, width));
			});
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A card is as wide as the dock, or the least a list wants with the
	/// dock's ends its own height inside it: never a card a few px wider
	/// than the dock, whose corners would have no room for a fillet.
	#[test]
	fn a_card_is_the_docks_width_or_shoulders_wider() {
		let on = |w: f32| sheet_width(Rect::new(0.0, 0.0, w, 44.0), 1.0);
		assert_eq!(on(700.0), 700.0);
		assert_eq!(on(512.0), 512.0, "88px short of the least: the dock's width");
		assert_eq!(on(511.0), 600.0, "44px shoulders and more");
		assert_eq!(sheet_width(Rect::new(0.0, 0.0, 400.0, 66.0), 1.5), 900.0, "at the zoom");
	}

	/// Press the visible controls, not their handlers. Cycle both ways without
	/// waiting for exits, including reopening the same account card while its
	/// old nodes still exist.
	#[test]
	#[cfg(native)]
	fn dock_switches_live_panel_on_the_first_click() {
		use stencil_ui::{InputEvent, Key, Modifiers, Pointer, PointerButton};

		use super::super::{account, hosts, inbox, prefs};
		use crate::{session::Session, settings::Settings};

		let settings = Settings { layout: Layout::Dock, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		account::Script::SignedIn { name: None, picture: None }
			.run(&mut app)
			.expect("sign in");
		app.ui.update(1000.0);
		fit(&mut app);
		let peers = app.ui.query_all("#tabbar .tn-peers").unwrap()[0];
		let commands = tabbar::command_field(&app);
		let bell = inbox::badge_button(&app).expect("bell mounted");

		let click = |app: &mut Tern, x, y| {
			let (button, pointer, mods) =
				(PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
			app.ui
				.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
			app.ui
				.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
			app.drain_deferred();
			fit(app);
		};
		let press = |app: &mut Tern, node| {
			let p = app.ui.rect(node).raw().center();
			click(app, p.x, p.y);
		};
		for tool in [peers, commands, bell, commands, peers, bell, peers] {
			press(&mut app, tool);
			assert_eq!(hosts::popover_open(&app), tool == peers);
			assert_eq!(palette::is_open(&app), tool == commands);
			assert_eq!(inbox::is_open(&app), tool == bell);
			let focus = app.ui.focused().expect("the new panel owns the keys");
			let owner = if tool == peers {
				".tn-hp-back:not([inert]) .tn-hp-act"
			} else if tool == commands {
				"#pal input"
			} else {
				".tn-ib-list"
			};
			assert!(
				app.ui.matches(focus, owner),
				"focus expected in {owner}, got {focus:?} ({:?})",
				app.ui.attr(focus, "class")
			);
		}
		press(&mut app, peers);
		assert!(!hosts::popover_open(&app), "the same invoker toggles off");

		prefs::open(&mut app, None);
		stencil_window::update(&mut app, 1100.0);
		stencil_window::update(&mut app, 1700.0);
		let close = app
			.ui
			.query_all(".tn-stage > .pf.sheet.wide .pf-close")
			.unwrap()[0];
		press(&mut app, close);
		assert!(!prefs::is_open(&app), "the document header must not take the close click");

		prefs::open(&mut app, None);
		press(&mut app, commands);
		assert!(palette::is_open(&app) && !prefs::is_open(&app));
		app.ui.handle_input(InputEvent::KeyDown {
			key:      Key::Escape,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		app.drain_deferred();
		assert!(!palette::is_open(&app), "Escape dismisses the current owner");

		theme_picker::open(&mut app);
		press(&mut app, bell);
		assert!(inbox::is_open(&app) && !theme_picker::is_open(&app));
		click(&mut app, 90.0, 120.0);
		assert!(!inbox::is_open(&app), "a press on the stage dismisses");
	}

	/// In the dock layout, widgets move into the top strip while the dock
	/// sits at the foot with no row under it.
	#[test]
	fn dock_puts_widgets_at_the_top_and_seats_host_popover_on_the_dock() {
		use std::path::PathBuf;

		use crate::{
			session::{Session, hosts::LOCAL},
			settings::Settings,
			widgets::Placed,
		};

		let settings = Settings {
			layout: Layout::Dock,
			widgets: vec![Placed::new("cwd"), Placed::new("clock")],
			..Settings::default()
		};
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		stencil_window::update(&mut app, 1000.0);

		let bar_node = super::super::widgets::bar(&app);
		let bar = app.ui.rect(bar_node).raw();
		let strip = tabbar::strip(&app);
		let dock = app.ui.rect_now(strip).raw();
		assert!(!dock.is_empty(), "dock laid out");
		assert!(bar.y < 1.0, "widget bar sits at the top edge: {bar:?}");
		assert!(bar.bottom() <= 32.0, "widget bar fills the title bar strip: {bar:?}");
		assert!(dock.y > 700.0, "dock sits cleanly near the window foot: {dock:?}");

		// The open panel sits on a short neck above its dock control.
		let invoker = tabbar::command_field(&app);
		let at = app.ui.rect(invoker).raw();
		// A point-opened popover reuses its opening position on every sync.
		// Open on the control, not six pixels below it and outside the dock.
		super::super::hosts::open_popover(&mut app, LOCAL, at.x, at.center().y);
		let card = app.ui.query_all(".tn-hp").unwrap()[0];
		assert!(seat(&mut app, card, Some(invoker), at.x, at.y));
		// Commit the anchor observer's docked style before advancing the island.
		stencil_window::update(&mut app, 1500.0);
		assert!(app.ui.has_class(card, "docked"));
		// After the surface settles, the neck still attaches it to the dock.
		stencil_window::update(&mut app, 2400.0);
		let gap = dock.y - app.ui.rect_now(card).raw().bottom();
		assert!(
			(9.0..=11.0).contains(&gap),
			"the panel stands above its control on a neck: gap={gap}, panel={:?}, dock={dock:?}",
			app.ui.rect_now(card).raw()
		);

		let (pal_root, pal_card, pal_top) = palette::query_parts(&app).expect("palette mounted");
		assert_eq!(
			app.ui.parent(pal_top),
			Some(pal_root),
			"query row detaches from .cmdk while docked"
		);
		app.session.set_layout(Layout::Tiles);
		app.render();
		assert_eq!(app.ui.parent(pal_top), Some(pal_card), "query row returns inside .cmdk off dock");
	}
}
