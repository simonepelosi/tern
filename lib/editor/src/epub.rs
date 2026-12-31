//! EPUB 2 and EPUB 3 electronic publications (`.epub`), imported into
//! [`ImportedDoc`] for the file view's read-only Document mode
//! ([`crate::DocxView`]).
//!
//! [`parse`] opens the OCF ZIP package under [`Limits::DEFAULT`] via
//! [`stencil_archive::zip::Archive::open_with_limits`], locates the OPF
//! package document via `META-INF/container.xml` (falling back to the first
//! `.opf` entry), reads the manifest, metadata, reading-order spine, and table
//! of contents (EPUB 3 `nav` document or EPUB 2 NCX), converts each spine
//! XHTML chapter into Markdown, and loads referenced images into
//! [`ImportedDoc::media`].

use std::{borrow::Cow, fmt::Write as _, sync::Arc};

use quick_xml::{Reader, XmlVersion, events::Event};
use stencil_archive::{Limits, normalize_path, zip::Archive};
use stencil_encoding::percent;
use stencil_hash::{HashMap, HashSet};
use stencil_markdown::{InlineMark, InlineMarks, anchor};

use crate::doc_import::{DocImporter, ImportedDoc, TocEntry};

/// The ZIP local file header signature.
const ZIP: &[u8] = b"PK\x03\x04";
/// Most XML/XHTML elements read from a single part.
const MAX_ELEMENTS: usize = 500_000;
/// Deepest element nesting read from a single part.
const MAX_DEPTH: usize = 256;
/// Most spine chapters read from one EPUB.
const MAX_SPINE_ITEMS: usize = 4_096;
/// Most TOC entries collected from one EPUB.
const MAX_TOC_ENTRIES: usize = 8_192;
/// Most embedded media files loaded from one EPUB.
const MAX_MEDIA_ITEMS: usize = 4_096;
/// Total uncompressed bytes of embedded media loaded into memory.
const MAX_TOTAL_MEDIA_BYTES: usize = 128 << 20;
/// Total uncompressed bytes of spine chapters read into memory.
const MAX_TOTAL_CHAPTER_BYTES: usize = 128 << 20;
/// Maximum cumulative Markdown bytes produced for one EPUB.
const MAX_MARKDOWN_BYTES: usize = 64 << 20;

/// The EPUB (`.epub`) importer for [`crate::doc_import::IMPORTERS`].
pub const IMPORTER: DocImporter = DocImporter {
	kind:    stencil_filetype::FileType::Epub,
	matches: |_path, head| head.starts_with(ZIP),
	import:  |bytes| parse(bytes).map_err(|e| e.to_string()),
};

/// Why an EPUB document could not be read.
#[derive(Debug, thiserror::Error)]
pub enum EpubError {
	/// The file is not a valid ZIP package, or an entry could not be read.
	#[error("{0}")]
	Package(#[from] stencil_archive::Error),
	/// The package holds no OPF package document or readable spine chapters.
	#[error("{}", stencil_i18n::tr!("data_docx.no_document"))]
	NoDocument,
	/// An XML or XHTML part is malformed or exceeds parser limits.
	#[error("{}", stencil_i18n::tr!("data_docx.malformed_xml", detail = .0.as_str()))]
	Xml(String),
	/// The document exceeds the EPUB chapter or Markdown size budget.
	#[error("{}", stencil_i18n::tr!("data_docx.part_too_large"))]
	TooLarge,
}

/// Reads an EPUB 2/3 archive `bytes` into an [`ImportedDoc`] with Markdown
/// chapters in spine order, embedded images, and a clickable table of
/// contents.
pub fn parse(bytes: &[u8]) -> Result<ImportedDoc, EpubError> {
	parse_with_budgets(bytes, MAX_TOTAL_CHAPTER_BYTES, MAX_MARKDOWN_BYTES)
}

fn parse_with_budgets(
	bytes: &[u8],
	max_chapter_bytes: usize,
	max_markdown_bytes: usize,
) -> Result<ImportedDoc, EpubError> {
	let _span = tracing::debug_span!("epub_parse", bytes = bytes.len()).entered();
	let archive = Archive::open_with_limits(bytes, Limits::DEFAULT)?;
	let opf_path = locate_opf(&archive).ok_or(EpubError::NoDocument)?;
	let opf_entry = archive.find(&opf_path).ok_or(EpubError::NoDocument)?;
	let opf_bytes = archive.read_with_limits(opf_entry, Limits::DEFAULT)?;
	let opf_tree = Tree::read(&opf_bytes)?;
	let opf_dir = dir_of(&opf_path);
	let package = parse_opf(&opf_tree, opf_dir);
	if package.spine.is_empty() {
		return Err(EpubError::NoDocument);
	}

	let raw_toc = parse_toc(&archive, &package);
	let mut toc_chapter_titles: HashMap<String, String> = HashMap::default();
	for entry in &raw_toc {
		if entry.fragment.is_none() {
			toc_chapter_titles
				.entry(entry.path.clone())
				.or_insert_with(|| entry.title.clone());
		}
	}

	let mut doc_state = DocState::default();
	let mut markdown = String::new();
	let mut last_block = false;

	if let Some(title) = &package.title {
		markdown.push_str("# ");
		escape(&mut markdown, title, &mut false);
		last_block = true;
		if !package.creators.is_empty() {
			markdown.push_str("\n\n*");
			let joined = package.creators.join(", ");
			escape(&mut markdown, &joined, &mut false);
			markdown.push('*');
		}
	}

	let mut chapters_kept = 0usize;
	let mut total_chapter_bytes = 0usize;
	let mut truncated = false;
	let mut seen_entries: HashSet<String> = HashSet::default();
	let mut imported_chapters: HashSet<String> = HashSet::default();
	for chapter_path in &package.spine {
		if markdown.len() >= max_markdown_bytes || total_chapter_bytes >= max_chapter_bytes {
			tracing::debug!(
				markdown_bytes = markdown.len(),
				chapter_bytes = total_chapter_bytes,
				"EPUB content budget reached; stopping spine import"
			);
			truncated = true;
			break;
		}
		let Some(entry) = archive.find(chapter_path) else {
			tracing::debug!(path = %chapter_path, "EPUB spine chapter missing from package");
			continue;
		};
		if !seen_entries.insert(entry.name.clone()) {
			continue;
		}
		let est_size = usize::try_from(entry.size()).unwrap_or(usize::MAX);
		if total_chapter_bytes.saturating_add(est_size) > max_chapter_bytes {
			tracing::debug!(path = %chapter_path, "EPUB chapter byte budget reached; stopping");
			truncated = true;
			break;
		}
		let chapter_bytes = match archive.read_with_limits(entry, Limits::DEFAULT) {
			Ok(bytes) => bytes,
			Err(error) => {
				tracing::debug!(path = %chapter_path, %error, "cannot read EPUB chapter");
				continue;
			},
		};
		total_chapter_bytes = total_chapter_bytes.saturating_add(chapter_bytes.len());
		let tree = match Tree::read_html(&chapter_bytes) {
			Ok(tree) => tree,
			Err(error) => {
				tracing::debug!(path = %chapter_path, %error, "cannot parse EPUB chapter");
				continue;
			},
		};

		let sep = if last_block { 2 } else { 0 };
		let remaining_md = max_markdown_bytes.saturating_sub(markdown.len().saturating_add(sep));
		let body = tree.find_ci(0, "body").unwrap_or(0);
		let chapter_dir = dir_of(chapter_path);
		let mut chapter_state = DocState::default();
		let mut writer =
			ChapterWriter::new(&tree, chapter_path, chapter_dir, &mut chapter_state, remaining_md);
		if !has_non_empty_heading(&tree, body)
			&& let Some(fallback_title) = toc_chapter_titles.get(chapter_path)
		{
			writer.emit_fallback_heading(fallback_title);
		}
		writer.write_container(body);
		writer.flush_pending_ids();

		let Some(chapter_md) = writer.finish() else {
			tracing::debug!(path = %chapter_path, "EPUB markdown budget reached; stopping");
			truncated = true;
			break;
		};
		doc_state.merge(chapter_state);
		imported_chapters.insert(chapter_path.clone());
		chapters_kept += 1;
		if !chapter_md.is_empty() {
			if last_block {
				markdown.push_str("\n\n");
			}
			markdown.push_str(&chapter_md);
			last_block = true;
		}
	}

	if chapters_kept == 0 {
		return Err(if truncated {
			EpubError::TooLarge
		} else {
			EpubError::NoDocument
		});
	}

	if truncated {
		if last_block {
			markdown.push_str("\n\n");
		}
		let _ = write!(markdown, "*{}*", stencil_i18n::tr!("data_docx.truncated"));
	}

	if !markdown.is_empty() {
		markdown.push('\n');
	}

	let toc = raw_toc
		.iter()
		.filter(|entry| !truncated || imported_chapters.contains(&entry.path))
		.map(|entry| TocEntry {
			title:  entry.title.clone(),
			anchor: resolve_toc_anchor(entry, &doc_state),
			level:  entry.level,
		})
		.collect();
	let media = load_media(&archive, &doc_state.pictures);

	Ok(ImportedDoc { markdown, media, toc, attachments: Vec::new() })
}

/// Loads referenced package images up to [`MAX_MEDIA_ITEMS`] and
/// [`MAX_TOTAL_MEDIA_BYTES`].
fn load_media(archive: &Archive<'_>, pictures: &[String]) -> HashMap<String, Arc<[u8]>> {
	let mut media = HashMap::default();
	let mut total_bytes = 0usize;
	for src in pictures.iter().take(MAX_MEDIA_ITEMS) {
		let Some(entry) = archive.find(src) else {
			tracing::debug!(%src, "EPUB picture missing from package");
			continue;
		};
		match archive.read_with_limits(entry, Limits::DEFAULT) {
			Ok(bytes) => {
				let slice = bytes.as_ref();
				if total_bytes.saturating_add(slice.len()) > MAX_TOTAL_MEDIA_BYTES {
					tracing::debug!(%src, "EPUB media byte budget reached");
					break;
				}
				total_bytes += slice.len();
				media.insert(src.clone(), Arc::<[u8]>::from(slice));
			},
			Err(error) => {
				tracing::debug!(%src, %error, "cannot read EPUB picture");
			},
		}
	}
	media
}

// --------------------------------------------------------------- container/OPF

/// Locates the OPF package file via `META-INF/container.xml`, falling back to
/// the first `.opf` entry in the ZIP archive.
fn locate_opf(archive: &Archive<'_>) -> Option<String> {
	if let Some(entry) = archive.find("META-INF/container.xml")
		&& let Ok(bytes) = archive.read_with_limits(entry, Limits::DEFAULT)
		&& let Ok(tree) = Tree::read(&bytes)
		&& let Some(rootfile) = tree.find_ci(0, "rootfile")
		&& let Some(full_path) = tree.attr_ci(rootfile, "full-path")
	{
		let decoded = percent::decode_str_lossy(full_path.trim());
		let normalized = normalize_path(&decoded);
		if !normalized.is_empty()
			&& !normalized.starts_with("..")
			&& archive.find(&normalized).is_some()
		{
			return Some(normalized);
		}
	}
	archive
		.entries()
		.iter()
		.find(|entry| {
			entry
				.name
				.rsplit_once('.')
				.is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("opf"))
		})
		.map(|entry| entry.name.clone())
}

/// Parsed OPF `<package>` document.
#[derive(Debug, Default)]
struct OpfPackage {
	/// Optional `dc:title`.
	title:        Option<String>,
	/// Optional `dc:creator` values.
	creators:     Vec<String>,
	/// Manifest items (`id` -> normalized archive path).
	manifest:     HashMap<String, String>,
	/// Normalized paths of spine items in reading order.
	spine:        Vec<String>,
	/// EPUB 3 navigation document path (`properties` containing `"nav"`).
	nav_path:     Option<String>,
	/// EPUB 2 NCX manifest id from `<spine toc="...">`.
	spine_toc_id: Option<String>,
	/// First NCX item discovered by MIME type.
	ncx_by_mime:  Option<String>,
}

/// Parses an OPF `<package>` tree into metadata, manifest, and spine.
fn parse_opf(tree: &Tree, opf_dir: &str) -> OpfPackage {
	let mut pkg = OpfPackage::default();
	let root = tree.find_ci(0, "package").unwrap_or(0);

	if let Some(meta) = tree.child_ci(root, "metadata") {
		let mut stack = vec![meta];
		while let Some(el) = stack.pop() {
			let tag = tree.tag(el);
			if tag.eq_ignore_ascii_case("title") {
				if pkg.title.is_none() {
					let text = collapse_ascii_ws(&tree.all_text(el));
					let trimmed = text.trim();
					if !trimmed.is_empty() {
						pkg.title = Some(trimmed.to_owned());
					}
				}
			} else if tag.eq_ignore_ascii_case("creator") {
				let text = collapse_ascii_ws(&tree.all_text(el));
				let trimmed = text.trim();
				if !trimmed.is_empty() && !pkg.creators.iter().any(|c| c == trimmed) {
					pkg.creators.push(trimmed.to_owned());
				}
			} else {
				stack.extend(tree.children(el).rev());
			}
		}
	}

	if let Some(manifest) = tree.child_ci(root, "manifest") {
		for el in tree.children(manifest) {
			if !tree.tag(el).eq_ignore_ascii_case("item") {
				continue;
			}
			let Some(id) = tree.attr_ci(el, "id") else {
				continue;
			};
			let Some(href) = tree.attr_ci(el, "href") else {
				continue;
			};
			let Some(path) = resolve_archive_path(opf_dir, href) else {
				continue;
			};
			let media_type = tree.attr_ci(el, "media-type").unwrap_or_default();
			let properties = tree.attr_ci(el, "properties").unwrap_or_default();
			if pkg.nav_path.is_none() && has_token(properties, "nav") {
				pkg.nav_path = Some(path.clone());
			}
			if pkg.ncx_by_mime.is_none()
				&& media_type.eq_ignore_ascii_case(stencil_filetype::mime::APPLICATION_X_DTBNCX_XML)
			{
				pkg.ncx_by_mime = Some(path.clone());
			}
			pkg.manifest.insert(id.to_owned(), path);
		}
	}

	if let Some(spine) = tree.child_ci(root, "spine") {
		pkg.spine_toc_id = tree.attr_ci(spine, "toc").map(str::to_owned);
		let mut seen_spine = HashSet::default();
		for el in tree.children(spine) {
			if pkg.spine.len() >= MAX_SPINE_ITEMS {
				break;
			}
			if !tree.tag(el).eq_ignore_ascii_case("itemref") {
				continue;
			}
			let Some(idref) = tree.attr_ci(el, "idref") else {
				continue;
			};
			if let Some(path) = pkg.manifest.get(idref)
				&& seen_spine.insert(path.clone())
			{
				pkg.spine.push(path.clone());
			}
		}
	}

	pkg
}

// ------------------------------------------------------------ table of
// contents

/// Unresolved TOC entry read from EPUB 3 NAV or EPUB 2 NCX.
#[derive(Clone, Debug)]
struct RawTocEntry {
	/// Display label.
	title:    String,
	/// Normalized target chapter path inside the archive.
	path:     String,
	/// Optional percent-decoded `#fragment` id.
	fragment: Option<String>,
	/// Nesting level (`1..=6`).
	level:    u8,
}

/// Parses the EPUB table of contents, preferring EPUB 3 NAV and falling back
/// to EPUB 2 NCX.
fn parse_toc(archive: &Archive<'_>, pkg: &OpfPackage) -> Vec<RawTocEntry> {
	if let Some(nav_path) = &pkg.nav_path
		&& let Some(entries) = parse_epub3_nav(archive, nav_path)
		&& !entries.is_empty()
	{
		return entries;
	}

	let ncx_path = pkg
		.spine_toc_id
		.as_deref()
		.and_then(|id| pkg.manifest.get(id).cloned())
		.or_else(|| pkg.ncx_by_mime.clone())
		.or_else(|| {
			archive
				.entries()
				.iter()
				.find(|entry| {
					entry
						.name
						.rsplit_once('.')
						.is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("ncx"))
				})
				.map(|entry| entry.name.clone())
		});

	if let Some(ncx_path) = ncx_path
		&& let Some(entries) = parse_epub2_ncx(archive, &ncx_path)
	{
		return entries;
	}

	Vec::new()
}

/// Parses an EPUB 3 navigation document (`<nav epub:type="toc">`).
fn parse_epub3_nav(archive: &Archive<'_>, nav_path: &str) -> Option<Vec<RawTocEntry>> {
	let entry = archive.find(nav_path)?;
	let bytes = archive.read_with_limits(entry, Limits::DEFAULT).ok()?;
	let tree = Tree::read_html(&bytes).ok()?;
	let nav = find_toc_nav(&tree, 0)?;
	let nav_dir = dir_of(nav_path);
	let mut out = Vec::new();
	for child in tree.children(nav) {
		if matches_tag(tree.tag(child), &["ol", "ul"]) {
			collect_nav_list(&tree, child, nav_path, nav_dir, 1, &mut out);
		}
	}
	Some(out)
}

/// Locates the `<nav>` element with `epub:type="toc"` (falling back to
/// `role="doc-toc"`, then the first `<nav>`).
fn find_toc_nav(tree: &Tree, root: usize) -> Option<usize> {
	let mut by_role = None;
	let mut first_nav = None;
	let mut stack = vec![root];
	while let Some(el) = stack.pop() {
		if tree.tag(el).eq_ignore_ascii_case("nav") {
			if tree
				.attr_ci(el, "type")
				.is_some_and(|v| has_token(v, "toc"))
			{
				return Some(el);
			}
			if by_role.is_none()
				&& tree
					.attr_ci(el, "role")
					.is_some_and(|v| has_token(v, "doc-toc"))
			{
				by_role = Some(el);
			}
			if first_nav.is_none() {
				first_nav = Some(el);
			}
		}
		stack.extend(tree.children(el).rev());
	}
	by_role.or(first_nav)
}

/// Walks nested `<ol>`/`<ul>` lists inside an EPUB 3 TOC `<nav>`.
fn collect_nav_list(
	tree: &Tree,
	list_el: usize,
	nav_path: &str,
	nav_dir: &str,
	level: u8,
	out: &mut Vec<RawTocEntry>,
) {
	if out.len() >= MAX_TOC_ENTRIES {
		return;
	}
	for li in tree.children(list_el) {
		if !tree.tag(li).eq_ignore_ascii_case("li") {
			continue;
		}
		if out.len() >= MAX_TOC_ENTRIES {
			break;
		}
		if let Some(a) = find_li_link(tree, li)
			&& let Some(href) = tree.attr_ci(a, "href")
			&& let Some((path, fragment)) = resolve_href(nav_dir, nav_path, href)
		{
			let title = collapse_ascii_ws(&tree.all_text(a));
			let trimmed = title.trim();
			if !trimmed.is_empty() {
				out.push(RawTocEntry {
					title: trimmed.to_owned(),
					path,
					fragment,
					level: level.clamp(1, 6),
				});
			}
		}
		for child in tree.children(li) {
			if matches_tag(tree.tag(child), &["ol", "ul"]) {
				collect_nav_list(tree, child, nav_path, nav_dir, level.saturating_add(1).min(6), out);
			}
		}
	}
}

/// Finds the first `<a href="...">` inside `li` without descending into nested
/// `<ol>` or `<ul>` lists.
fn find_li_link(tree: &Tree, li: usize) -> Option<usize> {
	let mut stack: Vec<usize> = tree.children(li).rev().collect();
	while let Some(el) = stack.pop() {
		let tag = tree.tag(el);
		if matches_tag(tag, &["ol", "ul"]) {
			continue;
		}
		if tag.eq_ignore_ascii_case("a") && tree.attr_ci(el, "href").is_some() {
			return Some(el);
		}
		stack.extend(tree.children(el).rev());
	}
	None
}

/// Parses an EPUB 2 NCX (`toc.ncx`) `<navMap>`.
fn parse_epub2_ncx(archive: &Archive<'_>, ncx_path: &str) -> Option<Vec<RawTocEntry>> {
	let entry = archive.find(ncx_path)?;
	let bytes = archive.read_with_limits(entry, Limits::DEFAULT).ok()?;
	let tree = Tree::read(&bytes).ok()?;
	let nav_map = tree.find_ci(0, "navMap")?;
	let ncx_dir = dir_of(ncx_path);
	let mut out = Vec::new();
	collect_ncx_points(&tree, nav_map, ncx_path, ncx_dir, 1, &mut out);
	Some(out)
}

/// Recursively collects `<navPoint>` items inside an NCX `<navMap>`.
fn collect_ncx_points(
	tree: &Tree,
	parent: usize,
	ncx_path: &str,
	ncx_dir: &str,
	level: u8,
	out: &mut Vec<RawTocEntry>,
) {
	if out.len() >= MAX_TOC_ENTRIES {
		return;
	}
	for el in tree.children(parent) {
		if !tree.tag(el).eq_ignore_ascii_case("navPoint") {
			continue;
		}
		if out.len() >= MAX_TOC_ENTRIES {
			break;
		}
		let title = tree
			.child_ci(el, "navLabel")
			.and_then(|label| tree.child_ci(label, "text"))
			.map_or_else(String::new, |text_el| {
				collapse_ascii_ws(&tree.all_text(text_el)).trim().to_owned()
			});
		let target = tree
			.child_ci(el, "content")
			.and_then(|c| tree.attr_ci(c, "src"))
			.and_then(|src| resolve_href(ncx_dir, ncx_path, src));
		if !title.is_empty()
			&& let Some((path, fragment)) = target
		{
			out.push(RawTocEntry { title, path, fragment, level: level.clamp(1, 6) });
		}
		collect_ncx_points(tree, el, ncx_path, ncx_dir, level.saturating_add(1).min(6), out);
	}
}

/// Resolves a [`RawTocEntry`] to the Markdown heading anchor slug rendered by
/// `stencil-markdown-view`.
fn resolve_toc_anchor(entry: &RawTocEntry, state: &DocState) -> String {
	if let Some(frag) = &entry.fragment {
		if let Some(slug) = state.id_anchors.get(&(entry.path.clone(), frag.clone())) {
			return slug.clone();
		}
		let lower = frag.to_ascii_lowercase();
		if let Some(slug) = state.id_anchors.get(&(entry.path.clone(), lower)) {
			return slug.clone();
		}
	}
	if let Some(slug) = state.chapter_first_anchor.get(&entry.path) {
		return slug.clone();
	}
	if let Some(frag) = &entry.fragment {
		let norm = anchor::fragment(frag);
		if !norm.is_empty() {
			return norm;
		}
	}
	heading_anchor(&entry.title)
}

/// Computes the normalized Markdown heading anchor slug for plain heading
/// text, matching `data-anchor` in `stencil-markdown-view`.
fn heading_anchor(plain_text: &str) -> String {
	anchor::fragment(&anchor::slug(plain_text))
}

// ----------------------------------------------------------------- XML tree

/// One element of a parsed XML/XHTML [`Tree`].
#[derive(Debug)]
struct El {
	/// Local tag name (`title` for `dc:title`, `type` for `epub:type`).
	tag:   Box<str>,
	/// Attributes by local name, with values entity-decoded.
	attrs: Vec<(Box<str>, Box<str>)>,
	/// Child elements and text runs in document order.
	kids:  Vec<Kid>,
}

/// One child of an [`El`].
#[derive(Debug)]
enum Kid {
	/// Index into [`Tree::els`].
	El(usize),
	/// Decoded character data.
	Text(String),
}

/// Arena-allocated XML/XHTML element tree with bounded node count and depth.
#[derive(Debug)]
struct Tree {
	/// Every element in document order (index `0` is the root).
	els: Vec<El>,
}

impl Tree {
	/// Parses XML `bytes` strictly via `quick-xml`, enforcing [`MAX_ELEMENTS`]
	/// and [`MAX_DEPTH`].
	fn read(bytes: &[u8]) -> Result<Self, EpubError> {
		let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
		let text = String::from_utf8_lossy(bytes);
		Self::read_str(&text)
	}

	/// Parses XHTML/HTML `bytes`, falling back to self-closing unclosed HTML
	/// void tags (`<br>`, `<hr>`, `<img>`, `<meta>`, `<link>`, …) if strict XML
	/// parsing fails.
	fn read_html(bytes: &[u8]) -> Result<Self, EpubError> {
		let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
		let text = String::from_utf8_lossy(bytes);
		match Self::read_str(&text) {
			Ok(tree) => Ok(tree),
			Err(first_err) => {
				let patched = self_close_void_tags(&text);
				Self::read_str(&patched).map_err(|_| first_err)
			},
		}
	}

	/// Parses XML string `text` into a [`Tree`].
	fn read_str(text: &str) -> Result<Self, EpubError> {
		let mut reader = Reader::from_str(text);
		let mut els: Vec<El> = Vec::new();
		let mut open: Vec<usize> = Vec::new();
		loop {
			let event = reader
				.read_event()
				.map_err(|error| EpubError::Xml(error.to_string()))?;
			let (start, empty) = match &event {
				Event::Start(start) => (start, false),
				Event::Empty(start) => (start, true),
				Event::End(_) => {
					open.pop();
					continue;
				},
				Event::Text(text) => {
					push_text(&mut els, &open, &text.xml10_content());
					continue;
				},
				Event::CData(text) => {
					push_text(&mut els, &open, &text.xml10_content());
					continue;
				},
				Event::GeneralRef(reference) => {
					match reference.resolve_char_ref() {
						Ok(Some(ch)) => {
							push_text(&mut els, &open, ch.encode_utf8(&mut [0; 4]));
						},
						Ok(None) => {
							let name = reference.xml10_content();
							if let Some(ch) = decode_named_entity(name.as_ref()) {
								push_text(&mut els, &open, ch.encode_utf8(&mut [0; 4]));
							} else {
								let literal = format!("&{name};");
								push_text(&mut els, &open, &literal);
							}
						},
						Err(_) => {},
					}
					continue;
				},
				Event::Eof => break,
				_ => continue,
			};
			if els.len() >= MAX_ELEMENTS || open.len() >= MAX_DEPTH {
				return Err(EpubError::Xml(stencil_i18n::tr!("data_docx.part_too_large").into_owned()));
			}
			let tag = Box::from(start.local_name().as_ref());
			let attrs = start
				.attributes()
				.flatten()
				.map(|attr| {
					let key = Box::from(attr.key.local_name().as_ref());
					let value = attr
						.normalized_value(XmlVersion::Implicit1_0)
						.unwrap_or_else(|_| Cow::Owned(decode_entities(attr.value.as_ref())));
					(key, Box::from(value.as_ref()))
				})
				.collect();
			let id = els.len();
			match open.last() {
				Some(&parent) => els[parent].kids.push(Kid::El(id)),
				None if id != 0 => continue,
				None => {},
			}
			els.push(El { tag, attrs, kids: Vec::new() });
			if !empty {
				open.push(id);
			}
		}
		if els.is_empty() {
			return Err(EpubError::Xml(stencil_i18n::tr!("data_docx.no_root").into_owned()));
		}
		Ok(Self { els })
	}

	/// Local tag name of element `el`.
	fn tag(&self, el: usize) -> &str {
		&self.els[el].tag
	}

	/// Attribute `name` of element `el` (ASCII case-insensitive).
	fn attr_ci(&self, el: usize, name: &str) -> Option<&str> {
		self.els[el]
			.attrs
			.iter()
			.find(|(key, _)| key.eq_ignore_ascii_case(name))
			.map(|(_, value)| &**value)
	}

	/// Child elements of `el`.
	fn children(&self, el: usize) -> impl DoubleEndedIterator<Item = usize> + '_ {
		self.els[el].kids.iter().filter_map(|kid| match kid {
			Kid::El(id) => Some(*id),
			Kid::Text(_) => None,
		})
	}

	/// First direct child element of `el` matching `tag` (ASCII
	/// case-insensitive).
	fn child_ci(&self, el: usize, tag: &str) -> Option<usize> {
		self
			.children(el)
			.find(|&kid| self.tag(kid).eq_ignore_ascii_case(tag))
	}

	/// First element at or below `el` matching `tag` (ASCII case-insensitive,
	/// depth first).
	fn find_ci(&self, el: usize, tag: &str) -> Option<usize> {
		let mut stack = vec![el];
		while let Some(curr) = stack.pop() {
			if self.tag(curr).eq_ignore_ascii_case(tag) {
				return Some(curr);
			}
			stack.extend(self.children(curr).rev());
		}
		None
	}

	/// All character data inside `el` and its descendants (skipping `<style>`
	/// and `<script>`).
	fn all_text(&self, el: usize) -> String {
		let mut out = String::new();
		let mut stack: Vec<&Kid> = self.els[el].kids.iter().rev().collect();
		while let Some(kid) = stack.pop() {
			match kid {
				Kid::Text(text) => out.push_str(text),
				Kid::El(child) => {
					if !is_skipped_tag(self.tag(*child)) {
						stack.extend(self.els[*child].kids.iter().rev());
					}
				},
			}
		}
		out
	}

	/// Whether `el` has no visible text or descendant images (an empty anchor).
	fn is_empty_anchor(&self, el: usize) -> bool {
		let mut stack = vec![el];
		while let Some(curr) = stack.pop() {
			for kid in &self.els[curr].kids {
				match kid {
					Kid::Text(text) if !text.trim().is_empty() => return false,
					Kid::Text(_) => {},
					Kid::El(child) => {
						if matches_tag(self.tag(*child), &["img", "image"]) {
							return false;
						}
						stack.push(*child);
					},
				}
			}
		}
		true
	}
}

/// Appends character data `text` to the innermost open element.
fn push_text(els: &mut [El], open: &[usize], text: &str) {
	let Some(&el) = open.last() else {
		return;
	};
	match els[el].kids.last_mut() {
		Some(Kid::Text(last)) => last.push_str(text),
		_ => els[el].kids.push(Kid::Text(text.to_owned())),
	}
}

/// Self-closes unclosed HTML void elements (`<br>`, `<hr>`, `<img>`, `<meta>`,
/// `<link>`, …) so sloppy HTML-in-EPUB chapters parse as XML.
fn self_close_void_tags(input: &str) -> String {
	let bytes = input.as_bytes();
	let mut out = String::with_capacity(input.len() + 32);
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] != b'<' {
			let next = bytes[i..]
				.iter()
				.position(|&b| b == b'<')
				.map_or(bytes.len(), |n| i + n);
			out.push_str(&input[i..next]);
			i = next;
			continue;
		}
		if input[i..].starts_with("<!--") {
			let end = input[i + 4..]
				.find("-->")
				.map_or(bytes.len(), |n| i + 4 + n + 3);
			out.push_str(&input[i..end]);
			i = end;
			continue;
		}
		if input[i..].starts_with("<![CDATA[") {
			let end = input[i + 9..]
				.find("]]>")
				.map_or(bytes.len(), |n| i + 9 + n + 3);
			out.push_str(&input[i..end]);
			i = end;
			continue;
		}
		if bytes
			.get(i + 1)
			.is_some_and(|&b| matches!(b, b'/' | b'!' | b'?'))
		{
			let end = scan_tag_end(bytes, i + 1);
			out.push_str(&input[i..end]);
			i = end;
			continue;
		}
		let name_start = i + 1;
		let mut name_end = name_start;
		while name_end < bytes.len()
			&& (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b':')
		{
			name_end += 1;
		}
		let tag_name = &input[name_start..name_end];
		let end = scan_tag_end(bytes, name_end);
		if is_void_tag(tag_name) && end > i + 1 && bytes[end - 1] == b'>' && bytes[end - 2] != b'/' {
			out.push_str(&input[i..end - 1]);
			out.push_str("/>");
		} else {
			out.push_str(&input[i..end]);
		}
		i = end;
	}
	out
}

/// Scans forward from `start` past the closing `>` of a tag, respecting single
/// and double quoted attribute values.
const fn scan_tag_end(bytes: &[u8], start: usize) -> usize {
	let mut i = start;
	let mut quote: u8 = 0;
	while i < bytes.len() {
		let b = bytes[i];
		if quote != 0 {
			if b == quote {
				quote = 0;
			}
		} else if b == b'"' || b == b'\'' {
			quote = b;
		} else if b == b'>' {
			return i + 1;
		}
		i += 1;
	}
	bytes.len()
}

/// Whether `tag` is an HTML void element that cannot have children.
fn is_void_tag(tag: &str) -> bool {
	matches_tag(tag, &[
		"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
		"source", "track", "wbr",
	])
}

// ------------------------------------------------------------ HTML entities

/// Decodes a named XML or HTML entity (without leading `&` or trailing `;`).
const fn decode_named_entity(name: &str) -> Option<char> {
	match name.as_bytes() {
		b"amp" => Some('&'),
		b"lt" => Some('<'),
		b"gt" => Some('>'),
		b"quot" => Some('"'),
		b"apos" => Some('\''),
		b"nbsp" => Some('\u{00a0}'),
		b"ndash" => Some('\u{2013}'),
		b"mdash" => Some('\u{2014}'),
		b"hellip" => Some('\u{2026}'),
		b"lsquo" => Some('\u{2018}'),
		b"rsquo" => Some('\u{2019}'),
		b"ldquo" => Some('\u{201c}'),
		b"rdquo" => Some('\u{201d}'),
		b"laquo" => Some('\u{00ab}'),
		b"raquo" => Some('\u{00bb}'),
		b"lsaquo" => Some('\u{2039}'),
		b"rsaquo" => Some('\u{203a}'),
		b"copy" => Some('\u{00a9}'),
		b"reg" => Some('\u{00ae}'),
		b"trade" => Some('\u{2122}'),
		b"sect" => Some('\u{00a7}'),
		b"para" => Some('\u{00b6}'),
		b"bull" => Some('\u{2022}'),
		b"middot" => Some('\u{00b7}'),
		b"deg" => Some('\u{00b0}'),
		b"plusmn" => Some('\u{00b1}'),
		b"times" => Some('\u{00d7}'),
		b"divide" => Some('\u{00f7}'),
		b"minus" => Some('\u{2212}'),
		b"ne" => Some('\u{2260}'),
		b"le" => Some('\u{2264}'),
		b"ge" => Some('\u{2265}'),
		b"infin" => Some('\u{221e}'),
		b"larr" => Some('\u{2190}'),
		b"uarr" => Some('\u{2191}'),
		b"rarr" => Some('\u{2192}'),
		b"darr" => Some('\u{2193}'),
		b"harr" => Some('\u{2194}'),
		b"ensp" => Some('\u{2002}'),
		b"emsp" => Some('\u{2003}'),
		b"thinsp" => Some('\u{2009}'),
		b"shy" => Some('\u{00ad}'),
		b"euro" => Some('\u{20ac}'),
		b"pound" => Some('\u{00a3}'),
		b"yen" => Some('\u{00a5}'),
		b"cent" => Some('\u{00a2}'),
		b"frac12" => Some('\u{00bd}'),
		b"frac14" => Some('\u{00bc}'),
		b"frac34" => Some('\u{00be}'),
		b"dagger" => Some('\u{2020}'),
		b"Dagger" => Some('\u{2021}'),
		b"permil" => Some('\u{2030}'),
		b"prime" => Some('\u{2032}'),
		b"Prime" => Some('\u{2033}'),
		_ => None,
	}
}

/// Decodes XML/HTML named and numeric character references in `input`.
fn decode_entities(input: &str) -> String {
	if !input.contains('&') {
		return input.to_owned();
	}
	let mut out = String::with_capacity(input.len());
	let mut rest = input;
	while let Some(amp) = rest.find('&') {
		out.push_str(&rest[..amp]);
		let after = &rest[amp + 1..];
		let Some(semi) = after.find(';') else {
			out.push('&');
			rest = after;
			continue;
		};
		let entity = &after[..semi];
		if semi <= 16
			&& let Some(ch) = decode_entity_ref(entity)
		{
			out.push(ch);
			rest = &after[semi + 1..];
		} else {
			out.push('&');
			rest = after;
		}
	}
	out.push_str(rest);
	out
}

/// Decodes one entity body (named or numeric `#...` / `#x...`).
fn decode_entity_ref(entity: &str) -> Option<char> {
	if let Some(num) = entity.strip_prefix('#') {
		let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
			u32::from_str_radix(hex, 16).ok()?
		} else {
			num.parse::<u32>().ok()?
		};
		return (code != 0).then(|| char::from_u32(code)).flatten();
	}
	decode_named_entity(entity)
}

// ------------------------------------------------------------ XHTML → Markdown

/// Cross-chapter state shared while converting spine documents.
#[derive(Debug, Default)]
struct DocState {
	/// First heading anchor slug emitted for each chapter path.
	chapter_first_anchor: HashMap<String, String>,
	/// `(chapter_path, element_id)` -> heading anchor slug.
	id_anchors:           HashMap<(String, String), String>,
	/// Referenced package image paths, deduplicated in order.
	pictures:             Vec<String>,
}

impl DocState {
	/// Merges an accepted chapter's anchors and pictures into the document
	/// state.
	fn merge(&mut self, other: Self) {
		for (k, v) in other.chapter_first_anchor {
			self.chapter_first_anchor.entry(k).or_insert(v);
		}
		for (k, v) in other.id_anchors {
			self.id_anchors.entry(k).or_insert(v);
		}
		for pic in other.pictures {
			if !self.pictures.contains(&pic) {
				self.pictures.push(pic);
			}
		}
	}
}

/// What block was emitted last in a [`ChapterWriter`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Last {
	/// Nothing written yet.
	#[default]
	None,
	/// A list item line.
	Item,
	/// Any other block.
	Block,
}

/// Converts one XHTML chapter [`Tree`] into Markdown while recording heading
/// anchors and referenced package media in [`DocState`].
struct ChapterWriter<'a> {
	/// Chapter element tree.
	tree:                &'a Tree,
	/// Normalized path of this chapter inside the ZIP.
	chapter_path:        &'a str,
	/// Directory of this chapter inside the ZIP.
	chapter_dir:         &'a str,
	/// Shared document state (anchors and media).
	state:               &'a mut DocState,
	/// Output Markdown buffer.
	out:                 String,
	/// Last block kind emitted.
	last:                Last,
	/// Element `id`s seen on enclosing containers or empty anchors awaiting the
	/// next heading.
	pending_ids:         Vec<String>,
	/// Most recent heading anchor emitted in this chapter.
	last_heading_anchor: Option<String>,
	/// Remaining Markdown byte budget for this writer.
	max_bytes:           usize,
	/// Set once the Markdown byte budget has been exceeded.
	overflowed:          bool,
}

impl<'a> ChapterWriter<'a> {
	/// Creates a writer for one spine chapter.
	const fn new(
		tree: &'a Tree,
		chapter_path: &'a str,
		chapter_dir: &'a str,
		state: &'a mut DocState,
		max_bytes: usize,
	) -> Self {
		Self {
			tree,
			chapter_path,
			chapter_dir,
			state,
			out: String::new(),
			last: Last::None,
			pending_ids: Vec::new(),
			last_heading_anchor: None,
			max_bytes,
			overflowed: false,
		}
	}

	/// Returns `true` if the Markdown byte budget has been exceeded.
	const fn check_budget(&mut self) -> bool {
		if self.out.len() > self.max_bytes {
			self.overflowed = true;
		}
		self.overflowed
	}

	/// Returns the chapter's Markdown buffer, or `None` if it exceeded its
	/// byte budget.
	fn finish(self) -> Option<String> {
		if self.overflowed || self.out.len() > self.max_bytes {
			None
		} else {
			Some(self.out)
		}
	}

	/// Emits a fallback `##` heading for a heading-less chapter referenced by
	/// the table of contents.
	fn emit_fallback_heading(&mut self, title: &str) {
		let trimmed = title.trim();
		if trimmed.is_empty() {
			return;
		}
		self.start(Last::Block);
		self.out.push_str("## ");
		escape(&mut self.out, trimmed, &mut false);
		let slug = heading_anchor(trimmed);
		self.record_heading_anchor(&slug, &[]);
	}

	/// Binds any remaining pending element `id`s at the end of a chapter to the
	/// chapter's last or first heading anchor.
	fn flush_pending_ids(&mut self) {
		let Some(anchor) = self.last_heading_anchor.clone().or_else(|| {
			self
				.state
				.chapter_first_anchor
				.get(self.chapter_path)
				.cloned()
		}) else {
			self.pending_ids.clear();
			return;
		};
		let pending = std::mem::take(&mut self.pending_ids);
		for id in pending {
			self.bind_id(&id, &anchor);
		}
	}

	/// Writes a block container (`body`, `div`, `section`, `li`, `blockquote`,
	/// …) by flushing adjacent inline runs as paragraphs and dispatching block
	/// children.
	fn write_container(&mut self, container: usize) {
		let mut inline = Inline::default();
		for kid in &self.tree.els[container].kids {
			if self.check_budget() {
				return;
			}
			match kid {
				Kid::Text(text) => {
					let normalized = collapse_ascii_ws(text);
					inline.text(&normalized, Fmt::default(), None);
				},
				Kid::El(child) => {
					let child = *child;
					let tag = self.tree.tag(child);
					if is_skipped_tag(tag) {
						continue;
					}
					if is_block_tag(tag) {
						self.flush_inline(&mut inline);
						self.write_block(child);
					} else {
						self.collect_inline(child, Fmt::default(), None, &mut inline);
					}
				},
			}
		}
		if self.check_budget() {
			return;
		}
		self.flush_inline(&mut inline);
	}

	/// Flushes accumulated inline content as a paragraph block if non-blank.
	fn flush_inline(&mut self, inline: &mut Inline) {
		if inline.is_blank() {
			inline.clear();
			return;
		}
		self.start(Last::Block);
		render(&mut self.out, inline, "\\\n", true, self.max_bytes);
		inline.clear();
	}

	/// Writes one block element.
	fn write_block(&mut self, el: usize) {
		let tag = self.tree.tag(el);
		if is_skipped_tag(tag) {
			return;
		}
		if let Some(level) = heading_level(tag) {
			self.write_heading(el, level);
			return;
		}
		match tag.to_ascii_lowercase().as_str() {
			"p" => {
				self.note_element_id(el, false);
				self.write_container(el);
			},
			"blockquote" => {
				self.note_element_id(el, false);
				self.write_blockquote(el);
			},
			"pre" => {
				self.note_element_id(el, false);
				self.write_pre(el);
			},
			"ul" => {
				self.note_element_id(el, false);
				self.write_list(el, false);
			},
			"ol" => {
				self.note_element_id(el, false);
				self.write_list(el, true);
			},
			"hr" => {
				self.start(Last::Block);
				self.out.push_str("---");
			},
			"table" => {
				self.note_element_id(el, false);
				self.write_table(el);
			},
			"svg" => {
				self.note_element_id(el, false);
				self.write_svg_images(el);
			},
			"dt" => {
				self.note_element_id(el, false);
				let mut inline = Inline::default();
				self.collect_inline(el, Fmt { bold: true, ..Fmt::default() }, None, &mut inline);
				self.flush_inline(&mut inline);
			},
			_ => {
				// Containers (`div`, `section`, `article`, `header`, `figure`, …):
				// keep their `id` pending so it binds to a child heading if one
				// follows.
				self.note_element_id(el, true);
				self.write_container(el);
			},
		}
	}

	/// Writes a heading (`h1`..`h6`) and binds its `id`s and any pending `id`s
	/// to its Markdown anchor slug.
	fn write_heading(&mut self, el: usize, level: u8) {
		let mut ids = Vec::new();
		collect_ids(self.tree, el, &mut ids);
		let mut inline = Inline::default();
		self.collect_inline_children(el, Fmt::default(), None, &mut inline);
		if inline.is_blank() {
			self.pending_ids.extend(ids);
			return;
		}
		let plain = inline.plain_text();
		let slug = heading_anchor(&plain);
		self.record_heading_anchor(&slug, &ids);

		self.start(Last::Block);
		let hashes = "#".repeat(usize::from(level.clamp(1, 6)));
		let _ = write!(self.out, "{hashes} ");
		render(&mut self.out, &inline, " ", false, self.max_bytes);
	}

	/// Records a heading anchor for the chapter and binds `ids` and pending
	/// `id`s to it.
	fn record_heading_anchor(&mut self, slug: &str, ids: &[String]) {
		self
			.state
			.chapter_first_anchor
			.entry(self.chapter_path.to_owned())
			.or_insert_with(|| slug.to_owned());
		let pending = std::mem::take(&mut self.pending_ids);
		for id in pending {
			self.bind_id(&id, slug);
		}
		for id in ids {
			self.bind_id(id, slug);
		}
		self.last_heading_anchor = Some(slug.to_owned());
	}

	/// Records `el`'s `id` attribute (pending if `prefer_pending` or no heading
	/// has been emitted yet).
	fn note_element_id(&mut self, el: usize, prefer_pending: bool) {
		let Some(id) = self.tree.attr_ci(el, "id") else {
			return;
		};
		if id.is_empty() {
			return;
		}
		if !prefer_pending && let Some(anchor) = self.last_heading_anchor.clone() {
			self.bind_id(id, &anchor);
		} else {
			self.pending_ids.push(id.to_owned());
		}
	}

	/// Maps `(chapter_path, id)` (and its lowercased key) to `slug`.
	fn bind_id(&mut self, id: &str, slug: &str) {
		let chapter = self.chapter_path.to_owned();
		self
			.state
			.id_anchors
			.entry((chapter.clone(), id.to_owned()))
			.or_insert_with(|| slug.to_owned());
		let lower = id.to_ascii_lowercase();
		if lower != id {
			self
				.state
				.id_anchors
				.entry((chapter, lower))
				.or_insert_with(|| slug.to_owned());
		}
	}

	/// Writes a `<blockquote>` by rendering its inner blocks and prefixing
	/// every line with `> `.
	fn write_blockquote(&mut self, el: usize) {
		if self.check_budget() {
			return;
		}
		let inner = self.render_sub_container(el);
		if self.overflowed || inner.is_empty() {
			return;
		}
		self.start(Last::Block);
		for (i, line) in inner.lines().enumerate() {
			if self.out.len().saturating_add(line.len()).saturating_add(3) > self.max_bytes {
				self.overflowed = true;
				return;
			}
			if i > 0 {
				self.out.push('\n');
			}
			if line.is_empty() {
				self.out.push('>');
			} else {
				self.out.push_str("> ");
				self.out.push_str(line);
			}
		}
	}

	/// Writes a `<pre>` block as a fenced Markdown code block.
	fn write_pre(&mut self, el: usize) {
		if self.check_budget() {
			return;
		}
		let lang = pre_language(self.tree, el).unwrap_or_default();
		let mut raw = String::new();
		collect_pre_text(self.tree, el, &mut raw);
		let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
		let body = normalized
			.strip_prefix('\n')
			.unwrap_or(&normalized)
			.trim_end_matches('\n');
		if body.trim().is_empty() {
			return;
		}
		let fence_len = max_backtick_run(body).max(2) + 1;
		let needed = body
			.len()
			.saturating_add(lang.len())
			.saturating_add(fence_len.saturating_mul(2))
			.saturating_add(4);
		if self.out.len().saturating_add(needed) > self.max_bytes {
			self.overflowed = true;
			return;
		}
		let fence = "`".repeat(fence_len);
		self.start(Last::Block);
		let _ = write!(self.out, "{fence}{lang}\n{body}\n{fence}");
	}

	/// Writes a `<ul>` or `<ol>` list, supporting arbitrary nesting.
	fn write_list(&mut self, list_el: usize, ordered: bool) {
		let mut number = if ordered {
			self
				.tree
				.attr_ci(list_el, "start")
				.and_then(|v| v.trim().parse::<u32>().ok())
				.unwrap_or(1)
		} else {
			0
		};
		let mut any = false;
		for child in self.tree.children(list_el) {
			if self.check_budget() {
				break;
			}
			if !self.tree.tag(child).eq_ignore_ascii_case("li") {
				continue;
			}
			self.note_element_id(child, false);
			let item_md = self.render_list_item(child);
			if self.overflowed {
				break;
			}
			if item_md.is_empty() {
				continue;
			}
			let marker = if ordered {
				let current = number;
				number = number.saturating_add(1);
				format!("{current}. ")
			} else {
				String::from("- ")
			};
			let indent = " ".repeat(marker.len());
			if any {
				self.out.push('\n');
			} else {
				self.start(Last::Block);
				any = true;
			}
			for (i, line) in item_md.lines().enumerate() {
				let extra = if i == 0 {
					marker.len().saturating_add(line.len())
				} else if line.is_empty() {
					1
				} else {
					indent.len().saturating_add(line.len()).saturating_add(1)
				};
				if self.out.len().saturating_add(extra) > self.max_bytes {
					self.overflowed = true;
					return;
				}
				if i == 0 {
					let _ = write!(self.out, "{marker}{line}");
				} else if line.is_empty() {
					self.out.push('\n');
				} else {
					let _ = write!(self.out, "\n{indent}{line}");
				}
			}
		}
		if any {
			self.last = Last::Item;
		}
	}

	/// Renders one `<li>` element's content so a nested list immediately after
	/// leading inline text stays tight.
	fn render_list_item(&mut self, li: usize) -> String {
		let mut sub = ChapterWriter {
			tree:                self.tree,
			chapter_path:        self.chapter_path,
			chapter_dir:         self.chapter_dir,
			state:               self.state,
			out:                 String::new(),
			last:                Last::None,
			pending_ids:         std::mem::take(&mut self.pending_ids),
			last_heading_anchor: self.last_heading_anchor.clone(),
			max_bytes:           self.max_bytes.saturating_sub(self.out.len()),
			overflowed:          self.overflowed,
		};
		let mut inline = Inline::default();
		for kid in &sub.tree.els[li].kids {
			if sub.check_budget() {
				break;
			}
			match kid {
				Kid::Text(text) => {
					let normalized = collapse_ascii_ws(text);
					inline.text(&normalized, Fmt::default(), None);
				},
				Kid::El(child) => {
					let child = *child;
					let tag = sub.tree.tag(child);
					if is_skipped_tag(tag) {
						continue;
					}
					if matches_tag(tag, &["ul", "ol"]) {
						if !inline.is_blank() {
							sub.start(Last::Item);
							render(&mut sub.out, &inline, "\\\n", true, sub.max_bytes);
							inline.clear();
						}
						// Tightly attach nested list directly under the item text.
						let before = sub.out.len();
						let prev_last = sub.last;
						if !sub.out.is_empty() {
							sub.out.push('\n');
							sub.last = Last::None;
						}
						sub.write_list(child, tag.eq_ignore_ascii_case("ol"));
						if sub.out.len() == before + 1 && sub.out.ends_with('\n') {
							sub.out.pop();
							sub.last = prev_last;
						}
					} else if is_block_tag(tag) {
						sub.flush_inline(&mut inline);
						sub.write_block(child);
					} else {
						sub.collect_inline(child, Fmt::default(), None, &mut inline);
					}
				},
			}
		}
		if !sub.check_budget() {
			sub.flush_inline(&mut inline);
		}
		self.pending_ids = sub.pending_ids;
		self.last_heading_anchor = sub.last_heading_anchor;
		self.overflowed |= sub.overflowed || sub.out.len() > sub.max_bytes;
		if self.overflowed {
			return String::new();
		}
		sub.out
	}

	/// Renders a container into an isolated Markdown string while sharing
	/// anchor/media state.
	fn render_sub_container(&mut self, el: usize) -> String {
		let mut sub = ChapterWriter {
			tree:                self.tree,
			chapter_path:        self.chapter_path,
			chapter_dir:         self.chapter_dir,
			state:               self.state,
			out:                 String::new(),
			last:                Last::None,
			pending_ids:         std::mem::take(&mut self.pending_ids),
			last_heading_anchor: self.last_heading_anchor.clone(),
			max_bytes:           self.max_bytes.saturating_sub(self.out.len()),
			overflowed:          self.overflowed,
		};
		sub.write_container(el);
		self.pending_ids = sub.pending_ids;
		self.last_heading_anchor = sub.last_heading_anchor;
		self.overflowed |= sub.overflowed || sub.out.len() > sub.max_bytes;
		if self.overflowed {
			return String::new();
		}
		sub.out
	}

	/// Writes an HTML `<table>` as a GitHub Flavored Markdown table.
	fn write_table(&mut self, tbl: usize) {
		if let Some(caption) = self.tree.child_ci(tbl, "caption") {
			let mut inline = Inline::default();
			self.collect_inline(caption, Fmt { italic: true, ..Fmt::default() }, None, &mut inline);
			self.flush_inline(&mut inline);
		}
		let tr_nodes = collect_table_rows(self.tree, tbl);
		let mut rows: Vec<Vec<String>> = Vec::new();
		let mut used = 0usize;
		for tr in tr_nodes {
			let mut row = Vec::new();
			for cell in self.tree.children(tr) {
				if !matches_tag(self.tree.tag(cell), &["th", "td"]) {
					continue;
				}
				let span = self
					.tree
					.attr_ci(cell, "colspan")
					.and_then(|v| v.trim().parse::<usize>().ok())
					.unwrap_or(1)
					.clamp(1, 64);
				let mut inline = Inline::default();
				self.collect_cell_inline(cell, &mut inline);
				let mut text = String::new();
				if !inline.is_blank() {
					render(&mut text, &inline, " ", false, self.max_bytes);
				}
				used = used.saturating_add(text.len()).saturating_add(span * 3);
				if self.out.len().saturating_add(used) > self.max_bytes {
					self.overflowed = true;
					return;
				}
				row.push(text);
				row.extend(std::iter::repeat_n(String::new(), span - 1));
			}
			if !row.is_empty() {
				rows.push(row);
			}
		}
		let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
		if columns == 0 {
			return;
		}
		// Every row is padded to the widest one, so a few wide cells can make
		// a small table huge.
		let needed = rows
			.len()
			.saturating_mul(columns.saturating_mul(3).saturating_add(2))
			.saturating_add(columns.saturating_mul(6).saturating_add(2))
			.saturating_add(used);
		if self.out.len().saturating_add(needed) > self.max_bytes {
			self.overflowed = true;
			return;
		}
		self.start(Last::Block);
		for (i, row) in rows.iter().enumerate() {
			if i > 0 {
				self.out.push('\n');
			}
			self.out.push('|');
			for col in 0..columns {
				let cell = row.get(col).map_or("", String::as_str);
				let _ = write!(self.out, " {cell} |");
			}
			if i == 0 {
				self.out.push_str("\n|");
				for _ in 0..columns {
					self.out.push_str(" --- |");
				}
			}
		}
	}

	/// Collects a table cell's text inline, joining block children with spaces.
	fn collect_cell_inline(&mut self, cell: usize, inline: &mut Inline) {
		for kid in &self.tree.els[cell].kids {
			match kid {
				Kid::Text(text) => {
					let normalized = collapse_ascii_ws(text);
					inline.text(&normalized, Fmt::default(), None);
				},
				Kid::El(child) => {
					let child = *child;
					let tag = self.tree.tag(child);
					if is_skipped_tag(tag) {
						continue;
					}
					if is_block_tag(tag) {
						if !inline.is_blank() {
							inline.text(" ", Fmt::default(), None);
						}
						self.collect_cell_inline(child, inline);
					} else {
						self.collect_inline(child, Fmt::default(), None, inline);
					}
				},
			}
		}
	}

	/// Extracts `<image>` elements inside an `<svg>` wrapper (common for EPUB
	/// cover pages).
	fn write_svg_images(&mut self, svg: usize) {
		let mut inline = Inline::default();
		self.collect_svg_images(svg, &mut inline);
		self.flush_inline(&mut inline);
	}

	/// Walks an `<svg>` subtree collecting `<image>` elements into `inline`.
	fn collect_svg_images(&mut self, svg: usize, inline: &mut Inline) {
		let mut stack: Vec<usize> = self.tree.children(svg).rev().collect();
		while let Some(el) = stack.pop() {
			if self.tree.tag(el).eq_ignore_ascii_case("image") {
				let href = self
					.tree
					.attr_ci(el, "href")
					.or_else(|| self.tree.attr_ci(el, "src"));
				let alt = self
					.tree
					.attr_ci(el, "alt")
					.or_else(|| self.tree.attr_ci(el, "title"))
					.unwrap_or_default();
				if let Some(href) = href {
					self.push_picture(href, alt, inline);
				}
			} else {
				stack.extend(self.tree.children(el).rev());
			}
		}
	}

	/// Collects inline content from element `el` into `inline`.
	fn collect_inline(&mut self, el: usize, mut fmt: Fmt, link: Option<&str>, inline: &mut Inline) {
		let tag = self.tree.tag(el);
		if is_skipped_tag(tag) {
			return;
		}
		if self.tree.is_empty_anchor(el) {
			self.note_element_id(el, true);
		}
		match tag.to_ascii_lowercase().as_str() {
			"br" => inline.pieces.push(Piece::Break),
			"img" => {
				if let Some(src) = self.tree.attr_ci(el, "src") {
					let alt = self
						.tree
						.attr_ci(el, "alt")
						.or_else(|| self.tree.attr_ci(el, "title"))
						.unwrap_or_default();
					self.push_picture(src, alt, inline);
				}
			},
			"image" => {
				if let Some(href) = self
					.tree
					.attr_ci(el, "href")
					.or_else(|| self.tree.attr_ci(el, "src"))
				{
					let alt = self
						.tree
						.attr_ci(el, "alt")
						.or_else(|| self.tree.attr_ci(el, "title"))
						.unwrap_or_default();
					self.push_picture(href, alt, inline);
				}
			},
			"svg" => self.collect_svg_images(el, inline),
			"strong" | "b" => {
				fmt.bold = true;
				self.collect_inline_children(el, fmt, link, inline);
			},
			"em" | "i" | "cite" | "var" => {
				fmt.italic = true;
				self.collect_inline_children(el, fmt, link, inline);
			},
			"del" | "s" | "strike" => {
				fmt.strike = true;
				self.collect_inline_children(el, fmt, link, inline);
			},
			"code" | "kbd" | "samp" | "tt" => {
				let raw = self.tree.all_text(el);
				let cleaned = clean_inline_code(&raw);
				if !cleaned.is_empty() {
					inline.code(&cleaned, link);
				}
			},
			"a" => {
				let resolved = self.tree.attr_ci(el, "href").and_then(format_inline_href);
				self.collect_inline_children(el, fmt, resolved.as_deref().or(link), inline);
			},
			_ => self.collect_inline_children(el, fmt, link, inline),
		}
	}

	/// Collects all children of `el` into `inline`.
	fn collect_inline_children(
		&mut self,
		el: usize,
		fmt: Fmt,
		link: Option<&str>,
		inline: &mut Inline,
	) {
		for kid in &self.tree.els[el].kids {
			match kid {
				Kid::Text(text) => {
					let normalized = collapse_ascii_ws(text);
					inline.text(&normalized, fmt, link);
				},
				Kid::El(child) => self.collect_inline(*child, fmt, link, inline),
			}
		}
	}

	/// Resolves an image `src` relative to the chapter directory, records it in
	/// `state.pictures` when internal, and pushes a [`Piece::Picture`].
	fn push_picture(&mut self, src: &str, alt: &str, inline: &mut Inline) {
		let trimmed = src.trim();
		if trimmed.is_empty() || trimmed.starts_with("data:") {
			return;
		}
		let resolved = if has_scheme(trimmed) {
			trimmed.to_owned()
		} else {
			let Some(path) = resolve_archive_path(self.chapter_dir, trimmed) else {
				return;
			};
			if !self.state.pictures.contains(&path) {
				self.state.pictures.push(path.clone());
			}
			path
		};
		inline
			.pieces
			.push(Piece::Picture { src: resolved, alt: clean_alt(alt) });
	}

	/// Writes block separation before a new block.
	fn start(&mut self, now: Last) {
		match (self.last, now) {
			(Last::None, _) => {},
			(Last::Item, Last::Item) => self.out.push('\n'),
			_ => self.out.push_str("\n\n"),
		}
		self.last = now;
	}
}

// ------------------------------------------------------------ tree helpers

/// Whether `tag` matches any lowercase name in `candidates` (ASCII
/// case-insensitive).
fn matches_tag(tag: &str, candidates: &[&str]) -> bool {
	candidates.iter().any(|c| tag.eq_ignore_ascii_case(c))
}

/// Whether `tag` is ignored during Markdown conversion.
fn is_skipped_tag(tag: &str) -> bool {
	matches_tag(tag, &["head", "style", "script", "noscript", "title", "meta", "link", "template"])
}

/// Whether `tag` starts a Markdown block.
fn is_block_tag(tag: &str) -> bool {
	matches_tag(tag, &[
		"h1",
		"h2",
		"h3",
		"h4",
		"h5",
		"h6",
		"p",
		"div",
		"section",
		"article",
		"main",
		"header",
		"footer",
		"aside",
		"figure",
		"figcaption",
		"nav",
		"blockquote",
		"pre",
		"ul",
		"ol",
		"li",
		"dl",
		"dt",
		"dd",
		"hr",
		"table",
		"svg",
		"address",
		"details",
		"summary",
		"center",
	])
}

/// Returns the 1-based heading level if `tag` is `h1`..`h6`.
const fn heading_level(tag: &str) -> Option<u8> {
	let bytes = tag.as_bytes();
	if bytes.len() == 2 && bytes[0].eq_ignore_ascii_case(&b'h') && matches!(bytes[1], b'1'..=b'6') {
		Some(bytes[1] - b'0')
	} else {
		None
	}
}

/// Whether `root` contains any non-empty `h1`..`h6` element.
fn has_non_empty_heading(tree: &Tree, root: usize) -> bool {
	let mut stack = vec![root];
	while let Some(el) = stack.pop() {
		let tag = tree.tag(el);
		if is_skipped_tag(tag) {
			continue;
		}
		if heading_level(tag).is_some() && !tree.all_text(el).trim().is_empty() {
			return true;
		}
		stack.extend(tree.children(el).rev());
	}
	false
}

/// Collects every non-empty `id` attribute at or beneath `root`.
fn collect_ids(tree: &Tree, root: usize, out: &mut Vec<String>) {
	let mut stack = vec![root];
	while let Some(el) = stack.pop() {
		if let Some(id) = tree.attr_ci(el, "id")
			&& !id.is_empty()
		{
			out.push(id.to_owned());
		}
		stack.extend(tree.children(el).rev());
	}
}

/// Collects `<tr>` elements belonging directly to `table` (descending through
/// `<thead>`, `<tbody>`, `<tfoot>`, but not into nested `<table>`s).
fn collect_table_rows(tree: &Tree, table: usize) -> Vec<usize> {
	let mut rows = Vec::new();
	for child in tree.children(table) {
		let tag = tree.tag(child);
		if tag.eq_ignore_ascii_case("tr") {
			rows.push(child);
		} else if matches_tag(tag, &["thead", "tbody", "tfoot"]) {
			for grand in tree.children(child) {
				if tree.tag(grand).eq_ignore_ascii_case("tr") {
					rows.push(grand);
				}
			}
		}
	}
	rows
}

/// Extracts a fenced code block language hint from `<pre>` or its child
/// `<code>` `class` attribute (e.g. `language-rust`, `lang-python`).
fn pre_language(tree: &Tree, pre: usize) -> Option<String> {
	let from_class = |el: usize| -> Option<String> {
		let class = tree.attr_ci(el, "class")?;
		for token in class.split_ascii_whitespace() {
			let rest = token
				.strip_prefix("language-")
				.or_else(|| token.strip_prefix("lang-"));
			if let Some(lang) = rest
				&& !lang.is_empty()
				&& lang
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'#'))
			{
				return Some(lang.to_ascii_lowercase());
			}
		}
		None
	};
	from_class(pre).or_else(|| tree.child_ci(pre, "code").and_then(from_class))
}

/// Collects exact text inside `<pre>`, preserving whitespace and turning `<br>`
/// into newlines.
fn collect_pre_text(tree: &Tree, el: usize, out: &mut String) {
	for kid in &tree.els[el].kids {
		match kid {
			Kid::Text(text) => out.push_str(text),
			Kid::El(child) => {
				let tag = tree.tag(*child);
				if is_skipped_tag(tag) {
					continue;
				}
				if tag.eq_ignore_ascii_case("br") {
					out.push('\n');
				} else {
					collect_pre_text(tree, *child, out);
				}
			},
		}
	}
}

/// Longest consecutive run of `` ` `` characters in `text`.
fn max_backtick_run(text: &str) -> usize {
	let mut best = 0;
	let mut run = 0;
	for b in text.bytes() {
		if b == b'`' {
			run += 1;
			best = best.max(run);
		} else {
			run = 0;
		}
	}
	best
}

// ------------------------------------------------------------ path helpers

/// Directory portion of a normalized archive path (`""` if at root).
fn dir_of(path: &str) -> &str {
	path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Whether space-separated `attr` contains `token` (ASCII case-insensitive).
fn has_token(attr: &str, token: &str) -> bool {
	attr
		.split_ascii_whitespace()
		.any(|t| t.eq_ignore_ascii_case(token))
}

/// Whether `url` starts with an ASCII URI scheme (`http:`, `https:`, `mailto:`,
/// …).
fn has_scheme(url: &str) -> bool {
	let Some((scheme, _)) = url.split_once(':') else {
		return false;
	};
	!scheme.is_empty()
		&& scheme.as_bytes()[0].is_ascii_alphabetic()
		&& scheme
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Resolves an archive-relative path `href` against `base_dir`, stripping any
/// `#fragment` and `?query`, percent-decoding, and normalizing via
/// [`normalize_path`]. Returns `None` for external URLs or paths climbing past
/// the archive root.
fn resolve_archive_path(base_dir: &str, href: &str) -> Option<String> {
	let trimmed = href.trim();
	if trimmed.is_empty() || has_scheme(trimmed) {
		return None;
	}
	let no_frag = trimmed.split_once('#').map_or(trimmed, |(p, _)| p);
	let no_query = no_frag.split_once('?').map_or(no_frag, |(p, _)| p);
	if no_query.is_empty() {
		return None;
	}
	let decoded = percent::decode_str_lossy(no_query);
	let normalized = if decoded.starts_with('/') || base_dir.is_empty() {
		normalize_path(&decoded)
	} else {
		normalize_path(&format!("{base_dir}/{decoded}"))
	};
	(!normalized.is_empty() && !normalized.starts_with("..")).then_some(normalized)
}

/// Resolves a TOC `href` (optional relative path + optional `#fragment`)
/// against `base_dir` and `current_doc_path`.
fn resolve_href(
	base_dir: &str,
	current_doc_path: &str,
	href: &str,
) -> Option<(String, Option<String>)> {
	let trimmed = href.trim();
	if trimmed.is_empty() || has_scheme(trimmed) {
		return None;
	}
	let (path_part, raw_frag) = match trimmed.split_once('#') {
		Some((p, f)) => (p, Some(f)),
		None => (trimmed, None),
	};
	let fragment = raw_frag
		.map(|f| percent::decode_str_lossy(f).into_owned())
		.filter(|f| !f.is_empty());
	let no_query = path_part.split_once('?').map_or(path_part, |(p, _)| p);
	let path = if no_query.is_empty() {
		current_doc_path.to_owned()
	} else {
		resolve_archive_path(base_dir, no_query)?
	};
	Some((path, fragment))
}

/// Formats an inline `<a href="...">` target for Markdown output.
fn format_inline_href(href: &str) -> Option<String> {
	let trimmed = href.trim();
	if trimmed.is_empty() || trimmed.starts_with("javascript:") {
		return None;
	}
	if has_scheme(trimmed) {
		return Some(trimmed.to_owned());
	}
	if let Some(frag) = trimmed.strip_prefix('#') {
		let slug = anchor::fragment(frag);
		return (!slug.is_empty()).then(|| format!("#{slug}"));
	}
	Some(trimmed.to_owned())
}

/// Collapses runs of ASCII whitespace into a single `' '` (preserving `\u{a0}`
/// from `&nbsp;`).
fn collapse_ascii_ws(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut in_ws = false;
	for ch in text.chars() {
		if ch.is_ascii_whitespace() {
			if !in_ws {
				out.push(' ');
				in_ws = true;
			}
		} else {
			out.push(ch);
			in_ws = false;
		}
	}
	out
}

/// Cleans inline `<code>` text so line feeds and tabs become spaces.
fn clean_inline_code(text: &str) -> String {
	text
		.chars()
		.map(|ch| {
			if matches!(ch, '\n' | '\r' | '\t') {
				' '
			} else {
				ch
			}
		})
		.collect()
}

/// Cleans image alt text by turning control characters into spaces and
/// trimming.
fn clean_alt(text: &str) -> String {
	let cleaned: String = text
		.chars()
		.map(|ch| if ch.is_control() { ' ' } else { ch })
		.collect();
	collapse_ascii_ws(&cleaned).trim().to_owned()
}

// ------------------------------------------------------------ inline Markdown

/// Inline character formatting flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Fmt {
	/// Bold (`<strong>`, `<b>`).
	bold:   bool,
	/// Italic (`<em>`, `<i>`).
	italic: bool,
	/// Strikethrough (`<del>`, `<s>`).
	strike: bool,
}

/// One piece of inline content within a paragraph, heading, or table cell.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
	/// Formatted prose text, optionally inside a link.
	Text {
		/// Unescaped text.
		text: String,
		/// Emphasis flags.
		fmt:  Fmt,
		/// Link table index.
		link: Option<usize>,
	},
	/// Inline code span (`<code>`), optionally inside a link.
	Code {
		/// Code span text.
		text: String,
		/// Link table index.
		link: Option<usize>,
	},
	/// Hard line break (`<br>`).
	Break,
	/// Embedded or linked picture (`<img>`, `<image>`).
	Picture {
		/// Package path or external URL.
		src: String,
		/// Alt text.
		alt: String,
	},
}

/// Accumulated inline content of one block.
#[derive(Debug, Default)]
struct Inline {
	/// Inline pieces in order.
	pieces: Vec<Piece>,
	/// Link destinations referenced by index.
	links:  Vec<String>,
}

impl Inline {
	/// Clears all accumulated pieces and links.
	fn clear(&mut self) {
		self.pieces.clear();
		self.links.clear();
	}

	/// Interns `url` in [`Self::links`].
	fn intern_link(&mut self, url: &str) -> usize {
		self.links.iter().position(|l| l == url).unwrap_or_else(|| {
			self.links.push(url.to_owned());
			self.links.len() - 1
		})
	}

	/// Appends prose `text` in `fmt`, optionally linked to `link`.
	fn text(&mut self, text: &str, fmt: Fmt, link: Option<&str>) {
		if text.is_empty() {
			return;
		}
		let link = link.map(|url| self.intern_link(url));
		if let Some(Piece::Text { text: last, fmt: f, link: l }) = self.pieces.last_mut()
			&& *f == fmt
			&& *l == link
		{
			if last.ends_with(' ') && text.starts_with(' ') {
				last.push_str(&text[1..]);
			} else {
				last.push_str(text);
			}
			return;
		}
		self
			.pieces
			.push(Piece::Text { text: text.to_owned(), fmt, link });
	}

	/// Appends an inline code span, optionally linked to `link`.
	fn code(&mut self, text: &str, link: Option<&str>) {
		if text.is_empty() {
			return;
		}
		let link = link.map(|url| self.intern_link(url));
		self
			.pieces
			.push(Piece::Code { text: text.to_owned(), link });
	}

	/// Whether the inline content has no visible text, code, or pictures.
	fn is_blank(&self) -> bool {
		self.pieces.iter().all(|piece| match piece {
			Piece::Text { text, .. } => text.trim().is_empty(),
			Piece::Code { text, .. } => text.trim().is_empty(),
			Piece::Break => true,
			Piece::Picture { .. } => false,
		})
	}

	/// Plain visible text for heading anchor slug calculation (matching
	/// `stencil_markdown::anchor::heading_slug`: text and code spans included,
	/// images omitted).
	fn plain_text(&self) -> String {
		let mut out = String::new();
		for piece in trim_pieces(&self.pieces) {
			match piece {
				Piece::Text { text, .. } | Piece::Code { text, .. } => out.push_str(&text),
				Piece::Break => out.push(' '),
				Piece::Picture { .. } => {},
			}
		}
		collapse_ascii_ws(&out)
			.trim_matches(|c: char| c.is_ascii_whitespace())
			.to_owned()
	}
}

/// Emphasis delimiters in nesting order.
const MARK_ORDER: [InlineMark; 3] = [InlineMark::Strike, InlineMark::Bold, InlineMark::Italic];

/// Tracks open emphasis delimiters and pending whitespace while rendering
/// [`Inline`] pieces into Markdown.
#[derive(Debug)]
struct Marks {
	/// Shared CommonMark flanking-aware delimiter stack.
	open:       InlineMarks,
	/// Pending space to emit outside closing delimiters before the next token.
	pending:    bool,
	/// Whether nothing has been emitted on the current line yet.
	line_start: bool,
}

impl Marks {
	/// Writes `text` in `fmt`, keeping emphasis delimiters tight against words.
	fn text(&mut self, out: &mut String, text: &str, fmt: Fmt) {
		let inner = text.trim_matches(|c: char| c.is_ascii_whitespace());
		if inner.is_empty() {
			self.pending |= !text.is_empty();
			return;
		}
		let needed: Vec<InlineMark> = [fmt.strike, fmt.bold, fmt.italic]
			.into_iter()
			.zip(MARK_ORDER)
			.filter_map(|(on, mark)| on.then_some(mark))
			.collect();
		self.open.close_unneeded(out, &needed);
		if (self.pending || text.starts_with(|c: char| c.is_ascii_whitespace())) && !self.line_start {
			out.push(' ');
		}
		self.pending = false;
		self.open.open_needed(out, &needed);
		let mut start = self.line_start && self.open.is_empty();
		escape(out, inner, &mut start);
		self.open.settle(out);
		self.line_start = false;
		self.pending = text.ends_with(|c: char| c.is_ascii_whitespace());
	}

	/// Closes all open emphasis delimiters.
	fn close(&mut self, out: &mut String) {
		self.open.close_all(out);
	}

	/// Settles closed emphasis delimiters against the text now in `out`.
	fn settle(&mut self, out: &mut String) {
		self.open.settle(out);
	}

	/// Emits a pending space if not at the start of a line.
	fn flush(&mut self, out: &mut String) {
		if self.pending && !self.line_start {
			out.push(' ');
		}
		self.pending = false;
	}
}

/// Renders `inline` as Markdown into `out`, stopping once `out` is longer than
/// `max`: a link broken by `<br>` or images repeats its target each time.
fn render(out: &mut String, inline: &Inline, brk: &str, block: bool, max: usize) {
	let mut marks =
		Marks { open: InlineMarks::default(), pending: false, line_start: block };
	let mut link: Option<usize> = None;
	for piece in trim_pieces(&inline.pieces) {
		if out.len() > max {
			return;
		}
		let next = match &piece {
			Piece::Text { link, .. } | Piece::Code { link, .. } => *link,
			Piece::Break | Piece::Picture { .. } => None,
		};
		if next != link {
			marks.close(out);
			if let Some(index) = link {
				let _ = write!(out, "]({})", destination(&inline.links[index]));
			}
			marks.flush(out);
			if next.is_some() {
				out.push('[');
				marks.line_start = false;
			}
			marks.settle(out);
			link = next;
		}
		match piece {
			Piece::Text { text, fmt, .. } => marks.text(out, &text, fmt),
			Piece::Code { text, .. } => {
				marks.close(out);
				marks.flush(out);
				write_code_span(out, &text);
				marks.settle(out);
				marks.line_start = false;
			},
			Piece::Break => {
				marks.close(out);
				out.push_str(brk);
				marks.settle(out);
				marks.pending = false;
				marks.line_start = true;
			},
			Piece::Picture { src, alt } => {
				marks.close(out);
				marks.flush(out);
				out.push_str("![");
				escape(out, &alt, &mut false);
				let _ = write!(out, "](<{src}>)");
				marks.settle(out);
				marks.line_start = false;
			},
		}
	}
	marks.close(out);
	if let Some(index) = link {
		let _ = write!(out, "]({})", destination(&inline.links[index]));
	}
	marks.settle(out);
}

/// Writes an inline CommonMark code span using a backtick fence longer than
/// any consecutive backtick run in `code`.
fn write_code_span(out: &mut String, code: &str) {
	let ticks = max_backtick_run(code) + 1;
	let fence = "`".repeat(ticks);
	let pad = code.starts_with('`')
		|| code.ends_with('`')
		|| (code.starts_with(' ') && code.ends_with(' ') && code.chars().any(|c| c != ' '));
	out.push_str(&fence);
	if pad {
		out.push(' ');
	}
	out.push_str(code);
	if pad {
		out.push(' ');
	}
	out.push_str(&fence);
}

/// Strips leading and trailing blank text and `<br>` pieces.
fn trim_pieces(pieces: &[Piece]) -> Vec<Piece> {
	let mut pieces = pieces.to_vec();
	let blank = |piece: &Piece| match piece {
		Piece::Break => true,
		Piece::Text { text, .. } => text
			.trim_matches(|c: char| c.is_ascii_whitespace())
			.is_empty(),
		Piece::Code { text, .. } => text.is_empty(),
		Piece::Picture { .. } => false,
	};
	while pieces.last().is_some_and(blank) {
		pieces.pop();
	}
	let lead = pieces.iter().take_while(|piece| blank(piece)).count();
	pieces.drain(..lead);
	if let Some(Piece::Text { text, .. }) = pieces.first_mut() {
		*text = text
			.trim_start_matches(|c: char| c.is_ascii_whitespace())
			.to_owned();
	}
	if let Some(Piece::Text { text, .. }) = pieces.last_mut() {
		*text = text
			.trim_end_matches(|c: char| c.is_ascii_whitespace())
			.to_owned();
	}
	pieces
}

/// Escapes Markdown syntax characters in `text`.
fn escape(out: &mut String, text: &str, line_start: &mut bool) {
	let mut number_end = None;
	for (at, ch) in text.char_indices() {
		if std::mem::take(line_start) {
			match ch {
				'#' | '-' | '+' | '=' => out.push('\\'),
				'0'..='9' => {
					let digits = text[at..]
						.find(|c: char| !c.is_ascii_digit())
						.map_or(text.len(), |n| at + n);
					if matches!(text[digits..].chars().next(), Some('.' | ')')) {
						number_end = Some(digits);
					}
				},
				_ => {},
			}
		}
		if number_end == Some(at)
			|| matches!(
				ch,
				'\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~' | '$' | '&' | '!'
			) {
			out.push('\\');
		}
		out.push(ch);
	}
}

/// Percent-encodes characters that cannot appear unescaped in a Markdown link
/// destination.
fn destination(url: &str) -> String {
	let mut out = String::with_capacity(url.len());
	for ch in url.chars() {
		match ch {
			' ' => out.push_str("%20"),
			'<' => out.push_str("%3C"),
			'>' => out.push_str("%3E"),
			'(' => out.push_str("%28"),
			')' => out.push_str("%29"),
			ch if ch.is_control() => {},
			ch => out.push(ch),
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use stencil_archive::zip::Builder;
	use stencil_markdown::{Block, Math, Options};

	use super::*;

	/// Standard `META-INF/container.xml` pointing to `opf_path`.
	fn container_xml(opf_path: &str) -> String {
		format!(
			r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="{opf_path}" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
		)
	}

	/// Collects every heading's `heading_slug` produced by
	/// `stencil_markdown::parse`.
	fn rendered_heading_anchors(markdown: &str) -> Vec<String> {
		let doc =
			stencil_markdown::parse(markdown, &Options { math: Math::Off, ..Options::default() });
		let mut out = Vec::new();
		fn walk(blocks: &[Block<'_>], out: &mut Vec<String>) {
			for block in blocks {
				match block {
					Block::Heading { content, .. } => out.push(anchor::heading_slug(content)),
					Block::Quote(inner)
					| Block::Callout { blocks: inner, .. }
					| Block::Details { blocks: inner, .. } => walk(inner, out),
					Block::Tabs(panes) | Block::Columns(panes) => {
						for pane in panes {
							walk(&pane.blocks, out);
						}
					},
					Block::List { items, .. } => {
						for item in items {
							walk(&item.blocks, out);
						}
					},
					_ => {},
				}
			}
		}
		walk(&doc.blocks, &mut out);
		out
	}

	#[test]
	fn epub2_ncx_spine_order_toc_and_media() {
		let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Tales of the Sea</dc:title>
    <dc:creator>Ada Lovelace</dc:creator>
  </metadata>
  <manifest>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    <item id="ch2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="pic" href="images/ship.png" media-type="image/png"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;

		let ncx = r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>Chapter 1: Departure</text></navLabel>
      <content src="text/ch1.xhtml"/>
      <navPoint id="np1_1" playOrder="2">
        <navLabel><text>The Harbor</text></navLabel>
        <content src="text/ch1.xhtml#harbor"/>
      </navPoint>
    </navPoint>
    <navPoint id="np2" playOrder="3">
      <navLabel><text>Chapter 2: Open Water</text></navLabel>
      <content src="text/ch2.xhtml"/>
    </navPoint>
  </navMap>
</ncx>"#;

		let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head>
    <title>Chapter 1</title>
    <style>body { color: red; }</style>
    <script>alert("no");</script>
  </head>
  <body>
    <h1>Chapter 1: Departure</h1>
    <p>Salt &amp; spray &mdash; &quot;all&nbsp;aboard&quot; &#169; &#x2026; &lt;ok&gt; &apos;now&apos;.</p>
    <h2 id="harbor">The Harbor</h2>
    <p><img src="../images/ship.png" alt="Tall Ship"/></p>
  </body>
</html>"#;

		let ch2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <body>
    <h1>Chapter 2: Open Water</h1>
    <p>Second chapter body.</p>
  </body>
</html>"#;

		let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
		let epub = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.deflated("META-INF/container.xml", container_xml("OEBPS/content.opf").as_bytes())
			.deflated("OEBPS/content.opf", opf.as_bytes())
			.deflated("OEBPS/toc.ncx", ncx.as_bytes())
			.deflated("OEBPS/text/ch1.xhtml", ch1.as_bytes())
			.deflated("OEBPS/text/ch2.xhtml", ch2.as_bytes())
			.stored("OEBPS/images/ship.png", png_bytes)
			.finish(b"");

		let doc = parse(&epub).expect("EPUB 2 parses");
		assert!(
			doc.markdown
				.starts_with("# Tales of the Sea\n\n*Ada Lovelace*")
		);
		assert!(!doc.markdown.contains("color: red"));
		assert!(!doc.markdown.contains("alert("));

		// Chapters appear in spine order (ch1 before ch2, opposite of manifest
		// order).
		let pos1 = doc
			.markdown
			.find("Chapter 1: Departure")
			.expect("chapter 1");
		let pos2 = doc
			.markdown
			.find("Chapter 2: Open Water")
			.expect("chapter 2");
		assert!(pos1 < pos2, "chapters must follow spine order");

		// HTML entities decoded.
		assert!(
			doc.markdown
				.contains("Salt \\& spray \u{2014} \"all\u{00a0}aboard\" \u{00a9} \u{2026}")
		);
		assert!(doc.markdown.contains("\\<ok\\> 'now'."));

		// Embedded image resolved relative to chapter path (`OEBPS/text` +
		// `../images/ship.png`).
		assert!(
			doc.markdown
				.contains("![Tall Ship](<OEBPS/images/ship.png>)")
		);
		assert_eq!(
			doc.media.get("OEBPS/images/ship.png").map(AsRef::as_ref),
			Some(png_bytes.as_slice())
		);

		// TOC entries match rendered Markdown heading anchors.
		assert_eq!(doc.toc, vec![
			TocEntry {
				title:  String::from("Chapter 1: Departure"),
				anchor: String::from("chapter-1-departure"),
				level:  1,
			},
			TocEntry {
				title:  String::from("The Harbor"),
				anchor: String::from("the-harbor"),
				level:  2,
			},
			TocEntry {
				title:  String::from("Chapter 2: Open Water"),
				anchor: String::from("chapter-2-open-water"),
				level:  1,
			},
		]);
		let anchors = rendered_heading_anchors(&doc.markdown);
		for entry in &doc.toc {
			assert!(
				anchors.contains(&entry.anchor),
				"TOC anchor {:?} missing from rendered headings {anchors:?}",
				entry.anchor
			);
		}
	}

	#[test]
	fn epub3_nav_and_xhtml_to_markdown() {
		let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Systems Field Guide</dc:title>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="chapters/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="chapters/ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="diag" href="media/diagram.png" media-type="image/png"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;

		let nav = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="toc">
      <ol>
        <li>
          <a href="chapters/ch1.xhtml">Overview</a>
          <ol>
            <li><a href="chapters/ch1.xhtml#deep-dive">Deep Dive</a></li>
          </ol>
        </li>
        <li><a href="chapters/ch2.xhtml">Appendix</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

		let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:xlink="http://www.w3.org/1999/xlink">
  <body>
    <h1>Overview</h1>
    <p>This is <strong>bold</strong>, <em>italic</em>, <code>inline_fn()</code>, <del>old</del> and <a href="https://example.com/guide">a link</a>.<br/>Next line.</p>
    <div>Standalone div paragraph with <b>b</b> and <i>i</i> and <s>s</s>.</div>
    <blockquote><p>Quoted wisdom.</p></blockquote>
    <pre><code class="language-rust">fn main() {
    println!("hi");
}</code></pre>
    <ul>
      <li>Alpha
        <ul>
          <li>Nested beta</li>
        </ul>
      </li>
      <li>Gamma</li>
    </ul>
    <ol start="3">
      <li>Third</li>
      <li>Fourth</li>
    </ol>
    <hr/>
    <section id="deep-dive">
      <h2>Deep Dive</h2>
      <table>
        <thead>
          <tr><th>Name</th><th>Value</th></tr>
        </thead>
        <tbody>
          <tr><td>Latency</td><td>12ms</td></tr>
        </tbody>
      </table>
      <svg xmlns="http://www.w3.org/2000/svg">
        <image xlink:href="../media/diagram.png" alt="Architecture"/>
      </svg>
    </section>
  </body>
</html>"#;

		// Chapter 2 intentionally has no heading so the importer emits a TOC
		// fallback heading for anchor navigation.
		let ch2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <body>
    <p>Appendix notes without a heading.</p>
  </body>
</html>"#;

		let png_bytes = b"\x89PNG\r\n\x1a\ndiagram-data";
		let epub = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.deflated("META-INF/container.xml", container_xml("EPUB/package.opf").as_bytes())
			.deflated("EPUB/package.opf", opf.as_bytes())
			.deflated("EPUB/nav.xhtml", nav.as_bytes())
			.deflated("EPUB/chapters/ch1.xhtml", ch1.as_bytes())
			.deflated("EPUB/chapters/ch2.xhtml", ch2.as_bytes())
			.stored("EPUB/media/diagram.png", png_bytes)
			.finish(b"");

		let doc = parse(&epub).expect("EPUB 3 parses");
		assert!(doc.markdown.contains("**bold**"));
		assert!(doc.markdown.contains("*italic*"));
		assert!(doc.markdown.contains("`inline_fn()`"));
		assert!(doc.markdown.contains("~~old~~"));
		assert!(doc.markdown.contains("[a link](https://example.com/guide)"));
		assert!(doc.markdown.contains("Next line."));
		assert!(
			doc.markdown
				.contains("Standalone div paragraph with **b** and *i* and ~~s~~.")
		);
		assert!(doc.markdown.contains("> Quoted wisdom."));
		assert!(
			doc.markdown
				.contains("```rust\nfn main() {\n    println!(\"hi\");\n}\n```")
		);
		assert!(doc.markdown.contains("- Alpha\n  - Nested beta\n- Gamma"));
		assert!(doc.markdown.contains("3. Third\n4. Fourth"));
		assert!(doc.markdown.contains("---"));
		assert!(
			doc.markdown
				.contains("| Name | Value |\n| --- | --- |\n| Latency | 12ms |")
		);
		assert!(
			doc.markdown
				.contains("![Architecture](<EPUB/media/diagram.png>)")
		);
		assert_eq!(
			doc.media.get("EPUB/media/diagram.png").map(AsRef::as_ref),
			Some(png_bytes.as_slice())
		);

		// Verify Markdown parses into the expected block kinds.
		let parsed =
			stencil_markdown::parse(&doc.markdown, &Options { math: Math::Off, ..Options::default() });
		assert!(parsed.blocks.iter().any(|b| matches!(b, Block::Quote(_))));
		assert!(
			parsed
				.blocks
				.iter()
				.any(|b| matches!(b, Block::Code { lang: "rust", .. }))
		);
		assert!(
			parsed
				.blocks
				.iter()
				.any(|b| matches!(b, Block::List { .. }))
		);
		assert!(
			parsed
				.blocks
				.iter()
				.any(|b| matches!(b, Block::Table { .. }))
		);
		assert!(parsed.blocks.iter().any(|b| matches!(b, Block::Rule)));

		// TOC entries (including section wrapper `#deep-dive` and heading-less
		// Appendix chapter) match rendered heading anchors.
		assert_eq!(doc.toc, vec![
			TocEntry { title: String::from("Overview"), anchor: String::from("overview"), level: 1 },
			TocEntry {
				title:  String::from("Deep Dive"),
				anchor: String::from("deep-dive"),
				level:  2,
			},
			TocEntry { title: String::from("Appendix"), anchor: String::from("appendix"), level: 1 },
		]);
		let anchors = rendered_heading_anchors(&doc.markdown);
		for entry in &doc.toc {
			assert!(
				anchors.contains(&entry.anchor),
				"TOC anchor {:?} missing from rendered headings {anchors:?}",
				entry.anchor
			);
		}
	}

	#[test]
	fn fallback_opf_and_unclosed_html_void_tags() {
		let opf = r#"<package version="2.0">
  <manifest>
    <item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="img" href="pic.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
		let ch1 = r#"<html><head><meta charset="utf-8"><link rel="stylesheet" href="a.css"></head>
<body><h1>Loose HTML</h1><p>Line one<br>Line two</p><hr><img src="pic.png" alt="Pic"></body></html>"#;
		let epub = Builder::new()
			.deflated("book.opf", opf.as_bytes())
			.deflated("ch1.xhtml", ch1.as_bytes())
			.stored("pic.png", b"\x89PNG\r\n\x1a\n")
			.finish(b"");

		let doc = parse(&epub).expect("fallback OPF + loose void tags parse");
		assert!(doc.markdown.contains("# Loose HTML"));
		assert!(doc.markdown.contains("Line one\\\nLine two"));
		assert!(doc.markdown.contains("---"));
		assert!(doc.markdown.contains("![Pic](<pic.png>)"));
		assert!(doc.media.contains_key("pic.png"));
	}

	#[test]
	fn corrupt_and_truncated_epubs_fail_cleanly() {
		assert!(parse(b"").is_err());
		assert!(parse(b"not a zip archive").is_err());
		assert!(parse(b"PK\x03\x04truncated").is_err());

		// Valid ZIP without OPF.
		let no_opf = Builder::new().stored("readme.txt", b"hello").finish(b"");
		assert!(matches!(parse(&no_opf), Err(EpubError::NoDocument)));

		// Valid ZIP with malformed OPF XML.
		let bad_opf = Builder::new()
			.stored("META-INF/container.xml", container_xml("content.opf").as_bytes())
			.stored("content.opf", b"<package><unclosed></package>")
			.finish(b"");
		assert!(matches!(parse(&bad_opf), Err(EpubError::Xml(_))));

		// Valid ZIP with empty spine.
		let empty_spine = Builder::new()
			.stored("content.opf", b"<package><manifest/><spine/></package>")
			.finish(b"");
		assert!(matches!(parse(&empty_spine), Err(EpubError::NoDocument)));

		// Truncated mid-ZIP.
		let full = Builder::new()
			.deflated("content.opf", b"<package><manifest><item id=\"c\" href=\"c.xhtml\"/></manifest><spine><itemref idref=\"c\"/></spine></package>")
			.deflated("c.xhtml", b"<html><body><p>hi</p></body></html>")
			.finish(b"");
		assert!(parse(&full[..full.len() / 2]).is_err());

		// Deeply nested chapter exceeding MAX_DEPTH fails cleanly without panic.
		let mut deep = String::from("<html><body>");
		for _ in 0..(MAX_DEPTH + 16) {
			deep.push_str("<div>");
		}
		deep.push_str("text");
		for _ in 0..(MAX_DEPTH + 16) {
			deep.push_str("</div>");
		}
		deep.push_str("</body></html>");
		let deep_epub = Builder::new()
			.stored("content.opf", b"<package><manifest><item id=\"c\" href=\"c.xhtml\"/></manifest><spine><itemref idref=\"c\"/></spine></package>")
			.deflated("c.xhtml", deep.as_bytes())
			.finish(b"");
		assert!(matches!(parse(&deep_epub), Err(EpubError::NoDocument)));
	}

	#[test]
	fn importer_registration_and_dispatch() {
		assert!((IMPORTER.matches)(Path::new("book.epub"), b"PK\x03\x04rest"));
		assert!(!(IMPORTER.matches)(Path::new("book.epub"), b"plain text"));

		let opf = r#"<package version="3.0"><manifest><item id="c1" href="c1.xhtml"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
		let ch1 = "<html><body><h1>Hello EPUB</h1><p>Body.</p></body></html>";
		let epub = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.deflated("content.opf", opf.as_bytes())
			.deflated("c1.xhtml", ch1.as_bytes())
			.finish(b"");

		assert!(crate::doc_import::matches(Path::new("novel.epub"), &epub));
		assert!(!crate::doc_import::matches(Path::new("novel.epub"), b"not zip"));
		let imported = crate::doc_import::import(Path::new("novel.epub"), &epub)
			.expect("doc_import dispatches epub");
		assert!(imported.markdown.contains("# Hello EPUB"));
		assert!(imported.markdown.contains("Body."));
	}

	#[test]
	fn cjk_punctuation_emphasis_folds_without_stray_delimiters() {
		use stencil_markdown::{Block, Inline, Options, markup};

		let opf = r#"<package version="3.0"><manifest><item id="c1" href="c1.xhtml"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
		let ch1 = "<html><body><p>请参见<strong>《用户协议》</strong>并确认</\
		           p><p>中<strong><em>《重点》</em></strong>文</p></body></html>";
		let epub = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.deflated("content.opf", opf.as_bytes())
			.deflated("c1.xhtml", ch1.as_bytes())
			.finish(b"");
		let md = parse(&epub).expect("epub parses").markdown;
		let doc = stencil_markdown::parse(&md, &Options::default());
		let fold_para = |idx: usize| -> Vec<Inline<'_>> {
			let Block::Paragraph(nodes) = &doc.blocks[idx] else {
				panic!("expected paragraph at {idx} in {md:?}");
			};
			markup::fold(nodes).unwrap_or_else(|| nodes.clone())
		};
		assert_eq!(
			fold_para(0),
			vec![
				Inline::Text("请参见".into()),
				Inline::Strong(vec![Inline::Text("《用户协议》".into())]),
				Inline::Text("并确认".into()),
			],
			"markdown was: {md:?}"
		);
		assert_eq!(
			fold_para(1),
			vec![
				Inline::Text("中".into()),
				Inline::Strong(vec![Inline::Em(vec![Inline::Text("《重点》".into())])]),
				Inline::Text("文".into()),
			],
			"markdown was: {md:?}"
		);
	}

	#[test]
	fn duplicate_spine_itemrefs_are_deduplicated() {
		let mut itemrefs = String::new();
		for _ in 0..100 {
			itemrefs.push_str(r#"<itemref idref="ch1"/>"#);
		}
		itemrefs.push_str(r#"<itemref idref="ch1_alias"/>"#);
		itemrefs.push_str(r#"<itemref idref="ch1_upper"/>"#);
		itemrefs.push_str(r#"<itemref idref="ch2"/>"#);

		let opf = format!(
			r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Dup Spine</dc:title>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1_alias" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1_upper" href="CH1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>{itemrefs}</spine>
</package>"#
		);

		let ch1 = "<html><body><p>ChapterOneMarker</p></body></html>";
		let ch2 = "<html><body><p>ChapterTwoMarker</p></body></html>";
		let container = container_xml("OEBPS/content.opf");

		let bytes = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.stored("META-INF/container.xml", container.as_bytes())
			.stored("OEBPS/content.opf", opf.as_bytes())
			.stored("OEBPS/ch1.xhtml", ch1.as_bytes())
			.stored("OEBPS/ch2.xhtml", ch2.as_bytes())
			.finish(b"");
		let doc = parse(&bytes).expect("parse epub");
		assert_eq!(doc.markdown.matches("ChapterOneMarker").count(), 1);
		assert_eq!(doc.markdown.matches("ChapterTwoMarker").count(), 1);
	}

	#[test]
	fn epub_chapter_and_markdown_budgets_truncate_and_error_cleanly() {
		let opf = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Budget Book</dc:title>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="img2" href="pic2.png" media-type="image/png"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;
		let nav = r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<body><nav epub:type="toc"><ol>
  <li><a href="ch1.xhtml">First</a></li>
  <li><a href="ch2.xhtml">Second</a></li>
</ol></nav></body></html>"#;
		let ch1 = "<html><body><h1>First</h1><p>Short chapter one.</p></body></html>";
		let ch2 = format!(
			"<html><body><h1>Second</h1><img src=\"pic2.png\"/><p>{}</p></body></html>",
			"x".repeat(400)
		);
		let container = container_xml("OEBPS/content.opf");
		let bytes = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.stored("META-INF/container.xml", container.as_bytes())
			.stored("OEBPS/content.opf", opf.as_bytes())
			.stored("OEBPS/nav.xhtml", nav.as_bytes())
			.stored("OEBPS/ch1.xhtml", ch1.as_bytes())
			.stored("OEBPS/ch2.xhtml", ch2.as_bytes())
			.stored("OEBPS/pic2.png", b"png-bytes")
			.finish(b"");

		// Chapter byte budget: keeps ch1, drops ch2 (and its TOC entry + image),
		// notes truncation.
		let doc = parse_with_budgets(&bytes, ch1.len() + 20, MAX_MARKDOWN_BYTES)
			.expect("partial import on chapter budget");
		assert!(doc.markdown.contains("Short chapter one."));
		assert!(!doc.markdown.contains("Second"));
		assert!(doc.markdown.contains("document truncated"));
		assert_eq!(doc.toc.len(), 1);
		assert_eq!(doc.toc[0].title, "First");
		assert!(doc.media.is_empty());

		// First chapter exceeding chapter byte budget returns TooLarge.
		assert!(matches!(
			parse_with_budgets(&bytes, 10, MAX_MARKDOWN_BYTES),
			Err(EpubError::TooLarge)
		));

		// Markdown budget: keeps ch1, drops ch2 (and its TOC entry + image),
		// notes truncation.
		let doc = parse_with_budgets(&bytes, MAX_TOTAL_CHAPTER_BYTES, 120)
			.expect("partial import on markdown budget");
		assert!(doc.markdown.contains("Short chapter one."));
		assert!(!doc.markdown.contains("Second"));
		assert!(doc.markdown.contains("document truncated"));
		assert_eq!(doc.toc.len(), 1);
		assert!(doc.media.is_empty());

		// First chapter exceeding Markdown budget returns TooLarge (never a
		// title-only Ok).
		assert!(matches!(
			parse_with_budgets(&bytes, MAX_TOTAL_CHAPTER_BYTES, 20),
			Err(EpubError::TooLarge)
		));

		// Deeply nested blockquotes around a multi-line <pre> stop promptly
		// inside ChapterWriter.
		let mut nested = String::from("<html><body>");
		for _ in 0..80 {
			nested.push_str("<blockquote>");
		}
		nested.push_str("<pre>");
		for _ in 0..500 {
			nested.push_str("a\n");
		}
		nested.push_str("</pre>");
		for _ in 0..80 {
			nested.push_str("</blockquote>");
		}
		nested.push_str("</body></html>");
		let bq_opf = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Nested Quotes</dc:title>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
		let bq_bytes = Builder::new()
			.stored("mimetype", b"application/epub+zip")
			.stored("META-INF/container.xml", container.as_bytes())
			.stored("OEBPS/content.opf", bq_opf.as_bytes())
			.stored("OEBPS/ch1.xhtml", nested.as_bytes())
			.finish(b"");
		assert!(matches!(
			parse_with_budgets(&bq_bytes, MAX_TOTAL_CHAPTER_BYTES, 4_096),
			Err(EpubError::TooLarge)
		));
	}
}
