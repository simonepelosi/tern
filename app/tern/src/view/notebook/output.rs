//! A code cell's outputs, laid out like Jupyter's output area: a prompt
//! column (`Out[n]:` on execute results, as wide as the input prompt:
//! `--nb-prompt`) beside each output's body.
//!
//! Every output is its own row keyed by its [`Item::rev`], so a sync
//! rebuilds only the outputs that changed; a growing stream re-renders only
//! its tail ([`stream`]). Bodies:
//!
//! - Streams (stderr tinted), errors (`ename: evalue` and the ANSI traceback)
//!   and `text/plain`: ANSI-colored mono text, web addresses as links.
//! - Rich data: the representation [`MimeBundle::choose`] picks. HTML as native
//!   DOM ([`html`]), or in a web view ([`web`]) when it carries scripts and
//!   interactive HTML is on (`application/javascript` too); Markdown and LaTeX
//!   through the kit's markdown view; raster images decoded and SVG commands
//!   retained off the UI thread ([`Images`]), sized by the output's metadata
//!   (`width`, `height`, `unconfined`, `needs_background`); JSON as a
//!   collapsible tree ([`json`]); PDFs as a chip with Save…; widget views a
//!   notice over their fallback.
//!
//! Output text is selectable. A secondary press on an output opens its
//! menu: Copy output, and Copy image / Save image as… on images, Save PDF
//! as… on PDFs, Open in browser block on web views; a Save dialog's answer
//! toasts how it went. Links open as Tern opens terminal links.
//!
//! Classes are `nbo-*`; `notebook-output.css` styles them.

mod html;
pub(crate) mod images;
mod json;
mod stream;
pub(super) mod text;
mod web;

use std::{
	cell::RefCell,
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
};

use serde_json::{Map, Value};
use stencil_encoding::base64::decode_forgiving;
use stencil_filetype::FileType;
use stencil_i18n::tr;
use stencil_kit::{MenuItem, ToastLevel};
use stencil_markdown_view::{Hold, MarkdownHandle, MarkdownView, Picture};
use stencil_media::{Look, Svg, SvgFonts};
use stencil_notebook::{
	MimeBundle, Output, Stream, ansi,
	media::{Destination, Kind},
	outputs::Outputs,
};
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, Modifiers, NodeId, PaintCx, Painted, PointerButton,
	Tag, gfx, ui,
};
use stencil_window::system::{DialogResult, FileFilter, SaveDialog};
use tern_icons::Icon;

pub use self::images::Images;
use self::{
	images::{Key, Src},
	stream::StreamView,
	web::Content,
};
use crate::view::{Tern, lightbox};

/// Lines an output area shows before it scrolls when scrolling is on.
const SCROLL_ON_LINES: u32 = 24;

/// Rendering context for [`OutputArea::sync`].
pub struct Context<'a> {
	/// The notebook block (its host holds the image files).
	pub block:            u64,
	/// The notebook's folder (relative image paths).
	pub dir:              &'a Path,
	/// Whether the area scrolls.
	pub scroll:           Scroll,
	/// HTML with scripts and JavaScript run in web views.
	pub interactive_html: bool,
	/// The image cache.
	pub images:           &'a Images,
	/// A writable directory (web view pages).
	pub runtime:          &'a Path,
}

/// Whether an output area scrolls inside itself (cell metadata
/// `scrolled`: true → `On`, false → `Off`, absent → `Auto` with the
/// setting's line count).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
	/// Past this many lines (0: never).
	Auto(u32),
	/// Always past a short height.
	On,
	/// Never.
	Off,
}

impl Scroll {
	/// The lines shown before scrolling; `None`: it never scrolls.
	const fn lines(self) -> Option<u32> {
		match self {
			Self::Auto(0) | Self::Off => None,
			Self::Auto(n) => Some(n),
			Self::On => Some(SCROLL_ON_LINES),
		}
	}
}

/// A ready picture drawn over an `img`'s content box.
struct ShownPicture(Picture);

impl Painted for ShownPicture {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		match &self.0 {
			Picture::Ready { key, .. } => {
				if let Some(image) = cx.image(*key) {
					cx.scene.image(
						cx.content.raw(),
						gfx::Radii::all(0.0),
						image,
						1.0,
						gfx::Sampling::Linear,
					);
				}
			},
			Picture::Vector { svg } => {
				svg.drawing()
					.draw(cx.scene, cx.content.raw(), &Look::default())
			},
			_ => {},
		}
	}
}

/// An `img` element showing a cached picture.
struct ImageSlot {
	/// The `img`.
	el:   NodeId,
	/// Its cache key (`None`: nothing to show).
	key:  Option<Key>,
	/// The width and height asked for (attributes, metadata), in CSS px.
	want: [Option<f32>; 2],
	/// The cache entry's claim while the element shows. The element owns it
	/// ([`ImageSlot::own`]): removing the element drops it, so the entry's
	/// decoded bytes and upload go with the element, not the view's Rust
	/// state.
	hold: Rc<RefCell<Option<Hold>>>,
}

impl ImageSlot {
	/// Hands `el` the claim `hold`: its removal on unmount releases the cache
	/// entry. Returns the shared cell the view updates on a refresh.
	fn own(doc: &mut Document, el: NodeId, hold: Option<Hold>) -> Rc<RefCell<Option<Hold>>> {
		let held = Rc::new(RefCell::new(hold));
		let clean = Rc::clone(&held);
		doc.on_unmount(el, move || {
			*clean.borrow_mut() = None;
		});
		held
	}

	/// Shows `picture`: painted at the size asked for (one side given keeps
	/// the ratio), a placeholder of that size while loading, a chip when
	/// missing.
	fn show(&self, doc: &mut Document, picture: Picture) {
		let natural = match &picture {
			Picture::Ready { size, .. } => Some(*size).filter(|s| s.w > 0.0 && s.h > 0.0),
			Picture::Vector { svg } => Some(svg.size()),
			Picture::Loading { size } => *size,
			Picture::Queued | Picture::Missing => None,
		};
		let size = match (self.want, natural) {
			([Some(w), Some(h)], _) => Some(gfx::Size::new(w, h)),
			([Some(w), None], Some(n)) => Some(gfx::Size::new(w, w * n.h / n.w)),
			([None, Some(h)], Some(n)) => Some(gfx::Size::new(h * n.w / n.h, h)),
			(_, natural) => natural,
		};
		doc.toggle_class(self.el, "loading", matches!(picture, Picture::Loading { .. }));
		doc.toggle_class(self.el, "missing", picture == Picture::Missing);
		doc.toggle_class(self.el, "sized", size.is_some());
		doc.set_intrinsic(self.el, size);
		match picture {
			Picture::Ready { .. } | Picture::Vector { .. } => {
				doc.set_painted(self.el, ShownPicture(picture));
			},
			_ => doc.clear_painted(self.el),
		}
	}

	/// Asks the cache again after an image landed, moving the element's claim
	/// to the entry's current one.
	fn refresh(&self, doc: &mut Document, images: &Images) {
		if let Some(key) = &self.key {
			let (picture, hold) = images.show(doc, key);
			*self.hold.borrow_mut() = hold;
			self.show(doc, picture);
		}
	}
}

/// What an output's Copy writes.
enum CopyText {
	/// Fixed text (ANSI escapes already stripped).
	Fixed(String),
	/// A stream's or text output's growing text (ANSI colored).
	Ansi(Rc<RefCell<String>>),
}

/// What an output's menu acts on.
struct Copyable {
	/// Its text.
	text: CopyText,
	/// Its HTML, for Copy's rich flavor.
	html: Option<String>,
	/// Its image or PDF: payload and format.
	file: Option<(Payload, FileType)>,
	/// The address of its web view page.
	url:  Option<String>,
}

impl Copyable {
	/// The plain text Copy writes.
	fn plain(&self) -> String {
		match &self.text {
			CopyText::Fixed(t) => t.clone(),
			CopyText::Ansi(t) => ansi::strip(&t.borrow()),
		}
	}
}

/// An image's or PDF's bytes as the output holds them.
#[derive(Clone)]
enum Payload {
	/// Base64 (raster images, PDFs).
	Base64(Rc<str>),
	/// Markup (SVG).
	Text(Rc<str>),
}

impl Payload {
	/// The file's bytes.
	fn bytes(&self) -> Option<Vec<u8>> {
		match self {
			Self::Base64(data) => decode_forgiving(data.as_bytes()).ok(),
			Self::Text(text) => Some(text.as_bytes().to_vec()),
		}
	}
}

/// Actions scoped to an output area, inline or on an inspector page.
#[derive(Clone)]
enum OutputAction {
	OpenUrl {
		block: u64,
		href:  String,
		mods:  Modifiers,
	},
	ContextMenu {
		block:  u64,
		copy:   Rc<Copyable>,
		dir:    PathBuf,
		x:      f32,
		y:      f32,
		target: NodeId,
	},
	SavePdf {
		payload: Payload,
		dir:     PathBuf,
	},
}

/// Handles an [`OutputAction`] emitted inside an [`OutputArea`].
fn handle_action(app: &mut Tern, action: &OutputAction) {
	match action {
		OutputAction::OpenUrl { block, href, mods } => {
			crate::view::open_url(app, *block, href, *mods);
		},
		OutputAction::ContextMenu { block, copy, dir, x, y, target } => {
			if super::phone::held_at(app, *block, *target) {
				return;
			}
			let items = menu_items(copy, dir);
			crate::view::menus::open_at(app, *x, *y, items);
		},
		OutputAction::SavePdf { payload, dir } => {
			ask_save(app, payload, FileType::Pdf, dir);
		},
	}
}

/// What one shown output's body holds onto.
enum Body {
	/// Text (stream, error, plain): its chunks.
	Text(Rc<RefCell<StreamView>>),
	/// Static DOM (a web view's element too: the stage hides it under
	/// overlays with the rest).
	Static,
	/// A markdown view (Markdown, LaTeX).
	Markdown(Box<MarkdownHandle>),
	/// A web view on a `blob:` page, revoked with the output (a browser
	/// tab).
	#[cfg(wasm)]
	Web(#[expect(dead_code, reason = "held to revoke its URL on drop")] web::Blob),
}

/// Node state kept on each `.nbo-row` element.
struct RowData {
	/// Its body's state.
	body:   Body,
	/// Its images.
	images: Vec<ImageSlot>,
}

/// Key for reconciling output rows in [`OutputArea::sync`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RowKey {
	/// A growing stream keeps its row and patches in place.
	Stream(usize, Stream),
	/// Other outputs rebuild only when their revision or theme changes.
	Fixed(usize, u64, bool, bool),
}

/// One code cell's outputs (prompt column + items).
pub struct OutputArea {
	/// The `div.nbo`.
	root:   NodeId,
	/// Cache to resolve asynchronous image loads against.
	images: Option<Images>,
}

struct OutputRowMenuSite;

impl OutputArea {
	/// Mounts the area with its own action receiver so it can also live in
	/// an inspector page outside the notebook pane.
	pub fn mount(doc: &mut Document, parent: NodeId, block: u64, cell: u32) -> Self {
		let root = ui!(retain doc, parent =>
			<div class="nbo empty" role="group" aria-label={tr!("blocks.notebook.output")}
				data-cell={cell.to_string()}
				on:click={move |doc, ev| {
					let Some(a) = doc.closest(ev.target, "a[href]") else {
						return;
					};
					let Some(href) = doc.attr(a, "href").and_then(|v| v.text()).map(|v| v.into_owned()) else {
						return;
					};
					ev.prevent();
					ev.stop();
					doc.emit(ev.current, OutputAction::OpenUrl { block, href, mods: ev.mods });
				}}
				on:scroll={|doc, ev| {
					if ev.target == ev.current {
						Self::reveal(doc, ev.current);
					}
				}}/>
		);
		doc.on_action::<OutputAction>(root, |doc, action| {
			let action = action.clone();
			crate::view::defer(doc, move |app| handle_action(app, &action));
			true
		});
		Self { root, images: None }
	}

	/// The `div.nbo`.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// Shows `outputs`, rebuilding only the items whose revision changed.
	pub fn sync(&mut self, doc: &mut Document, outputs: &Outputs, cx: &mut Context<'_>) {
		let _span = tracing::trace_span!("notebook_outputs_sync").entered();
		self.images.get_or_insert_with(|| cx.images.clone());
		let lines = cx.scroll.lines();
		doc.memo::<Scroll, _>(self.root, lines, |doc, root| {
			doc.toggle_class(root, "scrolled", lines.is_some());
			let style =
				lines.map_or_else(InlineStyle::new, |n| InlineStyle::new().with_var("--nbo-max", n));
			doc.set_style(root, style);
		});
		let dark = dark(doc);
		let items = outputs.items();
		let root = self.root;
		doc.reconcile_children(
			root,
			items.iter().enumerate().map(|(i, item)| {
				let key = match &item.output {
					Output::Stream { name, .. } => RowKey::Stream(i, *name),
					_ => RowKey::Fixed(i, item.rev, dark, cx.interactive_html),
				};
				(root, key, item)
			}),
			|doc, parent, _key, item| {
				let (row, data) = Self::build(doc, parent, &item.output, cx, dark);
				doc.set_state(row, data);
				row
			},
			|doc, row, _key, item| {
				if let Output::Stream { text, .. } = &item.output
					&& let Some(data) = doc.state::<RowData>(row)
					&& let Body::Text(view) = &data.body
				{
					let view = Rc::clone(view);
					view.borrow_mut().set(doc, text);
				}
			},
		);
		doc.toggle_class(root, "empty", items.is_empty());
	}

	/// Shows images that landed since they were drawn (after
	/// [`Images::poll`] said some did).
	pub fn refresh_images(&mut self, doc: &mut Document) {
		let Some(images) = &self.images else {
			return;
		};
		for i in 0..doc.children(self.root).len() {
			let row = doc.children(self.root)[i];
			if let Some(mut data) = doc.take_state::<RowData>(row) {
				for slot in &data.images {
					slot.refresh(doc, images);
				}
				if let Body::Markdown(md) = &mut data.body {
					md.refresh_images(doc);
				}
				doc.set_state(row, data);
			}
		}
	}

	/// The notebook scrolled: long text outputs mount the chunks that came
	/// near the viewport.
	pub fn page_scrolled(&mut self, doc: &mut Document) {
		Self::reveal(doc, self.root);
	}

	fn reveal(doc: &mut Document, root: NodeId) {
		let scrolled = doc.has_class(root, "scrolled");
		let view = visible(doc, root, scrolled);
		for i in 0..doc.children(root).len() {
			let row = doc.children(root)[i];
			if let Some(RowData { body: Body::Text(text), .. }) = doc.state::<RowData>(row) {
				let text = Rc::clone(text);
				text.borrow_mut().reveal(doc, view);
			}
		}
	}

	/// Builds the row for one output.
	fn build(
		doc: &mut Document,
		parent: NodeId,
		output: &Output,
		cx: &Context<'_>,
		dark: bool,
	) -> (NodeId, RowData) {
		let row = doc.create(Tag::Div);
		doc.append(parent, row);
		let count = match output {
			Output::ExecuteResult { count, .. } => *count,
			_ => None,
		};
		let mut body = None;
		ui!(patch doc, row =>
			<div class="nbo-row">
				<div class="nbo-prompt" aria-hidden="true">
					if let Some(n) = count {
						{tr!("blocks.notebook.out_n", n = n)}
					}
				</div>
				<div ref={&mut body} class="nbo-body"/>
			</div>
		);
		let body = body.expect("output body");
		let mut images = Vec::new();
		let (state, copy) = match output {
			Output::Stream { name, text } => {
				doc.add_class(row, "stream");
				if *name == Stream::Stderr {
					doc.add_class(row, "stderr");
				}
				let (view, shared) = text_body(doc, body, text);
				let copy =
					Copyable { text: CopyText::Ansi(shared), html: None, file: None, url: None };
				(Body::Text(view), copy)
			},
			Output::Error { ename, evalue, traceback } => {
				doc.add_class(row, "error");
				let text = if traceback.is_empty() {
					format!("\x1b[31m{ename}\x1b[0m: {evalue}")
				} else {
					traceback.join("\n")
				};
				let (view, shared) = text_body(doc, body, &text);
				let copy =
					Copyable { text: CopyText::Ansi(shared), html: None, file: None, url: None };
				(Body::Text(view), copy)
			},
			Output::ExecuteResult { data, metadata, .. } => {
				doc.add_class(row, "result");
				rich(doc, row, body, data, metadata, cx, dark, &mut images)
			},
			Output::DisplayData { data, metadata, .. } => {
				doc.add_class(row, "display");
				rich(doc, row, body, data, metadata, cx, dark, &mut images)
			},
		};
		let menu = Rc::new(copy);
		let dir = cx.dir.to_owned();
		let block = cx.block;
		doc.bind_event::<OutputRowMenuSite, _>(row, EventKind::PointerDown, move |doc, ev| {
			let secondary = ev.button == PointerButton::Secondary
				|| (cfg!(target_os = "macos") && ev.mods.secondary);
			if !secondary {
				return;
			}
			ev.prevent();
			ev.stop();
			doc.emit(ev.current, OutputAction::ContextMenu {
				block,
				copy: Rc::clone(&menu),
				dir: dir.clone(),
				x: ev.x,
				y: ev.y,
				target: ev.target,
			});
		});
		(row, RowData { body: state, images })
	}
}

/// Renders rich data into `body`.
#[expect(clippy::too_many_arguments, reason = "one render's context")]
fn rich(
	doc: &mut Document,
	row: NodeId,
	body: NodeId,
	data: &MimeBundle,
	metadata: &Map<String, Value>,
	cx: &Context<'_>,
	dark: bool,
	images: &mut Vec<ImageSlot>,
) -> (Body, Copyable) {
	let plain = data
		.get(stencil_filetype::mime::TEXT_PLAIN)
		.and_then(Value::as_str)
		.map(ansi::strip);
	let fixed = |text: Option<String>| Copyable {
		text: CopyText::Fixed(text.unwrap_or_default()),
		html: None,
		file: None,
		url:  None,
	};
	let choice = data.choose(Destination::Display { interactive: cx.interactive_html });
	let Some((mime, kind)) = choice.show else {
		let note = if choice.widget {
			tr!("blocks.notebook.widgets_need_ipython_s_widget_comms").into_owned()
		} else {
			let formats = data
				.0
				.keys()
				.map(String::as_str)
				.collect::<Vec<_>>()
				.join(", ");
			tr!("blocks.notebook.no_renderer_for_formats", formats = formats)
		};
		notice(doc, body, &note);
		return (Body::Static, fixed(plain));
	};
	if choice.widget {
		notice(doc, body, &tr!("blocks.notebook.widgets_need_ipython_s_widget_comms_showing_text"));
	}
	doc.add_class(row, kind_class(kind));
	let value = data.0.get(mime);
	let text = value.and_then(Value::as_str).unwrap_or_default();
	let meta = metadata.get(mime).and_then(Value::as_object);
	match kind {
		Kind::Plain => {
			let (view, shared) = text_body(doc, body, text);
			(Body::Text(view), Copyable {
				text: CopyText::Ansi(shared),
				html: None,
				file: None,
				url:  None,
			})
		},
		Kind::Html => {
			let nodes = stencil_notebook::html::parse(text);
			if cx.interactive_html && stencil_notebook::html::has_script(&nodes) {
				return web_body(doc, body, Content::Html(text), cx.runtime, dark, plain, Some(text));
			}
			let wrap = doc.create(Tag::Div);
			doc.add_class(wrap, "nbo-html");
			doc.append(body, wrap);
			let built = html::mount(doc, wrap, &nodes, &html::Cx {
				images: cx.images,
				block:  cx.block,
				dir:    cx.dir,
			});
			if built.cut {
				notice(doc, body, &tr!("blocks.notebook.output_cut_short_too_many_elements_to_show"));
			}
			images.extend(built.images);
			let copy = Copyable {
				text: CopyText::Fixed(plain.unwrap_or_else(|| doc.text_content(wrap))),
				html: Some(text.to_owned()),
				file: None,
				url:  None,
			};
			(Body::Static, copy)
		},
		Kind::Javascript => web_body(doc, body, Content::Script(text), cx.runtime, dark, plain, None),
		Kind::Markdown | Kind::Latex => {
			let source = if kind == Kind::Latex {
				latex(text)
			} else {
				text.to_owned()
			};
			let view = cx.images.wire(
				MarkdownView::default().source(source),
				cx.block,
				cx.dir.to_owned(),
				None,
			);
			let handle = lightbox::hooked(view).mount(doc, body);
			doc.add_class(handle.root, "nbo-md");
			(Body::Markdown(Box::new(handle)), fixed(Some(text.to_owned())))
		},
		Kind::Image(file) => {
			let el = doc.create(Tag::Img);
			doc.add_class(el, "nbo-img");
			let unconfined = meta
				.and_then(|m| m.get("unconfined"))
				.and_then(Value::as_bool)
				.unwrap_or(false);
			doc.toggle_class(el, "unconfined", unconfined);
			doc.toggle_class(body, "unconfined", unconfined);
			match metadata.get("needs_background").and_then(Value::as_str) {
				Some("light") => doc.add_class(el, "plate-light"),
				Some("dark") => doc.add_class(el, "plate-dark"),
				_ => {},
			}
			if let Some(alt) = plain.as_deref().filter(|t| !t.is_empty()) {
				doc.set_attr(el, "alt", alt.to_owned());
			}
			doc.append(body, el);
			let want = ["width", "height"].map(|k| {
				meta
					.and_then(|m| m.get(k))
					.and_then(Value::as_f64)
					.filter(|v| v.is_finite() && *v > 0.0)
					.map(|v| v as f32)
			});
			let src = if file == FileType::Svg {
				Src::Bytes(text.as_bytes())
			} else {
				Src::Base64(text)
			};
			let (key, picture, hold) = cx.images.picture(doc, src, images::header_size(src));
			let hold = ImageSlot::own(doc, el, hold);
			let slot = ImageSlot { el, key, want, hold };
			slot.show(doc, picture);
			images.push(slot);
			let payload = if file == FileType::Svg {
				Payload::Text(Rc::from(text))
			} else {
				Payload::Base64(Rc::from(text))
			};
			let copy = Copyable {
				text: CopyText::Fixed(plain.unwrap_or_default()),
				html: None,
				file: Some((payload, file)),
				url:  None,
			};
			(Body::Static, copy)
		},
		Kind::Json => {
			let value = value.cloned().unwrap_or(Value::Null);
			let pretty = serde_json::to_string_pretty(&value).unwrap_or_default();
			json::mount(doc, body, value);
			(Body::Static, fixed(Some(pretty)))
		},
		Kind::Pdf => {
			pdf_chip(doc, body, text, cx.dir);
			let copy = Copyable {
				text: CopyText::Fixed(plain.unwrap_or_default()),
				html: None,
				file: Some((Payload::Base64(Rc::from(text)), FileType::Pdf)),
				url:  None,
			};
			(Body::Static, copy)
		},
	}
}

/// The class a row gets for what it shows.
const fn kind_class(kind: Kind) -> &'static str {
	match kind {
		Kind::Javascript => "k-web",
		Kind::Html => "k-html",
		Kind::Markdown => "k-md",
		Kind::Latex => "k-latex",
		Kind::Image(_) => "k-img",
		Kind::Json => "k-json",
		Kind::Pdf => "k-pdf",
		Kind::Plain => "k-text",
	}
}

/// Mounts a text body showing `text`.
fn text_body(
	doc: &mut Document,
	body: NodeId,
	text: &str,
) -> (Rc<RefCell<StreamView>>, Rc<RefCell<String>>) {
	let mut view = StreamView::mount(doc, body);
	view.set(doc, text);
	let shared = view.text();
	(Rc::new(RefCell::new(view)), shared)
}

/// Mounts a web view body showing `content`; `html`: the fragment, for
/// Copy's rich flavor. In a browser tab the page is a `blob:` URL in a
/// sandboxed frame. Without a page, a notice and the plain text.
#[cfg(wasm)]
fn web_body(
	doc: &mut Document,
	body: NodeId,
	content: Content<'_>,
	_runtime: &Path,
	dark: bool,
	plain: Option<String>,
	html: Option<&str>,
) -> (Body, Copyable) {
	let copy = Copyable {
		text: CopyText::Fixed(plain.clone().unwrap_or_default()),
		html: html.map(str::to_owned),
		file: None,
		url:  None,
	};
	match web::Blob::new(content, dark) {
		Ok(blob) => {
			web::mount(doc, body, blob.url(), true);
			(Body::Web(blob), copy)
		},
		Err(e) => {
			tracing::warn!(error = %e, "cannot make a notebook web page");
			notice(doc, body, &tr!("blocks.notebook.interactive_output_couldn_t_load"));
			if let Some(text) = &plain {
				let (view, _) = text_body(doc, body, text);
				return (Body::Text(view), copy);
			}
			(Body::Static, copy)
		},
	}
}

/// Mounts a web view body showing `content`; `html`: the fragment, for
/// Copy's rich flavor. Without a page (the runtime directory is not
/// writable), a notice and the plain text.
#[cfg(native)]
fn web_body(
	doc: &mut Document,
	body: NodeId,
	content: Content<'_>,
	runtime: &Path,
	dark: bool,
	plain: Option<String>,
	html: Option<&str>,
) -> (Body, Copyable) {
	let copy = |url| Copyable {
		text: CopyText::Fixed(plain.clone().unwrap_or_default()),
		html: html.map(str::to_owned),
		file: None,
		url,
	};
	match web::write(runtime, content, dark) {
		Ok(path) => {
			let url = web::file_url(&path);
			// A `file://` page is already apart from the app.
			web::mount(doc, body, &url, false);
			(Body::Static, copy(Some(url)))
		},
		Err(e) => {
			tracing::warn!(error = %e, "cannot write a notebook web page");
			notice(
				doc,
				body,
				&tr!("blocks.notebook.interactive_output_needs_a_writable_runtime_folder"),
			);
			if let Some(text) = &plain {
				let (view, _) = text_body(doc, body, text);
				return (Body::Text(view), copy(None));
			}
			(Body::Static, copy(None))
		},
	}
}

/// Appends a quiet notice line.
fn notice(doc: &mut Document, body: NodeId, text: &str) {
	let el = doc.create(Tag::Div);
	ui!(patch doc, el =>
		<div class="nbo-note">
			<i:info class="ico" aria-hidden="true"/>
			<span>{text}</span>
		</div>
	);
	doc.append(body, el);
}

/// A PDF output's chip: icon, label, size and Save….
fn pdf_chip(doc: &mut Document, body: NodeId, data: &str, dir: &Path) {
	let bytes = data.bytes().filter(|b| !b.is_ascii_whitespace()).count() / 4 * 3;
	let payload = Payload::Base64(Rc::from(data));
	let dir = dir.to_owned();
	let chip = doc.create(Tag::Div);
	ui!(patch doc, chip =>
		<div class="nbo-file">
			<i:file-pdf class="ico" aria-hidden="true"/>
			<span class="lbl">{tr!("blocks.notebook.pdf_output")}</span>
			<span class="meta">{file_size(bytes)}</span>
			<button class="nbo-btn" title={tr!("blocks.notebook.save_the_pdf")}
				on:click={move |doc: &mut Document, ev: &mut Event| {
					ev.stop();
					doc.emit(ev.current, OutputAction::SavePdf {
						payload: payload.clone(),
						dir:     dir.clone(),
					});
				}}>
				{tr!("blocks.notebook.save_2")}
			</button>
		</div>
	);
	doc.append(body, chip);
}

/// `bytes` in binary units (`12 KB`).
fn file_size(bytes: usize) -> String {
	const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
	let mut value = bytes as f64;
	let mut unit = 0;
	while value >= 1024.0 && unit + 1 < UNITS.len() {
		value /= 1024.0;
		unit += 1;
	}
	if unit == 0 || value >= 10.0 {
		format!("{value:.0} {}", UNITS[unit])
	} else {
		format!("{value:.1} {}", UNITS[unit])
	}
}

/// TeX for the markdown view: bare TeX wrapped in `$$…$$`; `\[…\]` and
/// `\(…\)` turned into dollars; dollar-delimited text kept.
fn latex(tex: &str) -> String {
	let t = tex.trim();
	if t.starts_with('$') {
		return t.to_owned();
	}
	if let Some(inner) = t.strip_circumfix("\\[", "\\]") {
		return format!("$$\n{}\n$$", inner.trim());
	}
	if let Some(inner) = t.strip_circumfix("\\(", "\\)") {
		return format!("${}$", inner.trim());
	}
	format!("$$\n{t}\n$$")
}

/// Whether the document shows the dark theme.
fn dark(doc: &Document) -> bool {
	doc.attr(doc.root(), "data-theme")
		.and_then(|v| v.text())
		.is_some_and(|t| t == "dark")
}

/// The part of the viewport where `root`'s content shows (its own box when
/// it scrolls).
fn visible(doc: &mut Document, root: NodeId, scrolled: bool) -> gfx::Rect {
	let gfx::Size { w, h } = doc.viewport;
	let page = gfx::Rect { x: 0.0, y: 0.0, w, h };
	if !scrolled {
		return page;
	}
	let r = doc.rect(root).raw();
	let top = r.y.max(0.0);
	let bottom = (r.y + r.h).min(h);
	gfx::Rect { x: page.x, y: top, w, h: (bottom - top).max(0.0) }
}

/// The menu of an output.
fn menu_items(copy: &Rc<Copyable>, dir: &Path) -> Vec<MenuItem> {
	let mut items = Vec::new();
	let c = Rc::clone(copy);
	items.push(
		MenuItem::new(tr!("blocks.notebook.copy_output"))
			.lead(Icon::Copy)
			.on_click(move |doc: &mut Document| {
				let c = Rc::clone(&c);
				crate::view::defer(doc, move |app| {
					app.system.set_clipboard(stencil_window::ClipboardData {
						text: Some(c.plain()),
						html: c.html.clone(),
						..stencil_window::ClipboardData::default()
					});
				});
			}),
	);
	if let Some((payload, file)) = &copy.file {
		let file = *file;
		let is_pdf = file == FileType::Pdf;
		if !is_pdf {
			let p = payload.clone();
			items.push(
				MenuItem::new(tr!("blocks.notebook.copy_image"))
					.lead(Icon::Image)
					.on_click(move |doc: &mut Document| {
						let p = p.clone();
						crate::view::defer(doc, move |app| {
							let Some(bytes) = p.bytes() else {
								return;
							};
							// Unrecognized bytes are taken for markup, whose error
							// says nothing about a raster.
							if file != FileType::Svg && stencil_image::Format::sniff(&bytes).is_none() {
								copy_failed(app, &tr!("blocks.notebook.unknown_image_format"));
								return;
							}
							copy_image(app, bytes);
						});
					}),
			);
		}
		let (p, dir) = (payload.clone(), dir.to_owned());
		items.push(
			MenuItem::new(if is_pdf {
				tr!("blocks.notebook.save_pdf_as")
			} else {
				tr!("blocks.notebook.save_image_as")
			})
			.lead(Icon::Download)
			.on_click(move |doc: &mut Document| {
				let (p, dir) = (p.clone(), dir.clone());
				crate::view::defer(doc, move |app| ask_save(app, &p, file, &dir));
			}),
		);
	}
	if let Some(url) = copy.url.clone() {
		items.push(MenuItem::separator());
		items.push(
			MenuItem::new(tr!("blocks.notebook.open_in_browser_block"))
				.lead(Icon::Globe)
				.on_click(move |doc: &mut Document| {
					let url = url.clone();
					crate::view::defer(doc, move |app| {
						app.session
							.new_browser(&url, crate::session::file::Where::Beside);
						app.render();
					});
				}),
		);
	}
	items
}

/// Copy image: the picture on the clipboard (SVG drawn at 2× on the GPU,
/// as the screen draws it).
pub(in crate::view) fn copy_image(app: &mut Tern, bytes: impl AsRef<[u8]> + Send + 'static) {
	let Some(format) = stencil_image::Format::sniff(bytes.as_ref()) else {
		let fonts = SvgFonts::of(&mut app.ui.fonts);
		let picture = Svg::parse(bytes.as_ref(), Some(&fonts))
			.map_err(|e| e.to_string())
			.and_then(|svg| {
				stencil_ui::picture::Picture::at_scale(svg, 2.0)
					.filter(|p| {
						let b = p.bounds();
						u64::from(b.width) * u64::from(b.height) <= stencil_ui::picture::MAX_PIXELS
					})
					.ok_or_else(|| tr!("blocks.notebook.image_too_large").into_owned())
			});
		match picture {
			Ok(picture) => {
				let size = picture.size;
				let data = stencil_window::ClipboardData::default();
				stencil_ui::picture::copy(
					&mut app.ui,
					app.stage.root(),
					picture,
					1.0,
					data,
					move |doc, data| {
						crate::view::defer(doc, move |app| {
							if let Some(data) = data {
								copied(app, data, size);
							} else {
								let [w, h] = size;
								copy_failed(app, &tr!("blocks.notebook.w_h_px", w = w, h = h));
							}
						});
					},
				);
			},
			Err(e) => copy_failed(app, &e),
		}
		return;
	};
	let decode = move || stencil_image::decode(format, bytes.as_ref(), images::LIMITS);
	#[cfg(native)]
	{
		let (tx, rx) = flume::bounded(1);
		let wake = app.ui.receive(app.stage.root(), rx, |doc, bitmap| {
			crate::view::defer(doc, move |app| copy_bitmap(app, bitmap));
		});
		stencil_thread::pool(stencil_thread::Qos::User).spawn(move || {
			let _ = tx.send(decode());
			drop(tx);
			wake.wake();
		});
	}
	#[cfg(not(native))]
	copy_bitmap(app, decode());
}

fn copy_bitmap(app: &mut Tern, bitmap: Result<stencil_image::Bitmap, stencil_image::Error>) {
	match bitmap {
		Ok(b) => {
			let size = [b.width, b.height];
			let image = stencil_window::Image {
				width:    b.width,
				height:   b.height,
				scale:    1.0,
				pixels:   Arc::from(b.pixels),
				template: false,
			};
			let data = stencil_window::ClipboardData {
				image: Some(image),
				..stencil_window::ClipboardData::default()
			};
			copied(app, data, size);
		},
		Err(e) => copy_failed(app, &e.to_string()),
	}
}

/// Puts `data`, an image of `size` pixels, on the clipboard and says so.
fn copied(app: &mut Tern, data: stencil_window::ClipboardData, [w, h]: [u32; 2]) {
	app.system.set_clipboard(data);
	stencil_kit::toast(
		&mut app.ui,
		&tr!("blocks.notebook.copied_the_image"),
		&tr!("blocks.notebook.w_h_px", w = w, h = h),
	);
}

/// Says the image could not be copied, for `reason`.
fn copy_failed(app: &mut Tern, reason: &str) {
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Error,
		&tr!("blocks.notebook.couldn_t_copy_the_image"),
		reason,
	);
}

/// The localized filter name in the Save dialog.
fn filter_name(file: FileType) -> std::borrow::Cow<'static, str> {
	match file {
		FileType::Png => tr!("blocks.notebook.png_image"),
		FileType::Jpeg => tr!("blocks.notebook.jpeg_image"),
		FileType::Gif => tr!("blocks.notebook.gif_image"),
		FileType::Webp => tr!("blocks.notebook.webp_image"),
		FileType::Bmp => tr!("blocks.notebook.bmp_image"),
		FileType::Svg => tr!("blocks.notebook.svg_image"),
		FileType::Pdf => tr!("blocks.notebook.pdf_document"),
		_ => tr!("blocks.notebook.file"),
	}
}

/// Save image as… / Save PDF as…: the system writes it where the user
/// says (a download in a browser tab, the share sheet on iOS); [`saved`]
/// reports how it went.
fn ask_save(app: &mut Tern, payload: &Payload, file: FileType, dir: &Path) {
	let Some(bytes) = payload.bytes() else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("blocks.notebook.couldn_t_read_the_output"),
			"",
		);
		return;
	};
	let ext = file
		.extension()
		.expect("images and PDFs have file extensions");
	let pdf = file == FileType::Pdf;
	// A remote notebook's folder is no path here.
	let directory = Some(dir.to_owned()).filter(|d| d.is_dir());
	let noun = if pdf { "PDF" } else { "image" };
	app.system.save_file_then(
		SaveDialog {
			title: Some(
				(if pdf {
					tr!("blocks.notebook.save_pdf_as_2")
				} else {
					tr!("blocks.notebook.save_image_as_2")
				})
				.into_owned(),
			),
			button: Some(tr!("blocks.notebook.save").into_owned()),
			directory,
			name: Some(format!("output.{ext}")),
			filters: vec![FileFilter {
				name:       filter_name(file).into_owned(),
				extensions: vec![ext.to_owned()],
			}],
			..SaveDialog::default()
		},
		Arc::from(bytes),
		move |app: &mut Tern, result| saved(app, noun, &result),
	);
}

/// The Save dialog for an output's `noun` (`image`, `PDF`) answered.
fn saved(app: &mut Tern, noun: &str, result: &DialogResult) {
	match result {
		DialogResult::Written(Ok(true)) => {
			stencil_kit::toast(
				&mut app.ui,
				&tr!("blocks.notebook.saved_the_noun", noun = stencil_i18n::Arg::display(&noun)),
				"",
			);
		},
		DialogResult::Written(Err(e)) => {
			tracing::error!(error = %e, "cannot save a notebook output");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!(
					"blocks.notebook.couldn_t_save_the_noun",
					noun = stencil_i18n::Arg::display(&noun)
				),
				e,
			);
		},
		_ => {},
	}
}

#[cfg(test)]
mod tests {
	use super::latex;

	#[test]
	fn latex_gets_display_delimiters() {
		assert_eq!(latex("x^2"), "$$\nx^2\n$$");
		assert_eq!(latex("$x$"), "$x$");
		assert_eq!(latex("\\[ a \\]"), "$$\na\n$$");
		assert_eq!(latex("\\(a\\)"), "$a$");
	}
}
