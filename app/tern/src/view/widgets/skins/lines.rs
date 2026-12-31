//! The Scrollback widget in the bar: what the focused terminal keeps behind
//! its screen, and where its view is in it.
//!
//! | Style | Draws |
//! |---|---|
//! | `rail` (default) | a rail of the whole scrollback, oldest left: a tick per command the shell marked (failed ones red), the view's window on it (accented while scrolled back), then the compact count (`4.2k`) |
//! | `count` | the list icon and the compact count; scrolled back, an accented `↑ 1.2k` chip says how far |
//! | `commands` | the last eight commands as dots (finished, failed, running), then how many the scrollback holds |
//! | `text` | `12480 lines`, in the room of the most the scrollback keeps |
//!
//! The rail is the default: it says the most at a glance (how much there
//! is, whether the view left the live end, where the failures are) in a
//! narrow, fixed shape. A pane without a terminal (an image or model block)
//! shows what the generic face says of it, and an empty scrollback nothing.

use std::fmt::Write as _;

use stencil_i18n::tr;
use stencil_ui::{
	InlineStyle, SvgElement, Tag,
	css::{Length, Property},
};
use tern_icons::Icon;

use super::{Cx, Face, StyleDef, reading};
use crate::{
	view::widgets::{
		draw::{Glyph, Tree},
		tree::El,
	},
	widgets::{Builtin, Style},
};

/// Its styles, the default first.
pub const STYLES: &[StyleDef] = &[
	StyleDef { word: "rail", label: "widgets.skins_lines.rail" },
	StyleDef { word: "count", label: "widgets.skins_lines.count" },
	StyleDef { word: "commands", label: "widgets.skins_lines.commands" },
	Style::Text.def(),
];

/// The rail's width in its viewBox units (its CSS width, px).
const RAIL_W: f64 = 40.0;
/// The rail's height in its viewBox units (px).
const RAIL_H: f64 = 10.0;
/// The commands the `commands` style shows as dots.
const DOTS: usize = 8;
/// The widest [`compact`] count below a billion.
const COMPACT_MAX: &str = "9.9k";

/// How a command the shell marked went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Went {
	/// It finished with status 0.
	Ok,
	/// It failed.
	Failed,
	/// It runs.
	Running,
}

impl Went {
	/// Its class on a dot or tick.
	const fn class(self) -> &'static str {
		match self {
			Self::Ok => "ok",
			Self::Failed => "bad",
			Self::Running => "live",
		}
	}
}

/// What the focused terminal keeps.
struct Kept {
	/// Lines in the scrollback.
	lines:    usize,
	/// The screen's rows.
	rows:     usize,
	/// The most lines it keeps.
	limit:    usize,
	/// Lines the view is scrolled back.
	offset:   usize,
	/// Whether the shell marks its commands at all.
	marked:   bool,
	/// The commands it holds, oldest first: where each starts (lines from
	/// the oldest) and how it went.
	commands: Vec<(usize, Went)>,
}

impl Kept {
	/// Lines the rail spans: the scrollback and the screen.
	const fn total(&self) -> usize {
		self.lines + self.rows
	}

	/// The commands that failed.
	fn failed(&self) -> usize {
		self
			.commands
			.iter()
			.filter(|(_, w)| *w == Went::Failed)
			.count()
	}
}

/// What it shows in style `style` (a word of [`STYLES`]).
pub fn face(cx: &Cx<'_>, style: &str) -> Face {
	let kept = match kept(cx) {
		Some(kept) if kept.lines > 0 => kept,
		_ => return super::generic(cx, Builtin::Lines, style),
	};
	let els = match style {
		"text" => text(&kept),
		"count" => count(&kept),
		"commands" if kept.marked => commands(&kept),
		"commands" => count(&kept),
		_ => rail(&kept),
	};
	Face::Tree(Tree { els, title: title(&kept), ..Tree::default() })
}

/// What the focused pane's terminal keeps; `None` for a pane without one
/// (or showing a file).
fn kept(cx: &Cx<'_>) -> Option<Kept> {
	let id = cx.app.session.focus_id()?;
	if cx
		.app
		.stage
		.registered::<stencil_editor::FileHandle>(id)
		.and_then(|handle| handle.view(&cx.app.ui))
		.is_some()
	{
		return None;
	}
	let pane = cx.app.session.focused()?;
	let screen = pane.navigable()?.screen();
	if screen.alt_screen() {
		return None;
	}
	let lines = screen.history_len();
	let rows = usize::from(screen.rows());
	// Nor does a lost host's text say one runs.
	let idle = screen.at_shell_prompt() || pane.term.is_none();
	let bars: Vec<_> = screen.history_bars().chain(screen.grid_bars()).collect();
	let newest = bars.len().saturating_sub(1);
	let commands = bars
		.iter()
		.enumerate()
		.filter_map(|(i, (row, bar))| {
			let went = match bar.status() {
				Some(0) => Went::Ok,
				Some(_) => Went::Failed,
				// The newest bar's command runs unless its prompt waits; an
				// older one without a status never ran one.
				None if i == newest && !idle => Went::Running,
				None => return None,
			};
			let at = (lines as i64 + row).clamp(0, (lines + rows) as i64) as usize;
			Some((at, went))
		})
		.collect();
	Some(Kept {
		lines,
		rows,
		limit: cx.app.session.settings.scrollback_lines.max(rows),
		offset: screen.display_offset(),
		marked: !bars.is_empty(),
		commands,
	})
}

/// The rail: the whole scrollback with its commands' ticks and the view's
/// window, then the count.
fn rail(k: &Kept) -> Vec<El> {
	let total = k.total().max(1) as f64;
	let ticks = |want: Went| {
		let mut d = String::new();
		for &(at, went) in &k.commands {
			let hit = match want {
				Went::Failed => went == Went::Failed,
				_ => went != Went::Failed,
			};
			if hit {
				// Half a unit in, so a 1-unit stroke sits on whole pixels.
				let x = (at as f64 / total * RAIL_W).floor().min(RAIL_W - 1.0) + 0.5;
				let (top, bottom) = if went == Went::Failed {
					(1.0, RAIL_H - 1.0)
				} else {
					(3.0, RAIL_H - 3.0)
				};
				let _ = write!(d, "M{x:.1} {top}V{bottom}");
			}
		}
		d
	};
	let left = k.lines.saturating_sub(k.offset) as f64 / total * 100.0;
	let width = k.rows as f64 / total * 100.0;
	vec![
		El::span("wg-lines-rail")
			.kid(
				El::svg("wg-lines-ticks", RAIL_W, RAIL_H)
					.attr("preserveAspectRatio", "none")
					.kid(
						El::new(Tag::SvgElement(SvgElement::Path), "wg-lines-ok")
							.attr("d", ticks(Went::Ok)),
					)
					.kid(
						El::new(Tag::SvgElement(SvgElement::Path), "wg-lines-bad")
							.attr("d", ticks(Went::Failed)),
					),
			)
			.kid(
				El::span("wg-lines-win")
					.class_if("back", k.offset > 0)
					.style(
						InlineStyle::new()
							.with(Property::Left, Length::Percent(super::quantize(left, 100.0)))
							.with(Property::Width, Length::Percent(super::quantize(width, 100.0))),
					),
			),
		reading("wg-lines-n", compact(k.lines), COMPACT_MAX),
	]
}

/// The text: how many lines, in the room of the most it keeps.
fn text(k: &Kept) -> Vec<El> {
	let lines = match k.lines {
		1 => tr!("widgets.skins_lines.label_1_line").into_owned(),
		n => tr!("widgets.skins_lines.lines_2", n = stencil_i18n::Arg::display(&n)),
	};
	vec![reading(
		"wg-lines-t",
		lines,
		tr!("widgets.skins_lines.lines", value = stencil_i18n::Arg::display(&k.limit),),
	)]
}

/// The count: the list icon, the compact count, and how far back the view
/// is while it is.
fn count(k: &Kept) -> Vec<El> {
	let back = k.offset > 0;
	vec![
		El::icon("wg-ico", Glyph::Icon(Icon::List)),
		reading("wg-lines-n", compact(k.lines), COMPACT_MAX),
		El::span("wg-lines-up")
			.class_if("on", back)
			.kid(El::icon("wg-lines-arrow", Glyph::Icon(Icon::ArrowUp)))
			.kid(reading(
				"wg-lines-by",
				if back {
					compact(k.offset)
				} else {
					String::new()
				},
				COMPACT_MAX,
			)),
	]
}

/// The last [`DOTS`] commands as dots, newest on the right (empty slots
/// before a short history), then how many the scrollback holds.
fn commands(k: &Kept) -> Vec<El> {
	let last = &k.commands[k.commands.len().saturating_sub(DOTS)..];
	let empty = DOTS - last.len();
	let dots = (0..DOTS).map(|i| {
		let class = match i.checked_sub(empty).map(|j| last[j].1) {
			Some(went) => went.class(),
			None => "none",
		};
		El::span(format!("wg-lines-dot {class}"))
	});
	vec![
		El::span("wg-lines-dots").kids(dots),
		reading("wg-lines-n", compact(k.commands.len()), COMPACT_MAX),
	]
}

/// The tooltip: the lines against the limit, where the view is, and the
/// commands.
fn title(k: &Kept) -> String {
	let mut t = tr!(
		"widgets.skins_lines.scrollback",
		value1 = stencil_i18n::Arg::display(&(grouped(k.lines))),
		value2 = if k.lines == 1 {
			tr!("widgets.skins_lines.line")
		} else {
			tr!("widgets.skins_lines.line_plural")
		},
	);
	if k.lines >= k.limit {
		t.push_str(&tr!("widgets.skins_lines.full", limit = grouped(k.limit)));
	} else {
		let share = k.lines as f64 * 100.0 / k.limit.max(1) as f64;
		let share = if share < 1.0 {
			String::from("<1%")
		} else {
			format!("{share:.0}%")
		};
		t.push_str(&tr!(
			"widgets.skins_lines.limit_usage",
			share = share.as_str(),
			limit = grouped(k.limit)
		));
	}
	match k.offset {
		0 => {},
		n if n >= k.lines => t.push_str(&tr!("widgets.skins_lines.viewing_top")),
		1 => t.push_str(&tr!("widgets.skins_lines.viewing_one_line_up")),
		n => {
			t.push_str(&tr!("widgets.skins_lines.viewing_lines_up", n = grouped(n)));
		},
	}
	if k.marked {
		let n = k.commands.len();
		t.push_str(&tr!("widgets.skins_lines.command_count", n = grouped(n), count = n));
		let failed = k.failed();
		if failed > 0 {
			t.push_str(&tr!("widgets.skins_lines.failed_count", n = grouped(failed)));
		}
		if k.commands.last().is_some_and(|(_, w)| *w == Went::Running) {
			t.push_str(&tr!("widgets.skins_lines.one_running"));
		}
	}
	t
}

/// `n` in a few characters: `382`, `4.2k`, `124k`, `1.2M`.
fn compact(n: usize) -> String {
	match n {
		0..1_000 => n.to_string(),
		1_000..10_000 => tr!(
			"widgets.skins_lines.k_2",
			value1 = stencil_i18n::Arg::display(&(n / 1_000)),
			value2 = stencil_i18n::Arg::display(&(n % 1_000 / 100)),
		),
		10_000..1_000_000 => {
			tr!("widgets.skins_lines.k", value = stencil_i18n::Arg::display(&(n / 1_000)),)
		},
		1_000_000..10_000_000 => tr!(
			"widgets.skins_lines.m_2",
			value1 = stencil_i18n::Arg::display(&(n / 1_000_000)),
			value2 = stencil_i18n::Arg::display(&(n % 1_000_000 / 100_000)),
		),
		_ => tr!("widgets.skins_lines.m", value = stencil_i18n::Arg::display(&(n / 1_000_000))),
	}
}

/// `n` with thousands grouped (`2,048`).
fn grouped(n: usize) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The count stays a few characters wide and never rounds up past
	/// what it holds.
	#[test]
	fn counts_read_compact() {
		let cases = [
			(0, "0"),
			(999, "999"),
			(1_000, "1.0k"),
			(9_999, "9.9k"),
			(12_480, "12k"),
			(999_999, "999k"),
			(1_250_000, "1.2M"),
			(12_000_000, "12M"),
		];
		for (n, want) in cases {
			assert_eq!(compact(n), want, "{n}");
		}
	}
}
