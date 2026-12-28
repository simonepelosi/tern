//! The `stencil-gfx` renderer's glyph source over a [`FontSystem`]
//! (feature `gfx`).

#[cfg(dwrite)]
use stencil_color::LcdInk;
use stencil_gfx::{GlyphFormat, GlyphImage, GlyphKey as AtlasKey};
#[cfg(not(coretext))]
use stencil_gfx::{GlyphScene, Scene};
// CoreText draws SVG glyphs itself; the scenes serve the other backends.
#[cfg(coretext)]
use stencil_svg_gfx as _;

#[cfg(dwrite)]
use crate::GlyphMask;
use crate::{FontSystem, GlyphBitmap, GlyphKey};

/// Rasterizes the glyphs a renderer's atlas misses (`&mut fonts` is the
/// `&mut dyn GlyphSource` of `Renderer::draw` and `render_to_image`): one
/// dynamic call per atlas miss. OpenType SVG color glyphs are drawn by the
/// GPU instead, from the scene svg-gfx lowers their document to.
impl stencil_gfx::GlyphSource for FontSystem {
	fn rasterize(&mut self, key: AtlasKey) -> Option<GlyphImage> {
		let key = GlyphKey(key.0);
		Self::rasterize(self, key).map(|bitmap| glyph_image(key, bitmap))
	}

	// CoreText draws SVG glyphs itself.
	#[cfg(not(coretext))]
	fn scene(&mut self, key: AtlasKey) -> Option<GlyphScene> {
		use std::sync::Arc;

		use stencil_math::Rect;
		use stencil_svg_gfx::{Look, Svg};

		let key = GlyphKey(key.0);
		let sized = self.sized.get(key.sized() as usize)?;
		let font = &self.fonts[sized.font as usize];
		let face = &mut self.faces[font.face as usize];
		let slot = crate::backend::color::svg_slot(face, font, sized.px, key.glyph(), key.bin())?;
		let [width, height] = slot.size;
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		if width != 0 && height != 0 {
			let canvas = Rect::new(0.0, 0.0, width as f32, height as f32);
			Svg::new(Arc::new(slot.tree)).draw(&mut scene, canvas, &Look::default());
		}
		Some(GlyphScene {
			width,
			height,
			left: slot.left,
			top: slot.top,
			scene,
			color: !key.wants_alpha_only(),
		})
	}

	#[cfg(coretext)]
	fn supports_parallel_rasterization(&self) -> bool {
		true
	}

	#[cfg(coretext)]
	fn rasterize_batch(&mut self, jobs: &mut [(AtlasKey, Option<GlyphImage>)]) {
		self.rasterize_batch_coretext(jobs);
	}

	#[cfg(dwrite)]
	fn subpixel(&mut self, key: AtlasKey, ink: LcdInk) -> Option<AtlasKey> {
		GlyphKey(key.0).subpixel(ink).map(|key| AtlasKey(key.0))
	}
}

/// Maps an internal [`GlyphBitmap`] to the renderer-facing [`GlyphImage`].
fn glyph_image(key: GlyphKey, mut bitmap: GlyphBitmap) -> GlyphImage {
	if bitmap.color && key.wants_alpha_only() {
		let len = bitmap.data.len() / 4;
		for i in 0..len {
			bitmap.data[i] = bitmap.data[4 * i + 3];
		}
		bitmap.data.truncate(len);
		bitmap.color = false;
	}
	let format = if bitmap.color {
		GlyphFormat::Color
	} else {
		cfg_select! {
			dwrite => match key.mask() {
				GlyphMask::Lcd { .. } => GlyphFormat::Lcd,
				_ => GlyphFormat::Mask,
			},
			_ => GlyphFormat::Mask,
		}
	};
	GlyphImage {
		width: bitmap.width,
		height: bitmap.height,
		left: bitmap.left,
		top: bitmap.top,
		data: bitmap.data,
		format,
	}
}

#[cfg(coretext)]
impl FontSystem {
	/// Rasterizes a batch of CoreText atlas misses on the caller, with idle
	/// pool threads helping on other chunks.
	///
	/// Font/sized setup deliberately stays on the caller: it mutates
	/// `self.faces` and `self.sized`, which rasterization then borrows
	/// immutably.
	fn rasterize_batch_coretext(&mut self, jobs: &mut [(AtlasKey, Option<GlyphImage>)]) {
		use stencil_thread::{Qos, pool};

		use crate::backend;

		let setup = tracing::trace_span!("glyph_raster_setup").entered();
		for (key, _) in jobs.iter_mut() {
			let Some(sized) = self.sized.get_mut(GlyphKey(key.0).sized() as usize) else {
				continue;
			};
			let font = &self.fonts[sized.font as usize];
			let _ = backend::prepare_raster(&mut self.faces[font.face as usize], font, sized);
		}
		drop(setup);

		let fonts = &*self;
		let draw = |key: GlyphKey| {
			let sized = fonts.sized.get(key.sized() as usize)?;
			let font = &fonts.fonts[sized.font as usize];
			backend::rasterize_prepared(
				&fonts.faces[font.face as usize],
				font,
				sized,
				key.glyph(),
				key.bin(),
				key.mask(),
			)
			.map(|bitmap| glyph_image(key, bitmap))
		};

		let pool = pool(Qos::Interactive);
		let chunk = jobs.len().div_ceil(pool.current_num_threads() * 2).max(16);
		stencil_thread::fan_out(Qos::Interactive, jobs.chunks_mut(chunk), |jobs| {
			let _span = tracing::trace_span!("glyph_raster_chunk", glyphs = jobs.len()).entered();
			for (key, image) in jobs {
				*image = draw(GlyphKey(key.0));
			}
		});
	}
}
