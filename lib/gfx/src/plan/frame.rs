//! Frame planning: entry points, deferral, damage, surfaces and command walk.

use super::*;

impl Canvas {
	/// Plans `scene` into `self.bufs.ops` for `view` after its prepass
	/// ([`Canvas::prepare`]: content hashes, glyphs in the atlas),
	/// compositing the canvases of the fragments it references from `frags`
	/// (`me`: the fragment this canvas draws, if any). Reads the shared
	/// state only, except where `sh` grants write
	/// access (deferred rasters and render nodes, planned on the caller's
	/// thread).
	pub(crate) fn plan(
		&mut self,
		sh: &mut Access<'_>,
		device: &gpu::Device,
		frags: &FragViews,
		me: Option<FragmentId>,
		scene: &Scene,
		mut view: View,
	) {
		let View { px: [w, h], scale, device: device_scale, clear, clip, window, drawable } = view;
		let key = view_key(&view);
		#[cfg(any(target_os = "macos", target_os = "ios"))]
		self.rouse();
		self.replay.reset();
		// Skip top-level leaf tracking whenever the scene has backdrop-reading
		// layers: `leaves.on` is disabled under backdrops anyway, so collecting
		// leaves into `self.leaves.cur` would only waste HashMap work.
		self
			.leaves
			.begin(me.is_some() && drawable.is_none() && !self.damage.hashes.backdrops);
		self.timings.created = 0;
		self.timings.backdrops = 0;
		self.bufs.missing = 0;
		#[cfg(native)]
		{
			self.bufs.skipped_pipelines = false;
		}
		self.bufs.turbulence_passes.clear();
		#[cfg(feature = "custom-gpu")]
		self.bufs.node_passes.clear();
		self.caches.path_tiles.begin();
		self.bufs.prim_count = 0;
		let runs = &mut self.bufs.runs;
		runs.cursor = 0;
		std::mem::swap(&mut runs.clips, &mut runs.prev_clips);
		runs.clips.clear();
		// Before a moved window can carry old tiles over, or we clear
		// its old items, materialize a deferred root baseline if needed.
		if let Some((origin, old_scale, px)) = self.damage.pending_tiles.take()
			&& !self.damage.full_redraw
			&& (window.is_some() || (px == [w, h] && scale == old_scale))
		{
			crate::damage::tile_hashes(
				&self.surfaces.items[0],
				origin,
				old_scale,
				px,
				0,
				&mut self.damage.tiles,
			);
		}
		std::mem::swap(&mut self.bufs.layers, &mut self.bufs.prev_layers);
		self.bufs.layers.clear();
		self.bufs.comps.clear();
		self.bufs.data.clear();
		self.bufs.globals.clear();
		self.bufs.fparams.clear();
		self.bufs.ops.clear();
		self.bufs.senses.clear();
		self.targets.sense = None;
		let root = Tex::Frame;
		let c = clear.clamp().premultiply();
		let held = self.frame.frame_target.as_ref().map(|t| [t.w, t.h]);
		self.frame.frame_dims = view.frame_dims(sh, held);
		let defer_blank = drawable.is_none() && me.is_some() && c.0[3] == 0.0;
		if drawable.is_none() && !defer_blank {
			self.ensure_frame(sh, device, view);
		}
		// Leaves drawn by the last plan of this view into this frame are
		// deferred (`Leaves`): its tiles and items describe what the frame
		// shows. Not under backdrops, which read what is drawn so far.
		self.leaves.on = self.leaves.track
			&& !self.damage.full_redraw
			&& !self.damage.hashes.backdrops
			&& self.leaves.view == Some(key)
			&& !self.leaves.prev.is_empty();
		#[cfg(test)]
		{
			self.leaves.on &= !self.leaves.whole;
		}
		let mut fill = FParams::new(fmode::FILL);
		fill.v[0] = clear.clamp().premultiply().0;
		self.bufs.clear_params = self.push_fparams(fill);
		// A fragment canvas's frame holds its window: the root surface starts
		// there, and everything outside it is culled.
		let origin = Vec2::from(window.map_or_default(|v| v.at.map(|t| t as f32 / scale)));
		let mut surf = self.new_surf(sh, root, origin, [w, h], scale, c, 0);
		// Glyph keys and bearings are baked at the frame's device density
		// (a fragment's canvas may raster below it, like a scaled layer).
		surf.glyph_scale = device_scale;
		#[cfg(windows)]
		{
			surf.lcd = scale == device_scale && window.is_none_or(|w| w.lcd);
			surf.lcd_opaque = (surf.lcd && c.0[3] == 1.0).then_some(surf.bounds);
		}
		self.damage.root_reads.clear();
		self.surfaces.read_mid.clear();
		self.surfaces.read_mid.push(false);
		self.surfaces.blend_scratch = None;
		if self.surfaces.items.is_empty() {
			self.surfaces.items.push(Vec::new());
		}
		self.surfaces.items[0].clear();
		if self.surfaces.nested.is_empty() {
			self.surfaces.nested.push(Vec::new());
		}
		self.surfaces.nested[0].clear();
		self.surfaces.hold = 0;
		self.surfaces.chain.clear();
		self.surfaces.chain.push(ChainSurf {
			target: root,
			origin,
			extent: [w, h],
			scale,
			to_parent: Mat4::IDENTITY,
			see_through: false,
			anchor: Vec2::splat(0.0),
		});
		if let Some(r) = clip {
			self.push_clip(&mut surf, r, Radii::ZERO);
		}
		let mut cx = Cx { device, scene, scale: device_scale, frags, me };
		let mut cursor = 0;
		let span = tracing::trace_span!("plan_cmds", commands = scene.command_count()).entered();
		self.plan_cmds(&mut cx, sh, &mut cursor, &mut surf, true);
		self.flush_backdrops(&cx, sh, &mut surf);
		let damaged = self.plan_deferred(&cx, sh, &mut surf, [w, h], origin, scale);
		self.bufs.prims.truncate(self.bufs.prim_count);
		self.bufs.runs.entries.truncate(self.bufs.runs.cursor);
		self.emit(surf);
		let blank_fragment = defer_blank && self.blank();
		if defer_blank {
			if blank_fragment {
				self.retire_blank_frame();
			} else {
				self.ensure_frame(sh, device, view);
			}
		} else if let Some(origin) = drawable {
			// A fresh drawable can serve as the frame only if the last pass
			// completely defines it and preceding work never touches it.
			view.drawable = match self.bufs.ops.split_last() {
				Some((Op::Pass { target: Tex::Frame, globals, clear: Some(_), draws, .. }, prefix))
					if draws.iter().all(|d| d.tex != root)
						&& !prefix.iter().any(|op| op_touches(op, root)) =>
				{
					self.bufs.globals[*globals as usize / SLOT as usize].viewport =
						Vec2::new(origin[0] as f32, origin[1] as f32);
					Some(origin)
				},
				_ => None,
			};
			self.ensure_frame(sh, device, view);
		}
		drop(span);
		if !blank_fragment {
			if !damaged {
				let _span = tracing::trace_span!("damage").entered();
				self.damage([w, h], origin, scale, me.is_some());
			}
			self.plan_msaa(sh, device);
		}
		self.leaves.view = self.leaves.track.then_some(key);
		// Replayable while it drew only into its frame, from targets that
		// outlive the frame.
		#[cfg(feature = "custom-gpu")]
		let nodes = self.bufs.node_passes.is_empty();
		#[cfg(not(feature = "custom-gpu"))]
		let nodes = true;
		let framed = self.bufs.ops.iter().all(|op| {
			matches!(op, Op::Pass { target: Tex::Frame, draws, .. } if draws.iter().all(|d| {
				matches!(d.tex, Tex::Dummy | Tex::Image(_) | Tex::Fragment(_) | Tex::Cache(_))
			}))
		});
		let r = &mut self.replay;
		r.ok &= me.is_some()
			&& view.drawable.is_none()
			&& self.bufs.missing == 0
			&& self.damage.root_reads.is_empty()
			&& self.bufs.turbulence_passes.is_empty()
			&& nodes
			&& framed;
		r.view = key;
		r.epoch = sh.atlas.epoch();
		r.binds = bind_epoch(sh);
		r.samples = sh.pipes.passes().samples;
		if r.ok {
			r.record_slots(scene.own_slots(), &sh.slots);
		}
	}

	/// Replays the last plan for `view` instead of planning `scene` again
	/// ([`Replay`]): `scene` is the recording it planned, and only what the
	/// canvases it composites at the top level show, or the opacity and place
	/// ([`can_patch_translation`]) of slotted layers it composites at the top
	/// level, may have changed. Their
	/// items (and composites) are patched as a plan would record them, the
	/// damage follows from the items, and the ops, instances and data stand
	/// (the frame data too, unless [`Replay::patched`]). False, with nothing
	/// changed, when that does not hold: the canvas then plans.
	pub(crate) fn replay_plan(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		frags: &FragViews,
		scene: &Scene,
		view: View,
	) -> bool {
		let r = &self.replay;
		// A full redraw follows caches reset (`drop_rasters`): plan.
		if !r.ok
			|| self.damage.full_redraw
			|| r.view != view_key(&view)
			|| r.epoch != sh.atlas.epoch()
			|| r.binds != bind_epoch(sh)
			|| r.samples != sh.pipes.passes().samples
		{
			return false;
		}
		// A slot whose value changed may drive only layers composited from a
		// raster at the top level; `r.slots` holds the ones that also drive
		// other layers.
		for &(slot, was) in &r.slots {
			if sh.slots.hash(slot) != was {
				return false;
			}
		}
		let View { px, scale, window, clip, .. } = view;
		let origin = Vec2::from(window.map_or_default(|v| v.at.map(|t| t as f32 / scale)));
		let frame_bounds =
			Rect::from_origin_size(origin, Size::new(px[0] as f32 / scale, px[1] as f32 / scale));
		let safe_bounds = clip.map_or(frame_bounds, |c| frame_bounds.intersect(&c));
		let root_clip_hash = clip.map_or(0, |r| mix(0, hash_of(&(r, Radii::ZERO))));
		// Opacity changes always replay (without ceasing to show or turning
		// opaque, which a plan could fold). Exact whole-texel 2D translations
		// of unclipped, uncropped, unfiltered normal-blend layers also replay
		// by patching the composite matrix, draw bounds and item rects.
		for site in &r.sites {
			let Some((scene, Cmd::PushLayer(layer))) = scene.get_command(site.cmd) else {
				return false;
			};
			let layer = sh.slots.resolve(scene.data.layer(*layer));
			let opacity = opacity_of(&layer);
			if opacity <= 0.0 || (site.opacity < 1.0 && opacity >= 1.0) {
				return false;
			}
			if layer.transform != site.transform
				&& !can_patch_translation(
					site,
					&layer,
					&self.bufs.comps[site.comp],
					scale,
					safe_bounds,
					root_clip_hash,
				) {
				return false;
			}
		}
		for u in &r.uses {
			let Some(p) = frags.get(u.id).filter(|p| !p.blank) else {
				return false;
			};
			let seen = Composited::of(p);
			if !seen.placed_alike(&u.seen)
				|| r.tiles[u.tiles.clone()]
					.iter()
					.any(|&t| t as usize >= p.tiles.len())
			{
				return false;
			}
		}
		let _span = tracing::trace_span!("replay", commands = scene.command_count()).entered();
		// Patch the items (and composites), noting what they held and which
		// item rects actually changed so damage only rehashes dirty tiles.
		let Replay { uses, tiles, sites, hashes, undo, undo_comps, .. } = &mut self.replay;
		undo.clear();
		undo_comps.clear();
		let mut dirty_rects: Vec<Rect> = Vec::new();
		let mut undo_rects: Vec<(usize, Rect)> = Vec::new();
		let mut undo_comp_m: Vec<(usize, Mat4)> = Vec::new();
		let mut undo_draws: Vec<(usize, usize, Rect)> = Vec::new();
		let mut site_updates: Vec<(usize, f32, Mat4, u64)> = Vec::new();
		let items = &mut self.surfaces.items[0];
		let comps = &mut self.bufs.comps;
		let ops = &mut self.bufs.ops;
		for u in uses.iter() {
			let Some(p) = frags
				.get(u.id)
				.filter(|p| p.generation != u.seen.generation)
			else {
				continue;
			};
			for (at, &t) in u.items.clone().zip(&tiles[u.tiles.clone()]) {
				let next = mix(p.tiles[t as usize], u.how);
				if next != items[at].1 {
					undo.push((at, items[at].1));
					items[at].1 = next;
					dirty_rects.push(items[at].0);
				}
			}
		}
		for (site_idx, site) in sites.iter().enumerate() {
			let Some((scene, Cmd::PushLayer(layer))) = scene.get_command(site.cmd) else {
				continue;
			};
			let layer = sh.slots.resolve(scene.data.layer(*layer));
			let opacity = opacity_of(&layer);
			let opacity_changed = opacity.to_bits() != site.opacity.to_bits();
			let transform_changed = layer.transform != site.transform;
			if !opacity_changed && !transform_changed {
				continue;
			}
			// What `plan_layer` composites and records, at the new opacity /
			// translation.
			if opacity_changed {
				undo_comps.push((site.comp, comps[site.comp].params[0]));
				comps[site.comp].params[0] = opacity;
			}
			let delta = Vec2::new(
				layer.transform.w_axis.x - site.transform.w_axis.x,
				layer.transform.w_axis.y - site.transform.w_axis.y,
			);
			let next_placed = if transform_changed {
				undo_comp_m.push((site.comp, comps[site.comp].m));
				comps[site.comp].m.w_axis.x += delta.x;
				comps[site.comp].m.w_axis.y += delta.y;
				let comp_u32 = site.comp as u32;
				'find_draw: for (op_idx, op) in ops.iter_mut().enumerate() {
					if let Op::Pass { draws, .. } = op {
						for (draw_idx, d) in draws.iter_mut().enumerate() {
							if d.pipe.composites() && d.range.contains(&comp_u32) {
								undo_draws.push((op_idx, draw_idx, d.bounds));
								let start = d.range.start as usize;
								let mut new_bounds = project_bounds(&comps[start].m, &comps[start].quad)
									.unwrap_or(frame_bounds);
								for c in &comps[start + 1..d.range.end as usize] {
									let b = project_bounds(&c.m, &c.quad).unwrap_or(frame_bounds);
									new_bounds = new_bounds.union(&b);
								}
								d.bounds = new_bounds;
								break 'find_draw;
							}
						}
					}
				}
				let h = mix(
					site.placed,
					hash_of(&(
						u64::from(layer.transform.w_axis.x.to_bits()),
						u64::from(layer.transform.w_axis.y.to_bits()),
					)),
				);
				if h == site.placed {
					h.wrapping_add(1)
				} else {
					h
				}
			} else {
				site.placed
			};
			let how = mix(next_placed, composite_look(&layer, &sh.images));
			let mut inside = hashes[site.hashes.clone()].iter();
			for (k, at) in site.items.clone().enumerate() {
				let hash = match site.key {
					Some(key) if k == 0 => mix(key, mix(how, site.clip)),
					_ => {
						let Some(&h) = inside.next() else {
							break;
						};
						mix(mix(h, how), site.clip)
					},
				};
				if transform_changed {
					let old_rect = items[at].0;
					let new_rect = old_rect + delta;
					undo_rects.push((at, old_rect));
					items[at].0 = new_rect;
					dirty_rects.push(old_rect);
					dirty_rects.push(new_rect);
				}
				if hash != items[at].1 {
					undo.push((at, items[at].1));
					items[at].1 = hash;
					if !transform_changed {
						dirty_rects.push(items[at].0);
					}
				}
			}
			site_updates.push((site_idx, opacity, layer.transform, next_placed));
		}
		// The damage of the patched items, unless it reaches leaves the last
		// (partial) plan left out: they have no draws to redraw it with.
		let tile_len = px[0].div_ceil(crate::damage::TILE) as usize
			* px[1].div_ceil(crate::damage::TILE) as usize;
		let (redraw, tiles_updated) =
			if self.damage.tiles.len() == tile_len && self.damage.root_reads.is_empty() {
				let mut rects = self
					.damage
					.redraw
					.take()
					.unwrap_or_else(|| std::mem::take(&mut self.damage.rect_scratch));
				rects.clear();
				if dirty_rects.is_empty() {
					(Some(rects), false)
				} else {
					let updated = crate::damage::tile_hashes_dirty(
						&self.surfaces.items[0],
						&dirty_rects,
						origin,
						scale,
						px,
						0,
						&self.damage.tiles,
						&mut self.damage.tile_scratch,
					);
					if updated {
						crate::damage::damaged_tiles(
							&self.damage.tiles,
							&self.damage.tile_scratch,
							px,
							&mut rects,
							&mut self.damage.damage_scratch,
						);
						crate::damage::normalize(&mut rects);
						crate::damage::whole_if_most(&mut rects, px);
					}
					(Some(rects), updated)
				}
			} else {
				(self.damage_rects(px, origin, scale, self.damage.full_redraw), true)
			};
		let kept = &self.leaves.kept_bounds;
		let clash = !kept.is_empty()
			&& redraw.as_ref().is_none_or(|rects| {
				rects_union(rects).is_some_and(|u| {
					kept.iter().any(|b| {
						crate::canvas::bounds_reach(b, origin, scale, u)
							&& (rects.len() == 1
								|| rects
									.iter()
									.any(|&r| crate::canvas::bounds_reach(b, origin, scale, r)))
					})
				})
			});
		if clash {
			for &(at, hash) in self.replay.undo.iter().rev() {
				self.surfaces.items[0][at].1 = hash;
			}
			for (at, rect) in undo_rects.into_iter().rev() {
				self.surfaces.items[0][at].0 = rect;
			}
			for &(at, opacity) in self.replay.undo_comps.iter().rev() {
				self.bufs.comps[at].params[0] = opacity;
			}
			for (at, m) in undo_comp_m.into_iter().rev() {
				self.bufs.comps[at].m = m;
			}
			for (op_idx, draw_idx, bounds) in undo_draws.into_iter().rev() {
				if let Some(Op::Pass { draws, .. }) = self.bufs.ops.get_mut(op_idx)
					&& let Some(d) = draws.get_mut(draw_idx)
				{
					d.bounds = bounds;
				}
			}
			// The plan to come decides its damage against the tiles as shown.
			if let Some(rects) = redraw {
				self.damage.rect_scratch = rects;
			}
			return false;
		}
		self.damage.full_redraw = false;
		self.damage.redraw = redraw;
		self.timings.full_redraw = self.damage.redraw.is_none();
		if tiles_updated {
			std::mem::swap(&mut self.damage.tiles, &mut self.damage.tile_scratch);
		}
		// What the patched plan read.
		let Replay { uses, sites, undo_comps, patched, .. } = &mut self.replay;
		for u in uses.iter_mut() {
			if let Some(p) = frags.get(u.id) {
				u.seen.generation = p.generation;
			}
		}
		for (site_idx, opacity, transform, placed) in site_updates {
			sites[site_idx].opacity = opacity;
			sites[site_idx].transform = transform;
			sites[site_idx].placed = placed;
		}
		*patched = !undo_comps.is_empty() || !undo_comp_m.is_empty();
		self.timings.created = 0;
		self.timings.backdrops = 0;
		// The cached rasters it composites stay for the frames after.
		let nested = std::mem::take(&mut self.surfaces.nested[0]);
		for &key in &nested {
			self.keep(sh, key);
		}
		self.surfaces.nested[0] = nested;
		self.replan_msaa(sh, device);
		true
	}

	/// Ends a partial plan's walk ([`Leaves::on`]): decides the damage from
	/// the items (the deferred leaves' included), then plans the deferred
	/// leaves the damage reaches into their segments, in paint order (all
	/// of them when a backdrop reads the root surface). Returns whether it
	/// decided the damage, as it does when something was deferred.
	pub(super) fn plan_deferred(
		&mut self,
		cx: &Cx<'_>,
		sh: &Shared,
		surf: &mut Surf,
		px: [u32; 2],
		origin: Vec2,
		scale: f32,
	) -> bool {
		if self.leaves.deferred.is_empty() {
			return false;
		}
		{
			let _span = tracing::trace_span!("damage").entered();
			self.damage(px, origin, scale, cx.me.is_some());
		}
		let all = !self.damage.root_reads.is_empty()
			|| self.surfaces.read_mid.first().copied().unwrap_or(true);
		let redraw_union = (!all)
			.then(|| self.damage.redraw.as_deref().and_then(rects_union))
			.flatten();
		let deferred = std::mem::take(&mut self.leaves.deferred);
		let mut segs = std::mem::replace(&mut surf.segs, std::mem::take(&mut self.leaves.segs));
		let clips = std::mem::take(&mut surf.clips);
		for d in &deferred {
			let reached = all
				|| self.damage.redraw.as_ref().is_none_or(|rects| {
					redraw_union.is_some_and(|u| {
						crate::canvas::bounds_reach(&d.bounds, origin, scale, u)
							&& (rects.len() == 1
								|| rects
									.iter()
									.any(|&r| crate::canvas::bounds_reach(&d.bounds, origin, scale, r)))
					})
				});
			if !reached {
				self.leaves.kept += 1;
				self.leaves.kept_bounds.push(d.bounds);
				continue;
			}
			self.leaves.redrawn += 1;
			std::mem::swap(&mut surf.clips, &mut self.leaves.clips[d.clips]);
			surf
				.segs
				.push(Seg::Draws(std::mem::take(&mut self.leaves.draws)));
			surf.pending = None;
			let missing = self.bufs.missing;
			#[cfg(windows)]
			{
				surf.lcd_opaque = d.lcd_opaque;
			}
			self.plan_leaf(cx.scene.command(d.at), sh, surf, d.at);
			std::mem::swap(&mut surf.clips, &mut self.leaves.clips[d.clips]);
			surf.pending = None;
			surf.missing = false;
			if self.bufs.missing != missing {
				// Its item stood for it drawn whole: drawn without glyphs the
				// atlas had no room for, the next plan redraws everything and
				// plans it again.
				self.damage.full_redraw = true;
				self.leaves.cur.remove(&d.key);
			}
			let mut drawn = match surf.segs.pop() {
				Some(Seg::Draws(drawn)) => drawn,
				_ => Vec::new(),
			};
			debug_assert!(surf.segs.is_empty(), "a leaf plans into one draw segment");
			if let Some(Seg::Draws(into)) = segs.get_mut(d.seg) {
				#[expect(
					clippy::iter_with_drain,
					reason = "drain keeps `drawn`'s allocation, reused as `self.leaves.draws`"
				)]
				for draw in drawn.drain(..) {
					append_draw(into, draw.pipe, draw.tex, draw.range, draw.bounds);
				}
			}
			self.leaves.draws = drawn;
		}
		self.leaves.segs = std::mem::replace(&mut surf.segs, segs);
		surf.clips = clips;
		self.leaves.deferred = deferred;
		true
	}

	/// Decides this frame's redraw of the persistent frame: tiles whose drawn
	/// items changed, plus every root region a recomputed backdrop filter
	/// reads (it must see this frame's pixels there), or all of the frame
	/// when that is most of it ([`crate::damage::whole_if_most`]). `origin`
	/// is the logical px at the frame's top-left.
	pub(super) fn damage(&mut self, px: [u32; 2], origin: Vec2, scale: f32, published: bool) {
		let full = std::mem::take(&mut self.damage.full_redraw);
		if full && !published {
			// No parent samples this canvas's tiles. Its root items remain
			// intact between plans; do not hash a full redraw on its critical
			// path (or at all when another full redraw supersedes it).
			self.damage.pending_tiles = Some((origin, scale, px));
			self.damage.tiles.clear();
			if let Some(rects) = self.damage.redraw.take() {
				self.damage.rect_scratch = rects;
			}
			self.timings.full_redraw = true;
			return;
		}
		self.damage.redraw = self.damage_rects(px, origin, scale, full);
		self.timings.full_redraw = self.damage.redraw.is_none();
		std::mem::swap(&mut self.damage.tiles, &mut self.damage.tile_scratch);
	}

	/// [`Self::damage`] without deciding it: the root items' tile hashes go
	/// to `tile_scratch`, and the redraw is returned (`None`, all of it,
	/// when `full`). The last redraw's buffer is reused.
	pub(super) fn damage_rects(
		&mut self,
		[w, h]: [u32; 2],
		origin: Vec2,
		scale: f32,
		full: bool,
	) -> Option<Vec<[u32; 4]>> {
		crate::damage::tile_hashes(
			&self.surfaces.items[0],
			origin,
			scale,
			[w, h],
			0,
			&mut self.damage.tile_scratch,
		);
		let mut rects = self
			.damage
			.redraw
			.take()
			.unwrap_or_else(|| std::mem::take(&mut self.damage.rect_scratch));
		rects.clear();
		if full {
			self.damage.rect_scratch = rects;
			None
		} else {
			crate::damage::damaged_tiles(
				&self.damage.tiles,
				&self.damage.tile_scratch,
				[w, h],
				&mut rects,
				&mut self.damage.damage_scratch,
			);
			for r in &self.damage.root_reads {
				let r = *r - origin;
				let x0 = (r.x * scale - 1.0).floor().clamp(0.0, w as f32) as u32;
				let y0 = (r.y * scale - 1.0).floor().clamp(0.0, h as f32) as u32;
				let x1 = (r.right() * scale + 1.0).ceil().clamp(0.0, w as f32) as u32;
				let y1 = (r.bottom() * scale + 1.0).ceil().clamp(0.0, h as f32) as u32;
				if x1 > x0 && y1 > y0 {
					rects.push([x0, y0, x1 - x0, y1 - y0]);
				}
			}
			crate::damage::normalize(&mut rects);
			crate::damage::whole_if_most(&mut rects, [w, h]);
			Some(rects)
		}
	}

	/// What a backdrop filter in `parent` (the top of the chain) reads when
	/// the parent is see-through: draws (in the parent's logical px)
	/// composing the backdrop root's content so far (and any see-through
	/// surface between), then the parent's own content. Its draws can replay
	/// without splitting the parent's passes unless they include a blend
	/// that needs its destination. `None` when the parent's target alone
	/// holds the backdrop.
	pub(super) fn see_through_draws(
		&mut self,
		parent: &Surf,
		root: usize,
		maps: &[Mat4],
	) -> Option<Vec<Draw>> {
		let n = self.surfaces.chain.len() - 1;
		if !self.surfaces.chain[n].see_through {
			return None;
		}
		let mut draws = Vec::new();
		let (mask_kind, mask_geo, mask_base, mask_n) = self.push_mask(None, Vec2::ZERO);
		let end = n + usize::from(parent.blended);
		for (i, &m) in (root..end).zip(maps) {
			let s = self.surfaces.chain[i];
			// Surfaces between the backdrop root and the parent are read
			// mid-render, so their passes must stay in order.
			if let Some(flag) = self.surfaces.read_mid.get_mut(i) {
				*flag = true;
			}
			let src = Rect::new(
				s.origin.x,
				s.origin.y,
				s.extent[0] as f32 / s.scale,
				s.extent[1] as f32 / s.scale,
			);
			let dims = self.dims_of(s.target);
			let comp = Comp {
				m,
				quad: src,
				src,
				shape: Rect::ZERO,
				sr0: [0.0; 4],
				sr1: [0.0; 4],
				mask: mask_geo,
				params: [1.0, 0.0, row_bits(NONE), mask_kind],
				extra: [
					s.extent[0] as f32 / dims[0] as f32,
					s.extent[1] as f32 / dims[1] as f32,
					mask_base,
					mask_n,
				],
			};
			let idx = self.bufs.comps.len() as u32;
			self.bufs.comps.push(comp);
			// No shape, no clip: never a ShapeSet or retained path.
			let bounds = project_bounds(&m, &src).unwrap_or(parent.bounds);
			append_draw(&mut draws, Pipe::CompPathless, s.target, idx..idx + 1, bounds);
		}
		if !parent.blended {
			for seg in &parent.segs {
				if let Seg::Draws(parent_draws) = seg {
					for d in parent_draws {
						append_draw(&mut draws, d.pipe, d.tex, d.range.clone(), d.bounds);
					}
				}
			}
		}
		Some(draws)
	}

	pub(super) fn new_surf(
		&mut self,
		sh: &Shared,
		target: Tex,
		origin: Vec2,
		extent: [u32; 2],
		scale: f32,
		clear: PremulRgba,
		depth: usize,
	) -> Surf {
		let size = [extent[0] as f32, extent[1] as f32];
		let edge = sh.edge;
		let globals = self.push_globals(Globals {
			origin,
			size: Size::new(extent[0] as f32, extent[1] as f32),
			scale,
			edge,
			viewport: Vec2::ZERO,
		});
		Surf {
			target,
			origin,
			extent,
			scale,
			single_sample: sh.pipes.passes().samples == 1,
			glyph_scale: scale,
			bounds: Rect::from_origin_size(origin, Size::new(size[0] / scale, size[1] / scale)),
			globals,
			clear,
			#[cfg(windows)]
			lcd: false,
			#[cfg(windows)]
			lcd_opaque: None,
			clips: Vec::new(),
			segs: Vec::new(),
			depth,
			pending: None,
			anchor: Vec2::splat(0.0),
			offset: Vec2::splat(0.0),
			phase: Vec2::ZERO,
			through: false,
			blended: false,
			opaque_pixels: clear.0[3] >= 1.0,
			batch: None,
			missing: false,
			alpha: 1.0,
		}
	}

	/// Appends a finished surface's passes (and interleaved backdrop work).
	/// A see-through surface whose target no backdrop reads mid-render runs
	/// all its backdrop work first and draws in a single pass.
	pub(super) fn emit(&mut self, surf: Surf) {
		let hoist = surf.through
			&& !self
				.surfaces
				.read_mid
				.get(surf.depth)
				.copied()
				.unwrap_or(true);
		let Surf { target, extent, globals, clear, mut segs, .. } = surf;
		if hoist {
			let mut draws = Vec::new();
			for seg in segs {
				match seg {
					Seg::Ops(ops) => self.bufs.ops.extend(ops),
					Seg::Draws(d) => draws.extend(d),
				}
			}
			segs = vec![Seg::Draws(draws)];
		}
		emit_segs(&mut self.bufs.ops, target, extent, globals, clear, segs);
	}

	pub(super) fn plan_cmds(
		&mut self,
		cx: &mut Cx<'_>,
		sh: &mut Access<'_>,
		cursor: &mut usize,
		surf: &mut Surf,
		top: bool,
	) {
		let scene = cx.scene;
		// Commands are in the scene's local px; the surface's are moved by its
		// offset (see `rebase`).
		let offset = surf.offset;
		let moved = |r: &Rect| *r + offset;
		let placed = |t: &Affine2| Affine2 { translation: t.translation + offset, ..*t };
		let count = scene.command_count();
		let mut read = scene.reader();
		while *cursor < count {
			let at = *cursor;
			let (scene, cmd) = read(at);
			*cursor += 1;
			surf.pending = None;
			#[cfg(windows)]
			if surf.lcd {
				self.track_lcd_background(surf, scene, cmd);
			}
			match cmd {
				Cmd::PopLayer => {
					if !top {
						return;
					}
				},
				Cmd::PushLayer(layer) => {
					let layer = sh.slots.resolve(scene.data.layer(*layer));
					self.plan_layer(cx, sh, cursor, surf, &layer, top);
					#[cfg(windows)]
					if layer.blend != BlendMode::Normal || layer.reads_backdrop() {
						surf.lcd_opaque = None;
					}
				},
				Cmd::PushClip(rect, radii) => self.push_clip(surf, moved(rect), *radii),
				Cmd::PopClip => {
					surf.clips.pop();
				},
				Cmd::PushPathClip { path, rule, edges } => {
					let (path, transform) = scene.data.path(*path);
					self.path_clip(
						surf,
						path,
						(*rule, *edges),
						placed(transform),
						self.damage.hashes.command(at),
					);
				},
				// Their uploads stay only while plans ask for them: no replay.
				Cmd::Deferred { source, transform } => {
					self.replay.forget();
					self.plan_deferred_raster(sh, surf, scene.data.deferred(*source), placed(transform));
				},
				#[cfg(feature = "custom-gpu")]
				Cmd::Node { rect, radii, node } => {
					self.replay.forget();
					self.plan_node(sh, surf, moved(rect), *radii, scene.data.node(*node));
				},
				Cmd::Fragment { rect, fragment } => {
					self.plan_fragment(cx, sh, surf, moved(rect), scene.data.fragment(*fragment), top);
				},
				// The root surface's walk.
				_ if top && self.leaves.track => {
					self.top_leaf((scene, cmd), sh, surf, at);
					continue;
				},
				_ => self.plan_leaf((scene, cmd), sh, surf, at),
			}
			if !matches!(cmd, Cmd::PushLayer(_) | Cmd::Fragment { .. }) {
				let hash = super::prims::lcd_hash(self.damage.hashes.command(at), surf, cmd);
				self.finish_item(sh, surf, hash);
			}
		}
	}
}

/// Whether `m` is an exact 2D translation matrix (`z` untouched, unit axes).
#[inline]
fn is_pure_translation(m: &Mat4) -> bool {
	m.x_axis == Vec4::X
		&& m.y_axis == Vec4::Y
		&& m.z_axis == Vec4::Z
		&& m.w_axis.z == 0.0
		&& m.w_axis.w == 1.0
}

/// Whether `site`'s transform change can be replayed by patching its composite
/// matrix, draw bounds and item rects with 100% pixel-exact output:
/// - whole-texel 2D translation (preserves sub-texel phase and atlas alignment)
/// - no scene clips around the layer (`site.clip == root_clip_hash`)
/// - no filters, mask, output clip, backdrop, vibrancy, custom raster
///   scale/offset, or non-normal blend
/// - both old and new padded bounds lie strictly inside `safe_bounds` (neither
///   was cropped at plan time nor clips at the new position).
fn can_patch_translation(
	site: &SlotSite,
	layer: &Layer,
	comp: &Comp,
	scale: f32,
	safe_bounds: Rect,
	root_clip_hash: u64,
) -> bool {
	if site.clip != root_clip_hash
		|| !is_pure_translation(&site.transform)
		|| !is_pure_translation(&layer.transform)
		|| !is_pure_translation(&comp.m)
		|| !layer.filters.is_empty()
		|| layer.mask.is_some()
		|| layer.output_clip.is_some()
		|| layer.blend != BlendMode::Normal
		|| layer.reads_backdrop()
		|| layer.vibrancy.is_some()
		|| layer.raster_offset.is_some()
		|| layer.raster_scale.is_some()
		|| layer.bounds.is_empty()
		|| !(scale.is_finite() && scale > 0.0)
	{
		return false;
	}
	let dx = layer.transform.w_axis.x - site.transform.w_axis.x;
	let dy = layer.transform.w_axis.y - site.transform.w_axis.y;
	if !(dx.is_finite() && dy.is_finite())
		|| (dx * scale).fract() != 0.0
		|| (dy * scale).fract() != 0.0
	{
		return false;
	}
	let old_bounds = layer.bounds + Vec2::new(site.transform.w_axis.x, site.transform.w_axis.y);
	let new_bounds = layer.bounds + Vec2::new(layer.transform.w_axis.x, layer.transform.w_axis.y);
	let pad = 2.0 / scale;
	safe_bounds.contains_rect(&old_bounds.outset(pad))
		&& safe_bounds.contains_rect(&new_bounds.outset(pad))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{GlyphImage, GlyphKey, GlyphSource, Gpu, Renderer};

	struct NoGlyphs;

	impl GlyphSource for NoGlyphs {
		fn rasterize(&mut self, _: GlyphKey) -> Option<GlyphImage> {
			None
		}
	}

	#[test]
	fn replay_plan_patches_whole_texel_translation_and_matches_fresh_render() {
		let gpu = Gpu::new().unwrap();
		let mut renderer = Renderer::new(&gpu);
		let id = FragmentId::next();
		let slot = SlotId::next();
		let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		inner.fill(
			Rect::new(0.0, 0.0, 256.0, 128.0),
			Radii::ZERO,
			&Paint::Solid(Rgba::new(0.2, 0.2, 0.2, 1.0)),
		);
		let mut layer = Layer::new(Rect::new(0.0, 0.0, 32.0, 24.0));
		layer.opacity = 0.75;
		layer.transform = Mat4::from_translation(Vec3::new(16.0, 16.0, 0.0));
		layer.slot = Some(slot);
		inner.push_layer(layer);
		inner.fill(
			Rect::new(2.0, 2.0, 28.0, 20.0),
			Radii::all(4.0),
			&Paint::Solid(Rgba::new(0.9, 0.2, 0.3, 1.0)),
		);
		inner.fill(
			Rect::new(8.0, 6.0, 16.0, 12.0),
			Radii::ZERO,
			&Paint::Solid(Rgba::new(0.1, 0.8, 0.3, 0.5)),
		);
		inner.pop_layer();
		let frag = Arc::new(Fragment {
			id,
			version: 1,
			size: Size::new(256.0, 128.0),
			origin: Vec2::ZERO,
			scene: inner,
		});
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.fragment(Rect::new(0.0, 0.0, 256.0, 128.0), &frag);
		let at = |x: f32, y: f32, opacity: f32| crate::SlotValue {
			opacity:   Some(opacity),
			transform: Some(Mat4::from_translation(Vec3::new(x, y, 0.0))),
		};
		// Frame 1 rasters the layer; Frame 2 composites from cache (enabling
		// replay).
		renderer.set_slot(slot, at(16.0, 16.0, 0.75));
		renderer.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);
		renderer.set_slot(slot, at(16.0, 16.0, 0.7));
		renderer.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);

		// Frame 3: intra-tile whole-texel translation + opacity must replay and
		// damage tile 0.
		renderer.set_slot(slot, at(40.0, 20.0, 0.65));
		let replayed_same_tile =
			renderer.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);
		assert_eq!(renderer.frame_timings().replayed, 1, "whole-texel intra-tile move replays");

		// Frame 4: cross-tile whole-texel translation must replay and match a
		// fresh render.
		renderer.set_slot(slot, at(160.0, 32.0, 0.6));
		let replayed_cross_tile =
			renderer.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);
		assert_eq!(renderer.frame_timings().replayed, 1, "whole-texel cross-tile move replays");

		let mut fresh = Renderer::new(&gpu);
		fresh.set_slot(slot, at(40.0, 20.0, 0.65));
		let expected_same =
			fresh.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);
		for (i, (p, q)) in replayed_same_tile
			.pixels
			.iter()
			.zip(&expected_same.pixels)
			.enumerate()
		{
			let off = p.0.iter().zip(q.0).map(|(x, y)| x.abs_diff(y)).max();
			assert!(off <= Some(1), "intra-tile pixel {} {}: {p:?} vs {q:?}", i % 256, i / 256);
		}
		let mut fresh2 = Renderer::new(&gpu);
		fresh2.set_slot(slot, at(160.0, 32.0, 0.6));
		let expected_cross =
			fresh2.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);
		for (i, (p, q)) in replayed_cross_tile
			.pixels
			.iter()
			.zip(&expected_cross.pixels)
			.enumerate()
		{
			let off = p.0.iter().zip(q.0).map(|(x, y)| x.abs_diff(y)).max();
			assert!(off <= Some(1), "cross-tile pixel {} {}: {p:?} vs {q:?}", i % 256, i / 256);
		}

		// Fractional translation must fall back cleanly to full plan (not
		// replay).
		renderer.set_slot(slot, at(160.5, 32.0, 0.6));
		renderer.render_to_image(&gpu, &scene, &mut NoGlyphs, 256, 128, 1.0, Rgba::BLACK);
		assert_eq!(renderer.frame_timings().replayed, 0, "fractional translation replans");
	}
}
