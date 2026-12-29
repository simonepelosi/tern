//! Headless painting of a resolved SVG scene into premultiplied RGBA pixels.

mod limits;
mod paint;
#[cfg(test)]
mod tests;

use stencil_color::{filter::SRGB_LUMINANCE, mul8, sampling::Sampling};
use stencil_math::Rect;
use stencil_svg::{
	self as svg, Group, ImageKind, ImageRendering, MaskType, Node, PreserveAspectRatio,
};
use tiny_skia::{self as sk, Pixmap, PixmapPaint, Transform};

use self::limits::{Scope, layer};
use crate::{RenderError, blend, filter, transform};

/// Paints `tree` over the existing contents of `target`. `ts` maps the SVG
/// viewport to target pixels. The caller chooses the viewport scale and crop.
///
/// # Errors
/// Returns [`RenderError::Limit`] for excessive nesting, expanded work, or
/// intermediate image sizes and on failure to allocate a layer.
pub fn render(tree: &svg::Tree, ts: Transform, target: &mut Pixmap) -> Result<(), RenderError> {
	limits::pixels(target.width(), target.height())?;
	render_group(&tree.root, ts, target)
}

pub(crate) fn render_group(
	group: &Group,
	ts: Transform,
	target: &mut Pixmap,
) -> Result<(), RenderError> {
	let _scope = Scope::enter(group.children.len())?;
	let ts = ts.pre_concat(transform(group.transform));
	if group.opacity == 0.0 || !ts.is_valid() {
		return Ok(());
	}
	if !group.is_isolated() {
		return children(group, ts, target);
	}

	// A filter can bring offscreen pixels back into view. Preserve its full
	// input region; for ordinary groups only paint the visible intersection.
	let Some(bounds) =
		layer_bounds(group.layer_bounding_box, ts, target, !group.filters.is_empty())?
	else {
		return Ok(());
	};
	let mut surface = layer(bounds.width(), bounds.height())?;
	let local = ts.post_translate(-(bounds.x() as f32), -(bounds.y() as f32));
	children(group, local, &mut surface.image)?;
	for effect in &group.filters {
		filter::apply(effect, local, &mut surface.image)?;
	}

	// The evaluator resolves clip geometry to opaque fills with clip-rule,
	// including flattened text. Union the siblings before intersecting clips.
	let mut clip = group.clip_path.as_deref();
	while let Some(path) = clip {
		let mut coverage = layer(bounds.width(), bounds.height())?;
		render_group(&path.root, local.pre_concat(transform(path.transform)), &mut coverage.image)?;
		apply_coverage(&coverage.image, MaskType::Alpha, &mut surface.image);
		clip = path.clip_path.as_deref();
	}
	let mut mask = group.mask.as_deref();
	while let Some(resource) = mask {
		let mut coverage = layer(bounds.width(), bounds.height())?;
		render_group(&resource.root, local, &mut coverage.image)?;
		clip_rect(resource.rect, local, &mut coverage.image)?;
		apply_coverage(&coverage.image, resource.kind, &mut surface.image);
		mask = resource.mask.as_deref();
	}
	target.draw_pixmap(
		bounds.x(),
		bounds.y(),
		surface.image.as_ref(),
		&PixmapPaint {
			opacity: group.opacity,
			blend_mode: blend(group.blend_mode),
			..Default::default()
		},
		Transform::identity(),
		None,
	);
	Ok(())
}

fn children(group: &Group, ts: Transform, target: &mut Pixmap) -> Result<(), RenderError> {
	for node in &group.children {
		match node {
			Node::Group(child) => render_group(child, ts, target)?,
			Node::Text(text) => render_group(&text.flattened, ts, target)?,
			Node::Path(path) if path.visible => paint::path(path, ts, target)?,
			// The evaluator has already fitted the image and wrapped `slice`
			// images in their viewport clip. Glyph crops are in local units.
			Node::Image(image) if image.visible => {
				draw_image(&image.kind, image.bounding_box, image.rendering_mode, ts, target)?;
			},
			_ => {},
		}
	}
	Ok(())
}

fn rect(r: Rect) -> Result<sk::Rect, RenderError> {
	sk::Rect::from_xywh(r.x, r.y, r.w, r.h).ok_or(RenderError::Limit)
}

fn layer_bounds(
	r: Rect,
	ts: Transform,
	target: &Pixmap,
	filtered: bool,
) -> Result<Option<sk::IntRect>, RenderError> {
	if r.is_empty() {
		return Ok(None);
	}
	let bounds = rect(r)?.transform(ts).ok_or(RenderError::Limit)?;
	let viewport = sk::Rect::from_xywh(0.0, 0.0, target.width() as f32, target.height() as f32)
		.ok_or(RenderError::Limit)?;
	let Some(visible) = bounds.intersect(&viewport) else {
		return Ok(None);
	};
	let region = if filtered { bounds } else { visible };
	region.round_out().map(Some).ok_or(RenderError::Limit)
}

fn clip_rect(r: Rect, ts: Transform, target: &mut Pixmap) -> Result<(), RenderError> {
	if r.is_empty() {
		target.fill(sk::Color::TRANSPARENT);
		return Ok(());
	}
	let region = rect(r)?;
	if ts.kx == 0.0
		&& ts.ky == 0.0
		&& let Some(bounds) = region.transform(ts)
		&& bounds.left() <= 0.0
		&& bounds.top() <= 0.0
		&& bounds.right() >= target.width() as f32
		&& bounds.bottom() >= target.height() as f32
	{
		return Ok(());
	}
	let mut mask = limits::mask(target)?;
	mask
		.image
		.fill_path(&sk::PathBuilder::from_rect(region), sk::FillRule::Winding, true, ts);
	target.apply_mask(&mask.image);
	Ok(())
}

fn apply_coverage(coverage: &Pixmap, kind: MaskType, target: &mut Pixmap) {
	let [wr, wg, wb] = SRGB_LUMINANCE;
	for (src, dest) in coverage
		.pixels()
		.iter()
		.zip(target.data_mut().chunks_exact_mut(4))
	{
		// The RGB channels already include the mask's opacity.
		let alpha = match kind {
			MaskType::Alpha => src.alpha(),
			MaskType::Luminance => {
				(wr * f32::from(src.red()) + wg * f32::from(src.green()) + wb * f32::from(src.blue()))
					.round() as u8
			},
		};
		for channel in dest {
			*channel = mul8(*channel, alpha);
		}
	}
}

/// Unlike scene images, `feImage` carries an unfitted primitive viewport.
/// The filter clips the result to that viewport after drawing.
pub(crate) fn render_image(
	image: &ImageKind,
	viewport: Rect,
	aspect: PreserveAspectRatio,
	rendering_mode: ImageRendering,
	ts: Transform,
	target: &mut Pixmap,
) -> Result<(), RenderError> {
	let source = match image {
		ImageKind::Svg(tree) => Rect::new(0.0, 0.0, tree.size.w, tree.size.h),
		ImageKind::Raster(raster) => {
			let [w, h] = raster.size();
			Rect::new(0.0, 0.0, w as f32, h as f32)
		},
	};
	let fit = svg::units::view_box_to_transform(source, aspect, viewport.size());
	draw_image(
		image,
		source.transform(&fit),
		rendering_mode,
		ts.pre_translate(viewport.x, viewport.y),
		target,
	)
}

fn draw_image(
	image: &ImageKind,
	bounds: Rect,
	rendering: ImageRendering,
	ts: Transform,
	target: &mut Pixmap,
) -> Result<(), RenderError> {
	let Some(visible) = layer_bounds(bounds, ts, target, false)? else {
		return Ok(());
	};
	match image {
		ImageKind::Svg(tree) => {
			// An image is an isolated document: neither its overflowing content
			// nor its internal blend modes may escape the image viewport.
			let mut surface = layer(visible.width(), visible.height())?;
			let local = ts.post_translate(-(visible.x() as f32), -(visible.y() as f32));
			let fit = local
				.pre_translate(bounds.x, bounds.y)
				.pre_scale(bounds.w / tree.size.w, bounds.h / tree.size.h);
			render_group(&tree.root, fit, &mut surface.image)?;
			clip_rect(bounds, local, &mut surface.image)?;
			target.draw_pixmap(
				visible.x(),
				visible.y(),
				surface.image.as_ref(),
				&PixmapPaint::default(),
				Transform::identity(),
				None,
			);
		},
		ImageKind::Raster(raster) => {
			let [width, height] = raster.size();
			limits::pixels(width, height)?;
			let Some(pixels) = raster.pixels() else {
				return Ok(());
			};
			let bounds = raster.glyph_crop().unwrap_or(bounds);
			if bounds.is_empty() {
				return Ok(());
			}
			let source = sk::PixmapRef::from_bytes(
				bytemuck::cast_slice(&pixels.data),
				pixels.width,
				pixels.height,
			)
			.ok_or(RenderError::Limit)?;
			let quality = match rendering.sampling() {
				Sampling::Nearest => sk::FilterQuality::Nearest,
				Sampling::Linear => sk::FilterQuality::Bilinear,
				Sampling::HighQuality => sk::FilterQuality::Bicubic,
			};
			let fit = ts
				.pre_translate(bounds.x, bounds.y)
				.pre_scale(bounds.w / pixels.width as f32, bounds.h / pixels.height as f32);
			target.draw_pixmap(
				0,
				0,
				source,
				&PixmapPaint { quality, ..Default::default() },
				fit,
				None,
			);
		},
	}
	Ok(())
}
