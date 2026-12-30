//! Copying shapes out ([`CLIP_TYPE`](super::CLIP_TYPE) JSON plus plain
//! text) and putting shapes in: pasted clips, Freeform and tldraw imports,
//! text, pictures and duplicates. Every insertion remints ids, remaps parents
//! and the bindings internal to it (others are dropped), lands above
//! everything at the current group level, unlocked, is one undo step and
//! selects what landed.
//!
//! Where a paste lands: at the point it was given (the object menu's, a
//! drop's), else a clip whose copied place is in view lands there, a step
//! ([`OFFSET`]) aside from its originals or from the last paste of them, so
//! repeated pastes cascade and a cut pastes back where it was; anything
//! else lands centered in the view. A duplicate repeats the step between
//! the last copies and their originals when it duplicates those copies
//! (duplicate, move the copy, duplicate again continues the pattern; an
//! ⌥-drag sets the step too), else steps [`OFFSET`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use stencil_color::Rgba8;
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_hash::{HashMap, HashSet};
use stencil_image::{Bitmap, Format, Limits, PremulBitmap};
use stencil_math::DVec2;
use stencil_media::{Svg, SvgFonts};

use super::{Clip, Core, Import, Measure, Paste};
use crate::{
	doc::Doc,
	geom::DRect,
	model::{
		Align, Asset, AssetId, BoldSpans, Change, Id, Image, Kind, Op, Shape, Snapshot, Styled, Text,
		TextStyle, ZIndex, sanitize,
	},
};

/// The offset of a duplicate, and of a paste over its visible original.
pub const OFFSET: DVec2 = DVec2::new(16.0, 16.0);

/// The longest side a pasted picture keeps, px: a larger one is halved
/// until it fits (every picture a canvas shows is stored and synced with
/// it).
pub const MAX_PICTURE_SIDE: u32 = 4096;

/// The largest image a paste decodes to re-encode or scale it.
const DECODE_LIMITS: Limits = Limits { side: 32_768, pixels: 1 << 28 };

/// Room between pictures pasted together, page units before fitting.
const PICTURE_GAP: f64 = 16.0;

/// The widest a pasted single line runs before it wraps, in its font
/// size: about 75 characters.
const TEXT_WRAP_EM: f64 = 40.0;

/// How far below the view's top edge a tall pasted text starts, view px.
const TEXT_TOP: f64 = 40.0;

/// The attribute carrying a clip in the HTML flavor ([`Clip::html`]).
const HTML_ATTR: &str = "data-stencil-canvas-clip";

/// The [`super::CLIP_TYPE`] payload.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipData {
	/// The shapes, parents before children; top-level ones have no parent
	/// and their page placement, back to front.
	pub shapes: Vec<Shape>,
	/// The assets they show.
	#[serde(default)]
	pub assets: Vec<Asset>,
	/// Their page bounds when copied.
	pub bounds: DRect,
}

impl ClipData {
	const fn bounds(&self) -> DRect {
		self.bounds
	}

	/// The top-level shapes' ids.
	fn roots(&self) -> Vec<Id> {
		let ids: HashSet<Id> = self.shapes.iter().map(|s| s.id).collect();
		self
			.shapes
			.iter()
			.filter(|s| s.parent.is_none_or(|p| !ids.contains(&p)))
			.map(|s| s.id)
			.collect()
	}
}

impl Clip {
	/// The clip as an HTML fragment: its text, carrying the clip itself in
	/// an attribute, for pasteboards that hold no custom flavors (the web's
	/// Clipboard API). [`Clip::from_html`] reads it back.
	#[must_use]
	pub fn html(&self) -> String {
		let text = self.text.as_deref().unwrap_or_default();
		let mut html = String::with_capacity(self.data.len() * 4 / 3 + text.len() + 64);
		html.push_str("<div ");
		html.push_str(HTML_ATTR);
		html.push_str("=\"");
		STANDARD.encode_string(&self.data, &mut html);
		html.push_str("\">");
		for c in text.chars() {
			match c {
				'&' => html.push_str("&amp;"),
				'<' => html.push_str("&lt;"),
				'>' => html.push_str("&gt;"),
				'\n' => html.push_str("<br>"),
				c => html.push(c),
			}
		}
		html.push_str("</div>");
		html
	}

	/// The [`super::CLIP_TYPE`] bytes an HTML flavor carries
	/// ([`Clip::html`], whatever markup the browser wrapped it in); `None`
	/// when it carries none.
	#[must_use]
	pub fn from_html(html: &str) -> Option<Vec<u8>> {
		let start = html.find(HTML_ATTR)? + HTML_ATTR.len();
		let rest = html[start..].trim_start().strip_prefix('=')?.trim_start();
		let quote = rest.chars().next().filter(|q| matches!(q, '"' | '\''))?;
		let value = &rest[1..];
		let value = &value[..value.find(quote)?];
		STANDARD.decode(value.trim()).ok()
	}
}

/// A picture to paste: an encoded image file and the size it shows at.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
	/// The encoded file.
	pub bytes:  Vec<u8>,
	/// Its media type (`image/png`).
	pub mime:   String,
	/// Pixel width.
	pub width:  u32,
	/// Pixel height.
	pub height: u32,
	/// The size it shows at, page units: its pixels over its stated density
	/// (a Retina screenshot shows at half its pixels), before a paste fits
	/// it to the view.
	pub size:   DVec2,
}

/// An image file read for a paste ([`Decoded::read`]): a picture, or an SVG
/// document the host draws first.
#[derive(Clone, Debug)]
pub enum Decoded {
	/// Ready to paste.
	Picture(Picture),
	/// To draw, then paste ([`SvgPicture`]).
	Svg(SvgPicture),
}

impl Decoded {
	/// An image file: PNG, JPEG, GIF and WebP pictures as they are, other
	/// raster formats re-encoded as PNG, one longer than
	/// [`MAX_PICTURE_SIDE`] scaled down to it; SVG to draw, its text in
	/// `fonts`. `None` when `bytes` are no image.
	#[must_use]
	pub fn read(bytes: Vec<u8>, fonts: &SvgFonts) -> Option<Self> {
		match Format::sniff(&bytes) {
			Some(format) => Picture::raster(bytes, format).map(Self::Picture),
			None => std::str::from_utf8(&bytes)
				.ok()
				.and_then(|text| SvgPicture::parse(text, fonts))
				.map(Self::Svg),
		}
	}
}

/// SVG markup to paste as a picture once drawn: the host draws [`Self::svg`]
/// over [`Self::pixels`] ([`stencil_ui::Document::picture_for`]) and pastes
/// [`Picture::drawn`].
#[derive(Clone, Debug)]
pub struct SvgPicture {
	/// The document.
	pub svg:    Svg,
	/// The pixel grid it draws over: twice its size, for sharp zooming,
	/// within [`MAX_PICTURE_SIDE`].
	pub pixels: [u32; 2],
	/// The size it shows at, page units: its own.
	pub size:   DVec2,
}

impl SvgPicture {
	/// SVG markup (a file's, or text copied from a design tool), its text in
	/// `fonts` (the document's); `None` when `text` is no SVG document or
	/// has no size.
	#[must_use]
	pub fn parse(text: &str, fonts: &SvgFonts) -> Option<Self> {
		let t = text.trim_start();
		let svg = t.starts_with("<svg")
			|| (t.starts_with("<?xml") || t.starts_with("<!DOCTYPE svg") || t.starts_with("<!--"))
				&& t.contains("<svg");
		if !svg {
			return None;
		}
		let svg = Svg::parse(t.as_bytes(), Some(fonts))
			.inspect_err(|error| tracing::debug!(%error, "pasted SVG did not parse"))
			.ok()?;
		let size = svg.size();
		let (w, h) = (size.w, size.h);
		let side = f64::from(w.max(h));
		if !(side.is_finite() && side > 0.0) {
			return None;
		}
		let scale = 2.0_f64.min(f64::from(MAX_PICTURE_SIDE) / side) as f32;
		let pixels = svg.pixel_size(scale)?;
		Some(Self { svg, pixels, size: DVec2::new(f64::from(w), f64::from(h)) })
	}
}

impl Picture {
	/// The premultiplied `pixels` an [`SvgPicture`] drew as a PNG picture
	/// showing at its `size`.
	#[must_use]
	pub fn drawn(pixels: PremulBitmap, size: DVec2) -> Option<Self> {
		let bitmap = pixels.unpremultiply();
		encode(bitmap.width, bitmap.height, &bitmap.pixels, size, false)
	}

	/// A bitmap (a pasteboard's, `scale` pixels per point) as a PNG picture.
	#[must_use]
	pub fn bitmap(width: u32, height: u32, scale: f64, pixels: &[Rgba8]) -> Option<Self> {
		if width == 0 || height == 0 || pixels.len() != width as usize * height as usize {
			return None;
		}
		let scale = if scale.is_finite() && scale > 0.0 {
			scale
		} else {
			1.0
		};
		let size = DVec2::new(f64::from(width), f64::from(height)) / scale;
		encode(width, height, pixels, size, false)
	}

	/// A raster file: kept when the canvas and browsers show it and it fits,
	/// else decoded and re-encoded.
	fn raster(bytes: Vec<u8>, format: Format) -> Option<Self> {
		let info = stencil_image::info(&bytes)
			.inspect_err(|error| tracing::debug!(%error, "pasted image unreadable"))
			.ok()?;
		if info.width == 0 || info.height == 0 {
			return None;
		}
		// Screenshots state their density: 144 dpi is a 2× Retina capture.
		// Cameras' 300 dpi says nothing about how big to show the photo.
		let per_point = match format {
			Format::Png | Format::Tiff => f64::from(info.screen_scale()),
			_ => 1.0,
		};
		let size = DVec2::new(f64::from(info.width), f64::from(info.height)) / per_point;
		let shown = stencil_filetype::clipboard::supports_picture(format.file_type());
		if shown && info.width.max(info.height) <= MAX_PICTURE_SIDE {
			let mime = format.file_type().mime().to_owned();
			return Some(Self { bytes, mime, width: info.width, height: info.height, size });
		}
		let bitmap = stencil_image::decode(format, &bytes, DECODE_LIMITS)
			.inspect_err(|error| tracing::debug!(%error, "pasted image did not decode"))
			.ok()?;
		encode(bitmap.width, bitmap.height, &bitmap.pixels, size, format == Format::Jpeg)
	}
}

/// Straight-alpha `pixels` as a picture showing at `size`: halved until
/// within [`MAX_PICTURE_SIDE`], then encoded as JPEG (`jpeg`, a photo) or
/// PNG.
fn encode(width: u32, height: u32, pixels: &[Rgba8], size: DVec2, jpeg: bool) -> Option<Picture> {
	let shrunk;
	let (width, height, pixels) = if width.max(height) > MAX_PICTURE_SIDE {
		let source = Bitmap { width, height, pixels: pixels.to_vec() };
		let mut half = stencil_image::halve_premul(&source);
		while half.width.max(half.height) > MAX_PICTURE_SIDE {
			half = stencil_image::halve(&half);
		}
		shrunk = half
			.pixels
			.iter()
			.map(|p| p.unpremultiply())
			.collect::<Vec<_>>();
		(half.width, half.height, shrunk.as_slice())
	} else {
		(width, height, pixels)
	};
	let mut bytes = Vec::new();
	let written = if jpeg {
		stencil_image::encode_jpeg(width, height, pixels, 90, &mut bytes)
	} else {
		stencil_image::encode_png(width, height, pixels, &mut bytes)
	};
	written
		.inspect_err(|error| tracing::debug!(%error, "pasted image not encoded"))
		.ok()?;
	let mime = if jpeg { Format::Jpeg } else { Format::Png }
		.file_type()
		.mime()
		.to_owned();
	Some(Picture { bytes, mime, width, height, size })
}

/// Where a paste lands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spot {
	/// The editor decides (see the module docs).
	Auto,
	/// Centered at this page point.
	At(DVec2),
	/// A clip exactly where it was copied; anything else as [`Spot::Auto`].
	InPlace,
}

/// The selection with everything inside it, the assets it shows and the
/// bindings internal to it, top-level shapes placed on the page.
#[must_use]
pub fn gather(core: &Core, ids: &[Id]) -> Option<ClipData> {
	let mut roots = core.roots(ids);
	if roots.is_empty() {
		return None;
	}
	roots.sort_by_key(|&id| core.doc.depth(id));
	let mut order: Vec<Id> = Vec::new();
	for &root in &roots {
		order.extend(core.subtree(root));
	}
	let set: HashSet<Id> = order.iter().copied().collect();
	// Top-level keys in paint order, whatever groups they came from.
	let root_keys: HashMap<Id, ZIndex> = roots
		.iter()
		.copied()
		.zip(ZIndex::n_between(None, None, roots.len()))
		.collect();
	let mut assets: Vec<Asset> = Vec::new();
	let mut shapes = Vec::with_capacity(order.len());
	for &id in &order {
		let Some(shape) = core.doc.shape(id) else {
			continue;
		};
		let mut s = shape.clone();
		if roots.contains(&id) {
			let m = core.doc.transform(id);
			s.parent = None;
			s.x = m.translation.x;
			s.y = m.translation.y;
			s.rotation = m.matrix2.x_axis.y.atan2(m.matrix2.x_axis.x);
			s.index = root_keys[&id].clone();
		}
		match &mut s.kind {
			Kind::Arrow(a) => {
				for end in [&mut a.start, &mut a.end] {
					if end.bind.is_some_and(|b| !set.contains(&b.target)) {
						end.bind = None;
					}
				}
			},
			Kind::Image(i) => {
				if !assets.iter().any(|a| a.id == i.asset)
					&& let Some(asset) = core.doc.asset(i.asset)
				{
					assets.push(asset.clone());
				}
			},
			_ => {},
		}
		shapes.push(s);
	}
	let b = roots
		.iter()
		.map(|&id| core.doc.bounds(id))
		.reduce(|a, b| a.union(&b))
		.unwrap_or_default();
	Some(ClipData { shapes, assets, bounds: b })
}

/// The text a clip's shapes show, one block per line group.
fn plain(shapes: &[Shape]) -> Option<String> {
	let texts: Vec<&str> = shapes
		.iter()
		.filter_map(|s| s.kind.text())
		.map(str::trim)
		.filter(|t| !t.is_empty())
		.collect();
	(!texts.is_empty()).then(|| texts.join("\n"))
}

/// `ids` (with what is inside them) as a clip.
fn clip(core: &Core, ids: &[Id]) -> Option<Clip> {
	let data = gather(core, ids)?;
	Some(Clip {
		text:   plain(&data.shapes),
		bounds: data.bounds(),
		ids:    data.roots(),
		data:   serde_json::to_vec(&data).expect("clips always serialize"),
	})
}

/// The selection as a clip; `None` when nothing is selected.
#[must_use]
pub fn copy(core: &Core) -> Option<Clip> {
	clip(core, &core.selection)
}

/// The selection's unlocked shapes: what a cut or duplicate takes.
fn unlocked(core: &Core) -> Vec<Id> {
	core
		.roots(&core.selection)
		.into_iter()
		.filter(|&id| !core.locked(id))
		.collect()
}

/// Copies the selection's unlocked shapes and deletes them, as one undo
/// step; `None` when none is selected.
pub fn cut(core: &mut Core) -> Option<Clip> {
	let ids = unlocked(core);
	let clip = clip(core, &ids)?;
	core.mark();
	core.delete(&ids);
	core.mark();
	Some(clip)
}

/// Inserts `shapes` (top-level ones placed on the page) moved by `offset`
/// with `assets`, as one undo step selecting the top-level ones; their new
/// ids.
pub fn insert(core: &mut Core, shapes: &[Shape], assets: &[Asset], offset: DVec2) -> Vec<Id> {
	core.mark();
	let landed = place(core, shapes, assets, offset);
	core.mark();
	landed
}

/// [`insert`] inside the open undo step (an ⌥-drag's copies undo with
/// the drag). Remembers the top-level shapes as copies of the ones they
/// were made from, for the next duplicate or paste to step on from.
pub fn place(core: &mut Core, shapes: &[Shape], assets: &[Asset], offset: DVec2) -> Vec<Id> {
	let map: HashMap<Id, Id> = shapes.iter().map(|s| (s.id, core.ids.mint())).collect();
	let parent = core
		.focus
		.filter(|&f| matches!(core.doc.shape(f).map(|s| &s.kind), Some(Kind::Group)));
	let to_parent = core.parent_transform(parent).inverse();
	let turn = core.page_rotation(parent);
	let mut roots: Vec<&Shape> = shapes
		.iter()
		.filter(|s| s.parent.is_none_or(|p| !map.contains_key(&p)))
		.collect();
	roots.sort_by(|a, b| a.index.cmp(&b.index).then(a.id.cmp(&b.id)));
	let top = core
		.doc
		.children(parent)
		.last()
		.and_then(|&id| core.doc.shape(id));
	let keys = ZIndex::n_between(top.map(|s| &s.index), None, roots.len());
	let root_keys: HashMap<Id, ZIndex> = roots.iter().map(|s| s.id).zip(keys).collect();
	let mut ops: Vec<Op> = Vec::with_capacity(assets.len() + shapes.len());
	for asset in assets {
		let new = core.doc.asset(asset.id).is_none()
			&& !ops
				.iter()
				.any(|op| matches!(op, Op::PutAsset(a) if a.id == asset.id));
		if new {
			ops.push(Op::PutAsset(asset.clone()));
		}
	}
	let mut landed = Vec::new();
	for s in shapes {
		let mut n = s.clone();
		n.id = map[&s.id];
		if let Some(index) = root_keys.get(&s.id) {
			let at = to_parent.transform_point2(DVec2::new(s.x, s.y) + offset);
			n.parent = parent;
			n.index = index.clone();
			n.x = at.x;
			n.y = at.y;
			n.rotation = s.rotation - turn;
			n.locked = false;
			landed.push(n.id);
		} else {
			n.parent = s.parent.map(|p| map[&p]);
		}
		if let Kind::Arrow(a) = &mut n.kind {
			for end in [&mut a.start, &mut a.end] {
				end.bind = end.bind.and_then(|mut b| {
					b.target = *map.get(&b.target)?;
					Some(b)
				});
			}
		}
		ops.push(Op::Put(n));
	}
	core.commit(Change { ops });
	landed.sort_by_key(|&id| core.doc.depth(id));
	core.copies = Some((roots.iter().map(|s| s.id).collect(), landed.clone()));
	core.set_selection(landed.clone());
	landed
}

/// Whether `a` and `b` hold the same ids.
fn same(a: &[Id], b: &[Id]) -> bool {
	a.len() == b.len() && a.iter().all(|id| b.contains(id))
}

/// The page bounds of `ids` together; `None` when any is gone.
fn bounds_of(core: &Core, ids: &[Id]) -> Option<DRect> {
	ids.iter()
		.map(|&id| core.doc.shape(id).map(|_| core.doc.bounds(id)))
		.reduce(|a, b| Some(a?.union(&b?)))
		.flatten()
}

/// Duplicates the selection's unlocked shapes as one undo step, by the
/// step from the last copies' originals to them when the selection is
/// those copies, else by [`OFFSET`]; the copies' ids (selected).
pub fn duplicate(core: &mut Core) -> Vec<Id> {
	let ids = unlocked(core);
	let Some(data) = gather(core, &ids) else {
		return Vec::new();
	};
	let step = core
		.copies
		.as_ref()
		.filter(|(_, copies)| same(copies, &ids))
		.and_then(|(from, copies)| {
			Some(bounds_of(core, copies)?.center() - bounds_of(core, from)?.center())
		})
		.filter(|step| step.length_squared() > 1e-6);
	insert(core, &data.shapes, &data.assets, step.unwrap_or(OFFSET))
}

/// Pastes what `paste` holds at `spot`; whether anything landed.
pub fn paste(core: &mut Core, paste: Paste, spot: Spot, measure: &mut dyn Measure) -> bool {
	let point = match spot {
		Spot::At(p) => p,
		Spot::Auto | Spot::InPlace => core.page(core.view * 0.5),
	};
	match paste {
		Paste::Clip(bytes) => paste_clip(core, &bytes, spot),
		Paste::Shapes(import) => paste_shapes(core, import, point, measure),
		Paste::Text(text) => paste_text(core, &text, point, measure),
		Paste::Pictures(pictures) => paste_pictures(core, pictures, point),
	}
}

/// Pastes a clip's bytes at `spot` (see the module docs).
fn paste_clip(core: &mut Core, bytes: &[u8], spot: Spot) -> bool {
	let Ok(mut data) = serde_json::from_slice::<ClipData>(bytes) else {
		tracing::debug!("pasted clip did not decode");
		return false;
	};
	sanitize::shapes(&mut data.shapes);
	data.bounds = data.bounds.to_array().map(sanitize::coord).into();
	if data.shapes.is_empty() {
		return false;
	}
	let bounds = data.bounds();
	let visible = core.camera.visible(core.view);
	let offset = match spot {
		Spot::At(p) => p - bounds.center(),
		Spot::InPlace => DVec2::ZERO,
		Spot::Auto if !bounds.touches(&visible) => visible.center() - bounds.center(),
		Spot::Auto => {
			let originals = data.roots();
			let last = core
				.copies
				.as_ref()
				.filter(|(from, _)| same(from, &originals))
				.and_then(|(_, copies)| bounds_of(core, copies));
			match last {
				Some(last) => last.center() + OFFSET - bounds.center(),
				None if originals.iter().any(|&id| core.doc.shape(id).is_some()) => OFFSET,
				None => DVec2::ZERO,
			}
		},
	};
	!insert(core, &data.shapes, &data.assets, offset).is_empty()
}

/// Centers imported shapes at `at`, fitting text boxes that autosize or
/// that the source left without a height.
fn paste_shapes(core: &mut Core, mut import: Import, at: DVec2, measure: &mut dyn Measure) -> bool {
	if import.shapes.is_empty() {
		return false;
	}
	import.fit_text(core.doc.meta().look, measure);
	let Import { shapes, assets } = import;
	let probe = Doc::new(Snapshot { shapes: shapes.clone(), ..Snapshot::default() });
	let bounds = probe
		.children(None)
		.iter()
		.map(|&id| probe.bounds(id))
		.reduce(|a, b| a.union(&b))
		.unwrap_or_default();
	!insert(core, &shapes, &assets, at - bounds.center()).is_empty()
}

/// `text` with its line endings and tabs as text boxes show them and no
/// trailing blank space.
fn clean(text: &str) -> String {
	text
		.replace("\r\n", "\n")
		.replace('\r', "\n")
		.replace('\t', "    ")
		.trim_end()
		.to_owned()
}

/// A text box holding `text`, centered at page point `at`: as wide as its
/// longest line up to a reading width (a single line) or most of the view
/// (several lines; wider text wraps in a fixed-width box), its top kept in
/// view. Several or wrapped lines align to the start, as they read.
fn paste_text(core: &mut Core, text: &str, at: DVec2, measure: &mut dyn Measure) -> bool {
	let text = clean(text);
	if text.trim().is_empty() {
		return false;
	}
	let mut style = TextStyle { size: core.style.text.size.max(12.0), ..core.style.text };
	let look = core.doc.meta().look;
	let visible = core.camera.visible(core.view);
	let room = (visible.w * 0.9).max(200.0);
	let lines = text.contains('\n');
	let wrap = if lines {
		room
	} else {
		(f64::from(style.size) * TEXT_WRAP_EM).min(room)
	};
	let natural = measure.measure(Styled::plain(&text, &style), look, None);
	if lines || natural.x > wrap {
		style.align = Align::Start;
	}
	let (w, h, autosize) = if natural.x > wrap {
		let wrapped = measure.measure(Styled::plain(&text, &style), look, Some(wrap));
		(wrap, wrapped.y.max(1.0), false)
	} else {
		(natural.x.max(1.0), natural.y.max(1.0), true)
	};
	let top = visible.y + TEXT_TOP / core.camera.zoom;
	let center = at.with_y(at.y.max(top + h * 0.5));
	let kind = Kind::Text(Text { text, w, h, style, bold: BoldSpans::NONE, autosize });
	let shape = core.new_shape(kind, DVec2::ZERO);
	let placed = Shape { x: -w * 0.5, y: -h * 0.5, parent: None, rotation: 0.0, ..shape };
	!insert(core, &[placed], &[], center).is_empty()
}

/// Top-left corners for boxes of `sizes` in rows of ⌈√n⌉, each row as tall
/// as its tallest box, `gap` apart; with the layout's size.
fn grid(sizes: &[DVec2], gap: f64) -> (Vec<DVec2>, DVec2) {
	let columns = (sizes.len() as f64).sqrt().ceil().max(1.0) as usize;
	let mut corners = Vec::with_capacity(sizes.len());
	let mut extent = DVec2::ZERO;
	let mut y = 0.0;
	for row in sizes.chunks(columns) {
		let mut x = 0.0;
		for size in row {
			corners.push(DVec2::new(x, y));
			x += size.x + gap;
		}
		let tallest = row.iter().map(|s| s.y).fold(0.0, f64::max);
		extent = DVec2::new(extent.x.max(x - gap), y + tallest);
		y += tallest + gap;
	}
	(corners, extent)
}

/// Pictures laid out in a grid centered at page point `at`, at their own
/// size unless the view has less room (half the view for one picture, most
/// of it for several), as one undo step.
fn paste_pictures(core: &mut Core, pictures: Vec<Picture>, at: DVec2) -> bool {
	let pictures: Vec<Picture> = pictures
		.into_iter()
		.filter(|p| {
			!p.bytes.is_empty()
				&& p.width > 0
				&& p.height > 0
				&& p.size.is_finite()
				&& p.size.min_element() > 0.0
		})
		.collect();
	if pictures.is_empty() {
		return false;
	}
	let sizes: Vec<DVec2> = pictures.iter().map(|p| p.size).collect();
	let (corners, extent) = grid(&sizes, PICTURE_GAP);
	let share = if pictures.len() == 1 { 0.5 } else { 0.8 };
	let room = core.view / core.camera.zoom * share;
	let fit = (room.x / extent.x).min(room.y / extent.y).min(1.0);
	let origin = at - extent * fit * 0.5;
	let keys = ZIndex::n_between(None, None, pictures.len());
	let mut assets: Vec<Asset> = Vec::with_capacity(pictures.len());
	let mut shapes = Vec::with_capacity(pictures.len());
	for ((picture, corner), index) in pictures.into_iter().zip(corners).zip(keys) {
		let id = AssetId::of(&picture.bytes);
		if !assets.iter().any(|a| a.id == id) {
			assets.push(Asset {
				id,
				mime: picture.mime,
				width: picture.width,
				height: picture.height,
				bytes: Arc::from(picture.bytes),
			});
		}
		let size = picture.size * fit;
		let kind = Kind::Image(Image { asset: id, w: size.x, h: size.y, crop: None });
		let shape = core.new_shape(kind, DVec2::ZERO);
		let p = origin + corner * fit;
		shapes.push(Shape { x: p.x, y: p.y, parent: None, rotation: 0.0, index, ..shape });
	}
	!insert(core, &shapes, &assets, DVec2::ZERO).is_empty()
}

#[cfg(test)]
pub(super) mod tests {
	use stencil_text::FontSystem;

	use super::*;
	use crate::{
		editor::{Command, Editor},
		model::{FORMAT, Form, Geo, Label, Look, Stroke},
		test_gpu,
	};

	/// SVG fonts of a registry without registered faces.
	fn fonts() -> SvgFonts {
		SvgFonts::from_system(FontSystem::new())
	}

	/// Measures monospaced text: 0.6 em per char, 1.2 em per line, wrapping
	/// at the width.
	struct Mono;

	impl Measure for Mono {
		fn measure(&mut self, text: Styled<'_>, _: Look, width: Option<f64>) -> DVec2 {
			let Styled { text, style, .. } = text;
			let size = f64::from(style.size);
			let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(0) as f64;
			let lines = text.lines().count().max(1) as f64;
			let w = longest * size * 0.6;
			match width {
				Some(wrap) if w > wrap => DVec2::new(wrap, (w / wrap).ceil() * lines * size * 1.2),
				_ => DVec2::new(w, lines * size * 1.2),
			}
		}
	}

	/// A 100×100 box at (`x`, `y`).
	fn rect(id: u64, x: f64, y: f64) -> Shape {
		let index = ZIndex::n_between(None, None, 10)[id as usize].clone();
		let geo = Geo {
			form:       Form::Rect,
			w:          100.0,
			h:          100.0,
			stroke:     Stroke::default(),
			fill:       None,
			label:      Label::default(),
			fill_style: Default::default(),
			grown:      DVec2::ZERO,
		};
		Shape { x, y, ..Shape::new(Id(id), index, Kind::Geo(geo)) }
	}

	/// An editor over `shapes` with an identity camera on a 1280×800 view.
	fn editor(shapes: Vec<Shape>) -> Editor {
		Editor::new(Snapshot { format: FORMAT, shapes, ..Snapshot::default() }, 7)
	}

	/// The one selected shape.
	fn only(ed: &Editor) -> &Shape {
		assert_eq!(ed.selection().len(), 1, "one selected");
		ed.doc().shape(ed.selection()[0]).expect("selected shape")
	}

	fn at(shape: &Shape) -> DVec2 {
		DVec2::new(shape.x.round(), shape.y.round())
	}

	/// Moves `id` to (`x`, `y`) as another edit would.
	fn move_to(ed: &mut Editor, id: Id, x: f64, y: f64) {
		let shape = ed.doc().shape(id).expect("shape").clone();
		ed.core
			.commit(Change { ops: vec![Op::Put(Shape { x, y, ..shape })] });
		ed.core.mark();
	}

	#[test]
	fn imported_autosized_text_fits_its_text() {
		let mut ed = editor(Vec::new());
		let style = TextStyle::default();
		let text = Text {
			text: "hello".into(),
			w: 0.0,
			h: 0.0,
			style,
			autosize: true,
			bold: BoldSpans::NONE,
		};
		let shapes = vec![Shape::new(Id(1), ZIndex::first(), Kind::Text(text))];
		let import = Import { shapes, assets: Vec::new() };
		assert!(ed.paste(Paste::Shapes(import), None, &mut Mono));
		let Kind::Text(t) = &only(&ed).kind else {
			panic!("expected text")
		};
		let em = f64::from(style.size);
		assert_eq!((t.w, t.h), (5.0 * em * 0.6, em * 1.2));
	}

	#[test]
	fn imported_fixed_width_text_takes_the_height_it_wraps_to() {
		let mut ed = editor(Vec::new());
		let style = TextStyle::default();
		let text = Text {
			text: "hello".into(),
			w: 18.0,
			h: 0.0,
			style,
			autosize: false,
			bold: BoldSpans::NONE,
		};
		let shapes = vec![Shape::new(Id(1), ZIndex::first(), Kind::Text(text))];
		let import = Import { shapes, assets: Vec::new() };
		assert!(ed.paste(Paste::Shapes(import), None, &mut Mono));
		let Kind::Text(t) = &only(&ed).kind else {
			panic!("expected text")
		};
		// Five letters 0.6 em wide wrap into three 1-em rows.
		let em = f64::from(style.size);
		assert_eq!((t.w, t.h), (18.0, 3.0 * em * 1.2));
	}

	#[test]
	fn a_cut_is_one_step_and_pastes_back_where_it_was() {
		let mut ed = editor(vec![rect(1, 100.0, 100.0), rect(2, 400.0, 100.0)]);
		ed.select(&[Id(1)]);
		let clip = ed.cut().expect("cut");
		assert!(ed.doc().shape(Id(1)).is_none());
		assert!(ed.run(Command::Undo));
		assert!(ed.doc().shape(Id(1)).is_some(), "one undo brings it back");
		assert!(ed.run(Command::Redo));
		assert!(ed.paste(Paste::Clip(clip.data.clone()), None, &mut Mono));
		assert_eq!(at(only(&ed)), DVec2::new(100.0, 100.0), "where it was cut from");
		assert!(ed.paste(Paste::Clip(clip.data), None, &mut Mono));
		assert_eq!(at(only(&ed)), DVec2::new(116.0, 116.0), "the next one steps aside");
	}

	#[test]
	fn pastes_cascade_from_the_last_one_wherever_it_went() {
		let mut ed = editor(vec![rect(1, 100.0, 100.0)]);
		ed.select(&[Id(1)]);
		let clip = ed.copy().expect("copy");
		let paste = |ed: &mut Editor| {
			assert!(ed.paste(Paste::Clip(clip.data.clone()), None, &mut Mono));
			(ed.selection()[0], at(only(ed)))
		};
		assert_eq!(paste(&mut ed).1, DVec2::new(116.0, 116.0));
		let (second, place) = paste(&mut ed);
		assert_eq!(place, DVec2::new(132.0, 132.0));
		move_to(&mut ed, second, 500.0, 300.0);
		assert_eq!(paste(&mut ed).1, DVec2::new(516.0, 316.0));
	}

	#[test]
	fn a_clip_out_of_view_lands_centered_unless_pasted_in_place() {
		let mut ed = editor(vec![rect(1, 100.0, 100.0)]);
		ed.select(&[Id(1)]);
		let clip = ed.copy().expect("copy");
		ed.core.camera.origin = DVec2::new(5000.0, 5000.0);
		assert!(ed.paste(Paste::Clip(clip.data.clone()), None, &mut Mono));
		assert_eq!(at(only(&ed)), DVec2::new(5590.0, 5350.0), "centered in the view");
		assert!(ed.paste_in_place(Paste::Clip(clip.data), &mut Mono));
		assert_eq!(at(only(&ed)), DVec2::new(100.0, 100.0), "exactly where it was copied");
	}

	#[test]
	fn a_duplicate_repeats_how_far_its_copy_was_moved() {
		let mut ed = editor(vec![rect(1, 100.0, 100.0)]);
		ed.select(&[Id(1)]);
		assert!(ed.run(Command::Duplicate));
		let copy = ed.selection()[0];
		assert_eq!(at(only(&ed)), DVec2::new(116.0, 116.0));
		move_to(&mut ed, copy, 300.0, 100.0);
		assert!(ed.run(Command::Duplicate));
		assert_eq!(at(only(&ed)), DVec2::new(500.0, 100.0), "the pattern continues");
		assert!(ed.run(Command::Duplicate));
		assert_eq!(at(only(&ed)), DVec2::new(700.0, 100.0));
		ed.select(&[Id(1)]);
		assert!(ed.run(Command::Duplicate));
		assert_eq!(at(only(&ed)), DVec2::new(116.0, 116.0), "another selection starts over");
	}

	#[test]
	fn locked_shapes_stay_out_of_cuts_and_duplicates_and_copies_paste_unlocked() {
		let locked = Shape { locked: true, ..rect(2, 400.0, 100.0) };
		let mut ed = editor(vec![rect(1, 100.0, 100.0), locked]);
		ed.core.set_selection(vec![Id(1), Id(2)]);
		let clip = ed.cut().expect("cut");
		assert_eq!(clip.ids, [Id(1)], "the clip holds what the cut took");
		assert!(ed.doc().shape(Id(2)).is_some());
		ed.core.set_selection(vec![Id(2)]);
		assert!(!ed.run(Command::Duplicate), "a locked shape does not duplicate");
		let clip = ed.copy().expect("copy");
		assert!(ed.paste(Paste::Clip(clip.data), None, &mut Mono));
		assert!(!only(&ed).locked, "a pasted copy can be moved");
	}

	#[test]
	fn a_paste_into_an_entered_group_lands_in_it() {
		let mut ed =
			editor(vec![rect(1, 100.0, 100.0), rect(2, 300.0, 100.0), rect(3, 600.0, 400.0)]);
		ed.select(&[Id(3)]);
		let clip = ed.copy().expect("copy");
		ed.select(&[Id(1), Id(2)]);
		assert!(ed.run(Command::Group));
		let group = ed.selection()[0];
		ed.core.focus = Some(group);
		assert!(ed.paste(Paste::Clip(clip.data), None, &mut Mono));
		let pasted = ed.selection()[0];
		assert_eq!(ed.doc().shape(pasted).expect("pasted").parent, Some(group));
		let frame = ed.core.page_frame(pasted).expect("frame");
		assert_eq!((frame.x.round(), frame.y.round()), (616.0, 416.0), "placed on the page");
	}

	fn picture(w: u32, h: u32, fill: u8) -> Picture {
		Picture {
			bytes:  vec![fill; 8],
			mime:   "image/png".into(),
			width:  w,
			height: h,
			size:   DVec2::new(f64::from(w), f64::from(h)),
		}
	}

	#[test]
	fn pictures_land_in_a_grid_around_the_point_as_one_step() {
		let mut ed = editor(Vec::new());
		let pictures = vec![picture(100, 50, 1), picture(60, 60, 2), picture(100, 50, 1)];
		let point = DVec2::new(640.0, 400.0);
		assert!(ed.paste(Paste::Pictures(pictures), Some(point), &mut Mono));
		let landed = ed.selection().to_vec();
		assert_eq!(landed.len(), 3);
		let frames: Vec<DRect> = landed
			.iter()
			.filter_map(|&id| ed.core.page_frame(id))
			.collect();
		for (i, a) in frames.iter().enumerate() {
			for b in &frames[i + 1..] {
				assert!(!a.outset(-1.0).touches(&b.outset(-1.0)), "{a:?} overlaps {b:?}");
			}
		}
		let all = frames.iter().fold(frames[0], |u, f| u.union(f));
		assert!((all.center() - point).length() < 1e-6, "centered: {all:?}");
		assert_eq!((all.w, all.h), (176.0, 126.0), "two per row, at their size");
		assert_eq!(ed.doc().records().assets().len(), 2, "the same picture is stored once");
		assert!(ed.run(Command::Undo));
		assert_eq!(ed.doc().records().shapes().len(), 0, "one step");
	}

	/// A clipboard PNG with the image viewer's pixels per point.
	fn png_at(w: u32, h: u32, scale: f64) -> Vec<u8> {
		let mut png = Vec::new();
		let pixels = vec![Rgba8::new(1, 2, 3, 255); (w * h) as usize];
		stencil_image::encode_png_at_scale(w, h, &pixels, scale, &mut png).expect("encodes");
		png
	}

	#[test]
	fn a_retina_screenshot_shows_at_its_point_size() {
		let shot = decode(png_at(400, 200, 2.0));
		assert_eq!((shot.width, shot.height, shot.size), (400, 200, DVec2::new(200.0, 100.0)));
		assert_eq!(decode(png_at(400, 200, 1.0)).size, DVec2::new(400.0, 200.0));
		assert_eq!(decode(png_at(400, 200, 4.0)).size, DVec2::new(100.0, 50.0));
		let mut ed = editor(Vec::new());
		assert!(ed.paste(Paste::Pictures(vec![shot]), None, &mut Mono));
		let Kind::Image(image) = &only(&ed).kind else {
			panic!("an image")
		};
		assert_eq!((image.w, image.h), (200.0, 100.0));
	}

	#[test]
	fn foreign_and_huge_pictures_are_reencoded_to_fit() {
		let pixels = vec![Rgba8::new(9, 9, 9, 255); 5000 * 2];
		let mut bmp = Vec::new();
		stencil_image::encode_bmp(5000, 2, &pixels, &mut bmp).expect("encodes");
		let picture = decode(bmp);
		assert_eq!(picture.mime, "image/png");
		assert_eq!((picture.width, picture.height), (2500, 1), "halved to fit");
		assert_eq!(picture.size, DVec2::new(5000.0, 2.0), "it still shows at its size");
		assert!(Decoded::read(b"not a picture".to_vec(), &fonts()).is_none());
	}

	/// A raster image file read as a ready picture.
	fn decode(bytes: Vec<u8>) -> Picture {
		match Decoded::read(bytes, &fonts()) {
			Some(Decoded::Picture(picture)) => picture,
			other => panic!("not a ready picture: {other:?}"),
		}
	}

	/// Draws on the GPU.
	#[cfg_attr(not(target_os = "macos"), test)]
	pub(crate) fn svg_markup_draws_at_twice_its_size() {
		let svg = r#"<?xml version="1.0"?>
			<svg xmlns="http://www.w3.org/2000/svg" width="30" height="10"><rect width="30" height="10"/></svg>"#;
		let Some(Decoded::Svg(svg)) = Decoded::read(svg.as_bytes().to_vec(), &fonts()) else {
			panic!("an SVG to draw")
		};
		assert_eq!((svg.pixels, svg.size), ([60, 20], DVec2::new(30.0, 10.0)));
		let gpu = test_gpu::device().expect("GPU");
		let mut renderer = stencil_ui::gfx::Renderer::new(&gpu);
		let request = stencil_ui::picture::Picture::new(svg.svg, svg.pixels);
		let pixels =
			stencil_ui::picture::render(&gpu, &mut renderer, &mut FontSystem::new(), &request)
				.expect("drawn");
		let picture = Picture::drawn(pixels, svg.size).expect("a picture");
		assert_eq!((picture.width, picture.height, picture.size), (60, 20, DVec2::new(30.0, 10.0)));
		let format = Format::sniff(&picture.bytes).expect("an image");
		let back = stencil_image::decode(format, &picture.bytes, Limits::NONE).expect("decodes");
		assert_eq!(back.pixel(30, 10), Rgba8::new(0, 0, 0, 255), "the black rect fills it");
		assert!(SvgPicture::parse("<b>not svg</b>", &fonts()).is_none());
	}

	#[test]
	fn long_text_wraps_and_tall_text_starts_in_view() {
		let mut ed = editor(Vec::new());
		assert!(ed.paste(Paste::Text("word ".repeat(80)), None, &mut Mono));
		let Kind::Text(t) = &only(&ed).kind else {
			panic!("text")
		};
		let reading = f64::from(t.style.size) * TEXT_WRAP_EM;
		assert!(!t.autosize && t.w == reading, "wraps at the reading width: {}", t.w);
		assert_eq!(t.style.align, Align::Start, "a paragraph reads from the start");
		assert!(!t.text.ends_with(' '));
		assert!(ed.paste(Paste::Text("short".into()), None, &mut Mono));
		let Kind::Text(t) = &only(&ed).kind else {
			panic!("text")
		};
		assert_eq!(t.style.align, ed.core.style.text.align, "one short line keeps the style");
		assert!(ed.paste(Paste::Text("line\r\n".repeat(80)), None, &mut Mono));
		let id = ed.selection()[0];
		let Kind::Text(t) = &only(&ed).kind else {
			panic!("text")
		};
		assert!(t.autosize && t.text.starts_with("line\nline"));
		assert_eq!(ed.core.page_frame(id).expect("frame").y.round(), TEXT_TOP, "its top in view");
	}

	#[test]
	fn a_clip_rides_html_and_nothing_else_reads_as_one() {
		let mut ed = editor(vec![rect(1, 100.0, 100.0)]);
		ed.select(&[Id(1)]);
		let clip = ed.copy().expect("copy");
		assert_eq!(Clip::from_html(&clip.html()), Some(clip.data));
		assert_eq!(Clip::from_html("<p>hello</p>"), None);
		assert_eq!(Clip::from_html(&format!("<div {HTML_ATTR}=\"%%%\">")), None);
	}
}
