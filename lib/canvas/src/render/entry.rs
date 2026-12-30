//! What the renderer keeps per shape: its outline as retained `gfx` paths
//! with resolved paints, its text shaped, the inputs of its level of
//! detail, all in the shape's local space so moving the shape keeps them.

use std::sync::Arc;

use stencil_color::Rgba;
use stencil_gfx as gfx;
use stencil_math::{DAffine2, DInsets, DSize, DVec2};
use stencil_path::{Path, PathBuilder};
use stencil_text::{FontSystem, GlyphMask};

use super::lod::{self, Levels, Thin};
use crate::{
	geom::{self, Blend, Cap, DRect},
	model::{
		AssetId, Color, Crop, Dash, Form, Geo, Kind, Look, Polygon, Shape, Styled, TextStyle, VAlign,
	},
	text::{self, TextLayout},
	theme::Theme,
};

/// Arrow labels' font size (page units).
pub const ARROW_LABEL_SIZE: f32 = 14.0;
/// Padding around an arrow label inside its pill (page units).
pub const ARROW_LABEL_PAD: DVec2 = DVec2::new(8.0, 4.0);
/// The arrow label pill's corner radius (page units).
pub const ARROW_LABEL_RADIUS: f64 = 6.0;

/// How a part is drawn.
#[derive(Clone, Debug)]
pub(super) enum Draw {
	/// Filled (nonzero).
	Fill,
	/// Stroked.
	Stroke(gfx::StrokeStyle),
}

/// One painted piece of a shape, ready to emit.
#[derive(Clone, Debug)]
pub(super) struct Part {
	/// The geometry, local.
	pub path:  Path,
	/// Fill or stroke.
	pub draw:  Draw,
	/// The color, resolved for the theme.
	pub color: Rgba,
	/// Thinned copies for when it is drawn dense (`None`: too few
	/// segments to need them).
	pub thin:  Option<Box<Thin>>,
}

/// A stroke's inputs for drawing its center line at low zoom.
#[derive(Clone, Debug)]
pub(super) struct InkLod {
	/// Nominal diameter, page units.
	pub size:  f64,
	/// Color.
	pub color: Rgba,
	/// The center line, thinned per scale bucket it is drawn at.
	pub lines: Levels,
	/// The ink, kept to build the center line and thin its outline.
	pub ink:   crate::model::Ink,
}

impl InkLod {
	/// The center line to draw at `dpp` device px per local unit, thinned
	/// for its scale and built on first use (`None` for fewer than two
	/// points).
	pub fn line(&mut self, dpp: f64) -> Option<&Path> {
		let b = lod::bucket(dpp);
		let Self { lines, ink, .. } = self;
		lines.get(b, || lod::centerline(ink, lod::tolerance(b)))
	}
}

/// Glyphs placed for one raster density, relative to a device-pixel
/// aligned anchor near the text so they can be moved to any tile by whole
/// device pixels.
#[derive(Clone, Debug, Default)]
pub(super) struct Placed {
	/// What they were placed for: target units per page unit, device px
	/// per target unit, the text origin's offset from the anchor.
	pub key:    Option<(u64, u32, [u64; 2])>,
	/// The anchor, absolute target units.
	pub anchor: DVec2,
	/// The glyphs, relative to the anchor.
	pub glyphs: Vec<gfx::GlyphInstance>,
}

/// Text a shape draws: a label, a text box or an arrow label.
#[derive(Clone, Debug)]
pub(super) struct TextBlock {
	/// The layout, page units.
	pub layout: TextLayout,
	/// Where the layout's box sits, local: its top-left, with the box's
	/// width (alignment) and height.
	pub rect:   DRect,
	/// Text color.
	pub color:  Rgba,
	/// Glyph coverage mask for that color.
	pub mask:   GlyphMask,
	/// Clip the text to this local box (it overflows its shape).
	pub clip:   Option<DRect>,
	/// An arrow label's pill (local rect, color) drawn under the text.
	pub pill:   Option<(DRect, Rgba)>,
	/// Glyphs placed for the last density they were drawn at.
	pub placed: Placed,
}

impl TextBlock {
	/// Glyphs for the layout placed with its origin at `origin` (absolute
	/// target units) at `units` target units per page unit and `density`
	/// device px per target unit, and the anchor they are relative to.
	pub fn place(&mut self, fonts: &mut FontSystem, origin: DVec2, units: f64, density: f32) {
		let d = f64::from(density);
		let anchor = (origin * d).floor() / d;
		let rel = origin - anchor;
		let key = (units.to_bits(), density.to_bits(), [rel.x.to_bits(), rel.y.to_bits()]);
		if self.placed.key == Some(key) {
			self.placed.anchor = anchor;
			return;
		}
		self.placed.glyphs.clear();
		let w = self.rect.w;
		self
			.layout
			.glyphs(fonts, rel, w, units, density, self.mask, &mut self.placed.glyphs);
		self.placed =
			Placed { key: Some(key), anchor, glyphs: std::mem::take(&mut self.placed.glyphs) };
	}
}

/// A picture a shape shows.
#[derive(Clone, Copy, Debug)]
pub(super) struct Picture {
	/// The pixels.
	pub asset: AssetId,
	/// Box size, local.
	pub size:  DVec2,
	/// The part of the pixels shown.
	pub crop:  Option<Crop>,
}

/// Everything the renderer keeps for one shape.
#[derive(Clone, Debug)]
pub(super) struct Entry {
	/// The [`crate::doc::Doc::version`] it was built from.
	pub version: u64,
	/// The theme revision it was built with.
	pub rev:     u64,
	/// The kind it was built from (previews key on it).
	pub kind:    Option<Kind>,
	/// Which of the renderer's builds made it: the version of what it
	/// draws, folded into the tiles' ([`super::Renderer`]).
	pub serial:  u64,
	/// Painted parts, back to front.
	pub parts:   Vec<Part>,
	/// Group opacity from the outline (the highlighter's).
	pub alpha:   f32,
	/// Group blend, resolved for the theme.
	pub blend:   gfx::BlendMode,
	/// The center line inputs of an ink stroke.
	pub ink:     Option<InkLod>,
	/// Text.
	pub text:    Option<TextBlock>,
	/// A picture.
	pub picture: Option<Picture>,
	/// A sticky note's box, local, and whether the theme is dark: its
	/// shadows ([`geom::NOTE_LIFT`]) draw under its parts.
	pub lift:    Option<(DRect, bool)>,
	/// Everything painted, local.
	pub bounds:  DRect,
}

impl Entry {
	/// Builds the entry of `shape` in `look` and `theme`.
	pub fn build(
		shape: &Shape,
		look: Look,
		theme: &Theme,
		smoothing: stencil_text::FontSmoothing,
		fonts: &mut FontSystem,
	) -> Self {
		let outline = geom::outline(shape, look);
		let (fill, stroke) = match &shape.kind {
			Kind::Geo(g) => (g.fill, Some(g.stroke.color)),
			Kind::Polygon(p) => (p.fill, Some(p.stroke.color)),
			Kind::Curve(c) => (c.fill, Some(c.stroke.color)),
			Kind::Ink(i) => (i.fill, Some(i.color)),
			_ => (None, None),
		};
		// A part painted in the shape's fill color is its fill (dark tints in
		// the dark theme), unless the outline shares that color.
		let resolve = |color: Color| {
			if fill == Some(color) && stroke != Some(color) {
				theme.fill(color)
			} else {
				theme.ink(color)
			}
		};
		let mut bounds = geom::bounds(shape);
		// An ink outline (its last part, over a loop's fill) thins from the
		// ink it is rebuilt from, so its path is not kept twice.
		let ink_outline = matches!(shape.kind, Kind::Ink(_)).then(|| outline.parts.len() - 1);
		let parts = outline
			.parts
			.iter()
			.enumerate()
			.filter_map(|(i, part)| {
				let hatched;
				let geometry = if let geom::Paint::Hatch(_) = part.paint {
					hatched = geom::hatch(&part.path);
					&hatched
				} else {
					&part.path
				};
				let path = to_gfx(geometry)?;
				let (draw, color) = match part.paint {
					geom::Paint::Fill(color) => (Draw::Fill, resolve(color)),
					geom::Paint::Note(color) => (Draw::Fill, theme.note(color)),
					geom::Paint::Tint(color) => (Draw::Fill, theme.faint(resolve(color))),
					geom::Paint::Hatch(color) => {
						let style = stroke_style(geom::HATCH_WIDTH, Dash::Solid, Cap::Butt);
						(Draw::Stroke(style), resolve(color))
					},
					geom::Paint::Stroke { color, width, dash, cap } => {
						(Draw::Stroke(stroke_style(width, dash, cap)), resolve(color))
					},
				};
				Some(Part { path, draw, color, thin: Thin::of(geometry, ink_outline != Some(i)) })
			})
			.collect();
		let blend = match (outline.blend, theme.dark) {
			(Blend::Normal, _) => gfx::BlendMode::Normal,
			(Blend::Multiply, false) => gfx::BlendMode::Multiply,
			(Blend::Multiply, true) => gfx::BlendMode::Screen,
		};
		let ink = match &shape.kind {
			Kind::Ink(i) => Some(InkLod {
				size:  f64::from(i.size),
				color: theme.ink(i.color),
				lines: Levels::default(),
				ink:   i.clone(),
			}),
			_ => None,
		};
		let text = text_block(shape, look, theme, smoothing, fonts);
		if let Some(t) = &text {
			bounds = bounds.union(&t.rect);
			if let Some((pill, _)) = t.pill {
				bounds = bounds.union(&pill);
			}
		}
		let picture = match &shape.kind {
			Kind::Image(i) => {
				Some(Picture { asset: i.asset, size: DVec2::new(i.w, i.h), crop: i.crop })
			},
			_ => None,
		};
		let lift = match &shape.kind {
			Kind::Geo(g) if g.form == Form::Note => Some((geom::frame(shape), theme.dark)),
			_ => None,
		};
		Self {
			version: 0,
			rev: 0,
			kind: None,
			serial: 0,
			parts,
			alpha: outline.alpha,
			blend,
			ink,
			text,
			picture,
			lift,
			bounds,
		}
	}

	/// Whether the shape's opacity can go into its paint instead of a
	/// group layer: one part and nothing else.
	pub fn foldable(&self) -> bool {
		self.parts.len() <= 1
			&& self.text.is_none()
			&& self.picture.is_none()
			&& self.lift.is_none()
			&& self.blend == gfx::BlendMode::Normal
	}
}

/// The text block of `shape`, if it has text.
fn text_block(
	shape: &Shape,
	look: Look,
	theme: &Theme,
	smoothing: stencil_text::FontSmoothing,
	fonts: &mut FontSystem,
) -> Option<TextBlock> {
	let block = |layout: TextLayout, rect: DRect, color: Color, clip, pill| {
		let color = theme.ink(color);
		let mask = GlyphMask::new(smoothing, color.to_rgba8().rgb());
		TextBlock { layout, rect, color, mask, clip, pill, placed: Placed::default() }
	};
	match &shape.kind {
		Kind::Geo(Geo { label, .. }) | Kind::Polygon(Polygon { label, .. })
			if !label.text.trim().is_empty() =>
		{
			let area = geom::text_box(shape)?;
			let layout = text::fit(fonts, label.styled(), look, area.w, area.h);
			let rect = placed(&layout, area, label.style.valign);
			let clip = overflows(&layout, area).then_some(area);
			let color = match &shape.kind {
				Kind::Geo(g) if g.form == Form::Note => crate::theme::note_ink(g.stroke.color),
				_ => label.style.color,
			};
			Some(block(layout, rect, color, clip, None))
		},
		Kind::Text(t) if !t.text.is_empty() => {
			let area = geom::text_box(shape)
				.unwrap_or_else(|| DRect::from_origin_size(DVec2::ZERO, DSize::new(t.w, t.h)));
			let width = (!t.autosize).then_some(area.w);
			let layout = text::layout(fonts, t.styled(), look, width);
			let rect = placed(&layout, area, t.style.valign);
			let rect = if t.autosize {
				DRect { w: layout.width.max(area.w), ..rect }
			} else {
				rect
			};
			Some(block(layout, rect, t.style.color, None, None))
		},
		Kind::Arrow(a) if !a.label.trim().is_empty() => {
			let style = TextStyle {
				color: a.stroke.color,
				size: ARROW_LABEL_SIZE,
				bold: true,
				..TextStyle::default()
			};
			let layout = text::layout(fonts, Styled::plain(a.label.trim(), &style), look, None);
			let center = geom::arrow_label_at(a);
			let size = DVec2::new(layout.width, layout.height);
			let rect = DRect::from_center_size(center, DSize::from(size));
			let pill = rect.outset_by(&DInsets::symmetric(ARROW_LABEL_PAD.y, ARROW_LABEL_PAD.x));
			Some(block(layout, rect, style.color, None, Some((pill, theme.chrome.page))))
		},
		_ => None,
	}
}

/// The layout's box inside `area`, by vertical alignment (never above the
/// area's top).
fn placed(layout: &TextLayout, area: DRect, valign: VAlign) -> DRect {
	let slack = (area.h - layout.height).max(0.0);
	let dy = match valign {
		VAlign::Top => 0.0,
		VAlign::Middle => slack * 0.5,
		VAlign::Bottom => slack,
	};
	DRect::new(area.x, area.y + dy, area.w, layout.height)
}

/// Whether the layout spills out of `area` (a label at the smallest size).
fn overflows(layout: &TextLayout, area: DRect) -> bool {
	layout.height > area.h + 0.5 || layout.width > area.w + 0.5
}

/// `path` as a retained `gfx` path (`None` when it draws nothing).
pub(super) fn to_gfx(path: &geom::Path) -> Option<Path> {
	let mut b = PathBuilder::with_capacity(path.els.len());
	for el in &path.els {
		match *el {
			geom::El::Move(p) => b.move_to(p.as_vec2()),
			geom::El::Line(p) => b.line_to(p.as_vec2()),
			geom::El::Quad(c, p) => b.quad_to(c.as_vec2(), p.as_vec2()),
			geom::El::Cubic(c1, c2, p) => b.cubic_to(c1.as_vec2(), c2.as_vec2(), p.as_vec2()),
			geom::El::Close => b.close(),
		}
	}
	b.finish()
}

/// The stroke style of a part: its width, caps and joins, and its dash
/// scaled by the width (dashed `4w 2w`, dotted `w 2w`).
pub(super) fn stroke_style(width: f32, dash: Dash, cap: Cap) -> gfx::StrokeStyle {
	let (cap, join) = match cap {
		Cap::Round => (gfx::LineCap::Round, gfx::LineJoin::Round),
		Cap::Butt => (gfx::LineCap::Butt, gfx::LineJoin::Miter),
	};
	let pattern: Option<Arc<[f32]>> = match dash {
		Dash::Solid => None,
		Dash::Dashed => Some(Arc::from([width * 4.0, width * 2.0])),
		Dash::Dotted => Some(Arc::from([width, width * 2.0])),
	};
	gfx::StrokeStyle {
		width,
		cap,
		join,
		dash: pattern.map(|p| (p, 0.0)),
		..gfx::StrokeStyle::default()
	}
}

/// `m` in `f32` for `gfx`.
pub(super) fn affine(m: &DAffine2) -> stencil_math::Affine2 {
	stencil_math::Affine2::from_cols_array(&m.to_cols_array().map(|v| v as f32))
}

/// `r` as a `gfx` rect.
pub(super) const fn gfx_rect(r: &DRect) -> gfx::Rect {
	gfx::Rect::new(r.x as f32, r.y as f32, r.w as f32, r.h as f32)
}
