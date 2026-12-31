//! Flex layout (<https://www.w3.org/TR/css-flexbox-1/>).

use crate::{
	absolute::{self, Area, Candidate, StaticEdge, StaticPosition},
	align::{apply_alignment_fallback, child_first_baseline, compute_alignment_offset},
	geometry::{AbsoluteAxis, Line, Point, Rect, Size},
	overflow,
	resolve::{MaybeMath, MaybeResolve, ResolveOrZero},
	style::{
		AlignContent, AlignItems, AvailableSpace, BoxSizing, Dimension, Display, FlexDirection,
		FlexWrap, LengthAuto, Overflow, OverflowAlignment, Position,
	},
	tree::{
		Baselines, Bfc, Layout, LayoutInput, LayoutOutput, LayoutTree, NodeId, RequestedAxis,
		RunMode, SizingMode,
	},
};

/// What a measurement of a flex item's content along the main axis is asked
/// with, besides what every such measurement of one item shares (the item,
/// [`SizingMode::ContentSize`], the main axis, margins that never collapse).
#[derive(Clone, Copy, Debug, PartialEq)]
struct MainMeasure {
	/// The sizes fixed for the item.
	known_dimensions: Size<Option<f32>>,
	/// The percentage basis.
	parent_size:      Size<Option<f32>>,
	/// The space the item is measured in.
	available_space:  Size<AvailableSpace>,
}

/// The intermediate results of the algorithm for one flex item.
pub(crate) struct FlexItem {
	/// The item's node.
	node: NodeId,

	/// Its preferred size, resolved (border box).
	size:                  Size<Option<f32>>,
	/// Its raw preferred size, to detect intrinsic sizing keywords.
	size_style:            Size<Dimension>,
	/// Its minimum size, resolved (border box).
	min_size:              Size<Option<f32>>,
	/// Its maximum size, resolved (border box).
	max_size:              Size<Option<f32>>,
	/// Its cross-axis alignment (`normal` and `auto` resolved).
	align_self:            AlignItems,
	/// What its size properties exclude: padding and border under `content-box`.
	box_sizing_adjustment: Size<f32>,

	/// Its `overflow`.
	overflow:               Point<Overflow>,
	/// Its `flex-shrink`.
	flex_shrink:            f32,
	/// Its `flex-grow`.
	flex_grow:              f32,
	/// Whether its used flex basis is definite (not derived from its content).
	flex_basis_is_definite: bool,

	/// Its minimum main size, the content-based automatic minimum included.
	resolved_minimum_main_size: f32,
	/// The first two measurements of its content along the main axis this pass
	/// and their answers ([`measure_main`]): the flex base size, the automatic
	/// minimum and the container's intrinsic main size often ask the same.
	measured:                   [Option<(MainMeasure, f32)>; 2],

	/// Its relative offset in the container's flex axes (width = main for rows).
	relative_inset: Size<f32>,
	/// Its margins (`auto` ones as distributed).
	margin:         Rect<f32>,
	/// Which margins are `auto`.
	margin_is_auto: Rect<bool>,
	/// Its padding.
	padding:        Rect<f32>,
	/// Its border widths.
	border:         Rect<f32>,

	/// Its flex base size (border box).
	flex_basis:       f32,
	/// Its flex base size less padding and border.
	inner_flex_basis: f32,
	/// How far the last clamp moved its target main size.
	violation:        f32,
	/// Whether its target main size is final.
	frozen:           bool,

	/// Its min- or max-content flex fraction
	/// (<https://www.w3.org/TR/css-flexbox-1/#intrinsic-main-sizes>).
	content_flex_fraction: f32,

	/// Its hypothetical size (border box).
	hypothetical_inner_size: Size<f32>,
	/// Its hypothetical size with margins.
	hypothetical_outer_size: Size<f32>,
	/// Its used size (border box).
	target_size:             Size<f32>,
	/// Its used size with margins.
	outer_target_size:       Size<f32>,

	/// Its first baseline: from its outer cross-start edge while aligning, then
	/// from the container's border box once placed.
	baseline: f32,

	/// Its main-axis offset from `justify-content`.
	offset_main:  f32,
	/// Its cross-axis offset from `align-self`.
	offset_cross: f32,
}

impl FlexItem {
	/// Whether it is a scroll container
	/// (<https://www.w3.org/TR/css-overflow-3/#scroll-container>).
	const fn is_scroll_container(&self) -> bool {
		self.overflow.x.is_scroll_container() | self.overflow.y.is_scroll_container()
	}

	/// Whether its used cross size is its line's: an `auto` cross size with
	/// `align-self: stretch` and no `auto` cross-axis margin.
	fn is_stretched(&self, dir: FlexDirection) -> bool {
		!self.margin_is_auto.cross_start(dir)
			&& !self.margin_is_auto.cross_end(dir)
			&& self.align_self == AlignItems::Stretch
			&& self.size_style.cross(dir).is_auto()
	}

	/// Whether it takes part in baseline alignment: `align-self: baseline` and
	/// no `auto` cross-axis margin
	/// (<https://www.w3.org/TR/css-flexbox-1/#baseline-participation>).
	fn participates_in_baseline_alignment(&self, dir: FlexDirection) -> bool {
		self.align_self == AlignItems::Baseline
			&& !self.margin_is_auto.cross_start(dir)
			&& !self.margin_is_auto.cross_end(dir)
	}
}

/// The main size of item `node`'s content for `request`: an answer in
/// `measured` when one is for the same request (the tree answers the same
/// within one pass of the container), else asked of the tree, and remembered
/// in the first empty slot.
fn measure_main(
	tree: &mut impl LayoutTree,
	node: NodeId,
	measured: &mut [Option<(MainMeasure, f32)>; 2],
	dir: FlexDirection,
	request: MainMeasure,
) -> f32 {
	for (asked, size) in measured.iter().flatten() {
		if *asked == request {
			return *size;
		}
	}
	let size = tree.measure_child_size(
		node,
		request.known_dimensions,
		request.parent_size,
		request.available_space,
		SizingMode::ContentSize,
		main_axis(dir),
		Line::FALSE,
	);
	if let Some(slot) = measured.iter_mut().find(|slot| slot.is_none()) {
		*slot = Some((request, size));
	}
	size
}

/// A flex line: a run of items and its cross geometry.
struct FlexLine<'a> {
	/// The line's items.
	items:        &'a mut [FlexItem],
	/// Its cross size.
	cross_size:   f32,
	/// Its cross offset from `align-content`.
	offset_cross: f32,
}

/// Flex lines of a container: stored inline for the common single-line case
/// (every non-wrapping container and wrapping containers whose items fit on
/// one line) to avoid a heap allocation per flex container.
enum FlexLines<'a> {
	Single([FlexLine<'a>; 1]),
	Many(Vec<FlexLine<'a>>),
}

impl<'a> std::ops::Deref for FlexLines<'a> {
	type Target = [FlexLine<'a>];

	fn deref(&self) -> &[FlexLine<'a>] {
		match self {
			Self::Single(one) => one,
			Self::Many(many) => many,
		}
	}
}

impl<'a> std::ops::DerefMut for FlexLines<'a> {
	fn deref_mut(&mut self) -> &mut [FlexLine<'a>] {
		match self {
			Self::Single(one) => one,
			Self::Many(many) => many,
		}
	}
}

/// The container's values the algorithm reuses.
struct AlgoConstants {
	/// `flex-direction`.
	dir:             FlexDirection,
	/// Whether the main axis is horizontal.
	is_row:          bool,
	/// Whether the main axis is vertical.
	is_column:       bool,
	/// Whether the container is multi-line.
	is_wrap:         bool,
	/// Whether lines stack from the cross end (`wrap-reverse`).
	is_wrap_reverse: bool,

	/// The container's minimum size (border box).
	min_size: Size<Option<f32>>,
	/// The container's maximum size (border box).
	max_size: Size<Option<f32>>,
	/// The container's border widths.
	border: Rect<f32>,
	/// Padding plus border: between the content box and the border box.
	content_box_inset: Rect<f32>,
	/// Whether the container is a scroll container.
	is_scroll_container: bool,
	/// Gaps (width: column gap).
	gap: Size<f32>,
	/// `align-items` (`normal` resolved to `stretch`).
	align_items: AlignItems,
	/// `align-content` (`normal` resolved to `stretch`).
	align_content: AlignContent,
	/// `justify-content` (`normal` resolved to `flex-start`).
	justify_content: AlignContent,
	/// The `<overflow-position>` of `align-content`.
	align_content_overflow: OverflowAlignment,
	/// The `<overflow-position>` of `justify-content`.
	justify_content_overflow: OverflowAlignment,

	/// The container's border-box size, where known.
	node_outer_size: Size<Option<f32>>,
	/// The container's content-box size, where known.
	node_inner_size: Size<Option<f32>>,
	/// Whether a known main size is definite: `false` when the parent imposed
	/// one derived from the container's own content
	/// (<https://www.w3.org/TR/css-flexbox-1/#definite-sizes>), which then resolves no
	/// percentages and breaks no lines.
	known_main_size_is_definite: bool,
	/// Whether the main size is known and definite at the start of layout.
	has_definite_main_size: bool,
	/// Whether the cross space non-stretched items fit into is definite (the
	/// cross size or the cross available space): a size fit to definite space
	/// is definite (<https://www.w3.org/TR/css-sizing-3/#definite>).
	cross_axis_available_space_is_definite: bool,
	/// Whether a row's unknown width is fit to definite available space
	/// (fit-content, as a non-stretched item of a column, an absolute box or a
	/// float): the resolved width is then definite for the items like a known
	/// one (<https://www.w3.org/TR/css-sizing-3/#definite>), so a wrapping
	/// item breaks its lines at its flexed width when the container is measured
	/// as it does when the container is laid out at that width.
	main_size_fits_definite_space: bool,

	/// The container's border-box size, once determined.
	container_size:       Size<f32>,
	/// The container's content-box size, once determined.
	inner_container_size: Size<f32>,
}

/// The absolute axis of `dir`'s main axis.
const fn main_axis(dir: FlexDirection) -> AbsoluteAxis {
	if dir.is_row() {
		AbsoluteAxis::Horizontal
	} else {
		AbsoluteAxis::Vertical
	}
}

/// The absolute axis of `dir`'s cross axis.
const fn cross_axis(dir: FlexDirection) -> AbsoluteAxis {
	if dir.is_row() {
		AbsoluteAxis::Vertical
	} else {
		AbsoluteAxis::Horizontal
	}
}

/// Whether a size request for `axis` asks for `dir`'s main size alone.
const fn main_axis_is_requested_axis(dir: FlexDirection, axis: RequestedAxis) -> bool {
	match axis {
		RequestedAxis::Horizontal => dir.is_row(),
		RequestedAxis::Vertical => dir.is_column(),
		RequestedAxis::Both => false,
	}
}

/// Lays out flex container `node` for `input`.
pub fn layout(tree: &mut impl LayoutTree, node: NodeId, input: LayoutInput) -> LayoutOutput {
	let LayoutInput { known_dimensions, parent_size, run_mode, .. } = input;
	let style = tree.flow_style(node);
	let calc = |c, basis| tree.calc(c, basis);

	let padding = style
		.padding
		.resolve_or_zero(input.percentage_basis(), calc);
	let border = style.border.resolve_or_zero(input.percentage_basis(), calc);
	let padding_border_sum = padding.sum_axes() + border.sum_axes();
	let box_sizing_adjustment = if style.box_sizing == BoxSizing::ContentBox {
		padding_border_sum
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

	// A min size at least the max size fixes the size in that axis.
	let min_max_definite_size = min_size.zip_map(max_size, |min, max| match (min, max) {
		(Some(min), Some(max)) if max <= min => Some(min),
		_ => None,
	});

	// The container's size is floored by its padding and border.
	let styled_based_known_dimensions = known_dimensions.or(
		min_max_definite_size
			.or(clamped_style_size)
			.maybe_max(padding_border_sum),
	);

	// A size request answered by the styles alone skips layout.
	if run_mode == RunMode::ComputeSize {
		if let Size { width: Some(width), height: Some(height) } = styled_based_known_dimensions {
			return LayoutOutput::from_outer_size(Size { width, height });
		}
		if input.axis == RequestedAxis::Horizontal
			&& let Some(width) = styled_based_known_dimensions.width
		{
			return LayoutOutput::from_outer_size(Size { width, height: 0.0 });
		}
	}

	// Definiteness flags only apply to dimensions the parent passed in: those
	// resolved from the container's own style are definite.
	let known_dimensions_are_definite = input
		.known_dimensions_are_definite
		.zip_map(known_dimensions, |is_definite, known| is_definite || known.is_none());

	compute_preliminary(tree, node, LayoutInput {
		known_dimensions: styled_based_known_dimensions,
		known_dimensions_are_definite,
		..input
	})
}

/// Runs the flex layout algorithm with the container's size styles applied to
/// `input`.
fn compute_preliminary(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
) -> LayoutOutput {
	let run_mode = input.run_mode;

	// Define some general constants we will need for the remainder of the
	// algorithm.
	let constants = compute_constants(tree, node, input);

	let measure_main_only =
		run_mode == RunMode::ComputeSize && main_axis_is_requested_axis(constants.dir, input.axis);
	if measure_main_only && let Some(inner_main_size) = constants.node_inner_size.main(constants.dir)
	{
		let outer_main_size =
			inner_main_size + constants.content_box_inset.main_axis_sum(constants.dir);
		return LayoutOutput::from_outer_size(Size::ZERO.with_main(constants.dir, outer_main_size));
	}

	// A container with no children has no flex items or lines: its size follows
	// from its own style and the available space.
	if tree.children(node).is_empty() {
		return compute_empty_container_layout(tree, input, constants);
	}

	// 9. Flex Layout Algorithm

	let mut flex_items = crate::scratch::take(tree, |s| &mut s.flex_items);
	let output = compute_preliminary_with_items(tree, node, input, constants, &mut flex_items);
	crate::scratch::give(tree, |s| &mut s.flex_items, flex_items);
	output
}

fn compute_preliminary_with_items(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	mut constants: AlgoConstants,
	flex_items: &mut Vec<FlexItem>,
) -> LayoutOutput {
	let LayoutInput { known_dimensions, available_space, run_mode, .. } = input;
	let measure_main_only =
		run_mode == RunMode::ComputeSize && main_axis_is_requested_axis(constants.dir, input.axis);

	// 9.1. Initial Setup

	// 1. Generate anonymous flex items as described in §4 Flex Items.
	let child_flags = generate_anonymous_flex_items(tree, node, &constants, flex_items);

	// 9.2. Line Length Determination

	// 2. Determine the available main and cross space for the flex items
	let available_space = determine_available_space(known_dimensions, available_space, &constants);

	// 3. Determine the flex base size and hypothetical main size of each item.
	determine_flex_base_size(tree, &constants, available_space, flex_items);

	// 4. Determine the main size of the flex container
	// This has already been done as part of compute_constants. The inner size is
	// exposed as constants.node_inner_size.

	// 9.3. Main Size Determination

	// 5. Collect flex items into flex lines.
	let mut flex_lines = collect_flex_lines(&constants, available_space, flex_items);

	// If container size is undefined, determine the container's main size
	// and then re-resolve gaps based on newly determined size
	if let Some(inner_main_size) = constants.node_inner_size.main(constants.dir) {
		let outer_main_size =
			inner_main_size + constants.content_box_inset.main_axis_sum(constants.dir);
		constants
			.inner_container_size
			.set_main(constants.dir, inner_main_size);
		constants
			.container_size
			.set_main(constants.dir, outer_main_size);
	} else {
		// Sets constants.container_size and constants.inner_container_size
		determine_container_main_size(tree, available_space, &mut flex_lines, &mut constants);
		constants
			.node_inner_size
			.set_main(constants.dir, Some(constants.inner_container_size.main(constants.dir)));
		constants
			.node_outer_size
			.set_main(constants.dir, Some(constants.container_size.main(constants.dir)));

		// Re-resolve percentage gaps
		let inner_container_size = constants.inner_container_size.main(constants.dir);
		let new_gap = tree
			.style(node)
			.gap
			.main(constants.dir)
			.maybe_resolve(inner_container_size, |c, basis| tree.calc(c, basis))
			.unwrap_or(0.0);
		constants.gap.set_main(constants.dir, new_gap);
	}

	// Once the main size is settled, only an automatic cross size can
	// depend on the cross measurements and baselines of the items.
	if run_mode == RunMode::ComputeSize {
		let dir = constants.dir;
		if measure_main_only {
			let size = Size::ZERO.with_main(dir, constants.container_size.main(dir));
			return LayoutOutput::from_outer_size(size);
		}
		if let Some(cross_size) = known_dimensions.cross(dir) {
			let size = constants
				.container_size
				.with_cross(dir, clamp_cross_size(cross_size, &constants));
			return LayoutOutput::from_outer_size(size);
		}
	}

	// 6. Resolve the flexible lengths of all the flex items to find their used
	//    main size.
	for line in &mut *flex_lines {
		resolve_flexible_lengths(line, &constants);
	}

	// 9.4. Cross Size Determination

	// 7. Determine the hypothetical cross size of each item.
	for line in &mut *flex_lines {
		determine_hypothetical_cross_size(tree, line, &constants, known_dimensions, available_space);
	}

	// Calculate child baselines. This function is internally smart and only
	// computes child baselines if they are necessary.
	calculate_children_base_lines(
		tree,
		known_dimensions,
		available_space,
		&mut flex_lines,
		&constants,
	);

	// 8. Calculate the cross size of each flex line.
	calculate_cross_size(&mut flex_lines, known_dimensions, &constants);

	// 9. Handle 'align-content: stretch'.
	handle_align_content_stretch(&mut flex_lines, known_dimensions, &constants);

	// 10. Collapse visibility:collapse items: not supported.

	// 11. Determine the used cross size of each flex item.
	determine_used_cross_size(tree, &mut flex_lines, &constants);

	// 9.5. Main-Axis Alignment

	// 12. Distribute any remaining free space.
	distribute_remaining_free_space(&mut flex_lines, &constants);

	// 9.6. Cross-Axis Alignment

	// 13. Resolve cross-axis auto margins (also includes 14).
	resolve_cross_axis_auto_margins(&mut flex_lines, &constants);

	// 15. Determine the flex container’s used cross size.
	let total_line_cross_size =
		determine_container_cross_size(&flex_lines, known_dimensions, &mut constants);

	// We have the container size.
	// If our caller does not care about performing layout we are done now.
	if run_mode == RunMode::ComputeSize {
		return LayoutOutput::from_outer_size(constants.container_size);
	}

	// 16. Align all flex lines per align-content.
	align_flex_lines_per_align_content(&mut flex_lines, &constants, total_line_cross_size);

	// Do a final layout pass and gather the resulting layouts
	let inflow_overflow_rect = final_layout_pass(tree, &mut flex_lines, &constants);

	// `display: none` children lay out as nothing.
	if child_flags.has_none() {
		for index in 0..tree.children(node).len() {
			let child = tree.children(node)[index];
			if tree.style(child).display == Display::None {
				tree.layout_child(child, LayoutInput::HIDDEN, Bfc::Own);
			}
		}
	}

	// 8.5. Flex Container Baselines: calculate the flex container's first
	// baseline See https://www.w3.org/TR/css-flexbox-1/#flex-baselines
	// The baselines are generated from the startmost flex line, where
	// "startmost" refers to the line's visual position: for wrap-reverse
	// containers the cross axis is flipped, so the startmost line is the last
	// line in flex-line order rather than the first.
	let first_line = if constants.is_wrap_reverse {
		flex_lines.last()
	} else {
		flex_lines.first()
	};
	let first_vertical_baseline = first_line.and_then(|line| {
		if constants.is_column {
			// For column containers the baseline is generated from the startmost
			// item in the line, which for reverse-direction containers is
			// the last item in flex order.
			let item = if constants.dir.is_reverse() {
				line.items.last()
			} else {
				line.items.first()
			};
			item.map(|child| child.baseline)
		} else {
			line
				.items
				.iter()
				.find(|item| item.participates_in_baseline_alignment(constants.dir))
				.or_else(|| line.items.iter().next())
				.map(|child| child.baseline)
		}
	});

	let mut output = LayoutOutput::from_sizes_and_baselines(
		constants.container_size,
		inflow_overflow_rect,
		Baselines::from_first(first_vertical_baseline),
	);

	if child_flags.has_absolute() {
		let mut candidates = crate::scratch::take(tree, |s| &mut s.abs_candidates);
		collect_absolute_candidates(tree, node, &constants, &mut candidates);
		absolute::layout(tree, node, &candidates, &mut output.scrollable_overflow);
		crate::scratch::give(tree, |s| &mut s.abs_candidates, candidates);
	}
	output
}

/// Lays out a flex container without children: the rest of
/// [`compute_preliminary`] with no items or lines.
fn compute_empty_container_layout(
	tree: &mut impl LayoutTree,
	input: LayoutInput,
	mut constants: AlgoConstants,
) -> LayoutOutput {
	let LayoutInput { known_dimensions, available_space, run_mode, .. } = input;
	let dir = constants.dir;

	let available_space = determine_available_space(known_dimensions, available_space, &constants);

	if let Some(inner_main_size) = constants.node_inner_size.main(dir) {
		let outer_main_size = inner_main_size + constants.content_box_inset.main_axis_sum(dir);
		constants
			.inner_container_size
			.set_main(dir, inner_main_size);
		constants.container_size.set_main(dir, outer_main_size);
	} else {
		determine_container_main_size(tree, available_space, &mut [], &mut constants);
	}

	if run_mode == RunMode::ComputeSize && main_axis_is_requested_axis(dir, input.axis) {
		let size = Size::ZERO.with_main(dir, constants.container_size.main(dir));
		return LayoutOutput::from_outer_size(size);
	}

	let _ = determine_container_cross_size(&[], known_dimensions, &mut constants);

	LayoutOutput::from_outer_size(constants.container_size)
}

/// Resolves `normal`, which behaves as `stretch` for flex items
/// (<https://www.w3.org/TR/css-align-3/#align-flex>).
const fn resolve_normal_alignment(alignment: AlignItems) -> AlignItems {
	match alignment {
		AlignItems::Normal => AlignItems::Stretch,
		_ => alignment,
	}
}

/// Computes the container's values the algorithm reuses.
fn compute_constants(tree: &impl LayoutTree, node: NodeId, input: LayoutInput) -> AlgoConstants {
	let LayoutInput {
		known_dimensions,
		known_dimensions_are_definite,
		parent_size,
		available_space,
		..
	} = input;
	let style = tree.flow_style(node);
	let calc = |c, basis| tree.calc(c, basis);
	let dir = style.flex_direction;
	let is_row = dir.is_row();
	let is_column = dir.is_column();
	let is_wrap = matches!(style.flex_wrap, FlexWrap::Wrap | FlexWrap::WrapReverse);
	let is_wrap_reverse = style.flex_wrap == FlexWrap::WrapReverse;

	let padding = style
		.padding
		.resolve_or_zero(input.percentage_basis(), calc);
	let border = style.border.resolve_or_zero(input.percentage_basis(), calc);
	let padding_border_sum = padding.sum_axes() + border.sum_axes();
	let box_sizing_adjustment = if style.box_sizing == BoxSizing::ContentBox {
		padding_border_sum
	} else {
		Size::ZERO
	};

	// `normal` behaves as `stretch` for flex items. This is resolved once here
	// so that items with an `align_self` of `None`, which defer to this
	// value, are also resolved.
	let align_items = resolve_normal_alignment(style.align_items);
	// `normal` behaves as `stretch` for flex containers. In the main axis
	// `stretch` behaves as `flex-start`, so a `normal` justify-content is
	// resolved straight to `flex-start`. <https://www.w3.org/TR/css-align-3/#distribution-flex>
	let align_content = match style.align_content {
		AlignContent::Normal => AlignContent::Stretch,
		align_content => align_content,
	};
	let justify_content = match style.justify_content {
		AlignContent::Normal => AlignContent::FlexStart,
		justify_content => justify_content,
	};

	let is_scroll_container = style.is_scroll_container();
	let content_box_inset = padding + border;

	let node_outer_size = known_dimensions;
	let node_inner_size = node_outer_size.maybe_sub(content_box_inset.sum_axes());
	let known_main_size_is_definite = known_dimensions_are_definite.main(dir);
	let has_definite_main_size = known_main_size_is_definite && known_dimensions.main(dir).is_some();
	let has_definite_cross_size =
		known_dimensions_are_definite.cross(dir) && known_dimensions.cross(dir).is_some();
	let cross_axis_available_space_is_definite =
		has_definite_cross_size || matches!(available_space.cross(dir), AvailableSpace::Definite(_));
	// Gaps resolve against an unknown inner size as against zero.
	let gap = style
		.gap
		.resolve_or_zero(node_inner_size.map(|size| Some(size.unwrap_or(0.0))), calc);

	AlgoConstants {
		dir,
		is_row,
		is_column,
		is_wrap,
		is_wrap_reverse,
		min_size: style
			.min_size
			.maybe_resolve(parent_size, calc)
			.maybe_add(box_sizing_adjustment),
		max_size: style
			.max_size
			.maybe_resolve(parent_size, calc)
			.maybe_add(box_sizing_adjustment),
		border,
		content_box_inset,
		is_scroll_container,
		gap,
		align_items,
		align_content,
		justify_content,
		align_content_overflow: style.align_content_overflow,
		justify_content_overflow: style.justify_content_overflow,
		node_outer_size,
		node_inner_size,
		known_main_size_is_definite,
		has_definite_main_size,
		cross_axis_available_space_is_definite,
		main_size_fits_definite_space: is_row
			&& known_dimensions.main(dir).is_none()
			&& available_space.main(dir).is_definite(),
		container_size: Size::ZERO,
		inner_container_size: Size::ZERO,
	}
}

/// A relatively positioned item's offset in the container's flex axes:
/// `left`/`top` win over `right`/`bottom`, `auto` is 0.
fn resolve_relative_inset(inset: Rect<Option<f32>>, constants: &AlgoConstants) -> Size<f32> {
	let direction = constants.dir;
	let main = inset
		.main_start(direction)
		.or_else(|| inset.main_end(direction).map(|pos| -pos))
		.unwrap_or(0.0);
	let cross = inset
		.cross_start(direction)
		.or_else(|| inset.cross_end(direction).map(|pos| -pos))
		.unwrap_or(0.0);
	let mut out = Size::ZERO;
	out.set_main(direction, main);
	out.set_cross(direction, cross);
	out
}

/// Presence of non-in-flow children observed during
/// [`generate_anonymous_flex_items`], letting later passes skip re-scanning
/// `tree.children(node)` when none are present.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ChildFlags(u8);

impl ChildFlags {
	/// At least one displayed child has `position: absolute`.
	const HAS_ABSOLUTE: u8 = 1 << 1;
	/// At least one child has `display: none`.
	const HAS_NONE: u8 = 1 << 0;

	/// Records a child's display and position; returns `true` when the child is
	/// non-in-flow (excluded from anonymous flex items).
	#[inline]
	const fn record_non_flow(&mut self, display: Display, position: Position) -> bool {
		if matches!(display, Display::None) {
			self.0 |= Self::HAS_NONE;
			return true;
		}
		if matches!(position, Position::Absolute) {
			self.0 |= Self::HAS_ABSOLUTE;
			return true;
		}
		false
	}

	#[inline]
	const fn has_none(self) -> bool {
		self.0 & Self::HAS_NONE != 0
	}

	#[inline]
	const fn has_absolute(self) -> bool {
		self.0 & Self::HAS_ABSOLUTE != 0
	}
}

/// Generate anonymous flex items: one per in-flow, displayed child.
///
/// # [9.1. Initial Setup](https://www.w3.org/TR/css-flexbox-1/#box-manip)
///
/// - [**Generate anonymous flex items**](https://www.w3.org/TR/css-flexbox-1/#algo-anon-box)
///   as described in [§4 Flex Items](https://www.w3.org/TR/css-flexbox-1/#flex-items).
fn generate_anonymous_flex_items(
	tree: &impl LayoutTree,
	node: NodeId,
	constants: &AlgoConstants,
	flex_items: &mut Vec<FlexItem>,
) -> ChildFlags {
	// Percentage sizes of items resolve against the container's inner size, but
	// only if that size is definite. A known main size which is derived from
	// the container's own content is treated as indefinite here.
	let percent_resolution_size = if constants.known_main_size_is_definite {
		constants.node_inner_size
	} else {
		constants.node_inner_size.with_main(constants.dir, None)
	};
	let calc = |c, basis| tree.calc(c, basis);

	let children = tree.children(node);
	flex_items.clear();
	let mut reserved = false;
	let mut flags = ChildFlags::default();
	for &child in children {
		let child_style = tree.flow_style(child);
		if flags.record_non_flow(child_style.display, child_style.position) {
			continue;
		}
		let padding = child_style
			.padding
			.resolve_or_zero(constants.node_inner_size.width, calc);
		let border = child_style
			.border
			.resolve_or_zero(constants.node_inner_size.width, calc);
		let box_sizing_adjustment = if child_style.box_sizing == BoxSizing::ContentBox {
			(padding + border).sum_axes()
		} else {
			Size::ZERO
		};
		let inset = child_style
			.inset
			.zip_size(constants.node_inner_size, |p, s| p.maybe_resolve(s, calc));
		if !reserved {
			flex_items.reserve(children.len());
			reserved = true;
		}
		flex_items.push(FlexItem {
			node: child,
			size: child_style
				.size
				.maybe_resolve(percent_resolution_size, calc)
				.maybe_add(box_sizing_adjustment),
			size_style: child_style.size,
			min_size: child_style
				.min_size
				.maybe_resolve(percent_resolution_size, calc)
				.maybe_add(box_sizing_adjustment),
			max_size: child_style
				.max_size
				.maybe_resolve(percent_resolution_size, calc)
				.maybe_add(box_sizing_adjustment),
			align_self: resolve_normal_alignment(
				child_style.align_self.unwrap_or(constants.align_items),
			),
			box_sizing_adjustment,
			relative_inset: resolve_relative_inset(inset, constants),
			margin: child_style
				.margin
				.resolve_or_zero(constants.node_inner_size.width, calc),
			margin_is_auto: child_style.margin.map(LengthAuto::is_auto),
			padding,
			border,
			overflow: child_style.overflow,
			flex_grow: child_style.flex_grow,
			flex_shrink: child_style.flex_shrink,
			flex_basis_is_definite: false,
			flex_basis: 0.0,
			inner_flex_basis: 0.0,
			violation: 0.0,
			frozen: false,

			resolved_minimum_main_size: 0.0,
			measured: [None; 2],
			hypothetical_inner_size: Size::ZERO,
			hypothetical_outer_size: Size::ZERO,
			target_size: Size::ZERO,
			outer_target_size: Size::ZERO,
			content_flex_fraction: 0.0,

			baseline: 0.0,

			offset_main: 0.0,
			offset_cross: 0.0,
		});
	}
	flags
}

/// Determine the available main and cross space for the flex items.
///
/// # [9.2. Line Length Determination](https://www.w3.org/TR/css-flexbox-1/#line-sizing)
///
/// - [**Determine the available main and cross space for the flex items**](https://www.w3.org/TR/css-flexbox-1/#algo-available).
///
/// For each dimension, if that dimension of the flex container’s content box is
/// a definite size, use that; if that dimension of the flex container is being
/// sized under a min or max-content constraint, the available space in that
/// dimension is that constraint; otherwise, subtract the flex container’s
/// margin, border, and padding from the space available to the flex container
/// in that dimension and use that value. **This might result in an infinite
/// value**.
///
/// Note: the flex container's margins have already been subtracted from
/// `outer_available_space` by its parent.
fn determine_available_space(
	known_dimensions: Size<Option<f32>>,
	outer_available_space: Size<AvailableSpace>,
	constants: &AlgoConstants,
) -> Size<AvailableSpace> {
	// Note: min/max/preferred size styles have already been applied to
	// known_dimensions in `layout`. An unknown size still ends within them, so
	// they bound definite available space: a shrink-to-fit container with a
	// `max-width` must not measure its items wider than it can become.
	let bound = |space: AvailableSpace, min: Option<f32>, max: Option<f32>| match space {
		AvailableSpace::Definite(space) => {
			AvailableSpace::Definite(space.maybe_min(max).maybe_max(min))
		},
		other => other,
	};
	let width = match known_dimensions.width {
		Some(node_width) => AvailableSpace::Definite(
			(node_width - constants.content_box_inset.horizontal_axis_sum()).max(0.0),
		),
		None => {
			bound(outer_available_space.width, constants.min_size.width, constants.max_size.width)
				.maybe_sub(constants.content_box_inset.horizontal_axis_sum())
				.maybe_max(0.0)
		},
	};

	let height = match known_dimensions.height {
		Some(node_height) => AvailableSpace::Definite(
			(node_height - constants.content_box_inset.vertical_axis_sum()).max(0.0),
		),
		None => {
			bound(outer_available_space.height, constants.min_size.height, constants.max_size.height)
				.maybe_sub(constants.content_box_inset.vertical_axis_sum())
				.maybe_max(0.0)
		},
	};

	Size { width, height }
}

/// Determine the flex base size and hypothetical main size of each item.
///
/// # [9.2. Line Length Determination](https://www.w3.org/TR/css-flexbox-1/#line-sizing)
///
/// - [**Determine the flex base size and hypothetical main size of each item:**](https://www.w3.org/TR/css-flexbox-1/#algo-main-item)
///
///     - A. If the item has a definite used flex basis, that’s the flex base
///       size.
///
///     - C. If the used flex basis is content or depends on its available
///       space, and the flex container is being sized under a min-content or
///       max-content constraint, size the item under that constraint. The flex
///       base size is the item’s resulting main size.
///
///     - E. Otherwise, size the item into the available space using its used
///       flex basis in place of its main size, treating a value of content as
///       max-content. If a cross size is needed to determine the main size and
///       the flex item’s cross size is auto and not definite, in this
///       calculation use fit-content as the flex item’s cross size. The flex
///       base size is the item’s resulting main size.
///
///   When determining the flex base size, the item’s min and max main sizes
///   are ignored (no clamping occurs). Furthermore, the sizing calculations
///   that floor the content box size at zero when applying box-sizing are
///   also ignored.
fn determine_flex_base_size(
	tree: &mut impl LayoutTree,
	constants: &AlgoConstants,
	available_space: Size<AvailableSpace>,
	flex_items: &mut [FlexItem],
) {
	let dir = constants.dir;

	for child in flex_items.iter_mut() {
		// Parent size for child sizing
		let cross_axis_parent_size = constants.node_inner_size.cross(dir);
		let child_parent_size = Size::from_cross(dir, cross_axis_parent_size);

		// Available space for child sizing (excluding the child's margins)
		let child_min_cross = child.min_size.cross(dir);
		let child_max_cross = child.max_size.cross(dir);

		// Clamp available space by min- and max- size
		let cross_axis_available_space: AvailableSpace = match available_space.cross(dir) {
			AvailableSpace::Definite(val) => AvailableSpace::Definite(
				(cross_axis_parent_size.unwrap_or(val) - child.margin.cross_axis_sum(dir))
					.max(0.0)
					.maybe_clamp(child_min_cross, child_max_cross),
			),
			AvailableSpace::MinContent => match child_min_cross {
				Some(min) => AvailableSpace::Definite(min),
				None => AvailableSpace::MinContent,
			},
			AvailableSpace::MaxContent => match child_max_cross {
				Some(max) => AvailableSpace::Definite(max),
				None => AvailableSpace::MaxContent,
			},
		};

		// Known dimensions for child sizing
		let child_known_dimensions = {
			let mut ckd = child.size.with_main(dir, None);
			// Clamp the definite cross size by the cross min/max sizes.
			ckd.set_cross(dir, ckd.cross(dir).maybe_clamp(child_min_cross, child_max_cross));
			if child.align_self == AlignItems::Stretch
				&& !child.margin_is_auto.cross_start(constants.dir)
				&& !child.margin_is_auto.cross_end(constants.dir)
				&& ckd.cross(dir).is_none()
			{
				ckd.set_cross(dir, cross_axis_available_space.into_option());
			}
			ckd
		};

		let box_sizing_adjustment = child.box_sizing_adjustment.main(dir);
		// Percentage flex basis values resolve against the container's inner main
		// size, but only if that size is definite. A known main size which
		// is derived from the container's own content is treated as
		// indefinite here.
		let percent_resolution_main_size = if constants.known_main_size_is_definite {
			constants.node_inner_size.main(dir)
		} else {
			None
		};
		let flex_basis_style = tree.style(child.node).flex_basis;
		let flex_basis = flex_basis_style
			.maybe_resolve(percent_resolution_main_size, |c, basis| tree.calc(c, basis))
			.maybe_add(box_sizing_adjustment);

		child.flex_basis = 'flex_basis: {
			// A. If the item has a definite used flex basis, that’s the flex base
			// size.

			let main_size = child.size.main(dir);

			// A flex basis that is an intrinsic sizing keyword is used in place of
			// the main size property: it sets the constraint the item is
			// measured under. `content` measures the item (ignoring its
			// main size property) under the default constraint below.
			let keyword_main_available_space = if flex_basis_style.is_content() {
				None
			} else if flex_basis_style.is_sizing_keyword() {
				flex_basis_style.sizing_keyword()
			} else {
				if let Some(flex_basis) =
					flex_basis.or_else(|| main_size.filter(|_| flex_basis_style.is_auto()))
				{
					child.flex_basis_is_definite = true;
					break 'flex_basis flex_basis;
				}

				// A main size that is a sizing keyword sets the constraint the item
				// is measured under.
				if flex_basis_style.is_auto() {
					child.size_style.main(dir).sizing_keyword()
				} else {
					None
				}
			};

			// C. If the used flex basis is content or depends on its available
			// space, and the flex container is being sized under a min-content
			// or max-content constraint (e.g. when performing automatic table
			// layout [CSS21]), size the item under that constraint. The flex
			// base size is the item’s resulting main size.

			// This is covered by the implementation of E below, which passes the
			// available_space constraint through to the child size computation.

			// E. Otherwise, size the item into the available space using its used
			// flex basis in place of its main size, treating a value of content
			// as max-content. If a cross size is needed to determine the main
			// size (e.g. when the flex item’s main size is in its block axis)
			// and the flex item’s cross size is auto and not definite, in this
			// calculation use fit-content as the flex item’s cross size. The
			// flex base size is the item’s resulting main size.

			let child_available_space = Size::MAX_CONTENT
				.with_main(
					dir,
					keyword_main_available_space.unwrap_or_else(|| {
						// A definite space measures under max-content.
						if available_space.main(dir) == AvailableSpace::MinContent {
							AvailableSpace::MinContent
						} else {
							AvailableSpace::MaxContent
						}
					}),
				)
				.with_cross(dir, cross_axis_available_space);

			break 'flex_basis measure_main(tree, child.node, &mut child.measured, dir, MainMeasure {
				known_dimensions: child_known_dimensions,
				parent_size:      child_parent_size,
				available_space:  child_available_space,
			});
		};

		// Floor flex-basis by the padding_border_sum (floors inner_flex_basis at
		// zero) This seems to be in violation of the spec which explicitly
		// states that the content box should not be floored at zero (like
		// it usually is) when calculating the flex-basis. But including
		// this matches both Chrome and Firefox's behaviour.
		//
		// Spec: https://www.w3.org/TR/css-flexbox-1/#intrinsic-item-contributions
		// Spec: https://www.w3.org/TR/css-flexbox-1/#change-2016-max-contribution
		let padding_border_sum =
			child.padding.main_axis_sum(constants.dir) + child.border.main_axis_sum(constants.dir);
		child.flex_basis = child.flex_basis.max(padding_border_sum);

		// The hypothetical main size is the item’s flex base size clamped
		// according to its used min and max main sizes (and flooring the
		// content box size at zero).

		child.inner_flex_basis = child.flex_basis - padding_border_sum;

		let padding_border_axes_sums = (child.padding + child.border).sum_axes().map(Some);

		// Note that it is important that the `parent_size` parameter in the main
		// axis is not set for this function call as it used for resolving
		// percentages, and percentage size in an axis should not contribute
		// to a min-content contribution in that same axis. However the
		// `parent_size` and `available_space` *should* be set to their usual
		// values in the cross axis so that wrapping content can wrap
		// correctly.
		//
		// See https://drafts.csswg.org/css-sizing-3/#min-percentage-contribution
		let style_min_main_size = child
			.min_size
			.or(Size::from(child.overflow.map(Overflow::maybe_into_automatic_min_size)))
			.main(dir);

		child.resolved_minimum_main_size = style_min_main_size.unwrap_or_else(|| {
			let min_cap = child.size.main(dir).maybe_min(child.max_size.main(dir));
			let pb_main = padding_border_axes_sums.main(dir);

			// An inflexible item freezes at its clamped basis. A capped
			// auto minimum no larger than that basis cannot raise it, nor
			// its intrinsic contribution (also floored by the basis).
			if let (Some(cap), Some(pb)) = (min_cap, pb_main)
				&& (cap <= pb
					|| (child.flex_grow == 0.0 && child.flex_shrink == 0.0 && cap <= child.flex_basis))
			{
				return pb;
			}

			let min_content_main_size = {
				let child_available_space =
					Size { width: AvailableSpace::MinContent, height: AvailableSpace::MinContent }
						.with_cross(dir, cross_axis_available_space);

				measure_main(tree, child.node, &mut child.measured, dir, MainMeasure {
					known_dimensions: child_known_dimensions,
					parent_size:      child_parent_size,
					available_space:  child_available_space,
				})
			};

			// 4.5. Automatic Minimum Size of Flex Items
			// https://www.w3.org/TR/css-flexbox-1/#min-size-auto
			let clamped_min_content_size = min_content_main_size
				.maybe_min(child.size.main(dir))
				.maybe_min(child.max_size.main(dir));
			clamped_min_content_size.maybe_max(padding_border_axes_sums.main(dir))
		});

		let hypothetical_inner_min_main = child
			.resolved_minimum_main_size
			.maybe_max(child.min_size.main(constants.dir))
			.maybe_max(padding_border_axes_sums.main(constants.dir));
		let hypothetical_inner_size = child
			.flex_basis
			.maybe_clamp(Some(hypothetical_inner_min_main), child.max_size.main(constants.dir));
		let hypothetical_outer_size =
			hypothetical_inner_size + child.margin.main_axis_sum(constants.dir);

		child
			.hypothetical_inner_size
			.set_main(constants.dir, hypothetical_inner_size);
		child
			.hypothetical_outer_size
			.set_main(constants.dir, hypothetical_outer_size);
	}
}

/// Collect flex items into flex lines.
///
/// # [9.3. Main Size Determination](https://www.w3.org/TR/css-flexbox-1/#main-sizing)
///
/// - [**Collect flex items into flex lines**](https://www.w3.org/TR/css-flexbox-1/#algo-line-break):
///
///     - If the flex container is single-line, collect all the flex items into
///       a single flex line.
///
///     - Otherwise, starting from the first uncollected item, collect
///       consecutive items one by one until the first time that the next
///       collected item would not fit into the flex container’s inner main
///       size. If the very first uncollected item wouldn't fit, collect just it
///       into the line.
///
///       For this step, the size of a flex item is its outer hypothetical
///       main size. (**Note: This can be negative**.)
///
///       Repeat until all flex items have been collected into flex lines.
///
///       **Note that the "collect as many" line will collect zero-sized
///       flex items onto the end of the previous line even if the last
///       non-zero item exactly "filled up" the line**.
fn collect_flex_lines<'a>(
	constants: &AlgoConstants,
	available_space: Size<AvailableSpace>,
	flex_items: &'a mut [FlexItem],
) -> FlexLines<'a> {
	// Wrapping into multiple lines requires a definite main size. If the
	// container's known main size is derived from its own content (and is
	// thus indefinite) then all items are collected into a single flex line,
	// matching how the container was sized under a min/max-content
	// constraint.
	if !constants.is_wrap || !constants.known_main_size_is_definite {
		return FlexLines::Single([FlexLine {
			items:        flex_items,
			cross_size:   0.0,
			offset_cross: 0.0,
		}]);
	}
	let main_axis_available_space = match constants.max_size.main(constants.dir) {
		Some(max_size) => AvailableSpace::Definite({
			let available = available_space
				.main(constants.dir)
				.into_option()
				.unwrap_or(max_size);
			// If the container's main size is not definite then it is at most the
			// max main size, so the max size (and not the available
			// space) is the limit that items wrap against.
			let available = if constants.has_definite_main_size {
				available
			} else {
				available.min(max_size)
			};
			available.maybe_max(constants.min_size.main(constants.dir))
		}),
		// A column container's automatic main size is content-based, so definite
		// available space handed down by an ancestor does not constrain where its
		// lines wrap. Automatic widths resolve against available space, so rows
		// do wrap against it.
		None
			if !constants.dir.is_row()
				&& !constants.has_definite_main_size
				&& available_space.main(constants.dir).is_definite() =>
		{
			AvailableSpace::MaxContent
		},
		None => available_space.main(constants.dir),
	};

	match main_axis_available_space {
		// If we're sizing under a max-content constraint then the flex items will
		// never wrap (at least for now - future extensions to the CSS spec may
		// add provisions for forced wrap points)
		AvailableSpace::MaxContent => FlexLines::Single([FlexLine {
			items:        flex_items,
			cross_size:   0.0,
			offset_cross: 0.0,
		}]),
		// If flex-wrap is Wrap and we're sizing under a min-content constraint,
		// then we take every possible wrapping opportunity and place each item in
		// it's own line
		AvailableSpace::MinContent => {
			if flex_items.len() == 1 {
				return FlexLines::Single([FlexLine {
					items:        flex_items,
					cross_size:   0.0,
					offset_cross: 0.0,
				}]);
			}
			let mut lines = Vec::with_capacity(flex_items.len());
			let mut items = flex_items;
			while !items.is_empty() {
				let (line_items, rest) = items.split_at_mut(1);
				lines.push(FlexLine { items: line_items, cross_size: 0.0, offset_cross: 0.0 });
				items = rest;
			}
			FlexLines::Many(lines)
		},
		AvailableSpace::Definite(main_axis_available_space) => {
			if flex_items.is_empty() {
				return FlexLines::Many(Vec::new());
			}
			let main_axis_gap = constants.gap.main(constants.dir);
			let find_break = |items: &[FlexItem]| {
				let mut line_length = 0.0;
				items
					.iter()
					.enumerate()
					.find(|&(idx, child)| {
						// Gaps only occur between items (not before the first one or
						// after the last one), so the first item in
						// the line does not contribute a gap to the
						// line length
						let gap_contribution = if idx == 0 { 0.0 } else { main_axis_gap };
						line_length +=
							child.hypothetical_outer_size.main(constants.dir) + gap_contribution;
						// A line breaks past a sub-pixel overshoot only (browsers lay
						// out in 1/64 px units): a container as
						// wide as its items sums their sizes in
						// another order, so its width can come out a rounding error
						// under this sum, which would wrap the last
						// item below the line it measured.
						line_length > main_axis_available_space + 1.0 / 64.0 && idx != 0
					})
					.map_or(items.len(), |(idx, _)| idx)
			};

			let first = find_break(flex_items);
			if first == flex_items.len() {
				return FlexLines::Single([FlexLine {
					items:        flex_items,
					cross_size:   0.0,
					offset_cross: 0.0,
				}]);
			}

			let mut lines = Vec::with_capacity(2);
			let (items, mut flex_items) = flex_items.split_at_mut(first);
			lines.push(FlexLine { items, cross_size: 0.0, offset_cross: 0.0 });
			while !flex_items.is_empty() {
				let index = find_break(flex_items);
				let (items, rest) = flex_items.split_at_mut(index);
				lines.push(FlexLine { items, cross_size: 0.0, offset_cross: 0.0 });
				flex_items = rest;
			}
			FlexLines::Many(lines)
		},
	}
}

/// Whether `item`'s known dimensions are definite for its content when the
/// container lays it out with its used sizes.
fn item_known_dimension_definiteness(constants: &AlgoConstants, item: &FlexItem) -> Size<bool> {
	let dir = constants.dir;
	let main_is_definite = constants.has_definite_main_size
		|| item.flex_basis_is_definite
		|| constants.main_size_fits_definite_space;

	// An item's cross size is definite if it is stretched (it stretches to the
	// flex line, whose size is known by the time the item's final layout is
	// performed), or if its cross size style resolved to a definite size.
	// Additionally, a non-stretched item's cross *width* is fit-content
	// sized, and a size resolved by fit-content sizing against definite available space is itself definite (<https://www.w3.org/TR/css-sizing-3/#definite>).
	// The same does not apply to cross heights, which are content-based and
	// therefore indefinite when not stretched.
	let cross_is_definite = item.is_stretched(dir)
		|| item.size.cross(dir).is_some()
		|| (!dir.is_row() && constants.cross_axis_available_space_is_definite);

	Size { width: true, height: true }
		.with_main(dir, main_is_definite)
		.with_cross(dir, cross_is_definite)
}

/// An item's outer length in a definite or wrapping min-content container main
/// size: its flex base size clamped by its max size floored by its min size,
/// then floored by its padding and border, plus margins. Margins apply after
/// the padding-border floor, so a negative margin pulls the outer length below
/// the padding instead of being dropped.
///
/// The max clamp matters for a content-sized item whose content overflows it:
/// a `max-height` scroller's flex base size is its whole content height (the
/// base size ignores min/max), but an auto-height column contributes only the
/// clamped size (<https://www.w3.org/TR/css-flexbox-1/#intrinsic-item-contributions>).
fn item_main_length(child: &FlexItem, dir: FlexDirection) -> f32 {
	let padding_border_sum = (child.padding + child.border).main_axis_sum(dir);
	child
		.flex_basis
		.maybe_min(child.max_size.main(dir))
		.maybe_max(child.min_size.main(dir))
		.max(padding_border_sum)
		+ child.margin.main_axis_sum(dir)
}

/// Determine the container's main size (if not already known).
fn determine_container_main_size(
	tree: &mut impl LayoutTree,
	available_space: Size<AvailableSpace>,
	lines: &mut [FlexLine<'_>],
	constants: &mut AlgoConstants,
) {
	let dir = constants.dir;
	let main_content_box_inset = constants.content_box_inset.main_axis_sum(constants.dir);

	let outer_main_size: f32 = constants
		.node_outer_size
		.main(constants.dir)
		.unwrap_or_else(|| match available_space.main(dir) {
			AvailableSpace::Definite(main_axis_available_space) => {
				let main_axis_gap = constants.gap.main(constants.dir);
				let longest_line_length: f32 = lines
					.iter()
					.map(|line| {
						let line_main_axis_gap = sum_axis_gaps(main_axis_gap, line.items.len());
						let total_target_size = line
							.items
							.iter()
							.map(|child| item_main_length(child, dir))
							.sum::<f32>();
						total_target_size + line_main_axis_gap
					})
					.max_by(f32::total_cmp)
					.unwrap_or(0.0);
				let size = longest_line_length + main_content_box_inset;
				// The available space is the content box's; the size is the
				// border box's.
				let available = main_axis_available_space + main_content_box_inset;
				if lines.len() > 1 {
					size.max(available)
				} else if constants.is_row && size > available + 1.0 / 64.0 {
					// An automatic width in definite space is fit-content:
					// min(max-content, max(min-content, available))
					// (<https://www.w3.org/TR/css-sizing-3/#fit-content-size>). The
					// line sums max-content flex base sizes, so past the space the
					// container takes the space, or its min-content size when that
					// is wider; its items then shrink into it, as in a stretched
					// block's width.
					let min_content = intrinsic_main_size(
						tree,
						available_space.with_main(dir, AvailableSpace::MinContent),
						lines,
						constants,
					) + main_content_box_inset;
					min_content.max(available).min(size)
				} else {
					size
				}
			},
			AvailableSpace::MinContent if constants.is_wrap => {
				let longest_line_length: f32 = lines
					.iter()
					.map(|line| {
						let line_main_axis_gap =
							sum_axis_gaps(constants.gap.main(constants.dir), line.items.len());
						let total_target_size = line
							.items
							.iter()
							.map(|child| item_main_length(child, dir))
							.sum::<f32>();
						total_target_size + line_main_axis_gap
					})
					.max_by(f32::total_cmp)
					.unwrap_or(0.0);
				longest_line_length + main_content_box_inset
			},
			AvailableSpace::MinContent | AvailableSpace::MaxContent => {
				intrinsic_main_size(tree, available_space, lines, constants) + main_content_box_inset
			},
		});

	let outer_main_size = outer_main_size
		.maybe_clamp(constants.min_size.main(constants.dir), constants.max_size.main(constants.dir))
		.max(main_content_box_inset);

	let inner_main_size = (outer_main_size - main_content_box_inset).max(0.0);
	constants
		.container_size
		.set_main(constants.dir, outer_main_size);
	constants
		.inner_container_size
		.set_main(constants.dir, inner_main_size);
	constants
		.node_inner_size
		.set_main(constants.dir, Some(inner_main_size));
}

/// The container's min- or max-content main size (content box) under a
/// constraint: the largest sum of its items' flexed contributions within one
/// line (<https://www.w3.org/TR/css-flexbox-1/#intrinsic-main-sizes>).
fn intrinsic_main_size(
	tree: &mut impl LayoutTree,
	available_space: Size<AvailableSpace>,
	lines: &mut [FlexLine<'_>],
	constants: &AlgoConstants,
) -> f32 {
	let dir = constants.dir;
	// Updated once per line as: "The flex container’s max-content size is the
	// largest sum of the afore-calculated sizes of all items within a single
	// line."
	let mut main_size = 0.0_f32;

	for line in lines.iter_mut() {
		for item in line.items.iter_mut() {
			let style_min = item.min_size.main(constants.dir);
			let margin_sum = item.margin.main_axis_sum(constants.dir);
			let style_preferred = item.size.main(constants.dir);
			let style_max = item.max_size.main(constants.dir);

			// Rows clamp by the flex basis floored by the preferred size, matching
			// Chrome and Firefox; columns by the flex base size alone, as
			// the spec says: a column item's `height` must not inflate
			// the container's max-content size beyond its basis.
			//
			// Spec: https://www.w3.org/TR/css-flexbox-1/#intrinsic-item-contributions
			// Spec modification: https://www.w3.org/TR/css-flexbox-1/#change-2016-max-contribution
			// Issue: https://github.com/w3c/csswg-drafts/issues/1435
			let clamping_basis = if constants.is_row {
				Some(item.flex_basis).maybe_max(style_preferred)
			} else {
				Some(item.flex_basis)
			};
			let flex_basis_min = clamping_basis.filter(|_| item.flex_shrink == 0.0);
			let flex_basis_max = clamping_basis.filter(|_| item.flex_grow == 0.0);

			let min_main_size = style_min
				.maybe_max(flex_basis_min)
				.or(flex_basis_min)
				.unwrap_or(item.resolved_minimum_main_size)
				.max(item.resolved_minimum_main_size);
			let max_main_size = style_max
				.maybe_min(flex_basis_max)
				.or(flex_basis_max)
				.unwrap_or(f32::INFINITY);

			let content_contribution = match (min_main_size, style_preferred, max_main_size) {
				// If the clamping values are such that max <= min, then we can
				// avoid the expensive step of computing the content size as we know
				// that the clamping values will override it anyway
				(min, Some(pref), max) if max <= min || max <= pref => {
					pref.min(max).max(min) + margin_sum
				},
				(min, _, max) if max <= min => min + margin_sum,

				// A scroll container contributes its flex base size unmeasured,
				// still clamped by its max main size floored by its min main
				// size: its content overflows into the scrollport instead of
				// growing the container (a virtual list's base size is its whole
				// item model).
				_ if item.is_scroll_container() => {
					item.flex_basis.min(max_main_size).max(min_main_size) + margin_sum
				},

				// Else compute the min- or -max content size and apply the full
				// formula for computing the min- or max- content contribution.
				//
				// A definite preferred main size is the content contribution (an
				// inherent-size measure of the item would return it), floored by
				// the item's main-axis padding and border, so measuring the item
				// can be skipped.
				(_, Some(pref), _) => {
					let item_pb_main = item.padding.main_axis_sum(constants.dir)
						+ item.border.main_axis_sum(constants.dir);
					let inner_main_size = pref.max(item_pb_main);
					if constants.is_row {
						(inner_main_size + margin_sum).maybe_clamp(style_min, style_max)
					} else {
						(inner_main_size.max(item.flex_basis) + margin_sum)
							.maybe_clamp(style_min, style_max)
					}
				},

				_ => {
					// Parent size for child sizing
					let cross_axis_parent_size = constants.node_inner_size.cross(dir);

					// Available space for child sizing (excluding the child's
					// margins)
					let child_min_cross = item.min_size.cross(dir);
					let child_max_cross = item.max_size.cross(dir);
					let cross_axis_available_space: AvailableSpace = available_space
						.cross(dir)
						.map_definite_value(|val| {
							(cross_axis_parent_size.unwrap_or(val) - item.margin.cross_axis_sum(dir))
								.max(0.0)
						})
						.maybe_clamp(child_min_cross, child_max_cross);

					let child_available_space =
						available_space.with_cross(dir, cross_axis_available_space);

					// Known dimensions for child sizing: the definite cross size
					// clamped by the cross min/max sizes, as in
					// `determine_flex_base_size` (an item
					// measured wider than its max-width wraps onto fewer lines and
					// under-reports its height).
					let child_known_dimensions = {
						let mut ckd = item.size.with_main(dir, None);
						ckd.set_cross(dir, ckd.cross(dir).maybe_clamp(child_min_cross, child_max_cross));
						if item.align_self == AlignItems::Stretch && ckd.cross(dir).is_none() {
							ckd.set_cross(dir, cross_axis_available_space.into_option());
						}
						ckd
					};

					// Either the min- or max- content size depending on which
					// constraint we are sizing under.
					let inner_main_size =
						measure_main(tree, item.node, &mut item.measured, dir, MainMeasure {
							known_dimensions: child_known_dimensions,
							parent_size:      constants.node_inner_size,
							available_space:  child_available_space,
						});

					// Asymmetrical between rows and columns, found by matching
					// WebKit and Firefox (the
					// `flex_basis_unconstraint_row`/`_column` cases): the
					// automatic block size of a block-level flex container is its
					// max-content size (<https://drafts.csswg.org/css-flexbox-1/#algo-main-container>), so
					// a column's flex basis does not shrink.
					if constants.is_row {
						(inner_main_size + margin_sum).maybe_clamp(style_min, style_max)
					} else {
						(inner_main_size.max(item.flex_basis) + margin_sum)
							.maybe_clamp(style_min, style_max)
					}
				},
			};
			item.content_flex_fraction = {
				let diff = content_contribution - margin_sum - item.flex_basis;
				if diff > 0.0 {
					diff / item.flex_grow.max(1.0)
				} else if diff < 0.0 {
					let scaled_shrink_factor = item.flex_shrink.max(1.0) * item.inner_flex_basis;
					diff / scaled_shrink_factor
				} else {
					// diff is 0.0 here (not NaN)
					0.0
				}
			};
		}

		// The spec scales everything by the line's largest flex fraction; neither
		// Chrome nor Firefox does, so each item uses its own.
		//
		// Add each item’s flex base size to the product of:
		//
		// - its flex grow factor (or scaled flex shrink factor, if the chosen
		//   max-content flex fraction was negative)
		// - the chosen max-content flex fraction
		//
		// then clamp that result by the max main size floored by the min main
		// size.
		//
		// A wrapping row container is at least as large as its largest item
		// (which matters when another item has a negative margin). This
		// matches Chrome. Firefox does not apply this floor.
		let floor_by_largest_item = constants.is_wrap && constants.is_row;
		let mut largest_item_size = 0.0_f32;
		let item_main_size_sum = line
			.items
			.iter_mut()
			.map(|item| {
				let flex_fraction = item.content_flex_fraction;

				let flex_contribution = if item.content_flex_fraction > 0.0 {
					item.flex_grow.max(1.0) * flex_fraction
				} else if item.content_flex_fraction < 0.0 {
					let scaled_shrink_factor = item.flex_shrink.max(1.0) * item.inner_flex_basis;
					if scaled_shrink_factor == 0.0 {
						0.0
					} else {
						scaled_shrink_factor * flex_fraction
					}
				} else {
					0.0
				};
				let size =
					item.flex_basis + flex_contribution + item.margin.main_axis_sum(constants.dir);
				if floor_by_largest_item {
					largest_item_size = largest_item_size.max(size);
				}
				size
			})
			.sum::<f32>();

		let gap_sum = sum_axis_gaps(constants.gap.main(constants.dir), line.items.len());
		main_size = main_size.max(largest_item_size.max(item_main_size_sum + gap_sum));
	}

	main_size
}

/// Resolve the flexible lengths of the items within a flex line: sets the main
/// component of each item's `target_size` and `outer_target_size`.
///
/// # [9.7. Resolving Flexible Lengths](https://www.w3.org/TR/css-flexbox-1/#resolve-flexible-lengths)
fn resolve_flexible_lengths(line: &mut FlexLine<'_>, constants: &AlgoConstants) {
	let total_main_axis_gap = sum_axis_gaps(constants.gap.main(constants.dir), line.items.len());

	// 1. Determine the used flex factor. Sum the outer hypothetical main sizes
	//    of all items on the line. If the sum is less than the flex container’s
	//    inner main size, use the flex grow factor for the rest of this
	//    algorithm; otherwise, use the flex shrink factor.

	let total_hypothetical_outer_main_size = line
		.items
		.iter()
		.map(|child| child.hypothetical_outer_size.main(constants.dir))
		.sum::<f32>();
	let used_flex_factor: f32 = total_main_axis_gap + total_hypothetical_outer_main_size;
	let growing = used_flex_factor < constants.node_inner_size.main(constants.dir).unwrap_or(0.0);
	let shrinking = used_flex_factor > constants.node_inner_size.main(constants.dir).unwrap_or(0.0);
	let exactly_sized = !growing && !shrinking;

	// 2. Size inflexible items. Freeze, setting its target main size to its
	//    hypothetical main size
	//    - Any item that has a flex factor of zero
	//    - If using the flex grow factor: any item that has a flex base size
	//      greater than its hypothetical main size
	//    - If using the flex shrink factor: any item that has a flex base size
	//      smaller than its hypothetical main size

	for child in line.items.iter_mut() {
		let inner_target_size = child.hypothetical_inner_size.main(constants.dir);
		child.target_size.set_main(constants.dir, inner_target_size);

		if exactly_sized
			|| (child.flex_grow == 0.0 && child.flex_shrink == 0.0)
			|| (growing && child.flex_basis > child.hypothetical_inner_size.main(constants.dir))
			|| (shrinking && child.flex_basis < child.hypothetical_inner_size.main(constants.dir))
		{
			child.frozen = true;
			let outer_target_size = inner_target_size + child.margin.main_axis_sum(constants.dir);
			child
				.outer_target_size
				.set_main(constants.dir, outer_target_size);
		}
	}

	if exactly_sized {
		return;
	}

	// 3. Calculate initial free space. Sum the outer sizes of all items on the
	//    line, and subtract this from the flex container’s inner main size. For
	//    frozen items, use their outer target main size; for other items, use
	//    their outer flex base size.

	let used_space: f32 = total_main_axis_gap
		+ line
			.items
			.iter()
			.map(|child| {
				if child.frozen {
					child.outer_target_size.main(constants.dir)
				} else {
					child.flex_basis + child.margin.main_axis_sum(constants.dir)
				}
			})
			.sum::<f32>();

	let initial_free_space = constants
		.node_inner_size
		.main(constants.dir)
		.maybe_sub(used_space)
		.unwrap_or(0.0);

	// 4. Loop

	loop {
		// a. Check for flexible items. If all the flex items on the line are
		// frozen, free space has been distributed; exit this loop. The space
		// used by the items and the sums of the unfrozen items' flex factors
		// (both needed for step b) are computed in the same pass.

		let mut all_frozen = true;
		let mut items_space: f32 = 0.0;
		let mut sum_flex_grow: f32 = 0.0;
		let mut sum_flex_shrink: f32 = 0.0;
		for child in line.items.iter() {
			if child.frozen {
				items_space += child.outer_target_size.main(constants.dir);
			} else {
				all_frozen = false;
				items_space += child.flex_basis + child.margin.main_axis_sum(constants.dir);
				sum_flex_grow += child.flex_grow;
				sum_flex_shrink += child.flex_shrink;
			}
		}
		if all_frozen {
			break;
		}

		// b. Calculate the remaining free space as for initial free space, above.
		// If the sum of the unfrozen flex items’ flex factors is less than one,
		// multiply the initial free space by this sum. If the magnitude of
		// this value is less than the magnitude of the remaining free space,
		// use this as the remaining free space.

		let used_space: f32 = total_main_axis_gap + items_space;

		let free_space = if growing && sum_flex_grow < 1.0 {
			(initial_free_space * sum_flex_grow - total_main_axis_gap).maybe_min(
				constants
					.node_inner_size
					.main(constants.dir)
					.maybe_sub(used_space),
			)
		} else if shrinking && sum_flex_shrink < 1.0 {
			(initial_free_space * sum_flex_shrink - total_main_axis_gap).maybe_max(
				constants
					.node_inner_size
					.main(constants.dir)
					.maybe_sub(used_space),
			)
		} else {
			(constants
				.node_inner_size
				.main(constants.dir)
				.maybe_sub(used_space))
			.unwrap_or(used_flex_factor - used_space)
		};

		// c. Distribute free space proportional to the flex factors.
		//    - If the remaining free space is zero Do Nothing
		//    - If using the flex grow factor Find the ratio of the item’s flex
		//      grow factor to the sum of the flex grow factors of all unfrozen
		//      items on the line. Set the item’s target main size to its flex
		//      base size plus a fraction of the remaining free space proportional
		//      to the ratio.
		//    - If using the flex shrink factor For every unfrozen item on the
		//      line, multiply its flex shrink factor by its inner flex base size,
		//      and note this as its scaled flex shrink factor. Find the ratio of
		//      the item’s scaled flex shrink factor to the sum of the scaled flex
		//      shrink factors of all unfrozen items on the line. Set the item’s
		//      target main size to its flex base size minus a fraction of the
		//      absolute value of the remaining free space proportional to the
		//      ratio. Note this may result in a negative inner main size; it will
		//      be corrected in the next step.
		//    - Otherwise Do Nothing

		if free_space.is_normal() {
			if growing && sum_flex_grow > 0.0 {
				for child in line.items.iter_mut().filter(|child| !child.frozen) {
					child.target_size.set_main(
						constants.dir,
						child.flex_basis + free_space * (child.flex_grow / sum_flex_grow),
					);
				}
			} else if shrinking && sum_flex_shrink > 0.0 {
				let sum_scaled_shrink_factor: f32 = line
					.items
					.iter()
					.filter(|child| !child.frozen)
					.map(|child| child.inner_flex_basis * child.flex_shrink)
					.sum();

				if sum_scaled_shrink_factor > 0.0 {
					for child in line.items.iter_mut().filter(|child| !child.frozen) {
						let scaled_shrink_factor = child.inner_flex_basis * child.flex_shrink;
						child.target_size.set_main(
							constants.dir,
							child.flex_basis
								+ free_space * (scaled_shrink_factor / sum_scaled_shrink_factor),
						);
					}
				}
			}
		}

		// d. Fix min/max violations. Clamp each non-frozen item’s target main
		// size by its used min and max main sizes and floor its content-box
		// size at zero. If the item’s target main size was made smaller by
		// this, it’s a max violation. If the item’s target main size was made
		// larger by this, it’s a min violation.

		let total_violation =
			line
				.items
				.iter_mut()
				.filter(|child| !child.frozen)
				.fold(0.0, |acc, child| -> f32 {
					let resolved_min_main = Some(child.resolved_minimum_main_size);
					let max_main = child.max_size.main(constants.dir);
					let clamped = child
						.target_size
						.main(constants.dir)
						.maybe_clamp(resolved_min_main, max_main)
						.max(0.0);
					child.violation = clamped - child.target_size.main(constants.dir);
					child.target_size.set_main(constants.dir, clamped);
					child.outer_target_size.set_main(
						constants.dir,
						child.target_size.main(constants.dir) + child.margin.main_axis_sum(constants.dir),
					);

					acc + child.violation
				});

		// e. Freeze over-flexed items. The total violation is the sum of the
		// adjustments from the previous step ∑(clamped size - unclamped size).
		// If the total violation is:
		//
		// - Zero: freeze all items.
		// - Positive: freeze all the items with min violations.
		// - Negative: freeze all the items with max violations.

		for child in line.items.iter_mut().filter(|child| !child.frozen) {
			match total_violation {
				v if v > 0.0 => child.frozen = child.violation > 0.0,
				v if v < 0.0 => child.frozen = child.violation < 0.0,
				_ => child.frozen = true,
			}
		}

		// f. Return to the start of this loop.
	}
}

/// Determine the hypothetical cross size of each item.
///
/// # [9.4. Cross Size Determination](https://www.w3.org/TR/css-flexbox-1/#cross-sizing)
///
/// - [**Determine the hypothetical cross size of each item**](https://www.w3.org/TR/css-flexbox-1/#algo-cross-item)
///   by performing layout with the used main size and the available space,
///   treating auto as fit-content.
fn determine_hypothetical_cross_size(
	tree: &mut impl LayoutTree,
	line: &mut FlexLine<'_>,
	constants: &AlgoConstants,
	node_size: Size<Option<f32>>,
	available_space: Size<AvailableSpace>,
) {
	// If the flex container is single-line and has a definite cross size then
	// that is the cross size of the line, whatever the hypothetical cross
	// sizes of the items are
	let line_cross_size_is_known = !constants.is_wrap && node_size.cross(constants.dir).is_some();

	for child in line.items.iter_mut() {
		let padding_border_sum = (child.padding + child.border).cross_axis_sum(constants.dir);

		// An item that will be stretched to a line whose cross size is already
		// known is not measured: its hypothetical cross size would be used
		// neither for the line nor for the item (see `calculate_cross_size`
		// and `determine_used_cross_size`)
		if line_cross_size_is_known
			&& child.is_stretched(constants.dir)
			&& !child.participates_in_baseline_alignment(constants.dir)
		{
			continue;
		}

		// The available space passed to the child excludes the child's margins
		let child_available_main = AvailableSpace::Definite(
			(constants.container_size.main(constants.dir) - child.margin.main_axis_sum(constants.dir))
				.max(0.0),
		);

		let min_cross = child.min_size.cross(constants.dir);
		let max_cross = child.max_size.cross(constants.dir);

		let child_cross = child
			.size
			.cross(constants.dir)
			.maybe_clamp(min_cross, max_cross)
			.maybe_max(padding_border_sum);

		let child_available_cross = available_space
			.cross(constants.dir)
			.map_definite_value(|val| (val - child.margin.cross_axis_sum(constants.dir)).max(0.0))
			.maybe_clamp(min_cross, max_cross)
			.maybe_max(padding_border_sum);

		// A cross size that is an intrinsic sizing keyword sets the constraint
		// the item is measured under.
		let child_available_cross = child
			.size_style
			.cross(constants.dir)
			.sizing_keyword()
			.unwrap_or(child_available_cross);

		let child_inner_cross = child_cross.unwrap_or_else(|| {
			tree
				.layout_child(
					child.node,
					LayoutInput {
						run_mode: RunMode::ComputeSize,
						sizing_mode: SizingMode::ContentSize,
						axis: cross_axis(constants.dir).into(),
						known_dimensions: Size {
							width:  if constants.is_row {
								Some(child.target_size.width)
							} else {
								child_cross
							},
							height: if constants.is_row {
								child_cross
							} else {
								Some(child.target_size.height)
							},
						},
						known_dimensions_are_definite: item_known_dimension_definiteness(
							constants, child,
						),
						parent_size: constants.node_inner_size,
						available_space: Size {
							width:  if constants.is_row {
								child_available_main
							} else {
								child_available_cross
							},
							height: if constants.is_row {
								child_available_cross
							} else {
								child_available_main
							},
						},
						percentage_axis: AbsoluteAxis::Horizontal,
						vertical_margins_are_collapsible: Line::FALSE,
					},
					Bfc::Own,
				)
				.size
				.get_abs(cross_axis(constants.dir))
				.maybe_clamp(min_cross, max_cross)
				.max(padding_border_sum)
		});
		let child_outer_cross = child_inner_cross + child.margin.cross_axis_sum(constants.dir);

		child
			.hypothetical_inner_size
			.set_cross(constants.dir, child_inner_cross);
		child
			.hypothetical_outer_size
			.set_cross(constants.dir, child_outer_cross);
	}
}

/// Calculate the baselines of the items that take part in baseline alignment.
fn calculate_children_base_lines(
	tree: &mut impl LayoutTree,
	node_size: Size<Option<f32>>,
	available_space: Size<AvailableSpace>,
	flex_lines: &mut [FlexLine<'_>],
	constants: &AlgoConstants,
) {
	// Only compute baselines for flex rows because we only support baseline
	// alignment in the cross axis where that axis is also the inline axis
	if !constants.is_row {
		return;
	}

	for line in flex_lines {
		// If a flex line has one or zero items participating in baseline
		// alignment then baseline alignment is a no-op so we skip
		let line_baseline_child_count = line
			.items
			.iter()
			.filter(|child| child.participates_in_baseline_alignment(constants.dir))
			.count();
		if line_baseline_child_count <= 1 {
			continue;
		}

		for child in line.items.iter_mut() {
			// Only calculate baselines for children participating in baseline
			// alignment
			if !child.participates_in_baseline_alignment(constants.dir) {
				continue;
			}

			let measured_size_and_baselines = tree.layout_child(
				child.node,
				LayoutInput {
					run_mode: RunMode::PerformLayout,
					sizing_mode: SizingMode::ContentSize,
					axis: RequestedAxis::Both,
					known_dimensions: Size {
						width:  Some(child.target_size.width),
						height: Some(child.hypothetical_inner_size.height),
					},
					known_dimensions_are_definite: item_known_dimension_definiteness(constants, child),
					parent_size: constants.node_inner_size,
					// The available space passed to the child excludes the child's
					// margins
					available_space: Size {
						width:  AvailableSpace::Definite(constants.container_size.width),
						height: available_space.height.maybe_set(node_size.height),
					}
					.maybe_sub(child.margin.sum_axes())
					.maybe_max(Size::ZERO),
					percentage_axis: AbsoluteAxis::Horizontal,
					vertical_margins_are_collapsible: Line::FALSE,
				},
				Bfc::Own,
			);

			let height = measured_size_and_baselines.size.height;
			let baseline = child_first_baseline(
				measured_size_and_baselines.baselines.first,
				height,
				child.overflow.y,
			)
			.unwrap_or(height);

			child.baseline = baseline + child.margin.top;
		}
	}
}

/// Calculate the cross size of each flex line.
///
/// # [9.4. Cross Size Determination](https://www.w3.org/TR/css-flexbox-1/#cross-sizing)
///
/// - [**Calculate the cross size of each flex line**](https://www.w3.org/TR/css-flexbox-1/#algo-cross-line).
fn calculate_cross_size(
	flex_lines: &mut [FlexLine<'_>],
	node_size: Size<Option<f32>>,
	constants: &AlgoConstants,
) {
	// If the flex container is single-line and has a definite cross size,
	// the cross size of the flex line is the flex container’s inner cross size.
	if !constants.is_wrap && node_size.cross(constants.dir).is_some() {
		let cross_axis_padding_border = constants.content_box_inset.cross_axis_sum(constants.dir);
		let cross_min_size = constants.min_size.cross(constants.dir);
		let cross_max_size = constants.max_size.cross(constants.dir);
		flex_lines[0].cross_size = node_size
			.cross(constants.dir)
			.maybe_clamp(cross_min_size, cross_max_size)
			.maybe_sub(cross_axis_padding_border)
			.maybe_max(0.0)
			.unwrap_or(0.0);
	} else {
		// Otherwise, for each flex line:
		//
		//    1. Collect all the flex items whose inline-axis is parallel to the
		//       main-axis, whose align-self is baseline, and whose cross-axis
		//       margins are both non-auto. Find the largest of the distances
		//       between each item’s baseline and its hypothetical outer
		//       cross-start edge, and the largest of the distances between each
		//       item’s baseline and its hypothetical outer cross-end edge, and
		//       sum these two values.

		//    2. Among all the items not collected by the previous step, find the
		//       largest outer hypothetical cross size.

		//    3. The used cross-size of the flex line is the largest of the
		//       numbers found in the previous two steps and zero.
		for line in flex_lines.iter_mut() {
			let max_baseline: f32 = line
				.items
				.iter()
				.map(|child| child.baseline)
				.fold(0.0, f32::max);
			line.cross_size = line
				.items
				.iter()
				.map(|child| {
					if child.participates_in_baseline_alignment(constants.dir) {
						max_baseline - child.baseline + child.hypothetical_outer_size.cross(constants.dir)
					} else {
						child.hypothetical_outer_size.cross(constants.dir)
					}
				})
				.fold(0.0, f32::max);
		}

		// If the flex container is single-line, then clamp the line’s cross-size
		// to be within the container’s computed min and max cross sizes.
		// Note that if CSS 2.1’s definition of min/max-width/height applied
		// more generally, this behavior would fall out automatically.
		if !constants.is_wrap {
			let cross_axis_padding_border = constants.content_box_inset.cross_axis_sum(constants.dir);
			let cross_min_size = constants.min_size.cross(constants.dir);
			let cross_max_size = constants.max_size.cross(constants.dir);
			flex_lines[0].cross_size = flex_lines[0].cross_size.maybe_clamp(
				cross_min_size.maybe_sub(cross_axis_padding_border),
				cross_max_size.maybe_sub(cross_axis_padding_border),
			);
		}
	}
}

/// Handle 'align-content: stretch'.
///
/// # [9.4. Cross Size Determination](https://www.w3.org/TR/css-flexbox-1/#cross-sizing)
///
/// - [**Handle 'align-content: stretch'**](https://www.w3.org/TR/css-flexbox-1/#algo-line-stretch).
///   If the flex container has a definite cross size, align-content is stretch,
///   and the sum of the flex lines' cross sizes is less than the flex
///   container’s inner cross size, increase the cross size of each flex line by
///   equal amounts such that the sum of their cross sizes exactly equals the
///   flex container’s inner cross size.
fn handle_align_content_stretch(
	flex_lines: &mut [FlexLine<'_>],
	node_size: Size<Option<f32>>,
	constants: &AlgoConstants,
) {
	if constants.align_content == AlignContent::Stretch {
		let cross_axis_padding_border = constants.content_box_inset.cross_axis_sum(constants.dir);
		let cross_min_size = constants.min_size.cross(constants.dir);
		let cross_max_size = constants.max_size.cross(constants.dir);
		let container_min_inner_cross = node_size
			.cross(constants.dir)
			.or(cross_min_size)
			.maybe_clamp(cross_min_size, cross_max_size)
			.maybe_sub(cross_axis_padding_border)
			.maybe_max(0.0)
			.unwrap_or(0.0);

		let total_cross_axis_gap =
			sum_axis_gaps(constants.gap.cross(constants.dir), flex_lines.len());
		let lines_total_cross: f32 =
			flex_lines.iter().map(|line| line.cross_size).sum::<f32>() + total_cross_axis_gap;

		if lines_total_cross < container_min_inner_cross {
			let remaining = container_min_inner_cross - lines_total_cross;
			let addition = remaining / flex_lines.len() as f32;
			for line in flex_lines.iter_mut() {
				line.cross_size += addition;
			}
		}
	}
}

/// Determine the used cross size of each flex item.
///
/// # [9.4. Cross Size Determination](https://www.w3.org/TR/css-flexbox-1/#cross-sizing)
///
/// - [**Determine the used cross size of each flex item**](https://www.w3.org/TR/css-flexbox-1/#algo-stretch).
///   If a flex item has align-self: stretch, its computed cross size property
///   is auto, and neither of its cross-axis margins are auto, the used outer
///   cross size is the used cross size of its flex line, clamped according to
///   the item’s used min and max cross sizes. Otherwise, the used cross size is
///   the item’s hypothetical cross size.
///
///   **Note that this step does not affect the main size of the flex item**.
fn determine_used_cross_size(
	tree: &impl LayoutTree,
	flex_lines: &mut [FlexLine<'_>],
	constants: &AlgoConstants,
) {
	for line in flex_lines {
		let line_cross_size = line.cross_size;

		for child in line.items.iter_mut() {
			child.target_size.set_cross(
				constants.dir,
				if child.is_stretched(constants.dir) {
					// The max size resolves against the container's inner size even
					// where a content-derived main size left the
					// item's percentages unresolved.
					let max_size = tree
						.style(child.node)
						.max_size
						.maybe_resolve(constants.node_inner_size, |c, basis| tree.calc(c, basis))
						.maybe_add(child.box_sizing_adjustment);

					(line_cross_size - child.margin.cross_axis_sum(constants.dir))
						.max(0.0)
						.maybe_clamp(child.min_size.cross(constants.dir), max_size.cross(constants.dir))
				} else {
					child.hypothetical_inner_size.cross(constants.dir)
				},
			);

			child.outer_target_size.set_cross(
				constants.dir,
				child.target_size.cross(constants.dir) + child.margin.cross_axis_sum(constants.dir),
			);
		}
	}
}

/// Distribute any remaining free space.
///
/// # [9.5. Main-Axis Alignment](https://www.w3.org/TR/css-flexbox-1/#main-alignment)
///
/// - [**Distribute any remaining free space**](https://www.w3.org/TR/css-flexbox-1/#algo-main-align).
///   For each flex line:
///
///   1. If the remaining free space is positive and at least one main-axis
///      margin on this line is `auto`, distribute the free space equally among
///      these margins. Otherwise, set all `auto` margins to zero.
///
///   2. Align the items along the main-axis per `justify-content`.
fn distribute_remaining_free_space(flex_lines: &mut [FlexLine<'_>], constants: &AlgoConstants) {
	for line in flex_lines {
		let total_main_axis_gap = sum_axis_gaps(constants.gap.main(constants.dir), line.items.len());
		let used_space: f32 = total_main_axis_gap
			+ line
				.items
				.iter()
				.map(|child| child.outer_target_size.main(constants.dir))
				.sum::<f32>();
		let mut free_space = constants.inner_container_size.main(constants.dir) - used_space;
		let mut num_auto_margins = 0;

		for child in line.items.iter_mut() {
			if child.margin_is_auto.main_start(constants.dir) {
				num_auto_margins += 1;
			}
			if child.margin_is_auto.main_end(constants.dir) {
				num_auto_margins += 1;
			}
		}

		if free_space > 0.0 && num_auto_margins > 0 {
			let margin = free_space / num_auto_margins as f32;

			for child in line.items.iter_mut() {
				if child.margin_is_auto.main_start(constants.dir) {
					if constants.is_row {
						child.margin.left = margin;
					} else {
						child.margin.top = margin;
					}
				}
				if child.margin_is_auto.main_end(constants.dir) {
					if constants.is_row {
						child.margin.right = margin;
					} else {
						child.margin.bottom = margin;
					}
				}
			}

			// The auto margins have absorbed all of the free space, leaving none
			// for `justify-content`
			free_space = 0.0;
		}

		let num_items = line.items.len();
		let layout_reverse = constants.dir.is_reverse();
		let gap = constants.gap.main(constants.dir);
		let justify_content_mode = apply_alignment_fallback(
			free_space,
			num_items,
			constants.justify_content,
			constants.justify_content_overflow,
		);

		let justify_item = |(i, child): (usize, &mut FlexItem)| {
			child.offset_main = compute_alignment_offset(
				free_space,
				num_items,
				gap,
				justify_content_mode,
				layout_reverse,
				i == 0,
			);
		};

		if layout_reverse {
			line
				.items
				.iter_mut()
				.rev()
				.enumerate()
				.for_each(justify_item);
		} else {
			line.items.iter_mut().enumerate().for_each(justify_item);
		}
	}
}

/// Resolve cross-axis `auto` margins.
///
/// # [9.6. Cross-Axis Alignment](https://www.w3.org/TR/css-flexbox-1/#cross-alignment)
///
/// - [**Resolve cross-axis `auto` margins**](https://www.w3.org/TR/css-flexbox-1/#algo-cross-margins).
///   If a flex item has auto cross-axis margins:
///
///   - If its outer cross size (treating those auto margins as zero) is less
///     than the cross size of its flex line, distribute the difference in those
///     sizes equally to the auto margins.
///
///   - Otherwise, if the block-start or inline-start margin (whichever is in
///     the cross axis) is auto, set it to zero. Set the opposite margin so that
///     the outer cross size of the item equals the cross size of its flex line.
fn resolve_cross_axis_auto_margins(flex_lines: &mut [FlexLine<'_>], constants: &AlgoConstants) {
	for line in flex_lines {
		let line_cross_size = line.cross_size;
		let max_baseline: f32 = line
			.items
			.iter()
			.map(|child| child.baseline)
			.fold(0.0, f32::max);
		let max_baseline_to_bottom_distance: f32 = line
			.items
			.iter()
			.filter(|child| child.participates_in_baseline_alignment(constants.dir))
			.map(|child| child.outer_target_size.cross(constants.dir) - child.baseline)
			.fold(0.0, f32::max);

		for child in line.items.iter_mut() {
			let free_space = line_cross_size - child.outer_target_size.cross(constants.dir);

			if child.margin_is_auto.cross_start(constants.dir)
				&& child.margin_is_auto.cross_end(constants.dir)
			{
				if constants.is_row {
					child.margin.top = free_space / 2.0;
					child.margin.bottom = free_space / 2.0;
				} else {
					child.margin.left = free_space / 2.0;
					child.margin.right = free_space / 2.0;
				}
			} else if child.margin_is_auto.cross_start(constants.dir) {
				if constants.is_row {
					child.margin.top = free_space;
				} else {
					child.margin.left = free_space;
				}
			} else if child.margin_is_auto.cross_end(constants.dir) {
				if constants.is_row {
					child.margin.bottom = free_space;
				} else {
					child.margin.right = free_space;
				}
			} else {
				// 14. Align all flex items along the cross-axis.
				child.offset_cross = align_flex_items_along_cross_axis(
					child,
					free_space,
					max_baseline,
					max_baseline_to_bottom_distance,
					constants,
				);
			}
		}
	}
}

/// Align all flex items along the cross-axis.
///
/// # [9.6. Cross-Axis Alignment](https://www.w3.org/TR/css-flexbox-1/#cross-alignment)
///
/// - [**Align all flex items along the cross-axis**](https://www.w3.org/TR/css-flexbox-1/#algo-cross-align)
///   per `align-self`, if neither of the item's cross-axis margins are `auto`.
fn align_flex_items_along_cross_axis(
	child: &FlexItem,
	free_space: f32,
	max_baseline: f32,
	max_baseline_to_bottom_distance: f32,
	constants: &AlgoConstants,
) -> f32 {
	match child.align_self {
		AlignItems::Start => 0.0,
		AlignItems::End => free_space,
		// `normal` resolved to `stretch` when the items were generated.
		AlignItems::FlexStart | AlignItems::Stretch | AlignItems::Normal => {
			if constants.is_wrap_reverse {
				free_space
			} else {
				0.0
			}
		},
		AlignItems::FlexEnd => {
			if constants.is_wrap_reverse {
				0.0
			} else {
				free_space
			}
		},
		AlignItems::Center => free_space / 2.0,
		AlignItems::Baseline => {
			if constants.is_row {
				if constants.is_wrap_reverse {
					// In a wrap-reverse container the cross axis is flipped, so the
					// baseline-aligned group of items is aligned to the cross-start
					// edge, which is the bottom of the line.
					let line_cross_size = free_space + child.outer_target_size.cross(constants.dir);
					line_cross_size - max_baseline_to_bottom_distance - child.baseline
				} else {
					max_baseline - child.baseline
				}
			} else if constants.is_wrap_reverse {
				// Baseline alignment only applies in rows (no vertical writing
				// modes): columns align it as flex-start.
				free_space
			} else {
				0.0
			}
		},
	}
}

/// Determine the flex container’s used cross size; returns the sum of the
/// lines' cross sizes.
///
/// # [9.6. Cross-Axis Alignment](https://www.w3.org/TR/css-flexbox-1/#cross-alignment)
///
/// - [**Determine the flex container’s used cross size**](https://www.w3.org/TR/css-flexbox-1/#algo-cross-container):
///
///     - If the cross size property is a definite size, use that, clamped by
///       the used min and max cross sizes of the flex container.
///
///     - Otherwise, use the sum of the flex lines' cross sizes, clamped by the
///       used min and max cross sizes of the flex container.
#[must_use]
fn determine_container_cross_size(
	flex_lines: &[FlexLine<'_>],
	node_size: Size<Option<f32>>,
	constants: &mut AlgoConstants,
) -> f32 {
	let total_cross_axis_gap = sum_axis_gaps(constants.gap.cross(constants.dir), flex_lines.len());
	let total_line_cross_size: f32 = flex_lines.iter().map(|line| line.cross_size).sum::<f32>();

	let padding_border_sum = constants.content_box_inset.cross_axis_sum(constants.dir);
	let cross_size = node_size
		.cross(constants.dir)
		.unwrap_or(total_line_cross_size + total_cross_axis_gap + padding_border_sum);
	let outer_container_size = clamp_cross_size(cross_size, constants);
	let inner_container_size = (outer_container_size - padding_border_sum).max(0.0);

	constants
		.container_size
		.set_cross(constants.dir, outer_container_size);
	constants
		.inner_container_size
		.set_cross(constants.dir, inner_container_size);

	total_line_cross_size
}

/// Bounds the cross size by the container's min/max and padding plus border.
fn clamp_cross_size(size: f32, constants: &AlgoConstants) -> f32 {
	let dir = constants.dir;
	size
		.maybe_clamp(constants.min_size.cross(dir), constants.max_size.cross(dir))
		.max(constants.content_box_inset.cross_axis_sum(dir))
}

/// Align all flex lines per `align-content`.
///
/// # [9.6. Cross-Axis Alignment](https://www.w3.org/TR/css-flexbox-1/#cross-alignment)
///
/// - [**Align all flex lines**](https://www.w3.org/TR/css-flexbox-1/#algo-line-align)
///   per `align-content`.
fn align_flex_lines_per_align_content(
	flex_lines: &mut [FlexLine<'_>],
	constants: &AlgoConstants,
	total_cross_size: f32,
) {
	let num_lines = flex_lines.len();
	let gap = constants.gap.cross(constants.dir);
	let total_cross_axis_gap = sum_axis_gaps(gap, num_lines);
	let free_space =
		constants.inner_container_size.cross(constants.dir) - total_cross_size - total_cross_axis_gap;

	let align_content_mode = apply_alignment_fallback(
		free_space,
		num_lines,
		constants.align_content,
		constants.align_content_overflow,
	);

	let align_line = |(i, line): (usize, &mut FlexLine<'_>)| {
		line.offset_cross = compute_alignment_offset(
			free_space,
			num_lines,
			gap,
			align_content_mode,
			constants.is_wrap_reverse,
			i == 0,
		);
	};

	if constants.is_wrap_reverse {
		flex_lines.iter_mut().rev().enumerate().for_each(align_line);
	} else {
		flex_lines.iter_mut().enumerate().for_each(align_line);
	}
}

/// Lays out one flex item at its used size, writes its layout, advances the
/// main offset past it and adds its scrollable overflow contribution.
fn calculate_flex_item(
	tree: &mut impl LayoutTree,
	item: &mut FlexItem,
	total_offset_main: &mut f32,
	total_offset_cross: f32,
	line_offset_cross: f32,
	total_overflow_rect: &mut Rect<f32>,
	constants: &AlgoConstants,
) {
	let container_size = constants.container_size;
	let direction = constants.dir;
	let border = constants.border;
	let layout_output = tree.layout_child(
		item.node,
		LayoutInput {
			run_mode: RunMode::PerformLayout,
			sizing_mode: SizingMode::ContentSize,
			axis: RequestedAxis::Both,
			known_dimensions: item.target_size.map(Some),
			known_dimensions_are_definite: item_known_dimension_definiteness(constants, item),
			parent_size: constants.node_inner_size,
			// The available space passed to the child excludes the child's margins
			available_space: (container_size - item.margin.sum_axes())
				.map(|s| AvailableSpace::Definite(s.max(0.0))),
			percentage_axis: AbsoluteAxis::Horizontal,
			vertical_margins_are_collapsible: Line::FALSE,
		},
		Bfc::Own,
	);
	let LayoutOutput { size, scrollable_overflow, .. } = layout_output;

	let main_relative_inset = item.relative_inset.main(direction);
	let cross_relative_inset = item.relative_inset.cross(direction);

	let offset_main = *total_offset_main
		+ item.offset_main
		+ item.margin.main_start(direction)
		+ main_relative_inset;

	let offset_cross = total_offset_cross
		+ item.offset_cross
		+ line_offset_cross
		+ item.margin.cross_start(direction)
		+ cross_relative_inset;

	let inner_baseline =
		child_first_baseline(layout_output.baselines.first, size.height, item.overflow.y)
			.unwrap_or(size.height);
	if direction.is_row() {
		let baseline_offset_cross = total_offset_cross
			+ item.offset_cross
			+ line_offset_cross
			+ item.margin.cross_start(direction);
		item.baseline = baseline_offset_cross + inner_baseline;
	} else {
		let baseline_offset_main =
			*total_offset_main + item.offset_main + item.margin.main_start(direction);
		item.baseline = baseline_offset_main + inner_baseline;
	}

	let location = if direction.is_row() {
		Point { x: offset_main, y: offset_cross }
	} else {
		Point { x: offset_cross, y: offset_main }
	};

	tree.set_layout(item.node, &Layout {
		location,
		size,
		scrollable_overflow,
		border: item.border,
		padding: item.padding,
		margin: item.margin,
	});

	*total_offset_main +=
		item.offset_main + item.margin.main_axis_sum(direction) + size.main(direction);

	let contribution_location = Point { x: location.x - border.left, y: location.y - border.top };
	*total_overflow_rect = total_overflow_rect.union(overflow::contribution(
		contribution_location,
		size,
		scrollable_overflow,
		item.overflow,
		constants.is_scroll_container,
	));
}

/// Lays out one flex line's items and advances the cross offset past it.
fn calculate_layout_line(
	tree: &mut impl LayoutTree,
	line: &mut FlexLine<'_>,
	total_offset_cross: &mut f32,
	overflow_rect: &mut Rect<f32>,
	constants: &AlgoConstants,
) {
	let mut total_offset_main = constants.content_box_inset.main_start(constants.dir);
	let line_offset_cross = line.offset_cross;

	if constants.dir.is_reverse() {
		for item in line.items.iter_mut().rev() {
			calculate_flex_item(
				tree,
				item,
				&mut total_offset_main,
				*total_offset_cross,
				line_offset_cross,
				overflow_rect,
				constants,
			);
		}
	} else {
		for item in line.items.iter_mut() {
			calculate_flex_item(
				tree,
				item,
				&mut total_offset_main,
				*total_offset_cross,
				line_offset_cross,
				overflow_rect,
				constants,
			);
		}
	}

	*total_offset_cross += line_offset_cross + line.cross_size;
}

/// Do a final layout pass and collect the resulting layouts; returns the
/// in-flow scrollable overflow.
fn final_layout_pass(
	tree: &mut impl LayoutTree,
	flex_lines: &mut [FlexLine<'_>],
	constants: &AlgoConstants,
) -> Rect<f32> {
	let mut total_offset_cross = constants.content_box_inset.cross_start(constants.dir);
	let mut overflow_rect = Rect::ZERO;

	if constants.is_wrap_reverse {
		for line in flex_lines.iter_mut().rev() {
			calculate_layout_line(tree, line, &mut total_offset_cross, &mut overflow_rect, constants);
		}
	} else {
		for line in flex_lines.iter_mut() {
			calculate_layout_line(tree, line, &mut total_offset_cross, &mut overflow_rect, constants);
		}
	}

	// A scroll container's own padding at the end of the content is part of its
	// scrollable overflow region, so it is included in the overflow rect.
	// Boxes that are not scroll containers do not extend their overflow
	// region by their own padding.
	if constants.is_scroll_container {
		overflow_rect.right += constants.content_box_inset.right - constants.border.right;
		overflow_rect.bottom += constants.content_box_inset.bottom - constants.border.bottom;
	}

	overflow_rect
}

/// The container's absolutely positioned children, in order, with their static
/// positions per the flexbox alignment rules
/// (<https://www.w3.org/TR/css-flexbox-1/#abspos-items>) and the padding box as the area
/// their insets resolve against.
fn collect_absolute_candidates(
	tree: &impl LayoutTree,
	node: NodeId,
	constants: &AlgoConstants,
	candidates: &mut Vec<Candidate>,
) {
	candidates.clear();
	let dir = constants.dir;
	let container_size = constants.container_size;
	let content_box_inset = constants.content_box_inset;
	let border = constants.border;

	let area = Area {
		size:   container_size - border.sum_axes(),
		offset: Point { x: border.left, y: border.top },
	};
	let main_axis_flex_start_reversed = dir.is_reverse();
	let cross_axis_flex_start_reversed = constants.is_wrap_reverse;

	// The static-position area in each axis is the container's content box
	let main_area = Line {
		start: content_box_inset.main_start(dir),
		end:   container_size.main(dir) - content_box_inset.main_end(dir),
	};
	let cross_area = Line {
		start: content_box_inset.cross_start(dir),
		end:   container_size.cross(dir) - content_box_inset.cross_end(dir),
	};

	// Main-axis static position (justify-content). `stretch` is invalid for
	// justify-content in flex layout, so it acts as `flex-start` (`normal` was
	// resolved to `flex-start`). `start`/`end` do not flip for reversed
	// directions; `flex-start`, `flex-end` and the distributed keywords'
	// fallbacks do. Chrome applies no `safe` fallback here.
	let main_edge = match (constants.justify_content, main_axis_flex_start_reversed) {
		(AlignContent::Start, _)
		| (
			AlignContent::SpaceBetween
			| AlignContent::Normal
			| AlignContent::Stretch
			| AlignContent::FlexStart,
			false,
		)
		| (AlignContent::FlexEnd, true) => StaticEdge::Start,
		(AlignContent::End, _)
		| (AlignContent::FlexEnd, false)
		| (
			AlignContent::FlexStart
			| AlignContent::Normal
			| AlignContent::Stretch
			| AlignContent::SpaceBetween,
			true,
		) => StaticEdge::End,
		(AlignContent::SpaceEvenly | AlignContent::SpaceAround | AlignContent::Center, _) => {
			StaticEdge::Center
		},
	};
	let main = StaticPosition { area: main_area, edge: main_edge };

	for &child in tree.children(node) {
		let child_style = tree.flow_style(child);
		if child_style.display == Display::None || child_style.position != Position::Absolute {
			continue;
		}
		let align_self =
			resolve_normal_alignment(child_style.align_self.unwrap_or(constants.align_items));

		// Cross-axis static position (align-self). `start`/`end` (and `baseline`,
		// whose static-position fallback is `start`) do not flip for
		// `wrap-reverse`; `flex-start`, `flex-end` and `stretch` (which
		// does not apply to absolutely positioned items, see "Example 3" at https://www.w3.org/TR/css-flexbox-1/#abspos-items) do.
		let cross_edge = match (align_self, cross_axis_flex_start_reversed) {
			(AlignItems::Start | AlignItems::Baseline, _)
			| (AlignItems::Stretch | AlignItems::Normal | AlignItems::FlexStart, false)
			| (AlignItems::FlexEnd, true) => StaticEdge::Start,
			(AlignItems::End, _)
			| (AlignItems::Stretch | AlignItems::Normal | AlignItems::FlexStart, true)
			| (AlignItems::FlexEnd, false) => StaticEdge::End,
			(AlignItems::Center, _) => StaticEdge::Center,
		};
		let cross = StaticPosition { area: cross_area, edge: cross_edge };

		let static_position = if constants.is_row {
			Point { x: main, y: cross }
		} else {
			Point { x: cross, y: main }
		};
		candidates.push(Candidate { node: child, static_position, area, origin: area.offset });
	}
}

/// Sums an axis' gaps between `num_items` items or lines.
fn sum_axis_gaps(gap: f32, num_items: usize) -> f32 {
	// Gaps only exist between items, so...
	if num_items <= 1 {
		// ...if there are less than 2 items then there are no gaps
		0.0
	} else {
		// ...otherwise there are (num_items - 1) gaps
		gap * (num_items - 1) as f32
	}
}
