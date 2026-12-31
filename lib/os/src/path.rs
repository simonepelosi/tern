//! Paths as the host spells them: programs found on a `PATH` value the way a
//! shell finds them, a name's raw bytes and back, and `file://` URLs.
//!
//! - [`which`] and [`executable`] look programs up (the web has none).
//! - [`enterable_dir`] tells a directory a program can start in.
//! - [`to_bytes`], [`from_bytes`] and [`from_vec`] convert between paths and
//!   bytes: losslessly on Unix, through (lossy) UTF-8 elsewhere.
//! - [`file_url`] and [`file_url_of`] spell RFC 8089 `file://` URLs.

use std::{
	borrow::Cow,
	ffi::OsStr,
	path::{Path, PathBuf},
};

/// The extensions Windows runs a program by when its name has none.
#[cfg(windows)]
const EXTENSIONS: [&str; 4] = ["exe", "cmd", "bat", "com"];

/// The executable file `program` names, found the way a shell finds it.
///
/// A `program` holding a path separator is a path itself (from `cwd` when
/// relative). Otherwise it is the first executable `program` in the
/// directories of `path` (a `PATH` value: the one the program will run
/// under, not necessarily this process's), in order; on Windows a name
/// without an extension is tried as `.exe`, `.cmd`, `.bat` and `.com`
/// instead. Relative directories, and the empty one that means the current
/// directory, are from `cwd`; without one they are skipped.
pub fn which(program: &str, path: &OsStr, cwd: Option<&Path>) -> Option<PathBuf> {
	if program.is_empty() {
		return None;
	}
	if program.contains('/') || (cfg!(windows) && program.contains('\\')) {
		let file = cwd.map_or_else(|| PathBuf::from(program), |cwd| cwd.join(program));
		return executable(&file).then_some(file);
	}
	std::env::split_paths(path).find_map(|dir| {
		let dir = if dir.is_absolute() {
			dir
		} else {
			cwd?.join(dir)
		};
		candidate(&dir, program)
	})
}

/// `dir/program` (on Windows, with one of [`EXTENSIONS`] when it has none)
/// when it is executable.
fn candidate(dir: &Path, program: &str) -> Option<PathBuf> {
	#[cfg(windows)]
	if Path::new(program).extension().is_none() {
		return EXTENSIONS
			.iter()
			.map(|ext| dir.join(format!("{program}.{ext}")))
			.find(|file| executable(file));
	}
	let file = dir.join(program);
	executable(&file).then_some(file)
}

/// Whether `file` is a regular file this process may execute: on Unix as
/// `access(X_OK)` decides; elsewhere any regular file (Windows decides by
/// extension).
pub fn executable(file: &Path) -> bool {
	file.is_file() && may_execute(file)
}

/// Whether `dir` is a directory this process may enter (make its working
/// directory): on Unix as `access(X_OK)` decides, since another user's
/// private directory still looks like one from outside; elsewhere any
/// directory.
pub fn enterable_dir(dir: &Path) -> bool {
	dir.is_dir() && may_execute(dir)
}

/// Whether this process has execute (for a directory, search) permission on
/// `path`, as `access(X_OK)` decides.
#[cfg(unix)]
fn may_execute(path: &Path) -> bool {
	use std::os::unix::ffi::OsStrExt as _;
	std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|name| {
		// SAFETY: `name` is a NUL-terminated string that outlives the call.
		unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
	})
}

/// No permission to ask about off Unix.
#[cfg(not(unix))]
const fn may_execute(_path: &Path) -> bool {
	true
}

/// The raw bytes of `name`: its own on Unix, its UTF-8 elsewhere (what is
/// not Unicode replaced by U+FFFD).
pub fn to_bytes(name: &OsStr) -> Cow<'_, [u8]> {
	#[cfg(unix)]
	{
		use std::os::unix::ffi::OsStrExt as _;
		Cow::Borrowed(name.as_bytes())
	}
	#[cfg(not(unix))]
	{
		match name.to_string_lossy() {
			Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
			Cow::Owned(text) => Cow::Owned(text.into_bytes()),
		}
	}
}

/// The name of raw `bytes` (the inverse of [`to_bytes`]): those bytes on
/// Unix, their UTF-8 elsewhere (invalid sequences replaced by U+FFFD).
pub fn from_bytes(bytes: &[u8]) -> Cow<'_, OsStr> {
	#[cfg(unix)]
	{
		use std::os::unix::ffi::OsStrExt as _;
		Cow::Borrowed(OsStr::from_bytes(bytes))
	}
	#[cfg(not(unix))]
	{
		match String::from_utf8_lossy(bytes) {
			Cow::Borrowed(text) => Cow::Borrowed(OsStr::new(text)),
			Cow::Owned(text) => Cow::Owned(text.into()),
		}
	}
}

/// The path of owned raw `bytes`, as [`from_bytes`] reads them, without a
/// copy where they are already the path's.
pub fn from_vec(bytes: Vec<u8>) -> PathBuf {
	#[cfg(unix)]
	{
		use std::os::unix::ffi::OsStringExt as _;
		PathBuf::from(std::ffi::OsString::from_vec(bytes))
	}
	#[cfg(not(unix))]
	{
		PathBuf::from(String::from_utf8_lossy_owned(bytes))
	}
}

/// Whose path a `/`-separated path is ([`file_url_of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathStyle {
	/// Unix's, or the web's: a `C:` is an ordinary name.
	Unix,
	/// Windows': drive letters and UNC shares.
	Windows,
}

/// The `file://` URL of absolute `path` ([`file_url_of`] its bytes, on
/// Windows with `/` separators); `None` for a relative path.
pub fn file_url(path: &Path) -> Option<String> {
	#[cfg(windows)]
	{
		file_url_of(path.to_string_lossy().replace('\\', "/").as_bytes(), PathStyle::Windows)
	}
	#[cfg(not(windows))]
	{
		file_url_of(&to_bytes(path.as_os_str()), PathStyle::Unix)
	}
}

/// The `file://` URL of the `/`-separated absolute path `bytes`, every byte
/// but a URL path's unreserved ones and `/` percent-encoded; `None` when it
/// is relative.
///
/// Windows paths take RFC 8089's forms: the drive path `C:/x` is
/// `file:///C:/x` and the UNC path `//server/share` is
/// `file://server/share`, verbatim ones (`//?/C:/x`, `//?/UNC/server/share`)
/// alike; an encoded `C%3A` would name no path the link's opener can find.
/// In a Unix path a `C:` is an ordinary name, encoded, and `//` the root.
pub fn file_url_of(bytes: &[u8], style: PathStyle) -> Option<String> {
	let windows = style == PathStyle::Windows;
	let mut bytes = bytes;
	let mut unc = false;
	if windows {
		if let Some(share) = bytes.strip_prefix(b"//?/UNC/") {
			bytes = share;
			unc = true;
		} else if let Some(verbatim) = bytes.strip_prefix(b"//?/") {
			bytes = verbatim;
		} else if let Some(share) = bytes.strip_prefix(b"//") {
			bytes = share;
			unc = true;
		}
	}
	let mut url = String::with_capacity(bytes.len() + 16);
	url.push_str("file://");
	let rest = if unc {
		bytes
	} else if windows && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
		url.push('/');
		url.push(char::from(bytes[0]));
		url.push(':');
		&bytes[2..]
	} else if bytes.first() == Some(&b'/') {
		bytes
	} else {
		return None;
	};
	for &byte in rest {
		if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
			url.push(char::from(byte));
		} else {
			url.push('%');
			url.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
			url.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 15)]));
		}
	}
	Some(url)
}

/// Converts a Windows verbatim path to the form older programs take.
///
/// A Windows verbatim path (`\\?\C:\x`, `\\?\UNC\server\share\x`: what
/// `canonicalize` gives) as programs unaware of that form take it (`C:\x`,
/// `\\server\share\x`); `None` for any other path, and for a verbatim one
/// naming neither a drive nor a share (`\\?\Volume{…}\x`). wsl.exe, for one,
/// can't translate a verbatim working directory and starts at home.
pub fn legacy_windows(path: &str) -> Option<String> {
	if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
		return Some(format!(r"\\{share}"));
	}
	let rest = path.strip_prefix(r"\\?\")?;
	let bytes = rest.as_bytes();
	(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':').then(|| rest.to_owned())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[cfg(unix)]
	#[test]
	fn the_first_executable_on_path_wins_and_plain_files_are_skipped() {
		use std::{ffi::OsString, os::unix::fs::PermissionsExt};

		let root = tempfile::tempdir().unwrap();
		let dirs = ["a", "b", "c"].map(|name| root.path().join(name));
		for dir in &dirs {
			std::fs::create_dir(dir).unwrap();
		}
		let write = |dir: &Path, mode: u32| {
			let file = dir.join("agent");
			std::fs::write(&file, "#!/bin/sh\n").unwrap();
			std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
		};
		// `a` holds a non-executable file of that name; `b` and `c` real ones.
		write(&dirs[0], 0o644);
		write(&dirs[1], 0o755);
		write(&dirs[2], 0o755);
		let path: OsString = std::env::join_paths(&dirs).unwrap();
		assert_eq!(which("agent", &path, None), Some(dirs[1].join("agent")));
		let reversed = std::env::join_paths(dirs.iter().rev()).unwrap();
		assert_eq!(which("agent", &reversed, None), Some(dirs[2].join("agent")));
		assert_eq!(which("missing", &path, None), None);
		// Relative directories are from `cwd`, and skipped without one.
		assert_eq!(which("agent", OsStr::new("b"), Some(root.path())), Some(dirs[1].join("agent")));
		assert_eq!(which("agent", OsStr::new("b"), None), None);
	}

	#[test]
	fn file_urls_encode_what_a_path_may_hold() {
		let url = |path: &str| file_url_of(path.as_bytes(), PathStyle::Unix);
		assert_eq!(url("/Users/a/Report.pdf").as_deref(), Some("file:///Users/a/Report.pdf"));
		assert_eq!(
			url("/tmp/My Movie #2 (100%)?.mp4").as_deref(),
			Some("file:///tmp/My%20Movie%20%232%20%28100%25%29%3F.mp4")
		);
		assert_eq!(url("/tmp/café.pdf").as_deref(), Some("file:///tmp/caf%C3%A9.pdf"));
		assert_eq!(url("docs/a.pdf"), None);
	}

	#[test]
	fn windows_paths_take_rfc_8089_file_urls() {
		let url = |path: &str| file_url_of(path.as_bytes(), PathStyle::Windows);
		// `C:\Users\…` as the Windows client hands it over, separators turned.
		assert_eq!(
			url("C:/Users/山田/メモ #1.txt").as_deref(),
			Some("file:///C:/Users/%E5%B1%B1%E7%94%B0/%E3%83%A1%E3%83%A2%20%231.txt")
		);
		assert_eq!(url("//server/share/a.txt").as_deref(), Some("file://server/share/a.txt"));
		assert_eq!(url("//?/C:/work").as_deref(), Some("file:///C:/work"));
		assert_eq!(url("//?/UNC/server/share/x").as_deref(), Some("file://server/share/x"));
		// Elsewhere a `C:` is an ordinary name and `//` the root.
		let unix = |path: &[u8]| file_url_of(path, PathStyle::Unix);
		assert_eq!(unix(b"/C:/x").as_deref(), Some("file:///C%3A/x"));
		assert_eq!(unix(b"//x").as_deref(), Some("file:////x"));
	}

	#[test]
	fn verbatim_windows_paths_take_their_legacy_form() {
		assert_eq!(
			legacy_windows(r"\\?\UNC\wsl.localhost\Ubuntu\home\u").as_deref(),
			Some(r"\\wsl.localhost\Ubuntu\home\u")
		);
		assert_eq!(legacy_windows(r"\\?\C:\Users\u").as_deref(), Some(r"C:\Users\u"));
		assert_eq!(legacy_windows(r"\\?\Volume{1234}\x"), None);
		assert_eq!(legacy_windows(r"\\wsl$\Ubuntu"), None);
		assert_eq!(legacy_windows(r"C:\Users\u"), None);
	}
}
