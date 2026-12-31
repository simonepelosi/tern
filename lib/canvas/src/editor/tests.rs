//! Behavior of the editor over a real document: input in, document,
//! selection, chrome and history out.

use std::{f64::consts::FRAC_PI_2, sync::Arc};

use stencil_math::{DVec2, Vec2};
use stencil_ui::{Cursor, Key, Modifiers, PointerType};

use super::*;
use crate::{
	doc::Write,
	geom,
	model::{
		Arrow, Asset, AssetId, Bind, BoldSpans, Crop, FORMAT, Geo, Image, InkPoint, Label, Shape,
		Stroke, Styled, Swatch, Terminal, Text, ZIndex,
	},
	overlay::{Guide, Instrument, TipKind},
	render,
};

const SHIFT: Modifiers = Modifiers {
	shift:     true,
	secondary: false,
	alt:       false,
	primary:   false,
	alt_right: false,
};
const ALT: Modifiers = Modifiers {
	shift:     false,
	secondary: false,
	alt:       true,
	primary:   false,
	alt_right: false,
};
/// ⌘ holds snapping off.
const CMD: Modifiers = Modifiers {
	shift:     false,
	secondary: false,
	alt:       false,
	primary:   true,
	alt_right: false,
};
const NONE: Modifiers = Modifiers {
	shift:     false,
	secondary: false,
	alt:       false,
	primary:   false,
	alt_right: false,
};
const SHIFT_CMD: Modifiers = Modifiers { shift: true, primary: true, ..NONE };
const ALT_CMD: Modifiers = Modifiers { alt: true, primary: true, ..NONE };

/// Measures monospaced text: 0.6 em per char, 1.2 em per line, wrapping
/// whole words at the width.
struct Mono;

impl Measure for Mono {
	fn measure(&mut self, text: Styled<'_>, _: Look, width: Option<f64>) -> DVec2 {
		let Styled { text, style, .. } = text;
		let size = f64::from(style.size);
		let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(0) as f64;
		let w = longest * size * 0.6;
		let lines = text.lines().count().max(1) as f64;
		match width {
			Some(wrap) if w > wrap => {
				let rows = (w / wrap).ceil() * lines;
				DVec2::new(wrap, rows * size * 1.2)
			},
			_ => DVec2::new(w, lines * size * 1.2),
		}
	}
}

/// An editor over `shapes` with a deterministic seed and an identity
/// camera (view px = page units).
fn editor(shapes: Vec<Shape>) -> Editor {
	Editor::new(Snapshot { format: FORMAT, shapes, ..Snapshot::default() }, 7)
}

fn geo(
	id: u64,
	x: impl Into<f64>,
	y: impl Into<f64>,
	w: impl Into<f64>,
	h: impl Into<f64>,
	filled: bool,
) -> Shape {
	let (x, y, w, h) = (x.into(), y.into(), w.into(), h.into());
	let mut s = Shape::new(
		Id(id),
		ZIndex::n_between(None, None, 100)[id as usize].clone(),
		Kind::Geo(Geo {
			form: Form::Rect,
			w,
			h,
			stroke: Stroke::default(),
			fill: filled.then_some(Color::Swatch(Swatch::PALE)),
			label: Label::default(),
			fill_style: Default::default(),
			grown: DVec2::ZERO,
		}),
	);
	s.x = x;
	s.y = y;
	s
}

fn arrow(id: u64, start: Terminal, end: Terminal) -> Shape {
	Shape::new(
		Id(id),
		ZIndex::n_between(None, None, 100)[id as usize].clone(),
		Kind::Arrow(Arrow {
			start,
			end,
			route: Route::Straight,
			bend: None,
			waypoints: Vec::new(),
			stroke: Stroke::default(),
			heads: Heads::default(),
			label: String::new(),
			label_at: 0.5,
		}),
	)
}

fn free(x: f64, y: f64) -> Terminal {
	Terminal { point: DVec2::new(x, y), bind: None }
}

fn bound(target: u64, anchor: DVec2, precise: bool) -> Terminal {
	Terminal { point: DVec2::ZERO, bind: Some(Bind { target: Id(target), anchor, precise }) }
}

/// Drives an editor with a mouse, advancing time per event.
struct Mouse {
	ed: Editor,
	t:  f64,
}

impl Mouse {
	fn new(shapes: Vec<Shape>) -> Self {
		Self { ed: editor(shapes), t: 0.0 }
	}

	fn event(&mut self, x: f64, y: f64, mods: Modifiers, clicks: u32, button: Button) -> Pointer {
		self.t += 16.0;
		Pointer {
			id: 1,
			device: PointerType::Mouse,
			button,
			pos: DVec2::new(x, y),
			pressure: 0.5,
			tilt: Vec2::ZERO,
			mods,
			time: self.t,
			clicks,
			primary: true,
			predicted: Vec::new(),
		}
	}

	fn down(&mut self, x: f64, y: f64, mods: Modifiers) {
		let p = self.event(x, y, mods, 1, Button::Primary);
		self.ed.pointer_down(&p);
	}

	fn double(&mut self, x: f64, y: f64) {
		let p = self.event(x, y, NONE, 1, Button::Primary);
		self.ed.pointer_down(&p);
		self.ed.pointer_up(&p);
		let p = self.event(x, y, NONE, 2, Button::Primary);
		self.ed.pointer_down(&p);
		self.ed.pointer_up(&p);
	}

	fn to(&mut self, x: f64, y: f64, mods: Modifiers) {
		let p = self.event(x, y, mods, 1, Button::Primary);
		self.ed.pointer_move(&p);
	}

	fn up(&mut self, x: f64, y: f64, mods: Modifiers) {
		let p = self.event(x, y, mods, 1, Button::Primary);
		self.ed.pointer_up(&p);
	}

	fn click(&mut self, x: f64, y: f64, mods: Modifiers) {
		self.down(x, y, mods);
		self.up(x, y, mods);
	}

	/// A press at `from`, a few moves, a release at `to`.
	fn drag(&mut self, from: DVec2, to: DVec2, mods: Modifiers) {
		self.down(from.x, from.y, mods);
		for i in 1..=4 {
			let k = f64::from(i) / 4.0;
			let p = from + (to - from) * k;
			self.to(p.x, p.y, mods);
		}
		self.up(to.x, to.y, mods);
	}

	fn shape(&self, id: u64) -> &Shape {
		self.ed.doc().shape(Id(id)).expect("shape exists")
	}

	fn has(&self, id: u64) -> bool {
		self.ed.doc().shape(Id(id)).is_some()
	}

	fn frame(&self, id: u64) -> DRect {
		self.ed.core.page_frame(Id(id)).expect("shape exists")
	}

	fn selected(&self) -> Vec<u64> {
		self.ed.selection().iter().map(|id| id.0).collect()
	}

	fn key(&mut self, key: Key, mods: Modifiers) -> bool {
		self.ed.key_down(&key, mods)
	}
}

fn close(a: f64, b: f64) -> bool {
	(a - b).abs() < 1e-6
}

fn near(a: DVec2, b: DVec2) -> bool {
	a.distance(b) < 1e-6
}

fn rect_close(a: DRect, b: DRect) -> bool {
	close(a.x, b.x) && close(a.y, b.y) && close(a.w, b.w) && close(a.h, b.h)
}

#[test]
fn clicks_select_toggle_and_clear() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true), geo(2, 400, 100, 100, 100, true)]);
	m.click(150.0, 150.0, NONE);
	assert_eq!(m.selected(), [1]);
	m.click(450.0, 150.0, SHIFT);
	assert_eq!(m.selected(), [1, 2]);
	m.click(150.0, 150.0, SHIFT);
	assert_eq!(m.selected(), [2], "shift-click on a selected shape removes it");
	m.click(450.0, 150.0, NONE);
	m.click(150.0, 150.0, SHIFT);
	m.click(150.0, 150.0, NONE);
	assert_eq!(m.selected(), [1], "a plain click on one of several selects it alone");
	m.click(800.0, 600.0, NONE);
	assert!(m.selected().is_empty());
}

#[test]
fn primary_click_toggles_shapes_and_keeps_the_selection_on_empty_canvas() {
	let mut m = Mouse::new(vec![
		geo(1, 100, 100, 100, 100, true),
		geo(2, 300, 100, 100, 100, false),
		geo(3, 500, 100, 100, 100, true),
	]);
	m.click(150.0, 150.0, NONE);
	m.click(550.0, 150.0, CMD);
	assert_eq!(m.selected(), [1, 3]);
	m.click(250.0, 150.0, CMD);
	m.click(800.0, 600.0, CMD);
	assert_eq!(m.selected(), [1, 3], "empty space inside and outside the selection box");

	m.click(350.0, 150.0, CMD);
	assert_eq!(m.selected(), [1, 3, 2], "the hollow interior counts as a hit");
	m.click(350.0, 150.0, CMD);
	assert_eq!(m.selected(), [1, 3]);
	m.click(150.0, 150.0, SHIFT);
	assert_eq!(m.selected(), [3]);
	m.click(150.0, 150.0, SHIFT_CMD);
	assert_eq!(m.selected(), [3, 1]);
	m.click(550.0, 150.0, NONE);
	assert_eq!(m.selected(), [3]);
	m.click(150.0, 150.0, Modifiers { secondary: true, ..NONE });
	assert_eq!(m.selected(), [1], "the secondary modifier does not add");
}

#[test]
fn primary_click_toggles_even_when_the_second_press_is_a_double_click() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.click(150.0, 150.0, CMD);
	assert_eq!(m.selected(), [1]);
	let second = m.event(150.0, 150.0, CMD, 2, Button::Primary);
	m.ed.pointer_down(&second);
	m.ed.pointer_up(&second);
	assert!(m.selected().is_empty());
}

#[test]
fn primary_click_builds_a_movable_selection_but_primary_drag_moves_a_new_hit_alone() {
	let mut m = Mouse::new(vec![
		geo(1, 100, 100, 100, 100, true),
		geo(2, 400, 300, 100, 100, true),
		geo(3, 600, 300, 100, 100, true),
	]);
	m.click(450.0, 350.0, NONE);
	m.click(650.0, 350.0, CMD);
	m.drag(DVec2::new(450.0, 350.0), DVec2::new(480.0, 390.0), NONE);
	assert_eq!(m.selected(), [2, 3]);
	assert!(close(m.shape(2).x, 430.0) && close(m.shape(3).x, 630.0));

	// Stop three pixels short of the neighbour, without snapping or locking an
	// axis.
	m.drag(DVec2::new(150.0, 150.0), DVec2::new(377.0, 167.0), CMD);
	assert_eq!(m.selected(), [1]);
	assert!(close(m.shape(1).x, 327.0) && close(m.shape(1).y, 117.0));
	assert!(close(m.shape(2).x, 430.0) && close(m.shape(3).x, 630.0));
}

#[test]
fn hollow_shapes_hit_on_their_outline_and_select_on_a_click_inside() {
	let mut m =
		Mouse::new(vec![geo(1, 100, 100, 200, 200, false), geo(2, 400, 100, 200, 200, true)]);
	m.to(200.0, 200.0, NONE);
	assert_eq!(m.ed.overlay().hover, None, "inside a hollow rectangle nothing lights up");
	m.click(200.0, 200.0, NONE);
	assert_eq!(m.selected(), [1], "but a click there selects it");
	m.click(900.0, 700.0, NONE);
	m.click(102.0, 200.0, NONE);
	assert_eq!(m.selected(), [1]);
	m.click(500.0, 200.0, NONE);
	assert_eq!(m.selected(), [2]);
	// A marquee inside a hollow shape touches nothing; inside a filled one
	// it does.
	m.click(900.0, 700.0, NONE);
	m.drag(DVec2::new(150.0, 150.0), DVec2::new(250.0, 250.0), NONE);
	assert!(m.selected().is_empty());
	m.drag(DVec2::new(450.0, 150.0), DVec2::new(550.0, 250.0), NONE);
	assert_eq!(m.selected(), [2]);
	assert!(m.ed.overlay().marquee.is_none(), "the marquee goes on release");
}

#[test]
fn marquee_and_lasso_select_by_geometry() {
	let mut m = Mouse::new(vec![
		geo(1, 100, 100, 50, 50, true),
		geo(2, 300, 100, 50, 50, true),
		geo(3, 100, 400, 50, 50, true),
	]);
	m.drag(DVec2::new(80.0, 80.0), DVec2::new(400.0, 200.0), NONE);
	assert_eq!(m.selected(), [1, 2]);
	m.drag(DVec2::new(80.0, 380.0), DVec2::new(200.0, 500.0), SHIFT);
	assert_eq!(m.selected(), [1, 2, 3], "shift adds to the selection");
	// ⌥ from empty canvas draws a lasso around the first shape only.
	m.click(900.0, 700.0, NONE);
	m.down(90.0, 90.0, ALT);
	for (x, y) in [(170.0, 90.0), (170.0, 170.0), (90.0, 170.0), (90.0, 95.0)] {
		m.to(x, y, ALT);
	}
	assert!(m.ed.overlay().lasso.len() >= 4);
	m.up(90.0, 95.0, ALT);
	assert_eq!(m.selected(), [1]);
	assert!(m.ed.overlay().lasso.is_empty());
}

#[test]
fn groups_enter_on_double_click_and_a_canvas_click_leaves() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true), geo(2, 300, 100, 100, 100, true)]);
	m.ed.select(&[Id(1), Id(2)]);
	assert!(m.ed.run(Command::Group));
	let group = m.ed.selection()[0];
	m.click(800.0, 600.0, NONE);
	m.click(150.0, 150.0, NONE);
	assert_eq!(m.ed.selection(), [group], "a child of an unentered group selects the group");
	m.double(150.0, 150.0);
	assert_eq!(m.selected(), [1]);
	assert_eq!(m.ed.core.focus, Some(group));
	m.click(350.0, 150.0, NONE);
	assert_eq!(m.selected(), [2], "inside the group, children select directly");
	// A5: a click on empty canvas leaves the group.
	m.click(800.0, 600.0, NONE);
	assert_eq!(m.ed.core.focus, None);
	m.click(150.0, 150.0, NONE);
	assert_eq!(m.ed.selection(), [group]);
	// Escape leaves one layer per press.
	m.double(150.0, 150.0);
	assert!(m.key(Key::Escape, NONE));
	assert_eq!((m.ed.core.focus, m.ed.selection().to_vec()), (None, vec![group]));
	assert!(m.key(Key::Escape, NONE));
	assert!(m.ed.selection().is_empty());
}

#[test]
fn translating_snaps_to_neighbours_and_hides_handles() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true), geo(2, 400, 300, 100, 100, true)]);
	m.down(450.0, 350.0, NONE);
	m.to(350.0, 350.0, NONE);
	m.to(253.0, 350.0, NONE);
	assert!(close(m.shape(2).x, 200.0), "left edge 203 snaps to the neighbour's right edge 200");
	assert!(
		m.ed
			.overlay()
			.guides
			.iter()
			.any(|g| matches!(g, Guide::Line(a, _) if close(a.x, 200.0)))
	);
	let chrome = m.ed.overlay().selection.clone().expect("selected");
	assert!(!chrome.resize && !chrome.rotate, "D13: no handles while translating");
	m.up(253.0, 350.0, NONE);
	assert!(m.ed.overlay().guides.is_empty());
	assert!(m.ed.overlay().selection.as_ref().expect("selected").resize);
	// Shift locks the axis; ⌘ holds snapping off.
	m.drag(DVec2::new(250.0, 350.0), DVec2::new(300.0, 380.0), SHIFT_CMD);
	assert!(close(m.shape(2).x, 250.0) && close(m.shape(2).y, 300.0));
	// One drag, one undo step.
	assert!(m.ed.run(Command::Undo));
	assert!(close(m.shape(2).x, 200.0));
}

#[test]
fn alt_drag_moves_a_copy() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.click(150.0, 150.0, NONE);
	m.drag(DVec2::new(150.0, 150.0), DVec2::new(450.0, 450.0), ALT_CMD);
	assert_eq!(m.ed.doc().records().shapes().len(), 2);
	assert!(close(m.shape(1).x, 100.0), "the original stays");
	let copy = m.ed.selection()[0];
	assert_ne!(copy, Id(1));
	assert!(close(m.ed.doc().shape(copy).unwrap().x, 400.0));
	m.ed.run(Command::Undo);
	assert_eq!(m.ed.doc().records().shapes().len(), 1, "copy and move undo together");
}

#[test]
fn a_duplicate_after_an_alt_drag_repeats_the_drag() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.click(150.0, 150.0, NONE);
	m.drag(DVec2::new(150.0, 150.0), DVec2::new(350.0, 150.0), ALT_CMD);
	assert!(m.ed.run(Command::Duplicate));
	let next = m.ed.selection()[0];
	assert!(close(m.ed.doc().shape(next).unwrap().x, 500.0), "another 200 to the right");
	assert!(close(m.ed.doc().shape(next).unwrap().y, 100.0));
}

/// Drags resize handle `handle` of the selection to view point `to`.
fn resize(m: &mut Mouse, handle: usize, to: DVec2, mods: Modifiers) {
	let corners = m.ed.overlay().selection.as_ref().expect("selected").corners;
	let at = render::resize_handles(&corners)[handle];
	m.drag(at, to, mods);
}

#[test]
fn resizing_from_corners_and_edges() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 200, 100, true)]);
	m.ed.select(&[Id(1)]);
	resize(&mut m, 2, DVec2::new(400.0, 250.0), CMD);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 300.0, 150.0)), "{:?}", m.frame(1));
	assert!(m.ed.overlay().pill.is_none(), "the size pill goes on release");
	m.ed.run(Command::Undo);
	// An edge handle moves one side only.
	resize(&mut m, 5, DVec2::new(350.0, 170.0), CMD);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 250.0, 100.0)));
	m.ed.run(Command::Undo);
	// Shift keeps the aspect.
	resize(&mut m, 2, DVec2::new(400.0, 220.0), SHIFT_CMD);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 300.0, 150.0)));
	m.ed.run(Command::Undo);
	// D12: ⌥ resizes about the center.
	resize(&mut m, 2, DVec2::new(350.0, 220.0), ALT_CMD);
	assert!(rect_close(m.frame(1), DRect::new(50.0, 80.0, 300.0, 140.0)), "{:?}", m.frame(1));
	m.ed.run(Command::Undo);
	// Past the opposite side the shape flips.
	resize(&mut m, 2, DVec2::new(50.0, 200.0), CMD);
	assert!(rect_close(m.frame(1), DRect::new(50.0, 100.0, 50.0, 100.0)), "{:?}", m.frame(1));
	let Kind::Geo(g) = &m.shape(1).kind else {
		unreachable!()
	};
	assert!(g.w < 0.0, "a flipped box keeps its mirror");
}

#[test]
fn the_size_pill_shows_while_resizing() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 200, 100, true)]);
	m.ed.select(&[Id(1)]);
	m.down(300.0, 200.0, CMD);
	m.to(400.0, 250.0, CMD);
	assert_eq!(m.ed.overlay().pill.as_ref().map(|p| p.text.as_str()), Some("300 × 150"));
	m.up(400.0, 250.0, CMD);
}

#[test]
fn a_rotated_shape_resizes_in_its_own_frame() {
	let mut s = geo(1, 200, 100, 100, 50, true);
	s.rotation = FRAC_PI_2;
	let mut m = Mouse::new(vec![s]);
	m.ed.select(&[Id(1)]);
	let corners = m.ed.overlay().selection.as_ref().unwrap().corners;
	assert!(near(corners[2], DVec2::new(150.0, 200.0)));
	resize(&mut m, 2, DVec2::new(130.0, 240.0), CMD);
	let t = m.ed.doc().transform(Id(1));
	assert!(
		near(t.transform_point2(DVec2::ZERO), DVec2::new(200.0, 100.0)),
		"the opposite corner stays"
	);
	let Kind::Geo(g) = &m.shape(1).kind else {
		unreachable!()
	};
	assert!(close(g.w, 140.0) && close(g.h, 70.0), "{} × {}", g.w, g.h);
	assert!(close(m.shape(1).rotation, FRAC_PI_2));
}

#[test]
fn several_shapes_scale_together_with_their_text() {
	let text = Shape {
		x: 300.0,
		y: 100.0,
		..Shape::new(
			Id(2),
			ZIndex::n_between(None, None, 3)[2].clone(),
			Kind::Text(Text {
				text:     "hi".into(),
				w:        100.0,
				h:        100.0,
				style:    TextStyle { size: 20.0, ..TextStyle::default() },
				autosize: true,
				bold:     BoldSpans::NONE,
			}),
		)
	};
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true), text]);
	m.ed.select(&[Id(1), Id(2)]);
	// The box spans 100..400 × 100..200; double both sides from its corner.
	resize(&mut m, 2, DVec2::new(700.0, 300.0), CMD);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 200.0, 200.0)));
	assert!(rect_close(m.frame(2), DRect::new(500.0, 100.0, 200.0, 200.0)));
	let Kind::Text(t) = &m.shape(2).kind else {
		unreachable!()
	};
	assert!((t.style.size - 40.0).abs() < 1e-3 && t.autosize, "scaled evenly, it stays autosized");
}

#[test]
fn a_resized_text_box_refits_to_its_text_in_the_same_undo_step() {
	// "hello world" at 20 px in Mono: 132 × 24.
	let text = Shape {
		x: 100.0,
		y: 100.0,
		..Shape::new(
			Id(1),
			ZIndex::n_between(None, None, 3)[1].clone(),
			Kind::Text(Text {
				text:     "hello world".into(),
				w:        132.0,
				h:        24.0,
				style:    TextStyle { size: 20.0, ..TextStyle::default() },
				autosize: true,
				bold:     BoldSpans::NONE,
			}),
		)
	};
	let mut m = Mouse::new(vec![text]);
	m.ed.select(&[Id(1)]);
	let fitted = |m: &Mouse| match &m.shape(1).kind {
		Kind::Text(t) => (t.w, t.h, t.style.size, t.autosize),
		_ => unreachable!("a text box"),
	};
	// Its right side narrowed to 80: the words wrap, the height follows.
	m.down(232.0, 112.0, NONE);
	m.to(200.0, 112.0, NONE);
	m.to(180.0, 112.0, NONE);
	m.ed.refit(&mut Mono);
	m.up(180.0, 112.0, NONE);
	assert_eq!(fitted(&m), (80.0, 48.0, 20.0, false));
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 80.0, 48.0)), "{:?}", m.frame(1));
	assert!(m.ed.run(Command::Undo));
	assert_eq!(fitted(&m), (132.0, 24.0, 20.0, true), "resize and refit undo as one");
	// Its corner twice as far: twice the font, still sized by its text.
	m.down(232.0, 124.0, NONE);
	m.to(300.0, 140.0, NONE);
	m.to(364.0, 140.0, NONE);
	m.ed.refit(&mut Mono);
	m.up(364.0, 140.0, NONE);
	let (w, h, size, autosize) = fitted(&m);
	assert!(close(w, 264.0) && close(h, 48.0) && size == 40.0 && autosize, "{w} × {h} @ {size}");
}

#[test]
fn rotating_snaps_to_fifteen_degrees_with_shift() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.ed.select(&[Id(1)]);
	let corners = m.ed.overlay().selection.as_ref().unwrap().corners;
	let handle = render::rotate_handle(&corners);
	m.down(handle.x, handle.y, SHIFT);
	m.to(200.0, 100.0, SHIFT);
	m.to(215.0, 92.0, SHIFT);
	assert_eq!(m.ed.overlay().pill.as_ref().map(|p| p.text.as_str()), Some("45°"));
	m.up(215.0, 92.0, SHIFT);
	assert!(close(m.shape(1).rotation, std::f64::consts::FRAC_PI_4));
	let center = m
		.ed
		.doc()
		.transform(Id(1))
		.transform_point2(DVec2::new(50.0, 50.0));
	assert!(near(center, DVec2::new(150.0, 150.0)), "rotation is about the box center");
}

#[test]
fn bound_arrows_follow_their_target_and_detach_when_it_goes() {
	let mut m = Mouse::new(vec![
		geo(1, 300, 100, 100, 100, true),
		arrow(2, free(0.0, 150.0), bound(1, DVec2::splat(0.5), false)),
	]);
	m.drag(DVec2::new(350.0, 150.0), DVec2::new(350.0, 350.0), CMD);
	let Kind::Arrow(a) = &m.shape(2).kind else {
		unreachable!()
	};
	// On the outline where the aim from the start meets it (a head-less
	// end keeps no gap).
	let expect = DVec2::new(300.0, 350.0 - 200.0 * 50.0 / 350.0);
	assert!(a.end.point.distance(expect) < 1e-3, "aims at the start: {:?}", a.end.point);
	// A precise anchor follows rotation.
	let mut target = m.shape(1).clone();
	let mut arrow_shape = m.shape(2).clone();
	if let Kind::Arrow(a) = &mut arrow_shape.kind {
		a.end.bind = Some(Bind { target: Id(1), anchor: DVec2::new(1.0, 0.5), precise: true });
	}
	m.ed.core.commit(Change::from(Op::Put(arrow_shape)));
	target.rotation = FRAC_PI_2;
	m.ed.core.commit(Change::from(Op::Put(target)));
	let want = m
		.ed
		.doc()
		.transform(Id(1))
		.transform_point2(DVec2::new(100.0, 50.0));
	let Kind::Arrow(a) = &m.shape(2).kind else {
		unreachable!()
	};
	assert!(near(a.end.point, want));
	// Deleting the target leaves the end where it was, unbound.
	m.ed.select(&[Id(1)]);
	m.key(Key::Delete, NONE);
	let Kind::Arrow(a) = &m.shape(2).kind else {
		unreachable!()
	};
	assert!(a.end.bind.is_none() && near(a.end.point, want));
	// Undo brings both back, bound.
	m.ed.run(Command::Undo);
	let Kind::Arrow(a) = &m.shape(2).kind else {
		unreachable!()
	};
	assert_eq!(a.end.bind.map(|b| b.target), Some(Id(1)));
}

#[test]
fn undo_and_redo_carry_arrows_bound_since_along() {
	let mut m = Mouse::new(vec![geo(1, 300, 100, 100, 100, true)]);
	m.drag(DVec2::new(350.0, 150.0), DVec2::new(350.0, 350.0), CMD);
	assert!(close(m.shape(1).y, 300.0));
	m.ed.take_changes();
	// Another window binds an arrow to the rectangle where it is now.
	let mut bound_end = bound(1, DVec2::splat(0.5), false);
	bound_end.point = DVec2::new(300.0, 350.0);
	m.ed
		.receive(&Change::from(Op::Put(arrow(2, free(0.0, 350.0), bound_end))));
	let end_y = |m: &Mouse| match &m.shape(2).kind {
		Kind::Arrow(a) => a.end.point.y,
		_ => unreachable!(),
	};
	assert!(m.ed.run(Command::Undo));
	assert!(close(m.shape(1).y, 100.0));
	assert!(end_y(&m) < 200.0, "the arrow followed the undo: {}", end_y(&m));
	let out = m.ed.take_changes();
	assert!(
		out.iter()
			.flat_map(|c| &c.ops)
			.any(|op| matches!(op, Op::Put(s) if s.id == Id(2))),
		"the arrow's write goes out with the undo"
	);
	assert!(!m.ed.can(Command::Undo), "the upkeep is not a step of its own");
	assert!(m.ed.run(Command::Redo));
	assert!(end_y(&m) > 300.0, "and back with the redo: {}", end_y(&m));
}

#[test]
fn an_end_dropped_on_the_other_ends_shape_pins_instead_of_collapsing() {
	let mut m = Mouse::new(vec![
		geo(1, 300, 100, 100, 100, true),
		arrow(2, bound(1, DVec2::splat(0.5), false), free(600.0, 150.0)),
	]);
	m.ed.core.commit(Change::from(Op::Put(m.shape(2).clone())));
	m.ed.select(&[Id(2)]);
	let ends = m
		.ed
		.overlay()
		.selection
		.as_ref()
		.unwrap()
		.ends
		.expect("arrow ends");
	m.drag(DVec2::new(ends[1].x, ends[1].y), DVec2::new(352.0, 152.0), NONE);
	let Kind::Arrow(a) = &m.shape(2).kind else {
		unreachable!()
	};
	let end = a.end.bind.expect("bound");
	assert_eq!(end.target, Id(1));
	assert!(end.precise, "B2: the second end on the same shape is pinned");
	assert!(a.start.point.distance(a.end.point) > 1.0, "the arrow keeps its length");
	assert!(m.ed.overlay().targets.is_empty());
}

#[test]
fn escape_and_commands_end_gestures_cleanly() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	// Escape mid-drag puts everything back and leaves no undo step.
	m.down(150.0, 150.0, CMD);
	m.to(250.0, 250.0, CMD);
	assert!(m.key(Key::Escape, NONE));
	assert!(close(m.shape(1).x, 100.0));
	m.to(300.0, 300.0, CMD);
	m.up(300.0, 300.0, CMD);
	assert!(close(m.shape(1).x, 100.0), "moves after Escape do nothing");
	assert!(!m.ed.can(Command::Undo));
	// A7: undo mid-drag finishes the drag, then undoes it.
	m.down(150.0, 150.0, CMD);
	m.to(250.0, 250.0, CMD);
	assert!(m.ed.run(Command::Undo));
	assert!(close(m.shape(1).x, 100.0));
	m.to(350.0, 350.0, CMD);
	m.up(350.0, 350.0, CMD);
	assert!(close(m.shape(1).x, 100.0), "the stale drag never comes back");
	assert!(m.ed.can(Command::Redo));
	// A6: delete mid-resize stays deleted.
	m.ed.select(&[Id(1)]);
	m.down(200.0, 200.0, CMD);
	m.to(260.0, 260.0, CMD);
	assert!(m.ed.run(Command::Delete));
	m.to(300.0, 300.0, CMD);
	m.up(300.0, 300.0, CMD);
	assert!(!m.has(1));
	m.ed.run(Command::Undo);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 160.0, 160.0)));
}

#[test]
fn a_run_of_nudges_is_one_undo_step() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.ed.select(&[Id(1)]);
	for _ in 0..3 {
		assert!(m.key(Key::Right, NONE));
	}
	assert!(m.key(Key::Down, SHIFT));
	assert!(close(m.shape(1).x, 103.0) && close(m.shape(1).y, 110.0));
	m.ed.run(Command::Undo);
	assert!(close(m.shape(1).x, 100.0) && close(m.shape(1).y, 100.0));
	assert!(!m.ed.can(Command::Undo));
	// Zoomed out, a nudge is a view px.
	m.ed.core.camera.zoom = 0.5;
	m.key(Key::Left, NONE);
	assert!(close(m.shape(1).x, 98.0));
}

#[test]
fn paint_order_moves_rewrite_only_the_moved_keys() {
	let mut m = Mouse::new(vec![
		geo(1, 0, 0, 10, 10, true),
		geo(2, 0, 0, 10, 10, true),
		geo(3, 0, 0, 10, 10, true),
	]);
	let order = |m: &Mouse| {
		m.ed
			.doc()
			.children(None)
			.iter()
			.map(|id| id.0)
			.collect::<Vec<_>>()
	};
	m.ed.select(&[Id(1)]);
	m.ed.take_changes();
	assert!(m.ed.run(Command::BringForward));
	assert_eq!(order(&m), [2, 1, 3]);
	let changes = m.ed.take_changes();
	assert_eq!(changes.iter().map(|c| c.ops.len()).sum::<usize>(), 1, "one key rewritten");
	m.ed.run(Command::BringToFront);
	assert_eq!(order(&m), [2, 3, 1]);
	assert!(!m.ed.run(Command::BringToFront), "already in front");
	m.ed.run(Command::SendBackward);
	assert_eq!(order(&m), [2, 1, 3]);
	m.ed.run(Command::SendToBack);
	assert_eq!(order(&m), [1, 2, 3]);
}

#[test]
fn align_and_distribute_over_the_union_box() {
	let mut m = Mouse::new(vec![
		geo(1, 0, 0, 50, 50, true),
		geo(2, 60, 100, 50, 50, true),
		geo(3, 300, 30, 50, 50, true),
	]);
	m.ed.select(&[Id(1), Id(2), Id(3)]);
	assert!(m.ed.run(Command::DistributeH));
	assert!(close(m.shape(2).x, 150.0), "gaps evenly spaced");
	assert!(m.ed.run(Command::AlignTop));
	assert!([1, 2, 3].iter().all(|&id| close(m.shape(id).y, 0.0)));
	m.ed.run(Command::Undo);
	assert!(close(m.shape(2).y, 100.0), "one step");
	m.ed.select(&[Id(1), Id(3)]);
	assert!(m.ed.run(Command::AlignRight));
	assert!(close(m.shape(1).x, 300.0));
	m.ed.select(&[Id(1), Id(3)]);
	assert!(!m.ed.can(Command::DistributeV), "distribution needs three");
}

#[test]
fn distributing_shapes_without_bounds_does_nothing() {
	let group = |id: u64| {
		Shape::new(Id(id), ZIndex::n_between(None, None, 100)[id as usize].clone(), Kind::Group)
	};
	let mut m = Mouse::new(vec![group(1), group(2), group(3), geo(4, 0, 0, 10, 10, true)]);
	m.ed.select(&[Id(1), Id(2), Id(3)]);
	assert!(!m.ed.run(Command::DistributeH), "empty groups have no box");
	m.ed.select(&[Id(1), Id(2), Id(4)]);
	assert!(!m.ed.run(Command::DistributeV), "one box is not three");
}

#[test]
fn a_self_parented_group_selects_and_deletes_as_the_document_draws_it() {
	let mut group = Shape::new(Id(1), ZIndex::n_between(None, None, 100)[1].clone(), Kind::Group);
	group.parent = Some(Id(1));
	let mut child = geo(2, 100, 100, 50, 50, true);
	child.parent = Some(Id(1));
	let mut m = Mouse::new(vec![group, child]);
	m.click(120.0, 120.0, NONE);
	assert_eq!(m.selected(), [1], "the child selects its group");
	assert_eq!(m.ed.core.roots(&[Id(1)]), [Id(1)], "the group is its own root");
	m.key(Key::Delete, NONE);
	assert!(!m.has(1) && !m.has(2), "the visible selection goes");
}

#[test]
fn grouping_and_ungrouping_keep_page_placement() {
	let mut a = geo(1, 100, 100, 100, 50, true);
	a.rotation = 0.3;
	let mut m = Mouse::new(vec![a, geo(2, 300, 200, 80, 80, true)]);
	let before = [m.frame(1), m.frame(2)];
	m.ed.select(&[Id(1), Id(2)]);
	assert!(m.ed.run(Command::Group));
	let group = m.ed.selection()[0];
	assert_eq!(m.shape(1).parent, Some(group));
	assert!(rect_close(m.frame(1), before[0]) && rect_close(m.frame(2), before[1]));
	assert!(m.ed.menu().group);
	assert!(m.ed.run(Command::Ungroup));
	assert!(m.ed.doc().shape(group).is_none());
	assert_eq!(m.shape(1).parent, None);
	assert!(rect_close(m.frame(1), before[0]) && rect_close(m.frame(2), before[1]));
	assert_eq!(m.selected(), [1, 2]);
}

fn image_asset() -> Asset {
	let bytes: Arc<[u8]> = Arc::from(&b"not really a png"[..]);
	Asset { id: AssetId::of(&bytes), mime: "image/png".into(), width: 4, height: 2, bytes }
}

#[test]
fn duplicates_and_pastes_remap_bindings_and_carry_assets() {
	let asset = image_asset();
	let mut img = Shape::new(
		Id(3),
		ZIndex::n_between(None, None, 5)[3].clone(),
		Kind::Image(Image { asset: asset.id, w: 40.0, h: 20.0, crop: None }),
	);
	img.x = 600.0;
	let mut m = Mouse::new(vec![
		geo(1, 300, 100, 100, 100, true),
		arrow(2, free(0.0, 150.0), bound(1, DVec2::splat(0.5), false)),
	]);
	m.ed.core.commit(Change {
		ops: vec![Op::PutAsset(asset.clone()), Op::Put(img), Op::Put(m.shape(2).clone())],
	});
	m.ed.select(&[Id(1), Id(2)]);
	assert!(m.ed.run(Command::Duplicate));
	let copies = m.ed.selection().to_vec();
	assert_eq!(copies.len(), 2);
	let copy_arrow = copies
		.iter()
		.find(|&&id| matches!(m.ed.doc().shape(id).unwrap().kind, Kind::Arrow(_)))
		.copied()
		.unwrap();
	let copy_target = copies
		.iter()
		.find(|&&id| id != copy_arrow)
		.copied()
		.unwrap();
	let Kind::Arrow(a) = &m.ed.doc().shape(copy_arrow).unwrap().kind else {
		unreachable!()
	};
	assert_eq!(a.end.bind.map(|b| b.target), Some(copy_target), "internal binding remapped");
	assert!(close(m.ed.doc().shape(copy_target).unwrap().x, 316.0));

	// Copy the arrow alone: its binding is external and dropped.
	m.ed.select(&[Id(2)]);
	let clip = m.ed.copy().unwrap();
	assert!(
		m.ed
			.paste(Paste::Clip(clip.data), Some(DVec2::new(100.0, 500.0)), &mut Mono)
	);
	let pasted = m.ed.selection()[0];
	let Kind::Arrow(a) = &m.ed.doc().shape(pasted).unwrap().kind else {
		unreachable!()
	};
	assert!(a.end.bind.is_none());

	// The image goes with its asset into another document.
	m.ed.select(&[Id(3)]);
	let clip = m.ed.copy().unwrap();
	let mut other = editor(Vec::new());
	assert!(other.paste(Paste::Clip(clip.data), None, &mut Mono));
	let id = other.selection()[0];
	let Kind::Image(i) = &other.doc().shape(id).unwrap().kind else {
		unreachable!()
	};
	assert_eq!(other.doc().asset(i.asset), Some(&asset));
	assert!(other.run(Command::Undo));
	assert!(other.doc().records().shapes().len() == 0, "a paste is one step");
}

#[test]
fn a_pasted_clip_is_sanitized() {
	fn inflate(v: &mut serde_json::Value) {
		match v {
			serde_json::Value::Object(map) => {
				for (k, v) in map.iter_mut() {
					if k == "w" && v.is_number() {
						*v = serde_json::json!(1e20);
					} else {
						inflate(v);
					}
				}
			},
			serde_json::Value::Array(items) => items.iter_mut().for_each(inflate),
			_ => {},
		}
	}
	let mut m = Mouse::new(vec![geo(1, 0, 0, 100, 100, true)]);
	m.ed.select(&[Id(1)]);
	let clip = m.ed.copy().unwrap();
	let mut json: serde_json::Value = serde_json::from_slice(&clip.data).unwrap();
	inflate(&mut json);
	let bytes = serde_json::to_vec(&json).unwrap();
	assert!(m.ed.paste(Paste::Clip(bytes), Some(DVec2::ZERO), &mut Mono));
	let pasted = m.ed.selection()[0];
	let Kind::Geo(g) = &m.ed.doc().shape(pasted).unwrap().kind else {
		unreachable!()
	};
	assert!(g.w <= crate::model::sanitize::MAX_COORD, "clamped: {}", g.w);
}

#[test]
fn a_paste_over_its_visible_original_offsets_and_text_pastes_as_a_box() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.ed.select(&[Id(1)]);
	let clip = m.ed.copy().unwrap();
	assert_eq!(clip.ids, [Id(1)]);
	assert!(rect_close(clip.bounds, m.ed.doc().bounds(Id(1))));
	m.ed.paste(Paste::Clip(clip.data), None, &mut Mono);
	let copy = m.ed.selection()[0];
	assert!(close(m.ed.doc().shape(copy).unwrap().x, 116.0));

	assert!(
		m.ed
			.paste(Paste::Text("hello".into()), Some(DVec2::new(500.0, 400.0)), &mut Mono)
	);
	let id = m.ed.selection()[0];
	let Kind::Text(t) = &m.ed.doc().shape(id).unwrap().kind else {
		unreachable!()
	};
	assert_eq!(t.text, "hello");
	assert!(close(t.w, 5.0 * 18.0 * 0.6));
	assert!(near(m.ed.core.page_frame(id).unwrap().center(), DVec2::new(500.0, 400.0)));

	assert!(m.ed.paste(
		Paste::Pictures(vec![Picture {
			bytes:  vec![1, 2, 3],
			mime:   "image/png".into(),
			width:  4000,
			height: 1000,
			size:   DVec2::new(4000.0, 1000.0),
		}]),
		None,
		&mut Mono,
	));
	let id = m.ed.selection()[0];
	let Kind::Image(i) = &m.ed.doc().shape(id).unwrap().kind else {
		unreachable!()
	};
	assert!(close(i.w, 640.0) && close(i.h, 160.0), "fits half the view");
	assert!(m.ed.doc().asset(i.asset).is_some());
}

#[test]
fn style_inspects_agreement_and_applies_where_it_fits() {
	let ink = Shape::new(
		Id(2),
		ZIndex::n_between(None, None, 3)[2].clone(),
		Kind::Ink(crate::model::Ink {
			pen:        crate::model::Pen::Ink,
			color:      Color::Swatch(Swatch::INK),
			size:       4.0,
			points:     Arc::from([InkPoint { x: 0.0, y: 0.0, pressure: 0.5 }, InkPoint {
				x:        10.0,
				y:        10.0,
				pressure: 0.5,
			}]),
			pressure:   crate::model::Pressure::Real,
			thinning:   0.5,
			smoothing:  0.5,
			streamline: 0.4,
			easing:     crate::model::Easing::Pen,
			nib:        None,
			closed:     false,
			fill:       None,
			fill_style: Default::default(),
		}),
	);
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true), ink]);
	m.ed.select(&[Id(1), Id(2)]);
	let i = m.ed.inspect();
	assert_eq!(i.color, Some(Color::Swatch(Swatch::INK)));
	assert!(i.has.fill && i.has.ink && i.has.text && !i.has.heads);
	m.ed
		.set_style(StyleEdit::Color(Color::Swatch(Swatch::RED)), &mut Mono);
	assert_eq!(m.ed.inspect().color, Some(Color::Swatch(Swatch::RED)));
	assert_eq!(m.ed.style().color, Color::Swatch(Swatch::RED));
	m.ed.set_style(StyleEdit::Fill(None), &mut Mono);
	let Kind::Geo(g) = &m.shape(1).kind else {
		unreachable!()
	};
	assert_eq!(g.fill, None);
	m.ed.run(Command::Undo);
	m.ed.run(Command::Undo);
	assert_eq!(m.ed.inspect().color, Some(Color::Swatch(Swatch::INK)), "each edit is one step");
	// Copy and paste style.
	m.ed.select(&[Id(1)]);
	m.ed.set_style(StyleEdit::Width(6.0), &mut Mono);
	assert!(m.ed.run(Command::CopyStyle));
	assert!(m.ed.menu().style);
	let mut other = geo(5, 500, 500, 10, 10, false);
	other.index = ZIndex::n_between(None, None, 10)[9].clone();
	m.ed.core.commit(Change::from(Op::Put(other)));
	m.ed.select(&[Id(5)]);
	assert!(m.ed.run(Command::PasteStyle));
	assert_eq!(m.ed.inspect().width, Some(6.0));
	// Nothing selected: the tool's defaults.
	m.ed.select(&[]);
	m.ed.run(Command::Tool(Tool::Highlight));
	let i = m.ed.inspect();
	assert!(i.has.ink && !i.has.fill, "the highlighter never fills");
}

#[test]
fn a_fill_style_applies_in_one_step_and_none_takes_the_fill_away() {
	let mut red = geo(1, 0, 0, 100, 100, true);
	if let Kind::Geo(g) = &mut red.kind {
		g.fill = Some(Color::Swatch(Swatch::RED));
	}
	let mut m = Mouse::new(vec![red, geo(2, 200, 0, 100, 100, false)]);
	let fill = |m: &Mouse, id| match &m.shape(id).kind {
		Kind::Geo(g) => (g.fill, g.fill_style),
		_ => unreachable!(),
	};
	m.ed.select(&[Id(1), Id(2)]);
	assert_eq!(m.ed.inspect().fill_style, None, "solid and hollow are mixed");
	m.ed
		.set_style(StyleEdit::FillStyle(Some(FillStyle::Pattern)), &mut Mono);
	assert_eq!(
		fill(&m, 1),
		(Some(Color::Swatch(Swatch::RED)), FillStyle::Pattern),
		"keeps its color"
	);
	assert_eq!(fill(&m, 2), (Some(DEFAULT_FILL), FillStyle::Pattern), "the hollow one gets one");
	assert_eq!(m.ed.inspect().fill_style, Some(Some(FillStyle::Pattern)));
	assert_eq!(m.ed.style().fill_style, FillStyle::Pattern, "new shapes take it");
	m.ed.run(Command::Undo);
	assert_eq!(fill(&m, 1), (Some(Color::Swatch(Swatch::RED)), FillStyle::Solid));
	assert_eq!(fill(&m, 2).0, None, "one undo takes back both");
	m.ed.set_style(StyleEdit::FillStyle(None), &mut Mono);
	assert_eq!((fill(&m, 1).0, fill(&m, 2).0), (None, None));
	assert_eq!(m.ed.inspect().fill_style, Some(None));
	assert!(m.ed.run(Command::Fill(Some(FillStyle::Semi))), "⌥-keys run the same edit");
	assert_eq!(fill(&m, 1), (Some(DEFAULT_FILL), FillStyle::Semi), "picking a style restores one");
	assert_eq!(m.ed.style().fill, Some(DEFAULT_FILL));
}

#[test]
fn the_highlighter_keeps_its_own_color() {
	let mut m = Mouse::new(vec![]);
	m.ed.run(Command::Tool(Tool::Highlight));
	assert_eq!(m.ed.inspect().color, Some(Color::Swatch(Swatch::YELLOW)), "yellow by default");
	m.ed
		.set_style(StyleEdit::Color(Color::Swatch(Swatch::PINK)), &mut Mono);
	m.drag(DVec2::new(100.0, 100.0), DVec2::new(300.0, 120.0), NONE);
	let ink = m.ed.doc().records().shapes().find_map(|s| match &s.kind {
		Kind::Ink(i) => Some(i.clone()),
		_ => None,
	});
	let ink = ink.expect("a highlighter stroke");
	assert_eq!((ink.pen, ink.color), (crate::model::Pen::Highlighter, Color::Swatch(Swatch::PINK)));
	assert_eq!(m.ed.style().color, Color::Swatch(Swatch::INK), "the pen's color is untouched");
	m.ed.run(Command::Tool(Tool::Draw));
	assert_eq!(m.ed.inspect().color, Some(Color::Swatch(Swatch::INK)));
}

#[test]
fn editing_commits_cancels_and_autosizes() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 200, 100, true)]);
	m.double(200.0, 150.0);
	let e = m.ed.editing().expect("editing the label").clone();
	assert_eq!(e.id, Id(1));
	assert!(e.width.is_some() && !e.fresh);
	assert!(m.ed.overlay().hidden.contains(&Id(1)));
	let preview = m.ed.overlay().previews.iter().find(|p| p.shape.id == Id(1));
	assert!(
		matches!(preview.map(|p| &p.shape.kind), Some(Kind::Geo(g)) if g.label.text.is_empty()),
		"the shape draws without the label under the host's editor",
	);
	m.ed.commit_edit("Hello", &mut Mono);
	assert!(m.ed.overlay().hidden.is_empty() && m.ed.overlay().previews.is_empty());
	let Kind::Geo(g) = &m.shape(1).kind else {
		unreachable!()
	};
	assert_eq!(g.label.text, "Hello");
	// Escape ends an edit, changing nothing that was not typed.
	m.double(200.0, 150.0);
	assert!(m.key(Key::Escape, NONE));
	assert!(m.ed.editing().is_none());
	let Kind::Geo(g) = &m.shape(1).kind else {
		unreachable!()
	};
	assert_eq!(g.label.text, "Hello");

	// A double click on empty canvas starts a fresh autosizing text box.
	m.double(600.0, 400.0);
	let e = m.ed.editing().expect("a new text box").clone();
	assert!(e.fresh && e.width.is_none());
	assert!(m.ed.overlay().hidden.contains(&e.id));
	m.ed.commit_edit("abc", &mut Mono);
	assert!(m.ed.overlay().hidden.is_empty());
	let Kind::Text(t) = &m.ed.doc().shape(e.id).unwrap().kind else {
		unreachable!()
	};
	assert!(close(t.w, 3.0 * 18.0 * 0.6) && close(t.h, 18.0 * 1.2));
	m.ed.run(Command::Undo);
	assert!(m.ed.doc().shape(e.id).is_none(), "creation and text are one step");

	// A fresh box escaped or left empty leaves nothing behind.
	let steps = m.ed.core.history.can_undo();
	m.double(600.0, 400.0);
	let id = m.ed.editing().unwrap().id;
	assert!(m.key(Key::Escape, NONE));
	assert!(m.ed.doc().shape(id).is_none());
	m.double(600.0, 400.0);
	let id = m.ed.editing().unwrap().id;
	m.ed.commit_edit("  ", &mut Mono);
	assert!(m.ed.doc().shape(id).is_none());
	assert_eq!(m.ed.core.history.can_undo(), steps);
}

#[test]
fn fixed_width_text_wraps_and_grows() {
	let text = Shape::new(
		Id(1),
		ZIndex::first(),
		Kind::Text(Text {
			text:     "a".into(),
			w:        60.0,
			h:        20.0,
			style:    TextStyle { size: 10.0, ..TextStyle::default() },
			autosize: false,
			bold:     BoldSpans::NONE,
		}),
	);
	let mut m = Mouse::new(vec![text]);
	m.ed.select(&[Id(1)]);
	assert!(m.ed.run(Command::EditText));
	assert_eq!(m.ed.editing().unwrap().width, Some(60.0));
	m.ed.commit_edit("twenty characters!!!", &mut Mono);
	let Kind::Text(t) = &m.shape(1).kind else {
		unreachable!()
	};
	assert!(close(t.w, 60.0) && close(t.h, 24.0), "{} × {}", t.w, t.h);
}

#[test]
fn a_removal_from_elsewhere_ends_a_drag_on_it() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.down(150.0, 150.0, CMD);
	m.to(250.0, 250.0, CMD);
	m.ed.take_changes();
	m.ed.receive(&Change::from(Op::Remove(Id(1))));
	assert!(!m.has(1));
	m.to(300.0, 300.0, CMD);
	m.up(300.0, 300.0, CMD);
	assert!(!m.has(1), "the drag never resurrects it");
	assert!(m.ed.take_changes().is_empty());
	assert!(m.ed.selection().is_empty());
}

#[test]
fn space_pans_and_lets_go_after_a_drag() {
	let mut m = Mouse::new(vec![]);
	assert!(m.key(Key::Space, NONE));
	m.down(400.0, 400.0, NONE);
	m.to(300.0, 300.0, NONE);
	let panned = m.ed.camera().origin;
	assert!(panned.x > 50.0, "space-drag pans: {panned:?}");
	// A8: Space released mid-drag; the hand ends with the drag.
	assert!(m.ed.key_up(&Key::Space, NONE));
	m.up(300.0, 300.0, NONE);
	m.ed.tick(m.t + 1000.0);
	let after = m.ed.camera().origin;
	m.drag(DVec2::new(300.0, 300.0), DVec2::new(200.0, 200.0), NONE);
	assert_eq!(m.ed.camera().origin, after, "the next drag selects instead of panning");
	assert_eq!(m.ed.tool(), Tool::Select);
}

#[test]
fn a_right_click_selects_and_asks_for_the_menu() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	let p = m.event(150.0, 150.0, NONE, 1, Button::Secondary);
	m.ed.pointer_down(&p);
	m.ed.pointer_up(&p);
	assert_eq!(m.selected(), [1]);
	assert_eq!(m.ed.take_requests(), [Request::Menu { at: DVec2::new(150.0, 150.0) }]);
	assert!(m.ed.menu().selected);
}

#[test]
fn creation_tools_hand_back_to_select_unless_locked() {
	let mut m = Mouse::new(vec![]);
	m.ed.run(Command::Tool(Tool::Geo(Form::Rect)));
	m.drag(DVec2::new(100.0, 100.0), DVec2::new(200.0, 200.0), NONE);
	assert_eq!(m.ed.tool(), Tool::Select);
	assert_eq!(m.ed.doc().records().shapes().len(), 1);
	// D10: arrows too.
	m.ed.run(Command::Tool(Tool::Arrow));
	m.drag(DVec2::new(400.0, 400.0), DVec2::new(600.0, 400.0), NONE);
	assert_eq!(m.ed.tool(), Tool::Select);
	// Locked, the tool stays.
	m.ed.run(Command::ToggleToolLock);
	m.ed.run(Command::Tool(Tool::Arrow));
	m.drag(DVec2::new(400.0, 500.0), DVec2::new(600.0, 500.0), NONE);
	assert_eq!(m.ed.tool(), Tool::Arrow);
	assert!(m.ed.tool_locked());
}

#[test]
fn locked_shapes_ignore_the_pointer_until_unlocked() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.ed.select(&[Id(1)]);
	assert!(m.ed.run(Command::ToggleLock));
	assert!(m.selected().is_empty(), "locking lets go of the shape");
	assert!(m.ed.menu().unlockable);
	m.click(150.0, 150.0, NONE);
	assert!(m.selected().is_empty(), "a click passes through a locked shape");
	m.drag(DVec2::new(150.0, 150.0), DVec2::new(250.0, 250.0), CMD);
	assert!(close(m.shape(1).x, 100.0));
	m.ed.select(&[Id(1)]);
	assert!(m.ed.run(Command::ToggleLock));
	assert!(!m.shape(1).locked);
}

#[test]
fn flips_mirror_about_the_selection_center() {
	let mut m = Mouse::new(vec![geo(1, 0, 0, 100, 50, true), geo(2, 200, 0, 100, 50, true)]);
	m.ed.select(&[Id(1), Id(2)]);
	assert!(m.ed.run(Command::FlipH));
	assert!(rect_close(m.frame(1), DRect::new(200.0, 0.0, 100.0, 50.0)));
	assert!(rect_close(m.frame(2), DRect::new(0.0, 0.0, 100.0, 50.0)));
}

#[test]
fn commands_have_default_keys() {
	let key = |c: char, m: Modifiers| Command::from_key(&Key::Char(c), m);
	assert_eq!(key('r', NONE), Some(Command::Tool(Tool::Geo(Form::Rect))));
	assert_eq!(key('q', NONE), Some(Command::ToggleToolLock));
	assert_eq!(key(']', NONE), Some(Command::BringForward));
	assert_eq!(key(']', CMD), Some(Command::BringToFront));
	assert_eq!(key('!', SHIFT), Some(Command::ZoomToFit));
	assert_eq!(key('1', NONE), None, "plain digits stay free");
	assert_eq!(key('z', CMD), Some(Command::Undo));
	if cfg!(target_os = "macos") {
		assert_eq!(key('z', SHIFT_CMD), Some(Command::Redo));
		assert_eq!(Command::Redo.hint().as_deref(), Some("⇧⌘Z"));
	}
	assert!(Command::InsertImage.label().ends_with('…'));
}

#[test]
fn state_reports_the_editor() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.click(150.0, 150.0, NONE);
	let s = m.ed.state();
	assert_eq!(s["tool"], "select");
	assert_eq!(s["selection"][0], Id(1).to_string());
	assert_eq!(s["shapes"], 1);
	assert_eq!(s["camera"]["zoom"], 1.0);
	assert_eq!(s["canUndo"], false);
}

#[test]
fn bindings_resolve_with_geometry_on_creation() {
	// The arrow's end resolves where the binding says on the first commit.
	let mut m = Mouse::new(vec![geo(1, 300, 100, 100, 100, true)]);
	let a = arrow(2, free(0.0, 150.0), bound(1, DVec2::new(0.0, 0.5), true));
	m.ed.core.commit(Change::from(Op::Put(a)));
	let Kind::Arrow(a) = &m.shape(2).kind else {
		unreachable!()
	};
	assert!(near(a.end.point, DVec2::new(300.0, 150.0)));
	assert!(geom::can_bind(m.shape(1)));
}

#[test]
fn dragging_near_the_view_edge_scrolls_after_a_moment() {
	let mut m = Mouse::new(vec![geo(1, 1000, 300, 100, 100, true)]);
	m.down(1050.0, 350.0, CMD);
	m.to(1270.0, 350.0, CMD);
	let x = m.shape(1).x;
	let start = m.t;
	m.ed.tick(start + 16.0);
	m.ed.tick(start + 100.0);
	assert_eq!(m.ed.camera().origin.x, 0.0, "nothing before the delay");
	for i in 1..=30 {
		m.ed.tick(start + 100.0 + f64::from(i) * 16.0);
	}
	assert!(m.ed.camera().origin.x > 10.0, "the view scrolled: {:?}", m.ed.camera().origin);
	assert!(m.shape(1).x > x + 10.0, "the dragged shape stays under the pointer");
	m.up(1270.0, 350.0, CMD);
	let origin = m.ed.camera().origin;
	m.ed.tick(start + 2000.0);
	assert_eq!(m.ed.camera().origin, origin, "scrolling ends with the drag");
}

#[test]
fn resize_cursors_follow_the_selections_rotation() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 200, 100, true)]);
	m.ed.select(&[Id(1)]);
	m.to(300.0, 150.0, NONE);
	assert_eq!(m.ed.cursor(), Cursor::EwResize);
	m.to(300.0, 200.0, NONE);
	assert_eq!(m.ed.cursor(), Cursor::NwseResize);
	let mut turned = m.shape(1).clone();
	turned.rotation = FRAC_PI_2;
	m.ed.core.commit(Change::from(Op::Put(turned)));
	m.ed.select(&[Id(1)]);
	let corners = m.ed.overlay().selection.as_ref().unwrap().corners;
	let right = render::resize_handles(&corners)[5];
	m.to(right.x, right.y, NONE);
	assert_eq!(m.ed.cursor(), Cursor::NsResize, "a quarter turn turns the cursor");
	m.to(700.0, 700.0, NONE);
	assert_eq!(m.ed.cursor(), Cursor::Default);
	// A sixth of a turn: the right edge faces 30° below the x axis, nearer
	// the down-right diagonal than the horizontal.
	let mut turned = m.shape(1).clone();
	turned.rotation = FRAC_PI_2 / 3.0;
	m.ed.core.commit(Change::from(Op::Put(turned)));
	m.ed.select(&[Id(1)]);
	let corners = m.ed.overlay().selection.as_ref().unwrap().corners;
	let right = render::resize_handles(&corners)[5];
	m.to(right.x, right.y, NONE);
	assert_eq!(m.ed.cursor(), Cursor::NwseResize);
}

#[test]
fn the_rotate_cursor_turns_to_its_handle_its_corner_and_the_rotation() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 200, 100, true)]);
	m.ed.select(&[Id(1)]);
	let corners = m.ed.overlay().selection.as_ref().unwrap().corners;
	let dot = render::rotate_handle(&corners);
	m.to(dot.x, dot.y, NONE);
	assert_eq!(m.ed.cursor(), rotate_cursor::at(45), "the handle above faces up");
	m.to(90.0, 90.0, NONE);
	assert_eq!(m.ed.cursor(), rotate_cursor::at(0), "outside the top-left corner");
	m.to(310.0, 90.0, NONE);
	assert_eq!(m.ed.cursor(), rotate_cursor::at(90));
	m.to(310.0, 210.0, NONE);
	assert_eq!(m.ed.cursor(), rotate_cursor::at(180));
	// A quarter turn clockwise about the center (200, 150) from that zone.
	m.down(310.0, 210.0, NONE);
	let center = DVec2::new(200.0, 150.0);
	let from = DVec2::new(110.0, 60.0);
	for i in 1..=6 {
		let p = center + DVec2::from_angle(FRAC_PI_2 * f64::from(i) / 6.0).rotate(from);
		m.to(p.x, p.y, NONE);
	}
	assert_eq!(m.ed.cursor(), rotate_cursor::at(270), "the cursor turns with the drag");
	let end = center + DVec2::from_angle(FRAC_PI_2).rotate(from);
	m.up(end.x, end.y, NONE);
	assert!(close(m.shape(1).rotation, FRAC_PI_2), "{}", m.shape(1).rotation);
	// The zones turn with the box: its top-left corner is now at the top
	// right, where its zone shows the cursor turned a quarter.
	let corners = m.ed.overlay().selection.as_ref().unwrap().corners;
	let zone = corners[0] + (corners[0] - (corners[0] + corners[2]) * 0.5).normalize() * 12.0;
	m.to(zone.x, zone.y, NONE);
	assert_eq!(m.ed.cursor(), rotate_cursor::at(90));
}

#[test]
fn a_finger_or_a_pen_just_outside_a_corner_never_rotates() {
	for device in [PointerType::Touch, PointerType::Pen] {
		let mut ed = editor(vec![geo(1, 100, 100, 200, 100, true)]);
		ed.select(&[Id(1)]);
		let from = DVec2::new(312.0, 212.0);
		stroke(&mut ed, device, from, DVec2::new(140.0, 260.0), 0.0, 0.0);
		let shape = ed.doc().shape(Id(1)).expect("present");
		assert_eq!(shape.rotation, 0.0, "{device:?}");
	}
}

#[test]
fn zoom_commands_fly_the_camera() {
	let mut m = Mouse::new(vec![geo(1, 2000, 2000, 100, 100, true)]);
	assert!(m.ed.run(Command::ZoomToFit));
	assert!(m.ed.moving());
	for i in 1..=60 {
		m.ed.tick(f64::from(i) * 16.0);
	}
	let cam = m.ed.camera();
	assert!(close(cam.zoom, 1.0), "fit-all never zooms past 100%");
	assert!(near(cam.to_view(DVec2::new(2050.0, 2050.0)), DVec2::new(640.0, 400.0)));
	m.ed.select(&[Id(1)]);
	m.ed.run(Command::ZoomToSelection);
	for i in 61..=120 {
		m.ed.tick(f64::from(i) * 16.0);
	}
	assert!(m.ed.camera().zoom > 1.0 && m.ed.camera().zoom <= 4.0);
	m.ed.run(Command::ZoomReset);
	for i in 121..=180 {
		m.ed.tick(f64::from(i) * 16.0);
	}
	assert!(close(m.ed.camera().zoom, 1.0));
	assert!(near(m.ed.camera().to_view(DVec2::new(2050.0, 2050.0)), DVec2::new(640.0, 400.0)));
}

#[test]
fn a_cancelled_pointer_ends_transient_tools() {
	let mut m = Mouse::new(vec![]);
	m.key(Key::Space, NONE);
	m.down(400.0, 400.0, NONE);
	m.to(380.0, 380.0, NONE);
	// A8: the window lost focus mid-pan.
	m.ed.pointer_cancel(1);
	m.ed.tick(m.t + 2000.0);
	let origin = m.ed.camera().origin;
	m.drag(DVec2::new(300.0, 300.0), DVec2::new(200.0, 200.0), NONE);
	assert_eq!(m.ed.camera().origin, origin, "no stuck hand");
	assert!(m.ed.overlay().marquee.is_none());
}

/// Contact `id` of `device` at view (`x`, `y`) at `time`.
fn contact(device: PointerType, id: u32, x: f64, y: f64, time: f64) -> Pointer {
	Pointer {
		id,
		device,
		button: Button::Primary,
		pos: DVec2::new(x, y),
		pressure: 0.5,
		tilt: Vec2::ZERO,
		mods: NONE,
		time,
		clicks: 1,
		primary: id == 1,
		predicted: Vec::new(),
	}
}

/// A contact pressing at `from`, moving to `to` in five steps 16 ms apart
/// and lifting there `rest` ms later.
fn stroke(ed: &mut Editor, device: PointerType, from: DVec2, to: DVec2, start: f64, rest: f64) {
	ed.pointer_down(&contact(device, 1, from.x, from.y, start));
	for i in 1..=5 {
		let p = from.lerp(to, f64::from(i) / 5.0);
		ed.pointer_move(&contact(device, 1, p.x, p.y, start + 16.0 * f64::from(i)));
	}
	ed.pointer_up(&contact(device, 1, to.x, to.y, start + 80.0 + rest));
}

#[test]
fn a_finger_on_empty_canvas_pans_and_held_still_first_draws_a_marquee() {
	let mut ed = editor(vec![geo(1, 400, 300, 100, 80, false)]);
	let page = ed.camera().to_page(DVec2::new(100.0, 100.0));
	stroke(
		&mut ed,
		PointerType::Touch,
		DVec2::new(100.0, 100.0),
		DVec2::new(200.0, 100.0),
		0.0,
		500.0,
	);
	let moved = ed.camera().to_page(DVec2::new(200.0, 100.0));
	assert!(moved.distance(page) < 1e-9, "the page followed the finger: {moved} vs {page}");
	assert!(ed.selection().is_empty() && ed.overlay().marquee.is_none());
	// Held still first, the same kind of drag selects what it covers (the
	// box now shows at view 500, 300).
	let camera = ed.camera();
	let finger = |x, y, t| contact(PointerType::Touch, 1, x, y, t);
	ed.pointer_down(&finger(150.0, 150.0, 1000.0));
	ed.tick(1000.0 + stencil_ui::InputTuning::default().long_press_ms + 10.0);
	ed.pointer_move(&finger(400.0, 300.0, 1600.0));
	ed.pointer_move(&finger(650.0, 450.0, 1616.0));
	assert!(ed.overlay().marquee.is_some());
	ed.pointer_up(&finger(650.0, 450.0, 1632.0));
	assert_eq!(ed.camera(), camera, "a held finger does not pan");
	assert_eq!(ed.selection(), [Id(1)]);
	assert!(ed.take_requests().is_empty(), "a drag after the hold opens no menu");
}

#[test]
fn a_finger_held_still_opens_the_object_menu() {
	let mut ed = editor(vec![geo(1, 100, 100, 100, 80, true)]);
	let finger = |x, y, t| contact(PointerType::Touch, 1, x, y, t);
	// On a shape: selected, and its menu opens while the finger rests.
	ed.pointer_down(&finger(150.0, 140.0, 0.0));
	ed.tick(stencil_ui::InputTuning::default().long_press_ms - 10.0);
	assert!(ed.take_requests().is_empty(), "not yet");
	ed.tick(stencil_ui::InputTuning::default().long_press_ms + 10.0);
	assert_eq!(ed.take_requests(), [Request::Menu { at: DVec2::new(150.0, 140.0) }]);
	assert_eq!(ed.selection(), [Id(1)]);
	ed.pointer_move(&finger(260.0, 140.0, 600.0));
	ed.pointer_up(&finger(260.0, 140.0, 620.0));
	let s = ed.doc().shape(Id(1)).expect("present");
	assert_eq!((s.x, s.y), (100.0, 100.0), "the menu took the press: nothing moved");
	// On empty canvas: the menu opens where the finger lifts.
	ed.pointer_down(&finger(500.0, 500.0, 1000.0));
	ed.tick(1000.0 + stencil_ui::InputTuning::default().long_press_ms + 10.0);
	assert!(ed.take_requests().is_empty());
	ed.pointer_up(&finger(502.0, 500.0, 1700.0));
	assert_eq!(ed.take_requests(), [Request::Menu { at: DVec2::new(502.0, 500.0) }]);
}

#[test]
fn once_a_pen_drew_fingers_select_move_and_pan_whatever_the_tool() {
	let mut ed = editor(vec![geo(1, 100, 100, 100, 80, true)]);
	assert!(ed.run(Command::Tool(Tool::Draw)));
	assert!(!ed.pencil_only());
	stroke(&mut ed, PointerType::Pen, DVec2::new(400.0, 400.0), DVec2::new(500.0, 450.0), 0.0, 0.0);
	assert_eq!(ed.doc().records().shapes().len(), 2, "the pen drew");
	assert!(ed.pencil_only());
	// A finger on the box moves it; the pen keeps its tool.
	stroke(
		&mut ed,
		PointerType::Touch,
		DVec2::new(150.0, 140.0),
		DVec2::new(250.0, 140.0),
		1000.0,
		0.0,
	);
	let s = ed.doc().shape(Id(1)).expect("present");
	assert_eq!((s.x, s.y), (200.0, 100.0));
	assert_eq!(ed.tool(), Tool::Draw);
	// From empty canvas it pans, drawing nothing.
	let origin = ed.camera().origin;
	stroke(
		&mut ed,
		PointerType::Touch,
		DVec2::new(700.0, 600.0),
		DVec2::new(600.0, 600.0),
		2000.0,
		500.0,
	);
	assert_eq!(ed.doc().records().shapes().len(), 2);
	assert!((ed.camera().origin - origin - DVec2::new(100.0, 0.0)).length() < 1e-9);
}

#[test]
fn a_pen_double_tap_types_there_and_dots_side_by_side_stay_ink() {
	let mut ed = editor(vec![]);
	ed.run(Command::Tool(Tool::Draw));
	let tap = |ed: &mut Editor, x: f64, clicks: u32, time: f64| {
		let p = Pointer { clicks, ..contact(PointerType::Pen, 1, x, 300.0, time) };
		ed.pointer_down(&p);
		ed.pointer_up(&Pointer { time: time + 40.0, ..p });
	};
	// A colon: the host counts a double tap, but the dots stand apart.
	tap(&mut ed, 300.0, 1, 0.0);
	tap(&mut ed, 312.0, 2, 150.0);
	assert_eq!(ed.doc().records().shapes().len(), 2, "two dots");
	assert!(ed.editing().is_none());
	// On one spot: the first dot goes and a new text box takes the keys.
	tap(&mut ed, 500.0, 1, 1000.0);
	tap(&mut ed, 502.0, 2, 1150.0);
	let editing = ed.editing().expect("typing").clone();
	assert!(editing.fresh);
	assert_eq!(ed.doc().records().shapes().len(), 3, "the dot made way for the box");
	assert_eq!(ed.tool(), Tool::Draw, "the pen stays in hand");
	ed.commit_edit("hi", &mut Mono);
	assert!(matches!(ed.doc().shape(editing.id).map(|s| &s.kind), Some(Kind::Text(_))));
	assert!(ed.run(Command::Undo));
	assert_eq!(ed.doc().records().shapes().len(), 2, "one undo takes the text, no dot returns");
}

/// A one-line text box `id` reading "note", 100 × 24, its corner at
/// (`x`, `y`).
fn note(id: u64, x: f64, y: f64) -> Shape {
	let text = Text {
		text:     "note".into(),
		w:        100.0,
		h:        24.0,
		style:    TextStyle::default(),
		autosize: false,
		bold:     BoldSpans::NONE,
	};
	let mut s = Shape::new(Id(id), ZIndex::first(), Kind::Text(text));
	s.x = x;
	s.y = y;
	s
}

#[test]
fn marking_tools_move_objects_and_draw_over_ink() {
	let mut sticky = geo(2, 400, 100, 120, 120, true);
	if let Kind::Geo(g) = &mut sticky.kind {
		g.form = Form::Note;
	}
	let mut m = Mouse::new(vec![note(1, 100.0, 100.0), sticky, geo(3, 100, 400, 200, 100, false)]);
	m.ed.run(Command::Tool(Tool::Draw));
	m.to(150.0, 110.0, NONE);
	assert_eq!(m.ed.cursor(), Cursor::Move, "over the text the pen would move it");
	m.drag(DVec2::new(150.0, 110.0), DVec2::new(280.0, 260.0), NONE);
	assert!(close(m.shape(1).x, 230.0) && close(m.shape(1).y, 250.0), "{:?}", m.shape(1));
	m.drag(DVec2::new(460.0, 160.0), DVec2::new(460.0, 360.0), NONE);
	assert!(close(m.shape(2).y, 300.0), "the sticky note moved: {:?}", m.shape(2));
	assert_eq!(m.ed.doc().records().shapes().len(), 3, "no ink");
	assert_eq!(m.ed.tool(), Tool::Draw);
	// Inside a hollow box the pen draws.
	m.drag(DVec2::new(150.0, 430.0), DVec2::new(250.0, 470.0), NONE);
	assert!(close(m.shape(3).x, 100.0));
	assert_eq!(m.ed.doc().records().shapes().len(), 4, "ink");
	m.to(600.0, 500.0, NONE);
	assert_eq!(m.ed.cursor(), Cursor::Crosshair, "off the objects, the pen again");
	m.click(280.0, 260.0, NONE);
	assert_eq!((m.selected(), m.ed.editing()), (vec![1], None), "a click selects the text");
	m.click(280.0, 260.0, NONE);
	assert_eq!(m.ed.editing().map(|e| e.id), Some(Id(1)), "a second click edits it");
	// The press that ends typing only ends it; the next one draws, the box let
	// go.
	m.click(600.0, 500.0, NONE);
	assert!(m.ed.editing().is_none());
	assert_eq!(m.ed.doc().records().shapes().len(), 4, "no dot");
	assert!(m.selected().is_empty());
	m.click(600.0, 500.0, NONE);
	assert_eq!(m.ed.doc().records().shapes().len(), 5, "a dot");
	// Ink is drawn over, never grabbed.
	m.drag(DVec2::new(600.0, 500.0), DVec2::new(700.0, 520.0), NONE);
	assert_eq!(m.ed.doc().records().shapes().len(), 6, "a stroke from the dot");
	// Arrows still start on objects: they attach to them.
	m.ed.run(Command::Tool(Tool::Arrow));
	m.drag(DVec2::new(280.0, 260.0), DVec2::new(450.0, 260.0), NONE);
	assert!(close(m.shape(1).x, 230.0), "the box stayed");
	assert_eq!(m.ed.doc().records().shapes().len(), 7, "an arrow");
}

#[test]
fn a_mouse_wheel_notch_scrolls_forty_px_and_shift_turns_it_sideways() {
	let mut ed = editor(vec![geo(1, 0, 0, 2000, 2000, false)]);
	let settle = |ed: &mut Editor, mut t: f64| {
		while ed.tick(t) {
			t += 8.0;
		}
	};
	let near = |ed: &Editor, x: f64, y: f64| (ed.camera().origin - DVec2::new(x, y)).length() < 1e-9;
	ed.wheel(DVec2::new(300.0, 300.0), DVec2::new(0.0, 40.0), false, NONE, 0.0);
	settle(&mut ed, 0.0);
	assert!(near(&ed, 0.0, 40.0), "{}", ed.camera().origin);
	ed.wheel(DVec2::new(300.0, 300.0), DVec2::new(0.0, 40.0), false, SHIFT, 500.0);
	settle(&mut ed, 500.0);
	assert!(near(&ed, 40.0, 40.0), "{}", ed.camera().origin);
	// ⌥ zooms, as ⌘ and ⌃ do.
	ed.wheel(DVec2::new(300.0, 300.0), DVec2::new(0.0, -40.0), false, ALT, 1000.0);
	settle(&mut ed, 1000.0);
	assert!(ed.camera().zoom > 1.1, "{}", ed.camera().zoom);
}

#[test]
fn a_cancelled_pinch_stops_the_camera() {
	let mut m = Mouse::new(vec![]);
	let touch = |id: u32, x: f64, t: f64| Pointer {
		id,
		device: PointerType::Touch,
		button: Button::Primary,
		pos: DVec2::new(x, 300.0),
		pressure: 0.5,
		tilt: Vec2::ZERO,
		mods: NONE,
		time: t,
		clicks: 1,
		primary: id == 1,
		predicted: Vec::new(),
	};
	m.ed.pointer_down(&touch(1, 300.0, 0.0));
	m.ed.pointer_down(&touch(2, 400.0, 10.0));
	m.ed.pointer_move(&touch(2, 450.0, 20.0));
	m.ed.pointer_move(&touch(2, 500.0, 30.0));
	let zoom = m.ed.camera().zoom;
	assert!(zoom > 1.0, "pinched in");
	m.ed.pointer_cancel(1);
	m.ed.pointer_cancel(2);
	assert!(!m.ed.tick(40.0), "no motion left after the fingers are gone");
	assert_eq!(m.ed.camera().zoom, zoom, "no inertia");
	// A new pinch starts from where the camera is, not stale anchors.
	m.ed.pointer_down(&touch(3, 300.0, 100.0));
	m.ed.pointer_down(&touch(4, 400.0, 110.0));
	m.ed.pointer_move(&touch(4, 400.0, 120.0));
	assert!((m.ed.camera().zoom - zoom).abs() < 1e-9);
}

#[test]
fn autosized_text_refits_on_font_and_look_changes() {
	let text = Shape::new(
		Id(1),
		ZIndex::first(),
		Kind::Text(Text {
			text:     "abcd".into(),
			w:        24.0,
			h:        12.0,
			style:    TextStyle { size: 10.0, align: Align::Center, ..TextStyle::default() },
			autosize: true,
			bold:     BoldSpans::NONE,
		}),
	);
	let mut m = Mouse::new(vec![text]);
	m.ed.select(&[Id(1)]);
	m.ed.set_style(StyleEdit::FontSize(20.0), &mut Mono);
	let s = m.shape(1).clone();
	let Kind::Text(t) = &s.kind else {
		unreachable!()
	};
	assert!(close(t.w, 48.0) && close(t.h, 24.0), "{} × {}", t.w, t.h);
	assert!(close(s.x, -12.0), "centered text keeps its center: x {}", s.x);

	/// Mono, half again as wide in the Mono look.
	struct ByLook;
	impl Measure for ByLook {
		fn measure(&mut self, text: Styled<'_>, look: Look, width: Option<f64>) -> DVec2 {
			let size = Mono.measure(text, look, width);
			if look == Look::Mono {
				DVec2::new(size.x * 1.5, size.y)
			} else {
				size
			}
		}
	}
	assert!(m.ed.run_measured(Command::Look(Look::Mono), &mut ByLook));
	let Kind::Text(t) = &m.shape(1).kind else {
		unreachable!()
	};
	assert!(close(t.w, 72.0), "the look change refits: {}", t.w);
	m.ed.run(Command::Undo);
	assert_eq!(m.ed.doc().meta().look, Look::default(), "back to the look it began in");
	let Kind::Text(t) = &m.shape(1).kind else {
		unreachable!()
	};
	assert!(close(t.w, 48.0), "look and refit undo as one step: {}", t.w);
}

#[test]
fn resizing_snaps_the_moving_edges_to_neighbours() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 200, 100, true), geo(2, 400, 300, 100, 100, true)]);
	m.ed.select(&[Id(1)]);
	// The right edge handle at (300, 150) dragged to 404: the right edge
	// snaps to the neighbour's left edge 400, with a guide; y stays.
	m.down(300.0, 150.0, NONE);
	m.to(404.0, 153.0, NONE);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 300.0, 100.0)), "{:?}", m.frame(1));
	assert_eq!(m.ed.overlay().guides.len(), 1);
	m.up(404.0, 153.0, NONE);
	assert!(m.ed.overlay().guides.is_empty());
	m.ed.run(Command::Undo);
	// The bottom-right corner snaps both axes: bottom 297 → the top 300.
	m.down(300.0, 200.0, NONE);
	m.to(446.0, 297.0, NONE);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 350.0, 200.0)), "{:?}", m.frame(1));
	m.up(446.0, 297.0, NONE);
	m.ed.run(Command::Undo);
	// ⌘ holds snapping off.
	resize(&mut m, 5, DVec2::new(404.0, 150.0), CMD);
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 304.0, 100.0)), "{:?}", m.frame(1));
}

/// A box `form` filling `x, y, w, h`, unlabelled.
fn make_box(form: Form, x: f64, y: f64, w: f64, h: f64) -> Make {
	Make::Geo { form, rect: DRect::new(x, y, w, h), label: String::new() }
}

#[test]
fn a_batch_is_one_undo_step_and_its_arrows_attach_to_what_it_added() {
	let (mut ed, mut mono) = (editor(vec![]), Mono);
	let red = StyleEdit::Color(Color::Swatch(Swatch::RED));
	let arrow = {
		let mut batch = ed.batch(&mut mono);
		let a = batch
			.add(make_box(Form::Rect, 0.0, 0.0, 100.0, 100.0), &[])
			.unwrap();
		let b = batch
			.add(make_box(Form::Ellipse, 300.0, 0.0, 100.0, 100.0), &[red])
			.unwrap();
		let label = String::new();
		batch
			.add(Make::Arrow { from: End::Shape(a), to: End::Shape(b), label }, &[])
			.unwrap()
	};
	let ends = |ed: &Editor| {
		let Kind::Arrow(a) = &ed.doc().shape(arrow).unwrap().kind else {
			unreachable!()
		};
		let m = ed.doc().transform(arrow);
		(m.transform_point2(a.start.point), m.transform_point2(a.end.point))
	};
	let (tail, tip) = ends(&ed);
	// Aimed center to center: the head-less tail on A's outline, the head
	// a few px short of B's.
	assert!((tail.y - 50.0).abs() < 0.5 && (tail.x - 100.0).abs() < 1e-6, "on A: {tail}");
	assert!((tip.y - 50.0).abs() < 0.5 && (292.0..=299.5).contains(&tip.x), "off B: {tip}");
	assert_eq!(ed.style().color, Color::Swatch(Swatch::INK), "new shapes keep their style");
	assert!(ed.run(Command::Undo));
	assert_eq!(ed.doc().records().shapes().len(), 0, "one undo takes the batch back");
	assert!(!ed.can(Command::Undo));
	assert!(ed.run(Command::Redo));
	assert_eq!(ed.doc().records().shapes().len(), 3);
	let entries: Vec<_> = ed.history().undoable().collect();
	assert_eq!(entries.len(), 1);
	let added = entries[0]
		.writes()
		.iter()
		.filter(|w| matches!(w, Write::Shape(None, Some(_))))
		.count();
	assert_eq!(added, 3, "the step lists what it added");
}

#[test]
fn an_abandoned_batch_leaves_nothing_behind() {
	let (mut ed, mut mono) = (editor(vec![geo(1, 0, 0, 100, 100, true)]), Mono);
	let mut batch = ed.batch(&mut mono);
	batch
		.add(make_box(Form::Rect, 200.0, 0.0, 50.0, 50.0), &[])
		.unwrap();
	batch.translate(&[Id(1)], DVec2::new(40.0, 0.0)).unwrap();
	assert_eq!(batch.translate(&[Id(9)], DVec2::X), Err(ScriptError::Missing(Id(9))));
	batch.abandon();
	assert_eq!(ed.doc().records().shapes().len(), 1);
	assert!(close(ed.doc().shape(Id(1)).unwrap().x, 0.0));
	assert!(!ed.can(Command::Undo), "no step is left to undo");
}

#[test]
fn batches_move_resize_and_arrange_by_id_and_leave_the_selection_alone() {
	let mut ed = editor(vec![geo(1, 0, 0, 100, 50, true), geo(2, 200, 0, 100, 50, true)]);
	let mut mono = Mono;
	ed.select(&[Id(2)]);
	let group = {
		let mut batch = ed.batch(&mut mono);
		batch
			.reframe(&[Id(1)], DRect::new(10.0, 20.0, 200.0, 150.0))
			.unwrap();
		batch.translate(&[Id(2)], DVec2::new(0.0, 300.0)).unwrap();
		let made = batch.run(&[Id(1), Id(2)], Command::Group).unwrap();
		assert_eq!(batch.run(&[], Command::Undo), Err(ScriptError::Inapplicable(Command::Undo)));
		made
	};
	let frame = |id| ed.frame(id).unwrap();
	assert!(rect_close(frame(Id(1)), DRect::new(10.0, 20.0, 200.0, 150.0)), "{:?}", frame(Id(1)));
	assert!(rect_close(frame(Id(2)), DRect::new(200.0, 300.0, 100.0, 50.0)), "{:?}", frame(Id(2)));
	let &[group] = group.as_slice() else {
		panic!("one group: {group:?}")
	};
	assert_eq!(ed.doc().parent(Id(1)), Some(group));
	assert_eq!(ed.selection(), [Id(2)], "the user's selection stays");
	// Locked shapes refuse edits until unlocked.
	let mut batch = ed.batch(&mut mono);
	batch.lock(&[group], true).unwrap();
	assert_eq!(batch.translate(&[Id(1)], DVec2::X), Err(ScriptError::Locked(Id(1))));
	batch.lock(&[group], false).unwrap();
	batch.delete(&[group]).unwrap();
	drop(batch);
	assert_eq!(ed.doc().records().shapes().len(), 0, "the group took its shapes along");
	assert!(ed.selection().is_empty());
}

#[test]
fn moving_an_arrow_by_id_lets_go_of_shapes_that_stay() {
	let start = bound(1, DVec2::splat(0.5), false);
	let mut ed = editor(vec![geo(1, 0, 0, 100, 100, true), arrow(2, start, free(300.0, 50.0))]);
	let mut mono = Mono;
	let mut batch = ed.batch(&mut mono);
	batch.translate(&[Id(2)], DVec2::new(0.0, 200.0)).unwrap();
	drop(batch);
	let Kind::Arrow(a) = &ed.doc().shape(Id(2)).unwrap().kind else {
		unreachable!()
	};
	assert!(a.start.bind.is_none(), "the tail let go of the rectangle");
	let tail = ed.doc().transform(Id(2)).transform_point2(a.start.point);
	assert!(tail.y > 150.0, "and moved with the arrow: {tail}");
}

#[test]
fn choosing_the_eraser_lets_go_of_the_selection() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 100, 100, true)]);
	m.click(150.0, 150.0, NONE);
	assert_eq!(m.selected(), vec![1]);
	m.ed.run(Command::Tool(Tool::Eraser));
	assert!(m.selected().is_empty(), "no selection box under the eraser");
	assert!(m.ed.overlay().selection.is_none());
}

/// What the pointer's tip previews, if anything.
fn tip(ed: &Editor) -> Option<TipKind> {
	ed.overlay().tip.map(|t| t.kind)
}

#[test]
fn the_eraser_ring_goes_with_every_tool_switch() {
	let mut m = Mouse::new(vec![]);
	let ink = Some(TipKind::Nib(m.ed.style().color));
	// The toolbar or a key.
	m.ed.run(Command::Tool(Tool::Eraser));
	m.to(300.0, 300.0, NONE);
	assert_eq!(tip(&m.ed), Some(TipKind::Eraser), "the ring follows the hover");
	m.ed.run(Command::Tool(Tool::Draw));
	assert_eq!(tip(&m.ed), None, "no ring after switching tools");
	m.to(310.0, 300.0, NONE);
	assert_eq!(tip(&m.ed), ink, "the pen's nib shows instead");
	// A Pencil double tap, both ways.
	m.ed.pencil(Pencil::DoubleTap);
	assert_eq!(m.ed.tool(), Tool::Eraser);
	assert_eq!(tip(&m.ed), None, "the nib goes with the switch");
	m.to(320.0, 300.0, NONE);
	assert_eq!(tip(&m.ed), Some(TipKind::Eraser));
	m.ed.pencil(Pencil::DoubleTap);
	assert_eq!(tip(&m.ed), None);
	// Leaving the view.
	m.to(330.0, 300.0, NONE);
	assert_eq!(tip(&m.ed), ink);
	m.ed.pointer_leave();
	assert_eq!(tip(&m.ed), None, "nothing hovers outside the view");
	// A cancelled pointer.
	m.to(340.0, 300.0, NONE);
	m.ed.pointer_cancel(1);
	assert_eq!(tip(&m.ed), None);
}

#[test]
fn the_pen_eraser_end_shows_its_ring_only_while_it_erases() {
	let mut m = Mouse::new(vec![]);
	m.ed.run(Command::Tool(Tool::Draw));
	let ink = Some(TipKind::Nib(m.ed.style().color));
	let pen = |m: &mut Mouse, x: f64, button: Button, pressure: f32| Pointer {
		device: PointerType::Pen,
		pressure,
		..m.event(x, 300.0, NONE, 1, button)
	};
	let hover = pen(&mut m, 300.0, Button::Primary, 0.0);
	m.ed.pointer_move(&hover);
	assert_eq!(tip(&m.ed), ink);
	// Flipped over, hovering: the eraser's ring replaces the nib.
	let flipped = pen(&mut m, 305.0, Button::Eraser, 0.0);
	m.ed.pointer_move(&flipped);
	assert_eq!(tip(&m.ed), Some(TipKind::Eraser));
	// Erasing, then lifting: the transient eraser ends and its ring with it.
	let press = pen(&mut m, 310.0, Button::Eraser, 0.5);
	m.ed.pointer_down(&press);
	let drag = pen(&mut m, 330.0, Button::Eraser, 0.5);
	m.ed.pointer_move(&drag);
	assert_eq!(tip(&m.ed), Some(TipKind::Eraser));
	let lift = pen(&mut m, 330.0, Button::Eraser, 0.0);
	m.ed.pointer_up(&lift);
	assert_eq!(tip(&m.ed), None, "no ring once the eraser end lifts");
	assert_eq!(m.ed.tool(), Tool::Draw);
	// Flipped back to the tip: the nib again.
	let back = pen(&mut m, 340.0, Button::Primary, 0.0);
	m.ed.pointer_move(&back);
	assert_eq!(tip(&m.ed), ink);
}

#[test]
fn a_hovering_pen_casts_the_shadow_of_its_instrument() {
	let mut m = Mouse::new(vec![]);
	m.ed.run(Command::Tool(Tool::Draw));
	let pen = |m: &mut Mouse, button: Button, pressure: f32, tilt: Vec2| Pointer {
		device: PointerType::Pen,
		pressure,
		tilt,
		..m.event(300.0, 300.0, NONE, 1, button)
	};
	let cast = |m: &Mouse| m.ed.overlay().shadow.map(|s| s.tool);
	m.to(300.0, 300.0, NONE);
	assert_eq!(cast(&m), None, "a mouse casts none");
	let hover = pen(&mut m, Button::Primary, 0.0, Vec2::new(40.0, 30.0));
	m.ed.pointer_move(&hover);
	let shadow = m.ed.overlay().shadow.expect("a hovering pen casts one");
	assert_eq!(shadow.tool, Instrument::Pen);
	assert!(shadow.lean.x > 0.0 && shadow.lean.y > 0.0, "it leans right and down");
	let press = pen(&mut m, Button::Primary, 0.5, Vec2::new(40.0, 30.0));
	m.ed.pointer_down(&press);
	assert_eq!(cast(&m), None, "none while it touches the paper");
	let lift = pen(&mut m, Button::Primary, 0.0, Vec2::new(40.0, 30.0));
	m.ed.pointer_up(&lift);
	let flipped = pen(&mut m, Button::Eraser, 0.0, Vec2::splat(0.0));
	m.ed.pointer_move(&flipped);
	assert_eq!(cast(&m), Some(Instrument::Eraser), "the eraser end's own");
	for (tool, instrument) in [
		(Tool::Highlight, Some(Instrument::Marker)),
		(Tool::Lasso, Some(Instrument::Pencil)),
		(Tool::Hand, None),
	] {
		m.ed.run(Command::Tool(tool));
		assert_eq!(cast(&m), None, "it goes with the tool switch");
		let hover = pen(&mut m, Button::Primary, 0.0, Vec2::splat(0.0));
		m.ed.pointer_move(&hover);
		assert_eq!(cast(&m), instrument, "{tool:?}");
	}
	m.ed.run(Command::Tool(Tool::Draw));
	let hover = pen(&mut m, Button::Primary, 0.0, Vec2::splat(0.0));
	m.ed.pointer_move(&hover);
	assert_eq!(m.ed.overlay().shadow.map(|s| s.lean), Some(DVec2::ZERO), "upright: no lean");
	m.ed.pointer_leave();
	assert_eq!(cast(&m), None, "nothing hovers outside the view");
}

#[test]
fn the_landing_dot_knows_when_ink_lies_under_it() {
	let mut m = Mouse::new(vec![]);
	m.ed.run(Command::Tool(Tool::Draw));
	m.drag(DVec2::new(100.0, 150.0), DVec2::new(200.0, 150.0), NONE);
	let hover = |m: &mut Mouse, x: f64| {
		let p = Pointer {
			device: PointerType::Pen,
			pressure: 0.0,
			..m.event(x, 150.0, NONE, 1, Button::Primary)
		};
		m.ed.pointer_move(&p);
		m.ed.overlay().inked
	};
	assert!(hover(&mut m, 150.0), "over the ink");
	assert!(!hover(&mut m, 400.0), "over the paper");
	m.ed.pointer_leave();
	assert!(!m.ed.overlay().inked);
}

/// A 200×100 picture of 400×200 pixels with its origin at (100, 100),
/// turned by `rotation`, selected.
fn picture(rotation: f64) -> Mouse {
	let asset = Asset { width: 400, height: 200, ..image_asset() };
	let image = Image { asset: asset.id, w: 200.0, h: 100.0, crop: None };
	let mut shape = Shape::new(Id(1), ZIndex::first(), Kind::Image(image));
	shape.x = 100.0;
	shape.y = 100.0;
	shape.rotation = rotation;
	let snapshot =
		Snapshot { format: FORMAT, shapes: vec![shape], assets: vec![asset], ..Snapshot::default() };
	let mut m = Mouse { ed: Editor::new(snapshot, 7), t: 0.0 };
	m.ed.select(&[Id(1)]);
	m
}

/// [`picture`] in crop mode.
fn cropping(rotation: f64) -> Mouse {
	let mut m = picture(rotation);
	assert!(m.ed.run(Command::Crop));
	assert_eq!(m.ed.cropping(), Some(Id(1)));
	m
}

fn image_of(m: &Mouse) -> Image {
	image_of_shape(m.shape(1))
}

fn image_of_shape(shape: &Shape) -> Image {
	match &shape.kind {
		Kind::Image(i) => i.clone(),
		other => panic!("{other:?}"),
	}
}

/// Where source pixel `px` of the picture lies on the page.
fn pixel_on_page(m: &Mouse, px: DVec2) -> DVec2 {
	let i = image_of(m);
	let c = i
		.crop
		.unwrap_or(Crop { x: 0.0, y: 0.0, w: 400.0, h: 200.0 });
	let local = (px - DVec2::new(c.x, c.y)) * DVec2::new(i.w / c.w, i.h / c.h);
	m.ed.doc().transform(Id(1)).transform_point2(local)
}

/// Source pixels across the picture.
const PIXELS: [DVec2; 3] =
	[DVec2::new(10.0, 10.0), DVec2::new(200.0, 100.0), DVec2::new(390.0, 150.0)];

#[test]
fn a_corner_drag_crops_the_box_while_the_picture_stays_put() {
	let mut m = cropping(0.0);
	let before = PIXELS.map(|p| pixel_on_page(&m, p));
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 170.0), NONE);
	let i = image_of(&m);
	assert!(close(i.w, 150.0) && close(i.h, 70.0), "{i:?}");
	assert_eq!(i.crop, Some(Crop { x: 0.0, y: 0.0, w: 300.0, h: 140.0 }));
	m.drag(DVec2::new(100.0, 100.0), DVec2::new(130.0, 120.0), NONE);
	let i = image_of(&m);
	assert!(near(DVec2::new(m.shape(1).x, m.shape(1).y), DVec2::new(130.0, 120.0)));
	assert!(close(i.w, 120.0) && close(i.h, 50.0), "{i:?}");
	for (p, was) in PIXELS.iter().zip(before) {
		assert!(near(pixel_on_page(&m, *p), was), "pixel {p} moved");
	}
	assert_eq!(m.ed.cropping(), Some(Id(1)), "still cropping");
}

/// The pointer can't crop a locked picture, but its host can: crop mode
/// holds it until the host or the user ends it, then it stays locked.
#[test]
fn the_host_crops_a_picture_it_keeps_locked() {
	let mut m = picture(0.0);
	m.ed.batch(&mut Mono).lock(&[Id(1)], true).expect("locked");
	m.ed.select(&[Id(1)]);
	assert!(!m.ed.run(Command::Crop), "Crop takes no locked picture");
	assert!(m.ed.crop(Id(1)));
	assert_eq!(m.ed.cropping(), Some(Id(1)));
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 170.0), NONE);
	let i = image_of(&m);
	assert!(close(i.w, 150.0) && close(i.h, 70.0), "{i:?}");
	assert!(m.ed.end_crop());
	assert_eq!(m.ed.cropping(), None);
	assert!(m.shape(1).locked, "it stays locked");
	m.ed.run(Command::Undo);
	assert!(image_of(&m).crop.is_none(), "the crop was one step");
}

/// The host's picture stays put: its box reaches past it as far as the
/// camera's frame shows, then a drag in the box moves the box over it, the
/// picture's pixels never moving on the page.
#[test]
fn a_held_box_reaches_past_the_picture_and_moves_over_it() {
	let mut m = picture(0.0);
	let area = DRect::new(0.0, 0.0, 1280.0, 800.0);
	m.ed
		.set_frame(Some(crate::camera::Frame { area, pad: 0.0, max_zoom: 8.0 }));
	assert!(m.ed.crop(Id(1)));
	let before = PIXELS.map(|p| pixel_on_page(&m, p));
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(450.0, 2000.0), NONE);
	let reached = DRect::new(100.0, 100.0, 350.0, 700.0);
	assert!(rect_close(m.frame(1), reached), "to the frame's foot: {:?}", m.frame(1));
	// A press in the box past the picture takes the box.
	m.drag(DVec2::new(400.0, 500.0), DVec2::new(350.0, 440.0), NONE);
	let moved = DRect::new(50.0, 40.0, 350.0, 700.0);
	assert!(rect_close(m.frame(1), moved), "{:?}", m.frame(1));
	for (p, was) in PIXELS.iter().zip(before) {
		assert!(near(pixel_on_page(&m, *p), was), "pixel {p} moved");
	}
}

/// New pixels keep the image's box and crop; another size is refused, and
/// undo puts the old pixels back.
#[test]
fn a_repaint_swaps_the_pixels_in_place() {
	let png = |w: u32, h: u32, c: u8| {
		let mut out = Vec::new();
		stencil_image::encode_png(
			w,
			h,
			&vec![stencil_color::Rgba8::new(c, c, c, 255); (w * h) as usize],
			&mut out,
		)
		.expect("png");
		out
	};
	let mut m = picture(0.0);
	let before = m.shape(1).clone();
	m.ed
		.batch(&mut Mono)
		.repaint(Id(1), png(400, 200, 9))
		.expect("repainted");
	let after = image_of(&m);
	assert_ne!(after.asset, image_of_shape(&before).asset);
	assert!(m.ed.doc().asset(after.asset).is_some(), "its pixels came along");
	assert_eq!((after.w, after.h, after.crop), (200.0, 100.0, None));
	let refused = m.ed.batch(&mut Mono).repaint(Id(1), png(40, 20, 9));
	assert!(matches!(refused, Err(ScriptError::Malformed(_))), "{refused:?}");
	m.ed.run(Command::Undo);
	assert_eq!(m.shape(1), &before);
}

#[test]
fn a_crop_stops_at_the_picture_and_at_its_least_size() {
	let mut m = cropping(0.0);
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(900.0, 900.0), NONE);
	let i = image_of(&m);
	assert!(close(i.w, 200.0) && close(i.h, 100.0) && i.crop.is_none(), "{i:?}");
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(-500.0, -500.0), NONE);
	let i = image_of(&m);
	assert!(close(i.w, crop::MIN_CROP) && close(i.h, crop::MIN_CROP), "{i:?}");
}

#[test]
fn a_pan_moves_the_picture_under_the_box_and_stops_at_its_edges() {
	let mut m = cropping(0.0);
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(200.0, 150.0), NONE);
	let frame = m.frame(1);
	// Toward the bottom right: the picture's top-left corner stops at the box's.
	m.drag(DVec2::new(150.0, 120.0), DVec2::new(650.0, 620.0), NONE);
	assert_eq!(image_of(&m).crop, Some(Crop { x: 0.0, y: 0.0, w: 200.0, h: 100.0 }));
	// Toward the top left: its bottom-right corner stops at the box's.
	m.drag(DVec2::new(150.0, 120.0), DVec2::new(-350.0, -380.0), NONE);
	assert_eq!(image_of(&m).crop, Some(Crop { x: 200.0, y: 100.0, w: 200.0, h: 100.0 }));
	assert!(rect_close(m.frame(1), frame), "the box stays");
	// Back by a quarter: the picture follows the pointer.
	m.drag(DVec2::new(150.0, 120.0), DVec2::new(175.0, 130.0), NONE);
	let c = image_of(&m).crop.expect("cropped");
	assert!(close(c.x, 150.0) && close(c.y, 80.0), "{c:?}");
}

#[test]
fn shift_keeps_the_crop_proportions() {
	let mut m = cropping(0.0);
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 180.0), SHIFT);
	let i = image_of(&m);
	assert!(close(i.w / i.h, 2.0), "{i:?}");
	let c = i.crop.expect("cropped");
	assert!(close(c.w / c.h, 2.0) && close(i.h, 80.0), "{c:?}");
	// From a side, too: the box grows about its middle.
	m.drag(DVec2::new(260.0, 140.0), DVec2::new(230.0, 140.0), SHIFT);
	let i = image_of(&m);
	assert!(close(i.w / i.h, 2.0) && close(i.w, 130.0), "{i:?}");
}

#[test]
fn reset_crop_shows_the_whole_picture_about_the_same_center() {
	let mut m = cropping(0.0);
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 170.0), NONE);
	let center = m.frame(1).center();
	assert!(m.key(Key::Escape, NONE));
	assert!(m.ed.menu().cropped && m.ed.can(Command::ResetCrop));
	assert!(m.ed.run(Command::ResetCrop));
	let i = image_of(&m);
	assert!(i.crop.is_none() && close(i.w, 200.0) && close(i.h, 100.0), "{i:?}");
	assert!(near(m.frame(1).center(), center));
	assert!(!m.ed.can(Command::ResetCrop), "nothing left to reset");
}

#[test]
fn a_cropped_image_resizes_whole_in_proportion() {
	let mut m = cropping(0.0);
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 170.0), NONE);
	assert!(m.key(Key::Escape, NONE));
	let crop = image_of(&m).crop;
	m.drag(DVec2::new(250.0, 170.0), DVec2::new(400.0, 190.0), CMD);
	let i = image_of(&m);
	assert_eq!(i.crop, crop, "the crop is the image's, not the box's");
	assert!(close(i.w / i.h, 150.0 / 70.0) && i.w > 150.0, "{i:?}");
}

#[test]
fn a_crop_session_undoes_as_one_step() {
	let mut m = cropping(0.0);
	let original = m.shape(1).clone();
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 170.0), NONE);
	m.drag(DVec2::new(150.0, 120.0), DVec2::new(160.0, 130.0), NONE);
	m.drag(DVec2::new(100.0, 100.0), DVec2::new(120.0, 110.0), NONE);
	assert!(m.key(Key::Enter, NONE));
	assert_eq!(m.ed.cropping(), None, "Enter leaves crop mode");
	assert!(m.ed.run(Command::Undo));
	assert_eq!(*m.shape(1), original);
	assert!(!m.ed.history().can_undo(), "one step");
}

#[test]
fn escape_cancels_the_crop_drag_then_leaves_crop_mode() {
	let mut m = picture(0.0);
	m.double(200.0, 150.0);
	assert_eq!(m.ed.cropping(), Some(Id(1)), "a double click crops");
	m.drag(DVec2::new(300.0, 200.0), DVec2::new(250.0, 170.0), NONE);
	let cropped = m.shape(1).clone();
	m.down(250.0, 170.0, NONE);
	m.to(220.0, 150.0, NONE);
	assert!(m.key(Key::Escape, NONE));
	assert_eq!(*m.shape(1), cropped, "the drag is undone, the crop before it stays");
	assert_eq!(m.ed.cropping(), Some(Id(1)));
	assert!(m.ed.overlay().selection.is_none() && m.ed.overlay().crop.is_some());
	assert!(m.key(Key::Escape, NONE));
	assert_eq!(m.ed.cropping(), None);
	assert_eq!(m.selected(), [1], "the image stays selected");
	assert!(m.ed.overlay().crop.is_none() && m.ed.overlay().selection.is_some());
}

#[test]
fn a_click_off_the_picture_leaves_crop_mode() {
	let mut m = cropping(0.0);
	m.click(600.0, 600.0, NONE);
	assert_eq!(m.ed.cropping(), None);
	assert!(m.selected().is_empty());
}

#[test]
fn a_turned_image_crops_in_its_own_axes() {
	// A quarter turn clockwise: its local x runs down the page, its bottom
	// right corner sits at (0, 300).
	let mut m = cropping(FRAC_PI_2);
	let before = PIXELS.map(|p| pixel_on_page(&m, p));
	m.drag(DVec2::new(0.0, 300.0), DVec2::new(30.0, 250.0), NONE);
	let i = image_of(&m);
	assert!(close(i.w, 150.0) && close(i.h, 70.0), "{i:?}");
	let c = i.crop.expect("cropped");
	assert!(close(c.w, 300.0) && close(c.h, 140.0) && close(c.x, 0.0) && close(c.y, 0.0), "{c:?}");
	for (p, was) in PIXELS.iter().zip(before) {
		assert!(near(pixel_on_page(&m, *p), was), "pixel {p} moved");
	}
	// A pan along the page's x moves the picture along the image's y: to
	// the right is up the picture, showing more of its bottom.
	m.drag(DVec2::new(50.0, 200.0), DVec2::new(60.0, 200.0), NONE);
	let c = image_of(&m).crop.expect("cropped");
	assert!(close(c.x, 0.0) && close(c.y, 20.0), "{c:?}");
}

/// A box's `(w, h, grown)`.
fn grown(m: &Mouse, id: u64) -> (f64, f64, DVec2) {
	let Kind::Geo(g) = &m.shape(id).kind else {
		unreachable!()
	};
	(g.w, g.h, g.grown)
}

/// Wraps onto five lines in a 160 px box's label at 18 px in [`Mono`].
const LONG: &str = "a label long enough to wrap onto many lines in this box";

#[test]
fn a_label_grows_its_box_as_typed_and_shrinks_back_exactly_as_it_is_deleted() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 160, 100, false)]);
	m.ed.select(&[Id(1)]);
	assert!(m.ed.run(Command::EditText));
	m.ed.edit_text(LONG, &mut Mono);
	let (w, h, by) = grown(&m, 1);
	assert!(w == 160.0 && h > 100.0, "{w} × {h}");
	assert_eq!(by, DVec2::new(0.0, h - 100.0), "the growth is kept");
	m.ed.edit_text("short", &mut Mono);
	assert_eq!(grown(&m, 1), (160.0, 100.0, DVec2::ZERO), "back to its base, exactly");
	m.ed.edit_text(LONG, &mut Mono);
	m.ed.edit_text("", &mut Mono);
	assert_eq!(grown(&m, 1), (160.0, 100.0, DVec2::ZERO), "emptied too");
	assert!(rect_close(m.frame(1), DRect::new(100.0, 100.0, 160.0, 100.0)));
}

#[test]
fn a_resize_keeps_its_size_and_later_edits_grow_from_there() {
	let mut m = Mouse::new(vec![geo(1, 100, 100, 160, 100, false)]);
	m.ed.select(&[Id(1)]);
	assert!(m.ed.run(Command::EditText));
	m.ed.edit_text(LONG, &mut Mono);
	m.ed.commit_edit(LONG, &mut Mono);
	let (_, grown_h, _) = grown(&m, 1);
	// Pulled taller than its label needs: that is its size now.
	resize(&mut m, 6, DVec2::new(180.0, 100.0 + grown_h + 60.0), CMD);
	let (w, h, by) = grown(&m, 1);
	assert!(close(w, 160.0) && close(h, grown_h + 60.0) && by == DVec2::ZERO, "{w} × {h} {by}");
	assert!(m.ed.run(Command::EditText));
	m.ed.edit_text("short", &mut Mono);
	assert!(close(grown(&m, 1).1, grown_h + 60.0), "a short label keeps the resized size");
	// Narrowed past what its label fits: it grows from the new size, and
	// shrinks back to it.
	m.ed.commit_edit("short", &mut Mono);
	resize(&mut m, 6, DVec2::new(180.0, 160.0), CMD);
	assert!(close(grown(&m, 1).1, 60.0));
	assert!(m.ed.run(Command::EditText));
	m.ed.edit_text(LONG, &mut Mono);
	let (_, h, by) = grown(&m, 1);
	assert!(h > 60.0 && close(by.y, h - 60.0), "{h} {by}");
	m.ed.edit_text("", &mut Mono);
	assert!(close(grown(&m, 1).1, 60.0) && grown(&m, 1).2 == DVec2::ZERO);
}

#[test]
fn tab_and_cmd_enter_on_a_note_go_to_its_neighbours() {
	let mut m = Mouse::new(Vec::new());
	// Hosts bind N through the key table, as they bind every tool key.
	m.ed
		.run(Command::from_key(&Key::Char('n'), NONE).expect("N is bound"));
	assert_eq!(m.ed.tool(), Tool::Geo(Form::Note));
	m.click(300.0, 300.0, NONE);
	let first = m.ed.editing().expect("editing the new note").id;
	let at = |m: &Mouse, id: Id| m.ed.core.page_frame(id).expect("shape exists");
	assert!(rect_close(at(&m, first), DRect::new(200.0, 200.0, 200.0, 200.0)));
	// Tab: a new note to the right, typed on at once.
	assert!(m.ed.edit_beside("one", Side::Right, &mut Mono));
	let right = m.ed.editing().expect("editing").id;
	assert_ne!(right, first);
	assert!(rect_close(at(&m, right), DRect::new(420.0, 200.0, 200.0, 200.0)));
	// ⇧Tab back: the first note again, not a new one on top of it.
	assert!(m.ed.edit_beside("two", Side::Left, &mut Mono));
	assert_eq!(m.ed.editing().map(|e| e.id), Some(first));
	assert_eq!(m.ed.doc().paint_order().len(), 2);
	// ⌘⏎: below.
	assert!(m.ed.edit_beside("one", Side::Bottom, &mut Mono));
	let below = m.ed.editing().expect("editing").id;
	assert!(rect_close(at(&m, below), DRect::new(200.0, 420.0, 200.0, 200.0)));
	let label = |m: &Mouse, id: Id| match &m.ed.doc().shape(id).expect("present").kind {
		Kind::Geo(g) => g.label.text.clone(),
		_ => unreachable!(),
	};
	assert_eq!((label(&m, first), label(&m, right)), ("one".to_owned(), "two".to_owned()));
	// Other shapes' edits have no neighbours.
	m.ed.commit_edit("", &mut Mono);
	let mut m = Mouse::new(vec![geo(1, 100, 100, 160, 100, false)]);
	m.ed.select(&[Id(1)]);
	assert!(m.ed.run(Command::EditText));
	assert!(!m.ed.edit_beside("x", Side::Right, &mut Mono));
}
