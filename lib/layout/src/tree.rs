//! The tree the algorithms lay out ([`LayoutTree`]), what a parent asks of
//! a child ([`LayoutInput`]) and what it gets back ([`LayoutOutput`]), and
//! the geometry written for each box ([`Layout`]).

use crate::{
	float::Floats,
	flow::{FlowAxes, FlowStyle},
	geometry::{AbsoluteAxis, Line, Point, Rect, Size},
	style::{AvailableSpace, Calc, Style},
};

/// A box in the host's tree, opaque to the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NodeId(u64);

impl From<u64> for NodeId {
	fn from(raw: u64) -> Self {
		Self(raw)
	}
}

impl From<NodeId> for u64 {
	fn from(id: NodeId) -> Self {
		id.0
	}
}

/// Whether a block container lays out inside its parent's block formatting
/// context or establishes its own.
///
/// A block child of a block container takes part in its parent's: its
/// margins can collapse with the parent's and it shares the parent's floats.
#[derive(Debug)]
pub enum Bfc<'a> {
	/// The box is the root of its formatting context.
	Own,
	/// The box takes part in its parent's block formatting context, whose
	/// floats it sees from its border box.
	Parent(Floats<'a>),
}

impl Bfc<'_> {
	/// The same formatting context, borrowed for one more request.
	pub const fn reborrow(&mut self) -> Bfc<'_> {
		match self {
			Bfc::Own => Bfc::Own,
			Bfc::Parent(floats) => Bfc::Parent(floats.at(Point::ZERO)),
		}
	}
}

/// The host's tree of boxes, laid out by [`crate::root`] and the algorithm
/// modules. The host dispatches each box to its algorithm in
/// [`Self::layout_child`], usually behind a [`crate::Cache`].
pub trait LayoutTree {
	/// The children `node` lays out, in-flow and absolutely positioned, in
	/// order.
	fn children(&self, node: NodeId) -> &[NodeId];

	/// The style `node` lays out by.
	fn style(&self, node: NodeId) -> &Style;

	/// The style as seen by an algorithm in its current coordinate space.
	/// Normal horizontal flow uses the untransformed physical geometry.
	#[inline]
	fn flow_style(&self, node: NodeId) -> FlowStyle<'_> {
		FlowStyle::new(self.style(node), FlowAxes::DEFAULT)
	}

	/// Writing mode and direction of the box (including anonymous boxes).
	fn flow_axes(&self, node: NodeId) -> FlowAxes {
		self.style(node).flow
	}

	/// Writing mode and direction of the algorithm reading this tree.
	fn algorithm_axes(&self) -> FlowAxes {
		FlowAxes::DEFAULT
	}

	/// Initial containing-block size used to constrain orthogonal items
	/// when their containing block has no definite size in that axis.
	fn viewport_size(&self) -> Size<Option<f32>> {
		Size::NONE
	}

	/// Resolves `calc()` expression `calc` against percentage basis `basis`.
	fn calc(&self, calc: Calc, basis: f32) -> f32;

	/// Records `node`'s layout (unrounded, relative to its parent's border
	/// box).
	fn set_layout(&mut self, node: NodeId, layout: &Layout);

	/// Lays out or measures `node` for `input`: `bfc` is [`Bfc::Parent`] only
	/// for in-flow block children of a block container (anonymous boxes of
	/// inline content included).
	///
	/// A layout behind a [`crate::Cache`] that took part in its parent's
	/// floats ([`crate::Floats::used_since`]) answers that context alone:
	/// it is not stored, and a request whose floats reach the box
	/// ([`crate::Floats::reaches_below`]) is not answered from the cache.
	fn layout_child(&mut self, node: NodeId, input: LayoutInput, bfc: Bfc<'_>) -> LayoutOutput;

	/// A layout request in physical coordinates, with baseline and
	/// margin-collapse metadata in the child's own block direction.
	fn layout_physical(&mut self, node: NodeId, input: LayoutInput, bfc: Bfc<'_>) -> LayoutOutput {
		self.layout_child(node, input, bfc)
	}

	/// Empties `node`'s layout cache ([`crate::hidden`] lays a subtree out as
	/// nothing).
	fn clear_cache(&mut self, node: NodeId);

	/// The line `node`'s outside list marker (`::marker`) takes; `None`
	/// without one. [`crate::block::layout`] keeps the marker inside the
	/// box's content box ([`MarkerLine`]).
	fn marker_line(&mut self, node: NodeId) -> Option<MarkerLine>;

	/// Optional reusable scratch pools for the layout algorithms.
	fn scratch(&mut self) -> Option<&mut crate::Scratch> {
		None
	}

	/// The size of `node` in `axis` for the given constraints.
	#[expect(clippy::too_many_arguments, reason = "a layout request's fields")]
	fn measure_child_size(
		&mut self,
		node: NodeId,
		known_dimensions: Size<Option<f32>>,
		parent_size: Size<Option<f32>>,
		available_space: Size<AvailableSpace>,
		sizing_mode: SizingMode,
		axis: AbsoluteAxis,
		vertical_margins_are_collapsible: Line<bool>,
	) -> f32 {
		let input = LayoutInput {
			run_mode: RunMode::ComputeSize,
			sizing_mode,
			axis: axis.into(),
			known_dimensions,
			known_dimensions_are_definite: Size { width: true, height: true },
			parent_size,
			available_space,
			percentage_axis: AbsoluteAxis::Horizontal,
			vertical_margins_are_collapsible,
		};
		self.layout_child(node, input, Bfc::Own).size.get_abs(axis)
	}

	/// The size of `node` in both axes for the given constraints.
	fn measure_child_size_both(
		&mut self,
		node: NodeId,
		known_dimensions: Size<Option<f32>>,
		parent_size: Size<Option<f32>>,
		available_space: Size<AvailableSpace>,
		sizing_mode: SizingMode,
		vertical_margins_are_collapsible: Line<bool>,
	) -> Size<f32> {
		let input = LayoutInput {
			run_mode: RunMode::ComputeSize,
			sizing_mode,
			axis: RequestedAxis::Both,
			known_dimensions,
			known_dimensions_are_definite: Size { width: true, height: true },
			parent_size,
			available_space,
			percentage_axis: AbsoluteAxis::Horizontal,
			vertical_margins_are_collapsible,
		};
		self.layout_child(node, input, Bfc::Own).size
	}

	/// Lays `node` out in full for the given constraints.
	fn perform_child_layout(
		&mut self,
		node: NodeId,
		known_dimensions: Size<Option<f32>>,
		parent_size: Size<Option<f32>>,
		available_space: Size<AvailableSpace>,
		sizing_mode: SizingMode,
		vertical_margins_are_collapsible: Line<bool>,
	) -> LayoutOutput {
		let input = LayoutInput {
			run_mode: RunMode::PerformLayout,
			sizing_mode,
			axis: RequestedAxis::Both,
			known_dimensions,
			known_dimensions_are_definite: Size { width: true, height: true },
			parent_size,
			available_space,
			percentage_axis: AbsoluteAxis::Horizontal,
			vertical_margins_are_collapsible,
		};
		self.layout_child(node, input, Bfc::Own)
	}
}

/// What a layout request computes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
	/// The box's size and its subtree's layout, written with
	/// [`LayoutTree::set_layout`].
	PerformLayout,
	/// Only the box's size: steps that do not affect it are skipped.
	ComputeSize,
	/// Zero layout for the box and its subtree (`display: none`).
	PerformHiddenLayout,
}

/// Whether the box's own size properties count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizingMode {
	/// Only its content's contribution.
	ContentSize,
	/// Its `width`/`height`/min/max as well as its content.
	InherentSize,
}

/// The axes a size request needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestedAxis {
	/// The width.
	Horizontal,
	/// The height.
	Vertical,
	/// Both.
	Both,
}

impl From<AbsoluteAxis> for RequestedAxis {
	fn from(axis: AbsoluteAxis) -> Self {
		match axis {
			AbsoluteAxis::Horizontal => Self::Horizontal,
			AbsoluteAxis::Vertical => Self::Vertical,
		}
	}
}

/// A layout request from a box's parent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutInput {
	/// Size only, full layout or hidden.
	pub run_mode: RunMode,
	/// Whether the box's size properties count.
	pub sizing_mode: SizingMode,
	/// The axes a [`RunMode::ComputeSize`] request needs.
	pub axis: RequestedAxis,
	/// Border-box sizes the parent fixes: "what is your height at this
	/// width", or with both set, "lay out your content at this size".
	pub known_dimensions: Size<Option<f32>>,
	/// Whether each known dimension is definite for the box's content
	/// (resolving its children's percentages, breaking flex lines). A parent
	/// that imposes a size derived from the box's own content passes `false`
	/// (a flexed item in an indefinite container,
	/// <https://www.w3.org/TR/css-flexbox-1/#definite-sizes>). Ignored where
	/// the dimension is unknown.
	pub known_dimensions_are_definite: Size<bool>,
	/// The percentage basis: the containing block's size.
	pub parent_size: Size<Option<f32>>,
	/// The containing block's inline axis in these coordinates: percentage
	/// margins and padding resolve against this dimension even across an
	/// orthogonal writing-mode boundary.
	pub percentage_axis: AbsoluteAxis,
	/// The space available to the border box (margins already taken off):
	/// a soft limit for wrapping.
	pub available_space: Size<AvailableSpace>,
	/// Whether the box's block-start and block-end margins can collapse
	/// with its parent's (block layout).
	pub vertical_margins_are_collapsible: Line<bool>,
}

impl LayoutInput {
	/// A request for hidden layout.
	pub const HIDDEN: Self = Self {
		run_mode: RunMode::PerformHiddenLayout,
		sizing_mode: SizingMode::InherentSize,
		axis: RequestedAxis::Both,
		known_dimensions: Size::NONE,
		known_dimensions_are_definite: Size { width: true, height: true },
		parent_size: Size::NONE,
		percentage_axis: AbsoluteAxis::Horizontal,
		available_space: Size::MAX_CONTENT,
		vertical_margins_are_collapsible: Line::FALSE,
	};

	/// Basis for percentage margins, padding and borders.
	#[must_use]
	pub const fn percentage_basis(self) -> Option<f32> {
		match self.percentage_axis {
			AbsoluteAxis::Horizontal => self.parent_size.width,
			AbsoluteAxis::Vertical => self.parent_size.height,
		}
	}
}

/// The line of a list item's outside marker, as the host lays it out.
///
/// Block layout keeps the marker inside the item's content box as Blink
/// does (`UnpositionedListMarker`): content whose first baseline sits higher
/// than the marker's moves down to it, and an item without a line box holds
/// the marker's line at its top (csswg-drafts#2418).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarkerLine {
	/// Block size of the line.
	pub height:   f32,
	/// The marker's baseline, from the line's top.
	pub baseline: f32,
}

/// A box's first and last baselines, from the block start of its border box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Baselines {
	/// The first line's baseline.
	pub first: Option<f32>,
	/// The last line's baseline.
	pub last:  Option<f32>,
}

impl Baselines {
	/// No baselines.
	pub const NONE: Self = Self { first: None, last: None };

	/// Only a first baseline.
	#[must_use]
	pub const fn from_first(first: Option<f32>) -> Self {
		Self { first, last: None }
	}
}

/// The margins collapsing at one edge of a block: the largest positive and
/// the most negative.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CollapsibleMarginSet {
	/// The largest positive margin.
	positive: f32,
	/// The most negative margin.
	negative: f32,
}

impl CollapsibleMarginSet {
	/// No margins.
	pub const ZERO: Self = Self { positive: 0.0, negative: 0.0 };

	/// The set of one margin.
	#[must_use]
	pub const fn from_margin(margin: f32) -> Self {
		if margin >= 0.0 {
			Self { positive: margin, negative: 0.0 }
		} else {
			Self { positive: 0.0, negative: margin }
		}
	}

	/// `self` with `margin` collapsed in.
	#[must_use]
	pub const fn collapse_with_margin(mut self, margin: f32) -> Self {
		if margin >= 0.0 {
			self.positive = self.positive.max(margin);
		} else {
			self.negative = self.negative.min(margin);
		}
		self
	}

	/// `self` with `other` collapsed in.
	#[must_use]
	pub const fn collapse_with_set(mut self, other: Self) -> Self {
		self.positive = self.positive.max(other.positive);
		self.negative = self.negative.min(other.negative);
		self
	}

	/// The collapsed margin.
	#[must_use]
	pub const fn resolve(&self) -> f32 {
		self.positive + self.negative
	}
}

/// What a box reports to its parent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutOutput {
	/// Border-box size.
	pub size: Size<f32>,
	/// The box's scrollable overflow rectangle
	/// ([`Layout::scrollable_overflow`]).
	pub scrollable_overflow: Rect<f32>,
	/// First and last baselines.
	pub baselines: Baselines,
	/// The margins collapsing through the box's block start (block layout).
	pub top_margin: CollapsibleMarginSet,
	/// The margins collapsing through its block end.
	pub bottom_margin: CollapsibleMarginSet,
	/// Whether its top and bottom margins collapse through it (an empty
	/// block).
	pub margins_can_collapse_through: bool,
}

impl LayoutOutput {
	/// A hidden box's output: all zero.
	pub const HIDDEN: Self = Self {
		size: Size::ZERO,
		scrollable_overflow: Rect::ZERO,
		baselines: Baselines::NONE,
		top_margin: CollapsibleMarginSet::ZERO,
		bottom_margin: CollapsibleMarginSet::ZERO,
		margins_can_collapse_through: false,
	};

	/// An output of `size`, `scrollable_overflow` and `baselines`, without
	/// collapsible margins.
	#[must_use]
	pub const fn from_sizes_and_baselines(
		size: Size<f32>,
		scrollable_overflow: Rect<f32>,
		baselines: Baselines,
	) -> Self {
		Self { size, scrollable_overflow, baselines, ..Self::HIDDEN }
	}

	/// An output of `size` and `scrollable_overflow`.
	#[must_use]
	pub const fn from_sizes(size: Size<f32>, scrollable_overflow: Rect<f32>) -> Self {
		Self::from_sizes_and_baselines(size, scrollable_overflow, Baselines::NONE)
	}

	/// An output of `size` alone.
	#[must_use]
	pub const fn from_outer_size(size: Size<f32>) -> Self {
		Self::from_sizes(size, Rect::ZERO)
	}
}

/// A box's laid-out geometry, unrounded, in CSS px.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Layout {
	/// Border-box origin relative to the parent's border box (for an
	/// absolutely positioned box, its containing block's).
	pub location:            Point<f32>,
	/// Border-box size.
	pub size:                Size<f32>,
	/// The scrollable overflow rectangle
	/// (<https://www.w3.org/TR/css-overflow-3/#scrollable>, transforms
	/// aside): descendants' border boxes and unclipped overflow, from the
	/// padding box's top-left corner (the scroll origin). It contains the
	/// origin: `left`/`top` ≤ 0 (unreachable overflow), `right`/`bottom` ≥ 0
	/// (the scrollable extent).
	pub scrollable_overflow: Rect<f32>,
	/// Resolved border widths.
	pub border:              Rect<f32>,
	/// Resolved padding.
	pub padding:             Rect<f32>,
	/// Resolved margins (`auto` ones as distributed).
	pub margin:              Rect<f32>,
}

impl Layout {
	/// An all-zero layout (hidden boxes).
	pub const ZERO: Self = Self {
		location:            Point::ZERO,
		size:                Size::ZERO,
		scrollable_overflow: Rect::ZERO,
		border:              Rect::ZERO,
		padding:             Rect::ZERO,
		margin:              Rect::ZERO,
	};
}
