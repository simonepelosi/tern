//! Reading the plugins for a reload, off the UI thread.
//!
//! Every file a reload needs is read by a worker ([`Job::read`]), and the
//! plugins the window has run on until [`super::poll`] puts what it read in
//! their place: a disk that answers late delays the reload, never a frame.

use std::{collections::HashMap, io};

use stencil_thread::{Qos, Wake, blocking};
use tern_plugins::{
	manifest::{self, Installed, Package, Paths, Switches},
	sources::Sources,
	watch::Watcher,
};

use crate::{plugins, session::hosts::LOCAL, settings::Settings};

/// Which plugins a reload replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Asked {
	/// Every plugin.
	All,
	/// The plugins with these ids.
	Only(Vec<String>),
}

impl Asked {
	/// Whether plugin `id` is among them.
	fn covers(&self, id: &str) -> bool {
		match self {
			Self::All => true,
			Self::Only(ids) => ids.iter().any(|i| i == id),
		}
	}

	/// Adds what `more` asks.
	fn merge(&mut self, more: Self) {
		match (&mut *self, more) {
			(Self::All, _) => {},
			(_, Self::All) => *self = Self::All,
			(Self::Only(ids), Self::Only(more)) => {
				for id in more {
					if !ids.contains(&id) {
						ids.push(id);
					}
				}
			},
		}
	}
}

/// What to read.
pub(super) struct Job {
	/// Which plugins' window halves.
	pub asked:     Asked,
	/// Where the packages and their data are.
	pub paths:     Paths,
	/// Which plugins may load; `None`: the saved settings say.
	pub switches:  Option<Switches>,
	/// What the plugins directory holds; `None`: not read yet.
	pub installed: Option<Installed>,
	/// Watches the packages, calling this on a change.
	pub watch:     Option<Wake>,
}

/// What a [`Job`] read.
pub(super) struct Found {
	/// Where the packages and their data are.
	pub paths:     Paths,
	/// Which plugins may load.
	pub switches:  Switches,
	/// Every package.
	pub installed: Installed,
	/// The window halves asked for that may load, by plugin id.
	pub halves:    HashMap<String, Half>,
	/// The watch on the packages, when asked for.
	pub watcher:   Option<Watcher>,
}

/// One package's window half, ready to start without the disk.
pub(super) struct Half {
	/// The package's sheets, then each UI entry's, confined to its mounts
	/// (`[data-ui=<name>]`), with their `url()`s resolved: what the web tab
	/// installs from the catalog (`view::plugins::sync_css`).
	pub styles:        String,
	/// Its widgets' sheet, scoped to them and resolved alike, when it has one.
	pub widget_styles: Option<String>,
	/// What its window entry runs from, when it has one, or why it cannot.
	pub sources:       Option<Result<Sources, String>>,
}

impl Half {
	/// Reads `package`'s.
	pub fn read(package: &Package, paths: &Paths) -> Self {
		let mut sheet = package.css.clone();
		for bundle in &package.ui {
			sheet.push_str(&bundle.styles);
		}
		Self {
			styles:        plugins::css::resolve_urls(&sheet, package.id(), Some(&package.dir))
				.into_owned(),
			widget_styles: plugins::css::widget_styles(
				&package.widget_css,
				package.id(),
				LOCAL,
				Some(&package.dir),
			),
			sources:       package
				.manifest
				.window
				.as_deref()
				.map(|entry| Sources::read(package, entry, paths)),
		}
	}
}

impl Job {
	/// Reads it, waiting for the disk as long as that takes.
	pub fn read(self) -> Found {
		let Self { asked, paths, switches, installed, watch } = self;
		let _span = tracing::debug_span!("plugins_window_read").entered();
		let switches = switches.unwrap_or_else(|| plugins::switches(&Settings::load()));
		let installed = installed.unwrap_or_else(|| manifest::load(&paths.plugins));
		// Before the entries and modules are read, so an edit to one meanwhile
		// is seen.
		let watcher = watch.map(|wake| Watcher::new(&paths.plugins, &installed, wake));
		let halves = installed
			.packages
			.iter()
			.filter(|package| asked.covers(package.id()) && switches.allows(package.id()))
			.map(|package| (package.id().to_owned(), Half::read(package, &paths)))
			.collect();
		Found { paths, switches, installed, halves, watcher }
	}
}

/// A [`Job`] under way on a worker.
pub(super) struct Reading {
	/// Which plugins it reads.
	asked: Asked,
	/// What was asked since it started, which it may have read too early for.
	next:  Option<Asked>,
	/// What it read.
	found: flume::Receiver<Found>,
}

/// A finished [`Reading`].
pub(super) struct Landed {
	/// Which plugins it read.
	pub asked: Asked,
	/// What to read next.
	pub next:  Option<Asked>,
	/// What it read; `None` when the worker panicked.
	pub found: Option<Found>,
}

impl Reading {
	/// Starts `job` on a worker, which calls `wake` once it is done.
	///
	/// # Errors
	/// When the OS refuses every thread.
	pub fn start(job: Job, wake: Wake) -> io::Result<Self> {
		let asked = job.asked.clone();
		let (send, found) = flume::bounded(1);
		blocking::run_long("tern-plugins-read", Qos::User, move || {
			// The window may have closed meanwhile.
			let _ = send.send(job.read());
			wake.wake();
		})?;
		Ok(Self { asked, next: None, found })
	}

	/// Reads `asked` once this is done.
	pub fn then(&mut self, asked: Asked) {
		match &mut self.next {
			Some(next) => next.merge(asked),
			None => self.next = Some(asked),
		}
	}

	/// Takes the reading out of `slot` once it is done.
	pub fn landed(slot: &mut Option<Self>) -> Option<Landed> {
		let found = match slot.as_ref()?.found.try_recv() {
			Ok(found) => Some(found),
			Err(flume::TryRecvError::Empty) => return None,
			Err(flume::TryRecvError::Disconnected) => None,
		};
		let Self { asked, next, .. } = slot.take()?;
		Some(Landed { asked, next, found })
	}
}
