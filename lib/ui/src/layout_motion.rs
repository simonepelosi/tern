//! Opt-in layout motion. Capture the converged layout only; sampling travel is
//! a compositor animation, not an inline style mutation or another layout read.
//!
//! - [`Document::set_flip`]: a node travels from where it is drawn to each new
//!   layout box.
//! - [`Document::glide_to`]: an indicator (a segmented thumb, a selection
//!   plate) covers another element's border box, placed in the final layout
//!   pass and traveling there by the same FLIP: a retarget mid-flight turns
//!   from the drawn box, and a target that goes away leaves the indicator on
//!   its last box. The indicator may lie in another layer than its target (a
//!   view over a scrolling list): they share a layout ancestor.
//!   [`Document::glide_from`] sets a fresh one off from another element's box,
//!   or from where it shows, instead of landing; [`Document::on_flip_travel`]
//!   lets a drawing riding the indicator plan itself as each travel (a retarget
//!   included) starts.
//! - [`Flip`]: a spring or an eased curve, optionally
//!   [`translate_only`](Flip::translate_only) so a size lands at once and
//!   nothing drawn is scaled on the way.
//! - [`Document::exit_then`]: a removed surface stays drawn, inert, until its
//!   fade or the stylesheet's own exit (a class's transitions and animations)
//!   ends, is canceled, or reduced motion skips it.

use smallvec::SmallVec;
use stencil_hash::HashMap;

use crate::{
	Document, NodeId,
	anim::{AnimId, AnimPlayState, Keyframe, Timing},
	css::{Length, Property, TimingFunction, TransformOp, Value, physics::SpringParams},
	gfx::Rect,
	paint::geometry,
};

/// Timing of a retained element's layout transition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Flip {
	ms:        f64,
	easing:    TimingFunction,
	/// Only the position travels; a new size lands at once.
	translate: bool,
}

impl Flip {
	/// A spring with perceptual duration in milliseconds and signed bounce (-1,
	/// 1). It runs on past that duration until it rests: ending there would
	/// snap a travel the last of its way.
	pub fn spring(duration_ms: f64, bounce: f32) -> Self {
		/// How far off its box a travel may end, as a fraction of its length:
		/// a quarter px in 1000.
		const REST: f64 = 0.00025;
		assert!(
			duration_ms.is_finite()
				&& duration_ms >= 0.0
				&& duration_ms <= f64::from(f32::MAX)
				&& bounce.is_finite()
				&& bounce.abs() < 1.0
		);
		let duration = (duration_ms / 1000.0).max(0.001) as f32;
		let ms = if duration_ms > 0.0 {
			let spring = SpringParams::from_duration(f64::from(duration), f64::from(bounce));
			spring.rest_time(-1.0, 0.0, REST, f64::INFINITY) * 1000.0
		} else {
			0.0
		};
		Self { ms, easing: TimingFunction::Spring { duration, bounce }, translate: false }
	}

	/// An eased curve (`cubic-bezier`, `steps`, `linear`) over
	/// `duration_ms`.
	pub fn eased(duration_ms: f64, easing: TimingFunction) -> Self {
		assert!(duration_ms.is_finite() && duration_ms >= 0.0 && duration_ms <= f64::from(f32::MAX));
		Self { ms: duration_ms, easing, translate: false }
	}

	/// The same timing travelling the position alone: a new size lands at
	/// once instead of growing from the old one by a scale, so what the
	/// element draws (text, a shape, rounded corners) is never stretched on
	/// the way. A retarget turns from the drawn position.
	#[must_use]
	pub const fn translate_only(self) -> Self {
		Self { translate: true, ..self }
	}

	/// The travel's animation timing, for an animation that keeps pace with it.
	pub fn timing(self) -> Timing {
		Timing { duration: self.ms, easing: self.easing, ..Timing::default() }
	}

	/// How far along a travel `elapsed_ms` into its run is drawn: 0 at its
	/// start, 1 from its end on (a bouncy spring passes 1 on its way). What
	/// keeps pace with a layout travel (a shape drawn around the moving box)
	/// samples its keyframes here.
	pub fn progress(self, elapsed_ms: f64) -> f32 {
		if elapsed_ms >= self.ms {
			return 1.0;
		}
		if elapsed_ms <= 0.0 {
			return 0.0;
		}
		self
			.easing
			.evaluate_in((elapsed_ms / self.ms) as f32, (self.ms / 1000.0) as f32)
	}
}

/// Removal keeps the element alive, but inert, through its final fade.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExitTransition(ExitKind);
#[derive(Clone, Copy, Debug, PartialEq)]
enum ExitKind {
	Fade(f64),
	Class(&'static str),
}
impl ExitTransition {
	/// Fade from the currently displayed opacity. Reduced motion removes
	/// immediately.
	pub fn fade(duration_ms: f64) -> Self {
		assert!(duration_ms.is_finite() && duration_ms >= 0.0);
		Self(ExitKind::Fade(duration_ms))
	}

	/// Let the stylesheet draw the exit while `class` is present. It ends when
	/// the CSS transitions and finite animations running in the node's subtree
	/// after the class took effect have finished or were canceled (none: on
	/// the frame after that style pass); reduced motion ends it at once.
	/// Neither the app nor this call supplies a duration.
	pub const fn class(class: &'static str) -> Self {
		Self(ExitKind::Class(class))
	}
}

#[derive(Clone, Copy)]
struct BoxAt {
	root:    Rect,
	local:   Rect,
	carrier: Option<NodeId>,
}
#[derive(Clone, Copy)]
struct Run {
	effect: AnimId,
	from:   Rect,
	timing: Flip,
	start:  f64,
}
#[derive(Clone, Copy)]
struct Target {
	flip:  Flip,
	last:  Option<BoxAt>,
	run:   Option<Run>,
	/// The next travel holds until the frame revealing it is out
	/// ([`Document::defer_flip`]).
	defer: bool,
}
enum ExitRun {
	Fade(AnimId),
	/// `styled`: the style stage recomputed the node since the class was
	/// set (its transitions and animations have started by then).
	Class {
		name:   &'static str,
		added:  bool,
		styled: bool,
	},
}
struct Exit {
	run:       ExitRun,
	was_inert: bool,
	done:      Box<dyn FnOnce(&mut Document)>,
	/// A keyed template row's exit ([`Document::exit_retained`]): re-entry
	/// cancels it and takes its subtree back as it was.
	retained:  bool,
}
/// An indicator covering its target's border box ([`Document::glide_to`]).
#[derive(Clone, Copy)]
struct Track {
	/// The element covered; `None` once it went away.
	target: Option<NodeId>,
	/// The box last placed, in the indicator's layout parent: held while the
	/// target has no box.
	at:     Option<Rect>,
	/// Where a fresh indicator sets off from ([`Document::glide_from`]),
	/// until its first placement.
	from:   Option<GlideFrom>,
}

/// Where a fresh indicator sets off from ([`Document::glide_from`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlideFrom {
	/// The node's border box as laid out.
	Box(NodeId),
	/// Where the node shows: its border box through every transform on the
	/// way to the window (a travel of its own included), taken back into
	/// the indicator's layout parent. A tab sliding away from where it
	/// was, or a closed tab's last frame lifted into another layer.
	Drawn(NodeId),
}

impl GlideFrom {
	const fn node(self) -> NodeId {
		match self {
			Self::Box(n) | Self::Drawn(n) => n,
		}
	}
}

/// A layout travel as it starts ([`Document::on_flip_travel`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlipTravel {
	/// The box it sets off from, as drawn at that instant, in layout px of
	/// the indicator's parent, or for ordinary FLIP its nearest FLIP ancestor
	/// (else the document): with [`Self::to`], the sizes
	/// and offset a drawing riding the travel needs.
	pub from:     Rect,
	/// The box it goes to, in the same px.
	pub to:       Rect,
	/// Its compositor animation.
	pub effect:   AnimId,
	/// Its timing.
	pub flip:     Flip,
	/// It turned from a travel under way (a retarget), not from rest.
	pub retarget: bool,
	/// It waits for the frame that reveals it ([`Document::defer_flip`]).
	pub deferred: bool,
}

type TravelHook = Box<dyn FnMut(&mut Document, FlipTravel)>;

#[derive(Default)]
pub(crate) struct State {
	targets: HashMap<NodeId, Target>,
	exits:   HashMap<NodeId, Exit>,
	glides:  HashMap<NodeId, Track>,
	/// [`Document::on_flip_travel`].
	hooks:   HashMap<NodeId, TravelHook>,
	/// Rows let go of inside an exiting subtree, by the exiting node: drawn
	/// until that exit ends or is canceled, then pruned
	/// ([`Document::prune_after_exit`]).
	pruned:  HashMap<NodeId, NodeId>,
}
impl State {
	pub(crate) fn freed(&mut self, node: NodeId) {
		self.targets.remove(&node);
		self.exits.remove(&node);
		if !self.hooks.is_empty() {
			self.hooks.remove(&node);
		}
		if !self.pruned.is_empty() {
			self.pruned.remove(&node);
		}
		if self.glides.is_empty() {
			return;
		}
		self.glides.remove(&node);
		for track in self.glides.values_mut() {
			if track.target == Some(node) {
				track.target = None;
			}
			if track.from.is_some_and(|f| f.node() == node) {
				track.from = None;
			}
		}
	}
}

impl Document {
	/// Enable automatic motion for subsequent moves and resizes, including keyed
	/// reparenting. Initial insertion establishes a baseline without animation.
	pub fn set_flip(&mut self, node: NodeId, flip: Option<Flip>) {
		if let Some(flip) = flip {
			if let Some(t) = self.layout_motion.targets.get_mut(&node) {
				t.flip = flip;
				return;
			}
			let last = box_at(self, node);
			self
				.layout_motion
				.targets
				.insert(node, Target { flip, last, run: None, defer: false });
		} else if let Some(t) = self.layout_motion.targets.remove(&node)
			&& let Some(run) = t.run
		{
			self.anim_cancel(run.effect);
		}
	}

	/// Make `indicator`, an absolutely positioned element sharing a layout
	/// ancestor with `target` (its layout parent holding it, or a layer
	/// beside it; scroll offsets between them count as drawn), cover
	/// `target`'s border box. The indicator rides its layout parent; only a
	/// change relative to that parent starts a travel. The final layout pass
	/// follows the target without an app measurement or a forced flush;
	/// each change travels on `flip` from the box drawn at that instant
	/// (retargeting mid-flight). The first placement lands without motion.
	/// When `target` leaves the document (or loses its box), the indicator
	/// keeps its last box until a new target. `None` releases the indicator
	/// to its own CSS box.
	pub fn glide_to(&mut self, indicator: NodeId, target: Option<NodeId>, flip: Flip) {
		if !self.contains(indicator) {
			return;
		}
		let Some(target) = target.filter(|&t| t != indicator && self.contains(t)) else {
			if self.layout_motion.glides.remove(&indicator).is_some() {
				self.set_flip(indicator, None);
				crate::layout::release_placement(self, indicator);
			}
			return;
		};
		let fresh = !self.layout_motion.glides.contains_key(&indicator);
		let track = self.layout_motion.glides.entry(indicator).or_insert(Track {
			target: None,
			at:     None,
			from:   None,
		});
		let moved = track.target != Some(target);
		track.target = Some(target);
		self.set_flip(indicator, Some(flip));
		if fresh && let Some(t) = self.layout_motion.targets.get_mut(&indicator) {
			// A baseline, not a travel from the indicator's own CSS box.
			t.last = None;
		}
		if moved {
			self.mark_layout(indicator);
		}
	}

	/// [`Self::glide_to`] for an indicator that sets off from another box
	/// rather than landing: on its first placement a fresh indicator travels
	/// from `from` ([`GlideFrom`]) to `target` (an active fill leaving one
	/// tab for another, or a closed tab's place). An indicator already
	/// tracking turns from its drawn box, as [`Self::glide_to`] does.
	pub fn glide_from(&mut self, indicator: NodeId, from: GlideFrom, target: NodeId, flip: Flip) {
		let fresh = !self.layout_motion.glides.contains_key(&indicator);
		self.glide_to(indicator, Some(target), flip);
		if fresh
			&& from.node() != indicator
			&& self.contains(from.node())
			&& let Some(track) = self.layout_motion.glides.get_mut(&indicator)
		{
			track.from = Some(from);
		}
	}

	/// Calls `f` as each layout travel of `node` starts ([`Self::set_flip`],
	/// [`Self::glide_to`]): the first and every retarget, in the layout pass
	/// that starts it, before that frame paints. A drawing that rides the
	/// travel (a shape around an indicator) plans itself there from where
	/// the travel really sets off and goes, with no measurement of its own.
	/// `f` may set animations and styles; it must not lay out. Replaces any
	/// earlier hook; removing `node` drops it.
	pub fn on_flip_travel(
		&mut self,
		node: NodeId,
		f: impl FnMut(&mut Document, FlipTravel) + 'static,
	) {
		if self.contains(node) {
			self.layout_motion.hooks.insert(node, Box::new(f));
		}
	}

	/// Holds `node`'s layout travel ([`Self::set_flip`], [`Self::glide_to`])
	/// until the frame that reveals it is out, as
	/// [`Self::anim_defer_start`] holds an animation: the travel under way,
	/// else the next one to start. For travel that keeps pace with motion
	/// the app holds the same way.
	pub fn defer_flip(&mut self, node: NodeId) {
		let Some(t) = self.layout_motion.targets.get_mut(&node) else {
			return;
		};
		if let Some(run) = t.run {
			self.anim_defer_start(run.effect);
		} else {
			t.defer = true;
		}
	}

	/// The travel under way of `node`'s layout motion, if any: to read its
	/// time or sync other motion with it.
	pub fn flip_travel(&self, node: NodeId) -> Option<AnimId> {
		self
			.layout_motion
			.targets
			.get(&node)?
			.run
			.map(|run| run.effect)
	}

	/// Remove once the exit finishes. Repeated dismissal never restarts its
	/// clock.
	pub fn exit_node(&mut self, node: NodeId, exit: ExitTransition) {
		self.exit_then(node, exit, move |doc| doc.remove(node));
	}

	/// Run a node-owned exit, then hide or remove its surface. Removing the
	/// owner by any other path releases the completion without invoking it.
	pub fn exit_then(
		&mut self,
		node: NodeId,
		exit: ExitTransition,
		done: impl FnOnce(&mut Document) + 'static,
	) {
		self.start_exit(node, exit, false, done);
	}

	/// A retained slot can disappear and reappear before its first layout.
	/// Keep its subtree available for cancellation even without a box yet.
	pub(crate) fn exit_retained(&mut self, node: NodeId, exit: ExitTransition) {
		self.start_exit(node, exit, true, move |doc| doc.remove(node));
	}

	fn start_exit(
		&mut self,
		node: NodeId,
		exit: ExitTransition,
		retained: bool,
		done: impl FnOnce(&mut Document) + 'static,
	) {
		if !self.contains(node) || self.is_exiting(node) {
			return;
		}
		if self
			.focused()
			.is_some_and(|f| self.inclusive_ancestors(f).any(|n| n == node))
		{
			self.blur();
		}
		if self.reduced_motion
			|| exit.0 == ExitKind::Fade(0.0)
			|| (!self.node(node).layout.has_box && !(retained && self.is_attached(node)))
		{
			done(self);
			return;
		}
		let was_inert = self.attr(node, "inert").is_some();
		if !was_inert {
			self.set_attr(node, "inert", true);
		}
		let run = match exit.0 {
			ExitKind::Class(name) => {
				let added = !self.has_class(node, name);
				if added {
					self.add_class(node, name);
				}
				// The class takes effect on the next style pass; the frame
				// after it settles the exit if nothing started.
				self.wake_for_motion(self.now);
				ExitRun::Class { name, added, styled: false }
			},
			ExitKind::Fade(ms) => {
				let opacity = self
					.node(node)
					.style
					.computed
					.number(Property::Opacity)
					.unwrap_or(1.0);
				ExitRun::Fade(self.animate(
					node,
					vec![
						Keyframe::new().set(Property::Opacity, opacity),
						Keyframe::new().set(Property::Opacity, 0.0),
					],
					Timing { duration: ms, ..Timing::default() },
				))
			},
		};
		self.layout_motion.exits.insert(node, Exit {
			run,
			was_inert,
			done: Box::new(done),
			retained,
		});
	}

	/// Whether this node is still drawn for its exit.
	pub fn is_exiting(&self, node: NodeId) -> bool {
		self.layout_motion.exits.contains_key(&node)
	}

	fn take_exit(&mut self, node: NodeId) -> Option<Exit> {
		let exit = self.layout_motion.exits.remove(&node)?;
		match exit.run {
			ExitRun::Fade(effect) => self.anim_cancel(effect),
			ExitRun::Class { name, added, .. } => {
				if added {
					self.remove_class(node, name);
				}
			},
		}
		if !exit.was_inert {
			self.remove_attr(node, "inert");
		}
		Some(exit)
	}

	/// Prunes `row`, a row inside the subtree of `exiting`, once that exit
	/// ends or is canceled: until then the subtree shows what it showed. An
	/// exit whose completion keeps its node (`exit_then` folding it) would
	/// otherwise leave the row in it for good. A retained template exit keeps
	/// its subtree whole for re-entry, so its rows stay as they are.
	pub(crate) fn prune_after_exit(&mut self, exiting: NodeId, row: NodeId) {
		if self
			.layout_motion
			.exits
			.get(&exiting)
			.is_some_and(|exit| !exit.retained)
		{
			self.layout_motion.pruned.insert(row, exiting);
		}
	}

	/// Keeps `row` when the exit it waits for ends: a slot or keyed scope
	/// renders it again ([`Document::prune_after_exit`]).
	pub(crate) fn reclaim_from_exit(&mut self, row: NodeId) {
		if !self.layout_motion.pruned.is_empty() {
			self.layout_motion.pruned.remove(&row);
		}
	}

	/// Prunes the rows that waited for `node`'s exit, which just ended.
	fn prune_after_exit_ends(&mut self, node: NodeId) {
		if self.layout_motion.pruned.is_empty() {
			return;
		}
		let rows: SmallVec<[NodeId; 8]> = self
			.layout_motion
			.pruned
			.extract_if(|_, exiting| *exiting == node)
			.map(|(row, _)| row)
			.collect();
		for row in rows {
			self.prune_now(row);
		}
	}

	fn complete_exit(&mut self, node: NodeId) {
		if let Some(exit) = self.take_exit(node) {
			(exit.done)(self);
			self.prune_after_exit_ends(node);
		}
	}

	/// Restore an exiting node without disturbing its original `inert` state.
	pub fn cancel_exit(&mut self, node: NodeId) -> bool {
		let canceled = self.take_exit(node).is_some();
		if canceled {
			self.prune_after_exit_ends(node);
		}
		canceled
	}
}

fn box_at(doc: &Document, n: NodeId) -> Option<BoxAt> {
	let l = &doc.nodes.get(n)?.layout;
	if !l.has_box || l.width <= 0.0 || l.height <= 0.0 {
		return None;
	}
	// `cover` places an indicator in its parent's coordinates. If the
	// whole control slides, comparing viewport boxes would start its
	// spring from rest again on every frame of the slide.
	let carrier = if doc.layout_motion.glides.contains_key(&n) {
		crate::layout::layout_parent(doc, n)
	} else {
		doc.inclusive_ancestors(n)
			.skip(1)
			.find(|p| doc.layout_motion.targets.contains_key(p))
	};
	let abs = doc.offset_in(n, doc.root());
	let loc = carrier.map_or(abs, |p| doc.offset_in(n, p));
	Some(BoxAt {
		root: Rect::new(abs.x, abs.y, l.width, l.height),
		local: Rect::new(loc.x, loc.y, l.width, l.height),
		carrier,
	})
}

fn sample(doc: &Document, to: Rect, run: Option<Run>) -> Rect {
	let Some(run) = run else { return to };
	let t = doc
		.anim_current_time(run.effect)
		.unwrap_or_else(|| (doc.now - run.start).max(0.0));
	if t >= run.timing.ms {
		return to;
	}
	let t = run.timing.progress(t);
	let mix = |a: f32, b: f32| (b - a).mul_add(t, a);
	if run.timing.translate {
		// The drawn size is the layout's own.
		return Rect::new(mix(run.from.x, to.x), mix(run.from.y, to.y), to.w, to.h);
	}
	Rect::new(
		mix(run.from.x, to.x),
		mix(run.from.y, to.y),
		mix(run.from.w, to.w),
		mix(run.from.h, to.h),
	)
}

fn travel(doc: &mut Document, n: NodeId, from: Rect, to: Rect, timing: Flip) -> AnimId {
	let node = doc.node(n);
	let style = &node.style.base;
	let origin = geometry::box_transform_origin(node, style);
	let scale = if timing.translate {
		[1.0, 1.0]
	} else {
		[from.w / to.w, from.h / to.h]
	};
	let zoom = style.zoom();
	let shift = [
		(from.x - to.x + origin.x * (scale[0] - 1.0)) / zoom,
		(from.y - to.y + origin.y * (scale[1] - 1.0)) / zoom,
	];
	// Keep the authored transform below this travel; individual
	// rotate/scale/translate continue to compose independently. The common
	// untransformed case stays one track.
	let matrix = if let Value::Transforms(list) = style.get(Property::Transform)
		&& !list.is_empty()
	{
		let b = geometry::transform_box(node, style);
		Some(crate::css::transform_matrix(list, &style.length_context(0.0), b.w, b.h))
	} else {
		None
	};
	let frame = |[x, y]: [f32; 2], [sx, sy]: [f32; 2]| {
		let translate = TransformOp::Translate(Length::Px(x), Length::Px(y), Length::ZERO);
		let ops = std::iter::once(translate)
			.chain((scale != [1.0, 1.0]).then_some(TransformOp::Scale(sx, sy, 1.0)))
			.chain(matrix.map(TransformOp::Matrix));
		Keyframe::new().set(Property::Transform, Value::Transforms(ops.collect()))
	};
	doc.animate(n, vec![frame(shift, scale), frame([0.0; 2], [1.0; 2])], timing.timing())
}

/// The border box of `target` in `parent`'s layout coordinates (its content
/// as laid out, unscrolled), when the two share a layout ancestor: `target`
/// below `parent`, or in another branch (a layer beside the list it
/// covers). Scroll offsets between them count as drawn; one they share
/// moves both alike.
fn cover(doc: &Document, target: NodeId, parent: NodeId) -> Option<Rect> {
	let l = &doc.nodes.get(target)?.layout;
	if !l.has_box || l.width <= 0.0 || l.height <= 0.0 {
		return None;
	}
	let (w, h) = (l.width, l.height);
	// Drawn offset of a node in each of its layout ancestors' border boxes.
	let up = |from: NodeId| {
		let mut out = SmallVec::<[(NodeId, crate::gfx::Vec2); 12]>::new();
		let mut at = from;
		let mut off = crate::gfx::Vec2::ZERO;
		out.push((at, off));
		while let Some(p) = crate::layout::layout_parent(doc, at) {
			let l = &doc.nodes[at].layout;
			off += crate::gfx::Vec2::new(l.x, l.y) - doc.nodes[p].scroll;
			at = p;
			out.push((at, off));
		}
		out
	};
	let target_up = up(target);
	let (common, parent_off) = up(parent)
		.into_iter()
		.find(|(n, _)| target_up.iter().any(|(t, _)| t == n))?;
	let target_off = target_up.iter().find(|(n, _)| *n == common)?.1;
	// Into `parent`'s border box, then its (unscrolled) layout.
	let at = target_off - parent_off + doc.nodes[parent].scroll;
	Some(Rect::new(at.x, at.y, w, h))
}

/// Where `node` shows, taken back into `parent`'s layout coordinates
/// ([`GlideFrom::Drawn`]).
fn drawn_in(doc: &Document, node: NodeId, parent: NodeId) -> Option<Rect> {
	if !doc.is_attached(node) || !doc.node(node).layout.has_box {
		return None;
	}
	let shown = doc.rect_now(node).raw();
	let into = geometry::to_viewport(doc, parent);
	if into.determinant().abs() < f32::EPSILON {
		return None;
	}
	let local = geometry::map_rect(&into.inverse(), &shown);
	let scroll = doc.nodes[parent].scroll;
	Some(Rect::new(local.x + scroll.x, local.y + scroll.y, local.w, local.h))
}

/// Places every tracking indicator over its target's final box (or its last
/// one), before FLIP compares boxes.
fn place_glides(doc: &mut Document) {
	if doc.layout_motion.glides.is_empty() {
		return;
	}
	let list: SmallVec<[(NodeId, Track); 4]> = doc
		.layout_motion
		.glides
		.iter()
		.map(|(&n, &t)| (n, t))
		.collect();
	for (indicator, track) in list {
		if !doc.is_attached(indicator) || !doc.node(indicator).layout.has_box {
			continue;
		}
		let Some(parent) = crate::layout::layout_parent(doc, indicator) else {
			continue;
		};
		let rect = track
			.target
			.filter(|&t| doc.contains(t) && doc.is_attached(t))
			.and_then(|t| cover(doc, t, parent))
			.or(track.at);
		let Some(rect) = rect else {
			continue;
		};
		let from = doc.layout_motion.glides.get_mut(&indicator).and_then(|t| {
			t.at = Some(rect);
			t.from.take()
		});
		crate::layout::place_over(doc, indicator, parent, rect);
		// A fresh indicator setting off from another box: its baseline is
		// that box, beside where it is placed now.
		if let Some(from) = from
			.filter(|f| doc.contains(f.node()) && doc.is_attached(f.node()))
			.and_then(|f| match f {
				GlideFrom::Box(n) => cover(doc, n, parent),
				GlideFrom::Drawn(n) => drawn_in(doc, n, parent),
			})
			&& doc
				.layout_motion
				.targets
				.get(&indicator)
				.is_some_and(|t| t.last.is_none())
			&& let Some(now) = box_at(doc, indicator)
		{
			let (dx, dy) = (from.x - rect.x, from.y - rect.y);
			let shift = |r: Rect| Rect::new(r.x + dx, r.y + dy, from.w, from.h);
			if let Some(t) = doc.layout_motion.targets.get_mut(&indicator) {
				t.last = Some(BoxAt {
					root:    shift(now.root),
					local:   shift(now.local),
					carrier: now.carrier,
				});
			}
		}
	}
}

/// Called only after final layout/anchor placement, not between feedback
/// rounds.
pub(crate) fn laid_out(doc: &mut Document) {
	place_glides(doc);
	if doc.layout_motion.targets.is_empty() {
		return;
	}
	let mut moved = SmallVec::<[(NodeId, Option<BoxAt>); 8]>::new();
	for (&n, t) in &doc.layout_motion.targets {
		let next = box_at(doc, n);
		if t.last.map(|b| (b.root, b.local, b.carrier)) != next.map(|b| (b.root, b.local, b.carrier))
		{
			moved.push((n, next));
		}
	}
	let mut started = false;
	let mut travels = SmallVec::<[(NodeId, FlipTravel); 2]>::new();
	for (n, next) in moved {
		let t = doc.layout_motion.targets[&n];
		let mut run = t.run;
		let mut defer = t.defer;
		let turning = t.run.is_some_and(|r| {
			doc.anim_current_time(r.effect)
				.is_some_and(|at| at < r.timing.ms)
		});
		match (t.last, next) {
			(Some(a), Some(b)) => {
				let mut shown = sample(doc, a.local, t.run);
				if a.carrier != b.carrier {
					shown.x += a.root.x - a.local.x - (b.root.x - b.local.x);
					shown.y += a.root.y - a.local.y - (b.root.y - b.local.y);
				}
				if a.local != b.local || a.carrier != b.carrier {
					if let Some(old) = run.take() {
						doc.anim_cancel(old.effect);
					}
					if shown != b.local && t.flip.ms > 0.0 && !doc.reduced_motion {
						let effect = travel(doc, n, shown, b.local, t.flip);
						let deferred = defer;
						if defer {
							doc.anim_defer_start(effect);
							defer = false;
						}
						run = Some(Run { effect, from: shown, timing: t.flip, start: doc.now });
						started = true;
						if doc.layout_motion.hooks.contains_key(&n) {
							travels.push((n, FlipTravel {
								from: shown,
								to: b.local,
								effect,
								flip: t.flip,
								retarget: turning,
								deferred,
							}));
						}
					}
				}
			},
			_ => {
				if let Some(old) = run.take() {
					doc.anim_cancel(old.effect);
				}
			},
		}
		if let Some(t) = doc.layout_motion.targets.get_mut(&n) {
			t.last = next;
			t.defer = defer;
			t.run = run;
		}
	}
	// What rides each travel plans itself from it, before this frame
	// paints; a hook the call replaced or whose node went is not put back.
	for (n, travel) in travels {
		let Some(mut hook) = doc.layout_motion.hooks.remove(&n) else {
			continue;
		};
		hook(doc, travel);
		if doc.contains(n) {
			doc.layout_motion.hooks.entry(n).or_insert(hook);
		}
	}
	// Publish the inverse before painting this layout. Only animated compositor
	// values changed: do not call flush, lay out, or advance the timeline here.
	if started && doc.styles.dirty {
		crate::style::restyle(doc);
	}
}

/// Completes the exits that ended: a fade that finished or was canceled; a
/// class whose style pass ran and left no CSS transition or finite animation
/// running in its subtree (finished, canceled by the engine, or none
/// started).
pub(crate) fn finish_exits(doc: &mut Document) {
	if doc.layout_motion.exits.is_empty() {
		return;
	}
	let mut waiting = false;
	let done: SmallVec<[NodeId; 4]> = doc
		.layout_motion
		.exits
		.iter()
		.filter_map(|(&n, e)| {
			let over = doc.reduced_motion
				|| match e.run {
					ExitRun::Fade(id) => {
						matches!(doc.anim_state(id), None | Some(AnimPlayState::Finished))
					},
					// A class no selector reads restyles nothing: once no style
					// pass is pending, nothing it could start is running.
					ExitRun::Class { styled: false, .. } if doc.styles.dirty => {
						waiting = true;
						false
					},
					ExitRun::Class { .. } => !crate::anim::css_settling(doc, n),
				};
			over.then_some(n)
		})
		.collect();
	if waiting {
		doc.wake_for_motion(doc.now);
	}
	for n in done {
		doc.complete_exit(n);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::Tag;

	fn scene() -> (Document, NodeId) {
		let mut d = Document::new();
		d.set_viewport(400.0, 300.0, 1.0);
		let n = d.create(Tag::Div);
		d.set_style(n, "position:absolute;left:0;top:0;width:40px;height:20px");
		d.append(d.body(), n);
		d.update(0.0);
		(d, n)
	}

	#[test]
	fn interrupting_flip_retargets_the_displayed_box() {
		let (mut d, n) = scene();
		d.set_flip(n, Some(Flip::spring(250.0, 0.0)));
		d.style(n).set(Property::Left, 100.0);
		d.update(0.0);
		assert!(d.rect_now(n).raw().x.abs() < 0.5, "first frame holds the old origin");
		d.update(56.0);
		let midway = d.rect_now(n).raw();
		assert!(midway.x > 0.5 && midway.x < 99.5);
		d.style(n).set(Property::Left, 200.0);
		d.style(n).set(Property::Width, 80.0);
		d.update(56.0);
		let retarget = d.rect_now(n).raw();
		assert!((retarget.x - midway.x).abs() < 0.5 && (retarget.w - midway.w).abs() < 0.5);
		d.update(500.0);
		assert_eq!(d.rect_now(n).raw(), Rect::new(200.0, 0.0, 80.0, 20.0));
	}

	#[test]
	fn a_spring_travel_rests_before_it_ends() {
		for (duration, bounce) in
			[(250.0, 0.0), (273.0, 0.0), (500.0, 0.15), (400.0, 0.7), (300.0, -0.5)]
		{
			let (mut d, n) = scene();
			let flip = Flip::spring(duration, bounce);
			d.set_flip(n, Some(flip));
			d.style(n).set(Property::Left, 1000.0);
			d.update(0.0);
			d.update(flip.ms - 1.0);
			let x = d.rect_now(n).raw().x;
			assert!((x - 1000.0).abs() < 0.3, "{duration} ms, bounce {bounce}: ends from {x}");
		}
	}

	#[test]
	fn canceled_exit_does_not_remove_a_reopened_node() {
		let (mut d, n) = scene();
		d.exit_node(n, ExitTransition::fade(80.0));
		assert!(d.attr(n, "inert").is_some());
		d.update(35.0);
		assert!(d.cancel_exit(n));
		d.update(100.0);
		assert!(d.contains(n) && d.attr(n, "inert").is_none());
		d.exit_node(n, ExitTransition::fade(50.0));
		d.update(110.0);
		d.exit_node(n, ExitTransition::fade(500.0));
		d.update(151.0);
		assert!(!d.contains(n), "a repeated exit cannot extend its deadline");
	}

	/// A track (`.seg`) with two targets and an absolutely positioned plate.
	fn track() -> (Document, NodeId, [NodeId; 2]) {
		let mut d = Document::new();
		d.set_viewport(400.0, 300.0, 1.0);
		let seg = d.create(Tag::Div);
		d.set_style(seg, "position:absolute;left:0;top:0;display:flex;width:300px;height:30px");
		let plate = d.create(Tag::Div);
		d.set_style(plate, "position:absolute;left:0;top:0;width:10px;height:10px");
		d.append(seg, plate);
		let a = d.create(Tag::Div);
		d.set_style(a, "width:60px");
		let b = d.create(Tag::Div);
		d.set_style(b, "width:120px");
		d.append(seg, a);
		d.append(seg, b);
		d.append(d.body(), seg);
		d.update(0.0);
		(d, plate, [a, b])
	}

	#[test]
	fn glide_follows_a_moving_target_and_retargets_from_the_drawn_box() {
		let (mut d, plate, [a, b]) = track();
		let flip = Flip::spring(300.0, 0.0);
		d.glide_to(plate, Some(a), flip);
		d.update(0.0);
		assert_eq!(d.rect_now(plate).raw(), Rect::new(0.0, 0.0, 60.0, 30.0), "first placement lands");
		d.glide_to(plate, Some(b), flip);
		d.update(16.0);
		assert!(d.rect_now(plate).raw().x < 1.0, "travel starts from the drawn box");
		d.update(90.0);
		let midway = d.rect_now(plate).raw();
		assert!(midway.x > 1.0 && midway.x < 59.0, "{midway:?}");
		// The target itself moves mid-flight: the plate turns toward its
		// new box from where it is drawn, with no app measurement.
		d.set_style(a, "width:100px");
		d.update(90.0);
		let turned = d.rect_now(plate).raw();
		assert!((turned.x - midway.x).abs() < 0.5, "{turned:?} vs {midway:?}");
		d.update(1000.0);
		assert_eq!(d.rect_now(plate).raw(), Rect::new(100.0, 0.0, 120.0, 30.0));
	}

	#[test]
	fn a_glide_keeps_its_pace_inside_a_sliding_control() {
		let (mut d, plate, [a, b]) = track();
		let strip = d.parent(a).expect("the track");
		let flip = Flip::spring(270.0, 0.0).translate_only();
		d.glide_from(plate, GlideFrom::Drawn(a), b, flip);
		d.update(0.0);

		// The whole strip moves faster than the indicator, in the opposite
		// direction. Its displacement must not enter the indicator's spring.
		for frame in 1..=36 {
			let ms = f64::from(frame) * 1000.0 / 120.0;
			d.style(strip).set(Property::Left, -3.0 * f64::from(frame));
			d.update(ms);
			let left = d.rect_now(a).raw().x;
			let right = d.rect_now(b).raw().x;
			let shown = d.rect_now(plate).raw().x;
			let expected = left + (right - left) * flip.progress(ms);
			assert!((shown - expected).abs() < 0.5, "at {ms} ms: {shown} vs {expected}");
		}
	}

	#[test]
	fn a_translate_only_glide_lands_its_size_and_retargets_by_position() {
		let (mut d, plate, [a, b]) = track();
		let flip = Flip::eased(200.0, TimingFunction::Linear).translate_only();
		d.glide_to(plate, Some(a), flip);
		d.update(0.0);
		d.glide_to(plate, Some(b), flip);
		d.update(16.0);
		let start = d.rect_now(plate).raw();
		assert!(start.x < 1.0, "travel starts from the drawn box: {start:?}");
		assert_eq!((start.w, start.h), (120.0, 30.0), "the new size lands at once, unscaled");
		d.update(116.0);
		let midway = d.rect_now(plate).raw();
		assert!(midway.x > 15.0 && midway.x < 45.0 && midway.w == 120.0, "{midway:?}");
		d.glide_to(plate, Some(a), flip);
		d.update(116.0);
		let turned = d.rect_now(plate).raw();
		assert!(
			(turned.x - midway.x).abs() < 0.5 && turned.w == 60.0,
			"a retarget turns from the drawn position at the new size: {turned:?} vs {midway:?}"
		);
		d.update(1000.0);
		assert_eq!(d.rect_now(plate).raw(), Rect::new(0.0, 0.0, 60.0, 30.0));
	}

	#[test]
	fn a_glide_in_a_layer_beside_the_list_covers_its_target_and_reports_each_travel() {
		// A layer (`.view`) beside the targets, offset in the track as a
		// strip's view sits at its scroll origin: the plate in it covers a
		// target in another branch, sets off from where another one shows
		// (sliding there by a transform), and its hook sees each travel.
		let (mut d, _, [a, b]) = track();
		let seg = d.parent(a).expect("the track");
		let view = d.create(Tag::Div);
		d.set_style(view, "position:absolute;left:20px;top:0;width:280px;height:30px");
		d.append(seg, view);
		let plate = d.create(Tag::Div);
		d.set_style(plate, "position:absolute;left:0;top:0;width:10px;height:10px");
		d.append(view, plate);
		d.set_style(a, "width:60px;transform:translateX(30px)");
		d.update(0.0);
		let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
		let log = seen.clone();
		d.on_flip_travel(plate, move |_, travel| log.borrow_mut().push(travel));
		let flip = Flip::eased(200.0, TimingFunction::Linear).translate_only();
		d.glide_from(plate, GlideFrom::Drawn(a), b, flip);
		d.update(16.0);
		let start = d.rect_now(plate).raw();
		assert!((start.x - 30.0).abs() < 0.5, "it sets off where a shows, not its box: {start:?}");
		{
			let seen = seen.borrow();
			assert_eq!(seen.len(), 1);
			let first = seen[0];
			assert!(!first.retarget);
			assert!((first.to.x - first.from.x - 30.0).abs() < 0.5, "{first:?}");
			assert_eq!((first.to.w, first.to.h), (120.0, 30.0));
		}
		d.update(116.0);
		d.set_style(b, "width:150px;margin-left:10px");
		d.update(132.0);
		{
			let seen = seen.borrow();
			assert_eq!(seen.len(), 2, "the target moving mid-flight turns the travel");
			assert!(seen[1].retarget && seen[1].to.w == 150.0, "{:?}", seen[1]);
		}
		d.update(1000.0);
		assert_eq!(d.rect_now(plate).raw(), Rect::new(70.0, 0.0, 150.0, 30.0));
	}

	#[test]
	fn a_fresh_glide_from_another_box_travels_instead_of_landing() {
		let (mut d, plate, [a, b]) = track();
		let flip = Flip::eased(200.0, TimingFunction::Linear).translate_only();
		d.glide_from(plate, GlideFrom::Box(a), b, flip);
		d.update(0.0);
		let start = d.rect_now(plate).raw();
		assert!(start.x < 1.0 && start.w == 120.0, "it sets off from a's box: {start:?}");
		assert!(d.flip_travel(plate).is_some());
		d.update(100.0);
		let midway = d.rect_now(plate).raw();
		assert!(midway.x > 15.0 && midway.x < 45.0, "{midway:?}");
		d.update(400.0);
		assert_eq!(d.rect_now(plate).raw(), Rect::new(60.0, 0.0, 120.0, 30.0));
	}

	#[test]
	fn a_removed_target_leaves_the_glide_on_its_last_box() {
		let (mut d, plate, [a, b]) = track();
		let flip = Flip::spring(300.0, 0.0);
		d.glide_to(plate, Some(a), flip);
		d.update(0.0);
		d.glide_to(plate, Some(b), flip);
		d.update(16.0);
		d.update(80.0);
		d.remove(b);
		d.update(80.0);
		let drawn = d.rect_now(plate).raw();
		assert!(drawn.x > 1.0 && drawn.x < 59.0, "removal does not jump: {drawn:?}");
		d.update(1000.0);
		assert_eq!(
			d.rect_now(plate).raw(),
			Rect::new(60.0, 0.0, 120.0, 30.0),
			"lands on the last box"
		);
		d.glide_to(plate, Some(a), flip);
		d.update(1000.0);
		d.update(1600.0);
		assert_eq!(d.rect_now(plate).raw(), Rect::new(0.0, 0.0, 60.0, 30.0), "a new target takes it");
		d.glide_to(plate, None, flip);
		d.update(1700.0);
		assert_eq!(
			d.rect_now(plate).raw(),
			Rect::new(0.0, 0.0, 10.0, 10.0),
			"released to its CSS box"
		);
	}

	#[test]
	fn zero_duration_class_exit_ends_after_its_style_pass() {
		let (mut d, n) = scene();
		d.exit_node(n, ExitTransition::class("closing"));
		assert!(d.contains(n) && d.has_class(n, "closing"));
		d.update(16.0);
		d.update(32.0);
		assert!(!d.contains(n), "nothing to run: no app-supplied duration keeps it");
	}

	#[test]
	fn class_exit_waits_for_its_transition_and_ends_when_canceled() {
		let (mut d, n) = scene();
		d.add_sheet("exit", "div{transition:opacity 200ms linear} .closing{opacity:0}");
		d.update(0.0);
		d.exit_node(n, ExitTransition::class("closing"));
		d.update(16.0);
		d.update(150.0);
		assert!(d.contains(n), "the transition still runs");
		d.update(230.0);
		d.update(246.0);
		assert!(!d.contains(n), "its end retires the node");

		let (mut d, n) = scene();
		d.add_sheet("exit", "div{transition:opacity 200ms linear} .closing{opacity:0}");
		d.update(0.0);
		d.exit_node(n, ExitTransition::class("closing"));
		d.update(16.0);
		d.update(60.0);
		d.set_style(n, "display:none");
		d.update(76.0);
		d.update(92.0);
		assert!(!d.contains(n), "a canceled transition ends the exit");
	}

	#[test]
	fn reduced_motion_lands_travel_and_finishes_exits() {
		let (mut d, n) = scene();
		d.set_flip(n, Some(Flip::spring(250.0, 0.2)));
		d.style(n).set(Property::Left, 90.0);
		d.update(0.0);
		d.set_reduced_motion(true);
		d.update(30.0);
		assert_eq!(d.rect_now(n).raw().x, 90.0);
		d.exit_node(n, ExitTransition::fade(400.0));
		assert!(!d.contains(n));
		let m = d.create(Tag::Div);
		d.append(d.body(), m);
		d.set_reduced_motion(false);
		d.update(40.0);
		d.exit_node(m, ExitTransition::class("closing"));
		assert!(d.contains(m));
		d.set_reduced_motion(true);
		assert!(!d.contains(m), "reduced motion retires a class exit");
	}
}

pub(crate) fn stop_travel(doc: &mut Document) {
	let ids: SmallVec<[AnimId; 8]> = doc
		.layout_motion
		.targets
		.values_mut()
		.filter_map(|t| t.run.take().map(|r| r.effect))
		.collect();
	for id in ids {
		doc.anim_cancel(id);
	}
	finish_exits(doc);
}

/// The style stage recomputed `node`: an exit class set on it took effect, so
/// the next animation tick may judge whether anything still runs.
pub(crate) fn restyled(doc: &mut Document, node: NodeId) {
	if let Some(Exit { run: ExitRun::Class { styled, .. }, .. }) =
		doc.layout_motion.exits.get_mut(&node)
	{
		*styled = true;
	}
}
