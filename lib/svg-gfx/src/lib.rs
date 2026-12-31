//! Parsed SVG display lists. Ordinary paths, clips, masks and pattern tiles
//! stay vector until the renderer chooses its final device scale. Filters
//! and blend modes run on the GPU, with standalone noise cached at draw scale.

use std::{ops::Range, sync::Arc};

use deferred::Raster;
use parking_lot::Mutex;
use stencil_color::{Rgb8, Rgba};
use stencil_gfx::{
	BlendMode, Edges, FillRule, FilterOp, Layer, Paint, Path, PathBuilder, PreparedStroke, Scene,
	Stop, prepare_stroke, stretch,
};
use stencil_math::{Affine2, Mat4, Rect, Size, Vec2, Vec4};
use stencil_path::StrokeStyle;
use stencil_svg::{self as svg, Color, FilterImageKind, ImageKind, Node, Tree, eval::GradientKind};

mod deferred;
pub mod emit;
#[cfg(test)]
mod tests;

/// Replacement paints assigned to all shapes or indexed in reveal order.
#[derive(Clone, Copy, Debug)]
pub enum TintPaints<'a> {
	/// Applies the same path-local paint to every shape.
	All(&'a Paint),
	/// Uses each shape's path-local paint, leaving entries beyond the slice
	/// untinted.
	PerShape(&'a [Paint]),
}

/// A host's replacement paints and which parts of each shape take them.
#[derive(Clone, Copy, Debug)]
pub struct Tint<'a> {
	/// The replacement paints to use while keeping each brush's authored
	/// opacity.
	pub paints:       TintPaints<'a>,
	/// Replaces only strokes, leaving fills in their own paint.
	pub strokes_only: bool,
}

/// The colors and stroke widths a retained drawing takes from its host.
#[derive(Clone, Copy, Debug)]
pub struct Look<'a> {
	/// The value of `currentColor` where the document does not supply its own
	/// `color`.
	pub current:      Rgba,
	/// Optional replacement for ordinary path paint, retaining its authored
	/// opacity.
	pub tint:         Option<Tint<'a>>,
	/// Replaces vector stroke widths in local units; images keep their authored
	/// widths.
	pub stroke_width: Option<f32>,
}

impl Default for Look<'_> {
	fn default() -> Self {
		Self { current: Rgba::BLACK, tint: None, stroke_width: None }
	}
}

impl<'a> Look<'a> {
	const fn untinted(self) -> Self {
		Self { tint: None, ..self }
	}

	fn tint_for(&self, shape: u32, stroke: bool) -> Option<&'a Paint> {
		let tint = self.tint?;
		if tint.strokes_only && !stroke {
			return None;
		}
		match tint.paints {
			TintPaints::All(paint) => Some(paint),
			TintPaints::PerShape(paints) => paints.get(shape as usize),
		}
	}
}

/// A parsed SVG converted once into immutable retained drawing operations.
///
/// Blend modes see only the drawing's own content. Construction needs no
/// GPU context and the result can be shared across threads. One-off pixels
/// (exports, copies) render it through `stencil_ui::picture`.
#[derive(Debug)]
pub struct Svg {
	size:    Size,
	root:    Group,
	/// Object bounds in shape order ([`Self::shape_boxes`]).
	boxes:   Box<[Rect]>,
	/// `root` as one list, drawn in its place while every shape is whole.
	flat:    Option<Flat>,
	/// An unisolated blend needs the SVG's backdrop, not the enclosing scene's.
	isolate: bool,
}

impl Svg {
	/// Converts an already parsed tree, including flattened text and uses.
	pub fn new(tree: Arc<Tree>) -> Self {
		let size = tree.size;
		let mut shapes = 0;
		let viewport = RevealViewport {
			bounds:    Rect::from_origin_size(Vec2::ZERO, size),
			transform: Affine2::IDENTITY,
		};
		let root = Group::new_visible(&tree.root, false, Some(viewport), &mut shapes);
		let mut boxes = vec![Rect::ZERO; shapes as usize].into_boxed_slice();
		root.collect_boxes(&mut boxes);
		let flat = Flat::new(&root, size);
		let isolate = root.blends_with_parent();
		Self { size, root, boxes, flat, isolate }
	}

	/// The intrinsic SVG canvas size in user units.
	pub const fn size(&self) -> Size {
		self.size
	}

	/// How many shapes [`Self::draw_revealed`] draws one after another: its
	/// paths, texts, images and filtered groups, in paint order.
	pub const fn shapes(&self) -> usize {
		self.boxes.len()
	}

	/// Returns object bounding boxes in reveal order: path-local, or group-local
	/// for one-shape groups, with degenerate sides preserved.
	pub fn shape_boxes(&self) -> &[Rect] {
		&self.boxes
	}

	/// Stretches the intrinsic canvas into `rect`, without parsing or
	/// rasterizing ordinary geometry, resolving host colors and stroke widths
	/// from `look`; a tint does not replace colors inside filters or
	/// raster images.
	pub fn draw(&self, scene: &mut Scene, rect: Rect, look: &Look<'_>) {
		self.paint(scene, rect, look, SvgReveal::ALL);
	}

	/// Draws with the host's `look` up to `reveal`, for a figure streamed shape
	/// by shape.
	pub fn draw_revealed(&self, scene: &mut Scene, rect: Rect, look: &Look<'_>, reveal: SvgReveal) {
		self.paint(scene, rect, look, reveal);
	}

	fn paint(&self, scene: &mut Scene, rect: Rect, look: &Look<'_>, reveal: SvgReveal) {
		if rect.is_empty() {
			return;
		}
		let transform = Affine2::from_translation(rect.origin())
			* Affine2::from_scale(Vec2::from(rect.size() / self.size));
		emit::push_rect_clip(scene, rect, Affine2::IDENTITY);
		if self.isolate {
			scene.push_layer(Layer::new(rect));
		}
		match &self.flat {
			// Past its last shape a reveal draws every one of them whole.
			Some(flat) if reveal.drawn > self.shapes() && look.stroke_width.is_none() => {
				flat.draw(scene, &self.root, transform, look);
			},
			_ => self.root.draw(scene, transform, look, rect, reveal, None),
		}
		if self.isolate {
			scene.pop_layer();
		}
		scene.pop_clip();
	}
}

/// How far [`Svg::draw_revealed`] has drawn an SVG, shape by shape in paint
/// order ([`Svg::shapes`]): the first `drawn` whole, the next `progress` of
/// the way, the rest not at all.
///
/// A shape part of the way is drawn as a pen draws it: its outline traced
/// from its start, any fill under it fading in; a fill alone wiped in along
/// its longer side, left to right or bottom to top on screen; text wiped in
/// along its baseline; images and filtered groups fading in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SvgReveal {
	/// Shapes drawn whole.
	pub drawn:    usize,
	/// How far the next shape is drawn: 0 not at all, 1 whole.
	pub progress: f32,
}

impl SvgReveal {
	/// Every shape drawn whole.
	pub const ALL: Self = Self { drawn: usize::MAX, progress: 0.0 };

	/// How far shape `shape` is drawn, 0–1.
	fn part(self, shape: u32) -> f32 {
		match (shape as usize).cmp(&self.drawn) {
			std::cmp::Ordering::Less => 1.0,
			std::cmp::Ordering::Equal => self.progress.clamp(0.0, 1.0),
			std::cmp::Ordering::Greater => 0.0,
		}
	}
}

/// The next shape number of a drawing being converted, counted in `shapes`.
const fn next_shape(shapes: &mut u32) -> u32 {
	*shapes += 1;
	*shapes - 1
}

#[derive(Debug)]
struct Group {
	transform:    Affine2,
	bounds:       Rect,
	/// Expanded bounds last requested by a host overriding stroke widths.
	width_bounds: Mutex<Option<(f32, Option<Rect>)>>,
	opacity:      f32,
	isolate:      bool,
	blend:        BlendMode,
	effect:       Option<Box<GpuEffect>>,
	children:     Vec<Op>,
	clip:         Option<Box<Clip>>,
	mask:         Option<Box<SvgMask>>,
	/// The shapes in its subtree ([`SvgReveal`]). Clips, masks and patterns
	/// number their own and draw whole with whatever uses them.
	shapes:       Range<u32>,
	/// How it draws part of the way when its subtree is one shape.
	whole:        Option<Whole>,
}

#[derive(Debug)]
struct GpuEffect {
	filters: Vec<emit::Graph<FilterArt>>,
	input:   Rect,
}

#[derive(Debug)]
struct FilterArt {
	source:  FilterArtSource,
	binding: Mutex<Option<(Rgba, FilterOp)>>,
}

#[derive(Debug)]
enum FilterArtSource {
	Referenced(Group),
	Vector(Group, Size),
	Raster(Raster, Size),
}

impl FilterArt {
	fn new(image: &FilterImageKind, view: emit::FilterImageView) -> Self {
		let source = match image {
			FilterImageKind::Use(group) => {
				FilterArtSource::Referenced(Group::new(group, false, &mut 0))
			},
			FilterImageKind::Image(ImageKind::Svg(tree)) => {
				FilterArtSource::Vector(Group::new(&tree.root, false, &mut 0), tree.size)
			},
			FilterImageKind::Image(ImageKind::Raster(raster)) => {
				let [w, h] = raster.size();
				let size = Size::new(w as f32, h as f32);
				let bounds = Rect::from_origin_size(Vec2::ZERO, size);
				FilterArtSource::Raster(Raster::new(bounds, view.rendering, raster), size)
			},
		};
		Self { source, binding: Mutex::new(None) }
	}

	fn bind(&self, view: emit::FilterImageView, region: Rect, current: Rgba) -> FilterOp {
		let current = if matches!(self.source, FilterArtSource::Raster(..)) {
			Rgba::BLACK
		} else {
			current
		};
		let mut binding = self.binding.lock();
		if let Some((cached, op)) = &*binding
			&& *cached == current
		{
			return op.clone();
		}
		let look = Look { current, ..Look::default() };
		let out = emit::filter_image(region, |scene, map| {
			let visible = region.transform(&map);
			match &self.source {
				FilterArtSource::Referenced(group) => group.draw(
					scene,
					map * Affine2::from_translation(view.viewport.origin()),
					&look,
					visible,
					SvgReveal::ALL,
					None,
				),
				FilterArtSource::Vector(group, size) => {
					group.draw(scene, map * view.fit(*size), &look, visible, SvgReveal::ALL, None);
				},
				FilterArtSource::Raster(raster, size) => raster.draw(scene, map * view.fit(*size)),
			}
		});
		*binding = Some((current, out.clone()));
		out
	}
}

/// How a group that is one shape draws part of the way.
#[derive(Clone, Copy, Debug)]
enum Whole {
	/// Wiped in along its local x axis (text, along its baseline), with its
	/// local object bounds.
	Wipe(Rect),
	/// Faded in (an embedded SVG document or a filtered subtree), with its local
	/// object bounds.
	Fade(Rect),
}

#[derive(Debug)]
enum Op {
	Group(Group),
	Path(Box<DrawPath>),
	/// An embedded raster image and its shape.
	Raster(Raster, u32),
}

#[derive(Debug)]
struct DrawPath {
	path:          Path,
	bounds:        Rect,
	object_bounds: Rect,
	/// Its shape ([`SvgReveal`]).
	shape:         u32,
	fill:          Option<(Brush, FillRule)>,
	stroke:        Option<(Brush, Stroke)>,
	stroke_first:  bool,
	edges:         Edges,
}

#[derive(Debug)]
struct Stroke {
	style:    StrokeStyle,
	prepared: PreparedStroke,
}

impl Stroke {
	fn override_width(&self, path: &Path, width: f32) -> Option<PreparedStroke> {
		if width == self.style.width {
			return None;
		}
		let mut style = self.style.clone();
		style.width = width;
		Some(prepare_stroke(path, &style))
	}
}

#[derive(Debug)]
struct Brush {
	paint:   BrushPaint,
	opacity: f32,
}

#[derive(Debug)]
enum BrushPaint {
	Paint(Paint),
	Current,
	Gradient { definition: GradientDef, last: Mutex<Option<(Rgba, Paint)>> },
	Pattern { root: Group, transform: Affine2, rect: Rect, tile_clip: Path },
}

#[derive(Debug)]
enum GradientDef {
	Linear(Arc<svg::LinearGradient>),
	Radial(Arc<svg::RadialGradient>),
}

#[derive(Debug)]
enum Clip {
	Shapes { transform: Affine2, root: Group, parent: Option<Box<Self>> },
	Viewport(Path),
}

#[derive(Debug)]
struct SvgMask {
	root:      Group,
	clip:      Option<Path>,
	luminance: bool,
	parent:    Option<Box<Self>>,
}

/// Public reveal numbering follows the root viewport and ancestor clip bounds,
/// not the potentially larger viewport of an upstream filter input.
#[derive(Clone, Copy)]
struct RevealViewport {
	bounds:    Rect,
	transform: Affine2,
}

impl RevealViewport {
	fn enter(self, group: &svg::Group) -> Self {
		let transform = self.transform * group.transform;
		let mut bounds = self.bounds;
		let mut clip = group.clip_path.as_deref();
		while let Some(current) = clip {
			let map = transform * current.transform * current.root.transform;
			bounds = bounds.intersect(&current.root.stroke_bounding_box.transform(&map));
			clip = current.clip_path.as_deref();
		}
		Self { bounds, transform }
	}

	fn shows(self, rect: Rect) -> bool {
		!self.bounds.is_empty()
			&& !rect.is_empty()
			&& self.bounds.intersects(&rect.transform(&self.transform))
	}
}

impl Group {
	fn new(group: &svg::Group, clip_only: bool, shapes: &mut u32) -> Self {
		Self::new_visible(group, clip_only, None, shapes)
	}

	/// Converts `group`, numbering its shapes on from `shapes`.
	fn new_visible(
		group: &svg::Group,
		clip_only: bool,
		viewport: Option<RevealViewport>,
		shapes: &mut u32,
	) -> Self {
		let first = *shapes;
		let blend = if clip_only {
			BlendMode::Normal
		} else {
			emit::blend_mode(group.blend_mode)
		};
		let filter = if clip_only {
			None
		} else {
			group.filters.last()
		};
		let output = filter.map(|filter| {
			filter
				.primitives
				.last()
				.map_or(Rect::ZERO, |p| p.rect.intersect(&filter.rect))
		});
		let filtered = output.is_some();
		let viewport = viewport.map(|viewport| viewport.enter(group));
		let shown = output.is_none_or(|out| viewport.is_none_or(|viewport| viewport.shows(out)));
		let child_viewport = if filtered { None } else { viewport };
		let noise = match group.filters.as_slice() {
			[filter] if filtered && shown => emit::noise(filter),
			_ => None,
		};
		let mut internal_shapes = 0;
		let child_shapes = if filtered {
			&mut internal_shapes
		} else {
			&mut *shapes
		};
		let children = if let Some(noise) = noise {
			vec![Op::Raster(Raster::noise(noise), next_shape(child_shapes))]
		} else if shown {
			let mut children = Vec::with_capacity(group.children.len());
			for node in &group.children {
				match node {
					Node::Group(g) => {
						children.push(Op::Group(Self::new_visible(
							g,
							clip_only,
							child_viewport,
							child_shapes,
						)));
					},
					Node::Text(t) => {
						let text = Self::one(
							&t.flattened,
							clip_only,
							Whole::Wipe(t.flattened.bounding_box),
							child_shapes,
						);
						children.push(Op::Group(text));
					},
					Node::Path(p) if p.visible => {
						let path = DrawPath::new(p, clip_only, next_shape(child_shapes));
						children.push(Op::Path(Box::new(path)));
					},
					Node::Image(image) if image.visible && !clip_only => match &image.kind {
						ImageKind::Svg(tree) => {
							children.push(Op::Group(Self::embedded(
								tree,
								image.bounding_box,
								child_shapes,
							)));
						},
						ImageKind::Raster(raster) => {
							children
								.push(Op::Raster(Raster::image(image, raster), next_shape(child_shapes)));
						},
					},
					_ => {},
				}
			}
			children
		} else {
			Vec::new()
		};
		let effect = (filtered && shown && noise.is_none()).then(|| {
			let filters: Vec<_> = group
				.filters
				.iter()
				.map(|filter| emit::static_graph(filter, FilterArt::new))
				.collect();
			let input = filters
				.iter()
				.map(emit::Graph::region)
				.filter(|rect| !rect.is_empty())
				.reduce(|a, b| a.union(&b))
				.unwrap_or_default();
			Box::new(GpuEffect { filters, input })
		});
		let whole = (filtered && shown).then(|| {
			next_shape(shapes);
			Whole::Fade(group.bounding_box)
		});
		let mut converted = Self {
			transform: group.transform,
			bounds: if shown {
				output.unwrap_or(group.layer_bounding_box)
			} else {
				Rect::ZERO
			},
			width_bounds: Mutex::new(None),
			opacity: if clip_only { 1.0 } else { group.opacity },
			isolate: !clip_only && group.isolate,
			blend,
			effect,
			children,
			clip: group.clip_path.as_deref().map(|c| Box::new(Clip::new(c))),
			mask: if clip_only {
				None
			} else {
				group.mask.as_deref().map(|m| Box::new(SvgMask::new(m)))
			},
			shapes: first..*shapes,
			whole,
		};
		converted.fold_opacity();
		converted
	}

	/// Hands a group opacity that covers a single fill or stroke to that
	/// brush and leaves the group plain: one primitive under a layer of some
	/// opacity shows as the primitive drawn at that opacity, as nothing else
	/// in the layer overlaps it. A fill with a stroke, several shapes, a
	/// clip or a mask keep the layer.
	fn fold_opacity(&mut self) {
		if self.opacity == 1.0
			|| self.isolate
			|| self.blend != BlendMode::Normal
			|| self.effect.is_some()
			|| self.clip.is_some()
			|| self.mask.is_some()
		{
			return;
		}
		let opacity = self.opacity;
		let Some(brush) = self.only_brush() else {
			return;
		};
		brush.fade(opacity);
		self.opacity = 1.0;
	}

	/// The brush of the single fill or stroke that is all this group draws,
	/// through plain groups around it; `None` for anything more, for a
	/// pattern and for a clip, mask or layer on the way.
	fn only_brush(&mut self) -> Option<&mut Brush> {
		let [op] = self.children.as_mut_slice() else {
			return None;
		};
		match op {
			Op::Path(path) => {
				let ((Some((brush, _)), None) | (None, Some((brush, _)))) =
					(&mut path.fill, &mut path.stroke)
				else {
					return None;
				};
				matches!(
					brush.paint,
					BrushPaint::Paint(_) | BrushPaint::Current | BrushPaint::Gradient { .. }
				)
				.then_some(brush)
			},
			Op::Group(group) if !group.layered() => group.only_brush(),
			_ => None,
		}
	}

	/// Converts `group` as the one shape next in `shapes`, drawn part of the
	/// way as `whole` says.
	fn one(group: &svg::Group, clip_only: bool, whole: Whole, shapes: &mut u32) -> Self {
		let mut one = Self::new(group, clip_only, &mut 0);
		let shape = next_shape(shapes);
		one.shapes = shape..shape + 1;
		one.whole = Some(whole);
		one
	}

	/// Fits the embedded canvas in the image viewport and isolates its backdrop.
	fn embedded(tree: &Tree, rect: Rect, shapes: &mut u32) -> Self {
		let shape = next_shape(shapes);
		let bounds = Rect::from_origin_size(Vec2::ZERO, tree.size);
		let transform = Affine2::from_translation(rect.origin())
			* Affine2::from_scale(Vec2::from(rect.size() / tree.size));
		Self {
			transform,
			bounds,
			width_bounds: Mutex::new(None),
			opacity: 1.0,
			isolate: true,
			blend: BlendMode::Normal,
			effect: None,
			children: vec![Op::Group(Self::new(&tree.root, false, &mut 0))],
			clip: Some(Box::new(Clip::Viewport(rect_path(bounds)))),
			mask: None,
			shapes: shape..shape + 1,
			whole: Some(Whole::Fade(bounds)),
		}
	}

	fn layered(&self) -> bool {
		self.isolate
			|| self.opacity != 1.0
			|| self.blend != BlendMode::Normal
			|| self.effect.is_some()
			|| self.clip.is_some()
			|| self.mask.is_some()
	}

	/// Whether this group or an unisolated descendant blends into the parent.
	/// A blended layer isolates its children but still blends into its parent.
	fn blends_with_parent(&self) -> bool {
		if self.blend != BlendMode::Normal {
			return self.effect.is_some() || !self.children.is_empty();
		}
		!self.layered()
			&& self.children.iter().any(|op| match op {
				Op::Group(group) => group.blends_with_parent(),
				_ => false,
			})
	}

	/// Records public shapes, not the private paths of a one-shape group, clip,
	/// mask, or tile.
	fn collect_boxes(&self, boxes: &mut [Rect]) {
		if let Some(whole) = self.whole {
			boxes[self.shapes.start as usize] = match whole {
				Whole::Wipe(bounds) | Whole::Fade(bounds) => bounds,
			};
			return;
		}
		for op in &self.children {
			match op {
				Op::Group(group) => group.collect_boxes(boxes),
				Op::Path(path) => boxes[path.shape as usize] = path.object_bounds,
				Op::Raster(source, shape) => boxes[*shape as usize] = source.bounds(),
			}
		}
	}

	/// Child strokes that grow beyond the authored bounds at this width.
	fn extra_bounds(&self, width: f32) -> Option<Rect> {
		if self.effect.is_some() || matches!(self.clip.as_deref(), Some(Clip::Viewport(_))) {
			return None;
		}
		let mut cache = self.width_bounds.lock();
		if let Some((cached_width, bounds)) = *cache
			&& cached_width == width
		{
			return bounds;
		}
		let bounds = self
			.children
			.iter()
			.filter_map(|op| match op {
				Op::Group(g) => g.extra_bounds(width).map(|r| r.transform(&g.transform)),
				Op::Path(p) => p.extra_bounds(width),
				Op::Raster(..) => None,
			})
			.reduce(|a, b| a.union(&b));
		*cache = Some((width, bounds));
		bounds
	}

	fn draw(
		&self,
		scene: &mut Scene,
		parent: Affine2,
		look: &Look<'_>,
		viewport: Rect,
		reveal: SvgReveal,
		shape: Option<u32>,
	) {
		if self.shapes.is_empty() || reveal.part(self.shapes.start) == 0.0 {
			return;
		}
		let transform = parent * self.transform;
		let local = match look.stroke_width.and_then(|width| self.extra_bounds(width)) {
			Some(extra) if self.bounds.is_empty() => extra,
			Some(extra) => self.bounds.union(&extra),
			None => self.bounds,
		};
		let bounds = local.transform(&transform).intersect(&viewport);
		if bounds.is_empty() {
			return;
		}
		// A group that is one shape draws itself part of the way around
		// whole content; any other hands the reveal on to its shapes, all
		// whole once every one of them is.
		let partway = self
			.whole
			.map(|whole| (whole, reveal.part(self.shapes.start)))
			.filter(|&(_, part)| part < 1.0);
		let reveal = if self.whole.is_some() || self.shapes.end as usize <= reveal.drawn {
			SvgReveal::ALL
		} else {
			reveal
		};
		let shape = shape.or_else(|| self.whole.map(|_| self.shapes.start));
		let opacity = match partway {
			Some((Whole::Fade(_), part)) => self.opacity * part,
			_ => self.opacity,
		};
		// SVG clips and masks apply to the filtered result, before the
		// group's opacity and blend. Only those effects need a second layer.
		let filtered = if let Some(effect) = &self.effect {
			let Some((layer, to_layer)) = effect.layer(transform, look.current) else {
				return;
			};
			Some((layer, to_layer))
		} else {
			None
		};
		let outer = if filtered.is_some() {
			self.clip.is_some() || self.mask.is_some()
		} else {
			self.layered() || opacity != 1.0
		};
		if outer {
			let mut layer = Layer::new(bounds);
			layer.opacity = opacity;
			layer.blend = self.blend;
			scene.push_layer(layer);
		}
		let (to_layer, child_bounds, look) = if let Some((mut layer, to_layer)) = filtered {
			let input = layer.bounds;
			if !outer {
				layer.opacity = opacity;
				layer.blend = self.blend;
			}
			scene.push_layer(layer);
			(to_layer, input, look.untinted())
		} else if matches!(self.clip.as_deref(), Some(Clip::Viewport(_))) {
			(transform, bounds, Look { stroke_width: None, ..*look })
		} else {
			(transform, bounds, *look)
		};
		let wiped = if let Some((Whole::Wipe(_), part)) = partway
			&& let Some(clip) = wipe(local, part, true, true)
		{
			scene.push_path_clip(&clip, FillRule::NonZero, to_layer);
			true
		} else {
			false
		};
		for op in &self.children {
			match op {
				Op::Group(g) => g.draw(scene, to_layer, &look, child_bounds, reveal, shape),
				Op::Path(p) => p.draw(
					scene,
					to_layer,
					&look,
					child_bounds,
					reveal.part(p.shape),
					shape.unwrap_or(p.shape),
				),
				Op::Raster(source, shape) => {
					let part = reveal.part(*shape);
					if part >= 1.0 {
						source.draw(scene, to_layer);
					} else if part > 0.0 {
						let mut layer = Layer::new(source.bounds().transform(&to_layer));
						layer.opacity = part;
						scene.push_layer(layer);
						source.draw(scene, to_layer);
						scene.pop_layer();
					}
				},
			}
		}
		if wiped {
			scene.pop_clip();
		}
		if self.effect.is_some() {
			scene.pop_layer();
		}
		if let Some(clip) = &self.clip {
			clip.apply(scene, transform, bounds);
		}
		if let Some(mask) = &self.mask {
			mask.apply(scene, transform, bounds, &look);
		}
		if outer {
			scene.pop_layer();
		}
	}
}

impl GpuEffect {
	/// Keep spatial kernels in the SVG's axes under rotation and nonuniform
	/// scale by putting the residual transform on the layer's composite.
	fn layer(&self, transform: Affine2, current: Rgba) -> Option<(Layer, Affine2)> {
		let [a, b, c, d, ..] = transform.to_cols_array();
		let (to_layer, to_parent) = if b == 0.0 && c == 0.0 && a == d && a > 0.0 {
			(transform, Mat4::IDENTITY)
		} else {
			let scale = stretch(transform);
			if !scale.is_finite() || scale <= 0.0 || !transform.inverse().is_finite() {
				return None;
			}
			let to_layer = Affine2::from_scale(Vec2::splat(scale));
			let placement = transform * Affine2::from_scale(Vec2::splat(scale.recip()));
			let [a, b, c, d, x, y] = placement.to_cols_array();
			let to_parent = Mat4::from_cols(
				Vec4::new(a, b, 0.0, 0.0),
				Vec4::new(c, d, 0.0, 0.0),
				Vec4::Z,
				Vec4::new(x, y, 0.0, 1.0),
			);
			(to_layer, to_parent)
		};
		let mut layer = Layer::new(self.input.transform(&to_layer));
		layer.transform = to_parent;
		layer.filters = self
			.filters
			.iter()
			.map(|graph| {
				graph.bind(to_layer, current, |art, view, rect| art.bind(view, rect, current))
			})
			.collect();
		Some((layer, to_layer))
	}
}

impl DrawPath {
	fn new(path: &svg::PathNode, clip_only: bool, shape: u32) -> Self {
		let fill = path.fill.as_ref().map(|fill| {
			let brush = if clip_only {
				Brush::white()
			} else {
				Brush::new(&fill.paint, fill.opacity)
			};
			(brush, fill.rule)
		});
		let edges = emit::edges(path.rendering_mode);
		let stroke = if clip_only {
			None
		} else {
			path.stroke.as_ref().map(|s| {
				let prepared = prepare_stroke(&path.data, &s.style);
				(Brush::new(&s.paint, s.opacity), Stroke { style: s.style.clone(), prepared })
			})
		};
		Self {
			path: path.data.clone(),
			bounds: path.stroke_bounding_box,
			object_bounds: path.bounding_box,
			shape,
			fill,
			stroke,
			stroke_first: path.paint_order.stroke_first(),
			edges,
		}
	}

	fn extra_bounds(&self, width: f32) -> Option<Rect> {
		let (_, stroke) = self.stroke.as_ref()?;
		if !width.is_finite() || width <= stroke.style.width {
			return None;
		}
		Some(stroke.override_width(&self.path, width)?.bounds(&self.path))
	}

	/// Draws it `part` (0–1) of the way ([`SvgReveal`]).
	fn draw(
		&self,
		scene: &mut Scene,
		transform: Affine2,
		look: &Look<'_>,
		viewport: Rect,
		part: f32,
		shape: u32,
	) {
		if part <= 0.0 {
			return;
		}
		let width = look
			.stroke_width
			.filter(|width| width.is_finite() && *width > 0.0);
		let override_stroke = width.and_then(|width| {
			let (_, stroke) = self.stroke.as_ref()?;
			stroke.override_width(&self.path, width)
		});
		let bounds = match (&self.stroke, width, &override_stroke) {
			(Some((_, stroke)), Some(width), Some(prepared)) if width > stroke.style.width => {
				self.bounds.union(&prepared.bounds(&self.path))
			},
			_ => self.bounds,
		};
		if !bounds.transform(&transform).intersects(&viewport) {
			return;
		}
		let whole = part >= 1.0;
		let fill = |scene: &mut Scene| {
			let Some((brush, rule)) = &self.fill else {
				return;
			};
			let draw = |scene: &mut Scene| {
				let ink = Ink { path: &self.path, rule: *rule, stroke: None, edges: self.edges };
				brush.draw(scene, ink, self.bounds, transform, look, viewport, shape);
			};
			if whole {
				draw(scene);
			} else if self.stroke.is_some() {
				// Under an outline being traced: fading in.
				let mut layer = Layer::new(self.bounds.transform(&transform).intersect(&viewport));
				layer.opacity = part;
				scene.push_layer(layer);
				draw(scene);
				scene.pop_layer();
			} else {
				let (along_x, forward) = wipe_direction(self.bounds, transform);
				if let Some(clip) = wipe(self.bounds, part, along_x, forward) {
					scene.push_path_clip(&clip, FillRule::NonZero, transform);
					draw(scene);
					scene.pop_clip();
				}
			}
		};
		let stroke = |scene: &mut Scene| {
			let Some((brush, stroke)) = &self.stroke else {
				return;
			};
			if look.stroke_width.is_some() && width.is_none() {
				return;
			}
			let prepared = override_stroke.as_ref().unwrap_or(&stroke.prepared);
			let traced;
			let path = if whole {
				&self.path
			} else {
				let Some(trimmed) = self.path.trimmed(part) else {
					return;
				};
				traced = trimmed;
				&traced
			};
			let ink = Ink { path, rule: FillRule::NonZero, stroke: Some(prepared), edges: self.edges };
			brush.draw(scene, ink, bounds, transform, look, viewport, shape);
		};
		if self.stroke_first {
			stroke(scene);
			fill(scene);
		} else {
			fill(scene);
			stroke(scene);
		}
	}
}

impl Brush {
	const fn white() -> Self {
		Self { paint: BrushPaint::Paint(Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0))), opacity: 1.0 }
	}

	fn new(paint: &svg::Paint, opacity: f32) -> Self {
		let paint = match paint {
			svg::Paint::Color(Color::Rgb(c)) => BrushPaint::Paint(Paint::Solid(rgba(*c, opacity))),
			svg::Paint::Color(Color::Current) => BrushPaint::Current,
			svg::Paint::LinearGradient(g) => GradientDef::Linear(Arc::clone(g)).into_brush(opacity),
			svg::Paint::RadialGradient(g) => GradientDef::Radial(Arc::clone(g)).into_brush(opacity),
			svg::Paint::Pattern(p) => BrushPaint::Pattern {
				root:      Group::new(&p.root, false, &mut 0),
				transform: p.transform,
				rect:      p.rect,
				tile_clip: rect_path(Rect::from_origin_size(Vec2::ZERO, p.rect.size())),
			},
		};
		Self { paint, opacity }
	}

	/// Multiplies its opacity by `opacity`, in its own paint and for a tint
	/// alike ([`Group::fold_opacity`]).
	fn fade(&mut self, opacity: f32) {
		self.opacity *= opacity;
		if let BrushPaint::Paint(paint) = &mut self.paint
			&& let Some(folded) = faded(paint, opacity)
		{
			*paint = folded;
		}
	}

	#[expect(clippy::too_many_arguments, reason = "one SVG paint's full drawing context")]
	fn draw(
		&self,
		scene: &mut Scene,
		ink: Ink<'_>,
		bounds: Rect,
		transform: Affine2,
		look: &Look<'_>,
		viewport: Rect,
		shape: u32,
	) {
		let draw = |scene: &mut Scene, paint: &Paint| ink.draw(scene, transform, paint);
		if let Some(tint) = look.tint_for(shape, ink.stroke.is_some()) {
			ink.tinted(scene, bounds, transform, self.opacity, tint);
			return;
		}
		match &self.paint {
			BrushPaint::Paint(paint) => draw(scene, paint),
			BrushPaint::Current => draw(scene, &Paint::Solid(look.current.fade(self.opacity))),
			BrushPaint::Gradient { definition, last } => {
				let mut cache = last.lock();
				if let Some((current, paint)) = &*cache
					&& *current == look.current
				{
					draw(scene, paint);
				} else {
					let paint = definition.paint(look.current, self.opacity);
					draw(scene, &paint);
					*cache = Some((look.current, paint));
				}
			},
			BrushPaint::Pattern { root, transform: pattern, rect, tile_clip } => {
				let inverse = pattern.inverse();
				if !inverse.is_finite() {
					return;
				}
				let local_viewport = viewport.transform(&transform.inverse());
				let coverage = bounds.intersect(&local_viewport).transform(&inverse);
				let target = bounds.transform(&transform).intersect(&viewport);
				emit::draw_pattern(
					scene,
					emit::Pattern {
						bounds: target,
						coverage,
						tile: *rect,
						transform: transform * *pattern,
						opacity: self.opacity,
						tile_clip: Some(tile_clip),
					},
					|scene, tile, _| {
						root.draw(scene, tile, &look.untinted(), target, SvgReveal::ALL, None);
					},
					draw,
				);
			},
		}
	}
}

/// One fill or prepared stroke, including how its edge will be sampled.
#[derive(Clone, Copy)]
struct Ink<'a> {
	path:   &'a Path,
	rule:   FillRule,
	stroke: Option<&'a PreparedStroke>,
	edges:  Edges,
}

impl Ink<'_> {
	fn draw(self, scene: &mut Scene, transform: Affine2, paint: &Paint) {
		emit::draw_outlined(scene, self.path, self.rule, self.stroke, transform, paint, self.edges);
	}

	/// Draws with the replacement paint at the brush's opacity, using a layer
	/// only when the replacement paint itself cannot carry alpha.
	fn tinted(
		self,
		scene: &mut Scene,
		bounds: Rect,
		transform: Affine2,
		opacity: f32,
		tint: &Paint,
	) {
		if matches!(tint, Paint::Solid(color) if color.a() <= 0.0) {
			return;
		}
		if opacity == 1.0 {
			self.draw(scene, transform, tint);
		} else if let Some(tint) = faded(tint, opacity) {
			self.draw(scene, transform, &tint);
		} else {
			let mut layer = Layer::new(bounds.transform(&transform));
			layer.opacity = opacity;
			scene.push_layer(layer);
			self.draw(scene, transform, tint);
			scene.pop_layer();
		}
	}
}

/// `paint` with its alpha multiplied by `opacity`, when its kind carries
/// one: what a layer of that opacity shows of a single fill or stroke in
/// `paint`. `None` for a mesh and for a custom paint.
fn faded(paint: &Paint, opacity: f32) -> Option<Paint> {
	match paint {
		Paint::Solid(c) => Some(Paint::Solid(c.fade(opacity))),
		Paint::Gradient(gradient) => Some(Paint::Gradient(gradient.faded(opacity))),
		Paint::Mesh(_) | Paint::Custom { .. } => None,
	}
}

/// A drawing resolved into one contiguous list in paint order: what
/// [`Group::draw`] records with every shape whole, with each group's
/// transform composed, its viewport narrowed and every cull decided once,
/// in the drawing's canvas space. Drawing it maps each op through the box
/// transform and pushes it: no group to enter, no bounds to test and no
/// pointer to chase (an icon is one to three ops in one allocation).
///
/// The commands are the tree's in kind and order. Transforms and layer
/// bounds may differ from the tree's in their last bits, being composed in
/// another order, and a shape lying exactly on a viewport edge may be
/// culled by one and not the other (it covers no pixel either way).
///
/// It holds group layers, paths in plain paints, rasters and filtered subtrees.
/// A drawing with an unfiltered clip, mask or pattern draws from its tree
/// instead, as does any partial [`SvgReveal`]. Built with the tree for its
/// canvas size, neither of which changes afterwards, so nothing invalidates
/// it.
#[derive(Debug)]
struct Flat {
	ops:    Vec<FlatOp>,
	/// The paints [`FlatPath::paint`] indexes.
	paints: Vec<Paint>,
}

#[derive(Debug)]
enum FlatOp {
	/// Opens a group's layer over `bounds` in canvas space, closed by the
	/// matching [`Self::PopLayer`].
	PushLayer {
		bounds:  Rect,
		opacity: f32,
		blend:   BlendMode,
	},
	PopLayer,
	Path(FlatPath),
	/// Pixels and their space's transform to canvas space.
	Raster(Raster, Affine2),
	/// A native effect whose recording depends on the draw's coordinate space.
	Filtered {
		path:     Box<[usize]>,
		parent:   Affine2,
		viewport: Rect,
	},
}

/// A stack-only address while flattening; only filtered draws keep a path.
struct GroupAddress<'a> {
	parent: Option<&'a Self>,
	child:  usize,
}

impl GroupAddress<'_> {
	fn path(mut address: Option<&Self>) -> Box<[usize]> {
		let mut children = Vec::new();
		while let Some(group) = address {
			children.push(group.child);
			address = group.parent;
		}
		children.reverse();
		children.into_boxed_slice()
	}
}

/// One fill or stroke of a path; a path with both is two, in paint order.
#[derive(Debug)]
struct FlatPath {
	path:      Path,
	/// The path's space to canvas space.
	transform: Affine2,
	/// The path's bounds in its own space.
	bounds:    Rect,
	/// The interned stroke; `None` fills by `rule`.
	stroke:    Option<PreparedStroke>,
	rule:      FillRule,
	edges:     Edges,
	/// The brush's opacity, which a tint draws at.
	opacity:   f32,
	/// The brush's own paint, drawn untinted.
	paint:     u32,
	/// The public shape whose tint applies to this path.
	shape:     u32,
}

impl Flat {
	/// How far back [`Self::paint`] looks for an equal paint: a drawing's
	/// neighboring shapes mostly share a fill and a stroke.
	const RECENT_PAINTS: usize = 4;

	/// `root` of a drawing whose canvas is `size` as a list. A filtered group
	/// replays its own subtree; outside those groups, a clip, mask or pattern
	/// still needs the tree.
	fn new(root: &Group, size: Size) -> Option<Self> {
		let mut flat = Self { ops: Vec::new(), paints: Vec::new() };
		flat.group(root, Affine2::IDENTITY, Rect::from_origin_size(Vec2::ZERO, size), None, None)?;
		flat.ops.shrink_to_fit();
		flat.paints.shrink_to_fit();
		Some(flat)
	}

	/// Appends `group`, whose parent's space `parent` takes to canvas space,
	/// unless it lies outside `viewport` (canvas space).
	fn group(
		&mut self,
		group: &Group,
		parent: Affine2,
		viewport: Rect,
		shape: Option<u32>,
		address: Option<&GroupAddress<'_>>,
	) -> Option<()> {
		let transform = parent * group.transform;
		let bounds = group.bounds.transform(&transform).intersect(&viewport);
		if bounds.is_empty() || group.shapes.is_empty() {
			return Some(());
		}
		if group.effect.is_some() {
			self
				.ops
				.push(FlatOp::Filtered { path: GroupAddress::path(address), parent, viewport });
			return Some(());
		}
		if group.clip.is_some() || group.mask.is_some() {
			return None;
		}
		let layered = group.layered();
		if layered {
			self
				.ops
				.push(FlatOp::PushLayer { bounds, opacity: group.opacity, blend: group.blend });
		}
		let shape = shape.or_else(|| group.whole.map(|_| group.shapes.start));
		for (child, op) in group.children.iter().enumerate() {
			match op {
				Op::Group(g) => {
					self.group(
						g,
						transform,
						bounds,
						shape,
						Some(&GroupAddress { parent: address, child }),
					)?;
				},
				Op::Path(p) => self.path(p, transform, bounds, shape.unwrap_or(p.shape))?,
				Op::Raster(source, _) => {
					self.ops.push(FlatOp::Raster(source.clone(), transform));
				},
			}
		}
		if layered {
			self.ops.push(FlatOp::PopLayer);
		}
		Some(())
	}

	/// Appends `path`'s fill and stroke in its paint order, unless it lies
	/// outside `viewport`; `transform` takes its space to canvas space.
	fn path(
		&mut self,
		path: &DrawPath,
		transform: Affine2,
		viewport: Rect,
		shape: u32,
	) -> Option<()> {
		if !path.bounds.transform(&transform).intersects(&viewport) {
			return Some(());
		}
		let fill = path.fill.as_ref().map(|(brush, rule)| (brush, *rule, None));
		let stroke = path
			.stroke
			.as_ref()
			.map(|(brush, stroke)| (brush, FillRule::NonZero, Some(stroke.prepared.clone())));
		let order = if path.stroke_first {
			[stroke, fill]
		} else {
			[fill, stroke]
		};
		for (brush, rule, stroke) in order.into_iter().flatten() {
			let BrushPaint::Paint(paint) = &brush.paint else {
				return None;
			};
			let paint = self.paint(paint)?;
			self.ops.push(FlatOp::Path(FlatPath {
				path: path.path.clone(),
				transform,
				bounds: path.bounds,
				stroke,
				rule,
				edges: path.edges,
				opacity: brush.opacity,
				paint,
				shape,
			}));
		}
		Some(())
	}

	/// The index of `paint` in `paints`, shared with an equal recent one.
	fn paint(&mut self, paint: &Paint) -> Option<u32> {
		let recent = self.paints.len().saturating_sub(Self::RECENT_PAINTS);
		let at = if let Some(at) = self.paints[recent..].iter().position(|p| p == paint) {
			recent + at
		} else {
			self.paints.push(paint.clone());
			self.paints.len() - 1
		};
		u32::try_from(at).ok()
	}

	/// Draws the list, `canvas` taking the drawing's canvas space to the
	/// scene's.
	fn draw(&self, scene: &mut Scene, root: &Group, canvas: Affine2, look: &Look<'_>) {
		for op in &self.ops {
			match op {
				FlatOp::PushLayer { bounds, opacity, blend } => {
					let mut layer = Layer::new(bounds.transform(&canvas));
					layer.opacity = *opacity;
					layer.blend = *blend;
					scene.push_layer(layer);
				},
				FlatOp::PopLayer => scene.pop_layer(),
				FlatOp::Path(p) => {
					let transform = canvas * p.transform;
					let ink = Ink {
						path:   &p.path,
						rule:   p.rule,
						stroke: p.stroke.as_ref(),
						edges:  p.edges,
					};
					if let Some(tint) = look.tint_for(p.shape, ink.stroke.is_some()) {
						ink.tinted(scene, p.bounds, transform, p.opacity, tint);
					} else {
						ink.draw(scene, transform, &self.paints[p.paint as usize]);
					}
				},
				FlatOp::Raster(source, local) => source.draw(scene, canvas * *local),
				FlatOp::Filtered { path, parent, viewport } => {
					let mut group = root;
					for &index in path {
						let Op::Group(child) = &group.children[index] else {
							unreachable!("flat effect addresses a group");
						};
						group = child;
					}
					group.draw(
						scene,
						canvas * *parent,
						look,
						viewport.transform(&canvas),
						SvgReveal::ALL,
						None,
					);
				},
			}
		}
	}
}

impl GradientDef {
	fn base(&self) -> &svg::BaseGradient {
		match self {
			Self::Linear(g) => &g.base,
			Self::Radial(g) => &g.base,
		}
	}

	fn into_brush(self, opacity: f32) -> BrushPaint {
		if self
			.base()
			.stops
			.iter()
			.any(|stop| matches!(stop.color, Color::Current))
		{
			BrushPaint::Gradient { definition: self, last: Mutex::new(None) }
		} else {
			BrushPaint::Paint(self.paint(Rgba::BLACK, opacity))
		}
	}

	fn paint(&self, current: Rgba, opacity: f32) -> Paint {
		let base = self.base();
		let stops = base
			.stops
			.iter()
			.map(|s| Stop {
				offset: s.offset,
				color:  match s.color {
					Color::Rgb(c) => rgba(c, s.opacity * opacity),
					Color::Current => current.fade(s.opacity * opacity),
				},
			})
			.collect();
		let kind = match self {
			Self::Linear(g) => GradientKind::Linear(Vec2::new(g.x1, g.y1), Vec2::new(g.x2, g.y2)),
			Self::Radial(g) => GradientKind::Radial {
				center: Vec2::new(g.cx, g.cy),
				radius: g.r,
				focus:  Vec2::new(g.fx, g.fy),
				fr:     g.fr,
			},
		};
		Paint::Gradient(emit::gradient(
			base.transform,
			kind,
			emit::spread(base.spread_method),
			base.color_interpolation,
			stops,
		))
	}
}

impl Clip {
	fn new(clip: &svg::ClipPath) -> Self {
		Self::Shapes {
			transform: clip.transform,
			root:      Group::new(&clip.root, true, &mut 0),
			parent:    clip.clip_path.as_deref().map(|c| Box::new(Self::new(c))),
		}
	}

	fn apply(&self, scene: &mut Scene, transform: Affine2, bounds: Rect) {
		emit::with_mask(scene, bounds, false, |scene| match self {
			Self::Shapes { transform: local, root, parent } => {
				root.draw(scene, transform * *local, &Look::default(), bounds, SvgReveal::ALL, None);
				if let Some(parent) = parent {
					parent.apply(scene, transform, bounds);
				}
			},
			Self::Viewport(path) => {
				scene.fill_path(path, FillRule::NonZero, transform, &Paint::Solid(Rgba::WHITE));
			},
		});
	}
}

impl SvgMask {
	fn new(mask: &svg::Mask) -> Self {
		Self {
			root:      Group::new(&mask.root, false, &mut 0),
			clip:      PathBuilder::from_rect(mask.rect),
			luminance: mask.kind == svg::MaskType::Luminance,
			parent:    mask.mask.as_deref().map(|m| Box::new(Self::new(m))),
		}
	}

	fn apply(&self, scene: &mut Scene, transform: Affine2, bounds: Rect, look: &Look<'_>) {
		emit::with_mask(scene, bounds, self.luminance, |scene| {
			// An empty region must still apply the mask, with no coverage.
			let Some(clip) = &self.clip else {
				return;
			};
			emit::with_region(scene, Some(clip), transform, |scene| {
				self
					.root
					.draw(scene, transform, &look.untinted(), bounds, SvgReveal::ALL, None);
			});
			if let Some(parent) = &self.parent {
				parent.apply(scene, transform, bounds, look);
			}
		});
	}
}

fn rgba(c: Rgb8, alpha: f32) -> Rgba {
	Rgba::from(c).with_alpha(alpha)
}

/// What a wipe `part` (0–1) of the way across local `bounds` has uncovered,
/// along local x (`along_x`) or y, toward larger coordinates (`forward`) or
/// smaller: a clip reaching well past `bounds` on every other side, so no
/// edge pixel is cut. `None` for empty or infinite bounds.
fn wipe(bounds: Rect, part: f32, along_x: bool, forward: bool) -> Option<Path> {
	let pad = bounds.w.max(bounds.h).max(1.0);
	let [mut x0, mut y0, mut x1, mut y1] =
		[bounds.x - pad, bounds.y - pad, bounds.right() + pad, bounds.bottom() + pad];
	let (from, length) = if along_x {
		(bounds.x, bounds.w)
	} else {
		(bounds.y, bounds.h)
	};
	let edge = from + length * if forward { part } else { 1.0 - part };
	match (along_x, forward) {
		(true, true) => x1 = edge,
		(true, false) => x0 = edge,
		(false, true) => y1 = edge,
		(false, false) => y0 = edge,
	}
	let mut p = PathBuilder::with_capacity(5);
	p.move_to(Vec2::new(x0, y0));
	p.line_to(Vec2::new(x1, y0));
	p.line_to(Vec2::new(x1, y1));
	p.line_to(Vec2::new(x0, y1));
	p.close();
	p.finish()
}

/// How a fill alone wipes in across local `bounds` drawn through
/// `transform`, as [`wipe`]'s `along_x` and `forward`: along its longer
/// side on screen, left to right or bottom to top.
fn wipe_direction(bounds: Rect, transform: Affine2) -> (bool, bool) {
	let x = transform.matrix2.x_axis * bounds.w;
	let y = transform.matrix2.y_axis * bounds.h;
	let (along_x, side) = if x.length_squared() >= y.length_squared() {
		(true, x)
	} else {
		(false, y)
	};
	let forward = if side.x.abs() >= side.y.abs() {
		side.x >= 0.0
	} else {
		side.y <= 0.0
	};
	(along_x, forward)
}

fn rect_path(r: Rect) -> Path {
	let mut p = PathBuilder::with_capacity(5);
	p.rect(r.x, r.y, r.w, r.h, 0.0, 0.0);
	p.finish().expect("finite SVG rectangle")
}
