//! High-level PDF document and page API modeled on PDF.js (`getDocument`,
//! `PDFDocumentProxy`, `PDFPageProxy`).

use std::{path::Path, sync::Arc};

use parking_lot::Mutex;
use stencil_hash::{HashMap, HashSet};
use stencil_math::{Affine2, Mat2, Rect, Size, Vec2};

use crate::{
	annotation::{Annotation, parse_page_annotations},
	content::{InterpretMode, SharedFontCache, SharedImageCache, interpret_content_with_text},
	crypto::Permissions,
	error::{PdfError, Result},
	metadata::PdfMetadata,
	object::{Dict, ObjRef, Object, object_to_rect},
	ops::OperatorList,
	outline::{
		Destination, OutlineItem, parse_named_destinations, parse_outline, parse_page_labels,
	},
	svg_export::export_page_to_svg,
	text::TextContent,
	xref::XRef,
};

const MAX_PAGES_TREE_DEPTH: usize = 64;
const MAX_PAGES: usize = 100_000;
const DEFAULT_MEDIA_BOX: Rect = Rect::new(0.0, 0.0, 612.0, 792.0);

/// Options controlling how a PDF document is opened.
#[derive(Clone, Debug, Default)]
pub struct DocumentOptions {
	/// Optional user or owner password for encrypted PDFs.
	pub password: Option<String>,
}

/// Lightweight summary returned by [`probe`].
#[derive(Clone, Debug, PartialEq)]
pub struct PdfInfo {
	/// PDF version string from the file header (for example `"1.7"`).
	pub version:   String,
	/// Total number of pages in the document.
	pub num_pages: usize,
	/// Size of the first page in PDF points (after rotation), if any.
	pub page_size: Option<Size>,
}

/// Catalog `/PageLayout` hint (ISO 32000-1 §7.7.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PageLayout {
	/// Display one page at a time (`/SinglePage`).
	#[default]
	SinglePage,
	/// Display pages in one continuous column (`/OneColumn`).
	OneColumn,
	/// Display pages in two columns with odd pages on the left
	/// (`/TwoColumnLeft`).
	TwoColumnLeft,
	/// Display pages in two columns with odd pages on the right
	/// (`/TwoColumnRight`).
	TwoColumnRight,
	/// Display two pages at a time with odd pages on the left (`/TwoPageLeft`).
	TwoPageLeft,
	/// Display two pages at a time with odd pages on the right
	/// (`/TwoPageRight`).
	TwoPageRight,
}

impl PageLayout {
	fn from_name(name: &str) -> Self {
		match name {
			"OneColumn" => Self::OneColumn,
			"TwoColumnLeft" => Self::TwoColumnLeft,
			"TwoColumnRight" => Self::TwoColumnRight,
			"TwoPageLeft" => Self::TwoPageLeft,
			"TwoPageRight" => Self::TwoPageRight,
			_ => Self::SinglePage,
		}
	}
}

/// Catalog `/PageMode` hint (ISO 32000-1 §7.7.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PageMode {
	/// Neither document outline nor thumbnail images visible (`/UseNone`).
	#[default]
	UseNone,
	/// Document outline visible (`/UseOutlines`).
	UseOutlines,
	/// Thumbnail images visible (`/UseThumbs`).
	UseThumbs,
	/// Full-screen mode with no menu bar or window controls (`/FullScreen`).
	FullScreen,
	/// Optional content group panel visible (`/UseOC`).
	UseOc,
	/// Attachments panel visible (`/UseAttachments`).
	UseAttachments,
}

impl PageMode {
	fn from_name(name: &str) -> Self {
		match name {
			"UseOutlines" => Self::UseOutlines,
			"UseThumbs" => Self::UseThumbs,
			"FullScreen" => Self::FullScreen,
			"UseOC" => Self::UseOc,
			"UseAttachments" => Self::UseAttachments,
			_ => Self::UseNone,
		}
	}
}

/// Parameters used to construct a [`PageViewport`] (mirrors PDF.js
/// `GetViewportParameters`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportParams {
	/// Uniform scale factor from PDF points (72 DPI) to viewport pixels.
	pub scale:     f32,
	/// Additional clockwise rotation in degrees (added to the page's `/Rotate`).
	pub rotation:  i32,
	/// Horizontal viewport offset in pixels.
	pub offset_x:  f32,
	/// Vertical viewport offset in pixels.
	pub offset_y:  f32,
	/// When `true`, keep PDF y-up orientation instead of flipping to screen
	/// y-down.
	pub dont_flip: bool,
}

impl Default for ViewportParams {
	fn default() -> Self {
		Self { scale: 1.0, rotation: 0, offset_x: 0.0, offset_y: 0.0, dont_flip: false }
	}
}

impl ViewportParams {
	/// Creates viewport parameters with the given scale factor and default
	/// rotation/offsets.
	pub const fn new(scale: f32) -> Self {
		Self { scale, rotation: 0, offset_x: 0.0, offset_y: 0.0, dont_flip: false }
	}
}

/// Coordinate mapping between PDF page space (points, y-up) and viewport space
/// (pixels, y-down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageViewport {
	/// Effective page view rectangle (crop box intersected with media box) in
	/// PDF points.
	pub view_box:  Rect,
	/// Scale factor applied to PDF points.
	pub scale:     f32,
	/// Total normalized clockwise rotation in degrees (`0`, `90`, `180`, or
	/// `270`).
	pub rotation:  i32,
	/// Output viewport width in pixels.
	pub width:     f32,
	/// Output viewport height in pixels.
	pub height:    f32,
	/// Affine transform mapping PDF page coordinates to viewport coordinates.
	pub transform: Affine2,
}

impl PageViewport {
	/// Computes a [`PageViewport`] for a page view rectangle, page rotation, and
	/// viewport parameters.
	pub fn new(view_box: Rect, page_rotate: i32, params: ViewportParams) -> Self {
		let scale = if params.scale.is_finite() && params.scale > 0.0 {
			params.scale
		} else {
			1.0
		};
		let rotation = normalize_rotation(page_rotate.saturating_add(params.rotation));

		let flip = if params.dont_flip {
			Mat2::from_cols(Vec2::new(1.0, 0.0), Vec2::new(0.0, 1.0))
		} else {
			Mat2::from_cols(Vec2::new(1.0, 0.0), Vec2::new(0.0, -1.0))
		};

		// Clockwise rotation in screen (y-down) coordinates.
		let rot_mat = match rotation {
			90 => Mat2::from_cols(Vec2::new(0.0, 1.0), Vec2::new(-1.0, 0.0)),
			180 => Mat2::from_cols(Vec2::new(-1.0, 0.0), Vec2::new(0.0, -1.0)),
			270 => Mat2::from_cols(Vec2::new(0.0, -1.0), Vec2::new(1.0, 0.0)),
			_ => Mat2::IDENTITY,
		};

		let linear = Mat2::from_diagonal(Vec2::splat(scale)) * rot_mat * flip;
		let unshifted = Affine2::from_mat2(linear);
		let bounds = view_box.transform(&unshifted);
		let translation = Vec2::new(params.offset_x - bounds.x, params.offset_y - bounds.y);
		let transform = Affine2::from_mat2_translation(linear, translation);

		Self { view_box, scale, rotation, width: bounds.w, height: bounds.h, transform }
	}

	/// Maps a point `(x, y)` from PDF page space to viewport space.
	pub fn convert_to_viewport_point(&self, x: f32, y: f32) -> [f32; 2] {
		let p = self.transform.transform_point2(Vec2::new(x, y));
		[p.x, p.y]
	}

	/// Maps a rectangle from PDF page space to viewport space.
	pub fn convert_to_viewport_rect(&self, rect: Rect) -> Rect {
		rect.transform(&self.transform)
	}

	/// Maps a point `(x, y)` from viewport space back to PDF page space.
	pub fn convert_to_pdf_point(&self, x: f32, y: f32) -> [f32; 2] {
		let p = self.transform.inverse().transform_point2(Vec2::new(x, y));
		[p.x, p.y]
	}
}

#[derive(Clone, Debug)]
struct InheritedPageAttrs {
	media_box: Option<Rect>,
	crop_box:  Option<Rect>,
	rotate:    Option<i32>,
	resources: Option<Dict>,
}

struct PageCache {
	text_content: Mutex<Option<Arc<TextContent>>>,
	annotations:  Mutex<Option<Arc<[Annotation]>>>,
}

impl PageCache {
	const fn new() -> Self {
		Self { text_content: Mutex::new(None), annotations: Mutex::new(None) }
	}
}

struct PageEntry {
	dict:      Dict,
	media_box: Rect,
	crop_box:  Rect,
	rotate:    i32,
	resources: Option<Dict>,
	cache:     PageCache,
}

struct PdfDocumentInner {
	xref:        XRef,
	catalog:     Dict,
	pages:       Vec<PageEntry>,
	page_refs:   HashMap<ObjRef, usize>,
	named_dests: Mutex<Option<Arc<HashMap<String, Destination>>>>,
	font_cache:  SharedFontCache,
	image_cache: SharedImageCache,
}

impl PdfDocumentInner {
	fn named_destinations(&self) -> Arc<HashMap<String, Destination>> {
		let mut guard = self.named_dests.lock();
		if let Some(cached) = guard.as_ref() {
			return Arc::clone(cached);
		}
		let parsed = Arc::new(parse_named_destinations(&self.catalog, &self.xref, &self.page_refs));
		*guard = Some(Arc::clone(&parsed));
		parsed
	}
}

/// A parsed, thread-safe PDF document handle (mirrors PDF.js
/// `PDFDocumentProxy`).
#[derive(Clone)]
pub struct PdfDocument {
	inner: Arc<PdfDocumentInner>,
}

impl std::fmt::Debug for PdfDocument {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PdfDocument")
			.field("version", &self.version())
			.field("num_pages", &self.num_pages())
			.field("encrypted", &self.is_encrypted())
			.finish()
	}
}

impl PdfDocument {
	/// Opens a PDF document from an in-memory byte buffer.
	pub fn open(bytes: impl Into<Arc<[u8]>>, options: DocumentOptions) -> Result<Self> {
		let data: Arc<[u8]> = bytes.into();
		let password = options.password.as_deref().unwrap_or("");
		let xref = XRef::parse(data, password)?;

		let root_obj = xref
			.trailer()
			.get("Root")
			.ok_or_else(|| PdfError::InvalidPdf("trailer missing /Root".into()))?;
		let catalog = xref
			.resolve_dict(root_obj)?
			.ok_or_else(|| PdfError::InvalidPdf("/Root catalog is not a dictionary".into()))?;

		let mut pages = Vec::new();
		let mut page_refs = HashMap::default();
		if let Some(pages_obj) = catalog.get("Pages") {
			let mut visited = HashSet::default();
			let inherited = InheritedPageAttrs {
				media_box: None,
				crop_box:  None,
				rotate:    None,
				resources: None,
			};
			collect_pages(pages_obj, &xref, &inherited, &mut visited, 0, &mut pages, &mut page_refs)?;
		}

		Ok(Self {
			inner: Arc::new(PdfDocumentInner {
				xref,
				catalog,
				pages,
				page_refs,
				named_dests: Mutex::new(None),
				font_cache: SharedFontCache::default(),
				image_cache: SharedImageCache::default(),
			}),
		})
	}

	/// Reads a PDF file from disk and opens it.
	pub fn open_file(path: impl AsRef<Path>, options: DocumentOptions) -> Result<Self> {
		let bytes = std::fs::read(path)?;
		Self::open(bytes, options)
	}

	/// Total number of pages in the document.
	pub fn num_pages(&self) -> usize {
		self.inner.pages.len()
	}

	/// Returns a handle to the 0-based page at `index`.
	pub fn page(&self, index: usize) -> Result<PdfPage> {
		if index >= self.inner.pages.len() {
			return Err(PdfError::MissingPage(index));
		}
		Ok(PdfPage { doc: Arc::clone(&self.inner), index })
	}

	/// Returns a handle to the 1-based page `page_number` (mirrors PDF.js
	/// `getPage`).
	pub fn get_page(&self, page_number: usize) -> Result<PdfPage> {
		if page_number == 0 || page_number > self.inner.pages.len() {
			return Err(PdfError::MissingPage(page_number));
		}
		Ok(PdfPage { doc: Arc::clone(&self.inner), index: page_number - 1 })
	}

	/// Returns the visual size of the 0-based page in PDF points (accounting for
	/// `/Rotate`) without interpreting the page content stream.
	pub fn page_size(&self, index: usize) -> Result<Size> {
		let entry = self
			.inner
			.pages
			.get(index)
			.ok_or(PdfError::MissingPage(index))?;
		let view = effective_view_box(entry.media_box, entry.crop_box);
		if entry.rotate == 90 || entry.rotate == 270 {
			Ok(Size::new(view.h, view.w))
		} else {
			Ok(Size::new(view.w, view.h))
		}
	}

	/// Extracts document metadata merged from `/Info` and XMP `/Metadata`.
	pub fn metadata(&self) -> PdfMetadata {
		PdfMetadata::extract(Some(&self.inner.catalog), &self.inner.xref)
	}

	/// Extracts the document outline (bookmark) tree.
	pub fn outline(&self) -> Vec<OutlineItem> {
		let dests = self.inner.named_destinations();
		parse_outline(&self.inner.catalog, &self.inner.xref, &self.inner.page_refs, &dests)
	}

	/// Extracts custom `/PageLabels` strings (one per page), if defined in the
	/// catalog.
	pub fn page_labels(&self) -> Option<Vec<String>> {
		parse_page_labels(&self.inner.catalog, &self.inner.xref, self.inner.pages.len())
	}

	/// Returns all named destinations defined in the catalog.
	pub fn destinations(&self) -> HashMap<String, Destination> {
		(*self.inner.named_destinations()).clone()
	}

	/// Returns the catalog `/PageLayout` hint.
	pub fn page_layout(&self) -> PageLayout {
		self
			.inner
			.catalog
			.get_name("PageLayout")
			.map_or(PageLayout::SinglePage, PageLayout::from_name)
	}

	/// Returns the catalog `/PageMode` hint.
	pub fn page_mode(&self) -> PageMode {
		self
			.inner
			.catalog
			.get_name("PageMode")
			.map_or(PageMode::UseNone, PageMode::from_name)
	}

	/// Returns the trailer `/ID` fingerprint hex strings `[permanent,
	/// changing]`.
	pub fn fingerprints(&self) -> [Option<String>; 2] {
		self.inner.xref.file_ids()
	}

	/// Returns the document's encryption access permissions.
	pub fn permissions(&self) -> Permissions {
		self.inner.xref.permissions()
	}

	/// Returns `true` if the document is encrypted.
	pub fn is_encrypted(&self) -> bool {
		self.inner.xref.is_encrypted()
	}

	/// Returns the PDF specification version string (for example `"1.7"`).
	pub fn version(&self) -> &str {
		self.inner.xref.version()
	}
}

/// A handle to a single page of a [`PdfDocument`] (mirrors PDF.js
/// `PDFPageProxy`).
#[derive(Clone)]
pub struct PdfPage {
	doc:   Arc<PdfDocumentInner>,
	index: usize,
}

impl std::fmt::Debug for PdfPage {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PdfPage")
			.field("page_index", &self.index)
			.field("view", &self.view())
			.field("rotate", &self.rotate())
			.finish()
	}
}

impl PdfPage {
	fn entry(&self) -> &PageEntry {
		&self.doc.pages[self.index]
	}

	/// Returns the 0-based page index.
	pub const fn page_index(&self) -> usize {
		self.index
	}

	/// Returns the 1-based page number (mirrors PDF.js `pageNumber`).
	pub const fn page_number(&self) -> usize {
		self.index + 1
	}

	/// Returns the page's intrinsic clockwise rotation in degrees (`0`, `90`,
	/// `180`, or `270`).
	pub fn rotate(&self) -> i32 {
		self.entry().rotate
	}

	/// Returns the page's `/MediaBox` rectangle in PDF points.
	pub fn media_box(&self) -> Rect {
		self.entry().media_box
	}

	/// Returns the page's `/CropBox` rectangle in PDF points (defaults to
	/// `/MediaBox`).
	pub fn crop_box(&self) -> Rect {
		self.entry().crop_box
	}

	/// Returns the visible page rectangle (`/CropBox` intersected with
	/// `/MediaBox`).
	pub fn view(&self) -> Rect {
		let e = self.entry();
		effective_view_box(e.media_box, e.crop_box)
	}

	/// Constructs a [`PageViewport`] for rendering or hit-testing this page.
	pub fn viewport(&self, params: ViewportParams) -> PageViewport {
		PageViewport::new(self.view(), self.rotate(), params)
	}

	/// Compiles the page content stream in a single pass, returning an uncached
	/// owned [`OperatorList`] (avoiding permanent retention of decoded RGBA8
	/// images on the page) alongside the cached [`TextContent`].
	pub fn compile_uncached(&self) -> Result<(OperatorList, Arc<TextContent>)> {
		let entry = self.entry();
		let cached_text = entry.cache.text_content.lock().clone();
		let content_bytes = collect_page_content_bytes(&entry.dict, &self.doc.xref)?;
		if let Some(text) = cached_text {
			let (ops, _) = interpret_content_with_text(
				&content_bytes,
				entry.resources.as_ref(),
				&self.doc.xref,
				Affine2::IDENTITY,
				InterpretMode::Full,
				false,
				Some(&self.doc.font_cache),
				Some(&self.doc.image_cache),
			);
			return Ok((ops, text));
		}
		let (ops, runs) = interpret_content_with_text(
			&content_bytes,
			entry.resources.as_ref(),
			&self.doc.xref,
			Affine2::IDENTITY,
			InterpretMode::Full,
			true,
			Some(&self.doc.font_cache),
			Some(&self.doc.image_cache),
		);
		let text = Arc::new(TextContent::from_runs(runs));
		let mut slot = entry.cache.text_content.lock();
		let text = Arc::clone(slot.get_or_insert_with(|| text));
		Ok((ops, text))
	}

	/// Compiles the graphics [`OperatorList`] for this page (without retaining
	/// decoded image buffers permanently on the page).
	pub fn operator_list(&self) -> Result<Arc<OperatorList>> {
		let (ops, _) = self.compile_uncached()?;
		Ok(Arc::new(ops))
	}

	/// Extracts (or returns the cached) searchable [`TextContent`] for this
	/// page using the fast text-only interpreter path.
	pub fn text_content(&self) -> Result<Arc<TextContent>> {
		let entry = self.entry();
		let cached = entry.cache.text_content.lock().clone();
		if let Some(cached) = cached {
			return Ok(cached);
		}
		let text = Arc::new(self.text_content_uncached()?);
		let mut slot = entry.cache.text_content.lock();
		let text = Arc::clone(slot.get_or_insert_with(|| text));
		Ok(text)
	}

	/// Extracts text without retaining the page's glyphs in the document cache.
	/// Use for single-pass conversions that process one page at a time.
	pub fn text_content_uncached(&self) -> Result<TextContent> {
		let entry = self.entry();
		let content_bytes = collect_page_content_bytes(&entry.dict, &self.doc.xref)?;
		let (_, runs) = interpret_content_with_text(
			&content_bytes,
			entry.resources.as_ref(),
			&self.doc.xref,
			Affine2::IDENTITY,
			InterpretMode::TextOnly,
			true,
			Some(&self.doc.font_cache),
			None,
		);
		Ok(TextContent::from_runs(runs))
	}

	/// Parses (or returns the cached) page annotations (`/Annots`).
	pub fn annotations(&self) -> Result<Arc<[Annotation]>> {
		let entry = self.entry();
		if !entry.dict.contains_key("Annots") {
			return Ok(Arc::from([]));
		}
		let cached = entry.cache.annotations.lock().clone();
		if let Some(cached) = cached {
			return Ok(cached);
		}
		let named_dests = self.doc.named_destinations();
		let annots =
			parse_page_annotations(&entry.dict, &self.doc.xref, &self.doc.page_refs, &named_dests);
		let arc: Arc<[Annotation]> = Arc::from(annots);
		*entry.cache.annotations.lock() = Some(Arc::clone(&arc));
		Ok(arc)
	}

	/// Exports this page to a standalone SVG XML document.
	pub fn to_svg(&self) -> Result<String> {
		let ops = self.operator_list()?;
		let viewport = self.viewport(ViewportParams::default());
		Ok(export_page_to_svg(&ops, viewport))
	}
}

/// Probes a byte slice to check whether it is a valid PDF and return basic
/// document info.
pub fn probe(bytes: &[u8]) -> Option<PdfInfo> {
	let head = &bytes[..bytes.len().min(1024)];
	if !head.windows(5).any(|w| w == b"%PDF-") {
		return None;
	}
	let doc = PdfDocument::open(bytes.to_vec(), DocumentOptions::default()).ok()?;
	let num_pages = doc.num_pages();
	let page_size = if num_pages > 0 {
		doc.page_size(0).ok()
	} else {
		None
	};
	Some(PdfInfo { version: doc.version().to_owned(), num_pages, page_size })
}

/// Opens a PDF document from bytes (mirrors PDF.js `getDocument`).
pub fn get_document(bytes: impl Into<Arc<[u8]>>, options: DocumentOptions) -> Result<PdfDocument> {
	PdfDocument::open(bytes, options)
}

const fn normalize_rotation(deg: i32) -> i32 {
	let m = deg.rem_euclid(360);
	match ((m + 45) / 90) % 4 {
		1 => 90,
		2 => 180,
		3 => 270,
		_ => 0,
	}
}

fn effective_view_box(media_box: Rect, crop_box: Rect) -> Rect {
	let inter = media_box.intersect(&crop_box);
	if inter.is_empty() { media_box } else { inter }
}

fn resolve_rect(dict: &Dict, key: &str, xref: &XRef) -> Option<Rect> {
	let obj = dict.get(key)?;
	let resolved = xref.resolve(obj).ok()?;
	object_to_rect(&resolved)
}

fn resolve_resources(dict: &Dict, xref: &XRef) -> Option<Dict> {
	let obj = dict.get("Resources")?;
	xref.resolve_dict(obj).ok().flatten()
}

fn collect_pages(
	node_obj: &Object,
	xref: &XRef,
	inherited: &InheritedPageAttrs,
	visited: &mut HashSet<ObjRef>,
	depth: usize,
	out: &mut Vec<PageEntry>,
	page_refs: &mut HashMap<ObjRef, usize>,
) -> Result<()> {
	if depth >= MAX_PAGES_TREE_DEPTH || out.len() >= MAX_PAGES {
		return Ok(());
	}
	let obj_ref = node_obj.as_ref();
	if let Some(r) = obj_ref
		&& !visited.insert(r)
	{
		return Ok(());
	}

	let Some(dict) = xref.resolve_dict(node_obj)? else {
		return Ok(());
	};

	let cur_inherited = InheritedPageAttrs {
		media_box: resolve_rect(&dict, "MediaBox", xref).or(inherited.media_box),
		crop_box:  resolve_rect(&dict, "CropBox", xref).or(inherited.crop_box),
		rotate:    dict
			.get_i64("Rotate")
			.map(|r| r as i32)
			.or(inherited.rotate),
		resources: resolve_resources(&dict, xref).or_else(|| inherited.resources.clone()),
	};

	let node_type = dict.get_name("Type");
	let has_kids = dict.contains_key("Kids");

	if node_type == Some("Pages") || (node_type != Some("Page") && has_kids) {
		if let Some(kids_obj) = dict.get("Kids")
			&& let Some(kids) = xref.resolve_array(kids_obj)?
		{
			for kid in &kids {
				collect_pages(kid, xref, &cur_inherited, visited, depth + 1, out, page_refs)?;
			}
		}
	} else {
		let media_box = cur_inherited.media_box.unwrap_or(DEFAULT_MEDIA_BOX);
		let crop_box = cur_inherited.crop_box.unwrap_or(media_box);
		let rotate = normalize_rotation(cur_inherited.rotate.unwrap_or(0));
		let idx = out.len();
		if let Some(r) = obj_ref {
			page_refs.insert(r, idx);
		}
		out.push(PageEntry {
			dict,
			media_box,
			crop_box,
			rotate,
			resources: cur_inherited.resources,
			cache: PageCache::new(),
		});
	}

	Ok(())
}

fn collect_page_content_bytes(page_dict: &Dict, xref: &XRef) -> Result<Vec<u8>> {
	let Some(contents_obj) = page_dict.get("Contents") else {
		return Ok(Vec::new());
	};
	let top_ref = contents_obj.as_ref();
	let resolved = xref.resolve(contents_obj)?;
	match resolved.as_ref() {
		Object::Stream(stream) => xref.resolve_stream_bytes(stream, top_ref),
		Object::Array(items) => {
			let mut buf = Vec::new();
			for item in items {
				let item_ref = item.as_ref();
				let item_resolved = xref.resolve(item)?;
				if let Some(stream) = item_resolved.as_stream() {
					let decoded = xref.resolve_stream_bytes(stream, item_ref)?;
					if !buf.is_empty() {
						buf.push(b'\n');
					}
					buf.extend_from_slice(&decoded);
				}
			}
			Ok(buf)
		},
		_ => Ok(Vec::new()),
	}
}
