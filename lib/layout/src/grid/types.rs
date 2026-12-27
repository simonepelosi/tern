//! The grid's coordinates, item placements, track counts and tracks.
//!
//! Grid lines are numbered two ways: CSS line numbers (`grid-row: 1 / -1`,
//! 1-based from the explicit grid's start, negative from its end, never 0) and
//! [`OriginZeroLine`]s (0 at the explicit grid's start, counting up to the end
//! and down into leading implicit tracks). Tracks are indexed into each axis'
//! track vector, which interleaves gutters and tracks: index 0 is the
//! first grid line (a gutter), index 1 the first track, and so on, so it holds
//! `2n + 1` entries.

use std::{
	cmp::{max, min},
	ops::{Add, Range, Sub},
};

use crate::{
	geometry::Line,
	style::{Calc, GridPlacement, Length, MaxTrack, MinTrack},
};

/// The most tracks either side of the explicit grid's start line, and the
/// longest span: larger grids are clamped (<https://www.w3.org/TR/css-grid-1/#overlarge-grids>).
pub(super) const MAX_GRID_TRACKS: u16 = 10_000;

/// The lowest grid line, in origin-zero coordinates.
pub(super) const MIN_OZ_LINE: i16 = -(MAX_GRID_TRACKS as i16);

/// The highest grid line, in origin-zero coordinates.
pub(super) const MAX_OZ_LINE: i16 = MAX_GRID_TRACKS as i16;

/// A grid line in origin-zero coordinates: 0 at the start of the explicit grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OriginZeroLine(pub i16);

impl Add<u16> for OriginZeroLine {
	type Output = Self;

	#[inline]
	fn add(self, rhs: u16) -> Self {
		Self(self.0 + rhs as i16)
	}
}

impl Sub<u16> for OriginZeroLine {
	type Output = Self;

	#[inline]
	fn sub(self, rhs: u16) -> Self {
		Self(self.0 - rhs as i16)
	}
}

impl OriginZeroLine {
	/// The line, clamped into the limited grid `[MIN_OZ_LINE, MAX_OZ_LINE]`.
	#[inline]
	fn clamped(line: i32) -> Self {
		Self(line.clamp(i32::from(MIN_OZ_LINE), i32::from(MAX_OZ_LINE)) as i16)
	}

	/// The origin-zero line of CSS line number `line` (non-zero) in a grid of
	/// `explicit_track_count` explicit tracks, clamped into the limited grid.
	#[inline]
	fn from_css_line(line: i16, explicit_track_count: u16) -> Self {
		let explicit_line_count = i32::from(explicit_track_count) + 1;
		let line = i32::from(line);
		Self::clamped(if line > 0 {
			line - 1
		} else {
			line + explicit_line_count
		})
	}

	/// The index of this line in a track vector of `counts`. Panics when the
	/// line lies outside the grid (in-flow items always lie inside it).
	#[inline]
	pub(super) const fn into_track_vec_index(self, counts: TrackCounts) -> usize {
		self
			.try_into_track_vec_index(counts)
			.expect("an in-flow item's grid line lies inside the grid")
	}

	/// The index of this line in a track vector of `counts`, or `None` when the
	/// line lies outside the grid: an absolutely positioned box's line that
	/// does not exist counts as `auto` instead of creating implicit tracks.
	#[inline]
	pub(super) const fn try_into_track_vec_index(self, counts: TrackCounts) -> Option<usize> {
		if self.0 < -(counts.negative_implicit as i16) {
			return None;
		}
		if self.0 > (counts.explicit + counts.positive_implicit) as i16 {
			return None;
		}
		Some(2 * ((self.0 + counts.negative_implicit as i16) as usize))
	}

	/// The fewest leading implicit tracks a grid needs for an item to start at
	/// this line.
	#[inline]
	pub(super) const fn implied_negative_implicit_tracks(self) -> u16 {
		if self.0 < 0 { self.0.unsigned_abs() } else { 0 }
	}

	/// The fewest trailing implicit tracks a grid of `explicit_track_count`
	/// explicit tracks needs for an item to end at this line.
	#[inline]
	pub(super) const fn implied_positive_implicit_tracks(self, explicit_track_count: u16) -> u16 {
		if self.0 > explicit_track_count as i16 {
			self.0 as u16 - explicit_track_count
		} else {
			0
		}
	}
}

impl Line<OriginZeroLine> {
	/// The number of tracks between the start and end lines.
	#[inline]
	pub(super) fn span(self) -> u16 {
		max(self.end.0 - self.start.0, 0) as u16
	}
}

/// One end of a grid item's placement in origin-zero coordinates (line 0 is
/// `auto`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
	/// Placed by the auto-placement algorithm.
	Auto,
	/// A grid line.
	Line(OriginZeroLine),
	/// A span of tracks (1 to [`MAX_GRID_TRACKS`]).
	Span(u16),
}

impl Placement {
	/// `placement` in a grid of `explicit_track_count` explicit tracks: line 0
	/// is invalid and counts as `auto`, spans are clamped to
	/// `1..=MAX_GRID_TRACKS`.
	#[inline]
	fn from_style(placement: GridPlacement, explicit_track_count: u16) -> Self {
		match placement {
			GridPlacement::Auto | GridPlacement::Line(0) => Self::Auto,
			GridPlacement::Span(span) => Self::Span(span.clamp(1, MAX_GRID_TRACKS)),
			GridPlacement::Line(line) => {
				Self::Line(OriginZeroLine::from_css_line(line, explicit_track_count))
			},
		}
	}
}

impl Line<Placement> {
	/// `grid-row` or `grid-column` in a grid of `explicit_track_count` explicit
	/// tracks.
	#[inline]
	pub(super) fn from_style(placement: Line<GridPlacement>, explicit_track_count: u16) -> Self {
		placement.map(|end| Placement::from_style(end, explicit_track_count))
	}

	/// Whether either end is a line, which fixes the item's position in this
	/// axis.
	#[inline]
	pub(super) const fn is_definite(self) -> bool {
		matches!((self.start, self.end), (Placement::Line(_), _) | (_, Placement::Line(_)))
	}

	/// The span of an indefinite placement (not two lines): the first span, else
	/// 1.
	///
	/// # Panics
	///
	/// On a placement of two lines.
	#[inline]
	pub(super) fn indefinite_span(self) -> u16 {
		match (self.start, self.end) {
			(Placement::Line(_), Placement::Auto)
			| (Placement::Auto, Placement::Line(_) | Placement::Auto) => 1,
			(Placement::Line(_) | Placement::Auto, Placement::Span(span))
			| (Placement::Span(span), Placement::Line(_) | Placement::Auto | Placement::Span(_)) => span,
			(Placement::Line(_), Placement::Line(_)) => {
				unreachable!("indefinite_span of a definite placement")
			},
		}
	}

	/// The lines of a definite placement, resolving its other end from the line
	/// it has (<https://www.w3.org/TR/css-grid-1/#grid-placement-errors>: swapped lines are swapped
	/// back, equal ones span one track).
	#[inline]
	pub(super) fn resolve_definite_grid_lines(self) -> Line<OriginZeroLine> {
		match (self.start, self.end) {
			(Placement::Line(line1), Placement::Line(line2)) => {
				if line1 == line2 {
					Line { start: line1, end: line1 + 1 }
				} else {
					Line { start: min(line1, line2), end: max(line1, line2) }
				}
			},
			(Placement::Line(line), Placement::Span(span)) => Line { start: line, end: line + span },
			(Placement::Line(line), Placement::Auto) => Line { start: line, end: line + 1 },
			(Placement::Span(span), Placement::Line(line)) => Line { start: line - span, end: line },
			(Placement::Auto, Placement::Line(line)) => Line { start: line - 1, end: line },
			_ => unreachable!("resolve_definite_grid_lines of an indefinite placement"),
		}
	}

	/// The lines of an absolutely positioned box's placement: lines stay lines,
	/// a span against a line resolves from it, and everything else is `None`
	/// (the area's edge falls back to the container's padding edge).
	#[inline]
	pub(super) fn resolve_absolutely_positioned_grid_tracks(self) -> Line<Option<OriginZeroLine>> {
		match (self.start, self.end) {
			(Placement::Line(track1), Placement::Line(track2)) => {
				if track1 == track2 {
					Line { start: Some(track1), end: Some(track1 + 1) }
				} else {
					Line { start: Some(min(track1, track2)), end: Some(max(track1, track2)) }
				}
			},
			(Placement::Line(track), Placement::Span(span)) => {
				Line { start: Some(track), end: Some(track + span) }
			},
			(Placement::Line(track), Placement::Auto) => Line { start: Some(track), end: None },
			(Placement::Span(span), Placement::Line(track)) => {
				Line { start: Some(track - span), end: Some(track) }
			},
			(Placement::Auto, Placement::Line(track)) => Line { start: None, end: Some(track) },
			_ => Line { start: None, end: None },
		}
	}
}

/// The number of tracks in one axis: leading implicit, explicit and trailing
/// implicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) struct TrackCounts {
	/// Implicit tracks before the explicit grid.
	pub negative_implicit: u16,
	/// Explicit tracks.
	pub explicit:          u16,
	/// Implicit tracks after the explicit grid.
	pub positive_implicit: u16,
}

impl TrackCounts {
	/// All tracks in the axis.
	#[inline]
	pub(super) const fn len(self) -> usize {
		(self.negative_implicit + self.explicit + self.positive_implicit) as usize
	}

	/// The first line of the implicit grid.
	#[inline]
	pub(super) const fn implicit_start_line(self) -> OriginZeroLine {
		OriginZeroLine(-(self.negative_implicit as i16))
	}

	/// The last line of the implicit grid.
	#[inline]
	pub(super) const fn implicit_end_line(self) -> OriginZeroLine {
		OriginZeroLine((self.explicit + self.positive_implicit) as i16)
	}

	/// The cell-occupancy index of the track that follows `line`.
	#[inline]
	pub(super) const fn oz_line_to_next_track(self, line: OriginZeroLine) -> i16 {
		line.0 + (self.negative_implicit as i16)
	}

	/// The cell-occupancy indexes of the tracks between two lines (end
	/// exclusive).
	#[inline]
	pub(super) const fn oz_line_range_to_track_range(
		self,
		input: Line<OriginZeroLine>,
	) -> Range<i16> {
		self.oz_line_to_next_track(input.start)..self.oz_line_to_next_track(input.end)
	}

	/// The line before the track at cell-occupancy index `index`.
	#[inline]
	pub(super) const fn track_to_prev_oz_line(self, index: u16) -> OriginZeroLine {
		OriginZeroLine((index as i16) - (self.negative_implicit as i16))
	}
}

impl From<Length> for MinTrack {
	#[inline]
	fn from(length: Length) -> Self {
		match length {
			Length::Px(px) => Self::Px(px),
			Length::Percent(percent) => Self::Percent(percent),
			Length::Calc(calc) => Self::Calc(calc),
		}
	}
}

impl From<Length> for MaxTrack {
	#[inline]
	fn from(length: Length) -> Self {
		match length {
			Length::Px(px) => Self::Px(px),
			Length::Percent(percent) => Self::Percent(percent),
			Length::Calc(calc) => Self::Calc(calc),
		}
	}
}

impl MinTrack {
	/// The size of a fixed sizing function, percentages and `calc()` against
	/// `basis`; `None` for an unknown basis and intrinsic functions.
	#[inline]
	pub(super) fn definite_value(
		self,
		basis: Option<f32>,
		calc: impl Fn(Calc, f32) -> f32,
	) -> Option<f32> {
		match self {
			Self::Px(px) => Some(px),
			Self::Percent(percent) => basis.map(|size| percent * size),
			Self::Calc(c) => basis.map(|size| calc(c, size)),
			Self::Auto | Self::MinContent | Self::MaxContent => None,
		}
	}

	/// Whether the function is intrinsic (`auto`, `min-content`, `max-content`).
	#[inline]
	pub(super) const fn is_intrinsic(self) -> bool {
		matches!(self, Self::Auto | Self::MinContent | Self::MaxContent)
	}

	/// Whether the function is `min-content` or `max-content`.
	#[inline]
	pub(super) const fn is_min_or_max_content(self) -> bool {
		matches!(self, Self::MinContent | Self::MaxContent)
	}

	/// Whether the function is `auto`, or a percentage of an unknown `basis`
	/// (which sizes like `auto`).
	#[inline]
	pub(super) const fn behaves_as_auto(self, basis: Option<f32>) -> bool {
		matches!(self, Self::Auto) || (basis.is_none() && self.uses_percentage())
	}

	/// Whether the function depends on the container's size.
	#[inline]
	pub(super) const fn uses_percentage(self) -> bool {
		matches!(self, Self::Percent(_) | Self::Calc(_))
	}
}

impl MaxTrack {
	/// The size of a fixed sizing function, percentages and `calc()` against
	/// `basis`; `None` for an unknown basis, intrinsic and flexible
	/// functions.
	#[inline]
	pub(super) fn definite_value(
		self,
		basis: Option<f32>,
		calc: impl Fn(Calc, f32) -> f32,
	) -> Option<f32> {
		match self {
			Self::Px(px) => Some(px),
			Self::Percent(percent) => basis.map(|size| percent * size),
			Self::Calc(c) => basis.map(|size| calc(c, size)),
			Self::Auto | Self::MinContent | Self::MaxContent | Self::Fr(_) | Self::FitContent(_) => {
				None
			},
		}
	}

	/// Whether [`Self::definite_value`] resolves against `basis`.
	#[inline]
	pub(super) const fn has_definite_value(self, basis: Option<f32>) -> bool {
		match self {
			Self::Px(_) => true,
			Self::Percent(_) | Self::Calc(_) => basis.is_some(),
			Self::Auto | Self::MinContent | Self::MaxContent | Self::Fr(_) | Self::FitContent(_) => {
				false
			},
		}
	}

	/// Whether the function is intrinsic (`auto`, `min-content`, `max-content`,
	/// `fit-content()`).
	#[inline]
	pub(super) const fn is_intrinsic(self) -> bool {
		matches!(self, Self::Auto | Self::MinContent | Self::MaxContent | Self::FitContent(_))
	}

	/// Whether the function sizes like `max-content`: `auto`, `max-content` and
	/// `fit-content()`, whose growth is then capped by
	/// [`GridTrack::fit_content_limit`]
	/// (<https://www.w3.org/TR/css-grid-1/#algo-terms>).
	#[inline]
	pub(super) const fn is_max_content_alike(self) -> bool {
		matches!(self, Self::Auto | Self::MaxContent | Self::FitContent(_))
	}

	/// Whether the function is flexible (`fr`).
	#[inline]
	pub(super) const fn is_fr(self) -> bool {
		matches!(self, Self::Fr(_))
	}

	/// Whether the function depends on the container's size.
	#[inline]
	pub(super) const fn uses_percentage(self) -> bool {
		matches!(
			self,
			Self::Percent(_) | Self::Calc(_) | Self::FitContent(Length::Percent(_) | Length::Calc(_))
		)
	}
}

/// A track or gutter (a grid line, sized by the gap) while the grid is sized
/// and aligned: gutters size like fixed tracks. Track vectors alternate gutters
/// (even indexes) and tracks.
#[derive(Clone, Debug)]
pub struct GridTrack {
	/// Whether the track is collapsed (the grid's outer gutters, empty
	/// `auto-fit` tracks and their gutters): it counts as absent for content
	/// alignment.
	pub is_collapsed: bool,
	/// The minimum track sizing function.
	pub min_track_sizing_function: MinTrack,
	/// The maximum track sizing function.
	pub max_track_sizing_function: MaxTrack,
	/// The track's start, from the container's border box.
	pub offset: f32,
	/// The track's size.
	pub base_size: f32,
	/// The track's growth limit while sizing (may be infinite).
	pub growth_limit: f32,
	/// Extra space added to the track when estimating items' sizes in the other
	/// axis, from content distribution between tracks.
	pub content_alignment_adjustment: f32,
	/// Scratch space while distributing an item's space.
	pub item_incurred_increase: f32,
	/// Scratch space for the base size while distributing space.
	pub base_size_planned_increase: f32,
	/// Scratch space for the growth limit while distributing space.
	pub growth_limit_planned_increase: f32,
	/// Whether the track can grow past its growth limit
	/// (<https://www.w3.org/TR/css-grid-1/#infinitely-growable>).
	pub infinitely_growable: bool,
	/// The `fit-content()` argument its growth limit stays within (infinite
	/// for other tracks, and for a percentage of an unknown basis), resolved
	/// when sizing starts.
	pub fit_content_limit: f32,
}

impl GridTrack {
	/// A row or column sized `minmax(min, max)`.
	#[inline]
	pub(super) const fn new(min: MinTrack, max: MaxTrack) -> Self {
		Self {
			is_collapsed: false,
			min_track_sizing_function: min,
			max_track_sizing_function: max,
			offset: 0.0,
			base_size: 0.0,
			growth_limit: 0.0,
			content_alignment_adjustment: 0.0,
			item_incurred_increase: 0.0,
			base_size_planned_increase: 0.0,
			growth_limit_planned_increase: 0.0,
			infinitely_growable: false,
			fit_content_limit: f32::INFINITY,
		}
	}

	/// A gutter of `gap`.
	#[inline]
	pub(super) fn gutter(gap: Length) -> Self {
		Self::new(gap.into(), gap.into())
	}

	/// Collapses the track (a gutter, or an empty `auto-fit` track) to a fixed
	/// zero size.
	#[inline]
	pub(super) const fn collapse(&mut self) {
		self.is_collapsed = true;
		self.min_track_sizing_function = MinTrack::Px(0.0);
		self.max_track_sizing_function = MaxTrack::Px(0.0);
	}

	/// Whether the track is flexible (an `fr` maximum).
	#[inline]
	pub(super) const fn is_flexible(&self) -> bool {
		self.max_track_sizing_function.is_fr()
	}

	/// Whether either sizing function depends on the container's size.
	#[inline]
	pub(super) const fn uses_percentage(&self) -> bool {
		self.min_track_sizing_function.uses_percentage()
			|| self.max_track_sizing_function.uses_percentage()
	}

	/// Whether either sizing function is intrinsic.
	#[inline]
	pub(super) const fn has_intrinsic_sizing_function(&self) -> bool {
		self.min_track_sizing_function.is_intrinsic() || self.max_track_sizing_function.is_intrinsic()
	}

	/// The track's flex factor (0 unless it is flexible).
	#[inline]
	pub(super) const fn flex_factor(&self) -> f32 {
		match self.max_track_sizing_function {
			MaxTrack::Fr(flex) => flex,
			_ => 0.0,
		}
	}
}
