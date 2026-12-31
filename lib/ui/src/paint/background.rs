//! Backgrounds and masks: gradient and URL images, shared sizing, positioning
//! and tiling, and `background-clip: text` paint.

use std::{cell::Cell, ptr};

use smallvec::SmallVec;
use stencil_color::Rgba;
use stencil_math::Vec2;

use super::{
	PaintCx,
	emit::Emitter,
	geometry::{BoxGeom, LocalPx, PxRect},
};
use crate::{
	ComputedStyle, Document, NodeId,
	css::{
		self, BgRepeat, BgSize, ColorStop, Image, Keyword, Length, Position, Property, RepeatStyle,
		Value,
	},
	gfx,
	tree::{FragmentReads, FragmentUse},
};

/// Gradient geometry for a `w`×`h` box, relative to its top-left.
enum Geometry {
	/// Gradient line with its length (percent base for stop lengths).
	Linear { start: gfx::Vec2, end: gfx::Vec2, len: f32, repeating: bool },
	/// Ellipse center and radii (`rx` is the stop-length base).
	Radial { center: gfx::Vec2, radius: gfx::Size, repeating: bool },
	/// Sweep center and offset 0's direction (radians clockwise from up); stops
	/// are in turns.
	Conic { center: gfx::Vec2, angle: f32, repeating: bool },
}

/// A gradient's `at <position>` in a `w`×`h` box.
fn center(position: &Position, w: f32, h: f32, style: &ComputedStyle) -> stencil_math::Vec2 {
	stencil_math::Vec2::new(
		position.x.resolve(&style.length_context(w)),
		position.y.resolve(&style.length_context(h)),
	)
}

/// Geometry and stops of a gradient image.
fn geometry<'a>(
	image: &'a Image,
	w: f32,
	h: f32,
	style: &ComputedStyle,
) -> Option<(Geometry, &'a [ColorStop])> {
	match image {
		Image::Linear(g) => {
			let dir = match g.direction {
				css::LinearDirection::Angle(deg) => {
					let a = deg.to_radians();
					Vec2::new(a.sin(), -a.cos())
				},
				css::LinearDirection::Corner { right, bottom } => {
					let sx = if right { 1.0 } else { -1.0 };
					let sy = if bottom { 1.0 } else { -1.0 };
					let v = Vec2::new(sx * h, sy * w);
					v / v.length().max(1e-6)
				},
			};
			let len = (w * dir.x).abs() + (h * dir.y).abs();
			let center = Vec2::new(w * 0.5, h * 0.5);
			let half = len * 0.5;
			Some((
				Geometry::Linear {
					start: center - dir * half,
					end: center + dir * half,
					len,
					repeating: g.repeating,
				},
				&g.stops,
			))
		},
		Image::Radial(g) => {
			let c = center(&g.position, w, h, style);
			let (cx, cy) = (c.x, c.y);
			let (l, r, t, b) = (cx.abs(), (w - cx).abs(), cy.abs(), (h - cy).abs());
			let circle = g.shape == css::RadialShape::Circle;
			let radius = match &g.size {
				css::RadialSize::ClosestSide => {
					let v = Vec2::new(l, t).min(Vec2::new(r, b));
					if circle {
						let m = v.min_element();
						gfx::Size::new(m, m)
					} else {
						gfx::Size::from(v)
					}
				},
				css::RadialSize::FarthestSide => {
					let v = Vec2::new(l, t).max(Vec2::new(r, b));
					if circle {
						let m = v.max_element();
						gfx::Size::new(m, m)
					} else {
						gfx::Size::from(v)
					}
				},
				css::RadialSize::ClosestCorner => {
					let v = Vec2::new(l, t).min(Vec2::new(r, b));
					if circle {
						let m = v.length();
						gfx::Size::new(m, m)
					} else {
						gfx::Size::from(v * std::f32::consts::SQRT_2)
					}
				},
				css::RadialSize::FarthestCorner => {
					let v = Vec2::new(l, t).max(Vec2::new(r, b));
					if circle {
						let m = v.length();
						gfx::Size::new(m, m)
					} else {
						gfx::Size::from(v * std::f32::consts::SQRT_2)
					}
				},
				css::RadialSize::Circle(len) => {
					let m = len.resolve(&style.length_context(w));
					gfx::Size::new(m, m)
				},
				css::RadialSize::Ellipse(a, b) => gfx::Size::new(
					a.resolve(&style.length_context(w)),
					b.resolve(&style.length_context(h)),
				),
			};
			(radius.w > 0.0 && radius.h > 0.0).then_some((
				Geometry::Radial { center: c, radius, repeating: g.repeating },
				&g.stops[..],
			))
		},
		Image::Conic(g) => Some((
			Geometry::Conic {
				center:    center(&g.position, w, h, style),
				angle:     g.from.to_radians(),
				repeating: g.repeating,
			},
			&g.stops,
		)),
		Image::None | Image::Url(_) | Image::Registered { .. } | Image::Paint { .. } => None,
	}
}

/// Resolves stop positions to offsets along a gradient of length `len`
/// (CSS Images 3 §3.4.3: missing ends are 0 / 1, positions never decrease,
/// missing runs spread evenly).
pub fn stops(list: &[ColorStop], len: f32, style: &ComputedStyle, out: &mut Vec<gfx::Stop>) {
	out.clear();
	let cx = style.length_context(len);
	let count = list.len();
	let mut offsets: SmallVec<[Option<f32>; 8]> = list
		.iter()
		.map(|s| {
			s.position
				.as_ref()
				.map(|p: &Length| if len > 0.0 { p.resolve(&cx) / len } else { 0.0 })
		})
		.collect();
	if count == 0 {
		return;
	}
	if offsets[0].is_none() {
		offsets[0] = Some(0.0);
	}
	if offsets[count - 1].is_none() {
		offsets[count - 1] = Some(1.0);
	}
	let mut max = f32::NEG_INFINITY;
	for o in offsets.iter_mut().flatten() {
		max = max.max(*o);
		*o = max;
	}
	let mut i = 0;
	while i < count {
		if offsets[i].is_some() {
			i += 1;
			continue;
		}
		let start = i - 1;
		let mut end = i;
		while offsets[end].is_none() {
			end += 1;
		}
		let (a, b) = (offsets[start].unwrap_or(0.0), offsets[end].unwrap_or(1.0));
		let span = (end - start) as f32;
		for (k, slot) in offsets.iter_mut().enumerate().take(end).skip(i) {
			*slot = Some(a + (b - a) * (k - start) as f32 / span);
		}
		i = end;
	}
	out.extend(
		list
			.iter()
			.zip(&offsets)
			.map(|(s, o)| gfx::Stop { offset: o.unwrap_or(0.0), color: s.color }),
	);
}

/// A gradient image (or a registered image function's paint) as a paint
/// over a `w`×`h` box (geometry relative to its top-left).
pub fn gradient_paint(image: &Image, w: f32, h: f32, style: &ComputedStyle) -> Option<gfx::Paint> {
	let interpolation = match image {
		Image::Registered { id, args } => {
			return super::functions::image(style, *id, args, gfx::Size::new(w, h));
		},
		Image::Linear(g) => g.interpolation,
		Image::Radial(g) => g.interpolation,
		Image::Conic(g) => g.interpolation,
		_ => return None,
	};
	let (geo, list) = geometry(image, w, h, style)?;
	let (shape, stop_base, repeating) = match geo {
		Geometry::Linear { start, end, len, repeating } => {
			(gfx::GradientGeometry::Linear { start, end }, len, repeating)
		},
		Geometry::Radial { center, radius, repeating } => {
			(gfx::GradientGeometry::Elliptical { center, radius: radius.into() }, radius.w, repeating)
		},
		Geometry::Conic { center, angle, repeating } => {
			(gfx::GradientGeometry::Conic { center, angle }, 1.0, repeating)
		},
	};
	let mut out = Vec::with_capacity(list.len());
	stops(list, stop_base, style, &mut out);
	let spread = if repeating {
		gfx::Spread::RepeatStops
	} else {
		gfx::Spread::Pad
	};
	let color_space = match interpolation {
		css::GradientInterpolation::Srgb => gfx::GradientColorSpace::Srgb,
		css::GradientInterpolation::LinearSrgb => gfx::GradientColorSpace::LinearSrgb,
	};
	Some(gfx::Paint::Gradient(
		gfx::Gradient::new(shape, out)
			.with_spread(spread)
			.with_interpolation(gfx::AlphaInterpolation::Premultiplied, color_space),
	))
}

/// A background layer's gradient paint as built last ([`layer_paint`]).
#[derive(Clone, Debug)]
pub(super) struct Gradient {
	/// The layer's index in `background-image`.
	layer: usize,
	/// The tile size it was built for.
	size:  gfx::Size,
	/// [`gradient_paint`] for that size (`None`: the layer paints nothing).
	paint: Option<gfx::Paint>,
}

/// A node's retained [`Gradient`]s, one per gradient layer painted.
pub(super) type Gradients = SmallVec<[Gradient; 1]>;

/// [`gradient_paint`] of `node`'s background layer `i` (`image`, of its
/// computed style `style`) over a `size` tile.
///
/// A CSS gradient's paint follows from the style and the tile size alone,
/// so it is retained per layer in the node's [`super::NodePaint`] and built
/// again only for another tile size. The entries belong to the style the
/// node's look was derived from, and [`super::look::refresh`] drops them
/// with it: they serve only while `style` is that one. Registered image
/// functions may read anything and are asked every time.
fn layer_paint(
	doc: &Document,
	node: NodeId,
	style: &ComputedStyle,
	i: usize,
	image: &Image,
	size: gfx::Size,
) -> Option<gfx::Paint> {
	let paint = &doc.node(node).paint;
	let retained = matches!(image, Image::Linear(_) | Image::Radial(_) | Image::Conic(_))
		&& paint
			.style
			.as_deref()
			.is_some_and(|held| ptr::eq(held, style));
	if !retained {
		return gradient_paint(image, size.w, size.h, style);
	}
	let mut gradients = paint.gradients.get_or_init(Box::default).borrow_mut();
	if let Some(built) = gradients.iter().find(|g| g.layer == i && g.size == size) {
		return built.paint.clone();
	}
	let built = gradient_paint(image, size.w, size.h, style);
	gradients.retain(|g| g.layer != i);
	gradients.push(Gradient { layer: i, size, paint: built.clone() });
	built
}

/// A gradient `mask-image` over a `w`×`h` box as a layer mask.
fn gradient_mask(image: &Image, w: f32, h: f32, style: &ComputedStyle) -> Option<gfx::Mask> {
	let (geo, list) = geometry(image, w, h, style)?;
	let mut out = Vec::with_capacity(list.len());
	let alpha = |out: &[gfx::Stop]| out.iter().map(|s| (s.offset, s.color.a())).collect();
	Some(match geo {
		Geometry::Linear { start, end, len, repeating } => {
			stops(list, len, style, &mut out);
			gfx::Mask::Linear {
				start: Vec2::from(start.to_array()),
				end: Vec2::from(end.to_array()),
				stops: alpha(&out),
				repeating,
			}
		},
		Geometry::Radial { center, radius, repeating } => {
			stops(list, radius.w, style, &mut out);
			gfx::Mask::Radial {
				center: Vec2::from(center.to_array()),
				radius: radius.into(),
				stops: alpha(&out),
				repeating,
			}
		},
		Geometry::Conic { center, angle, repeating } => {
			stops(list, 1.0, style, &mut out);
			gfx::Mask::Conic {
				center: Vec2::from(center.to_array()),
				angle,
				stops: alpha(&out),
				repeating,
			}
		},
	})
}

/// Layer `i` of a comma-separated keyword list property.
fn keyword_at(style: &ComputedStyle, p: Property, i: usize, default: Keyword) -> Keyword {
	match style.get(p) {
		Value::Keywords(list) if !list.is_empty() => list[i % list.len()],
		Value::Keyword(k) => *k,
		_ => default,
	}
}

/// The image layers of `p`.
fn images(style: &ComputedStyle, p: Property) -> &[Image] {
	match style.get(p) {
		Value::Images(list) => list,
		_ => &[],
	}
}

#[derive(Clone, Copy)]
enum Tiling {
	Background,
	Mask,
}

impl Tiling {
	const fn properties(self) -> [Property; 3] {
		match self {
			Self::Background => {
				[Property::BackgroundSize, Property::BackgroundPosition, Property::BackgroundRepeat]
			},
			Self::Mask => [Property::MaskSize, Property::MaskPosition, Property::MaskRepeat],
		}
	}
}

/// Tile size of a layer in positioning area `area`; `intrinsic` for images.
fn tile_size(
	size: &BgSize,
	area: &gfx::Rect,
	intrinsic: Option<gfx::Size>,
	style: &ComputedStyle,
) -> gfx::Size {
	let raw = raw_tile_size(size, area, intrinsic, style);
	gfx::Size::new(layout_unit(raw.w), layout_unit(raw.h))
}

/// Truncates to Blink's `LayoutUnit` (1/64 px, toward zero), which background
/// geometry (tile size, position offsets) is computed in: `11.42px` tiles are
/// `11.40625px` wide, and the drift adds up over a canvas of dots.
fn layout_unit(v: f32) -> f32 {
	(v * 64.0).trunc() / 64.0
}

/// [`tile_size`] before `LayoutUnit` quantization.
fn raw_tile_size(
	size: &BgSize,
	area: &gfx::Rect,
	intrinsic: Option<gfx::Size>,
	style: &ComputedStyle,
) -> gfx::Size {
	match (size, intrinsic) {
		(BgSize::Cover | BgSize::Contain, Some(i)) if i.w > 0.0 && i.h > 0.0 => {
			let (sx, sy) = (area.w / i.w, area.h / i.h);
			let s = if matches!(size, BgSize::Cover) {
				sx.max(sy)
			} else {
				sx.min(sy)
			};
			i * s
		},
		(BgSize::Cover | BgSize::Contain, _) => area.size(),
		(BgSize::Explicit(w, h), _) => {
			let w = w.as_ref().map(|l| l.resolve(&style.length_context(area.w)));
			let h = h.as_ref().map(|l| l.resolve(&style.length_context(area.h)));
			match (w, h, intrinsic) {
				(Some(w), Some(h), _) => gfx::Size::new(w, h),
				(Some(w), None, Some(i)) if i.w > 0.0 => gfx::Size::new(w, w * i.h / i.w),
				(None, Some(h), Some(i)) if i.h > 0.0 => gfx::Size::new(h * i.w / i.h, h),
				(None, None, Some(i)) => i,
				(w, h, _) => gfx::Size::new(w.unwrap_or(area.w), h.unwrap_or(area.h)),
			}
		},
	}
}

/// Tile top-left for `background-position` in `area`.
fn tile_origin(
	pos: &Position,
	area: &gfx::Rect,
	size: gfx::Size,
	style: &ComputedStyle,
) -> gfx::Vec2 {
	gfx::Vec2::new(
		area.x + layout_unit(pos.x.resolve(&style.length_context(area.w - size.w))),
		area.y + layout_unit(pos.y.resolve(&style.length_context(area.h - size.h))),
	)
}

/// Resolves image size, position and per-axis repeat (including round/space)
/// once for both box fills and background-clipped glyphs.
fn tile_layout(
	style: &ComputedStyle,
	tiling: Tiling,
	i: usize,
	area: &gfx::Rect,
	intrinsic: Option<gfx::Size>,
) -> Option<gfx::Tile> {
	let [size, position, repeat] = tiling.properties();
	let specified = match style.get(size) {
		Value::Sizes(list) if !list.is_empty() => &list[i % list.len()],
		_ => &BgSize::Explicit(None, None),
	};
	let pos = match style.get(position) {
		Value::Positions(list) if !list.is_empty() => &list[i % list.len()],
		Value::Position(pos) => pos,
		_ => &Position { x: Length::Percent(0.0), y: Length::Percent(0.0) },
	};
	let modes = match style.get(repeat) {
		Value::Repeats(list) if !list.is_empty() => list[i % list.len()],
		_ => BgRepeat { x: RepeatStyle::Repeat, y: RepeatStyle::Repeat },
	};
	let mut size = if matches!(tiling, Tiling::Mask)
		&& intrinsic.is_none()
		&& matches!(specified, BgSize::Explicit(None, None))
	{
		area.size()
	} else {
		tile_size(specified, area, intrinsic, style)
	};
	if !size.w.is_finite() || !size.h.is_finite() || size.w <= 0.0 || size.h <= 0.0 {
		return None;
	}
	let (mx, my) = (modes.x, modes.y);
	let original = size;
	if mx == RepeatStyle::Round && area.w > 0.0 {
		size.w = area.w / (area.w / size.w).round().max(1.0);
	}
	if my == RepeatStyle::Round && area.h > 0.0 {
		size.h = area.h / (area.h / size.h).round().max(1.0);
	}
	if intrinsic.is_some() {
		if mx == RepeatStyle::Round
			&& my != RepeatStyle::Round
			&& matches!(specified, BgSize::Explicit(_, None))
		{
			size.h = original.h * size.w / original.w;
		} else if my == RepeatStyle::Round
			&& mx != RepeatStyle::Round
			&& matches!(specified, BgSize::Explicit(None, _))
		{
			size.w = original.w * size.h / original.h;
		}
	}
	let mut origin = tile_origin(pos, area, size, style);
	let mut repeat = [mx != RepeatStyle::NoRepeat, my != RepeatStyle::NoRepeat];
	let mut spacing = [0.0; 2];
	if mx == RepeatStyle::Space {
		let count = (area.w / size.w).floor();
		if count >= 2.0 {
			spacing[0] = (area.w - count * size.w) / (count - 1.0);
			origin.x = area.x;
		} else {
			repeat[0] = false;
		}
	}
	if my == RepeatStyle::Space {
		let count = (area.h / size.h).floor();
		if count >= 2.0 {
			spacing[1] = (area.h - count * size.h) / (count - 1.0);
			origin.y = area.y;
		} else {
			repeat[1] = false;
		}
	}
	(size.w.is_finite() && size.h.is_finite() && size.w > 0.0 && size.h > 0.0 && origin.is_finite())
		.then_some(gfx::Tile { origin, size, repeat, spacing: Vec2::from(spacing) })
}

/// Paints `background-color` and every image layer not clipped to text of
/// `node` (styled `style`).
pub fn paint_background(e: &mut Emitter<'_>, node: NodeId, style: &ComputedStyle, g: &BoxGeom) {
	let list = images(style, Property::BackgroundImage);
	paint_color_with(e, style, g, 1.0, list.len().max(1) - 1);
	let mut reads = None;
	for (i, image) in list.iter().enumerate().rev() {
		if *image == Image::None {
			continue;
		}
		let clip = keyword_at(style, Property::BackgroundClip, i, Keyword::BorderBox);
		if clip == Keyword::Text {
			continue;
		}
		if let Image::Url(url) = image {
			reads
				.get_or_insert_with(FragmentReads::default)
				.url(e.doc, url);
		}
		paint_layer(e, node, style, g, i, image, clip);
	}
	if let Some(reads) = reads {
		e.doc
			.record_fragment_reads(node, FragmentUse::Background, reads);
	}
}

/// Paints the background color of `style` over `g`, clipped like the
/// bottom image layer, its alpha multiplied by `opacity` (an opacity folded
/// into it, see [`super::order::folds`]).
pub fn paint_color(e: &mut Emitter<'_>, style: &ComputedStyle, g: &BoxGeom, opacity: f32) {
	let color = style.color(Property::BackgroundColor).fade(opacity);
	if color.a() <= 0.0 {
		return;
	}
	let bottom = images(style, Property::BackgroundImage).len().max(1) - 1;
	paint_solid_color(e, style, g, color, bottom);
}

fn paint_color_with(
	e: &mut Emitter<'_>,
	style: &ComputedStyle,
	g: &BoxGeom,
	opacity: f32,
	bottom: usize,
) {
	let color = style.color(Property::BackgroundColor).fade(opacity);
	if color.a() <= 0.0 {
		return;
	}
	paint_solid_color(e, style, g, color, bottom);
}

fn paint_solid_color(
	e: &mut Emitter<'_>,
	style: &ComputedStyle,
	g: &BoxGeom,
	color: Rgba,
	bottom: usize,
) {
	let color_clip = keyword_at(style, Property::BackgroundClip, bottom, Keyword::BorderBox);
	if color_clip != Keyword::Text {
		let (r, radii) = clip_area(style, g, color_clip);
		e.scene.fill(r, radii, &gfx::Paint::Solid(color));
	}
}

/// The area a background layer clipped to `clip` paints, `g`'s
/// ([`BoxGeom::area`]) but under a border that hides its edge: in a rounded
/// box whose border sides are all present, opaque and solid or double (not
/// dotted or dashed), a `border-box` clip shrinks by half each side's width
/// (a sixth with a `double` side), as browsers avoid background bleed. The
/// box's antialiased outer edge then comes from the border alone; drawn
/// over a background reaching the same edge, it would cover that edge
/// twice and come out darker.
fn clip_area(style: &ComputedStyle, g: &BoxGeom, clip: Keyword) -> (gfx::Rect, gfx::Radii) {
	const SIDES: [(Property, Property); 4] = [
		(Property::BorderTopStyle, Property::BorderTopColor),
		(Property::BorderRightStyle, Property::BorderRightColor),
		(Property::BorderBottomStyle, Property::BorderBottomColor),
		(Property::BorderLeftStyle, Property::BorderLeftColor),
	];
	let area = g.area(clip);
	if clip != Keyword::BorderBox || g.radii.is_zero() {
		return area;
	}
	let widths = g.widths.to_array();
	let mut double = false;
	for (&(style_property, color), width) in SIDES.iter().zip(widths) {
		match style.keyword(style_property) {
			_ if width <= 0.0 || style.color(color).a() < 1.0 => return area,
			Some(Keyword::Double) => double = true,
			Some(Keyword::None | Keyword::Hidden | Keyword::Dotted | Keyword::Dashed) | None => {
				return area;
			},
			Some(_) => {},
		}
	}
	let inset = g.widths * if double { 1.0 / 6.0 } else { 0.5 };
	let rect = gfx::Rect::new(
		g.border.x + inset.left,
		g.border.y + inset.top,
		(g.border.w - inset.left - inset.right).max(0.0),
		(g.border.h - inset.top - inset.bottom).max(0.0),
	);
	(rect, g.radii.inset(inset))
}

/// Paints one background image layer.
fn paint_layer(
	e: &mut Emitter<'_>,
	node: NodeId,
	style: &ComputedStyle,
	g: &BoxGeom,
	i: usize,
	image: &Image,
	clip_kw: Keyword,
) {
	let (clip, clip_radii) = clip_area(style, g, clip_kw);
	if clip.is_empty() {
		return;
	}
	let (area, _) = g.area(keyword_at(style, Property::BackgroundOrigin, i, Keyword::PaddingBox));
	if let Image::Url(url) = image {
		let Some(image) = e.urls.get(url, None, e.fonts, e.gpu, e.renderer, e.frame) else {
			return;
		};
		let Some(tile) = tile_layout(style, Tiling::Background, i, &area, Some(image.size())) else {
			return;
		};
		paint_image_tiles(e, url, &image, &clip, &clip_radii, tile, super::image_sampling(style));
		return;
	}
	let Some(tile) = tile_layout(style, Tiling::Background, i, &area, None) else {
		return;
	};
	let at = tile.origin;
	let tile_rect = gfx::Rect::from_origin_size(at, tile.size);
	if let Image::Paint { source, args } = image {
		if let Some(paint) = super::functions::paint_source(*source) {
			e.scene.push_clip(clip, clip_radii);
			paint_source(e, node, style, g, tile_rect, paint, args);
			e.scene.pop_clip();
		}
		return;
	}
	let Some(paint) = layer_paint(e.doc, node, style, i, image, tile.size) else {
		return;
	};
	draw_tiled_paint(e.scene, clip, clip_radii, tile, paint);
}

fn draw_tiled_paint(
	scene: &mut gfx::Scene,
	clip: gfx::Rect,
	clip_radii: gfx::Radii,
	mut tile: gfx::Tile,
	mut paint: gfx::Paint,
) {
	let at = tile.origin;
	let tile_rect = gfx::Rect::from_origin_size(at, tile.size);
	let covers = tile_rect.x <= clip.x + 0.01
		&& tile_rect.y <= clip.y + 0.01
		&& tile_rect.right() >= clip.right() - 0.01
		&& tile_rect.bottom() >= clip.bottom() - 0.01;
	if covers {
		paint.translate(at.x - clip.x, at.y - clip.y);
		scene.fill(clip, clip_radii, &paint);
		return;
	}
	let mut rect = clip;
	if !tile.repeat[0] {
		rect.x = tile_rect.x;
		rect.w = tile_rect.w;
	}
	if !tile.repeat[1] {
		rect.y = tile_rect.y;
		rect.h = tile_rect.h;
	}
	let rect = rect.intersect(&clip);
	if rect.is_empty() {
		return;
	}
	tile.origin = at - rect.origin();
	paint.set_tile(tile);
	if rect == clip {
		scene.fill(rect, clip_radii, &paint);
	} else if clip_radii.is_zero() {
		scene.fill(rect, gfx::Radii::ZERO, &paint);
	} else {
		scene.push_clip(clip, clip_radii);
		scene.fill(rect, gfx::Radii::ZERO, &paint);
		scene.pop_clip();
	}
}

/// Runs paint source `paint` with `args` for `node`'s layer whose tile is
/// `tile` (one tile; the caller clips), noting the frames it asks for as a
/// painter's are.
fn paint_source(
	e: &mut Emitter<'_>,
	node: NodeId,
	style: &ComputedStyle,
	g: &BoxGeom,
	tile: gfx::Rect,
	paint: super::functions::PaintSource,
	args: &[Value],
) {
	let animate = Cell::new(false);
	let wake = Cell::new(None);
	let list = super::ListPaint::default();
	let mut cx = PaintCx {
		scene: &mut *e.scene,
		node,
		origin: g.border.origin(),
		content: super::geometry::PxRect::new(tile),
		geometry: g,
		style,
		scale: e.scale,
		raster_offset: e.offset,
		now: e.now,
		doc: e.doc,
		fonts: &mut *e.fonts,
		gpu: e.gpu,
		renderer: &mut *e.renderer,
		masks: &mut *e.masks,
		retained: &mut *e.retained,
		frame: e.frame,
		animate: &animate,
		wake: &wake,
		view: None,
		list: Some(&list),
		snap: e.snap,
	};
	paint(&mut cx, args);
	if list.image.get() {
		e.block_list();
	}
	let wake = wake.get();
	if animate.get() || wake.is_some_and(|at| at <= e.now) {
		e.timed.push(node);
		e.animating = true;
	} else if let Some(at) = wake {
		e.wakes.retain(|&(n, _)| n != node);
		e.wakes.push((node, at));
	}
}

/// Tiles a retained vector drawing or uploaded image over `clip`.
fn paint_image_tiles(
	e: &mut Emitter<'_>,
	url: &str,
	image: &super::url_image::UrlImage,
	clip: &gfx::Rect,
	radii: &gfx::Radii,
	tile: gfx::Tile,
	sampling: gfx::Sampling,
) {
	let gfx::Tile { origin, size, repeat, spacing } = tile;
	let positions = |start: f32, len: f32, gap: f32, lo: f32, hi: f32, repeat: bool| {
		let start = f64::from(start);
		let step = f64::from(len) + f64::from(gap);
		let lo = f64::from(lo);
		let hi = f64::from(hi);
		let (first, count) = if repeat {
			// The first tile can straddle the clip edge. Exclude ones
			// before the edge whose transparent `space` gap straddles it.
			let first = ((lo - start - f64::from(len)) / step).floor() + 1.0;
			let end = ((hi - start) / step).ceil();
			(first, (end - first).max(0.0) as usize)
		} else {
			(0.0, usize::from(start < hi && start + f64::from(len) > lo))
		};
		// Indexed placement avoids cumulative drift and still progresses
		// when the tile step is smaller than the precision at its origin.
		(0..count).map(move |i| ((first + i as f64) * step + start) as f32)
	};
	let xs = positions(origin.x, size.w, spacing.x, clip.x, clip.right(), repeat[0]);
	let ys = positions(origin.y, size.h, spacing.y, clip.y, clip.bottom(), repeat[1]);
	let count = xs.len().saturating_mul(ys.len());
	if count == 0 {
		return;
	}
	// Do not clip retained lists to the recording-time viewport: content
	// can scroll into view without rerecording them. A large repeat is one
	// drawable instead, and its visible area is chosen by the GPU planner.
	// Keep small SVG grids vector so their outlines stay exact.
	if count > 64 || repeat[0] && size.w * e.scale < 1.0 || repeat[1] && size.h * e.scale < 1.0 {
		use super::url_image::UrlImage;
		let lease = match image {
			UrlImage::Raster { image, .. } => image.clone(),
			UrlImage::Vector(_) => {
				let Some(lease) = e
					.urls
					.vector_tile(url, size, e.scale, e.fonts, e.gpu, e.renderer)
				else {
					return;
				};
				lease
			},
		};
		e.scene.retain_image(&lease);
		e.scene
			.tiled_image(*clip, *radii, lease.id(), tile, sampling);
		return;
	}
	e.scene.push_clip(*clip, *radii);
	for y in ys {
		for x in xs.clone() {
			image.draw(e.scene, gfx::Rect::new(x, y, size.w, size.h), sampling);
		}
	}
	e.scene.pop_clip();
}

/// The native decoration idiom: subtract a fully opaque content-box mask
/// by exclusion from a fully opaque border-box mask, over one background.
pub(super) fn gradient_ring(style: &ComputedStyle) -> bool {
	let [Image::Linear(inner), Image::Linear(outer)] = images(style, Property::MaskImage) else {
		return false;
	};
	let opaque = |stops: &[ColorStop]| !stops.is_empty() && stops.iter().all(|s| s.color.a() == 1.0);
	if !opaque(&inner.stops)
		|| !opaque(&outer.stops)
		|| keyword_at(style, Property::MaskComposite, 0, Keyword::Add) != Keyword::Exclude
		|| keyword_at(style, Property::MaskClip, 0, Keyword::BorderBox) != Keyword::ContentBox
		|| keyword_at(style, Property::MaskClip, 1, Keyword::BorderBox) != Keyword::BorderBox
		|| keyword_at(style, Property::MaskOrigin, 1, Keyword::BorderBox) == Keyword::ContentBox
		|| (0..2).any(|i| {
			keyword_at(style, Property::MaskMode, i, Keyword::MatchSource) == Keyword::Luminance
				|| !untiled(style, Tiling::Mask, i)
		}) {
		return false;
	}
	if !matches!(
		keyword_at(style, Property::BackgroundClip, 0, Keyword::BorderBox),
		Keyword::BorderBox | Keyword::PaddingBox
	) {
		return false;
	}
	match images(style, Property::BackgroundImage) {
		[] | [Image::None] => true,
		[Image::Linear(_) | Image::Radial(_) | Image::Conic(_)] => {
			style.color(Property::BackgroundColor).a() == 0.0
				&& keyword_at(style, Property::BackgroundOrigin, 0, Keyword::PaddingBox)
					!= Keyword::ContentBox
				&& untiled(style, Tiling::Background, 0)
		},
		_ => false,
	}
}

/// An intrinsic-size-free image occupies its whole positioning area when
/// sized `auto` and positioned with no absolute offset.
fn untiled(style: &ComputedStyle, tiling: Tiling, index: usize) -> bool {
	let [size, position, _] = tiling.properties();
	if let Value::Sizes(sizes) = style.get(size)
		&& !sizes.is_empty()
		&& !matches!(sizes[index % sizes.len()], BgSize::Explicit(None, None))
	{
		return false;
	}
	let pos = match style.get(position) {
		Value::Positions(list) if !list.is_empty() => &list[index % list.len()],
		Value::Position(pos) => pos,
		_ => return true,
	};
	let lengths = style.length_context(0.0);
	pos.x.resolve(&lengths) == 0.0 && pos.y.resolve(&lengths) == 0.0
}

/// A box without content or other decoration can draw the mask's surviving
/// background as one analytic rim. Nonuniform insets use the full mask.
pub(super) fn ring_width(doc: &Document, node: NodeId, look: super::look::Look) -> Option<f32> {
	if !look.gradient_ring() || node == doc.root() || node == doc.body() {
		return None;
	}
	let n = doc.node(node);
	let layout = &n.layout;
	let padding = layout.padding;
	(layout.has_box
		&& n.tag() != Some(crate::Tag::Svg)
		&& n.children.is_empty()
		&& n.painted.is_none()
		&& layout.inline.is_none()
		&& layout.anonymous.is_empty()
		&& layout.symbol.is_none()
		&& layout.border == gfx::Insets::ZERO
		&& padding.top == padding.right
		&& padding.top == padding.bottom
		&& padding.top == padding.left
		&& !crate::extension::affects_subtree(doc, node))
	.then_some(padding.top)
}

pub(super) fn paint_gradient_ring(
	e: &mut Emitter<'_>,
	node: NodeId,
	style: &ComputedStyle,
	g: &BoxGeom,
	width: f32,
) {
	if width <= 0.0 || g.border.is_empty() {
		return;
	}
	let paint = if let [image] = images(style, Property::BackgroundImage)
		&& *image != Image::None
	{
		layer_paint(e.doc, node, style, 0, image, g.border.size())
	} else {
		Some(gfx::Paint::Solid(style.color(Property::BackgroundColor)))
	};
	if let Some(paint) = paint {
		e.scene.ring(g.border, g.radii, width, &paint);
	}
}

/// Mask images that clip to the border box or an inset of it cannot expose
/// overflow; `no-clip` and SVG mask sources instead use the source's ink.
pub fn mask_clips_to_box(style: &ComputedStyle) -> bool {
	images(style, Property::MaskImage)
		.iter()
		.enumerate()
		.all(|(i, image)| {
			*image == Image::None
				|| (keyword_at(style, Property::MaskClip, i, Keyword::BorderBox) != Keyword::NoClip
					&& !matches!(image, Image::Url(url) if stencil_svg::units::parse_href_id(url).is_some()))
		})
}

/// A single SVG mask reference on an `<svg>` root uses SVG's content
/// coordinate system, and is drawn as part of the SVG scene.
pub(super) fn svg_content_mask(style: &ComputedStyle) -> bool {
	matches!(images(style, Property::MaskImage), [Image::Url(url)]
		if stencil_svg::units::parse_href_id(url).is_some())
}

/// A single full-box alpha gradient needs no intermediate mask surface.
pub fn layer_mask(style: &ComputedStyle, g: &BoxGeom) -> Option<gfx::Mask> {
	let [image @ (Image::Linear(_) | Image::Radial(_) | Image::Conic(_))] =
		images(style, Property::MaskImage)
	else {
		return None;
	};
	let border = &g.border;
	if (!g.radii.is_zero() && !style.is(Property::ClipPath, Keyword::None))
		|| keyword_at(style, Property::MaskMode, 0, Keyword::MatchSource) == Keyword::Luminance
		|| keyword_at(style, Property::MaskClip, 0, Keyword::BorderBox) != Keyword::BorderBox
		|| keyword_at(style, Property::MaskOrigin, 0, Keyword::BorderBox) != Keyword::BorderBox
	{
		return None;
	}
	let tile = tile_layout(style, Tiling::Mask, 0, border, None)?;
	// Tile layout quantizes explicit geometry; an exact full-box tile has
	// the same gradient geometry in the analytic composite.
	(tile.origin == border.origin() && tile.size == border.size())
		.then(|| gradient_mask(image, border.w, border.h, style))
		.flatten()
}

/// Applies the mask stack to content already drawn into its own group.
/// The bottom image starts the stack; each image above is the Porter–Duff
/// source and the already combined images below it are the destination.
///
/// An image that subtracts is painted before them, and a group of them is
/// then knocked out of it. Blending it as the source would take a shader
/// blend, whose pipeline a phone's driver compiles for seconds.
pub(super) fn apply_mask(e: &mut Emitter<'_>, node: NodeId, g: &BoxGeom, bounds: gfx::Rect) {
	use gfx::BlendMode;

	let reads = FragmentReads::default();
	let style = &*e.doc.node(node).style.computed;
	let layers = images(style, Property::MaskImage);
	let composite = |i| {
		if i + 1 == layers.len() {
			Keyword::Add
		} else {
			keyword_at(style, Property::MaskComposite, i, Keyword::Add)
		}
	};
	let subtracts = |&i: &usize| composite(i) == Keyword::Subtract;
	let mut footprint = None;
	e.scene.push_mask(bounds, BlendMode::DestinationIn, false);
	// Down the stack each image that subtracts, a group opened under it; back
	// up the others, each group closed where its image lies.
	let down = (0..layers.len()).filter(subtracts).map(|i| (i, true));
	let up = (0..layers.len()).rev().map(|i| (i, false));
	for (i, opens) in down.chain(up) {
		if !opens && subtracts(&i) {
			e.scene.pop_layer();
			continue;
		}
		let image = &layers[i];
		let mode = keyword_at(style, Property::MaskMode, i, Keyword::MatchSource);
		let blend = match composite(i) {
			Keyword::Intersect => BlendMode::DestinationIn,
			Keyword::Exclude => BlendMode::Xor,
			_ => BlendMode::Normal,
		};
		let fragment = match image {
			Image::Url(url) => stencil_svg::units::parse_href_id(url),
			_ => None,
		};
		let luminance = fragment.is_none() && mode == Keyword::Luminance;
		let group = blend != BlendMode::Normal || luminance;
		if group {
			e.scene.push_mask(bounds, blend, luminance);
		}
		if let Some(id) = fragment {
			let luminance = match mode {
				Keyword::Luminance => Some(true),
				Keyword::Alpha => Some(false),
				_ => None,
			};
			if let Some(mask) = super::svg::fragment_mask(e, node, id, g.border, luminance, &reads) {
				e.scene.append_cached(&mask);
			}
		} else if *image != Image::None {
			if let Image::Url(url) = image {
				reads.url(e.doc, url);
			}
			let clip = keyword_at(style, Property::MaskClip, i, Keyword::BorderBox);
			let area = if clip == Keyword::NoClip {
				// Ink bounds limit the raster, not mask coverage. A fractional
				// edge would dim the last texel once per intersecting layer.
				let rect = footprint.get_or_insert_with(|| {
					let phase = e.offset / e.scale;
					PxRect::<LocalPx>::new(bounds + phase)
						.cover(e.scale)
						.at_density(e.scale)
						.raw()
						- phase
				});
				(*rect, gfx::Radii::ZERO)
			} else {
				g.area(clip)
			};
			paint_mask_image(e, node, g, area, style, i, image);
		}
		if group {
			e.scene.pop_layer();
		}
		if opens {
			e.scene.push_mask(bounds, BlendMode::DestinationOut, false);
		}
	}
	e.scene.pop_layer();
	e.doc.record_fragment_reads(node, FragmentUse::Mask, reads);
}

fn paint_mask_image(
	e: &mut Emitter<'_>,
	node: NodeId,
	g: &BoxGeom,
	(clip, radii): (gfx::Rect, gfx::Radii),
	style: &ComputedStyle,
	i: usize,
	image: &Image,
) {
	if clip.is_empty() {
		return;
	}
	let (area, _) = g.area(keyword_at(style, Property::MaskOrigin, i, Keyword::BorderBox));
	if let Image::Url(url) = image {
		if let Some(image) = e.urls.get(url, None, e.fonts, e.gpu, e.renderer, e.frame)
			&& let Some(tile) = tile_layout(style, Tiling::Mask, i, &area, Some(image.size()))
		{
			paint_image_tiles(e, url, &image, &clip, &radii, tile, super::image_sampling(style));
		}
	} else if let Some(tile) = tile_layout(style, Tiling::Mask, i, &area, None) {
		if let Image::Paint { source, args } = image {
			if let Some(paint) = super::functions::paint_source(*source) {
				e.scene.push_clip(clip, radii);
				let rect = gfx::Rect::from_origin_size(tile.origin, tile.size);
				paint_source(e, node, style, g, rect, paint, args);
				e.scene.pop_clip();
			}
		} else if let Some(paint) = gradient_paint(image, tile.size.w, tile.size.h, style) {
			draw_tiled_paint(e.scene, clip, radii, tile, paint);
		}
	}
}

/// Whether any background layer of `style` clips to text (the only case
/// [`text_paint`] returns a paint).
pub fn clips_to_text(style: &ComputedStyle) -> bool {
	match style.get(Property::BackgroundClip) {
		Value::Keywords(list) => list.contains(&Keyword::Text),
		Value::Keyword(k) => *k == Keyword::Text,
		_ => false,
	}
}

/// The paint for glyphs of a box with `background-clip: text`, in the
/// current coordinate space; `None` when no layer clips to text.
pub fn text_paint(style: &ComputedStyle, g: &BoxGeom) -> Option<gfx::Paint> {
	let list = images(style, Property::BackgroundImage);
	for (i, image) in list.iter().enumerate() {
		if keyword_at(style, Property::BackgroundClip, i, Keyword::BorderBox) != Keyword::Text {
			continue;
		}
		let (area, _) = g.area(keyword_at(style, Property::BackgroundOrigin, i, Keyword::PaddingBox));
		let Some(tile) = tile_layout(style, Tiling::Background, i, &area, None) else {
			continue;
		};
		let Some(mut paint) = gradient_paint(image, tile.size.w, tile.size.h, style) else {
			continue;
		};
		paint.set_tile(tile);
		return Some(paint);
	}
	let bottom = list.len().max(1) - 1;
	(keyword_at(style, Property::BackgroundClip, bottom, Keyword::BorderBox) == Keyword::Text)
		.then(|| gfx::Paint::Solid(style.color(Property::BackgroundColor)))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse(src: &str) -> Image {
		let mut errors = Vec::new();
		let decls = css::parse_inline(&format!("background-image:{src}"), Some(&mut errors));
		assert!(errors.is_empty(), "{errors:?}");
		match &decls[0].value {
			css::DeclValue::Value(Value::Images(list)) => list[0].clone(),
			other => panic!("{other:?}"),
		}
	}

	#[test]
	fn dot_grid_radial_stops_resolve_against_the_tile_ray() {
		let style = ComputedStyle::initial();
		let image = parse("radial-gradient(circle,#000 0 1px,transparent 1.4px)");
		let Some(gfx::Paint::Gradient(g)) = gradient_paint(&image, 16.0, 16.0, &style) else {
			panic!("expected gradient");
		};
		let gfx::GradientGeometry::Elliptical { center, radius } = g.geometry() else {
			panic!("expected elliptical geometry");
		};
		let r = 8.0f32.hypot(8.0);
		assert_eq!(center, Vec2::new(8.0, 8.0));
		assert!((radius.x - r).abs() < 1e-4);
		let offsets: Vec<f32> = g.stops().iter().map(|s| s.offset).collect();
		assert!(
			(offsets[1] - 1.0 / r).abs() < 1e-4 && (offsets[2] - 1.4 / r).abs() < 1e-4,
			"{offsets:?}"
		);
	}

	#[test]
	fn tile_geometry_truncates_to_layout_units_like_blink() {
		let style = ComputedStyle::initial();
		let area = gfx::Rect::new(0.0, 0.0, 1400.0, 900.0);
		let size = BgSize::Explicit(Some(Length::Px(11.42)), Some(Length::Px(11.42)));
		let tile = tile_size(&size, &area, None, &style);
		assert_eq!(tile, gfx::Size::new(11.406_25, 11.406_25));
		let pos = Position { x: Length::Px(-418.1), y: Length::Px(7.99) };
		assert_eq!(tile_origin(&pos, &area, tile, &style), gfx::Vec2::new(-418.093_75, 7.984_375));
	}

	#[test]
	fn linear_angle_line_spans_the_box_corners() {
		let style = ComputedStyle::initial();
		let image = parse("linear-gradient(90deg,red,blue 25%,lime)");
		let Some(gfx::Paint::Gradient(g)) = gradient_paint(&image, 200.0, 50.0, &style) else {
			panic!("expected gradient");
		};
		let gfx::GradientGeometry::Linear { start, end } = g.geometry() else {
			panic!("expected linear geometry");
		};
		assert!(start.x.abs() < 1e-3 && (end.x - 200.0).abs() < 1e-3);
		let offsets: Vec<f32> = g.stops().iter().map(|s| s.offset).collect();
		assert_eq!(offsets, vec![0.0, 0.25, 1.0]);
	}
}
