//! Native view slots as the paint order sees them
//! ([`Document::native_layers`]): where each view shows, the ancestors'
//! overflow clip, the opacity it composites with, whether it takes pointer
//! input, the holes painting above it, and whether anything else painting
//! above it covers what shows of it ([`NativeLayer::occluded`]).

use stencil_hash::HashSet;
use stencil_math::{Corners, Mat4, Vec3};

use super::{
	convert, geometry,
	look::Look,
	order::{Geo, Item, NO_CLIP, Plan, RasterSpec},
	settled_plan,
};
use crate::{
	Document, NativeHole, NativeLayer, Node, NodeId, Tag,
	css::{Keyword, Property},
	gfx,
};

/// Document and plan inputs [`Scratch::cached_layers`] and
/// [`Scratch::cached_holes`] were derived from.
#[derive(Clone, Copy, PartialEq)]
struct CacheKey {
	/// [`Document::generation`]: every DOM, style, layout, scroll,
	/// viewport, painted-content, hole and decor change bumps it.
	generation:      u64,
	/// A newly settled raster can change density without a DOM mutation.
	raster_revision: u64,
	/// [`Plan::items_id`]: renewed on every paint-order walk.
	items_id:        u64,
	/// [`NativeViews::holed`]: bumped on every hole change.
	holed:           u64,
	/// Number of slots (`slots` elements are compared separately).
	slots_len:       usize,
	/// Number of decor elements (`decor` elements are compared separately).
	decor_len:       usize,
	/// [`AnimState::issued`]: bumped whenever a new animation starts.
	anim_issued:     u64,
	/// Viewport size and device scale.
	viewport:        gfx::Size,
	scale:           f32,
}

/// Reusable buffers of [`layers`].
#[derive(Default)]
pub struct Scratch {
	/// Slots and holes in paint order: item index, element, whether it is a
	/// hole.
	marks:         Vec<(usize, NodeId, bool)>,
	/// What `marks` were collected from: the paint order's
	/// [`Plan::items_id`] and the document's hole count of changes; `None`
	/// before the first collection.
	marked:        Option<(u64, u64)>,
	/// The slots' elements `marks` were collected for, in slot order.
	slots:         Vec<NodeId>,
	/// Slots that are not in the paint order, in slot order.
	unmarked:      Vec<NodeId>,
	/// Visible holes, their paint index and whether they are decorative scrims.
	holes:         Vec<(usize, NativeHole, bool)>,
	/// The holes that show ([`shows`]), whose content is no occluder.
	cutting:       Vec<NodeId>,
	/// Per-call memoized clip chain rectangles, indexed by clip arena index
	/// (`None` = not yet computed this call).
	clip_cache:    Vec<Option<gfx::Rect>>,
	/// Cached result of the last [`fill`] when no inputs changed.
	cache_key:     Option<CacheKey>,
	/// The `decor` elements `cache_key` was derived for.
	cached_decor:  Vec<NodeId>,
	/// Cached [`NativeLayer`]s for `cache_key`.
	cached_layers: Vec<NativeLayer>,
	/// Cached [`NativeHole`]s for `cache_key`.
	cached_holes:  Vec<NativeHole>,
}

impl Scratch {
	/// Brings `marks` and `unmarked` up to date with `plan`, scanning its
	/// items only when they, the holes or the slots changed since the last
	/// scan.
	fn mark(&mut self, doc: &Document, plan: &Plan) {
		let views = &doc.native_views;
		let key = (plan.items_id, views.holed);
		if self.marked == Some(key)
			&& self
				.slots
				.iter()
				.copied()
				.eq(views.slots.iter().map(|s| s.node))
		{
			return;
		}
		self.marked = Some(key);
		self.slots.clear();
		self.slots.extend(views.slots.iter().map(|s| s.node));
		self.marks.clear();
		// Track which slots appear in the paint order so we don't scan `marks`
		// per slot on every frame.
		let mut seen_slots = HashSet::default();
		let use_slot_set = self.slots.len() > 8;
		let slot_set = use_slot_set.then(|| self.slots.iter().copied().collect::<HashSet<_>>());
		let use_hole_set = views.holes.len() > 8;
		let hole_set = use_hole_set.then(|| views.holes.iter().copied().collect::<HashSet<_>>());
		for (at, item) in plan.items.iter().enumerate() {
			let Item::Box { node, .. } = *item else {
				continue;
			};
			let is_slot = match &slot_set {
				Some(set) => set.contains(&node),
				None => self.slots.contains(&node),
			};
			if is_slot {
				self.marks.push((at, node, false));
				seen_slots.insert(node);
			} else {
				let is_hole = match &hole_set {
					Some(set) => set.contains(&node),
					None => views.holes.contains(&node),
				};
				if is_hole || (doc.layer_root(node) && paints(doc.node(node))) {
					self.marks.push((at, node, true));
				}
			}
		}
		self.unmarked.clear();
		for &node in &self.slots {
			if !seen_slots.contains(&node) {
				self.unmarked.push(node);
			}
		}
	}
}

/// Fills `layers` (every slot: the ones whose element is not in the paint
/// order first in slot order, then the rest in paint order, back to front)
/// and `holes` (their [`NativeLayer::holes`]).
pub fn layers(doc: &mut Document, layers: &mut Vec<NativeLayer>, holes: &mut Vec<NativeHole>) {
	layers.clear();
	holes.clear();
	if doc.native_views.slots.is_empty() {
		return;
	}
	if doc.needs_flush() || doc.visibility.pending() || !doc.memos.pending.is_empty() {
		doc.flush_layout();
	}
	let mut scratch = std::mem::take(&mut doc.paint.native_views);
	fill(doc, &mut scratch, layers, holes);
	doc.paint.native_views = scratch;
}

/// [`layers`] over the document's paint order.
fn fill(
	doc: &Document,
	scratch: &mut Scratch,
	layers: &mut Vec<NativeLayer>,
	holes: &mut Vec<NativeHole>,
) {
	// Slots and the boxes above them are looked up wherever they lie.
	let plan = &*settled_plan(doc);
	// Running animations (including value-slot opacity/transform ticks that
	// bypass `Document::generation`, and `moving()` status changes when an
	// effect finishes) can change layer geometry, opacity or `moving` without
	// bumping `generation`, so only reuse the cached output when no animations
	// are running and no value slots are active or pending replay.
	let cacheable = doc.anim.running().is_empty()
		&& doc.anim.value_slots.is_empty()
		&& !doc.paint.order.replay_slots.get();
	let views = &doc.native_views;
	let key = CacheKey {
		generation:      doc.generation(),
		raster_revision: doc.paint.caches.raster_revision,
		items_id:        plan.items_id,
		holed:           views.holed,
		slots_len:       views.slots.len(),
		decor_len:       views.decor.len(),
		anim_issued:     doc.anim.issued(),
		viewport:        doc.viewport,
		scale:           doc.scale,
	};
	if cacheable
		&& scratch.cache_key == Some(key)
		&& scratch
			.slots
			.iter()
			.copied()
			.eq(views.slots.iter().map(|s| s.node))
		&& scratch.cached_decor == views.decor
	{
		layers.extend_from_slice(&scratch.cached_layers);
		holes.extend_from_slice(&scratch.cached_holes);
		return;
	}

	scratch.mark(doc, plan);
	let Scratch { marks, unmarked, holes: boxes, cutting, clip_cache, .. } = scratch;
	boxes.clear();
	cutting.clear();
	clip_cache.clear();
	clip_cache.resize(plan.clips.len(), None);
	for &(at, node, is_hole) in &*marks {
		if !is_hole {
			continue;
		}
		let scrim = views.decor.contains(&node) && !views.holes.contains(&node);
		// A scrim takes input even at the transparent start of its fade.
		// Start the capture then, before the sheet rises over the page.
		let shows = if scrim {
			!Look::of_node(doc.node(node)).hidden()
		} else {
			RasterSpec::shows(doc, node)
		};
		if !shows {
			continue;
		}
		cutting.push(node);
		if let Some((full, geo)) = shown(doc, plan, at)
			&& let Some(rect) = visible(full, clip_cached(plan, at, clip_cache))
		{
			let radius = radius(doc, node, geo) * scale(plan, at);
			boxes.push((at, NativeHole { rect, radius }, scrim));
		}
	}
	for &node in &*unmarked {
		layers.push(hidden(node));
	}
	for &(at, node, is_hole) in &*marks {
		if is_hole {
			continue;
		}
		let style = &doc.node(node).style.computed;
		let Some((rect, geo, cut, raster)) = shown(doc, plan, at)
			.filter(|_| doc.is_attached(node))
			.and_then(|(rect, geo)| {
				let cut = clip_cached(plan, at, clip_cache);
				let seen = visible(rect, cut)?;
				let raster = RasterSpec::of(doc, plan, node, geo);
				raster
					.visible
					.then_some((rect, geo, (seen != rect).then_some(seen), raster))
			})
		else {
			layers.push(hidden(node));
			continue;
		};
		let start = holes.len();
		let seen = cut.unwrap_or(rect);
		let mut cover = None;
		for &(after, hole, scrim) in &*boxes {
			if after <= at || !overlaps(&seen, &hole.rect) {
				continue;
			}
			// Composite a scrim over the page rather than cutting the page
			// away. A scrolled page can extend beyond the window.
			if scrim
				&& hole.radius == Corners::ZERO
				&& hole.rect.contains_rect(
					&seen.intersect(&gfx::Rect::from_origin_size(gfx::Vec2::ZERO, doc.viewport)),
				) {
				cover = Some(hole);
			} else {
				holes.push(hole);
			}
		}
		let allowed = cover.is_none() && doc.layer_allows(node);
		let interactive = allowed && !convert::no_pointer(style);
		let start_cover = holes.len();
		if let Some(scrim) = cover {
			holes.push(scrim);
		} else {
			occluders(doc, plan, at, node, &seen, cutting, clip_cache, holes);
		}
		let (transform, zoom) = transform(plan, geo);
		layers.push(NativeLayer {
			node,
			rect: Some(rect),
			size: geo.border.local().raw().size(),
			transform,
			zoom,
			density: raster.density,
			moving: raster.moving,
			radius: radius(doc, node, geo),
			clip: cut,
			alpha: raster.effective_alpha,
			interactive,
			wheel: interactive || (allowed && convert::wheel_only(style)),
			scrollbars: !style.is(Property::ScrollbarWidth, Keyword::None),
			scrim: cover.is_some(),
			holes: start..start_cover,
			occluders: start_cover..holes.len(),
		});
	}

	if cacheable {
		scratch.cache_key = Some(key);
		scratch.cached_decor.clear();
		scratch.cached_decor.extend_from_slice(&views.decor);
		scratch.cached_layers.clear();
		scratch.cached_layers.extend_from_slice(layers);
		scratch.cached_holes.clear();
		scratch.cached_holes.extend_from_slice(holes);
	} else {
		scratch.cache_key = None;
	}
}

/// Appends to `out` what of each box painting after slot `slot` (item
/// `at`) covers part of `seen`, what shows of it (a box inside another one
/// listed is left out): a box that paints something of its own
/// ([`paints`]), shows (not invisible, not faded out, not clipped away) and
/// is neither inside the slot's element (its own content, which the view
/// covers), nor inside a hole that shows (`cutting`, which the view does not
/// cover) or an element marked as decoration (which it may hide), nor
/// inside a later slot's element (whose own view stacks above it). Overlay
/// scrollbars are no cover.
#[allow(clippy::too_many_arguments, reason = "internal helper borrowing scratch buffers")]
fn occluders(
	doc: &Document,
	plan: &Plan,
	at: usize,
	slot: NodeId,
	seen: &gfx::Rect,
	cutting: &[NodeId],
	clip_cache: &mut [Option<gfx::Rect>],
	out: &mut Vec<NativeHole>,
) {
	let views = &doc.native_views;
	let start = out.len();
	let slot_run = match plan.items[at] {
		Item::Box { run, .. } => run as usize,
		_ => 0,
	};
	// Skip the slot's own in-flow descendants right after `at`: they are
	// inside `slot` and can never occlude it.
	let mut item_at = at + 1 + slot_run;
	while item_at < plan.items.len() {
		let Item::Box { node, run, .. } = plan.items[item_at] else {
			item_at += 1;
			continue;
		};
		let cur = item_at;
		item_at += 1;
		// A later slot, cutting hole or decor element's in-flow run cannot
		// occlude either: skip the element and its in-flow descendants.
		if node == slot
			|| cutting.contains(&node)
			|| views.decor.contains(&node)
			|| views.slots.iter().any(|s| s.node == node)
		{
			item_at += run as usize;
			continue;
		}
		if !paints(doc.node(node)) {
			continue;
		}
		let Some((full, geo)) = shown(doc, plan, cur) else {
			continue;
		};
		// Quick reject against the unclipped box before walking the clip chain.
		if !full.intersects(seen) {
			continue;
		}
		let Some(rect) =
			visible(full, clip_cached(plan, cur, clip_cache)).filter(|rect| rect.intersects(seen))
		else {
			continue;
		};
		let inside = |o: &NativeHole| {
			rect.x >= o.rect.x
				&& rect.y >= o.rect.y
				&& rect.x + rect.w <= o.rect.x + o.rect.w
				&& rect.y + rect.h <= o.rect.y + o.rect.h
		};
		if out[start..].iter().any(inside)
			|| doc.paint_ancestors(node).any(|a| {
				a == slot
					|| cutting.contains(&a)
					|| views.decor.contains(&a)
					|| views.slots.iter().any(|s| s.node == a)
			})
			|| RasterSpec::alpha(doc, node) <= 0.0
		{
			continue;
		}
		let radius = radius(doc, node, geo) * scale(plan, cur);
		out.push(NativeHole { rect, radius });
	}
}

/// Whether box `n` paints something of its own: a background, border or
/// box shadow, an outline, a backdrop filter, text, painted or SVG content,
/// or a list marker.
pub(super) fn paints(n: &Node) -> bool {
	let look = Look::of_node(n);
	!look.hidden()
		&& (look.decorated()
			|| look.outline()
			|| n.layout.inline.is_some()
			|| !n.layout.anonymous.is_empty()
			|| n
				.painted
				.as_ref()
				.is_some_and(|p| p.value.try_borrow().map_or(true, |v| !v.blank()))
			|| n.layout.symbol.is_some()
			|| n.tag() == Some(Tag::Svg)
			|| (look.layer() && convert::has_filters(&n.style.computed, Property::BackdropFilter)))
}

/// Element `node`'s slot, whose element does not show this frame.
const fn hidden(node: NodeId) -> NativeLayer {
	NativeLayer {
		node,
		rect: None,
		size: gfx::Size::ZERO,
		transform: None,
		zoom: 1.0,
		density: 1.0,
		moving: false,
		radius: Corners::ZERO,
		clip: None,
		alpha: 1.0,
		interactive: true,
		wheel: true,
		scrollbars: true,
		scrim: false,
		holes: 0..0,
		occluders: 0..0,
	}
}

/// Item `at`'s snapped border projected to the viewport, and its local
/// geometry.
fn shown(doc: &Document, plan: &Plan, at: usize) -> Option<(gfx::Rect, Geo)> {
	let Item::Box { node, geo, .. } = plan.items[at] else {
		return None;
	};
	let geo = plan.geos[geo as usize];
	let n = doc.node(node);
	if !n.layout.has_box {
		return None;
	}
	let to_viewport = &plan.spaces[geo.space as usize].to_viewport;
	Some((geo.border.local().project(to_viewport).raw(), geo))
}

/// Item `at`'s box-to-viewport mapping: its matrix (column-major) when it
/// is more than a translation and a uniform scale, else the scale (1 for
/// a plain translation).
fn transform(plan: &Plan, geo: Geo) -> (Option<Mat4>, f32) {
	let origin = geo.border.local().raw().origin();
	let m = plan.spaces[geo.space as usize].to_viewport
		* Mat4::from_translation(Vec3::new(origin.x, origin.y, 0.0));
	match uniform_scale(&m) {
		Some(zoom) => (None, zoom),
		None => (Some(m), 1.0),
	}
}

/// The scale of `m` when it only scales x and y alike (by more than 0) and
/// translates in the plane; `None` for anything else (rotation, skew,
/// perspective, uneven scale).
fn uniform_scale(m: &Mat4) -> Option<f32> {
	const EPS: f32 = 1e-5;
	let s = m.x_axis.x;
	let zero = |v: f32| v.abs() <= EPS;
	let plane = zero(m.x_axis.y)
		&& zero(m.x_axis.w)
		&& zero(m.y_axis.x)
		&& zero(m.y_axis.w)
		&& zero(m.z_axis.x)
		&& zero(m.z_axis.y)
		&& zero(m.z_axis.w)
		&& zero(m.x_axis.z)
		&& zero(m.y_axis.z)
		&& (m.w_axis.w - 1.0).abs() <= EPS;
	(plane && s > EPS && (m.y_axis.y - s).abs() <= EPS * s.max(1.0)).then_some(s)
}

/// The horizontal scale item `at`'s space draws at (1 unscaled): how its
/// radii show in the viewport.
fn scale(plan: &Plan, at: usize) -> f32 {
	let Item::Box { geo, .. } = plan.items[at] else {
		return 1.0;
	};
	plan.spaces[plan.geos[geo as usize].space as usize]
		.to_viewport
		.x_axis
		.truncate()
		.length()
}

/// The intersection of the clips item `at` paints inside (ancestors'
/// overflow), in viewport CSS px; `None` when nothing clips it.
/// Memoizes each clip node's cumulative viewport rectangle in `cache` for
/// the duration of one [`fill`] call.
fn clip_cached(plan: &Plan, at: usize, cache: &mut [Option<gfx::Rect>]) -> Option<gfx::Rect> {
	let (Item::Box { geo, .. } | Item::Push { geo, .. } | Item::Over { geo, .. }) = plan.items[at]
	else {
		return None;
	};
	let id = plan.geos[geo as usize].clip;
	if id == NO_CLIP {
		return None;
	}
	Some(resolve_clip(plan, id, cache))
}

/// Cumulative viewport rectangle of clip chain entry `id`, memoized in
/// `cache`.
fn resolve_clip(plan: &Plan, id: u32, cache: &mut [Option<gfx::Rect>]) -> gfx::Rect {
	if let Some(rect) = cache[id as usize] {
		return rect;
	}
	let clip = &plan.clips[id as usize];
	// Native child surfaces currently accept rectangular clipping only.
	// Do not leak their pixels through unsupported path coverage.
	let rect = match clip.shape.rounded() {
		Some((rect, _)) => {
			let to_viewport = &plan.spaces[clip.space as usize].to_viewport;
			let mapped = geometry::PxRect::<geometry::LocalPx>::new(rect)
				.project(to_viewport)
				.raw();
			if clip.parent == NO_CLIP {
				mapped
			} else {
				resolve_clip(plan, clip.parent, cache).intersect(&mapped)
			}
		},
		None => gfx::Rect::ZERO,
	};
	cache[id as usize] = Some(rect);
	rect
}

/// What of `rect` shows inside `clip` (all of it without one); `None`
/// when nothing does.
fn visible(rect: gfx::Rect, clip: Option<gfx::Rect>) -> Option<gfx::Rect> {
	let seen = clip.map_or(rect, |c| rect.intersect(&c));
	(seen.w > 0.0 && seen.h > 0.0).then_some(seen)
}

/// Whether `a` and `b` overlap.
fn overlaps(a: &gfx::Rect, b: &gfx::Rect) -> bool {
	a.intersects(b)
}

/// `node`'s corner radii (top-left, top-right, bottom-right, bottom-left)
/// in its own box, CSS order (top, right, bottom, left): the smaller of
/// each corner's two radii. Native layers round circularly: superellipse
/// corners take the round radii through their 45° points.
fn radius(doc: &Document, node: NodeId, geo: Geo) -> Corners {
	let radii = geo.border.geometry(doc, node).radii.round_equivalent();
	if radii.is_zero() {
		return Corners::ZERO;
	}
	Corners::from_array([radii.tl, radii.tr, radii.br, radii.bl].map(|v| v.x.min(v.y)))
}

#[cfg(test)]
mod tests {
	use stencil_math::Rect;

	use crate::{Document, NativeHole, NativeLayer, NativeView, NodeId, Tag};

	struct Pane;

	impl NativeView for Pane {
		fn kind(&self) -> &'static str {
			"pane"
		}
	}

	fn scene() -> (Document, NodeId, NodeId) {
		let mut doc = Document::new();
		doc.set_viewport(400.0, 300.0, 1.0);
		let body = doc.body();
		doc.set_style(body, "margin:0");
		let stage = doc.create(Tag::Div);
		doc.set_style(stage, "position:relative;width:400px;height:300px;overflow:hidden");
		doc.append(body, stage);
		let page = doc.create(Tag::Div);
		doc.set_style(page, "position:absolute;left:0;top:0;width:200px;height:200px");
		doc.append(stage, page);
		doc.native_slot_or_embed(page, || Box::new(Pane));
		(doc, stage, page)
	}

	fn derive(doc: &mut Document) -> (Vec<NativeLayer>, Vec<NativeHole>) {
		let (mut layers, mut holes) = (Vec::new(), Vec::new());
		doc.native_layers(&mut layers, &mut holes);
		(layers, holes)
	}

	#[test]
	fn top_layer_modal_blocks_native_input_and_cuts_its_visible_box() {
		use crate::top_layer::{InputTrap, LayerTier};
		let (mut doc, stage, page) = scene();
		let modal = doc.create(Tag::Div);
		doc.set_style(
			modal,
			"position:absolute;left:40px;top:30px;width:50px;height:60px;background:red;z-index:-1",
		);
		doc.append(stage, modal);
		doc.show_top_layer(modal, LayerTier::Modal, InputTrap::Modal);
		let (layers, holes) = derive(&mut doc);
		assert_eq!(layers[0].node, page);
		assert!(!layers[0].interactive && !layers[0].wheel);
		assert!(
			holes[layers[0].holes.clone()]
				.iter()
				.any(|h| h.rect == Rect::new(40.0, 30.0, 50.0, 60.0))
		);
		assert_eq!(doc.hit_test(45.0, 35.0), Some(modal));
		doc.hide_top_layer(modal);
		assert!(derive(&mut doc).0[0].interactive);
	}

	#[test]
	fn a_sheet_scrim_covers_a_scrolled_page_but_only_the_sheet_cuts_it() {
		use crate::top_layer::{InputTrap, LayerTier};
		let (mut doc, stage, page) = scene();
		doc.set_style(stage, "position:relative;width:400px;height:300px");
		doc.set_style(page, "position:absolute;top:-80px;width:200px;height:400px");
		let scrim = doc.create(Tag::Div);
		let sheet = doc.create(Tag::Div);
		doc.set_style(scrim, "position:fixed;inset:0;background:rgba(0,0,0,.3)");
		doc.set_style(
			sheet,
			"position:fixed;left:0;top:120px;width:400px;height:180px;background:white",
		);
		for node in [scrim, sheet] {
			doc.append(doc.body(), node);
			doc.show_top_layer(node, LayerTier::Sheet, InputTrap::None);
		}
		doc.set_native_decor(scrim, true);
		let (layers, holes) = derive(&mut doc);
		let view = &layers[0];
		assert!(view.scrim && !view.interactive && !view.wheel);
		assert_eq!(holes[view.occluders.start].rect, Rect::new(0.0, 0.0, 400.0, 300.0));
		assert_eq!(holes[view.holes.clone()].len(), 1);
		assert_eq!(holes[view.holes.start].rect, Rect::new(0.0, 120.0, 400.0, 180.0));
		assert_eq!(doc.hit_test(40.0, 50.0), Some(scrim));
		assert_eq!(doc.hit_test(40.0, 150.0), Some(sheet));

		doc.remove(sheet);
		doc.remove(scrim);
		let (layers, _) = derive(&mut doc);
		assert!(layers[0].interactive && layers[0].wheel && layers[0].holes.is_empty());
		assert!(!layers[0].scrim && !layers[0].occluded());
		assert_eq!(doc.hit_test(40.0, 50.0), Some(page));
	}

	#[test]
	fn native_view_layer_cache_invalidates_on_slot_decor_and_animation_changes() {
		let (mut doc, stage, page) = scene();
		// Populate the cache with a settled scene.
		let (first, _) = derive(&mut doc);
		assert_eq!(first.len(), 1);
		assert_eq!(first[0].rect, Some(Rect::new(0.0, 0.0, 200.0, 200.0)));
		assert!(doc.paint.native_views.cache_key.is_some());

		// A repeated call with nothing changed hits the cache and matches.
		let (second, _) = derive(&mut doc);
		assert_eq!(second, first);

		// Adding a second slot without mutating the DOM must invalidate the
		// cache.
		let other = doc.create(Tag::Div);
		doc.set_style(other, "position:absolute;left:220px;top:0;width:100px;height:100px");
		doc.append(stage, other);
		let (before_embed, _) = derive(&mut doc);
		assert_eq!(before_embed.len(), 1);
		doc.native_slot_or_embed(other, || Box::new(Pane));
		let (after_embed, _) = derive(&mut doc);
		assert_eq!(after_embed.len(), 2);

		// Unembedding without mutating the DOM must invalidate the cache.
		doc.unembed_native(other);
		let (after_unembed, _) = derive(&mut doc);
		assert_eq!(after_unembed.len(), 1);

		// Marking an occluding overlay as decor must invalidate the cache.
		let overlay = doc.create(Tag::Div);
		doc.set_style(
			overlay,
			"position:absolute;left:10px;top:10px;width:50px;height:50px;background:#000",
		);
		doc.append(stage, overlay);
		assert!(derive(&mut doc).0[0].occluded());
		doc.set_native_decor(overlay, true);
		assert!(!derive(&mut doc).0[0].occluded());
		doc.set_native_decor(overlay, false);
		assert!(derive(&mut doc).0[0].occluded());

		// A running opacity animation must bypass the cache and report updated
		// alpha.
		doc.remove(overlay);
		doc.update(0.0);
		let _ = derive(&mut doc);
		let fade = |v: f32| crate::anim::Keyframe::new().set(crate::css::Property::Opacity, v);
		doc.animate(page, vec![fade(1.0), fade(0.2)], crate::anim::Timing {
			duration: 1000.0,
			..crate::anim::Timing::default()
		});
		doc.update(500.0);
		let mid = derive(&mut doc).0[0].alpha;
		assert!(mid < 0.9 && mid > 0.3, "expected mid-fade alpha, got {mid}");
		doc.update(900.0);
		let late = derive(&mut doc).0[0].alpha;
		assert!(late < mid && late > 0.2, "expected later fade alpha < {mid}, got {late}");
		doc.update(1100.0);
		let end = derive(&mut doc).0[0].alpha;
		assert!((end - 1.0).abs() < 1e-2, "expected post-fade base alpha 1.0, got {end}");
	}
}
