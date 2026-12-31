//! Drag autoscroll: while the pointer drags a document text selection past
//! the content edge of a scroll container holding the selection's anchor,
//! that container scrolls toward the pointer, faster the farther past it is
//! ([`SPEED`], up to [`MAX_SPEED`]), and the selection follows into the text
//! scrolled in. A box that cannot move that way leaves the axis to the next
//! container out, so a wide code block scrolls sideways inside a page that
//! scrolls down. Runs from [`super::tick`] on every frame it scrolls.
//!
//! A finger cannot go past a box that runs to the screen's edge, so a
//! selection drag (including a handle, [`super::handles`]) starts scrolling
//! [`TOUCH_EDGE`] inside the edge, once the finger has moved [`ARM`] px.

use super::{Drag, TextPos, Unit, handles, scroll, select};
use crate::{
	Document, NodeId, Pointer, gfx,
	paint::{hit_test, to_local},
};

/// Scroll speed per CSS px the pointer is past the edge, CSS px per ms.
const SPEED: f32 = 0.02;

/// Fastest autoscroll, CSS px per ms.
const MAX_SPEED: f32 = 3.0;

/// How far inside a container's padding edge the pointer starts scrolling
/// it, CSS px (never deeper than its padding).
const EDGE: f32 = 16.0;

/// How far inside a container's edge a finger starts scrolling it, CSS px
/// (Apple's and Material's smallest touch target; never deeper than a
/// quarter of the box).
const TOUCH_EDGE: f32 = 44.0;

/// How far a finger must move before a selection drag can autoscroll.
pub(super) const ARM: f32 = TOUCH_EDGE / 2.0;

impl Document {
	/// The pointer and viewport position for a document text drag's autoscroll.
	/// A resting long press or a nudge near an edge doesn't scroll.
	pub fn text_autoscroll_pointer(&self) -> Option<(Pointer, gfx::Vec2)> {
		if !self.input.selecting_text() {
			return None;
		}
		let press = self.input.press?;
		let pos = if self.direct(press.pointer) {
			press.armed.then_some(press.pos)?
		} else {
			self.input.pointer?
		};
		Some((press.pointer, pos))
	}

	/// Signed depth into a touch autoscroll edge at viewport `pos`, or zero
	/// when `node` can't scroll vertically that way. A view with its own
	/// autoscroll lets nested scroll containers go first.
	pub fn touch_autoscroll_y(&self, node: NodeId, pos: gfx::Vec2) -> f32 {
		let Some(sc) = scroll::scroller(self, node).filter(|sc| sc.user[1] && sc.max[1] > 0.0) else {
			return 0.0;
		};
		let Some(local) = to_local(self, node, pos.x, pos.y) else {
			return 0.0;
		};
		let n = self.node(node);
		let past = touch_past(local.y, n.layout.height);
		if can_scroll(past, n.scroll[1], sc.max[1]) {
			past
		} else {
			0.0
		}
	}
}

fn touch_past(pos: f32, extent: f32) -> f32 {
	let band = TOUCH_EDGE.min(extent / 4.0);
	past_edge(pos, band, extent - band)
}

fn past_edge(pos: f32, lo: f32, hi: f32) -> f32 {
	if pos < lo {
		pos - lo
	} else {
		(pos - hi).max(0.0)
	}
}

fn can_scroll(past: f32, at: f32, max: f32) -> bool {
	(past < 0.0 && at > 0.0) || (past > 0.0 && at < max)
}

/// What a running selection drag extends.
#[derive(Clone, Copy)]
enum Dragged {
	/// A pointer's drag (or a finger's long press) through the text.
	Text { unit: Unit, origin: (TextPos, TextPos) },
	/// A selection handle.
	Handle,
}

/// Advances the autoscroll of a selection drag to the document time;
/// returns whether the pointer is past an edge that can still scroll (it
/// needs another frame).
pub(super) fn tick(doc: &mut Document) -> bool {
	let _span = tracing::trace_span!("autoscroll_tick").entered();
	let was = doc.input.autoscroll_at.is_some();
	let dragged = match doc.input.drag {
		Some(Drag::Text { unit, origin }) => doc.text_autoscroll_pointer().map(|(pointer, pos)| {
			(Dragged::Text { unit, origin }, origin.0.node, pos, doc.direct(pointer))
		}),
		_ => handles::dragging_text(doc).map(|(anchor, pos)| (Dragged::Handle, anchor, pos, true)),
	};
	let Some((dragged, anchor, pos, touch)) = dragged.filter(|&(_, anchor, ..)| {
		// Cleared by a rewrite of its text, there is nothing to extend.
		doc.contains(anchor) && doc.input.selection.is_some()
	}) else {
		doc.input.autoscroll_at = None;
		if was {
			tracing::debug!("autoscroll stopped");
		}
		return false;
	};
	let now = doc.now;
	let dt = doc
		.input
		.autoscroll_at
		.map_or_default(|at| (now - at) as f32);
	let chain: smallvec::SmallVec<[NodeId; 16]> = doc
		.ancestors(anchor)
		.filter(|&n| scroll::scroller(doc, n).is_some())
		.collect();
	let mut taken = [false; 2];
	let mut active = false;
	let mut moved = false;
	for node in chain {
		let Some(sc) = scroll::scroller(doc, node) else {
			continue;
		};
		let Some(local) = to_local(doc, node, pos[0], pos[1]) else {
			continue;
		};
		let l = &doc.node(node).layout;
		let size = gfx::Size::new(l.width, l.height);
		let mut delta = gfx::Vec2::ZERO;
		for axis in 0..2 {
			if taken[axis] || !sc.user[axis] || sc.max[axis] <= 0.0 {
				continue;
			}
			let extent = if axis == 0 { size.w } else { size.h };
			// A pointer: the border, then up to EDGE of padding, on each
			// side. A finger: TOUCH_EDGE in from the border box.
			let past = if touch {
				touch_past(local[axis], extent)
			} else {
				let (b, p) = (&l.border, &l.padding);
				let (start, end) = if axis == 0 {
					(b.left + p.left.min(EDGE), b.right + p.right.min(EDGE))
				} else {
					(b.top + p.top.min(EDGE), b.bottom + p.bottom.min(EDGE))
				};
				past_edge(local[axis], start, extent - end)
			};
			if !can_scroll(past, doc.node(node).scroll[axis], sc.max[axis]) {
				continue;
			}
			taken[axis] = true;
			active = true;
			let v = (past * SPEED).clamp(-MAX_SPEED, MAX_SPEED);
			delta[axis] = v * dt;
		}
		if delta != gfx::Vec2::ZERO {
			moved |= scroll::scroll_alone(doc, node, delta);
		}
		if taken == [true; 2] {
			break;
		}
	}
	doc.input.autoscroll_at = active.then_some(now);
	if active && !was {
		tracing::debug!("autoscroll started");
	} else if was && !active {
		tracing::debug!("autoscroll stopped");
	}
	if moved {
		match dragged {
			Dragged::Text { unit, origin } => {
				if let Some(hit) = hit_test(doc, pos[0], pos[1]) {
					select::drag(doc, hit, unit, origin, pos);
				}
			},
			Dragged::Handle => handles::follow(doc),
		}
	}
	active
}
