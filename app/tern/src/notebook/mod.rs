//! Notebook blocks' files and kernels, shared by the window and the daemon.
//!
//! [`host`] is the host half of a notebook block (the kernels it starts,
//! the interpreters it finds, the files it removes and names), built on
//! process targets: the daemon serves it to other hosts' windows and this
//! machine's view calls it directly.

#[cfg(native)]
pub mod host;

use std::path::{Path, PathBuf};

/// `<dir>/.ipynb_checkpoints/<stem>-checkpoint.ipynb`, where Jupyter keeps
/// a notebook's checkpoint.
pub fn checkpoint(path: &Path) -> PathBuf {
	let stem = path
		.file_stem()
		.map_or_default(|s| s.to_string_lossy().into_owned());
	path
		.parent()
		.unwrap_or_else(|| Path::new("."))
		.join(".ipynb_checkpoints")
		.join(format!("{stem}-checkpoint.ipynb"))
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::checkpoint;

	#[test]
	fn checkpoints_sit_in_the_jupyter_folder() {
		assert_eq!(
			checkpoint(Path::new("/srv/nb/a.ipynb")),
			Path::new("/srv/nb/.ipynb_checkpoints/a-checkpoint.ipynb")
		);
	}
}
