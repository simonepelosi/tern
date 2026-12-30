//! Import of the earlier engines' canvas files.
//!
//! Two engines wrote canvases before this one, and both are read here:
//!
//! - the `.stx` v2 envelope `{"stencil": 2, "snapshot": …, "assets": {key:
//!   dataURL}}`, whose image shapes name their pixels by asset key;
//! - inside it (or bare), either the Rust engine's native snapshot `{"version":
//!   1, "shapes": […], "bindings": […]}` or the TypeScript engine's record
//!   table `{"schemaVersion": 3, "records": {id: record}}`.
//!
//! Old shapes map onto this crate's [`Kind`]s; arrow binding records fold
//! into the arrows' [`Terminal::bind`]; scene tiles (dropped from this
//! canvas) become a [`Kind::Group`] holding a titled rectangle and the
//! tile's former children. Old ids get fresh [`Id`]s, consistently, so
//! parents and bindings survive. Shapes of unknown kinds, and images whose
//! pixels are missing, are skipped with a warning rather than failing the
//! whole file.

use std::sync::{Arc, LazyLock};

use serde_json::{Map, Value};
use stencil_color::Rgba8;
use stencil_hash::{HashMap, HashSet};
use stencil_math::DVec2;

use super::{
	Align, Arrow, Asset, AssetId, Bind, BoldSpans, Color, Crop, Curve, Dash, Easing, FORMAT,
	FillStyle, Form, Geo, Head, Heads, Id, Ids, Image, Ink, InkPoint, Kind, Label, Line, Meta, Pen,
	Polygon, Pressure, Route, Shape, Snapshot, Stroke, Swatch, Terminal, Text, TextStyle, VAlign,
	ZIndex,
};

/// The newest native snapshot version the Rust engine wrote.
const NATIVE_VERSION: u64 = 1;
/// The `.stx` envelope version.
const ENVELOPE_VERSION: u64 = 2;

/// Why bytes did not import.
#[derive(Debug, thiserror::Error)]
pub enum StxError {
	/// Not JSON.
	#[error("{}", stencil_i18n::tr!("error.stx", error = _0.to_string()))]
	Json(#[from] serde_json::Error),
	/// JSON, but not a canvas either engine wrote.
	#[error("{}", stencil_i18n::tr!("error.not_stx"))]
	Unrecognized,
	/// A canvas file from a version newer than any engine this reads.
	#[error("{}", stencil_i18n::tr!("error.stx_version", version = *_0))]
	Version(u64),
}

/// Reads an old canvas file (see the [module docs](self)) as a snapshot,
/// minting the shapes' ids from `ids`.
///
/// # Errors
/// [`StxError::Json`] when the bytes are not JSON, [`StxError::Unrecognized`]
/// when they are not a canvas, [`StxError::Version`] when a newer engine
/// wrote them.
pub fn import(bytes: &[u8], ids: &mut Ids) -> Result<Snapshot, StxError> {
	let _span = tracing::debug_span!("stx_import", bytes = bytes.len()).entered();
	let Value::Object(root) = serde_json::from_slice(bytes)? else {
		return Err(StxError::Unrecognized);
	};
	let (snapshot, assets) = match root.get("stencil") {
		Some(version) => {
			match version.as_u64() {
				Some(ENVELOPE_VERSION) => {},
				Some(v) if v > ENVELOPE_VERSION => return Err(StxError::Version(v)),
				_ => return Err(StxError::Unrecognized),
			}
			let Some(Value::Object(snapshot)) = root.get("snapshot") else {
				return Err(StxError::Unrecognized);
			};
			let assets = match root.get("assets") {
				Some(Value::Object(assets)) => Some(assets),
				None => None,
				Some(_) => return Err(StxError::Unrecognized),
			};
			(snapshot, assets)
		},
		None => (&root, None),
	};

	let mut olds = Vec::new();
	let mut binds = Vec::new();
	if let Some(records) = snapshot.get("records") {
		let Value::Object(records) = records else {
			return Err(StxError::Unrecognized);
		};
		for (key, record) in records {
			match record.get("typeName").and_then(Value::as_str) {
				Some("shape") => olds.extend(OldShape::from_record(key, record)),
				Some("binding") => binds.extend(OldBind::from_record(record)),
				_ => {},
			}
		}
	} else if let Some(shapes) = snapshot.get("shapes") {
		let version = snapshot
			.get("version")
			.and_then(Value::as_u64)
			.unwrap_or(NATIVE_VERSION);
		if version > NATIVE_VERSION {
			return Err(StxError::Version(version));
		}
		let Value::Array(shapes) = shapes else {
			return Err(StxError::Unrecognized);
		};
		olds.extend(shapes.iter().filter_map(OldShape::from_native));
		if let Some(Value::Array(bindings)) = snapshot.get("bindings") {
			binds.extend(bindings.iter().filter_map(OldBind::from_native));
		}
	} else {
		return Err(StxError::Unrecognized);
	}

	let mut snapshot = Import::new(ids, assets).run(&olds, &binds);
	super::sanitize::shapes(&mut snapshot.shapes);
	Ok(snapshot)
}

/// One old shape record, either format, before conversion.
struct OldShape<'a> {
	key:      &'a str,
	parent:   Option<&'a str>,
	index:    Option<&'a str>,
	x:        f64,
	y:        f64,
	rotation: f64,
	opacity:  f64,
	locked:   bool,
	kind:     &'a str,
	props:    &'a Map<String, Value>,
}

impl<'a> OldShape<'a> {
	/// A TS record-table shape (`parentId`, `isLocked`).
	fn from_record(key: &'a str, record: &'a Value) -> Option<Self> {
		let parent = record
			.get("parentId")
			.and_then(Value::as_str)
			.filter(|p| *p != "page:root");
		let locked = record
			.get("isLocked")
			.and_then(Value::as_bool)
			.unwrap_or(false);
		let key = record.get("id").and_then(Value::as_str).unwrap_or(key);
		Self::common(key, parent, locked, record)
	}

	/// A native snapshot shape (`parent`, `locked`).
	fn from_native(record: &'a Value) -> Option<Self> {
		let key = record.get("id").and_then(Value::as_str);
		let Some(key) = key else {
			tracing::warn!("skipping an old shape without an id");
			return None;
		};
		let parent = record
			.get("parent")
			.and_then(Value::as_str)
			.filter(|p| *p != "page");
		let locked = record
			.get("locked")
			.and_then(Value::as_bool)
			.unwrap_or(false);
		Self::common(key, parent, locked, record)
	}

	fn common(
		key: &'a str,
		parent: Option<&'a str>,
		locked: bool,
		record: &'a Value,
	) -> Option<Self> {
		let Some(kind) = record.get("type").and_then(Value::as_str) else {
			tracing::warn!(key, "skipping an old shape without a type");
			return None;
		};
		static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
		let props = match record.get("props") {
			Some(Value::Object(props)) => props,
			_ => &EMPTY,
		};
		let num = |name: &str| {
			record
				.get(name)
				.and_then(Value::as_f64)
				.filter(|v| v.is_finite())
		};
		Some(Self {
			key,
			parent,
			index: record.get("index").and_then(Value::as_str),
			x: num("x").unwrap_or(0.0),
			y: num("y").unwrap_or(0.0),
			rotation: num("rotation").unwrap_or(0.0),
			opacity: num("opacity").unwrap_or(1.0),
			locked,
			kind,
			props,
		})
	}
}

/// One old arrow binding, either format.
struct OldBind<'a> {
	arrow:   &'a str,
	target:  &'a str,
	end:     bool,
	anchor:  DVec2,
	precise: bool,
}

impl<'a> OldBind<'a> {
	/// A TS binding record: `fromId`, `toId`, `props: {terminal,
	/// normalizedAnchor, isPrecise}`.
	fn from_record(record: &'a Value) -> Option<Self> {
		let props = record.get("props")?;
		Self::common(record, props, "normalizedAnchor", "isPrecise")
	}

	/// A native binding: `fromId`, `toId`, `terminal`, `anchor`, `precise`.
	fn from_native(record: &'a Value) -> Option<Self> {
		Self::common(record, record, "anchor", "precise")
	}

	fn common(record: &'a Value, props: &'a Value, anchor: &str, precise: &str) -> Option<Self> {
		let bind = Self {
			arrow:   record.get("fromId")?.as_str()?,
			target:  record.get("toId")?.as_str()?,
			end:     props.get("terminal")?.as_str()? == "end",
			anchor:  props
				.get(anchor)
				.and_then(point)
				.unwrap_or(DVec2::splat(0.5)),
			// Both engines' loaders defaulted to a precise pin.
			precise: props.get(precise).and_then(Value::as_bool).unwrap_or(true),
		};
		Some(bind)
	}
}

/// What an old shape became.
enum Converted {
	/// A shape of this kind.
	Kind(Kind),
	/// A scene tile: a group around this titled rectangle.
	Scene(Geo),
}

/// One import's state.
struct Import<'a> {
	ids:     &'a mut Ids,
	files:   Option<&'a Map<String, Value>>,
	/// Old id → new id, for every old shape.
	mapped:  HashMap<&'a str, Id>,
	/// Asset key or data URL → the asset decoded from it (`None`: unusable).
	sources: HashMap<&'a str, Option<AssetId>>,
	assets:  HashMap<AssetId, Asset>,
}

impl<'a> Import<'a> {
	fn new(ids: &'a mut Ids, files: Option<&'a Map<String, Value>>) -> Self {
		Self {
			ids,
			files,
			mapped: HashMap::default(),
			sources: HashMap::default(),
			assets: HashMap::default(),
		}
	}

	fn run(mut self, olds: &[OldShape<'a>], binds: &[OldBind<'a>]) -> Snapshot {
		for old in olds {
			if !self.mapped.contains_key(old.key) {
				let id = self.ids.mint();
				self.mapped.insert(old.key, id);
			}
		}

		let mut shapes: Vec<Shape> = Vec::with_capacity(olds.len());
		let mut fresh: Vec<bool> = Vec::with_capacity(olds.len());
		// Scene group id → its rectangle's position in `shapes`.
		let mut scenes: HashMap<Id, usize> = HashMap::default();
		let mut taken: HashSet<Id> = HashSet::default();
		for old in olds {
			let Some(converted) = self.convert(old) else {
				continue;
			};
			let id = self.mapped[old.key];
			if !taken.insert(id) {
				tracing::warn!(key = old.key, "skipping a duplicate old shape id");
				continue;
			}
			let index = old.index.and_then(ZIndex::parse);
			fresh.push(index.is_none());
			let mut shape = Shape {
				id,
				parent: old.parent.and_then(|p| self.mapped.get(p).copied()),
				index: index.unwrap_or_else(ZIndex::first),
				x: old.x,
				y: old.y,
				rotation: old.rotation,
				opacity: old.opacity.clamp(0.0, 1.0) as f32,
				locked: old.locked,
				kind: Kind::Group,
			};
			match converted {
				Converted::Kind(kind) => {
					let alpha = shape_alpha(old.props);
					shape.opacity *= alpha;
					shape.kind = kind;
					shapes.push(shape);
				},
				Converted::Scene(rect) => {
					let mut card = Shape::new(self.ids.mint(), ZIndex::first(), Kind::Geo(rect));
					card.parent = Some(id);
					card.locked = old.locked;
					shapes.push(shape);
					scenes.insert(id, shapes.len());
					shapes.push(card);
					fresh.push(false);
				},
			}
		}

		// Parents that were not imported (unknown kinds, dangling ids) leave
		// their children on the page.
		let present: HashMap<Id, usize> = shapes.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
		for shape in &mut shapes {
			if shape.parent.is_some_and(|p| !present.contains_key(&p)) {
				shape.parent = None;
			}
		}

		self.fold_binds(&mut shapes, &present, &scenes, binds);
		assign_indexes(&mut shapes, &fresh, &scenes);

		shapes.sort_unstable_by_key(|s| s.id);
		let mut assets: Vec<Asset> = self.assets.into_values().collect();
		assets.sort_unstable_by_key(|a| a.id);
		Snapshot { format: FORMAT, meta: Meta::default(), shapes, assets }
	}

	/// Arrow bindings into the arrows' terminals. A binding to a scene tile
	/// binds to its rectangle, which keeps the tile's box.
	fn fold_binds(
		&self,
		shapes: &mut [Shape],
		present: &HashMap<Id, usize>,
		scenes: &HashMap<Id, usize>,
		binds: &[OldBind<'a>],
	) {
		for bind in binds {
			let (Some(&arrow), Some(&target)) =
				(self.mapped.get(bind.arrow), self.mapped.get(bind.target))
			else {
				tracing::warn!(arrow = bind.arrow, target = bind.target, "dropping a dangling binding");
				continue;
			};
			let target = match scenes.get(&target) {
				Some(&card) => shapes[card].id,
				None => target,
			};
			if arrow == target || !present.contains_key(&target) {
				tracing::warn!(arrow = bind.arrow, target = bind.target, "dropping a dangling binding");
				continue;
			}
			let Some(&at) = present.get(&arrow) else {
				continue;
			};
			let Kind::Arrow(props) = &mut shapes[at].kind else {
				tracing::warn!(
					shape = bind.arrow,
					"dropping a binding from a shape that is not an arrow"
				);
				continue;
			};
			let terminal = if bind.end {
				&mut props.end
			} else {
				&mut props.start
			};
			terminal.bind = Some(Bind { target, anchor: bind.anchor, precise: bind.precise });
		}
	}

	fn convert(&mut self, old: &OldShape<'a>) -> Option<Converted> {
		let p = old.props;
		let (fill, fill_style) = fill(p);
		let kind = match old.kind {
			"rect" | "ellipse" | "diamond" | "triangle" => Kind::Geo(Geo {
				form: match old.kind {
					"ellipse" => Form::Ellipse,
					"diamond" => Form::Diamond,
					"triangle" => Form::Triangle,
					_ => Form::Rect,
				},
				w: num(p, "w").unwrap_or(160.0),
				h: num(p, "h").unwrap_or(100.0),
				stroke: stroke(p, "color"),
				fill,
				label: label(p),
				fill_style,
				grown: DVec2::ZERO,
			}),
			// tldraw's sticky note: a 200-unit square at its `scale`, grown
			// down by `growY` for its text.
			"note" => {
				let scale = num(p, "scale").filter(|s| *s > 0.0).unwrap_or(1.0);
				let grow = num(p, "growY").unwrap_or(0.0).max(0.0) * scale;
				let w = num(p, "w").unwrap_or(200.0 * scale);
				let h = num(p, "h").unwrap_or(200.0 * scale + grow);
				let color = text(p, &["color"])
					.and_then(crate::tldraw::color)
					.or_else(|| color(p, "color"))
					.unwrap_or(Color::Swatch(Swatch::YELLOW));
				Kind::Geo(Geo {
					form: Form::Note,
					w,
					h,
					stroke: Stroke { color, ..Stroke::default() },
					fill: None,
					label: Label {
						text:  text(p, &["text"]).unwrap_or_default().to_owned(),
						style: TextStyle {
							color: Color::Swatch(Swatch::INK),
							size: num32(p, "fontSize").unwrap_or(24.0),
							align: align(text(p, &["align", "textAlign"]), Align::Center),
							valign: valign(
								text(p, &["verticalAlign", "textVerticalAlign"]),
								VAlign::Middle,
							),
							..TextStyle::default()
						},
						bold:  BoldSpans::NONE,
					},
					fill_style: FillStyle::Solid,
					grown: DVec2::new(0.0, grow.min(h.abs())),
				})
			},
			"line" => {
				let start = p.get("start").and_then(point);
				let end = p.get("end").and_then(point);
				let pair = |a: &str, b: &str| Some(DVec2::new(num(p, a)?, num(p, b)?));
				Kind::Line(Line {
					start:     start.or_else(|| pair("x1", "y1")).unwrap_or(DVec2::ZERO),
					end:       end
						.or_else(|| pair("x2", "y2"))
						.unwrap_or(DVec2::new(120.0, 0.0)),
					stroke:    stroke(p, "color"),
					heads:     heads(p, Head::None),
					waypoints: Vec::new(),
					spline:    false,
				})
			},
			"arrow" => Kind::Arrow(Arrow {
				start:     Terminal {
					point: p.get("start").and_then(point).unwrap_or(DVec2::ZERO),
					bind:  None,
				},
				end:       Terminal {
					point: p
						.get("end")
						.and_then(point)
						.unwrap_or(DVec2::new(120.0, 0.0)),
					bind:  None,
				},
				route:     match text(p, &["connection", "connectionStyle"]) {
					Some("curve") => Route::Curve,
					Some("elbow") => Route::Elbow,
					_ => Route::Straight,
				},
				bend:      p.get("bend").and_then(point),
				waypoints: points(p, "waypoints"),
				stroke:    stroke(p, "stroke"),
				heads:     heads(p, Head::Open),
				label:     text(p, &["verb"]).unwrap_or_default().to_owned(),
				label_at:  0.5,
			}),
			"ink" | "highlight" => {
				let highlight =
					old.kind == "highlight" || text(p, &["blendMode"]).is_some_and(|b| b == "multiply");
				let points: Arc<[InkPoint]> = match p.get("points") {
					Some(Value::Array(points)) => points
						.iter()
						.filter_map(|v| {
							let n = |k: &str| v.get(k).and_then(Value::as_f64).and_then(narrow);
							Some(InkPoint {
								x:        n("x")?,
								y:        n("y")?,
								pressure: n("force").or_else(|| n("pressure")).unwrap_or(0.5),
							})
						})
						.collect(),
					_ => Arc::from([]),
				};
				if points.is_empty() {
					tracing::warn!(key = old.key, "skipping an ink stroke without points");
					return None;
				}
				Kind::Ink(Ink {
					pen: if highlight {
						Pen::Highlighter
					} else {
						Pen::Ink
					},
					color: color(p, "color").unwrap_or_default(),
					size: num32(p, "size").unwrap_or(4.0),
					points,
					pressure: if flag(p, &["simulatePressure"]) {
						Pressure::Simulated
					} else {
						Pressure::Real
					},
					thinning: num32(p, "thinning").unwrap_or(0.5),
					smoothing: num32(p, "smoothing").unwrap_or(0.5),
					streamline: num32(p, "streamline").unwrap_or(0.42),
					easing: match text(p, &["easing"]) {
						Some("linear") => Easing::Linear,
						Some("easeOutSine") => Easing::Sine,
						_ => Easing::Pen,
					},
					nib: None,
					// tldraw's `isClosed` draw strokes; its highlighter's never
					// close.
					closed: !highlight && flag(p, &["isClosed"]),
					fill,
					fill_style,
				})
			},
			"polygon" => {
				let points = points(p, "points");
				if points.len() < 3 {
					tracing::warn!(key = old.key, "skipping a polygon with fewer than 3 points");
					return None;
				}
				Kind::Polygon(Polygon {
					points,
					stroke: stroke(p, "color"),
					fill,
					label: label(p),
					fill_style,
					grown: DVec2::ZERO,
				})
			},
			"curve" => {
				let points = points(p, "points");
				if points.len() < 2 {
					tracing::warn!(key = old.key, "skipping a curve with fewer than 2 points");
					return None;
				}
				Kind::Curve(Curve {
					points,
					closed: flag(p, &["closed"]),
					stroke: stroke(p, "color"),
					fill,
					fill_style,
				})
			},
			"text" => Kind::Text(Text {
				text:     text(p, &["text"]).unwrap_or_default().to_owned(),
				w:        num(p, "w").unwrap_or(160.0),
				h:        num(p, "h").unwrap_or(40.0),
				style:    TextStyle {
					color:     color(p, "color").unwrap_or_default(),
					size:      num32(p, "fontSize").unwrap_or(20.0),
					align:     align(text(p, &["align", "textAlign"]), Align::Start),
					valign:    valign(text(p, &["valign", "textVerticalAlign"]), VAlign::Top),
					bold:      flag(p, &["bold", "textBold"]),
					italic:    flag(p, &["italic", "textItalic"]),
					underline: flag(p, &["underline", "textUnderline"]),
				},
				// The Rust engine's default; TS text had no such field.
				autosize: p.get("autosize").and_then(Value::as_bool).unwrap_or(true),
				bold:     BoldSpans::NONE,
			}),
			"image" => {
				let Some(src) = p.get("src").and_then(Value::as_str) else {
					tracing::warn!(key = old.key, "skipping an image without a source");
					return None;
				};
				let asset = self.asset(src)?;
				let natural = self
					.assets
					.get(&asset)
					.map(|a| (f64::from(a.width), f64::from(a.height)));
				let crop = p.get("crop").and_then(|c| {
					let n =
						|v: &Value, k: &str| v.get(k).and_then(Value::as_f64).filter(|v| v.is_finite());
					if let (Some(tl), Some(br), Some((w, h))) =
						(c.get("topLeft"), c.get("bottomRight"), natural)
					{
						// tldraw's own: corners as fractions of the picture.
						let (x0, y0) = (n(tl, "x")?, n(tl, "y")?);
						let (x1, y1) = (n(br, "x")?, n(br, "y")?);
						return Some(Crop { x: x0 * w, y: y0 * h, w: (x1 - x0) * w, h: (y1 - y0) * h });
					}
					Some(Crop { x: n(c, "x")?, y: n(c, "y")?, w: n(c, "w")?, h: n(c, "h")? })
				});
				Kind::Image(Image {
					asset,
					w: num(p, "w").unwrap_or(160.0),
					h: num(p, "h").unwrap_or(100.0),
					crop,
				})
			},
			"group" => Kind::Group,
			"scene" | "ui_scene" | "flow_scene" | "data_scene" => {
				let scene = match old.kind {
					"ui_scene" => "ui",
					"flow_scene" => "flow",
					"data_scene" => "data",
					_ => text(p, &["kind"]).unwrap_or("ui"),
				};
				let slot = |key: &str, slot: &str| {
					color(p, key).or_else(|| scene_swatch(&format!("@scene-{scene}-{slot}")))
				};
				return Some(Converted::Scene(Geo {
					form:       Form::Rect,
					w:          num(p, "w").unwrap_or(240.0),
					h:          num(p, "h").unwrap_or(180.0),
					stroke:     Stroke {
						color: slot("color", "border").unwrap_or_default(),
						width: 1.0,
						dash:  Dash::Solid,
					},
					fill:       Some(slot("fill", "body").unwrap_or(Color::Swatch(Swatch::PAPER))),
					label:      Label {
						text:  text(p, &["name"]).unwrap_or_default().to_owned(),
						style: TextStyle {
							color: slot("headerTextColor", "text").unwrap_or_default(),
							size: 14.0,
							align: Align::Start,
							valign: VAlign::Top,
							bold: true,
							..TextStyle::default()
						},
						bold:  BoldSpans::NONE,
					},
					fill_style: Default::default(),
					grown:      DVec2::ZERO,
				}));
			},
			other => {
				tracing::warn!(key = old.key, kind = other, "skipping an old shape of unknown kind");
				return None;
			},
		};
		Some(Converted::Kind(kind))
	}

	/// The asset an image source names: a key into the file's assets, or a
	/// data URL itself.
	fn asset(&mut self, src: &'a str) -> Option<AssetId> {
		if let Some(&known) = self.sources.get(src) {
			return known;
		}
		let url = match self.files.and_then(|files| files.get(src)) {
			Some(Value::String(url)) => url.as_str(),
			_ => src,
		};
		let decoded = Asset::from_data_url(url);
		if decoded.is_none() {
			tracing::warn!(src = %src.chars().take(64).collect::<String>(), "skipping an image whose pixels are missing");
		}
		let id = decoded.map(|asset| {
			let id = asset.id;
			self.assets.entry(id).or_insert(asset);
			id
		});
		self.sources.insert(src, id);
		id
	}
}

/// Assigns keys to shapes whose old index was missing or malformed (after
/// their valid siblings, in file order) and puts each scene's rectangle
/// behind the tile's former children.
fn assign_indexes(shapes: &mut [Shape], fresh: &[bool], scenes: &HashMap<Id, usize>) {
	let is_card =
		|shapes: &[Shape], i: usize| shapes[i].parent.is_some_and(|p| scenes.get(&p) == Some(&i));
	let mut top: HashMap<Option<Id>, ZIndex> = HashMap::default();
	for (i, shape) in shapes.iter().enumerate() {
		if fresh[i] || is_card(shapes, i) {
			continue;
		}
		match top.get_mut(&shape.parent) {
			Some(key) if *key >= shape.index => {},
			Some(key) => key.clone_from(&shape.index),
			None => {
				top.insert(shape.parent, shape.index.clone());
			},
		}
	}
	for (shape, &fresh) in shapes.iter_mut().zip(fresh) {
		if fresh {
			let key = ZIndex::between(top.get(&shape.parent), None);
			top.insert(shape.parent, key.clone());
			shape.index = key;
		}
	}
	let mut lowest: HashMap<Id, ZIndex> = HashMap::default();
	for (i, shape) in shapes.iter().enumerate() {
		let Some(group) = shape.parent.filter(|p| scenes.contains_key(p)) else {
			continue;
		};
		if is_card(shapes, i) {
			continue;
		}
		match lowest.get_mut(&group) {
			Some(key) if *key <= shape.index => {},
			Some(key) => key.clone_from(&shape.index),
			None => {
				lowest.insert(group, shape.index.clone());
			},
		}
	}
	for (group, &card) in scenes {
		shapes[card].index = ZIndex::between(None, lowest.get(group));
	}
}

/// The extra translucency some old props carried (`props.opacity`).
fn shape_alpha(props: &Map<String, Value>) -> f32 {
	num(props, "opacity").map_or(1.0, |a| a.clamp(0.0, 1.0) as f32)
}

fn num(props: &Map<String, Value>, key: &str) -> Option<f64> {
	props
		.get(key)
		.and_then(Value::as_f64)
		.filter(|v| v.is_finite())
}

/// [`num`] narrowed to `f32`, `None` when it does not fit one.
fn num32(props: &Map<String, Value>, key: &str) -> Option<f32> {
	num(props, key).and_then(narrow)
}

/// `value` as a finite `f32`: `None` when it is out of `f32`'s range (`as`
/// would make it infinite) or not finite.
fn narrow(value: f64) -> Option<f32> {
	Some(value as f32).filter(|v| v.is_finite())
}

fn text<'p>(props: &'p Map<String, Value>, keys: &[&str]) -> Option<&'p str> {
	keys
		.iter()
		.find_map(|k| props.get(*k).and_then(Value::as_str))
}

fn flag(props: &Map<String, Value>, keys: &[&str]) -> bool {
	keys
		.iter()
		.find_map(|k| props.get(*k).and_then(Value::as_bool))
		.unwrap_or(false)
}

/// `{x, y}` or `[x, y]`.
fn point(value: &Value) -> Option<DVec2> {
	let (x, y) = match value {
		Value::Object(o) => (o.get("x")?.as_f64()?, o.get("y")?.as_f64()?),
		Value::Array(a) if a.len() >= 2 => (a[0].as_f64()?, a[1].as_f64()?),
		_ => return None,
	};
	(x.is_finite() && y.is_finite()).then_some(DVec2::new(x, y))
}

fn points(props: &Map<String, Value>, key: &str) -> Vec<DVec2> {
	match props.get(key) {
		Some(Value::Array(items)) => items.iter().filter_map(point).collect(),
		_ => Vec::new(),
	}
}

fn dash(props: &Map<String, Value>) -> Dash {
	match text(props, &["dash"]) {
		Some("dashed") => Dash::Dashed,
		Some("dotted") => Dash::Dotted,
		_ => Dash::Solid,
	}
}

fn stroke(props: &Map<String, Value>, color_key: &str) -> Stroke {
	Stroke {
		// A transparent outline stays invisible: fully transparent black.
		color: match token(props, color_key) {
			Some(Token::Clear) => Color::Rgba(Rgba8([0, 0, 0, 0])),
			Some(Token::Color(c)) => c,
			None => Color::default(),
		},
		width: num32(props, "strokeWidth").unwrap_or(2.0),
		dash:  dash(props),
	}
}

/// A shape's `fill`: one of tldraw's fill styles in the shape's `color`
/// ([`crate::tldraw::fill`]), else an old color token (painted solid);
/// `none` and `transparent` leave it hollow.
fn fill(props: &Map<String, Value>) -> (Option<Color>, FillStyle) {
	let color = color(props, "color").unwrap_or_default();
	if let Some((color, style)) =
		text(props, &["fill"]).and_then(|name| crate::tldraw::fill(name, color))
	{
		return (Some(color), style);
	}
	let color = match token(props, "fill") {
		Some(Token::Color(c)) => Some(c),
		Some(Token::Clear) | None => None,
	};
	(color, FillStyle::Solid)
}

fn color(props: &Map<String, Value>, key: &str) -> Option<Color> {
	match token(props, key) {
		Some(Token::Color(c)) => Some(c),
		_ => None,
	}
}

fn label(props: &Map<String, Value>) -> Label {
	Label {
		text:  text(props, &["text"]).unwrap_or_default().to_owned(),
		style: TextStyle {
			color:     color(props, "textColor").unwrap_or_default(),
			size:      num32(props, "fontSize").unwrap_or(18.0),
			align:     align(text(props, &["textAlign"]), Align::Center),
			valign:    valign(text(props, &["textVerticalAlign"]), VAlign::Middle),
			bold:      flag(props, &["textBold"]),
			italic:    flag(props, &["textItalic"]),
			underline: flag(props, &["textUnderline"]),
		},
		bold:  BoldSpans::NONE,
	}
}

fn align(name: Option<&str>, default: Align) -> Align {
	match name {
		Some("left" | "start") => Align::Start,
		Some("center" | "middle") => Align::Center,
		Some("right" | "end") => Align::End,
		_ => default,
	}
}

fn valign(name: Option<&str>, default: VAlign) -> VAlign {
	match name {
		Some("top" | "start") => VAlign::Top,
		Some("middle") => VAlign::Middle,
		Some("bottom" | "end") => VAlign::Bottom,
		_ => default,
	}
}

fn heads(props: &Map<String, Value>, end: Head) -> Heads {
	let head = |keys: &[&str], default: Head| match text(props, keys) {
		Some("none") => Head::None,
		Some("open") => Head::Open,
		Some("filled" | "triangle") => Head::Filled,
		Some("bar") => Head::Bar,
		Some("dot" | "circle") => Head::Dot,
		Some("diamond") => Head::Diamond,
		_ => default,
	};
	Heads {
		start: head(&["startHead", "startArrowhead"], Head::None),
		end:   head(&["endHead", "endArrowhead"], end),
		size:  ["headSize", "arrowheadSize"]
			.iter()
			.find_map(|k| num32(props, k))
			.filter(|s| *s > 0.0),
	}
}

/// An old color token.
enum Token {
	/// `transparent`.
	Clear,
	/// A palette slot or fixed color.
	Color(Color),
}

/// Old color tokens: `@0`–`@f` and `#hex` map 1:1, `transparent` clears,
/// the legacy aliases `@fg`/`@fg-muted` become ink/muted, `@canvas-bg`
/// paper, and scene-tile tokens their nearest palette slot. Unknown tokens
/// are `None` (the caller's default).
fn token(props: &Map<String, Value>, key: &str) -> Option<Token> {
	let raw = props.get(key)?.as_str()?.trim();
	let parsed = match raw {
		"transparent" | "none" => Some(Token::Clear),
		"@fg" => Some(Token::Color(Color::Swatch(Swatch::INK))),
		"@fg-muted" => Some(Token::Color(Color::Swatch(Swatch::MUTED))),
		"@canvas-bg" => Some(Token::Color(Color::Swatch(Swatch::PAPER))),
		_ if raw.starts_with("@scene-") => scene_swatch(raw).map(Token::Color),
		_ => {
			let short = raw
				.strip_prefix('#')
				.filter(|h| h.len() == 3 || h.len() == 4);
			match short {
				Some(hex) => {
					let long: String = hex.chars().flat_map(|c| [c, c]).collect();
					format!("#{long}").parse().ok().map(Token::Color)
				},
				None => raw.to_ascii_lowercase().parse().ok().map(Token::Color),
			}
		},
	};
	if parsed.is_none() {
		tracing::warn!(token = raw, "unknown old color token, using the default");
	}
	parsed
}

/// The light-theme palette both old engines shipped, slot by slot.
const LIGHT: [u32; 16] = [
	0x0f172a, 0xef4444, 0xf59e0b, 0xeab308, 0x22c55e, 0x10b981, 0x06b6d4, 0x0ea5e9, 0x2563eb,
	0x7c3aed, 0xec4899, 0x6366f1, 0x475569, 0x94a3b8, 0xcbd5e1, 0xffffff,
];

/// A scene-tile token's light-theme color, as the old engines defined it.
fn scene_rgb(token: &str) -> Option<u32> {
	Some(match token {
		"@scene-ui-body" => 0xeef2ff,
		"@scene-ui-header" => 0xe0e7ff,
		"@scene-ui-text" => 0x312e81,
		"@scene-ui-border" => 0x6366f1,
		"@scene-flow-body" => 0xecfdf5,
		"@scene-flow-header" => 0xd1fae5,
		"@scene-flow-text" => 0x064e3b,
		"@scene-flow-border" => 0x10b981,
		"@scene-data-body" => 0xfffbeb,
		"@scene-data-header" => 0xfef3c7,
		"@scene-data-text" => 0x78350f,
		"@scene-data-border" => 0xf59e0b,
		_ => return None,
	})
}

/// The palette slot nearest (in sRGB) to a scene-tile token's color.
fn scene_swatch(token: &str) -> Option<Color> {
	let rgb = scene_rgb(token)?;
	let channels = |c: u32| [(c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff].map(|v| v as i32);
	let target = channels(rgb);
	let slot = (0..16u8).min_by_key(|&i| {
		let c = channels(LIGHT[usize::from(i)]);
		(0..3).map(|k| (c[k] - target[k]).pow(2)).sum::<i32>()
	})?;
	Swatch::new(slot).map(Color::Swatch)
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::*;

	fn import_json(value: &Value) -> Snapshot {
		import(&serde_json::to_vec(value).unwrap(), &mut Ids::new(11)).unwrap()
	}

	fn find(snapshot: &Snapshot, pred: impl Fn(&Shape) -> bool) -> &Shape {
		snapshot
			.shapes
			.iter()
			.find(|s| pred(s))
			.expect("shape present")
	}

	fn box_props(text: &str) -> Value {
		json!({
			"w": 100.0, "h": 50.0, "seed": 1, "color": "@fg-muted", "fill": "transparent",
			"strokeWidth": 3.0, "dash": "dashed", "text": text, "textColor": "@2",
			"fontSize": 22.0, "textAlign": "left", "textVerticalAlign": "bottom",
			"textBold": true, "textItalic": false, "textUnderline": false
		})
	}

	fn png_data_url(width: u32, height: u32) -> String {
		let mut bytes = Vec::new();
		let pixels = vec![Rgba8([1, 2, 3, 255]); (width * height) as usize];
		stencil_image::encode_png(width, height, &pixels, &mut bytes).unwrap();
		format!("data:image/png;base64,{}", STANDARD.encode(bytes))
	}

	#[test]
	fn native_snapshot_maps_kinds_and_folds_bindings() {
		let native = json!({
			"version": 1,
			"shapes": [
				{"id": "000000000000000a", "parent": "page", "index": "a1", "x": 10.0, "y": 20.0,
				 "rotation": 0.5, "opacity": 1.0, "locked": true, "type": "diamond",
				 "props": box_props("hi")},
				{"id": "000000000000000b", "parent": "page", "index": "a2", "x": 0.0, "y": 0.0,
				 "rotation": 0.0, "opacity": 1.0, "locked": false, "type": "arrow",
				 "props": {"start": {"x": 0.0, "y": 0.0}, "end": {"x": 50.0, "y": 5.0},
					"verb": "calls", "stroke": "#ff8800", "strokeWidth": 2.0, "dash": "solid",
					"seed": 1, "startHead": "circle", "endHead": "triangle", "headSize": null,
					"connection": "elbow", "bend": {"x": 25.0, "y": 0.0}, "waypoints": []}},
				{"id": "000000000000000c", "parent": "page", "index": "a3", "x": 1.0, "y": 2.0,
				 "rotation": 0.0, "opacity": 0.5, "locked": false, "type": "highlight",
				 "props": {"seed": 1, "color": "@3", "size": 12.0, "thinning": 0.0,
					"smoothing": 0.5, "streamline": 0.4,
					"points": [{"x": 0.0, "y": 0.0, "force": 0.5}, {"x": 4.0, "y": 1.0, "force": 0.7}],
					"simulatePressure": true, "easing": "easeOutSine", "opacity": 0.5,
					"blendMode": "multiply"}},
				{"id": "000000000000000d", "parent": "page", "index": "a4", "x": 0.0, "y": 0.0,
				 "rotation": 0.0, "opacity": 1.0, "locked": false, "type": "line",
				 "props": {"seed": 1, "color": "@1", "strokeWidth": 2.0, "dash": "dotted",
					"start": {"x": 0.0, "y": 0.0}, "end": {"x": 9.0, "y": 0.0},
					"startHead": "none", "endHead": "bar", "headSize": 7.0}},
				{"id": "000000000000000e", "parent": "page", "index": "a5", "x": 0.0, "y": 0.0,
				 "rotation": 0.0, "opacity": 1.0, "locked": false, "type": "text",
				 "props": {"text": "note", "w": 80.0, "h": 30.0, "color": "@fg", "fontSize": 16.0,
					"align": "right", "valign": "middle", "bold": false, "italic": true,
					"underline": false, "autosize": false}},
				{"id": "000000000000000f", "parent": "page", "index": "a6", "x": 0.0, "y": 0.0,
				 "rotation": 0.0, "opacity": 1.0, "locked": false, "type": "curve",
				 "props": {"points": [{"x": 0.0, "y": 0.0}, {"x": 5.0, "y": 5.0}, {"x": 9.0, "y": 0.0}],
					"color": "#abc", "strokeWidth": 2.0, "dash": "solid", "closed": true,
					"fill": "@e"}}
			],
			"bindings": [
				{"id": "0000000000000001", "fromId": "000000000000000b", "toId": "000000000000000a",
				 "terminal": "end", "anchor": {"x": 0.25, "y": 0.75}, "precise": true},
				{"id": "0000000000000002", "fromId": "000000000000000b", "toId": "000000000000000a",
				 "terminal": "start", "anchor": {"x": 0.5, "y": 0.5}, "precise": false}
			]
		});
		let snapshot = import_json(&native);
		assert_eq!(snapshot.shapes.len(), 6);

		let geo = find(&snapshot, |s| matches!(s.kind, Kind::Geo(_)));
		assert_eq!((geo.x, geo.y, geo.rotation, geo.locked), (10.0, 20.0, 0.5, true));
		assert_eq!(geo.index.as_str(), "a1");
		let Kind::Geo(g) = &geo.kind else {
			unreachable!()
		};
		assert_eq!(g.form, Form::Diamond);
		assert_eq!((g.w, g.h, g.fill), (100.0, 50.0, None));
		assert_eq!(g.stroke, Stroke {
			color: Color::Swatch(Swatch::MUTED),
			width: 3.0,
			dash:  Dash::Dashed,
		});
		assert_eq!(g.label.text, "hi");
		assert_eq!(g.label.style.color, Color::Swatch(Swatch::ORANGE));
		assert_eq!((g.label.style.align, g.label.style.valign), (Align::Start, VAlign::Bottom));
		assert!(g.label.style.bold && g.label.style.size == 22.0);

		let arrow = find(&snapshot, |s| matches!(s.kind, Kind::Arrow(_)));
		let Kind::Arrow(a) = &arrow.kind else {
			unreachable!()
		};
		assert_eq!(a.label, "calls");
		assert_eq!(a.route, Route::Elbow);
		assert_eq!(a.bend, Some(DVec2::new(25.0, 0.0)));
		assert_eq!((a.heads.start, a.heads.end, a.heads.size), (Head::Dot, Head::Filled, None));
		assert_eq!(a.stroke.color, "#ff8800".parse().unwrap());
		assert_eq!(a.end.point, DVec2::new(50.0, 5.0));
		assert_eq!(
			a.end.bind,
			Some(Bind { target: geo.id, anchor: DVec2::new(0.25, 0.75), precise: true })
		);
		assert_eq!(a.start.bind.map(|b| (b.target, b.precise)), Some((geo.id, false)));

		let ink = find(&snapshot, |s| matches!(s.kind, Kind::Ink(_)));
		let Kind::Ink(i) = &ink.kind else {
			unreachable!()
		};
		assert_eq!(
			(i.pen, i.pressure, i.easing),
			(Pen::Highlighter, Pressure::Simulated, Easing::Sine)
		);
		assert_eq!(i.points[1], InkPoint { x: 4.0, y: 1.0, pressure: 0.7 });
		assert!((ink.opacity - 0.25).abs() < 1e-6, "record and props opacity multiply");

		let line = find(&snapshot, |s| matches!(s.kind, Kind::Line(_)));
		let Kind::Line(l) = &line.kind else {
			unreachable!()
		};
		assert_eq!((l.end, l.heads.end, l.heads.size), (DVec2::new(9.0, 0.0), Head::Bar, Some(7.0)));
		assert_eq!(l.stroke.dash, Dash::Dotted);

		let text = find(&snapshot, |s| matches!(s.kind, Kind::Text(_)));
		let Kind::Text(t) = &text.kind else {
			unreachable!()
		};
		assert_eq!((t.text.as_str(), t.autosize, t.style.align), ("note", false, Align::End));
		assert_eq!(t.style.color, Color::Swatch(Swatch::INK));
		assert!(t.style.italic);

		let curve = find(&snapshot, |s| matches!(s.kind, Kind::Curve(_)));
		let Kind::Curve(c) = &curve.kind else {
			unreachable!()
		};
		assert!(c.closed);
		assert_eq!(c.stroke.color, "#aabbcc".parse().unwrap());
		assert_eq!(c.fill, Some(Color::Swatch(Swatch::PALE)));
	}

	#[test]
	fn tldraw_fill_styles_and_closed_strokes_map() {
		let shape = |id: &str, kind: &str, props: Value| {
			let index = format!("a{}", &id[15..]);
			json!({"id": id, "parent": "page", "index": index, "x": 0.0, "y": 0.0, "rotation": 0.0,
				"opacity": 1.0, "locked": false, "type": kind, "props": props})
		};
		let rect = |id: &str, color: &str, fill: &str| {
			shape(id, "rect", json!({"w": 10.0, "h": 10.0, "color": color, "fill": fill}))
		};
		let points = json!([{"x": 0.0, "y": 0.0}, {"x": 9.0, "y": 0.0}, {"x": 1.0, "y": 1.0}]);
		let native = json!({"version": 1, "shapes": [
			rect("0000000000000001", "@1", "semi"),
			rect("0000000000000002", "@1", "solid"),
			rect("0000000000000003", "@0", "solid"),
			rect("0000000000000004", "@1", "fill"),
			rect("0000000000000005", "@1", "lined-fill"),
			rect("0000000000000006", "@1", "none"),
			shape("0000000000000007", "ink", json!({"color": "@8", "fill": "pattern",
				"isClosed": true, "points": points})),
			shape("0000000000000008", "highlight", json!({"color": "@3", "isClosed": true,
				"points": points})),
		]});
		let snapshot = import_json(&native);
		let red = Some(Color::Swatch(Swatch::RED));
		// In paint order: the import keeps it; the snapshot lists shapes by id.
		let mut shapes: Vec<_> = snapshot.shapes.iter().collect();
		shapes.sort_by(|a, b| a.index.cmp(&b.index));
		let fills: Vec<_> = shapes
			.into_iter()
			.map(|s| match &s.kind {
				Kind::Geo(g) => (g.fill, g.fill_style, false),
				Kind::Ink(i) => (i.fill, i.fill_style, i.closed),
				_ => unreachable!(),
			})
			.collect();
		assert_eq!(fills, [
			(red, FillStyle::Semi, false),
			(red, FillStyle::Solid, false),
			(Some(Color::Swatch(Swatch::PALE)), FillStyle::Solid, false),
			(red, FillStyle::Solid, false),
			(red, FillStyle::Pattern, false),
			(None, FillStyle::Solid, false),
			(Some(Color::Swatch(Swatch::BLUE)), FillStyle::Pattern, true),
			(None, FillStyle::Solid, false),
		]);
	}

	#[test]
	fn record_table_remaps_ids_parents_and_bindings() {
		let table = json!({
			"schemaVersion": 3,
			"records": {
				"shape:group-1": {"id": "shape:group-1", "typeName": "shape", "scope": "document",
					"type": "group", "parentId": "page:root", "index": "a1", "x": 100.0, "y": 0.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": false, "props": {}, "meta": {}},
				"shape:rect-a": {"id": "shape:rect-a", "typeName": "shape", "scope": "document",
					"type": "rect", "parentId": "shape:group-1", "index": "a1", "x": 10.0, "y": 20.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": true, "meta": {},
					"props": box_props("")},
				"shape:poly": {"id": "shape:poly", "typeName": "shape", "scope": "document",
					"type": "polygon", "parentId": "shape:group-1", "index": "not a key", "x": 0.0,
					"y": 0.0, "rotation": 0.0, "opacity": 1.0, "isLocked": false, "meta": {},
					"props": {"points": [{"x": 0, "y": 0}, {"x": 10, "y": 0}, {"x": 5, "y": 8}],
						"seed": 1, "color": "@8", "fill": "#ffffff80", "strokeWidth": 2,
						"dash": "solid", "text": "tri", "textColor": "@0", "fontSize": 18,
						"textAlign": "center", "textVerticalAlign": "middle", "textBold": false,
						"textItalic": false, "textUnderline": false}},
				"shape:arrow": {"id": "shape:arrow", "typeName": "shape", "scope": "document",
					"type": "arrow", "parentId": null, "index": "a2", "x": 0.0, "y": 0.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": false, "meta": {},
					"props": {"start": {"x": 0, "y": 0}, "end": {"x": 9, "y": 9}, "verb": "",
						"stroke": "@0", "strokeWidth": 2, "dash": "solid", "seed": 1,
						"startArrowhead": "none", "endArrowhead": "diamond", "arrowheadSize": 12,
						"connectionStyle": "curve"}},
				"shape:line": {"id": "shape:line", "typeName": "shape", "scope": "document",
					"type": "line", "parentId": "page:root", "index": "a3", "x": 0.0, "y": 0.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": false, "meta": {},
					"props": {"seed": 1, "color": "@0", "strokeWidth": 2, "dash": "solid",
						"x1": 1, "y1": 2, "x2": 3, "y2": 4}},
				"shape:ghost": {"id": "shape:ghost", "typeName": "shape", "scope": "document",
					"type": "sticky", "parentId": "page:root", "index": "a4", "x": 0.0, "y": 0.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": false, "meta": {}, "props": {}},
				"shape:orphan": {"id": "shape:orphan", "typeName": "shape", "scope": "document",
					"type": "rect", "parentId": "shape:ghost", "index": "a5", "x": 0.0, "y": 0.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": false, "meta": {},
					"props": box_props("")},
				"binding:1": {"id": "binding:1", "typeName": "binding", "scope": "document",
					"type": "arrow", "fromId": "shape:arrow", "toId": "shape:rect-a", "meta": {},
					"props": {"terminal": "end", "normalizedAnchor": {"x": 0.5, "y": 0.25},
						"isPrecise": true}},
				"binding:self": {"id": "binding:self", "typeName": "binding", "scope": "document",
					"type": "arrow", "fromId": "shape:arrow", "toId": "shape:arrow", "meta": {},
					"props": {"terminal": "start", "normalizedAnchor": {"x": 0.5, "y": 0.5},
						"isPrecise": false}}
			}
		});
		let snapshot = import_json(&table);
		assert_eq!(snapshot.shapes.len(), 6, "the unknown kind is skipped");

		let group = find(&snapshot, |s| s.kind == Kind::Group);
		let rect = find(&snapshot, |s| s.locked);
		let poly = find(&snapshot, |s| matches!(s.kind, Kind::Polygon(_)));
		assert_eq!((rect.parent, poly.parent), (Some(group.id), Some(group.id)));
		assert!(poly.index > rect.index, "a malformed index lands after valid siblings");
		let Kind::Polygon(p) = &poly.kind else {
			unreachable!()
		};
		assert_eq!(p.fill, Some("#ffffff80".parse().unwrap()));
		assert_eq!(p.label.text, "tri");

		let arrow = find(&snapshot, |s| matches!(s.kind, Kind::Arrow(_)));
		let Kind::Arrow(a) = &arrow.kind else {
			unreachable!()
		};
		assert_eq!(arrow.parent, None);
		assert_eq!(a.end.bind.map(|b| (b.target, b.anchor)), Some((rect.id, DVec2::new(0.5, 0.25))));
		assert_eq!(a.start.bind, None, "self bindings are dropped");
		assert_eq!((a.route, a.heads.end, a.heads.size), (Route::Curve, Head::Diamond, Some(12.0)));

		let line = find(&snapshot, |s| matches!(s.kind, Kind::Line(_)));
		let Kind::Line(l) = &line.kind else {
			unreachable!()
		};
		assert_eq!((l.start, l.end), (DVec2::new(1.0, 2.0), DVec2::new(3.0, 4.0)));

		let orphan = find(&snapshot, |s| s.index.as_str() == "a5");
		assert_eq!(orphan.parent, None, "a skipped parent leaves its child on the page");

		let mut ids: Vec<_> = snapshot.shapes.iter().map(|s| s.id).collect();
		ids.dedup();
		assert_eq!(ids.len(), 6);
	}

	#[test]
	fn envelope_decodes_assets_from_keys_and_inline_data_urls() {
		let keyed = png_data_url(3, 2);
		let inline = png_data_url(5, 4);
		let image = |id: &str, src: &str, index: &str| {
			json!({"id": id, "parent": "page", "index": index, "x": 0.0, "y": 0.0,
				"rotation": 0.0, "opacity": 1.0, "locked": false, "type": "image",
				"props": {"w": 30.0, "h": 20.0, "src": src, "naturalW": 3.0, "naturalH": 2.0,
					"crop": {"x": 1.0, "y": 0.0, "w": 2.0, "h": 2.0}}})
		};
		let file = json!({
			"stencil": 2,
			"snapshot": {"version": 1, "shapes": [
				image("01", "abc123", "a1"),
				image("02", "abc123", "a2"),
				image("03", &inline, "a3"),
				image("04", "missing", "a4"),
			], "bindings": []},
			"assets": {"abc123": keyed}
		});
		let snapshot = import_json(&file);
		assert_eq!(snapshot.shapes.len(), 3, "an image without pixels is skipped");
		assert_eq!(snapshot.assets.len(), 2, "one asset per distinct picture");
		let sizes: Vec<_> = snapshot
			.assets
			.iter()
			.map(|a| (a.width, a.height))
			.collect();
		assert!(sizes.contains(&(3, 2)) && sizes.contains(&(5, 4)));
		for asset in &snapshot.assets {
			assert_eq!(asset.mime, "image/png");
			assert_eq!(asset.id, AssetId::of(&asset.bytes));
		}
		for shape in &snapshot.shapes {
			let Kind::Image(image) = &shape.kind else {
				panic!("{shape:?}")
			};
			assert!(snapshot.assets.iter().any(|a| a.id == image.asset));
			assert_eq!(image.crop, Some(Crop { x: 1.0, y: 0.0, w: 2.0, h: 2.0 }));
		}
	}

	#[test]
	fn tldraw_crops_in_fractions_become_pixels() {
		let image = json!({"id": "01", "parent": "page", "index": "a1", "x": 0.0, "y": 0.0,
			"rotation": 0.0, "opacity": 1.0, "locked": false, "type": "image",
			"props": {"w": 30.0, "h": 20.0, "src": png_data_url(4, 2),
				"crop": {"topLeft": {"x": 0.5, "y": 0.0}, "bottomRight": {"x": 1.0, "y": 0.5}}}});
		let file =
			json!({"stencil": 2, "snapshot": {"version": 1, "shapes": [image], "bindings": []}});
		let snapshot = import_json(&file);
		let Kind::Image(image) = &snapshot.shapes[0].kind else {
			panic!("{:?}", snapshot.shapes)
		};
		assert_eq!(image.crop, Some(Crop { x: 2.0, y: 0.0, w: 2.0, h: 1.0 }));
	}

	#[test]
	fn scene_tiles_become_titled_groups_with_their_children() {
		let file = json!({
			"stencil": 2,
			"snapshot": {"schemaVersion": 3, "records": {
				"shape:scene": {"id": "shape:scene", "typeName": "shape", "type": "flow_scene",
					"parentId": "page:root", "index": "a1", "x": 50.0, "y": 60.0, "rotation": 0.0,
					"opacity": 1.0, "isLocked": false,
					"props": {"name": "Checkout", "intent": "", "w": 300.0, "h": 200.0, "seed": 1,
						"color": "@scene-flow-border", "fill": "@scene-flow-body",
						"headerFill": "@scene-flow-header", "headerTextColor": "@scene-flow-text",
						"proposed": false, "handler": "", "steps": []}},
				"shape:child": {"id": "shape:child", "typeName": "shape", "type": "ellipse",
					"parentId": "shape:scene", "index": "a0", "x": 10.0, "y": 50.0,
					"rotation": 0.0, "opacity": 1.0, "isLocked": false, "props": box_props("")},
				"shape:arrow": {"id": "shape:arrow", "typeName": "shape", "type": "arrow",
					"parentId": "page:root", "index": "a2", "x": 0.0, "y": 0.0, "rotation": 0.0,
					"opacity": 1.0, "isLocked": false,
					"props": {"start": {"x": 0, "y": 0}, "end": {"x": 9, "y": 9}, "verb": "",
						"stroke": "@0", "strokeWidth": 2, "dash": "solid", "seed": 1,
						"startArrowhead": "none", "endArrowhead": "open",
						"connectionStyle": "straight"}},
				"binding:b": {"id": "binding:b", "typeName": "binding", "type": "arrow",
					"fromId": "shape:arrow", "toId": "shape:scene",
					"props": {"terminal": "end", "normalizedAnchor": {"x": 0.5, "y": 0.5},
						"isPrecise": false}}
			}},
			"assets": {}
		});
		let snapshot = import_json(&file);
		let group = find(&snapshot, |s| s.kind == Kind::Group);
		assert_eq!((group.x, group.y, group.index.as_str()), (50.0, 60.0, "a1"));
		let card = find(&snapshot, |s| matches!(&s.kind, Kind::Geo(g) if g.form == Form::Rect));
		let child = find(&snapshot, |s| matches!(&s.kind, Kind::Geo(g) if g.form == Form::Ellipse));
		assert_eq!((card.parent, child.parent), (Some(group.id), Some(group.id)));
		assert!(card.index < child.index, "the card sits behind the former children");
		assert_eq!((card.x, card.y), (0.0, 0.0));
		let Kind::Geo(g) = &card.kind else {
			unreachable!()
		};
		assert_eq!((g.w, g.h), (300.0, 200.0));
		assert_eq!(g.label.text, "Checkout");
		assert_eq!(g.label.style.valign, VAlign::Top);
		assert_eq!(g.stroke.color, Color::Swatch(Swatch::EMERALD), "#10b981 is slot 5");
		assert_eq!(g.fill, Some(Color::Swatch(Swatch::PAPER)));

		let Kind::Arrow(a) = &find(&snapshot, |s| matches!(s.kind, Kind::Arrow(_))).kind else {
			unreachable!()
		};
		assert_eq!(a.end.bind.map(|b| b.target), Some(card.id), "bindings to a tile bind its card");

		// The Rust engine's scene shape (theme colors by kind).
		let native = json!({"version": 1, "bindings": [], "shapes": [
			{"id": "01", "parent": "page", "index": "a1", "x": 0.0, "y": 0.0, "rotation": 0.0,
			 "opacity": 1.0, "locked": false, "type": "scene",
			 "props": {"kind": "data", "name": "Orders", "intent": "", "w": 240.0, "h": 180.0,
				"seed": 1, "subject": "", "items": [], "proposed": false}}
		]});
		let snapshot = import_json(&native);
		assert_eq!(snapshot.shapes.len(), 2);
		let card = find(&snapshot, |s| matches!(s.kind, Kind::Geo(_)));
		let Kind::Geo(g) = &card.kind else {
			unreachable!()
		};
		assert_eq!(g.stroke.color, Color::Swatch(Swatch::ORANGE), "#f59e0b is slot 2");
		assert_eq!(g.label.text, "Orders");
	}

	#[test]
	fn refuses_what_is_not_an_old_canvas() {
		let mut ids = Ids::new(1);
		assert!(matches!(import(b"nope", &mut ids), Err(StxError::Json(_))));
		assert!(matches!(import(b"[]", &mut ids), Err(StxError::Unrecognized)));
		assert!(matches!(
			import(br#"{"stencil": 1, "snapshot": {}}"#, &mut ids),
			Err(StxError::Unrecognized)
		));
		assert!(matches!(
			import(br#"{"stencil": 3, "snapshot": {}}"#, &mut ids),
			Err(StxError::Version(3))
		));
		assert!(matches!(
			import(br#"{"version": 2, "shapes": [], "bindings": []}"#, &mut ids),
			Err(StxError::Version(2))
		));
		let empty = import(br#"{"version": 1, "shapes": [], "bindings": []}"#, &mut ids).unwrap();
		assert!(empty.shapes.is_empty() && empty.format == FORMAT);
	}

	#[test]
	fn tldraw_notes_import_as_notes_grown_by_their_text() {
		let shape = |id: &str, props: Value| {
			json!({"id": id, "parent": "page", "index": "a1", "x": 0.0, "y": 0.0, "type": "note",
				"props": props})
		};
		let native = json!({"version": 1, "shapes": [
			shape("000000000000000a", json!({"color": "light-blue", "text": "hi", "growY": 40.0,
				"scale": 2.0, "align": "start", "verticalAlign": "end"})),
			shape("000000000000000b", json!({"color": "@a"})),
		]});
		let snapshot = import_json(&native);
		let notes: Vec<&Geo> = snapshot
			.shapes
			.iter()
			.filter_map(|s| match &s.kind {
				Kind::Geo(g) if g.form == Form::Note => Some(g),
				_ => None,
			})
			.collect();
		assert_eq!(notes.len(), 2, "{:?}", snapshot.shapes);
		let big = notes.iter().find(|g| g.w > 200.0).expect("the scaled note");
		let plain = notes.iter().find(|g| g.w <= 200.0).expect("the plain note");
		assert_eq!((big.w, big.h, big.grown), (400.0, 480.0, DVec2::new(0.0, 80.0)));
		assert_eq!(big.stroke.color, Color::Swatch(Swatch::SKY));
		assert_eq!((big.label.text.as_str(), big.label.style.align), ("hi", Align::Start));
		assert_eq!(big.label.style.valign, VAlign::Bottom);
		assert_eq!((plain.w, plain.h, plain.grown), (200.0, 200.0, DVec2::ZERO));
		assert_eq!(plain.stroke.color, Color::Swatch(Swatch::PINK));
	}

	#[test]
	fn values_beyond_f32_import_as_finite_and_round_trip() {
		let shape = |id: &str, kind: &str, props: Value| {
			json!({"id": id, "parent": "page", "index": "a1", "x": 0.0, "y": 0.0, "type": kind,
				"props": props})
		};
		let mut boxed = box_props("big");
		boxed["strokeWidth"] = json!(1e300);
		boxed["fontSize"] = json!(1e300);
		let native = json!({"version": 1, "shapes": [
			shape("000000000000000a", "rect", boxed),
			shape("000000000000000b", "ink", json!({"color": "@1", "size": 1e300,
				"thinning": 1e300, "smoothing": -1e300, "streamline": 1e300,
				"points": [{"x": 1e300, "y": 0.0, "force": 1e300}, {"x": 1.0, "y": 2.0}]})),
			shape("000000000000000c", "line", json!({"color": "@1", "strokeWidth": 2.0,
				"start": {"x": 0.0, "y": 0.0}, "end": {"x": 9.0, "y": 0.0}, "headSize": 1e300})),
			shape("000000000000000d", "text", json!({"text": "t", "w": 1e300, "h": 30.0,
				"fontSize": 1e300})),
		]});
		let snapshot = import_json(&native);
		assert_eq!(snapshot.shapes.len(), 4);
		let back = Snapshot::from_json(&snapshot.to_json()).expect("the import round-trips");
		assert_eq!(back.shapes, snapshot.shapes);
	}
}
