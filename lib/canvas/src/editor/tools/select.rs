//! Select, move, resize, rotate, marquee and lasso, edit on double click.
//!
//! A press decides what a drag past the threshold will do, in this order:
//! an arrow or line end, a line's point or the add handle between two (which
//! inserts a point there), an arrow's bend handle or its label (which slides
//! along it), a resize or rotate handle, a mouse's rotate zone outside a
//! corner, a shape (locked ones are skipped; an unentered group's children
//! select the group), the inside of the selection box (moves the whole
//! selection), empty canvas (marquee, or a lasso with ⌥).
//!
//! A click that never drags selects. Shift toggles at the current group
//! level; Ctrl (⌘ on Apple) toggles the shape itself inside its group.
//! With Ctrl (⌘ on Apple) held, a second click toggles again instead of
//! editing text, cropping an image or removing a line point.
//!
//! A plain click on a selected group enters it and selects the child there.
//! Clicking a selected text box edits it. Clicking off the shapes selects
//! the smallest hollow shape around the click or else clears the selection
//! and leaves the entered group. A double click on a line's point removes
//! it. A double click on an image crops it; in crop mode presses work the
//! crop box and the picture instead ([`crate::editor::crop`]).
//!
//! A mouse also rotates from just outside the box's corners, as in tldraw:
//! the rotate cursor shows there, turned to the corner and the box.
//!
//! Resizing keeps the proportions with Shift, and always for text, images
//! and shapes turned off the box's axes; ⌥ resizes about the center. Text
//! scales its font with the box, but a lone text box's side handles
//! rewrap it (the host refits its height, [`Core::refit`]); a double click
//! there autosizes it again. Small boxes show fewer handles
//! ([`crate::overlay::Selection::handles`]); fingers reach them from
//! further.
//!
//! The lasso tool is the same gesture made for a pen: a drag anywhere off
//! the selection (over unselected shapes too) draws a lasso, which captures
//! the shapes it mostly encloses as it goes; a drag on the selection moves
//! it; double clicks make nothing.
//!
//! A finger works the select tool as on Apple's touch canvases: a drag
//! from empty canvas moves the page (a marquee needs the finger held still
//! there first for the host's long press,
//! [`InputTuning::long_press_ms`](stencil_ui::InputTuning::long_press_ms));
//! held still on a shape it opens the object menu (on empty canvas, once it
//! lifts). Fingers drag past the host's touch slop
//! ([`InputTuning::touch_slop`](stencil_ui::InputTuning::touch_slop)), not
//! the mouse's few px. Both come from [`Core::tuning`].

use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, PI};

use stencil_hash::HashMap;
use stencil_math::{DAffine2, DVec2};
use stencil_ui::{Cursor, Key, Modifiers, PointerType};

use super::{
	Gesture, Input,
	arrow::{Grip, HandleDrag, moved_bind},
};
use crate::{
	editor::{
		Core, Request, clipboard, crop,
		note::{self, Side},
		rotate_cursor,
		snap::{self, Snap},
		transform::{self, MIN_EXTENT},
	},
	geom::{self, DRect, Skeleton, flatten::Region},
	model::{Bind, Change, Id, Kind, Op, Shape},
	overlay::Pill,
	render::{
		ADD_RADIUS, BEND_RADIUS, CLONE_RADIUS, DOT_HIT, END_RADIUS, HANDLE, ROTATE_RADIUS,
		clone_handles, resize_handles, rotate_handle,
	},
};

/// How far a press moves before it drags, view px.
const DRAG: f64 = 4.0;
/// The rotate zone outside each corner of the selection box reaches this
/// far out along both of the box's axes, view px (tldraw's, about 15).
const ROTATE_ZONE: f64 = 16.0;
/// How near the middle of its arrow a dragged label snaps there, view px
/// (tldraw's `labelCenterSnapDistance`).
const LABEL_SNAP: f64 = 10.0;
/// Rotation snap step with Shift.
const ROTATE_STEP: f64 = PI / 12.0;
/// Edge scrolling: the band along the view's edges, view px.
const EDGE_BAND: f64 = 32.0;
/// Edge scrolling engages after the pointer rests in the band this long.
const EDGE_DELAY: f64 = 120.0;
/// …and ramps to full speed over this long.
const EDGE_EASE: f64 = 200.0;
/// Full edge-scroll speed, view px per second.
const EDGE_SPEED: f64 = 960.0;
/// Extra reach around drawn handles, view px.
const SLOP: f64 = 4.0;
/// …for a finger, which lands about a fingertip's width from where it
/// aims (tldraw's coarse pointers reach about this far too).
const FINGER_SLOP: f64 = 14.0;
/// A lasso's smoothed loop is sampled about this far apart, view px.
const LASSO_STEP: f64 = 2.0;
/// A lasso tests its smoothed loop less the vertices that stray from it by
/// under this, view px.
const LASSO_SIMPLIFY: f64 = 0.5;
/// The resize handles' positions in the box (corners clockwise from the
/// top-left, then the top, right, bottom and left edges' middles).
pub(in crate::editor) const HANDLE_UV: [DVec2; 8] = [
	DVec2::new(0.0, 0.0),
	DVec2::new(1.0, 0.0),
	DVec2::new(1.0, 1.0),
	DVec2::new(0.0, 1.0),
	DVec2::new(0.5, 0.0),
	DVec2::new(1.0, 0.5),
	DVec2::new(0.5, 1.0),
	DVec2::new(0.0, 0.5),
];

/// A selection handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handle {
	/// Resize handle `0..8` ([`HANDLE_UV`]).
	Resize(usize),
	/// The rotate handle.
	Rotate,
	/// The unseen rotate zone just outside corner `0..4` ([`HANDLE_UV`]),
	/// which only a mouse reaches.
	Corner(usize),
	/// An arrow or line end: 0 start, 1 end.
	End(usize),
	/// An arrow's bend.
	Bend,
	/// A line's point between its ends, by index among them.
	Vertex(usize),
	/// The "add" handle in the middle of a line's span `i` (from point `i`
	/// to `i + 1`): dragging it inserts a point there.
	Add(usize),
	/// A selected arrow's label, which slides along it.
	Label,
	/// A lone note's `+` beside its edge ([`Side::ALL`] index): a click
	/// goes to the note next to it, a drag pulls out a new one.
	Clone(usize),
}

/// What a press landed on.
#[derive(Clone, Copy, Debug)]
enum Press {
	/// A handle of the selection.
	Handle(Handle),
	/// A shape, and what a click on it does.
	Shape { id: Id, click: Click },
	/// Inside the selection's box, off its shapes.
	Area,
	/// Empty canvas; ⌥ draws a lasso.
	Empty { lasso: bool },
	/// A crop handle or the picture, in crop mode.
	Crop(crop::Grip),
}

/// What a click (a press that never drags) on a shape does once it lifts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Click {
	/// Nothing more: the press selected it.
	Keep,
	/// Toggles it on release, so a drag can still move the selection.
	Toggle,
	/// Selects it alone (it was one of several).
	Narrow,
	/// Enters the selected group pressed and selects its child here.
	Enter(Id),
	/// Edits the text box (it was the only selection).
	Edit,
}

/// Translating the selection.
#[derive(Debug)]
struct Translate {
	start:     DVec2,
	originals: Vec<Shape>,
	/// Arrow ends to detach: bound to shapes that stay.
	detach:    Vec<(Id, [bool; 2])>,
	/// What the move writes, as it was: put back when ⌥ turns it into a
	/// copy.
	restore:   Vec<Shape>,
	/// ⌥ copied the selection: the shapes it copied, which stay.
	copied:    Option<Vec<Id>>,
	frame:     Option<DRect>,
	targets:   Vec<DRect>,
}

/// Resizing the selection by a handle.
#[derive(Debug)]
struct Resize {
	handle:    usize,
	corners:   [DVec2; 4],
	/// The leaves with their page transforms at the start.
	originals: Vec<(Shape, DAffine2)>,
	/// Text scales its font with the box; else (a lone text box's side
	/// handle) it rewraps at the new width.
	fonts:     bool,
	/// The box keeps its proportions whatever the modifiers: it holds text
	/// or an image (which never deform), or shapes turned off its axes
	/// (which would shear).
	lock:      bool,
	/// The text boxes among the leaves, refitted to their text after each
	/// step ([`Core::refit`]).
	texts:     Vec<Id>,
	/// Handle point minus the press point, page.
	grab:      DVec2,
	/// Boxes the moving edges snap to (none when the box is rotated).
	targets:   Vec<DRect>,
}

/// Rotating the selection.
#[derive(Debug)]
struct Rotate {
	pivot:     DVec2,
	from:      f64,
	/// The single shape's page rotation at the start (0 for several).
	base:      f64,
	single:    bool,
	originals: Vec<Shape>,
	/// The rotate cursor's turn at the start ([`rotate_pose`]), which the
	/// rotation turns on.
	pose:      f64,
	/// The rotation applied so far.
	turned:    f64,
}

/// Dragging an arrow or line end, a line's point, or an arrow's bend.
#[derive(Debug)]
struct EndDrag {
	handle: Handle,
	drag:   HandleDrag,
}

/// Sliding an arrow's label along its route (tldraw's
/// `PointingArrowLabel`).
#[derive(Debug)]
struct LabelDrag {
	original: Shape,
	/// The label's center minus the press, local: the label keeps where
	/// it was grabbed under the pointer.
	grab:     DVec2,
}

/// The gesture's state.
#[derive(Debug, Default)]
enum State {
	#[default]
	Idle,
	/// Pressed, not yet dragging.
	Pointing {
		at:      DVec2,
		page:    DVec2,
		press:   Press,
		/// Ctrl (⌘ on Apple) held at press, not the live drag modifier.
		primary: bool,
	},
	/// A finger moving the page (it pressed empty canvas).
	Pan,
	Translate(Translate),
	Resize(Resize),
	Rotate(Rotate),
	Marquee {
		start: DVec2,
		base:  Vec<Id>,
		brush: Brush,
	},
	Lasso {
		points: Vec<DVec2>,
		base:   Vec<Id>,
		brush:  Brush,
	},
	End(Box<EndDrag>),
	/// Sliding an arrow's label along it.
	Label(LabelDrag),
	/// Resizing an image's crop or moving its picture, in crop mode.
	Crop(crop::Drag),
}

/// What a marquee or lasso keeps over its gesture: the page geometry of
/// the shapes its area has reached, and the area it last tested.
#[derive(Debug, Default)]
struct Brush {
	/// Page-space skeletons by shape, with the version each was built at.
	shapes: HashMap<Id, (u64, Skeleton)>,
	/// The area last tested.
	area:   Region,
	/// Scratch for spatial queries.
	found:  Vec<Id>,
}

/// Select, move, resize, rotate, marquee and lasso, edit on double click.
#[derive(Debug, Default)]
pub struct Select {
	state:   State,
	/// The latest pointer position (view) and modifiers.
	at:      DVec2,
	mods:    Modifiers,
	/// The handle under the hovering pointer.
	hover:   Option<Handle>,
	/// Edge scrolling: time in the band, and the last tick.
	edge:    f64,
	ticked:  Option<f64>,
	/// The lasso tool: a drag that starts off the selection lassos, even
	/// over an unselected shape.
	lasso:   bool,
	/// The lasso tool's hovering pointer is over the selection (a drag
	/// there moves it).
	over:    bool,
	/// The press is a finger's.
	touch:   bool,
	/// When the press began, ms.
	since:   f64,
	/// The finger rested past the long press without dragging.
	held:    bool,
	/// The last click entered a group (the second click of a double click
	/// there has nothing left to do).
	entered: bool,
	/// What a press would take hold of under the hovering pointer, in
	/// crop mode.
	crop:    Option<crop::Grip>,
	/// The note a clone handle's drag pulled out, edited once it lands.
	cloned:  Option<Id>,
}

impl Select {
	/// The lasso tool's gesture.
	pub fn lasso() -> Self {
		Self { lasso: true, ..Self::default() }
	}

	/// The handle of the selection under view point `v` for a `device`:
	/// only handles the box shows at its size
	/// ([`crate::overlay::Selection::handles`]), reached from further by a
	/// finger, and the corners' rotate zones for a mouse alone (a finger or
	/// pen pressing just outside a corner means what is there). Inside the
	/// box a handle reaches no further than a quarter of the box's shorter
	/// side, so a small box still moves where it is pressed.
	fn handle_at(core: &Core, v: DVec2, device: PointerType) -> Option<Handle> {
		let sel = core.selection_chrome()?;
		let view = |p: DVec2| core.camera.to_view(p);
		let slop = if device == PointerType::Touch {
			FINGER_SLOP
		} else {
			SLOP
		};
		if let Some(ends) = sel.ends {
			for (i, e) in ends.into_iter().enumerate() {
				if view(e).distance(v) <= END_RADIUS + slop {
					return Some(Handle::End(i));
				}
			}
		}
		for (i, &p) in sel.vertices.iter().enumerate() {
			if view(p).distance(v) <= END_RADIUS + slop {
				return Some(Handle::Vertex(i));
			}
		}
		for (i, p) in sel.adds.iter().enumerate() {
			if p.is_some_and(|p| view(p).distance(v) <= ADD_RADIUS + slop) {
				return Some(Handle::Add(i));
			}
		}
		if let Some(bend) = sel.bend
			&& view(bend).distance(v) <= BEND_RADIUS + slop
		{
			return Some(Handle::Bend);
		}
		// A lone arrow showing its handles: its label slides along it.
		if sel.ends.is_some()
			&& let [id] = core.selection[..]
			&& let Some(Kind::Arrow(a)) = core.doc.shape(id).map(|s| &s.kind)
			&& let Some(label) = geom::label_box(a)
		{
			let local = core
				.doc
				.transform(id)
				.inverse()
				.transform_point2(core.page(v));
			if label
				.outset(slop / core.camera.zoom)
				.contains_inclusive(local)
			{
				return Some(Handle::Label);
			}
		}
		let corners = sel.corners.map(view);
		let shown = sel.handles(&corners);
		if shown.rotate && rotate_handle(&corners).distance(v) <= ROTATE_RADIUS + slop {
			return Some(Handle::Rotate);
		}
		if shown.clones
			&& let Some(i) = clone_handles(&corners)
				.iter()
				.position(|at| at.distance(v) <= CLONE_RADIUS + slop)
		{
			return Some(Handle::Clone(i));
		}
		let inside = geom::flatten::polygon_contains(&corners, v);
		let short = corners[0]
			.distance(corners[1])
			.min(corners[0].distance(corners[3]));
		let cap = |r: f64| if inside { r.min(short * 0.25) } else { r };
		// The phone's dots: a finger reaches them from a 44 px square.
		let reach = if core.dots && device == PointerType::Touch {
			cap(DOT_HIT * 0.5)
		} else {
			cap(HANDLE * 0.5 + slop)
		};
		let handles = resize_handles(&corners);
		let near = |i: usize| {
			let d = (handles[i] - v).abs();
			shown.resize[i] && d.x <= reach && d.y <= reach
		};
		if let Some(i) = (0..8).filter(|&i| near(i)).min_by(|&a, &b| {
			handles[a]
				.distance_squared(v)
				.total_cmp(&handles[b].distance_squared(v))
		}) {
			return Some(Handle::Resize(i));
		}
		// The edges themselves.
		let edges = [(0, 1, 4), (1, 2, 5), (2, 3, 6), (3, 0, 7)];
		let reach = cap(slop);
		for (e, (a, b, h)) in edges.into_iter().enumerate() {
			if shown.edges[e] && geom::flatten::segment_distance(v, corners[a], corners[b]) <= reach {
				return Some(Handle::Resize(h));
			}
		}
		// tldraw's rotate zones: the square outside each corner, on the
		// box's own axes.
		if shown.corners && device == PointerType::Mouse {
			let x = (corners[1] - corners[0]).normalize_or_zero();
			let y = (corners[3] - corners[0]).normalize_or_zero();
			let out = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
			let zone = 0.0..=ROTATE_ZONE;
			for (i, (sx, sy)) in out.into_iter().enumerate() {
				let d = v - corners[i];
				if zone.contains(&(d.dot(x) * sx)) && zone.contains(&(d.dot(y) * sy)) {
					return Some(Handle::Corner(i));
				}
			}
		}
		None
	}

	/// Whether page point `p` is inside the selection box.
	fn in_box(core: &Core, p: DVec2) -> bool {
		core
			.selection_chrome()
			.filter(|s| s.ends.is_none())
			.is_some_and(|s| geom::flatten::polygon_contains(&s.corners, p))
	}

	/// The selection's movable top-level shapes.
	fn movable(core: &Core) -> Vec<Id> {
		core
			.roots(&core.selection)
			.into_iter()
			.filter(|&id| !core.locked(id))
			.collect()
	}

	/// A new pick replaces any selected groups around it or children
	/// inside it. Ctrl can cross group boundaries; stay in a group only
	/// when all the picks belong to it.
	fn toggle(core: &mut Core, id: Id, primary: bool) {
		let mut sel = std::mem::take(&mut core.selection);
		if let Some(i) = sel.iter().position(|&s| s == id) {
			sel.remove(i);
		} else if let Some(shape) = core.doc.shape(id) {
			for group in core.ancestors(id) {
				sel.retain(|&s| s != group);
			}
			if matches!(shape.kind, Kind::Group) {
				sel.retain(|&s| !core.ancestors(s).any(|a| a == id));
			}
			sel.push(id);
		}
		if primary {
			core.focus = sel
				.first()
				.and_then(|&s| core.parent(s))
				.filter(|&group| sel.iter().all(|&s| core.parent(s) == Some(group)));
		}
		core.selection = sel;
	}

	/// A press past the threshold becomes a drag.
	fn begin(&mut self, core: &mut Core, start: DVec2, press: Press) {
		self.state = match press {
			Press::Handle(Handle::Resize(handle)) => match Self::resize(core, handle, start) {
				Some(r) => State::Resize(r),
				None => State::Idle,
			},
			Press::Handle(handle @ (Handle::Rotate | Handle::Corner(_))) => {
				match Self::rotate(core, start, handle) {
					Some(r) => State::Rotate(r),
					None => State::Idle,
				}
			},
			Press::Handle(Handle::Label) => match Self::label(core, start) {
				Some(l) => State::Label(l),
				None => State::Idle,
			},
			// A new note beside this one, moving with the pointer from there
			// (tldraw's clone handle drag).
			Press::Handle(Handle::Clone(i)) => {
				let made = core
					.selection
					.first()
					.copied()
					.and_then(|id| note::beside(core, id, Side::ALL[i], false));
				match made.and_then(|(id, _)| Some((id, Self::translate(core, start)?))) {
					Some((id, t)) => {
						self.cloned = Some(id);
						core.handles_hidden = true;
						State::Translate(t)
					},
					None => State::Idle,
				}
			},
			Press::Handle(
				handle @ (Handle::End(_) | Handle::Bend | Handle::Vertex(_) | Handle::Add(_)),
			) => match core.selection.first().and_then(|&id| core.doc.shape(id)) {
				Some(s) => {
					let mut s = s.clone();
					let grip = match handle {
						Handle::End(i) => Grip::End(i),
						Handle::Vertex(i) => Grip::Point(i + 1),
						Handle::Add(i) => {
							// The new point goes where the handle is; then it is
							// dragged like the others.
							if let Kind::Line(l) = &mut s.kind
								&& let Some(&mid) = geom::line_midpoints(l).get(i)
							{
								l.waypoints.insert(i.min(l.waypoints.len()), mid);
								core.commit(Change::from(Op::Put(s.clone())));
							}
							Grip::Point(i + 1)
						},
						_ => Grip::Bend,
					};
					let drag = HandleDrag::new(core, s, grip);
					State::End(Box::new(EndDrag { handle, drag }))
				},
				None => State::Idle,
			},
			Press::Shape { .. } | Press::Area => {
				// Ctrl-click adds on release, but Ctrl-drag on an unselected
				// shape still moves just that shape without snapping.
				if let Press::Shape { id, click: Click::Toggle } = press
					&& !core.selection.contains(&id)
				{
					core.focus = core.parent(id);
					core.set_selection(vec![id]);
				}
				// ⌥-drag moves copies, left where the originals were.
				let copied = if self.mods.alt {
					Self::copy(core)
				} else {
					None
				};
				match Self::translate(core, start) {
					Some(t) => {
						core.handles_hidden = true;
						State::Translate(Translate { copied, ..t })
					},
					None => State::Idle,
				}
			},
			Press::Crop(grip) => match crop::Drag::new(core, grip, start) {
				Some(d) => State::Crop(d),
				None => State::Idle,
			},
			Press::Empty { lasso } => {
				let base = if self.mods.shift {
					core.selection.clone()
				} else {
					Vec::new()
				};
				if lasso {
					core.handles_hidden = true;
					State::Lasso { points: vec![start], base, brush: Brush::default() }
				} else {
					State::Marquee { start, base, brush: Brush::default() }
				}
			},
		};
	}

	/// Copies the selection in place, selecting the copies; the selection
	/// it copied (`None` when there was nothing to copy).
	fn copy(core: &mut Core) -> Option<Vec<Id>> {
		let copied = clipboard::gather(core, &core.selection)?;
		let originals = core.selection.clone();
		clipboard::place(core, &copied.shapes, &copied.assets, DVec2::ZERO);
		Some(originals)
	}

	/// ⌥ pressed (`on`) or released mid-move, as in tldraw: the moved
	/// shapes go back and copies of them move on, or the copies go and the
	/// originals move again.
	fn recopy(&mut self, core: &mut Core, on: bool) {
		let State::Translate(t) = &mut self.state else {
			return;
		};
		let start = t.start;
		let copied = if on {
			if t.copied.is_some() {
				return;
			}
			let ops = t.restore.iter().cloned().map(Op::Put).collect();
			core.commit(Change { ops });
			Self::copy(core)
		} else {
			let Some(originals) = t.copied.take() else {
				return;
			};
			let copies = Self::movable(core);
			core.delete(&copies);
			core.set_selection(originals);
			None
		};
		if let Some(t) = Self::translate(core, start) {
			self.state = State::Translate(Translate { copied, ..t });
			let page = core.page(self.at);
			self.drag(core, page);
		}
	}

	fn translate(core: &Core, start: DVec2) -> Option<Translate> {
		let ids = Self::movable(core);
		if ids.is_empty() {
			return None;
		}
		let moving: Vec<Id> = ids.iter().flat_map(|&id| core.subtree(id)).collect();
		let originals: Vec<Shape> = ids
			.iter()
			.filter_map(|&id| core.doc.shape(id).cloned())
			.collect();
		let detach: Vec<(Id, [bool; 2])> = moving
			.iter()
			.filter_map(|&id| match &core.doc.shape(id)?.kind {
				Kind::Arrow(a) => {
					let stays = |b: Option<Bind>| b.is_some_and(|b| !moving.contains(&b.target));
					let ends = [stays(a.start.bind), stays(a.end.bind)];
					(ends[0] || ends[1]).then_some((id, ends))
				},
				_ => None,
			})
			.collect();
		let restore = originals
			.iter()
			.cloned()
			.chain(
				detach
					.iter()
					.filter_map(|&(id, _)| core.doc.shape(id).cloned()),
			)
			.collect();
		let frame = core.union_frame(&ids);
		let leaves = core.leaves(&ids);
		let all_ink = leaves
			.iter()
			.all(|&id| matches!(core.doc.shape(id).map(|s| &s.kind), Some(Kind::Ink(_))));
		let targets = match frame {
			Some(f) if !all_ink => Self::targets(core, f, &moving),
			_ => Vec::new(),
		};
		Some(Translate { start, originals, detach, restore, copied: None, frame, targets })
	}

	/// The frames of the shapes nearest `frame` in view (selectable at the
	/// current level), ink and the moving shapes excepted.
	pub(super) fn targets(core: &Core, frame: DRect, moving: &[Id]) -> Vec<DRect> {
		let area = core.camera.visible(core.view).union(&frame);
		let mut found = Vec::new();
		core.doc.query(area, &mut found);
		let mut items: Vec<Id> = found
			.into_iter()
			.filter(|id| !moving.contains(id))
			.filter(|&id| !matches!(core.doc.shape(id).map(|s| &s.kind), Some(Kind::Ink(_))))
			.map(|id| core.selectable(id))
			.filter(|id| !moving.contains(id))
			.collect();
		items.sort_unstable();
		items.dedup();
		let mut rects: Vec<DRect> = items
			.into_iter()
			.filter_map(|id| core.page_frame(id))
			.collect();
		let c = frame.center();
		rects.sort_by(|a, b| a.center().distance(c).total_cmp(&b.center().distance(c)));
		rects.truncate(snap::TARGETS);
		rects
	}

	fn resize(core: &Core, handle: usize, start: DVec2) -> Option<Resize> {
		let ids = Self::movable(core);
		let corners = core.box_corners(&ids)?;
		let originals: Vec<(Shape, DAffine2)> = core
			.leaves(&ids)
			.into_iter()
			.filter_map(|id| Some((core.doc.shape(id)?.clone(), core.doc.transform(id))))
			.collect();
		let at = box_point(&corners, HANDLE_UV[handle]);
		let texts: Vec<Id> = originals
			.iter()
			.filter(|(s, _)| matches!(s.kind, Kind::Text(_)))
			.map(|(s, _)| s.id)
			.collect();
		// A lone text box's sides rewrap it, as in tldraw.
		let wrap = matches!(ids.as_slice(), [only] if texts == [*only]) && matches!(handle, 5 | 7);
		let (u, v) = (corners[1] - corners[0], corners[3] - corners[0]);
		let turn = u.y.atan2(u.x);
		// Square to the box: a quarter turn off it is still along its axes.
		let square = |t: &DAffine2| {
			let off = (t.matrix2.x_axis.y.atan2(t.matrix2.x_axis.x) - turn)
				.rem_euclid(std::f64::consts::FRAC_PI_2);
			off < 1e-4 || std::f64::consts::FRAC_PI_2 - off < 1e-4
		};
		let lock = !wrap
			&& originals
				.iter()
				.any(|(s, t)| matches!(s.kind, Kind::Text(_) | Kind::Image(_)) || !square(t));
		let upright = u.x > 0.0 && v.y > 0.0 && u.y.abs() < 1e-9 && v.x.abs() < 1e-9;
		let targets = match DRect::from_points(corners) {
			Some(frame) if upright => Self::targets(core, frame, &ids),
			_ => Vec::new(),
		};
		Some(Resize {
			handle,
			corners,
			originals,
			fonts: !wrap,
			lock,
			texts,
			grab: at - start,
			targets,
		})
	}

	fn rotate(core: &Core, start: DVec2, handle: Handle) -> Option<Rotate> {
		let ids = Self::movable(core);
		let corners = core.box_corners(&ids)?;
		let pose = core
			.selection_chrome()
			.map_or_default(|sel| rotate_pose(&sel.corners.map(|p| core.camera.to_view(p)), handle));
		let pivot = (corners[0] + corners[2]) * 0.5;
		let single = ids.len() == 1;
		let base = if single {
			core.page_rotation(Some(ids[0]))
		} else {
			0.0
		};
		let d = start - pivot;
		Some(Rotate {
			pivot,
			from: d.y.atan2(d.x),
			base,
			single,
			originals: ids
				.iter()
				.filter_map(|&id| core.doc.shape(id).cloned())
				.collect(),
			pose,
			turned: 0.0,
		})
	}

	/// Grabbing the lone selected arrow's label at page point `start`.
	fn label(core: &Core, start: DVec2) -> Option<LabelDrag> {
		let [id] = core.selection[..] else {
			return None;
		};
		let original = core.doc.shape(id)?.clone();
		let Kind::Arrow(a) = &original.kind else {
			return None;
		};
		let local = core.doc.transform(id).inverse().transform_point2(start);
		let grab = geom::arrow_label_at(a) - local;
		Some(LabelDrag { original, grab })
	}

	/// A double click on a line's point between its ends removes it. Whether
	/// it did.
	fn remove_point(core: &mut Core, i: usize) -> bool {
		let [id] = core.selection[..] else {
			return false;
		};
		let Some(mut shape) = core.doc.shape(id).filter(|_| !core.locked(id)).cloned() else {
			return false;
		};
		let Kind::Line(l) = &mut shape.kind else {
			return false;
		};
		if i >= l.waypoints.len() {
			return false;
		}
		l.waypoints.remove(i);
		core.commit(Change::from(Op::Put(shape)));
		true
	}

	/// Applies the drag in progress at page point `page`.
	fn drag(&mut self, core: &mut Core, page: DVec2) {
		let mods = self.mods;
		let zoom = core.camera.zoom;
		match &mut self.state {
			State::Idle | State::Pointing { .. } | State::Pan => {},
			State::Translate(t) => {
				let mut delta = page - t.start;
				let mut axes = [true, true];
				if mods.shift {
					if delta.x.abs() >= delta.y.abs() {
						delta.y = 0.0;
						axes[1] = false;
					} else {
						delta.x = 0.0;
						axes[0] = false;
					}
				}
				let snapped = match t.frame {
					Some(f) if !mods.primary && !mods.secondary => {
						let moved = f + delta;
						snap::snap(moved, &t.targets, snap::THRESHOLD / zoom, axes)
					},
					_ => Snap::default(),
				};
				delta += snapped.delta;
				core.overlay.guides = snapped.guides;
				let mut ops: Vec<Op> = t
					.originals
					.iter()
					.map(|s| Op::Put(transform::translate(core, s, delta)))
					.collect();
				// Arrow ends bound to shapes that stay keep them while their
				// anchor is still on them, else let go and travel.
				for &(id, ends) in &t.detach {
					let at = ops
						.iter()
						.position(|op| matches!(op, Op::Put(s) if s.id == id));
					let mut shape = match at {
						Some(i) => match ops.remove(i) {
							Op::Put(s) => s,
							_ => continue,
						},
						None => match core.doc.shape(id) {
							Some(s) => s.clone(),
							None => continue,
						},
					};
					if let Kind::Arrow(a) = &mut shape.kind {
						if ends[0] {
							a.start.bind = a.start.bind.and_then(|b| moved_bind(core, id, b, delta));
						}
						if ends[1] {
							a.end.bind = a.end.bind.and_then(|b| moved_bind(core, id, b, delta));
						}
					}
					ops.push(Op::Put(shape));
				}
				core.commit(Change { ops });
			},
			State::Resize(r) => {
				let snapped = if mods.primary || mods.secondary {
					Snap::default()
				} else {
					r.snap(page, mods, zoom)
				};
				core.overlay.guides = snapped.guides;
				let (m, size) = r.transform(page + snapped.delta, mods);
				let ops = r
					.originals
					.iter()
					.map(|(s, t)| Op::Put(transform::scale(core, s, *t, &m, r.fonts)))
					.collect();
				core.commit(Change { ops });
				core.refit.clone_from(&r.texts);
				core.overlay.pill = Some(Pill {
					text: format!("{} × {}", size.x.round(), size.y.round()),
					at:   core.camera.to_view(page) + DVec2::new(0.0, 32.0),
				});
			},
			State::Rotate(r) => {
				let d = page - r.pivot;
				let mut angle = d.y.atan2(d.x) - r.from;
				if mods.shift {
					let total = r.base + angle;
					angle = (total / ROTATE_STEP).round() * ROTATE_STEP - r.base;
				}
				r.turned = angle;
				let ops = r
					.originals
					.iter()
					.map(|s| Op::Put(transform::rotate(core, s, r.pivot, angle)))
					.collect();
				core.commit(Change { ops });
				let shown = if r.single {
					(r.base + angle).to_degrees().rem_euclid(360.0)
				} else {
					let a = angle.to_degrees().rem_euclid(360.0);
					if a > 180.0 { a - 360.0 } else { a }
				};
				let shown = if shown.round() >= 360.0 {
					0.0
				} else {
					shown.round()
				};
				core.overlay.pill = Some(Pill {
					text: format!("{shown}°"),
					at:   core.camera.to_view(page) + DVec2::new(0.0, 32.0),
				});
			},
			State::Marquee { start, base, brush } => {
				let rect = DRect::from_points([*start, page]).unwrap_or_default();
				core.overlay.marquee = Some(rect);
				if let Some(hits) = brush.brushed(core, rect.corners().to_vec(), Skeleton::touches) {
					core.set_selection(union(base, hits));
				}
			},
			State::Lasso { points, base, brush } => {
				if points.last().is_none_or(|l| l.distance(page) * zoom >= 2.0) {
					points.push(page);
				}
				// What is drawn is what is tested: the smoothed loop, less the
				// vertices that stray from it by under half a view px.
				let mut smooth = std::mem::take(&mut core.overlay.lasso);
				smooth.clear();
				geom::flatten::smooth(points, LASSO_STEP / zoom, |p, _, _| smooth.push(p));
				if smooth.len() >= 3 {
					let area = geom::flatten::simplify(&smooth, LASSO_SIMPLIFY / zoom, true);
					if let Some(hits) = brush.brushed(core, area, Skeleton::enclosed) {
						core.set_selection(union(base, hits));
					}
				}
				core.overlay.lasso = smooth;
			},
			State::End(e) => e.drag.drag(core, page, mods),
			State::Label(l) => {
				let mut out = l.original.clone();
				let local = core.doc.transform(out.id).inverse().transform_point2(page);
				if let Kind::Arrow(a) = &mut out.kind {
					a.label_at = geom::label_along(a, local + l.grab, LABEL_SNAP / zoom);
				}
				core.commit(Change::from(Op::Put(out)));
			},
			State::Crop(c) => c.drag(core, page, mods),
		}
	}

	/// Clears what a drag showed.
	fn clear(core: &mut Core) {
		core.handles_hidden = false;
		core.overlay.guides.clear();
		core.overlay.pill = None;
		core.overlay.marquee = None;
		core.overlay.lasso.clear();
		core.overlay.targets.clear();
		// Each step refitted its own; nothing is left for after a cancel.
		core.refit.clear();
	}

	/// The child of group `group` (selected) under page point `page`, which
	/// a click there selects inside it; `None` when `group` is no group.
	fn inner(core: &Core, group: Id, page: DVec2) -> Option<Id> {
		if !matches!(core.doc.shape(group)?.kind, Kind::Group) {
			return None;
		}
		let mut at = core.leaf_at(page)?;
		while let Some(parent) = core.parent(at) {
			if parent == group {
				return Some(at);
			}
			at = parent;
		}
		None
	}

	/// A double click on a lone text box's side handle: the box autosizes
	/// again (refitted to its text by the host). Whether it changed.
	fn unwrap(core: &mut Core) -> bool {
		let [id] = core.selection[..] else {
			return false;
		};
		let Some(mut shape) = core.doc.shape(id).cloned() else {
			return false;
		};
		let Kind::Text(t) = &mut shape.kind else {
			return false;
		};
		if t.autosize || core.locked(id) {
			return false;
		}
		t.autosize = true;
		core.commit(Change::from(Op::Put(shape)));
		core.refit = vec![id];
		true
	}

	/// A double click: enters a group, edits text (a selected hollow
	/// shape's label too), or starts a text box.
	fn double(core: &mut Core, page: DVec2) {
		let hit = core.shape_at(page).or_else(|| {
			core
				.hollow_at(page)
				.filter(|id| core.selection.contains(id))
		});
		let Some(id) = hit else {
			core.start_text(page);
			return;
		};
		match core.doc.shape(id).map(|s| &s.kind) {
			Some(Kind::Group) => {
				core.focus = Some(id);
				let child = core.shape_at(page).filter(|&c| c != id);
				core.set_selection(child.into_iter().collect());
			},
			Some(Kind::Image(_)) => {
				crop::begin(core, id);
			},
			Some(Kind::Text(_) | Kind::Geo(_) | Kind::Polygon(_) | Kind::Arrow(_))
				if !core.locked(id) =>
			{
				core.set_selection(vec![id]);
				core.begin_edit(id, false);
			},
			_ => {},
		}
	}

	/// A finger resting on its press: past the long press
	/// ([`InputTuning::long_press_ms`](stencil_ui::InputTuning::long_press_ms))
	/// on a shape it opens the object menu (and the press ends), on empty
	/// canvas a drag from here draws a marquee. Hosts tick held presses
	/// ([`Gesture::tick`]).
	fn hold(&mut self, core: &mut Core) {
		let State::Pointing { press, .. } = self.state else {
			return;
		};
		let hold = core.tuning.long_press_ms;
		if !self.touch || self.held || self.lasso || core.now - self.since < hold {
			return;
		}
		self.held = true;
		if let Press::Shape { .. } = press {
			core.request(Request::Menu { at: self.at });
			self.state = State::Idle;
		}
	}

	/// A finger moving the page lets go where it is (cancelled or finished
	/// early): no inertia, back inside the room when stretched past it.
	fn let_go(&self, core: &mut Core) {
		if matches!(self.state, State::Pan) {
			let room = core.room();
			core.motion.drop_drag(&core.camera, core.now, &room);
		}
	}

	/// Edge scrolling while a drag holds the pointer near the view's edge.
	fn edge_scroll(&mut self, core: &mut Core) -> bool {
		let dragging = matches!(
			self.state,
			State::Translate(_)
				| State::Resize(_)
				| State::Marquee { .. }
				| State::Lasso { .. }
				| State::End(_)
				| State::Crop(_)
		);
		let now = core.now;
		let dt = self.ticked.map_or_default(|t| (now - t).clamp(0.0, 100.0));
		self.ticked = Some(now);
		let factor = DVec2::new(proximity(self.at.x, core.view.x), proximity(self.at.y, core.view.y));
		if !dragging || factor == DVec2::ZERO {
			self.edge = 0.0;
			return false;
		}
		self.edge += dt;
		if self.edge < EDGE_DELAY {
			return true;
		}
		let t = ((self.edge - EDGE_DELAY) / EDGE_EASE).min(1.0);
		let speed = EDGE_SPEED * t * t * t * dt / 1000.0;
		if speed > 0.0 {
			// What is dragged grows the room as it goes; a marquee stops at
			// its edge.
			let mut camera = core.camera;
			camera.origin += factor * speed / camera.zoom;
			core.camera = core.room().clamp(camera);
			let page = core.page(self.at);
			self.drag(core, page);
		}
		true
	}
}

impl Resize {
	/// The snap of the moving edges for the handle at `page`.
	fn snap(&self, page: DVec2, mods: Modifiers, zoom: f64) -> Snap {
		if self.targets.is_empty() {
			return Snap::default();
		}
		let (m, _) = self.transform(page, mods);
		let Some(proposed) = DRect::from_points(self.corners.map(|c| m.transform_point2(c))) else {
			return Snap::default();
		};
		let uv = HANDLE_UV[self.handle];
		// The box is upright, so `m` is a scale: a negative one has flipped
		// the box past its anchor, swapping which edge follows the handle.
		let flip = [m.matrix2.x_axis.x < 0.0, m.matrix2.y_axis.y < 0.0];
		let follow = |i: usize| -> snap::Follow {
			let end = (uv[i] == 1.0) != flip[i];
			(uv[i] != 0.5).then_some(match (mods.alt, end) {
				(false, true) => (0.0, 1.0),
				(false, false) => (1.0, 0.0),
				(true, true) => (-1.0, 1.0),
				(true, false) => (1.0, -1.0),
			})
		};
		snap::snap_edges(proposed, &self.targets, snap::THRESHOLD / zoom, [follow(0), follow(1)])
	}

	/// The page transform the handle at `page` asks for, and the new box
	/// size.
	fn transform(&self, page: DVec2, mods: Modifiers) -> (DAffine2, DVec2) {
		let [a, b, _, d] = self.corners;
		let (w, h) = (a.distance(b), a.distance(d));
		let u = (b - a).try_normalize().unwrap_or(DVec2::X);
		let v = (d - a).try_normalize().unwrap_or_else(|| u.perp());
		let to_page = DAffine2::from_cols(u, v, a);
		let local = to_page.inverse().transform_point2(page + self.grab);
		let uv = HANDLE_UV[self.handle];
		let size = DVec2::new(w, h);
		let corner = uv.x != 0.5 && uv.y != 0.5;
		let mut anchor = if mods.alt {
			size * 0.5
		} else {
			(DVec2::ONE - uv) * size
		};
		let at = uv * size;
		let axis = |i: usize, affects: bool, anchor: DVec2| -> f64 {
			let span = at[i] - anchor[i];
			if !affects || span.abs() < 1e-9 {
				1.0
			} else {
				(local[i] - anchor[i]) / span
			}
		};
		let mut s = DVec2::new(axis(0, uv.x != 0.5, anchor), axis(1, uv.y != 0.5, anchor));
		// Rewrapping text only ever changes its width.
		if self.lock || (mods.shift && self.fonts) {
			if corner {
				let m = s.x.abs().max(s.y.abs());
				s = DVec2::splat(m).copysign(s);
			} else if uv.x == 0.5 {
				s.x = s.y.abs();
				anchor.x = size.x * 0.5;
			} else {
				s.y = s.x.abs();
				anchor.y = size.y * 0.5;
			}
		}
		for i in 0..2 {
			if size[i] > 0.0 && (s[i] * size[i]).abs() < MIN_EXTENT {
				s[i] = (MIN_EXTENT / size[i]).copysign(if s[i] == 0.0 { 1.0 } else { s[i] });
			}
		}
		let scale = DAffine2::from_translation(anchor)
			* DAffine2::from_scale(s)
			* DAffine2::from_translation(-anchor);
		(to_page * scale * to_page.inverse(), (s * size).abs())
	}
}

/// The point at box coordinates `uv` of a box with page `corners`.
fn box_point(corners: &[DVec2; 4], uv: DVec2) -> DVec2 {
	let [a, b, _, d] = *corners;
	a + (b - a) * uv.x + (d - a) * uv.y
}

/// `base` plus `hits` not in it, in order.
fn union(base: &[Id], hits: Vec<Id>) -> Vec<Id> {
	let mut out = base.to_vec();
	for id in hits {
		if !out.contains(&id) {
			out.push(id);
		}
	}
	out
}

impl Brush {
	/// The shapes (selectable at the current level, unlocked, inside the
	/// entered group) the page polygon `area` captures: whose geometry
	/// `caught` accepts ([`Skeleton::touches`] for a marquee,
	/// [`Skeleton::enclosed`] for a lasso). `None` when `area` is the one
	/// tested last (the drag moved nothing), so the selection stands.
	fn brushed(
		&mut self,
		core: &Core,
		area: Vec<DVec2>,
		caught: fn(&Skeleton, &Region) -> bool,
	) -> Option<Vec<Id>> {
		if area == self.area.points() {
			return None;
		}
		self.area = Region::new(area);
		let mut out = Vec::new();
		let Some(bounds) = self.area.bounds() else {
			return Some(out);
		};
		let mut found = std::mem::take(&mut self.found);
		found.clear();
		core.doc.query(bounds, &mut found);
		found.sort_unstable_by_key(|&id| (core.doc.depth(id), id));
		found.dedup();
		for &id in &found {
			if core.locked(id)
				|| core
					.focus
					.is_some_and(|f| !core.ancestors(id).any(|a| a == f))
			{
				continue;
			}
			// Page geometry is built once per gesture (again if the shape
			// changes meanwhile).
			let version = core.doc.version(id);
			if self
				.shapes
				.get(&id)
				.is_none_or(|(built, _)| *built != version)
			{
				let Some(local) = core.skeleton(id) else {
					continue;
				};
				let page = local.transformed(&core.doc.transform(id));
				self.shapes.insert(id, (version, page));
			}
			if caught(&self.shapes[&id].1, &self.area) {
				// A leaf comes once; a group many of its children select once.
				let item = core.selectable(id);
				if item == id || !out.contains(&item) {
					out.push(item);
				}
			}
		}
		self.found = found;
		Some(out)
	}
}

/// Edge-scroll strength on one axis: `-1..0` near the start, `0..1` near
/// the end, eased in across the band.
fn proximity(at: f64, extent: f64) -> f64 {
	if at < 0.0 {
		return -1.0;
	}
	if at > extent {
		return 1.0;
	}
	let ease = |x: f64| x * x * x;
	if at < EDGE_BAND {
		-ease((EDGE_BAND - at) / EDGE_BAND)
	} else if at > extent - EDGE_BAND {
		ease((at - (extent - EDGE_BAND)) / EDGE_BAND)
	} else {
		0.0
	}
}

/// The rotate cursor's turn for rotating by `handle` (a corner zone or the
/// rotate handle) of a box with view `corners`: tldraw's corner poses, a
/// quarter turn apart clockwise from the top-left, turned with the box;
/// the rotate handle's faces away from the box as a top corner's would
/// between them.
fn rotate_pose(corners: &[DVec2; 4], handle: Handle) -> f64 {
	let top = corners[1] - corners[0];
	if let Handle::Corner(i) = handle {
		top.y.atan2(top.x) + FRAC_PI_2 * i as f64
	} else {
		let out = rotate_handle(corners) - (corners[0] + corners[2]) * 0.5;
		// The top-left pose faces up and left, 3/8 turn short of +x.
		out.y.atan2(out.x) + 3.0 * FRAC_PI_4
	}
}

/// The resize cursor for a handle at `dir` from the box center (view),
/// quantized to the nearest of the four resize axes.
pub(in crate::editor) fn resize_cursor(dir: DVec2) -> Cursor {
	let octant = (dir.y.atan2(dir.x) / (PI / 4.0)).round().rem_euclid(8.0) as u8;
	match octant {
		0 | 4 => Cursor::EwResize,
		2 | 6 => Cursor::NsResize,
		1 | 5 => Cursor::NwseResize,
		_ => Cursor::NeswResize,
	}
}

impl Gesture for Select {
	fn down(&mut self, core: &mut Core, input: Input<'_>) {
		let Input { pointer: p, page } = input;
		self.at = p.pos;
		self.mods = p.mods;
		self.edge = 0.0;
		self.ticked = None;
		self.over = false;
		self.touch = p.device == PointerType::Touch;
		self.since = p.time;
		self.held = false;
		core.overlay.hover = None;
		let entered = std::mem::take(&mut self.entered);
		if core.cropping.is_some() {
			// Crop mode: a press works the crop box or the picture; a double
			// click, or a press off the picture, leaves it (and the press
			// goes on as usual).
			let grip = (p.clicks < 2).then(|| crop::grip_at(core, p.pos)).flatten();
			if let Some(grip) = grip {
				self.state =
					State::Pointing { at: p.pos, page, press: Press::Crop(grip), primary: false };
				return;
			}
			crop::end(core);
			if p.clicks >= 2 {
				self.state = State::Idle;
				return;
			}
		}
		let primary = p.mods.primary && !self.lasso;
		if p.clicks >= 2 && !self.lasso && !p.mods.primary {
			let handled = match Self::handle_at(core, p.pos, p.device) {
				Some(Handle::Resize(5 | 7)) => Self::unwrap(core),
				Some(Handle::Vertex(i)) => Self::remove_point(core, i),
				_ => false,
			};
			if !entered && !handled {
				Self::double(core, page);
			}
			self.state = State::Idle;
			return;
		}
		// ⌘ or ⌃ reaches into groups: the shape itself, not its group. A
		// plain press on a shape picked that way keeps it, so a drag moves
		// the picks rather than the group around one of them.
		let hit = || {
			let leaf = core.leaf_at(page)?;
			let picked = !p.mods.shift && !self.lasso && core.selection.contains(&leaf);
			Some(if p.mods.primary || p.mods.secondary || picked {
				leaf
			} else {
				core.selectable(leaf)
			})
		};
		let press = if let Some(h) = Self::handle_at(core, p.pos, p.device) {
			Press::Handle(h)
		} else if let Some(id) = hit().filter(|id| !self.lasso || core.selection.contains(id)) {
			let selected = core.selection.contains(&id);
			let click = if p.mods.shift && !selected {
				Self::toggle(core, id, primary);
				Click::Keep
			} else if p.mods.shift || primary {
				Click::Toggle
			} else if !selected {
				core.focus = core.parent(id);
				core.set_selection(vec![id]);
				Click::Keep
			} else if let Some(child) = Self::inner(core, id, page).filter(|_| !self.lasso) {
				Click::Enter(child)
			} else if core.selection.len() > 1 {
				Click::Narrow
			} else if !self.lasso
				&& !core.locked(id)
				&& matches!(core.doc.shape(id).map(|s| &s.kind), Some(Kind::Text(_)))
			{
				Click::Edit
			} else {
				Click::Keep
			};
			Press::Shape { id, click }
		} else if !p.mods.alt && Self::in_box(core, page) {
			Press::Area
		} else {
			Press::Empty { lasso: self.lasso || p.mods.alt }
		};
		self.state = State::Pointing { at: p.pos, page, press, primary };
	}

	fn moved(&mut self, core: &mut Core, input: Input<'_>) {
		let Input { pointer: p, page } = input;
		self.at = p.pos;
		let alt = p.mods.alt != self.mods.alt;
		self.mods = p.mods;
		match self.state {
			State::Translate(_) if alt => self.recopy(core, p.mods.alt),
			// A finger never hovers (it moves here only after its long press
			// opened the menu).
			State::Idle if p.device == PointerType::Touch => {},
			State::Idle if core.cropping.is_some() => {
				self.crop = crop::grip_at(core, p.pos);
				self.hover = None;
				core.overlay.hover = None;
			},
			State::Idle => {
				self.hover = Self::handle_at(core, p.pos, p.device);
				if self.lasso {
					// Only the selection reacts to a press; unselected shapes
					// are lassoed, so they never light up.
					self.over = self.hover.is_none()
						&& (core
							.shape_at(page)
							.is_some_and(|id| core.selection.contains(&id))
							|| Self::in_box(core, page));
					core.overlay.hover = None;
					return;
				}
				core.overlay.hover = if self.hover.is_some() {
					None
				} else {
					core
						.shape_at(page)
						.filter(|id| !core.selection.contains(id))
				};
			},
			State::Pointing { at, page: start, press, .. } => {
				let slop = f64::from(core.tuning.touch_slop);
				let threshold = match press {
					// A label is clicked twice to edit: it slides only on a
					// real drag.
					Press::Handle(Handle::Label) if self.touch => slop,
					Press::Handle(Handle::Label) => DRAG,
					Press::Handle(_) | Press::Crop(crop::Grip::Handle(_)) => 0.5,
					_ if self.touch => slop,
					_ => DRAG,
				};
				if at.distance(p.pos) < threshold {
					return;
				}
				if self.touch && !self.held && matches!(press, Press::Empty { lasso: false }) {
					let room = core.room();
					core.motion.grab(&core.camera, at, self.since, &room);
					core.motion.drag(&mut core.camera, p.pos, p.time, &room);
					self.state = State::Pan;
					return;
				}
				self.begin(core, start, press);
				self.drag(core, page);
			},
			State::Pan => {
				let room = core.room();
				core.motion.drag(&mut core.camera, p.pos, p.time, &room);
			},
			_ => self.drag(core, page),
		}
	}

	fn up(&mut self, core: &mut Core, input: Input<'_>) {
		self.at = input.pointer.pos;
		self.mods = input.pointer.mods;
		let cloned = self.cloned.take();
		match std::mem::take(&mut self.state) {
			// A clone handle's click: the note beside, the one there or a new
			// one, edited at once (a new one's edit joins its creation).
			State::Pointing { press: Press::Handle(Handle::Clone(i)), .. } => {
				let next = core
					.selection
					.first()
					.copied()
					.and_then(|id| note::beside(core, id, Side::ALL[i], true));
				if let Some((id, fresh)) = next {
					Self::clear(core);
					core.begin_edit(id, fresh);
					return;
				}
			},
			State::Pan => {
				let room = core.room();
				let p = input.pointer;
				core.motion.release(&mut core.camera, p.pos, p.time, &room);
			},
			// A finger held still on empty canvas: the menu (paste, select
			// all) where it lifts.
			State::Pointing { press: Press::Empty { .. }, .. } if self.held => {
				core.request(Request::Menu { at: self.at });
			},
			// A tap with the lasso selects what is under it (tap or circle).
			State::Pointing { page, press: Press::Empty { .. }, .. }
				if self.lasso && core.shape_at(page).is_some() =>
			{
				let hit: Vec<Id> = core.shape_at(page).into_iter().collect();
				if self.mods.shift {
					core.set_selection(union(&core.selection, hit));
				} else {
					core.focus = hit.first().and_then(|&id| core.parent(id));
					core.set_selection(hit);
				}
			},
			State::Pointing { press: Press::Shape { id, click }, primary, .. } => match click {
				Click::Toggle => Self::toggle(core, id, primary),
				Click::Narrow => {
					core.focus = core.parent(id);
					core.set_selection(vec![id]);
				},
				Click::Enter(child) => {
					core.focus = Some(id);
					core.set_selection(vec![child]);
					self.entered = true;
				},
				Click::Edit => core.begin_edit(id, false),
				Click::Keep => {},
			},
			// Ctrl can also toggle a hollow interior or a shape beneath a
			// handle (not the interior around one: a rotate handle lies in
			// whatever encloses the selection). The handle still takes a drag.
			State::Pointing { page, press, primary: true, .. } => {
				let hit = match press {
					Press::Handle(_) => core.leaf_at(page),
					_ => core.hollow_leaf_at(page),
				};
				if let Some(id) = hit {
					Self::toggle(core, id, true);
				}
			},
			// A click off the shapes (inside the selection's box too) inside
			// a hollow shape selects it (the smallest one there); elsewhere
			// it clears the selection and leaves the entered group. Shift
			// toggles the hollow shape, or keeps all.
			State::Pointing { page, press: Press::Empty { .. } | Press::Area, .. } => {
				let hollow = core.hollow_at(page);
				if self.mods.shift {
					if let Some(id) = hollow {
						Self::toggle(core, id, false);
					}
				} else {
					core.focus = hollow.and_then(|id| core.parent(id));
					core.set_selection(hollow.into_iter().collect());
				}
			},
			State::Pointing { press: Press::Handle(_), .. } => {},
			State::Marquee { .. } | State::Lasso { .. } if core.selection.is_empty() => {
				core.focus = None;
			},
			_ => {},
		}
		Self::clear(core);
		// The note a clone handle pulled out landed: type on it, in the step
		// that made it.
		if let Some(id) = cloned.filter(|&id| core.doc.shape(id).is_some()) {
			core.begin_edit(id, true);
			return;
		}
		core.mark();
	}

	fn cancel(&mut self, core: &mut Core) {
		self.let_go(core);
		self.cloned = None;
		// Crop mode's session stays one open step: the drag puts back only
		// its own change.
		if let State::Crop(c) = &self.state {
			c.restore(core);
			self.state = State::Idle;
			Self::clear(core);
			return;
		}
		let dragged = !matches!(self.state, State::Idle | State::Pointing { .. } | State::Pan);
		let base = match &self.state {
			State::Marquee { base, .. } | State::Lasso { base, .. } => Some(base.clone()),
			_ => None,
		};
		self.state = State::Idle;
		if let Some(base) = base {
			core.set_selection(base);
		} else if dragged {
			core.bail();
		}
		Self::clear(core);
	}

	fn finish(&mut self, core: &mut Core) {
		self.let_go(core);
		self.cloned = None;
		self.state = State::Idle;
		Self::clear(core);
		core.mark();
	}

	fn tick(&mut self, core: &mut Core) -> bool {
		self.hold(core);
		let dwell = match &mut self.state {
			State::End(e) => e.drag.tick(core),
			_ => false,
		};
		self.edge_scroll(core) || dwell
	}

	/// A modifier pressed or released mid-drag applies at once (Shift's
	/// axis and aspect locks, ⌥'s from-the-center and copies, ⌘'s
	/// snapping), as it would on the next move.
	fn key(&mut self, core: &mut Core, _: &Key, mods: Modifiers, _: bool) -> bool {
		let dragging = matches!(
			self.state,
			State::Translate(_) | State::Resize(_) | State::Rotate(_) | State::End(_) | State::Crop(_)
		);
		if dragging && mods != self.mods {
			let alt = mods.alt != self.mods.alt;
			self.mods = mods;
			if alt && matches!(self.state, State::Translate(_)) {
				self.recopy(core, mods.alt);
			} else {
				let page = core.page(self.at);
				self.drag(core, page);
			}
		}
		false
	}

	fn busy(&self) -> bool {
		!matches!(self.state, State::Idle)
	}

	fn cursor(&self, core: &Core) -> Cursor {
		let crop = match &self.state {
			State::Crop(c) => Some(c.grip()),
			State::Pointing { press: Press::Crop(g), .. } => Some(*g),
			State::Idle if core.cropping.is_some() => self.crop,
			_ => None,
		};
		if let Some(grip) = crop {
			return crop::cursor(core, grip);
		}
		let handle = match &self.state {
			State::Idle => self.hover,
			State::Pointing { press: Press::Handle(h), .. } => Some(*h),
			State::Resize(r) => Some(Handle::Resize(r.handle)),
			State::Rotate(r) => return rotate_cursor::turned(r.pose + r.turned),
			State::Pan => return Cursor::Grabbing,
			State::End(e) => Some(e.handle),
			State::Label(_) => return Cursor::Grabbing,
			State::Translate(_) => return Cursor::Move,
			_ => None,
		};
		match handle {
			Some(Handle::Resize(i)) => {
				let Some(sel) = core.selection_chrome() else {
					return Cursor::Default;
				};
				let corners = sel.corners.map(|p| core.camera.to_view(p));
				let center = (corners[0] + corners[2]) * 0.5;
				resize_cursor(resize_handles(&corners)[i] - center)
			},
			Some(handle @ (Handle::Rotate | Handle::Corner(_))) => {
				let Some(sel) = core.selection_chrome() else {
					return Cursor::Default;
				};
				let corners = sel.corners.map(|p| core.camera.to_view(p));
				rotate_cursor::turned(rotate_pose(&corners, handle))
			},
			Some(Handle::Label) => Cursor::Grab,
			Some(
				Handle::End(_) | Handle::Bend | Handle::Vertex(_) | Handle::Add(_) | Handle::Clone(_),
			) => Cursor::Pointer,
			None if self.lasso => match self.state {
				State::Idle if self.over => Cursor::Move,
				State::Pointing { press: Press::Shape { .. } | Press::Area, .. } => Cursor::Move,
				_ => Cursor::Crosshair,
			},
			None => Cursor::Default,
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Code, PointerType};

	use super::*;
	use crate::{
		editor::{
			Pointer,
			tools::{
				geo::tests::{core, drag, feed, mouse},
				route::pointer,
			},
		},
		model::{BoldSpans, Form, Geo, Label, Stroke},
	};

	/// A pen event at view point (`x`, `y`) at `time`.
	fn pen(x: f64, y: f64, time: f64) -> Pointer {
		pointer(PointerType::Pen, 1, x, y, time)
	}

	/// A `w`×`h` rectangle at page (`x`, `y`), committed.
	fn rect(core: &mut Core, x: f64, y: f64, w: f64, h: f64) -> Id {
		let geo = Geo {
			form: Form::Rect,
			w,
			h,
			stroke: Stroke::default(),
			fill: None,
			label: Label::default(),
			fill_style: Default::default(),
			grown: DVec2::ZERO,
		};
		let shape = core.new_shape(Kind::Geo(geo), DVec2::new(x, y));
		let id = shape.id;
		core.commit(Change::from(Op::Put(shape)));
		core.mark();
		id
	}

	fn at(core: &Core, id: Id) -> DVec2 {
		let s = core.doc.shape(id).expect("present");
		DVec2::new(s.x, s.y)
	}

	#[test]
	fn a_note_clone_handle_clicks_to_a_neighbour_and_drags_one_out() {
		let mut core = core();
		let id = rect(&mut core, 100.0, 100.0, 200.0, 200.0);
		let mut s = core.doc.shape(id).expect("present").clone();
		if let Kind::Geo(g) = &mut s.kind {
			g.form = Form::Note;
		}
		core.commit(Change::from(Op::Put(s)));
		core.mark();
		let handles = |core: &mut Core| {
			core.set_selection(vec![id]);
			let sel = core.selection_chrome().expect("selected");
			clone_handles(&sel.corners.map(|p| core.camera.to_view(p)))
		};
		let click = |select: &mut Select, core: &mut Core, p: DVec2| {
			feed(select, core, 'd', &mouse(p.x, p.y, 0.0));
			feed(select, core, 'u', &mouse(p.x, p.y, 10.0));
			let editing = core.editing.as_ref().expect("editing");
			(editing.id, editing.fresh)
		};
		let mut select = Select::default();
		let right = handles(&mut core)[1];
		let (made, fresh) = click(&mut select, &mut core, right);
		assert!(fresh && made != id, "a new note, typed on at once");
		assert_eq!(at(&core, made), DVec2::new(100.0 + 200.0 + note::NOTE_GAP, 100.0));
		crate::editor::edit::end(&mut core);
		let right = handles(&mut core)[1];
		assert_eq!(click(&mut select, &mut core, right), (made, false), "visits the one there");
		assert_eq!(core.doc.snapshot().shapes.len(), 2);
		crate::editor::edit::end(&mut core);
		// The bottom one dragged: a new note, dropped where it lets go.
		let bottom = handles(&mut core)[2];
		feed(&mut select, &mut core, 'd', &mouse(bottom.x, bottom.y, 0.0));
		feed(&mut select, &mut core, 'm', &mouse(bottom.x, bottom.y + 50.0, 10.0));
		feed(&mut select, &mut core, 'm', &mouse(bottom.x, bottom.y + 100.0, 20.0));
		feed(&mut select, &mut core, 'u', &mouse(bottom.x, bottom.y + 100.0, 30.0));
		let pulled = core.editing.as_ref().expect("editing").id;
		assert_ne!(pulled, made);
		assert_eq!(at(&core, pulled), DVec2::new(100.0, 100.0 + 200.0 + note::NOTE_GAP + 100.0));
		assert_eq!(core.doc.snapshot().shapes.len(), 3);
	}

	#[test]
	fn a_lasso_started_on_an_unselected_shape_captures_what_it_encloses() {
		let mut core = core();
		let crossed = rect(&mut core, 100.0, 100.0, 100.0, 100.0);
		let inside = rect(&mut core, 400.0, 100.0, 50.0, 50.0);
		let mut lasso = Select::lasso();
		// From the middle of `crossed` out around `inside` and back: the loop
		// crosses `crossed` but holds only `inside`.
		let path = [
			pen(150.0, 150.0, 0.0),
			pen(380.0, 80.0, 10.0),
			pen(480.0, 80.0, 20.0),
			pen(480.0, 180.0, 30.0),
			pen(380.0, 180.0, 40.0),
			pen(150.0, 150.0, 50.0),
		];
		feed(&mut lasso, &mut core, 'd', &path[0]);
		for p in &path[1..4] {
			feed(&mut lasso, &mut core, 'm', p);
		}
		assert_eq!(core.selection, vec![inside], "captured while drawing");
		assert!(core.handles_hidden, "no handles while the loop is drawn");
		assert!(!core.overlay.lasso.is_empty());
		for p in &path[4..] {
			feed(&mut lasso, &mut core, 'm', p);
		}
		feed(&mut lasso, &mut core, 'u', &path[5]);
		assert_eq!(core.selection, vec![inside]);
		assert_eq!(at(&core, crossed), DVec2::new(100.0, 100.0), "the shape under the press stays");
		assert!(core.overlay.lasso.is_empty() && !core.handles_hidden);
		assert!(!lasso.created(), "the tool stays the lasso");

		// A drag on the selection moves it.
		drag(&mut lasso, &mut core, &[
			pen(420.0, 120.0, 100.0),
			pen(440.0, 140.0, 110.0),
			pen(470.0, 170.0, 120.0),
		]);
		assert_eq!(at(&core, inside), DVec2::new(450.0, 150.0));
		assert_eq!(core.selection, vec![inside]);
	}

	#[test]
	fn a_lasso_tap_selects_the_shape_under_the_tip() {
		let mut core = core();
		let a = rect(&mut core, 100.0, 100.0, 100.0, 100.0);
		let b = rect(&mut core, 400.0, 100.0, 100.0, 100.0);
		let mut lasso = Select::lasso();
		drag(&mut lasso, &mut core, &[pen(100.0, 150.0, 0.0), pen(101.0, 150.0, 10.0)]);
		assert_eq!(core.selection, vec![a]);
		let shift = Pointer {
			mods: Modifiers { shift: true, ..Modifiers::default() },
			..pen(400.0, 150.0, 100.0)
		};
		drag(&mut lasso, &mut core, &[shift.clone(), shift]);
		assert_eq!(core.selection, vec![a, b], "Shift adds");
		drag(&mut lasso, &mut core, &[pen(300.0, 400.0, 200.0), pen(300.0, 400.0, 210.0)]);
		assert!(core.selection.is_empty(), "a tap on nothing clears");
		assert_eq!(at(&core, a), DVec2::new(100.0, 100.0));
	}

	#[test]
	fn the_lasso_never_makes_text_on_a_double_tap() {
		let mut core = core();
		let mut lasso = Select::lasso();
		let tap = Pointer { clicks: 2, ..pen(300.0, 300.0, 0.0) };
		feed(&mut lasso, &mut core, 'd', &tap);
		feed(&mut lasso, &mut core, 'u', &tap);
		assert!(core.doc.snapshot().shapes.is_empty() && core.editing.is_none());
	}

	/// How shape `id`'s page geometry lies against the closed page polygon
	/// `area`: which shapes the brushes decide by bounds alone.
	fn cover(core: &Core, id: Id, area: &[DVec2]) -> geom::flatten::Cover {
		let skeleton = core.skeleton(id).expect("present");
		let page = skeleton.transformed(&core.doc.transform(id));
		Region::new(area.to_vec()).cover(page.bounds().expect("geometry"))
	}

	#[test]
	fn a_concave_lasso_captures_by_containment_then_by_length() {
		use geom::flatten::Cover;

		let mut core = core();
		// A "U" whose notch spans x 160..340 down to y 340; the closing edge
		// runs up x = 100.
		let notch = rect(&mut core, 200.0, 150.0, 100.0, 100.0);
		let base = rect(&mut core, 180.0, 360.0, 140.0, 25.0);
		// Across the left side: 190 of 260 inside (73%)…
		let mostly = rect(&mut core, 80.0, 350.0, 100.0, 30.0);
		// …and 100 of 240 (42%).
		let barely = rect(&mut core, 40.0, 352.0, 100.0, 20.0);
		let corners = [
			(100.0, 100.0),
			(160.0, 100.0),
			(160.0, 340.0),
			(340.0, 340.0),
			(340.0, 100.0),
			(400.0, 100.0),
			(400.0, 400.0),
			(100.0, 400.0),
		];
		let mut path = vec![DVec2::new(100.0, 100.0)];
		for &[a, b] in corners.array_windows() {
			let (a, b) = (DVec2::from(a), DVec2::from(b));
			let steps = (a.distance(b) / 5.0) as usize;
			path.extend((1..=steps).map(|i| a.lerp(b, i as f64 / steps as f64)));
		}
		let mut lasso = Select::lasso();
		for (i, p) in path.iter().enumerate() {
			let phase = if i == 0 { 'd' } else { 'm' };
			feed(&mut lasso, &mut core, phase, &pen(p.x, p.y, i as f64 * 8.0));
		}
		let drawn = core.overlay.lasso.clone();
		assert_eq!(cover(&core, notch, &drawn), Cover::Outside, "the notch, inside the box");
		assert_eq!(cover(&core, base, &drawn), Cover::Inside, "the base, by bounds alone");
		assert_eq!(cover(&core, mostly, &drawn), Cover::Partly);
		assert_eq!(cover(&core, barely, &drawn), Cover::Partly);
		let end = path.last().expect("a path");
		feed(&mut lasso, &mut core, 'u', &pen(end.x, end.y, 1e4));
		let mut selected = core.selection.clone();
		selected.sort_unstable();
		let mut expected = [base, mostly];
		expected.sort_unstable();
		assert_eq!(selected, expected);
	}

	#[test]
	fn a_marquee_touches_what_it_holds_or_crosses() {
		use geom::flatten::Cover;

		let mut core = core();
		let held = rect(&mut core, 100.0, 100.0, 50.0, 50.0);
		let crossed = rect(&mut core, 250.0, 100.0, 100.0, 50.0);
		let beside = rect(&mut core, 350.0, 200.0, 40.0, 40.0);
		// Around the marquee, hollow: its outline stays outside.
		let around = rect(&mut core, 20.0, 20.0, 400.0, 400.0);
		let mut marquee = Select::default();
		feed(&mut marquee, &mut core, 'd', &mouse(50.0, 50.0, 0.0));
		feed(&mut marquee, &mut core, 'm', &mouse(300.0, 300.0, 10.0));
		let area = DRect::new(50.0, 50.0, 250.0, 250.0).corners();
		assert_eq!(cover(&core, held, &area), Cover::Inside, "by bounds alone");
		assert_eq!(cover(&core, crossed, &area), Cover::Partly);
		assert_eq!(cover(&core, beside, &area), Cover::Outside);
		assert_eq!(cover(&core, around, &area), Cover::Partly);
		feed(&mut marquee, &mut core, 'u', &mouse(300.0, 300.0, 20.0));
		let mut selected = core.selection.clone();
		selected.sort_unstable();
		let mut expected = [held, crossed];
		expected.sort_unstable();
		assert_eq!(selected, expected);
	}

	/// A `w`×`h` text box at page (`x`, `y`) in a `size` font, autosized,
	/// committed.
	fn text(core: &mut Core, x: f64, y: f64, w: f64, h: f64, size: f32) -> Id {
		let style = crate::model::TextStyle { size, ..crate::model::TextStyle::default() };
		let kind = Kind::Text(crate::model::Text {
			text: "hello world".into(),
			w,
			h,
			style,
			autosize: true,
			bold: BoldSpans::NONE,
		});
		let shape = core.new_shape(kind, DVec2::new(x, y));
		let id = shape.id;
		core.commit(Change::from(Op::Put(shape)));
		core.mark();
		id
	}

	fn text_of(core: &Core, id: Id) -> crate::model::Text {
		match &core.doc.shape(id).expect("present").kind {
			Kind::Text(t) => t.clone(),
			_ => unreachable!("a text box"),
		}
	}

	/// A filled `w`×`h` rectangle at page (`x`, `y`), committed.
	fn solid(core: &mut Core, x: f64, y: f64, w: f64, h: f64) -> Id {
		let id = rect(core, x, y, w, h);
		let mut s = core.doc.shape(id).expect("present").clone();
		if let Kind::Geo(g) = &mut s.kind {
			g.fill = Some(crate::model::Color::Swatch(crate::model::Swatch::PALE));
		}
		core.commit(Change::from(Op::Put(s)));
		core.mark();
		id
	}

	/// `ids` grouped (the group at the origin, so they keep their places).
	fn group(core: &mut Core, ids: &[Id]) -> Id {
		let g = core.new_shape(Kind::Group, DVec2::ZERO);
		let gid = g.id;
		let mut ops = vec![Op::Put(g)];
		for &id in ids {
			let mut s = core.doc.shape(id).expect("present").clone();
			s.parent = Some(gid);
			ops.push(Op::Put(s));
		}
		core.commit(Change { ops });
		core.mark();
		gid
	}

	fn with(mods: Modifiers, p: Pointer) -> Pointer {
		Pointer { mods, ..p }
	}

	const SHIFT: Modifiers = Modifiers {
		shift:     true,
		secondary: false,
		alt:       false,
		primary:   false,
		alt_right: false,
	};

	#[test]
	fn a_text_box_scales_its_font_from_a_corner_and_rewraps_from_a_side() {
		let mut core = core();
		let id = text(&mut core, 100.0, 100.0, 100.0, 30.0, 20.0);
		core.set_selection(vec![id]);
		let mut select = Select::default();
		// The corner dragged twice as far right as down: the proportions
		// hold and the font grows with the box.
		feed(&mut select, &mut core, 'd', &mouse(200.0, 130.0, 0.0));
		feed(&mut select, &mut core, 'm', &mouse(250.0, 135.0, 10.0));
		feed(&mut select, &mut core, 'm', &mouse(300.0, 140.0, 20.0));
		assert_eq!(core.refit, [id], "the host refits it to its text");
		feed(&mut select, &mut core, 'u', &mouse(300.0, 140.0, 30.0));
		let t = text_of(&core, id);
		assert!((t.style.size - 40.0).abs() < 1e-4, "{}", t.style.size);
		assert!((t.w - 200.0).abs() < 1e-9 && (t.h - 60.0).abs() < 1e-9 && t.autosize);
		assert_eq!(at(&core, id), DVec2::new(100.0, 100.0), "the opposite corner stays");
		assert!(core.undo());

		// The right side, Shift or not: a new width to wrap in, same font.
		let side = |x: f64, t: f64| with(SHIFT, mouse(x, 115.0, t));
		drag(&mut select, &mut core, &[side(200.0, 100.0), side(230.0, 110.0), side(260.0, 120.0)]);
		let t = text_of(&core, id);
		assert!((t.style.size - 20.0).abs() < 1e-6 && !t.autosize);
		assert!((t.w - 160.0).abs() < 1e-9 && (t.h - 30.0).abs() < 1e-9, "{} × {}", t.w, t.h);
		assert!(core.refit.is_empty(), "nothing is left to refit once it lifts");
	}

	#[test]
	fn a_group_holding_text_scales_evenly_with_its_fonts() {
		let mut core = core();
		let r = rect(&mut core, 100.0, 100.0, 100.0, 100.0);
		let t = text(&mut core, 250.0, 100.0, 100.0, 30.0, 20.0);
		let g = group(&mut core, &[r, t]);
		core.set_selection(vec![g]);
		let mut select = Select::default();
		// The box spans 100..350 × 100..200; its right side doubles it, and
		// the height follows about the middle.
		drag(&mut select, &mut core, &[
			mouse(350.0, 150.0, 0.0),
			mouse(500.0, 150.0, 10.0),
			mouse(600.0, 150.0, 20.0),
		]);
		let frame = core.page_frame(r).expect("present");
		assert!(
			(frame.x - 100.0).abs() < 1e-9
				&& (frame.y - 50.0).abs() < 1e-9
				&& (frame.w - 200.0).abs() < 1e-9
				&& (frame.h - 200.0).abs() < 1e-9,
			"{frame:?}"
		);
		assert!((text_of(&core, t).style.size - 40.0).abs() < 1e-4);
	}

	#[test]
	fn images_and_shapes_turned_off_the_box_keep_their_proportions() {
		let mut core = core();
		let image = crate::model::Image {
			asset: crate::model::AssetId(1),
			w:     200.0,
			h:     100.0,
			crop:  None,
		};
		let shape = core.new_shape(Kind::Image(image), DVec2::new(100.0, 100.0));
		let id = shape.id;
		core.commit(Change::from(Op::Put(shape)));
		core.set_selection(vec![id]);
		let mut select = Select::default();
		// Dragged only rightwards: the height follows.
		drag(&mut select, &mut core, &[
			mouse(300.0, 200.0, 0.0),
			mouse(350.0, 200.0, 10.0),
			mouse(500.0, 200.0, 20.0),
		]);
		let frame = core.page_frame(id).expect("present");
		assert!((frame.w - 400.0).abs() < 1e-9 && (frame.h - 200.0).abs() < 1e-9, "{frame:?}");

		// A turned rectangle beside an upright one: a sideways drag would
		// shear it, so the pair scales evenly.
		let mut core = self::core();
		let a = rect(&mut core, 100.0, 100.0, 100.0, 100.0);
		let b = rect(&mut core, 300.0, 100.0, 100.0, 100.0);
		let mut turned = core.doc.shape(b).expect("present").clone();
		turned.rotation = PI / 6.0;
		core.commit(Change::from(Op::Put(turned)));
		core.set_selection(vec![a, b]);
		let before = core.union_frame(&[a, b]).expect("present");
		let right = DVec2::new(before.right(), before.center().y);
		drag(&mut select, &mut core, &[
			mouse(right.x, right.y, 100.0),
			mouse(right.x + 50.0, right.y, 110.0),
			mouse(right.x + before.w, right.y, 120.0),
		]);
		let after = core.union_frame(&[a, b]).expect("present");
		assert!((after.w / before.w - 2.0).abs() < 1e-6, "{before:?} → {after:?}");
		assert!((after.h / before.h - 2.0).abs() < 1e-6, "{before:?} → {after:?}");
	}

	#[test]
	fn a_tiny_box_keeps_a_corner_handle_and_moves_from_inside() {
		let mut core = core();
		let id = rect(&mut core, 100.0, 100.0, 12.0, 12.0);
		core.set_selection(vec![id]);
		let sel = core.selection_chrome().expect("selected");
		let shown = sel.handles(&sel.corners);
		assert_eq!(shown.resize, [false, false, true, false, false, false, false, false]);
		assert!(!shown.rotate && shown.edges == [false; 4]);
		// Just outside the bottom-right corner resizes…
		let mouse_at = |x, y| Select::handle_at(&core, DVec2::new(x, y), PointerType::Mouse);
		assert_eq!(mouse_at(115.0, 115.0), Some(Handle::Resize(2)));
		// …the middle moves, and so does the top-left corner, which shows no
		// handle (nor a rotate zone).
		assert_eq!(mouse_at(106.0, 106.0), None);
		assert_eq!(mouse_at(99.0, 99.0), None);
		assert_eq!(mouse_at(90.0, 90.0), None);
		let mut select = Select::default();
		drag(&mut select, &mut core, &[
			mouse(106.0, 106.0, 0.0),
			mouse(126.0, 106.0, 10.0),
			mouse(156.0, 106.0, 20.0),
		]);
		assert_eq!(at(&core, id), DVec2::new(150.0, 100.0));
	}

	#[test]
	fn a_finger_reaches_handles_from_further_and_only_a_mouse_rotates_off_a_corner() {
		let mut core = core();
		let id = rect(&mut core, 100.0, 100.0, 200.0, 200.0);
		core.set_selection(vec![id]);
		let at = |x, y, device| Select::handle_at(&core, DVec2::new(x, y), device);
		let off = (314.0, 314.0);
		assert_eq!(at(off.0, off.1, PointerType::Touch), Some(Handle::Resize(2)));
		assert_eq!(at(off.0, off.1, PointerType::Pen), None);
		assert_eq!(at(off.0, off.1, PointerType::Mouse), Some(Handle::Corner(2)));
		// The zones lie outside the corners on both axes, up to ROTATE_ZONE.
		assert_eq!(at(90.0, 90.0, PointerType::Mouse), Some(Handle::Corner(0)));
		assert_eq!(at(310.0, 90.0, PointerType::Mouse), Some(Handle::Corner(1)));
		assert_eq!(at(90.0, 310.0, PointerType::Mouse), Some(Handle::Corner(3)));
		assert_eq!(at(90.0, 120.0, PointerType::Mouse), None, "beside the box");
		assert_eq!(at(83.0, 83.0, PointerType::Mouse), None, "too far out");
	}

	#[test]
	fn a_click_on_a_selected_group_enters_it() {
		let mut core = core();
		let a = solid(&mut core, 100.0, 100.0, 100.0, 100.0);
		let b = solid(&mut core, 300.0, 100.0, 100.0, 100.0);
		let g = group(&mut core, &[a, b]);
		let mut select = Select::default();
		let click = |select: &mut Select, core: &mut Core, p: Pointer| {
			drag(select, core, &[p.clone(), p]);
		};
		click(&mut select, &mut core, mouse(150.0, 150.0, 0.0));
		assert_eq!(core.selection, [g], "the first click selects the group");
		click(&mut select, &mut core, mouse(350.0, 150.0, 100.0));
		assert_eq!((core.selection.clone(), core.focus), (vec![b], Some(g)), "the next one enters");
		// The double click's second press has nothing more to do.
		let second = Pointer { clicks: 2, ..mouse(350.0, 150.0, 150.0) };
		click(&mut select, &mut core, second);
		assert_eq!(core.selection, [b]);
		assert!(core.editing.is_none());

		// ⌘ reaches into an unentered group at once.
		click(&mut select, &mut core, mouse(800.0, 600.0, 1000.0));
		assert_eq!(core.focus, None);
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		click(&mut select, &mut core, with(cmd, mouse(150.0, 150.0, 2000.0)));
		assert_eq!((core.selection.clone(), core.focus), (vec![a], Some(g)));
	}

	#[test]
	fn primary_click_enters_a_nested_hollow_shape_and_toggles_it_from_its_edge() {
		let mut core = core();
		let a = rect(&mut core, 100.0, 100.0, 100.0, 100.0);
		let b = solid(&mut core, 300.0, 100.0, 100.0, 100.0);
		let inner = group(&mut core, &[a, b]);
		let c = solid(&mut core, 500.0, 100.0, 100.0, 100.0);
		group(&mut core, &[inner, c]);
		let mut select = Select::default();
		let primary = Modifiers { primary: true, ..Modifiers::default() };
		feed(&mut select, &mut core, 'd', &with(primary, mouse(150.0, 150.0, 0.0)));
		// Releasing Ctrl before the mouse doesn't turn the click into a plain
		// one.
		feed(&mut select, &mut core, 'u', &mouse(150.0, 150.0, 10.0));
		assert_eq!(core.selection, [a]);
		assert_eq!(core.focus, Some(inner));
		let edge = with(primary, mouse(100.0, 150.0, 100.0));
		drag(&mut select, &mut core, &[edge.clone(), edge]);
		assert!(core.selection.is_empty());
		assert_eq!(core.focus, None);
	}

	#[test]
	fn primary_click_replaces_selected_ancestors_but_keeps_unrelated_shapes() {
		let mut core = core();
		let a = solid(&mut core, 100.0, 100.0, 100.0, 100.0);
		let b = rect(&mut core, 300.0, 100.0, 100.0, 100.0);
		let inner = group(&mut core, &[a, b]);
		let c = solid(&mut core, 500.0, 100.0, 100.0, 100.0);
		let outer = group(&mut core, &[inner, c]);
		let other = solid(&mut core, 700.0, 100.0, 100.0, 100.0);
		let mut select = Select::default();
		let click = |core: &mut Core, select: &mut Select, mods, x, t| {
			let p = with(mods, mouse(x, 150.0, t));
			drag(select, core, &[p.clone(), p]);
		};
		let primary = Modifiers { primary: true, ..Modifiers::default() };
		click(&mut core, &mut select, Modifiers::default(), 150.0, 0.0);
		click(&mut core, &mut select, SHIFT, 750.0, 100.0);
		assert_eq!(core.selection, [outer, other]);
		click(&mut core, &mut select, primary, 350.0, 200.0);
		assert_eq!(core.selection, [other, b], "the hollow leaf, not either group");
		click(&mut core, &mut select, primary, 150.0, 300.0);
		assert_eq!(core.selection, [other, b, a]);
		assert_eq!(core.focus, None);
		click(&mut core, &mut select, SHIFT, 550.0, 400.0);
		assert_eq!(core.selection, [other, outer], "the group replaces both descendants");
		click(&mut core, &mut select, primary, 150.0, 500.0);
		assert_eq!(core.selection, [other, a]);
		click(&mut core, &mut select, primary, 750.0, 600.0);
		assert_eq!(core.selection, [a]);
		assert_eq!(core.focus, Some(inner));
	}

	#[test]
	fn a_plain_drag_moves_picks_from_different_groups_without_their_siblings() {
		let mut core = core();
		let a = solid(&mut core, 100.0, 100.0, 100.0, 100.0);
		let b = solid(&mut core, 300.0, 100.0, 100.0, 100.0);
		let g = group(&mut core, &[a, b]);
		let c = solid(&mut core, 500.0, 100.0, 100.0, 100.0);
		let mut select = Select::default();
		let primary = Modifiers { primary: true, ..Modifiers::default() };
		for (x, t) in [(150.0, 0.0), (550.0, 100.0)] {
			let p = with(primary, mouse(x, 150.0, t));
			drag(&mut select, &mut core, &[p.clone(), p]);
		}
		assert_eq!((core.selection.clone(), core.focus), (vec![a, c], None));
		drag(&mut select, &mut core, &[
			mouse(150.0, 150.0, 1000.0),
			mouse(170.0, 160.0, 1010.0),
			mouse(180.0, 175.0, 1020.0),
		]);
		assert_eq!(at(&core, a), DVec2::new(130.0, 125.0));
		assert_eq!(at(&core, c), DVec2::new(530.0, 125.0));
		assert_eq!(at(&core, b), DVec2::new(300.0, 100.0), "the group's other child stays");
		assert_eq!(core.selection, [a, c]);

		// A plain click then narrows to the shape, inside its group.
		let p = mouse(180.0, 175.0, 2000.0);
		drag(&mut select, &mut core, &[p.clone(), p]);
		assert_eq!((core.selection.clone(), core.focus), (vec![a], Some(g)));
	}

	#[test]
	fn a_click_inside_a_hollow_shape_selects_the_smallest() {
		let mut core = core();
		let outer = rect(&mut core, 100.0, 100.0, 400.0, 400.0);
		let inner = rect(&mut core, 200.0, 200.0, 100.0, 100.0);
		let mut select = Select::default();
		let click = |select: &mut Select, core: &mut Core, p: Pointer| {
			drag(select, core, &[p.clone(), p]);
		};
		click(&mut select, &mut core, mouse(250.0, 250.0, 0.0));
		assert_eq!(core.selection, [inner]);
		click(&mut select, &mut core, mouse(150.0, 400.0, 100.0));
		assert_eq!(core.selection, [outer]);
		click(&mut select, &mut core, with(SHIFT, mouse(250.0, 250.0, 200.0)));
		assert_eq!(core.selection, [outer, inner], "Shift adds");
		click(&mut select, &mut core, with(SHIFT, mouse(800.0, 700.0, 300.0)));
		assert_eq!(core.selection, [outer, inner], "Shift on nothing keeps the selection");
		click(&mut select, &mut core, mouse(800.0, 700.0, 400.0));
		assert!(core.selection.is_empty());
		// A drag from inside still draws a marquee.
		drag(&mut select, &mut core, &[
			mouse(210.0, 210.0, 500.0),
			mouse(250.0, 250.0, 510.0),
			mouse(320.0, 320.0, 520.0),
		]);
		assert_eq!(core.selection, [inner]);
	}

	#[test]
	fn a_click_on_the_selected_text_box_edits_it() {
		let mut core = core();
		let id = text(&mut core, 100.0, 100.0, 200.0, 40.0, 20.0);
		let mut select = Select::default();
		let click = |select: &mut Select, core: &mut Core, p: Pointer| {
			drag(select, core, &[p.clone(), p]);
		};
		click(&mut select, &mut core, mouse(150.0, 120.0, 0.0));
		assert_eq!(core.selection, [id]);
		assert!(core.editing.is_none(), "the first click selects");
		// A drag moves it, without editing.
		drag(&mut select, &mut core, &[
			mouse(150.0, 120.0, 500.0),
			mouse(160.0, 120.0, 510.0),
			mouse(170.0, 120.0, 520.0),
		]);
		assert!(core.editing.is_none());
		click(&mut select, &mut core, mouse(180.0, 120.0, 1000.0));
		assert_eq!(core.editing.as_ref().map(|e| e.id), Some(id));
	}

	#[test]
	fn a_double_click_on_a_text_box_side_autosizes_it_again() {
		let mut core = core();
		let id = text(&mut core, 100.0, 100.0, 200.0, 40.0, 20.0);
		let mut fixed = core.doc.shape(id).expect("present").clone();
		if let Kind::Text(t) = &mut fixed.kind {
			t.autosize = false;
		}
		core.commit(Change::from(Op::Put(fixed)));
		core.set_selection(vec![id]);
		let mut select = Select::default();
		let p = mouse(300.0, 120.0, 0.0);
		drag(&mut select, &mut core, &[p.clone(), p]);
		let second = Pointer { clicks: 2, ..mouse(300.0, 120.0, 100.0) };
		feed(&mut select, &mut core, 'd', &second);
		assert!(text_of(&core, id).autosize);
		assert_eq!(core.refit, [id]);
		assert!(core.editing.is_none());
		feed(&mut select, &mut core, 'u', &second);
	}

	/// A line through page `points` (its origin at the first), committed.
	fn polyline(core: &mut Core, points: &[DVec2]) -> Id {
		let (o, n) = (points[0], points.len());
		let line = crate::model::Line {
			start:     DVec2::ZERO,
			end:       points[n - 1] - o,
			waypoints: points[1..n - 1].iter().map(|&p| p - o).collect(),
			spline:    false,
			stroke:    Stroke::default(),
			heads:     crate::model::Heads::default(),
		};
		let shape = core.new_shape(Kind::Line(line), o);
		let id = shape.id;
		core.commit(Change::from(Op::Put(shape)));
		core.mark();
		id
	}

	fn line_of(core: &Core, id: Id) -> crate::model::Line {
		match &core.doc.shape(id).expect("present").kind {
			Kind::Line(l) => l.clone(),
			other => panic!("a line, got {other:?}"),
		}
	}

	#[test]
	fn an_add_handle_drag_inserts_a_point_where_it_is_dragged() {
		let mut core = core();
		let points = [DVec2::new(100.0, 100.0), DVec2::new(300.0, 100.0), DVec2::new(300.0, 300.0)];
		let id = polyline(&mut core, &points);
		core.set_selection(vec![id]);
		let sel = core.selection_chrome().expect("selected");
		assert_eq!(sel.vertices, [DVec2::new(300.0, 100.0)]);
		assert_eq!(sel.adds, [Some(DVec2::new(200.0, 100.0)), Some(DVec2::new(300.0, 200.0))]);
		let mut select = Select::default();
		drag(&mut select, &mut core, &[
			mouse(300.0, 200.0, 0.0),
			mouse(320.0, 210.0, 10.0),
			mouse(340.0, 220.0, 20.0),
		]);
		let l = line_of(&core, id);
		assert_eq!(l.waypoints, [DVec2::new(200.0, 0.0), DVec2::new(240.0, 120.0)]);
		assert_eq!((l.start, l.end), (DVec2::ZERO, DVec2::new(200.0, 200.0)));
		assert!(core.undo());
		assert_eq!(line_of(&core, id).waypoints, [DVec2::new(200.0, 0.0)], "one undo step");
	}

	#[test]
	fn flips_resizes_and_turns_carry_a_lines_points() {
		let mut core = core();
		let points = [DVec2::new(10.0, 20.0), DVec2::new(50.0, 70.0), DVec2::new(110.0, 20.0)];
		let id = polyline(&mut core, &points);
		let shape = core.doc.shape(id).expect("present").clone();
		// `s` committed in place of the line: its points on the page.
		let page = |core: &mut Core, s: Shape| -> Vec<DVec2> {
			core.commit(Change::from(Op::Put(s)));
			let m = core.doc.transform(id);
			geom::line_points(&line_of(core, id))
				.into_iter()
				.map(|p| m.transform_point2(p))
				.collect()
		};
		let near = |a: &[DVec2], b: &[DVec2]| {
			a.len() == b.len() && a.iter().zip(b).all(|(p, q)| p.distance(*q) < 1e-6)
		};
		let flipped = transform::flip(&core, &shape, true, DVec2::new(60.0, 0.0));
		let flipped = page(&mut core, flipped);
		let want = [DVec2::new(110.0, 20.0), DVec2::new(70.0, 70.0), DVec2::new(10.0, 20.0)];
		assert!(near(&flipped, &want), "{flipped:?}");
		core.commit(Change::from(Op::Put(shape.clone())));
		let at = DVec2::new(10.0, 20.0);
		let m = DAffine2::from_translation(at)
			* DAffine2::from_scale(DVec2::new(2.0, 1.0))
			* DAffine2::from_translation(-at);
		let wide = transform::scale(&core, &shape, core.doc.transform(id), &m, false);
		let wide = page(&mut core, wide);
		let want = [DVec2::new(10.0, 20.0), DVec2::new(90.0, 70.0), DVec2::new(210.0, 20.0)];
		assert!(near(&wide, &want), "{wide:?}");
		core.commit(Change::from(Op::Put(shape.clone())));
		let turned = transform::rotate(&core, &shape, at, PI / 2.0);
		let turned = page(&mut core, turned);
		let want = points.map(|p| at + DVec2::from_angle(PI / 2.0).rotate(p - at));
		assert!(near(&turned, &want), "{turned:?}");
	}

	#[test]
	fn a_short_span_offers_no_add_handle() {
		let mut core = core();
		let points = [DVec2::new(100.0, 100.0), DVec2::new(120.0, 100.0), DVec2::new(300.0, 100.0)];
		let id = polyline(&mut core, &points);
		core.set_selection(vec![id]);
		let sel = core.selection_chrome().expect("selected");
		assert_eq!(sel.adds, [None, Some(DVec2::new(210.0, 100.0))]);
		core.camera.zoom = 4.0;
		let sel = core.selection_chrome().expect("selected");
		assert!(sel.adds[0].is_some(), "zoomed in, it has room");
	}

	#[test]
	fn a_double_click_on_a_line_point_removes_it() {
		let mut core = core();
		let points = [DVec2::new(100.0, 100.0), DVec2::new(200.0, 160.0), DVec2::new(300.0, 100.0)];
		let id = polyline(&mut core, &points);
		core.set_selection(vec![id]);
		let mut select = Select::default();
		let double = |select: &mut Select, core: &mut Core, x: f64, y: f64, t: f64| {
			let p = mouse(x, y, t);
			drag(select, core, &[p.clone(), p]);
			let second = Pointer { clicks: 2, ..mouse(x, y, t + 100.0) };
			feed(select, core, 'd', &second);
			feed(select, core, 'u', &second);
		};
		// An end has no point to give up.
		double(&mut select, &mut core, 300.0, 100.0, 0.0);
		assert_eq!(line_of(&core, id).waypoints, [DVec2::new(100.0, 60.0)]);
		double(&mut select, &mut core, 200.0, 160.0, 1000.0);
		let l = line_of(&core, id);
		assert!(l.waypoints.is_empty());
		assert_eq!((l.start, l.end), (DVec2::ZERO, DVec2::new(200.0, 0.0)));
		assert!(core.undo());
		assert_eq!(line_of(&core, id).waypoints, [DVec2::new(100.0, 60.0)]);
	}

	#[test]
	fn a_dragged_label_slides_along_its_arrow_clear_of_the_heads_and_snaps_to_the_middle() {
		let mut core = core();
		let arrow = crate::model::Arrow {
			start:     crate::model::Terminal { point: DVec2::ZERO, bind: None },
			end:       crate::model::Terminal { point: DVec2::new(400.0, 0.0), bind: None },
			route:     crate::model::Route::Straight,
			bend:      None,
			waypoints: Vec::new(),
			stroke:    Stroke::default(),
			heads:     crate::model::Heads {
				start: crate::model::Head::Dot,
				end:   crate::model::Head::Filled,
				size:  None,
			},
			label:     "label".into(),
			label_at:  0.5,
		};
		let shape = core.new_shape(Kind::Arrow(arrow), DVec2::new(100.0, 100.0));
		let id = shape.id;
		core.commit(Change::from(Op::Put(shape)));
		core.mark();
		core.set_selection(vec![id]);
		let arrow = |core: &Core| match &core.doc.shape(id).expect("present").kind {
			Kind::Arrow(a) => a.clone(),
			other => panic!("an arrow, got {other:?}"),
		};
		let mut select = Select::default();
		// Grabbed beside the bend handle in its middle, it follows along…
		drag(&mut select, &mut core, &[mouse(320.0, 104.0, 0.0), mouse(220.0, 104.0, 10.0)]);
		assert!((arrow(&core).label_at - 0.25).abs() < 1e-9);
		// …snaps back to the middle near it…
		drag(&mut select, &mut core, &[mouse(220.0, 104.0, 100.0), mouse(326.0, 90.0, 110.0)]);
		assert_eq!(arrow(&core).label_at, 0.5);
		// …and stops short of each headed end, however far it is pulled.
		drag(&mut select, &mut core, &[mouse(320.0, 104.0, 200.0), mouse(900.0, 104.0, 210.0)]);
		let tip = arrow(&core);
		let chip = geom::label_box(&tip).expect("labelled");
		assert!(tip.label_at < 1.0 && chip.max().x < 400.0 - 8.0, "{chip:?}");
		let at = geom::arrow_label_at(&tip) + DVec2::new(100.0, 100.0);
		// A finger slides it too.
		let finger = |x: f64, y: f64, t: f64| pointer(PointerType::Touch, 2, x, y, t);
		drag(&mut select, &mut core, &[
			finger(at.x, at.y + 4.0, 300.0),
			finger(at.x - 300.0, at.y, 310.0),
			finger(-500.0, at.y, 320.0),
		]);
		let tail = arrow(&core);
		let chip = geom::label_box(&tail).expect("labelled");
		assert!(tail.label_at > 0.0 && chip.origin().x > 8.0, "{chip:?}");
		// Each drag is one step; the route never moved.
		assert!(core.undo());
		assert_eq!(arrow(&core).label_at, tip.label_at);
		assert_eq!((tail.start, tail.end), (tip.start, tip.end));
	}

	#[test]
	fn alt_mid_move_turns_it_into_a_copy_and_back() {
		let mut core = core();
		let id = solid(&mut core, 100.0, 100.0, 100.0, 100.0);
		let alt = Modifiers { alt: true, ..Modifiers::default() };
		let count = |core: &Core| core.doc.snapshot().shapes.len();
		let mut select = Select::default();
		feed(&mut select, &mut core, 'd', &mouse(150.0, 150.0, 0.0));
		feed(&mut select, &mut core, 'm', &mouse(200.0, 150.0, 10.0));
		feed(&mut select, &mut core, 'm', &mouse(250.0, 150.0, 20.0));
		select.key(&mut core, &Key::Other(Code::AltLeft), alt, true);
		assert_eq!(count(&core), 2);
		assert_eq!(at(&core, id), DVec2::new(100.0, 100.0), "the original goes back");
		let copy = core.selection[0];
		assert_ne!(copy, id);
		assert_eq!(at(&core, copy), DVec2::new(200.0, 100.0), "the copy carries on");
		feed(&mut select, &mut core, 'm', &with(alt, mouse(300.0, 150.0, 30.0)));
		assert_eq!(at(&core, copy), DVec2::new(250.0, 100.0));
		// Let go of ⌥ (seen on the next move): the copy goes, the original
		// moves again.
		feed(&mut select, &mut core, 'm', &mouse(310.0, 150.0, 40.0));
		assert_eq!(count(&core), 1);
		assert_eq!((core.selection.clone(), at(&core, id)), (vec![id], DVec2::new(260.0, 100.0)));
		feed(&mut select, &mut core, 'u', &mouse(310.0, 150.0, 50.0));
		assert!(core.undo());
		assert_eq!((count(&core), at(&core, id)), (1, DVec2::new(100.0, 100.0)), "one undo step");
	}

	#[test]
	fn a_modifier_pressed_mid_drag_applies_at_once() {
		let mut core = core();
		let id = solid(&mut core, 100.0, 100.0, 100.0, 100.0);
		let mut select = Select::default();
		feed(&mut select, &mut core, 'd', &mouse(150.0, 150.0, 0.0));
		feed(&mut select, &mut core, 'm', &mouse(200.0, 170.0, 10.0));
		feed(&mut select, &mut core, 'm', &mouse(250.0, 170.0, 20.0));
		assert_eq!(at(&core, id), DVec2::new(200.0, 120.0));
		// Shift goes down without the pointer moving: the move locks to x.
		assert!(!select.key(&mut core, &Key::Other(Code::ShiftLeft), SHIFT, true));
		assert_eq!(at(&core, id), DVec2::new(200.0, 100.0));
		feed(&mut select, &mut core, 'u', &with(SHIFT, mouse(250.0, 170.0, 30.0)));
	}

	/// Prints a lasso's per-move cost on a dense hand sketch (1000 strokes
	/// of 150 points over 2000×2000, a 400-point loop around half of them):
	/// `cango test -p stencil-canvas --release -- --ignored lasso_cost
	/// --nocapture`.
	#[test]
	#[ignore = "measurement"]
	fn lasso_cost() {
		use std::{sync::Arc, time::Instant};

		use crate::model::{Easing, Ink, InkPoint, Pen, Pressure, Snapshot, ZIndex};

		let mut seed = 42_u64;
		let mut unit = move || {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			(seed >> 11) as f64 / (1_u64 << 53) as f64
		};
		let shapes = (0..1000_u64)
			.map(|i| {
				let (mut p, mut heading) = (DVec2::ZERO, unit() * 2.0 * PI);
				let points: Arc<[InkPoint]> = (0..150)
					.map(|_| {
						heading += (unit() - 0.5) * 0.6;
						p += DVec2::from_angle(heading) * 1.5;
						InkPoint { x: p.x as f32, y: p.y as f32, pressure: 0.5 }
					})
					.collect();
				let ink = Ink {
					pen: Pen::Ink,
					color: crate::model::Color::default(),
					size: 3.0,
					points,
					pressure: Pressure::Simulated,
					thinning: 0.5,
					smoothing: 0.5,
					streamline: 0.4,
					easing: Easing::Pen,
					nib: None,
					closed: false,
					fill: None,
					fill_style: Default::default(),
				};
				let mut s = Shape::new(Id(i + 1), ZIndex::first(), Kind::Ink(ink));
				(s.x, s.y) = (unit() * 1900.0 + 50.0, unit() * 1900.0 + 50.0);
				s
			})
			.collect();
		let mut core = Core::new(Snapshot { shapes, ..Snapshot::default() }, 7);
		core.camera.zoom = 0.5;
		let mut lasso = Select::lasso();
		// A wobbly loop around the left half, in view px at zoom ½.
		let loop_at = |i: usize| {
			let t = i as f64 / 400.0 * 2.0 * PI;
			let wobble = 1.0 + 0.03 * (t * 7.0).sin();
			DVec2::new(250.0 - 260.0 * t.cos() * wobble, 500.0 - 520.0 * t.sin() * wobble)
		};
		let p = |i: usize| {
			let v = loop_at(i);
			pen(v.x, v.y, i as f64 * 8.0)
		};
		feed(&mut lasso, &mut core, 'd', &p(0));
		let mut times = Vec::with_capacity(400);
		for i in 1..=400 {
			let t = Instant::now();
			feed(&mut lasso, &mut core, 'm', &p(i));
			times.push(t.elapsed());
		}
		let selected = core.selection.len();
		feed(&mut lasso, &mut core, 'u', &p(400));
		let total: std::time::Duration = times.iter().sum();
		let last: std::time::Duration = times[350..].iter().sum::<std::time::Duration>() / 50;
		println!(
			"lasso over 1000 strokes: {:?} per move on average, {last:?} over the last 50, max {:?}; \
			 {selected} captured",
			total / 400,
			times.iter().max().expect("moves"),
		);
	}
}
