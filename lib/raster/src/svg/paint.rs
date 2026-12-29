use stencil_color::Rgb8;
use stencil_svg::{self as svg, ColorInterpolation, Paint, PathNode};
use tiny_skia::{self as sk, Pixmap, Point, Shader, SpreadMode, Transform};

use super::{
	limits::{Scratch, layer},
	render_group,
};
use crate::{RenderError, transform};

enum Part<'a> {
	Fill(&'a svg::Fill),
	Stroke(&'a svg::Stroke),
}

pub(super) fn path(node: &PathNode, ts: Transform, target: &mut Pixmap) -> Result<(), RenderError> {
	let mut parts = [node.fill.as_ref().map(Part::Fill), node.stroke.as_ref().map(Part::Stroke)];
	if node.paint_order.stroke_first() {
		parts.reverse();
	}
	let Some(outline) = node.data.skia_outline() else {
		return Ok(());
	};
	for part in parts.into_iter().flatten() {
		let (source, opacity) = match part {
			Part::Fill(fill) => (&fill.paint, fill.opacity),
			Part::Stroke(stroke) => (&stroke.paint, stroke.opacity),
		};
		if opacity <= 0.0 {
			continue;
		}
		let tile;
		let mut paint = sk::Paint {
			anti_alias: node.rendering_mode == svg::ShapeRendering::GeometricPrecision,
			..Default::default()
		};
		paint.shader = match source {
			Paint::Color(c) => Shader::SolidColor(color(*c, opacity)),
			Paint::LinearGradient(g) => {
				paint.colorspace = colorspace(g.color_interpolation);
				let Some(shader) = sk::LinearGradient::new(
					Point::from_xy(g.x1, g.y1),
					Point::from_xy(g.x2, g.y2),
					stops(g, opacity)?,
					spread(g.spread_method),
					transform(g.transform),
				) else {
					continue;
				};
				shader
			},
			Paint::RadialGradient(g) => {
				paint.colorspace = colorspace(g.color_interpolation);
				let Some(shader) = sk::RadialGradient::new(
					Point::from_xy(g.fx, g.fy),
					g.fr,
					Point::from_xy(g.cx, g.cy),
					g.r,
					stops(g, opacity)?,
					spread(g.spread_method),
					transform(g.transform),
				) else {
					continue;
				};
				shader
			},
			Paint::Pattern(pattern) => {
				let map;
				(tile, map) = pattern_tile(pattern, ts)?;
				sk::Pattern::new(
					tile.image.as_ref(),
					SpreadMode::Repeat,
					sk::FilterQuality::Bicubic,
					opacity,
					map,
				)
			},
		};
		match part {
			Part::Fill(fill) => {
				let rule = match fill.rule {
					svg::FillRule::NonZero => sk::FillRule::Winding,
					svg::FillRule::EvenOdd => sk::FillRule::EvenOdd,
				};
				target.fill_path(&outline, &paint, rule, ts, None);
			},
			Part::Stroke(stroke) => {
				target.stroke_path(&outline, &paint, &stroke.style.skia_stroke(), ts, None);
			},
		}
	}
	Ok(())
}

fn color(c: svg::Color, opacity: f32) -> sk::Color {
	let [r, g, b] = c.resolve(Rgb8::BLACK).0;
	let mut color = sk::Color::from_rgba8(r, g, b, 255);
	color.set_alpha(opacity);
	color
}

fn stops(gradient: &svg::BaseGradient, opacity: f32) -> Result<Vec<sk::GradientStop>, RenderError> {
	let mut stops = Vec::new();
	stops
		.try_reserve_exact(gradient.stops.len() + 2)
		.map_err(|_| RenderError::Limit)?;
	stops.extend(
		gradient
			.stops
			.iter()
			.map(|stop| sk::GradientStop::new(stop.offset, color(stop.color, stop.opacity * opacity))),
	);
	Ok(stops)
}

fn spread(method: svg::SpreadMethod) -> SpreadMode {
	match method {
		svg::SpreadMethod::Pad => SpreadMode::Pad,
		svg::SpreadMethod::Reflect => SpreadMode::Reflect,
		svg::SpreadMethod::Repeat => SpreadMode::Repeat,
	}
}

fn colorspace(interpolation: ColorInterpolation) -> sk::ColorSpace {
	// The default pipeline interpolates the encoded byte values directly.
	match interpolation {
		ColorInterpolation::SRGB => sk::ColorSpace::Linear,
		ColorInterpolation::LinearRGB => sk::ColorSpace::FullSRGBGamma,
	}
}

fn pattern_tile(
	pattern: &svg::Pattern,
	ts: Transform,
) -> Result<(Scratch<Pixmap>, Transform), RenderError> {
	let rect = pattern.rect;
	let placement = transform(pattern.transform);
	let device = ts.pre_concat(placement);
	let width = (rect.w * device.sx.hypot(device.ky)).ceil().max(1.0) as u32;
	let height = (rect.h * device.kx.hypot(device.sy)).ceil().max(1.0) as u32;
	let mut tile = layer(width, height)?;
	// The resource root already maps its viewBox to origin-relative tile
	// units. Undo the rounded pixel scale when mapping texels into the path
	// so a fractional repeat period doesn't drift across the fill.
	let scale = Transform::from_scale(width as f32 / rect.w, height as f32 / rect.h);
	render_group(&pattern.root, scale, &mut tile.image)?;
	let map = placement
		.pre_translate(rect.x, rect.y)
		.pre_scale(rect.w / width as f32, rect.h / height as f32);
	Ok((tile, map))
}
