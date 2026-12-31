//! [`PdfView`]: the native GPU PDF viewer (`Mode::Pdf`).
//!
//! Opens PDF bytes off the UI thread via `stencil_code::work`, lays out a
//! continuous vertical stack of pages inside a native scroll container, renders
//! visible pages (+ 1-page lookahead) into `stencil_pdf_gfx::PdfDrawing`s with
//! an LRU [`PageCache`], and supports zoom, rotation, outline navigation,
//! encrypted PDF password unlock, text selection & copy, cross-page search, and
//! interactive link annotations.

use std::{
	cell::RefCell,
	rc::Rc,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use stencil_code::{
	CodePolicy, MenuContext, OpenTarget,
	find::{FindAction, FindBar, FindDirection, FindSkin, Hits, Mode as FindMode},
	keys::Chord,
	work::{self, Budget, Handle, Task},
};
use stencil_hash::{HashMap, HashSet};
use stencil_icons::Icon;
use stencil_kit::IconButton;
use stencil_math::{Rect, Size, Vec2};
use stencil_pdf::{
	Annotation, AnnotationAction, AnnotationType, Destination, DestinationFit, DocumentOptions,
	OutlineItem, PdfDocument, PdfError, PdfMetadata, TextContent,
};
use stencil_pdf_gfx::{PageCache, PdfDrawing, PdfFonts};
use stencil_thread::Wake;
use stencil_ui::{
	BeforeInput, Cursor, Document, EditCommand, EditContext, Event, EventKind, Key, Modifiers,
	NodeId, PointerButton, ScrollBehavior, Tag, TimerId,
	css::{Length, Property as P},
	ui,
};

pub use self::notes::{PdfMark, PdfPassage, PdfSpan};
use super::paint::{LiveZoom, PageHighlight, PageSlot, PdfScene, PdfStagePainted, Shared};
use crate::host::{EditorAction, EditorPolicy, with_state};

mod notes;

/// Vertical gap between consecutive PDF pages (CSS px).
const PAGE_GAP: f32 = 16.0;
/// Horizontal padding around the page stack (CSS px).
const STAGE_PAD_X: f32 = 24.0;
/// Vertical padding above the first and below the last page (CSS px).
const STAGE_PAD_Y: f32 = 20.0;
/// Minimum zoom percentage.
const MIN_ZOOM_PCT: f32 = 25.0;
/// Maximum zoom percentage.
const MAX_ZOOM_PCT: f32 = 400.0;
/// Settle delay (ms) after the last live pinch or `Ctrl/Cmd+Wheel` tick before
/// committing DOM layout and crisp vector re-rasterization.
const LIVE_ZOOM_SETTLE_MS: f64 = 100.0;
/// Stepped zoom levels (percent).
const ZOOM_STEPS: &[f32] = &[
	25.0, 33.0, 50.0, 67.0, 75.0, 90.0, 100.0, 110.0, 125.0, 150.0, 175.0, 200.0, 250.0, 300.0,
	400.0,
];
/// Memory budget for the LRU rendered-page cache (64 MiB).
const CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// Maximum concurrent background page render tasks.
const MAX_IN_FLIGHT_PAGES: usize = 4;
/// Keyboard arrow scroll step (CSS px).
const ARROW_SCROLL_PX: f32 = 48.0;
/// Maximum drag distance (CSS px) that still counts as a click on a link.
const CLICK_SLOP_PX: f32 = 4.0;

/// Monotonic document id counter so retained GPU fragments never collide across
/// files.
static NEXT_DOC_ID: AtomicU64 = AtomicU64::new(1);

/// Zoom mode of a [`PdfView`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PdfZoom {
	/// Fit the widest page inside the viewport width.
	#[default]
	FitWidth,
	/// Fit the current page completely inside the viewport.
	FitPage,
	/// Explicit zoom percentage (`25.0..=400.0`).
	Percent(f32),
}

/// Status facts exposed for the toolbar and status bar.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PdfFacts {
	/// Total number of pages in the document.
	pub num_pages:    usize,
	/// Current 1-based page number (`0` when empty).
	pub current_page: usize,
	/// Size of the current (or first) page in PDF points.
	pub page_size:    Option<Size>,
	/// PDF header version (for example `"1.7"`).
	pub version:      String,
	/// Document title from metadata, if present.
	pub title:        Option<String>,
	/// Whether the document is encrypted.
	pub encrypted:    bool,
	/// Raw file size in bytes.
	pub bytes:        u64,
	/// Current effective zoom percentage.
	pub zoom:         f32,
}

/// Lightweight per-page metadata extracted immediately when a PDF opens.
#[derive(Clone, Copy, Debug)]
struct PageMeta {
	view_box: Rect,
	rotate:   i32,
	size:     Size,
}

/// Output of [`OpenTask`] when a PDF opens successfully.
struct OpenedDoc {
	doc:          PdfDocument,
	pages:        Vec<PageMeta>,
	metadata:     PdfMetadata,
	outline:      Vec<OutlineItem>,
	page_labels:  Option<Vec<String>>,
	version:      String,
	is_encrypted: bool,
	stamp:        u64,
}

/// Failure modes of [`OpenTask`].
enum OpenError {
	PasswordRequired,
	InvalidPassword,
	Other(String),
}

/// Background worker task opening a PDF document from bytes.
struct OpenTask {
	bytes:    Arc<[u8]>,
	password: Option<String>,
	done:     bool,
}

impl Task for OpenTask {
	type Out = Result<OpenedDoc, OpenError>;

	fn run(&mut self, _budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		if !self.done {
			self.done = true;
			let opts = DocumentOptions { password: self.password.clone() };
			let res = match stencil_pdf::get_document(Arc::clone(&self.bytes), opts) {
				Ok(doc) => {
					let num = doc.num_pages();
					let mut pages = Vec::with_capacity(num);
					for i in 0..num {
						if let Ok(page) = doc.page(i) {
							let view_box = page.view();
							let rotate = page.rotate();
							let size = doc
								.page_size(i)
								.unwrap_or_else(|_| Size::new(view_box.w, view_box.h));
							pages.push(PageMeta { view_box, rotate, size });
						}
					}
					let metadata = doc.metadata();
					let outline = doc.outline();
					let page_labels = doc.page_labels();
					let version = doc.version().to_owned();
					let is_encrypted = doc.is_encrypted();
					let stamp = stencil_hash::stable_hash(&self.bytes);
					Ok(OpenedDoc {
						doc,
						pages,
						metadata,
						outline,
						page_labels,
						version,
						is_encrypted,
						stamp,
					})
				},
				Err(PdfError::PasswordRequired) => Err(OpenError::PasswordRequired),
				Err(PdfError::InvalidPassword) => Err(OpenError::InvalidPassword),
				Err(e) => Err(OpenError::Other(e.to_string())),
			};
			out.push(res);
		}
		true
	}
}

/// Output of [`RenderPageTask`].
struct PageRendered {
	page_index:  usize,
	drawing:     Result<Arc<PdfDrawing>, String>,
	text:        Option<Arc<TextContent>>,
	annotations: Option<Arc<[Annotation]>>,
}

/// Background worker task rendering one page to a GPU [`PdfDrawing`] and
/// extracting its searchable text and annotations.
struct RenderPageTask {
	doc:        PdfDocument,
	page_index: usize,
	fonts:      PdfFonts,
	done:       bool,
}

impl Task for RenderPageTask {
	type Out = PageRendered;

	fn run(&mut self, _budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		if !self.done {
			self.done = true;
			let rendered = match self.doc.page(self.page_index) {
				Ok(page) => {
					let (drawing, text) = match PdfDrawing::from_page_with_text(&page, Some(&self.fonts))
					{
						Ok((drawing, text)) => (Ok(Arc::new(drawing)), Some(text)),
						Err(e) => (Err(e.to_string()), None),
					};
					let annotations = page.annotations().ok();
					PageRendered { page_index: self.page_index, drawing, text, annotations }
				},
				Err(e) => PageRendered {
					page_index:  self.page_index,
					drawing:     Err(e.to_string()),
					text:        None,
					annotations: None,
				},
			};
			out.push(rendered);
		}
		true
	}
}

/// One search hit in PDF page coordinates.
#[derive(Clone, Debug)]
struct PdfSearchHit {
	page:  usize,
	rects: Vec<Rect>,
}

/// Background worker task searching extracted text across every page of a PDF.
struct SearchTask {
	doc:            PdfDocument,
	query:          String,
	case_sensitive: bool,
	next_page:      usize,
}

impl Task for SearchTask {
	type Out = Vec<PdfSearchHit>;

	fn run(&mut self, budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		let total = self.doc.num_pages();
		let mut batch = Vec::new();
		while self.next_page < total {
			let idx = self.next_page;
			self.next_page += 1;
			if let Ok(page) = self.doc.page(idx)
				&& let Ok(tc) = page.text_content()
			{
				for m in tc.search(&self.query, self.case_sensitive) {
					batch.push(PdfSearchHit { page: idx, rects: m.rects });
				}
			}
			if budget.over() {
				if !batch.is_empty() {
					out.push(batch);
				}
				return false;
			}
		}
		if !batch.is_empty() {
			out.push(batch);
		}
		true
	}
}

/// Character-level position inside a PDF document's extracted text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TextPos {
	page: usize,
	item: usize,
	ch:   usize,
}

/// Active pointer drag state on the PDF canvas.
#[derive(Clone, Copy, Debug)]
struct DragState {
	start_x: f32,
	start_y: f32,
	moved:   bool,
	link:    bool,
}

/// Document point anchored to a specific scroll-viewport position across zoom
/// or rotation (preserves both X and Y scroll coordinates).
#[derive(Clone, Copy, Debug)]
struct ZoomAnchor {
	/// 0-based page index closest to the anchor point.
	page_idx: usize,
	/// Fractional X position inside `page.rect` (`0.0`..=`1.0`).
	norm_x:   f32,
	/// Fractional Y position inside `page.rect` (`0.0`..=`1.0`).
	norm_y:   f32,
	/// Anchor point in `.ed-pdf-scroll` viewport coordinates (CSS px).
	view:     Vec2,
}

/// Handle to a mounted [`PdfView`], identifying its root [`NodeId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PdfHandle {
	root: NodeId,
}

impl PdfHandle {
	/// Wraps the root node of a mounted [`PdfView`].
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// The `.ed-pdf` root element.
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Borrows the mounted [`PdfView`], if still present.
	pub fn get(self, doc: &Document) -> Option<&PdfView> {
		doc.state::<PdfView>(self.root)
	}

	/// Mutably accesses the mounted [`PdfView`], returning `None` if removed.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut PdfView) -> R,
	) -> Option<R> {
		with_state::<PdfView, R>(doc, self.root, f)
	}
}

/// Native GPU PDF viewer (see the module docs).
pub struct PdfView {
	/// `.ed-pdf` root container.
	root:            NodeId,
	/// `.ed-pdf-outline` collapsible sidebar.
	sidebar:         NodeId,
	/// `.ed-pdf-outline-list` tree container.
	outline_list:    NodeId,
	/// `.ed-pdf-scroll` native scroll viewport.
	scroll:          NodeId,
	/// Shared overlay scrollbar attached to [`Self::scroll`].
	scrollbar:       stencil_kit::ScrollbarHandle,
	/// `.ed-pdf-canvas` painted multi-page surface.
	canvas:          NodeId,
	/// `.ed-pdf-overlay` password prompt or error card.
	overlay:         NodeId,
	/// Active password `<input>` when prompting to unlock an encrypted PDF.
	pw_input:        Option<NodeId>,
	/// `.ed-pdf-tools` toolbar controls mounted into `FileView::head.tools`.
	tools:           NodeId,
	/// Outline toggle button (hidden when document has no bookmarks).
	outline_btn:     NodeId,
	/// Separator after outline toggle (hidden with outline button).
	outline_sep:     NodeId,
	/// Previous-page button.
	prev_btn:        NodeId,
	/// `"1 / 12"` page readout label.
	page_readout:    NodeId,
	/// Next-page button.
	next_btn:        NodeId,
	/// Zoom readout label (`"Fit"`, `"125%"`).
	zoom_readout:    NodeId,
	/// Zoom cycle button wrapping [`Self::zoom_readout`].
	zoom_btn:        NodeId,
	/// Outline sidebar heading label.
	outline_title:   NodeId,
	/// Comment button, where the host takes comments
	/// ([`EditorPolicy::comments`]).
	comment_btn:     Option<NodeId>,
	/// Shared scene read by [`PdfStagePainted`].
	scene:           Shared,
	/// Shared font handle for `PdfDrawing::new`.
	fonts:           PdfFonts,
	/// LRU cache of rendered page drawings.
	cache:           PageCache,
	/// Waker used for background worker tasks.
	waker:           Wake,
	/// Raw PDF bytes currently shown or being opened.
	bytes:           Option<Arc<[u8]>>,
	/// Unique id of the currently loaded document.
	doc_id:          u64,
	/// Open document handle, once loaded.
	doc:             Option<PdfDocument>,
	/// The hash of the open document's bytes ([`Self::stamp`]).
	stamp:           u64,
	/// Document metadata.
	metadata:        Option<PdfMetadata>,
	/// Document outline tree.
	outline:         Vec<OutlineItem>,
	/// Optional custom `/PageLabels`.
	page_labels:     Option<Vec<String>>,
	/// PDF header version string.
	version:         String,
	/// Whether the PDF is encrypted.
	encrypted:       bool,
	/// Whether an encrypted PDF is waiting for a password.
	locked:          bool,
	/// Fatal open error message, if any.
	error:           Option<String>,
	/// Whether the outline sidebar is open.
	outline_open:    bool,
	/// Active zoom mode.
	zoom:            PdfZoom,
	/// Committed scale factor (CSS px per PDF pt) at which DOM layout and
	/// retained page fragments are built.
	scale:           f32,
	/// Active GPU preview zoom during live pinch / `Ctrl/Cmd+Wheel` gestures.
	live_zoom:       Option<LiveZoom>,
	/// Pending settle timer for [`Self::live_zoom`].
	live_zoom_timer: Option<TimerId>,
	/// User clockwise rotation (`0`, `90`, `180`, `270`).
	rotation:        i32,
	/// Last observed viewport size of `.ed-pdf-scroll` (CSS px).
	viewport:        Size,
	/// Laid-out CSS size of `.ed-pdf-canvas` (CSS px).
	canvas_size:     Size,
	/// Last observed scroll position of `.ed-pdf-scroll` (CSS px).
	last_scroll:     (f32, f32),
	/// Reading position kept while replacement bytes open asynchronously.
	reload_anchor:   Option<ZoomAnchor>,
	/// Current 0-based page index.
	current_page:    usize,
	/// Whether visible-page queueing/eviction needs to run.
	pages_dirty:     bool,
	/// Page indices that currently have a `drawing` attached in `scene.pages`
	/// (avoids O(N) full-document scans on scroll/eviction).
	attached_pages:  Vec<usize>,
	/// Document open task currently running.
	opening:         Option<Handle<Result<OpenedDoc, OpenError>>>,
	/// Per-page background render tasks currently running.
	in_flight:       HashMap<usize, Handle<PageRendered>>,
	/// Pages whose rendering failed (avoid re-spawning forever).
	failed_pages:    HashSet<usize>,
	/// Cached extracted text per page.
	text_cache:      HashMap<usize, Arc<TextContent>>,
	/// Cached annotations per page.
	annot_cache:     HashMap<usize, Arc<[Annotation]>>,
	/// Active text selection `(anchor, head)`.
	selection:       Option<(TextPos, TextPos)>,
	/// Pointer drag state while mouse button is held on the canvas.
	drag:            Option<DragState>,
	/// The box around a passage to comment on ([`notes`]).
	region:          notes::Region,
	/// The passages commented on ([`Self::set_marks`]).
	marks:           Vec<PdfMark>,
	/// Floating find bar (`Cmd/Ctrl+F` & `Ctrl+G`).
	find:            FindBar,
	/// Active cross-page search worker.
	searching:       Option<Handle<Vec<PdfSearchHit>>>,
	/// All hits found for the active query in document order.
	search_hits:     Vec<PdfSearchHit>,
	/// Index of the active hit in `search_hits`.
	current_hit:     Option<usize>,
	/// Whether the next arriving search batch should auto-jump to a hit.
	seek_hit:        bool,
	/// Cached toolbar text so we avoid redundant DOM writes.
	shown_page_text: String,
	/// Cached zoom readout text.
	shown_zoom_text: String,
	/// Cached `disabled` state of `prev_btn` to avoid redundant DOM writes.
	prev_disabled:   bool,
	/// Cached `disabled` state of `next_btn` to avoid redundant DOM writes.
	next_disabled:   bool,
	/// Last cursor set on `.ed-pdf-canvas` to avoid redundant cursor writes.
	last_cursor:     Option<Cursor>,
	/// Monotonic key for `.ed-pdf-overlay` reconciliation.
	overlay_gen:     u64,
	/// Localization revision the mount-time labels were rendered with.
	i18n_revision:   u64,
}

impl PdfView {
	/// Mounts a PDF viewer into `parent` and its toolbar controls into `tools`.
	pub fn mount(ui: &mut Document, parent: NodeId, tools: NodeId, waker: &Wake) -> PdfHandle {
		let (
			mut shell,
			mut sidebar,
			mut outline_title,
			mut outline_list,
			mut scroll,
			mut canvas,
			mut overlay,
			mut find_host,
		) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let root = ui!(retain ui, parent =>
			<div class="ed-pdf" tabindex="0" role="document" aria-label={stencil_i18n::tr!("pdf.document")}>
				<div ref={&mut shell} class="ed-pdf-shell">
					<aside ref={&mut sidebar} class="ed-pdf-outline ed-off" aria-label={stencil_i18n::tr!("pdf.document_outline")}>
						<div class="ed-pdf-outline-head">
							<span ref={&mut outline_title} class="ed-pdf-outline-title">{stencil_i18n::tr!("pdf.outline")}</span>
						</div>
						<div ref={&mut outline_list} class="ed-pdf-outline-list" role="tree"/>
					</aside>
					<div ref={&mut scroll} class="ed-pdf-scroll">
						<div ref={&mut canvas} class="ed-pdf-canvas"/>
					</div>
				</div>
				<div ref={&mut overlay} class="ed-pdf-overlay ed-off"/>
				<div ref={&mut find_host} class="ed-findhost"/>
			</div>
		);
		let scrollbar = stencil_kit::Scrollbar::attach(ui, shell, scroll).observe_content(ui, canvas);

		let (
			mut outline_slot,
			mut outline_sep,
			mut prev_slot,
			mut page_readout,
			mut next_slot,
			mut zoom_out_slot,
			mut zoom_btn,
			mut zoom_readout,
			mut zoom_in_slot,
			mut rotate_slot,
			mut comment_slot,
		) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let tools_root = ui!(retain ui, tools =>
			<span class="ed-pdf-tools">
				<span ref={&mut outline_slot}/>
				<span ref={&mut outline_sep} class="ed-pdf-sep ed-off" aria-hidden="true"/>
				<span ref={&mut prev_slot}/>
				<span ref={&mut page_readout} class="ed-pdf-page">"—"</span>
				<span ref={&mut next_slot}/>
				<span class="ed-pdf-sep" aria-hidden="true"/>
				<span ref={&mut zoom_out_slot}/>
				<button ref={&mut zoom_btn} class="ed-pdf-zoom-btn" title={stencil_i18n::tr!("pdf.cycle_zoom")} aria-label={stencil_i18n::tr!("media_image.zoom")}
					on:pointerdown={|_, ev| ev.stop()}
					on:click={move |ui, _| {
						PdfHandle::from_root(root).with(ui, |ui, view| {
							view.cycle_zoom(ui);
						});
					}}>
					<span ref={&mut zoom_readout} class="ed-pdf-zoom-t">{stencil_i18n::tr!("media_image.fit")}</span>
				</button>
				<span ref={&mut zoom_in_slot}/>
				<span class="ed-pdf-sep" aria-hidden="true"/>
				<span ref={&mut rotate_slot}/>
				<span ref={&mut comment_slot}/>
			</span>
		);

		let outline_btn = IconButton::default()
			.icon(Icon::Sidebar)
			.title("Toggle outline")
			.mount_in(ui, outline_slot);
		ui.add_class(outline_btn, "ed-pdf-btn");
		ui.add_class(outline_btn, "ed-off");
		ui.set_attr(outline_btn, "aria-pressed", "false");
		ui.on_event(outline_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(outline_btn, EventKind::Click, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				view.toggle_outline(ui);
			});
		});

		let prev_btn = IconButton::default()
			.icon(Icon::ChevUp)
			.title("Previous page")
			.mount_in(ui, prev_slot);
		ui.add_class(prev_btn, "ed-pdf-btn");
		ui.set_attr(prev_btn, "disabled", true);
		ui.on_event(prev_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(prev_btn, EventKind::Click, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				let target = view.current_page.saturating_sub(1);
				view.go_to_page(ui, target);
			});
		});

		let next_btn = IconButton::default()
			.icon(Icon::Chev)
			.title("Next page")
			.mount_in(ui, next_slot);
		ui.add_class(next_btn, "ed-pdf-btn");
		ui.set_attr(next_btn, "disabled", true);
		ui.on_event(next_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(next_btn, EventKind::Click, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				let target = view.current_page.saturating_add(1);
				view.go_to_page(ui, target);
			});
		});

		let zoom_out_btn = IconButton::default()
			.icon(Icon::ZoomOut)
			.title("Zoom out")
			.mount_in(ui, zoom_out_slot);
		ui.add_class(zoom_out_btn, "ed-pdf-btn");
		ui.on_event(zoom_out_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(zoom_out_btn, EventKind::Click, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				view.zoom_out(ui);
			});
		});

		let zoom_in_btn = IconButton::default()
			.icon(Icon::ZoomIn)
			.title("Zoom in")
			.mount_in(ui, zoom_in_slot);
		ui.add_class(zoom_in_btn, "ed-pdf-btn");
		ui.on_event(zoom_in_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(zoom_in_btn, EventKind::Click, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				view.zoom_in(ui);
			});
		});

		let rotate_btn = IconButton::default()
			.icon(Icon::Refresh)
			.title("Rotate clockwise")
			.mount_in(ui, rotate_slot);
		ui.add_class(rotate_btn, "ed-pdf-btn");
		ui.on_event(rotate_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(rotate_btn, EventKind::Click, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				view.rotate_cw(ui);
			});
		});

		let takes_comments = ui.context::<EditorPolicy>(root).is_some_and(|p| p.comments);
		let comment_btn = takes_comments.then(|| {
			let button = IconButton::default()
				.icon(Icon::Message)
				.title(stencil_i18n::tr!("pdf_view.comment"))
				.mount_in(ui, comment_slot);
			ui.add_class(button, "ed-pdf-btn");
			ui.set_attr(button, "aria-pressed", "false");
			ui.on_event(button, EventKind::PointerDown, |_, ev| ev.stop());
			ui.on_event(button, EventKind::Click, move |ui, _| {
				let ask = PdfHandle::from_root(root).with(ui, |ui, view| view.comment_pressed(ui));
				if ask == Some(true) {
					ui.emit(root, EditorAction::Comment);
				}
			});
			button
		});

		// Read-only edit context so standard Copy / SelectAll commands reach the
		// view.
		ui.set_edit_context(root, Some(EditContext { multiline: true, read_only: true }));
		ui.on_event(root, EventKind::BeforeInput, move |ui, ev| before_input(ui, root, ev));
		ui.on_event(root, EventKind::KeyDown, move |ui, ev| keydown(ui, root, ev));
		ui.on_event(scroll, EventKind::Wheel, move |ui, ev| wheel(ui, root, ev));
		ui.on_event(scroll, EventKind::Magnify, move |ui, ev| magnify(ui, root, ev));
		ui.on_event(canvas, EventKind::PointerDown, move |ui, ev| pointer_down(ui, root, ev));
		ui.on_event(canvas, EventKind::PointerMove, move |ui, ev| pointer_move(ui, root, ev));
		ui.on_event(canvas, EventKind::PointerUp, move |ui, ev| pointer_up(ui, root, ev));
		ui.on_event(canvas, EventKind::PointerLeave, move |ui, _| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				if !view.region_armed() {
					view.set_canvas_cursor(ui, None);
				}
			});
		});
		ui.receive_action::<FindAction>(root, on_find_action);

		let scene: Shared = Rc::new(RefCell::new(PdfScene {
			scroll_node: Some(scroll),
			scale: 1.0,
			..PdfScene::default()
		}));
		ui.set_painted(canvas, PdfStagePainted::new(&scene));

		let find = FindBar::mount(ui, find_host, FindSkin::EDITOR, false);
		let nodes = find.nodes();
		ui.set_attr(nodes.word, "hidden", true);
		ui.set_attr(nodes.regex, "hidden", true);
		ui.set_attr(nodes.within, "hidden", true);

		let fonts = PdfFonts::of(&mut ui.fonts);

		let view = Self {
			root,
			sidebar,
			outline_list,
			scroll,
			scrollbar,
			canvas,
			overlay,
			pw_input: None,
			tools: tools_root,
			outline_btn,
			outline_sep,
			prev_btn,
			page_readout,
			next_btn,
			zoom_readout,
			zoom_btn,
			outline_title,
			comment_btn,
			scene,
			fonts,
			cache: PageCache::new(CACHE_BUDGET_BYTES),
			waker: waker.clone(),
			bytes: None,
			doc_id: 0,
			doc: None,
			stamp: 0,
			metadata: None,
			outline: Vec::new(),
			page_labels: None,
			version: String::new(),
			encrypted: false,
			locked: false,
			error: None,
			outline_open: false,
			zoom: PdfZoom::FitWidth,
			scale: 1.0,
			live_zoom: None,
			live_zoom_timer: None,
			rotation: 0,
			viewport: Size::ZERO,
			canvas_size: Size::ZERO,
			last_scroll: (0.0, 0.0),
			reload_anchor: None,
			current_page: 0,
			pages_dirty: false,
			attached_pages: Vec::new(),
			opening: None,
			in_flight: HashMap::default(),
			failed_pages: HashSet::default(),
			text_cache: HashMap::default(),
			annot_cache: HashMap::default(),
			selection: None,
			drag: None,
			region: notes::Region::default(),
			marks: Vec::new(),
			find,
			searching: None,
			search_hits: Vec::new(),
			current_hit: None,
			seek_hit: false,
			shown_page_text: String::from("—"),
			shown_zoom_text: stencil_i18n::tr!("media_image.fit").into_owned(),
			prev_disabled: true,
			next_disabled: true,
			last_cursor: None,
			overlay_gen: 0,
			i18n_revision: stencil_i18n::revision(),
		};
		ui.set_state(root, view);
		PdfHandle::from_root(root)
	}

	/// `.ed-pdf` root node.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// `.ed-pdf-tools` toolbar controls node.
	pub const fn tools(&self) -> NodeId {
		self.tools
	}

	/// Gives the PDF view keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		if let Some(pw) = self.pw_input {
			ui.focus(pw);
		} else if ui.focused() != Some(self.root) {
			ui.focus(self.root);
		}
	}

	/// Shows PDF `bytes`, opening asynchronously on a worker thread. Cheap when
	/// `bytes` is the same buffer already shown.
	pub fn show(&mut self, ui: &mut Document, bytes: &Arc<[u8]>, waker: &Wake) {
		if self.bytes.as_ref().is_some_and(|b| Arc::ptr_eq(b, bytes)) {
			return;
		}
		self.waker = waker.clone();
		if let Some(page) = self.scene.borrow().pages.get(self.current_page) {
			// The center can be on a neighboring page, especially when a short
			// last page cannot scroll any higher. Anchor on the page shown.
			let mut point = self.viewport_center();
			let top = page.rect.y - ui.node(self.scroll).scroll.y;
			point.y = point.y.clamp(top, top + page.rect.h);
			self.reload_anchor = self.capture_zoom_anchor(ui, point);
		}
		self.clear(ui);
		self.bytes = Some(Arc::clone(bytes));
		self.doc_id = NEXT_DOC_ID.fetch_add(1, Ordering::Relaxed);
		self.spawn_open(None);
		ui.add_class(self.root, "loading");
	}

	/// Releases cached drawings and background tasks before unmounting.
	pub fn release(&mut self, ui: &mut Document) {
		if let Some(timer) = self.live_zoom_timer.take() {
			ui.cancel_timer_for(self.root, timer);
		}
		self.live_zoom = None;
		self.pages_dirty = false;
		self.attached_pages.clear();
		self.opening = None;
		self.in_flight.clear();
		self.searching = None;
		self.cache.clear();
		self.text_cache.clear();
		self.annot_cache.clear();
		{
			let mut scene = self.scene.borrow_mut();
			scene.live_zoom = None;
			scene.pages.clear();
		}
		ui.clear_painted(self.canvas);
	}

	/// Whether initial document open, visible page renders, any live zoom
	/// gesture, and any active search have all finished.
	pub fn settled(&self) -> bool {
		if self.opening.is_some()
			|| !self.in_flight.is_empty()
			|| self.searching.is_some()
			|| self.live_zoom.is_some()
		{
			return false;
		}
		if self.locked || self.error.is_some() || self.doc.is_none() {
			return true;
		}
		let scene = self.scene.borrow();
		if scene.pages.is_empty() {
			return true;
		}
		let (first, last) = self.visible_page_range_in(&scene);
		(first..=last).all(|idx| {
			scene
				.pages
				.get(idx)
				.is_none_or(|p| p.drawing.is_some() || self.failed_pages.contains(&idx))
		})
	}

	/// Total number of pages in the open document.
	pub fn num_pages(&self) -> usize {
		self.scene.borrow().pages.len()
	}

	/// Current 1-based page number (`0` when no document is loaded).
	pub fn current_page(&self) -> usize {
		if self.num_pages() == 0 {
			0
		} else {
			self.current_page + 1
		}
	}

	/// Status facts for the toolbar and status bar.
	pub fn facts(&self) -> Option<PdfFacts> {
		let scene = self.scene.borrow();
		let num_pages = scene.pages.len();
		if self.doc.is_none() || num_pages == 0 {
			return None;
		}
		let page_size = scene
			.pages
			.get(self.current_page)
			.or_else(|| scene.pages.first())
			.map(|p| p.base_size);
		Some(PdfFacts {
			num_pages,
			current_page: self.current_page + 1,
			page_size,
			version: self.version.clone(),
			title: self.metadata.as_ref().and_then(|m| m.title.clone()),
			encrypted: self.encrypted,
			bytes: self.bytes.as_ref().map_or(0, |b| b.len() as u64),
			zoom: self.effective_scale() * 100.0,
		})
	}

	/// One-line summary for the file toolbar's `.ed-facts` slot
	/// (e.g. `"12 pages · 612 × 792 pt · PDF 1.7"`).
	pub fn summary(&self) -> String {
		if self.locked {
			return String::from("Encrypted PDF");
		}
		let Some(f) = self.facts() else {
			return String::new();
		};
		let pages = if f.num_pages == 1 {
			String::from("1 page")
		} else {
			format!("{} pages", f.num_pages)
		};
		let mut parts = vec![pages];
		if let Some(sz) = f.page_size {
			parts.push(format!("{} × {} pt", sz.w.round() as i32, sz.h.round() as i32));
		}
		if !f.version.is_empty() {
			parts.push(format!("PDF {}", f.version));
		}
		parts.join(" · ")
	}

	/// Per-frame update: drains document open, page renders, and cross-page
	/// search results, settles live GPU zoom gestures, tracks viewport/scroll
	/// changes, and queues visible pages when dirty.
	pub fn tick(&mut self, ui: &mut Document, now: f64) -> bool {
		let mut busy = false;

		// 0a. A language switch re-renders mount-time labels in place; the
		// open document, scroll position and zoom stay untouched.
		let revision = stencil_i18n::revision();
		if revision != self.i18n_revision {
			self.i18n_revision = revision;
			ui.set_attr(self.root, "aria-label", stencil_i18n::tr!("pdf.document").into_owned());
			ui.set_attr(
				self.sidebar,
				"aria-label",
				stencil_i18n::tr!("pdf.document_outline").into_owned(),
			);
			ui.set_text(self.outline_title, &stencil_i18n::tr!("pdf.outline"));
			ui.set_attr(self.zoom_btn, "title", stencil_i18n::tr!("pdf.cycle_zoom").into_owned());
			ui.set_attr(
				self.zoom_btn,
				"aria-label",
				stencil_i18n::tr!("media_image.zoom").into_owned(),
			);
			self.shown_zoom_text.clear();
			self.sync_toolbar_readouts(ui);
		}

		// 0. Settle live GPU preview zoom once its debounce window elapses.
		if let Some(live) = self.live_zoom
			&& now >= live.settle_at
		{
			self.commit_live_zoom(ui);
		}

		// 1. Drain document open task.
		if let Some(opening) = &self.opening {
			let mut result = None;
			let done = opening.drain(|item| result = Some(item));
			match result {
				Some(Ok(opened)) => {
					self.opening = None;
					self.finish_open(ui, opened);
				},
				Some(Err(OpenError::PasswordRequired)) => {
					self.opening = None;
					self.show_password_prompt(ui, false);
				},
				Some(Err(OpenError::InvalidPassword)) => {
					self.opening = None;
					self.show_password_prompt(ui, true);
				},
				Some(Err(OpenError::Other(msg))) => {
					self.opening = None;
					self.show_error(ui, &msg);
				},
				None if done => {
					self.opening = None;
					self.show_error(ui, &stencil_i18n::tr!("pdf.open_cancelled"));
				},
				None => busy = true,
			}
		}

		// 2. Drain completed page renders.
		if !self.in_flight.is_empty() {
			let mut finished = Vec::new();
			let mut results = Vec::new();
			for (&idx, handle) in &self.in_flight {
				let mut landed = None;
				let done = handle.drain(|r| landed = Some(r));
				if let Some(r) = landed {
					results.push(r);
					finished.push(idx);
				} else if done {
					finished.push(idx);
				}
			}
			let freed = !finished.is_empty();
			for idx in finished {
				self.in_flight.remove(&idx);
			}
			let mut painted = false;
			for res in results {
				if let Some(tc) = res.text {
					self.text_cache.insert(res.page_index, Arc::clone(&tc));
					let mut scene = self.scene.borrow_mut();
					if let Some(slot) = scene.pages.get_mut(res.page_index) {
						slot.text = Some(tc);
						scene.a11y_gen = scene.a11y_gen.wrapping_add(1);
					}
				}
				if let Some(annots) = res.annotations {
					self.annot_cache.insert(res.page_index, annots);
				}
				match res.drawing {
					Ok(drawing) => {
						self
							.cache
							.insert(self.doc_id, res.page_index, Arc::clone(&drawing));
						let mut scene = self.scene.borrow_mut();
						if let Some(slot) = scene.pages.get_mut(res.page_index) {
							let was_empty = slot.drawing.is_none();
							slot.drawing = Some(drawing);
							slot.drawing_gen = slot.drawing_gen.wrapping_add(1);
							if was_empty {
								self.attached_pages.push(res.page_index);
							}
							painted = true;
						}
					},
					Err(err) => {
						tracing::warn!(page = res.page_index, error = %err, "failed to render PDF page");
						self.failed_pages.insert(res.page_index);
					},
				}
			}
			if freed {
				self.pages_dirty = true;
			}
			if painted {
				ui.mark_paint(self.canvas);
			}
			if !self.in_flight.is_empty() {
				busy = true;
			}
		}

		// 3. Drain cross-page search results.
		if let Some(searching) = &self.searching {
			let mut added = false;
			let done = searching.drain(|batch| {
				if !batch.is_empty() {
					self.search_hits.extend(batch);
					added = true;
				}
			});
			if done {
				self.searching = None;
			} else {
				busy = true;
			}
			if added || done {
				self.sync_find_hits(ui, added);
			}
		}

		// 4. Advance find-bar fade & count label.
		let faded = self.find.tick(ui, now);
		let find_alpha = self.compute_find_alpha(now);
		{
			let mut scene = self.scene.borrow_mut();
			if (scene.find_alpha - find_alpha).abs() > 1e-4 {
				scene.find_alpha = find_alpha;
				ui.mark_paint(self.canvas);
			}
		}
		if self.find.fade() > now {
			busy = true;
		}
		if faded {
			self.scene.borrow_mut().match_rects.clear();
			ui.mark_paint(self.canvas);
		}

		// 5. Sync viewport size, scroll position, and queue visible pages.
		if self.doc.is_some() {
			self.sync_viewport_and_pages(ui);
			if !self.in_flight.is_empty() {
				busy = true;
			}
		}

		work::drive(ui);
		busy
	}

	/// Post-layout hook called by `FileView::fit`: keeps `FitWidth` / `FitPage`
	/// layout synchronized with the pane's laid-out viewport size.
	pub fn fit(&mut self, ui: &mut Document) {
		if self.doc.is_some() {
			self.sync_viewport_and_pages(ui);
		}
	}

	/// Scrolls smoothly to 0-based `page_index`.
	pub fn go_to_page(&mut self, ui: &mut Document, page_index: usize) {
		if self.live_zoom.is_some() {
			self.commit_live_zoom(ui);
		}
		let count = self.num_pages();
		if count == 0 {
			return;
		}
		let idx = page_index.min(count - 1);
		let target_y = {
			let scene = self.scene.borrow();
			scene
				.pages
				.get(idx)
				.map_or(0.0, |p| (p.rect.y - STAGE_PAD_Y * 0.5).max(0.0))
		};
		let sx = ui.node(self.scroll).scroll.x;
		ui.scroll_to(self.scroll, sx, target_y, ScrollBehavior::Smooth);
		self.set_current_page(ui, idx);
		self.pages_dirty = true;
		self.queue_visible_pages();
	}

	/// Navigates to an internal PDF [`Destination`].
	pub fn go_to_destination(&mut self, ui: &mut Document, dest: &Destination) {
		if self.live_zoom.is_some() {
			self.commit_live_zoom(ui);
		}
		let resolved_page = dest.page_index.or_else(|| {
			let name = dest.named.as_deref()?;
			let doc = self.doc.as_ref()?;
			doc.destinations().get(name).and_then(|d| d.page_index)
		});
		let Some(page_idx) = resolved_page else {
			return;
		};
		let count = self.num_pages();
		if page_idx >= count {
			return;
		}

		// Apply destination zoom if specified.
		if let DestinationFit::Xyz { zoom: Some(z), .. } = dest.fit
			&& z.is_finite()
			&& z > 0.0
		{
			self.set_zoom(ui, PdfZoom::Percent((z * 100.0).clamp(MIN_ZOOM_PCT, MAX_ZOOM_PCT)));
		} else if matches!(dest.fit, DestinationFit::Fit | DestinationFit::FitB) {
			// Keep user's current zoom rather than jarring them unless they are at
			// default.
		}

		let (target_x, target_y) = {
			let scene = self.scene.borrow();
			let slot = &scene.pages[page_idx];
			let vp = slot.viewport(self.scale, self.rotation);
			let sx = ui.node(self.scroll).scroll.x;
			match dest.fit {
				DestinationFit::Xyz { left, top, .. } => {
					let px = left.unwrap_or(slot.view_box.x);
					let py = top.unwrap_or_else(|| slot.view_box.bottom());
					let pt = vp.convert_to_viewport_point(px, py);
					(if left.is_some() { pt[0].max(0.0) } else { sx }, pt[1].max(0.0))
				},
				DestinationFit::FitH { top: Some(top) } | DestinationFit::FitBH { top: Some(top) } => {
					let pt = vp.convert_to_viewport_point(slot.view_box.x, top);
					(sx, pt[1].max(0.0))
				},
				DestinationFit::FitR(rect) => {
					let r = vp.convert_to_viewport_rect(rect);
					(r.x.max(0.0), r.y.max(0.0))
				},
				_ => (sx, (slot.rect.y - STAGE_PAD_Y * 0.5).max(0.0)),
			}
		};
		ui.scroll_to(self.scroll, target_x, target_y, ScrollBehavior::Smooth);
		self.set_current_page(ui, page_idx);
		self.pages_dirty = true;
		self.queue_visible_pages();
	}

	/// Current effective visual scale (live preview scale if mid-gesture, else
	/// committed layout scale).
	fn effective_scale(&self) -> f32 {
		self.live_zoom.map_or(self.scale, |live| live.scale)
	}

	/// Sets the zoom mode and re-lays out the page stack while preserving the
	/// current reading position (anchored around the viewport center).
	pub fn set_zoom(&mut self, ui: &mut Document, zoom: PdfZoom) {
		let zoom = match zoom {
			PdfZoom::Percent(p) => PdfZoom::Percent(p.clamp(MIN_ZOOM_PCT, MAX_ZOOM_PCT)),
			other => other,
		};
		let live = self.live_zoom.take();
		if let Some(timer) = self.live_zoom_timer.take() {
			ui.cancel_timer_for(self.root, timer);
		}
		if live.is_some() {
			self.scene.borrow_mut().live_zoom = None;
		}
		if self.zoom == zoom && live.is_none() {
			return;
		}
		let anchor = match live {
			Some(l) => self.anchor_for_doc_point(l.anchor_doc, l.anchor_view),
			None => self.capture_zoom_anchor(ui, self.viewport_center()),
		};
		self.zoom = zoom;
		self.relayout_pages(ui);
		self.restore_zoom_anchor(ui, anchor);
		self.update_current_page_from_scroll(ui, self.last_scroll.1);
		self.sync_toolbar_readouts(ui);
		self.rebuild_highlights();
		self.pages_dirty = true;
		self.queue_visible_pages();
		ui.mark_paint(self.canvas);
	}

	/// Updates live GPU preview zoom around viewport pointer `(ev_x, ev_y)`
	/// without DOM relayout or retained fragment invalidation, scheduling a
	/// debounced settle commit after [`LIVE_ZOOM_SETTLE_MS`].
	fn zoom_live_at(&mut self, ui: &mut Document, target_scale: f32, ev_x: f32, ev_y: f32) {
		if self.num_pages() == 0 {
			return;
		}
		let target_scale = target_scale.clamp(MIN_ZOOM_PCT / 100.0, MAX_ZOOM_PCT / 100.0);
		let view_pt = self.viewport_point(ui, ev_x, ev_y);
		let scroll = ui.node(self.scroll).scroll;

		let anchor_doc = if let Some(prev) = self.live_zoom {
			let prev_ratio = (prev.scale / self.scale.max(1e-4)).max(1e-4);
			prev.anchor_doc + (view_pt - prev.anchor_view) / prev_ratio
		} else {
			Vec2::new(scroll.x + view_pt.x, scroll.y + view_pt.y)
		};

		let settle_at = ui.now + LIVE_ZOOM_SETTLE_MS;
		let live = LiveZoom { scale: target_scale, anchor_doc, anchor_view: view_pt, settle_at };
		self.live_zoom = Some(live);
		self.zoom = PdfZoom::Percent(target_scale * 100.0);
		self.scene.borrow_mut().live_zoom = Some(live);

		// Only touch the zoom % toolbar label when the integer percentage
		// changed.
		let zoom_text = format!("{}%", (target_scale * 100.0).round() as i32);
		if zoom_text != self.shown_zoom_text {
			ui.set_text(self.zoom_readout, &zoom_text);
			self.shown_zoom_text = zoom_text;
		}

		if let Some(timer) = self.live_zoom_timer.take() {
			ui.cancel_timer_for(self.root, timer);
		}
		let root = self.root;
		self.live_zoom_timer = Some(ui.after_for(root, LIVE_ZOOM_SETTLE_MS, move |ui| {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				view.live_zoom_timer = None;
				view.commit_live_zoom(ui);
			});
		}));

		ui.mark_paint(self.canvas);
	}

	/// Commits an active live GPU preview zoom into DOM layout, crisp vector
	/// fragments, and exact cursor-anchored scroll coordinates.
	fn commit_live_zoom(&mut self, ui: &mut Document) {
		if let Some(timer) = self.live_zoom_timer.take() {
			ui.cancel_timer_for(self.root, timer);
		}
		let Some(live) = self.live_zoom.take() else {
			return;
		};
		self.scene.borrow_mut().live_zoom = None;

		let anchor = self.anchor_for_doc_point(live.anchor_doc, live.anchor_view);
		self.zoom = PdfZoom::Percent((live.scale * 100.0).clamp(MIN_ZOOM_PCT, MAX_ZOOM_PCT));
		self.relayout_pages(ui);
		self.restore_zoom_anchor(ui, anchor);
		self.update_current_page_from_scroll(ui, self.last_scroll.1);
		self.sync_toolbar_readouts(ui);
		self.rebuild_highlights();
		self.pages_dirty = true;
		self.queue_visible_pages();
		ui.mark_paint(self.canvas);
	}

	/// Steps zoom up to the next discrete percentage.
	pub fn zoom_in(&mut self, ui: &mut Document) {
		let cur = self.effective_scale() * 100.0;
		let next = ZOOM_STEPS
			.iter()
			.copied()
			.find(|&step| step > cur + 1.0)
			.unwrap_or(MAX_ZOOM_PCT);
		self.set_zoom(ui, PdfZoom::Percent(next));
	}

	/// Steps zoom down to the previous discrete percentage.
	pub fn zoom_out(&mut self, ui: &mut Document) {
		let cur = self.effective_scale() * 100.0;
		let prev = ZOOM_STEPS
			.iter()
			.rev()
			.copied()
			.find(|&step| step < cur - 1.0)
			.unwrap_or(MIN_ZOOM_PCT);
		self.set_zoom(ui, PdfZoom::Percent(prev));
	}

	/// Cycles zoom readout button: `FitWidth -> FitPage -> 100% -> FitWidth`.
	pub fn cycle_zoom(&mut self, ui: &mut Document) {
		let next = match self.zoom {
			PdfZoom::FitWidth => PdfZoom::FitPage,
			PdfZoom::FitPage => PdfZoom::Percent(100.0),
			PdfZoom::Percent(_) => PdfZoom::FitWidth,
		};
		self.set_zoom(ui, next);
	}

	/// Rotates all pages 90° clockwise.
	pub fn rotate_cw(&mut self, ui: &mut Document) {
		if self.live_zoom.is_some() {
			self.commit_live_zoom(ui);
		}
		let anchor = self.capture_zoom_anchor(ui, self.viewport_center());
		self.rotation = (self.rotation + 90).rem_euclid(360);
		self.relayout_pages(ui);
		self.restore_zoom_anchor(ui, anchor);
		self.rebuild_highlights();
		self.pages_dirty = true;
		self.queue_visible_pages();
		ui.mark_paint(self.canvas);
	}

	/// Toggles the document outline / bookmarks sidebar.
	pub fn toggle_outline(&mut self, ui: &mut Document) {
		if self.outline.is_empty() {
			return;
		}
		self.outline_open = !self.outline_open;
		ui.toggle_class(self.sidebar, "ed-off", !self.outline_open);
		ui.toggle_class(self.outline_btn, "on", self.outline_open);
		ui.set_attr(
			self.outline_btn,
			"aria-pressed",
			if self.outline_open { "true" } else { "false" },
		);
	}

	/// Opens the cross-page find bar (`Cmd/Ctrl+F`).
	pub fn open_find(&mut self, ui: &mut Document) {
		let seed = self
			.copy_selection()
			.filter(|s| !s.is_empty() && !s.contains('\n') && s.len() <= 200);
		self.find.show(ui, FindMode::Find, false, seed.as_deref());
		self.find_changed(ui);
	}

	/// Seeds the find bar from the current text selection and opens it.
	pub fn use_selection_for_find(&mut self, ui: &mut Document) {
		self.open_find(ui);
	}

	/// Opens the go-to-page bar (`Ctrl+G`).
	pub fn open_goto(&mut self, ui: &mut Document) {
		self.find.show(ui, FindMode::Goto, false, None);
		let hint = format!("Go to page (1–{})", self.num_pages().max(1));
		self.find.set_goto_hint(ui, hint);
	}

	/// The find bar's root while it is open ([`FindBar::open_root`]).
	pub fn find_bar(&self) -> Option<NodeId> {
		self.find.open_root()
	}

	/// Closes the find bar and returns focus to the PDF view.
	pub fn close_find(&mut self, ui: &mut Document) {
		self.searching = None;
		self.find.hide(ui);
		self.focus(ui);
		ui.mark_paint(self.canvas);
	}

	/// Whether any non-empty text is currently selected (O(1) without
	/// allocating the selected text).
	pub fn has_selected_text(&self) -> bool {
		let Some((a, b)) = self.selection else {
			return false;
		};
		let (start, end) = if a <= b { (a, b) } else { (b, a) };
		for page_idx in start.page..=end.page {
			let Some(tc) = self.text_cache.get(&page_idx) else {
				continue;
			};
			if tc.items.is_empty() {
				continue;
			}
			let first_item = if page_idx == start.page {
				start.item
			} else {
				0
			};
			let last_item = if page_idx == end.page {
				end.item.min(tc.items.len() - 1)
			} else {
				tc.items.len() - 1
			};
			for item_idx in first_item..=last_item {
				if tc
					.items
					.get(item_idx)
					.is_some_and(|it| !it.chars.is_empty())
				{
					return true;
				}
			}
		}
		false
	}

	/// Extracts the currently selected text across pages, if any.
	pub fn copy_selection(&self) -> Option<String> {
		let (a, b) = self.selection?;
		let (start, end) = if a <= b { (a, b) } else { (b, a) };
		let mut out = String::new();
		for page_idx in start.page..=end.page {
			let Some(tc) = self.text_cache.get(&page_idx) else {
				continue;
			};
			if !out.is_empty() {
				out.push('\n');
			}
			let first_item = if page_idx == start.page {
				start.item
			} else {
				0
			};
			let last_item = if page_idx == end.page {
				end.item.min(tc.items.len().saturating_sub(1))
			} else {
				tc.items.len().saturating_sub(1)
			};
			for item_idx in first_item..=last_item {
				let Some(item) = tc.items.get(item_idx) else {
					continue;
				};
				if item.chars.is_empty() {
					continue;
				}
				let c0 = if page_idx == start.page && item_idx == start.item {
					start.ch.min(item.chars.len().saturating_sub(1))
				} else {
					0
				};
				let c1 = if page_idx == end.page && item_idx == end.item {
					end.ch.min(item.chars.len().saturating_sub(1))
				} else {
					item.chars.len().saturating_sub(1)
				};
				for c in &item.chars[c0..=c1] {
					out.push(c.ch);
				}
				if item.has_eol && item_idx < last_item {
					out.push('\n');
				}
			}
		}
		(!out.is_empty()).then_some(out)
	}

	/// Copies the current text selection to the system clipboard.
	pub fn copy(&self, ui: &mut Document) {
		if let Some(text) = self.copy_selection() {
			ui.copy(text);
		}
	}

	/// Selects all extracted text in the document.
	pub fn select_all(&mut self, ui: &mut Document) {
		let count = self.num_pages();
		if count == 0 {
			return;
		}
		// Ensure text is available for small/medium documents so Select All works
		// immediately.
		if let Some(doc) = &self.doc
			&& count <= 200
		{
			for i in 0..count {
				if !self.text_cache.contains_key(&i)
					&& let Ok(page) = doc.page(i)
					&& let Ok(tc) = page.text_content()
				{
					self.text_cache.insert(i, tc);
				}
			}
		}
		let mut first: Option<TextPos> = None;
		let mut last: Option<TextPos> = None;
		for page_idx in 0..count {
			let Some(tc) = self.text_cache.get(&page_idx) else {
				continue;
			};
			for (item_idx, item) in tc.items.iter().enumerate() {
				if item.chars.is_empty() {
					continue;
				}
				if first.is_none() {
					first = Some(TextPos { page: page_idx, item: item_idx, ch: 0 });
				}
				last = Some(TextPos { page: page_idx, item: item_idx, ch: item.chars.len() - 1 });
			}
		}
		if let (Some(a), Some(b)) = (first, last) {
			self.selection = Some((a, b));
			self.rebuild_selection_rects();
			ui.mark_paint(self.canvas);
		}
	}

	/// Clears the active text selection.
	pub fn clear_selection(&mut self, ui: &mut Document) {
		if self.selection.take().is_some() {
			self.scene.borrow_mut().selection_rects.clear();
			ui.mark_paint(self.canvas);
		}
	}

	/// Restarts the cross-page search from the current query and options.
	fn find_changed(&mut self, ui: &mut Document) {
		if self.find.mode() != FindMode::Find {
			return;
		}
		let query = self.find.query(ui).to_owned();
		self.searching = None;
		self.search_hits.clear();
		self.current_hit = None;
		self.seek_hit = true;
		self.find.hits.starts.clear();
		self.find.hits.visible.clear();
		self.find.hits.current = None;
		self.find.hits.capped = false;
		self.find.hits.done = false;

		if query.is_empty() {
			self.find.hits.done = true;
			self.find.set_count(ui, "");
			self.scene.borrow_mut().match_rects.clear();
			ui.mark_paint(self.canvas);
			return;
		}

		let Some(doc) = self.doc.clone() else {
			self.find.hits.done = true;
			self
				.find
				.set_count(ui, &stencil_i18n::tr!("pdf.no_results"));
			return;
		};

		let task = SearchTask { doc, query, case_sensitive: self.find.opts.case, next_page: 0 };
		self.searching = Some(work::spawn(task, self.waker.clone()));
	}

	/// Advances (`back`: retreats) to the next search hit with wraparound.
	fn find_step(&mut self, ui: &mut Document, back: bool) {
		let total = self.search_hits.len();
		if total == 0 {
			return;
		}
		let next = match self.current_hit {
			Some(i) if back => (i + total - 1) % total,
			Some(i) => (i + 1) % total,
			None if back => total - 1,
			None => 0,
		};
		self.select_search_hit(ui, next);
	}

	/// Syncs `FindBar`'s `Hits` metadata after a search batch lands.
	fn sync_find_hits(&mut self, ui: &mut Document, added: bool) {
		let total = self.search_hits.len();
		self.find.hits.starts = (0..total).collect();
		self.find.hits.done = self.searching.is_none();
		self.find.hits.visible.clear();
		if total > 0 {
			self.find.hits.visible.push(0..1);
		}

		if self.seek_hit && added && total > 0 {
			let pick = self
				.search_hits
				.iter()
				.position(|h| h.page >= self.current_page)
				.unwrap_or(0);
			self.seek_hit = false;
			self.select_search_hit(ui, pick);
			return;
		}
		if self.searching.is_none() && self.seek_hit {
			self.seek_hit = false;
		}
		self.find.hits.current = self.current_hit.map(|i| i..i + 1);
		self.rebuild_match_rects();
		ui.mark_paint(self.canvas);
	}

	/// Makes `hit_index` the active search match and smoothly scrolls to it.
	fn select_search_hit(&mut self, ui: &mut Document, hit_index: usize) {
		if hit_index >= self.search_hits.len() {
			return;
		}
		self.current_hit = Some(hit_index);
		self.find.hits.current = Some(hit_index..hit_index + 1);
		self.rebuild_match_rects();

		let hit = &self.search_hits[hit_index];
		let page_idx = hit.page;
		let scroll_y = {
			let scene = self.scene.borrow();
			scene.pages.get(page_idx).map(|slot| {
				let vp = slot.viewport(self.scale, self.rotation);
				let target = hit
					.rects
					.first()
					.map_or(slot.rect.y, |r| vp.convert_to_viewport_rect(*r).y);
				(target - self.viewport.h * 0.35).max(0.0)
			})
		};
		if let Some(y) = scroll_y {
			let sx = ui.node(self.scroll).scroll.x;
			ui.scroll_to(self.scroll, sx, y, ScrollBehavior::Smooth);
		}
		self.set_current_page(ui, page_idx);
		self.pages_dirty = true;
		self.queue_visible_pages();
		ui.mark_paint(self.canvas);
	}

	/// Computes the current opacity multiplier for find highlights (handles
	/// fade-out).
	fn compute_find_alpha(&self, now: f64) -> f32 {
		if self.find.is_open() {
			return 1.0;
		}
		let end = self.find.fade();
		if end > now {
			((end - now) / stencil_code::find::FADE_MS).clamp(0.0, 1.0) as f32
		} else {
			0.0
		}
	}

	/// Resets state for a new document.
	fn clear(&mut self, ui: &mut Document) {
		if let Some(timer) = self.live_zoom_timer.take() {
			ui.cancel_timer_for(self.root, timer);
		}
		self.live_zoom = None;
		self.canvas_size = Size::ZERO;
		self.pages_dirty = false;
		self.attached_pages.clear();
		self.last_cursor = None;
		self.opening = None;
		self.in_flight.clear();
		self.failed_pages.clear();
		self.searching = None;
		self.search_hits.clear();
		self.find.hits = Hits::default();
		self.current_hit = None;
		self.seek_hit = false;
		self.cache.clear();
		self.text_cache.clear();
		self.annot_cache.clear();
		self.doc = None;
		self.metadata = None;
		self.outline.clear();
		self.page_labels = None;
		self.version.clear();
		self.encrypted = false;
		self.locked = false;
		self.error = None;
		self.selection = None;
		self.drag = None;
		self.clear_region(ui);
		self.current_page = 0;
		self.pw_input = None;
		self.outline_open = false;

		{
			let mut scene = self.scene.borrow_mut();
			scene.live_zoom = None;
			scene.pages.clear();
			scene.selection_rects.clear();
			scene.match_rects.clear();
			scene.mark_rects.clear();
			scene.current_page = 0;
			scene.a11y_gen = scene.a11y_gen.wrapping_add(1);
		}

		clear_outline(ui, self.outline_list);
		clear_overlay(ui, self.overlay);
		ui.add_class(self.overlay, "ed-off");
		ui.add_class(self.sidebar, "ed-off");
		ui.add_class(self.outline_btn, "ed-off");
		ui.add_class(self.outline_sep, "ed-off");
		ui.remove_class(self.outline_btn, "on");
		ui.remove_class(self.root, "loading");
		ui.set_scroll(self.scroll, 0.0, 0.0);
		self.sync_toolbar_readouts(ui);
		ui.mark_paint(self.canvas);
	}

	/// Spawns an [`OpenTask`] for `self.bytes` with an optional password.
	fn spawn_open(&mut self, password: Option<String>) {
		let Some(bytes) = self.bytes.clone() else {
			return;
		};
		self.opening =
			Some(work::spawn(OpenTask { bytes, password, done: false }, self.waker.clone()));
	}

	/// Installs a successfully opened document, builds its page stack and
	/// outline sidebar, and queues the initial visible pages.
	fn finish_open(&mut self, ui: &mut Document, opened: OpenedDoc) {
		ui.remove_class(self.root, "loading");
		clear_overlay(ui, self.overlay);
		ui.add_class(self.overlay, "ed-off");
		self.pw_input = None;
		self.locked = false;
		self.error = None;

		self.doc = Some(opened.doc);
		self.stamp = opened.stamp;
		self.metadata = Some(opened.metadata);
		self.outline = opened.outline;
		self.page_labels = opened.page_labels;
		self.version = opened.version;
		self.encrypted = opened.is_encrypted;
		let mut anchor = self.reload_anchor.take();
		if let Some(anchor) = &mut anchor {
			anchor.page_idx = anchor.page_idx.min(opened.pages.len().saturating_sub(1));
		}
		self.current_page = anchor.map_or(0, |a| a.page_idx);

		{
			let mut scene = self.scene.borrow_mut();
			scene.doc_id = self.doc_id;
			scene.current_page = self.current_page;
			scene.rotation = self.rotation;
			scene.pages = opened
				.pages
				.into_iter()
				.map(|pm| PageSlot {
					rect:             Rect::ZERO,
					view_box:         pm.view_box,
					intrinsic_rotate: pm.rotate,
					base_size:        pm.size,
					drawing:          None,
					drawing_gen:      0,
					text:             None,
				})
				.collect();
			scene.a11y_gen = scene.a11y_gen.wrapping_add(1);
		}

		// Populate outline tree if the PDF has bookmarks.
		let has_outline = !self.outline.is_empty();
		ui.toggle_class(self.outline_btn, "ed-off", !has_outline);
		ui.toggle_class(self.outline_sep, "ed-off", !has_outline);
		if has_outline {
			self.populate_outline(ui);
		}

		// Measure viewport & lay out pages immediately.
		self.viewport = self.read_viewport_size(ui);
		self.relayout_pages(ui);
		self.restore_zoom_anchor(ui, anchor);
		self.rebuild_highlights();
		if self.find.is_open() {
			// Refresh matches without scrolling away from the restored position.
			self.find_changed(ui);
			self.seek_hit = false;
		}
		self.sync_toolbar_readouts(ui);
		self.pages_dirty = true;
		self.queue_visible_pages();
		ui.mark_paint(self.canvas);
	}

	/// Renders the outline items into `.ed-pdf-outline-list`.
	fn populate_outline(&self, ui: &mut Document) {
		let mut flat = Vec::new();
		flatten_outline(&self.outline, 0, &mut flat);
		let list = self.outline_list;
		let root = self.root;
		let doc_id = self.doc_id;
		ui.reconcile_children(
			list,
			flat
				.into_iter()
				.enumerate()
				.map(|(i, (item, depth))| (list, (doc_id, i), (item, depth))),
			|ui, parent, _key, (item, depth)| {
				let title = item.title.clone();
				let dest = item.dest.clone();
				let url = item.url.clone();
				let btn = ui.create(Tag::Button);
				ui.append(parent, btn);
				ui!(patch ui, btn =>
					<button class="ed-pdf-ol-item" role="treeitem" title={title.clone()}
						on:click={move |ui, ev| {
							if let Some(dest) = &dest {
								PdfHandle::from_root(root).with(ui, |ui, view| {
									view.go_to_destination(ui, dest);
								});
							} else if let Some(url) = &url {
								ui.emit(
									root,
									EditorAction::Open {
										target: OpenTarget::Url(url.clone()),
										mods:   ev.mods,
									},
								);
							}
						}}>
						<span class="ed-pdf-ol-t">{title}</span>
					</button>
				);
				if item.bold {
					ui.add_class(btn, "bold");
				}
				if item.italic {
					ui.add_class(btn, "italic");
				}
				let indent = (10 + (*depth).min(8) * 14) as f32;
				ui.style(btn).set(P::PaddingLeft, Length::Px(indent));
				btn
			},
			|_, _, _, _| {},
		);
	}

	/// Shows an inline password unlock form inside `.ed-pdf-overlay`.
	fn show_password_prompt(&mut self, ui: &mut Document, invalid: bool) {
		ui.remove_class(self.root, "loading");
		self.locked = true;
		self.error = None;
		ui.remove_class(self.overlay, "ed-off");

		self.overlay_gen = self.overlay_gen.wrapping_add(1);
		let key = self.overlay_gen;
		let overlay = self.overlay;
		let root = self.root;
		let mut pw_node = None;
		let mut err_node = None;
		ui.reconcile_children(
			overlay,
			std::iter::once((overlay, key, invalid)),
			|ui, parent, _, _| {
				let (mut pw, mut err) = (NodeId::default(), NodeId::default());
				let lock = ui.create(Tag::Div);
				ui.append(parent, lock);
				ui!(patch ui, lock =>
					<div class="ed-pdf-lock" role="dialog" aria-label={stencil_i18n::tr!("pdf.unlock_encrypted")}>
						<span class="ed-pdf-lock-ic"><i:lock/></span>
						<div class="ed-pdf-lock-t">{stencil_i18n::tr!("pdf.password_protected")}</div>
						<div class="ed-pdf-lock-s">{stencil_i18n::tr!("pdf.password_instruction")}</div>
						<div class="ed-pdf-lock-row">
							<input ref={&mut pw} class="ed-pdf-pw" type="password" placeholder={stencil_i18n::tr!("pdf.password_placeholder")} autocomplete="off"
								aria-label={stencil_i18n::tr!("pdf.password_label")}
								on:keydown={move |ui, ev| {
									if ev.key == Some(Key::Enter) {
										ev.prevent();
										ev.stop();
										submit_password(ui, root);
									}
								}}/>
							<button class="btn sm" on:click={move |ui, _| submit_password(ui, root)}>{stencil_i18n::tr!("pdf.unlock")}</button>
						</div>
						<div ref={&mut err} class="ed-pdf-lock-err" role="alert"/>
					</div>
				);
				pw_node = Some(pw);
				err_node = Some(err);
				lock
			},
			|_, _, _, _| {},
		);
		if invalid && let Some(err) = err_node {
			ui.set_text(err, &stencil_i18n::tr!("pdf.incorrect_password"));
		}
		self.pw_input = pw_node;
		if let Some(pw) = pw_node {
			ui.focus(pw);
		}
	}

	/// Shows an error card inside `.ed-pdf-overlay`.
	fn show_error(&mut self, ui: &mut Document, message: &str) {
		tracing::warn!(error = message, "failed to open PDF");
		ui.remove_class(self.root, "loading");
		self.locked = false;
		self.error = Some(message.to_owned());
		self.pw_input = None;
		ui.remove_class(self.overlay, "ed-off");
		self.overlay_gen = self.overlay_gen.wrapping_add(1);
		let key = self.overlay_gen;
		let overlay = self.overlay;
		ui.reconcile_children(
			overlay,
			std::iter::once((overlay, key, message.to_owned())),
			|ui, parent, _, msg| {
				let err = ui.create(Tag::Div);
				ui.append(parent, err);
				ui!(patch ui, err =>
					<div class="ed-err" role="alert">
						<span class="ed-err-ic"><i:file-pdf/></span>
						<div class="ed-err-t">{stencil_i18n::tr!("pdf.unable_to_open")}</div>
						<div class="ed-err-s">{msg.clone()}</div>
					</div>
				);
				err
			},
			|_, _, _, _| {},
		);
	}

	/// Reads the CSS px viewport size of `.ed-pdf-scroll`.
	fn read_viewport_size(&self, ui: &Document) -> Size {
		let z = ui.node(self.scroll).style().computed.zoom().max(0.01);
		let raw = ui.box_size(self.scroll);
		Size::new(raw.w / z, raw.h / z)
	}

	/// Computes the effective scale factor and positions every page in the
	/// continuous vertical stack, updating `.ed-pdf-canvas`'s CSS size.
	fn relayout_pages(&mut self, ui: &mut Document) {
		let mut scene = self.scene.borrow_mut();
		if scene.pages.is_empty() {
			return;
		}
		let vp_w = if self.viewport.w > 1.0 {
			self.viewport.w
		} else {
			800.0
		};
		let vp_h = if self.viewport.h > 1.0 {
			self.viewport.h
		} else {
			600.0
		};
		let swap_axes = self.rotation.rem_euclid(180) == 90;

		let eff_size = |base: Size| -> Size {
			if swap_axes {
				Size::new(base.h, base.w)
			} else {
				base
			}
		};

		let max_pt_w = scene
			.pages
			.iter()
			.map(|p| eff_size(p.base_size).w)
			.fold(1.0f32, f32::max);

		let scale = match self.zoom {
			PdfZoom::FitWidth => {
				let avail_w = (vp_w - STAGE_PAD_X * 2.0).max(64.0);
				(avail_w / max_pt_w).clamp(MIN_ZOOM_PCT / 100.0, MAX_ZOOM_PCT / 100.0)
			},
			PdfZoom::FitPage => {
				let cur = scene
					.pages
					.get(self.current_page)
					.unwrap_or(&scene.pages[0]);
				let sz = eff_size(cur.base_size);
				let avail_w = (vp_w - STAGE_PAD_X * 2.0).max(64.0);
				let avail_h = (vp_h - STAGE_PAD_Y * 2.0).max(64.0);
				(avail_w / sz.w.max(1.0))
					.min(avail_h / sz.h.max(1.0))
					.clamp(MIN_ZOOM_PCT / 100.0, MAX_ZOOM_PCT / 100.0)
			},
			PdfZoom::Percent(pct) => (pct / 100.0).clamp(MIN_ZOOM_PCT / 100.0, MAX_ZOOM_PCT / 100.0),
		};

		self.scale = scale;
		scene.scale = scale;
		scene.rotation = self.rotation;

		let content_w = max_pt_w * scale + STAGE_PAD_X * 2.0;
		let canvas_w = if content_w <= vp_w + 0.5 {
			vp_w
		} else {
			content_w.ceil()
		};
		let mut y = STAGE_PAD_Y;
		for page in &mut scene.pages {
			let sz = eff_size(page.base_size);
			let w = (sz.w * scale).max(1.0).round();
			let h = (sz.h * scale).max(1.0).round();
			let x = ((canvas_w - w) * 0.5).max(STAGE_PAD_X).round();
			page.rect = Rect::new(x, y, w, h);
			y += h + PAGE_GAP;
		}
		let content_h = y - PAGE_GAP + STAGE_PAD_Y;
		let canvas_h = if content_h <= vp_h + 0.5 {
			vp_h
		} else {
			content_h.ceil()
		};
		drop(scene);

		self.canvas_size = Size::new(canvas_w, canvas_h);
		ui.style(self.canvas)
			.set(P::Width, Length::Px(canvas_w))
			.set(P::Height, Length::Px(canvas_h));
		self.scrollbar.sync_flash(ui);
	}

	/// Checks for viewport resize or scroll movement, updates `current_page`,
	/// and queues visible + lookahead pages when dirty (zero work when idle).
	fn sync_viewport_and_pages(&mut self, ui: &mut Document) {
		let vp = self.read_viewport_size(ui);
		let resized = (vp.w - self.viewport.w).abs() > 0.5 || (vp.h - self.viewport.h).abs() > 0.5;
		if resized && vp.w > 1.0 && vp.h > 1.0 {
			if self.live_zoom.is_some() {
				self.commit_live_zoom(ui);
			}
			let prev_scale = self.scale;
			let anchor = self.capture_zoom_anchor(ui, self.viewport_center());
			self.viewport = vp;
			self.relayout_pages(ui);
			if matches!(self.zoom, PdfZoom::FitWidth | PdfZoom::FitPage) {
				self.restore_zoom_anchor(ui, anchor);
				self.rebuild_highlights();
			}
			if (self.scale - prev_scale).abs() > 1e-4 {
				self.sync_toolbar_readouts(ui);
			}
			self.pages_dirty = true;
			ui.mark_paint(self.canvas);
		}

		let scroll = ui.node(self.scroll).scroll;
		let scrolled =
			(scroll.x - self.last_scroll.0).abs() > 0.5 || (scroll.y - self.last_scroll.1).abs() > 0.5;
		if scrolled {
			self.last_scroll = (scroll.x, scroll.y);
			self.update_current_page_from_scroll(ui, scroll.y);
			self.pages_dirty = true;
		}

		if self.pages_dirty {
			self.queue_visible_pages();
		}
	}

	/// Updates `current_page` to the page intersecting the vertical midpoint of
	/// the scroll viewport.
	fn update_current_page_from_scroll(&mut self, ui: &mut Document, scroll_y: f32) {
		let mid_y = scroll_y + self.viewport.h * 0.4;
		let idx = {
			let scene = self.scene.borrow();
			if scene.pages.is_empty() {
				return;
			}
			// Binary search for the first page whose bottom is below `mid_y`.
			let pos = scene
				.pages
				.partition_point(|p| p.rect.bottom() + PAGE_GAP * 0.5 < mid_y);
			pos.min(scene.pages.len() - 1)
		};
		self.set_current_page(ui, idx);
	}

	/// Updates `current_page` and synchronizes toolbar readouts & accessibility
	/// only when the page actually changed.
	fn set_current_page(&mut self, ui: &mut Document, idx: usize) {
		if idx != self.current_page {
			self.current_page = idx;
			{
				let mut scene = self.scene.borrow_mut();
				scene.current_page = idx;
				scene.a11y_gen = scene.a11y_gen.wrapping_add(1);
			}
			self.sync_toolbar_readouts(ui);
		}
	}

	/// Computes the inclusive `[first, last]` 0-based page range intersecting
	/// the scroll viewport.
	fn visible_page_range_in(&self, scene: &PdfScene) -> (usize, usize) {
		let n = scene.pages.len();
		if n == 0 {
			return (0, 0);
		}
		let top = self.last_scroll.1;
		let bottom = top
			+ if self.viewport.h > 1.0 {
				self.viewport.h
			} else {
				800.0
			};
		let first = scene
			.pages
			.partition_point(|p| p.rect.bottom() < top)
			.min(n - 1);
		let mut last = first;
		while last + 1 < n && scene.pages[last + 1].rect.y <= bottom {
			last += 1;
		}
		(first, last)
	}

	/// Populates visible pages from [`PageCache`], evicts far-away page
	/// drawings in O(attached), cancels stale off-screen workers, and spawns
	/// background render workers for missing visible + 1-page lookahead pages.
	fn queue_visible_pages(&mut self) {
		if !self.pages_dirty {
			return;
		}
		self.pages_dirty = false;
		let Some(doc) = self.doc.clone() else {
			return;
		};
		let mut missing = Vec::new();
		{
			let mut scene = self.scene.borrow_mut();
			let n = scene.pages.len();
			if n == 0 {
				return;
			}
			let (first, last) = self.visible_page_range_in(&scene);
			let lo = first.saturating_sub(1);
			let hi = (last + 1).min(n - 1);

			// Cancel stale off-screen worker handles (> 3 pages from visible
			// window) so fast scrubbing never stalls behind off-screen renders.
			self
				.in_flight
				.retain(|&idx, _| idx + 3 >= first && idx <= last + 3);

			// Prioritize visible pages first, then 1-page lookahead before/after.
			for idx in (first..=last).chain(lo..first).chain((last + 1)..=hi) {
				let slot = &mut scene.pages[idx];
				if slot.drawing.is_some() {
					continue;
				}
				if let Some(cached) = self.cache.get(self.doc_id, idx) {
					slot.drawing = Some(cached);
					slot.drawing_gen = slot.drawing_gen.wrapping_add(1);
					self.attached_pages.push(idx);
					continue;
				}
				if !self.in_flight.contains_key(&idx) && !self.failed_pages.contains(&idx) {
					missing.push(idx);
				}
			}

			// Drop drawings from far-away attached pages only (O(attached)
			// instead of scanning all N pages); they remain in `PageCache`.
			self.attached_pages.retain(|&idx| {
				if idx + 3 < lo || idx > hi + 3 {
					if let Some(slot) = scene.pages.get_mut(idx) {
						slot.drawing = None;
					}
					false
				} else {
					true
				}
			});
		}

		for idx in missing {
			if self.in_flight.len() >= MAX_IN_FLIGHT_PAGES {
				break;
			}
			let task = RenderPageTask {
				doc:        doc.clone(),
				page_index: idx,
				fonts:      self.fonts.clone(),
				done:       false,
			};
			let handle = work::spawn(task, self.waker.clone());
			self.in_flight.insert(idx, handle);
		}
	}

	/// Center point of `.ed-pdf-scroll` in viewport local CSS px.
	fn viewport_center(&self) -> Vec2 {
		let w = if self.viewport.w > 1.0 {
			self.viewport.w
		} else {
			800.0
		};
		let h = if self.viewport.h > 1.0 {
			self.viewport.h
		} else {
			600.0
		};
		Vec2::new(w * 0.5, h * 0.5)
	}

	/// Converts window pointer coordinates `(x, y)` into `.ed-pdf-scroll`
	/// viewport local CSS px.
	fn viewport_point(&self, ui: &Document, x: f32, y: f32) -> Vec2 {
		let z = ui.node(self.scroll).style().computed.zoom().max(0.01);
		let rect = ui.rect_now(self.scroll).raw();
		Vec2::new((x - rect.x) / z, (y - rect.y) / z)
	}

	/// Captures the page-relative anchor under scroll-viewport point `view_pt`.
	fn capture_zoom_anchor(&self, ui: &Document, view_pt: Vec2) -> Option<ZoomAnchor> {
		let scroll = ui.node(self.scroll).scroll;
		let doc_pt = Vec2::new(scroll.x + view_pt.x, scroll.y + view_pt.y);
		self.anchor_for_doc_point(doc_pt, view_pt)
	}

	/// Builds a [`ZoomAnchor`] for committed-canvas point `doc_pt` anchored at
	/// scroll-viewport point `view_pt`.
	fn anchor_for_doc_point(&self, doc_pt: Vec2, view_pt: Vec2) -> Option<ZoomAnchor> {
		let scene = self.scene.borrow();
		if scene.pages.is_empty() {
			return None;
		}
		let pos = scene
			.pages
			.partition_point(|p| p.rect.bottom() + PAGE_GAP * 0.5 < doc_pt.y);
		let page_idx = pos.min(scene.pages.len() - 1);
		let rect = scene.pages[page_idx].rect;
		let norm_x = if rect.w > 1.0 {
			(doc_pt.x - rect.x) / rect.w
		} else {
			0.5
		};
		let norm_y = if rect.h > 1.0 {
			(doc_pt.y - rect.y) / rect.h
		} else {
			0.0
		};
		Some(ZoomAnchor { page_idx, norm_x, norm_y, view: view_pt })
	}

	/// Restores both X and Y scroll coordinates so `anchor`'s document point
	/// lands back at `anchor.view` in the scroll viewport.
	fn restore_zoom_anchor(&mut self, ui: &mut Document, anchor: Option<ZoomAnchor>) {
		let Some(anchor) = anchor else {
			return;
		};
		let target_doc = {
			let scene = self.scene.borrow();
			scene.pages.get(anchor.page_idx).map(|p| {
				Vec2::new(p.rect.x + anchor.norm_x * p.rect.w, p.rect.y + anchor.norm_y * p.rect.h)
			})
		};
		let Some(doc_pt) = target_doc else {
			return;
		};
		let vp_w = if self.viewport.w > 1.0 {
			self.viewport.w
		} else {
			800.0
		};
		let vp_h = if self.viewport.h > 1.0 {
			self.viewport.h
		} else {
			600.0
		};
		let max_sx = (self.canvas_size.w - vp_w).max(0.0);
		let max_sy = (self.canvas_size.h - vp_h).max(0.0);
		let new_sx = (doc_pt.x - anchor.view.x).clamp(0.0, max_sx);
		let new_sy = (doc_pt.y - anchor.view.y).clamp(0.0, max_sy);
		ui.set_scroll(self.scroll, new_sx, new_sy);
		self.last_scroll = (new_sx, new_sy);
	}

	/// Updates the toolbar page readout, cached prev/next disabled flags, and
	/// zoom label.
	fn sync_toolbar_readouts(&mut self, ui: &mut Document) {
		let count = self.num_pages();
		let page_text = if count == 0 {
			String::from("—")
		} else {
			let num = self.current_page + 1;
			match self
				.page_labels
				.as_ref()
				.and_then(|labels| labels.get(self.current_page))
				.filter(|lbl| !lbl.is_empty() && lbl.as_str() != num.to_string())
			{
				Some(label) => format!("{label} ({num} / {count})"),
				None => format!("{num} / {count}"),
			}
		};
		if page_text != self.shown_page_text {
			ui.set_text(self.page_readout, &page_text);
			self.shown_page_text = page_text;
		}
		let prev_disabled = count == 0 || self.current_page == 0;
		if prev_disabled != self.prev_disabled {
			ui.set_attr(self.prev_btn, "disabled", prev_disabled);
			self.prev_disabled = prev_disabled;
		}
		let next_disabled = count == 0 || self.current_page + 1 >= count;
		if next_disabled != self.next_disabled {
			ui.set_attr(self.next_btn, "disabled", next_disabled);
			self.next_disabled = next_disabled;
		}

		let zoom_text = match self.zoom {
			PdfZoom::FitWidth => stencil_i18n::tr!("media_image.fit").into_owned(),
			PdfZoom::FitPage => stencil_i18n::tr!("pdf.page").into_owned(),
			PdfZoom::Percent(_) => format!("{}%", (self.effective_scale() * 100.0).round() as i32),
		};
		if zoom_text != self.shown_zoom_text {
			ui.set_text(self.zoom_readout, &zoom_text);
			self.shown_zoom_text = zoom_text;
		}
	}

	/// Updates the cursor on `.ed-pdf-canvas` only when it actually changes.
	fn set_canvas_cursor(&mut self, ui: &mut Document, cursor: Option<Cursor>) {
		if cursor != self.last_cursor {
			self.last_cursor = cursor;
			ui.set_cursor(self.canvas, cursor);
		}
	}

	/// Converts viewport pointer coordinates `(vx, vy)` to `.ed-pdf-canvas`
	/// local CSS px.
	fn canvas_point(&self, ui: &Document, vx: f32, vy: f32) -> (f32, f32) {
		let z = ui.node(self.canvas).style().computed.zoom().max(0.01);
		let rect = ui.rect_now(self.canvas).raw();
		((vx - rect.x) / z, (vy - rect.y) / z)
	}

	/// Finds the page and PDF-space point under canvas coordinates `(cx, cy)`
	/// in O(log N) using binary search.
	fn hit_page(&self, cx: f32, cy: f32) -> Option<(usize, [f32; 2])> {
		let scene = self.scene.borrow();
		let idx = scene.pages.partition_point(|p| p.rect.bottom() < cy);
		let slot = scene.pages.get(idx)?;
		if slot.rect.contains(Vec2::new(cx, cy)) {
			let vp = slot.viewport(self.scale, self.rotation);
			Some((idx, vp.convert_to_pdf_point(cx, cy)))
		} else {
			None
		}
	}

	/// Finds a non-hidden link annotation under canvas coordinates `(cx, cy)`.
	fn hit_link(&self, cx: f32, cy: f32) -> Option<AnnotationAction> {
		let (page_idx, [px, py]) = self.hit_page(cx, cy)?;
		let annots = self.annot_cache.get(&page_idx)?;
		let pt = stencil_math::Vec2::new(px, py);
		annots.iter().find_map(|a| {
			if !a.hidden && a.subtype == AnnotationType::Link && a.rect.contains(pt) {
				a.action.clone()
			} else {
				None
			}
		})
	}

	/// Hit-tests the closest [`TextPos`] under canvas coordinates `(cx, cy)`.
	fn hit_text(&self, cx: f32, cy: f32, strict: bool) -> Option<TextPos> {
		let (page_idx, [px, py]) = self.hit_page(cx, cy)?;
		let tc = self.text_cache.get(&page_idx)?;
		let pt = stencil_math::Vec2::new(px, py);

		let mut best: Option<(f32, TextPos)> = None;
		for (item_idx, item) in tc.items.iter().enumerate() {
			// Fast bbox rejection for strict hit tests.
			if strict {
				let pad = (item.height * 0.35).max(3.0);
				let expanded = Rect::new(
					item.bbox.x - pad,
					item.bbox.y - pad,
					item.bbox.w + pad * 2.0,
					item.bbox.h + pad * 2.0,
				);
				if !expanded.contains(pt) {
					continue;
				}
			}
			for (ch_idx, tc_ch) in item.chars.iter().enumerate() {
				if tc_ch.rect.contains(pt) {
					return Some(TextPos { page: page_idx, item: item_idx, ch: ch_idx });
				}
				let dx = if pt.x < tc_ch.rect.x {
					tc_ch.rect.x - pt.x
				} else if pt.x > tc_ch.rect.right() {
					pt.x - tc_ch.rect.right()
				} else {
					0.0
				};
				let dy = if pt.y < tc_ch.rect.y {
					tc_ch.rect.y - pt.y
				} else if pt.y > tc_ch.rect.bottom() {
					pt.y - tc_ch.rect.bottom()
				} else {
					0.0
				};
				// Weight vertical distance heavier so dragging snaps cleanly to the
				// line.
				let dist = dx + dy * 4.0;
				if strict && dist > item.height.max(12.0) {
					continue;
				}
				if best.is_none_or(|(d, _)| dist < d) {
					best = Some((dist, TextPos { page: page_idx, item: item_idx, ch: ch_idx }));
				}
			}
		}
		best.map(|(_, pos)| pos)
	}

	/// Expands a [`TextPos`] to the enclosing word boundaries (for
	/// double-click).
	fn expand_word(&self, pos: TextPos) -> (TextPos, TextPos) {
		let Some(tc) = self.text_cache.get(&pos.page) else {
			return (pos, pos);
		};
		let Some(item) = tc.items.get(pos.item) else {
			return (pos, pos);
		};
		let is_word = |c: char| c.is_alphanumeric() || c == '_';
		let target_word = item.chars.get(pos.ch).is_some_and(|c| is_word(c.ch));
		let mut start = pos.ch;
		while start > 0 && is_word(item.chars[start - 1].ch) == target_word {
			start -= 1;
		}
		let mut end = pos.ch;
		while end + 1 < item.chars.len() && is_word(item.chars[end + 1].ch) == target_word {
			end += 1;
		}
		(TextPos { ch: start, ..pos }, TextPos { ch: end, ..pos })
	}

	/// Expands a [`TextPos`] to the enclosing visual line (for triple-click).
	fn expand_line(&self, pos: TextPos) -> (TextPos, TextPos) {
		let Some(tc) = self.text_cache.get(&pos.page) else {
			return (pos, pos);
		};
		if pos.item >= tc.items.len() {
			return (pos, pos);
		}
		let mut first = pos.item;
		while first > 0 && !tc.items[first - 1].has_eol {
			first -= 1;
		}
		let mut last = pos.item;
		while last + 1 < tc.items.len() && !tc.items[last].has_eol {
			last += 1;
		}
		let last_ch = tc.items[last].chars.len().saturating_sub(1);
		(TextPos { page: pos.page, item: first, ch: 0 }, TextPos {
			page: pos.page,
			item: last,
			ch:   last_ch,
		})
	}

	/// Recomputes canvas-space search highlight rectangles from
	/// `self.search_hits`.
	fn rebuild_match_rects(&self) {
		let mut scene = self.scene.borrow_mut();
		scene.match_rects.clear();
		for (hit_idx, hit) in self.search_hits.iter().enumerate() {
			let Some(slot) = scene.pages.get(hit.page) else {
				continue;
			};
			let vp = slot.viewport(self.scale, self.rotation);
			let current = self.current_hit == Some(hit_idx);
			for pdf_rect in &hit.rects {
				let rect = vp.convert_to_viewport_rect(*pdf_rect);
				if rect.w > 0.0 && rect.h > 0.0 {
					scene
						.match_rects
						.push(PageHighlight { page: hit.page, rect, current });
				}
			}
		}
	}
}

/// Unmounts all outline rows in `.ed-pdf-outline-list`.
fn clear_outline(ui: &mut Document, outline_list: NodeId) {
	ui.reconcile_children(
		outline_list,
		std::iter::empty::<(NodeId, (u64, usize), (OutlineItem, usize))>(),
		|_, _, _, _| unreachable!(),
		|_, _, _, _| {},
	);
}

/// Unmounts the current overlay card in `.ed-pdf-overlay`.
fn clear_overlay(ui: &mut Document, overlay: NodeId) {
	ui.reconcile_children(
		overlay,
		std::iter::empty::<(NodeId, u64, String)>(),
		|_, _, _, _| unreachable!(),
		|_, _, _, _| {},
	);
}

/// Flattens nested outline items with their indentation depth.
fn flatten_outline(items: &[OutlineItem], depth: usize, out: &mut Vec<(OutlineItem, usize)>) {
	for item in items {
		out.push((item.clone(), depth));
		if !item.items.is_empty() {
			flatten_outline(&item.items, depth + 1, out);
		}
	}
}

/// Submits the password typed in the inline unlock prompt.
fn submit_password(ui: &mut Document, root: NodeId) {
	PdfHandle::from_root(root).with(ui, |ui, view| {
		let Some(pw_node) = view.pw_input else {
			return;
		};
		let pw = ui.input_value(pw_node).to_owned();
		ui.add_class(view.root, "loading");
		view.spawn_open(Some(pw));
	});
}

/// Prefer an in-range physical number. Otherwise a decimal PDF label
/// can name a different page; clamp the number only when no label matches.
fn goto_index(query: &str, pages: usize, labels: Option<&[String]>) -> Option<usize> {
	let number = query.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
	number
		.filter(|&i| i < pages)
		.or_else(|| labels?.iter().position(|s| s.eq_ignore_ascii_case(query)))
		.or(number)
}

/// Handles [`FindAction`] emitted by the PDF viewer's [`FindBar`].
fn on_find_action(ui: &mut Document, root: NodeId, action: &FindAction) -> bool {
	PdfHandle::from_root(root)
		.with(ui, |ui, view| match *action {
			FindAction::Changed => {
				view.find_changed(ui);
				true
			},
			FindAction::Toggle(option) => {
				view.find.flip(ui, option);
				view.find_changed(ui);
				true
			},
			FindAction::Step(direction) => {
				view.find_step(ui, direction == FindDirection::Previous);
				true
			},
			FindAction::Close => {
				view.close_find(ui);
				true
			},
			FindAction::SubmitGoto => {
				if let Some(idx) =
					goto_index(view.find.query(ui).trim(), view.num_pages(), view.page_labels.as_deref())
				{
					view.close_find(ui);
					view.go_to_page(ui, idx);
				}
				true
			},
			FindAction::Replace(_) | FindAction::OpenReplace | FindAction::ToggleReplace => false,
		})
		.unwrap_or(false)
}

/// Handles read-only edit commands (`Copy`, `SelectAll`, `Cancel`).
fn before_input(ui: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(input) = ev.before_input.clone() else {
		return;
	};
	if ui.closest(ev.target, "input,textarea").is_some() {
		return;
	}
	ev.prevent();
	if let BeforeInput::Command(cmd) = input {
		PdfHandle::from_root(root).with(ui, |ui, view| match cmd {
			EditCommand::Copy | EditCommand::Cut => view.copy(ui),
			EditCommand::SelectAll => view.select_all(ui),
			EditCommand::Cancel => {
				if view.find.is_open() {
					view.close_find(ui);
				} else if !view.clear_region(ui) {
					view.clear_selection(ui);
				}
			},
			_ => {},
		});
	}
}

/// Handles keyboard shortcuts for navigation, zoom, find, and copy.
fn keydown(ui: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(press) = ev.key_press() else {
		return;
	};
	let policy = ui.context::<CodePolicy>(root);
	if policy
		.as_ref()
		.and_then(|p| p.keeps.as_ref())
		.is_some_and(|f| f(ui, root, &press))
		|| ui.closest(ev.target, "input,textarea").is_some()
	{
		return;
	}
	let chord = policy
		.as_ref()
		.map_or_else(|| stencil_code::keys::chord(&press), |p| (p.chord)(ui, root, &press));
	let (key, mods) = (press.latin_key(), press.mods);
	let cmd = mods.primary || mods.secondary;
	let plain = !mods.primary && !mods.secondary && !mods.alt;

	let handled = PdfHandle::from_root(root)
		.with(ui, |ui, view| {
			match chord {
				Some(Chord::Find(_)) => {
					view.open_find(ui);
					return true;
				},
				Some(Chord::Goto) => {
					view.open_goto(ui);
					return true;
				},
				Some(Chord::FindStep(back)) => {
					view.find_step(ui, back);
					return true;
				},
				Some(Chord::Escape) => {
					if view.find.is_open() {
						view.close_find(ui);
						return true;
					}
					if view.clear_region(ui) {
						return true;
					}
					if view.selection.is_some() {
						view.clear_selection(ui);
						return true;
					}
				},
				_ => {},
			}

			match key {
				Key::Char('=' | '+') if cmd || plain => {
					view.zoom_in(ui);
					true
				},
				Key::Char('-') if cmd || plain => {
					view.zoom_out(ui);
					true
				},
				Key::Char('0') if cmd || plain => {
					view.set_zoom(ui, PdfZoom::FitWidth);
					true
				},
				Key::PageDown if plain => {
					if view.zoom == PdfZoom::FitPage {
						let target = view.current_page.saturating_add(1);
						view.go_to_page(ui, target);
					} else {
						let s = ui.node(view.scroll).scroll;
						let step = (view.viewport.h * 0.9).max(100.0);
						ui.scroll_to(view.scroll, s.x, s.y + step, ScrollBehavior::Smooth);
					}
					true
				},
				Key::PageUp if plain => {
					if view.zoom == PdfZoom::FitPage {
						let target = view.current_page.saturating_sub(1);
						view.go_to_page(ui, target);
					} else {
						let s = ui.node(view.scroll).scroll;
						let step = (view.viewport.h * 0.9).max(100.0);
						ui.scroll_to(view.scroll, s.x, (s.y - step).max(0.0), ScrollBehavior::Smooth);
					}
					true
				},
				Key::Home if plain => {
					view.go_to_page(ui, 0);
					true
				},
				Key::End if plain => {
					let last = view.num_pages().saturating_sub(1);
					view.go_to_page(ui, last);
					true
				},
				Key::Down if plain => {
					let s = ui.node(view.scroll).scroll;
					ui.set_scroll(view.scroll, s.x, s.y + ARROW_SCROLL_PX);
					true
				},
				Key::Up if plain => {
					let s = ui.node(view.scroll).scroll;
					ui.set_scroll(view.scroll, s.x, (s.y - ARROW_SCROLL_PX).max(0.0));
					true
				},
				Key::Right if plain => {
					let s = ui.node(view.scroll).scroll;
					let max_x = (ui.scroll_size(view.scroll).w - view.viewport.w).max(0.0);
					if max_x > 2.0 && s.x < max_x - 1.0 {
						ui.set_scroll(view.scroll, (s.x + ARROW_SCROLL_PX).min(max_x), s.y);
					} else {
						let target = view.current_page.saturating_add(1);
						view.go_to_page(ui, target);
					}
					true
				},
				Key::Left if plain => {
					let s = ui.node(view.scroll).scroll;
					if s.x > 1.0 {
						ui.set_scroll(view.scroll, (s.x - ARROW_SCROLL_PX).max(0.0), s.y);
					} else {
						let target = view.current_page.saturating_sub(1);
						view.go_to_page(ui, target);
					}
					true
				},
				_ => false,
			}
		})
		.unwrap_or(false);

	if handled {
		ev.prevent();
		ev.stop();
	}
}

/// Handles `Ctrl/Cmd+Wheel` zoom on the scroll container using live GPU preview
/// anchored at the pointer; normal wheel events pass through to native
/// scrolling.
fn wheel(ui: &mut Document, root: NodeId, ev: &mut Event) {
	if !(ev.mods.primary || ev.mods.secondary) {
		return;
	}
	let dy = ev.delta.y;
	if dy.abs() < 1e-4 {
		return;
	}
	PdfHandle::from_root(root).with(ui, |ui, view| {
		ev.prevent();
		ev.stop();
		let next_scale = if ev.precise {
			let factor = (-dy * 0.004).exp();
			view.effective_scale() * factor
		} else {
			let cur = view.effective_scale() * 100.0;
			let pct = if dy < 0.0 {
				ZOOM_STEPS
					.iter()
					.copied()
					.find(|&step| step > cur + 1.0)
					.unwrap_or(MAX_ZOOM_PCT)
			} else {
				ZOOM_STEPS
					.iter()
					.rev()
					.copied()
					.find(|&step| step < cur - 1.0)
					.unwrap_or(MIN_ZOOM_PCT)
			};
			pct / 100.0
		};
		view.zoom_live_at(ui, next_scale, ev.x, ev.y);
	});
}

/// Handles trackpad pinch-to-zoom gestures using live GPU preview anchored at
/// the pointer.
fn magnify(ui: &mut Document, root: NodeId, ev: &mut Event) {
	if !ev.scale.is_finite() || ev.scale <= 0.0 {
		return;
	}
	PdfHandle::from_root(root).with(ui, |ui, view| {
		ev.prevent();
		ev.stop();
		let next_scale = view.effective_scale() * ev.scale;
		view.zoom_live_at(ui, next_scale, ev.x, ev.y);
	});
}

/// Handles pointer down on `.ed-pdf-canvas`: opens the right-click context
/// menu (preserving selection and reporting link targets), or starts text
/// selection, double-click word selection, triple-click line selection, or a
/// link click.
fn pointer_down(ui: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.button == PointerButton::Secondary {
		let menu = PdfHandle::from_root(root).with(ui, |ui, view| {
			if view.live_zoom.is_some() {
				view.commit_live_zoom(ui);
			}
			view.focus(ui);
			let (cx, cy) = view.canvas_point(ui, ev.x, ev.y);
			let target = match view.hit_link(cx, cy) {
				Some(AnnotationAction::Uri(url)) => Some(OpenTarget::Url(url)),
				Some(AnnotationAction::GoToRemote { file, .. }) if !file.is_empty() => {
					Some(OpenTarget::Path {
						path:     file,
						line:     None,
						col:      None,
						fragment: None,
					})
				},
				_ => None,
			};
			let selection = view.has_selected_text() || view.has_region();
			MenuContext::Text { selection, target, read_only: true, block: false, diagram: false }
		});
		if let Some(menu) = menu {
			ev.prevent();
			ev.stop();
			ui.emit(root, EditorAction::Menu { x: ev.x, y: ev.y, at: menu });
		}
		return;
	}
	if ev.button != PointerButton::Primary {
		return;
	}
	PdfHandle::from_root(root).with(ui, |ui, view| {
		if view.live_zoom.is_some() {
			view.commit_live_zoom(ui);
		}
		view.focus(ui);
		let (cx, cy) = view.canvas_point(ui, ev.x, ev.y);
		if view.draws_region(ev.mods.alt) {
			view.begin_region(ui, Vec2::new(cx, cy));
			ev.prevent();
			return;
		}
		view.clear_region(ui);
		let on_link = view.hit_link(cx, cy).is_some();

		if ev.clicks >= 3 {
			if let Some(pos) = view.hit_text(cx, cy, true) {
				view.selection = Some(view.expand_line(pos));
				view.rebuild_selection_rects();
				ui.mark_paint(view.canvas);
			}
			view.drag = None;
			ev.prevent();
			return;
		}
		if ev.clicks == 2 {
			if let Some(pos) = view.hit_text(cx, cy, true) {
				view.selection = Some(view.expand_word(pos));
				view.rebuild_selection_rects();
				ui.mark_paint(view.canvas);
			}
			view.drag = None;
			ev.prevent();
			return;
		}

		if ev.mods.shift
			&& let Some((anchor, _)) = view.selection
			&& let Some(head) = view.hit_text(cx, cy, false)
		{
			view.selection = Some((anchor, head));
			view.rebuild_selection_rects();
			ui.mark_paint(view.canvas);
			view.drag = Some(DragState { start_x: cx, start_y: cy, moved: true, link: false });
			ev.prevent();
			return;
		}

		if !on_link {
			if let Some(pos) = view.hit_text(cx, cy, true) {
				view.selection = Some((pos, pos));
				view.rebuild_selection_rects();
			} else {
				view.clear_selection(ui);
			}
			ui.mark_paint(view.canvas);
		}
		view.drag = Some(DragState { start_x: cx, start_y: cy, moved: false, link: on_link });
	});
}

/// Handles pointer move on `.ed-pdf-canvas`: extends drag selection or updates
/// hover cursor over links and selectable text.
fn pointer_move(ui: &mut Document, root: NodeId, ev: &Event) {
	PdfHandle::from_root(root).with(ui, |ui, view| {
		let (cx, cy) = view.canvas_point(ui, ev.x, ev.y);
		if view.drawing_region() {
			view.drag_region(ui, Vec2::new(cx, cy));
			return;
		}

		if let Some(mut drag) = view.drag {
			let dist = (cx - drag.start_x).hypot(cy - drag.start_y);
			if dist > CLICK_SLOP_PX {
				drag.moved = true;
				view.drag = Some(drag);
				if let Some(head) = view.hit_text(cx, cy, false) {
					let anchor = view.selection.map_or(head, |(a, _)| a);
					view.selection = Some((anchor, head));
					view.rebuild_selection_rects();
					ui.mark_paint(view.canvas);
				}
			}
			return;
		}

		let cursor = if view.draws_region(ev.mods.alt) {
			Some(Cursor::Crosshair)
		} else if view.hit_link(cx, cy).is_some() || view.hit_mark(cx, cy).is_some() {
			Some(Cursor::Pointer)
		} else if view.hit_text(cx, cy, true).is_some() {
			Some(Cursor::Text)
		} else {
			None
		};
		view.set_canvas_cursor(ui, cursor);
	});
}

/// Handles pointer release on `.ed-pdf-canvas`: finishes a box or drag
/// selection, opens a clicked mark's comment, or activates a clicked link
/// annotation.
fn pointer_up(ui: &mut Document, root: NodeId, ev: &Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	let mut note = None;
	let action = PdfHandle::from_root(root)
		.with(ui, |ui, view| {
			let (cx, cy) = view.canvas_point(ui, ev.x, ev.y);
			if view.drawing_region() {
				note = view
					.end_region(ui, Vec2::new(cx, cy))
					.then_some(EditorAction::Comment);
				return None;
			}
			let drag = view.drag.take()?;
			if !drag.moved && drag.link {
				view.hit_link(cx, cy)
			} else {
				if !drag.moved {
					note = view.hit_mark(cx, cy).map(EditorAction::OpenComment);
					if view.selection.is_some_and(|(a, b)| a == b) {
						view.clear_selection(ui);
					}
				}
				None
			}
		})
		.flatten();
	if let Some(note) = note {
		ui.emit(root, note);
	}

	let Some(action) = action else {
		return;
	};
	match action {
		AnnotationAction::GoTo(dest) => {
			PdfHandle::from_root(root).with(ui, |ui, view| {
				view.go_to_destination(ui, &dest);
			});
		},
		AnnotationAction::Uri(url) => {
			ui.emit(root, EditorAction::Open { target: OpenTarget::Url(url), mods: ev.mods });
		},
		AnnotationAction::Named(name) => {
			PdfHandle::from_root(root).with(ui, |ui, view| match name.as_str() {
				"NextPage" => {
					let target = view.current_page.saturating_add(1);
					view.go_to_page(ui, target);
				},
				"PrevPage" => {
					let target = view.current_page.saturating_sub(1);
					view.go_to_page(ui, target);
				},
				"FirstPage" => view.go_to_page(ui, 0),
				"LastPage" => {
					let last = view.num_pages().saturating_sub(1);
					view.go_to_page(ui, last);
				},
				_ => {},
			});
		},
		AnnotationAction::GoToRemote { file, .. } => {
			if !file.is_empty() {
				ui.emit(root, EditorAction::Open {
					target: OpenTarget::Path {
						path:     file,
						line:     None,
						col:      None,
						fragment: None,
					},
					mods:   Modifiers::default(),
				});
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use stencil_code::{Kind, Mode};
	use stencil_ui::{
		HostRequest, InputEvent, Pointer, ScrollPhase,
		css::{Keyword as K, Property as P},
	};

	use super::*;
	use crate::{ContextCommand, EditorSource, FileHandle, FileView, context_command};

	#[test]
	fn goto_uses_large_numeric_labels_before_clamping() {
		let labels = ["4000".to_owned(), "1".to_owned(), "Part-A".to_owned()];
		let goto = |q| goto_index(q, 3, Some(&labels));
		assert_eq!(goto("4000"), Some(0));
		assert_eq!(goto("1"), Some(0));
		assert_eq!(goto("part-a"), Some(2));
		assert_eq!(goto("4001"), Some(4000));
		assert_eq!(goto("0"), None);
	}

	type Menus = Vec<(f32, f32, MenuContext)>;
	/// Comments asked for (`None`) and opened (their ids).
	type Asked = Vec<Option<u64>>;

	struct Harness {
		doc:  Document,
		file: FileHandle,
	}

	impl Harness {
		fn pdf(&self) -> Option<PdfHandle> {
			self.file.view(&self.doc)?.pdf()
		}

		fn menus(&self) -> &Menus {
			self.doc.state::<Menus>(self.file.root()).unwrap()
		}

		fn asked(&self) -> &Asked {
			self.doc.state::<Asked>(self.file.root()).unwrap()
		}

		/// The viewport point over PDF point `(x, y)` of `page`.
		fn point(&self, page: usize, x: f32, y: f32) -> (f32, f32) {
			let pdf = self.pdf().unwrap().get(&self.doc).unwrap();
			let canvas = self.doc.rect_now(pdf.canvas).raw();
			let scene = pdf.scene.borrow();
			let vp = scene.pages[page].viewport(pdf.scale, pdf.rotation);
			let [x, y] = vp.convert_to_viewport_point(x, y);
			(canvas.x + x, canvas.y + y)
		}

		/// Drags the mouse from `from` to `to`, `mods` held.
		fn drag(&mut self, from: (f32, f32), to: (f32, f32), mods: Modifiers) {
			let (button, pointer) = (PointerButton::Primary, Pointer::MOUSE);
			let ((x, y), (x2, y2)) = (from, to);
			for input in [
				InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods },
				InputEvent::PointerMove { x: x2, y: y2, pointer, mods },
				InputEvent::PointerUp { x: x2, y: y2, button, pointer, mods },
			] {
				self.doc.handle_input(input);
			}
		}
	}

	fn sample_pdf() -> Arc<[u8]> {
		sample_pdf_with_text("Second Page Text")
	}

	fn sample_pdf_with_text(second: &str) -> Arc<[u8]> {
		let mut buf = Vec::new();
		let mut offsets = Vec::new();
		buf.extend_from_slice(b"%PDF-1.7\n");
		let mut add = |body: &[u8]| -> u32 {
			let id = (offsets.len() + 1) as u32;
			offsets.push(buf.len());
			buf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
			buf.extend_from_slice(body);
			buf.extend_from_slice(b"\nendobj\n");
			id
		};
		let font = add(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
		let s1 = b"BT /F1 18 Tf 72 720 Td (Hello PDF World) Tj ET";
		let c1 = add(
			format!(
				"<< /Length {} >>\nstream\n{}\nendstream",
				s1.len(),
				std::str::from_utf8(s1).unwrap()
			)
			.as_bytes(),
		);
		let s2 = format!("BT /F1 14 Tf 72 700 Td ({second}) Tj ET");
		let c2 = add(format!("<< /Length {} >>\nstream\n{s2}\nendstream", s2.len()).as_bytes());
		let link_annot = add(
			b"<< /Type /Annot /Subtype /Link /Rect [72 600 220 640] /A << /S /URI /URI (https://stencil.so) >> >>",
		);
		let p1 = add(
			format!(
				"<< /Type /Page /Parent 7 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 \
				 {font} 0 R >> >> /Contents {c1} 0 R /Annots [{link_annot} 0 R] >>"
			)
			.as_bytes(),
		);
		let p2 = add(
			format!(
				"<< /Type /Page /Parent 7 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 \
				 {font} 0 R >> >> /Contents {c2} 0 R >>"
			)
			.as_bytes(),
		);
		let pages = add(format!("<< /Type /Pages /Kids [{p1} 0 R {p2} 0 R] /Count 2 >>").as_bytes());
		let ol1 =
			add(format!("<< /Title (Chapter 1) /Parent 9 0 R /Dest [{p1} 0 R /Fit] >>").as_bytes());
		let outlines =
			add(format!("<< /Type /Outlines /First {ol1} 0 R /Last {ol1} 0 R /Count 1 >>").as_bytes());
		let catalog = add(
			format!("<< /Type /Catalog /Pages {pages} 0 R /Outlines {outlines} 0 R >>").as_bytes(),
		);

		let xref = buf.len();
		let total = offsets.len() + 1;
		buf.extend_from_slice(format!("xref\n0 {total}\n0000000000 65535 f \n").as_bytes());
		for off in offsets {
			buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
		}
		buf.extend_from_slice(
			format!("trailer\n<< /Size {total} /Root {catalog} 0 R >>\nstartxref\n{xref}\n%%EOF\n")
				.as_bytes(),
		);
		Arc::from(buf)
	}

	fn mount_pdf(bytes: Arc<[u8]>) -> Harness {
		let mut doc = Document::new();
		stencil_kit::install(&mut doc, &[&stencil_theme_geist::GEIST]);
		stencil_kit::add_sheets(&mut doc, crate::SHEETS);
		doc.set_viewport(900.0, 700.0, 1.0);
		let body = doc.body();
		doc.style(body)
			.set(P::Display, K::Flex)
			.set(P::Height, 700.0);
		doc.provide(body, EditorPolicy { comments: true, ..EditorPolicy::default() });
		let source: EditorSource = Rc::new(RefCell::new(None));
		let file = FileView::mount(&mut doc, body, Kind::Pdf, Mode::Pdf, false, source);
		doc.set_state(file.root(), Menus::new());
		doc.set_state(file.root(), Asked::new());
		doc.receive_action::<EditorAction>(file.root(), |doc, root, action| {
			if let EditorAction::Menu { x, y, at } = action {
				doc.state_mut::<Menus>(root)
					.unwrap()
					.push((*x, *y, at.clone()));
				return true;
			}
			let asked = match action {
				EditorAction::Comment => None,
				EditorAction::OpenComment(id) => Some(*id),
				_ => return false,
			};
			doc.state_mut::<Asked>(root).unwrap().push(asked);
			true
		});
		file.with_view(&mut doc, |doc, view| view.show_bytes(doc, &bytes));
		let mut app = Harness { doc, file };
		settle(&mut app);
		app
	}

	fn frame(app: &mut Harness, now: f64) -> bool {
		app.doc.set_time(now);
		app.doc.run_callbacks();
		let mut busy = app.file.tick(&mut app.doc, now, true);
		app.doc.begin_layout_batch();
		// A smooth scroll still moving keeps the page readout changing.
		busy |= app.doc.update(now);
		app.doc.finish_layout(|doc| {
			app.file
				.with(doc, |doc, view, data| view.fit(doc, data.as_deref()));
		});
		busy
	}

	fn settle(app: &mut Harness) {
		let base = app.doc.now;
		for step in 0..400 {
			let now = base + f64::from(step) * 16.0;
			let busy = frame(app, now);
			let settled = app
				.file
				.view(&app.doc)
				.is_some_and(|v| v.media_settled(&app.doc));
			if settled && !busy {
				return;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		panic!("PdfView did not settle within timeout");
	}

	#[test]
	fn reload_refreshes_find_without_seeking_until_next() {
		let mut app = mount_pdf(sample_pdf_with_text("Hello again"));
		let handle = app.pdf().unwrap();
		handle.with(&mut app.doc, |doc, pdf| {
			pdf.open_find(doc);
			pdf.find.set_query(doc, "Hello");
			pdf.find_changed(doc);
		});
		settle(&mut app);
		let pdf = handle.get(&app.doc).unwrap();
		assert_eq!(pdf.find.hits.starts.len(), 2);
		let scroll = pdf.scroll;
		let y = pdf.scene.borrow().pages[1].rect.y + 80.0;
		app.doc.set_scroll(scroll, 0.0, y);
		settle(&mut app);

		app.file
			.with_view(&mut app.doc, |doc, view| view.show_bytes(doc, &sample_pdf()));
		settle(&mut app);
		let pdf = handle.get(&app.doc).unwrap();
		assert!(pdf.find.is_open());
		assert_eq!(pdf.find.hits.starts.len(), 1);
		assert_eq!(pdf.current_page(), 2);
		assert!((app.doc.node(scroll).scroll.y - y).abs() < 1.0);
		handle.with(&mut app.doc, |doc, pdf| pdf.find_step(doc, false));
		settle(&mut app);
		assert_eq!(handle.get(&app.doc).unwrap().current_page(), 1);
	}

	#[test]
	fn reloading_preserves_the_position_within_the_page() {
		let mut app = mount_pdf(sample_pdf());
		let handle = app.pdf().unwrap();
		let scroll = handle.get(&app.doc).unwrap().scroll;
		let y = handle.get(&app.doc).unwrap().scene.borrow().pages[1].rect.y + 80.0;
		app.doc.set_scroll(scroll, 0.0, y);
		settle(&mut app);
		assert_eq!(handle.get(&app.doc).unwrap().current_page(), 2);
		let before = app.doc.node(scroll).scroll.y;

		app.file
			.with_view(&mut app.doc, |doc, view| view.show_bytes(doc, &sample_pdf()));
		settle(&mut app);
		assert_eq!(handle.get(&app.doc).unwrap().current_page(), 2);
		assert!((app.doc.node(scroll).scroll.y - before).abs() < 1.0);
	}

	#[test]
	fn opens_renders_navigates_selects_and_searches_pdf() {
		let mut app = mount_pdf(sample_pdf());
		{
			let file = app.file.view(&app.doc).expect("file");
			assert!(file.media_settled(&app.doc));
			let facts = file.pdf_facts(&app.doc).expect("pdf facts");
			assert_eq!(facts.num_pages, 2);
			assert_eq!(facts.current_page, 1);
			assert_eq!(facts.version, "1.7");
			assert_eq!(file.summary(&app.doc), "2 pages · 612 × 792 pt · PDF 1.7");
		}

		let pdf_h = app.pdf().unwrap();

		// Zoom & rotation swap dimensions cleanly.
		let (w0, h0) = pdf_h
			.with(&mut app.doc, |doc, pdf| {
				pdf.set_zoom(doc, PdfZoom::Percent(100.0));
				let r = pdf.scene.borrow().pages[0].rect;
				(r.w, r.h)
			})
			.unwrap();
		assert!((w0 - 612.0).abs() < 1.5 && (h0 - 792.0).abs() < 1.5);
		pdf_h.with(&mut app.doc, |doc, pdf| {
			pdf.rotate_cw(doc);
			let r = pdf.scene.borrow().pages[0].rect;
			assert!((r.w - 792.0).abs() < 1.5 && (r.h - 612.0).abs() < 1.5);
		});

		// Outline sidebar toggles.
		pdf_h.with(&mut app.doc, |doc, pdf| {
			assert!(!pdf.outline_open);
			pdf.toggle_outline(doc);
			assert!(pdf.outline_open);
		});

		// Select All & Copy extracts text across pages.
		pdf_h.with(&mut app.doc, |doc, pdf| {
			pdf.select_all(doc);
			let copied = pdf.copy_selection().expect("selection text");
			assert!(copied.contains("Hello PDF World"), "got: {copied}");
			assert!(copied.contains("Second Page Text"), "got: {copied}");
		});

		// Cross-page search finds text on page 2.
		pdf_h.with(&mut app.doc, |doc, pdf| {
			pdf.open_find(doc);
			pdf.find.set_query(doc, "Second Page");
			pdf.find_changed(doc);
		});
		settle(&mut app);
		let pdf = pdf_h.get(&app.doc).unwrap();
		assert_eq!(pdf.search_hits.len(), 1);
		assert_eq!(pdf.search_hits[0].page, 1);
		assert_eq!(pdf.current_page(), 2);
		assert!(!pdf.scene.borrow().match_rects.is_empty());
	}

	#[test]
	fn a_box_or_selected_text_is_the_passage_whatever_the_zoom_and_rotation() {
		let mut app = mount_pdf(sample_pdf());
		let handle = app.pdf().unwrap();
		let alt = Modifiers { alt: true, ..Modifiers::default() };
		let passage = |app: &Harness| handle.get(&app.doc).unwrap().passage();
		// The first word's box, drawn from corner to corner.
		let boxed = |app: &mut Harness| {
			let (from, to) = (app.point(0, 70.0, 740.0), app.point(0, 115.0, 712.0));
			app.drag(from, to, alt);
			passage(app).expect("a box")
		};
		let near = |a: Rect, b: Rect| {
			let far = [a.x - b.x, a.y - b.y, a.w - b.w, a.h - b.h];
			far.iter().all(|d| d.abs() < 1.5)
		};
		let first = boxed(&mut app);
		assert!(first.region);
		assert_eq!(first.text, "Hello");
		assert_eq!(first.spans[0].page, 0);
		assert!(near(first.spans[0].rect, Rect::new(70.0, 712.0, 45.0, 28.0)), "{first:?}");
		assert_eq!(app.asked(), &[None], "a comment is asked for once it is drawn");

		handle.with(&mut app.doc, |doc, pdf| {
			pdf.set_zoom(doc, PdfZoom::Percent(50.0));
			pdf.rotate_cw(doc);
		});
		settle(&mut app);
		assert_eq!(passage(&app), Some(first.clone()));
		let again = boxed(&mut app);
		assert_eq!(again.text, "Hello");
		assert!(near(again.spans[0].rect, first.spans[0].rect), "{again:?}");

		// A press without a drag, and Escape, leave nothing picked.
		let at = app.point(0, 300.0, 300.0);
		app.drag(at, at, alt);
		assert_eq!(passage(&app), None);
		assert_eq!(app.asked().len(), 2);

		handle.with(&mut app.doc, |doc, pdf| pdf.select_all(doc));
		let text = passage(&app).expect("the selection");
		assert!(!text.region);
		assert!(text.text.contains("Second Page Text"));
		assert_eq!(text.spans.iter().map(|s| s.page).collect::<Vec<_>>(), [0, 1]);
	}

	#[test]
	fn the_toolbar_s_comment_draws_one_box_then_marks_open_their_comments() {
		let mut app = mount_pdf(sample_pdf());
		let handle = app.pdf().unwrap();
		let plain = Modifiers::default();
		assert!(
			!handle
				.with(&mut app.doc, |doc, pdf| pdf.comment_pressed(doc))
				.unwrap()
		);
		let (from, to) = (app.point(0, 70.0, 740.0), app.point(0, 115.0, 712.0));
		app.drag(from, to, plain);
		let spans = handle.get(&app.doc).unwrap().passage().unwrap().spans;

		// The next drag selects text again.
		let (from, to) = (app.point(0, 74.0, 725.0), app.point(0, 110.0, 725.0));
		app.drag(from, to, plain);
		assert!(!handle.get(&app.doc).unwrap().passage().unwrap().region);

		handle.with(&mut app.doc, |doc, pdf| {
			pdf.clear_passage(doc);
			pdf.set_marks(doc, vec![PdfMark { id: 7, spans, current: false }]);
		});
		let on = app.point(0, 90.0, 725.0);
		app.drag(on, on, plain);
		let off = app.point(0, 90.0, 500.0);
		app.drag(off, off, plain);
		assert_eq!(app.asked(), &[None, Some(7)]);
	}

	#[test]
	fn right_click_context_menu_preserves_selection_and_detects_links() {
		let mut app = mount_pdf(sample_pdf());
		let pdf_h = app.pdf().unwrap();
		let (text_pt, link_pt) = {
			let pdf = pdf_h.get(&app.doc).unwrap();
			let canvas_rect = app.doc.rect_now(pdf.canvas).raw();
			let scene = pdf.scene.borrow();
			let vp = scene.pages[0].viewport(pdf.scale, pdf.rotation);
			let tp = vp.convert_to_viewport_point(100.0, 725.0);
			let lp = vp.convert_to_viewport_point(146.0, 620.0);
			(
				(canvas_rect.x + tp[0], canvas_rect.y + tp[1]),
				(canvas_rect.x + lp[0], canvas_rect.y + lp[1]),
			)
		};

		// 1. Right-click without selection over plain text.
		app.doc.handle_input(InputEvent::PointerDown {
			x:       text_pt.0,
			y:       text_pt.1,
			button:  PointerButton::Secondary,
			clicks:  1,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		{
			let menus = app.menus();
			assert_eq!(menus.len(), 1);
			assert_eq!(menus[0].2, MenuContext::Text {
				selection: false,
				target:    None,
				read_only: true,
				block:     false,
				diagram:   false,
			});
		}

		// 2. Select text, then right-click over text: selection must stay intact.
		pdf_h.with(&mut app.doc, |doc, pdf| pdf.select_all(doc));
		app.doc.handle_input(InputEvent::PointerDown {
			x:       text_pt.0,
			y:       text_pt.1,
			button:  PointerButton::Secondary,
			clicks:  1,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		{
			let menus = app.menus();
			assert_eq!(menus.len(), 2);
			assert_eq!(menus[1].2, MenuContext::Text {
				selection: true,
				target:    None,
				read_only: true,
				block:     false,
				diagram:   false,
			});
		}
		let kept = pdf_h
			.get(&app.doc)
			.unwrap()
			.copy_selection()
			.expect("selection preserved on right-click");
		assert!(kept.contains("Hello PDF World"));

		// 3. Right-click over URI link annotation while text is selected.
		app.doc.handle_input(InputEvent::PointerDown {
			x:       link_pt.0,
			y:       link_pt.1,
			button:  PointerButton::Secondary,
			clicks:  1,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		{
			let menus = app.menus();
			assert_eq!(menus.len(), 3);
			assert_eq!(menus[2].2, MenuContext::Text {
				selection: true,
				target:    Some(OpenTarget::Url(String::from("https://stencil.so"))),
				read_only: true,
				block:     false,
				diagram:   false,
			});
		}
		assert!(
			pdf_h.get(&app.doc).unwrap().has_selected_text(),
			"selection must remain intact after right-clicking a link"
		);

		// 4. Context menu commands (Copy, SelectAll, FindSelection) work in
		//    Mode::Pdf.
		context_command(&mut app.doc, app.file.root(), ContextCommand::Copy);
		let mut reqs = Vec::new();
		app.doc.drain_host_requests(&mut reqs);
		let copied = reqs
			.into_iter()
			.find_map(|r| match r {
				HostRequest::Clipboard { text, .. } => Some(text),
				_ => None,
			})
			.expect("clipboard copy request");
		assert!(copied.contains("Hello PDF World"));

		// Narrow selection to a single line on page 1 so FindSelection seeds
		// FindBar.
		pdf_h.with(&mut app.doc, |_, pdf| {
			let pos = TextPos { page: 0, item: 0, ch: 0 };
			pdf.selection = Some(pdf.expand_word(pos));
		});
		context_command(&mut app.doc, app.file.root(), ContextCommand::FindSelection);
		{
			let pdf = pdf_h.get(&app.doc).unwrap();
			assert!(pdf.find.is_open());
			assert_eq!(pdf.find.query(&app.doc), "Hello");
		}
		context_command(&mut app.doc, app.file.root(), ContextCommand::SelectAll);
		assert!(
			pdf_h
				.get(&app.doc)
				.unwrap()
				.copy_selection()
				.unwrap()
				.contains("Second Page Text")
		);
	}

	#[test]
	fn live_zoom_defers_relayout_and_anchors_cursor_xy() {
		let mut app = mount_pdf(sample_pdf());
		let pdf_h = app.pdf().unwrap();
		// Zoom to 200% so horizontal & vertical scrolling are both possible.
		pdf_h.with(&mut app.doc, |doc, pdf| pdf.set_zoom(doc, PdfZoom::Percent(200.0)));
		settle(&mut app);

		let (scroll_rect, initial_scale, anchor_before, pointer_win) = pdf_h
			.with(&mut app.doc, |doc, pdf| {
				doc.set_scroll(pdf.scroll, 180.0, 220.0);
				pdf.last_scroll = (180.0, 220.0);
				let sr = doc.rect_now(pdf.scroll).raw();
				let view_pt = Vec2::new(320.0, 240.0);
				let win = (sr.x + view_pt.x, sr.y + view_pt.y);
				let anchor = pdf.capture_zoom_anchor(doc, view_pt).expect("zoom anchor");
				(sr, pdf.scale, anchor, win)
			})
			.unwrap();

		// Trigger a live pinch zoom (Magnify) at `pointer_win`.
		app.doc.handle_input(InputEvent::Magnify {
			x:     pointer_win.0,
			y:     pointer_win.1,
			scale: 1.5,
			phase: ScrollPhase::Changed,
		});

		// During live gesture: committed layout scale is untouched and view is
		// unsettled.
		{
			let file = app.file.view(&app.doc).unwrap();
			assert!(!file.media_settled(&app.doc), "live zoom must keep view unsettled until commit");
			let pdf = pdf_h.get(&app.doc).unwrap();
			assert!(pdf.live_zoom.is_some());
			assert!(pdf.scene.borrow().live_zoom.is_some());
			assert!(
				(pdf.scale - initial_scale).abs() < 1e-4,
				"committed scale must not relayout mid-gesture"
			);
		}

		// Settle waits past LIVE_ZOOM_SETTLE_MS and commits layout +
		// cursor-anchored X & Y.
		settle(&mut app);
		let pdf = pdf_h.get(&app.doc).unwrap();
		assert!(pdf.live_zoom.is_none());
		assert!(pdf.scene.borrow().live_zoom.is_none());
		assert!((pdf.scale - initial_scale * 1.5).abs() < 0.02);

		let scroll_after = app.doc.node(pdf.scroll).scroll;
		assert!(scroll_after.x > 1.0, "zoom must not slam scroll_x to 0 (got {})", scroll_after.x);

		let page_after = pdf.scene.borrow().pages[anchor_before.page_idx].rect;
		let doc_after = Vec2::new(
			page_after.x + anchor_before.norm_x * page_after.w,
			page_after.y + anchor_before.norm_y * page_after.h,
		);
		let screen_after = doc_after - scroll_after;
		let expected_view = Vec2::new(pointer_win.0 - scroll_rect.x, pointer_win.1 - scroll_rect.y);
		assert!(
			(screen_after.x - expected_view.x).abs() < 2.0,
			"X anchor drifted: got {}, expected {}",
			screen_after.x,
			expected_view.x
		);
		assert!(
			(screen_after.y - expected_view.y).abs() < 2.0,
			"Y anchor drifted: got {}, expected {}",
			screen_after.y,
			expected_view.y
		);

		// Idle tick + fit must do no work and keep `pages_dirty == false`.
		assert!(!pdf.pages_dirty);
		let now = app.doc.now + 16.0;
		assert!(!frame(&mut app, now));
		assert!(!pdf_h.get(&app.doc).unwrap().pages_dirty);
	}

	#[test]
	fn invalid_pdf_settles_with_error_card() {
		let app = mount_pdf(Arc::from(&b"%PDF-1.7\nnot a valid pdf"[..]));
		let file = app.file.view(&app.doc).expect("file");
		assert!(file.media_settled(&app.doc));
		let pdf = file.pdf().unwrap().get(&app.doc).expect("pdf");
		assert!(pdf.error.is_some());
		assert!(!app.doc.has_class(pdf.overlay, "ed-off"));
	}
}
