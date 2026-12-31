//! `doc` (`docs/src/elements/text.md`): a rich Markdown document the user
//! reads, selects, edits in place and comments on.
//!
//! The text is drawn by the rich Markdown editor
//! ([`stencil_markdown::edit::Editor`], node views [`Views`]: formulas as
//! their source, code unhighlighted, a mermaid fence as its diagram and a
//! picture as it shows in an `md` while reading, all as their source while
//! editing) in the `md` kind's prose look
//! (`div.sf-doc-text` is also `.sf-md`, so the rules styling an `md` where
//! the node sits style it alike).
//!
//! **Reading.** Not editing, the editor's root is a plain element: its text
//! takes the document selection as any surface text does (the host's Copy
//! copies it) and keys stay the program's. A mermaid fence shows its
//! diagram, as an `md` node draws it (its Source toggle and Copy too). A
//! picture (`![alt](src)`, or an `<img>` tag alone or in a line of text)
//! draws as in an `md` too, from the host's images ([`crate::Env::images`])
//! with its `src` as written (a `doc` has no `cwd`); a click on a framed one
//! reports [`Output::Image`], and one the host decodes later shows when it
//! lands.
//!
//! **Editing** (`edit`). A double click makes the root an edit context
//! with the caret at the point (`.editing`, an `editing` event; its second
//! press selects no word) and the mermaid fences and pictures their source, and
//! gives it the keyboard: typing, IME composition, the editor's keymap, undo
//! and redo ([`history`]), paste and copy all reach it. The caret and the
//! selection are drawn in `div.sf-doc-over` from the editor's geometry, the
//! composition as `span.sf-doc-preedit` at the caret. Esc (which never
//! reaches the program) or focus leaving the node ends it, focus going back
//! where it was before the double click. Edits go to the program as
//! `change` events with the whole source, [`PAUSE_MS`] after typing pauses
//! and at once when editing ends; a `text` equal to what the doc shows (or
//! last sent: the echo of an older change) is no change, another one
//! replaces the text where it differs, the selection mapped through.
//!
//! **Comments** (`comment`, `comments`). A non-empty selection held still
//! [`STILL_MS`] shows `div.sf-doc-bubble` above it; its Comment button opens
//! a draft card with a field (Enter saves as a `comment` event, ⇧Enter is a
//! newline, Esc cancels) that stays, faded, until `comments` holds its quote
//! at its offset. Each comment's quote is found in the text
//! ([`margin::anchor`]) and tinted (`div.sf-doc-hl`), its card
//! (`div.sf-doc-card`) in the margin at the quote's first line, pushed down
//! past the card before it ([`margin::stack`]; the active card keeps its line).
//! A comment whose quote is gone is orphaned: its card first, `.orphan`, no
//! tint. Clicking a tint or a card makes that comment active (`.active` on
//! both); a card's note opens in a field to edit (Enter sends `comment` with
//! its id), its × sends `uncomment`.
//!
//! **Jump.** `jump: {heading, n}` scrolls heading `heading` (document order,
//! every level) to the top of the doc's scroller, once per new `n` while it
//! is mounted: a doc mounted with a `jump` takes its `n` as shown.
//!
//! Offsets on the wire are UTF-16 code units; the editor's are UTF-8 bytes
//! of the source ([`Editor::offset_of`], [`Editor::pos_of`] map them to tree
//! positions).
//!
//! DOM:
//!
//! ```text
//! div.sf.sf-doc[.editing][.margin] > [div.sf-doc-scroll >
//!   [div.sf-doc-flow > [div.sf-doc-text.sf-md(role=document) > div.md (the editor),
//!    div.sf-doc-hls > div.sf-doc-hl[.active]…,
//!    div.sf-doc-over > [div.sf-doc-sel…, div.sf-doc-caret, span.sf-doc-preedit?]],
//!    div.sf-doc-margin > div.sf-doc-card[data-id][.active][.orphan][.draft][.saved]
//!      > [div.sf-doc-note | textarea.sf-doc-field, button.sf-doc-del]],
//!  div.sf-doc-bubble[.on] > button.sf-doc-bubble-comment]
//! ```

mod history;
mod margin;

use std::{
	borrow::Cow,
	cell::RefCell,
	ops::Range,
	rc::{Rc, Weak},
	sync::Arc,
};

use serde_json::{Value, json};
use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_markdown::{
	Block, Document as Parsed, Inline, Options,
	edit::{
		Attrs, Editor, EditorEvent, Image, MarkType, Node as MdNode, NodeType,
		view::{NodeView, NodeViews},
	},
};
use stencil_markdown_view::{Builder, Hooks, ImageZoom, Images, OnImage, OnImageZoom};
use stencil_math::{Rect, Vec2};
use stencil_term::{Kind, Node};
use stencil_ui::{
	BeforeInput, Document, EditCommand, Event, EventKind, Key, NodeId, PointerButton,
	ScrollBehavior, ScrollBlock, Tag, TimerId,
	css::{Length, Property as P},
	gfx, ui,
};
use tern_icons::Icon;

use self::history::{History, Snap};
use crate::{
	kinds::editing::byte_to_utf16,
	props::Props,
	view::{self, Cx, FitWhen, Mounted, Output, Pass, State},
};

/// How long typing pauses before its `change` goes (ms of document time).
pub const PAUSE_MS: f64 = 300.0;
/// How long a selection holds still before the Comment bubble shows (ms).
pub const STILL_MS: f64 = 300.0;
/// The gap between margin cards (px).
const GAP: f32 = 8.0;
/// Below this width (CSS px), the active comment opens in a full-width strip
/// instead of a margin column.
const NARROW: f32 = 560.0;
/// The gap between the bubble and the line it is over (px).
const BUBBLE_GAP: f32 = 6.0;
/// The card key of the draft (comment ids come from the program).
const DRAFT: &str = "\u{0}draft";

/// A drawn `doc` node's state.
#[derive(Default)]
pub struct Doc {
	/// Everything, once built.
	live: Option<Live>,
}

/// How the editor draws the text: every node the plain way (formulas as
/// their source, code unhighlighted) but, while reading, a mermaid fence
/// as its diagram (kit's figure, with its Source toggle and Copy, as an
/// `md` node draws one) and a picture as an `md` draws it.
struct Views {
	/// Mermaid fences and pictures draw as such (not editing).
	reading: bool,
	/// The view state a figure's Copy and a picture's click queue on.
	st:      Weak<RefCell<State>>,
	/// The host's images ([`crate::Env::images`]).
	images:  Option<OnImage>,
	/// What the picture views drew, by element ([`Drawn`]).
	drawn:   Rc<RefCell<HashMap<NodeId, Drawn>>>,
}

/// A picture view: what it was drawn from, and its images still waiting
/// for the host. The view keeps the waiting ones (they carry the host's
/// claim on a loading image) until [`arrived`] has filled them in or the
/// view is destroyed, as an `md` keeps the images of its build.
struct Drawn {
	/// What it was drawn from.
	what:   Shown,
	/// The images the build left waiting.
	images: Images,
}

/// What a picture view was drawn from.
enum Shown {
	/// A Markdown image or an `<img>` tag's, as its node's attributes, and
	/// whether it is inside a link (which keeps it from zooming).
	Image(Arc<Image>, bool),
	/// An HTML block of `<img>` tags, by its source.
	Html(Box<str>),
}

impl Views {
	/// The hooks pictures draw with: the host's images and, with them, a
	/// click on a framed one queueing [`Output::Image`].
	fn picture_hooks(&self) -> Hooks {
		let on_image_zoom = self.images.is_some().then(|| -> OnImageZoom {
			let st = self.st.clone();
			Rc::new(move |_: &mut Document, image: ImageZoom<'_>| {
				if let Some(st) = st.upgrade()
					&& let Ok(mut st) = st.try_borrow_mut()
				{
					st.out
						.push(Output::Image { src: image.src.to_owned(), name: image.name.to_owned() });
					st.dirty = true;
				}
			})
		});
		Hooks { on_image: self.images.clone(), on_image_zoom, ..Hooks::default() }
	}

	/// Draws `parsed` as an `md` does, in a holder of its own (an `a` for a
	/// picture in a link, which keeps it from zooming): the element of its
	/// first block, or of the first thing in it (`inner`), detached, with
	/// the images left waiting.
	fn build(
		&self,
		ui: &mut Document,
		parsed: &Parsed<'_>,
		linked: bool,
		inner: bool,
	) -> Option<(NodeId, Images)> {
		let hooks = self.picture_hooks();
		let holder = ui.create(if linked { Tag::A } else { Tag::Div });
		let built = Builder::new(ui, &hooks, &mut Vec::new()).build(holder, parsed);
		let mut dom = ui.children(holder).first().copied();
		if inner {
			dom = dom.and_then(|block| ui.children(block).first().copied());
		}
		if let Some(dom) = dom {
			ui.detach(dom);
		}
		ui.remove(holder);
		Some((dom?, built.images))
	}

	/// Image node `node` (its attributes `img`) as `span.md-img`.
	fn image(&mut self, ui: &mut Document, node: &MdNode, img: &Arc<Image>) -> Option<NodeView> {
		let linked = node.marks().iter().any(|m| m.kind == MarkType::Link);
		let parsed = Parsed {
			blocks: vec![Block::Paragraph(vec![Inline::Image {
				alt:   Cow::Borrowed(&img.alt),
				src:   Cow::Borrowed(&img.src),
				title: img.title.as_deref().map(Cow::Borrowed),
				size:  img.size(),
				tag:   None,
			}])],
		};
		let (dom, images) = self.build(ui, &parsed, linked, true)?;
		let what = Shown::Image(Arc::clone(img), linked);
		self.drawn.borrow_mut().insert(dom, Drawn { what, images });
		Some(NodeView { dom, content_dom: None })
	}

	/// HTML block `node` as the pictures it holds, `None` unless it holds
	/// nothing but `<img>` tags.
	fn markup(&mut self, ui: &mut Document, node: &MdNode) -> Option<NodeView> {
		let text = node.text_content();
		let parsed = pictures(&text)?;
		let (dom, images) = self.build(ui, &parsed, false, false)?;
		let what = Shown::Html(text.into());
		self.drawn.borrow_mut().insert(dom, Drawn { what, images });
		Some(NodeView { dom, content_dom: None })
	}
}

/// `text` parsed, when it is nothing but `<img>` tags. Text that does not
/// open with one is turned down before the parse.
fn pictures(text: &str) -> Option<Parsed<'_>> {
	let head = text.trim_ascii_start().as_bytes().get(..4)?;
	if !head.eq_ignore_ascii_case(b"<img") {
		return None;
	}
	let parsed = stencil_markdown::parse(text, &Options::default());
	images_only(&parsed).then_some(parsed)
}

/// Whether `parsed` is one paragraph of `<img>` tags and nothing else
/// (what the editor keeps as an HTML block of pictures).
fn images_only(parsed: &Parsed<'_>) -> bool {
	let [Block::Paragraph(content)] = parsed.blocks.as_slice() else {
		return false;
	};
	content
		.iter()
		.any(|node| matches!(node, Inline::Image { tag: Some(_), .. }))
		&& content.iter().all(|node| match node {
			Inline::Image { tag: Some(_), .. } | Inline::SoftBreak | Inline::Break => true,
			Inline::Text(text) => text.trim_ascii().is_empty(),
			_ => false,
		})
}

impl NodeViews for Views {
	fn render(&mut self, ui: &mut Document, node: &MdNode) -> Option<NodeView> {
		if !self.reading {
			return None;
		}
		match (node.kind(), node.attrs()) {
			(NodeType::Image, Attrs::Image(img)) => return self.image(ui, node, img),
			(NodeType::HtmlBlock, _) => return self.markup(ui, node),
			_ => {},
		}
		if !is_mermaid(node) {
			return None;
		}
		let st = self.st.clone();
		let hooks = Hooks {
			on_copy: Some(Rc::new(move |_: &mut Document, text: &str| {
				if let Some(st) = st.upgrade()
					&& let Ok(mut st) = st.try_borrow_mut()
				{
					st.out
						.push(Output::Copy { text: text.to_owned(), node: None });
					st.dirty = true;
				}
			})),
			sources: true,
			..Hooks::default()
		};
		// Kit's builder appends to a parent: a holder of its own, dropped.
		let holder = ui.create(Tag::Div);
		let fig = Builder::new(ui, &hooks, &mut Vec::new()).mermaid(holder, 0, &node.text_content());
		ui.detach(fig);
		ui.remove(holder);
		Some(NodeView { dom: fig, content_dom: None })
	}

	fn update(&mut self, _ui: &mut Document, view: &NodeView, node: &MdNode) -> bool {
		let drawn = self.drawn.borrow();
		match (drawn.get(&view.dom).map(|d| &d.what), node.attrs()) {
			(Some(Shown::Image(img, linked)), Attrs::Image(now)) => {
				img == now && *linked == node.marks().iter().any(|m| m.kind == MarkType::Link)
			},
			(Some(Shown::Html(text)), _) => {
				node.kind() == NodeType::HtmlBlock && node.text_content() == **text
			},
			_ => false,
		}
	}

	fn claims(&mut self, node: &MdNode) -> bool {
		self.reading && is_picture(node)
	}

	fn destroy(&mut self, _ui: &mut Document, dom: NodeId) {
		self.drawn.borrow_mut().remove(&dom);
	}
}

/// Whether `node` is a mermaid fence.
fn is_mermaid(node: &MdNode) -> bool {
	node.kind() == NodeType::CodeBlock
		&& node
			.attrs()
			.language()
			.is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid"))
}

/// A comment of the `comments` prop.
#[derive(Clone, Debug, PartialEq)]
struct Comment {
	/// Its id.
	id:    String,
	/// The text it is on.
	quote: String,
	/// The UTF-16 offset of `quote` in the text, if known.
	at:    Option<usize>,
	/// Its note.
	note:  String,
}

/// A comment being written on a selection.
struct Draft {
	/// The selected text.
	quote: String,
	/// Its UTF-16 offset in the source the user saw.
	at:    usize,
	/// The note sent (`comment` event), waiting for `comments` to hold it.
	sent:  Option<String>,
}

/// What a card shows.
#[derive(Clone, Debug, PartialEq)]
enum Face {
	/// A note, with its ×.
	Note(String),
	/// A field (a draft's, or a note being edited) holding this text, with
	/// its ×.
	Field(String),
	/// A sent draft's note, faded, nothing to act on.
	Sent(String),
}

/// One drawn card.
struct Card {
	/// The comment id, or [`DRAFT`].
	key:   String,
	/// Its element.
	el:    NodeId,
	/// What it shows (`None`: nothing yet).
	face:  Option<Face>,
	/// The current source range to measure after the text wraps.
	range: Option<Range<usize>>,
	/// The top drawn (px, the margin's).
	top:   f32,
}

/// Absolutely placed boxes of one class (tints, selection rects), reused.
#[derive(Default)]
struct Boxes {
	/// The elements, each with the rect (content px) and `.active` drawn.
	els: Vec<(NodeId, Rect, bool)>,
}

impl Boxes {
	/// Draws `rects` (content px, each with `.active`) as `class` boxes in
	/// `parent`, touching only what changed.
	fn set(&mut self, ui: &mut Document, parent: NodeId, class: &str, rects: &[(Rect, bool)]) {
		while self.els.len() < rects.len() {
			let el = ui.create(Tag::Div);
			ui.add_class(el, class);
			ui.append(parent, el);
			self
				.els
				.push((el, Rect::new(f32::NAN, f32::NAN, f32::NAN, f32::NAN), false));
		}
		for (el, ..) in self.els.drain(rects.len()..) {
			ui.remove(el);
		}
		for ((el, drawn, on), (r, active)) in self.els.iter_mut().zip(rects) {
			if drawn != r {
				ui.style(*el)
					.set(P::Left, r.x)
					.set(P::Top, r.y)
					.set(P::Width, r.w)
					.set(P::Height, r.h);
				*drawn = *r;
			}
			if on != active {
				ui.toggle_class(*el, "active", *active);
				*on = *active;
			}
		}
	}
}

/// Everything a built doc holds.
struct Live {
	/// The node id (events carry it).
	id:       String,
	/// The editor drawing the text.
	editor:   Editor,
	/// Scrolls the text and cards together at wide widths.
	scroll:   NodeId,
	/// Scrolls just the text in a height-bound narrow doc.
	flow:     NodeId,
	/// `div.sf-doc-text`.
	text:     NodeId,
	/// `div.sf-doc-hls`, also the origin of content px.
	hls:      NodeId,
	/// `div.sf-doc-over`.
	over:     NodeId,
	/// `div.sf-doc-caret`.
	caret:    NodeId,
	/// The composition's `span.sf-doc-preedit`, while one shows.
	preedit:  Option<NodeId>,
	/// `div.sf-doc-margin`.
	margin:   NodeId,
	/// `div.sf-doc-bubble`.
	bubble:   NodeId,
	/// `edit`.
	edit:     bool,
	/// `comment`.
	comment:  bool,
	/// The text is being edited.
	editing:  bool,
	/// The `text` prop last seen.
	prop:     String,
	/// The text the program has: the prop, or the last `change` sent.
	sent:     String,
	/// The editor's text when its changes were last taken (history's
	/// "before").
	before:   String,
	/// Undo and redo.
	history:  History,
	/// `comments`.
	comments: Vec<Comment>,
	/// The comment being written.
	draft:    Option<Draft>,
	/// The active comment's id ([`DRAFT`] for the draft).
	active:   Option<String>,
	/// The comment whose note is open in a field.
	noting:   Option<String>,
	/// The drawn cards.
	cards:    Vec<Card>,
	/// A placement pass is waiting for the editor and cards to lay out.
	placing:  bool,
	/// The tints.
	tints:    Boxes,
	/// Each tint's comment key and rect (content px), for clicks.
	hits:     Vec<(String, Rect)>,
	/// The selection rects.
	sels:     Boxes,
	/// The source range the bubble offers to comment on.
	offer:    Option<Range<usize>>,
	/// The last `jump.n` acted on.
	jump:     Option<f64>,
	/// The heading to bring to the top at the next fit.
	jump_due: Option<usize>,
	/// The pending `change`'s timer.
	pause:    Option<TimerId>,
	/// The bubble's timer.
	still:    Option<TimerId>,
	/// A drag is selecting in the editor.
	drag:     bool,
	/// Where focus was before editing (or a card's field) took it.
	restore:  Option<NodeId>,
	/// The text area's min-height drawn (px: the cards' extent).
	reach:    f32,
	/// The view state (a figure's Copy and a picture's click queue on it).
	st:       Weak<RefCell<State>>,
	/// The host's images, as the last render saw them.
	images:   Option<OnImage>,
	/// What the picture views drew ([`Views::drawn`]).
	drawn:    Rc<RefCell<HashMap<NodeId, Drawn>>>,
}

impl Live {
	/// The node views for the text as it shows now: diagrams and pictures
	/// unless editing.
	fn views(&self) -> Views {
		Views {
			reading: !self.editing,
			st:      self.st.clone(),
			images:  self.images.clone(),
			drawn:   Rc::clone(&self.drawn),
		}
	}
}

/// Draws the mermaid fences and the pictures again for what the doc does
/// now: diagrams and pictures while reading, their source while editing.
fn redraw_figures(ui: &mut Document, live: &mut Live) {
	redraw_where(ui, live, |node| is_mermaid(node) || is_picture(node));
}

/// Whether `node` is one a picture view draws while reading: an image, or
/// an HTML block of nothing but `<img>` tags.
fn is_picture(node: &MdNode) -> bool {
	match node.kind() {
		NodeType::Image => true,
		NodeType::HtmlBlock => pictures(&node.text_content()).is_some(),
		_ => false,
	}
}

/// Draws every node `pick` takes again.
fn redraw_where(ui: &mut Document, live: &mut Live, pick: impl Fn(&MdNode) -> bool) {
	let mut at = Vec::new();
	live.editor.state().doc.descendants(&mut |node, pos, _, _| {
		if pick(node) {
			at.push(pos);
		}
		true
	});
	let mut views = live.views();
	for pos in at {
		live.editor.view_mut().redraw(ui, pos, &mut views);
	}
}

/// Builds or patches a `doc` node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	if pass.first {
		build(cx, node, m);
	}
	m.fit = Some(FitWhen { resize: true, ..FitWhen::default() });
	let el = m.el;
	let p = Props(node.props());
	let Some(live) = m.state::<Doc>().live.as_mut() else {
		return;
	};
	let ui = &mut *cx.ui;
	let mut out = Vec::new();
	live.images = cx.env.images.clone();
	live.edit = p.flag("edit");
	live.comment = p.flag("comment");
	if !live.edit {
		out.extend(leave(ui, live, el, true));
	}
	if !live.comment {
		hide_bubble(ui, live);
	}
	let label = p
		.str("label")
		.map_or_else(|| tr!("doc.document").into_owned(), str::to_owned);
	ui.set_attr(live.text, "aria-label", label);
	read_prop(ui, live, node.text());
	live.comments = comments(p.arr("comments"));
	settle_comments(live);
	if let Some(jump) = p.obj("jump")
		&& let Some(n) = jump.num("n")
		&& live.jump != Some(n)
	{
		// A doc mounted anew (a program that moves it, as omp's plan review
		// does when its Contents give way to comments) was handed the jump it
		// last made, already shown: only a new `n` while mounted scrolls.
		if !pass.first {
			live.jump_due = jump.count("heading");
		}
		live.jump = Some(n);
	}
	draw_cards(ui, live, el);
	for ev in out {
		cx.event(ev);
	}
}

/// Fills in place the pictures of the docs whose images still wait for the
/// host ([`crate::Env::images_version`] moved); whether any did.
pub(crate) fn arrived(cx: &mut Cx<'_>) -> bool {
	let mut any = false;
	for m in cx.st.nodes.values_mut() {
		let Some(live) = m
			.state
			.as_mut()
			.and_then(|s| s.downcast_mut::<Doc>())
			.and_then(|d| d.live.as_mut())
		else {
			continue;
		};
		let hooks = live.views().picture_hooks();
		for drawn in live.drawn.borrow_mut().values_mut() {
			if !drawn.images.is_empty() {
				drawn.images.refresh(cx.ui, &hooks);
				any = true;
			}
		}
	}
	any
}

/// Lays out the tints, the margin, the caret and the bubble, and runs a
/// pending `jump` (layout is up to date).
pub fn fit(cx: &mut Cx<'_>, _node: &Node, m: &mut Mounted) {
	let el = m.el;
	let Some(live) = m.state::<Doc>().live.as_mut() else {
		return;
	};
	relayout(cx.ui, live, el);
}

/// The node is going: its pending `change` (and the end of editing) goes
/// to the program, its timers stop.
pub fn unmount(ui: &mut Document, st: &mut State, m: &mut Mounted) {
	let el = m.el;
	let Some(live) = m.state::<Doc>().live.as_mut() else {
		return;
	};
	let mut out = stop_editing(ui, live, el, false);
	out.extend(flush(ui, live));
	if let Some(timer) = live.still.take() {
		ui.cancel_timer_for(live.bubble, timer);
	}
	for ev in out {
		st.event(ev);
	}
}

/// Whether a `doc` of `st` is being edited with focus inside it: its keys
/// are its own, never the program's.
pub fn editing(st: &State, ui: &Document) -> bool {
	let Some(focus) = ui.focused() else {
		return false;
	};
	st.nodes.of_kind(Kind::Doc).any(|m| {
		m.get::<Doc>()
			.and_then(|d| d.live.as_ref())
			.is_some_and(|live| live.editing && within(ui, focus, m.el))
	})
}

/// Ends editing in every `doc` of `st` (Escape), focus going back where it
/// was; whether one was editing.
pub fn leave_all(st: &mut State, ui: &mut Document) -> bool {
	let mut out = Vec::new();
	for m in st.nodes.values_mut() {
		let el = m.el;
		if let Some(live) = m
			.state
			.as_mut()
			.and_then(|s| s.downcast_mut::<Doc>())
			.and_then(|d| d.live.as_mut())
			&& live.editing
		{
			out.extend(leave(ui, live, el, true));
		}
	}
	let left = !out.is_empty();
	emit(st, ui, out);
	left
}

// ---------------------------------------------------------------------------
// Building

/// Creates the DOM, the editor and the handlers.
fn build(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let st = Rc::downgrade(cx.rc);
	let ui = &mut *cx.ui;
	let el = m.el;
	let div = |ui: &mut Document, parent: NodeId, class: &str| {
		let d = ui.create(Tag::Div);
		ui.add_class(d, class);
		ui.append(parent, d);
		d
	};
	// It scrolls its own bound (a `max.h` cuts nothing, surface.css).
	ui.add_class(el, "scroll");
	let scroll = div(ui, el, "sf-doc-scroll");
	let flow = div(ui, scroll, "sf-doc-flow");
	let text = div(ui, flow, "sf-doc-text");
	ui.add_class(text, "sf-md");
	ui.set_attr(text, "role", "document");
	let hls = div(ui, flow, "sf-doc-hls");
	ui.set_attr(hls, "aria-hidden", "true");
	let over = div(ui, flow, "sf-doc-over");
	ui.set_attr(over, "aria-hidden", "true");
	let caret = div(ui, over, "sf-doc-caret");
	let margin = div(ui, scroll, "sf-doc-margin");
	ui.set_attr(margin, "role", "complementary");
	ui.set_attr(margin, "aria-label", tr!("doc.comments"));
	let bubble = div(ui, el, "sf-doc-bubble");
	let button = ui.create(Tag::Button);
	ui.add_class(button, "sf-doc-bubble-comment");
	ui.set_attr(button, "type", "button");
	ui.set_text(button, &tr!("doc.comment"));
	ui.append(bubble, button);
	let copy = ui.create(Tag::Button);
	ui.add_class(copy, "sf-doc-bubble-copy");
	ui.set_attr(copy, "type", "button");
	ui.set_text(copy, &tr!("doc.copy"));
	ui.append(bubble, copy);
	let src = node.text();
	let images = cx.env.images.clone();
	let drawn = Rc::default();
	let mut views = Views {
		reading: true,
		st:      st.clone(),
		images:  images.clone(),
		drawn:   Rc::clone(&drawn),
	};
	let mut editor = Editor::mount(ui, text, src, &mut views);
	// Read-only until a double click: a plain element the document
	// selection runs through, never the keyboard's.
	editor.set_editable(ui, false);
	ui.set_edit_context(editor.root(), None);
	let root = editor.root();
	m.state::<Doc>().live = Some(Live {
		id: node.id().to_owned(),
		editor,
		scroll,
		flow,
		text,
		hls,
		over,
		caret,
		preedit: None,
		margin,
		bubble,
		edit: false,
		comment: false,
		editing: false,
		prop: src.to_owned(),
		sent: src.to_owned(),
		before: src.to_owned(),
		history: History::default(),
		comments: Vec::new(),
		draft: None,
		active: None,
		noting: None,
		cards: Vec::new(),
		placing: false,
		tints: Boxes::default(),
		hits: Vec::new(),
		sels: Boxes::default(),
		offer: None,
		jump: None,
		jump_due: None,
		pause: None,
		still: None,
		drag: false,
		restore: None,
		reach: 0.0,
		st,
		images,
		drawn,
	});
	// A double click's second click opens no picture (the first did).
	ui.on_capture(el, EventKind::Click, |ui, ev| {
		if ev.clicks >= 2 && ui.closest(ev.target, ".md-img-zoom").is_some() {
			ev.stop();
		}
	});
	let id = node.id().to_owned();
	let rc = Rc::clone(cx.rc);
	macro_rules! on {
		($el:expr, $kind:expr, $f:path) => {{
			let (id, rc) = (id.clone(), Rc::clone(&rc));
			cx.on($el, $kind, move |st, ui, ev| $f(st, ui, ev, &id, &rc));
		}};
	}
	on!(el, EventKind::PointerDown, press);
	on!(el, EventKind::PointerMove, pointer_move);
	on!(el, EventKind::PointerUp, release);
	on!(el, EventKind::DblClick, dblclick);
	on!(el, EventKind::Click, click);
	on!(el, EventKind::KeyDown, keydown);
	on!(root, EventKind::BeforeInput, before_input);
	on!(root, EventKind::Blur, blur);
	on!(scroll, EventKind::Scroll, scrolled);
	// A narrow doc scrolls its text alone, and Scroll does not bubble.
	on!(flow, EventKind::Scroll, scrolled);
}

/// The comments of a `comments` prop.
fn comments(values: &[Value]) -> Vec<Comment> {
	values
		.iter()
		.filter_map(|v| {
			let p = Props(v.as_object()?);
			Some(Comment {
				id:    p.str("id")?.to_owned(),
				quote: p.str("quote").unwrap_or_default().to_owned(),
				at:    p.count("at"),
				note:  p.str("note").unwrap_or_default().to_owned(),
			})
		})
		.collect()
}

/// After `comments` changed: a sent draft the program now holds becomes
/// that comment (active), and an active or open comment that is gone lets
/// go.
fn settle_comments(live: &mut Live) {
	if let Some(d) = &live.draft
		&& d.sent.is_some()
		&& let Some(c) = live
			.comments
			.iter()
			.find(|c| c.quote == d.quote && c.at == Some(d.at))
	{
		if live.active.as_deref() == Some(DRAFT) {
			live.active = Some(c.id.clone());
		}
		live.draft = None;
	}
	let has = |id: &Option<String>| {
		id.as_deref()
			.is_some_and(|id| id == DRAFT || live.comments.iter().any(|c| c.id == id))
	};
	if !has(&live.active) {
		live.active = None;
	}
	if !has(&live.noting) {
		live.noting = None;
	}
}

/// Takes a new `text` prop: unless it is what the doc shows or what it last
/// sent (the echo of an older change), it replaces the text where it
/// differs.
fn read_prop(ui: &mut Document, live: &mut Live, text: &str) {
	if text == live.prop {
		return;
	}
	text.clone_into(&mut live.prop);
	if text == live.editor.text() {
		text.clone_into(&mut live.sent);
		return;
	}
	if text == live.sent {
		return;
	}
	text.clone_into(&mut live.sent);
	replace(ui, live, text, None);
	live.history.clear();
}

/// Replaces the editor's text with `text` where they differ, the selection
/// mapped through (or `sel`, source offsets in `text`).
fn replace(ui: &mut Document, live: &mut Live, text: &str, sel: Option<(usize, usize)>) {
	let (range, len) = splice(live.editor.text(), text);
	let mut views = live.views();
	live
		.editor
		.read_text(ui, &[(range, len)], text, sel, &mut views);
	// An outside change reports no text change; the selection is redrawn.
	live.editor.take_events();
	text.clone_into(&mut live.before);
}

/// The one edit turning `old` into `new`: the bytes between their common
/// prefix and suffix, and the length replacing them.
fn splice(old: &str, new: &str) -> (Range<usize>, usize) {
	let (a, b) = (old.as_bytes(), new.as_bytes());
	let mut pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
	while !old.is_char_boundary(pre) || !new.is_char_boundary(pre) {
		pre -= 1;
	}
	let room = a.len().min(b.len()) - pre;
	let mut suf = a
		.iter()
		.rev()
		.zip(b.iter().rev())
		.take(room)
		.take_while(|(x, y)| x == y)
		.count();
	while !old.is_char_boundary(a.len() - suf) || !new.is_char_boundary(b.len() - suf) {
		suf -= 1;
	}
	(pre..a.len() - suf, b.len() - suf - pre)
}

// ---------------------------------------------------------------------------
// Editing

/// Runs `f` on doc `id`'s state and its element, then queues the events it
/// returns.
fn with(
	st: &mut State,
	ui: &mut Document,
	id: &str,
	f: impl FnOnce(&mut Document, &mut Live, NodeId) -> Vec<Value>,
) {
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el = m.el;
	let Some(live) = m
		.state
		.as_mut()
		.and_then(|s| s.downcast_mut::<Doc>())
		.and_then(|d| d.live.as_mut())
	else {
		return;
	};
	let out = f(ui, live, el);
	emit(st, ui, out);
}

/// Copies the source of the range the bubble offers (the bubble's Copy: a
/// phone has no copy shortcut) and hides the bubble.
fn copy_offer(st: &mut State, ui: &mut Document, id: &str) {
	let Some(live) = st
		.nodes
		.get_mut(id)
		.and_then(|m| m.state.as_mut())
		.and_then(|s| s.downcast_mut::<Doc>())
		.and_then(|d| d.live.as_mut())
	else {
		return;
	};
	let text = live
		.offer
		.clone()
		.and_then(|r| live.editor.text().get(r))
		.map(str::to_owned);
	hide_bubble(ui, live);
	if let Some(text) = text.filter(|t| !t.is_empty()) {
		st.out
			.push(Output::Copy { text, node: Some(id.to_owned()) });
	}
}

/// Queues events `out` for the program.
fn emit(st: &mut State, ui: &mut Document, out: Vec<Value>) {
	if out.is_empty() {
		return;
	}
	for ev in out {
		st.event(ev);
	}
	st.dirty = true;
	let now = ui.now;
	ui.wake_at(now);
}

/// Runs `f` on doc `id` `ms` from now (document time).
fn after(
	ui: &mut Document,
	owner: NodeId,
	rc: &Rc<RefCell<State>>,
	id: &str,
	ms: f64,
	f: fn(&mut Document, &mut Live, NodeId) -> Vec<Value>,
) -> TimerId {
	let id = id.to_owned();
	view::after(ui, owner, rc, ms, move |st, ui| with(st, ui, &id, f))
}

/// Read the current editor state when the owning element has a measured box.
fn after_layout(
	ui: &mut Document,
	owner: NodeId,
	live: &Live,
	f: impl FnOnce(&mut Document, &mut Live, NodeId) + 'static,
) {
	let Some(rc) = live.st.upgrade() else { return };
	let id = live.id.clone();
	ui.after_layout(
		owner,
		view::isolated_task(&rc, move |st, ui| {
			with(st, ui, &id, |ui, live, el| {
				f(ui, live, el);
				Vec::new()
			});
		}),
	);
}

/// Whether `node` is `root` or inside it.
fn within(ui: &Document, node: NodeId, root: NodeId) -> bool {
	node == root || ui.ancestors(node).any(|a| a == root)
}

/// The `change` of the edits not sent yet, if any.
fn flush(ui: &mut Document, live: &mut Live) -> Option<Value> {
	if let Some(timer) = live.pause.take() {
		ui.cancel_timer_for(live.editor.root(), timer);
	}
	let text = live.editor.text();
	if text == live.sent {
		return None;
	}
	live.sent = text.to_owned();
	Some(json!({ "ev": "change", "id": live.id, "text": text }))
}

/// Starts editing at viewport point (`x`, `y`), the mermaid fences drawn
/// as their source first.
fn enter(ui: &mut Document, live: &mut Live, el: NodeId, x: f32, y: f32) -> Vec<Value> {
	if live.editing || !live.edit {
		return Vec::new();
	}
	let root = live.editor.root();
	live.restore = ui.focused().filter(|&f| !within(ui, f, el));
	ui.clear_selection();
	hide_bubble(ui, live);
	live.editing = true;
	live.editor.set_editable(ui, true);
	ui.toggle_class(el, "editing", true);
	redraw_figures(ui, live);
	let at = clamp(ui, root, x, y);
	let mut views = live.views();
	live.editor.pointer_down(
		ui,
		at.x,
		at.y,
		PointerButton::Primary,
		1,
		stencil_ui::Modifiers::default(),
		&mut views,
	);
	live.editor.pointer_up();
	drain(ui, live);
	ui.focus(root);
	vec![json!({ "ev": "editing", "id": live.id, "on": true })]
}

/// Ends editing ([`stop_editing`]) and draws the mermaid fences as
/// diagrams again.
fn leave(ui: &mut Document, live: &mut Live, el: NodeId, restore: bool) -> Vec<Value> {
	let out = stop_editing(ui, live, el, restore);
	if !out.is_empty() {
		redraw_figures(ui, live);
	}
	out
}

/// Ends editing: the edits go, the root is a plain element again, and
/// (`restore`) focus goes back where it was before editing.
fn stop_editing(ui: &mut Document, live: &mut Live, el: NodeId, restore: bool) -> Vec<Value> {
	if !live.editing {
		return Vec::new();
	}
	let mut out: Vec<Value> = flush(ui, live).into_iter().collect();
	let root = live.editor.root();
	let focused = ui.focused().is_some_and(|f| within(ui, f, el));
	live.editing = false;
	if live.drag {
		live.drag = false;
		live.editor.pointer_up();
		ui.release_pointer_capture();
	}
	live.editor.set_editable(ui, false);
	ui.set_edit_context(root, None);
	ui.toggle_class(el, "editing", false);
	hide_bubble(ui, live);
	if let Some(p) = live.preedit.take()
		&& ui.contains(p)
	{
		ui.remove(p);
	}
	live.sels.set(ui, live.over, "sf-doc-sel", &[]);
	ui.toggle_class(live.caret, "on", false);
	let back = live.restore.take();
	if restore && focused {
		match back.filter(|&b| ui.contains(b) && ui.is_attached(b)) {
			Some(b) => ui.focus(b),
			None => ui.blur(),
		}
	}
	out.push(json!({ "ev": "editing", "id": live.id, "on": false }));
	out
}

/// Point (`x`, `y`) moved inside the editor's column, as a press beside
/// the text lands on the line there.
fn clamp(ui: &Document, root: NodeId, x: f32, y: f32) -> Vec2 {
	let r = ui.rect_now(root).raw();
	let lo = r.origin() + Vec2::ONE;
	let hi = (r.max() - Vec2::ONE).max(lo);
	Vec2::new(x, y).clamp(lo, hi)
}

/// What [`drain`] found.
#[derive(Clone, Copy, Default)]
struct Drained {
	/// The text changed.
	changed: bool,
	/// The selection moved.
	moved:   bool,
}

/// Takes the editor's events: a text change becomes a history step.
fn drain(ui: &Document, live: &mut Live) -> Drained {
	let mut d = Drained::default();
	let mut first = None;
	for ev in live.editor.take_events() {
		match ev {
			EditorEvent::Changed(out) => {
				first.get_or_insert((out.before, out.kind, out.break_group));
				d.changed = true;
			},
			EditorEvent::SelectionChanged => d.moved = true,
			_ => {},
		}
	}
	if let Some((sel, kind, brk)) = first {
		let before = std::mem::replace(&mut live.before, live.editor.text().to_owned());
		live
			.history
			.record(Snap { text: before, sel }, kind, brk, ui.now);
	} else if d.moved {
		live.history.break_run();
	}
	d
}

/// After an edit or a selection move: the `change` waits for typing to
/// pause, the bubble for the selection to hold still.
fn follow(ui: &mut Document, rc: &Rc<RefCell<State>>, live: &mut Live, d: Drained) {
	if d.changed {
		let root = live.editor.root();
		if let Some(timer) = live.pause.take() {
			ui.cancel_timer_for(root, timer);
		}
		live.pause = Some(after(ui, root, rc, &live.id, PAUSE_MS, |ui, live, _| {
			live.pause = None;
			flush(ui, live).into_iter().collect()
		}));
	}
	if d.changed || d.moved {
		hide_bubble(ui, live);
		hold(ui, rc, live);
	}
}

/// (Re)starts the bubble's wait for the selection to hold still.
fn hold(ui: &mut Document, rc: &Rc<RefCell<State>>, live: &mut Live) {
	if let Some(timer) = live.still.take() {
		ui.cancel_timer_for(live.bubble, timer);
	}
	if !live.comment {
		return;
	}
	live.still = Some(after(ui, live.bubble, rc, &live.id, STILL_MS, |ui, live, el| {
		live.still = None;
		if !live.drag {
			live.offer = selected(ui, live);
			place_bubble(ui, live, el);
		}
		Vec::new()
	}));
}

/// Undo (`redo`: redo): the text goes back to the step's, with its
/// selection.
fn history(ui: &mut Document, live: &mut Live, redo: bool) -> bool {
	let current =
		Snap { text: live.editor.text().to_owned(), sel: live.editor.selection_offsets() };
	let Some(snap) = live.history.step(redo, current) else {
		return false;
	};
	replace(ui, live, &snap.text, Some(snap.sel));
	true
}

/// The source range of the selection, trimmed of whitespace; `None` when
/// nothing (or only whitespace) is selected in the text.
fn selected(ui: &Document, live: &Live) -> Option<Range<usize>> {
	let ed = &live.editor;
	let (a, b) = if live.editing {
		let sel = ed.state().selection;
		(sel.from(), sel.to())
	} else {
		let sel = ui.input().selection()?;
		let view = ed.view();
		let a = view.pos_from_text(ui, sel.anchor)?;
		let b = view.pos_from_text(ui, sel.focus)?;
		(a.min(b), a.max(b))
	};
	if a >= b {
		return None;
	}
	let text = ed.text();
	let (mut from, mut to) = (ed.offset_of(a), ed.offset_of(b).min(text.len()));
	while from < to && text[from..].starts_with(char::is_whitespace) {
		from += text[from..].chars().next().map_or(1, char::len_utf8);
	}
	while to > from && text[..to].ends_with(char::is_whitespace) {
		to -= text[..to].chars().next_back().map_or(1, char::len_utf8);
	}
	(from < to).then_some(from..to)
}

// ---------------------------------------------------------------------------
// Handlers

/// Classifies a press's target.
enum Hit {
	/// The bubble.
	Bubble,
	/// A card's field.
	Field,
	/// A card (or the margin).
	Margin,
	/// The text.
	Text,
}

/// What `target` is in doc `live`.
fn hit(ui: &Document, live: &Live, target: NodeId) -> Hit {
	if within(ui, target, live.bubble) {
		Hit::Bubble
	} else if within(ui, target, live.margin) {
		if ui.closest(target, "textarea").is_some() {
			Hit::Field
		} else {
			Hit::Margin
		}
	} else {
		Hit::Text
	}
}

/// A press: while editing, the editor's (caret, words, drags) and kept
/// from the pane, which would take the keyboard back; a card's field takes
/// focus; the bubble and the cards keep focus where it is.
fn press(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str, rc: &Rc<RefCell<State>>) {
	let phone = st.host.phone;
	with(st, ui, id, |ui, live, el| {
		match hit(ui, live, ev.target) {
			Hit::Bubble => {
				ev.keep_focus();
				ev.stop();
				return Vec::new();
			},
			Hit::Field => {
				ev.stop();
				return Vec::new();
			},
			Hit::Margin => {
				if live.editing {
					ev.keep_focus();
					ev.stop();
				}
				return Vec::new();
			},
			Hit::Text => {},
		}
		hide_bubble(ui, live);
		if !live.editing {
			// The second press of a double click starts editing on its
			// release ([`dblclick`]): it selects no word (nothing for a
			// copy on select to take) and focus stays where it is.
			if live.edit && ev.clicks == 2 && ev.button == PointerButton::Primary {
				ev.prevent();
				return Vec::new();
			}
			// A phone's long press selects the word under it and offers
			// the bubble; the pane's own long-press sheet stays shut.
			if phone && ev.button == PointerButton::Secondary {
				ev.stop();
				ev.prevent();
			}
			return Vec::new();
		}
		ev.prevent();
		ev.stop();
		if !matches!(ev.button, PointerButton::Primary | PointerButton::Secondary) {
			return Vec::new();
		}
		let at = clamp(ui, live.editor.root(), ev.x, ev.y);
		live.editor.pointer_down(
			ui,
			at.x,
			at.y,
			ev.button,
			ev.clicks.max(1),
			ev.mods,
			&mut live.views(),
		);
		let d = drain(ui, live);
		if live.editor.dragging() {
			live.drag = true;
			ui.set_pointer_capture(el);
		}
		follow(ui, rc, live, d);
		relayout(ui, live, el);
		Vec::new()
	});
}

/// A drag extends the editor's selection.
fn pointer_move(
	st: &mut State,
	ui: &mut Document,
	ev: &mut Event,
	id: &str,
	rc: &Rc<RefCell<State>>,
) {
	with(st, ui, id, |ui, live, el| {
		if !live.drag {
			return Vec::new();
		}
		ev.stop();
		live.editor.pointer_move(ui, ev.x, ev.y, &mut live.views());
		let d = drain(ui, live);
		follow(ui, rc, live, d);
		relayout(ui, live, el);
		Vec::new()
	});
}

/// The release: a drag ends; a selection held still from here offers the
/// bubble.
fn release(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str, rc: &Rc<RefCell<State>>) {
	with(st, ui, id, |ui, live, _| {
		if live.drag {
			live.drag = false;
			live.editor.pointer_up();
			ui.release_pointer_capture();
			ev.stop();
		}
		if matches!(hit(ui, live, ev.target), Hit::Text) {
			hold(ui, rc, live);
		}
		Vec::new()
	});
}

/// A double click on the text starts editing there.
fn dblclick(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str, _rc: &Rc<RefCell<State>>) {
	with(st, ui, id, |ui, live, el| {
		if live.editing || !live.edit || !matches!(hit(ui, live, ev.target), Hit::Text) {
			return Vec::new();
		}
		// The first click of this double click opened the picture: editing
		// would start under the viewer.
		if ui.closest(ev.target, ".md-img-zoom.framed").is_some() {
			return Vec::new();
		}
		ev.prevent();
		ev.stop();
		let out = enter(ui, live, el, ev.x, ev.y);
		relayout(ui, live, el);
		out
	});
}

/// Clicks on the bubble, the cards and the tints.
fn click(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str, _rc: &Rc<RefCell<State>>) {
	if ui.closest(ev.target, ".sf-doc-bubble-copy").is_some() {
		ev.stop();
		copy_offer(st, ui, id);
		return;
	}
	with(st, ui, id, |ui, live, el| {
		let target = ev.target;
		let mut out = Vec::new();
		match hit(ui, live, target) {
			Hit::Bubble => {
				if ui.closest(target, ".sf-doc-bubble-comment").is_some() {
					out.extend(start_draft(ui, live, el));
				}
			},
			Hit::Field => return out,
			Hit::Margin => {
				let Some(card) = ui.closest(target, ".sf-doc-card") else {
					return out;
				};
				let Some(key) = live
					.cards
					.iter()
					.find(|c| c.el == card)
					.map(|c| c.key.clone())
				else {
					return out;
				};
				if ui.closest(target, ".sf-doc-del").is_some() {
					if key == DRAFT {
						close_field(ui, live, el, false);
					} else {
						out.push(json!({ "ev": "uncomment", "id": live.id, "comment": key }));
					}
				} else if key != DRAFT && ui.closest(target, ".sf-doc-note").is_some() {
					live.active = Some(key.clone());
					open_note(ui, live, el, &key);
				} else {
					live.active = Some(key);
				}
			},
			Hit::Text => {
				// A framed picture opens large; the comment behind it stays as
				// it is.
				if ui.closest(target, ".md-img-zoom.framed").is_some() {
					return out;
				}
				let at = to_content(ui, live, ev.x, ev.y);
				let (x, y) = (at.x, at.y);
				let tint = live
					.hits
					.iter()
					.find(|(_, r)| x >= r.x && x <= r.right() && y >= r.y && y <= r.bottom())
					.map(|(key, _)| key.clone());
				if tint.is_none() && live.active.is_none() {
					return out;
				}
				live.active = tint;
				relayout(ui, live, el);
				return out;
			},
		}
		ev.stop();
		relayout(ui, live, el);
		out
	});
}

/// Keys: a card field's Enter saves and Esc cancels; while editing, Esc
/// ends it and the rest are the editor's.
fn keydown(st: &mut State, ui: &mut Document, ev: &mut Event, id: &str, rc: &Rc<RefCell<State>>) {
	let Some(press) = ev.key_press() else {
		return;
	};
	with(st, ui, id, |ui, live, el| {
		let plain = !press.mods.primary && !press.mods.secondary && !press.mods.alt;
		if let Some(field) = ui.closest(ev.target, "textarea")
			&& within(ui, field, live.margin)
		{
			let out = match press.key {
				Key::Enter if plain && !press.mods.shift => {
					let note = ui.node(field).input().value().trim().to_owned();
					save_field(ui, live, el, note)
				},
				Key::Escape if plain && !press.mods.shift => {
					close_field(ui, live, el, false);
					Vec::new()
				},
				_ => return Vec::new(),
			};
			ev.prevent();
			ev.stop();
			relayout(ui, live, el);
			return out;
		}
		if !live.editing || ev.target != live.editor.root() {
			return Vec::new();
		}
		if press.key == Key::Escape && plain && !press.mods.shift {
			ev.prevent();
			ev.stop();
			let out = leave(ui, live, el, true);
			relayout(ui, live, el);
			return out;
		}
		if live.editor.key_down(ui, &press, &mut live.views()) {
			ev.prevent();
			ev.stop();
		}
		let d = drain(ui, live);
		follow(ui, rc, live, d);
		relayout(ui, live, el);
		Vec::new()
	});
}

/// Text input while editing: typing, composition, commands, paste; undo and
/// redo are the doc's history.
fn before_input(
	st: &mut State,
	ui: &mut Document,
	ev: &mut Event,
	id: &str,
	rc: &Rc<RefCell<State>>,
) {
	let Some(input) = ev.before_input.take() else {
		return;
	};
	with(st, ui, id, |ui, live, el| {
		if !live.editing {
			ev.before_input = Some(input);
			return Vec::new();
		}
		let handled = match &input {
			BeforeInput::Command(cmd @ (EditCommand::Undo | EditCommand::Redo)) => {
				let changed = history(ui, live, *cmd == EditCommand::Redo);
				let d = Drained { changed, moved: true };
				follow(ui, rc, live, d);
				true
			},
			BeforeInput::Paste(text) if text.is_empty() => true,
			BeforeInput::Select { .. } => false,
			_ => {
				let handled = live.editor.before_input(ui, &input, &mut live.views());
				let d = drain(ui, live);
				follow(ui, rc, live, d);
				handled
			},
		};
		if handled {
			ev.prevent();
		} else {
			ev.before_input = Some(input);
		}
		relayout(ui, live, el);
		Vec::new()
	});
}

/// The editor lost focus: unless it went to a part of the doc (a card's
/// field), editing ends once focus has settled.
fn blur(st: &mut State, ui: &mut Document, _ev: &mut Event, id: &str, rc: &Rc<RefCell<State>>) {
	with(st, ui, id, |ui, live, _| {
		if live.editing {
			let _ = after(ui, live.editor.root(), rc, id, 0.0, |ui, live, el| {
				let inside = ui.focused().is_some_and(|f| within(ui, f, el));
				if live.editing && !inside {
					let out = leave(ui, live, el, false);
					relayout(ui, live, el);
					return out;
				}
				Vec::new()
			});
		}
		Vec::new()
	});
}

/// The doc scrolled: the bubble follows its line.
fn scrolled(
	st: &mut State,
	ui: &mut Document,
	_ev: &mut Event,
	id: &str,
	_rc: &Rc<RefCell<State>>,
) {
	with(st, ui, id, |ui, live, el| {
		place_bubble(ui, live, el);
		Vec::new()
	});
}

// ---------------------------------------------------------------------------
// Comments

/// The bubble's Comment: a draft on the offered range, its field focused.
fn start_draft(ui: &mut Document, live: &mut Live, el: NodeId) -> Vec<Value> {
	let Some(range) = live.offer.take() else {
		return Vec::new();
	};
	// The offset is the program's once the edits before it are.
	let out: Vec<Value> = flush(ui, live).into_iter().collect();
	let text = live.editor.text();
	let Some(quote) = text.get(range.clone()).map(str::to_owned) else {
		return out;
	};
	let at = byte_to_utf16(text, range.start);
	hide_bubble(ui, live);
	live.noting = None;
	live.draft = Some(Draft { quote, at, sent: None });
	live.active = Some(DRAFT.to_owned());
	draw_cards(ui, live, el);
	focus_field(ui, live, el, DRAFT);
	out
}

/// Opens comment `key`'s note in a field.
fn open_note(ui: &mut Document, live: &mut Live, el: NodeId, key: &str) {
	if live.draft.as_ref().is_some_and(|d| d.sent.is_none()) {
		live.draft = None;
	}
	live.noting = Some(key.to_owned());
	draw_cards(ui, live, el);
	focus_field(ui, live, el, key);
}

/// Focuses card `key`'s field, remembering where focus was.
fn focus_field(ui: &mut Document, live: &mut Live, el: NodeId, key: &str) {
	let Some(card) = live.cards.iter().find(|c| c.key == key) else {
		return;
	};
	let Some(&field) = ui
		.children(card.el)
		.iter()
		.find(|&&c| ui.node(c).tag() == Some(Tag::Textarea))
	else {
		return;
	};
	if !live.editing && live.restore.is_none() {
		live.restore = ui.focused().filter(|&f| !within(ui, f, el));
	}
	ui.focus(field);
}

/// Enter in a card's field: a draft's note goes as a new comment, an edited
/// note as that comment's; an empty one cancels.
fn save_field(ui: &mut Document, live: &mut Live, el: NodeId, note: String) -> Vec<Value> {
	let mut out = Vec::new();
	if note.is_empty() {
		close_field(ui, live, el, false);
		return out;
	}
	if let Some(key) = live.noting.take() {
		out.push(json!({ "ev": "comment", "id": live.id, "comment": key, "note": note }));
		if let Some(c) = live.comments.iter_mut().find(|c| c.id == key) {
			c.note.clone_from(&note);
		}
	} else if let Some(d) = live.draft.as_mut().filter(|d| d.sent.is_none()) {
		out.push(json!({
			"ev": "comment",
			"id": live.id,
			"quote": d.quote,
			"at": d.at,
			"note": note,
		}));
		d.sent = Some(note);
	}
	close_field(ui, live, el, true);
	out
}

/// Closes the open field (Esc, ×, or after a save: `saved`): an unsent
/// draft goes, a note shows again; focus goes back to the editor while
/// editing, else where it was.
fn close_field(ui: &mut Document, live: &mut Live, el: NodeId, saved: bool) {
	if !saved && live.draft.as_ref().is_some_and(|d| d.sent.is_none()) {
		live.draft = None;
		if live.active.as_deref() == Some(DRAFT) {
			live.active = None;
		}
	}
	live.noting = None;
	draw_cards(ui, live, el);
	if live.editing {
		ui.focus(live.editor.root());
	} else if let Some(back) = live.restore.take() {
		if ui.contains(back) && ui.is_attached(back) {
			ui.focus(back);
		}
	} else if ui.focused().is_some_and(|f| within(ui, f, el)) {
		ui.blur();
	}
}

/// The cards to show, in margin order: orphans first, then by where their
/// quotes start; each with its key, quote range and face.
fn wanted(live: &Live) -> Vec<(String, Option<Range<usize>>, Face)> {
	let text = live.editor.text();
	let mut cards: Vec<_> = live
		.comments
		.iter()
		.map(|c| {
			let face = if live.noting.as_deref() == Some(c.id.as_str()) {
				Face::Field(c.note.clone())
			} else {
				Face::Note(c.note.clone())
			};
			(c.id.clone(), margin::anchor(text, &c.quote, c.at), face)
		})
		.collect();
	if let Some(d) = &live.draft {
		let face = match &d.sent {
			Some(note) => Face::Sent(note.clone()),
			None => Face::Field(String::new()),
		};
		cards.push((DRAFT.to_owned(), margin::anchor(text, &d.quote, Some(d.at)), face));
	}
	cards.sort_by_key(|(_, range, _)| range.as_ref().map_or(0, |r| r.start + 1));
	cards
}

/// Brings the margin's cards in line with the comments, the draft and the
/// open field, retaining each quote's range for [`place`].
fn draw_cards(ui: &mut Document, live: &mut Live, el: NodeId) {
	let wanted = wanted(live);
	let narrow = ui.box_size(el).w / px_scale(ui, el) < NARROW;
	ui.toggle_class(el, "narrow", narrow);
	ui.toggle_class(el, "margin", !narrow && !wanted.is_empty());
	let mut kept = Vec::with_capacity(wanted.len());
	for (key, range, face) in wanted {
		let mut card = if let Some(i) = live.cards.iter().position(|c| c.key == key) {
			live.cards.swap_remove(i)
		} else {
			let card = ui.create(Tag::Div);
			ui.add_class(card, "sf-doc-card");
			if key != DRAFT {
				ui.set_attr(card, "data-id", key.clone());
			}
			ui.append(live.margin, card);
			Card { key, el: card, face: None, range: None, top: f32::NAN }
		};
		ui.toggle_class(card.el, "draft", card.key == DRAFT);
		ui.toggle_class(card.el, "saved", matches!(face, Face::Sent(_)));
		ui.toggle_class(card.el, "orphan", range.is_none());
		card.range = range;
		ui.toggle_class(card.el, "active", live.active.as_deref() == Some(card.key.as_str()));
		if card.face.as_ref() != Some(&face) {
			fill(ui, card.el, &card.key, &face);
			card.face = Some(face);
		}
		kept.push(card);
	}
	for card in live.cards.drain(..) {
		ui.remove(card.el);
	}
	live.cards = kept;
}

/// Draws a card's content for `face`.
fn fill(ui: &mut Document, card: NodeId, key: &str, face: &Face) {
	let (text, field) = match face {
		Face::Note(t) | Face::Sent(t) => (t.as_str(), false),
		Face::Field(t) => (t.as_str(), true),
	};
	let delete = if key == DRAFT {
		tr!("doc.discard_comment")
	} else {
		tr!("doc.delete_comment")
	};
	let mut input = NodeId::default();
	ui!(patch ui, card =>
		<div>
			if field {
				<textarea ref={&mut input} class="sf-doc-field" rows="2"
					aria-label={if key == DRAFT { tr!("doc.comment") } else { tr!("doc.edit_comment") }}
					placeholder={tr!("doc.comment")}/>
			} else {
				<div class="sf-doc-note">{text}</div>
			}
			if !matches!(face, Face::Sent(_)) {
				<button class="sf-doc-del" type="button" aria-label={delete.clone()} title={delete}>
					<i:x aria-hidden="true"/>
				</button>
			}
		</div>
	);
	if field {
		ui.set_input_value(input, text);
	}
}

// ---------------------------------------------------------------------------
// Geometry

/// The box that clips the text when the doc is height-bound.
fn text_scroll(ui: &Document, live: &Live, el: NodeId) -> NodeId {
	if ui.has_class(el, "narrow") {
		live.flow
	} else {
		live.scroll
	}
}

/// Viewport px per CSS px at `el`: its `zoom` times the scale of any
/// transform over it (the sheet's pop-in). Rects are viewport px, styles
/// CSS px; dividing by `zoom` alone puts what is placed while a transform
/// runs off by the transform's scale for good.
fn px_scale(ui: &Document, el: NodeId) -> f32 {
	let zoom = ui.node(el).style().computed.zoom();
	let (laid, drawn) = (ui.box_size(el).w, ui.rect_now(el).raw().w);
	if laid > 0.0 && drawn > 0.0 {
		zoom * drawn / laid
	} else {
		zoom
	}
}

/// Viewport point (`x`, `y`) in content px (the scroller's content box,
/// scrolled with it).
fn to_content(ui: &mut Document, live: &Live, x: f32, y: f32) -> Vec2 {
	let z = px_scale(ui, live.scroll);
	let o = ui.rect_now(live.hls).raw();
	(Vec2::new(x, y) - o.origin()) / z
}

/// The rects (viewport px) covering source range `range`.
fn range_rects(ui: &mut Document, live: &Live, range: &Range<usize>, out: &mut Vec<gfx::Rect>) {
	let ed = &live.editor;
	let (a, b) = (ed.pos_of(range.start), ed.pos_of(range.end));
	if a < b {
		ed.view().selection_rects(ui, a, b, out);
	}
}

/// Lays out what is drawn from the editor's geometry: the tints, the
/// cards, the caret and selection while editing, and the bubble.
fn relayout(ui: &mut Document, live: &mut Live, el: NodeId) {
	// The cards first: whether a margin shows moves the text's lines.
	draw_cards(ui, live, el);
	if live.placing {
		return;
	}
	if ui.frame_layout_pending() {
		live.placing = true;
		after_layout(ui, el, live, place);
	} else {
		place(ui, live, el);
	}
}

/// Measures the text and cards together. Highlights and selections are
/// absolute overlays and do not change the measured card heights.
fn place(ui: &mut Document, live: &mut Live, el: NodeId) {
	live.placing = false;
	if let Some(heading) = live.jump_due.take() {
		jump(ui, live, el, heading);
	}
	let z = px_scale(ui, live.scroll);
	let o = ui.rect_now(live.hls).raw();
	let local = |r: gfx::Rect| Rect::from_origin_size((r.origin() - o.origin()) / z, r.size() / z);
	// Tints, and where each card goes: beside its quote's first line, or
	// under its last one in a narrow doc (`.narrow` shows only the active
	// card and orphans; hidden ones measure 0 and push nothing down).
	let narrow = ui.has_class(el, "narrow");
	let mut tints = Vec::new();
	let mut hits = Vec::new();
	let mut anchors = Vec::with_capacity(live.cards.len());
	let mut heights = Vec::with_capacity(live.cards.len());
	let mut rects = Vec::new();
	for card in &live.cards {
		heights.push(ui.rect_now(card.el).raw().h / z);
		let active = live.active.as_deref() == Some(card.key.as_str());
		rects.clear();
		if let Some(range) = &card.range {
			range_rects(ui, live, range, &mut rects);
		}
		let anchor = if narrow {
			rects.last().map_or(0.0, |r| {
				let r = local(*r);
				r.y + r.h + GAP
			})
		} else {
			rects.first().map_or(0.0, |r| local(*r).y)
		};
		anchors.push(anchor);
		for r in &rects {
			let r = local(*r);
			tints.push((r, active));
			hits.push((card.key.clone(), r));
		}
	}
	live.tints.set(ui, live.hls, "sf-doc-hl", &tints);
	live.hits = hits;
	// Orphans first, in their order; anchors only grow after them.
	let mut floor = 0.0_f32;
	for a in &mut anchors {
		*a = a.max(floor);
		floor = *a;
	}
	let active = live
		.active
		.as_deref()
		.and_then(|a| live.cards.iter().position(|c| c.key == a));
	let tops = margin::stack(&anchors, &heights, active, GAP);
	let mut reach = 0.0_f32;
	for ((card, top), h) in live.cards.iter_mut().zip(&tops).zip(&heights) {
		if card.top != *top {
			ui.style(card.el).set(P::Top, *top);
			card.top = *top;
		}
		reach = reach.max(top + h);
	}
	// Narrow cards sit in the flow after the text (doc.css): nothing to reach.
	let reach = if narrow { 0.0 } else { reach };
	if reach != live.reach {
		live.reach = reach;
		ui.style(live.text).set(P::MinHeight, reach);
	}
	draw_editing(ui, live, &local);
	place_bubble(ui, live, el);
}

/// The caret, the selection and the composition while editing.
fn draw_editing(ui: &mut Document, live: &mut Live, local: &impl Fn(gfx::Rect) -> Rect) {
	if !live.editing {
		return;
	}
	let mut rects = Vec::new();
	live.editor.selection_rects(ui, &mut rects);
	let sels: Vec<_> = rects.iter().map(|r| (local(*r), false)).collect();
	live.sels.set(ui, live.over, "sf-doc-sel", &sels);
	if let Some(span) = preedit(ui, live, local) {
		// Its final width puts the caret at the end of the composition.
		after_layout(ui, span, live, move |ui, live, _| {
			let b = ui.rect_now(span).raw();
			let c = gfx::Rect::from_origin_size(b.max().with_y(b.y), gfx::Size::new(0.0, b.h));
			let z = px_scale(ui, live.scroll);
			let o = ui.rect_now(live.hls).raw();
			set_caret(
				ui,
				live,
				c,
				Rect::from_origin_size((c.origin() - o.origin()) / z, c.size() / z),
			);
		});
	} else if let Some(c) = live.editor.caret_rect(ui) {
		set_caret(ui, live, c, local(c));
	} else {
		ui.toggle_class(live.caret, "on", false);
	}
}

/// Moves both the system's IME anchor and the editor's visible caret.
fn set_caret(ui: &mut Document, live: &Live, c: gfx::Rect, r: Rect) {
	ui.set_edit_caret(
		live.editor.root(),
		gfx::Rect::from_origin_size(c.origin(), gfx::Size::new(1.0, c.h)),
	);
	ui.style(live.caret)
		.set(P::Left, r.x)
		.set(P::Top, r.y)
		.set(P::Height, r.h);
	ui.toggle_class(live.caret, "on", true);
}

/// Shows the IME composition at its caret (`span.sf-doc-preedit`) or
/// removes it; returns the span to measure while composing.
fn preedit(
	ui: &mut Document,
	live: &mut Live,
	local: &impl Fn(gfx::Rect) -> Rect,
) -> Option<NodeId> {
	let Some((text, pos)) = live.editor.preedit().map(|p| (p.text.clone(), p.pos)) else {
		if let Some(el) = live.preedit.take()
			&& ui.contains(el)
		{
			ui.remove(el);
		}
		return None;
	};
	let at = live.editor.coords_at_pos(ui, pos, 1)?;
	let el = if let Some(el) = live.preedit.filter(|&el| ui.contains(el)) {
		el
	} else {
		let el = ui.create(Tag::Span);
		ui.add_class(el, "sf-doc-preedit");
		ui.append(live.over, el);
		live.preedit = Some(el);
		el
	};
	ui.set_text(el, &text);
	let r = local(at);
	ui.style(el)
		.set(P::Left, r.x)
		.set(P::Top, r.y)
		.set(P::Height, r.h)
		.set(P::LineHeight, Length::Px(r.h));
	Some(el)
}

/// Shows the bubble over the first line of the offered range, or hides it
/// when there is none or that line is scrolled away.
fn place_bubble(ui: &mut Document, live: &mut Live, el: NodeId) {
	let Some(range) = live.offer.clone().filter(|_| live.comment) else {
		ui.toggle_class(live.bubble, "on", false);
		return;
	};
	let mut rects = Vec::new();
	range_rects(ui, live, &range, &mut rects);
	let view = ui.rect_now(text_scroll(ui, live, el)).raw();
	let line = rects
		.iter()
		.copied()
		.find(|r| r.y + r.h > view.y && r.y < view.y + view.h);
	let Some(line) = line else {
		ui.toggle_class(live.bubble, "on", false);
		return;
	};
	if !ui.has_class(live.bubble, "on") {
		ui.toggle_class(live.bubble, "on", true);
		after_layout(ui, live.bubble, live, place_bubble);
		return;
	}
	let z = px_scale(ui, el);
	let b = ui.rect_now(live.bubble).raw();
	let host = ui.rect_now(el).raw();
	let max_x = (host.w - b.w).max(0.0);
	let x = (line.center().x - b.w / 2.0 - host.x).clamp(0.0, max_x);
	let above = line.y - b.h - BUBBLE_GAP;
	let y = if above >= view.y {
		above
	} else {
		line.y + line.h + BUBBLE_GAP
	};
	ui.style(live.bubble)
		.set(P::Left, x / z)
		.set(P::Top, (y - host.y) / z);
}

/// Hides the bubble and forgets what it offered.
fn hide_bubble(ui: &mut Document, live: &mut Live) {
	live.offer = None;
	ui.toggle_class(live.bubble, "on", false);
}

/// Scrolls heading `n` (document order, every level) to the top of the
/// doc's scroller, or of the scrollers around it when the doc does not
/// scroll itself.
fn jump(ui: &mut Document, live: &Live, el: NodeId, n: usize) {
	let mut found = None;
	let mut seen = 0;
	live.editor.state().doc.descendants(&mut |node, pos, _, _| {
		if found.is_some() {
			return false;
		}
		if node.kind() == NodeType::Heading {
			if seen == n {
				found = Some(pos);
			}
			seen += 1;
			return false;
		}
		true
	});
	let Some(dom) = found.and_then(|pos| live.editor.view().node_dom(pos)) else {
		return;
	};
	let scroll = text_scroll(ui, live, el);
	if ui.max_scroll(scroll)[1] <= 0.0 {
		ui.scroll_into_view(dom, ScrollBlock::Start);
		return;
	}
	let z = px_scale(ui, scroll);
	let (h, s) = (ui.rect_now(dom).raw(), ui.rect_now(scroll).raw());
	let top = ui.node(scroll).scroll[1] + (h.y - s.y) / z;
	ui.scroll_to(scroll, 0.0, top.max(0.0), ScrollBehavior::Instant);
}

#[cfg(test)]
mod tests {
	use super::splice;

	#[test]
	fn splice_spans_the_difference() {
		assert_eq!(splice("hello world", "hello brave world"), (6..6, 6));
		assert_eq!(splice("abc", "abc"), (3..3, 0));
		assert_eq!(splice("aXc", "aYc"), (1..2, 1));
		// Never splits a character: `é` and `è` share their first byte.
		assert_eq!(splice("é", "è"), (0..2, 2));
	}
}
