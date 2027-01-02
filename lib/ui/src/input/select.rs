//! Document text selection in `user-select: text` regions: pointer selection
//! by character, word (double click) and paragraph (triple click), the
//! per-text-node ranges paint highlights, and copying.
//!
//! Positions are `(text node, byte offset)`, found by hit-testing the inline
//! formatting context ([`crate::layout::InlineLayout`]) under the pointer.
//!
//! Copying joins the selected text of each line box, a line break between
//! lines (a blank line where the document's [`SelectionSerializer`] spaces
//! blocks apart), tabs between table cells, and indents nested list items
//! under their parent's marker. An element covered whole copies its
//! [`Document::set_copy_text`] in place of its content; an element with a
//! [`Document::set_copy_source`] copies the source of what is selected in
//! it; one with [`Document::set_copy_marks`] copies its text between them.
//!
//! An element with copy text that draws no text (a typeset formula) can hold
//! an end of the selection: a position before it has offset 0, one after it
//! offset 1 ([`Document::atom_text`]). Pointers never place one there;
//! selecting a whole element or paragraph does.
//!
//! An element painting its own text ([`Document::set_painted_text`], a
//! terminal's cells) takes part as laid-out text does: positions inside it
//! are its offsets at the element, it highlights what the selection covers
//! of it and copies that among the rest.

use std::{borrow::Cow, cell::OnceCell, cmp::Ordering, ops::Range, ptr, rc::Rc};

use smallvec::SmallVec;
use stencil_hash::HashMap;
use stencil_textbuf::segment;

use super::{
	CopyMarks, Drag, PaintedText, Selection, SelectionSerializer, SourceCopy, TextPos, Unit,
};
use crate::{
	Document, NodeId, NodeKind, Tag,
	css::{Keyword, Property, PseudoElement},
	gfx,
	layout::{InlineLayout, inline_layout},
	paint,
};

/// The text of `node` when it is a live text node.
fn text_of(doc: &Document, node: NodeId) -> Option<&str> {
	match &doc.nodes.get(node)?.kind {
		NodeKind::Text(text) => Some(text),
		NodeKind::Element(_) => None,
	}
}

/// The text element `node` paints itself ([`Document::set_painted_text`]).
fn painted_text(doc: &Document, node: NodeId) -> Option<&Rc<dyn PaintedText>> {
	doc.nodes.get(node)?.input.painted_text.as_ref()
}

/// See [`Document::atom_text`].
fn atom_of(doc: &Document, node: NodeId) -> Option<&str> {
	let copy = doc
		.nodes
		.get(node)?
		.input
		.copy_text
		.as_deref()
		.filter(|copy| !copy.is_empty())?;
	(first_text(doc, node).is_none() && shown(doc, node) && selectable(doc, node)).then_some(copy)
}

/// The positions around all of `node`, a text node or an atom ([`atom_of`]).
fn whole(doc: &Document, node: NodeId) -> Option<(TextPos, TextPos)> {
	let end = text_of(doc, node)
		.map(str::len)
		.or_else(|| atom_of(doc, node).map(|_| 1))?;
	Some((TextPos::new(doc, node, 0), TextPos::new(doc, node, end)))
}

/// Whether text inside `node` is selectable: the nearest non-`auto` computed
/// `user-select` decides (`none` → no), defaulting to yes at the root.
pub(super) fn selectable(doc: &Document, node: NodeId) -> bool {
	for n in doc.inclusive_ancestors(node) {
		let element = doc.node(n);
		if element.is_text() {
			continue;
		}
		match element.style.computed.keyword(Property::UserSelect) {
			Some(Keyword::None) => return false,
			Some(Keyword::Text | Keyword::All | Keyword::Contain) => return true,
			_ => {},
		}
	}
	true
}

/// The nearest inclusive ancestor element of `node` whose computed
/// `user-select` is `contain`: a selection started inside it stays inside
/// it ([`moving_position`]). Nearer `text`, `all` and `auto` values are
/// looked past.
pub(super) fn contain_root(doc: &Document, node: NodeId) -> Option<NodeId> {
	doc.inclusive_ancestors(node)
		.find(|&n| doc.node(n).style.computed.keyword(Property::UserSelect) == Some(Keyword::Contain))
}

/// Whether a pointer press on `target` may start a document selection
/// (selectable, and not inside a button or text field).
pub(super) fn can_start(doc: &Document, target: NodeId) -> bool {
	!doc
		.inclusive_ancestors(target)
		.any(|n| matches!(doc.node(n).tag(), Some(Tag::Button | Tag::Input | Tag::Textarea)))
		&& selectable(doc, target)
}

/// Whether `inline` contains any text span.
fn has_text(doc: &Document, inline: &InlineLayout) -> bool {
	inline
		.spans
		.iter()
		.any(|&span| text_of(doc, span).is_some())
}

/// The inline formatting contexts `holder` lays out (its own plus anonymous
/// ones in mixed block/inline content).
fn ifcs(doc: &Document, holder: NodeId) -> impl Iterator<Item = &InlineLayout> {
	let layout = &doc.node(holder).layout;
	layout
		.inline
		.as_deref()
		.into_iter()
		.chain(layout.anonymous.iter())
}

/// Viewport point → paragraph coordinates of `inline` held by `holder`.
fn paragraph_point(
	doc: &Document,
	holder: NodeId,
	inline: &InlineLayout,
	pos: gfx::Vec2,
) -> Option<gfx::Vec2> {
	let at = paint::to_local(doc, holder, pos.x, pos.y)?;
	let scroll = doc.node(holder).painted_scroll(doc.scale);
	Some(at + scroll - inline.origin)
}

/// How far viewport point `pos` is above or below `inline` (held by
/// `holder`), 0 within its lines; `None` when the point does not map.
fn ifc_distance(
	doc: &Document,
	holder: NodeId,
	inline: &InlineLayout,
	pos: gfx::Vec2,
) -> Option<f32> {
	let p = inline
		.paragraph
		.logical_point(paragraph_point(doc, holder, inline, pos)?);
	Some((-p.y).max(p.y - inline.paragraph.height).max(0.0))
}

/// The IFC of `holder` vertically nearest to paragraph-space point `pos`.
fn pick_ifc(doc: &Document, holder: NodeId, pos: gfx::Vec2) -> Option<&InlineLayout> {
	let mut best: Option<(f32, &InlineLayout)> = None;
	for inline in ifcs(doc, holder) {
		if !has_text(doc, inline) {
			continue;
		}
		let Some(distance) = ifc_distance(doc, holder, inline, pos) else {
			continue;
		};
		if best.is_none_or(|(d, _)| distance < d) {
			best = Some((distance, inline));
		}
	}
	best.map(|(_, inline)| inline)
}

/// The IFC containing `element`'s inline content: its own when it holds
/// one, else the one an inline `element` participates in (through its
/// first text: an IFC lists the text runs, not the `<span>`s around them).
fn ifc_of(doc: &Document, element: NodeId, pos: gfx::Vec2) -> Option<(NodeId, &InlineLayout)> {
	if let Some(inline) = pick_ifc(doc, element, pos) {
		return Some((element, inline));
	}
	let node = doc.node(element);
	if node.layout.has_box && !node.is_text() {
		return None;
	}
	inline_layout(doc, element).or_else(|| inline_layout(doc, first_text(doc, element)?))
}

/// The first text node inside `element`, in tree order.
fn first_text(doc: &Document, element: NodeId) -> Option<NodeId> {
	let mut stack: SmallVec<[NodeId; 32]> = SmallVec::new();
	stack.push(element);
	while let Some(node) = stack.pop() {
		if text_of(doc, node).is_some() {
			return Some(node);
		}
		stack.extend(doc.node(node).children.iter().rev().copied());
	}
	None
}

/// The text position nearest to `pos` inside `inline`.
fn position_in(
	doc: &Document,
	holder: NodeId,
	inline: &InlineLayout,
	pos: gfx::Vec2,
) -> Option<TextPos> {
	let p = paragraph_point(doc, holder, inline, pos)?;
	let (span, offset) = inline.paragraph.hit(p.x, p.y);
	let span = (span as usize).min(inline.spans.len());
	if let Some(&node) = inline.spans.get(span)
		&& let Some(text) = text_of(doc, node)
	{
		return Some(TextPos::new(doc, node, segment::floor_char(text, offset)));
	}
	// A box or empty inline: the end of the text before it, else the start of
	// the text after it.
	inline.spans[..span]
		.iter()
		.rev()
		.find_map(|&n| text_of(doc, n).map(|text| TextPos::new(doc, n, text.len())))
		.or_else(|| {
			inline
				.spans
				.iter()
				.skip(span + 1)
				.find_map(|&n| text_of(doc, n).map(|_| TextPos::new(doc, n, 0)))
		})
}

/// The IFC with text inside `element` (its own included) nearest to `pos`
/// (pointer over a block's padding, a gap between paragraphs, or beside the
/// lines of a block whose own text is only part of it, like a list item's
/// first line above its nested list): vertically, then horizontally from
/// its holder's box, the first in tree order at a tie.
fn nearest_ifc(doc: &Document, element: NodeId, pos: gfx::Vec2) -> Option<(NodeId, &InlineLayout)> {
	let mut best: Option<((f32, f32), NodeId, &InlineLayout)> = None;
	let mut stack: SmallVec<[NodeId; 32]> = SmallVec::new();
	stack.push(element);
	while let Some(node) = stack.pop() {
		let mut held = ifcs(doc, node)
			.filter(|inline| has_text(doc, inline))
			.peekable();
		if held.peek().is_some() {
			let rect = doc.rect_now(node).raw();
			let across = (rect.x - pos.x).max(pos.x - (rect.x + rect.w)).max(0.0);
			for inline in held {
				let Some(down) = ifc_distance(doc, node, inline, pos) else {
					continue;
				};
				if best.is_none_or(|(d, ..)| (down, across) < d) {
					best = Some(((down, across), node, inline));
				}
			}
		}
		stack.extend(doc.node(node).children.iter().rev().copied());
	}
	best.map(|(_, holder, inline)| (holder, inline))
}

/// The text position under (or nearest to) viewport point `pos` over
/// `element`, selectable or not: in the IFC `element` lays out or takes
/// part in when the point is level with its lines, else in the nearest
/// one inside `element`.
fn position_near(doc: &Document, element: NodeId, pos: gfx::Vec2) -> Option<TextPos> {
	// Over text an element paints itself: its offset there.
	if let Some((host, painted)) = doc
		.inclusive_ancestors(element)
		.find_map(|n| Some((n, painted_text(doc, n)?)))
	{
		let offset = painted.offset_at(doc, pos).min(painted.end());
		return Some(TextPos::new(doc, host, offset));
	}
	let own = ifc_of(doc, element, pos);
	let level = own.filter(|&(holder, inline)| ifc_distance(doc, holder, inline, pos) == Some(0.0));
	let (holder, inline) = level.or_else(|| nearest_ifc(doc, element, pos)).or(own)?;
	position_in(doc, holder, inline, pos)
}

/// The selectable text position under (or nearest to) viewport point `pos`
/// over `element`.
pub(super) fn position_from_point(
	doc: &Document,
	element: NodeId,
	pos: gfx::Vec2,
) -> Option<TextPos> {
	let at = position_near(doc, element, pos)?;
	// A text node's element decides; an element painting its text, itself.
	let holder = if doc.node(at.node).is_text() {
		doc.parent(at.node)
	} else {
		Some(at.node)
	};
	holder.is_some_and(|h| selectable(doc, h)).then_some(at)
}

/// The element under viewport point `pos` (the root when nothing is).
fn element_at(doc: &Document, pos: gfx::Vec2) -> NodeId {
	paint::hit_test(doc, pos.x, pos.y)
		.and_then(|node| super::dispatch::element_of(doc, node))
		.unwrap_or_else(|| doc.root())
}

/// The element under viewport point `pos` when `block` holds it, else
/// `block`.
fn hit_within(doc: &Document, block: NodeId, pos: gfx::Vec2) -> NodeId {
	let hit = element_at(doc, pos);
	if within(doc, block, hit) { hit } else { block }
}

/// Whether `node` is `root` or lies inside it.
fn within(doc: &Document, root: NodeId, node: NodeId) -> bool {
	doc.inclusive_ancestors(node).any(|n| n == root)
}

/// The selectable text position for a selection's moving end at viewport
/// point `pos` over `element`, `kept` being the end that stays: when `kept`
/// lies inside a [`contain_root`] and the pointer is outside it, the end is
/// held inside that root (its nearest selectable position) instead.
pub(super) fn moving_position(
	doc: &Document,
	element: NodeId,
	kept: TextPos,
	pos: gfx::Vec2,
) -> Option<TextPos> {
	if !kept.is_current(doc) {
		return None;
	}
	match contain_root(doc, kept.node) {
		Some(root) if !within(doc, root, element) => position_from_point(doc, root, pos),
		_ => position_from_point(doc, element, pos),
	}
}

/// [`moving_position`] for a viewport point over no known element (a
/// dragged selection handle's), hit testing the element there.
pub(super) fn position_at_kept(doc: &Document, kept: TextPos, pos: gfx::Vec2) -> Option<TextPos> {
	moving_position(doc, element_at(doc, pos), kept, pos)
}

/// Where text node `node` sits in the IFC that lays it out: the holder, the
/// IFC and the node's span index. `None` for nodes that are not laid-out text.
fn span_of(doc: &Document, node: NodeId) -> Option<(NodeId, &InlineLayout, u32)> {
	let (holder, inline) = inline_layout(doc, node)?;
	let span = inline.spans.iter().position(|&s| s == node)?;
	Some((holder, inline, u32::try_from(span).ok()?))
}

/// [`span_of`] for a text node of a walk in document order, `last` being where
/// the one before sat. A paragraph's spans are in that order too: the search
/// goes on from there instead of over all of them for every node.
fn next_span_of<'a>(
	doc: &'a Document,
	last: Option<(NodeId, &'a InlineLayout, u32)>,
	node: NodeId,
) -> Option<(NodeId, &'a InlineLayout, u32)> {
	if let Some((holder, inline, span)) = last
		&& let Some(ahead) = inline
			.spans
			.iter()
			.skip(span as usize + 1)
			.position(|&s| s == node)
		&& let Ok(ahead) = u32::try_from(ahead)
	{
		return Some((holder, inline, span + 1 + ahead));
	}
	span_of(doc, node)
}

/// Maps rects `(x, y, width, height)` in paragraph coordinates of `inline`
/// (held by `holder`) to viewport rects, through the holder's scroll offset
/// and transforms (resolved once for every rect mapped).
fn paragraph_to_viewport(
	doc: &Document,
	holder: NodeId,
	inline: &InlineLayout,
) -> impl Fn(gfx::Rect) -> gfx::Rect {
	let scroll = doc.node(holder).painted_scroll(doc.scale);
	let (ox, oy) = (inline.origin.x, inline.origin.y);
	let m = paint::to_viewport(doc, holder);
	move |r| {
		paint::map_rect(&m, &gfx::Rect::new(r.x + ox - scroll[0], r.y + oy - scroll[1], r.w, r.h))
	}
}

/// See [`Document::caret_rect`].
fn caret_rect(doc: &Document, at: TextPos) -> Option<gfx::Rect> {
	if !at.is_current(doc) || !doc.is_attached(at.node) {
		return None;
	}
	let atom = text_of(doc, at.node).is_none();
	if atom {
		atom_of(doc, at.node)?;
	}
	// An atom in a line is a span of it as text is, one character long.
	if let Some((holder, inline, span)) = span_of(doc, at.node) {
		let caret = inline.paragraph.caret_rect(span, at.offset, 0.0);
		return Some(paragraph_to_viewport(doc, holder, inline)(caret));
	}
	// One laid out as a block (a display formula) has the caret at its side.
	let r = atom.then(|| paint::client_rect(doc, at.node))?;
	(!r.is_empty()).then(|| {
		let x = if at.offset == 0 { r.x } else { r.right() };
		gfx::Rect::new(x, r.y, 0.0, r.h)
	})
}

/// One inline formatting context's share of a text range: its holder, the
/// IFC, and the first and last `(span, offset)` inside it.
type Share<'a> = (NodeId, &'a InlineLayout, (u32, usize), (u32, usize));

/// Visits the shares of the text between `a` and `b` (either order) in
/// document order: consecutive text in one paragraph is one share. None
/// for a collapsed range or ends outside laid-out text.
fn shares<'a>(doc: &'a Document, a: TextPos, b: TextPos, mut visit: impl FnMut(Share<'a>)) {
	let live = |p: TextPos| {
		p.is_current(doc)
			&& (text_of(doc, p.node).is_some() || atom_of(doc, p.node).is_some())
			&& doc.is_attached(p.node)
	};
	if a == b || !live(a) || !live(b) {
		return;
	}
	let (start, end) = if cmp_pos(doc, b, a) == Ordering::Less {
		(b, a)
	} else {
		(a, b)
	};
	let mut share: Option<Share<'_>> = None;
	walk(doc, start.node, end.node, |node| {
		let Some(text) = text_of(doc, node) else {
			return;
		};
		let from = if node == start.node { start.offset } else { 0 };
		let to = if node == end.node {
			end.offset
		} else {
			text.len()
		};
		if from >= to {
			return;
		}
		let last = share.map(|(holder, inline, _, (span, _))| (holder, inline, span));
		let Some((holder, inline, span)) = next_span_of(doc, last, node) else {
			return;
		};
		if let Some((_, shared, _, last)) = &mut share
			&& ptr::eq(*shared, inline)
		{
			*last = (span, to);
			return;
		}
		if let Some(done) = share.replace((holder, inline, (span, from), (span, to))) {
			visit(done);
		}
	});
	if let Some(done) = share {
		visit(done);
	}
}

/// See [`Document::text_rects`].
fn range_rects(doc: &Document, a: TextPos, b: TextPos) -> SmallVec<[gfx::Rect; 4]> {
	let mut out = SmallVec::new();
	shares(doc, a, b, |(holder, inline, from, to)| {
		let rects = inline.paragraph.selection_rects(from, to);
		out.extend(
			rects
				.into_iter()
				.map(paragraph_to_viewport(doc, holder, inline)),
		);
	});
	out
}

/// See [`Document::char_rects`].
fn char_rects(doc: &Document, a: TextPos, b: TextPos) -> Vec<(NodeId, Range<usize>, gfx::Rect)> {
	let mut out = Vec::new();
	shares(doc, a, b, |(holder, inline, from, to)| {
		let para = &inline.paragraph;
		let map = paragraph_to_viewport(doc, holder, inline);
		let mut found = Vec::new();
		for (index, line) in para.lines.iter().enumerate() {
			for (span, range, x0, x1) in para.stop_ranges(index) {
				if (span, range.end) <= from || (span, range.start) >= to {
					continue;
				}
				let rect =
					para.physical_rect(gfx::Rect::new(x0.min(x1), line.y, (x1 - x0).abs(), line.height));
				found.push((span, range, map(rect)));
			}
		}
		// Bidi lines keep their stops in visual order.
		found.sort_by_key(|(span, range, _)| (*span, range.start));
		out.extend(found.into_iter().filter_map(|(span, range, rect)| {
			let node = *inline.spans.get(span as usize)?;
			text_of(doc, node).is_some().then_some((node, range, rect))
		}));
	});
	out
}

/// Whether viewport point `pos` over `element` is over selectable text
/// glyphs (the I-beam cursor for `cursor: auto`).
pub(super) fn over_text(doc: &Document, element: NodeId, pos: gfx::Vec2) -> bool {
	if !can_start(doc, element) {
		return false;
	}
	let Some((holder, inline)) = ifc_of(doc, element, pos) else {
		return false;
	};
	let Some(p) = paragraph_point(doc, holder, inline, pos) else {
		return false;
	};
	let p = inline.paragraph.logical_point(p);
	inline.paragraph.lines.iter().any(|line| {
		p.y >= line.y
			&& p.y < line.y + line.height
			&& line.runs.iter().any(|run| {
				p.x >= run.x
					&& p.x < run.x + run.width
					&& inline
						.spans
						.get(run.span as usize)
						.is_some_and(|&span| text_of(doc, span).is_some())
			})
	})
}

/// The word around text position `at`.
fn word_range(doc: &Document, at: TextPos) -> (TextPos, TextPos) {
	let TextPos { node, offset, .. } = at;
	let (start, end) = match (text_of(doc, node), painted_text(doc, node)) {
		(Some(text), _) => segment::word_at(text, offset),
		(None, Some(painted)) => painted.word(offset),
		(None, None) => (offset, offset),
	};
	(TextPos::new(doc, node, start), TextPos::new(doc, node, end))
}

/// The whole inline formatting context around text position `at`.
fn paragraph_range(doc: &Document, at: TextPos) -> (TextPos, TextPos) {
	if let Some(painted) = painted_text(doc, at.node) {
		let (start, end) = painted.line(at.offset);
		return (TextPos::new(doc, at.node, start), TextPos::new(doc, at.node, end));
	}
	let whole = (
		TextPos::new(doc, at.node, 0),
		TextPos::new(doc, at.node, text_of(doc, at.node).map_or_default(str::len)),
	);
	let Some((_, inline)) = inline_layout(doc, at.node) else {
		return whole;
	};
	let first = inline
		.spans
		.iter()
		.find_map(|&n| text_of(doc, n).map(|_| TextPos::new(doc, n, 0)));
	let last = inline
		.spans
		.iter()
		.rev()
		.find_map(|&n| text_of(doc, n).map(|text| TextPos::new(doc, n, text.len())));
	match (first, last) {
		(Some(first), Some(last)) => (first, last),
		_ => whole,
	}
}

/// The positions around the first selectable text or atom ([`atom_of`]) in
/// `node`'s subtree, or its last (`end`).
fn piece_in(doc: &Document, node: NodeId, end: bool) -> Option<(TextPos, TextPos)> {
	let mut stack: SmallVec<[NodeId; 32]> = SmallVec::new();
	stack.push(node);
	while let Some(n) = stack.pop() {
		if let Some(piece) = whole(doc, n) {
			if piece.0 != piece.1 && selectable(doc, n) {
				return Some(piece);
			}
		} else if shown(doc, n) {
			let children = doc.children(n).iter().copied();
			if end {
				stack.extend(children);
			} else {
				stack.extend(children.rev());
			}
		}
	}
	None
}

/// The start of the paragraph `at` is in, or its `end`: [`paragraph_range`]
/// with the atomic boxes at its edges (a formula, a chip), and around the one
/// `at` is in.
fn paragraph_edge(doc: &Document, at: TextPos, end: bool) -> TextPos {
	let (first, last) = if painted_text(doc, at.node).is_some() {
		paragraph_range(doc, at)
	} else {
		// The spans of the holder and of inline elements are their edges: what
		// is in them has spans of its own.
		let mut pieces = line_of(doc, at.node)
			.into_iter()
			.flat_map(|(holder, inline)| inline.spans.iter().map(move |&n| (holder, n)))
			.filter(|&(holder, n)| {
				let node = doc.node(n);
				node.is_text() || (n != holder && node.layout.has_box)
			})
			.filter_map(|(_, n)| piece_in(doc, n, end));
		let edge = if end {
			pieces.next_back()
		} else {
			pieces.next()
		};
		edge.or_else(|| whole(doc, at.node)).unwrap_or((at, at))
	};
	if end { last } else { first }
}

/// Primary press on selectable `target`: starts a selection (collapsed,
/// word, paragraph; shift extends) and returns the drag that extends it.
pub(super) fn pointer_down(
	doc: &mut Document,
	target: NodeId,
	pos: gfx::Vec2,
	clicks: u32,
	extend: bool,
) -> Option<Drag> {
	let Some(at) = position_from_point(doc, target, pos) else {
		set_selection(doc, None);
		return None;
	};
	let (anchor, focus, unit, origin) = match clicks {
		0 | 1 => match doc.input.selection {
			// Shift extends from the anchor while its text is still there,
			// held inside its `user-select: contain` root.
			Some(selection) if extend && doc.contains(selection.anchor.node) => {
				let focus = moving_position(doc, target, selection.anchor, pos).unwrap_or(at);
				(selection.anchor, focus, Unit::Char, (selection.anchor, selection.anchor))
			},
			_ => (at, at, Unit::Char, (at, at)),
		},
		2 => {
			let (a, b) = word_range(doc, at);
			(a, b, Unit::Word, (a, b))
		},
		_ => {
			let (a, b) = paragraph_range(doc, at);
			(a, b, Unit::Paragraph, (a, b))
		},
	};
	set_selection(doc, Some(Selection { anchor, focus }));
	Some(Drag::Text { unit, origin })
}

/// Pointer moved to `pos` over `element` while selecting. A selection whose
/// anchor lies inside a `user-select: contain` root stays inside it: the
/// moving end is placed at the nearest selectable position in the root
/// while the pointer is outside it. With its text redrawn under it, the drag
/// goes on once that is selected again ([`Document::select_text`]).
pub(super) fn drag(
	doc: &mut Document,
	element: NodeId,
	unit: Unit,
	origin: (TextPos, TextPos),
	pos: gfx::Vec2,
) {
	let origin = if origin.0.is_current(doc) && origin.1.is_current(doc) {
		origin
	} else {
		let Some(origin) = selected_origin(doc, unit) else {
			return;
		};
		doc.input.drag = Some(Drag::Text { unit, origin });
		origin
	};
	let Some(at) = moving_position(doc, element, origin.0, pos) else {
		return;
	};
	let (anchor, focus) = match unit {
		Unit::Char => (origin.0, at),
		Unit::Word => extend_unit(doc, origin, word_range(doc, at)),
		Unit::Paragraph => extend_unit(doc, origin, paragraph_range(doc, at)),
	};
	set_selection(doc, Some(Selection { anchor, focus }));
}

/// The initial range of a drag by `unit` that made the selection: the unit at
/// its anchor, on the side of its focus.
fn selected_origin(doc: &Document, unit: Unit) -> Option<(TextPos, TextPos)> {
	let Selection { anchor, focus } = doc
		.input
		.selection
		.filter(|s| s.anchor.is_current(doc) && s.focus.is_current(doc))?;
	let mut at = anchor;
	if cmp_pos(doc, focus, anchor) == Ordering::Less
		&& let Some(last) = text_of(doc, anchor.node)
			.and_then(|text| text.get(..anchor.offset))
			.and_then(|text| text.char_indices().next_back())
	{
		at.offset = last.0;
	}
	Some(match unit {
		Unit::Char => (anchor, anchor),
		Unit::Word => word_range(doc, at),
		Unit::Paragraph => paragraph_range(doc, at),
	})
}

/// Extends a text selection drag to what lies under the pointer after the
/// content scrolled beneath it (a wheel, its glide or momentum while the
/// button is held), as a move there would.
pub(super) fn follow_scroll(doc: &mut Document) {
	let (Some(Drag::Text { unit, origin }), Some(pos)) = (doc.input.drag, doc.input.pointer) else {
		return;
	};
	if let Some(hit) = paint::hit_test(doc, pos[0], pos[1]) {
		drag(doc, hit, unit, origin, pos);
	}
}

/// Anchor/focus when extending a word or paragraph selection `origin` to the
/// unit `(a, b)` under the pointer.
fn extend_unit(
	doc: &Document,
	origin: (TextPos, TextPos),
	(a, b): (TextPos, TextPos),
) -> (TextPos, TextPos) {
	if cmp_pos(doc, a, origin.0) == Ordering::Less {
		(origin.1, a)
	} else if cmp_pos(doc, b, origin.1) == Ordering::Greater {
		(origin.0, b)
	} else {
		origin
	}
}

/// Invalidate the old highlights while the endpoints are still reachable
/// in their old order. A move keeps the anchor and focus, not their order.
pub fn selection_unlinking(doc: &mut Document, root: NodeId) {
	let Some((start, end)) = doc.input.ordered else {
		return;
	};
	if contains_end(doc, root, start, end) {
		doc.input.ordered = None;
		doc.visibility.dirty = true;
		repaint(doc, (start, end));
	}
}

fn contains_end(doc: &Document, root: NodeId, a: TextPos, b: TextPos) -> bool {
	[a, b]
		.iter()
		.any(|at| doc.inclusive_ancestors(at.node).any(|n| n == root))
}

/// The subtree was inserted, or explicitly detached (`root` has no parent),
/// which clears the selection. After an insert, wait until both ends are
/// attached again: the other may still be lifted, or the new parent not
/// attached yet.
pub(super) fn relinked(doc: &mut Document, root: NodeId) {
	if doc.input.ordered.is_some() {
		return;
	}
	let Some(selection) = doc.input.selection else {
		return;
	};
	if !contains_end(doc, root, selection.anchor, selection.focus) {
		return;
	}
	if doc.parent(root).is_none() {
		if matches!(doc.input.drag, Some(Drag::Text { .. })) {
			doc.input.drag = None;
		}
		set_selection(doc, None);
	} else if doc.is_attached(selection.anchor.node) && doc.is_attached(selection.focus.node) {
		set_selection(doc, Some(selection));
	}
}

/// Replaces the document selection (releasing a painted one) and repaints
/// what changed. An end in a removed text node (a drag whose start was
/// re-rendered away) selects nothing.
pub fn set_selection(doc: &mut Document, selection: Option<Selection>) {
	let selection = selection.filter(|s| s.anchor.is_current(doc) && s.focus.is_current(doc));
	if doc.input.selection == selection && (selection.is_none() || doc.input.ordered.is_some()) {
		return;
	}
	let old = doc.input.ordered;
	doc.input.selection = selection;
	doc.input.ordered = selection.map(|s| ordered(doc, s.anchor, s.focus));
	// What a selection holds stays laid out and mounted
	// (`crate::visibility`, `crate::items`): the next check judges again.
	let ranged = |r: Option<(TextPos, TextPos)>| r.is_some_and(|(a, b)| a != b);
	if ranged(old) || ranged(doc.input.ordered) {
		doc.visibility.dirty = true;
	}
	// A text node strictly inside both ranges is selected whole in both, so its
	// highlight is unchanged: when the ranges overlap, repaint only what each
	// moving end added or dropped.
	if let (Some((s0, e0)), Some((s1, e1))) = (old, doc.input.ordered)
		&& doc.contains(s0.node)
		&& doc.contains(e0.node)
		&& doc.contains(s1.node)
		&& doc.contains(e1.node)
		&& cmp_pos(doc, s1, e0) != Ordering::Greater
		&& cmp_pos(doc, s0, e1) != Ordering::Greater
	{
		repaint(doc, ordered(doc, s0, s1));
		repaint(doc, ordered(doc, e0, e1));
	} else {
		if let Some(range) = old {
			repaint(doc, range);
		}
		if let Some(range) = doc.input.ordered {
			repaint(doc, range);
		}
	}
	show_painted(doc);
}

/// Has each element painting its own text ([`Document::set_painted_text`])
/// highlight what the selection covers of it now, where that changed.
fn show_painted(doc: &mut Document) {
	if doc.input.painted.is_empty() {
		return;
	}
	let bounds = Bounds::new(doc);
	let mut shows = Vec::new();
	let mut painted = std::mem::take(&mut doc.input.painted);
	painted.retain_mut(|(host, shown)| {
		let Some(text) = painted_text(doc, *host).filter(|_| doc.contains(*host)) else {
			return false;
		};
		let range = bounds
			.as_ref()
			.and_then(|b| b.painted_range(doc, *host, text.end()));
		if range != *shown {
			*shown = range;
			shows.push((Rc::clone(text), range));
		}
		true
	});
	doc.input.painted = painted;
	for (text, range) in shows {
		text.show(doc, range);
	}
}

/// Marks the text nodes of a range (and the boxes painting them) for repaint.
fn repaint(doc: &mut Document, (start, end): (TextPos, TextPos)) {
	if start == end || !doc.contains(start.node) || !doc.contains(end.node) {
		return;
	}
	let mut texts = Vec::new();
	walk(doc, start.node, end.node, |node| {
		if doc.node(node).is_text() {
			texts.push(node);
		}
	});
	for text in texts {
		doc.mark_paint(text);
		if let Some(parent) = doc.parent(text) {
			doc.mark_paint(parent);
		}
		if let Some((holder, _)) = inline_layout(doc, text) {
			doc.mark_paint(holder);
		}
	}
}

/// Root-first ancestor chain of `node`, including it: the form
/// [`compare_chains`] and [`Bounds`] order.
fn chain_of(doc: &Document, node: NodeId) -> SmallVec<[NodeId; 32]> {
	let mut chain: SmallVec<[NodeId; 32]> = doc.inclusive_ancestors(node).collect();
	chain.reverse();
	chain
}

/// Tree order of two nodes from their root-first ancestor chains, ancestors
/// first; the chains belong to different nodes.
fn compare_chains(doc: &Document, ca: &[NodeId], cb: &[NodeId]) -> Ordering {
	let common = ca.iter().zip(cb).take_while(|(x, y)| x == y).count();
	if common == ca.len() {
		return Ordering::Less;
	}
	if common == cb.len() {
		return Ordering::Greater;
	}
	let Some(parent) = common.checked_sub(1).map(|i| ca[i]) else {
		return Ordering::Equal;
	};
	let (x, y) = (ca[common], cb[common]);
	for &child in doc.children(parent) {
		if child == x {
			return Ordering::Less;
		}
		if child == y {
			return Ordering::Greater;
		}
	}
	Ordering::Equal
}

/// Tree order of two nodes (ancestors first).
pub(super) fn cmp_nodes(doc: &Document, a: NodeId, b: NodeId) -> Ordering {
	if a == b {
		return Ordering::Equal;
	}
	compare_chains(doc, &chain_of(doc, a), &chain_of(doc, b))
}

/// Document order of two text positions.
fn cmp_pos(doc: &Document, a: TextPos, b: TextPos) -> Ordering {
	cmp_nodes(doc, a.node, b.node).then(a.offset.cmp(&b.offset))
}

/// Orders two positions into a range [`repaint`] accepts.
fn ordered(doc: &Document, a: TextPos, b: TextPos) -> (TextPos, TextPos) {
	if cmp_pos(doc, a, b) == Ordering::Less {
		(a, b)
	} else {
		(b, a)
	}
}

/// Visits nodes in tree order from `from` through `to` (inclusive).
fn walk(doc: &Document, from: NodeId, to: NodeId, mut visit: impl FnMut(NodeId)) {
	let mut stack: SmallVec<[(NodeId, usize); 32]> = SmallVec::new();
	let mut child = from;
	while let Some(parent) = doc.node(child).parent {
		let index = doc
			.children(parent)
			.iter()
			.position(|&c| c == child)
			.unwrap_or(0);
		stack.push((parent, index));
		child = parent;
	}
	stack.reverse();
	let mut node = from;
	loop {
		visit(node);
		if node == to {
			return;
		}
		if let Some(&first) = doc.children(node).first() {
			stack.push((node, 0));
			node = first;
			continue;
		}
		loop {
			let Some((parent, index)) = stack.last_mut() else {
				return;
			};
			let children = doc.children(*parent);
			if *index + 1 < children.len() {
				*index += 1;
				node = children[*index];
				break;
			}
			stack.pop();
		}
	}
}

/// Sibling order at one level of an endpoint's ancestor chain: each child of
/// `chain[i]` mapped to its index, paired with the index of `chain[i + 1]`.
struct LevelOrder {
	/// Child node → position in `doc.children(chain[i])`.
	indices:     HashMap<NodeId, u32>,
	/// Position of `chain[i + 1]` in `doc.children(chain[i])`.
	chain_index: u32,
}

impl LevelOrder {
	/// Builds the sibling index map for parent `parent` with chain child
	/// `chain_child`.
	fn new(doc: &Document, parent: NodeId, chain_child: NodeId) -> Self {
		let children = doc.children(parent);
		let mut indices = HashMap::with_capacity_and_hasher(children.len(), Default::default());
		let mut chain_index = 0;
		for (idx, &child) in children.iter().enumerate() {
			let idx = idx as u32;
			indices.insert(child, idx);
			if child == chain_child {
				chain_index = idx;
			}
		}
		Self { indices, chain_index }
	}
}

/// Which endpoint of a [`Bounds`] a tree-order query compares against.
#[derive(Clone, Copy)]
enum Which {
	/// Selection start endpoint.
	Start,
	/// Selection end endpoint.
	End,
}

/// Tree-order placement of a queried node relative to a selection endpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
	/// The node is the endpoint itself.
	At,
	/// The node is a strict ancestor of the endpoint (precedes it in tree
	/// order, while its subtree still holds it).
	Ancestor,
	/// The node lies in a subtree strictly before the endpoint.
	Before,
	/// The node lies strictly after the endpoint in tree order (including a
	/// strict descendant of the endpoint).
	After,
	/// The node shares no ancestor with the endpoint (different trees).
	Disjoint,
}

/// One selection endpoint's root-first ancestor chain paired with lazily built
/// sibling-index tables at each parent level.
struct Chain {
	/// Root-first ancestor chain ending at the endpoint node.
	nodes:  SmallVec<[NodeId; 32]>,
	/// Lazily populated sibling indices for `nodes[i]` (`i < nodes.len() - 1`).
	levels: Box<[OnceCell<LevelOrder>]>,
}

impl Chain {
	/// Precomputes the root-first ancestor chain for `node` with empty lazy
	/// sibling tables.
	fn new(doc: &Document, node: NodeId) -> Self {
		let nodes = chain_of(doc, node);
		let levels = (1..nodes.len()).map(|_| OnceCell::new()).collect();
		Self { nodes, levels }
	}

	/// Whether `node` lies on this ancestor chain.
	fn contains(&self, node: NodeId) -> bool {
		self.nodes.contains(&node)
	}

	/// Ancestors on this chain, root first.
	fn iter(&self) -> impl Iterator<Item = NodeId> + '_ {
		self.nodes.iter().copied()
	}

	/// Lazily populates and returns the sibling-index table at `depth`.
	fn level(&self, doc: &Document, depth: usize) -> &LevelOrder {
		self.levels[depth]
			.get_or_init(|| LevelOrder::new(doc, self.nodes[depth], self.nodes[depth + 1]))
	}
}

/// The document selection's endpoints with their ancestor chains
/// precomputed, so paint can ask the selected range of each text span, and
/// skip whole subtrees outside it, without rebuilding chains per span.
pub struct Bounds {
	/// Selection start in tree order.
	start:       TextPos,
	/// Selection end in tree order.
	end:         TextPos,
	/// Root-first ancestor chain of `start.node` and its lazy level tables.
	start_chain: Chain,
	/// Root-first ancestor chain of `end.node` and its lazy level tables.
	end_chain:   Chain,
}

impl Bounds {
	/// The current selection's bounds: `None` when nothing is selected or an
	/// endpoint's node is gone (the conditions [`Bounds::range_in`] applies).
	pub(crate) fn new(doc: &Document) -> Option<Self> {
		let (start, end) = doc.input.ordered?;
		if start == end || !start.is_current(doc) || !end.is_current(doc) {
			return None;
		}
		Some(Self {
			start,
			end,
			start_chain: Chain::new(doc, start.node),
			end_chain: Chain::new(doc, end.node),
		})
	}

	/// The selection's start and end, in tree order.
	pub(crate) const fn ends(&self) -> (TextPos, TextPos) {
		(self.start, self.end)
	}

	/// Orders `node` against the chosen endpoint without allocating a chain or
	/// scanning siblings after the divergence level's table is built.
	fn order(&self, doc: &Document, node: NodeId, end: Which) -> Placement {
		if !doc.contains(node) {
			return Placement::Disjoint;
		}
		let chain = match end {
			Which::Start => &self.start_chain,
			Which::End => &self.end_chain,
		};
		let nodes = &chain.nodes;
		let last = nodes.len() - 1;
		// Linear scan over the inline ≤~32-node chain avoids hashing and
		// per-Bounds map allocation for single-query `selection_range` calls.
		let mut prev: Option<NodeId> = None;
		let mut cur = node;
		loop {
			if let Some(depth) = nodes.iter().position(|&n| n == cur) {
				let Some(child) = prev else {
					return if depth == last {
						Placement::At
					} else {
						Placement::Ancestor
					};
				};
				if depth == last {
					return Placement::After;
				}
				let level = chain.level(doc, depth);
				return match level.indices.get(&child) {
					Some(&idx) if idx < level.chain_index => Placement::Before,
					Some(&idx) if idx > level.chain_index => Placement::After,
					_ => Placement::Disjoint,
				};
			}
			let Some(parent) = doc.parent(cur) else {
				return Placement::Disjoint;
			};
			prev = Some(cur);
			cur = parent;
		}
	}

	/// The selected byte range of text node `text` (see
	/// [`super::selection_range`]).
	pub(crate) fn range_in(&self, doc: &Document, text: NodeId) -> Option<(usize, usize)> {
		let len = text_of(doc, text)?.len();
		let from = if text == self.start.node {
			self.start.offset
		} else if self.order(doc, text, Which::Start) == Placement::After {
			0
		} else {
			return None;
		};
		let to = if text == self.end.node {
			self.end.offset
		} else if matches!(self.order(doc, text, Which::End), Placement::Before | Placement::Ancestor)
		{
			len
		} else {
			return None;
		};
		(from < to && doc.parent(text).is_some_and(|p| selectable(doc, p))).then_some((from, to))
	}

	/// The selected offsets of element `host`, which paints its text itself
	/// up to offset `end` ([`PaintedText`]): from the start's offset when it
	/// lies in `host` (else from 0 when `host` follows the start) to the
	/// end's when it lies in `host` (else to `end` when `host` precedes it).
	pub(crate) fn painted_range(
		&self,
		doc: &Document,
		host: NodeId,
		end: usize,
	) -> Option<(usize, usize)> {
		let from = if host == self.start.node {
			self.start.offset
		} else if self.order(doc, host, Which::Start) == Placement::After {
			0
		} else {
			return None;
		};
		let to = if host == self.end.node {
			self.end.offset
		} else if self.order(doc, host, Which::End) == Placement::Before {
			end
		} else {
			return None;
		};
		(from < to && selectable(doc, host)).then_some((from, to.min(end)))
	}

	/// Whether no node in `root`'s subtree can be selected: `root` follows
	/// the selection's end in tree order, or precedes its start, without
	/// being an ancestor of that endpoint (an ancestor's subtree still
	/// holds it).
	pub(crate) fn excludes_subtree(&self, doc: &Document, root: NodeId) -> bool {
		if root == self.start.node || root == self.end.node {
			return false;
		}
		self.order(doc, root, Which::End) == Placement::After
			|| self.order(doc, root, Which::Start) == Placement::Before
	}
}

/// Whether neither `node` nor any ancestor has `display: none`.
fn shown(doc: &Document, node: NodeId) -> bool {
	doc.inclusive_ancestors(node).all(|n| {
		!doc
			.node(n)
			.style
			.computed
			.is(Property::Display, Keyword::None)
	})
}

/// Whether element `node` copies its source ([`Document::set_copy_source`]).
fn copies_source(doc: &Document, node: NodeId) -> bool {
	doc.node(node).input.copy_source.is_some()
}

/// The source a shown, selectable element copying its source
/// ([`Document::set_copy_source`]) gives for the part of the selection
/// inside it; `None` when it gives none.
fn source_piece(doc: &Document, bounds: &Bounds, element: NodeId) -> Option<String> {
	let source = doc.node(element).input.copy_source.as_deref()?;
	if !shown(doc, element) || !selectable(doc, element) {
		return None;
	}
	let from = bounds.start_chain.contains(element).then_some(bounds.start);
	let to = bounds.end_chain.contains(element).then_some(bounds.end);
	source.copy(doc, from, to).filter(|text| !text.is_empty())
}

/// What selected node `node` contributes to the copied text: the selected
/// part of a shown text node, or the copy text
/// ([`Document::set_copy_text`]) of a shown, selectable element the
/// selection covers whole (one holding an end of it inside is covered in
/// part; an end at the element itself stands before or after it).
fn copied_piece<'a>(doc: &'a Document, bounds: &Bounds, node: NodeId) -> Option<Cow<'a, str>> {
	let Some(text) = text_of(doc, node) else {
		if let Some(painted) = painted_text(doc, node) {
			let (from, to) = bounds.painted_range(doc, node, painted.end())?;
			let text = painted.text(from, to);
			return (shown(doc, node) && !text.is_empty()).then_some(Cow::Owned(text));
		}
		let copy = doc.node(node).input.copy_text.as_deref()?;
		let starts = node != bounds.start.node || bounds.start.offset == 0;
		let ends = if node == bounds.end.node {
			bounds.end.offset > 0
		} else {
			!bounds.end_chain.contains(node)
		};
		if !starts || !ends || !shown(doc, node) || !selectable(doc, node) {
			return None;
		}
		return Some(Cow::Borrowed(copy));
	};
	let parent = doc.parent(node)?;
	if !shown(doc, parent) {
		return None;
	}
	let (from, to) = bounds.range_in(doc, node)?;
	let piece = &text[from..to];
	if let Some(marks) = doc.node(parent).input.copy_marks.as_deref() {
		// The mark on each side the selection runs out of, and both around
		// the whole text; a part selected within it is that part alone.
		let whole = piece.len() == text.len();
		let open = if whole || bounds.start.node != node {
			&*marks.open
		} else {
			""
		};
		let close = if whole || bounds.end.node != node {
			&*marks.close
		} else {
			""
		};
		return Some(Cow::Owned([open, piece, close].concat()));
	}
	Some(Cow::Borrowed(piece))
}

/// The table cell (`display: table-cell`) holding `node`, with its row and
/// its index among the row's cells.
fn cell_of(doc: &Document, node: NodeId) -> Option<(NodeId, NodeId, usize)> {
	let is = |n: NodeId, display: Keyword| doc.node(n).style.computed.is(Property::Display, display);
	let cell = doc.ancestors(node).find(|&n| is(n, Keyword::TableCell))?;
	let row = doc.ancestors(cell).find(|&n| is(n, Keyword::TableRow))?;
	let index = doc
		.children(row)
		.iter()
		.take_while(|&&c| c != cell)
		.filter(|&&c| is(c, Keyword::TableCell))
		.count();
	Some((cell, row, index))
}

/// The nearest inclusive ancestor of `node` the serializer copies as one
/// line ([`SelectionSerializer::one_line`]).
fn one_line_of(doc: &Document, node: NodeId) -> Option<NodeId> {
	let serializer = serializer(doc)?;
	doc.inclusive_ancestors(node)
		.find(|&n| serializer.one_line(doc, n))
}

/// Whether element `node` is a shown, selectable row copying as one line
/// ([`SelectionSerializer::one_line`]) that the selection crosses before its
/// end: its line is copied even when nothing in it is selectable text. The
/// row holding the end starts its line with its selected text.
fn crossed_row(doc: &Document, bounds: &Bounds, node: NodeId) -> bool {
	!doc.node(node).is_text()
		&& !bounds.end_chain.contains(node)
		&& serializer(doc).is_some_and(|s| s.one_line(doc, node))
		&& selectable(doc, node)
		&& shown(doc, node)
}

/// The document's selection serializer, if it has one.
fn serializer(doc: &Document) -> Option<&dyn SelectionSerializer> {
	doc.input.serializer.as_deref()
}

/// Whether generated box `pseudo` draws its list item's marker: a
/// `::marker`, or a `::before` the serializer says draws one
/// ([`SelectionSerializer::before_is_marker`]).
fn is_marker(doc: &Document, pseudo: NodeId) -> bool {
	match doc.node(pseudo).pseudo {
		Some(PseudoElement::Marker) => true,
		Some(PseudoElement::Before) => {
			serializer(doc).is_some_and(|s| s.before_is_marker(doc, pseudo))
		},
		_ => false,
	}
}

/// Whether text node `node` is a list item's marker ([`is_marker`]).
fn in_marker(doc: &Document, node: NodeId) -> bool {
	doc.parent(node).is_some_and(|p| is_marker(doc, p))
}

/// Whether marker text `node` heads a new line after marker text `last`:
/// `last`'s item had no text of its own, and `node`'s item is not nested in
/// it (whose marker shares `last`'s line).
fn ends_empty_item(doc: &Document, last: NodeId, node: NodeId) -> bool {
	let item = doc.parent(last).and_then(|marker| doc.parent(marker));
	in_marker(doc, node) && item.is_some_and(|item| !doc.ancestors(node).any(|a| a == item))
}

/// The columns list item `li`'s shown marker takes on its line: its text
/// and one space after it (none without a marker).
fn marker_width(doc: &Document, li: NodeId) -> usize {
	doc.children(li)
		.iter()
		.filter(|&&c| {
			is_marker(doc, c)
				&& !doc
					.node(c)
					.style
					.computed
					.is(Property::Display, Keyword::None)
		})
		.find_map(|&m| doc.children(m).iter().find_map(|&t| text_of(doc, t)))
		.map_or_default(|text| match text.trim_end().chars().count() {
			0 => 0,
			n => n + 1,
		})
}

/// Pushes the indent of a line that `node` starts: the marker width of each
/// list item it is in, but the item whose marker heads the line.
fn indent(doc: &Document, node: NodeId, out: &mut String) {
	let mut items = doc
		.ancestors(node)
		.filter(|&n| doc.node(n).tag() == Some(Tag::Li));
	if in_marker(doc, node) {
		items.next();
	}
	let width: usize = items.map(|li| marker_width(doc, li)).sum();
	out.extend(std::iter::repeat_n(' ', width));
}

/// The line break between copied nodes `from` and `to` on different lines:
/// a blank line when it leaves or enters a block the serializer spaces
/// apart ([`SelectionSerializer::spaced`]) or an element copying its source
/// ([`Document::set_copy_source`]).
fn line_break(doc: &Document, from: NodeId, to: NodeId) -> &'static str {
	let serializer = serializer(doc);
	let spaced = |n: NodeId| copies_source(doc, n) || serializer.is_some_and(|s| s.spaced(doc, n));
	let (a, b) = (chain_of(doc, from), chain_of(doc, to));
	let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
	if a[common..].iter().chain(&b[common..]).any(|&n| spaced(n)) {
		"\n\n"
	} else {
		"\n"
	}
}

/// Appends the stored copy text of `c`'s covered items in `range`, joining
/// each with what precedes it: a blank line between two inserted texts when
/// either is spaced, else a line break; and a blank line with a DOM piece
/// (`last`, the last DOM node, or the piece the next one sees through
/// `after`) when the inserted text is spaced or [`line_break`] enters a
/// spaced element from `c` down to that piece. Missing texts are skipped
/// (the app supplies them on its next pass), and so are all of them in a
/// container that is not [`selectable`], as the text of its mounted items
/// is. Whether anything was appended.
fn append_stored(
	doc: &Document,
	c: NodeId,
	range: Range<usize>,
	last: Option<NodeId>,
	out: &mut String,
	after: &mut Option<(NodeId, bool)>,
) -> bool {
	if range.is_empty() || !shown(doc, c) || !selectable(doc, c) {
		return false;
	}
	let mut any = false;
	for index in range {
		let Some((spaced, text)) = doc.virtuals.get(&c).and_then(|v| v.stored_text(index)) else {
			continue;
		};
		if !out.is_empty() {
			let sep = if let Some((_, prev_spaced)) = *after {
				if prev_spaced || spaced { "\n\n" } else { "\n" }
			} else {
				let dom_spaced = last.is_some_and(|node| line_break(doc, c, node) == "\n\n");
				if spaced || dom_spaced { "\n\n" } else { "\n" }
			};
			out.push_str(sep);
		}
		out.push_str(text);
		*after = Some((c, spaced));
		any = true;
	}
	any
}

/// The selected text (see [`super::selection_text`]); with `source`, the
/// source of what is selected in elements copying it
/// ([`super::selection_source`]).
pub(super) fn text(doc: &Document, source: bool) -> String {
	let mut out = String::new();
	let Some(bounds) = Bounds::new(doc) else {
		return out;
	};
	let mut last_holder = None;
	let mut last_cell: Option<(NodeId, NodeId, usize)> = None;
	let mut last_row: Option<NodeId> = None;
	let mut last: Option<NodeId> = None;
	// An outside list marker (or a `::before` drawing one) lays out apart
	// from its item's text but heads the item's first line: no line break
	// after it, a space when the marker has none.
	let mut after_marker = false;
	// The element whose copy text or source stands in for its content.
	let mut replaced: Option<NodeId> = None;
	// The walk starts at a text node, maybe inside an element copying its
	// source: it is entered there.
	let mut first = true;
	// Copied containers whose unmounted covered items the walk still owes
	// text: the container, its covered range and the next covered item to
	// emit.
	let mut copies: Vec<(NodeId, Range<usize>, usize)> = Vec::new();
	// The last inserted stored text's container and spacing, to join the
	// next DOM piece with it.
	let mut after: Option<(NodeId, bool)> = None;
	let any_copied = doc.virtuals.values().any(|v| v.copied());
	walk(doc, bounds.start.node, bounds.end.node, |node| {
		// Leave the copied containers this node is not inside: emit the
		// covered items they still owe after the last one the walk visited.
		if !copies.is_empty() {
			copies.retain(|(c, covered, next)| {
				if doc.inclusive_ancestors(node).any(|n| n == *c) {
					return true;
				}
				if append_stored(doc, *c, *next..covered.end, last, &mut out, &mut after) {
					after_marker = false;
				}
				false
			});
		}
		// Enter the copied containers this node lies in, so items they hold
		// that the walk never reaches still copy.
		if any_copied {
			for c in doc.inclusive_ancestors(node) {
				if copies.iter().any(|&(cc, ..)| cc == c) {
					continue;
				}
				let Some(v) = doc.virtuals.get(&c) else {
					continue;
				};
				if v.copied() {
					let covered = v.covered();
					if !covered.is_empty() {
						copies.push((c, covered.clone(), covered.start));
					}
				}
			}
		}
		// An item element of a copied container: emit the covered items
		// between the last one emitted and this one.
		if any_copied
			&& let Some(c) = doc.parent(node)
			&& let Some(v) = doc.virtuals.get(&c)
			&& v.copied()
			&& let Some(index) = doc.item_index(c, node)
		{
			if let Some(state) = copies.iter_mut().find(|(cc, ..)| *cc == c) {
				let high = index.min(state.1.end);
				if append_stored(doc, c, state.2..high, last, &mut out, &mut after) {
					after_marker = false;
				}
				state.2 = state.2.max(index + 1).min(state.1.end);
			} else {
				let covered = v.covered();
				let high = index.min(covered.end);
				let mut next = covered.start;
				if append_stored(doc, c, next..high, last, &mut out, &mut after) {
					after_marker = false;
				}
				next = next.max(index + 1).min(covered.end);
				copies.push((c, covered, next));
			}
		}
		if let Some(element) = replaced {
			if doc.ancestors(node).any(|a| a == element) {
				return;
			}
			replaced = None;
		}
		let region = if !source {
			None
		} else if std::mem::take(&mut first) {
			bounds.start_chain.iter().find(|&n| copies_source(doc, n))
		} else {
			Some(node).filter(|&n| copies_source(doc, n))
		};
		let source = region.and_then(|r| Some((r, source_piece(doc, &bounds, r)?)));
		let (node, piece) = if let Some((region, source)) = source {
			replaced = Some(region);
			(region, Cow::Owned(source))
		} else if crossed_row(doc, &bounds, node) {
			// Its line starts here, so a row without text of its own (a
			// blank diff line) still copies as a line.
			(node, Cow::Borrowed(""))
		} else {
			let Some(piece) = copied_piece(doc, &bounds, node) else {
				return;
			};
			if !doc.node(node).is_text() {
				replaced = Some(node);
			}
			(node, piece)
		};
		// Content laid out outside any inline formatting context (a block
		// formula) is a line of its own.
		let holder =
			line_of(doc, node).map_or((node, None), |(owner, inline)| (owner, Some(inline.origin)));
		let cell = cell_of(doc, node);
		let row = one_line_of(doc, node);
		let breaks = |from: Option<NodeId>| from.map_or("\n", |from| line_break(doc, from, node));
		let empty_item = after_marker && last.is_some_and(|last| ends_empty_item(doc, last, node));
		if !out.is_empty()
			&& let Some((c, spaced)) = after.take()
		{
			// A DOM piece follows an inserted text: a blank line when the
			// inserted text is spaced or the DOM side enters a spaced
			// element from the container down to this piece.
			let blank = spaced || line_break(doc, c, node) == "\n\n";
			out.push_str(if blank { "\n\n" } else { "\n" });
			after_marker = false;
		} else if row.is_some() && row == last_row {
			// Boxes side by side in an element copying as one line join.
		} else if !out.is_empty() && Some(holder) != last_holder && after_marker && !empty_item {
			if !out.ends_with(char::is_whitespace) && !piece.starts_with(char::is_whitespace) {
				out.push(' ');
			}
		} else if !out.is_empty() && Some(holder) != last_holder {
			if empty_item {
				out.truncate(out.trim_end_matches(' ').len());
			}
			// Cells end with a tab each (as many as the row's empty cells
			// skipped), rows with a line break; blocks within one cell join
			// with a space, keeping each table row on one line.
			match (last_cell, cell) {
				(Some((a, ..)), Some((b, ..))) if a == b => out.push(' '),
				(Some((_, row_a, a)), Some((_, row_b, b))) if row_a == row_b => {
					out.extend(std::iter::repeat_n('\t', b.saturating_sub(a).max(1)));
				},
				(Some(_), Some((.., b))) => {
					out.push('\n');
					out.extend(std::iter::repeat_n('\t', b));
				},
				(None, Some((.., b))) => {
					out.push_str(breaks(last));
					out.extend(std::iter::repeat_n('\t', b));
				},
				_ => {
					out.push_str(breaks(last));
					indent(doc, node, &mut out);
				},
			}
		}
		last_holder = Some(holder);
		last_cell = cell;
		last_row = row;
		last = Some(node);
		after_marker = in_marker(doc, node);
		out.push_str(&piece);
	});
	for (c, covered, next) in copies {
		append_stored(doc, c, next..covered.end, last, &mut out, &mut after);
	}
	out
}

/// The inline formatting context whose line `node` sits on, and its owner.
/// An atomic inline box (`inline-block`, such as inline code drawn as a
/// chip) holds a context of its own but sits on its container's line, so its
/// text copies onto that line rather than one of its own.
fn line_of(doc: &Document, node: NodeId) -> Option<(NodeId, &InlineLayout)> {
	let (mut owner, mut inline) = inline_layout(doc, node)?;
	while matches!(
		doc.node(owner).style.computed.keyword(Property::Display),
		Some(Keyword::InlineBlock | Keyword::InlineFlex | Keyword::InlineGrid)
	) && let Some(outer) = inline_layout(doc, owner)
	{
		(owner, inline) = outer;
	}
	Some((owner, inline))
}

/// The viewport rectangles the selection highlights (see
/// [`super::selection_rects`]).
pub(super) fn rects(doc: &Document) -> Vec<gfx::Rect> {
	let mut out = Vec::new();
	let Some(bounds) = Bounds::new(doc) else {
		return out;
	};
	let mut last = None;
	walk(doc, bounds.start.node, bounds.end.node, |node| {
		if let Some(painted) = painted_text(doc, node) {
			if bounds.painted_range(doc, node, painted.end()).is_some() {
				out.extend(painted.rects(doc));
			}
			return;
		}
		let Some((a, b)) = bounds.range_in(doc, node) else {
			return;
		};
		let Some((holder, inline, span)) = next_span_of(doc, last, node) else {
			return;
		};
		last = Some((holder, inline, span));
		let rects = inline.paragraph.selection_rects((span, a), (span, b));
		out.extend(
			rects
				.into_iter()
				.map(paragraph_to_viewport(doc, holder, inline)),
		);
	});
	out
}

/// Puts the document selection on the clipboard ([`Document::copy`]); false
/// when nothing is selected.
pub(super) fn copy(doc: &mut Document) -> bool {
	let text = text(doc, false);
	if text.is_empty() {
		return false;
	}
	doc.input.copied = Some(text);
	true
}

impl Document {
	/// Clears the document text selection (DOM
	/// `getSelection().removeAllRanges()`).
	pub fn clear_selection(&mut self) {
		set_selection(self, None);
	}

	/// Selects the text between `anchor` and `focus` (DOM
	/// `getSelection().setBaseAndExtent()`); nothing when one is stale. A
	/// finger or a mouse still dragging a selection whose text was redrawn goes
	/// on from `anchor`.
	pub fn select_text(&mut self, anchor: TextPos, focus: TextPos) {
		set_selection(self, Some(Selection { anchor, focus }));
	}

	/// Widens the document selection to the whole paragraphs its ends are in,
	/// a formula at their edges ([`Self::atom_text`]) included. Does nothing
	/// without one.
	pub fn select_paragraphs(&mut self) {
		if let Some((start, end)) = self.input.ordered
			&& start.is_current(self)
			&& end.is_current(self)
		{
			let anchor = paragraph_edge(self, start, false);
			let focus = paragraph_edge(self, end, true);
			self.select_text(anchor, focus);
		}
	}

	/// Selects all the displayed selectable text under `node` and what copies
	/// as text there ([`Self::atom_text`]; DOM
	/// `getSelection().selectAllChildren()`). Does nothing when it has none.
	pub fn select_all_in(&mut self, node: NodeId) {
		let mut ends: Option<(TextPos, TextPos)> = None;
		let mut stack = vec![node];
		while let Some(n) = stack.pop() {
			if let Some((first, last)) = whole(self, n) {
				if first != last && selectable(self, n) {
					ends = Some((ends.map_or(first, |(start, _)| start), last));
				}
				continue;
			}
			if shown(self, n) {
				stack.extend(self.children(n).iter().rev());
			}
		}
		if let Some((anchor, focus)) = ends {
			self.select_text(anchor, focus);
		}
	}

	/// Makes a selection covering element `node` whole copy `text` in place
	/// of its content (a typeset formula's TeX source, an image's alt text),
	/// or its content again (`None`).
	pub fn set_copy_text(&mut self, node: NodeId, text: Option<Box<str>>) {
		self.node_mut(node).input.copy_text = text;
	}

	/// What element `node` copies as ([`Self::set_copy_text`]) when it stands
	/// in a selection as one character does: it draws no text and can be
	/// selected (a typeset formula). A [`TextPos`] at it has offset 0 before it
	/// and 1 after it. `None` for any other node.
	pub fn atom_text(&self, node: NodeId) -> Option<&str> {
		atom_of(self, node)
	}

	/// Makes the text of element `node`, one text node, copy with `marks`
	/// around it: both when all of it is selected, else the one on a side the
	/// selection runs out of; or as drawn again (`None`).
	pub fn set_copy_marks(&mut self, node: NodeId, marks: Option<CopyMarks>) {
		self.node_mut(node).input.copy_marks = marks.map(Box::new);
	}

	/// Makes a selection inside element `node` copy the source `source`
	/// gives for it in place of the text drawn there (rendered Markdown's),
	/// set apart from what is copied around it by a blank line; or its drawn
	/// text again (`None`).
	pub fn set_copy_source(&mut self, node: NodeId, source: Option<Rc<dyn SourceCopy>>) {
		self.node_mut(node).input.copy_source = source;
	}

	/// Sets how the selection copies where content conventions decide
	/// ([`SelectionSerializer`]), or the plain rule again (`None`).
	pub fn set_selection_serializer(&mut self, serializer: Option<Rc<dyn SelectionSerializer>>) {
		self.input.serializer = serializer;
	}

	/// Makes element `node` paint `text` itself ([`PaintedText`], a
	/// terminal's cells) for the document selection to run through, or no
	/// longer (`None`).
	pub fn set_painted_text(&mut self, node: NodeId, text: Option<Rc<dyn PaintedText>>) {
		let on = text.is_some();
		self.node_mut(node).input.painted_text = text;
		self.input.painted.retain(|&(n, _)| n != node);
		if on {
			self.input.painted.push((node, None));
		}
	}

	/// The text position under viewport point `pos` (CSS px), or the
	/// nearest one in the element there when the point is over its padding,
	/// a gap between paragraphs or past a line's end (DOM
	/// `caretPositionFromPoint`). Ignores `user-select`: editors that draw
	/// their own selection over rendered text (Markdown) map pointers with
	/// it. `None` when no laid-out text is near. Layout must be current.
	pub fn text_position_at(&self, pos: gfx::Vec2) -> Option<TextPos> {
		position_near(self, element_at(self, pos), pos)
	}

	/// Extends the document text selection drag in progress
	/// ([`super::InputState::selecting_text`]) to viewport point `pos` inside
	/// `block`, or to the text of `block` nearest to it when something else is
	/// there: for a view that scrolls `block` itself under a drag held past its
	/// edge, as [`super::autoscroll`] does for scroll containers. Reads the last
	/// layout; nothing without a drag.
	pub fn drag_selection_in(&mut self, block: NodeId, pos: gfx::Vec2) {
		let Some(Drag::Text { unit, origin }) = self.input.drag else {
			return;
		};
		let element = hit_within(self, block, pos);
		drag(self, element, unit, origin, pos);
	}

	/// Like [`Self::text_position_at`] for keyboard motion in a text block.
	/// Keep hits on nested inline boxes, but if the block is covered or
	/// clipped, search its own lines instead of the document under the point.
	pub fn text_position_in(&self, block: NodeId, pos: gfx::Vec2) -> Option<TextPos> {
		position_near(self, hit_within(self, block, pos), pos)
	}

	/// The caret at `at` as a zero-width viewport rect (CSS px, through
	/// transforms and scrolling) spanning its line box: where an editor
	/// draws the caret and reports it to the IME
	/// ([`Document::set_edit_caret`]). Beside a formula ([`Self::atom_text`])
	/// laid out as a block it spans that box. `None` for a stale position, an
	/// offset that is not a UTF-8 boundary or a node without laid-out text.
	pub fn caret_rect(&self, at: TextPos) -> Option<gfx::Rect> {
		caret_rect(self, at)
	}

	/// The viewport rects (CSS px, through transforms and scrolling)
	/// covering the text between `a` and `b` (either order): one per line
	/// of each paragraph the range crosses, in document order — a text
	/// selection's highlight. Empty for a collapsed range or ends outside
	/// laid-out text.
	pub fn text_rects(&self, a: TextPos, b: TextPos) -> SmallVec<[gfx::Rect; 4]> {
		range_rects(self, a, b)
	}

	/// The viewport rect (CSS px, through transforms and scrolling) of each
	/// laid-out character (grapheme cluster) of the text between `a` and `b`
	/// (either order) with its text node and byte range there, in document
	/// order: the character's width across its line box (a forced line
	/// break's is empty, where its line ends). Characters not laid out
	/// (hidden, or spaces dropped at a soft wrap) have none; a run of
	/// collapsed spaces has one.
	/// Measures a whole text in one pass per paragraph, where
	/// [`Document::text_rects`] per character scans the paragraph each time.
	pub fn char_rects(&self, a: TextPos, b: TextPos) -> Vec<(NodeId, Range<usize>, gfx::Rect)> {
		char_rects(self, a, b)
	}
}
