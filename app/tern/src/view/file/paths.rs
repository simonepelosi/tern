//! Paths in file blocks: `file://` URLs and links resolved against a block's
//! folder, home expanded, `.` and `..` folded.

use super::*;
use crate::pathlink::Kind;

/// The file a path in block `id` names (a link ⌘-clicked or force-clicked),
/// on the block's host: [`linked_path`] from the block's folder.
pub(in crate::view) fn linked_file(app: &Tern, id: u64, path: &str) -> Option<FileRef> {
	let file = &app.session.pane(id).and_then(Pane::file)?.file;
	Some(FileRef { host: file.host, path: linked_path(file.host, &file.dir(), path) })
}

/// Where `path`, linked from a document in folder `dir` on `host`, points:
/// [`anchored`] against `dir`, `.` and `..` folded.
pub(super) fn linked_path(host: crate::session::hosts::HostId, dir: &Path, path: &str) -> PathBuf {
	normalize(&anchored(host, Path::new(path), || dir.to_path_buf()))
}

/// The path (percent-decoded) and line/column a `file://host/path` URL
/// clicked in a pane on `host` names (`#L12`, `#L12C4`, `#12` or `#L10-L20`
/// fragments give the lines); `None` for other URLs.
///
/// The link resolves on `host`, the host of the pane that printed it, so the
/// URL's host part (`ls --hyperlink` writes its machine's name) is dropped,
/// except in a Windows client's own panes, where another machine's name is
/// a UNC server: `file://server/share/a.txt` is `\\server\share\a.txt`. A
/// Linux path (`file:///home/me/a.txt`) a program in WSL wrote, in a pane
/// or document working in `dir`, is the WSL file system's
/// ([`crate::pathlink::wsl_at`]). A drive path keeps its drive on a
/// Windows client and in any other host's pane, which may run Windows.
pub fn file_url(
	url: &str,
	host: crate::session::hosts::HostId,
	dir: &Path,
) -> Option<(PathBuf, Option<LineRange>, Option<u32>)> {
	let here = crate::session::hosts::on_this_machine(host);
	let shares = cfg!(windows) && here;
	// WSL's server names a Windows host's share wherever the pane runs: a
	// remote Windows host's link keeps it (tern-sdk#389).
	let (path, line, col) = file_url_text(url, cfg!(windows) || !here, |server| {
		crate::pathlink::wsl_server(server)
			|| (shares && !crate::session::hosts::names_this_machine(server))
	})?;
	let path =
		crate::pathlink::wsl_at(Path::new(&path), dir, here).unwrap_or_else(|| PathBuf::from(path));
	Some((path, line, col))
}

/// The `file:` address a browser block on `file`'s host shows it at, spelled
/// by the rules of the host's paths rather than this machine's.
///
/// `None` where a page there could not load it: a `~` path, which only the
/// host's hub expands, and a file on a remote Windows host's server share
/// (its pages load the host's own files, `crate::daemon::remote`'s `origin`).
pub fn page_url(file: &FileRef) -> Option<String> {
	use stencil_os::path::{PathStyle, file_url_of};
	if crate::session::hosts::on_this_machine(file.host) {
		return stencil_os::path::file_url(&file.path);
	}
	let path = file.path.to_str()?;
	match crate::pathlink::windows_absolute(path) {
		Some(windows) => file_url_of(windows.replace('\\', "/").as_bytes(), PathStyle::Windows)
			.filter(|url| url.starts_with("file:///")),
		None => file_url_of(path.as_bytes(), PathStyle::Unix),
	}
}

/// Pane `id`'s directory, which its links resolve from (empty without the
/// pane).
pub fn pane_dir(app: &Tern, id: u64) -> &Path {
	app.session
		.pane(id)
		.map_or_else(|| Path::new(""), |p| p.dir.path.as_path())
}

/// [`file_url`]'s path as text, by Windows' rules when `windows`:
/// a drive path is RFC 8089's `file:///C:/x` or, as tools also write it, a
/// drive where the host goes (`file://C:/x`; eza's `file://C:\x`), with `\`
/// and `/` alike. Taken for a host, that drive would be dropped and the rest
/// opened as a new file on the current drive.
///
/// Any other authority (`file://server/share/a.txt`) is a UNC path's server
/// (`\\server\share\a.txt`, RFC 8089's UNC form) when `windows` and
/// `server(authority)` say so; otherwise, like `localhost`, it names the
/// machine the path is on and is dropped.
pub(super) fn file_url_text(
	url: &str,
	windows: bool,
	server: impl FnOnce(&str) -> bool,
) -> Option<(String, Option<LineRange>, Option<u32>)> {
	let rest = url.strip_prefix("file://")?;
	let (rest, fragment) = rest
		.split_once('#')
		.map_or((rest, None), |(r, f)| (r, Some(f)));
	let bytes = rest.as_bytes();
	let drive = windows
		&& bytes.len() >= 2
		&& bytes[0].is_ascii_alphabetic()
		&& bytes[1] == b':'
		&& bytes.get(2).is_none_or(|&b| b == b'/' || b == b'\\');
	let (authority, path) = if drive {
		("", rest)
	} else {
		rest.split_at(rest.find('/')?)
	};
	let mut path = stencil_encoding::percent::decode_str(path)?.into_owned();
	if windows && stencil_editor::file::drive_path(&path).len() < path.len() {
		path.remove(0);
	} else if windows && !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
		let authority = stencil_encoding::percent::decode_str(authority)?;
		if server(&authority) {
			path = format!(r"\\{authority}{}", path.replace('/', "\\"));
		}
	}
	let (line, col) = fragment.map_or_default(stencil_editor::file::fragment_position);
	Some((path, line, col))
}

/// The path, line and column the link `url` clicked in pane `id` names when it
/// is a path rather than a URL (see [`crate::pathlink::linked`]).
///
/// `~` is home, a relative path is under the pane's directory (the home folder
/// before the shell reports one). On another machine `~` stays as written:
/// the host's hub expands it. A WSL program's Linux path names the WSL file
/// system ([`crate::pathlink::resolve_in`]).
pub fn link_path(
	app: &Tern,
	id: u64,
	url: &str,
) -> Option<(PathBuf, Option<LineRange>, Option<u32>)> {
	let (written, line, col) = crate::pathlink::linked(url)?;
	let host = crate::session::hosts::host_of(id);
	let home = if crate::session::hosts::on_this_machine(host) {
		crate::session::home_dir()
	} else {
		PathBuf::from("~")
	};
	let cwd = app
		.session
		.pane(id)
		.map_or_else(|| home.clone(), |p| p.dir.path.clone());
	let mut path = PathBuf::new();
	crate::pathlink::resolve_in(&mut path, host, &written, &cwd, &home);
	Some((path, line, col))
}

/// `file`'s path as the session identifies it: absolute (relative paths
/// resolve against the focused pane's directory) and, on this machine,
/// canonical when it exists (symlinks and `..` resolved). A remote host's
/// path keeps its `~` (the host's hub expands it) and counts as absolute
/// when rooted: `/home/me` is not absolute to a Windows client.
pub fn resolve(app: &Tern, file: &FileRef) -> PathBuf {
	resolve_job(app, file)()
}

/// Looks up `file`, which a followed link names, and hands `then` its
/// identity ([`resolve`]) and what it is.
///
/// This machine's disk is asked on a worker and `then` runs once it answered:
/// a mount that is slow to, or never does, must not hold the window. Another
/// host's file is [`Kind::File`] at once, its hub finding out when it opens.
pub(in crate::view) fn look_up(
	app: &mut Tern,
	file: FileRef,
	then: impl FnOnce(&mut Tern, FileRef, Kind) + 'static,
) {
	let host = file.host;
	let resolve = resolve_job(app, &file);
	if file.is_note() || !crate::session::hosts::on_this_machine(host) {
		then(app, FileRef { host, path: resolve() }, Kind::File);
		return;
	}
	link_io(
		app,
		move || {
			let path = resolve();
			let kind = Kind::of(&path);
			(path, kind)
		},
		move |app, (path, kind)| then(app, FileRef { host, path }, kind),
	);
}

/// Capture the focused directory and expand `~` now, leaving filesystem
/// access to the caller's worker. Notes have no filesystem identity.
pub fn resolve_job(app: &Tern, file: &FileRef) -> impl FnOnce() -> PathBuf + Send + use<> {
	let host = file.host;
	let note = file.is_note();
	let path = if note {
		file.path.clone()
	} else {
		anchored(host, &file.path, || {
			// Another host's pane is no directory of this file's.
			app.session
				.focused()
				.filter(|p| crate::session::hosts::host_of(p.id) == host)
				.map_or_else(
					|| {
						if crate::session::hosts::on_this_machine(host) {
							crate::session::home_dir()
						} else {
							PathBuf::from("~")
						}
					},
					|p| p.dir.path.clone(),
				)
		})
	};
	move || if note { path } else { identify(host, &path) }
}

/// `path` on `host` as the session identifies it, relative paths under
/// `base` (a pane's directory: [`resolve`], a surface's media node):
/// absolute and, on this machine, canonical when it exists.
pub fn resolve_at(
	host: crate::session::hosts::HostId,
	path: &Path,
	base: impl FnOnce() -> PathBuf,
) -> PathBuf {
	identify(host, &anchored(host, path, base))
}

fn identify(host: crate::session::hosts::HostId, path: &Path) -> PathBuf {
	if crate::session::hosts::on_this_machine(host) {
		return canonical_or_normalized(path);
	}
	normalize(path)
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
	#[cfg(native)]
	if let Ok(canonical) = dunce::canonicalize(path) {
		return canonical;
	}
	normalize(path)
}

/// A one-shot stat or byte range needs no session identity. The hub's stat
/// worker canonicalizes the name; opening a range follows symlinks too.
pub(in crate::view) enum HubPath {
	/// The hub can resolve this name directly.
	Ready(FileRef),
	/// This local spelling needs [`Self::resolve`] on a worker first.
	Resolve(PathBuf),
}

impl HubPath {
	/// A path or `file://` URL from a pane on `host` working in `base`.
	pub(in crate::view) fn at(host: HostId, path: &str, base: PathBuf) -> Self {
		let url = file_url(path, host, &base);
		let path = url
			.as_ref()
			.map_or_else(|| Path::new(path), |(path, ..)| path.as_path());
		let path = anchored(host, path, || base);
		if crate::session::hosts::on_this_machine(host) {
			// A symlink before `..` must be followed before folding, but a
			// *missing* component falls back to lexical folding. Resolve those
			// cases off-thread, as well as names the hub's absolute UTF-8 path
			// cannot represent directly. A trailing slash or `/.` can also
			// make an otherwise readable file fail canonicalization.
			if !path.is_absolute()
				|| path.to_str().is_none()
				|| path
					.components()
					.any(|c| c == std::path::Component::ParentDir)
				|| path.components().as_path().as_os_str() != path.as_os_str()
			{
				return Self::Resolve(path);
			}
			return Self::Ready(FileRef { host, path });
		}
		Self::Ready(FileRef { host, path: normalize(&path) })
	}

	/// The same canonical name or lexical fallback as [`resolve_at`].
	pub(in crate::view) fn resolve(path: &Path) -> FileRef {
		FileRef { host: crate::session::hosts::LOCAL, path: canonical_or_normalized(path) }
	}
}

/// `path` on `host` made absolute (not folded): on this machine `~` is its
/// home; another machine's path keeps its `~` (the host's hub expands it)
/// and counts as absolute when rooted (`/home/me` is not absolute to a
/// Windows client), as a Windows drive or server path does on any machine
/// ([`crate::pathlink::windows_absolute`]: `C:\x` is not absolute to a Mac);
/// any other relative path is under `base`. A program in WSL (on a Windows
/// client, or with `base` a WSL share on any host) writes Linux paths:
/// rooted, or relative to its Linux directory, they name the WSL file
/// system ([`crate::pathlink::wsl_at`]).
pub(super) fn anchored(
	host: crate::session::hosts::HostId,
	path: &Path,
	base: impl FnOnce() -> PathBuf,
) -> PathBuf {
	let here = crate::session::hosts::on_this_machine(host);
	let path = if here {
		expand_home(path)
	} else {
		path.to_path_buf()
	};
	if let Some(windows) = path.to_str().and_then(crate::pathlink::windows_absolute) {
		return PathBuf::from(windows);
	}
	// A rooted path is a Mac's or Linux machine's own; anywhere else it may
	// be a WSL program's.
	if (here && !cfg!(windows) && path.is_absolute()) || (!here && path.starts_with("~")) {
		return path;
	}
	let base = base();
	if let Some(native) = crate::pathlink::wsl_at(&path, &base, here) {
		return native;
	}
	if path.is_absolute() || (!here && path.has_root()) {
		return path;
	}
	crate::pathlink::join(&base, &path)
}

/// `~` and `~/…` expanded to this machine's home.
pub(super) fn expand_home(path: &Path) -> PathBuf {
	match path.strip_prefix("~") {
		Ok(rest) => crate::session::home_dir().join(rest),
		Err(_) => path.to_path_buf(),
	}
}

/// `path` with `.` and `..` components folded (lexically: for files that
/// don't exist yet, or live on another host; a `..` above another host's
/// `~` stays for its hub, see [`crate::pathlink::up`]). On Windows a path
/// without a drive or UNC prefix is a remote host's POSIX path and keeps
/// `/` ([`fold_posix`]).
pub fn normalize(path: &Path) -> PathBuf {
	use std::path::Component;
	#[cfg(windows)]
	if !matches!(path.components().next(), Some(Component::Prefix(_))) {
		return PathBuf::from(fold_posix(&path.to_string_lossy()));
	}
	let mut out = PathBuf::new();
	for part in path.components() {
		match part {
			Component::CurDir => {},
			Component::ParentDir => crate::pathlink::up(&mut out),
			other => out.push(other),
		}
	}
	out
}

/// A remote host's POSIX path as a Windows client holds it, `.` and `..`
/// folded and spelled with `/`: `\` separates too (Windows' `PathBuf` joins
/// with it), a leading `/` and `~` stay, and so does a `..` above the `~`
/// (the host's hub expands it: `~/..` is its home's parent).
#[cfg_attr(not(windows), allow(dead_code, reason = "Windows clients only; tested everywhere"))]
pub(super) fn fold_posix(path: &str) -> String {
	let rooted = path.starts_with(['/', '\\']);
	let mut parts: Vec<&str> = Vec::new();
	for part in path.split(['/', '\\']) {
		match part {
			"" | "." => {},
			".."
				if parts
					.last()
					.is_some_and(|p| *p != ".." && (rooted || parts.len() > 1 || *p != "~")) =>
			{
				parts.pop();
			},
			".." if rooted => {},
			part => parts.push(part),
		}
	}
	let joined = parts.join("/");
	if rooted { format!("/{joined}") } else { joined }
}
