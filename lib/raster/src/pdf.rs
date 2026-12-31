//! CPU playback of Stencil's compiled PDF page operators.

mod paint;
mod text;

use std::{cell::Cell, mem, rc::Rc};

use stencil_color::Rgba;
use stencil_math::{Affine2, Rect, Vec2};
use stencil_path::{FillRule, StrokeStyle};
use stencil_pdf::{
	Annotation, Op, OperatorList, PdfBlendMode, PdfImage, PdfPage, PdfPaint, SoftMask,
	ViewportParams,
};
use tiny_skia::{
	BlendMode, Color, FilterQuality, IntSize, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint,
	PixmapRef, Transform,
};

use crate::{RenderError, RenderError::Limit, transform};

type Result<T = ()> = std::result::Result<T, RenderError>;

/// Scale the visible, rotated page to the destination and composite it on
/// white.
pub fn render(page: &PdfPage, target: &mut Pixmap) -> std::result::Result<(), RenderError> {
	let view = page.viewport(ViewportParams::default());
	render_area(page, Rect::new(0.0, 0.0, view.width, view.height), target)
}

/// Scale `area` of the visible, rotated page (points from its top left) to
/// the destination and composite it on white.
pub fn render_area(
	page: &PdfPage,
	area: Rect,
	target: &mut Pixmap,
) -> std::result::Result<(), RenderError> {
	let view = page.viewport(ViewportParams::default());
	let (w, h) = (target.width(), target.height());
	let scale = Vec2::new(w as f32 / area.w, h as f32 / area.h);
	let base =
		Affine2::from_scale(scale) * Affine2::from_translation(-area.origin()) * view.transform;
	if !base.is_finite() || !(scale.x > 0.0 && scale.y > 0.0) {
		return Err(Limit);
	}
	let (ops, _) = page.compile_uncached()?;
	let annotations = page.annotations()?;
	let mut painter =
		Painter { fonts: text::Fonts::default(), scratch: &Cell::new(192 << 20), work: 1 << 32 };
	// Masks and isolated groups have the dimensions of their current device.
	// Tile large outputs so each nested layer doesn't allocate another whole
	// page.
	const SIDE: u32 = 2048;
	if w <= SIDE && h <= SIDE {
		return painter.page(target, base, &ops, &annotations);
	}
	for y in (0..h).step_by(SIDE as usize) {
		for x in (0..w).step_by(SIDE as usize) {
			let mut tile = painter.pixmap((w - x).min(SIDE), (h - y).min(SIDE))?;
			let offset = Affine2::from_translation(-Vec2::new(x as f32, y as f32));
			painter.page(&mut tile.value, offset * base, &ops, &annotations)?;
			let stride = tile.value.width() as usize * 4;
			for (i, row) in tile.value.data().chunks_exact(stride).enumerate() {
				let start = ((y as usize + i) * w as usize + x as usize) * 4;
				target.data_mut()[start..start + stride].copy_from_slice(row);
			}
		}
	}
	Ok(())
}

/// Renders `area` of the visible, rotated page (points from its top left) as
/// a PNG `scale` pixels per point, less where that would pass `max` pixels a
/// side.
///
/// # Errors
/// As [`render_area`], and [`RenderError::Limit`] for an empty `area`.
pub fn area_png(
	page: &PdfPage,
	area: Rect,
	scale: f32,
	max: u32,
) -> std::result::Result<Vec<u8>, RenderError> {
	let scale = scale.min(max as f32 / area.w.max(area.h));
	let side = |points: f32| (points * scale).round() as u32;
	let mut target = Pixmap::new(side(area.w), side(area.h)).ok_or(Limit)?;
	render_area(page, area, &mut target)?;
	let mut png = Vec::new();
	// The page is opaque on its white paper: premultiplied is straight.
	stencil_image::encode_png(
		target.width(),
		target.height(),
		bytemuck::cast_slice(target.data()),
		&mut png,
	)
	.expect("a pixmap's own size, written to memory");
	Ok(png)
}

/// Charge live storage, not stack depth: saved states normally share their
/// masks.
struct Scratch<'a, T> {
	value:     T,
	remaining: &'a Cell<usize>,
	bytes:     usize,
}

impl<T> Drop for Scratch<'_, T> {
	fn drop(&mut self) {
		self.remaining.set(self.remaining.get() + self.bytes);
	}
}

struct Painter<'a> {
	fonts:   text::Fonts,
	scratch: &'a Cell<usize>,
	work:    u64,
}

#[derive(Clone)]
struct Ink {
	paint: PdfPaint,
	alpha: f32,
}

type Coverage<'a> = Rc<Scratch<'a, Mask>>;

#[derive(Clone)]
struct State<'a> {
	base:      Affine2,
	matrix:    Affine2,
	fill:      Ink,
	line:      Ink,
	stroke:    StrokeStyle,
	blend:     BlendMode,
	clip:      Option<Coverage<'a>>,
	soft:      Option<Coverage<'a>>,
	combined:  Option<Coverage<'a>>,
	uncolored: bool,
}

impl State<'_> {
	fn new(base: Affine2, tint: Option<Rgba>) -> Self {
		let ink = Ink { paint: PdfPaint::Solid(tint.unwrap_or(Rgba::BLACK)), alpha: 1.0 };
		Self {
			base,
			matrix: base,
			fill: ink.clone(),
			line: ink,
			stroke: StrokeStyle { miter_limit: 10.0, ..Default::default() },
			blend: BlendMode::SourceOver,
			clip: None,
			soft: None,
			combined: None,
			uncolored: tint.is_some(),
		}
	}

	fn mask(&self) -> Option<&Mask> {
		self
			.combined
			.as_ref()
			.or(self.soft.as_ref())
			.or(self.clip.as_ref())
			.map(|m| &m.value)
	}

	fn image_paint(&self) -> PixmapPaint {
		PixmapPaint { opacity: self.fill.alpha, blend_mode: self.blend, ..Default::default() }
	}
}

impl<'a> Painter<'a> {
	fn charge(&mut self, work: u64) -> Result {
		self.work = self.work.checked_sub(work).ok_or(Limit)?;
		Ok(())
	}

	fn buffer<T>(
		&mut self,
		width: u32,
		height: u32,
		channels: usize,
		wrap: impl FnOnce(Vec<u8>, IntSize) -> Option<T>,
	) -> Result<Scratch<'a, T>> {
		let size = IntSize::from_wh(width, height).ok_or(Limit)?;
		let pixels = u64::from(width) * u64::from(height);
		self.charge(pixels)?;
		let bytes = usize::try_from(pixels)
			.ok()
			.and_then(|n| n.checked_mul(channels))
			.ok_or(Limit)?;
		let remaining = self.scratch.get().checked_sub(bytes).ok_or(Limit)?;
		let mut data = Vec::new();
		data.try_reserve_exact(bytes).map_err(|_| Limit)?;
		data.resize(bytes, 0);
		let value = wrap(data, size).ok_or(Limit)?;
		self.scratch.set(remaining);
		Ok(Scratch { value, bytes, remaining: self.scratch })
	}

	fn pixmap(&mut self, width: u32, height: u32) -> Result<Scratch<'a, Pixmap>> {
		self.buffer(width, height, 4, Pixmap::from_vec)
	}

	fn mask(&mut self, target: &Pixmap) -> Result<Scratch<'a, Mask>> {
		self.buffer(target.width(), target.height(), 1, Mask::from_vec)
	}

	fn page(
		&mut self,
		target: &mut Pixmap,
		base: Affine2,
		ops: &OperatorList,
		annotations: &[Annotation],
	) -> Result {
		target.fill(Color::WHITE);
		self.run(target, ops, State::new(base, None), 0)?;
		for annotation in annotations.iter().filter(|a| !a.hidden) {
			if let Some(appearance) = &annotation.appearance {
				self.run(target, appearance, State::new(base, None), 0)?;
			} else {
				self.markup(target, base, annotation)?;
			}
		}
		Ok(())
	}

	fn run(
		&mut self,
		target: &mut Pixmap,
		ops: &OperatorList,
		mut state: State<'a>,
		depth: usize,
	) -> Result {
		if depth > 16 {
			return Err(Limit);
		}
		self.charge(1024 * ops.len() as u64)?;
		let mut stack = Vec::new();
		for op in &ops.ops {
			match op {
				Op::Save | Op::BeginGroup { .. } => {
					if stack.len() >= 256 {
						return Err(Limit);
					}
					let outer = state.clone();
					let mut layer = None;
					if let Op::BeginGroup { bbox, matrix, isolated, knockout } = op {
						state.matrix *= *matrix;
						if *isolated
							|| *knockout
							|| state.blend != BlendMode::SourceOver
							|| state.fill.alpha < 1.0
							|| state.soft.is_some()
						{
							let mut surface = self.pixmap(target.width(), target.height())?;
							mem::swap(target, &mut surface.value);
							layer = Some(surface);
							// Apply the outer clip and transparency exactly once at
							// group exit.
							state.clip = None;
							state.soft = None;
							state.combined = None;
							state.fill.alpha = 1.0;
							state.line.alpha = 1.0;
							state.blend = BlendMode::SourceOver;
						}
						if let Some(rect) = bbox {
							self.clip_rect(target, &mut state, *rect)?;
						}
					}
					stack.push((outer, layer));
				},
				Op::Restore | Op::EndGroup => {
					if let Some((outer, layer)) = stack.pop() {
						state = outer;
						composite(target, &state, layer);
					}
				},
				Op::Transform(m) => state.matrix *= *m,
				Op::SetLineWidth(w) => state.stroke.width = w.max(0.0),
				Op::SetLineCap(cap) => state.stroke.cap = *cap,
				Op::SetLineJoin(join) => state.stroke.join = *join,
				Op::SetMiterLimit(limit) => state.stroke.miter_limit = limit.max(1.0),
				Op::SetDash { array, phase } => {
					if array.len() > 4096 {
						return Err(Limit);
					}
					state.stroke.dash = match array.len() {
						0 => None,
						n if n % 2 == 0 => Some((array.clone(), *phase)),
						_ => Some((array.repeat(2).into(), *phase)),
					};
				},
				Op::SetFillAlpha(a) => state.fill.alpha = a.clamp(0.0, 1.0),
				Op::SetStrokeAlpha(a) => state.line.alpha = a.clamp(0.0, 1.0),
				Op::SetBlendMode(mode) => state.blend = blend(*mode),
				Op::SetSoftMask(mask) => {
					state.soft = mask
						.as_deref()
						.map(|m| self.soft_mask(target, state.matrix, m, depth))
						.transpose()?;
					self.combine(target, &mut state)?;
				},
				Op::SetFillPaint(p) | Op::SetStrokePaint(p) => {
					if !state.uncolored {
						if matches!(op, Op::SetFillPaint(_)) {
							state.fill.paint = p.clone();
						} else {
							state.line.paint = p.clone();
						}
					}
				},
				Op::ClipPath { path, rule } => {
					self.segments(path.segs().len())?;
					self.clip(target, &mut state, path.skia_outline().as_ref(), *rule)?;
				},
				Op::DrawPath { path, fill, stroke } => {
					self.segments(path.segs().len())?;
					if let Some(outline) = path.skia_outline() {
						self.path(target, &state, &outline, *fill, *stroke, depth)?;
					}
				},
				Op::Shading(shading) => {
					if state.fill.alpha > 0.0 {
						let surface = self.shade(target, shading, state.matrix, false)?;
						target.draw_pixmap(
							0,
							0,
							surface.value.as_ref(),
							&state.image_paint(),
							Transform::identity(),
							state.mask(),
						);
					}
				},
				Op::Image(image) => self.image(target, &state, image, depth)?,
				Op::ShowGlyphs { glyphs, mode } => {
					self.text(target, &mut state, glyphs, *mode, depth)?
				},
				Op::BeginMarkedContent(_) | Op::EndMarkedContent => {},
			}
		}
		for (outer, layer) in stack.into_iter().rev() {
			composite(target, &outer, layer);
		}
		Ok(())
	}

	fn segments(&mut self, count: usize) -> Result {
		if count > 500_000 {
			return Err(Limit);
		}
		self.charge(count as u64 * 64)
	}

	fn combine(&mut self, target: &Pixmap, state: &mut State<'a>) -> Result {
		state.combined = None;
		if let (Some(clip), Some(soft)) = (&state.clip, &state.soft) {
			let mut combined = self.mask(target)?;
			combined.value.data_mut().copy_from_slice(clip.value.data());
			intersect(&mut combined.value, &soft.value);
			state.combined = Some(Rc::new(combined));
		}
		Ok(())
	}

	fn clip_rect(&mut self, target: &Pixmap, state: &mut State<'a>, bbox: Rect) -> Result {
		let rect =
			tiny_skia::Rect::from_xywh(bbox.x, bbox.y, bbox.w, bbox.h).map(PathBuilder::from_rect);
		self.clip(target, state, rect.as_ref(), FillRule::NonZero)
	}

	fn clip(
		&mut self,
		target: &Pixmap,
		state: &mut State<'a>,
		path: Option<&Path>,
		rule: FillRule,
	) -> Result {
		let mut mask = self.mask(target)?;
		if let Some(path) = path {
			mask
				.value
				.fill_path(path, winding(rule), true, transform(state.matrix));
			if let Some(prev) = &state.clip {
				intersect(&mut mask.value, &prev.value);
			}
		}
		state.clip = Some(Rc::new(mask));
		self.combine(target, state)
	}

	fn soft_mask(
		&mut self,
		target: &Pixmap,
		matrix: Affine2,
		mask: &SoftMask,
		depth: usize,
	) -> Result<Coverage<'a>> {
		let mut group = self.pixmap(target.width(), target.height())?;
		let mut state = State::new(matrix, None);
		if !mask.bbox.is_empty() {
			self.clip_rect(target, &mut state, mask.bbox)?;
		}
		if mask.luminosity
			&& let Some(backdrop) = mask.backdrop
		{
			group.value.fill(color(backdrop));
		}
		self.run(&mut group.value, &mask.ops, state, depth + 1)?;
		let mut alpha = self.mask(target)?;
		for (a, pixel) in alpha.value.data_mut().iter_mut().zip(group.value.pixels()) {
			*a = if mask.luminosity {
				// RGB is already premultiplied; transparency contributes black.
				((77 * u16::from(pixel.red())
					+ 151 * u16::from(pixel.green())
					+ 28 * u16::from(pixel.blue())
					+ 128)
					>> 8) as u8
			} else {
				pixel.alpha()
			};
		}
		Ok(Rc::new(alpha))
	}

	fn path(
		&mut self,
		target: &mut Pixmap,
		state: &State<'a>,
		path: &Path,
		fill: Option<FillRule>,
		stroke: bool,
		depth: usize,
	) -> Result {
		if !state.matrix.inverse().is_finite() {
			return Ok(());
		}
		let b = path.bounds();
		let mut bounds = Rect::new(b.x(), b.y(), b.width(), b.height());
		if stroke {
			bounds = bounds.outset(state.stroke.width * state.stroke.miter_limit * 0.5);
		}
		let visible = bounds
			.transform(&state.matrix)
			.outset(1.0)
			.intersect(&device(target));
		if visible.is_empty() {
			return Ok(());
		}
		self.charge((visible.w.ceil() * visible.h.ceil()) as u64)?;
		let matrix = transform(state.matrix);
		if let Some(rule) = fill
			&& state.fill.alpha > 0.0
		{
			let source = self.source(target, state, &state.fill, depth)?;
			let paint =
				Paint { shader: source.shader(), blend_mode: state.blend, ..Default::default() };
			target.fill_path(path, &paint, winding(rule), matrix, state.mask());
		}
		if stroke && state.line.alpha > 0.0 {
			let source = self.source(target, state, &state.line, depth)?;
			let paint =
				Paint { shader: source.shader(), blend_mode: state.blend, ..Default::default() };
			target.stroke_path(path, &paint, &state.stroke.skia_stroke(), matrix, state.mask());
		}
		Ok(())
	}

	fn image(
		&mut self,
		target: &mut Pixmap,
		state: &State<'a>,
		image: &PdfImage,
		depth: usize,
	) -> Result {
		let unit = Rect::new(0.0, 0.0, 1.0, 1.0);
		let bounds = unit.transform(&state.matrix).intersect(&device(target));
		if state.fill.alpha <= 0.0 || bounds.is_empty() || image.width == 0 || image.height == 0 {
			return Ok(());
		}
		let w = image.width as f32;
		let h = image.height as f32;
		// PDF's image origin is the upper left of a y-up unit square.
		let matrix =
			state.matrix * Affine2::from_cols_array(&[1.0 / w, 0.0, 0.0, -1.0 / h, 0.0, 1.0]);
		let inv = matrix.inverse();
		if !inv.is_finite() {
			return Ok(());
		}
		self.charge((bounds.w.ceil() * bounds.h.ceil()) as u64)?;
		if !image.is_mask {
			let pixels =
				PixmapRef::from_bytes(&image.pixels, image.width, image.height).ok_or(Limit)?;
			let mut paint = state.image_paint();
			if image.interpolate || (image.width >= 64 && image.height >= 64) {
				paint.quality = FilterQuality::Bilinear;
			}
			target.draw_pixmap(0, 0, pixels, &paint, transform(matrix), state.mask());
			return Ok(());
		}
		// Resample A8 directly into device coverage. Expanding the original
		// stencil to RGBA can dwarf the requested output by orders of magnitude.
		let mut coverage = self.mask(target)?;
		let stride = target.width() as usize;
		for y in
			bounds.y.floor() as usize..(bounds.bottom().ceil() as usize).min(target.height() as usize)
		{
			for x in bounds.x.floor() as usize..(bounds.right().ceil() as usize).min(stride) {
				let p = inv.transform_point2(Vec2::new(x as f32 + 0.5, y as f32 + 0.5));
				if p.x >= 0.0 && p.x < w && p.y >= 0.0 && p.y < h {
					coverage.value.data_mut()[y * stride + x] = sample_stencil(image, p);
				}
			}
		}
		if let Some(mask) = state.mask() {
			intersect(&mut coverage.value, mask);
		}
		let source = self.source(target, state, &state.fill, depth)?;
		let paint = Paint { shader: source.shader(), blend_mode: state.blend, ..Default::default() };
		let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap();
		target.fill_rect(rect, &paint, transform(state.matrix), Some(&coverage.value));
		Ok(())
	}
}

fn sample_stencil(image: &PdfImage, p: Vec2) -> u8 {
	let at = |x: u32, y: u32| {
		image.pixels[(y.min(image.height - 1) * image.width + x.min(image.width - 1)) as usize]
	};
	if !image.interpolate {
		return at(p.x as u32, p.y as u32);
	}
	let p = (p - Vec2::splat(0.5)).max(Vec2::ZERO);
	let (x, y) = (p.x as u32, p.y as u32);
	let row = |j| f32::from(at(x, j)) * (1.0 - p.x.fract()) + f32::from(at(x + 1, j)) * p.x.fract();
	(row(y) * (1.0 - p.y.fract()) + row(y + 1) * p.y.fract()).round() as u8
}

fn device(target: &Pixmap) -> Rect {
	Rect::new(0.0, 0.0, target.width() as f32, target.height() as f32)
}

fn composite(target: &mut Pixmap, outer: &State<'_>, layer: Option<Scratch<'_, Pixmap>>) {
	if let Some(mut layer) = layer {
		mem::swap(&mut layer.value, target);
		target.draw_pixmap(
			0,
			0,
			layer.value.as_ref(),
			&outer.image_paint(),
			Transform::identity(),
			outer.mask(),
		);
	}
}

fn intersect(mask: &mut Mask, other: &Mask) {
	for (a, b) in mask.data_mut().iter_mut().zip(other.data()) {
		*a = ((u16::from(*a) * u16::from(*b) + 127) / 255) as u8;
	}
}

fn winding(rule: FillRule) -> tiny_skia::FillRule {
	match rule {
		FillRule::NonZero => tiny_skia::FillRule::Winding,
		FillRule::EvenOdd => tiny_skia::FillRule::EvenOdd,
	}
}

fn color(rgba: Rgba) -> Color {
	let [r, g, b, a] = rgba.to_rgba8().0;
	Color::from_rgba8(r, g, b, a)
}

fn blend(mode: PdfBlendMode) -> BlendMode {
	match mode {
		PdfBlendMode::Normal => BlendMode::SourceOver,
		PdfBlendMode::Multiply => BlendMode::Multiply,
		PdfBlendMode::Screen => BlendMode::Screen,
		PdfBlendMode::Overlay => BlendMode::Overlay,
		PdfBlendMode::Darken => BlendMode::Darken,
		PdfBlendMode::Lighten => BlendMode::Lighten,
		PdfBlendMode::ColorDodge => BlendMode::ColorDodge,
		PdfBlendMode::ColorBurn => BlendMode::ColorBurn,
		PdfBlendMode::HardLight => BlendMode::HardLight,
		PdfBlendMode::SoftLight => BlendMode::SoftLight,
		PdfBlendMode::Difference => BlendMode::Difference,
		PdfBlendMode::Exclusion => BlendMode::Exclusion,
		PdfBlendMode::Hue => BlendMode::Hue,
		PdfBlendMode::Saturation => BlendMode::Saturation,
		PdfBlendMode::Color => BlendMode::Color,
		PdfBlendMode::Luminosity => BlendMode::Luminosity,
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use stencil_pdf::{PageViewport, Shading, ShadingKind};

	use super::*;

	fn paint(ops: Vec<Op>) -> Pixmap {
		let mut dest = Pixmap::new(8, 8).unwrap();
		let view = PageViewport::new(Rect::new(0.0, 0.0, 8.0, 8.0), 0, ViewportParams::default());
		let mut painter =
			Painter { fonts: text::Fonts::default(), scratch: &Cell::new(4096), work: 1 << 20 };
		painter
			.page(&mut dest, view.transform, &OperatorList { ops }, &[])
			.unwrap();
		dest
	}

	fn rect(x: f32, w: f32) -> Op {
		Op::DrawPath {
			path:   stencil_path::PathBuilder::from_rect(Rect::new(x, 0.0, w, 8.0)).unwrap(),
			fill:   Some(FillRule::NonZero),
			stroke: false,
		}
	}

	#[test]
	fn masked_group_applies_opacity_once_including_overlaps() {
		let mask = SoftMask {
			luminosity: false,
			bbox:       Rect::new(0.0, 0.0, 8.0, 8.0),
			backdrop:   None,
			ops:        Arc::new(OperatorList { ops: vec![rect(1.0, 6.0)] }),
		};
		let image = paint(vec![
			Op::SetSoftMask(Some(Arc::new(mask))),
			Op::SetFillAlpha(0.5),
			Op::BeginGroup {
				bbox:     None,
				matrix:   Affine2::IDENTITY,
				isolated: true,
				knockout: false,
			},
			rect(0.0, 5.0),
			rect(3.0, 5.0),
			Op::EndGroup,
		]);
		assert_eq!(image.pixel(0, 4).unwrap().red(), 255);
		assert!((126..=129).contains(&image.pixel(2, 4).unwrap().red()));
		assert_eq!(image.pixel(2, 4), image.pixel(4, 4));
	}

	#[test]
	fn an_area_of_a_rotated_page_is_what_shows_there_within_the_size_limit() {
		// A 40 × 20 page turned clockwise shows as 20 × 40: its left half,
		// painted red, is the top.
		let content = "1 0 0 rg 0 0 20 20 re f";
		let objects = [
			"<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
			"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
			"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 20] /Rotate 90 /Contents 4 0 R >>"
				.to_owned(),
			format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
		];
		let mut file = String::from("%PDF-1.4\n");
		let mut table = String::from("0000000000 65535 f \n");
		for (i, object) in objects.iter().enumerate() {
			table.push_str(&format!("{:010} 00000 n \n", file.len()));
			file.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
		}
		let at = file.len();
		file.push_str(&format!(
			"xref\n0 5\n{table}trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n"
		));
		let doc =
			stencil_pdf::get_document(file.into_bytes(), stencil_pdf::DocumentOptions::default())
				.unwrap();
		let page = doc.page(0).unwrap();
		let png = |area, max| {
			let png = area_png(&page, area, 2.0, max).unwrap();
			Pixmap::decode_png(&png).unwrap()
		};
		// Across the edge between the halves.
		let image = png(Rect::new(5.0, 15.0, 10.0, 10.0), 100);
		assert_eq!((image.width(), image.height()), (20, 20));
		let green = |x, y| image.pixel(x, y).unwrap().green();
		assert_eq!((green(10, 2), green(10, 17)), (0, 255));
		let small = png(Rect::new(0.0, 0.0, 20.0, 40.0), 10);
		assert_eq!((small.width(), small.height()), (5, 10));
		assert!(area_png(&page, Rect::ZERO, 2.0, 100).is_err());
	}

	#[test]
	fn stencil_tints_top_row_with_nonextended_gradient() {
		let paint_source = Shading {
			kind:       ShadingKind::Axial {
				coords: [2.0, 0.0, 6.0, 0.0],
				domain: [0.0, 1.0],
				extend: [false, false],
				stops:  vec![(0.0, Rgba::BLACK), (1.0, Rgba::WHITE)],
			},
			matrix:     Affine2::IDENTITY,
			bbox:       None,
			background: None,
			antialias:  false,
		};
		let stencil = PdfImage {
			width:       1,
			height:      2,
			pixels:      Arc::from([255, 0]),
			interpolate: false,
			is_mask:     true,
		};
		let image = paint(vec![
			Op::SetFillPaint(PdfPaint::Shading(Arc::new(paint_source))),
			Op::Transform(Affine2::from_scale(Vec2::splat(8.0))),
			Op::Image(Arc::new(stencil)),
		]);
		assert_eq!(image.pixel(0, 1).unwrap().red(), 255);
		assert!((30..=34).contains(&image.pixel(2, 1).unwrap().red()));
		assert_eq!(image.pixel(2, 6).unwrap().red(), 255);
	}
}
