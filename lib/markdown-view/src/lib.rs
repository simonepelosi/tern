//! Markdown documents as DOM (`.md`): headings, prose, lists, callouts,
//! tables, highlighted code, mermaid figures, typeset math and images.
//!
//! [`Builder`] turns a parsed [`stencil_markdown::Document`] into DOM;
//! [`MarkdownView`] (the read-only view: transcripts, docs) and the file editor
//! render through it. For the constructs the agent-canvas prototype renders it
//! mirrors `renderMarkdown(src, opt).html` (index.html L1065-1201) element for
//! element, inside the `<div class="md">` the page puts it in; the page's
//! `hydrate` (L3306-3321) behavior comes along: the code blocks' Copy buttons
//! and, when [`MarkdownView::on_open`] handles them, the mermaid figures' Open
//! buttons. The rest is the crate's own markup, styled by its sheet
//! ([`SHEET`]; [`SHEETS`] with the highlighting and diagram sheets, which
//! apps add after `stencil_kit::install`):
//!
//! - Headings 5 and 6 (stencil-ui has no `h5` / `h6`): `h4.h5` / `h4.h6`.
//! - Headings carry GitHub's anchor of their text in `data-anchor`
//!   ([`stencil_markdown::anchor`]), which `#fragment` links find them by.
//! - Lists: `ol[start]` when an ordered list does not start at 1 (its items'
//!   markers numbered by an inline `list-style-type` string, as stencil-ui
//!   counts from 1); each item is `li > span.li-t`, where a tight item's
//!   leading paragraph is inline text and every other block (a loose item's
//!   paragraphs too) renders as a block. Task boxes are read-only checkboxes
//!   unless [`Hooks::on_task`] is set: then they are focusable toggles (click,
//!   Space) reporting a [`TaskToggle`].
//! - Hard breaks (stencil-ui has no `br`): an empty block `span.br` (a direct
//!   child of the block holding the text: breaks nested in emphasis or links
//!   split that element in two); soft breaks are a space.
//! - Code blocks: one `span` per line, highlighted in the background by
//!   [`highlight::Fill`], labeled with the lowercased fence language. Cached
//!   colors survive streaming updates and remounts while new spans arrive;
//!   wasm32 stays plain. [`Hooks::on_code`] may mount its own view instead;
//!   with [`MarkdownView::fences`] each render records the blocks it drew
//!   ([`MarkdownHandle::take_fences`]) for a host adding its own controls. With
//!   [`MarkdownView::code_icons`] their Copy is an icon (`button.code-icon`, a
//!   check once copied) named by its word, and so is a language with an icon
//!   (`span.code-lang`, `.tinted` with its GitHub color in `--lang`).
//! - Code spans: newlines shown as spaces; `code.ref[data-go]` for artifact
//!   paths; a `span.chip` color chip before a hex color; a commit hash (7 to 40
//!   lowercase hex digits, digits and letters both, outside a link) a commit
//!   chip in its place: a link rather than code, `a.md-commit[data-commit]`
//!   (`role=link`, no `href`) with a commit icon (`svg.ico.md-commit-ic`)
//!   before the hash, which a click (Space, Enter) reports through
//!   [`Hooks::on_commit`] and [`MarkdownAction::Commit`]. Their text is a text
//!   node unless [`MarkdownView::on_code_span`] draws it. With
//!   [`MarkdownView::copy_code`] a plain click on one outside a link
//!   (`code.copyable`, not a chip) copies its text and marks it `.copied` (its
//!   `data-copied` the word) for [`COPIED_MS`].
//! - Swatches: `span.swatch > span.chip + text`.
//! - Links are titled with their target, under their own `title` when they have
//!   one: resting on a link shows where it leads.
//! - Images: `span.md-img[role=img]` named by the alt text and titled with the
//!   title or source. The host resolves and decodes them ([`Hooks::on_image`];
//!   kit does no I/O): a ready image is painted into `img.md-img-frame` at its
//!   natural size (never wider than the column), one still loading holds its
//!   size (when known) in a calm placeholder frame, and one without a host,
//!   unknown size or failing shows a chip: an image icon and the alt text. An
//!   HTML `<img>` tag is an image too; its `width` / `height`
//!   ([`stencil_markdown::ImageSize`]) size the frame as CSS lengths (a percent
//!   width of the column, a percent height of the window), the other axis
//!   following the picture's ratio, both a box the picture fits inside keeping
//!   it, still never wider than the column. [`Images::refresh`] fills in what
//!   arrived later, in place. Raster images use the host's uploads; SVGs retain
//!   vector commands at every scale; a transparent one drawn for the other
//!   appearance stands on the ground it was drawn for, as the image viewer
//!   shows it: `img.md-img-frame.md-plate-light` (dark content) or
//!   `.md-plate-dark` (light content), measured at its first paint
//!   ([`Backdrop::of_svg`]). The view keeps the [`Hold`] a host answers with
//!   while the image's element shows or waits for it, so the host can free what
//!   no element holds. A source ending in GitHub's `#gh-dark-mode-only` /
//!   `#gh-light-mode-only` shows in that appearance only (`.md-gh-dark` /
//!   `.md-gh-light`). With [`Hooks::on_image_zoom`], a click on a drawn image
//!   outside a link (`.md-img-zoom.framed`) reports it, for the host to show it
//!   large.
//! - README HTML draws as GitHub draws it ([`stencil_markdown::markup`]): an
//!   HTML block it reads is a `div.md-markup` of Markdown's elements, boxes
//!   (`div.md-div`) aligned by `.md-center` / `.md-right` / `.md-left`, and
//!   details (`div.md-details`, closed unless its `open` attribute says, its
//!   summary a toggle). A top-level HTML block leaving an aligned element open
//!   (`<div align="center">` on its own) aligns the top-level blocks up to its
//!   closing tag the same way; one leaving a `<details>` open
//!   (`<details><summary>…</summary>`, Markdown, then `</details>`) folds them
//!   (`.md-shut` while it is closed). Inline HTML pairs into links, emphasis
//!   and code around the Markdown between its tags (not in a mapped build,
//!   whose runs are the tags), comments hidden.
//! - Rich blocks (`:::name Title` directives, [`stencil_markdown::Block`]): a
//!   callout is `div.callout.KIND > svg.co-ic + div.co-body` (its glyph toned
//!   per kind), opening with `div.co-title` (the title, else the kind's
//!   localized label; `.punct` when it ends in its own punctuation, which
//!   `markdown.css` otherwise closes with a period where the title runs into a
//!   paragraph); a fold (`:::details`) is the `div.md-details` disclosure a
//!   README `<details>` draws, closed; a tab group is `div.md-tabs` (kit's tab
//!   list `div.md-tab-strip` of `div.md-tab[role=tab]`, then a
//!   `div.md-tab-panel` per tab, the chosen one `.on`; a click, Space or Enter
//!   on a tab chooses it, emitting [`MarkdownAction::Tab`]); a column group is
//!   `div.md-columns > div.md-column`, side by side until the column is too
//!   narrow. What the reader chose in a [`MarkdownView`]'s tab groups and folds
//!   survives its renders (a streamed source re-rendering). `[INFERENCE]` is a
//!   `span.md-pill.warning` pill, its face (`i`) and label in a `b`, and
//!   `[INFERENCE: note]` one that goes on with the note and wraps; each in
//!   prose or as a whole code span.
//! - Other raw HTML stays literal source text, its markup colored by the
//!   `.tk-*` classes ([`stencil_markdown::html_tokens`]): blocks are
//!   `div.md-html`, inline tags and comments `span.md-ihtml`.
//! - Prose text is a text node unless [`MarkdownView::on_prose`] draws it.
//! - Math: `span.math` (`.display` for display spans) or `div.math-display`
//!   around an `svg` typeset by [`stencil_tex::render`], painted in
//!   `currentColor` unless the TeX colors it; a formula that does not typeset
//!   shows its source as `code.math-err`, titled with the error. The wrapper
//!   holds the TeX in `data-tex`; the svg copies as `$tex$` / `$$tex$$` in a
//!   text selection (its copy text, `Document::set_copy_text`).
//! - Fences of math and pictures ([`Drawing`]): ```` ```math ```` fences, and
//!   ```` ```latex ```` / ```` ```tex ```` ones that read as math, typeset as
//!   display math; ```` ```tikz ```` fences, and LaTeX ones holding a
//!   `tikzpicture`, are drawn by [`stencil_tikz`] as SVG figures.
//! - Streaming ([`MarkdownView::streaming`]): a mermaid, math or TikZ fence the
//!   source ends inside is a code block, so a half-written diagram is not laid
//!   out on every append; it becomes a figure once its closing fence arrives or
//!   streaming stops.
//!
//! The read-only view ([`MarkdownView`]) builds every block but lays out only
//! what is near its clip viewport: each top-level block is a
//! `content-visibility: auto` box standing in by an estimated
//! `contain-intrinsic-height` until laid out (then by the height it had),
//! and a long code block's lines are grouped in `span.md-lines` boxes of
//! [`FENCE_GROUP`] lines, lazy the same way. Tables stay whole inside their
//! block. Source byte ranges stay authoritative for copy/find:
//! [`MarkdownHandle::source_element`] names the element drawing a byte, for
//! the host to `scroll_into_view` (which lays out its skipped ancestors),
//! [`MarkdownHandle::visible_source`] the bytes the clip viewport shows, and
//! [`MarkdownHandle::source_offset`] the byte a text position stands for
//! (a host copying a selection as its source, [`Built::origins`]).
//! Mapped editors ([`Builder::sink`]) build plain boxes.
//!
//! A host drawing its own document tree (the rich editor's node views)
//! builds single pieces the same way through the builder's piece methods:
//! [`Builder::math_block`], [`Builder::inline_math`], [`Builder::mermaid`],
//! [`Builder::svg`], [`Builder::drawing`], [`Builder::embed`],
//! [`Builder::image`], [`Builder::markup`], [`Builder::callout_icon`] and
//! [`Builder::icon`].
//!
//! With a [`Sink`] (an editor), the builder walks the parse's
//! [`SourceMap`] alongside the tree and records which element renders each
//! block and which DOM node renders each run, so positions map between the
//! DOM and the source.

mod i18n;

use std::{
	any::Any,
	borrow::Cow,
	cell::RefCell,
	fmt::{self, NumBuffer},
	ops::Range,
	rc::Rc,
	sync::Arc,
};

mod drawing;
mod embed;
mod estimate;
mod figure;
mod thinking;

use stencil_color::{Rgba, Rgba8};
use stencil_diagram_view::attach_fence;
use stencil_diff::layout;
use stencil_highlight::{self as highlight, Grammar};
use stencil_icons::{Icon, IconSet, language_color};
use stencil_kit::{Button, ButtonHandle, IconButton, Tabs, decorative_icon, lazy_box};
use stencil_markdown::{
	Align, Block, CalloutKind, Cell, Definitions, DiffFile, DiffLine, DiffLineKind,
	Document as MarkdownDocument, ImageSize, Inline, LengthUnit, ListItem, Options, Pane, Pill,
	RunKind, SourceMap, StepsPart, Tile, TreeNode, extra_digits,
	markup::{self, Element},
	plain,
};
use stencil_media::{Backdrop, Look, Svg};
use stencil_tex::{Paint, Style};
use stencil_ui::{
	Document, EventKind, Handle, ImageKey, InlineStyle, Key, NodeId, NodeKind, PaintCx, Painted,
	Plugin, RetainedComponent, SelectionSerializer, Sheet, SvgElement, Tag, TextPos,
	css::{Length, Property as P, Value},
	gfx,
	picture::Picture as SvgPicture,
	sheet,
};

pub use self::{
	drawing::Drawing,
	embed::{Embed, EmbedFence, is_embed, register_embed},
};

/// Markdown views beyond the theme's `.md` prose skin: math, h5/h6, breaks,
/// loose items, swatches, images, raw HTML, figures.
pub const SHEET: Sheet = sheet!("../styles/markdown.css");

/// The sheets of what Markdown views draw, in cascade order.
///
/// Diagrams
/// ([`stencil_diagram_view::SHEET`]), highlighted code
/// ([`stencil_highlight::SHEET`]), then [`SHEET`]. Apps add them after
/// `stencil_kit::install`, before their own.
pub const SHEETS: &[Sheet] = &[stencil_diagram_view::SHEET, highlight::SHEET, SHEET];

/// Markdown views as a [`Plugin`] (`#[app(plugins = [..])]`).
///
/// Registers the
/// capture settlers of the content markdown draws, code highlighting
/// ([`stencil_highlight::Highlight`]) then diagrams and figures
/// ([`stencil_diagram_view::install`]), and copies the app document's
/// selection as Markdown reads ([`MarkdownCopy`]).
pub struct Markdown;

impl Plugin for Markdown {
	fn register() {
		stencil_highlight::Highlight::register();
		stencil_diagram_view::install();
	}

	fn install(doc: &mut Document) {
		doc.set_selection_serializer(Some(Rc::new(MarkdownCopy)));
	}
}

/// Copies a document's selection as Markdown separates its blocks
/// ([`SelectionSerializer`]).
///
/// A blank line around each paragraph, heading,
/// quote, code block, table and list outside any list item (a nested list
/// goes on with its item), and a list item's `::before` as its marker (a
/// list styled `list-style: none` drawing its own, as omp's console does).
pub struct MarkdownCopy;

impl SelectionSerializer for MarkdownCopy {
	fn spaced(&self, doc: &Document, node: NodeId) -> bool {
		match doc.node(node).tag() {
			Some(
				Tag::P
				| Tag::H1
				| Tag::H2
				| Tag::H3
				| Tag::H4
				| Tag::Pre
				| Tag::Blockquote
				| Tag::Table,
			) => true,
			Some(Tag::Ul | Tag::Ol) => !doc
				.ancestors(node)
				.any(|a| doc.node(a).tag() == Some(Tag::Li)),
			_ => false,
		}
	}

	fn before_is_marker(&self, doc: &Document, before: NodeId) -> bool {
		doc.parent(before)
			.is_some_and(|li| doc.node(li).tag() == Some(Tag::Li))
	}

	/// A diff line's indentation and text, flex items apart, are one line,
	/// a blank one included; a side without a line (`.nil`) is none.
	fn one_line(&self, doc: &Document, node: NodeId) -> bool {
		doc.has_class(node, "md-dl") && !doc.has_class(node, "nil")
	}
}

/// Characters past which a table cell reads as prose ([`detail_columns`]).
const PROSE_CELL: usize = 160;

/// The columns a table with header `head` and body `rows` draws under each
/// row rather than beside it: those after the first holding a cell of over
/// [`PROSE_CELL`] characters, when two or more do (side by side they split
/// the width into slivers, every row as tall as its longest). `None` keeps
/// the grid, as for a table without a head to label the moved columns.
pub(crate) fn detail_columns(
	head: &[Vec<Inline<'_>>],
	rows: &[Vec<Cell<'_>>],
) -> Option<Vec<bool>> {
	if head.is_empty() {
		return None;
	}
	let columns = rows.iter().map(Vec::len).max()?;
	let prose: Vec<bool> = (0..columns)
		.map(|k| {
			k > 0
				&& rows
					.iter()
					.any(|row| row.get(k).is_some_and(|cell| cell.text_len() > PROSE_CELL))
		})
		.collect();
	(prose.iter().filter(|&&p| p).count() >= 2).then_some(prose)
}

/// Copy callback: receives the code block's text.
pub type OnCopy = Rc<dyn Fn(&mut Document, &str)>;

/// Open callback: receives the figure's mermaid index, source and `<figure>`.
pub type OnOpen = Rc<dyn Fn(&mut Document, usize, &str, NodeId)>;

/// Zoom callback: an SVG figure's drawing was clicked; receives its
/// `<figure>`, which [`stencil_diagram_view::figure::source_at`] and
/// [`stencil_diagram_view::figure::palette_at`] read.
pub type OnZoom = Rc<dyn Fn(&mut Document, NodeId)>;

/// Prose callback: appends a run of prose text to its parent element.
pub type OnProse = Rc<dyn Fn(&mut Document, NodeId, &str)>;

/// Code span callback: appends a code span's text to its `code` element.
pub type OnCodeSpan = Rc<dyn Fn(&mut Document, NodeId, &str)>;

/// Image callback: what the host has for an image source.
///
/// The source is as written in the markdown. It resolves relative paths and
/// decodes off the UI thread,
/// answering [`Picture::Loading`] until raster pixels are uploaded or an
/// SVG's retained commands are ready.
pub type OnImage = Rc<dyn Fn(&mut Document, &str) -> Answer>;

/// Image zoom callback: a drawn image was clicked, for the host to show it
/// large.
pub type OnImageZoom = Rc<dyn Fn(&mut Document, ImageZoom<'_>)>;

/// The image a click asked to show large ([`OnImageZoom`]).
#[derive(Clone, Copy, Debug)]
pub struct ImageZoom<'a> {
	/// Its source as written, which [`Hooks::on_image`] resolved.
	pub src:  &'a str,
	/// What it is called: its alt text, else its file name.
	pub name: &'a str,
}

/// Task callback: a task box asked to change state.
pub type OnTask = Rc<dyn Fn(&mut Document, TaskToggle)>;

/// Details callback: a README `<details>`' or a `:::details` fold's summary
/// toggled it (its `div.md-details`, open now).
pub type OnDetails = Rc<dyn Fn(&mut Document, NodeId, bool)>;

/// Typed actions emitted by [`MarkdownView`] controls and interactive nodes
/// via [`Document::emit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownAction {
	/// Copy button or a copyable code span ([`Hooks::copy_code`]) clicked
	/// with the copied text.
	Copy(String),
	/// Mermaid figure's Open button or drawing clicked.
	Open {
		/// Mermaid figure index.
		index:  usize,
		/// Mermaid source.
		source: String,
		/// The `<figure>` element.
		figure: NodeId,
	},
	/// Complete SVG figure's drawing clicked to zoom; holds its `<figure>`.
	Zoom(NodeId),
	/// Drawn image outside a link clicked to zoom.
	ImageZoom {
		/// Its source as written.
		src:  String,
		/// Its alt text, else file name.
		name: String,
	},
	/// Task box toggled.
	Task(TaskToggle),
	/// README `<details>` or `:::details` disclosure toggled.
	Details {
		/// The `div.md-details` node.
		node: NodeId,
		/// Whether it is open now.
		open: bool,
	},
	/// A tab of a tab group (`:::tabs`) chosen.
	Tab {
		/// The `div.md-tabs` node.
		group: NodeId,
		/// The chosen tab's position.
		index: usize,
	},
	/// A file location chip (`src/foo.ts:42`) clicked: its target, the
	/// path (against [`Hooks::cwd`]) and its line as `#L42` (`#L42C7`,
	/// `#L42-L50`).
	Goto(String),
	/// A commit chip (`` `f474651040` ``) clicked: the hash as written.
	Commit(String),
}

/// What the reader chose in a view's tab groups and folds, by their
/// position among the document's groups (folds), so a re-render of a
/// streamed source keeps it.
#[derive(Debug, Default)]
struct Picks {
	/// The chosen tab of each tab group.
	tabs:  Vec<Option<usize>>,
	/// Whether each fold was opened (closed) by the reader.
	folds: Vec<Option<bool>>,
	/// Whether each tree directory was opened (closed) by the reader.
	nodes: Vec<Option<bool>>,
}

/// [`Picks`] shared with the controls that change them.
type SharedPicks = Rc<RefCell<Picks>>;

/// Sets `slots[at]`, growing `slots` to hold it.
fn pick<T: Copy>(slots: &mut Vec<Option<T>>, at: usize, value: T) {
	if slots.len() <= at {
		slots.resize(at + 1, None);
	}
	slots[at] = Some(value);
}

/// The top-level blocks a spanning `<details>` folds, each with every
/// spanning details around it: hidden (`.md-shut`) while any is closed.
type Fold = Rc<RefCell<Vec<(NodeId, Vec<NodeId>)>>>;

/// An element a top-level HTML block left open ([`markup::Open`]), over
/// the top-level blocks up to its closing tag.
#[derive(Clone)]
struct Wrap {
	/// The alignment it sets.
	align: Option<Align>,
	/// A spanning details: its element and the blocks folding with it.
	fold:  Option<(NodeId, Fold)>,
}

/// Code callback: may mount its own view of a code block into the parent
/// (after the blocks before it) and return its element; `None` keeps the
/// static code block.
pub type OnCode = Rc<dyn Fn(&mut Document, &CodeBlock<'_>, NodeId) -> Option<NodeId>>;

/// How long a Copy button reads "Copied" (L3320).
const COPIED_MS: f64 = 1400.0;

/// Corner radius of a painted image, in px.
const IMAGE_RADIUS: f32 = 6.0;

/// Lines per lazy `span.md-lines` group of a long code block: a block of
/// more lines groups them.
pub const FENCE_GROUP: usize = 64;

/// A host's answer for an image.
///
/// Ready SVGs compare by shared identity, not by their document contents.
#[derive(Clone, Debug)]
pub enum Picture {
	/// Uploaded (the host owns `key` and releases it): shown at `size`, in
	/// CSS px, never wider than its column.
	Ready {
		/// The upload.
		key:  ImageKey,
		/// Natural size in CSS px.
		size: gfx::Size,
	},
	/// Retained SVG commands, shown at [`Svg::size`] in CSS px and
	/// fitted to the column without rasterizing at the device scale.
	Vector {
		/// Shared, parsed vector image; no host-owned upload to release.
		svg: Svg,
	},
	/// Waiting for a read to start or resume: keep a still chip and refresh it.
	Queued,
	/// Still loading: a placeholder holds `size` when known (no layout jump
	/// when it arrives), else a chip shows.
	Loading {
		/// Natural size in CSS px, when the header is read.
		size: Option<gfx::Size>,
	},
	/// Not available (missing file, undecodable, remote): the chip shows.
	Missing,
}

/// A host's answer for an image source ([`OnImage`]).
#[derive(Clone, Debug)]
pub struct Answer {
	/// What it shows.
	pub picture: Picture,
	/// The host's claim on it, kept while the image's element shows or waits
	/// for it: a host that frees images no element shows answers with one.
	pub hold:    Option<Hold>,
}

impl From<Picture> for Answer {
	fn from(picture: Picture) -> Self {
		Self { picture, hold: None }
	}
}

/// A host's claim on an image ([`Answer::hold`]): what it keeps alive lives
/// while any clone of the claim does.
#[derive(Clone)]
pub struct Hold(Rc<dyn Any>);

impl Hold {
	/// A claim keeping `owner` alive, counted in its strong count.
	pub fn new<T: Any>(owner: Rc<T>) -> Self {
		Self(owner)
	}

	/// The host's owner of the picture actually drawn at `frame`, for
	/// context actions that need the original without resolving its URL again.
	pub fn owner_at<T: Any>(doc: &Document, frame: NodeId) -> Option<Rc<T>> {
		let paint = doc.painted::<FramePaint>(frame)?;
		Rc::clone(&paint.hold.as_ref()?.0).downcast().ok()
	}
}

impl fmt::Debug for Hold {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("Hold")
	}
}

impl PartialEq for Picture {
	fn eq(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Ready { key: a, size: sa }, Self::Ready { key: b, size: sb }) => a == b && sa == sb,
			(Self::Vector { svg: a }, Self::Vector { svg: b }) => a.ptr_eq(b),
			(Self::Loading { size: a }, Self::Loading { size: b }) => a == b,
			(Self::Queued, Self::Queued) | (Self::Missing, Self::Missing) => true,
			_ => false,
		}
	}
}

/// A task box's request to change state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskToggle {
	/// The box element.
	pub el:      NodeId,
	/// The task's position among the task items of the build, in order.
	pub index:   u32,
	/// The item's [`stencil_markdown::BlockSpan`] index, with a [`Sink`].
	pub block:   Option<u32>,
	/// The requested state (the box's current state flipped).
	pub checked: bool,
}

/// A code block offered to [`Hooks::on_code`].
#[derive(Clone, Copy, Debug)]
pub struct CodeBlock<'b> {
	/// Its [`stencil_markdown::BlockSpan`] index, with a [`Sink`].
	pub block: Option<u32>,
	/// The fence language as written (empty for none).
	pub lang:  &'b str,
	/// The code.
	pub text:  &'b str,
}

/// A code block kit drew itself (not [`Hooks::on_code`]), recorded with
/// [`Hooks::fences`]: the host may add controls to its head and content
/// under its code (tern-surface's Run).
#[derive(Clone, Debug)]
pub struct Fence {
	/// Its position among the source's code blocks, from 0: the same in
	/// every render of the source, whatever a window mounts.
	pub index: u32,
	/// `div.code`.
	pub card:  NodeId,
	/// `div.code-head`: the language label, then Copy.
	pub head:  NodeId,
	/// The Copy button.
	pub copy:  NodeId,
	/// The fence language, lowercased (empty for none).
	pub lang:  String,
	/// The source holding the code (shared with the Copy button).
	text:      Arc<str>,
	/// The code's bytes in `text`.
	range:     Range<usize>,
}

impl Fence {
	/// The code.
	pub fn code(&self) -> &str {
		&self.text[self.range.clone()]
	}
}

/// The host's callbacks for a render.
#[derive(Clone, Default)]
pub struct Hooks {
	/// Copy button clicked (receives the code).
	pub on_copy:       Option<OnCopy>,
	/// Mermaid figure's Open button or drawing clicked (no button without
	/// it).
	pub on_open:       Option<OnOpen>,
	/// A complete SVG figure's drawing clicked, to show it large (without it
	/// the drawing takes no click).
	pub on_zoom:       Option<OnZoom>,
	/// Draws prose text in place of a plain text node (ignored with a
	/// [`Sink`], whose runs map to plain text nodes).
	pub on_prose:      Option<OnProse>,
	/// Draws a code span's text in place of a plain text node (ignored
	/// with a [`Sink`], as [`Hooks::on_prose`]).
	pub on_code_span:  Option<OnCodeSpan>,
	/// Resolves images (without it every image shows its chip).
	pub on_image:      Option<OnImage>,
	/// A drawn image outside a link clicked, to show it large (without it
	/// images take no click).
	pub on_image_zoom: Option<OnImageZoom>,
	/// Task box toggled (with it the boxes are toggles).
	pub on_task:       Option<OnTask>,
	/// A README `<details>`' summary toggled it: its element
	/// (`div.md-details`) and whether it is open now.
	pub on_details:    Option<OnDetails>,
	/// Mounts a code block's view instead of the static one.
	pub on_code:       Option<OnCode>,
	/// Records the code blocks kit draws itself, for a host adding its own
	/// controls to them ([`MarkdownHandle::take_fences`]).
	pub fences:        bool,
	/// Complete figures get a Source toggle showing their fence's code in
	/// place of the drawing and a Copy button ([`Builder::figure_tools`]);
	/// their tools, Open too, are titled with their words, so a host's sheet
	/// may draw them as their icons.
	pub sources:       bool,
	/// Code blocks' language and Copy are icons (Copy a check once copied),
	/// their words their tooltips and accessible names, for a compact head
	/// ([`MarkdownView::code_icons`]). A language without an icon keeps its
	/// word.
	pub code_icons:    bool,
	/// A plain click on a code span copies its text through
	/// [`Self::on_copy`] ([`MarkdownView::copy_code`]).
	pub copy_code:     bool,
	/// The directory relative file location chips resolve against (the
	/// session's working directory).
	pub cwd:           Option<Rc<str>>,
	/// A file location chip clicked ([`MarkdownAction::Goto`]'s target).
	pub on_goto:       Option<OnGoto>,
	/// A commit chip clicked ([`MarkdownAction::Commit`]'s hash).
	pub on_commit:     Option<OnCommit>,
	/// Let each diff file switch layouts in place
	/// ([`MarkdownView::diff_layout_toggle`]).
	pub diff_tools:    bool,
}

/// File location callback: a chip clicked, with its target.
pub type OnGoto = Rc<dyn Fn(&mut Document, &str)>;

/// Commit callback: a commit chip clicked, with its hash.
pub type OnCommit = Rc<dyn Fn(&mut Document, &str)>;

fn opt_rc_eq<T: ?Sized>(a: &Option<Rc<T>>, b: &Option<Rc<T>>) -> bool {
	match (a, b) {
		(None, None) => true,
		(Some(a), Some(b)) => Rc::ptr_eq(a, b),
		_ => false,
	}
}

fn hooks_eq(a: &Hooks, b: &Hooks) -> bool {
	opt_rc_eq(&a.on_copy, &b.on_copy)
		&& opt_rc_eq(&a.on_open, &b.on_open)
		&& opt_rc_eq(&a.on_zoom, &b.on_zoom)
		&& opt_rc_eq(&a.on_prose, &b.on_prose)
		&& opt_rc_eq(&a.on_code_span, &b.on_code_span)
		&& opt_rc_eq(&a.on_image, &b.on_image)
		&& opt_rc_eq(&a.on_image_zoom, &b.on_image_zoom)
		&& opt_rc_eq(&a.on_task, &b.on_task)
		&& opt_rc_eq(&a.on_details, &b.on_details)
		&& opt_rc_eq(&a.on_code, &b.on_code)
		&& a.fences == b.fences
		&& a.sources == b.sources
		&& a.code_icons == b.code_icons
		&& a.copy_code == b.copy_code
		&& a.cwd == b.cwd
		&& opt_rc_eq(&a.on_goto, &b.on_goto)
		&& opt_rc_eq(&a.on_commit, &b.on_commit)
		&& a.diff_tools == b.diff_tools
}

/// Where a mapped render records its DOM (see [`Builder::sink`]).
pub struct Sink<'m> {
	/// The parsed source (runs index it).
	pub src:    &'m str,
	/// The parse's source map.
	pub map:    &'m SourceMap,
	/// Per run drawn: `(node, run, at)`. A text run is drawn by a text node,
	/// starting `at` bytes into its text (several runs may share a node); an
	/// atom or hard break by its element, `at` 0. Markers are not drawn.
	pub runs:   &'m mut Vec<(NodeId, u32, u32)>,
	/// Per block: `(element, block)` — its outermost element (a tight item's
	/// leading paragraph: the item's `span.li-t`).
	pub blocks: &'m mut Vec<(NodeId, u32)>,
}

/// What a build produced beyond the DOM.
#[derive(Default)]
pub struct Built {
	/// Top-level headings as `(slug, element)`.
	pub headings:    Vec<(String, NodeId)>,
	/// The mermaid figures, in source order.
	pub figures:     Vec<Figure>,
	/// Images still waiting for the host.
	pub images:      Images,
	/// A mermaid fence the source leaves open was drawn as code.
	pub held:        bool,
	/// Code lines, list items and table rows drawn from the source backing,
	/// by the bytes of their source text (rows nested in a row before it),
	/// for precise read-only find/reveal glyph scoping.
	pub source_rows: Vec<(Range<usize>, NodeId)>,
	/// Top-level blocks drawn from the source backing: the bytes of the
	/// source text each draws, and its element.
	pub sections:    Vec<(Range<usize>, NodeId)>,
	/// The code blocks drawn, with [`Hooks::fences`].
	pub fences:      Vec<Fence>,
	/// Where the text drawn from the source backing comes from in it.
	pub origins:     Origins,
}

/// Where the nodes a build drew from its source backing come from in it,
/// for a selection in them to map back to the source
/// ([`MarkdownHandle::source_offset`]).
#[derive(Clone, Debug, Default)]
pub struct Origins {
	/// The nodes drawing each piece, piece after piece.
	roots:  Vec<NodeId>,
	/// The pieces, in drawing order.
	pieces: Vec<Piece>,
}

/// Source bytes and the nodes drawing them ([`Origins`]).
#[derive(Clone, Debug)]
struct Piece {
	/// The nodes, in tree order: indices into [`Origins::roots`].
	roots: Range<u32>,
	/// The source bytes.
	src:   Range<usize>,
	/// The nodes' text is the bytes as written: a position in it maps to
	/// the byte there. Otherwise (an image, a formula, a diagram) a
	/// selection end in them takes all of the bytes.
	exact: bool,
}

impl Origins {
	/// Records `roots` as drawing source bytes `src`.
	fn push(&mut self, roots: &[NodeId], src: Range<usize>, exact: bool) {
		if roots.is_empty() {
			return;
		}
		let start = u32::try_from(self.roots.len()).unwrap_or(u32::MAX);
		self.roots.extend_from_slice(roots);
		let end = u32::try_from(self.roots.len()).unwrap_or(u32::MAX);
		self.pieces.push(Piece { roots: start..end, src, exact });
	}

	/// Forgets every piece from the `pieces`th on.
	fn truncate(&mut self, pieces: usize) {
		if let Some(piece) = self.pieces.get(pieces) {
			self.roots.truncate(piece.roots.start as usize);
			self.pieces.truncate(pieces);
		}
	}

	/// Appends a later build's pieces.
	fn extend(&mut self, later: Self) {
		let base = u32::try_from(self.roots.len()).unwrap_or(u32::MAX);
		self.roots.extend(later.roots);
		self.pieces.extend(
			later.pieces.into_iter().map(|piece| Piece {
				roots: piece.roots.start + base..piece.roots.end + base,
				..piece
			}),
		);
	}

	/// The innermost piece one of whose nodes is in `chain` (inclusive
	/// ancestors of a node, innermost first), with the nodes of the piece
	/// before that one and that one.
	fn innermost(&self, chain: &[NodeId]) -> Option<(&Piece, &[NodeId], NodeId)> {
		self
			.pieces
			.iter()
			.filter_map(|piece| {
				let roots = &self.roots[piece.roots.start as usize..piece.roots.end as usize];
				roots.iter().enumerate().find_map(|(i, root)| {
					let depth = chain.iter().position(|n| n == root)?;
					Some((depth, piece, &roots[..i], *root))
				})
			})
			.min_by_key(|&(depth, ..)| depth)
			.map(|(_, piece, before, root)| (piece, before, root))
	}
}

/// The length of the text `root`'s subtree draws (generated content aside)
/// up to text position `pos` in it, or all of it when `pos` is not in it.
fn text_until(doc: &Document, root: NodeId, pos: Option<TextPos>) -> usize {
	let mut len = 0;
	let mut stack = vec![root];
	while let Some(node) = stack.pop() {
		let n = doc.node(node);
		if n.pseudo.is_some() {
			continue;
		}
		match &n.kind {
			NodeKind::Text(text) => {
				if let Some(pos) = pos.filter(|pos| pos.node == node) {
					return len + pos.offset.min(text.len());
				}
				len += text.len();
			},
			NodeKind::Element(_) => stack.extend(n.children.iter().rev()),
		}
	}
	len
}

/// The text position `at` bytes into the text `root`'s subtree draws
/// (generated content aside), the inverse of [`text_until`]: in the text
/// node ending there when `end`, else in the one starting there; at the
/// end of the last when `at` is all of it. `None` past its text.
fn text_at(doc: &Document, root: NodeId, mut at: usize, end: bool) -> Option<TextPos> {
	let mut last = None;
	let mut stack = vec![root];
	while let Some(node) = stack.pop() {
		let n = doc.node(node);
		if n.pseudo.is_some() {
			continue;
		}
		match &n.kind {
			NodeKind::Text(text) => {
				if at < text.len() || (end && at == text.len()) {
					return Some(TextPos::new(doc, node, at));
				}
				at -= text.len();
				last = Some((node, text.len()));
			},
			NodeKind::Element(_) => stack.extend(n.children.iter().rev()),
		}
	}
	last
		.filter(|_| at == 0)
		.map(|(node, len)| TextPos::new(doc, node, len))
}

#[derive(Clone, Default)]
struct RenderState {
	/// The README HTML elements earlier blocks left open
	/// ([`Builder::wraps`]).
	wraps:    Vec<Wrap>,
	/// Tab groups, folds and tree directories before the block
	/// ([`Builder::groups`]).
	groups:   usize,
	folds:    usize,
	dirs:     usize,
	headings: usize,
	figures:  usize,
	rows:     usize,
	pieces:   usize,
	code:     usize,
	task:     u32,
	fence:    u32,
	figure:   usize,
	mermaid:  usize,
	scan:     usize,
	held:     bool,
}

/// Adds the earlier document's mermaid count to chunk-local indices.
fn offset_mermaids(blocks: &mut [Block<'_>], offset: usize) {
	for block in blocks {
		match block {
			Block::Mermaid { index, .. } => *index += offset,
			Block::List { items, .. } => {
				for item in items {
					offset_mermaids(&mut item.blocks, offset);
				}
			},
			// Quotes and callouts number their own mermaids independently.
			_ => {},
		}
	}
}

fn count_mermaids(blocks: &[Block<'_>]) -> usize {
	blocks
		.iter()
		.map(|block| match block {
			Block::Mermaid { .. } => 1,
			Block::List { items, .. } => items.iter().map(|item| count_mermaids(&item.blocks)).sum(),
			_ => 0,
		})
		.sum()
}

/// A drawn mermaid figure.
#[derive(Clone, Debug)]
pub struct Figure {
	/// Its `figure.mfig`.
	pub el:     NodeId,
	/// The mermaid source it draws.
	pub source: Arc<str>,
}

/// One image element and what it shows.
struct Slot {
	/// The `span.md-img`.
	el:    NodeId,
	/// Its source as written.
	src:   Rc<str>,
	/// Its alt text (the chip's label).
	alt:   Rc<str>,
	/// The size its `<img>` tag asks for.
	size:  ImageSize,
	/// The painted frame, once one is mounted.
	frame: Option<NodeId>,
	/// The host's claim on the image while it loads.
	hold:  Option<Hold>,
}

/// The images of a build still waiting for their host.
#[derive(Default)]
pub struct Images(Vec<Slot>);

impl Images {
	/// Whether none is waiting.
	pub const fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// How many are waiting.
	pub const fn len(&self) -> usize {
		self.0.len()
	}

	/// Asks the host again for every waiting image (after it reported a
	/// decode landing) and updates those that changed in place; element ids
	/// stay. Images whose element was removed are forgotten.
	pub fn refresh(&mut self, doc: &mut Document, hooks: &Hooks) {
		let Some(on_image) = &hooks.on_image else {
			return;
		};
		self.0.retain_mut(|slot| {
			if !doc.contains(slot.el) {
				return false;
			}
			let answer = on_image(doc, &slot.src);
			show(doc, slot, answer)
		});
	}
}

impl Slot {
	/// An empty slot `el` for `src`, its chip labeled `alt`, sized as `size`
	/// asks.
	fn new(el: NodeId, src: Rc<str>, alt: &str, size: ImageSize) -> Self {
		Self { el, src, alt: Rc::from(alt), size, frame: None, hold: None }
	}
}

/// Fills `slot` with what `hooks` has for its source; returns it while the
/// host still loads it, for [`Images::refresh`].
fn fill(doc: &mut Document, hooks: &Hooks, mut slot: Slot) -> Option<Slot> {
	let answer = match &hooks.on_image {
		Some(f) => f(doc, &slot.src),
		None => Picture::Missing.into(),
	};
	show(doc, &mut slot, answer).then_some(slot)
}

/// A lone image as Markdown draws `![name](src)`: `span.md-img[role=img]`
/// appended to `parent` (a `.md` ancestor styles it), at its natural size,
/// filled through `hooks`' [`Hooks::on_image`] (its chip without one). The
/// [`Images`] returned keep it while it loads, for [`Images::refresh`].
/// Surface hover cards preview a linked picture with it.
pub fn image(doc: &mut Document, parent: NodeId, name: &str, src: &str, hooks: &Hooks) -> Images {
	let el = doc.create(Tag::Span);
	doc.add_class(el, "md-img");
	doc.set_attr(el, "role", "img");
	doc.set_attr(el, "aria-label", name.to_owned());
	doc.append(parent, el);
	let slot = Slot::new(el, Rc::from(src), name, ImageSize::default());
	Images(fill(doc, hooks, slot).into_iter().collect())
}

/// Reconciled children inside an image slot (`span.md-img`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ImageChild {
	ChipIcon,
	ChipLabel,
	Frame,
}

/// Shows `answer`'s picture in an image slot, keeping its hold: in the slot
/// while it waits, in the frame's paint once drawn. Returns whether to refresh
/// it.
fn show(doc: &mut Document, slot: &mut Slot, answer: Answer) -> bool {
	let Answer { picture, hold } = answer;
	let size = match &picture {
		Picture::Ready { size, .. } | Picture::Loading { size: Some(size) } => Some(*size),
		Picture::Vector { svg } => Some(svg.size()),
		Picture::Loading { size: None } | Picture::Queued | Picture::Missing => None,
	};
	let loading = matches!(picture, Picture::Loading { .. });
	let pending = loading || picture == Picture::Queued;
	let (waiting, drawn) = if pending { (hold, None) } else { (None, hold) };
	slot.hold = waiting;
	doc.toggle_class(slot.el, "loading", loading);
	doc.toggle_class(slot.el, "missing", picture == Picture::Missing);
	let Some(size) = size else {
		if slot.frame.take().is_some() || doc.children(slot.el).is_empty() {
			doc.toggle_class(slot.el, "framed", false);
			doc.set_style(slot.el, InlineStyle::new());
			let alt = &slot.alt;
			doc.reconcile_children(
				slot.el,
				[(slot.el, ImageChild::ChipIcon, ()), (slot.el, ImageChild::ChipLabel, ())],
				|doc, parent, key, ()| match key {
					ImageChild::ChipIcon => {
						let svg = decorative_icon(doc, Icon::Image, parent);
						doc.add_class(svg, "ico");
						svg
					},
					ImageChild::ChipLabel => {
						let label = doc.create(Tag::Span);
						doc.add_class(label, "md-img-alt");
						doc.append_text(label, alt);
						doc.append(parent, label);
						label
					},
					ImageChild::Frame => unreachable!(),
				},
				|doc, node, key, ()| {
					if matches!(key, ImageChild::ChipLabel) {
						doc.set_text(node, alt);
					}
				},
			);
		}
		return pending;
	};
	if slot.frame.is_none() {
		let frame = std::cell::Cell::new(None);
		doc.toggle_class(slot.el, "framed", true);
		let slot_size = slot.size;
		let slot_el = slot.el;
		doc.reconcile_children(
			slot.el,
			[(slot.el, ImageChild::Frame, ())],
			|doc, parent, _, ()| {
				// An `img` is replaced content: its intrinsic size keeps the ratio
				// as the column narrows it.
				let img = doc.create(Tag::Img);
				doc.add_class(img, "md-img-frame");
				doc.set_attr(img, "aria-hidden", "true");
				doc.append(parent, img);
				if !slot_size.is_natural() {
					let (el_style, frame_style) = size_styles(slot_size);
					doc.set_style(slot_el, el_style);
					doc.set_style(img, frame_style);
				}
				frame.set(Some(img));
				img
			},
			|_, node, _, ()| frame.set(Some(node)),
		);
		slot.frame = frame.into_inner();
	}
	let Some(frame) = slot.frame else {
		return pending;
	};
	doc.set_intrinsic(frame, Some(size));
	// A requested size may give the frame another ratio: the picture fits
	// inside it.
	let fit = (!slot.size.is_natural()).then_some(size);
	plate(doc, frame, match &picture {
		Picture::Vector { svg } => Some(svg),
		_ => None,
	});
	match picture {
		Picture::Ready { key, .. } => {
			doc.set_painted(frame, FramePaint { art: Art::Raster(key), fit, hold: drawn });
		},
		Picture::Vector { svg } => {
			doc.set_painted(frame, FramePaint { art: Art::Vector(svg), fit, hold: drawn });
		},
		Picture::Loading { .. } | Picture::Queued | Picture::Missing => doc.clear_painted(frame),
	}
	pending
}

/// The vector image a frame shows while it is measured ([`plate`]).
struct Measuring(Svg);

/// Stands image frame `frame` showing `svg` on the plate it reads on,
/// measuring it at the next paint when nothing measured it yet; no `svg` (a
/// raster, a placeholder) takes the plate away. `markdown.css` paints a plate
/// only in the appearance that would hide the picture.
fn plate(doc: &mut Document, frame: NodeId, svg: Option<&Svg>) {
	if let (Some(svg), Some(Measuring(measuring))) = (svg, doc.state::<Measuring>(frame))
		&& svg.ptr_eq(measuring)
	{
		return;
	}
	doc.take_state::<Measuring>(frame);
	let backdrop = svg.and_then(Backdrop::measured);
	mark_plate(doc, frame, backdrop);
	let Some(svg) = svg.filter(|_| backdrop.is_none()) else {
		return;
	};
	let scale = Backdrop::measure_scale(svg);
	let Some(picture) = SvgPicture::at_scale(svg.clone(), scale) else {
		return;
	};
	doc.set_state(frame, Measuring(svg.clone()));
	let svg = svg.clone();
	doc.picture_for(frame, picture, move |doc, pixels| {
		if !doc
			.state::<Measuring>(frame)
			.is_some_and(|Measuring(measuring)| measuring.ptr_eq(&svg))
		{
			return;
		}
		doc.take_state::<Measuring>(frame);
		let backdrop = pixels.map(|pixels| Backdrop::of_svg(&svg, &pixels, scale));
		mark_plate(doc, frame, backdrop);
	});
}

/// Classes image frame `frame` by the solid ground its picture reads on, if
/// any.
fn mark_plate(doc: &mut Document, frame: NodeId, backdrop: Option<Backdrop>) {
	doc.toggle_class(frame, "md-plate-light", backdrop == Some(Backdrop::Light));
	doc.toggle_class(frame, "md-plate-dark", backdrop == Some(Backdrop::Dark));
}

/// The inline styles of an image slot (`span.md-img`) and its frame for
/// the size an `<img>` tag asks for: the width on the slot (a percent is of
/// the column), the frame filling it; the height on the frame; the other
/// axis follows the picture's ratio, and the picture is fitted inside the
/// frame (`object-fit: contain`) as `max-width` or both lengths may give it
/// another ratio.
fn size_styles(size: ImageSize) -> (InlineStyle, InlineStyle) {
	let mut el = InlineStyle::new();
	let mut frame = InlineStyle::new().with_text(P::ObjectFit, "contain");
	if let Some(width) = size.width {
		el = el.with(P::Width, Value::Length(css_length(width, false)));
		frame = frame.with(P::Width, Value::Length(Length::Percent(100.0)));
	}
	if let Some(height) = size.height {
		frame = frame.with(P::Height, Value::Length(css_length(height, true)));
	}
	(el, frame)
}

/// The CSS length of an `<img>` tag's `len`: a percent `height` is of the
/// window's height (`vh`), as a column has no height to take one of.
const fn css_length(len: stencil_markdown::Length, height: bool) -> Length {
	let v = len.value;
	match len.unit {
		LengthUnit::Px => Length::Px(v),
		LengthUnit::Percent if height => Length::Vh(v),
		LengthUnit::Percent => Length::Percent(v),
		LengthUnit::Vw => Length::Vw(v),
		LengthUnit::Vh => Length::Vh(v),
		LengthUnit::Ch => Length::Ch(v),
		LengthUnit::Em => Length::Em(v),
	}
}

/// An image slot frame's content, drawn over its content box with rounded
/// corners (inside the border box, so the default ink holds).
struct FramePaint {
	/// What it draws.
	art:  Art,
	/// The picture's natural size when it is fitted inside the frame
	/// (`object-fit: contain`) instead of filling it.
	fit:  Option<gfx::Size>,
	/// The host's claim on what it draws.
	hold: Option<Hold>,
}

/// What an image slot frame draws.
enum Art {
	/// An upload the host owns.
	Raster(ImageKey),
	/// A parsed vector image.
	Vector(Svg),
}

impl Painted for FramePaint {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let radii = gfx::Radii::all(IMAGE_RADIUS * cx.style.zoom());
		let rect = self
			.fit
			.map_or(cx.content, |natural| cx.object_rect(natural))
			.raw();
		match &self.art {
			Art::Raster(key) => {
				if let Some(image) = cx.image(*key) {
					cx.scene.image(rect, radii, image, 1.0, cx.image_sampling());
				}
			},
			Art::Vector(svg) => {
				cx.scene.push_clip(rect, radii);
				svg.drawing().draw(cx.scene, rect, &Look::default());
				cx.scene.pop_clip();
			},
		}
	}
}

/// Appends a native typeset formula (or the readable source of a rejected
/// formula). Returns the drawn SVG and its depth in em for inline baseline
/// alignment.
pub fn mount_formula(
	doc: &mut Document,
	host: NodeId,
	tex: &str,
	style: Style,
) -> Option<(NodeId, f32)> {
	doc.set_attr(host, "data-tex", tex.to_owned());
	let math = match stencil_tex::render(tex, style) {
		Ok(math) => math,
		Err(err) => {
			let code = doc.create(Tag::Code);
			doc.add_class(code, "math-err");
			doc.set_attr(code, "title", err.to_string());
			doc.set_text(code, tex);
			doc.append(host, code);
			return None;
		},
	};
	let total = math.height + math.depth;
	let svg = doc.create(Tag::Svg);
	doc.append(host, svg);
	doc.set_attr(svg, "viewBox", format!("0 {} {} {total}", -math.height, math.width));
	doc.set_style(
		svg,
		InlineStyle::new()
			.with(P::Width, Length::Em(math.width))
			.with(P::Height, Length::Em(total)),
	);
	doc.set_attr(svg, "role", "img");
	doc.set_attr(svg, "aria-label", tex.to_owned());
	let fence = if matches!(style, Style::Display) {
		"$$"
	} else {
		"$"
	};
	doc.set_copy_text(svg, Some(format!("{fence}{tex}{fence}").into()));
	for shape in math.shapes {
		let path = doc.create(Tag::SvgElement(SvgElement::Path));
		doc.set_attr(path, "d", shape.d);
		let color = shape
			.color
			.map_or_else(|| "currentColor".to_owned(), |c| c.to_string());
		match shape.paint {
			Paint::Fill => doc.set_attr(path, "fill", color),
			Paint::Stroke(width) => {
				doc.set_attr(path, "fill", "none");
				doc.set_attr(path, "stroke", color);
				doc.set_attr(path, "stroke-width", width.to_string());
			},
		}
		doc.append(svg, path);
	}
	Some((svg, math.depth))
}

/// A rendered markdown document: `<div class="md">…</div>`.
#[derive(Clone, Default)]
pub struct MarkdownView {
	/// Markdown source.
	source:    String,
	/// Parse options.
	opts:      Options,
	/// Host callbacks.
	hooks:     Hooks,
	/// The source is still arriving.
	streaming: bool,
	/// The whole document's definitions (the source is a chunk of it).
	defs:      Rc<Definitions>,
}

impl MarkdownView {
	/// Sets the markdown source.
	#[must_use]
	pub fn source(mut self, source: impl Into<String>) -> Self {
		self.source = source.into();
		self
	}

	/// Replaces all parse options for the document and its chunks, including
	/// [`Options::skip_title`]. Call [`Self::skip_title`] afterwards to override
	/// it.
	#[must_use]
	pub const fn options(mut self, opts: Options) -> Self {
		self.opts = opts;
		self
	}

	/// Drops a leading `# ` title (`renderMarkdown(src, { skipTitle })`).
	#[must_use]
	pub const fn skip_title(mut self, skip_title: bool) -> Self {
		self.opts.skip_title = skip_title;
		self
	}

	/// Sets the Copy callback (receives the code block's text).
	#[must_use]
	pub fn on_copy(mut self, f: impl Fn(&mut Document, &str) + 'static) -> Self {
		self.hooks.on_copy = Some(Rc::new(f));
		self
	}

	/// Sets the Open callback (receives the mermaid index, source and the
	/// `<figure>`); the figures have an Open button only with one.
	#[must_use]
	pub fn on_open(mut self, f: impl Fn(&mut Document, usize, &str, NodeId) + 'static) -> Self {
		self.hooks.on_open = Some(Rc::new(f));
		self
	}

	/// Sets the callback a click on a complete SVG figure's drawing calls
	/// with its `<figure>` ([`OnZoom`]), for the host to show it large.
	#[must_use]
	pub fn on_zoom(mut self, f: impl Fn(&mut Document, NodeId) + 'static) -> Self {
		self.hooks.on_zoom = Some(Rc::new(f));
		self
	}

	/// Draws prose text (paragraphs, headings, list items, emphasis and link
	/// text; not code, math or raw HTML) through `f`, which appends it to the
	/// given element: tern-surface styles omp's inline tokens and Nerd
	/// icons this way.
	#[must_use]
	pub fn on_prose(mut self, f: impl Fn(&mut Document, NodeId, &str) + 'static) -> Self {
		self.hooks.on_prose = Some(Rc::new(f));
		self
	}

	/// Draws code span text through `f`, which appends it to the span's
	/// `code` element (after a color chip): tern-surface turns file
	/// paths into links this way.
	#[must_use]
	pub fn on_code_span(mut self, f: impl Fn(&mut Document, NodeId, &str) + 'static) -> Self {
		self.hooks.on_code_span = Some(Rc::new(f));
		self
	}

	/// Resolves images through `f` (see [`OnImage`]); the handle's
	/// [`MarkdownHandle::refresh_images`] shows those that arrive later.
	#[must_use]
	pub fn on_image(mut self, f: impl Fn(&mut Document, &str) -> Answer + 'static) -> Self {
		self.hooks.on_image = Some(Rc::new(f));
		self
	}

	/// Sets the callback a click on a drawn image outside a link calls
	/// ([`OnImageZoom`]), for the host to show it large.
	#[must_use]
	pub fn on_image_zoom(mut self, f: impl Fn(&mut Document, ImageZoom<'_>) + 'static) -> Self {
		self.hooks.on_image_zoom = Some(Rc::new(f));
		self
	}

	/// Makes task boxes toggles reporting to `f`.
	#[must_use]
	pub fn on_task(mut self, f: impl Fn(&mut Document, TaskToggle) + 'static) -> Self {
		self.hooks.on_task = Some(Rc::new(f));
		self
	}

	/// Resolves reference links against the whole document's definitions
	/// too (the source is one chunk of it).
	#[must_use]
	pub fn definitions(mut self, defs: Rc<Definitions>) -> Self {
		self.defs = defs;
		self
	}

	/// Marks the source as still arriving: a mermaid fence it ends inside
	/// renders as a `mermaid` code block instead of a figure.
	#[must_use]
	pub const fn streaming(mut self, streaming: bool) -> Self {
		self.streaming = streaming;
		self
	}

	/// Records the code blocks each render draws ([`Hooks::fences`]), for
	/// [`MarkdownHandle::take_fences`].
	#[must_use]
	pub const fn fences(mut self, fences: bool) -> Self {
		self.hooks.fences = fences;
		self
	}

	/// Gives complete SVG, embed (3D) and mermaid figures a Source toggle and a
	/// Copy button ([`Hooks::sources`]).
	#[must_use]
	pub const fn sources(mut self, sources: bool) -> Self {
		self.hooks.sources = sources;
		self
	}

	/// Draws code blocks' language and Copy as icons ([`Hooks::code_icons`]).
	#[must_use]
	pub const fn code_icons(mut self, icons: bool) -> Self {
		self.hooks.code_icons = icons;
		self
	}

	/// Lets a plain click on a code span outside a link copy its text
	/// ([`Hooks::copy_code`]): a click that selected nothing, with no
	/// modifier, so a drag still selects and a double click still selects
	/// the span's text.
	#[must_use]
	pub const fn copy_code(mut self, copy: bool) -> Self {
		self.hooks.copy_code = copy;
		self
	}

	/// Resolves relative file location chips against `cwd` ([`Hooks::cwd`]).
	#[must_use]
	pub fn cwd(mut self, cwd: Option<&str>) -> Self {
		self.hooks.cwd = cwd.map(Rc::from);
		self
	}

	/// Gives each file in a diff fence a layout toggle when side by side fits.
	#[must_use]
	pub const fn diff_layout_toggle(mut self, enabled: bool) -> Self {
		self.hooks.diff_tools = enabled;
		self
	}

	/// Tells `f` the target of a file location chip clicked
	/// ([`Hooks::on_goto`]).
	#[must_use]
	pub fn on_goto(mut self, f: impl Fn(&mut Document, &str) + 'static) -> Self {
		self.hooks.on_goto = Some(Rc::new(f));
		self
	}

	/// Tells `f` the hash of a commit chip clicked ([`Hooks::on_commit`]).
	#[must_use]
	pub fn on_commit(mut self, f: impl Fn(&mut Document, &str) + 'static) -> Self {
		self.hooks.on_commit = Some(Rc::new(f));
		self
	}

	/// Mounts the markdown view under `parent` and returns its handle.
	pub fn mount(self, doc: &mut Document, parent: NodeId) -> MarkdownHandle {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "md");
		doc.append(parent, root);
		let mut handle = MarkdownHandle {
			root,
			headings: Vec::new(),
			figures: Vec::new(),
			highlights: Vec::new(),
			images: Images::default(),
			opts: self.opts,
			hooks: self.hooks,
			streaming: self.streaming,
			held: false,
			defs: self.defs,
			source: self.source,
			settled: 0,
			open_start: 0,
			open_blocks: None,
			marked: false,
			source_defs: Definitions::default(),
			dirty: false,
			states: Vec::new(),
			source_rows: Vec::new(),
			origins: Origins::default(),
			sections: Vec::new(),
			fences: Vec::new(),
			block_keys: Vec::new(),
			next_key: 0,
			picks: SharedPicks::default(),
		};
		handle.render(doc);
		handle
	}
}

/// A mounted [`MarkdownView`].
pub struct MarkdownHandle {
	/// The `.md` container.
	pub root:     NodeId,
	/// Top-level headings as `(slug, element)`; the element's `id` is
	/// `h-{slug}` (the outline is the `h2` subset).
	pub headings: Vec<(String, NodeId)>,
	/// The mermaid figures, in source order.
	pub figures:  Vec<Figure>,
	/// Code highlights retained across source updates, in fence order.
	highlights:   Vec<highlight::Fill>,
	/// Images still waiting for the host.
	images:       Images,
	/// Parse options of the current source.
	opts:         Options,
	/// Host callbacks.
	hooks:        Hooks,
	/// The source is still arriving.
	streaming:    bool,
	/// The last render drew an open mermaid fence as code.
	held:         bool,
	/// The whole document's definitions.
	defs:         Rc<Definitions>,
	/// The source drawn.
	source:       String,
	/// Start of the last streaming-stable chunk: no append changes the
	/// chunks before it.
	settled:      usize,
	/// Start of the last chunk with an unfinished last line split off as it
	/// starts a block ([`stencil_markdown::ChunkIter::eager`]): the blocks
	/// before it stay while that line grows, unless it turns out to continue
	/// them.
	open_start:   usize,
	/// Top-level blocks drawn from `open_start` on, when known without
	/// parsing them again.
	open_blocks:  Option<usize>,
	/// The source from `settled` on contains `]:`: without one it holds
	/// no link reference definition an append could complete.
	marked:       bool,
	/// Definitions in the whole rendered source.
	source_defs:  Definitions,
	/// Configuration changed since the last render.
	dirty:        bool,
	/// Renderer state before each top-level block.
	states:       Vec<RenderState>,
	/// Source rows by their bytes ([`Built::source_rows`]).
	source_rows:  Vec<(Range<usize>, NodeId)>,
	/// Top-level blocks by their source bytes ([`Built::sections`]).
	sections:     Vec<(Range<usize>, NodeId)>,
	/// The code blocks the last render drew, until taken.
	fences:       Vec<Fence>,
	/// Where the drawn nodes come from in the source ([`Built::origins`]).
	origins:      Origins,
	/// Reconciliation keys for mounted top-level block sections.
	block_keys:   Vec<u64>,
	/// Next unique reconciliation key for newly built blocks.
	next_key:     u64,
	/// The tabs and folds the reader chose, kept across renders.
	picks:        SharedPicks,
}

impl Handle for MarkdownHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl MarkdownHandle {
	/// Refreshes localized controls without rebuilding the view.
	pub fn refresh_locale(&self, doc: &mut Document) {
		refresh_locale(doc, self.root);
	}
}

/// Refreshes Markdown's localized labels and tooltips within `root` in place.
pub fn refresh_locale(doc: &mut Document, root: NodeId) {
	fn walk(doc: &mut Document, node: NodeId) {
		update_local_text(doc, node);
		for i in 0..doc.children(node).len() {
			let child = doc.children(node)[i];
			walk(doc, child);
		}
	}

	if doc.contains(root) {
		walk(doc, root);
	}
}

/// Localized chrome only; user text and explicitly labeled figures are not
/// marked.
enum LocalText {
	/// The label of a fence without a language.
	Fence,
	/// The same drawn as an icon: its tooltip and accessible name.
	FenceIcon,
	/// A Copy button: "Copy", "Copied" while `copied`.
	Copy {
		label:  NodeId,
		word:   Word,
		copied: bool,
	},
	MermaidHeading(Option<Rc<str>>),
	MermaidLabel(Option<Rc<str>>),
	/// A figure's Open button.
	Open {
		label: NodeId,
		word:  Word,
	},
	Source {
		label:  NodeId,
		figure: NodeId,
	},
	SvgLabel,
	TikzLabel,
	/// The label of a callout without a title.
	Callout(CalloutKind),
	/// The summary of a fold without one.
	Details,
	/// The label of the tab at this 1-based position without a title.
	Tab(usize),
	/// A diff layout toggle's button: unified, else side by side.
	Layout(bool),
}

/// Where a button shows its word.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
	/// Its label.
	Label,
	/// Its tooltip and accessible name, the button drawn as its icon alone
	/// (`.code-icon`).
	Tip,
	/// Its label and its tooltip: a figure tool ([`Hooks::sources`]), which a
	/// host's sheet may draw as its icon alone.
	Both,
}

/// Shows button `node`'s `text` where `word` says, `label` being its label.
fn show_word(doc: &mut Document, node: NodeId, label: NodeId, word: Word, text: &str) {
	if word != Word::Tip {
		doc.set_text(label, text);
	}
	match word {
		Word::Label => {},
		Word::Tip => name_icon(doc, node, text),
		Word::Both => {
			doc.set_attr(node, "title", text.to_owned());
		},
	}
}

/// Names `node`, drawn as an icon alone, `text`: its tooltip and accessible
/// name.
fn name_icon(doc: &mut Document, node: NodeId, text: &str) {
	doc.set_attr(node, "title", text.to_owned());
	doc.set_attr(node, "aria-label", text.to_owned());
}

fn set_local_text(doc: &mut Document, node: NodeId, text: LocalText) {
	doc.set_state(node, text);
	update_local_text(doc, node);
}

fn update_local_text(doc: &mut Document, node: NodeId) {
	match doc.state::<LocalText>(node) {
		Some(LocalText::Fence) => doc.set_text(node, &stencil_i18n::tr!("fence.text")),
		Some(LocalText::FenceIcon) => name_icon(doc, node, &stencil_i18n::tr!("fence.text")),
		Some(&LocalText::Copy { label, word, copied }) => {
			let text = if copied {
				stencil_i18n::tr!("controls.copied")
			} else {
				stencil_i18n::tr!("controls.copy")
			};
			show_word(doc, node, label, word, &text);
		},
		Some(LocalText::MermaidHeading(kind)) => {
			let kind = mermaid_kind(kind.as_deref());
			let heading = stencil_i18n::tr!("figure.mermaid_heading", kind = kind);
			doc.set_text(node, &heading);
		},
		Some(LocalText::MermaidLabel(kind)) => {
			let label = mermaid_label(kind.as_deref());
			doc.set_attr(node, "aria-label", label);
		},
		Some(&LocalText::Open { label, word }) => {
			show_word(doc, node, label, word, &stencil_i18n::tr!("controls.open"));
		},
		Some(&LocalText::Source { label, figure }) => {
			let title = source_title(doc.has_class(figure, "source"));
			doc.set_text(label, &stencil_i18n::tr!("controls.source"));
			doc.set_attr(node, "title", title);
		},
		Some(LocalText::SvgLabel) => {
			doc.set_attr(node, "aria-label", stencil_i18n::tr!("figure.svg"))
		},
		Some(LocalText::TikzLabel) => {
			doc.set_attr(node, "aria-label", stencil_i18n::tr!("figure.tikz"));
		},
		Some(&LocalText::Callout(kind)) => doc.set_text(node, &kind.label()),
		Some(LocalText::Details) => doc.set_text(node, &stencil_markdown::details_label()),
		Some(&LocalText::Tab(n)) => doc.set_text(node, &stencil_markdown::tab_label(n)),
		Some(&LocalText::Layout(unified)) => {
			let word = layout_word(unified);
			doc.set_attr(node, "title", word.clone());
			doc.set_attr(node, "aria-label", word);
		},
		None => {},
	}
}

fn mermaid_kind(kind: Option<&str>) -> Cow<'_, str> {
	kind.map_or_else(|| stencil_i18n::tr!("figure.diagram"), Cow::Borrowed)
}

fn mermaid_label(kind: Option<&str>) -> String {
	stencil_i18n::tr!("figure.mermaid_label", kind = mermaid_kind(kind))
}

/// A diff layout toggle button's word: unified, else side by side.
fn layout_word(unified: bool) -> Cow<'static, str> {
	if unified {
		stencil_i18n::tr!("diff.unified")
	} else {
		stencil_i18n::tr!("diff.side_by_side")
	}
}

/// Marks diff layout toggle `group`'s button for `unified` chosen (`.on`,
/// pressed), the other not.
fn mark_layout(doc: &mut Document, group: NodeId, unified: bool) {
	for i in 0..doc.children(group).len() {
		let button = doc.children(group)[i];
		let on = doc.has_class(button, "md-lay-u") == unified;
		doc.toggle_class(button, "on", on);
		doc.set_attr(button, "aria-pressed", if on { "true" } else { "false" });
	}
}

fn source_title(open: bool) -> Cow<'static, str> {
	if open {
		stencil_i18n::tr!("controls.show_drawing")
	} else {
		stencil_i18n::tr!("controls.show_source")
	}
}

impl MarkdownHandle {
	/// Sets whether the source is still arriving (see
	/// [`MarkdownView::streaming`]) for the next [`Self::set_source`].
	pub const fn set_streaming(&mut self, streaming: bool) {
		self.dirty |= self.streaming != streaming;
		self.streaming = streaming;
	}

	/// Sets the whole document's definitions (see
	/// [`MarkdownView::definitions`]) for the next [`Self::set_source`].
	pub fn set_definitions(&mut self, defs: Rc<Definitions>) {
		self.dirty |= self.defs != defs;
		self.defs = defs;
	}

	/// Sets the parse options for the next [`Self::set_source`].
	pub fn set_options(&mut self, opts: Options) {
		self.dirty |= self.opts != opts;
		self.opts = opts;
	}

	/// Sets whether code blocks' language and Copy are icons (see
	/// [`MarkdownView::code_icons`]) for the next [`Self::set_source`].
	pub const fn set_code_icons(&mut self, icons: bool) {
		self.dirty |= self.hooks.code_icons != icons;
		self.hooks.code_icons = icons;
	}

	/// Resolves file location chips against `cwd` ([`Hooks::cwd`]).
	pub fn set_cwd(&mut self, cwd: Option<&str>) {
		if self.hooks.cwd.as_deref() != cwd {
			self.dirty = true;
			self.hooks.cwd = cwd.map(Rc::from);
		}
	}

	/// The code blocks drawn since the last call, with
	/// [`MarkdownView::fences`]. Incremental appends retain closed blocks,
	/// so only newly drawn fences are returned after an append.
	pub fn take_fences(&mut self) -> Vec<Fence> {
		std::mem::take(&mut self.fences)
	}

	/// Whether the last render drew a mermaid fence the source leaves open
	/// as code: rendering it again with streaming off draws the figure.
	#[must_use]
	pub const fn holds_diagram(&self) -> bool {
		self.held
	}

	/// Shows the images whose pixels arrived since they were drawn (call it
	/// when the host's decodes land).
	pub fn refresh_images(&mut self, doc: &mut Document) {
		self.images.refresh(doc, &self.hooks);
	}

	/// How many images still wait for the host ([`Hooks::on_image`]): a
	/// host that keeps drawing them compares it to know a render has
	/// something to ask for.
	#[must_use]
	pub const fn waiting_images(&self) -> usize {
		self.images.len()
	}

	/// The box to scroll to for source byte `offset`: the nearest element
	/// generating a box (as last laid out) around its innermost source row
	/// ([`Self::source_row`]; a code line is an inline span, so its line
	/// group, or the skipped block standing in for it), else its top-level
	/// block (the last one starting at or before it). A host
	/// `scroll_into_view`s it to reveal the byte (skipped boxes around it
	/// lay out then); `None` when nothing is drawn from the source.
	#[must_use]
	pub fn source_element(&self, doc: &Document, offset: usize) -> Option<NodeId> {
		if let Some((_, el)) = self.source_row(offset) {
			return doc
				.inclusive_ancestors(el)
				.find(|&n| doc.node(n).layout().has_box)
				.or(Some(el));
		}
		let at = self
			.sections
			.partition_point(|(range, _)| range.start <= offset);
		self.sections.get(at.checked_sub(1)?).map(|&(_, el)| el)
	}

	/// The top-level blocks drawn, in order: the source bytes each draws
	/// and its element.
	#[must_use]
	pub fn sections(&self) -> &[(Range<usize>, NodeId)] {
		&self.sections
	}

	/// The source bytes of the top-level blocks the clip viewport shows of
	/// the view, as laid out (read after a flush); empty when it shows none.
	#[must_use]
	pub fn visible_source(&self, doc: &Document) -> Range<usize> {
		if !doc
			.visible_part(self.root)
			.is_some_and(|[top, bottom]| bottom > top)
		{
			return 0..0;
		}
		self
			.sections
			.iter()
			.filter(|&&(_, el)| {
				doc.visible_part(el)
					.is_some_and(|[top, bottom]| bottom > top)
			})
			.map(|(range, _)| range.clone())
			.reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
			.unwrap_or(0..0)
	}

	/// The innermost code line, list item or table row drawing this source
	/// byte. Scope a find highlight to this element, excluding Copy buttons
	/// and headers; the returned range lets the host count occurrences
	/// within that row.
	#[must_use]
	pub fn source_row(&self, offset: usize) -> Option<(Range<usize>, NodeId)> {
		self
			.source_rows
			.iter()
			.find(|(range, _)| range.contains(&offset))
			.cloned()
	}

	/// The source byte a selection end at text position `pos` stands for
	/// (the start's when `end` is false), as read by a copy of the source of
	/// a selection: in text drawn from the source as written, the byte it is
	/// at; elsewhere in what a piece of the source draws (an image, a
	/// formula, a diagram), that piece's first byte or past its last;
	/// elsewhere in a code line, list item or table row, or else in a
	/// top-level block, the first or past the last byte it draws. `None`
	/// when `pos` is not in the view.
	#[must_use]
	pub fn source_offset(&self, doc: &Document, pos: TextPos, end: bool) -> Option<usize> {
		let mut chain: Vec<NodeId> = doc.inclusive_ancestors(pos.node).collect();
		let inside = chain.iter().position(|&n| n == self.root)?;
		chain.truncate(inside);
		let edge = |range: &Range<usize>| if end { range.end } else { range.start };
		let offset = if let Some((piece, before, root)) = self.origins.innermost(&chain) {
			if piece.exact {
				let at = before
					.iter()
					.map(|&node| text_until(doc, node, None))
					.sum::<usize>()
					+ text_until(doc, root, Some(pos));
				piece.src.start + at.min(piece.src.len())
			} else {
				edge(&piece.src)
			}
		} else {
			let depth = |el: NodeId| chain.iter().position(|&n| n == el);
			let innermost = |rows: &[(Range<usize>, NodeId)]| {
				rows
					.iter()
					.filter_map(|(range, el)| Some((depth(*el)?, range)))
					.min_by_key(|&(depth, _)| depth)
					.map(|(_, range)| edge(range))
			};
			innermost(&self.source_rows[..])
				.or_else(|| innermost(&self.sections[..]))
				.unwrap_or_else(|| edge(&(0..self.source.len())))
		};
		Some(self.source.floor_char_boundary(offset))
	}

	/// The text position drawing source byte `offset`, the inverse of
	/// [`Self::source_offset`] over text drawn from the source as written:
	/// the position of that byte in it, at the end of the text before it
	/// when `end` (a range's end) and at the start of the text from it
	/// otherwise. An offset in what draws no such text (markup, an image, a
	/// formula) moves to the first such text after it, or with `end` back
	/// to the last before it. `None` when there is none that way.
	#[must_use]
	pub fn text_pos(&self, doc: &Document, offset: usize, end: bool) -> Option<TextPos> {
		let pieces = || {
			self
				.origins
				.pieces
				.iter()
				.filter(|piece| piece.exact && !piece.src.is_empty())
		};
		let inside = pieces().find(|piece| {
			if end {
				piece.src.start < offset && offset <= piece.src.end
			} else {
				piece.src.start <= offset && offset < piece.src.end
			}
		});
		let (piece, mut at) = match inside {
			Some(piece) => (piece, offset - piece.src.start),
			None if end => {
				let piece = pieces()
					.filter(|piece| piece.src.end <= offset)
					.max_by_key(|piece| piece.src.end)?;
				(piece, piece.src.len())
			},
			None => {
				let piece = pieces()
					.filter(|piece| piece.src.start >= offset)
					.min_by_key(|piece| piece.src.start)?;
				(piece, 0)
			},
		};
		let roots = &self.origins.roots[piece.roots.start as usize..piece.roots.end as usize];
		for (i, &root) in roots.iter().enumerate() {
			if !doc.contains(root) {
				return None;
			}
			let len = text_until(doc, root, None);
			if at < len || (at == len && (end || i + 1 == roots.len())) {
				return text_at(doc, root, at, end);
			}
			at -= len;
		}
		None
	}

	/// The complete source.
	#[must_use]
	pub fn source(&self) -> &str {
		&self.source
	}

	/// Re-renders the document from `source`.
	pub fn set_source(&mut self, doc: &mut Document, source: &str) {
		let _span = tracing::trace_span!("markdown_set_source", bytes = source.len()).entered();
		if self.source != source {
			self.source.clear();
			self.source.push_str(source);
		}
		self.render(doc);
	}

	/// Appends streamed markdown and updates the view, returning the index of
	/// the first rebuilt section in [`Self::sections`] (`0` on a full render,
	/// `self.sections().len()` when nothing changed).
	///
	/// Closed chunks retain their DOM and metadata, the one before an
	/// unfinished line that starts a block too; only the open chunk is
	/// reparsed. If reference definitions change, the whole document is
	/// rebuilt because links in earlier chunks can change. After changing
	/// options or finishing a stream, call this with an empty delta (or
	/// [`Self::set_source`]) to apply the new configuration.
	pub fn append(&mut self, doc: &mut Document, delta: &str) -> usize {
		if delta.is_empty() && !self.dirty {
			return self.sections.len();
		}
		let end = self.source.len();
		self.source.push_str(delta);
		// A skipped title can occur after a definitions-only chunk; the
		// chunk parser cannot determine whether it was the first block.
		if self.dirty || (self.open_start > 0 && self.opts.skip_title) {
			self.render(doc);
			return 0;
		}
		// Every `]:` in the tail was there before, is in `delta` or straddles
		// the two. Without one, neither tail holds a definition.
		let settled = self.settled;
		let def_marker = self.marked
			|| delta.contains("]:")
			|| (delta.starts_with(':') && self.source[settled..end].ends_with(']'));
		if def_marker
			&& self.opts.definitions(&self.source[settled..end])
				!= self.opts.definitions(&self.source[settled..])
		{
			self.render(doc);
			return 0;
		}
		// The line that was unfinished may continue the chunk before it after
		// all (`2` becoming a list's next item, two backticks a bare fence):
		// both are drawn anew then.
		let open = self.open_start;
		let (next_settled, next_open, kept) = self.last_chunks(settled, open);
		let start = if kept { open } else { settled };
		let old_blocks = self
			.open_blocks
			.filter(|_| start == open)
			.unwrap_or_else(|| {
				let defs = merged_defs(&self.defs, &self.source_defs);
				stencil_markdown::parse_with(&self.source[start..end], &self.opts, &defs)
					.blocks
					.len()
			});
		let Some(keep) = self.sections.len().checked_sub(old_blocks) else {
			self.render(doc);
			return 0;
		};
		// A definitions-only tail has no block at which to snapshot the
		// renderer's counters.
		let state = if keep == 0 {
			RenderState::default()
		} else if let Some(state) = self.states.get(keep).cloned() {
			state
		} else {
			self.render(doc);
			return 0;
		};
		(self.settled, self.open_start) = (next_settled, next_open);
		self.marked = def_marker && self.source[self.settled..].contains("]:");

		// The details still open here fold the blocks built below, no longer
		// the ones they replace.
		for (_, blocks) in state.wraps.iter().filter_map(|w| w.fold.as_ref()) {
			blocks
				.borrow_mut()
				.retain(|(block, _)| self.sections[keep..].iter().all(|(_, el)| el != block));
		}
		if !self.images.0.is_empty() || !self.fences.is_empty() {
			let removed: Vec<_> = self.sections[keep..]
				.iter()
				.map(|(_, node)| *node)
				.collect();
			self.images.0.retain(|slot| {
				!doc
					.inclusive_ancestors(slot.el)
					.any(|node| removed.contains(&node))
			});
			self.fences.retain(|fence| {
				!doc
					.inclusive_ancestors(fence.card)
					.any(|node| removed.contains(&node))
			});
		}
		self.block_keys.truncate(keep);
		doc.reconcile_children(
			self.root,
			self
				.block_keys
				.iter()
				.copied()
				.zip(self.sections[..keep].iter().map(|&(_, el)| el))
				.map(|(k, el)| (self.root, k, el)),
			|_, _, _, &el| el,
			|_, _, _, _| {},
		);
		self.sections.truncate(keep);
		self.states.truncate(keep);
		self.headings.truncate(state.headings);
		self.figures.truncate(state.figures);
		self.source_rows.truncate(state.rows);
		self.origins.truncate(state.pieces);

		let mut parsed = stencil_markdown::parse_with(
			&self.source[start..],
			&self.opts,
			&merged_defs(&self.defs, &self.source_defs),
		);
		// Known only when the open chunk starts where this parse does; past it,
		// the next append counts the open chunk's own.
		self.open_blocks = (self.open_start == start).then_some(parsed.blocks.len());
		offset_mermaids(&mut parsed.blocks, state.mermaid);
		let mut states = Vec::new();
		let mut builder = Builder::new(doc, &self.hooks, &mut self.highlights)
			.streaming(self.streaming)
			.lazy(true);
		builder.states = Some(&mut states);
		builder.backing = Some(&self.source);
		builder.scan = state.scan;
		builder.code_index = state.code;
		builder.task = state.task;
		builder.fence = state.fence;
		builder.figure = state.figure;
		builder.mermaid = state.mermaid;
		builder.wraps = state.wraps;
		builder.groups = state.groups;
		builder.fold = state.folds;
		builder.dir = state.dirs;
		builder.picks = Some(Rc::clone(&self.picks));
		let built = builder.build(self.root, &parsed);
		for next in &mut states {
			next.headings += state.headings;
			next.figures += state.figures;
			next.rows += state.rows;
			next.pieces += state.pieces;
			next.held |= state.held;
		}
		self.headings.extend(built.headings);
		self.figures.extend(built.figures);
		self.images.0.extend(built.images.0);
		self.held = state.held || built.held;
		self.source_rows.extend(built.source_rows);
		self.origins.extend(built.origins);
		self.sections.extend(built.sections);
		self.fences.extend(built.fences);
		self.states.extend(states);
		self.register_blocks(doc, keep);
		keep
	}

	/// Where the source's last chunk starts, scanning from chunk start `from`:
	/// the streaming-stable one ([`Self::settled`]) and the open one
	/// ([`Self::open_start`]), the same unless the last line is unfinished and
	/// starts a block. Also whether a chunk starts at `mark`.
	fn last_chunks(&self, from: usize, mark: usize) -> (usize, usize, bool) {
		let (mut settled, mut open, mut marked) = (from, from, from == mark);
		for chunk in self.opts.chunk_iter(&self.source[from..]).eager() {
			settled = open;
			open = from + chunk.start;
			marked |= open == mark;
		}
		if self.source[open..].contains('\n') {
			settled = open;
		}
		(settled, open, marked)
	}

	/// Builds the document's DOM anew.
	fn render(&mut self, doc: &mut Document) {
		self.dirty = false;
		(self.settled, self.open_start, _) = self.last_chunks(0, 0);
		self.marked = self.source[self.settled..].contains("]:");
		self.source_defs = self.opts.definitions(&self.source);
		self.block_keys.clear();
		doc.reconcile_children::<u64, NodeId>(
			self.root,
			std::iter::empty(),
			|_, _, _, _| unreachable!(),
			|_, _, _, _| {},
		);
		let parsed = stencil_markdown::parse_with(&self.source, &self.opts, &self.defs);
		self.open_blocks = (self.open_start == 0).then_some(parsed.blocks.len());
		let mut states = Vec::new();
		let mut builder = Builder::new(doc, &self.hooks, &mut self.highlights)
			.streaming(self.streaming)
			.lazy(true);
		builder.states = Some(&mut states);
		builder.backing = Some(&self.source);
		builder.picks = Some(Rc::clone(&self.picks));
		let built = builder.build(self.root, &parsed);
		self.headings = built.headings;
		self.figures = built.figures;
		self.images = built.images;
		self.held = built.held;
		self.source_rows = built.source_rows;
		self.origins = built.origins;
		self.sections = built.sections;
		self.fences = built.fences;
		self.states = states;
		self.register_blocks(doc, 0);
	}

	/// Registers newly built top-level blocks from `keep` onward in
	/// `self.root`'s reconciliation scope.
	fn register_blocks(&mut self, doc: &mut Document, keep: usize) {
		self.block_keys.truncate(keep);
		for _ in keep..self.sections.len() {
			let key = self.next_key;
			self.next_key += 1;
			self.block_keys.push(key);
		}
		doc.reconcile_children(
			self.root,
			self
				.block_keys
				.iter()
				.copied()
				.zip(self.sections.iter().map(|&(_, el)| el))
				.map(|(k, el)| (self.root, k, el)),
			|_, _, _, &el| el,
			|_, _, _, _| {},
		);
	}
}

/// Borrows whichever definition table is non-empty, merging only when both
/// external and source-local definitions are populated.
fn merged_defs<'a>(external: &'a Definitions, source: &'a Definitions) -> Cow<'a, Definitions> {
	if source.is_empty() {
		Cow::Borrowed(external)
	} else if external.is_empty() {
		Cow::Borrowed(source)
	} else {
		let mut merged = external.clone();
		merged.append(source.clone());
		Cow::Owned(merged)
	}
}

impl RetainedComponent for MarkdownView {
	type Action = MarkdownAction;
	type Props<'a> = Self;
	type State = MarkdownHandle;

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, MarkdownHandle) {
		let handle = props.mount(doc, parent);
		(handle.root, handle)
	}

	fn patch(doc: &mut Document, _root: NodeId, state: &mut MarkdownHandle, props: Self) {
		let source_changed = state.source != props.source;
		let config_changed = state.opts != props.opts
			|| state.streaming != props.streaming
			|| state.defs != props.defs
			|| !hooks_eq(&state.hooks, &props.hooks);
		if !source_changed && !config_changed {
			return;
		}
		if source_changed
			&& !config_changed
			&& state.streaming
			&& let Some(delta) = props.source.strip_prefix(&state.source)
		{
			state.append(doc, delta);
			return;
		}
		state.opts = props.opts;
		state.hooks = props.hooks;
		state.streaming = props.streaming;
		state.defs = props.defs;
		state.set_source(doc, &props.source);
	}
}

/// Builds a parsed document's DOM (the one renderer of kit markdown).
pub struct Builder<'b> {
	/// Target document.
	doc:         &'b mut Document,
	/// Host callbacks.
	hooks:       &'b Hooks,
	/// Cached highlights in code-block order.
	highlights:  &'b mut Vec<highlight::Fill>,
	/// Inline-only documents must not enter host-registered fence renderers or
	/// activate links.
	inline_only: bool,
	/// The source is still arriving.
	streaming:   bool,
	/// Where a mapped render records its DOM.
	sink:        Option<Sink<'b>>,
	/// What the build produced.
	out:         Built,
	/// The next highlighted code block.
	code_index:  usize,
	/// The next block of the source map.
	block:       u32,
	/// The next run of the current leaf.
	run:         usize,
	/// The next task item.
	task:        u32,
	/// The next source code block ([`Fence::index`]).
	fence:       u32,
	/// The next SVG or embedded figure, including those nested in cards.
	figure:      usize,
	/// The next mermaid index.
	mermaid:     usize,
	/// Renderer state before each top-level block, when requested.
	states:      Option<&'b mut Vec<RenderState>>,
	/// Top-level blocks are lazy boxes ([`Self::lazy`]).
	lazy:        bool,
	/// The source bytes the current top-level block draws so far.
	drawn:       Option<Range<usize>>,
	/// The end of the source bytes drawn so far.
	scan:        usize,
	/// Source used to locate rendered bytes.
	backing:     Option<&'b str>,
	/// The README HTML elements top-level HTML blocks left open, outermost
	/// first ([`markup::Markup::open`]): the top-level blocks until their
	/// closing tags take the innermost alignment and fold with the details.
	wraps:       Vec<Wrap>,
	/// The spanning details the current top-level block drew, in order
	/// ([`Self::details`]), for its [`Wrap`]s.
	folds:       Vec<(NodeId, Fold)>,
	/// Tab groups drawn so far (the next one's position in [`Picks`]).
	groups:      usize,
	/// Folds drawn so far (the next one's position in [`Picks`]).
	fold:        usize,
	/// Tree directories drawn so far (the next one's position in [`Picks`]).
	dir:         usize,
	/// What the reader chose, kept by the view across its renders.
	picks:       Option<SharedPicks>,
}

impl<'b> Builder<'b> {
	/// A builder into `doc` with the host's `hooks`, keeping code highlights
	/// in `highlights` (reused by the next build of the same view).
	pub fn new(
		doc: &'b mut Document,
		hooks: &'b Hooks,
		highlights: &'b mut Vec<highlight::Fill>,
	) -> Self {
		Self {
			doc,
			hooks,
			highlights,
			inline_only: false,
			streaming: false,
			sink: None,
			out: Built::default(),
			code_index: 0,
			block: 0,
			run: 0,
			task: 0,
			fence: 0,
			figure: 0,
			mermaid: 0,
			states: None,
			lazy: false,
			drawn: None,
			scan: 0,
			backing: None,
			wraps: Vec::new(),
			folds: Vec::new(),
			groups: 0,
			fold: 0,
			dir: 0,
			picks: None,
		}
	}

	/// Marks the source as still arriving (see [`MarkdownView::streaming`]).
	#[must_use]
	pub const fn streaming(mut self, streaming: bool) -> Self {
		self.streaming = streaming;
		self
	}

	/// Makes each top-level block a `content-visibility: auto` box standing
	/// in by its estimated height until laid out, and groups long code
	/// blocks' lines in lazy `span.md-lines` boxes ([`FENCE_GROUP`]).
	#[must_use]
	pub const fn lazy(mut self, lazy: bool) -> Self {
		self.lazy = lazy;
		self
	}

	/// Records the DOM of every block and run of the document's source map
	/// (the document must be the map's parse).
	#[must_use]
	pub const fn sink(mut self, sink: Sink<'b>) -> Self {
		self.sink = Some(sink);
		self
	}

	/// Render inline data without host fence extensions, external links or raw
	/// SVG resources.
	#[must_use]
	pub const fn inline_only(mut self) -> Self {
		self.inline_only = true;
		self
	}

	/// A highlighted, selectable code block. `text` is literal, never parsed as
	/// Markdown.
	pub fn literal_code(&mut self, parent: NodeId, lang: &str, text: &str) -> NodeId {
		self.code(parent, lang, text, false)
	}

	/// Appends `doc`'s blocks to `parent`.
	pub fn build(mut self, parent: NodeId, doc: &MarkdownDocument<'_>) -> Built {
		let _span = tracing::trace_span!("markdown_build", blocks = doc.blocks.len()).entered();
		for block in &doc.blocks {
			let state = RenderState {
				wraps:    self.wraps.clone(),
				groups:   self.groups,
				folds:    self.fold,
				dirs:     self.dir,
				headings: self.out.headings.len(),
				figures:  self.out.figures.len(),
				rows:     self.out.source_rows.len(),
				pieces:   self.out.origins.pieces.len(),
				code:     self.code_index,
				task:     self.task,
				fence:    self.fence,
				figure:   self.figure,
				mermaid:  self.mermaid,
				scan:     self.scan,
				held:     self.out.held,
			};
			let scan = state.scan;
			if let Some(states) = &mut self.states {
				states.push(state);
			}
			self.mermaid += count_mermaids(std::slice::from_ref(block));
			self.drawn = None;
			// An HTML block closes what earlier ones left open, then leaves
			// its own open for the blocks after it.
			let wrap = match block {
				Block::Html(raw) => markup::html_block(raw).map(|m| (m.closes, m.open)),
				_ => None,
			};
			if let Some((closes, _)) = &wrap {
				self
					.wraps
					.truncate(self.wraps.len().saturating_sub(*closes));
			}
			self.folds.clear();
			let el = self.block(parent, block);
			if let Some(align) = self.wraps.iter().rev().find_map(|w| w.align) {
				self.doc.add_class(el, align_class(align));
			}
			// A block inside spanning details folds with them: hidden while
			// any is closed.
			let around: Vec<NodeId> = self
				.wraps
				.iter()
				.filter_map(|w| w.fold.as_ref().map(|(details, _)| *details))
				.collect();
			if !around.is_empty() {
				for (_, blocks) in self.wraps.iter().filter_map(|w| w.fold.as_ref()) {
					blocks.borrow_mut().push((el, around.clone()));
				}
				if around.iter().any(|&d| !self.doc.has_class(d, "open")) {
					self.doc.add_class(el, "md-shut");
				}
			}
			if let Some((_, open)) = wrap {
				let mut folds = std::mem::take(&mut self.folds).into_iter();
				for o in open {
					let fold = if o.details { folds.next() } else { None };
					self.wraps.push(Wrap { align: o.align, fold });
				}
			}
			if let Block::Heading { id, .. } = block {
				self.out.headings.push((id.clone(), el));
			}
			if self.backing.is_some() {
				let at = self
					.out
					.sections
					.last()
					.map_or(scan, |(range, _)| range.end);
				let range = self.drawn.take().unwrap_or(at..at);
				self.out.sections.push((range, el));
			}
			if self.lazy {
				lazy_box(self.doc, el, estimate::block_height(block, self.streaming));
			}
		}
		self.highlights.truncate(self.code_index);
		debug_assert!(
			self
				.sink
				.as_ref()
				.is_none_or(|s| self.block as usize == s.map.blocks.len()),
			"the document is the source map's parse"
		);
		self.out
	}

	/// Takes the next block of the source map (a leaf's runs start being
	/// consumed); `None` without a sink.
	fn enter(&mut self) -> Option<u32> {
		let index = self.block;
		self.block += 1;
		let sink = self.sink.as_ref()?;
		let span = sink.map.blocks.get(index as usize)?;
		if span.kind.is_leaf() {
			self.run = span.runs.start as usize;
		}
		Some(index)
	}

	/// Records `el` as the element of block `index`.
	fn record(&mut self, el: NodeId, index: Option<u32>) {
		if let (Some(sink), Some(index)) = (&mut self.sink, index) {
			sink.blocks.push((el, index));
		}
	}

	/// The document it builds into.
	pub const fn doc(&mut self) -> &mut Document {
		&mut *self.doc
	}

	/// Appends a `tag` element with `classes` to `parent`.
	pub fn el(&mut self, parent: NodeId, tag: Tag, classes: &[&str]) -> NodeId {
		let node = self.doc.create(tag);
		for class in classes {
			self.doc.add_class(node, class);
		}
		self.doc.append(parent, node);
		node
	}

	/// Appends a text node that is not source text (skipping empty text, as
	/// `innerHTML` creates none).
	pub fn text(&mut self, parent: NodeId, text: &str) {
		if !text.is_empty() {
			self.doc.append_text(parent, text);
		}
	}

	/// Appends raw HTML's source: a `span.tk-*` per piece of markup, text
	/// nodes between.
	fn html(&mut self, parent: NodeId, raw: &str) {
		stencil_markdown::html_tokens(raw, |token, text| match token.class() {
			Some(class) => {
				let span = self.el(parent, Tag::Span, &[class]);
				self.doc.append_text(span, text);
			},
			None => {
				self.doc.append_text(parent, text);
			},
		});
	}

	/// Appends HTML `source` (an HTML block's text, or a paragraph of
	/// inline HTML) drawn as GitHub draws a README's HTML
	/// ([`stencil_markdown::markup`]): a `div.md-markup` holding what it
	/// draws, returned. An HTML block may open or close elements other
	/// blocks hold the rest of (`<details><summary>…</summary>`, a lone
	/// `</details>` or `<div align="center">`): it draws its own part,
	/// nothing for a lone tag; the host folds and aligns the blocks between
	/// ([`markup::Markup::open`]). `None`, appending nothing, when it is no
	/// HTML, holds HTML the views show as source, or is whole and draws
	/// nothing (a comment).
	pub fn markup(&mut self, parent: NodeId, source: &str) -> Option<NodeId> {
		let doc = stencil_markdown::parse(source, &Options::default());
		let mut elements = Vec::new();
		let mut whole = true;
		for block in &doc.blocks {
			match block {
				Block::Html(raw) => {
					let drawn = markup::html_block(raw)?;
					whole &= drawn.is_whole();
					elements.extend(drawn.elements);
				},
				Block::Paragraph(content) if content.iter().any(is_tag) => {
					let content = match markup::fold(content) {
						Some(folded) => {
							if !markup::folds(content) {
								return None;
							}
							folded
						},
						None => content.clone(),
					};
					elements.push(Element::Block(Block::Paragraph(content)));
				},
				_ => return None,
			}
		}
		if (whole && elements.is_empty()) || (!whole && doc.blocks.len() > 1) {
			return None;
		}
		Some(self.markup_elements(parent, &elements))
	}

	/// Appends `div.md-markup` holding README HTML's `elements`; returns it.
	/// The HTML is one unit of a mapped build: its blocks are none of the
	/// source map's.
	fn markup_elements(&mut self, parent: NodeId, elements: &[Element]) -> NodeId {
		let div = self.el(parent, Tag::Div, &["md-markup"]);
		let (sink, block, run) = (self.sink.take(), self.block, self.run);
		self.elements(div, elements);
		(self.sink, self.block, self.run) = (sink, block, run);
		div
	}

	/// Appends README HTML's `elements` to `parent`: blocks as Markdown's
	/// (a `<pre>` as an unmapped code block), boxes as `div.md-div`
	/// aligned by `.md-center` / `.md-right` / `.md-left`, details as
	/// [`Self::details`].
	fn elements(&mut self, parent: NodeId, elements: &[Element]) {
		for element in elements {
			match element {
				Element::Block(Block::Code { lang, text, .. }) => {
					self.code(parent, lang, text, false);
				},
				Element::Block(block) => {
					self.block(parent, block);
				},
				Element::Div { align, children } => {
					let div = self.el(parent, Tag::Div, &["md-div"]);
					if let Some(align) = align {
						self.doc.add_class(div, align_class(*align));
					}
					self.elements(div, children);
				},
				Element::Details { summary, open, spans, children } => {
					self.details(parent, summary, *open, *spans, children);
				},
			}
		}
	}

	/// `div.md-details > div.md-summary + div.md-details-body`: the
	/// summary line (a chevron, then `summary`) over `children`, starting
	/// `.open` as `open` says. The summary (a button: click, Space or Enter)
	/// toggles it, telling [`Hooks::on_details`]. One that `spans` (its rest
	/// is the top-level blocks up to its `</details>`) is `.md-fold`: the
	/// build folds those blocks with it ([`Fold`]).
	fn details(
		&mut self,
		parent: NodeId,
		summary: &[Inline],
		open: bool,
		spans: bool,
		children: &[Element],
	) {
		let (_, head, body) = self.disclosure(parent, open, spans);
		self.content(head, summary);
		self.elements(body, children);
	}

	/// The shell of a [`Self::details`] disclosure under `parent`: its
	/// summary line (the chevron; its content follows) and body. A fold the
	/// reader opened or closed in an earlier render of the view keeps that.
	/// Returns the `div.md-details`, its summary line and its body.
	fn disclosure(&mut self, parent: NodeId, open: bool, spans: bool) -> (NodeId, NodeId, NodeId) {
		let at = self.fold;
		self.fold += 1;
		let picks = self.picks.clone();
		let open = picks
			.as_ref()
			.and_then(|p| p.borrow().folds.get(at).copied().flatten())
			.unwrap_or(open);
		let el = self.el(parent, Tag::Div, &["md-details", "toggle"]);
		let head = self.el(el, Tag::Div, &["md-summary"]);
		self.icon(head, Icon::ChevR, &["md-chev"]);
		let body = self.el(el, Tag::Div, &["md-details-body"]);
		self.doc.toggle_class(el, "open", open);
		self.doc.set_attr(head, "role", "button");
		self.doc.set_attr(head, "tabindex", "0");
		self
			.doc
			.set_attr(head, "aria-expanded", if open { "true" } else { "false" });
		let blocks: Fold = Rc::default();
		if spans {
			self.doc.add_class(el, "md-fold");
			self.folds.push((el, Rc::clone(&blocks)));
		}
		let on_details = self.hooks.on_details.clone();
		self.on_press(head, move |doc| {
			let open = !doc.has_class(el, "open");
			doc.toggle_class(el, "open", open);
			doc.set_attr(head, "aria-expanded", if open { "true" } else { "false" });
			for (block, folds) in blocks.borrow().iter() {
				let shut = folds.iter().any(|&f| !doc.has_class(f, "open"));
				doc.toggle_class(*block, "md-shut", shut);
			}
			if let Some(picks) = &picks {
				pick(&mut picks.borrow_mut().folds, at, open);
			}
			if let Some(f) = &on_details {
				f(doc, el, open);
			}
			doc.emit(el, MarkdownAction::Details { node: el, open });
		});
		(el, head, body)
	}

	/// Draws a callout's, fold's or tab's written `title` into `el` (a
	/// mapped build's [`stencil_markdown::BlockKind::Title`] leaf), or the
	/// localized `fallback` label when there is none.
	fn title(&mut self, el: NodeId, title: &[Inline], fallback: LocalText) {
		if title.is_empty() {
			// Its own text node, or a span after what `el` holds (a chevron).
			let label = if self.doc.children(el).is_empty() {
				el
			} else {
				self.el(el, Tag::Span, &[])
			};
			set_local_text(self.doc, label, fallback);
		} else {
			self.written_title(el, title);
		}
	}

	/// Draws a written (non-empty) `title` into `el`, its source map leaf.
	fn written_title(&mut self, el: NodeId, title: &[Inline]) {
		let index = self.enter();
		self.content(el, title);
		self.record(el, index);
	}

	/// A tab group: `div.md-tabs > div.md-tab-strip` (kit's tab list: a
	/// `div.md-tab[role=tab]` per pane, labeled by its title or `Tab N`)
	/// then a `div.md-tab-panel` per pane. The chosen tab (the first, or
	/// the one the reader chose in an earlier render) and its panel are
	/// `.on`; a click (or Space, Enter) on another switches.
	fn tabs(&mut self, parent: NodeId, panes: &[Pane]) -> NodeId {
		let at = self.groups;
		self.groups += 1;
		let picks = self.picks.clone();
		let chosen = picks
			.as_ref()
			.and_then(|p| p.borrow().tabs.get(at).copied().flatten())
			.filter(|&i| i < panes.len())
			.unwrap_or(0);
		let group = self.el(parent, Tag::Div, &["md-tabs"]);
		let strip = self.el(group, Tag::Div, &["md-tab-strip", "kit-tabs-underline"]);
		Tabs::attach_manual(self.doc, strip, "");
		let mut tabs = Vec::with_capacity(panes.len());
		let mut panels = Vec::with_capacity(panes.len());
		for (i, pane) in panes.iter().enumerate() {
			let index = self.enter();
			let tab = self.el(strip, Tag::Div, &["md-tab", "kit-tab"]);
			self.doc.set_attr(tab, "role", "tab");
			self.title(tab, &pane.title, LocalText::Tab(i + 1));
			let panel = self.el(group, Tag::Div, &["md-tab-panel"]);
			self.doc.set_attr(panel, "role", "tabpanel");
			for b in &pane.blocks {
				self.block(panel, b);
			}
			self.record(panel, index);
			tabs.push(tab);
			panels.push(panel);
		}
		let (tabs, panels): (Rc<[NodeId]>, Rc<[NodeId]>) = (tabs.into(), panels.into());
		choose_tab(self.doc, &tabs, &panels, chosen);
		for i in 0..tabs.len() {
			let (tabs, panels, picks) = (Rc::clone(&tabs), Rc::clone(&panels), picks.clone());
			self.on_press(tabs[i], move |doc| {
				choose_tab(doc, &tabs, &panels, i);
				if let Some(picks) = &picks {
					pick(&mut picks.borrow_mut().tabs, at, i);
				}
				doc.emit(group, MarkdownAction::Tab { group, index: i });
			});
		}
		group
	}

	/// Makes `chip` (a `code.ref`, or a diff's path) a file location chip:
	/// `.md-loc`, a file icon first, `data-go` its `href` resolved against
	/// [`Hooks::cwd`]; a click (Space, Enter) tells [`Hooks::on_goto`] and
	/// emits [`MarkdownAction::Goto`].
	fn loc_chip(&mut self, chip: NodeId, href: &str) {
		let target = match self.hooks.cwd.as_deref() {
			Some(cwd) if !href.starts_with(['/', '~']) => {
				let rel = href.strip_prefix("./").unwrap_or(href);
				format!("{}/{rel}", cwd.trim_end_matches('/'))
			},
			_ => href.to_owned(),
		};
		self.doc.add_class(chip, "md-loc");
		self.doc.set_attr(chip, "data-go", target.clone());
		self.doc.set_attr(chip, "role", "link");
		self.doc.set_attr(chip, "tabindex", "0");
		self.icon(chip, Icon::File, &["md-loc-ic"]);
		let on_goto = self.hooks.on_goto.clone();
		self.on_press(chip, move |doc| {
			if let Some(f) = &on_goto {
				f(doc, &target);
			}
			doc.emit(chip, MarkdownAction::Goto(target.clone()));
		});
	}

	/// Makes link `chip`, drawn for a code span naming commit `hash`, a
	/// commit chip: `.md-commit`, a commit icon first, `data-commit` the
	/// hash; a click
	/// (Space, Enter) tells [`Hooks::on_commit`] and emits
	/// [`MarkdownAction::Commit`].
	fn commit_chip(&mut self, chip: NodeId, hash: &str) {
		self.doc.add_class(chip, "md-commit");
		self.doc.set_attr(chip, "data-commit", hash.to_owned());
		self.doc.set_attr(chip, "role", "link");
		self.doc.set_attr(chip, "tabindex", "0");
		self.icon(chip, Icon::Commit, &["md-commit-ic"]);
		let on_commit = self.hooks.on_commit.clone();
		let hash = hash.to_owned();
		self.on_press(chip, move |doc| {
			if let Some(f) = &on_commit {
				f(doc, &hash);
			}
			doc.emit(chip, MarkdownAction::Commit(hash.clone()));
		});
	}

	/// Makes code span `code` copy `text` on a plain click
	/// ([`Hooks::copy_code`]): one press with no modifier that left nothing
	/// selected (a drag selects instead; a double click's second press
	/// selects the span), on a span outside a link that did not land on one
	/// a host drew in it (`[href]`, `[data-href]`: a file path or URL that
	/// opens). It reads `.copied` for [`COPIED_MS`].
	fn copyable(&mut self, code: NodeId, text: String) {
		self.doc.add_class(code, "copyable");
		let on_copy = self.hooks.on_copy.clone();
		self.doc.on_event(code, EventKind::Click, move |doc, ev| {
			let mods = ev.mods;
			if ev.clicks != 1
				|| mods.shift
				|| mods.alt
				|| mods.primary
				|| mods.secondary
				|| doc.closest(code, "a").is_some()
				|| doc
					.closest(ev.target, "[href],[data-href]")
					.is_some_and(|link| doc.ancestors(link).any(|a| a == code))
				|| !stencil_ui::input::selection_text(doc).is_empty()
			{
				return;
			}
			ev.stop();
			code_copied(doc, code, true);
			doc.debounce(code, COPIED_MS, move |doc| code_copied(doc, code, false));
			if let Some(f) = &on_copy {
				f(doc, &text);
			}
			doc.emit(code, MarkdownAction::Copy(text.clone()));
		});
	}

	/// A card group: `div.md-cards > div.md-card` per pane (its title in
	/// `div.md-card-head`, then its blocks), wrapping as many to a row as fit.
	fn cards(&mut self, parent: NodeId, panes: &[Pane]) -> NodeId {
		let group = self.el(parent, Tag::Div, &["md-cards"]);
		for pane in panes {
			let index = self.enter();
			let card = self.el(group, Tag::Div, &["md-card"]);
			if !pane.title.is_empty() {
				let head = self.el(card, Tag::Div, &["md-card-head"]);
				self.written_title(head, &pane.title);
			}
			for b in &pane.blocks {
				self.block(card, b);
			}
			self.record(card, index);
		}
		group
	}

	/// A stepper: `div.md-steps`, its blocks as written and each list's
	/// steps an `ol.md-stepper` of `li.md-step.{done|failed|pending}` (a
	/// numbered node, `span.md-step-n`, numbered straight through the lists,
	/// joined to the next by a connector, beside `div.md-step-body`).
	fn steps(&mut self, parent: NodeId, parts: &[StepsPart]) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["md-steps"]);
		let mut n = 0;
		for part in parts {
			match part {
				StepsPart::Block(b) => {
					self.block(wrap, b);
				},
				StepsPart::Steps(steps) => {
					let index = self.enter();
					let list = self.el(wrap, Tag::Ol, &["md-stepper"]);
					for step in steps {
						n += 1;
						let item_index = self.enter();
						let li = self.el(list, Tag::Li, &["md-step", step.status.class()]);
						let num = self.el(li, Tag::Span, &["md-step-n"]);
						self.doc.set_attr(num, "aria-hidden", "true");
						self.text(num, &n.to_string());
						let body = self.el(li, Tag::Div, &["md-step-body"]);
						for b in &step.blocks {
							self.block(body, b);
						}
						self.record(li, item_index);
					}
					self.record(list, index);
				},
			}
		}
		wrap
	}

	/// A tile set: `div.md-stats-block`, the blocks around it as written,
	/// the tiles a wrapping `div.md-stats` grid of `div.md-stat` (the value
	/// large in `div.md-stat-value`, after the before struck through in
	/// `del.md-stat-from` and before the delta chip `span.md-stat-delta`; the
	/// label under it in `div.md-stat-label`).
	fn stats(
		&mut self,
		parent: NodeId,
		before: &[Block],
		tiles: &[Tile],
		after: &[Block],
	) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["md-stats-block"]);
		for b in before {
			self.block(wrap, b);
		}
		if !tiles.is_empty() {
			let index = self.enter();
			let grid = self.el(wrap, Tag::Div, &["md-stats"]);
			for tile in tiles {
				let item_index = self.enter();
				let el = self.el(grid, Tag::Div, &["md-stat"]);
				let value = self.el(el, Tag::Div, &["md-stat-value"]);
				if let Some(from) = &tile.from {
					let s = self.el(value, Tag::Del, &["md-stat-from"]);
					self.written_title(s, from);
				}
				if let Some(to) = &tile.value {
					let span = self.el(value, Tag::Span, &["md-stat-to"]);
					self.written_title(span, to);
				}
				if let Some(delta) = tile.delta {
					let chip = self.el(value, Tag::Span, &["md-stat-delta"]);
					self.text(chip, &stencil_markdown::html::delta_text(delta));
				}
				if let Some(label) = &tile.label {
					let el_label = self.el(el, Tag::Div, &["md-stat-label"]);
					self.written_title(el_label, label);
				}
				for b in &tile.blocks {
					self.block(el, b);
				}
				self.record(el, item_index);
			}
			self.record(grid, index);
		}
		for b in after {
			self.block(wrap, b);
		}
		wrap
	}

	/// A tree: `div.md-tree-block`, the blocks around it as written, the
	/// nodes a `ul.md-tree` ([`Self::tree_nodes`]).
	fn tree(
		&mut self,
		parent: NodeId,
		before: &[Block],
		nodes: &[TreeNode],
		after: &[Block],
	) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["md-tree-block"]);
		for b in before {
			self.block(wrap, b);
		}
		self.tree_nodes(wrap, nodes);
		for b in after {
			self.block(wrap, b);
		}
		wrap
	}

	/// `ul.md-tree > li.md-node` per node: `div.md-node-row` (a directory's
	/// chevron, a folder or file icon, the label), `div.md-node-body` (its
	/// blocks), then its children's `ul.md-tree`. Directories (`.dir`) start
	/// `.open` (or as the reader left them in an earlier render) and their
	/// row (click, Space, Enter) folds them.
	fn tree_nodes(&mut self, parent: NodeId, nodes: &[TreeNode]) {
		if nodes.is_empty() {
			return;
		}
		let index = self.enter();
		let list = self.el(parent, Tag::Ul, &["md-tree"]);
		for node in nodes {
			let item_index = self.enter();
			let li = self.el(list, Tag::Li, &["md-node"]);
			let row = self.el(li, Tag::Div, &["md-node-row"]);
			if node.dir {
				self.icon(row, Icon::ChevR, &["md-chev"]);
				self.icon(row, Icon::Folder, &["md-node-ic"]);
			} else {
				self.icon(row, Icon::File, &["md-node-ic"]);
			}
			let label = self.el(row, Tag::Span, &["md-node-label"]);
			if let Some(text) = &node.label {
				self.written_title(label, text);
			}
			if !node.blocks.is_empty() {
				let body = self.el(li, Tag::Div, &["md-node-body"]);
				for b in &node.blocks {
					self.block(body, b);
				}
			}
			self.tree_nodes(li, &node.children);
			for b in &node.after {
				self.block(li, b);
			}
			if node.dir {
				self.dir_toggle(li, row);
			}
			self.record(li, item_index);
		}
		self.record(list, index);
	}

	/// Makes tree directory `li` fold on its `row`, open at first.
	fn dir_toggle(&mut self, li: NodeId, row: NodeId) {
		let at = self.dir;
		self.dir += 1;
		let picks = self.picks.clone();
		let open = picks
			.as_ref()
			.and_then(|p| p.borrow().nodes.get(at).copied().flatten())
			.unwrap_or(true);
		self.doc.add_class(li, "dir");
		self.doc.toggle_class(li, "open", open);
		self.doc.set_attr(row, "role", "button");
		self.doc.set_attr(row, "tabindex", "0");
		self
			.doc
			.set_attr(row, "aria-expanded", if open { "true" } else { "false" });
		self.on_press(row, move |doc| {
			let open = !doc.has_class(li, "open");
			doc.toggle_class(li, "open", open);
			doc.set_attr(row, "aria-expanded", if open { "true" } else { "false" });
			if let Some(picks) = &picks {
				pick(&mut picks.borrow_mut().nodes, at, open);
			}
		});
	}

	/// A diff fence's file sections ([`stencil_markdown::diff_files`]):
	/// `div.md-diff > div.md-diff-file` each, its head (`div.md-diff-head`:
	/// the path, a location link to the first hunk's new line or the file),
	/// then its rows twice, side by side (`div.md-diff-split`, a row per
	/// pair) and unified (`div.md-diff-unified`), the file's width showing
	/// one: side by side only where each half holds the file's widest row
	/// unwrapped (`--md-diff-cells`, [`diff_cells`]). A file that only adds
	/// or only removes lines starts unified (`.unified`): side by side would
	/// leave one half blank. A fence still `arriving` (streaming, unclosed)
	/// draws its rows unified alone (`.unified`, no toggle): the lines so far
	/// cannot tell whether side by
	/// side will fit, so the layout settles once, as the fence closes.
	/// Paired changed lines mark their changed words (`span.md-dw`,
	/// [`stencil_diff::emphasis`]); the indentation all of a file's lines
	/// share is dropped ([`shared_indent`]), the number column holds the
	/// file's widest line number (`--md-dn`, its digits), and a file without
	/// line numbers (no `@@` header) draws no number column (`.nonum`). A file
	/// with a path is highlighted in its language, each hunk on its own. With
	/// [`Hooks::diff_tools`] the head ends in the layout toggle
	/// ([`Self::diff_layout`]).
	fn diff(&mut self, parent: NodeId, files: &[DiffFile], arriving: bool) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["md-diff"]);
		for file in files {
			let section = self.el(wrap, Tag::Div, &["md-diff-file"]);
			let digits = number_digits(file);
			self.doc.toggle_class(section, "nonum", digits.is_none());
			if let Some(digits) = digits {
				self
					.doc
					.style(section)
					.var("--md-dn", digits.format_into(&mut NumBuffer::new()));
			}
			let changes = |kind| {
				file
					.hunks
					.iter()
					.flat_map(|h| &h.lines)
					.any(|l| l.kind == kind)
			};
			let one_sided = !(changes(DiffLineKind::Add) && changes(DiffLineKind::Del));
			self
				.doc
				.toggle_class(section, "unified", arriving || one_sided);
			let head = self.el(section, Tag::Div, &["md-diff-head"]);
			let name = self.el(head, Tag::Span, &["md-diff-path"]);
			if let Some(path) = file.path {
				let href = match file.hunks.iter().find_map(|h| h.new_start) {
					Some(line) => format!("{path}#L{}", line.max(1)),
					None => path.to_owned(),
				};
				self.loc_chip(name, &href);
			}
			self.text(name, file.path.unwrap_or("diff"));
			if self.hooks.diff_tools && !arriving {
				self.diff_layout(section, head, one_sided);
			}
			let rows = diff_rows(file);
			let layout: Vec<layout::Row> = rows.iter().map(|r| r.row).collect();
			let mut draw = DiffDraw {
				texts: file.path.map(|_| diff_texts(&rows)),
				indent: shared_indent(file),
				rows,
			};
			if !arriving {
				self
					.doc
					.style(section)
					.var("--md-diff-cells", diff_cells(file, draw.indent, digits).as_str());
				let split = self.el(section, Tag::Div, &["md-diff-split"]);
				for vis in layout::split(&layout).vis {
					self.diff_vis(split, &mut draw, vis);
				}
			}
			let unified = self.el(section, Tag::Div, &["md-diff-unified"]);
			for vis in layout::unified(&layout).vis {
				self.diff_vis(unified, &mut draw, vis);
			}
			if let Some((path, texts)) = file.path.zip(draw.texts) {
				for text in texts {
					self.highlight(Grammar::Path(path.to_owned()), text);
				}
			}
		}
		wrap
	}

	/// Highlights `text` in the background with the view's next retained
	/// fill.
	fn highlight(&mut self, grammar: Grammar, text: impl Into<highlight::Excerpt>) {
		if self.code_index == self.highlights.len() {
			self.highlights.push(highlight::Fill::default());
		}
		self.highlights[self.code_index].set(self.doc, grammar, text);
		self.code_index += 1;
	}

	/// A diff head's layout toggle, as the git block's: `span.md-lay` of a
	/// unified (`.md-lay-u`) and a side by side (`.md-lay-s`) icon button,
	/// the shown layout's `.on` (first `unified`, else side by side). The
	/// choice belongs to this file.
	fn diff_layout(&mut self, section: NodeId, head: NodeId, unified: bool) {
		let group = self.el(head, Tag::Span, &["md-lay"]);
		for (choice, icon, class) in
			[(true, Icon::Unified, "md-lay-u"), (false, Icon::Split, "md-lay-s")]
		{
			let button = IconButton::default()
				.icon(icon)
				.label(layout_word(choice))
				.mount_in(self.doc, group);
			self.doc.add_class(button, class);
			set_local_text(self.doc, button, LocalText::Layout(choice));
			self.doc.on_event(button, EventKind::Click, move |doc, _| {
				doc.toggle_class(section, "unified", choice);
				mark_layout(doc, group, choice);
			});
		}
		mark_layout(self.doc, group, unified);
	}

	/// Draws visual row `vis` of a diff into `parent`.
	fn diff_vis(&mut self, parent: NodeId, draw: &mut DiffDraw<'_>, vis: layout::Vis) {
		let DiffDraw { rows, indent, texts } = draw;
		let (old_text, new_text) = match texts {
			Some([old, new]) => (Some(old), Some(new)),
			None => (None, None),
		};
		match vis {
			layout::Vis::Hunk { row, .. } => {
				let sep = self.el(parent, Tag::Div, &["md-dsep"]);
				self.text(sep, rows[row].header.unwrap_or("⋯"));
			},
			layout::Vis::Line { row, side } => {
				let r = &rows[row];
				match side {
					layout::Side::Old => self.diff_cell(parent, r.old.as_ref(), indent, "del", old_text),
					layout::Side::New => self.diff_cell(parent, r.new.as_ref(), indent, "add", new_text),
					layout::Side::Both => {
						self.diff_cell(parent, r.new.as_ref(), indent, "ctx", new_text)
					},
				}
			},
			layout::Vis::Pair { row } => {
				let r = &rows[row];
				let line = self.el(parent, Tag::Div, &["md-dr"]);
				let context = r.row.kind == layout::Kind::Context;
				let del = if context { "ctx" } else { "del" };
				let add = if context { "ctx" } else { "add" };
				self.diff_cell(line, r.old.as_ref(), indent, del, old_text);
				self.diff_cell(line, r.new.as_ref(), indent, add, new_text);
			},
			_ => {},
		}
	}

	/// One side of a diff row: `div.md-dl.{class}` (`.nil` without a line)
	/// with its number, marker, indentation past the file's shared `indent`
	/// (`span.md-di`, so a wrapped line continues under its text) and text,
	/// its changed words marked; `text` gains the elements drawing it.
	fn diff_cell(
		&mut self,
		parent: NodeId,
		cell: Option<&DiffCell<'_>>,
		indent: &str,
		class: &str,
		mut text: Option<&mut highlight::Excerpt>,
	) {
		let Some(&DiffCell { line, index, number, ref spans }) = cell else {
			self.el(parent, Tag::Div, &["md-dl", "nil"]);
			return;
		};
		let el = self.el(parent, Tag::Div, &["md-dl", class]);
		let n = self.el(el, Tag::Span, &["md-dn"]);
		if let Some(number) = number {
			self.text(n, &number.to_string());
		}
		let marker = self.el(el, Tag::Span, &["md-dm"]);
		self.text(marker, match class {
			"add" => "+",
			"del" => "-",
			_ => " ",
		});
		let body = line.text.trim_start_matches([' ', '\t']);
		let mut at = line.text.len() - body.len();
		// A blank line may hold less than the shared indentation.
		let shared = common_prefix(line.text, indent);
		if at > shared {
			let own = self.el(el, Tag::Span, &["md-di"]);
			self.text(own, &line.text[shared..at]);
		}
		let mut draw = |b: &mut Self, node: NodeId, range: Range<usize>| {
			b.text(node, &line.text[range.clone()]);
			if let Some(text) = &mut text {
				text
					.parts
					.push(highlight::Part { node, line: index, range });
			}
		};
		let end = line.text.len();
		let own = self.el(el, Tag::Span, &["md-dt"]);
		if spans.is_empty() {
			draw(self, own, at..end);
			return;
		}
		// Emphasis never covers the indentation.
		for span in spans {
			let plain = self.el(own, Tag::Span, &[]);
			draw(self, plain, at..span.start);
			let em = self.el(own, Tag::Span, &["md-dw"]);
			draw(self, em, span.clone());
			at = span.end;
		}
		let plain = self.el(own, Tag::Span, &[]);
		draw(self, plain, at..end);
	}

	/// A column group: `div.md-columns > div.md-column` per pane, side by
	/// side at equal widths until the column is too narrow, then stacked; a
	/// titled column's title heads it (`div.md-column-title`).
	fn columns(&mut self, parent: NodeId, panes: &[Pane]) -> NodeId {
		let group = self.el(parent, Tag::Div, &["md-columns"]);
		for pane in panes {
			let index = self.enter();
			let column = self.el(group, Tag::Div, &["md-column"]);
			if !pane.title.is_empty() {
				let head = self.el(column, Tag::Div, &["md-column-title"]);
				self.written_title(head, &pane.title);
			}
			for b in &pane.blocks {
				self.block(column, b);
			}
			self.record(column, index);
		}
		group
	}

	/// Runs `f` when `el` is clicked, or focused and Space or Enter (no
	/// modifier) is pressed: a disclosure's summary.
	fn on_press(&mut self, el: NodeId, f: impl Fn(&mut Document) + 'static) {
		let f = Rc::new(f);
		let click = Rc::clone(&f);
		self
			.doc
			.on_event(el, EventKind::Click, move |doc, _| click(doc));
		self.doc.on_event(el, EventKind::KeyDown, move |doc, ev| {
			if matches!(ev.key, Some(Key::Space | Key::Enter))
				&& !(ev.mods.primary || ev.mods.secondary || ev.mods.alt)
			{
				ev.prevent();
				ev.stop();
				f(doc);
			}
		});
	}

	/// Records borrowed source bytes without allocating a source-map tree.
	fn visible_text(&mut self, text: &str) {
		if text.is_empty() {
			return;
		}
		let Some(source) = &self.backing else {
			return;
		};
		let Some(range) = source.substr_range(text) else {
			return;
		};
		self.include(range.start..range.end);
	}

	/// The bytes of `text` in the source backing, the first occurrence after
	/// everything drawn so far.
	fn locate(&self, text: &str) -> Option<Range<usize>> {
		let source = self.backing.as_ref()?;
		let at = self.scan + source.get(self.scan..)?.find(text)?;
		Some(at..at + text.len())
	}

	/// Counts source bytes `range` as drawn by the current top-level block.
	fn include(&mut self, range: Range<usize>) {
		self.scan = self.scan.max(range.end);
		match &mut self.drawn {
			Some(drawn) => {
				drawn.start = drawn.start.min(range.start);
				drawn.end = drawn.end.max(range.end);
			},
			None => self.drawn = Some(range),
		}
	}

	/// The bytes of `text` in the source backing, when it is a slice of it.
	fn source_of(&self, text: &str) -> Option<Range<usize>> {
		self.backing?.substr_range(text).map(Into::into)
	}

	/// Records `roots` as drawing source bytes `src` ([`Built::origins`]),
	/// `exact` when their text is those bytes as written; unknown bytes
	/// (`None`) are taken as none, after what was drawn so far. Only a
	/// build from a source backing records them.
	fn origin(&mut self, roots: &[NodeId], src: Option<Range<usize>>, exact: bool) {
		if self.backing.is_none() {
			return;
		}
		let exact = exact && src.is_some();
		let src = src.unwrap_or(self.scan..self.scan);
		self.out.origins.push(roots, src, exact);
	}

	/// Records the nodes appended to `parent` since it had `before`
	/// children as drawing `text`, a slice of the source backing, as
	/// written ([`Self::origin`]).
	fn origin_since(&mut self, parent: NodeId, before: usize, text: &str) {
		if self.backing.is_none() {
			return;
		}
		let src = self.source_of(text);
		let exact = src.is_some();
		let src = src.unwrap_or(self.scan..self.scan);
		let roots = self.doc.children(parent).get(before..).unwrap_or_default();
		self.out.origins.push(roots, src, exact);
	}

	/// Appends a text node drawing source text ([`Self::draw_source`]),
	/// recording where it comes from ([`Self::origin`]).
	fn source_text(&mut self, parent: NodeId, text: &str) {
		if let Some(node) = self.draw_source(parent, text) {
			let src = self.source_of(text);
			self.origin(&[node], src, true);
		}
	}

	/// Appends a text node drawing source text (none for empty text): with
	/// a sink, it records the text runs it draws (skipping the markers
	/// between them).
	fn draw_source(&mut self, parent: NodeId, text: &str) -> Option<NodeId> {
		self.visible_text(text);
		if text.is_empty() {
			return None;
		}
		let node = self.doc.append_text(parent, text);
		let Some(sink) = &mut self.sink else {
			return Some(node);
		};
		let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
		let mut at = 0;
		while at < len {
			let Some(run) = sink.map.runs.get(self.run) else {
				debug_assert!(false, "text past the source map's runs");
				return Some(node);
			};
			if run.is_text() {
				sink
					.runs
					.push((node, u32::try_from(self.run).unwrap_or(u32::MAX), at));
				at += run.width(sink.src);
			} else {
				debug_assert!(run.kind == RunKind::Marker, "text drawn over {:?}", run.kind);
			}
			self.run += 1;
		}
		Some(node)
	}

	/// Records `el` as drawing the next atom or hard break (skipping
	/// markers).
	fn unit(&mut self, el: NodeId) {
		let Some(sink) = &mut self.sink else {
			return;
		};
		while let Some(run) = sink.map.runs.get(self.run) {
			self.run += 1;
			if run.kind != RunKind::Marker {
				debug_assert!(!run.is_text(), "an element drawn over text");
				sink
					.runs
					.push((el, u32::try_from(self.run - 1).unwrap_or(u32::MAX), 0));
				return;
			}
		}
		debug_assert!(false, "an element past the source map's runs");
	}

	/// Appends a decorative icon (`svg.ico[aria-hidden]`) with extra
	/// `classes` to `parent`; returns the `svg`.
	pub fn icon(&mut self, parent: NodeId, icon: impl IconSet, classes: &[&str]) -> NodeId {
		let svg = decorative_icon(self.doc, icon, parent);
		for class in classes {
			self.doc.add_class(svg, class);
		}
		svg
	}

	/// Appends callout `kind`'s icon (`svg.co-ic`, [`CalloutKind::icon`]: a
	/// note informs, a tip a lightbulb, important a bubble's exclamation, a
	/// warning a triangle, caution a stop octagon, an insight a star) to
	/// `parent`; returns the `svg`.
	pub fn callout_icon(&mut self, parent: NodeId, kind: CalloutKind) -> NodeId {
		let icon = match kind {
			CalloutKind::Note => Icon::Info,
			CalloutKind::Tip => Icon::Lightbulb,
			CalloutKind::Important => Icon::MessageAlert,
			CalloutKind::Warning => Icon::Warn,
			CalloutKind::Caution => Icon::OctagonAlert,
			CalloutKind::Insight => Icon::Star,
		};
		self.icon(parent, icon, &["co-ic"])
	}

	/// Appends display formula `tex` (`div.math-display`, typeset) to
	/// `parent`; returns the `div`.
	pub fn math_block(&mut self, parent: NodeId, tex: &str) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["math-display"]);
		self.formula(wrap, tex, Style::Display);
		wrap
	}

	/// Appends inline formula `tex` (`span.math`, `.display` for a display
	/// span, typeset on the text's baseline) to `parent`; returns the `span`.
	pub fn inline_math(&mut self, parent: NodeId, tex: &str, display: bool) -> NodeId {
		let (classes, style): (&[&str], _) = if display {
			(&["math", "display"], Style::Display)
		} else {
			(&["math"], Style::Inline)
		};
		let span = self.el(parent, Tag::Span, classes);
		if let Some((svg, depth)) = self.formula(span, tex, style) {
			// An atomic inline's baseline is its bottom margin edge: lower it
			// by the depth so the formula's baseline sits on the text's.
			// `vertical-align` (unlike a negative margin) keeps the depth
			// inside the line box, so deep formulas push the next line down
			// instead of overlapping it.
			self
				.doc
				.style(svg)
				.set(P::VerticalAlign, Length::Em(-depth));
		}
		span
	}

	/// Appends one block; returns its outermost element.
	fn block(&mut self, parent: NodeId, block: &Block) -> NodeId {
		let index = self.enter();
		let el = match block {
			Block::Heading { level, id, content } => {
				let (tag, class): (Tag, &[&str]) = match level {
					1 => (Tag::H1, &[]),
					2 => (Tag::H2, &[]),
					3 => (Tag::H3, &[]),
					4 => (Tag::H4, &[]),
					5 => (Tag::H4, &["h5"]),
					_ => (Tag::H4, &["h6"]),
				};
				let h = self.el(parent, tag, class);
				self.doc.set_attr(h, "id", format!("h-{id}"));
				// What a link's `#fragment` names it by, as GitHub does.
				self
					.doc
					.set_attr(h, "data-anchor", stencil_markdown::anchor::heading_slug(content));
				self.content(h, content);
				h
			},
			Block::Paragraph(content) => {
				let p = self.el(parent, Tag::P, &[]);
				self.content(p, content);
				p
			},
			Block::List { start, tight, tasks, items } => {
				let list = self.list(parent, *start, ListShape { tight: *tight, tasks: *tasks }, items);
				self.doc.toggle_class(list, "rtl", block.reads_rtl());
				list
			},
			Block::Callout { kind, title, blocks } => {
				let callout = self.el(parent, Tag::Div, &["callout", kind.class()]);
				self.callout_icon(callout, *kind);
				let body = self.el(callout, Tag::Div, &["co-body"]);
				let head = self.el(body, Tag::Div, &["co-title"]);
				self.title(head, title, LocalText::Callout(*kind));
				if plain(title).trim_end().ends_with(['.', '!', '?', ':', '…']) {
					self.doc.add_class(head, "punct");
				}
				for b in blocks {
					self.block(body, b);
				}
				callout
			},
			Block::Details { summary, blocks } => {
				let (el, head, body) = self.disclosure(parent, false, false);
				self.title(head, summary, LocalText::Details);
				for b in blocks {
					self.block(body, b);
				}
				el
			},
			Block::Tabs(panes) => self.tabs(parent, panes),
			Block::Columns(panes) => self.columns(parent, panes),
			Block::Cards(panes) => self.cards(parent, panes),
			Block::Steps(parts) => self.steps(parent, parts),
			Block::Stats { before, tiles, after } => self.stats(parent, before, tiles, after),
			Block::Tree { before, nodes, after } => self.tree(parent, before, nodes, after),
			Block::Diff { text, .. } if self.inline_only || self.sink.is_some() => {
				self.code_block(parent, index, "diff", text)
			},
			Block::Diff { path, text, closed } => {
				let files = stencil_markdown::diff_files(*path, text);
				if files.is_empty() {
					self.code_block(parent, index, "diff", text)
				} else {
					let el = self.diff(parent, &files, self.streaming && !closed);
					self.unit(el);
					let src = self.source_of(text);
					self.origin(&[el], src, false);
					el
				}
			},
			Block::Quote(blocks) => {
				let quote = self.el(parent, Tag::Blockquote, &[]);
				for b in blocks {
					self.block(quote, b);
				}
				quote
			},
			Block::Table { align, head, rows } => self.table(parent, align, head, rows),
			Block::Code { lang, text, .. } if self.inline_only => self.code(parent, lang, text, false),
			Block::Svg { source, .. } if self.inline_only => self.code(parent, "svg", source, false),
			Block::Mermaid { source, .. } if self.inline_only => {
				self.code(parent, "mermaid", source, false)
			},
			Block::Code { lang, text, closed } if embed::embed(lang).is_some() => {
				self.embed(parent, index, lang, text, *closed)
			},
			Block::Code { lang, text, closed } if let Some(drawing) = Drawing::of(lang, text) => {
				self.drawing(parent, index, drawing, lang, text, *closed)
			},
			Block::Code { lang, text, .. } => self.code_block(parent, index, lang, text),
			Block::Svg { source, closed } => self.svg(parent, index, source, *closed),
			Block::Mermaid { source, closed: false, .. } if self.streaming => {
				self.out.held = true;
				let wrap = self.code(parent, "mermaid", source, false);
				self.unit(wrap);
				wrap
			},
			Block::Mermaid { index: m, source, .. } => {
				let fig = self.mermaid(parent, *m, source);
				self.unit(fig);
				let src = self.source_of(source);
				self.origin(&[fig], src, false);
				fig
			},
			Block::Math { tex } => {
				let wrap = self.math_block(parent, tex);
				self.unit(wrap);
				let src = self.source_of(tex);
				self.origin(&[wrap], src, false);
				wrap
			},
			Block::Html(html) => {
				let div = if let Some(drawn) = markup::html_block(html) {
					self.markup_elements(parent, &drawn.elements)
				} else {
					let div = self.el(parent, Tag::Div, &["md-html"]);
					self.html(div, html);
					div
				};
				self.unit(div);
				let src = self.source_of(html);
				self.origin(&[div], src, true);
				div
			},
			Block::Rule => self.el(parent, Tag::Hr, &[]),
		};
		self.record(el, index);
		el
	}

	/// `renderList`: `ul`/`ol[start]` (`.tasks`), `li` (`.task[.done]` with a
	/// check box: a read-only `role="checkbox"`, or a toggle with
	/// [`Hooks::on_task`]) around `span.li-t`.
	fn list(
		&mut self,
		parent: NodeId,
		start: Option<u64>,
		shape: ListShape,
		items: &[ListItem],
	) -> NodeId {
		let tag = if start.is_some() { Tag::Ol } else { Tag::Ul };
		let list = self.el(parent, tag, if shape.tasks { &["tasks"] } else { &[] });
		let first = start.filter(|&n| n != 1);
		if let Some(n) = first {
			self.doc.set_attr(list, "start", n.to_string());
		}
		if let Some(extra) = start.and_then(|n| extra_digits(n, items.len())) {
			// Markers hang to the left of their items: the margin keeps the
			// longest number starting where a single digit does.
			self
				.doc
				.style(list)
				.set(P::MarginInlineStart, Length::Ch(extra as f32));
		}
		// A long list's items are lazy one by one, like a long code block's
		// line groups: its block alone would lay out every item once shown.
		// Not while it streams: every append builds it again, and its items
		// would start over from their estimates, moving what shows.
		let lazy = self.lazy && !self.streaming && items.len() > FENCE_GROUP;
		for (k, item) in (0_u64..).zip(items) {
			let index = self.enter();
			let (li, cb) = match item.task {
				Some(true) => {
					let li = self.el(list, Tag::Li, &["task", "done"]);
					let cb = self.el(li, Tag::Span, &["cb", "on"]);
					self.icon(cb, Icon::Check, &[]);
					self.checkbox(cb, true, index);
					(li, Some(cb))
				},
				Some(false) => {
					let li = self.el(list, Tag::Li, &["task"]);
					let cb = self.el(li, Tag::Span, &["cb"]);
					self.checkbox(cb, false, index);
					(li, Some(cb))
				},
				None => (self.el(list, Tag::Li, &[]), None),
			};
			if lazy {
				let height = estimate::item_height(item, shape.tight, self.streaming);
				lazy_box(self.doc, li, height);
			}
			self.record(li, index);
			if let Some(n) = first {
				// stencil-ui numbers markers from 1 and ignores `start`: the
				// marker text is the item's own `list-style-type` string.
				self
					.doc
					.style(li)
					.set(P::ListStyleType, Value::Str(format!("{}. ", n.saturating_add(k)).into()));
			}
			let t = self.el(li, Tag::Span, &["li-t"]);
			self.source_row(li, |this| {
				let mut blocks = item.blocks.iter();
				match item.blocks.first() {
					Some(Block::Paragraph(content)) if shape.tight => {
						blocks.next();
						let para = this.enter();
						this.content(t, content);
						this.record(t, para);
					},
					Some(first) => {
						blocks.next();
						this.block(t, first);
					},
					None => {},
				}
				if let Some(cb) = cb {
					// The box is named by its item's leading text.
					let name = this.doc.text_content(t);
					this.doc.set_attr(cb, "aria-label", name.trim().to_owned());
				}
				for b in blocks {
					this.block(t, b);
				}
			});
		}
		list
	}

	/// Makes a task's check box a checkbox in `checked` state: read-only, or
	/// with [`Hooks::on_task`] a focusable toggle (click or Space) for list
	/// item `block`.
	fn checkbox(&mut self, cb: NodeId, checked: bool, block: Option<u32>) {
		self.doc.set_attr(cb, "role", "checkbox");
		self
			.doc
			.set_attr(cb, "aria-checked", if checked { "true" } else { "false" });
		let index = self.task;
		self.task += 1;
		let Some(f) = self.hooks.on_task.clone() else {
			self.doc.set_attr(cb, "aria-readonly", "true");
			return;
		};
		self.doc.set_attr(cb, "tabindex", "0");
		self.doc.add_class(cb, "toggle");
		let toggle = TaskToggle { el: cb, index, block, checked: !checked };
		let on_click = Rc::clone(&f);
		self.doc.on_event(cb, EventKind::Click, move |doc, _| {
			on_click(doc, toggle);
			doc.emit(cb, MarkdownAction::Task(toggle));
		});
		self.doc.on_event(cb, EventKind::KeyDown, move |doc, ev| {
			if matches!(ev.key, Some(Key::Space))
				&& !(ev.mods.primary || ev.mods.secondary || ev.mods.alt)
			{
				ev.prevent();
				ev.stop();
				f(doc, toggle);
				doc.emit(cb, MarkdownAction::Task(toggle));
			}
		});
	}

	/// `div.tbl > table > thead + tbody`, cells aligned per column.
	/// `div.tbl > table > thead + tbody`, cells aligned per column. With
	/// columns of prose ([`detail_columns`]; not in a mapped editor, whose
	/// runs follow the cells in place) the table is `.md-recs`, each row a
	/// record ([`Self::table_record`]), and the head names the columns left
	/// beside it.
	fn table(
		&mut self,
		parent: NodeId,
		align: &[Align],
		head: &[Vec<Inline>],
		rows: &[Vec<Cell>],
	) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["tbl"]);
		let table = self.el(wrap, Tag::Table, &[]);
		let details = if self.sink.is_none() {
			detail_columns(head, rows)
		} else {
			None
		};
		let under = |k: usize| details.as_ref().is_some_and(|d| d.get(k) == Some(&true));
		// An HTML table without a header row has none.
		if !head.is_empty() {
			let thead = self.el(table, Tag::Thead, &[]);
			let tr = self.el(thead, Tag::Tr, &[]);
			for (k, content) in head.iter().enumerate().filter(|&(k, _)| !under(k)) {
				let mut th = self.cell(tr, Tag::Th, align.get(k).copied());
				// The titles' head stands where they do, after the chevrons.
				if k == 0 && details.is_some() {
					th = self.el(th, Tag::Div, &["md-rec-t"]);
				}
				self.content(th, content);
			}
		}
		if let Some(details) = &details {
			self.doc.add_class(table, "md-recs");
			let labels: Vec<Cow<'_, str>> = head.iter().map(|h| plain(h)).collect();
			for row in rows {
				self.table_record(table, align, details, &labels, row);
			}
			return wrap;
		}
		let tbody = self.el(table, Tag::Tbody, &[]);
		for row in rows {
			let tr = self.el(tbody, Tag::Tr, &[]);
			self.source_row(tr, |this| {
				for (k, cell) in row.iter().enumerate() {
					let td = this.cell(tr, Tag::Td, align.get(k).copied());
					this.cell_content(td, cell);
				}
			});
		}
		wrap
	}

	/// Table row `row` as `tbody.md-rec.open > tr.md-sum + tr.md-det`: the
	/// summary row holds the columns not in `details`, its first cell a
	/// chevron beside the title (`div.md-rec-t`); the details row's one cell
	/// lists the `details` columns under their heads (`labels`) in a `dl`.
	/// The first cell (click, Space or Enter) folds the details.
	fn table_record(
		&mut self,
		table: NodeId,
		align: &[Align],
		details: &[bool],
		labels: &[Cow<'_, str>],
		row: &[Cell<'_>],
	) {
		let rec = self.el(table, Tag::Tbody, &["md-rec", "open"]);
		let sum = self.el(rec, Tag::Tr, &["md-sum"]);
		let det = self.el(rec, Tag::Tr, &["md-det"]);
		let td = self.el(det, Tag::Td, &[]);
		let span = details.iter().filter(|&&d| !d).count();
		self.doc.set_attr(td, "colspan", span.to_string());
		let list = self.el(td, Tag::Dl, &[]);
		let mut head = None;
		self.source_row(rec, |this| {
			for (k, cell) in row.iter().enumerate() {
				if details.get(k) == Some(&true) {
					let dt = this.el(list, Tag::Dt, &[]);
					this
						.doc
						.append_text(dt, labels.get(k).map_or("", |l| l.as_ref()));
					let dd = this.el(list, Tag::Dd, &[]);
					this.cell_content(dd, cell);
				} else {
					let td = this.cell(sum, Tag::Td, align.get(k).copied());
					if k == 0 {
						this.icon(td, Icon::ChevR, &["md-chev"]);
						head = Some(td);
						let title = this.el(td, Tag::Div, &["md-rec-t"]);
						this.cell_content(title, cell);
					} else {
						this.cell_content(td, cell);
					}
				}
			}
		});
		let Some(head) = head else {
			return;
		};
		self.doc.set_attr(head, "tabindex", "0");
		self.doc.set_attr(sum, "aria-expanded", "true");
		self.on_press(head, move |doc| {
			let open = !doc.has_class(rec, "open");
			doc.toggle_class(rec, "open", open);
			doc.set_attr(sum, "aria-expanded", if open { "true" } else { "false" });
		});
	}

	/// Draws body cell `cell` into `el`: its inline content, or a severity
	/// pill.
	fn cell_content(&mut self, el: NodeId, cell: &Cell<'_>) {
		match cell {
			Cell::Inline(content) => self.content(el, content),
			Cell::Severity { level, text } => {
				let pill = self.el(el, Tag::Span, &["sev", level.class()]);
				// The colored dot repeats the level the text names.
				let dot = self.el(pill, Tag::I, &[]);
				self.doc.set_attr(dot, "aria-hidden", "true");
				self.source_text(pill, text);
			},
		}
	}

	/// Draws a list item, table row or record `el` with `draw`, recording the
	/// source bytes it draws as its source row ([`Built::source_rows`]; rows
	/// nested in it come first).
	fn source_row(&mut self, el: NodeId, draw: impl FnOnce(&mut Self)) {
		let outer = self.drawn.take();
		draw(self);
		let inner = std::mem::replace(&mut self.drawn, outer);
		if let Some(range) = inner {
			self.out.source_rows.push((range.clone(), el));
			self.include(range);
		}
	}

	/// A `th`/`td` with the column's `text-align` inline style.
	fn cell(&mut self, tr: NodeId, tag: Tag, align: Option<Align>) -> NodeId {
		let cell = self.el(tr, tag, &[]);
		match align {
			Some(Align::Center) => self.doc.set_style(cell, "text-align:center"),
			Some(Align::Right) => self.doc.set_style(cell, "text-align:right"),
			Some(Align::Left) | None => {},
		}
		cell
	}

	/// Code block `text` in language `lang`, the source map's block
	/// `index`: the host's view of it ([`Hooks::on_code`]), else kit's.
	fn code_block(&mut self, parent: NodeId, index: Option<u32>, lang: &str, text: &str) -> NodeId {
		let hooked = self
			.hooks
			.on_code
			.clone()
			.and_then(|f| f(self.doc, &CodeBlock { block: index, lang, text }, parent));
		let el = hooked.unwrap_or_else(|| self.code(parent, lang, text, true));
		self.fence += 1;
		el
	}

	/// `div.code > div.code-head (lang + Copy) + pre > code`, one `span` per
	/// line (newlines between them), highlighted in the background; `mapped`:
	/// the lines are the block's source text (a code block, recorded as a
	/// [`Fence`] with [`Hooks::fences`]).
	fn code(&mut self, parent: NodeId, lang: &str, text: &str, mapped: bool) -> NodeId {
		let wrap = self.el(parent, Tag::Div, &["code"]);
		let head = self.el(wrap, Tag::Div, &["code-head"]);
		let label = self.el(head, Tag::Span, &[]);
		let lang = lang.to_ascii_lowercase();
		self.language(label, &lang);
		let source_range = self.backing.and_then(|source| source.substr_range(text));
		let full: Arc<str> = Arc::from(text);
		let copied = 0..text.len();
		let word = if self.hooks.code_icons {
			Word::Tip
		} else {
			Word::Label
		};
		let copy = self.copy_button(head, word, Arc::clone(&full), copied.clone());
		self.doc.add_class(copy.root, "code-copy");
		let pre = self.el(wrap, Tag::Pre, &[]);
		let code = self.el(pre, Tag::Code, &[]);
		let count = xutf::UnitSet::new(b"\n").count::<xutf::Utf8>(text.as_bytes()) + 1;
		let grouped = self.lazy && count > FENCE_GROUP;
		if grouped {
			// The line groups are blocks, stacked in a block `code`.
			self.doc.set_style(code, "display:block");
		}
		let backed = source_range.is_some();
		let mut lines = Vec::new();
		let mut byte = source_range.map_or(0, |range| range.start);
		let mut parent = code;
		for (row, line) in text.split('\n').enumerate() {
			let source_line = byte..byte + line.len();
			byte += line.len() + 1;
			if row > 0 {
				// The newline ends the line before, in its group.
				let newline = if mapped {
					self.draw_source(parent, "\n")
				} else {
					Some(self.doc.append_text(parent, "\n"))
				};
				if let Some(newline) = newline.filter(|_| backed) {
					let at = source_line.start - 1;
					self.origin(&[newline], Some(at..at + 1), true);
				}
			}
			if grouped && row.is_multiple_of(FENCE_GROUP) {
				parent = self.el(code, Tag::Span, &["md-lines"]);
				let rows = (count - row).min(FENCE_GROUP);
				lazy_box(self.doc, parent, rows as f32 * estimate::CODE_LINE);
			}
			let span = self.el(parent, Tag::Span, &[]);
			// A line the parse normalized (`\r\n` fences) is found in the
			// source after what was drawn before it.
			let located = if backed {
				Some(source_line)
			} else if mapped {
				self.locate(line)
			} else {
				None
			};
			// The line's text, not its nodes: highlighting replaces them.
			if let Some(source_line) = located {
				self.include(source_line.clone());
				self.origin(&[span], Some(source_line.clone()), true);
				self.out.source_rows.push((source_line, span));
			}
			if mapped {
				self.draw_source(span, line);
			} else {
				self.text(span, line);
			}
			if !lang.is_empty() {
				lines.push((span, line.to_owned()));
			}
		}
		if mapped && self.hooks.fences {
			self.out.fences.push(Fence {
				index: self.fence,
				card: wrap,
				head,
				copy: copy.root,
				lang: lang.clone(),
				text: Arc::clone(&full),
				range: copied,
			});
		}
		// A mapped render's sink records the nodes it drew; the fill would
		// replace them, so there the host highlights the runs it mapped itself.
		if !lang.is_empty() && self.sink.is_none() {
			self.highlight(Grammar::Name(lang), lines);
		}
		wrap
	}

	/// Draws code block language `lang` (lowercased; empty for none) in its
	/// head's `label`: its word, or its icon with [`Hooks::code_icons`] when it
	/// has one.
	fn language(&mut self, label: NodeId, lang: &str) {
		let icon = self
			.hooks
			.code_icons
			.then(|| Icon::for_language(if lang.is_empty() { "text" } else { lang }))
			.flatten();
		let Some(icon) = icon else {
			if lang.is_empty() {
				let text = self.doc.append_text(label, "");
				set_local_text(self.doc, text, LocalText::Fence);
			} else {
				self.text(label, lang);
			}
			return;
		};
		self.doc.add_class(label, "code-lang");
		self.doc.set_attr(label, "role", "img");
		if let Some(color) = language_color(lang) {
			self.doc.add_class(label, "tinted");
			self.doc.style(label).var("--lang", &color.to_string());
		}
		self.icon(label, icon, &[]);
		if lang.is_empty() {
			set_local_text(self.doc, label, LocalText::FenceIcon);
		} else {
			name_icon(self.doc, label, lang);
		}
	}

	/// Mounts a Copy button in `head` that hands `text[range]` to
	/// [`Hooks::on_copy`] and reads "Copied" for [`COPIED_MS`]: a code
	/// block's and a figure's, showing its word where `word` says. One that
	/// may be drawn as its icon (any but [`Word::Label`]) is led by the copy
	/// icon, a check while copied; a [`Word::Tip`] one is `.code-icon`.
	fn copy_button(
		&mut self,
		head: NodeId,
		word: Word,
		text: Arc<str>,
		range: Range<usize>,
	) -> ButtonHandle {
		let icon = (word != Word::Label).then_some(Icon::Copy);
		let button = Button::default().icon(icon).sm(true).quiet(true);
		let root = self.doc.create(Tag::Button);
		self.doc.append(head, root);
		let copy = button.mount_into(self.doc, root);
		if word == Word::Tip {
			self.doc.add_class(copy.root, "code-icon");
		}
		let state = LocalText::Copy { label: copy.label, word, copied: false };
		set_local_text(self.doc, copy.root, state);
		let on_copy = self.hooks.on_copy.clone();
		self
			.doc
			.on_event(copy.root, EventKind::Click, move |doc, _| {
				copied_look(doc, copy.root, true);
				doc.debounce(copy.root, COPIED_MS, move |doc| copied_look(doc, copy.root, false));
				let slice = &text[range.clone()];
				if let Some(f) = &on_copy {
					f(doc, slice);
				}
				doc.emit(copy.root, MarkdownAction::Copy(slice.to_owned()));
			});
		copy
	}

	/// `figure.mfig[data-m]`: header (icon, kind, the Source toggle and Copy,
	/// Open when handled, titled like them) and a natural-size diagram body
	/// (`div.mfig-body.mmd`, an image named by the kind, `.mfig-zoom` and
	/// opening as Open does when handled).
	pub fn mermaid(&mut self, parent: NodeId, index: usize, source: &str) -> NodeId {
		let fig = self.el(parent, Tag::Figure, &["mfig"]);
		self.doc.set_attr(fig, "data-m", index.to_string());
		let head = self.el(fig, Tag::Div, &["mfig-head"]);
		self.icon(head, Icon::Diagram, &[]);
		let kind = source.split_whitespace().next().map(Rc::<str>::from);
		let heading = self.el(head, Tag::Span, &[]);
		let heading = self.doc.append_text(heading, "");
		set_local_text(self.doc, heading, LocalText::MermaidHeading(kind.clone()));
		self.el(head, Tag::Span, &["grow"]);
		self.figure_tools(fig, head, "mermaid", source);
		let source: Arc<str> = Arc::from(source);
		let on_open = self.hooks.on_open.clone();
		if let Some(f) = on_open.clone() {
			let button = Button::default()
				.icon(Some(Icon::Open))
				.sm(true)
				.quiet(true);
			let open_root = self.doc.create(Tag::Button);
			self.doc.append(head, open_root);
			let open = button.mount_into(self.doc, open_root);
			self.doc.add_class(open.root, "mfig-open");
			let word = if self.hooks.sources {
				Word::Both
			} else {
				Word::Label
			};
			set_local_text(self.doc, open.root, LocalText::Open { label: open.label, word });
			let source = Arc::clone(&source);
			self
				.doc
				.on_event(open.root, EventKind::Click, move |doc, _| {
					f(doc, index, &source, fig);
					doc.emit(open.root, MarkdownAction::Open {
						index,
						source: source.to_string(),
						figure: fig,
					});
				});
		}
		let body = self.el(fig, Tag::Div, &["mfig-body"]);
		if let Some(f) = on_open {
			self.doc.add_class(body, "mfig-zoom");
			let source = Arc::clone(&source);
			self.doc.on_event(body, EventKind::Click, move |doc, _| {
				f(doc, index, &source, fig);
				doc.emit(body, MarkdownAction::Open { index, source: source.to_string(), figure: fig });
			});
		}
		let label = mermaid_label(kind.as_deref());
		attach_fence(self.doc, body, Arc::clone(&source), label);
		self.doc.set_state(body, LocalText::MermaidLabel(kind));
		self.out.figures.push(Figure { el: fig, source });
		fig
	}

	/// Appends figure `fig`'s Source toggle (`button.mfig-source`) and Copy
	/// (`button.mfig-copy`), each titled with its word, to `head` when the
	/// host asks for them ([`Hooks::sources`]). Pressed, the toggle shows the
	/// fence's `source` in place of the drawing (`figure.mfig.source`) as
	/// `pre.mfig-src`, highlighted as `lang` and built on the first press; its
	/// state lives in the DOM, so a figure drawn again (a new window mounting
	/// it, a restyle) shows its drawing. Copy hands `source` to
	/// [`Hooks::on_copy`].
	pub fn figure_tools(&mut self, fig: NodeId, head: NodeId, lang: &str, source: &str) {
		if !self.hooks.sources {
			return;
		}
		let button = Button::default()
			.icon(Some(Icon::Code))
			.sm(true)
			.quiet(true)
			.on(false);
		let toggle_root = self.doc.create(Tag::Button);
		self.doc.append(head, toggle_root);
		let toggle = button.mount_into(self.doc, toggle_root);
		self.doc.add_class(toggle.root, "mfig-source");
		set_local_text(self.doc, toggle.root, LocalText::Source {
			label:  toggle.label,
			figure: fig,
		});
		let lang = lang.to_ascii_lowercase();
		let source: Arc<str> = Arc::from(source.strip_suffix('\n').unwrap_or(source));
		let copy = self.copy_button(head, Word::Both, Arc::clone(&source), 0..source.len());
		self.doc.add_class(copy.root, "mfig-copy");
		self
			.doc
			.on_event(toggle.root, EventKind::Click, move |doc, _| {
				let on = !doc.has_class(fig, "source");
				if on
					&& !doc
						.children(fig)
						.iter()
						.any(|&child| doc.has_class(child, "mfig-src"))
				{
					let pre = doc.create(Tag::Pre);
					doc.add_class(pre, "mfig-src");
					doc.append(fig, pre);
					let code = doc.create(Tag::Code);
					doc.append(pre, code);
					let mut lines = Vec::new();
					for (row, line) in source.split('\n').enumerate() {
						if row > 0 {
							doc.append_text(code, "\n");
						}
						let span = doc.create(Tag::Span);
						doc.append(code, span);
						doc.append_text(span, line);
						lines.push((span, line.to_owned()));
					}
					highlight::fill(doc, Grammar::Name(lang.clone()), lines);
				}
				doc.toggle_class(fig, "source", on);
				doc.toggle_class(toggle.root, "on", on);
				doc.set_attr(toggle.root, "aria-pressed", if on { "true" } else { "false" });
				doc.set_attr(toggle.root, "title", source_title(on));
			});
	}

	/// `span.md-img[role=img]` for an image, filled as the host has it and
	/// sized as `size` asks; outside a link, with [`Hooks::on_image_zoom`], a
	/// click on it once drawn reports it (see the module docs).
	pub fn image(
		&mut self,
		parent: NodeId,
		alt: &str,
		src: &str,
		title: Option<&str>,
		size: ImageSize,
	) -> NodeId {
		let el = self.el(parent, Tag::Span, &["md-img"]);
		// GitHub's theme variants: `logo-dark.png#gh-dark-mode-only` shows
		// in the dark appearance only, its `-light-` twin in the light one.
		if src.ends_with("#gh-dark-mode-only") {
			self.doc.add_class(el, "md-gh-dark");
		} else if src.ends_with("#gh-light-mode-only") {
			self.doc.add_class(el, "md-gh-light");
		}
		self.doc.set_attr(el, "role", "img");
		let name = if alt.is_empty() { file_name(src) } else { alt };
		self.doc.set_attr(el, "aria-label", name.to_owned());
		self
			.doc
			.set_attr(el, "title", title.unwrap_or(src).to_owned());
		let source: Rc<str> = Rc::from(src);
		if let Some(f) = self.hooks.on_image_zoom.clone()
			&& self.doc.closest(parent, "a,.ilink").is_none()
		{
			self.doc.add_class(el, "md-img-zoom");
			let (src, name) = (Rc::clone(&source), Rc::<str>::from(name));
			self.doc.on_event(el, EventKind::Click, move |doc, _| {
				// A chip (loading, missing) has nothing to show large.
				if doc.has_class(el, "framed") {
					f(doc, ImageZoom { src: &src, name: &name });
					doc.emit(el, MarkdownAction::ImageZoom {
						src:  src.to_string(),
						name: name.to_string(),
					});
				}
			});
		}
		let slot = Slot::new(el, source, if alt.is_empty() { src } else { alt }, size);
		self.out.images.0.extend(fill(self.doc, self.hooks, slot));
		el
	}

	/// Typesets `tex` into `host`: an `svg` sized in em (returned with the
	/// formula's depth), or on failure `code.math-err` showing the source.
	/// `host` keeps the TeX in `data-tex` (a context menu's Copy TeX); the
	/// svg copies as it in a text selection, delimited (its copy text).
	fn formula(&mut self, host: NodeId, tex: &str, style: Style) -> Option<(NodeId, f32)> {
		mount_formula(self.doc, host, tex, style)
	}

	/// Appends a color chip (`span.chip` painted `color`).
	fn chip(&mut self, parent: NodeId, color: Rgba8) {
		let chip = self.el(parent, Tag::Span, &["chip"]);
		self.doc.set_attr(chip, "aria-hidden", "true");
		self
			.doc
			.style(chip)
			.set(P::BackgroundColor, Rgba::from(color));
	}

	/// The inline content of a block (paragraph, heading, cell, tight item):
	/// hard breaks nested in emphasis or links are hoisted to this level (the
	/// element split around them) so each becomes a block-level `span.br`.
	fn content(&mut self, parent: NodeId, nodes: &[Inline]) {
		// Inline HTML reads as README HTML does (a mapped editor keeps its
		// source: its runs are the tags).
		let folded = if self.sink.is_none() {
			markup::fold(nodes)
		} else {
			None
		};
		let nodes = folded.as_deref().unwrap_or(nodes);
		if nodes.iter().any(nested_break) {
			self.inlines(parent, &hoist_breaks(nodes));
		} else {
			self.inlines(parent, nodes);
		}
	}

	/// A pill for the tag `pill`: a thinking face and the label, tinted in its
	/// tone. Returns the pill and its label.
	fn pill(&mut self, parent: NodeId, pill: Pill) -> (NodeId, NodeId) {
		let span = self.el(parent, Tag::Span, &["md-pill", pill.tone().class()]);
		let label = self.el(span, Tag::B, &[]);
		let face = self.el(label, Tag::I, &[]);
		self.doc.set_attr(face, "aria-hidden", "true");
		thinking::attach(self.doc, face);
		self.text(label, pill.label());
		(span, label)
	}

	/// Inline nodes.
	fn inlines(&mut self, parent: NodeId, nodes: &[Inline]) {
		for node in nodes {
			match node {
				Inline::Text(t)
				| Inline::Html(t)
				| Inline::Code { text: t, .. }
				| Inline::Math { tex: t, .. } => self.visible_text(t),
				Inline::Swatch { text, .. } => self.visible_text(text),
				Inline::Pill { text, .. } | Inline::Note { tag: text, .. } => self.visible_text(text),
				_ => {},
			}
			match node {
				Inline::Text(t) => match self.hooks.on_prose.clone() {
					Some(f) if !t.is_empty() && self.sink.is_none() => {
						let before = self.doc.children(parent).len();
						f(self.doc, parent, t);
						self.origin_since(parent, before, t);
					},
					_ => self.source_text(parent, t),
				},
				Inline::Html(t) => {
					if !t.is_empty() {
						let span = self.el(parent, Tag::Span, &["md-ihtml"]);
						self.html(span, t);
						self.unit(span);
						let src = self.source_of(t);
						self.origin(&[span], src, true);
					}
				},
				Inline::SoftBreak => self.source_text(parent, " "),
				Inline::Break => {
					let br = self.el(parent, Tag::Span, &["br"]);
					self.doc.set_attr(br, "aria-hidden", "true");
					self.unit(br);
				},
				// A code span that is only a pill tag draws as the tag in prose
				// does (a mapped editor keeps its source).
				Inline::Code { text, .. }
					if self.sink.is_none()
						&& let Some(tag) = Pill::in_code(text) =>
				{
					self.inlines(parent, &[tag]);
				},
				Inline::Code { text, path, swatch } => {
					let reference = *path && !self.inline_only;
					let commit = !*path
						&& swatch.is_none()
						&& !self.inline_only
						&& is_commit_hash(text)
						&& self.doc.closest(parent, "a,.ilink").is_none();
					// A commit chip is a link, drawn and colored as links are.
					let code = match (commit, reference) {
						(true, _) => self.el(parent, Tag::A, &[]),
						(false, true) => self.el(parent, Tag::Code, &["ref"]),
						(false, false) => self.el(parent, Tag::Code, &[]),
					};
					if reference {
						match stencil_markdown::location(text) {
							Some(loc) => self.loc_chip(code, &loc.href(text)),
							None => self
								.doc
								.set_attr(code, "data-go", text.clone().into_owned()),
						}
					}
					if commit {
						self.commit_chip(code, text);
					}
					if let Some(color) = swatch {
						self.chip(code, *color);
					}
					// Newlines draw as spaces: the text keeps the source's length.
					let drawn = text.replace('\n', " ");
					let before = self.doc.children(code).len();
					match self.hooks.on_code_span.clone() {
						Some(f) if !drawn.is_empty() && self.sink.is_none() => {
							f(self.doc, code, &drawn);
						},
						_ => {
							self.draw_source(code, &drawn);
						},
					}
					self.origin_since(code, before, text);
					if self.hooks.copy_code && !reference && !commit && self.sink.is_none() {
						self.copyable(code, text.clone().into_owned());
					}
				},
				Inline::Swatch { color, text } => {
					let swatch = self.el(parent, Tag::Span, &["swatch"]);
					self.chip(swatch, *color);
					self.text(swatch, text);
					self.unit(swatch);
					let src = self.source_of(text);
					self.origin(&[swatch], src, true);
				},
				Inline::Pill { pill, text } => {
					let (span, _) = self.pill(parent, *pill);
					self.unit(span);
					let src = self.source_of(text);
					self.origin(&[span], src, false);
				},
				// A mapped editor keeps a note's source.
				Inline::Note { tag, content, closed, .. } if self.sink.is_some() => {
					self.source_text(parent, tag);
					self.inlines(parent, content);
					if *closed {
						self.source_text(parent, "]");
					}
				},
				Inline::Note { pill, tag, content, .. } => {
					let (span, label) = self.pill(parent, *pill);
					let src = self.source_of(tag);
					self.origin(&[label], src, false);
					self.inlines(span, &join_lines(content));
				},
				Inline::Link { content, href, title, .. } if self.inline_only => {
					let span = self.el(parent, Tag::Span, &[]);
					self
						.doc
						.set_attr(span, "title", link_title(title.as_deref(), href));
					self.inlines(span, content);
				},
				// A bare file location: its chip.
				Inline::Link { content, href, internal: true, .. }
					if let [Inline::Text(t)] = content.as_slice()
						&& stencil_markdown::location(t).is_some() =>
				{
					let code = self.el(parent, Tag::Code, &["ref"]);
					self.loc_chip(code, href);
					self.inlines(code, content);
				},
				Inline::Link { content, href, title, internal: true } => {
					let link = self.el(parent, Tag::Span, &["ilink"]);
					self
						.doc
						.set_attr(link, "data-go", href.clone().into_owned());
					self.doc.set_attr(link, "role", "link");
					self
						.doc
						.set_attr(link, "title", link_title(title.as_deref(), href));
					self.inlines(link, content);
				},
				Inline::Link { content, href, title, internal: false } => {
					let link = self.el(parent, Tag::A, &[]);
					self.doc.set_attr(link, "href", href.clone().into_owned());
					self.doc.set_attr(link, "target", "_blank");
					self.doc.set_attr(link, "rel", "noreferrer");
					self
						.doc
						.set_attr(link, "title", link_title(title.as_deref(), href));
					self.inlines(link, content);
				},
				Inline::Image { alt, src, title, size, .. } => {
					let img = self.image(parent, alt, src, title.as_deref(), *size);
					self.unit(img);
					// Bytes inside the image's source: a copy takes it whole.
					let bytes = self.source_of(src);
					self.origin(&[img], bytes, false);
				},
				Inline::Strong(c) => {
					let el = self.el(parent, Tag::Strong, &[]);
					self.inlines(el, c);
				},
				Inline::Em(c) => {
					let el = self.el(parent, Tag::Em, &[]);
					self.inlines(el, c);
				},
				Inline::Del(c) => {
					let el = self.el(parent, Tag::Del, &[]);
					self.inlines(el, c);
				},
				Inline::Math { tex, display } => {
					let span = self.inline_math(parent, tex, *display);
					self.unit(span);
					let src = self.source_of(tex);
					self.origin(&[span], src, false);
				},
			}
		}
	}
}

/// One aligned row of a diff file section: its layout row, the hunk
/// header of a hunk row, and each side's line.
struct DiffRow<'a> {
	/// What the layout aligns.
	row:    layout::Row,
	/// A hunk row's header.
	header: Option<&'a str>,
	/// The old side's line.
	old:    Option<DiffCell<'a>>,
	/// The new side's line.
	new:    Option<DiffCell<'a>>,
}

/// A line on one side of a [`DiffRow`].
struct DiffCell<'a> {
	/// The line.
	line:   &'a DiffLine<'a>,
	/// Its index among the side's lines ([`diff_texts`]).
	index:  usize,
	/// Its number on the side.
	number: Option<u32>,
	/// Its changed bytes (a paired change, [`stencil_diff::emphasis`]).
	spans:  Vec<Range<usize>>,
}

/// A diff file section being drawn.
struct DiffDraw<'a> {
	/// Its rows.
	rows:   Vec<DiffRow<'a>>,
	/// The indentation its drawn lines drop ([`shared_indent`]).
	indent: &'a str,
	/// The old and the new side's text to highlight, gaining the elements
	/// that draw it; `None` for a file whose language no path tells.
	texts:  Option<[highlight::Excerpt; 2]>,
}

/// The old and the new side's lines of `rows`, breaking off between hunks.
fn diff_texts(rows: &[DiffRow<'_>]) -> [highlight::Excerpt; 2] {
	let mut texts = [highlight::Excerpt::default(), highlight::Excerpt::default()];
	for row in rows {
		for (text, cell) in texts.iter_mut().zip([&row.old, &row.new]) {
			if let Some(cell) = cell {
				text.lines.push(cell.line.text.to_owned());
			} else if row.header.is_some() && !text.lines.is_empty() {
				text.breaks.push(text.lines.len());
			}
		}
	}
	texts
}

/// How many digits `file`'s widest line number has, at least three (short
/// files' columns line up); `None` when its lines have no numbers.
fn number_digits(file: &DiffFile<'_>) -> Option<u32> {
	file
		.hunks
		.iter()
		.flat_map(|h| &h.lines)
		.flat_map(|l| [l.old, l.new])
		.flatten()
		.max()
		.map(|n| (n.checked_ilog10().unwrap_or(0) + 1).max(3))
}

/// The indentation every non-blank line of `file` starts with, which its
/// drawn lines drop: an excerpt's depth costs no width. Empty when two
/// lines' indentations differ from their first byte (tabs and spaces).
fn shared_indent<'a>(file: &DiffFile<'a>) -> &'a str {
	let mut shared: Option<&'a str> = None;
	for line in file.hunks.iter().flat_map(|h| &h.lines) {
		let body = line.text.trim_start_matches([' ', '\t']);
		if line.kind == DiffLineKind::Note || body.is_empty() {
			continue;
		}
		let own = &line.text[..line.text.len() - body.len()];
		let next = shared.map_or(own, |s| &s[..common_prefix(s, own)]);
		if next.is_empty() {
			return "";
		}
		shared = Some(next);
	}
	shared.unwrap_or_default()
}

/// The cells `file`'s widest row takes in one half past the shared
/// `indent`, its number (of `digits`, [`number_digits`]) and sign included,
/// as a CSS expression of the tab width (`--md-tab`): the container query that
/// sets a file side by side (`markdown.css`) compares it with the file's
/// width without knowing the font or the tab width. It is the `max()` of
/// `tabs * var(--md-tab) + other characters` over the lines that some tab
/// width makes the widest (a tab counted whole).
fn diff_cells(file: &DiffFile<'_>, indent: &str, digits: Option<u32>) -> String {
	// The number and the space after it, then the sign's two cells.
	let gutter = digits.map_or(0, |d| d as usize + 1) + 2;
	// The widest line of each tab count.
	let mut widest: Vec<(usize, usize)> = Vec::new();
	for line in file.hunks.iter().flat_map(|h| &h.lines) {
		if line.kind == DiffLineKind::Note {
			continue;
		}
		let drawn = &line.text[common_prefix(line.text, indent)..];
		let tabs = drawn.bytes().filter(|&b| b == b'\t').count();
		let other = drawn.chars().count() - tabs + gutter;
		match widest.iter_mut().find(|(t, _)| *t == tabs) {
			Some((_, w)) => *w = (*w).max(other),
			None => widest.push((tabs, other)),
		}
	}
	// Most tabs first: a line counts only when it is wider without them.
	widest.sort_unstable_by(|a, b| b.cmp(a));
	let mut out = String::from("max(");
	let mut wider = None;
	for (tabs, other) in widest {
		if wider.is_some_and(|w| other <= w) {
			continue;
		}
		if wider.is_some() {
			out.push_str(", ");
		}
		wider = Some(other);
		if tabs > 0 {
			out.push_str(tabs.format_into(&mut NumBuffer::new()));
			out.push_str(" * var(--md-tab) + ");
		}
		out.push_str(other.format_into(&mut NumBuffer::new()));
	}
	if wider.is_none() {
		out.push_str(gutter.format_into(&mut NumBuffer::new()));
	}
	out.push(')');
	out
}

/// The length of the byte prefix `a` and `b` share; a char boundary when
/// the prefix is ASCII (indentation).
fn common_prefix(a: &str, b: &str) -> usize {
	a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// The aligned rows of `file`: per hunk its header row (when it has one),
/// context rows, and each run of deleted then added lines paired row by
/// row (the i-th deletion beside the i-th addition, their changed words
/// marked unless mostly rewritten). Notes draw no row.
fn diff_rows<'a>(file: &'a DiffFile<'a>) -> Vec<DiffRow<'a>> {
	let mut rows = Vec::new();
	let row = |kind, old: bool, new: bool| layout::Row { kind, old, new };
	let (mut olds, mut news) = (0.., 0..);
	let mut old_cell = |line: &'a DiffLine<'a>, spans| DiffCell {
		line,
		index: olds.next().unwrap_or_default(),
		number: line.old,
		spans,
	};
	let mut new_cell = |line: &'a DiffLine<'a>, spans| DiffCell {
		line,
		index: news.next().unwrap_or_default(),
		number: line.new.or(line.old),
		spans,
	};
	for hunk in &file.hunks {
		if let Some(header) = hunk.header {
			rows.push(DiffRow {
				row:    row(layout::Kind::Hunk, false, false),
				header: Some(header),
				old:    None,
				new:    None,
			});
		}
		let lines: Vec<&DiffLine<'a>> = hunk
			.lines
			.iter()
			.filter(|l| l.kind != DiffLineKind::Note)
			.collect();
		let mut k = 0;
		while k < lines.len() {
			if lines[k].kind == DiffLineKind::Context {
				rows.push(DiffRow {
					row:    row(layout::Kind::Context, true, true),
					header: None,
					old:    Some(old_cell(lines[k], Vec::new())),
					new:    Some(new_cell(lines[k], Vec::new())),
				});
				k += 1;
				continue;
			}
			let dels: Vec<_> = lines[k..]
				.iter()
				.take_while(|l| l.kind == DiffLineKind::Del)
				.copied()
				.collect();
			let adds: Vec<_> = lines[k + dels.len()..]
				.iter()
				.take_while(|l| l.kind == DiffLineKind::Add)
				.copied()
				.collect();
			for i in 0..dels.len().max(adds.len()) {
				let (old, new) = (dels.get(i).copied(), adds.get(i).copied());
				let [old_spans, new_spans] = old
					.zip(new)
					.and_then(|(o, n)| stencil_diff::emphasis(o.text, n.text))
					.unwrap_or_default();
				rows.push(DiffRow {
					row:    row(layout::Kind::Change, old.is_some(), new.is_some()),
					header: None,
					old:    old.map(|line| old_cell(line, old_spans)),
					new:    new.map(|line| new_cell(line, new_spans)),
				});
			}
			k += dels.len() + adds.len();
		}
	}
	rows
}

/// Marks tab `chosen` of a tab group and its panel `.on` (the tab
/// `aria-selected` and the group's Tab stop), every other one not.
fn choose_tab(doc: &mut Document, tabs: &[NodeId], panels: &[NodeId], chosen: usize) {
	for (i, (&tab, &panel)) in tabs.iter().zip(panels).enumerate() {
		let on = i == chosen;
		doc.toggle_class(tab, "on", on);
		doc.toggle_class(panel, "on", on);
		doc.set_attr(tab, "aria-selected", if on { "true" } else { "false" });
		doc.set_attr(tab, "tabindex", if on { "0" } else { "-1" });
	}
}

/// Shows copyable code span `code` as just copied (`.copied`, its
/// `data-copied` the word its badge reads) or not.
fn code_copied(doc: &mut Document, code: NodeId, copied: bool) {
	if copied {
		doc.set_attr(code, "data-copied", stencil_i18n::tr!("controls.copied"));
	} else {
		doc.remove_attr(code, "data-copied");
	}
	doc.toggle_class(code, "copied", copied);
}

/// Shows Copy button `node` as having `copied` (Copied, its icon a check) or
/// not (Copy).
fn copied_look(doc: &mut Document, node: NodeId, copied: bool) {
	let Some(LocalText::Copy { word, copied: current, .. }) = doc.state_mut(node) else {
		return;
	};
	if *current == copied {
		return;
	}
	*current = copied;
	let iconic = *word != Word::Label;
	update_local_text(doc, node);
	if iconic {
		let icon = doc
			.children(node)
			.iter()
			.copied()
			.find(|&child| doc.has_class(child, "ico"));
		if let Some(icon) = icon {
			doc.remove(icon);
		}
		decorative_icon(doc, if copied { Icon::Check } else { Icon::Copy }, node);
	}
}

/// Whether `node` is written as HTML: a raw tag or comment, or an
/// `<img>` tag's image.
const fn is_tag(node: &Inline) -> bool {
	matches!(node, Inline::Html(_) | Inline::Image { tag: Some(_), .. })
}

/// The class aligning a README HTML box, or a block between an aligned
/// element's tags.
const fn align_class(align: Align) -> &'static str {
	match align {
		Align::Left => "md-left",
		Align::Center => "md-center",
		Align::Right => "md-right",
	}
}

/// Whether code span text `text` reads as a commit hash: 7 to 40 lowercase
/// hex digits, at least one a digit and one a letter (`f474651040`; not
/// `deadbeef` or `1234567`, which read as words and numbers).
fn is_commit_hash(text: &str) -> bool {
	(7..=40).contains(&text.len())
		&& text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
		&& text.bytes().any(|b| b.is_ascii_digit())
		&& text.bytes().any(|b| b.is_ascii_lowercase())
}

/// A link's tooltip: its target, under its own `title` when it has one (the
/// kit's tooltip shows the second line as detail).
fn link_title(title: Option<&str>, href: &str) -> String {
	match title.filter(|t| !t.trim().is_empty()) {
		Some(title) => format!("{title}\n{href}"),
		None => href.to_owned(),
	}
}

/// The last path segment of an image source (its accessible name when it
/// has no alt text).
fn file_name(src: &str) -> &str {
	let path = src.split(['?', '#']).next().unwrap_or(src);
	path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(src)
}

/// A list's rendering flags.
#[derive(Clone, Copy)]
struct ListShape {
	/// Tight list: an item's leading paragraph renders as inline text.
	tight: bool,
	/// Some item is a task: `ul.tasks`.
	tasks: bool,
}

/// The inline children of a container node.
const fn children<'n, 'a>(node: &'n Inline<'a>) -> Option<&'n [Inline<'a>]> {
	match node {
		Inline::Strong(c) | Inline::Em(c) | Inline::Del(c) | Inline::Link { content: c, .. } => {
			Some(c.as_slice())
		},
		_ => None,
	}
}

/// Whether `node` is a container holding a hard break at any depth.
fn nested_break(node: &Inline) -> bool {
	children(node).is_some_and(|c| {
		c.iter()
			.any(|n| matches!(n, Inline::Break) || nested_break(n))
	})
}

/// `nodes` with every hard break at the top level: a container holding
/// breaks becomes one copy per line (`**a⏎b**` → `**a**`, break, `**b**`).
fn hoist_breaks<'a>(nodes: &[Inline<'a>]) -> Vec<Inline<'a>> {
	let mut out = Vec::with_capacity(nodes.len());
	for node in nodes {
		let Some(inner) = children(node).filter(|_| nested_break(node)) else {
			out.push(node.clone());
			continue;
		};
		for (k, line) in hoist_breaks(inner)
			.split(|n| matches!(n, Inline::Break))
			.enumerate()
		{
			if k > 0 {
				out.push(Inline::Break);
			}
			out.push(with_children(node, line.to_vec()));
		}
	}
	out
}

/// `nodes` with every hard break a soft one: a note is one run of text in its
/// pill.
fn join_lines<'n, 'a>(nodes: &'n [Inline<'a>]) -> Cow<'n, [Inline<'a>]> {
	if !nodes
		.iter()
		.any(|n| matches!(n, Inline::Break) || nested_break(n))
	{
		return Cow::Borrowed(nodes);
	}
	nodes
		.iter()
		.map(|node| match (node, children(node)) {
			(Inline::Break, _) => Inline::SoftBreak,
			(_, Some(inner)) => with_children(node, join_lines(inner).into_owned()),
			_ => node.clone(),
		})
		.collect()
}

/// A copy of container `node` holding `children` instead.
fn with_children<'a>(node: &Inline<'a>, children: Vec<Inline<'a>>) -> Inline<'a> {
	match node {
		Inline::Strong(_) => Inline::Strong(children),
		Inline::Em(_) => Inline::Em(children),
		Inline::Del(_) => Inline::Del(children),
		Inline::Link { href, title, internal, .. } => Inline::Link {
			content:  children,
			href:     href.clone(),
			title:    title.clone(),
			internal: *internal,
		},
		other => other.clone(),
	}
}

#[cfg(test)]
mod tests {
	use std::borrow::Cow;

	use stencil_i18n::{Locale, with_locale};
	use stencil_markdown::Inline;
	use stencil_ui::{
		Document, InputEvent, Modifiers, NodeId, NodeKind, Plugin, Pointer, PointerButton, TextPos,
		css::parse_stylesheet,
		headless::{self, Phase},
		input::selection_text,
	};

	use super::{
		Markdown, MarkdownAction, MarkdownHandle, MarkdownView, SHEETS, hoist_breaks, refresh_locale,
	};

	fn streaming(doc: &mut Document, source: &str) -> MarkdownHandle {
		Markdown::register();
		let body = doc.body();
		MarkdownView::default()
			.source(source)
			.streaming(true)
			.mount(doc, body)
	}

	fn has_tag(doc: &Document, node: NodeId, name: &str) -> bool {
		matches!(doc.node(node).kind, NodeKind::Element(tag) if tag.name() == name)
			|| doc
				.children(node)
				.iter()
				.any(|&child| has_tag(doc, child, name))
	}

	#[test]
	fn append_preserves_unchanged_paragraph_and_reparses_split_syntax() {
		let mut doc = Document::new();
		let mut handle = streaming(&mut doc, "First paragraph.\n\nSecond line\n");
		let first = doc.children(handle.root)[0];
		handle.append(&mut doc, "**bold");
		handle.append(&mut doc, "**");
		assert_eq!(doc.children(handle.root)[0], first);
		assert!(has_tag(&doc, handle.root, "strong"));
		assert_eq!(handle.source(), "First paragraph.\n\nSecond line\n**bold**");
	}

	#[test]
	fn append_retains_a_chunk_that_closed_in_the_previous_delta() {
		let mut doc = Document::new();
		let mut handle = streaming(&mut doc, "# Heading\n\nOpen");
		handle.append(&mut doc, " text\n\nNext line\n");
		let heading = doc.children(handle.root)[0];
		let closed = doc.children(handle.root)[1];
		handle.append(&mut doc, "continued");
		assert_eq!(doc.children(handle.root)[0], heading);
		assert_eq!(doc.children(handle.root)[1], closed);
		assert_eq!(doc.text_content(handle.root), "HeadingOpen textNext line continued");
	}

	#[test]
	fn append_reference_definition_revisits_earlier_paragraph() {
		let mut doc = Document::new();
		let mut handle = streaming(&mut doc, "[reference][id]\n\nOther text");
		assert!(!has_tag(&doc, handle.root, "a"));
		handle.append(&mut doc, "\n\n[id]: https://example.com\n");
		assert!(has_tag(&doc, handle.root, "a"));
	}

	#[test]
	fn append_tracks_split_reference_definition_across_tokens() {
		let mut doc = Document::new();
		let mut handle = streaming(&mut doc, "[reference][id]\n\n[id]");
		assert!(!has_tag(&doc, handle.root, "a"));
		// Split `]` + `:` across tokens, then complete the URL in a later delta.
		handle.append(&mut doc, ": https://ex");
		assert!(has_tag(&doc, handle.root, "a"));
		handle.append(&mut doc, "ample.com/path\n");
		let link = doc.query_all("a").unwrap()[0];
		assert_eq!(
			doc.attr(link, "href").and_then(|v| v.text()).as_deref(),
			Some("https://example.com/path")
		);
	}

	#[test]
	fn append_matches_set_source_for_loose_ordered_list() {
		let doc = assert_streamed_matches_full("1. first\n\n2", &[". second\n"]);
		assert_eq!(doc.query_all("ol").unwrap().len(), 1);
		assert_eq!(doc.query_all("li").unwrap().len(), 2);
	}

	#[test]
	fn append_keeps_a_fence_indented_less_than_the_list_before_it() {
		let doc = assert_streamed_matches_full("- item\n ~~~sh\none\n\ntw", &["o"]);
		assert!(has_tag(&doc, doc.body(), "pre"));
	}

	#[test]
	fn append_matches_set_source_for_orphan_bare_fence_and_ref_def() {
		let _ =
			assert_streamed_matches_full("Prose\n\n``", &["`\n[a]: https://example.com\n# Heading\n"]);
		let doc = assert_streamed_matches_full("Prose [ref][a]\n\n``", &[
			"`\n[a]: https://example.com\n\n# Heading\n\n| k | v |\n| --- | --- |\n| 1 | 2 |\n",
		]);
		assert!(has_tag(&doc, doc.body(), "h1"));
		assert!(has_tag(&doc, doc.body(), "table"));
		let links = doc.query_all("a").unwrap();
		assert_eq!(links.len(), 1);
		assert_eq!(
			doc.attr(links[0], "href").and_then(|v| v.text()).as_deref(),
			Some("https://example.com")
		);
	}

	#[test]
	fn append_matches_set_source_for_grouped_tab_directives() {
		let doc = assert_streamed_matches_full(":::tab A\nx\n:::\n\n:", &["::tab B\ny\n:::\n"]);
		assert_eq!(doc.query_all(".md-tabs").unwrap().len(), 1);
		assert_eq!(doc.query_all(".md-tab").unwrap().len(), 2);
	}

	#[test]
	fn append_assigns_unique_mermaid_indices_across_boundary() {
		let first = "```mermaid\ngraph TD\nA-->B\n```\n";
		let second = "\n```mermaid\ngraph TD\nC-->D\n```\n";
		let third = "\n```mermaid\ngraph TD\nE-->F\n```\n";
		let doc = assert_streamed_matches_full(first, &[second]);
		let indices: Vec<_> = doc
			.query_all("[data-m]")
			.unwrap()
			.into_iter()
			.map(|el| doc.attr(el, "data-m").unwrap().text().unwrap().into_owned())
			.collect();
		assert_eq!(indices, ["0", "1"]);
		let doc3 = assert_streamed_matches_full(first, &[second, third]);
		let indices3: Vec<_> = doc3
			.query_all("[data-m]")
			.unwrap()
			.into_iter()
			.map(|el| {
				doc3
					.attr(el, "data-m")
					.unwrap()
					.text()
					.unwrap()
					.into_owned()
			})
			.collect();
		assert_eq!(indices3, ["0", "1", "2"]);
	}

	fn dom_snapshot(doc: &Document, id: NodeId) -> String {
		use std::fmt::Write as _;

		fn write_node(doc: &Document, id: NodeId, out: &mut String) {
			let node = doc.node(id);
			match &node.kind {
				NodeKind::Text(t) => {
					let _ = write!(out, "{t:?}");
				},
				NodeKind::Element(tag) => {
					let mut classes: Vec<_> =
						node.classes.iter().map(|c| c.text().to_string()).collect();
					classes.sort();
					let mut attrs: Vec<_> = node
						.attrs
						.iter()
						.filter_map(|(k, v)| Some((k.text().to_string(), v.text()?.into_owned())))
						.collect();
					attrs.sort();
					let _ = write!(out, "<{} class={classes:?} attrs={attrs:?}>", tag.name());
					for &child in doc.children(id) {
						if doc.node(child).pseudo.is_none() {
							write_node(doc, child, out);
						}
					}
					let _ = write!(out, "</{}>", tag.name());
				},
			}
		}

		let mut out = String::new();
		write_node(doc, id, &mut out);
		out
	}

	#[test]
	fn append_matches_set_source_for_recovered_svg_across_blank_line() {
		let opts = stencil_markdown::Options { recover_svg: true, ..Default::default() };
		let doc =
			assert_streamed_matches_full_with(opts, "- foo", &["\n\n```svg\n<svg></svg>\n\nhello\n"]);
		assert_eq!(doc.query_all("ul").unwrap().len(), 1);
		assert_eq!(doc.query_all("p").unwrap().len(), 0);
	}

	fn assert_streamed_matches_full(initial: &str, deltas: &[&str]) -> Document {
		assert_streamed_matches_full_with(stencil_markdown::Options::default(), initial, deltas)
	}

	fn assert_streamed_matches_full_with(
		opts: stencil_markdown::Options,
		initial: &str,
		deltas: &[&str],
	) -> Document {
		let mount = |doc: &mut Document, source: &str| {
			Markdown::register();
			let body = doc.body();
			MarkdownView::default()
				.source(source)
				.options(opts)
				.streaming(true)
				.mount(doc, body)
		};
		let mut full_src = String::from(initial);
		for delta in deltas {
			full_src.push_str(delta);
		}
		let mut full_doc = Document::new();
		let mut full_handle = mount(&mut full_doc, "");
		full_handle.set_source(&mut full_doc, &full_src);
		let expected = dom_snapshot(&full_doc, full_handle.root);

		let mut streamed_doc = Document::new();
		let mut streamed_handle = mount(&mut streamed_doc, initial);
		for delta in deltas {
			streamed_handle.append(&mut streamed_doc, delta);
		}
		assert_eq!(streamed_handle.source(), full_src);
		assert_eq!(dom_snapshot(&streamed_doc, streamed_handle.root), expected);

		let mut from_empty_doc = Document::new();
		let mut from_empty = mount(&mut from_empty_doc, "");
		from_empty.append(&mut from_empty_doc, initial);
		for delta in deltas {
			from_empty.append(&mut from_empty_doc, delta);
		}
		assert_eq!(from_empty.source(), full_src);
		assert_eq!(dom_snapshot(&from_empty_doc, from_empty.root), expected);

		streamed_doc
	}

	#[test]
	fn empty_append_applies_stream_finalization() {
		let mut doc = Document::new();
		let mut handle = streaming(&mut doc, "```mermaid\ngraph TD\nA-->B");
		assert!(handle.holds_diagram());
		handle.set_streaming(false);
		handle.append(&mut doc, "");
		assert!(!handle.holds_diagram());
		assert!(!handle.figures.is_empty());
	}

	#[test]
	fn retained_markdown_patches_and_routes_actions_on_document() {
		let mut doc = Document::new();
		let body = doc.body();
		let root = doc.mount_component::<MarkdownView>(
			body,
			MarkdownView::default()
				.source("First\n\nSecond")
				.streaming(true),
		);
		let first = doc.children(root)[0];
		doc.patch_component::<MarkdownView>(
			root,
			MarkdownView::default()
				.source("First\n\nSecond **bold**")
				.streaming(true),
		);
		assert_eq!(doc.children(root)[0], first, "retained streaming append keeps closed block");
		assert!(has_tag(&doc, root, "strong"));
		doc.patch_component::<MarkdownView>(
			root,
			MarkdownView::default().source("```rust\nfn main() {}\n```"),
		);
		assert!(!doc.contains(first), "source replacement unmounts old blocks");
		assert!(has_tag(&doc, root, "pre"));
		doc.set_state(body, Vec::<MarkdownAction>::new());
		doc.receive_action::<MarkdownAction>(body, |doc, node, action| {
			doc.state_mut::<Vec<MarkdownAction>>(node)
				.unwrap()
				.push(action.clone());
			true
		});
		let copy = doc.query_all(".code-copy").unwrap()[0];
		doc.emit(copy, MarkdownAction::Copy(String::from("fn main() {}")));
		let received = doc.state::<Vec<MarkdownAction>>(body).unwrap();
		assert_eq!(received.as_slice(), &[MarkdownAction::Copy(String::from("fn main() {}"))]);
	}

	#[test]
	fn locale_refresh_preserves_mounted_content_and_control_state() {
		fn collect_nodes(doc: &Document, node: NodeId, nodes: &mut Vec<NodeId>) {
			nodes.push(node);
			for &child in doc.children(node) {
				collect_nodes(doc, child, nodes);
			}
		}

		fn attr(doc: &Document, node: NodeId, name: &str) -> String {
			doc.attr(node, name)
				.and_then(|v| v.text())
				.unwrap()
				.into_owned()
		}

		const SVG: &str = r#"<svg viewBox="0 0 8 8"><circle cx="4" cy="4" r="3"/></svg>"#;
		const NAMED_SVG: &str =
			r#"<svg aria-label="A circle" viewBox="0 0 8 8"><circle cx="4" cy="4" r="3"/></svg>"#;
		const MERMAID: &str = "graph TD\nA-->B";
		let mut doc = Document::new();
		Markdown::register();
		let body = doc.body();
		let (view, icons) = with_locale(Locale::EN, || {
			let view = MarkdownView::default()
				.source(
					[
						"```\nplain code\n```".to_owned(),
						format!("```mermaid\n{MERMAID}\n```"),
						"```mermaid\n```".to_owned(),
						format!("```svg\n{SVG}\n```"),
						format!("```svg\n{NAMED_SVG}\n```"),
					]
					.join("\n\n"),
				)
				.sources(true)
				.on_open(|_, _, _, _| {})
				.mount(&mut doc, body);
			let icons = MarkdownView::default()
				.source("```\nicon code\n```\n\n```text\nmore code\n```")
				.code_icons(true)
				.mount(&mut doc, body);
			(view, icons)
		});

		let [copy, icon_copy, idle_icon]: [NodeId; 3] =
			doc.query_all(".code-copy").unwrap().try_into().unwrap();
		let labels = doc.query_all(".code-head > span").unwrap();
		let headings = doc
			.query_all("[data-m] .mfig-head > span:not(.grow)")
			.unwrap();
		let [diagram, empty, svg, named_svg]: [NodeId; 4] =
			doc.query_all(".mfig-body").unwrap().try_into().unwrap();
		let source_buttons = doc.query_all(".mfig-source").unwrap();
		let opened = doc.parent(diagram).unwrap();
		assert!(doc.click(source_buttons[0]));
		assert!(doc.click(copy));
		assert!(doc.click(icon_copy));

		headless::settle(Phase::Updates);
		doc.run_callbacks();
		assert!(has_tag(&doc, diagram, "svg"));
		assert!(has_tag(&doc, svg, "svg"));
		let codes = doc.query_all(".code pre > code").unwrap();
		let code_text = doc.children(doc.children(codes[0])[0])[0];
		doc.set_viewport(640.0, 480.0, 1.0);
		doc.update(0.0);
		let word =
			doc.text_rects(TextPos::new(&doc, code_text, 0), TextPos::new(&doc, code_text, 5))[0];
		let (x, y) = (word.x + word.w * 0.5, word.y + word.h * 0.5);
		let (pointer, button, mods) = (Pointer::MOUSE, PointerButton::Primary, Modifiers::default());
		doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 2, pointer, mods });
		doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		let selection = doc.input().selection();
		assert!(selection.is_some());
		assert_eq!(selection_text(&doc), "plain");
		let mut original = Vec::new();
		collect_nodes(&doc, body, &mut original);
		let source = doc.query_all(".mfig-src").unwrap()[0];

		for (tag, fence, copied, idle, open, source_label, drawing, show, fallback, svg_label) in [
			(
				"ja",
				"テキスト",
				"コピーしました",
				"コピー",
				"開く",
				"ソース",
				"図を表示",
				"ソースを表示",
				"図",
				"SVG 図",
			),
			(
				"de",
				"Text",
				"Kopiert",
				"Kopieren",
				"Öffnen",
				"Quelle",
				"Zeichnung anzeigen",
				"Quelltext anzeigen",
				"Diagramm",
				"SVG-Abbildung",
			),
		] {
			with_locale(Locale::parse(tag).unwrap(), || {
				if tag == "ja" {
					refresh_locale(&mut doc, body);
				} else {
					view.refresh_locale(&mut doc);
					icons.refresh_locale(&mut doc);
				}
			});

			let doc: &Document = &doc;
			assert_eq!(doc.text_content(labels[0]), fence);
			for name in ["title", "aria-label"] {
				assert_eq!(attr(doc, labels[1], name), fence);
				assert_eq!(attr(doc, labels[2], name), "text");
			}
			assert_eq!(doc.text_content(copy), copied);
			assert!(doc.text_content(icon_copy).is_empty());
			for name in ["title", "aria-label"] {
				assert_eq!(attr(doc, icon_copy, name), copied);
				assert_eq!(attr(doc, idle_icon, name), idle);
			}
			assert_eq!(doc.text_content(headings[0]), "mermaid · graph");
			assert_eq!(doc.text_content(headings[1]), format!("mermaid · {fallback}"));
			assert_eq!(attr(doc, diagram, "aria-label"), "Mermaid graph");
			assert_eq!(attr(doc, empty, "aria-label"), format!("Mermaid {fallback}"));
			assert_eq!(attr(doc, svg, "aria-label"), svg_label);
			assert_eq!(attr(doc, named_svg, "aria-label"), "A circle");
			for node in doc.query_all(".mfig-open").unwrap() {
				assert_eq!(doc.text_content(node), open);
			}
			for node in doc.query_all(".mfig-copy").unwrap() {
				assert_eq!(doc.text_content(node), idle);
			}
			for (i, &node) in source_buttons.iter().enumerate() {
				assert_eq!(doc.text_content(node), source_label);
				assert_eq!(attr(doc, node, "title"), if i == 0 { drawing } else { show });
			}
			assert!(doc.has_class(opened, "source"));
			assert_eq!(attr(doc, source_buttons[0], "aria-pressed"), "true");
			assert_eq!(doc.text_content(source), MERMAID);
			assert_eq!(doc.text_content(codes[0]), "plain code");
			assert_eq!(doc.text_content(codes[1]), "icon code");
			assert_eq!(stencil_diagram_view::figure::source_at(doc, svg).as_deref(), Some(SVG));
			assert_eq!(doc.input().selection(), selection);
			let mut current = Vec::new();
			collect_nodes(doc, body, &mut current);
			assert_eq!(current, original);
		}
	}

	#[test]
	fn every_sheet_parses() {
		for sheet in SHEETS {
			let (_, errors) = parse_stylesheet(sheet.css, sheet.name);
			assert!(errors.is_empty(), "{}: {errors:?}", sheet.name);
		}
	}

	/// Text node.
	fn t(s: &str) -> Inline<'_> {
		Inline::Text(Cow::Borrowed(s))
	}

	#[test]
	fn nested_breaks_split_their_containers() {
		let em = Inline::Em(vec![t("c"), Inline::Break, t("d")]);
		let nodes = [t("a "), Inline::Strong(vec![t("b"), em])];
		assert_eq!(hoist_breaks(&nodes), [
			t("a "),
			Inline::Strong(vec![t("b"), Inline::Em(vec![t("c")])]),
			Inline::Break,
			Inline::Strong(vec![Inline::Em(vec![t("d")])]),
		]);
	}
}
