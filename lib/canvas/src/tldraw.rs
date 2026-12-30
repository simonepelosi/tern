//! tldraw clipboard content as canvas shapes.
//!
//! tldraw copies its selection as HTML, `<div data-tldraw>` around JSON
//! `{"type": "application/tldraw", "version": 3, "data": {"assets": […],
//! "otherCompressed": …}}`: the asset records plain, the shape and binding
//! records compressed with lz-string ([`lz`]). Version 2 keeps the content
//! plain in `data`, and older copies compress the whole JSON. Without the
//! async Clipboard API, tldraw writes the same markup as plain text.
//!
//! Shapes map onto [`Kind`]s in their own coordinates (a shape's origin and
//! clockwise radians, as here):
//!
//! - `geo` boxes onto [`Form`]s, the outlines the canvas lacks as polygons;
//! - `draw` and `highlight` strokes onto [`Ink`] with tldraw's freehand
//!   settings, their points in its base64 delta encoding (a Float32 first
//!   point, then Float16 steps, with pressure unless `dim` is 2) or, from older
//!   copies, point lists;
//! - `text`, `note`, `line`, `image` (pixels from the copy's `data:` URL
//!   assets) and `group`; `frame` as a group around a titled rectangle;
//! - `arrow`, its binding records (or, in older copies, its bound terminals)
//!   folding into [`Terminal::bind`].
//!
//! Rich text flattens to plain lines. Sizes follow tldraw's size styles at
//! the shape's `scale`, and named colors land on the nearest palette slot.
//! Videos, embeds, bookmarks, custom shapes and images whose pixels the
//! copy doesn't carry are left out.

mod lz;

use std::f64::consts::{FRAC_PI_2, TAU};

use serde::Deserialize;
use serde_json::{Map, Value};
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_hash::{HashMap, HashSet};
use stencil_math::DVec2;

use crate::{
	editor::Import,
	model::{
		Align, Arrow, Asset, AssetId, Bind, BoldSpans, Color, Crop, Dash, Easing, FillStyle, Form,
		Geo, Head, Heads, Id, Ids, Image, Ink, InkPoint, Kind, Label, Line, Pen, Polygon, Pressure,
		Route, Shape, Stroke, Swatch, Terminal, Text, TextStyle, VAlign, ZIndex, sanitize,
	},
};

/// tldraw's size styles, smallest first.
const SIZES: [&str; 4] = ["s", "m", "l", "xl"];
/// Outline widths per size style.
const STROKE: [f64; 4] = [2.0, 3.5, 5.0, 10.0];
/// Text box font sizes per size style.
const FONT: [f64; 4] = [18.0, 24.0, 36.0, 44.0];
/// Shape and sticky note label font sizes per size style.
const LABEL_FONT: [f64; 4] = [18.0, 22.0, 26.0, 32.0];
/// A sticky note's side at scale 1.
const NOTE: f64 = 200.0;
/// The deepest group nesting a copy keeps; deeper shapes are left out.
const MAX_DEPTH: usize = 64;
/// Samples around the heart outline.
const HEART_STEPS: u32 = 48;

/// The shapes of the tldraw copy `markup` carries, minted from `ids`.
///
/// `markup` is the HTML flavor, or the plain text tldraw writes without the
/// async Clipboard API. `None` when it carries no tldraw copy or nothing in
/// it maps.
pub fn import(markup: &str, ids: &mut Ids) -> Option<Import> {
	let content = content(markup)?;
	let _span = tracing::debug_span!("tldraw_import").entered();
	let list = |key: &str| {
		content
			.get(key)
			.and_then(Value::as_array)
			.map_or(&[][..], Vec::as_slice)
	};
	let mut cx = Cx::new(list("shapes"), list("assets"), ids);
	let mut roots = std::mem::take(&mut cx.roots);
	roots.sort_by_key(|record| index(record));
	for (record, key) in roots.iter().zip(ZIndex::n_between(None, None, roots.len())) {
		cx.place(record, None, key, 0);
	}
	let pins: Vec<Pin> = list("bindings")
		.iter()
		.filter(|b| {
			b.get("type")
				.and_then(Value::as_str)
				.is_none_or(|t| t == "arrow")
		})
		.filter_map(Pin::of_record)
		.chain(std::mem::take(&mut cx.pins))
		.collect();
	cx.pin(&pins);
	let Cx { mut shapes, assets, .. } = cx;
	if shapes.is_empty() {
		return None;
	}
	sanitize::shapes(&mut shapes);
	Some(Import { shapes, assets })
}

/// Whether `markup` carries tldraw's clipboard wrapper or bare envelope.
#[must_use]
pub fn carries_copy(markup: &str) -> bool {
	#[derive(Deserialize)]
	struct Marker<'a> {
		#[serde(rename = "type")]
		mime: &'a str,
		kind: &'a str,
	}

	payload(markup).is_some()
		|| (could_be_envelope(markup)
			&& serde_json::from_str::<Marker<'_>>(markup)
				.is_ok_and(|m| m.mime == "application/tldraw" && m.kind == "content"))
}

fn could_be_envelope(text: &str) -> bool {
	text.trim_start().starts_with('{') && text.contains("\"application/tldraw\"")
}

fn payload(markup: &str) -> Option<&str> {
	let (_, rest) = markup.split_once("<div data-tldraw")?;
	if !rest.starts_with(|c: char| matches!(c, '=' | '>') || c.is_ascii_whitespace()) {
		return None;
	}
	let (_, payload) = rest.split_once('>')?;
	Some(payload.trim_start())
}

/// The content object (`shapes`, `bindings`, `assets`) from the clipboard.
fn content(markup: &str) -> Option<Value> {
	let payload = payload(markup);
	let mut envelope: Value = if let Some(payload) = payload.filter(|p| p.starts_with('{')) {
		// Read one object; the closing tag may also appear inside a JSON string.
		let mut json = serde_json::Deserializer::from_str(payload).into_iter();
		let envelope = json.next()?.ok()?;
		if !payload[json.byte_offset()..]
			.trim_start()
			.starts_with("</div>")
		{
			return None;
		}
		envelope
	} else if let Some(payload) = payload {
		let (encoded, _) = payload.split_once("</div>")?;
		serde_json::from_str(&lz::decompress_base64(encoded.trim_end())?).ok()?
	} else if could_be_envelope(markup) {
		let json: Value = serde_json::from_str(markup).ok()?;
		if json.get("kind").and_then(Value::as_str) != Some("content") {
			return None;
		}
		json
	} else {
		return None;
	};
	if envelope.get("type").and_then(Value::as_str) != Some("application/tldraw") {
		return None;
	}
	let version = envelope.get("version").and_then(Value::as_u64);
	let mut data = envelope.as_object_mut()?.remove("data")?;
	match version {
		None | Some(1 | 2) if data.is_object() => Some(data),
		Some(3) => {
			let data = data.as_object_mut()?;
			let packed = data.get("otherCompressed")?.as_str()?;
			let mut content: Value = serde_json::from_str(&lz::decompress_base64(packed)?).ok()?;
			if let Some(assets) = data.remove("assets") {
				content.as_object_mut()?.insert("assets".into(), assets);
			}
			Some(content)
		},
		_ => None,
	}
}

fn id(record: &Value) -> Option<&str> {
	record.get("id")?.as_str()
}

/// A record's paint-order key among its siblings; tldraw's fractional
/// indexes sort as plain strings.
fn index(record: &Value) -> &str {
	record
		.get("index")
		.and_then(Value::as_str)
		.unwrap_or_default()
}

/// One import's state.
struct Cx<'a, 'i> {
	ids:      &'i mut Ids,
	/// tldraw shape id → the shape's id here, for every shape in the copy.
	mapped:   HashMap<&'a str, Id>,
	/// tldraw shape id → its children's records, until placed.
	children: HashMap<&'a str, Vec<&'a Value>>,
	/// Shapes whose parent the copy doesn't hold.
	roots:    Vec<&'a Value>,
	/// tldraw asset id → its record.
	records:  HashMap<&'a str, &'a Value>,
	/// tldraw asset id → the asset decoded from it and its pixel size
	/// (`None`: its pixels aren't in the copy).
	decoded:  HashMap<&'a str, Option<(AssetId, DVec2)>>,
	/// A frame's group → the rectangle that draws the frame.
	cards:    HashMap<Id, Id>,
	/// Arrow ends bound in older copies' terminals.
	pins:     Vec<Pin<'a>>,
	shapes:   Vec<Shape>,
	assets:   Vec<Asset>,
}

impl<'a, 'i> Cx<'a, 'i> {
	/// Indexes `shapes` (the first record of each id) and `assets`.
	fn new(shapes: &'a [Value], assets: &'a [Value], ids: &'i mut Ids) -> Self {
		let mut seen = HashSet::default();
		let shapes: Vec<(&str, &Value)> = shapes
			.iter()
			.filter_map(|record| Some((id(record)?, record)))
			.filter(|(key, _)| seen.insert(*key))
			.collect();
		let mapped: HashMap<&str, Id> = shapes.iter().map(|&(key, _)| (key, ids.mint())).collect();
		let mut children: HashMap<&str, Vec<&Value>> = HashMap::default();
		let mut roots = Vec::new();
		for &(key, record) in &shapes {
			match record.get("parentId").and_then(Value::as_str) {
				Some(parent) if parent != key && mapped.contains_key(parent) => {
					children.entry(parent).or_default().push(record);
				},
				_ => roots.push(record),
			}
		}
		for siblings in children.values_mut() {
			siblings.sort_by_key(|record| index(record));
		}
		Self {
			ids,
			mapped,
			children,
			roots,
			records: assets.iter().filter_map(|a| Some((id(a)?, a))).collect(),
			decoded: HashMap::default(),
			cards: HashMap::default(),
			pins: Vec::new(),
			shapes: Vec::new(),
			assets: Vec::new(),
		}
	}

	/// Appends the shape `record` maps to under `parent` at `index`, then
	/// its children (a frame's rectangle first).
	fn place(&mut self, record: &'a Value, parent: Option<Id>, index: ZIndex, depth: usize) {
		let Some(key) = id(record) else {
			return;
		};
		let kind = record
			.get("type")
			.and_then(Value::as_str)
			.unwrap_or_default();
		let Some(p) = record.get("props").and_then(Value::as_object).map(Props) else {
			tracing::debug!(key, "tldraw shape without props");
			return;
		};
		let num = |name: &str| {
			record
				.get(name)
				.and_then(Value::as_f64)
				.filter(|v| v.is_finite())
		};
		let mut shape = Shape {
			id: self.mapped[key],
			parent,
			index,
			x: num("x").unwrap_or(0.0),
			y: num("y").unwrap_or(0.0),
			rotation: num("rotation").unwrap_or(0.0),
			opacity: num("opacity").map_or(1.0, |o| o.clamp(0.0, 1.0) as f32),
			locked: record
				.get("isLocked")
				.and_then(Value::as_bool)
				.unwrap_or(false),
			kind: Kind::Group,
		};
		let card = match kind {
			"group" => None,
			"frame" => Some(frame(p)),
			_ => {
				if let Some(kind) = self.kind(key, kind, p) {
					shape.kind = kind;
					self.shapes.push(shape);
				} else {
					tracing::debug!(key, kind, "tldraw shape has no canvas mapping");
				}
				return;
			},
		};
		let (group, locked, at) = (shape.id, shape.locked, self.shapes.len());
		self.shapes.push(shape);
		let children = self.children.remove(key).unwrap_or_default();
		if depth >= MAX_DEPTH {
			tracing::warn!(key, "leaving out tldraw shapes nested too deep");
			return;
		}
		let mut keys =
			ZIndex::n_between(None, None, children.len() + usize::from(card.is_some())).into_iter();
		if let Some(kind) = card {
			let mut rect =
				Shape::new(self.ids.mint(), keys.next().unwrap_or_else(ZIndex::first), kind);
			rect.parent = Some(group);
			rect.locked = locked;
			self.cards.insert(group, rect.id);
			self.shapes.push(rect);
		}
		for (child, key) in children.into_iter().zip(keys) {
			self.place(child, Some(group), key, depth + 1);
		}
		if self.shapes.len() == at + 1 {
			// A group none of whose shapes map.
			self.shapes.pop();
		}
	}

	/// What a shape of tldraw type `kind` with props `p` maps to.
	fn kind(&mut self, key: &'a str, kind: &str, p: Props<'a>) -> Option<Kind> {
		Some(match kind {
			"geo" => geo(p),
			"note" => note(p),
			"text" => {
				let scale = p.scale();
				let size = FONT[p.size()] * scale;
				Kind::Text(Text {
					text:     p.text(),
					w:        p.num("w").unwrap_or(0.0).max(1.0) * scale,
					// tldraw doesn't store the height; paste measures it.
					h:        0.0,
					style:    TextStyle {
						color: p.color("color", Swatch::INK),
						size: size as f32,
						align: align(p.str("textAlign").or_else(|| p.str("align")), Align::Start),
						valign: VAlign::Top,
						..TextStyle::default()
					},
					autosize: p.0.get("autoSize").and_then(Value::as_bool).unwrap_or(true),
					bold:     BoldSpans::NONE,
				})
			},
			"draw" => ink(p, Pen::Ink)?,
			"highlight" => ink(p, Pen::Highlighter)?,
			"line" => {
				let handles =
					p.0.get("points")
						.or_else(|| p.0.get("handles"))?
						.as_object()?;
				let mut handles: Vec<&Value> = handles.values().collect();
				handles.sort_by_key(|h| index(h));
				let mut points: Vec<DVec2> = handles.into_iter().filter_map(point).collect();
				if points.len() < 2 {
					return None;
				}
				let end = points.pop()?;
				let start = points.remove(0);
				Kind::Line(Line {
					start,
					end,
					waypoints: points,
					spline: p.str("spline") == Some("cubic"),
					stroke: p.stroke(),
					heads: Heads::default(),
				})
			},
			"arrow" => self.arrow(key, p),
			"image" => {
				let (asset, natural) = self.asset(p.str("assetId")?)?;
				let crop = p.0.get("crop").and_then(|crop| {
					let lo = point(crop.get("topLeft")?)? * natural;
					let hi = point(crop.get("bottomRight")?)? * natural;
					Some(Crop { x: lo.x, y: lo.y, w: hi.x - lo.x, h: hi.y - lo.y })
				});
				Kind::Image(Image {
					asset,
					w: p.num("w").unwrap_or(natural.x),
					h: p.num("h").unwrap_or(natural.y),
					crop,
				})
			},
			_ => return None,
		})
	}

	/// An arrow; ends bound in an older copy's terminals become pins.
	fn arrow(&mut self, key: &'a str, p: Props<'a>) -> Kind {
		let mut ends = [DVec2::ZERO, DVec2::new(120.0, 0.0)];
		for (end, name) in ends.iter_mut().zip(["start", "end"]) {
			let Some(terminal) = p.0.get(name) else {
				continue;
			};
			if terminal.get("type").and_then(Value::as_str) == Some("binding") {
				self
					.pins
					.extend(Pin::of_terminal(key, name == "end", terminal));
			} else if let Some(at) = point(terminal) {
				*end = at;
			}
		}
		let [start, end] = ends;
		let bend = p.num("bend").unwrap_or(0.0);
		let route = if p.str("kind") == Some("elbow") {
			Route::Elbow
		} else if bend.abs() > 1e-3 {
			Route::Curve
		} else {
			Route::Straight
		};
		Kind::Arrow(Arrow {
			start: Terminal { point: start, bind: None },
			end: Terminal { point: end, bind: None },
			route,
			// The arc's middle, `bend` off the chord's middle on its left.
			bend: (route == Route::Curve)
				.then(|| start.midpoint(end) + (end - start).normalize_or_zero().perp() * bend),
			waypoints: Vec::new(),
			stroke: p.stroke(),
			heads: Heads {
				start: head(p.str("arrowheadStart"), Head::None),
				end:   head(p.str("arrowheadEnd"), Head::Open),
				size:  None,
			},
			label: p.text(),
			label_at: p.num("labelPosition").unwrap_or(0.5),
		})
	}

	/// The asset tldraw asset `key` names, decoded once, with its pixel
	/// size.
	fn asset(&mut self, key: &'a str) -> Option<(AssetId, DVec2)> {
		if let Some(&known) = self.decoded.get(key) {
			return known;
		}
		let src = self
			.records
			.get(key)
			.and_then(|record| record.get("props")?.get("src")?.as_str());
		let asset = src.and_then(Asset::from_data_url);
		if asset.is_none() {
			tracing::debug!(key, "tldraw image whose pixels the copy doesn't carry");
		}
		let found = asset.map(|asset| {
			let found = (asset.id, DVec2::new(f64::from(asset.width), f64::from(asset.height)));
			if !self.assets.iter().any(|a| a.id == asset.id) {
				self.assets.push(asset);
			}
			found
		});
		self.decoded.insert(key, found);
		found
	}

	/// Binds the arrow ends `pins` name, when both shapes landed; a pin to
	/// a frame binds to its rectangle.
	fn pin(&mut self, pins: &[Pin<'_>]) {
		let at: HashMap<Id, usize> = self
			.shapes
			.iter()
			.enumerate()
			.map(|(i, s)| (s.id, i))
			.collect();
		for pin in pins {
			let (Some(&arrow), Some(&target)) =
				(self.mapped.get(pin.arrow), self.mapped.get(pin.target))
			else {
				continue;
			};
			let target = self.cards.get(&target).copied().unwrap_or(target);
			let Some(&i) = at
				.get(&arrow)
				.filter(|_| target != arrow && at.contains_key(&target))
			else {
				continue;
			};
			if let Kind::Arrow(a) = &mut self.shapes[i].kind {
				let end = if pin.end { &mut a.end } else { &mut a.start };
				end.bind = Some(Bind { target, anchor: pin.anchor, precise: pin.precise });
			}
		}
	}
}

/// An arrow end bound to a shape, by tldraw ids.
struct Pin<'a> {
	arrow:   &'a str,
	end:     bool,
	target:  &'a str,
	anchor:  DVec2,
	precise: bool,
}

impl<'a> Pin<'a> {
	/// A binding record: `fromId` (the arrow), `toId`, `props: {terminal,
	/// normalizedAnchor, isPrecise}`.
	fn of_record(record: &'a Value) -> Option<Self> {
		let props = record.get("props")?;
		Some(Self {
			arrow:   record.get("fromId")?.as_str()?,
			end:     props.get("terminal")?.as_str()? == "end",
			target:  record.get("toId")?.as_str()?,
			anchor:  props
				.get("normalizedAnchor")
				.and_then(point)
				.unwrap_or(DVec2::splat(0.5)),
			precise: props
				.get("isPrecise")
				.and_then(Value::as_bool)
				.unwrap_or(false),
		})
	}

	/// An older copy's bound terminal: `{type: "binding", boundShapeId,
	/// normalizedAnchor, isPrecise}`.
	fn of_terminal(arrow: &'a str, end: bool, terminal: &'a Value) -> Option<Self> {
		Some(Self {
			arrow,
			end,
			target: terminal.get("boundShapeId")?.as_str()?,
			anchor: terminal
				.get("normalizedAnchor")
				.and_then(point)
				.unwrap_or(DVec2::splat(0.5)),
			precise: terminal
				.get("isPrecise")
				.and_then(Value::as_bool)
				.unwrap_or(false),
		})
	}
}

/// A shape's `props`.
#[derive(Clone, Copy)]
struct Props<'a>(&'a Map<String, Value>);

impl<'a> Props<'a> {
	fn num(self, key: &str) -> Option<f64> {
		self.0.get(key)?.as_f64().filter(|v| v.is_finite())
	}

	fn str(self, key: &str) -> Option<&'a str> {
		self.0.get(key)?.as_str()
	}

	fn flag(self, key: &str) -> bool {
		self.0.get(key).and_then(Value::as_bool).unwrap_or(false)
	}

	/// The size styles' multiplier; 1 when missing or not positive.
	fn scale(self) -> f64 {
		self.num("scale").filter(|s| *s > 0.0).unwrap_or(1.0)
	}

	/// The size style's place in [`SIZES`]; `m`'s when missing.
	fn size(self) -> usize {
		self
			.str("size")
			.and_then(|size| SIZES.iter().position(|&s| s == size))
			.unwrap_or(1)
	}

	/// The named color at `key`; `default` when missing or unknown.
	fn color(self, key: &str, default: Swatch) -> Color {
		self
			.str(key)
			.and_then(color)
			.unwrap_or(Color::Swatch(default))
	}

	fn stroke(self) -> Stroke {
		Stroke {
			color: self.color("color", Swatch::INK),
			width: (STROKE[self.size()] * self.scale()) as f32,
			dash:  match self.str("dash") {
				Some("dashed") => Dash::Dashed,
				Some("dotted") => Dash::Dotted,
				_ => Dash::Solid,
			},
		}
	}

	fn fill(self) -> (Option<Color>, FillStyle) {
		match self
			.str("fill")
			.and_then(|name| fill(name, self.color("color", Swatch::INK)))
		{
			Some((color, style)) => (Some(color), style),
			None => (None, FillStyle::Solid),
		}
	}

	/// The text: rich text as plain lines, or an older copy's `text`.
	fn text(self) -> String {
		match self.0.get("richText") {
			Some(doc @ Value::Object(_)) => plain(doc),
			_ => self.str("text").unwrap_or_default().to_owned(),
		}
	}

	/// A label in `size` (before `scale`) and the shape's `labelColor`.
	fn label(self, size: f64, align_key: &str, valign_key: &str) -> Label {
		Label {
			text:  self.text(),
			style: TextStyle {
				color: self.color("labelColor", Swatch::INK),
				size: (size * self.scale()) as f32,
				align: align(self.str(align_key), Align::Center),
				valign: valign(self.str(valign_key)),
				..TextStyle::default()
			},
			bold:  BoldSpans::NONE,
		}
	}
}

/// One of tldraw's named colors as the palette slot nearest it.
pub(crate) fn color(name: &str) -> Option<Color> {
	let slot = match name {
		"black" => Swatch::INK,
		"grey" => Swatch::MUTED,
		"light-violet" | "violet" => Swatch::VIOLET,
		"blue" => Swatch::BLUE,
		"light-blue" => Swatch::SKY,
		"yellow" => Swatch::YELLOW,
		"orange" => Swatch::ORANGE,
		"green" => Swatch::GREEN,
		"light-green" => Swatch::EMERALD,
		"light-red" => Swatch::PINK,
		"red" => Swatch::RED,
		"white" => Swatch::PAPER,
		_ => return None,
	};
	Some(Color::Swatch(slot))
}

/// tldraw's fill style `name` for a shape drawn in `color`: `semi` paints
/// the paper; `solid` (tldraw's light tint, so black's is the pale slot,
/// not a black slab) and `fill` the color; `pattern` and `lined-fill`
/// hatch it. `None` for `none` and names it doesn't know.
pub(crate) fn fill(name: &str, color: Color) -> Option<(Color, FillStyle)> {
	let style = match name {
		"semi" => FillStyle::Semi,
		"solid" | "fill" => FillStyle::Solid,
		"pattern" | "lined-fill" => FillStyle::Pattern,
		_ => return None,
	};
	let tint = name == "solid" && color == Color::Swatch(Swatch::INK);
	Some((
		if tint {
			Color::Swatch(Swatch::PALE)
		} else {
			color
		},
		style,
	))
}

/// tldraw's horizontal alignments, `-legacy` variants included.
fn align(name: Option<&str>, default: Align) -> Align {
	match name.map(|n| n.trim_end_matches("-legacy")) {
		Some("start") => Align::Start,
		Some("middle") => Align::Center,
		Some("end") => Align::End,
		_ => default,
	}
}

fn valign(name: Option<&str>) -> VAlign {
	match name {
		Some("start") => VAlign::Top,
		Some("end") => VAlign::Bottom,
		_ => VAlign::Middle,
	}
}

/// tldraw's arrowheads as the nearest head here.
fn head(name: Option<&str>, default: Head) -> Head {
	match name {
		Some("none") => Head::None,
		Some("arrow") => Head::Open,
		Some("triangle" | "inverted") => Head::Filled,
		Some("dot") => Head::Dot,
		Some("diamond" | "square") => Head::Diamond,
		Some("bar" | "pipe") => Head::Bar,
		_ => default,
	}
}

/// `{x, y}`.
fn point(value: &Value) -> Option<DVec2> {
	let at = DVec2::new(value.get("x")?.as_f64()?, value.get("y")?.as_f64()?);
	at.is_finite().then_some(at)
}

/// A `geo` shape: its box `w` by `h` plus the `growY` its label added.
fn geo(p: Props<'_>) -> Kind {
	let grow = p.num("growY").unwrap_or(0.0).max(0.0);
	let size =
		DVec2::new(p.num("w").unwrap_or(100.0).max(1.0), p.num("h").unwrap_or(100.0).max(1.0) + grow);
	let (fill, fill_style) = p.fill();
	let stroke = p.stroke();
	let label = p.label(LABEL_FONT[p.size()], "align", "verticalAlign");
	let grown = DVec2::new(0.0, grow);
	let (w, h) = (size.x, size.y);
	let offset = w.min(h) * 0.38;
	let points: Vec<DVec2> = match p.str("geo").unwrap_or("rectangle") {
		"pentagon" => regular(size, 5),
		"hexagon" => regular(size, 6),
		"octagon" => regular(size, 8),
		"rhombus-2" => vec![DVec2::ZERO, DVec2::new(w - offset, 0.0), size, DVec2::new(offset, h)],
		"trapezoid" => {
			vec![DVec2::new(offset, 0.0), DVec2::new(w - offset, 0.0), size, DVec2::new(0.0, h)]
		},
		way @ ("arrow-right" | "arrow-left" | "arrow-up" | "arrow-down") => block_arrow(size, way),
		"heart" => heart(size),
		form => {
			let form = match form {
				"ellipse" | "cloud" => Form::Ellipse,
				"oval" => Form::Pill,
				"diamond" => Form::Diamond,
				"triangle" => Form::Triangle,
				"star" => Form::Star,
				"rhombus" => Form::Parallelogram,
				_ => Form::Rect,
			};
			return Kind::Geo(Geo { form, w, h, stroke, fill, fill_style, label, grown });
		},
	};
	Kind::Polygon(Polygon { points, stroke, fill, fill_style, label, grown })
}

/// tldraw's regular polygon of `sides`, a vertex up, stretched to fill the
/// box `size`.
fn regular(size: DVec2, sides: usize) -> Vec<DVec2> {
	let mut points = (0..sides)
		.map(|i| DVec2::from_angle(-FRAC_PI_2 + TAU * i as f64 / sides as f64))
		.collect::<Vec<_>>();
	fit_outline(&mut points, size);
	points
}

/// A block arrow fitted to the box, with the head on the requested side.
fn block_arrow(size: DVec2, way: &str) -> Vec<DVec2> {
	let vertical = matches!(way, "arrow-up" | "arrow-down");
	let reverse = matches!(way, "arrow-up" | "arrow-left");
	let length = if vertical { size.y } else { size.x };
	let width = if vertical { size.x } else { size.y };
	let neck = length - length.min(width) / 3.0;
	let edge = width / 6.0;
	[
		(0.0, edge),
		(neck, edge),
		(neck, 0.0),
		(length, width / 2.0),
		(neck, width),
		(neck, width - edge),
		(0.0, width - edge),
	]
	.into_iter()
	.map(|(along, across)| {
		let along = if reverse { length - along } else { along };
		if vertical {
			DVec2::new(across, along)
		} else {
			DVec2::new(along, across)
		}
	})
	.collect()
}

/// A sampled parametric heart fitted to the box.
fn heart(size: DVec2) -> Vec<DVec2> {
	let mut points = (0..HEART_STEPS)
		.map(|i| {
			let t = TAU * f64::from(i) / f64::from(HEART_STEPS);
			let (sin, cos) = t.sin_cos();
			let y = 13.0 * cos - 5.0 * (2.0 * t).cos() - 2.0 * (3.0 * t).cos() - (4.0 * t).cos();
			DVec2::new(sin.powi(3), -y)
		})
		.collect::<Vec<_>>();
	fit_outline(&mut points, size);
	points
}

/// Scales a nondegenerate outline so its bounds are `(0, 0)`–`size`.
fn fit_outline(points: &mut [DVec2], size: DVec2) {
	let lo = points.iter().fold(DVec2::INFINITY, |lo, &p| lo.min(p));
	let hi = points.iter().fold(DVec2::NEG_INFINITY, |hi, &p| hi.max(p));
	let scale = size / (hi - lo);
	for point in points {
		*point = (*point - lo) * scale;
	}
}

/// A sticky note: a 200-unit square at its `scale`, grown down by `growY`
/// for its text.
fn note(p: Props<'_>) -> Kind {
	let scale = p.scale();
	let grow = p.num("growY").unwrap_or(0.0).max(0.0) * scale;
	let font = p
		.num("fontSizeAdjustment")
		.filter(|s| *s > 0.0)
		.unwrap_or_else(|| LABEL_FONT[p.size()]);
	Kind::Geo(Geo {
		form:       Form::Note,
		w:          NOTE * scale,
		h:          NOTE * scale + grow,
		stroke:     Stroke { color: p.color("color", Swatch::YELLOW), ..Stroke::default() },
		fill:       None,
		fill_style: FillStyle::Solid,
		label:      p.label(font, "align", "verticalAlign"),
		grown:      DVec2::new(0.0, grow),
	})
}

/// A `draw` or `highlight` stroke as ink with tldraw's freehand settings.
fn ink(p: Props<'_>, pen: Pen) -> Option<Kind> {
	let stretch = DVec2::new(
		p.num("scaleX").filter(|s| *s != 0.0).unwrap_or(1.0),
		p.num("scaleY").filter(|s| *s != 0.0).unwrap_or(1.0),
	);
	let mut points = Vec::new();
	for segment in p.0.get("segments")?.as_array()? {
		segment_points(segment, stretch, &mut points);
	}
	if points.is_empty() {
		return None;
	}
	let (scale, step) = (p.scale(), p.size());
	let real = p.flag("isPen");
	let pressure = if real {
		Pressure::Real
	} else {
		Pressure::Simulated
	};
	let highlight = pen == Pen::Highlighter;
	let width = (STROKE[step] + 1.0) * scale;
	// tldraw's streamline for simulated pressure: more for wider strokes.
	let streamline = if real {
		0.62
	} else {
		0.64 + ((width - 9.0) / 7.0).clamp(0.0, 1.0) * 0.1
	};
	let (size, thinning, smoothing, streamline, easing) = if highlight {
		(1.0 + FONT[step] * 1.12 * scale, 0.0, 0.5, 0.5, Easing::Sine)
	} else if !matches!(p.str("dash"), None | Some("draw")) {
		(width, 0.0, 0.62, streamline, Easing::Linear)
	} else if real {
		(1.0 + width * 1.2, 0.62, 0.62, streamline, Easing::Pen)
	} else {
		(width, 0.5, 0.62, streamline, Easing::Sine)
	};
	let closed = !highlight && p.flag("isClosed");
	let (fill, fill_style) = if closed {
		p.fill()
	} else {
		(None, FillStyle::Solid)
	};
	Some(Kind::Ink(Ink {
		pen,
		color: p.color("color", Swatch::INK),
		size: size as f32,
		points: points.into(),
		pressure,
		thinning,
		smoothing,
		streamline: streamline as f32,
		easing,
		nib: None,
		closed,
		fill,
		fill_style,
	}))
}

/// Appends one draw segment's points, stretched by `stretch`: its base64
/// `path` or an older copy's `points` list.
fn segment_points(segment: &Value, stretch: DVec2, out: &mut Vec<InkPoint>) {
	let mut push = |[x, y, pressure]: [f64; 3]| {
		out.push(InkPoint {
			x:        (x * stretch.x) as f32,
			y:        (y * stretch.y) as f32,
			pressure: pressure.clamp(0.0, 1.0) as f32,
		});
	};
	if let Some(path) = segment.get("path").and_then(Value::as_str) {
		let xy = segment.get("dim").and_then(Value::as_u64) == Some(2);
		decode_path(path, xy, &mut push);
	} else if let Some(points) = segment.get("points").and_then(Value::as_array) {
		for p in points {
			if let Some(at) = point(p) {
				let pressure = p.get("z").and_then(Value::as_f64).unwrap_or(0.5);
				push([at.x, at.y, pressure]);
			}
		}
	}
}

/// Decodes tldraw's base64 delta path: a little-endian Float32 first point,
/// then Float16 steps from each point to the next; `xy` paths carry no
/// pressure (0.5 throughout). Nothing when the base64 is broken.
fn decode_path(path: &str, xy: bool, push: &mut impl FnMut([f64; 3])) {
	let Ok(bytes) = STANDARD.decode(path) else {
		tracing::debug!("tldraw draw path isn't base64");
		return;
	};
	let Some((first, rest)) = bytes.split_at_checked(if xy { 8 } else { 12 }) else {
		return;
	};
	let mut at = [0.0, 0.0, 0.5];
	for (axis, word) in at.iter_mut().zip(first.as_chunks::<4>().0) {
		*axis = f64::from(f32::from_le_bytes(*word));
	}
	push(at);
	if xy {
		steps::<4>(rest, at, push);
	} else {
		steps::<6>(rest, at, push);
	}
}

/// Pushes the points `N`-byte Float16 steps (two or three axes) lead to
/// from `at`.
fn steps<const N: usize>(bytes: &[u8], mut at: [f64; 3], push: &mut impl FnMut([f64; 3])) {
	for step in bytes.as_chunks::<N>().0 {
		for (axis, half) in at.iter_mut().zip(step.as_chunks::<2>().0) {
			*axis += float16(u16::from_le_bytes(*half));
		}
		push(at);
	}
}

/// An IEEE 754 half-precision float.
fn float16(bits: u16) -> f64 {
	let fraction = bits & 0x3ff;
	let magnitude = match (bits >> 10) & 0x1f {
		0 => f64::from(fraction) * 2f64.powi(-24),
		0x1f if fraction == 0 => f64::INFINITY,
		0x1f => f64::NAN,
		exponent => f64::from(0x400 | fraction) * 2f64.powi(i32::from(exponent) - 25),
	};
	if bits & 0x8000 == 0 {
		magnitude
	} else {
		-magnitude
	}
}

/// A frame's rectangle: its box, its name at the top.
fn frame(p: Props<'_>) -> Kind {
	let color = p.str("color").filter(|c| *c != "black").and_then(color);
	Kind::Geo(Geo {
		form:       Form::Rect,
		w:          p.num("w").unwrap_or(160.0),
		h:          p.num("h").unwrap_or(90.0),
		stroke:     Stroke {
			color: color.unwrap_or(Color::Swatch(Swatch::MUTED)),
			width: 1.0,
			dash:  Dash::Solid,
		},
		fill:       Some(Color::Swatch(Swatch::PAPER)),
		fill_style: FillStyle::Solid,
		label:      Label {
			text:  p.str("name").unwrap_or_default().to_owned(),
			style: TextStyle {
				size: 14.0,
				align: Align::Start,
				valign: VAlign::Top,
				..TextStyle::default()
			},
			bold:  BoldSpans::NONE,
		},
		grown:      DVec2::ZERO,
	})
}

/// The plain text of a rich text document: each block a line, list items
/// marked (`•`, `1.`, `☐`/`☑`) and indented by nesting, hard breaks as line
/// breaks.
fn plain(doc: &Value) -> String {
	let mut lines = Vec::new();
	block(doc, "", &mut lines);
	lines.join("\n")
}

fn content_of(node: &Value) -> &[Value] {
	node
		.get("content")
		.and_then(Value::as_array)
		.map_or(&[], Vec::as_slice)
}

/// Appends the lines block `node` shows, each after `indent`.
fn block(node: &Value, indent: &str, lines: &mut Vec<String>) {
	let kind = node.get("type").and_then(Value::as_str).unwrap_or_default();
	match kind {
		"paragraph" | "heading" | "codeBlock" => {
			let mut line = indent.to_owned();
			inline(node, &mut line);
			lines.push(line);
		},
		"bulletList" | "orderedList" | "taskList" => {
			let first = node
				.get("attrs")
				.and_then(|a| a.get("start"))
				.and_then(Value::as_u64)
				.unwrap_or(1);
			let nested = format!("{indent}  ");
			for (n, item) in content_of(node).iter().enumerate() {
				let marker = match kind {
					"orderedList" => format!("{}. ", first.saturating_add(n as u64)),
					"taskList" => {
						let done = item
							.get("attrs")
							.and_then(|a| a.get("checked"))
							.and_then(Value::as_bool)
							.unwrap_or(false);
						(if done { "☑ " } else { "☐ " }).to_owned()
					},
					_ => "• ".to_owned(),
				};
				let at = lines.len();
				for child in content_of(item) {
					block(child, &nested, lines);
				}
				match lines.get_mut(at) {
					Some(line) => line.replace_range(..nested.len(), &format!("{indent}{marker}")),
					None => lines.push(format!("{indent}{marker}")),
				}
			}
		},
		_ => {
			for child in content_of(node) {
				block(child, indent, lines);
			}
		},
	}
}

/// Appends the text inline `node`'s children show.
fn inline(node: &Value, line: &mut String) {
	for child in content_of(node) {
		match child.get("type").and_then(Value::as_str) {
			Some("text") => line.push_str(
				child
					.get("text")
					.and_then(Value::as_str)
					.unwrap_or_default(),
			),
			Some("hardBreak") => line.push('\n'),
			_ => inline(child, line),
		}
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use stencil_color::Rgba8;

	use super::*;

	/// `content` as tldraw's version 2 copy markup, as a browser puts it on
	/// the pasteboard.
	fn copy(content: &Value) -> String {
		let envelope =
			json!({"type": "application/tldraw", "kind": "content", "version": 2, "data": content});
		format!("<meta charset='utf-8'><div data-tldraw=\"\">{envelope}</div>")
	}

	/// A shape record.
	fn record(
		id: &str,
		kind: &str,
		parent: &str,
		index: &str,
		at: (f64, f64),
		props: Value,
	) -> Value {
		json!({"id": id, "typeName": "shape", "type": kind, "parentId": parent, "index": index,
			"x": at.0, "y": at.1, "rotation": 0, "opacity": 1, "isLocked": false, "props": props})
	}

	fn import(markup: &str) -> Import {
		super::import(markup, &mut Ids::new(1)).expect("a tldraw copy")
	}

	fn rich(text: &str) -> Value {
		json!({"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]})
	}

	#[test]
	fn a_v3_copy_decodes_its_compressed_shapes() {
		// tldraw's copy of one ellipse: `otherCompressed` is lz-string's
		// `compressToBase64` of its shapes, bindings and schema.
		let other = "N4IgzgFghgDgpmEAuA2qAlgE2ea8kBGA9gB4gA0IALgJ7wByUAtnDpLK5bfDgOZxEKIGFABOcAHZUAktiTCo/JCP5D0EzHDLyoARiHbdABiOUayAKymQoolShV0RCcmtERAY3S1kuyujAAGSIPAGs4OQAzKAAbMDhKGFsYRCRQfkF5OBiY9BTOEAB3XwAmawhkAA5rXltCgE1XSg8iGKJRHAIYgFcCmKgCbIBhVvbO/rChSPQctlasIUwoSBxMUShiyjB0AC9WeSYp5ypV9c2QWPReFwOsTBiCgDc4UUcPWIBBXOucJjuHoRgd4ApB+GzoDwQAAqWhOaWodH2IEwISELSkkjhaARPHkInWtVgFWax0xyGx3CRVFhQmpJDhIAAEugQABfAC6HNZ3PZlAI6kw6l4qRQvJsRDsAGU8HBZCLcBxCKQQGKgRA4EwoMhQGqNVAAGovbbOZAlLZwACOvQkHgQ2u5rKAA===";
		let envelope = json!({"type": "application/tldraw", "kind": "content", "version": 3,
			"data": {"assets": [], "otherCompressed": other}});
		let got = import(&format!("<div data-tldraw>{envelope}</div>"));
		let [shape] = got.shapes.as_slice() else {
			panic!("one shape: {:?}", got.shapes)
		};
		assert_eq!((shape.x, shape.y), (100.0, 50.0));
		let Kind::Geo(geo) = &shape.kind else {
			panic!("a box: {shape:?}")
		};
		assert_eq!((geo.form, geo.w, geo.h), (Form::Ellipse, 120.0, 80.0));
		assert_eq!(geo.label.text, "Hi");
		assert_eq!((geo.label.style.size, geo.stroke.width), (22.0, 3.5));
		assert_eq!(geo.fill, Some(Color::Swatch(Swatch::BLUE)));
	}

	#[test]
	fn draw_strokes_decode_their_float16_steps_and_stretch() {
		let half = |bits: [u16; 3]| bits.map(u16::to_le_bytes).concat();
		// (10, 20) at pressure 0.25, then steps (+1, -2, +0.5) and
		// (+0.5, 0, -0.5).
		let mut xyz: Vec<u8> = [10f32, 20.0, 0.25].map(f32::to_le_bytes).concat();
		xyz.extend(half([0x3c00, 0xc000, 0x3800]));
		xyz.extend(half([0x3800, 0x0000, 0xb800]));
		// A pressureless (`dim` 2) path: (0, 0), then (+1, +1).
		let mut xy: Vec<u8> = [0f32, 0.0].map(f32::to_le_bytes).concat();
		xy.extend([0x3c00u16, 0x3c00].map(u16::to_le_bytes).concat());
		let segments = json!([
			{"type": "free", "path": STANDARD.encode(&xyz)},
			{"type": "straight", "path": STANDARD.encode(&xy), "dim": 2},
			{"type": "free", "points": [{"x": 3, "y": 4, "z": 0.9}]},
		]);
		let props = json!({"segments": segments, "color": "red", "size": "m", "dash": "draw",
			"isPen": true, "scale": 1, "scaleX": 2, "scaleY": 1});
		let markup = copy(
			&json!({"shapes": [record("shape:d", "draw", "page:page", "a1", (0.0, 0.0), props)]}),
		);
		let Kind::Ink(ink) = &import(&markup).shapes[0].kind else {
			panic!("ink")
		};
		let got: Vec<[f32; 3]> = ink.points.iter().map(|p| [p.x, p.y, p.pressure]).collect();
		assert_eq!(got, [
			[20.0, 20.0, 0.25],
			[22.0, 18.0, 0.75],
			[23.0, 18.0, 0.25],
			[0.0, 0.0, 0.5],
			[2.0, 1.0, 0.5],
			[6.0, 4.0, 0.9],
		]);
		assert_eq!((ink.color, ink.pressure), (Color::Swatch(Swatch::RED), Pressure::Real));
	}

	#[test]
	fn arrows_bind_inside_the_copy_and_frames_through_their_rectangle() {
		let shapes = [
			record(
				"shape:f",
				"frame",
				"page:page",
				"a1",
				(0.0, 0.0),
				json!({"w": 300, "h": 200, "name": "Flow"}),
			),
			record(
				"shape:a",
				"geo",
				"shape:f",
				"a3",
				(10.0, 10.0),
				json!({"geo": "rectangle", "w": 50, "h": 50}),
			),
			record(
				"shape:b",
				"geo",
				"shape:f",
				"a2",
				(200.0, 10.0),
				json!({"geo": "heart", "w": 50, "h": 50}),
			),
			record(
				"shape:arrow",
				"arrow",
				"page:page",
				"a2",
				(0.0, 0.0),
				json!({
				"start": {"x": 0, "y": 0}, "end": {"x": 100, "y": 0}, "bend": 20,
				"arrowheadStart": "dot", "arrowheadEnd": "triangle", "richText": rich("yes")}),
			),
			// A group of nothing the canvas shows.
			record("shape:g", "group", "page:page", "a3", (0.0, 0.0), json!({})),
			record("shape:e", "embed", "shape:g", "a1", (0.0, 0.0), json!({"url": "https://x"})),
		];
		let bind = |terminal: &str, to: &str| {
			json!({"id": format!("binding:{terminal}{to}"), "typeName": "binding",
			"type": "arrow", "fromId": "shape:arrow", "toId": to,
			"props": {"terminal": terminal, "normalizedAnchor": {"x": 0.25, "y": 0.75}, "isPrecise": true}})
		};
		let bindings = [bind("start", "shape:a"), bind("end", "shape:f"), bind("end", "shape:gone")];
		let got = import(&copy(&json!({"shapes": shapes, "bindings": bindings}))).shapes;
		let [frame, card, b, a, arrow] = got.as_slice() else {
			panic!("frame, its rectangle, its shapes, the arrow: {got:#?}")
		};
		assert_eq!(frame.kind, Kind::Group);
		assert!([card, b, a].iter().all(|s| s.parent == Some(frame.id)));
		assert!(card.index < b.index && b.index < a.index, "the rectangle under the frame's shapes");
		assert!(frame.index < arrow.index);
		assert!(matches!(&card.kind, Kind::Geo(g) if g.form == Form::Rect && g.label.text == "Flow"));
		assert!(
			matches!(&b.kind, Kind::Polygon(p) if p.points.iter().any(|at| (at.y - 50.0).abs() < 1e-8))
		);
		let Kind::Arrow(arrow) = &arrow.kind else {
			panic!("an arrow")
		};
		let anchor = DVec2::new(0.25, 0.75);
		assert_eq!(arrow.start.bind, Some(Bind { target: a.id, anchor, precise: true }));
		assert_eq!(arrow.end.bind, Some(Bind { target: card.id, anchor, precise: true }));
		assert_eq!((arrow.route, arrow.bend), (Route::Curve, Some(DVec2::new(50.0, 20.0))));
		assert_eq!((arrow.heads.start, arrow.heads.end), (Head::Dot, Head::Filled));
		assert_eq!(arrow.label, "yes");
	}

	#[test]
	fn images_show_the_copys_pixels_cropped_and_others_are_left_out() {
		let mut png = Vec::new();
		let pixels = vec![Rgba8::new(10, 20, 30, 255); 40 * 20];
		stencil_image::encode_png(40, 20, &pixels, &mut png).expect("encodes");
		let src = format!("data:image/png;base64,{}", STANDARD.encode(&png));
		let assets = [
			json!({"id": "asset:1", "typeName": "asset", "type": "image", "props": {"src": src}}),
			json!({"id": "asset:2", "typeName": "asset", "type": "image", "props": {"src": "https://example.com/a.png"}}),
		];
		let crop = json!({"topLeft": {"x": 0.25, "y": 0}, "bottomRight": {"x": 0.75, "y": 1}});
		let shapes = [
			record(
				"shape:i",
				"image",
				"page:page",
				"a1",
				(0.0, 0.0),
				json!({"assetId": "asset:1", "w": 80, "h": 40, "crop": crop}),
			),
			record(
				"shape:j",
				"image",
				"page:page",
				"a2",
				(0.0, 0.0),
				json!({"assetId": "asset:2", "w": 80, "h": 40}),
			),
			record(
				"shape:k",
				"image",
				"page:page",
				"a3",
				(0.0, 0.0),
				json!({"assetId": "asset:1", "w": 8, "h": 4}),
			),
		];
		let got = import(&copy(&json!({"shapes": shapes, "assets": assets})));
		assert_eq!(got.assets.len(), 1, "one asset for both pictures of it");
		let kinds: Vec<&Kind> = got.shapes.iter().map(|s| &s.kind).collect();
		let [Kind::Image(first), Kind::Image(_)] = kinds.as_slice() else {
			panic!("two pictures: {kinds:?}")
		};
		assert_eq!(first.asset, got.assets[0].id);
		assert_eq!(first.crop, Some(Crop { x: 10.0, y: 0.0, w: 20.0, h: 20.0 }));
	}

	#[test]
	fn rich_text_flattens_to_lines() {
		let para =
			|text: &str| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]});
		let item = |content: Value| json!({"type": "listItem", "content": content});
		let doc = json!({"type": "doc", "content": [
			para("Title"),
			{"type": "paragraph"},
			{"type": "paragraph", "content": [{"type": "text", "text": "a"}, {"type": "hardBreak"}, {"type": "text", "text": "b"}]},
			{"type": "bulletList", "content": [
				item(json!([para("one"), {"type": "bulletList", "content": [item(json!([para("deep")]))]}])),
				item(json!([para("two")])),
			]},
			{"type": "orderedList", "attrs": {"start": 3}, "content": [item(json!([para("three")]))]},
			{"type": "taskList", "content": [{"type": "taskItem", "attrs": {"checked": true}, "content": [para("done")]}]},
		]});
		assert_eq!(plain(&doc), "Title\n\na\nb\n• one\n  • deep\n• two\n3. three\n☑ done");
	}

	#[test]
	fn markup_without_a_tldraw_copy_is_none() {
		let none = |markup: &str| super::import(markup, &mut Ids::new(1)).is_none();
		assert!(none("<p>hello</p>"));
		assert!(none(r#"<div data-tldraw>{"type": "excalidraw/clipboard", "data": {}}</div>"#));
		assert!(none("<div data-tldraw>not json, not compressed</div>"));
		let embed =
			record("shape:e", "embed", "page:page", "a1", (0.0, 0.0), json!({"url": "https://x"}));
		assert!(none(&copy(&json!({"shapes": [embed]}))), "nothing the canvas shows");
	}
}
