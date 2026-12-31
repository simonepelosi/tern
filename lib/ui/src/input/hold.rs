//! The hold: a finger held on an element declaring `-stencil-hold` presses
//! it in, as iOS presses in what a touch-and-hold opens a menu on. The
//! element is the press target's nearest inclusive ancestor declaring a
//! scale, unless one declaring `none` (holds nothing here or above) comes
//! first. A finger on text its long press selects presses nothing in: the
//! word stays put under it.
//!
//! The element's `scale` eases toward the declared number over the long
//! press ([`crate::InputTuning::long_press_ms`]), reaching it as the long
//! press fires. A handler taking the long press (stopping or preventing its
//! secondary `PointerDown`, as it opens its menu) pops it back on a bouncy
//! spring; a finger lifting first, a pan or pinch taking the touch, a
//! handler keeping the press let it go on a smooth one. A long press nothing
//! took leaves it pressed until the finger lifts. The ease starts slow, so a
//! tap or the start of a pan barely moves it. Reduced motion drops the bounce.
//! It presses in about the center of its part on screen, so a turn taller than
//! the screen stays under the finger instead of sliding toward a center out of
//! sight.
//!
//! The press-in is a [`Document::animate`] effect on `scale`, composited over
//! the element's own transitions and animations: it leaves the element's own
//! `scale` (the rest it presses in from and lets go to), so a lift the
//! element's CSS starts as its menu opens (`scale: 1.02`) is where the pop
//! lands. [`sync`] follows the touch after every input event and timer;
//! [`fired`] answers the long press.

use crate::{
	Document, NodeId,
	anim::{AnimId, Fill, Keyframe, Timing},
	css::{Keyword, Length, Position, Property, TimingFunction, Transform, Value},
	gfx,
	input::touch,
};

/// The press-in's ease toward its depth: a slow start, steady through the
/// middle, settling as the long press fires.
const PRESS: TimingFunction = TimingFunction::CubicBezier(0.35, 0.0, 0.25, 1.0);
/// Letting go of a long press a handler took: the release pushes back as its
/// menu arrives.
const POP: Release = Release { duration: 0.4, bounce: 0.35 };
/// Letting go any other way.
const LET_GO: Release = Release { duration: 0.3, bounce: 0.0 };

/// The spring a press-in lets go on: perceptual duration (s) and bounce.
#[derive(Clone, Copy, Debug)]
struct Release {
	duration: f32,
	bounce:   f32,
}

/// The hold's state ([`super::InputState`]).
#[derive(Clone, Copy, Debug)]
pub(super) enum Hold {
	/// Nothing pressed in; the last release, while it may still run.
	Idle(Option<Run>),
	/// A long press is pending on an element with no hold.
	Bare,
	/// Pressing in toward the long press.
	Pressing(Run),
	/// The long press fired and nothing took it: pressed until the lift.
	Kept(Run),
}

impl Default for Hold {
	fn default() -> Self {
		Self::Idle(None)
	}
}

/// One `scale` animation of the hold: a press-in or a release. An end at the
/// element's own `scale` counts as 1.
#[derive(Clone, Copy, Debug)]
pub(super) struct Run {
	node:   NodeId,
	anim:   AnimId,
	from:   f32,
	to:     f32,
	/// Document time it started (ms).
	start:  f64,
	/// Its duration (ms).
	ms:     f64,
	easing: TimingFunction,
	/// Where it presses in about; the release keeps the press's.
	origin: Option<Origin>,
}

/// A `transform-origin` as percentages of the element's border box.
#[derive(Clone, Copy, Debug)]
struct Origin {
	x: f32,
	y: f32,
}

impl Origin {
	/// The center of `node`'s part on screen: inside the viewport and the
	/// nearest scroll container around it. `None` when none of it shows.
	fn shown(doc: &Document, node: NodeId) -> Option<Self> {
		let rect = doc.rect_now(node).raw();
		if rect.w <= 0.0 || rect.h <= 0.0 {
			return None;
		}
		let view = gfx::Rect::from_origin_size(gfx::Vec2::ZERO, doc.viewport);
		let clip = doc
			.inclusive_ancestors(node)
			.skip(1)
			.find(|&n| super::scroll::scroller(doc, n).is_some())
			.map_or(view, |n| doc.rect_now(n).raw().intersect(&view));
		let shown = rect.intersect(&clip);
		if shown.is_empty() {
			return None;
		}
		let c = shown.center();
		Some(Self { x: (c.x - rect.x) / rect.w * 100.0, y: (c.y - rect.y) / rect.h * 100.0 })
	}
}

impl Run {
	/// The scale it gives at document time `now`.
	fn at(&self, now: f64) -> f32 {
		let t = ((now - self.start) / self.ms).clamp(0.0, 1.0) as f32;
		self.from + (self.to - self.from) * self.easing.evaluate_in(t, (self.ms / 1000.0) as f32)
	}
}

/// Starts or lets go of the press-in to follow the touch: it runs while a
/// long press is pending on a press no handler kept, and once that is over
/// lets go, unless the long press fired ([`fired`]).
pub(super) fn sync(doc: &mut Document) {
	let pending = doc.input.touch.long_press_due().is_some()
		&& doc.input.press.is_some_and(|press| !press.claimed);
	match doc.input.hold {
		Hold::Idle(last) if pending => press(doc, last),
		Hold::Bare if !pending => doc.input.hold = Hold::default(),
		Hold::Pressing(run) if !pending => let_go(doc, run, LET_GO),
		Hold::Kept(run) if doc.input.press.is_none() => let_go(doc, run, LET_GO),
		_ => {},
	}
}

/// The long press fired and asked for the context menu: a hold a handler
/// `taken` pops back as its menu opens; one nothing took stays pressed until
/// the finger lifts.
pub(super) fn fired(doc: &mut Document, taken: bool) {
	if let Hold::Pressing(run) = doc.input.hold {
		if taken {
			let_go(doc, run, POP);
		} else {
			doc.input.hold = Hold::Kept(run);
		}
	}
}

/// What `node` declares: a scale to press it to, `Some(None)` for `none`,
/// `None` for `auto`.
#[expect(
	clippy::option_option,
	reason = "three states: `auto` (`None`), `none` (`Some(None)`) and a scale"
)]
fn depth(doc: &Document, node: NodeId) -> Option<Option<f32>> {
	match doc.node(node).style.computed.get(Property::StencilHold) {
		Value::Number(n) => Some(Some(*n)),
		Value::Keyword(Keyword::None) => Some(None),
		_ => None,
	}
}

/// Presses in the nearest element declaring a hold from the press target,
/// from where the release `last` has it when it is the same element.
fn press(doc: &mut Document, last: Option<Run>) {
	let (Some(press), Some(due)) = (doc.input.press, doc.input.touch.long_press_due()) else {
		return;
	};
	let found = (!touch::selects_word(doc, press.target, press.pos))
		.then(|| {
			doc.inclusive_ancestors(press.target)
				.find_map(|n| Some((n, depth(doc, n)?)))
		})
		.flatten();
	let Some((node, Some(to))) = found else {
		doc.input.hold = Hold::Bare;
		return;
	};
	let (from, origin) = match last {
		Some(run) if run.node == node => {
			doc.anim_cancel(run.anim);
			(Some(run.at(doc.now)), run.origin)
		},
		_ => (None, Origin::shown(doc, node)),
	};
	let ms = (due - doc.now).max(1.0);
	let run = start(doc, node, (from, Some(to)), origin, ms, PRESS, Fill::Forwards);
	doc.input.hold = Hold::Pressing(run);
}

/// Lets `run`'s element go back to rest from where `run` has it, on
/// `release` (without its bounce under reduced motion).
fn let_go(doc: &mut Document, run: Run, release: Release) {
	doc.input.hold = Hold::default();
	if !doc.contains(run.node) {
		return;
	}
	let from = run.at(doc.now);
	doc.anim_cancel(run.anim);
	let bounce = if doc.reduced_motion {
		0.0
	} else {
		release.bounce
	};
	let spring = TimingFunction::Spring { duration: release.duration, bounce };
	// A spring's perceptual duration is about half the time it takes to come
	// to rest.
	let ms = f64::from(release.duration) * 2000.0;
	let run = start(doc, run.node, (Some(from), None), run.origin, ms, spring, Fill::None);
	doc.input.hold = Hold::Idle(Some(run));
}

/// Animates `node`'s `scale` over `(from, to)`, `None` standing for its own,
/// about `origin` held still throughout (its own `transform-origin` without
/// one).
fn start(
	doc: &mut Document,
	node: NodeId,
	(from, to): (Option<f32>, Option<f32>),
	origin: Option<Origin>,
	ms: f64,
	easing: TimingFunction,
	fill: Fill,
) -> Run {
	// A property missing from an end keyframe animates from or to the
	// underlying value.
	let frames = [(0.0, from), (1.0, to)]
		.into_iter()
		.filter(|(_, scale)| scale.is_some() || origin.is_some())
		.map(|(offset, scale)| {
			let mut frame = Keyframe::new().at(offset);
			if let Some(s) = scale {
				frame = frame.set(Property::Scale, Transform::scale(s));
			}
			if let Some(o) = origin {
				let at = Position { x: Length::Percent(o.x), y: Length::Percent(o.y) };
				frame = frame.set(Property::TransformOrigin, Value::Position(at));
			}
			frame
		})
		.collect();
	let timing = Timing { duration: ms, easing, fill, ..Timing::default() };
	let anim = doc.animate(node, frames, timing);
	let (from, to) = (from.unwrap_or(1.0), to.unwrap_or(1.0));
	Run { node, anim, from, to, start: doc.now, ms, easing, origin }
}
