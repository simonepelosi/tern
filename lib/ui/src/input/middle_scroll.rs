//! Middle-button scrolling, the autoscroll of Windows and its browsers
//! ([`crate::HostCaps::middle_scroll`]): a middle press on something that
//! scrolls marks an origin, and the content then scrolls toward the pointer,
//! faster the farther it is from there. A click leaves it running until the
//! next press or key; held and moved, it ends with the release.
//!
//! Travel goes to the pressed element through the Wheel path, as the
//! momentum of a trackpad scroll does ([`super::kinetic`]): views that
//! scroll themselves (terminal grids, code views) see Wheel events, and the
//! scroll stays with the first box it moved. Virtual lists unmount the
//! pressed element as it scrolls away: the travel then goes to the box
//! around it that scrolls. Hover rests meanwhile and the cursor shows the way
//! it goes.

use super::{
	Cursor, InputEvent, Key, Modifiers, PointerButton, PointerType, ScrollPhase,
	scroll::{self, Wheel},
};
use crate::{Document, NodeId, gfx::Vec2};

/// How far (CSS px) along an axis the pointer rests on the origin (Chrome's
/// `kNoMiddleClickAutoscrollRadius`).
const REST: f32 = 15.0;

/// Speed (CSS px per ms) at 1 px from the origin, growing by [`GROWTH`]
/// (Chrome's middle-click fling).
const SPEED: f32 = 0.000_008;

/// The power of the distance the speed grows with.
const GROWTH: f32 = 2.2;

/// A middle-button scroll under way.
#[derive(Clone, Copy, Debug)]
pub(super) struct MiddleScroll {
	/// The element its Wheel events go to.
	target:            NodeId,
	/// The nearest box around it that scrolls, down before sideways: takes
	/// over once `target` leaves the document.
	scroller:          Option<NodeId>,
	/// The axes something there scrolls along.
	axes:              [bool; 2],
	/// Where it started (viewport CSS px).
	origin:            Vec2,
	/// Scroll velocity, CSS px per ms; zero while the pointer rests on the
	/// origin.
	velocity:          Vec2,
	/// The button that started it is still down.
	held:              bool,
	/// It scrolled with the button held: the release ends it.
	dragged:           bool,
	/// Document time (ms) of the last step, while it moves.
	last:              Option<f64>,
	/// Whether its momentum `Began` went out.
	began:             bool,
	/// The cursor shown for it wherever the pointer is.
	pub(super) cursor: Cursor,
}

impl MiddleScroll {
	/// The pointer went to `pos`.
	fn moved(&mut self, pos: Vec2) {
		let away = pos - self.origin;
		self.velocity = Vec2::from_array(std::array::from_fn(|axis| {
			let d = away[axis];
			if self.axes[axis] && d.abs() > REST {
				d.signum() * d.abs().powf(GROWTH) * SPEED
			} else {
				0.0
			}
		}));
		if self.velocity == Vec2::ZERO {
			self.last = None;
		} else {
			self.dragged |= self.held;
		}
		self.cursor = heading(self.velocity);
	}
}

/// The cursor of a scroll going along `velocity`.
fn heading(velocity: Vec2) -> Cursor {
	let [x, y] = [velocity.x, velocity.y];
	match (x < 0.0, x > 0.0, y < 0.0, y > 0.0) {
		(false, false, true, _) => Cursor::NResize,
		(false, false, _, true) => Cursor::SResize,
		(true, _, false, false) => Cursor::WResize,
		(_, true, false, false) => Cursor::EResize,
		(true, _, true, _) => Cursor::NwResize,
		(true, _, _, true) => Cursor::SwResize,
		(_, true, true, _) => Cursor::NeResize,
		(_, true, _, true) => Cursor::SeResize,
		_ => Cursor::AllScroll,
	}
}

impl Document {
	/// Starts a middle-button scroll of what is around `target`, from the
	/// pointer: its Wheel events go to `target` (to the scroll container
	/// around it once `target` is gone) until a press, a key or the release of
	/// a button held while scrolling ends it. `own` are the `[x, y]`
	/// axes a view scrolls itself along; the scroll containers around `target`
	/// add theirs.
	///
	/// An unprevented middle press does this by default. Views that prevent it
	/// or scroll by handling Wheel events call it from their `PointerDown` or
	/// `PointerUp` handler. Returns false, doing nothing, on hosts without the
	/// gesture ([`crate::HostCaps::middle_scroll`]) and where nothing scrolls.
	pub fn start_middle_scroll(&mut self, target: NodeId, own: [bool; 2]) -> bool {
		if !self.host.caps.middle_scroll {
			return false;
		}
		let Some(origin) = self.input.pointer else {
			return false;
		};
		let mut axes = own;
		let mut scrollers = [None; 2];
		for node in self.inclusive_ancestors(target) {
			let scrolls = self.user_scrollable(node);
			for axis in 0..2 {
				if scrolls[axis] {
					axes[axis] = true;
					scrollers[axis].get_or_insert(node);
				}
			}
		}
		if axes == [false; 2] {
			return false;
		}
		self.input.latch = None;
		self.input.middle_scroll = Some(MiddleScroll {
			target,
			scroller: scrollers[1].or(scrollers[0]),
			axes,
			origin,
			velocity: Vec2::ZERO,
			held: self.input.pressed() == Some(PointerButton::Auxiliary),
			dragged: false,
			last: None,
			began: false,
			cursor: Cursor::AllScroll,
		});
		true
	}

	/// Ends the middle-button scroll under way, if any, without a last Wheel
	/// event: for a view that no longer scrolls itself (its program took the
	/// wheel), from its Wheel handler.
	pub fn end_middle_scroll(&mut self) {
		if self.input.middle_scroll.take().is_some() {
			release_hover(self);
		}
	}

	/// Whether a middle-button scroll is under way
	/// ([`Self::start_middle_scroll`]).
	pub const fn middle_scrolling(&self) -> bool {
		self.input.middle_scroll.is_some()
	}
}

/// Routes `event` to the scroll under way: `Some` (whether it was handled)
/// for what the scroll keeps to itself, `None` for what goes on as usual,
/// after ending the scroll when the event does.
pub(super) fn input(doc: &mut Document, event: &InputEvent) -> Option<bool> {
	let scroll = doc.input.middle_scroll.as_mut()?;
	match *event {
		InputEvent::PointerMove { x, y, pointer, .. } if pointer.kind != PointerType::Touch => {
			let pos = Vec2::new(x, y);
			scroll.moved(pos);
			doc.input.pointer = Some(pos);
			Some(true)
		},
		InputEvent::PointerUp { button: PointerButton::Auxiliary, .. } if scroll.held => {
			scroll.held = false;
			if scroll.dragged {
				stop(doc);
			}
			Some(true)
		},
		InputEvent::PointerDown { pointer, .. } => {
			stop(doc);
			(pointer.kind != PointerType::Touch).then_some(true)
		},
		InputEvent::KeyDown { key, .. } => {
			stop(doc);
			(key == Key::Escape).then_some(true)
		},
		InputEvent::Wheel { .. }
		| InputEvent::Magnify { .. }
		| InputEvent::Rotate { .. }
		| InputEvent::SmartMagnify { .. }
		| InputEvent::Swipe { .. }
		| InputEvent::FingerSwipe { .. }
		| InputEvent::PointerCancel { .. }
		| InputEvent::DragEnter { .. }
		| InputEvent::WindowFocus(false) => {
			stop(doc);
			None
		},
		_ => None,
	}
}

/// Whether a scroll moves (it asks for frames).
pub(super) fn running(doc: &Document) -> bool {
	doc.input
		.middle_scroll
		.is_some_and(|scroll| scroll.velocity != Vec2::ZERO)
}

/// Steps the scroll to the document time. One whose element left the
/// document goes on with the box around it; it ends when that left too, or
/// what it scrolls went behind a modal. Returns whether a handler ran.
pub(super) fn run(doc: &mut Document) -> bool {
	let Some(mut scroll) = doc.input.middle_scroll else {
		return false;
	};
	let shown = |node| doc.contains(node) && doc.is_attached(node);
	if !shown(scroll.target)
		&& let Some(scroller) = scroll.scroller.filter(|&node| shown(node))
	{
		scroll.target = scroller;
		doc.input.middle_scroll = Some(scroll);
	}
	if !doc.contains(scroll.target)
		|| !doc.is_attached(scroll.target)
		|| !doc.layer_allows(scroll.target)
	{
		return stop(doc);
	}
	if scroll.velocity == Vec2::ZERO {
		return false;
	}
	let now = doc.now;
	let dt = scroll.last.map_or_default(|last| (now - last) as f32);
	let phase = if scroll.began {
		ScrollPhase::Changed
	} else {
		ScrollPhase::Began
	};
	if let Some(scroll) = &mut doc.input.middle_scroll {
		scroll.last = Some(now);
		scroll.began |= dt > 0.0;
	}
	dt > 0.0 && emit(doc, &scroll, scroll.velocity * dt, phase)
}

/// Ends the scroll, sending its momentum `Ended` when it began; hover
/// catches up with the pointer. Returns whether a handler ran.
fn stop(doc: &mut Document) -> bool {
	let Some(scroll) = doc.input.middle_scroll.take() else {
		return false;
	};
	let ran = scroll.began && emit(doc, &scroll, Vec2::ZERO, ScrollPhase::Ended);
	release_hover(doc);
	ran
}

/// Lets hover, which rested during a scroll, catch up with the pointer.
fn release_hover(doc: &mut Document) {
	doc.input.hover_until = None;
	doc.input.cursor_dirty = true;
	let root = doc.root();
	doc.input.moved(root);
}

/// Sends one step of `scroll` to its element, holding hover still.
fn emit(doc: &mut Document, scroll: &MiddleScroll, delta: Vec2, momentum: ScrollPhase) -> bool {
	doc.flush();
	if !doc.contains(scroll.target) {
		return false;
	}
	doc.input.hover_until = Some(doc.now + doc.host.tuning.hover_hold_ms);
	scroll::send(doc, scroll.target, &Wheel {
		pos: scroll.origin,
		delta,
		precise: true,
		phase: ScrollPhase::None,
		momentum,
		mods: Modifiers::default(),
	})
}
