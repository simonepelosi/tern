//! `content-visibility` and the clip geometry engine virtualization reads.
//!
//! An element with `content-visibility: auto` lays out, paints and exposes
//! its contents only while they are *relevant* to the user: near its clip
//! viewport (the part of the window its scroll containers let it show
//! through), holding focus, or activated by [`Document::scroll_into_view`]
//! or [`Document::focus`] until a check finds it near. While skipped it is a
//! leaf sized by `contain-intrinsic-size` (with `auto`, its size when last
//! laid out); its descendants keep their last styles ([`crate::style`]
//! defers them as below a hidden boundary), drop their layout state and
//! generate no paint, hit-test or accessibility nodes, and focus navigation
//! passes them by. `content-visibility: hidden` skips its contents always.
//!
//! [`check`] runs after each layout during [`Document::update`] and after
//! scroll offsets or the viewport moved: it brings relevance up to date and
//! then the windows of engine virtual containers ([`crate::items`]); a change
//! lays out again in the same flush. It looks only inside the boxes that
//! moved, resized or scrolled since the last check ([`VisibilityState::moved`])
//! and at the containers whose items changed, unless what changed reaches
//! everything (the viewport, focus, a new `auto` element, the lazy switch)
//! or so much that checking all is cheaper. What the walk inside a big moved
//! box finds stays cached ([`VisibilityState::found`]) until its contents
//! change, so a box that only moves again costs no walk. Every walk also
//! leaves on each element it passes whether anything inside is an `auto`
//! element ([`Holds`]), so later walks pass over the subtrees that hold
//! none and visit only the paths to those that do. A skipped element
//! becomes relevant within one clip-viewport extent of its clip viewport on
//! each side and is skipped again past two, so a viewport moving a little
//! lays nothing out.
//! Transforms are ignored: boxes are placed by layout offsets and scroll
//! alone (element extension transforms, such as `stencil-effects`'
//! `-stencil-follow`, move content at paint only).
//!
//! Inside a host layout batch ([`Document::begin_layout_batch`]) a check
//! only reveals: what a provisional layout puts out of reach (a pane
//! resized, before its fits settle) stays laid out until the batch commits
//! ([`commit_batch`]), rather than dropping its layout to rebuild it a round
//! later.

use std::collections::VecDeque;

use smallvec::SmallVec;
use stencil_hash::HashMap;

use crate::{
	ComputedStyle, Document, Node, NodeId, Tag,
	css::{Keyword as K, Length, Property as P, Value},
	gfx, layout, style,
};

/// Boxes [`VisibilityState::moved`] records before a full check is
/// cheaper.
const MOVED_MAX: usize = 1024;

/// Nodes a walk inside a moved box visits before what it found is cached.
const FOUND_MIN: usize = 64;

/// Cached walks [`VisibilityState::found`] holds before it starts over.
const FOUND_MAX: usize = 16;

/// Whether an [`affected`] walk from an element reaches a
/// `content-visibility: auto` element: the element itself, or one below it
/// that no skipped element between cuts off.
///
/// Valid until the element's child list or its own `auto` or skipped state
/// changes, or that of an element the walk reaches below it:
/// [`restructured`] forgets it then, from the change up to the nearest
/// skipped ancestor (whose own answer does not look inside). A known answer
/// on an element that is not skipped therefore means every child's is known
/// too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Holds {
	/// No walk passed it since it last changed.
	#[default]
	Unknown,
	/// A walk from it finds nothing: it is passed over.
	No,
	/// A walk from it finds an `auto` element.
	Yes,
}

/// When offscreen `content-visibility: auto` boxes within a virtual item take
/// their first real size ([`Document::set_item_measure`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ItemMeasure {
	/// In the layout that mounts them, so the item's extent is exact at once;
	/// or as the nearest ancestor that says otherwise has it.
	#[default]
	Mount,
	/// Over the frames after it, a few at a time.
	Paced,
	/// Once they come near the view, as outside an item: for contents whose
	/// intrinsic estimate is their height (lines of code), however many. What
	/// shows lays out at once, what lies ahead of it a little per frame, so a
	/// long scroll costs the frame it lands in no more than a screen.
	Near,
}

/// `content-visibility: auto` state of an element.
#[derive(Clone, Copy, Debug, Default)]
pub struct Visibility {
	/// Not relevant to the user: its contents are skipped.
	pub skipped:    bool,
	/// Held relevant ([`activate`]) until a check finds it near its clip
	/// viewport.
	pub activated:  bool,
	/// Content-box size when last laid out unskipped
	/// (`contain-intrinsic-size: auto`).
	pub remembered: Option<gfx::Size>,
	/// Has `content-visibility: auto`.
	pub auto:       bool,
	/// When descendant auto boxes take their first offscreen measurements.
	measure:        ItemMeasure,
	/// Waiting for an offscreen first measurement, or for its turn ahead of
	/// the view ([`Self::ahead`]).
	waiting:        bool,
	/// Waits to be laid out ahead of the view ([`ItemMeasure::Near`]).
	ahead:          bool,
	/// Kept laid out for this frame's offscreen measurement, including the
	/// auto ancestors needed to give the measured box a place.
	probing:        bool,
	/// First real measurement belongs to the current host layout batch.
	measuring:      bool,
	/// Out of reach during the current host layout batch, kept laid out
	/// until it commits ([`VisibilityState::deferred`]).
	deferred:       bool,
	/// Listed in [`VisibilityState::auto`].
	listed:         bool,
	/// Keys an entry of [`VisibilityState::found`].
	cached:         bool,
	/// The [`VisibilityState::moves`] generation this box was queued in.
	queued:         u64,
	/// The [`VisibilityState::walk`] of the last [`affected`] walk that
	/// reached it.
	walked:         u64,
	/// Whether a walk from it finds an `auto` element.
	holds:          Holds,
	/// The [`VisibilityState::walk`] of the last [`affected`] walk found not
	/// to reach it ([`reached`]).
	missed:         u64,
}

/// Document-wide `content-visibility` state.
pub struct VisibilityState {
	/// Elements with `content-visibility: auto`, and ones that left it or
	/// the document since the last full check (which drops them).
	pub auto:    Vec<NodeId>,
	/// The next [`check`] looks at every element and container.
	pub dirty:   bool,
	/// Boxes that moved, resized or scrolled since the last [`check`]: the
	/// next one looks at what lies inside them (and at a virtual container
	/// whose item one is).
	pub moved:   Vec<NodeId>,
	/// Generation of the pending move list.
	moves:       u64,
	/// Virtual containers whose items or window changed since the last
	/// [`check`].
	pub touched: Vec<NodeId>,
	/// A host-bound virtual window changed and needs new rows. Unlike a
	/// layout revision, this also moves on a scroll that resized nothing.
	pub demand:  u64,
	/// Whether relevance follows the clip viewport ([`Document::set_lazy`]).
	pub lazy:    bool,
	/// First measurements opted into frame pacing; not geometry work due in
	/// this frame. A forced layout must not drain another frame's budget.
	waiting:     VecDeque<(NodeId, f32)>,
	/// Auto boxes held for the last frame's offscreen measurements.
	probing:     Vec<NodeId>,
	/// Auto boxes taking their first real measurement in the host batch.
	measuring:   Vec<NodeId>,
	/// Auto boxes a check in the host batch would have skipped: the commit
	/// judges them again ([`commit_batch`]).
	deferred:    Vec<NodeId>,
	/// The `auto` elements a whole walk from a moved box reached (not
	/// descending into skipped contents), by box: valid until a child list,
	/// `auto` or skipped state the walk depends on changes ([`restructured`]).
	pub found:   HashMap<NodeId, Vec<NodeId>>,
	/// Scratch state of [`affected`], reused across checks.
	scratch:     Scratch,
	/// Memoized placements, reused across checks.
	geometry:    Geometry,
	/// Counts [`affected`] walks: a node whose [`Visibility::walked`] equals
	/// it was reached by the current one.
	walk:        u64,
}

/// What [`affected`] collects, and its walk's state.
#[derive(Default)]
struct Scratch {
	/// `auto` elements to look at.
	auto:       Vec<NodeId>,
	/// Virtual containers to look at.
	containers: Vec<NodeId>,
	/// The walk's stack.
	stack:      Vec<Visit>,
	/// Moved boxes whose cached walk this check used.
	roots:      Vec<NodeId>,
	/// Every virtual container, while the ones the walks reach are picked.
	candidates: Vec<NodeId>,
}

/// A step of an [`affected`] walk.
#[derive(Clone, Copy, Debug)]
enum Visit {
	/// Look at the element and at what it holds.
	Enter(NodeId),
	/// Its children were looked at: record what it holds ([`Holds`]).
	Leave(NodeId),
}

impl Default for VisibilityState {
	fn default() -> Self {
		Self {
			auto:      Vec::new(),
			dirty:     false,
			moved:     Vec::new(),
			moves:     1,
			touched:   Vec::new(),
			demand:    0,
			lazy:      true,
			waiting:   VecDeque::new(),
			probing:   Vec::new(),
			measuring: Vec::new(),
			deferred:  Vec::new(),
			found:     HashMap::default(),
			scratch:   Scratch::default(),
			geometry:  Geometry::default(),
			walk:      0,
		}
	}
}

impl VisibilityState {
	/// Whether a [`check`] has anything to look at.
	pub const fn pending(&self) -> bool {
		self.dirty || !self.moved.is_empty() || !self.touched.is_empty()
	}

	/// Whether the host batch holds skips back until it commits
	/// ([`commit_batch`]).
	pub const fn deferring(&self) -> bool {
		!self.deferred.is_empty()
	}

	/// Box `id` moved, resized or scrolled: the next [`check`] looks inside
	/// it.
	pub fn moved(&mut self, id: NodeId, visibility: &mut Visibility) {
		if self.dirty || visibility.queued == self.moves {
			return;
		}
		if self.moved.len() >= MOVED_MAX {
			self.dirty = true;
			self.moved.clear();
		} else {
			visibility.queued = self.moves;
			self.moved.push(id);
		}
	}

	/// Virtual container `id`'s items or window changed: the next [`check`]
	/// looks at it.
	pub fn touch(&mut self, id: NodeId) {
		if !self.dirty && !self.touched.contains(&id) {
			self.touched.push(id);
		}
	}
}

/// The used `content-visibility` of an element of `tag` styled `style`.
///
/// It is `visible` where size containment does not apply: inline elements,
/// `display: contents`, table rows and row groups lay their contents out in
/// another box, and replaced elements and fields hold none. Layout,
/// invalidation and style all read it here: a change below an element that
/// only one of them takes for skipped would never reach layout.
pub fn used(tag: Option<Tag>, style: &ComputedStyle) -> K {
	let value = style.keyword(P::ContentVisibility).unwrap_or(K::Visible);
	if value == K::Visible
		|| matches!(tag, Some(Tag::Input | Tag::Textarea | Tag::Img | Tag::Svg))
		|| matches!(
			style.keyword(P::Display).unwrap_or(K::Inline),
			K::Inline | K::Contents | K::TableRowGroup | K::TableHeaderGroup | K::TableRow
		) {
		return K::Visible;
	}
	value
}

/// Whether `node`'s contents are skipped (`content-visibility: hidden`, or
/// `auto` while not relevant): nothing below it lays out.
pub fn skips(node: &Node) -> bool {
	node.visibility.skipped || used(node.tag(), &node.style.computed) == K::Hidden
}

/// Least reach (px) a clip extends each way however small it is.
pub const REACH_MIN: f32 = 320.0;

/// What a box shows through, in viewport CSS px, at three reaches.
///
/// `exact` is what shows. `near` is what scrolling about one clip extent
/// (at least [`REACH_MIN`]) at the viewport or any clipping ancestor would
/// show: lazy content there is laid out and virtual containers mount their
/// items there, so whatever settles does so before it shows, wherever it
/// nests (an item in a clamped card above the viewport included). `far`,
/// twice that, holds what was laid out or mounted until it leaves.
#[derive(Clone, Copy, Debug)]
pub struct Clips {
	/// The part that shows.
	pub exact: gfx::Rect,
	/// The part within one reach.
	pub near:  gfx::Rect,
	/// The part within two reaches.
	pub far:   gfx::Rect,
}

impl Clips {
	/// The viewport's.
	fn viewport(rect: gfx::Rect) -> Self {
		Self { exact: rect, near: reach(rect, 1.0), far: reach(rect, 2.0) }
	}

	/// These clips cut by padding box `padding` along the axes `axes`
	/// (`[x, y]`) clip, each reach by the padding box grown as far.
	fn cut(self, padding: gfx::Rect, axes: [bool; 2]) -> Self {
		Self {
			exact: cut(self.exact, padding, axes),
			near:  cut(self.near, reach(padding, 1.0), axes),
			far:   cut(self.far, reach(padding, 2.0), axes),
		}
	}
}

/// Cuts a clip along only the axes its ancestor clips.
fn cut(clip: gfx::Rect, by: gfx::Rect, axes: [bool; 2]) -> gfx::Rect {
	let mut out = clip;
	if axes[0] {
		let c = clip.intersect(&gfx::Rect::new(by.x, clip.y, by.w, clip.h));
		(out.x, out.w) = (c.x, c.w);
	}
	if axes[1] {
		let c = clip.intersect(&gfx::Rect::new(clip.x, by.y, clip.w, by.h));
		(out.y, out.h) = (c.y, c.h);
	}
	out
}

/// The axes (`[x, y]`) `node`'s `overflow` clips.
fn clip_axes(node: &Node) -> [bool; 2] {
	let cs = &node.style.computed;
	[!cs.is(P::OverflowX, K::Visible), !cs.is(P::OverflowY, K::Visible)]
}

/// `node`'s padding box in viewport px, its border box at `origin`.
fn padding_box(node: &Node, origin: gfx::Vec2) -> gfx::Rect {
	let l = &node.layout;
	gfx::Rect::new(
		origin.x + l.border.left,
		origin.y + l.border.top,
		(l.width - l.border.left - l.border.right).max(0.0),
		(l.height - l.border.top - l.border.bottom).max(0.0),
	)
}

/// `rect` grown `k` times its extent (at least [`REACH_MIN`]) each way on
/// each axis.
fn reach(rect: gfx::Rect, k: f32) -> gfx::Rect {
	let d = gfx::Vec2::new(rect.w.max(REACH_MIN), rect.h.max(REACH_MIN)) * k;
	gfx::Rect::from_origin_size(rect.origin() - d, rect.size() + gfx::Size::from(d) * 2.0)
}

/// Where a box sits in the viewport: its border-box origin and the clips
/// around it, in viewport CSS px.
#[derive(Clone, Copy, Debug)]
pub struct Place {
	/// Border-box origin.
	pub origin:     gfx::Vec2,
	/// What the box shows through (its clip viewport and reaches).
	pub clip:       Clips,
	/// What its children show through: `clip`, cut to its padding box along
	/// the axes its `overflow` clips.
	pub inner:      Clips,
	/// Its children's coordinate origin: `origin` less its scroll offset.
	pub content:    gfx::Vec2,
	/// Inside a mounted virtual item: auto content needs a real first
	/// measurement before it may stand in at that remembered size.
	pub item:       bool,
	/// [`Self::item`] for its children: not below a box that clips its
	/// block axis at a size its contents cannot change ([`holds_height`]),
	/// whose contents so never reach the item's extent.
	pub inner_item: bool,
	/// When auto content within takes its first measurement.
	measure:        ItemMeasure,
}

/// `node`'s [`ItemMeasure`], else that of the box `above` it.
const fn item_measure(node: &Node, above: Option<&Place>) -> ItemMeasure {
	match (node.visibility.measure, above) {
		(ItemMeasure::Mount, Some(above)) => above.measure,
		(own, _) => own,
	}
}

/// Whether `node`'s block size is set whatever its contents measure: a
/// definite `height`, or a definite `max-height` it is held at.
fn holds_height(node: &Node) -> bool {
	let cs = &node.style.computed;
	let fixed = |p| {
		cs.length(p)
			.filter(|l| !matches!(l, Length::Percent(_) | Length::Calc(_)))
			.and_then(|_| cs.px_opt(p, 0.0))
	};
	if fixed(P::Height).is_some() {
		return true;
	}
	fixed(P::MaxHeight).is_some_and(|max| {
		let l = &node.layout;
		let edges = l.border.top + l.border.bottom + l.padding.top + l.padding.bottom;
		let limit = if cs.is(P::BoxSizing, K::BorderBox) {
			max
		} else {
			max + edges
		};
		l.height >= limit - 0.5
	})
}

/// Outer placement of an `auto` box for [`judge`], skipping inner-clip
/// cuts, fixed-height style lookups and leaf memo entries.
#[derive(Clone, Copy)]
struct OuterPlace {
	origin:  gfx::Vec2,
	clip:    Clips,
	item:    bool,
	measure: ItemMeasure,
}

/// Boxes placed in the viewport during one pass over many of them, each
/// ancestor walked once.
#[derive(Default)]
pub struct Geometry {
	/// Placements by box.
	memo:  HashMap<NodeId, Place>,
	/// Scratch chain of unplaced ancestors.
	chain: Vec<NodeId>,
}

impl Geometry {
	/// Forgets every placement (layout or scrolling moved boxes).
	pub fn clear(&mut self) {
		self.memo.clear();
	}

	/// Where `node`'s box sits; `None` when it has none.
	pub fn place(&mut self, doc: &Document, node: NodeId) -> Option<Place> {
		if !doc.nodes[node].layout.has_box {
			return None;
		}
		self.place_chain(doc, node)
	}

	/// Outer placement of `node` without computing its inner clip or caching
	/// a leaf entry. Its ancestors are still memoized through
	/// [`Self::place_chain`], so sibling `auto` boxes share their parent's
	/// placement in one lookup.
	fn place_outer(&mut self, doc: &Document, node: NodeId) -> Option<OuterPlace> {
		let n = &doc.nodes[node];
		if !n.layout.has_box {
			return None;
		}
		if let Some(&place) = self.memo.get(&node) {
			return Some(OuterPlace {
				origin:  place.origin,
				clip:    place.clip,
				item:    place.item,
				measure: place.measure,
			});
		}
		let above = layout::layout_parent(doc, node).and_then(|parent| self.place_chain(doc, parent));
		let n = &doc.nodes[node];
		let l = &n.layout;
		let (origin, clip) = match above {
			Some(parent) => (parent.content + gfx::Vec2::new(l.x, l.y), parent.inner),
			None => (
				gfx::Vec2::new(l.x, l.y),
				Clips::viewport(gfx::Rect::from_origin_size(gfx::Vec2::ZERO, doc.viewport)),
			),
		};
		let item = above.is_some_and(|parent| parent.inner_item)
			|| (!doc.virtuals.is_empty()
				&& n
					.parent
					.and_then(|parent| doc.virtuals.get(&parent))
					.is_some_and(|v| v.owns(node)));
		let measure = item_measure(n, above.as_ref());
		Some(OuterPlace { origin, clip, item, measure })
	}

	/// Memoizes the layout-parent chain ending at `node`.
	fn place_chain(&mut self, doc: &Document, node: NodeId) -> Option<Place> {
		if let Some(&place) = self.memo.get(&node) {
			return Some(place);
		}
		self.chain.clear();
		let mut at = node;
		let mut above = loop {
			if let Some(&place) = self.memo.get(&at) {
				break Some(place);
			}
			self.chain.push(at);
			match layout::layout_parent(doc, at) {
				Some(parent) => at = parent,
				None => break None,
			}
		};
		while let Some(n) = self.chain.pop() {
			let node = &doc.nodes[n];
			let l = &node.layout;
			let (origin, clip) = match above {
				Some(parent) => (parent.content + gfx::Vec2::new(l.x, l.y), parent.inner),
				None => (
					gfx::Vec2::new(l.x, l.y),
					Clips::viewport(gfx::Rect::from_origin_size(gfx::Vec2::ZERO, doc.viewport)),
				),
			};
			let axes = clip_axes(node);
			let inner = if axes == [false; 2] {
				clip
			} else {
				clip.cut(padding_box(node, origin), axes)
			};
			let content = origin - node.scroll;
			let item = above.is_some_and(|parent| parent.inner_item)
				|| (!doc.virtuals.is_empty()
					&& node
						.parent
						.and_then(|parent| doc.virtuals.get(&parent))
						.is_some_and(|v| v.owns(n)));
			let inner_item = item && !(axes[1] && holds_height(node));
			let measure = item_measure(node, above.as_ref());
			let place = Place { origin, clip, inner, content, item, inner_item, measure };
			self.memo.insert(n, place);
			above = Some(place);
		}
		above
	}
}

/// Whether border box `rect` touches `clip`; never for an empty clip.
fn touches(rect: gfx::Rect, clip: gfx::Rect) -> bool {
	!clip.is_empty()
		&& rect.x <= clip.right()
		&& rect.right() >= clip.x
		&& rect.y <= clip.bottom()
		&& rect.bottom() >= clip.y
}

/// Brings `content-visibility: auto` relevance and the windows of virtual
/// containers up to date against the layout as it stands; true when a
/// change needs another layout.
pub fn check(doc: &mut Document) -> bool {
	// Nothing moved, nothing was touched, nothing is dirty: the previous
	// check's placements still hold, so there is nothing to look at.
	if !doc.visibility.dirty && doc.visibility.moved.is_empty() && doc.visibility.touched.is_empty()
	{
		return false;
	}
	let full = std::mem::take(&mut doc.visibility.dirty);
	let mut moved = std::mem::take(&mut doc.visibility.moved);
	doc.visibility.moves += 1;
	let mut touched = std::mem::take(&mut doc.visibility.touched);
	let mut scratch = std::mem::take(&mut doc.visibility.scratch);
	let mut geometry = std::mem::take(&mut doc.visibility.geometry);
	geometry.clear();
	let changed = if !full && affected(doc, &moved, &mut scratch) {
		for &c in &touched {
			if !scratch.containers.contains(&c) {
				scratch.containers.push(c);
			}
		}
		let mut changed = false;
		if !scratch.auto.is_empty() {
			let focus = Focus::of(doc);
			for &id in &scratch.auto {
				changed |= judge(doc, &mut geometry, &focus, id);
			}
		}
		changed | crate::items::check(doc, &mut geometry, &scratch.containers)
	} else {
		let changed = if doc.visibility.auto.is_empty() {
			false
		} else {
			let focus = Focus::of(doc);
			relevance(doc, &mut geometry, &focus)
		};
		scratch.containers.clear();
		scratch.containers.extend(doc.virtuals.keys().copied());
		changed | crate::items::check(doc, &mut geometry, &scratch.containers)
	};
	// Anything the check itself recorded waits for the next one.
	moved.clear();
	moved.append(&mut doc.visibility.moved);
	touched.clear();
	touched.append(&mut doc.visibility.touched);
	let vs = &mut doc.visibility;
	(vs.moved, vs.touched, vs.scratch, vs.geometry) = (moved, touched, scratch, geometry);
	changed
}

/// Collects into `scratch` the `auto` elements and virtual containers
/// inside the boxes in `moved`, and the containers holding one of them as
/// an item; false when the walk would visit more nodes than checking every
/// element costs. A box with a cached walk ([`VisibilityState::found`])
/// is not walked; a big one walked whole is cached. A walk passes over the
/// subtrees known to hold no `auto` element ([`Holds`]) and records what the
/// others hold as it leaves them, so it visits the paths to `auto` elements
/// and whatever changed since the last walk; containers, which are few, are
/// found from each up ([`reached`]).
fn affected(doc: &mut Document, moved: &[NodeId], scratch: &mut Scratch) -> bool {
	let Scratch { auto, containers, stack, roots, candidates } = scratch;
	auto.clear();
	containers.clear();
	roots.clear();
	let has_auto = !doc.visibility.auto.is_empty();
	// No `auto` element anywhere and no virtual container: no walk can find
	// one and no container can hold a moved item, so the moved boxes say
	// nothing.
	if !has_auto && doc.virtuals.is_empty() {
		return true;
	}
	// Nodes this walk reached carry its count: a stamp, not a hash set.
	doc.visibility.walk += 1;
	let walk = doc.visibility.walk;
	let mut budget = 4 * (doc.visibility.auto.len() + doc.virtuals.len()) + 256;
	// Walks (cached or not) collected from: past one, they may overlap.
	let mut walks = 0_usize;
	// Some moved box is live: containers inside one are looked for.
	let mut stamped = false;
	for &m in moved {
		if !doc.contains(m) {
			continue;
		}
		// An item resized: its container measures it again.
		if !doc.virtuals.is_empty()
			&& let Some(p) = doc.parent(m)
			&& doc.virtuals.contains_key(&p)
			&& !containers.contains(&p)
		{
			containers.push(p);
		}
		stamped = true;
		if std::mem::replace(&mut doc.nodes[m].visibility.walked, walk) == walk {
			continue;
		}
		if !has_auto || doc.nodes[m].visibility.holds == Holds::No {
			continue;
		}
		walks += 1;
		if doc.nodes[m].visibility.cached
			&& let Some(found) = doc.visibility.found.get(&m)
		{
			roots.push(m);
			auto.extend_from_slice(found);
			continue;
		}
		let (from, left) = (auto.len(), budget);
		// No earlier walk reached into `m`: `auto[from..]` is all it holds.
		let mut whole = true;
		stack.clear();
		stack.push(Visit::Enter(m));
		while let Some(visit) = stack.pop() {
			let n = match visit {
				Visit::Enter(n) => n,
				Visit::Leave(n) => {
					summarize(doc, n);
					continue;
				},
			};
			// What the walk left behind it is recorded: the next one gets
			// further.
			if budget == 0 {
				return false;
			}
			budget -= 1;
			let v = doc.nodes[n].visibility;
			if v.auto {
				auto.push(n);
			}
			// Nothing inside skipped contents has a box to check.
			if v.skipped {
				doc.nodes[n].visibility.holds = if v.auto { Holds::Yes } else { Holds::No };
				continue;
			}
			if v.holds == Holds::Unknown {
				stack.push(Visit::Leave(n));
			}
			for i in 0..doc.nodes[n].children.len() {
				let c = doc.nodes[n].children[i];
				let child = &mut doc.nodes[c].visibility;
				if child.holds == Holds::No {
					continue;
				}
				if std::mem::replace(&mut child.walked, walk) == walk {
					whole = false;
				} else {
					stack.push(Visit::Enter(c));
				}
			}
		}
		// A cached walk is dropped with what its box holds ([`restructured`]).
		if whole && left - budget >= FOUND_MIN && doc.nodes[m].visibility.holds != Holds::Unknown {
			remember(doc, m, &auto[from..]);
		}
	}
	if stamped && !doc.virtuals.is_empty() {
		// Containers are few: found from each up, not by the walks.
		candidates.clear();
		candidates.extend(doc.virtuals.keys().copied());
		for &c in candidates.iter() {
			if !containers.contains(&c) && reached(doc, walk, c) {
				containers.push(c);
			}
		}
	}
	if !roots.is_empty() && walks > 1 {
		auto.sort_unstable();
		auto.dedup();
	}
	true
}

/// Records what `node` holds once a walk looked at all its children: an
/// `auto` element when it is one or a child holds one. Left unknown while a
/// child's answer is.
fn summarize(doc: &mut Document, node: NodeId) {
	let n = &doc.nodes[node];
	let mut holds = if n.visibility.auto {
		Holds::Yes
	} else {
		Holds::No
	};
	for &c in &n.children {
		match doc.nodes[c].visibility.holds {
			Holds::Unknown => return,
			Holds::Yes => holds = Holds::Yes,
			Holds::No => {},
		}
	}
	doc.nodes[node].visibility.holds = holds;
}

/// Whether walk `walk` reaches `node`: it reached an inclusive ancestor (a
/// moved box, or an element it visited below one) and none from that down to
/// `node`'s parent is skipped. The answer is left on every element the climb
/// passed, so the climbs of one check pass each element once.
fn reached(doc: &mut Document, walk: u64, node: NodeId) -> bool {
	let mut at = node;
	let found = loop {
		let n = &doc.nodes[at];
		if n.visibility.walked == walk {
			break true;
		}
		if n.visibility.missed == walk {
			break false;
		}
		match n.parent {
			Some(p) if !doc.nodes[p].visibility.skipped => at = p,
			_ => break false,
		}
	};
	// `at` ended the climb: the elements below it share its answer.
	let mut below = node;
	loop {
		let n = &mut doc.nodes[below];
		if found {
			n.visibility.walked = walk;
		} else {
			n.visibility.missed = walk;
		}
		match n.parent {
			Some(p) if below != at => below = p,
			_ => return found,
		}
	}
}

/// Caches `found`, the `auto` elements a whole walk from `root` reached.
fn remember(doc: &mut Document, root: NodeId, found: &[NodeId]) {
	let cache = &mut doc.visibility.found;
	if cache.len() >= FOUND_MAX {
		for &r in cache.keys() {
			doc.nodes[r].visibility.cached = false;
		}
		cache.clear();
	}
	cache.insert(root, found.to_vec());
	doc.nodes[root].visibility.cached = true;
}

/// What a walk reaches at or below `node` changed (its child list, or its
/// own `auto` or skipped state): forgets what the elements that reach it
/// hold ([`Holds`]) and drops their cached walks
/// ([`VisibilityState::found`]). An element whose answer is unknown already
/// ends the climb: those above it lost theirs when it did (or never had one),
/// and none has a cached walk.
pub fn restructured(doc: &mut Document, node: NodeId) {
	let mut at = node;
	loop {
		let n = &mut doc.nodes[at];
		let parent = n.parent;
		let known = std::mem::take(&mut n.visibility.holds) != Holds::Unknown;
		let cached = std::mem::take(&mut n.visibility.cached);
		if cached {
			doc.visibility.found.remove(&at);
		}
		if !known && !cached {
			return;
		}
		// A walk from above stops at a skipped box.
		match parent {
			Some(p) if !doc.nodes[p].visibility.skipped => at = p,
			_ => return,
		}
	}
}

/// Node `id`, with state `v`, is freed: its cached walk goes.
pub fn freed(state: &mut VisibilityState, id: NodeId, v: &Visibility) {
	if v.cached {
		state.found.remove(&id);
	}
}

/// What is relevant to the user wherever it lies (CSS Containment 2): the
/// `auto` elements holding focus, and the contents of the document
/// selection, which copying reads as laid out.
struct Focus {
	/// The `auto` inclusive ancestors of the focused element.
	focused:  SmallVec<[NodeId; 4]>,
	/// The selection's bounds, while it selects text.
	selected: Option<crate::input::Bounds>,
}

impl Focus {
	/// `doc`'s focus and selection.
	fn of(doc: &Document) -> Self {
		let focused = doc.focused().map_or_default(|f| {
			doc.inclusive_ancestors(f)
				.filter(|&a| doc.nodes[a].visibility.auto)
				.collect()
		});
		Self { focused, selected: crate::input::Bounds::new(doc) }
	}

	/// Whether `auto` element `id` holds the focus or selected contents.
	fn holds(&self, doc: &Document, id: NodeId) -> bool {
		self.focused.contains(&id)
			|| self
				.selected
				.as_ref()
				.is_some_and(|bounds| !bounds.excludes_subtree(doc, id))
	}
}

/// The relevance pass of a full [`check`]: every `auto` element, dropping
/// the ones that left it or the document.
fn relevance(doc: &mut Document, geometry: &mut Geometry, focus: &Focus) -> bool {
	let mut ids = std::mem::take(&mut doc.visibility.auto);
	let mut changed = false;
	ids.retain(|&id| {
		let listed = doc.contains(id) && doc.nodes[id].visibility.auto;
		if !listed {
			if doc.contains(id) {
				doc.nodes[id].visibility.listed = false;
			}
			return false;
		}
		changed |= judge(doc, geometry, focus, id);
		true
	});
	ids.append(&mut doc.visibility.auto);
	doc.visibility.auto = ids;
	changed
}

/// Brings `auto` element `id`'s relevance up to date; true when it changed
/// (another layout follows).
fn judge(doc: &mut Document, geometry: &mut Geometry, focus: &Focus, id: NodeId) -> bool {
	// Boxless (under `display: none` or a skipped ancestor): it keeps its
	// state until it has a place again.
	let Some(place) = geometry.place_outer(doc, id) else {
		return false;
	};
	let rect = gfx::Rect::from_origin_size(place.origin, doc.box_size(id));
	let v = doc.nodes[id].visibility;
	let near = touches(rect, place.clip.near);
	if v.activated && near {
		doc.nodes[id].visibility.activated = false;
	}
	let first = place.item && place.measure != ItemMeasure::Near && v.remembered.is_none();
	// In a paced item the actual viewport has first claim. Outside it even
	// the ordinary one-viewport lookahead waits its turn on a cold mount.
	// A fixed fallback cannot stand in at the measured height: leave such
	// boxes on the ordinary item path rather than repeatedly probing them.
	let paced = first
		&& place.measure == ItemMeasure::Paced
		&& doc.visibility.lazy
		&& matches!(
			doc.nodes[id].style.computed.get(P::ContainIntrinsicHeight),
			Value::Remembered(_)
		);
	let shows = touches(rect, place.clip.exact);
	let ahead = place.measure == ItemMeasure::Near && near && !shows && v.skipped;
	let measure = first && (!paced || v.probing || shows);
	if measure && !v.measuring && doc.layout_batch != 0 {
		doc.nodes[id].visibility.measuring = true;
		doc.visibility.measuring.push(id);
	}
	let relevant = !doc.visibility.lazy
		|| measure
		|| v.measuring
		|| v.probing
		|| v.activated
		|| (!paced && !ahead && near)
		|| (!v.skipped && touches(rect, place.clip.far))
		|| focus.holds(doc, id);
	if (paced || ahead) && !relevant && !v.waiting {
		let v = &mut doc.nodes[id].visibility;
		(v.waiting, v.ahead) = (true, ahead);
		if doc.visibility.waiting.is_empty() {
			next_measurement(doc);
		}
		doc.visibility.waiting.push_back((id, rect.h));
	}
	if relevant == v.skipped {
		if !relevant && doc.layout_batch != 0 {
			if !v.deferred {
				doc.nodes[id].visibility.deferred = true;
				doc.visibility.deferred.push(id);
			}
			return false;
		}
		set_skipped(doc, id, !relevant);
		return true;
	}
	false
}

/// Let the host's repaint grid pace the work, including on a frozen timeline.
fn next_measurement(doc: &mut Document) {
	let now = doc.now;
	let next = doc
		.frame_policy()
		.next_tick(crate::anim::AnimClass::Repaint, now);
	doc.wake_at(next.unwrap_or(now));
}

/// Whether `auto` element `id` still lies near its clip viewport.
fn in_reach(doc: &Document, id: NodeId) -> bool {
	Geometry::default()
		.place_outer(doc, id)
		.is_some_and(|place| {
			let rect = gfx::Rect::from_origin_size(place.origin, doc.box_size(id));
			touches(rect, place.clip.near)
		})
}

/// Admits at most a few offscreen auto boxes once per presented frame.
/// A list or fence can itself have lazy rows: briefly reopen the path to
/// each row so its real size also reaches its enclosing block and item.
/// No probe survives into the next frame and removed nodes cost no layout;
/// a box admitted ahead of the view stays laid out while it is in reach.
pub fn advance_measurements(doc: &mut Document) {
	// Estimate layout work by the size of the box when it joined the
	// queue (a skipped ancestor may since have taken its box away).
	// At most three short paragraphs, or a tall block on its own.
	const BUDGET: f32 = 240.0;
	const SCAN: usize = 64;
	while let Some(id) = doc.visibility.probing.pop() {
		if let Some(n) = doc.nodes.get_mut(id) {
			n.visibility.probing = false;
			doc.visibility.moved(id, &mut n.visibility);
		}
	}
	let mut left = BUDGET;
	for _ in 0..SCAN {
		let Some((id, height)) = doc.visibility.waiting.pop_front() else {
			break;
		};
		let Some(n) = doc.nodes.get(id) else { continue };
		// If the pane was hidden or detached, its first measurements wait
		// until the boxes return. A skipped auto ancestor, on the other
		// hand, is exactly the path we need to reopen to finish a list.
		if !n.visibility.auto
			|| if n.visibility.ahead {
				!n.visibility.skipped || !in_reach(doc, id)
			} else {
				n.visibility.remembered.is_some()
			}
			|| (!n.layout.has_box
				&& !doc
					.ancestors(id)
					.find_map(|a| {
						let n = &doc.nodes[a];
						n.layout
							.has_box
							.then_some(n.visibility.auto && n.visibility.skipped)
					})
					.unwrap_or(false))
		{
			doc.nodes[id].visibility.waiting = false;
			continue;
		}
		let cost = height.clamp(BUDGET / 3.0, BUDGET);
		if cost > left {
			doc.visibility.waiting.push_front((id, height));
			break;
		}
		left -= cost;
		doc.nodes[id].visibility.waiting = false;
		let mut at = Some(id);
		while let Some(id) = at {
			let n = &mut doc.nodes[id];
			at = n.parent;
			if n.visibility.auto && !n.visibility.probing {
				n.visibility.probing = true;
				doc.visibility.probing.push(id);
				if n.visibility.skipped {
					set_skipped(doc, id, false);
				}
			}
		}
		if left < BUDGET / 3.0 {
			break;
		}
	}
	if !doc.visibility.probing.is_empty() || !doc.visibility.waiting.is_empty() {
		next_measurement(doc);
	}
}

/// Releases what the host batch held back once it committed its fitted
/// geometry: first-measurement boxes (offscreen ones can now use their
/// remembered sizes) and boxes kept laid out though out of reach. The next
/// check judges both again.
pub fn commit_batch(doc: &mut Document) {
	for id in std::mem::take(&mut doc.visibility.measuring) {
		if doc.contains(id) {
			let v = &mut doc.nodes[id].visibility;
			v.measuring = false;
			doc.visibility.moved(id, v);
		}
	}
	for id in std::mem::take(&mut doc.visibility.deferred) {
		if doc.contains(id) {
			let v = &mut doc.nodes[id].visibility;
			v.deferred = false;
			doc.visibility.moved(id, v);
		}
	}
}

/// Skips or lays out `id`'s contents.
fn set_skipped(doc: &mut Document, id: NodeId, skipped: bool) {
	doc.nodes[id].visibility.skipped = skipped;
	restructured(doc, id);
	style::hiding_touched(doc, id);
	doc.mark_layout(id);
	if !skipped {
		style::reveal_skipped(doc, id);
	}
}

/// Records `node`'s new [`used`] `content-visibility` (`was` → `is`): an
/// element turning `auto` starts skipped (its first layout as a placeholder
/// costs nothing; the check that follows lays out the relevant ones), one
/// leaving it lays out its contents.
pub fn styled(doc: &mut Document, node: NodeId, was: K, is: K) {
	let auto = is == K::Auto;
	if auto != (was == K::Auto) {
		let v = &mut doc.nodes[node].visibility;
		v.skipped = auto;
		v.activated = false;
		v.auto = auto;
		if !auto {
			v.remembered = None;
		} else if !v.listed {
			v.listed = true;
			doc.visibility.auto.push(node);
		}
		if auto {
			crate::memo::arrived(doc, node);
		}
		restructured(doc, node);
	}
	style::content_visibility_changed(doc, node, is != K::Visible);
	doc.visibility.moved(node, &mut doc.nodes[node].visibility);
}

/// Holds every `content-visibility: auto` ancestor of `node` relevant
/// ([`Visibility::activated`]), laying out the skipped ones: what a script
/// scrolling to or focusing an element inside needs.
pub fn activate(doc: &mut Document, node: NodeId) {
	if doc.visibility.auto.is_empty() {
		return;
	}
	let mut at = doc.parent(node);
	while let Some(a) = at {
		if doc.nodes[a].visibility.auto {
			doc.nodes[a].visibility.activated = true;
			if doc.nodes[a].visibility.skipped {
				set_skipped(doc, a, false);
			}
		}
		at = doc.parent(a);
	}
}

/// The coordinate origin and clip inherited by `node`'s children.
/// Use one inline chunk per stack frame, so even a deeply nested path
/// never spills the ancestor chain onto the heap.
fn exact_inner(doc: &Document, mut node: NodeId) -> (gfx::Vec2, gfx::Rect) {
	const CHUNK: usize = 32;
	let mut chain = SmallVec::<[NodeId; CHUNK]>::new();
	let (mut content, mut clip) = loop {
		chain.push(node);
		let Some(parent) = layout::layout_parent(doc, node) else {
			break (gfx::Vec2::ZERO, gfx::Rect::from_origin_size(gfx::Vec2::ZERO, doc.viewport));
		};
		if chain.len() == CHUNK {
			break exact_inner(doc, parent);
		}
		node = parent;
	};
	for &id in chain.iter().rev() {
		let n = &doc.nodes[id];
		let origin = content + gfx::Vec2::new(n.layout.x, n.layout.y);
		let axes = clip_axes(n);
		if axes != [false; 2] {
			clip = cut(clip, padding_box(n, origin), axes);
		}
		content = origin - n.scroll;
	}
	(content, clip)
}

impl Document {
	/// The vertical part `[top, bottom]` of `node`'s border box its clip
	/// viewport shows, in px from the border-box top (empty when scrolled or
	/// clipped away, `None` without a measurable range). Reads the layout as
	/// it stands (call after [`Self::update`]); ignores transforms. Painters
	/// that draw only their visible rows read it.
	pub fn visible_part(&self, node: NodeId) -> Option<[f32; 2]> {
		let l = &self.nodes[node].layout;
		if !l.has_box {
			return None;
		}
		let (content, clip) = layout::layout_parent(self, node).map_or_else(
			|| (gfx::Vec2::ZERO, gfx::Rect::from_origin_size(gfx::Vec2::ZERO, self.viewport)),
			|parent| exact_inner(self, parent),
		);
		let (x, y) = (content.x + l.x, content.y + l.y);
		if !y.is_finite()
			|| !clip.y.is_finite()
			|| !clip.h.is_finite()
			|| !l.height.is_finite()
			|| l.height < 0.0
		{
			return None;
		}
		let top = (clip.y - y).clamp(0.0, l.height);
		let across = clip.w > 0.0 && x <= clip.right() && x + l.width >= clip.x;
		if !across {
			return Some([top, top]);
		}
		Some([top, (clip.bottom() - y).clamp(top, l.height)])
	}

	/// Whether `content-visibility` skips `node`'s contents (`hidden`, or
	/// `auto` while not relevant to the user): its descendants have no
	/// boxes, though they show once it is relevant
	/// ([`Self::focus`] or [`Self::scroll_into_view`] on one makes it so).
	/// Reads the layout as it stands (call after [`Self::update`]).
	pub fn skips_contents(&self, node: NodeId) -> bool {
		skips(&self.nodes[node])
	}

	/// Sets when offscreen `content-visibility: auto` boxes within `root` take
	/// their first real size in a virtual item; until then they stand in at
	/// their intrinsic estimates. Visible, selected or activated content never
	/// waits, and other items measure fully as they mount.
	pub fn set_item_measure(&mut self, root: NodeId, measure: ItemMeasure) {
		let v = &mut self.nodes[root].visibility;
		if v.measure != measure {
			v.measure = measure;
			self.visibility.moved(root, v);
		}
	}

	/// Sets whether `content-visibility: auto` and engine virtual containers
	/// follow the clip viewport (`true`, the default) or lay out everything
	/// (`false`: every element relevant, every container wanting all its
	/// items), for full-document captures.
	pub const fn set_lazy(&mut self, lazy: bool) {
		if self.visibility.lazy != lazy {
			self.visibility.lazy = lazy;
			self.visibility.dirty = true;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::Tag;

	/// Appends a `div` with `class` to `parent`.
	fn el(doc: &mut Document, parent: NodeId, class: &str) -> NodeId {
		let node = doc.create(Tag::Div);
		if !class.is_empty() {
			doc.add_class(node, class);
		}
		doc.append(parent, node);
		node
	}

	#[test]
	#[expect(
		clippy::literal_string_with_formatting_args,
		reason = "CSS braces, not format arguments"
	)]
	fn exact_visibility_folds_nested_clips_even_past_the_inline_chunk() {
		let mut doc = Document::new();
		let css = "html,body{margin:0}.port{width:100px;height:100px;overflow:hidden;
			border:4px solid black;transform:translateY(200px)}
			.inner{height:120px;overflow:hidden}.spacer{height:60px}
			.leaf{height:80px}.fixed{position:fixed;top:2px;height:50px;width:10px}";
		assert!(doc.add_sheet("t.css", css).is_empty());
		let body = doc.body();
		let outer = el(&mut doc, body, "port");
		let mut parent = outer;
		for _ in 0..65 {
			parent = el(&mut doc, parent, "");
		}
		let inner = el(&mut doc, parent, "inner");
		el(&mut doc, inner, "spacer");
		let leaf = el(&mut doc, inner, "leaf");
		let fixed = el(&mut doc, inner, "fixed");
		doc.flush();
		assert_eq!(doc.visible_part(leaf), Some([0.0, 40.0]));
		// A transform establishes a fixed containing block but the geometry
		// walk itself must ignore that transform.
		for (port, scroll) in [(outer, 20.0), (inner, 80.0)] {
			doc.set_scroll(port, 0.0, scroll);
			for node in [leaf, fixed] {
				let place = Geometry::default().place(&doc, node).expect("laid-out box");
				let clip = place.clip.exact;
				let gfx::Vec2 { x, y } = place.origin;
				let gfx::Size { w, h } = doc.box_size(node);
				let top = (clip.y - y).clamp(0.0, h);
				let across = clip.w > 0.0 && x <= clip.right() && x + w >= clip.x;
				let bottom = if across {
					(clip.bottom() - y).clamp(top, h)
				} else {
					top
				};
				assert_eq!(doc.visible_part(node), Some([top, bottom]));
			}
		}
	}

	#[test]
	#[expect(
		clippy::literal_string_with_formatting_args,
		reason = "CSS braces, not format arguments"
	)]
	fn collapsing_a_clip_keeps_visibility_measurable_when_its_calc_basis_reaches_zero() {
		let mut doc = Document::new();
		let css = "html,body{margin:0}.port{position:relative;width:100px;height:100px;overflow:\
		           hidden}
			.port.closed{height:0}.leaf{position:absolute;left:0;width:10px;height:30px;
			top:calc(100px * (100% / 100%) - 10px)}";
		assert!(doc.add_sheet("t.css", css).is_empty());
		let body = doc.body();
		let port = el(&mut doc, body, "port");
		let leaf = el(&mut doc, port, "leaf");
		doc.flush();
		assert_eq!(doc.visible_part(leaf), Some([0.0, 10.0]));

		doc.add_class(port, "closed");
		doc.flush();
		assert_eq!(doc.visible_part(leaf), Some([0.0, 0.0]));

		doc.remove_class(port, "closed");
		doc.flush();
		assert_eq!(doc.visible_part(leaf), Some([0.0, 10.0]));
	}

	#[test]
	#[expect(
		clippy::literal_string_with_formatting_args,
		reason = "CSS braces, not format arguments"
	)]
	fn opposite_unbounded_offsets_have_no_measurable_visible_part() {
		let mut doc = Document::new();
		let css = "html,body{margin:0}.port{position:relative;width:100px;height:100px;
			overflow:hidden}.outer,.leaf{position:absolute;left:0;width:10px;height:30px}
			.port.unbounded .outer{top:calc(10px / 0)}
			.port.unbounded .leaf{top:calc(-10px / 0)}";
		assert!(doc.add_sheet("t.css", css).is_empty());
		let body = doc.body();
		let port = el(&mut doc, body, "port");
		let outer = el(&mut doc, port, "outer");
		let leaf = el(&mut doc, outer, "leaf");
		doc.flush();
		assert_eq!(doc.visible_part(leaf), Some([0.0, 30.0]));

		doc.add_class(port, "unbounded");
		doc.flush();
		assert_eq!(doc.visible_part(leaf), None);
	}

	/// A scroller handed a NaN offset (a caller's `0.0 / 0.0`) keeps its
	/// offset on that axis, so what it shows stays measurable.
	#[test]
	fn a_nan_scroll_offset_leaves_the_visible_part_measurable() {
		let mut doc = Document::new();
		#[expect(clippy::literal_string_with_formatting_args, reason = "test CSS contains braces")]
		let css = "html,body{margin:0}.port{height:100px;overflow:auto}.leaf{height:300px}";
		assert!(doc.add_sheet("t.css", css).is_empty());
		let body = doc.body();
		let port = el(&mut doc, body, "port");
		let leaf = el(&mut doc, port, "leaf");
		doc.flush();
		doc.set_scroll(port, 0.0, 40.0);
		doc.set_scroll(port, 0.0, f32::NAN);
		assert_eq!(doc.node(port).scroll, gfx::Vec2::new(0.0, 40.0));
		assert_eq!(doc.visible_part(leaf), Some([40.0, 140.0]));
	}

	/// A 300px scroller of a lead box and a wrapper of `n` groups, each a
	/// plain box with a child and a `content-visibility: auto` item (a 50px
	/// placeholder for 120px of content): `(doc, lead, wrapper, plain, items)`.
	#[expect(
		clippy::literal_string_with_formatting_args,
		reason = "CSS braces, not format arguments"
	)]
	fn groups(n: usize) -> (Document, NodeId, NodeId, Vec<NodeId>, Vec<NodeId>) {
		let mut d = Document::new();
		let errors = d.add_sheet(
			"t.css",
			"html,body{margin:0}.s{overflow:auto;height:300px}.i{content-visibility:auto;\
			 contain-intrinsic-height:auto 50px}.c{height:120px}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let body = d.body();
		let s = el(&mut d, body, "s");
		let lead = el(&mut d, s, "");
		let wrapper = el(&mut d, s, "");
		let mut plain = Vec::new();
		let mut items = Vec::new();
		for _ in 0..n {
			let group = el(&mut d, wrapper, "");
			let p = el(&mut d, group, "");
			el(&mut d, p, "");
			plain.push(p);
			let i = el(&mut d, group, "i");
			el(&mut d, i, "c");
			items.push(i);
		}
		d.flush();
		(d, lead, wrapper, plain, items)
	}

	/// Resizes `lead`, moving the wrapper after it, and flushes: whether a
	/// full check then finds nothing the flush's own checks missed.
	fn lead_to(d: &mut Document, lead: NodeId, px: u32) -> bool {
		d.set_style(lead, format!("height:{px}px"));
		d.flush();
		d.visibility.dirty = true;
		!check(d)
	}

	#[test]
	fn walks_pass_over_what_holds_no_auto_element_until_it_changes() {
		let (mut d, lead, wrapper, plain, items) = groups(8);
		let holds = |d: &Document, n: NodeId| d.nodes[n].visibility.holds;
		assert!(lead_to(&mut d, lead, 3));
		assert!(plain.iter().all(|&p| holds(&d, p) == Holds::No), "nothing inside them");
		assert_eq!(holds(&d, wrapper), Holds::Yes);

		// An `auto` element joining a box known to hold none: the answers of
		// the boxes that reach it go, and the next walk finds it.
		let late = el(&mut d, plain[0], "i");
		el(&mut d, late, "c");
		assert_eq!(holds(&d, plain[0]), Holds::Unknown, "its child list changed");
		assert_eq!(holds(&d, wrapper), Holds::Unknown);
		assert_eq!(holds(&d, plain[7]), Holds::No, "nothing changed inside");
		d.flush();
		assert!(!d.skips_contents(late), "in view: laid out");
		assert!(lead_to(&mut d, lead, 3000), "the walk inside the wrapper found the new element");
		assert!(d.skips_contents(late) && items.iter().all(|&i| d.skips_contents(i)));
		assert!(lead_to(&mut d, lead, 3003));
		assert_eq!(holds(&d, plain[0]), Holds::Yes);
		assert!(lead_to(&mut d, lead, 0));
		assert!(!d.skips_contents(late) && !d.skips_contents(items[0]), "back in view");

		// Leaving `auto` changes what the boxes above it hold too.
		d.remove_class(late, "i");
		d.flush();
		assert!(lead_to(&mut d, lead, 3));
		assert_eq!(holds(&d, plain[0]), Holds::No);
		assert!(lead_to(&mut d, lead, 3000));
		assert!(d.node(late).layout.has_box && items.iter().all(|&i| d.skips_contents(i)));
	}

	#[test]
	fn a_batch_moving_content_out_of_reach_and_back_keeps_its_layout() {
		let (mut d, lead, _, _, items) = groups(8);
		let first = items[0];
		let content = d.node(first).children[0];
		assert!(!d.skips_contents(first) && d.node(content).layout.has_box);

		// A provisional layout pushes the item far out of reach; the next,
		// before the commit, brings it back: it never drops its layout.
		d.begin_layout_batch();
		d.set_style(lead, "height:3000px");
		d.flush();
		assert!(!d.skips_contents(first), "kept laid out until the commit");
		assert!(d.node(content).layout.has_box);
		d.set_style(lead, "height:3px");
		d.flush();
		d.end_layout_batch();
		assert!(!d.skips_contents(first) && d.node(content).layout.has_box);

		// Still out of reach when the batch commits: skipped then.
		d.begin_layout_batch();
		d.set_style(lead, "height:3000px");
		d.flush();
		assert!(!d.skips_contents(first));
		d.end_layout_batch();
		assert!(d.skips_contents(first) && !d.node(content).layout.has_box);
	}

	#[test]
	fn a_paced_item_measures_offscreen_descendants_across_frames_not_forced_layouts() {
		let mut d = Document::new();
		d.set_viewport(200.0, 100.0, 1.0);
		let css = "html,body{margin:0}.port{height:100px;overflow:auto}.lazy{content-visibility:\
		           auto;contain-intrinsic-height:auto 12px}.row{height:40px}";
		assert!(d.add_sheet("t.css", css).is_empty());
		let body = d.body();
		let port = el(&mut d, body, "port");
		let list = el(&mut d, port, "");
		d.sync_items(list, crate::ItemSelection::Mount, [(0, 0)], |_, _| 400.0);
		let item = el(&mut d, list, "");
		d.set_item_measure(item, ItemMeasure::Paced);
		let first = el(&mut d, item, "row");
		let mut rows = vec![first];
		for _ in 0..24 {
			let group = el(&mut d, item, "lazy");
			for _ in 0..4 {
				let line = el(&mut d, group, "lazy");
				rows.push(el(&mut d, line, "row"));
			}
		}
		d.set_mounted_items(list, 0, &[item]);
		for _ in 0..8 {
			d.begin_layout_batch();
			d.flush();
			d.end_layout_batch();
		}
		assert!(d.node(first).layout.has_box);
		let full = 97.0 * 40.0;
		assert!(d.item_extent(list, 0).px < full, "extra fits do not spend a new frame's budget");
		let last = *rows.last().unwrap();
		assert!(!d.node(last).layout.has_box, "the distant tail is not measured on mount");

		// Read inside the item before its older groups have their final
		// heights. The same row should stay on that line as probes settle.
		let top = d.item_extent(list, 0).px * 0.65;
		d.set_scroll(port, 0.0, top);
		d.flush();
		let y = |d: &Document, row| d.offset_in(row, port)[1] - d.node(port).scroll[1];
		let read = rows
			.into_iter()
			.find(|&row| d.node(row).layout.has_box && (0.0..100.0).contains(&y(&d, row)))
			.expect("a real visible row");
		let at = y(&d, read);
		for _ in 0..64 {
			d.update(0.0);
		}
		assert!((y(&d, read) - at).abs() < 0.5, "older measurements preserve the reading line");
		assert_eq!(d.item_extent(list, 0).px, full, "nested first measurements reach the item");
		assert!(!d.node(last).layout.has_box, "a completed probe releases its offscreen path");
	}

	#[test]
	fn an_item_measured_near_keeps_its_estimates_until_they_come_into_reach() {
		let mut d = Document::new();
		d.set_viewport(200.0, 100.0, 1.0);
		let css = "html,body{margin:0}.port{height:100px;overflow:auto}.lazy{content-visibility:\
		           auto;contain-intrinsic-height:auto 20px}.row{height:40px}";
		assert!(d.add_sheet("t.css", css).is_empty());
		let body = d.body();
		let port = el(&mut d, body, "port");
		let list = el(&mut d, port, "");
		d.sync_items(list, crate::ItemSelection::Mount, [(0, 0)], |_, _| 400.0);
		let item = el(&mut d, list, "");
		d.set_item_measure(item, ItemMeasure::Near);
		let rows: Vec<_> = (0..200)
			.map(|_| {
				let line = el(&mut d, item, "lazy");
				el(&mut d, line, "row")
			})
			.collect();
		d.set_mounted_items(list, 0, &[item]);
		for _ in 0..64 {
			d.update(0.0);
		}
		let measured = |d: &Document| {
			rows
				.iter()
				.filter(|&&row| d.node(row).layout.has_box)
				.count()
		};
		let near = measured(&d);
		assert!((3..40).contains(&near), "{near} rows laid out near the view");
		let extent = d.item_extent(list, 0).px;
		assert!((200.0 * 20.0..200.0 * 30.0).contains(&extent), "the rest stand in: {extent}");
		let last = *rows.last().unwrap();
		d.set_scroll(port, 0.0, extent);
		d.flush();
		assert!(d.node(last).layout.has_box, "scrolling to one lays it out");
		assert!(d.item_extent(list, 0).px > extent, "at its real height");
	}

	#[test]
	fn a_flush_that_moves_nothing_checks_nothing() {
		let (mut d, lead, _, _, items) = groups(8);
		assert!(lead_to(&mut d, lead, 3));
		let skipped = |d: &Document| {
			items
				.iter()
				.map(|&i| d.skips_contents(i))
				.collect::<Vec<_>>()
		};
		let before = skipped(&d);
		let walk = d.visibility.walk;
		// A repaint moves no box and scrolls nothing.
		d.mark_paint(items[0]);
		d.flush();
		assert!(!d.visibility.pending());
		assert_eq!(d.visibility.walk, walk, "no walk");
		assert_eq!(skipped(&d), before);
		// A move is checked again.
		assert!(lead_to(&mut d, lead, 6));
		assert!(d.visibility.walk > walk);
	}
}
