//! Widgets plugins offer the widget bar (`tern.chrome.widget`).
//!
//! Either half may offer them. A window half's `render` runs in the window
//! for the focused pane. A host half's runs on its worker where the panes
//! run (the session daemon) when the widget is registered and at every
//! `tern.chrome.refresh`, and its [`HostWidget`]s reach every window
//! attached to that daemon, on this machine or another (`Reply::Widgets`,
//! a JSON array of them), so a widget can show state only the host has.
//!
//! The types cross the wire and build on every target; reading a spec or a
//! view from Lua ([`spec`], [`view`]) needs the VM.

use serde::{Deserialize, Serialize};

/// The style words a widget may offer: its text alone, or a bar, a ring
/// or a sparkline before it.
pub const STYLES: [&str; 4] = ["text", "bar", "ring", "graph"];

/// Most samples a view's `series` keeps (the newest).
pub const SERIES_MAX: usize = 120;

/// Most rows a view's `card` keeps (the first).
pub const CARD_ROWS_MAX: usize = 32;

/// Most characters of a card row's `text` and `label`.
pub const CARD_TEXT_MAX: usize = 200;

/// Most buttons a card row has.
pub const CARD_ACTIONS_MAX: usize = 3;

/// Most tabs a card row drawn as tabs (`tabs = true`) has.
pub const CARD_TABS_MAX: usize = 6;

/// Most marks across a card row's chart.
pub const CARD_MARKS_MAX: usize = 4;

/// Most characters of a card row's or button's `id`, and of a button's
/// `label`.
pub const CARD_ID_MAX: usize = 64;

/// Most steps a card row's slider takes (`min` to `max`).
pub const CARD_SLIDER_STEPS_MAX: usize = 1001;

/// Most decimals a card slider's values carry.
const CARD_SLIDER_DECIMALS_MAX: usize = 6;

/// What a widget shows: its `render`'s result.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WidgetView {
	/// Its text.
	pub text:    String,
	/// Its icon's name, in place of the declared one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub icon:    Option<String>,
	/// Its tone (`data-tone`: `accent`, `muted`, `error`, …).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tone:    Option<String>,
	/// Its tooltip.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub title:   Option<String>,
	/// The action name a click runs (`new_tab`, `plugin.<plugin>.<id>`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub command: Option<String>,
	/// How full its bar or ring is, 0–1.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub value:   Option<f32>,
	/// Its graph's samples, 0–1 each, oldest first.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub series:  Vec<f32>,
	/// Its hover card's rows, in place of `title`'s lines (at most
	/// [`CARD_ROWS_MAX`]).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub card:    Vec<CardRow>,
}

/// A row of a widget's hover card: a label, a text that may link, and
/// buttons; a heading that starts a section, tabs, and a meter, a chart or
/// a slider under its text.
///
/// `text` always crosses the wire (empty for a row of only a chart or
/// tabs), so a window that predates the newer fields still reads the row.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CardRow {
	/// Its id, which its buttons' [`WidgetAction`]s carry (its element's
	/// `data-id`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub id:      Option<String>,
	/// Its label, before the text.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub label:   Option<String>,
	/// Its text; empty for a row drawing only a chart, tabs or a slider.
	#[serde(default)]
	pub text:    String,
	/// Where its text links: an http(s), `file:` or `tern-<plugin>:` URL.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub href:    Option<String>,
	/// Its tone (`data-tone`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tone:    Option<String>,
	/// Its buttons (at most [`CARD_ACTIONS_MAX`]; [`CARD_TABS_MAX`] as
	/// tabs).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub actions: Vec<CardButton>,
	/// It heads a new section of the card: a hairline above it, its text
	/// drawn as the section's heading.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub heading: bool,
	/// Its buttons draw as tabs across it, the `selected` one current.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub tabs:    bool,
	/// A meter under its label and text: how full, 0–1.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub meter:   Option<f32>,
	/// A chart under its label and text.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub chart:   Option<CardChart>,
	/// A slider under its label and text, whose release hands the value it
	/// ended on to the plugin ([`WidgetAction::value`]).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub slider:  Option<CardSlider>,
}

/// A button of a widget card's row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardButton {
	/// Its id, the action a click delivers.
	pub id:       String,
	/// Its label.
	pub label:    String,
	/// It is the current one (`aria-pressed`; the current tab of a row
	/// drawn as tabs).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub selected: bool,
}

/// How a card row's chart draws: the `chart` element's `bars` or `spark`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartKind {
	/// A bar per entry, sharing the card's width, 2 lines tall.
	#[default]
	Bars,
	/// A sparkline of thin bars, one line tall.
	Spark,
}

impl ChartKind {
	/// Its word (`data-kind`).
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Bars => "bars",
			Self::Spark => "spark",
		}
	}
}

/// A chart under a card row: the `chart` element's `bars` and `spark`
/// series, its tooltips per bar.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CardChart {
	/// Bars or a spark.
	#[serde(default)]
	pub kind:   ChartKind,
	/// Its bars, in order (the newest [`SERIES_MAX`]).
	pub series: Vec<ChartBar>,
	/// Dashed lines across it (a budget, a target), at most
	/// [`CARD_MARKS_MAX`].
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub marks:  Vec<ChartBar>,
	/// The bottom of the value domain (default 0).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub min:    Option<f64>,
	/// The top of the value domain (default the largest value or mark).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max:    Option<f64>,
}

/// A bar of a card chart, or a mark across it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChartBar {
	/// Its value.
	pub value: f64,
	/// What it is (`Dec 18`): its tooltip without a `title`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub label: Option<String>,
	/// Its tooltip (`Dec 18 · $3.20`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub title: Option<String>,
	/// Its tone, in place of the chart's color.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tone:  Option<String>,
}

impl ChartBar {
	/// Its tooltip: its `title`, else its `label`.
	#[must_use]
	pub fn tip(&self) -> Option<&str> {
		self.title.as_deref().or(self.label.as_deref())
	}
}

/// A click on a button of a widget's card, or the value its slider was
/// let go at, as the plugin's `widget_action` handlers hear it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WidgetAction {
	/// The widget's id within the plugin.
	pub widget: String,
	/// The row's id.
	pub row:    String,
	/// The button's id; [`CardSlider::ACT`] for the row's slider.
	pub act:    String,
	/// The value the row's slider ended on (`None` for a button).
	pub value:  Option<f64>,
}

/// How a card slider's value reads beside its track: the `slider`
/// element's `format`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SliderFormat {
	/// The number with the step's decimals, then `unit`.
	#[default]
	Number,
	/// A fraction as a percentage (`0.72` → `72%`).
	Percent,
	/// Milliseconds as `200 ms`, `1.2 s`, `1 min 30 s`.
	Duration,
}

/// A slider under a card row: a value on the track `min`..`max`, moved in
/// `step`s, read as `format` (and `unit`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CardSlider {
	/// The value it shows.
	pub value:  f64,
	/// The track's lowest value.
	pub min:    f64,
	/// The track's highest value (at least `min`).
	pub max:    f64,
	/// How far one step moves it (above 0).
	pub step:   f64,
	/// How its value reads.
	#[serde(default)]
	pub format: SliderFormat,
	/// The unit after a [`SliderFormat::Number`] value.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub unit:   String,
}

impl CardSlider {
	/// The `act` of a [`WidgetAction`] its release delivers.
	pub const ACT: &str = "change";

	/// How many steps it takes from `min` to `max`, both counted.
	#[must_use]
	pub fn step_count(&self) -> usize {
		steps_between(self.min, self.max, self.step)
	}

	/// The track as the kit's sliders read it.
	fn spec(&self) -> stencil_kit::RangeSpec {
		stencil_kit::RangeSpec {
			min: self.min,
			max: self.max,
			step: self.step,
			decimals: stencil_kit::slider_decimals(self.step)
				.max(stencil_kit::slider_decimals(self.min))
				.min(CARD_SLIDER_DECIMALS_MAX),
			format: match self.format {
				SliderFormat::Number => stencil_kit::RangeFormat::Number,
				SliderFormat::Percent => stencil_kit::RangeFormat::Percent,
				SliderFormat::Duration => stencil_kit::RangeFormat::Duration,
			},
			unit: self.unit.clone(),
			..stencil_kit::RangeSpec::default()
		}
	}

	/// Its steps, `min` first: each one's value, and its text as the
	/// slider shows it.
	#[must_use]
	pub fn steps(&self) -> Vec<(f64, String)> {
		let spec = self.spec();
		(0..self.step_count())
			.map(|i| {
				let v = spec.snap(self.min + i as f64 * self.step);
				(v, spec.step_text(v))
			})
			.collect()
	}

	/// The step its value sits nearest.
	#[must_use]
	pub fn at(&self) -> usize {
		let span = (self.value - self.min).clamp(0.0, self.max - self.min);
		((span / self.step).round() as usize).min(self.step_count().saturating_sub(1))
	}
}

/// How many steps of `step` a track from `min` to `max` takes, both ends
/// counted (a span that isn't a whole number of steps ends on the last
/// whole one).
fn steps_between(min: f64, max: f64, step: f64) -> usize {
	(((max - min) / step + 1e-9).floor() as usize).saturating_add(1)
}

/// Whether a card row may link to `href`: an http(s) URL with a host, a
/// `file:` URL, or one of Tern's plugin schemes (`tern-<plugin>:`, which
/// `tern.route.link` handlers claim).
#[must_use]
pub fn href_ok(href: &str) -> bool {
	if href.chars().any(char::is_control) {
		return false;
	}
	let Some((scheme, rest)) = href.split_once(':') else {
		return false;
	};
	match scheme.to_ascii_lowercase().as_str() {
		"http" | "https" => rest
			.strip_prefix("//")
			.and_then(|r| r.split(['/', '?', '#']).next())
			.is_some_and(|host| !host.is_empty()),
		"file" => !rest.is_empty(),
		s => s.strip_prefix("tern-").is_some_and(|plugin| {
			!plugin.is_empty()
				&& plugin
					.chars()
					.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
		}),
	}
}

/// Identity of a nonempty widget sheet, shared by its catalog and renderers.
#[must_use]
pub fn style_revision(css: &str) -> Option<u64> {
	(!css.is_empty()).then(|| stencil_hash::stable_hash(css.as_bytes()))
}

/// Confines a validated widget sheet to widgets wearing the given source key.
#[must_use]
pub fn scoped_styles(css: &str, source: &str) -> String {
	format!("@scope (.wg[data-widget-source=\"{source}\"]) {{\n{css}\n}}\n")
}

/// Checks that a widget sheet contains only rules that can follow its renderer.
pub(crate) fn check_styles(css: &str) -> Result<(), String> {
	if css.is_empty() {
		return Ok(());
	}
	use stencil_ui::css::{RuleCondition, parse_selectors, parse_stylesheet_deferred};
	let roots = parse_selectors(".wg[data-widget-source=\"\"]").map_err(|e| e.to_string())?;
	let (sheet, errors) = parse_stylesheet_deferred(&scoped_styles(css, ""), "widget_styles");
	if let Some(error) = errors.first() {
		return Err(error.to_string());
	}
	if !sheet.keyframes.is_empty()
		|| !sheet.font_faces.is_empty()
		|| !sheet.layers.is_empty()
		|| sheet.rules.iter().any(|rule| {
			!matches!(rule.conditions.first(), Some(RuleCondition::Scope { roots: r, limits })
				if r.as_slice() == roots.as_slice() && limits.is_empty())
		}) {
		return Err("widget_styles may only contain rules scoped to the widget".to_owned());
	}
	Ok(())
}

/// A widget a plugin's host half offers, with what it shows now.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostWidget {
	/// The plugin's id.
	pub plugin:         String,
	/// The widget's id within the plugin.
	pub id:             String,
	/// Its name in the bar's editor.
	pub name:           String,
	/// What it shows, for the editor; empty when none.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub description:    String,
	/// Its icon's name.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub icon:           Option<String>,
	/// The style words it offers ([`STYLES`]): never empty, the first its
	/// default.
	pub styles:         Vec<String>,
	/// Revision of the widget sheet the worker loaded, absent without one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub style_revision: Option<u64>,
	/// What its `render` returned last (`None`: nil, or it failed).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub view:           Option<WidgetView>,
}

#[cfg(native)]
pub use lua::{Spec, check_id, spec, view};

/// Where `value` sits in a chart's domain `min`..`max`: 0–1. The domain
/// runs from `min` (default 0) to `max` (default the largest of `values`);
/// an empty domain, or a value that isn't finite, places at 0.
#[must_use]
pub fn place(
	value: f64,
	min: Option<f64>,
	max: Option<f64>,
	values: impl IntoIterator<Item = f64>,
) -> f64 {
	let lo = min.filter(|v| v.is_finite()).unwrap_or(0.0);
	let hi = max.filter(|v| v.is_finite()).unwrap_or_else(|| {
		values
			.into_iter()
			.filter(|v| v.is_finite())
			.fold(f64::NEG_INFINITY, f64::max)
	});
	if hi <= lo || !value.is_finite() {
		return 0.0;
	}
	((value - lo) / (hi - lo)).clamp(0.0, 1.0)
}

impl CardChart {
	/// Where each bar, then each mark, sits in the domain: 0–1 each.
	#[must_use]
	pub fn places(&self) -> (Vec<f64>, Vec<f64>) {
		let values = || self.series.iter().chain(&self.marks).map(|b| b.value);
		let at = |b: &ChartBar| place(b.value, self.min, self.max, values());
		(self.series.iter().map(at).collect(), self.marks.iter().map(at).collect())
	}
}

/// Reading specs and views from Lua.
#[cfg(native)]
mod lua {
	use mlua::{Function, Table, Value};

	use super::{
		CARD_ACTIONS_MAX, CARD_ID_MAX, CARD_MARKS_MAX, CARD_ROWS_MAX, CARD_SLIDER_STEPS_MAX,
		CARD_TABS_MAX, CARD_TEXT_MAX, CardButton, CardChart, CardRow, CardSlider, ChartBar,
		ChartKind, SERIES_MAX, STYLES, SliderFormat, WidgetView, href_ok, steps_between,
	};
	use crate::catalog::valid_id;

	/// A widget as `tern.chrome.widget`'s `spec` declares it.
	#[derive(Clone, Debug)]
	pub struct Spec {
		/// Its id within the plugin.
		pub id:          String,
		/// Its name.
		pub name:        String,
		/// What it shows (may be empty).
		pub description: String,
		/// Its icon's name.
		pub icon:        Option<String>,
		/// Its style words ([`STYLES`]), the default first.
		pub styles:      Vec<&'static str>,
		/// What it shows.
		pub render:      Function,
	}

	/// Errors unless `id` may name a widget (`^[a-z][a-z0-9-]{0,31}$`).
	///
	/// # Errors
	/// `tern.chrome.widget: bad id …`.
	pub fn check_id(id: &str) -> mlua::Result<()> {
		if valid_id(id) {
			return Ok(());
		}
		Err(mlua::Error::runtime(stencil_i18n::tr!("widget.id", id = id)))
	}

	/// Widget `id` (checked with [`check_id`]) as `tern.chrome.widget`'s
	/// `spec` declares it.
	///
	/// # Errors
	/// No name or render function, an unknown icon or style.
	pub fn spec(lua: &mlua::Lua, id: &str, spec: &Table) -> mlua::Result<Spec> {
		let fail = |why: String| {
			mlua::Error::runtime(stencil_i18n::tr!("widget.spec", id = id, reason = why))
		};
		let name: String = spec
			.get::<Option<String>>("name")?
			.ok_or_else(|| fail(stencil_i18n::tr!("widget.no_name").into_owned()))?;
		let render: Function = spec
			.get::<Option<Function>>("render")?
			.ok_or_else(|| fail(stencil_i18n::tr!("widget.no_render").into_owned()))?;
		let icon = spec
			.get::<Option<String>>("icon")?
			.map(|name| {
				crate::vm::Vm::icon(lua, name.trim())
					.ok_or_else(|| fail(stencil_i18n::tr!("widget.icon", name = name.as_str())))
			})
			.transpose()?;
		let mut styles = Vec::new();
		for word in spec
			.get::<Option<Vec<String>>>("styles")?
			.unwrap_or_else(|| vec![String::from("text")])
		{
			let style = STYLES
				.into_iter()
				.find(|s| *s == word)
				.ok_or_else(|| fail(stencil_i18n::tr!("widget.style", style = word.as_str())))?;
			if !styles.contains(&style) {
				styles.push(style);
			}
		}
		if styles.is_empty() {
			return Err(fail(stencil_i18n::tr!("widget.no_styles").into_owned()));
		}
		Ok(Spec {
			id: id.to_owned(),
			name,
			description: spec
				.get::<Option<String>>("description")?
				.unwrap_or_default(),
			icon,
			styles,
			render,
		})
	}

	/// A widget's `render` result (nil: nothing to show).
	///
	/// # Errors
	/// Neither a table nor nil, or a field of the wrong type.
	pub fn view(value: Value) -> mlua::Result<Option<WidgetView>> {
		let t = match value {
			Value::Nil => return Ok(None),
			Value::Table(t) => t,
			_ => return Err(mlua::Error::runtime(stencil_i18n::tr!("widget.render_table"))),
		};
		let string = |key: &str| field(&t, key, "widget.string", lua_string);
		let text = string("text")?
			.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!("widget.view_text")))?;
		let value = field(&t, "value", "widget.number", |v| lua_number(&v))?;
		let series = field(&t, "series", "widget.numbers", |v| {
			let Value::Table(list) = v else {
				return None;
			};
			list
				.sequence_values::<Value>()
				.map(|n| n.ok().as_ref().and_then(lua_number).map(unit))
				.collect::<Option<Vec<f32>>>()
		})?;
		let mut series = series.unwrap_or_default();
		series.drain(..series.len().saturating_sub(SERIES_MAX));
		let card = field(&t, "card", "widget.rows", |v| match v {
			Value::Table(rows) => Some(card(&rows)),
			_ => None,
		})?;
		Ok(Some(WidgetView {
			text,
			icon: string("icon")?,
			tone: string("tone")?,
			title: string("title")?,
			command: string("command")?,
			value: value.filter(|v| !v.is_nan()).map(unit),
			series,
			card: card.unwrap_or_default(),
		}))
	}

	/// The rows of a view's `card` list: the first [`CARD_ROWS_MAX`], each
	/// one [`card_row`] refuses left out and logged.
	fn card(rows: &Table) -> Vec<CardRow> {
		let mut out = Vec::new();
		for (at, row) in rows.sequence_values::<Value>().enumerate() {
			if out.len() == CARD_ROWS_MAX {
				tracing::warn!("a widget card keeps {CARD_ROWS_MAX} rows; dropped the rest");
				break;
			}
			match row.map_err(|e| e.to_string()).and_then(card_row) {
				Ok(row) => out.push(row),
				Err(why) => tracing::warn!(row = at + 1, "a widget card row is left out: {why}"),
			}
		}
		out
	}

	/// Card row `value`, or why it can't show.
	fn card_row(value: Value) -> Result<CardRow, String> {
		let Value::Table(t) = value else {
			return Err(format!("a row is a table, not a {}", value.type_name()));
		};
		let id = opt_id(&t, "id")?;
		let label = opt_text(&t, "label", CARD_TEXT_MAX)?;
		let heading = opt_bool(&t, "heading")?;
		let tabs = opt_bool(&t, "tabs")?;
		let meter = match t.get::<Value>("meter").map_err(|e| e.to_string())? {
			Value::Nil => None,
			value => Some(
				lua_number(&value)
					.map(unit)
					.ok_or_else(|| format!("`meter` is a number, not a {}", value.type_name()))?,
			),
		};
		let chart = match t.get::<Value>("chart").map_err(|e| e.to_string())? {
			Value::Nil => None,
			Value::Table(chart) => Some(card_chart(&chart)?),
			other => return Err(format!("`chart` is a table, not a {}", other.type_name())),
		};
		let slider = match t.get::<Value>("slider").map_err(|e| e.to_string())? {
			Value::Nil => None,
			Value::Table(slider) => Some(card_slider(&slider)?),
			other => return Err(format!("`slider` is a table, not a {}", other.type_name())),
		};
		// A row of only a chart, tabs or a slider needs no text.
		let text = match opt_text(&t, "text", CARD_TEXT_MAX)? {
			Some(text) => text,
			None if chart.is_some() || tabs || slider.is_some() => String::new(),
			None => return Err(String::from("no `text`")),
		};
		let href = opt_text(&t, "href", usize::MAX)?;
		if let Some(href) = href.as_deref().filter(|h| !href_ok(h)) {
			return Err(format!("`href` {href:?} is not an http(s), file or tern-<plugin> link"));
		}
		let tone = opt_text(&t, "tone", CARD_ID_MAX)?;
		let actions = match t.get::<Value>("actions").map_err(|e| e.to_string())? {
			Value::Nil => Vec::new(),
			Value::Table(list) => list
				.sequence_values::<Value>()
				.map(|b| b.map_err(|e| e.to_string()).and_then(card_button))
				.collect::<Result<Vec<_>, _>>()?,
			other => return Err(format!("`actions` is a list, not a {}", other.type_name())),
		};
		let max = if tabs {
			CARD_TABS_MAX
		} else {
			CARD_ACTIONS_MAX
		};
		if actions.len() > max {
			return Err(format!("{} buttons (at most {max})", actions.len()));
		}
		if tabs && actions.is_empty() {
			return Err(String::from("`tabs` without `actions`"));
		}
		if !actions.is_empty() && id.is_none() {
			return Err(String::from("buttons need the row's `id`"));
		}
		if slider.is_some() && id.is_none() {
			return Err(String::from("a slider needs the row's `id`"));
		}
		Ok(CardRow { id, label, text, href, tone, actions, heading, tabs, meter, chart, slider })
	}

	/// A card row's `slider` table, or why it can't show: its `value`, the
	/// track's `min` (default 0) and `max` (default 100), its `step` (by
	/// default a hundredth of the span's order of magnitude, as a view's
	/// slider), `format` and `unit`.
	fn card_slider(t: &Table) -> Result<CardSlider, String> {
		let number = |key: &str| match t.get::<Value>(key).map_err(|e| e.to_string())? {
			Value::Nil => Ok(None),
			value => lua_number(&value)
				.filter(|n| n.is_finite())
				.map(Some)
				.ok_or_else(|| format!("slider `{key}` is a finite number")),
		};
		let value = number("value")?.ok_or("a slider has no `value`")?;
		let min = number("min")?.unwrap_or(0.0);
		let max = number("max")?.unwrap_or(100.0);
		if max < min {
			return Err(format!("slider `max` {max} is below its `min` {min}"));
		}
		let step = match number("step")? {
			Some(step) if step > 0.0 => step,
			Some(step) => return Err(format!("slider `step` {step} is not above 0")),
			None => stencil_kit::slider_default_step(max - min),
		};
		let steps = steps_between(min, max, step);
		if steps > CARD_SLIDER_STEPS_MAX {
			return Err(format!("a slider of {steps} steps (at most {CARD_SLIDER_STEPS_MAX})"));
		}
		let format = match opt_text(t, "format", CARD_ID_MAX)?.as_deref() {
			None | Some("number") => SliderFormat::Number,
			Some("percent") => SliderFormat::Percent,
			Some("duration") => SliderFormat::Duration,
			Some(other) => {
				return Err(format!(
					"slider `format` {other:?} is not \"number\", \"percent\" or \"duration\""
				));
			},
		};
		let unit = opt_text(t, "unit", CARD_ID_MAX)?.unwrap_or_default();
		Ok(CardSlider { value, min, max, step, format, unit: unit.trim().to_owned() })
	}

	/// A card row's button `value`, or why it can't show.
	fn card_button(value: Value) -> Result<CardButton, String> {
		let Value::Table(t) = value else {
			return Err(format!("a button is a table, not a {}", value.type_name()));
		};
		let id = opt_id(&t, "id")?.ok_or("a button has no `id`")?;
		let label = opt_id(&t, "label")?.ok_or("a button has no `label`")?;
		let selected = opt_bool(&t, "selected")?;
		Ok(CardButton { id, label, selected })
	}

	/// A card row's `chart` table, or why it can't show: its `series` (the
	/// newest [`SERIES_MAX`] kept), `marks`, `kind`, `min` and `max`.
	fn card_chart(t: &Table) -> Result<CardChart, String> {
		let kind = match opt_text(t, "kind", CARD_ID_MAX)?.as_deref() {
			None | Some("bars") => ChartKind::Bars,
			Some("spark") => ChartKind::Spark,
			Some(other) => return Err(format!("chart `kind` {other:?} is not \"bars\" or \"spark\"")),
		};
		let mut series = chart_bars(t, "series")?.ok_or("a chart has no `series`")?;
		series.drain(..series.len().saturating_sub(SERIES_MAX));
		let marks = chart_bars(t, "marks")?.unwrap_or_default();
		if marks.len() > CARD_MARKS_MAX {
			return Err(format!("{} chart marks (at most {CARD_MARKS_MAX})", marks.len()));
		}
		let bound = |key: &str| match t.get::<Value>(key).map_err(|e| e.to_string())? {
			Value::Nil => Ok(None),
			value => lua_number(&value)
				.filter(|n| n.is_finite())
				.map(Some)
				.ok_or_else(|| format!("chart `{key}` is a finite number")),
		};
		Ok(CardChart { kind, series, marks, min: bound("min")?, max: bound("max")? })
	}

	/// Chart field `key` of `t` (nil: `None`): a list of `{ value, label?,
	/// title?, tone? }` entries, or of bare numbers.
	fn chart_bars(t: &Table, key: &str) -> Result<Option<Vec<ChartBar>>, String> {
		let list = match t.get::<Value>(key).map_err(|e| e.to_string())? {
			Value::Nil => return Ok(None),
			Value::Table(list) => list,
			other => return Err(format!("chart `{key}` is a list, not a {}", other.type_name())),
		};
		let mut bars = Vec::new();
		for (at, entry) in list.sequence_values::<Value>().enumerate() {
			let entry = entry.map_err(|e| e.to_string())?;
			let bar = match entry {
				Value::Table(bar) => {
					let value = bar.get::<Value>("value").map_err(|e| e.to_string())?;
					ChartBar {
						value: lua_number(&value).ok_or_else(|| {
							format!("chart `{key}` entry {} has no number `value`", at + 1)
						})?,
						label: opt_text(&bar, "label", CARD_TEXT_MAX)?,
						title: opt_text(&bar, "title", CARD_TEXT_MAX)?,
						tone:  opt_text(&bar, "tone", CARD_ID_MAX)?,
					}
				},
				value => ChartBar {
					value: lua_number(&value).ok_or_else(|| {
						format!("chart `{key}` entry {} is a number or a table", at + 1)
					})?,
					..ChartBar::default()
				},
			};
			bars.push(bar);
		}
		Ok(Some(bars))
	}

	/// Card field `key` of `t` (nil: false): a boolean.
	fn opt_bool(t: &Table, key: &str) -> Result<bool, String> {
		match t.get::<Value>(key).map_err(|e| e.to_string())? {
			Value::Nil => Ok(false),
			Value::Boolean(on) => Ok(on),
			other => Err(format!("`{key}` is a boolean, not a {}", other.type_name())),
		}
	}

	/// Card field `key` of `t` (nil: `None`): a string of 1 to
	/// [`CARD_ID_MAX`] characters, not all blank.
	fn opt_id(t: &Table, key: &str) -> Result<Option<String>, String> {
		let s = opt_text(t, key, CARD_ID_MAX)?;
		if s.as_deref().is_some_and(|s| s.trim().is_empty()) {
			return Err(format!("`{key}` is blank"));
		}
		Ok(s)
	}

	/// Card field `key` of `t` (nil: `None`): a string of at most `max`
	/// characters.
	fn opt_text(t: &Table, key: &str, max: usize) -> Result<Option<String>, String> {
		let value = t.get::<Value>(key).map_err(|e| e.to_string())?;
		if value.is_nil() {
			return Ok(None);
		}
		let kind = value.type_name();
		let s = lua_string(value).ok_or_else(|| format!("`{key}` is a string, not a {kind}"))?;
		let chars = s.chars().count();
		if chars > max {
			return Err(format!("`{key}` is {chars} characters (at most {max})"));
		}
		Ok(Some(s))
	}

	/// Field `key` of view `t` (nil: `None`) as `read` takes it; a value
	/// `read` refuses fails, saying the field is `what`.
	fn field<T>(
		t: &Table,
		key: &str,
		what: &str,
		read: impl FnOnce(Value) -> Option<T>,
	) -> mlua::Result<Option<T>> {
		match t.get::<Value>(key)? {
			Value::Nil => Ok(None),
			value => read(value).map(Some).ok_or_else(|| {
				mlua::Error::runtime(stencil_i18n::tr!(
					"widget.view_field",
					key = key,
					kind = stencil_i18n::tr!(what)
				))
			}),
		}
	}

	/// A Lua string's text (`None` for anything else).
	fn lua_string(value: Value) -> Option<String> {
		match value {
			Value::String(s) => s.to_str().ok().map(|s| s.to_owned()),
			_ => None,
		}
	}

	/// A Lua number's value (`None` for anything else).
	const fn lua_number(value: &Value) -> Option<f64> {
		match *value {
			Value::Integer(n) => Some(n as f64),
			Value::Number(n) => Some(n),
			_ => None,
		}
	}

	/// `n` clamped to 0–1; NaN reads as 0.
	const fn unit(n: f64) -> f32 {
		if n.is_nan() {
			0.0
		} else {
			n.clamp(0.0, 1.0) as f32
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn wire_shape() {
		let widgets = vec![
			HostWidget {
				plugin: "kata".into(),
				id: "held".into(),
				name: "Held runs".into(),
				styles: vec!["text".into()],
				view: Some(WidgetView { text: "2 held".into(), ..WidgetView::default() }),
				..HostWidget::default()
			},
			HostWidget {
				plugin:         "kata".into(),
				id:             "load".into(),
				name:           "Load".into(),
				description:    "Worker load".into(),
				icon:           Some("gauge".into()),
				styles:         vec!["bar".into(), "text".into()],
				style_revision: Some(81),
				view:           None,
			},
		];
		let json = serde_json::to_string(&widgets).unwrap();
		assert_eq!(
			json,
			r#"[{"plugin":"kata","id":"held","name":"Held runs","styles":["text"],"view":{"text":"2 held"}},{"plugin":"kata","id":"load","name":"Load","description":"Worker load","icon":"gauge","styles":["bar","text"],"style_revision":81}]"#
		);
		assert_eq!(serde_json::from_str::<Vec<HostWidget>>(&json).unwrap(), widgets);
	}

	/// The view Lua chunk `src` returns.
	fn view_of(src: &str) -> mlua::Result<Option<WidgetView>> {
		let lua = mlua::Lua::new();
		view(lua.load(src).eval().unwrap())
	}

	#[test]
	fn card_rows_decode_and_cross_the_wire() {
		let v = view_of(
			r#"return { text = "2 up", card = {
				{ id = "web", label = "web", text = "http://localhost:3000",
					href = "http://localhost:3000", tone = "ok",
					actions = { { id = "stop", label = "Stop" } } },
				{ text = "idle" },
			} }"#,
		)
		.unwrap()
		.unwrap();
		assert_eq!(v.card, vec![
			CardRow {
				id: Some("web".into()),
				label: Some("web".into()),
				text: "http://localhost:3000".into(),
				href: Some("http://localhost:3000".into()),
				tone: Some("ok".into()),
				actions: vec![CardButton {
					id: "stop".into(),
					label: "Stop".into(),
					..CardButton::default()
				}],
				..CardRow::default()
			},
			CardRow { text: "idle".into(), ..CardRow::default() },
		]);
		let json = serde_json::to_string(&v).unwrap();
		assert_eq!(
			json,
			r#"{"text":"2 up","card":[{"id":"web","label":"web","text":"http://localhost:3000","href":"http://localhost:3000","tone":"ok","actions":[{"id":"stop","label":"Stop"}]},{"text":"idle"}]}"#
		);
		assert_eq!(serde_json::from_str::<WidgetView>(&json).unwrap(), v);
	}

	#[test]
	fn bad_card_rows_are_dropped() {
		let v = view_of(
			r#"local long = string.rep("x", 201)
			local four = { { id = "a", label = "A" }, { id = "b", label = "B" },
				{ id = "c", label = "C" }, { id = "d", label = "D" } }
			return { text = "", card = {
				{ text = "kept 1" },
				"not a table",
				{ label = "no text" },
				{ text = long },
				{ text = string.rep("y", 200) },
				{ text = "t", label = long },
				{ text = "t", href = "javascript:alert(1)" },
				{ text = "t", href = "http://" },
				{ text = "t", href = 5 },
				{ text = "t", actions = { { id = "stop", label = "Stop" } } },
				{ id = "r", text = "t", actions = four },
				{ id = "r", text = "t", actions = { { id = "stop" } } },
				{ id = "r", text = "t", actions = { { id = " ", label = "Stop" } } },
				{ id = "r", text = "t", actions = "stop" },
				{ id = "", text = "t" },
				{ id = "r", text = "kept 2", href = "tern-dev:servers",
					actions = { { id = "a", label = "A" }, { id = "b", label = "B" },
						{ id = "c", label = "C" } } },
			} }"#,
		)
		.unwrap()
		.unwrap();
		let texts: Vec<String> = v
			.card
			.iter()
			.map(|r| r.text.chars().take(6).collect())
			.collect();
		assert_eq!(texts, ["kept 1", "yyyyyy", "kept 2"]);
		assert_eq!(v.card[2].actions.len(), CARD_ACTIONS_MAX);
	}

	#[test]
	fn card_components_decode_and_cross_the_wire() {
		let v = view_of(
			r#"return { text = "$4.10", card = {
				{ id = "view", tabs = true, actions = {
					{ id = "budget", label = "Budget" },
					{ id = "daily", label = "Daily", selected = true } } },
				{ text = "Spend", heading = true },
				{ label = "Month", text = "$41 of $100", meter = 0.41, tone = "warn" },
				{ id = "days", chart = { kind = "bars", max = 10,
					series = { { value = 2.5, label = "Dec 17", title = "Dec 17 · $2.50" }, 4, { value = 12, tone = "error" } },
					marks = { { value = 5, title = "Daily budget" } } } },
			} }"#,
		)
		.unwrap()
		.unwrap();
		let bar = |value: f64| ChartBar { value, ..ChartBar::default() };
		assert_eq!(v.card, vec![
			CardRow {
				id: Some("view".into()),
				tabs: true,
				actions: vec![
					CardButton { id: "budget".into(), label: "Budget".into(), selected: false },
					CardButton { id: "daily".into(), label: "Daily".into(), selected: true },
				],
				..CardRow::default()
			},
			CardRow { text: "Spend".into(), heading: true, ..CardRow::default() },
			CardRow {
				label: Some("Month".into()),
				text: "$41 of $100".into(),
				tone: Some("warn".into()),
				meter: Some(0.41),
				..CardRow::default()
			},
			CardRow {
				id: Some("days".into()),
				chart: Some(CardChart {
					kind:   ChartKind::Bars,
					series: vec![
						ChartBar {
							label: Some("Dec 17".into()),
							title: Some("Dec 17 · $2.50".into()),
							..bar(2.5)
						},
						bar(4.0),
						ChartBar { tone: Some("error".into()), ..bar(12.0) },
					],
					marks:  vec![ChartBar { title: Some("Daily budget".into()), ..bar(5.0) }],
					min:    None,
					max:    Some(10.0),
				}),
				..CardRow::default()
			},
		]);
		let json = serde_json::to_string(&v.card).unwrap();
		assert_eq!(
			json,
			r#"[{"id":"view","text":"","actions":[{"id":"budget","label":"Budget"},{"id":"daily","label":"Daily","selected":true}],"tabs":true},{"text":"Spend","heading":true},{"label":"Month","text":"$41 of $100","tone":"warn","meter":0.41},{"id":"days","text":"","chart":{"kind":"bars","series":[{"value":2.5,"label":"Dec 17","title":"Dec 17 · $2.50"},{"value":4.0},{"value":12.0,"tone":"error"}],"marks":[{"value":5.0,"title":"Daily budget"}],"max":10.0}}]"#
		);
		assert_eq!(serde_json::from_str::<Vec<CardRow>>(&json).unwrap(), v.card);
		// A window that predates the components reads the rows it knows.
		let old: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
		assert!(old.iter().all(|row| row["text"].is_string()), "{json}");
		// Over the domain 0..10: a bar over `max` is full, the mark halfway.
		let (bars, marks) = v.card[3].chart.as_ref().unwrap().places();
		assert_eq!(bars, [0.25, 0.4, 1.0]);
		assert_eq!(marks, [0.5]);
		assert_eq!(v.card[3].chart.as_ref().unwrap().series[0].tip(), Some("Dec 17 · $2.50"));
	}

	#[test]
	fn chart_domain_defaults_to_the_largest_value() {
		let chart = CardChart {
			series: [1.0, 4.0, f64::NAN, -2.0]
				.map(|value| ChartBar { value, ..ChartBar::default() })
				.to_vec(),
			..CardChart::default()
		};
		assert_eq!(chart.places().0, [0.25, 1.0, 0.0, 0.0]);
		// Nothing above the floor: every bar a stub.
		let flat = CardChart { series: vec![ChartBar::default(); 2], ..CardChart::default() };
		assert_eq!(flat.places().0, [0.0, 0.0]);
	}

	#[test]
	fn bad_card_components_are_dropped() {
		let v = view_of(
			r#"local seven = {}
			for i = 1, 7 do seven[i] = { id = "t" .. i, label = "T" .. i } end
			local many = {}
			for i = 1, 130 do many[i] = i end
			return { text = "", card = {
				{ id = "r", tabs = true },
				{ id = "r", tabs = true, actions = seven },
				{ text = "t", heading = "yes" },
				{ text = "t", meter = "full" },
				{ text = "t", chart = { kind = "pie", series = { 1 } } },
				{ text = "t", chart = { series = { "x" } } },
				{ text = "t", chart = { } },
				{ text = "t", chart = "bars" },
				{ text = "t", chart = { series = { 1 }, marks = { 1, 2, 3, 4, 5 } } },
				{ text = "t", chart = { series = { 1 }, max = math.huge } },
				{ id = "r", text = "t", actions = { { id = "a", label = "A", selected = 1 } } },
				{ id = "r", tabs = true, actions = { { id = "a", label = "A" } } },
				{ chart = { kind = "spark", series = many } },
				{ meter = 0.5 },
			} }"#,
		)
		.unwrap()
		.unwrap();
		assert_eq!(v.card.len(), 2, "{:?}", v.card);
		assert!(v.card[0].tabs && v.card[0].text.is_empty());
		let spark = v.card[1].chart.as_ref().unwrap();
		assert_eq!(spark.kind, ChartKind::Spark);
		assert_eq!(spark.series.len(), SERIES_MAX);
		assert_eq!(spark.series[0].value, 11.0, "keeps the newest");
	}

	#[test]
	fn card_keeps_its_first_rows() {
		let v = view_of(
			r#"local rows = {}
			for i = 1, 40 do rows[i] = { text = tostring(i) } end
			return { text = "", card = rows }"#,
		)
		.unwrap()
		.unwrap();
		assert_eq!(v.card.len(), CARD_ROWS_MAX);
		assert_eq!(v.card[CARD_ROWS_MAX - 1].text, "32");
	}

	#[test]
	fn card_of_the_wrong_type_fails_the_view() {
		let err = view_of(r#"return { text = "", card = "rows" }"#).unwrap_err();
		assert!(
			err.to_string()
				.contains("a widget view's `card` is a list of rows"),
			"{err}"
		);
		assert_eq!(view_of(r#"return { text = "" }"#).unwrap().unwrap().card, Vec::new());
	}

	#[test]
	fn card_sliders_decode_step_and_cross_the_wire() {
		let v = view_of(
			r#"return { text = "", card = {
				{ id = "volume", label = "Volume", slider = { value = 0.21, min = 0, max = 1,
					step = 0.05, format = "percent" } },
				{ id = "gain", text = "Gain", slider = { value = 7, unit = " dB " } },
			} }"#,
		)
		.unwrap()
		.unwrap();
		assert_eq!(v.card[0].text, "", "a slider needs no text");
		let volume = v.card[0].slider.as_ref().unwrap();
		assert_eq!(volume.step_count(), 21);
		assert_eq!(volume.at(), 4, "0.21 sits nearest 0.20");
		let steps = volume.steps();
		assert_eq!(steps[4], (0.2, "20%".to_owned()));
		assert_eq!(steps[20], (1.0, "100%".to_owned()));
		// Without `min`, `max` and `step`: 0 to 100 by 1, as a view's slider.
		let gain = v.card[1].slider.as_ref().unwrap();
		assert_eq!((gain.min, gain.max, gain.step, gain.unit.as_str()), (0.0, 100.0, 1.0, "dB"));
		assert_eq!(gain.steps()[7].1, "7 dB");
		let json = serde_json::to_string(&v.card).unwrap();
		assert_eq!(
			json,
			r#"[{"id":"volume","label":"Volume","text":"","slider":{"value":0.21,"min":0.0,"max":1.0,"step":0.05,"format":"percent"}},{"id":"gain","text":"Gain","slider":{"value":7.0,"min":0.0,"max":100.0,"step":1.0,"format":"number","unit":"dB"}}]"#
		);
		assert_eq!(serde_json::from_str::<Vec<CardRow>>(&json).unwrap(), v.card);
	}

	#[test]
	fn bad_card_sliders_are_dropped() {
		let v = view_of(
			r#"return { text = "", card = {
				{ text = "no id", slider = { value = 1 } },
				{ id = "r", slider = { } },
				{ id = "r", slider = { value = "1" } },
				{ id = "r", slider = { value = 0 / 0 } },
				{ id = "r", slider = { value = 1, min = 5, max = 1 } },
				{ id = "r", slider = { value = 1, step = 0 } },
				{ id = "r", slider = { value = 1, step = 0.01 } },
				{ id = "r", slider = { value = 1, step = 1e-300 } },
				{ id = "r", slider = { value = 1, format = "money" } },
				{ id = "r", slider = "loud" },
				{ id = "r", slider = { value = 250 } },
			} }"#,
		)
		.unwrap()
		.unwrap();
		assert_eq!(v.card.len(), 1, "{:?}", v.card);
		let kept = v.card[0].slider.as_ref().unwrap();
		assert_eq!(kept.at(), 100, "a value past `max` sits on the last step");
	}

	#[test]
	fn card_links() {
		for ok in [
			"https://example.com",
			"HTTP://localhost:3000/x?y",
			"file:///tmp/a.log",
			"tern-dev:servers/web",
		] {
			assert!(href_ok(ok), "{ok}");
		}
		for bad in [
			"javascript:alert(1)",
			"http://",
			"https:example.com",
			"ssh://host",
			"tern-:x",
			"tern-d_v:x",
			"localhost:3000",
			"/tmp/a.log",
			"http://a\nb",
		] {
			assert!(!href_ok(bad), "{bad}");
		}
	}
}
