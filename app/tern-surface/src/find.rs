//! The host find's current match in a view ([`View::set_hit`]).
//!
//! A host's find (Tern's find bar) searches surface documents, where nodes
//! may be virtualized away: it counts the occurrences of a [`Query`] in each
//! node's own text and shows one at a time as a [`Hit`], occurrence `nth` of
//! the query in node `id`. Every [`View::fit`] while it is set:
//! - opens what hides the node, each once per match (one the user folds again
//!   stays folded): a collapsed card, section, tool or agent above it, as a
//!   click on its head does, the program told; the lead of a thought chain such
//!   a section follows; the folded work run its block is in.
//! - finds the occurrence in the node's drawn text (its element's text, leaving
//!   out its descendant nodes' elements, whose text is theirs, and the view's
//!   decorations) and marks it: a `div.sf-find-mark` over each line it takes,
//!   in a `div.sf-deco.sf-find` overlay at `main`'s origin. Drawn text holding
//!   fewer occurrences than the document's (markup the source holds, such as a
//!   link's URL) marks its last one; on the phone, whose text menu finds a
//!   selection by its source, one crossing Markdown's markup is marked over the
//!   text that source draws; none at all, or a whole-node hit (a command block,
//!   found in raw output its drawn view may not show), rings the node
//!   (`.sf-hit`) instead. A `kv`, `table` or `tree` counts its rows' text
//!   ([`stencil_term::searchable_text`]) and marks the occurrence in the row
//!   drawing it, as a `code` block does in its line's row; a row not mounted
//!   yet is scrolled toward, its estimated place standing for the match until
//!   it mounts.
//!
//! [`View::hit_offset`] then says where the match is in `main`, for the host
//! to scroll the pane to it, and [`View::hit_rect`] where it is on screen.
//!
//! ```ignore
//! let query = Query::new("needle").expect("not empty");
//! view.set_hit(ui, Some(Hit { id: "m1".into(), occurrence: Some((query, 0)) }));
//! // a frame later, once fitted:
//! if let Some((top, h)) = view.hit_offset() { /* scroll the pane to it */ }
//! ```
//!
//! [`View::set_hit`]: crate::View::set_hit
//! [`View::fit`]: crate::View::fit
//! [`View::hit_offset`]: crate::View::hit_offset
//! [`View::hit_rect`]: crate::View::hit_rect

use std::ops::Range;

use regex::{Regex, RegexBuilder};
use stencil_term::{Node, surface::EpochId};
use stencil_ui::{
	Document, InlineStyle, NodeId, NodeKind, Tag, TextPos,
	css::{Keyword, Length, Property},
	gfx,
};

use crate::{
	fold, kinds, thoughts,
	view::{Cx, State},
};

/// A find query as hosts match it in surface text: the literal text,
/// case-insensitively (Unicode simple case folding, as
/// `stencil_term::Marker::itext` matches cells).
#[derive(Clone, Debug)]
pub struct Query(Regex);

impl Query {
	/// The query for `text`; `None` when it is empty.
	pub fn new(text: &str) -> Option<Self> {
		if text.is_empty() {
			return None;
		}
		RegexBuilder::new(&regex::escape(text))
			.case_insensitive(true)
			.build()
			.ok()
			.map(Self)
	}

	/// Its occurrences in `text` (byte ranges), leftmost first and never
	/// overlapping.
	pub fn find_in<'t>(&'t self, text: &'t str) -> impl Iterator<Item = Range<usize>> + 't {
		self.0.find_iter(text).map(|m| m.range())
	}
}

impl PartialEq for Query {
	fn eq(&self, other: &Self) -> bool {
		self.0.as_str() == other.0.as_str()
	}
}

impl Eq for Query {}

/// The host find's current match ([`crate::View::set_hit`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
	/// The node holding it.
	pub id:         String,
	/// Occurrence `.1` (from 0) of `.0` in the node's own text; `None`: the
	/// whole node.
	pub occurrence: Option<(Query, usize)>,
}

/// The current match as a view draws it
/// ([`Scrolling::hit`](crate::view::Scrolling::hit)).
pub struct Found {
	/// The match.
	hit:      Hit,
	/// Collapsed nodes opened for it.
	opened:   Vec<String>,
	/// Its work run was opened.
	unfolded: bool,
	/// The folded step of its thought's rail was opened.
	stepped:  bool,
	/// When nothing last hid the match that find could open.
	checked:  Option<OpenAt>,
	/// The source and layout the match was last measured from.
	drawn:    Option<Drawn>,
	/// Where it is in `main` (window px from `main`'s top left): the
	/// occurrence's line boxes, or the ringed node's box; empty while not
	/// measured.
	boxes:    Vec<gfx::Rect>,
	/// The node's element, ringed.
	ringed:   Option<NodeId>,
	/// The `div.sf-deco.sf-find` overlay, once made.
	layer:    Option<NodeId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OpenAt {
	doc:       EpochId,
	folds:     u64,
	structure: u64,
}

/// A match's source and geometry, including changes inside its outer box.
#[derive(Clone, Copy, PartialEq)]
struct Drawn {
	el:      NodeId,
	subtree: Option<EpochId>,
	rect:    gfx::Rect,
	glyphs:  Option<MatchGlyphs>,
}

/// The laid-out text and occurrence used to measure a text match.
#[derive(Clone, Copy, PartialEq)]
struct MatchGlyphs {
	target: NodeId,
	nth:    usize,
	layout: u64,
	text:   u64,
}

impl Found {
	/// Takes its marks off: the ring and the overlay; true when either was
	/// shown.
	fn unmark(&mut self, ui: &mut Document) -> bool {
		let ringed = self.ringed.take().filter(|&el| ui.contains(el));
		if let Some(el) = ringed {
			ui.remove_class(el, "sf-hit");
		}
		let layer = self.layer.filter(|&layer| ui.parent(layer).is_some());
		if let Some(layer) = layer {
			ui.detach(layer);
		}
		ringed.is_some() || layer.is_some()
	}
}

/// Shows `hit` as the current match (`None` clears it): it is opened and
/// marked by the next [`fit`]s. The same match again changes nothing.
pub(crate) fn set(ui: &mut Document, st: &mut State, hit: Option<Hit>) {
	if st.scrolling.hit.as_ref().map(|f| &f.hit) == hit.as_ref() {
		return;
	}
	if let Some(mut old) = st.scrolling.hit.take() {
		old.unmark(ui);
		if let Some(layer) = old.layer {
			ui.remove(layer);
		}
	}
	st.scrolling.hit = hit.map(|hit| Found {
		hit,
		opened: Vec::new(),
		unfolded: false,
		stepped: false,
		checked: None,
		drawn: None,
		boxes: Vec::new(),
		ringed: None,
		layer: None,
	});
}

/// Where the current match is in `main`: (top, height), px.
pub(crate) fn offset(st: &State) -> Option<(f32, f32)> {
	let r = bounds(&st.scrolling.hit.as_ref()?.boxes)?;
	Some((r.y, r.h))
}

/// The current match's viewport rect.
pub(crate) fn rect(ui: &mut Document, st: &State) -> Option<gfx::Rect> {
	let r = bounds(&st.scrolling.hit.as_ref()?.boxes)?;
	let main = ui.rect(st.regions[0]).raw();
	Some(r + main.origin())
}

/// Opens what hides the current match, else marks and measures it (see the
/// module docs); true when the DOM changed. The end of [`crate::View::fit`].
pub(crate) fn fit(cx: &mut Cx<'_>) -> bool {
	let Some(mut found) = cx.st.scrolling.hit.take() else {
		return false;
	};
	let at = OpenAt {
		doc:       cx.doc().epoch(),
		folds:     cx.st.transcript.fold_index.revision(),
		structure: cx.ui.structure_generation(),
	};
	let changed = if found.checked != Some(at) && open(cx, &mut found, at) {
		// Laid out anew by the next sync and fit: measured then.
		found.checked = None;
		found.unmark(cx.ui);
		found.drawn = None;
		found.boxes.clear();
		true
	} else {
		found.checked = Some(at);
		mark(cx, &mut found)
	};
	cx.st.scrolling.hit = Some(found);
	changed
}

/// Opens the collapsed nodes above the match (a thought chain's follower
/// by its lead), the folded work run its block is in and the folded step of
/// a thought's rail it is on, each once per match; true when any opened.
fn open(cx: &mut Cx<'_>, found: &mut Found, stamp: OpenAt) -> bool {
	let doc = cx.doc();
	let mut opened = false;
	let mut block = found.hit.id.as_str();
	// Mounts and disclosures can change without affecting the work-fold plan.
	let check_fold = !found.unfolded
		&& !cx.st.transcript.folds.is_empty()
		&& !found
			.checked
			.is_some_and(|last| last.doc == stamp.doc && last.folds == stamp.folds);
	let mut chain = check_fold.then(|| vec![block]);
	let mut at = doc.get(block).and_then(Node::parent);
	while let Some(id) = at.filter(|&p| p != "main") {
		block = id;
		if let Some(chain) = &mut chain {
			chain.push(id);
		}
		let target = thoughts::lead_of(cx.st, id).unwrap_or(id);
		if cx.st.nodes.get(target).and_then(kinds::collapsed) == Some(true)
			&& !found.opened.iter().any(|o| o == target)
		{
			let target = target.to_owned();
			cx.st.flip(cx.ui, &target);
			// The phone says so on the tool's head (`omp-chat-touch.css`).
			if let Some(m) = cx.st.nodes.get(&target)
				&& m.kind == stencil_term::Kind::Tool
			{
				cx.ui.add_class(m.el, "sf-found-open");
			}
			found.opened.push(target);
			opened = true;
		}
		at = doc.get(id).and_then(Node::parent);
	}
	if let Some(chain) = chain
		&& doc.get(block).and_then(Node::parent) == Some("main")
		&& fold::open(cx.ui, cx.st, &chain)
	{
		found.unfolded = true;
		opened = true;
	}
	if !found.stepped
		&& let Some((query, nth)) = &found.hit.occurrence
		&& kinds::md::open_hit(cx, &found.hit.id, query, *nth)
	{
		found.stepped = true;
		opened = true;
	}
	opened
}

/// Finds the match in its drawn node and marks it, when the node or its
/// place changed since it was last measured; true when the DOM changed.
fn mark(cx: &mut Cx<'_>, found: &mut Found) -> bool {
	let main = cx.st.regions[0];
	let Some((el, subtree)) = cx
		.st
		.nodes
		.get(&found.hit.id)
		.map(|m| (m.el, m.subtree))
		.filter(|&(el, _)| cx.ui.contains(el) && cx.ui.is_attached(el))
	else {
		// Not drawn (virtualized away): nothing to mark or measure.
		found.drawn = None;
		found.boxes.clear();
		return found.unmark(cx.ui);
	};
	// Long Markdown, code, diffs and data rows lay out only what is near the
	// viewport: their kinds bring the occurrence's part in, or say where it
	// will be.
	let prepared = found.hit.occurrence.as_ref().and_then(|(query, nth)| {
		let node = cx.doc().get(&found.hit.id)?;
		let mut mounted = cx.st.nodes.remove(&found.hit.id)?;
		let target = match mounted.kind {
			stencil_term::Kind::Md => kinds::md::reveal_hit(cx, node, &mounted, query, *nth),
			stencil_term::Kind::Code => kinds::code::reveal_hit(cx, &mut mounted, query, *nth),
			stencil_term::Kind::Diff => kinds::diff::reveal_hit(cx, node, &mounted, query, *nth),
			stencil_term::Kind::Kv | stencil_term::Kind::Table | stencil_term::Kind::Tree => {
				kinds::data::reveal_hit(cx, node, &mounted, query, *nth)
			},
			_ => None,
		};
		cx.st.nodes.insert(found.hit.id.clone(), mounted);
		target
	});
	let origin = cx.ui.rect(main).raw().origin();
	let local = |b: gfx::Rect| b - origin;
	let prepared = match prepared {
		Some(Ok(target)) => Some(target),
		// A row not mounted yet: where it will be, for the host to scroll
		// to; marked once it mounts.
		Some(Err(away)) => {
			found.drawn = None;
			let changed = found.unmark(cx.ui);
			found.boxes = vec![local(away)];
			return changed;
		},
		None => None,
	};
	let r = cx.ui.rect(el).raw();
	let drawn = Drawn {
		el,
		subtree,
		rect: r - origin,
		glyphs: found.hit.occurrence.as_ref().map(|(_, nth)| {
			let (target, nth) = prepared.unwrap_or((el, *nth));
			MatchGlyphs {
				target,
				nth,
				layout: cx.ui.layout_revision(el),
				text: cx.ui.text_revision(target),
			}
		}),
	};
	if found.drawn == Some(drawn) {
		return false;
	}
	found.drawn = Some(drawn);
	let mut lines = found
		.hit
		.occurrence
		.as_ref()
		.zip(drawn.glyphs)
		.map_or_default(|((query, _), glyphs)| occurrence(cx.ui, glyphs.target, query, glyphs.nth));
	if lines.is_empty()
		&& cx.st.host.phone
		&& let Some((query, nth)) = &found.hit.occurrence
		&& let Some(m) = cx.st.nodes.get(&found.hit.id)
	{
		lines = kinds::md::hit_rects(cx.ui, m, query, *nth);
	}
	found.unmark(cx.ui);
	if lines.is_empty() {
		found.boxes = vec![local(r)];
		cx.ui.add_class(el, "sf-hit");
		found.ringed = Some(el);
	} else {
		found.boxes = lines.into_iter().map(local).collect();
		draw(cx.ui, main, found);
	}
	true
}

/// Puts one `div.sf-find-mark` over each of the match's boxes, in the
/// overlay at `main`'s origin.
fn draw(ui: &mut Document, main: NodeId, found: &mut Found) {
	let layer = *found.layer.get_or_insert_with(|| {
		let el = ui.create(Tag::Div);
		ui.add_class(el, "sf-deco");
		ui.add_class(el, "sf-find");
		ui.set_attr(el, "aria-hidden", "true");
		el
	});
	if ui.parent(layer) != Some(main) {
		ui.append(main, layer);
	}
	let marks = ui.children(layer).to_vec();
	for &extra in marks.iter().skip(found.boxes.len()) {
		ui.remove(extra);
	}
	// Window px into the region's px.
	let zoom = ui.current_zoom(main).max(f32::EPSILON);
	for (i, b) in found.boxes.iter().enumerate() {
		let mark = marks.get(i).copied().unwrap_or_else(|| {
			let el = ui.create(Tag::Div);
			ui.add_class(el, "sf-find-mark");
			ui.append(layer, el);
			el
		});
		ui.set_style(
			mark,
			InlineStyle::new()
				.with(Property::Left, Length::Px(b.x / zoom))
				.with(Property::Top, Length::Px(b.y / zoom))
				.with(Property::Width, Length::Px(b.w / zoom))
				.with(Property::Height, Length::Px(b.h / zoom)),
		);
	}
}

/// The viewport boxes of the lines occurrence `nth` of `query` takes in
/// element `el`'s own drawn text ([`drawn_text`]), its last one when the
/// text holds fewer; empty when it holds none.
fn occurrence(ui: &Document, el: NodeId, query: &Query, nth: usize) -> Vec<gfx::Rect> {
	let (text, runs) = drawn_text(ui, el);
	let Some(found) = query.find_in(&text).take(nth.saturating_add(1)).last() else {
		return Vec::new();
	};
	// Byte `at` of the text in the text node holding it: a start in the run
	// starting at or before it, an end in the run starting before it.
	let pos = |at: usize, end: bool| {
		let i = runs
			.partition_point(|&(start, ..)| if end { start < at } else { start <= at })
			.saturating_sub(1);
		let (start, node, len) = runs[i];
		TextPos::new(ui, node, at.saturating_sub(start).min(len))
	};
	ui.text_rects(pos(found.start, false), pos(found.end, true))
		.into_vec()
}

/// Element `el`'s own drawn text, with each text node's (start, node, byte
/// length) in it: its text nodes in order, a line break around every
/// element that is not inline, leaving out undisplayed elements, the
/// elements of other surface nodes (`data-id`) and the view's decorations
/// projected before a child ([`stencil_ui::Document::projected_owner`]).
pub(crate) fn drawn_text(ui: &Document, el: NodeId) -> (String, Vec<(usize, NodeId, usize)>) {
	/// Ends the line, unless the text is empty or ends one already.
	fn brk(text: &mut String) {
		if !text.is_empty() && !text.ends_with('\n') {
			text.push('\n');
		}
	}
	let mut text = String::new();
	let mut runs = Vec::new();
	// `None` closes an element that is not inline.
	let mut stack = vec![Some(el)];
	while let Some(next) = stack.pop() {
		let Some(n) = next else {
			brk(&mut text);
			continue;
		};
		let node = ui.node(n);
		if node.pseudo.is_some() {
			continue;
		}
		match &node.kind {
			NodeKind::Text(t) => {
				runs.push((text.len(), n, t.len()));
				text.push_str(t);
			},
			NodeKind::Element(_) => {
				let style = &node.style().computed;
				let other =
					n != el && (ui.attr(n, "data-id").is_some() || ui.projected_owner(n).is_some());
				if other || style.is(Property::Display, Keyword::None) {
					continue;
				}
				if !style.is(Property::Display, Keyword::Inline) {
					brk(&mut text);
					stack.push(None);
				}
				stack.extend(node.children.iter().rev().map(|&c| Some(c)));
			},
		}
	}
	(text, runs)
}

/// The box around `boxes`.
fn bounds(boxes: &[gfx::Rect]) -> Option<gfx::Rect> {
	let (first, rest) = boxes.split_first()?;
	Some(rest.iter().fold(*first, |a, b| {
		gfx::Rect::from_corners(a.origin().min(b.origin()), a.max().max(b.max()))
	}))
}
