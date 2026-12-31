//! File paths in terminal output and links.
//!
//! Where a path points ([`resolve`]), the path a link target names
//! ([`linked`]) and whether a path exists ([`Exists`], read off the UI
//! thread). The grammar that finds paths in text is
//! [`stencil_termview::pathlink`]. On a Windows client a pane on this
//! machine may run WSL, whose programs write Linux paths: those name the
//! WSL file system, in the distribution the pane runs ([`resolve_in`],
//! [`wsl_at`], [`host_path`]).
//!
//! Existence on this machine is one worker thread's job; a path on another
//! machine (a remote host's pane) is asked of that host's file hub through
//! the file service ([`crate::files::client::Files::stat`]). The view asks
//! for resolved paths and the answers come back on the window's wake
//! ([`Exists::poll`], [`Exists::answer`]); the UI thread never touches the
//! disk.

use std::{
	collections::{HashMap, HashSet},
	path::{Component, Path, PathBuf},
};

#[cfg(native)]
use flume::{Receiver, Sender};
use stencil_code::LineRange;
#[cfg(native)]
use stencil_thread::Wake;

use crate::session::hosts::{self, HostId};

/// Writes where `path` (as written) points into `into`: `~` is `home`, a
/// relative path is under `cwd`; `.` and `..` are folded lexically (as
/// editors and terminals do, see [`up`]).
///
/// A Windows path ([`windows_root`]), or a relative one under a Windows
/// directory, follows Windows' rules whatever this machine's are (a remote
/// Windows host's pane): split at `\` and `/`, written with `\`.
pub fn resolve(into: &mut PathBuf, path: &str, cwd: &Path, home: &Path) {
	into.as_mut_os_string().clear();
	if path == "~" {
		into.as_mut_os_string().push(home);
		return;
	}
	// Below a POSIX home `C:` is a name (`~/C:/x`).
	let (path, base, windows) = match path.strip_prefix("~/") {
		Some(rest) => (rest, home, home.to_str().and_then(windows_absolute).is_some()),
		None => (path, cwd, true),
	};
	if windows && let Some(native) = resolve_windows(path, base) {
		into.as_mut_os_string().push(native);
		return;
	}
	// Windows treats `/home` as drive-relative and `PathBuf::push` inserts
	// backslashes. Keep the host's spelling in the link and its lookup key.
	into.as_mut_os_string().push(if path.starts_with('/') {
		Path::new("/")
	} else {
		base
	});
	for part in path.split('/') {
		match part {
			"" | "." => {},
			".." => up(into),
			name => push_posix(into, Path::new(name)),
		}
	}
}

fn push_posix(into: &mut PathBuf, path: &Path) {
	let text = into.as_mut_os_string();
	if !text.is_empty() && !text.as_encoded_bytes().ends_with(b"/") {
		text.push("/");
	}
	text.push(path);
}

/// [`resolve`] for a Windows path, or a relative path under a Windows `cwd`;
/// `None` for any other.
fn resolve_windows(path: &str, cwd: &Path) -> Option<String> {
	fn fold<'a>(names: &mut Vec<&'a str>, rest: &'a str) {
		for name in rest.split(['/', '\\']) {
			match name {
				"" | "." => {},
				".." => {
					names.pop();
				},
				name => names.push(name),
			}
		}
	}
	let cwd = cwd.to_str().and_then(windows_root);
	let mut names = Vec::new();
	let (root, rest) = match windows_root(path) {
		// `\x` is on the directory's drive.
		Some(("", rest)) => (cwd.map_or("", |(root, _)| root), rest),
		Some(found) => found,
		None if !path.starts_with('/') => {
			let (root, above) = cwd?;
			fold(&mut names, above);
			(root, path)
		},
		// A Windows client reads `/x` as on the directory's drive too.
		None if cfg!(windows) => (cwd.filter(|(root, _)| !root.is_empty())?.0, path),
		None => return None,
	};
	fold(&mut names, rest);
	let mut out = String::from(root);
	for name in &names {
		out.push('\\');
		out.push_str(name);
	}
	if names.is_empty() && (root.is_empty() || root.ends_with(':')) {
		out.push('\\');
	}
	Some(out)
}

/// A Windows path's root and the names below it: `C:\x` (or `C:/x`, or
/// `/C:/x` as a `file:` URL and omp write it) is `("C:", "x")`,
/// `\\server\share\x` is `(r"\\server\share", "x")` and `\x` is `("", "x")`.
/// `None` for any other path.
fn windows_root(path: &str) -> Option<(&str, &str)> {
	let sep = |c: char| c == '/' || c == '\\';
	let path = stencil_editor::file::drive_path(path);
	let bytes = path.as_bytes();
	if bytes.len() >= 2
		&& bytes[0].is_ascii_alphabetic()
		&& bytes[1] == b':'
		&& bytes.get(2).is_none_or(|&b| b == b'/' || b == b'\\')
	{
		return Some((&path[..2], path.get(3..).unwrap_or("")));
	}
	if path.starts_with(r"\\") {
		let end = |from: usize| path[from..].find(sep).map_or(path.len(), |at| from + at);
		// A verbatim share has the same server and share after its longer prefix.
		let unc = r"\\?\UNC\";
		let server = end(if path.starts_with(unc) { unc.len() } else { 2 });
		let share = if server < path.len() {
			end(server + 1)
		} else {
			server
		};
		return Some((&path[..share], path.get(share + 1..).unwrap_or("")));
	}
	path.strip_prefix('\\').map(|rest| ("", rest))
}

/// `path` when it is a Windows path rooted at a drive or a server (`C:\x`,
/// `C:/x`, `\\server\share\x`), which is absolute on any machine; `/C:/x`,
/// as a `file:` URL and omp write it, is `C:/x`. `None` for any other path.
pub fn windows_absolute(path: &str) -> Option<&str> {
	windows_root(path)
		.is_some_and(|(root, _)| !root.is_empty())
		.then(|| stencil_editor::file::drive_path(path))
}

/// `path`, a Windows path rooted at a drive or a server
/// ([`windows_absolute`]), split into the folder holding its last name and
/// that name, by Windows' rules on any machine (either separator), where
/// [`Path`] on a Mac reads `C:\x\y.rs` as one name: `C:\x\y.rs` is
/// (`C:\x`, `y.rs`), `C:\y.rs` is (`C:\`, `y.rs`). `None` for any other
/// path, and for a root.
pub fn windows_split(path: &str) -> Option<(&str, &str)> {
	let sep = |c: char| c == '/' || c == '\\';
	let (root, rest) = windows_root(path).filter(|(root, _)| !root.is_empty())?;
	if rest.trim_matches(sep).is_empty() {
		return None;
	}
	let path = stencil_editor::file::drive_path(path).trim_end_matches(sep);
	let at = path.rfind(sep)?;
	// The root keeps its separator: `C:` alone is the drive's current folder.
	let dir = if at == root.len() {
		&path[..=at]
	} else {
		&path[..at]
	};
	Some((dir, &path[at + 1..]))
}

/// `path` below directory `dir` (empty for `dir` itself), as written in
/// `path`; `None` when it is not `dir` or inside it.
///
/// Two Windows paths rooted at a drive or a server ([`windows_absolute`])
/// compare by Windows' rules on any machine: either separator, letters in
/// any case. A remote Windows host's pane seen from a Mac reports `C:\x\y`
/// where its git names the checkout `C:/x`. A WSL distribution's share is
/// one by either of its names (`\\wsl.localhost\Ubuntu`, `\\wsl$\Ubuntu`),
/// and a Linux path against a Windows one is a WSL program's
/// ([`linux_native`]): a pane in WSL works in `/home/me/repo`, which its
/// Windows host's hub and git name `\\wsl.localhost\Ubuntu\home\me\repo`.
pub fn below<'a>(path: &'a Path, dir: &Path) -> Option<&'a Path> {
	fn rooted(path: &str) -> Option<(&str, &str)> {
		windows_root(path).filter(|(root, _)| !root.is_empty())
	}
	let sep = |c: char| c == '/' || c == '\\';
	let (text, dir_text) = (path.to_str(), dir.to_str());
	let windows = (text.and_then(rooted), dir_text.and_then(rooted));
	let ((root, mut rest), (dir_root, dir_rest)) = match windows {
		(Some(path), Some(dir)) => (path, dir),
		(None, None) => return path.strip_prefix(dir).ok(),
		// A program in WSL names a folder by its Linux path, Windows by the
		// share or drive it reaches it by: the Linux side as Windows names
		// it in the Windows side's distribution.
		(Some((root, _)), None) => {
			let dir = linux_native(dir_text?, wsl_distro(root))?;
			return below(path, Path::new(&dir));
		},
		(None, Some((dir_root, _))) => {
			let native = linux_native(text?, wsl_distro(dir_root))?;
			let names = below(Path::new(&native), dir)?
				.to_str()?
				.split(sep)
				.filter(|name| !name.is_empty())
				.count();
			// The Linux path ends in the same names, after its own separator.
			let text = text?.trim_end_matches(sep);
			let mut start = text.len();
			for _ in 0..names {
				start = text[..start]
					.trim_end_matches(sep)
					.rfind(sep)
					.map_or(0, |at| at + 1);
			}
			return Some(Path::new(&text[start..]));
		},
	};
	let same = |a: &str, b: &str| {
		a.len() == b.len()
			&& a
				.chars()
				.zip(b.chars())
				.all(|(a, b)| a.eq_ignore_ascii_case(&b) || (sep(a) && sep(b)))
	};
	let shares = wsl_distro(root)
		.zip(wsl_distro(dir_root))
		.is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
	if !shares && !same(root, dir_root) {
		return None;
	}
	for name in dir_rest.split(sep).filter(|n| !n.is_empty() && *n != ".") {
		rest = rest.trim_start_matches(sep);
		let (first, after) = rest.split_at(rest.find(sep).unwrap_or(rest.len()));
		if !same(first, name) {
			return None;
		}
		rest = after;
	}
	Some(Path::new(rest.trim_start_matches(sep)))
}

/// Splits a WSL share path (`\\wsl.localhost\Ubuntu\home\me` or
/// `\\wsl$\Ubuntu\home\me`) into its borrowed `(distro, tail)` parts without
/// allocating.
fn wsl_share_parts(path: &str) -> Option<(&str, &str)> {
	let sep = ['/', '\\'];
	let rest = path
		.strip_prefix(r"\\")
		.or_else(|| path.strip_prefix("//"))?;
	let (server, rest) = rest.split_once(sep)?;
	if !wsl_server(server) {
		return None;
	}
	let (distro, tail) = rest.split_once(sep).unwrap_or((rest, ""));
	(!distro.is_empty()).then_some((distro, tail))
}

/// The WSL distribution and Linux path inside it for a WSL share path
/// (`\\wsl.localhost\Ubuntu\home\me` or `\\wsl$\Ubuntu\home\me`).
///
/// Accepts either separator; the share root itself maps to `"/"`.
#[cfg(any(windows, test))]
pub(crate) fn wsl_share(path: &Path) -> Option<(&str, String)> {
	let sep = ['/', '\\'];
	let (distro, tail) = wsl_share_parts(path.to_str()?)?;
	let mut linux = String::new();
	for part in tail.split(sep).filter(|p| !p.is_empty()) {
		linux.push('/');
		linux.push_str(part);
	}
	if linux.is_empty() {
		linux.push('/');
	}
	Some((distro, linux))
}

/// The WSL distribution whose share holds `path` (a [`windows_root`] root,
/// or anything below it), by either name Windows gives it:
/// `\\wsl.localhost\Ubuntu`, and `\\wsl$\Ubuntu` as Windows 10 names it.
/// Either separator: a Mac reads a remote WSL shell's directory as
/// `//wsl.localhost/Ubuntu/home/me`.
fn wsl_distro(path: &str) -> Option<&str> {
	wsl_share_parts(path).map(|(distro, _)| distro)
}

/// Whether `server` is the one Windows serves WSL's file systems under:
/// `wsl.localhost`, or `wsl$` as Windows 10 names it.
pub fn wsl_server(server: &str) -> bool {
	server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$")
}

/// `path` under directory `dir` when relative.
///
/// A Windows path rooted at a drive or a server ([`windows_absolute`])
/// stays whole on any machine. Under a Windows directory the path joins as
/// [`stencil_files::proto::join`] spells file tree entries, so the result
/// stays under its tree's root; a POSIX root or an unexpanded remote home
/// keeps `/` even on Windows, before the path reaches the file service.
pub fn join(dir: &Path, path: &Path) -> PathBuf {
	if let Some(windows) = path.to_str().and_then(windows_absolute) {
		return PathBuf::from(windows);
	}
	if dir.to_str().and_then(windows_absolute).is_some() {
		return dir.join(path);
	}
	if path.has_root() {
		return path.to_path_buf();
	}
	let mut out = dir.to_path_buf();
	if !path.is_empty() {
		push_posix(&mut out, path);
	}
	out
}

/// The folder holding `path`, by the rules of the host that owns it; `None`
/// for a root, a Windows host's (`C:\`) on any machine too.
pub fn parent(path: &Path) -> Option<&Path> {
	match path.to_str().filter(|text| !text.starts_with('/')) {
		Some(text) if windows_absolute(text).is_some() => {
			windows_split(text).map(|(dir, _)| Path::new(dir))
		},
		_ => path.parent(),
	}
}

/// `path`'s sibling `name`, spelled as the file tree spells its entries.
/// `name` is one name whatever it looks like: a POSIX host may hold a file
/// called `C:`.
pub fn with_file_name(path: &Path, name: &str) -> PathBuf {
	stencil_files::proto::join(parent(path).unwrap_or(path), name.as_bytes())
}

/// Local file trees run in the window, bypassing the daemon's translation
/// of WSL paths. Remote trees must use the distribution on their own host.
pub fn tree_dir(host: HostId, dir: impl AsRef<Path> + Into<PathBuf>) -> PathBuf {
	if hosts::on_this_machine(host)
		&& let Some(native) = host_path(dir.as_ref())
	{
		return native;
	}
	dir.into()
}

/// Where this machine reaches `path`, which a window sent its daemon or hub,
/// when it names that file otherwise.
///
/// On Windows, that is a Linux path a program in
/// WSL wrote, in the default distribution ([`linux_native`]). A window
/// resolves what a WSL pane writes in the distribution its directory names
/// ([`wsl_at`]); a path it sent as written, with no directory to tell
/// (`/home/me/x.rs`, a Files tree on a pane that reported a Linux directory),
/// is the default one's. `None` for any other path, and on any other machine.
#[cfg(windows)]
pub fn host_path(path: &Path) -> Option<PathBuf> {
	linux_native(path.to_str()?, default_distro()).map(PathBuf::from)
}

/// Where this machine reaches `path`, which a window sent its daemon or hub,
/// when it names that file otherwise.
///
/// On Windows, a Linux path a program in WSL wrote. `None` for any other
/// path, and on any other machine.
#[cfg(not(windows))]
pub const fn host_path(_path: &Path) -> Option<PathBuf> {
	None
}

/// [`resolve`] for a pane on `host` working in `cwd`: a path a program in
/// WSL wrote names the file Windows reaches it by ([`wsl_at`]).
pub fn resolve_in(into: &mut PathBuf, host: HostId, path: &str, cwd: &Path, home: &Path) {
	match wsl_at(Path::new(path), cwd, hosts::on_this_machine(host)) {
		// Folded as any Windows path.
		Some(native) => resolve(into, &native.to_string_lossy(), cwd, home),
		None => resolve(into, path, cwd, home),
	}
}

/// Where Windows reaches the file a program in WSL names as `path` from
/// directory `dir`, a pane's or a document's: `None` when it is not a
/// WSL program's.
///
/// A pane works in WSL when its directory is a distribution's share, as a
/// WSL shell reports it (`\\wsl.localhost\Debian\home\me`): its Linux paths
/// are in that distribution, on this machine or a remote Windows host. On a
/// Windows client any pane here may run a program in WSL, in the default
/// distribution unless its directory names another. `/mnt/c/x` (WSL's
/// mount of drive C:) and `/c/x` (Git Bash's) are `C:\x`, any other rooted
/// path (`/home/me/x`) is in the distribution's share, and a relative one
/// under a Linux `dir` is under that directory's share. A path Windows
/// names (`C:\x`, `/C:/x`, `\\server\share\x`), `~`, and a relative path
/// under a Windows directory are `None`: [`resolve`] reads them.
pub fn wsl_at(path: &Path, dir: &Path, here: bool) -> Option<PathBuf> {
	let windows_here = here && cfg!(windows);
	wsl_in(path.to_str()?, dir.to_str()?, windows_here, default_distro()).map(PathBuf::from)
}

/// The default WSL distribution's name, read once.
#[cfg(windows)]
pub(crate) fn default_distro() -> Option<&'static str> {
	static DISTRO: std::sync::LazyLock<Option<String>> =
		std::sync::LazyLock::new(lxss::default_distro);
	DISTRO.as_deref()
}

/// The default WSL distribution's name: none off Windows.
#[cfg(not(windows))]
const fn default_distro() -> Option<&'static str> {
	None
}

/// [`wsl_at`]'s Windows path for `path` from `dir`: in the distribution
/// whose share `dir` is, else, when `windows_here` (a pane on a Windows
/// client), in `default`. `.` and `..` fold, never above the root.
fn wsl_in(path: &str, dir: &str, windows_here: bool, default: Option<&str>) -> Option<String> {
	let distro = match wsl_distro(dir) {
		Some(distro) => Some(distro),
		None if windows_here => default,
		None => return None,
	};
	if let Some(native) = linux_native(path, distro) {
		return Some(native);
	}
	let relative =
		!path.is_empty() && !path.starts_with(['/', '\\', '~']) && windows_root(path).is_none();
	if !relative {
		return None;
	}
	resolve_windows(path, Path::new(&linux_native(dir, distro)?))
}

/// Where Windows reaches `path`, a Linux path (`/` or `\` separated) a
/// program in WSL wrote in distribution `distro`: `/mnt/c/x` and `/c/x` are
/// `C:\x`, anything else is in the distribution's share
/// (`\\wsl.localhost\Ubuntu\home\me\x`). `None` for a path with a drive
/// (`/C:/x` too, a `file:` URL's form) or a server, or a Linux path with no
/// distribution to hold it.
fn linux_native(path: &str, distro: Option<&str>) -> Option<String> {
	if stencil_editor::file::drive_path(path).len() < path.len() {
		return None;
	}
	let sep = |c: char| c == '/' || c == '\\';
	let rest = path.strip_prefix(sep).filter(|r| !r.starts_with(sep))?;
	let drive = |name: &str| name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic();
	let (first, after) = rest.split_once(sep).unwrap_or((rest, ""));
	let (second, below) = after.split_once(sep).unwrap_or((after, ""));
	let (mut out, names) = if first == "mnt" && drive(second) {
		(format!("{}:", second.to_ascii_uppercase()), below)
	} else if drive(first) {
		(format!("{}:", first.to_ascii_uppercase()), after)
	} else {
		(format!(r"\\wsl.localhost\{}", distro?), rest)
	};
	for name in names.split(sep).filter(|n| !n.is_empty()) {
		out.push('\\');
		out.push_str(name);
	}
	if out.ends_with(':') {
		out.push('\\');
	}
	Some(out)
}

/// The WSL distributions registered for the user.
#[cfg(windows)]
mod lxss {
	use std::ptr;

	use windows_sys::Win32::{
		Foundation::ERROR_MORE_DATA,
		System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
	};

	/// The key WSL registers them under, one subkey (`{GUID}`) each.
	const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";

	/// The default distribution's name (`wsl.exe` with no `-d` starts it);
	/// `None` without WSL or a distribution.
	pub(super) fn default_distro() -> Option<String> {
		let id = text(LXSS, "DefaultDistribution")?;
		text(&format!(r"{LXSS}\{id}"), "DistributionName").filter(|name| !name.is_empty())
	}

	/// String value `name` of the current user's key `key`; `None` when
	/// absent or unreadable.
	fn text(key: &str, name: &str) -> Option<String> {
		let wide = |s: &str| {
			s.encode_utf16()
				.chain(std::iter::once(0))
				.collect::<Vec<u16>>()
		};
		let (key, name) = (wide(key), wide(name));
		let mut buf: Vec<u16> = vec![0; 128];
		loop {
			let mut size = u32::try_from(buf.len() * 2).ok()?;
			// SAFETY: both strings are NUL-terminated; `buf` holds `size`
			// bytes.
			let status = unsafe {
				RegGetValueW(
					HKEY_CURRENT_USER,
					key.as_ptr(),
					name.as_ptr(),
					RRF_RT_REG_SZ,
					ptr::null_mut(),
					buf.as_mut_ptr().cast(),
					&mut size,
				)
			};
			match status {
				0 => {
					buf.truncate(size as usize / 2);
					let text = String::from_utf16_lossy(&buf);
					return Some(text.trim_end_matches('\0').to_owned());
				},
				ERROR_MORE_DATA => buf.resize((size as usize).div_ceil(2), 0),
				_ => return None,
			}
		}
	}
}

/// Folds a `..` onto `into`, lexically: drops its last name.
///
/// A root stays put; an unresolved home (`~`, another machine's, which its hub
/// expands) or a relative path keeps the `..` (`~/..`), for whoever resolves it
/// to go above.
pub fn up(into: &mut PathBuf) {
	match into.components().next_back() {
		Some(Component::Normal(_)) if into.as_os_str() != "~" => {
			into.pop();
		},
		Some(Component::RootDir | Component::Prefix(_)) => {},
		_ => push_posix(into, Path::new("..")),
	}
}

/// The path and position a link target names when it is a path rather than a
/// URL.
///
/// The path is as written, `%XX`-decoded: an OSC 8 or Markdown link such as
/// `./README.md`, `../b.md#L3`, `docs/x.md:12`, `src/a.rs:10-20`,
/// `src/a.rs#L10-L20`, `~/notes.md` or `C:\x\y.md`. `None` for a target with
/// a URL scheme (`https:`, `file:`, `mailto:`), an in-document `#anchor` or
/// nothing; resolve the path with [`resolve`].
pub fn linked(target: &str) -> Option<(String, Option<LineRange>, Option<u32>)> {
	if target.is_empty() || target.starts_with('#') || stencil_editor::file::has_scheme(target) {
		return None;
	}
	let (path, line, col) = stencil_editor::file::path_link(target);
	(!path.is_empty()).then_some((path, line, col))
}

/// What a path names on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// A file (or anything not a directory).
	File,
	/// A directory.
	Dir,
	/// Nothing (or nothing readable).
	Missing,
}

impl Kind {
	/// What `path` is on this machine. It answers when the disk does: never
	/// ask on the window's thread.
	pub fn of(path: &Path) -> Self {
		match std::fs::metadata(path) {
			Ok(meta) if meta.is_dir() => Self::Dir,
			Ok(_) => Self::File,
			Err(_) => Self::Missing,
		}
	}
}

/// Past this many remembered answers for a host, all of its are forgotten.
const KEEP: usize = 256;

/// Whether paths exist: the answers so far and the lines to the worker and
/// the other machines' hubs.
#[derive(Default)]
pub struct Exists {
	/// Answers, by host and resolved path.
	known:   HashMap<HostId, HashMap<PathBuf, Kind>>,
	/// Paths asked and not answered yet, by host.
	asked:   HashMap<HostId, HashSet<PathBuf>>,
	/// Questions to other machines' hubs in flight, by file service ticket.
	tickets: HashMap<u64, (HostId, PathBuf)>,
	/// Questions to the worker, once it runs.
	#[cfg(native)]
	tx:      Option<Sender<PathBuf>>,
	/// Its answers.
	#[cfg(native)]
	rx:      Option<Receiver<(PathBuf, Kind)>>,
}

impl Exists {
	/// Starts the worker (once); `wake` wakes the window when answers
	/// arrive.
	#[cfg(native)]
	pub fn start(&mut self, wake: Wake) {
		if self.tx.is_some() {
			return;
		}
		let (tx, asks) = flume::unbounded();
		let (answers, rx) = flume::unbounded();
		let spawned = stencil_thread::Builder::new("tern-links", stencil_thread::Qos::User)
			.spawn(move || work(&asks, &answers, &wake));
		match spawned {
			Ok(_) => {
				self.tx = Some(tx);
				self.rx = Some(rx);
			},
			Err(error) => tracing::error!(error = %error, "cannot start path link worker"),
		}
	}

	/// Whether the worker runs.
	#[cfg(native)]
	pub const fn started(&self) -> bool {
		self.tx.is_some()
	}

	/// What `path` on `host` is, when known.
	pub fn get(&self, host: HostId, path: &Path) -> Option<Kind> {
		self.known.get(&host)?.get(path).copied()
	}

	/// Asks about `path` on `host` unless it is known or asked already: of
	/// the worker on this machine, else through `stat` (which sends the
	/// question to the host's hub and returns its ticket for
	/// [`Exists::answer`]).
	pub fn ask(&mut self, host: HostId, path: &Path, stat: impl FnOnce(&Path) -> u64) {
		if self.get(host, path).is_some()
			|| self
				.asked
				.get(&host)
				.is_some_and(|asked| asked.contains(path))
		{
			return;
		}
		if hosts::on_this_machine(host) {
			#[cfg(native)]
			if let Some(tx) = &self.tx
				&& tx.send(path.to_path_buf()).is_ok()
			{
				self
					.asked
					.entry(host)
					.or_default()
					.insert(path.to_path_buf());
			}
			return;
		}
		let ticket = stat(path);
		self.tickets.insert(ticket, (host, path.to_path_buf()));
		self
			.asked
			.entry(host)
			.or_default()
			.insert(path.to_path_buf());
	}

	/// Another machine's hub answered `ticket`; false when the question
	/// was not this one's.
	pub fn answer(&mut self, ticket: u64, kind: Kind) -> bool {
		let Some((host, path)) = self.tickets.remove(&ticket) else {
			return false;
		};
		self.learn(host, path, kind);
		true
	}

	/// Records that `path` on `host` is `kind`.
	fn learn(&mut self, host: HostId, path: PathBuf, kind: Kind) {
		if let Some(asked) = self.asked.get_mut(&host) {
			asked.remove(&path);
		}
		let known = self.known.entry(host).or_default();
		if known.len() >= KEEP {
			known.clear();
		}
		known.insert(path, kind);
	}

	/// Forgets the answers (a new hover asks afresh; questions in flight
	/// still land).
	pub fn forget(&mut self) {
		self.known.clear();
	}

	/// Forgets which paths were missing, to ask about them again; those found
	/// stay known.
	pub fn forget_missing(&mut self) {
		for known in self.known.values_mut() {
			known.retain(|_, kind| *kind != Kind::Missing);
		}
	}

	/// Takes the worker's answers; true when any arrived.
	#[cfg(native)]
	pub fn poll(&mut self) -> bool {
		let mut any = false;
		while let Some(Ok((path, kind))) = self.rx.as_ref().map(Receiver::try_recv) {
			self.learn(hosts::LOCAL, path, kind);
			any = true;
		}
		any
	}

	/// Takes the worker's answers: a browser tab has none.
	#[cfg(wasm)]
	pub const fn poll(&mut self) -> bool {
		false
	}
}

/// The worker: answers each path asked, a batch at a time, waking the
/// window after each batch; stops when the view goes.
#[cfg(native)]
fn work(asks: &Receiver<PathBuf>, answers: &Sender<(PathBuf, Kind)>, wake: &Wake) {
	while let Ok(first) = asks.recv() {
		let mut batch = vec![first];
		while let Ok(path) = asks.try_recv() {
			batch.push(path);
		}
		let _span = tracing::trace_span!("path_link_batch", count = batch.len()).entered();
		for path in batch {
			let kind = Kind::of(&path);
			if answers.send((path, kind)).is_err() {
				return;
			}
		}
		wake.wake();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn paths_resolve_against_the_directory_and_home() {
		let (cwd, home) = (Path::new("/w/proj"), Path::new("/home/me"));
		let mut out = PathBuf::from("stale");
		resolve(&mut out, "src/../lib/./a.rs", cwd, home);
		assert_eq!(out, Path::new("/w/proj/lib/a.rs"));
		resolve(&mut out, "~/notes.txt", cwd, home);
		assert_eq!(out, Path::new("/home/me/notes.txt"));
		resolve(&mut out, "~", cwd, home);
		assert_eq!(out, Path::new("/home/me"));
		resolve(&mut out, "/etc/hosts", cwd, home);
		assert_eq!(out, Path::new("/etc/hosts"));
		resolve(&mut out, "../../../x", cwd, home);
		assert_eq!(out, Path::new("/x"));
		// Another machine's home stays `~`: its hub expands it, so a `..`
		// above it stays too.
		let remote = Path::new("~");
		resolve(&mut out, "~/x.rs", cwd, remote);
		assert_eq!(out, Path::new("~/x.rs"));
		resolve(&mut out, "~/../file", cwd, remote);
		assert_eq!(out, Path::new("~/../file"));
		resolve(&mut out, "~/a/../../file", cwd, remote);
		assert_eq!(out, Path::new("~/../file"));
		resolve(&mut out, "../../x", Path::new("~/proj"), remote);
		assert_eq!(out, Path::new("~/../x"));
		// This machine's home is a real directory.
		resolve(&mut out, "~/../file", cwd, home);
		assert_eq!(out, Path::new("/home/file"));
	}

	#[test]
	fn remote_paths_keep_the_hosts_spelling_before_serialization() {
		let cwd = Path::new("/home/me/project");
		let home = Path::new("~");
		let mut out = PathBuf::new();
		for (written, expected) in [
			("/etc/hosts", "/etc/hosts"),
			("src/../lib/main.rs", "/home/me/project/lib/main.rs"),
			("~/src/../../file", "~/../file"),
			("../../../..", "/"),
		] {
			resolve_in(&mut out, 7, written, cwd, home);
			assert_eq!(out.as_os_str(), expected);
		}
		let file = join(cwd, Path::new("src/main.rs"));
		assert_eq!(file.as_os_str(), "/home/me/project/src/main.rs");
		assert_eq!(with_file_name(&file, "lib.rs").as_os_str(), "/home/me/project/src/lib.rs");
		assert_eq!(join(home, Path::new("src")).as_os_str(), "~/src");
		assert_eq!(join(cwd, Path::new("/tmp/a")).as_os_str(), "/tmp/a");
		// A POSIX host's names may look like Windows drives.
		assert_eq!(with_file_name(&file, "C:").as_os_str(), "/home/me/project/src/C:");
		for home in ["~", "/home/me"] {
			resolve_in(&mut out, 7, "~/C:/notes.txt", cwd, Path::new(home));
			assert_eq!(out.as_os_str(), format!("{home}/C:/notes.txt").as_str());
		}
		// A Windows host's tree entry, renamed or created beside, stays
		// under its root on any client (the duplicate-name check finds it).
		for root in [r"C:\repo", r"\\box\share"] {
			let root = Path::new(root);
			let entry = stencil_files::proto::join(root, b"src/a");
			let renamed = with_file_name(&entry, "b");
			assert_eq!(stencil_files::proto::rel_of(root, &renamed).as_deref(), Some(&b"src/b"[..]));
			let parent = stencil_files::proto::join(root, b"src");
			let created = join(&parent, Path::new("c"));
			assert_eq!(stencil_files::proto::rel_of(root, &created).as_deref(), Some(&b"src/c"[..]));
		}
	}

	#[test]
	fn windows_paths_resolve_by_windows_rules_on_any_machine() {
		let (cwd, home) = (Path::new(r"C:\proj"), Path::new("/home/me"));
		let mut out = PathBuf::new();
		let mut at = |path: &str, cwd: &Path| {
			resolve(&mut out, path, cwd, home);
			out.clone()
		};
		// A remote Windows host's absolute path is not put under its directory.
		assert_eq!(at(r"C:\proj\file.md", cwd), Path::new(r"C:\proj\file.md"));
		assert_eq!(at("D:/x/y.md", cwd), Path::new(r"D:\x\y.md"));
		// omp's form of a drive path.
		assert_eq!(at("/C:/Users/me/a.png", Path::new("/w/proj")), Path::new(r"C:\Users\me\a.png"));
		assert_eq!(at("/c:", cwd), Path::new(r"c:\"));
		// Relative paths join and fold at either separator, not above a root.
		assert_eq!(at(r"src\..\lib/./a.rs", cwd), Path::new(r"C:\proj\lib\a.rs"));
		assert_eq!(at("../../x", cwd), Path::new(r"C:\x"));
		assert_eq!(at("..", Path::new(r"C:\")), Path::new(r"C:\"));
		assert_eq!(at(r"\\server\share\a\..\..\b", cwd), Path::new(r"\\server\share\b"));
		assert_eq!(at("x", Path::new(r"\\server\share")), Path::new(r"\\server\share\x"));
		// A rooted path with no drive is on the directory's.
		assert_eq!(at(r"\x\y", Path::new(r"D:\proj")), Path::new(r"D:\x\y"));
		#[cfg(windows)]
		assert_eq!(at("/x/y", Path::new(r"D:\proj")).as_os_str(), r"D:\x\y");
		// `~` is still the home directory.
		assert_eq!(at("~/notes.txt", cwd), Path::new("/home/me/notes.txt"));
	}

	#[test]
	fn a_folder_s_parent_follows_its_hosts_rules_on_any_machine() {
		for (path, expected) in [
			("/home/me/project", Some("/home/me")),
			("/home/me/C:", Some("/home/me")),
			("/", None),
			(r"C:\Users\me", Some(r"C:\Users")),
			(r"C:\Users", Some(r"C:\")),
			(r"C:\", None),
			(r"\\box\share", None),
			(r"\\?\UNC\box\share\src", Some(r"\\?\UNC\box\share\")),
			(r"\\?\UNC\box\share", None),
		] {
			assert_eq!(parent(Path::new(path)), expected.map(Path::new), "{path}");
		}
	}

	#[test]
	fn windows_paths_split_into_folder_and_name_on_any_machine() {
		// A file a remote Windows host's hub names, seen from a Mac.
		assert_eq!(windows_split(r"E:\imrik\src\main.rs"), Some((r"E:\imrik\src", "main.rs")));
		assert_eq!(windows_split("E:/imrik/"), Some(("E:/", "imrik")));
		assert_eq!(windows_split(r"C:\y.rs"), Some((r"C:\", "y.rs")));
		assert_eq!(windows_split("/C:/Users/me/a.png"), Some(("C:/Users/me", "a.png")));
		assert_eq!(windows_split(r"\\server\share\x\y"), Some((r"\\server\share\x", "y")));
		assert_eq!(windows_split(r"\\server\share\y"), Some((r"\\server\share\", "y")));
		// A root has no folder above it; other paths are not Windows'.
		assert_eq!(windows_split(r"C:\"), None);
		assert_eq!(windows_split(r"\\server\share"), None);
		assert_eq!(windows_split("/home/me/a.rs"), None);
		assert_eq!(windows_split(r"\x\y"), None);
	}

	#[test]
	fn below_compares_windows_paths_by_windows_rules_on_any_machine() {
		let at = |path: &'static str, dir: &str| below(Path::new(path), Path::new(dir));
		// A Windows host's shell and its git spell one checkout two ways.
		assert_eq!(at(r"C:\Users\me\repo\src", "C:/Users/me/repo"), Some(Path::new("src")));
		assert_eq!(at(r"c:\users\ME\Repo", "C:/Users/me/repo"), Some(Path::new("")));
		assert_eq!(at("/C:/Users/me/repo/a/b", r"C:\Users\me\repo\"), Some(Path::new("a/b")));
		assert_eq!(at(r"C:\x", r"C:\"), Some(Path::new("x")));
		assert_eq!(at(r"\\Server\share\x\y", r"\\server\share\x"), Some(Path::new("y")));
		// A sibling sharing the name's start, another drive, a POSIX path.
		assert_eq!(at(r"C:\Users\me\repo2", "C:/Users/me/repo"), None);
		assert_eq!(at(r"D:\Users\me\repo", "C:/Users/me/repo"), None);
		assert_eq!(at("/home/me/repo", "C:/Users/me/repo"), None);
		// POSIX paths keep their own rules.
		assert_eq!(at("/home/me/repo/src", "/home/me/repo"), Some(Path::new("src")));
		assert_eq!(at("/home/me/Repo", "/home/me/repo"), None);
	}

	#[test]
	fn below_takes_a_wsl_programs_linux_path_for_the_share_windows_reaches_it_by() {
		let at = |path: &'static str, dir: &str| below(Path::new(path), Path::new(dir));
		let repo = r"\\wsl.localhost\Ubuntu\home\me\repo";
		// omp in WSL works in /home/me/repo; its Windows host's hub opened
		// the file it linked by the share's name.
		assert_eq!(
			at(r"\\wsl.localhost\Ubuntu\home\me\repo\src\a.rs", "/home/me/repo"),
			Some(Path::new(r"src\a.rs"))
		);
		// The pane works in the checkout its host's git found.
		assert_eq!(at("/home/me/repo/src/a.rs", repo), Some(Path::new("src/a.rs")));
		assert_eq!(at("/home/me/repo/", repo), Some(Path::new("")));
		// The share by either of its names.
		assert_eq!(
			at(r"\\wsl$\Ubuntu\home\me\repo\a", r"\\wsl.localhost\ubuntu\home\me\repo"),
			Some(Path::new("a"))
		);
		assert_eq!(at("/home/me/repo/a", r"\\WSL$\Ubuntu\home\me\repo"), Some(Path::new("a")));
		// A drive WSL mounts.
		assert_eq!(at(r"C:\work\repo\a.rs", "/mnt/c/work/repo"), Some(Path::new("a.rs")));
		assert_eq!(at("/mnt/c/work/repo/a.rs", r"C:\work\repo"), Some(Path::new("a.rs")));
		// Another distribution, a sibling, a server's share, a drive.
		assert_eq!(at(r"\\wsl.localhost\Debian\home\me\repo\a", repo), None);
		assert_eq!(at("/home/me/repo2", repo), None);
		assert_eq!(at(r"\\server\share\home\me\repo\a", "/home/me/repo"), None);
		assert_eq!(at(r"C:\home\me\repo\a", "/home/me/repo"), None);
	}

	#[test]
	fn wsl_paths_name_the_distributions_files_and_its_drive_mounts() {
		let win = |path: &str| linux_native(path, Some("Ubuntu"));
		assert_eq!(win("/home/me/x.rs").as_deref(), Some(r"\\wsl.localhost\Ubuntu\home\me\x.rs"));
		// A WSL shell's directory as a Windows client reads its OSC 7.
		assert_eq!(win(r"\home\me\proj").as_deref(), Some(r"\\wsl.localhost\Ubuntu\home\me\proj"));
		assert_eq!(win("/").as_deref(), Some(r"\\wsl.localhost\Ubuntu"));
		assert_eq!(win("/mnt/c/Users/me/a b.md").as_deref(), Some(r"C:\Users\me\a b.md"));
		assert_eq!(win("/mnt/d").as_deref(), Some(r"D:\"));
		assert_eq!(win("/c/Users/me").as_deref(), Some(r"C:\Users\me"));
		assert_eq!(win("/mnt/data/x").as_deref(), Some(r"\\wsl.localhost\Ubuntu\mnt\data\x"));
		// Windows paths and relative ones are not Linux paths.
		for path in [
			r"C:\Users\me",
			"C:/x",
			"/C:/Users/me/a.png",
			"/d:",
			r"\\server\share\x",
			"//server/share",
			"src/a.rs",
			"~/x",
			"",
		] {
			assert_eq!(win(path), None, "{path}");
		}
		// Without WSL only the drives are reached.
		assert_eq!(linux_native("/home/me/x.rs", None), None);
		assert_eq!(linux_native("/mnt/c/x", None).as_deref(), Some(r"C:\x"));
	}

	#[test]
	fn a_wsl_programs_files_resolve_from_its_linux_directory() {
		let at = |path: &str, cwd: &str| wsl_in(path, cwd, true, Some("Ubuntu"));
		// omp in WSL names an image it wrote by its Linux path.
		assert_eq!(
			at("/home/me/.omp/img/a.png", r"C:\Users\me").as_deref(),
			Some(r"\\wsl.localhost\Ubuntu\home\me\.omp\img\a.png")
		);
		assert_eq!(
			at("/tmp/a.png", "/home/me").as_deref(),
			Some(r"\\wsl.localhost\Ubuntu\tmp\a.png")
		);
		// Relative to a WSL shell's directory, folded.
		assert_eq!(
			at("out/../shot.png", "/home/me/proj").as_deref(),
			Some(r"\\wsl.localhost\Ubuntu\home\me\proj\shot.png")
		);
		assert_eq!(at("a.png", "/mnt/c/work").as_deref(), Some(r"C:\work\a.png"));
		assert_eq!(at("../../../x", "/home/me").as_deref(), Some(r"\\wsl.localhost\Ubuntu\x"));
		// Windows paths, and relative paths under a Windows directory, are
		// not WSL's.
		assert_eq!(at(r"C:\Users\me\a.png", "/home/me"), None);
		assert_eq!(at("/C:/Users/me/a.png", "/home/me"), None);
		assert_eq!(at(r"\\server\share\a.png", "/home/me"), None);
		assert_eq!(at("a.png", r"C:\Users\me"), None);
		assert_eq!(at("~/a.png", "/home/me"), None);
		assert_eq!(at("", "/home/me"), None);
		// Without WSL only the drives are reached.
		assert_eq!(wsl_in("a.png", "/home/me", true, None), None);
		assert_eq!(wsl_in("a.png", "/mnt/c/w", true, None).as_deref(), Some(r"C:\w\a.png"));
	}

	#[test]
	fn a_wsl_panes_paths_are_in_the_distribution_its_directory_names() {
		// A WSL shell reports its directory in its distribution's share; what
		// the pane's programs write is in that one, not the default.
		let debian = r"\\wsl.localhost\Debian\home\me\proj";
		let here = |path: &str, dir: &str| wsl_in(path, dir, true, Some("Ubuntu"));
		assert_eq!(
			here("/home/me/proj/hello-world.md", debian).as_deref(),
			Some(r"\\wsl.localhost\Debian\home\me\proj\hello-world.md")
		);
		assert_eq!(here("/mnt/c/Users/me/a.md", debian).as_deref(), Some(r"C:\Users\me\a.md"));
		assert_eq!(
			here("/tmp/a", r"\\WSL$\Arch Linux").as_deref(),
			Some(r"\\wsl.localhost\Arch Linux\tmp\a")
		);
		// A Mac reads a remote WSL shell's directory with `/`, and a pane on a
		// remote host is WSL's only when its directory is a share.
		let remote = |path: &str, dir: &str| wsl_in(path, dir, false, None);
		assert_eq!(
			remote("/home/me/x.rs", "//wsl.localhost/Debian/home/me").as_deref(),
			Some(r"\\wsl.localhost\Debian\home\me\x.rs")
		);
		assert_eq!(remote("/home/me/x.rs", "/home/me"), None);
		assert_eq!(remote("/mnt/c/x", "/home/me"), None);
		assert_eq!(remote("/home/me/x.rs", r"\\server\share\me"), None);
		assert_eq!(remote("/home/me/x.rs", r"C:\Users\me"), None);
		// Paths Windows names, `~` and relative paths under the share stay
		// for `resolve`.
		for path in [r"C:\x", "/C:/x", r"\\wsl.localhost\Ubuntu\x", "~/x", "src/a.rs"] {
			assert_eq!(here(path, debian), None, "{path}");
			assert_eq!(remote(path, debian), None, "{path}");
		}
		// A share that is not WSL's is no distribution's.
		assert_eq!(wsl_distro(r"\\wsl.localhost\Debian\home"), Some("Debian"));
		assert_eq!(wsl_distro(r"\\wsl.localhost"), None);
		assert_eq!(wsl_distro(r"\\wsl.localhost\"), None);
		assert_eq!(wsl_distro(r"\\nas\Debian"), None);
		assert_eq!(wsl_distro("/wsl.localhost/Debian"), None);
	}

	#[test]
	fn a_remote_wsl_panes_links_resolve_in_its_distribution() {
		// A Mac showing a Windows host's WSL pane: omp's absolute path is the
		// pane's distribution's.
		let (dir, home) = (Path::new("//wsl.localhost/Debian/home/me"), Path::new("~"));
		let mut out = PathBuf::new();
		let remote = 7;
		resolve_in(&mut out, remote, "/home/me/a/../hello-world.md", dir, home);
		assert_eq!(out, Path::new(r"\\wsl.localhost\Debian\home\me\hello-world.md"));
		// A Linux host's pane keeps its paths.
		resolve_in(&mut out, remote, "/home/me/x.md", Path::new("/home/me"), home);
		assert_eq!(out, Path::new("/home/me/x.md"));
	}

	#[test]
	fn another_machines_paths_are_asked_of_its_hub_once() {
		let mut exists = Exists::default();
		let (host, path) = (3, Path::new("~/src/a.rs"));
		let mut sent = Vec::new();
		exists.ask(host, path, |p| {
			sent.push(p.to_path_buf());
			7
		});
		// Asked again before the answer: no second question.
		exists.ask(host, path, |_| unreachable!("asked twice"));
		assert_eq!(sent, [path.to_path_buf()]);
		assert_eq!(exists.get(host, path), None);
		assert!(!exists.answer(8, Kind::File), "another request's answer");
		assert!(exists.answer(7, Kind::File));
		assert_eq!(exists.get(host, path), Some(Kind::File));
		// The same path on this machine is another question.
		assert_eq!(exists.get(hosts::LOCAL, path), None);
	}

	#[test]
	fn a_question_the_link_dropped_is_asked_again_on_the_next_hover() {
		let mut exists = Exists::default();
		let (host, path) = (3, Path::new("~/src/a.rs"));
		exists.ask(host, path, |_| 7);
		// The link dropped: the file service failed the ticket, which
		// answers nothing readable.
		assert!(exists.answer(7, Kind::Missing));
		exists.forget();
		let mut asked = false;
		exists.ask(host, path, |_| {
			asked = true;
			8
		});
		assert!(asked, "a fresh hover asks again");
	}

	#[test]
	fn only_missing_paths_are_asked_again_without_a_fresh_hover() {
		let mut exists = Exists::default();
		let (host, found, missing) = (3, Path::new("~/src/a.rs"), Path::new("~/src/b.rs"));
		exists.ask(host, found, |_| 7);
		exists.ask(host, missing, |_| 8);
		assert!(exists.answer(7, Kind::File) && exists.answer(8, Kind::Missing));
		exists.forget_missing();
		exists.ask(host, found, |_| unreachable!("its answer is known"));
		assert_eq!(exists.get(host, found), Some(Kind::File));
		let mut asked = false;
		exists.ask(host, missing, |_| {
			asked = true;
			9
		});
		assert!(asked, "it may have been written since");
	}

	#[test]
	fn link_targets_without_a_scheme_are_paths() {
		let (cwd, home) = (Path::new("/w/proj"), Path::new("/home/me"));
		let at = |target: &str| {
			let (path, line, col) = linked(target)?;
			let mut out = PathBuf::new();
			resolve(&mut out, &path, cwd, home);
			Some((out, line, col))
		};
		assert_eq!(at("./a.md"), Some(("/w/proj/a.md".into(), None, None)));
		assert_eq!(at("../b.md#L3"), Some(("/w/b.md".into(), Some(3.into()), None)));
		assert_eq!(at("docs/x.md:12"), Some(("/w/proj/docs/x.md".into(), Some(12.into()), None)));
		assert_eq!(at("my%20docs/x.md"), Some(("/w/proj/my docs/x.md".into(), None, None)));
		assert_eq!(at("~/x"), Some(("/home/me/x".into(), None, None)));
		assert_eq!(at("/etc/hosts"), Some(("/etc/hosts".into(), None, None)));
		// Ranges name their lines, in either form.
		let range = Some(LineRange::new(10, 20));
		assert_eq!(at("src/a.rs:10-20"), Some(("/w/proj/src/a.rs".into(), range, None)));
		assert_eq!(at("src/a.rs#L10-L20"), Some(("/w/proj/src/a.rs".into(), range, None)));
		assert_eq!(at("a.rs#L7C3"), Some(("/w/proj/a.rs".into(), Some(7.into()), Some(3))));
		// A bare file name with a position is no `notes.md:` URL scheme.
		assert_eq!(at("notes.md:3"), Some(("/w/proj/notes.md".into(), Some(3.into()), None)));
		assert_eq!(at("a.rs:10-20"), Some(("/w/proj/a.rs".into(), range, None)));
		assert_eq!(at("a.rs:10:5"), Some(("/w/proj/a.rs".into(), Some(10.into()), Some(5))));
		// Parentheses and an encoded `#` stay in the path.
		assert_eq!(
			at("app/(auth)/a%23b.tsx#L4"),
			Some(("/w/proj/app/(auth)/a#b.tsx".into(), Some(4.into()), None))
		);
		// A drive letter is a path (`C:/x` is not a URL scheme).
		assert_eq!(linked("C:/x/y.md"), Some(("C:/x/y.md".into(), None, None)));
		assert_eq!(linked("C:\\x\\y.md"), Some(("C:\\x\\y.md".into(), None, None)));
		// URLs and in-document anchors are not.
		for url in ["https://stencil.so/a", "mailto:a@b.c", "file:///a.md", "#heading", ""] {
			assert_eq!(linked(url), None, "{url}");
		}
	}

	#[test]
	fn wsl_share_splits_distribution_and_linux_path() {
		assert_eq!(
			wsl_share(Path::new(r"\\wsl.localhost\Ubuntu\home\me\repo")),
			Some(("Ubuntu", String::from("/home/me/repo")))
		);
		assert_eq!(
			wsl_share(Path::new(r"\\wsl$\Debian\srv\app\")),
			Some(("Debian", String::from("/srv/app")))
		);
		assert_eq!(
			wsl_share(Path::new(r"\\wsl.localhost\Ubuntu")),
			Some(("Ubuntu", String::from("/")))
		);
		assert_eq!(
			wsl_share(Path::new("//wsl.localhost/Ubuntu/home/me")),
			Some(("Ubuntu", String::from("/home/me")))
		);
		assert_eq!(wsl_share(Path::new(r"C:\Users\me")), None);
		assert_eq!(wsl_share(Path::new(r"\\fileserver\share\dir")), None);
	}
}
