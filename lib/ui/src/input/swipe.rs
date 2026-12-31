//! Navigation swipes ([`EventKind::Swipe`]), synthesized from trackpad
//! scrolls like Safari's back/forward swipe.
//!
//! A phased (precise) scroll gesture is watched until the fingers traveled
//! [`SwipeTuning::decide`]. If that travel is mostly horizontal, no `Wheel`
//! handler prevented the gesture, no scroll container took its horizontal
//! delta or stopped it with a non-`auto` `overscroll-behavior` (on the x
//! axis, or on y while the step moved along y) and the root element's
//! `overscroll-behavior-x` is `auto` (it stands for the viewport's, which
//! Chrome's history swipe checks), the element under the pointer is offered
//! a `Swipe` `Began` (progress 0). A handler that
//! prevents it claims the gesture: from then on the gesture's scroll events
//! neither dispatch `Wheel` nor scroll, but report `Changed` with the
//! progress `travel / distance` (clamped to `0..=1`, travel counted
//! from the gesture's start in the swipe's direction), and the fingers
//! lifting ends it `Ended` — navigate — when the progress reached
//! [`SwipeTuning::commit`] without a flick back, or the last step flicked on
//! by at least [`SwipeTuning::flick`] past [`SwipeTuning::flick_progress`];
//! otherwise `Canceled`
//! (spring back). The momentum that follows a claimed gesture is swallowed.
//! An unclaimed gesture stays a scroll to its end.
//!
//! Three fingers moving together on the trackpad ([`fingers`]) are judged
//! after [`SwipeTuning::fingers_decide`] of travel, in whichever of the four
//! directions they clearly lean ([`SwipeTuning::fingers_lean`]; leaning
//! neither way, they are no
//! swipe) and whatever scrolls under them (three fingers never scroll): the
//! element under the pointer is offered a `Began`, and a claimed swipe
//! reports its travel along its direction as progress and commits or
//! springs back by the same rules. Three touches two fingers scroll during
//! (a phased precise scroll gesture that moved and has not ended) are no
//! swipe for as long as they stay down ([`two_fingers`]): a palm or a
//! resting finger beside the scrolling ones makes the third touch, so
//! touches landing mid-scroll are never judged, a scroll starting under
//! touches being judged drops them, and one starting under a claimed swipe
//! ends it `Canceled`. Discrete swipes (three-finger `swipeWithEvent:`) are
//! a lone `Ended` with progress 1, except the one AppKit may send after a
//! claimed three-finger swipe, which is swallowed, and any while two fingers
//! scroll; a handler acting on one may claim it by preventing it
//! ([`InputState::swipe_claimed`](super::InputState::swipe_claimed)). With
//! [`HostPrefs::finger_swipes`](crate::HostPrefs::finger_swipes)
//! off neither kind is offered. The distances are the document's
//! [`SwipeTuning`] (its host config's).
//! Scroll-made swipes are [`SwipeKind::Scroll`], the others
//! [`SwipeKind::Fingers`].
//!
//! A claimed swipe of either kind always ends at its claimant, `Ended` or
//! `Canceled`, even when its end never arrives: momentum without the
//! fingers' end ends a two-finger one as their lift would have; a new
//! gesture of its kind, a mouse wheel (or any imprecise scroll) during a
//! two-finger one, or the window losing key focus cancels it.
//!
//! A claimed swipe's later phases go to the element it was offered at; once a
//! handler removed or detached that element mid-gesture they go to the
//! element whose handler claimed it, so the claimant still sees every step
//! and the end.

use super::{
	Event, EventKind, ScrollPhase, SwipeDirection, SwipeKind,
	dispatch::dispatch,
	scroll::{self, Wheel},
	snap,
};
use crate::{Document, NodeId, SwipeTuning, css::Keyword, gfx::Vec2};

/// What the current trackpad scroll gesture is to swipes.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Track {
	/// No phased gesture, or one that stays a scroll.
	#[default]
	Idle,
	/// A gesture not yet judged: its travel so far, and whether a scroll
	/// container took some of its horizontal delta.
	Watching {
		/// Summed deltas.
		travel: Vec2,
		/// Horizontal delta was taken or contained.
		taken:  bool,
	},
	/// A claimed swipe.
	Claimed {
		/// The element it was offered at.
		target:    NodeId,
		/// The element whose handler claimed it.
		claimant:  NodeId,
		/// The way the fingers move.
		direction: SwipeDirection,
		/// Horizontal travel since the gesture began (delta convention).
		travel:    f32,
		/// The last horizontal step (delta convention).
		last:      f32,
	},
	/// A claimed swipe ended: its momentum is swallowed.
	Coasting,
}

/// What the three fingers on the trackpad are to swipes.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Fingers {
	/// No three-finger gesture, or one nobody claimed.
	#[default]
	Idle,
	/// Moving, not yet judged: travel since they landed (finger convention:
	/// positive right / down).
	Watching {
		/// Summed travel.
		travel: Vec2,
	},
	/// Touches two fingers scrolled during (a palm or a resting finger
	/// beside them): no swipe until they lift.
	Scrolled,
	/// A claimed swipe.
	Claimed {
		/// The element it was offered at.
		target:    NodeId,
		/// The element whose handler claimed it.
		claimant:  NodeId,
		/// The way the fingers move.
		direction: SwipeDirection,
		/// Travel along `direction` since the gesture began.
		travel:    f32,
		/// The last step along `direction`.
		last:      f32,
	},
	/// A claimed swipe ended: the discrete swipe AppKit may send for the
	/// same fingers is swallowed.
	Ended,
}

/// A `Swipe` of `kind` and `phase` at `target` with `progress`.
const fn event(
	kind: SwipeKind,
	target: NodeId,
	pos: Vec2,
	direction: SwipeDirection,
	phase: ScrollPhase,
	progress: f32,
) -> Event {
	let mut event = Event::new(EventKind::Swipe, target);
	event.x = pos.x;
	event.y = pos.y;
	event.swipe = Some(direction);
	event.swipe_kind = kind;
	event.phase = phase;
	event.progress = progress;
	event
}

/// Where a step of a swipe offered at `target` and claimed by `claimant`
/// goes: `target` while it is attached, else the claimant (a handler
/// removed or detached the element under the fingers mid-gesture); `None`
/// once the claimant is gone too.
fn route(doc: &Document, target: NodeId, claimant: NodeId) -> Option<NodeId> {
	if doc.is_attached(target) {
		Some(target)
	} else {
		doc.contains(claimant).then_some(claimant)
	}
}

/// Dispatches `swipe` along [`route`]; whether a handler ran.
fn deliver(doc: &mut Document, claimant: NodeId, mut swipe: Event) -> bool {
	let Some(target) = route(doc, swipe.target, claimant) else {
		return false;
	};
	swipe.target = target;
	swipe.current = target;
	dispatch(doc, &mut swipe)
}

/// How far `travel` (delta convention) went in `direction`, as progress.
fn progress(s: SwipeTuning, direction: SwipeDirection, travel: f32) -> f32 {
	let along = if direction == SwipeDirection::Right {
		-travel
	} else {
		travel
	};
	(along / s.distance).clamp(0.0, 1.0)
}

/// Finger travel `delta` (finger convention: positive right / down) along
/// `direction`.
const fn along(direction: SwipeDirection, delta: Vec2) -> f32 {
	match direction {
		SwipeDirection::Right => delta.x,
		SwipeDirection::Left => -delta.x,
		SwipeDirection::Down => delta.y,
		SwipeDirection::Up => -delta.y,
	}
}

/// Whether lifting the fingers commits a claimed swipe at progress `now`
/// whose last step along its direction was `last`: past
/// [`SwipeTuning::commit`] without a flick back, or flicked on past
/// [`SwipeTuning::flick_progress`].
fn commits(s: SwipeTuning, now: f32, last: f32) -> bool {
	(last >= s.flick && now >= s.flick_progress) || (now >= s.commit && last > -s.flick)
}

/// How lifting the fingers ends a claimed two-finger swipe in `direction`
/// at progress `now` whose last horizontal step (delta convention) was
/// `last`: `Ended` when it [`commits`], else `Canceled`.
fn lift(s: SwipeTuning, direction: SwipeDirection, now: f32, last: f32) -> ScrollPhase {
	// `last` in the swipe's direction.
	let along = if direction == SwipeDirection::Right {
		-last
	} else {
		last
	};
	if commits(s, now, along) {
		ScrollPhase::Ended
	} else {
		ScrollPhase::Canceled
	}
}

/// A claimed two-finger swipe ended: scrolling before the claim may await
/// its end to snap, and the momentum that follows is swallowed.
fn coast(doc: &mut Document) {
	if let Some(latch) = doc.input.latch.filter(|&n| doc.contains(n)) {
		snap::set_wait(doc, &[latch], Some(0.0), false);
	}
	doc.input.swipe = Track::Coasting;
}

/// Ends two-finger swipe state `state` with `Canceled` at `pos` when it is a
/// claimed swipe (the gesture will not end it: a new one began, a mouse
/// wheel turned, the window lost focus); whether a handler ran.
fn cancel_scroll(doc: &mut Document, state: Track, pos: Vec2) -> bool {
	let Track::Claimed { target, claimant, direction, travel, .. } = state else {
		return false;
	};
	let now = progress(doc.host.tuning.swipe, direction, travel);
	let end = event(SwipeKind::Scroll, target, pos, direction, ScrollPhase::Canceled, now);
	deliver(doc, claimant, end)
}

/// Whether two fingers scroll on the trackpad after `wheel`, given whether
/// they did before (`was`): a phased precise gesture that moved (fingers
/// merely touching down are no scroll) and has not ended.
const fn scrolling(was: bool, wheel: &Wheel) -> bool {
	let moved = wheel.delta.x != 0.0 || wheel.delta.y != 0.0;
	wheel.precise
		&& match wheel.phase {
			ScrollPhase::Began => moved,
			ScrollPhase::Changed => was || moved,
			_ => false,
		}
}

/// Before `Wheel` dispatch: notes whether two fingers scroll on the trackpad
/// after `wheel`. While they do, the three touches on it are the scrolling
/// fingers and a palm or resting finger beside them, never a swipe: touches
/// still being judged are dropped ([`Fingers::Scrolled`]) and a swipe they
/// claimed ends `Canceled`. Returns whether a handler ran.
pub(super) fn two_fingers(doc: &mut Document, wheel: &Wheel) -> bool {
	doc.input.two_fingers = scrolling(doc.input.two_fingers, wheel);
	if !doc.input.two_fingers {
		return false;
	}
	let state = doc.input.fingers;
	match state {
		Fingers::Watching { .. } | Fingers::Claimed { .. } => {
			doc.input.fingers = Fingers::Scrolled;
			cancel_fingers(doc, state, wheel.pos)
		},
		Fingers::Idle | Fingers::Scrolled | Fingers::Ended => false,
	}
}

/// Before `Wheel` dispatch, after [`two_fingers`]: follows the gesture's
/// phases, and routes the events of a claimed swipe (reporting its progress
/// and end) and the momentum after one. A claimed swipe always ends:
/// momentum without the fingers' end ends it as their lift would have, and
/// a new gesture or a mouse wheel before its end cancels it. Returns true
/// when the event belongs to the swipe and is not a scroll.
pub(super) fn track(doc: &mut Document, wheel: &Wheel) -> bool {
	let s = doc.host.tuning.swipe;
	let mouse = wheel.phase == ScrollPhase::None && wheel.momentum == ScrollPhase::None;
	if mouse || !wheel.precise {
		let state = std::mem::replace(&mut doc.input.swipe, Track::Idle);
		cancel_scroll(doc, state, wheel.pos);
		return false;
	}
	if wheel.phase == ScrollPhase::Began {
		let state = std::mem::replace(&mut doc.input.swipe, Track::Watching {
			travel: Vec2::ZERO,
			taken:  false,
		});
		cancel_scroll(doc, state, wheel.pos);
		return false;
	}
	match doc.input.swipe {
		Track::Coasting if wheel.phase == ScrollPhase::None => {
			if matches!(wheel.momentum, ScrollPhase::Ended | ScrollPhase::Canceled) {
				doc.input.swipe = Track::Idle;
			}
			true
		},
		Track::Claimed { target, claimant, direction, travel, last }
			if wheel.phase != ScrollPhase::None =>
		{
			let dx = wheel.delta[0];
			let travel = travel + dx;
			let last = if dx == 0.0 { last } else { dx };
			let now = progress(s, direction, travel);
			let phase = match wheel.phase {
				ScrollPhase::Ended => lift(s, direction, now, last),
				ScrollPhase::Canceled => ScrollPhase::Canceled,
				_ => ScrollPhase::Changed,
			};
			if phase == ScrollPhase::Changed {
				doc.input.swipe = Track::Claimed { target, claimant, direction, travel, last };
			} else {
				coast(doc);
			}
			let step = event(SwipeKind::Scroll, target, wheel.pos, direction, phase, now);
			deliver(doc, claimant, step);
			true
		},
		Track::Claimed { target, claimant, direction, travel, last } => {
			// Momentum, the fingers' end never seen: they lifted.
			let now = progress(s, direction, travel);
			coast(doc);
			if matches!(wheel.momentum, ScrollPhase::Ended | ScrollPhase::Canceled) {
				doc.input.swipe = Track::Idle;
			}
			let phase = lift(s, direction, now, last);
			let end = event(SwipeKind::Scroll, target, wheel.pos, direction, phase, now);
			deliver(doc, claimant, end);
			true
		},
		Track::Coasting => {
			// A gesture phase after the coast: the swipe is over.
			doc.input.swipe = Track::Idle;
			false
		},
		Track::Watching { .. } | Track::Idle => {
			if matches!(wheel.phase, ScrollPhase::Ended | ScrollPhase::Canceled) {
				doc.input.swipe = Track::Idle;
			}
			false
		},
	}
}

/// Ends three-finger swipe state `state` with `Canceled` at `pos` when it is
/// a claimed swipe; whether a handler ran.
fn cancel_fingers(doc: &mut Document, state: Fingers, pos: Vec2) -> bool {
	let Fingers::Claimed { target, claimant, direction, travel, .. } = state else {
		return false;
	};
	let progress = (travel / doc.host.tuning.swipe.distance).clamp(0.0, 1.0);
	let end = event(SwipeKind::Fingers, target, pos, direction, ScrollPhase::Canceled, progress);
	deliver(doc, claimant, end)
}

/// The window lost key focus: the gestures under way may end elsewhere, so
/// a claimed swipe of either kind ends `Canceled` now (a two-finger one's
/// momentum is swallowed, as after any end), and two fingers no longer
/// count as scrolling. Returns whether a handler ran.
pub(super) fn blurred(doc: &mut Document) -> bool {
	doc.input.two_fingers = false;
	let pos = doc.input.pointer.unwrap_or_default();
	let scroll = doc.input.swipe;
	if matches!(scroll, Track::Claimed { .. }) {
		coast(doc);
	}
	let fingers = doc.input.fingers;
	if matches!(fingers, Fingers::Claimed { .. }) {
		doc.input.fingers = Fingers::Idle;
	}
	let ran = cancel_scroll(doc, scroll, pos);
	cancel_fingers(doc, fingers, pos) || ran
}

/// A `Wheel` handler prevented the event: the gesture stays with the app.
pub(super) const fn refuse(doc: &mut Document) {
	if matches!(doc.input.swipe, Track::Watching { .. }) {
		doc.input.swipe = Track::Idle;
	}
}

/// After the default scroll of a gesture step that left `rest` of its delta
/// untaken: once the gesture traveled [`SwipeTuning::decide`], offers a mostly
/// horizontal one whose horizontal delta nothing took as a `Swipe` `Began`
/// at `target`, claimed when prevented. Returns whether a handler ran.
pub(super) fn offer(doc: &mut Document, target: NodeId, wheel: &Wheel, rest: Vec2) -> bool {
	let Track::Watching { travel, taken } = doc.input.swipe else {
		return false;
	};
	if !matches!(wheel.phase, ScrollPhase::Began | ScrollPhase::Changed) {
		return false;
	}
	let travel = travel + wheel.delta;
	let taken = taken || rest.x != wheel.delta.x;
	if travel.length() < doc.host.tuning.swipe.decide {
		doc.input.swipe = Track::Watching { travel, taken };
		return false;
	}
	doc.input.swipe = Track::Idle;
	// Chrome's Mac history swipe needs the overscroll's behavior to
	// propagate x: `kNone` once a box cut the scroll chain, else the root's
	// (`HistorySwiper -onOverscrolled`, `InputHandler::ScrollUpdate`).
	let root_x = scroll::overscroll_behavior(doc, doc.root())[0];
	if taken || root_x != Keyword::Auto || travel[0].abs() <= travel[1].abs() {
		return false;
	}
	// Fingers moving right scroll toward the start (negative delta).
	let direction = if travel[0] < 0.0 {
		SwipeDirection::Right
	} else {
		SwipeDirection::Left
	};
	let mut began = event(SwipeKind::Scroll, target, wheel.pos, direction, ScrollPhase::Began, 0.0);
	let ran = dispatch(doc, &mut began);
	if began.is_prevented() {
		let claimant = began.prevented_by.unwrap_or(target);
		doc.input.swipe =
			Track::Claimed { target, claimant, direction, travel: travel[0], last: wheel.delta[0] };
	}
	ran
}

/// A discrete swipe of the fingers in `direction` at `pos` over `hit`: a
/// lone `Ended` with progress 1 (swallowed right after a claimed
/// three-finger swipe, which it repeats; ignored while two fingers scroll
/// or with [`HostPrefs::finger_swipes`](crate::HostPrefs::finger_swipes)
/// off).
pub(super) fn discrete(
	doc: &mut Document,
	hit: Option<NodeId>,
	pos: Vec2,
	direction: SwipeDirection,
) -> bool {
	if matches!(doc.input.fingers, Fingers::Ended) {
		doc.input.fingers = Fingers::Idle;
		return true;
	}
	if !doc.host.prefs.finger_swipes
		|| doc.input.two_fingers
		|| matches!(doc.input.fingers, Fingers::Scrolled)
	{
		return false;
	}
	let target = hit.unwrap_or_else(|| doc.root());
	let mut end = event(SwipeKind::Fingers, target, pos, direction, ScrollPhase::Ended, 1.0);
	end.discrete_swipe = true;
	let ran = dispatch(doc, &mut end);
	doc.input.swipe_claimed = end.is_prevented();
	ran
}

/// The way three fingers that traveled `[x, y]` (finger convention) swipe:
/// along the axis they traveled [`SwipeTuning::fingers_lean`] times as far
/// as across it; `None` when they lean neither way clearly.
const fn lean(s: SwipeTuning, Vec2 { x, y }: Vec2) -> Option<SwipeDirection> {
	let sideways = x.abs() >= s.fingers_lean * y.abs();
	let upright = y.abs() >= s.fingers_lean * x.abs();
	match (sideways, upright) {
		(true, _) if x < 0.0 => Some(SwipeDirection::Left),
		(true, _) => Some(SwipeDirection::Right),
		(_, true) if y < 0.0 => Some(SwipeDirection::Up),
		(_, true) => Some(SwipeDirection::Down),
		_ => None,
	}
}

/// A step of three fingers moving together on the trackpad (`delta`:
/// travel in points, positive right / down) at `pos` over `hit`: judged,
/// offered, then followed as a swipe (see the module docs). Returns whether
/// a handler ran.
pub(super) fn fingers(
	doc: &mut Document,
	hit: Option<NodeId>,
	pos: Vec2,
	delta: Vec2,
	phase: ScrollPhase,
) -> bool {
	let state = doc.input.fingers;
	let s = doc.host.tuning.swipe;
	let swipe = |target, direction, phase, progress| {
		event(SwipeKind::Fingers, target, pos, direction, phase, progress)
	};
	match (phase, state) {
		(ScrollPhase::Began, _) => {
			// Touches landing beside two scrolling fingers: a palm.
			doc.input.fingers = if doc.input.two_fingers {
				Fingers::Scrolled
			} else {
				Fingers::Watching { travel: Vec2::ZERO }
			};
			// Fingers landing again cancel a swipe that never saw its end.
			cancel_fingers(doc, state, pos)
		},
		(ScrollPhase::Changed, Fingers::Watching { travel }) => {
			if !doc.host.prefs.finger_swipes {
				doc.input.fingers = Fingers::Idle;
				return false;
			}
			let travel = travel + delta;
			if travel.length() < s.fingers_decide {
				doc.input.fingers = Fingers::Watching { travel };
				return false;
			}
			doc.input.fingers = Fingers::Idle;
			let Some(direction) = lean(s, travel) else {
				return false;
			};
			let target = hit.unwrap_or_else(|| doc.root());
			let mut began = swipe(target, direction, ScrollPhase::Began, 0.0);
			let ran = dispatch(doc, &mut began);
			if !began.is_prevented() {
				return ran;
			}
			let travel = along(direction, travel);
			let last = along(direction, delta);
			let claimant = began.prevented_by.unwrap_or(target);
			doc.input.fingers = Fingers::Claimed { target, claimant, direction, travel, last };
			let progress = (travel / s.distance).clamp(0.0, 1.0);
			deliver(doc, claimant, swipe(target, direction, ScrollPhase::Changed, progress));
			true
		},
		(ScrollPhase::Changed, Fingers::Claimed { target, claimant, direction, travel, last }) => {
			let step = along(direction, delta);
			let travel = travel + step;
			let last = if step == 0.0 { last } else { step };
			doc.input.fingers = Fingers::Claimed { target, claimant, direction, travel, last };
			let progress = (travel / s.distance).clamp(0.0, 1.0);
			deliver(doc, claimant, swipe(target, direction, ScrollPhase::Changed, progress))
		},
		(
			ScrollPhase::Ended | ScrollPhase::Canceled,
			Fingers::Claimed { target, claimant, direction, travel, last },
		) => {
			doc.input.fingers = Fingers::Ended;
			let progress = (travel / s.distance).clamp(0.0, 1.0);
			let end = if phase == ScrollPhase::Ended && commits(s, progress, last) {
				doc.input.swipe_claimed = true;
				ScrollPhase::Ended
			} else {
				ScrollPhase::Canceled
			};
			deliver(doc, claimant, swipe(target, direction, end, progress))
		},
		(ScrollPhase::Ended | ScrollPhase::Canceled, _) => {
			doc.input.fingers = Fingers::Idle;
			false
		},
		_ => false,
	}
}
