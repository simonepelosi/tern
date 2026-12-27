//! Block layout (CSS 2 §9.4.1, §10): block-level children stacked in a
//! block formatting context, with margin collapsing.

use crate::{
	absolute::{self, Area, Candidate, StaticPosition},
	align::contributed_baseline,
	float::{FloatContext, Floats},
	geometry::{AbsoluteAxis, Line, Point, Rect, Size},
	overflow,
	resolve::{MaybeMath, MaybeResolve, ResolveOrZero},
	style::{
		AlignContent, AlignItems, AvailableSpace, BoxSizing, Clear, Dimension, Display, Float,
		LengthAuto, Overflow, OverflowAlignment, Position,
	},
	tree::{
		Baselines, Bfc, CollapsibleMarginSet, Layout, LayoutInput, LayoutOutput, LayoutTree,
		MarkerLine, NodeId, RequestedAxis, RunMode, SizingMode,
	},
};

/// Below this, positions count as equal.
const EPSILON: f32 = 1.0 / 128.0;

/// Most layouts at one height a child establishing a formatting context
/// takes to fit the room floats leave it before it moves below them.
const MAX_FIT_TRIES: u32 = 4;

/// The block-axis offset `align-content` (with its `<overflow-position>`
/// `overflow`) gives a block container's in-flow content for `free_space`
/// between its content box and that content. The whole stack is one
/// alignment subject, so distributed keywords take their fallbacks
/// (`stretch` and `space-between` act as `start`, `space-around` and
/// `space-evenly` as `safe center`), and `flex-*` act as `start`/`end`
/// (<https://www.w3.org/TR/css-align-3/#distribution-block>). Without
/// `unsafe` the alignment is safe, as in Blink: content taller than the box
/// overflows only its end.
fn align_content_offset(
	align_content: AlignContent,
	overflow: OverflowAlignment,
	free_space: f32,
) -> f32 {
	let (fraction, safe) = match align_content {
		AlignContent::Normal
		| AlignContent::Start
		| AlignContent::FlexStart
		| AlignContent::Stretch
		| AlignContent::SpaceBetween => return 0.0,
		AlignContent::Center => (0.5, overflow != OverflowAlignment::Unsafe),
		AlignContent::End | AlignContent::FlexEnd => (1.0, overflow != OverflowAlignment::Unsafe),
		AlignContent::SpaceAround | AlignContent::SpaceEvenly => (0.5, true),
	};
	fraction
		* if safe {
			free_space.max(0.0)
		} else {
			free_space
		}
}

/// Per-child data accumulated over the algorithm.
pub(crate) struct BlockItem {
	/// The child.
	node_id:                  NodeId,
	/// Tables are not stretch-sized.
	is_table:                 bool,
	/// Compressible replaced boxes resolve an auto width to their intrinsic
	/// size <https://www.w3.org/TR/CSS22/visudet.html#block-replaced-width>.
	is_compressible_replaced: bool,
	/// Whether the child takes part in this block formatting context.
	is_in_same_bfc:           bool,
	/// Its own inline axis is perpendicular to this block's.
	orthogonal:               bool,
	/// `float` (`none` for an absolutely positioned child).
	float:                    Float,
	/// `clear`.
	clear:                    Clear,
	/// The `width`/`height` styles, for sizing keywords.
	size_style:               Size<Dimension>,
	/// The resolved preferred size.
	size:                     Size<Option<f32>>,
	/// The resolved minimum size.
	min_size:                 Size<Option<f32>>,
	/// The resolved maximum size.
	max_size:                 Size<Option<f32>>,
	/// `overflow`.
	overflow:                 Point<Overflow>,
	/// In flow or absolutely positioned.
	position:                 Position,
	/// `align-self`: the static position of an absolutely positioned child.
	align_self:               Option<AlignItems>,
	/// `justify-self`: in-flow alignment and absolute static position.
	justify_self:             Option<AlignItems>,
	/// Relative offsets.
	inset:                    Rect<LengthAuto>,
	/// Margins.
	margin:                   Rect<LengthAuto>,
	/// Resolved padding.
	padding:                  Rect<f32>,
	/// Resolved border widths.
	border:                   Rect<f32>,
	/// Padding plus border, per axis.
	padding_border_sum:       Size<f32>,
	/// An absolutely positioned child's static position: padding, border
	/// and margins counted, not insets.
	static_position:          Point<f32>,
	/// Whether margins collapse through the child.
	can_be_collapsed_through: bool,
	/// An in-flow child's layout, held back until `align-content` has
	/// shifted it.
	final_layout:             Option<Layout>,
}

/// Lays out block container `node` for `input`; `bfc` is [`Bfc::Parent`]
/// when it takes part in its parent's block formatting context.
pub fn layout(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	bfc: Bfc<'_>,
) -> LayoutOutput {
	let LayoutInput { known_dimensions, parent_size, run_mode, .. } = input;
	let style = tree.flow_style(node);
	let calc = |c, basis| tree.calc(c, basis);

	// A non-`normal` `align-content` makes a block container establish an
	// independent formatting context <https://drafts.csswg.org/css-align-3/#distribution-block>, as does
	// being a scroll container.
	let establishes_new_bfc =
		style.is_scroll_container() || style.align_content != AlignContent::Normal;
	let padding = style
		.padding
		.resolve_or_zero(input.percentage_basis(), calc);
	let border = style.border.resolve_or_zero(input.percentage_basis(), calc);
	let padding_border_size = (padding + border).sum_axes();
	let box_sizing_adjustment = if style.box_sizing == BoxSizing::ContentBox {
		padding_border_size
	} else {
		Size::ZERO
	};

	let min_size = style
		.min_size
		.maybe_resolve(parent_size, calc)
		.maybe_add(box_sizing_adjustment);
	let max_size = style
		.max_size
		.maybe_resolve(parent_size, calc)
		.maybe_add(box_sizing_adjustment);
	let clamped_style_size = if input.sizing_mode == SizingMode::InherentSize {
		style
			.size
			.maybe_resolve(parent_size, calc)
			.maybe_add(box_sizing_adjustment)
			.maybe_clamp(min_size, max_size)
	} else {
		Size::NONE
	};

	// If both min and max in a given axis are set and max <= min then this
	// determines the size in that axis
	let min_max_definite_size = min_size.zip_map(max_size, |min, max| match (min, max) {
		(Some(min), Some(max)) if max <= min => Some(min),
		_ => None,
	});

	let styled_based_known_dimensions = known_dimensions
		.or(min_max_definite_size)
		.or(clamped_style_size)
		.maybe_max(padding_border_size);

	// Short-circuit layout if the container's size is fully determined by the
	// container's size and the run mode is ComputeSize (and thus the
	// container's size is all that we're interested in)
	if run_mode == RunMode::ComputeSize {
		if let Size { width: Some(width), height: Some(height) } = styled_based_known_dimensions {
			return LayoutOutput::from_outer_size(Size { width, height });
		}

		// We can also short-circuit if the width is known and only the width has
		// been requested.
		if input.axis == RequestedAxis::Horizontal
			&& let Some(width) = styled_based_known_dimensions.width
		{
			return LayoutOutput::from_outer_size(Size { width, height: 0.0 });
		}
	}

	// A box in its parent's formatting context continues it, with its floats;
	// any other is its own root.
	let parent_floats = match bfc {
		Bfc::Parent(floats) if !establishes_new_bfc => Some(floats),
		_ => None,
	};
	inner(
		tree,
		node,
		LayoutInput { known_dimensions: styled_based_known_dimensions, ..input },
		parent_floats,
	)
}

/// Block layout of `node` once its known dimensions are settled;
/// `parent_floats` are the floats of its parent's block formatting context
/// when it takes part in it, `None` when it is the root of its own.
fn inner(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	parent_floats: Option<Floats<'_>>,
) -> LayoutOutput {
	let mut items = crate::scratch::take(tree, |s| &mut s.block_items);
	let output = inner_with_items(tree, node, input, parent_floats, &mut items);
	crate::scratch::give(tree, |s| &mut s.block_items, items);
	output
}

#[expect(clippy::too_many_lines, reason = "the block layout algorithm's steps")]
fn inner_with_items(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	parent_floats: Option<Floats<'_>>,
	items: &mut Vec<BlockItem>,
) -> LayoutOutput {
	let LayoutInput {
		known_dimensions,
		parent_size,
		available_space,
		run_mode,
		vertical_margins_are_collapsible,
		..
	} = input;
	let is_bfc_root = parent_floats.is_none();
	let mut own_floats = FloatContext::new();
	let mut floats = match parent_floats {
		Some(floats) => floats,
		None => own_floats.view(),
	};

	let style = tree.flow_style(node);
	let calc = |c, basis| tree.calc(c, basis);
	let raw_padding = style.padding;
	let raw_border = style.border;
	let raw_margin = style.margin;
	let padding = raw_padding.resolve_or_zero(input.percentage_basis(), calc);
	let border = raw_border.resolve_or_zero(input.percentage_basis(), calc);
	let padding_border = padding + border;
	let padding_border_size = padding_border.sum_axes();
	let content_box_inset = padding_border;

	let box_sizing_adjustment = if style.box_sizing == BoxSizing::ContentBox {
		padding_border_size
	} else {
		Size::ZERO
	};
	let size = style
		.size
		.maybe_resolve(parent_size, calc)
		.maybe_add(box_sizing_adjustment);
	let min_size = style
		.min_size
		.maybe_resolve(parent_size, calc)
		.maybe_add(box_sizing_adjustment);
	let max_size = style
		.max_size
		.maybe_resolve(parent_size, calc)
		.maybe_add(box_sizing_adjustment);

	let percentage_basis_dimensions = Size {
		width:  known_dimensions.width,
		height: known_dimensions
			.height
			.filter(|_| input.known_dimensions_are_definite.height),
	};
	let container_content_box_size =
		percentage_basis_dimensions.maybe_sub(content_box_inset.sum_axes());

	let is_scroll_container = style.is_scroll_container();
	let establishes_new_bfc = is_scroll_container || style.align_content != AlignContent::Normal;
	let is_absolute = style.position == Position::Absolute;

	// Determine margin collapsing behaviour
	//
	// Whether a child's margins could collapse through each of this box's
	// block-axis edges: the box does not establish a new BFC and has neither
	// border nor padding on that side.
	let children_margins_adjoin_own_edges = Line {
		start: vertical_margins_are_collapsible.start
			&& !establishes_new_bfc
			&& !is_absolute
			&& padding.top == 0.0
			&& border.top == 0.0,
		end:   vertical_margins_are_collapsible.end
			&& !establishes_new_bfc
			&& !is_absolute
			&& padding.bottom == 0.0
			&& border.bottom == 0.0,
	};
	let own_margins_collapse_with_children = Line {
		start: children_margins_adjoin_own_edges.start,
		end:   children_margins_adjoin_own_edges.end && size.height.is_none(),
	};
	let has_styles_preventing_being_collapsed_through = !style.is_block()
		|| is_bfc_root
		|| establishes_new_bfc
		|| is_absolute
		|| padding.top > 0.0
		|| padding.bottom > 0.0
		|| border.top > 0.0
		|| border.bottom > 0.0;

	let align_content = style.align_content;
	let align_content_overflow = style.align_content_overflow;
	let justify_items = style.justify_items;

	// 1. Generate items
	generate_item_list(&*tree, node, container_content_box_size, items);

	// 2. Compute container width
	let container_outer_width = known_dimensions.width.unwrap_or_else(|| {
		let available_width = available_space
			.width
			.maybe_sub(content_box_inset.horizontal_axis_sum());
		let intrinsic_width = determine_content_based_container_width(tree, items, available_width)
			+ content_box_inset.horizontal_axis_sum();
		intrinsic_width
			.maybe_clamp(min_size.width, max_size.width)
			.maybe_max(Some(padding_border_size.width))
	});

	// Short-circuit if computing size and both dimensions known
	if let (RunMode::ComputeSize, Some(container_outer_height)) = (run_mode, known_dimensions.height)
	{
		return LayoutOutput::from_outer_size(Size {
			width:  container_outer_width,
			height: container_outer_height,
		});
	}

	// We can also short-circuit if the width is known and only the width has
	// been requested.
	if run_mode == RunMode::ComputeSize && input.axis == RequestedAxis::Horizontal {
		return LayoutOutput::from_outer_size(Size { width: container_outer_width, height: 0.0 });
	}

	// Under `SizingMode::ContentSize` the container's own `height`/`min-height`
	// are ignored, so they cannot serve as the percentage basis for children
	// either (https://drafts.csswg.org/css-flexbox/#min-size-auto: the content size suggestion
	// must not be influenced by the item's specified height).
	let container_percentage_resolution_height = percentage_basis_dimensions.height.or_else(|| {
		if input.sizing_mode == SizingMode::InherentSize {
			size.height.maybe_max(min_size.height)
		} else {
			None
		}
	});

	// 3. Perform final item layout and return content height
	//
	// Percentage padding and borders resolve against the *containing block's*
	// width (`parent_size`), not the box's own width. These only differ when
	// the box has a non-stretch width. Fall back to the box's own width when
	// the parent size is unknown (e.g. at the root of the layout tree).
	let percentage_resolution_width = input.percentage_basis().unwrap_or(container_outer_width);
	let calc = |c, basis| tree.calc(c, basis);
	let resolved_padding = raw_padding.resolve_or_zero(Some(percentage_resolution_width), calc);
	let resolved_border = raw_border.resolve_or_zero(Some(percentage_resolution_width), calc);
	let resolved_content_box_inset = resolved_padding + resolved_border;
	let marker = tree.marker_line(node);
	let (
		mut inflow_overflow_rect,
		intrinsic_outer_height,
		first_child_top_margin_set,
		last_child_bottom_margin_set,
		mut first_baseline,
	) = perform_final_layout_on_in_flow_children(
		tree,
		run_mode,
		items,
		container_outer_width,
		container_percentage_resolution_height,
		resolved_content_box_inset,
		resolved_border,
		justify_items,
		own_margins_collapse_with_children,
		is_scroll_container,
		marker,
		&mut floats,
	);
	// The root of a block formatting context contains its floats (CSS 2.1
	// §10.6.7); another block's height leaves them out.
	let intrinsic_outer_height = match floats.bottom().filter(|_| is_bfc_root) {
		Some(bottom) => intrinsic_outer_height.max(bottom + resolved_content_box_inset.bottom),
		None => intrinsic_outer_height,
	};
	// An outside list marker with no line box to sit on takes a line of its
	// own at the content box's top (Blink's `AddToBoxWithoutLineBoxes`).
	let intrinsic_outer_height = match marker.filter(|_| first_baseline.is_none()) {
		Some(line) => {
			intrinsic_outer_height.max(resolved_content_box_inset.vertical_axis_sum() + line.height)
		},
		None => intrinsic_outer_height,
	};

	let container_outer_height = known_dimensions
		.height
		.unwrap_or_else(|| intrinsic_outer_height.maybe_clamp(min_size.height, max_size.height))
		.maybe_max(Some(padding_border_size.height));
	let final_outer_size = Size { width: container_outer_width, height: container_outer_height };

	// CSS2 §8.3.1: the bottom margin of a block with `height: auto` collapses
	// with its last in-flow child's bottom margin only if the box's
	// `min-height` is less than the box's used height. When `min-height`
	// determines the used height, the last child's bottom margin no longer
	// adjoins the box's bottom edge, so it stays inside the box instead of
	// collapsing with the box's own bottom margin. (`max-height` has no such
	// effect.)
	let height_constrained_by_min_height =
		matches!(min_size.height, Some(h) if h > 0.0 && h >= container_outer_height);
	let own_bottom_margin_collapses_with_children =
		own_margins_collapse_with_children.end && !height_constrained_by_min_height;

	// Apply `align-content` to in-flow items if requested. The per-item layouts
	// were held back in `item.final_layout` so that this step can shift
	// `location.y` before tree commit.
	//
	// For block layout the entire stack of in-flow children is treated as a
	// single alignment subject that shifts by one offset, with zero
	// inter-item gap.
	if align_content != AlignContent::Normal {
		let container_inner_height =
			container_outer_height - resolved_content_box_inset.vertical_axis_sum();
		let inflow_content_height =
			intrinsic_outer_height - resolved_content_box_inset.vertical_axis_sum();
		let free_space = container_inner_height - inflow_content_height;
		let group_offset = align_content_offset(align_content, align_content_overflow, free_space);
		first_baseline = first_baseline.map(|baseline| baseline + group_offset);
		for item in items.iter_mut() {
			if let Some(layout) = item.final_layout.as_mut() {
				layout.location.y += group_offset;
			}
			// The static positions of absolutely positioned children move with the
			// in-flow content
			if item.position == Position::Absolute {
				item.static_position.y += group_offset;
			}
		}
		let any_in_flow = items.iter().any(|item| item.final_layout.is_some());
		if any_in_flow {
			inflow_overflow_rect = Rect::ZERO;
			for item in items.iter() {
				if let Some(layout) = item.final_layout.as_ref() {
					let contribution_location = Point {
						x: layout.location.x - resolved_border.left,
						y: layout.location.y - resolved_border.top,
					};
					inflow_overflow_rect = inflow_overflow_rect.union(overflow::contribution(
						contribution_location,
						layout.size,
						layout.scrollable_overflow,
						item.overflow,
						is_scroll_container,
					));
				}
			}
		}
	}

	// Determine whether this node can be collapsed through
	let all_in_flow_children_can_be_collapsed_through = items
		.iter()
		.all(|item| item.position == Position::Absolute || item.can_be_collapsed_through);
	// CSS2 §8.3.1: a box's top and bottom margins collapse through it only if
	// its *used* height is zero, so `height`/`min-height`/`max-height` are
	// judged by the height they resolve to (e.g. `height: 1px; max-height: 0`
	// collapses, `min-height: 1%` under an auto-height parent collapses)
	// rather than by their computed values.
	let can_be_collapsed_through = !has_styles_preventing_being_collapsed_through
		&& container_outer_height == 0.0
		&& all_in_flow_children_can_be_collapsed_through;

	let calc = |c, basis| tree.calc(c, basis);
	let mut output = LayoutOutput {
		size: final_outer_size,
		scrollable_overflow: Rect::ZERO,
		baselines: Baselines::from_first(first_baseline),
		top_margin: if own_margins_collapse_with_children.start {
			first_child_top_margin_set
		} else {
			let margin_top = raw_margin
				.top
				.resolve_or_zero(input.percentage_basis(), calc);
			CollapsibleMarginSet::from_margin(margin_top)
		},
		bottom_margin: if own_bottom_margin_collapses_with_children {
			last_child_bottom_margin_set
		} else {
			let margin_bottom = raw_margin
				.bottom
				.resolve_or_zero(input.percentage_basis(), calc);
			CollapsibleMarginSet::from_margin(margin_bottom)
		},
		margins_can_collapse_through: can_be_collapsed_through,
	};

	// Short-circuit if computing size.
	//
	// Note: it is important that we return the margin-collapsing related outputs
	// here as Parent block containers rely on the
	// `top_margin`/`bottom_margin` of their children to compute their own
	// intrinsic height.
	if run_mode == RunMode::ComputeSize {
		return output;
	}

	// Commit deferred child layouts to the tree.
	for item in items.iter() {
		if let Some(layout) = item.final_layout.as_ref() {
			tree.set_layout(item.node_id, layout);
		}
	}

	// 4. Collect the absolutely positioned children in document order,
	//    positioned against the padding box.
	let absolute_position_area = final_outer_size - resolved_border.sum_axes();
	let absolute_position_offset = Point { x: resolved_border.left, y: resolved_border.top };
	let area = Area { size: absolute_position_area, offset: absolute_position_offset };
	let mut candidates = crate::scratch::take(tree, |s| &mut s.abs_candidates);
	for item in items.iter() {
		if item.position != Position::Absolute {
			continue;
		}
		// The static-position rectangle of an absolutely positioned child of a
		// block container spans the container's content box in the
		// inline axis, and is a zero-height line at the child's
		// hypothetical position in the block axis. The child's self-alignment
		// properties determine how it is aligned within that rectangle.
		// <https://www.w3.org/TR/css-position-3/#staticpos-rect>
		let inline_area = Line {
			start: resolved_content_box_inset.left,
			end:   container_outer_width - resolved_content_box_inset.right,
		};
		let block_area = Line { start: item.static_position.y, end: item.static_position.y };
		// A `justify_self` of `None` takes the container's `justify-items`.
		// Block containers have no `align-items`, so an `align_self`
		// of `None` behaves as `normal`.
		let justify_self = item.justify_self.unwrap_or(justify_items);
		let align_self = item.align_self.unwrap_or(AlignItems::Normal);
		candidates.push(Candidate {
			node: item.node_id,
			static_position: Point {
				x: StaticPosition::aligned(justify_self, inline_area),
				y: StaticPosition::aligned(align_self, block_area),
			},
			area,
			origin: absolute_position_offset,
		});
	}

	// A scroll container's own padding at the end of the content is part of its
	// scrollable overflow region, so it is included in the in-flow overflow
	// rect. Boxes that are not scroll containers do not extend their overflow
	// region by their own padding.
	if is_scroll_container {
		inflow_overflow_rect.right += resolved_padding.right;
		inflow_overflow_rect.bottom += resolved_padding.bottom;
	}
	output.scrollable_overflow = inflow_overflow_rect;

	// 5. Perform hidden layout on hidden children
	for index in 0..tree.children(node).len() {
		let child = tree.children(node)[index];
		if tree.style(child).display == Display::None {
			tree.set_layout(child, &Layout::ZERO);
			tree.perform_child_layout(
				child,
				Size::NONE,
				Size::NONE,
				Size::MAX_CONTENT,
				SizingMode::InherentSize,
				Line::FALSE,
			);
		}
	}

	// 6. Place the absolutely positioned children
	absolute::layout(tree, node, &candidates, &mut output.scrollable_overflow);
	crate::scratch::give(tree, |s| &mut s.abs_candidates, candidates);

	output
}

/// One [`BlockItem`] per generated child of `node` (`display: none`
/// children generate none), sizes resolved against `node_inner_size`.
fn generate_item_list(
	tree: &impl LayoutTree,
	node: NodeId,
	node_inner_size: Size<Option<f32>>,
	items: &mut Vec<BlockItem>,
) {
	let calc = |c, basis| tree.calc(c, basis);
	let children = tree.children(node);
	let parent_axes = tree.algorithm_axes();
	items.clear();
	let mut reserved = false;
	for &child in children {
		let child_style = tree.flow_style(child);
		if child_style.display == Display::None {
			continue;
		}
		if !reserved {
			items.reserve(children.len());
			reserved = true;
		}
		let padding = child_style
			.padding
			.resolve_or_zero(node_inner_size.width, calc);
		let border = child_style
			.border
			.resolve_or_zero(node_inner_size.width, calc);
		let pb_sum = (padding + border).sum_axes();
		let box_sizing_adjustment = if child_style.box_sizing == BoxSizing::ContentBox {
			pb_sum
		} else {
			Size::ZERO
		};

		let position = child_style.position;
		let is_table = child_style.is_table();

		// An absolutely positioned box does not float (CSS 2.1 §9.7).
		let float = if position == Position::Absolute {
			Float::None
		} else {
			child_style.float
		};
		// A float establishes its own formatting context.
		let child_axes = tree.flow_axes(child);
		let is_in_same_bfc = child_axes.writing_mode == parent_axes.writing_mode
			&& child_style.is_block()
			&& !is_table
			&& position != Position::Absolute
			&& float == Float::None
			&& !child_style.is_scroll_container()
			&& child_style.align_content == AlignContent::Normal;

		items.push(BlockItem {
			node_id: child,
			is_table,
			is_compressible_replaced: child_style.is_compressible_replaced(),
			is_in_same_bfc,
			orthogonal: child_axes.is_vertical() != parent_axes.is_vertical(),
			float,
			clear: child_style.clear,
			size_style: child_style.size,
			size: child_style
				.size
				.maybe_resolve(node_inner_size, calc)
				.maybe_add(box_sizing_adjustment),
			min_size: child_style
				.min_size
				.maybe_resolve(node_inner_size, calc)
				.maybe_add(box_sizing_adjustment),
			max_size: child_style
				.max_size
				.maybe_resolve(node_inner_size, calc)
				.maybe_add(box_sizing_adjustment),
			overflow: child_style.overflow,
			position,
			align_self: child_style.align_self,
			justify_self: child_style.justify_self,
			inset: child_style.inset,
			margin: child_style.margin,
			padding,
			border,
			padding_border_sum: pb_sum,

			// Computed later
			static_position: Point::ZERO,
			can_be_collapsed_through: false,
			final_layout: None,
		});
	}
}

/// The offset `position: relative` gives a box by its `inset` (CSS2.2
/// 9.4.3). Percentages resolve against the containing block's content box
/// (`parent_size`), unresolvable ones act as `auto`; `top` wins over
/// `bottom` and `left` over `right`.
fn resolve_relative_offset(
	item: &BlockItem,
	parent_size: Size<Option<f32>>,
	tree: &impl LayoutTree,
) -> Point<f32> {
	if item.position != Position::Relative {
		return Point::ZERO;
	}
	let calc = |c, basis| tree.calc(c, basis);
	let inset = item
		.inset
		.zip_size(parent_size, |p, s| p.maybe_resolve(s, calc));
	Point {
		x: inset
			.left
			.or_else(|| inset.right.map(|x| -x))
			.unwrap_or(0.0),
		y: inset
			.top
			.or_else(|| inset.bottom.map(|x| -x))
			.unwrap_or(0.0),
	}
}

/// The content-based width of a container whose width is not known: its
/// widest in-flow child's margin box.
fn determine_content_based_container_width(
	tree: &mut impl LayoutTree,
	items: &[BlockItem],
	available_width: AvailableSpace,
) -> f32 {
	let available_space = Size { width: available_width, height: AvailableSpace::MinContent };

	let mut max_child_width: f32 = 0.0;
	for item in items
		.iter()
		.filter(|item| item.position != Position::Absolute)
	{
		let known_dimensions = item.size.maybe_clamp(item.min_size, item.max_size);

		let item_x_margin_sum = item
			.margin
			.resolve_or_zero(available_space.width.into_option(), |c, basis| tree.calc(c, basis))
			.horizontal_axis_sum();
		let width = known_dimensions.width.unwrap_or_else(|| {
			let item_available_width = item
				.size_style
				.width
				.sizing_keyword()
				.unwrap_or_else(|| available_space.width.maybe_sub(item_x_margin_sum));
			tree.measure_child_size(
				item.node_id,
				known_dimensions,
				Size::NONE,
				Size { width: item_available_width, height: available_space.height },
				SizingMode::InherentSize,
				AbsoluteAxis::Horizontal,
				// Must match the value passed when laying the item out (see
				// `Cache`)
				if item.is_in_same_bfc {
					Line::TRUE
				} else {
					Line::FALSE
				},
			)
		});

		let width = width.max(item.padding_border_sum.width) + item_x_margin_sum;

		max_child_width = max_child_width.max(width);
	}

	max_child_width
}

/// Lays out each child at its final size and position (held back in
/// `final_layout`); returns the in-flow scrollable overflow, the content
/// height, the margins collapsing through the top and bottom edges, and the
/// first baseline. Floated children are placed among `floats`, the floats of
/// the block formatting context seen from this box; the child carrying the
/// first baseline moves down until an outside `marker` on it stays inside
/// the content box.
#[expect(clippy::too_many_arguments, reason = "the container's resolved geometry")]
#[expect(clippy::too_many_lines, reason = "one pass over the children, as in CSS 2 §10")]
fn perform_final_layout_on_in_flow_children(
	tree: &mut impl LayoutTree,
	run_mode: RunMode,
	items: &mut [BlockItem],
	container_outer_width: f32,
	container_percentage_resolution_height: Option<f32>,
	resolved_content_box_inset: Rect<f32>,
	resolved_border: Rect<f32>,
	justify_items: AlignItems,
	own_margins_collapse_with_children: Line<bool>,
	is_scroll_container: bool,
	marker: Option<MarkerLine>,
	floats: &mut Floats<'_>,
) -> (Rect<f32>, f32, CollapsibleMarginSet, CollapsibleMarginSet, Option<f32>) {
	// Resolve container_inner_width for sizing child nodes using initial
	// content_box_inset
	let container_inner_width =
		(container_outer_width - resolved_content_box_inset.horizontal_axis_sum()).max(0.0);
	let container_percentage_resolution_height = container_percentage_resolution_height
		.maybe_sub(resolved_content_box_inset.vertical_axis_sum());
	let parent_size =
		Size { width: Some(container_inner_width), height: container_percentage_resolution_height };
	// The content box's inline edges, between which children and floats go.
	let content = Line {
		start: resolved_content_box_inset.left,
		end:   resolved_content_box_inset.left + container_inner_width,
	};

	let mut inflow_overflow_rect = Rect::ZERO;
	let mut committed_y_offset = resolved_content_box_inset.top;
	let mut y_offset_for_absolute = resolved_content_box_inset.top;
	let mut first_child_top_margin_set = CollapsibleMarginSet::ZERO;
	let mut active_collapsible_margin_set = CollapsibleMarginSet::ZERO;
	let mut is_collapsing_with_first_margin_set = true;
	let mut first_baseline: Option<f32> = None;

	for item in items.iter_mut() {
		if item.position == Position::Absolute {
			item.static_position = Point { x: content.start, y: y_offset_for_absolute };
			continue;
		}

		let item_margin = item
			.margin
			.map(|margin| margin.resolve_to_option(container_inner_width, |c, b| tree.calc(c, b)));
		let item_non_auto_margin = item_margin.map(|m| m.unwrap_or(0.0));
		let item_non_auto_x_margin_sum = item_non_auto_margin.horizontal_axis_sum();
		// Whether the margins collapsing above the child resolve inside this
		// box; else they collapse through its top edge.
		let margins_resolve =
			!is_collapsing_with_first_margin_set || !own_margins_collapse_with_children.start;

		if item.float != Float::None {
			// A float goes no higher than where the next in-flow box would.
			let top = committed_y_offset
				+ if margins_resolve {
					active_collapsible_margin_set.resolve()
				} else {
					0.0
				};
			let layout = place_float(
				tree,
				item,
				run_mode,
				parent_size,
				item_non_auto_margin,
				top,
				content,
				floats,
			);
			let contribution_location = Point {
				x: layout.location.x - resolved_border.left,
				y: layout.location.y - resolved_border.top,
			};
			inflow_overflow_rect = inflow_overflow_rect.union(overflow::contribution(
				contribution_location,
				layout.size,
				layout.scrollable_overflow,
				item.overflow,
				is_scroll_container,
			));
			// Out of flow: margins collapse past it.
			item.can_be_collapsed_through = true;
			item.final_layout = Some(layout);
			continue;
		}

		let mut y_margin_offset: f32 = 0.0;
		// The top border edge `clear` moves the child down to, below the
		// floats it clears, when its margins would put it higher.
		let mut clearance = None;
		// The room the child is laid out in (the content box but beside
		// floats), the top of a child establishing its own formatting
		// context, its layout and its `justify-self` when neither `normal`
		// nor `stretch`.
		let (band_left, band_width, independent_top, item_layout, non_stretch_justify_self) = if item
			.is_in_same_bfc
		{
			let stretch_width = (container_inner_width - item_non_auto_x_margin_sum).max(0.0);
			let (inputs, non_stretch) =
				in_flow_input(tree, item, run_mode, parent_size, stretch_width, justify_items);
			// Where its top border edge goes if its own top margin is all that
			// collapses there; the floats it sees are placed from there.
			let estimate = committed_y_offset
				+ if margins_resolve {
					active_collapsible_margin_set
						.collapse_with_margin(item_non_auto_margin.top)
						.resolve()
				} else {
					0.0
				};
			if item.clear != Clear::None {
				clearance = floats
					.clearance(item.clear)
					.filter(|&below| below > estimate);
			}
			let left_margin = item_margin.left.unwrap_or_else(|| {
				inputs
					.known_dimensions
					.width
					.map_or(0.0, |width| auto_margin_size(stretch_width - width, item_margin))
			});
			let mut origin =
				Point { x: content.start + left_margin, y: clearance.unwrap_or(estimate) };
			let mark = floats.mark();
			let mut output = tree.layout_child(item.node_id, inputs, Bfc::Parent(floats.at(origin)));
			// Margins of its first children collapsing through its top move it
			// further: floats placed or read from the estimate are placed
			// again from where it is.
			let top = clearance.unwrap_or_else(|| {
				committed_y_offset
					+ if margins_resolve {
						let top_margin_set = output
							.top_margin
							.collapse_with_margin(item_margin.top.unwrap_or(0.0));
						active_collapsible_margin_set
							.collapse_with_set(top_margin_set)
							.resolve()
					} else {
						0.0
					}
			});
			if (top - origin.y).abs() > EPSILON && floats.used_since(mark) {
				floats.rewind(mark);
				origin.y = top;
				output = tree.layout_child(item.node_id, inputs, Bfc::Parent(floats.at(origin)));
			}
			floats.finish(mark);
			(content.start, container_inner_width, 0.0, output, non_stretch)
		} else {
			// Set y_margin_offset (different bfc child)
			if margins_resolve {
				y_margin_offset = active_collapsible_margin_set
					.collapse_with_margin(item_non_auto_margin.top)
					.resolve();
			}
			let mut top = committed_y_offset + y_margin_offset;
			if item.clear != Clear::None
				&& let Some(below) = floats.clearance(item.clear).filter(|&below| below > top)
			{
				clearance = Some(below);
				top = below;
			}
			if floats.reaches_below(top) {
				beside_floats(
					tree,
					item,
					run_mode,
					parent_size,
					justify_items,
					item_non_auto_x_margin_sum,
					top,
					content,
					floats,
				)
			} else {
				let stretch_width = (container_inner_width - item_non_auto_x_margin_sum).max(0.0);
				let (inputs, non_stretch) =
					in_flow_input(tree, item, run_mode, parent_size, stretch_width, justify_items);
				let output = tree.layout_child(item.node_id, inputs, Bfc::Own);
				(content.start, container_inner_width, top, output, non_stretch)
			}
		};
		let final_size = item_layout.size;
		let stretch_width = (band_width - item_non_auto_x_margin_sum).max(0.0);

		let top_margin_set = item_layout
			.top_margin
			.collapse_with_margin(item_margin.top.unwrap_or(0.0));
		let bottom_margin_set = item_layout
			.bottom_margin
			.collapse_with_margin(item_margin.bottom.unwrap_or(0.0));

		// Expand auto margins to fill available space
		// Note: Vertical auto-margins for relatively positioned block items
		// simply resolve to 0. See: https://www.w3.org/TR/CSS21/visudet.html#abs-non-replaced-width
		let x_axis_auto_margin_size = auto_margin_size(stretch_width - final_size.width, item_margin);
		let resolved_margin = Rect {
			left:   item_margin.left.unwrap_or(x_axis_auto_margin_size),
			right:  item_margin.right.unwrap_or(x_axis_auto_margin_size),
			top:    item_margin.top.unwrap_or(0.0),
			bottom: item_margin.bottom.unwrap_or(0.0),
		};

		// Resolve item inset
		let inset_offset = resolve_relative_offset(item, parent_size, &*tree);

		// Set y_margin_offset (same bfc child)
		if item.is_in_same_bfc && margins_resolve {
			y_margin_offset = active_collapsible_margin_set
				.collapse_with_set(top_margin_set)
				.resolve();
		}

		// Clearance keeps margins from collapsing through the child.
		item.can_be_collapsed_through =
			item_layout.margins_can_collapse_through && clearance.is_none();
		let mut location = if item.is_in_same_bfc {
			Point {
				x: band_left + inset_offset.x + resolved_margin.left,
				y: clearance.unwrap_or(committed_y_offset + y_margin_offset) + inset_offset.y,
			}
		} else {
			Point {
				x: band_left + resolved_margin.left + inset_offset.x,
				y: independent_top + inset_offset.y,
			}
		};

		// Apply alignment. `justify-self` aligns the item's margin box within its
		// alignment container, but auto margins (which have already
		// absorbed the free space) take precedence over it.
		let has_auto_x_margin = item_margin.left.is_none() || item_margin.right.is_none();
		let item_outer_width = item_layout.size.width + resolved_margin.horizontal_axis_sum();
		if let (Some(justify_self), false) = (non_stretch_justify_self, has_auto_x_margin) {
			let free_x_space = band_width - item_outer_width;
			let offset = match justify_self {
				AlignItems::Center => free_x_space / 2.0,
				AlignItems::End | AlignItems::FlexEnd => free_x_space,
				_ => 0.0,
			};
			location.x = band_left + resolved_margin.left + inset_offset.x + offset;
		}

		// A block container's first baseline is the first baseline of its first
		// in-flow child that has one. The child's relative offset does not
		// affect it. A list item's marker sits on it: content whose baseline is
		// higher than the marker's moves down rather than the marker sticking
		// out above the item (Blink's `UnpositionedListMarker::AddToBox`).
		if first_baseline.is_none()
			&& let Some(baseline) = contributed_baseline(
				item_layout.baselines.first,
				item_layout.size.height,
				item.overflow.y,
			) {
			let mut at = location.y - inset_offset.y + baseline;
			if let Some(marker) = marker {
				let push = (resolved_content_box_inset.top + marker.baseline - at).max(0.0);
				location.y += push;
				at += push;
			}
			first_baseline = Some(at);
		}

		// Held back so that `align-content` can shift `location.y` before the
		// layout is committed.
		item.final_layout = Some(Layout {
			location,
			size: item_layout.size,
			scrollable_overflow: item_layout.scrollable_overflow,
			border: item.border,
			padding: item.padding,
			margin: resolved_margin,
		});

		let contribution_location =
			Point { x: location.x - resolved_border.left, y: location.y - resolved_border.top };
		inflow_overflow_rect = inflow_overflow_rect.union(overflow::contribution(
			contribution_location,
			final_size,
			item_layout.scrollable_overflow,
			item.overflow,
			is_scroll_container,
		));

		// Update first_child_top_margin_set
		if is_collapsing_with_first_margin_set {
			if clearance.is_some() {
				// Clearance separates the child's margins from this box's top.
				is_collapsing_with_first_margin_set = false;
			} else if item.can_be_collapsed_through {
				first_child_top_margin_set = first_child_top_margin_set
					.collapse_with_set(top_margin_set)
					.collapse_with_set(bottom_margin_set);
			} else {
				first_child_top_margin_set =
					first_child_top_margin_set.collapse_with_set(top_margin_set);
				is_collapsing_with_first_margin_set = false;
			}
		}

		// Update active_collapsible_margin_set
		if item.can_be_collapsed_through {
			active_collapsible_margin_set = active_collapsible_margin_set
				.collapse_with_set(top_margin_set)
				.collapse_with_set(bottom_margin_set);
			y_offset_for_absolute = committed_y_offset + item_layout.size.height + y_margin_offset;
		} else {
			committed_y_offset = location.y - inset_offset.y + item_layout.size.height;
			active_collapsible_margin_set = bottom_margin_set;
			y_offset_for_absolute = committed_y_offset + active_collapsible_margin_set.resolve();
		}
	}
	let last_child_bottom_margin_set = active_collapsible_margin_set;
	let bottom_y_margin_offset = if own_margins_collapse_with_children.end {
		0.0
	} else {
		last_child_bottom_margin_set.resolve()
	};

	committed_y_offset += resolved_content_box_inset.bottom + bottom_y_margin_offset;
	let content_height = committed_y_offset.max(0.0);
	(
		inflow_overflow_rect,
		content_height,
		first_child_top_margin_set,
		last_child_bottom_margin_set,
		first_baseline,
	)
}

/// What each `auto` horizontal margin of a child with margins `item_margin`
/// takes of `free_space`.
fn auto_margin_size(free_space: f32, item_margin: Rect<Option<f32>>) -> f32 {
	let auto_margin_count =
		u8::from(item_margin.left.is_none()) + u8::from(item_margin.right.is_none());
	if auto_margin_count > 0 {
		free_space.max(0.0) / f32::from(auto_margin_count)
	} else {
		0.0
	}
}

/// The request laying in-flow `item` out, its auto width stretching to
/// `stretch_width`, and its `justify-self` when neither `normal` nor
/// `stretch`.
fn in_flow_input(
	tree: &mut impl LayoutTree,
	item: &BlockItem,
	run_mode: RunMode,
	parent_size: Size<Option<f32>>,
	stretch_width: f32,
	justify_items: AlignItems,
) -> (LayoutInput, Option<AlignItems>) {
	// `justify-self` on an in-flow block-level box (css-align-3 §6.1.1).
	// `None` takes the container's `justify-items`, and `normal` lays
	// the box out according to the default block layout rules.
	// `stretch` does too: the default rules already stretch an
	// auto-width box, so it only differs from `normal` for tables and
	// replaced boxes, which would otherwise resolve their own width.
	let justify_self = item.justify_self.unwrap_or(justify_items);
	let is_stretch = justify_self == AlignItems::Stretch;
	// The `justify-self` if it is neither `normal` nor `stretch`
	let non_stretch_justify_self = match justify_self {
		AlignItems::Normal | AlignItems::Stretch => None,
		_ => Some(justify_self),
	};
	// Must match the value passed when laying the item out (see `Cache`)
	let vertical_margins_are_collapsible = if item.is_in_same_bfc {
		Line::TRUE
	} else {
		Line::FALSE
	};

	// Unless stretched, tables and compressible replaced elements resolve
	// their own width <https://www.w3.org/TR/CSS22/visudet.html#block-replaced-width>
	let known_dimensions = if (item.is_table || item.is_compressible_replaced) && !is_stretch {
		Size::NONE
	} else {
		// The automatic width of a block-level box whose `justify-self` is
		// neither `normal` nor `stretch` is `fit-content` rather than
		// `stretch`: measured in the stretch width. `min-content`/
		// `max-content` widths measure under that constraint.
		let item_available_width = if (non_stretch_justify_self.is_some()
			|| (item.orthogonal && !is_stretch))
			&& item.size_style.width.is_auto()
		{
			Some(AvailableSpace::Definite(stretch_width))
		} else {
			item.size_style.width.sizing_keyword()
		};
		let keyword_width = item_available_width.map(|item_available_width| {
			tree.measure_child_size(
				item.node_id,
				Size::NONE,
				parent_size,
				Size { width: item_available_width, height: AvailableSpace::MaxContent },
				SizingMode::InherentSize,
				AbsoluteAxis::Horizontal,
				vertical_margins_are_collapsible,
			)
		});

		item
			.size
			.map_width(|width| {
				Some(
					width
						.or(keyword_width)
						.unwrap_or(stretch_width)
						.maybe_clamp(item.min_size.width, item.max_size.width),
				)
			})
			.maybe_clamp(item.min_size, item.max_size)
	};

	let input = LayoutInput {
		run_mode,
		sizing_mode: SizingMode::InherentSize,
		axis: RequestedAxis::Both,
		known_dimensions,
		known_dimensions_are_definite: Size { width: true, height: true },
		parent_size,
		// Vertical available space in block flow is indefinite, NOT a
		// min-content constraint: MaxContent is the representation of
		// "indefinite". Passing MinContent here made every descendant grid
		// believe it was being sized under a min-content constraint, in which
		// the maximize-tracks step has zero free space — so auto rows
		// containing only scroll-container items (overflow != visible,
		// automatic minimum size = 0) collapsed to zero height. Browsers size
		// such rows to the item's content.
		available_space: Size {
			width:  AvailableSpace::Definite(stretch_width),
			height: AvailableSpace::MaxContent,
		},
		percentage_axis: AbsoluteAxis::Horizontal,
		vertical_margins_are_collapsible,
	};
	(input, non_stretch_justify_self)
}

/// Lays floated `item` out and places it among `floats` (CSS 2.1 §9.5.1)
/// between the content box's inline edges `content`, no higher than `top`;
/// returns its layout. An auto width shrinks to fit (§10.3.5) the content
/// box less its margins `margin` (whose `auto`s are 0, §10.3.5 and
/// §10.6.6); margins of a float never collapse.
#[expect(clippy::too_many_arguments, reason = "the container's resolved geometry")]
fn place_float(
	tree: &mut impl LayoutTree,
	item: &BlockItem,
	run_mode: RunMode,
	parent_size: Size<Option<f32>>,
	margin: Rect<f32>,
	top: f32,
	content: Line<f32>,
	floats: &mut Floats<'_>,
) -> Layout {
	let known = item.size.maybe_clamp(item.min_size, item.max_size);
	let width = known.width.unwrap_or_else(|| {
		let mut measure = |space: AvailableSpace| {
			tree.measure_child_size(
				item.node_id,
				Size { width: None, height: known.height },
				parent_size,
				Size { width: space, height: AvailableSpace::MaxContent },
				SizingMode::InherentSize,
				AbsoluteAxis::Horizontal,
				Line::FALSE,
			)
		};
		let width = if let Some(space) = item.size_style.width.sizing_keyword() {
			measure(space)
		} else {
			let available = (content.end - content.start - margin.horizontal_axis_sum()).max(0.0);
			let min = measure(AvailableSpace::MinContent);
			let max = measure(AvailableSpace::MaxContent);
			max.min(min.max(available))
		};
		width.maybe_clamp(item.min_size.width, item.max_size.width)
	});
	let width = width.max(item.padding_border_sum.width);
	let output = tree.layout_child(
		item.node_id,
		LayoutInput {
			run_mode,
			sizing_mode: SizingMode::InherentSize,
			axis: RequestedAxis::Both,
			known_dimensions: Size { width: Some(width), height: known.height },
			known_dimensions_are_definite: Size { width: true, height: true },
			parent_size,
			available_space: Size {
				width:  AvailableSpace::Definite(width),
				height: AvailableSpace::MaxContent,
			},
			percentage_axis: AbsoluteAxis::Horizontal,
			vertical_margins_are_collapsible: Line::FALSE,
		},
		Bfc::Own,
	);
	let outer = Size {
		width:  (output.size.width + margin.horizontal_axis_sum()).max(0.0),
		height: (output.size.height + margin.vertical_axis_sum()).max(0.0),
	};
	let at = floats.place(item.float, outer, top, content.start, content.end, item.clear);
	let inset_offset = resolve_relative_offset(item, parent_size, &*tree);
	Layout {
		location: Point {
			x: at.x + margin.left + inset_offset.x,
			y: at.y + margin.top + inset_offset.y,
		},
		size: output.size,
		scrollable_overflow: output.scrollable_overflow,
		border: item.border,
		padding: item.padding,
		margin,
	}
}

/// Lays in-flow `item`, which establishes its own formatting context, out
/// beside `floats` (CSS 2.1 §9.5: its border box overlaps none of them):
/// no higher than `top`, at the first height where the room they leave
/// between the content box's inline edges `content` holds it, an auto width
/// narrowed to that room. Returns the room's left edge and width, the
/// child's top, its layout and its `justify-self` when neither `normal` nor
/// `stretch`.
#[expect(clippy::too_many_arguments, reason = "the container's resolved geometry")]
fn beside_floats(
	tree: &mut impl LayoutTree,
	item: &BlockItem,
	run_mode: RunMode,
	parent_size: Size<Option<f32>>,
	justify_items: AlignItems,
	x_margin: f32,
	top: f32,
	content: Line<f32>,
	floats: &mut Floats<'_>,
) -> (f32, f32, f32, LayoutOutput, Option<AlignItems>) {
	let mut y = top;
	// The height the room is measured over: 0 until a layout says more.
	let mut height = 0.0f32;
	let mut tries = 0;
	loop {
		let (left, right) = floats.band(y, height, content.start, content.end);
		let stretch_width = (right - left - x_margin).max(0.0);
		let (input, non_stretch_justify_self) =
			in_flow_input(tree, item, run_mode, parent_size, stretch_width, justify_items);
		let output = tree.layout_child(item.node_id, input, Bfc::Own);
		let (free_left, free_right) = floats.band(y, output.size.height, content.start, content.end);
		let outer_width = output.size.width + x_margin;
		if outer_width <= free_right - free_left + EPSILON {
			return (free_left, free_right - free_left, y, output, non_stretch_justify_self);
		}
		// Floats lower down narrow the room: lay out again in what is left.
		if tries < MAX_FIT_TRIES && free_right - free_left < right - left - EPSILON {
			tries += 1;
			height = output.size.height;
			continue;
		}
		match floats.next_edge(y, output.size.height.max(height)) {
			Some(next) => {
				y = next;
				height = 0.0;
				tries = 0;
			},
			// Wider than any room: it overflows the content box beside nothing.
			None => return (free_left, free_right - free_left, y, output, non_stretch_justify_self),
		}
	}
}
