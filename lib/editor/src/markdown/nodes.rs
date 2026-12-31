//! The rich Markdown editor's node views, drawn by kit
//! ([`stencil_markdown::edit::view`] cannot depend on `stencil-kit`), the
//! way kit's read-only renderer draws the same Markdown.
//!
//! [`KitViews`] holds their state (non-generic, owned by the file view);
//! [`KitViews::views`] makes its [`NodeViews`] ([`KitNodeViews`]) with the
//! host's hooks for each call into the [`DocView`]:
//!
//! - **Units** (one caret stop each, built by kit's [`Builder`]): math blocks
//!   (`div.math-display`) and inline math (`span.math`) typeset; mermaid fences
//!   as `figure.mfig`, SVG and TikZ fences as `figure.mfig.sfig`, math fences
//!   ([`Drawing`]) as `div.math-display`, 3D model fences as `figure.mfig.m3d`;
//!   images as `span.md-img` (an `<img>` tag's sized as its `width` / `height`
//!   ask, its source the tag). An SVG, TikZ, math or model fence that draws no
//!   figure (its source does not parse or typeset) is its code block, edited in
//!   place; it becomes the figure once it draws.
//! - **Code** is highlighted by kit's highlighter (the grammar the info string
//!   names; front matter as YAML) on background jobs, as [`Highlight`] ranges.
//!   A block whose text has no highlighting yet shows the colors of the lines
//!   it shares with texts highlighted before (the lines a keystroke did not
//!   touch) and draws again ([`DocView::redraw`]) once its own land
//!   ([`KitViews::tick`]). A block without a language is labeled `text`, as kit
//!   labels it; front matter is the properties card (`.mde-meta`).
//! - **Decorations**: callouts get kit's icon (`svg.co-ic`: warning and caution
//!   warn, the others inform); a task's box gets kit's check when done, its
//!   item's text as its name and the toggle look (`.toggle`): the controller
//!   toggles it on a click (`DocView::node_from_dom`).
//! - **README HTML**: an HTML block kit draws as GitHub draws it
//!   ([`Builder::markup`]: centered logos, linked badges, sized images,
//!   `<picture>`, headings, details, tables) is a unit too, its source edited
//!   in a popover. Other raw HTML is text in the view's own DOM (an HTML
//!   block's `div.md-html`, inline HTML's `span.md-ihtml`, its markup colored),
//!   edited as the text around it.
//!
//! **Images** come from the host. A source seen for the first time is a
//! request ([`KitViews::take_requests`], answered with
//! [`KitViews::asset`]); [`Pictures`] decodes the bytes on a worker and
//! [`KitViews::tick`] uploads them and draws their images again.
//! [`KitViews::release`] frees the uploads.

#[cfg(test)]
mod tests;

use std::{
	borrow::Cow,
	cell::RefCell,
	hash::{Hash, Hasher},
	ops::Range,
	rc::Rc,
	sync::Arc,
};

use stencil_hash::{HashMap, HashSet};
use stencil_highlight::{Fill, Grammar, Job, Token};
use stencil_icons::Icon;
use stencil_markdown::edit::{
	Attrs, Image, Node, NodeType,
	view::{DocView, Highlight, NodeView, NodeViews},
};
use stencil_markdown_view::{Builder, Drawing, Hooks, is_embed};
use stencil_thread::Wake;
use stencil_ui::{Document, NodeId, Tag, text::FontSystem};

use crate::pictures::Pictures;

/// Highlighted lines kept as stand-ins for texts still being highlighted;
/// the current generation rotates into the previous one at half of it.
const LINES_KEEP: usize = 4096;

/// What a node view drew, by its element.
enum Drawn {
	/// A typeset formula of this TeX (block or inline).
	Math(Arc<str>),
	/// An image.
	Image(Arc<Image>),
	/// A figure fence (mermaid, SVG, math, TikZ, model) of language `lang`
	/// and source `text`: its figure, or (`code`) its code block, the node's
	/// text in it.
	Fence {
		/// The fence language as written.
		lang: Box<str>,
		/// The source drawn.
		text: Box<str>,
		/// Drawn as its code block (no figure).
		code: bool,
	},
	/// A code block or front matter in the view's own DOM.
	Code,
	/// An HTML block drawn as README HTML, of this source.
	Html(Box<str>),
}

/// Which figure a code block draws as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Figure {
	/// ```` ```mermaid ````.
	Mermaid,
	/// ```` ```svg ````.
	Svg,
	/// A language a registered renderer draws (`stencil-model`'s
	/// ```` ```obj ```` and the other model languages).
	Embed,
	/// Math or a TikZ picture ([`Drawing`]).
	Drawn(Drawing),
}

/// The figure code block `node` draws as, with its language.
fn figure_of(node: &Node) -> Option<(Figure, &str)> {
	if node.kind() != NodeType::CodeBlock {
		return None;
	}
	let lang = node.attrs().language()?;
	let figure = if lang.eq_ignore_ascii_case("mermaid") {
		Figure::Mermaid
	} else if lang.eq_ignore_ascii_case("svg") {
		Figure::Svg
	} else if is_embed(lang) {
		Figure::Embed
	} else {
		Figure::Drawn(Drawing::of(lang, &code_text(node))?)
	};
	Some((figure, lang))
}

/// The text of code block `node` (borrowed from its one text node).
fn code_text(node: &Node) -> Cow<'_, str> {
	match node.child_count() {
		0 => Cow::Borrowed(""),
		1 => Cow::Borrowed(node.child(0).text_str()),
		_ => Cow::Owned(node.text_content()),
	}
}

/// The grammar name highlighting `node`: a code block's lowercased
/// language (none without one, as kit), YAML for front matter.
fn grammar_of(node: &Node) -> Option<Cow<'_, str>> {
	match node.kind() {
		NodeType::FrontMatter => Some(Cow::Borrowed("yaml")),
		NodeType::CodeBlock => {
			let lang = node.attrs().language()?;
			Some(if lang.bytes().any(|b| b.is_ascii_uppercase()) {
				Cow::Owned(lang.to_ascii_lowercase())
			} else {
				Cow::Borrowed(lang)
			})
		},
		_ => None,
	}
}

/// The key of `text` highlighted as `lang`.
fn key(lang: &str, text: &str) -> u64 {
	let mut h = stencil_hash::hasher();
	lang.hash(&mut h);
	text.hash(&mut h);
	h.finish()
}

/// The byte ranges of `text`'s lines (without their `\n`).
fn rows(text: &str) -> Arc<[Range<usize>]> {
	let mut at = 0;
	text
		.split('\n')
		.map(|line| {
			let row = at..at + line.len();
			at = row.end + 1;
			row
		})
		.collect()
}

/// A code text's highlighting.
enum State {
	/// Being highlighted.
	Pending(Job),
	/// Highlighted.
	Done(Vec<Highlight>),
}

/// A code text being or done highlighted.
struct Block {
	/// The grammar name.
	lang:  Box<str>,
	/// The text.
	text:  Arc<str>,
	/// Its lines.
	rows:  Arc<[Range<usize>]>,
	/// Its highlighting.
	state: State,
}

/// A highlighted line, standing in for the same line of a text still being
/// highlighted.
struct Line {
	/// The grammar name.
	lang:  Box<str>,
	/// The line.
	text:  Box<str>,
	/// Its classed byte ranges.
	spans: Vec<(Rc<str>, Range<usize>)>,
}

/// Code highlighting by text: kit's highlighter on background jobs.
struct Highlighter {
	/// Wakes the window as batches land.
	waker:     Wake,
	/// Texts by [`key`]: those the view draws (and those it drew since the
	/// last [`KitViews::tick`]).
	blocks:    HashMap<u64, Block>,
	/// Highlighted lines by [`key`] of grammar and line.
	lines:     HashMap<u64, Line>,
	/// The previous generation of `lines`; hits move back into `lines`.
	old_lines: HashMap<u64, Line>,
	/// The class of each token, shared by every highlight.
	classes:   HashMap<Token, Rc<str>>,
	/// A job started since the last [`KitViews::tick`] (texts no longer
	/// drawn are dropped then).
	started:   bool,
}

impl Highlighter {
	/// The highlighting of code node `node`: its own once landed, else the
	/// stand-ins of the lines it shares with highlighted texts (its job
	/// started).
	fn highlights(&mut self, node: &Node) -> Vec<Highlight> {
		let Some(lang) = grammar_of(node) else {
			return Vec::new();
		};
		let text = code_text(node);
		if text.is_empty() {
			return Vec::new();
		}
		let key = key(&lang, &text);
		match self.blocks.get(&key) {
			Some(block) if *block.lang == *lang && *block.text == *text => {
				if let State::Done(highlights) = &block.state {
					return highlights.clone();
				}
			},
			_ => {
				let rows = rows(&text);
				let shared: Arc<str> = Arc::from(&*text);
				let job = Job::start(Grammar::Name(lang.clone().into_owned()), self.waker.clone());
				job.push_source(0, Arc::clone(&shared), Arc::clone(&rows));
				self.blocks.insert(key, Block {
					lang: Box::from(&*lang),
					text: shared,
					rows,
					state: State::Pending(job),
				});
				self.started = true;
			},
		}
		self.stand_in(&lang, &text)
	}

	/// The highlighting of the lines of `text` highlighted before as `lang`.
	fn stand_in(&mut self, lang: &str, text: &str) -> Vec<Highlight> {
		let mut out = Vec::new();
		let mut at = 0;
		for line in text.split('\n') {
			let k = key(lang, line);
			if !self.lines.contains_key(&k)
				&& self
					.old_lines
					.get(&k)
					.is_some_and(|l| *l.lang == *lang && *l.text == *line)
				&& let Some(l) = self.old_lines.remove(&k)
			{
				self.lines.insert(k, l);
			}
			if let Some(l) = self.lines.get(&k)
				&& *l.lang == *lang
				&& *l.text == *line
			{
				out.extend(l.spans.iter().map(|(class, r)| Highlight {
					range: at + r.start..at + r.end,
					class: Rc::clone(class),
				}));
			}
			at += line.len() + 1;
		}
		out
	}

	/// Takes the jobs' published highlighting: whether some are still
	/// running, and the keys of the texts whose highlighting landed.
	fn land(&mut self) -> (bool, Vec<u64>) {
		let Self { blocks, lines, old_lines, classes, .. } = self;
		let mut busy = false;
		let mut landed = Vec::new();
		for (&k, block) in blocks.iter_mut() {
			let State::Pending(job) = &mut block.state else {
				continue;
			};
			// Read before syncing: batches published before a `false` are
			// pulled by the sync.
			let pending = job.pending();
			job.sync();
			if pending && (0..block.rows.len()).any(|i| job.spans(0, i).is_none()) {
				busy = true;
				continue;
			}
			if lines.len() + block.rows.len() > LINES_KEEP / 2 {
				*old_lines = std::mem::take(lines);
			}
			let mut out = Vec::new();
			for (i, row) in block.rows.iter().enumerate() {
				let Some(spans) = job.spans(0, i).filter(|s| !s.is_empty()) else {
					continue;
				};
				let mut kept = Vec::with_capacity(spans.len());
				for (token, r) in spans {
					let class = Rc::clone(
						classes
							.entry(*token)
							.or_insert_with(|| Rc::from(token.class())),
					);
					out.push(Highlight {
						range: row.start + r.start..row.start + r.end,
						class: Rc::clone(&class),
					});
					kept.push((class, r.clone()));
				}
				let line = &block.text[row.clone()];
				lines.insert(key(&block.lang, line), Line {
					lang:  block.lang.clone(),
					text:  Box::from(line),
					spans: kept,
				});
			}
			if !out.is_empty() {
				landed.push(k);
			}
			block.state = State::Done(out);
		}
		(busy, landed)
	}
}

/// The state of the rich Markdown editor's kit-drawn node views.
///
/// One per [`DocView`] (see the module docs): images, decodes,
/// highlighting and what was drawn. Its [`NodeViews`] are [`Self::views`],
/// made for each call with the host's hooks.
pub struct KitViews {
	/// The images, shared with kit's image hook.
	assets:  Rc<RefCell<Pictures>>,
	/// What the views drew, by element (code blocks: those the view drew
	/// itself, decorated).
	drawn:   HashMap<NodeId, Drawn>,
	/// Code highlighting.
	code:    Highlighter,
	/// The builder's code highlight cache (unused: no code block is built).
	fills:   Vec<Fill>,
	/// README `<details>` the user toggled, by their HTML block's text and
	/// their place among its details: open or not ([`Self::set_details`]),
	/// whatever their `open` attribute says, through redraws.
	details: HashMap<(Box<str>, usize), bool>,
	/// An HTML block was drawn again or a `<details>` toggled: the blocks
	/// README HTML spans are folded and aligned anew ([`super::wraps`]).
	folds:   bool,
}

impl KitViews {
	/// The views' state; `owner` owns uploaded raster images, and `waker` wakes
	/// the window when an image decode or a code highlight lands (then call
	/// [`Self::tick`]).
	pub fn new(owner: NodeId, waker: Wake, fonts: &mut FontSystem) -> Self {
		Self {
			assets:  Rc::new(RefCell::new(Pictures::new(owner, waker.clone(), fonts))),
			code:    Highlighter {
				waker,
				blocks: HashMap::default(),
				lines: HashMap::default(),
				old_lines: HashMap::default(),
				classes: HashMap::default(),
				started: false,
			},
			drawn:   HashMap::default(),
			fills:   Vec::new(),
			details: HashMap::default(),
			folds:   false,
		}
	}

	/// The image sources seen for the first time since the last call: emit
	/// `EditorAction::Asset` for each, whose answer goes to [`Self::asset`].
	pub fn take_requests(&mut self) -> Vec<String> {
		self.assets.borrow_mut().take_requests()
	}

	/// The host's answer for image `path` (as written in the document): its
	/// bytes, decoded on a worker (shown by [`Self::tick`] once ready), or
	/// why there are none (the image shows its chip from the next tick).
	pub fn asset(&mut self, path: &str, bytes: Result<Arc<[u8]>, String>) {
		self.assets.borrow_mut().answer(path, bytes);
	}

	/// The node views drawing with this state and the host's `hooks` (for
	/// figures: `on_open`, `on_copy`, `on_zoom`, `sources`; images resolve
	/// through [`Self::asset`] whatever `on_image` says), for one call of
	/// [`DocView::update`], [`DocView::redraw`] or [`DocView::destroy`].
	pub fn views<'a>(&'a mut self, hooks: &Hooks) -> KitNodeViews<'a> {
		let images = Rc::clone(&self.assets);
		let hooks = Hooks {
			on_image: Some(Rc::new(move |_: &mut Document, src: &str| {
				images.borrow_mut().picture(src).into()
			})),
			on_prose: None,
			on_code_span: None,
			on_task: None,
			on_code: None,
			fences: false,
			..hooks.clone()
		};
		KitNodeViews { kit: self, hooks }
	}

	/// Per frame: lands image decodes (uploading rasters) and code
	/// highlighting, and draws the nodes showing them again in `view`
	/// ([`DocView::redraw`], with the host's `hooks` as [`Self::views`]).
	/// Returns whether some are still on their way.
	pub fn tick(&mut self, ui: &mut Document, view: &mut DocView, hooks: &Hooks) -> bool {
		let _span = tracing::trace_span!("md_views_tick").entered();
		let images_busy = self.assets.borrow_mut().land(ui);
		let (code_busy, landed) = self.code.land();
		let srcs = self.assets.borrow_mut().take_landed();
		let started = std::mem::take(&mut self.code.started);
		if srcs.is_empty() && landed.is_empty() && !started {
			return images_busy || code_busy;
		}
		let doc = view.doc().clone();
		let mut live = HashSet::default();
		let mut redraw = Vec::new();
		let shown: &Document = ui;
		self.drawn.retain(|&dom, drawn| {
			if !shown.contains(dom) {
				return false;
			}
			match drawn {
				Drawn::Image(img) => {
					if srcs.contains(img.src.as_str())
						&& let Some(pos) = view.node_from_dom(shown, dom)
					{
						redraw.push(pos);
					}
				},
				Drawn::Code | Drawn::Fence { code: true, .. } => {
					let node = view
						.node_from_dom(shown, dom)
						.and_then(|pos| Some((pos, doc.node_at(pos)?)));
					if let Some((pos, node)) = node
						&& let Some(lang) = grammar_of(&node)
					{
						let k = key(&lang, &code_text(&node));
						live.insert(k);
						if landed.contains(&k) {
							redraw.push(pos);
						}
					}
				},
				// Its images are drawn again with it.
				Drawn::Html(text) => {
					if srcs.iter().any(|src| text.contains(src.as_str()))
						&& let Some(pos) = view.node_from_dom(shown, dom)
					{
						redraw.push(pos);
					}
				},
				Drawn::Math(_) | Drawn::Fence { .. } => {},
			}
			true
		});
		// Texts no view draws any more (typed over) stop highlighting.
		self.code.blocks.retain(|k, _| live.contains(k));
		self.folds |= !redraw.is_empty();
		let mut views = self.views(hooks);
		for pos in redraw {
			view.redraw(ui, pos, &mut views);
		}
		images_busy || code_busy
	}

	/// Records that the user toggled the `index`th README `<details>` of
	/// the HTML block of `text` to `open`: drawn again, it stays so.
	pub(super) fn set_details(&mut self, text: &str, index: usize, open: bool) {
		self.details.insert((Box::from(text), index), open);
		self.folds = true;
	}

	/// Whether the blocks README HTML spans need folding and aligning anew
	/// since the last call (an HTML block drawn again, a toggle).
	pub(super) fn take_folds(&mut self) -> bool {
		std::mem::take(&mut self.folds)
	}

	/// Frees the uploaded images (the host calls it before dropping the
	/// views).
	pub fn release(&mut self, ui: &mut Document) {
		self.assets.borrow_mut().release(ui);
	}
}

/// [`KitViews`] drawing with the host's hooks ([`KitViews::views`]): the
/// editor's [`NodeViews`].
pub struct KitNodeViews<'a> {
	/// The state.
	kit:   &'a mut KitViews,
	/// The builder's hooks: the host's for figures, the image hook over
	/// [`KitViews::asset`]'s images.
	hooks: Hooks,
}

impl KitNodeViews<'_> {
	/// Builds one piece with kit's builder (`build` appends it to the
	/// parent it is given): returns it detached.
	fn build(
		&mut self,
		ui: &mut Document,
		build: impl FnOnce(&mut Builder<'_>, NodeId) -> NodeId,
	) -> NodeId {
		// A holder of its own per piece: kit keys a figure's state by the
		// `.md` root it is drawn under, so every figure gets a fresh one.
		let holder = ui.create(Tag::Div);
		let el = build(&mut Builder::new(ui, &self.hooks, &mut self.kit.fills), holder);
		ui.detach(el);
		ui.remove(holder);
		el
	}

	/// Code block `node` of figure language `lang`: its figure, or its code
	/// block when its source draws none.
	fn fence(&mut self, ui: &mut Document, node: &Node, figure: Figure, lang: &str) -> NodeView {
		let text = code_text(node);
		let el = self.build(ui, |b, holder| match figure {
			Figure::Mermaid => b.mermaid(holder, 0, &text),
			Figure::Svg => b.svg(holder, None, &text, true),
			Figure::Embed => b.embed(holder, None, lang, &text, true),
			Figure::Drawn(drawing) => b.drawing(holder, None, drawing, lang, &text, true),
		});
		// A formula that does not typeset shows its error: edit its code.
		let drawn = ui.has_class(el, "mfig")
			|| (ui.has_class(el, "math-display") && descendants_with(ui, el, "math-err").is_empty());
		let view = if drawn {
			NodeView { dom: el, content_dom: None }
		} else {
			// Kit drew its code block: the view's own, editable one instead.
			ui.remove(el);
			code_block(ui, lang)
		};
		self.kit.drawn.insert(view.dom, Drawn::Fence {
			lang: Box::from(lang),
			text: Box::from(&*text),
			code: view.content_dom.is_some(),
		});
		view
	}
}

impl KitNodeViews<'_> {
	/// HTML block `node` drawn as README HTML, when kit draws its source
	/// so ([`Builder::markup`]).
	fn markup(&mut self, ui: &mut Document, node: &Node) -> Option<NodeView> {
		let text = code_text(node);
		let holder = ui.create(Tag::Div);
		let el = Builder::new(ui, &self.hooks, &mut self.kit.fills).markup(holder, &text);
		if let Some(el) = el {
			ui.detach(el);
		}
		ui.remove(holder);
		let el = el?;
		// Details the user toggled stay as they left them.
		for (k, details) in descendants_with(ui, el, "md-details")
			.into_iter()
			.enumerate()
		{
			if let Some(&open) = self.kit.details.get(&(Box::from(&*text), k)) {
				ui.toggle_class(details, "open", open);
				if let Some(head) = child_with(ui, details, "md-summary") {
					ui.set_attr(head, "aria-expanded", if open { "true" } else { "false" });
				}
			}
		}
		self.kit.folds = true;
		self.kit.drawn.insert(el, Drawn::Html(Box::from(&*text)));
		Some(NodeView { dom: el, content_dom: None })
	}
}

/// `div.code > div.code-head > span(lang)` and `pre > code` (the content
/// element), as the view draws a code block.
fn code_block(ui: &mut Document, lang: &str) -> NodeView {
	let dom = ui.create(Tag::Div);
	ui.add_class(dom, "code");
	let head = ui.create(Tag::Div);
	ui.add_class(head, "code-head");
	ui.append(dom, head);
	let label = ui.create(Tag::Span);
	ui.append(head, label);
	ui.append_text(label, &lang.to_ascii_lowercase());
	let pre = ui.create(Tag::Pre);
	ui.append(dom, pre);
	let code = ui.create(Tag::Code);
	ui.append(pre, code);
	NodeView { dom, content_dom: Some(code) }
}

/// The elements with `class` at or under `root`, in document order.
pub(super) fn descendants_with(ui: &Document, root: NodeId, class: &str) -> Vec<NodeId> {
	let mut out = Vec::new();
	let mut stack = vec![root];
	while let Some(node) = stack.pop() {
		if ui.has_class(node, class) {
			out.push(node);
		}
		stack.extend(ui.children(node).iter().rev().copied());
	}
	out
}

/// The first child of `parent` with `class`.
pub(super) fn child_with(ui: &Document, parent: NodeId, class: &str) -> Option<NodeId> {
	ui.children(parent)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, class))
}

impl NodeViews for KitNodeViews<'_> {
	fn render(&mut self, ui: &mut Document, node: &Node) -> Option<NodeView> {
		let (dom, drawn) = match (node.kind(), node.attrs()) {
			(NodeType::MathBlock, Attrs::Tex(tex)) => {
				(self.build(ui, |b, holder| b.math_block(holder, tex)), Drawn::Math(Arc::clone(tex)))
			},
			(NodeType::InlineMath, Attrs::Tex(tex)) => (
				self.build(ui, |b, holder| b.inline_math(holder, tex, false)),
				Drawn::Math(Arc::clone(tex)),
			),
			(NodeType::Image, Attrs::Image(img)) => (
				self.build(ui, |b, holder| {
					b.image(holder, &img.alt, &img.src, img.title.as_deref(), img.size())
				}),
				Drawn::Image(Arc::clone(img)),
			),
			(NodeType::CodeBlock, _) => {
				let (figure, lang) = figure_of(node)?;
				return Some(self.fence(ui, node, figure, lang));
			},
			(NodeType::HtmlBlock, _) => return self.markup(ui, node),
			_ => return None,
		};
		self.kit.drawn.insert(dom, drawn);
		Some(NodeView { dom, content_dom: None })
	}

	fn update(&mut self, _ui: &mut Document, view: &NodeView, node: &Node) -> bool {
		match (self.kit.drawn.get(&view.dom), node.attrs()) {
			(Some(Drawn::Math(tex)), Attrs::Tex(now)) => tex == now,
			(Some(Drawn::Image(img)), Attrs::Image(now)) => img == now,
			(Some(Drawn::Fence { lang, text, .. }), _) => {
				node.attrs().language() == Some(&**lang) && code_text(node) == **text
			},
			(Some(Drawn::Html(text)), _) => {
				node.kind() == NodeType::HtmlBlock && code_text(node) == **text
			},
			_ => false,
		}
	}

	fn decorate(&mut self, ui: &mut Document, node: &Node, dom: NodeId) {
		match (node.kind(), node.attrs()) {
			(NodeType::CodeBlock, attrs) => {
				if attrs.language().is_none()
					&& let Some(head) = child_with(ui, dom, "code-head")
					&& let Some(&label) = ui.children(head).first()
				{
					ui.set_text(label, &stencil_i18n::tr!("markdown_language.plain_chip"));
				}
				self.kit.drawn.insert(dom, Drawn::Code);
			},
			(NodeType::FrontMatter, _) => {
				ui.add_class(dom, "mde-meta");
				if self.kit.drawn.insert(dom, Drawn::Code).is_none() {
					// On a phone the properties fold into one row (`.ed.touch`,
					// file-phone.css); a finger's tap on it only unfolds them
					// (no caret, no keyboard), and one on the open card's head
					// (its label row, not its lines) folds them again. Its lines
					// take the caret as any text does.
					ui.on_event(dom, stencil_ui::EventKind::Click, |ui, ev| {
						let open = ui.has_class(ev.current, "open");
						let folds =
							ui.direct(ev.pointer) && ui.closest(ev.current, ".ed.touch").is_some();
						if folds {
							if !open || ev.target == ev.current {
								ui.toggle_class(ev.current, "open", !open);
								ev.stop();
							}
							return;
						}
						ui.toggle_class(ev.current, "open", !open);
					});
				}
			},
			(NodeType::Callout, Attrs::Callout(kind)) => {
				if let Some(old) = child_with(ui, dom, "co-ic") {
					ui.remove(old);
				}
				let body = child_with(ui, dom, "co-body");
				let icon = Builder::new(ui, &self.hooks, &mut self.kit.fills).callout_icon(dom, *kind);
				ui.insert_before(dom, icon, body);
			},
			(NodeType::ListItem, attrs) => {
				let (Some(done), Some(cb)) = (attrs.checked(), child_with(ui, dom, "cb")) else {
					return;
				};
				if done {
					Builder::new(ui, &self.hooks, &mut self.kit.fills).icon(cb, Icon::Check, &[]);
				}
				ui.add_class(cb, "toggle");
				// The box is named by its item's leading text.
				let name = node.first_child().map_or_default(Node::text_content);
				ui.set_attr(cb, "aria-label", name.trim().to_owned());
			},
			_ => {},
		}
	}

	fn highlights(&mut self, node: &Node) -> Vec<Highlight> {
		self.kit.code.highlights(node)
	}

	fn destroy(&mut self, _ui: &mut Document, dom: NodeId) {
		self.kit.drawn.remove(&dom);
	}
}
