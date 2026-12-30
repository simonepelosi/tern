//! Drag (or click) out a box shape, and the draft every creation tool
//! draws from the overlay until it commits.

use stencil_math::{DSize, DVec2};
use stencil_ui::{Cursor, Modifiers, PointerType};

use super::{Gesture, Input, select::Select};
use crate::{
	editor::{Core, snap},
	geom::{self, DRect},
	model::{Change, Form, Geo, Id, Kind, Label, Op, Shape, Stroke},
	overlay::{Pill, Preview},
};

/// A click (no drag past this many view px) places a default box.
const CLICK_PX: f64 = 4.0;
/// A finger's click slop, view px (a fingertip wobbles more than a mouse).
const TOUCH_CLICK_PX: f64 = 6.0;
/// The size readout sits this far (view px) below the box.
const PILL_GAP_PX: f64 = 20.0;

/// A shape being created: drawn from the overlay in page space while the
/// gesture runs, committed once when it ends.
#[derive(Clone, Debug)]
pub(super) struct Draft {
	/// Identity, parent, paint order and opacity from [`Core::new_shape`];
	/// its kind is the draft's.
	base:         Shape,
	/// Page position of the local origin.
	pub origin:   DVec2,
	/// Page rotation, radians.
	pub rotation: f64,
}

impl Draft {
	/// A draft of `kind` with its local origin at page point `origin`.
	pub fn new(core: &mut Core, kind: Kind, origin: DVec2) -> Self {
		Self { base: core.new_shape(kind, origin), origin, rotation: 0.0 }
	}

	/// The shape's kind.
	pub const fn kind(&self) -> &Kind {
		&self.base.kind
	}

	/// The shape's kind, to change.
	pub const fn kind_mut(&mut self) -> &mut Kind {
		&mut self.base.kind
	}

	/// The draft as the overlay draws it (on the page).
	pub fn preview(&self, alpha: f32) -> Preview {
		let shape = Shape {
			parent: None,
			x: self.origin.x,
			y: self.origin.y,
			rotation: self.rotation,
			..self.base.clone()
		};
		Preview { shape, alpha }
	}

	/// The shape as it goes into the document (local to its group).
	pub fn shape(&self, core: &Core) -> Shape {
		let local = core
			.parent_transform(self.base.parent)
			.inverse()
			.transform_point2(self.origin);
		Shape {
			x: local.x,
			y: local.y,
			rotation: self.base.rotation + self.rotation,
			..self.base.clone()
		}
	}

	/// Commits the shape as one undo step with `remove` gone, selecting it
	/// when `select`.
	pub fn create(&self, core: &mut Core, remove: Option<Id>, select: bool) -> Id {
		let shape = self.shape(core);
		let id = shape.id;
		let mut ops: Vec<Op> = remove.into_iter().map(Op::Remove).collect();
		ops.push(Op::Put(shape));
		core.mark();
		core.commit(Change { ops });
		if select {
			core.set_selection(vec![id]);
		}
		core.mark();
		id
	}
}

/// The box a click places for `form`, centered on it: a box for the boxy
/// flowchart forms, the regular proportions for the symmetric ones, a tall
/// narrow one for brackets and braces.
fn default_size(form: Form) -> DVec2 {
	let (w, h) = match form {
		Form::Rect | Form::Parallelogram | Form::Pill => (160.0, 100.0),
		Form::Cylinder => (120.0, 160.0),
		Form::Bracket | Form::Brace => (40.0, 160.0),
		_ => (160.0, (160.0 / aspect(form)).round()),
	};
	DVec2::new(w, h)
}

/// The width over height Shift holds `form` to: its perfect proportion, or
/// a square box.
fn aspect(form: Form) -> f64 {
	geom::perfect_aspect(form).unwrap_or(1.0)
}

/// The outline stroke new shapes take.
pub(super) const fn stroke(core: &Core) -> Stroke {
	Stroke { color: core.style.color, width: core.style.width, dash: core.style.dash }
}

/// A box being dragged out.
#[derive(Debug)]
struct Drag {
	/// The shape.
	draft:   Draft,
	/// Where the drag began (page).
	start:   DVec2,
	/// The width over height Shift holds it to.
	aspect:  f64,
	/// The frames its dragged edges snap to (page).
	targets: Vec<DRect>,
}

impl Drag {
	/// Sizes the draft to the drag to `p`: shift gives it its perfect
	/// proportion, ⌥ grows it from the start as its center, and the edges
	/// following the pointer snap to nearby shapes' edges and centers (⌘ or
	/// Ctrl drags freely).
	fn update(&mut self, core: &mut Core, p: DVec2, mods: Modifiers) {
		let (start, aspect) = (self.start, self.aspect);
		let mut b = drag_box(start, p, mods, aspect);
		core.overlay.guides.clear();
		if !mods.primary && !mods.secondary && !self.targets.is_empty() {
			let d = p - start;
			// Held to its proportion, only the side reaching further follows
			// the pointer.
			let leads = |x: bool| !mods.shift || (d.x.abs() >= d.y.abs() * aspect) == x;
			let follow = |x: bool| -> snap::Follow {
				let ahead = if x { d.x >= 0.0 } else { d.y >= 0.0 };
				leads(x).then_some(match (mods.alt, ahead) {
					(false, true) => (0.0, 1.0),
					(false, false) => (1.0, 0.0),
					(true, true) => (-1.0, 1.0),
					(true, false) => (1.0, -1.0),
				})
			};
			let threshold = snap::THRESHOLD / core.camera.zoom;
			let s = snap::snap_edges(b, &self.targets, threshold, [follow(true), follow(false)]);
			if s.delta != DVec2::ZERO {
				b = drag_box(start, p + s.delta, mods, aspect);
			}
			core.overlay.guides = s.guides;
		}
		let draft = &mut self.draft;
		draft.origin = b.origin();
		if let Kind::Geo(geo) = draft.kind_mut() {
			geo.w = b.w.max(1.0);
			geo.h = b.h.max(1.0);
		}
		core.overlay.previews = vec![draft.preview(1.0)];
		let below = core.camera.to_view(DVec2::new(b.center().x, b.max().y));
		core.overlay.pill = Some(Pill {
			text: format!("{} × {}", b.w.max(1.0).round(), b.h.max(1.0).round()),
			at:   below + DVec2::new(0.0, PILL_GAP_PX),
		});
	}
}

/// Drag (or click) out a box shape.
#[derive(Debug)]
pub struct GeoTool {
	form:    Form,
	drag:    Option<Drag>,
	created: bool,
}

impl GeoTool {
	/// The tool.
	pub const fn new(form: crate::model::Form) -> Self {
		Self { form, drag: None, created: false }
	}

	fn clear(core: &mut Core) {
		core.overlay.previews.clear();
		core.overlay.guides.clear();
		core.overlay.pill = None;
	}
}

/// The box a drag from `start` to `p` spans: shift holds it to `aspect`
/// (width over height) reaching the pointer's farther axis, ⌥ centers it on
/// `start`.
fn drag_box(start: DVec2, p: DVec2, mods: Modifiers, aspect: f64) -> DRect {
	let mut d = p - start;
	if mods.shift {
		let w = d.x.abs().max(d.y.abs() * aspect);
		d = DVec2::new(w.copysign(d.x), (w / aspect).copysign(d.y));
	}
	if mods.alt {
		let half = d.abs();
		DRect::from_center_size(start, DSize::from(half * 2.0))
	} else {
		DRect::from_corners(start, start + d)
	}
}

impl Gesture for GeoTool {
	fn down(&mut self, core: &mut Core, input: Input<'_>) {
		let geo = Geo {
			form:       self.form,
			w:          1.0,
			h:          1.0,
			stroke:     stroke(core),
			fill:       core.style.fill.filter(|_| !self.form.is_open()),
			label:      Label::new(String::new(), core.style.text),
			fill_style: core.style.fill_style,
			grown:      DVec2::ZERO,
		};
		let draft = Draft::new(core, Kind::Geo(geo), input.page);
		let at = DRect::from_origin_size(input.page, DSize::ZERO);
		let targets = Select::targets(core, at, &[]);
		let mut drag = Drag { draft, start: input.page, aspect: aspect(self.form), targets };
		drag.update(core, input.page, input.pointer.mods);
		self.drag = Some(drag);
	}

	fn moved(&mut self, core: &mut Core, input: Input<'_>) {
		if let Some(drag) = &mut self.drag {
			drag.update(core, input.page, input.pointer.mods);
		}
	}

	fn up(&mut self, core: &mut Core, input: Input<'_>) {
		let Some(mut drag) = self.drag.take() else {
			return;
		};
		let start = drag.start;
		let travel = (input.page - start).abs() * core.camera.zoom;
		let slop = if input.pointer.device == PointerType::Touch {
			TOUCH_CLICK_PX
		} else {
			CLICK_PX
		};
		if travel.x < slop && travel.y < slop {
			let size = default_size(self.form);
			drag.draft.origin = start - size * 0.5;
			if let Kind::Geo(geo) = drag.draft.kind_mut() {
				geo.w = size.x;
				geo.h = size.y;
			}
		} else {
			drag.update(core, input.page, input.pointer.mods);
		}
		Self::clear(core);
		drag.draft.create(core, None, true);
		self.created = true;
	}

	fn cancel(&mut self, core: &mut Core) {
		if self.drag.take().is_some() {
			Self::clear(core);
		}
	}

	fn finish(&mut self, core: &mut Core) {
		let Some(drag) = self.drag.take() else {
			return;
		};
		Self::clear(core);
		drag.draft.create(core, None, true);
		self.created = true;
	}

	fn busy(&self) -> bool {
		self.drag.is_some()
	}

	fn created(&mut self) -> bool {
		std::mem::take(&mut self.created)
	}

	fn cursor(&self, _core: &Core) -> Cursor {
		Cursor::Crosshair
	}
}

#[cfg(test)]
pub(super) mod tests {
	use super::*;
	use crate::{
		editor::{Pointer, tools::route::pointer},
		model::Snapshot,
	};

	/// A core over an empty document.
	pub fn core() -> Core {
		Core::new(Snapshot::default(), 7)
	}

	/// A mouse event at view point (`x`, `y`) at `time`.
	pub fn mouse(x: f64, y: f64, time: f64) -> Pointer {
		pointer(PointerType::Mouse, 0, x, y, time)
	}

	/// Feeds `p` to `gesture` as `phase` (`d`own, `m`ove, `u`p).
	pub fn feed(gesture: &mut dyn Gesture, core: &mut Core, phase: char, p: &Pointer) {
		core.now = p.time;
		let input = Input { pointer: p, page: core.page(p.pos) };
		match phase {
			'd' => gesture.down(core, input),
			'm' => gesture.moved(core, input),
			'u' => gesture.up(core, input),
			_ => unreachable!("phase {phase}"),
		}
	}

	/// Presses at the first point, moves through the rest, releases at the
	/// last.
	pub fn drag(gesture: &mut dyn Gesture, core: &mut Core, points: &[Pointer]) {
		let (first, rest) = points.split_first().expect("a press");
		feed(gesture, core, 'd', first);
		for p in rest {
			feed(gesture, core, 'm', p);
		}
		feed(gesture, core, 'u', points.last().expect("a release"));
	}

	/// The document's only shape.
	pub fn only(core: &Core) -> Shape {
		let shapes = core.doc.snapshot().shapes;
		assert_eq!(shapes.len(), 1, "one shape: {shapes:?}");
		shapes.into_iter().next().expect("a shape")
	}

	fn geo(shape: &Shape) -> (DRect, &Geo) {
		let Kind::Geo(g) = &shape.kind else {
			panic!("a geo, got {:?}", shape.kind)
		};
		(
			DRect::from_corners(
				DVec2::new(shape.x, shape.y),
				DVec2::new(shape.x + g.w, shape.y + g.h),
			),
			g,
		)
	}

	fn with(mods: Modifiers, p: Pointer) -> Pointer {
		Pointer { mods, ..p }
	}

	#[test]
	fn a_drag_creates_one_selected_box_in_one_step() {
		let mut core = core();
		let mut tool = GeoTool::new(Form::Ellipse);
		feed(&mut tool, &mut core, 'd', &mouse(100.0, 100.0, 0.0));
		feed(&mut tool, &mut core, 'm', &mouse(180.0, 140.0, 10.0));
		assert!(core.doc.snapshot().shapes.is_empty(), "nothing committed mid-drag");
		assert_eq!(core.overlay.previews.len(), 1);
		assert_eq!(core.overlay.pill.as_ref().map(|p| p.text.as_str()), Some("80 × 40"));
		feed(&mut tool, &mut core, 'm', &mouse(300.0, 50.0, 20.0));
		feed(&mut tool, &mut core, 'u', &mouse(300.0, 50.0, 30.0));
		let shape = only(&core);
		let (b, g) = geo(&shape);
		assert_eq!(b, DRect::new(100.0, 50.0, 200.0, 50.0), "dragging up-right flips the corner");
		assert_eq!(g.form, Form::Ellipse);
		assert_eq!(g.stroke, stroke(&core));
		assert_eq!(core.selection, vec![shape.id]);
		assert!(tool.created() && !tool.created(), "created reads once");
		assert!(core.overlay.previews.is_empty() && core.overlay.pill.is_none());
		assert_eq!(core.outbox.len(), 1, "one change");
		core.bail();
		assert_eq!(core.doc.snapshot().shapes.len(), 1, "sealed into its own step");
	}

	#[test]
	fn a_click_places_the_default_box_centered() {
		let mut core = core();
		core.camera.zoom = 2.0;
		let mut tool = GeoTool::new(Form::Rect);
		// 3 view px is a click at any zoom.
		drag(&mut tool, &mut core, &[mouse(200.0, 200.0, 0.0), mouse(203.0, 202.0, 10.0)]);
		let (b, _) = geo(&only(&core));
		assert_eq!(b.center(), DVec2::new(100.0, 100.0));
		assert_eq!((b.w, b.h), (160.0, 100.0));
	}

	#[test]
	fn a_click_places_each_form_in_its_own_proportions() {
		for (form, size) in [
			(Form::Ellipse, (160.0, 160.0)),
			(Form::Triangle, (160.0, 139.0)),
			(Form::Brace, (40.0, 160.0)),
		] {
			let mut core = core();
			let mut tool = GeoTool::new(form);
			drag(&mut tool, &mut core, &[mouse(300.0, 300.0, 0.0), mouse(300.0, 300.0, 10.0)]);
			let (b, _) = geo(&only(&core));
			assert_eq!((b.w, b.h), size, "{form:?}");
			assert_eq!(b.center(), DVec2::new(300.0, 300.0), "{form:?}");
		}
	}

	#[test]
	fn a_finger_wobble_is_still_a_tap_but_the_mouse_drags() {
		let finger = |x, y, t| pointer(PointerType::Touch, 1, x, y, t);
		let mut core = core();
		let mut tool = GeoTool::new(Form::Rect);
		drag(&mut tool, &mut core, &[finger(100.0, 100.0, 0.0), finger(105.0, 104.0, 10.0)]);
		assert_eq!(geo(&only(&core)).0.w, 160.0, "5 px under a finger places the default box");

		let mut core = self::core();
		drag(&mut tool, &mut core, &[mouse(100.0, 100.0, 0.0), mouse(105.0, 104.0, 10.0)]);
		assert_eq!(geo(&only(&core)).0, DRect::new(100.0, 100.0, 5.0, 4.0));
	}

	#[test]
	fn dragged_edges_snap_to_nearby_shapes_unless_command_is_held() {
		let neighbour = |core: &mut Core| {
			let kind = Kind::Geo(Geo {
				form:       Form::Rect,
				w:          100.0,
				h:          100.0,
				stroke:     stroke(core),
				fill:       None,
				label:      Label::default(),
				fill_style: Default::default(),
				grown:      DVec2::ZERO,
			});
			let shape = Shape { x: 300.0, y: 0.0, ..core.new_shape(kind, DVec2::ZERO) };
			core.commit(Change::from(Op::Put(shape)));
			core.mark();
		};
		let created = |core: &Core| {
			core
				.doc
				.snapshot()
				.shapes
				.into_iter()
				.find_map(|s| (s.x < 300.0).then(|| geo(&s).0))
				.expect("the new box")
		};
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		for (mods, w) in [(Modifiers::default(), 200.0), (cmd, 195.0)] {
			let mut core = core();
			neighbour(&mut core);
			let mut tool = GeoTool::new(Form::Rect);
			feed(&mut tool, &mut core, 'd', &mouse(100.0, 160.0, 0.0));
			feed(&mut tool, &mut core, 'm', &with(mods, mouse(295.0, 230.0, 10.0)));
			assert_eq!(core.overlay.guides.is_empty(), mods.primary, "{mods:?}");
			feed(&mut tool, &mut core, 'u', &with(mods, mouse(295.0, 230.0, 20.0)));
			assert_eq!(created(&core), DRect::new(100.0, 160.0, w, 70.0), "{mods:?}");
			assert!(core.overlay.guides.is_empty(), "guides go with the drag");
		}
	}

	#[test]
	fn shift_squares_and_alt_grows_from_the_center() {
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		let alt = Modifiers { alt: true, ..Modifiers::default() };
		let both = Modifiers { shift: true, alt: true, ..Modifiers::default() };
		for (mods, expected) in [
			(shift, DRect::new(100.0, 40.0, 60.0, 60.0)),
			(alt, DRect::new(40.0, 80.0, 120.0, 40.0)),
			(both, DRect::new(40.0, 40.0, 120.0, 120.0)),
		] {
			let mut core = core();
			let mut tool = GeoTool::new(Form::Rect);
			drag(&mut tool, &mut core, &[
				mouse(100.0, 100.0, 0.0),
				with(mods, mouse(160.0, 80.0, 10.0)),
			]);
			assert_eq!(geo(&only(&core)).0, expected, "{mods:?}");
		}
	}

	#[test]
	fn shift_holds_regular_forms_to_their_perfect_proportion() {
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		let mut core = core();
		let mut tool = GeoTool::new(Form::Triangle);
		drag(&mut tool, &mut core, &[mouse(100.0, 100.0, 0.0), with(shift, mouse(130.0, 0.0, 10.0))]);
		let (b, _) = geo(&only(&core));
		let h = 100.0;
		let w = h * 2.0 / 3.0_f64.sqrt();
		assert!((b.w - w).abs() < 1e-9 && (b.h - h).abs() < 1e-9, "equilateral: {b:?}");
		assert_eq!((b.x, b.max().y), (100.0, 100.0), "grown from the press toward the pointer");
	}

	#[test]
	fn cancel_leaves_nothing() {
		let mut core = core();
		let mut tool = GeoTool::new(Form::Rect);
		feed(&mut tool, &mut core, 'd', &mouse(10.0, 10.0, 0.0));
		feed(&mut tool, &mut core, 'm', &mouse(90.0, 90.0, 10.0));
		tool.cancel(&mut core);
		assert!(!tool.busy() && !tool.created());
		assert!(core.doc.snapshot().shapes.is_empty() && core.outbox.is_empty());
		assert!(core.overlay.previews.is_empty());
	}
}
