//! The Load average widget in the bar: the work waiting for a core, read
//! against the cores, since a load of 3 means little until it is 3 of 4 or
//! 3 of 64.
//!
//! | style | draws |
//! |---|---|
//! | `cores` (default) | a grid of the cores, one lit per core's worth of work (the last one partly), then the share of every core busy |
//! | `bars` | the 15, 5 and 1-minute averages as a staircase of three bars toward now, each full at the core count, then the last minute's figure |
//! | `graph` | the last minute's load over the samples the bar keeps, a dashed line where every core would be busy once the load nears it, then the figure |
//! | `text` | the three figures, the last minute's with an arrow that turns with its trend (rising, steady, falling) |
//!
//! The widget warns from 70% of the cores busy and alarms past 100%
//! (`data-level`), as its card does. Where the OS keeps no load average it
//! is blank.

use std::collections::VecDeque;

use stencil_i18n::tr;
use stencil_math::{DSize, DVec2};
use stencil_procs::Vitals;
use stencil_ui::{
	InlineStyle, SvgElement, Tag,
	css::{Length, Property},
};
use tern_icons::Icon;

use super::{Cx, Face, StyleDef, reading};
use crate::{
	view::widgets::{
		draw::{Glyph, SPAN, Tree},
		tree::El,
	},
	widgets::Builtin,
};

/// Its styles, the default first.
pub const STYLES: &[StyleDef] = &[
	StyleDef { word: "cores", label: "widgets.skins_load.cores" },
	StyleDef { word: "bars", label: "widgets.skins_load.bars" },
	StyleDef { word: "graph", label: "widgets.skins_load.graph" },
	StyleDef { word: "text", label: "widgets.skins_load.numbers" },
];

/// The share of every core busy past which it warns.
const WARN: f64 = 0.7;
/// The share past which it alarms: more work than cores.
const BAD: f64 = 1.0;

/// The most cells the `cores` grid draws; more cores share a cell.
const CELLS: usize = 16;

/// The `graph` style's box in user units (the sheet sizes it alike).
const GRAPH: DSize = DSize::new(36.0, 12.0);

/// What it shows in style `style` (a word of [`STYLES`]).
pub fn face(cx: &Cx<'_>, style: &str) -> Face {
	let history = &cx.app.widgets.feeds.vitals;
	let Some(now) = history.back() else {
		return Face::Blank(Builtin::Load.name().to_owned());
	};
	let Some(load) = now.load else {
		return Face::Blank(Builtin::Load.name().to_owned());
	};
	let cores = now.cores.max(1);
	let els = match style {
		"cores" => cores_els(load[0], cores),
		"graph" => graph_els(history, load[0], cores),
		"text" => text_els(load, cores),
		_ => bars_els(load, cores),
	};
	Face::Tree(Tree {
		els,
		title: title(load, cores),
		level: level(load[0] / cores as f64),
		..Tree::default()
	})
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

/// Where the load heads, as the `text` style's arrow and the tooltip say it:
/// the last minute against the last 15, past a band of a tenth of the
/// 15-minute load, a fiftieth of the cores or 0.05, whichever is most.
const fn trend(one: f64, fifteen: f64, cores: usize) -> &'static str {
	let band = (fifteen * 0.1).max(cores as f64 * 0.02).max(0.05);
	if one - fifteen > band {
		"up"
	} else if fifteen - one > band {
		"down"
	} else {
		"flat"
	}
}

/// The widest [`figure`] a load under 10 000 reads.
const FIGURE_MAX: &str = "9.99";

/// A load average as the bar writes it: two decimals, fewer once it grows,
/// so it fits four characters ([`FIGURE_MAX`]) whatever it rounds to.
fn figure(load: f64) -> String {
	if load >= 99.95 {
		format!("{load:.0}")
	} else if load >= 9.995 {
		format!("{load:.1}")
	} else {
		format!("{load:.2}")
	}
}

/// The tooltip: the three averages, the cores, the share busy and the trend.
fn title([one, five, fifteen]: [f64; 3], cores: usize) -> String {
	let heading = match trend(one, fifteen, cores) {
		"up" => "rising",
		"down" => "falling",
		_ => "steady",
	};
	tr!(
		"widgets.skins_load.load_average_over_1_5_and_15_minutes_on_cores_of_capaci",
		value1 = stencil_i18n::Arg::display(&(figure(one))),
		value2 = stencil_i18n::Arg::display(&(figure(five))),
		value3 = stencil_i18n::Arg::display(&(figure(fifteen))),
		cores = stencil_i18n::Arg::display(&cores),
		value4 = format!("{:.0}", one / cores as f64 * 100.0),
		heading = stencil_i18n::Arg::display(&heading),
	)
}

/// The last minute's figure.
fn value(one: f64) -> El {
	reading("wg-load-v", figure(one), FIGURE_MAX)
}

/// `bars`: the 15, 5 and 1-minute averages left to right (time runs toward
/// now), each a track full at the core count, then the 1-minute figure.
fn bars_els([one, five, fifteen]: [f64; 3], cores: usize) -> Vec<El> {
	let bar = |load: f64| {
		let share = load / cores as f64;
		// Any load at all shows a sliver, so an idle machine still reads.
		let pct = if load > 0.005 {
			(share * 100.0).clamp(12.0, 100.0)
		} else {
			0.0
		};
		El::span("wg-load-b")
			.attr("data-level", level(share).unwrap_or(""))
			.kid(El::span("wg-load-bf").style(
				InlineStyle::new().with(Property::Height, Length::Percent(super::quantize(pct, 10.0))),
			))
	};
	vec![
		El::span("wg-load-bars").attr("aria-hidden", "true").kids([
			bar(fifteen),
			bar(five),
			bar(one),
		]),
		value(one),
	]
}

/// `cores`: a grid of up to [`CELLS`] cells (each a core, or an even share
/// of them), filled column by column from the bottom left, one per core's
/// worth of the last minute's load (the last one partly), then the share of
/// every core busy.
fn cores_els(one: f64, cores: usize) -> Vec<El> {
	let cells = cores.min(CELLS);
	let rows = if cells > 4 { 2 } else { 1 };
	let cols = cells.div_ceil(rows);
	let work = one / (cores as f64 / cells as f64);
	let grid = (0..cols).map(|col| {
		El::span("wg-load-col").kids((0..rows).map(|row| {
			// Top to bottom in the column; the bottom cell fills first.
			let index = col * rows + (rows - 1 - row);
			let lit = cell(index, cells, work);
			El::span("wg-load-cell")
				.class_if("void", index >= cells)
				.kid(
					El::span("wg-load-cf").style(
						InlineStyle::new()
							.with(Property::Height, Length::Percent(super::quantize(lit * 100.0, 1.0))),
					),
				)
		}))
	});
	vec![
		El::span("wg-load-grid")
			.class_if("one", rows == 1)
			.attr("aria-hidden", "true")
			.kids(grid),
		reading("wg-load-v", format!("{:.0}%", one / cores as f64 * 100.0), "999%"),
	]
}

/// How full (0–1) cell `index` of `cells` is with `work` cells' worth of
/// work: those before it fill first.
const fn cell(index: usize, cells: usize, work: f64) -> f64 {
	if index < cells {
		(work - index as f64).clamp(0.0, 1.0)
	} else {
		0.0
	}
}

/// `graph`: the 1-minute load of each sample in `history` (oldest first, the
/// newest on the right edge, [`SPAN`] samples across) scaled to its peak, a
/// dashed line where every core is busy once that is in view, then the
/// figure.
fn graph_els(history: &VecDeque<Vitals>, one: f64, cores: usize) -> Vec<El> {
	let DSize { w, h } = GRAPH;
	let loads: Vec<f64> = history
		.iter()
		.skip(history.len().saturating_sub(SPAN))
		.map(|v| v.load.map_or(0.0, |[l, ..]| l))
		.collect();
	let peak = loads.iter().copied().fold(0.0, f64::max);
	// A little room over the peak, and never so low that noise fills it.
	let top = (peak * 1.3).max(1.0);
	let y = |load: f64| (1.0 + (load / top).clamp(0.0, 1.0) * (h - 2.0)) / h;
	let n = loads.len();
	let points: Vec<_> = loads
		.iter()
		.enumerate()
		.map(|(i, &load)| Some(DVec2::new(stencil_kit::meter::at(SPAN - n + i, SPAN), y(load))))
		.collect();
	let (line, area) = stencil_kit::meter::paths(&points, w, h, h);
	let full = cores as f64;
	let at = format!("{:.1}", ((1.0 - y(full)) * h).round() + 0.5);
	vec![
		El::svg("wg-load-graph", w, h).kids([
			El::new(Tag::SvgElement(SvgElement::Line), "wg-load-full")
				.class_if("off", full >= top)
				.attr("stroke", "currentColor")
				.attr("stroke-width", "1")
				.attr("stroke-dasharray", "1.5 1.5")
				.attr("x1", "0")
				.attr("x2", format!("{w}"))
				.attr("y1", at.clone())
				.attr("y2", at),
			El::new(Tag::SvgElement(SvgElement::Path), "wg-load-area")
				.attr("d", area)
				.attr("fill", "currentColor")
				.attr("fill-opacity", "0.16")
				.attr("stroke", "none"),
			El::new(Tag::SvgElement(SvgElement::Path), "wg-load-line")
				.attr("d", line)
				.attr("fill", "none")
				.attr("stroke", "currentColor")
				.attr("stroke-width", "1.2")
				.attr("stroke-linecap", "round")
				.attr("stroke-linejoin", "round"),
		]),
		value(one),
	]
}

/// `text`: the gauge icon, the last minute's figure with its trend arrow
/// (one glyph turned by the sheet, so a change turns it), then the 5 and
/// 15-minute figures, dimmer.
fn text_els([one, five, fifteen]: [f64; 3], cores: usize) -> Vec<El> {
	vec![
		El::icon("wg-ico", Glyph::Icon(Builtin::Load.icon())),
		El::span("wg-load-nums").kids([
			value(one),
			El::icon("wg-load-arrow", Glyph::Icon(Icon::ArrowDiag))
				.attr("data-trend", trend(one, fifteen, cores)),
			reading("wg-load-o", figure(five), FIGURE_MAX),
			reading("wg-load-o", figure(fifteen), FIGURE_MAX),
		]),
	]
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cores_fill_in_turn_and_the_trend_needs_a_margin() {
		// 3.5 cells' worth of work: three full, the fourth half, none after.
		let fills: Vec<f64> = (0..6).map(|i| cell(i, 5, 3.5)).collect();
		assert_eq!(fills, [1.0, 1.0, 1.0, 0.5, 0.0, 0.0], "the sixth slot has no cell");
		assert_eq!(trend(3.21, 2.40, 12), "up");
		assert_eq!(trend(2.45, 2.40, 12), "flat");
		assert_eq!(trend(1.0, 4.0, 8), "down");
	}

	#[test]
	fn load_figures_fit_their_room_as_they_round_up() {
		for (load, want) in [(9.994, "9.99"), (9.996, "10.0"), (99.94, "99.9"), (99.96, "100")] {
			assert_eq!(figure(load), want);
		}
		assert_eq!(figure(9999.4).len(), FIGURE_MAX.len());
	}
}
