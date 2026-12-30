//! What host plugins change in the window: their global style sheets and
//! the effects they ask for (toasts, opens, copies).
//!
//! Each host's catalog carries its plugins' manifest `styles`; they cascade
//! over Tern's sheets as `plugin:<host>:<id>:styles`. In a native window
//! this machine's are the window runtime's ([`crate::plugins`] installs
//! `plugin:local:*` from the same packages and drops them on its reload), so
//! only remote hosts' are installed here: one owner per sheet, never two
//! copies of one plugin's. Widget sheets match only renders from their host
//! and sheet revision. The web tab runs no window runtime, so its host's
//! (the daemon that served it, [`LOCAL`] there) are installed here too.
//! Their files are not on this machine, so their `url()`s load only `data:`
//! ([`crate::plugins::css::resolve_urls`]).

use stencil_kit::ToastLevel;
use stencil_ui::{Document, Modifiers};
use tern_plugins::effect::Effect;

use super::Tern;
use crate::session::hosts::LOCAL;

/// Whether this machine's plugin sheets are the window runtime's (a native
/// window) rather than its catalog's (the web tab, whose runtime runs no
/// Lua).
const RUNTIME_OWNS_LOCAL: bool = cfg!(native);

/// The catalogs' plugin sheets in the document.
#[derive(Debug, Default)]
pub struct Sheets {
	/// [`crate::session::Session::plugin_version`] at the last sync.
	version: Option<u64>,
	/// The sheets installed, by name.
	names:   Vec<String>,
}

/// Brings the hosts' plugin sheets in line with their catalogs.
///
/// Runs when one changed (this machine's only in the web tab,
/// [`RUNTIME_OWNS_LOCAL`]):
/// each Ready plugin's global and widget sheets are installed by host
/// slot and plugin id, and sheets no longer offered are removed.
pub fn sync_css(app: &mut Tern) {
	let version = app.session.plugin.version;
	if app.plugin_sheets.version == Some(version) {
		return;
	}
	app.plugin_sheets.version = Some(version);
	let mut names = Vec::new();
	for host in app
		.session
		.hosts()
		.iter()
		.filter(|h| h.id != LOCAL || !RUNTIME_OWNS_LOCAL)
	{
		for entry in host.plugins.catalog.ready() {
			if let Some(sheet) =
				crate::plugins::css::widget_styles(&entry.widget_css, &entry.id, host.id, None)
			{
				let name = format!("plugin:{}:{}:widget:styles", host.id, entry.id);
				replace(&mut app.ui, &name, &sheet);
				names.push(name);
			}
			if entry.css.is_empty() && entry.ui.iter().all(|b| b.styles.is_empty()) {
				continue;
			}
			let name = format!("plugin:{}:{}:styles", host.id, entry.id);
			// The package's sheets, then each UI entry's, confined to its
			// mounts (`[data-ui=<name>]`) and covered by its identity.
			let mut sheet = entry.css.clone();
			for bundle in &entry.ui {
				sheet.push_str(&bundle.styles);
			}
			// Their files are on their host: only `data:` URLs load.
			let css = crate::plugins::css::resolve_urls(&sheet, &entry.id, None);
			replace(&mut app.ui, &name, &css);
			names.push(name);
		}
	}
	for gone in app
		.plugin_sheets
		.names
		.iter()
		.filter(|name| !names.contains(name))
	{
		app.ui.remove_sheet(gone);
	}
	app.plugin_sheets.names = names;
}

fn replace(ui: &mut Document, name: &str, css: &str) {
	let errors = ui.replace_sheet(name, css);
	if !errors.is_empty() {
		tracing::warn!(sheet = name, errors = ?errors, "plugin style sheet has errors");
	}
}

/// Does what host plugins asked of the window since the last poll.
pub fn effects(app: &mut Tern) {
	let effects = app.session.out.take_plugin_effects();
	if effects.is_empty() {
		return;
	}
	for (pane, effect) in effects {
		match effect {
			Effect::Toast { level, text, sub } => {
				let level = ToastLevel::named(&level).unwrap_or(ToastLevel::Info);
				stencil_kit::toast_level(&mut app.ui, level, &text, sub.as_deref().unwrap_or_default());
			},
			Effect::Copy(text) => app.ui.copy(text),
			// A browser's plugin UI changed one of this window's own
			// settings (approved, under a gesture there): only the keys a
			// lease may change, through the settings' own validation.
			Effect::Setting { key, value } => {
				if !tern_plugins::replica::cap::SETTINGS.contains(&key.as_str()) {
					tracing::warn!(key, "plugin setting refused");
					continue;
				}
				let Ok(value) = serde_json::from_str::<serde_json::Value>(&value) else {
					continue;
				};
				let mut changes = serde_json::Map::new();
				changes.insert(key, value);
				if let Err(error) = crate::plugins::ops::settings::set_many(app, &changes) {
					tracing::warn!(%error, "plugin setting not applied");
				}
			},
			Effect::Open(target) => {
				let from = pane
					.filter(|&id| app.session.pane(id).is_some())
					.or_else(|| app.session.focus_id())
					.unwrap_or_default();
				super::open_url(app, from, &target, Modifiers::default());
			},
		}
	}
	app.render_heard();
}
