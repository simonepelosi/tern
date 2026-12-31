//! `PowerPoint` presentations (`.pptx`, Office Open XML `PresentationML`),
//! parsed for the file view's read-only Slides mode ([`SlidesView`]).
//!
//! [`parse`] opens the package (a ZIP archive via [`stencil_archive::zip`])
//! under [`stencil_archive::Limits::DEFAULT`], reads `ppt/presentation.xml`,
//! its theme color scheme (`ppt/theme/theme1.xml`), each ordered slide
//! (`ppt/slides/slideN.xml`), embedded pictures (`ppt/media/*`) and speaker
//! notes (`ppt/notesSlides/notesSlideN.xml`), producing a [`Presentation`] that
//! [`SlidesView`] renders cleanly at relative percentage coordinates.

mod view;

use std::sync::Arc;

use quick_xml::{Reader, XmlVersion, events::Event};
use stencil_archive::{Limits, zip::Archive};
use stencil_color::{Rgb8, Rgba8, css as color_css};
use stencil_hash::HashMap;
use stencil_mesh::resolve;
pub use view::{SlidesHandle, SlidesView};

/// Most XML elements read from one part: past this the part is rejected.
const MAX_ELEMENTS: usize = 1_000_000;
/// Deepest XML element nesting read from one part.
const MAX_DEPTH: usize = 256;
/// Maximum slides read from one presentation.
const MAX_SLIDES: usize = 500;
/// Maximum drawable elements read per slide.
const MAX_ELEMENTS_PER_SLIDE: usize = 2_000;
/// Maximum nesting depth for grouped shapes (`p:grpSp`).
const MAX_GROUP_DEPTH: usize = 32;
/// Maximum rows read per table.
const MAX_TABLE_ROWS: usize = 500;
/// Maximum columns read per table.
const MAX_TABLE_COLS: usize = 100;

/// English Metric Units per point (`914_400 EMU = 1 inch = 72 pt`).
const EMU_PER_PT: f64 = 12_700.0;
/// Default widescreen 16:9 slide width in points (`13.333 in`).
const DEFAULT_WIDTH_PT: f32 = 960.0;
/// Default widescreen 16:9 slide height in points (`7.5 in`).
const DEFAULT_HEIGHT_PT: f32 = 540.0;
/// Minimum allowed slide dimension in points.
const MIN_DIM_PT: f32 = 100.0;
/// Maximum allowed slide dimension in points.
const MAX_DIM_PT: f32 = 10_000.0;
/// Default line stroke width in points (`1 pt`).
const DEFAULT_STROKE_PT: f32 = 1.0;

/// Relationship type suffix for the main presentation part.
const OFFICE_DOCUMENT: &str = "/officeDocument";
/// Relationship type suffix for a theme part.
const THEME_REL: &str = "/theme";
/// Relationship type suffix for a slide master part.
const SLIDE_MASTER_REL: &str = "/slideMaster";
/// Relationship type suffix of a slide's layout.
const SLIDE_LAYOUT_REL: &str = "/slideLayout";
/// Relationship type suffix for a speaker notes slide part.
const NOTES_SLIDE_REL: &str = "/notesSlide";

/// A parsed `PowerPoint` presentation (`.pptx`).
#[derive(Clone, Debug)]
pub struct Presentation {
	/// Slide canvas width in points (`960.0` default for 16:9).
	pub width_pt:  f32,
	/// Slide canvas height in points (`540.0` default for 16:9).
	pub height_pt: f32,
	/// Ordered slides in the deck.
	pub slides:    Vec<Slide>,
	/// Embedded picture bytes keyed by their normalized package path.
	pub media:     HashMap<String, Arc<[u8]>>,
}

impl Default for Presentation {
	fn default() -> Self {
		Self {
			width_pt:  DEFAULT_WIDTH_PT,
			height_pt: DEFAULT_HEIGHT_PT,
			slides:    Vec::new(),
			media:     HashMap::default(),
		}
	}
}

/// One slide of a [`Presentation`].
#[derive(Clone, Debug, Default)]
pub struct Slide {
	/// Zero-based slide index.
	pub index:      usize,
	/// Display title derived from the title placeholder or first text run.
	pub title:      String,
	/// Solid slide background color, when explicitly specified.
	pub background: Option<Rgba8>,
	/// Drawable shapes, text frames, pictures and tables in paint order.
	pub elements:   Vec<SlideElement>,
	/// Speaker notes paragraphs for this slide.
	pub notes:      Vec<String>,
}

/// Bounds of an element on the slide canvas in percentage coordinates
/// (`0.0..=100.0`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoxPct {
	/// Left offset as percentage of slide width.
	pub x: f32,
	/// Top offset as percentage of slide height.
	pub y: f32,
	/// Width as percentage of slide width.
	pub w: f32,
	/// Height as percentage of slide height.
	pub h: f32,
}

impl BoxPct {
	/// Whether `other` lies within these bounds, give or take rounding.
	fn contains(self, other: Self) -> bool {
		const SLACK: f32 = 0.1;
		other.x >= self.x - SLACK
			&& other.y >= self.y - SLACK
			&& other.x + other.w <= self.x + self.w + SLACK
			&& other.y + other.h <= self.y + self.h + SLACK
	}
}

/// One drawable element on a [`Slide`].
#[derive(Clone, Debug)]
pub enum SlideElement {
	/// A shape or text frame (`p:sp` / `p:cxnSp`).
	Shape(ShapeElement),
	/// An embedded picture (`p:pic`).
	Picture(PictureElement),
	/// A table (`p:graphicFrame` containing `a:tbl`).
	Table(TableElement),
}

/// Preset geometry kind of a [`ShapeElement`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShapeKind {
	/// Standard rectangle (also used for plain text boxes).
	#[default]
	Rect,
	/// Rounded rectangle (`roundRect`).
	RoundRect,
	/// Ellipse or circle (`ellipse`).
	Ellipse,
	/// Isosceles or right triangle (`triangle`, `rtTriangle`).
	Triangle,
	/// Straight line or connector (`line`, `straightConnector1`, …).
	Line,
	/// Right-pointing block arrow (`rightArrow`).
	RightArrow,
	/// Left-pointing block arrow (`leftArrow`).
	LeftArrow,
	/// Up-pointing block arrow (`upArrow`).
	UpArrow,
	/// Down-pointing block arrow (`downArrow`).
	DownArrow,
	/// Diamond / rhombus (`diamond`).
	Diamond,
	/// Pentagon (`pentagon`, `homePlate`).
	Pentagon,
	/// Hexagon (`hexagon`).
	Hexagon,
	/// Multi-point star (`star4`, `star5`, …).
	Star,
}

/// Stroke styling of a shape (`a:ln`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stroke {
	/// Stroke color.
	pub color:    Rgba8,
	/// Stroke width in points.
	pub width_pt: f32,
}

/// Vertical alignment of text inside a shape (`a:bodyPr anchor`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VerticalAlign {
	/// Top-aligned (`t`).
	#[default]
	Top,
	/// Vertically centered (`ctr`).
	Middle,
	/// Bottom-aligned (`b`).
	Bottom,
}

/// Horizontal alignment of a paragraph (`a:pPr algn`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextAlign {
	/// Left-aligned (`l`).
	#[default]
	Left,
	/// Centered (`ctr`).
	Center,
	/// Right-aligned (`r`).
	Right,
	/// Justified (`just`).
	Justify,
}

/// Bullet or numbering prefix on a [`Paragraph`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bullet {
	/// Literal bullet character (for example `"•"`).
	Char(String),
	/// Auto-numbered item (1-based number).
	Number(usize),
}

/// One paragraph of text inside a shape or table cell (`a:p`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Paragraph {
	/// Styled text runs in order.
	pub runs:   Vec<TextRun>,
	/// Paragraph horizontal alignment.
	pub align:  TextAlign,
	/// Nesting / indentation level (`0..=8`).
	pub level:  u8,
	/// Optional bullet or number marker.
	pub bullet: Option<Bullet>,
	/// Font size in points of a paragraph without runs, when explicitly set.
	pub end_pt: Option<f32>,
}

impl Paragraph {
	/// Concatenated plain text of all runs in this paragraph.
	pub fn plain_text(&self) -> String {
		let mut out = String::new();
		for run in &self.runs {
			out.push_str(&run.text);
		}
		out
	}
}

/// One styled run of text (`a:r`, `a:fld` or `a:br`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextRun {
	/// Text content (`"\n"` for explicit line breaks).
	pub text:         String,
	/// Bold weight.
	pub bold:         bool,
	/// Italic style.
	pub italic:       bool,
	/// Underlined decoration.
	pub underline:    bool,
	/// Strikethrough decoration.
	pub strike:       bool,
	/// Font size in points, when explicitly set.
	pub font_size_pt: Option<f32>,
	/// Foreground text color, when explicitly set.
	pub color:        Option<Rgba8>,
}

/// A shape or text frame on a slide.
#[derive(Clone, Debug, Default)]
pub struct ShapeElement {
	/// Bounds in slide percentages.
	pub bounds:   BoxPct,
	/// Preset shape geometry.
	pub kind:     ShapeKind,
	/// Solid fill color, if any.
	pub fill:     Option<Rgba8>,
	/// Border / outline stroke, if any.
	pub stroke:   Option<Stroke>,
	/// Text paragraphs contained in the shape.
	pub text:     Vec<Paragraph>,
	/// Vertical text anchor.
	pub v_align:  VerticalAlign,
	/// Whether this shape is a title placeholder.
	pub is_title: bool,
	/// Horizontal flip flag from `a:xfrm`.
	pub flip_h:   bool,
	/// Vertical flip flag from `a:xfrm`.
	pub flip_v:   bool,
}

/// An embedded picture on a slide (`p:pic`).
#[derive(Clone, Debug, Default)]
pub struct PictureElement {
	/// Bounds in slide percentages.
	pub bounds: BoxPct,
	/// Normalized package path of the image in [`Presentation::media`].
	pub src:    String,
	/// Accessible alt text or shape name.
	pub alt:    String,
}

/// A table on a slide (`a:tbl`).
#[derive(Clone, Debug, Default)]
pub struct TableElement {
	/// Bounds in slide percentages.
	pub bounds:     BoxPct,
	/// Relative column widths (from `a:tblGrid/a:gridCol`).
	pub col_widths: Vec<f32>,
	/// Table rows in order.
	pub rows:       Vec<TableRow>,
}

/// One row of a [`TableElement`] (`a:tr`).
#[derive(Clone, Debug, Default)]
pub struct TableRow {
	/// Least height in slide points (`h`, else an even share of the frame).
	pub height_pt: f32,
	/// Cells in column order.
	pub cells:     Vec<TableCell>,
}

/// One cell of a [`TableRow`] (`a:tc`).
#[derive(Clone, Debug, Default)]
pub struct TableCell {
	/// Cell text paragraphs.
	pub paragraphs: Vec<Paragraph>,
	/// Solid cell background fill, if any.
	pub fill:       Option<Rgba8>,
	/// Space around the text in slide points: top, right, bottom, left.
	pub margins_pt: [f32; 4],
	/// Horizontal span across columns (minimum 1).
	pub grid_span:  usize,
	/// Whether this cell is merged horizontally into a preceding cell.
	pub h_merge:    bool,
	/// Whether this cell is merged vertically into an upper cell.
	pub v_merge:    bool,
}

/// Why a presentation could not be parsed.
#[derive(Debug, thiserror::Error)]
pub enum SlidesError {
	/// The file is not a valid ZIP archive, or an entry exceeded limits.
	#[error("{0}")]
	Package(#[from] stencil_archive::Error),
	/// The package contains no presentation part (`ppt/presentation.xml`).
	#[error("{}", stencil_i18n::tr!("data_slides.no_presentation"))]
	NoPresentation,
	/// A part's XML is malformed, non-UTF-8 or exceeds element/depth caps.
	#[error("{}", stencil_i18n::tr!("data_slides.malformed_xml", detail = .0.as_str()))]
	Xml(String),
}

/// Parses a `PowerPoint` presentation (`.pptx`) from raw bytes.
///
/// # Errors
///
/// Returns [`SlidesError`] when the input is not a valid ZIP package, lacks a
/// presentation part, or contains malformed/oversized XML. Missing theme,
/// notes or media parts degrade gracefully without failing the deck.
pub fn parse(bytes: &[u8]) -> Result<Presentation, SlidesError> {
	let _span = tracing::debug_span!("pptx_parse", bytes = bytes.len()).entered();
	let archive = Archive::open_with_limits(bytes, Limits::DEFAULT)?;
	let main = main_part(&archive);
	let entry = archive.find(&main).ok_or(SlidesError::NoPresentation)?;
	let main_bytes = archive.read_with_limits(entry, Limits::DEFAULT)?;
	let pres_tree = Tree::read(&main_bytes)?;
	let pres_dir = main.rsplit_once('/').map_or("", |(dir, _)| dir);
	let pres_rels = Rels::read(&archive, &main);

	let (width_emu, height_emu, width_pt, height_pt) = read_slide_size(&pres_tree);
	let theme = load_theme(&archive, &pres_rels, pres_dir);
	let slide_paths = collect_slide_paths(&archive, &pres_tree, &pres_rels, pres_dir);

	let mut slides = Vec::with_capacity(slide_paths.len());
	let mut media_paths: Vec<String> = Vec::new();
	let mut layout_backgrounds = HashMap::default();
	let canvas = Canvas { width_emu, height_emu };

	for (index, slide_path) in slide_paths.into_iter().take(MAX_SLIDES).enumerate() {
		let Some(slide_tree) = part(&archive, &slide_path) else {
			continue;
		};
		let slide_dir = slide_path.rsplit_once('/').map_or("", |(dir, _)| dir);
		let slide_rels = Rels::read(&archive, &slide_path);
		let slide = parse_slide(
			&archive,
			index,
			&slide_tree,
			&slide_rels,
			slide_dir,
			&theme,
			canvas,
			&mut media_paths,
			&mut layout_backgrounds,
		);
		slides.push(slide);
	}

	let mut media = HashMap::default();
	for src in media_paths {
		if media.contains_key(&src) {
			continue;
		}
		if let Some(entry) = archive.find(&src) {
			match archive.read_with_limits(entry, Limits::DEFAULT) {
				Ok(data) => {
					media.insert(src, Arc::<[u8]>::from(data.as_ref()));
				},
				Err(error) => {
					tracing::debug!(%src, %error, "cannot read presentation media");
				},
			}
		}
	}

	Ok(Presentation { width_pt, height_pt, slides, media })
}

// ------------------------------------------------------------ package parts

/// Main presentation part path from `_rels/.rels`, else `ppt/presentation.xml`.
fn main_part(archive: &Archive<'_>) -> String {
	part(archive, "_rels/.rels")
		.and_then(|tree| {
			tree.children(0).find_map(|el| {
				let ty = tree.attr(el, "Type")?;
				let target = tree.attr(el, "Target")?;
				ty.ends_with(OFFICE_DOCUMENT)
					.then(|| resolve("", target.trim_start_matches('/')))
			})
		})
		.unwrap_or_else(|| String::from("ppt/presentation.xml"))
}

/// Reads and parses XML part `path` under [`Limits::DEFAULT`].
fn part(archive: &Archive<'_>, path: &str) -> Option<Tree> {
	let entry = archive.find(path)?;
	let read = archive
		.read_with_limits(entry, Limits::DEFAULT)
		.map_err(SlidesError::from)
		.and_then(|bytes| Tree::read(&bytes));
	match read {
		Ok(tree) => Some(tree),
		Err(error) => {
			tracing::debug!(path, %error, "cannot read presentation part");
			None
		},
	}
}

/// Reads `p:sldSz` dimensions, falling back to 16:9 (`960 × 540` pt).
fn read_slide_size(tree: &Tree) -> (f64, f64, f32, f32) {
	let default_w_emu = f64::from(DEFAULT_WIDTH_PT) * EMU_PER_PT;
	let default_h_emu = f64::from(DEFAULT_HEIGHT_PT) * EMU_PER_PT;
	let Some(sz) = tree.find(0, "sldSz") else {
		return (default_w_emu, default_h_emu, DEFAULT_WIDTH_PT, DEFAULT_HEIGHT_PT);
	};
	let cx = tree
		.attr(sz, "cx")
		.and_then(|v| v.parse::<f64>().ok())
		.filter(|&v| v.is_finite() && v > 0.0);
	let cy = tree
		.attr(sz, "cy")
		.and_then(|v| v.parse::<f64>().ok())
		.filter(|&v| v.is_finite() && v > 0.0);
	match (cx, cy) {
		(Some(w_emu), Some(h_emu)) => {
			let w_pt = (w_emu / EMU_PER_PT) as f32;
			let h_pt = (h_emu / EMU_PER_PT) as f32;
			if (MIN_DIM_PT..=MAX_DIM_PT).contains(&w_pt) && (MIN_DIM_PT..=MAX_DIM_PT).contains(&h_pt) {
				(w_emu, h_emu, w_pt, h_pt)
			} else {
				(default_w_emu, default_h_emu, DEFAULT_WIDTH_PT, DEFAULT_HEIGHT_PT)
			}
		},
		_ => (default_w_emu, default_h_emu, DEFAULT_WIDTH_PT, DEFAULT_HEIGHT_PT),
	}
}

/// Collects ordered slide paths from `p:sldIdLst`, falling back to scanning
/// `ppt/slides/slide*.xml` sorted numerically.
fn collect_slide_paths(
	archive: &Archive<'_>,
	tree: &Tree,
	rels: &Rels,
	pres_dir: &str,
) -> Vec<String> {
	let mut paths = Vec::new();
	if let Some(list) = tree.find(0, "sldIdLst") {
		for kid in tree.children(list) {
			if tree.tag(kid) != "sldId" {
				continue;
			}
			let Some(rid) = tree.attr(kid, "id") else {
				continue;
			};
			if let Some(path) = rels.path(rid, pres_dir) {
				paths.push(path);
			}
			if paths.len() >= MAX_SLIDES {
				break;
			}
		}
	}
	if !paths.is_empty() {
		return paths;
	}
	// Fallback: discover `ppt/slides/slideN.xml` entries sorted by number.
	let mut discovered: Vec<(usize, String)> = archive
		.entries()
		.iter()
		.filter_map(|entry| {
			let lower = entry.name.to_ascii_lowercase();
			let rest = lower.strip_prefix("ppt/slides/slide")?;
			let num_str = rest.strip_suffix(".xml")?;
			let num = num_str.parse::<usize>().ok()?;
			Some((num, entry.name.clone()))
		})
		.collect();
	discovered.sort_by_key(|(num, _)| *num);
	discovered
		.into_iter()
		.take(MAX_SLIDES)
		.map(|(_, name)| name)
		.collect()
}

// ------------------------------------------------------------ theme colors

/// Resolved theme color scheme (`a:clrScheme`).
#[derive(Debug)]
struct Theme {
	/// Named scheme colors (`dk1`, `lt1`, `accent1`, …).
	colors: HashMap<String, Rgba8>,
}

impl Default for Theme {
	fn default() -> Self {
		let mut colors = HashMap::default();
		// Standard Office default theme palette fallback.
		let defaults = [
			("dk1", 0x00_00_00),
			("lt1", 0xff_ff_ff),
			("dk2", 0x44_54_6a),
			("lt2", 0xe7_e6_e6),
			("accent1", 0x44_72_c4),
			("accent2", 0xed_7d_31),
			("accent3", 0xa5_a5_a5),
			("accent4", 0xff_c0_00),
			("accent5", 0x5b_9b_d5),
			("accent6", 0x70_ad_47),
			("hlink", 0x05_63_c1),
			("folHlink", 0x95_4f_72),
		];
		for (name, rgb) in defaults {
			colors.insert(name.to_owned(), Rgb8::from_u32(rgb).opaque());
		}
		Self { colors }
	}
}

impl Theme {
	/// Looks up a `DrawingML` scheme color name (including `tx1`/`bg1` aliases).
	fn get(&self, name: &str) -> Option<Rgba8> {
		let canonical = match name {
			"tx1" => "dk1",
			"bg1" => "lt1",
			"tx2" => "dk2",
			"bg2" => "lt2",
			other => other,
		};
		self.colors.get(canonical).copied()
	}
}

/// Loads `ppt/theme/theme1.xml` (or the theme referenced by presentation /
/// slideMaster rels) into a [`Theme`].
fn load_theme(archive: &Archive<'_>, pres_rels: &Rels, pres_dir: &str) -> Theme {
	let mut theme = Theme::default();
	let theme_path = pres_rels
		.first_of(THEME_REL, pres_dir)
		.or_else(|| {
			let master = pres_rels.first_of(SLIDE_MASTER_REL, pres_dir)?;
			let master_dir = master.rsplit_once('/').map_or("", |(d, _)| d);
			let master_rels = Rels::read(archive, &master);
			master_rels.first_of(THEME_REL, master_dir)
		})
		.unwrap_or_else(|| String::from("ppt/theme/theme1.xml"));
	let Some(tree) = part(archive, &theme_path) else {
		return theme;
	};
	let Some(scheme) = tree.find(0, "clrScheme") else {
		return theme;
	};
	for entry in tree.children(scheme) {
		let name = tree.tag(entry);
		if let Some(color) = parse_color_child(&tree, entry, &theme) {
			theme.colors.insert(name.to_owned(), color);
		}
	}
	theme
}

// ------------------------------------------------------------ color helpers

/// Resolves a `DrawingML` color child (`srgbClr`, `schemeClr`, `sysClr`,
/// `prstClr`) inside container `el` (such as `a:solidFill` or `a:clrScheme`
/// slot), applying alpha/tint/shade/lumMod/lumOff modifiers.
fn parse_color_child(tree: &Tree, el: usize, theme: &Theme) -> Option<Rgba8> {
	for kid in tree.children(el) {
		let base = match tree.tag(kid) {
			"srgbClr" => tree.attr(kid, "val").and_then(Rgba8::parse_hex),
			"schemeClr" => tree.attr(kid, "val").and_then(|v| theme.get(v)),
			"sysClr" => tree
				.attr(kid, "lastClr")
				.and_then(Rgba8::parse_hex)
				.or_else(|| match tree.attr(kid, "val") {
					Some("windowText") => Some(Rgb8::BLACK.opaque()),
					Some("window") => Some(Rgb8::WHITE.opaque()),
					_ => None,
				}),
			"prstClr" => tree
				.attr(kid, "val")
				.and_then(color_css::named)
				.map(Rgb8::opaque),
			_ => None,
		};
		if let Some(color) = base {
			return Some(apply_color_mods(tree, kid, color));
		}
	}
	None
}

/// Applies `DrawingML` color transform children (`alpha`, `tint`, `shade`,
/// `lumMod`, `lumOff`) to `color`.
fn apply_color_mods(tree: &Tree, color_el: usize, color: Rgba8) -> Rgba8 {
	let [mut r, mut g, mut b, mut a] =
		[f64::from(color.0[0]), f64::from(color.0[1]), f64::from(color.0[2]), f64::from(color.0[3])];
	let mut lum_mod: Option<f64> = None;
	let mut lum_off: Option<f64> = None;
	for kid in tree.children(color_el) {
		let Some(val) = tree.attr(kid, "val").and_then(|v| v.parse::<f64>().ok()) else {
			continue;
		};
		if !val.is_finite() {
			continue;
		}
		// OOXML percentages are in 1/1000ths of a percent (100000 == 1.0).
		let frac = (val / 100_000.0).clamp(0.0, 1.0);
		match tree.tag(kid) {
			"alpha" => a = 255.0 * frac,
			"tint" => {
				r = r * frac + 255.0 * (1.0 - frac);
				g = g * frac + 255.0 * (1.0 - frac);
				b = b * frac + 255.0 * (1.0 - frac);
			},
			"shade" => {
				r *= frac;
				g *= frac;
				b *= frac;
			},
			"lumMod" => lum_mod = Some(val / 100_000.0),
			"lumOff" => lum_off = Some(val / 100_000.0),
			_ => {},
		}
	}
	if lum_mod.is_some() || lum_off.is_some() {
		let m = lum_mod.unwrap_or(1.0);
		let o = lum_off.unwrap_or(0.0);
		r = (r * m + 255.0 * o).clamp(0.0, 255.0);
		g = (g * m + 255.0 * o).clamp(0.0, 255.0);
		b = (b * m + 255.0 * o).clamp(0.0, 255.0);
	}
	Rgba8::new(
		r.round().clamp(0.0, 255.0) as u8,
		g.round().clamp(0.0, 255.0) as u8,
		b.round().clamp(0.0, 255.0) as u8,
		a.round().clamp(0.0, 255.0) as u8,
	)
}

/// Solid fill color of `solidFill` child inside `el`.
fn solid_fill(tree: &Tree, el: usize, theme: &Theme) -> Option<Rgba8> {
	let fill = tree.child(el, "solidFill")?;
	parse_color_child(tree, fill, theme)
}

// ------------------------------------------------------------ slide parsing

/// Slide canvas dimensions in EMUs.
#[derive(Clone, Copy, Debug)]
struct Canvas {
	width_emu:  f64,
	height_emu: f64,
}

/// Affine mapping from a shape tree's EMU coordinate space to slide EMUs.
#[derive(Clone, Copy, Debug)]
struct GroupXfrm {
	/// Offset X in slide EMUs.
	off_x:   f64,
	/// Offset Y in slide EMUs.
	off_y:   f64,
	/// Scale X (`ext_cx / ch_ext_cx`).
	scale_x: f64,
	/// Scale Y (`ext_cy / ch_ext_cy`).
	scale_y: f64,
	/// Child coordinate origin X.
	ch_x:    f64,
	/// Child coordinate origin Y.
	ch_y:    f64,
}

impl GroupXfrm {
	/// Identity transform (slide root coordinate space).
	const IDENTITY: Self =
		Self { off_x: 0.0, off_y: 0.0, scale_x: 1.0, scale_y: 1.0, ch_x: 0.0, ch_y: 0.0 };

	/// Maps a rectangle `(x, y, w, h)` in local EMUs to slide EMUs.
	fn map_rect(self, x: f64, y: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
		let nx = self.off_x + (x - self.ch_x) * self.scale_x;
		let ny = self.off_y + (y - self.ch_y) * self.scale_y;
		let nw = w * self.scale_x;
		let nh = h * self.scale_y;
		(nx, ny, nw, nh)
	}

	/// Composes a nested group's transform on top of `self`.
	fn compose(self, child: Self) -> Self {
		let (off_x, off_y, ..) = self.map_rect(child.off_x, child.off_y, 0.0, 0.0);
		Self {
			off_x,
			off_y,
			scale_x: self.scale_x * child.scale_x,
			scale_y: self.scale_y * child.scale_y,
			ch_x: child.ch_x,
			ch_y: child.ch_y,
		}
	}
}

/// Parses one slide XML tree, its relationships and optional speaker notes.
#[expect(clippy::too_many_arguments, reason = "slide parse context is flat and internal")]
fn parse_slide(
	archive: &Archive<'_>,
	index: usize,
	tree: &Tree,
	rels: &Rels,
	slide_dir: &str,
	theme: &Theme,
	canvas: Canvas,
	media_paths: &mut Vec<String>,
	layout_backgrounds: &mut HashMap<String, Option<Rgba8>>,
) -> Slide {
	let mut slide = Slide { index, ..Slide::default() };
	let Some(csld) = tree.child(0, "cSld") else {
		return slide;
	};
	slide.background = match tree.child(csld, "bg") {
		Some(bg) => parse_background(tree, bg, theme),
		None => rels
			.first_of(SLIDE_LAYOUT_REL, slide_dir)
			.and_then(|layout| {
				*layout_backgrounds
					.entry(layout)
					.or_insert_with_key(|layout| inherited_background(archive, layout, theme))
			}),
	};
	if let Some(sp_tree) = tree.child(csld, "spTree") {
		let mut cx = SlideCx {
			tree,
			rels,
			slide_dir,
			theme,
			canvas,
			elements: &mut slide.elements,
			media_paths,
		};
		parse_shape_tree(&mut cx, sp_tree, GroupXfrm::IDENTITY, 0);
	}
	slide.title = derive_slide_title(&slide.elements, index);
	if let Some(notes_path) = rels.first_of(NOTES_SLIDE_REL, slide_dir)
		&& let Some(notes_tree) = part(archive, &notes_path)
	{
		slide.notes = parse_notes(&notes_tree);
	}
	slide
}

/// Context passed down while walking a slide's `p:spTree`.
struct SlideCx<'a> {
	tree:        &'a Tree,
	rels:        &'a Rels,
	slide_dir:   &'a str,
	theme:       &'a Theme,
	canvas:      Canvas,
	elements:    &'a mut Vec<SlideElement>,
	media_paths: &'a mut Vec<String>,
}

/// Background a slide without a `p:bg` of its own takes from its `layout`
/// part, else from that layout's master. The first `p:bg` found decides, even
/// when its fill is one [`parse_background`] cannot read.
fn inherited_background(archive: &Archive<'_>, layout: &str, theme: &Theme) -> Option<Rgba8> {
	let dir = layout.rsplit_once('/').map_or("", |(dir, _)| dir);
	let master = Rels::read(archive, layout).first_of(SLIDE_MASTER_REL, dir);
	[Some(layout.to_owned()), master]
		.into_iter()
		.flatten()
		.find_map(|path| {
			let tree = part(archive, &path)?;
			let bg = tree.child(tree.child(0, "cSld")?, "bg")?;
			Some(parse_background(&tree, bg, theme))
		})
		.flatten()
}

/// Extracts a solid background from a `p:bg` element.
fn parse_background(tree: &Tree, bg: usize, theme: &Theme) -> Option<Rgba8> {
	if let Some(bg_pr) = tree.child(bg, "bgPr")
		&& let Some(color) = solid_fill(tree, bg_pr, theme)
	{
		return Some(color);
	}
	if let Some(bg_ref) = tree.child(bg, "bgRef") {
		return parse_color_child(tree, bg_ref, theme);
	}
	None
}

/// Walks a `p:spTree` or `p:grpSp` container in paint order.
fn parse_shape_tree(cx: &mut SlideCx<'_>, container: usize, xfrm: GroupXfrm, depth: usize) {
	if depth > MAX_GROUP_DEPTH {
		return;
	}
	let tree = cx.tree;
	for kid in tree.children(container) {
		if cx.elements.len() >= MAX_ELEMENTS_PER_SLIDE {
			break;
		}
		match tree.tag(kid) {
			"sp" => {
				if let Some(shape) = parse_shape(tree, kid, cx.theme, cx.canvas, xfrm, false) {
					cx.elements.push(SlideElement::Shape(shape));
				}
			},
			"cxnSp" => {
				if let Some(shape) = parse_shape(tree, kid, cx.theme, cx.canvas, xfrm, true) {
					cx.elements.push(SlideElement::Shape(shape));
				}
			},
			"pic" => {
				if let Some(pic) = parse_picture(tree, kid, cx.rels, cx.slide_dir, cx.canvas, xfrm) {
					cx.media_paths.push(pic.src.clone());
					cx.elements.push(SlideElement::Picture(pic));
				}
			},
			"graphicFrame" => {
				if let Some(tbl) = parse_graphic_frame(tree, kid, cx.theme, cx.canvas, xfrm) {
					cx.elements.push(SlideElement::Table(tbl));
				}
			},
			"grpSp" => {
				let child_xfrm = parse_group_xfrm(tree, kid).map_or(xfrm, |local| xfrm.compose(local));
				parse_shape_tree(cx, kid, child_xfrm, depth + 1);
			},
			"AlternateContent" => {
				// Branches come in order of preference. One holding only content
				// this parser skips (a chart) adds nothing, so the next is tried.
				let drawn = cx.elements.len();
				for branch in tree.children(kid) {
					if matches!(tree.tag(branch), "Choice" | "Fallback") {
						parse_shape_tree(cx, branch, xfrm, depth + 1);
					}
					if cx.elements.len() > drawn {
						break;
					}
				}
			},
			_ => {},
		}
	}
}

/// Reads a `p:grpSp`'s `p:grpSpPr/a:xfrm` coordinate remap.
fn parse_group_xfrm(tree: &Tree, grp: usize) -> Option<GroupXfrm> {
	let sp_pr = tree.child(grp, "grpSpPr")?;
	let xfrm = tree.child(sp_pr, "xfrm")?;
	let (off_x, off_y) = read_point(tree, tree.child(xfrm, "off")?)?;
	let (ext_x, ext_y) = read_extent(tree, tree.child(xfrm, "ext")?)?;
	let (ch_x, ch_y) = tree
		.child(xfrm, "chOff")
		.and_then(|el| read_point(tree, el))
		.unwrap_or((0.0, 0.0));
	let (ch_cx, ch_cy) = tree
		.child(xfrm, "chExt")
		.and_then(|el| read_extent(tree, el))
		.unwrap_or((ext_x, ext_y));
	let scale_x = if ch_cx > 0.0 { ext_x / ch_cx } else { 1.0 };
	let scale_y = if ch_cy > 0.0 { ext_y / ch_cy } else { 1.0 };
	Some(GroupXfrm { off_x, off_y, scale_x, scale_y, ch_x, ch_y })
}

/// Reads `a:xfrm` (in `spPr` or directly under `graphicFrame`) into slide `%`
/// bounds and `(flip_h, flip_v)`.
fn read_bounds(
	tree: &Tree,
	xfrm_el: usize,
	canvas: Canvas,
	group: GroupXfrm,
) -> Option<(BoxPct, bool, bool)> {
	let (raw_x, raw_y) = read_point(tree, tree.child(xfrm_el, "off")?)?;
	let (raw_w, raw_h) = read_extent(tree, tree.child(xfrm_el, "ext")?)?;
	let (x, y, w, h) = group.map_rect(raw_x, raw_y, raw_w, raw_h);
	if canvas.width_emu <= 0.0 || canvas.height_emu <= 0.0 {
		return None;
	}
	let flip_h = matches!(tree.attr(xfrm_el, "flipH"), Some("1" | "true"));
	let flip_v = matches!(tree.attr(xfrm_el, "flipV"), Some("1" | "true"));
	let bounds = BoxPct {
		x: ((x / canvas.width_emu) * 100.0) as f32,
		y: ((y / canvas.height_emu) * 100.0) as f32,
		w: ((w / canvas.width_emu) * 100.0).max(0.0) as f32,
		h: ((h / canvas.height_emu) * 100.0).max(0.0) as f32,
	};
	Some((bounds, flip_h, flip_v))
}

/// Reads `(x, y)` attributes from `a:off` or `a:chOff`.
fn read_point(tree: &Tree, el: usize) -> Option<(f64, f64)> {
	let x = tree.attr(el, "x")?.parse::<f64>().ok()?;
	let y = tree.attr(el, "y")?.parse::<f64>().ok()?;
	(x.is_finite() && y.is_finite()).then_some((x, y))
}

/// Reads `(cx, cy)` attributes from `a:ext` or `a:chExt`.
fn read_extent(tree: &Tree, el: usize) -> Option<(f64, f64)> {
	let cx = tree.attr(el, "cx")?.parse::<f64>().ok()?;
	let cy = tree.attr(el, "cy")?.parse::<f64>().ok()?;
	(cx.is_finite() && cy.is_finite()).then_some((cx, cy))
}

/// Parses a `p:sp` shape / text frame or `p:cxnSp` connector.
fn parse_shape(
	tree: &Tree,
	sp: usize,
	theme: &Theme,
	canvas: Canvas,
	group: GroupXfrm,
	is_connector: bool,
) -> Option<ShapeElement> {
	let placeholder_type = tree
		.child(sp, "nvSpPr")
		.and_then(|nv| tree.child(nv, "nvPr"))
		.and_then(|nv| tree.child(nv, "ph"))
		.and_then(|ph| tree.attr(ph, "type"));
	let is_title = matches!(placeholder_type, Some("title" | "ctrTitle"));

	let sp_pr = tree.child(sp, "spPr");
	let xfrm = sp_pr.and_then(|pr| tree.child(pr, "xfrm"));
	let (bounds, flip_h, flip_v) = match xfrm.and_then(|x| read_bounds(tree, x, canvas, group)) {
		Some(b) => b,
		None => default_placeholder_bounds(placeholder_type)?,
	};

	let prst = sp_pr
		.and_then(|pr| tree.child(pr, "prstGeom"))
		.and_then(|geom| tree.attr(geom, "prst"));
	let kind = if is_connector && prst.is_none() {
		ShapeKind::Line
	} else {
		parse_shape_kind(prst)
	};

	let no_fill = sp_pr.is_some_and(|pr| tree.child(pr, "noFill").is_some());
	let fill = if no_fill {
		None
	} else {
		sp_pr
			.and_then(|pr| solid_fill(tree, pr, theme))
			.or_else(|| {
				// Only inherit `p:style/a:fillRef` when idx > 0 and shape is not a
				// plain text box (`txBox="1"`).
				let is_tx_box = tree
					.child(sp, "nvSpPr")
					.and_then(|nv| tree.child(nv, "cNvSpPr"))
					.and_then(|c| tree.attr(c, "txBox"))
					.is_some_and(|v| matches!(v, "1" | "true"));
				if is_tx_box || is_connector {
					return None;
				}
				let style = tree.child(sp, "style")?;
				let fill_ref = tree.child(style, "fillRef")?;
				let idx = tree
					.attr(fill_ref, "idx")
					.and_then(|v| v.parse::<u32>().ok())
					.unwrap_or(0);
				(idx > 0)
					.then(|| parse_color_child(tree, fill_ref, theme))
					.flatten()
			})
	};

	let stroke = sp_pr
		.and_then(|pr| parse_stroke(tree, pr, theme))
		.or_else(|| {
			if !is_connector {
				return None;
			}
			let style = tree.child(sp, "style")?;
			let ln_ref = tree.child(style, "lnRef")?;
			let color = parse_color_child(tree, ln_ref, theme)?;
			Some(Stroke { color, width_pt: DEFAULT_STROKE_PT })
		});

	let (text, v_align) = tree
		.child(sp, "txBody")
		.map_or_else(|| (Vec::new(), VerticalAlign::Top), |body| parse_text_body(tree, body, theme));

	// Drop completely invisible empty shapes (no fill, no stroke, no text).
	let has_text = text
		.iter()
		.any(|p| p.runs.iter().any(|r| !r.text.trim().is_empty()));
	if fill.is_none() && stroke.is_none() && !has_text {
		return None;
	}

	Some(ShapeElement { bounds, kind, fill, stroke, text, v_align, is_title, flip_h, flip_v })
}

/// Fallback slide placement when a placeholder shape inherits geometry from its
/// layout without an explicit `a:xfrm`.
fn default_placeholder_bounds(ph_type: Option<&str>) -> Option<(BoxPct, bool, bool)> {
	let bounds = match ph_type? {
		"title" | "ctrTitle" => BoxPct { x: 6.0, y: 6.0, w: 88.0, h: 16.0 },
		"subTitle" => BoxPct { x: 10.0, y: 26.0, w: 80.0, h: 14.0 },
		"body" | "obj" => BoxPct { x: 6.0, y: 24.0, w: 88.0, h: 66.0 },
		_ => return None,
	};
	Some((bounds, false, false))
}

/// Maps `a:prstGeom prst="..."` names to [`ShapeKind`].
fn parse_shape_kind(prst: Option<&str>) -> ShapeKind {
	match prst.unwrap_or("rect") {
		"roundRect" | "round1Rect" | "round2SameRect" | "round2DiagRect" | "snipRoundRect" => {
			ShapeKind::RoundRect
		},
		"ellipse" | "oval" => ShapeKind::Ellipse,
		"triangle" | "rtTriangle" => ShapeKind::Triangle,
		"line" | "straightConnector1" | "bentConnector2" | "bentConnector3" | "bentConnector4"
		| "bentConnector5" | "curvedConnector2" | "curvedConnector3" | "curvedConnector4"
		| "curvedConnector5" => ShapeKind::Line,
		"rightArrow" | "notchedRightArrow" | "stripedRightArrow" | "chevron" => ShapeKind::RightArrow,
		"leftArrow" => ShapeKind::LeftArrow,
		"upArrow" => ShapeKind::UpArrow,
		"downArrow" => ShapeKind::DownArrow,
		"diamond" | "flowChartDecision" => ShapeKind::Diamond,
		"pentagon" | "homePlate" => ShapeKind::Pentagon,
		"hexagon" => ShapeKind::Hexagon,
		s if s.starts_with("star") => ShapeKind::Star,
		_ => ShapeKind::Rect,
	}
}

/// Parses `a:ln` inside `spPr`.
fn parse_stroke(tree: &Tree, sp_pr: usize, theme: &Theme) -> Option<Stroke> {
	let ln = tree.child(sp_pr, "ln")?;
	if tree.child(ln, "noFill").is_some() {
		return None;
	}
	let color = solid_fill(tree, ln, theme)?;
	let width_pt = tree
		.attr(ln, "w")
		.and_then(|v| v.parse::<f64>().ok())
		.filter(|&v| v.is_finite() && v > 0.0)
		.map_or(DEFAULT_STROKE_PT, |emu| (emu / EMU_PER_PT) as f32);
	Some(Stroke { color, width_pt: width_pt.clamp(0.5, 24.0) })
}

/// Parses a `p:txBody` or `a:txBody` into paragraphs and vertical anchor.
fn parse_text_body(tree: &Tree, body: usize, theme: &Theme) -> (Vec<Paragraph>, VerticalAlign) {
	let v_align = tree
		.child(body, "bodyPr")
		.and_then(|bp| tree.attr(bp, "anchor"))
		.map_or(VerticalAlign::Top, |a| match a {
			"ctr" => VerticalAlign::Middle,
			"b" => VerticalAlign::Bottom,
			_ => VerticalAlign::Top,
		});
	let mut paragraphs = Vec::new();
	let mut auto_num_counters = [0usize; 9];

	for kid in tree.children(body) {
		if tree.tag(kid) != "p" {
			continue;
		}
		let ppr = tree.child(kid, "pPr");
		let align = ppr
			.and_then(|p| tree.attr(p, "algn"))
			.map_or(TextAlign::Left, |a| match a {
				"ctr" => TextAlign::Center,
				"r" => TextAlign::Right,
				"just" | "justLow" | "dist" => TextAlign::Justify,
				_ => TextAlign::Left,
			});
		let level = ppr
			.and_then(|p| tree.attr(p, "lvl"))
			.and_then(|v| v.parse::<u8>().ok())
			.unwrap_or(0)
			.min(8);

		let bullet = ppr.and_then(|p| {
			if tree.child(p, "buNone").is_some() {
				auto_num_counters[usize::from(level)] = 0;
				return None;
			}
			if let Some(bu_char) = tree.child(p, "buChar") {
				let ch = tree.attr(bu_char, "char").unwrap_or("•");
				return Some(Bullet::Char(ch.to_owned()));
			}
			if let Some(bu_auto) = tree.child(p, "buAutoNum") {
				let start = tree
					.attr(bu_auto, "startAt")
					.and_then(|v| v.parse::<usize>().ok())
					.unwrap_or(1);
				let slot = &mut auto_num_counters[usize::from(level)];
				if *slot == 0 {
					*slot = start;
				} else {
					*slot += 1;
				}
				return Some(Bullet::Number(*slot));
			}
			None
		});

		let def_rpr = ppr.and_then(|p| tree.child(p, "defRPr"));
		let def_style = def_rpr.map(|r| parse_run_props(tree, r, theme));
		let mut runs = Vec::new();
		for child in tree.children(kid) {
			match tree.tag(child) {
				"r" | "fld" => {
					let text = tree
						.child(child, "t")
						.map_or_else(String::new, |t| tree.text(t));
					if text.is_empty() {
						continue;
					}
					let rpr = tree.child(child, "rPr");
					let run = build_run(tree, rpr, def_style.as_ref(), theme, text);
					runs.push(run);
				},
				"br" => {
					let rpr = tree.child(child, "rPr");
					runs.push(build_run(tree, rpr, def_style.as_ref(), theme, String::from("\n")));
				},
				_ => {},
			}
		}
		let end_pt = tree
			.child(kid, "endParaRPr")
			.and_then(|r| parse_run_props(tree, r, theme).font_size_pt)
			.or_else(|| def_style?.font_size_pt);
		paragraphs.push(Paragraph { runs, align, level, bullet, end_pt });
	}
	(paragraphs, v_align)
}

/// Character properties parsed from `a:rPr` or `a:defRPr`.
#[derive(Clone, Copy, Debug, Default)]
struct RunProps {
	bold:         Option<bool>,
	italic:       Option<bool>,
	underline:    Option<bool>,
	strike:       Option<bool>,
	font_size_pt: Option<f32>,
	color:        Option<Rgba8>,
}

/// Parses an `a:rPr` / `a:defRPr` element.
fn parse_run_props(tree: &Tree, rpr: usize, theme: &Theme) -> RunProps {
	let flag = |name: &str| {
		tree
			.attr(rpr, name)
			.map(|v| !matches!(v, "0" | "false" | "off"))
	};
	let underline = tree
		.attr(rpr, "u")
		.map(|v| !matches!(v, "none" | "0" | "false"));
	let strike = tree
		.attr(rpr, "strike")
		.map(|v| !matches!(v, "noStrike" | "none" | "0" | "false"));
	let font_size_pt = tree
		.attr(rpr, "sz")
		.and_then(|v| v.parse::<f32>().ok())
		.filter(|&v| v.is_finite() && v > 0.0)
		.map(|hundredths| (hundredths / 100.0).clamp(4.0, 200.0));
	let color = solid_fill(tree, rpr, theme);
	RunProps { bold: flag("b"), italic: flag("i"), underline, strike, font_size_pt, color }
}

/// Merges run properties over paragraph defaults into a [`TextRun`].
fn build_run(
	tree: &Tree,
	rpr: Option<usize>,
	defaults: Option<&RunProps>,
	theme: &Theme,
	text: String,
) -> TextRun {
	let props = rpr.map_or_else(RunProps::default, |r| parse_run_props(tree, r, theme));
	let def = defaults.copied().unwrap_or_default();
	TextRun {
		text,
		bold: props.bold.or(def.bold).unwrap_or(false),
		italic: props.italic.or(def.italic).unwrap_or(false),
		underline: props.underline.or(def.underline).unwrap_or(false),
		strike: props.strike.or(def.strike).unwrap_or(false),
		font_size_pt: props.font_size_pt.or(def.font_size_pt),
		color: props.color.or(def.color),
	}
}

/// Parses a `p:pic` element into a [`PictureElement`].
fn parse_picture(
	tree: &Tree,
	pic: usize,
	rels: &Rels,
	slide_dir: &str,
	canvas: Canvas,
	group: GroupXfrm,
) -> Option<PictureElement> {
	let sp_pr = tree.child(pic, "spPr")?;
	let xfrm = tree.child(sp_pr, "xfrm")?;
	let (bounds, ..) = read_bounds(tree, xfrm, canvas, group)?;
	let blip = tree
		.child(pic, "blipFill")
		.and_then(|bf| tree.child(bf, "blip"))?;
	let rid = tree.attr(blip, "embed")?;
	let src = rels.path(rid, slide_dir)?;
	let alt = tree
		.child(pic, "nvPicPr")
		.and_then(|nv| tree.child(nv, "cNvPr"))
		.and_then(|c| {
			tree
				.attr(c, "descr")
				.filter(|s| !s.is_empty())
				.or_else(|| tree.attr(c, "name"))
		})
		.unwrap_or_default()
		.to_owned();
	Some(PictureElement { bounds, src, alt })
}

/// Parses a `p:graphicFrame` containing an `a:tbl` table.
fn parse_graphic_frame(
	tree: &Tree,
	frame: usize,
	theme: &Theme,
	canvas: Canvas,
	group: GroupXfrm,
) -> Option<TableElement> {
	let tbl = tree.find(frame, "tbl")?;
	let xfrm = tree.child(frame, "xfrm")?;
	let (mut bounds, ..) = read_bounds(tree, xfrm, canvas, group)?;

	let mut col_widths = Vec::new();
	if let Some(grid) = tree.child(tbl, "tblGrid") {
		for col in tree.children(grid) {
			if tree.tag(col) != "gridCol" {
				continue;
			}
			if col_widths.len() >= MAX_TABLE_COLS {
				break;
			}
			let w = tree
				.attr(col, "w")
				.and_then(|v| v.parse::<f64>().ok())
				.filter(|&v| v.is_finite() && v > 0.0)
				.map_or(1.0, |v| (v / EMU_PER_PT) as f32);
			col_widths.push(w);
		}
	}

	let mut rows = Vec::new();
	for tr in tree.children(tbl) {
		if tree.tag(tr) != "tr" {
			continue;
		}
		if rows.len() >= MAX_TABLE_ROWS {
			break;
		}
		let height_pt = tree
			.attr(tr, "h")
			.and_then(|v| v.parse::<f64>().ok())
			.filter(|&v| v.is_finite() && v > 0.0)
			.map_or(0.0, |v| ((v * group.scale_y / EMU_PER_PT) as f32).clamp(0.0, MAX_DIM_PT));
		let mut cells = Vec::new();
		for tc in tree.children(tr) {
			if tree.tag(tc) != "tc" {
				continue;
			}
			if cells.len() >= MAX_TABLE_COLS {
				break;
			}
			let grid_span = tree
				.attr(tc, "gridSpan")
				.and_then(|v| v.parse::<usize>().ok())
				.unwrap_or(1)
				.clamp(1, MAX_TABLE_COLS);
			let h_merge = matches!(tree.attr(tc, "hMerge"), Some("1" | "true"));
			let v_merge = matches!(tree.attr(tc, "vMerge"), Some("1" | "true"));
			let tc_pr = tree.child(tc, "tcPr");
			let fill = tc_pr.and_then(|pr| solid_fill(tree, pr, theme));
			let margins_pt =
				[("marT", 3.6), ("marR", 7.2), ("marB", 3.6), ("marL", 7.2)].map(|(name, default)| {
					tc_pr
						.and_then(|pr| tree.attr(pr, name)?.parse::<f64>().ok())
						.filter(|v| v.is_finite())
						.map_or(default, |v| ((v / EMU_PER_PT) as f32).clamp(0.0, MAX_DIM_PT))
				});
			let (paragraphs, _) = tree
				.child(tc, "txBody")
				.map_or_else(|| (Vec::new(), VerticalAlign::Top), |b| parse_text_body(tree, b, theme));
			cells.push(TableCell { paragraphs, fill, margins_pt, grid_span, h_merge, v_merge });
		}
		rows.push(TableRow { height_pt, cells });
	}
	if rows.is_empty() {
		return None;
	}
	// A table is as tall as its rows: writers leave a stale or placeholder
	// height on the frame.
	let rows_pt: f32 = rows.iter().map(|row| row.height_pt).sum();
	if rows_pt > 0.0 {
		bounds.h = (f64::from(rows_pt) * EMU_PER_PT / canvas.height_emu * 100.0) as f32;
	} else {
		let frame_pt = f64::from(bounds.h) / 100.0 * canvas.height_emu / EMU_PER_PT;
		let share = frame_pt as f32 / rows.len() as f32;
		for row in &mut rows {
			row.height_pt = share;
		}
	}
	if col_widths.is_empty() {
		let max_cols = rows.iter().map(|r| r.cells.len()).max().unwrap_or(1).max(1);
		col_widths.resize(max_cols, 1.0);
	}
	Some(TableElement { bounds, col_widths, rows })
}

/// Extracts speaker notes paragraphs from `ppt/notesSlides/notesSlideN.xml`.
fn parse_notes(tree: &Tree) -> Vec<String> {
	let mut notes = Vec::new();
	let Some(csld) = tree.child(0, "cSld") else {
		return notes;
	};
	let Some(sp_tree) = tree.child(csld, "spTree") else {
		return notes;
	};
	for kid in tree.children(sp_tree) {
		if tree.tag(kid) != "sp" {
			continue;
		}
		let ph_type = tree
			.child(kid, "nvSpPr")
			.and_then(|nv| tree.child(nv, "nvPr"))
			.and_then(|nv| tree.child(nv, "ph"))
			.and_then(|ph| tree.attr(ph, "type"));
		// Skip slide image thumbnails, slide numbers, headers, footers, dates.
		if matches!(ph_type, Some("sldImg" | "sldNum" | "hdr" | "ftr" | "dt")) {
			continue;
		}
		let Some(body) = tree.child(kid, "txBody") else {
			continue;
		};
		let (paragraphs, _) = parse_text_body(tree, body, &Theme::default());
		for para in paragraphs {
			let line = para.plain_text();
			let trimmed = line.trim();
			if !trimmed.is_empty() {
				notes.push(trimmed.to_owned());
			}
		}
	}
	notes
}

/// Picks a concise display title for slide `index` from its title placeholder
/// or first non-empty text frame.
fn derive_slide_title(elements: &[SlideElement], index: usize) -> String {
	let extract = |shape: &ShapeElement| -> Option<String> {
		for para in &shape.text {
			let text = para.plain_text();
			let trimmed = text.trim();
			if !trimmed.is_empty() {
				return Some(truncate_title(trimmed, 80));
			}
		}
		None
	};
	for el in elements {
		if let SlideElement::Shape(shape) = el
			&& shape.is_title
			&& let Some(title) = extract(shape)
		{
			return title;
		}
	}
	for el in elements {
		if let SlideElement::Shape(shape) = el
			&& let Some(title) = extract(shape)
		{
			return title;
		}
	}
	stencil_i18n::tr!("data_slides.slide_number", number = index + 1)
}

/// Truncates `text` to at most `max_chars` characters, collapsing whitespace.
fn truncate_title(text: &str, max_chars: usize) -> String {
	let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
	match collapsed.char_indices().nth(max_chars) {
		Some((at, _)) => format!("{}…", collapsed[..at].trim_end()),
		None => collapsed,
	}
}

// ------------------------------------------------------------ relationships

/// Relationships of one OOXML part: `Id` → `(Type, Target, External)`.
#[derive(Debug, Default)]
struct Rels(HashMap<String, (String, String, bool)>);

impl Rels {
	/// Reads `dir/_rels/name.rels` for part `path`.
	fn read(archive: &Archive<'_>, path: &str) -> Self {
		let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
		let rels_path = if dir.is_empty() {
			format!("_rels/{name}.rels")
		} else {
			format!("{dir}/_rels/{name}.rels")
		};
		let Some(tree) = part(archive, &rels_path) else {
			return Self::default();
		};
		Self(
			tree
				.children(0)
				.filter_map(|el| {
					let id = tree.attr(el, "Id")?.to_owned();
					let ty = tree.attr(el, "Type").unwrap_or_default().to_owned();
					let target = tree.attr(el, "Target")?.to_owned();
					let external = tree.attr(el, "TargetMode") == Some("External");
					Some((id, (ty, target, external)))
				})
				.collect(),
		)
	}

	/// Resolves internal relationship `id` from a part in `dir`.
	fn path(&self, id: &str, dir: &str) -> Option<String> {
		let (_, target, external) = self.0.get(id)?;
		(!external).then(|| package_path(dir, target))
	}

	/// Resolves the first internal relationship whose `Type` ends with `suffix`.
	fn first_of(&self, suffix: &str, dir: &str) -> Option<String> {
		self
			.0
			.values()
			.find(|(ty, _, external)| !external && ty.ends_with(suffix))
			.map(|(_, target, _)| package_path(dir, target))
	}
}

/// Resolves a relationship `target` relative to `dir` inside the ZIP package.
fn package_path(dir: &str, target: &str) -> String {
	match target.strip_prefix('/') {
		Some(absolute) => resolve("", absolute),
		None => resolve(dir, target),
	}
}

// ---------------------------------------------------------------- XML tree

/// One element of an XML [`Tree`].
#[derive(Debug)]
struct El {
	/// Local tag name (`sp` for `p:sp`).
	tag:   Box<str>,
	/// Attributes by local name (`id` for `r:id`).
	attrs: Vec<(Box<str>, Box<str>)>,
	/// Child elements and text runs in document order.
	kids:  Vec<Kid>,
}

/// One child of an [`El`].
#[derive(Debug)]
enum Kid {
	/// Child element index into [`Tree::els`].
	El(usize),
	/// Character data.
	Text(String),
}

/// Bounded in-memory XML element tree.
#[derive(Debug)]
struct Tree {
	/// All elements in document order, root at index 0.
	els: Vec<El>,
}

impl Tree {
	/// Parses UTF-8 XML `bytes` (optional BOM allowed) under [`MAX_ELEMENTS`]
	/// and [`MAX_DEPTH`].
	fn read(bytes: &[u8]) -> Result<Self, SlidesError> {
		let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
		let text = std::str::from_utf8(bytes)
			.map_err(|_| SlidesError::Xml(stencil_i18n::tr!("data_slides.not_utf8").into_owned()))?;
		let mut reader = Reader::from_str(text);
		let mut els: Vec<El> = Vec::new();
		let mut open: Vec<usize> = Vec::new();
		loop {
			let event = reader
				.read_event()
				.map_err(|error| SlidesError::Xml(error.to_string()))?;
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
					let resolved = match reference.resolve_char_ref() {
						Ok(Some(ch)) => Some(ch),
						Ok(None) => match reference.xml10_content().as_ref() {
							"amp" => Some('&'),
							"lt" => Some('<'),
							"gt" => Some('>'),
							"apos" => Some('\''),
							"quot" => Some('"'),
							_ => None,
						},
						Err(_) => None,
					};
					if let Some(ch) = resolved {
						push_text(&mut els, &open, ch.encode_utf8(&mut [0; 4]));
					}
					continue;
				},
				Event::Eof => {
					if !open.is_empty() {
						return Err(SlidesError::Xml("unexpected end of XML document".into()));
					}
					break;
				},
				_ => continue,
			};
			if els.len() >= MAX_ELEMENTS || open.len() >= MAX_DEPTH {
				return Err(SlidesError::Xml(
					stencil_i18n::tr!("data_slides.part_too_large").into_owned(),
				));
			}
			let tag = Box::from(start.local_name().as_ref());
			let attrs = start
				.attributes()
				.flatten()
				.map(|attr| {
					let key = Box::from(attr.key.local_name().as_ref());
					let value = attr
						.normalized_value(XmlVersion::Implicit1_0)
						.unwrap_or_else(|_| attr.value.clone());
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
			return Err(SlidesError::Xml(stencil_i18n::tr!("data_slides.no_root").into_owned()));
		}
		Ok(Self { els })
	}

	/// Local tag name of element `el`.
	fn tag(&self, el: usize) -> &str {
		&self.els[el].tag
	}

	/// Local-named attribute `name` on element `el`.
	fn attr(&self, el: usize, name: &str) -> Option<&str> {
		self.els[el]
			.attrs
			.iter()
			.find(|(key, _)| &**key == name)
			.map(|(_, value)| &**value)
	}

	/// Direct child elements of `el`.
	fn children(&self, el: usize) -> impl DoubleEndedIterator<Item = usize> + '_ {
		self.els[el].kids.iter().filter_map(|kid| match kid {
			Kid::El(id) => Some(*id),
			Kid::Text(_) => None,
		})
	}

	/// First direct child of `el` with local tag `tag`.
	fn child(&self, el: usize, tag: &str) -> Option<usize> {
		self.children(el).find(|&kid| self.tag(kid) == tag)
	}

	/// First descendant (or `el` itself) with local tag `tag`, depth-first.
	fn find(&self, el: usize, tag: &str) -> Option<usize> {
		if self.tag(el) == tag {
			return Some(el);
		}
		self.children(el).find_map(|kid| self.find(kid, tag))
	}

	/// Direct character data of element `el`.
	fn text(&self, el: usize) -> String {
		let mut out = String::new();
		for kid in &self.els[el].kids {
			if let Kid::Text(text) = kid {
				out.push_str(text);
			}
		}
		out
	}
}

/// Appends text to the currently open element.
fn push_text(els: &mut [El], open: &[usize], text: &str) {
	let Some(&el) = open.last() else {
		return;
	};
	match els[el].kids.last_mut() {
		Some(Kid::Text(last)) => last.push_str(text),
		_ => els[el].kids.push(Kid::Text(text.to_owned())),
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use std::fmt::Write;

	use stencil_archive::zip::Builder;

	use super::*;

	/// Minimal valid 1×1 opaque red PNG (68 bytes).
	pub const TINY_PNG: &[u8] = &[
		0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
		0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
		0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
		0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
		0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
	];

	/// Builds a rich synthetic 3-slide `.pptx` archive covering slide size,
	/// theme colors, formatted text frames, bullets, embedded picture, basic
	/// shapes (`rect`, `roundRect`, `ellipse`, `line`, `triangle`,
	/// `rightArrow`), a table with `gridSpan` and speaker notes.
	pub fn synthetic_pptx() -> Vec<u8> {
		let rels_root = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;

		let presentation = r#"<?xml version="1.0" encoding="UTF-8"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst>
    <p:sldId id="256" r:id="rId1"/>
    <p:sldId id="257" r:id="rId2"/>
    <p:sldId id="258" r:id="rId3"/>
  </p:sldIdLst>
  <p:sldSz cx="12192000" cy="6858000"/>
</p:presentation>"#;

		let pres_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide3.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
</Relationships>"#;

		let theme = r#"<?xml version="1.0" encoding="UTF-8"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Deck">
  <a:themeElements>
    <a:clrScheme name="Custom">
      <a:dk1><a:srgbClr val="112233"/></a:dk1>
      <a:lt1><a:srgbClr val="FAFAFA"/></a:lt1>
      <a:accent1><a:srgbClr val="2563EB"/></a:accent1>
      <a:accent2><a:srgbClr val="16A34A"/></a:accent2>
    </a:clrScheme>
  </a:themeElements>
</a:theme>"#;

		let slide1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
       xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:cSld>
    <p:bg>
      <p:bgPr><a:solidFill><a:schemeClr val="lt1"/></a:solidFill></p:bgPr>
    </p:bg>
    <p:spTree>
      <p:sp>
        <p:nvSpPr>
          <p:cNvPr id="2" name="Title 1"/>
          <p:cNvSpPr/>
          <p:nvPr><p:ph type="ctrTitle"/></p:nvPr>
        </p:nvSpPr>
        <p:spPr>
          <a:xfrm><a:off x="914400" y="685800"/><a:ext cx="10363200" cy="1371600"/></a:xfrm>
          <a:prstGeom prst="rect"/>
        </p:spPr>
        <p:txBody>
          <a:bodyPr anchor="ctr"/>
          <a:p>
            <a:pPr algn="ctr"/>
            <a:r>
              <a:rPr b="1" sz="4400"><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></a:rPr>
              <a:t>Quarterly Review</a:t>
            </a:r>
          </a:p>
        </p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="3" name="Bullets"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr>
          <a:xfrm><a:off x="914400" y="2400000"/><a:ext cx="5486400" cy="3000000"/></a:xfrm>
          <a:prstGeom prst="roundRect"/>
          <a:solidFill><a:srgbClr val="F1F5F9"/></a:solidFill>
          <a:ln w="25400"><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></a:ln>
        </p:spPr>
        <p:txBody>
          <a:bodyPr anchor="t"/>
          <a:p>
            <a:pPr lvl="0"><a:buChar char="•"/></a:pPr>
            <a:r><a:rPr b="1" sz="2000"><a:solidFill><a:schemeClr val="dk1"/></a:solidFill></a:rPr><a:t>Revenue up 18%</a:t></a:r>
          </a:p>
          <a:p>
            <a:pPr lvl="1"><a:buChar char="–"/></a:pPr>
            <a:r><a:rPr i="1" sz="1800"><a:solidFill><a:srgbClr val="475569"/></a:solidFill></a:rPr><a:t>EMEA &amp; APAC launch</a:t></a:r>
          </a:p>
        </p:txBody>
      </p:sp>
      <p:pic>
        <p:nvPicPr><p:cNvPr id="4" name="Chart" descr="Quarterly chart"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr>
        <p:blipFill><a:blip r:embed="rId2"/></p:blipFill>
        <p:spPr>
          <a:xfrm><a:off x="6858000" y="2400000"/><a:ext cx="4419600" cy="3000000"/></a:xfrm>
        </p:spPr>
      </p:pic>
    </p:spTree>
  </p:cSld>
</p:sld>"#;

		let slide1_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>
</Relationships>"#;

		let notes1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
         xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Slide Image"/><p:cNvSpPr/><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="3" name="Notes"/><p:cNvSpPr/><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr>
        <p:txBody>
          <a:p><a:r><a:t>Open with Q3 growth highlights.</a:t></a:r></a:p>
          <a:p><a:r><a:t>Mention APAC expansion timeline.</a:t></a:r></a:p>
        </p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="4" name="Slide Num"/><p:cNvSpPr/><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr>
        <p:txBody><a:p><a:r><a:t>1</a:t></a:r></a:p></p:txBody>
      </p:sp>
    </p:spTree>
  </p:cSld>
</p:notes>"#;

		let slide2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="609600" y="457200"/><a:ext cx="10972800" cy="914400"/></a:xfrm></p:spPr>
        <p:txBody><a:p><a:r><a:rPr b="1" sz="3200"/><a:t>Shapes Gallery</a:t></a:r></a:p></p:txBody>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="3" name="Rect"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr>
          <a:xfrm><a:off x="609600" y="1828800"/><a:ext cx="1828800" cy="1219200"/></a:xfrm>
          <a:prstGeom prst="rect"/>
          <a:solidFill><a:schemeClr val="accent1"/></a:solidFill>
        </p:spPr>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="4" name="Ellipse"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr>
          <a:xfrm><a:off x="2800000" y="1828800"/><a:ext cx="1828800" cy="1219200"/></a:xfrm>
          <a:prstGeom prst="ellipse"/>
          <a:solidFill><a:schemeClr val="accent2"/></a:solidFill>
          <a:ln w="19050"><a:solidFill><a:srgbClr val="0F172A"/></a:solidFill></a:ln>
        </p:spPr>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="5" name="Triangle"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr>
          <a:xfrm><a:off x="5000000" y="1828800"/><a:ext cx="1828800" cy="1219200"/></a:xfrm>
          <a:prstGeom prst="triangle"/>
          <a:solidFill><a:srgbClr val="F59E0B"/></a:solidFill>
        </p:spPr>
      </p:sp>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="6" name="Arrow"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
        <p:spPr>
          <a:xfrm><a:off x="7200000" y="1828800"/><a:ext cx="2400000" cy="1219200"/></a:xfrm>
          <a:prstGeom prst="rightArrow"/>
          <a:solidFill><a:srgbClr val="EC4899"/></a:solidFill>
        </p:spPr>
      </p:sp>
      <p:cxnSp>
        <p:nvCxnSpPr><p:cNvPr id="7" name="Line"/><p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr>
        <p:spPr>
          <a:xfrm><a:off x="609600" y="3800000"/><a:ext cx="9000000" cy="100000"/></a:xfrm>
          <a:prstGeom prst="line"/>
          <a:ln w="25400"><a:solidFill><a:srgbClr val="334155"/></a:solidFill></a:ln>
        </p:spPr>
      </p:cxnSp>
    </p:spTree>
  </p:cSld>
</p:sld>"#;

		let slide3 = r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld>
    <p:spTree>
      <p:sp>
        <p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
        <p:spPr><a:xfrm><a:off x="609600" y="457200"/><a:ext cx="10972800" cy="914400"/></a:xfrm></p:spPr>
        <p:txBody><a:p><a:r><a:rPr b="1" sz="3200"/><a:t>Regional Metrics</a:t></a:r></a:p></p:txBody>
      </p:sp>
      <p:graphicFrame>
        <p:nvGraphicFramePr><p:cNvPr id="3" name="Table 1"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
        <p:xfrm><a:off x="609600" y="1828800"/><a:ext cx="10972800" cy="3657600"/></p:xfrm>
        <a:graphic>
          <a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table">
            <a:tbl>
              <a:tblGrid>
                <a:gridCol w="3657600"/>
                <a:gridCol w="3657600"/>
                <a:gridCol w="3657600"/>
              </a:tblGrid>
              <a:tr h="914400">
                <a:tc><a:txBody><a:p><a:r><a:rPr b="1"/><a:t>Region</a:t></a:r></a:p></a:txBody><a:tcPr><a:solidFill><a:srgbClr val="E2E8F0"/></a:solidFill></a:tcPr></a:tc>
                <a:tc gridSpan="2"><a:txBody><a:p><a:r><a:rPr b="1"/><a:t>Results</a:t></a:r></a:p></a:txBody><a:tcPr><a:solidFill><a:srgbClr val="E2E8F0"/></a:solidFill></a:tcPr></a:tc>
                <a:tc hMerge="1"><a:txBody><a:p/></a:txBody></a:tc>
              </a:tr>
              <a:tr h="914400">
                <a:tc><a:txBody><a:p><a:r><a:t>Americas</a:t></a:r></a:p></a:txBody></a:tc>
                <a:tc><a:txBody><a:p><a:r><a:t>$4.2M</a:t></a:r></a:p></a:txBody></a:tc>
                <a:tc><a:txBody><a:p><a:r><a:t>+15%</a:t></a:r></a:p></a:txBody></a:tc>
              </a:tr>
            </a:tbl>
          </a:graphicData>
        </a:graphic>
      </p:graphicFrame>
    </p:spTree>
  </p:cSld>
</p:sld>"#;

		Builder::new()
			.deflated("_rels/.rels", rels_root.as_bytes())
			.deflated("ppt/presentation.xml", presentation.as_bytes())
			.deflated("ppt/_rels/presentation.xml.rels", pres_rels.as_bytes())
			.deflated("ppt/theme/theme1.xml", theme.as_bytes())
			.deflated("ppt/slides/slide1.xml", slide1.as_bytes())
			.deflated("ppt/slides/_rels/slide1.xml.rels", slide1_rels.as_bytes())
			.deflated("ppt/notesSlides/notesSlide1.xml", notes1.as_bytes())
			.stored("ppt/media/image1.png", TINY_PNG)
			.deflated("ppt/slides/slide2.xml", slide2.as_bytes())
			.deflated("ppt/slides/slide3.xml", slide3.as_bytes())
			.finish(b"")
	}

	#[test]
	fn parses_synthetic_pptx_slides_shapes_pictures_tables_and_notes() {
		let bytes = synthetic_pptx();
		let pres = parse(&bytes).expect("synthetic pptx parses");
		assert!((pres.width_pt - 960.0).abs() < 0.1);
		assert!((pres.height_pt - 540.0).abs() < 0.1);
		assert_eq!(pres.slides.len(), 3);

		// Slide 1: background, title, bullets, picture, speaker notes.
		let s1 = &pres.slides[0];
		assert_eq!(s1.title, "Quarterly Review");
		assert_eq!(s1.background, Some(Rgb8::from_u32(0xfa_fa_fa).opaque()));
		assert_eq!(s1.notes, vec![
			"Open with Q3 growth highlights.",
			"Mention APAC expansion timeline.",
		]);
		assert_eq!(s1.elements.len(), 3);

		let SlideElement::Shape(title) = &s1.elements[0] else {
			panic!("expected title shape");
		};
		assert!(title.is_title);
		assert_eq!(title.v_align, VerticalAlign::Middle);
		assert_eq!(title.text[0].align, TextAlign::Center);
		assert!(title.text[0].runs[0].bold);
		assert_eq!(title.text[0].runs[0].font_size_pt, Some(44.0));
		assert_eq!(title.text[0].runs[0].color, Some(Rgb8::from_u32(0x25_63_eb).opaque()));

		let SlideElement::Shape(bullets) = &s1.elements[1] else {
			panic!("expected bullet shape");
		};
		assert_eq!(bullets.kind, ShapeKind::RoundRect);
		assert_eq!(bullets.fill, Some(Rgb8::from_u32(0xf1_f5_f9).opaque()));
		assert!(bullets.stroke.is_some());
		assert_eq!(bullets.text.len(), 2);
		assert_eq!(bullets.text[0].bullet, Some(Bullet::Char(String::from("•"))));
		assert_eq!(bullets.text[1].level, 1);
		assert!(bullets.text[1].runs[0].italic);
		assert_eq!(bullets.text[1].runs[0].text, "EMEA & APAC launch");

		let SlideElement::Picture(pic) = &s1.elements[2] else {
			panic!("expected picture");
		};
		assert_eq!(pic.src, "ppt/media/image1.png");
		assert_eq!(pic.alt, "Quarterly chart");
		assert_eq!(pres.media.get("ppt/media/image1.png").map(|b| b.as_ref()), Some(TINY_PNG));

		// Slide 2: basic shapes gallery.
		let s2 = &pres.slides[1];
		assert_eq!(s2.title, "Shapes Gallery");
		let kinds: Vec<ShapeKind> = s2
			.elements
			.iter()
			.filter_map(|el| match el {
				SlideElement::Shape(s) => Some(s.kind),
				_ => None,
			})
			.collect();
		assert_eq!(kinds, vec![
			ShapeKind::Rect,
			ShapeKind::Rect,
			ShapeKind::Ellipse,
			ShapeKind::Triangle,
			ShapeKind::RightArrow,
			ShapeKind::Line,
		]);

		// Slide 3: table with gridSpan & merged cells.
		let s3 = &pres.slides[2];
		assert_eq!(s3.title, "Regional Metrics");
		let SlideElement::Table(tbl) = &s3.elements[1] else {
			panic!("expected table");
		};
		assert_eq!(tbl.col_widths.len(), 3);
		assert_eq!(tbl.rows.len(), 2);
		assert_eq!(tbl.rows[0].cells[0].paragraphs[0].plain_text(), "Region");
		assert_eq!(tbl.rows[0].cells[1].grid_span, 2);
		assert_eq!(tbl.rows[0].cells[1].fill, Some(Rgb8::from_u32(0xe2_e8_f0).opaque()));
		assert!(tbl.rows[0].cells[2].h_merge);
		assert_eq!(tbl.rows[1].cells[1].paragraphs[0].plain_text(), "$4.2M");
	}

	/// One-slide deck: `sp_tree` on a slide with no `p:bg`, whose layout and
	/// master hold `layout_bg` and `master_bg` (`p:bg` elements or nothing).
	pub fn one_slide_pptx(sp_tree: &str, layout_bg: &str, master_bg: &str) -> Vec<u8> {
		const NS: &str = r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#;
		let rels = |kind: &str, target: &str| {
			format!(
				r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}" Target="{target}"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/></Relationships>"#
			)
		};
		let part = |root: &str, bg: &str, tree: &str| {
			format!("<p:{root} {NS}><p:cSld>{bg}<p:spTree>{tree}</p:spTree></p:cSld></p:{root}>")
		};
		let presentation = format!(
			r#"<p:presentation {NS}><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/></p:presentation>"#
		);
		Builder::new()
			.deflated("ppt/presentation.xml", presentation.as_bytes())
			.deflated("ppt/_rels/presentation.xml.rels", rels("slide", "slides/slide1.xml").as_bytes())
			.deflated("ppt/slides/slide1.xml", part("sld", "", sp_tree).as_bytes())
			.deflated(
				"ppt/slides/_rels/slide1.xml.rels",
				rels("slideLayout", "../slideLayouts/slideLayout1.xml").as_bytes(),
			)
			.deflated("ppt/slideLayouts/slideLayout1.xml", part("sldLayout", layout_bg, "").as_bytes())
			.deflated(
				"ppt/slideLayouts/_rels/slideLayout1.xml.rels",
				rels("slideMaster", "../slideMasters/slideMaster1.xml").as_bytes(),
			)
			.deflated("ppt/slideMasters/slideMaster1.xml", part("sldMaster", master_bg, "").as_bytes())
			.stored("ppt/media/image1.png", TINY_PNG)
			.finish(b"")
	}

	/// A `p:bg` filled with solid `rgb`.
	pub fn solid_bg(rgb: &str) -> String {
		format!(
			r#"<p:bg><p:bgPr><a:solidFill><a:srgbClr val="{rgb}"/></a:solidFill></p:bgPr></p:bg>"#
		)
	}

	/// A one-column table at the slide's top left whose frame is one inch
	/// (72 pt) tall, with a `(height in EMU, text)` per row and a 1 pt top
	/// margin stated on each cell.
	pub fn table_frame(rows: &[(u32, &str)]) -> String {
		let mut xml = String::new();
		for (h, text) in rows {
			write!(
				xml,
				r#"<a:tr h="{h}"><a:tc><a:txBody><a:p><a:r><a:rPr sz="1200"/><a:t>{text}</a:t></a:r></a:p></a:txBody><a:tcPr marT="12700"/></a:tc></a:tr>"#
			)
			.expect("writing to a string");
		}
		format!(
			r#"<p:graphicFrame><p:xfrm><a:off x="0" y="0"/><a:ext cx="6096000" cy="914400"/></p:xfrm><a:graphic><a:graphicData><a:tbl><a:tblGrid><a:gridCol w="6096000"/></a:tblGrid>{xml}</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#
		)
	}

	#[test]
	fn table_is_as_tall_as_its_rows() {
		let table = |rows: &[(u32, &str)]| {
			let mut pres = parse(&one_slide_pptx(&table_frame(rows), "", "")).expect("deck parses");
			match pres.slides.remove(0).elements.remove(0) {
				SlideElement::Table(table) => table,
				other => panic!("expected table, got {other:?}"),
			}
		};
		// 36 + 72 + 162 pt of rows on a 540 pt slide, in a 72 pt frame.
		let tall = table(&[(457_200, "a"), (914_400, "b"), (2_057_400, "c")]);
		let heights: Vec<f32> = tall.rows.iter().map(|row| row.height_pt).collect();
		assert_eq!(heights, [36.0, 72.0, 162.0]);
		// Only the top margin is stated; the others are the format's defaults.
		assert_eq!(tall.rows[0].cells[0].margins_pt, [1.0, 7.2, 3.6, 7.2]);
		assert!((tall.bounds.h - 50.0).abs() < 0.01, "{}", tall.bounds.h);
		// Rows without a height share the frame's.
		let bare = table(&[(0, "a"), (0, "b")]);
		assert!((bare.rows[1].height_pt - 36.0).abs() < 0.01, "{}", bare.rows[1].height_pt);
		assert!((bare.bounds.h - 72.0 / 540.0 * 100.0).abs() < 0.01, "{}", bare.bounds.h);
	}

	#[test]
	fn alternate_content_falls_back_when_the_choice_draws_nothing() {
		const PICTURE: &str = r#"<p:pic><p:blipFill><a:blip r:embed="rId2"/></p:blipFill><p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm></p:spPr></p:pic>"#;
		const CHART: &str = r#"<p:graphicFrame><p:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></p:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"/></a:graphic></p:graphicFrame>"#;
		let elements = |choice: &str| {
			let tree = format!(
				r#"<mc:AlternateContent><mc:Choice Requires="cx1">{choice}</mc:Choice><mc:Fallback>{PICTURE}</mc:Fallback></mc:AlternateContent>"#
			);
			let mut pres = parse(&one_slide_pptx(&tree, "", "")).expect("deck parses");
			pres.slides.remove(0).elements
		};
		assert!(matches!(&elements(CHART)[..], [SlideElement::Picture(_)]));
		// A choice that draws is the only branch used.
		let table = table_frame(&[(457_200, "a")]);
		assert!(matches!(&elements(&table)[..], [SlideElement::Table(_)]));
	}

	#[test]
	fn background_comes_from_the_nearest_part_that_has_one() {
		let background = |layout: &str, master: &str| {
			let pres = parse(&one_slide_pptx("", layout, master)).expect("deck parses");
			pres.slides[0].background
		};
		let navy = Some(Rgb8::from_u32(0x1b_2a_49).opaque());
		assert_eq!(background(&solid_bg("1B2A49"), &solid_bg("FDF3DC")), navy);
		assert_eq!(background("", &solid_bg("1B2A49")), navy);
		assert_eq!(background("", ""), None);
		// A layout with a fill that is not read still hides the master's.
		let gradient = "<p:bg><p:bgPr><a:gradFill/></p:bgPr></p:bg>";
		assert_eq!(background(gradient, &solid_bg("1B2A49")), None);
	}

	#[test]
	fn corrupt_and_truncated_inputs_never_panic() {
		assert!(matches!(parse(b""), Err(SlidesError::Package(_))));
		assert!(matches!(parse(b"not a zip at all"), Err(SlidesError::Package(_))));
		let full = synthetic_pptx();
		for cut in [4, 20, full.len() / 2, full.len() - 10] {
			assert!(parse(&full[..cut]).is_err(), "truncated at {cut} should error");
		}
		// Valid ZIP missing ppt/presentation.xml.
		let empty_zip = Builder::new().stored("hello.txt", b"world").finish(b"");
		assert!(matches!(parse(&empty_zip), Err(SlidesError::NoPresentation)));
		// Valid ZIP with malformed presentation.xml.
		let bad_xml = Builder::new()
			.stored("ppt/presentation.xml", b"<p:presentation><unclosed>")
			.finish(b"");
		assert!(matches!(parse(&bad_xml), Err(SlidesError::Xml(_))));
	}
}
