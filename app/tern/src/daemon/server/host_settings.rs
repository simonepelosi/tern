//! A window reading and editing this machine's host preferences
//! ([`crate::settings::side`]): the Settings screen of a window on another
//! machine, showing a tab that runs here ([`Request::HostSettings`]).

#[cfg(desktop)]
use std::{sync::Arc, time::Duration};

use serde_json::{Map, Value};
#[cfg(desktop)]
use stencil_os::watch::{FileWatch, files};

#[cfg(doc)]
use super::Request;
use super::{Daemon, Reply};
#[cfg(desktop)]
use super::{Note, Notes};
use crate::settings::{Settings, side};

/// Watches the desktop daemon's live policies without reading files on its
/// loop.
#[cfg(desktop)]
pub(super) fn watch(notes: &Arc<Notes>) -> Option<FileWatch> {
	let path = crate::settings::file()?;
	let notes = Arc::clone(notes);
	let watch = files(Duration::from_millis(200), move |_| {
		let (tray, sleep) = Settings::saved_host_policies();
		notes.send(Note::HostPolicies { tray, sleep });
	})
	.inspect_err(|error| tracing::warn!(%error, "cannot watch the daemon's settings"))
	.ok()?;
	watch.add(&path);
	Some(watch)
}

impl Daemon {
	/// Answers client `from`'s [`Request::HostSettings`]: applies and saves
	/// `patch` when there is one (a window's only: scripts may not), then
	/// tells it the host preferences as they are. Changed plugin switches
	/// reload the plugins here and in every window.
	pub(super) fn host_settings(&mut self, from: u64, patch: Option<&str>) {
		let Some(client) = self.clients.get(&from).filter(|c| c.conn.ready) else {
			return;
		};
		let edits = client.conn.kind.is_window();
		let mut settings = Settings::load();
		let error = match patch {
			None => String::new(),
			Some(_) if !edits => String::from("Only windows change this machine's settings"),
			Some(patch) => {
				let before = (settings.plugins, settings.plugins_disabled.clone());
				match save(&mut settings, patch) {
					Ok(()) => {
						tracing::info!(client = from, "host settings saved");
						if before != (settings.plugins, settings.plugins_disabled.clone()) {
							self.reload_plugins_everywhere();
						}
						// A changed approval re-leases every browser VM at once.
						#[cfg(hosts)]
						if let Some(plugins) = &self.hubs.plugins {
							plugins.set_approvals(settings.plugin_grants.clone());
						}
						String::new()
					},
					Err(error) => {
						tracing::warn!(client = from, error = %error, "host settings refused");
						error
					},
				}
			},
		};
		let settings = Value::Object(side::host_part(&settings)).to_string();
		self.send(from, &Reply::HostSettings { settings, error });
	}
}

/// Applies `patch` (JSON) to `settings` and writes them to this machine's
/// file; `settings` is what the file holds after, whatever the outcome.
fn save(settings: &mut Settings, patch: &str) -> Result<(), String> {
	let patch: Map<String, Value> = serde_json::from_str(patch).map_err(|error| {
		stencil_i18n::tr!(
			"daemon.server_host_settings.malformed_settings",
			error = stencil_i18n::Arg::display(&error),
		)
	})?;
	let previous = crate::settings::Preferences::from(&*settings);
	side::apply_host(settings, &patch)?;
	settings.save_now(previous).map_err(|error| {
		*settings = Settings::load();
		format!("Could not save this machine's settings: {error}")
	})
}
