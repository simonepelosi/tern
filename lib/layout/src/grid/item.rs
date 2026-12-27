//! A grid item while the grid is laid out: its styles, placement and cached
//! size contributions.

use std::ops::Range;

use super::types::{GridTrack, OriginZeroLine};
use crate::{
	FlowStyle,
	geometry::{AbstractAxis, Line, Point, Rect, Size},
	resolve::{MaybeMath, MaybeResolve, ResolveOrZero},
	style::{AlignItems, AvailableSpace, BoxSizing, Calc, Dimension, Length, LengthAuto, Overflow},
	tree::{LayoutTree, NodeId, SizingMode},
};

/// The known dimensions computed for an item for one grid area size.
#[derive(Clone, Copy, Debug)]
pub struct KnownDimensionsCacheEntry {
	/// The grid area size they were computed for.
	grid_area_size:   Size<Option<f32>>,
	/// The known dimensions.
	known_dimensions: Size<Option<f32>>,
}

/// An in-flow child of the grid container.
#[derive(Debug)]
#[expect(clippy::struct_excessive_bools, reason = "independent per-axis track facts")]
pub struct GridItem {
	/// The child.
	pub node: NodeId,

	/// Its row-start and row-end lines, set by placement.
	pub row:    Line<OriginZeroLine>,
	/// Its column-start and column-end lines, set by placement.
	pub column: Line<OriginZeroLine>,

	/// Whether it is compressible replaced content
	/// (<https://drafts.csswg.org/css-sizing-3/#min-content-zero>).
	pub is_compressible_replaced: bool,
	/// Whether it is replaced content, which `normal` alignment does not
	/// stretch.
	pub is_replaced:              bool,
	/// Its `overflow`.
	pub overflow:                 Point<Overflow>,
	/// Its `box-sizing`.
	pub box_sizing:               BoxSizing,
	/// Its `width`/`height`.
	pub size:                     Size<Dimension>,
	/// Its min sizes.
	pub min_size:                 Size<LengthAuto>,
	/// Its max sizes.
	pub max_size:                 Size<LengthAuto>,
	/// Its padding.
	pub padding:                  Rect<Length>,
	/// Its border widths.
	pub border:                   Rect<Length>,
	/// Its margins.
	pub margin:                   Rect<LengthAuto>,
	/// Its `align-self`, `auto` resolved to the container's `align-items`.
	pub align_self:               AlignItems,
	/// Its `justify-self`, `auto` resolved to the container's `justify-items`.
	pub justify_self:             AlignItems,
	/// Its first baseline from the top of its border box: from its intrinsic
	/// layout while resolving baseline alignment, then from its final layout.
	pub baseline:                 Option<f32>,
	/// The extra top margin baseline alignment gives it.
	pub baseline_shim:            f32,

	/// Its rows as indexes into the row track vector.
	pub row_indexes:    Line<u16>,
	/// Its columns as indexes into the column track vector.
	pub column_indexes: Line<u16>,

	/// Whether it spans a flexible row.
	pub crosses_flexible_row:     bool,
	/// Whether it spans a flexible column.
	pub crosses_flexible_column:  bool,
	/// Whether it spans an intrinsically sized row.
	pub crosses_intrinsic_row:    bool,
	/// Whether it spans an intrinsically sized column.
	pub crosses_intrinsic_column: bool,

	// Caches for intrinsic size computation, valid for one run of the track
	// sizing algorithm.
	/// The grid area size its contributions are measured in.
	pub grid_area_size_cache:           Option<Size<Option<f32>>>,
	/// The known dimensions its contributions are measured with, and the grid
	/// area size they are for. Cleared whenever `baseline_shim` changes.
	pub known_dimensions_cache:         Option<KnownDimensionsCacheEntry>,
	/// Its min-content contributions.
	pub min_content_contribution_cache: Size<Option<f32>>,
	/// Its minimum contributions.
	pub minimum_contribution_cache:     Size<Option<f32>>,
	/// Its max-content contributions.
	pub max_content_contribution_cache: Size<Option<f32>>,

	/// Its final y position, without relative offset, for the container's
	/// baseline.
	pub y_position: f32,
	/// Its final height, for the container's baseline.
	pub height:     f32,
}

impl GridItem {
	/// An unplaced item for child `node` of `style`, `auto` self-alignment
	/// resolved to the container's `align-items` and `justify-items`.
	pub(super) fn new(
		node: NodeId,
		style: FlowStyle<'_>,
		parent_align_items: AlignItems,
		parent_justify_items: AlignItems,
	) -> Self {
		const UNPLACED: Line<OriginZeroLine> =
			Line { start: OriginZeroLine(0), end: OriginZeroLine(0) };
		Self {
			node,
			row: UNPLACED,
			column: UNPLACED,
			is_compressible_replaced: style.is_compressible_replaced(),
			is_replaced: style.is_replaced(),
			overflow: style.overflow,
			box_sizing: style.box_sizing,
			size: style.size,
			min_size: style.min_size,
			max_size: style.max_size,
			padding: style.padding,
			border: style.border,
			margin: style.margin,
			align_self: style.align_self.unwrap_or(parent_align_items),
			justify_self: style.justify_self.unwrap_or(parent_justify_items),
			baseline: None,
			baseline_shim: 0.0,
			row_indexes: Line { start: 0, end: 0 },
			column_indexes: Line { start: 0, end: 0 },
			crosses_flexible_row: false,
			crosses_flexible_column: false,
			crosses_intrinsic_row: false,
			crosses_intrinsic_column: false,
			grid_area_size_cache: None,
			known_dimensions_cache: None,
			min_content_contribution_cache: Size::NONE,
			minimum_contribution_cache: Size::NONE,
			max_content_contribution_cache: Size::NONE,
			y_position: 0.0,
			height: 0.0,
		}
	}

	/// Whether either block-axis margin is `auto`.
	const fn has_auto_block_margin(&self) -> bool {
		self.margin.top.is_auto() || self.margin.bottom.is_auto()
	}

	/// Whether its height depends on its rows' size, a cycle with baseline
	/// alignment (which sizes rows): such items align by their fallback
	/// alignment instead (<https://www.w3.org/TR/css-grid-1/#row-align>).
	const fn has_cyclic_block_size_dependency(&self) -> bool {
		self.size.height.uses_percentage()
			&& (self.crosses_intrinsic_row || self.crosses_flexible_row)
	}

	/// Whether it takes part in baseline alignment: `align-self: baseline`, no
	/// `auto` block-axis margin (<https://www.w3.org/TR/css-align-3/#baseline-align-self>) and no
	/// cyclic height.
	pub(super) fn participates_in_baseline_alignment(&self) -> bool {
		self.align_self == AlignItems::Baseline
			&& !self.has_auto_block_margin()
			&& !self.has_cyclic_block_size_dependency()
	}

	/// Its lines in `axis`.
	pub(super) const fn placement(&self, axis: AbstractAxis) -> Line<OriginZeroLine> {
		match axis {
			AbstractAxis::Block => self.row,
			AbstractAxis::Inline => self.column,
		}
	}

	/// Its lines in `axis` as track vector indexes.
	pub(super) const fn placement_indexes(&self, axis: AbstractAxis) -> Line<u16> {
		match axis {
			AbstractAxis::Block => self.row_indexes,
			AbstractAxis::Inline => self.column_indexes,
		}
	}

	/// The track vector range of the tracks and inner gutters it spans in
	/// `axis`, without its bounding lines.
	pub(super) const fn track_range_excluding_lines(&self, axis: AbstractAxis) -> Range<usize> {
		let indexes = self.placement_indexes(axis);
		(indexes.start as usize + 1)..(indexes.end as usize)
	}

	/// Whether a track it spans in `axis` satisfies `predicate`.
	pub(super) fn spans_track_matching(
		&self,
		axis: AbstractAxis,
		axis_tracks: &[GridTrack],
		predicate: impl Fn(&GridTrack) -> bool,
	) -> bool {
		axis_tracks[self.track_range_excluding_lines(axis)]
			.iter()
			.any(predicate)
	}

	/// The number of tracks it spans in `axis`.
	pub(super) fn span(&self, axis: AbstractAxis) -> u16 {
		self.placement(axis).span()
	}

	/// Whether it spans a flexible track in `axis`.
	pub(super) const fn crosses_flexible_track(&self, axis: AbstractAxis) -> bool {
		match axis {
			AbstractAxis::Inline => self.crosses_flexible_column,
			AbstractAxis::Block => self.crosses_flexible_row,
		}
	}

	/// Whether it spans an intrinsically sized track in `axis`.
	pub(super) const fn crosses_intrinsic_track(&self, axis: AbstractAxis) -> bool {
		match axis {
			AbstractAxis::Inline => self.crosses_intrinsic_column,
			AbstractAxis::Block => self.crosses_intrinsic_row,
		}
	}

	/// The sum of the fixed max track sizing functions of the tracks it spans in
	/// `axis`, when they all are: the limit of its limited min-/max-content
	/// contributions.
	pub(super) fn spanned_track_limit(
		&self,
		axis: AbstractAxis,
		axis_tracks: &[GridTrack],
		axis_parent_size: Option<f32>,
		calc: &dyn Fn(Calc, f32) -> f32,
	) -> Option<f32> {
		let spanned_tracks = &axis_tracks[self.track_range_excluding_lines(axis)];
		let tracks_all_fixed = spanned_tracks.iter().all(|track| {
			track
				.max_track_sizing_function
				.definite_value(axis_parent_size, calc)
				.is_some()
		});
		if tracks_all_fixed {
			let limit: f32 = spanned_tracks
				.iter()
				.filter_map(|track| {
					track
						.max_track_sizing_function
						.definite_value(axis_parent_size, calc)
				})
				.sum();
			Some(limit)
		} else {
			None
		}
	}

	/// The known dimensions for `grid_area_size`, from the cache or computed.
	fn known_dimensions_cached(
		&mut self,
		tree: &impl LayoutTree,
		grid_area_size: Size<Option<f32>>,
	) -> Size<Option<f32>> {
		if let Some(entry) = self.known_dimensions_cache
			&& entry.grid_area_size == grid_area_size
		{
			return entry.known_dimensions;
		}
		let known_dimensions = self.known_dimensions(tree, grid_area_size);
		self.known_dimensions_cache =
			Some(KnownDimensionsCacheEntry { grid_area_size, known_dimensions });
		known_dimensions
	}

	/// Whether `alignment` stretches it: `stretch`, or `normal` unless it is
	/// replaced.
	const fn is_stretch_aligned(&self, alignment: AlignItems) -> bool {
		match alignment {
			AlignItems::Stretch => true,
			AlignItems::Normal => !self.is_replaced,
			_ => false,
		}
	}

	/// The known dimensions its size contributions are measured with: its
	/// definite sizes, or the grid area when stretch alignment fills it (so
	/// percentages further down resolve), clamped by its min and max sizes.
	fn known_dimensions(
		&self,
		tree: &impl LayoutTree,
		grid_area_size: Size<Option<f32>>,
	) -> Size<Option<f32>> {
		let margins = self.margins_axis_sums_with_baseline_shims(grid_area_size.width, tree);

		// CSS resolves percentage padding and border against the inline size of
		// the containing block. For a grid item under intrinsic
		// measurement, that inline-size basis is the grid area's width when
		// it is definite. Spec:
		// https://www.w3.org/TR/css-grid-1/#item-margins
		// https://www.w3.org/TR/CSS22/box.html#padding-properties
		let padding = self
			.padding
			.resolve_or_zero(grid_area_size.width, |c, b| tree.calc(c, b));
		let border = self
			.border
			.resolve_or_zero(grid_area_size.width, |c, b| tree.calc(c, b));
		let padding_border_size = (padding + border).sum_axes();
		let box_sizing_adjustment = if self.box_sizing == BoxSizing::ContentBox {
			padding_border_size
		} else {
			Size::ZERO
		};
		let inherent_size = self
			.size
			.maybe_resolve(grid_area_size, |c, b| tree.calc(c, b))
			.maybe_add(box_sizing_adjustment);
		let min_size = self
			.min_size
			.maybe_resolve(grid_area_size, |c, b| tree.calc(c, b))
			.maybe_add(box_sizing_adjustment)
			// The size of the item is floored by its padding and border
			.or(padding_border_size.map(Some))
			.maybe_max(padding_border_size);
		let max_size = self
			.max_size
			.maybe_resolve(grid_area_size, |c, b| tree.calc(c, b))
			.maybe_add(box_sizing_adjustment);

		let grid_area_minus_item_margins_size =
			grid_area_size.maybe_sub(margins).maybe_max(Size::ZERO);

		// A size that is a sizing keyword is not auto, so it does not stretch: it
		// resolves during content measurement. Otherwise the item stretches
		// when its alignment is `stretch` or `normal` (regardless of a
		// preferred size, unlike the final alignment in
		// `align_and_position_item`; replaced items do not stretch for `normal`)
		// and it has no `auto` margin in the axis.
		let width = inherent_size.width.or_else(|| {
			if self.size.width.is_sizing_keyword() {
				return None;
			}
			if !self.margin.left.is_auto()
				&& !self.margin.right.is_auto()
				&& self.is_stretch_aligned(self.justify_self)
			{
				return grid_area_minus_item_margins_size.width;
			}
			None
		});

		let height = inherent_size.height.or_else(|| {
			if self.size.height.is_sizing_keyword() {
				return None;
			}
			if !self.margin.top.is_auto()
				&& !self.margin.bottom.is_auto()
				&& self.is_stretch_aligned(self.align_self)
			{
				return grid_area_minus_item_margins_size.height;
			}
			None
		});

		// Clamp size by min and max width/height
		Size { width, height }.maybe_clamp(min_size, max_size)
	}

	/// The size of its grid area in `axis` when every spanned track is fixed
	/// (else `None`: the area is still indefinite there, so percentages stay
	/// unresolved), and in the other axis an estimate from
	/// `get_track_size_estimate`, content alignment gutters included (<https://www.w3.org/TR/css-grid-1/#algo-overview>).
	#[expect(clippy::float_cmp, reason = "a fixed track has equal min and max")]
	pub(super) fn grid_area_size(
		&self,
		axis: AbstractAxis,
		axis_tracks: &[GridTrack],
		other_axis_tracks: &[GridTrack],
		available_space: Size<Option<f32>>,
		get_track_size_estimate: impl Fn(&GridTrack, Option<f32>) -> Option<f32>,
		calc: &impl Fn(Calc, f32) -> f32,
	) -> Size<Option<f32>> {
		let mut size = Size::NONE;
		size.set(
			axis,
			axis_tracks[self.track_range_excluding_lines(axis)]
				.iter()
				.map(|track| {
					let min_size = track
						.min_track_sizing_function
						.definite_value(available_space.get(axis), calc)?;
					let max_size = track
						.max_track_sizing_function
						.definite_value(available_space.get(axis), calc)?;

					if min_size == max_size {
						Some(track.base_size)
					} else {
						None
					}
				})
				.sum::<Option<f32>>(),
		);

		size.set(
			axis.other(),
			other_axis_tracks[self.track_range_excluding_lines(axis.other())]
				.iter()
				.map(|track| {
					get_track_size_estimate(track, available_space.get(axis.other()))
						.map(|size| size + track.content_alignment_adjustment)
				})
				.sum::<Option<f32>>(),
		);

		size
	}

	/// [`Self::grid_area_size`] from the cache or computed.
	pub(super) fn grid_area_size_cached(
		&mut self,
		axis: AbstractAxis,
		axis_tracks: &[GridTrack],
		other_axis_tracks: &[GridTrack],
		available_space: Size<Option<f32>>,
		get_track_size_estimate: impl Fn(&GridTrack, Option<f32>) -> Option<f32>,
		calc: &impl Fn(Calc, f32) -> f32,
	) -> Size<Option<f32>> {
		if let Some(grid_area_size) = self.grid_area_size_cache {
			return grid_area_size;
		}
		let grid_area_size = self.grid_area_size(
			axis,
			axis_tracks,
			other_axis_tracks,
			available_space,
			get_track_size_estimate,
			calc,
		);
		self.grid_area_size_cache = Some(grid_area_size);
		grid_area_size
	}

	/// The sums of its margins per axis for size contributions, the baseline
	/// shim included. Horizontal percentage margins resolve to zero (against
	/// an unknown container size they would be cyclic); vertical ones against
	/// `inner_node_width`.
	pub(super) fn margins_axis_sums_with_baseline_shims(
		&self,
		inner_node_width: Option<f32>,
		tree: &impl LayoutTree,
	) -> Size<f32> {
		Rect {
			left:   self
				.margin
				.left
				.resolve_or_zero(Some(0.0), |c, b| tree.calc(c, b)),
			right:  self
				.margin
				.right
				.resolve_or_zero(Some(0.0), |c, b| tree.calc(c, b)),
			top:    self
				.margin
				.top
				.resolve_or_zero(inner_node_width, |c, b| tree.calc(c, b))
				+ self.baseline_shim,
			bottom: self
				.margin
				.bottom
				.resolve_or_zero(inner_node_width, |c, b| tree.calc(c, b)),
		}
		.sum_axes()
	}

	/// Its min-content contribution in `axis` (border box): measured with the
	/// grid area as its containing block (<https://www.w3.org/TR/css-grid-1/#grid-item-sizing>).
	pub(super) fn min_content_contribution(
		&mut self,
		axis: AbstractAxis,
		tree: &mut impl LayoutTree,
		grid_area_size: Size<Option<f32>>,
		available_space: Size<Option<f32>>,
	) -> f32 {
		let known_dimensions = self.known_dimensions_cached(&*tree, grid_area_size);
		// If the item's size in the axis being measured is already known then
		// that size is its contribution, and we can avoid calling into the
		// child entirely.
		if let Some(size) = known_dimensions.get(axis) {
			return size;
		}
		let available_space = self.keyword_adjusted_available_space(
			self
				.available_space_minus_margins(grid_area_size, available_space, &*tree)
				.map(|opt| opt.map_or(AvailableSpace::MinContent, AvailableSpace::Definite)),
		);
		tree.measure_child_size(
			self.node,
			known_dimensions,
			grid_area_size,
			available_space,
			SizingMode::InherentSize,
			axis.as_abs_naive(),
			Line::FALSE,
		)
	}

	/// [`Self::min_content_contribution`] from the cache or computed.
	pub(super) fn min_content_contribution_cached(
		&mut self,
		axis: AbstractAxis,
		tree: &mut impl LayoutTree,
		grid_area_size: Size<Option<f32>>,
		available_space: Size<Option<f32>>,
	) -> f32 {
		if let Some(size) = self.min_content_contribution_cache.get(axis) {
			return size;
		}
		let size = self.min_content_contribution(axis, tree, grid_area_size, available_space);
		self.min_content_contribution_cache.set(axis, Some(size));
		size
	}

	/// Its max-content contribution in `axis` (border box), measured as the
	/// min-content one.
	fn max_content_contribution(
		&mut self,
		axis: AbstractAxis,
		tree: &mut impl LayoutTree,
		grid_area_size: Size<Option<f32>>,
		available_space: Size<Option<f32>>,
	) -> f32 {
		let known_dimensions = self.known_dimensions_cached(&*tree, grid_area_size);
		// If the item's size in the axis being measured is already known then
		// that size is its contribution, and we can avoid calling into the
		// child entirely.
		if let Some(size) = known_dimensions.get(axis) {
			return size;
		}
		let available_space = self.keyword_adjusted_available_space(
			self
				.available_space_minus_margins(grid_area_size, available_space, &*tree)
				.map(|opt| opt.map_or(AvailableSpace::MaxContent, AvailableSpace::Definite)),
		);
		tree.measure_child_size(
			self.node,
			known_dimensions,
			grid_area_size,
			available_space,
			SizingMode::InherentSize,
			axis.as_abs_naive(),
			Line::FALSE,
		)
	}

	/// [`Self::max_content_contribution`] from the cache or computed.
	pub(super) fn max_content_contribution_cached(
		&mut self,
		axis: AbstractAxis,
		tree: &mut impl LayoutTree,
		grid_area_size: Size<Option<f32>>,
		available_space: Size<Option<f32>>,
	) -> f32 {
		if let Some(size) = self.max_content_contribution_cache.get(axis) {
			return size;
		}
		let size = self.max_content_contribution(axis, tree, grid_area_size, available_space);
		self.max_content_contribution_cache.set(axis, Some(size));
		size
	}

	/// The definite space available to its margin box, less its margins (and
	/// baseline shim): the space passed to it. Margins resolve against the
	/// grid area's width, `auto` as zero.
	fn available_space_minus_margins(
		&self,
		grid_area_size: Size<Option<f32>>,
		available_space: Size<Option<f32>>,
		tree: &impl LayoutTree,
	) -> Size<Option<f32>> {
		if available_space.width.is_none() && available_space.height.is_none() {
			return available_space;
		}
		let margin: Rect<f32> = self
			.margin
			.resolve_or_zero(grid_area_size.width, |c, b| tree.calc(c, b));
		Size {
			width:  available_space
				.width
				.map(|width| (width - margin.horizontal_axis_sum()).max(0.0)),
			height: available_space
				.height
				.map(|height| (height - margin.vertical_axis_sum() - self.baseline_shim).max(0.0)),
		}
	}

	/// `available_space` with each axis whose size is `min-content` or
	/// `max-content` measured under that constraint instead.
	fn keyword_adjusted_available_space(
		&self,
		available_space: Size<AvailableSpace>,
	) -> Size<AvailableSpace> {
		let mut adjusted = available_space;
		for axis in [AbstractAxis::Inline, AbstractAxis::Block] {
			if let Some(constraint) = self.size.get(axis).sizing_keyword() {
				adjusted.set(axis, constraint);
			}
		}
		adjusted
	}

	/// Its minimum contribution in `axis`, the smallest outer size it can have
	/// (<https://www.w3.org/TR/css-grid-1/#min-size-auto>):
	/// - a definite preferred size, clamped by its min and max sizes;
	/// - for a `min-content`/`max-content` preferred size, its min-content
	///   contribution;
	/// - else its definite min size;
	/// - else its automatic minimum size: zero for a scroll container, its
	///   content-based minimum when it spans an `auto`-minimum track (and no
	///   flexible track if it spans several), zero otherwise.
	pub(super) fn minimum_contribution(
		&mut self,
		tree: &mut impl LayoutTree,
		axis: AbstractAxis,
		axis_tracks: &[GridTrack],
		grid_area_size: Size<Option<f32>>,
		inner_node_size: Size<Option<f32>>,
	) -> f32 {
		let padding = self
			.padding
			.resolve_or_zero(grid_area_size.width, |c, b| tree.calc(c, b));
		let border = self
			.border
			.resolve_or_zero(grid_area_size.width, |c, b| tree.calc(c, b));
		let padding_border_size = (padding + border).sum_axes();
		let box_sizing_adjustment = if self.box_sizing == BoxSizing::ContentBox {
			padding_border_size
		} else {
			Size::ZERO
		};
		let preferred_size = self
			.size
			.maybe_resolve(grid_area_size, |c, b| tree.calc(c, b))
			.maybe_add(box_sizing_adjustment)
			.get(axis);
		if let Some(size) = preferred_size {
			// A definite preferred size is clamped by the minimum and maximum
			// sizes. For a replaced element (but not a form control), an
			// indefinite percentage maximum size is resolved against
			// zero. The spec also applies this to form controls (https://drafts.csswg.org/css-sizing-3/#min-content-zero) but no browser does
			// (https://github.com/w3c/csswg-drafts/issues/6348).
			let min_size = self.min_size.get(axis);
			let max_size = self.max_size.get(axis);
			if min_size.is_auto() && max_size.is_auto() {
				return size;
			}
			let basis = grid_area_size.get(axis);
			let max_size_basis = if self.is_replaced {
				basis.or(Some(0.0))
			} else {
				basis
			};
			let adjustment = box_sizing_adjustment.get(axis);
			let min_size = min_size.maybe_resolve(basis, |c, b| tree.calc(c, b));
			let max_size = max_size.maybe_resolve(max_size_basis, |c, b| tree.calc(c, b));
			return size.maybe_clamp(min_size.maybe_add(adjustment), max_size.maybe_add(adjustment));
		}

		// A preferred size that is a sizing keyword does not behave as auto, so
		// the minimum contribution is the min-content contribution.
		if self.size.get(axis).is_sizing_keyword() {
			return self.min_content_contribution_cached(axis, tree, grid_area_size, grid_area_size);
		}

		let min_size = self
			.min_size
			.maybe_resolve(grid_area_size.map(|size| Some(size.unwrap_or(0.0))), |c, b| {
				tree.calc(c, b)
			})
			.maybe_add(box_sizing_adjustment)
			.get(axis);
		if let Some(min_size) = min_size {
			return min_size;
		}
		if let Some(min_size) = self.overflow.get(axis).maybe_into_automatic_min_size() {
			return min_size;
		}

		// Automatic minimum size. See https://www.w3.org/TR/css-grid-1/#min-size-auto

		// To provide a more reasonable default minimum size for grid items, the
		// used value of its automatic minimum size in a given axis is the
		// content-based minimum size if all of the following are true:
		let item_axis_tracks = &axis_tracks[self.track_range_excluding_lines(axis)];

		// it is not a scroll container (handled above)

		// it spans at least one track in that axis whose min track sizing
		// function is auto
		let spans_auto_min_track = item_axis_tracks.iter().any(|track| {
			track
				.min_track_sizing_function
				.behaves_as_auto(inner_node_size.get(axis))
		});

		// if it spans more than one track in that axis, none of those tracks are
		// flexible
		let only_span_one_track = item_axis_tracks.len() == 1;
		let use_content_based_minimum = spans_auto_min_track
			&& (only_span_one_track
				|| !item_axis_tracks
					.iter()
					.any(|track| track.max_track_sizing_function.is_fr()));

		// Otherwise, the automatic minimum size is zero, as usual.
		if !use_content_based_minimum {
			return 0.0;
		}

		let mut minimum_contribution =
			self.min_content_contribution_cached(axis, tree, grid_area_size, grid_area_size);

		// If the item is a compressible replaced element, and has a definite
		// preferred size or maximum size in the relevant axis, the size
		// suggestion is capped by those sizes; for this purpose, any
		// indefinite percentages in these sizes are resolved against zero
		// (and considered definite).
		if self.is_compressible_replaced {
			let size = self
				.size
				.get(axis)
				.maybe_resolve(Some(0.0), |c, b| tree.calc(c, b));
			let max_size = self
				.max_size
				.get(axis)
				.maybe_resolve(Some(0.0), |c, b| tree.calc(c, b));
			minimum_contribution = minimum_contribution.maybe_min(size).maybe_min(max_size);
		}

		// The content-based minimum size is additionally clamped by the sum of
		// any fixed max track sizing functions of the tracks the item
		// spans. Note that this clamp does not apply to explicitly
		// specified preferred or minimum sizes. The clamp is a stretch fit
		// into the limit, so it does not shrink the item below its padding +
		// border.
		let limit =
			self.spanned_track_limit(axis, axis_tracks, inner_node_size.get(axis), &|c, b| {
				tree.calc(c, b)
			});
		minimum_contribution.maybe_min(limit.map(|limit| limit.max(padding_border_size.get(axis))))
	}

	/// [`Self::minimum_contribution`] from the cache or computed.
	pub(super) fn minimum_contribution_cached(
		&mut self,
		tree: &mut impl LayoutTree,
		axis: AbstractAxis,
		axis_tracks: &[GridTrack],
		grid_area_size: Size<Option<f32>>,
		inner_node_size: Size<Option<f32>>,
	) -> f32 {
		if let Some(size) = self.minimum_contribution_cache.get(axis) {
			return size;
		}
		let size =
			self.minimum_contribution(tree, axis, axis_tracks, grid_area_size, inner_node_size);
		self.minimum_contribution_cache.set(axis, Some(size));
		size
	}
}
