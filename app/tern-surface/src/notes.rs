//! Text ranges in surface nodes, as hosts read and mark them.
//!
//! A range names a node by its id (the program's: it stays while the
//! program keeps the node, through redraws, resizes, folds and a window
//! reattaching) and its bytes in one of two texts ([`Of`]):
//! - [`Of::Source`]: an `md` node's Markdown source (its `text` prop), so a
//!   range over rendered Markdown names the Markdown that draws it, which a
//!   redraw at another width draws again.
//! - [`Of::Drawn`]: the text the node itself draws (its element's text without
//!   its child nodes' or the view's decorations, as the find counts it): a
//!   `text` node's spans, a `code` node's lines.
//!
//! Hosts read where the window's text selection lies in a view
//! ([`View::selection`]): a [`Selected`] per node whose own text it covers,
//! in document order, with the chat message the node is in (its `prompt` or
//! `reply`). And they mark ranges with [`Note`]s ([`View::set_notes`]),
//! which never touch the document or the DOM it draws: every
//! [`crate::View::fit`] while any are set measures their ranges' line
//! boxes anew when their node moved or laid out again (a wrap, a resize, a
//! streamed append, a block laid out lazily once in reach), and draws them
//! in an overlay over `main` (`div.sf-deco.sf-notes` at `main`'s origin,
//! as the find's match is drawn): a `span.sf-note-mark` over each line box,
//! `data-look` its look (a highlight or an underline), `data-tone` its tone
//! and `.muted` its quiet variant, and its badge, a flat chip
//! (`button.sf-note-badge`) in the margin right of the node when there is
//! room there, else after the range's last line. The marks take no
//! pointer, so selecting and copying the text are as without them; a plain
//! click on a marked range (one that selected nothing) or its badge, and
//! the pointer coming onto or leaving them, queue [`Output::Note`] for the
//! host to hand the note's owner.

use stencil_term::{Kind, Node, Surface, surface::part};
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, NodeId, Tag, TextPos,
	css::{Length, Property},
	gfx,
};

use crate::{
	find, kinds,
	view::{Cx, Mounted, Output, State},
};

/// Most ranges one note covers.
pub const RANGES_MAX: usize = 16;

/// Gap (window px) between a node and a badge in the margin right of it,
/// and between a range's last line and a badge after it.
const BADGE_GAP: f32 = 8.0;
/// A badge's height (CSS px, as `.sf-note-badge` sets it).
const BADGE_HEIGHT: f32 = 18.0;
/// Gap (CSS px) between badges stacked down out of each other's way.
const BADGE_STACK_GAP: f32 = 4.0;

/// What a range's byte offsets count (see the module docs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Of {
	/// An `md` node's Markdown source.
	Source,
	/// The text the node draws.
	#[default]
	Drawn,
}

impl Of {
	/// Its word (`source`, `drawn`).
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Source => "source",
			Self::Drawn => "drawn",
		}
	}

	/// The [`Of`] word `word` names.
	#[must_use]
	pub fn parse(word: &str) -> Option<Self> {
		match word {
			"source" => Some(Self::Source),
			"drawn" => Some(Self::Drawn),
			_ => None,
		}
	}
}

/// Bytes `from..to` of node `node`'s text ([`Of`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextRange {
	/// The node's id.
	pub node: String,
	/// The first byte.
	pub from: usize,
	/// Past the last byte.
	pub to:   usize,
	/// Which text the offsets count.
	pub of:   Of,
}

/// The part of the window's selection in one node ([`View::selection`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selected {
	/// Where it is.
	pub range:   TextRange,
	/// The node's kind (`md`, `text`, …).
	pub kind:    &'static str,
	/// The text the range covers: the Markdown that draws it in an `md`
	/// node, else what it draws.
	pub text:    String,
	/// The id of the chat message the node is in (itself or its nearest
	/// `prompt` or `reply` ancestor), when it is in one.
	pub message: Option<String>,
	/// That message's part: [`part::Chat::Prompt`] (the user's) or
	/// [`part::Chat::Reply`] (the program's).
	pub part:    Option<part::Chat>,
	/// The node is inside a thought of its reply.
	pub thought: bool,
}

/// How a note marks its ranges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Look {
	/// A wash behind the text.
	#[default]
	Highlight,
	/// A line under the text.
	Underline,
}

impl Look {
	/// Its word (`highlight`, `underline`): the marks' `data-look`.
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Highlight => "highlight",
			Self::Underline => "underline",
		}
	}

	/// The [`Look`] word `word` names.
	#[must_use]
	pub fn parse(word: &str) -> Option<Self> {
		match word {
			"highlight" => Some(Self::Highlight),
			"underline" => Some(Self::Underline),
			_ => None,
		}
	}
}

/// A host's mark over ranges of a view's text (see the module docs).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Note {
	/// Who set it (a plugin): [`Output::Note`] names it.
	pub owner:   String,
	/// Its id among its owner's.
	pub id:      String,
	/// The surface (its program's id) its nodes are in; `None`: any of the
	/// pane's.
	pub surface: Option<String>,
	/// What it marks, at most [`RANGES_MAX`]; a range whose node isn't
	/// drawn shows nothing.
	pub ranges:  Vec<TextRange>,
	/// How it marks them.
	pub look:    Look,
	/// Its tone (one of [`crate::tokens::TONES`]; `accent` when unset).
	pub tone:    Option<String>,
	/// The quiet variant of its tone.
	pub muted:   bool,
	/// The label of its badge (`Question`, `Edit comment`), when it has one.
	pub badge:   Option<String>,
	/// Its tooltip and accessible name.
	pub title:   Option<String>,
}

/// What happened to a note ([`Output::Note`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoteAct {
	/// A plain click on its range or its badge.
	Click,
	/// The pointer came onto it.
	Enter,
	/// The pointer left it.
	Leave,
}

impl NoteAct {
	/// Its word (`click`, `enter`, `leave`).
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Click => "click",
			Self::Enter => "enter",
			Self::Leave => "leave",
		}
	}
}

/// A view's notes and where they were drawn (the view state's).
#[derive(Default)]
pub(crate) struct Notes {
	/// The notes, as set.
	list:      Vec<Note>,
	/// Each note's line boxes in `main` (window px from its origin), and
	/// its badge's place there.
	drawn:     Vec<Drawn>,
	/// What the boxes and badges were measured from; `None`: measure them again.
	stamp:     Option<Measurement>,
	/// The overlay, once made.
	layer:     Option<NodeId>,
	/// The note under the pointer.
	hovered:   Option<usize>,
	/// `main` hears the pointer for them.
	listening: bool,
}

/// A note's last measurements and the overlay nodes that paint them.
#[derive(Default)]
struct Drawn {
	boxes:  Vec<gfx::Rect>,
	badge:  Option<gfx::Vec2>,
	marks:  Vec<NodeId>,
	button: Option<NodeId>,
}

/// The room for badges can change even when the marked nodes stay put.
#[derive(PartialEq)]
struct Measurement {
	width:  f32,
	zoom:   f32,
	/// One stamp per range, `None` if its node isn't drawn.
	ranges: Vec<Option<Stamp>>,
}

/// A drawn range's node element and its place and layout, when measured.
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
	el:     NodeId,
	layout: u64,
	text:   u64,
	rect:   gfx::Rect,
}

/// Sets `notes` in place of the view's (the same ones again change
/// nothing); the next [`fit`] draws them. True when they changed: the view
/// must fit again even with nothing else moved.
pub(crate) fn set(ui: &mut Document, st: &mut State, notes: Vec<Note>) -> bool {
	let n = &mut st.chrome.notes;
	if n.list == notes {
		return false;
	}
	if let Some(old) = n.hovered.take().and_then(|i| n.list.get(i)) {
		let (owner, id) = (old.owner.clone(), old.id.clone());
		st.out.push(Output::Note { owner, id, act: NoteAct::Leave });
	}
	let n = &mut st.chrome.notes;
	n.list = notes;
	n.drawn.clear();
	n.stamp = None;
	if let Some(layer) = n.layer.take() {
		ui.remove(layer);
	}
	st.dirty = true;
	true
}

/// Measures and draws the notes when what they mark moved or laid out
/// again since they were drawn; true when the DOM changed. The end of
/// [`crate::View::fit`].
pub(crate) fn fit(cx: &mut Cx<'_>) -> bool {
	if cx.st.chrome.notes.list.is_empty() {
		return false;
	}
	let main = cx.st.regions[0];
	if !cx.st.chrome.notes.listening {
		cx.st.chrome.notes.listening = true;
		cx.on(main, EventKind::Click, clicked);
		cx.on(main, EventKind::PointerMove, moved);
		cx.on(main, EventKind::PointerLeave, |st, _, _| hover(st, None));
	}
	let region = cx.ui.rect(main).raw();
	let origin = region.origin();
	let zoom = cx.ui.current_zoom(main).max(f32::EPSILON);
	let surface = cx.surface.id();
	let mut stamp = Measurement { width: region.w, zoom, ranges: Vec::new() };
	for note in &cx.st.chrome.notes.list {
		let shown = note.surface.as_deref().is_none_or(|s| s == surface);
		for range in &note.ranges {
			let el = shown.then(|| drawn_el(cx.ui, cx.st, &range.node)).flatten();
			stamp.ranges.push(el.map(|el| Stamp {
				el,
				layout: cx.ui.layout_revision(el),
				text: cx.ui.text_revision(el),
				rect: cx.ui.rect(el).raw() - origin,
			}));
		}
	}
	if cx.st.chrome.notes.stamp.as_ref() == Some(&stamp) {
		return false;
	}
	let main_w = region.w;
	let notes = &mut cx.st.chrome.notes;
	notes.drawn.resize_with(notes.list.len(), Drawn::default);
	let mut badges = Vec::<gfx::Rect>::new();
	let mut at = 0;
	for (note, drawn) in notes.list.iter().zip(&mut notes.drawn) {
		let boxes = &mut drawn.boxes;
		boxes.clear();
		let mut node_right = 0.0_f32;
		for range in &note.ranges {
			let drawn_at = stamp.ranges[at];
			at += 1;
			let Some(s) = drawn_at else {
				continue;
			};
			let Some(m) = cx.st.nodes.get(&range.node) else {
				continue;
			};
			let lines = boxes_of(cx.ui, m, range);
			if !lines.is_empty() {
				node_right = node_right.max(s.rect.right());
			}
			boxes.extend(lines.into_iter().map(|b| b - origin));
		}
		drawn.badge = note.badge.as_deref().and_then(|label| {
			let (first, last) = (boxes.first()?, boxes.last()?);
			// A flat chip of 11 px text: about 6.5 px a character, padded.
			let width = (label.chars().count() as f32 * 6.5 + 12.0) * zoom;
			let margin = node_right + BADGE_GAP;
			let (x, y) = if margin + width <= main_w {
				(margin, first.y)
			} else {
				let x = (last.right() + BADGE_GAP).min((main_w - width).max(0.0));
				(x, last.y)
			};
			let mut rect = gfx::Rect::new(x, y, width, BADGE_HEIGHT * zoom);
			for other in &badges {
				if rect.intersects(other) {
					rect.y = other.bottom() + BADGE_STACK_GAP * zoom;
				}
			}
			let slot = badges.partition_point(|other| other.y <= rect.y);
			badges.insert(slot, rect);
			Some(rect.origin())
		});
	}
	notes.stamp = Some(stamp);
	draw(cx.ui, main, notes, zoom);
	true
}

/// Node `id`'s element, when it is drawn in the view.
fn drawn_el(ui: &Document, st: &State, id: &str) -> Option<NodeId> {
	st.nodes
		.get(id)
		.map(|m| m.el)
		.filter(|&el| ui.contains(el) && ui.is_attached(el))
}

/// The viewport boxes of the lines `range` takes in drawn node `m`; empty
/// when none of it is laid out.
fn boxes_of(ui: &Document, m: &Mounted, range: &TextRange) -> Vec<gfx::Rect> {
	let ends = match (m.kind, range.of) {
		(Kind::Md, Of::Source) => kinds::md::text_span(ui, m, range.from, range.to),
		_ => drawn_span(ui, m.el, range.from, range.to),
	};
	ends
		.filter(|(from, to)| from != to)
		.map_or_default(|(from, to)| ui.text_rects(from, to).into_vec())
}

/// The text positions of bytes `from..to` of element `el`'s drawn text
/// ([`find::drawn_text`]), clamped to it.
fn drawn_span(ui: &Document, el: NodeId, from: usize, to: usize) -> Option<(TextPos, TextPos)> {
	let (text, runs) = find::drawn_text(ui, el);
	if runs.is_empty() {
		return None;
	}
	let to = text.floor_char_boundary(to.min(text.len()));
	let from = text.floor_char_boundary(from.min(to));
	// A start in the run starting at or before it, an end in the run
	// starting before it.
	let pos = |at: usize, end: bool| {
		let i = runs
			.partition_point(|&(start, ..)| if end { start < at } else { start <= at })
			.saturating_sub(1);
		let (start, node, len) = runs[i];
		TextPos::new(ui, node, at.saturating_sub(start).min(len))
	};
	Some((pos(from, false), pos(to, true)))
}

/// Each note owns its marks followed by its badge. Keep the buttons
/// attached across reflows so they retain keyboard focus and pointer state.
fn draw(ui: &mut Document, main: NodeId, notes: &mut Notes, zoom: f32) {
	let layer = *notes.layer.get_or_insert_with(|| {
		let el = ui.create(Tag::Div);
		ui.add_class(el, "sf-deco");
		ui.add_class(el, "sf-notes");
		el
	});
	if ui.parent(layer) != Some(main) {
		ui.append(main, layer);
	}
	// Window px into the region's px.
	let px = |v: f32| Length::Px(v / zoom);
	// The first mark of the next visible note anchors newly wrapped lines.
	let mut next = None;
	for (i, (note, drawn)) in notes.list.iter().zip(&mut notes.drawn).enumerate().rev() {
		let tone = note.tone.as_deref().unwrap_or("accent");
		let hovered = notes.hovered == Some(i);
		if drawn.marks.len() > drawn.boxes.len() {
			for mark in drawn.marks.drain(drawn.boxes.len()..) {
				ui.remove(mark);
			}
		}
		drawn.marks.resize_with(drawn.boxes.len(), || {
			let mark = ui.create(Tag::Span);
			ui.add_class(mark, "sf-note-mark");
			ui.set_attr(mark, "aria-hidden", "true");
			ui.set_attr(mark, "data-note", i.to_string());
			ui.set_attr(mark, "data-look", note.look.name());
			ui.set_attr(mark, "data-tone", tone.to_owned());
			ui.toggle_class(mark, "muted", note.muted);
			ui.insert_before(layer, mark, drawn.button.or(next));
			mark
		});
		for (&mark, b) in drawn.marks.iter().zip(&drawn.boxes) {
			ui.toggle_class(mark, "on", hovered);
			ui.set_style(
				mark,
				InlineStyle::new()
					.with(Property::Left, px(b.x))
					.with(Property::Top, px(b.y))
					.with(Property::Width, px(b.w))
					.with(Property::Height, px(b.h)),
			);
		}
		if let (Some(label), Some(at)) = (note.badge.as_deref(), drawn.badge) {
			let badge = *drawn.button.get_or_insert_with(|| {
				let badge = ui.create(Tag::Button);
				ui.add_class(badge, "sf-note-badge");
				ui.set_attr(badge, "type", "button");
				ui.set_attr(badge, "data-note", i.to_string());
				ui.set_attr(badge, "data-tone", tone.to_owned());
				ui.toggle_class(badge, "muted", note.muted);
				if let Some(title) = note.title.as_deref() {
					ui.set_attr(badge, "aria-label", format!("{label}: {title}"));
				}
				ui.set_text(badge, label);
				ui.insert_before(layer, badge, next);
				badge
			});
			ui.toggle_class(badge, "on", hovered);
			ui.set_style(
				badge,
				InlineStyle::new()
					.with(Property::Left, px(at.x))
					.with(Property::Top, px(at.y)),
			);
		} else if let Some(badge) = drawn.button.take() {
			ui.remove(badge);
		}
		next = drawn.marks.first().copied().or(next);
	}
}

/// The note at viewport point (`x`, `y`) of `main`: the one whose badge is
/// `target` or holds it, else the last one set with a box there.
fn note_at(ui: &Document, st: &State, target: NodeId, x: f32, y: f32) -> Option<usize> {
	let notes = &st.chrome.notes;
	if let Some(i) = ui
		.closest(target, ".sf-note-badge")
		.and_then(|badge| ui.attr(badge, "data-note"))
		.and_then(|v| v.text().and_then(|v| v.parse::<usize>().ok()))
		.filter(|&i| i < notes.list.len())
	{
		return Some(i);
	}
	let origin = ui.rect_now(st.regions[0]).raw().origin();
	let p = gfx::Vec2::new(x, y) - origin;
	notes
		.drawn
		.iter()
		.rposition(|d| d.boxes.iter().any(|b| b.contains(p)))
}

/// A click in `main`: on a note's badge, or a plain one on its range.
fn clicked(st: &mut State, ui: &mut Document, ev: &mut Event) {
	let on_badge = ui.closest(ev.target, ".sf-note-badge").is_some();
	if !on_badge && crate::view::click_selected(ui) {
		return;
	}
	let Some(i) = note_at(ui, st, ev.target, ev.x, ev.y) else {
		return;
	};
	if on_badge {
		ev.stop();
	}
	let note = &st.chrome.notes.list[i];
	let (owner, id) = (note.owner.clone(), note.id.clone());
	st.out.push(Output::Note { owner, id, act: NoteAct::Click });
	st.dirty = true;
}

/// The pointer moving over `main`: onto a note, off one.
fn moved(st: &mut State, ui: &mut Document, ev: &mut Event) {
	let at = note_at(ui, st, ev.target, ev.x, ev.y);
	hover(st, at);
	// The hovered note's marks and badge stand out.
	for (i, drawn) in st.chrome.notes.drawn.iter().enumerate() {
		for child in drawn.marks.iter().copied().chain(drawn.button) {
			ui.toggle_class(child, "on", at == Some(i));
		}
	}
}

/// Notes the pointer is on note `at` (`None`: none), queuing a leave of the
/// one it was on and an enter of the new one.
fn hover(st: &mut State, at: Option<usize>) {
	let notes = &mut st.chrome.notes;
	if notes.hovered == at {
		return;
	}
	let mut out = Vec::new();
	if let Some(old) = notes.hovered.and_then(|i| notes.list.get(i)) {
		out.push(Output::Note {
			owner: old.owner.clone(),
			id:    old.id.clone(),
			act:   NoteAct::Leave,
		});
	}
	if let Some(new) = at.and_then(|i| notes.list.get(i)) {
		out.push(Output::Note {
			owner: new.owner.clone(),
			id:    new.id.clone(),
			act:   NoteAct::Enter,
		});
	}
	notes.hovered = at;
	st.out.extend(out);
	st.dirty = true;
}

/// The part of the selection in drawn node `node` (`m`), when it covers
/// some of the node's own text (see [`View::selection`]).
pub(crate) fn selected(
	ui: &Document,
	doc: &stencil_term::Document,
	node: &Node,
	m: &Mounted,
) -> Option<Selected> {
	let (text, runs) = find::drawn_text(ui, m.el);
	let mut first = None;
	let mut last = None;
	for &(at, text_node, _) in &runs {
		let Some((from, to)) = stencil_ui::input::selection_range(ui, text_node) else {
			continue;
		};
		if first.is_none() {
			first = Some((at + from, TextPos::new(ui, text_node, from)));
		}
		last = Some((at + to, TextPos::new(ui, text_node, to)));
	}
	let ((from, start), (to, end)) = (first?, last?);
	let id = node.id().to_owned();
	let source = (m.kind == Kind::Md)
		.then(|| {
			let (from, to) = kinds::md::source_span(ui, m, start, end)?;
			let text = kinds::md::source(m)?.get(from..to)?.to_owned();
			Some((TextRange { node: id.clone(), from, to, of: Of::Source }, text))
		})
		.flatten();
	let (range, text) = match source {
		Some(found) => found,
		None => (TextRange { node: id, from, to, of: Of::Drawn }, text.get(from..to)?.to_owned()),
	};
	let (message, part, thought) = message_of(doc, node);
	Some(Selected { range, kind: node.kind().as_str(), text, message, part, thought })
}

/// The chat message `node` is in (itself or its nearest `prompt` or
/// `reply` ancestor) and its part, and whether a thought holds the node.
fn message_of(
	doc: &stencil_term::Document,
	node: &Node,
) -> (Option<String>, Option<part::Chat>, bool) {
	let mut thought = false;
	let mut at = Some(node);
	while let Some(n) = at {
		match part::chat(n) {
			Some(part::Chat::Thought) => thought = true,
			Some(p @ (part::Chat::Prompt | part::Chat::Reply)) => {
				return (Some(n.id().to_owned()), Some(p), thought);
			},
			_ => {},
		}
		at = n.parent().and_then(|p| doc.get(p));
	}
	(None, None, thought)
}

/// Where the window's text selection lies in view state `st` drawing
/// `surface` ([`crate::View::selection`]).
pub(crate) fn selection(ui: &Document, st: &State, surface: &Surface) -> Vec<Selected> {
	let Some(sel) = ui.input().selection() else {
		return Vec::new();
	};
	let inside = |n: NodeId| ui.inclusive_ancestors(n).any(|a| st.regions.contains(&a));
	if !inside(sel.anchor.node) && !inside(sel.focus.node) {
		return Vec::new();
	}
	let doc = surface.doc();
	let mut out = Vec::new();
	let mut stack = vec![doc.root()];
	while let Some(node) = stack.pop() {
		let children: Vec<&Node> = doc.children(node).collect();
		stack.extend(children.into_iter().rev());
		let Some(m) = st.nodes.get(node.id()) else {
			continue;
		};
		if !ui.contains(m.el) || !ui.is_attached(m.el) {
			continue;
		}
		out.extend(selected(ui, doc, node, m));
	}
	out
}
