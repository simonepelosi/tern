//! Retargetable analytic springs and lifecycle-owned choreography callbacks.

use std::{
	cell::{Cell, RefCell},
	rc::Rc,
};

use stencil_ui::{
	Document, NodeId,
	anim::{AnimId, Fill},
	css::TimingFunction,
};

use super::{Keyframe, Spring, fling::SpringParams, timing};

/// A scalar spring track. Positions may be progress or CSS pixels; velocity
/// uses the same units per second. Keep the returned [`SpringRun`] to retarget.
#[derive(Clone, Copy, Debug)]
pub struct SpringAnimation {
	/// Physical constants, shared with gesture-release springs.
	pub params:   SpringParams,
	/// Perceptual duration in seconds (distinct from physical settling).
	pub duration: f64,
	/// Initial position and velocity.
	pub state:    Spring,
	/// Destination.
	pub target:   f64,
}

impl SpringAnimation {
	/// A 0→1 spring using modern `SwiftUI` duration/bounce parameters.
	/// Negative bounce uses ζ = 1/(1+b); see [`SpringParams::from_duration`].
	pub fn new(duration: f64, bounce: f64) -> Self {
		Self {
			params: SpringParams::from_duration(duration, bounce),
			duration,
			state: Spring::at(0.0),
			target: 1.0,
		}
	}

	/// Smooth: duration .5 s, bounce 0.
	pub fn smooth() -> Self {
		Self::new(0.5, 0.0)
	}

	/// Snappy: duration .5 s, bounce .15.
	pub fn snappy() -> Self {
		Self::new(0.5, 0.15)
	}

	/// Bouncy: duration .5 s, bounce .3.
	pub fn bouncy() -> Self {
		Self::new(0.5, 0.3)
	}

	/// Modern interactive: duration .15 s, bounce .15 (not legacy ζ .86).
	pub fn interactive() -> Self {
		Self::new(0.15, 0.15)
	}

	/// Starts from a retained state, including a gesture's release velocity.
	#[must_use]
	pub const fn from_state(mut self, state: Spring, target: f64) -> Self {
		self.state = state;
		self.target = target;
		self
	}

	/// The live analytic state at `seconds` after this track started.
	pub fn sample(self, seconds: f64) -> Spring {
		let (x, v) = self
			.params
			.eval(self.state.x - self.target, self.state.v, seconds.max(0.0));
		Spring { x: self.target + x, v }
	}

	/// Settling time in seconds: < .0015 units off the target and < .02
	/// units/s from then on ([`SpringParams::rest_time`]). No arbitrary
	/// timeout snap.
	pub fn settling_duration(self) -> f64 {
		self
			.params
			.rest_time(self.state.x - self.target, self.state.v, 0.0015, 0.02)
	}

	pub(super) fn frames(
		self,
		seconds: f64,
		mut at: impl FnMut(f64, f64, f64) -> Keyframe,
	) -> Vec<Keyframe> {
		if seconds == 0.0 {
			return vec![at(self.target, 0.0, self.settling_duration())];
		}
		// Very slow or very lightly damped tracks still settle honestly, but
		// do not allocate an unbounded keyframe list.
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "bounded sample count"
		)]
		let count = (seconds * 120.0).ceil().clamp(1.0, 4096.0) as u32;
		let mut frames = Vec::with_capacity(count as usize + 1);
		for i in 0..count {
			let t = seconds * f64::from(i) / f64::from(count);
			let s = self.sample(t);
			frames.push(at(s.x, s.v, t));
		}
		frames.push(at(self.target, 0.0, seconds));
		frames
	}
}

type Callback = Box<dyn FnOnce(&mut Document)>;

/// Independent choreography milestones, each called at most once.
///
/// Perceptual
/// completion runs first even if one long frame crosses both milestones.
/// Cancellation and node removal drop pending callbacks, never call them.
#[derive(Default)]
pub struct SpringCallbacks {
	perceptual: Option<Callback>,
	settled:    Option<Callback>,
}

impl SpringCallbacks {
	/// Starts the next independent beat at the spring's perceptual duration.
	#[must_use]
	pub fn perceptual(mut self, callback: impl FnOnce(&mut Document) + 'static) -> Self {
		self.perceptual = Some(Box::new(callback));
		self
	}

	/// Runs once the position and velocity have settled.
	#[must_use]
	pub fn settled(mut self, callback: impl FnOnce(&mut Document) + 'static) -> Self {
		self.settled = Some(Box::new(callback));
		self
	}
}

/// A running scalar or multi-part morph.
///
/// Explicitly cancel before replacing a
/// track; dropping the handle leaves the animation running, like [`AnimId`].
/// All milestones use node-owned WAAPI clocks and the existing document-time
/// callback queue: no wall-clock timers, detached callbacks, or polling loops.
pub struct SpringRun {
	pub(super) animations: Vec<AnimId>,
	marker:                Option<AnimId>,
	active:                Option<Rc<Cell<bool>>>,
	track:                 SpringAnimation,
	seconds:               f64,
}

impl SpringRun {
	/// Main animation, for inspection. Use this handle's `cancel`/`retarget`
	/// rather than canceling one member of a multi-part track individually.
	pub fn animation(&self) -> AnimId {
		self.animations[0]
	}

	/// The track's full settling duration (milliseconds).
	pub fn duration_ms(&self) -> f64 {
		self.seconds * 1000.0
	}

	/// Whether the main track is still running or paused in the document.
	/// False after cancellation, node removal, or natural completion.
	pub fn is_active(&self, doc: &Document) -> bool {
		matches!(
			doc.anim_state(self.animation()),
			Some(stencil_ui::anim::AnimPlayState::Running | stencil_ui::anim::AnimPlayState::Paused)
		)
	}

	/// Current position and velocity; retargeting takes this state before
	/// removing the old animations, so neither quantity resets.
	pub fn sample(&self, doc: &Document) -> Spring {
		let seconds = doc
			.anim_current_time(self.animation())
			.unwrap_or_else(|| self.duration_ms())
			/ 1000.0;
		if seconds >= self.seconds {
			Spring::at(self.track.target)
		} else {
			self.track.sample(seconds)
		}
	}

	/// Cancels every part and both callbacks, including callbacks already
	/// queued in this frame. The underlying authored style is revealed.
	pub fn cancel(&mut self, doc: &mut Document) {
		if let Some(active) = &self.active {
			active.set(false);
		}
		for id in &self.animations {
			doc.anim_cancel(*id);
		}
		if let Some(id) = self.marker.take() {
			doc.anim_cancel(id);
		}
	}

	/// Replaces a scalar track without a position/velocity discontinuity.
	/// `next.target` and parameters are honored; its initial state is replaced
	/// by the live state. Frame mapping must use the same position units.
	pub fn retarget(
		&mut self,
		doc: &mut Document,
		node: NodeId,
		next: SpringAnimation,
		fill: Fill,
		frame_at: impl FnMut(f64, f64, f64) -> Keyframe,
		callbacks: SpringCallbacks,
	) {
		let state = self.sample(doc);
		self.cancel(doc);
		*self = next
			.from_state(state, next.target)
			.run(doc, node, fill, frame_at, callbacks);
	}
}

impl SpringAnimation {
	/// Animates a scalar spring and attaches lifecycle-safe choreography.
	///
	/// ```ignore
	/// use stencil_kit::motion::{Keyframe, SpringAnimation, SpringCallbacks};
	/// use stencil_ui::{anim::Fill, css::{Property, Transform}};
	/// let run = SpringAnimation::snappy().run(doc, card, Fill::Both,
	///     |x, _, _| Keyframe::new().set(Property::Transform, Transform::translate_y(24.0 * (1.0 - x))),
	///     SpringCallbacks::default().perceptual(|doc| ...).settled(|doc| ...));
	/// // Store `run`; run.retarget(...) inherits its current position and velocity.
	/// ```
	pub fn run(
		self,
		doc: &mut Document,
		node: NodeId,
		fill: Fill,
		frame_at: impl FnMut(f64, f64, f64) -> Keyframe,
		callbacks: SpringCallbacks,
	) -> SpringRun {
		let seconds = self.settling_duration();
		let keys = self.frames(seconds, frame_at);
		let animation =
			doc.animate(node, keys, timing(seconds * 1000.0, TimingFunction::Linear, fill));
		attach(doc, node, vec![animation], self, seconds, callbacks)
	}
}

pub(super) fn attach(
	doc: &mut Document,
	node: NodeId,
	animations: Vec<AnimId>,
	track: SpringAnimation,
	seconds: f64,
	callbacks: SpringCallbacks,
) -> SpringRun {
	let mut cancellation = None;
	let mut marker = None;
	if callbacks.perceptual.is_some() || callbacks.settled.is_some() {
		let active = Rc::new(Cell::new(true));
		cancellation = Some(active.clone());
		let callbacks = Rc::new(RefCell::new(callbacks));
		if callbacks.borrow().perceptual.is_some() && seconds > track.duration {
			// An empty effect is a document-time timer owned by the same node.
			let id = doc.animate(
				node,
				Vec::new(),
				timing(track.duration * 1000.0, TimingFunction::Linear, Fill::None),
			);
			marker = Some(id);
			let (active, callbacks) = (active.clone(), callbacks.clone());
			doc.on_finish(id, move |doc| {
				if active.get() && doc.contains(node) {
					let callback = callbacks.borrow_mut().perceptual.take();
					if let Some(callback) = callback {
						callback(doc);
					}
				}
			});
		}
		let (active, callbacks) = (active, callbacks);
		doc.on_finish(animations[0], move |doc| {
			if !active.get() || !doc.contains(node) {
				return;
			}
			let callback = callbacks.borrow_mut().perceptual.take();
			if let Some(callback) = callback {
				callback(doc);
			}
			// The first callback can remove the node or cancel/retarget the run.
			if !active.get() || !doc.contains(node) {
				return;
			}
			let callback = callbacks.borrow_mut().settled.take();
			if let Some(callback) = callback {
				callback(doc);
			}
		});
	}
	SpringRun { animations, marker, active: cancellation, track, seconds }
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Tag, css::Property};

	use super::*;

	fn fixture() -> (Document, NodeId) {
		let mut doc = Document::new();
		let node = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, node);
		(doc, node)
	}

	fn frame(x: f64, _: f64, _: f64) -> Keyframe {
		Keyframe::new().set(Property::Opacity, x)
	}

	fn callbacks(events: &Rc<RefCell<Vec<&'static str>>>) -> SpringCallbacks {
		let (p, s) = (Rc::clone(events), Rc::clone(events));
		SpringCallbacks::default()
			.perceptual(move |_| p.borrow_mut().push("perceptual"))
			.settled(move |_| s.borrow_mut().push("settled"))
	}

	fn tick(doc: &mut Document, ms: f64) {
		doc.update(ms);
		doc.run_callbacks();
	}

	#[test]
	fn milestones_are_ordered_and_exactly_once_even_after_a_long_frame() {
		let (mut doc, node) = fixture();
		let events = Rc::new(RefCell::new(Vec::new()));
		let run =
			SpringAnimation::snappy().run(&mut doc, node, Fill::None, frame, callbacks(&events));
		tick(&mut doc, 500.0);
		assert_eq!(*events.borrow(), ["perceptual"]);
		tick(&mut doc, run.duration_ms() + 1.0);
		tick(&mut doc, run.duration_ms() + 1000.0);
		assert_eq!(*events.borrow(), ["perceptual", "settled"]);
		assert!(!doc.has_callbacks());

		let (mut doc, node) = fixture();
		let events = Rc::new(RefCell::new(Vec::new()));
		let run =
			SpringAnimation::snappy().run(&mut doc, node, Fill::None, frame, callbacks(&events));
		tick(&mut doc, run.duration_ms() + 1.0);
		assert_eq!(*events.borrow(), ["perceptual", "settled"]);
	}

	#[test]
	fn cancellation_and_removal_suppress_queued_callbacks() {
		for remove in [false, true] {
			let (mut doc, node) = fixture();
			let events = Rc::new(RefCell::new(Vec::new()));
			let mut run =
				SpringAnimation::snappy().run(&mut doc, node, Fill::Both, frame, callbacks(&events));
			// Queue completion before cancellation: guards must also cover
			// callbacks no longer stored in the animation's live effects.
			doc.update(run.duration_ms() + 1.0);
			if remove {
				doc.remove(node);
			} else {
				run.cancel(&mut doc);
			}
			doc.run_callbacks();
			assert!(events.borrow().is_empty());
			assert!(!doc.has_callbacks());
		}
	}

	#[test]
	fn perceptual_callback_can_cancel_settle_in_the_same_frame() {
		let (mut doc, node) = fixture();
		let events = Rc::new(RefCell::new(Vec::new()));
		let slot: Rc<RefCell<Option<SpringRun>>> = Rc::default();
		let (p, p_run) = (Rc::clone(&events), Rc::clone(&slot));
		let callbacks = callbacks(&events).perceptual(move |doc| {
			p.borrow_mut().push("perceptual");
			if let Some(mut run) = p_run.borrow_mut().take() {
				run.cancel(doc);
			}
		});
		let run = SpringAnimation::snappy().run(&mut doc, node, Fill::Both, frame, callbacks);
		let end = run.duration_ms() + 1.0;
		*slot.borrow_mut() = Some(run);
		tick(&mut doc, end);
		assert_eq!(*events.borrow(), ["perceptual"]);
		assert!(!doc.has_callbacks());
	}

	#[test]
	fn retarget_preserves_live_position_and_velocity() {
		let (mut doc, node) = fixture();
		let events = Rc::new(RefCell::new(Vec::new()));
		let mut run =
			SpringAnimation::snappy().run(&mut doc, node, Fill::Both, frame, callbacks(&events));
		tick(&mut doc, 140.0);
		let before = run.sample(&doc);
		assert!(before.v > 0.0);
		run.retarget(
			&mut doc,
			node,
			SpringAnimation::smooth().from_state(Spring::at(0.0), 0.0),
			Fill::Both,
			frame,
			SpringCallbacks::default(),
		);
		let after = run.sample(&doc);
		assert!((after.x - before.x).abs() < 1e-12);
		assert!((after.v - before.v).abs() < 1e-12);
		tick(&mut doc, 3000.0);
		assert!(events.borrow().is_empty(), "old milestones must not fire after retarget");
	}

	#[test]
	fn negative_bounce_is_overdamped_and_settle_is_a_future_bound() {
		let track = SpringAnimation::new(0.5, -0.5);
		let expected = SpringParams::from_response(0.5, 2.0);
		assert_eq!(track.params, expected);
		let t = track.settling_duration();
		for i in 0..120 {
			let s = track.sample(t + f64::from(i) / 120.0);
			assert!((s.x - 1.0).abs() <= 0.0015);
			assert!(s.v.abs() <= 0.02);
		}
	}
}
