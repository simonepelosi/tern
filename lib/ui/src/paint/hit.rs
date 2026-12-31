//! Hit testing, node rects (`Document::rect_now`) and viewport → local mapping
//! over the same paint order and property trees the painter uses.
//!
//! A hit test looks at the boxes of the paint order topmost first, but not
//! at every one: a box whose clips or whose [`Extent`] (the bounds of the box,
//! its inline content and the boxes of its run, which the paint order keeps
//! while they hold) miss the point is passed over with its whole run.

use std::cell::RefCell;

use smallvec::SmallVec;
use stencil_hash::{HashMap, HashSet};
use stencil_math::Vec2;

use super::{
	convert, geometry,
	look::Look,
	order::{Extent, Item, NO_CLIP, Plan, Span},
	plan,
};
use crate::{
	Atom, Document, NodeId,
	css::{Keyword, Property},
	gfx, layout,
};

/// Maps viewport point `(x, y)` into space `space` of `plan`.
#[inline]
fn in_space(plan: &Plan, space: u32, x: f32, y: f32) -> Option<Vec2> {
	if space == 0 {
		return Some(Vec2::new(x, y));
	}
	geometry::unproject(&plan.spaces[space as usize].to_viewport, x, y)
}

/// Reusable scratch buffers for [`Probe`], avoiding per-hit-test heap
/// allocations for clip verdicts, space cache and traversal stack.
struct HitScratch {
	/// Clip verdicts for the current probe (`None` = not yet evaluated).
	/// Generation stamp incremented on each probe so `clips`/`spaces` need not
	/// be zero-filled per hit test.
	epoch:   u32,
	/// Clip verdicts already settled by this probe: `(epoch, verdict)`.
	clips:   Vec<(u32, bool)>,
	/// The point in each space met so far: `(epoch, Option<Vec2>)`.
	spaces:  Vec<(u32, Option<Vec2>)>,
	/// Traversal stack of [`Probe::run`].
	pending: Vec<Visit>,
}

impl HitScratch {
	const fn new() -> Self {
		Self { epoch: 0, clips: Vec::new(), spaces: Vec::new(), pending: Vec::new() }
	}
}

thread_local! {
	static SCRATCH: RefCell<HitScratch> = const { RefCell::new(HitScratch::new()) };
}

/// Runs `f` with a borrowed reusable [`HitScratch`], falling back to a fresh
/// buffer if re-entered (e.g. a nested hit test from a custom callback).
fn with_scratch<R>(f: impl FnOnce(&mut HitScratch) -> R) -> R {
	SCRATCH.with(|cell| {
		if let Ok(mut scratch) = cell.try_borrow_mut() {
			f(&mut scratch)
		} else {
			let mut scratch = HitScratch::new();
			f(&mut scratch)
		}
	})
}

/// The element a hit on span node `span` of an IFC resolves to (text →
/// parent), skipping `pointer-events: none` inline ancestors up to `holder`.
fn span_target(doc: &Document, span: NodeId, holder: NodeId) -> Option<NodeId> {
	let mut at = if doc.node(span).is_text() {
		doc.parent(span)
	} else {
		Some(span)
	};
	while let Some(el) = at {
		let style = &doc.node(el).style.computed;
		if !convert::no_pointer(style) && !convert::hidden(style) {
			return Some(el);
		}
		if el == holder {
			return None;
		}
		at = doc.parent(el);
	}
	None
}

/// Whether a hit can stop at element `node` itself: visible, not
/// `pointer-events: none` and not `inert`.
pub(crate) fn takes_pointer(doc: &Document, node: NodeId) -> bool {
	let style = &doc.node(node).style.computed;
	!convert::no_pointer(style) && !convert::hidden(style) && !inert(doc, node, Atom::new("inert"))
}

/// Whether `node` is `inert` or inside an `inert` element: hits pass
/// through it as through `pointer-events: none` (HTML `inert`), without
/// the inherited property restyling the subtree when it is set.
fn inert(doc: &Document, node: NodeId, name: Atom) -> bool {
	doc.inclusive_ancestors(node)
		.any(|el| doc.node(el).attr(name).is_some())
}

/// What one viewport point hits ([`hits`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hits {
	/// The topmost element taking the pointer ([`Document::hit_test`]).
	pub pointer: Option<NodeId>,
	/// The topmost element taking the wheel: `pointer`, or one painted above
	/// it whose `pointer-events: -stencil-wheel` passes the rest of the
	/// pointer's input through (a passive card's content still scrolls).
	pub wheel:   Option<NodeId>,
}

impl Hits {
	/// The pointer hitting `node`, under `wheel` when a box only the wheel
	/// stops at was painted above it.
	fn at(node: NodeId, wheel: Option<NodeId>) -> Self {
		Self { pointer: Some(node), wheel: wheel.or(Some(node)) }
	}

	/// A point where the pointer and the wheel both hit `hit` (injected hit
	/// tests).
	#[cfg(test)]
	pub(crate) const fn both(hit: Option<NodeId>) -> Self {
		Self { pointer: hit, wheel: hit }
	}
}

/// Topmost element at viewport `(x, y)` ([`Document::hit_test`]).
pub fn hit_test(doc: &Document, x: f32, y: f32) -> Option<NodeId> {
	hits(doc, x, y).pointer
}

/// What viewport point `(x, y)` hits, for the pointer and for the wheel.
pub fn hits(doc: &Document, x: f32, y: f32) -> Hits {
	let _span = tracing::trace_span!("hit_test").entered();
	hit_in(doc, &plan(doc), x, y)
}

/// The pointer target under a passive edge strip. Modal restrictions are the
/// same as for the original hit; skip the strip and its generated boxes.
pub(crate) fn hit_below(doc: &Document, x: f32, y: f32, strip: NodeId) -> Option<NodeId> {
	hit_past(doc, x, y, |probe| probe.skip = Some(strip))
}

/// [`hit_test`] passing over what opacity 0 keeps from being painted and
/// gesture edges painting nothing, which take the pointer but cover nothing:
/// what is seen at the point.
pub(crate) fn hit_painted(doc: &Document, x: f32, y: f32) -> Option<NodeId> {
	hit_past(doc, x, y, |probe| probe.painted = true)
}

/// The pointer target of a probe passing over what `set` has it pass over,
/// under the same modal restrictions as any hit.
fn hit_past(doc: &Document, x: f32, y: f32, set: impl FnOnce(&mut Probe<'_>)) -> Option<NodeId> {
	let plan = plan(doc);
	let target = with_scratch(|scratch| {
		let mut probe = Probe::new(doc, &plan, x, y, scratch);
		set(&mut probe);
		probe.run().pointer
	});
	target
		.filter(|&n| doc.layer_allows(n))
		.or_else(|| doc.modal_root())
}

/// [`hits`] over paint order `plan`.
pub(super) fn hit_in(doc: &Document, plan: &Plan, x: f32, y: f32) -> Hits {
	let hits = with_scratch(|scratch| Probe::new(doc, plan, x, y, scratch).run());
	#[cfg(test)]
	assert_eq!(hits, scan(doc, plan, x, y), "passing over runs changed the hit at ({x}, {y})");
	if let Some(root) = doc.modal_root() {
		let trap = |node: Option<NodeId>| node.filter(|&n| doc.layer_allows(n)).or(Some(root));
		return Hits { pointer: trap(hits.pointer), wheel: trap(hits.wheel) };
	}
	hits
}

/// [`hit_in`] looking at every box, passing none over: what it must find.
#[cfg(test)]
fn scan(doc: &Document, plan: &Plan, x: f32, y: f32) -> Hits {
	let mut scratch = HitScratch::new();
	let mut probe = Probe::new(doc, plan, x, y, &mut scratch);
	// The paint order carries basic clips on each box, but an SVG reference
	// clips the output of its whole layer. Walk the push/pop nesting without
	// using spans or run extents to find the boxes inside accepted layers.
	let mut boxes = Vec::new();
	let mut depth = 0;
	let mut rejected = None;
	// Held boxes and their runs lie outside their clips, where they were
	// placed last.
	let mut held_to = 0;
	for (at, item) in plan.items.iter().enumerate() {
		match *item {
			Item::Box { geo, run, .. } if at < held_to || plan.is_held(geo) => {
				held_to = held_to.max(at + 1 + run as usize);
			},
			Item::Push { node, .. } => {
				depth += 1;
				if rejected.is_none() && !probe.fragment_clip_passes(node, at + 1) {
					rejected = Some(depth);
				}
			},
			Item::Pop => {
				if rejected == Some(depth) {
					rejected = None;
				}
				depth -= 1;
			},
			Item::Box { node, geo, .. } if rejected.is_none() => boxes.push((node, geo)),
			_ => {},
		}
	}
	for (node, geo) in boxes.into_iter().rev() {
		if let Some(hits) = probe.test(node, geo) {
			return hits;
		}
	}
	Hits { pointer: None, wheel: probe.wheel }
}

/// How far (CSS px) a box edge may lie from where an [`Extent`] has it:
/// pixel snapping moves an edge by less than one.
const SLACK: f32 = 2.0;

/// How far a box edge may drift from where an [`Extent`] has it, as a share
/// of the origins it was summed from: a box that moved with its run since
/// has them summed anew.
const DRIFT: f32 = 4.0 * f32::EPSILON;

/// Lines of an inline formatting context past which its caret stops are not
/// measured: it counts as unbounded.
const LINES_MAX: usize = 256;

/// Bounds holding every point.
const UNBOUNDED: Span = Span {
	lo: Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY),
	hi: Vec2::new(f32::INFINITY, f32::INFINITY),
};

/// The smallest bounds holding `a` and `b`.
fn unite(a: Span, b: Span) -> Span {
	Span { lo: a.lo.min(b.lo), hi: a.hi.max(b.hi) }
}

/// What the caret stops of `inline` cover, from its holder's border-box
/// origin with the holder scrolled by `scroll`: where
/// [`super::text::hit_span`] may find a span.
fn stops(inline: &layout::InlineLayout, scroll: Vec2) -> Span {
	let para = &inline.paragraph;
	if para.lines.len() > LINES_MAX {
		return UNBOUNDED;
	}
	let [lo, hi] = inline.stop_bounds();
	let rect = Span { lo, hi };
	let d = inline.origin - scroll;
	Span { lo: rect.lo + d, hi: rect.hi + d }
}

/// What a hit test may meet of box item `at` of `plan` and its run
/// ([`Extent`]): the plan's while it holds, else worked out from the box
/// (its border box, its inline content, anywhere for the shapes of an `svg`
/// that does not clip them) and the extents of the boxes of its run, and
/// handed to the plan. A box of the run placed from another box than this
/// one need not move with it: nothing bounds the run then.
fn extent(doc: &Document, plan: &Plan, at: usize) -> Extent {
	let Item::Box { node, geo, run, .. } = plan.items[at] else {
		unreachable!("extents are those of box items")
	};
	if let Some(kept) = plan.extent(node) {
		return kept;
	}
	let n = doc.node(node);
	let l = &n.layout;
	let shapes =
		n.tag() == Some(crate::Tag::Svg) && convert::overflow_clip(&n.style.computed) == [false; 2];
	let mut rect = if shapes || !(l.width.is_finite() && l.height.is_finite()) {
		UNBOUNDED
	} else {
		Span { lo: Vec2::ZERO, hi: Vec2::new(l.width, l.height) }
	};
	let scroll = n.painted_scroll(doc.scale);
	for inline in l.inline.as_deref().into_iter().chain(&l.anonymous) {
		rect = unite(rect, stops(inline, scroll));
	}
	let origin = plan.geos[geo as usize].origin;
	let mut measure = |mut child: usize, end: usize| {
		while child < end {
			let Item::Box { geo: inner, run, .. } = plan.items[child] else {
				child += 1;
				continue;
			};
			if plan.is_held(inner) {
				// No point hits it: placing it again drops this extent.
				child += 1 + run as usize;
				continue;
			}
			let below = extent(doc, plan, child);
			let from = plan.geos[inner as usize].origin;
			let d = from - origin;
			let follows = below.base.is_none_or(|base| base == geo);
			rect = if follows && d.x.is_finite() && d.y.is_finite() {
				let far = from.abs().max(origin.abs()).max_element();
				let pad = DRIFT * far;
				let moved = Span {
					lo: below.rect.lo + d - Vec2::splat(pad),
					hi: below.rect.hi + d + Vec2::splat(pad),
				};
				unite(rect, moved)
			} else {
				UNBOUNDED
			};
			child += 1 + run as usize;
		}
	};
	match plan.shown_run(doc, at) {
		Some(shown) => {
			for [from, len] in shown {
				measure(from as usize, (from + len) as usize);
			}
		},
		None => measure(at + 1, at + 1 + run as usize),
	}
	let found = Extent { rect, base: plan.base(doc, node) };
	plan.set_extent(node, found);
	found
}

/// An item or layer a hit test has yet to look at, by its index in the order.
#[derive(Clone, Copy, Debug)]
enum Visit {
	/// A layered stacking context (`Item::Push` at `from`, closed by `Item::Pop`
	/// at `to - 1`): its outer clip and space guard every item inside it.
	Layer(usize, usize),
	/// The box and its run, unless the point misses all of them.
	Run(usize),
	/// The box itself, its run done.
	Own(usize),
}

/// Lists the top-level layers (`Item::Push`..`Item::Pop`) and box runs of
/// `plan.items[from..to]`, in paint order: taken from the end of `out`, the
/// topmost comes first. Stepping over each layered stacking context in O(1)
/// via [`Plan::span`] keeps unentered layers (such as sibling panes or clipped
/// sheets) out of `out` completely.
fn collect_visits(plan: &Plan, from: usize, to: usize, out: &mut Vec<Visit>) {
	let items = &plan.items;
	let mut at = from;
	while at < to {
		match items[at] {
			Item::Push { node, .. } => {
				if let Some(len) = plan.span(node)
					&& len >= 2
				{
					let end = at + len as usize;
					if end <= to && matches!(items[end - 1], Item::Pop) {
						out.push(Visit::Layer(at, end));
						at = end;
						continue;
					}
				}
				at += 1;
			},
			Item::Box { geo, run, .. } => {
				// A held box and its run show nowhere ([`Plan::is_held`]).
				if !plan.is_held(geo) {
					out.push(Visit::Run(at));
				}
				at += 1 + run as usize;
			},
			Item::Pop | Item::Over { .. } => {
				at += 1;
			},
		}
	}
}

/// One hit test over a paint order: its point, and what it met so far.
struct Probe<'a> {
	doc:     &'a Document,
	plan:    &'a Plan,
	/// The point, in viewport px.
	x:       f32,
	y:       f32,
	/// The name of the `inert` attribute.
	inert:   Atom,
	/// Passive strip ignored when resolving the tap underneath.
	skip:    Option<NodeId>,
	/// Passes over what opacity 0 keeps from being painted, and gesture edges
	/// painting nothing.
	painted: bool,
	/// The topmost box only the wheel stops at, above the pointer's.
	wheel:   Option<NodeId>,
	/// Reusable scratch buffers (clip verdicts, space cache, stack).
	scratch: &'a mut HitScratch,
}

impl<'a> Probe<'a> {
	/// A hit test of viewport point `(x, y)` over `plan`.
	fn new(doc: &'a Document, plan: &'a Plan, x: f32, y: f32, scratch: &'a mut HitScratch) -> Self {
		scratch.epoch = scratch.epoch.wrapping_add(1);
		if scratch.epoch == 0 {
			scratch.clips.fill((0, false));
			scratch.spaces.fill((0, None));
			scratch.epoch = 1;
		}
		if scratch.clips.len() < plan.clips.len() {
			scratch.clips.resize(plan.clips.len(), (0, false));
		}
		if scratch.spaces.len() < plan.spaces.len() {
			scratch.spaces.resize(plan.spaces.len(), (0, None));
		}
		scratch.pending.clear();
		Self {
			doc,
			plan,
			x,
			y,
			inert: Atom::new("inert"),
			skip: None,
			painted: false,
			wheel: None,
			scratch,
		}
	}

	/// The point in `space`; `None` when the space is degenerate.
	#[inline]
	fn local(&mut self, space: u32) -> Option<Vec2> {
		if space == 0 {
			return Some(Vec2::new(self.x, self.y));
		}
		let epoch = self.scratch.epoch;
		let slot = &mut self.scratch.spaces[space as usize];
		if slot.0 == epoch {
			return slot.1;
		}
		let p = in_space(self.plan, space, self.x, self.y);
		*slot = (epoch, p);
		p
	}

	/// Whether the probe passes over `node`, and over all of the layer it is
	/// the root of, for its opacity ([`Self::painted`]).
	fn unseen(&self, node: NodeId) -> bool {
		self.painted && convert::opacity(&self.doc.node(node).style.computed) == 0.0
	}

	/// Whether the probe passes over box `node` alone, a `data-gesture-edge`
	/// area (or a generated box enlarging one) painting nothing of its own
	/// ([`Self::painted`]).
	fn blank_edge(&self, node: NodeId) -> bool {
		if !self.painted {
			return false;
		}
		let n = self.doc.node(node);
		let edge = if n.pseudo.is_some() {
			self.doc.parent(node)
		} else {
			Some(node)
		};
		edge.is_some_and(|edge| self.doc.attr(edge, "data-gesture-edge").is_some())
			&& !super::native_view::paints(n)
	}

	/// Whether the viewport point passes every clip of the chain starting at
	/// `clip`, memoizing every chain link visited in `self.scratch.clips`.
	#[inline]
	fn clipped_in(&mut self, clip: u32) -> bool {
		if clip == NO_CLIP {
			return true;
		}
		let entry = self.scratch.clips[clip as usize];
		if entry.0 == self.scratch.epoch {
			return entry.1;
		}
		self.clipped_in_slow(clip)
	}

	fn clipped_in_slow(&mut self, clip: u32) -> bool {
		let plan = self.plan;
		let epoch = self.scratch.epoch;
		let mut path: SmallVec<[u32; 16]> = SmallVec::new();
		let mut at = clip;
		let verdict = loop {
			if at == NO_CLIP {
				break true;
			}
			let entry = self.scratch.clips[at as usize];
			if entry.0 == epoch {
				break entry.1;
			}
			path.push(at);
			let c = &plan.clips[at as usize];
			match self.local(c.space) {
				Some(p) if c.shape.contains(p) => {},
				_ => break false,
			}
			at = c.parent;
		};
		for at in path {
			self.scratch.clips[at as usize] = (epoch, verdict);
		}
		verdict
	}

	/// Tests a native layer's URL clip in its border-box coordinates. SVG
	/// roots evaluate their own clip with the SVG content's object bounds.
	fn fragment_clip_passes(&mut self, node: NodeId, first: usize) -> bool {
		let n = self.doc.node(node);
		if !n.layout.has_box || n.tag() == Some(crate::Tag::Svg) {
			return true;
		}
		let crate::css::Value::Url(url) = n.style.computed.get(Property::ClipPath) else {
			return true;
		};
		let Some(id) = stencil_svg::units::parse_href_id(url) else {
			return true;
		};
		let Some(&Item::Box { node: owner, geo, .. }) = self.plan.items.get(first) else {
			return true;
		};
		if owner != node {
			return true;
		}
		let geo = self.plan.geos[geo as usize];
		let Some(point) = self.local(geo.space) else {
			return false;
		};
		let border = geo.border.local().raw();
		super::svg::fragment_clip_hit(self.doc, node, id, border, point) != Some(false)
	}

	/// Looks at the boxes topmost first, passing over every clipped layer and
	/// every run the point cannot hit a box of ([`Probe::reaches`]).
	fn run(mut self) -> Hits {
		let plan = self.plan;
		collect_visits(plan, 0, plan.items.len(), &mut self.scratch.pending);
		while let Some(visit) = self.scratch.pending.pop() {
			match visit {
				Visit::Layer(at, end) => {
					let Item::Push { node: push_node, geo, space } = plan.items[at] else {
						continue;
					};
					if self.unseen(push_node) {
						continue;
					}
					let g = plan.geos[geo as usize];
					if !self.clipped_in(g.clip) {
						continue;
					}
					if let Some(s) = space
						&& self.local(s).is_none()
					{
						continue;
					}
					// Every item inside `Push..Pop` is clipped by the root
					// box's own `clip-path` (`bg.clip`) and, when the root
					// clips overflow on both axes, every descendant is clipped
					// inside the root's padding box (which lies inside its
					// border box). A point outside the root's border box then
					// misses the entire layer unless the root itself can hit
					// outside its border box (SVG shapes or inline content).
					let inner_start = at + 1;
					let inner_end = end - 1;
					if !self.fragment_clip_passes(push_node, inner_start) {
						continue;
					}
					if inner_start < inner_end
						&& let Item::Box { node, geo: box_geo, run: 0, .. } = plan.items[inner_start]
						&& node == push_node
					{
						let bg = plan.geos[box_geo as usize];
						if !self.clipped_in(bg.clip) {
							continue;
						}
						let n = self.doc.node(node);
						if n.layout.has_box
							&& Look::of_node(n).clips_both()
							&& n.tag() != Some(crate::Tag::Svg)
							&& n.layout.inline.is_none()
							&& n.layout.anonymous.is_empty()
						{
							let Some(p) = self.local(bg.space) else {
								continue;
							};
							let border = bg.border.local().raw();
							if p.x < border.x
								|| p.y < border.y
								|| p.x >= border.right()
								|| p.y >= border.bottom()
							{
								continue;
							}
						}
					}
					collect_visits(plan, inner_start, inner_end, &mut self.scratch.pending);
				},
				Visit::Run(at) => {
					let Item::Box { node, geo, run, .. } = plan.items[at] else {
						continue;
					};
					if !self.reaches(at, geo) {
						continue;
					}
					if run > 0 {
						// The run paints over its box: it is looked at first.
						self.scratch.pending.push(Visit::Own(at));
						match plan.shown_run(self.doc, at) {
							Some(shown) => {
								for [from, len] in shown {
									let (from, len) = (from as usize, len as usize);
									collect_visits(plan, from, from + len, &mut self.scratch.pending);
								}
							},
							None => collect_visits(
								plan,
								at + 1,
								at + 1 + run as usize,
								&mut self.scratch.pending,
							),
						}
						continue;
					}
					if let Some(hits) = self.test(node, geo) {
						return hits;
					}
				},
				Visit::Own(at) => {
					let Item::Box { node, geo, .. } = plan.items[at] else {
						continue;
					};
					if let Some(hits) = self.test(node, geo) {
						return hits;
					}
				},
			}
		}
		Hits { pointer: None, wheel: self.wheel }
	}

	/// Whether the point may hit box item `at` (at geometry `geo`) or a box
	/// of its run: they share its space and its clips (a box paints inside
	/// the clips of the boxes above it), and its [`Extent`] bounds them.
	fn reaches(&mut self, at: usize, geo: u32) -> bool {
		let (doc, plan) = (self.doc, self.plan);
		// Held outside its clip ([`Plan::is_held`]).
		if plan.is_held(geo) {
			return false;
		}
		let g = plan.geos[geo as usize];
		let Some(p) = self.local(g.space) else {
			return false;
		};
		if !self.clipped_in(g.clip) {
			return false;
		}
		let span = extent(doc, plan, at).rect;
		let (x, y) = (g.origin.x, g.origin.y);
		let slack = SLACK + DRIFT * x.abs().max(y.abs());
		!(p.x < x + span.lo.x - slack
			|| p.x > x + span.hi.x + slack
			|| p.y < y + span.lo.y - slack
			|| p.y > y + span.hi.y + slack)
	}

	/// Looks at box `node` at geometry `geo`: what the point hits when the
	/// pointer stops at it or at a span of its inline content. A box only
	/// the wheel stops at is noted.
	fn test(&mut self, node: NodeId, geo: u32) -> Option<Hits> {
		let (doc, plan) = (self.doc, self.plan);
		if let Some(skip) = self.skip
			&& (skip == node || (doc.node(node).pseudo.is_some() && doc.parent(node) == Some(skip)))
		{
			return None;
		}
		// A box folding its opacity into its color has no layer to pass over.
		if self.unseen(node) || self.blank_edge(node) {
			return None;
		}
		let geo = plan.geos[geo as usize];
		let p = self.local(geo.space)?;
		if !self.clipped_in(geo.clip) {
			return None;
		}
		let n = doc.node(node);
		let svg = n.tag() == Some(crate::Tag::Svg) && !convert::hidden(&n.style.computed);
		// Only `svg` shapes and inline content hit outside the border box:
		// any other box missing the point is passed over before its radii
		// are resolved.
		if !svg && n.layout.inline.is_none() {
			let border = geo.border.local().raw();
			if p.x < border.x || p.y < border.y || p.x >= border.right() || p.y >= border.bottom() {
				return None;
			}
		}
		let g = geo.border.geometry(doc, node);
		if svg {
			let axes = convert::overflow_clip(&n.style.computed);
			let inside = !(axes[0] || axes[1]) || {
				let c = g.content_box();
				p.x >= c.x && p.y >= c.y && p.x < c.right() && p.y < c.bottom()
			};
			if inside
				&& let Some(shape) = super::svg::hit(doc, node, &g, p)
				&& !inert(doc, shape, self.inert)
			{
				return Some(Hits::at(shape, self.wheel));
			}
		}
		if !geometry::contains_rounded(&g.border, &g.radii, p.x, p.y) && n.layout.inline.is_none() {
			return None;
		}
		let scroll = n.painted_scroll(doc.scale);
		let (bx, by) = (geo.origin[0] - scroll[0], geo.origin[1] - scroll[1]);
		let hit_span = if n.layout.inline.is_some() || !n.layout.anonymous.is_empty() {
			super::text::hit_span(doc, node, bx, by, p)
		} else {
			None
		};
		if let Some(span) = hit_span
			&& let Some(t) = span_target(doc, span, node)
			&& t != node
			&& !inert(doc, t, self.inert)
		{
			return Some(Hits::at(t, self.wheel));
		}
		if !geometry::contains_rounded(&g.border, &g.radii, p.x, p.y) {
			return None;
		}
		let style = &n.style.computed;
		if convert::hidden(style) {
			return None;
		}
		let pointer = !convert::no_pointer(style);
		if !pointer && (self.wheel.is_some() || !convert::wheel_only(style)) {
			return None;
		}
		if inert(doc, node, self.inert) {
			return None;
		}
		if pointer {
			return Some(Hits::at(node, self.wheel));
		}
		self.wheel = Some(node);
		None
	}
}

/// Whether a viewport point may show any move not already ruled out by its
/// footprint. Descendants paint inside their ancestors' overflow clips;
/// a clip moving or changing is a change of its own. Without a clip a
/// change could reach anywhere unless its subtree is detached.
///
/// `seen` is scratch: chains that meet a visited node end there, since the
/// verdict for the rest of that chain is in already (no change shows where
/// it leads).
pub fn shows_moves(
	doc: &Document,
	moved: &HashMap<NodeId, crate::input::HoverMove>,
	p: Vec2,
	seen: &mut HashSet<NodeId>,
) -> bool {
	let Vec2 { x, y } = p;
	seen.clear();
	let root = doc.root();
	moved.iter().any(|(&node, &change)| {
		let mut top = node;
		let mut at = match change {
			crate::input::HoverMove::Inside => Some(node),
			crate::input::HoverMove::Box => doc.parent(node),
		};
		while let Some(a) = at {
			if !seen.insert(a) {
				return false;
			}
			let n = doc.node(a);
			// Showing a skipped subtree again invalidates its own box.
			if (!n.layout.has_box && convert::display_none(&n.style.computed)) || n.layout.skipped() {
				return false;
			}
			if n.layout.has_box && Look::of_node(n).clips_both() {
				let local = gfx::Rect::new(0.0, 0.0, n.layout.width, n.layout.height);
				// A clip straddling the projection plane has no finite
				// enclosing rect. An outer clip may still rule it out.
				if map_hover_bounds(doc, a, &local)
					.is_some_and(|r| x < r.x || y < r.y || x > r.right() || y > r.bottom())
				{
					return false;
				}
			}
			top = a;
			at = doc.parent(a);
		}
		top == root
	})
}

/// Maps a motion footprint to the viewport without discarding projected
/// corners. A rectangle crossing the projection plane is not bounded.
pub fn map_hover_bounds(doc: &Document, space: NodeId, local: &gfx::Rect) -> Option<gfx::Rect> {
	let m = geometry::to_viewport(doc, space);
	let local = local.outset(SLACK);
	if let Some(t) = geometry::as_translation(&m)
		&& t.x.is_finite()
		&& t.y.is_finite()
	{
		let (x, y) = (t.x, t.y);
		return Some(local.translate(x, y).outset(SLACK));
	}
	let mut bounds: Option<gfx::Rect> = None;
	for (x, y) in [
		(local.x, local.y),
		(local.right(), local.y),
		(local.x, local.bottom()),
		(local.right(), local.bottom()),
	] {
		let point = geometry::project(&m, x, y).filter(|p| p.is_finite())?;
		let point = gfx::Rect::from_origin_size(point, gfx::Size::ZERO);
		bounds = Some(bounds.map_or(point, |r| r.union(&point)));
	}
	bounds.map(|r| r.outset(SLACK))
}

/// Whether a box's own hit is confined to its border, rather than to
/// projected SVG shapes or inline text (which can hit beyond it).
fn border_hit(doc: &Document, node: NodeId) -> bool {
	let n = doc.node(node);
	n.layout.has_box
		&& n.tag() != Some(crate::Tag::Svg)
		&& n.layout.inline.is_none()
		&& n.layout.anonymous.is_empty()
}

/// Bounds a leaf, or a box whose clipping confines its non-inline children.
pub fn hover_bounds(doc: &Document, node: NodeId) -> Option<gfx::Rect> {
	let n = doc.node(node);
	if !border_hit(doc, node) {
		return None;
	}
	let clipped = || {
		convert::overflow_clip(&n.style.computed) == [true, true]
			&& n.children.iter().all(|&c| {
				border_hit(doc, c) && {
					let cs = &doc.node(c).style.computed;
					!cs.is(Property::Display, Keyword::Inline)
						&& !cs.is(Property::Display, Keyword::Contents)
				}
			})
	};
	if !n.children.is_empty() && !clipped() {
		return None;
	}
	map_hover_bounds(doc, node, &gfx::Rect::new(0.0, 0.0, n.layout.width, n.layout.height))
}

/// Whether each hit box is a border box accounted for by the subtree ink
/// walk. Inline/SVG hits and geometry escaping its DOM parent are excluded.
pub fn hit_ink_covers_subtree(doc: &Document, node: NodeId) -> bool {
	if !border_hit(doc, node) {
		return false;
	}
	let n = doc.node(node);
	if !convert::filter_list(&n.style.computed, Property::Filter).is_empty() {
		return false;
	}
	if convert::overflow_clip(&n.style.computed) == [true, true] {
		return true;
	}
	if n.children.is_empty() {
		return true;
	}
	geometry::perspective(&n.style.computed, n.layout.width, n.layout.height).is_none()
		&& n.children.iter().all(|&c| {
			layout::layout_parent(doc, c) == Some(node)
				&& geometry::node_transform(doc, c).is_none_or(|m| {
					m.x_axis.w == 0.0 && m.y_axis.w == 0.0 && m.z_axis.w == 0.0 && m.w_axis.w == 1.0
				})
				&& hit_ink_covers_subtree(doc, c)
		})
}

/// The IFC holder of an inline element or text node.
fn holder(doc: &Document, node: NodeId) -> Option<NodeId> {
	let mut at = layout::layout_parent(doc, node);
	while let Some(h) = at {
		if doc.node(h).layout.has_box {
			return Some(h);
		}
		at = layout::layout_parent(doc, h);
	}
	None
}

/// Border box of `node` in viewport px through transforms and scrolling.
pub fn client_rect(doc: &Document, node: NodeId) -> gfx::Rect {
	if !doc.contains(node) || !doc.is_attached(node) {
		return gfx::Rect::default();
	}
	let n = doc.node(node);
	if n.layout.has_box {
		let m = geometry::to_viewport(doc, node);
		return geometry::map_rect(&m, &gfx::Rect::new(0.0, 0.0, n.layout.width, n.layout.height));
	}
	if n.tag().is_some_and(crate::Tag::is_svg_content) {
		return super::svg::client_rect(doc, node);
	}
	let Some((h, inline)) = layout::inline_layout(doc, node) else {
		return gfx::Rect::default();
	};
	let m = geometry::to_viewport(doc, h);
	let scroll = doc.node(h).painted_scroll(doc.scale);
	inline
		.span_rects(node)
		.map(|r| geometry::map_rect(&m, &(r - scroll)))
		.reduce(|o, r| o.union(&r))
		.unwrap_or_default()
}

/// Border box of `node` in viewport px where it is laid out: [`client_rect`]
/// without the node's own transform, its ancestors' still applied. A box
/// without its own layout box (inline text) has its [`client_rect`].
pub fn layout_client_rect(doc: &Document, node: NodeId) -> gfx::Rect {
	if !doc.contains(node) || !doc.is_attached(node) || !doc.node(node).layout.has_box {
		return client_rect(doc, node);
	}
	let n = doc.node(node);
	let m = geometry::layout_to_viewport(doc, node);
	geometry::map_rect(&m, &gfx::Rect::new(0.0, 0.0, n.layout.width, n.layout.height))
}

/// Viewport point → `node`'s border-box local px (inverting ancestor
/// transforms, perspective and scroll offsets). `None` when the mapping is
/// degenerate ([`Document::to_local`]).
pub fn to_local(doc: &Document, node: NodeId, x: f32, y: f32) -> Option<Vec2> {
	if !doc.contains(node) {
		return None;
	}
	let target = if doc.node(node).layout.has_box {
		node
	} else {
		holder(doc, node)?
	};
	let p = geometry::unproject(&geometry::to_viewport(doc, target), x, y)?;
	Some(p)
}

/// What box `node` clips its contents to, in its border-box px and unbounded
/// along an axis that does not clip; `None` when neither does. The layers it
/// presents (`layers`, [`Document::show_scoped_layer`]) it clips on both.
pub fn overflow_clip(doc: &Document, node: NodeId, layers: bool) -> Option<gfx::Rect> {
	let n = doc.node(node);
	let axes = if layers {
		[true; 2]
	} else {
		Look::of_node(n).clip()
	};
	(n.layout.has_box && axes != [false; 2]).then(|| {
		geometry::BoxGeom::of(doc, node, Vec2::ZERO, Vec2::ZERO, doc.scale)
			.overflow_clip(axes)
			.0
	})
}

impl Document {
	/// Topmost element at viewport point `(x, y)` (`elementFromPoint`), for
	/// hosts and widgets routing pointers themselves; reads the last layout.
	pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
		hit_test(self, x, y)
	}

	/// Viewport point `(x, y)` in `node`'s border-box local px (inverting
	/// ancestor transforms, perspective and scroll offsets), for widgets
	/// mapping pointers into their own space; `None` when degenerate.
	pub fn to_local(&self, node: NodeId, x: f32, y: f32) -> Option<Vec2> {
		to_local(self, node, x, y)
	}

	/// Whether viewport point `(x, y)` is in a window drag region (CSS
	/// `app-region` / `-webkit-app-region`), for frameless window drivers.
	/// Brings layout up to date, hit-tests the point and walks the target and
	/// its ancestors: the nearest element with `app-region: drag` or `no-drag`
	/// decides; none (or no hit) is not a drag region. The walk ends at a top
	/// layer's root: a popover opened from a title bar is not part of it.
	pub fn drag_region_at(&mut self, x: f32, y: f32) -> bool {
		self.flush();
		let Some(target) = hit_test(self, x, y) else {
			return false;
		};
		for node in self.inclusive_ancestors(target) {
			match self.node(node).style.computed.keyword(Property::AppRegion) {
				Some(Keyword::Drag) => return true,
				Some(Keyword::NoDrag) => return false,
				_ if self.layer_root(node) => return false,
				_ => {},
			}
		}
		false
	}
}

#[cfg(test)]
mod tests {
	use super::{Hits, Plan, client_rect, hit_in, hit_test, hits};
	use crate::{
		Document, NodeId, Tag,
		css::{Keyword as K, Property as P, Transform},
	};

	/// [`hit_test`] at `(x, y)`, checked against a paint order built afresh.
	fn hit(doc: &Document, x: f32, y: f32) -> Option<NodeId> {
		let mut fresh = Plan::default();
		fresh.build(doc);
		let hit = hit_test(doc, x, y);
		assert_eq!(hit, hit_in(doc, &fresh, x, y).pointer, "hit at ({x}, {y}) went stale");
		hit
	}

	#[test]
	fn transformed_descendants_take_the_evenodd_clip_in_its_own_space() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"clip.css",
			"body{margin:0}
			.clip{width:100px;height:80px;transform:translate(40px, 30px) scale(2);
				transform-origin:0 0;
				clip-path:path(evenodd, 'M0 0H100V80H0Z M25 20H75V60H25Z')}
			.child{width:100px;height:80px;transform:translateX(1px)}",
		);
		let parent = doc.create(Tag::Div);
		let child = doc.create(Tag::Div);
		doc.add_class(parent, "clip");
		doc.add_class(child, "child");
		doc.append(doc.body(), parent);
		doc.append(parent, child);
		doc.flush();
		assert_eq!(hit(&doc, 70.0, 60.0), Some(child));
		assert_ne!(hit(&doc, 140.0, 110.0), Some(child));
		assert_ne!(hit(&doc, 250.0, 60.0), Some(child));
		doc.style(parent)
			.text(P::ClipPath, "path(nonzero, 'M0 0H100V80H0Z M25 20H75V60H25Z')");
		doc.flush();
		assert_eq!(hit(&doc, 140.0, 110.0), Some(child));
	}

	#[test]
	fn an_html_box_uses_document_clip_geometry_but_not_mask_coverage_for_hits() {
		use stencil_svg::eval::Element;

		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"fragments.css",
			"
			body{margin:0}
			svg{position:absolute;left:300px;width:0;height:0}
			.target{width:120px;height:60px;transform:translateX(20px);
				clip-path:url(#half);mask-image:url(#missing)}
			.child{width:120px;height:60px}
			.wrong{display:none}
		",
		);
		let body = doc.body();
		let svg = doc.create(Tag::Svg);
		doc.append(body, svg);
		let clip = doc.create(Tag::SvgElement(Element::ClipPath));
		doc.append(svg, clip);
		doc.set_attr(clip, "id", "half");
		doc.set_attr(clip, "clipPathUnits", "objectBoundingBox");
		let rect = doc.create(Tag::SvgElement(Element::Rect));
		doc.append(clip, rect);
		doc.set_attr(rect, "width", 0.5);
		doc.set_attr(rect, "height", 1.0);

		let target = doc.create(Tag::Div);
		let child = doc.create(Tag::Div);
		doc.add_class(target, "target");
		doc.add_class(child, "child");
		doc.append(body, target);
		doc.append(target, child);
		doc.flush();
		assert_eq!(hit(&doc, 50.0, 30.0), Some(child));
		assert_ne!(hit(&doc, 110.0, 30.0), Some(child));

		let wrong = doc.create(Tag::Div);
		doc.add_class(wrong, "wrong");
		doc.set_attr(wrong, "id", "half");
		doc.insert_before(body, wrong, Some(svg));
		doc.flush();
		assert_eq!(hit(&doc, 110.0, 30.0), Some(child));

		doc.remove(wrong);
		doc.set_attr(rect, "width", 0.9);
		doc.flush();
		assert_eq!(hit(&doc, 110.0, 30.0), Some(child));
		assert_ne!(hit(&doc, 134.0, 30.0), Some(child));
	}

	#[test]
	fn hits_follow_changes_between_frames() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0}
			.box{position:absolute;left:0;top:0;width:100px;height:100px}
			.s{position:absolute;left:200px;top:0;width:100px;height:100px;overflow:auto}
			.s div{height:100px}
			.w{position:absolute;left:0;top:200px}
			img{display:block}
			.w div{width:100px;height:100px}",
		);
		let body = doc.body();
		let [a, b] = [(); 2].map(|()| {
			let n = doc.create(Tag::Div);
			doc.add_class(n, "box");
			doc.append(body, n);
			n
		});
		let s = doc.create(Tag::Div);
		doc.add_class(s, "s");
		doc.append(body, s);
		let [first, second] = [(); 2].map(|()| {
			let n = doc.create(Tag::Div);
			doc.append(s, n);
			n
		});
		let w = doc.create(Tag::Div);
		doc.add_class(w, "w");
		doc.append(body, w);
		let img = doc.create(Tag::Img);
		doc.append(w, img);
		let below = doc.create(Tag::Div);
		doc.append(w, below);
		doc.update(0.0);
		assert_eq!(hit(&doc, 50.0, 50.0), Some(b));
		assert_eq!(hit(&doc, 250.0, 50.0), Some(first));
		assert_eq!(hit(&doc, 150.0, 250.0), Some(img));

		// A layout-only change moves the next box.
		doc.set_intrinsic(img, Some(stencil_math::Size::new(100.0, 100.0)));
		hit(&doc, 50.0, 320.0);
		doc.flush();
		assert_eq!(hit(&doc, 50.0, 320.0), Some(below));

		// Scrolling needs no flush.
		doc.set_scroll(s, 0.0, 100.0);
		assert_eq!(hit(&doc, 250.0, 50.0), Some(second));

		// Style changes: before and after the flush that applies them.
		doc.style(a).set(P::ZIndex, 1);
		hit(&doc, 50.0, 50.0);
		doc.flush();
		assert_eq!(hit(&doc, 50.0, 50.0), Some(a));
		doc.style(a)
			.set(P::Transform, Transform::translate_x(300.0));
		hit(&doc, 50.0, 50.0);
		doc.flush();
		assert_eq!(hit(&doc, 50.0, 50.0), Some(b));
		assert_eq!(hit(&doc, 350.0, 50.0), Some(a));
		doc.style(b).set(P::Display, K::None);
		doc.flush();
		assert_ne!(hit(&doc, 50.0, 50.0), Some(b));

		// DOM changes, a removal included (a stale order names freed nodes).
		let c = doc.create(Tag::Div);
		doc.add_class(c, "box");
		doc.append(body, c);
		hit(&doc, 50.0, 50.0);
		doc.flush();
		assert_eq!(hit(&doc, 50.0, 50.0), Some(c));
		doc.remove(c);
		hit(&doc, 50.0, 50.0);
		doc.flush();
		assert_ne!(hit(&doc, 50.0, 50.0), Some(c));
		doc.remove(second);
		doc.flush();
		hit(&doc, 250.0, 50.0);
	}

	/// Asserts the cached paint order equals one built afresh.
	fn up_to_date(doc: &Document) {
		let cached = doc.paint.order.plan.borrow();
		let mut fresh = Plan::default();
		fresh.build(doc);
		assert!(cached.same(&fresh), "the cached paint order differs from a fresh one");
	}

	/// Paint orders built and patched for `doc`'s cache so far.
	fn builds(doc: &Document) -> [usize; 2] {
		let plan = doc.paint.order.plan.borrow();
		[plan.builds, plan.patches]
	}

	#[test]
	fn scrolling_updates_the_order_without_rebuilding_it() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0}
			.s{position:absolute;left:0;top:0;width:200px;height:200px;overflow:auto}
			.head{position:sticky;top:0;height:20px}
			.moved{width:50px;height:50px;transform:translateX(10px)}
			.stage{perspective:500px}
			.turned{width:50px;height:50px;transform:rotate(10deg);clip-path:inset(5px round 4px)}
			.inner{height:60px;overflow:hidden}
			.tall{height:1000px}
			.pinned{position:fixed;right:0;bottom:0;width:10px;height:10px}",
		);
		let div = |doc: &mut Document, parent: NodeId, class: &str| {
			let n = doc.create(Tag::Div);
			doc.add_class(n, class);
			doc.append(parent, n);
			n
		};
		let body = doc.body();
		let s = div(&mut doc, body, "s");
		let head = div(&mut doc, s, "head");
		let moved = div(&mut doc, s, "moved");
		let stage = div(&mut doc, s, "stage");
		let turned = div(&mut doc, stage, "turned");
		let inner = div(&mut doc, s, "inner");
		let deep = div(&mut doc, inner, "tall");
		div(&mut doc, s, "tall");
		div(&mut doc, s, "pinned");
		doc.update(0.0);
		assert_eq!(hit(&doc, 30.0, 60.0), Some(moved));
		let built = builds(&doc);

		doc.set_scroll(s, 0.0, 30.5);
		doc.set_scroll(inner, 0.0, 7.25);
		assert_eq!(hit(&doc, 5.0, 5.0), Some(head), "the sticky header stays");
		assert_eq!(hit(&doc, 30.0, 60.0), Some(turned));
		assert_eq!(hit(&doc, 100.0, 100.0), Some(deep));
		up_to_date(&doc);
		assert_eq!(builds(&doc), built, "scrolling reuses the order");

		doc.style(moved).set(P::Transform, Transform::rotate(45.0));
		doc.flush();
		hit(&doc, 30.0, 30.0);
		up_to_date(&doc);
		assert_eq!(builds(&doc), [built[0], built[1] + 1], "other changes patch it");
	}

	/// Hits on the text of inline elements deep in a long scrolled paragraph,
	/// glyphs overflowing short line boxes included, find the elements.
	#[test]
	fn hits_find_inline_spans_of_long_scrolled_paragraphs() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0;font:14px/18px sans-serif}
			.s{position:absolute;left:0;top:0;width:200px;height:100px;overflow:auto}
			.m{white-space:nowrap;font-size:30px;line-height:4px}",
		);
		let body = doc.body();
		let s = doc.create(Tag::Div);
		doc.add_class(s, "s");
		doc.append(body, s);
		let mut marks = Vec::new();
		for i in 0..200 {
			doc.append_text(s, &format!("Words of sentence {i} that wrap. "));
			if i % 20 == 7 {
				let m = doc.create(Tag::Span);
				doc.add_class(m, "m");
				doc.append_text(m, &format!("m{i}"));
				doc.append(s, m);
				marks.push(m);
			}
		}
		doc.update(0.0);
		for &m in &marks {
			doc.set_scroll(s, 0.0, 0.0);
			let top = client_rect(&doc, m).y;
			doc.set_scroll(s, 0.0, top - 40.0);
			let r = client_rect(&doc, m);
			assert!(r.y > 0.0 && r.bottom() < 100.0, "{m:?} scrolled into view: {r:?}");
			let c = r.center();
			assert_eq!(hit(&doc, c.x, c.y), Some(m));
		}
	}

	/// Hit-tests a grid of points over the document's cached order and over
	/// one built afresh; [`hit_in`] checks every hit against a look at every
	/// box.
	fn sweep(doc: &Document) {
		for y in (0..260).step_by(11) {
			for x in (0..420).step_by(13) {
				hit(doc, x as f32 + 0.25, y as f32 + 0.5);
			}
		}
	}

	/// Overlapping, clipped, scrolled and transformed boxes, content that
	/// overflows boxes which do not clip it (boxes at negative margins,
	/// unwrapped text): passing over runs by their extents finds what
	/// looking at every box finds, before and after the boxes move, scroll,
	/// resize, come and go.
	#[test]
	fn runs_passed_over_hide_no_hit() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0;font:14px/18px sans-serif}
			.list{position:absolute;left:0;top:0;width:150px;height:120px;overflow:auto}
			.row{height:30px}
			.out{margin-left:-20px;margin-top:-6px;width:260px;height:12px}
			.pane{position:absolute;left:160px;top:20px;width:120px;height:90px}
			.tall{height:40px}
			.wide{width:60px;height:18px;white-space:nowrap}
			.turn{position:absolute;left:60px;top:150px;width:80px;height:50px;transform:rotate(20deg)}
			.over{position:absolute;left:100px;top:40px;width:100px;height:60px;z-index:2}
			.pass{height:20px;pointer-events:none}",
		);
		let el = |doc: &mut Document, parent: NodeId, class: &str| {
			let n = doc.create(Tag::Div);
			doc.add_class(n, class);
			doc.append(parent, n);
			n
		};
		let body = doc.body();
		let list = el(&mut doc, body, "list");
		let mut rows = Vec::new();
		for _ in 0..12 {
			let row = el(&mut doc, list, "row");
			el(&mut doc, row, "out");
			rows.push(row);
		}
		let pane = el(&mut doc, body, "pane");
		let mut talls = Vec::new();
		for _ in 0..3 {
			let tall = el(&mut doc, pane, "tall");
			el(&mut doc, tall, "out");
			talls.push(tall);
		}
		let wide = el(&mut doc, talls[0], "wide");
		let word = doc.create(Tag::Span);
		doc.append_text(word, "unwrapped text running far out of its box and its pane");
		doc.append(wide, word);
		let turn = el(&mut doc, body, "turn");
		el(&mut doc, turn, "row");
		let over = el(&mut doc, body, "over");
		el(&mut doc, over, "pass");
		doc.update(0.0);
		sweep(&doc);
		// The text hits where it runs out of its holder and of the pane.
		let r = client_rect(&doc, word);
		assert!(r.right() > 300.0, "the text overflows the pane: {r:?}");
		assert_eq!(hit(&doc, r.right() - 4.0, r.center().y), Some(word));

		// A scroll moves the rows under their clip: they keep what the hit
		// tests worked out of them, their scroll container does not.
		doc.set_scroll(list, 0.0, 47.5);
		doc.update(1.0);
		drop(super::plan(&doc));
		assert!(doc.paint.order.plan.borrow().extent(rows[3]).is_some());
		assert!(doc.paint.order.plan.borrow().extent(list).is_none(), "its rows moved in it");
		sweep(&doc);

		// The pane moves with everything in it.
		doc.style(pane).set(P::Left, 131.5);
		doc.update(2.0);
		drop(super::plan(&doc));
		assert!(doc.paint.order.plan.borrow().extent(pane).is_none(), "the pane itself moved");
		sweep(&doc);
		let r = client_rect(&doc, word);
		assert_eq!(hit(&doc, r.right() - 4.0, r.center().y), Some(word));

		// A box growing pushes the ones after it out of the pane's box.
		doc.style(talls[0]).set(P::Height, 95.0);
		doc.update(3.0);
		sweep(&doc);
		let r = client_rect(&doc, talls[2]);
		assert!(r.y > client_rect(&doc, pane).bottom(), "pushed below the pane: {r:?}");
		assert_eq!(hit(&doc, r.x + 30.0, r.y + 30.0), Some(talls[2]));

		// An overlap reordered: before and after the flush that applies it.
		doc.style(over).set(P::ZIndex, -1);
		sweep(&doc);
		doc.update(4.0);
		sweep(&doc);

		// Text growing, a box joining and one leaving.
		doc.set_text(word, "longer unwrapped text running farther out of its box and its pane");
		let late = el(&mut doc, pane, "tall");
		doc.remove(talls[1]);
		doc.update(5.0);
		sweep(&doc);
		let r = client_rect(&doc, late);
		assert_eq!(hit(&doc, r.x + 30.0, r.y + 30.0), Some(late));
		let r = client_rect(&doc, word);
		assert_eq!(hit(&doc, r.right() - 4.0, r.center().y), Some(word));
	}

	#[test]
	fn nearest_app_region_decides() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0}
			.bar{height:40px;display:flex;-webkit-app-region:drag}
			.close{width:10px;height:10px;app-region:no-drag}
			.close span{display:block;width:4px;height:4px}
			.label{width:30px;height:10px}
			.body{height:40px}",
		);
		let body = doc.body();
		let bar = doc.create(Tag::Div);
		doc.add_class(bar, "bar");
		doc.append(body, bar);
		let close = doc.create(Tag::Button);
		doc.add_class(close, "close");
		doc.append(bar, close);
		let inner = doc.create(Tag::Span);
		doc.append(close, inner);
		let label = doc.create(Tag::Div);
		doc.add_class(label, "label");
		doc.append(bar, label);
		let main = doc.create(Tag::Div);
		doc.add_class(main, "body");
		doc.append(body, main);
		doc.update(0.0);
		// The bar and a descendant without app-region drag.
		assert!(doc.drag_region_at(30.0, 20.0));
		assert!(doc.drag_region_at(25.0, 5.0));
		// `no-drag` on the button wins for it and its descendants.
		assert!(!doc.drag_region_at(5.0, 5.0));
		assert!(!doc.drag_region_at(1.0, 1.0));
		// Outside any region, and outside the document.
		assert!(!doc.drag_region_at(30.0, 60.0));
		assert!(!doc.drag_region_at(30.0, 500.0));
		// A nearer `no-drag` on the label wins over the bar.
		doc.style(label).set(P::AppRegion, K::NoDrag);
		assert!(!doc.drag_region_at(25.0, 5.0));
	}

	#[test]
	fn top_layers_leave_their_openers_drag_region() {
		use crate::top_layer::{InputTrap, LayerTier};
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0}
			.bar{height:40px;-webkit-app-region:drag}
			.card{position:fixed;left:0;top:50px;width:100px;height:60px}
			.button{width:20px;height:20px}",
		);
		let body = doc.body();
		let bar = doc.create(Tag::Div);
		doc.add_class(bar, "bar");
		doc.append(body, bar);
		let card = doc.create(Tag::Div);
		doc.add_class(card, "card");
		doc.append(bar, card);
		let button = doc.create(Tag::Button);
		doc.add_class(button, "button");
		doc.append(card, button);
		doc.show_top_layer(card, LayerTier::Popover, InputTrap::None);
		doc.update(0.0);
		// The card and its button take presses; the bar still drags.
		assert_eq!(hit(&doc, 10.0, 60.0), Some(button));
		assert!(!doc.drag_region_at(10.0, 60.0));
		assert!(!doc.drag_region_at(80.0, 100.0));
		assert!(doc.drag_region_at(10.0, 20.0));
		// A layer that is a drag region itself moves the window.
		doc.style(card).set(P::AppRegion, K::Drag);
		assert!(doc.drag_region_at(80.0, 100.0));
	}

	#[test]
	fn svg_pointer_modes_keep_html_boxes_targetable() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0}
			.under{width:120px;height:40px}
			.over{position:absolute;top:0;width:40px;height:40px}
			.stroke{left:0;pointer-events:Stroke}
			.none{left:40px;pointer-events:none}
			.wheel{left:80px;pointer-events:-stencil-wheel}",
		);
		let body = doc.body();
		let under = doc.create(Tag::Div);
		doc.add_class(under, "under");
		doc.append(body, under);
		let [stroke, _, wheel] = ["stroke", "none", "wheel"].map(|class| {
			let node = doc.create(Tag::Div);
			doc.add_class(node, "over");
			doc.add_class(node, class);
			doc.append(body, node);
			node
		});
		doc.update(0.0);
		assert_eq!(hits(&doc, 20.0, 20.0), Hits::both(Some(stroke)));
		assert_eq!(hits(&doc, 60.0, 20.0), Hits::both(Some(under)));
		assert_eq!(hits(&doc, 100.0, 20.0), Hits { pointer: Some(under), wheel: Some(wheel) });
	}

	/// Layered stacking contexts with overflow clipping, `clip-path`,
	/// transforms and negative/positive z-index children: culling layers at
	/// `Item::Push..Item::Pop` agrees with a full scan at every point.
	#[test]
	fn clipped_layers_match_full_scan() {
		let mut doc = Document::new();
		let _ = doc.add_sheet(
			"t.css",
			"body{margin:0}
			.pane{position:absolute;top:10px;width:120px;height:100px;overflow:hidden;opacity:.9}
			.left{left:10px}
			.right{left:160px;clip-path:inset(8px round 6px)}
			.tilted{left:300px;transform:rotate(15deg)}
			.child{position:relative;width:180px;height:60px;z-index:2}
			.neg{position:relative;width:180px;height:40px;z-index:-1}
			.wheel{position:absolute;inset:0;pointer-events:-stencil-wheel}",
		);
		let body = doc.body();
		for class in ["left", "right", "tilted"] {
			let pane = doc.create(Tag::Div);
			doc.add_class(pane, "pane");
			doc.add_class(pane, class);
			doc.append(body, pane);
			let neg = doc.create(Tag::Div);
			doc.add_class(neg, "neg");
			doc.append(pane, neg);
			let child = doc.create(Tag::Div);
			doc.add_class(child, "child");
			doc.append(pane, child);
			if class == "right" {
				let wheel = doc.create(Tag::Div);
				doc.add_class(wheel, "wheel");
				doc.append(pane, wheel);
			}
		}
		doc.update(0.0);
		sweep(&doc);
	}
}
