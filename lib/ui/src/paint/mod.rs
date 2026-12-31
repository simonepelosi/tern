//! Painting: turns the laid-out tree into a [`gfx::Scene`].
//!
//! Follows CSS painting order (stacking contexts from positioned z-index,
//! opacity < 1, transforms, filters, backdrop filters, masks, blend modes and
//! `will-change`), emits backgrounds, borders, shadows, text, app-drawn
//! [`crate::Painted`] content and replaced content (inline SVG subtrees through
//! [`svg`]), and wraps effect groups in
//! [`gfx::Layer`]s; the renderer reuses each layer's raster across frames
//! while its content is unchanged. Repaints are driven by
//! [`crate::Dirty::PAINT`]. The same property trees drive
//! [`Document::rect`](crate::Document::rect) (`getBoundingClientRect`) and
//! [`Document::hit_test`](crate::Document::hit_test).
//!
//! Content and geometry changes carry [`crate::Dirty::CONTENT`] until paint
//! consumes them, even after layout clears its own flags. Composite-only
//! changes preserve local ink bounds but invalidate ancestor content.
//!
//! Work per build follows what changed: the flagged nodes are listed as
//! they are flagged; what painting reads of each computed style is derived
//! once per style (`look`); and the paint order is walked again only where
//! the DOM or a flagged node's decisions changed, while resizing, moving and
//! scrolling replay its geometry (see `Order`); boxes a scroller holds wholly
//! out of view are not placed again until they may show, so scrolling costs
//! what shows rather than all a scroller holds. Fragment recordings copy
//! unchanged canvas-less subsequences without visiting their boxes. Boxes
//! that paint nothing of their own cost a lookup, and boxes, inline
//! fragments and glyph runs wholly outside their layer's clips are culled
//! (see `emit`).
//!
//! Layer policy: a stacking context gets a layer when it has opacity < 1, a
//! non-translation transform (translations fold into coordinates), a
//! filter, backdrop filter, mask, blend mode, or `will-change:
//! transform/opacity`. A decoration-only opaque exclude mask can draw as a
//! single analytic rim. `isolation: isolate` has a stacking context even
//! without a layer; it needs a transparent layer only when its paint group
//! contains a blend. `will-change` of a transform keeps the translation in
//! the layer's transform, so moving it recomposites its raster. Transformed
//! layers are rasterized at their screen scale and translation once those
//! settle (see `Emitter::raster`). Opacity alone
//! over a single primitive needs no layer: a box whose only effect is opacity <
//! 1 and that paints nothing but its background color, with nothing painting
//! inside it, fades that color instead, which composites identically (see
//! `order::folds`). Its opacity changes then repaint its parent's content
//! rather than recompositing a layer; adding content or an effect gives it a
//! layer again.
//!
//! Fragment roots ([`Recording::Fragment`]) paint their subtree into a
//! retained [`gfx::Fragment`] recorded again only when something inside
//! changed, short of what nested roots record alone (see `emit`); the paint
//! order makes each one a stacking context in
//! its own border-box space (like spatial CSS filters), so its part of the
//! order is its layer's. Moving a root therefore replays one transform, not its
//! subtree's geometry, and keeps its recording; boxes inside it that move
//! without a repaint (sticky ones against a scrollport outside) make it
//! stale. A windowed root ([`Recording::Windowed`]) records
//! only the part of its ink near what shows, for content far taller than
//! its pane; a change whose ink lies outside that recorded window leaves the
//! recording, and those around it, as they are, and the window records it
//! when it moves there.

mod background;
mod convert;
pub(crate) mod emit;
#[cfg(native)]
mod film;
pub(crate) mod filters;
pub(crate) mod functions;
pub(crate) mod geometry;
mod hit;
mod look;
mod masks;
pub(crate) mod native_view;
mod order;
mod promote;
pub(crate) mod retained;
pub(crate) mod scrollbar;
pub(crate) mod svg;
pub(crate) mod text;
mod url_image;
pub(crate) mod vibrancy;
mod zoom_raster;
use std::{
	cell::{Cell, OnceCell, Ref, RefCell},
	rc::Rc,
	sync::Arc,
};

use stencil_color::{Rgba, Rgba8};
use stencil_hash::{HashMap, HashSet};
use stencil_math::Vec2;

pub use self::{
	background::stops as gradient_stops,
	convert::radii,
	geometry::{to_parent, to_viewport},
	hit::{Hits, hits},
	masks::MaskCache,
	url_image::{ImageLimits, UrlLoader, UrlResource, decode_image_url},
};
pub(crate) use self::{
	convert::accent,
	geometry::{contains_rounded, has_transform, map_rect, to_parent_content},
	hit::{
		client_rect, hit_below, hit_ink_covers_subtree, hit_painted, hit_test, hover_bounds,
		layout_client_rect, map_hover_bounds, overflow_clip, shows_moves, takes_pointer, to_local,
	},
};
use crate::{
	ComputedStyle, Dirty, Document, ImageKey, NodeId, css::Property, gfx, retention::Recording,
	text as txt,
};

/// Rounded corners of the window the document fills, which the document
/// draws itself ([`Document::set_window_corners`]): a window whose system
/// frame is the app's own (Linux client-side decorations).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowCorners {
	/// Corner radius in CSS px.
	pub radius: f32,
	/// What fills the rounded viewport under the document: the color the
	/// window would otherwise be cleared to, since the corners outside it
	/// must stay transparent.
	pub fill:   Rgba,
}

impl WindowCorners {
	/// The rounded viewport of a `width` × `height` document.
	pub fn shape(self, size: gfx::Size) -> (gfx::Rect, gfx::Radii) {
		let rect = gfx::Rect::from_origin_size(gfx::Vec2::ZERO, size);
		(rect, gfx::Radii::all(self.radius).clamped(&rect))
	}
}

impl Document {
	/// Rounds the viewport's corners (`None`: square, the default): every
	/// scene then starts with the rounded viewport filled with
	/// [`WindowCorners::fill`] and clips everything to it (extensions drawing
	/// over the whole frame, like screen transitions, clip to
	/// [`Document::window_corners`] themselves), so the renderer clears the
	/// corners outside it to transparent. Screenshots ([`crate::screenshot`])
	/// keep their own framing: the corners come out in the page's canvas
	/// color. Takes effect with the next [`Document::scene`].
	pub fn set_window_corners(&mut self, corners: Option<WindowCorners>) {
		let corners = corners.filter(|c| c.radius > 0.0);
		if self.paint.corners != corners {
			self.paint.corners = corners;
			self.paint.dirty = true;
		}
	}

	/// The rounded viewport [`Document::set_window_corners`] set.
	pub const fn window_corners(&self) -> Option<WindowCorners> {
		self.paint.corners
	}
}

/// What an extension paints over an IFC root's inline content with
/// ([`crate::ElementExtension::paint_inline`]), in the scene's current
/// space.
pub struct InlinePaintCx<'a> {
	/// Display list to append to.
	pub scene:        &'a mut gfx::Scene,
	/// Fonts, for glyph keys.
	pub fonts:        &'a mut txt::FontSystem,
	/// The document.
	pub doc:          &'a Document,
	/// The IFC root.
	pub root:         NodeId,
	/// Its border-box top-left in scene coordinates, its scroll applied:
	/// where its paragraphs' holder coordinates start.
	pub origin:       gfx::Vec2,
	/// Texels per CSS px of the current layer's raster.
	pub scale:        f32,
	/// Raster translation of the current layer (texel fractions): local `x`
	/// lands on texel `x·scale + offset`.
	pub offset:       gfx::Vec2,
	/// Document time in ms.
	pub now:          f64,
	/// The subtree a capture restricts inline paint to.
	pub capture_root: Option<NodeId>,
}

impl InlinePaintCx<'_> {
	/// Snaps scene `y` to the current raster's texel grid, as glyph
	/// baselines are.
	pub fn snap_y(&self, y: f32) -> f32 {
		((y * self.scale + self.offset[1]).round() - self.offset[1]) / self.scale
	}
}

/// What [`crate::Painted`] content draws with.
///
/// Coordinates are the scene's current space
/// (the node's transform, clip and layer are already applied): draw relative
/// to [`PaintCx::content`] / [`PaintCx::origin`], never assuming 0,0.
pub struct PaintCx<'a> {
	/// Display list to append to.
	pub scene:         &'a mut gfx::Scene,
	/// The node being painted.
	pub node:          NodeId,
	/// Border-box top-left in scene coordinates.
	pub origin:        gfx::Vec2,
	/// The content box in scene coordinates.
	pub content:       geometry::PxRect<geometry::LocalPx>,
	/// Resolved by the paint order, in this recording's local coordinates.
	geometry:          &'a geometry::BoxGeom,
	/// The node's computed style (for `color`, `stroke`, `stroke-width`, …).
	pub style:         &'a ComputedStyle,
	/// Texels per CSS px of the current raster (device pixels at the root).
	pub scale:         f32,
	/// Fractional texel offset of this raster: `x * scale + raster_offset.x`
	/// lands on its texel grid.
	pub raster_offset: gfx::Vec2,
	/// Document time in ms (for painters that animate).
	pub now:           f64,
	/// The document, for image lookups and reading other nodes.
	pub doc:           &'a Document,
	/// Fonts (for painters that shape text).
	pub fonts:         &'a mut txt::FontSystem,
	gpu:               &'a gfx::Gpu,
	renderer:          &'a mut gfx::Renderer,
	masks:             &'a mut MaskCache,
	/// Sub-scenes recorded by [`Self::retained`].
	retained:          &'a mut retained::Cache,
	frame:             u64,
	animate:           &'a Cell<bool>,
	/// The earliest document time this paint asked to repaint at.
	wake:              &'a Cell<Option<f64>>,
	/// Bounds of the clips around the node in its space (`None`: unclipped).
	view:              Option<gfx::Rect>,
	/// Inputs a painter read that affect whether its list can be kept.
	list:              Option<&'a ListPaint>,
	/// The snapping origin [`Self::content`] was snapped from.
	snap:              stencil_math::Vec2,
}

#[derive(Default)]
struct ListPaint {
	/// The painter's output may depend on the exact clip view.
	view:  Cell<bool>,
	/// An image came from a cache that requires the painter to touch it, or
	/// there is no uploaded handle yet to track by version.
	image: Cell<bool>,
}

/// Environmental inputs baked into a replayable paint stream. Node content,
/// painter versions and sampled resource versions are tracked separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PaintEnvKey {
	density:  u32,
	device:   u32,
	offset:   [u32; 2],
	snap:     [u32; 2],
	viewport: [u32; 2],
	fonts:    u64,
	ink:      Option<gfx::Vibrancy>,
	/// `prefers-color-scheme`: light-dark() and scheme-dependent system
	/// colors resolve differently, so a replay recorded under the other
	/// scheme is stale.
	dark:     bool,
	/// Reduce Transparency swaps glass and translucent fills for opaque ones.
	opaque:   bool,
}

impl PaintEnvKey {
	fn new(
		doc: &Document,
		density: f32,
		offset: Vec2,
		snap: Vec2,
		fonts: u64,
		ink: Option<gfx::Vibrancy>,
	) -> Self {
		Self {
			density: density.to_bits(),
			device: doc.scale.to_bits(),
			offset: offset.to_array().map(f32::to_bits),
			// Integral device translations don't change the snapping phase.
			snap: (snap * doc.scale)
				.rem_euclid(Vec2::splat(1.0))
				.to_array()
				.map(f32::to_bits),
			viewport: [doc.viewport.w.to_bits(), doc.viewport.h.to_bits()],
			fonts,
			ink,
			dark: matches!(doc.color_scheme, crate::css::Scheme::Dark),
			opaque: doc.reduces_transparency(),
		}
	}
}

impl PaintCx<'_> {
	/// The node's `border-radius` per corner, fitted to its border box: what
	/// a painter filling the box rounds its corners by
	/// ([`gfx::Scene::image`]'s `radii`).
	pub fn radii(&self) -> gfx::Radii {
		self.geometry.radii
	}

	/// The renderer handle of a registered image, once uploaded.
	pub fn image(&self, key: ImageKey) -> Option<gfx::ImageId> {
		let id = self.doc.images.get(&key).and_then(|entry| entry.uploaded);
		if id.is_none()
			&& let Some(list) = self.list
		{
			list.image.set(true);
		}
		id
	}

	/// A cached A8 mask for `(key, size_px)`, rasterized by `draw` (alpha of
	/// the pixmap) and uploaded on a miss.
	pub fn vector_mask(
		&mut self,
		key: u64,
		size_px: [u32; 2],
		draw: &dyn Fn(&mut tiny_skia::PixmapMut<'_>),
	) -> Option<gfx::ImageId> {
		if let Some(list) = self.list {
			list.image.set(true);
		}
		self
			.masks
			.get_or_insert(key, size_px, self.frame, self.gpu, self.renderer, draw)
	}

	/// A cached premultiplied RGBA raster for `(key, size_px)`, drawn with
	/// `draw` into a transparent pixmap on a miss (procedural bitmaps). Draw
	/// it with `scene.image`.
	pub fn raster_image(
		&mut self,
		key: u64,
		size_px: [u32; 2],
		draw: &dyn Fn(&mut tiny_skia::PixmapMut<'_>),
	) -> Option<gfx::ImageId> {
		if let Some(list) = self.list {
			list.image.set(true);
		}
		self
			.masks
			.get_or_insert_color(key, size_px, self.frame, self.gpu, self.renderer, draw)
	}

	/// Asks for another frame and a repaint of this node (time-based painters).
	pub fn request_frame(&self) {
		self.animate.set(true);
	}

	/// Asks for a repaint of this node at document time `at_ms`, without a
	/// frame on every refresh until then: painters whose picture changes at
	/// known times (animated images, spinners). The earliest request of a
	/// paint wins; it lapses unless the paint it causes asks again. While the
	/// document paces its animations ([`crate::anim::FramePolicy::pace`]) the
	/// time moves up to the next tick of the motion grid (a time already
	/// reached: the tick after now), so painters draw on the frames paced
	/// animations draw on.
	pub fn request_frame_at(&self, at_ms: f64) {
		let at = match self.doc.frame_policy().hz(crate::anim::AnimClass::Motion) {
			Some(hz) => crate::anim::grid_ceil(at_ms, hz).max(crate::anim::grid_after(self.now, hz)),
			None => at_ms,
		};
		self
			.wake
			.update(|wake| Some(wake.map_or(at, |w| w.min(at))));
	}

	/// Whether `rect` (scene coordinates) may show inside the clips around
	/// this node. A time-based painter stops asking for frames while it is
	/// scrolled out of view: the repaint that brings it back runs it again.
	pub fn in_view(&self, rect: geometry::PxRect<geometry::LocalPx>) -> bool {
		if let Some(list) = self.list {
			list.view.set(true);
		}
		self.view.is_none_or(|v| !emit::outside(&rect.raw(), &v))
	}

	/// How this node's `image-rendering` samples scaled images.
	pub fn image_sampling(&self) -> gfx::Sampling {
		image_sampling(self.style)
	}

	/// Where `object-fit` and `object-position` put an image of `natural`
	/// size (CSS px) in this node's content box. The image fits the
	/// layout box and the result is pixel-snapped, so snapping never bends
	/// its ratio: fitted to the snapped box, a wide image at a fractional
	/// position would narrow by its ratio whenever its box snaps a px
	/// shorter. The rect may overflow the box (`cover`, `none`): clip to
	/// [`Self::content`].
	pub fn object_rect(&self, natural: gfx::Size) -> geometry::PxRect<geometry::LocalPx> {
		let l = &self.doc.node(self.node).layout;
		let layout = geometry::BoxGeom {
			border:  gfx::Rect::from_origin_size(self.origin, gfx::Size::new(l.width, l.height)),
			radii:   gfx::Radii::ZERO,
			widths:  l.border,
			padding: l.padding,
			lines:   None,
		};
		let fitted = object_fit(self.style, layout.content_box(), natural);
		geometry::PxRect::new(geometry::snap_rect(fitted, self.snap, self.doc.scale))
	}

	/// This node's padding box in scene coordinates and its inner corner
	/// radii, snapped like its background.
	pub fn padding_box(&self) -> (geometry::PxRect<geometry::LocalPx>, gfx::Radii) {
		(geometry::PxRect::new(self.geometry.padding_box()), self.geometry.padding_radii())
	}

	/// Bumped whenever this node repaints for a change of its own (marked
	/// for paint or layout, restyled, its painted content updated, an
	/// ancestor's change alone leaving it as it is): a [`Self::retained`]
	/// version for content that changes only with such marks.
	pub fn generation(&self) -> u64 {
		self.doc.node(self.node).paint.generation
	}

	/// Draws what `paint` records over `bounds` (scene coordinates; drawing
	/// past them is clipped) through a retained [`gfx::Fragment`] kept per
	/// node and `key`, recording it again only when `version`, the raster
	/// scale, the size of `bounds` or where the node lies within a device
	/// pixel changed (or an image it samples did). `paint` draws as a
	/// painter does: relative to its context's `content`/`origin`, which
	/// place the node in the recording; it sees no clips around the node
	/// ([`Self::in_view`] holds everywhere), so recordings stay valid as
	/// the node scrolls. Fold into `version` everything the content depends
	/// on besides the node's box (e.g. [`Self::generation`]). A key the
	/// node's paint does not ask for is dropped with its canvas, as are a
	/// node's keys when it goes.
	///
	/// Cost: a reuse is two hash lookups and one fragment command; a
	/// recording is `paint`'s own cost plus a renderer canvas the size of
	/// `bounds` at the raster scale, drawn again only when recorded.
	pub fn retained(
		&mut self,
		key: u64,
		version: u64,
		bounds: geometry::PxRect<geometry::LocalPx>,
		paint: impl FnOnce(&mut PaintCx<'_>),
	) {
		let scale = self.scale;
		// The canvas starts and ends on whole device pixels, so the node's
		// texels land where they would inline.
		let rect = bounds.cover(scale).at_density(scale).raw();
		let size = rect.size();
		if !(size.w > 0.0 && size.h > 0.0 && size.w.is_finite() && size.h.is_finite()) {
			return;
		}
		let at = rect.origin();
		let phase = self.origin - at;
		let snap = self.snap - at;
		let env =
			PaintEnvKey::new(self.doc, scale, Vec2::ZERO, snap, self.fonts.cascade_generation(), None);
		let geometry = geometry::BoxGeom { border: self.geometry.border - at, ..*self.geometry };
		let placement = retained::Placement { version, env, phase, geometry };
		let entry = self.retained.entry(self.node, key, self.frame);
		if let Some(last) = entry.current(placement, size) {
			self.scene.fragment(rect, last);
			return;
		}
		let (mut recording, spare) = entry.take_buffers();
		recording.clear(Rgba8::TRANSPARENT);
		let layered = scale != self.doc.scale;
		if layered {
			let whole = gfx::Rect::from_origin_size(gfx::Vec2::ZERO, size);
			recording.push_layer(canvas_layer(whole, scale));
		}
		paint(&mut PaintCx {
			scene: &mut recording,
			node: self.node,
			origin: phase,
			content: self.content.translate(-at),
			geometry: &geometry,
			style: self.style,
			scale,
			raster_offset: gfx::Vec2::ZERO,
			now: self.now,
			doc: self.doc,
			fonts: &mut *self.fonts,
			gpu: self.gpu,
			renderer: &mut *self.renderer,
			masks: &mut *self.masks,
			retained: &mut *self.retained,
			frame: self.frame,
			animate: self.animate,
			wake: self.wake,
			view: None,
			list: self.list,
			snap,
		});
		if layered {
			recording.pop_layer();
		}
		let fragment = self.retained.entry(self.node, key, self.frame).store(
			recording,
			spare,
			placement,
			size,
			self.renderer,
		);
		self.scene.fragment(rect, fragment);
	}

	/// The font this node's computed style resolves to (CSS `ch`, line
	/// height and the primary font's metrics), as
	/// [`Document::font_metrics`]: cached per node until its style or the
	/// font cascade changes.
	pub fn font_metrics(&mut self) -> crate::ResolvedFont {
		let style = &self.doc.node(self.node).style.computed;
		crate::font_metrics::resolve(self.fonts, &self.doc.paint.font_memos, self.node, style)
	}
}

/// Resolves `image-rendering` using the same sampling policy as SVG.
pub fn image_sampling(style: &ComputedStyle) -> gfx::Sampling {
	stencil_svg::ImageRendering::from_keyword(style.keyword(Property::ImageRendering)).sampling()
}

/// `style`'s `object-fit` keyword.
fn fit_keyword(style: &ComputedStyle) -> stencil_svg::units::Fit {
	use stencil_svg::units::Fit;

	use crate::css::{Keyword as K, Value};
	match style.get(Property::ObjectFit) {
		Value::Keyword(K::Contain) => Fit::Contain,
		Value::Keyword(K::Cover) => Fit::Cover,
		Value::Keyword(K::None) => Fit::None,
		Value::Keyword(K::ScaleDown) => Fit::ScaleDown,
		_ => Fit::Fill,
	}
}

/// Sizes and aligns an image within its content box. Percentages resolve
/// against the spare space after fitting, including negative space for crops.
fn object_fit(style: &ComputedStyle, bounds: gfx::Rect, natural: gfx::Size) -> gfx::Rect {
	use stencil_svg::units::{Fit, fit_scale, fit_space};
	let fit = fit_keyword(style);
	let size = if fit == Fit::Fill || !(natural.w > 0.0 && natural.h > 0.0) {
		bounds.size()
	} else {
		let scale = fit_scale(natural, bounds.size(), fit);
		gfx::Size::new(natural.w * scale.x, natural.h * scale.y)
	};
	let space = fit_space(bounds.size(), size);
	let offset = geometry::origin(style, Property::ObjectPosition, space.x, space.y);
	gfx::Rect::from_origin_size(bounds.origin() + offset, size)
}

/// `(size, radii)` of a box's border-box radii at a border-box size.
type SizedRadii = Cell<Option<(gfx::Size, gfx::Radii)>>;

/// A computed style newer than the cached one with its look.
type Memo = (Rc<ComputedStyle>, look::Look);

/// The ancestor walks for promotion, recording invalidation and shifted
/// boxes each walk past a node only once. Share a per-node stamp, with a
/// distinct phase for each pass: promotion finishes before recording
/// invalidation starts, and neither runs while a paint-order update marks
/// what shifted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WalkStamp(u64);

impl WalkStamp {
	const fn promotion(frame: u64) -> Self {
		Self((frame << 3) | 1)
	}

	/// A recording invalidation walk that went on to the root or a barrier.
	const fn stale(frame: u64) -> Self {
		Self(frame << 3)
	}

	/// A recording invalidation walk that stopped below a windowed root:
	/// the path up to that root is marked, the rest is not.
	const fn stale_windowed(frame: u64) -> Self {
		Self((frame << 3) | 2)
	}

	/// The stamps of the `walk`th marking of shifted boxes
	/// ([`shifted_fragments`]).
	const fn shifted(walk: u64) -> ShiftStamps {
		let at = walk << 3;
		ShiftStamps { above: Self(at | 4), barrier: Self(at | 5) }
	}
}

/// What one marking of shifted boxes ([`shifted_fragments`]) stamps on a
/// node.
struct ShiftStamps {
	/// Walked past above a shifted box: the recordings it roots or lists
	/// hold that box, unless a barrier root below it records the box alone.
	above:   WalkStamp,
	/// A barrier root not (yet) walked past: a walk marks it and stops.
	barrier: WalkStamp,
}

/// Per-node paint bookkeeping.
///
/// What only some nodes populate (filter and shape resources, paragraph
/// caches, radii, a newer style's look) is boxed on first write, so a plain
/// node allocates nothing and stays small.
#[derive(Clone, Debug, Default)]
pub struct NodePaint {
	/// The layer shape and filter textures retained across unchanged paint
	/// builds, once a shape or registered filter texture is kept.
	pub(crate) native: OnceCell<Box<RefCell<filters::FilterCache>>>,
	/// Bumped whenever the node's painted output changes (keys cached ink
	/// bounds).
	pub generation:    u64,
	/// The paint that last bumped `generation` ([`PaintState::frame`]).
	bumped:            u64,
	/// Bumped whenever a descendant's painted output changes: with the
	/// node's own style and layout, what its paragraph bounds read
	/// ([`text::InlineCache`]), which a repaint of the node alone (moved or
	/// resized) leaves standing.
	pub(crate) inner:  u64,
	/// The paint that last bumped `inner`.
	inner_bumped:      u64,
	/// The last ancestor walk to visit this node ([`WalkStamp`]).
	walked:            Cell<WalkStamp>,
	/// Last position in [`Order::changed`]. Only a matching ID at that
	/// position is pending: hit testing may already have drained the list.
	order_index:       Cell<usize>,
	/// The pending repaint came only from scrolling or its overlay scrollbar.
	scroll_only:       bool,
	/// The computed style `look` was derived from (held, so its address
	/// cannot name another style while cached).
	style:             Option<Rc<ComputedStyle>>,
	/// What painting reads of `style` ([`look::Look::of_node`]).
	look:              look::Look,
	/// `(size, radii)`: the border-box radii of `style` at the border-box
	/// size painted last ([`look::radii`]), once a rounded box asked.
	radii:             OnceCell<Box<SizedRadii>>,
	/// The look of a computed style newer than `style`, derived by a read
	/// before a repaint refreshes `look` (a restyle changing nothing that
	/// paints swaps the style without asking for one), held like `style`;
	/// dropped when `look` is refreshed.
	memo:              OnceCell<Box<RefCell<Memo>>>,
	/// Paragraph bounds and inline ancestors with each paragraph's resolved
	/// spans and baked glyph runs, retained across unchanged content and
	/// scroll-only repaints, once the node holds a paragraph.
	inline:            OnceCell<Box<RefCell<text::InlineCache>>>,
	/// `(generation, extent)` of the box's subtree culling bounds
	/// ([`emit::flow_extent`]).
	flow:              Cell<Option<(u64, Option<[f32; 2]>)>>,
	/// `(generation, rect)` of the box's subtree ink before its filters
	/// ([`emit::source_ink`]).
	ink:               Cell<Option<(u64, gfx::Rect)>>,
	/// The gradient paints of `style`'s background layers at the tile sizes
	/// painted last (`background::layer_paint`), once a gradient layer
	/// painted; dropped with that style ([`look::refresh`]).
	gradients:         OnceCell<Box<RefCell<background::Gradients>>>,
}

impl NodePaint {
	/// Listing each ID once lets a query consume order inputs independently
	/// of repaint flags. Draining the list invalidates all indices at once.
	fn queue(&self, changed: &mut Vec<NodeId>, node: NodeId) {
		if changed.get(self.order_index.get()) != Some(&node) {
			self.order_index.set(changed.len());
			changed.push(node);
		}
	}

	/// Drops the caches of a node `content-visibility` skips (its shaped
	/// and baked text, shape and filter textures): it paints nothing until
	/// revealed, rebuilt then.
	pub(crate) fn shed(&mut self) {
		self.native = OnceCell::new();
		self.inline = OnceCell::new();
		self.gradients = OnceCell::new();
		self.flow.set(None);
		self.ink.set(None);
	}
}

/// How a transformed layer was rasterized at the last build (for the
/// scale / translation settling in `Emitter::raster`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Raster {
	/// Actual viewport mapping of a screen raster. A fragment recording has its
	/// own grid.
	screen:      Option<stencil_math::Mat4>,
	device:      f32,
	moving:      bool,
	/// Ideal raster scale (texels per CSS px).
	ideal:       f32,
	/// Raster scale used.
	scale:       f32,
	/// Raster translation used (texel fractions).
	offset:      gfx::Vec2,
	/// Screen position of the layer's local origin (viewport CSS px).
	translation: gfx::Vec2,
}

impl Raster {
	fn moved(&self, ideal: f32, translation: Vec2) -> bool {
		(self.ideal - ideal).abs() > ideal * 1e-4
			|| (self.translation - translation).abs().max_element() > 1e-3
	}
}

/// Caches reused across builds.
#[derive(Default)]
pub struct Caches {
	masks:           MaskCache,
	urls:            url_image::UrlCache,
	/// Shaping retained for inline SVG queries and later paints.
	texts:           svg::TextCache,
	/// User-space SVG geometry retained across paints and queries.
	svg_paths:       svg::Paths,
	/// Reusable drawing arena for the shared SVG evaluator.
	svg_scratch:     svg::Scratch,
	/// Per transformed layer root: its raster at the last build.
	raster:          HashMap<NodeId, Raster>,
	/// Changes only when a chosen grid changes, not on every painted frame.
	raster_revision: u64,
	glyphs:          Vec<gfx::GlyphInstance>,
	/// The emitter's clip bookkeeping: pushed clips, enclosing layers and
	/// the chain scratch.
	clips:           emit::Clips,
	/// Scene buffers for speculative lists that could not be kept.
	list_scratch:    emit::ListScratch,
	/// Painters' retained sub-scenes ([`PaintCx::retained`]).
	retained:        retained::Cache,
}

/// Elements repainting every frame, distinguished from fading scrollbars.
#[derive(Default)]
struct TimedPaint(Vec<(NodeId, bool)>);

impl TimedPaint {
	/// The node's paint (other than its scrollbar) wants another frame.
	fn push(&mut self, node: NodeId) {
		self.0.push((node, false));
	}

	/// The node's overlay scrollbar wants another frame.
	fn scrollbar(&mut self, node: NodeId) {
		self.0.push((node, true));
	}
}

/// Builds a copied chunk can go without use before releasing its buffers.
const LIST_IDLE_BUILDS: u64 = 120;

/// Document-wide paint state.
pub struct PaintState {
	/// Something needs repainting.
	pub dirty: bool,
	/// Per-node background SVG work; independent of retained list lifetimes.
	rasters: zoom_raster::Rasters,
	/// The last built display list.
	pub scene: gfx::Scene,
	/// The window's rounded corners ([`Document::set_window_corners`]).
	corners: Option<WindowCorners>,
	/// Fragment roots ([`Recording::Fragment`]) with their recordings,
	/// updated by the emitter while it reads the document.
	fragments: RefCell<HashMap<NodeId, Fragmented>>,
	/// Copied display-list subsequences inside fragment recordings.
	lists: RefCell<HashMap<NodeId, emit::Listed>>,
	/// Roots promoted automatically for ambient motion ([`promote`]).
	promotion: promote::Promotion,
	/// The focused text field's caret blink slot ([`CaretSlot`]).
	caret: CaretSlot,
	/// Former fragment roots turned back to [`Recording::Inline`]: their
	/// renderer canvas id and last recording version, resumed when they are
	/// turned on again (the renderer then finds its canvas) and dropped with
	/// the node.
	parked: HashMap<NodeId, (gfx::FragmentId, u64)>,
	/// Renderer canvases of fragment roots removed since the last build,
	/// which drops them ([`gfx::Renderer::remove_fragment`]).
	removed_fragments: Vec<gfx::FragmentId>,
	/// Barrier fragment roots ([`Fragmented::barrier`]) repainted themselves
	/// since the last build: whether the recordings around them stay depends
	/// on where they are drawn now (`Emitter::check_barriers`).
	barriers: Vec<NodeId>,
	/// Recordings [`Document::record_fragment_then`] asked the next build
	/// for, by ticket.
	pub(crate) fragment_requests: Vec<(u64, NodeId)>,
	/// Finished requests waiting for their callbacks, by ticket.
	fragment_results: Vec<(u64, FragmentResult)>,
	/// The next request's ticket.
	next_request: u64,
	/// Whether the last build painted something time-based (caret, scrollbar
	/// fade, animating painters) and wants another frame.
	pub animating: bool,
	order: Order,
	/// Buffers of [`Document::native_layers`](crate::Document::native_layers).
	native_views: native_view::Scratch,
	caches: Caches,
	/// Builds so far.
	pub(crate) frame: u64,
	/// Changes to the ink measured for transform slots.
	pub(crate) slot_ink_epoch: u64,
	/// Markings of shifted boxes so far ([`WalkStamp::shifted`]).
	shift_walks: Cell<u64>,
	/// Recording or perspective changes that affect transform slot eligibility.
	pub(crate) slot_environment_epoch: u64,
	timed: TimedPaint,
	/// Painters' repaint times ([`PaintCx::request_frame_at`]), each from the
	/// last build that ran its painter, until [`wake_due`] flags them.
	wakes: Vec<(NodeId, f64)>,
	/// Nodes flagged [`Dirty::PAINT`] since the last build, each listed once
	/// (removed ones may linger).
	flagged: Vec<NodeId>,
	/// The live nodes repainted by the last build for reasons other than
	/// scrolling, for the promotion load heuristic.
	dirty_nodes: Vec<NodeId>,
	/// The paint order's [`order::Plan::items_id`] and [`Key`] of the last
	/// full emit: while both hold and nothing else asks for painting, a build
	/// only pushes value slots ([`push_slots`]) and keeps the scene.
	emitted: Option<(u64, Key)>,
	/// Live non-text elements with `mix-blend-mode != normal`. When empty,
	/// paint-order blend-reach checks short-circuit in O(1).
	pub(crate) blending: HashSet<NodeId>,
	/// Last `(renderer_ptr, renderer.image_epoch())` checked by
	/// `refresh_fragments`.
	last_image_epoch: Option<(usize, u64)>,
	/// Nodes' resolved fonts ([`Document::font_metrics`]).
	pub(crate) font_memos: crate::font_metrics::Memos,
	/// Paints what builds cull outside the clips too (tests compare both).
	#[cfg(test)]
	pub unculled: bool,
	/// Emits chunks directly so tests can compare the command streams.
	#[cfg(test)]
	pub uncached: bool,
}

impl Default for PaintState {
	/// Nothing built yet: the scene records over no ground until the first
	/// build names the window's.
	fn default() -> Self {
		Self {
			dirty:                  Default::default(),
			rasters:                Default::default(),
			scene:                  gfx::Scene::new(Rgba8::TRANSPARENT),
			corners:                Default::default(),
			fragments:              Default::default(),
			lists:                  Default::default(),
			promotion:              Default::default(),
			caret:                  Default::default(),
			parked:                 Default::default(),
			removed_fragments:      Default::default(),
			barriers:               Default::default(),
			fragment_requests:      Default::default(),
			fragment_results:       Default::default(),
			next_request:           Default::default(),
			animating:              Default::default(),
			order:                  Default::default(),
			native_views:           Default::default(),
			caches:                 Default::default(),
			frame:                  Default::default(),
			slot_ink_epoch:         Default::default(),
			shift_walks:            Default::default(),
			slot_environment_epoch: Default::default(),
			timed:                  Default::default(),
			wakes:                  Default::default(),
			flagged:                Default::default(),
			dirty_nodes:            Default::default(),
			emitted:                Default::default(),
			blending:               Default::default(),
			last_image_epoch:       None,
			font_memos:             Default::default(),
			#[cfg(test)]
			unculled:               Default::default(),
			#[cfg(test)]
			uncached:               Default::default(),
		}
	}
}

/// The value slot a blinking text-field caret paints through
/// (`text::field_overlays`): its layer's opacity is the slot's, so a blink or
/// fade step pushes the new opacity ([`push_slots`]) instead of recording the
/// field again.
#[derive(Default)]
struct CaretSlot {
	/// The renderer's slot, made before the first full emit with an element
	/// focused.
	id:     Option<gfx::SlotId>,
	/// The field whose overlays last painted their caret through the slot: its
	/// layer shows wherever the recording holding it does.
	shown:  Cell<Option<NodeId>>,
	/// The opacity last given to the renderer.
	pushed: Option<f32>,
}

/// What a fragment recording request yields.
type FragmentResult = Result<Arc<gfx::Fragment>, crate::snapshot::SnapshotError>;

/// Fragment and display-list work ([`Document::take_paint_counts`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct PaintCounts {
	/// Fragment roots whose subtree was re-recorded.
	pub recorded:        u32,
	/// Fragment roots referenced with their previous recording.
	pub reused:          u32,
	/// Canvas-less subsequences recorded for later reuse.
	pub chunks_recorded: u32,
	/// Canvas-less subsequences copied from a previous recording.
	pub chunks_reused:   u32,
}

/// The layer a recording's content goes in when its canvas holds only
/// `window` of it, or it bakes glyphs and snaps at a `density` other than
/// the device's (a fragment canvas bakes them at the device scale, a layer
/// at its raster scale): the recording's space moved by the window's origin
/// (whole texels), rastered at `density` and copied to the canvas 1:1. Used
/// by fragment roots' recordings (`Emitter::record`) and
/// [`PaintCx::retained`].
fn canvas_layer(window: gfx::Rect, density: f32) -> gfx::Layer {
	let mut layer = gfx::Layer::new(window);
	layer.transform = geometry::translate(-window.x, -window.y);
	layer.set_raster_grid(density, gfx::Vec2::ZERO);
	layer
}

/// A fragment root's recording state ([`Recording::Fragment`]).
#[derive(Debug)]
struct Fragmented {
	/// The renderer canvas its recordings draw into.
	id:           gfx::FragmentId,
	/// The last recording.
	last:         Option<Arc<gfx::Fragment>>,
	/// The recording before `last` while the root records build after
	/// build: the renderer still holds `last` when the next one records, but
	/// has let this one go, so its buffers record the next.
	spare:        Option<Arc<gfx::Fragment>>,
	/// Consecutive reused builds since `spare` was populated; keeps `spare`
	/// warm across short pauses before releasing its buffers.
	spare_idle:   u8,
	/// Version of the last recording made for `id` (0 before any): the next
	/// one takes the version after it, also across a fragment turned off
	/// and on again, so the renderer replans its canvas.
	version:      u64,
	/// Replay environment of the fragment's own local grid.
	env:          Option<PaintEnvKey>,
	/// Border box in the recording's pixel grid. A windowed root keeps
	/// its subpixel origin on each axis until that dimension changes.
	recorded_box: gfx::Rect,
	/// Something `last` shows changed since it was recorded: a repaint in
	/// the subtree (`stale_from`), or a change without one (an image it
	/// samples, a retained raster an extension draws, a box placed anew),
	/// each short of what barrier roots inside record themselves
	/// (`stale_up`).
	stale:        bool,
	/// A layer inside `last` still moved and settles in a later build: the
	/// next build records it again (`invalidate`).
	unsettled:    bool,
	/// How it was last drawn through its recording at a translation (in a
	/// layer of its own or without one): then it is a barrier, recording a
	/// change inside it alone while the recording around it stays (drawing
	/// its newest recording,
	/// [`gfx::Renderer::publish_fragment`]) as long as it is drawn there
	/// alike. `None` otherwise.
	barrier:      Option<Placement>,
	/// The images `last` samples itself (not through the fragments it
	/// references, which list their own), with their versions then.
	images:       Vec<(gfx::ImageId, Option<u64>)>,
	/// The build that last referenced or recorded it.
	used:         u64,
	/// The build that last tried to draw this root in its normal paint order.
	attempted:    u64,
	/// Records only a window of it around what shows
	/// ([`Recording::Windowed`]).
	windowed:     bool,
	/// The part of its border-box space `last` holds, or `None` for its
	/// whole subtree (`full`).
	window:       Option<gfx::Rect>,
	/// The part of its border-box space a recording of its whole subtree
	/// held when `last` was one: its border box and the ink overflowing it
	/// (`emit::overflow_window`).
	full:         gfx::Rect,
	/// The shown part of a windowed root, in its border-box space, as
	/// clipped by the recording that draws it.
	seen:         Option<gfx::Rect>,
}

impl Fragmented {
	/// A root never recorded.
	fn new() -> Self {
		Self::resumed(gfx::FragmentId::next(), 0)
	}

	/// A root drawing into the renderer canvas `id` again, whose last
	/// recording had `version`; it records afresh.
	const fn resumed(id: gfx::FragmentId, version: u64) -> Self {
		Self {
			id,
			last: None,
			spare: None,
			spare_idle: 0,
			version,
			env: None,
			recorded_box: gfx::Rect::ZERO,
			stale: false,
			unsettled: false,
			barrier: None,
			images: Vec::new(),
			used: 0,
			attempted: 0,
			windowed: false,
			window: None,
			full: gfx::Rect::ZERO,
			seen: None,
		}
	}
}

/// Whether a change of `property` shows only inside the border box of the
/// element it styles: the recording around a fragment root never reads it
/// (backgrounds, border, text, SVG and scrollbar colors).
const fn inside_only(property: Property) -> bool {
	use Property as P;
	matches!(
		property,
		P::BackgroundColor
			| P::BackgroundImage
			| P::BackgroundPosition
			| P::ObjectPosition
			| P::BackgroundSize
			| P::BackgroundRepeat
			| P::BackgroundOrigin
			| P::BackgroundClip
			| P::BorderTopColor
			| P::BorderRightColor
			| P::BorderBottomColor
			| P::BorderLeftColor
			| P::TextDecorationColor
			| P::CaretColor
			| P::AccentColor
			| P::ScrollbarColor
			| P::Fill
			| P::FillOpacity
			| P::Stroke
			| P::StrokeOpacity
			| P::StrokeDasharray
			| P::StrokeDashoffset
			| P::StopColor
			| P::StopOpacity
			| P::StencilCaretAnimation
			| P::StencilVibrancy
	)
}

/// Whether `property` draws nothing itself: animation and transition settings
/// and custom properties (what they drive shows in other longhands).
const fn draws_nothing(property: Property) -> bool {
	use Property as P;
	matches!(
		property,
		P::Custom
			| P::TransitionProperty
			| P::TransitionDuration
			| P::TransitionTimingFunction
			| P::TransitionDelay
			| P::AnimationName
			| P::AnimationDuration
			| P::AnimationTimingFunction
			| P::AnimationDelay
			| P::AnimationIterationCount
			| P::AnimationDirection
			| P::AnimationFillMode
			| P::AnimationPlayState
			| P::AnimationTimeline
			| P::AnimationRange
			| P::ScrollTimelineName
			| P::ScrollTimelineAxis
			| P::TimelineScope
	)
}

/// Whether styles `a` and `b` of one fragment root draw it alike in the
/// recording around it: they differ only inside its border box
/// ([`inside_only`]) or in what draws nothing ([`draws_nothing`]), or in
/// `color` while neither paints outside it.
fn outside_alike(a: &ComputedStyle, b: &ComputedStyle) -> bool {
	let mut alike = true;
	let mut spill = None;
	a.for_each_difference(b, |p| {
		alike &= inside_only(p)
			|| draws_nothing(p)
			|| (p == Property::Color
				&& *spill.get_or_insert_with(|| {
					look::Look::of(a).spill == 0 && look::Look::of(b).spill == 0
				}));
	});
	alike
}

/// How a barrier fragment root ([`Fragmented::barrier`]) is drawn in the
/// recording around it: everything that recording reads of the root itself.
/// Its outer shadows and outline follow from its style and size; so does a
/// layer of its own, as far as built-in effects go, but registered filters
/// may read more, so the layer drawn is kept and compared as a whole.
#[derive(Debug)]
struct Placement {
	/// Its translation in the space around it.
	at:       stencil_math::Vec2,
	/// Its border-box size.
	size:     gfx::Size,
	/// Whether the root records into a window instead of always using its
	/// whole border box.
	windowed: bool,
	/// The reference's window in border-box space, if clipped.
	window:   Option<gfx::Rect>,
	/// What a recording of its whole subtree covers in border-box space:
	/// its border box and the ink overflowing it (`emit::overflow_window`).
	full:     gfx::Rect,
	/// Its computed style.
	style:    Rc<ComputedStyle>,
	/// The layer its recording composites in, as derived before its raster
	/// is settled (`Emitter::root_layer`); `None` for a root drawn straight
	/// into the layer around it.
	layer:    Option<gfx::Layer>,
}

impl Placement {
	/// Whether `self` and `other` draw the root alike: same place, size and
	/// window, the same layer of its own (or none), and its style the same
	/// outside its border box ([`outside_alike`]).
	fn same(&self, other: &Self) -> bool {
		self.at == other.at
			&& self.size == other.size
			&& self.windowed == other.windowed
			&& self.window == other.window
			&& self.full == other.full
			&& self.layer == other.layer
			&& (Rc::ptr_eq(&self.style, &other.style) || outside_alike(&self.style, &other.style))
	}
}

impl PaintState {
	/// Promotion changes both the old paint parent's part and viewport order.
	pub(crate) fn layers_changed(&mut self) {
		self.order.built.set(None);
	}

	/// A recording mode or an ancestor's perspective changed.
	pub(crate) const fn invalidate_slot_environment(&mut self) {
		self.slot_environment_epoch = self.slot_environment_epoch.wrapping_add(1);
	}

	/// Drops a removed node's paint caches and fragment state; the next
	/// build drops its renderer canvases.
	pub(crate) fn forget(&mut self, node: NodeId) {
		self.promotion.forget(node);
		self.order.plan.get_mut().forget(node);
		if !self.blending.is_empty() {
			self.blending.remove(&node);
		}
		let lists = self.lists.get_mut();
		if !lists.is_empty() {
			lists.remove(&node);
		}
		let fragments = self.fragments.get_mut();
		let fragment = (!fragments.is_empty())
			.then(|| fragments.remove(&node).map(|state| state.id))
			.flatten();
		let parked = (!self.parked.is_empty())
			.then(|| self.parked.remove(&node).map(|(id, _)| id))
			.flatten();
		self.removed_fragments.extend(fragment.or(parked));
		self.caches.retained.forget(node);
		self.rasters.remove(node);
		self.caches.texts.remove(node);
		self.caches.svg_paths.get_mut().remove(&node);
		if !self.caches.raster.is_empty() {
			self.caches.raster.remove(&node);
		}
		let memos = self.font_memos.get_mut();
		if !memos.is_empty() {
			memos.remove(&node);
		}
	}

	/// Drops `node`'s retained sub-scenes ([`PaintCx::retained`]): its
	/// painted content was replaced; the next build drops their canvases.
	pub(crate) fn forget_retained(&mut self, node: NodeId) {
		self.caches.retained.forget(node);
		self.rasters.remove(node);
		self.promotion.invalidate();
	}

	/// The app set `node`'s retention: automatic promotion leaves it alone
	/// from now on.
	pub(crate) fn claim(&mut self, node: NodeId) {
		self.promotion.claim(node);
	}

	/// The slot a blinking caret paints through, once a build made it.
	pub(crate) const fn caret_slot(&self) -> Option<gfx::SlotId> {
		self.caret.id
	}

	/// Notes whether the caret of field `node` was just painted through its
	/// slot (`slotted`) or otherwise (directly, or not at all).
	pub(crate) fn caret_painted(&self, node: NodeId, slotted: bool) {
		let shown = &self.caret.shown;
		if slotted {
			shown.set(Some(node));
		} else if shown.get() == Some(node) {
			shown.set(None);
		}
	}

	/// Whether the caret of field `node` shows through its slot: a change of
	/// its opacity needs only the slot's value pushed.
	pub(crate) fn caret_slotted(&self, node: NodeId) -> bool {
		self.caret.id.is_some() && self.caret.shown.get() == Some(node)
	}

	/// Whether `node` is a windowed fragment root ([`Recording::Windowed`]).
	pub(crate) fn windowed(&self, node: NodeId) -> bool {
		let fragments = self.fragments.borrow();
		!fragments.is_empty() && fragments.get(&node).is_some_and(|s| s.windowed)
	}

	/// Whether `node` is a fragment root ([`Recording::Fragment`]).
	pub(crate) fn is_fragment(&self, node: NodeId) -> bool {
		let fragments = self.fragments.borrow();
		!fragments.is_empty() && fragments.contains_key(&node)
	}

	/// Lists node `id`, created flagged [`Dirty::PAINT`], for the next build.
	pub(crate) fn created(&mut self, id: NodeId) {
		self.flagged.push(id);
	}

	/// Invalidates cached promotion assessments after a relevant style change.
	pub(crate) const fn invalidate_promotion(&mut self) {
		self.promotion.invalidate();
	}

	/// Notes for the paint order that element `child` joined a child list.
	pub(crate) fn joined(&mut self, parent: NodeId, child: NodeId) {
		self.order.plan.get_mut().joined(parent, child);
		self.promotion.invalidate();
	}

	/// Notes for the paint order that an element left `parent`'s child list.
	pub(crate) fn left(&mut self, parent: NodeId, child: NodeId) {
		self.order.plan.get_mut().left(parent, child);
		self.promotion.invalidate();
	}
}

impl Document {
	/// Every fragment root with the renderer canvas id it records for and
	/// whether it is windowed: diagnostics name a canvas by its element.
	pub fn fragment_roots(&self) -> Vec<(NodeId, gfx::FragmentId, bool)> {
		self
			.paint
			.fragments
			.borrow()
			.iter()
			.map(|(&node, state)| (node, state.id, state.windowed))
			.collect()
	}

	/// Makes `node` a fragment root, windowed or not, or paints it inline
	/// again ([`crate::Document::set_retention`]).
	pub(crate) fn set_recording(&mut self, node: NodeId, recording: Recording) {
		if !self.contains(node) {
			return;
		}
		let fragments = self.paint.fragments.get_mut();
		let parked = &mut self.paint.parked;
		let windowed = match recording {
			Recording::Inline => None,
			Recording::Fragment => Some(false),
			Recording::Windowed => Some(true),
		};
		let changed = if let Some(windowed) = windowed {
			let fresh = !fragments.contains_key(&node);
			let state = fragments.entry(node).or_insert_with(|| {
				parked
					.remove(&node)
					.map_or_else(Fragmented::new, |(id, version)| Fragmented::resumed(id, version))
			});
			let switched = state.windowed != windowed;
			state.windowed = windowed;
			fresh || switched
		} else if let Some(state) = fragments.remove(&node) {
			parked.insert(node, (state.id, state.version));
			true
		} else {
			false
		};
		if changed {
			self.paint.promotion.invalidate();
			self.paint.invalidate_slot_environment();
			self.changed(node);
			self.flag_paint(node, Dirty::PAINT | Dirty::CONTENT);
		}
	}

	/// The latest recording of `node`'s fragment (`None` when `node` is not a
	/// fragment root or never recorded).
	pub fn fragment(&self, node: NodeId) -> Option<Arc<gfx::Fragment>> {
		self
			.paint
			.fragments
			.borrow()
			.get(&node)
			.and_then(|state| state.last.clone())
	}

	/// Asks the next build for `node`'s recording, making it a fragment root;
	/// returns the ticket [`Self::take_fragment_result`] answers to.
	pub(crate) fn request_fragment(&mut self, node: NodeId) -> u64 {
		let ticket = self.paint.next_request;
		self.paint.next_request += 1;
		if self.contains(node) {
			if !self.paint.is_fragment(node) {
				self.set_recording(node, Recording::Fragment);
			}
			self.paint.fragment_requests.push((ticket, node));
			self.paint.dirty = true;
		} else {
			self
				.paint
				.fragment_results
				.push((ticket, Err(crate::snapshot::SnapshotError::SourceRemoved)));
		}
		ticket
	}

	/// The answer to request `ticket` ([`Self::request_fragment`]), once a
	/// build gave it.
	pub(crate) fn take_fragment_result(&mut self, ticket: u64) -> Option<FragmentResult> {
		let results = &mut self.paint.fragment_results;
		let at = results.iter().position(|&(t, _)| t == ticket)?;
		Some(results.swap_remove(at).1)
	}

	/// Marks the recordings showing `node` stale (its own when it is a
	/// fragment root, and those of the roots around it up to the first
	/// barrier, as a repaint would): something it paints changed without a
	/// repaint, such as a retained raster an extension draws in it.
	pub fn stale_recordings(&self, node: NodeId) {
		stale_fragments(self, node);
	}
}

/// Marks stale the fragment roots and canvas-less lists among `nodes`, a walk
/// up the tree from something that changed, up to the first barrier
/// ([`Fragmented::barrier`]): it records the change alone, and the
/// recordings around it, which reference it where it still is, show its
/// newest one. What moves, resizes or restyles a barrier itself starts a
/// walk above it (`shifted_fragments`, `Emitter::check_barriers`).
fn stale_up(
	fragments: &mut HashMap<NodeId, Fragmented>,
	lists: &mut HashMap<NodeId, emit::Listed>,
	nodes: impl Iterator<Item = NodeId>,
) {
	for at in nodes {
		if let Some(list) = lists.get_mut(&at) {
			list.stale = true;
		}
		if let Some(state) = fragments.get_mut(&at) {
			state.stale = true;
			if state.barrier.is_some() {
				return;
			}
		}
	}
}

/// Marks the recordings showing `node` stale ([`stale_up`] from `node`
/// itself): something it paints changed without a repaint.
fn stale_fragments(doc: &Document, node: NodeId) {
	let mut fragments = doc.paint.fragments.borrow_mut();
	let mut lists = doc.paint.lists.borrow_mut();
	if fragments.is_empty() && lists.is_empty() {
		return;
	}
	stale_up(&mut fragments, &mut lists, doc.inclusive_ancestors(node));
}

/// Drops removed roots and idle lists. Marks stale what sampled an image
/// that has changed (and the recordings around it, up to the first barrier).
fn refresh_fragments(doc: &mut Document, renderer: &gfx::Renderer) {
	let nodes = &doc.nodes;
	if !doc.paint.parked.is_empty() {
		doc.paint.parked.retain(|id, _| nodes.contains_key(*id));
	}
	let renderer_key = (std::ptr::from_ref(renderer) as usize, renderer.image_epoch());
	let images_dirty = doc.paint.last_image_epoch != Some(renderer_key);
	doc.paint.last_image_epoch = Some(renderer_key);
	if images_dirty {
		// Painters' recordings sampling a changed image record again, and so
		// do the fragment roots holding them.
		for node in doc.paint.caches.retained.stale_images(renderer) {
			stale_fragments(doc, node);
		}
	}
	let nodes = &doc.nodes;
	let fragments = doc.paint.fragments.get_mut();
	fragments.retain(|id, _| nodes.contains_key(*id));
	let frame = doc.paint.frame;
	let mut changed: smallvec::SmallVec<[NodeId; 4]> = smallvec::SmallVec::new();
	if images_dirty {
		let images_changed = |images: &[(gfx::ImageId, Option<u64>)]| {
			images
				.iter()
				.any(|&(image, version)| renderer.image_version(image) != version)
		};
		for (&node, state) in fragments.iter() {
			if images_changed(&state.images) {
				changed.push(node);
			}
		}
		doc.paint.lists.get_mut().retain(|&node, list| {
			if images_changed(&list.images) {
				changed.push(node);
				list.stale = true;
				list.images.clear();
			}
			// A kept fragment already owns its copy, so an idle list need not
			// hold another one indefinitely.
			frame - list.used <= LIST_IDLE_BUILDS
		});
	} else if frame & 31 == 0 && !doc.paint.lists.get_mut().is_empty() {
		doc.paint
			.lists
			.get_mut()
			.retain(|_, list| frame - list.used <= LIST_IDLE_BUILDS);
	}
	for node in changed {
		stale_fragments(doc, node);
	}
}

impl Document {
	/// Flags `id` for repaint with `flags` (which include [`Dirty::PAINT`]),
	/// listing it for the next build unless it already is.
	pub(crate) fn flag_paint(&mut self, id: NodeId, flags: Dirty) {
		self.flag_paint_from(id, flags, false);
	}

	/// Invalidates paint for a scroll offset or its overlay scrollbar as
	/// usual, but does not count it as content churn for fragment promotion.
	pub(crate) fn flag_scroll_paint(&mut self, id: NodeId) {
		self.flag_paint_from(id, Dirty::PAINT | Dirty::CONTENT, true);
	}

	/// A mixed repaint counts as content churn, no matter which cause came
	/// first.
	fn flag_paint_from(&mut self, id: NodeId, flags: Dirty, scroll: bool) {
		// Composite-only filter changes can also change an ink extent.
		if !self.anim.value_slots.is_empty() {
			self.paint.slot_ink_epoch = self.paint.slot_ink_epoch.wrapping_add(1);
		}
		let n = &mut self.nodes[id];
		n.paint.queue(self.paint.order.changed.get_mut(), id);
		if n.dirty.contains(Dirty::PAINT) {
			n.paint.scroll_only &= scroll;
		} else {
			self.paint.flagged.push(id);
			n.paint.scroll_only = scroll;
		}
		n.dirty.insert(flags);
		self.paint.dirty = true;
	}
}

/// The paint order of the document as it is, built once per change to what
/// it orders and shared by painting, hit testing and web view placement.
///
/// `plan` is the order of the document as it was at `built`. While the DOM
/// stays as it was ([`order::Plan::same_tree`]) and every node changed since
/// reads the same to the order ([`order::Plan::holds`]; only scroll offsets
/// changed while [`Key::structure`] stays `built`'s),
/// [`order::Plan::replay`] brings the plan up to date with new layout and
/// scroll offsets without rebuilding it; otherwise [`order::Plan::patch`]
/// walks again what changed.
#[derive(Default)]
struct Order {
	/// The last built order.
	plan:         RefCell<order::Plan>,
	/// The [`plan_key`] `plan` is up to date at: `None` before the first
	/// build and after one over pending style or layout work.
	built:        Cell<Option<Key>>,
	/// Nodes whose paint-order inputs changed since its last update, each
	/// listed once, consumed even when no display list is built.
	changed:      RefCell<Vec<NodeId>>,
	/// A transform slot moved a node: the next geometry reader must replay
	/// it even if the key holds. Pushing slots alone can leave this pending.
	replay_slots: Cell<bool>,
}

/// A document state a paint order is up to date at (see [`plan_key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
	/// [`Document::structure_generation`]: every change to what
	/// [`order::Plan`] reads (tree, styles, layout, viewport) but scroll
	/// offsets bumps it.
	structure:  u64,
	/// [`Document::generation`]: scroll offsets bump it too.
	generation: u64,
}

/// The key a paint order built now stays valid under. `None` while style or
/// layout work is pending: the flush applying it changes what the order
/// reads after the generation that announced it.
fn plan_key(doc: &Document) -> Option<Key> {
	(!doc.styles.dirty && !doc.layout.dirty)
		.then(|| Key { structure: doc.structure_generation(), generation: doc.generation() })
}

/// Brings `plan`, up to date at `built`, up to date with `doc`: kept while
/// the key holds, replayed while the order holds, otherwise patched (walked
/// afresh in place without a plan up to date at a key,
/// [`order::Plan::refresh`], which builds one never built). `inked`: a paint
/// moved the paint generations on since the last update
/// ([`order::Plan::touch`]). Consumes every node whose paint-order inputs
/// changed since its last update. Returns the key the plan is now up to date
/// at.
///
/// Only a build makes every fragment recording stale
/// ([`shifted_fragments`]). After any other walk the recordings follow what
/// changed: a repainted node's through its paint flags (`stale_from`), a
/// box placed anew without one through the plan's shifted list. Barrier
/// placements ([`Placement`]) hold values; a list also keys on its clip
/// context and is marked stale after the arenas are built afresh.
/// [`PaintState::emitted`] names the items by [`order::Plan::items_id`].
fn update(doc: &Document, plan: &mut order::Plan, built: Option<Key>, inked: bool) -> Option<Key> {
	let mut changed = doc.paint.order.changed.borrow_mut();
	let key = plan_key(doc);
	let replay = doc.paint.order.replay_slots.replace(false);
	// Only a paint can forget touch stamps left by earlier hit tests.
	// Rebuild as for a new document, including invalidating recordings.
	let built = if inked && plan.oversized(doc.nodes.len()) {
		*plan = order::Plan::default();
		None
	} else {
		built
	};
	plan.touch(doc, &changed, inked);
	let span =
		tracing::trace_span!("paint_order", count = changed.len(), arm = tracing::field::Empty)
			.entered();
	match (built, key) {
		(Some(built), Some(key)) if built == key => {
			// A value slot moved nodes without a change the key sees.
			if replay {
				if plan.replay(doc, changed.iter().copied()) {
					span.record("arm", "slot_replay");
				} else {
					span.record("arm", "patch");
					plan.patch(doc, &changed);
				}
			} else {
				span.record("arm", "kept");
			}
			#[cfg(test)]
			{
				if replay {
					let mut fresh = order::Plan::default();
					fresh.build(doc);
					assert!(plan.same(&fresh), "a slot-replayed paint order differs from a fresh one");
				}
			}
		},
		(Some(built), Some(key)) if plan.same_tree() => {
			let held = if built.structure == key.structure {
				Ok(())
			} else {
				plan.holds_or_affected(doc, &changed)
			};
			match held {
				Ok(()) if plan.replay(doc, changed.iter().copied()) => {
					span.record("arm", "replay");
					#[cfg(test)]
					{
						let mut fresh = order::Plan::default();
						fresh.build(doc);
						assert!(plan.same(&fresh), "a replayed paint order differs from a fresh one");
					}
				},
				Ok(()) => {
					span.record("arm", "patch");
					plan.patch(doc, &changed);
					#[cfg(test)]
					{
						let mut fresh = order::Plan::default();
						fresh.build(doc);
						assert!(plan.same(&fresh), "a patched paint order differs from a fresh one");
					}
				},
				Err(affected) => {
					span.record("arm", "patch");
					plan.patch_with_affected(doc, &changed, affected);
					#[cfg(test)]
					{
						let mut fresh = order::Plan::default();
						fresh.build(doc);
						assert!(plan.same(&fresh), "a patched paint order differs from a fresh one");
					}
				},
			}
		},
		(Some(_), Some(_)) => {
			span.record("arm", "patch");
			plan.patch(doc, &changed);
			#[cfg(test)]
			{
				let mut fresh = order::Plan::default();
				fresh.build(doc);
				assert!(plan.same(&fresh), "a patched paint order differs from a fresh one");
			}
		},
		_ => {
			// Layout can publish changes (e.g. unboxed layout parents and
			// removed inline runs) without flagging the node again after a
			// query consumed its pending style/layout flags.
			span.record("arm", "refresh");
			plan.refresh(doc);
		},
	}
	// Held boxes with a change below them are placed where they are.
	if !plan.release(doc) {
		plan.patch(doc, &[]);
	}
	shifted_fragments(doc, plan);
	changed.clear();
	key
}

/// Marks stale recordings holding a box whose placement `plan` found
/// changed without a repaint ([`order::Plan::take_shifted`]), up to the
/// first barrier. A list's commands include its own placement, but a
/// fragment moved as a whole keeps its own local recording. An order built
/// afresh marks everything stale.
fn shifted_fragments(doc: &Document, plan: &mut order::Plan) {
	let mut fragments = doc.paint.fragments.borrow_mut();
	let mut lists = doc.paint.lists.borrow_mut();
	if fragments.is_empty() && lists.is_empty() {
		plan.take_shifted(|_| {});
		return;
	}
	// Boxes moved together (a scrolled list's rows and their contents) share
	// ancestors: each is walked once, as are those above it (a walk that
	// meets another's path would mark what that one marked), up to the
	// first barrier root. A scroll shifts every box under the scroller, so
	// the nodes walked past are stamped instead of looked up among the
	// recordings, which are then visited once each.
	let walk = doc.paint.shift_walks.get().wrapping_add(1);
	doc.paint.shift_walks.set(walk);
	let ShiftStamps { above, barrier } = WalkStamp::shifted(walk);
	for (&node, state) in fragments.iter() {
		if state.barrier.is_some()
			&& let Some(n) = doc.nodes.get(node)
		{
			n.paint.walked.set(barrier);
		}
	}
	let mut walked_past = false;
	let kept = plan.take_shifted(|node| {
		let Some(n) = doc.nodes.get(node) else {
			return;
		};
		if !lists.is_empty()
			&& let Some(list) = lists.get_mut(&node)
		{
			list.stale = true;
		}
		let mut at = n.parent;
		while let Some(a) = at {
			let n = &doc.nodes[a];
			let walked = n.paint.walked.replace(above);
			if walked == above {
				break;
			}
			walked_past = true;
			if walked == barrier {
				break;
			}
			at = n.parent;
		}
	});
	if walked_past {
		let walked_past = |node: NodeId| {
			doc.nodes
				.get(node)
				.is_some_and(|n| n.paint.walked.get() == above)
		};
		for (&node, list) in lists.iter_mut() {
			if walked_past(node) {
				list.stale = true;
			}
		}
		for (&node, state) in fragments.iter_mut() {
			if walked_past(node) {
				state.stale = true;
			}
		}
	}
	if !kept {
		for state in fragments.values_mut() {
			state.stale = true;
		}
		for list in lists.values_mut() {
			list.stale = true;
		}
	}
}

/// The paint order of `doc` as it is: the cached one brought up to date in
/// place.
fn plan(doc: &Document) -> Ref<'_, order::Plan> {
	let order = &doc.paint.order;
	let built = order.built.get();
	if built.is_none() || built != plan_key(doc) || order.replay_slots.get() {
		order
			.built
			.set(update(doc, &mut order.plan.borrow_mut(), built, false));
	}
	order.plan.borrow()
}

/// [`plan`] with every box placed where it is, none held back
/// ([`order::Plan::release_held`]), for readers that look at boxes outside
/// the clips they paint in.
fn settled_plan(doc: &Document) -> Ref<'_, order::Plan> {
	if plan(doc).holds() {
		settle(doc, &mut doc.paint.order.plan.borrow_mut());
	}
	doc.paint.order.plan.borrow()
}

/// Places every box `plan` (up to date) holds back.
fn settle(doc: &Document, plan: &mut order::Plan) {
	if !plan.release_held(doc) {
		plan.patch(doc, &[]);
	}
}

/// Every box of `doc` in paint order, bottom to top: which of two overlapping
/// boxes shows, for the touch audit ([`crate::a11y::touch`]).
#[cfg(feature = "inspect")]
pub(crate) fn paint_order(doc: &Document) -> Vec<NodeId> {
	plan(doc)
		.items
		.iter()
		.filter_map(|item| match *item {
			order::Item::Box { node, .. } => Some(node),
			_ => None,
		})
		.collect()
}

/// Whether `style` filters what lies behind its box (a `backdrop-filter`
/// other than `none`): frosted glass hides the text under it.
#[cfg(feature = "inspect")]
pub(crate) fn has_backdrop(style: &ComputedStyle) -> bool {
	!convert::filter_list(style, Property::BackdropFilter).is_empty()
}

/// Whether `style` paints any background (color or image layer).
fn has_background(style: &ComputedStyle) -> bool {
	style.color(Property::BackgroundColor).a() > 0.0 || has_background_image(style)
}

/// Whether any `background-image` layer of `style` is set.
fn has_background_image(style: &ComputedStyle) -> bool {
	matches!(style.get(Property::BackgroundImage), crate::css::Value::Images(l) if l.iter().any(|i| *i != crate::css::Image::None))
}

/// The element whose background paints the canvas: the root, or the body
/// when the root's background is transparent (CSS Backgrounds 3 §2.11.2).
pub(crate) fn canvas_source(doc: &Document) -> NodeId {
	let root = doc.root();
	if has_background(&doc.node(root).style.computed) {
		root
	} else {
		doc.body()
	}
}

/// The canvas background color hosts should clear with
/// ([`Document::canvas_color`]).
pub(crate) fn canvas_color(doc: &Document) -> Rgba {
	doc.node(canvas_source(doc))
		.style
		.computed
		.color(Property::BackgroundColor)
}

impl Document {
	/// The canvas background color (the root's, else the body's), for hosts
	/// clearing the window or a capture under the document.
	pub fn canvas_color(&self) -> Rgba {
		canvas_color(self)
	}
}

/// Flags the painters whose repaint time ([`PaintCx::request_frame_at`]) has
/// come and asks for a frame at the earliest one still ahead.
pub(crate) fn wake_due(doc: &mut Document) {
	zoom_raster::poll(doc);
	if promote::due(doc) {
		// A promoted root's demotion is due: the next build demotes it.
		doc.paint.dirty = true;
	}
	if doc.paint.wakes.is_empty() {
		return;
	}
	let now = doc.now;
	let mut wakes = std::mem::take(&mut doc.paint.wakes);
	wakes.retain(|&(node, at)| {
		if at > now {
			return true;
		}
		if doc.nodes.contains_key(node) {
			doc.flag_paint(node, Dirty::PAINT | Dirty::CONTENT);
		}
		false
	});
	if !doc.occluded
		&& let Some(at) = wakes.iter().map(|&(_, at)| at).reduce(f64::min)
	{
		doc.wake_for_motion(at);
	}
	doc.paint.wakes = wakes;
}

/// Takes the nodes flagged for repaint (time-based ones included), returns
/// whether any were live, brings their cached looks up to date and
/// bumps generations for build `frame`: the node itself (unless only its
/// composite properties changed) and every ancestor (whose rasters contain
/// it), once each. Marks the fragment recordings showing them stale
/// (`stale_from`), once every generation is bumped: the ink that decides
/// whether a change reaches a windowed root's window is cached by
/// generation, so measuring it before a changed descendant's bump would
/// read that descendant as it was.
fn invalidate(doc: &mut Document, frame: u64) -> bool {
	let timed = std::mem::take(&mut doc.paint.timed);
	for &(id, scrollbar) in &timed.0 {
		if doc.nodes.contains_key(id) {
			doc.flag_paint_from(id, Dirty::PAINT | Dirty::CONTENT, scrollbar);
		}
	}
	doc.paint.timed = timed;
	// A recording made while a layer inside moved records again, with the
	// recordings around it up to the first barrier: the layer settles in it.
	let unsettled: smallvec::SmallVec<[NodeId; 4]> = doc
		.paint
		.fragments
		.get_mut()
		.iter_mut()
		.filter_map(|(&id, state)| std::mem::take(&mut state.unsettled).then_some(id))
		.collect();
	for id in unsettled {
		if doc.nodes.contains_key(id) {
			stale_fragments(doc, id);
		}
	}
	// The last build's list becomes the buffer the next one's collects in.
	let mut dirty = std::mem::take(&mut doc.paint.dirty_nodes);
	dirty.clear();
	std::mem::swap(&mut dirty, &mut doc.paint.flagged);
	let mut derived = look::Derived::default();
	dirty.retain(|&id| {
		let Some(n) = doc.nodes.get_mut(id) else {
			return false;
		};
		n.dirty.remove(Dirty::PAINT);
		look::refresh(n, &mut derived);
		if n.dirty.contains(Dirty::CONTENT) {
			n.paint.generation += 1;
			n.paint.bumped = frame;
		}
		true
	});
	drop(derived);
	for &id in &dirty {
		// Ancestors up from one whose `inner` this build bumped are bumped
		// already; one bumped for its own change may not be yet.
		let mut at = doc.nodes[id].parent;
		while let Some(p) = at {
			let pn = &mut doc.nodes[p];
			if pn.paint.inner_bumped == frame {
				break;
			}
			pn.paint.inner += 1;
			pn.paint.inner_bumped = frame;
			if pn.paint.bumped != frame {
				pn.paint.generation += 1;
				pn.paint.bumped = frame;
			}
			at = pn.parent;
		}
	}
	doc.paint.barriers.clear();
	let recordings =
		!doc.paint.fragments.get_mut().is_empty() || !doc.paint.lists.get_mut().is_empty();
	let mut skips = Skips::default();
	let had_paint = !dirty.is_empty();
	dirty.retain(|&id| {
		let n = &mut doc.nodes[id];
		let content = n.dirty.contains(Dirty::CONTENT);
		n.dirty.remove(Dirty::CONTENT);
		let scroll_only = std::mem::take(&mut n.paint.scroll_only);
		if recordings {
			stale_from(doc, id, content, frame, &mut skips);
		}
		!scroll_only
	});
	doc.paint.dirty_nodes = dirty;
	had_paint
}

/// What [`window_skip`] worked out during one `invalidate` call, within
/// which the tree, styles and geometry are fixed. Changes come in subtrees
/// (a list mounting rows, a pane restyled), whose nodes share the searches
/// up to their windowed root and mostly lie in boxes as far from its window
/// as the boxes holding them.
#[derive(Default)]
struct Skips {
	/// Where a search up from a node, the node included, ends: at the
	/// windowed root standing for its recorded window (with that window),
	/// or `None` at another fragment root, a `display: none` box or the top.
	/// Whether that root's recording is stale yet is asked afresh each time.
	roots:  Recent<Option<(NodeId, gfx::Rect)>>,
	/// Whether a boxed node's ink misses its windowed root's window.
	misses: Recent<bool>,
	/// The nodes a search passes, to note where it ended for each.
	path:   Vec<NodeId>,
}

/// Values a pass over many nodes worked out for some of them, in a fixed
/// number of slots by node index: a node's value evicts that of another
/// sharing its slot, which is then worked out again. Nodes made together
/// have neighbouring indices, so the parents the nodes of a subtree share
/// stay while it is walked, without hashing or growing a map.
struct Recent<T> {
	slots: Vec<Option<(NodeId, T)>>,
}

impl<T> Default for Recent<T> {
	fn default() -> Self {
		Self { slots: Vec::new() }
	}
}

impl<T: Copy> Recent<T> {
	/// Slots, allocated with the first value: a power of two.
	const SLOTS: usize = 1024;

	/// The value kept for `node`.
	fn get(&self, node: NodeId) -> Option<T> {
		match self.slots.get(Self::slot(node)) {
			Some(&Some((held, value))) if held == node => Some(value),
			_ => None,
		}
	}

	/// Keeps `value` for `node`.
	fn put(&mut self, node: NodeId, value: T) {
		if self.slots.is_empty() {
			self.slots.resize(Self::SLOTS, None);
		}
		self.slots[Self::slot(node)] = Some((node, value));
	}

	/// The slot of `node`: the low bits of its index.
	fn slot(node: NodeId) -> usize {
		use slotmap::Key as _;
		(node.data().as_ffi() as usize) & (Self::SLOTS - 1)
	}
}

/// The windowed root a search up from `start` (included) ends at, with its
/// recorded window (see [`Skips::roots`]).
fn windowed_root(
	doc: &Document,
	fragments: &HashMap<NodeId, Fragmented>,
	skips: &mut Skips,
	start: Option<NodeId>,
) -> Option<(NodeId, gfx::Rect)> {
	let mut path = std::mem::take(&mut skips.path);
	let mut at = start;
	let found = loop {
		let Some(node) = at else {
			break None;
		};
		if let Some(known) = skips.roots.get(node) {
			break known;
		}
		path.push(node);
		if let Some(state) = fragments.get(&node) {
			break state
				.window
				.filter(|_| state.windowed && state.last.is_some())
				.map(|window| (node, window));
		}
		let n = &doc.nodes[node];
		if convert::display_none(&n.style.computed) {
			break None;
		}
		at = n.parent;
	};
	for &node in &path {
		skips.roots.put(node, found);
	}
	path.clear();
	skips.path = path;
	found
}

/// Nearest windowed fragment root strictly above `id` whose recorded window
/// `id`'s ink cannot reach, so `stale_from` stops before it. What it finds
/// is memoized in `skips` for the `invalidate` call.
fn window_skip(doc: &Document, id: NodeId, skips: &mut Skips) -> Option<NodeId> {
	let (w, win) = {
		let fragments = doc.paint.fragments.borrow();
		if fragments.get(&id).is_some_and(|s| s.barrier.is_some()) {
			return None;
		}
		let (w, win) = windowed_root(doc, &fragments, skips, doc.nodes[id].parent)?;
		if fragments[&w].stale {
			return None;
		}
		(w, win)
	};

	let mut b = id;
	loop {
		if b == w {
			return None;
		}
		if doc.nodes[b].layout.has_box {
			break;
		}
		b = doc.nodes[b].parent?;
	}
	if let Some(misses) = skips.misses.get(b) {
		return misses.then_some(w);
	}
	let misses = inherits_miss(doc, skips, b, w) || ink_misses_window(doc, b, w, win);
	skips.misses.put(b, misses);
	misses.then_some(w)
}

/// Whether boxed node `b` misses windowed root `w`'s window because the box
/// it is placed in, below `w`, was found to: that box's ink holds `b`'s
/// (`emit::ink` unions its children's, mapped into its space, unless it
/// clips them on both axes or is an `svg` box), and the walk up from there
/// maps and filters both alike. `b` must not open a slot space or fall
/// under a reaching extension, which `ink_misses_window` never skips.
fn inherits_miss(doc: &Document, skips: &Skips, b: NodeId, w: NodeId) -> bool {
	let Some(p) = crate::layout::layout_parent(doc, b) else {
		return false;
	};
	if p == w || skips.misses.get(p) != Some(true) {
		return false;
	}
	// `p` must be the box above `b` in the tree, reaching it through boxless
	// nodes only, as its ink does.
	let mut at = doc.nodes[b].parent;
	loop {
		let Some(a) = at else {
			return false;
		};
		if a == p {
			break;
		}
		let n = &doc.nodes[a];
		if n.layout.has_box {
			return false;
		}
		at = n.parent;
	}
	let pn = &doc.nodes[p];
	let [clip_x, clip_y] = convert::overflow_clip(&pn.style.computed);
	(!clip_x || !clip_y)
		&& pn.tag() != Some(crate::Tag::Svg)
		&& !doc.anim.value_slots.forces_space(b)
		&& !crate::extension::affects_subtree(doc, b)
}

/// Whether the ink of boxed node `b`, mapped up into the border-box space of
/// windowed root `w` with the same filters and effect checks as the paint
/// walk, misses `w`'s recorded window `win`.
fn ink_misses_window(doc: &Document, b: NodeId, w: NodeId, win: gfx::Rect) -> bool {
	if crate::extension::affects_subtree(doc, w)
		|| crate::extension::affects_subtree(doc, b)
		|| doc.anim.value_slots.forces_space(b)
	{
		return false;
	}
	let finite =
		|r: gfx::Rect| r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite();
	let mut rect = emit::ink(doc, b);
	if !finite(rect) {
		return false;
	}
	let mut cur = b;
	loop {
		let (Some(parent), m) = geometry::to_parent(doc, cur) else {
			return false;
		};
		rect = geometry::map_rect(&m, &rect);
		if !finite(rect) {
			return false;
		}
		if parent == w {
			break;
		}
		if doc.anim.value_slots.forces_space(parent) || crate::extension::affects_subtree(doc, parent)
		{
			return false;
		}
		let pn = &doc.nodes[parent];
		rect = filters::filter_bounds(&pn.style.computed, pn.layout.width, pn.layout.height, rect);
		if !finite(rect) {
			return false;
		}
		cur = parent;
	}
	rect.is_empty() || rect.intersect(&win).is_empty()
}

/// Marks stale the fragment recordings repainted node `id` shows in, in
/// build `frame`: its own when it is a fragment root whose `content`
/// changed, and those of the roots above it up to the first barrier
/// ([`Fragmented::barrier`]), which records the change alone. The walk stops
/// at a barrier root, repainted itself or reached from inside, and lists it
/// in [`PaintState::barriers`]: whether the recording around it changes too
/// depends on where it is drawn and on the ink its subtree spills past its
/// border box (`emit::overflow_window`), known once the paint order is up
/// to date.
/// A `display: none` box above `id` ends the walk too: nothing under it
/// paints, so no recording around it shows the change, and showing it again
/// repaints that box itself (its own recording, when it is a root, is marked
/// for then). A change outside a windowed root's recorded window stops
/// before that root, leaving its recording and those around it as they are;
/// the window records it when it moves there. Walks from several nodes meet
/// once: above a node one walked past, the others' would mark the same.
fn stale_from(doc: &mut Document, id: NodeId, content: bool, frame: u64, skips: &mut Skips) {
	// A walk stopping below a windowed root meets those that went on above
	// it where they passed, and those that stopped below the same root (the
	// nearest fragment root above every node on its path) where they did.
	// A walk going on above passes the nodes of one that stopped, whose
	// recordings that one marked already.
	let full = WalkStamp::stale(frame);
	let windowed = WalkStamp::stale_windowed(frame);
	let walked = |doc: &Document, node: NodeId| doc.nodes[node].paint.walked.get();
	if walked(doc, id) == full {
		return;
	}
	// Above a node such a walk passed, no windowed root's recording is left
	// to spare: the walk marked it stale, or a `display: none` box hides
	// the change.
	let stop = match doc.nodes[id].parent {
		Some(parent) if walked(doc, parent) == full => None,
		_ => window_skip(doc, id, skips),
	};
	let stamp = if stop.is_some() { windowed } else { full };
	let PaintState { fragments, lists, barriers, .. } = &mut doc.paint;
	let fragments = fragments.get_mut();
	let lists = lists.get_mut();
	let mut at = Some(id);
	while let Some(node) = at {
		if stop == Some(node) {
			return;
		}
		let walked = *doc.nodes[node].paint.walked.get_mut();
		if walked == full || walked == stamp {
			return;
		}
		// A stamp promises the recordings at the node are marked: a root
		// whose content stayed is not, when the walk starts at it.
		let mut keep = true;
		if walked != windowed {
			if let Some(list) = lists.get_mut(&node) {
				list.stale = true;
			}
			if let Some(state) = fragments.get_mut(&node) {
				if node != id || content {
					state.stale = true;
				} else {
					keep = false;
				}
				if state.barrier.is_some() {
					// A change inside can move the ink the root's recording
					// covers past its border box, so where the recording
					// around it draws it: that one is checked too.
					if !barriers.contains(&node) {
						barriers.push(node);
					}
					return;
				}
			}
		}
		let n = &mut doc.nodes[node];
		if node != id && convert::display_none(&n.style.computed) {
			return;
		}
		if keep {
			*n.paint.walked.get_mut() = stamp;
		}
		at = n.parent;
	}
}

/// The paragraph whose paint item contains an inline-only capture.
fn capture_inline_owner(doc: &Document, node: NodeId) -> Option<NodeId> {
	if doc.node(node).layout.has_box {
		return None;
	}
	doc.inclusive_ancestors(node).skip(1).find(|&ancestor| {
		let layout = &doc.node(ancestor).layout;
		layout
			.inline
			.as_deref()
			.into_iter()
			.chain(&layout.anonymous)
			.any(|inline| {
				inline.span_rects(node).next().is_some()
					|| inline
						.spans
						.iter()
						.any(|&span| doc.inclusive_ancestors(span).any(|n| n == node))
			})
	})
}

/// Renders just the selected subtree into a transparent, tightly cropped
/// texture. Paint order and ancestor effect/clip chains are replayed from
/// the same plan as the main scene; no viewport pixels are copied.
pub(crate) fn capture_subtree(
	doc: &mut Document,
	node: NodeId,
	gpu: &gfx::Gpu,
	renderer: &mut gfx::Renderer,
) -> Result<(gfx::ImageLease, crate::snapshot::SnapshotInfo), crate::snapshot::SnapshotError> {
	capture_in(doc, node, None, gpu, renderer).map(|capture| (capture.image, capture.info))
}

/// A subtree raster ([`capture_in`]).
pub(crate) struct SubtreeRaster {
	/// The retained image.
	pub(crate) image:        gfx::ImageLease,
	/// Its capture geometry.
	pub(crate) info:         crate::snapshot::SnapshotInfo,
	/// The image's rect in `space`'s border-box coordinates (viewport
	/// coordinates without one).
	pub(crate) bounds:       gfx::Rect,
	/// Renderer images it samples and their versions, with a `space`.
	pub(crate) dependencies: Vec<(gfx::ImageId, Option<u64>)>,
}

/// [`capture_subtree`] in an optional destination-local capture `space`
/// ([`Document::capture_subtree_in`]), rasterized at the space's scale on
/// screen.
pub(crate) fn capture_in(
	doc: &mut Document,
	node: NodeId,
	space: Option<NodeId>,
	gpu: &gfx::Gpu,
	renderer: &mut gfx::Renderer,
) -> Result<SubtreeRaster, crate::snapshot::SnapshotError> {
	let subject = emit::Subject { node, field_overlays: false };
	let (scene, info, bounds) =
		with_capture_plan(doc, |doc, plan| subtree_scene(doc, plan, subject, space, gpu, renderer))?;
	let image = renderer.render_to_texture(
		gpu,
		&scene,
		&mut doc.fonts,
		info.pixel_size[0],
		info.pixel_size[1],
		info.scale,
		Rgba::TRANSPARENT,
	);
	let image = renderer.retire_image_on_drop(image);
	let mut dependencies = Vec::new();
	if space.is_some() {
		for image in scene.image_dependencies() {
			if !dependencies.iter().any(|(known, _)| *known == image) {
				dependencies.push((image, renderer.image_version(image)));
			}
		}
	}
	Ok(SubtreeRaster { image, info, bounds, dependencies })
}

/// All passes of one capture share the same settled geometry. Keep the
/// plan out of its cell while painters run, and restore it even on errors.
fn with_capture_plan<T>(
	doc: &mut Document,
	capture: impl FnOnce(&mut Document, &order::Plan) -> T,
) -> T {
	let mut plan = std::mem::take(doc.paint.order.plan.get_mut());
	let built = doc.paint.order.built.get();
	doc.paint.order.built.set(None);
	let key = update(doc, &mut plan, built, false);
	// A capture paints its subtree wherever it lies.
	settle(doc, &mut plan);
	let result = capture(doc, &plan);
	*doc.paint.order.plan.get_mut() = plan;
	doc.paint.order.built.set(key);
	result
}

/// The same cropped, transparent display list for a retained snapshot
/// and for a film's independently composited subject.
fn subtree_scene(
	doc: &mut Document,
	plan: &order::Plan,
	subject: emit::Subject,
	space: Option<NodeId>,
	gpu: &gfx::Gpu,
	renderer: &mut gfx::Renderer,
) -> Result<(gfx::Scene, crate::snapshot::SnapshotInfo, gfx::Rect), crate::snapshot::SnapshotError>
{
	use crate::snapshot::{SnapshotError, SnapshotInfo};
	let node = subject.node;
	if !doc.contains(node) {
		return Err(SnapshotError::SourceRemoved);
	}
	let inline_owner = capture_inline_owner(doc, node);
	let painted = plan.items.iter().any(|item| {
		matches!(item, order::Item::Box { node: candidate, .. }
			if doc.inclusive_ancestors(*candidate).any(|n| n == node)
				|| Some(*candidate) == inline_owner)
	});
	if !painted {
		return Err(SnapshotError::NoPaintBox);
	}
	let (local_bounds, to_viewport) = if let Some(owner) = inline_owner {
		let holder = doc.node(owner);
		let scroll = holder.painted_scroll(doc.scale);
		let mut local: Option<gfx::Rect> = None;
		for inline in holder
			.layout
			.inline
			.as_deref()
			.into_iter()
			.chain(&holder.layout.anonymous)
		{
			let mut include = |rect| {
				let rect = rect - scroll;
				local = Some(local.map_or(rect, |bounds| bounds.union(&rect)));
			};
			if inline.span_rects(node).next().is_some() {
				inline.span_rects(node).for_each(&mut include);
			} else {
				for &span in &inline.spans {
					if doc.inclusive_ancestors(span).any(|n| n == node) {
						inline.span_rects(span).for_each(&mut include);
					}
				}
			}
		}
		(
			crate::extension::ink_reach(doc, owner, local.unwrap_or_default()),
			geometry::to_viewport(doc, owner),
		)
	} else if doc.node(node).layout.has_box {
		(emit::ink(doc, node), geometry::to_viewport(doc, node))
	} else {
		// A boxless grouping element (e.g. display:contents) still captures
		// all of its descendant boxes, expressed in its nearest box's space.
		let owner = doc
			.inclusive_ancestors(node)
			.skip(1)
			.find(|&n| doc.node(n).layout.has_box)
			.unwrap_or_else(|| doc.root());
		let transform = geometry::to_viewport(doc, owner);
		let inverse = transform.inverse();
		let bounds = plan
			.items
			.iter()
			.filter_map(|item| {
				let order::Item::Box { node: child, .. } = *item else {
					return None;
				};
				doc.inclusive_ancestors(child).any(|n| n == node).then(|| {
					geometry::map_rect(
						&(inverse * geometry::to_viewport(doc, child)),
						&emit::ink(doc, child),
					)
				})
			})
			.reduce(|a, b| a.union(&b))
			.unwrap_or_default();
		(bounds, transform)
	};
	let mut bounds = geometry::map_rect(&to_viewport, &local_bounds);
	// Ancestor filters still affect the isolated subtree. Include their
	// spill in screen space without including their unrelated descendants.
	for ancestor in doc
		.inclusive_ancestors(node)
		.skip(1)
		.filter(|_| space.is_none())
	{
		let n = doc.node(ancestor);
		if convert::filter_list(&n.style.computed, Property::Filter).is_empty() {
			continue;
		}
		let transform = geometry::to_viewport(doc, ancestor);
		let local = geometry::map_rect(&transform.inverse(), &bounds);
		let filtered =
			filters::filter_bounds(&n.style.computed, n.layout.width, n.layout.height, local);
		bounds = geometry::map_rect(&transform, &filtered);
	}
	let align = |bounds: gfx::Rect, scale: f32| {
		if scale.is_finite() && scale > 0.0 {
			let x = (bounds.x * scale).floor() / scale;
			let y = (bounds.y * scale).floor() / scale;
			gfx::Rect::new(
				x,
				y,
				(bounds.right() * scale).ceil() / scale - x,
				(bounds.bottom() * scale).ceil() / scale - y,
			)
		} else {
			gfx::Rect::default()
		}
	};
	let viewport_bounds = align(bounds, doc.scale);
	let (to_capture, scale, capture_bounds) = if let Some(space) = space {
		let transform = geometry::to_viewport(doc, space);
		let inverse = transform.inverse();
		let node = doc.node(space);
		let scale = doc.scale
			* gfx::transform_scale(
				&transform,
				&gfx::Rect::new(0.0, 0.0, node.layout.width, node.layout.height),
			);
		let bounds = geometry::map_rect(&(inverse * to_viewport), &local_bounds);
		(inverse, scale, align(bounds, scale))
	} else {
		(stencil_math::Mat4::IDENTITY, doc.scale, viewport_bounds)
	};
	let pixel_size =
		[(capture_bounds.w * scale).round() as u32, (capture_bounds.h * scale).round() as u32];
	let limit = gpu.device.caps().max_texture_size;
	if ![capture_bounds.x, capture_bounds.y, capture_bounds.w, capture_bounds.h]
		.into_iter()
		.all(f32::is_finite)
		|| pixel_size.contains(&0)
		|| pixel_size.iter().any(|&n| n > limit)
	{
		return Err(SnapshotError::InvalidBounds);
	}
	let mut scene = gfx::Scene::new(stencil_color::Rgba8::TRANSPARENT);
	let mut crop = gfx::Layer::new(viewport_bounds);
	crop.transform = stencil_math::Mat4::from_translation(stencil_math::Vec3::new(
		-capture_bounds.x,
		-capture_bounds.y,
		0.0,
	)) * to_capture;
	crop.set_raster_grid(doc.scale, Vec2::ZERO);
	scene.push_layer(crop);
	replay_capture(
		doc,
		plan,
		gpu,
		renderer,
		&mut scene,
		emit::Capture::Only(subject),
		space.map(|_| viewport_bounds),
	);
	scene.pop_layer();
	let info = SnapshotInfo { local_bounds, viewport_bounds, to_viewport, scale, pixel_size };
	Ok((scene, info, capture_bounds))
}

/// Replays paint only: no frame advancement, callbacks, retained fragment
/// writes, or changes to the last window scene.
fn replay_capture(
	doc: &mut Document,
	plan: &order::Plan,
	gpu: &gfx::Gpu,
	renderer: &mut gfx::Renderer,
	scene: &mut gfx::Scene,
	capture: emit::Capture<'_>,
	local: Option<gfx::Rect>,
) {
	let corners = doc.paint.corners.filter(|_| local.is_none());
	if let Some(corners) = corners {
		let (rect, radii) = corners.shape(doc.viewport);
		if capture.root().is_none() {
			scene.fill(rect, radii, &gfx::Paint::Solid(corners.fill));
		}
		scene.push_clip(rect, radii);
	}
	let mut fonts = std::mem::take(&mut doc.fonts);
	let mut caches = std::mem::take(&mut doc.paint.caches);
	let mut timed = TimedPaint::default();
	{
		let mut emitter = emit::Emitter::new(
			doc,
			scene,
			&mut fonts,
			gpu,
			renderer,
			&mut caches,
			doc.paint.frame,
			&mut timed,
		);
		emitter.replay(plan, capture, local);
		if capture.root().is_none() {
			crate::input::paint_handles(emitter.doc, emitter.scene);
		}
	}
	if corners.is_some() {
		scene.pop_clip();
	}
	doc.fonts = fonts;
	doc.paint.caches = caches;
}

/// Publishes a slot overlay without letting the transient look memo pin
/// its previous computed snapshot through the copy-on-write update.
pub(crate) fn retick_slot_style(doc: &mut Document, node: NodeId) {
	if let Some(mut memo) = doc.nodes[node].paint.memo.take() {
		// Keep the memo's allocation, but let go of the published snapshot.
		memo.get_mut().0 = Rc::clone(&doc.nodes[node].style.base);
		crate::style::slot_restyle(doc, node);
		let n = &mut doc.nodes[node];
		*memo.get_mut() = (Rc::clone(&n.style.computed), look::Look::of(&n.style.computed));
		n.paint.memo = OnceCell::from(memo);
	} else {
		crate::style::slot_restyle(doc, node);
	}
}

/// Lists `node`, whose transform a value slot moved ([`crate::anim::slots`]),
/// for when the order's geometry is next read. Compositing the existing
/// scene can use the new transform without replaying that geometry.
pub(crate) fn slot_moved(doc: &Document, node: NodeId) {
	doc.node(node)
		.paint
		.queue(&mut doc.paint.order.changed.borrow_mut(), node);
	doc.paint.order.replay_slots.set(true);
}

/// Whether the ink of `node`, whose transform a value slot animates, still lies
/// within what its parents measured at the last emit
/// ([`emit::slot_contained`]).
pub(crate) fn slot_contained(doc: &Document, node: NodeId) -> bool {
	emit::slot_contained(doc, node)
}

/// Gives the renderer the current slot values and forgets released slots.
/// A full emit supplies its own current plan; otherwise use the stored one
/// and compose any deferred transform samples at the last emitted origins.
fn push_slots(doc: &mut Document, plan: Option<&order::Plan>, renderer: &mut gfx::Renderer) {
	let (plan, deferred) = match plan {
		Some(plan) => (plan, false),
		None => (&*doc.paint.order.plan.get_mut(), doc.paint.order.replay_slots.get()),
	};
	for id in doc.anim.value_slots.released.drain(..) {
		renderer.remove_slot(id);
	}
	let nodes = &doc.nodes;
	let scale = doc.scale;
	for (node, slot) in doc.anim.value_slots.iter_mut() {
		let Some(n) = nodes.get(node) else {
			continue;
		};
		let value = gfx::SlotValue {
			opacity:   slot
				.drives
				.opacity
				.then(|| convert::opacity(&n.style.computed)),
			transform: slot
				.drives
				.transform
				.then(|| plan.slot_transform(node, n, deferred, scale))
				.flatten(),
		};
		if slot.pushed != Some(value) {
			renderer.set_slot(slot.id, value);
			slot.pushed = Some(value);
		}
	}
	if let (Some(id), Some(node)) = (doc.paint.caret.id, doc.paint.caret.shown.get())
		&& doc.contains(node)
	{
		let opacity = crate::input::caret_opacity(doc, node);
		let caret = &mut doc.paint.caret;
		if caret.pushed != Some(opacity) {
			renderer.set_slot(id, gfx::SlotValue { opacity: Some(opacity), transform: None });
			caret.pushed = Some(opacity);
		}
	}
	doc.anim.value_slots.dirty = false;
}

/// Rebuilds [`PaintState::scene`], rasterizing and uploading images on first
/// use. `false` when nothing but value slots changed: the scene is kept as it
/// was and the renderer got the slots' new values.
pub(crate) fn build(doc: &mut Document, gpu: &gfx::Gpu, renderer: &mut gfx::Renderer) -> bool {
	let _span = tracing::trace_span!("display_list").entered();
	// Headless captures can build a scene after workers settle without
	// advancing the document clock.
	zoom_raster::poll(doc);
	let requested = doc.paint.dirty;
	doc.paint.frame += 1;
	let frame = doc.paint.frame;
	url_image::poll(doc);
	promote::sync(doc, frame);
	let had_paint = invalidate(doc, frame);
	crate::extension::prepare(doc, gpu, renderer);
	// Closed panes and the like: their canvases go now, not when they age.
	for id in doc.paint.removed_fragments.drain(..) {
		renderer.remove_fragment(id);
	}
	doc.paint.caches.retained.release(renderer);
	refresh_fragments(doc, renderer);
	doc.paint.dirty = false;
	// Only a frame that moved value slots and nothing else keeps the scene;
	// any other build (a forced one included) emits as before.
	let slots = &doc.anim.value_slots;
	if (slots.dirty || !slots.released.is_empty())
		&& !requested
		&& !had_paint
		&& doc.paint.fragment_requests.is_empty()
		&& !doc.capture_pending()
		&& doc.paint.emitted.is_some()
	{
		let built = doc.paint.order.built.get();
		let plan = doc.paint.order.plan.get_mut();
		let emitted = built.is_some_and(|k| doc.paint.emitted == Some((plan.items_id, k)));
		let defer = !doc.paint.order.replay_slots.get() || !plan.has_cross_space_placement();
		if emitted
			&& defer
			&& built == plan_key(doc)
			&& !doc.paint.fragments.get_mut().values().any(|s| s.stale)
		{
			push_slots(doc, None, renderer);
			return false;
		}

		// Placement across spaces may depend on a changing transform. Also
		// check the scene after updating for a changed key, as before.
		let mut plan = std::mem::take(doc.paint.order.plan.get_mut());
		let key = update(doc, &mut plan, built, true);
		let kept = key.is_some_and(|k| doc.paint.emitted == Some((plan.items_id, k)))
			&& !doc.paint.fragments.get_mut().values().any(|s| s.stale);
		*doc.paint.order.plan.get_mut() = plan;
		doc.paint.order.built.set(key);
		if kept {
			push_slots(doc, None, renderer);
			return false;
		}
	}
	if doc.input.focused.is_some() {
		doc.paint.caret.id.get_or_insert_with(gfx::SlotId::next);
	}
	let built = doc.paint.order.built.get();
	let mut scene = std::mem::replace(&mut doc.paint.scene, gfx::Scene::new(Rgba8::TRANSPARENT));
	// Out of the cell while painting: a painter hit-testing meanwhile
	// builds its own into the emptied one.
	let mut plan = std::mem::take(doc.paint.order.plan.get_mut());
	doc.paint.order.built.set(None);
	let mut caches = std::mem::take(&mut doc.paint.caches);
	let mut timed = std::mem::take(&mut doc.paint.timed);
	let mut fonts = std::mem::take(&mut doc.fonts);
	scene.clear(
		doc.paint
			.corners
			.map_or(Rgba8::TRANSPARENT, |corners| corners.fill.to_rgba8()),
	);
	timed.0.clear();
	let corners = doc.paint.corners.map(|c| (c.shape(doc.viewport), c.fill));
	if let Some(((rect, radii), fill)) = corners {
		scene.fill(rect, radii, &gfx::Paint::Solid(fill));
		scene.push_clip(rect, radii);
	}
	let key = update(doc, &mut plan, built, true);
	#[cfg(test)]
	if doc.paint.unculled {
		settle(doc, &mut plan);
	}
	// Painters this build leaves alone keep their repaint times.
	let wakes = std::mem::take(&mut doc.paint.wakes);
	let mut requests = std::mem::take(&mut doc.paint.fragment_requests);
	let mut results = std::mem::take(&mut doc.paint.fragment_results);
	let (animating, settling, wakes, counts) = {
		let mut e = emit::Emitter::new(
			doc,
			&mut scene,
			&mut fonts,
			gpu,
			renderer,
			&mut caches,
			frame,
			&mut timed,
		);
		e.wakes = wakes;
		e.run(&plan);
		// Selection handles paint over everything, where the selection is
		// after this frame's scrolling and layout.
		crate::input::paint_handles(e.doc, e.scene);
		// Requested recordings the window scene did not reference (shown
		// nowhere, or inside a reused recording).
		for &(ticket, node) in &requests {
			results.push((ticket, e.fragment_of(&plan, node)));
		}
		(e.animating, e.settling || e.resettling, std::mem::take(&mut e.wakes), e.counts)
	};
	requests.clear();
	doc.paint.fragment_requests = requests;
	doc.paint.fragment_results = results;
	doc.paint.rasters.finish(frame);
	doc.paint_counts.recorded = doc.paint_counts.recorded.saturating_add(counts.recorded);
	doc.paint_counts.reused = doc.paint_counts.reused.saturating_add(counts.reused);
	doc.paint_counts.chunks_recorded = doc
		.paint_counts
		.chunks_recorded
		.saturating_add(counts.chunks_recorded);
	doc.paint_counts.chunks_reused = doc
		.paint_counts
		.chunks_reused
		.saturating_add(counts.chunks_reused);
	if let Some(at) = wakes.iter().map(|&(_, at)| at).reduce(f64::min) {
		doc.wake_for_motion(at);
	}
	doc.paint.wakes = wakes;
	// A layer that moved settles on the next tick of the motion grid while
	// the document paces its animations (with its next paced sample, when
	// one comes), else at the next frame.
	let settle_at = settling
		.then(|| {
			doc.frame_policy()
				.next_tick(crate::anim::AnimClass::Motion, doc.now)
		})
		.flatten();
	if let Some(at) = settle_at {
		doc.wake_for_motion(at);
	}
	let animating = animating || (settling && settle_at.is_none());
	if corners.is_some() {
		scene.pop_clip();
	}
	caches
		.urls
		.evict(frame, |url| doc.has_resource_url_users(url));
	caches.masks.evict(renderer, frame);
	doc.fonts = fonts;
	let ps = &mut doc.paint;
	ps.scene = scene;
	ps.emitted = key.map(|k| (plan.items_id, k));
	ps.caches = caches;
	ps.animating = animating || !timed.0.is_empty() || ps.caches.urls.waiting();
	ps.dirty = ps.animating || settle_at.is_some();
	ps.timed = timed;
	push_slots(doc, Some(&plan), renderer);
	// Where each transform slot may move before an emit measures again.
	let transformed: Vec<NodeId> = doc.anim.value_slots.transformed().collect();
	for node in transformed {
		let allowance = emit::slot_allowance(doc, node);
		doc.anim.value_slots.allow(node, allowance);
	}
	let ps = &mut doc.paint;
	*ps.order.plan.get_mut() = plan;
	ps.order.built.set(key);
	true
}

#[cfg(test)]
mod tests {
	use crate::{ComputedStyle, Document, NodeId, Retention, Tag, css::Property, gfx};

	/// Renders the scene `doc` built last.
	fn render(doc: &mut Document, gpu: &gfx::Gpu, renderer: &mut gfx::Renderer) -> gfx::Image {
		let gfx::Size { w, h } = doc.viewport;
		let scale = doc.scale;
		let (scene, glyphs) = doc.last_frame();
		let (w, h) = ((w * scale) as u32, (h * scale) as u32);
		renderer.render_to_image(gpu, scene, glyphs, w, h, scale, stencil_color::Rgba::WHITE)
	}

	#[test]
	fn object_fit_places_images_centered_by_keyword() {
		use crate::css::Keyword as K;
		let bounds = gfx::Rect::new(10.0, 20.0, 300.0, 150.0);
		let fit = |k, natural| {
			let mut style = ComputedStyle::initial();
			style.set(Property::ObjectFit, crate::css::Value::Keyword(k));
			super::object_fit(&style, bounds, natural)
		};
		assert_eq!(fit(K::Fill, gfx::Size::new(10.0, 10.0)), bounds);
		assert_eq!(
			fit(K::Contain, gfx::Size::new(100.0, 100.0)),
			gfx::Rect::new(85.0, 20.0, 150.0, 150.0)
		);
		assert_eq!(
			fit(K::Contain, gfx::Size::new(400.0, 100.0)),
			gfx::Rect::new(10.0, 57.5, 300.0, 75.0)
		);
		assert_eq!(
			fit(K::Cover, gfx::Size::new(100.0, 100.0)),
			gfx::Rect::new(10.0, -55.0, 300.0, 300.0)
		);
		assert_eq!(fit(K::None, gfx::Size::new(40.0, 20.0)), gfx::Rect::new(140.0, 85.0, 40.0, 20.0));
		assert_eq!(
			fit(K::None, gfx::Size::new(600.0, 20.0)),
			gfx::Rect::new(-140.0, 85.0, 600.0, 20.0)
		);
		// `scale-down`: the smaller of `none` and `contain`.
		assert_eq!(
			fit(K::ScaleDown, gfx::Size::new(40.0, 20.0)),
			fit(K::None, gfx::Size::new(40.0, 20.0))
		);
		assert_eq!(
			fit(K::ScaleDown, gfx::Size::new(600.0, 600.0)),
			fit(K::Contain, gfx::Size::new(600.0, 600.0))
		);
		// No natural size: the box.
		assert_eq!(fit(K::Contain, gfx::Size::new(0.0, 10.0)), bounds);
	}

	#[test]
	fn object_position_resolves_animated_percentages_against_negative_spare_space() {
		use crate::css::{self, Keyword as K, Value};
		let mut style = ComputedStyle::initial();
		style.set(Property::ObjectFit, Value::Keyword(K::Cover));
		let p = Property::ObjectPosition;
		let start = css::parse_value(p, "right 10px bottom 20px").unwrap();
		let end = css::parse_value(p, "0% 50%").unwrap();
		style.set(p, css::interpolate(&start, &end, 0.5).unwrap());
		let bounds = gfx::Rect::new(10.0, 20.0, 300.0, 150.0);
		let image = super::object_fit(&style, bounds, gfx::Size::new(100.0, 100.0));
		assert_eq!(image, gfx::Rect::new(5.0, -102.5, 300.0, 300.0));
	}

	/// A replay recorded under light must not be served under dark, nor an
	/// opaque one under translucency: both change the resolved paint.
	#[test]
	fn paint_env_key_separates_scheme_and_reduced_transparency() {
		let mut doc = Document::new();
		doc.set_viewport(200.0, 100.0, 2.0);
		let key = |doc: &Document| {
			super::PaintEnvKey::new(doc, 2.0, gfx::Vec2::ZERO, gfx::Vec2::ZERO, 0, None)
		};
		let light = key(&doc);
		doc.set_color_scheme(crate::css::Scheme::Dark);
		let dark = key(&doc);
		assert_ne!(light, dark);
		doc.set_color_scheme(crate::css::Scheme::Light);
		assert_eq!(key(&doc), light);
		#[cfg(feature = "reduce-transparency")]
		{
			doc.set_reduced_transparency(true);
			let opaque = key(&doc);
			assert_ne!(opaque, light);
			doc.set_color_scheme(crate::css::Scheme::Dark);
			assert_ne!(key(&doc), opaque);
			assert_ne!(key(&doc), dark);
		}
	}

	/// A pane holding a row of text and a box beside it; returns the pane,
	/// its row and the box.
	fn fragment_page(doc: &mut Document) -> [NodeId; 3] {
		let errors = doc.add_sheet(
			"t.css",
			"body{margin:0;font:14px/20px sans-serif}
			.pane{position:absolute;left:10px;top:20px;width:200px;height:100px;overflow:hidden;
				background:#eee;box-shadow:0 2px 8px #0004}
			.side{position:absolute;left:250px;top:20px;width:100px;height:100px;background:#abc}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		doc.set_viewport(400.0, 300.0, 2.0);
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.add_class(pane, "pane");
		doc.append(body, pane);
		let row = doc.create(Tag::Div);
		doc.append_text(row, "inside");
		doc.append(pane, row);
		let side = doc.create(Tag::Div);
		doc.add_class(side, "side");
		doc.append(body, side);
		[pane, row, side]
	}

	/// Fragment references at the top of the scene `doc` built last.
	fn references(doc: &Document) -> usize {
		format!("{:?}", doc.paint.scene)
			.matches("Fragment { rect")
			.count()
	}

	/// A fragment root records its subtree on its first paint, references
	/// that recording while only things outside it change, records a new
	/// version of the same canvas once something inside changes, paints
	/// inline again once turned off, and draws into the same canvas with a
	/// newer version once turned on again.
	#[test]
	fn fragment_roots_record_again_only_when_something_inside_changes() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, row, side] = fragment_page(&mut doc);
		doc.set_retention(pane, Retention::FRAGMENT);
		let mut paint = |doc: &mut Document, t: f64| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, 0.0), (1, 0));
		let first = doc
			.fragment(pane)
			.expect("the first paint records the pane");
		assert_eq!((first.size.w, first.size.h), (200.0, 100.0));
		assert_eq!(references(&doc), 1);
		assert_eq!(paint(&mut doc, 16.0), (0, 1), "nothing changed");
		doc.style(side).text(Property::BackgroundColor, "#f00");
		assert_eq!(paint(&mut doc, 32.0), (0, 1), "only a box outside the pane changed");
		let reused = doc.fragment(pane).expect("still recorded");
		assert!(std::sync::Arc::ptr_eq(&first, &reused));
		doc.set_text(row, "changed");
		assert_eq!(paint(&mut doc, 48.0), (1, 0), "a row inside the pane changed");
		let second = doc.fragment(pane).expect("recorded again");
		assert_eq!((second.id, second.version), (first.id, first.version + 1));
		assert_eq!(references(&doc), 1);
		doc.set_retention(pane, Retention::NONE);
		assert_eq!(paint(&mut doc, 64.0), (0, 0));
		assert!(doc.fragment(pane).is_none());
		assert_eq!(references(&doc), 0, "the pane paints inline again");
		doc.set_retention(pane, Retention::FRAGMENT);
		assert_eq!(paint(&mut doc, 80.0), (1, 0), "turned on again, it records afresh");
		let third = doc.fragment(pane).expect("recorded once more");
		assert_eq!(
			(third.id, third.version),
			(first.id, second.version + 1),
			"the renderer finds its canvas and replans it"
		);
		assert_eq!(references(&doc), 1);
	}

	/// A blank retained fragment root nested inside another retained fragment
	/// root must keep its fragment reference in the outer recording so content
	/// appended or unhidden inside it later still renders through the barrier
	/// across every FRAGMENT/WINDOWED nesting combination.
	#[test]
	fn nested_blank_fragment_root_renders_content_added_later() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		for outer_ret in [Retention::FRAGMENT, Retention::WINDOWED] {
			for inner_ret in [Retention::FRAGMENT, Retention::WINDOWED] {
				for mode in ["append", "unhide"] {
					let mut renderer = gfx::Renderer::new(&gpu);
					let mut doc = Document::new();
					let errors = doc.add_sheet(
						"t.css",
						"body{margin:0}
						.outer{position:absolute;left:0;top:0;width:120px;height:120px;
							overflow:hidden;background:#eee}
						.inner{position:absolute;left:10px;top:10px;width:80px;height:80px;
							overflow:hidden}
						.box{width:50px;height:50px;background:#ff0000}",
					);
					assert!(errors.is_empty(), "{errors:?}");
					doc.set_viewport(120.0, 120.0, 1.0);
					let body = doc.body();
					let outer = doc.create(Tag::Div);
					doc.add_class(outer, "outer");
					doc.append(body, outer);
					let inner = doc.create(Tag::Div);
					doc.add_class(inner, "inner");
					doc.append(outer, inner);
					let hidden = if mode == "unhide" {
						let child = doc.create(Tag::Div);
						doc.add_class(child, "box");
						doc.style(child).text(Property::Visibility, "hidden");
						doc.append(inner, child);
						Some(child)
					} else {
						None
					};
					doc.set_retention(outer, outer_ret);
					doc.set_retention(inner, inner_ret);

					doc.update(0.0);
					doc.scene(&gpu, &mut renderer);
					let before = render(&mut doc, &gpu, &mut renderer);
					let sample = |img: &gfx::Image| img.pixels[30 * 120 + 30].rgb();
					assert_eq!(
						sample(&before),
						stencil_color::Rgb8([0xee, 0xee, 0xee]),
						"{outer_ret:?}/{inner_ret:?}/{mode}: blank inner starts transparent over outer"
					);

					if let Some(child) = hidden {
						doc.style(child).text(Property::Visibility, "visible");
					} else {
						let child = doc.create(Tag::Div);
						doc.add_class(child, "box");
						doc.append(inner, child);
					}
					doc.update(16.0);
					doc.scene(&gpu, &mut renderer);
					let after = render(&mut doc, &gpu, &mut renderer);
					assert_eq!(
						sample(&after),
						stencil_color::Rgb8([0xff, 0x00, 0x00]),
						"{outer_ret:?}/{inner_ret:?}/{mode}: nested blank fragment renders later content"
					);
				}
			}
		}
	}

	#[test]
	fn recording_keeps_clean_runs_and_layers_when_another_row_changes() {
		struct Image(super::ImageKey);
		impl crate::Painted for Image {
			fn paint(&mut self, cx: &mut crate::PaintCx<'_>) {
				if let Some(image) = cx.image(self.0) {
					cx.scene.image(
						cx.content.raw(),
						gfx::Radii::ZERO,
						image,
						1.0,
						gfx::Sampling::Linear,
					);
				}
			}
		}
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, row, _] = fragment_page(&mut doc);
		assert!(
			doc.add_sheet(
				"lists.css",
				".strip{overflow:hidden;width:180px;height:30px;border-radius:7px}
					.cell{height:10px;font:10px/10px sans-serif}
					.cell:last-child{margin-top:100px}
					.effect{position:relative;opacity:.7}",
			)
			.is_empty()
		);
		let [cell, _] = [false, true].map(|layered| {
			let strip = doc.create(Tag::Div);
			doc.add_class(strip, "strip");
			if layered {
				doc.add_class(strip, "effect");
			}
			doc.append(pane, strip);
			for text in ["one", "two", "three", "clipped"] {
				let cell = doc.create(Tag::Div);
				doc.add_class(cell, "cell");
				doc.append_text(cell, text);
				doc.append(strip, cell);
			}
			doc.children(strip)[0]
		});
		let image = doc.add_image_for(cell, gfx::ImageData {
			width:  1,
			height: 1,
			format: gfx::ImageFormat::Rgba8Premul,
			bytes:  vec![0, 0, 0, 255],
		});
		doc.set_painted(cell, Image(image));
		doc.set_retention(pane, Retention::FRAGMENT);
		let mut paint = |doc: &mut Document, t| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			doc.take_paint_counts()
		};
		let counts = paint(&mut doc, 0.0);
		assert!(counts.chunks_recorded >= 2, "{counts:?}");
		assert_eq!(counts.chunks_reused, 0);
		let first = doc.fragment(pane).expect("the pane recorded");

		doc.set_text(row, "changed");
		let counts = paint(&mut doc, 16.0);
		assert_eq!(counts.recorded, 1);
		assert_eq!(counts.chunks_recorded, 0);
		assert!(counts.chunks_reused >= 2, "{counts:?}");
		let cached = doc.fragment(pane).expect("the pane recorded again");
		assert_ne!(format!("{:?}", first.scene), format!("{:?}", cached.scene));

		doc.paint.uncached = true;
		doc.mark_repaint(pane);
		let counts = paint(&mut doc, 16.0);
		assert_eq!(counts.recorded, 1);
		assert_eq!((counts.chunks_recorded, counts.chunks_reused), (0, 0));
		let direct = doc.fragment(pane).expect("the pane recorded directly");
		assert_eq!(format!("{:?}", cached.scene), format!("{:?}", direct.scene));

		doc.paint.uncached = false;
		doc.update_image(image, gfx::ImageRegion { x: 0, y: 0, width: 1, height: 1 }, &[255; 4], 4);
		let counts = paint(&mut doc, 32.0);
		assert_eq!(counts.recorded, 1, "the fragment sampled the changed image");
		assert_eq!(counts.chunks_recorded, 1, "the run sampling the image cannot be reused");
		assert!(counts.chunks_reused > 0, "the layer without the image remains current");
	}

	/// A fragment root inside another records a change inside it alone: the
	/// recording around it is kept and shows its newest recording, painting
	/// like a page painted afresh. Moved, it is recorded around again.
	#[test]
	fn nested_fragment_roots_record_changes_inside_alone() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, row, _] = fragment_page(&mut doc);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.set_retention(row, Retention::FRAGMENT);
		let paint = |doc: &mut Document, renderer: &mut gfx::Renderer, t: f64| {
			doc.update(t);
			doc.scene(&gpu, renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, &mut renderer, 0.0), (2, 0));
		let kept = doc.fragment(pane).expect("the pane records");
		doc.set_text(row, "changed");
		assert_eq!(paint(&mut doc, &mut renderer, 16.0), (1, 1), "the row records alone");
		let pane_now = doc.fragment(pane).expect("still recorded");
		assert!(std::sync::Arc::ptr_eq(&kept, &pane_now), "the pane's recording is kept");
		let ours = render(&mut doc, &gpu, &mut renderer);
		let mut fresh = Document::new();
		let [fresh_pane, fresh_row, _] = fragment_page(&mut fresh);
		fresh.set_retention(fresh_pane, Retention::FRAGMENT);
		fresh.set_retention(fresh_row, Retention::FRAGMENT);
		fresh.set_text(fresh_row, "changed");
		let mut fresh_renderer = gfx::Renderer::new(&gpu);
		fresh.update(0.0);
		fresh.scene(&gpu, &mut fresh_renderer);
		assert!(
			ours == render(&mut fresh, &gpu, &mut fresh_renderer),
			"the kept pane shows the row's newest recording"
		);
		doc.style(row).set(Property::MarginTop, 10.0);
		assert_eq!(
			paint(&mut doc, &mut renderer, 32.0),
			(2, 0),
			"moved, the row is recorded around again"
		);
	}

	#[test]
	fn simultaneous_repaints_reach_past_a_clean_nested_fragment() {
		use std::array;

		use stencil_color::Rgb8;

		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		doc.set_viewport(32.0, 32.0, 1.0);
		let errors = doc.add_sheet("t.css", "body{margin:0}.swatch{height:16px;background:#fff}");
		assert!(errors.is_empty(), "{errors:?}");

		let mut parent = doc.body();
		let [_, panel, _, inner] = array::from_fn(|_| {
			let root = doc.create(Tag::Div);
			doc.append(parent, root);
			doc.set_retention(root, Retention::FRAGMENT);
			parent = root;
			root
		});
		// Two stacked swatches: the upper one is behind a clean intermediate
		// recording, the lower one belongs to the panel's own recording.
		let swatches = [inner, panel].map(|root| {
			let swatch = doc.create(Tag::Div);
			doc.add_class(swatch, "swatch");
			doc.append(root, swatch);
			swatch
		});
		let mut paint = |doc: &mut Document, time| {
			doc.update(time);
			doc.scene(&gpu, &mut renderer);
			let image = render(doc, &gpu, &mut renderer);
			[8, 24].map(|y| image.pixels[y * 32 + 16].rgb())
		};
		assert_eq!(paint(&mut doc, 0.0), [Rgb8::WHITE; 2]);
		for swatch in swatches {
			doc.style(swatch).text(Property::BackgroundColor, "#000");
		}
		assert_eq!(paint(&mut doc, 16.0), [Rgb8::BLACK; 2]);
	}

	/// A barrier root restyled only inside its border box (its background)
	/// keeps the recording around it; one restyled where the recording around
	/// it draws (an outer shadow) records it again.
	#[test]
	fn barrier_roots_restyled_inside_keep_the_recording_around() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, row, _] = fragment_page(&mut doc);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.set_retention(row, Retention::FRAGMENT);
		let paint = |doc: &mut Document, renderer: &mut gfx::Renderer, t: f64| {
			doc.update(t);
			doc.scene(&gpu, renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, &mut renderer, 0.0), (2, 0));
		let kept = doc.fragment(pane).expect("the pane records");
		doc.style(row).text(Property::BackgroundColor, "#f00");
		assert_eq!(paint(&mut doc, &mut renderer, 16.0), (1, 1), "the row records alone");
		let pane_now = doc.fragment(pane).expect("still recorded");
		assert!(std::sync::Arc::ptr_eq(&kept, &pane_now), "the pane's recording is kept");
		doc.style(row).text(Property::BoxShadow, "0 0 4px #000");
		assert_eq!(
			paint(&mut doc, &mut renderer, 32.0),
			(2, 0),
			"the pane draws the row's outer shadow"
		);
	}

	/// A repaint under a `display: none` box shows nowhere: the recording
	/// around it is kept. Shown again, the box paints with what changed.
	#[test]
	fn repaints_under_a_hidden_box_keep_the_recording_around() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, row, _] = fragment_page(&mut doc);
		let cell = doc.create(Tag::Div);
		doc.append_text(cell, "cell");
		doc.append(row, cell);
		doc.set_retention(pane, Retention::FRAGMENT);
		let mut paint = |doc: &mut Document, t: f64| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, 0.0), (1, 0));
		doc.style(row).text(Property::Display, "none");
		assert_eq!(paint(&mut doc, 16.0), (1, 0), "the row left the pane");
		let kept = doc.fragment(pane).expect("recorded");
		doc.style(cell).text(Property::BackgroundColor, "#f00");
		assert_eq!(paint(&mut doc, 32.0), (0, 1), "nothing under the hidden row paints");
		let now = doc.fragment(pane).expect("still recorded");
		assert!(std::sync::Arc::ptr_eq(&kept, &now), "the pane's recording is kept");
		doc.style(row).text(Property::Display, "block");
		assert_eq!(paint(&mut doc, 48.0), (1, 0), "shown again, the row paints the cell's change");
	}

	/// A clipped pane holding a host placed at `top` with a hundred rows of
	/// text, recorded as a windowed fragment; returns the host and the rows.
	fn windowed_page(doc: &mut Document, top: f32) -> [NodeId; 2] {
		let errors = doc.add_sheet(
			"t.css",
			"body{margin:0;font:14px/20px sans-serif}
			.pane{position:absolute;left:10px;top:20px;width:200px;height:100px;overflow:hidden}
			.host{position:absolute;left:0;right:0}
			.rows{background:#eee}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		doc.set_viewport(400.0, 300.0, 2.0);
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.add_class(pane, "pane");
		doc.append(body, pane);
		let host = doc.create(Tag::Div);
		doc.add_class(host, "host");
		doc.style(host).set(Property::Top, top);
		doc.append(pane, host);
		let rows = doc.create(Tag::Div);
		doc.add_class(rows, "rows");
		doc.append(host, rows);
		for i in 0..100 {
			let row = doc.create(Tag::Div);
			doc.append_text(row, &format!("row {i}"));
			doc.append(rows, row);
		}
		doc.set_retention(rows, Retention::WINDOWED);
		[host, rows]
	}

	/// Moving the host of a tall windowed fragment by layout places its
	/// recording anew while its window covers what shows (nothing inside is
	/// painted again), records again once what shows moves past it, and
	/// paints like a page painted afresh at the final place.
	#[test]
	fn moved_windowed_fragments_are_placed_not_recorded() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [host, rows] = windowed_page(&mut doc, 0.0);
		let mut paint = |doc: &mut Document, t: f64| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, 0.0), (1, 0));
		// The first recording holds what shows; the first move grows it.
		doc.style(host).set(Property::Top, -10.0);
		assert_eq!(paint(&mut doc, 16.0), (1, 0), "the shown part left the first window");
		let grown = doc.fragment(rows).expect("recorded");
		assert!(grown.size.h < 2000.0, "the window holds {:?} of the rows", grown.size);
		for (i, top) in [-30.2, -60.3, -40.0].into_iter().enumerate() {
			doc.style(host).set(Property::Top, top);
			let t = 32.0 + 16.0 * f64::from(u8::try_from(i).unwrap_or(0));
			assert_eq!(paint(&mut doc, t), (0, 1), "moved to {top} inside the window");
		}
		let kept = doc.fragment(rows).expect("still recorded");
		assert!(std::sync::Arc::ptr_eq(&grown, &kept));
		assert_eq!(references(&doc), 1);
		doc.style(host).set(Property::Top, -1200.0);
		assert_eq!(paint(&mut doc, 96.0), (1, 0), "moved past the window");
		let ours = render(&mut doc, &gpu, &mut renderer);
		let mut fresh = Document::new();
		windowed_page(&mut fresh, -1200.0);
		let mut fresh_renderer = gfx::Renderer::new(&gpu);
		fresh.update(0.0);
		fresh.scene(&gpu, &mut fresh_renderer);
		assert!(
			ours == render(&mut fresh, &gpu, &mut fresh_renderer),
			"the moved recording paints like a fresh one"
		);
	}

	/// Collapsing space above a bottom-pinned transcript moves the host
	/// and the rows inside it in opposite directions. A stationary line
	/// must stay on the same device pixels throughout the reflow.
	#[test]
	fn windowed_reflow_keeps_pinned_rows_still() {
		let Ok(gpu) = gfx::Gpu::new() else { return };
		let mut renderer = gfx::Renderer::new(&gpu);
		for scale in [1.0, 2.0] {
			let mut doc = Document::new();
			let [host, rows] = windowed_page(&mut doc, 0.0);
			doc.set_viewport(240.0, 140.0, scale);
			let mut frame = |padding: f32, time| {
				doc.style(rows).set(Property::PaddingTop, padding);
				doc.style(host).set(Property::Top, -1899.7 - padding);
				doc.update(time);
				doc.scene(&gpu, &mut renderer);
				render(&mut doc, &gpu, &mut renderer)
			};
			let pinned = frame(20.0, 0.0);
			for (i, padding) in (1..).zip([12.6, 8.3, 4.7, 0.0]) {
				let image = frame(padding, f64::from(i) * 16.0);
				assert!(image == pinned, "pinned rows shifted at {padding}px, {scale}x");
			}
		}
	}

	/// Restyling a row outside a windowed root's recorded window keeps the
	/// recording; restyling a row inside the window records it again.
	#[test]
	fn windowed_root_skips_repaints_outside_its_window() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [_host, rows] = windowed_page(&mut doc, 0.0);
		let mut paint = |doc: &mut Document, t: f64| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, 0.0), (1, 0));
		let kept = doc.fragment(rows).expect("recorded");
		let outside = doc.children(rows)[80];
		doc.style(outside).text(Property::BackgroundColor, "#c33");
		assert_eq!(paint(&mut doc, 16.0), (0, 1), "outside row keeps the recording");
		let now = doc.fragment(rows).expect("still recorded");
		assert!(std::sync::Arc::ptr_eq(&kept, &now));
		let inside = doc.children(rows)[1];
		doc.style(inside).text(Property::BackgroundColor, "#3c3");
		assert_eq!(paint(&mut doc, 32.0), (1, 0), "inside row records again");
	}

	/// Repaints throughout boxes nested in rows outside a windowed root's
	/// window keep its recording, the rows holding them found outside once
	/// for all; a box placed from such a row back into the window records it
	/// again, and paints like a page painted afresh.
	#[test]
	fn windowed_root_skips_nested_repaints_outside_its_window() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let page = |doc: &mut Document| {
			let [_, rows] = windowed_page(doc, 0.0);
			let mut nested = Vec::new();
			for &row in &doc.children(rows).to_vec()[60..] {
				let mut at = row;
				for _ in 0..4 {
					let inner = doc.create(Tag::Div);
					doc.append_text(inner, "nested");
					doc.append(at, inner);
					nested.push(inner);
					at = inner;
				}
			}
			let far = doc.children(rows)[90];
			let reach = doc.create(Tag::Div);
			doc.style(reach).text(Property::Position, "relative");
			doc.style(reach).text(Property::Height, "10px");
			doc.append(far, reach);
			doc.update(0.0);
			// Back up into the top of the window.
			let top = doc.rect(rows).raw().y - doc.rect(reach).raw().y + 10.0;
			doc.style(reach).set(Property::Top, top);
			(nested, reach)
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let (nested, reach) = page(&mut doc);
		let mut paint = |doc: &mut Document, t: f64| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, 0.0), (1, 0));
		for &inner in &nested {
			doc.style(inner).text(Property::Color, "#c33");
		}
		assert_eq!(paint(&mut doc, 16.0), (0, 1), "nested repaints outside keep the recording");
		doc.style(reach).text(Property::BackgroundColor, "#3c3");
		assert_eq!(paint(&mut doc, 32.0), (1, 0), "a box placed into the window records again");
		let ours = render(&mut doc, &gpu, &mut renderer);
		let mut fresh = Document::new();
		let (fresh_nested, fresh_reach) = page(&mut fresh);
		for &inner in &fresh_nested {
			fresh.style(inner).text(Property::Color, "#c33");
		}
		fresh
			.style(fresh_reach)
			.text(Property::BackgroundColor, "#3c3");
		let mut fresh_renderer = gfx::Renderer::new(&gpu);
		fresh.update(0.0);
		fresh.scene(&gpu, &mut fresh_renderer);
		assert!(
			ours == render(&mut fresh, &gpu, &mut fresh_renderer),
			"the recording paints the placed box like a fresh page"
		);
	}

	/// A skipped repaint outside a windowed root's window does not stamp
	/// shared ancestors below the root, so a simultaneous repaint inside the
	/// window still reaches the root and updates its pixels.
	#[test]
	fn windowed_root_simultaneous_outside_and_inside_repaints() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [_, rows] = windowed_page(&mut doc, -1600.0);
		let items = doc.children(rows).to_vec();
		let wrap = doc.create(Tag::Div);
		doc.append(rows, wrap);
		for item in items {
			doc.append(wrap, item);
		}
		let paint = |doc: &mut Document, renderer: &mut gfx::Renderer, t: f64| {
			doc.update(t);
			doc.scene(&gpu, renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, &mut renderer, 0.0), (1, 0));
		let before = render(&mut doc, &gpu, &mut renderer);
		let outside = doc.children(wrap)[1];
		let inside = doc.children(wrap)[81];
		doc.style(outside).text(Property::BackgroundColor, "#c33");
		doc.style(inside).text(Property::BackgroundColor, "#3c3");
		assert_eq!(
			paint(&mut doc, &mut renderer, 16.0),
			(1, 0),
			"inside repaint reaches the windowed root"
		);
		let after = render(&mut doc, &gpu, &mut renderer);
		assert!(before != after, "rendered pixels show the inside change");
	}

	/// After an outside repaint was skipped, moving the host so that row
	/// enters the window records again and renders like a fresh document.
	#[test]
	fn windowed_root_records_skipped_change_when_moved_into_view() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [host, rows] = windowed_page(&mut doc, 0.0);
		let mut paint = |doc: &mut Document, t: f64| {
			doc.update(t);
			doc.scene(&gpu, &mut renderer);
			let counts = std::mem::take(&mut doc.paint_counts);
			(counts.recorded, counts.reused)
		};
		assert_eq!(paint(&mut doc, 0.0), (1, 0));
		let outside = doc.children(rows)[80];
		doc.style(outside).text(Property::BackgroundColor, "#c33");
		assert_eq!(paint(&mut doc, 16.0), (0, 1), "outside change is skipped");
		doc.style(host).set(Property::Top, -1600.0);
		assert_eq!(paint(&mut doc, 32.0), (1, 0), "moving to the row records again");
		let ours = render(&mut doc, &gpu, &mut renderer);
		let mut fresh = Document::new();
		let [_, fresh_rows] = windowed_page(&mut fresh, -1600.0);
		let fresh_outside = fresh.children(fresh_rows)[80];
		fresh
			.style(fresh_outside)
			.text(Property::BackgroundColor, "#c33");
		let mut fresh_renderer = gfx::Renderer::new(&gpu);
		fresh.update(0.0);
		fresh.scene(&gpu, &mut fresh_renderer);
		assert!(
			ours == render(&mut fresh, &gpu, &mut fresh_renderer),
			"the moved recording paints the previously skipped change like a fresh one"
		);
	}

	/// `record_fragment_then` answers a removed node at once and the others
	/// after the next paint: a pane its own transform moves out of the window
	/// with its recording, a node without a box with `NoPaintBox`.
	#[test]
	fn requested_recordings_reach_their_callbacks() {
		use std::{cell::RefCell, rc::Rc, sync::Arc};

		use crate::{Document, snapshot::SnapshotError};

		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let got: Rc<RefCell<Vec<Result<Arc<gfx::Fragment>, SnapshotError>>>> =
			Rc::new(RefCell::new(Vec::new()));
		let [pane, _, side] = fragment_page(&mut doc);
		doc.style(pane)
			.text(Property::Transform, "translateX(-30000px)");
		let boxless = doc.create(Tag::Div);
		doc.style(boxless).text(Property::Display, "none");
		let body = doc.body();
		doc.append(body, boxless);
		for node in [pane, boxless] {
			let out = got.clone();
			doc.record_fragment_then(node, move |_, result| out.borrow_mut().push(result));
		}
		doc.remove(side);
		let out = got.clone();
		doc.record_fragment_then(side, move |_, result| out.borrow_mut().push(result));
		assert!(doc.has_callbacks() && doc.needs_paint());
		assert!(!doc.capture_pending(), "the window's next paint records them");
		doc.update(0.0);
		doc.run_callbacks();
		assert!(
			matches!(got.borrow().as_slice(), [Err(SnapshotError::SourceRemoved)]),
			"{:?}",
			got.borrow()
		);
		doc.scene(&gpu, &mut renderer);
		doc.run_callbacks();
		let recorded = got.borrow();
		let [_, Ok(fragment), Err(SnapshotError::NoPaintBox)] = recorded.as_slice() else {
			panic!("{:?}", *recorded);
		};
		assert_eq!((fragment.size.w, fragment.size.h), (200.0, 100.0));
		let latest = doc.fragment(pane).expect("the pane is a fragment root now");
		assert!(Arc::ptr_eq(fragment, &latest));
		drop(recorded);
		assert!(!doc.has_callbacks());
	}
}
