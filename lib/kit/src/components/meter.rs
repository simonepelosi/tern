//! Meter geometry and a small, accessible bar meter.
//!
//! The geometry helpers are independent of DOM and styling. [`Meter`] mounts
//! a simple bar; applications may provide their own skins for its classes.

use std::{
	f64::consts::TAU,
	fmt::{self, Write as _},
};

use stencil_math::{DVec2, Vec2};
use stencil_ui::{
	Document, Handle, NodeId, RetainedComponent, Sheet, Tag,
	color::Rgba,
	css::{self, Calc, ColorStop, CssBox, Image, Length, LinearDirection, LinearGradient},
	sheet,
};

/// The [`Meter`] component sheet (`:host`/`::part`).
pub const METER_SHEET: Sheet = sheet!("kit-meter.css", "../../styles/kit-meter.css");

/// A meter's visual size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MeterSize {
	/// Compact meter.
	Small,
	/// Default size.
	#[default]
	Medium,
	/// Larger meter.
	Large,
}

impl MeterSize {
	/// The corresponding size attribute.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Small => "sm",
			Self::Medium => "md",
			Self::Large => "lg",
		}
	}
}

/// A threshold severity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeterLevel {
	/// Warning threshold reached.
	Warn,
	/// Critical threshold reached.
	Bad,
}

impl MeterLevel {
	/// The corresponding level attribute.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Warn => "warn",
			Self::Bad => "bad",
		}
	}
}

/// The threshold level for a value, with `bad` taking precedence over `warn`.
pub fn level(value: Option<f64>, warn: Option<f64>, bad: Option<f64>) -> Option<MeterLevel> {
	let v = value?;
	if bad.is_some_and(|b| v >= b) {
		Some(MeterLevel::Bad)
	} else if warn.is_some_and(|w| v >= w) {
		Some(MeterLevel::Warn)
	} else {
		None
	}
}

/// Cell count for a ten-column block meter of the given size.
pub const fn block_cells(size: MeterSize) -> usize {
	10 * match size {
		MeterSize::Small => 2,
		MeterSize::Medium => 5,
		MeterSize::Large => 10,
	}
}

/// Allocate cells to normalized parts by largest remainder, matching the
/// rounded total. `value` extracts each part's share; shares must be
/// nonnegative and sum to at most one.
pub fn block_counts<T>(parts: &[T], cells: usize, value: impl Fn(&T) -> f64) -> Vec<usize> {
	#[expect(clippy::cast_precision_loss, reason = "cell counts are small")]
	let total = cells as f64;
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 0..=cells"
	)]
	let want = (parts.iter().map(&value).sum::<f64>().clamp(0.0, 1.0) * total).round() as usize;
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "nonnegative shares"
	)]
	let mut counts: Vec<usize> = parts
		.iter()
		.map(|p| (value(p) * total).floor() as usize)
		.collect();
	let mut order: Vec<usize> = (0..parts.len()).collect();
	order.sort_by(|&a, &b| {
		(value(&parts[b]) * total)
			.fract()
			.total_cmp(&(value(&parts[a]) * total).fract())
	});
	let start: usize = counts.iter().sum();
	for (have, i) in (start..).zip(order.iter().cycle().take(parts.len() * 2)) {
		if have >= want {
			break;
		}
		counts[*i] += 1;
	}
	counts
}

/// Mask for icon gaps projected onto an element spanning `from..from + span`.
/// Only their centers are relative to the part: each gap stays as wide as
/// `width_var` (or `fallback` if unset). Returns `None` without gaps or span.
pub fn gap_mask(
	gaps: impl IntoIterator<Item = f64>,
	from: f64,
	span: f64,
	width_var: &'static str,
	fallback: Length,
) -> Option<impl css::Binding> {
	if span <= 0.0 {
		return None;
	}
	#[expect(clippy::cast_possible_truncation, reason = "CSS percentages")]
	let mut centers: Vec<f32> = gaps
		.into_iter()
		.map(|g| ((g - from) / span * 100.0) as f32)
		.collect();
	if centers.is_empty() {
		return None;
	}
	centers.sort_unstable_by(f32::total_cmp);
	Some(GapMask { centers, width_var, fallback })
}

#[derive(Debug, PartialEq)]
struct GapMask {
	centers:   Vec<f32>,
	width_var: &'static str,
	fallback:  Length,
}

impl css::Binding for GapMask {
	fn resolve(&self, vars: &mut dyn css::Variables) -> Option<css::Value> {
		let width = vars
			.length(self.width_var)
			.unwrap_or_else(|| self.fallback.clone());
		let half = match width {
			Length::Px(px) => Calc::Leaf(Length::Px(px * 0.5)),
			length => Calc::Quotient(CssBox::new(Calc::Leaf(length)), CssBox::new(Calc::Number(2.0)))
				.simplify(),
		};
		let mut stops = Vec::with_capacity(4 * self.centers.len());
		for &center in &self.centers {
			let edge = |op: fn(CssBox<Calc>, CssBox<Calc>) -> Calc| {
				let at = Length::Percent(center);
				if matches!(&half, Calc::Leaf(length) if length.is_zero()) {
					return at;
				}
				Length::Calc(CssBox::new(op(CssBox::new(Calc::Leaf(at)), CssBox::new(half.clone()))))
			};
			let lo = edge(Calc::Difference);
			let hi = edge(Calc::Sum);
			stops.extend([
				ColorStop { color: Rgba::BLACK, position: Some(lo.clone()) },
				ColorStop { color: Rgba::TRANSPARENT, position: Some(lo) },
				ColorStop { color: Rgba::TRANSPARENT, position: Some(hi.clone()) },
				ColorStop { color: Rgba::BLACK, position: Some(hi) },
			]);
		}
		let gradient = LinearGradient {
			direction:     LinearDirection::Angle(90.0),
			interpolation: css::GradientInterpolation::Srgb,
			repeating:     false,
			stops:         stops.into(),
		};
		Some(css::Value::Images([Image::Linear(gradient)].into()))
	}
}

impl fmt::Display for GapMask {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("linear-gradient(90deg")?;
		for &center in &self.centers {
			for (op, before, after) in [('-', "#000", "transparent"), ('+', "transparent", "#000")] {
				for color in [before, after] {
					write!(
						f,
						", {color} calc({center}% {op} var({}, {}) / 2)",
						self.width_var, self.fallback
					)?;
				}
			}
		}
		f.write_str(")")
	}
}

/// Endpoints of a radial mark at a normalized position, clockwise from the
/// top, around `(cx, cy)` between radii `inner` and `outer`.
pub fn ring_mark(at: f64, cx: f64, cy: f64, inner: f64, outer: f64) -> (DVec2, DVec2) {
	let (s, c) = (at * 360.0 - 90.0).to_radians().sin_cos();
	(DVec2::new(cx + inner * c, cy + inner * s), DVec2::new(cx + outer * c, cy + outer * s))
}

/// Donut dash lengths and starts, and whether round caps fit visible segments.
///
/// Nonpositive and nonfinite values draw nothing. `width` and `radius` use the
/// same units; dash lengths, starts and `gap` are in hundredths of the ring.
pub fn arcs(values: &[f64], width: f64, radius: f64, gap: f64) -> (Vec<Option<(f64, f64)>>, bool) {
	let shown = |v: f64| v.is_finite() && v > 0.0;
	let total: f64 = values.iter().copied().filter(|&v| shown(v)).sum();
	let count = values.iter().filter(|&&v| shown(v)).count();
	if total <= 0.0 {
		return (vec![None; values.len()], false);
	}
	let gap = if count > 1 { gap } else { 0.0 };
	let caps = width / (TAU * radius) * 100.0;
	let round = count > 1
		&& values
			.iter()
			.filter(|&&v| shown(v))
			.all(|&v| v / total * 100.0 - gap >= caps + 0.5);
	let trim = gap + if round { caps } else { 0.0 };
	let mut start = 0.0;
	let arcs = values
		.iter()
		.map(|&v| {
			if !shown(v) {
				return None;
			}
			let share = v / total * 100.0;
			let dash = (share - trim).max(share.min(0.3));
			let arc = (dash, start + (share - dash) / 2.0);
			start += share;
			Some(arc)
		})
		.collect();
	(arcs, round)
}

/// Width of one slot in a fixed-capacity chart.
pub fn slot_width(width: f32, capacity: usize) -> f32 {
	width / capacity as f32
}

/// Position a slot in a sequence whose last edge is right-aligned.
pub fn right_aligned(right: f32, step: f32, count: usize, index: usize) -> f32 {
	let start = (count as f32).mul_add(-step, right);
	(index as f32).mul_add(step, start)
}

/// Height of a stacked segment limited to the remaining chart height.
pub fn segment_height(value: f32, pixels_per_unit: f32, remaining: f32) -> f32 {
	(value * pixels_per_unit).min(remaining)
}

/// Clamp a value's normalized fraction to the unit interval.
pub fn fraction(value: f32, max: f32) -> f32 {
	(value / max).clamp(0.0, 1.0)
}

/// How consecutive points in a series are joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineStyle {
	/// No line.
	None,
	/// Straight segments.
	Line,
	/// Horizontal then vertical steps.
	StepLeft,
	/// Vertical then horizontal steps.
	StepRight,
	/// Steps centered between points.
	StepCenter,
	/// Vertical impulses from the baseline.
	Impulse,
}

/// SVG path for an iterator of data points, with nonfinite values splitting
/// runs.
pub fn series_path(
	points: impl IntoIterator<Item = DVec2>,
	x: Scale,
	y: Scale,
	style: LineStyle,
) -> String {
	let iter = points.into_iter();
	let mut d = String::with_capacity(iter.size_hint().0 * 14);
	if style == LineStyle::None {
		return d;
	}
	let mut prev: Option<Vec2> = None;
	for p in iter {
		let (px, py) = (x.px(p.x), y.px(p.y));
		if !(px.is_finite() && py.is_finite()) {
			prev = None;
			continue;
		}
		match (style, prev) {
			(LineStyle::Impulse, _) => {
				let base = if y.log { y.from } else { y.px(0.0) };
				let _ = write!(d, "M{px:.1} {base:.1}V{py:.1}");
			},
			(_, None) => {
				let _ = write!(d, "M{px:.1} {py:.1}");
			},
			(LineStyle::StepLeft, Some(_)) => {
				let _ = write!(d, "H{px:.1}V{py:.1}");
			},
			(LineStyle::StepRight, Some(_)) => {
				let _ = write!(d, "V{py:.1}H{px:.1}");
			},
			(LineStyle::StepCenter, Some(p)) => {
				let mid = f32::midpoint(p.x, px);
				let _ = write!(d, "H{mid:.1}V{py:.1}H{px:.1}");
			},
			(_, Some(_)) => {
				let _ = write!(d, "L{px:.1} {py:.1}");
			},
		}
		prev = Some(Vec2::new(px, py));
	}
	d
}

/// A chart axis range, in increasing value order.
pub type Range = [f64; 2];

/// Padding and zooming can extend a logarithmic axis beyond either end
/// of the positive, finite values the scale can map.
fn log_bound(exponent: f64) -> f64 {
	10f64.powf(exponent).clamp(f64::from_bits(1), f64::MAX)
}

/// An axis mapping a linear or logarithmic domain to pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale {
	/// The range shown.
	pub range: Range,
	/// Whether the axis is logarithmic.
	pub log:   bool,
	/// Pixel coordinate of the lower bound.
	pub from:  f32,
	/// Pixel coordinate of the upper bound.
	pub to:    f32,
}

impl Scale {
	/// Map a value to pixels, returning NaN for nonpositive logarithmic values.
	pub fn px(&self, v: f64) -> f32 {
		let t = if self.log {
			if v <= 0.0 {
				return f32::NAN;
			}
			(v.log10() - self.range[0].log10()) / (self.range[1].log10() - self.range[0].log10())
		} else {
			(v - self.range[0]) / (self.range[1] - self.range[0])
		};
		self.from + (t as f32) * (self.to - self.from)
	}

	/// Map a pixel coordinate back to a value.
	pub fn value(&self, px: f32) -> f64 {
		let t = f64::from((px - self.from) / (self.to - self.from));
		if self.log {
			let (a, b) = (self.range[0].log10(), self.range[1].log10());
			log_bound(a + t * (b - a))
		} else {
			self.range[0] + t * (self.range[1] - self.range[0])
		}
	}

	/// Rounding near the ends of the log domain can map both bounds to
	/// one value. Keep the last usable span so the next gesture can undo it.
	fn with_span(&self, range: Range) -> Range {
		if !self.log || range[0].log10() < range[1].log10() {
			range
		} else {
			self.range
		}
	}

	/// Return the range zoomed by `factor` about the given pixel.
	pub fn zoomed(&self, px: f32, factor: f64) -> Range {
		let at = self.value(px);
		if self.log {
			let (a, b, c) = (self.range[0].log10(), self.range[1].log10(), at.log10());
			self.with_span([log_bound(c - (c - a) * factor), log_bound(c + (b - c) * factor)])
		} else {
			[at - (at - self.range[0]) * factor, at + (self.range[1] - at) * factor]
		}
	}

	/// Return the range after dragging content by the given pixels.
	pub fn panned(&self, dpx: f32) -> Range {
		self.with_span([self.value(self.from - dpx), self.value(self.to - dpx)])
	}
}

/// Finite data extent, excluding nonpositive values for a logarithmic axis.
pub fn extent(values: impl IntoIterator<Item = f64>, log: bool) -> Option<Range> {
	let mut range: Option<Range> = None;
	for v in values
		.into_iter()
		.filter(|v| v.is_finite() && (!log || *v > 0.0))
	{
		range = Some(range.map_or([v, v], |[lo, hi]| [lo.min(v), hi.max(v)]));
	}
	range
}

/// Expand an optional domain by four percent, handling empty and constant data.
pub fn padded(range: Option<Range>, log: bool) -> Range {
	let [lo, hi] = range.unwrap_or(if log { [1.0, 10.0] } else { [0.0, 1.0] });
	if log {
		let hi = if hi > 0.0 { hi } else { 1e-3 };
		let lo = if lo > 0.0 { lo } else { hi.min(1e-3) };
		let (a, b) = (lo.log10(), hi.log10());
		let (a, b) = if (b - a).abs() < 1e-12 {
			(a - 1.0, b + 1.0)
		} else {
			(a, b)
		};
		let m = (b - a) * 0.04;
		return [log_bound(a - m), log_bound(b + m)];
	}
	if (hi - lo).abs() < f64::EPSILON * hi.abs().max(1.0) {
		let d = if lo == 0.0 { 1.0 } else { lo.abs() * 0.1 };
		return [lo - d, hi + d];
	}
	let m = (hi - lo) * 0.04;
	[lo - m, hi + m]
}

/// The least 1, 2 or 5 times a power of ten not below `raw`.
pub fn nice_step(raw: f64) -> f64 {
	let p = 10f64.powf(raw.log10().floor());
	let f = raw / p;
	let n = if f <= 1.0 {
		1.0
	} else if f <= 2.0 {
		2.0
	} else if f <= 5.0 {
		5.0
	} else {
		10.0
	};
	n * p
}

/// Maximum intervals worth drawing along one axis.
const MAX_INTERVALS: usize = 1000;

/// Evenly spaced, rounded axis ticks with a convenient 1, 2 or 5 step.
pub fn nice_ticks(lo: f64, hi: f64, max: usize) -> Vec<f64> {
	if !(lo.is_finite() && hi.is_finite()) || hi <= lo {
		return Vec::new();
	}
	let step = nice_step((hi - lo) / max.max(2) as f64);
	if !step.is_finite() || step <= 0.0 {
		return Vec::new();
	}
	let first = (lo / step).ceil();
	let last = (hi / step).floor();
	if last - first > MAX_INTERVALS as f64 || last < first {
		return Vec::new();
	}
	let scale = 10f64.powi((-step.log10().floor()).max(0.0) as i32 + 1);
	let mut ticks = Vec::new();
	for k in 0..=(last - first) as usize {
		let v = (first + k as f64) * step;
		let scaled = v * scale;
		let v = if scaled.is_finite() {
			scaled.round() / scale
		} else {
			v
		};
		let v = if v.abs() < step * 1e-9 { 0.0 } else { v };
		if (lo..=hi).contains(&v) && ticks.last() != Some(&v) {
			ticks.push(v);
		}
	}
	ticks
}

/// Days from the Unix epoch to a proleptic Gregorian date.
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
	let y = if month <= 2 { year - 1 } else { year };
	let era = if y >= 0 { y } else { y - 399 } / 400;
	let yoe = y - era * 400;
	let m = month as i64;
	let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
	let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
	era * 146_097 + doe - 719_468
}

/// Gregorian year, month and day for days since the Unix epoch.
pub const fn civil_from_days(days: i64) -> (i64, u32, u32) {
	let z = days + 719_468;
	let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
	let doe = z - era * 146_097;
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
	let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
	let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
	(year, month, day)
}

/// Calendar-aligned ticks in seconds since the Unix epoch. Returns no
/// ticks outside the range where `f64` can distinguish whole seconds.
pub fn time_ticks(lo: f64, hi: f64, max: usize) -> Vec<f64> {
	const TIME_STEPS: [f64; 19] = [
		1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0,
		10_800.0, 21_600.0, 43_200.0, 86_400.0, 604_800.0,
	];
	const MONTH_STEPS: [u32; 5] = [1, 2, 3, 6, 12];
	const EXACT_SECONDS: f64 = (1_u64 << f64::MANTISSA_DIGITS) as f64;
	if !(lo >= -EXACT_SECONDS && lo < hi && hi <= EXACT_SECONDS) {
		return Vec::new();
	}
	let max = max.clamp(2, MAX_INTERVALS);
	let raw = (hi - lo) / max as f64;
	if raw < 1.0 {
		return nice_ticks(lo, hi, max);
	}
	if let Some(&step) = TIME_STEPS.iter().find(|s| **s >= raw) {
		let origin = if step == 604_800.0 {
			4.0 * 86_400.0
		} else {
			0.0
		};
		let first = ((lo - origin) / step).ceil();
		return (0..=max)
			.map(|i| origin + (first + i as f64) * step)
			.take_while(|&t| t <= hi)
			.filter(|&t| t >= lo)
			.collect();
	}
	let months = raw / (30.44 * 86_400.0);
	let step = match MONTH_STEPS.iter().find(|m| f64::from(**m) >= months) {
		Some(m) => i64::from(*m),
		None => 12 * nice_step(months / 12.0).max(1.0) as i64,
	};
	let (y, m, _) = civil_from_days((lo / 86_400.0).floor() as i64);
	let first = (y * 12 + i64::from(m - 1)).div_euclid(step) * step;
	let mut ticks = Vec::new();
	// Allow for the partial first month and unequal month lengths. Bound
	// the candidates, not just the ticks that fall inside the range.
	for i in 0..=2 * max {
		let index = first + i as i64 * step;
		let (year, month) = (index.div_euclid(12), (index.rem_euclid(12) + 1) as u32);
		let t = days_from_civil(year, month, 1) as f64 * 86_400.0;
		if t > hi {
			break;
		}
		if t >= lo {
			ticks.push(t);
		}
	}
	ticks
}

/// Logarithmic axis ticks, including intermediate 2 and 5 for short spans.
pub fn log_ticks(lo: f64, hi: f64, max: usize) -> Vec<f64> {
	if !(lo > 0.0 && hi > lo && hi.is_finite()) {
		return Vec::new();
	}
	// Finite positive endpoints bound these exponents to -324..=309.
	let (a, b) = (lo.log10().floor() as i32, hi.log10().ceil() as i32);
	let decades = (b - a).max(1) as usize;
	let every = decades.div_ceil(max.max(1)).max(1);
	let mut ticks = Vec::new();
	for e in (a..=b).step_by(every) {
		// Multiply in the normal range first. At e = -324 the decade
		// alone rounds to zero, but five times that decade is visible.
		let subnormal = e < f64::MIN_10_EXP;
		let base = 10f64.powf(f64::from(if subnormal { e + 308 } else { e }));
		let mults: &[f64] = if decades < 3 {
			&[1.0, 2.0, 5.0]
		} else {
			&[1.0]
		};
		for m in mults {
			let v = if subnormal {
				base * m / 1e308
			} else {
				base * m
			};
			if v.is_finite() && v >= lo * (1.0 - 1e-9) && v <= hi * (1.0 + 1e-9) {
				ticks.push(v.clamp(lo, hi));
			}
		}
	}
	ticks.dedup();
	ticks
}

/// Value range for bars, defaulting to zero and the largest finite value.
pub fn domain(
	min: Option<f64>,
	max: Option<f64>,
	values: impl IntoIterator<Item = f64>,
) -> Option<(f64, f64)> {
	let lo = min.filter(|v| v.is_finite()).unwrap_or(0.0);
	let hi = max.filter(|v| v.is_finite()).unwrap_or_else(|| {
		values
			.into_iter()
			.filter(|v| v.is_finite())
			.fold(f64::NEG_INFINITY, f64::max)
	});
	(hi > lo).then_some((lo, hi))
}

/// Value range for a line, rounding inferred bounds outward with some headroom.
pub fn span(
	min: Option<f64>,
	max: Option<f64>,
	values: impl IntoIterator<Item = f64>,
) -> Option<(f64, f64)> {
	let (low, high) = values
		.into_iter()
		.filter(|v| v.is_finite())
		.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
	let lo = min
		.filter(|v| v.is_finite())
		.unwrap_or_else(|| if low < 0.0 { -nice(-low) } else { 0.0 });
	let hi = max
		.filter(|v| v.is_finite())
		.unwrap_or_else(|| if high > 0.0 { nice(high) } else { 0.0 });
	(hi > lo).then_some((lo, hi))
}

/// Round a positive value up to a convenient chart bound, with 5% headroom.
pub fn nice(v: f64) -> f64 {
	let v = v * 1.05;
	let e = 10f64.powf(v.log10().floor());
	let f = v / e;
	let step = [1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0]
		.into_iter()
		.find(|&s| f <= s + 1e-9)
		.unwrap_or(10.0);
	step * e
}

/// Normalized, clamped position of a value in a domain, or zero without one.
pub fn place(v: f64, domain: Option<(f64, f64)>) -> f64 {
	match domain {
		Some((lo, hi)) if v.is_finite() => ((v - lo) / (hi - lo)).clamp(0.0, 1.0),
		_ => 0.0,
	}
}

/// Normalized horizontal position of point `i` among `n` points.
pub fn at(i: usize, n: usize) -> f64 {
	let float = |i| f64::from(u32::try_from(i).unwrap_or(u32::MAX));
	if n < 2 { 0.5 } else { float(i) / float(n - 1) }
}

/// Indices of nonempty labels thinned evenly to at most `cap`.
pub fn ticks(labels: &[&str], cap: usize) -> Vec<usize> {
	let shown = labels.iter().filter(|l| !l.is_empty()).count();
	let step = shown.div_ceil(cap.max(1)).max(1);
	labels
		.iter()
		.enumerate()
		.filter(|(_, l)| !l.is_empty())
		.enumerate()
		.filter(|(k, _)| k % step == 0)
		.map(|(_, (i, _))| i)
		.collect()
}

/// SVG line and area paths for normalized points in a `w` by `h` box.
/// Missing points split runs; `base` is the area baseline in box units.
pub fn paths(pts: &[Option<DVec2>], w: f64, h: f64, base: f64) -> (String, String) {
	let (mut line, mut area) = (String::new(), String::new());
	let xy = |p: &DVec2| (p.x * w, (1.0 - p.y) * h);
	for run in pts.split(Option::is_none) {
		let mut points = run.iter().flatten().map(xy);
		let Some((x0, y0)) = points.next() else {
			continue;
		};
		let _ = write!(line, "M{x0:.1} {y0:.1}");
		if run.len() == 1 {
			line.push_str("h0.01");
			continue;
		}
		let _ = write!(area, "M{x0:.1} {base:.1}L{x0:.1} {y0:.1}");
		let mut xn = x0;
		for (x, y) in points {
			let _ = write!(line, "L{x:.1} {y:.1}");
			let _ = write!(area, "L{x:.1} {y:.1}");
			xn = x;
		}
		let _ = write!(area, "L{xn:.1} {base:.1}Z");
	}
	(line, area)
}

/// A simple bar meter, with an accessible name and a value in 0–1.
///
/// Its DOM is `div.kit-meter[role=meter] > div.kit-meter-fill`. The kit
/// stylesheet supplies its skin; the fill is revealed by a clip set from `--v`
/// (0–1), so value changes never relayout.
#[derive(Clone, Debug)]
pub struct Meter {
	value: f64,
	label: String,
	size:  MeterSize,
	level: Option<MeterLevel>,
}

impl Meter {
	/// Creates a meter named `label` with a value clamped to 0–1.
	pub fn new(label: &str, value: f64) -> Self {
		Self { value, label: label.to_owned(), size: MeterSize::default(), level: None }
	}

	/// Sets the meter's size.
	#[must_use]
	pub const fn size(mut self, size: MeterSize) -> Self {
		self.size = size;
		self
	}

	/// Sets its threshold severity.
	#[must_use]
	pub const fn level(mut self, level: MeterLevel) -> Self {
		self.level = Some(level);
		self
	}
}

/// Mounted meter and its fill element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeterHandle {
	/// Meter root.
	pub root: NodeId,
	/// Fill element.
	pub fill: NodeId,
}

impl MeterHandle {
	/// Updates the fill and accessible value. Nonfinite values are treated as
	/// zero.
	pub fn set_value(self, doc: &mut Document, value: f64) {
		self.set_value_in(doc, value);
	}

	/// [`Self::set_value`] against a document (the retained component's body).
	pub(crate) fn set_value_in(self, doc: &mut Document, value: f64) {
		let value = if value.is_finite() {
			value.clamp(0.0, 1.0)
		} else {
			0.0
		};
		doc.set_attr(self.root, "aria-valuenow", format!("{}", value * 100.0));
		doc.style(self.fill).var("--v", value);
	}
}

impl Handle for MeterHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl Meter {
	/// Writes `props` into `root`/`handle` (the one body mount and patch
	/// share).
	fn sync(doc: &mut Document, root: NodeId, handle: MeterHandle, props: &Meter) {
		doc.set_attr(root, "data-size", props.size.as_str());
		match props.level {
			Some(level) => doc.set_attr(root, "data-level", level.as_str()),
			None => doc.remove_attr(root, "data-level"),
		}
		doc.set_attr(root, "aria-label", props.label.clone());
		handle.set_value_in(doc, props.value);
	}
}

impl RetainedComponent for Meter {
	type Action = std::convert::Infallible;
	type Props<'a> = Meter;
	type State = MeterHandle;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("meter", &METER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Meter) -> (NodeId, MeterHandle) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "kit-meter");
		doc.set_attr(root, "role", "meter");
		doc.set_attr(root, "aria-valuemin", "0");
		doc.set_attr(root, "aria-valuemax", "100");
		let fill = doc.create(Tag::Div);
		doc.add_class(fill, "kit-meter-fill");
		doc.set_attr(fill, "part", "fill");
		doc.append(root, fill);
		doc.append(parent, root);
		let handle = MeterHandle { root, fill };
		Self::sync(doc, root, handle, &props);
		(root, handle)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut MeterHandle, props: Meter) {
		Self::sync(doc, root, *state, &props);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn padded_log_axes_keep_extreme_values_and_ticks_on_screen() {
		for data in [[0.01, 1e305], [f64::from_bits(1), f64::MAX], [1e-312, 1e-310], [f64::MAX; 2]] {
			let range @ [lo, hi] = padded(extent(data, true), true);
			assert!(0.0 < lo && lo <= data[0] && data[1] <= hi && hi.is_finite());
			let axis = Scale { range, log: true, from: 0.0, to: 400.0 };
			let ticks = log_ticks(lo, hi, 6);
			assert!(!ticks.is_empty() && ticks.len() <= 7, "{range:?}: {ticks:?}");
			assert!(ticks.is_sorted_by(|a, b| a < b));
			for v in ticks.into_iter().chain(data) {
				assert!((axis.from..=axis.to).contains(&axis.px(v)), "{range:?}: {v}");
			}
			let [a, b] = axis.zoomed(200.0, 2.0);
			assert!(a > 0.0 && a <= lo && hi <= b && b.is_finite());
		}
	}

	#[test]
	fn the_smallest_log_span_keeps_both_ticks_and_can_zoom_back_out() {
		let data = [f64::from_bits(1), f64::from_bits(2)];
		let range = padded(extent(data, true), true);
		assert_eq!(range, data);
		assert_eq!(log_ticks(range[0], range[1], 6), data);
		let axis = Scale { range, log: true, from: 0.0, to: 400.0 };
		let zoomed = Scale { range: axis.zoomed(axis.from, 0.5), ..axis };
		assert_eq!(zoomed.range, data);
		assert_eq!(data.map(|v| zoomed.px(v)), [axis.from, axis.to]);
		assert!(zoomed.zoomed(axis.from, 2.0)[1] > data[1]);
		assert_eq!(axis.panned(400.0), data);
	}

	#[test]
	fn log_ticks_keep_short_decades_and_exclude_overflowing_multiples() {
		assert_eq!(log_ticks(1.0, 20.0, 6), [1.0, 2.0, 5.0, 10.0, 20.0]);
		assert_eq!(log_ticks(1e308, f64::MAX, 6), [1e308]);
		assert!(log_ticks(0.01, f64::INFINITY, 6).is_empty());
		assert!(log_ticks(f64::NAN, 10.0, 6).is_empty());
	}

	#[test]
	fn time_ticks_align_to_weeks_and_leap_year_months() {
		const DAY: f64 = 86_400.0;
		assert_eq!(time_ticks(0.0, 14.0 * DAY, 2), [4.0 * DAY, 11.0 * DAY]);
		let date = |month, day| days_from_civil(2024, month, day) as f64 * DAY;
		assert_eq!(time_ticks(date(1, 20), date(4, 2), 4), [date(2, 1), date(3, 1), date(4, 1)]);
		assert_eq!(time_ticks(-0.5, 0.5, 2), [-0.5, 0.0, 0.5]);
	}

	#[test]
	fn time_ticks_bound_calendar_arithmetic_and_sampling() {
		for (lo, hi) in [(8e23, 9e23), (-9e23, -8e23), (0.0, f64::INFINITY)] {
			assert!(time_ticks(lo, hi, 6).is_empty());
		}
		// Even an interval wider than u32::MAX months aligns to year zero.
		assert_eq!(time_ticks(-9e15, 9e15, 2), [days_from_civil(0, 1, 1) as f64 * 86_400.0]);
		let ticks = time_ticks(0.0, 3600.0, usize::MAX);
		assert_eq!((ticks.first(), ticks.last()), (Some(&0.0), Some(&3600.0)));
		assert!(ticks.len() <= MAX_INTERVALS + 1 && ticks.is_sorted_by(|a, b| a < b));
		assert!(time_ticks(0.0, f64::from_bits(1), 2).is_empty());
	}

	#[test]
	fn part_gaps_follow_the_inherited_width_without_scaling_it_to_the_part() {
		let mut ui = Document::new();
		let track = ui.root();
		let part = ui.create(Tag::Div);
		ui.append(track, part);
		// The middle half of a 400px bar: the two marks land at 50 and
		// 150px within the part, regardless of the order they were sent in.
		let mask = gap_mask([0.625, 0.375], 0.25, 0.5, "--gap", Length::Px(14.0)).unwrap();
		ui.style(part).bind(css::Property::MaskImage, mask);
		let edges = |ui: &mut Document| {
			ui.resolve_styles(part);
			let style = &ui.node(part).style().computed;
			let css::Value::Images(images) = style.get(css::Property::MaskImage) else {
				panic!("missing gap mask");
			};
			let Image::Linear(gradient) = &images[0] else {
				panic!("expected a linear mask")
			};
			let cx = css::LengthContext { percent_base: 200.0, ..Default::default() };
			gradient
				.stops
				.iter()
				.filter(|s| s.color == Rgba::TRANSPARENT)
				.map(|s| s.position.as_ref().unwrap().resolve(&cx))
				.collect::<Vec<_>>()
		};
		assert_eq!(edges(&mut ui), [43.0, 57.0, 143.0, 157.0]);
		ui.style(track).var("--gap", Length::Px(8.0));
		assert_eq!(edges(&mut ui), [46.0, 54.0, 146.0, 154.0]);
	}
}
