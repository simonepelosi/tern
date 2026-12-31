//! Pastes into a pane ([`Request::Paste`](super::Request::Paste)).
//!
//! A program that reads pastes itself (mode 5522) is offered the
//! clipboard's other flavors beside the text. Any other program handed an
//! image alone would read this host's clipboard, which never holds the
//! window's image when the window runs on another machine: the image is
//! saved here instead ([`save`]) and its path pasted, as a dropped file's,
//! which agents such as omp and Claude Code attach. A window sends the
//! image only to another machine's pane or to a program that reads pastes,
//! so programs on the window's own machine still read the clipboard
//! themselves.

use std::{
	fs, io,
	path::{Path, PathBuf},
	time::{Duration, SystemTime},
};

use bytes::Bytes;
use stencil_filetype::FileType;
use stencil_hash::stable_hash;
use stencil_os::user::Env;

use super::Daemon;
use crate::browse;

/// How long a saved image stays: a later paste removes older ones.
const KEEP: Duration = Duration::from_hours(7 * 24);

impl Daemon {
	/// Pastes `text` into pane `pane` with the clipboard's other `flavors`,
	/// or, when its program can't read them, the image among them alone
	/// (no text) by its saved path.
	pub(super) fn paste(&mut self, pane: u64, text: &str, flavors: Vec<(String, Bytes)>) {
		let Some(p) = self.panes.get_mut(&pane) else {
			return;
		};
		p.last_input_at = std::time::Instant::now();
		// A tmux mirror types a paste into its tmux pane: no paste event.
		let reads = p.shadow.is_none() && p.term.screen().paste_events();
		let image = flavors
			.iter()
			.find(|(mime, _)| FileType::from_mime(mime) == Some(FileType::Png))
			.map(|(_, png)| png);
		if !reads
			&& text.is_empty()
			&& p.plugin.is_none()
			&& let Some(png) = image
		{
			match save(png) {
				Ok(path) => {
					// A TSP program such as omp takes it as an attachment;
					// elsewhere the space ends the word, as after a drop.
					let mut typed = browse::attach_text(&p.cwd, &[path]);
					if p.term.screen().surfaces().live().is_none() {
						typed.push(' ');
					}
					p.term.paste(&typed, Vec::new());
					return;
				},
				Err(error) => tracing::warn!(%error, "cannot save a pasted image"),
			}
		}
		let flavors = flavors
			.into_iter()
			.map(|(mime, data)| (mime, Vec::from(data)))
			.collect();
		p.term.paste(text, flavors);
	}
}

/// Saves `png` in `pastes` in Tern's cache folder (private to the user),
/// named by its content so pasting it again reuses the file, after removing
/// the images saved over [`KEEP`] ago.
///
/// # Errors
/// There is no cache folder (no home), or the folder or file can't be
/// written.
pub(crate) fn save(png: &[u8]) -> io::Result<PathBuf> {
	let dir = Env::current()
		.cache_dir("Tern")
		.ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("daemon.server_paste.no_cache_folder",).into_owned(),
			)
		})?
		.join("pastes");
	stencil_os::fs::private_dirs()
		.recursive(true)
		.create(&dir)?;
	prune(&dir);
	let path = dir.join(format!("{:016x}.png", stable_hash(png)));
	if !path.exists() {
		// Whole or not at all: a file cut short would be reused.
		let partial = path.with_extension("part");
		fs::write(&partial, png)?;
		fs::rename(&partial, &path)?;
	}
	Ok(path)
}

/// Removes the files and folders in `dir` last written over [`KEEP`] ago
/// (pasted images here, attachments in [`wire::ATTACHMENTS`]).
///
/// [`wire::ATTACHMENTS`]: crate::daemon::wire::ATTACHMENTS
pub(super) fn prune(dir: &Path) {
	let Ok(entries) = fs::read_dir(dir) else {
		return;
	};
	let now = SystemTime::now();
	for entry in entries.flatten() {
		let stale = entry
			.metadata()
			.and_then(|m| m.modified())
			.is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > KEEP));
		if stale {
			let path = entry.path();
			let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
				fs::remove_dir_all(path)
			} else {
				fs::remove_file(path)
			};
		}
	}
}
