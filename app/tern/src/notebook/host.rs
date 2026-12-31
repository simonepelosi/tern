//! The host half of notebook blocks.
//!
//! Kernels started the way a shell
//! starts, the interpreters found for a folder, a renamed notebook's old
//! file removed and a free `Untitled.ipynb` named. The daemon serves these
//! to other hosts' windows; this machine's view calls them on workers.

use std::{
	io,
	path::{Path, PathBuf},
};

#[cfg(desktop)]
use stencil_notebook::{
	kernel::{FigureFormat, Process, Spec},
	python::{self, Interpreter},
};

/// The login environment kernels and interpreter discovery see.
#[cfg(desktop)]
fn login_env() -> Option<Vec<(String, String)>> {
	stencil_login::env::pane("python3", &[]).map(std::borrow::Cow::into_owned)
}

/// Starts a kernel the way a shell starts.
///
/// The login environment, the interpreter `python` or the automatic one
/// for `dir` (`python::default_for`), probed, running in `dir` (home when
/// it is gone or may not be entered), its package installed under
/// [`runtime_dir`]. Returns the process and the interpreter it runs.
///
/// # Errors
///
/// No interpreter was found, it isn't usable, or it couldn't start.
#[cfg(desktop)]
pub fn start(
	python: Option<PathBuf>,
	dir: &Path,
	figure: FigureFormat,
	wake: stencil_thread::Wake,
) -> Result<(Process, PathBuf), String> {
	let env = login_env();
	let cwd = if stencil_os::path::enterable_dir(dir) {
		dir.to_path_buf()
	} else {
		crate::session::home_dir()
	};
	let python = python
		.or_else(|| python::default_for(&cwd, env.as_deref()))
		.ok_or_else(|| {
			stencil_i18n::tr!("cli.notebook_host.no_python_interpreter_found_install_python_or")
				.into_owned()
		})?;
	python::probe(&python, env.as_deref()).map_err(|e| format!("{}: {e}", python.display()))?;
	let spec =
		Spec { python: python.clone(), cwd, env, runtime: runtime_dir(), figure_format: figure };
	let process = Process::start(spec, wake).map_err(|e| format!("{}: {e}", python.display()))?;
	Ok((process, python))
}

/// The interpreters for a notebook in `dir`, as the login environment
/// finds them (folder environments, conda, pyenv, uv, `PATH`).
#[cfg(desktop)]
pub fn interpreters(dir: &Path) -> Vec<Interpreter> {
	python::discover(dir, login_env().as_deref())
}

/// Where kernels install their package and outputs write their pages:
/// Tern's cache folder (`…/Tern/notebook`), else the temp folder.
#[cfg(desktop)]
pub fn runtime_dir() -> PathBuf {
	stencil_os::user::Env::current()
		.cache_dir("Tern")
		.unwrap_or_else(std::env::temp_dir)
		.join("notebook")
}

/// Removes the notebook at `path` and its checkpoint (one Rename left
/// behind); a missing checkpoint is fine.
///
/// # Errors
///
/// `path` isn't a `.ipynb` file, or it couldn't be removed.
pub fn remove(path: &Path) -> io::Result<()> {
	if !path
		.extension()
		.is_some_and(|e| e.eq_ignore_ascii_case("ipynb"))
	{
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			format!("{} isn't a notebook", path.display()),
		));
	}
	std::fs::remove_file(path)?;
	match std::fs::remove_file(super::checkpoint(path)) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}

/// The first of `Untitled.ipynb`, `Untitled1.ipynb`, … in `dir` that is
/// neither on disk nor in `taken` (the notebooks open in a window).
pub fn untitled(dir: &Path, taken: &[PathBuf]) -> PathBuf {
	(0..10_000)
		.map(|n| {
			if n == 0 {
				dir.join("Untitled.ipynb")
			} else {
				dir.join(format!("Untitled{n}.ipynb"))
			}
		})
		.find(|p| !p.exists() && !taken.contains(p))
		.unwrap_or_else(|| dir.join("Untitled.ipynb"))
}

#[cfg(test)]
mod tests {
	use super::{remove, untitled};

	#[test]
	fn untitled_skips_files_and_taken_names() {
		let dir = tempfile::tempdir().expect("temp dir");
		std::fs::write(dir.path().join("Untitled.ipynb"), "{}").expect("write");
		let taken = vec![dir.path().join("Untitled1.ipynb")];
		assert_eq!(untitled(dir.path(), &taken), dir.path().join("Untitled2.ipynb"));
	}

	#[test]
	fn remove_takes_the_checkpoint_and_refuses_other_files() {
		let dir = tempfile::tempdir().expect("temp dir");
		let nb = dir.path().join("a.ipynb");
		let cp = crate::notebook::checkpoint(&nb);
		std::fs::create_dir_all(cp.parent().expect("parent")).expect("dirs");
		std::fs::write(&nb, "{}").expect("write");
		std::fs::write(&cp, "{}").expect("write");
		remove(&nb).expect("removed");
		assert!(!nb.exists() && !cp.exists());
		let other = dir.path().join("a.txt");
		std::fs::write(&other, "x").expect("write");
		assert!(remove(&other).is_err());
		assert!(other.exists());
	}
}
