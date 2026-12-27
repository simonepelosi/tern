//! Stencil's CSS box layout engine: block (with margin collapsing and
//! floats), flex, grid and absolute positioning over a host's tree of
//! boxes.
//!
//! The host implements [`LayoutTree`] over its own nodes and [`Style`]s and
//! dispatches each box to its algorithm in [`LayoutTree::layout_child`]
//! ([`block::layout`], [`flex::layout`], [`grid::layout`], [`leaf::layout`]
//! for boxes laid out without children, [`hidden`] for `display: none`),
//! usually behind a [`Cache`]. [`root`] lays the tree out against the
//! viewport. Algorithms write each child's unrounded [`Layout`], relative to
//! its parent's border box, through [`LayoutTree::set_layout`]; inline
//! content, tables and replaced content are the host's, as leaves or custom
//! algorithms answering [`LayoutInput`]s.
//!
//! Floats (CSS 2.1 §9.5) live in the [`FloatContext`] of their block
//! formatting context's root. Block layout places floated children, clears,
//! keeps boxes that establish formatting contexts beside the floats and
//! makes a root's auto height contain them; it hands each child taking part
//! in the context its [`Floats`] ([`Bfc::Parent`]), through which a host's
//! inline content shortens its line boxes and places the floats among it.
//!
//! ```ignore
//! fn layout_child(&mut self, node: NodeId, input: LayoutInput, bfc: Bfc<'_>) -> LayoutOutput {
//! 	if input.run_mode == RunMode::PerformHiddenLayout {
//! 		return stencil_layout::hidden(self, node);
//! 	}
//! 	if let Some(output) = self.cache(node).get(&input) {
//! 		return output;
//! 	}
//! 	let output = stencil_layout::layout_flow(self, node, input, bfc);
//! 	self.cache(node).store(&input, output);
//! 	output
//! }
//! ```
//!
//! It supports what Stencil's CSS needs, in horizontal left-to-right
//! writing: no `direction: rtl`, `aspect-ratio`, scrollbar gutters,
//! `contain`, `safe`/`unsafe` alignment, `fit-content`/`stretch` sizes
//! (the `fit-content()` track size is supported), or grid named lines and
//! areas (track lists arrive with integer `repeat()`s expanded). The
//! algorithms began as Taffy 0.15's (MIT, see `LICENSE-TAFFY`), narrowed to
//! that subset and owned here.

mod absolute;
mod align;
pub mod block;
mod cache;
pub mod flex;
mod float;
mod flow;
pub mod geometry;
pub mod grid;
pub mod leaf;
mod overflow;
mod resolve;
mod scratch;
mod style;
mod tree;

pub use self::{
	cache::Cache,
	float::{FloatContext, FloatMark, Floats},
	flow::{FlowAxes, FlowStyle, WritingMode, absolute_in_flow, child_in_flow, layout_flow},
	geometry::{AbsoluteAxis, Line, Point, Rect, Size},
	resolve::{MaybeMath, MaybeResolve, ResolveOrZero},
	scratch::Scratch,
	style::{
		AlignContent, AlignItems, AutoRepeat, AvailableSpace, BoxKind, BoxSizing, Calc, Clear,
		Dimension, Display, FlexDirection, FlexWrap, Float, GridAutoFlow, GridPlacement, Length,
		LengthAuto, MaxTrack, MinTrack, Overflow, OverflowAlignment, Position, Style, TrackList,
		TrackSize,
	},
	tree::{
		Baselines, Bfc, CollapsibleMarginSet, Layout, LayoutInput, LayoutOutput, LayoutTree,
		MarkerLine, NodeId, RequestedAxis, RunMode, SizingMode,
	},
};

/// Lays out `node` as the root of the tree and writes its layout.
///
/// The initial containing block is `viewport`: an in-flow root has its
/// margin box at the origin (offset by its insets when they are set), an
/// absolutely positioned one is placed against the viewport.
pub fn root(tree: &mut impl LayoutTree, node: NodeId, viewport: Size<AvailableSpace>) {
	let axes = tree.flow_axes(node);
	if axes == FlowAxes::DEFAULT {
		root_in_axes(tree, node, viewport);
	} else {
		flow::root(tree, node, viewport, axes);
	}
}

fn root_in_axes(tree: &mut impl LayoutTree, node: NodeId, viewport: Size<AvailableSpace>) {
	let icb = viewport.into_options();
	let position = tree.flow_style(node).position;
	if position == Position::Absolute
		&& let (Some(width), Some(height)) = (icb.width, icb.height)
	{
		absolute::root(tree, node, Size { width, height });
		return;
	}

	let style = tree.flow_style(node);
	let calc = |c, basis| tree.calc(c, basis);
	let margin = style.margin.resolve_or_zero(icb.width, calc);
	let available_space = viewport.maybe_sub(margin.sum_axes()).maybe_max(Size::ZERO);

	// A block root fills the viewport's width; its own size properties
	// apply as they would in flow.
	let known_dimensions = if style.is_block() {
		let padding = style.padding.resolve_or_zero(icb.width, calc);
		let border = style.border.resolve_or_zero(icb.width, calc);
		let padding_border = (padding + border).sum_axes();
		let adjustment = if style.box_sizing == BoxSizing::ContentBox {
			padding_border
		} else {
			Size::ZERO
		};
		let min_size = style
			.min_size
			.maybe_resolve(icb, calc)
			.maybe_add(adjustment);
		let max_size = style
			.max_size
			.maybe_resolve(icb, calc)
			.maybe_add(adjustment);
		let clamped = style
			.size
			.maybe_resolve(icb, calc)
			.maybe_add(adjustment)
			.maybe_clamp(min_size, max_size);
		// A max size at or under the min size fixes the size.
		let fixed = min_size.zip_map(max_size, |min, max| match (min, max) {
			(Some(min), Some(max)) if max <= min => Some(min),
			_ => None,
		});
		let stretched = Size {
			width:  if style.size.width.sizing_keyword().is_none() {
				available_space.width.into_option()
			} else {
				None
			},
			height: None,
		};
		fixed.or(clamped).or(stretched).maybe_max(padding_border)
	} else {
		Size::NONE
	};

	let input = LayoutInput {
		run_mode: RunMode::PerformLayout,
		sizing_mode: SizingMode::InherentSize,
		axis: RequestedAxis::Both,
		known_dimensions,
		known_dimensions_are_definite: Size { width: true, height: true },
		parent_size: icb,
		available_space,
		percentage_axis: AbsoluteAxis::Horizontal,
		vertical_margins_are_collapsible: Line::FALSE,
	};
	let output = tree.layout_child(node, input, Bfc::Own);

	let style = tree.flow_style(node);
	let calc = |c, basis| tree.calc(c, basis);
	let padding = style.padding.resolve_or_zero(icb.width, calc);
	let border = style.border.resolve_or_zero(icb.width, calc);
	let mut location = Point { x: margin.left, y: margin.top };
	if position == Position::Relative {
		let inset = style.inset;
		let left = inset.left.maybe_resolve(icb.width, calc);
		let right = inset.right.maybe_resolve(icb.width, calc);
		let top = inset.top.maybe_resolve(icb.height, calc);
		let bottom = inset.bottom.maybe_resolve(icb.height, calc);
		location.x += left.or_else(|| right.map(|right| -right)).unwrap_or(0.0);
		location.y += top.or_else(|| bottom.map(|bottom| -bottom)).unwrap_or(0.0);
	}
	let layout = Layout {
		location,
		size: output.size,
		scrollable_overflow: output.scrollable_overflow,
		border,
		padding,
		margin,
	};
	tree.set_layout(node, &layout);
}

/// Lays out `node` and its subtree as nothing (`display: none`): zero
/// layouts and empty caches.
pub fn hidden(tree: &mut impl LayoutTree, node: NodeId) -> LayoutOutput {
	tree.clear_cache(node);
	tree.set_layout(node, &Layout::ZERO);
	for index in 0..tree.children(node).len() {
		let child = tree.children(node)[index];
		tree.layout_child(child, LayoutInput::HIDDEN, Bfc::Own);
	}
	LayoutOutput::HIDDEN
}
