//! The block handle in a mounted editor, driven through the pointer and
//! keys: the order the blocks show during a drag is the order the drop
//! commits, a cancel puts every block back, only the moved block's lines
//! change, list items stay in their list, and the block menu's entries,
//! `+` and the block selection's look work.

use std::fmt::Write as _;

use stencil_math::Vec2;
use stencil_ui::{
	Document, EditCommand, InputEvent, Key, Modifiers, NodeId, Pointer, PointerButton,
	css::Property as P, gfx::Rect,
};

use super::{Op, TURNS, Turn, op_command, picked};
use crate::markdown::tests::{App, app, frame};

/// Six paragraphs.
const SIX: &str = "P0 zero\n\nP1 one\n\nP2 two\n\nP3 three\n\nP4 four\n\nP5 five\n";

/// A test clock: every call is a frame later.
struct Clock(f64);

impl Clock {
	/// Runs frames until `ms` later.
	fn run(&mut self, app: &mut App, ms: f64) {
		for _ in 0..(ms / 8.0).ceil() as usize {
			self.0 += 8.0;
			frame(app, self.0);
		}
	}
}

/// The position before top-level child `i`.
fn pos_of(app: &mut App, i: usize) -> usize {
	let doc = app.md().editor.state().doc.clone();
	(0..i).map(|k| doc.child(k).node_size()).sum()
}

/// The element of the node at `pos`.
fn dom_at(app: &mut App, pos: usize) -> NodeId {
	app.md().editor.view().node_dom(pos).expect("drawn")
}

/// `el`'s rect as drawn (viewport px, transforms included).
fn rect(app: &mut App, el: NodeId) -> Rect {
	app.ui.rect_now(el).raw()
}

/// Sends a pointer event.
fn pointer(app: &mut App, kind: &str, x: f32, y: f32) {
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
	app.send(match kind {
		"down" => InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods },
		"up" => InputEvent::PointerUp { x, y, button, pointer, mods },
		_ => InputEvent::PointerMove { x, y, pointer, mods },
	});
}

/// Moves the pressed pointer from `from` to `to` at `x` in 12 px steps,
/// a frame each; returns where it ends.
fn glide(app: &mut App, clock: &mut Clock, x: f32, from: f32, to: f32) -> f32 {
	let steps = ((to - from).abs() / 12.0).ceil().max(1.0) as usize;
	for k in 1..=steps {
		let y = from + (to - from) * k as f32 / steps as f32;
		pointer(app, "move", x, y);
		clock.run(app, 8.0);
	}
	to
}

/// Hovers the block at `pos` and returns the grip's center.
fn grip_of(app: &mut App, clock: &mut Clock, pos: usize) -> Vec2 {
	let el = dom_at(app, pos);
	let r = rect(app, el);
	pointer(app, "move", r.x + 8.0, r.y + 4.0_f32.min(r.h / 2.0));
	clock.run(app, 16.0);
	let h = &app.md().chrome.handle;
	assert_eq!(h.block.map(|b| b.0), Some(pos), "the handle is beside the hovered block");
	let grip = h.els.expect("mounted").grip;
	let g = rect(app, grip);
	g.center()
}

#[test]
fn the_grip_aligns_at_each_zoom_with_or_without_a_text_line() {
	let source = concat!(
		"# Heading\n\nFirst line\\\nSecond line\n\n---\n\n",
		"$$\n\\frac{\\frac{x}{y}}{\\frac{a}{b}}\n$$\n",
	);
	for font in [9.0, 13.0, 16.0, 20.0, 28.0] {
		let mut app = app(source);
		let zoom = font / 13.0;
		app.ui.style(app.host).set(P::Zoom, zoom);
		let mut clock = Clock(8.0);
		clock.run(&mut app, 16.0);

		for i in 0..3 {
			let pos = pos_of(&mut app, i);
			let expected_y = if i == 2 {
				let divider = dom_at(&mut app, pos);
				rect(&mut app, divider).center().y
			} else {
				app.with(|ed, ui, _| {
					ed.editor
						.coords_at_pos(ui, pos + 1, 1)
						.expect("first line")
						.center()
						.y
				})
			};
			let y = grip_of(&mut app, &mut clock, pos).y;
			assert!(
				(y - expected_y).abs() <= zoom / 2.0 + 0.02,
				"font {font}, block {i}: grip center {y}, expected {expected_y}"
			);
		}

		// With no text line and a tall block, the grip starts at the top.
		let pos = pos_of(&mut app, 3);
		let math = dom_at(&mut app, pos);
		grip_of(&mut app, &mut clock, pos);
		let grip = app.md().chrome.handle.els.expect("mounted").grip;
		let m = rect(&mut app, math);
		let g = rect(&mut app, grip);
		assert!(m.h > g.h, "the display math is taller than the grip");
		assert!((g.y - m.y).abs() <= zoom / 2.0 + 0.02, "font {font}: grip at {g:?}, math at {m:?}");
	}
}

/// The texts of `els` in the order they show, top to bottom.
fn shown_order(app: &mut App, els: &[(NodeId, String)]) -> Vec<String> {
	let mut shown: Vec<(f32, String)> = els
		.iter()
		.map(|(el, t)| {
			let r = rect(app, *el);
			(r.y + r.h / 2.0, t.clone())
		})
		.collect();
	shown.sort_by(|a, b| a.0.total_cmp(&b.0));
	shown.into_iter().map(|(_, t)| t).collect()
}

/// The top-level blocks' elements and texts.
fn blocks(app: &mut App) -> Vec<(NodeId, String)> {
	let doc = app.md().editor.state().doc.clone();
	let mut pos = 0;
	let mut out = Vec::new();
	for i in 0..doc.child_count() {
		let child = doc.child(i);
		out.push((dom_at(app, pos), child.text_content()));
		pos += child.node_size();
	}
	out
}

/// The document's top-level texts in order.
fn doc_order(app: &mut App) -> Vec<String> {
	let doc = app.md().editor.state().doc.clone();
	(0..doc.child_count())
		.map(|i| doc.child(i).text_content())
		.collect()
}

/// Esc as the platform sends it: the key, then (unclaimed) the text
/// system's Cancel command.
fn esc(app: &mut App) {
	app.key(Key::Escape);
	app.send(InputEvent::Command(EditCommand::Cancel));
}

/// Whether `el` or an element under it has class `class`.
fn has_class_under(ui: &Document, el: NodeId, class: &str) -> bool {
	ui.has_class(el, class)
		|| ui
			.children(el)
			.iter()
			.any(|&c| has_class_under(ui, c, class))
}

#[test]
fn the_order_shown_while_dragging_is_the_order_dropped() {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	let els = blocks(&mut app);
	let before: Vec<Rect> = els.iter().map(|(el, _)| rect(&mut app, *el)).collect();
	let p1 = pos_of(&mut app, 1);
	let rebuilt = app.md().rebuilt();
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, p1);
	pointer(&mut app, "down", gx, gy);
	// Down in steps until the lifted block's middle passes P3's (P3 slid
	// up into P2's place) but not P4's.
	let mid = |r: Rect| r.y + r.h / 2.0;
	let target = gy + f32::midpoint(mid(before[2]), mid(before[3])) - mid(before[1]);
	let y = glide(&mut app, &mut clock, gx, gy, target);
	clock.run(&mut app, 300.0);
	assert!(app.md().chrome.handle.dragging());
	let shown = shown_order(&mut app, &els);
	assert_eq!(shown, ["P0 zero", "P2 two", "P3 three", "P1 one", "P4 four", "P5 five"]);
	// The siblings slid: P2 and P3 moved up into P1's room; P4 stayed.
	assert!(rect(&mut app, els[2].0).y < before[2].y - 10.0);
	assert!((rect(&mut app, els[4].0).y - before[4].y).abs() < 0.5);
	assert_eq!(app.text(), SIX, "nothing is committed while dragging");
	pointer(&mut app, "up", gx, y);
	clock.run(&mut app, 300.0);
	assert!(!app.md().chrome.handle.dragging());
	assert_eq!(doc_order(&mut app), shown, "the drop commits the order shown");
	assert_eq!(
		app.text(),
		"P0 zero\n\nP2 two\n\nP3 three\n\nP1 one\n\nP4 four\n\nP5 five\n",
		"only the moved block's lines changed"
	);
	assert_eq!(app.md().rebuilt(), rebuilt, "no block was redrawn");
	let p1_after = pos_of(&mut app, 3);
	assert_eq!(dom_at(&mut app, p1_after), els[1].0, "the moved block keeps its element");
	// Settled: every block stands in its laid-out place, untransformed.
	let after: Vec<Rect> = blocks(&mut app)
		.iter()
		.map(|(el, _)| rect(&mut app, *el))
		.collect();
	for (k, r) in after.iter().enumerate() {
		assert!((r.y - before[k].y).abs() < 0.5, "block {k} at {r:?}, slot {:?}", before[k]);
	}
	let root = app.md().root;
	assert!(!app.ui.has_class(root, "mde-shifting"), "the settle ended");
}

#[test]
fn escape_cancels_and_everything_slides_back() {
	assert_drag_cancelled(|app| app.key(Key::Escape));
}

#[test]
fn turning_off_editing_mid_drag_restores_the_original_order() {
	assert_drag_cancelled(|app| app.with(|md, ui, _| md.set_editable(ui, false)));
}

fn assert_drag_cancelled(cancel: impl FnOnce(&mut App)) {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	let els = blocks(&mut app);
	let before: Vec<Rect> = els.iter().map(|(el, _)| rect(&mut app, *el)).collect();
	let p4 = pos_of(&mut app, 4);
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, p4);
	pointer(&mut app, "down", gx, gy);
	let y = glide(&mut app, &mut clock, gx, gy, before[1].y - 6.0);
	clock.run(&mut app, 300.0);
	let shown = shown_order(&mut app, &els);
	assert_eq!(shown[1], "P4 four", "{shown:?}");
	cancel(&mut app);
	clock.run(&mut app, 400.0);
	pointer(&mut app, "up", gx, y);
	clock.run(&mut app, 16.0);
	assert_eq!(app.text(), SIX);
	for (k, (el, _)) in els.iter().enumerate() {
		let r = rect(&mut app, *el);
		assert!((r.y - before[k].y).abs() < 0.5, "block {k} back at {r:?}");
		assert!(!app.ui.has_class(*el, "mde-lifted") && !app.ui.has_class(*el, "mde-landing"));
	}
}

#[test]
fn leaving_the_pane_cancels() {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	let p2 = pos_of(&mut app, 2);
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, p2);
	pointer(&mut app, "down", gx, gy);
	pointer(&mut app, "move", gx, gy + 40.0);
	clock.run(&mut app, 16.0);
	assert!(app.md().chrome.handle.dragging());
	pointer(&mut app, "move", -20.0, gy + 40.0);
	clock.run(&mut app, 16.0);
	assert!(!app.md().chrome.handle.dragging());
	pointer(&mut app, "up", -20.0, gy + 40.0);
	clock.run(&mut app, 300.0);
	assert_eq!(app.text(), SIX);
}

#[test]
fn a_nested_item_stays_in_its_list() {
	let text = "- a\n- b\n  - b1\n  - b2\n  - b3\n- c\n\nAfter\n";
	let mut app = app(text);
	let mut clock = Clock(16.0);
	// The position before item b1: list > item b > (paragraph, list > b1).
	let doc = app.md().editor.state().doc.clone();
	let list = doc.child(0);
	let b = list.child(1);
	let b1 = 1 + list.child(0).node_size() + 1 + b.child(0).node_size() + 1;
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, b1);
	pointer(&mut app, "down", gx, gy);
	// Far below the list, past "After".
	let y = glide(&mut app, &mut clock, gx, gy, gy + 360.0);
	pointer(&mut app, "up", gx, y);
	clock.run(&mut app, 300.0);
	assert_eq!(app.text(), "- a\n- b\n  - b2\n  - b3\n  - b1\n- c\n\nAfter\n");
}

#[test]
fn a_selection_holding_the_block_drags_all_its_blocks() {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	// P1 and P2 selected as blocks (Esc, then ⇧↓).
	let p1 = pos_of(&mut app, 1);
	crate::markdown::tests::goto(&mut app, SIX.find("P1").expect("P1") + 1);
	esc(&mut app);
	app.send(InputEvent::KeyDown {
		key:      Key::Down,
		mods:     Modifiers { shift: true, ..Modifiers::default() },
		repeat:   false,
		physical: Default::default(),
	});
	clock.run(&mut app, 16.0);
	let state = app.md().editor.state();
	let range = picked(&state.doc, state.selection).expect("two blocks picked");
	assert_eq!(range.end_index - range.start_index, 2);
	let els = blocks(&mut app);
	assert!(app.ui.has_class(els[1].0, "mde-picked") && app.ui.has_class(els[2].0, "mde-picked"));
	assert!(!app.ui.has_class(els[3].0, "mde-picked"));
	let before: Vec<Rect> = els.iter().map(|(el, _)| rect(&mut app, *el)).collect();
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, p1);
	pointer(&mut app, "down", gx, gy);
	let target = before[5].y + before[5].h * 0.75;
	let y = glide(&mut app, &mut clock, gx, gy, target);
	clock.run(&mut app, 300.0);
	let shown = shown_order(&mut app, &els);
	pointer(&mut app, "up", gx, y);
	clock.run(&mut app, 300.0);
	assert_eq!(doc_order(&mut app), shown);
	assert_eq!(app.text(), "P0 zero\n\nP3 three\n\nP4 four\n\nP5 five\n\nP1 one\n\nP2 two\n");
	let state = app.md().editor.state();
	let range = picked(&state.doc, state.selection).expect("still picked");
	assert_eq!((range.start_index, range.end_index), (4, 6), "the selection moved with them");
}

#[test]
fn the_grip_opens_the_block_menu_inside_the_pane() {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	let p5 = pos_of(&mut app, 5);
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, p5);
	pointer(&mut app, "down", gx, gy);
	pointer(&mut app, "up", gx, gy);
	clock.run(&mut app, 16.0);
	let menu = app.md().chrome.handle.menu.expect("the block menu opened");
	assert!(menu.is_open(&app.ui));
	assert_menu_inside(&mut app, "the block menu");
	// Pressed again, the grip closes it.
	pointer(&mut app, "down", gx, gy);
	pointer(&mut app, "up", gx, gy);
	clock.run(&mut app, 16.0);
	assert!(!menu.is_open(&app.ui));
}

#[test]
fn turning_off_editing_dismisses_the_open_block_menu_and_handle() {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	let Vec2 { x, y } = grip_of(&mut app, &mut clock, 0);
	pointer(&mut app, "down", x, y);
	pointer(&mut app, "up", x, y);
	clock.run(&mut app, 16.0);
	let handle = &app.md().chrome.handle;
	let menu = handle.menu.expect("block menu");
	let grip = handle.els.expect("handle").root;
	assert!(menu.is_open(&app.ui) && app.ui.has_class(grip, "on"));
	app.with(|md, ui, _| md.set_editable(ui, false));
	clock.run(&mut app, 300.0);
	assert!(!menu.is_open(&app.ui));
	assert!(!app.ui.has_class(grip, "on"));
}

/// Asserts the open block menu (or Turn into menu) lies inside the pane
/// and every row inside its glass; returns its rows.
fn assert_menu_inside(app: &mut App, what: &str) -> Vec<NodeId> {
	let menu = app.md().chrome.handle.menu.expect("a menu is open");
	let root = stencil_ui::Handle::root(&menu);
	let r = rect(app, root);
	app.with(|md, ui, _| {
		let pane = super::super::place::pane(ui, md.root);
		assert!(
			r.x >= pane.x - 0.5
				&& r.y >= pane.y - 0.5
				&& r.right() <= pane.right() + 0.5
				&& r.bottom() <= pane.bottom() + 0.5,
			"{what} {r:?} inside the pane {pane:?}"
		);
		let mut rows = Vec::new();
		collect(ui, root, "mi", &mut rows);
		assert!(!rows.is_empty(), "{what} lists entries");
		for &row in &rows {
			let b = ui.rect_now(row).raw();
			assert!(
				b.x >= r.x - 0.5
					&& b.y >= r.y - 0.5
					&& b.right() <= r.right() + 0.5
					&& b.bottom() <= r.bottom() + 0.5,
				"{what}: row {:?} {b:?} inside its glass {r:?}",
				ui.text_content(row)
			);
		}
		rows
	})
}

/// The elements with class `class` under `el`, in order.
fn collect(ui: &Document, el: NodeId, class: &str, out: &mut Vec<NodeId>) {
	for &c in ui.children(el) {
		if ui.has_class(c, class) {
			out.push(c);
		}
		collect(ui, c, class, out);
	}
}

#[test]
fn the_menus_stay_inside_the_pane_near_its_edges() {
	let text = (0..60).fold(String::new(), |mut s, i| {
		let _ = write!(s, "Paragraph {i}\n\n");
		s
	});
	let mut app = app(&text);
	let mut clock = Clock(16.0);
	let root = app.md().root;
	app.ui.set_scroll(root, 0.0, 900.0);
	clock.run(&mut app, 16.0);
	let pane = app.with(|md, ui, _| super::super::place::pane(ui, md.root));
	// A block near the pane's bottom, then one near its top.
	let mut near = [None, None];
	for i in 0..60 {
		let pos = pos_of(&mut app, i);
		let Some(el) = app.md().editor.view().node_dom(pos) else {
			continue;
		};
		let r = rect(&mut app, el);
		if r.y > pane.y + 4.0 && r.y < pane.y + 60.0 && near[1].is_none() {
			near[1] = Some(pos);
		}
		if r.bottom() < pane.bottom() - 4.0 && r.bottom() > pane.bottom() - 70.0 {
			near[0] = Some(pos);
		}
	}
	for (k, pos) in near.into_iter().enumerate() {
		let pos = pos.expect("a block near the edge");
		let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, pos);
		pointer(&mut app, "down", gx, gy);
		pointer(&mut app, "up", gx, gy);
		clock.run(&mut app, 300.0);
		let rows = assert_menu_inside(&mut app, &format!("block menu {k}"));
		// Turn into opens its own menu, placed the same way.
		let turn = rows
			.into_iter()
			.find(|&r| app.ui.text_content(r).contains("Turn into"))
			.expect("Turn into listed");
		let b = rect(&mut app, turn);
		app.click(b.x + b.w / 2.0, b.y + b.h / 2.0);
		clock.run(&mut app, 300.0);
		let rows = assert_menu_inside(&mut app, &format!("Turn into menu {k}"));
		assert_eq!(rows.len(), TURNS.len());
		app.key(Key::Escape);
		clock.run(&mut app, 16.0);
	}
	// A pane too short for the Turn into menu: it fits the pane and its rows
	// scroll inside its glass.
	let body = app.ui.body();
	let host = app
		.ui
		.ancestors(root)
		.find(|&a| app.ui.parent(a) == Some(body))
		.expect("the host");
	app.ui
		.set_style(host, "position:absolute;left:0;top:0;width:1280px;height:300px;display:flex");
	clock.run(&mut app, 16.0);
	let pos = near[0].expect("a block");
	let el = dom_at(&mut app, pos);
	app.with(|md, ui, _| {
		let r = ui.rect_now(el).raw();
		let pane = super::super::place::pane(ui, md.root);
		let dy = r.y - (pane.y + pane.h / 2.0);
		let (sx, sy) = {
			let s = ui.node(md.root).scroll;
			(s.x, s.y)
		};
		ui.set_scroll(md.root, sx, sy + dy);
	});
	clock.run(&mut app, 16.0);
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, pos);
	pointer(&mut app, "down", gx, gy);
	pointer(&mut app, "up", gx, gy);
	clock.run(&mut app, 300.0);
	let menu = app.md().chrome.handle.menu.expect("open");
	let mut rows = Vec::new();
	collect(&app.ui, stencil_ui::Handle::root(&menu), "mi", &mut rows);
	let b = rect(&mut app, rows[0]);
	app.click(b.x + b.w / 2.0, b.y + b.h / 2.0);
	clock.run(&mut app, 300.0);
	let menu = app.md().chrome.handle.menu.expect("Turn into open");
	let glass = stencil_ui::Handle::root(&menu);
	let r = rect(&mut app, glass);
	app.with(|md, ui, _| {
		let pane = super::super::place::pane(ui, md.root);
		assert!(r.y >= pane.y - 0.5 && r.bottom() <= pane.bottom() + 0.5, "{r:?} in {pane:?}");
		assert!(ui.scroll_size(glass).h > ui.client_size(glass).h + 1.0, "its rows scroll");
		assert!(ui.user_scrollable(glass)[1], "the glass is the scroller");
	});
}

/// Runs block menu entry `op` on top-level block `i`.
fn run(app: &mut App, i: usize, op: Op) -> bool {
	let from = pos_of(app, i);
	let to = from + app.md().editor.state().doc.child(i).node_size();
	app.with(|md, ui, doc| {
		let mut out = Vec::new();
		super::source::run(md, ui, doc, &mut out, op_command((from, to), op))
	})
}

#[test]
fn block_menu_entries_act_on_the_block() {
	let mut app = app("# Title\n\nA\n\nB\n");
	assert!(run(&mut app, 1, Op::Duplicate));
	assert_eq!(app.text(), "# Title\n\nA\n\nA\n\nB\n");
	assert!(run(&mut app, 2, Op::Move(true)));
	assert_eq!(app.text(), "# Title\n\nA\n\nB\n\nA\n");
	assert!(run(&mut app, 2, Op::Move(false)));
	assert_eq!(app.text(), "# Title\n\nB\n\nA\n\nA\n");
	assert!(run(&mut app, 3, Op::Delete));
	assert_eq!(app.text(), "# Title\n\nB\n\nA\n");
	assert!(run(&mut app, 1, Op::Move(true)));
	assert_eq!(app.text(), "# Title\n\nA\n\nB\n");
	assert!(!run(&mut app, 0, Op::Move(false)), "the first block has nothing above");
	assert!(run(&mut app, 1, Op::Turn(Turn::Heading(2))));
	assert_eq!(app.text(), "# Title\n\n## A\n\nB\n");
}

#[test]
fn turn_into_makes_every_kind() {
	let expect = [
		"Text\n",
		"# Text\n",
		"## Text\n",
		"### Text\n",
		"- Text\n",
		"1. Text\n",
		"- [ ] Text\n",
		"> Text\n",
		"```\nText\n```\n",
		"$$\nText\n$$\n",
		"> [!NOTE]\n> Text\n",
		"> [!TIP]\n> Text\n",
		"> [!IMPORTANT]\n> Text\n",
		"> [!WARNING]\n> Text\n",
		"> [!CAUTION]\n> Text\n",
	];
	for ((label, turn), want) in TURNS.iter().zip(expect) {
		let mut app = app("## Text\n");
		let did = run(&mut app, 0, Op::Turn(*turn));
		if *turn == Turn::Heading(2) {
			continue;
		}
		assert!(did, "{label} applies");
		assert_eq!(app.text(), want, "{label}");
	}
	// A list item turns back into text, out of its list.
	let mut app = app("- one\n- two\n");
	let item = 1;
	let to = item + app.md().editor.state().doc.child(0).child(0).node_size();
	app.with(|md, ui, doc| {
		let mut out = Vec::new();
		assert!(super::source::run(
			md,
			ui,
			doc,
			&mut out,
			op_command((item, to), Op::Turn(Turn::Text))
		));
	});
	assert_eq!(app.text(), "one\n\n- two\n");
}

#[test]
fn copy_link_to_heading_and_plus() {
	let mut app = app("# My Title\n\nBody\n");
	let mut clock = Clock(16.0);
	let p1 = pos_of(&mut app, 1);
	let _ = grip_of(&mut app, &mut clock, p1);
	let plus = {
		let h = &app.md().chrome.handle;
		let root = h.els.expect("mounted").root;
		app.ui.children(root)[0]
	};
	let r = rect(&mut app, plus);
	app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
	clock.run(&mut app, 16.0);
	assert_eq!(app.text(), "# My Title\n\nBody\n\n/\n", "an empty block below, `/` typed");
	let body = app.ui.body();
	assert!(has_class_under(&app.ui, body, "mde-slash"), "the palette opened");
	// The heading's menu copies its link.
	let p0 = pos_of(&mut app, 0);
	app.key(Key::Escape);
	let Vec2 { x: gx, y: gy } = grip_of(&mut app, &mut clock, p0);
	pointer(&mut app, "down", gx, gy);
	pointer(&mut app, "up", gx, gy);
	clock.run(&mut app, 16.0);
	let menu = app.md().chrome.handle.menu.expect("open");
	let root = stencil_ui::Handle::root(&menu);
	let item = find_text(&app.ui, root, "Copy link to heading").expect("listed for a heading");
	let r = rect(&mut app, item);
	app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
	clock.run(&mut app, 16.0);
	assert_eq!(app.ui.copied(), Some("#my-title"));
}

/// The first `button` under `el` whose text is `text`.
fn find_text(ui: &Document, el: NodeId, text: &str) -> Option<NodeId> {
	if ui.node(el).tag() == Some(stencil_ui::Tag::Button) && ui.text_content(el).contains(text) {
		return Some(el);
	}
	ui.children(el).iter().find_map(|&c| find_text(ui, c, text))
}

#[test]
fn picked_blocks_tint_and_backspace_removes_them() {
	let mut app = app(SIX);
	let mut clock = Clock(16.0);
	crate::markdown::tests::goto(&mut app, SIX.find("P2").expect("P2") + 1);
	esc(&mut app);
	clock.run(&mut app, 16.0);
	let els = blocks(&mut app);
	assert!(app.ui.has_class(els[2].0, "mde-picked"), "Esc picks the block");
	app.key(Key::Backspace);
	clock.run(&mut app, 16.0);
	assert_eq!(app.text(), "P0 zero\n\nP1 one\n\nP3 three\n\nP4 four\n\nP5 five\n");
	assert!(!app.ui.contains(els[2].0) || !app.ui.has_class(els[2].0, "mde-picked"));
	// A press in the margin picks the block too, without a text highlight.
	let r = rect(&mut app, els[4].0);
	app.click(r.x - 12.0, r.y + r.h / 2.0);
	clock.run(&mut app, 16.0);
	assert!(app.ui.has_class(els[4].0, "mde-picked"));
	assert!(app.md().overlay.borrow().sel.is_empty(), "no text highlight over picked blocks");
}
