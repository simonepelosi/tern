//! The Load average widget's card: what the three numbers in the bar mean on
//! the meters' host (the focused pane's: this machine or a remote one).
//!
//! A load average counts the work that wants a core (running, or ready and
//! waiting), so it only reads against the core count: the card scales
//! everything to it.
//!
//! - The head names the machine's cores; the hero is the last minute's load
//!   with its trend (the last minute against the last 15: rising, falling,
//!   steady), its share of every core busy, and one plain sentence saying what
//!   that means here (light, comfortable, busy, saturated, overloaded).
//! - A graph of the 1-minute load over the samples the bar keeps, under a
//!   dashed line where every core would be busy.
//! - The 1, 5 and 15-minute averages side by side, each a gauge that fills at
//!   the core count and warns past 70%, alarms past 100%.
//! - Right now: the processor's use, and the processes, threads and running
//!   threads the scheduler juggles where the OS tells them cheaply
//!   ([`stencil_procs::Tasks`]).
//! - The next step: Show processes opens a task-manager block sorted by CPU, to
//!   find what makes the load.
//!
//! Everything comes from the meters' samples (`Feeds::vitals`), which the
//! bar takes anyway; the card samples nothing itself. Where the OS keeps no
//! load average (Windows) it says so.

use std::rc::Rc;

use stencil_i18n::tr;
use stencil_math::{DSize, DVec2};
use stencil_procs::{Tasks, Vitals};
use stencil_ui::{Document, NodeId, ui};
use tern_icons::Icon;

use super::Card;
use crate::{
	view::widgets::{draw::SPAN, face::Cx},
	widgets::Builtin,
};

/// The graph's box in px: the card's width less its padding, by its height.
const GRAPH: DSize = DSize::new(272.0, 44.0);

/// The share of every core busy past which a gauge warns.
const WARN: f64 = 0.7;
/// The share past which it alarms: more work than cores.
const BAD: f64 = 1.0;

/// The Load average widget's card.
pub fn card() -> Box<dyn Card> {
	Box::new(LoadCard::default())
}

/// What the card shows.
#[derive(PartialEq)]
enum Model {
	/// No sample yet.
	Waiting,
	/// The OS keeps no load average.
	Unsupported,
	/// The load, and what goes with it.
	Ready(Ready),
}

/// The load and what goes with it.
#[derive(PartialEq)]
struct Ready {
	/// Logical CPUs (at least 1).
	cores:   usize,
	/// The 1, 5 and 15-minute averages now.
	load:    [f64; 3],
	/// The 1-minute average of each sample the bar keeps, oldest first.
	history: Rc<[f64]>,
	/// Seconds those samples span.
	span:    u64,
	/// CPU use now, 0–100.
	cpu:     f32,
	/// The scheduler's counts, where known.
	tasks:   Option<Tasks>,
}

impl Model {
	/// What the samples `history` (oldest first) say.
	fn of(history: &std::collections::VecDeque<Vitals>, previous: Option<&Self>) -> Self {
		let Some(now) = history.back() else {
			return Self::Waiting;
		};
		let Some(load) = now.load else {
			return Self::Unsupported;
		};
		let samples = history.iter().filter_map(|v| v.load.map(|[one, ..]| one));
		let history = match previous {
			Some(Self::Ready(r)) if r.history.iter().copied().eq(samples.clone()) => {
				Rc::clone(&r.history)
			},
			_ => samples.collect(),
		};
		let every = super::super::feeds::EVERY.as_secs();
		Self::Ready(Ready {
			cores: now.cores.max(1),
			load,
			span: history.len() as u64 * every,
			history,
			cpu: now.cpu,
			tasks: now.tasks,
		})
	}
}

/// Where the load heads: the last minute against the last 15.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trend {
	/// Clearly above.
	Rising,
	/// Clearly below.
	Falling,
	/// Within a band of the 15-minute average.
	Steady,
}

impl Trend {
	/// The trend from the 1-minute average `one` against the 15-minute
	/// `fifteen` on `cores` cores: a difference counts past a tenth of the
	/// 15-minute load, or a fiftieth of the cores, or 0.05, whichever is
	/// most.
	const fn of(one: f64, fifteen: f64, cores: usize) -> Self {
		let band = (fifteen * 0.1).max(cores as f64 * 0.02).max(0.05);
		if one - fifteen > band {
			Self::Rising
		} else if fifteen - one > band {
			Self::Falling
		} else {
			Self::Steady
		}
	}

	/// Its word.
	fn word(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Rising => tr!("widgets.cards_load.rising"),
			Self::Falling => tr!("widgets.cards_load.falling"),
			Self::Steady => tr!("widgets.cards_load.steady"),
		}
	}

	/// `data-trend`.
	const fn code(self) -> &'static str {
		match self {
			Self::Rising => "up",
			Self::Falling => "down",
			Self::Steady => "flat",
		}
	}
}

/// `data-level` for a share of every core busy.
const fn level(share: f64) -> Option<&'static str> {
	if share >= BAD {
		Some("bad")
	} else if share >= WARN {
		Some("warn")
	} else {
		None
	}
}

/// What `load` means on `cores` cores, in a word and a sentence.
fn verdict(load: f64, cores: usize) -> (std::borrow::Cow<'static, str>, String) {
	let share = load / cores as f64;
	if share < 0.25 {
		(
			tr!("widgets.cards_load.light"),
			tr!(
				"widgets.cards_load.most_of_the_cores_sit_idle",
				cores = stencil_i18n::Arg::display(&cores),
			),
		)
	} else if share < WARN {
		let busy = (load.round() as usize).max(1);
		(
			tr!("widgets.cards_load.comfortable"),
			tr!(
				"widgets.cards_load.work_for_about_of_cores_with_room_to_spare",
				busy = stencil_i18n::Arg::display(&busy),
				cores = stencil_i18n::Arg::display(&cores),
			),
		)
	} else if share < BAD {
		(
			tr!("widgets.cards_load.busy"),
			tr!("widgets.cards_load.work_for_nearly_every_core_little_headroom_left").into_owned(),
		)
	} else if share < 1.5 {
		(
			tr!("widgets.cards_load.saturated"),
			tr!("widgets.cards_load.more_work_than_cores_some_of_it_waits_its_turn").into_owned(),
		)
	} else {
		(
			tr!("widgets.cards_load.overloaded"),
			tr!(
				"widgets.cards_load.the_work_the_cores_can_run_everything_slows_down",
				share = format!("{:.1}", share),
			),
		)
	}
}

/// A load average as the card writes it: two decimals, fewer once it grows.
fn figure(load: f64) -> String {
	if load >= 100.0 {
		format!("{load:.0}")
	} else if load >= 10.0 {
		format!("{load:.1}")
	} else {
		format!("{load:.2}")
	}
}

/// `n` with thin groups of thousands: `3,412`.
fn grouped(n: u32) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i) % 3 == 0 {
			out.push(',');
		}
		out.push(c);
	}
	out
}

/// The graph of `history` (1-minute loads, oldest first, the newest on the
/// right edge, [`SPAN`] samples across) on `cores` cores: its line and area
/// paths, and the y (px) of the line where every core is busy. The scale
/// tops out a little above the cores or the busiest sample.
fn graph(history: &[f64], cores: usize) -> (String, String, f64) {
	let DSize { w, h } = GRAPH;
	let n = history.len().min(SPAN);
	let peak = history.iter().copied().fold(0.0, f64::max);
	let top = (cores as f64).max(peak) * 1.12;
	let y = |load: f64| (1.0 + (load / top).clamp(0.0, 1.0) * (h - 2.0)) / h;
	let points: Vec<_> = history[history.len() - n..]
		.iter()
		.enumerate()
		.map(|(i, &load)| Some(DVec2::new(stencil_kit::meter::at(SPAN - n + i, SPAN), y(load))))
		.collect();
	let (line, area) = stencil_kit::meter::paths(&points, w, h, h);
	(line, area, (1.0 - y(cores as f64)) * h)
}

/// The last load sample and its history, shared by the card's sections.
#[derive(Default)]
struct LoadCard {
	model: Option<Model>,
}

impl Card for LoadCard {
	fn read(&mut self, cx: &Cx<'_>) -> bool {
		let model = Model::of(&cx.app.widgets.feeds.vitals, self.model.as_ref());
		if self.model.as_ref() == Some(&model) {
			return false;
		}
		self.model = Some(model);
		true
	}

	fn paint(&mut self, doc: &mut Document, body: NodeId) {
		let Some(model) = &self.model else { return };
		let every = super::super::feeds::EVERY.as_secs();
		ui!(patch doc, body =>
			<div>
				<div class="wgc-head">
					<span class="wgc-ico" aria-hidden="true"><i:{Builtin::Load.icon()}/></span>
					<span class="wgc-title">{tr!("widgets.cards_load.load_average")}</span>
					<span class="wgc-meta">
						if let Model::Ready(r) = model {
							{if r.cores == 1 {
								tr!("widgets.cards_load.label_1_core").into_owned()
							} else {
								tr!("widgets.cards_load.cores", value = stencil_i18n::Arg::display(&r.cores))
							}}
						}
					</span>
				</div>
				if let Model::Ready(r) = model {
					{|doc, parent| hero(doc, parent, r)}
					<div class="wgc-sec wgc-load-hist" memo={(Rc::clone(&r.history), r.cores)}>
						<div class="wgc-sh">
							<span>{tr!("widgets.cards_load.last_minute_s_load")}</span>
							<span class="wgc-load-span">{tr!("widgets.cards_load.s", value = stencil_i18n::Arg::display(&r.span))}</span>
						</div>
						{|doc, parent| history(doc, parent, r)}
					</div>
					<div class="wgc-sec" memo={(r.load, r.cores)}>
						<div class="wgc-sh">
							<span>{tr!("widgets.cards_load.averages")}</span>
							<span class="wgc-load-span">{tr!("widgets.cards_load.full_at", value = stencil_i18n::Arg::display(&r.cores))}</span>
						</div>
						<div class="wgc-load-avgs">
							for (label, load) in ["1 min", "5 min", "15 min"].into_iter().zip(r.load), key = label {
								<div class="wgc-load-avg" data-level={level(load / r.cores as f64)}>
									<span class="wgc-load-al">{label}</span>
									<span class="wgc-load-an">{figure(load)}</span>
									<span class="wgc-meter">
										<span class="wgc-fill" style:--v={(load / r.cores as f64).min(1.0)}/>
									</span>
									<span class="wgc-load-ap">{format!("{:.0}%", load / r.cores as f64 * 100.0)}</span>
								</div>
							}
						</div>
					</div>
					<div class="wgc-sec" memo={(r.cpu, r.tasks, r.cores)}>
						<div class="wgc-sh"><span>{tr!("widgets.cards_load.right_now")}</span></div>
						<div class="wgc-row">
							<span class="wgc-k">{tr!("widgets.cards_load.processor_in_use")}</span>
							<span class="wgc-v">{format!("{:.0}%", r.cpu.clamp(0.0, 100.0))}</span>
						</div>
						if let Some(tasks) = r.tasks {
							if let Some(n) = tasks.processes {
								<div class="wgc-row"><span class="wgc-k">{tr!("widgets.cards_load.processes")}</span><span class="wgc-v">{grouped(n)}</span></div>
							}
							<div class="wgc-row"><span class="wgc-k">{tr!("widgets.cards_load.threads")}</span><span class="wgc-v">{grouped(tasks.threads)}</span></div>
							if let Some(n) = tasks.running {
								<div class="wgc-row" title={tr!("widgets.cards_load.threads_on_a_core_or_ready_for_one_this_instant")}>
									<span class="wgc-k">{tr!("widgets.cards_load.running_or_ready")}</span>
									<span class="wgc-v">{tr!("widgets.cards_load.running_count", running = grouped(n), total = r.cores)}</span>
								</div>
							}
						}
					</div>
					<div class="wgc-foot">
						<span class="wgc-hint">{tr!("widgets.cards_load.sampled_every_s", every = stencil_i18n::Arg::display(&every))}</span>
						<button class="wgc-btn" title={tr!("widgets.cards_load.open_a_task_manager_sorted_by_cpu")}
							on:click={|doc, ev| {
								ev.stop();
								crate::view::defer(doc, |app| {
									super::close(app);
									if !crate::view::procs::focused(app) {
										crate::view::procs::open(app);
									}
								});
							}}>
							<i:activity/>{tr!("widgets.cards_load.show_processes")}
						</button>
					</div>
				} else {
					<div class="wgc-empty">{if matches!(model, Model::Waiting) {
						tr!("widgets.cards_load.taking_the_first_sample")
					} else {
						tr!("widgets.cards_load.load_unavailable")
					}}</div>
				}
			</div>
		);
	}
}

fn hero(doc: &mut Document, parent: NodeId, r: &Ready) -> NodeId {
	let [one, _, fifteen] = r.load;
	let share = one / r.cores as f64;
	let trend = Trend::of(one, fifteen, r.cores);
	let relation = match trend {
		Trend::Rising => tr!("widgets.cards_load.above"),
		Trend::Falling => tr!("widgets.cards_load.below"),
		Trend::Steady => tr!("widgets.cards_load.close_to"),
	};
	let icon = match trend {
		Trend::Steady => Icon::ArrowRight,
		Trend::Rising | Trend::Falling => Icon::ArrowDiag,
	};
	let (word, sentence) = verdict(one, r.cores);
	let num = figure(one);
	let title = tr!(
		"widgets.cards_load.the_last_minute_averages_the_last_15_minutes",
		value1 = stencil_i18n::Arg::display(&num),
		relation = stencil_i18n::Arg::display(&relation),
		value2 = stencil_i18n::Arg::display(&(figure(fifteen))),
	);
	ui!(retain doc, parent =>
		<div class="wgc-load-top">
			<div class="wgc-hero">
				<span class="wgc-num">{num}</span>
				<span class="wgc-load-trend" data-trend={trend.code()} title={title}
					data-level={if trend == Trend::Rising { level(share) } else { None }}>
					<span class="wgc-load-tico" aria-hidden="true"><i:{icon}/></span>
					<span>{trend.word()}</span>
				</span>
				<span class="wgc-cap">{tr!("widgets.cards_load.of_capacity", value = format!("{:.0}", share * 100.0))}</span>
			</div>
			<p class="wgc-load-say"><span class="wgc-load-word">{word}</span>" "<span>{sentence}</span></p>
		</div>
	)
}

fn history(doc: &mut Document, parent: NodeId, r: &Ready) -> NodeId {
	let DSize { w, h } = GRAPH;
	let (line, area, full) = graph(&r.history, r.cores);
	let y = format!("{:.1}", full.round() + 0.5);
	// The label sits under the line near the top, over it lower down.
	let label = if full < 14.0 { full + 3.0 } else { full - 14.0 };
	ui!(retain doc, parent =>
		<div class="wgc-load-graph" data-level={level(r.load[0] / r.cores as f64)}>
			<svg class="wgc-spark" viewBox={format!("0 0 {w} {h}")} aria-hidden="true">
				<line class="wgc-load-full" x1="0" x2={format!("{w}")} y1={&y} y2={y}
					stroke="currentColor" stroke-width="1" stroke-dasharray="2 3"/>
				<path class="wgc-load-area" d={area} fill="currentColor" fill-opacity="0.14" stroke="none"/>
				<path class="wgc-load-line" d={line} fill="none" stroke="currentColor" stroke-width="1.4"
					stroke-linecap="round" stroke-linejoin="round"/>
			</svg>
			<span class="wgc-load-fl" style:top={label}>{tr!("widgets.cards_load.all_cores_busy")}</span>
		</div>
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn load_trends_past_a_band_scaled_to_the_load_and_the_cores() {
		assert_eq!(Trend::of(3.21, 2.40, 12), Trend::Rising);
		assert_eq!(Trend::of(2.50, 2.40, 12), Trend::Steady, "within a 15-minute tenth");
		assert_eq!(Trend::of(0.30, 0.10, 64), Trend::Steady, "within a fiftieth of 64 cores");
		assert_eq!(Trend::of(1.0, 4.0, 8), Trend::Falling);
		assert_eq!(grouped(3_412), "3,412");
		assert_eq!(grouped(999), "999");
		assert_eq!(grouped(1_234_567), "1,234,567");
		assert_eq!(figure(3.214), "3.21");
		assert_eq!(figure(12.34), "12.3");
	}
}
