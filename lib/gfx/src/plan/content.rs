//! Content commands: glyph runs, deferred rasters, nodes, images, masks,
//! strokes, folds.

use super::*;
use crate::{
	DeferredImage, DeferredRaster, GlyphFormat, GlyphInstance, GlyphKey, ImageFormat, ImageId,
	atlas::{Atlas, GlyphSlot},
	deferred_grid,
	image::Mipmaps,
	scene::ImageMapping,
	stretch,
};

/// Direct-mapped L1 glyph slot cache size (power of two).
const GLYPH_L1_SIZE: usize = 256;
const GLYPH_L1_MASK: usize = GLYPH_L1_SIZE - 1;

/// Cached outcome of [`Atlas::lookup`]. `Lookup::Absent` is never cached
/// because a later frame can place the key without bumping `atlas.epoch()`.
#[derive(Copy, Clone)]
enum CachedGlyph {
	Placed(GlyphSlot),
	Inkless,
}

#[derive(Copy, Clone)]
struct GlyphL1Entry {
	/// Active cache generation (`0` = empty).
	tag:   u64,
	/// [`GlyphKey`] raw id.
	key:   u64,
	value: CachedGlyph,
}

impl GlyphL1Entry {
	const EMPTY: Self = Self { tag: 0, key: 0, value: CachedGlyph::Inkless };
}

/// Thread-local 256-entry direct-mapped L1 cache of [`Atlas::lookup`] results.
/// Validated in O(1) by `(atlas_id, atlas_epoch, atlas_textures)` with zero
/// per-call stack zeroing and instant tag-bump invalidation.
struct GlyphL1Cache {
	atlas_id:    u64,
	atlas_epoch: u64,
	atlas_tex:   u64,
	tag:         u64,
	entries:     [GlyphL1Entry; GLYPH_L1_SIZE],
}

impl GlyphL1Cache {
	const fn new() -> Self {
		Self {
			atlas_id:    0,
			atlas_epoch: 0,
			atlas_tex:   0,
			tag:         0,
			entries:     [GlyphL1Entry::EMPTY; GLYPH_L1_SIZE],
		}
	}

	/// Invalidates every entry in O(1) by advancing the active generation tag.
	#[inline]
	fn invalidate(&mut self) {
		self.tag = self.tag.wrapping_add(1);
		if self.tag == 0 {
			self.entries.fill(GlyphL1Entry::EMPTY);
			self.tag = 1;
		}
	}

	/// Validates this cache against `(atlas_id, atlas_epoch, atlas_tex)` and
	/// returns the active generation tag.
	#[inline]
	fn prepare(&mut self, atlas_id: u64, atlas_epoch: u64, atlas_tex: u64) -> u64 {
		if self.tag == 0
			|| self.atlas_id != atlas_id
			|| self.atlas_epoch != atlas_epoch
			|| self.atlas_tex != atlas_tex
		{
			self.atlas_id = atlas_id;
			self.atlas_epoch = atlas_epoch;
			self.atlas_tex = atlas_tex;
			self.invalidate();
		}
		self.tag
	}

	#[inline]
	const fn index(key: GlyphKey) -> usize {
		let k = key.0;
		((k ^ (k >> 16) ^ (k >> 32) ^ (k >> 48)) as usize) & GLYPH_L1_MASK
	}

	#[inline]
	fn lookup(&mut self, atlas: &Atlas, tag: u64, key: GlyphKey) -> Lookup {
		let entry = &mut self.entries[Self::index(key)];
		if entry.tag == tag && entry.key == key.0 {
			return match entry.value {
				CachedGlyph::Placed(slot) => Lookup::Placed(slot),
				CachedGlyph::Inkless => Lookup::Inkless,
			};
		}
		let result = atlas.lookup(key);
		match result {
			Lookup::Placed(slot) => {
				*entry = GlyphL1Entry { tag, key: key.0, value: CachedGlyph::Placed(slot) };
			},
			Lookup::Inkless => {
				*entry = GlyphL1Entry { tag, key: key.0, value: CachedGlyph::Inkless };
			},
			Lookup::Absent => {},
		}
		result
	}
}

thread_local! {
	static GLYPH_L1: RefCell<GlyphL1Cache> = const { RefCell::new(GlyphL1Cache::new()) };
}

/// Where glyph `g`'s bitmap in `slot` lands, `offset` along, at
/// `glyph_scale` bitmap px a px.
fn glyph_rect(g: &GlyphInstance, slot: &GlyphSlot, offset: Vec2, glyph_scale: f32) -> Rect {
	let [left, top, w, h] =
		(Vec4::new(slot.left as f32, slot.top as f32, slot.w as f32, slot.h as f32) / glyph_scale)
			.to_array();
	Rect::new(g.x + offset.x + left, g.y + offset.y - top, w, h)
}

impl Canvas {
	/// Plans a glyph run whose command hashes to `hash`. An unclipped run
	/// planned last frame with the same content, scale and anchor (under the
	/// same atlas epoch) keeps last frame's instances whenever it still
	/// lies within the visible rect (or culls in O(1) when disjoint from
	/// it), and a clipped run reuses its instances when the visible rect
	/// matches; only the clip and paint indices are this frame's.
	pub(super) fn glyph_run(
		&mut self,
		scene: &Scene,
		sh: &Shared,
		surf: &mut Surf,
		range: Range<usize>,
		effects: Option<Range<usize>>,
		paint: &Paint,
		hash: u64,
	) {
		let scale = surf.scale;
		let glyph_scale = surf.glyph_scale;
		let scaled = scale != glyph_scale;
		// Glyph runs have no rect: their paints lie in the scene's px.
		let (paint_idx, color) = self.push_paint(sh, surf, paint, surf.offset, scale);
		if paint_idx == NONE && color.0[3] <= 0.0 {
			return;
		}
		let color = faded(color, surf.alpha);
		let vis = surf.visible();
		// Glyphs only drop clip levels, so the whole stack decides the
		// pipeline.
		let pathless = clips_pathless(&surf.clips, surf.clips.len());
		let pipe = if paint_idx == NONE && effects.is_none() && !scaled && pathless {
			Pipe::Text
		} else {
			self.prim_pipe(kind::GLYPH, pathless, paint_idx)
		};
		// Solid text of an unfaded surface on the display's pixel grid takes
		// the subpixel variants of the glyphs on its opaque backing.
		#[cfg(windows)]
		let subpixel = match paint {
			Paint::Solid(ink) if pipe == Pipe::Text && surf.alpha == 1.0 => surf
				.lcd_opaque
				.map(|opaque| (opaque, ink.to_rgba8().rgb().into())),
			_ => None,
		};
		let start = self.bufs.prim_count as u32;
		let offset = surf.offset.map(|v| if v == 0.0 { 0.0 } else { v });
		let key = GlyphRunKey {
			content:                  hash,
			placement:                [
				scale,
				glyph_scale,
				surf.anchor.x,
				surf.anchor.y,
				offset.x,
				offset.y,
				surf.alpha,
			]
			.map(f32::to_bits),
			#[cfg(windows)]
			subpixel:                 subpixel
				.map(|(opaque, _)| [opaque.x, opaque.y, opaque.w, opaque.h].map(f32::to_bits)),
		};
		let epoch = sh.atlas.epoch();
		let runs = &mut self.bufs.runs;
		let ordinal = runs.cursor;
		runs.cursor += 1;
		if ordinal == runs.entries.len() {
			runs.entries.push(None);
		}
		if let Some(mut run) = runs.entries[ordinal]
			.take()
			.filter(|r| r.key == key && r.epoch == epoch)
		{
			let outside = run.full.is_some_and(|s| s.disjoint(&vis));
			if outside || (!run.clipped && run.span.is_none()) {
				run.prims = start..start;
				run.bounds = None;
				run.span = None;
				run.vis = vis;
				run.clipped |= outside;
				run.wrote = GlyphWrites::Uniform { clip: NONE, paint: paint_idx };
				runs.entries[ordinal] = Some(run);
				return;
			}
			let visible = run.vis == vis || (!run.clipped && run.span.is_some_and(|s| s.inside(&vis)));
			// Earlier commands may have overwritten the old range. Only
			// reuse a nonempty run from the untouched suffix. A leftward
			// shift is a single (possibly overlapping) move; a stable run
			// just advances the cursor at its existing GPU instance index.
			if visible && (run.prims.is_empty() || run.prims.start >= start) {
				let len = run.prims.len();
				if len != 0 && run.prims.start != start {
					self
						.bufs
						.prims
						.copy_within(run.prims.start as usize..run.prims.end as usize, start as usize);
				}
				self.bufs.prim_count += len;
				let end = self.bufs.prim_count as u32;
				run.prims = start..end;
				self.clip_run(surf, start, run.span, &mut run.wrote, paint_idx);
				// Its pages were marked used by the prepass (`Canvas::prepare`).
				if let Some(bounds) = run.bounds {
					surf.touch(bounds);
					self.draw_glyphs(surf, start..end, bounds, pipe, run.lcd);
				}
				self.bufs.runs.entries[ordinal] = Some(run);
				return;
			}
		}
		let missing = self.bufs.missing;
		let mut bounds: Option<Rect> = None;
		let mut span: Option<Span> = None;
		let mut clipped = false;
		let mut lcd = false;
		// The run's effects, sliced once (when its first glyph would).
		let run_effects = effects
			.as_ref()
			.filter(|_| !range.is_empty())
			.map(|r| &scene.glyph_effects[r.clone()]);
		if !range.is_empty() {
			let atlas_id = sh.atlas.id();
			let atlas_tex = sh.atlas.textures();
			GLYPH_L1.with_borrow_mut(|l1| {
				let tag = l1.prepare(atlas_id, epoch, atlas_tex);
				for (i, g) in scene.glyphs[range].iter().enumerate() {
					// The prepass placed every glyph that found room.
					let slot = match l1.lookup(&sh.atlas, tag, g.key) {
						Lookup::Placed(slot) => slot,
						Lookup::Inkless => continue,
						Lookup::Absent => {
							self.bufs.missing += 1;
							continue;
						},
					};
					// Its subpixel variant where that lies wholly on the opaque
					// backing. Looked up directly so the base L1 entry never
					// caches an ink-specific ClearType variant.
					#[cfg(windows)]
					let slot = match subpixel {
						Some((opaque, ink)) if !slot.format.rgba() => {
							match sh.atlas.lookup_subpixel(g.key, ink) {
								Some(Lookup::Placed(variant))
									if opaque.contains_rect(&glyph_rect(
										g,
										&variant,
										surf.offset,
										glyph_scale,
									)) =>
								{
									variant
								},
								// Drawn gray until the next frame places it.
								Some(Lookup::Absent) => {
									self.bufs.missing += 1;
									slot
								},
								_ => slot,
							}
						},
						_ => slot,
					};
					let mut ink = glyph_rect(g, &slot, surf.offset, glyph_scale);
					let effect = run_effects.and_then(|effects| effects.get(i));
					let blur = if let Some(e) = effect {
						if !(e.offset.x.is_finite()
							&& e.offset.y.is_finite()
							&& e.scale.x.is_finite()
							&& e.scale.y.is_finite()
							&& e.opacity.is_finite()
							&& e.blur.is_finite())
							|| e.opacity <= 0.0
							|| e.scale.x == 0.0
							|| e.scale.y == 0.0
						{
							continue;
						}
						let size = [ink.w * e.scale[0].abs(), ink.h * e.scale[1].abs()];
						ink = Rect::new(
							ink.x + (ink.w - size[0]) * 0.5 + e.offset[0],
							ink.y + (ink.h - size[1]) * 0.5 + e.offset[1],
							size[0],
							size[1],
						);
						e.blur.max(0.0)
					} else {
						0.0
					};
					let quad = ink.outset(3.0 * blur);
					if !quad.intersects(&vis) {
						clipped = true;
						continue;
					}
					if !(quad.x + quad.w > quad.x && quad.y + quad.h > quad.y) {
						clipped = true;
					}
					lcd |= slot.format.subpixel();
					let mut p = prim(match (slot.format, effect.is_some() || scaled) {
						(GlyphFormat::Mask, false) => kind::GLYPH,
						(GlyphFormat::Color, false) => kind::GLYPH_COLOR,
						(GlyphFormat::Mask, true) => kind::GLYPH_EFFECT,
						(GlyphFormat::Color, true) => kind::GLYPH_COLOR_EFFECT,
						// Only solid text without effects takes subpixel variants.
						#[cfg(windows)]
						(GlyphFormat::Lcd, _) => kind::GLYPH_LCD,
					});
					p.quad = quad;
					p.rect = ink;
					p.p0 = [slot.page as f32, 0.0, blur, 0.0];
					if let Some(e) = effect {
						p.p0[1] = e.opacity.clamp(0.0, 1.0);
						p.r0 = [e.scale[0].signum(), e.scale[1].signum(), 0.0, 0.0];
					} else if scaled {
						p.p0[1] = 1.0;
						p.r0 = [1.0, 1.0, 0.0, 0.0];
					}
					p.p1 = [slot.x as f32, slot.y as f32, slot.w as f32, slot.h as f32];
					p.color = color;
					p.paint = paint_idx;
					span = Some(match span {
						Some(span) => span.with(&p.quad),
						None => Span::of(&p.quad),
					});
					bounds = Some(bounds.map_or(quad, |r| r.union(&quad)));
					self.bufs.push_instance(p);
				}
			});
		}
		// So far the instances hold no clip, and this paint.
		let mut wrote = GlyphWrites::Uniform { clip: NONE, paint: paint_idx };
		self.clip_run(surf, start, span, &mut wrote, paint_idx);
		// Every glyph uses the same pipeline and texture. Publish the run
		// once, retaining only the bounds of glyphs actually emitted.
		let end = self.bufs.prim_count as u32;
		if let Some(bounds) = bounds {
			surf.touch(bounds);
			self.draw_glyphs(surf, start..end, bounds, pipe, lcd);
		}
		surf.missing |= self.bufs.missing != missing;
		// A glyph without room is retried next frame, not frozen out.
		if self.bufs.missing == missing {
			self.bufs.runs.entries[ordinal] = Some(GlyphRun {
				key,
				prims: start..end,
				bounds,
				epoch,
				span,
				wrote,
				vis,
				clipped,
				full: if clipped { None } else { span },
				lcd,
			});
		}
	}

	/// Adds the draws of glyph instances `range` (within `bounds`): one with
	/// `pipe`, or for a run with subpixel glyphs (`lcd`), component-alpha
	/// text ([`Pipe::TextLcd`]) on its surface's opaque backing and `pipe`
	/// off it.
	fn draw_glyphs(&self, surf: &mut Surf, range: Range<u32>, bounds: Rect, pipe: Pipe, lcd: bool) {
		// A run holds subpixel glyphs only on the backing its reuse keys on
		// (`GlyphRunKey::subpixel`).
		#[cfg(windows)]
		if lcd && let Some(opaque) = surf.lcd_opaque {
			// Component alpha erases the destination before adding the ink:
			// overlapping quads take separate draws to keep source-over order.
			let mut batch: Option<(u32, Rect, Pipe)> = None;
			for at in range.clone() {
				let quad = self.bufs.prims[at as usize].quad;
				let draw = if opaque.contains_rect(&quad) {
					Pipe::TextLcd
				} else {
					pipe
				};
				if let Some((first, area, prev)) = batch {
					if prev == draw && (draw == pipe || !area.intersects(&quad)) {
						batch = Some((first, area.union(&quad), draw));
						continue;
					}
					surf.add_draw(prev, Tex::Dummy, first..at, area);
				}
				batch = Some((at, quad, draw));
			}
			if let Some((first, area, draw)) = batch {
				surf.add_draw(draw, Tex::Dummy, first..range.end, area);
			}
			return;
		}
		debug_assert!(!lcd, "subpixel glyphs drawn off their opaque backing");
		surf.add_draw(pipe, Tex::Dummy, range, bounds);
	}

	/// Gives a glyph run's instances (`prims` from `start`, their quads
	/// within `span`) the clip each keeps on `surf` and `paint`: one walk of
	/// the clip stack for the run ([`kept_clips`]), and one per glyph only
	/// where the run crosses the edge of the clip it keeps and the old
	/// decisions can no longer be used. An unsettled run keeps the exact
	/// clip interiors and GPU data indices that decided its per-quad clips.
	fn clip_run(
		&mut self,
		surf: &Surf,
		start: u32,
		span: Option<Span>,
		wrote: &mut GlyphWrites,
		paint: u32,
	) {
		let Some(span) = span else { return };
		let (kept, settled) = kept_clips(&surf.clips, &span);
		let prims = &mut self.bufs.prims[start as usize..self.bufs.prim_count];
		let clips = &surf.clips[..kept];
		if settled {
			let clip = clip_index(clips, kept);
			if !matches!(wrote, GlyphWrites::Uniform { clip: c, paint: p } if *c == clip && *p == paint)
			{
				for p in prims {
					p.clip = clip;
					p.paint = paint;
				}
			}
			*wrote = GlyphWrites::Uniform { clip, paint };
			return;
		}
		let runs = &mut self.bufs.runs;
		let inputs = || clips.iter().map(|c| (c.data, c.inner));
		let same = matches!(wrote, GlyphWrites::Mixed { stack, .. }
			if inputs().eq(runs.prev_clips[stack.clone()].iter().copied()));
		if !same {
			for p in prims {
				p.clip = clip_index(clips, kept_clips(clips, &Span::of(&p.quad)).0);
				p.paint = paint;
			}
		} else if matches!(wrote, GlyphWrites::Mixed { paint: old, .. } if *old != paint) {
			for p in prims {
				p.paint = paint;
			}
		}
		// Data rows are append-only within a plan; a top row uniquely
		// identifies its entire stack there (including deferred leaves).
		if runs.clips.last().map(|c| c.0) != clips.last().map(|c| c.data) {
			runs.clips.extend(inputs());
		}
		let end = runs.clips.len();
		*wrote = GlyphWrites::Mixed { stack: end - kept..end, paint };
	}

	/// Draws a retained pixel source at the active surface's final scale:
	/// an original image from its texels (split into textures past the size
	/// limit), noise through its GPU pass.
	pub(super) fn plan_deferred_raster(
		&mut self,
		sh: &mut Access<'_>,
		surf: &mut Surf,
		source: &Arc<dyn DeferredRaster>,
		transform: Affine2,
	) {
		let [a, b, c, d, x, y] = transform.to_cols_array();
		if ![a, b, c, d, x, y].iter().all(|v| v.is_finite())
			|| transform.matrix2.determinant().abs() <= f32::MIN_POSITIVE
		{
			return;
		}
		let m = Mat4::from_cols(
			Vec4::new(a, b, 0.0, 0.0),
			Vec4::new(c, d, 0.0, 0.0),
			Vec4::Z,
			Vec4::new(x, y, 0.0, 1.0),
		);
		let bounds = source.bounds();
		let scale = surf.scale * stretch(transform);
		if !scale.is_finite() || scale <= 0.0 || bounds.is_empty() {
			return;
		}
		let visible = inverse_bounds(&m, &surf.visible())
			.map_or(bounds, |visible| visible.outset(1.0 / scale).intersect(&bounds));
		if visible.is_empty() {
			return;
		}
		// Canvases drawing deferred rasters are planned with write access.
		let Some((sh, gpu)) = sh.write() else {
			debug_assert!(false, "a deferred raster planned without write access to the shared state");
			return;
		};
		if let Some(original) = source.image() {
			let [width, height] = original.size;
			if width == 0 || height == 0 || original.pixels.len() < width as usize * height as usize {
				return;
			}
			let id = source.id();
			let mipmaps = if original.sampling == Sampling::HighQuality {
				Mipmaps::Immutable
			} else {
				Mipmaps::None
			};
			let sampling = -1.0 - crate::image::shader_sampling(original.sampling);
			let inverse = transform.matrix2.inverse();
			let fringe = inverse.x_axis.length().max(inverse.y_axis.length()) / surf.scale;
			// One device-pixel to image-texel map for every tile. Interpolating
			// from each quad's snapped vertices gives different sample positions
			// on opposite sides of a seam, particularly under rotation.
			let density = Vec2::new(width as f32 / bounds.w, height as f32 / bounds.h);
			let origin = (inverse * (surf.origin - transform.translation) - bounds.origin()) * density;
			let dx = inverse.x_axis * density / surf.scale;
			let dy = inverse.y_axis * density / surf.scale;
			let (guard, stride) = image_tiles(sh.max_dim);
			// Source-local start and length of texels `[t0, t1)` of `size` along
			// an axis; the image's own ends land exactly on its bounds.
			let span = |start: f32, extent: f32, size: u32, t0: u32, t1: u32| {
				(start + extent * (t0 as f32 / size as f32), extent * ((t1 - t0) as f32 / size as f32))
			};
			for (y0, y1) in tile_spans(height, sh.max_dim, stride) {
				for (x0, x1) in tile_spans(width, sh.max_dim, stride) {
					let (qx, qw) = span(bounds.x, bounds.w, width, x0, x1);
					let (qy, qh) = span(bounds.y, bounds.h, height, y0, y1);
					if Rect::new(qx, qy, qw, qh).intersect(&visible).is_empty() {
						continue;
					}
					let rect = [x0, y0, x1 - x0, y1 - y0].map(i64::from);
					let [tx0, ty0] = [x0, y0].map(|t| t.saturating_sub(guard));
					// Intrinsic texels serve every drawing scale.
					let cached = sh.deferred_rasters.get_mut(&id).and_then(|cache| {
						cache
							.entries
							.iter_mut()
							.find(|entry| entry.scale == 0.0 && entry.rect == rect)
					});
					let (image, src) = if let Some(entry) = cached {
						entry.used = sh.frame;
						(entry.image, entry.bounds)
					} else {
						let [tx1, ty1] = [(x1 + guard).min(width), (y1 + guard).min(height)];
						let (sx, sw) = span(bounds.x, bounds.w, width, tx0, tx1);
						let (sy, sh_) = span(bounds.y, bounds.h, height, ty0, ty1);
						let src = Rect::new(sx, sy, sw, sh_);
						let size = [tx1 - tx0, ty1 - ty0];
						let texels = tile_texels(&original, [tx0, ty0], size);
						let image = sh.upload_pixels(
							gpu,
							size,
							ImageFormat::Rgba8Premul,
							bytemuck::cast_slice(&texels),
							mipmaps,
						);
						sh.deferred_rasters
							.entry(id)
							.or_insert_with(|| DeferredRasterCache {
								source:  Arc::downgrade(source),
								entries: Vec::new(),
							})
							.entries
							.push(DeferredRasterEntry {
								rect,
								scale: 0.0,
								bounds: src,
								image,
								used: sh.frame,
							});
						(image, src)
					};
					// Outer edges extend by a device pixel for their anti-aliased
					// fringe. Seams draw disjoint quads whose texture reaches the
					// guard beyond them, so source coverage stays whole there.
					let [left, right] =
						[x0 == 0, x1 == width].map(|edge| if edge { fringe } else { 0.0 });
					let [top, bottom] =
						[y0 == 0, y1 == height].map(|edge| if edge { fringe } else { 0.0 });
					let comp = Comp {
						m,
						quad: Rect::new(qx - left, qy - top, qw + left + right, qh + top + bottom),
						src,
						shape: Rect::default(),
						sr0: [dx.x, dx.y, dy.x, dy.y],
						sr1: [origin.x, origin.y, tx0 as f32, ty0 as f32],
						mask: [0.0; 4],
						params: [1.0, 0.0, surf.packed_clip(), sampling],
						extra: [1.0, 1.0, 0.0, 0.0],
					};
					self.push_comp(surf, comp, Pipe::Comp(BlendMode::Normal), Tex::Image(image.0));
				}
			}
			return;
		}
		let Some(noise) = source.turbulence() else {
			return;
		};
		let state = sh.pipes.turbulence_state(&gpu.device);
		if state != EffectState::Ready {
			surf.missing |= self.skip_effect(state);
			return;
		}
		let need = texel_rect(&visible, scale, Vec2::splat(0.0), f32::MAX);
		// Neighboring tiles sample a shared one-texel guard, but draw disjoint
		// quads so transformed tile boundaries never double-composite.
		// Leave two further texels for outward float-grid rounding in the
		// source, so upload never silently crops at the GPU dimension limit.
		let edge = i64::from(sh.max_dim.saturating_sub(4).max(1));
		// Canonicalize modest noise tiles before consulting the cache. Clipped
		// uses of one tile otherwise populate one texture per distinct clip;
		// enormous regions still evaluate only the requested visible tiles.
		let complete = {
			let full = texel_rect(&bounds, scale, Vec2::ZERO, f32::MAX);
			let limit = edge.min(1024);
			(full[2] <= limit && full[3] <= limit).then_some(full)
		};
		let id = source.id();
		let mut top = need[1];
		while top < need[1] + need[3] {
			let height = edge.min(need[1] + need[3] - top);
			let mut left = need[0];
			while left < need[0] + need[2] {
				let width = edge.min(need[0] + need[2] - left);
				let requested = complete.unwrap_or([left - 1, top - 1, width + 2, height + 2]);
				let cached = sh.deferred_rasters.get_mut(&id).and_then(|cache| {
					cache
						.entries
						.iter_mut()
						.find(|entry| entry.scale == scale && contains(entry.rect, requested))
				});
				let raster = if let Some(entry) = cached {
					entry.used = sh.frame;
					Some((entry.image, entry.bounds))
				} else {
					let clip = Rect::new(
						requested[0] as f32 / scale,
						requested[1] as f32 / scale,
						requested[2] as f32 / scale,
						requested[3] as f32 / scale,
					);
					deferred_grid(bounds, scale, clip).map(|grid| {
						let image = ImageId(self.render_turbulence(sh, gpu, noise, scale, grid));
						sh.deferred_rasters
							.entry(id)
							.or_insert_with(|| DeferredRasterCache {
								source:  Arc::downgrade(source),
								entries: Vec::new(),
							})
							.entries
							.push(DeferredRasterEntry {
								rect: requested,
								scale,
								bounds: grid.placement,
								image,
								used: sh.frame,
							});
						(image, grid.placement)
					})
				};
				if let Some((image, placement)) = raster {
					let quad = Rect::new(
						left as f32 / scale,
						top as f32 / scale,
						width as f32 / scale,
						height as f32 / scale,
					);
					let comp = Comp {
						m,
						quad,
						src: placement,
						shape: bounds,
						sr0: [0.0; 4],
						sr1: [0.0; 4],
						mask: [0.0; 4],
						params: [1.0, 0.0, surf.packed_clip(), 0.0],
						extra: [1.0, 1.0, 0.0, 0.0],
					};
					self.push_comp(surf, comp, Pipe::Comp(BlendMode::Normal), Tex::Image(image.0));
				}
				left += width;
			}
			top += height;
		}
	}

	/// Renders `node` at the surface's device scale (capped at the texture
	/// size limit) when its rect can show, then composites the render like
	/// an image clipped to `radii`.
	#[cfg(feature = "custom-gpu")]
	pub(super) fn plan_node(
		&mut self,
		sh: &mut Access<'_>,
		surf: &mut Surf,
		rect: Rect,
		radii: Radii,
		node: &crate::node::NodeRef,
	) {
		let scale = surf.scale;
		if !(rect.w.is_finite()
			&& rect.h.is_finite()
			&& rect.w > 0.0
			&& rect.h > 0.0
			&& rect.outset(1.0 / scale).intersects(&surf.visible()))
		{
			return;
		}
		let (w, h) = (rect.w * scale, rect.h * scale);
		let fit = (sh.max_dim as f32 / w.max(h)).min(1.0);
		let size = [
			((w * fit).round() as u32).clamp(1, sh.max_dim),
			((h * fit).round() as u32).clamp(1, sh.max_dim),
		];
		// Canvases drawing nodes are planned with write access.
		let Some((shared, gpu)) = sh.write() else {
			debug_assert!(false, "a render node planned without write access to the shared state");
			return;
		};
		let Some(image) = self.render_node(shared, gpu, node, size, scale * fit) else {
			return;
		};
		self.image(sh, scale, surf, rect, radii, image, 1.0, Sampling::Linear, None);
	}

	pub(super) fn image(
		&mut self,
		sh: &Shared,
		scale: f32,
		surf: &mut Surf,
		rect: Rect,
		radii: Radii,
		id: u64,
		opacity: f32,
		sampling: Sampling,
		mapping: Option<ImageMapping>,
	) {
		let Some(a8) = sh.images.get(&id).map(|e| e.a8) else {
			return;
		};
		let quad = rect.outset(1.0 / scale);
		if rect.is_empty() || opacity <= 0.0 || !quad.intersects(&surf.visible()) {
			return;
		}
		let radii = radii.clamped(&rect);
		let (r0, r1) = radii4(&radii);
		let mut p = prim(kind::corners(kind::IMAGE, radii.drawn_exponent()));
		p.quad = quad;
		p.rect = rect;
		p.r0 = r0;
		p.r1 = r1;
		p.p0 = [opacity.min(1.0), flag(a8), crate::image::shader_sampling(sampling), 0.0];
		p.p1 = [0.0, 0.0, 1.0, 1.0];
		if let Some(ImageMapping::Patch(uv)) = mapping {
			p.quad = rect;
			p.p0[3] = -1.0;
			p.p1 = [uv.x, uv.y, uv.w, uv.h];
		} else if let Some(ImageMapping::Tile(tile)) = mapping {
			p.p0[3] = 1.0;
			let visible = quad.intersect(&surf.visible());
			p.quad = visible;
			// Rebase repeating phases near the actual viewport before sending
			// them to the GPU: huge boxes can have very small repeat periods.
			let axis = |relative: f32, edge: f32, at: f32, size: f32, gap: f32, repeat: bool| {
				let start = f64::from(relative) + f64::from(edge);
				let at = f64::from(at);
				if repeat {
					(at - (at - start).rem_euclid(f64::from(size) + f64::from(gap))) as f32
				} else {
					start as f32
				}
			};
			let x =
				axis(tile.origin.x, rect.x, visible.x, tile.size.w, tile.spacing.x, tile.repeat[0]);
			let y =
				axis(tile.origin.y, rect.y, visible.y, tile.size.h, tile.spacing.y, tile.repeat[1]);
			p.p1 = [x, y, tile.size.w, tile.size.h];
			p.color.0 = [flag(tile.repeat[0]), flag(tile.repeat[1]), tile.spacing.x, tile.spacing.y];
		}
		self.push_prim(surf, p, Tex::Image(id));
	}

	pub(super) fn mask_prim(
		&mut self,
		sh: &Shared,
		scale: f32,
		surf: &mut Surf,
		rect: Rect,
		id: u64,
		paint: &Paint,
	) {
		let Some(a8) = sh.images.get(&id).map(|e| e.a8) else {
			return;
		};
		let quad = rect.outset(1.0 / scale);
		if rect.is_empty() || !quad.intersects(&surf.visible()) {
			return;
		}
		let (paint_idx, color) = self.push_paint(sh, surf, paint, rect.origin(), surf.scale);
		if paint_idx == NONE && color.0[3] <= 0.0 {
			return;
		}
		let mut p = prim(kind::MASK);
		p.quad = quad;
		p.rect = rect;
		p.p0 = [0.0, flag(!a8), 0.0, 0.0];
		p.p1 = [0.0, 0.0, 1.0, 1.0];
		p.color = color;
		p.paint = paint_idx;
		self.push_prim(surf, p, Tex::Image(id));
	}

	pub(super) fn stroke(
		&mut self,
		sh: &Shared,
		scale: f32,
		surf: &mut Surf,
		pts: &[Vec2],
		width: f32,
		paint: &Paint,
		dash: Option<&Dash>,
		round_caps: bool,
	) {
		if pts.len() < 2 || width <= 0.0 || !width.is_finite() {
			return;
		}
		let hw = width * 0.5;
		let pad = hw + 1.0 / scale;
		let mut bb = Rect::from_origin_size(pts[0], Size::ZERO);
		for p in pts {
			bb = bb.union(&Rect::from_origin_size(*p, Size::ZERO));
		}
		let area = bb.outset(pad).intersect(&surf.visible());
		if area.is_empty() {
			return;
		}
		// Strokes have no rect: their paints lie in the scene's px.
		let (paint_idx, color) = self.push_paint(sh, surf, paint, surf.offset, surf.scale);
		if paint_idx == NONE && color.0[3] <= 0.0 {
			return;
		}
		let pts_base = self.bufs.data.len() as u32;
		let mut cum = 0.0_f32;
		let mut prev = pts[0];
		for p in pts {
			let d = *p - prev;
			cum += d.length();
			self.bufs.data.push([p.x, p.y, cum, 0.0]);
			prev = *p;
		}
		let (mut dash_base, mut ndash, mut total, mut offset) = (0u32, 0u32, 1.0_f32, 0.0_f32);
		if let Some(d) = dash {
			let valid = !d.pattern.is_empty() && d.pattern.iter().all(|v| v.is_finite() && *v >= 0.0);
			let sum: f32 = d.pattern.iter().sum();
			if valid && sum > 0.0 {
				let reps = if d.pattern.len() % 2 == 1 { 2 } else { 1 };
				dash_base = self.bufs.data.len() as u32;
				// Lengths with their running sums before and after, which
				// the shader binary-searches.
				let mut acc = 0.0_f32;
				for _ in 0..reps {
					for v in &d.pattern {
						self.bufs.data.push([*v, acc, acc + *v, 0.0]);
						acc += *v;
					}
				}
				ndash = (d.pattern.len() * reps) as u32;
				total = sum * reps as f32;
				offset = if d.offset.is_finite() { d.offset } else { 0.0 };
			}
		}
		let hdr = self.push_data(&[
			[pts_base as f32, pts.len() as f32, dash_base as f32, ndash as f32],
			[total, offset, flag(round_caps), 0.0],
		]);
		for (t, list) in stroke_tiles(pts, area, pad, STROKE_MIN_TILE / scale) {
			let base = self.bufs.data.len() as u32;
			for chunk in list.chunks(4) {
				let mut v = [0.0_f32; 4];
				for (k, s) in chunk.iter().enumerate() {
					v[k] = *s as f32;
				}
				self.bufs.data.push(v);
			}
			let mut p = prim(kind::STROKE);
			p.quad = t;
			p.rect = p.quad;
			p.p0 = [hw, hdr as f32, base as f32, list.len() as f32];
			p.color = color;
			p.paint = paint_idx;
			self.push_prim(surf, p, Tex::Dummy);
		}
	}

	/// Mask kind, geometry (offset by `origin`), stop index and count. Stop
	/// rows are `[offset, alpha, repeating, 0]`.
	pub(super) fn push_mask(
		&mut self,
		mask: Option<&Mask>,
		origin: Vec2,
	) -> (f32, [f32; 4], f32, f32) {
		let Some(mask) = mask else {
			return (0.0, [0.0; 4], 0.0, 0.0);
		};
		let (k, geo, stops, repeating) = match mask {
			Mask::Linear { start, end, stops, repeating } => (
				1.0,
				[start[0] + origin[0], start[1] + origin[1], end[0] + origin[0], end[1] + origin[1]],
				stops,
				*repeating,
			),
			Mask::Radial { center, radius, stops, repeating } => (
				2.0,
				[center[0] + origin[0], center[1] + origin[1], radius[0], radius[1]],
				stops,
				*repeating,
			),
			Mask::Conic { center, angle, stops, repeating } => {
				(3.0, [center[0] + origin[0], center[1] + origin[1], *angle, 0.0], stops, *repeating)
			},
		};
		if stops.is_empty() {
			return (0.0, [0.0; 4], 0.0, 0.0);
		}
		let base = self.bufs.data.len() as f32;
		let mut prev = f32::NEG_INFINITY;
		for (o, a) in stops {
			let o = o.max(prev);
			prev = o;
			self
				.bufs
				.data
				.push([o, a.clamp(0.0, 1.0), flag(repeating), 0.0]);
		}
		(k, geo, base, stops.len() as f32)
	}

	/// Whether `layer` (the command at `at`, landing in `parent` through `m`
	/// at `scale` texels per px with `opacity`) draws the same straight into
	/// `parent`, without a raster and a pass of its own; then where its local
	/// px land in `parent`'s. That holds for a layer that only moves by a
	/// translation, clips and fades at most `most` draws at the parent's
	/// density: nothing blends or filters the group as a whole, no backdrop
	/// inside reads it, and when it fades, every draw can take the opacity
	/// itself (solid paints, images, composites) and no two can overlap (one
	/// draw, or bounds known apart, which at most [`FOLD_UNITS`] are), so
	/// fading each is fading the group.
	pub(super) fn folded(
		&self,
		cx: &Cx<'_>,
		sh: &Shared,
		parent: &Surf,
		layer: &Layer,
		m: &Mat4,
		(scale, opacity): (f32, f32),
		at: usize,
		most: usize,
	) -> Option<Vec2> {
		let plain = !layer.reads_backdrop()
			&& layer.mask.is_none()
			&& layer.output_clip.is_none()
			&& layer.blend == BlendMode::Normal
			&& !self.damage.hashes.backdrop_below[at]
			&& (scale - parent.scale).abs() <= parent.scale * 1e-3;
		let (sx, sy, tx, ty) = axis_aligned(m).filter(|_| plain)?;
		if (sx - 1.0).abs() > 1e-6 || (sy - 1.0).abs() > 1e-6 {
			return None;
		}
		let mut read = cx.scene.reader();
		let end = self.damage.hashes.end[at];
		if !matches!(read(end - 1).1, Cmd::PopLayer) {
			return None;
		}
		// Inside a folded layer that fades, its draws fade with that one's.
		let fades = opacity * parent.alpha < 1.0;
		let most = if fades { most.min(FOLD_UNITS) } else { most };
		let solid =
			|paint: &crate::scene::PaintRef| matches!(paint, crate::scene::PaintRef::Solid(_));
		// Bounds of each draw, in the layer's px, where the command tells.
		let mut units = [None; FOLD_UNITS];
		let mut count = 0;
		let mut clips = 0_usize;
		let mut next = at + 1;
		while next < end - 1 {
			let i = next;
			next += 1;
			let (scene, cmd) = read(i);
			let (bounds, fadable) = match cmd {
				Cmd::PushClip(..) | Cmd::PushPathClip { .. } => {
					clips += 1;
					continue;
				},
				Cmd::PopClip => {
					// One the raster's own surface would ignore.
					clips = clips.checked_sub(1)?;
					continue;
				},
				Cmd::PopLayer => return None,
				Cmd::PushLayer(inner) => {
					// A nested layer composites as one draw; blending it with
					// the group's content alone needs the group's raster.
					next = self.damage.hashes.end[i];
					let inner = scene.data.layer(*inner);
					if inner.blend != BlendMode::Normal {
						return None;
					}
					// Only a fading group needs proof that its draws don't
					// overlap. A custom filter can spread outside these bounds.
					let bounds = if fades
						&& !inner
							.filters
							.iter()
							.any(|f| matches!(f, Filter::Custom { .. }))
					{
						let (_, transform) = sh.slots.values(inner);
						let spread = inner.bounds.outset(filter_margin(&inner.filters));
						project_bounds(transform, &spread)
					} else {
						None
					};
					(bounds, true)
				},
				Cmd::Fill { rect, paint, .. }
				| Cmd::Ring { rect, paint, .. }
				| Cmd::Mask { rect, paint, .. } => (Some(*rect), solid(paint)),
				Cmd::Border { rect, .. } | Cmd::Image { rect, .. } | Cmd::Fragment { rect, .. } => {
					(Some(*rect), true)
				},
				Cmd::FillShape { shape, paint } => {
					(fades.then(|| scene.data.shape(*shape).bounds()), solid(paint))
				},
				Cmd::Shadow { .. } => (None, true),
				Cmd::Glyphs { paint, .. }
				| Cmd::GlyphsEffects { paint, .. }
				| Cmd::FillPath { paint, .. }
				| Cmd::StrokePath { paint, .. }
				| Cmd::Stroke { paint, .. } => (None, solid(paint)),
				_ => (None, false),
			};
			if count == most || (fades && !fadable) {
				return None;
			}
			if let Some(unit) = units.get_mut(count) {
				*unit = bounds;
			}
			count += 1;
		}
		if fades && count > 1 {
			// Apart by more than their antialiased edges.
			let pad = 1.0 / scale;
			for (i, a) in units[..count].iter().enumerate() {
				let a = (*a)?.outset(pad);
				for b in &units[i + 1..count] {
					if a.intersects(&(*b)?) {
						return None;
					}
				}
			}
		}
		Some(Vec2::new(tx, ty))
	}

	/// Plans `layer`, which [`Self::folded`] found to need no raster, as
	/// part of `parent`: its commands (up to its pop) draw there with their
	/// px moved to `shift`, within `bounds` (local px: the layer's, or the
	/// texels a raster of it would have held) and under its clips, with its
	/// `opacity`, at its glyph density. Their items are told apart by where
	/// the layer lands and how it fades, which their own hashes (relative to
	/// its anchor) leave out.
	pub(super) fn plan_folded(
		&mut self,
		cx: &mut Cx<'_>,
		sh: &mut Access<'_>,
		cursor: &mut usize,
		parent: &mut Surf,
		layer: &Layer,
		bounds: &Rect,
		shift: Vec2,
		opacity: f32,
		glyph_scale: f32,
	) {
		let outer = (parent.offset, parent.anchor, parent.glyph_scale, parent.alpha);
		let clips = parent.clips.len();
		let first = self.surfaces.items.get(parent.depth).map_or(0, Vec::len);
		let anchor = crate::damage::anchor(layer);
		let landed = [anchor[0] + shift[0], anchor[1] + shift[1]];
		let placed = [landed[0] - parent.anchor[0], landed[1] - parent.anchor[1]];
		parent.offset = shift;
		parent.anchor = Vec2::from(landed);
		parent.glyph_scale = glyph_scale;
		parent.alpha *= opacity;
		let how = hash_of(&(parent.alpha, placed));
		// What the raster would leave out: content past the layer's bounds,
		// clip and shape.
		let moved = |r: &Rect| *r + shift;
		self.push_clip(parent, moved(bounds), Radii::ZERO);
		if let Some((r, radii)) = &layer.clip {
			self.push_clip(parent, moved(r), *radii);
		}
		if let Some(shape) = &layer.shape {
			self.push_shape_clip(parent, shape);
		}
		self.plan_cmds(cx, sh, cursor, parent, false);
		parent.clips.truncate(clips);
		(parent.offset, parent.anchor, parent.glyph_scale, parent.alpha) = outer;
		parent.pending = None;
		if let Some(items) = self.surfaces.items.get_mut(parent.depth) {
			for (_, hash) in items.iter_mut().skip(first) {
				*hash = mix(*hash, how);
			}
		}
	}
}

/// Guard texels and interior stride of an image split into textures of at
/// most `max_dim` texels per side, for drawing deferred images. The
/// guard repeats each neighbor's edge texels, so bilinear taps and the first
/// mip levels near a seam read what one texture would (exactly through level
/// `log2(guard) - 1`, 8 at the usual 16384 limit) and source coverage stays
/// whole there until a device pixel spans `2 * guard` texels. A power-of-two
/// guard dividing the stride keeps every texture origin on mip block bounds.
fn image_tiles(max_dim: u32) -> (u32, u32) {
	let guard = 1 << (max_dim / 32).max(2).ilog2();
	(guard, (max_dim.saturating_sub(2 * guard) / guard * guard).max(1))
}

/// Interior texel spans `[start, end)` along an image axis of `size` texels:
/// the whole axis when one texture holds it, else `stride`-texel spans.
fn tile_spans(size: u32, max_dim: u32, stride: u32) -> impl Iterator<Item = (u32, u32)> {
	let stride = if size <= max_dim { size } else { stride };
	(0..size)
		.step_by(stride as usize)
		.map(move |start| (start, (start + stride).min(size)))
}

/// The `size` texels at `origin` of an image's rows, borrowed when they are
/// the whole image.
fn tile_texels<'a>(
	image: &DeferredImage<'a>,
	[x, y]: [u32; 2],
	[w, h]: [u32; 2],
) -> Cow<'a, [stencil_color::PremulRgba8]> {
	if [w, h] == image.size {
		return Cow::Borrowed(image.pixels);
	}
	let (stride, x, w) = (image.size[0] as usize, x as usize, w as usize);
	let mut texels = Vec::with_capacity(w * h as usize);
	for row in y as usize..(y + h) as usize {
		let start = row * stride + x;
		texels.extend_from_slice(&image.pixels[start..start + w]);
	}
	Cow::Owned(texels)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		GlyphImage, GlyphSource, Gpu,
		atlas::{AtlasGeometry, GlyphPass},
	};

	struct TestGlyphs {
		side: u32,
	}

	impl GlyphSource for TestGlyphs {
		fn rasterize(&mut self, key: GlyphKey) -> Option<GlyphImage> {
			if key.0 == 999 {
				return None;
			}
			Some(GlyphImage {
				width: self.side,
				height: self.side,
				data: vec![255; (self.side * self.side) as usize],
				..Default::default()
			})
		}
	}

	#[test]
	fn glyph_l1_cache_hits_and_invalidates_on_epoch_absent_and_atlas_switch() {
		let gpu = Gpu::new().unwrap();
		let mut atlas_a = Atlas::new(&gpu.device, AtlasGeometry::default());
		let mut atlas_b = Atlas::new(&gpu.device, AtlasGeometry::default());
		let mut src_a = TestGlyphs { side: 6 };
		let mut pass_a = GlyphPass::serial(&mut src_a);
		let placed_a = atlas_a.get(&gpu, &mut pass_a, GlyphKey(42), 1).unwrap();
		assert!(atlas_a.get(&gpu, &mut pass_a, GlyphKey(999), 1).is_none());

		let mut cache = GlyphL1Cache::new();
		let tag = cache.prepare(atlas_a.id(), atlas_a.epoch(), atlas_a.textures());
		// Miss -> populates L1; second lookup hits L1 with identical slot.
		assert!(matches!(
			cache.lookup(&atlas_a, tag, GlyphKey(42)),
			Lookup::Placed(s) if (s.page, s.x, s.y, s.w, s.h) == (placed_a.page, placed_a.x, placed_a.y, placed_a.w, placed_a.h)
		));
		assert!(matches!(
			cache.lookup(&atlas_a, tag, GlyphKey(42)),
			Lookup::Placed(s) if (s.page, s.x, s.y, s.w, s.h) == (placed_a.page, placed_a.x, placed_a.y, placed_a.w, placed_a.h)
		));
		// Inkless glyphs cache cleanly too.
		assert!(matches!(cache.lookup(&atlas_a, tag, GlyphKey(999)), Lookup::Inkless));
		assert!(matches!(cache.lookup(&atlas_a, tag, GlyphKey(999)), Lookup::Inkless));

		// Absent glyphs are never cached: placing one without bumping epoch is
		// observed immediately.
		assert!(matches!(cache.lookup(&atlas_a, tag, GlyphKey(77)), Lookup::Absent));
		let placed_77 = atlas_a.get(&gpu, &mut pass_a, GlyphKey(77), 1).unwrap();
		let tag_same = cache.prepare(atlas_a.id(), atlas_a.epoch(), atlas_a.textures());
		assert_eq!(tag_same, tag);
		assert!(matches!(
			cache.lookup(&atlas_a, tag_same, GlyphKey(77)),
			Lookup::Placed(s) if (s.x, s.y, s.w, s.h) == (placed_77.x, placed_77.y, placed_77.w, placed_77.h)
		));

		// Epoch bump via clear invalidates stale slots in O(1).
		atlas_a.clear();
		let tag_cleared = cache.prepare(atlas_a.id(), atlas_a.epoch(), atlas_a.textures());
		assert_ne!(tag_cleared, tag);
		assert!(matches!(cache.lookup(&atlas_a, tag_cleared, GlyphKey(42)), Lookup::Absent));

		// Switching Atlas instance invalidates even if epoch/textures match.
		let mut src_b = TestGlyphs { side: 10 };
		let mut pass_b = GlyphPass::serial(&mut src_b);
		let placed_b = atlas_b.get(&gpu, &mut pass_b, GlyphKey(42), 2).unwrap();
		let tag_b = cache.prepare(atlas_b.id(), atlas_b.epoch(), atlas_b.textures());
		assert_ne!(tag_b, tag_cleared);
		assert!(matches!(
			cache.lookup(&atlas_b, tag_b, GlyphKey(42)),
			Lookup::Placed(s) if (s.w, s.h) == (placed_b.w, placed_b.h)
		));

		// Recreating an Atlas in place (ABA safety across threads/renderers)
		// produces a fresh id and invalidates even with identical epoch/textures.
		let old_id = atlas_b.id();
		atlas_b = Atlas::new(&gpu.device, AtlasGeometry::default());
		assert!(atlas_b.id() > old_id);
		let tag_recreated = cache.prepare(atlas_b.id(), atlas_b.epoch(), atlas_b.textures());
		assert_ne!(tag_recreated, tag_b);
		assert!(matches!(cache.lookup(&atlas_b, tag_recreated, GlyphKey(42)), Lookup::Absent));
	}
}
