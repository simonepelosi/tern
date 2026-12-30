//! Pressure ink and the highlighter, with hold-to-snap recognition.
//!
//! A stroke draws wet (cached chunks plus a live tail) and commits as one
//! ink shape on release. Holding the pen still at the end of an ink stroke
//! shows a progress arc and, once the stroke reads as a figure, a faint
//! ghost of it; after [`recognize::HOLD_MS`] the stroke becomes the figure,
//! and until the pen lifts, moving it scales and turns the figure about its
//! center (a line or arrow about its start), like Procreate's `QuickShape`.
//! A figure may join the stroke drawn just before (two L strokes make a
//! rectangle), replacing that stroke too.
//!
//! A pen stroke that scratches out ink ([`recognize::is_scratch_out`]: a
//! tight back-and-forth scribble covering strokes) erases the ink it covers
//! instead of drawing, as one undo step; the doomed ink fades while the
//! scribble is drawn. A scribble over nothing stays ink.
//!
//! A double tap (or double click) on one spot types there instead: the
//! first tap's dot is taken back and a text box opens where the second
//! landed. Dots tapped side by side (a colon, an umlaut) stay ink.
//!
//! While no button is down, a hovering pen or mouse shows the nib's
//! footprint where it would draw: a faint dot of the ink, or the
//! highlighter's chisel.

use stencil_math::DVec2;
use stencil_ui::{Cursor, Key, Modifiers, PointerType};

use super::{
	Gesture, Input,
	geo::{Draft, stroke},
};
use crate::{
	doc::{Entry, Write},
	editor::{Core, Pointer, WIDTHS},
	geom::{self, DRect},
	ink::{self, Drawing, Sample},
	model::{
		Arrow, Change, Color, Geo, Head, Heads, Id, Kind, Label, Line, Op, Pen, Route, Terminal,
	},
	overlay::{Tip, TipKind},
	recognize::{self, HoldState, MOVE_EPSILON_PX, MULTI_STROKE_MS},
};

/// Opacity of the figure a held stroke would become, drawn over the ink.
const GHOST_ALPHA: f32 = 0.9;
/// How far the held ink fades under the ghost as the hold runs out: from
/// opaque to 0.3.
const WET_FADE: f32 = 0.7;
/// A stroke in progress is checked for a scratch-out every this many
/// samples.
const SCRATCH_EVERY: usize = 4;
/// How far (view px) a mouse may stray from where it pressed and still tap
/// (a finger or a pen: the host's touch slop).
const TAP_PX: f64 = 4.0;
/// How near (view px) to the first tap the second of a double tap lands.
const DOUBLE_PX: f64 = 6.0;

/// Pressure ink and the highlighter, with hold-to-snap recognition.
#[derive(Debug)]
pub struct Draw {
	pen:      Pen,
	stroke:   Option<Stroke>,
	/// The ink stroke committed last, which the next one may join.
	previous: Option<Previous>,
	/// The stroke this tool committed last and where it ended (page):
	/// ⇧-pressing continues from there with a straight segment.
	last_end: Option<(Id, DVec2)>,
	/// The dot the last stroke left when it was a tap, and where it landed
	/// (page): a double tap there takes it back and types instead.
	tap:      Option<(Id, DVec2)>,
}

/// The stroke being drawn.
#[derive(Debug)]
struct Stroke {
	drawing:   Drawing,
	/// What the current hold recognized (`Some(None)`: nothing).
	#[expect(clippy::option_option, reason = "not yet recognized vs recognized nothing")]
	ghost:     Option<Option<Figure>>,
	/// The figure the stroke became, following the pen until it lifts.
	snapped:   Option<Snap>,
	/// The ink the stroke would scratch out, faded while it is drawn.
	scratched: Vec<Id>,
	/// When the pen went down, ms.
	start:     f64,
	/// How far (view px) the stroke may stray from where it landed and
	/// still be a tap.
	slop:      f64,
}

/// A recognized figure, ready to create.
#[derive(Debug)]
struct Figure {
	draft:    Draft,
	/// The previous stroke it joins and replaces.
	replaces: Option<Id>,
	/// The page point it scales and turns about.
	anchor:   DVec2,
}

/// A figure following the pen.
#[derive(Debug)]
struct Snap {
	figure:   Figure,
	/// The figure as recognized.
	kind:     Kind,
	origin:   DVec2,
	rotation: f64,
	/// The pen when it snapped, page.
	grab:     DVec2,
	/// The pen has left the grab point, so the figure follows it.
	free:     bool,
}

/// An ink stroke just committed.
#[derive(Debug)]
struct Previous {
	id:     Id,
	/// Its samples, page.
	points: Vec<DVec2>,
	/// When it was released, ms.
	at:     f64,
}

impl Draw {
	/// The tool.
	pub const fn new(pen: crate::model::Pen) -> Self {
		Self { pen, stroke: None, previous: None, last_end: None, tap: None }
	}

	/// Feeds a real sample and the platform's predictions after it.
	fn feed(core: &mut Core, drawing: &mut Drawing, p: &Pointer, page: DVec2) {
		let zoom = core.camera.zoom;
		let sample = Sample { pos: page, pressure: p.pressure, time_ms: p.time };
		if p.mods.shift {
			drawing.push_straight(sample, p.mods.secondary, zoom);
		} else {
			drawing.push(sample, zoom);
		}
		for predicted in &p.predicted {
			let pos = core.page(predicted.pos);
			drawing.predict(Sample { pos, pressure: predicted.pressure, time_ms: p.time });
		}
		core.overlay.wet = drawing.wet();
	}

	/// Advances the hold-to-snap clock to `time`; whether it still runs.
	fn hold(&mut self, core: &mut Core, time: f64) -> bool {
		let Self { stroke: Some(stroke), previous, .. } = self else {
			return false;
		};
		if stroke.snapped.is_some() {
			return false;
		}
		match stroke.drawing.hold(time, core.camera.zoom) {
			HoldState::Idle => {
				if stroke.ghost.take().is_some() {
					core.overlay.previews.clear();
				}
				core.overlay.progress = None;
				core.overlay.wet_fade = 0.0;
			},
			HoldState::Arc(progress) => {
				core.overlay.progress = stroke.drawing.tip().map(|tip| (tip, progress));
				let ghost = stroke
					.ghost
					.get_or_insert_with(|| figure(core, &stroke.drawing, previous.as_ref(), time));
				if let Some(figure) = ghost {
					core.overlay.previews = vec![figure.draft.preview(GHOST_ALPHA)];
					core.overlay.wet_fade = WET_FADE * progress;
				}
			},
			HoldState::Fire => {
				let ghost = stroke
					.ghost
					.get_or_insert_with(|| figure(core, &stroke.drawing, previous.as_ref(), time));
				if let Some(figure) = ghost.take() {
					let grab = stroke.drawing.tip().unwrap_or(figure.anchor);
					core.overlay.wet = None;
					core.overlay.wet_fade = 0.0;
					core.overlay.progress = None;
					super::arrow::show_bound(core, &figure.draft);
					core.overlay.hidden.extend(figure.replaces);
					stroke.snapped = Some(Snap {
						kind: figure.draft.kind().clone(),
						origin: figure.draft.origin,
						rotation: figure.draft.rotation,
						grab,
						free: false,
						figure,
					});
					return false;
				}
			},
		}
		self.pen == Pen::Ink
	}

	/// Commits the stroke (or the figure it became, or the ink it scratches
	/// out) as one undo step.
	fn commit(&mut self, core: &mut Core, time: f64) {
		let Some(stroke) = self.stroke.take() else {
			return;
		};
		Self::clear(core, stroke.snapped.as_ref());
		core
			.overlay
			.faded
			.retain(|id| !stroke.scratched.contains(id));
		if let Some(mut snap) = stroke.snapped {
			// A snapped arrow (or a line between two shapes) connects them.
			super::arrow::bind_figure(core, &mut snap.figure.draft);
			snap.figure.draft.create(core, snap.figure.replaces, false);
			self.previous = None;
			return;
		}
		let victims = if self.pen == Pen::Ink {
			scratched(core, &stroke.drawing, time - stroke.start)
		} else {
			Vec::new()
		};
		if !victims.is_empty() {
			core.mark();
			core.delete(&victims);
			core.mark();
			self.previous = None;
			return;
		}
		let points: Vec<DVec2> = stroke.drawing.points().collect();
		let zoom = core.camera.zoom;
		let tapped = points.first().copied().filter(|&first| {
			points
				.iter()
				.all(|p| p.distance(first) * zoom <= stroke.slop)
		});
		let Some((corner, mut ink)) = stroke.drawing.finish() else {
			return;
		};
		// A pen stroke ending where it began closes into a loop, filled in
		// the current fill.
		if ink::closes(&ink, core.camera.zoom) {
			ink.closed = true;
			ink.fill = core.style.fill;
			ink.fill_style = core.style.fill_style;
		}
		let shape = core.new_shape(Kind::Ink(ink), corner);
		let id = shape.id;
		self.last_end = points.last().map(|&end| (id, end));
		self.tap = tapped.map(|at| (id, at));
		core.mark();
		core.commit(Change::from(Op::Put(shape)));
		core.mark();
		self.previous = (self.pen == Pen::Ink).then_some(Previous { id, points, at: time });
	}

	/// Clears what the stroke drew over the document.
	fn clear(core: &mut Core, snapped: Option<&Snap>) {
		core.overlay.wet = None;
		core.overlay.wet_fade = 0.0;
		core.overlay.progress = None;
		core.overlay.previews.clear();
		core.overlay.targets.clear();
		if let Some(replaced) = snapped.and_then(|s| s.figure.replaces) {
			core.overlay.hidden.retain(|&id| id != replaced);
		}
	}
}

/// Takes back dot `id` when making it is the newest undo step and all it
/// did (a double tap's first tap); whether it did.
fn take_back(core: &mut Core, id: Id) -> bool {
	let made = core.history.undoable().next().map(Entry::writes);
	matches!(made.as_deref(), Some([Write::Shape(None, Some(dot))]) if dot.id == id) && core.undo()
}

/// The ink strokes the stroke being drawn (for `ms` so far) scratches out
/// (none unless it is a scratch-out): unlocked ones whose center line lies
/// mostly under it.
fn scratched(core: &Core, drawing: &Drawing, ms: f64) -> Vec<Id> {
	let points: Vec<DVec2> = drawing.points().collect();
	if !recognize::is_scratch_out(&points, ms, core.camera.zoom) {
		return Vec::new();
	}
	let Some(area) = DRect::from_points(points.iter().copied()) else {
		return Vec::new();
	};
	let margin = f64::from(drawing.params().size) * 0.5;
	let mut near = Vec::new();
	core.doc.query(area.outset(margin), &mut near);
	near.retain(|&id| {
		let Some(Kind::Ink(stroke)) = core.doc.shape(id).map(|s| &s.kind) else {
			return false;
		};
		if core.locked(id) {
			return false;
		}
		let to_page = core.doc.transform(id);
		let line: Vec<DVec2> = ink::centerline(stroke)
			.into_iter()
			.map(|p| to_page.transform_point2(p))
			.collect();
		recognize::covers(&points, &line, margin)
	});
	near
}

/// The outline width step ([`WIDTHS`]) nearest (by ratio) the ink's width
/// at an ordinary touch: the figure keeps the weight of the ink that drew
/// it.
fn width_of(drawing: &Drawing) -> f32 {
	let ink = (2.0 * drawing.params().tip_radius()).max(f64::MIN_POSITIVE);
	WIDTHS
		.into_iter()
		.min_by(|a, b| {
			let off = |w: f32| (f64::from(w) / ink).ln().abs();
			off(*a).total_cmp(&off(*b))
		})
		.unwrap_or(WIDTHS[1])
}

/// The ink drawing input of a device.
const fn input(device: PointerType) -> ink::Input {
	match device {
		PointerType::Mouse => ink::Input::Mouse,
		PointerType::Pen => ink::Input::Pen,
		PointerType::Touch => ink::Input::Touch,
	}
}

/// The figure the stroke (with the previous one, when it is recent enough
/// to join) reads as, in the current style (a closed form with its fill).
fn figure(
	core: &mut Core,
	drawing: &Drawing,
	previous: Option<&Previous>,
	now: f64,
) -> Option<Figure> {
	let points: Vec<DVec2> = drawing.points().collect();
	let previous =
		previous.filter(|p| now - p.at <= MULTI_STROKE_MS && core.doc.shape(p.id).is_some());
	let found = match previous {
		Some(prev) => recognize::recognize(&[&prev.points, &points]),
		None => recognize::recognize(&[&points]),
	}?;
	let replaces = previous.filter(|_| found.strokes == 2).map(|p| p.id);
	let line = crate::model::Stroke { width: width_of(drawing), ..stroke(core) };
	let (kind, center) = match found.kind {
		recognize::Kind::Geo { form, w, h } => {
			let label = Label::new(String::new(), core.style.text);
			let fill = core.style.fill.filter(|_| !form.is_open());
			let fill_style = core.style.fill_style;
			let geo = Geo { form, w, h, stroke: line, fill, label, fill_style, grown: DVec2::ZERO };
			(Kind::Geo(geo), DVec2::new(w, h) * 0.5)
		},
		recognize::Kind::Line { end } => (
			Kind::Line(Line {
				start: DVec2::ZERO,
				end,
				stroke: line,
				heads: Heads::default(),
				waypoints: Vec::new(),
				spline: false,
			}),
			DVec2::ZERO,
		),
		recognize::Kind::Arrow { end, double } => {
			let heads = core.style.heads;
			let tip = if heads.end == Head::None {
				Head::Open
			} else {
				heads.end
			};
			let tail = if double && heads.start == Head::None {
				tip
			} else {
				heads.start
			};
			let heads = Heads { start: tail, end: tip, ..heads };
			(Kind::Arrow(connector(end, Route::Straight, None, line, heads)), DVec2::ZERO)
		},
		recognize::Kind::Elbow { end, bend, head } => {
			let heads = core.style.heads;
			// Headless unless the stroke hooked its end.
			let heads = if head {
				let tip = if heads.end == Head::None {
					Head::Open
				} else {
					heads.end
				};
				Heads { start: Head::None, end: tip, ..heads }
			} else {
				Heads { start: Head::None, end: Head::None, ..heads }
			};
			let bend = Some(DVec2::new(bend, 0.0));
			(Kind::Arrow(connector(end, Route::Elbow, bend, line, heads)), DVec2::ZERO)
		},
		recognize::Kind::Curve { points } => {
			let points = points.to_vec();
			let fill_style = core.style.fill_style;
			let curve =
				crate::model::Curve { points, closed: false, stroke: line, fill: None, fill_style };
			(Kind::Curve(curve), DVec2::ZERO)
		},
	};
	let mut draft = Draft::new(core, kind, found.origin);
	draft.rotation = found.rotation;
	let anchor = found.origin + DVec2::from_angle(found.rotation).rotate(center);
	Some(Figure { draft, replaces, anchor })
}

/// An unbound arrow from the local origin to `end`.
const fn connector(
	end: DVec2,
	route: Route,
	bend: Option<DVec2>,
	stroke: crate::model::Stroke,
	heads: Heads,
) -> Arrow {
	Arrow {
		start: Terminal { point: DVec2::ZERO, bind: None },
		end: Terminal { point: end, bind: None },
		route,
		bend,
		waypoints: Vec::new(),
		stroke,
		heads,
		label: String::new(),
		label_at: 0.5,
	}
}

/// `kind` scaled by `s` about its local origin.
fn scaled(kind: &Kind, s: f64) -> Kind {
	let mut kind = kind.clone();
	match &mut kind {
		Kind::Geo(geo) => {
			geo.w *= s;
			geo.h *= s;
		},
		Kind::Line(line) => {
			line.start *= s;
			line.end *= s;
			line.waypoints.iter_mut().for_each(|p| *p *= s);
		},
		Kind::Arrow(arrow) => {
			arrow.start.point *= s;
			arrow.end.point *= s;
			if let Some(bend) = &mut arrow.bend {
				*bend *= s;
			}
		},
		Kind::Curve(curve) => {
			for p in &mut curve.points {
				*p *= s;
			}
		},
		_ => {},
	}
	kind
}

/// Shift turns a figure following the pen in steps of this…
const TURN_STEP: f64 = std::f64::consts::PI / 12.0;
/// …and without it, the figure clings to every eighth turn within this.
const TURN_MAGNET: f64 = 4.0 * std::f64::consts::PI / 180.0;

/// `angle` (radians) snapped: to the nearest [`TURN_STEP`] with `steps`,
/// else to the nearest eighth turn when within [`TURN_MAGNET`] of it.
fn snap_angle(angle: f64, steps: bool) -> f64 {
	let step = if steps {
		TURN_STEP
	} else {
		std::f64::consts::FRAC_PI_4
	};
	let nearest = (angle / step).round() * step;
	if steps || (angle - nearest).abs() <= TURN_MAGNET {
		nearest
	} else {
		angle
	}
}

/// Which way a figure faces in its own frame: a line's, arrow's or arc's
/// direction from its first end to its last; zero for box shapes.
fn heading(kind: &Kind) -> f64 {
	let chord = match kind {
		Kind::Line(line) => line.end - line.start,
		Kind::Arrow(arrow) => arrow.end.point - arrow.start.point,
		Kind::Curve(curve)
			if let (Some(&a), Some(&b)) = (curve.points.first(), curve.points.last()) =>
		{
			b - a
		},
		_ => DVec2::X,
	};
	if chord == DVec2::ZERO {
		0.0
	} else {
		chord.to_angle()
	}
}

/// `kind`'s perfect form (Shift): a square, circle, 1:1 diamond, or a
/// regular triangle, hexagon or star, grown from its box's longer side.
/// Other kinds stay as they are.
fn perfect(mut kind: Kind) -> Kind {
	let Kind::Geo(geo) = &mut kind else {
		return kind;
	};
	// Width over height of the perfect form.
	let Some(aspect) = geom::perfect_aspect(geo.form) else {
		return kind;
	};
	let (w, h) = (geo.w.abs(), geo.h.abs());
	if w > h * aspect {
		geo.h = (w / aspect).copysign(geo.h);
	} else {
		geo.w = (h * aspect).copysign(geo.w);
	}
	kind
}

impl Snap {
	/// Scales and turns the figure about its anchor so the point the pen
	/// held follows it to `page`: its heading clings to every eighth turn,
	/// and with Shift (`mods`) turns in 15° steps and takes its perfect
	/// form ([`perfect`]).
	fn follow(&mut self, core: &Core, page: DVec2, mods: Modifiers) {
		let anchor = self.figure.anchor;
		let (from, to) = (self.grab - anchor, page - anchor);
		self.free |= core
			.camera
			.to_view(page)
			.distance(core.camera.to_view(self.grab))
			> MOVE_EPSILON_PX;
		if !self.free || from.length() < 1e-9 || to.length() < 1e-9 {
			return;
		}
		let scale = to.length() / from.length();
		let facing = self.rotation + to.to_angle() - from.to_angle() + heading(&self.kind);
		let rotation = snap_angle(facing, mods.shift) - heading(&self.kind);
		let turn = DVec2::from_angle(rotation - self.rotation);
		let kind = scaled(&self.kind, scale);
		let kind = if mods.shift { perfect(kind) } else { kind };
		let draft = &mut self.figure.draft;
		draft.rotation = rotation;
		draft.origin = match &kind {
			// Box shapes stay centered on the anchor as they change shape.
			Kind::Geo(geo) => {
				anchor - DVec2::from_angle(rotation).rotate(DVec2::new(geo.w, geo.h) * 0.5)
			},
			_ => anchor + turn.rotate(self.origin - anchor) * scale,
		};
		*draft.kind_mut() = kind;
	}
}

impl Gesture for Draw {
	fn down(&mut self, core: &mut Core, input: Input<'_>) {
		self.cancel_stroke(core);
		core.overlay.tip = None;
		let p = input.pointer;
		if let Some((dot, at)) = self.tap.take()
			&& p.clicks >= 2
			&& !p.mods.shift
			&& core.camera.to_view(at).distance(p.pos) <= DOUBLE_PX
		{
			if take_back(core, dot) {
				self.previous = None;
				self.last_end = None;
			}
			core.start_text(input.page);
			return;
		}
		let (size, color) = self.nib(core);
		let mut drawing =
			Drawing::new(self::input(p.device), self.pen, core.style.brush, size, color);
		// ⇧-press continues the last stroke (while it exists) with a
		// straight segment from its end, like tldraw's shift-click.
		if p.mods.shift
			&& let Some((id, end)) = self.last_end
			&& core.doc.shape(id).is_some()
		{
			let start = Sample { pos: end, pressure: p.pressure, time_ms: p.time };
			drawing.push(start, core.camera.zoom);
		}
		Self::feed(core, &mut drawing, p, input.page);
		let slop = match p.device {
			PointerType::Mouse => TAP_PX,
			PointerType::Pen | PointerType::Touch => f64::from(core.tuning.touch_slop),
		};
		self.stroke = Some(Stroke {
			drawing,
			ghost: None,
			snapped: None,
			scratched: Vec::new(),
			start: p.time,
			slop,
		});
		self.hold(core, p.time);
	}

	fn moved(&mut self, core: &mut Core, input: Input<'_>) {
		if self.stroke.is_none() {
			self.hover(core, input);
			return;
		}
		let Some(stroke) = &mut self.stroke else {
			return;
		};
		if let Some(snap) = &mut stroke.snapped {
			snap.follow(core, input.page, input.pointer.mods);
			super::arrow::show_bound(core, &snap.figure.draft);
			return;
		}
		Self::feed(core, &mut stroke.drawing, input.pointer, input.page);
		self.hold(core, input.pointer.time);
		if self.pen == Pen::Ink
			&& let Some(stroke) = &mut self.stroke
		{
			Self::scratch(core, stroke, input.pointer.time);
		}
	}

	fn up(&mut self, core: &mut Core, input: Input<'_>) {
		let p = input.pointer;
		// A hold that ran out just before the lift still snaps.
		self.hold(core, p.time);
		let Some(stroke) = &mut self.stroke else {
			return;
		};
		if let Some(snap) = &mut stroke.snapped {
			snap.follow(core, input.page, p.mods);
		} else {
			let zoom = core.camera.zoom;
			let sample = Sample { pos: input.page, pressure: p.pressure, time_ms: p.time };
			if p.mods.shift {
				stroke.drawing.push_straight(sample, p.mods.secondary, zoom);
			} else {
				stroke.drawing.push(sample, zoom);
			}
		}
		self.commit(core, p.time);
		if p.device == PointerType::Mouse {
			// The mouse stays where it let go: its tip shows again.
			self.hover(core, input);
		}
	}

	fn cancel(&mut self, core: &mut Core) {
		self.cancel_stroke(core);
		self.previous = None;
		self.tap = None;
	}

	fn finish(&mut self, core: &mut Core) {
		self.commit(core, core.now);
	}

	fn tick(&mut self, core: &mut Core) -> bool {
		self.hold(core, core.now)
	}

	fn key(&mut self, core: &mut Core, key: &Key, _mods: Modifiers, down: bool) -> bool {
		if down && *key == Key::Escape && self.busy() {
			self.cancel(core);
			return true;
		}
		false
	}

	fn busy(&self) -> bool {
		self.stroke.is_some()
	}

	fn cursor(&self, _core: &Core) -> Cursor {
		Cursor::Crosshair
	}
}

impl Draw {
	/// Drops the stroke in progress.
	fn cancel_stroke(&mut self, core: &mut Core) {
		if let Some(stroke) = self.stroke.take() {
			Self::clear(core, stroke.snapped.as_ref());
			core
				.overlay
				.faded
				.retain(|id| !stroke.scratched.contains(id));
		}
	}

	/// The chosen size and color of the tool's ink.
	const fn nib(&self, core: &Core) -> (f32, Color) {
		match self.pen {
			Pen::Ink => (core.style.ink, core.style.color),
			Pen::Highlighter => (core.style.highlighter, core.style.marker),
		}
	}

	/// Shows where and how big a press of the hovering pointer would mark
	/// (fingers never hover).
	fn hover(&self, core: &mut Core, input: Input<'_>) {
		let device = input.pointer.device;
		if device == PointerType::Touch {
			return;
		}
		let (size, color) = self.nib(core);
		let kind = match self.pen {
			Pen::Ink => TipKind::Nib(color),
			Pen::Highlighter => TipKind::Marker(color),
		};
		let radius = ink::params(self::input(device), self.pen, core.style.brush, size).tip_radius();
		core.overlay.tip = Some(Tip { at: input.page, radius, kind });
	}

	/// Fades the ink the stroke would scratch out by `now` (checked every
	/// few samples) and brings back what it no longer would.
	fn scratch(core: &mut Core, stroke: &mut Stroke, now: f64) {
		if stroke.snapped.is_none() && !stroke.drawing.len().is_multiple_of(SCRATCH_EVERY) {
			return;
		}
		let victims = if stroke.snapped.is_none() {
			scratched(core, &stroke.drawing, now - stroke.start)
		} else {
			Vec::new()
		};
		if victims != stroke.scratched {
			core
				.overlay
				.faded
				.retain(|id| !stroke.scratched.contains(id));
			core.overlay.faded.extend(&victims);
			stroke.scratched = victims;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use super::*;
	use crate::{
		editor::{
			Predicted,
			tools::{
				geo::tests::{core, feed, mouse, only},
				route::pointer,
			},
		},
		model::{Form, Shape},
	};

	fn pen(x: f64, y: f64, time: f64) -> Pointer {
		Pointer { pressure: 0.6, ..pointer(PointerType::Pen, 3, x, y, time) }
	}

	/// Draws through `points` (8 ms apart from `start`) without lifting;
	/// the time of the last sample.
	fn stroke(tool: &mut Draw, core: &mut Core, points: &[DVec2], start: f64) -> f64 {
		let mut time = start;
		for (i, p) in points.iter().enumerate() {
			time = start + 8.0 * i as f64;
			feed(tool, core, if i == 0 { 'd' } else { 'm' }, &pen(p.x, p.y, time));
		}
		time
	}

	/// Points every 10 units along the polyline through `corners`.
	fn path(corners: &[DVec2]) -> Vec<DVec2> {
		let mut out = vec![corners[0]];
		for &[a, b] in corners.array_windows() {
			let n = (a.distance(b) / 10.0).ceil().max(1.0) as usize;
			out.extend((1..=n).map(|i| a.lerp(b, i as f64 / n as f64)));
		}
		out
	}

	fn rect_path() -> Vec<DVec2> {
		path(&[
			DVec2::new(100.0, 100.0),
			DVec2::new(300.0, 100.0),
			DVec2::new(300.0, 220.0),
			DVec2::new(100.0, 220.0),
			DVec2::new(100.0, 102.0),
		])
	}

	fn shapes(core: &Core) -> Vec<Shape> {
		core.doc.snapshot().shapes
	}

	/// Ticks the hold clock at `time` with the pen resting.
	fn tick(tool: &mut Draw, core: &mut Core, time: f64) -> bool {
		core.now = time;
		tool.tick(core)
	}

	#[test]
	fn a_stroke_draws_wet_and_commits_one_ink_shape_in_one_step() {
		let mut core = core();
		core.style.ink = 6.0;
		let mut tool = Draw::new(Pen::Ink);
		let points = path(&[DVec2::new(10.0, 10.0), DVec2::new(400.0, 60.0)]);
		let end = stroke(&mut tool, &mut core, &points, 0.0);
		assert!(core.overlay.wet.is_some(), "drawn wet while the pen is down");
		assert!(shapes(&core).is_empty(), "nothing committed mid-stroke");
		feed(&mut tool, &mut core, 'u', &pen(400.0, 60.0, end + 8.0));
		let shape = only(&core);
		let Kind::Ink(ink) = &shape.kind else {
			panic!("ink")
		};
		assert_eq!((ink.pen, ink.size, ink.color), (Pen::Ink, 6.0, core.style.color));
		assert_eq!(ink.pressure, crate::model::Pressure::Real, "the pen preset");
		assert_eq!((shape.x, shape.y), (10.0, 10.0), "rebased to the stroke's corner");
		assert!(core.overlay.wet.is_none() && core.overlay.progress.is_none());
		assert_eq!(core.outbox.len(), 1, "one change");
		assert!(core.selection.is_empty(), "drawing selects nothing");
		assert!(!tool.busy() && !tool.created(), "the draw tool stays armed");
	}

	#[test]
	fn a_tap_commits_a_dot() {
		// A3: a tap makes a visible one-point dot, not an invisible shape.
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		feed(&mut tool, &mut core, 'd', &mouse(50.0, 50.0, 0.0));
		feed(&mut tool, &mut core, 'u', &mouse(50.0, 50.0, 40.0));
		let shape = only(&core);
		let Kind::Ink(ink) = &shape.kind else {
			panic!("ink")
		};
		assert_eq!(ink.points.len(), 1);
		assert!(!ink::outline(ink).is_empty(), "the dot paints");
	}

	#[test]
	fn the_pen_draws_with_the_chosen_brush() {
		for brush in ink::Brush::ALL {
			let mut core = core();
			core.style.brush = brush;
			let mut tool = Draw::new(Pen::Ink);
			let points = path(&[DVec2::new(10.0, 10.0), DVec2::new(300.0, 60.0)]);
			let end = stroke(&mut tool, &mut core, &points, 0.0);
			feed(&mut tool, &mut core, 'u', &pen(300.0, 60.0, end + 8.0));
			let Kind::Ink(ink) = &only(&core).kind else {
				panic!("ink")
			};
			assert_eq!(ink::Brush::of(ink), Some(brush));
		}
	}

	#[test]
	fn long_strokes_bake_wet_chunks_that_stay_shared() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Highlighter);
		let points: Vec<DVec2> = (0..400)
			.map(|i| DVec2::new(f64::from(i) * 3.0, (f64::from(i) * 0.1).sin() * 40.0))
			.collect();
		stroke(&mut tool, &mut core, &points[..300], 0.0);
		let early = core.overlay.wet.clone().expect("wet");
		assert!(!early.chunks.is_empty(), "a long stroke is baked in chunks");
		assert_eq!(early.pen, Pen::Highlighter);
		feed(&mut tool, &mut core, 'm', &mouse(points[300].x, points[300].y, 2400.0));
		let later = core.overlay.wet.clone().expect("wet");
		assert!(Arc::ptr_eq(&early.chunks[0], &later.chunks[0]), "baked chunks are reused");
	}

	#[test]
	fn predicted_samples_draw_ahead_but_never_commit() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let points = path(&[DVec2::ZERO, DVec2::new(100.0, 0.0)]);
		let end = stroke(&mut tool, &mut core, &points, 0.0);
		let plain = core
			.overlay
			.wet
			.clone()
			.expect("wet")
			.tail
			.bounds()
			.expect("tail");
		let mut ahead = pen(100.0, 0.0, end + 8.0);
		ahead.predicted = vec![Predicted { pos: DVec2::new(120.0, 0.0), pressure: 0.6 }];
		feed(&mut tool, &mut core, 'm', &ahead);
		let wet = core
			.overlay
			.wet
			.clone()
			.expect("wet")
			.tail
			.bounds()
			.expect("tail");
		assert!(wet.max().x > plain.max().x + 10.0, "the prediction extends the wet tip");
		feed(&mut tool, &mut core, 'u', &pen(100.0, 0.0, end + 16.0));
		let shape = only(&core);
		let Kind::Ink(ink) = &shape.kind else {
			panic!("ink")
		};
		assert!(
			ink.points
				.iter()
				.all(|p| f64::from(p.x) + shape.x <= 100.0 + 1e-3)
		);
	}

	#[test]
	fn holding_a_rect_stroke_still_snaps_it_to_a_rect() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let end = stroke(&mut tool, &mut core, &rect_path(), 0.0);
		assert!(tick(&mut tool, &mut core, end + 60.0), "the hold clock wants ticks");
		assert!(core.overlay.progress.is_none(), "no arc before 120 ms");
		tick(&mut tool, &mut core, end + 200.0);
		let (_, progress) = core.overlay.progress.expect("the arc shows");
		assert!(progress > 0.0 && progress < 1.0);
		let ghost = core.overlay.previews.first().expect("a ghost");
		assert_eq!(ghost.alpha, GHOST_ALPHA);
		assert!(matches!(ghost.shape.kind, Kind::Geo(Geo { form: Form::Rect, .. })));
		assert!(core.overlay.wet.is_some(), "the ink stays until the snap");
		let fade = core.overlay.wet_fade;
		assert!(fade > 0.0 && fade < WET_FADE, "the ink fades under the ghost: {fade}");
		tick(&mut tool, &mut core, end + 400.0);
		assert!(core.overlay.wet_fade > fade, "fading on as the ring fills");
		assert!(!tick(&mut tool, &mut core, end + 520.0), "snapped: no more ticks");
		assert!(core.overlay.wet.is_none() && core.overlay.wet_fade == 0.0);
		assert_eq!(core.overlay.previews[0].alpha, 1.0);
		assert!(shapes(&core).is_empty(), "the figure commits on release");
		feed(&mut tool, &mut core, 'u', &pen(100.0, 102.0, end + 530.0));
		let shape = only(&core);
		let Kind::Geo(geo) = &shape.kind else {
			panic!("a rect, got {:?}", shape.kind)
		};
		assert_eq!(geo.form, Form::Rect);
		assert!((geo.w - 200.0).abs() < 12.0 && (geo.h - 120.0).abs() < 12.0, "{geo:?}");
		assert_eq!(geo.fill, None);
		// Size-4 pen ink is 4.7 wide at an ordinary touch: the 4 step.
		let expected = crate::model::Stroke { width: 4.0, ..super::stroke(&core) };
		assert_eq!(geo.stroke, expected, "the ink's weight, the style's color and dash");
		assert_eq!(core.outbox.len(), 1, "one step");
		assert!(core.overlay.previews.is_empty());
	}

	#[test]
	fn moving_after_the_snap_scales_the_figure_about_its_center() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let end = stroke(&mut tool, &mut core, &rect_path(), 0.0);
		tick(&mut tool, &mut core, end + 200.0);
		tick(&mut tool, &mut core, end + 520.0);
		let Kind::Geo(before) = core.overlay.previews[0].shape.kind.clone() else {
			panic!("a rect");
		};
		let snapped = &core.overlay.previews[0].shape;
		let center = DVec2::new(snapped.x, snapped.y) + DVec2::new(before.w, before.h) * 0.5;
		// The pen rests at (100, 102); pull it twice as far from the center.
		let pulled = center + (DVec2::new(100.0, 102.0) - center) * 2.0;
		feed(&mut tool, &mut core, 'm', &pen(pulled.x, pulled.y, end + 560.0));
		feed(&mut tool, &mut core, 'u', &pen(pulled.x, pulled.y, end + 570.0));
		let shape = only(&core);
		let Kind::Geo(after) = &shape.kind else {
			panic!("a rect")
		};
		assert!((after.w - before.w * 2.0).abs() < 1e-6 && (after.h - before.h * 2.0).abs() < 1e-6);
		assert!(shape.rotation.abs() < 1e-6, "pulled straight out: no turn");
		let middle = DVec2::new(shape.x, shape.y) + DVec2::new(after.w, after.h) * 0.5;
		assert!(middle.distance(center) < 1e-6, "scaled about its center");
	}

	#[test]
	fn two_strokes_join_into_one_figure() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let first =
			path(&[DVec2::new(100.0, 100.0), DVec2::new(300.0, 100.0), DVec2::new(300.0, 220.0)]);
		let end = stroke(&mut tool, &mut core, &first, 0.0);
		feed(&mut tool, &mut core, 'u', &pen(300.0, 220.0, end + 8.0));
		assert_eq!(shapes(&core).len(), 1);
		let second =
			path(&[DVec2::new(300.0, 220.0), DVec2::new(100.0, 220.0), DVec2::new(100.0, 102.0)]);
		let end = stroke(&mut tool, &mut core, &second, end + 300.0);
		tick(&mut tool, &mut core, end + 200.0);
		tick(&mut tool, &mut core, end + 520.0);
		assert_eq!(core.overlay.hidden.len(), 1, "the joined stroke hides while snapped");
		feed(&mut tool, &mut core, 'u', &pen(100.0, 102.0, end + 530.0));
		let shape = only(&core);
		assert!(matches!(shape.kind, Kind::Geo(Geo { form: Form::Rect, .. })), "{shape:?}");
		assert!(core.overlay.hidden.is_empty());
	}

	#[test]
	fn a_held_scribble_stays_ink() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let zigzag: Vec<DVec2> = (0..40)
			.map(|i| DVec2::new(100.0 + f64::from(i) * 4.0, if i % 2 == 0 { 100.0 } else { 160.0 }))
			.collect();
		let end = stroke(&mut tool, &mut core, &zigzag, 0.0);
		tick(&mut tool, &mut core, end + 200.0);
		assert!(core.overlay.previews.is_empty(), "no ghost for a scribble");
		tick(&mut tool, &mut core, end + 600.0);
		let last = zigzag[zigzag.len() - 1];
		feed(&mut tool, &mut core, 'u', &pen(last.x, last.y, end + 610.0));
		assert!(matches!(only(&core).kind, Kind::Ink(_)));
	}

	#[test]
	fn moving_again_drops_the_ghost_and_restarts_the_clock() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let end = stroke(&mut tool, &mut core, &rect_path(), 0.0);
		tick(&mut tool, &mut core, end + 200.0);
		assert_eq!(core.overlay.previews.len(), 1);
		feed(&mut tool, &mut core, 'm', &pen(140.0, 140.0, end + 210.0));
		assert!(core.overlay.previews.is_empty() && core.overlay.progress.is_none());
		tick(&mut tool, &mut core, end + 500.0);
		assert!(core.overlay.wet.is_some(), "the clock restarted at the move");
	}

	#[test]
	fn the_highlighter_never_snaps() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Highlighter);
		let end = stroke(&mut tool, &mut core, &rect_path(), 0.0);
		assert!(!tick(&mut tool, &mut core, end + 600.0));
		feed(&mut tool, &mut core, 'u', &pen(100.0, 102.0, end + 610.0));
		let shape = only(&core);
		let Kind::Ink(ink) = &shape.kind else {
			panic!("ink")
		};
		assert_eq!(ink.pen, Pen::Highlighter);
		assert_eq!(ink.size, core.style.highlighter * ink::HIGHLIGHTER_SCALE);
	}

	#[test]
	fn shift_draws_one_straight_segment() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		feed(&mut tool, &mut core, 'd', &Pointer { mods: shift, ..mouse(0.0, 0.0, 0.0) });
		for (i, y) in [3.0, -2.0, 4.0, 1.0].into_iter().enumerate() {
			let x = 50.0 * (i + 1) as f64;
			let p = Pointer { mods: shift, ..mouse(x, y, 10.0 * (i + 1) as f64) };
			feed(&mut tool, &mut core, 'm', &p);
		}
		feed(&mut tool, &mut core, 'u', &Pointer { mods: shift, ..mouse(200.0, 1.0, 60.0) });
		let Kind::Ink(ink) = only(&core).kind else {
			panic!("ink")
		};
		assert_eq!(ink.points.len(), 2, "one segment");
		assert_eq!(ink.points[1].y, ink.points[0].y, "snapped level");
	}

	#[test]
	fn shift_click_continues_from_the_last_stroke_end() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		feed(&mut tool, &mut core, 'd', &mouse(0.0, 0.0, 0.0));
		feed(&mut tool, &mut core, 'm', &mouse(50.0, 0.0, 10.0));
		feed(&mut tool, &mut core, 'u', &mouse(100.0, 0.0, 20.0));
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		let click = Pointer { mods: shift, ..mouse(100.0, 100.0, 500.0) };
		feed(&mut tool, &mut core, 'd', &click);
		feed(&mut tool, &mut core, 'u', &Pointer { time: 520.0, ..click.clone() });
		let all = shapes(&core);
		assert_eq!(all.len(), 2, "a second stroke, not a dot");
		let (_, end) = tool.last_end.expect("a last stroke");
		let newest = all
			.iter()
			.find(|s| matches!(&s.kind, Kind::Ink(i) if i.points.len() == 2));
		let Some(Kind::Ink(ink)) = newest.map(|s| &s.kind) else {
			panic!("one straight segment: {all:?}")
		};
		assert!((end - DVec2::new(100.0, 100.0)).length() < 0.5, "ends at the click");
		let (a, b) = (ink.points[0], ink.points[1]);
		assert!((b.x - a.x).abs() < 0.5 && (b.y - a.y - 100.0).abs() < 0.5, "{a:?} → {b:?}");
	}

	#[test]
	fn shift_click_without_a_stroke_leaves_a_dot() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		let click = Pointer { mods: shift, ..mouse(10.0, 10.0, 0.0) };
		feed(&mut tool, &mut core, 'd', &click);
		feed(&mut tool, &mut core, 'u', &Pointer { time: 20.0, ..click.clone() });
		let Kind::Ink(ink) = only(&core).kind else {
			panic!("ink")
		};
		assert_eq!(ink.points.len(), 1, "a dot");
	}

	#[test]
	fn escape_cancels_the_stroke() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		stroke(&mut tool, &mut core, &rect_path(), 0.0);
		assert!(tool.key(&mut core, &Key::Escape, Modifiers::default(), true));
		assert!(!tool.busy());
		assert!(core.overlay.wet.is_none() && core.overlay.previews.is_empty());
		feed(&mut tool, &mut core, 'u', &pen(100.0, 102.0, 1000.0));
		assert!(shapes(&core).is_empty() && core.outbox.is_empty());
	}

	/// A handwritten-looking pen stroke from x 110 to 238 waving about
	/// `y`, committed; its id.
	fn word(core: &mut Core, y: f64) -> Id {
		let points: Arc<[crate::model::InkPoint]> = (0..=32)
			.map(|i| crate::model::InkPoint {
				x:        i as f32 * 4.0,
				y:        (i as f32 * 0.5).sin() * 6.0,
				pressure: 0.5,
			})
			.collect();
		let stroke = ink::params(ink::Input::Pen, Pen::Ink, ink::Brush::Pen, 4.0).ink(
			Pen::Ink,
			core.style.color,
			points,
		);
		let shape = core.new_shape(Kind::Ink(stroke), DVec2::new(110.0, y));
		let id = shape.id;
		core.commit(Change::from(Op::Put(shape)));
		core.mark();
		core.outbox.clear();
		id
	}

	/// A tight zigzag scratching out the box x 100–254, y 100–160.
	fn scratch() -> Vec<DVec2> {
		let corners: Vec<DVec2> = (0..12)
			.map(|i| {
				let y = if i % 2 == 0 { 100.0 } else { 160.0 };
				DVec2::new(100.0 + 14.0 * f64::from(i), y)
			})
			.collect();
		path(&corners)
	}

	/// Draws `points` and lifts.
	fn draw(tool: &mut Draw, core: &mut Core, points: &[DVec2]) {
		let end = stroke(tool, core, points, 0.0);
		let last = points[points.len() - 1];
		feed(tool, core, 'u', &pen(last.x, last.y, end + 8.0));
	}

	#[test]
	fn a_scratch_out_erases_the_ink_under_it_and_itself_in_one_step() {
		let mut core = core();
		let word = word(&mut core, 130.0);
		let spared = self::word(&mut core, 400.0);
		let mut tool = Draw::new(Pen::Ink);
		let points = scratch();
		let end = stroke(&mut tool, &mut core, &points, 0.0);
		assert_eq!(core.overlay.faded, vec![word], "the doomed ink fades while scratching");
		let last = points[points.len() - 1];
		feed(&mut tool, &mut core, 'u', &pen(last.x, last.y, end + 8.0));
		let left: Vec<Id> = shapes(&core).iter().map(|s| s.id).collect();
		assert_eq!(left, vec![spared], "the word and the scratch are gone");
		assert!(core.overlay.faded.is_empty() && core.overlay.wet.is_none());
		assert!(core.undo());
		assert_eq!(shapes(&core).len(), 2, "one undo step brings the word back");
	}

	#[test]
	fn a_scratch_out_over_nothing_stays_ink() {
		let mut core = core();
		let spared = word(&mut core, 400.0);
		let mut tool = Draw::new(Pen::Ink);
		draw(&mut tool, &mut core, &scratch());
		let kinds: Vec<(Id, bool)> = shapes(&core)
			.iter()
			.map(|s| (s.id, matches!(s.kind, Kind::Ink(_))))
			.collect();
		assert_eq!(kinds.len(), 2, "the scribble is ink: {kinds:?}");
		assert!(kinds.contains(&(spared, true)));
	}

	#[test]
	fn handwriting_over_ink_never_erases_it() {
		// A cursive "mmm": humps that all run the same way.
		let humps: Vec<DVec2> = (0..=45)
			.map(|i| {
				let x = f64::from(i) * 2.0;
				DVec2::new(110.0 + x, 136.0 - (std::f64::consts::PI * x / 30.0).sin().abs() * 30.0)
			})
			.collect();
		// A "w": four passes.
		let w = path(&[
			DVec2::new(110.0, 100.0),
			DVec2::new(125.0, 160.0),
			DVec2::new(140.0, 110.0),
			DVec2::new(155.0, 160.0),
			DVec2::new(170.0, 100.0),
		]);
		for letters in [humps, w] {
			let mut core = core();
			let word = word(&mut core, 130.0);
			let mut tool = Draw::new(Pen::Ink);
			draw(&mut tool, &mut core, &letters);
			assert!(core.overlay.faded.is_empty());
			let left = shapes(&core);
			assert_eq!(left.len(), 2, "the letters are ink");
			assert!(left.iter().any(|s| s.id == word), "the word survives");
		}
	}

	#[test]
	fn slow_hatching_over_ink_never_erases_it() {
		let mut core = core();
		let word = word(&mut core, 130.0);
		let mut tool = Draw::new(Pen::Ink);
		// The scratch-out's path at a shading pace: 40 ms a sample.
		let points = scratch();
		let mut time = 0.0;
		for (i, p) in points.iter().enumerate() {
			time = 40.0 * i as f64;
			feed(&mut tool, &mut core, if i == 0 { 'd' } else { 'm' }, &pen(p.x, p.y, time));
		}
		assert!(core.overlay.faded.is_empty(), "nothing fades");
		let last = points[points.len() - 1];
		feed(&mut tool, &mut core, 'u', &pen(last.x, last.y, time + 40.0));
		let left = shapes(&core);
		assert_eq!(left.len(), 2, "the hatching is ink");
		assert!(left.iter().any(|s| s.id == word), "the word survives");
	}

	#[test]
	fn a_star_drawn_over_ink_never_erases_it() {
		use std::f64::consts::{FRAC_PI_2, TAU};
		// A pentagram's passes turn back sharply, but it closes on itself.
		let center = DVec2::new(174.0, 130.0);
		let corners: Vec<DVec2> = (0..=5)
			.map(|k| center + DVec2::from_angle(-FRAC_PI_2 + f64::from(k) * 0.8 * TAU) * 70.0)
			.collect();
		let star = path(&corners);
		assert!(!recognize::is_scratch_out(&star, 0.0, 1.0));
		let mut core = core();
		let word = word(&mut core, 130.0);
		let mut tool = Draw::new(Pen::Ink);
		draw(&mut tool, &mut core, &star);
		let left = shapes(&core);
		assert_eq!(left.len(), 2, "the star is drawn: {left:?}");
		assert!(left.iter().any(|s| s.id == word), "the word survives");
	}

	#[test]
	fn a_hovering_pen_shows_its_nib_until_it_draws() {
		let mut core = core();
		core.style.ink = 4.0;
		let mut tool = Draw::new(Pen::Ink);
		let hover = Pointer { pressure: 0.0, ..pen(50.0, 60.0, 0.0) };
		feed(&mut tool, &mut core, 'm', &hover);
		let tip = core.overlay.tip.expect("the nib shows");
		assert_eq!((tip.at, tip.kind), (DVec2::new(50.0, 60.0), TipKind::Nib(core.style.color)));
		let average = ink::params(ink::Input::Pen, Pen::Ink, core.style.brush, 4.0).tip_radius();
		assert!((tip.radius - average).abs() < 1e-9, "an average touch's width: {}", tip.radius);
		feed(&mut tool, &mut core, 'd', &pen(50.0, 60.0, 8.0));
		assert!(core.overlay.tip.is_none(), "hidden while drawing");
		feed(&mut tool, &mut core, 'm', &pen(90.0, 60.0, 16.0));
		assert!(core.overlay.tip.is_none());
		feed(&mut tool, &mut core, 'u', &pen(90.0, 60.0, 24.0));
		assert!(core.overlay.tip.is_none(), "a lifted pen shows it again when it hovers");

		let mut marker = Draw::new(Pen::Highlighter);
		feed(&mut marker, &mut core, 'm', &mouse(70.0, 80.0, 30.0));
		let tip = core.overlay.tip.expect("the chisel shows");
		assert_eq!(tip.kind, TipKind::Marker(core.style.marker));
		let width = f64::from(core.style.highlighter * ink::HIGHLIGHTER_SCALE);
		assert!((tip.radius * 2.0 - width).abs() < 1e-6, "as wide as the stroke");
	}

	/// Draws `corners` with the pen, holds it until the snap and lifts it:
	/// the one shape left.
	fn held(corners: &[DVec2]) -> (Core, Shape) {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let points = path(corners);
		let end = stroke(&mut tool, &mut core, &points, 0.0);
		tick(&mut tool, &mut core, end + 520.0);
		let last = points[points.len() - 1];
		feed(&mut tool, &mut core, 'u', &pen(last.x, last.y, end + 530.0));
		let shape = only(&core);
		(core, shape)
	}

	#[test]
	fn a_held_double_headed_arrow_gets_a_head_at_each_end() {
		let (core, shape) = held(&[
			DVec2::new(120.0, 82.0),
			DVec2::new(100.0, 100.0),
			DVec2::new(120.0, 118.0),
			DVec2::new(100.0, 100.0),
			DVec2::new(320.0, 100.0),
			DVec2::new(300.0, 82.0),
			DVec2::new(320.0, 100.0),
			DVec2::new(300.0, 118.0),
		]);
		let Kind::Arrow(arrow) = &shape.kind else {
			panic!("an arrow, got {:?}", shape.kind)
		};
		assert!(arrow.heads.start != Head::None && arrow.heads.start == arrow.heads.end);
		assert_eq!(core.outbox.len(), 1, "one step");
	}

	#[test]
	fn a_held_bracket_snaps_to_an_open_bracket() {
		let (_, shape) = held(&[
			DVec2::new(140.0, 100.0),
			DVec2::new(100.0, 100.0),
			DVec2::new(100.0, 300.0),
			DVec2::new(140.0, 300.0),
		]);
		let Kind::Geo(geo) = &shape.kind else {
			panic!("a bracket, got {:?}", shape.kind)
		};
		assert_eq!((geo.form, geo.fill, shape.rotation), (Form::Bracket, None, 0.0));
		assert!((geo.w - 40.0).abs() < 4.0 && (geo.h - 200.0).abs() < 4.0, "{geo:?}");
	}

	#[test]
	fn turning_clings_to_eighth_turns_and_shift_steps_by_15_degrees() {
		let deg = f64::to_radians;
		let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
		assert!(close(snap_angle(deg(3.0), false), 0.0), "within 4° of upright");
		assert!(close(snap_angle(deg(-43.0), false), deg(-45.0)));
		assert!(close(snap_angle(deg(93.5), false), deg(90.0)));
		assert!(close(snap_angle(deg(10.0), false), deg(10.0)), "free elsewhere");
		assert!(close(snap_angle(deg(10.0), true), deg(15.0)));
		assert!(close(snap_angle(deg(-37.0), true), deg(-30.0)));
	}

	#[test]
	fn shift_makes_the_perfect_form() {
		let geo = |form, w, h| {
			Kind::Geo(Geo {
				form,
				w,
				h,
				stroke: crate::model::Stroke::default(),
				fill: None,
				label: Label::default(),
				fill_style: Default::default(),
				grown: DVec2::ZERO,
			})
		};
		let size = |kind: Kind| match kind {
			Kind::Geo(g) => (g.w, g.h),
			other => panic!("{other:?}"),
		};
		assert_eq!(size(perfect(geo(Form::Rect, 200.0, 120.0))), (200.0, 200.0), "a square");
		assert_eq!(size(perfect(geo(Form::Ellipse, -80.0, 150.0))), (-150.0, 150.0), "a circle");
		let (w, h) = size(perfect(geo(Form::Triangle, 100.0, 40.0)));
		assert!((h - 100.0 * 3.0_f64.sqrt() / 2.0).abs() < 1e-9 && w == 100.0, "equilateral");
		let (w, h) = size(perfect(geo(Form::Hexagon, 100.0, 100.0)));
		assert!((w / h - 2.0 / 3.0_f64.sqrt()).abs() < 1e-9, "regular: {w}×{h}");
		assert_eq!(size(perfect(geo(Form::Pill, 200.0, 60.0))), (200.0, 60.0), "no perfect pill");
	}

	#[test]
	fn shift_while_following_squares_a_snapped_rect_about_its_center() {
		let mut core = core();
		let mut tool = Draw::new(Pen::Ink);
		let end = stroke(&mut tool, &mut core, &rect_path(), 0.0);
		tick(&mut tool, &mut core, end + 520.0);
		let snapped = core.overlay.previews[0].shape.clone();
		let Kind::Geo(before) = &snapped.kind else {
			panic!("a rect")
		};
		let center = DVec2::new(snapped.x, snapped.y) + DVec2::new(before.w, before.h) * 0.5;
		// Pulled out a little and turned by 10°: Shift squares it and turns
		// it by 15°.
		let held = DVec2::new(100.0, 102.0) - center;
		let to = center + DVec2::from_angle(10.0_f64.to_radians()).rotate(held * 1.2);
		let mut p = pen(to.x, to.y, end + 560.0);
		p.mods.shift = true;
		feed(&mut tool, &mut core, 'm', &p);
		feed(&mut tool, &mut core, 'u', &p);
		let shape = only(&core);
		let Kind::Geo(after) = &shape.kind else {
			panic!("a rect")
		};
		assert!((after.w - after.h).abs() < 1e-9, "a square: {after:?}");
		assert!((shape.rotation - 15.0_f64.to_radians()).abs() < 1e-9, "{}", shape.rotation);
		let middle = DVec2::new(shape.x, shape.y)
			+ DVec2::from_angle(shape.rotation).rotate(DVec2::new(after.w, after.h) * 0.5);
		assert!(middle.distance(center) < 1e-6, "still centered");
	}

	#[test]
	fn a_held_step_becomes_an_elbow_connector() {
		let (_, shape) = held(&[
			DVec2::new(100.0, 100.0),
			DVec2::new(220.0, 100.0),
			DVec2::new(220.0, 220.0),
			DVec2::new(340.0, 220.0),
		]);
		let Kind::Arrow(arrow) = &shape.kind else {
			panic!("an elbow arrow, got {:?}", shape.kind)
		};
		assert_eq!(arrow.route, Route::Elbow);
		assert_eq!((arrow.heads.start, arrow.heads.end), (Head::None, Head::None), "no hook");
		let route = crate::geom::route(arrow);
		let corners: Vec<DVec2> = crate::geom::flatten::flatten(&route, 0.1)[0]
			.points
			.iter()
			.map(|&p| DVec2::new(shape.x, shape.y) + DVec2::from_angle(shape.rotation).rotate(p))
			.collect();
		let want = [(100.0, 100.0), (220.0, 100.0), (220.0, 220.0), (340.0, 220.0)];
		for (got, want) in corners.iter().zip(want) {
			assert!(got.distance(DVec2::new(want.0, want.1)) < 6.0, "{corners:?}");
		}
	}
}
