//! Terminal-clocked numbers (`docs/src/elements/motion.md`): `elapsed`
//! timers and easing `rate`s.
//!
//! Spinners and shimmer are CSS keyframes on the
//! document clock; these two change text, so [`crate::View::tick`] drives
//! them.
//!
//! Time travels as ages: a timer's start is `now − age`, where `age` is the
//! sent age advanced by the screen clock since that age arrived
//! (`Node::age_at`, `Node::nested_age_at`), so redraws, daemon replay and
//! late mounting stay exact. A negative age is a countdown ending that many
//! milliseconds after it arrived.
//!
//! A view's timers ([`Timers`]) are formatted only when their text can
//! change: the step a timer shows (its value in whole periods) is kept per
//! element, and a tick before the earliest [`Timer::due`] does nothing.

use std::ops::{Deref, DerefMut};

use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_ui::{Document, NodeId};

/// How an `elapsed` timer reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
	/// `12.3s`, `4m 05s`, `1h 02m`.
	#[default]
	Short,
	/// `0:12`, `4:05`, `1:02:03`.
	Clock,
	/// `12.3s`, `2m12s`, `1h5m`, `3d2h`: omp's `formatDuration`, so a picker's
	/// running `elapsed` fact reads as the settled ones it sends as text.
	Duration,
	/// `32s`, `7m`, `2h`, `26h`: the largest unit alone, for a line with no
	/// room for two (the tray's tight cards, [`crate::tray`]). Never sent:
	/// a kind asks for it on its own `elapsed` nodes (`kinds::motion::
	/// reformat`).
	Brief,
}

impl Format {
	/// Parses the wire value; unknown values read as `Short`.
	pub fn parse(value: Option<&str>) -> Self {
		if value == Some("clock") {
			Self::Clock
		} else {
			Self::Short
		}
	}
}

/// `ms` milliseconds as `format` (negative counts as zero).
pub fn format(ms: f64, format: Format) -> String {
	let ms = if ms.is_finite() { ms.max(0.0) } else { 0.0 };
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "non-negative, far below 2^53"
	)]
	let secs = (ms / 1000.0).floor() as u64;
	let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
	match format {
		Format::Short | Format::Duration if secs < 60 => {
			// Tenths, truncated so the display never runs ahead of time.
			let tenths = (ms / 100.0).floor() / 10.0;
			tr!("clock.tenths", seconds = format!("{tenths:.1}"))
		},
		Format::Short if h == 0 => {
			tr!("clock.short_minutes", minutes = m, seconds = format!("{s:02}"))
		},
		Format::Short => tr!("clock.short_hours", hours = h, minutes = format!("{m:02}")),
		Format::Clock if h == 0 => format!("{m}:{s:02}"),
		Format::Clock => format!("{h}:{m:02}:{s:02}"),
		Format::Brief if secs < 60 => tr!("clock.seconds", value = s),
		Format::Brief if h == 0 => tr!("clock.minutes", value = m),
		Format::Brief => tr!("clock.hours", value = h),
		Format::Duration => {
			// The two largest units, the smaller left out when zero.
			match (h / 24, h % 24, s, m) {
				(0, 0, 0, _) => tr!("clock.minutes", value = m),
				(0, 0, ..) => tr!("clock.duration_minutes", minutes = m, seconds = s),
				(0, h, _, 0) => tr!("clock.hours", value = h),
				(0, h, ..) => tr!("clock.duration_hours", hours = h, minutes = m),
				(d, 0, ..) => tr!("clock.days", value = d),
				(d, h, ..) => tr!("clock.duration_days", days = d, hours = h),
			}
		},
	}
}

/// How often a timer showing `ms` in `format` changes its text (ms).
pub const fn period(ms: f64, format: Format) -> f64 {
	match format {
		Format::Short | Format::Duration if ms < 60_000.0 => 100.0,
		Format::Duration if ms >= 86_400_000.0 => 3_600_000.0,
		Format::Duration if ms >= 3_600_000.0 => 60_000.0,
		Format::Brief if ms >= 3_600_000.0 => 3_600_000.0,
		Format::Brief if ms >= 60_000.0 => 60_000.0,
		_ => 1000.0,
	}
}

/// One `elapsed` node's clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timer {
	/// Document time the count started (`now − age`), or the time a
	/// countdown ends.
	pub anchor:    f64,
	/// Counting down to `anchor` instead of up from it.
	pub countdown: bool,
	/// Frozen at this many ms (`stopped`).
	pub stopped:   Option<f64>,
	/// Display format.
	pub format:    Format,
}

impl Timer {
	/// A timer whose age is `age` ms at document time `now`; a negative age
	/// counts down.
	pub fn new(now: f64, age: f64, stopped: Option<f64>, format: Format) -> Self {
		Self { anchor: now - age, countdown: age < 0.0, stopped, format }
	}

	/// The same timer as a countdown: one whose age has passed zero (it was
	/// sent negative and has since ended) shows zero rather than counting up.
	pub const fn counting_down(self) -> Self {
		Self { countdown: true, ..self }
	}

	/// The milliseconds shown at `now`.
	pub fn value(&self, now: f64) -> f64 {
		if let Some(stopped) = self.stopped {
			return stopped;
		}
		if self.countdown {
			self.anchor - now
		} else {
			now - self.anchor
		}
	}

	/// The text shown at `now`.
	pub fn text(&self, now: f64) -> String {
		format(self.value(now), self.format)
	}

	/// Whether the text at `now` changes faster than once a second (tenths).
	pub fn fast(&self, now: f64) -> bool {
		period(self.value(now).max(0.0), self.format) < 1000.0
	}

	/// The step shown at `now`: the period the text changes by (its bits)
	/// and the value in whole periods. The text is a function of the step:
	/// equal steps read the same.
	fn step(&self, now: f64) -> (u64, i64) {
		let value = self.value(now);
		let period = period(value.max(0.0), self.format);
		#[expect(clippy::cast_possible_truncation, reason = "whole periods of ms ages")]
		let index = (value / period).floor() as i64;
		(period.to_bits(), index)
	}

	/// When the text next changes after `now`, `None` when it never does
	/// (stopped, or a finished countdown).
	pub fn due(&self, now: f64) -> Option<f64> {
		if self.stopped.is_some() {
			return None;
		}
		let shown = self.value(now);
		if self.countdown && shown <= 0.0 {
			return None;
		}
		let period = period(shown.max(0.0), self.format);
		let into = shown.max(0.0) % period;
		let wait = if self.countdown && into > 0.0 {
			into
		} else {
			period - into
		};
		Some(now + wait)
	}
}

/// What a tick last wrote to a timer's element.
struct Shown {
	/// The step it showed ([`Timer::step`]).
	step: (u64, i64),
	/// The text written.
	text: String,
}

/// A view's mounted `elapsed` timers by node id: element and clock
/// ([`crate::View::tick`] advances them).
///
/// A tick formats a timer only once the step it shows moved, and writes it
/// only when the text changed; before the earliest [`Timer::due`] it does
/// nothing at all. Any mutable access (mounting, retiming or dropping a
/// timer) forgets both, so the next tick checks every timer against its
/// element's text again.
#[derive(Default)]
pub struct Timers {
	/// The timers.
	map:       HashMap<String, (NodeId, Timer)>,
	/// What the last ticks wrote, by element.
	shown:     HashMap<NodeId, Shown>,
	/// No text changes before this document time (infinite: none ever);
	/// `None` until a tick finds it.
	next:      Option<f64>,
	/// Texts formatted by [`Self::tick`].
	#[cfg(test)]
	formatted: usize,
}

impl Deref for Timers {
	type Target = HashMap<String, (NodeId, Timer)>;

	fn deref(&self) -> &Self::Target {
		&self.map
	}
}

impl DerefMut for Timers {
	/// Mutable access may change any timer: the next tick checks them all.
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.shown.clear();
		self.next = None;
		&mut self.map
	}
}

impl Timers {
	/// Writes each timer's text at `now` where it changed (and its
	/// `sf-fast` class with it); returns when a text next changes, `None`
	/// when none ever does.
	#[cfg(test)]
	pub(crate) fn tick(&mut self, ui: &mut Document, now: f64) -> Option<f64> {
		self.tick_with(ui, now, false, None)
	}

	/// [`Self::tick`] with optional blurred coarse tenths (`coarse_tenths`:
	/// aligns fast tenths wakes to the shared 1000 ms document grid while
	/// preserving whole-second clock boundaries and countdown completion) and
	/// optional subtree scoping (`only_under`: when a modal sheet in `layer`
	/// covers `main` and `dock`, keeps the sheet's own timers live while
	/// suspending timers behind it).
	pub(crate) fn tick_with(
		&mut self,
		ui: &mut Document,
		now: f64,
		coarse_tenths: bool,
		only_under: Option<NodeId>,
	) -> Option<f64> {
		if let Some(next) = self.next
			&& now < next
		{
			return next.is_finite().then_some(next);
		}
		let mut next = f64::INFINITY;
		let shared_second = ((now / 1000.0).floor() + 1.0) * 1000.0;
		for (el, timer) in self.map.values() {
			if let Some(scope) = only_under
				&& !ui.ancestors(*el).any(|a| a == scope)
			{
				continue;
			}
			let step = timer.step(now);
			let seen = self.shown.get(el);
			if seen.is_none_or(|s| s.step != step) {
				#[cfg(test)]
				{
					self.formatted += 1;
				}
				let text = timer.text(now);
				let same = match seen {
					Some(s) => s.text == text,
					None => ui.text_content(*el) == text,
				};
				// Only a change of period can cross the tenths cutoff. A first
				// sight paints even when the text was written beforehand.
				if seen.is_none_or(|s| s.step.0 != step.0) {
					crate::kinds::motion::elapsed_paint(ui, *el, timer, now);
				}
				if !same {
					ui.set_frame_text(*el, &text);
				}
				self.shown.insert(*el, Shown { step, text });
			}
			if let Some(t) = timer.due(now) {
				let t = if coarse_tenths && timer.fast(now) {
					if timer.countdown {
						shared_second.min(timer.anchor).max(t)
					} else {
						shared_second.max(t)
					}
				} else {
					t
				};
				next = next.min(t);
			}
		}
		self.next = Some(next);
		next.is_finite().then_some(next)
	}

	/// Clears the cached next wake time (e.g. when focus returns and tenths
	/// resolution should resume immediately).
	pub(crate) const fn reset_wake(&mut self) {
		self.next = None;
	}
}

/// How long a `rate` eases to a new value (ms).
pub const RATE_MS: f64 = 420.0;

/// A `rate` value easing from the last shown value to the latest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
	/// Value when the ease started.
	pub from:  f64,
	/// Target value.
	pub to:    f64,
	/// Document time the ease started.
	pub start: f64,
}

impl Rate {
	/// A rate showing `value` at once.
	pub const fn at(value: f64, now: f64) -> Self {
		Self { from: value, to: value, start: now - RATE_MS }
	}

	/// Retargets to `value`, easing from what is shown at `now`.
	pub fn retarget(&mut self, value: f64, now: f64) {
		self.from = self.value(now);
		self.to = value;
		self.start = now;
	}

	/// The value shown at `now` (ease-out cubic).
	pub fn value(&self, now: f64) -> f64 {
		let t = ((now - self.start) / RATE_MS).clamp(0.0, 1.0);
		let eased = 1.0 - (1.0 - t).powi(3);
		self.from + (self.to - self.from) * eased
	}

	/// Whether the ease is still running at `now`.
	pub fn moving(&self, now: f64) -> bool {
		now - self.start < RATE_MS && (self.to - self.from).abs() > f64::EPSILON
	}
}

/// A rate's number as shown: one decimal below 100, whole numbers above.
pub fn rate_text(value: f64, unit: &str) -> String {
	let precision = usize::from(value.abs() < 100.0);
	if unit.is_empty() {
		format!("{value:.precision$}")
	} else {
		format!("{value:.precision$} {unit}")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn short_format_steps_from_tenths_to_minutes_to_hours() {
		assert_eq!(format(0.0, Format::Short), "0.0s");
		assert_eq!(format(12_345.0, Format::Short), "12.3s");
		assert_eq!(format(59_999.0, Format::Short), "59.9s");
		assert_eq!(format(60_000.0, Format::Short), "1m 00s");
		assert_eq!(format(245_000.0, Format::Short), "4m 05s");
		assert_eq!(format(3_725_000.0, Format::Short), "1h 02m");
	}

	#[test]
	fn duration_format_reads_as_omps_format_duration() {
		assert_eq!(format(12_345.0, Format::Duration), "12.3s");
		assert_eq!(format(132_000.0, Format::Duration), "2m12s");
		assert_eq!(format(120_000.0, Format::Duration), "2m");
		assert_eq!(format(496_000.0, Format::Duration), "8m16s");
		assert_eq!(format(3_900_000.0, Format::Duration), "1h5m");
		assert_eq!(format(7_200_000.0, Format::Duration), "2h");
		assert_eq!(format(266_400_000.0, Format::Duration), "3d2h");
		// Past the hour the text changes by the minute, past the day by the hour.
		let t = Timer::new(0.0, 3_630_000.0, None, Format::Duration);
		assert_eq!(t.due(0.0), Some(30_000.0));
		assert_eq!(period(90_000_000.0, Format::Duration), 3_600_000.0);
	}

	#[test]
	fn brief_format_shows_the_largest_unit_alone() {
		assert_eq!(format(59_900.0, Format::Brief), "59s");
		assert_eq!(format(60_000.0, Format::Brief), "1m");
		assert_eq!(format(3_599_000.0, Format::Brief), "59m");
		assert_eq!(format(3_600_000.0, Format::Brief), "1h");
		assert_eq!(format(93_600_000.0, Format::Brief), "26h");
		// It changes once a second under a minute, once a minute under an
		// hour, once an hour after; a stopped one never.
		let t = Timer::new(0.0, 12_300.0, None, Format::Brief);
		assert_eq!(t.due(0.0), Some(700.0));
		assert!(!t.fast(0.0));
		let t = Timer::new(0.0, 90_000.0, None, Format::Brief);
		assert_eq!(t.due(0.0), Some(30_000.0));
		let t = Timer::new(0.0, 3_630_000.0, None, Format::Brief);
		assert_eq!(t.due(0.0), Some(3_570_000.0));
		let stopped = Timer::new(0.0, 7_800_000.0, Some(7_800_000.0), Format::Brief);
		assert_eq!(stopped.text(99_000.0), "2h");
		assert_eq!(stopped.due(99_000.0), None);
	}

	#[test]
	fn clock_format_and_negative_values_read_as_zero() {
		assert_eq!(format(12_000.0, Format::Clock), "0:12");
		assert_eq!(format(3_723_000.0, Format::Clock), "1:02:03");
		assert_eq!(format(-5.0, Format::Clock), "0:00");
		assert_eq!(format(f64::NAN, Format::Short), "0.0s");
	}

	#[test]
	fn timers_count_up_from_their_age_and_freeze_when_stopped() {
		let t = Timer::new(10_000.0, 2_500.0, None, Format::Short);
		assert_eq!(t.text(10_000.0), "2.5s");
		assert_eq!(t.text(11_000.0), "3.5s");
		assert_eq!(t.due(11_000.0), Some(11_100.0));
		let stopped = Timer::new(10_000.0, 2_500.0, Some(1_840.0), Format::Short);
		assert_eq!(stopped.text(99_000.0), "1.8s");
		assert_eq!(stopped.due(99_000.0), None);
	}

	#[test]
	fn a_negative_age_counts_down_and_stops_at_zero() {
		let t = Timer::new(0.0, -90_000.0, None, Format::Clock);
		assert_eq!(t.text(0.0), "1:30");
		assert_eq!(t.text(30_000.0), "1:00");
		assert_eq!(t.text(95_000.0), "0:00");
		assert_eq!(t.due(95_000.0), None);
		assert!(
			t.due(30_500.0)
				.is_some_and(|d| d > 30_500.0 && d <= 31_000.0)
		);
	}

	#[test]
	fn a_running_timer_is_formatted_at_its_change_rate_not_per_frame() {
		let mut ui = Document::new();
		let el = ui.create(stencil_ui::Tag::Span);
		let body = ui.body();
		ui.append(body, el);
		let mut timers = Timers::default();
		timers.insert("t".into(), (el, Timer::new(0.0, 0.0, None, Format::Short)));
		let mut wakes = Vec::new();
		// 63 frames at 60 Hz over 992 ms: the tenths change 9 times.
		for frame in 0..63 {
			let now = f64::from(frame) * 16.0;
			wakes.push(timers.tick(&mut ui, now));
		}
		assert_eq!(timers.formatted, 10, "the first tick and one per tenth");
		assert_eq!(ui.text_content(el), "0.9s");
		assert_eq!(wakes[0], Some(100.0), "the next tenth wakes the view");
		assert_eq!(wakes[62], Some(1000.0));
		// Mounting another timer checks them all again, once.
		let stopped = ui.create(stencil_ui::Tag::Span);
		ui.append(body, stopped);
		let timer = Timer::new(992.0, 0.0, Some(1840.0), Format::Short);
		timers.insert("u".into(), (stopped, timer));
		assert_eq!(timers.tick(&mut ui, 992.0), Some(1000.0));
		assert_eq!(ui.text_content(stopped), "1.8s");
		assert_eq!(timers.formatted, 12);
		timers.tick(&mut ui, 1000.0);
		assert_eq!(timers.formatted, 13, "the stopped timer is not formatted again");
	}

	#[test]
	fn blurred_timers_align_tenths_to_shared_grid_without_delaying_clocks_or_countdowns() {
		let mut ui = Document::new();
		let body = ui.body();
		let fast_a = ui.create(stencil_ui::Tag::Span);
		let fast_b = ui.create(stencil_ui::Tag::Span);
		ui.append(body, fast_a);
		ui.append(body, fast_b);

		// Two staggered blurred views share the exact same 1000 ms document grid.
		let mut timers_a = Timers::default();
		timers_a.insert("a".into(), (fast_a, Timer::new(0.0, 0.0, None, Format::Short)));
		let mut timers_b = Timers::default();
		timers_b.insert("b".into(), (fast_b, Timer::new(250.0, 0.0, None, Format::Short)));
		assert_eq!(timers_a.tick_with(&mut ui, 150.0, true, None), Some(1000.0));
		assert_eq!(timers_b.tick_with(&mut ui, 420.0, true, None), Some(1000.0));
		assert_eq!(timers_a.tick_with(&mut ui, 500.0, true, None), Some(1000.0));
		assert_eq!(timers_a.formatted, 1, "intermediate ticks before 1000 ms skip reformatting");

		// On refocus, reset_wake resumes 100 ms tenths cadence immediately.
		timers_a.reset_wake();
		assert_eq!(timers_a.tick_with(&mut ui, 550.0, false, None), Some(600.0));
		assert_eq!(ui.text_content(fast_a), "0.5s");

		// A blurred Format::Clock countdown with 200 ms left finishes on time
		// rather than waiting another 800 ms.
		let clock_el = ui.create(stencil_ui::Tag::Span);
		ui.append(body, clock_el);
		let mut clock_timers = Timers::default();
		clock_timers.insert("c".into(), (clock_el, Timer::new(100.0, -200.0, None, Format::Clock)));
		assert_eq!(clock_timers.tick_with(&mut ui, 100.0, true, None), Some(300.0));
		assert_eq!(clock_timers.tick_with(&mut ui, 300.0, true, None), None);
		assert_eq!(ui.text_content(clock_el), "0:00");

		// A blurred Format::Short countdown with 250 ms left also finishes at
		// anchor.
		let short_cd = ui.create(stencil_ui::Tag::Span);
		ui.append(body, short_cd);
		let mut short_timers = Timers::default();
		short_timers.insert("s".into(), (short_cd, Timer::new(100.0, -250.0, None, Format::Short)));
		assert_eq!(short_timers.tick_with(&mut ui, 100.0, true, None), Some(350.0));
		assert_eq!(short_timers.tick_with(&mut ui, 350.0, true, None), None);
		assert_eq!(ui.text_content(short_cd), "0.0s");
	}

	#[test]
	fn covered_timers_suspend_background_region_while_modal_layer_keeps_ticking() {
		let mut ui = Document::new();
		let body = ui.body();
		let main = ui.create(stencil_ui::Tag::Div);
		let layer = ui.create(stencil_ui::Tag::Div);
		ui.append(body, main);
		ui.append(body, layer);

		let bg_el = ui.create(stencil_ui::Tag::Span);
		let picker_el = ui.create(stencil_ui::Tag::Span);
		ui.append(main, bg_el);
		ui.append(layer, picker_el);

		let mut timers = Timers::default();
		timers.insert("bg".into(), (bg_el, Timer::new(0.0, 0.0, None, Format::Short)));
		timers.insert("picker".into(), (picker_el, Timer::new(0.0, 0.0, None, Format::Short)));

		// Initial uncovered tick writes both.
		assert_eq!(timers.tick_with(&mut ui, 0.0, false, None), Some(100.0));
		assert_eq!(ui.text_content(bg_el), "0.0s");
		assert_eq!(ui.text_content(picker_el), "0.0s");

		// Modal sheet in `layer` covers `main`: picker timer advances normally
		// while background timer stays frozen.
		timers.reset_wake();
		assert_eq!(timers.tick_with(&mut ui, 300.0, false, Some(layer)), Some(400.0));
		assert_eq!(ui.text_content(picker_el), "0.3s", "visible modal picker timer keeps ticking");
		assert_eq!(ui.text_content(bg_el), "0.0s", "covered background timer stays suspended");

		// Closing the sheet resumes the background timer on the next tick.
		timers.reset_wake();
		assert_eq!(timers.tick_with(&mut ui, 500.0, false, None), Some(600.0));
		assert_eq!(ui.text_content(bg_el), "0.5s");
		assert_eq!(ui.text_content(picker_el), "0.5s");
	}

	#[test]
	fn a_timer_whose_text_was_written_before_registration_still_paints_fast() {
		let mut ui = Document::new();
		let el = ui.create(stencil_ui::Tag::Span);
		let body = ui.body();
		ui.append(body, el);
		let timer = Timer::new(0.0, 0.0, None, Format::Short);
		ui.set_text(el, &timer.text(0.0));
		let mut timers = Timers::default();
		timers.insert("t".into(), (el, timer));
		timers.tick(&mut ui, 0.0);
		assert!(ui.has_class(el, "sf-fast"));
		timers.tick(&mut ui, 150.0);
		assert_eq!(ui.text_content(el), "0.1s");
		assert!(ui.has_class(el, "sf-fast"));
	}

	#[test]
	fn timers_crossing_the_tenths_cutoff_share_the_frame_cascade() {
		use stencil_effects::glyph::DocumentGlyphEffects;
		use stencil_ui::{Tag, css::Property};

		<stencil_effects::Effects as stencil_ui::Plugin>::register();
		let mut ui = Document::new();
		stencil_theme_geist::GEIST
			.register_fonts(&mut ui.fonts)
			.expect("the Geist faces parse");
		ui.set_viewport(800.0, 800.0, 1.0);
		assert!(
			ui.add_sheet(
				"clocks.css",
				"div { -stencil-text-effect: numeric; -stencil-text-duration: 320ms }
				 div.sf-fast { -stencil-text-effect: none; opacity: .5 }"
			)
			.is_empty()
		);
		let mut timers = Timers::default();
		for id in 0..16 {
			let el = ui.create(Tag::Div);
			ui.append(ui.body(), el);
			let age = if id % 2 == 0 { 59_900.0 } else { -60_000.0 };
			timers.insert(id.to_string(), (el, Timer::new(0.0, age, None, Format::Short)));
		}
		timers.tick(&mut ui, 0.0);
		ui.update(0.0);
		timers.tick(&mut ui, 100.0);
		for (el, timer) in timers.values() {
			assert_eq!(ui.text_content(*el), timer.text(100.0));
			let opacity = ui.node(*el).style().computed.number(Property::Opacity);
			assert_eq!(opacity, Some(if timer.countdown { 1.0 } else { 0.5 }), "not yet cascaded");
		}
		ui.update(100.0);
		for (el, timer) in timers.values() {
			assert_eq!(ui.has_class(*el, "sf-fast"), timer.countdown);
			assert_eq!(ui.glyph_effects_active(*el), !timer.countdown, "only whole seconds roll");
		}
	}

	#[test]
	fn rates_ease_toward_new_values_without_jumping() {
		let mut r = Rate::at(10.0, 0.0);
		r.retarget(20.0, 1_000.0);
		assert!((r.value(1_000.0) - 10.0).abs() < 1e-9);
		let mid = r.value(1_000.0 + RATE_MS / 2.0);
		assert!(mid > 15.0 && mid < 20.0);
		assert!((r.value(1_000.0 + RATE_MS) - 20.0).abs() < 1e-9);
		// Retargeting mid-ease starts from what is shown.
		r.retarget(0.0, 1_000.0 + RATE_MS / 2.0);
		assert!((r.value(1_000.0 + RATE_MS / 2.0) - mid).abs() < 1e-9);
		assert_eq!(rate_text(42.26, "tok/s"), "42.3 tok/s");
		assert_eq!(rate_text(1234.4, ""), "1234");
	}
}
