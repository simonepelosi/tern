//! Box layout: block, flex, grid, inline, table and positioned boxes.
//!
//! Block (with margin collapsing and floats), flex, grid and absolute
//! positioning through `stencil-layout` over the document arena, plus
//! inline formatting contexts (text runs and atomic inline boxes via
//! [`crate::text`]), tables, list markers, replaced content, leaves sized by
//! their [`crate::Painted::measure`] and `position: fixed`.
//!
//! Geometry conventions (read by paint and input):
//! - every box that is not inside an inline formatting context has `x`/`y`
//!   relative to its layout parent's border-box origin (pre-transform,
//!   pre-scroll), in CSS px; the layout parent is [`layout_parent`] (the DOM
//!   parent, except `position: fixed` boxes, which are relative to the root at
//!   viewport coordinates, and nodes inside inline formatting contexts); an
//!   absolute box whose containing block is an inline element, which has no
//!   box, has the IFC holder for its layout parent;
//! - an inline element (`display: inline`) has no box of its own: its content
//!   is part of the nearest block ancestor's [`InlineLayout`] (the IFC root)
//!   and its fragments come from [`InlineLayout::span_rects`]; atomic inline
//!   boxes (inline-block/flex, `svg`, …) and floats inside an IFC get `x`/`y`
//!   relative to the IFC holder's border box;
//! - [`NodeLayout::inline`] is the node's own IFC; [`NodeLayout::anonymous`]
//!   holds the IFCs of anonymous boxes the node owns (text directly in a
//!   flex/grid container, inline runs between block children). Both kinds have
//!   `origin` relative to the owner's border box and are read identically;
//! - `scroll_width`/`scroll_height` are the scrollable overflow extents
//!   (content plus padding) of the padding box.
//!
//! A text-only change can replace a lone `nowrap` run without relayout
//! when intrinsic sizes, line boxes and fragments stay the same. The
//! text and layout revisions let consumers distinguish glyph changes
//! from reflow.
//!
//! Relayout happens only when [`LayoutState::dirty`] is set; nodes flagged
//! [`crate::Dirty::LAYOUT`] (found through
//! [`crate::Dirty::LAYOUT_DESCENDANT`]) rebuild their converted style and
//! structure and clear the layout caches along their ancestor chain, so clean
//! subtrees are answered from cache. An ancestor's structure is rebuilt
//! only when the chain reaches it through a child whose place in it may
//! have changed (one restyled, or inline content), and an anonymous box
//! whose content was built again keeps its shaped text when the content
//! came out the same. A pass that finds no flagged node lays nothing out.
//! Output is written only below boxes
//! on the chain of a change or inside which a layout was written this
//! pass; a clean subtree keeps its [`NodeLayout`]s, so an edit costs its
//! ancestor chain and its own subtree, whatever the document's size
//! ([`crate::FlushTimes`] counts the boxes). Nothing is flagged above a
//! `display: none` ancestor ([`Document::mark_layout`]).
//!
//! The chain stops at a relayout boundary that was not restyled itself: a
//! box whose ancestors never read its layout (`display: none`, or laid out
//! after the flow: `position: fixed`, or absolute against a containing
//! block further up), or an absolutely positioned child of a block, flex or
//! grid container whose border-box size comes from its style alone
//! (definite `width`/`height`, or both insets of an axis it stretches
//! across), or a flex or grid item its container sizes without its content
//! (every request since a change last ran through it fixed both its
//! dimensions, as for a `flex: 1; min-height: 0` pane of a definite
//! column). After the root pass, the latter two's last layout request is
//! repeated from its stored input;
//! when its size, its scrollable overflow as its parent sees it or, in the
//! flow, its baselines change,
//! the chain above it is invalidated up to the next boundary (or the root)
//! and laid out in turn, so the result matches a full relayout. A restyled
//! box stays such a boundary when its restyle changed only what its parent
//! places it by (px start insets over `auto` end insets: it is moved in
//! place) or its padding and borders inside an unchanged `border-box`; a
//! move counts as changed unless the box stays inside its parent's padding
//! box. An item in the flow flagged for layout stays a boundary when
//! nothing its parent reads of it changed (its children or content did).
//! Flex and grid items cache their sizes without margin-collapsing
//! metadata, which those containers never read. A layout that took part in
//! its parent's floats is not cached at all ([`stencil_layout::Floats`]).
//!
//! A float that is a block container's child among block boxes alone is a
//! block-level child of its own; one among inline content (or inside an
//! inline element) goes into that content's anonymous box, which places it
//! as its lines reach it.

mod convert;
mod inline;
mod table;
#[cfg(test)]
#[allow(clippy::literal_string_with_formatting_args, reason = "test CSS contains braces")]
mod tests;
mod tree;
use std::{cell::Cell, rc::Rc};

use slotmap::SlotMap;
pub use stencil_layout::AvailableSpace;
pub(crate) use tree::{place_layer_anchors, place_over, release_placement};

use self::inline::AnonBox;
pub use self::inline::Fragments;
use crate::{
	ComputedStyle, Dirty, Document, NodeId,
	gfx::{Insets, Rect, Size, Vec2},
	text,
};

slotmap::new_key_type! {
	/// Handle to an anonymous inline-formatting box.
	struct AnonKey;
}

/// Per-node layout output.
#[derive(Clone, Debug, Default)]
pub struct NodeLayout {
	/// Border-box left relative to the layout parent's border-box origin, CSS
	/// px.
	pub x: f32,
	/// Border-box top relative to the layout parent's border-box origin, CSS px.
	pub y: f32,
	/// Border-box width.
	pub width: f32,
	/// Border-box height.
	pub height: f32,
	/// Border widths (top, right, bottom, left).
	pub border: Insets,
	/// Padding (top, right, bottom, left).
	pub padding: Insets,
	/// Used margins (top, right, bottom, left).
	pub margin: Insets,
	/// Scrollable overflow width (content plus padding) of the padding box.
	pub scroll_width: f32,
	/// Scrollable overflow height of the padding box.
	pub scroll_height: f32,
	/// Whether the node generates a box this frame (`display: none` and inline
	/// elements do not).
	pub has_box: bool,
	/// Inline content, when this node is an inline formatting context root.
	pub inline: Option<Box<InlineLayout>>,
	/// Inline formatting contexts of anonymous boxes owned by this node, in
	/// document order (origins relative to this node's border box).
	pub anonymous: Vec<InlineLayout>,
	/// Publication stamp for `inline` and `anonymous`. Paint can run against
	/// these layouts before the next build bumps its content generations.
	pub(crate) inline_revision: u64,
	/// Symbol drawn instead of text by a `disc`/`circle`/`square` outside
	/// `::marker` box.
	pub symbol: Option<MarkerSymbol>,
	/// The node `x`/`y` are relative to.
	parent: Option<NodeId>,
	/// Which of the `parent`'s inline formatting contexts (its `inline`, then
	/// its `anonymous`) held this inline-level node when last laid out:
	/// [`inline_layout`] finds it without scanning a holder of many runs.
	ifc: u32,
	/// Last layout pass that changed this node's or a descendant's geometry
	/// or laid-out availability. Kept even when skipped contents shed state.
	revision: u64,
	/// Last change to source or shaped text in this node's DOM subtree.
	text_revision: u64,
	/// Internal per-node layout state.
	data: tree::Slot,
}

impl NodeLayout {
	fn inline_changed(&mut self) {
		self.inline_revision = self.inline_revision.wrapping_add(1);
	}

	/// Whether `content-visibility` skips the node's contents this layout
	/// (it is a placeholder box; nothing below it has a box).
	pub(crate) fn skipped(&self) -> bool {
		self.data.kind == tree::Kind::Skipped
	}

	/// Whether the box was laid out out of flow (`position: absolute` or
	/// `fixed`). Virtual items retain their natural in-flow measurements.
	pub(crate) fn out_of_flow(&self) -> bool {
		self.data.absolute || self.data.fixed
	}

	/// Whether this box holds positioned descendants whose layout origin
	/// may be relative to a box outside it.
	pub fn has_out_of_flow_descendants(&self) -> bool {
		self.data.escapes
	}

	/// Resolved margins (top, right, bottom, left) as last laid out.
	pub(crate) fn margins(&self) -> Insets {
		let m = self.data.unrounded.margin;
		Insets::new(m.top, m.right, m.bottom, m.left)
	}
}

/// Shape of a list marker symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolShape {
	/// Filled ellipse.
	Disc,
	/// 1px stroked ellipse.
	Circle,
	/// Filled rectangle.
	Square,
}

/// A list marker symbol painted in the marker's `color`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarkerSymbol {
	/// What to draw.
	pub shape: SymbolShape,
	/// Border box relative to the marker's border box.
	pub rect:  Rect,
}
/// Laid-out inline content of an IFC root.
#[derive(Clone, Debug)]
pub struct InlineLayout {
	/// Shaped, wrapped paragraph; positions relative to `origin`.
	pub paragraph: Rc<text::Paragraph>,
	/// Span index → the node that produced it (a text node, an inline element,
	/// or an atomic inline box). Text runs are styled by their node's parent
	/// element; runs whose span is an element (the holder's strut or the
	/// ellipsis) use that element's style.
	pub spans:     Vec<NodeId>,
	/// Content origin of the formatting context inside the owner's border box:
	/// where the lines are placed from, so past the content edge when it holds
	/// the offset of a centered or right-aligned line.
	pub origin:    Vec2,
	/// Inline elements with their span ranges and box edges.
	elements:      Vec<inline::InlineElement>,
	/// The paragraph's stops united per span run and line.
	segments:      Vec<inline::Segment>,
	/// Where each line's `segments` begin, plus their end.
	lines:         Vec<u32>,
	/// Where each node's fragments are, sorted by node.
	placements:    Vec<inline::Placement>,
	/// The corners of the union of the paragraph's caret stop boxes
	/// ([`Self::stop_bounds`]), once asked for.
	stop_bounds:   Cell<Option<[Vec2; 2]>>,
}

impl InlineLayout {
	/// Laid-out `paragraph` over `spans` (span index → node) and inline
	/// `elements`, at `origin`, with its fragments indexed by node.
	fn new(
		paragraph: Rc<text::Paragraph>,
		spans: Vec<NodeId>,
		origin: Vec2,
		elements: Vec<inline::InlineElement>,
	) -> Self {
		let mut layout = Self {
			segments: Vec::with_capacity(paragraph.lines.len()),
			lines: Vec::with_capacity(paragraph.lines.len() + 1),
			placements: Vec::with_capacity(elements.len() + spans.len()),
			paragraph,
			spans,
			origin,
			elements,
			stop_bounds: Cell::new(None),
		};
		inline::index_fragments(&mut layout);
		layout
	}

	/// Lays out other content in place of this one's: [`Self::new`] in the
	/// existing buffers.
	fn replace(
		&mut self,
		paragraph: Rc<text::Paragraph>,
		spans: &[NodeId],
		origin: Vec2,
		elements: &[inline::InlineElement],
	) {
		self.origin = origin;
		self.spans.clear();
		self.spans.extend_from_slice(spans);
		self.elements.clear();
		self.elements.extend_from_slice(elements);
		self.paragraph = paragraph;
		self.stop_bounds.set(None);
		inline::index_fragments(self);
	}

	/// The top-left and bottom-right corners of the union of the
	/// paragraph's caret stop boxes ([`text::Paragraph::stop_boxes`]) from
	/// `origin`; infinitely inverted without any. Worked out once: hit tests
	/// bound content by it every time a box around moves.
	pub(crate) fn stop_bounds(&self) -> [Vec2; 2] {
		if let Some(bounds) = self.stop_bounds.get() {
			return bounds;
		}
		let para = &self.paragraph;
		let mut bounds = [Vec2::splat(f32::INFINITY), Vec2::splat(f32::NEG_INFINITY)];
		for line in 0..para.lines.len() {
			for (_, r) in para.stop_boxes(line) {
				bounds = [bounds[0].min(r.origin()), bounds[1].max(r.max())];
			}
		}
		self.stop_bounds.set(Some(bounds));
		bounds
	}

	/// The published glyphs usually belong to the same cached layout, requiring
	/// no scan.
	fn has_paragraph(&self, paragraph: &Rc<text::Paragraph>) -> bool {
		Rc::ptr_eq(&self.paragraph, paragraph) || self.paragraph == *paragraph
	}

	/// Raster bounds in the holder's border box. Trimming and tight line
	/// heights shorten the paragraph, not the font's ascenders and descenders.
	pub(crate) fn paint_bounds(&self) -> Rect {
		let p = &self.paragraph;
		let width = p
			.lines
			.iter()
			.map(|line| line.width)
			.fold(p.width, f32::max);
		let mut bounds = Rect::new(0.0, 0.0, width, p.height);
		for segment in &self.segments {
			bounds = bounds.union(&segment.rect);
		}
		p.physical_rect(bounds) + self.origin
	}

	/// Fragments of a node's inline content relative to the owner's border
	/// box, one rect per line it touches, top to bottom: text nodes
	/// and atomic boxes give their content area; inline elements the union
	/// of their content expanded by their padding and border (for
	/// backgrounds, borders and hit testing). Visits only the lines the node
	/// is on.
	pub fn span_rects(&self, node: NodeId) -> Fragments<'_> {
		inline::span_rects(self, node)
	}

	/// Whether `node` contributes content to this formatting context,
	/// including inline elements with no edge spacer span of their own.
	pub fn contains(&self, node: NodeId) -> bool {
		self
			.placements
			.binary_search_by_key(&node, |placement| placement.node)
			.is_ok()
	}
}

/// Compares line boxes, not glyphs or caret stops within a fragment.
fn same_line_geometry(a: &text::Paragraph, b: &text::Paragraph) -> bool {
	a.writing_mode == b.writing_mode
		&& a.physical_point(0.0, 0.0) == b.physical_point(0.0, 0.0)
		&& a.width == b.width
		&& a.height == b.height
		&& a.lines.len() == b.lines.len()
		&& a.lines.iter().zip(&b.lines).all(|(a, b)| {
			(a.y, a.height, a.baseline, a.width) == (b.y, b.height, b.baseline, b.width)
				&& a.boxes == b.boxes
		})
}

/// Document-wide layout state.
#[derive(Default)]
pub struct LayoutState {
	/// Something needs relayout.
	pub dirty:     bool,
	/// Inline runs in block/flex/grid containers. Keep only a pointer in
	/// vacant slots after a large document closes, not a full layout cache.
	anon:          SlotMap<AnonKey, Box<AnonBox>>,
	/// Relayout pass counter (stamps visited nodes).
	pass:          u64,
	/// Counts the builds of boxes' child lists, which can run more than once
	/// a pass ([`tree::BoxData::lists`]).
	lists:         u64,
	/// Scratch list of dirty nodes, reused across passes.
	dirty_nodes:   Vec<NodeId>,
	/// Pending text-only changes, each listed once until the next layout.
	text_dirty:    Vec<NodeId>,
	/// Source and shaped text changes use a separate clock from box layout.
	text_revision: u64,
	/// The [`text::FontSystem::cascade_generation`] the text was shaped at.
	cascade:       u64,
	/// The viewport size the root was last laid out against: a pass that
	/// finds no dirty node lays nothing out while it stands.
	viewport:      Size,
	/// The `calc()` expressions behind converted styles' handles.
	calcs:         convert::Calcs,
	/// Converted styles recent boxes share ([`tree::SharedStyle`]).
	shared:        tree::StyleShare,
	/// Reusable item and track buffers for the layout algorithms.
	scratch:       stencil_layout::Scratch,
}

impl LayoutState {
	/// Counts layout passes: two reads with the same count saw no layout in
	/// between.
	pub(crate) const fn pass(&self) -> u64 {
		self.pass
	}

	/// Frees the anonymous boxes and `calc()` handles of a node being freed,
	/// laid out as `layout`.
	pub(crate) fn freed(&mut self, layout: &NodeLayout) {
		for &k in &layout.data.anons {
			self.anon.remove(k);
		}
		self.calcs.release(&layout.data.calcs);
	}
}

/// Shapes all text again once fonts registered since changed which faces
/// its characters take ([`text::FontSystem::cascade_generation`]), so the
/// boxes drawn for characters no face had become glyphs. Painted content
/// repaints too (and measuring content lays out again): it may shape text
/// of its own.
pub(crate) fn sync_fonts(doc: &mut Document) {
	crate::style::sync_length_fonts(doc);
	let cascade = doc.fonts.cascade_generation();
	if doc.layout.cascade == cascade {
		return;
	}
	doc.layout.cascade = cascade;
	let holders: Vec<NodeId> = doc
		.layout
		.anon
		.values_mut()
		.map(|anon| {
			anon.invalidate();
			anon.holder
		})
		.collect();
	for holder in holders {
		if doc.contains(holder) {
			doc.relayout(holder);
		}
	}
	let painted: Vec<(NodeId, bool)> = doc
		.nodes
		.iter()
		.filter_map(|(id, n)| Some((id, n.painted.as_ref()?.measures.get())))
		.collect();
	for (id, measures) in painted {
		if measures {
			doc.relayout(id);
		} else {
			doc.mark_repaint(id);
		}
	}
	doc.bump();
}

/// Recomputes geometry when anything is dirty; marks paint dirty for
/// moved/resized boxes.
pub(crate) fn layout(doc: &mut Document) {
	tree::run(doc);
}

/// The node whose border box `node`'s `x`/`y` are relative to.
pub fn layout_parent(doc: &Document, node: NodeId) -> Option<NodeId> {
	doc.nodes[node].layout.parent.or_else(|| doc.parent(node))
}

/// The inline formatting context containing text node, inline element or
/// atomic inline box `node`: its owner and the layout.
pub fn inline_layout(doc: &Document, node: NodeId) -> Option<(NodeId, &InlineLayout)> {
	let n = &doc.nodes.get(node)?.layout;
	let owner = n.parent?;
	let l = &doc.nodes.get(owner)?.layout;
	let ifc = l
		.inline
		.as_deref()
		.into_iter()
		.chain(&l.anonymous)
		.nth(n.ifc as usize)?;
	ifc.contains(node).then_some((owner, ifc))
}

/// The computed style of `node`, held apart from the document while layout
/// mutates it.
fn computed(doc: &Document, node: NodeId) -> Rc<ComputedStyle> {
	Rc::clone(&doc.nodes[node].style.computed)
}

/// The last layout and scroll state used by transform-independent geometry
/// reads. Compare only after flushing any pending layout changes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacementEpoch {
	layout:   u64,
	pass:     u64,
	scroll:   u64,
	viewport: Size,
}

impl Document {
	/// The placement and clip inputs of the last layout, ignoring transforms.
	///
	/// A layout pass can change overflow clipping or a virtual item model
	/// without publishing different boxes. Include it as well as the
	/// root's layout revision: equal keys permit skipping those reads.
	pub fn placement_epoch(&self) -> PlacementEpoch {
		PlacementEpoch {
			layout:   self.layout_revision(self.root()),
			pass:     self.layout.pass,
			scroll:   self.scroll_epoch,
			viewport: self.viewport,
		}
	}

	/// Revision of the last published layout change in `node`'s DOM subtree.
	///
	/// Changes when geometry or laid-out availability changes, including
	/// descendants becoming available under `content-visibility`. Unrelated
	/// layout passes and painting leave it unchanged. Read after flushing
	/// layout; a revision of zero means no layout has been published yet.
	pub fn layout_revision(&self, node: NodeId) -> u64 {
		self.nodes[node].layout.revision
	}

	/// Revision of source text or shaped paragraphs in `node`'s DOM subtree.
	/// Use with [`Self::layout_revision`] for positions inside text; read
	/// after flushing so the shapes match the source.
	pub fn text_revision(&self, node: NodeId) -> u64 {
		self.nodes[node].layout.text_revision
	}

	/// Records a source or shaped text change along the DOM ancestor chain.
	pub(crate) fn changed_text(&mut self, node: NodeId) -> u64 {
		self.layout.text_revision += 1;
		let revision = self.layout.text_revision;
		self.stamp_text(node, revision);
		revision
	}

	/// Shares a text revision with all nodes whose inline content changed.
	fn stamp_text(&mut self, node: NodeId, revision: u64) {
		let mut at = Some(node);
		while let Some(n) = at {
			let node = &mut self.nodes[n];
			if node.layout.text_revision >= revision {
				break;
			}
			node.layout.text_revision = revision;
			at = node.parent;
		}
	}

	/// Defer a text change until styles are current, to see if shaping it
	/// again leaves its geometry and the layout caches intact.
	pub(crate) fn relayout_text(&mut self, node: NodeId) {
		if !self.nodes[node].layout.data.visible {
			self.mark_layout(node);
			return;
		}
		self.changed(node);
		self.mark_repaint(node);
		let dirty = &mut self.nodes[node].dirty;
		if !dirty.contains(Dirty::TEXT) {
			dirty.insert(Dirty::TEXT);
			self.layout.text_dirty.push(node);
		}
		self.layout.dirty = true;
	}

	/// Whether a glyph capture can use the last published paragraphs for
	/// `target` without a layout pass. The caller may use the last published
	/// styles on the path to `target` for the old presentation; the other
	/// spans sharing its lines must be current. Unrelated changes can move the
	/// destination next frame, but do not change the old presentation origin.
	pub fn has_retained_glyph_layout(&self, target: NodeId) -> bool {
		if self.layout.viewport != self.viewport
			|| self.layout.cascade != self.fonts.cascade_generation()
		{
			return false;
		}
		let path: smallvec::SmallVec<[NodeId; 16]> = self.inclusive_ancestors(target).collect();
		if path.last().copied() != Some(self.root())
			|| path
				.iter()
				.any(|&id| self.nodes[id].dirty.intersects(Dirty::LAYOUT | Dirty::TEXT))
		{
			return false;
		}
		let usable = |holder: NodeId, inline: &InlineLayout| {
			!self.nodes[holder]
				.dirty
				.intersects(Dirty::LAYOUT | Dirty::LAYOUT_DESCENDANT)
				&& inline.spans.iter().all(|&span| {
					self.nodes.get(span).is_some_and(|n| {
						!n.dirty.intersects(Dirty::LAYOUT | Dirty::TEXT)
							&& (n.is_text() || path.contains(&span) || !self.styles_pending(span))
					})
				})
		};
		let mut found = match inline_layout(self, target) {
			Some((holder, inline)) if !usable(holder, inline) => return false,
			Some(_) => true,
			None => false,
		};
		let mut stack = smallvec::SmallVec::<[NodeId; 16]>::new();
		stack.push(target);
		while let Some(id) = stack.pop() {
			let n = &self.nodes[id];
			if n
				.dirty
				.intersects(Dirty::LAYOUT | Dirty::LAYOUT_DESCENDANT | Dirty::TEXT)
				|| (id != target && !n.is_text() && self.styles_pending(id))
			{
				return false;
			}
			for inline in n
				.layout
				.inline
				.as_deref()
				.into_iter()
				.chain(&n.layout.anonymous)
			{
				if !usable(id, inline) {
					return false;
				}
				found = true;
			}
			stack.extend_from_slice(&n.children);
		}
		found
	}

	/// Whether the last layout pass rendered `node`: `false` below a
	/// `display: none` element, inside the contents `content-visibility`
	/// skips, and for a node never laid out. Unless a layout ran since, this
	/// is whether the last frame could show it.
	pub fn rendered(&self, node: NodeId) -> bool {
		self.nodes[node].layout.data.visible
	}

	/// Whether the last frame painted `node` itself:
	/// [`rendered`](Self::rendered) (so not below `display: none` or a
	/// `[hidden]` element) and its computed `visibility` is `visible` (not
	/// `hidden` or `collapse`). A `visibility: hidden` element keeps its box and
	/// space but paints and hit-tests nothing of its own.
	pub fn visible(&self, node: NodeId) -> bool {
		self.rendered(node)
			&& self.nodes[node]
				.style
				.computed
				.is(crate::css::Property::Visibility, crate::css::Keyword::Visible)
	}

	/// Whether layout-dependent callbacks can read real content geometry,
	/// rather than a skipped placeholder or an element outside the render tree.
	pub fn layout_ready(&self, node: NodeId) -> bool {
		let node = &self.nodes[node];
		node.layout.has_box && !crate::visibility::skips(node)
	}

	/// Records a published geometry change along the DOM ancestor chain.
	/// Each ancestor is visited at most once per layout pass.
	fn changed_layout(&mut self, node: NodeId) {
		self.container_geometry_changed(node);
		let revision = self.layout.pass;
		let mut at = Some(node);
		while let Some(n) = at {
			let node = &mut self.nodes[n];
			if node.layout.revision == revision {
				break;
			}
			node.layout.revision = revision;
			at = node.parent;
		}
	}

	/// Border-box size (`offsetWidth`/`offsetHeight`) from the last layout.
	pub fn box_size(&self, node: NodeId) -> Size {
		let l = &self.nodes[node].layout;
		Size::new(l.width, l.height)
	}

	/// Padding-box size (`clientWidth`/`clientHeight`; overlay scrollbars take
	/// no space) from the last layout.
	pub fn client_size(&self, node: NodeId) -> Size {
		let l = &self.nodes[node].layout;
		Size::new(
			(l.width - l.border.horizontal()).max(0.0),
			(l.height - l.border.vertical()).max(0.0),
		)
	}

	/// Content-box size (the padding box less the padding) from the last
	/// layout: the room a box gives its children.
	pub fn content_size(&self, node: NodeId) -> Size {
		let Size { w, h } = self.client_size(node);
		let padding = &self.nodes[node].layout.padding;
		Size::new((w - padding.horizontal()).max(0.0), (h - padding.vertical()).max(0.0))
	}

	/// Scrollable size (`scrollWidth`/`scrollHeight`): at least the client
	/// size.
	pub fn scroll_size(&self, node: NodeId) -> Size {
		let Size { w, h } = self.client_size(node);
		let l = &self.nodes[node].layout;
		Size::new(l.scroll_width.max(w), l.scroll_height.max(h))
	}

	/// Border-box offset through layout and scrolling, ignoring transforms.
	/// Subtracts each layout parent's scroll, including `ancestor`'s, but
	/// not `node`'s own scroll. For ancestor-content coordinates, add the
	/// ancestor's scroll back. Like [`Self::offset_in`], walks to the root
	/// when `ancestor` is not on the layout-parent chain.
	pub fn scrolled_offset_in(&self, node: NodeId, ancestor: NodeId) -> Vec2 {
		let mut at = node;
		let mut offset = Vec2::ZERO;
		while at != ancestor {
			let l = &self.nodes[at].layout;
			offset += Vec2::new(l.x, l.y);
			match layout_parent(self, at) {
				Some(parent) => {
					offset -= self.nodes[parent].scroll;
					at = parent;
				},
				None => break,
			}
		}
		offset
	}

	/// Offset of `node`'s border box from `ancestor`'s border box, summing
	/// layout offsets (pre-transform, pre-scroll; like chained `offsetTop`).
	/// Sums up to the root when `ancestor` is not on the layout-parent chain.
	pub fn offset_in(&self, node: NodeId, ancestor: NodeId) -> Vec2 {
		let mut at = node;
		let mut offset = Vec2::ZERO;
		while at != ancestor {
			let l = &self.nodes[at].layout;
			offset += Vec2::new(l.x, l.y);
			match layout_parent(self, at) {
				Some(parent) => at = parent,
				None => break,
			}
		}
		offset
	}
}
