//! Content hashing and damage: what a frame draws is summarized as hashes
//! (per scene command, per layer subtree, per drawn item) so unchanged layer
//! rasters and backdrop results are reused and the persistent frame is only
//! redrawn where its pixels can differ.
//! Layer filters participate in both raster-cache keys and propagated item
//! damage: a new shadow direction or color can leave the raster extent
//! unchanged.
//! Images are named by id and content version ([`image_hash`]), so texels
//! rewritten in place damage what draws them too.

use std::{
	hash::Hasher,
	sync::{LazyLock, OnceLock},
};

use stencil_color::Rgba;
use stencil_hash::{ContentHasher, HashMap, hasher};
use stencil_math::{Insets, Mat4, Size, Vec2, Vec3, Vec4};

use crate::{
	GradientGeometry, Rect,
	renderer::ImageEntry,
	scene::{
		BlendMode, Cmd, Dash, Filter, FragmentId, GlyphEffect, ImageId, ImageMapping, Layer, Mask,
		Paint, Radii, Scene, Shadow, ShapeSet, Stop, Tile,
	},
};

/// Edge of a damage tile, device px.
pub const TILE: u32 = 128;
/// More damage rects than this are merged into their bounding boxes.
const MAX_RECTS: usize = 24;
/// Share of a frame's texels, as `(numerator, denominator)`, from which its
/// damage counts as the whole frame ([`whole_if_most`]).
const MOST: (u64, u64) = (3, 4);

/// Combines two in-memory fingerprints in order. Rotate the running hash
/// before adding the next word; the odd multiply and xor-fold disperse its
/// bits without setting up a streaming hasher for every tile intersection.
#[inline]
pub const fn mix(a: u64, b: u64) -> u64 {
	let x = a
		.rotate_left(27)
		.wrapping_add(b ^ 0x9e37_79b9_7f4a_7c15)
		.wrapping_mul(0x9fb2_1c65_1e98_df25);
	x ^ (x >> 31)
}

/// Feeds a value's pixel-relevant content into a hasher.
pub trait Feed {
	/// Writes `self` into `h`.
	fn feed(&self, h: &mut ContentHasher);
}

impl Feed for f32 {
	fn feed(&self, h: &mut ContentHasher) {
		h.write_u32(self.to_bits());
	}
}

impl Feed for u64 {
	fn feed(&self, h: &mut ContentHasher) {
		h.write_u64(*self);
	}
}

impl Feed for bool {
	fn feed(&self, h: &mut ContentHasher) {
		h.write_u8(u8::from(*self));
	}
}

impl<T: Feed, const N: usize> Feed for [T; N] {
	#[inline]
	fn feed(&self, h: &mut ContentHasher) {
		for v in self {
			v.feed(h);
		}
	}
}

impl<T: Feed> Feed for [T] {
	fn feed(&self, h: &mut ContentHasher) {
		h.write_usize(self.len());
		for v in self {
			v.feed(h);
		}
	}
}

impl<T: Feed> Feed for &T {
	fn feed(&self, h: &mut ContentHasher) {
		T::feed(self, h);
	}
}

impl<T: Feed> Feed for Option<T> {
	fn feed(&self, h: &mut ContentHasher) {
		match self {
			None => h.write_u8(0),
			Some(v) => {
				h.write_u8(1);
				v.feed(h);
			},
		}
	}
}

impl<A: Feed, B: Feed> Feed for (A, B) {
	fn feed(&self, h: &mut ContentHasher) {
		self.0.feed(h);
		self.1.feed(h);
	}
}

impl Feed for Rect {
	fn feed(&self, h: &mut ContentHasher) {
		[self.x, self.y, self.w, self.h].feed(h);
	}
}

impl Feed for Vec2 {
	fn feed(&self, h: &mut ContentHasher) {
		self.x.feed(h);
		self.y.feed(h);
	}
}

impl Feed for Size {
	fn feed(&self, h: &mut ContentHasher) {
		self.w.feed(h);
		self.h.feed(h);
	}
}

impl Feed for Insets {
	fn feed(&self, h: &mut ContentHasher) {
		self.top.feed(h);
		self.right.feed(h);
		self.bottom.feed(h);
		self.left.feed(h);
	}
}

impl Feed for Radii {
	fn feed(&self, h: &mut ContentHasher) {
		[self.tl, self.tr, self.br, self.bl].feed(h);
		self.exponent.feed(h);
	}
}

impl Feed for Rgba {
	fn feed(&self, h: &mut ContentHasher) {
		self.0.feed(h);
	}
}

impl Feed for Stop {
	fn feed(&self, h: &mut ContentHasher) {
		self.offset.feed(h);
		self.color.feed(h);
	}
}

impl Feed for Tile {
	fn feed(&self, h: &mut ContentHasher) {
		self.origin.feed(h);
		self.size.feed(h);
		self.repeat.feed(h);
		self.spacing.feed(h);
	}
}

impl Feed for ShapeSet {
	fn feed(&self, h: &mut ContentHasher) {
		self.smoothness.feed(h);
		self.stroke.feed(h);
		h.write_u8(self.align as u8);
		h.write_usize(self.shapes.len());
		for shape in self.shapes.iter() {
			shape.rect.feed(h);
			shape.radii.feed(h);
			shape.exponent.feed(h);
		}
	}
}

impl Feed for GlyphEffect {
	fn feed(&self, h: &mut ContentHasher) {
		self.offset.feed(h);
		self.scale.feed(h);
		self.opacity.feed(h);
		self.blur.feed(h);
	}
}

impl Feed for Paint {
	fn feed(&self, h: &mut ContentHasher) {
		match self {
			Self::Solid(c) => {
				h.write_u8(0);
				c.feed(h);
			},
			Self::Gradient(g) => {
				h.write_u8(6);
				g.transform.to_cols_array().feed(h);
				match g.geometry {
					GradientGeometry::Linear { start, end } => {
						h.write_u8(0);
						start.feed(h);
						end.feed(h);
					},
					GradientGeometry::Elliptical { center, radius } => {
						h.write_u8(1);
						center.feed(h);
						radius.feed(h);
					},
					GradientGeometry::Conic { center, angle } => {
						h.write_u8(2);
						center.feed(h);
						angle.feed(h);
					},
					GradientGeometry::Focal { center, radius, focus, focus_radius } => {
						h.write_u8(3);
						center.feed(h);
						radius.feed(h);
						focus.feed(h);
						focus_radius.feed(h);
					},
				}
				h.write_u8(g.spread as u8);
				h.write_u8(g.alpha as u8);
				h.write_u8(g.color_space as u8);
				g.later_hard_stops.feed(h);
				g.tile.feed(h);
				g.stops().feed(h);
			},
			Self::Mesh(mesh) => {
				h.write_u8(4);
				mesh.tile.feed(h);
				h.write_usize(mesh.vertices.len());
				for v in mesh.vertices.iter() {
					v.position.feed(h);
					v.color.feed(h);
				}
				h.write_usize(mesh.triangles.len());
				for triangle in mesh.triangles.iter() {
					for &i in triangle {
						h.write_u32(i);
					}
				}
			},
			Self::Custom { kind, data, tile, offset } => {
				h.write_u8(7);
				h.write_u16(kind.id());
				data.feed(h);
				tile.feed(h);
				offset.feed(h);
			},
		}
	}
}

impl Feed for Shadow {
	fn feed(&self, h: &mut ContentHasher) {
		self.offset.feed(h);
		self.blur.feed(h);
		self.spread.feed(h);
		self.color.feed(h);
		self.inset.feed(h);
	}
}

impl Feed for Dash {
	fn feed(&self, h: &mut ContentHasher) {
		self.pattern.feed(h);
		self.offset.feed(h);
	}
}

impl Feed for Filter {
	fn feed(&self, h: &mut ContentHasher) {
		match self {
			Self::Graph(graph) => {
				h.write_u8(16);
				graph.feed(h);
			},
			Self::ColorMatrix(rows) => {
				h.write_u8(7);
				rows.feed(h);
			},
			Self::LuminanceToAlpha => h.write_u8(13),
			Self::Blur(s) => {
				h.write_u8(0);
				s.feed(h);
			},
			Self::Saturate(s) => {
				h.write_u8(1);
				s.feed(h);
			},
			Self::Brightness(s) => {
				h.write_u8(2);
				s.feed(h);
			},
			Self::Opacity(s) => {
				h.write_u8(3);
				s.feed(h);
			},
			Self::DropShadow { offset, sigma, color } => {
				h.write_u8(4);
				offset.feed(h);
				sigma.feed(h);
				color.feed(h);
			},
			Self::Displacement { map, scale, pre_blur } => {
				h.write_u8(5);
				map.0.feed(h);
				scale.feed(h);
				pre_blur.feed(h);
			},
			Self::Glass(glass) => {
				h.write_u8(17);
				glass.frost.feed(h);
				h.write_u8(u8::from(glass.dark));
				glass.tint.feed(h);
				glass.amount.feed(h);
			},
			Self::Custom { kind, params, aux, shape } => {
				h.write_u8(15);
				h.write_u16(kind.id());
				params.as_slice().feed(h);
				aux.map(|image| image.0).feed(h);
				shape.feed(h);
			},
		}
	}
}

impl Feed for Mask {
	fn feed(&self, h: &mut ContentHasher) {
		match self {
			Self::Linear { start, end, stops, repeating } => {
				h.write_u8(0);
				start.feed(h);
				end.feed(h);
				stops.feed(h);
				repeating.feed(h);
			},
			Self::Radial { center, radius, stops, repeating } => {
				h.write_u8(1);
				center.feed(h);
				radius.feed(h);
				stops.feed(h);
				repeating.feed(h);
			},
			Self::Conic { center, angle, stops, repeating } => {
				h.write_u8(2);
				center.feed(h);
				angle.feed(h);
				stops.feed(h);
				repeating.feed(h);
			},
		}
	}
}

impl Feed for BlendMode {
	fn feed(&self, h: &mut ContentHasher) {
		h.write_u8(*self as u8);
	}
}

impl Feed for Mat4 {
	#[inline]
	fn feed(&self, h: &mut ContentHasher) {
		self.to_cols_array().feed(h);
	}
}

/// Hash of `v`.
pub fn hash_of<T: Feed + ?Sized>(v: &T) -> u64 {
	let mut h = hasher();
	v.feed(&mut h);
	h.finish()
}

/// Hash naming uploaded image `id` (of `images`) at its current content: id
/// and version, which
/// [`Renderer::update_image`](crate::Renderer::update_image) bumps, so what
/// draws an image rewritten in place reads as changed and misses the layer
/// rasters cached from the old texels. An absent (removed) image hashes apart
/// from every version of a live one, so what drew it reads as changed once it
/// is gone; ids are never reused, so no later image shares an id's hashes.
pub fn image_hash(images: &HashMap<u64, ImageEntry>, id: ImageId) -> u64 {
	hash_of(&(id.0, images.get(&id.0).map(|e| e.version)))
}

/// Hash of a filter chain including revisions of the uploaded images it
/// samples. Retained filter sources are keyed by their published generations
/// just like fragment draws.
pub fn filters_hash(filters: &[Filter], images: &HashMap<u64, ImageEntry>) -> u64 {
	let mut h = hasher();
	filters.feed(&mut h);
	for f in filters {
		for image in f.images() {
			h.write_u64(image_hash(images, image));
		}
	}
	h.finish()
}

/// Where a layer's content is hashed from: the origin of its bounds (local
/// px). Hashes of what a layer draws are relative to it, so a subtree moved
/// as a whole keeps its hash and its cached raster.
pub const fn anchor(layer: &Layer) -> Vec2 {
	layer.bounds.origin()
}

/// The step geometry inside a layer is hashed in, from the layer's
/// [`anchor`]: 1/64 logical px.
///
/// The same content recorded somewhere else comes out of f32 arithmetic with
/// other last bits (a third of a px is no binary fraction), and a layer that
/// only moved must hash the same to keep its raster. The step is the
/// layout's own unit, which the UI rounds coordinates to before it snaps
/// them to pixels, so geometry that differs on purpose differs by a step or
/// more. The device grids of 1x, 2x and 4x are whole steps, half a step
/// from where rounding turns; the thirds of 3x lie a sixth of a step
/// (0.0026 px) from there, ten times the rounding error of coordinates
/// below 4096 px. Contents that hash the same differ by less than a step in
/// every coordinate: under 1/32 device px at 2x and 3/64 at 3x, a twentieth
/// of an edge pixel's coverage at most, never a moved or missing pixel.
pub const STEP: f32 = 1.0 / 64.0;

/// What, added to a distance and taken off again, leaves the distance
/// rounded to [`STEP`]: f32 values from 2^17 to 2^18 lie one step apart,
/// which holds distances under 65536 px (farther ones round to the coarser
/// spacing they reach). Two additions and no call, where `f32::round` is a
/// call on baseline x86-64, twice a glyph.
const SNAP: f32 = 1.5 * 8_388_608.0 * STEP;

/// Steps per texel a layer's raster offset is hashed in: as coarse as the
/// planner tells the phases of a raster's texel grid apart (`PHASES` in
/// plan.rs), which a layer moved by whole texels changes by rounding alone.
const PHASES: f32 = 16.0;

/// A raster offset in whole [`PHASES`] steps (one zero for both signs).
fn phase(v: f32) -> f32 {
	let steps = (v * PHASES).round();
	if steps == 0.0 { 0.0 } else { steps }
}

/// What a command's geometry is hashed from: the [`anchor`] of the layer it
/// is drawn in, in whole [`STEP`]s, or the canvas itself, exactly (where
/// something sits on its canvas decides what is damaged).
#[derive(Copy, Clone, Debug, PartialEq)]
struct Origin {
	at:   Vec2,
	/// [`SNAP`], or 0 to keep every distance as it is.
	snap: f32,
}

impl Origin {
	/// The canvas's own origin: distances from it are positions, kept exact.
	const CANVAS: Self = Self { at: Vec2::splat(0.0), snap: 0.0 };

	/// `layer`'s anchor.
	const fn of(layer: &Layer) -> Self {
		Self { at: anchor(layer), snap: SNAP }
	}

	/// `v`, a length or a distance from the origin, as it is hashed.
	const fn snapped(self, v: f32) -> f32 {
		if self.snap == 0.0 {
			v + 0.0
		} else {
			(v + self.snap) - self.snap
		}
	}

	/// Horizontal position `x` from the origin.
	const fn x(self, x: f32) -> f32 {
		debug_assert!(self.snap != 0.0 || self.at.x == 0.0 && self.at.y == 0.0);
		if self.snap == 0.0 {
			x + 0.0
		} else {
			self.snapped(x - self.at.x)
		}
	}

	/// Vertical position `y` from the origin.
	const fn y(self, y: f32) -> f32 {
		debug_assert!(self.snap != 0.0 || self.at.x == 0.0 && self.at.y == 0.0);
		if self.snap == 0.0 {
			y + 0.0
		} else {
			self.snapped(y - self.at.y)
		}
	}
}

/// `r` as it is hashed from `o`: where it lies and how large it is.
const fn rel(r: &Rect, o: Origin) -> Rect {
	Rect::new(o.x(r.x), o.y(r.y), o.snapped(r.w), o.snapped(r.h))
}

/// Hash of what `layer`'s own raster depends on besides its content (how it
/// composites — transform, opacity, blend, mask, backdrop — is excluded),
/// relative to its [`anchor`].
fn raster_params(layer: &Layer, images: &HashMap<u64, ImageEntry>, h: &mut ContentHasher) {
	let o = Origin::of(layer);
	[o.snapped(layer.bounds.w), o.snapped(layer.bounds.h)].feed(h);
	if layer.filters.iter().any(|f| matches!(f, Filter::Graph(_))) {
		// Graph regions and primitive transforms are recorded in layer px,
		// while cached rasters address their texels relative to this anchor.
		o.at.feed(h);
	}
	layer.clip.map(|(r, radii)| (rel(&r, o), radii)).feed(h);
	layer.shape.feed(h);
	h.write_u64(filters_hash(&layer.filters, images));
	layer.raster_scale.feed(h);
	layer.raster_offset.map(|at| at.map(phase)).feed(h);
	h.write_u8(u8::from(layer.raster_hold));
	h.write_u8(layer.backdrop_scope as u8);
}

/// Hash of everything about `layer` that affects its composite into the
/// parent besides the raster itself and where it lands (its transform).
pub fn composite_params(layer: &Layer, images: &HashMap<u64, ImageEntry>) -> u64 {
	composite_with_opacity(layer, layer.opacity, images)
}

fn composite_with_opacity(layer: &Layer, opacity: f32, images: &HashMap<u64, ImageEntry>) -> u64 {
	// A plain layer's composite depends on neither bounds nor transform.
	// Use the very same feed sequence as the general case, once.
	if opacity == 1.0
		&& layer.blend == BlendMode::Normal
		&& layer.mask.is_none()
		&& layer.shape.is_none()
		&& layer.output_clip.is_none()
		&& layer.backdrop.is_empty()
		&& layer.sense.is_none()
		&& layer.vibrancy.is_none()
		&& layer.backdrop_shape.is_none()
	{
		static PLAIN: LazyLock<u64> = LazyLock::new(|| {
			composite_hash(&Layer::new(Rect::new(0.0, 0.0, 0.0, 0.0)), 1.0, &HashMap::default())
		});
		return *PLAIN;
	}
	composite_hash(layer, opacity, images)
}

fn composite_hash(layer: &Layer, opacity: f32, images: &HashMap<u64, ImageEntry>) -> u64 {
	let mut h = hasher();
	opacity.feed(&mut h);
	layer.blend.feed(&mut h);
	layer.mask.feed(&mut h);
	layer.shape.feed(&mut h);
	match &layer.output_clip {
		None => h.write_u8(0),
		Some(crate::LayerOutputClip::Rounded(rect, radii)) => {
			h.write_u8(1);
			(rel(rect, Origin::of(layer)), *radii).feed(&mut h);
		},
		Some(crate::LayerOutputClip::Path(path, rule)) => {
			h.write_u8(2);
			h.write_u64(crate::path::path_hash(path));
			h.write_u8(*rule as u8);
		},
	}
	h.write_u64(filters_hash(&layer.backdrop, images));
	layer
		.sense
		.as_ref()
		.map(|s| (s.id, s.revision))
		.feed(&mut h);
	layer.vibrancy.map(crate::Vibrancy::bias).feed(&mut h);
	let o = Origin::of(layer);
	layer
		.backdrop_shape
		.map(|(r, radii)| (rel(&r, o), radii))
		.feed(&mut h);
	h.finish()
}

/// Hash of where `layer`'s content lands in its parent's content, from the
/// parent's origin `parent`: an affine transform with its translation taken
/// between the two anchors; a perspective one (not translation-invariant)
/// with both anchors.
fn placement(layer: &Layer, m: &Mat4, parent: Origin, last: &mut Option<([u32; 16], u64)>) -> u64 {
	let o = anchor(layer);
	let mut h = hasher();
	if m.x_axis.w == 0.0 && m.y_axis.w == 0.0 && m.z_axis.w == 0.0 && m.w_axis.w == 1.0 {
		let at = m.transform_point3(Vec3::new(o[0], o[1], 0.0));
		let mut moved = *m;
		moved.w_axis = Vec4::new(parent.x(at.x), parent.y(at.y), at.z, 1.0);
		// Adjacent layers often have identical transforms after rebasing.
		// Compare bits, not f32 equality: signed zero is part of the feed.
		let bits = moved.to_cols_array().map(f32::to_bits);
		if let Some((key, hash)) = last
			&& *key == bits
		{
			return *hash;
		}
		moved.feed(&mut h);
		let hash = h.finish();
		*last = Some((bits, hash));
		hash
	} else {
		(*m, (o, parent.at)).feed(&mut h);
		h.finish()
	}
}

/// Placement-independent payload fingerprints for one physical buffer.
#[derive(Default)]
pub struct ChunkHashes(OnceLock<Prepared>);

/// Sparse auxiliary geometry for commands with a coordinate per vertex.
struct Prepared {
	/// Payload hash and (for a glyph run or polyline) index in `points`.
	cmds:   Box<[(u64, u32)]>,
	/// Fingerprints of recorded vertex positions.
	points: Vec<Positions>,
	/// One placement of immutable commands that don't change the layer stack.
	placed: Option<OnceLock<Placed>>,
}

struct Placed {
	origin: (u64, u32),
	start:  usize,
	hashes: Box<[u64]>,
}

impl Prepared {
	fn placed(
		&self,
		owner: &Scene,
		range: std::ops::Range<usize>,
		origin: Origin,
	) -> Option<&[u64]> {
		let cache = self.placed.as_ref()?;
		// Some commands use the anchor's bits directly, not f32 equality.
		let key = (xy(origin.at.x, origin.at.y), origin.snap.to_bits());
		let placed = cache.get_or_init(|| {
			let mut cursor = 0;
			Placed {
				origin: key,
				start:  range.start,
				hashes: range
					.clone()
					.zip(&owner.local_commands()[range.clone()])
					.map(|(i, cmd)| cmd_hash(owner, cmd, i, origin, Some(self), &mut cursor))
					.collect(),
			}
		});
		if placed.origin != key {
			return None;
		}
		let start = range.start.checked_sub(placed.start)?;
		placed.hashes.get(start..start + range.len())
	}
}

impl Clone for ChunkHashes {
	/// A mutable copy will populate its own cache if it is ever spliced.
	fn clone(&self) -> Self {
		Self::default()
	}
}

impl ChunkHashes {
	/// Forget the physical commands' hashes on mutation of their recording.
	pub(crate) fn clear(&mut self) {
		self.0.take();
	}

	/// Prepare physical payloads on first publication, before the renderer
	/// knows which layer will enclose the chunk. Nested owners are already
	/// prepared.
	pub(crate) fn prepare(&self, scene: &Scene) {
		self.0.get_or_init(|| {
			let mut points = Vec::new();
			let mut can_place = true;
			let mut glyph_cursor = 0;
			let cmds = scene
				.local_commands()
				.iter()
				.enumerate()
				.map(|(i, cmd)| {
					let at = points.len() as u32;
					match cmd {
						Cmd::Glyphs { range, .. } | Cmd::GlyphsEffects { range, .. } => {
							points.push(Positions::new(
								scene.glyphs[range.range()]
									.iter()
									.map(|g| Vec2::new(g.x, g.y)),
							));
						},
						Cmd::Stroke { points: span, .. } => {
							points.push(Positions::new(scene.points[span.range()].iter().copied()));
						},
						Cmd::PushLayer(_) | Cmd::PopLayer | Cmd::Image { .. } | Cmd::Mask { .. } => {
							can_place = false;
						},
						#[cfg(feature = "custom-gpu")]
						Cmd::Node { .. } => can_place = false,
						_ => {},
					}
					(payload_hash(scene, cmd, i, &mut glyph_cursor), at)
				})
				.collect();
			Prepared { cmds, points, placed: can_place.then(OnceLock::new) }
		});
	}
}

/// Per-command hashes of a scene. Every hash is relative to the [`anchor`]
/// of the innermost enclosing layer, in whole [`STEP`]s (top-level commands:
/// absolute and exact), so planners that need the absolute content mix in
/// that anchor.
#[derive(Debug, Default)]
pub struct SceneHashes {
	/// The command hashes are also the cache for the next pass.
	cmd:                Vec<u64>,
	/// Per `PushLayer` command: its subtree's raster content (raster
	/// parameters plus every command inside, nested layers included),
	/// independent of where the layer lies.
	pub layer:          Vec<u64>,
	/// Per `PushLayer`: cursor immediately after its matching pop, or EOF.
	pub end:            Vec<usize>,
	/// Per `PushLayer`: a descendant (not the layer itself) has a backdrop.
	pub backdrop_below: Vec<bool>,
	/// Per `PushLayer`: a descendant (not the layer itself) is vibrant ink
	/// ([`Layer::vibrancy`]).
	pub vibrant_below:  Vec<bool>,
	/// Some layer of the scene has a backdrop.
	pub backdrops:      bool,
	/// [`Scene::stamp`] of the scene hashed (0: none yet).
	source:             u64,
	/// Indices of that scene's fragment references ([`Cmd::Fragment`]),
	/// ascending.
	refs:               Vec<u32>,
	/// Whether a pass over this recording reads live state.
	live:               bool,
	/// Fingerprint `(images, slots)` of the live image versions and slot values
	/// last hashed (`None` when custom GPU nodes are present or not yet
	/// recorded).
	live_key:           Option<(u64, u64)>,
	/// Last rebased affine transform and the hash of its exact bits.
	affine:             Option<([u32; 16], u64)>,
	open:               OpenLayers,
	/// Indices of `Cmd::PushLayer` commands from the previous pass, reset on the
	/// next.
	layers:             Vec<usize>,
	/// Closed top-level layers driven by an animated slot, for O(live slots)
	/// updates when only slot values change on an unchanged scene.
	top_slots:          Vec<TopSlot>,
	/// Every slotted layer in the scene is a closed top-level layer (so a
	/// slot-only change affects no layer's content hash or nested ancestors).
	all_slots_top:      bool,
}

/// A closed top-level slotted layer recorded by [`SceneHashes`].
#[derive(Copy, Clone, Debug)]
struct TopSlot {
	push_at:   usize,
	pop_at:    usize,
	slot:      crate::SlotId,
	slot_hash: u64,
}

/// [`SceneHashes`]'s scratch stack of open layers;
/// `ContentHasher` has no `Debug`, so it prints its depth.
#[derive(Default)]
struct OpenLayers(Vec<OpenLayer>);

struct OpenLayer {
	at:        usize,
	content:   ContentHasher,
	before:    (usize, usize),
	origin:    Origin,
	composite: u64,
	placement: u64,
	slot:      Option<(crate::SlotId, u64)>,
}

impl std::fmt::Debug for OpenLayers {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("OpenLayers").field(&self.0.len()).finish()
	}
}

impl SceneHashes {
	/// Content hash of the command at `at`, relative to its enclosing layer.
	pub(crate) fn command(&self, at: usize) -> u64 {
		self.cmd[at]
	}

	/// Recomputes the hashes of `scene`, whose images are `images`.
	///
	/// An unchanged scene ([`Scene::stamp`]) rehashes only what reads
	/// `images`, `slots` or a render node and rebuilds the layer hashes.
	/// Immutable spliced draws can also keep their hashes across different
	/// scenes, as long as their enclosing layer's anchor is unchanged.
	pub fn compute(
		&mut self,
		scene: &Scene,
		images: &HashMap<u64, ImageEntry>,
		slots: &crate::slots::Slots,
	) {
		let stamp = scene.stamp();
		let same = self.source == stamp;
		if same && !self.live {
			return;
		}
		let current_live_key = if same {
			if let Some((prev_img, prev_slot)) = self.live_key {
				let img_key = live_image_key(scene, images);
				let slot_key = live_slot_key(scene, slots);
				if img_key == prev_img && slot_key == prev_slot {
					return;
				}
				if img_key == prev_img && self.all_slots_top {
					// Only sparse top-level slot values changed: patch their
					// `PopLayer` hashes directly without rewalking all commands.
					for ts in &mut self.top_slots {
						let h = slots.hash(ts.slot);
						if h == ts.slot_hash {
							continue;
						}
						ts.slot_hash = h;
						if let Some((owner, Cmd::PushLayer(layer))) = scene.get_command(ts.push_at) {
							let layer = owner.data.layer(*layer);
							let (opacity, transform) = slots.values(layer);
							let composite = composite_with_opacity(layer, opacity, images);
							let at = placement(layer, transform, Origin::CANVAS, &mut self.affine);
							let pop_hash = mix(mix(composite, self.layer[ts.push_at]), at);
							self.cmd[ts.pop_at] = pop_hash;
						}
					}
					self.live_key = Some((img_key, slot_key));
					return;
				}
				Some((img_key, slot_key))
			} else {
				None
			}
		} else {
			None
		};
		let n = scene.command_count();
		if !same {
			self.source = stamp;
			self.cmd.resize(n, 0);
			self.layer.resize(n, 0);
			self.end.resize(n, n);
			self.backdrop_below.resize(n, false);
			self.vibrant_below.resize(n, false);
			for &at in &self.layers {
				if at < n {
					self.layer[at] = 0;
					self.end[at] = n;
					self.backdrop_below[at] = false;
					self.vibrant_below[at] = false;
				}
			}
			self.layers.clear();
			self.top_slots.clear();
			self.all_slots_top = true;
			self.live =
				scene.own_slots().next().is_some() || scene.own_image_dependencies().next().is_some();
			self.live_key = None;
			self.refs.clear();
			self.refs.extend(scene.fragment_commands());
		}
		#[cfg(feature = "custom-gpu")]
		let mut has_nodes = false;
		#[cfg(not(feature = "custom-gpu"))]
		let has_nodes = false;
		// Number of backdrop (and vibrant) layers seen so far. Comparing at
		// push/pop marks descendants without walking every open ancestor.
		let mut backdrops = 0usize;
		let mut vibrant = 0usize;
		let open = &mut self.open.0;
		open.clear();
		let mut origin = Origin::CANVAS;
		let mut end = 0;
		for (owner, range) in scene.segments(0..n) {
			let start = end;
			end += range.len();
			let out = &mut self.cmd[start..end];
			let cache = owner.cached_hashes.0.get();
			let mut fold = |hashes: &[u64]| {
				if let Some(parent) = open.last_mut() {
					for &own in hashes {
						parent.content.write_u64(own);
					}
				}
			};
			if same {
				if cache.is_some_and(|cache| cache.placed.is_some()) {
					// These commands and their raster origin don't read live state.
					fold(out);
					continue;
				}
			} else if let Some(hashes) = cache.and_then(|c| c.placed(owner, range.clone(), origin)) {
				out.copy_from_slice(hashes);
				fold(hashes);
				continue;
			}
			let base = range.start;
			let mut glyph_cursor = if same || cache.is_some() {
				0
			} else {
				owner.glyph_run_cursor(base)
			};
			let cmds = &owner.local_commands()[range];
			for (j, (cmd, cmd_out)) in cmds.iter().zip(out).enumerate() {
				let i = start + j;
				let own = match cmd {
					Cmd::PushLayer(layer) => {
						let layer = owner.data.layer(*layer);
						let mut h = hasher();
						raster_params(layer, images, &mut h);
						backdrops += usize::from(layer.reads_backdrop());
						vibrant += usize::from(layer.vibrancy.is_some());
						// Resolve here while we have the physical owner. A pop
						// can be many splices away from its matching push.
						let (opacity, transform) = slots.values(layer);
						let at = placement(layer, transform, origin, &mut self.affine);
						let slot_info = if same {
							None
						} else {
							layer.slot.map(|id| (id, slots.hash(id)))
						};
						if !same && slot_info.is_some() && !open.is_empty() {
							self.all_slots_top = false;
						}
						origin = Origin::of(layer);
						open.push(OpenLayer {
							at: i,
							content: h,
							before: (backdrops, vibrant),
							origin,
							composite: composite_with_opacity(layer, opacity, images),
							placement: at,
							slot: slot_info,
						});
						if !same {
							self.layers.push(i);
						}
						*cmd_out = 0;
						continue;
					},
					Cmd::PopLayer => {
						let Some(layer) = open.pop() else {
							*cmd_out = 0;
							continue;
						};
						if !same
							&& open.is_empty()
							&& let Some((slot, slot_hash)) = layer.slot
						{
							self
								.top_slots
								.push(TopSlot { push_at: layer.at, pop_at: i, slot, slot_hash });
						}
						origin = open.last().map_or(Origin::CANVAS, |o| o.origin);
						self.end[layer.at] = i + 1;
						self.backdrop_below[layer.at] = backdrops != layer.before.0;
						self.vibrant_below[layer.at] = vibrant != layer.before.1;
						let content = layer.content.finish();
						self.layer[layer.at] = content;
						mix(mix(layer.composite, content), layer.placement)
					},
					Cmd::Image { .. } | Cmd::Mask { .. } => {
						live_hash(owner, cmd, images, origin).expect("a live command hashes live state")
					},
					#[cfg(feature = "custom-gpu")]
					Cmd::Node { .. } => {
						self.live = true;
						has_nodes = true;
						live_hash(owner, cmd, images, origin).expect("a live command hashes live state")
					},
					_ if same => *cmd_out,
					_ => cmd_hash(owner, cmd, base + j, origin, cache, &mut glyph_cursor),
				};
				*cmd_out = own;
				if let Some(parent) = open.last_mut() {
					parent.content.write_u64(own);
				}
			}
		}
		// Unbalanced pushes: close them like the planner does (at the end).
		while let Some(layer) = open.pop() {
			if !same && layer.slot.is_some() {
				self.all_slots_top = false;
			}
			self.backdrop_below[layer.at] = backdrops != layer.before.0;
			self.vibrant_below[layer.at] = vibrant != layer.before.1;
			self.end[layer.at] = n;
			self.layer[layer.at] = layer.content.finish();
		}
		self.backdrops = backdrops > 0;
		if same && self.all_slots_top {
			for ts in &mut self.top_slots {
				ts.slot_hash = slots.hash(ts.slot);
			}
		}
		if self.live && !has_nodes {
			self.live_key = Some(
				current_live_key
					.unwrap_or_else(|| (live_image_key(scene, images), live_slot_key(scene, slots))),
			);
		} else {
			self.live_key = None;
		}
	}

	/// Indices of the fragment references inside the layer pushed at `at`,
	/// those in nested layers included.
	pub(crate) fn refs_in(&self, at: usize) -> &[u32] {
		let end = self.end.get(at).copied().unwrap_or(at);
		let from = self.refs.partition_point(|&i| (i as usize) < at);
		let to = self.refs.partition_point(|&i| (i as usize) < end);
		&self.refs[from..to.max(from)]
	}

	/// [`Self::layer`] of the layer pushed at `at` in `scene` (the scene
	/// hashed), together with what every fragment referenced inside it, in
	/// nested layers too, shows now. `shown` tells that per fragment id, by
	/// a value that changes whenever the fragment's canvas shows other
	/// pixels (its published generation; references nested in the fragment
	/// change it in turn). A recording holds the fragment recordings it was
	/// made with while its references draw the newest one of each id, so
	/// `layer` alone would still name a raster whose fragments have since
	/// drawn something else. Equal to `layer` for a layer without
	/// references.
	pub fn layer_showing(
		&self,
		scene: &Scene,
		at: usize,
		mut shown: impl FnMut(FragmentId) -> u64,
	) -> u64 {
		self
			.refs_in(at)
			.iter()
			.fold(self.layer[at], |h, &i| match scene.command(i as usize) {
				(owner, Cmd::Fragment { fragment, .. }) => {
					mix(h, shown(owner.data.fragment(*fragment).id))
				},
				(owner, Cmd::PushLayer(layer)) => owner
					.data
					.layer(*layer)
					.filter_contents()
					.fold(h, |h, (fragment, _)| mix(h, shown(fragment.id))),
				_ => h,
			})
	}
}

/// Packs two exactly represented coordinate components.
#[inline]
fn xy(x: f32, y: f32) -> u64 {
	u64::from(x.to_bits()) | u64::from(y.to_bits()) << 32
}

/// An odd, index-specific weight: changing one vertex changes its sum. A
/// weighted sum lets a common translation be applied without reading the
/// vertices.
#[inline]
const fn weight(i: usize) -> u64 {
	mix(i as u64, 0x632b_e59b_d9b4_e019) | 1
}

/// Integer code of a layer-snapped coordinate. In the regular range the grid
/// is uniform and translations add. Outside it preserve the exact f32 bits
/// under a disjoint tag; those coordinates use the ordinary vertex walk.
#[inline]
fn ticks(q: f32) -> u64 {
	if q.abs() < 65_536.0 {
		((q * (1.0 / STEP)) as i64) as u64
	} else {
		(1 << 62) | u64::from(q.to_bits())
	}
}

fn live_image_key(scene: &Scene, images: &HashMap<u64, ImageEntry>) -> u64 {
	let mut h = 0_u64;
	for id in scene.own_image_dependencies() {
		match images.get(&id.0) {
			Some(e) => {
				h = mix(h, 1);
				h = mix(h, e.version);
			},
			None => h = mix(h, 0),
		}
	}
	h
}

fn live_slot_key(scene: &Scene, slots: &crate::slots::Slots) -> u64 {
	let mut h = 0_u64;
	for id in scene.own_slots() {
		h = mix(h, slots.hash(id));
	}
	h
}

#[inline]
const fn radii_is_zero(r: &Radii) -> bool {
	r.tl.x.to_bits() == 0
		&& r.tl.y.to_bits() == 0
		&& r.tr.x.to_bits() == 0
		&& r.tr.y.to_bits() == 0
		&& r.br.x.to_bits() == 0
		&& r.br.y.to_bits() == 0
		&& r.bl.x.to_bits() == 0
		&& r.bl.y.to_bits() == 0
		&& r.exponent.to_bits() == 2.0_f32.to_bits()
}

/// Geometry of a glyph run or polyline, directly from the coordinates the
/// raster hashes. Also the reference calculation for numerically ambiguous
/// placements. Canvas positions are never quantized.
fn vertex_hash(points: impl Iterator<Item = Vec2>, o: Origin) -> u64 {
	let (mut x, mut y) = (0_u64, 0_u64);
	if o.snap == 0.0 {
		for (i, p) in points.enumerate() {
			let w = weight(i);
			x = x.wrapping_add(w.wrapping_mul(u64::from((p.x + 0.0).to_bits())));
			y = y.wrapping_add(w.wrapping_mul(u64::from((p.y + 0.0).to_bits())));
		}
	} else {
		let (ox, oy, snap) = (o.at.x, o.at.y, o.snap);
		for (i, p) in points.enumerate() {
			let w = weight(i);
			let qx = ((p.x - ox) + snap) - snap;
			let qy = ((p.y - oy) + snap) - snap;
			x = x.wrapping_add(w.wrapping_mul(ticks(qx)));
			y = y.wrapping_add(w.wrapping_mul(ticks(qy)));
		}
	}
	mix(x, y)
}

/// One axis of a shape in the first vertex's coordinate system.
#[derive(Default)]
struct Axis {
	/// First recorded coordinate on this axis.
	at:      f32,
	/// Maximum exact distance from `at`, for the rounding error bound.
	span:    f64,
	/// Sum of the weighted local grid coordinates.
	local:   u64,
	/// Total weight of samples exactly on the local grid.
	on_grid: u64,
	/// Fractional residual of each off-grid phase and the accumulated weights
	/// up to that phase. Integer/half-pixel glyph runs need no allocation.
	cuts:    Vec<(f64, u64)>,
}

impl Axis {
	/// Includes one local coordinate and its signed distance from the grid.
	fn add(&mut self, p: f32, w: u64) {
		let d = f64::from(p) - f64::from(self.at);
		let q = Origin { at: Vec2::ZERO, snap: SNAP }.snapped(p - self.at);
		self.span = if d.is_finite() {
			self.span.max(d.abs())
		} else {
			f64::INFINITY
		};
		self.local = self.local.wrapping_add(w.wrapping_mul(ticks(q)));
		let residual = d - f64::from(q);
		if residual == 0.0 {
			self.on_grid = self.on_grid.wrapping_add(w);
		} else if let Some((_, sum)) = self.cuts.iter_mut().take(4).find(|(r, _)| *r == residual) {
			*sum = sum.wrapping_add(w);
		} else {
			self.cuts.push((residual, w));
		}
	}

	/// Orders the thresholds at which a translated vertex rounds one tick
	/// differently.
	fn finish(&mut self) {
		self.cuts.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
		self.cuts.dedup_by(|a, b| {
			if a.0 != b.0 {
				return false;
			}
			b.1 = b.1.wrapping_add(a.1);
			true
		});
		let mut prefix = 0_u64;
		for (_, w) in &mut self.cuts {
			prefix = prefix.wrapping_add(*w);
			*w = prefix;
		}
	}

	/// Weight of the vertices strictly below `cut`. Very near a threshold the
	/// recorder's f32 subtraction (or a ties-to-even decision) can move a vertex
	/// across it. Let the original arithmetic decide rather than guessing.
	fn below(&self, cut: f64, error: f64) -> Option<u64> {
		if cut.abs() <= error {
			return None;
		}
		let i = self.cuts.partition_point(|&(r, _)| r < cut);
		let mut sum: u64 = if cut > 0.0 { self.on_grid } else { 0 };
		if i != 0 {
			let (r, w) = self.cuts[i - 1];
			if cut - r <= error {
				return None;
			}
			sum = sum.wrapping_add(w);
		}
		if self.cuts.get(i).is_some_and(|&(r, _)| r - cut <= error) {
			return None;
		}
		Some(sum)
	}

	/// Translates the local fingerprint to `placed`, the first coordinate as
	/// snapped by the enclosing layer. Every local vertex moves by the same
	/// whole ticks plus at most one rounding correction on either side.
	fn placed(&self, from: f32, placed: f32, weights: u64) -> Option<u64> {
		let delta = f64::from(self.at) - f64::from(from);
		let bound = self.span + delta.abs();
		if bound.is_nan() || bound >= 65_535.0 {
			return None;
		}
		let residual = delta - f64::from(placed);
		// Bounds the f32 subtraction error for *every* vertex of this axis.
		let error = (bound + 1.0) * f64::from(f32::EPSILON);
		let half = 0.5 * f64::from(STEP);
		let moved = self.local.wrapping_add(weights.wrapping_mul(ticks(placed)));
		if self.cuts.is_empty() {
			return (residual.abs() + error < half).then_some(moved);
		}
		let lower = self.below(-half - residual, error)?;
		let upper = weights.wrapping_sub(self.below(half - residual, error)?);
		Some(moved.wrapping_sub(lower).wrapping_add(upper))
	}
}

/// Exact canvas fingerprint and the two translation-independent layer axes.
#[derive(Default)]
struct Positions {
	/// Exact, unquantized positions when drawn directly on the canvas.
	canvas:  u64,
	/// Total of the index weights; a translation by one tick adds this.
	weights: u64,
	/// Local position sums and phase corrections, independently per axis.
	axes:    [Axis; 2],
}

impl Positions {
	/// Prepares all coordinate contributions once when the recording is sealed.
	fn new(points: impl Iterator<Item = Vec2>) -> Self {
		let mut result = Self::default();
		let (mut x, mut y) = (0_u64, 0_u64);
		for (i, p) in points.enumerate() {
			if i == 0 {
				result.axes[0].at = p.x;
				result.axes[1].at = p.y;
			}
			let w = weight(i);
			result.weights = result.weights.wrapping_add(w);
			result.axes[0].add(p.x, w);
			result.axes[1].add(p.y, w);
			x = x.wrapping_add(w.wrapping_mul(u64::from((p.x + 0.0).to_bits())));
			y = y.wrapping_add(w.wrapping_mul(u64::from((p.y + 0.0).to_bits())));
		}
		result.canvas = mix(x, y);
		for axis in &mut result.axes {
			axis.finish();
		}
		result
	}

	/// Places the prepared geometry. No glyph, vertex, effect or paint is
	/// read unless an axis is outside the uniform grid or too close to a tie.
	fn placed(&self, o: Origin) -> Option<u64> {
		if o.snap == 0.0 {
			return Some(self.canvas);
		}
		let [x, y] = &self.axes;
		Some(mix(
			x.placed(o.at.x, o.x(x.at), self.weights)?,
			y.placed(o.at.y, o.y(y.at), self.weights)?,
		))
	}
}

/// Hash of a command showing what can change under an unchanged recording
/// (an image's texels, a render node's version), its geometry hashed from
/// `o`; `None` for every other command, which [`cmd_hash`] hashes.
#[inline]
fn live_hash(
	scene: &Scene,
	cmd: &Cmd,
	images: &HashMap<u64, ImageEntry>,
	o: Origin,
) -> Option<u64> {
	match cmd {
		Cmd::Image { rect, radii, image, opacity, sampling, mapping } => {
			let mut h = hasher();
			h.write_u8(8);
			rel(rect, o).feed(&mut h);
			radii.get(scene).feed(&mut h);
			h.write_u64(image_hash(images, *image));
			opacity.feed(&mut h);
			h.write_u8(*sampling as u8);
			if let Some(mapping) = mapping {
				match scene.data.image_mapping(*mapping) {
					ImageMapping::Tile(tile) => tile.feed(&mut h),
					ImageMapping::Patch(uv) => {
						h.write_u8(1);
						uv.feed(&mut h);
					},
				}
			}
			Some(h.finish())
		},
		#[cfg(feature = "custom-gpu")]
		Cmd::Node { rect, radii, node } => {
			let mut h = hasher();
			h.write_u8(19);
			rel(rect, o).feed(&mut h);
			radii.feed(&mut h);
			let node = scene.data.node(*node);
			h.write_usize(node.key());
			h.write_u64(node.0.version());
			Some(h.finish())
		},
		Cmd::Mask { rect, mask, paint } => {
			let mut h = hasher();
			h.write_u8(9);
			rel(rect, o).feed(&mut h);
			h.write_u64(image_hash(images, *mask));
			paint.with(scene, |p| p.feed(&mut h));
			Some(h.finish())
		},
		_ => None,
	}
}

/// Immutable part of a command: paint, shape, style and content, never
/// its placement in an enclosing layer. Live commands hash separately.
fn payload_hash(scene: &Scene, cmd: &Cmd, local: usize, glyph_cursor: &mut usize) -> u64 {
	match cmd {
		Cmd::PushLayer(_) | Cmd::PopLayer | Cmd::Image { .. } | Cmd::Mask { .. } => return 0,
		#[cfg(feature = "custom-gpu")]
		Cmd::Node { .. } => return 0,
		Cmd::PopClip => {
			static POP_CLIP: LazyLock<u64> = LazyLock::new(|| {
				let mut h = hasher();
				h.write_u8(2);
				h.finish()
			});
			return *POP_CLIP;
		},
		Cmd::PushClip(_, radii) if radii_is_zero(radii) => {
			static RECT_CLIP: LazyLock<u64> = LazyLock::new(|| {
				let mut h = hasher();
				h.write_u8(1);
				Radii::ZERO.feed(&mut h);
				h.finish()
			});
			return *RECT_CLIP;
		},
		Cmd::Fill {
			radii: crate::scene::Corners::All(r, e),
			paint: crate::scene::PaintRef::Solid(c),
			..
		} if r.to_bits() == 0 && e.to_bits() == 2.0_f32.to_bits() => {
			static FILL_ZERO_SOLID: LazyLock<ContentHasher> = LazyLock::new(|| {
				let mut h = hasher();
				h.write_u8(3);
				Radii::ZERO.feed(&mut h);
				h.write_u8(0);
				h
			});
			let mut h = FILL_ZERO_SOLID.clone();
			c.feed(&mut h);
			return h.finish();
		},
		_ => {},
	}
	let mut h = hasher();
	let paint = |h: &mut ContentHasher, p: &crate::scene::PaintRef| p.with(scene, |p| p.feed(h));
	match cmd {
		Cmd::PushLayer(_) | Cmd::PopLayer | Cmd::Image { .. } | Cmd::Mask { .. } | Cmd::PopClip => {
			unreachable!()
		},
		#[cfg(feature = "custom-gpu")]
		Cmd::Node { .. } => unreachable!(),
		Cmd::PushClip(_, radii) => {
			h.write_u8(1);
			radii.feed(&mut h);
		},
		Cmd::FillPath { path, rule, edges, paint: p } => {
			let (path, t) = scene.data.path(*path);
			h.write_u8(13);
			h.write_u64(crate::path::path_hash(path));
			h.write_u8(*rule as u8);
			h.write_u8(*edges as u8);
			t.matrix2.to_cols_array().feed(&mut h);
			paint(&mut h, p);
		},
		Cmd::StrokePath { path, stroke, edges, paint: p } => {
			let (path, t) = scene.data.path(*path);
			h.write_u8(14);
			h.write_u64(crate::path::path_hash(path));
			h.write_u64(scene.data.stroke(*stroke).key());
			h.write_u8(*edges as u8);
			t.matrix2.to_cols_array().feed(&mut h);
			paint(&mut h, p);
		},
		Cmd::PushPathClip { path, rule, edges } => {
			let (path, t) = scene.data.path(*path);
			h.write_u8(15);
			h.write_u64(crate::path::path_hash(path));
			h.write_u8(*rule as u8);
			h.write_u8(*edges as u8);
			t.matrix2.to_cols_array().feed(&mut h);
		},
		Cmd::FillShape { shape, paint: p } => {
			h.write_u8(11);
			scene.data.shape(*shape).feed(&mut h);
			paint(&mut h, p);
		},
		Cmd::Glyphs { range, paint: p } | Cmd::GlyphsEffects { range, paint: p, .. } => {
			if let Cmd::GlyphsEffects { effects, .. } = cmd {
				h.write_u8(12);
				scene.glyph_effects[effects.range()].feed(&mut h);
			} else {
				h.write_u8(7);
			}
			h.write_usize(range.range().len());
			h.write_u64(scene.local_glyph_keys_at(local, glyph_cursor));
			paint(&mut h, p);
		},
		Cmd::Fill { radii, paint: p, .. } => {
			h.write_u8(3);
			radii.get(scene).feed(&mut h);
			paint(&mut h, p);
		},
		Cmd::Border { radii, style, .. } => {
			let (widths, colors, styles) = scene.data.border(*style);
			h.write_u8(4);
			radii.feed(&mut h);
			widths.feed(&mut h);
			colors.feed(&mut h);
			for s in styles {
				h.write_u8(*s as u8);
			}
		},
		Cmd::Ring { radii, width, paint: p, .. } => {
			h.write_u8(5);
			radii.get(scene).feed(&mut h);
			width.feed(&mut h);
			paint(&mut h, p);
		},
		Cmd::Shadow { radii, shadow, .. } => {
			h.write_u8(6);
			radii.feed(&mut h);
			scene.data.shadow(*shadow).feed(&mut h);
		},
		Cmd::Deferred { source, transform } => {
			h.write_u8(16);
			h.write_u64(scene.data.deferred(*source).id());
			transform.matrix2.to_cols_array().feed(&mut h);
		},
		Cmd::Stroke { points, width, paint: p, dash, round_caps } => {
			h.write_u8(10);
			h.write_usize(points.range().len());
			width.feed(&mut h);
			paint(&mut h, p);
			dash.map(|d| scene.data.dash(d).as_ref()).feed(&mut h);
			round_caps.feed(&mut h);
		},
		Cmd::Fragment { fragment, .. } => {
			h.write_u8(18);
			let fragment = scene.data.fragment(*fragment);
			h.write_u64(fragment.id.get());
			h.write_u64(fragment.version);
			fragment.size.feed(&mut h);
		},
	}
	h.finish()
}

/// Combines a command's invariant payload with its position in the actual
/// open layer (or on its canvas). Cached and directly recorded commands use
/// identical position codes, even when the layer starts in another segment.
fn cmd_hash(
	scene: &Scene,
	cmd: &Cmd,
	local: usize,
	o: Origin,
	cache: Option<&Prepared>,
	glyph_cursor: &mut usize,
) -> u64 {
	let base =
		cache.map_or_else(|| payload_hash(scene, cmd, local, glyph_cursor), |c| c.cmds[local].0);
	let series = || cache.and_then(|c| c.points[c.cmds[local].1 as usize].placed(o));
	let point = |p: Vec2| xy(o.x(p.x), o.y(p.y));
	let geo = match cmd {
		Cmd::PushClip(r, _)
		| Cmd::Fill { rect: r, .. }
		| Cmd::Border { rect: r, .. }
		| Cmd::Ring { rect: r, .. }
		| Cmd::Shadow { rect: r, .. }
		| Cmd::Fragment { rect: r, .. } => mix(point(r.origin()), xy(o.snapped(r.w), o.snapped(r.h))),
		Cmd::FillPath { path, .. }
		| Cmd::StrokePath { path, .. }
		| Cmd::PushPathClip { path, .. } => point(scene.data.path(*path).1.translation),
		Cmd::Deferred { transform, .. } => point(transform.translation),
		Cmd::Glyphs { range, .. } | Cmd::GlyphsEffects { range, .. } => {
			series().unwrap_or_else(|| {
				vertex_hash(
					scene.glyphs[range.range()]
						.iter()
						.map(|g| Vec2::new(g.x, g.y)),
					o,
				)
			})
		},
		Cmd::Stroke { points, .. } => {
			series().unwrap_or_else(|| vertex_hash(scene.points[points.range()].iter().copied(), o))
		},
		// ShapeSet already fingerprints every constituent in absolute
		// coordinates.
		Cmd::FillShape { .. } => xy(o.at.x, o.at.y),
		Cmd::PopClip => return base,
		_ => unreachable!("layers and live commands are hashed in the stack walk"),
	};
	mix(base, geo)
}

/// Per-tile hashes of a surface's drawn items: tile `t` hashes, in drawing
/// order, every item whose bounds touch it.
pub fn tile_hashes(
	items: &[(Rect, u64)],
	origin: Vec2,
	scale: f32,
	[w, h]: [u32; 2],
	seed: u64,
	out: &mut Vec<u64>,
) {
	let nx = w.div_ceil(TILE) as usize;
	let ny = h.div_ceil(TILE) as usize;
	if nx == 0 || ny == 0 {
		out.clear();
		return;
	}
	let len = nx * ny;
	if out.len() == len {
		out.fill(seed);
	} else {
		out.clear();
		out.resize(len, seed);
	}
	// `TILE` is a power of two (128), so multiplying by `1.0 / TILE` is exact
	// and avoids 4 scalar float divisions per item.
	let inv_t = scale * (1.0 / TILE as f32);
	if len == 1 {
		let ox = origin[0];
		let oy = origin[1];
		let tile = &mut out[0];
		for (r, hash) in items {
			let x0 = ((r.x - ox) * inv_t).floor().max(0.0);
			let y0 = ((r.y - oy) * inv_t).floor().max(0.0);
			let x1 = ((r.right() - ox) * inv_t).floor();
			let y1 = ((r.bottom() - oy) * inv_t).floor();
			if x1 >= x0 && y1 >= y0 && x0 <= 0.0 && y0 <= 0.0 {
				*tile = mix(*tile, *hash);
			}
		}
		return;
	}
	// Last tile index of each axis: an item's clamped bounds need no
	// per-item float conversion of the surface's size.
	let (last_x, last_y) = ((nx - 1) as f32, (ny - 1) as f32);
	let ox = origin[0];
	let oy = origin[1];
	for (r, hash) in items {
		let x0 = ((r.x - ox) * inv_t).floor().max(0.0);
		let y0 = ((r.y - oy) * inv_t).floor().max(0.0);
		let x1 = ((r.right() - ox) * inv_t).floor();
		let y1 = ((r.bottom() - oy) * inv_t).floor();
		// Empty (or non-finite) bounds, or entirely past the last tile:
		// the item touches no tile.
		if !(x1 >= x0 && y1 >= y0 && x0 <= last_x && y0 <= last_y) {
			continue;
		}
		let (x0, y0) = (x0 as usize, y0 as usize);
		let x1 = x1.min(last_x) as usize;
		let y1 = y1.min(last_y) as usize;
		let row = y0 * nx;
		if y0 == y1 {
			if x0 == x1 {
				let tile = &mut out[row + x0];
				*tile = mix(*tile, *hash);
			} else {
				// One row: the item's tiles are contiguous.
				for tile in &mut out[row + x0..=row + x1] {
					*tile = mix(*tile, *hash);
				}
			}
			continue;
		}
		// Every row covers the same window; slicing it out of the row
		// leaves the mixing loop without bounds checks.
		for line in out[row..(y1 + 1) * nx].chunks_exact_mut(nx) {
			for tile in &mut line[x0..=x1] {
				*tile = mix(*tile, *hash);
			}
		}
	}
}

/// Recomputes only the tiles touched by `dirty` rects, copying untouched
/// tiles verbatim from `prev`. Returns `true` when any dirty rect touched a
/// tile (so `out` was populated), or `false` when no tile can differ from
/// `prev` (leaving `out` untouched).
///
/// The resulting `out` is bit-for-bit identical to [`tile_hashes`] whenever
/// `prev` holds the previous tile hashes and every item whose rect or hash
/// changed has both its old and new rects included in `dirty`.
#[expect(
	clippy::too_many_arguments,
	reason = "matches `tile_hashes` plus dirty rects and baseline"
)]
pub fn tile_hashes_dirty(
	items: &[(Rect, u64)],
	dirty: &[Rect],
	origin: Vec2,
	scale: f32,
	[w, h]: [u32; 2],
	seed: u64,
	prev: &[u64],
	out: &mut Vec<u64>,
) -> bool {
	let nx = w.div_ceil(TILE) as usize;
	let ny = h.div_ceil(TILE) as usize;
	let len = nx * ny;
	if len == 0 || prev.len() != len {
		tile_hashes(items, origin, scale, [w, h], seed, out);
		return true;
	}
	let inv_t = scale * (1.0 / TILE as f32);
	let (last_x, last_y) = ((nx - 1) as f32, (ny - 1) as f32);
	let ox = origin[0];
	let oy = origin[1];
	// Stack-allocated bitset for up to 1024 tiles (e.g. 4K×4K @ 128px); spills
	// to a small Vec only for gigantic surfaces.
	let words = len.div_ceil(64);
	let mut stack_bits = [0_u64; 16];
	let mut heap_bits = Vec::new();
	let bits: &mut [u64] = if words <= stack_bits.len() {
		&mut stack_bits[..words]
	} else {
		heap_bits.resize(words, 0);
		&mut heap_bits
	};
	let mut min_x = usize::MAX;
	let mut min_y = usize::MAX;
	let mut max_x = 0_usize;
	let mut max_y = 0_usize;
	for r in dirty {
		let x0 = ((r.x - ox) * inv_t).floor().max(0.0);
		let y0 = ((r.y - oy) * inv_t).floor().max(0.0);
		let x1 = ((r.right() - ox) * inv_t).floor();
		let y1 = ((r.bottom() - oy) * inv_t).floor();
		if !(x1 >= x0 && y1 >= y0 && x0 <= last_x && y0 <= last_y) {
			continue;
		}
		let (x0, y0) = (x0 as usize, y0 as usize);
		let x1 = x1.min(last_x) as usize;
		let y1 = y1.min(last_y) as usize;
		min_x = min_x.min(x0);
		min_y = min_y.min(y0);
		max_x = max_x.max(x1);
		max_y = max_y.max(y1);
		for ty in y0..=y1 {
			let row = ty * nx;
			for tx in x0..=x1 {
				let idx = row + tx;
				bits[idx >> 6] |= 1_u64 << (idx & 63);
			}
		}
	}
	if min_x == usize::MAX {
		return false;
	}
	out.clear();
	out.extend_from_slice(prev);
	let mut dirty_count = 0_usize;
	for ty in min_y..=max_y {
		let row = ty * nx;
		for tx in min_x..=max_x {
			let idx = row + tx;
			if (bits[idx >> 6] & (1_u64 << (idx & 63))) != 0 {
				out[idx] = seed;
				dirty_count += 1;
			}
		}
	}
	if dirty_count == len {
		tile_hashes(items, origin, scale, [w, h], seed, out);
		return true;
	}
	let (min_xf, min_yf) = (min_x as f32, min_y as f32);
	let (max_xf, max_yf) = (max_x as f32, max_y as f32);
	if min_x == max_x && min_y == max_y {
		let idx = min_y * nx + min_x;
		let tile = &mut out[idx];
		for (r, hash) in items {
			let x0 = ((r.x - ox) * inv_t).floor().max(0.0);
			let y0 = ((r.y - oy) * inv_t).floor().max(0.0);
			let x1 = ((r.right() - ox) * inv_t).floor();
			let y1 = ((r.bottom() - oy) * inv_t).floor();
			if x1 >= x0 && y1 >= y0 && x0 <= min_xf && y0 <= min_yf && x1 >= min_xf && y1 >= min_yf {
				*tile = mix(*tile, *hash);
			}
		}
		return true;
	}
	for (r, hash) in items {
		let x0 = ((r.x - ox) * inv_t).floor().max(0.0);
		let y0 = ((r.y - oy) * inv_t).floor().max(0.0);
		let x1 = ((r.right() - ox) * inv_t).floor();
		let y1 = ((r.bottom() - oy) * inv_t).floor();
		if !(x1 >= x0 && y1 >= y0 && x0 <= max_xf && y0 <= max_yf && x1 >= min_xf && y1 >= min_yf) {
			continue;
		}
		let x0 = (x0 as usize).max(min_x);
		let y0 = (y0 as usize).max(min_y);
		let x1 = x1.min(max_xf) as usize;
		let y1 = y1.min(max_yf) as usize;
		for ty in y0..=y1 {
			let row = ty * nx;
			for tx in x0..=x1 {
				let idx = row + tx;
				if (bits[idx >> 6] & (1_u64 << (idx & 63))) != 0 {
					out[idx] = mix(out[idx], *hash);
				}
			}
		}
	}
	true
}

/// Working memory of [`damaged_tiles`], retained across rows and plans.
#[derive(Debug, Default)]
pub struct DamageScratch {
	open: Vec<[u32; 4]>,
	next: Vec<[u32; 4]>,
}

/// Device-px rects `[x, y, w, h]` covering the tiles whose hashes differ
/// (all of them when `prev` does not match in size), clamped to `[w, h]`.
pub fn damaged_tiles(
	prev: &[u64],
	cur: &[u64],
	[w, h]: [u32; 2],
	out: &mut Vec<[u32; 4]>,
	scratch: &mut DamageScratch,
) {
	let nx = w.div_ceil(TILE) as usize;
	if prev.len() != cur.len() {
		out.push([0, 0, w, h]);
		return;
	}
	let DamageScratch { open, next } = scratch;
	open.clear();
	next.clear();
	// Extend runs with equal columns from the preceding row; both `open` and
	// this row's runs are strictly ascending in `x`.
	for (ty, row) in cur.chunks(nx.max(1)).enumerate() {
		let y = ty as u32 * TILE;
		let mut tx = 0;
		let mut open_idx = 0;
		while tx < row.len() {
			if row[tx] == prev[ty * nx + tx] {
				tx += 1;
				continue;
			}
			let start = tx;
			while tx < row.len() && row[tx] != prev[ty * nx + tx] {
				tx += 1;
			}
			let x = start as u32 * TILE;
			let rw = (tx - start) as u32 * TILE;
			while open_idx < open.len() && open[open_idx][0] < x {
				out.push(open[open_idx]);
				open_idx += 1;
			}
			if let Some(&r) = open.get(open_idx)
				&& r[0] == x
				&& r[2] == rw
				&& r[1] + r[3] == y
			{
				next.push([r[0], r[1], r[2], r[3] + TILE]);
				open_idx += 1;
			} else {
				next.push([x, y, rw, TILE]);
			}
		}
		out.extend_from_slice(&open[open_idx..]);
		open.clear();
		std::mem::swap(open, next);
	}
	out.append(open);
	for r in out.iter_mut() {
		r[2] = r[2].min(w.saturating_sub(r[0]));
		r[3] = r[3].min(h.saturating_sub(r[1]));
	}
	out.retain(|r| r[2] > 0 && r[3] > 0);
}

/// Merges rects until they are pairwise disjoint (scissored redraw would blend
/// overlaps twice), joining touching ones when that wastes little area, and
/// bounds the count so the redraw stays cheap to encode.
pub fn normalize(rects: &mut Vec<[u32; 4]>) {
	let touch = |a: &[u32; 4], b: &[u32; 4]| {
		a[0] <= b[0] + b[2] && b[0] <= a[0] + a[2] && a[1] <= b[1] + b[3] && b[1] <= a[1] + a[3]
	};
	let overlap = |a: &[u32; 4], b: &[u32; 4]| {
		a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
	};
	let union = |a: &[u32; 4], b: &[u32; 4]| {
		let x = a[0].min(b[0]);
		let y = a[1].min(b[1]);
		let r = (a[0] + a[2]).max(b[0] + b[2]);
		let bt = (a[1] + a[3]).max(b[1] + b[3]);
		[x, y, r - x, bt - y]
	};
	let area = |r: &[u32; 4]| u64::from(r[2]) * u64::from(r[3]);
	if rects.len() <= 1 {
		return;
	}
	// Merging `i < j` into `rects[i]` preserves `rects[i][0]`, and `remove(j)`
	// keeps all remaining elements sorted by `x`.
	rects.sort_unstable_by_key(|r| (r[0], r[1]));
	loop {
		let mut merged = false;
		let mut i = 0;
		while i < rects.len() {
			let mut j = i + 1;
			while j < rects.len() && rects[j][0] <= rects[i][0] + rects[i][2] {
				let u = union(&rects[i], &rects[j]);
				let cheap = area(&u) <= (area(&rects[i]) + area(&rects[j])) * 5 / 4;
				if overlap(&rects[i], &rects[j]) || (touch(&rects[i], &rects[j]) && cheap) {
					rects[i] = u;
					rects.remove(j);
					merged = true;
				} else {
					j += 1;
				}
			}
			i += 1;
		}
		if merged {
			continue;
		}
		if rects.len() <= MAX_RECTS {
			break;
		}
		// Merge the pair whose union adds the least area. For sorted `x`,
		// `rects[j][0] > ri` guarantees `extra >= (rects[j][0] - ri) * h_i`.
		let mut best = (0, 1, u64::MAX);
		'best: for i in 0..rects.len() {
			let ri = rects[i][0] + rects[i][2];
			let hi = u64::from(rects[i][3]);
			for j in i + 1..rects.len() {
				if rects[j][0] > ri && u64::from(rects[j][0] - ri) * hi >= best.2 {
					break;
				}
				let u = union(&rects[i], &rects[j]);
				let extra = area(&u).saturating_sub(area(&rects[i]) + area(&rects[j]));
				if extra < best.2 {
					best = (i, j, extra);
					if extra == 0 {
						break 'best;
					}
				}
			}
		}
		rects[best.0] = union(&rects[best.0], &rects[best.1]);
		rects.remove(best.1);
	}
}

/// Makes the damage of a `[w, h]` frame all of it when `rects` (pairwise
/// disjoint: [`normalize`]) cover at least [`MOST`] of it.
///
/// A frame redrawn in part starts from its old pixels, which a tile-based
/// GPU reads back in full before it draws, and its damage is cleared by a
/// draw; redrawn whole it starts from a clear that costs nothing there. From
/// that share on, drawing the little that would have been kept is the
/// cheaper of the two on any GPU.
pub fn whole_if_most(rects: &mut Vec<[u32; 4]>, [w, h]: [u32; 2]) {
	let damaged: u64 = rects
		.iter()
		.map(|r| u64::from(r[2]) * u64::from(r[3]))
		.sum();
	if damaged > 0 && damaged * MOST.1 >= u64::from(w) * u64::from(h) * MOST.0 {
		rects.clear();
		rects.push([0, 0, w, h]);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::scene::GlyphInstance;

	#[test]
	fn changed_tiles_become_merged_rects() {
		let prev = vec![0_u64; 4 * 3];
		let mut cur = prev.clone();
		for t in [1, 2, 5, 6] {
			cur[t] = 1;
		}
		cur[11] = 7;
		let mut rects = Vec::new();
		damaged_tiles(
			&prev,
			&cur,
			[4 * TILE, 3 * TILE - 10],
			&mut rects,
			&mut DamageScratch::default(),
		);
		normalize(&mut rects);
		rects.sort_unstable();
		assert_eq!(rects, vec![[TILE, 0, 2 * TILE, 2 * TILE], [3 * TILE, 2 * TILE, TILE, TILE - 10]]);
	}
	#[test]
	fn damaged_tiles_merges_vertical_runs_across_interleaved_rows() {
		// 6x5 grid with multiple disjoint runs per row:
		// row 0: [0..1], [2..4], [5..6]
		// row 1: [0..1], [2..4], [5..6] (all three extend vertically)
		// row 2: [0..2], [4..6]         (left widens at x=0; middle ends; right
		// shifts) row 3: [0..2], [4..6]         (both extend vertically)
		// row 4:         [4..6]         (left ends; right extends and clamps in
		// y)
		let (nx, ny) = (6, 5);
		let prev = vec![0_u64; nx * ny];
		let mut cur = prev.clone();
		let mark = |cur: &mut [u64], ty: usize, cols: &[usize]| {
			for &tx in cols {
				cur[ty * nx + tx] = 1;
			}
		};
		mark(&mut cur, 0, &[0, 2, 3, 5]);
		mark(&mut cur, 1, &[0, 2, 3, 5]);
		mark(&mut cur, 2, &[0, 1, 4, 5]);
		mark(&mut cur, 3, &[0, 1, 4, 5]);
		mark(&mut cur, 4, &[4, 5]);
		let mut rects = Vec::new();
		damaged_tiles(
			&prev,
			&cur,
			[nx as u32 * TILE - 12, ny as u32 * TILE - 20],
			&mut rects,
			&mut DamageScratch::default(),
		);
		rects.sort_unstable();
		assert_eq!(rects, vec![
			[0, 0, TILE, 2 * TILE],
			[0, 2 * TILE, 2 * TILE, 2 * TILE],
			[2 * TILE, 0, 2 * TILE, 2 * TILE],
			[4 * TILE, 2 * TILE, 2 * TILE - 12, 3 * TILE - 20],
			[5 * TILE, 0, TILE - 12, 2 * TILE],
		],);
	}

	#[test]
	fn normalize_checkerboard_and_scattered_rects_are_disjoint_bounded_and_covering() {
		let mut orig = Vec::new();
		// 20x24 checkerboard: 240 diagonal-touching tiles.
		for ty in 0..20_u32 {
			for tx in 0..24_u32 {
				if (tx + ty).is_multiple_of(2) {
					orig.push([tx * 16, ty * 16, 16, 16]);
				}
			}
		}
		// Plus scattered overlapping rects across the grid.
		for k in 0..25_u32 {
			orig.push([k * 13, (k * 7) % 280, 22, 19]);
		}
		assert!(orig.len() > 240);
		let mut rects = orig.clone();
		normalize(&mut rects);
		assert!(rects.len() <= MAX_RECTS, "count {} exceeds {MAX_RECTS}", rects.len());
		let overlap = |a: &[u32; 4], b: &[u32; 4]| {
			a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
		};
		for i in 0..rects.len() {
			for j in i + 1..rects.len() {
				assert!(!overlap(&rects[i], &rects[j]), "overlap: {:?} vs {:?}", rects[i], rects[j]);
			}
		}
		// Since output rects are pairwise disjoint, every original rect's area
		// must equal the sum of its intersections with the output rects.
		for o in &orig {
			let ox1 = o[0] + o[2];
			let oy1 = o[1] + o[3];
			let covered: u64 = rects
				.iter()
				.map(|r| {
					let x0 = o[0].max(r[0]);
					let y0 = o[1].max(r[1]);
					let x1 = ox1.min(r[0] + r[2]);
					let y1 = oy1.min(r[1] + r[3]);
					u64::from(x1.saturating_sub(x0)) * u64::from(y1.saturating_sub(y0))
				})
				.sum();
			assert_eq!(covered, u64::from(o[2]) * u64::from(o[3]), "uncovered rect {o:?}");
		}
	}

	#[test]
	fn damage_of_most_of_a_frame_is_the_whole_frame() {
		let frame = [4 * TILE, 4 * TILE];
		let whole = vec![[0, 0, 4 * TILE, 4 * TILE]];
		// Three of four rows: exactly the share.
		let mut rects = vec![[0, TILE, 4 * TILE, 3 * TILE]];
		whole_if_most(&mut rects, frame);
		assert_eq!(rects, whole, "three quarters");
		// Disjoint rects add up: a row short of it, then a tile more.
		let mut rects = vec![[0, 0, 4 * TILE, 2 * TILE], [0, 3 * TILE, 3 * TILE, TILE]];
		let kept = rects.clone();
		whole_if_most(&mut rects, frame);
		assert_eq!(rects, kept, "eleven tiles of sixteen stay a partial redraw");
		rects.push([3 * TILE, 3 * TILE, TILE, TILE]);
		whole_if_most(&mut rects, frame);
		assert_eq!(rects, whole, "twelve tiles of sixteen");
		// No damage is no redraw, whatever the frame.
		let mut none = Vec::new();
		whole_if_most(&mut none, frame);
		whole_if_most(&mut none, [0, 0]);
		assert!(none.is_empty());
	}

	#[test]
	fn layer_index_tracks_nested_backdrops_and_unclosed_layers() {
		let plain = Layer::new(Rect::new(0.0, 0.0, 10.0, 10.0));
		let mut glass = plain.clone();
		glass.backdrop.push(Filter::Blur(2.0));
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.pop_layer(); // An unmatched pop does not open a subtree.
		scene.push_layer(plain.clone()); // 1: contains glass at 3.
		scene.push_layer(plain.clone()); // 2: contains glass at 3.
		scene.push_layer(glass.clone()); // 3: own backdrop is not a descendant.
		scene.pop_layer(); // 4
		scene.pop_layer(); // 5
		scene.push_layer(plain.clone()); // 6: sibling glass must not leak in.
		scene.pop_layer(); // 7
		scene.pop_layer(); // 8
		scene.push_layer(plain); // 9: unclosed ancestors still see descendants.
		scene.push_layer(glass); // 10
		let mut hashes = SceneHashes::default();
		hashes.compute(&scene, &HashMap::default(), &crate::slots::Slots::default());
		for (at, end, backdrop) in
			[(1, 9, true), (2, 6, true), (3, 5, false), (6, 8, false), (9, 11, true), (10, 11, false)]
		{
			assert_eq!(hashes.end[at], end, "layer {at}");
			assert_eq!(hashes.backdrop_below[at], backdrop, "layer {at}");
		}
		hashes.compute(
			&Scene::new(stencil_color::Rgba8::TRANSPARENT),
			&HashMap::default(),
			&crate::slots::Slots::default(),
		);
		assert!(hashes.end.is_empty());
		assert!(hashes.backdrop_below.is_empty());
	}

	#[test]
	fn glyph_run_hash_sees_every_glyph() {
		use crate::scene::GlyphKey;
		let paint = Paint::Solid(Rgba::BLACK);
		// The hashes of a run (its command, its layer's content) drawn in a
		// layer at `at`.
		let hash = |glyphs: &[GlyphInstance], at: f32| {
			let mut s = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			s.push_layer(Layer::new(Rect::new(at, at, 100.0, 20.0)));
			let moved: Vec<GlyphInstance> = glyphs
				.iter()
				.map(|g| GlyphInstance { x: g.x + at, y: g.y + at, ..*g })
				.collect();
			s.glyphs(&moved, &paint);
			s.pop_layer();
			let mut h = SceneHashes::default();
			h.compute(&s, &HashMap::default(), &crate::slots::Slots::default());
			(h.cmd[1], h.layer[0])
		};
		// Every position in runs of several lengths, including a one-glyph run.
		for len in 1..=9 {
			let run: Vec<GlyphInstance> = (0..len)
				.map(|i| GlyphInstance { key: GlyphKey(i as u64 + 1), x: i as f32 * 8.0, y: 15.0 })
				.collect();
			let base = hash(&run, 0.0);
			assert_eq!(hash(&run, 40.0), base, "len {len}: a moved layer keeps its content hash");
			assert_ne!(hash(&run[..len - 1], 0.0).0, base.0, "len {len}: dropped last glyph");
			for i in 0..len {
				let mut key = run.clone();
				key[i].key = GlyphKey(99);
				let mut x = run.clone();
				x[i].x += 1.0;
				let mut y = run.clone();
				y[i].y += 1.0;
				for (what, changed) in [("key", key), ("x", x), ("y", y)] {
					let (cmd, layer) = hash(&changed, 0.0);
					assert_ne!(cmd, base.0, "len {len}: {what} of glyph {i}");
					assert_ne!(layer, base.1, "len {len}: {what} of glyph {i} in the layer");
				}
			}
		}
	}

	#[test]
	fn layer_hash_ignores_composite_params_but_sees_content() {
		let build = |x: f32, opacity: f32| {
			let mut s = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			let mut l = Layer::new(Rect::new(0.0, 0.0, 10.0, 10.0));
			l.opacity = opacity;
			s.push_layer(l);
			s.fill(Rect::new(x, 0.0, 5.0, 5.0), Radii::ZERO, &Paint::Solid(Rgba::BLACK));
			s.pop_layer();
			let mut h = SceneHashes::default();
			h.compute(&s, &HashMap::default(), &crate::slots::Slots::default());
			(h.layer[0], h.cmd[2])
		};
		let (a, a_item) = build(0.0, 1.0);
		let (b, b_item) = build(0.0, 0.5);
		let (c, _) = build(1.0, 1.0);
		assert_eq!(a, b, "opacity only affects the composite");
		assert_ne!(a_item, b_item, "but the parent's item sees it");
		assert_ne!(a, c, "content changes the raster hash");
	}
	#[test]
	fn slot_values_change_the_composite_hash_not_the_raster_hash() {
		use crate::{SlotId, SlotValue, slots::Slots};
		let id = SlotId::next();
		let mut s = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let mut l = Layer::new(Rect::new(0.0, 0.0, 10.0, 10.0));
		l.slot = Some(id);
		s.push_layer(l);
		s.fill(Rect::new(0.0, 0.0, 5.0, 5.0), Radii::ZERO, &Paint::Solid(Rgba::BLACK));
		s.pop_layer();
		let hashes = |slots: &Slots| {
			let mut h = SceneHashes::default();
			h.compute(&s, &HashMap::default(), slots);
			(h.layer[0], h.cmd[2])
		};
		let mut slots = Slots::default();
		slots.set(id, SlotValue { opacity: Some(0.5), transform: None });
		let (a, a_item) = hashes(&slots);
		slots.set(id, SlotValue { opacity: Some(0.25), transform: None });
		let (b, b_item) = hashes(&slots);
		assert_eq!(a, b, "a slot only affects the composite");
		assert_ne!(a_item, b_item, "but the parent's item sees it");
		slots.set(id, SlotValue {
			opacity:   None,
			transform: Some(stencil_math::Mat4::from_translation(stencil_math::Vec3::new(
				5.0, 0.0, 0.0,
			))),
		});
		let (c, c_item) = hashes(&slots);
		assert_eq!(a, c);
		assert_ne!(b_item, c_item, "and its transform");
		slots.remove(id);
		let (_, d_item) = hashes(&slots);
		assert_ne!(c_item, d_item, "a removed slot composites the layer's own values");
	}

	#[test]
	fn rebased_affine_and_plain_composite_hashes_match_the_full_feed() {
		let mut layer = Layer::new(Rect::new(1.25, 2.5, 23.0, 7.0));
		let images = HashMap::default();
		let mut last = None;
		let parent = Origin { at: Vec2::new(1.0, 0.5), snap: SNAP };
		let mut matrix = Mat4::IDENTITY;
		for skew in [0.0, 0.0, -0.0, 0.5, 0.5] {
			matrix.x_axis.y = skew;
			let mut expected = matrix;
			expected.w_axis = Vec4::new(0.25, 2.0 + skew * 1.25, 0.0, 1.0);
			let mut h = hasher();
			for value in expected.to_cols_array() {
				h.write_u32(value.to_bits());
			}
			assert_eq!(placement(&layer, &matrix, parent, &mut last), h.finish());
		}
		for opacity in [1.0, 0.5] {
			assert_eq!(
				composite_with_opacity(&layer, opacity, &images),
				composite_hash(&layer, opacity, &images)
			);
		}
		layer.backdrop.push(Filter::Blur(1.0));
		assert_eq!(composite_params(&layer, &images), composite_hash(&layer, 1.0, &images));
	}

	#[test]
	fn cached_nested_layers_match_a_fresh_hash_after_a_static_scene_changes() {
		let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
		let mut chunk = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let mut glass = Layer::new(rect);
		glass.backdrop.push(Filter::Blur(1.0));
		chunk.push_layer(glass);
		chunk.fill(rect, Radii::ZERO, &Paint::Solid(Rgba::WHITE));
		chunk.pop_layer();
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.push_layer(Layer::new(rect));
		scene.append_cached(&std::sync::Arc::new(chunk));
		scene.pop_layer();
		let mut hashes = hashes_of(&scene);
		for changed in [false, true] {
			if changed {
				scene.clear(stencil_color::Rgba8::TRANSPARENT);
				scene.fill(rect, Radii::ZERO, &Paint::Solid(Rgba::BLACK));
			}
			hashes.compute(&scene, &HashMap::default(), &crate::slots::Slots::default());
			let fresh = hashes_of(&scene);
			assert_eq!(hashes.cmd, fresh.cmd);
			assert_eq!(hashes.layer, fresh.layer);
			assert_eq!(hashes.end, fresh.end);
			assert_eq!(hashes.backdrop_below, fresh.backdrop_below);
			assert_eq!(hashes.vibrant_below, fresh.vibrant_below);
			assert_eq!(hashes.backdrops, fresh.backdrops);
		}
	}

	/// What a second pass over an unchanged scene keeps is what a first pass
	/// computes, and a changed scene is not taken for an unchanged one.
	#[test]
	fn a_scene_hashed_again_matches_a_first_computation() {
		use crate::{
			SlotId, SlotValue,
			scene::{GlyphKey, Sampling},
			slots::Slots,
		};
		let all = |hashes: &SceneHashes| {
			(
				hashes.cmd.clone(),
				hashes.layer.clone(),
				hashes.end.clone(),
				hashes.backdrop_below.clone(),
			)
		};
		let first = |scene: &Scene, slots: &Slots| {
			let mut hashes = SceneHashes::default();
			hashes.compute(scene, &HashMap::default(), slots);
			all(&hashes)
		};
		let id = SlotId::next();
		let paint = Paint::Solid(Rgba::BLACK);
		let at = Rect::new(4.0, 6.0, 10.0, 10.0);
		let run = [GlyphInstance { key: GlyphKey(1), x: 5.0, y: 9.0 }];
		let mut chunk = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		chunk.glyphs(&run, &paint);
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.fill(at, Radii::ZERO, &paint);
		let mut layer = Layer::new(at);
		layer.slot = Some(id);
		scene.push_layer(layer);
		scene.image(at, Radii::ZERO, ImageId(1), 1.0, Sampling::Linear);
		scene.fill(at, Radii::all(2.0), &paint);
		scene.append_cached(&std::sync::Arc::new(chunk));
		scene.pop_layer();
		scene.glyphs(&run, &paint);
		let mut slots = Slots::default();
		let mut hashes = SceneHashes::default();
		hashes.compute(&scene, &HashMap::default(), &slots);
		slots.set(id, SlotValue { opacity: Some(0.5), transform: None });
		hashes.compute(&scene, &HashMap::default(), &slots);
		assert_eq!(all(&hashes), first(&scene, &slots), "unchanged, under a new slot value");
		slots.remove(id);
		hashes.compute(&scene, &HashMap::default(), &slots);
		assert_eq!(all(&hashes), first(&scene, &slots), "unchanged, after removing the slot value");
		scene.extend_glyphs(&run, &paint);
		hashes.compute(&scene, &HashMap::default(), &slots);
		assert_eq!(all(&hashes), first(&scene, &slots), "a run joined in place: as many commands");
		scene.clear(stencil_color::Rgba8::TRANSPARENT);
		for x in (0..7_u8).map(f32::from) {
			scene.fill(Rect::new(x, 0.0, 3.0, 3.0), Radii::ZERO, &paint);
		}
		hashes.compute(&scene, &HashMap::default(), &slots);
		assert_eq!(all(&hashes), first(&scene, &slots), "cleared, refilled with as many commands");
	}

	/// Translating within a tile can move a later glyph across the rounding
	/// boundary without moving the first one. The spliced and inline ink must
	/// still damage the same tile, including on fractional grids and ties.
	#[test]
	fn translated_run_damages_the_tile_when_only_an_inner_glyph_crosses_a_step() {
		use crate::scene::GlyphKey;
		let paint = Paint::Solid(Rgba::BLACK);
		let run = [
			GlyphInstance { key: GlyphKey(1), x: 8.0, y: 7.0 },
			GlyphInstance { key: GlyphKey(2), x: 16.0 + STEP * 0.375, y: 7.0 },
			GlyphInstance { key: GlyphKey(3), x: 21.0 + 1.0 / 3.0, y: 7.0 },
		];
		let mut chunk = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		chunk.glyphs(&run, &paint);
		let chunk = std::sync::Arc::new(chunk);
		let tile = |x, spliced| {
			let mut s = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			let rect = Rect::new(x, 0.0, 40.0, 20.0);
			s.push_layer(Layer::new(rect));
			if spliced {
				s.append_cached(&chunk);
			} else {
				s.glyphs(&run, &paint);
			}
			s.pop_layer();
			let mut tiles = Vec::new();
			tile_hashes(&[(rect, hashes_of(&s).cmd[1])], Vec2::ZERO, 1.0, [TILE, TILE], 0, &mut tiles);
			tiles[0]
		};
		for x in [0.0, -STEP / 4.0, STEP / 2.0, -1.0 / 3.0, 9.0, 15.001] {
			assert_eq!(tile(x, true), tile(x, false), "layer origin {x}");
		}
		assert_ne!(tile(0.0, true), tile(-STEP / 4.0, true));
	}

	/// A nested splice can close a clip supplied by its parent and leave a
	/// backdrop layer for another segment to finish, including after a move.
	#[test]
	fn clips_and_backdrop_layers_cross_nested_splices() {
		let rect = Rect::new(4.5, 6.25, 30.0, 20.0);
		let paint = Paint::Solid(Rgba::BLACK);
		let begin = |s: &mut Scene| {
			s.push_layer(Layer::new(rect));
			s.push_clip(rect, Radii::ZERO);
		};
		let bridge = |s: &mut Scene| {
			s.fill(rect, Radii::ZERO, &paint);
			s.pop_clip();
			let mut glass = Layer::new(rect);
			glass.backdrop.push(Filter::Blur(3.0));
			s.push_layer(glass);
		};
		let end = |s: &mut Scene| {
			s.fill(rect, Radii::all(2.0), &paint);
			s.pop_layer();
			s.pop_layer();
		};
		let mut direct = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		begin(&mut direct);
		bridge(&mut direct);
		end(&mut direct);

		let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		bridge(&mut inner);
		let mut outer = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		begin(&mut outer);
		outer.append_cached(&std::sync::Arc::new(inner));
		let mut suffix = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		suffix.append_cached(&std::sync::Arc::new(outer));
		end(&mut suffix);
		let mut composed = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		composed.append(&mut suffix);

		let a = hashes_of(&direct);
		let b = hashes_of(&composed);
		assert_eq!(a.cmd, b.cmd);
		assert_eq!(a.layer, b.layer);
		assert_eq!(a.end, b.end);
		assert_eq!(a.backdrop_below, b.backdrop_below);
	}

	#[test]
	fn appended_hashes_preserve_layer_origins_and_glyph_range_edits() {
		use crate::scene::GlyphKey;

		let paint = Paint::Solid(Rgba::BLACK);
		let rect = Rect::new(4.25, 6.5, 20.0, 12.0);
		let glyph = GlyphInstance { key: GlyphKey(1), x: 11.0, y: 14.0 };
		let mut chunk = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		chunk.fill(rect, Radii::ZERO, &paint);
		chunk.push_layer(Layer::new(rect));
		chunk.fill(rect, Radii::ZERO, &paint);
		chunk.pop_layer();
		chunk.glyphs(&[glyph], &paint);
		let cached = std::sync::Arc::new(chunk.clone());
		let mut ink = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		ink.fill(rect, Radii::ZERO, &paint);
		ink.glyphs(&[glyph], &paint);
		let cached_ink = std::sync::Arc::new(ink.clone());

		for under_layer in [true, false, true] {
			let joined = |shared: bool| {
				let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
				if under_layer {
					scene.push_layer(Layer::new(Rect::new(1.0, 2.0, 50.0, 40.0)));
				}
				scene.glyphs(&[glyph], &paint);
				if shared {
					scene.append_cached(&cached_ink);
					scene.append_cached(&cached);
				} else {
					scene.append(&mut ink.clone());
					scene.append(&mut chunk.clone());
				}
				scene.extend_glyphs(&[glyph], &paint);
				if under_layer {
					scene.pop_layer();
				}
				hashes_of(&scene)
			};
			let reused = joined(true);
			let direct = joined(false);
			assert_eq!(reused.cmd, direct.cmd);
			assert_eq!(reused.layer, direct.layer);
		}
	}

	#[test]
	fn mixed_payloads_keep_their_hashes_after_cached_and_moving_appends() {
		let draw = |direct: &mut Scene, other: &mut Scene, k: f32| {
			let rect = Rect::new(k, k, 12.0, 8.0);
			let radii = Radii { tl: Vec2::new(k, 2.0), ..Radii::ZERO };
			let paint = Paint::Gradient(crate::Gradient::new(
				GradientGeometry::Linear { start: Vec2::ZERO, end: Vec2::splat(k) },
				[Stop { offset: k, color: Rgba::WHITE }],
			));
			// Stroke keys are interned per path. Both recordings use the same
			// input.
			let path = crate::PathBuilder::from_rect(rect).unwrap();
			let m = stencil_math::Affine2::IDENTITY;
			let style = crate::StrokeStyle { width: k, ..Default::default() };
			for s in [direct, other] {
				s.push_path_clip(&path, crate::FillRule::EvenOdd, m);
				s.stroke_path(&path, &style, m, &paint);
				s.fill(rect, radii, &paint);
				s.border(rect, radii, Insets::splat(k), [Rgba::WHITE; 4], [crate::LineStyle::Solid; 4]);
				s.shadow(rect, radii, &Shadow {
					offset: Vec2::ZERO,
					blur:   k,
					spread: k,
					color:  Rgba::BLACK,
					inset:  false,
				});
				s.stroke(
					&[Vec2::ZERO, Vec2::splat(k)],
					k,
					&paint,
					Some(Dash { pattern: vec![k, k], offset: k }),
					true,
				);
				s.pop_clip();
			}
		};
		let mut direct = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let mut joined = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let mut chunk = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		draw(&mut direct, &mut joined, 1.0);
		draw(&mut direct, &mut chunk, 2.0);
		joined.append_cached(&std::sync::Arc::new(std::mem::replace(
			&mut chunk,
			crate::Scene::new(stencil_color::Rgba8::TRANSPARENT),
		)));
		draw(&mut direct, &mut chunk, 3.0);
		joined.append(&mut chunk);
		assert_eq!(hashes_of(&joined).cmd, hashes_of(&direct).cmd);
	}

	/// The hashes of `scene`, which draws no uploaded image and names no
	/// slot with a value.
	fn hashes_of(scene: &Scene) -> SceneHashes {
		let mut hashes = SceneHashes::default();
		hashes.compute(scene, &HashMap::default(), &crate::slots::Slots::default());
		hashes
	}

	/// Tag of the coordinates of [`layered`] that no test moves.
	const FIXED: usize = usize::MAX;

	/// A layer at `at` holding one of each kind of geometry hashed from an
	/// anchor, and a nested layer, on the thirds of a px a 3x device grid
	/// has. Every coordinate is a sum and every size a difference of edges,
	/// as a painter leaves them. The left edge tagged `which` (the fill's
	/// right edge for 6) lies `by` px further right.
	fn layered(at: Vec2, which: Option<usize>, by: f32) -> Scene {
		use crate::scene::{GlyphKey, Sampling};
		let x = |thirds: u16, tag: usize| {
			let moved = if Some(tag) == which { by } else { 0.0 };
			at[0] + (f32::from(thirds) / 3.0 + moved)
		};
		let y = |thirds: u16| at[1] + f32::from(thirds) / 3.0;
		let rect = |l: f32, t: f32, r: f32, b: f32| Rect::new(l, t, r - l, b - t);
		let paint = Paint::Solid(Rgba::BLACK);
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let mut layer = Layer::new(rect(at[0], at[1], x(270, FIXED), y(120)));
		layer.clip = Some((rect(x(1, 0), y(1), x(200, FIXED), y(100)), Radii::ZERO));
		scene.push_layer(layer);
		scene.fill(rect(x(4, 1), y(5), x(40, 6), y(20)), Radii::all(2.0), &paint);
		scene.push_clip(rect(x(2, 2), y(2), x(80, FIXED), y(50)), Radii::ZERO);
		let run = [GlyphInstance { key: GlyphKey(7), x: x(10, 3), y: y(31) }, GlyphInstance {
			key: GlyphKey(8),
			x:   x(35, FIXED),
			y:   y(31),
		}];
		scene.glyphs(&run, &paint);
		scene.stroke(
			&[Vec2::new(x(7, 4), y(8)), Vec2::new(x(50, FIXED), y(44))],
			1.0,
			&paint,
			None,
			false,
		);
		let image = rect(x(61, FIXED), y(7), x(91, FIXED), y(37));
		scene.image(image, Radii::ZERO, ImageId(1), 1.0, Sampling::Linear);
		scene.pop_clip();
		scene.push_layer(Layer::new(rect(x(100, 5), y(10), x(160, FIXED), y(40))));
		scene.fill(rect(x(101, FIXED), y(11), x(130, FIXED), y(30)), Radii::ZERO, &paint);
		scene.pop_layer();
		scene.pop_layer();
		scene
	}

	#[test]
	fn a_layer_moved_off_the_binary_grid_keeps_its_content_hashes() {
		let home = hashes_of(&layered(Vec2::splat(0.0), None, 0.0));
		for at in [[1234.3, 987.1], [57.7, 2000.9], [-311.3, 0.1]] {
			let moved = hashes_of(&layered(Vec2::from(at), None, 0.0));
			assert_eq!(moved.layer[0], home.layer[0], "{at:?}: the layer's content");
			assert_eq!(moved.layer[7], home.layer[7], "{at:?}: the nested layer's content");
			assert_eq!(moved.cmd[1..10], home.cmd[1..10], "{at:?}: every command inside");
			assert_ne!(moved.cmd[10], home.cmd[10], "{at:?}: where the layer lies on its canvas");
		}
	}

	#[test]
	fn a_change_past_the_step_changes_the_hash_and_one_within_it_does_not() {
		let content = |which: Option<usize>, by: f32| {
			let hashes = hashes_of(&layered(Vec2::new(1234.3, 987.1), which, by));
			(hashes.layer[0], hashes.cmd[1..10].to_vec())
		};
		let base = content(None, 0.0);
		for which in 0..7 {
			let far = content(Some(which), 2.0 * STEP);
			assert_ne!(far.0, base.0, "geometry {which} moved by two steps");
			let near = content(Some(which), STEP / 16.0);
			assert_eq!(near, base, "geometry {which} moved by a sixteenth of a step");
		}
	}

	#[test]
	fn positions_on_the_canvas_are_hashed_exactly() {
		use crate::scene::GlyphKey;
		let paint = Paint::Solid(Rgba::BLACK);
		// A fill, a glyph run and a layer with a fill, all starting at `x`.
		let top = |x: f32| {
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			scene.fill(Rect::new(x, 3.0, 5.0, 5.0), Radii::ZERO, &paint);
			scene.glyphs(&[GlyphInstance { key: GlyphKey(1), x, y: 9.0 }], &paint);
			scene.push_layer(Layer::new(Rect::new(x, 20.0, 8.0, 8.0)));
			scene.fill(Rect::new(x + 1.0, 21.0, 5.0, 5.0), Radii::ZERO, &paint);
			scene.pop_layer();
			let hashes = hashes_of(&scene);
			(hashes.cmd[0], hashes.cmd[1], hashes.layer[2], hashes.cmd[4])
		};
		let (fill, run, content, placed) = top(100.0);
		let (fill_hair, run_hair, content_hair, placed_hair) = top(100.0 + STEP / 16.0);
		assert_ne!(fill, fill_hair, "a top-level fill a hair further");
		assert_ne!(run, run_hair, "a top-level glyph run a hair further");
		assert_ne!(placed, placed_hair, "a top-level layer a hair further");
		assert_eq!(content, content_hair, "whose content moved with it");
	}

	#[test]
	fn a_layer_hash_follows_what_the_fragments_inside_it_show() {
		use std::sync::Arc;

		use crate::scene::Fragment;
		let fragment = || {
			let (id, scene) = (FragmentId::next(), Scene::new(stencil_color::Rgba8::TRANSPARENT));
			Arc::new(Fragment { id, version: 1, size: Size::new(8.0, 8.0), origin: Vec2::ZERO, scene })
		};
		let (inside, nested, outside) = (fragment(), fragment(), fragment());
		let at = Rect::new(0.0, 0.0, 8.0, 8.0);
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.push_layer(Layer::new(at)); // 0
		scene.fragment(at, &inside);
		scene.push_layer(Layer::new(at)); // 2
		scene.fragment(at, &nested);
		scene.pop_layer();
		scene.pop_layer();
		scene.fragment(at, &outside);
		scene.push_layer(Layer::new(at)); // 7: no reference inside.
		scene.fill(at, Radii::ZERO, &Paint::Solid(Rgba::BLACK));
		scene.pop_layer();
		let mut hashes = hashes_of(&scene);
		// The hashes of layers 0, 2 and 7 when `newer` shows something new.
		let showing = |hashes: &SceneHashes, newer: Option<FragmentId>| {
			[0, 2, 7].map(|at| hashes.layer_showing(&scene, at, |id| u64::from(Some(id) == newer)))
		};
		let rest = showing(&hashes, None);
		assert_eq!(rest[2], hashes.layer[7], "without a reference inside: the layer hash");
		let direct = showing(&hashes, Some(inside.id));
		assert_ne!(direct[0], rest[0], "a reference directly inside");
		assert_eq!(direct[1..], rest[1..], "is outside the nested layer");
		let deep = showing(&hashes, Some(nested.id));
		assert_ne!(deep[0], rest[0], "a reference in a nested layer changes the outer one");
		assert_ne!(deep[1], rest[1], "and the nested one");
		assert_eq!(deep[2], rest[2]);
		assert_eq!(showing(&hashes, Some(outside.id)), rest, "a reference outside every layer");
		hashes.compute(&scene, &HashMap::default(), &crate::slots::Slots::default());
		assert_eq!(showing(&hashes, Some(nested.id)), deep, "hashed again unchanged");
		// Its reference lies where the first scene had none.
		let mut other = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		other.push_layer(Layer::new(at));
		other.fill(at, Radii::ZERO, &Paint::Solid(Rgba::BLACK));
		other.fragment(at, &inside);
		other.pop_layer();
		hashes.compute(&other, &HashMap::default(), &crate::slots::Slots::default());
		assert_ne!(
			hashes.layer_showing(&other, 0, |_| 1),
			hashes.layer_showing(&other, 0, |_| 2),
			"another scene's references replace the last one's"
		);
	}

	#[test]
	fn sparse_top_level_slot_update_matches_fresh_hash_and_handles_nested_or_image_changes() {
		use crate::{SlotId, SlotValue, scene::Sampling, slots::Slots};
		let s1 = SlotId::next();
		let s2 = SlotId::next();
		let paint = Paint::Solid(Rgba::BLACK);
		let rect = Rect::new(8.0, 12.0, 40.0, 24.0);
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		scene.fill(rect, Radii::ZERO, &paint);
		for &(slot, x) in &[(s1, 0.0_f32), (s2, 50.0_f32)] {
			let mut layer = Layer::new(Rect::new(x, 0.0, 40.0, 24.0));
			layer.slot = Some(slot);
			scene.push_layer(layer);
			scene.fill(Rect::new(x + 2.0, 2.0, 10.0, 10.0), Radii::ZERO, &paint);
			scene.pop_layer();
		}
		scene.image(rect, Radii::ZERO, ImageId(9), 1.0, Sampling::Linear);

		let mut slots = Slots::default();
		let images = HashMap::default();
		let mut hashes = SceneHashes::default();
		hashes.compute(&scene, &images, &slots);
		assert!(hashes.all_slots_top);
		assert_eq!(hashes.top_slots.len(), 2);

		// Mutate only s1: sparse top-level slot path must match a fresh
		// computation.
		slots.set(s1, SlotValue { opacity: Some(0.4), transform: None });
		hashes.compute(&scene, &images, &slots);
		let mut fresh = SceneHashes::default();
		fresh.compute(&scene, &images, &slots);
		assert_eq!(hashes.cmd, fresh.cmd);
		assert_eq!(hashes.layer, fresh.layer);

		// Mutate s2 transform and remove s1.
		slots.remove(s1);
		slots.set(s2, SlotValue {
			opacity:   Some(0.75),
			transform: Some(Mat4::from_translation(Vec3::new(12.0, -4.0, 0.0))),
		});
		hashes.compute(&scene, &images, &slots);
		let mut fresh = SceneHashes::default();
		fresh.compute(&scene, &images, &slots);
		assert_eq!(hashes.cmd, fresh.cmd);
		assert_eq!(hashes.layer, fresh.layer);

		// Nested slotted layer disables top-level-only fast path and stays exact.
		let nested_slot = SlotId::next();
		let mut nested = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		nested.push_layer(Layer::new(rect));
		let mut inner = Layer::new(rect);
		inner.slot = Some(nested_slot);
		nested.push_layer(inner);
		nested.fill(rect, Radii::ZERO, &paint);
		nested.pop_layer();
		nested.pop_layer();
		hashes.compute(&nested, &images, &slots);
		assert!(!hashes.all_slots_top);
		slots.set(nested_slot, SlotValue { opacity: Some(0.25), transform: None });
		hashes.compute(&nested, &images, &slots);
		let mut fresh = SceneHashes::default();
		fresh.compute(&nested, &images, &slots);
		assert_eq!(hashes.cmd, fresh.cmd);
		assert_eq!(hashes.layer, fresh.layer);
	}

	#[test]
	fn tile_hashes_dirty_matches_full_tile_hashes() {
		let size = [4 * TILE + 20, 3 * TILE + 15];
		let origin = Vec2::new(5.0, 3.0);
		let scale = 1.0;
		let mut items = vec![
			(Rect::new(10.0, 10.0, 30.0, 30.0), 11_u64),
			(Rect::new(120.0, 120.0, 40.0, 40.0), 22_u64),
			(Rect::new(390.0, 260.0, 25.0, 25.0), 33_u64),
			(Rect::new(20.0, 20.0, 300.0, 200.0), 44_u64),
		];
		let mut prev = Vec::new();
		tile_hashes(&items, origin, scale, size, 0, &mut prev);

		// Change one item's hash in-place (single dirty tile).
		items[0].1 = 111;
		let mut dirty_out = Vec::new();
		assert!(tile_hashes_dirty(
			&items,
			&[items[0].0],
			origin,
			scale,
			size,
			0,
			&prev,
			&mut dirty_out,
		));
		let mut full_out = Vec::new();
		tile_hashes(&items, origin, scale, size, 0, &mut full_out);
		assert_eq!(dirty_out, full_out, "single dirty tile matches full tile_hashes");

		// Move an item across tiles (both old and new rects dirty) + opposite
		// corner change.
		let prev = full_out.clone();
		let old_rect = items[1].0;
		items[1].0 = old_rect + Vec2::new(140.0, -90.0);
		items[1].1 = 222;
		items[2].1 = 333;
		assert!(tile_hashes_dirty(
			&items,
			&[old_rect, items[1].0, items[2].0],
			origin,
			scale,
			size,
			0,
			&prev,
			&mut dirty_out,
		));
		tile_hashes(&items, origin, scale, size, 0, &mut full_out);
		assert_eq!(dirty_out, full_out, "multi-tile move + corner matches full tile_hashes");

		// Out-of-bounds dirty rect reports no tiles touched.
		assert!(!tile_hashes_dirty(
			&items,
			&[Rect::new(5000.0, 5000.0, 10.0, 10.0)],
			origin,
			scale,
			size,
			0,
			&full_out,
			&mut dirty_out,
		));
	}
}
