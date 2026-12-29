use std::collections::HashMap;

use stencil_color::Rgba;
use stencil_math::{Affine2, Vec2};
use stencil_path::{FillRule, LineCap, LineJoin, Path, PathBuilder, Seg};
use stencil_pdf::{
	Annotation, AnnotationType, FallbackFamily, FallbackFont, PdfPaint, PositionedGlyph,
	TextRenderingMode,
};
use stencil_text::{Family, FontSystem, TextStyle};
use tiny_skia::{BlendMode, Pixmap};

use super::{Limit, Painter, Result, State};

/// Initialize the system only for pages that actually require substitution.
#[derive(Default)]
pub(super) struct Fonts {
	system:   Option<FontSystem>,
	outlines: HashMap<(FallbackFont, char), Option<Path>>,
}

impl Fonts {
	fn substitute(&mut self, hint: FallbackFont, text: &str) -> Option<Path> {
		let mut chars = text.chars();
		let first = chars.next()?;
		let single = chars.next().is_none();
		if single {
			if first.is_whitespace() {
				return None;
			}
			if let Some(path) = self.outlines.get(&(hint, first)) {
				return path.clone();
			}
		}
		let fonts = self.system.get_or_insert_with(crate::fonts);
		let families: &[&str] = match hint.family {
			FallbackFamily::Sans => &["Helvetica", "Arial", "Liberation Sans", "sans-serif"],
			FallbackFamily::Serif => &["Times New Roman", "Times", "Liberation Serif", "serif"],
			FallbackFamily::Mono => &["Courier New", "Courier", "Liberation Mono", "monospace"],
			FallbackFamily::Symbol => &["Symbol", "Apple Symbols", "sans-serif"],
			FallbackFamily::Dingbats => &["Zapf Dingbats", "Apple Symbols", "sans-serif"],
		};
		let families = families
			.iter()
			.copied()
			.chain(["Geist"])
			.map(Family::from_name)
			.collect();
		// Shape at a large reference size to keep subpixel positions, then
		// return the same y-up, one-em outlines as embedded PDF fonts.
		const EM: f32 = 1000.0;
		let style = TextStyle {
			size: EM,
			weight: if hint.bold { 700.0 } else { 400.0 },
			italic: hint.italic,
			disable_optical_sizing: true,
			..TextStyle::with_families(families)
		};
		let mut glyphs = Vec::new();
		fonts.shape_vector_line(
			text,
			&[(0..text.len(), style)],
			false,
			false,
			|_, face, _, glyph| {
				glyphs.push((face, glyph));
			},
		);
		let mut path = PathBuilder::new();
		let mut pen = 0.0;
		for (face, glyph) in glyphs {
			let placement = Affine2::from_cols_array(&[
				1.0,
				0.0,
				0.0,
				-1.0,
				(pen + glyph.x_offset) / EM,
				-glyph.y_offset / EM,
			]);
			fonts.outline_glyph(face, glyph.glyph, 1.0, placement, &mut path);
			pen += glyph.advance;
		}
		let outline = path.finish();
		if single && self.outlines.len() < 4096 {
			self.outlines.insert((hint, first), outline.clone());
		}
		outline
	}
}

impl<'a> Painter<'a> {
	pub(super) fn text(
		&mut self,
		target: &mut Pixmap,
		state: &mut State<'a>,
		glyphs: &[PositionedGlyph],
		mode: TextRenderingMode,
		depth: usize,
	) -> Result {
		if mode == TextRenderingMode::Invisible || glyphs.is_empty() {
			return Ok(());
		}
		self.charge(glyphs.len() as u64 * 1024)?;
		// The text matrix applies to glyph geometry but not stroke width.
		// Assemble in current user space before stroking or clipping the run.
		let mut run = tiny_skia::PathBuilder::new();
		let mut segments = 0;
		for glyph in glyphs {
			if let Some(ops) = &glyph.type3_ops {
				let mut local = state.clone();
				local.matrix *= glyph.transform;
				self.run(target, ops, local, depth + 1)?;
				continue;
			}
			let substitute;
			let path = if let Some(path) = &glyph.outline {
				path
			} else {
				if glyph.unicode.len() > 4096 {
					return Err(Limit);
				}
				substitute = self.fonts.substitute(glyph.fallback, &glyph.unicode);
				let Some(path) = &substitute else { continue };
				path
			};
			segments += path.segs().len();
			if segments > 500_000 {
				return Err(Limit);
			}
			self.segments(path.segs().len())?;
			let point = |p| glyph.transform.transform_point2(p);
			for &segment in path.segs() {
				match segment {
					Seg::Move(p) => {
						let p = point(p);
						run.move_to(p.x, p.y);
					},
					Seg::Line(p) => {
						let p = point(p);
						run.line_to(p.x, p.y);
					},
					Seg::Quad(c, p) => {
						let [c, p] = [c, p].map(point);
						run.quad_to(c.x, c.y, p.x, p.y);
					},
					Seg::Cubic(a, b, p) => {
						let [a, b, p] = [a, b, p].map(point);
						run.cubic_to(a.x, a.y, b.x, b.y, p.x, p.y);
					},
					Seg::Close => run.close(),
				}
			}
		}
		let run = run.finish();
		if let Some(path) = &run
			&& (mode.fills() || mode.strokes())
		{
			self.path(
				target,
				state,
				path,
				mode.fills().then_some(FillRule::NonZero),
				mode.strokes(),
				depth,
			)?;
		}
		if mode.clips() {
			self.clip(target, state, run.as_ref(), FillRule::NonZero)?;
		}
		Ok(())
	}

	/// Synthesize text markup only when a visible annotation has no appearance
	/// stream.
	pub(super) fn markup(
		&mut self,
		target: &mut Pixmap,
		base: Affine2,
		annotation: &Annotation,
	) -> Result {
		use AnnotationType::{Highlight, Squiggly, StrikeOut, Underline};
		let default = match annotation.subtype {
			Highlight => Rgba::new(1.0, 0.92, 0.25, 1.0),
			Underline | Squiggly => Rgba::new(0.15, 0.65, 0.25, 1.0),
			StrikeOut => Rgba::new(0.9, 0.2, 0.2, 1.0),
			_ => return Ok(()),
		};
		let mut state = State::new(base, None);
		let color = annotation.color.unwrap_or(default);
		let highlight = annotation.subtype == Highlight;
		if highlight {
			state.fill.paint = PdfPaint::Solid(color.fade(0.35));
			state.blend = BlendMode::Multiply;
		} else {
			state.line.paint = PdfPaint::Solid(color.fade(0.85));
			state.stroke.cap = LineCap::Round;
			state.stroke.join = LineJoin::Round;
		}
		let r = annotation.rect;
		let rect = [r.x, r.bottom(), r.right(), r.bottom(), r.x, r.y, r.right(), r.y];
		let quads = if annotation.quad_points.is_empty() {
			std::slice::from_ref(&rect)
		} else {
			&annotation.quad_points
		};
		self.charge(quads.len() as u64 * 1024)?;
		for &[x0, y0, x1, y1, x2, y2, x3, y3] in quads {
			let (tl, tr) = (Vec2::new(x0, y0), Vec2::new(x1, y1));
			let (mut bl, mut br) = (Vec2::new(x2, y2), Vec2::new(x3, y3));
			if (tr - tl).dot(br - bl) < 0.0 {
				std::mem::swap(&mut bl, &mut br);
			}
			let mut builder = tiny_skia::PathBuilder::new();
			if highlight {
				builder.move_to(tl.x, tl.y);
				builder.line_to(tr.x, tr.y);
				builder.line_to(br.x, br.y);
				builder.line_to(bl.x, bl.y);
				builder.close();
			} else {
				let height = (tl - bl).length().max((tr - br).length());
				state.stroke.width = (height * 0.07).clamp(0.75, 2.0);
				let level = if annotation.subtype == StrikeOut {
					0.45
				} else {
					0.08
				};
				let start = bl.lerp(tl, level);
				let end = br.lerp(tr, level);
				builder.move_to(start.x, start.y);
				if annotation.subtype == Squiggly {
					let count = (((end - start).length() / (height * 0.18).clamp(2.0, 5.0)).ceil()
						as usize)
						.clamp(2, 256);
					let mut offset = (tl - bl).normalize_or_zero() * (height * 0.08).clamp(0.75, 2.0);
					for i in 1..count {
						let p = start.lerp(end, i as f32 / count as f32) + offset;
						builder.line_to(p.x, p.y);
						offset = -offset;
					}
				}
				builder.line_to(end.x, end.y);
			}
			if let Some(path) = builder.finish() {
				self.path(
					target,
					&state,
					&path,
					highlight.then_some(FillRule::NonZero),
					!highlight,
					0,
				)?;
			}
		}
		Ok(())
	}
}
