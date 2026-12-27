//! Logical coordinate space for the block, flex and grid algorithms.
//!
//! Algorithms work from inline-start to inline-end on x, and from block-start
//! to block-end on y. The host stores physical geometry and only the boundary
//! between a formatting context and the tree knows about transposition or
//! reflection. Every child lays out its own contents in its own axes.

use std::ops::Deref;

use crate::{
	AbsoluteAxis, AvailableSpace, Baselines, Bfc, Calc, Clear, Dimension, Display, Float, Layout,
	LayoutInput, LayoutOutput, LayoutTree, Length, LengthAuto, Line, MarkerLine, NodeId, Overflow,
	Point, Rect, RequestedAxis, ResolveOrZero, RunMode, Size, Style, block, flex, grid,
};

/// The orientation and progression of the inline and block axes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WritingMode {
	/// Horizontal lines progressing down the page.
	#[default]
	HorizontalTb,
	/// Vertical lines progressing from right to left.
	VerticalRl,
	/// Vertical lines progressing from left to right.
	VerticalLr,
}

/// A writing mode and its inline direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowAxes {
	/// The block progression and orientation of the lines.
	pub writing_mode: WritingMode,
	/// Whether the inline axis starts at its physical right or bottom edge.
	pub rtl:          bool,
}

impl FlowAxes {
	/// Horizontal writing, from left to right.
	pub const DEFAULT: Self = Self { writing_mode: WritingMode::HorizontalTb, rtl: false };

	/// Whether the inline axis is physical y.
	#[must_use]
	#[inline]
	pub const fn is_vertical(self) -> bool {
		!matches!(self.writing_mode, WritingMode::HorizontalTb)
	}

	const fn reverse_block(self) -> bool {
		matches!(self.writing_mode, WritingMode::VerticalRl)
	}

	/// Convert sizes (not positions) between physical and logical axes.
	#[must_use]
	#[inline]
	pub fn size<T>(self, size: Size<T>) -> Size<T> {
		if self.is_vertical() {
			Size { width: size.height, height: size.width }
		} else {
			size
		}
	}

	/// Convert resolved or specified box edges to logical coordinates.
	#[must_use]
	#[inline]
	pub fn edges<T>(self, mut rect: Rect<T>) -> Rect<T> {
		if self.is_vertical() {
			rect =
				Rect { left: rect.top, right: rect.bottom, top: rect.left, bottom: rect.right };
		}
		if self.rtl {
			std::mem::swap(&mut rect.left, &mut rect.right);
		}
		if self.reverse_block() {
			std::mem::swap(&mut rect.top, &mut rect.bottom);
		}
		rect
	}

	fn physical_sides<T>(self, mut rect: Rect<T>) -> Rect<T> {
		if self.rtl {
			std::mem::swap(&mut rect.left, &mut rect.right);
		}
		if self.reverse_block() {
			std::mem::swap(&mut rect.top, &mut rect.bottom);
		}
		self.transpose_rect(rect)
	}

	fn transpose_rect<T>(self, rect: Rect<T>) -> Rect<T> {
		if self.is_vertical() {
			Rect { left: rect.top, right: rect.bottom, top: rect.left, bottom: rect.right }
		} else {
			rect
		}
	}

	fn transpose_point<T>(self, point: Point<T>) -> Point<T> {
		if self.is_vertical() {
			Point { x: point.y, y: point.x }
		} else {
			point
		}
	}

	fn input(self, mut input: LayoutInput) -> LayoutInput {
		if self.is_vertical() {
			input.known_dimensions = self.size(input.known_dimensions);
			input.known_dimensions_are_definite = self.size(input.known_dimensions_are_definite);
			input.parent_size = self.size(input.parent_size);
			input.available_space = self.size(input.available_space);
			input.axis = match input.axis {
				RequestedAxis::Horizontal => RequestedAxis::Vertical,
				RequestedAxis::Vertical => RequestedAxis::Horizontal,
				RequestedAxis::Both => RequestedAxis::Both,
			};
			input.percentage_axis = match input.percentage_axis {
				AbsoluteAxis::Horizontal => AbsoluteAxis::Vertical,
				AbsoluteAxis::Vertical => AbsoluteAxis::Horizontal,
			};
		}
		input
	}

	fn reflect_overflow(self, mut rect: Rect<f32>, logical_padding_box: Size<f32>) -> Rect<f32> {
		// No contribution must not become a nonempty rectangle when reflected.
		if rect == Rect::ZERO {
			return rect;
		}
		if self.rtl {
			(rect.left, rect.right) = (
				(logical_padding_box.width - rect.right).min(0.0),
				(logical_padding_box.width - rect.left).max(0.0),
			);
		}
		if self.reverse_block() {
			(rect.top, rect.bottom) = (
				(logical_padding_box.height - rect.bottom).min(0.0),
				(logical_padding_box.height - rect.top).max(0.0),
			);
		}
		rect
	}

	fn physical_layout(self, mut layout: Layout, parent: Size<f32>) -> Layout {
		if self.rtl {
			layout.location.x = parent.width - layout.location.x - layout.size.width;
		}
		if self.reverse_block() {
			layout.location.y = parent.height - layout.location.y - layout.size.height;
		}
		layout.location = self.transpose_point(layout.location);
		layout.size = self.size(layout.size);
		layout.border = self.physical_sides(layout.border);
		layout.padding = self.physical_sides(layout.padding);
		layout.margin = self.physical_sides(layout.margin);
		// The child's overflow was converted through `child_in_flow`, which
		// uses its border widths and size even when its own axes differ.
		let padding_box = self.size(layout.size - layout.border.sum_axes());
		layout.scrollable_overflow =
			self.transpose_rect(self.reflect_overflow(layout.scrollable_overflow, padding_box));
		layout
	}
}

/// Physical style projected into an algorithm's axes. Only geometry is
/// copied. In particular, grid tracks and all other style data stay borrowed.
pub struct FlowStyle<'a> {
	style:        &'a Style,
	/// Insets in the algorithm's coordinates.
	pub inset:    Rect<LengthAuto>,
	/// Margins in the algorithm's coordinates.
	pub margin:   Rect<LengthAuto>,
	/// Padding in the algorithm's coordinates.
	pub padding:  Rect<Length>,
	/// Borders in the algorithm's coordinates.
	pub border:   Rect<Length>,
	/// Preferred size in the algorithm's coordinates.
	pub size:     Size<Dimension>,
	/// Minimum size in the algorithm's coordinates.
	pub min_size: Size<LengthAuto>,
	/// Maximum size in the algorithm's coordinates.
	pub max_size: Size<LengthAuto>,
	/// Overflow in the algorithm's coordinates.
	pub overflow: Point<Overflow>,
	/// Floats use the line-left and line-right sides.
	pub float:    Float,
	/// Which floats clear on the line-left and line-right sides.
	pub clear:    Clear,
}

impl<'a> FlowStyle<'a> {
	#[inline]
	pub(crate) fn new(style: &'a Style, axes: FlowAxes) -> Self {
		Self {
			style,
			inset: axes.edges(style.inset),
			margin: axes.edges(style.margin),
			padding: axes.edges(style.padding),
			border: axes.edges(style.border),
			size: axes.size(style.size),
			min_size: axes.size(style.min_size),
			max_size: axes.size(style.max_size),
			overflow: axes.transpose_point(style.overflow),
			float: match (axes.rtl, style.float) {
				(true, Float::Left) => Float::Right,
				(true, Float::Right) => Float::Left,
				(_, side) => side,
			},
			clear: match (axes.rtl, style.clear) {
				(true, Clear::Left) => Clear::Right,
				(true, Clear::Right) => Clear::Left,
				(_, side) => side,
			},
		}
	}
}

impl Deref for FlowStyle<'_> {
	type Target = Style;

	fn deref(&self) -> &Style {
		self.style
	}
}

/// Calls a host with a physical request, then returns the child's geometry
/// in the parent's algorithm coordinates.
pub fn child_in_flow(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	bfc: Bfc<'_>,
	parent: FlowAxes,
) -> LayoutOutput {
	let child = tree.flow_axes(node);
	if input.run_mode == RunMode::PerformHiddenLayout {
		return tree.layout_physical(node, input, Bfc::Own);
	}
	let different_block_flow = parent.writing_mode != child.writing_mode;
	let orthogonal = parent.is_vertical() != child.is_vertical();
	let mut physical_input = parent.input(input);
	if different_block_flow {
		physical_input.vertical_margins_are_collapsible = Line::FALSE;
	}
	if orthogonal {
		// To measure the child's block axis, it needs an inline constraint.
		// Use a definite containing block when possible; otherwise use the
		// initial containing block as the orthogonal fallback.
		let mut own = child.input(physical_input);
		if own.known_dimensions.width.is_none()
			&& own.axis != RequestedAxis::Horizontal
			&& own.available_space.width == AvailableSpace::MaxContent
			&& let Some(width) = own
				.parent_size
				.width
				.or(child.size(tree.viewport_size()).width)
		{
			own.available_space.width = AvailableSpace::Definite(width);
			physical_input = child.input(own);
		}
	}
	let bfc = match bfc {
		Bfc::Parent(_) if different_block_flow => Bfc::Own,
		Bfc::Parent(floats) if parent.rtl != child.rtl => {
			if let Some(width) = parent.size(physical_input.known_dimensions).width {
				Bfc::Parent(floats.reverse_inline(width))
			} else {
				Bfc::Own
			}
		},
		bfc => bfc,
	};
	let mut output = tree.layout_physical(node, physical_input, bfc);
	let physical_size = output.size;
	output.size = parent.size(physical_size);
	if parent != FlowAxes::DEFAULT && output.scrollable_overflow != Rect::ZERO {
		let border = tree
			.style(node)
			.border
			.resolve_or_zero(physical_input.percentage_basis(), |c, b| tree.calc(c, b));
		let padding_box = parent.size(physical_size - border.sum_axes());
		output.scrollable_overflow =
			parent.reflect_overflow(parent.transpose_rect(output.scrollable_overflow), padding_box);
	}
	if different_block_flow {
		output.top_margin = crate::CollapsibleMarginSet::ZERO;
		output.bottom_margin = crate::CollapsibleMarginSet::ZERO;
		output.margins_can_collapse_through = false;
		output.baselines = if orthogonal {
			Baselines::NONE
		} else {
			Baselines {
				first: output
					.baselines
					.last
					.or(output.baselines.first)
					.map(|p| output.size.height - p),
				last:  output.baselines.first.map(|p| output.size.height - p),
			}
		};
	}
	output
}

/// Runs a CSS container's algorithm in logical coordinates, accepting and
/// returning physical geometry. Baselines and collapse metadata remain
/// measured from the box's own block start.
pub fn layout_flow(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	bfc: Bfc<'_>,
) -> LayoutOutput {
	let axes = tree.flow_axes(node);
	let display = tree.style(node).display;
	if axes == FlowAxes::DEFAULT {
		return algorithm(tree, node, input, bfc, display);
	}
	let logical_input = axes.input(input);
	let mut flow = FlowTree { tree, axes, layouts: Vec::new() };
	let mut output = algorithm(&mut flow, node, logical_input, bfc, display);
	let logical_size = output.size;
	if output.scrollable_overflow != Rect::ZERO {
		let border = flow
			.flow_style(node)
			.border
			.resolve_or_zero(input.percentage_basis(), |c, b| flow.calc(c, b));
		let padding_box = logical_size - border.sum_axes();
		output.scrollable_overflow =
			axes.transpose_rect(axes.reflect_overflow(output.scrollable_overflow, padding_box));
	}
	output.size = axes.size(logical_size);
	flow.finish(logical_size);
	output
}

fn algorithm(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	bfc: Bfc<'_>,
	display: Display,
) -> LayoutOutput {
	match display {
		Display::Flex => flex::layout(tree, node, input),
		Display::Grid => grid::layout(tree, node, input),
		Display::FlowRoot => block::layout(tree, node, input, Bfc::Own),
		Display::None => crate::hidden(tree, node),
		Display::Block => block::layout(tree, node, input, bfc),
	}
}

/// Places a detached absolute box in its containing block's writing mode.
pub fn absolute_in_flow(tree: &mut impl LayoutTree, node: NodeId, size: Size<f32>, axes: FlowAxes) {
	if axes == FlowAxes::DEFAULT {
		crate::absolute::root(tree, node, size);
	} else {
		let mut flow = FlowTree { tree, axes, layouts: Vec::new() };
		let logical_size = axes.size(size);
		crate::absolute::root(&mut flow, node, logical_size);
		flow.finish(logical_size);
	}
}

pub fn root(
	tree: &mut impl LayoutTree,
	node: NodeId,
	viewport: Size<AvailableSpace>,
	axes: FlowAxes,
) {
	let mut flow = FlowTree { tree, axes, layouts: Vec::new() };
	let logical_viewport = axes.size(viewport);
	crate::root_in_axes(&mut flow, node, logical_viewport);
	flow.finish(
		logical_viewport
			.into_options()
			.map(|size| size.unwrap_or(0.0)),
	);
}

struct FlowTree<'a, T> {
	tree:    &'a mut T,
	axes:    FlowAxes,
	// Reversed axes need the final container size before positions can be
	// emitted. The identity path uses no adapter, and transposition alone
	// writes directly.
	layouts: Vec<(NodeId, Layout)>,
}

impl<T: LayoutTree> FlowTree<'_, T> {
	fn finish(self, size: Size<f32>) {
		for (node, layout) in self.layouts {
			self
				.tree
				.set_layout(node, &self.axes.physical_layout(layout, size));
		}
	}
}

impl<T: LayoutTree> LayoutTree for FlowTree<'_, T> {
	fn children(&self, node: NodeId) -> &[NodeId] {
		self.tree.children(node)
	}

	fn style(&self, node: NodeId) -> &Style {
		self.tree.style(node)
	}

	fn flow_style(&self, node: NodeId) -> FlowStyle<'_> {
		FlowStyle::new(self.tree.style(node), self.axes)
	}

	fn flow_axes(&self, node: NodeId) -> FlowAxes {
		self.tree.flow_axes(node)
	}

	fn algorithm_axes(&self) -> FlowAxes {
		self.axes
	}

	fn calc(&self, calc: Calc, basis: f32) -> f32 {
		self.tree.calc(calc, basis)
	}

	fn set_layout(&mut self, node: NodeId, layout: &Layout) {
		if *layout == Layout::ZERO && self.tree.style(node).display == Display::None {
			self.tree.set_layout(node, layout);
		} else if self.axes.rtl || self.axes.reverse_block() {
			self.layouts.push((node, *layout));
		} else {
			self
				.tree
				.set_layout(node, &self.axes.physical_layout(*layout, Size::ZERO));
		}
	}

	fn layout_child(&mut self, node: NodeId, input: LayoutInput, bfc: Bfc<'_>) -> LayoutOutput {
		child_in_flow(self.tree, node, input, bfc, self.axes)
	}

	fn clear_cache(&mut self, node: NodeId) {
		self.tree.clear_cache(node);
	}

	fn marker_line(&mut self, node: NodeId) -> Option<MarkerLine> {
		self.tree.marker_line(node)
	}

	fn scratch(&mut self) -> Option<&mut crate::Scratch> {
		self.tree.scratch()
	}
}
