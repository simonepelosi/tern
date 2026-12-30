//! Click vertices; close on the first, double click or Enter.

use stencil_math::DVec2;
use stencil_ui::{Cursor, Key, Modifiers};

use super::{
	Gesture, Input,
	geo::{Draft, stroke},
};
use crate::{
	editor::Core,
	geom::DRect,
	model::{Kind, Label, Polygon},
};

/// A click this close (view px) to the first point closes the figure.
pub(super) const CLOSE_PX: f64 = 12.0;
/// Adjacent points closer than this (page units) are one.
pub(super) const DUPLICATE: f64 = 1.0;
/// Shift turns the next side in steps of this angle (15°).
const ANGLE_STEP: f64 = std::f64::consts::PI / 12.0;

/// Points placed by clicks, drawn as a draft until the figure closes.
#[derive(Debug, Default)]
pub(super) struct Clicks {
	/// The placed points, page.
	pub points: Vec<DVec2>,
	/// The pointer, page (the draft follows it).
	pub cursor: Option<DVec2>,
	/// The draft's shape (identity and order), once a point is down.
	pub draft:  Option<Draft>,
}

impl Clicks {
	/// Whether the press at view point `at` lands on the first point.
	pub fn on_first(&self, core: &Core, at: DVec2) -> bool {
		self
			.points
			.first()
			.is_some_and(|&first| core.camera.to_view(first).distance(at) <= CLOSE_PX)
	}

	/// Where the next point goes for `input`: on the first point when the
	/// pointer is over it and `closing` points are down (the draft shows the
	/// figure closed), else the pointer, its side from the last point turned
	/// to the nearest 15° while Shift is held.
	pub fn aim(&self, core: &Core, input: Input<'_>, closing: usize) -> DVec2 {
		if self.points.len() >= closing && self.on_first(core, input.pointer.pos) {
			return self.points[0];
		}
		match self.points.last() {
			Some(&last) if input.pointer.mods.shift => {
				let d = input.page - last;
				let angle = (d.to_angle() / ANGLE_STEP).round() * ANGLE_STEP;
				// Exactly level or plumb at the right angles (cos 90° ≠ 0 in
				// floats).
				let dir = DVec2::from_angle(angle).map(|v| if v.abs() < 1e-12 { 0.0 } else { v });
				last + dir * d.dot(dir).max(0.0)
			},
			_ => input.page,
		}
	}

	/// The placed points without adjacent duplicates (and without a last one
	/// repeating the first).
	pub fn distinct(&self) -> Vec<DVec2> {
		let mut out: Vec<DVec2> = Vec::with_capacity(self.points.len());
		for &p in &self.points {
			if out.last().is_none_or(|last| last.distance(p) >= DUPLICATE) {
				out.push(p);
			}
		}
		if out.len() > 1 && out[0].distance(out[out.len() - 1]) < DUPLICATE {
			out.pop();
		}
		out
	}

	/// Shows the draft through the points and the pointer, the shape `make`
	/// makes of their local points.
	pub fn show(&mut self, core: &mut Core, make: impl FnOnce(&Core, Vec<DVec2>) -> Kind) {
		let mut points = self.points.clone();
		points.extend(self.cursor);
		let Some(draft) = self.place(core, &points, make) else {
			core.overlay.previews.clear();
			return;
		};
		core.overlay.previews = vec![draft.preview(1.0)];
	}

	/// Commits the shape `make` makes of `points` (page), selected, as one
	/// step.
	pub fn create(
		&mut self,
		core: &mut Core,
		points: &[DVec2],
		make: impl FnOnce(&Core, Vec<DVec2>) -> Kind,
	) {
		if let Some(draft) = self.place(core, points, make) {
			draft.create(core, None, true);
		}
	}

	/// The draft through `points` (page), rebased to their bounds' corner.
	fn place(
		&mut self,
		core: &mut Core,
		points: &[DVec2],
		make: impl FnOnce(&Core, Vec<DVec2>) -> Kind,
	) -> Option<&Draft> {
		let origin = DRect::from_points(points.iter().copied())?.origin();
		let kind = make(core, points.iter().map(|&p| p - origin).collect());
		let draft = match &mut self.draft {
			Some(draft) => {
				*draft.kind_mut() = kind;
				draft
			},
			none => none.insert(Draft::new(core, kind, origin)),
		};
		draft.origin = origin;
		Some(draft)
	}

	/// Drops the draft.
	pub fn clear(&mut self, core: &mut Core) {
		self.points.clear();
		self.cursor = None;
		self.draft = None;
		core.overlay.previews.clear();
	}
}

/// Click vertices; close on the first, double click or Enter.
#[derive(Debug, Default)]
pub struct PolygonTool {
	clicks:  Clicks,
	created: bool,
}

impl PolygonTool {
	const fn kind(core: &Core, points: Vec<DVec2>) -> Kind {
		Kind::Polygon(Polygon {
			points,
			stroke: stroke(core),
			fill: core.style.fill,
			label: Label::new(String::new(), core.style.text),
			fill_style: core.style.fill_style,
			grown: DVec2::ZERO,
		})
	}

	fn show(&mut self, core: &mut Core) {
		self.clicks.show(core, Self::kind);
	}

	/// Closes the figure: three or more distinct points make a polygon.
	fn close(&mut self, core: &mut Core) {
		let points = self.clicks.distinct();
		if points.len() >= 3 {
			self.clicks.create(core, &points, Self::kind);
			self.created = true;
		}
		self.clicks.clear(core);
	}
}

impl Gesture for PolygonTool {
	fn down(&mut self, core: &mut Core, input: Input<'_>) {
		let closes = self.clicks.on_first(core, input.pointer.pos) || input.pointer.clicks >= 2;
		if closes && self.clicks.distinct().len() >= 3 {
			self.close(core);
			return;
		}
		let at = self.clicks.aim(core, input, usize::MAX);
		self.clicks.points.push(at);
		self.clicks.cursor = None;
		self.show(core);
	}

	fn moved(&mut self, core: &mut Core, input: Input<'_>) {
		if self.busy() {
			self.clicks.cursor = Some(self.clicks.aim(core, input, 3));
			self.show(core);
		}
	}

	fn up(&mut self, _core: &mut Core, _input: Input<'_>) {}

	fn cancel(&mut self, core: &mut Core) {
		self.clicks.clear(core);
	}

	fn finish(&mut self, core: &mut Core) {
		if self.busy() {
			self.close(core);
		}
	}

	fn key(&mut self, core: &mut Core, key: &Key, _mods: Modifiers, down: bool) -> bool {
		if !down || !self.busy() {
			return false;
		}
		match key {
			Key::Enter => self.close(core),
			Key::Escape => self.clicks.clear(core),
			Key::Backspace => {
				self.clicks.points.pop();
				if self.clicks.points.is_empty() {
					self.clicks.clear(core);
				} else {
					self.show(core);
				}
			},
			_ => return false,
		}
		true
	}

	fn busy(&self) -> bool {
		!self.clicks.points.is_empty()
	}

	fn created(&mut self) -> bool {
		std::mem::take(&mut self.created)
	}

	fn cursor(&self, _core: &Core) -> Cursor {
		Cursor::Crosshair
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		editor::{
			Pointer,
			tools::geo::tests::{core, feed, mouse, only},
		},
		model::Shape,
	};

	fn click(tool: &mut PolygonTool, core: &mut Core, x: f64, y: f64, clicks: u32) {
		let p = Pointer { clicks, ..mouse(x, y, 0.0) };
		feed(tool, core, 'd', &p);
		feed(tool, core, 'u', &p);
	}

	fn points(shape: &Shape) -> Vec<DVec2> {
		let Kind::Polygon(p) = &shape.kind else {
			panic!("a polygon")
		};
		p.points
			.iter()
			.map(|&q| q + DVec2::new(shape.x, shape.y))
			.collect()
	}

	fn press(tool: &mut PolygonTool, core: &mut Core, key: Key) -> bool {
		tool.key(core, &key, Modifiers::default(), true)
	}

	#[test]
	fn clicking_the_first_point_closes_a_selected_polygon() {
		let mut core = core();
		let mut tool = PolygonTool::default();
		click(&mut tool, &mut core, 100.0, 100.0, 1);
		click(&mut tool, &mut core, 200.0, 100.0, 1);
		feed(&mut tool, &mut core, 'm', &mouse(150.0, 200.0, 0.0));
		assert_eq!(core.overlay.previews.len(), 1, "the draft follows the pointer");
		click(&mut tool, &mut core, 150.0, 200.0, 1);
		assert!(core.doc.snapshot().shapes.is_empty());
		click(&mut tool, &mut core, 108.0, 95.0, 1);
		let shape = only(&core);
		assert_eq!((shape.x, shape.y), (100.0, 100.0), "rebased to the bounds' corner");
		assert_eq!(points(&shape), vec![
			DVec2::new(100.0, 100.0),
			DVec2::new(200.0, 100.0),
			DVec2::new(150.0, 200.0)
		]);
		assert_eq!(core.selection, vec![shape.id]);
		assert!(tool.created() && !tool.busy());
		assert!(core.overlay.previews.is_empty());
		assert_eq!(core.outbox.len(), 1);
	}

	#[test]
	fn shift_turns_sides_in_15_degree_steps_and_the_first_point_pulls_the_pointer() {
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		let mut core = core();
		let mut tool = PolygonTool::default();
		click(&mut tool, &mut core, 0.0, 0.0, 1);
		let shifted = |x, y| Pointer { mods: shift, ..mouse(x, y, 0.0) };
		feed(&mut tool, &mut core, 'd', &shifted(100.0, 10.0));
		feed(&mut tool, &mut core, 'm', &shifted(110.0, 100.0));
		assert_eq!(tool.clicks.cursor, Some(DVec2::new(100.0, 100.0)), "the preview turns too");
		feed(&mut tool, &mut core, 'd', &shifted(110.0, 100.0));
		feed(&mut tool, &mut core, 'm', &mouse(6.0, 5.0, 0.0));
		assert_eq!(tool.clicks.cursor, Some(DVec2::ZERO), "over the first point the draft closes");
		feed(&mut tool, &mut core, 'm', &mouse(30.0, 30.0, 0.0));
		assert_eq!(tool.clicks.cursor, Some(DVec2::new(30.0, 30.0)));
		assert!(press(&mut tool, &mut core, Key::Enter));
		assert_eq!(points(&only(&core)), vec![
			DVec2::ZERO,
			DVec2::new(100.0, 0.0),
			DVec2::new(100.0, 100.0)
		]);
	}

	#[test]
	fn the_first_point_only_closes_three_points() {
		let mut core = core();
		let mut tool = PolygonTool::default();
		click(&mut tool, &mut core, 100.0, 100.0, 1);
		click(&mut tool, &mut core, 200.0, 100.0, 1);
		click(&mut tool, &mut core, 105.0, 100.0, 1);
		assert!(core.doc.snapshot().shapes.is_empty(), "two points stay a draft");
		assert!(tool.busy());
	}

	#[test]
	fn a_double_click_or_enter_closes_and_duplicates_collapse() {
		let mut core = core();
		let mut tool = PolygonTool::default();
		click(&mut tool, &mut core, 0.0, 0.0, 1);
		click(&mut tool, &mut core, 100.0, 0.0, 1);
		click(&mut tool, &mut core, 100.5, 0.4, 1);
		click(&mut tool, &mut core, 100.0, 100.0, 1);
		click(&mut tool, &mut core, 100.0, 100.0, 2);
		assert_eq!(points(&only(&core)).len(), 3, "the near duplicate was dropped");

		let mut core = super::super::geo::tests::core();
		click(&mut tool, &mut core, 0.0, 0.0, 1);
		click(&mut tool, &mut core, 100.0, 0.0, 1);
		click(&mut tool, &mut core, 50.0, 80.0, 1);
		assert!(press(&mut tool, &mut core, Key::Enter));
		assert_eq!(points(&only(&core)).len(), 3);
	}

	#[test]
	fn backspace_drops_the_last_point_and_escape_the_draft() {
		let mut core = core();
		let mut tool = PolygonTool::default();
		click(&mut tool, &mut core, 0.0, 0.0, 1);
		click(&mut tool, &mut core, 100.0, 0.0, 1);
		click(&mut tool, &mut core, 300.0, 300.0, 1);
		assert!(press(&mut tool, &mut core, Key::Backspace));
		click(&mut tool, &mut core, 50.0, 80.0, 1);
		assert!(press(&mut tool, &mut core, Key::Enter));
		assert_eq!(points(&only(&core))[2], DVec2::new(50.0, 80.0));

		let mut core = super::super::geo::tests::core();
		click(&mut tool, &mut core, 0.0, 0.0, 1);
		click(&mut tool, &mut core, 100.0, 0.0, 1);
		assert!(press(&mut tool, &mut core, Key::Escape));
		assert!(!tool.busy() && core.overlay.previews.is_empty());
		assert!(!press(&mut tool, &mut core, Key::Escape), "nothing left to cancel");
		assert!(!press(&mut tool, &mut core, Key::Enter));
		assert!(core.doc.snapshot().shapes.is_empty());
	}
}
