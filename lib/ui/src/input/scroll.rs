//! Wheel scrolling: the scroll chain from the target outward, clamping to
//! the scrollable extent, `overscroll-behavior`, trackpad gesture latching,
//! Scroll events and the overlay-scrollbar fade clock; programmatic scrolling
//! (`scrollTo`, `scrollIntoView`) with `scroll-behavior` and snapping.

use smallvec::SmallVec;

use super::{
	EventKind, Modifiers, ScrollPhase,
	dispatch::{dispatch, element_of, queue},
	pointer::{self, PointerInput},
	select,
	smooth::{self, Curve},
	snap::{self, Strategy},
	swipe, wheel_smooth,
};
use crate::{
	Document, Event, NodeId,
	css::{Keyword, Property},
	gfx, layout,
	paint::Hits,
};

/// Block-axis alignment for [`Document::scroll_into_view`] (the `block`
/// option of DOM `scrollIntoView`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScrollBlock {
	/// Scroll as little as possible to make the element visible.
	#[default]
	Nearest,
	/// Align the element's top with the container's top (after
	/// `scroll-padding`).
	Start,
	/// Center the element.
	Center,
	/// Align the element's bottom with the container's bottom.
	End,
}

/// How a programmatic scroll moves (the `behavior` option of DOM
/// `scrollTo` / `scrollIntoView`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScrollBehavior {
	/// Follow the scroll container's computed `scroll-behavior` (`smooth`
	/// animates, `auto` jumps).
	#[default]
	Auto,
	/// Animate to the target offset regardless of `scroll-behavior` (and of
	/// `prefers-reduced-motion`, as in Chrome).
	Smooth,
	/// Jump to the target offset.
	Instant,
}

impl ScrollBehavior {
	/// Whether a scroll of `node` with this behavior animates.
	fn smooth(self, doc: &Document, node: NodeId) -> bool {
		match self {
			Self::Auto => {
				doc.node(node)
					.style
					.computed
					.keyword(Property::ScrollBehavior)
					== Some(Keyword::Smooth)
			},
			Self::Smooth => true,
			Self::Instant => false,
		}
	}
}

/// Whether `node` is a scroll container that scripts may scroll
/// (`overflow: hidden | auto | scroll` on either axis).
pub fn programmatic_scroller(doc: &Document, node: NodeId) -> bool {
	let n = doc.node(node);
	if n.is_text() || !n.layout.has_box {
		return false;
	}
	let style = &n.style.computed;
	[Property::OverflowX, Property::OverflowY]
		.into_iter()
		.any(|p| matches!(style.keyword(p), Some(Keyword::Hidden | Keyword::Auto | Keyword::Scroll)))
}

/// Blink `SnapSizeToPixel`: the whole-pixel size of a span of `size` starting
/// at `location` (rounding half up, like `LayoutUnit::Round`).
pub(super) fn snap_size(size: f32, location: f32) -> f32 {
	let fraction = location - location.floor();
	(fraction + size + 0.5).floor() - (fraction + 0.5).floor()
}

/// The largest scroll offset of `node` per axis. Like Blink
/// (`ScrollableArea::MaximumScrollOffset` = contents size − visible size),
/// both extents are pixel-snapped (`scrollWidth`/`scrollHeight` and
/// `clientWidth`/`clientHeight` are whole CSS px), so the limit is whole too.
fn max_scroll(doc: &Document, node: NodeId) -> gfx::Vec2 {
	let size = doc.scroll_size(node);
	let client = doc.client_size(node);
	let size = gfx::Vec2::from(size);
	let client = gfx::Vec2::from(client);
	let l = &doc.node(node).layout;
	let origin = gfx::Vec2::new(l.x + l.border.left, l.y + l.border.top);
	gfx::Vec2::new(
		(snap_size(size.x, origin.x) - snap_size(client.x, origin.x)).max(0.0),
		(snap_size(size.y, origin.y) - snap_size(client.y, origin.y)).max(0.0),
	)
}

impl Document {
	/// The largest scroll offset `[left, top]` of scroll container `node`:
	/// pixel-snapped `scrollWidth − clientWidth` / `scrollHeight −
	/// clientHeight`, as browsers clamp `scrollTop` writes. Reads current
	/// layout (call after [`Document::update`]).
	pub fn max_scroll(&self, node: NodeId) -> gfx::Vec2 {
		max_scroll(self, node)
	}

	/// Whether the user can wheel-scroll `node` along each `[x, y]` axis: it
	/// has `overflow: auto | scroll` there and something to scroll. Reads
	/// current layout.
	pub fn user_scrollable(&self, node: NodeId) -> [bool; 2] {
		scroller(self, node)
			.map_or([false; 2], |s| std::array::from_fn(|axis| s.user[axis] && s.max[axis] > 0.0))
	}

	/// Whether a box has already consumed part of this trackpad gesture,
	/// on either axis. Read during a wheel or scroll-swipe event.
	pub fn scroll_latched(&self) -> bool {
		self.input.latch.is_some()
	}

	/// Destination of a running programmatic or snap scroll, if any.
	pub fn scroll_target(&self, node: NodeId) -> Option<gfx::Vec2> {
		smooth::target(self, node)
	}

	/// Keeps an existing scroller on its content when a virtual item model
	/// changes. `delta` follows the visible content and `target_delta` follows
	/// the content a smooth scroll is heading for, both in window px. A
	/// wheel glide and snap tracking follow the visible content.
	///
	/// Call immediately after changing the item model, before any layout
	/// reads that flush it. The shift does not flush: when layout is pending,
	/// the next layout clamps the offset against the new extent.
	pub fn shift_scroll_ends(&mut self, node: NodeId, delta: gfx::Vec2, target_delta: gfx::Vec2) {
		if !self.contains(node) || !self.is_attached(node) || !programmatic_scroller(self, node) {
			return;
		}
		let current = self.node(node).scroll;
		let mut next = current + delta;
		for axis in 0..2 {
			if !next[axis].is_finite() {
				next[axis] = current[axis];
			}
		}
		next = next.max(gfx::Vec2::ZERO);
		if !self.needs_flush() {
			next = next.min(max_scroll(self, node));
		}
		self.set_scroll_offset(node, next.x, next.y);
		super::anchored_ends(self, node, next - current, target_delta);
		smooth::relimit(self, node);
	}

	/// Scrolls scroll container `node` to `[left, top]` (DOM
	/// `el.scrollTo({ left, top, behavior })`): brings layout up to date,
	/// clamps to [`Document::max_scroll`] (non-finite values count as 0) and,
	/// on a scroll-snap container, lands on the snap position chosen for that
	/// offset (`proximity` only when one is near). An immediate scroll queues a
	/// Scroll event; a smooth one animates over the next
	/// [`Document::update`]s, queueing a Scroll event per frame that moved.
	/// A user wheel scroll of `node` interrupts the animation. Does nothing
	/// when `node` is not a scroll container.
	pub fn scroll_to(&mut self, node: NodeId, left: f32, top: f32, behavior: ScrollBehavior) {
		self.flush();
		if !self.contains(node) || !self.is_attached(node) || !programmatic_scroller(self, node) {
			return;
		}
		let max = max_scroll(self, node);
		let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
		let mut to = gfx::Vec2::new(finite(left), finite(top)).clamp(gfx::Vec2::ZERO, max);
		let current = self.node(node).scroll;
		if let Some(snapped) = snap::target(self, node, current, to, [true; 2], Strategy::EndPosition)
		{
			to = snapped;
		}
		let smooth = behavior.smooth(self, node);
		scroll_programmatically(self, node, to, smooth);
	}
}

/// Moves `node`'s scroll offset to `to` for a script: animated when `smooth`,
/// else immediately with a queued Scroll event. Replaces a running smooth
/// scroll and ends snap tracking of a user scroll of `node`.
fn scroll_programmatically(doc: &mut Document, node: NodeId, to: gfx::Vec2, smooth: bool) {
	let current = doc.node(node).scroll;
	doc.input.cancel_wheel(node);
	snap::forget(doc, node);
	if to == current && smooth::target(doc, node).is_none() {
		return;
	}
	if smooth && to != current {
		smooth::start(doc, node, to, Curve::Programmatic);
		return;
	}
	smooth::cancel(doc, node);
	if to != current {
		doc.set_scroll(node, to.x, to.y);
		queue(doc, EventKind::Scroll, node);
	}
}

/// The scroll offset on one axis that brings the element span `start..end`
/// into the visible span `view_start..view_end` with `align`. Spans are
/// relative to the container's visible padding box (the view already inset by
/// `scroll-padding`); `current` is the current offset.
pub fn align_axis(
	start: f32,
	end: f32,
	view_start: f32,
	view_end: f32,
	current: f32,
	align: ScrollBlock,
) -> f32 {
	let size = end - start;
	let view = view_end - view_start;
	match align {
		ScrollBlock::Start => current + start - view_start,
		ScrollBlock::End => current + end - view_end,
		ScrollBlock::Center => {
			current + f32::midpoint(start, end) - f32::midpoint(view_start, view_end)
		},
		ScrollBlock::Nearest => {
			// CSSOM View "nearest": leave it when fully visible or when it
			// overflows the view on both sides.
			let before = start < view_start;
			let after = end > view_end;
			if before == after {
				current
			} else if (before && size <= view) || (after && size > view) {
				current + start - view_start
			} else {
				current + end - view_end
			}
		},
	}
}

impl Document {
	/// Scrolls every scroll container around `node` so it becomes visible
	/// (DOM `el.scrollIntoView({ block, inline: "nearest" })`), innermost
	/// first, honoring each container's `scroll-padding` and clamping
	/// offsets to the scrollable extent. Brings layout up to date first.
	/// Scroll-snap containers land on the snap position chosen for the
	/// aligned offset. Each container moves per its computed
	/// `scroll-behavior` (behavior `auto`): immediately with a queued Scroll
	/// event, or animated like [`Document::scroll_to`] with `smooth`.
	///
	/// Inside a host layout batch ([`Document::begin_layout_batch`]) a
	/// virtual container's range is provisional: an immediate, unsnapped
	/// reveal clamped by it aligns again against the range the commit
	/// publishes ([`crate::anchor::target`]).
	pub fn scroll_into_view(&mut self, node: NodeId, block: ScrollBlock) {
		self.reveal_node(node, block, None);
	}

	/// [`Document::scroll_into_view`] moving only the scroll containers from
	/// `node` up to `root`, `root` included; those around `root` stay put.
	/// For content whose host scrolls it by moving it (a terminal's surface
	/// blocks): an offset given to the clipping box the host moves it in
	/// would shift it out of the host's sight, and that box's scroll
	/// anchoring would then undo every move the host makes.
	pub fn scroll_into_view_within(&mut self, node: NodeId, root: NodeId, block: ScrollBlock) {
		self.reveal_node(node, block, Some(root));
	}

	/// Scrolls the containers around `node`, up to `root` when given, as
	/// [`Document::scroll_into_view`] describes.
	fn reveal_node(&mut self, node: NodeId, block: ScrollBlock, root: Option<NodeId>) {
		if !self.contains(node) || !self.is_attached(node) {
			return;
		}
		// Inside skipped `content-visibility` contents, it has a box once its
		// ancestors lay them out.
		crate::visibility::activate(self, node);
		self.flush();
		let size = self.box_size(node);
		// Offsets already chosen for inner containers (animated ones have not
		// moved yet).
		let mut chosen: SmallVec<[(NodeId, gfx::Vec2); 4]> = SmallVec::new();
		let mut at = node;
		while Some(at) != root
			&& let Some(scroller) = layout::layout_parent(self, at)
		{
			at = scroller;
			if !programmatic_scroller(self, scroller) {
				continue;
			}
			// The element's border box in the scroller's padding-box
			// coordinates, shifted by scrollers in between (at the offsets
			// chosen for them).
			let mut offset = self.offset_in(node, scroller);
			let mut between = layout::layout_parent(self, node);
			while let Some(inner) = between.filter(|&n| n != scroller) {
				let scroll = chosen
					.iter()
					.find(|c| c.0 == inner)
					.map_or_else(|| self.node(inner).scroll, |c| c.1);
				offset -= scroll;
				between = layout::layout_parent(self, inner);
			}
			let n = self.node(scroller);
			let border = n.layout.border;
			let current = n.scroll;
			let client = self.client_size(scroller);
			let style = &n.style.computed;
			let pad = gfx::Insets::new(
				style.px(Property::ScrollPaddingTop, client.h),
				style.px(Property::ScrollPaddingRight, client.w),
				style.px(Property::ScrollPaddingBottom, client.h),
				style.px(Property::ScrollPaddingLeft, client.w),
			);
			// Relative to the visible padding box.
			let x = offset.x - border.left - current.x;
			let y = offset.y - border.top - current.y;
			let max = max_scroll(self, scroller);
			let left = align_axis(
				x,
				x + size.w,
				pad.left,
				client.w - pad.right,
				current.x,
				ScrollBlock::Nearest,
			);
			let top = align_axis(y, y + size.h, pad.top, client.h - pad.bottom, current.y, block);
			let clamped = gfx::Vec2::new(left, top).clamp(gfx::Vec2::ZERO, max);
			let snapped =
				snap::target(self, scroller, current, clamped, [true; 2], Strategy::EndPosition);
			let next = snapped.unwrap_or(clamped);
			chosen.push((scroller, next));
			let smooth = ScrollBehavior::Auto.smooth(self, scroller);
			scroll_programmatically(self, scroller, next, smooth);
			let aim = (snapped.is_none() && !smooth).then_some(top);
			crate::anchor::target(self, scroller, node, block, aim);
		}
	}

	/// Clamps `node`'s scroll offset to its current scrollable extent (what a
	/// browser does after content shrinks, and on `scrollTop` writes). Brings
	/// layout up to date first. Queues a Scroll event when the offset changed.
	pub fn clamp_scroll(&mut self, node: NodeId) {
		if self.node(node).scroll == gfx::Vec2::ZERO {
			return;
		}
		self.flush();
		self.clamp_scroll_offset(node);
	}

	/// [`Document::clamp_scroll`] against the layout as it stands: layout
	/// calls it on every box it writes, so an offset never outlives the
	/// overflow it scrolled (a box that narrows keeps no stale offset).
	pub(crate) fn clamp_scroll_offset(&mut self, node: NodeId) {
		let current = self.node(node).scroll;
		if current == gfx::Vec2::ZERO {
			return;
		}
		let max = max_scroll(self, node);
		let next = current.clamp(gfx::Vec2::ZERO, max);
		if next != current {
			self.set_scroll(node, next.x, next.y);
			queue(self, EventKind::Scroll, node);
		}
	}
}

/// A user-scrollable box in the scroll chain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Scroller {
	/// Maximum scroll offset per axis (scrollable overflow minus client size).
	pub(super) max:  gfx::Vec2,
	/// Whether the user may scroll each axis (`overflow: auto | scroll`).
	pub(super) user: [bool; 2],
}

/// A wheel / trackpad scroll.
#[derive(Clone, Copy, Debug)]
pub(super) struct Wheel {
	/// Pointer position, viewport CSS px.
	pub(super) pos:      gfx::Vec2,
	/// Deltas in CSS px (web convention).
	pub(super) delta:    gfx::Vec2,
	/// Pixel-precise (trackpad).
	pub(super) precise:  bool,
	/// Gesture phase.
	pub(super) phase:    ScrollPhase,
	/// Momentum phase.
	pub(super) momentum: ScrollPhase,
	/// Modifier keys.
	pub(super) mods:     Modifiers,
}

impl Wheel {
	/// The Wheel event of the scroll at `target`.
	const fn event(&self, target: NodeId) -> Event {
		let mut event = Event::new(EventKind::Wheel, target);
		event.x = self.pos.x;
		event.y = self.pos.y;
		event.delta = self.delta;
		event.precise = self.precise;
		event.phase = self.phase;
		event.momentum = self.momentum;
		event.mods = self.mods;
		event
	}
}

/// `node`'s used `overscroll-behavior-x` / `-y`: its computed values when it
/// is a scroll container ([`programmatic_scroller`]: `overflow: hidden |
/// auto | scroll` on either axis, with or without anything to scroll, as
/// Chrome 157 applies the property) or the root element (which stands for the
/// viewport, always a scroll container in a browser); `auto` on both axes
/// for any other box, where the property has no effect.
pub(super) fn overscroll_behavior(doc: &Document, node: NodeId) -> [Keyword; 2] {
	if node != doc.root() && !programmatic_scroller(doc, node) {
		return [Keyword::Auto; 2];
	}
	let style = &doc.node(node).style.computed;
	[Property::OverscrollBehaviorX, Property::OverscrollBehaviorY]
		.map(|p| style.keyword(p).unwrap_or(Keyword::Auto))
}

/// Whether scroll travel moving along the axes `moving` stops at `node`
/// (after `node` took what it could): its `overscroll-behavior` is not `auto`
/// on an axis the travel moves along. The travel then stops whole, the other
/// axis included, as Chrome's `InputHandler::CanPropagate` latches a diagonal
/// scroll to such a box (fixture `overscroll-chaining.html`,
/// `diagonal-at-edge`); travel along the other axis alone passes on.
pub(super) fn stops_chain(doc: &Document, node: NodeId, moving: [bool; 2]) -> bool {
	let behavior = overscroll_behavior(doc, node);
	(0..2).any(|axis| moving[axis] && behavior[axis] != Keyword::Auto)
}

/// `node` as a scroll-chain member: a box with `overflow: auto | scroll` on
/// an axis that has something to scroll.
pub(super) fn scroller(doc: &Document, node: NodeId) -> Option<Scroller> {
	let n = doc.node(node);
	if n.is_text() || !n.layout.has_box {
		return None;
	}
	let style = &n.style.computed;
	let user_scrollable =
		|p: Property| matches!(style.keyword(p), Some(Keyword::Auto | Keyword::Scroll));
	let user = [user_scrollable(Property::OverflowX), user_scrollable(Property::OverflowY)];
	if !user[0] && !user[1] {
		return None;
	}
	let max = max_scroll(doc, node);
	let scrollable = |axis: usize| user[axis] && max[axis] > 0.0;
	if !scrollable(0) && !scrollable(1) {
		return None;
	}
	Some(Scroller { max, user })
}

/// Scrolls along `path` (innermost first) by `delta`: each scroller takes
/// what it can (clamped to `0..=max`) and passes the rest outward, unless a
/// box's `overscroll-behavior` stops the travel there ([`stops_chain`]: a
/// non-`auto` value on an axis the travel arriving at it moves along stops
/// all of it). Scrolled boxes get `last_scroll`, a fade entry and a queued
/// Scroll event. Returns the first box that moved and the delta no box took
/// (zero once a box stopped it). Axes stay apart otherwise: vertical travel
/// passes a box that scrolls only sideways (a wide table) on to the page
/// around it; sideways wheel travel comes from the platform (a trackpad, a
/// tilt wheel, ⇧ with a wheel) or a `Wheel` handler that redirects it
/// ([`Event::delta`]).
pub(super) fn apply(
	doc: &mut Document,
	path: &[NodeId],
	mut delta: gfx::Vec2,
) -> (Option<NodeId>, gfx::Vec2) {
	let mut first = None;
	for &node in path {
		if delta == gfx::Vec2::ZERO {
			break;
		}
		let stops = stops_chain(doc, node, [delta.x != 0.0, delta.y != 0.0]);
		let moved = scroller(doc, node).is_some_and(|s| take(doc, node, s, &mut delta));
		if moved && first.is_none() {
			first = Some(node);
		}
		if stops {
			delta = gfx::Vec2::ZERO;
		}
	}
	(first, delta)
}

/// Scrolls `node` (`scroller`) by what it can take of `delta`, leaving the
/// rest in `delta`; returns whether it moved.
fn take(doc: &mut Document, node: NodeId, scroller: Scroller, delta: &mut gfx::Vec2) -> bool {
	let old = doc.node(node).scroll;
	let mut new = old;
	for axis in 0..2 {
		let d = delta[axis];
		if scroller.user[axis] {
			new[axis] = (old[axis] + d).clamp(0.0, scroller.max[axis]);
			let rest = d - (new[axis] - old[axis]);
			delta[axis] = if rest * d > 0.0 { rest } else { 0.0 };
		}
	}
	if new == old {
		return false;
	}
	smooth::cancel(doc, node);
	snap::scrolled(doc, node, old);
	doc.set_scroll(node, new.x, new.y);
	doc.node_mut(node).input.last_scroll = doc.now;
	if !doc.input.scrolling.contains(&node) {
		doc.input.scrolling.push(node);
	}
	queue(doc, EventKind::Scroll, node);
	true
}

/// When a scroll with these phases counts as ended for snapping: `None`
/// while fingers are down or momentum runs, else the idle wait in ms.
const fn snap_wait(phase: ScrollPhase, momentum: ScrollPhase) -> Option<f64> {
	match (phase, momentum) {
		(ScrollPhase::None, ScrollPhase::None) => Some(snap::WHEEL_IDLE_MS),
		(_, ScrollPhase::Ended | ScrollPhase::Canceled)
		| (ScrollPhase::Canceled, ScrollPhase::None) => Some(0.0),
		(ScrollPhase::Ended, ScrollPhase::None) => Some(snap::MOMENTUM_WAIT_MS),
		(_, ScrollPhase::Began | ScrollPhase::Changed)
		| (ScrollPhase::Began | ScrollPhase::Changed, ScrollPhase::None) => None,
	}
}

/// Default action of an unprevented wheel event at `target`. Mouse wheels
/// chain freely; a trackpad gesture latches to the first box it scrolled and
/// keeps scrolling only that box (momentum included) until the next gesture.
/// Scrolling interrupts smooth scrolls of the boxes it moves (a new gesture
/// also that of the box it will latch to); scroll-snap containers settle once
/// the scroll ends (see [`snap::tick`]), except that a mouse-wheel tick
/// animates straight to the next snap position (see [`snap_wheel_tick`]).
/// ⌥ multiplies the travel by [`crate::InputTuning::fast_wheel`].
/// Returns whether a box moved or accepted pending wheel travel, and the
/// delta no box took (see [`apply`]), in the wheel's own units.
fn scroll_default(doc: &mut Document, target: NodeId, wheel: &Wheel) -> (bool, gfx::Vec2) {
	let fast = if wheel.mods.alt {
		doc.host.tuning.fast_wheel
	} else {
		1.0
	};
	let delta = wheel.delta * fast;
	let mouse = wheel.phase == ScrollPhase::None && wheel.momentum == ScrollPhase::None;
	if mouse || wheel.phase == ScrollPhase::Began {
		doc.input.latch = None;
	}
	let latched = doc.input.latch.filter(|&n| doc.contains(n));
	let path: SmallVec<[NodeId; 32]> = match latched {
		Some(node) => smallvec::smallvec![node],
		None => doc.inclusive_ancestors(target).collect(),
	};
	if !doc.host.prefs.smooth_scroll || doc.reduced_motion {
		// A changed preference resolves already accepted travel before the
		// next immediate wheel step, just as it does on the next frame.
		wheel_smooth::tick(doc);
	}
	if !wheel.precise {
		wheel_smooth::reverse(doc, &path, delta);
	}
	if mouse && !wheel.precise && snap_wheel_tick(doc, &path, delta) {
		return (true, gfx::Vec2::ZERO);
	}
	if wheel.phase == ScrollPhase::Began {
		if let Some(&first) = path.iter().find(|&&n| scroller(doc, n).is_some()) {
			smooth::cancel(doc, first);
		}
		for &node in &path {
			snap::forget(doc, node);
		}
	}
	let (first, rest) = if !wheel.precise && doc.host.prefs.smooth_scroll && !doc.reduced_motion {
		wheel_smooth::push(doc, &path, delta)
	} else {
		apply(doc, &path, delta)
	};
	if !mouse && latched.is_none() {
		doc.input.latch = first;
	}
	let tracked = match doc.input.latch.filter(|_| !mouse) {
		Some(latch) => smallvec::smallvec![latch],
		None => path,
	};
	let fling = wheel.momentum != ScrollPhase::None;
	snap::set_wait(doc, &tracked, snap_wait(wheel.phase, wheel.momentum), fling);
	(first.is_some(), rest / fast)
}

/// Scrolls `node` alone by `delta` for a touch pan (`phase`) or the engine
/// momentum after one (`momentum`), phased like a trackpad gesture latched
/// to `node`: a `Began` interrupts its smooth scroll and snap settle, and
/// scroll-snap settles once the pan or its momentum ends. Returns the delta
/// `node` did not take per axis (overscroll).
pub(super) fn pan(
	doc: &mut Document,
	node: NodeId,
	delta: gfx::Vec2,
	phase: ScrollPhase,
	momentum: ScrollPhase,
) -> gfx::Vec2 {
	if phase == ScrollPhase::Began {
		smooth::cancel(doc, node);
		snap::forget(doc, node);
	}
	let old = doc.node(node).scroll;
	scroll_alone(doc, node, delta);
	let new = doc.node(node).scroll;
	snap::set_wait(doc, &[node], snap_wait(phase, momentum), momentum != ScrollPhase::None);
	// Rounding leaves crumbs when the whole delta was taken.
	let rest = |axis: usize| {
		let rest = delta[axis] - (new[axis] - old[axis]);
		if rest.abs() < 1e-3 { 0.0 } else { rest }
	};
	gfx::Vec2::new(rest(0), rest(1))
}

/// Scrolls `node` alone by `delta`, clamped to its range, without chaining.
/// Returns whether it moved.
pub(super) fn scroll_alone(doc: &mut Document, node: NodeId, delta: gfx::Vec2) -> bool {
	apply(doc, &[node], delta).0.is_some()
}

/// A mouse-wheel tick of `delta` over `path` (innermost first): when the box
/// it scrolls — the first scroller that can move that way from its offset
/// (or its running animation's target) — is a scroll-snap container with a
/// snap position ahead, animates it there ([`snap::wheel_tick`]; the next
/// tick continues from that target) and returns true. Otherwise the tick is
/// left to plain scrolling.
fn snap_wheel_tick(doc: &mut Document, path: &[NodeId], delta: gfx::Vec2) -> bool {
	for &node in path {
		if let Some(sc) = scroller(doc, node) {
			let base = smooth::target(doc, node)
				.or_else(|| wheel_smooth::target(doc, node))
				.unwrap_or_else(|| doc.node(node).scroll);
			let moves = (0..2).any(|axis| {
				sc.user[axis]
					&& ((delta[axis] > 0.0 && base[axis] < sc.max[axis])
						|| (delta[axis] < 0.0 && base[axis] > 0.0))
			});
			if moves {
				let Some(to) = snap::wheel_tick(doc, node, base, delta, sc.user) else {
					return false;
				};
				snap::forget(doc, node);
				smooth::start(doc, node, to, Curve::Snap);
				return true;
			}
		}
		if stops_chain(doc, node, [delta.x != 0.0, delta.y != 0.0]) {
			return false;
		}
	}
	false
}

/// A mouse-wheel transaction: unphased ticks going to the element the first
/// of them hit ([`wheel_target`]).
#[derive(Clone, Copy, Debug)]
pub(super) struct Ticks {
	/// The element the ticks go to.
	target: NodeId,
	/// Where the pointer rests, viewport CSS px.
	pos:    gfx::Vec2,
	/// The modifier keys the ticks hold.
	mods:   Modifiers,
	/// Document time (ms) of the last tick.
	at:     f64,
}

/// Ends the mouse-wheel transaction on a press (`moved_to` is `None`) or a
/// pointer move away from where it scrolls.
pub(super) fn end_ticks(doc: &mut Document, moved_to: Option<gfx::Vec2>) {
	if doc
		.input
		.wheel_ticks
		.is_some_and(|t| Some(t.pos) != moved_to)
	{
		doc.input.wheel_ticks = None;
	}
}

/// The element the Wheel events of a scroll go to (UI Events' wheel event
/// transaction), so content sliding under a still pointer does not take the
/// scroll over. A phased trackpad gesture keeps the element its `Began` hit
/// through its momentum. Mouse-wheel ticks keep the element the first tick
/// hit while each follows the last within
/// [`InputTuning::wheel_ticks_ms`](crate::InputTuning::wheel_ticks_ms) at the
/// same pointer position and modifiers; a pointer move or press
/// ([`end_ticks`]) ends the transaction. Either latch lets go once its element
/// leaves the document. `hit` runs only when no live latch decides.
fn wheel_target(
	doc: &mut Document,
	wheel: &Wheel,
	hit: impl FnOnce(&mut Document) -> NodeId,
) -> NodeId {
	match (wheel.phase, wheel.momentum) {
		(ScrollPhase::None, ScrollPhase::None) => {
			doc.input.wheel_target = None;
			let now = doc.now;
			let latch = doc.host.tuning.wheel_ticks_ms;
			let latched = doc
				.input
				.wheel_ticks
				.filter(|t| {
					t.pos == wheel.pos
						&& t.mods == wheel.mods
						&& now - t.at < latch
						&& doc.contains(t.target)
						&& doc.is_attached(t.target)
				})
				.map(|t| t.target);
			let target = latched.unwrap_or_else(|| hit(doc));
			doc.input.wheel_ticks = Some(Ticks { target, pos: wheel.pos, mods: wheel.mods, at: now });
			target
		},
		(ScrollPhase::Began, _) => {
			doc.input.wheel_ticks = None;
			let hit = hit(doc);
			*doc.input.wheel_target.insert(hit)
		},
		_ => {
			doc.input.wheel_ticks = None;
			let latched = doc.input.wheel_target.filter(|&n| doc.contains(n));
			if matches!(wheel.momentum, ScrollPhase::Ended | ScrollPhase::Canceled) {
				doc.input.wheel_target = None;
			}
			latched.unwrap_or_else(|| hit(doc))
		},
	}
}

/// Wheel at the point `hit` tests: updates hover with its pointer hit
/// (unless the scroll goes on under a still pointer, see
/// [`InputTuning::hover_hold_ms`](crate::InputTuning::hover_hold_ms)),
/// dispatches Wheel (bubbling) at the scroll's element ([`wheel_target`],
/// from its wheel hit), then scrolls unless a handler prevented it: by the
/// event's delta as the handlers left it. A redirected step keeps its
/// gesture from becoming a navigation swipe, as a prevented one does. `hit`
/// runs at most once, and not at all for a latched event under held hover.
pub(super) fn wheel(doc: &mut Document, hit: impl Fn(&Document) -> Hits, wheel: Wheel) -> bool {
	let still = doc.input.pointer == Some(wheel.pos);
	let held = still && doc.input.hover_held(doc.now).is_some();
	doc.input.pointer = Some(wheel.pos);
	doc.input.hover_until = Some(doc.now + doc.host.tuning.hover_hold_ms);
	let mut found = None;
	let mut hit_once = |doc: &Document| *found.get_or_insert_with(|| hit(doc));
	let mut ran = false;
	if !held {
		let p = PointerInput::at(wheel.pos, wheel.mods);
		let under = hit_once(doc).pointer;
		let under = pointer::target(doc, under);
		ran = pointer::hover(doc, under, &p);
		pointer::update_cursor(doc, wheel.pos);
	}
	let target = wheel_target(doc, &wheel, |doc| {
		let hit = hit_once(doc).wheel;
		hit.and_then(|node| element_of(doc, node))
			.unwrap_or_else(|| doc.root())
	});
	if wheel.precise {
		wheel_smooth::cancel_path(doc, target);
	}
	ran |= swipe::two_fingers(doc, &wheel);
	if swipe::track(doc, &wheel) {
		return true;
	}
	let mut event = wheel.event(target);
	ran |= dispatch(doc, &mut event);
	if event.is_prevented() {
		swipe::refuse(doc);
		return true;
	}
	if !doc.contains(target) {
		return ran;
	}
	if event.delta != wheel.delta {
		swipe::refuse(doc);
		let redirected = Wheel { delta: event.delta, ..wheel };
		let scrolled = scroll_default(doc, target, &redirected).0;
		if scrolled {
			select::follow_scroll(doc);
		}
		return scrolled || ran;
	}
	let (scrolled, rest) = scroll_default(doc, target, &wheel);
	if scrolled {
		select::follow_scroll(doc);
	}
	ran |= swipe::offer(doc, target, &wheel, rest);
	scrolled || ran
}

/// Dispatches `wheel` at `target`, then scrolls unless a handler prevented
/// it, wherever the pointer is: no hit test, hover or navigation swipe
/// ([`wheel`] has them). Returns whether a handler ran or a box moved.
pub(super) fn send(doc: &mut Document, target: NodeId, wheel: &Wheel) -> bool {
	let mut event = wheel.event(target);
	let ran = dispatch(doc, &mut event);
	if event.is_prevented() || !doc.contains(target) {
		return ran;
	}
	let (scrolled, _) = scroll_default(doc, target, &Wheel { delta: event.delta, ..*wheel });
	if scrolled {
		select::follow_scroll(doc);
	}
	scrolled || ran
}

/// Keeps recently scrolled boxes repainting while their overlay scrollbar
/// fades; returns whether any still fades.
pub(super) fn tick(doc: &mut Document) -> bool {
	let now = doc.now;
	let bars = doc.host.scrollbars;
	let shown = bars.hold_ms + bars.fade_ms;
	let mut scrolling = std::mem::take(&mut doc.input.scrolling);
	scrolling.retain(|node| {
		if !doc.contains(*node) {
			return false;
		}
		doc.flag_scroll_paint(*node);
		now - doc.node(*node).input.last_scroll < shown
	});
	let fading = !scrolling.is_empty();
	doc.input.scrolling = scrolling;
	fading
}
