//! Render target pool, MSAA shadows and target lookups.

use super::*;

impl Canvas {
	/// Forgets the multisampled shadows (the sample count changed).
	pub(crate) fn drop_shadows(&mut self) {
		discard(self.targets.shadows.drain(..));
		self.targets.shadow_index.clear();
	}

	/// Index of a free pool target that [`fits`] a `bw x bh` bucket among
	/// those `usable` allows.
	pub(super) fn best_fit(
		&self,
		bw: u32,
		bh: u32,
		usable: impl Fn(&Target) -> bool,
	) -> Option<usize> {
		self
			.targets
			.pool
			.iter()
			.enumerate()
			.filter_map(|(i, slot)| slot.as_ref().map(|t| (i, t)))
			.find(|(_, t)| !t.busy && fits(t, bw, bh) && usable(t))
			.map(|(i, _)| i)
	}

	/// A `bw x bh` bucket's target for a miss of the pool: the recycler's
	/// one that [`fits`] it, else a new one (counted in `timings.created`).
	pub(super) fn fresh_target(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		bw: u32,
		bh: u32,
	) -> Target {
		sh.recycler.take(bw, bh).unwrap_or_else(|| {
			self.timings.created += 1;
			create_target(device, &sh.pipes, bw, bh)
		})
	}

	/// Pool index of a free target at least `w x h`, from
	/// the recycler or new when the pool has none that fits.
	pub(crate) fn acquire(&mut self, sh: &Shared, device: &gpu::Device, w: u32, h: u32) -> usize {
		let [bw, bh] = sh.bucket([w, h]);
		let frame = sh.frame;
		let i = self.best_fit(bw, bh, |_| true).unwrap_or_else(|| {
			let t = self.fresh_target(sh, device, bw, bh);
			self.targets.pool.push(Some(t));
			self.targets.pool.len() - 1
		});
		if let Some(t) = &mut self.targets.pool[i] {
			t.busy = true;
			t.used = frame;
		}
		i
	}

	/// Moves a target out of the pool (for the layer cache, a backdrop atlas
	/// or the frame), from the recycler or new when the pool has none that
	/// fits. Only slots no operation named this frame qualify: a slot
	/// released earlier this frame may still be referenced as `Tex::Pool(i)`
	/// by planned operations, and taking it would leave those operations
	/// pointing at an empty slot.
	pub(crate) fn take_target(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		w: u32,
		h: u32,
	) -> Target {
		self.take_bucket(sh, device, sh.bucket([w, h]))
	}

	/// A frame already has a size class. Rounding its padding again would
	/// make it miss its own bucket on every frame.
	pub(super) fn take_bucket(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		[bw, bh]: [u32; 2],
	) -> Target {
		let frame = sh.frame;
		let free = self
			.best_fit(bw, bh, |t| t.released < frame)
			.and_then(|i| self.targets.pool[i].take());
		let mut t = free.unwrap_or_else(|| self.fresh_target(sh, device, bw, bh));
		t.busy = true;
		t.used = frame;
		t
	}

	/// Returns a target to `pool`, free from `frame` on.
	pub(super) fn give_back_to(pool: &mut Vec<Option<Target>>, mut t: Target, frame: u64) {
		t.busy = false;
		t.used = frame;
		pool.push(Some(t));
	}

	/// Returns a cache, atlas or frame target to the pool, free from `frame`
	/// on: its idle time starts then, however long its holder kept it.
	pub(crate) fn give_back(&mut self, t: Target, frame: u64) {
		Self::give_back_to(&mut self.targets.pool, t, frame);
	}

	/// Marks a pooled target reusable by later operations this frame.
	pub(crate) fn release(&mut self, t: Tex) {
		if self.surfaces.hold == 0
			&& let Tex::Pool(i) = t
			&& let Some(Some(target)) = self.targets.pool.get_mut(i)
		{
			target.busy = false;
			target.released = target.used;
		}
	}

	/// The canvas's own render target `t` names, if live.
	pub(super) fn target(&self, t: Tex) -> Option<&Target> {
		match t {
			Tex::Pool(i) => self.targets.pool.get(i).and_then(Option::as_ref),
			Tex::Cache(k) => self.caches.cache.get(&k).map(|e| &e.target),
			Tex::Backdrop(k) => self.caches.backdrop_atlases.get(&k).map(|a| &a.target),
			Tex::Frame => self.frame.frame_target.as_ref(),
			Tex::Sense => self.targets.sense.as_deref(),
			Tex::Image(_) | Tex::Dummy | Tex::Fragment(_) => None,
		}
	}

	/// Texture dimensions of a planned texture of this canvas (1x1 for
	/// images, fragment canvases and missing targets).
	pub(crate) fn dims_of(&self, t: Tex) -> [u32; 2] {
		if t == Tex::Frame {
			self.frame.frame_dims
		} else {
			self.target(t).map_or([1, 1], |t| [t.w, t.h])
		}
	}

	/// True when `t` names a live render target of this canvas or its frame
	/// (whose last pass may get its attachment at present).
	pub(super) fn is_render_target(&self, t: Tex) -> bool {
		t == Tex::Frame || self.target(t).is_some()
	}

	pub(super) fn target_of<'a>(&'a self, env: Env<'a>, t: Tex) -> &'a Target {
		self.target(t).unwrap_or(&env.sh.dummy)
	}

	pub(super) fn bind_of<'a>(&'a self, env: Env<'a>, t: Tex) -> &'a gpu::Bindings {
		match t {
			Tex::Image(k) => env
				.sh
				.images
				.get(&k)
				.map_or(&env.sh.dummy.bind, |e| &e.bind),
			Tex::Fragment(id) => env.frags.get(id).map_or(&env.sh.dummy.bind, |p| &p.bind),
			_ => &self.target_of(env, t).bind,
		}
	}

	pub(super) fn texture_of<'a>(&'a self, env: Env<'a>, t: Tex) -> &'a gpu::Texture {
		match t {
			Tex::Image(k) => env
				.sh
				.images
				.get(&k)
				.map_or(&env.sh.dummy.texture, |e| &e.texture),
			_ => &self.target_of(env, t).texture,
		}
	}

	/// This plan's damaged rects when `target` is the persistent frame
	/// redrawn in part (`Some(&[])`: nothing to redraw); `None` for a whole
	/// redraw.
	pub(super) fn partial(&self, target: Tex) -> Option<&[[u32; 4]]> {
		(target == Tex::Frame)
			.then_some(self.damage.redraw.as_deref())
			.flatten()
	}

	/// Whether this plan redraws all `extent` of `target`: any target but
	/// the persistent frame, and that one when its damage is all of it
	/// (most of it counts as all: [`crate::damage::whole_if_most`]). None of
	/// its old pixels survive then, so its first pass clears it instead of
	/// loading it: a load plus a clear draw over all of it would have a
	/// tile-based GPU read and shade an entire dead frame.
	pub(super) fn whole(&self, target: Tex, extent: [u32; 2]) -> bool {
		self
			.partial(target)
			.is_none_or(|rects| rects == [[0, 0, extent[0], extent[1]]])
	}

	/// Assigns every drawing pass a multisampled shadow of its target
	/// (`msaa_ops`, parallel to `ops`) while MSAA is on. A pass loading its
	/// target copies the target into the shadow first unless the shadow
	/// still holds its pixels; the persistent frame's shadow keeps holding
	/// them across frames, so damage redraws load it directly. Ops writing a
	/// target any other way (filters, copies, composes) end that holding.
	pub(crate) fn plan_msaa(&mut self, sh: &Shared, device: &gpu::Device) {
		self.targets.msaa_ops.clear();
		let samples = sh.pipes.passes().samples;
		if samples == 1 {
			return;
		}
		self.targets.copy_params = self.push_fparams(FParams::new(fmode::COPY));
		self.assign_shadows(sh, device, samples);
	}

	/// [`Self::plan_msaa`] for a replayed plan ([`Self::replay_plan`]): its
	/// copy params stand, its damage is new.
	pub(crate) fn replan_msaa(&mut self, sh: &Shared, device: &gpu::Device) {
		self.targets.msaa_ops.clear();
		let samples = sh.pipes.passes().samples;
		if samples == 1 {
			return;
		}
		self.assign_shadows(sh, device, samples);
	}

	/// [`Self::plan_msaa`]'s shadow per pass, for `samples` samples.
	pub(super) fn assign_shadows(&mut self, sh: &Shared, device: &gpu::Device, samples: u32) {
		// Pool slots and cache keys are reused by other content next frame.
		for s in &mut self.targets.shadows {
			if s.holds != Some(Tex::Frame) {
				s.holds = None;
			}
		}
		// A drawable takes the final pass whole, with a shadow of its own.
		let retained = self.bufs.ops.len() - usize::from(self.frame.drawable.is_some());
		for i in 0..retained {
			let (target, pass) = match &self.bufs.ops[i] {
				// A pass that neither clears nor draws is not encoded and
				// leaves every shadow's pixels as they are.
				Op::Pass { clear: None, draws, .. } if draws.is_empty() => {
					self.targets.msaa_ops.push(None);
					continue;
				},
				Op::Pass { target, clear, .. } => (*target, Some(clear.is_some())),
				Op::Blend { target, rect, .. } => {
					if self.blend_rects(*target, *rect).next().is_none() {
						self.targets.msaa_ops.push(None);
						continue;
					}
					(*target, Some(false))
				},
				Op::Filter { target, .. }
				| Op::Graph { target, .. }
				| Op::Compose { target, .. }
				| Op::Extract { target, .. }
				| Op::Glass { target, .. }
				| Op::Copy { dst: target, .. } => (*target, None),
			};
			let Some(cleared) = pass else {
				self.forget(target);
				self.targets.msaa_ops.push(None);
				continue;
			};
			let partial = self.partial(target).map(<[_]>::is_empty);
			if !self.is_render_target(target) || partial == Some(true) {
				self.targets.msaa_ops.push(None);
				continue;
			}
			let loads = !cleared || partial.is_some();
			let shadow = self.shadow_for(sh.frame, device, target, samples);
			let unresolve = loads && self.targets.shadows[shadow].holds != Some(target);
			self.forget(target);
			self.targets.shadows[shadow].holds = Some(target);
			self.targets.msaa_ops.push(Some(Msaa { shadow, unresolve }));
		}
	}

	/// Marks no shadow as holding `target`'s pixels.
	pub(super) fn forget(&mut self, target: Tex) {
		if target == Tex::Frame {
			for s in &mut self.targets.shadows {
				if s.holds == Some(target) {
					s.holds = None;
				}
			}
		} else {
			let size = self.dims_of(target);
			if let Some(slots) = self.targets.shadow_index.get(&size) {
				for &idx in slots {
					if self.targets.shadows[idx].holds == Some(target) {
						self.targets.shadows[idx].holds = None;
					}
				}
			}
		}
	}

	/// A shadow the size of `target`'s texture: the one holding its pixels,
	/// else a free one, else one holding another target (never the
	/// persistent frame's), else a new one.
	pub(super) fn shadow_for(
		&mut self,
		frame: u64,
		device: &gpu::Device,
		target: Tex,
		samples: u32,
	) -> usize {
		let size = self.dims_of(target);
		let mut found = None;
		let mut free = None;
		let mut evictable = None;
		if let Some(slots) = self.targets.shadow_index.get(&size) {
			for &idx in slots {
				let holds = self.targets.shadows[idx].holds;
				if holds == Some(target) {
					found = Some(idx);
					break;
				}
				if free.is_none() && holds.is_none() {
					free = Some(idx);
				} else if evictable.is_none() && holds != Some(Tex::Frame) {
					evictable = Some(idx);
				}
			}
		}
		let i = found.or(free).or(evictable).unwrap_or_else(|| {
			let texture = device.texture(&TextureDesc {
				samples,
				..TextureDesc::new("stencil msaa", TARGET_FORMAT, size, Uses::TARGET)
			});
			self.timings.created += 1;
			let bytes = texture.bytes();
			let idx = self.targets.shadows.len();
			self
				.targets
				.shadows
				.push(Shadow { texture, size, bytes, holds: None, used: 0 });
			self.targets.shadow_index.entry(size).or_default().push(idx);
			idx
		});
		self.targets.shadows[i].used = frame;
		i
	}

	/// Rebuilds [`Self::shadow_index`] after [`Self::shadows`] shrinks.
	pub(super) fn rebuild_shadow_index(&mut self) {
		self.targets.shadow_index.clear();
		for (idx, s) in self.targets.shadows.iter().enumerate() {
			self
				.targets
				.shadow_index
				.entry(s.size)
				.or_default()
				.push(idx);
		}
	}
}
