//! The state every gesture shares and the helpers that change it.

use std::{cell::RefCell, cmp::Reverse, rc::Rc};

use stencil_hash::{HashMap, HashSet};
use stencil_math::{DAffine2, DSize, DVec2};

use super::{Editing, Request, Style, tools::laser::Trail};
use crate::{
	camera::{Camera, Frame, Motion, Room},
	doc::{Doc, History},
	geom::{self, DRect, Skeleton},
	model::{
		Align, Arrow, Bind, BoldSpans, Change, Form, Head, Id, Ids, Kind, Op, Route, Shape, Snapshot,
		Terminal, Text, TextStyle, VAlign, ZIndex,
	},
	overlay::{Overlay, Selection},
};

/// The view size a [`Core`] assumes until the host tells it (CSS px).
const DEFAULT_VIEW: DVec2 = DVec2::new(1280.0, 800.0);
/// How far a bound end may drift before upkeep rewrites it (page units).
const DRIFT: f64 = 1e-7;
/// The length of the stub a straight arrow between overlapping shapes
/// keeps (page units).
const STUB: f64 = 10.0;
/// How long a straight arrow must be on screen to offer a bend handle at
/// its middle (shorter ones keep room for their end handles), view px.
const STRAIGHT_BEND_PX: f64 = 48.0;
/// How long a line's span must be on screen to offer a handle at its
/// middle that adds a point there (shorter ones keep room for the handles
/// at its ends), view px.
const ADD_SPAN_PX: f64 = 48.0;

/// The editor's shared state. Gestures read it and change the document
/// only through [`Core::commit`], so history, binding upkeep and the
/// outbox never miss an edit.
pub struct Core {
	/// The document.
	pub doc:            Doc,
	/// Local undo history.
	pub history:        History,
	/// The camera.
	pub camera:         Camera,
	/// Camera glides and inertia.
	pub motion:         Motion,
	/// View size, CSS px.
	pub view:           DVec2,
	/// Selected shapes.
	pub selection:      Vec<Id>,
	/// The entered group, whose children select directly.
	pub focus:          Option<Id>,
	/// The style new shapes take.
	pub style:          Style,
	/// Id minting.
	pub ids:            Ids,
	/// The chrome gestures draw, rebuilt as they go.
	pub overlay:        Overlay,
	/// The in-place text edit.
	pub editing:        Option<Editing>,
	/// The image in crop mode ([`super::crop`]).
	pub cropping:       Option<Id>,
	/// The area the host holds the camera on ([`super::Editor::set_frame`]).
	pub frame:          Option<Frame>,
	/// Crop mode was entered on [`Self::cropping`] by the host
	/// ([`super::Editor::crop`]), which may crop a picture it keeps locked.
	pub crop_held:      bool,
	/// The last press was a finger or a pen: chrome the pointer works
	/// (crop handles) is finger-sized.
	pub coarse:         bool,
	/// The host document's input tuning (touch slop, long press), so finger
	/// gestures here agree with the rest of the window
	/// ([`super::Editor::set_tuning`]).
	pub tuning:         stencil_ui::InputTuning,
	/// Resize handles are round touch dots a finger reaches from
	/// [`crate::render::DOT_HIT`] ([`super::Editor::set_dots`]).
	pub dots:           bool,
	/// Requests for the host.
	pub requests:       Vec<Request>,
	/// Local edits not yet taken by the host.
	pub outbox:         Vec<Change>,
	/// The latest input or tick time, ms.
	pub now:            f64,
	/// A gesture hides the selection's handles (while translating).
	pub handles_hidden: bool,
	/// A [`super::Batch`] is open: every commit joins its one undo step.
	pub batching:       bool,
	/// The laser pointer's trail, fading on whatever the tool.
	pub laser:          Trail,
	/// The last copies made (a duplicate, a paste, an ⌥-drag): the
	/// top-level shapes they were made from and the copies, for the next
	/// duplicate or paste to step on from.
	pub copies:         Option<(Vec<Id>, Vec<Id>)>,
	/// Text boxes a gesture just resized, to refit to their text with the
	/// host's measurer ([`super::Editor::refit`]).
	pub refit:          Vec<Id>,
	/// Shapes' hit geometry, built on first use (hover, press, pen hover,
	/// eraser, brushes).
	skeletons:          RefCell<Skeletons>,
}

/// Shapes' local [`Skeleton`]s by id, each with the [`Doc::version`] it
/// was built at: a newer version builds it again.
#[derive(Default)]
struct Skeletons {
	built: HashMap<Id, (u64, Rc<Skeleton>)>,
	/// At this many entries the next insert first drops the stale ones.
	limit: usize,
}

/// The fewest entries [`Skeletons`] keeps before pruning.
const SKELETONS_MIN: usize = 256;

impl Core {
	/// A core over `snapshot`, minting ids from `seed`, with a default
	/// camera and a 1280×800 view.
	#[must_use]
	pub fn new(snapshot: Snapshot, seed: u64) -> Self {
		Self {
			doc:            Doc::new(snapshot),
			history:        History::new(),
			camera:         Camera::default(),
			motion:         Motion::default(),
			view:           DEFAULT_VIEW,
			selection:      Vec::new(),
			focus:          None,
			style:          Style::default(),
			ids:            Ids::new(seed),
			overlay:        Overlay::default(),
			editing:        None,
			cropping:       None,
			frame:          None,
			crop_held:      false,
			coarse:         false,
			tuning:         stencil_ui::InputTuning::default(),
			dots:           false,
			requests:       Vec::new(),
			outbox:         Vec::new(),
			now:            0.0,
			handles_hidden: false,
			batching:       false,
			laser:          Trail::default(),
			copies:         None,
			refit:          Vec::new(),
			skeletons:      RefCell::default(),
		}
	}

	/// Applies a local edit: binding upkeep (arrows bound to moved or
	/// resized shapes follow, ends bound to removed shapes detach in place)
	/// is folded into the same change, which is recorded in history and
	/// queued for the host. Empty changes do nothing.
	pub fn commit(&mut self, change: Change) {
		if change.is_empty() {
			return;
		}
		let mut forward = change;
		let mut inverse = self.doc.apply(&forward);
		let upkeep = self.upkeep(&forward);
		if !upkeep.is_empty() {
			let mut ops = self.doc.apply(&upkeep).ops;
			ops.append(&mut inverse.ops);
			inverse.ops = ops;
			forward.ops.extend(upkeep.ops);
		}
		self.history.record(forward.clone(), inverse);
		self.outbox.push(forward);
	}

	/// The arrows `change` disturbed, re-resolved: bound to a shape it
	/// wrote (or a descendant of a group it wrote), or written themselves.
	/// Only arrows the change did not write carry their bends along.
	fn upkeep(&self, change: &Change) -> Change {
		let mut touched: Vec<Id> = Vec::new();
		let mut written = HashSet::default();
		for op in &change.ops {
			match op {
				Op::Put(shape) => {
					touched.push(shape.id);
					written.insert(shape.id);
				},
				Op::Remove(id) => touched.push(*id),
				Op::PutAsset(_) | Op::RemoveAsset(_) | Op::Meta(_) => {},
			}
		}
		let mut seen = HashSet::default();
		let mut arrows = Vec::new();
		let mut stack = touched;
		while let Some(id) = stack.pop() {
			if !seen.insert(id) {
				continue;
			}
			stack.extend_from_slice(self.doc.children(Some(id)));
			arrows.extend_from_slice(self.doc.bound_to(id));
			if matches!(self.doc.shape(id).map(|s| &s.kind), Some(Kind::Arrow(_))) {
				arrows.push(id);
			}
		}
		arrows.sort_unstable();
		arrows.dedup();
		let ops = arrows
			.into_iter()
			.filter_map(|id| self.resolve_arrow(self.doc.shape(id)?, !written.contains(&id)))
			.map(Op::Put)
			.collect();
		Change { ops }
	}

	/// The page point a bound end aims from: its anchor on its target.
	pub(crate) fn anchor_page(&self, bind: &Bind) -> Option<DVec2> {
		let target = self.doc.shape(bind.target)?;
		let f = geom::frame(target);
		let local = f.origin() + bind.anchor * DVec2::from(f.size());
		Some(self.doc.transform(bind.target).transform_point2(local))
	}

	/// `shape` (an arrow) with its bound ends re-resolved and ends bound to
	/// missing or unbindable shapes detached, its bend and waypoints carried
	/// along when `carry` ([`geom::follow`]); `None` when nothing changed.
	pub(crate) fn resolve_arrow(&self, shape: &Shape, carry: bool) -> Option<Shape> {
		let Kind::Arrow(arrow) = &shape.kind else {
			return None;
		};
		let mut next = self.resolve(arrow, self.doc.transform(shape.id), Some(shape.id));
		if carry {
			geom::follow(&mut next, [arrow.start.point, arrow.end.point]);
		}
		(next != *arrow).then(|| Shape { kind: Kind::Arrow(next), ..shape.clone() })
	}

	/// `arrow`, placed on the page by `to_page`, with its bound ends where
	/// their bindings put them; ends bound to `own` (the arrow itself) or to
	/// missing or unbindable shapes detach in place.
	///
	/// A bound end comes in from its neighbor on the route (the next
	/// waypoint, a curve's control, else the other end's anchor; square to
	/// an elbow's first or last leg) and stops where that line meets its
	/// target's outline, off it by the gap its head needs. Overlapping
	/// targets that put a straight arrow's ends past each other leave a
	/// short stub from the start toward the end's shape.
	pub(crate) fn resolve(&self, arrow: &Arrow, to_page: DAffine2, own: Option<Id>) -> Arrow {
		let to_local = to_page.inverse();
		let aim = |term: &Terminal| {
			term
				.bind
				.and_then(|b| self.anchor_page(&b))
				.map_or(term.point, |p| to_local.transform_point2(p))
		};
		let aims = [aim(&arrow.start), aim(&arrow.end)];
		let middle = match arrow.route {
			Route::Curve => Some(
				arrow
					.bend
					.unwrap_or_else(|| geom::default_bend(aims[0], aims[1], Route::Curve)),
			),
			Route::Elbow => Some(arrow.bend.unwrap_or_else(|| (aims[0] + aims[1]) * 0.5)),
			Route::Straight => None,
		};
		let neighbors = [
			arrow
				.waypoints
				.first()
				.copied()
				.or(middle)
				.unwrap_or(aims[1]),
			arrow
				.waypoints
				.last()
				.copied()
				.or(middle)
				.unwrap_or(aims[0]),
		];
		let axes = geom::elbow_axes(arrow);
		let heads = [arrow.heads.start, arrow.heads.end];
		let mut next = arrow.clone();
		for (i, end) in [&mut next.start, &mut next.end].into_iter().enumerate() {
			let Some(bind) = end.bind else {
				continue;
			};
			let Some(target) = self
				.doc
				.shape(bind.target)
				.filter(|t| own != Some(bind.target) && geom::can_bind(t))
			else {
				end.bind = None;
				continue;
			};
			let toward = axes.map_or(neighbors[i], |axes| {
				let along = |p: DVec2| aims[i] + axes[i] * axes[i].dot(p - aims[i]);
				[along(neighbors[i]), along(aims[1 - i])]
					.into_iter()
					.find(|p| p.distance(aims[i]) > 1e-9)
					.unwrap_or(neighbors[i])
			});
			let to_target = self.doc.transform(bind.target).inverse() * to_page;
			let gap = if heads[i] == Head::None {
				0.0
			} else {
				geom::bind_gap(target, arrow.stroke.width)
			};
			let at = geom::bind_point(target, &bind, to_target.transform_point2(toward), gap);
			let point = to_target.inverse().transform_point2(at);
			if point.distance(end.point) > DRIFT {
				end.point = point;
			}
		}
		if arrow.route == Route::Straight
			&& arrow.waypoints.is_empty()
			&& let (Some(a), Some(b)) = (next.start.bind, next.end.bind)
			&& a.target != b.target
			&& !a.precise
			&& !b.precise
			&& let Some(u) = (aims[1] - aims[0]).try_normalize()
			&& (next.end.point - next.start.point).dot(u) <= 0.0
		{
			next.end.point = next.start.point + u * STUB;
		}
		next
	}

	/// Seals the current undo step: the next commit starts a new one.
	///
	/// Does nothing while a freshly created text box is being edited, so
	/// its creation and its text land in one step (and an empty or
	/// cancelled one bails cleanly), nor while a batch is open or an image
	/// is in crop mode (its whole session undoes as one step).
	pub fn mark(&mut self) {
		if self.batching || self.cropping.is_some() || self.editing.as_ref().is_some_and(|e| e.fresh)
		{
			return;
		}
		self.history.mark();
	}

	/// Abandons every commit since the last mark (an Escaped gesture).
	pub fn bail(&mut self) {
		if let Some(change) = self.history.bail() {
			self.replay(change);
		}
	}

	/// Applies a change from history, with binding upkeep against the
	/// current document (arrows bound since that step was recorded follow
	/// too); the upkeep goes out with the change but is not recorded.
	fn replay(&mut self, mut change: Change) {
		self.doc.apply(&change);
		let upkeep = self.upkeep(&change);
		if !upkeep.is_empty() {
			self.doc.apply(&upkeep);
			change.ops.extend(upkeep.ops);
		}
		self.outbox.push(change);
		self.prune();
	}

	/// Takes back the newest undo step; whether there was one.
	pub fn undo(&mut self) -> bool {
		self.editing = None;
		self.cropping = None;
		let Some(change) = self.history.undo() else {
			return false;
		};
		self.replay(change);
		true
	}

	/// Repeats the newest undone step; whether there was one.
	pub fn redo(&mut self) -> bool {
		self.editing = None;
		self.cropping = None;
		let Some(change) = self.history.redo() else {
			return false;
		};
		self.replay(change);
		true
	}

	/// Drops selected, focused and edited shapes that no longer exist.
	pub(crate) fn prune(&mut self) {
		let doc = &self.doc;
		self.selection.retain(|&id| doc.shape(id).is_some());
		if self.focus.is_some_and(|f| doc.shape(f).is_none()) {
			self.focus = None;
		}
		if self
			.editing
			.as_ref()
			.is_some_and(|e| doc.shape(e.id).is_none())
		{
			self.editing = None;
		}
		if self.cropping.is_some_and(|id| doc.shape(id).is_none()) {
			self.cropping = None;
		}
	}

	/// The page point under view point `v`.
	#[must_use]
	pub fn page(&self, v: DVec2) -> DVec2 {
		self.camera.to_page(v)
	}

	/// Where user motion may take the camera: around the document's
	/// content, as the view sees it.
	#[must_use]
	pub fn room(&self) -> Room {
		Room { content: self.doc.content(), view: self.view, frame: self.frame }
	}

	/// The hit tolerance, 8 view px in page units.
	#[must_use]
	pub fn tolerance(&self) -> f64 {
		8.0 / self.camera.zoom
	}

	/// The group `id` sits in (a present group), `None` on the page.
	#[must_use]
	pub fn parent(&self, id: Id) -> Option<Id> {
		self.doc.parent(id)
	}

	/// `id`'s ancestors, nearest first (the document's resolved tree, so
	/// finite even over cyclic parent records).
	pub(crate) fn ancestors(&self, id: Id) -> impl Iterator<Item = Id> + '_ {
		std::iter::successors(self.parent(id), |&p| self.parent(p))
	}

	/// Whether `id` or a group it sits in is locked.
	#[must_use]
	pub fn locked(&self, id: Id) -> bool {
		std::iter::once(id)
			.chain(self.ancestors(id))
			.any(|a| self.doc.shape(a).is_some_and(|s| s.locked))
	}

	/// `id` and everything inside it, parents before children.
	#[must_use]
	pub fn subtree(&self, id: Id) -> Vec<Id> {
		let mut out = vec![id];
		let mut i = 0;
		while i < out.len() && out.len() < 1 << 20 {
			out.extend_from_slice(self.doc.children(Some(out[i])));
			i += 1;
		}
		out
	}

	/// The non-group shapes in `ids`' subtrees.
	#[must_use]
	pub fn leaves(&self, ids: &[Id]) -> Vec<Id> {
		let mut out = Vec::new();
		for &id in ids {
			for d in self.subtree(id) {
				if self
					.doc
					.shape(d)
					.is_some_and(|s| !matches!(s.kind, Kind::Group))
				{
					out.push(d);
				}
			}
		}
		out
	}

	/// `ids` without those inside another of them.
	#[must_use]
	pub fn roots(&self, ids: &[Id]) -> Vec<Id> {
		let set: HashSet<Id> = ids.iter().copied().collect();
		let mut out: Vec<Id> = ids
			.iter()
			.copied()
			.filter(|&id| {
				self.doc.shape(id).is_some() && !self.ancestors(id).any(|a| set.contains(&a))
			})
			.collect();
		out.dedup();
		out
	}

	/// The page rotation of `id`'s local frame (radians).
	#[must_use]
	pub fn page_rotation(&self, id: Option<Id>) -> f64 {
		id.map_or_default(|id| {
			let m = self.doc.transform(id).matrix2;
			m.x_axis.y.atan2(m.x_axis.x)
		})
	}

	/// The parent space → page transform of a shape in `parent`.
	#[must_use]
	pub fn parent_transform(&self, parent: Option<Id>) -> DAffine2 {
		parent.map_or(DAffine2::IDENTITY, |p| self.doc.transform(p))
	}

	/// `id`'s frame corners on the page (a group: its leaves' frame box).
	#[must_use]
	pub fn corners(&self, id: Id) -> Option<[DVec2; 4]> {
		let shape = self.doc.shape(id)?;
		if matches!(shape.kind, Kind::Group) {
			return Some(self.page_frame(id)?.corners());
		}
		let m = self.doc.transform(id);
		Some(geom::frame(shape).corners().map(|c| m.transform_point2(c)))
	}

	/// The page box of `id`'s frame (groups: their leaves'); `None` when
	/// absent or an empty group.
	#[must_use]
	pub fn page_frame(&self, id: Id) -> Option<DRect> {
		let shape = self.doc.shape(id)?;
		if matches!(shape.kind, Kind::Group) {
			return self
				.leaves(&[id])
				.into_iter()
				.filter_map(|l| self.page_frame(l))
				.reduce(|a, b| a.union(&b));
		}
		DRect::from_points(self.corners(id)?)
	}

	/// The page box of several shapes' frames.
	#[must_use]
	pub fn union_frame(&self, ids: &[Id]) -> Option<DRect> {
		ids.iter()
			.filter_map(|&id| self.page_frame(id))
			.reduce(|a, b| a.union(&b))
	}

	/// The focus chain: the entered group and the groups around it.
	fn focus_chain(&self) -> Vec<Id> {
		self
			.focus
			.into_iter()
			.chain(self.focus.into_iter().flat_map(|f| self.ancestors(f)))
			.collect()
	}

	/// The shape a click on `id` selects at the current group level: `id`
	/// itself inside the entered group, else the outermost group around it
	/// that sits in the focus chain.
	#[must_use]
	pub fn selectable(&self, id: Id) -> Id {
		let chain = self.focus_chain();
		let mut at = id;
		while let Some(p) = self.parent(at)
			&& !chain.contains(&p)
		{
			at = p;
		}
		at
	}

	/// The non-group shapes near page point `p`, topmost first.
	fn candidates(&self, p: DVec2, reach: f64) -> Vec<Id> {
		let mut out = Vec::new();
		self
			.doc
			.query(DRect::from_center_size(p, DSize::new(reach * 2.0, reach * 2.0)), &mut out);
		out.sort_unstable_by_key(|&id| (Reverse(self.doc.depth(id)), Reverse(id)));
		out.dedup();
		out
	}

	/// The topmost unlocked shape at page point `p`, as selectable at the
	/// current group level (a child of an unentered group selects the
	/// group).
	#[must_use]
	pub fn shape_at(&self, p: DVec2) -> Option<Id> {
		self.leaf_at(p).map(|id| self.selectable(id))
	}

	/// The smallest unlocked shape whose closed outline holds page point
	/// `p`, as selectable at the current group level: where nothing hits
	/// ([`Self::shape_at`]), a click inside a hollow shape selects it.
	#[must_use]
	pub fn hollow_at(&self, p: DVec2) -> Option<Id> {
		self.hollow_leaf_at(p).map(|id| self.selectable(id))
	}

	/// The smallest unlocked shape enclosing `p`, even inside a group.
	pub(crate) fn hollow_leaf_at(&self, p: DVec2) -> Option<Id> {
		self
			.candidates(p, 0.0)
			.into_iter()
			.filter(|&id| !self.locked(id))
			.filter(|&id| {
				self
					.skeleton(id)
					.is_some_and(|s| s.within(self.doc.transform(id).inverse().transform_point2(p)))
			})
			.filter_map(|id| Some((id, self.page_frame(id)?)))
			.min_by(|(_, a), (_, b)| (a.w * a.h).total_cmp(&(b.w * b.h)))
			.map(|(id, _)| id)
	}

	/// Shape `id`'s hit geometry, local; `None` when it is absent. Built once
	/// per version of the shape and shared until it changes.
	#[must_use]
	pub fn skeleton(&self, id: Id) -> Option<Rc<Skeleton>> {
		let version = self.doc.version(id);
		let mut cache = self.skeletons.borrow_mut();
		if let Some((built, skeleton)) = cache.built.get(&id)
			&& *built == version
		{
			return Some(Rc::clone(skeleton));
		}
		let skeleton = Rc::new(Skeleton::new(self.doc.shape(id)?));
		if cache.built.len() >= cache.limit {
			cache
				.built
				.retain(|&id, (built, _)| self.doc.version(id) == *built);
			cache.limit = (cache.built.len() * 2).max(SKELETONS_MIN);
		}
		cache.built.insert(id, (version, Rc::clone(&skeleton)));
		Some(skeleton)
	}

	/// The topmost unlocked non-group shape at page point `p`.
	#[must_use]
	pub fn leaf_at(&self, p: DVec2) -> Option<Id> {
		self.leaf_near(p, self.tolerance())
	}

	/// The topmost unlocked non-group shape whose geometry lies within
	/// `reach` (page units) of page point `p`.
	#[must_use]
	pub fn leaf_near(&self, p: DVec2, reach: f64) -> Option<Id> {
		self.candidates(p, reach).into_iter().find(|&id| {
			!self.locked(id)
				&& self.skeleton(id).is_some_and(|s| {
					let local = self.doc.transform(id).inverse().transform_point2(p);
					s.hit(local, reach).is_some()
				})
		})
	}

	/// The topmost shape at page point `p` an arrow end may attach to,
	/// skipping `except` (the arrow itself).
	#[must_use]
	pub fn bindable_at(&self, p: DVec2, except: &[Id]) -> Option<Id> {
		let tol = self.tolerance();
		self.candidates(p, tol).into_iter().find(|&id| {
			if except.contains(&id) {
				return false;
			}
			if !self.doc.shape(id).is_some_and(geom::can_bind) {
				return false;
			}
			let Some(skeleton) = self.skeleton(id) else {
				return false;
			};
			let local = self.doc.transform(id).inverse().transform_point2(p);
			// Arrow ends attach inside hollow shapes too.
			skeleton.hit(local, tol).is_some() || skeleton.within(local)
		})
	}

	/// Replaces the selection.
	pub fn set_selection(&mut self, ids: Vec<Id>) {
		let mut out: Vec<Id> = Vec::with_capacity(ids.len());
		for id in ids {
			if self.doc.shape(id).is_some() && !out.contains(&id) {
				out.push(id);
			}
		}
		self.selection = out;
	}

	/// A key above every child of `parent`.
	#[must_use]
	pub fn top_index(&self, parent: Option<Id>) -> ZIndex {
		self
			.doc
			.children(parent)
			.last()
			.and_then(|&id| self.doc.shape(id))
			.map_or_else(ZIndex::first, |s| ZIndex::between(Some(&s.index), None))
	}

	/// A new shape of `kind` with its local origin at page point `at`, on
	/// the page (or in the entered group), above everything there, with the
	/// current opacity. Not committed.
	#[must_use]
	pub fn new_shape(&mut self, kind: Kind, at: DVec2) -> Shape {
		let parent = self
			.focus
			.filter(|&f| matches!(self.doc.shape(f).map(|s| &s.kind), Some(Kind::Group)));
		let local = self.parent_transform(parent).inverse().transform_point2(at);
		let mut shape = Shape::new(self.ids.mint(), self.top_index(parent), kind);
		shape.parent = parent;
		shape.x = local.x;
		shape.y = local.y;
		shape.rotation = -self.page_rotation(parent);
		shape.opacity = self.style.opacity;
		shape
	}

	/// A new empty autosizing text box for a click at page point `at` (one
	/// line tall, its first line centered on `at`), in the current text
	/// style. Not committed.
	#[must_use]
	pub fn new_text(&mut self, at: DVec2) -> Shape {
		let style = TextStyle { align: Align::Start, valign: VAlign::Top, ..self.style.text };
		let size = f64::from(style.size);
		let (w, h) = (size, size * 1.2);
		let text = Text { text: String::new(), w, h, style, bold: BoldSpans::NONE, autosize: true };
		self.new_shape(Kind::Text(text), at - DVec2::new(0.0, h * 0.5))
	}

	/// Starts typing in a new empty text box at page point `at` (a click of
	/// the text tool, a double click or double tap elsewhere): it is
	/// selected and edited, its creation and what is typed one undo step.
	pub fn start_text(&mut self, at: DVec2) {
		let shape = self.new_text(at);
		let id = shape.id;
		self.mark();
		self.commit(Change::from(Op::Put(shape)));
		self.set_selection(vec![id]);
		self.begin_edit(id, true);
	}

	/// Deletes `ids` with their descendants as one commit (groups they
	/// leave empty go too).
	pub fn delete(&mut self, ids: &[Id]) {
		let mut gone: Vec<Id> = Vec::new();
		let mut set = HashSet::default();
		for &id in ids {
			for d in self.subtree(id) {
				if self.doc.shape(d).is_some() && set.insert(d) {
					gone.push(d);
				}
			}
		}
		// Groups left without children go with them.
		let mut i = 0;
		while i < gone.len() {
			if let Some(parent) = self.parent(gone[i])
				&& !set.contains(&parent)
				&& self
					.doc
					.children(Some(parent))
					.iter()
					.all(|c| set.contains(c))
			{
				set.insert(parent);
				gone.push(parent);
			}
			i += 1;
		}
		if gone.is_empty() {
			return;
		}
		self.commit(Change { ops: gone.into_iter().map(Op::Remove).collect() });
		self.prune();
	}

	/// Starts editing `id`'s text in place. An existing shape's edit starts
	/// a new undo step, so what is typed undoes as one; a `fresh` shape's
	/// joins the step that created it.
	pub fn begin_edit(&mut self, id: Id, fresh: bool) {
		if !fresh {
			self.mark();
		}
		self.editing = super::edit::open(self, id, fresh);
	}

	/// Asks the host for something.
	pub fn request(&mut self, request: Request) {
		self.requests.push(request);
	}

	/// The selection box and handles for the current selection.
	#[must_use]
	pub fn selection_chrome(&self) -> Option<Selection> {
		let ids = &self.selection;
		let first = *ids.first()?;
		let unlocked = ids.iter().any(|&id| !self.locked(id));
		let handles = unlocked && !self.handles_hidden;
		if let [only] = ids.as_slice()
			&& let Some(shape) = self.doc.shape(*only)
		{
			let corners = self.corners(first)?;
			let m = self.doc.transform(first);
			return Some(match &shape.kind {
				Kind::Line(l) if handles => {
					let page = |p: DVec2| m.transform_point2(p);
					let points = geom::line_points(l);
					let adds = geom::line_midpoints(l)
						.into_iter()
						.zip(points.array_windows())
						.map(|(mid, &[a, b])| {
							(a.distance(b) * self.camera.zoom >= ADD_SPAN_PX).then(|| page(mid))
						})
						.collect();
					Selection {
						corners,
						resize: false,
						wrap: false,
						rotate: false,
						ends: Some([l.start, l.end].map(page)),
						bend: None,
						vertices: l.waypoints.iter().map(|&p| page(p)).collect(),
						adds,
						clones: false,
					}
				},
				Kind::Line(_) => Selection {
					corners,
					resize: false,
					wrap: false,
					rotate: false,
					ends: None,
					bend: None,
					vertices: Vec::new(),
					adds: Vec::new(),
					clones: false,
				},
				Kind::Arrow(a) => Selection {
					corners,
					resize: false,
					wrap: false,
					rotate: false,
					ends: handles.then(|| [a.start.point, a.end.point].map(|p| m.transform_point2(p))),
					bend: handles
						.then(|| geom::bend_handle(a))
						.flatten()
						.filter(|_| {
							a.route != Route::Straight
								|| a.start.point.distance(a.end.point) * self.camera.zoom
									>= STRAIGHT_BEND_PX
						})
						.map(|p| m.transform_point2(p)),
					vertices: Vec::new(),
					adds: Vec::new(),
					clones: false,
				},
				// A bracket's frame runs along its open side: pad the box so
				// it does not read as a closed outline.
				Kind::Geo(g) if g.form.is_open() => Selection {
					corners:  padded(corners, OPEN_FORM_PAD / self.camera.zoom.max(f64::MIN_POSITIVE)),
					resize:   handles,
					wrap:     false,
					rotate:   handles,
					ends:     None,
					bend:     None,
					vertices: Vec::new(),
					adds:     Vec::new(),
					clones:   false,
				},
				_ => Selection {
					corners,
					resize: handles,
					wrap: matches!(shape.kind, Kind::Text(_)),
					rotate: handles,
					ends: None,
					bend: None,
					vertices: Vec::new(),
					adds: Vec::new(),
					clones: handles
						&& !self.locked(first)
						&& matches!(&shape.kind, Kind::Geo(g) if g.form == Form::Note),
				},
			});
		}
		let corners = self.box_corners(ids)?;
		Some(Selection {
			corners,
			resize: handles,
			wrap: false,
			rotate: handles,
			ends: None,
			bend: None,
			vertices: Vec::new(),
			adds: Vec::new(),
			clones: false,
		})
	}

	/// The selection box's page corners: oriented when every shape shares
	/// one rotation, else the page box of their frames.
	#[must_use]
	pub fn box_corners(&self, ids: &[Id]) -> Option<[DVec2; 4]> {
		if let [only] = ids {
			return self.corners(*only);
		}
		let rotations: Vec<f64> = ids
			.iter()
			.filter(|&&id| self.doc.shape(id).is_some())
			.map(|&id| match self.doc.shape(id).map(|s| &s.kind) {
				Some(Kind::Group) => 0.0,
				_ => self.page_rotation(Some(id)),
			})
			.collect();
		let first = *rotations.first()?;
		let shared = rotations.iter().all(|r| angle_eq(*r, first));
		if shared && !angle_eq(first, 0.0) {
			let to_box = DAffine2::from_angle(-first);
			let points = ids
				.iter()
				.filter_map(|&id| self.corners(id))
				.flatten()
				.map(|p| to_box.transform_point2(p));
			let r = DRect::from_points(points)?;
			let back = DAffine2::from_angle(first);
			return Some(r.corners().map(|c| back.transform_point2(c)));
		}
		Some(self.union_frame(ids)?.corners())
	}
}

/// How far (view px) the selection box of a bracket or brace stands off it.
const OPEN_FORM_PAD: f64 = 6.0;

/// A box's four corners (in order round it) grown by `pad` on every side,
/// along its own edges.
fn padded(corners: [DVec2; 4], pad: f64) -> [DVec2; 4] {
	let u = (corners[1] - corners[0])
		.try_normalize()
		.unwrap_or(DVec2::X);
	let v = (corners[3] - corners[0])
		.try_normalize()
		.unwrap_or_else(|| u.perp());
	let (u, v) = (u * pad, v * pad);
	[corners[0] - u - v, corners[1] + u - v, corners[2] + u + v, corners[3] - u + v]
}

/// Whether two angles agree within 1e-4 rad (modulo a full turn).
fn angle_eq(a: f64, b: f64) -> bool {
	let d = (a - b).rem_euclid(std::f64::consts::TAU);
	d < 1e-4 || std::f64::consts::TAU - d < 1e-4
}
