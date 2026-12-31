//! Whole-tree preferences: Carly's `inspect settings` and `configure` tools
//! and `cx.settings`.
//!
//! Both tools act on the window's settings, or on a remote host's own (the
//! preferences whose [`side`] is the host's, kept in that machine's
//! `settings.json`) through its daemon: [`inspect_host`], [`configure_host`]
//! and the [`HostWait`] for its answer.

use std::{
	collections::{BTreeMap, btree_map::Entry},
	time::Duration,
};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use stencil_settings::{Schema, Side};
use tern_carly::Answer;
use web_time::Instant;

use crate::{
	session::{host_prefs::HostPrefs, hosts::HostId},
	settings::{Settings, schema, side},
	view::Tern,
};

/// How long a remote host's daemon gets to answer for its preferences.
const HOST_WAIT: Duration = Duration::from_secs(10);

/// `key` without the `terminal.` prefix its leaves also answer to.
pub fn canonical(key: &str) -> &str {
	key.strip_prefix("terminal.").unwrap_or(key)
}

/// `settings` as a JSON tree for plugins, scripts and Carly to read: the
/// browser proxy goes without its login, which is the user's alone.
pub fn tree(settings: &Settings) -> Result<Value, String> {
	let mut tree = whole(settings)?;
	if let Some(proxy) = &settings.browser_proxy {
		tree["browser_proxy"] = json!(proxy.without_login());
	}
	Ok(tree)
}

/// `settings` as a JSON tree with every secret in it, to change and read
/// back as [`Settings`].
fn whole(settings: &Settings) -> Result<Value, String> {
	serde_json::to_value(settings).map_err(|error| error.to_string())
}

/// The value at dotted `key` in `tree`.
pub fn lookup<'a>(tree: &'a Value, key: &str) -> Result<&'a Value, String> {
	let mut value = tree;
	for part in key.split('.') {
		value = value.get(part).ok_or_else(|| {
			stencil_i18n::tr!(
				"cli.plugins_ops_settings.unknown_preference",
				key = stencil_i18n::Arg::display(&key),
			)
		})?;
	}
	Ok(value)
}

fn flatten(value: &Value, prefix: &str, out: &mut BTreeMap<String, Value>) {
	if let Some(object) = value
		.as_object()
		.filter(|object| !object.is_empty() && (prefix.is_empty() || schema::is_section(prefix)))
	{
		for (key, value) in object {
			let key = if prefix.is_empty() {
				key.clone()
			} else {
				format!("{prefix}.{key}")
			};
			flatten(value, &key, out);
		}
	} else {
		out.insert(prefix.to_owned(), value.clone());
	}
}

/// Every leaf under dotted `prefix` with its value.
pub fn list(settings: &Settings, prefix: &str) -> Result<Value, String> {
	let mut values = BTreeMap::new();
	flatten(&tree(settings)?, "", &mut values);
	let prefix = canonical(prefix);
	values.retain(|key, _| key.starts_with(prefix));
	serde_json::to_value(values).map_err(|error| error.to_string())
}

/// What Carly's `inspect object="settings"` reads instead of a typed schema.
///
/// `settings`, each preference whose dotted key starts with `prefix` by that
/// key, and `changed`, those of them off their defaults (what
/// `settings.json` keeps). Without a prefix each preference is its value
/// alone, which keeps the whole tree short enough to read in one answer;
/// with one, its [`meta`] and `value`.
///
/// # Errors
///
/// No preference starts with `prefix`.
pub fn overview(settings: &Settings, prefix: &str) -> Result<Map<String, Value>, String> {
	overview_where(settings, prefix, |_| true)
}

/// [`overview`] of the preferences a machine keeps for itself (side `host`
/// or `both`): what `inspect object="settings"` lists for a remote host.
pub fn host_overview(settings: &Settings, prefix: &str) -> Result<Map<String, Value>, String> {
	overview_where(settings, prefix, |key| side::of(key).is_some_and(Side::host))
}

fn overview_where(
	settings: &Settings,
	prefix: &str,
	keep: impl Fn(&str) -> bool,
) -> Result<Map<String, Value>, String> {
	let (Value::Object(values), Value::Object(defaults)) =
		(list(settings, prefix)?, list(&Settings::default(), prefix)?)
	else {
		return Err(
			stencil_i18n::tr!("cli.plugins_ops_settings.settings_must_serialize_as_an_object")
				.into_owned(),
		);
	};
	let mut entries = Map::new();
	let mut changed = Vec::new();
	for (key, value) in values.into_iter().filter(|(key, _)| keep(key)) {
		if defaults.get(&key) != Some(&value) {
			changed.push(key.clone());
		}
		let entry = if prefix.is_empty() {
			value
		} else {
			let mut entry = meta(&key)?;
			entry.insert(String::from("value"), value);
			Value::Object(entry)
		};
		entries.insert(key, entry);
	}
	if entries.is_empty() {
		return Err(stencil_i18n::tr!(
			"cli.plugins_ops_settings.no_setting_starts_with",
			prefix = stencil_i18n::Arg::display(&prefix),
		));
	}
	Ok(Map::from_iter([
		(String::from("settings"), Value::Object(entries)),
		(String::from("changed"), json!(changed)),
	]))
}

/// A preference's type, choices, effective range, nullability, side and Rust
/// documentation, shared by `describe` and [`overview`]; absent facts are
/// left out.
fn meta(key: &str) -> Result<Map<String, Value>, String> {
	let shape = schema::shape(key);
	let variants = match key {
		"layout" => json!(crate::settings::Layout::ALL.map(|choice| choice.label())),
		"keymap" => json!(crate::settings::KeymapPreset::ALL.map(|choice| choice.name())),
		#[cfg(desktop)]
		"cloud.size" => json!(crate::settings::cloud::MachineSize::ALL.map(|choice| choice.wire())),
		"prompt_style" => json!(stencil_term::PromptStyle::ALL.map(|style| style.name())),
		_ if key.starts_with("prompt_parts.") => prompt_part_choices(key),
		_ if !shape.variants.is_empty() => json!(shape.variants),
		_ => Value::Null,
	};
	let kind = if variants.is_array() {
		"enum"
	} else if shape.kind == "object" || key == "prompt_parts.layout" {
		"table"
	} else if matches!(key, "prompt_parts.line_end" | "prompt_parts.icons" | "prompt_parts.spaced") {
		"boolean"
	} else {
		shape.kind
	};
	let mut meta = Map::new();
	meta.insert(String::from("type"), json!(kind));
	if variants.is_array() {
		meta.insert(String::from("enum"), variants);
	}
	if let Some(range) = effective_range(key, shape.range)? {
		meta.insert(String::from("range"), range);
	}
	if shape.nullable {
		meta.insert(String::from("nullable"), json!(true));
	}
	if key == "prompt_parts.layout" {
		// What `left` and `right` may list.
		meta.insert(String::from("elements"), json!(crate::settings::prompt_segment_names()));
	}
	if key == "prompt_parts.char" {
		meta.insert(String::from("custom"), json!("custom:<one or two columns>"));
	}
	if let Some(side) = side::of(key) {
		// Whose value counts: the window's, the machine running the
		// programs', or each machine its own.
		let name = match (side.host(), side.viewer()) {
			(true, true) => "both",
			(true, false) => "host",
			_ => "viewer",
		};
		meta.insert(String::from("side"), json!(name));
	}
	if let Some(doc) = Settings::doc(&key.split('.').collect::<Vec<_>>()) {
		meta.insert(String::from("doc"), json!(doc));
	}
	Ok(meta)
}

/// The appearance theme setting `key` keeps a theme for (`theme_dark`:
/// dark); `None` for every other key.
fn theme_slot(key: &str) -> Option<bool> {
	match key {
		"theme_dark" => Some(true),
		"theme_light" => Some(false),
		_ => None,
	}
}

/// What `describe` says about `key`: its metadata and default (and for the
/// theme keys the ids of the themes with a look for that appearance).
pub fn describe(app: &Tern, key: &str) -> Result<Value, String> {
	let key = canonical(key);
	let defaults = tree(&Settings::default())?;
	let mut meta = meta(key)?;
	meta.insert(String::from("default"), lookup(&defaults, key)?.clone());
	if let Some(dark) = theme_slot(key) {
		let themes: Vec<_> = app
			.session
			.themes
			.looks(dark)
			.map(|(_, theme)| theme.id.as_str())
			.collect();
		meta.insert(String::from("type"), json!("enum"));
		meta.insert(String::from("enum"), json!(themes));
	}
	Ok(Value::Object(meta))
}

fn effective_range(key: &str, range: Option<Value>) -> Result<Option<Value>, String> {
	let Some(mut range) = range else {
		return Ok(None);
	};
	for edge in ["min", "max"] {
		let mut value = tree(&Settings::default())?;
		replace(&mut value, key, range[edge].clone())?;
		let mut settings: Settings =
			serde_json::from_value(value).map_err(|error| error.to_string())?;
		settings.clamp();
		range[edge] = lookup(&tree(&settings)?, key)?.clone();
	}
	Ok(Some(range))
}

fn replace(tree: &mut Value, key: &str, value: Value) -> Result<(), String> {
	let mut slot = &mut *tree;
	for part in key.split('.') {
		slot = slot.get_mut(part).ok_or_else(|| {
			stencil_i18n::tr!(
				"cli.plugins_ops_settings.unknown_preference",
				key = stencil_i18n::Arg::display(&key),
			)
		})?;
	}
	// A tagged enum (e.g. background.source) changes variants as one
	// value, not by merging the new tag into the old one.
	if key != "keybinds"
		&& let Some(incoming) = value.as_object().filter(|_| slot.is_object())
		&& schema::shape(key).kind != "enum"
	{
		for (field, value) in incoming {
			replace(tree, &format!("{key}.{field}"), value.clone())?;
		}
		return Ok(());
	}
	*slot = value;
	Ok(())
}

/// The names a prompt part (`prompt_parts.<part>`) takes, `null` for one
/// that isn't a choice of names.
fn prompt_part_choices(key: &str) -> Value {
	use stencil_term::prompt_bar::design::{
		Clock, DirFormat, Fill, Frame, Gap, GitFormat, Palette, PromptChar, Separator,
	};
	/// The stored names of `all`.
	fn names<T: Copy>(all: &[T], name: fn(T) -> &'static str) -> Value {
		json!(all.iter().map(|&c| name(c)).collect::<Vec<_>>())
	}
	match key.trim_start_matches("prompt_parts.") {
		"palette" => names(Palette::ALL, Palette::name),
		"fill" => names(Fill::ALL, Fill::name),
		"shape" => names(&stencil_term::PromptShape::ALL, stencil_term::PromptShape::name),
		"frame" => names(Frame::ALL, Frame::name),
		"gap" => names(Gap::ALL, Gap::name),
		"char" => json!(
			PromptChar::ALL
				.iter()
				.map(PromptChar::name)
				.collect::<Vec<_>>()
		),
		"separator" => names(Separator::ALL, Separator::name),
		"git" => names(GitFormat::ALL, GitFormat::name),
		"dir" => names(DirFormat::ALL, DirFormat::name),
		"clock" => names(Clock::ALL, Clock::name),
		_ => Value::Null,
	}
}

/// `prompt_parts`: each part `null` (the preset's) or one of its names
/// ([`prompt_part_choices`]; the prompt character also `custom:<text>`),
/// the switches booleans, the layout `left` and `right` lists of known
/// element names.
fn validate_parts(parts: &Value) -> Result<(), String> {
	let parts = parts.as_object().ok_or("prompt_parts must be a table")?;
	for (part, value) in parts {
		let key = format!("prompt_parts.{part}");
		match part.as_str() {
			"collapse" if !value.is_boolean() => {
				return Err(
					stencil_i18n::tr!(
						"cli.plugins_ops_settings.prompt_parts_collapse_must_be_a_boolean"
					)
					.into_owned(),
				);
			},
			"line_end" | "icons" | "spaced" if !(value.is_null() || value.is_boolean()) => {
				return Err(stencil_i18n::tr!(
					"cli.plugins_ops_settings.is_null_or_a_boolean",
					key = stencil_i18n::Arg::display(&key),
				));
			},
			"layout" => validate_layout(value)?,
			"char" if !value.is_null() => {
				value
					.as_str()
					.and_then(stencil_term::prompt_bar::design::PromptChar::parse)
					.ok_or_else(|| {
						stencil_i18n::tr!(
							"cli.plugins_ops_settings.unknown_describe_lists_its_values_or_custom",
							key = stencil_i18n::Arg::display(&key),
						)
					})?;
			},
			_ => {
				let choices = prompt_part_choices(&key);
				if let (Some(choices), false) = (choices.as_array(), value.is_null())
					&& !choices.contains(value)
				{
					return Err(stencil_i18n::tr!(
						"cli.plugins_ops_settings.unknown_describe_lists_its_values",
						key = stencil_i18n::Arg::display(&key),
					));
				}
			},
		}
	}
	Ok(())
}

/// `prompt_parts.layout`: `null`, or `left` and `right` lists of known
/// element names.
fn validate_layout(value: &Value) -> Result<(), String> {
	if value.is_null() {
		return Ok(());
	}
	let layout = value
		.as_object()
		.and_then(|_| serde_json::from_value::<stencil_term::Layout>(value.clone()).ok())
		.ok_or("prompt_parts.layout is null or {\"left\": [names], \"right\": [names]}")?;
	let known = crate::settings::prompt_segment_names();
	match layout
		.left
		.iter()
		.chain(&layout.right)
		.find(|name| !known.contains(&name.as_str()))
	{
		Some(name) => Err(stencil_i18n::tr!(
			"cli.plugins_ops_settings.unknown_prompt_segment_describe_prompt_parts_layout",
			name = stencil_i18n::Arg::display(&name),
		)),
		None => Ok(()),
	}
}

fn validate_special(value: &Value, app: &Tern) -> Result<(), String> {
	let layout = value["layout"].as_str().ok_or("layout must be a string")?;
	if !crate::settings::Layout::ALL
		.iter()
		.any(|choice| choice.label() == layout)
	{
		return Err(stencil_i18n::tr!(
			"cli.plugins_ops_settings.unknown_layout",
			layout = stencil_i18n::Arg::display(&layout),
		));
	}
	let keymap = value["keymap"].as_str().ok_or("keymap must be a string")?;
	if !crate::settings::KeymapPreset::ALL
		.iter()
		.any(|choice| choice.name() == keymap)
	{
		return Err(stencil_i18n::tr!(
			"cli.plugins_ops_settings.unknown_keymap",
			keymap = stencil_i18n::Arg::display(&keymap),
		));
	}
	#[cfg(desktop)]
	{
		let size = value["cloud"]["size"]
			.as_str()
			.ok_or("cloud.size must be a string")?;
		if !crate::settings::cloud::MachineSize::ALL
			.iter()
			.any(|choice| choice.wire() == size)
		{
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.unknown_cloud_size",
				size = stencil_i18n::Arg::display(&size),
			));
		}
	}
	let widgets = value["widgets"]
		.as_array()
		.ok_or("widgets must be a list of {id, style} objects")?;
	for widget in widgets {
		if widget["id"].as_str().is_none_or(str::is_empty) {
			return Err(
				stencil_i18n::tr!("cli.plugins_ops_settings.each_widget_needs_a_non_empty_string")
					.into_owned(),
			);
		}
		let style = &widget["style"];
		if !style.is_null() && style.as_str().is_none_or(str::is_empty) {
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.a_widget_s_style_is_the_word",
				style = stencil_i18n::Arg::display(&style),
			));
		}
	}
	for key in ["adjust_cell_width", "adjust_cell_height"] {
		if stencil_kit::cell::CellAdjust::deserialize(&value[key]).is_err() {
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.takes_whole_px_or_a_percentage",
				key = stencil_i18n::Arg::display(&key),
			));
		}
	}
	if value["prompt_style"]
		.as_str()
		.is_none_or(|name| stencil_term::PromptStyle::parse(name).is_none())
	{
		return Err(
			stencil_i18n::tr!(
				"cli.plugins_ops_settings.unknown_prompt_style_describe_lists_its_values"
			)
			.into_owned(),
		);
	}
	validate_parts(&value["prompt_parts"])?;
	for (key, previous) in [
		("theme_dark", &app.session.settings.theme_dark),
		("theme_light", &app.session.settings.theme_light),
	] {
		if value[key].as_str() == previous.as_deref() {
			continue;
		}
		if let Some(name) = value[key].as_str()
			&& theme_slot(key).is_some_and(|dark| app.session.themes.find(name, dark).is_none())
		{
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.unknown_theme_inspect_object_settings_and_cx",
				name = stencil_i18n::Arg::display(&name),
			));
		}
	}
	Ok(())
}

/// Validates a whole patch before applying it through normal preference
/// mutators.
pub fn set_many(app: &mut Tern, changes: &Map<String, Value>) -> Result<(), String> {
	let next = patched(app, changes)?;
	apply(app, next)
}

/// The window's settings with `changes`, validated but not applied. The
/// browser proxy written back as [`tree`] reads it keeps its login.
pub fn patched(app: &Tern, changes: &Map<String, Value>) -> Result<Settings, String> {
	let settings = &app.session.settings;
	let mut value = whole(settings)?;
	let mut keys = Vec::new();
	for (key, change) in changes {
		let key = canonical(key);
		if keys.iter().any(|other: &&str| {
			*other == key
				|| other
					.strip_prefix(key)
					.is_some_and(|rest| rest.starts_with('.'))
				|| key
					.strip_prefix(*other)
					.is_some_and(|rest| rest.starts_with('.'))
		}) {
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.overlapping_preference",
				key = stencil_i18n::Arg::display(&key),
			));
		}
		keys.push(key);
		if key == "browser_proxy"
			&& let Some(proxy) = &settings.browser_proxy
			&& change.as_str() == Some(proxy.without_login().as_str())
		{
			continue;
		}
		replace(&mut value, key, change.clone())?;
	}
	validate_special(&value, app)?;
	serde_json::from_value(value).map_err(|error| error.to_string())
}

/// Puts `next` ([`patched`]) in effect and saves it, unless its keymap has
/// errors the current one has not.
pub fn apply(app: &mut Tern, next: Settings) -> Result<(), String> {
	let old = &app.session.settings;
	// Plugins and Carly change preferences through here, the Settings screen
	// does not: what this machine reaches the network through is the user's.
	if next.relay != old.relay {
		return Err(stencil_i18n::tr!("cli.plugins_ops_settings.yours_alone", key = "relay"));
	}
	let keys = old.keybinds != next.keybinds
		|| old.keymap != next.keymap
		|| old.keymap_prefix != next.keymap_prefix
		|| old.swap_ctrl_cmd != next.swap_ctrl_cmd;
	if keys {
		let (_, mut errors) =
			crate::view::keymap::Keymap::new(&next, &crate::plugins::PluginKeys::default());
		if !errors.is_empty() {
			let (_, previous) =
				crate::view::keymap::Keymap::new(old, &crate::plugins::PluginKeys::default());
			errors.retain(|error| !previous.contains(error));
			if !errors.is_empty() {
				return Err(errors.join("; "));
			}
		}
	}
	// A changed approval reloads too: the host's browser VMs lease anew.
	let plugins = old.plugins != next.plugins
		|| old.plugins_disabled != next.plugins_disabled
		|| old.plugin_grants != next.plugin_grants;
	app.session.apply_settings(next);
	if keys {
		crate::view::keys::apply(app);
	}
	if plugins {
		app.session.reload_plugins();
		crate::plugins::reload(app);
	}
	Ok(())
}

/// Binds `chord` to `actions` in the keybinds.
pub fn bind(app: &mut Tern, chord: &str, actions: Value) -> Result<(), String> {
	let mut keybinds =
		serde_json::to_value(&app.session.settings.keybinds).map_err(|error| error.to_string())?;
	keybinds
		.as_object_mut()
		.ok_or("keybinds must be a table")?
		.insert(chord.to_owned(), actions);
	set_many(app, &Map::from_iter([(String::from("keybinds"), keybinds)]))
}

/// Drops `chord`'s entry from the keybinds, however spelled there, so its
/// default bindings run again.
///
/// # Errors
///
/// `chord` names no keys.
pub fn reset(app: &mut Tern, chord: &str) -> Result<(), String> {
	let settings = &app.session.settings;
	let mut keybinds = settings.keybinds.clone();
	crate::view::keymap::reset_keys(&mut keybinds, settings.keyboard(), chord)?;
	let keybinds = serde_json::to_value(keybinds).map_err(|error| error.to_string())?;
	set_many(app, &Map::from_iter([(String::from("keybinds"), keybinds)]))
}

/// A `configure` patch (the keys [`overview`] lists, dotted or nested) as
/// its leaves by canonical dotted key.
///
/// # Errors
///
/// A leaf given twice (`font_size` and `terminal.font_size`).
fn leaves(patch: &Map<String, Value>) -> Result<BTreeMap<String, Value>, String> {
	let mut leaves = BTreeMap::new();
	for (key, value) in patch {
		let mut these = BTreeMap::new();
		flatten(value, canonical(key), &mut these);
		for (leaf, value) in these {
			match leaves.entry(leaf) {
				Entry::Vacant(slot) => {
					slot.insert(value);
				},
				Entry::Occupied(slot) => {
					return Err(stencil_i18n::tr!(
						"cli.plugins_ops_settings.overlapping_preference_2",
						value_1 = stencil_i18n::Arg::display(&(slot.key())),
					));
				},
			}
		}
	}
	Ok(leaves)
}

/// Rejects a number outside its key's effective range, which applying would
/// clamp instead.
fn check_ranges(leaves: &BTreeMap<String, Value>) -> Result<(), String> {
	for (key, value) in leaves {
		let Some(range) = effective_range(key, schema::shape(key).range)? else {
			continue;
		};
		let outside = value.as_f64().is_some_and(|number| {
			range["min"].as_f64().is_some_and(|min| number < min)
				|| range["max"].as_f64().is_some_and(|max| number > max)
		});
		if outside {
			return Err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.must_be",
				key = stencil_i18n::Arg::display(&key),
				value_2 = stencil_i18n::Arg::display(&(range["min"])),
				value_3 = stencil_i18n::Arg::display(&(range["max"])),
			));
		}
	}
	Ok(())
}

/// Applies Carly's `configure` patch to the window's settings through
/// [`set_many`] and returns the patched leaves' new values.
///
/// # Errors
///
/// A leaf given twice, a number outside its key's effective range (which
/// [`set_many`] would clamp instead), or anything [`set_many`] rejects;
/// nothing applies then.
pub fn configure(app: &mut Tern, patch: &Map<String, Value>) -> Result<Map<String, Value>, String> {
	let leaves = leaves(patch)?;
	check_ranges(&leaves)?;
	set_many(app, patch)?;
	let tree = tree(&app.session.settings)?;
	leaves
		.into_keys()
		.map(|key| {
			let value = lookup(&tree, &key)?.clone();
			Ok((key, value))
		})
		.collect()
}

/// What `configure` sends a remote host.
struct HostPatch {
	/// The patch in [`side::apply_host`]'s shape.
	tree:     Map<String, Value>,
	/// Each patched leaf's value once the host saved it (clamped as it
	/// clamps).
	expected: BTreeMap<String, Value>,
}

/// Checks a `configure` patch for a remote host whose saved settings are
/// `base` (as it last said them, else the defaults), as [`configure`]
/// checks the window's.
///
/// # Errors
///
/// A key that is the window's alone (side `viewer`), an unknown or
/// overlapping key, a number outside its range, or a value of the wrong
/// type.
fn host_patch(base: &Settings, patch: &Map<String, Value>) -> Result<HostPatch, String> {
	let leaves = leaves(patch)?;
	for key in leaves.keys() {
		match side::of(key) {
			Some(side) if side.host() => {},
			Some(_) => {
				return Err(stencil_i18n::tr!(
					"cli.plugins_ops_settings.is_the_window_s_setting_not_the",
					key = stencil_i18n::Arg::display(&key),
				));
			},
			None => {
				return Err(stencil_i18n::tr!(
					"cli.plugins_ops_settings.unknown_preference",
					key = stencil_i18n::Arg::display(&key),
				));
			},
		}
	}
	check_ranges(&leaves)?;
	let mut nested = Map::new();
	for (key, value) in &leaves {
		let (path, last) = key.rsplit_once('.').unwrap_or(("", key.as_str()));
		let mut slot = &mut nested;
		for part in path.split('.').filter(|part| !part.is_empty()) {
			slot = slot
				.entry(part)
				.or_insert_with(|| Value::Object(Map::new()))
				.as_object_mut()
				.ok_or_else(|| {
					stencil_i18n::tr!(
						"cli.plugins_ops_settings.overlapping_preference",
						key = stencil_i18n::Arg::display(&key),
					)
				})?;
		}
		slot.insert(last.to_owned(), value.clone());
	}
	let mut saved = base.clone();
	side::apply_host(&mut saved, &nested)?;
	let saved = tree(&saved)?;
	let expected = leaves
		.into_keys()
		.map(|key| {
			let value = lookup(&saved, &key)?.clone();
			Ok((key, value))
		})
		.collect::<Result<_, String>>()?;
	Ok(HostPatch { tree: nested, expected })
}

/// Starts `inspect object="settings"` for remote host `host`: asks its
/// daemon for its settings afresh, to answer those starting with `prefix`
/// ([`host_overview`]).
///
/// # Errors
///
/// What [`Session::request_host_prefs`] refuses.
///
/// [`Session::request_host_prefs`]: crate::session::Session::request_host_prefs
pub fn inspect_host(app: &mut Tern, host: HostId, prefix: &str) -> Result<HostWait, String> {
	let ticket = app.session.request_host_prefs(host, None)?;
	Ok(HostWait::new(host, ticket, Want::Settings(prefix.to_owned())))
}

/// Sends a `configure` patch to remote host `host`, whose daemon applies it
/// to that machine's `settings.json`: only the settings it keeps for
/// itself (side `host` or `both`), checked here first.
///
/// # Errors
///
/// What [`host_patch`] rejects, or what [`Session::request_host_prefs`]
/// refuses; nothing is sent then.
///
/// [`Session::request_host_prefs`]: crate::session::Session::request_host_prefs
pub fn configure_host(
	app: &mut Tern,
	host: HostId,
	patch: &Map<String, Value>,
) -> Result<HostWait, String> {
	let base = app
		.session
		.host(host)
		.and_then(|h| h.prefs.as_ref()?.settings.clone())
		.unwrap_or_default();
	let patch = host_patch(&base, patch)?;
	let json = Value::Object(patch.tree).to_string();
	let ticket = app.session.request_host_prefs(host, Some(json))?;
	Ok(HostWait::new(host, ticket, Want::Saved(patch.expected)))
}

/// What a [`HostWait`] answers once the host did.
enum Want {
	/// `inspect`: its settings starting with this prefix ([`host_overview`]).
	Settings(String),
	/// `configure`: the patched leaves, with the values the host holds once
	/// it saved them.
	Saved(BTreeMap<String, Value>),
}

/// `inspect object="settings"` or `configure` for a remote host, waiting
/// for its daemon to answer ([`inspect_host`], [`configure_host`]).
pub struct HostWait {
	host:     HostId,
	/// The answer it waits for: [`HostPrefs::rev`] reaching it.
	ticket:   u64,
	/// What it answers with.
	want:     Want,
	deadline: Instant,
}

impl HostWait {
	fn new(host: HostId, ticket: u64, want: Want) -> Self {
		Self { host, ticket, want, deadline: Instant::now() + HOST_WAIT }
	}

	/// The answer once the host answered: its settings for `inspect`, the
	/// patched leaves as it saved them for `configure` (an error when it
	/// holds other values). An error past the deadline, or once the host is
	/// gone or its link dropped (which forgets what it said).
	pub fn step(&self, app: &Tern, now: Instant) -> Option<Answer> {
		let Some(h) = app.session.host(self.host) else {
			return Some(Answer::err("The host is gone."));
		};
		let Some(prefs) = &h.prefs else {
			return Some(Answer::err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.lost_its_connection_before_it_answered",
				value_1 = stencil_i18n::Arg::display(&h.name),
			)));
		};
		if prefs.rev >= self.ticket {
			let answer = self.answer(&h.name, prefs);
			Some(answer.map_or_else(Answer::err, |value| Answer::ok(value.to_string())))
		} else if now >= self.deadline {
			Some(Answer::err(stencil_i18n::tr!(
				"cli.plugins_ops_settings.did_not_answer_within_seconds",
				value_1 = stencil_i18n::Arg::display(&h.name),
				value_2 = stencil_i18n::Arg::display(&(HOST_WAIT.as_secs())),
			)))
		} else {
			None
		}
	}

	/// Whether [`Self::step`] answers now.
	pub fn due(&self, app: &Tern, now: Instant) -> bool {
		now >= self.deadline
			|| app
				.session
				.host(self.host)
				.and_then(|h| h.prefs.as_ref())
				.is_none_or(|prefs| prefs.rev >= self.ticket)
	}

	/// When it gives up on the host.
	pub const fn deadline(&self) -> Instant {
		self.deadline
	}

	/// What host `name` answered (`prefs`, which may already hold later
	/// answers): a patch counts as saved when the host holds its values.
	fn answer(&self, name: &str, prefs: &HostPrefs) -> Result<Value, String> {
		let Some(settings) = &prefs.settings else {
			return Err(prefs.error.clone().unwrap_or_else(|| {
				stencil_i18n::tr!(
					"cli.plugins_ops_settings.did_not_say_its_settings",
					name = stencil_i18n::Arg::display(&name),
				)
			}));
		};
		let expected = match &self.want {
			Want::Settings(prefix) => {
				let mut answer = host_overview(settings, prefix)?;
				answer.insert(String::from("host"), json!(name));
				return Ok(Value::Object(answer));
			},
			Want::Saved(expected) => expected,
		};
		let saved = tree(settings)?;
		let mut values = Map::new();
		for (key, want) in expected {
			let value = lookup(&saved, key)?;
			if value != want {
				return Err(prefs.error.clone().unwrap_or_else(|| {
					stencil_i18n::tr!(
						"cli.plugins_ops_settings.kept_at_its_tern_may_not_know",
						name = stencil_i18n::Arg::display(&name),
						key = stencil_i18n::Arg::display(&key),
						value = stencil_i18n::Arg::display(&value),
					)
				}));
			}
			values.insert(key.clone(), value.clone());
		}
		Ok(json!({ "host": name, "settings": values }))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn patch(value: Value) -> Map<String, Value> {
		value.as_object().expect("an object").clone()
	}

	#[test]
	fn a_background_source_switch_replaces_the_old_variant_and_keeps_sibling_preferences() {
		let mut value = tree(&Settings::default()).expect("settings");
		replace(&mut value, "background", json!({"source":{"file":"sky.mp4"},"opacity":17}))
			.expect("video");
		replace(&mut value, "background", json!({"source":{"folder":"sky"}})).expect("folder");
		let settings: Settings = serde_json::from_value(value).expect("one source");
		assert_eq!(
			settings.background.source,
			Some(crate::settings::BackgroundSource::Folder("sky".into()))
		);
		assert_eq!(settings.background.opacity, 17);
	}

	#[test]
	fn overview_lists_values_marks_changes_and_describes_under_a_prefix() {
		let settings =
			Settings { font_size: 17, shell: String::from("/bin/zsh"), ..Settings::default() };
		let all = overview(&settings, "").expect("every setting");
		assert_eq!(all["settings"]["font_size"], 17);
		assert_eq!(all["changed"], json!(["font_size", "shell"]));
		let font = overview(&settings, "terminal.font_size").expect("one setting");
		assert_eq!(font["settings"]["font_size"]["value"], 17);
		assert_eq!(font["settings"]["font_size"]["type"], "integer");
		let background = overview(&settings, "background.source").expect("background source");
		assert_eq!(background["settings"]["background.source"]["enum"], json!(["file", "folder"]));
		let host = host_overview(&settings, "").expect("the host's settings");
		assert!(host["settings"].get("font_size").is_none());
		assert_eq!(host["changed"], json!(["shell"]));
		assert!(overview(&settings, "no_such_").is_err());
	}

	#[test]
	fn host_patch_nests_host_leaves_and_refuses_the_rest() {
		let sent = host_patch(
			&Settings::default(),
			&patch(json!({"agents.auto_acp": true, "shell": "/bin/zsh", "auto_update": false})),
		)
		.expect("host leaves");
		assert_eq!(
			Value::Object(sent.tree),
			json!({"agents": {"auto_acp": true}, "shell": "/bin/zsh", "auto_update": false})
		);
		assert_eq!(sent.expected["agents.auto_acp"], true);
		for refused in [
			json!({"font_size": 20}),
			json!({"terminal.font_size": 20, "shell": "/bin/zsh"}),
			json!({"agents": {"notify_turn_finished": true}}),
			json!({"agents": {"no_such_key": true}}),
			json!({"agents.auto_acp": true, "agents": {"auto_acp": false}}),
			json!({"shell": 5}),
		] {
			assert!(host_patch(&Settings::default(), &patch(refused.clone())).is_err(), "{refused}");
		}
	}

	#[test]
	fn host_wait_answers_saved_values_or_why_the_host_refused() {
		let sent = host_patch(&Settings::default(), &patch(json!({"shell": "/bin/zsh"})))
			.expect("a host leaf");
		let wait = HostWait::new(1, 1, Want::Saved(sent.expected));
		let saved = Settings { shell: String::from("/bin/zsh"), ..Settings::default() };
		let prefs = |settings, error: Option<&str>| HostPrefs {
			settings: Some(settings),
			error:    error.map(str::to_owned),
			rev:      1,
			asked:    1,
		};
		assert_eq!(
			wait.answer("devbox", &prefs(saved, None)),
			Ok(json!({"host": "devbox", "settings": {"shell": "/bin/zsh"}}))
		);
		assert_eq!(
			wait.answer("devbox", &prefs(Settings::default(), Some("disk full"))),
			Err(String::from("disk full"))
		);
		assert!(
			wait
				.answer("devbox", &prefs(Settings::default(), None))
				.is_err()
		);
	}
}
