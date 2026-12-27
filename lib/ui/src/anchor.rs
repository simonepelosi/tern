//! CSS scroll anchoring (`overflow-anchor`) for engine scroll containers,
//! and for explicit scroll anchors a host sets on content it scrolls itself.
//!
//! A vertical scroll container scrolled away from its top keeps an anchor
//! on its line (its scrollport's top): the first in-flow box, in document
//! order, that is not entirely above the line, descending into one
//! straddling it for a box at or below it. The anchor is chosen before a
//! layout; when the layout moves it, the line moves by as much, so content
//! changing above it (estimates replaced by measured sizes, items mounted,
//! `content-visibility` revealing, a card collapsing) never moves what the
//! user is reading. A host scrolling content by moving it (a terminal's
//! surface blocks, a custom scroller) anchors a line the same way
//! ([`Document::set_scroll_anchor`]).
//!
//! Inside a virtual container ([`crate::items`]), the logical item at the
//! line is identified by key and held by its canonical slot until that
//! mount commits a real measurement. A measured item's box spanning the
//! line can then be descended normally, preserving content when it grows
//! inside the item. Clipped previews retain their clip box as anchor.
//! The keyed slot remains the fallback through window changes, remounts
//! and recycled DOM identities; if its item goes, the next item's slot
//! holds the line instead. An ordinary anchor box that goes (rebuilt by
//! its app) falls back on its nearest ancestors still there, then on the
//! innermost surviving virtual slot.
//! An explicit anchor whose list items all went lets go
//! ([`Document::scroll_anchor`]): what it showed is gone.
//!
//! For a scroll container the anchor sets the offset after the layout (the
//! layout leaves a held container's offset to it, clamping it only after):
//! a running smooth scroll, wheel glide or snap tracking moves with it, and
//! an anchored Scroll event ([`crate::input::Event::anchored`]) reports the
//! change.
//!
//! Anchoring is off at offset 0 (content grows below a container at its
//! top; a reveal a host layout batch clamped there holds its line until the
//! commit, [`target`]), for containers or boxes with `overflow-anchor:
//! none` (and the boxes inside the latter) and for boxes out of flow, and
//! inside a virtual container mapping a very long list onto a shorter
//! scroll range ([`crate::items`]), whose items move with each scroll by
//! design.

#[cfg(test)]
#[allow(clippy::literal_string_with_formatting_args, reason = "test CSS contains braces")]
mod tests;

use smallvec::SmallVec;
use stencil_math::Vec2;

use crate::{
	Document, NodeId, ScrollBlock,
	css::{Keyword as K, Property as P},
	layout,
};

/// The anchor of one scroll container or explicit scroll anchor.
#[derive(Clone, Debug)]
pub struct Anchor {
	/// The anchor box, until it goes or is chosen afresh.
	node:  Option<NodeId>,
	/// Its held border-box edge in the root's border box, pre-scroll, when
	/// last placed.
	top:   f32,
	/// The held border-box edge: top 0, center 0.5, bottom 1.
	edge:  f32,
	/// Its nearest ancestors below the root and inside the item it lies in,
	/// nearest first, with their tops likewise: the nearest still there
	/// holds the line should `node` go.
	chain: SmallVec<[(NodeId, f32); 4]>,
	/// The virtual items the line lies in, outermost first, by their
	/// canonical slots: the fallback if a measured box goes, and the sole
	/// anchor while its current mount is provisional.
	slots: SmallVec<[Slot; 2]>,
	/// The line moved since the anchor was chosen: choose again before the
	/// next layout.
	stale: bool,
	/// The line, in the root's border box, pre-scroll: a held one's own, a
	/// scroll container's offset as of the last anchoring.
	line:  f32,
	/// A host set the line ([`Document::set_scroll_anchor`]); else the root
	/// is a scroll container and the line its offset.
	held:  bool,
	/// Where the last choice stopped among the root's children.
	scan:  Option<Scan>,
}

/// Where a choice of anchor stopped among the root's children: the first
/// `from` all lay above `line` (or anchor nothing) while the document's
/// [`Document::structure_generation`] and layout pass are `generation`, so
/// a choice for a line no higher starts there.
#[derive(Clone, Copy, Debug)]
struct Scan {
	generation: (u64, u64),
	line:       f32,
	from:       usize,
}

/// A virtual container's item an anchor holds by its slot's top.
#[derive(Clone, Copy, Debug)]
struct Slot {
	/// The container.
	container: NodeId,
	/// The item's key ([`crate::items::Virtual::key_at`]).
	key:       u64,
	/// Its top in the root's border box, pre-scroll, when last placed.
	top:       f32,
	/// The item after it, by key and top likewise: holds the line should
	/// the item go.
	next:      Option<(u64, f32)>,
}

impl Slot {
	/// Item `index` of `container` as laid out now.
	fn new(doc: &Document, c: NodeId, container: NodeId, index: usize) -> Option<Self> {
		let v = doc.virtuals.get(&container)?;
		let key = v.key_at(index)?;
		let next = v
			.key_at(index + 1)
			.map(|k| (k, edge(doc, c, container, index + 1)));
		Some(Self { container, key, top: edge(doc, c, container, index), next })
	}

	/// How far it moved since last placed: by its item while that stays,
	/// else by the one after it; `None` once both went.
	fn moved(&self, doc: &Document, c: NodeId) -> Option<f32> {
		slot_now(doc, c, self.container, self.key)
			.map(|now| now - self.top)
			.or_else(|| {
				let (key, top) = self.next?;
				slot_now(doc, c, self.container, key).map(|now| now - top)
			})
	}

	/// It placed as laid out now: on the item after it should its own have
	/// gone; `None` once both went.
	fn placed(&self, doc: &Document, c: NodeId) -> Option<Self> {
		if !doc.contains(self.container) || !inside(doc, c, self.container) {
			return None;
		}
		let v = doc.virtuals.get(&self.container)?;
		let index = v.index_of(self.key).or_else(|| v.index_of(self.next?.0))?;
		Self::new(doc, c, self.container, index)
	}
}

impl Anchor {
	/// A fresh anchor for line `line`, chosen before the next layout.
	const fn fresh(line: f32, held: bool) -> Self {
		Self {
			node: None,
			top: 0.0,
			edge: 0.0,
			chain: SmallVec::new_const(),
			slots: SmallVec::new_const(),
			stale: true,
			line,
			held,
			scan: None,
		}
	}

	/// Whether the anchor holds the line through the next layout: chosen,
	/// on a box or a slot.
	pub(crate) fn holds(&self) -> bool {
		!self.stale && (self.node.is_some() || !self.slots.is_empty())
	}
}

/// `node`'s scroll offset changed: its anchor is chosen afresh before the
/// next layout (none while it sits at its top).
pub fn scrolled(doc: &mut Document, node: NodeId) {
	if doc.anchors.get(&node).is_some_and(|a| a.held) {
		return;
	}
	let y = doc.nodes[node].scroll[1];
	if y > 0.0 {
		let a = doc
			.anchors
			.entry(node)
			.or_insert_with(|| Anchor::fresh(y, false));
		a.stale = true;
		a.line = y;
	} else {
		doc.anchors.remove(&node);
	}
}

/// Keeps an explicitly revealed box, rather than the item at the viewport
/// top, aligned while measurements settle. Subsequent scrolling chooses a
/// fresh reading anchor in the usual way.
///
/// `aim` is the offset the reveal aligned to before clamping, for one that
/// moved at once to it: inside a host layout batch the line holds there
/// rather than at the offset clamped to the provisional range, and the
/// commit clamps it to the range its measurements publish ([`adjust`]).
/// That holds for a container the provisional range left at its top too: a
/// short page replaced by a long one in the same batch, revealing a box far
/// down the new one.
pub fn target(doc: &mut Document, c: NodeId, node: NodeId, block: ScrollBlock, aim: Option<f32>) {
	let line = match aim {
		Some(aim) if doc.layout_batch > 0 => aim,
		_ => doc.nodes.get(c).map_or_default(|n| n.scroll[1]),
	};
	// At its top, a container anchors nothing.
	if line <= 0.0
		|| !anchorable(doc, c)
		|| !standing(doc, c, node)
		|| doc.anchors.get(&c).is_some_and(|anchor| anchor.held)
	{
		return;
	}
	let edge = match block {
		ScrollBlock::End => 1.0,
		ScrollBlock::Center => 0.5,
		ScrollBlock::Start | ScrollBlock::Nearest => 0.0,
	};
	let mut slots = SmallVec::new();
	let mut at = node;
	while let Some(parent) = layout::layout_parent(doc, at) {
		if let Some(v) = doc.virtuals.get(&parent)
			&& v.axis() == 1
			&& !v.mapped()
			&& let Some(index) = v
				.key_of(at)
				.and_then(|key| v.index_of(key))
				.or_else(|| doc.item_index(parent, at))
			&& let Some(slot) = Slot::new(doc, c, parent, index)
		{
			slots.push(slot);
		}
		if parent == c {
			break;
		}
		at = parent;
	}
	slots.reverse();
	let top = doc.offset_in(node, c)[1] + edge * doc.nodes[node].layout.height;
	let chain = chain(doc, c, node);
	doc.anchors.insert(c, Anchor {
		node: Some(node),
		top,
		edge,
		chain,
		slots,
		stale: false,
		line,
		held: false,
		scan: None,
	});
}

/// Whether `c` anchors its content: a live vertical scroll container
/// scrolled away from its top, without `overflow-anchor: none`.
fn anchoring(doc: &Document, c: NodeId) -> bool {
	doc.nodes.get(c).is_some_and(|node| node.scroll[1] > 0.0) && anchorable(doc, c)
}

/// Whether `c` may anchor its content wherever it is scrolled: a live
/// vertical scroll container without `overflow-anchor: none`.
fn anchorable(doc: &Document, c: NodeId) -> bool {
	let Some(node) = doc.nodes.get(c) else {
		return false;
	};
	let cs = &node.style.computed;
	matches!(cs.keyword(P::OverflowY), Some(K::Auto | K::Scroll | K::Hidden))
		&& !cs.is(P::OverflowAnchor, K::None)
}

/// Chooses anchors for lines that moved or whose anchor went, against the
/// layout as it stands (before the next one moves boxes).
pub fn select(doc: &mut Document) {
	if doc.anchors.is_empty() {
		return;
	}
	let due: SmallVec<[NodeId; 8]> = doc
		.anchors
		.iter()
		.filter(|(_, a)| a.stale || (a.node.is_none() && a.slots.is_empty()))
		.map(|(&c, _)| c)
		.collect();
	for c in due {
		let held = doc.anchors.get(&c).is_some_and(|a| a.held);
		// A freed root's entry went with it ([`Document::free`]).
		if !held && !anchoring(doc, c) {
			doc.anchors.remove(&c);
			continue;
		}
		// A hidden root keeps its entry for when it shows again.
		if !doc.nodes[c].layout.has_box {
			continue;
		}
		let line = if held {
			doc.anchors.get(&c).map_or_default(|a| a.line)
		} else {
			doc.nodes[c].scroll[1]
		};
		let border = if held {
			0.0
		} else {
			doc.nodes[c].layout.border.top
		};
		// The bottom of what shows: a box above it is in sight.
		let shows = if held {
			doc.visible_part(c).map_or(line, |[_, bottom]| bottom)
		} else {
			border + line + doc.client_size(c).h
		};
		let mut slots = SmallVec::new();
		// Scrolled further down through the same layout, the children the
		// last choice passed over all lie above the line still.
		// A layout also places boxes inserted since (no longer `unplaced`).
		let generation = (doc.structure_generation(), doc.layout.pass());
		let mut from = doc
			.anchors
			.get(&c)
			.and_then(|a| a.scan)
			.filter(|s| !held && s.generation == generation && s.line <= border + line)
			.map_or(0, |s| s.from);
		let node = match pick(doc, c, c, 0.0, [border + line, shows], &mut slots, &mut from) {
			Pick::Box(node) => Some(node),
			Pick::Slot | Pick::Nothing => None,
		};
		let scan = Some(Scan { generation, line: border + line, from });
		let top = node.map_or_default(|n| doc.offset_in(n, c)[1]);
		let chain = node.map_or_default(|n| chain(doc, c, n));
		doc.anchors.insert(c, Anchor {
			node,
			top,
			edge: 0.0,
			chain,
			slots,
			stale: false,
			line,
			held,
			scan,
		});
	}
}

/// The nearest ancestors of anchor `node` below root `c`, up to the
/// virtual item it lies in (its slot holds past that), with their tops.
fn chain(doc: &Document, c: NodeId, node: NodeId) -> SmallVec<[(NodeId, f32); 4]> {
	let mut chain = SmallVec::new();
	let mut at = node;
	while chain.len() < 4
		&& let Some(parent) = doc.nodes[at].parent
		&& parent != c
	{
		if doc
			.virtuals
			.get(&parent)
			.is_some_and(|v| v.key_of(at).is_some())
		{
			break;
		}
		chain.push((parent, doc.offset_in(parent, c)[1]));
		at = parent;
	}
	chain
}

/// Whether box `node` is still where an anchor in root `c` can hold to.
fn standing(doc: &Document, c: NodeId, node: NodeId) -> bool {
	doc.contains(node)
		&& doc.nodes[node].layout.has_box
		&& inside(doc, c, node)
		&& !mapped(doc, c, node)
}

/// What [`pick`] found.
enum Pick {
	/// A box.
	Box(NodeId),
	/// The line falls on a virtual item: the last canonical slot.
	Slot,
	/// No box reaches the line.
	Nothing,
}

/// The anchor among `at`'s descendants (`at` placed `offset` px below
/// `c`'s border-box top) for the line and the bottom of what shows
/// (`[line, shows]`): the first in-flow box not entirely above the line, a
/// straddling one giving way to a box inside it. The virtual items it
/// passes through go into `slots`. Looks at `at`'s children from the
/// `from`th, which it leaves where it stopped.
fn pick(
	doc: &Document,
	c: NodeId,
	at: NodeId,
	offset: f32,
	[line, shows]: [f32; 2],
	slots: &mut SmallVec<[Slot; 2]>,
	from: &mut usize,
) -> Pick {
	let v = doc
		.virtuals
		.get(&at)
		.filter(|v| v.axis() == 1 && !v.mapped());
	if let Some(v) = v {
		let origin = offset + doc.nodes[at].layout.border.top + v.items_origin();
		if let Some(index) = v.anchor_at(line - origin)
			&& let Some(slot) = Slot::new(doc, c, at, index)
		{
			slots.push(slot);
			// Only a real measurement of this mount's current key permits
			// anchoring inside it. Cached sizes from an older mount (or a
			// recycled element's previous key) cannot establish box identity.
			let Some(child) = v.anchor_element(index) else {
				return Pick::Slot;
			};
			let n = &doc.nodes[child];
			let y = doc.offset_in(child, c)[1];
			if !n.layout.has_box
				|| n.layout.out_of_flow()
				|| crate::visibility::skips(n)
				|| doc.unplaced.contains(&child)
				|| n.style.computed.is(P::OverflowAnchor, K::None)
				|| y > line
				|| y + n.layout.height <= line
			{
				return Pick::Slot;
			}
			let clips = !n.style.computed.is(P::OverflowY, K::Visible) && overflows(doc, child);
			if !clips {
				match pick(doc, c, child, y, [line, shows], slots, &mut 0) {
					Pick::Nothing => {},
					found => return found,
				}
			}
			return Pick::Box(child);
		}
	}
	let children = doc.children(at);
	*from = (*from).min(children.len());
	for (i, &child) in children.iter().enumerate().skip(*from) {
		*from = i;
		let n = &doc.nodes[child];
		// A box inserted since the last layout is not where that layout put
		// it (if anywhere): what the user saw holds the line instead.
		if n.is_text()
			|| n.pseudo.is_some()
			|| !n.layout.has_box
			|| n.layout.out_of_flow()
			|| doc.unplaced.contains(&child)
		{
			continue;
		}
		let cs = &n.style.computed;
		if cs.is(P::OverflowAnchor, K::None) {
			continue;
		}
		let y = if layout::layout_parent(doc, child) == Some(at) {
			offset + n.layout.y
		} else {
			doc.offset_in(child, c)[1]
		};
		let bottom = y + n.layout.height;
		if bottom <= line {
			continue;
		}
		// An item of a virtual container: held by its slot should its box go.
		if let Some(v) = v
			&& let Some(index) = v.key_of(child).and_then(|key| v.index_of(key))
			&& let Some(slot) = Slot::new(doc, c, at, index)
		{
			slots.push(slot);
		}
		if y >= line {
			return Pick::Box(child);
		}
		// Content a box clips away along the axis (a clamped preview, a
		// scroller) moves inside it without moving what the user reads: the
		// clip itself is the anchor. One that fits its content (a card
		// clipping only sideways, a disclosure open) is gone into.
		let clips = !cs.is(P::OverflowY, K::Visible) && overflows(doc, child);
		if !clips {
			match pick(doc, c, child, y, [line, shows], slots, &mut 0) {
				Pick::Nothing => {},
				found => return found,
			}
		}
		return Pick::Box(child);
	}
	*from = children.len();
	Pick::Nothing
}

/// Whether `el`'s in-flow content reaches past its padding box along the
/// block axis: below it (its scroll height), or above it, as a tail preview
/// pulls its lines up to show the last ones.
fn overflows(doc: &Document, el: NodeId) -> bool {
	let l = &doc.nodes[el].layout;
	l.scroll_height > l.height - l.border.vertical() + 0.5
		|| doc.children(el).iter().any(|&child| {
			let n = &doc.nodes[child].layout;
			n.has_box
				&& !n.out_of_flow()
				&& layout::layout_parent(doc, child) == Some(el)
				&& n.y < l.border.top - 0.5
		})
}

/// Where item `index` of virtual container `container` starts (past the
/// last one: where the items end), in `c`'s border box, pre-scroll, from
/// the persistent model regardless of mounted geometry.
fn edge(doc: &Document, c: NodeId, container: NodeId, index: usize) -> f32 {
	let at = doc
		.virtuals
		.get(&container)
		.map_or_default(|v| v.items_origin() + v.slot_top(index));
	doc.offset_in(container, c).y + doc.nodes[container].layout.border.top + at
}

/// Where item `key` of `container` starts now ([`edge`]); `None` once it or
/// its container went.
fn slot_now(doc: &Document, c: NodeId, container: NodeId, key: u64) -> Option<f32> {
	if !doc.contains(container) || !inside(doc, c, container) {
		return None;
	}
	let v = doc.virtuals.get(&container)?;
	if v.mapped() {
		return None;
	}
	let index = v.index_of(key)?;
	Some(edge(doc, c, container, index))
}

/// Whether a virtual container between anchor `node` and container `c`
/// maps its items onto a shorter scroll range, moving them as it scrolls.
fn mapped(doc: &Document, c: NodeId, node: NodeId) -> bool {
	let mut at = layout::layout_parent(doc, node);
	while let Some(a) = at.filter(|&a| a != c) {
		if doc
			.virtuals
			.get(&a)
			.is_some_and(crate::items::Virtual::mapped)
		{
			return true;
		}
		at = layout::layout_parent(doc, a);
	}
	false
}

/// Whether `node` is `c` or lies inside its box.
fn inside(doc: &Document, c: NodeId, node: NodeId) -> bool {
	if node == c {
		return true;
	}
	let mut at = layout::layout_parent(doc, node);
	while let Some(a) = at {
		if a == c {
			return true;
		}
		at = layout::layout_parent(doc, a);
	}
	false
}

/// A surviving DOM box must still belong to the same virtual identities.
/// Reusing its element for a different key falls back to the logical slot.
fn follows_slots(doc: &Document, node: NodeId, slots: &[Slot]) -> bool {
	slots.iter().all(|slot| {
		let Some(v) = doc.virtuals.get(&slot.container) else {
			return false;
		};
		let Some(element) = doc
			.inclusive_ancestors(node)
			.find(|&at| doc.nodes[at].parent == Some(slot.container))
		else {
			return false;
		};
		let key = v.key_of(element).or_else(|| {
			doc.item_index(slot.container, element)
				.and_then(|index| v.key_at(index))
		});
		key == Some(slot.key)
	})
}

/// How far anchor `a` of root `c` moved in the layout just done: by its box
/// while that stays, else by its nearest ancestor still there, else by the
/// innermost slot still there; `None` when nothing it held is left.
fn moved(doc: &Document, c: NodeId, a: &Anchor) -> Option<f32> {
	if let Some(node) = a.node
		&& standing(doc, c, node)
		&& follows_slots(doc, node, &a.slots)
	{
		return Some(doc.offset_in(node, c)[1] + a.edge * doc.nodes[node].layout.height - a.top);
	}
	if let Some(&(el, top)) = a
		.chain
		.iter()
		.find(|&&(el, _)| standing(doc, c, el) && follows_slots(doc, el, &a.slots))
	{
		return Some(doc.offset_in(el, c)[1] - top);
	}
	a.slots.iter().rev().find_map(|s| s.moved(doc, c))
}

/// A fit can hide a box without removing it. Only keep it while it
/// belongs to the same root and the same logical items.
fn hidden_in_batch(doc: &Document, c: NodeId, a: &Anchor) -> bool {
	let Some(node) = a.node else {
		return false;
	};
	doc.layout_batch > 0
		&& doc.nodes.get(node).is_some_and(|n| !n.layout.has_box)
		&& doc.ancestors(node).any(|p| p == c)
		&& follows_slots(doc, node, &a.slots)
		&& a.slots.iter().all(|slot| {
			// The mounted window can still carry a key the model dropped.
			let v = &doc.virtuals[&slot.container];
			!v.mapped() && v.index_of(slot.key).is_some()
		})
}

/// After a layout, moves every line by how far its anchor moved: a held
/// one's own, a scroll container's offset (clamped to its new range).
/// Returns whether a visible line still needs a selection against this
/// geometry: its previous anchor went away, or it held no box before.
pub fn adjust(doc: &mut Document) -> bool {
	if doc.anchors.is_empty() {
		return false;
	}
	let mut reselect = false;
	let roots: SmallVec<[NodeId; 8]> = doc
		.anchors
		.iter()
		.filter_map(|(&c, a)| {
			if a.stale {
				reselect |= doc.nodes[c].layout.has_box;
				None
			} else {
				Some(c)
			}
		})
		.collect();
	for c in roots {
		if !doc.contains(c) || !doc.nodes[c].layout.has_box {
			continue;
		}
		// An offset write at zero drops the anchor. Keep it here until
		// the layout settles and we know whether the top is final.
		let Some(mut a) = doc.anchors.remove(&c) else {
			continue;
		};
		// An anchor on nothing (a line past all content) holds still.
		let delta = if a.node.is_none() && a.slots.is_empty() {
			Some(0.0)
		} else {
			moved(doc, c, &a)
		};
		let hidden = hidden_in_batch(doc, c, &a);
		if hidden && delta.is_none() {
			doc.anchors.insert(c, a);
			continue;
		}
		a.line += delta.unwrap_or(0.0);
		if !a.held {
			// A provisional layout can put the reading line above the
			// scrollport. Clamp the visible offset but keep the full delta.
			let settled = doc.layout_batch == 0 && !doc.needs_flush() && !doc.visibility.pending();
			if settled {
				a.line = a.line.clamp(0.0, doc.max_scroll(c)[1]);
			}
			let scroll = doc.nodes[c].scroll;
			let to = a.line.max(0.0);
			if to != scroll.y {
				doc.set_scroll_offset(c, scroll.x, to);
				crate::input::anchored(doc, c, Vec2::new(0.0, to - scroll.y));
			}
			if settled {
				doc.clamp_scroll_offset(c);
				if doc.nodes[c].scroll[1] <= 0.0 {
					continue;
				}
			}
		}
		let Some(delta) = delta else {
			// Nothing it held is left. A held line on a list whose items all
			// went (another document shown in its place) lets go; else the
			// line stays and an anchor is chosen again there.
			if !a.held || a.slots.is_empty() {
				doc.anchors.insert(c, Anchor::fresh(a.line, a.held));
				reselect = true;
			}
			continue;
		};
		// Place what it holds as laid out now.
		if let Some(node) = a.node {
			if hidden {
				// The wrapper or slot already moved the line by this much.
				a.top += delta;
			} else if standing(doc, c, node) && follows_slots(doc, node, &a.slots) {
				a.top = doc.offset_in(node, c)[1] + a.edge * doc.nodes[node].layout.height;
			} else {
				a.node = None;
			}
		}
		a.chain.retain(|(el, top)| {
			standing(doc, c, *el) && follows_slots(doc, *el, &a.slots) && {
				*top = doc.offset_in(*el, c)[1];
				true
			}
		});
		a.slots = a.slots.iter().filter_map(|s| s.placed(doc, c)).collect();
		reselect |= !a.holds();
		doc.anchors.insert(c, a);
	}
	reselect
}

impl Document {
	/// Sets an explicit scroll anchor on `root`, the explicit form of CSS
	/// `overflow-anchor`: what lies `y` px below its border-box top stays
	/// anchored through layouts, as scroll anchoring keeps what shows at a
	/// scroll container's top. For any scroller that moves `root` instead
	/// of scrolling it (a terminal's blocks, a custom viewport); each layout
	/// moves the line with what lies on it ([`Self::scroll_anchor`]) and the
	/// scroller follows it. `None` clears it; setting the line it already
	/// anchors keeps its anchor.
	pub fn set_scroll_anchor(&mut self, root: NodeId, y: Option<f32>) {
		let Some(y) = y else {
			if self.anchors.get(&root).is_some_and(|a| a.held) {
				self.anchors.remove(&root);
			}
			return;
		};
		if !y.is_finite() {
			return;
		}
		match self.anchors.get_mut(&root) {
			Some(a) if a.held && (a.line - y).abs() < 1.0 / 64.0 => {},
			_ => {
				// Chosen at once, against the layout the host read `y` off:
				// what lies there may be gone before the next layout.
				self.anchors.insert(root, Anchor::fresh(y, true));
				select(self);
			},
		}
	}

	/// The explicit scroll anchor of `root` ([`Self::set_scroll_anchor`]),
	/// as the last layout left it: where what lay on its line lies now, for
	/// the scroller to move to. `None` when unset, or once a layout found
	/// nothing it anchored left (another document shown in its place).
	pub fn scroll_anchor(&self, root: NodeId) -> Option<f32> {
		self.anchors.get(&root).filter(|a| a.held).map(|a| a.line)
	}

	/// Transfers any scroll anchor slot targeting `container`'s item `old_key`
	/// to `new_key` (with the same `top`, preserving its vertical offset), so
	/// replacing a placeholder item with its real content keeps the anchor
	/// even when consecutive placeholders are replaced together.
	pub fn remap_anchor_key(&mut self, container: NodeId, old_key: u64, new_key: u64) {
		for a in self.anchors.values_mut() {
			for slot in &mut a.slots {
				if slot.container == container {
					if slot.key == old_key {
						slot.key = new_key;
					}
					if let Some((next_key, _)) = &mut slot.next
						&& *next_key == old_key
					{
						*next_key = new_key;
					}
				}
			}
		}
	}
}
