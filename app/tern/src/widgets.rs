//! The widget bar's model: the widgets a window shows along its foot
//! ([`Settings::widgets`](crate::settings::Settings::widgets)) and the catalog
//! they come from.
//!
//! Each widget draws in one of its styles ([`StyleDef`]); the bar's [`Look`]
//! sets them apart. The view draws and edits them (`view::widgets`); each of
//! Tern's widgets lists its styles and draws itself in `view::widgets::skins`.
//!
//! A widget is named by its id ([`Kind::of`]):
//!
//! | id | widget |
//! |---|---|
//! | `cwd` `git` `lsp` `run` `lines` `size` `status` | the focused pane's directory, branch, language server, last command, scrollback, grid size, and plugin status segments |
//! | `cpu` `memory` `gpu` `disk` `network` `load` | the meters of the focused pane's host ([`stencil_procs::Vitals`]) |
//! | `agents` `clock` `version` `spacer` | the agents at work, the time, Tern's version (and an update ready), a flexible gap |
//! | `usage:<provider>` | one provider's usage limits as omp reports them (`crate::usage`) |
//! | `<plugin>/<widget>` | a plugin's widget (`tern.chrome.widget`) |
//!
//! The bar shows while it holds a widget; it holds none by default. What the
//! status line showed before widgets is [`CLASSIC`]. An id this build does
//! not know (a plugin not loaded, a provider omp no longer reports) stays
//! where it is and draws nothing, except in the editor, which offers to
//! remove it.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

/// A style a widget offers: its word and its name in the widget's menu.
///
/// Settings, `data-style` and scenario commands (`ID@STYLE`) name it by its
/// word. Tern's widgets each list their own (`view::widgets::skins`); a
/// plugin's offer the generic [`Style`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StyleDef {
	/// Its word (`graph`, `cores`).
	pub word:  &'static str,
	/// Its menu name (`Graph`, `Cores`).
	pub label: &'static str,
}

/// The generic ways a value draws: what plugins' widgets offer, and the
/// styles Tern's own widgets share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Grammar)]
#[serde(rename_all = "lowercase")]
pub enum Style {
	/// The value as text alone (`23%`, `12.1 GB`).
	#[op("text")]
	Text,
	/// A short bar filled to the value, then the text.
	#[op("bar")]
	Bar,
	/// A small ring filled to the value, then the text.
	#[op("ring")]
	Ring,
	/// The value's recent past as a sparkline, then the text.
	#[op("graph")]
	Graph,
}

impl Style {
	/// Every generic style.
	pub const ALL: [Self; 4] = [Self::Text, Self::Bar, Self::Ring, Self::Graph];

	/// The style named `word`.
	pub fn from_word(word: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|s| s.word() == word)
	}

	/// It as a widget's style.
	pub const fn def(self) -> StyleDef {
		StyleDef { word: self.word(), label: self.label() }
	}

	/// The style's name in the widget's menu.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Text => "Text",
			Self::Bar => "Bar",
			Self::Ring => "Ring",
			Self::Graph => "Graph",
		}
	}

	/// The word settings and `data-style` name it by.
	pub const fn word(self) -> &'static str {
		match self {
			Self::Text => "text",
			Self::Bar => "bar",
			Self::Ring => "ring",
			Self::Graph => "graph",
		}
	}
}

/// How the bar sets its widgets apart (`html.tn-wl-*`), whatever each
/// draws: Settings › Appearance › Widget bar style, the editor's header, and
/// the palette's Widget bar style commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Grammar)]
#[serde(rename_all = "lowercase")]
pub enum Look {
	/// Bare on the bar, an even space apart.
	#[default]
	#[op("plain")]
	Plain,
	/// Each on a soft capsule.
	#[op("pills")]
	Pills,
	/// Each in a hairline capsule.
	#[op("outline")]
	Outline,
	/// Hairlines between them.
	#[op("divided")]
	Divided,
}

impl Look {
	/// Every look, in the pickers' order.
	pub const ALL: [Self; 4] = [Self::Plain, Self::Pills, Self::Outline, Self::Divided];

	/// Its name in the pickers and the palette.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Plain => "Plain",
			Self::Pills => "Pills",
			Self::Outline => "Outline",
			Self::Divided => "Divided",
		}
	}

	/// The word settings and the pickers name it by.
	pub const fn word(self) -> &'static str {
		match self {
			Self::Plain => "plain",
			Self::Pills => "pills",
			Self::Outline => "outline",
			Self::Divided => "divided",
		}
	}

	/// The `html` class the sheet reads.
	pub const fn class(self) -> &'static str {
		match self {
			Self::Plain => "tn-wl-plain",
			Self::Pills => "tn-wl-pills",
			Self::Outline => "tn-wl-outline",
			Self::Divided => "tn-wl-divided",
		}
	}
}

/// A widget Tern draws itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Builtin {
	/// The focused pane's directory.
	Cwd,
	/// The focused pane's branch and changes.
	Git,
	/// The language server attached to the focused source file.
	Lsp,
	/// The focused pane's running command, else how its last one ended.
	Run,
	/// The focused pane's scrollback lines.
	Lines,
	/// The focused pane's grid size.
	Size,
	/// Every plugin's status segments for the focused pane
	/// (`tern.chrome.status`).
	Status,
	/// This machine's CPU load.
	Cpu,
	/// This machine's memory in use.
	Memory,
	/// This machine's GPU load.
	Gpu,
	/// The disk holding the home directory: how full it is.
	Disk,
	/// This machine's network traffic.
	Network,
	/// This machine's load average.
	Load,
	/// The agents at work and those waiting on the user.
	Agents,
	/// The time of day.
	Clock,
	/// Tern's version, and the one a restart brings once an update is ready.
	Version,
	/// A flexible gap: the widgets after it go to the bar's far end.
	Spacer,
}

impl Builtin {
	/// Every builtin, in the editor's order.
	pub const ALL: [Self; 17] = [
		Self::Cwd,
		Self::Git,
		Self::Lsp,
		Self::Run,
		Self::Lines,
		Self::Size,
		Self::Status,
		Self::Cpu,
		Self::Memory,
		Self::Gpu,
		Self::Disk,
		Self::Network,
		Self::Load,
		Self::Agents,
		Self::Clock,
		Self::Version,
		Self::Spacer,
	];

	/// Its id in settings and scenario commands.
	pub const fn id(self) -> &'static str {
		match self {
			Self::Cwd => "cwd",
			Self::Git => "git",
			Self::Lsp => "lsp",
			Self::Run => "run",
			Self::Lines => "lines",
			Self::Size => "size",
			Self::Status => "status",
			Self::Cpu => "cpu",
			Self::Memory => "memory",
			Self::Gpu => "gpu",
			Self::Disk => "disk",
			Self::Network => "network",
			Self::Load => "load",
			Self::Agents => "agents",
			Self::Clock => "clock",
			Self::Version => "version",
			Self::Spacer => "spacer",
		}
	}

	/// The builtin named `id`.
	pub fn from_id(id: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|b| b.id() == id)
	}

	/// Its name in the editor.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Cwd => "Directory",
			Self::Git => "Branch",
			Self::Lsp => "Language Server",
			Self::Run => "Last command",
			Self::Lines => "Scrollback",
			Self::Size => "Grid size",
			Self::Status => "Plugin segments",
			Self::Cpu => "CPU",
			Self::Memory => "Memory",
			Self::Gpu => "GPU",
			Self::Disk => "Disk",
			Self::Network => "Network",
			Self::Load => "Load average",
			Self::Agents => "Agents",
			Self::Clock => "Clock",
			Self::Version => "Version",
			Self::Spacer => "Flexible space",
		}
	}

	/// What it shows, as the editor's tile says.
	pub const fn about(self) -> &'static str {
		match self {
			Self::Cwd => "The focused pane's directory",
			Self::Git => "Its branch and changes",
			Self::Lsp => "The focused file’s language server and its status",
			Self::Run => "What it runs, or how the last command ended",
			Self::Lines => "Lines of scrollback",
			Self::Size => "Columns × rows",
			Self::Status => "What plugins add for the focused pane",
			Self::Cpu => "Processor load across every core",
			Self::Memory => "Memory in use",
			Self::Gpu => "Graphics processor load",
			Self::Disk => "Space used on the home volume",
			Self::Network => "Download and upload speed",
			Self::Load => "Runnable processes, 1, 5 and 15 minutes",
			Self::Agents => "Agents working, and those waiting on you",
			Self::Clock => "The time",
			Self::Version => "Tern's version, and an update ready to install",
			Self::Spacer => "Pushes the widgets after it to the far end",
		}
	}

	/// Its icon (the editor's tile; the meters draw it before their value).
	pub const fn icon(self) -> Icon {
		match self {
			Self::Cwd => Icon::Folder,
			Self::Git => Icon::Branch,
			Self::Lsp => Icon::Code,
			Self::Run => Icon::Run,
			Self::Lines => Icon::List,
			Self::Size => Icon::Grid,
			Self::Status => Icon::Puzzle,
			Self::Cpu => Icon::Cpu,
			Self::Memory => Icon::Ram,
			Self::Gpu => Icon::Monitor,
			Self::Disk => Icon::Cylinder,
			Self::Network => Icon::Globe,
			Self::Load => Icon::Gauge,
			Self::Agents => Icon::Sparkle,
			Self::Clock => Icon::Clock,
			Self::Version => Icon::Tern,
			Self::Spacer => Icon::Columns,
		}
	}

	/// The editor's section it is listed in.
	pub const fn group(self) -> Group {
		match self {
			Self::Cwd
			| Self::Git
			| Self::Lsp
			| Self::Run
			| Self::Lines
			| Self::Size
			| Self::Status => Group::Pane,
			Self::Cpu | Self::Memory | Self::Gpu | Self::Disk | Self::Network | Self::Load => {
				Group::System
			},
			Self::Agents | Self::Clock | Self::Version | Self::Spacer => Group::General,
		}
	}

	/// Whether it reads the meters ([`stencil_procs::Vitals`]) of the
	/// focused pane's host.
	pub const fn metered(self) -> bool {
		matches!(self.group(), Group::System)
	}
}

/// A section of the editor's gallery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
	/// The focused pane's facts.
	Pane,
	/// This machine's meters.
	System,
	/// Providers' usage limits (omp).
	Usage,
	/// Agents, the clock, the version and the spacer.
	General,
	/// Plugins' widgets.
	Plugins,
}

impl Group {
	/// Every section, in the gallery's order.
	pub const ALL: [Self; 5] = [Self::Pane, Self::System, Self::Usage, Self::General, Self::Plugins];

	/// The section's heading.
	pub const fn title(self) -> &'static str {
		match self {
			Self::Pane => "Focused pane",
			Self::System => "This computer",
			Self::Usage => "AI usage",
			Self::General => "General",
			Self::Plugins => "Plugins",
		}
	}
}

/// What a widget id names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind<'a> {
	/// A builtin.
	Builtin(Builtin),
	/// Provider `.0`'s usage limits (`usage:<provider>`).
	Usage(&'a str),
	/// Plugin `plugin`'s widget `widget` (`<plugin>/<widget>`).
	Plugin {
		/// The plugin's id.
		plugin: &'a str,
		/// The widget's id within the plugin.
		widget: &'a str,
	},
}

impl<'a> Kind<'a> {
	/// What `id` names; `None` for an id no widget could have (empty, or
	/// an empty provider, plugin or widget part).
	pub fn of(id: &'a str) -> Option<Self> {
		if let Some(provider) = id.strip_prefix("usage:") {
			return (!provider.is_empty()).then_some(Self::Usage(provider));
		}
		if let Some((plugin, widget)) = id.split_once('/') {
			return (!plugin.is_empty() && !widget.is_empty())
				.then_some(Self::Plugin { plugin, widget });
		}
		Builtin::from_id(id).map(Self::Builtin)
	}
}

/// The id of provider `provider`'s usage widget.
pub fn usage_id(provider: &str) -> String {
	format!("usage:{provider}")
}

/// The id of plugin `plugin`'s widget `widget`.
pub fn plugin_id(plugin: &str, widget: &str) -> String {
	format!("{plugin}/{widget}")
}

/// A widget in the bar: which, and how it draws.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Placed {
	/// Which widget ([`Kind::of`]).
	pub id:    String,
	/// The word of the style it draws in ([`StyleDef::word`]); `None`, or a
	/// style it does not offer, is its default.
	#[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "style_lenient")]
	pub style: Option<String>,
}

impl Placed {
	/// Widget `id` in its default style.
	pub fn new(id: impl Into<String>) -> Self {
		Self { id: id.into(), style: None }
	}

	/// What it names.
	pub fn kind(&self) -> Option<Kind<'_>> {
		Kind::of(&self.id)
	}

	/// The style it draws in among `offered` (the widget's, its default
	/// first): its own when offered, else the default (text without any).
	pub fn style_in(&self, offered: &[StyleDef]) -> StyleDef {
		self
			.style
			.as_deref()
			.and_then(|word| offered.iter().find(|s| s.word == word))
			.or_else(|| offered.first())
			.copied()
			.unwrap_or(Style::Text.def())
	}
}

/// What the status line showed before widgets: the focused pane's
/// directory, branch and last command, then (at the far end) its
/// scrollback, grid size and the plugins' segments.
pub const CLASSIC: [Builtin; 7] = [
	Builtin::Cwd,
	Builtin::Git,
	Builtin::Run,
	Builtin::Spacer,
	Builtin::Lines,
	Builtin::Size,
	Builtin::Status,
];

/// [`CLASSIC`] as placed widgets.
pub fn classic() -> Vec<Placed> {
	CLASSIC.iter().map(|b| Placed::new(b.id())).collect()
}

/// Whether `widgets` holds `builtin`.
pub fn holds(widgets: &[Placed], builtin: Builtin) -> bool {
	widgets.iter().any(|w| w.id == builtin.id())
}

/// [`Settings::widgets`](crate::settings::Settings::widgets) read
/// leniently: entries that don't read as a widget (no id, not an object)
/// are left out one by one, and anything but a list reads as none.
///
/// # Errors
/// Only when `d` itself fails to produce a value.
pub fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Placed>, D::Error> {
	let Value::Array(entries) = Value::deserialize(d)? else {
		return Ok(Vec::new());
	};
	Ok(entries
		.into_iter()
		.filter_map(|entry| Placed::deserialize(entry).ok())
		.filter(|w| !w.id.is_empty())
		.collect())
}

/// [`Settings::widget_look`](crate::settings::Settings::widget_look) read
/// leniently: a word this build does not know is the default.
///
/// # Errors
/// Only when `d` itself fails to produce a value.
pub fn look_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Look, D::Error> {
	let value = Value::deserialize(d)?;
	Ok(Look::deserialize(value).unwrap_or_default())
}

/// [`Placed::style`] read leniently: anything but a word is none (a word the
/// widget does not offer draws its default: [`Placed::style_in`]).
fn style_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
	let value = Value::deserialize(d)?;
	Ok(value.as_str().filter(|w| !w.is_empty()).map(str::to_owned))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ids_name_builtins_providers_and_plugins() {
		assert_eq!(Kind::of("cpu"), Some(Kind::Builtin(Builtin::Cpu)));
		assert_eq!(Kind::of("usage:anthropic"), Some(Kind::Usage("anthropic")));
		assert_eq!(Kind::of("hello/clock"), Some(Kind::Plugin { plugin: "hello", widget: "clock" }));
		for bad in ["", "usage:", "/clock", "hello/", "bogus"] {
			assert_eq!(Kind::of(bad), None, "{bad:?}");
		}
		for b in Builtin::ALL {
			assert_eq!(Kind::of(b.id()), Some(Kind::Builtin(b)));
		}
	}

	#[test]
	fn a_style_the_widget_lacks_draws_its_default() {
		let offered = [Style::Graph.def(), Style::Ring.def()];
		let mut w = Placed::new("cpu");
		assert_eq!(w.style_in(&offered), Style::Graph.def());
		w.style = Some(String::from("ring"));
		assert_eq!(w.style_in(&offered), Style::Ring.def());
		w.style = Some(String::from("sideways"));
		assert_eq!(w.style_in(&offered), Style::Graph.def());
		assert_eq!(w.style_in(&[]), Style::Text.def());
	}

	#[test]
	fn lists_read_entry_by_entry() {
		#[derive(Deserialize)]
		struct S {
			#[serde(deserialize_with = "lenient")]
			widgets: Vec<Placed>,
		}
		let read: S = serde_json::from_str(
			r#"{"widgets": [{"id": "cpu", "style": "graph"}, "cwd", {"style": "bar"},
			{"id": "memory", "style": 3}, {"id": "hello/clock"}, {"id": ""}]}"#,
		)
		.expect("parse");
		assert_eq!(read.widgets, [
			Placed { id: String::from("cpu"), style: Some(String::from("graph")) },
			Placed::new("memory"),
			Placed::new("hello/clock"),
		]);
		let read: S = serde_json::from_str(r#"{"widgets": true}"#).expect("parse");
		assert!(read.widgets.is_empty());
		let json = serde_json::to_string(&[Placed::new("cpu")]).expect("json");
		assert_eq!(json, r#"[{"id":"cpu"}]"#);
	}
}
