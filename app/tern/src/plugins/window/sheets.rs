//! `tern.css` sheets that name files, on their way into the window.
//!
//! Finding a `url()`'s file asks the disk, so a worker does it
//! ([`css::resolve_urls`]) and [`super::settle`] installs the sheet once it is
//! done: a disk that answers late delays the sheet, never a frame.

use std::{path::PathBuf, sync::Arc};

use stencil_thread::{Qos, Wake, blocking};

use crate::plugins::css;

/// One plugin's sheets whose files are being looked up, at most one lookup per
/// sheet name.
pub(super) struct Lookups {
	/// The plugin's id.
	plugin: Arc<str>,
	/// Its package directory, which the `url()`s resolve in.
	dir:    Arc<PathBuf>,
	/// Called when a lookup is done.
	wake:   Wake,
	/// The lookups under way.
	active: Vec<Lookup>,
}

/// A sheet whose files a worker looks up.
struct Lookup {
	/// The sheet's name in `tern.css`.
	name:     String,
	/// What replaced it since, looked up next. A sheet replaced faster than the
	/// disk answers still shows each one found.
	next:     Option<String>,
	/// Its source with every `url()` resolved.
	resolved: flume::Receiver<String>,
}

impl Lookups {
	/// None yet, for plugin `plugin` in `dir`.
	pub fn new(plugin: &str, dir: PathBuf, wake: Wake) -> Self {
		Self { plugin: plugin.into(), dir: Arc::new(dir), wake, active: Vec::new() }
	}

	/// Whether no sheet waits for its files.
	pub const fn is_empty(&self) -> bool {
		self.active.is_empty()
	}

	/// Looks up the files `source`, sheet `name`, names; one under way for that
	/// name finishes first.
	pub fn start(&mut self, name: String, source: String) {
		if let Some(lookup) = self.active.iter_mut().find(|l| l.name == name) {
			lookup.next = Some(source);
			return;
		}
		let (send, resolved) = flume::bounded(1);
		let (plugin, dir, wake) =
			(Arc::clone(&self.plugin), Arc::clone(&self.dir), self.wake.clone());
		let started = blocking::run(Qos::User, move || {
			// The plugin may have reloaded meanwhile.
			let _ = send.send(css::resolve_urls(&source, &plugin, Some(&dir)).into_owned());
			wake.wake();
		});
		match started {
			Ok(()) => self.active.push(Lookup { name, next: None, resolved }),
			Err(error) => {
				tracing::error!(plugin = &*self.plugin, sheet = name, %error, "cannot look up a style sheet's files");
			},
		}
	}

	/// Forgets sheet `name`: another took its place.
	pub fn cancel(&mut self, name: &str) {
		self.active.retain(|l| l.name != name);
	}

	/// Takes the sheets whose files are found, name and source, and looks up
	/// what replaced them since.
	pub fn landed(&mut self) -> Vec<(String, String)> {
		let done: Vec<Lookup> = self
			.active
			.extract_if(.., |l| !l.resolved.is_empty() || l.resolved.is_disconnected())
			.collect();
		let mut landed = Vec::with_capacity(done.len());
		for Lookup { name, next, resolved } in done {
			if let Some(source) = next {
				self.start(name.clone(), source);
			}
			match resolved.try_recv() {
				Ok(source) => landed.push((name, source)),
				Err(_) => {
					tracing::error!(
						plugin = &*self.plugin,
						sheet = name,
						"looking up a style sheet's files failed"
					);
				},
			}
		}
		landed
	}
}
