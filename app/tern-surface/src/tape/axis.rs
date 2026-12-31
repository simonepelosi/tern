//! The Work Tape's time axis ([`Axis`]) and the stretch of it the tracks
//! show ([`View`]).
//!
//! Time maps to a virtual axis `u` (ms from the start): one to one where any
//! lane was at work, while long idle stretches fold to short bridges
//! ([`Axis::new`]), so a session open for a day still shows its hour of work
//! across the lanes. A time keeps its `u` as the live edge advances, so a
//! drawn span keeps its place on the virtual axis; what moves is the window
//! the tracks show ([`View::window`]): all of the axis, a stretch zoomed to,
//! or a stretch pinned to the live edge that moves along with it.

use stencil_i18n::tr;

use super::Lane;

/// How far ←/→ move the cursor (ms) while the whole axis shows; a zoomed
/// view steps less ([`View::step_ms`]).
const STEP_MS: f64 = 30_000.0;
/// How close to the live edge a placed cursor follows it again (ms).
const EDGE_MS: f64 = 1_000.0;
/// An idle stretch shorter than this (ms) never folds ([`Axis::new`]).
const FOLD_MS: f64 = 600_000.0;
/// An idle stretch folds once it takes more than this share of the time
/// not folded yet.
const FOLD_SHARE: f64 = 0.2;
/// A fold's bridge on the virtual axis: this share of the time it skips,
/// kept between [`BRIDGE_MIN`] and [`BRIDGE_MAX`] (virtual ms).
const BRIDGE_RATE: f64 = 1.0 / 40.0;
const BRIDGE_MIN: f64 = 10_000.0;
const BRIDGE_MAX: f64 = 120_000.0;
/// The narrowest window a view zooms to (virtual ms).
const MIN_VIEW: f64 = 5_000.0;
/// How much of a window a focused span leaves either side of it.
const FOCUS_PAD: f64 = 0.1;
const DAY_MS: f64 = 86_400e3;
/// Round steps (ms) for the ruler's labels, each with how many minor marks
/// split it. [`ruler_step`] extends the table beyond one day.
const STEPS: [(f64, u32); 19] = [
	(1e3, 5),
	(2e3, 4),
	(5e3, 5),
	(10e3, 5),
	(15e3, 3),
	(30e3, 6),
	(60e3, 4),
	(120e3, 4),
	(180e3, 3),
	(300e3, 5),
	(600e3, 5),
	(900e3, 3),
	(1_800e3, 6),
	(3_600e3, 4),
	(7_200e3, 4),
	(10_800e3, 3),
	(21_600e3, 6),
	(43_200e3, 4),
	(DAY_MS, 4),
];
/// The least px between two round labels' steps.
const TICK_PX: f64 = 120.0;
/// Keep even very wide rulers below the mark budget (up to six marks per step).
const MAX_ROUND_STEPS: f64 = 64.0;
/// Budget for examining round and minor marks across all unfolded pieces.
const MARK_BUDGET: usize = 400;
/// The least px between two minor marks.
const MINOR_PX: f32 = 8.0;
/// An axis label's character (px, its 11px tabular figures) and the least
/// room between two labels.
const LABEL_CH: f32 = 6.5;
const LABEL_GAP: f32 = 12.0;
/// What the playhead takes beside its time's characters (px: its padding).
const PLAYHEAD_PAD: f32 = 14.0;

/// The time axis from `start` to the live edge `now` on its virtual axis.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Axis {
	/// Its ends (ms epoch), `start <= now`.
	pub start:  f64,
	pub now:    f64,
	/// Its stretches end to end from `start` to `now`, oldest first; none
	/// on an axis without length.
	pub pieces: Vec<Piece>,
}

/// A stretch of the [`Axis`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
	/// Its times (ms epoch).
	pub t0:   f64,
	pub t1:   f64,
	/// Where it sits on the virtual axis (ms from the start).
	pub u0:   f64,
	pub u1:   f64,
	/// An idle stretch folded to a bridge.
	pub fold: bool,
}

impl Axis {
	/// The axis from `start` to `now` over `lanes`. Its idle stretches (no
	/// lane between its first span's start and its last one's end) fold,
	/// longest first, each while it lasts [`FOLD_MS`] or more and takes more
	/// than [`FOLD_SHARE`] of the time not folded yet. A fold bridges
	/// [`BRIDGE_RATE`] of its time on the virtual axis; the rest maps one to
	/// one.
	pub fn new(start: f64, now: f64, lanes: &[Lane]) -> Self {
		let len = now - start;
		if len <= 0.0 {
			return Self { start, now, pieces: Vec::new() };
		}
		let mut busy: Vec<(f64, f64)> = lanes
			.iter()
			.filter_map(|l| l.extent(now))
			.map(|(a, b)| (a.clamp(start, now), b.clamp(start, now)))
			.collect();
		busy.sort_by(|x, y| x.0.total_cmp(&y.0));
		let mut idle = Vec::new();
		let mut at = start;
		for &(a, b) in &busy {
			if a > at {
				idle.push((at, a));
			}
			at = at.max(b);
		}
		if !busy.is_empty() && now > at {
			idle.push((at, now));
		}
		let mut longest: Vec<usize> = (0..idle.len()).collect();
		longest.sort_by(|&x, &y| (idle[y].1 - idle[y].0).total_cmp(&(idle[x].1 - idle[x].0)));
		let mut fold = vec![false; idle.len()];
		let mut rest = len;
		for i in longest {
			let g = idle[i].1 - idle[i].0;
			// Some time stays unfolded, at its own length.
			if g < FOLD_MS || g <= FOLD_SHARE * rest || g >= rest {
				break;
			}
			fold[i] = true;
			rest -= g;
		}
		let mut pieces = Vec::new();
		let (mut t, mut u) = (start, 0.0);
		for (&(a, b), _) in idle.iter().zip(&fold).filter(|(_, f)| **f) {
			if a > t {
				pieces.push(Piece { t0: t, t1: a, u0: u, u1: u + (a - t), fold: false });
				u += a - t;
			}
			let w = ((b - a) * BRIDGE_RATE).clamp(BRIDGE_MIN, BRIDGE_MAX);
			pieces.push(Piece { t0: a, t1: b, u0: u, u1: u + w, fold: true });
			u += w;
			t = b;
		}
		if now > t {
			pieces.push(Piece { t0: t, t1: now, u0: u, u1: u + (now - t), fold: false });
		}
		Self { start, now, pieces }
	}

	/// Its length (ms).
	pub fn len(&self) -> f64 {
		self.now - self.start
	}

	/// Its virtual length (ms): where the live edge sits on the virtual axis.
	pub fn ulen(&self) -> f64 {
		self.pieces.last().map_or(0.0, |p| p.u1)
	}

	/// Where `t` sits on the virtual axis, clamped to it.
	pub fn u(&self, t: f64) -> f64 {
		let t = t.max(self.start).min(self.now);
		let Some(p) = self.pieces.iter().find(|p| t <= p.t1) else {
			return self.ulen();
		};
		let k = ((t - p.t0) / (p.t1 - p.t0)).clamp(0.0, 1.0);
		(p.u1 - p.u0).mul_add(k, p.u0)
	}

	/// The time at `u` on the virtual axis (the inverse of [`Axis::u`]).
	pub fn t_of(&self, u: f64) -> f64 {
		let u = u.clamp(0.0, self.ulen());
		let Some(p) = self.pieces.iter().find(|p| u <= p.u1) else {
			return self.start;
		};
		let k = ((u - p.u0) / (p.u1 - p.u0)).clamp(0.0, 1.0);
		(p.t1 - p.t0).mul_add(k, p.t0)
	}

	/// Where `t` sits along the whole axis, in `0..=1`; an axis without
	/// length is all live edge.
	#[cfg(test)]
	pub fn frac(&self, t: f64) -> f64 {
		let len = self.ulen();
		if len <= 0.0 { 1.0 } else { self.u(t) / len }
	}

	/// The cursor put at `t` (a press, a drag): `None` (following) at or
	/// near the live edge.
	pub fn cursor_at(&self, t: f64) -> Option<f64> {
		let t = t.max(self.start).min(self.now);
		(t < self.now - EDGE_MS).then_some(t)
	}

	/// The cursor `cursor` (`None`: at the live edge) moved `dir` steps of
	/// `ms`, kept on the axis; a step into a fold crosses it, nothing having
	/// happened there. `None` once it reaches the live edge.
	pub fn step(&self, cursor: Option<f64>, dir: i32, ms: f64) -> Option<f64> {
		let at = cursor.unwrap_or(self.now);
		let mut to = f64::from(dir).mul_add(ms, at).max(self.start).min(self.now);
		if let Some(p) = self
			.pieces
			.iter()
			.find(|p| p.fold && p.t0 < to && to < p.t1)
		{
			to = if dir < 0 { p.t0 } else { p.t1 };
		}
		(to < self.now).then_some(to)
	}

	/// The ruler for window `(a, b)` of the virtual axis drawn `w` px wide:
	/// its labels, each kept only clear of those placed before it (the live
	/// edge's, each fold's skipped time, the start's, then round steps over
	/// the unfolded time, spaced by [`ruler_step`]) and wholly or partly
	/// in the window, clear of the playhead at
	/// `cursor` (its place on the virtual axis while it is off the live
	/// edge), and the minor marks splitting those steps. Places are on the
	/// virtual axis, so a label keeps its place as the window moves.
	pub fn ruler(&self, w: f32, (a, b): (f64, f64), cursor: Option<f64>) -> Ruler {
		let mut out = Ruler::default();
		let (len, span) = (self.len(), b - a);
		if !span.is_finite() || span <= 0.0 || !w.is_finite() || w <= 0.0 {
			return out;
		}
		#[expect(clippy::cast_possible_truncation, reason = "px along the window")]
		let px = |u: f64| ((u - a) / span) as f32 * w;
		let end = self.ulen();
		let mut taken: Vec<(f32, f32)> = Vec::new();
		if let Some(u) = cursor {
			#[expect(clippy::cast_precision_loss, reason = "a label's length")]
			let half = (clock(self.t_of(u) - self.start, len).chars().count() as f32)
				.mul_add(LABEL_CH, PLAYHEAD_PAD)
				/ 2.0;
			taken.push((px(u) - half, px(u) + half));
		}
		let mut put = |u: f64, text: String, kind: TickKind| {
			#[expect(clippy::cast_precision_loss, reason = "a label's length")]
			let tw = text.chars().count() as f32 * LABEL_CH;
			let l = match kind {
				TickKind::Start => px(u),
				TickKind::Now => px(u) - tw,
				TickKind::Fold | TickKind::Round => px(u) - tw / 2.0,
			};
			let r = l + tw;
			if r >= 0.0
				&& l <= w
				&& taken
					.iter()
					.all(|&(pl, pr)| r + LABEL_GAP <= pl || l >= pr + LABEL_GAP)
			{
				taken.push((l, r));
				out.ticks.push(Tick { u, text, kind });
			}
		};
		let eps = span * 1e-6;
		if b >= end - eps {
			put(end, tr!("tape.now", time = clock(len, len)), TickKind::Now);
		}
		for p in self.pieces.iter().filter(|p| p.fold) {
			let mid = p.u0.midpoint(p.u1);
			if a <= mid && mid <= b {
				put(mid, duration(p.t1 - p.t0), TickKind::Fold);
			}
		}
		if a <= eps {
			put(0.0, clock(0.0, len), TickKind::Start);
		}
		let least = span / (f64::from(w) / TICK_PX).min(MAX_ROUND_STEPS);
		let (step, minors) = ruler_step(least);
		let minor = step / f64::from(minors);
		let minor_ok = minor / span * f64::from(w) >= f64::from(MINOR_PX);
		let (lo, hi) = (self.t_of(a), self.t_of(b));
		let mut remaining = MARK_BUDGET;
		for p in self.pieces.iter().filter(|p| !p.fold) {
			if remaining == 0 {
				break;
			}
			let (t0, t1) = (p.t0.max(lo), p.t1.min(hi));
			if t0 >= t1 {
				continue;
			}
			// The minor steps `k` with `start + k·minor` in `t0..=t1`; every
			// `minors`-th is a round label's.
			#[expect(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				reason = "non-negative step counts along the axis"
			)]
			let (first, last) = (
				((t0 - self.start) / minor).ceil().max(0.0) as u64,
				((t1 - self.start) / minor).floor() as u64,
			);
			for k in (first.max(1)..=last).take(remaining) {
				remaining -= 1;
				let round = k.is_multiple_of(u64::from(minors));
				if !round && !minor_ok {
					continue;
				}
				#[expect(clippy::cast_precision_loss, reason = "a step count")]
				let o = k as f64 * minor;
				let at = self.u(self.start + o);
				if round {
					put(at, clock(o, len), TickKind::Round);
					out.grid.push(at);
				} else {
					out.minor.push(at);
				}
			}
		}
		out.ticks.sort_by(|a, b| a.u.total_cmp(&b.u));
		out
	}
}

/// The first round step at least `least` ms long, and how many minor marks
/// split it. Above one day, steps advance by 1, 2 or 5 times a power of ten
/// days.
fn ruler_step(least: f64) -> (f64, u32) {
	if let Some(step) = STEPS.into_iter().find(|&(s, _)| s >= least) {
		return step;
	}
	let decade = DAY_MS * 10f64.powf((least / DAY_MS).log10().floor());
	[(1.0, 5), (2.0, 4), (5.0, 5)]
		.into_iter()
		.map(|(multiple, minors)| (multiple * decade, minors))
		.find(|&(s, _)| s >= least)
		.unwrap_or((10.0 * decade, 5))
}

/// What the ruler shows over a window ([`Axis::ruler`]), placed on the
/// virtual axis.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ruler {
	/// Its labels, in axis order.
	pub ticks: Vec<Tick>,
	/// Where each round step lies (a gridline over the lanes).
	pub grid:  Vec<f64>,
	/// Its minor marks.
	pub minor: Vec<f64>,
}

/// An axis label.
#[derive(Clone, Debug, PartialEq)]
pub struct Tick {
	/// Where it sits on the virtual axis: its left edge at the start, its
	/// right edge at the live edge, else its middle.
	pub u:    f64,
	pub text: String,
	pub kind: TickKind,
}

/// What an axis label marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TickKind {
	/// The axis' start (`.start`).
	Start,
	/// A round step.
	Round,
	/// A fold, by the time it skips (`.fold`).
	Fold,
	/// The live edge (`.now`).
	Now,
}

/// The stretch of the axis the tracks show.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum View {
	/// All of it.
	#[default]
	All,
	/// From `t0` to `t1` (ms epoch).
	At { t0: f64, t1: f64 },
	/// The last `len` virtual ms, up to the live edge and moving with it.
	Live { len: f64 },
}

impl View {
	/// The view showing `a..b` of `axis`' virtual axis, kept on it and no
	/// narrower than [`MIN_VIEW`]: [`View::All`] once it covers the axis,
	/// [`View::Live`] when it reaches the live edge.
	pub fn of(axis: &Axis, a: f64, b: f64) -> Self {
		let end = axis.ulen();
		let w = (b - a).max(MIN_VIEW);
		if w >= end * (1.0 - 1e-6) {
			return Self::All;
		}
		let a = a.clamp(0.0, end - w);
		if end - (a + w) <= w * 1e-3 {
			Self::Live { len: w }
		} else {
			Self::At { t0: axis.t_of(a), t1: axis.t_of(a + w) }
		}
	}

	/// Its window `(a, b)` of `axis`' virtual axis, kept on it.
	pub fn window(self, axis: &Axis) -> (f64, f64) {
		let end = axis.ulen();
		let (a, b) = match self {
			Self::All => return (0.0, end),
			Self::At { t0, t1 } => (axis.u(t0), axis.u(t1)),
			Self::Live { len } => (end - len, end),
		};
		let w = (b - a).max(MIN_VIEW.min(end));
		let a = a.clamp(0.0, (end - w).max(0.0));
		(a, a + w)
	}

	/// Whether it shows less than the whole axis.
	pub fn zoomed(self) -> bool {
		self != Self::All
	}

	/// Zoomed by `factor` (under 1 shows less) about the place `k` along
	/// its window (`0..=1`), which stays put.
	pub fn zoom(self, axis: &Axis, factor: f64, k: f64) -> Self {
		let (a, b) = self.window(axis);
		let k = k.clamp(0.0, 1.0);
		let at = (b - a).mul_add(k, a);
		let w = (b - a) * factor;
		Self::of(axis, w.mul_add(-k, at), w.mul_add(1.0 - k, at))
	}

	/// Moved by `by` of its window's width (positive: later).
	pub fn pan(self, axis: &Axis, by: f64) -> Self {
		let (a, b) = self.window(axis);
		let d = (b - a) * by;
		Self::of(axis, a + d, b + d)
	}

	/// The view fitting `t0..t1` with a little room around it.
	pub fn focus(axis: &Axis, t0: f64, t1: f64) -> Self {
		let (a, b) = (axis.u(t0), axis.u(t1));
		let pad = ((b - a) * FOCUS_PAD).max(MIN_VIEW / 2.0);
		Self::of(axis, a - pad, b + pad)
	}

	/// The same width moved to show `t` (centered) when it lies outside.
	pub fn reveal(self, axis: &Axis, t: f64) -> Self {
		let (a, b) = self.window(axis);
		let u = axis.u(t);
		if self == Self::All || (a..=b).contains(&u) {
			return self;
		}
		let w = b - a;
		Self::of(axis, u - w / 2.0, u + w / 2.0)
	}

	/// The same width pinned to the live edge.
	pub fn follow(self, axis: &Axis) -> Self {
		let (a, b) = self.window(axis);
		let end = axis.ulen();
		Self::of(axis, end - (b - a), end)
	}

	/// How far ←/→ move the cursor: [`STEP_MS`], or a round step about a
	/// twelfth of a narrower window.
	pub fn step_ms(self, axis: &Axis) -> f64 {
		let (a, b) = self.window(axis);
		let want = (axis.t_of(b) - axis.t_of(a)) / 12.0;
		if self == Self::All || want >= STEP_MS {
			return STEP_MS;
		}
		STEPS
			.iter()
			.map(|&(s, _)| s)
			.find(|&s| s >= want)
			.unwrap_or(STEP_MS)
			.min(STEP_MS)
	}
}

/// `ms` after the start of an axis `len` ms long as a clock, one way per
/// axis: `05:30` under an hour, `0:05:30` and `1:02:05` from an hour on.
pub fn clock(ms: f64, len: f64) -> String {
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "whole seconds")]
	let s = (ms.max(0.0) / 1000.0).floor() as u64;
	let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
	if h > 0 || len >= 3_600_000.0 {
		format!("{h}:{m:02}:{s:02}")
	} else {
		format!("{m:02}:{s:02}")
	}
}

/// `ms` as a duration: `12s`, `4m 11s`, `1h 02m`; under a second, `0.4s`.
pub fn duration(ms: f64) -> String {
	let ms = ms.max(0.0);
	if ms < 950.0 {
		return format!("{:.1}s", ms / 1000.0);
	}
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "whole seconds")]
	let s = (ms / 1000.0).round() as u64;
	match s {
		0..60 => format!("{s}s"),
		60..3600 => format!("{}m {:02}s", s / 60, s % 60),
		_ => format!("{}h {:02}m", s / 3600, s / 60 % 60),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tape::{Span, SpanState};

	/// A lane whose one span runs from `t0` to `t1` min.
	fn lane(t0: f64, t1: f64) -> Lane {
		let span = Span {
			t0:     min(t0),
			t1:     Some(min(t1)),
			state:  SpanState::Ok,
			label:  String::new(),
			tool:   None,
			target: None,
			cmds:   Vec::new(),
		};
		Lane { spans: vec![span], ..Lane::default() }
	}

	/// Minutes as ms.
	fn min(m: f64) -> f64 {
		m * 60_000.0
	}

	/// Asserts window `got` is `want` (minutes) to a ms.
	#[track_caller]
	fn near(got: (f64, f64), want: (f64, f64)) {
		let ok = (got.0 - min(want.0)).abs() < 1.0 && (got.1 - min(want.1)).abs() < 1.0;
		assert!(ok, "{got:?} is not minutes {want:?}");
	}

	#[test]
	fn time_maps_to_the_virtual_axis_and_back() {
		let axis = Axis::new(1_000.0, 13_000.0, &[]);
		assert_eq!(axis.u(1_000.0), 0.0);
		assert_eq!(axis.u(4_000.0), 3_000.0);
		assert_eq!(axis.frac(13_000.0), 1.0);
		// Off the axis it clamps; an axis without length is all live edge.
		assert_eq!(axis.u(0.0), 0.0);
		assert_eq!(axis.u(20_000.0), 12_000.0);
		assert_eq!(Axis::new(5.0, 5.0, &[]).frac(5.0), 1.0);
		assert_eq!(axis.t_of(3_000.0), 4_000.0);
		assert_eq!(axis.t_of(1e9), 13_000.0);
	}

	#[test]
	fn the_cursor_steps_and_follows_at_the_live_edge() {
		let axis = Axis::new(0.0, 720_000.0, &[]);
		let now = axis.now;
		// From the live edge ← goes a step back; → returns and follows again.
		assert_eq!(axis.step(None, -1, STEP_MS), Some(690_000.0));
		assert_eq!(axis.step(Some(690_000.0), 1, STEP_MS), None);
		assert_eq!(axis.step(None, 1, STEP_MS), None);
		// It stops at the start.
		assert_eq!(axis.step(Some(10_000.0), -1, STEP_MS), Some(0.0));
		assert_eq!(axis.step(Some(0.0), -1, STEP_MS), Some(0.0));
		// A press next to the live edge follows it; elsewhere it holds.
		assert_eq!(axis.cursor_at(now - 200.0), None);
		assert_eq!(axis.cursor_at(330_000.0), Some(330_000.0));
		assert_eq!(axis.cursor_at(-5.0), Some(0.0));
	}

	#[test]
	fn a_day_of_idle_folds_and_the_work_fills_the_axis() {
		// Ten minutes of work, two hours of nothing, an hour of work, then
		// fourteen idle hours to the live edge.
		let lanes = [lane(0.0, 8.0), lane(2.0, 10.0), lane(130.0, 190.0)];
		let axis = Axis::new(0.0, min(1_030.0), &lanes);
		let folds: Vec<(f64, f64)> = axis
			.pieces
			.iter()
			.filter(|p| p.fold)
			.map(|p| (p.t0, p.t1))
			.collect();
		assert_eq!(folds, [(min(10.0), min(130.0)), (min(190.0), min(1_030.0))]);
		// The work keeps its length; each fold bridges a sliver of it.
		assert_eq!(axis.u(min(10.0)), min(10.0));
		assert_eq!(axis.u(min(190.0)) - axis.u(min(130.0)), min(60.0));
		assert!(axis.ulen() < min(75.0), "{}", axis.ulen());
		assert_eq!(axis.frac(axis.now), 1.0);
		// Inside a fold time still maps both ways.
		let mid = axis.u(min(70.0));
		assert!(axis.u(min(10.0)) < mid && mid < axis.u(min(130.0)));
		assert!((axis.t_of(mid) - min(70.0)).abs() < 1_000.0);
		// ← from the live edge crosses the idle hours in one step; → from
		// there follows the live edge again.
		assert_eq!(axis.step(None, -1, STEP_MS), Some(min(190.0)));
		assert_eq!(axis.step(Some(min(190.0)), 1, STEP_MS), None);
		assert_eq!(axis.step(Some(min(130.0)), -1, STEP_MS), Some(min(10.0)));
	}

	#[test]
	fn past_times_keep_their_place_as_the_live_edge_moves() {
		let lanes = [lane(0.0, 8.0), lane(130.0, 190.0)];
		let before = Axis::new(0.0, min(200.0), &lanes);
		let later = Axis::new(0.0, min(205.0), &lanes);
		for t in [0.0, 5.0, 70.0, 150.0, 199.0] {
			assert_eq!(before.u(min(t)), later.u(min(t)), "minute {t}");
		}
	}

	#[test]
	fn short_or_small_idle_stays_linear() {
		// Eight idle minutes never fold, however much of the axis they take.
		let axis = Axis::new(0.0, min(12.0), &[lane(0.0, 2.0), lane(10.0, 12.0)]);
		assert!(axis.pieces.iter().all(|p| !p.fold));
		// An idle half hour in four hours of work is no fold either.
		let axis = Axis::new(0.0, min(270.0), &[lane(0.0, 120.0), lane(150.0, 270.0)]);
		assert!(axis.pieces.iter().all(|p| !p.fold));
		// Nothing at work at all: nothing to fold toward.
		let axis = Axis::new(0.0, min(600.0), &[]);
		assert!(axis.pieces.iter().all(|p| !p.fold));
	}

	#[test]
	fn zooming_keeps_the_anchor_and_stays_on_the_axis() {
		let axis = Axis::new(0.0, min(10.0), &[]);
		// Halving about the middle shows the middle five minutes.
		let v = View::All.zoom(&axis, 0.5, 0.5);
		near(v.window(&axis), (2.5, 7.5));
		assert_eq!(v, View::At { t0: min(2.5), t1: min(7.5) });
		// About the right edge it pins to the live edge.
		let live = View::All.zoom(&axis, 0.5, 1.0);
		assert_eq!(live, View::Live { len: min(5.0) });
		// Zooming out past the axis shows all of it; in, no less than the
		// narrowest window.
		assert_eq!(v.zoom(&axis, 4.0, 0.5), View::All);
		let deep = v.zoom(&axis, 1e-6, 0.0);
		near(deep.window(&axis), (2.5, 2.5 + MIN_VIEW / 60_000.0));
		// Panning stops at either end.
		near(v.pan(&axis, -10.0).window(&axis), (0.0, 5.0));
		assert_eq!(v.pan(&axis, 10.0), View::Live { len: min(5.0) });
	}

	#[test]
	fn a_live_view_moves_with_the_edge_and_others_hold() {
		let axis = Axis::new(0.0, min(10.0), &[]);
		let later = Axis::new(0.0, min(12.0), &[]);
		let live = View::Live { len: min(2.0) };
		near(live.window(&later), (10.0, 12.0));
		let at = View::At { t0: min(1.0), t1: min(3.0) };
		near(at.window(&axis), (1.0, 3.0));
		near(at.window(&later), (1.0, 3.0));
		// Following keeps the width; revealing a time off the window centers it.
		assert!(matches!(at.follow(&axis), View::Live { len } if (len - min(2.0)).abs() < 1.0));
		near(at.reveal(&axis, min(6.0)).window(&axis), (5.0, 7.0));
		assert_eq!(at.reveal(&axis, min(2.0)), at);
		// A focused span gets room either side.
		near(View::focus(&axis, min(4.0), min(5.0)).window(&axis), (3.9, 5.1));
	}

	#[test]
	fn a_zoomed_view_steps_less() {
		let axis = Axis::new(0.0, min(60.0), &[]);
		assert_eq!(View::All.step_ms(&axis), STEP_MS);
		let v = View::At { t0: min(10.0), t1: min(11.0) };
		assert_eq!(v.step_ms(&axis), 5_000.0);
		let wide = View::At { t0: min(10.0), t1: min(30.0) };
		assert_eq!(wide.step_ms(&axis), STEP_MS);
	}

	/// The texts of `axis`' labels at `w` px over all of it.
	fn texts(axis: &Axis, w: f32) -> Vec<String> {
		axis
			.ruler(w, View::All.window(axis), None)
			.ticks
			.into_iter()
			.map(|t| t.text)
			.collect()
	}

	#[test]
	fn axis_ticks_fall_on_round_steps_clear_of_the_live_edge() {
		// Twelve minutes: every three, the twelfth being the live edge's.
		let axis = Axis::new(0.0, 720_000.0, &[]);
		assert_eq!(texts(&axis, 640.0), ["00:00", "03:00", "06:00", "09:00", "12:00 now"]);
		// Too narrow for them all: the live edge and the start come first.
		assert_eq!(texts(&axis, 120.0), ["00:00", "12:00 now"]);
		// From an hour on every label has hours, the start's too.
		let axis = Axis::new(0.0, min(300.0), &[]);
		assert_eq!(texts(&axis, 640.0), [
			"0:00:00",
			"1:00:00",
			"2:00:00",
			"3:00:00",
			"4:00:00",
			"5:00:00 now"
		]);
		assert_eq!(clock(330_000.0, 720_000.0), "05:30");
		assert_eq!(clock(3_725_000.0, 3_725_000.0), "1:02:05");
		assert_eq!(duration(251_000.0), "4m 11s");
		assert_eq!(duration(12_000.0), "12s");
		assert_eq!(duration(400.0), "0.4s");
	}

	#[test]
	fn a_zoomed_ruler_steps_finer_within_its_window() {
		let axis = Axis::new(0.0, min(50.0), &[]);
		let r = axis.ruler(640.0, (min(10.0), min(11.0)), None);
		let texts: Vec<&str> = r.ticks.iter().map(|t| t.text.as_str()).collect();
		// Neither end of the axis shows: round steps alone, 15 s apart.
		assert_eq!(texts, ["10:00", "10:15", "10:30", "10:45", "11:00"]);
		assert_eq!(r.grid.len(), 5);
		assert!(
			r.ticks
				.iter()
				.all(|t| (min(10.0)..=min(11.0)).contains(&t.u))
		);
		// Each step splits into minor marks between the labels.
		assert_eq!(r.minor.len(), 4 * 2);
	}

	#[test]
	fn a_long_axis_steps_in_round_days() {
		for (days, step) in [(5.0, 1.0), (6.0, 2.0), (12.0, 5.0), (40.0, 10.0), (60.0, 20.0)] {
			let axis = Axis::new(0.0, days * DAY_MS, &[]);
			let r = axis.ruler(600.0, View::All.window(&axis), None);
			assert_eq!(r.grid.first(), Some(&(step * DAY_MS)), "{days} days");
		}
	}

	#[test]
	fn an_extremely_long_axis_still_places_a_sparse_grid() {
		for now in [1e18, 1e30, f64::MAX] {
			let axis = Axis::new(0.0, now, &[]);
			let window = View::All.window(&axis);
			let r = axis.ruler(800.0, window, None);
			assert!((1..=6).contains(&r.grid.len()), "{now:e}: {:?}", r.grid);
			assert!(r.minor.len() <= 28, "{now:e}: {} minor marks", r.minor.len());

			// A huge width stays within the budget without cutting off the grid
			// early.
			let r = axis.ruler(f32::MAX, window, None);
			assert!(r.grid.len() + r.minor.len() <= MARK_BUDGET, "{now:e}");
			assert!(*r.grid.last().expect("gridline") >= now * 0.9, "{now:e}");
		}
	}

	#[test]
	fn a_fold_says_what_it_skips() {
		let lanes = [lane(0.0, 8.0), lane(130.0, 190.0)];
		let axis = Axis::new(0.0, min(1_030.0), &lanes);
		let ticks = axis.ruler(900.0, View::All.window(&axis), None).ticks;
		// The playhead's time keeps the labels around it off.
		assert!(ticks.iter().any(|t| t.text == "2:30:00"), "{ticks:?}");
		let at = axis
			.ruler(900.0, View::All.window(&axis), Some(axis.u(min(150.0))))
			.ticks;
		assert!(at.iter().all(|t| t.text != "2:30:00"), "{at:?}");
		let folds: Vec<&str> = ticks
			.iter()
			.filter(|t| t.kind == TickKind::Fold)
			.map(|t| t.text.as_str())
			.collect();
		assert_eq!(folds, ["2h 02m"]);
		assert_eq!(ticks.first().map(|t| t.text.as_str()), Some("0:00:00"));
		assert_eq!(ticks.last().map(|t| t.text.as_str()), Some("17:10:00 now"));
	}
}
