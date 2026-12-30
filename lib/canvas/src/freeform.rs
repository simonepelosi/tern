//! Apple Freeform pasteboard data as canvas shapes.
//!
//! A Freeform copy puts several parallel flavors on the pasteboard:
//! `PencilKit` ink (`com.apple.drawing`), the native object tree
//! (`CRLNativeData`, continued in numbered flavors when large, plus its
//! `TSUDescription` manifest), embedded media (`CRLAsset.<id>`) and a
//! rendered PNG/TIFF of the whole selection. [`libfreeform`] decodes each
//! tier independently; [`import`] turns what decoded into [`Shape`]s and
//! [`Asset`]s:
//!
//! - ink comes from the `PencilKit` drawing when it decodes (pressure, color
//!   and marker strokes as [`Pen::Highlighter`]), from the native tree's ink
//!   items otherwise; an erased or masked stroke keeps only its visible pieces;
//! - connectors become [`Arrow`]s: curved ones bow through the knob Freeform
//!   curves them through, orthogonal ones are elbows along the route Freeform's
//!   own router finds through it and around the shapes they join (the private
//!   `orthogonal` module ports it);
//! - shapes become [`Geo`] rectangles and ellipses when their outline is one,
//!   [`Polygon`]s (curves flattened) or open [`Line`]s otherwise, with their
//!   labels and line ends; outlines Freeform generates from parameters map by
//!   their library preset;
//! - sticky notes become [`Form::Note`]s in their color, text boxes [`Text`]
//!   (autosized when Freeform grows them with their text; empty ones are left
//!   out), images with bytes [`Image`]s cropped to their rectangular mask (its
//!   corner rounding dropped), groups and freehand drawings [`Kind::Group`]s
//!   with their children parented;
//! - colors become sRGB: Display P3 converted, device CMYK and gray by the
//!   naive formulas;
//! - when any item cannot be mapped (tables, files, media without bytes,
//!   compound or unnamed parametric outlines, shaped image masks, mirrored
//!   pictures, text or groups, unknown records) or the native tree failed or
//!   needs a newer Freeform than [`libfreeform`] is verified on, and the
//!   pasteboard carries a PNG/TIFF render, the whole import is that render as
//!   one image, so a paste never silently loses part of the selection.
//!
//! Geometry follows Freeform 5.1's `CRLCanvasInfoGeometry`: an item sits at
//! its frame's position, turned about the frame's center (clockwise on its
//! y-down canvas, as here) and mirrored about it by its flips, and a nested
//! item's geometry is local to its parent's, as a child shape's is to its
//! group. Shapes come out in page units relative to the import's own
//! top-left at `(0, 0)`; the editor offsets them to the paste point.

mod orthogonal;

use std::{collections::HashMap, f64::consts::TAU, sync::Arc};

use libfreeform::{
	FreeformBlobs, FreeformBoardItem, FreeformColor, FreeformColorComponents, FreeformCompatibility,
	FreeformConnectorEndpoint, FreeformFlavor, FreeformFrame, FreeformGeometry, FreeformInkRange,
	FreeformInkStroke, FreeformItemKind, FreeformPaint, FreeformPasteboard, FreeformPath,
	FreeformPathCommand, FreeformPathSource, FreeformPoint, FreeformText, FreeformTier,
	decode_pasteboard,
};
use stencil_color::{ColorSpace as _, DisplayP3, Rgba8, Srgb};
use stencil_image::Format;
use stencil_math::{BVec2, DVec2};

use crate::{
	editor::Import,
	model::{
		Align, Arrow, Asset, AssetId, BoldSpans, Color, Crop, Easing, Form, Geo, Head, Heads, Id,
		Ids, Image, Ink, InkPoint, Kind, Label, Line, Pen, Polygon, Pressure, Route, Shape, Stroke,
		Terminal, Text, TextStyle, VAlign, ZIndex,
	},
};

/// The pasteboard types an import reads, besides the dynamic
/// `com.apple.freeform.CRLAsset.<id>` media flavors and the numbered
/// continuations of the object tree and its metadata ([`wanted`] accepts
/// those too).
pub const FLAVORS: &[&str] = &[
	"com.apple.drawing",
	"com.apple.freeform.CRLNativeData",
	"com.apple.freeform.CRLNativeMetadata",
	"com.apple.freeform.TSUDescription",
	"public.png",
	"Apple PNG pasteboard type",
	"public.tiff",
	"NeXT TIFF v4.0 pasteboard type",
];

/// The prefix of the per-asset media flavors.
const ASSET_PREFIX: &str = "com.apple.freeform.CRLAsset.";

/// The flavors Freeform continues in `<flavor>.1`, `<flavor>.2`, … when
/// they outgrow one pasteboard item.
const CHUNKED: [&str; 2] =
	["com.apple.freeform.CRLNativeData", "com.apple.freeform.CRLNativeMetadata"];

/// Whether a paste should read the pasteboard type `uti` for [`import`].
#[must_use]
pub fn wanted(uti: &str) -> bool {
	FLAVORS.contains(&uti)
		|| after(uti, ASSET_PREFIX).is_some_and(|id| !id.is_empty())
		|| CHUNKED.iter().any(|base| {
			after(uti, base)
				.and_then(|rest| rest.strip_prefix('.'))
				.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
		})
}

/// The rest of `uti` after `prefix`, matched in any ASCII case.
fn after<'a>(uti: &'a str, prefix: &str) -> Option<&'a str> {
	let (head, rest) = uti.split_at_checked(prefix.len())?;
	head.eq_ignore_ascii_case(prefix).then_some(rest)
}

/// Whether pasteboard type `uti` is one only Freeform writes (its ink,
/// object graph or media), not one of the renders every app's image copy
/// carries: a pasteboard with such a type is a Freeform copy.
#[must_use]
pub fn native(uti: &str) -> bool {
	wanted(uti)
		&& !matches!(
			uti,
			"public.png"
				| "Apple PNG pasteboard type"
				| "public.tiff"
				| "NeXT TIFF v4.0 pasteboard type"
		)
}

/// Decodes pasteboard `flavors` (exact type, bytes) and maps them to shapes
/// minted from `ids`, the top-level ones' page bounds starting at `(0, 0)`;
/// `None` when nothing usable decoded.
pub fn import(flavors: Vec<(String, Vec<u8>)>, ids: &mut Ids) -> Option<Import> {
	let flavors = flavors
		.into_iter()
		.map(|(uti, bytes)| FreeformFlavor { uti, bytes })
		.collect();
	let pasteboard = decode_pasteboard(FreeformBlobs { change_count: None, flavors });
	from_pasteboard(&pasteboard, ids)
}

/// [`import`] for an already decoded pasteboard.
pub fn from_pasteboard(pasteboard: &FreeformPasteboard, ids: &mut Ids) -> Option<Import> {
	let _span = tracing::debug_span!("freeform_import").entered();
	let mut cx = Cx { pasteboard, ids, assets: Vec::new(), unsupported: false };
	let mut nodes = cx.nodes();
	let native_failed = matches!(pasteboard.native, FreeformTier::Failed(_))
		|| matches!(
			&pasteboard.native,
			FreeformTier::Decoded(native)
				if matches!(native.compatibility, FreeformCompatibility::Unsupported { .. })
		);
	if nodes.is_empty() || cx.unsupported || native_failed {
		let mapped = std::mem::take(&mut cx.assets);
		if let Some(render) = cx.render() {
			tracing::debug!(
				mapped = nodes.len(),
				unsupported = cx.unsupported,
				native_failed,
				"freeform paste falls back to its render"
			);
			nodes = vec![render];
		} else {
			cx.assets = mapped;
		}
	}
	if nodes.is_empty() {
		return None;
	}
	let (lo, _) = union(&nodes)?;
	let mut shapes = Vec::new();
	for node in &mut nodes {
		node.shape.x -= lo.x;
		node.shape.y -= lo.y;
	}
	flatten(nodes, None, &mut shapes);
	crate::model::sanitize::shapes(&mut shapes);
	Some(Import { shapes, assets: cx.assets })
}

/// A mapped shape in its parent's space (the Freeform canvas for top-level
/// shapes until [`from_pasteboard`] rebases them) with its bounds there.
struct Node {
	shape:    Shape,
	children: Vec<Self>,
	lo:       DVec2,
	hi:       DVec2,
}

impl Node {
	/// A leaf at `place`, bounded by `local` points.
	fn leaf(id: Id, place: Place, kind: Kind, local: &[DVec2]) -> Self {
		let (lo, hi) =
			bounds(local.iter().map(|&p| place.apply(p))).unwrap_or((place.origin, place.origin));
		let mut shape = Shape::new(id, ZIndex::first(), kind);
		shape.x = place.origin.x;
		shape.y = place.origin.y;
		shape.rotation = place.rotation;
		Self { shape, children: Vec::new(), lo, hi }
	}
}

/// Where a local box sits in its parent's space: its turned top-left corner
/// and its rotation, radians clockwise (Freeform archives counterclockwise
/// degrees; [`FreeformFrame::rotation`] is already their negation, the angle
/// `-[CRLCanvasInfoGeometry transformBasedOnPoint:centeredAtPoint:withFlips:]`
/// turns by on Freeform's y-down canvas).
#[derive(Clone, Copy)]
struct Place {
	origin:   DVec2,
	rotation: f64,
}

impl Place {
	/// Unturned at `origin`.
	const fn at(origin: DVec2) -> Self {
		Self { origin, rotation: 0.0 }
	}

	/// Where `frame` sits; `None` unless it is finite.
	///
	/// Freeform turns a frame about its center; shapes turn about their
	/// local origin, so the origin is the turned top-left corner.
	fn of(frame: FreeformFrame) -> Option<Self> {
		let FreeformFrame { x, y, w, h, rotation } = frame;
		if ![x, y, w, h, rotation].iter().all(|v| v.is_finite()) {
			return None;
		}
		let half = DVec2::new(w, h) / 2.0;
		let origin = DVec2::new(x, y) + half + DVec2::from_angle(rotation).rotate(-half);
		Some(Self { origin, rotation })
	}

	/// Local point `p` in the parent's space.
	fn apply(self, p: DVec2) -> DVec2 {
		self.origin + DVec2::from_angle(self.rotation).rotate(p)
	}

	/// Parent point `p` in the local space.
	fn unapply(self, p: DVec2) -> DVec2 {
		DVec2::from_angle(-self.rotation).rotate(p - self.origin)
	}
}

/// The flips an item's geometry archives.
fn flips(geometry: &FreeformGeometry) -> BVec2 {
	BVec2::new(geometry.horizontal_flip == Some(true), geometry.vertical_flip == Some(true))
}

/// Local point `p` mirrored about the center of the box `size` large where
/// `flip` says.
fn flipped(p: DVec2, size: DVec2, flip: BVec2) -> DVec2 {
	DVec2::select(flip, size - p, p)
}

/// The corners of the local box `size` large.
const fn corners(size: DVec2) -> [DVec2; 4] {
	[DVec2::ZERO, size.with_y(0.0), size, size.with_x(0.0)]
}

/// The bounding box of `points`; `None` when there are none.
fn bounds(points: impl IntoIterator<Item = DVec2>) -> Option<(DVec2, DVec2)> {
	points.into_iter().fold(None, |acc, p| {
		Some(acc.map_or((p, p), |(lo, hi): (DVec2, DVec2)| (lo.min(p), hi.max(p))))
	})
}

/// The bounds of `nodes` in their parent's space.
fn union(nodes: &[Node]) -> Option<(DVec2, DVec2)> {
	bounds(nodes.iter().flat_map(|node| [node.lo, node.hi]))
}

/// Appends `nodes` (siblings, back to front) and their descendants with
/// fresh paint-order keys.
fn flatten(nodes: Vec<Node>, parent: Option<Id>, out: &mut Vec<Shape>) {
	let keys = ZIndex::n_between(None, None, nodes.len());
	for (mut node, index) in nodes.into_iter().zip(keys) {
		node.shape.parent = parent;
		node.shape.index = index;
		let id = node.shape.id;
		out.push(node.shape);
		flatten(node.children, Some(id), out);
	}
}

/// `items` by UUID.
fn by_uuid(items: &[FreeformBoardItem]) -> HashMap<&str, &FreeformBoardItem> {
	items
		.iter()
		.map(|item| (item.uuid.as_str(), item))
		.collect()
}

/// The bounds of `item` in its parent's space, as a shape a connector
/// attaches to; `None` without a finite frame.
fn target(item: &FreeformBoardItem) -> Option<orthogonal::Target> {
	let frame = item.geometry.frame?;
	let place = Place::of(frame)?;
	let (lo, hi) = bounds(corners(DVec2::new(frame.w, frame.h)).map(|p| place.apply(p)))?;
	Some(orthogonal::Target { lo, hi, turned: frame.rotation != 0.0 })
}

/// Whether `item` is native ink or holds some.
fn holds_ink(item: &FreeformBoardItem) -> bool {
	matches!(item.kind, FreeformItemKind::Ink { .. }) || item.children.iter().any(holds_ink)
}

/// Import state: the decoded pasteboard, the id source, the assets so far
/// and whether anything had to be left out.
struct Cx<'a> {
	pasteboard:  &'a FreeformPasteboard,
	ids:         &'a mut Ids,
	assets:      Vec<Asset>,
	unsupported: bool,
}

impl Cx<'_> {
	/// Every decoded tier as top-level nodes in paint order.
	fn nodes(&mut self) -> Vec<Node> {
		let pasteboard = self.pasteboard;
		let strokes = match &pasteboard.drawing {
			FreeformTier::Decoded(drawing) => drawing.strokes.as_slice(),
			FreeformTier::Absent | FreeformTier::Failed(_) => &[],
		};
		let mut drawing: Vec<Node> = strokes
			.iter()
			.flat_map(|stroke| self.ink(stroke, |p| p))
			.collect();
		let native_ink = drawing.is_empty();
		let FreeformTier::Decoded(native) = &pasteboard.native else {
			return drawing;
		};
		let mut nodes = Vec::new();
		let siblings = by_uuid(&native.items);
		for item in &native.items {
			if !native_ink && holds_ink(item) {
				// The drawing is the canonical ink; it takes the place of the
				// first native ink in paint order.
				nodes.append(&mut drawing);
			}
			self.item(item, &siblings, native_ink, &mut nodes);
		}
		drawing.append(&mut nodes);
		drawing
	}

	/// Appends the nodes one native board item maps to, in its parent's
	/// space, among `siblings` by UUID; its ink only when `native_ink` (no
	/// `PencilKit` drawing).
	fn item(
		&mut self,
		item: &FreeformBoardItem,
		siblings: &HashMap<&str, &FreeformBoardItem>,
		native_ink: bool,
		out: &mut Vec<Node>,
	) {
		let frame = item.geometry.frame;
		let Some(place) = frame.map_or(Some(Place::at(DVec2::ZERO)), Place::of) else {
			self.unsupported = true;
			return;
		};
		let opacity = item.style.opacity.map_or(1.0, |o| o.clamp(0.0, 1.0) as f32);
		let flip = flips(&item.geometry);
		let start = out.len();
		match &item.kind {
			// A mirrored group mirrors its children, which shapes cannot.
			FreeformItemKind::Group { .. } if flip.any() => self.unsupported = true,
			FreeformItemKind::Group { child_ids, .. } => {
				let members = by_uuid(&item.children);
				let mut children = Vec::new();
				for child in child_ids.iter().filter_map(|id| members.get(id.as_str())) {
					self.item(child, &members, native_ink, &mut children);
				}
				out.extend(self.group(place, children));
			},
			FreeformItemKind::Ink { strokes } => {
				if native_ink {
					let size = frame.map_or(DVec2::ZERO, |f| DVec2::new(f.w, f.h));
					for stroke in strokes {
						let nodes = self.ink(stroke, |p| place.apply(flipped(p, size, flip)));
						out.extend(nodes);
					}
				}
			},
			// An empty text box shows nothing.
			FreeformItemKind::TextBox { text }
				if text.as_ref().is_none_or(|t| t.plain.trim().is_empty()) => {},
			// Nested items outside groups (a table's anchored shapes) have no
			// place to go.
			kind => match frame
				.filter(|_| item.children.is_empty())
				.and_then(|frame| self.native(item, siblings, kind, frame, place))
			{
				Some(node) => out.push(node),
				None => self.unsupported = true,
			},
		}
		for node in &mut out[start..] {
			node.shape.opacity *= opacity;
		}
	}

	/// A group at `place` around `children` (in its local space), its
	/// origin moved to their top-left.
	fn group(&mut self, place: Place, mut children: Vec<Node>) -> Option<Node> {
		let (lo, hi) = union(&children)?;
		for child in &mut children {
			child.shape.x -= lo.x;
			child.shape.y -= lo.y;
		}
		let at = Place { origin: place.apply(lo), rotation: place.rotation };
		let mut group = Node::leaf(self.ids.mint(), at, Kind::Group, &corners(hi - lo));
		group.children = children;
		Some(group)
	}

	/// The visible pieces of one pressure stroke, each its own shape with its
	/// points rebased to their minimum corner. `to_parent` takes a point the
	/// stroke's transform placed into the parent's space.
	///
	/// An erased stroke shows the parts of its path its visible ranges name;
	/// a masked one, the parts inside its mask.
	fn ink(&mut self, stroke: &FreeformInkStroke, to_parent: impl Fn(DVec2) -> DVec2) -> Vec<Node> {
		let local: Vec<(DVec2, f32)> = stroke
			.points
			.iter()
			.filter(|p| p.x.is_finite() && p.y.is_finite())
			.map(|p| (DVec2::new(p.x, p.y), p.force.unwrap_or(0.5).clamp(0.0, 1.0) as f32))
			.collect();
		let pieces = match (&stroke.visible_ranges, &stroke.mask) {
			(Some(ranges), _) => ranges.iter().map(|range| cut(&local, range)).collect(),
			(None, Some(mask)) => clip(&local, mask),
			(None, None) => vec![local],
		};
		let t = stroke.transform;
		pieces
			.into_iter()
			.filter_map(|piece| {
				let points: Vec<(DVec2, f32)> = piece
					.into_iter()
					.map(|(p, pressure)| {
						let at = DVec2::new(t.a * p.x + t.c * p.y + t.tx, t.b * p.x + t.d * p.y + t.ty);
						(to_parent(at), pressure)
					})
					.collect();
				self.ink_piece(stroke, &points)
			})
			.collect()
	}

	/// One piece of `stroke` through `points` in the parent's space.
	fn ink_piece(&mut self, stroke: &FreeformInkStroke, points: &[(DVec2, f32)]) -> Option<Node> {
		if !points.iter().all(|(p, _)| p.is_finite()) {
			return None;
		}
		let (lo, hi) = bounds(points.iter().map(|&(p, _)| p))?;
		let points: Arc<[InkPoint]> = points
			.iter()
			.map(|&(p, pressure)| {
				let local = p - lo;
				InkPoint { x: local.x as f32, y: local.y as f32, pressure }
			})
			.collect();
		let widths: Vec<f64> = stroke
			.points
			.iter()
			.map(|p| p.width.unwrap_or(8.0))
			.collect();
		let size = (widths.iter().sum::<f64>() / widths.len().max(1) as f64).clamp(1.0, 64.0);
		let marker = stroke.ink_type.to_ascii_lowercase().contains("marker");
		let ink = Ink {
			pen: if marker { Pen::Highlighter } else { Pen::Ink },
			color: stroke
				.color
				.as_ref()
				.map_or(Color::Rgba(Rgba8([0, 0, 0, 255])), rgba),
			size: size as f32,
			points,
			pressure: Pressure::Real,
			thinning: if marker { 0.0 } else { 0.62 },
			smoothing: if marker { 0.5 } else { 0.62 },
			streamline: if marker { 0.38 } else { 0.28 },
			easing: if marker { Easing::Sine } else { Easing::Pen },
			nib: None,
			closed: false,
			fill: None,
			fill_style: Default::default(),
		};
		Some(Node::leaf(self.ids.mint(), Place::at(lo), Kind::Ink(ink), &[DVec2::ZERO, hi - lo]))
	}

	/// A non-ink, non-group item with a frame at `place` among `siblings`;
	/// `None` when it has no faithful mapping.
	fn native(
		&mut self,
		item: &FreeformBoardItem,
		siblings: &HashMap<&str, &FreeformBoardItem>,
		kind: &FreeformItemKind,
		frame: FreeformFrame,
		place: Place,
	) -> Option<Node> {
		let size = DVec2::new(frame.w, frame.h);
		let corners = corners(size);
		let flip = flips(&item.geometry);
		// Only outlines and connectors can be mirrored here.
		if flip.any()
			&& !matches!(kind, FreeformItemKind::Shape { .. } | FreeformItemKind::Connector { .. })
		{
			return None;
		}
		let fill = paint(item.style.fill.as_ref());
		let stroke = item.style.stroke.as_ref();
		let stroke_color = stroke.and_then(|s| paint(Some(&s.paint)));
		let stroke_width = stroke.map_or_default(|s| s.width.max(0.0)) as f32;
		let class = item.class_name.as_deref().unwrap_or_default();
		let line_color = stroke_color
			.or(fill)
			.unwrap_or(Color::Rgba(Rgba8([0, 0, 0, 255])));
		let line_stroke =
			Stroke { color: line_color, width: stroke_width.max(2.0), ..Stroke::default() };
		let id = self.ids.mint();
		let leaf = |kind: Kind, local: &[DVec2]| Node::leaf(id, place, kind, local);
		Some(match kind {
			FreeformItemKind::Connector { tail, head, routing, path } => {
				let path = path.as_ref()?;
				let points: Vec<DVec2> = path_points(path)
					.into_iter()
					.map(|p| flipped(p, size, flip))
					.collect();
				let [start, middle @ .., end] = points.as_slice() else {
					return None;
				};
				let (start, end, route, bend, waypoints) = if let (Some("orthogonal"), &[knob]) =
					(routing.as_deref(), middle)
				{
					let end_at = |point: DVec2, end: &FreeformConnectorEndpoint| orthogonal::End {
						point:  place.apply(point),
						magnet: orthogonal::Magnet::named(end.magnet.as_deref()),
						target: end
							.item_id
							.as_deref()
							.and_then(|id| siblings.get(id))
							.and_then(|item| target(item)),
					};
					let (tail, head) = (end_at(*start, tail), end_at(*end, head));
					if let Some([first, corners @ .., last]) =
						orthogonal::route(&tail, place.apply(knob), &head).as_deref()
					{
						let local = |p: DVec2| place.unapply(p);
						let waypoints = corners.iter().map(|&p| local(p)).collect();
						(local(*first), local(*last), Route::Elbow, None, waypoints)
					} else {
						// Freeform's search found no route: an elbow through the
						// knob.
						(*start, *end, Route::Elbow, Some(knob), Vec::new())
					}
				} else {
					let (route, bend, waypoints) = route(routing.as_deref(), path, *start, middle, *end);
					(*start, *end, route, bend, waypoints)
				};
				let arrow = Arrow {
					start: Terminal { point: start, bind: None },
					end: Terminal { point: end, bind: None },
					route,
					bend,
					waypoints,
					stroke: line_stroke,
					heads: Heads {
						start: head_of(tail.line_end.as_deref()),
						end:   head_of(head.line_end.as_deref()),
						size:  None,
					},
					label: String::new(),
					label_at: 0.5,
				};
				let mut extent = vec![start, end];
				extent.extend(&arrow.waypoints);
				extent.extend(bend);
				leaf(Kind::Arrow(arrow), &extent)
			},
			FreeformItemKind::StickyNote { text } => {
				// A note's color is its paper.
				let paper = fill.unwrap_or(Color::Rgba(Rgba8([255, 229, 138, 255])));
				let geo = Geo {
					form:       Form::Note,
					w:          size.x,
					h:          size.y,
					stroke:     Stroke { color: paper, ..Stroke::default() },
					fill:       None,
					label:      label(text.as_ref()),
					fill_style: Default::default(),
					grown:      DVec2::ZERO,
				};
				leaf(Kind::Geo(geo), &corners)
			},
			FreeformItemKind::TextBox { text } => {
				// Freeform keeps no width for a box that grows with its text.
				let autosize = item.geometry.width_valid == Some(false) || frame.w <= 0.0;
				let text = Text {
					text: text.as_ref().map_or_default(|t| t.plain.clone()),
					w: size.x,
					h: size.y,
					style: text_style(text.as_ref(), Align::Start, VAlign::Top),
					autosize,
					bold: BoldSpans::NONE,
				};
				leaf(Kind::Text(text), &corners)
			},
			FreeformItemKind::Url { url, title } => {
				let label = title
					.as_ref()
					.or(url.as_ref())
					.filter(|l| !l.trim().is_empty())?;
				let text = Text {
					text:     label.clone(),
					w:        size.x,
					h:        size.y,
					style:    TextStyle {
						align: Align::Start,
						valign: VAlign::Top,
						..TextStyle::default()
					},
					autosize: false,
					bold:     BoldSpans::NONE,
				};
				leaf(Kind::Text(text), &corners)
			},
			FreeformItemKind::Shape { preset, path, text } => {
				let stroke = Stroke {
					color: stroke_color.unwrap_or(Color::Rgba(Rgba8([0, 0, 0, 255]))),
					width: stroke_width,
					..Stroke::default()
				};
				let label = label(text.as_ref());
				match outline(path.as_ref(), preset.as_deref(), size, flip)? {
					Outline::Form { form, at, size } => {
						let geo = Geo {
							form,
							w: size.x,
							h: size.y,
							stroke,
							fill,
							label,
							fill_style: Default::default(),
							grown: DVec2::ZERO,
						};
						let at = Place { origin: place.apply(at), rotation: place.rotation };
						Node::leaf(id, at, Kind::Geo(geo), &self::corners(size))
					},
					Outline::Polygon(points) => {
						let polygon = Polygon {
							points: points.clone(),
							stroke,
							fill,
							label,
							fill_style: Default::default(),
							grown: DVec2::ZERO,
						};
						leaf(Kind::Polygon(polygon), &points)
					},
					// A line has no inside to hold a label.
					Outline::Line(points) if label.text.is_empty() => {
						let [start, waypoints @ .., end] = points.as_slice() else {
							return None;
						};
						let line = Line {
							start:     *start,
							end:       *end,
							waypoints: waypoints.to_vec(),
							spline:    false,
							stroke:    line_stroke,
							heads:     stroke_heads(item),
						};
						leaf(Kind::Line(line), &points)
					},
					Outline::Line(_) => return None,
				}
			},
			FreeformItemKind::Image { asset_id, crop, mask } => {
				// Freeform clips the picture to its mask's outline; only a
				// rectangle (the default mask, with rounded corners) is a crop.
				if mask.as_ref().is_some_and(|mask| !rectangular(mask)) {
					return None;
				}
				let asset = self.asset(asset_id.as_deref()?)?;
				let (asset, pixels) =
					(asset.id, DVec2::new(f64::from(asset.width), f64::from(asset.height)));
				// The mask's frame is the part of the picture that shows, in
				// the item's local points.
				let whole = FreeformFrame {
					x:        0.0,
					y:        0.0,
					w:        frame.w,
					h:        frame.h,
					rotation: 0.0,
				};
				let window = crop.unwrap_or(whole);
				let shown = DVec2::new(window.w, window.h);
				if window.rotation != 0.0
					|| !shown.is_finite()
					|| shown.min_element() <= 0.0
					|| size.min_element() <= 0.0
				{
					return None;
				}
				let per_point = pixels / size;
				let crop = (window != whole).then_some(Crop {
					x: window.x * per_point.x,
					y: window.y * per_point.y,
					w: window.w * per_point.x,
					h: window.h * per_point.y,
				});
				let at = Place {
					origin:   place.apply(DVec2::new(window.x, window.y)),
					rotation: place.rotation,
				};
				let image = Image { asset, w: shown.x, h: shown.y, crop };
				Node::leaf(id, at, Kind::Image(image), &self::corners(shown))
			},
			FreeformItemKind::Media { asset_id, .. } => {
				let asset = self.asset(asset_id.as_deref()?)?.id;
				leaf(Kind::Image(Image { asset, w: size.x, h: size.y, crop: None }), &corners)
			},
			FreeformItemKind::Table { .. }
			| FreeformItemKind::File { .. }
			| FreeformItemKind::Usdz { .. }
			| FreeformItemKind::Unknown
			| FreeformItemKind::Group { .. }
			| FreeformItemKind::Ink { .. } => {
				tracing::debug!(class, "freeform item has no canvas mapping");
				return None;
			},
		})
	}

	/// The picture in asset `id`'s captured bytes, added to the import's
	/// assets once; `None` without bytes or for non-images.
	fn asset(&mut self, id: &str) -> Option<&Asset> {
		let bytes = self.pasteboard.assets.get(id)?.bytes.as_deref()?;
		self.add_asset(bytes)
	}

	/// Adds an encoded image to the import's assets (deduplicated by id).
	fn add_asset(&mut self, bytes: &[u8]) -> Option<&Asset> {
		let info = stencil_image::info(bytes).ok()?;
		let id = AssetId::of(bytes);
		let at = self
			.assets
			.iter()
			.position(|a| a.id == id)
			.unwrap_or_else(|| {
				self.assets.push(Asset {
					id,
					mime: info.format.file_type().mime().into(),
					width: info.width,
					height: info.height,
					bytes: Arc::from(bytes),
				});
				self.assets.len() - 1
			});
		self.assets.get(at)
	}

	/// The first decodable PNG/TIFF render as one image, sized in points by
	/// its stated density.
	fn render(&mut self) -> Option<Node> {
		let pasteboard = self.pasteboard;
		pasteboard.renders.iter().find_map(|render| {
			let info = stencil_image::info(&render.bytes).ok()?;
			if !matches!(info.format, Format::Png | Format::Tiff)
				|| info.width == 0
				|| info.height == 0
			{
				return None;
			}
			let scale = info
				.density
				.filter(|d| *d > 0.0)
				.map_or(1.0, |dpi| 72.0 / f64::from(dpi));
			let asset = self.add_asset(&render.bytes)?.id;
			let size = DVec2::new(f64::from(info.width), f64::from(info.height)) * scale;
			let image = Image { asset, w: size.x, h: size.y, crop: None };
			let at = Place::at(DVec2::ZERO);
			Some(Node::leaf(self.ids.mint(), at, Kind::Image(image), &corners(size)))
		})
	}
}

/// A shape's outline in its local box.
enum Outline {
	/// A box form filling the box `size` large (negative to mirror it) from
	/// local point `at`.
	Form { form: Form, at: DVec2, size: DVec2 },
	/// A closed polygon through local points.
	Polygon(Vec<DVec2>),
	/// An open run of straight segments through local points.
	Line(Vec<DVec2>),
}

/// The outline of a shape whose frame is `size` large and mirrored by
/// `flip`: its path's when the path has commands, else [`parametric`].
/// `None` for a path of several pieces.
///
/// As `-[CRLBezierPathSource bezierPathWithoutFlips]` and
/// `-[CRLPathSource pathFlipTransform]` draw it, the stored path is scaled
/// from its bounds to its natural size and mirrored about that box's center
/// by the path's own flips; the item's flips then mirror it about the
/// frame's.
fn outline(
	path: Option<&FreeformPath>,
	preset: Option<&str>,
	size: DVec2,
	flip: BVec2,
) -> Option<Outline> {
	let natural = path
		.and_then(|path| path.natural_size)
		.map_or(size, |n| DVec2::new(n.width, n.height));
	let path_flip = path.map_or(BVec2::FALSE, |path| {
		BVec2::new(path.horizontal_flip == Some(true), path.vertical_flip == Some(true))
	});
	let Some(path) = path.filter(|path| !path.commands.is_empty()) else {
		let source = path.and_then(|path| path.source.as_ref());
		return parametric(source, preset, natural, size, flip, path_flip);
	};
	let mut subpaths = subpaths(path, |p| DVec2::new(p.x, p.y));
	let [subpath] = subpaths.as_mut_slice() else {
		return None;
	};
	let (lo, hi) = bounds(subpath.points())?;
	let extent = hi - lo;
	let natural = path
		.natural_size
		.map_or(extent, |n| DVec2::new(n.width, n.height));
	let scales = extent.cmpgt(DVec2::splat(0.01)) & natural.cmpne(DVec2::ZERO);
	let scale = DVec2::select(scales, natural / extent, DVec2::ONE);
	subpath.map(|p| flipped(p * scale, natural, path_flip));
	let subpath = &*subpath;
	let tolerance = 1e-3 * natural.abs().max_element().max(1.0);
	let start = subpath.start;
	let closed = subpath.closed
		|| subpath.segments.len() > 1
			&& subpath
				.segments
				.last()
				.is_some_and(|s| s.end().distance(start) <= tolerance);
	let straight = subpath
		.segments
		.iter()
		.all(|s| matches!(s, Segment::Line(_)));
	if closed && !straight && ellipse(subpath, natural) {
		return Some(boxed(Form::Ellipse, natural, size, flip, BVec2::FALSE));
	}
	let mut points = subpath.points();
	if closed {
		// The closing point repeats the start.
		while points.len() > 1 && points.pop_if(|p| p.distance(start) <= tolerance).is_some() {}
	}
	if closed && straight && rect(&points, natural, tolerance) {
		return Some(boxed(Form::Rect, natural, size, flip, BVec2::FALSE));
	}
	for p in &mut points {
		*p = flipped(*p, size, flip);
	}
	Some(if closed && points.len() >= 3 {
		Outline::Polygon(points)
	} else {
		Outline::Line(points)
	})
}

/// The outline of a shape without path commands, generated in the box
/// `natural` large: a rounded rectangle (a pill once its corner radius
/// reaches half the shorter side) from its parametric `source`, a line along
/// a box with no height or width, the box form its library `preset` names,
/// or a rectangle when it has no outline data at all. The path's own
/// `path_flip` mirrors it in place, the item's `flip` about its frame
/// (`size` large). `None` for parametric outlines no preset names (stars,
/// arrows, callouts, polygons).
fn parametric(
	source: Option<&FreeformPathSource>,
	preset: Option<&str>,
	natural: DVec2,
	size: DVec2,
	flip: BVec2,
	path_flip: BVec2,
) -> Option<Outline> {
	let form = match source {
		Some(FreeformPathSource::Scalar { name, scalar, .. }) if name == "roundedRectangle" => {
			if *scalar * 2.0 >= natural.abs().min_element() {
				Form::Pill
			} else {
				Form::Rect
			}
		},
		_ if natural.abs().min_element() < 0.01 => {
			let ends =
				[DVec2::ZERO, natural].map(|p| flipped(flipped(p, natural, path_flip), size, flip));
			return Some(Outline::Line(ends.to_vec()));
		},
		_ => preset
			.and_then(preset_form)
			.or_else(|| source.is_none().then_some(Form::Rect))?,
	};
	Some(boxed(form, natural, size, flip, flip ^ path_flip))
}

/// `form` filling the box `natural` large at the local origin, that box
/// mirrored about the frame (`size` large) where `flip` says and the form
/// itself where `mirror` says.
fn boxed(form: Form, natural: DVec2, size: DVec2, flip: BVec2, mirror: BVec2) -> Outline {
	let at = DVec2::select(flip, size - natural, DVec2::ZERO);
	let mirror = mirror & !symmetry(form);
	Outline::Form {
		form,
		at: DVec2::select(mirror, at + natural, at),
		size: DVec2::select(mirror, -natural, natural),
	}
}

/// The axes mirroring `form` across leaves it as it is.
const fn symmetry(form: Form) -> BVec2 {
	match form {
		Form::Rect | Form::Ellipse | Form::Pill | Form::Diamond | Form::Hexagon | Form::Note => {
			BVec2::TRUE
		},
		Form::Triangle | Form::Star | Form::Cylinder => BVec2::new(true, false),
		Form::Bracket | Form::Brace => BVec2::new(false, true),
		Form::Parallelogram => BVec2::FALSE,
	}
}

/// The box form a Freeform shape-library preset names.
fn preset_form(preset: &str) -> Option<Form> {
	let preset = preset.to_ascii_lowercase();
	let has = |key: &str| preset.contains(key);
	Some(if has("oval") || has("circle") || has("ellipse") {
		Form::Ellipse
	} else if has("triangle") {
		Form::Triangle
	} else if has("diamond") {
		Form::Diamond
	} else if has("hexagon") {
		Form::Hexagon
	} else if has("parallelogram") {
		Form::Parallelogram
	} else if has("star") {
		Form::Star
	} else if has("cylinder") || has("database") {
		Form::Cylinder
	} else if has("rect") || has("square") {
		Form::Rect
	} else {
		return None;
	})
}

/// One piece of a path: where it starts, its segments and whether it closes.
struct Subpath {
	start:    DVec2,
	segments: Vec<Segment>,
	closed:   bool,
}

impl Subpath {
	/// Moves every point and control through `f`, an affine map.
	fn map(&mut self, f: impl Fn(DVec2) -> DVec2) {
		self.start = f(self.start);
		for segment in &mut self.segments {
			*segment = match *segment {
				Segment::Line(end) => Segment::Line(f(end)),
				Segment::Cubic(c1, c2, end) => Segment::Cubic(f(c1), f(c2), f(end)),
			};
		}
	}

	/// The points along the subpath: its vertices, cubics sampled finely
	/// enough to look smooth.
	fn points(&self) -> Vec<DVec2> {
		let mut points = vec![self.start];
		let mut at = self.start;
		for segment in &self.segments {
			match *segment {
				Segment::Line(end) => points.push(end),
				Segment::Cubic(c1, c2, end) => {
					let length = at.distance(c1) + c1.distance(c2) + c2.distance(end);
					let n = (length / 4.0).ceil().clamp(2.0, 64.0) as u32;
					points.extend((1..=n).map(|i| cubic(at, c1, c2, end, f64::from(i) / f64::from(n))));
				},
			}
			at = segment.end();
		}
		points
	}
}

/// A path segment from the end of the one before.
#[derive(Clone, Copy)]
enum Segment {
	/// A straight segment to its end.
	Line(DVec2),
	/// A cubic Bézier through two controls to its end.
	Cubic(DVec2, DVec2, DVec2),
}

impl Segment {
	/// Where the segment ends.
	const fn end(self) -> DVec2 {
		match self {
			Self::Line(end) | Self::Cubic(_, _, end) => end,
		}
	}
}

/// The pieces of `path` that draw something, its points through `map`;
/// quadratics raised to cubics.
fn subpaths(path: &FreeformPath, map: impl Fn(FreeformPoint) -> DVec2) -> Vec<Subpath> {
	let mut out: Vec<Subpath> = Vec::new();
	let mut pen = DVec2::ZERO;
	for command in &path.commands {
		let segment = match *command {
			FreeformPathCommand::Move { point } => {
				pen = map(point);
				out.push(Subpath { start: pen, segments: Vec::new(), closed: false });
				continue;
			},
			FreeformPathCommand::Close => {
				if let Some(subpath) = out.last_mut() {
					subpath.closed = true;
					pen = subpath.start;
				}
				continue;
			},
			FreeformPathCommand::Line { point } => Segment::Line(map(point)),
			FreeformPathCommand::Quadratic { control, point } => {
				let (control, end) = (map(control), map(point));
				let raise = |from: DVec2| from + (control - from) * (2.0 / 3.0);
				Segment::Cubic(raise(pen), raise(end), end)
			},
			FreeformPathCommand::Cubic { control_1, control_2, point } => {
				Segment::Cubic(map(control_1), map(control_2), map(point))
			},
		};
		if out.last().is_none_or(|subpath| subpath.closed) {
			// Drawing on after a close, or before any move, starts a new piece
			// at the pen.
			out.push(Subpath { start: pen, segments: Vec::new(), closed: false });
		}
		if let Some(subpath) = out.last_mut() {
			subpath.segments.push(segment);
		}
		pen = segment.end();
	}
	out.retain(|subpath| !subpath.segments.is_empty());
	out
}

/// The point at `t` along the cubic from `p0` through `c1` and `c2` to `p1`.
fn cubic(p0: DVec2, c1: DVec2, c2: DVec2, p1: DVec2, t: f64) -> DVec2 {
	let s = 1.0 - t;
	p0 * (s * s * s) + c1 * (3.0 * s * s * t) + c2 * (3.0 * s * t * t) + p1 * (t * t * t)
}

/// Whether `subpath` runs once around the ellipse inscribed in the box
/// `size` large, judged at each cubic's ends and middle.
fn ellipse(subpath: &Subpath, size: DVec2) -> bool {
	let radii = size.abs() / 2.0;
	if radii.min_element() <= 0.0 {
		return false;
	}
	let unit = |p: DVec2| (p - size / 2.0) / radii;
	let on = |p: DVec2| (p.length() - 1.0).abs() <= 0.01;
	let mut at = subpath.start;
	let mut sweep = 0.0;
	for segment in &subpath.segments {
		let Segment::Cubic(c1, c2, end) = *segment else {
			return false;
		};
		let [from, mid, to] = [at, cubic(at, c1, c2, end, 0.5), end].map(unit);
		if ![from, mid, to].into_iter().all(on) {
			return false;
		}
		sweep += from.angle_to(mid) + mid.angle_to(to);
		at = end;
	}
	(sweep.abs() - TAU).abs() <= 0.01
}

/// Whether `points` are the four corners of the box `size` large, within
/// `tolerance`.
fn rect(points: &[DVec2], size: DVec2, tolerance: f64) -> bool {
	points.len() == 4
		&& corners(size)
			.iter()
			.all(|c| points.iter().any(|p| p.distance(*c) <= tolerance))
}

/// A non-orthogonal connector's route through its path's on-curve points
/// `start`, `middle` and `end`: `(route, bend, waypoints)`.
///
/// A connector stores its ends and one knob between. A quadratic one is the
/// quadratic through the knob halfway (control `2·knob − (start + end)/2`),
/// or the straight segment when the knob is nearly on it and within its
/// span, as `-[CRLConnectionLineLayout quadraticCurve:]` draws it. Other
/// paths run through their middle points, smoothly when they curve.
fn route(
	routing: Option<&str>,
	path: &FreeformPath,
	start: DVec2,
	middle: &[DVec2],
	end: DVec2,
) -> (Route, Option<DVec2>, Vec<DVec2>) {
	match (routing, middle) {
		(Some("orthogonal"), _) => (Route::Elbow, None, middle.to_vec()),
		(Some("quadratic"), &[knob]) => {
			// TSUNearlyCollinearPoints, and CGRectContainsPoint on the ends'
			// rect (its right and bottom edges excluded).
			let (a, b) = (knob - start, end - start);
			let cross = a.perp_dot(b);
			let collinear =
				cross == 0.0 || cross * cross < a.length_squared() * 0.0001 * b.length_squared();
			let (lo, hi) = (start.min(end), start.max(end));
			if collinear && knob.cmpge(lo).all() && knob.cmplt(hi).all() {
				(Route::Straight, None, Vec::new())
			} else {
				(Route::Curve, Some(knob * 2.0 - (start + end) * 0.5), Vec::new())
			}
		},
		_ => {
			let curved = path.commands.iter().any(|c| {
				matches!(c, FreeformPathCommand::Quadratic { .. } | FreeformPathCommand::Cubic { .. })
			});
			let route = if curved {
				Route::Curve
			} else {
				Route::Straight
			};
			(route, None, middle.to_vec())
		},
	}
}

/// A path's on-curve points, as stored.
fn path_points(path: &FreeformPath) -> Vec<DVec2> {
	path
		.commands
		.iter()
		.filter_map(|command| match command {
			FreeformPathCommand::Move { point }
			| FreeformPathCommand::Line { point }
			| FreeformPathCommand::Quadratic { point, .. }
			| FreeformPathCommand::Cubic { point, .. } => Some(DVec2::new(point.x, point.y)),
			FreeformPathCommand::Close => None,
		})
		.collect()
}

/// A shape's label from `text`, centered.
fn label(text: Option<&FreeformText>) -> Label {
	Label {
		text:  text.map_or_default(|t| t.plain.clone()),
		style: text_style(text, Align::Center, VAlign::Middle),
		bold:  BoldSpans::NONE,
	}
}

/// The style of `text`'s first run over the given alignment defaults.
fn text_style(text: Option<&FreeformText>, align: Align, valign: VAlign) -> TextStyle {
	let defaults = TextStyle::default();
	let run = text.and_then(|t| t.runs.first());
	let valign = match text
		.and_then(|t| t.vertical_alignment.as_deref())
		.map(str::to_ascii_lowercase)
	{
		Some(v) if v.contains("top") => VAlign::Top,
		Some(v) if v.contains("bottom") => VAlign::Bottom,
		Some(v) if v.contains("middle") || v.contains("center") => VAlign::Middle,
		_ => valign,
	};
	let align = match run
		.and_then(|r| r.paragraph_alignment.as_deref())
		.map(str::to_ascii_lowercase)
	{
		Some(a) if a.contains("center") => Align::Center,
		Some(a) if a.contains("right") => Align::End,
		Some(a) if a.contains("left") => Align::Start,
		_ => align,
	};
	TextStyle {
		color: run
			.and_then(|r| paint(r.fill.as_ref()))
			.unwrap_or(Color::Rgba(Rgba8([15, 23, 42, 255]))),
		size: run
			.and_then(|r| r.font_size)
			.filter(|s| s.is_finite() && *s > 0.0)
			.map_or(defaults.size, |s| s as f32),
		align,
		valign,
		bold: run.and_then(|r| r.bold).unwrap_or(false),
		italic: run.and_then(|r| r.italic).unwrap_or(false),
		underline: run
			.and_then(|r| r.underline.as_deref())
			.is_some_and(|u| !u.is_empty() && !u.eq_ignore_ascii_case("none")),
	}
}

/// A Freeform color as straight 8-bit sRGB: Display P3 converted, device
/// CMYK by the naive conversion (CSS `device-cmyk()`'s fallback), gray as
/// equal channels; out-of-gamut channels clipped.
fn rgba(color: &FreeformColor) -> Color {
	let [r, g, b] = match color.components {
		FreeformColorComponents::Rgb { red, green, blue } if color.color_space == "Display P3" => {
			DisplayP3([red, green, blue]).to::<Srgb>().0
		},
		FreeformColorComponents::Rgb { red, green, blue } => [red, green, blue],
		FreeformColorComponents::Cmyk { cyan, magenta, yellow, black } => {
			[cyan, magenta, yellow].map(|c| (1.0 - c) * (1.0 - black))
		},
		FreeformColorComponents::Monochrome { white } => [white; 3],
	};
	let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
	Color::Rgba(Rgba8([byte(r), byte(g), byte(b), byte(color.alpha)]))
}

/// A solid paint's color.
fn paint(paint: Option<&FreeformPaint>) -> Option<Color> {
	match paint? {
		FreeformPaint::Solid { color } => Some(rgba(color)),
		FreeformPaint::Unknown { .. } => None,
	}
}

/// The heads a shape's stroke ends in.
fn stroke_heads(item: &FreeformBoardItem) -> Heads {
	let stroke = item.style.stroke.as_ref();
	Heads {
		start: head_of(stroke.and_then(|s| s.tail_end.as_deref())),
		end:   head_of(stroke.and_then(|s| s.head_end.as_deref())),
		size:  None,
	}
}

/// The arrowhead for a Freeform line-end `identifier`, spelled as
/// `+[CRLLineEnd lineEndWithIdentifier:]` accepts it (`filled arrow` or
/// `filledArrow`): the same head where the canvas has it, else the nearest
/// (hollow ends filled, squares as diamonds, the inverted arrow as a bar).
fn head_of(identifier: Option<&str>) -> Head {
	let Some(identifier) = identifier else {
		return Head::None;
	};
	let name: String = identifier
		.chars()
		.filter(|c| !c.is_whitespace())
		.map(|c| c.to_ascii_lowercase())
		.collect();
	match name.as_str() {
		"simplearrow" => Head::Open,
		"filledarrow" | "openarrow" => Head::Filled,
		"filledcircle" | "opencircle" => Head::Dot,
		"filleddiamond" | "filledsquare" | "opensquare" => Head::Diamond,
		"line" | "invertedarrow" => Head::Bar,
		_ => Head::None,
	}
}

/// The part of a stroke through `points` (its controls, parameter `i` at the
/// `i`th) between `range`'s parameters.
fn cut(points: &[(DVec2, f32)], range: &FreeformInkRange) -> Vec<(DVec2, f32)> {
	let Some(last) = points.len().checked_sub(1) else {
		return Vec::new();
	};
	let start = range.start.clamp(0.0, last as f64);
	let end = range.end.clamp(0.0, last as f64);
	if start > end {
		return Vec::new();
	}
	let at = |t: f64| {
		let i = (t as usize).min(last);
		let ((a, pa), (b, pb)) = (points[i], points[(i + 1).min(last)]);
		let f = t - i as f64;
		(a.lerp(b, f), pa + (pb - pa) * f as f32)
	};
	let mut piece = vec![at(start)];
	piece.extend(
		points
			.iter()
			.enumerate()
			.skip(start as usize + 1)
			.take_while(|&(i, _)| (i as f64) < end)
			.map(|(_, &point)| point),
	);
	if end > start {
		piece.push(at(end));
	}
	piece
}

/// The runs of the stroke through `points` inside `mask` (the union of its
/// closed outlines), cut where the stroke crosses the mask's edges.
fn clip(points: &[(DVec2, f32)], mask: &FreeformPath) -> Vec<Vec<(DVec2, f32)>> {
	let outlines: Vec<Vec<DVec2>> = subpaths(mask, |p| DVec2::new(p.x, p.y))
		.iter()
		.map(Subpath::points)
		.collect();
	let inside = |p: DVec2| outlines.iter().any(|outline| contains(outline, p));
	if let [(p, _)] = points {
		return if inside(*p) {
			vec![points.to_vec()]
		} else {
			Vec::new()
		};
	}
	let mut pieces = Vec::new();
	let mut piece = Vec::new();
	for &[(a, pa), (b, pb)] in points.array_windows() {
		let at = |t: f64| (a.lerp(b, t), pa + (pb - pa) * t as f32);
		let mut cuts: Vec<f64> = outlines
			.iter()
			.flat_map(|outline| edges(outline))
			.filter_map(|(c, d)| crossing(a, b, c, d))
			.chain([0.0, 1.0])
			.collect();
		cuts.sort_by(f64::total_cmp);
		for &[t0, t1] in cuts.array_windows() {
			if t1 <= t0 {
				continue;
			}
			if inside(a.lerp(b, f64::midpoint(t0, t1))) {
				if piece.is_empty() {
					piece.push(at(t0));
				}
				piece.push(at(t1));
			} else if !piece.is_empty() {
				pieces.push(std::mem::take(&mut piece));
			}
		}
	}
	if !piece.is_empty() {
		pieces.push(piece);
	}
	pieces
}

/// The edges of the closed `outline`, its last vertex back to its first.
fn edges(outline: &[DVec2]) -> impl Iterator<Item = (DVec2, DVec2)> + '_ {
	outline
		.iter()
		.copied()
		.zip(outline.iter().copied().cycle().skip(1))
}

/// Whether `p` is inside the closed `outline` (even-odd).
fn contains(outline: &[DVec2], p: DVec2) -> bool {
	edges(outline).fold(false, |inside, (a, b)| {
		let crosses =
			(a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x);
		inside != crosses
	})
}

/// Where segment `a`–`b` crosses segment `c`–`d`, as a parameter strictly
/// inside `a`–`b`.
fn crossing(a: DVec2, b: DVec2, c: DVec2, d: DVec2) -> Option<f64> {
	let (r, s) = (b - a, d - c);
	let denominator = r.perp_dot(s);
	if denominator == 0.0 {
		return None;
	}
	let t = (c - a).perp_dot(s) / denominator;
	let u = (c - a).perp_dot(r) / denominator;
	((0.0..=1.0).contains(&u) && t > 0.0 && t < 1.0).then_some(t)
}

/// Whether the mask `path` outlines a rectangle, square-cornered or rounded.
fn rectangular(path: &FreeformPath) -> bool {
	if let Some(source) = &path.source {
		return matches!(source, FreeformPathSource::Scalar { name, .. } if name == "roundedRectangle");
	}
	let subpaths = subpaths(path, |p| DVec2::new(p.x, p.y));
	let [subpath] = subpaths.as_slice() else {
		return false;
	};
	if !subpath
		.segments
		.iter()
		.all(|s| matches!(s, Segment::Line(_)))
	{
		return false;
	}
	let mut points = subpath.points();
	let Some((lo, hi)) = bounds(points.iter().copied()) else {
		return false;
	};
	let tolerance = 1e-3 * (hi - lo).max_element().max(1.0);
	if points.len() > 1 {
		// The closing point repeats the start.
		points.pop_if(|p| p.distance(subpath.start) <= tolerance);
	}
	for p in &mut points {
		*p -= lo;
	}
	rect(&points, hi - lo, tolerance)
}

#[cfg(test)]
mod tests {
	use std::{collections::BTreeMap, f64::consts::FRAC_PI_4};

	use libfreeform::{
		FreeformAsset, FreeformDrawing, FreeformGeometry, FreeformInkPoint, FreeformInkPointRole,
		FreeformNative, FreeformStyle, FreeformTransform,
	};
	use stencil_math::DSize;

	use super::*;

	const DRAWING: &[u8] = include_bytes!("../tests/fixtures/freeform/ink-pen.drawing");
	const MASKED: &[u8] = include_bytes!("../tests/fixtures/freeform/pk-masked.drawing");
	const BOARD: &[u8] = include_bytes!("../tests/fixtures/freeform/real-board.crlnative");
	const BOARD_TSU: &[u8] = include_bytes!("../tests/fixtures/freeform/real-board.tsudescription");
	const NATIVE: &str = "com.apple.freeform.CRLNativeData";
	const TSU: &str = "com.apple.freeform.TSUDescription";

	fn flavor(uti: &str, bytes: &[u8]) -> (String, Vec<u8>) {
		(uti.into(), bytes.into())
	}

	fn board() -> Vec<(String, Vec<u8>)> {
		vec![flavor(NATIVE, BOARD), flavor(TSU, BOARD_TSU)]
	}

	fn png(width: u32, height: u32) -> Vec<u8> {
		let mut out = Vec::new();
		let pixels = vec![Rgba8([10, 20, 30, 255]); (width * height) as usize];
		stencil_image::encode_png(width, height, &pixels, &mut out).unwrap();
		out
	}

	fn top_left(import: &Import) -> DVec2 {
		import
			.shapes
			.iter()
			.filter(|s| s.parent.is_none())
			.fold(DVec2::splat(f64::INFINITY), |lo, s| lo.min(DVec2::new(s.x, s.y)))
	}

	fn assert_ordered(shapes: &[&Shape]) {
		assert!(shapes.is_sorted_by(|a, b| a.index < b.index), "keys ascend back to front");
	}

	#[test]
	fn wanted_flavors() {
		assert!(wanted("com.apple.drawing"));
		assert!(wanted("public.png"));
		assert!(wanted("com.apple.freeform.CRLAsset.1234.png"));
		assert!(wanted("com.apple.freeform.crlasset.x"));
		assert!(wanted("com.apple.freeform.CRLNativeData.12"));
		assert!(native("com.apple.freeform.CRLNativeMetadata.1"));
		assert!(!wanted("com.apple.freeform.CRLAsset."));
		assert!(!wanted("com.apple.freeform.CRLNativeData."));
		assert!(!wanted("com.apple.freeform.CRLNativeData.x"));
		assert!(!wanted("public.utf8-plain-text"));
	}

	#[test]
	fn pencilkit_strokes_keep_pressure_and_color() {
		let mut ids = Ids::new(1);
		let import = import(vec![flavor("com.apple.drawing", DRAWING)], &mut ids).unwrap();
		assert_eq!(import.shapes.len(), 2);
		assert!(import.assets.is_empty());
		assert_eq!(top_left(&import), DVec2::ZERO);
		let inks: Vec<&Ink> = import
			.shapes
			.iter()
			.map(|s| match &s.kind {
				Kind::Ink(ink) => ink,
				other => panic!("expected ink, got {other:?}"),
			})
			.collect();
		assert_eq!(inks[0].points.len(), 4);
		assert_eq!(inks[1].points.len(), 2);
		assert!((inks[0].points[0].pressure - 0.2).abs() < 1e-6);
		assert!((inks[1].points[0].pressure - 0.3).abs() < 1e-6);
		for ink in &inks {
			assert_eq!(ink.color, Color::Rgba(Rgba8([0xff, 0x42, 0x45, 0xff])));
			assert_eq!(ink.pen, Pen::Ink);
			assert_eq!(ink.pressure, Pressure::Real);
			assert!((1.0..=64.0).contains(&ink.size));
			// Points are rebased per stroke: each stroke's own minimum is 0.
			let min_x = ink.points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
			let min_y = ink.points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
			assert_eq!((min_x, min_y), (0.0, 0.0));
		}
		// The second stroke starts 40pt below the first's origin.
		assert!((import.shapes[1].y - 40.0).abs() < 1e-9);
		assert_ordered(&import.shapes.iter().collect::<Vec<_>>());
	}

	#[test]
	fn erased_strokes_keep_their_visible_pieces() {
		let import = import(vec![flavor("com.apple.drawing", MASKED)], &mut Ids::new(9)).unwrap();
		let pieces: Vec<(Pen, f64, f64)> = import
			.shapes
			.iter()
			.map(|s| match &s.kind {
				Kind::Ink(ink) => {
					let right = ink.points.iter().map(|p| p.x).fold(0.0, f32::max);
					(ink.pen, s.x, s.x + f64::from(right))
				},
				other => panic!("expected ink, got {other:?}"),
			})
			.collect();
		// The pen stroke runs x 0–90 at x 100; the eraser left its
		// parameters 0–3.7 and 5.3–9, so 100–137 and 153–190 on the page.
		// The marker shows only inside its mask, x 25–55 of the stroke.
		let [first, second, marker] = pieces.as_slice() else {
			panic!("{pieces:?}")
		};
		assert_eq!(first.0, Pen::Ink);
		assert!((first.2 - first.1 - 37.0).abs() < 1e-3, "{first:?}");
		assert!((second.1 - first.1 - 53.0).abs() < 1e-3, "{second:?}");
		assert!((second.2 - second.1 - 37.0).abs() < 1e-3, "{second:?}");
		assert_eq!(marker.0, Pen::Highlighter);
		assert!((marker.2 - marker.1 - 30.0).abs() < 1e-3, "{marker:?}");
	}

	#[test]
	fn real_board_maps_native_items() {
		let import = import(board(), &mut Ids::new(2)).unwrap();
		// Ten items: two empty text boxes show nothing; a table and an image
		// without bytes have no mapping and there is no render to fall back
		// to.
		let [line, circle, triangle, slant, connector, sticky] = import.shapes.as_slice() else {
			panic!("{:#?}", import.shapes)
		};
		let Kind::Line(l) = &line.kind else {
			panic!("line: {line:?}")
		};
		assert_eq!(line.rotation, -FRAC_PI_4);
		assert!((l.end - l.start - DVec2::new(212.132, 0.0)).length() < 1e-3);
		assert_eq!((l.stroke.color, l.stroke.width), (Color::Rgba(Rgba8([0, 0, 0, 255])), 3.0));
		let Kind::Geo(c) = &circle.kind else {
			panic!("circle: {circle:?}")
		};
		assert_eq!((c.form, c.w, c.h), (Form::Ellipse, 150.0, 150.0));
		assert_eq!(c.fill, Some(Color::Rgba(Rgba8([0x5a, 0xc4, 0xf6, 255]))));
		let Kind::Polygon(t) = &triangle.kind else {
			panic!("triangle: {triangle:?}")
		};
		let apex = [DVec2::new(75.0, 0.0), DVec2::new(150.0, 150.0), DVec2::new(0.0, 150.0)];
		assert_eq!(t.points, apex);
		let Kind::Polygon(p) = &slant.kind else {
			panic!("parallelogram: {slant:?}")
		};
		assert_eq!(p.points.len(), 4);
		let Kind::Arrow(a) = &connector.kind else {
			panic!("connector: {connector:?}")
		};
		// Freeform's curve passes its stored knob (30, 30) halfway.
		assert_eq!(a.route, Route::Curve);
		assert_eq!(a.bend, Some(DVec2::new(-15.0, -15.0)));
		assert_eq!((a.start.point, a.end.point), (DVec2::new(0.0, 150.0), DVec2::new(150.0, 0.0)));
		let Kind::Geo(note) = &sticky.kind else {
			panic!("sticky: {sticky:?}")
		};
		assert_eq!((note.form, note.w, note.h), (Form::Note, 200.0, 200.0));
		assert_eq!(note.label.text, "hi");
		assert!(note.label.style.bold && note.label.style.align == Align::Center);
		// The bounds start at the origin: the line's start is the leftmost
		// point, the note's top the topmost.
		assert!(line.x.abs() < 1e-9 && l.start == DVec2::ZERO, "line at {}", line.x);
		assert_eq!(sticky.y, 0.0);
	}

	#[test]
	fn split_native_data_imports_whole() {
		let whole = import(board(), &mut Ids::new(3));
		assert!(whole.is_some());
		let mut flavors: Vec<(String, Vec<u8>)> = BOARD
			.chunks(BOARD.len().div_ceil(3))
			.enumerate()
			.map(|(i, bytes)| {
				let uti = if i == 0 {
					NATIVE.into()
				} else {
					format!("{NATIVE}.{i}")
				};
				(uti, bytes.to_vec())
			})
			.chain([flavor(TSU, BOARD_TSU), flavor("public.utf8-plain-text", b"x")])
			.collect();
		flavors.reverse();
		flavors.retain(|(uti, _)| wanted(uti));
		assert_eq!(flavors.len(), 4);
		assert_eq!(import(flavors, &mut Ids::new(3)), whole);
	}

	#[test]
	fn unsupported_items_fall_back_to_the_render() {
		let render = png(8, 6);
		let mut flavors = board();
		flavors.push(flavor("public.png", &render));
		let import = import(flavors, &mut Ids::new(4)).unwrap();
		assert_eq!(import.shapes.len(), 1);
		let Kind::Image(image) = &import.shapes[0].kind else {
			panic!("expected an image")
		};
		assert_eq!((image.w, image.h), (8.0, 6.0));
		assert_eq!(import.assets.len(), 1);
		assert_eq!(import.assets[0].id, image.asset);
		assert_eq!(import.assets[0].mime, "image/png");
		assert_eq!((import.assets[0].width, import.assets[0].height), (8, 6));
	}

	#[test]
	fn garbage_and_empty_input_import_nothing() {
		let mut ids = Ids::new(5);
		assert!(import(Vec::new(), &mut ids).is_none());
		assert!(import(vec![flavor("com.apple.drawing", b"garbage")], &mut ids).is_none());
		assert!(import(vec![flavor(NATIVE, b"\0\0\0")], &mut ids).is_none());
		assert!(import(vec![flavor("public.png", b"not a png")], &mut ids).is_none());
	}

	fn item(uuid: &str, frame: Option<FreeformFrame>, kind: FreeformItemKind) -> FreeformBoardItem {
		FreeformBoardItem {
			index: 0,
			uuid: uuid.into(),
			parent_id: None,
			table_anchor: None,
			persistence_type: 0,
			persistence_subtype: None,
			class_name: None,
			hints: BTreeMap::new(),
			geometry: FreeformGeometry { frame, ..FreeformGeometry::default() },
			style: FreeformStyle::default(),
			kind,
			children: Vec::new(),
			record_ranges: Vec::new(),
		}
	}

	#[expect(clippy::unnecessary_wraps, reason = "items take an optional frame")]
	fn frame(x: f64, y: f64, w: f64, h: f64) -> Option<FreeformFrame> {
		Some(FreeformFrame { x, y, w, h, rotation: 0.0 })
	}

	fn text(uuid: &str, frame: Option<FreeformFrame>) -> FreeformBoardItem {
		item(uuid, frame, FreeformItemKind::TextBox {
			text: Some(FreeformText { plain: uuid.into(), ..FreeformText::default() }),
		})
	}

	fn asset(id: &str, bytes: &[u8]) -> (String, FreeformAsset) {
		let asset = FreeformAsset {
			id:             id.into(),
			filename:       None,
			uti:            None,
			bytes:          Some(bytes.into()),
			premium:        None,
			intrinsic_size: None,
			raw_descriptor: Vec::new(),
		};
		(id.into(), asset)
	}

	fn pasteboard(items: Vec<FreeformBoardItem>) -> FreeformPasteboard {
		FreeformPasteboard {
			native: FreeformTier::Decoded(FreeformNative { items, ..FreeformNative::default() }),
			..FreeformPasteboard::default()
		}
	}

	fn marker() -> FreeformInkStroke {
		let point = |x, y, force| FreeformInkPoint {
			x,
			y,
			width: Some(20.0),
			force,
			..FreeformInkPoint::default()
		};
		FreeformInkStroke {
			ink_type:       "marker".into(),
			ink_identifier: "com.apple.ink.marker".into(),
			color:          Some(FreeformColor {
				color_space: "sRGB".into(),
				components:  FreeformColorComponents::Rgb { red: 1.0, green: 1.0, blue: 0.0 },
				alpha:       0.5,
				hex:         Some("#ffff00".into()),
			}),
			transform:      FreeformTransform { tx: 5.0, ..FreeformTransform::default() },
			point_role:     FreeformInkPointRole::SplineControl,
			points:         vec![point(0.0, 0.0, None), point(30.0, 10.0, Some(0.9))],
			visible_ranges: None,
			mask:           None,
			random_seed:    None,
			raw_data:       Vec::new(),
		}
	}

	#[test]
	fn groups_parent_children_in_their_frame_and_assets_dedupe() {
		let bytes = png(4, 2);
		let image = |asset: &str| FreeformItemKind::Image {
			asset_id: Some(asset.into()),
			crop:     None,
			mask:     None,
		};
		let mut group = item("G", frame(100.0, 200.0, 100.0, 80.0), FreeformItemKind::Group {
			child_ids:         vec!["C".into(), "A".into(), "B".into()],
			counter_transform: None,
		});
		// Children frames are local to the group's; they paint in its order.
		group.children = vec![
			item("A", frame(0.0, 0.0, 40.0, 20.0), image("one")),
			item("B", frame(50.0, 60.0, 40.0, 20.0), image("two")),
			item("C", frame(-10.0, 10.0, 0.0, 0.0), FreeformItemKind::Ink { strokes: vec![marker()] }),
		];
		let mut pasteboard = pasteboard(vec![group, text("hello", frame(300.0, 300.0, 80.0, 30.0))]);
		pasteboard.assets = [asset("one", &bytes), asset("two", &bytes)].into();
		let import = from_pasteboard(&pasteboard, &mut Ids::new(6)).unwrap();
		assert_eq!(import.assets.len(), 1, "same bytes, one asset");
		assert_eq!(import.assets[0].id, AssetId::of(&bytes));
		assert_eq!(import.shapes.len(), 5);
		let group = &import.shapes[0];
		assert_eq!(group.kind, Kind::Group);
		assert_eq!(group.parent, None);
		let children: Vec<&Shape> = import
			.shapes
			.iter()
			.filter(|s| s.parent == Some(group.id))
			.collect();
		assert_eq!(children.len(), 3);
		assert_ordered(&children);
		let Kind::Ink(ink) = &children[0].kind else {
			panic!("ink first")
		};
		assert_eq!(ink.pen, Pen::Highlighter);
		assert_eq!(ink.color, Color::Rgba(Rgba8([255, 255, 0, 128])));
		assert_eq!(ink.size, 20.0);
		assert_eq!(ink.points[0].pressure, 0.5);
		assert!((ink.points[1].pressure - 0.9).abs() < 1e-6);
		// The group starts at the import origin; the ink (group x -5) is its
		// leftmost child and the first image (group y 0) its topmost.
		assert_eq!((group.x, group.y), (0.0, 0.0));
		assert_eq!((children[0].x, children[0].y), (0.0, 10.0));
		assert_eq!((children[1].x, children[1].y), (5.0, 0.0));
		assert_eq!((children[2].x, children[2].y), (55.0, 60.0));
		let tops: Vec<&Shape> = import
			.shapes
			.iter()
			.filter(|s| s.parent.is_none())
			.collect();
		assert_eq!(tops.len(), 2);
		assert_ordered(&tops);
		let Kind::Text(text) = &tops[1].kind else {
			panic!("text on top")
		};
		assert_eq!(text.text, "hello");
		assert_eq!((tops[1].x, tops[1].y), (205.0, 100.0));
		assert_eq!(top_left(&import), DVec2::ZERO);
	}

	#[test]
	fn drawing_replaces_native_ink() {
		let drawing =
			FreeformDrawing { strokes: vec![marker(), marker()], ..FreeformDrawing::default() };
		let mut freehand = item("D", frame(0.0, 0.0, 10.0, 10.0), FreeformItemKind::Group {
			child_ids:         vec!["I".into()],
			counter_transform: None,
		});
		freehand.children = vec![item("I", frame(0.0, 0.0, 10.0, 10.0), FreeformItemKind::Ink {
			strokes: vec![marker()],
		})];
		let pasteboard = FreeformPasteboard {
			drawing: FreeformTier::Decoded(drawing),
			..pasteboard(vec![
				text("below", frame(0.0, 0.0, 10.0, 10.0)),
				freehand,
				text("above", frame(0.0, 0.0, 10.0, 10.0)),
			])
		};
		let import = from_pasteboard(&pasteboard, &mut Ids::new(7)).unwrap();
		let kinds: Vec<&str> = import
			.shapes
			.iter()
			.map(|s| match &s.kind {
				Kind::Ink(i) if i.pen == Pen::Highlighter => "marker",
				Kind::Text(t) => t.text.as_str(),
				other => panic!("unexpected {other:?}"),
			})
			.collect();
		assert_eq!(kinds, ["below", "marker", "marker", "above"]);
	}

	#[test]
	fn images_show_their_mask_window_in_source_pixels() {
		let picture = item("P", frame(0.0, 0.0, 100.0, 50.0), FreeformItemKind::Image {
			asset_id: Some("pic".into()),
			crop:     Some(FreeformFrame {
				x:        10.0,
				y:        5.0,
				w:        50.0,
				h:        25.0,
				rotation: 0.0,
			}),
			mask:     None,
		});
		let mut pasteboard = pasteboard(vec![picture, text("corner", frame(0.0, 0.0, 5.0, 5.0))]);
		pasteboard.assets = [asset("pic", &png(200, 100))].into();
		let import = from_pasteboard(&pasteboard, &mut Ids::new(8)).unwrap();
		let shape = &import.shapes[0];
		assert_eq!((shape.x, shape.y), (10.0, 5.0));
		let Kind::Image(image) = &shape.kind else {
			panic!("expected an image")
		};
		assert_eq!((image.w, image.h), (50.0, 25.0));
		assert_eq!(image.crop, Some(Crop { x: 20.0, y: 10.0, w: 100.0, h: 50.0 }));
	}

	fn polygon(points: &[DVec2], natural: DSize) -> FreeformPath {
		let mut commands: Vec<FreeformPathCommand> = points
			.iter()
			.enumerate()
			.map(|(i, &p)| {
				let point = FreeformPoint { x: p.x, y: p.y };
				if i == 0 {
					FreeformPathCommand::Move { point }
				} else {
					FreeformPathCommand::Line { point }
				}
			})
			.collect();
		commands.push(FreeformPathCommand::Close);
		FreeformPath {
			commands,
			natural_size: Some(libfreeform::FreeformSize { width: natural.w, height: natural.h }),
			..FreeformPath::default()
		}
	}

	#[test]
	fn outlines_scale_to_their_natural_size_and_mirror_with_their_item() {
		let flip = |mut item: FreeformBoardItem, horizontal: bool| {
			item.geometry.horizontal_flip = Some(horizontal);
			item.geometry.vertical_flip = Some(!horizontal);
			item
		};
		// Stored at half its natural size, mirrored left to right.
		let slant = flip(
			item("S", frame(0.0, 0.0, 100.0, 50.0), FreeformItemKind::Shape {
				preset: None,
				path:   Some(polygon(
					&[DVec2::new(0.0, 0.0), DVec2::new(50.0, 0.0), DVec2::new(0.0, 25.0)],
					DSize::new(100.0, 50.0),
				)),
				text:   None,
			}),
			true,
		);
		// A library triangle turned upside down.
		let triangle = flip(
			item("T", frame(200.0, 0.0, 40.0, 30.0), FreeformItemKind::Shape {
				preset: Some("Triangle_1".into()),
				path:   None,
				text:   None,
			}),
			false,
		);
		let image = |uuid: &str, mask| {
			item(uuid, frame(300.0, 0.0, 10.0, 10.0), FreeformItemKind::Image {
				asset_id: Some("pic".into()),
				crop: None,
				mask,
			})
		};
		let star = polygon(
			&[DVec2::new(5.0, 0.0), DVec2::new(10.0, 10.0), DVec2::new(0.0, 10.0)],
			DSize::new(10.0, 10.0),
		);
		let mut pasteboard = pasteboard(vec![
			slant,
			triangle,
			flip(image("mirrored", None), true),
			image("shaped", Some(star)),
		]);
		pasteboard.assets = [asset("pic", &png(10, 10))].into();
		let import = from_pasteboard(&pasteboard, &mut Ids::new(10)).unwrap();
		// Neither picture can be shown as Freeform does, and there is no
		// render to fall back to.
		let [slant, triangle] = import.shapes.as_slice() else {
			panic!("{:#?}", import.shapes)
		};
		let Kind::Polygon(p) = &slant.kind else {
			panic!("{slant:?}")
		};
		let corners = [DVec2::new(100.0, 0.0), DVec2::ZERO, DVec2::new(100.0, 50.0)];
		assert_eq!(p.points, corners);
		let Kind::Geo(t) = &triangle.kind else {
			panic!("{triangle:?}")
		};
		assert_eq!((t.form, t.w, t.h), (Form::Triangle, 40.0, -30.0));
		assert_eq!((triangle.x, triangle.y), (200.0, 30.0));
	}

	#[test]
	fn line_ends_map_by_identifier() {
		assert_eq!(head_of(Some("filled arrow")), Head::Filled);
		assert_eq!(head_of(Some("simpleArrow")), Head::Open);
		assert_eq!(head_of(Some("filled circle")), Head::Dot);
		assert_eq!(head_of(Some("line")), Head::Bar);
		assert_eq!(head_of(Some("none")), Head::None);
		assert_eq!(head_of(None), Head::None);
	}

	#[test]
	fn colors_convert_to_srgb() {
		let color = |color_space: &str, components| {
			let color =
				FreeformColor { color_space: color_space.into(), components, alpha: 1.0, hex: None };
			rgba(&color)
		};
		let p3 = FreeformColorComponents::Rgb { red: 0.5, green: 0.25, blue: 0.75 };
		assert_eq!(color("Display P3", p3.clone()), Color::Rgba(Rgba8([137, 59, 198, 255])));
		assert_eq!(color("sRGB", p3), Color::Rgba(Rgba8([128, 64, 191, 255])));
		let red =
			FreeformColorComponents::Cmyk { cyan: 0.0, magenta: 1.0, yellow: 1.0, black: 0.5 };
		assert_eq!(color("Device CMYK", red), Color::Rgba(Rgba8([128, 0, 0, 255])));
		let gray = FreeformColorComponents::Monochrome { white: 0.5 };
		assert_eq!(color("Device Gray", gray), Color::Rgba(Rgba8([128, 128, 128, 255])));
	}
}
