//! Which failed programs the window already told of.
//!
//! A daemon keeps a pane whose program failed, and says so with every screen
//! it sends of it: after a reconnect, and to each launch. Only the first is
//! news. An [`Exit`] names one program's end wherever it is heard again; a
//! program started in its place is another.
//!
//! A phone's app ends often, so it keeps them in a file too ([`Exits::kept`]).

use std::{
	fs, io,
	path::{Path, PathBuf},
};

/// How many are remembered, the oldest going first.
const KEPT: usize = 256;

/// The end of one program in a daemon's pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Exit {
	/// The daemon's run ([`crate::daemon::client::Client::run`]), random: no
	/// two hosts share one.
	pub(super) run:      u64,
	/// The pane, by its daemon's id.
	pub(super) pane:     u64,
	/// Which of the pane's programs it was.
	pub(super) instance: u64,
}

/// The exits told of, oldest first.
#[derive(Debug, Default)]
pub(super) struct Exits {
	told:    Vec<Exit>,
	/// Those the file has yet to get.
	unsaved: Vec<Exit>,
	/// Where they are kept; `None`: only in memory.
	path:    Option<PathBuf>,
	/// The phone has entered the active phase and not left it since.
	active:  bool,
}

impl super::Session {
	/// A phone can launch without a window or keep focus in the background.
	/// On return, save what it heard even if no more output comes.
	pub(crate) fn set_app_active(&mut self, active: bool) {
		self.exits.active = active;
		self.exits.save();
	}

	/// Tells remote links whether the phone app is in the background (`true`,
	/// pausing reconnect loops and relaxing keep-alives so the radio sleeps)
	/// or back on screen (`false`, resuming reconnects and liveness checks).
	/// Kept distinct from [`Self::set_app_active`] so transient `Inactive`
	/// states (Control Center, alerts, split-screen) do not pause links.
	pub(crate) fn set_app_backgrounded(&self, backgrounded: bool) {
		for client in self.clients() {
			client.set_background(backgrounded);
		}
	}
}

impl Exits {
	/// The exits told of by earlier launches, kept in the file at `path`.
	pub(super) fn kept(path: PathBuf) -> Self {
		Self { told: read(&path), path: Some(path), ..Self::default() }
	}

	/// Notes that `exit` is told of; false when it was before.
	pub(super) fn tell(&mut self, exit: Exit) -> bool {
		if self.told.contains(&exit) {
			return false;
		}
		push(&mut self.told, exit);
		if self.path.is_some() {
			self.unsaved.push(exit);
		}
		true
	}

	/// Writes the new ones to the file. For a window in front: an app that
	/// ends in the background has shown them to nobody.
	pub(super) fn save(&mut self) {
		if !self.active || self.unsaved.is_empty() {
			return;
		}
		let unsaved = std::mem::take(&mut self.unsaved);
		let Some(path) = &self.path else {
			return;
		};
		// Another window of the app may have added its own.
		let mut all = read(path);
		for exit in unsaved {
			if !all.contains(&exit) {
				push(&mut all, exit);
			}
		}
		store(path, &all);
	}

	/// Forgets the exits of pane `pane` of run `run`, which its daemon no
	/// longer has: an older daemon counts the programs of a pane started
	/// again under that id from 1.
	pub(super) fn forget(&mut self, run: u64, pane: u64) {
		let other = |exit: &Exit| exit.run != run || exit.pane != pane;
		let before = self.told.len();
		self.told.retain(other);
		if self.told.len() == before {
			return;
		}
		self.unsaved.retain(other);
		if let Some(path) = &self.path {
			let mut all = read(path);
			all.retain(other);
			store(path, &all);
		}
	}
}

/// Adds `exit`, letting the oldest go past [`KEPT`].
fn push(all: &mut Vec<Exit>, exit: Exit) {
	if all.len() >= KEPT {
		all.drain(..=all.len() - KEPT);
	}
	all.push(exit);
}

/// The exits in the file at `path`, a line each: run, pane, instance (bad
/// lines skipped).
fn read(path: &Path) -> Vec<Exit> {
	let text = fs::read_to_string(path).unwrap_or_else(|error| {
		if error.kind() != io::ErrorKind::NotFound {
			tracing::warn!(path = %path.display(), error = %error, "cannot read told exits");
		}
		String::new()
	});
	text
		.lines()
		.filter_map(|line| {
			let mut fields = line.split(' ').map(str::parse);
			Some(Exit {
				run:      fields.next()?.ok()?,
				pane:     fields.next()?.ok()?,
				instance: fields.next()?.ok()?,
			})
		})
		.collect()
}

/// Writes `all` to the file at `path`; a failure is only logged.
fn store(path: &Path, all: &[Exit]) {
	if let Err(error) = write(path, all) {
		tracing::warn!(path = %path.display(), error = %error, "cannot remember told exits");
	}
}

/// Writes `all` to the file at `path`, atomically.
fn write(path: &Path, all: &[Exit]) -> io::Result<()> {
	use std::fmt::Write as _;

	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	let mut text = String::new();
	for Exit { run, pane, instance } in all {
		let _ = writeln!(text, "{run} {pane} {instance}");
	}
	let tmp = path.with_extension("tmp");
	fs::write(&tmp, text)?;
	fs::rename(&tmp, path)
}

#[cfg(all(test, desktop))]
mod tests;
