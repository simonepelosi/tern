//! Overlay scrollbars under the pointer: they flash when the pointer enters
//! their scroll container (as macOS scroll views do), stay shown while the
//! pointer is over one's grab band ([`ScrollbarPolicy::grab`]) or drags its
//! thumb, and a press there scrolls instead of reaching the page: on the thumb
//! it grabs it, elsewhere on the track it centers the thumb under the pointer
//! first. Geometry comes from [`crate::paint::scrollbar`], so what input takes
//! is what paint draws.
//!
//! [`ScrollbarPolicy::grab`]: crate::ScrollbarPolicy::grab

use super::{Drag, scroll};
use crate::{
	Document, NodeId, gfx,
	paint::{
		scrollbar::{Bar, bars_local},
		to_local,
	},
};

/// The scrollbar under viewport point `pos`: of the innermost scroll
/// container around `hit` whose bar's grab band holds the point, with the
/// axis (0 horizontal, 1 vertical) and the point in the container's local
/// coordinates.
pub(super) fn at(
	doc: &Document,
	hit: Option<NodeId>,
	pos: gfx::Vec2,
) -> Option<(NodeId, usize, Bar, gfx::Vec2)> {
	let _span = tracing::trace_span!("scrollbar_hit").entered();
	doc.inclusive_ancestors(hit?).find_map(|node| {
		let bars = bars_local(doc, node);
		if bars == [None; 2] {
			return None;
		}
		let local = to_local(doc, node, pos.x, pos.y)?;
		(0..2).find_map(|axis| {
			bars[axis]
				.filter(|bar| bar.grab.contains(local))
				.map(|bar| (node, axis, bar, local))
		})
	})
}

impl Document {
	/// Stops drawing `node`'s vertical overlay scrollbar, for a widget that
	/// shows its own; the horizontal one stays.
	pub fn replace_vertical_scrollbar(&mut self, node: NodeId) {
		self.node_mut(node).input.own_bar = true;
		self.mark_repaint(node);
	}
}

/// Makes `held` the container and axis whose scrollbar the pointer holds
/// ([`super::InputState::bar`]). The one that lets go keeps showing for the
/// usual hold and fade after a scroll.
pub(super) fn hold(doc: &mut Document, held: Option<(NodeId, usize)>) {
	let old = doc.input.bar;
	if old == held {
		return;
	}
	doc.input.bar = held;
	if let Some((old_node, _)) = old.filter(|&(n, _)| doc.contains(n)) {
		if held.map(|(n, _)| n) != Some(old_node) {
			flash(doc, old_node);
		} else {
			doc.mark_repaint(old_node);
		}
	}
	if let Some((node, _)) = held {
		doc.mark_repaint(node);
	}
}

/// Shows the scrollbars of `node` as a scroll would: held, then fading.
fn flash(doc: &mut Document, node: NodeId) {
	doc.node_mut(node).input.last_scroll = doc.now;
	if !doc.input.scrolling.contains(&node) {
		doc.input.scrolling.push(node);
	}
	doc.mark_repaint(node);
}

/// The pointer entered `nodes`: flashes the scrollbars of those that show
/// one.
pub(super) fn entered(doc: &mut Document, nodes: &[NodeId]) {
	for &node in nodes {
		if doc.contains(node) && bars_local(doc, node) != [None; 2] {
			flash(doc, node);
		}
	}
}

/// A primary press on the scrollbar of `node` along `axis` at `local`:
/// grabs the thumb where it was hit, or centers it under the pointer when
/// the press missed it. Returns the drag that moves it.
pub(super) fn press(
	doc: &mut Document,
	node: NodeId,
	axis: usize,
	bar: Bar,
	local: gfx::Vec2,
) -> Drag {
	doc.input.cancel_wheel(node);
	let (start, len) = span(&bar.thumb, axis);
	let along = local[axis];
	let grabbed = along >= start && along < start + len;
	let grab = if grabbed { along - start } else { len * 0.5 };
	hold(doc, Some((node, axis)));
	drag(doc, node, axis, grab, local);
	tracing::debug!(id = ?node, axis, grabbed, "scrollbar drag started");
	Drag::Thumb { node, axis, grab }
}

/// The thumb of `node` along `axis`, grabbed `grab` CSS px from its start,
/// follows the pointer at `local` (container coordinates).
fn drag(doc: &mut Document, node: NodeId, axis: usize, grab: f32, local: gfx::Vec2) {
	let Some(bar) = bars_local(doc, node)[axis] else {
		return;
	};
	let (track, _) = span(&bar.track, axis);
	let to = bar.offset_at(axis, local[axis] - grab - track);
	let mut delta = gfx::Vec2::ZERO;
	delta[axis] = to - doc.node(node).scroll[axis];
	scroll::scroll_alone(doc, node, delta);
}

/// The pointer moved to viewport `pos` while dragging the thumb of `node`.
pub(super) fn moved(doc: &mut Document, node: NodeId, axis: usize, grab: f32, pos: gfx::Vec2) {
	let _span = tracing::trace_span!("scrollbar_drag", id = ?node, axis).entered();
	if !doc.contains(node) {
		return;
	}
	if let Some(local) = to_local(doc, node, pos.x, pos.y) {
		drag(doc, node, axis, grab, local);
	}
}

/// `r`'s start and length along `axis`.
const fn span(r: &crate::gfx::Rect, axis: usize) -> (f32, f32) {
	if axis == 0 { (r.x, r.w) } else { (r.y, r.h) }
}
