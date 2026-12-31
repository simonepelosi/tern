//! Locating the optional `ffmpeg` / `ffprobe` executables.
//!
//! A graphical app started from the Dock or Finder inherits only the system's
//! `PATH`. [`set_login_path`] lets the app supply the user's login shell
//! `PATH` (and its fallback until the shell answers), searched before the
//! process `PATH` and standard install directories.

use std::{
	ffi::OsStr,
	path::{Path, PathBuf},
	sync::OnceLock,
};

use stencil_os::path::which;

/// Where the login shell's `PATH` comes from ([`set_login_path`]).
static LOGIN_PATH: OnceLock<LoginPath> = OnceLock::new();

/// The login shell's `PATH` sources.
#[derive(Clone, Copy)]
struct LoginPath {
	/// The login shell's `PATH`, `None` while it is unknown.
	login:    fn() -> Option<&'static str>,
	/// The `PATH` a program gets until the login shell answers.
	fallback: fn() -> &'static str,
}

/// Has `ffmpeg` and `ffprobe` lookup search the login shell's `PATH` first.
///
/// `login` returns the login shell's `PATH` (`None` while it is unknown),
/// searched before this process's; `fallback` returns the `PATH` a program
/// gets until the login shell answers, searched after. Set once, as the
/// process starts; later calls are ignored.
pub fn set_login_path(login: fn() -> Option<&'static str>, fallback: fn() -> &'static str) {
	let _ = LOGIN_PATH.set(LoginPath { login, fallback });
}

/// `name` resolved to an executable, or the bare name when none is found.
///
/// Searches the login shell's `PATH` ([`set_login_path`]), this process's
/// `PATH`, the login fallback `PATH`, and standard install directories, in
/// that order. Returning the bare name on miss lets spawning report the usual
/// not-found error.
pub fn program(name: &str) -> PathBuf {
	let (login, fallback) = LOGIN_PATH
		.get()
		.map_or_default(|path| ((path.login)(), Some((path.fallback)())));
	let process = std::env::var_os("PATH");
	resolve_in(name, login, process.as_deref(), fallback, &standard_dirs())
		.unwrap_or_else(|| PathBuf::from(name))
}

/// Resolves `name` across explicit `PATH` lists and fallback directories.
///
/// Relative and empty `PATH` entries are skipped (`cwd` is `None`), matching
/// `stencil-login`'s lookup rules so a program in whatever working directory
/// the app happened to start in is never executed.
fn resolve_in(
	name: &str,
	login: Option<&str>,
	process: Option<&OsStr>,
	fallback: Option<&str>,
	extra_dirs: &[PathBuf],
) -> Option<PathBuf> {
	let paths = [login.map(OsStr::new), process, fallback.map(OsStr::new)];
	for path in paths.into_iter().flatten() {
		if let Some(found) = which(name, path, None) {
			return Some(found);
		}
	}
	extra_dirs.iter().find_map(|dir| find_in_dir(dir, name))
}

/// Executable `name` directly inside `dir`, without splitting `dir` on `PATH`
/// separators.
fn find_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
	let candidate = dir.join(name);
	stencil_os::path::executable(&candidate).then_some(candidate)
}

/// Standard directories where `ffmpeg` / `ffprobe` are commonly installed
/// outside a graphical app's minimal `PATH`.
#[cfg(unix)]
fn standard_dirs() -> Vec<PathBuf> {
	let mut dirs: Vec<PathBuf> = [
		"/opt/homebrew/bin",
		"/usr/local/bin",
		"/opt/local/bin",
		"/home/linuxbrew/.linuxbrew/bin",
		"/nix/var/nix/profiles/default/bin",
		"/run/current-system/sw/bin",
	]
	.into_iter()
	.map(PathBuf::from)
	.collect();
	if let Some(home) = stencil_os::user::home() {
		dirs.push(home.join(".nix-profile").join("bin"));
		dirs.push(home.join(".local").join("bin"));
	}
	dirs
}

#[cfg(not(unix))]
fn standard_dirs() -> Vec<PathBuf> {
	Vec::new()
}

#[cfg(all(test, unix))]
mod tests {
	use std::{
		ffi::OsString,
		os::unix::fs::PermissionsExt,
		sync::atomic::{AtomicU64, Ordering},
	};

	use super::*;

	struct TempDir(PathBuf);

	impl TempDir {
		fn new(prefix: &str) -> Self {
			static COUNTER: AtomicU64 = AtomicU64::new(0);
			let id = COUNTER.fetch_add(1, Ordering::Relaxed);
			let path = std::env::temp_dir()
				.join(format!("stencil-av-ffmpeg-{prefix}-{}-{id}", std::process::id()));
			std::fs::create_dir_all(&path).unwrap();
			Self(path)
		}

		fn dir(&self, name: &str) -> PathBuf {
			let path = self.0.join(name);
			std::fs::create_dir(&path).unwrap();
			path
		}
	}

	impl Drop for TempDir {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	fn write_exe(dir: &Path, name: &str, mode: u32) -> PathBuf {
		let file = dir.join(name);
		std::fs::write(&file, "#!/bin/sh\n").unwrap();
		std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
		file
	}

	#[test]
	fn login_path_wins_and_minimal_gui_path_falls_back() {
		let root = TempDir::new("resolve");
		let login_dir = root.dir("login-bin");
		let process_dir = root.dir("process-bin");
		let fallback_dir = root.dir("fallback-bin");
		let extra_dir = root.dir("homebrew-bin");
		let empty_dir = root.dir("empty-bin");

		let login_ffmpeg = write_exe(&login_dir, "ffmpeg", 0o755);
		let process_ffmpeg = write_exe(&process_dir, "ffmpeg", 0o755);
		let fallback_ffmpeg = write_exe(&fallback_dir, "ffmpeg", 0o755);
		let extra_ffmpeg = write_exe(&extra_dir, "ffmpeg", 0o755);
		let extra_ffprobe = write_exe(&extra_dir, "ffprobe", 0o755);

		let login_str = login_dir.to_str().unwrap();
		let fallback_str = fallback_dir.to_str().unwrap();
		let process_os = OsString::from(&process_dir);
		let empty_os = OsString::from(&empty_dir);
		let extra = [extra_dir];

		// Search order: login PATH -> process PATH -> login fallback -> standard
		// dirs.
		assert_eq!(
			resolve_in("ffmpeg", Some(login_str), Some(&process_os), Some(fallback_str), &extra),
			Some(login_ffmpeg),
		);
		assert_eq!(
			resolve_in("ffmpeg", None, Some(&process_os), Some(fallback_str), &extra),
			Some(process_ffmpeg),
		);
		assert_eq!(
			resolve_in("ffmpeg", None, Some(&empty_os), Some(fallback_str), &extra),
			Some(fallback_ffmpeg),
		);
		assert_eq!(resolve_in("ffmpeg", None, Some(&empty_os), None, &extra), Some(extra_ffmpeg),);

		// Under a minimal macOS GUI PATH, login PATH and standard dirs both
		// resolve.
		let gui_path = OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin");
		assert!(resolve_in("ffprobe", Some(login_str), Some(gui_path), None, &extra).is_some());
		assert_eq!(resolve_in("ffprobe", None, Some(&empty_os), None, &extra), Some(extra_ffprobe),);

		// Relative and empty PATH entries are skipped.
		assert_eq!(
			resolve_in("ffmpeg", Some(".:"), Some(OsStr::new("")), Some("rel/bin"), &[]),
			None,
		);

		// Fallback directories containing `:` are not split as PATH lists.
		let colon_dir = root.dir("a:b");
		let colon_ffmpeg = write_exe(&colon_dir, "ffmpeg", 0o755);
		assert_eq!(
			resolve_in("ffmpeg", None, Some(&empty_os), None, &[colon_dir]),
			Some(colon_ffmpeg),
		);

		// Non-executable files are ignored.
		let bad_dir = root.dir("bad-bin");
		write_exe(&bad_dir, "ffmpeg", 0o644);
		assert_eq!(resolve_in("ffmpeg", None, Some(&empty_os), None, &[bad_dir]), None);
	}
}
