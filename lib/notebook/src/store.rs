//! Notebook files written to disk: what an export writes and, on process
//! targets, writing it, shared by the daemon and this machine's view.

#[cfg(native)]
use std::{io, path::Path};

use serde::{Deserialize, Serialize};

#[cfg(native)]
use crate::{Notebook, export};

/// What an export writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Export {
	/// A Python script.
	Python,
	/// Markdown, images beside it.
	Markdown,
	/// A static HTML page.
	Html,
}

impl Export {
	/// The file extension.
	pub const fn extension(self) -> &'static str {
		match self {
			Self::Python => "py",
			Self::Markdown => "md",
			Self::Html => "html",
		}
	}
}

/// Writes `nb` exported as `what` to `path` (a Markdown export's images go
/// beside it); the page title and image names come from the file stem.
#[cfg(native)]
pub fn export_to(nb: &Notebook, what: Export, path: &Path) -> io::Result<()> {
	let stem = path
		.file_stem()
		.map_or_else(|| String::from("notebook"), |s| s.to_string_lossy().into_owned());
	match what {
		Export::Python => std::fs::write(path, export::python(nb)),
		Export::Html => std::fs::write(path, export::html(nb, &stem)),
		Export::Markdown => {
			let (text, files) = export::markdown(nb, &stem);
			let dir = path.parent().unwrap_or_else(|| Path::new("."));
			files
				.into_iter()
				.try_for_each(|(name, bytes)| {
					let file = dir.join(name);
					if let Some(parent) = file.parent() {
						std::fs::create_dir_all(parent)?;
					}
					std::fs::write(file, bytes)
				})
				.and_then(|()| std::fs::write(path, text))
		},
	}
}
