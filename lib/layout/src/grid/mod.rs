//! Grid layout (<https://www.w3.org/TR/css-grid-1/>).
//!
//! Explicit tracks from `grid-template-rows`/`-columns` (with `auto-fill` and
//! `auto-fit` repetitions), implicit tracks sized by
//! `grid-auto-rows`/`-columns`, placement by line numbers and spans
//! with `grid-auto-flow` (row or column, sparse or dense), track sizing,
//! content and self alignment, and the grid areas of absolutely positioned
//! children. Named lines and areas (`grid-template-areas`) are not
//! supported.
#![expect(
	clippy::cast_possible_truncation,
	clippy::cast_possible_wrap,
	clippy::cast_sign_loss,
	clippy::cast_precision_loss,
	reason = "grid lines and track counts are bounded by MAX_GRID_TRACKS (10 000)"
)]

mod alignment;
mod explicit;
mod item;
mod placement;
mod track_sizing;
mod types;

use self::{
	alignment::{align_and_position_item, align_tracks},
	placement::{CellOccupancyMatrix, compute_grid_size_estimate, place_grid_items, primary_axis},
	track_sizing::{
		determine_if_item_crosses_flexible_or_intrinsic_tracks, resolve_item_track_indexes,
		track_sizing_algorithm,
	},
	types::TrackCounts,
};
pub(crate) use self::{
	item::GridItem,
	types::{GridTrack, Placement},
};
use crate::{
	absolute::{self, Area, Candidate, StaticPosition},
	geometry::{AbsoluteAxis, AbstractAxis, InBothAbsAxis, Line, Point, Rect, Size},
	resolve::{MaybeMath, MaybeResolve, ResolveOrZero},
	style::{
		AlignContent, AlignItems, AvailableSpace, BoxSizing, Display, GridPlacement, Length,
		MaxTrack, MinTrack, OverflowAlignment, Position, TrackList, TrackSize,
	},
	tree::{
		Baselines, Bfc, LayoutInput, LayoutOutput, LayoutTree, NodeId, RequestedAxis, RunMode,
		SizingMode,
	},
};

/// The grid container's resolved box, size constraints, alignment and available
/// space, from its style and the layout input.
struct Container {
	/// Resolved padding.
	padding:              Rect<f32>,
	/// Resolved border widths.
	border:               Rect<f32>,
	/// Padding plus border per axis.
	padding_border_size:  Size<f32>,
	/// Border-box min size, where definite.
	min_size:             Size<Option<f32>>,
	/// Border-box max size, where definite.
	max_size:             Size<Option<f32>>,
	/// Border-box preferred size, where definite (none for a content-size
	/// request).
	preferred_size:       Size<Option<f32>>,
	/// Whether the container is a scroll container.
	scrolls:              bool,
	/// Padding plus border: the content box's inset in the border box.
	content_box_inset:    Rect<f32>,
	/// `align-content`, `normal` as `stretch`.
	align_content:        AlignContent,
	/// `justify-content`, `normal` as `stretch`.
	justify_content:      AlignContent,
	/// The `<overflow-position>` of `align-content` and `justify-content`.
	content_overflow:     Line<OverflowAlignment>,
	/// `align-items`.
	align_items:          AlignItems,
	/// `justify-items`.
	justify_items:        AlignItems,
	/// The space available to size the tracks in.
	available_grid_space: Size<AvailableSpace>,
	/// Border-box size, where definite.
	outer_node_size:      Size<Option<f32>>,
	/// Content-box min size, where definite.
	inner_min_size:       Size<Option<f32>>,
	/// Content-box max size, where definite.
	inner_max_size:       Size<Option<f32>>,
	/// Content-box size, where definite.
	inner_node_size:      Size<Option<f32>>,
}

impl Container {
	/// Resolves `node`'s style against `input`
	/// (<https://www.w3.org/TR/css-grid-1/#available-grid-space>).
	fn new(tree: &impl LayoutTree, node: NodeId, input: LayoutInput) -> Self {
		let LayoutInput { known_dimensions, parent_size, available_space, .. } = input;
		let style = tree.flow_style(node);
		let calc = |c, b| tree.calc(c, b);

		let padding = style
			.padding
			.resolve_or_zero(input.percentage_basis(), calc);
		let border = style.border.resolve_or_zero(input.percentage_basis(), calc);
		let padding_border = padding + border;
		let padding_border_size = padding_border.sum_axes();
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
		let preferred_size = if input.sizing_mode == SizingMode::InherentSize {
			style
				.size
				.maybe_resolve(parent_size, calc)
				.maybe_add(box_sizing_adjustment)
		} else {
			Size::NONE
		};

		let scrolls = style.is_scroll_container();
		let content_box_inset = padding_border;

		// `normal` behaves as `stretch` for grid containers
		let normal_as_stretch = |alignment| match alignment {
			AlignContent::Normal => AlignContent::Stretch,
			alignment => alignment,
		};
		let align_content = normal_as_stretch(style.align_content);
		let justify_content = normal_as_stretch(style.justify_content);
		let align_items = style.align_items;
		let justify_items = style.justify_items;

		let constrained_available_space = known_dimensions
			.or(preferred_size)
			.map(|size| size.map(AvailableSpace::Definite))
			.unwrap_or(available_space)
			.maybe_clamp(min_size, max_size)
			.maybe_max(padding_border_size);

		let available_grid_space = Size {
			width:  constrained_available_space
				.width
				.map_definite_value(|space| space - content_box_inset.horizontal_axis_sum()),
			height: constrained_available_space
				.height
				.map_definite_value(|space| space - content_box_inset.vertical_axis_sum()),
		};

		let outer_node_size = known_dimensions
			.or(preferred_size)
			.maybe_clamp(min_size, max_size)
			.maybe_max(padding_border_size);

		// The track sizing algorithm operates on the grid container's content
		// box, so the min/max sizes (which are border-box sizes) need
		// converting to content-box sizes before being passed to it
		let inner_min_size = min_size.maybe_sub(content_box_inset.sum_axes());
		let inner_max_size = max_size.maybe_sub(content_box_inset.sum_axes());
		let inner_node_size = Size {
			width:  outer_node_size
				.width
				.map(|space| space - content_box_inset.horizontal_axis_sum()),
			height: outer_node_size
				.height
				.map(|space| space - content_box_inset.vertical_axis_sum()),
		};

		Self {
			padding,
			border,
			padding_border_size,
			min_size,
			max_size,
			preferred_size,
			scrolls,
			content_box_inset,
			align_content,
			justify_content,
			content_overflow: Line {
				start: style.align_content_overflow,
				end:   style.justify_content_overflow,
			},
			align_items,
			justify_items,
			available_grid_space,
			outer_node_size,
			inner_min_size,
			inner_max_size,
			inner_node_size,
		}
	}
}

/// Lays out grid container `node` for `input`.
///
/// Resolves the explicit grid, places the items (resolving the implicit
/// grid), sizes the tracks, aligns the tracks and items, and places the
/// absolutely positioned children in their grid areas.
pub fn layout(tree: &mut impl LayoutTree, node: NodeId, input: LayoutInput) -> LayoutOutput {
	let run_mode = input.run_mode;

	let container = Container::new(&*tree, node, input);
	let outer_node_size = container.outer_node_size;

	// Short-circuit layout if the container's size is fully determined by the
	// container's size and the run mode is ComputeSize (and thus the
	// container's size is all that we're interested in)
	if run_mode == RunMode::ComputeSize {
		if let Size { width: Some(width), height: Some(height) } = outer_node_size {
			return LayoutOutput::from_outer_size(Size { width, height });
		}

		// We can also short-circuit if the width is known and only the width has
		// been requested.
		if input.axis == RequestedAxis::Horizontal
			&& let Some(width) = outer_node_size.width
		{
			return LayoutOutput::from_outer_size(Size { width, height: 0.0 });
		}
	}

	let mut items = crate::scratch::take(tree, |s| &mut s.grid_items);
	let mut placements = crate::scratch::take(tree, |s| &mut s.grid_placements);
	let mut columns = crate::scratch::take(tree, |s| &mut s.grid_tracks);
	let mut rows = crate::scratch::take(tree, |s| &mut s.grid_tracks);
	let output = layout_with_scratch(
		tree,
		node,
		input,
		container,
		&mut items,
		&mut placements,
		&mut columns,
		&mut rows,
	);
	crate::scratch::give(tree, |s| &mut s.grid_tracks, rows);
	crate::scratch::give(tree, |s| &mut s.grid_tracks, columns);
	crate::scratch::give(tree, |s| &mut s.grid_placements, placements);
	crate::scratch::give(tree, |s| &mut s.grid_items, items);
	output
}

#[expect(clippy::too_many_lines, reason = "the grid algorithm's phases, in order")]
#[expect(clippy::too_many_arguments, reason = "reused per-pass scratch buffers")]
fn layout_with_scratch(
	tree: &mut impl LayoutTree,
	node: NodeId,
	input: LayoutInput,
	container: Container,
	items: &mut Vec<GridItem>,
	placements: &mut Vec<InBothAbsAxis<Line<Placement>>>,
	columns: &mut Vec<GridTrack>,
	rows: &mut Vec<GridTrack>,
) -> LayoutOutput {
	let LayoutInput { known_dimensions, run_mode, .. } = input;
	let Container {
		padding,
		border,
		padding_border_size,
		min_size,
		max_size,
		preferred_size,
		scrolls,
		content_box_inset,
		align_content,
		justify_content,
		content_overflow,
		align_items,
		justify_items,
		available_grid_space,
		outer_node_size,
		inner_min_size,
		inner_max_size,
		mut inner_node_size,
	} = container;

	// 2. Resolve the explicit grid: repeat the auto repetitions to fill the
	//    container, then clamp to MAX_GRID_TRACKS tracks in each axis
	//    (https://www.w3.org/TR/css-grid-1/#overlarge-grids)
	let style = tree.flow_style(node);
	let calc = |c, b| tree.calc(c, b);
	let repetitions = Size {
		width:  style.grid_template_columns.repetitions(
			inner_node_size.width,
			inner_min_size.width,
			inner_max_size.width,
			style.gap.width,
			calc,
		),
		height: style.grid_template_rows.repetitions(
			inner_node_size.height,
			inner_min_size.height,
			inner_max_size.height,
			style.gap.height,
			calc,
		),
	};
	let explicit_col_count = style.grid_template_columns.explicit_len(repetitions.width);
	let explicit_row_count = style.grid_template_rows.explicit_len(repetitions.height);

	// 3. Create the grid items (in document order). Absolutely positioned and
	//    `display: none` children do not take part in grid placement and do not
	//    create implicit tracks.
	let child_count = tree.children(node).len();
	items.clear();
	placements.clear();
	items.reserve(child_count);
	placements.reserve(child_count);
	for &child in tree.children(node) {
		let child_style = tree.flow_style(child);
		if child_style.display == Display::None || child_style.position == Position::Absolute {
			continue;
		}
		placements.push(InBothAbsAxis {
			horizontal: Line::<Placement>::from_style(child_style.grid_column, explicit_col_count),
			vertical:   Line::<Placement>::from_style(child_style.grid_row, explicit_row_count),
		});
		items.push(GridItem::new(child, child_style, align_items, justify_items));
	}

	// 4. Implicit Grid: Estimate Track Counts
	let (est_col_counts, est_row_counts) =
		compute_grid_size_estimate(explicit_col_count, explicit_row_count, placements);

	// 5. Grid Item Placement
	// Match items (children) to a definite grid position (row start/end and
	// column start/end position)
	let flow = tree.style(node).grid_auto_flow;
	let mut cell_occupancy_matrix =
		CellOccupancyMatrix::with_track_counts(est_col_counts, est_row_counts, primary_axis(flow));
	place_grid_items(&mut cell_occupancy_matrix, items, placements, flow.is_dense());

	// Extract track counts from previous step (auto-placement can expand the
	// number of tracks)
	let final_col_counts = cell_occupancy_matrix.track_counts(AbsoluteAxis::Horizontal);
	let final_row_counts = cell_occupancy_matrix.track_counts(AbsoluteAxis::Vertical);

	// 5. Initialize Tracks
	// Initialize (explicit and implicit) grid tracks (and gutters)
	// This resolves the min and max track sizing functions for all tracks and
	// gutters, and collapses the empty `auto-fit` ones
	let style = tree.flow_style(node);
	initialize_grid_tracks(
		&cell_occupancy_matrix,
		AbsoluteAxis::Horizontal,
		&style.grid_template_columns,
		repetitions.width,
		&style.grid_auto_columns,
		style.gap.width,
		columns,
	);
	initialize_grid_tracks(
		&cell_occupancy_matrix,
		AbsoluteAxis::Vertical,
		&style.grid_template_rows,
		repetitions.height,
		&style.grid_auto_rows,
		style.gap.height,
		rows,
	);

	// 6. Track Sizing

	// Convert grid placements in origin-zero coordinates to indexes into the
	// GridTrack (rows and columns) vectors
	resolve_item_track_indexes(items, final_col_counts, final_row_counts);
	// For each item, and in each axis, determine whether the item crosses any
	// flexible (fr) tracks
	determine_if_item_crosses_flexible_or_intrinsic_tracks(items, columns, rows);

	// Determine if the grid has any baseline aligned items
	let has_baseline_aligned_item = items
		.iter()
		.any(GridItem::participates_in_baseline_alignment);

	// Run track sizing algorithm for Inline axis
	track_sizing_algorithm(
		tree,
		AbstractAxis::Inline,
		inner_min_size.get(AbstractAxis::Inline),
		inner_max_size.get(AbstractAxis::Inline),
		justify_content,
		align_content,
		available_grid_space,
		inner_node_size,
		columns,
		rows,
		items,
		max_track_size_estimate,
		has_baseline_aligned_item,
	);
	let initial_column_sum = columns.iter().map(|track| track.base_size).sum::<f32>();
	inner_node_size.width = inner_node_size.width.or(Some(initial_column_sum));

	// If only the container's width has been requested then we can skip sizing
	// the rows entirely (which avoids measuring the height of every item), as
	// column sizing is not re-run when only computing the container's size.
	// Note: the short-circuit above has already handled the case where the
	// container's width is known.
	if run_mode == RunMode::ComputeSize && input.axis == RequestedAxis::Horizontal {
		let width = (initial_column_sum + content_box_inset.horizontal_axis_sum())
			.maybe_clamp(min_size.width, max_size.width)
			.max(padding_border_size.width);
		return LayoutOutput::from_outer_size(Size { width, height: 0.0 });
	}

	for item in items.iter_mut() {
		item.grid_area_size_cache = None;
	}

	// Run track sizing algorithm for Block axis
	track_sizing_algorithm(
		tree,
		AbstractAxis::Block,
		inner_min_size.get(AbstractAxis::Block),
		inner_max_size.get(AbstractAxis::Block),
		align_content,
		justify_content,
		available_grid_space,
		inner_node_size,
		rows,
		columns,
		items,
		base_size_estimate,
		false, // Row sizing applies no baseline shims.
	);
	let initial_row_sum = rows.iter().map(|track| track.base_size).sum::<f32>();

	// 6. Compute container size
	let resolved_style_size = known_dimensions.or(preferred_size);
	let mut container_border_box = Size {
		width:  resolved_style_size
			.get(AbstractAxis::Inline)
			.unwrap_or_else(|| initial_column_sum + content_box_inset.horizontal_axis_sum())
			.maybe_clamp(min_size.width, max_size.width)
			.max(padding_border_size.width),
		height: resolved_style_size
			.get(AbstractAxis::Block)
			.unwrap_or_else(|| initial_row_sum + content_box_inset.vertical_axis_sum())
			.maybe_clamp(min_size.height, max_size.height)
			.max(padding_border_size.height),
	};
	let mut container_content_box = Size {
		width:  f32::max(0.0, container_border_box.width - content_box_inset.horizontal_axis_sum()),
		height: f32::max(0.0, container_border_box.height - content_box_inset.vertical_axis_sum()),
	};

	// If only the container's size has been requested
	if run_mode == RunMode::ComputeSize {
		return LayoutOutput::from_outer_size(container_border_box);
	}

	// The container's size is now determined, so percentages resolve against its
	// content box when re-running track sizing. This may be a no-op if the
	// container's size was known upfront (in which case it already equals
	// `inner_node_size`).
	inner_node_size = container_content_box.map(Some);

	// Column sizing must be re-run (once) if:
	//
	// - The grid container's width was initially indefinite and there are any
	//   columns with percentage track sizing functions
	// - Any grid item crossing an intrinsically sized track's min content
	//   contribution width has changed
	//
	// A rerun sizes every track of the axis, not only those that need it.
	let mut intrinsic_column_contribution_changed = false;

	let has_percentage_column = columns.iter().any(GridTrack::uses_percentage);
	let has_percentage_row = rows.iter().any(GridTrack::uses_percentage);
	let parent_width_indefinite = outer_node_size.width.is_none();
	let mut rerun_column_sizing = parent_width_indefinite && has_percentage_column;

	if rerun_column_sizing {
		// Clear intrinsic width caches
		for item in items.iter_mut() {
			item.grid_area_size_cache = None;
			item.min_content_contribution_cache.width = None;
			item.max_content_contribution_cache.width = None;
			item.minimum_contribution_cache.width = None;
		}
	} else {
		// Note: every item must be visited (no short-circuiting) as each visit
		// updates the item's caches
		for item in items
			.iter_mut()
			.filter(|item| item.crosses_intrinsic_column)
		{
			let has_changed = update_min_content_contribution(
				tree,
				item,
				AbstractAxis::Inline,
				columns,
				rows,
				inner_node_size,
			);
			intrinsic_column_contribution_changed |= has_changed;
		}
		rerun_column_sizing = intrinsic_column_contribution_changed;
	}

	// Row sizing must be re-run (once) if:
	//
	// - The grid container's height was initially indefinite and there are any
	//   rows with percentage track sizing functions
	// - Column sizing was re-run and any grid item crossing an intrinsically
	//   sized track's min content contribution height has changed
	//
	// A rerun sizes every track of the axis, not only those that need it.
	let parent_height_indefinite = outer_node_size.height.is_none();
	let mut rerun_row_sizing = parent_height_indefinite && has_percentage_row;
	let mut intrinsic_row_contribution_changed = false;

	if rerun_row_sizing {
		// Clear intrinsic height caches
		for item in items.iter_mut() {
			item.grid_area_size_cache = None;
			item.min_content_contribution_cache.height = None;
			item.max_content_contribution_cache.height = None;
			item.minimum_contribution_cache.height = None;
		}
	}

	if rerun_column_sizing {
		// Re-run track sizing algorithm for Inline axis
		track_sizing_algorithm(
			tree,
			AbstractAxis::Inline,
			inner_min_size.get(AbstractAxis::Inline),
			inner_max_size.get(AbstractAxis::Inline),
			justify_content,
			align_content,
			available_grid_space,
			inner_node_size,
			columns,
			rows,
			items,
			base_size_estimate,
			has_baseline_aligned_item,
		);

		// The column widths may have changed, so the items' intrinsic height
		// contributions need to be recomputed (unless row sizing is being
		// re-run anyway, in which case the caches have already been
		// cleared).
		if !rerun_row_sizing {
			// Note: every item must be visited (no short-circuiting) as each visit
			// updates the item's caches
			for item in items.iter_mut().filter(|item| item.crosses_intrinsic_row) {
				let has_changed = update_min_content_contribution(
					tree,
					item,
					AbstractAxis::Block,
					rows,
					columns,
					inner_node_size,
				);
				intrinsic_row_contribution_changed |= has_changed;
			}
			rerun_row_sizing = intrinsic_row_contribution_changed;
		}
	}

	if rerun_row_sizing {
		// Re-run track sizing algorithm for Block axis
		track_sizing_algorithm(
			tree,
			AbstractAxis::Block,
			inner_min_size.get(AbstractAxis::Block),
			inner_max_size.get(AbstractAxis::Block),
			align_content,
			justify_content,
			available_grid_space,
			inner_node_size,
			rows,
			columns,
			items,
			base_size_estimate,
			false, // Row sizing applies no baseline shims.
		);
	}

	if intrinsic_column_contribution_changed && !has_percentage_column {
		let final_column_sum = columns.iter().map(|track| track.base_size).sum::<f32>();
		container_border_box.width = resolved_style_size
			.get(AbstractAxis::Inline)
			.unwrap_or_else(|| final_column_sum + content_box_inset.horizontal_axis_sum())
			.maybe_clamp(min_size.width, max_size.width)
			.max(padding_border_size.width);
		container_content_box.width =
			f32::max(0.0, container_border_box.width - content_box_inset.horizontal_axis_sum());
	}

	if intrinsic_row_contribution_changed && !has_percentage_row {
		let final_row_sum = rows.iter().map(|track| track.base_size).sum::<f32>();
		container_border_box.height = resolved_style_size
			.get(AbstractAxis::Block)
			.unwrap_or_else(|| final_row_sum + content_box_inset.vertical_axis_sum())
			.maybe_clamp(min_size.height, max_size.height)
			.max(padding_border_size.height);
		container_content_box.height =
			f32::max(0.0, container_border_box.height - content_box_inset.vertical_axis_sum());
	}

	// 8. Track Alignment

	// Align columns
	align_tracks(
		container_content_box.get(AbstractAxis::Inline),
		Line { start: padding.left, end: padding.right },
		Line { start: border.left, end: border.right },
		columns,
		justify_content,
		content_overflow.end,
	);
	// Align rows
	align_tracks(
		container_content_box.get(AbstractAxis::Block),
		Line { start: padding.top, end: padding.bottom },
		Line { start: border.top, end: border.bottom },
		rows,
		align_content,
		content_overflow.start,
	);

	// 9. Size, Align, and Position Grid Items

	let mut item_overflow_rect = Rect::ZERO;
	let container_alignment_styles =
		InBothAbsAxis { horizontal: justify_items, vertical: align_items };

	// Position in-flow children (stored in items vector)
	for item in items.iter_mut() {
		let grid_area = Rect {
			top:    rows[item.row_indexes.start as usize + 1].offset,
			bottom: rows[item.row_indexes.end as usize].offset,
			left:   columns[item.column_indexes.start as usize + 1].offset,
			right:  columns[item.column_indexes.end as usize].offset,
		};
		let positioned = align_and_position_item(
			tree,
			item.node,
			grid_area,
			container_alignment_styles,
			item.baseline_shim,
			border,
			scrolls,
		);
		item.y_position = positioned.y_position;
		item.height = positioned.height;
		item.baseline = positioned.baseline;
		item_overflow_rect = item_overflow_rect.union(positioned.overflow_contribution);
	}

	// Lay out hidden children as nothing, and collect the absolutely positioned
	// children with their static positions and grid areas, resolved against
	// the final tracks.
	let absolute_position_offset = Point { x: border.left, y: border.top };
	let absolute_position_area = container_border_box - border.sum_axes();
	let padding_box = Rect {
		left:   absolute_position_offset.x,
		right:  absolute_position_offset.x + absolute_position_area.width,
		top:    absolute_position_offset.y,
		bottom: absolute_position_offset.y + absolute_position_area.height,
	};
	let mut candidates = crate::scratch::take(tree, |s| &mut s.abs_candidates);
	for index in 0..tree.children(node).len() {
		let child = tree.children(node)[index];
		let child_style = tree.flow_style(child);

		if child_style.display == Display::None {
			tree.layout_child(child, LayoutInput::HIDDEN, Bfc::Own);
			continue;
		}
		if child_style.position != Position::Absolute {
			continue;
		}

		let justify_self = child_style.justify_self.unwrap_or(justify_items);
		let align_self = child_style.align_self.unwrap_or(align_items);
		let grid_row = child_style.grid_row;
		let grid_column = child_style.grid_column;

		// The static-position rectangle: the grid area determined by the
		// grid-placement properties (https://www.w3.org/TR/css-grid-1/#static-position)
		let static_area = static_position_grid_area(
			grid_row,
			grid_column,
			final_row_counts,
			final_col_counts,
			rows,
			columns,
			border,
			container_border_box,
		);
		// The containing block: the grid area its placement names, sides naming
		// `auto` or a line outside the grid falling back to the padding box
		// (https://www.w3.org/TR/css-grid-1/#abspos-items)
		let columns_area = absolute_grid_axis(grid_column, final_col_counts, columns, Line {
			start: padding_box.left,
			end:   padding_box.right,
		});
		let rows_area = absolute_grid_axis(grid_row, final_row_counts, rows, Line {
			start: padding_box.top,
			end:   padding_box.bottom,
		});

		candidates.push(Candidate {
			node:            child,
			static_position: Point {
				x: StaticPosition::aligned(justify_self, Line {
					start: static_area.left,
					end:   static_area.right,
				}),
				y: StaticPosition::aligned(align_self, Line {
					start: static_area.top,
					end:   static_area.bottom,
				}),
			},
			area:            Area {
				size:   Size {
					width:  columns_area.end - columns_area.start,
					height: rows_area.end - rows_area.start,
				},
				offset: Point { x: columns_area.start, y: rows_area.start },
			},
			origin:          absolute_position_offset,
		});
	}

	// A scroll container's own padding at the end of the content is part of its
	// scrollable overflow region, so it is included in the in-flow overflow
	// rect. Boxes that are not scroll containers do not extend their overflow
	// region by their own padding.
	let mut scrollable_overflow = item_overflow_rect;
	if scrolls {
		scrollable_overflow.right += padding.right;
		scrollable_overflow.bottom += padding.bottom;
	}

	// Determine the grid container baseline(s) (currently we only compute the
	// first baseline): none without in-flow items.
	let grid_container_baseline =
		items
			.iter()
			.map(|item| item.row_indexes.start)
			.min()
			.map(|first_row| {
				// Check if any items in the first row containing items participate
				// in baseline alignment (items with an auto block-axis
				// margin do not participate: https://www.w3.org/TR/css-align-3/#baseline-align-self)
				let mut first_row_items = items
					.iter()
					.filter(|item| item.row_indexes.start == first_row);
				let first_item = first_row_items.next().expect("the first row has an item");
				let item = if first_item.participates_in_baseline_alignment() {
					first_item
				} else {
					first_row_items
						.find(|item| item.participates_in_baseline_alignment())
						.unwrap_or(first_item)
				};
				item.y_position + item.baseline.unwrap_or(item.height)
			});

	let mut output = LayoutOutput::from_sizes_and_baselines(
		container_border_box,
		scrollable_overflow,
		Baselines::from_first(grid_container_baseline),
	);
	absolute::layout(tree, node, &candidates, &mut output.scrollable_overflow);
	crate::scratch::give(tree, |s| &mut s.abs_candidates, candidates);
	output
}

/// The other-axis track size estimate of the first column sizing pass: the
/// track's fixed max track sizing function.
fn max_track_size_estimate<T: LayoutTree>(
	track: &GridTrack,
	parent_size: Option<f32>,
	tree: &T,
) -> Option<f32> {
	track
		.max_track_sizing_function
		.definite_value(parent_size, |c, b| tree.calc(c, b))
}

/// The other-axis track size estimate once that axis is sized: the track's base
/// size.
#[expect(clippy::unnecessary_wraps, reason = "a track size estimate")]
const fn base_size_estimate<T: LayoutTree>(
	track: &GridTrack,
	_parent_size: Option<f32>,
	_tree: &T,
) -> Option<f32> {
	Some(track.base_size)
}

/// Recomputes `item`'s min-content contribution in `axis` against the sized
/// tracks of the other axis, resetting its contribution caches; returns whether
/// it changed.
fn update_min_content_contribution(
	tree: &mut impl LayoutTree,
	item: &mut GridItem,
	axis: AbstractAxis,
	axis_tracks: &[GridTrack],
	other_axis_tracks: &[GridTrack],
	inner_node_size: Size<Option<f32>>,
) -> bool {
	let grid_area_size = item.grid_area_size(
		axis,
		axis_tracks,
		other_axis_tracks,
		inner_node_size,
		|track, _| Some(track.base_size),
		&|c, b| tree.calc(c, b),
	);
	let available_space = grid_area_size.with(axis, None);
	let new_min_content_contribution =
		item.min_content_contribution(axis, tree, grid_area_size, available_space);

	let has_changed =
		Some(new_min_content_contribution) != item.min_content_contribution_cache.get(axis);

	item.grid_area_size_cache = Some(grid_area_size);
	item
		.min_content_contribution_cache
		.set(axis, Some(new_min_content_contribution));
	item.max_content_contribution_cache.set(axis, None);
	item.minimum_contribution_cache.set(axis, None);

	has_changed
}

/// The tracks and gutters of `axis` of the placed grid `occupancy`: leading
/// implicit tracks, the explicit tracks of `template` with its auto
/// repetition repeated `repetitions` times, trailing implicit tracks, gutters
/// of `gap` between them, and the outer gutters collapsed. Explicit `auto-fit`
/// tracks no item occupies collapse with their gutters.
///
/// Implicit tracks repeat `auto_tracks` (`grid-auto-rows`/`-columns`; empty
/// is `auto`): forward from its first entry after the explicit grid, and
/// backward from its last entry before it, as the specification and Chrome
/// size them (fixture `grid-auto-tracks.html`, `rows-before-explicit`).
fn initialize_grid_tracks(
	occupancy: &CellOccupancyMatrix,
	axis: AbsoluteAxis,
	template: &TrackList,
	repetitions: u16,
	auto_tracks: &[TrackSize],
	gap: Length,
	tracks: &mut Vec<GridTrack>,
) {
	let counts = occupancy.track_counts(axis);
	tracks.clear();
	tracks.reserve((counts.len() * 2) + 1);
	tracks.push(GridTrack::gutter(gap));

	/// `grid-auto-rows`/`-columns: auto`.
	const AUTO: &[TrackSize] = &[TrackSize { min: MinTrack::Auto, max: MaxTrack::Auto }];
	let auto_tracks = if auto_tracks.is_empty() {
		AUTO
	} else {
		auto_tracks
	};
	let push = |tracks: &mut Vec<GridTrack>, track: &TrackSize| {
		tracks.push(GridTrack::new(track.min, track.max));
		tracks.push(GridTrack::gutter(gap));
	};

	// The k-th track before the explicit grid (k = 1 next to it) takes entry
	// `n − 1 − (k − 1) mod n`.
	let n = auto_tracks.len();
	let before = usize::from(counts.negative_implicit);
	for k in (1..=before).rev() {
		push(tracks, &auto_tracks[n - 1 - (k - 1) % n]);
	}
	let mut collapsed = false;
	for (index, (track, fit)) in template
		.explicit(repetitions)
		.take(usize::from(counts.explicit))
		.enumerate()
	{
		push(tracks, track);
		if fit && occupancy.is_empty_track(axis, before + index) {
			let at = tracks.len() - 2;
			tracks[at].collapse();
			collapsed = true;
		}
	}
	for track in auto_tracks
		.iter()
		.cycle()
		.take(usize::from(counts.positive_implicit))
	{
		push(tracks, track);
	}

	if collapsed {
		collapse_gutters(tracks);
	}
	// Mark first and last grid lines as collapsed
	if let Some(first) = tracks.first_mut() {
		first.collapse();
	}
	if let Some(last) = tracks.last_mut() {
		last.collapse();
	}
}

/// Collapses the gutters beside collapsed tracks: the gutters of a run of
/// them between two tracks coincide in one, at the grid's edges in none
/// (<https://www.w3.org/TR/css-grid-1/#gutters>).
fn collapse_gutters(tracks: &mut [GridTrack]) {
	// Track k sits at index 2k + 1, the gutter before it at 2k. Walking back,
	// a gutter stays when the track before it stays and one stays after it.
	let mut open_after = false;
	for k in (1..tracks.len() / 2).rev() {
		open_after |= !tracks[2 * k + 1].is_collapsed;
		if tracks[2 * k - 1].is_collapsed || !open_after {
			tracks[2 * k].collapse();
		}
	}
}

/// The track vector indexes of the lines an absolutely positioned box's
/// placement names in one axis, `None` for `auto` sides and lines outside the
/// grid.
fn absolute_track_indexes(
	placement: Line<GridPlacement>,
	counts: TrackCounts,
) -> Line<Option<usize>> {
	Line::<Placement>::from_style(placement, counts.explicit)
		.resolve_absolutely_positioned_grid_tracks()
		.map(|line| line.and_then(|line| line.try_into_track_vec_index(counts)))
}

/// The static-position rectangle of an absolutely positioned child: the grid
/// area its placement names, from the edges of the tracks adjacent to its lines
/// (a start line resolves to the start of the track after it, an end line to
/// the end of the track before it, so content distribution around the area is
/// excluded), sides naming no line falling back to the container's border edges
/// inside its border.
#[expect(clippy::too_many_arguments, reason = "both axes' placements and tracks")]
fn static_position_grid_area(
	grid_row: Line<GridPlacement>,
	grid_column: Line<GridPlacement>,
	final_row_counts: TrackCounts,
	final_col_counts: TrackCounts,
	rows: &[GridTrack],
	columns: &[GridTrack],
	border: Rect<f32>,
	container_border_box: Size<f32>,
) -> Rect<f32> {
	/// A line (by track vector index) used as a start edge.
	fn line_as_start_edge(tracks: &[GridTrack], index: usize) -> f32 {
		tracks.get(index + 1).unwrap_or(&tracks[index]).offset
	}
	/// A line (by track vector index) used as an end edge.
	fn line_as_end_edge(tracks: &[GridTrack], index: usize) -> f32 {
		if index == 0 {
			tracks.get(1).unwrap_or(&tracks[0]).offset
		} else {
			tracks[index].offset
		}
	}

	let col_indexes = absolute_track_indexes(grid_column, final_col_counts);
	let row_indexes = absolute_track_indexes(grid_row, final_row_counts);

	Rect {
		top:    row_indexes
			.start
			.map_or(border.top, |index| line_as_start_edge(rows, index)),
		bottom: row_indexes
			.end
			.map_or(container_border_box.height - border.bottom, |index| {
				line_as_end_edge(rows, index)
			}),
		left:   col_indexes
			.start
			.map_or(border.left, |index| line_as_start_edge(columns, index)),
		right:  col_indexes
			.end
			.map_or(container_border_box.width - border.right, |index| {
				line_as_end_edge(columns, index)
			}),
	}
}

/// The containing block of an absolutely positioned child along one axis: the
/// edges of the tracks its `placement` names (lines outside the grid count as
/// `auto`, after a swapped pair of lines is normalized), `padding` edges for
/// `auto` sides, never inverted.
fn absolute_grid_axis(
	placement: Line<GridPlacement>,
	counts: TrackCounts,
	tracks: &[GridTrack],
	padding: Line<f32>,
) -> Line<f32> {
	let min_line = -(counts.negative_implicit as i16);
	let max_line = (counts.explicit + counts.positive_implicit) as i16;
	let lines = Line::<Placement>::from_style(placement, counts.explicit)
		.resolve_absolutely_positioned_grid_tracks()
		.map(|line| line.filter(|line| line.0 >= min_line && line.0 <= max_line))
		.map(|line| {
			line.and_then(|line| line.try_into_track_vec_index(counts).map(|index| index / 2))
		});

	// Track `i` sits at index `2i + 1` of the track vector; an axis without
	// tracks has a single grid line, its only gutter, positioned by content
	// alignment.
	let track_count = counts.len();
	let track_start = |index: usize| tracks[2 * index + 1].offset;
	let track_end = |index: usize| {
		let track = &tracks[2 * index + 1];
		track.offset + track.base_size
	};
	let empty_axis_line = (track_count == 0).then(|| tracks[0].offset);

	let start_position = lines
		.start
		.and_then(|line| {
			if line < track_count {
				Some(track_start(line))
			} else {
				track_count
					.checked_sub(1)
					.map(track_end)
					.or(empty_axis_line)
			}
		})
		.unwrap_or(padding.start);
	let end_position = lines
		.end
		.and_then(|line| {
			line
				.checked_sub(1)
				.filter(|&line| line < track_count)
				.map(track_end)
				.or_else(|| (track_count > 0).then(|| track_start(0)))
				.or(empty_axis_line)
		})
		.unwrap_or(padding.end);

	Line { start: start_position, end: f32::max(start_position, end_position) }
}
