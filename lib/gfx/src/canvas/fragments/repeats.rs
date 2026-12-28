//! Select inline or retained ink from the completed frame's recordings.
//! Count each canvas once, not once per reference to the canvas: a pane
//! composited twice still rasterizes its own contents only once. The graph
//! walk reads fragment-reference indexes, never the DOM or ordinary ink.

use super::*;

#[derive(Debug)]
struct RootRef {
	id:      FragmentId,
	version: u64,
	source:  Weak<Fragment>,
	plain:   bool,
}

#[inline]
fn is_plain(f: &Fragment) -> bool {
	!f.scene.has_repeat_drawings() && f.scene.fragment_commands().len() == 0
}

fn same_children(a: &Scene, b: &Scene) -> bool {
	if a.fragment_commands().len() != b.fragment_commands().len() {
		return false;
	}
	let mut br = b.fragments();
	a.fragments()
		.all(|af| br.next().is_some_and(|bf| Arc::ptr_eq(af, bf)))
		&& br.next().is_none()
}

#[derive(Debug, Default)]
pub(in crate::canvas) struct RepeatPlan {
	/// Only the last render graph is retained, whether window or side render.
	stamp:       u64,
	dirty:       bool,
	published:   usize,
	/// A rebuilt root with the same direct placements and references can
	/// keep every pane's choice without visiting the rest of the graph.
	root_refs:   Vec<RootRef>,
	root_ink:    Vec<FragmentId>,
	reachable:   HashSet<FragmentId>,
	shared:      HashSet<FragmentId>,
	/// Counting scratch kept from one discovery to the next: `false` once
	/// seen, `true` once promoted to `next_shared`.
	seen_ink:    HashMap<FragmentId, bool>,
	next_shared: HashSet<FragmentId>,
	root:        Option<Arc<Scene>>,
	panes:       HashMap<FragmentId, Arc<Fragment>>,
	/// Reachable panes republished with identical repeat drawings and child
	/// references: only their own realization needs refreshing.
	stale_panes: Vec<FragmentId>,
	/// Raw discovery is also the scheduler's discovery. Lowering may only
	/// add references to shared, immutable leaf drawings.
	latest:      HashMap<FragmentId, Arc<Fragment>>,
	repeated:    HashMap<FragmentId, bool>,
	/// Scratch buffers for `post_order` when multiple versions are present.
	post_stack:  Vec<FragmentId>,
	post_order:  Vec<FragmentId>,
	prepared:    bool,
}

impl RepeatPlan {
	pub(super) fn pane(&self, source: &Arc<Fragment>) -> Option<&Arc<Fragment>> {
		self
			.panes
			.get(&source.id)
			.filter(|pane| pane.version == source.version)
	}

	pub(super) fn active(&self) -> Option<&Self> {
		(!self.panes.is_empty()).then_some(self)
	}

	pub(super) fn published(
		&mut self,
		id: FragmentId,
		old: Option<&Fragment>,
		new: Option<&Fragment>,
		selected: Option<&Fragment>,
	) {
		let draws =
			|f: Option<&Fragment>| usize::from(f.is_some_and(|f| f.scene.has_repeat_drawings()));
		self.published = self.published - draws(old) + draws(new);
		if self.reachable.contains(&id) {
			if let Some(new) = new {
				// A replacement leaf with no late-bound ink cannot affect
				// reachability or the sharing count of any drawing.
				if !self.panes.contains_key(&id) && is_plain(new) && selected.is_some_and(is_plain) {
					return;
				}
				if !self.dirty {
					let prev_raw = match old {
						Some(old)
							if self
								.panes
								.get(&id)
								.is_some_and(|p| p.version == old.version)
								|| self.stale_panes.contains(&id)
								|| (!self.panes.contains_key(&id)
									&& selected.is_some_and(|s| s.version == old.version)) =>
						{
							Some(old)
						},
						None if !self.panes.contains_key(&id) => selected,
						_ => None,
					};
					if let Some(prev) = prev_raw
						&& new.version > prev.version
						&& new.scene.repeat_ids().eq(prev.scene.repeat_ids())
						&& same_children(&new.scene, &prev.scene)
					{
						if new.scene.has_repeat_drawings() && !self.stale_panes.contains(&id) {
							self.stale_panes.push(id);
						}
						return;
					}
				}
				self.dirty = true;
			} else {
				// Explicit removal releases the old published recording's
				// realization and any children it alone reached immediately.
				*self = Self { published: self.published, ..Self::default() };
			}
		}
	}

	fn refresh_stale_panes(&mut self, published: &HashMap<FragmentId, Arc<Fragment>>) {
		for id in self.stale_panes.drain(..) {
			let Some(source) = published.get(&id) else {
				continue;
			};
			if source.scene.repeat_ids().len() == 0 {
				continue;
			}
			self.panes.insert(
				id,
				Arc::new(Fragment {
					id,
					version: source.version,
					size: source.size,
					origin: source.origin,
					scene: source.scene.realize(&self.shared),
				}),
			);
		}
	}

	/// Returns whether a pane's lowered command stream changed, potentially
	/// without any change to the original parent reference or public version.
	fn prepare(&mut self, scene: &Scene, published: &HashMap<FragmentId, Arc<Fragment>>) -> bool {
		if !scene.has_repeat_drawings() && self.published == 0 {
			if self.stamp == 0 {
				return false;
			}
			let changed = !self.shared.is_empty();
			*self = Self::default();
			return changed;
		}
		let stamp = scene.stamp();
		if self.stamp == stamp && !self.dirty {
			if !self.stale_panes.is_empty() {
				self.refresh_stale_panes(published);
			}
			return false;
		}
		let same_root = self.stamp == stamp;
		let prev = std::mem::replace(&mut self.stamp, stamp);
		if prev != 0 && !self.dirty && scene.repeat_ids().eq(self.root_ink.iter().copied()) && {
			let mut refs = scene.fragments();
			self.root_refs.iter().all(|r| {
				refs.next().is_some_and(|f| {
					same_recording(&r.source, f)
						|| (r.plain && r.id == f.id && f.version >= r.version && is_plain(f))
				})
			}) && refs.next().is_none()
		} {
			for (r, f) in self.root_refs.iter_mut().zip(scene.fragments()) {
				if !same_recording(&r.source, f) {
					r.source = Arc::downgrade(f);
					r.version = f.version;
				}
			}
			if !self.stale_panes.is_empty() {
				self.refresh_stale_panes(published);
			}
			self.root = (!self.root_ink.is_empty()).then(|| Arc::new(scene.realize(&self.shared)));
			return false;
		}
		self.dirty = false;
		self.stale_panes.clear();

		let latest = &mut self.latest;
		latest.clear();
		self.repeated.clear();
		latest_versions(scene, 0, published, None, latest, &mut self.repeated);
		self.prepared = true;
		self.reachable.clear();
		let has_different = self.repeated.values().any(|&different| different);
		if has_different {
			// An older version can have different children. Count only those
			// reached through the selected version.
			self.post_stack.clear();
			self.post_order.clear();
			post_order(scene, latest, &mut self.post_stack, &mut self.reachable, &mut self.post_order);
		} else {
			self.reachable.extend(latest.keys().copied());
		}
		self.seen_ink.clear();
		let shared = &mut self.next_shared;
		shared.clear();
		let mut count = |s: &Scene| {
			for id in s.repeat_ids() {
				match self.seen_ink.entry(id) {
					std::collections::hash_map::Entry::Vacant(e) => {
						e.insert(false);
					},
					std::collections::hash_map::Entry::Occupied(mut e) => {
						if !*e.get() {
							*e.get_mut() = true;
							shared.insert(id);
						}
					},
				}
			}
		};
		count(scene);
		if has_different {
			for id in &self.reachable {
				count(&latest[id].scene);
			}
		} else {
			for source in latest.values() {
				count(&source.scene);
			}
		}
		let shared_changed = self.shared != *shared;
		// A publication can change the recording but not which drawing ids
		// are shared. In that case no unchanged recording needs an ink scan.
		let changed = |s: &Scene| {
			shared_changed
				&& s
					.repeat_ids()
					.any(|id| self.shared.contains(&id) != shared.contains(&id))
		};
		if !same_root || changed(scene) {
			self.root = (scene.repeat_ids().len() != 0).then(|| Arc::new(scene.realize(shared)));
		}
		self
			.panes
			.retain(|id, _| self.reachable.contains(id) && latest[id].scene.repeat_ids().len() != 0);
		let mut realize_pane = |id: FragmentId, source: &Arc<Fragment>| {
			if source.scene.repeat_ids().len() == 0 {
				return;
			}
			let had = self.panes.get(&id);
			if had.is_some_and(|p| p.version == source.version) && !changed(&source.scene) {
				return;
			}
			self.panes.insert(
				id,
				Arc::new(Fragment {
					id,
					version: source.version,
					size: source.size,
					origin: source.origin,
					scene: source.scene.realize(shared),
				}),
			);
		};
		if has_different {
			for &id in &self.reachable {
				realize_pane(id, &latest[&id]);
			}
		} else {
			for (&id, source) in latest.iter() {
				realize_pane(id, source);
			}
		}
		if !same_root {
			self.root_refs.clear();
			self.root_refs.extend(scene.fragments().map(|f| {
				let sel = latest.get(&f.id);
				let plain = sel.is_some_and(|s| is_plain(s))
					&& !self.panes.contains_key(&f.id)
					&& !self.repeated.get(&f.id).copied().unwrap_or(false);
				RootRef {
					id: f.id,
					version: sel.map_or(f.version, |s| s.version),
					source: Arc::downgrade(f),
					plain,
				}
			}));
			self.root_ink.clear();
			self.root_ink.extend(scene.repeat_ids());
		}
		std::mem::swap(&mut self.shared, shared);
		// New source versions are checked by the graph itself. Only a
		// changed sharing decision can relower an unchanged version.
		shared_changed
	}

	/// Consume a fresh discovery even on a graph hit: a later frame must
	/// never inherit selections made before its publications.
	pub(super) fn finish(
		&mut self,
		discover: bool,
		out: &mut Schedule,
		graph: &mut WindowGraph,
	) -> bool {
		if !std::mem::take(&mut self.prepared) {
			return false;
		}
		if discover {
			std::mem::swap(&mut self.latest, &mut out.latest);
			std::mem::swap(&mut self.repeated, &mut graph.repeated);
			for (&id, pane) in &self.panes {
				out.latest.insert(id, Arc::clone(pane));
			}
			if !self.shared.is_empty() {
				// Only lowered owners can contain the new leaf references.
				let owners = self
					.root
					.as_deref()
					.into_iter()
					.chain(self.panes.values().map(|p| &p.scene));
				for owner in owners {
					for leaf in owner.fragments().filter(|f| self.shared.contains(&f.id)) {
						match out.latest.entry(leaf.id) {
							std::collections::hash_map::Entry::Vacant(e) => {
								e.insert(Arc::clone(leaf));
							},
							std::collections::hash_map::Entry::Occupied(_) => {
								graph.repeated.insert(leaf.id, false);
							},
						}
					}
				}
			}
		}
		self.latest.clear();
		self.repeated.clear();
		discover
	}
}

impl Fragments {
	/// Stable scenes and unchanged publications do no discovery or recording.
	/// Nonparticipating frames need only the two recorder-maintained flags.
	pub(crate) fn realize_drawings(&mut self, scene: &Scene) -> Option<Arc<Scene>> {
		if self.repeats.prepare(scene, &self.newest) {
			self.scheduling.graph.versions_known = false;
		}
		self.repeats.root.clone()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Paint, Radii, RepeatDrawing};

	fn drawing() -> Arc<RepeatDrawing> {
		Arc::new(RepeatDrawing::new(Size::new(3.0, 3.0), |scene, at| {
			scene.fill(
				Rect::from_origin_size(at, Size::new(3.0, 3.0)),
				Radii::ZERO,
				&Paint::Solid(Rgba::WHITE),
			);
		}))
	}

	fn pane(id: FragmentId, version: u64, draw: Option<&Arc<RepeatDrawing>>) -> Arc<Fragment> {
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		if let Some(draw) = draw {
			scene.repeatable(Vec2::ONE, draw);
		}
		Arc::new(Fragment { id, version, size: Size::new(10.0, 10.0), origin: Vec2::ZERO, scene })
	}

	#[test]
	fn repeat_ink_across_chunks_preserves_the_clip_and_surrounding_commands() {
		let ink = drawing();
		let lone = drawing();
		let mut kept = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		kept.push_clip(Rect::new(2.0, 3.0, 4.0, 4.0), Radii::ZERO);
		kept.repeatable(Vec2::new(2.0, 3.0), &ink);
		let kept = Arc::new(kept);
		let mut moved = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		moved.pop_clip();
		moved.repeatable(Vec2::new(9.0, 4.0), &lone);
		moved.repeatable(Vec2::new(5.0, 6.0), &ink);
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.append_cached(&kept);
		scene.append(&mut moved);
		let mut frags = Fragments::default();
		let first = frags.realize_drawings(&scene).unwrap();
		use crate::scene::Cmd;
		assert!(matches!(first.command(0).1, Cmd::PushClip(..)));
		assert!(
			matches!(first.command(1).1, Cmd::Fragment { rect, .. } if rect.origin() == Vec2::new(2.0, 3.0))
		);
		assert!(matches!(first.command(2).1, Cmd::PopClip));
		assert!(
			matches!(first.command(3).1, Cmd::Fill { rect, .. } if rect.origin() == Vec2::new(9.0, 4.0))
		);
		assert!(
			matches!(first.command(4).1, Cmd::Fragment { rect, .. } if rect.origin() == Vec2::new(5.0, 6.0))
		);
		let mut placed = first.fragments();
		assert!(Arc::ptr_eq(placed.next().unwrap(), placed.next().unwrap()));
		assert!(Arc::ptr_eq(&first, &frags.realize_drawings(&scene).unwrap()));
		// The same immutable chunk can be painted alone, with no icon canvas.
		let only = frags.realize_drawings(&kept).unwrap();
		assert!(matches!(only.command(1).1, Cmd::Fill { .. }));
		assert_eq!(only.fragments().count(), 0);
	}

	#[test]
	fn new_content_keeps_nested_visibility_and_updates_the_selected_ink() {
		struct NoGlyphs;
		impl crate::GlyphSource for NoGlyphs {
			fn rasterize(&mut self, _: crate::GlyphKey) -> Option<crate::GlyphImage> {
				None
			}
		}

		let ink = drawing();
		let (parent, child) = (FragmentId::next(), FragmentId::next());
		let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
		let record = |version, x, color| {
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			scene.fill(rect, Radii::ZERO, &Paint::Solid(color));
			let leaf =
				Arc::new(Fragment { id: child, version, size: rect.size(), origin: Vec2::ZERO, scene });
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			scene.fragment(Rect::new(x, 0.0, 10.0, 10.0), &leaf);
			// A changing amount of inline ink above the child prevents
			// hoisting but does not change the child's placement.
			for _ in 0..version {
				scene.fill(Rect::new(0.0, 0.0, 1.0, 1.0), Radii::ZERO, &Paint::Solid(Rgba::WHITE));
			}
			scene.repeatable(Vec2::ONE, &ink);
			Arc::new(Fragment { id: parent, version, size: rect.size(), origin: Vec2::ZERO, scene })
		};
		let root = |pane: &Arc<Fragment>| {
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			scene.fragment(rect, pane);
			scene
		};
		let gpu = Gpu::new().unwrap();
		let mut renderer = crate::Renderer::new(&gpu);
		let draw = |renderer: &mut crate::Renderer, pane: &Arc<Fragment>| {
			renderer.render_offscreen(&gpu, &root(pane), &mut NoGlyphs, 10, 10, 1.0, Rgba::BLACK);
			renderer.offscreen_texels(&gpu)
		};
		let first = record(1, 0.0, Rgba::BLACK);
		let before = draw(&mut renderer, &first);
		let next = record(2, 0.0, Rgba::WHITE);
		renderer.publish_fragment(&next);
		let after = draw(&mut renderer, &first);
		assert_ne!(before, after);
		assert_eq!(after, draw(&mut renderer, &next), "root caught up with publication");
		let graph = &renderer.fragments.scheduling.graph;
		assert_eq!((graph.discoveries, graph.walks), (1, 1));

		let moved = record(3, 5.0, Rgba::WHITE);
		assert_ne!(draw(&mut renderer, &moved), after);
		let graph = &renderer.fragments.scheduling.graph;
		assert_eq!((graph.discoveries, graph.walks), (1, 2));
	}

	#[test]
	fn repeat_ink_counts_distinct_parent_rasters_and_reselects_on_publication() {
		let ink = drawing();
		let a = pane(FragmentId::next(), 1, Some(&ink));
		let b = pane(FragmentId::next(), 1, None);
		let mut root = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let rect = Rect::from_origin_size(Vec2::ZERO, a.size);
		root.fragment(rect, &a);
		root.fragment(rect, &a);
		root.fragment(rect, &b);
		let mut frags = Fragments::default();
		frags.realize_drawings(&root);
		let first = Arc::clone(frags.repeats.pane(&a).unwrap());
		assert_eq!(first.scene.fragments().count(), 0);
		let newer = pane(b.id, 2, Some(&ink));
		frags.publish(&newer);
		frags.realize_drawings(&root);
		let repeated = frags.repeats.pane(&a).unwrap();
		let second = frags.repeats.pane(&newer).unwrap();
		assert!(Arc::ptr_eq(
			repeated.scene.fragments().next().unwrap(),
			second.scene.fragments().next().unwrap()
		));
		assert!(!Arc::ptr_eq(&first, repeated));
		frags.publish(&pane(b.id, 3, None));
		frags.realize_drawings(&root);
		assert_eq!(frags.repeats.pane(&a).unwrap().scene.fragments().count(), 0);
	}
}
