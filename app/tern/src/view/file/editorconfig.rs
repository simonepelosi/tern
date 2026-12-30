//! Documents' `.editorconfig` overrides, read off the window thread.
//!
//! The walk up a file's folders opens a file in each, and any of them may sit
//! on a disk that is slow to answer. A document shows with the settings'
//! indent and rulers until its overrides land.

use super::*;
use crate::settings::EditorConfigOverrides;

/// Where a document's `.editorconfig` read stands.
pub(super) enum EditorConfig {
	/// On a worker, which sends what it finds.
	#[cfg_attr(not(native), allow(dead_code, reason = "no local files to read in the browser"))]
	Reading(flume::Receiver<Option<EditorConfigOverrides>>),
	/// Read (`None`: nothing applies to the file).
	Read(Option<EditorConfigOverrides>),
}

impl EditorConfig {
	/// Starts reading what applies to the file at `path` on this machine;
	/// `wake` has the window [`land`] it.
	#[cfg(native)]
	pub(super) fn read(path: PathBuf, wake: stencil_thread::Wake) -> Self {
		let (tx, rx) = flume::bounded(1);
		if let Err(error) = stencil_thread::blocking::run(stencil_thread::Qos::User, move || {
			if tx.send(EditorConfigOverrides::for_path(&path)).is_ok() {
				wake.wake();
			}
		}) {
			tracing::warn!(%error, "could not start reading .editorconfig");
			return Self::Read(None);
		}
		Self::Reading(rx)
	}

	/// The browser has no local files to read.
	#[cfg(not(native))]
	pub(super) fn read(_path: PathBuf, _wake: stencil_thread::Wake) -> Self {
		Self::Read(None)
	}

	/// The overrides, once read.
	pub(super) const fn overrides(&self) -> Option<&EditorConfigOverrides> {
		match self {
			Self::Read(Some(overrides)) => Some(overrides),
			Self::Reading(_) | Self::Read(None) => None,
		}
	}
}

/// Takes the reads that ended; whether an editor's settings changed with one.
pub(super) fn land(files: &mut Files) -> bool {
	let mut changed = false;
	for config in files.editorconfigs.values_mut() {
		let EditorConfig::Reading(rx) = config else {
			continue;
		};
		let read = match rx.try_recv() {
			Ok(read) => read,
			Err(flume::TryRecvError::Empty) => continue,
			Err(flume::TryRecvError::Disconnected) => None,
		};
		changed |= read.is_some();
		*config = EditorConfig::Read(read);
	}
	changed
}
