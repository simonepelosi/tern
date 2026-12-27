//! The explicit grid of an axis: how many times its track list's
//! `repeat(auto-fill | auto-fit, …)` repeats, and the tracks it then holds
//! (<https://www.w3.org/TR/css-grid-1/#auto-repeat>).

use super::types::MAX_GRID_TRACKS;
use crate::{
	resolve::ResolveOrZero,
	style::{AutoRepeat, Calc, Length, TrackList, TrackSize},
};

impl TrackList {
	/// How many times the auto repetition repeats in a grid container whose
	/// content box is `size` along the axis where definite, else at most
	/// `max`, else at least `min`, with `gap` between tracks: as many times as
	/// fit `size` or `max` (at least once), else as few as fill `min`, else
	/// once. Each track counts as its maximum sizing function where definite
	/// (floored by a definite minimum), else its minimum, the repeated ones
	/// as at least 1px. `0` without an auto repetition.
	pub(super) fn repetitions(
		&self,
		size: Option<f32>,
		min: Option<f32>,
		max: Option<f32>,
		gap: Length,
		calc: impl Fn(Calc, f32) -> f32,
	) -> u16 {
		let Some(AutoRepeat { start, end, .. }) = self.repeat else {
			return 0;
		};
		let (space, at_most) = match (size.or(max), min) {
			(Some(space), min) => (min.map_or(space, |min| space.max(min)), true),
			(None, Some(min)) => (min, false),
			(None, None) => return 1,
		};
		let fixed = |track: &TrackSize| {
			let min = track.min.definite_value(Some(space), &calc);
			let max = track.max.definite_value(Some(space), &calc);
			max.map_or(min, |max| Some(min.map_or(max, |min| max.max(min))))
				.unwrap_or(0.0)
		};
		let gap = gap.resolve_or_zero(Some(space), &calc);
		let (before, rest) = self.tracks.split_at(usize::from(start));
		let (repeated, after) = rest.split_at(usize::from(end - start));
		// Each track takes its size and a gap after it, but the last.
		let others: f32 = before.iter().chain(after).map(|t| fixed(t) + gap).sum();
		let repetition: f32 = repeated.iter().map(|t| fixed(t).max(1.0) + gap).sum();
		let fit = (space + gap - others) / repetition;
		let count = if at_most { fit.floor() } else { fit.ceil() };
		// Even a pattern wider than the grid repeats once, then explicit_len
		// clips it.
		let limit = (MAX_GRID_TRACKS / (end - start).max(1)).max(1);
		(count as u16).clamp(1, limit)
	}

	/// The number of explicit tracks with the auto repetition repeated
	/// `repetitions` times, at most [`MAX_GRID_TRACKS`].
	pub(super) fn explicit_len(&self, repetitions: u16) -> u16 {
		let repeated = self.repeat.map_or(0, |r| usize::from(r.end - r.start));
		let len = self.tracks.len() - repeated + repeated * usize::from(repetitions);
		len.min(usize::from(MAX_GRID_TRACKS)) as u16
	}

	/// The explicit tracks with the auto repetition repeated `repetitions`
	/// times, each with whether it collapses when no in-flow item occupies it
	/// (`auto-fit`).
	pub(super) fn explicit(&self, repetitions: u16) -> impl Iterator<Item = (&TrackSize, bool)> {
		let (start, end, fit) = self
			.repeat
			.map_or((self.tracks.len(), self.tracks.len(), false), |r| {
				(usize::from(r.start), usize::from(r.end), r.fit)
			});
		let (before, rest) = self.tracks.split_at(start);
		let (repeated, after) = rest.split_at(end - start);
		let repeated = repeated
			.iter()
			.cycle()
			.take(repeated.len() * usize::from(repetitions));
		before
			.iter()
			.map(|track| (track, false))
			.chain(repeated.map(move |track| (track, fit)))
			.chain(after.iter().map(|track| (track, false)))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::style::{MaxTrack, MinTrack};

	#[test]
	fn oversized_auto_repeat_runs_once_before_grid_clamping() {
		let start = MAX_GRID_TRACKS;
		let end = start + MAX_GRID_TRACKS + 1;
		let px = TrackSize { min: MinTrack::Px(1.0), max: MaxTrack::Px(1.0) };
		let list = TrackList {
			tracks: vec![px; usize::from(end)],
			repeat: Some(AutoRepeat { fit: false, start, end }),
		};
		let n = list.repetitions(Some(100.0), None, None, Length::ZERO, |_, _| unreachable!());
		assert_eq!(n, 1);
		assert_eq!(list.explicit_len(n), MAX_GRID_TRACKS);
	}
}
