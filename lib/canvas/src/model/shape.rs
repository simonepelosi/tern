//! Shapes, image assets and the document's settings record.

use std::sync::Arc;

use serde::{
	Deserialize, Deserializer, Serialize, Serializer, de::Error as _, ser::SerializeSeq as _,
};
use stencil_encoding::{
	base64::{Engine as _, STANDARD},
	data_url::DataUrl,
};
use stencil_math::DVec2;

use super::{
	AssetId, BoldSpans, Id, Styled, ZIndex,
	style::{Color, FillStyle, Heads, Look, Paper, Route, Stroke, TextStyle, is_default},
};

/// One thing on the canvas.
///
/// `x`, `y` and `rotation` place the shape's local origin in its parent's
/// space (the page's, or its group's); every point and size inside
/// [`Kind`] is local. Children of a group sort among themselves by `index`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Shape {
	/// Identity.
	pub id:       Id,
	/// The group the shape belongs to; `None` on the page.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parent:   Option<Id>,
	/// Paint order among its siblings, back to front.
	pub index:    ZIndex,
	/// Local origin in the parent's space.
	pub x:        f64,
	/// Local origin in the parent's space.
	pub y:        f64,
	/// Rotation about the local origin, radians, clockwise.
	#[serde(default, skip_serializing_if = "is_default")]
	pub rotation: f64,
	/// Opacity, `0..=1`.
	#[serde(default = "one", skip_serializing_if = "is_one")]
	pub opacity:  f32,
	/// Locked shapes ignore the pointer until unlocked.
	#[serde(default, skip_serializing_if = "is_default")]
	pub locked:   bool,
	/// What the shape is.
	#[serde(flatten)]
	pub kind:     Kind,
}

impl Shape {
	/// A shape at the page origin, unrotated and opaque.
	#[must_use]
	pub const fn new(id: Id, index: ZIndex, kind: Kind) -> Self {
		Self {
			id,
			parent: None,
			index,
			x: 0.0,
			y: 0.0,
			rotation: 0.0,
			opacity: 1.0,
			locked: false,
			kind,
		}
	}
}

const fn one() -> f32 {
	1.0
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde's skip_serializing_if signature")]
fn is_one(value: &f32) -> bool {
	(*value - 1.0).abs() < f32::EPSILON
}

/// A shape's kind and its kind's properties. Serialized as `"type"` plus
/// `"props"`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "props", rename_all = "camelCase")]
pub enum Kind {
	/// A box shape ([`Form`]): closed outlines with an optional label, or
	/// an open bracket or brace.
	Geo(Geo),
	/// A straight line with optional heads; never binds.
	Line(Line),
	/// An arrow whose ends may stay attached to shapes.
	Arrow(Arrow),
	/// A closed polygon with an optional label.
	Polygon(Polygon),
	/// A smooth curve through anchor points, open or closed.
	Curve(Curve),
	/// A pressure stroke from the pen or highlighter.
	Ink(Ink),
	/// A text box.
	Text(Text),
	/// A picture.
	Image(Image),
	/// A group: its children are the shapes whose `parent` is this one.
	Group,
}

impl Kind {
	/// The text the shape shows: a text box's, a box or polygon's label, an
	/// arrow's label (empty when it has none); `None` for kinds without
	/// text and for the open forms ([`Form::is_open`]).
	#[must_use]
	pub fn text(&self) -> Option<&str> {
		match self {
			Self::Text(t) => Some(&t.text),
			Self::Geo(g) if g.form.is_open() => None,
			Self::Geo(g) => Some(&g.label.text),
			Self::Polygon(p) => Some(&p.label.text),
			Self::Arrow(a) => Some(&a.label),
			Self::Line(_) | Self::Curve(_) | Self::Ink(_) | Self::Image(_) | Self::Group => None,
		}
	}
}

/// The outline a [`Geo`] shape takes inside its box.
///
/// Every form fills its box; a negative width or height mirrors it (the
/// only way to lean a [`Form::Parallelogram`] left). The open forms
/// ([`Form::is_open`]) open toward `+x`: a turn gives `]`, `⊓` or `⊔`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Form {
	/// A rectangle.
	#[default]
	Rect,
	/// The ellipse inscribed in the box.
	Ellipse,
	/// The rhombus through the edges' midpoints.
	Diamond,
	/// Apex at the top edge's middle, base along the bottom edge.
	Triangle,
	/// Flat top and bottom, pointed at the left and right edges' middles.
	Hexagon,
	/// Flat top and bottom, leaning right (flowchart input/output).
	Parallelogram,
	/// A five-pointed star, one point up.
	Star,
	/// A database cylinder: an elliptic cap over straight sides and a
	/// rounded bottom.
	Cylinder,
	/// A square bracket `[`: a bar along the left edge, open to the right.
	Bracket,
	/// A curly brace `{`: its point at the left edge's middle, open to the
	/// right.
	Brace,
	/// A box whose shorter sides are half circles (a stadium: the
	/// flowchart's start and end).
	Pill,
	/// A sticky note: a square-cornered slip of paper in its stroke color
	/// (painted as a soft per-theme pastel, [`crate::theme::Theme::note`]),
	/// lifted off the page by a soft shadow, without an outline or fill.
	Note,
}

impl Form {
	/// Every form, in tool menu order; [`Form::Note`], a tool of its own,
	/// comes last.
	pub const ALL: [Self; 12] = [
		Self::Rect,
		Self::Ellipse,
		Self::Diamond,
		Self::Triangle,
		Self::Hexagon,
		Self::Parallelogram,
		Self::Star,
		Self::Cylinder,
		Self::Pill,
		Self::Bracket,
		Self::Brace,
		Self::Note,
	];

	/// Whether the outline is an open stroke: no inside, fill, label or
	/// arrow binding.
	#[must_use]
	pub const fn is_open(self) -> bool {
		matches!(self, Self::Bracket | Self::Brace)
	}
}

/// Text inside a shape, laid out in the shape's label box.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
	/// The text; empty for none.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub text:  String,
	/// How it looks.
	#[serde(default)]
	pub style: TextStyle,
	/// The words set in bold when the style is not.
	#[serde(default, skip_serializing_if = "is_default")]
	pub bold:  BoldSpans,
}

impl Label {
	/// `text` in one `style`.
	#[must_use]
	pub const fn new(text: String, style: TextStyle) -> Self {
		Self { text, style, bold: BoldSpans::NONE }
	}

	/// What to lay out.
	#[must_use]
	pub fn styled(&self) -> Styled<'_> {
		Styled { text: &self.text, bold: self.bold.ranges(), style: &self.style }
	}

	/// Takes the text away, keeping its style.
	pub fn clear(&mut self) {
		self.text.clear();
		self.bold = BoldSpans::NONE;
	}
}

/// A box shape: its outline fills the local box `(0, 0)`–`(w, h)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Geo {
	/// The outline.
	pub form:       Form,
	/// Box width (may be negative while flipped).
	pub w:          f64,
	/// Box height (may be negative while flipped).
	pub h:          f64,
	/// Outline stroke.
	pub stroke:     Stroke,
	/// Fill color; `None` leaves the inside clear.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fill:       Option<Color>,
	/// How the fill paints the inside.
	#[serde(default, skip_serializing_if = "is_default")]
	pub fill_style: FillStyle,
	/// Text inside.
	#[serde(default, skip_serializing_if = "is_default")]
	pub label:      Label,
	/// How much of the box (`|w|`, `|h|`) its label added beyond the size it
	/// was given, page units: label edits recompute it, so the shape shrinks
	/// back as its label gets shorter; a resize keeps the size it reaches
	/// and clears it.
	#[serde(default, skip_serializing_if = "is_default")]
	pub grown:      DVec2,
}

/// A line from `start` to `end` through `waypoints` (local points):
/// straight segments, or one smooth curve through them all.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Line {
	/// First end.
	pub start:     DVec2,
	/// Second end.
	pub end:       DVec2,
	/// Points between the ends, in order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub waypoints: Vec<DVec2>,
	/// One smooth curve through every point instead of straight segments.
	#[serde(default, skip_serializing_if = "is_default")]
	pub spline:    bool,
	/// Stroke.
	pub stroke:    Stroke,
	/// Heads at the ends.
	#[serde(default, skip_serializing_if = "is_default")]
	pub heads:     Heads,
}

/// Where an arrow end is attached.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bind {
	/// The shape the end follows.
	pub target:  Id,
	/// The attachment point, normalized to the target's local box (`0..=1`
	/// on each axis; rotation-aware because it is local).
	pub anchor:  DVec2,
	/// `true` pins the end to `anchor` exactly; `false` aims it at the
	/// target's outline on the way toward the arrow's other end.
	#[serde(default, skip_serializing_if = "is_default")]
	pub precise: bool,
}

/// One end of an arrow.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Terminal {
	/// The end's local point. For a bound end it is the resolved point,
	/// rewritten whenever the target moves.
	pub point: DVec2,
	/// The shape it is attached to.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bind:  Option<Bind>,
}

/// An arrow between two terminals.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Arrow {
	/// Tail.
	pub start:     Terminal,
	/// Tip.
	pub end:       Terminal,
	/// Straight, curved or elbowed.
	#[serde(default, skip_serializing_if = "is_default")]
	pub route:     Route,
	/// The curve's control or the elbow's middle leg (local); `None` uses the
	/// default for the route.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bend:      Option<DVec2>,
	/// Points the route passes through (local), in order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub waypoints: Vec<DVec2>,
	/// Stroke.
	pub stroke:    Stroke,
	/// Heads.
	pub heads:     Heads,
	/// The text on the arrow; empty for none. Lines break only at `\n`.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub label:     String,
	/// Where the label sits along the route: 0 at the tail, 1 at the tip.
	#[serde(default = "half", skip_serializing_if = "is_half")]
	pub label_at:  f64,
}

/// The middle of a route, where an arrow's label sits by default.
const fn half() -> f64 {
	0.5
}

#[cfg_attr(
	not(target_pointer_width = "32"),
	expect(clippy::trivially_copy_pass_by_ref, reason = "serde's skip_serializing_if signature")
)]
fn is_half(value: &f64) -> bool {
	(*value - 0.5).abs() < f64::EPSILON
}

/// A closed polygon through local `points`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Polygon {
	/// Vertices, at least three.
	pub points:     Vec<DVec2>,
	/// Outline stroke.
	pub stroke:     Stroke,
	/// Fill color; `None` leaves the inside clear.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fill:       Option<Color>,
	/// How the fill paints the inside.
	#[serde(default, skip_serializing_if = "is_default")]
	pub fill_style: FillStyle,
	/// Text inside.
	#[serde(default, skip_serializing_if = "is_default")]
	pub label:      Label,
	/// How much of the polygon's extent its label added beyond the size it
	/// was given, page units (as [`Geo::grown`]).
	#[serde(default, skip_serializing_if = "is_default")]
	pub grown:      DVec2,
}

/// A smooth curve through local anchor `points`: a quadratic through three,
/// Catmull-Rom through more.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Curve {
	/// Anchors, at least two.
	pub points:     Vec<DVec2>,
	/// Whether the curve returns to its first anchor.
	#[serde(default, skip_serializing_if = "is_default")]
	pub closed:     bool,
	/// Stroke.
	pub stroke:     Stroke,
	/// Fill of a closed curve.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fill:       Option<Color>,
	/// How the fill paints the inside.
	#[serde(default, skip_serializing_if = "is_default")]
	pub fill_style: FillStyle,
}

/// The instrument that drew an [`Ink`] stroke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Pen {
	/// Opaque ink.
	#[default]
	Ink,
	/// A translucent marker that multiplies into what is under it.
	Highlighter,
}

/// Where an [`Ink`] stroke's width comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Pressure {
	/// The pen's reported pressure, stored per point.
	#[default]
	Real,
	/// Simulated from drawing speed (mouse, finger, highlighter).
	Simulated,
}

/// The pressure-to-width easing of an [`Ink`] stroke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Easing {
	/// Width follows pressure linearly.
	Linear,
	/// `sin(t·π/2)`: quick to swell (mouse and finger).
	Sine,
	/// `0.65t + 0.35·sin(t·π/2)`: the pen's curve.
	#[default]
	Pen,
}

/// One sampled point of a stroke, local to its shape.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InkPoint {
	/// Local x.
	pub x:        f32,
	/// Local y.
	pub y:        f32,
	/// Pen pressure, `0..=1`; ignored by [`Pressure::Simulated`] strokes.
	pub pressure: f32,
}

/// A pressure stroke. Its points are shared (`Arc`), so copies kept by
/// undo history and render caches cost nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ink {
	/// The instrument.
	#[serde(default, skip_serializing_if = "is_default")]
	pub pen:        Pen,
	/// Color.
	pub color:      Color,
	/// Nominal diameter in page units.
	pub size:       f32,
	/// The samples, local. Serialized as one flat `[x, y, pressure, …]`
	/// array.
	#[serde(with = "points")]
	pub points:     Arc<[InkPoint]>,
	/// Where the width comes from.
	#[serde(default, skip_serializing_if = "is_default")]
	pub pressure:   Pressure,
	/// How much pressure thins the stroke, `0..=1`.
	pub thinning:   f32,
	/// Outline smoothing, `0..=1`.
	pub smoothing:  f32,
	/// Input streamlining, `0..=1`.
	pub streamline: f32,
	/// Pressure-to-width easing.
	#[serde(default, skip_serializing_if = "is_default")]
	pub easing:     Easing,
	/// A fountain pen's flat nib: the angle of its broad edge, radians from
	/// the local +x axis toward +y (`-π/4` runs up and to the right); `None`
	/// for a round tip.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub nib:        Option<f32>,
	/// The stroke ends where it began: its outline closes into a loop with
	/// no ends.
	#[serde(default, skip_serializing_if = "is_default")]
	pub closed:     bool,
	/// Fill color inside a `closed` stroke; open strokes ignore it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fill:       Option<Color>,
	/// How the fill paints the inside.
	#[serde(default, skip_serializing_if = "is_default")]
	pub fill_style: FillStyle,
}

/// A text box, `w`×`h` from the local origin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Text {
	/// The text.
	pub text:     String,
	/// Box width.
	pub w:        f64,
	/// Box height.
	pub h:        f64,
	/// How it looks.
	pub style:    TextStyle,
	/// The words set in bold when the style is not.
	#[serde(default, skip_serializing_if = "is_default")]
	pub bold:     BoldSpans,
	/// The width follows the text as it is typed; a manual resize clears it.
	#[serde(default, skip_serializing_if = "is_default")]
	pub autosize: bool,
}

impl Text {
	/// What to lay out.
	#[must_use]
	pub fn styled(&self) -> Styled<'_> {
		Styled { text: &self.text, bold: self.bold.ranges(), style: &self.style }
	}
}

/// The part of an image's pixels a shape shows, in source pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Crop {
	/// Left.
	pub x: f64,
	/// Top.
	pub y: f64,
	/// Width.
	pub w: f64,
	/// Height.
	pub h: f64,
}

/// A picture filling its local box `(0, 0)`–`(w, h)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
	/// The pixels.
	pub asset: AssetId,
	/// Box width.
	pub w:     f64,
	/// Box height.
	pub h:     f64,
	/// The part shown; `None` for all of it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub crop:  Option<Crop>,
}

/// An image's encoded bytes, shared by every [`Image`] shape showing it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
	/// Content id ([`AssetId::of`] the bytes).
	pub id:     AssetId,
	/// Media type, as `image/png`.
	pub mime:   String,
	/// Pixel width.
	pub width:  u32,
	/// Pixel height.
	pub height: u32,
	/// The encoded file, base64 in JSON.
	#[serde(with = "bytes")]
	pub bytes:  Arc<[u8]>,
}

impl Asset {
	/// The encoded image `bytes` as an asset, its type and pixel size read
	/// from its header; `None` when they are no image `stencil_image` reads
	/// or the header is broken.
	#[must_use]
	pub fn image(bytes: Vec<u8>) -> Option<Self> {
		let info = stencil_image::info(&bytes).ok()?;
		Some(Self {
			id:     AssetId::of(&bytes),
			mime:   info.format.file_type().mime().to_owned(),
			width:  info.width,
			height: info.height,
			bytes:  Arc::from(bytes),
		})
	}

	/// The image a base64 `data:` URL carries; `None` when it is no such URL
	/// or its bytes are no image [`Asset::image`] reads.
	#[must_use]
	pub fn from_data_url(url: &str) -> Option<Self> {
		let data = DataUrl::parse(url)?;
		if !data.is_base64() {
			return None;
		}
		let asset = Self::image(data.decode().ok()?.into_owned())?;
		let declared = data.media_type();
		if !stencil_filetype::mime::is(declared, &asset.mime) {
			tracing::debug!(declared, mime = asset.mime, "image data URL declares another type");
		}
		Some(asset)
	}
}

/// Document-wide settings: one record per document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
	/// The shapes' look.
	#[serde(default)]
	pub look:  Look,
	/// The page under them.
	#[serde(default)]
	pub paper: Paper,
}

/// [`Ink::points`] as a flat `[x, y, pressure, …]` array.
mod points {
	use super::*;

	pub fn serialize<S: Serializer>(points: &Arc<[InkPoint]>, s: S) -> Result<S::Ok, S::Error> {
		let mut seq = s.serialize_seq(Some(points.len() * 3))?;
		for p in points.iter() {
			seq.serialize_element(&p.x)?;
			seq.serialize_element(&p.y)?;
			seq.serialize_element(&p.pressure)?;
		}
		seq.end()
	}

	pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<[InkPoint]>, D::Error> {
		let flat = Vec::<f32>::deserialize(d)?;
		if !flat.len().is_multiple_of(3) {
			return Err(D::Error::custom(stencil_i18n::tr!("error.ink_points")));
		}
		Ok(flat
			.as_chunks::<3>()
			.0
			.iter()
			.map(|&[x, y, pressure]| InkPoint { x, y, pressure })
			.collect())
	}
}

/// [`Asset::bytes`] as standard base64.
mod bytes {
	use super::*;

	pub fn serialize<S: Serializer>(bytes: &Arc<[u8]>, s: S) -> Result<S::Ok, S::Error> {
		s.serialize_str(&STANDARD.encode(bytes))
	}

	pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<[u8]>, D::Error> {
		let text = <std::borrow::Cow<'de, str>>::deserialize(d)?;
		STANDARD
			.decode(text.as_bytes())
			.map(Arc::from)
			.map_err(D::Error::custom)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::{Ids, Swatch};

	#[test]
	fn shapes_serialize_as_type_and_props() {
		let mut ids = Ids::new(3);
		let mut shape = Shape::new(
			ids.mint(),
			ZIndex::first(),
			Kind::Ink(Ink {
				pen:        Pen::Highlighter,
				color:      Color::Swatch(Swatch::YELLOW),
				size:       12.0,
				points:     Arc::from([InkPoint { x: 0.0, y: 1.0, pressure: 0.5 }, InkPoint {
					x:        2.0,
					y:        3.0,
					pressure: 0.25,
				}]),
				pressure:   Pressure::Simulated,
				thinning:   0.0,
				smoothing:  0.5,
				streamline: 0.38,
				easing:     Easing::Sine,
				nib:        None,
				closed:     false,
				fill:       None,
				fill_style: Default::default(),
			}),
		);
		shape.x = 10.0;
		let json = serde_json::to_value(&shape).unwrap();
		assert_eq!(json["type"], "ink");
		assert_eq!(json["props"]["points"], serde_json::json!([0.0, 1.0, 0.5, 2.0, 3.0, 0.25]));
		assert!(json.get("opacity").is_none(), "defaults are omitted");
		let back: Shape = serde_json::from_value(json).unwrap();
		assert_eq!(back, shape);
	}

	#[test]
	fn a_fountain_nib_round_trips_and_old_ink_has_a_round_tip() {
		let old = serde_json::json!({
			"id": "0000000000000001", "index": "a0", "x": 0.0, "y": 0.0, "type": "ink",
			"props": {"color": "@0", "size": 4.0, "points": [0.0, 1.0, 0.5],
				"thinning": 1.0, "smoothing": 0.62, "streamline": 0.28}
		});
		let mut shape: Shape = serde_json::from_value(old).unwrap();
		let Kind::Ink(ink) = &mut shape.kind else {
			panic!("ink");
		};
		assert_eq!(ink.nib, None, "documents from before pen types keep a round tip");
		ink.nib = Some(-std::f32::consts::FRAC_PI_4);
		let json = serde_json::to_value(&shape).unwrap();
		assert!(json["props"]["nib"].is_number());
		let back: Shape = serde_json::from_value(json).unwrap();
		assert_eq!(back, shape);
	}

	#[test]
	fn an_arrow_label_position_round_trips_and_is_left_out_in_the_middle() {
		let mut arrow = Arrow {
			start:     Terminal { point: DVec2::ZERO, bind: None },
			end:       Terminal { point: DVec2::new(100.0, 0.0), bind: None },
			route:     Route::Straight,
			bend:      None,
			waypoints: Vec::new(),
			stroke:    Stroke::default(),
			heads:     Heads::default(),
			label:     "go".into(),
			label_at:  0.5,
		};
		let json = |a: &Arrow| {
			serde_json::to_value(Shape::new(Id(1), ZIndex::first(), Kind::Arrow(a.clone()))).unwrap()
		};
		assert!(json(&arrow)["props"].get("labelAt").is_none());
		arrow.label_at = 0.25;
		let moved = json(&arrow);
		assert_eq!(moved["props"]["labelAt"], 0.25);
		let back: Shape = serde_json::from_value(moved).unwrap();
		assert_eq!(back.kind, Kind::Arrow(arrow));
	}

	#[test]
	fn malformed_ink_points_are_refused() {
		let json = serde_json::json!({
			"id": "0000000000000001", "index": "a0", "x": 0.0, "y": 0.0, "type": "ink",
			"props": {"color": "@0", "size": 4.0, "points": [0.0, 1.0],
				"thinning": 0.5, "smoothing": 0.5, "streamline": 0.4}
		});
		assert!(serde_json::from_value::<Shape>(json).is_err());
	}
}
