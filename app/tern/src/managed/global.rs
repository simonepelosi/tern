//! Where the user's own shells find Tern's omp, and which omp they run.
//!
//! macOS and Linux: `omp` → `<root>/bin/omp` is linked as Tern links its own
//! command line ([`firstrun::link_dirs`]): in the first of
//! [`firstrun::bin_dirs`] on the login shell's `PATH` that takes the link,
//! preferring one that comes before any other `omp` on it. Nothing is
//! replaced (a file, or a link Tern didn't make, dead or alive), nothing
//! runs as root, and a shared folder this user can't write takes nothing.
//!
//! Windows: `<root>\bin` goes first on the user's `Path`
//! (`HKCU\Environment`, running programs told of the change), never the
//! machine's.
//!
//! A fresh machine's login `PATH` may lack `~/.local/bin` only because it
//! doesn't exist yet (Debian's and Ubuntu's `~/.profile` add it only if it
//! does): when no folder on the `PATH` takes the link, Tern creates it,
//! asks the login shell for its `PATH` again ([`login_path`] keeps that
//! answer) and links there once it is on it.
//!
//! Either way, the first other omp the user's shells find ([`Other`]) is
//! reported with how it was installed when that shows in its path
//! ([`Origin`]), and whether it still comes before Tern's.

#[cfg(test)]
use std::cell::RefCell;
#[cfg(any(windows, test))]
use std::io;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::{Root, State, Tool};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::firstrun;

/// How an omp was installed, as its path tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
	/// Homebrew (`/opt/homebrew`, a `Cellar`, Linuxbrew).
	Homebrew,
	/// mise's installs or shims.
	Mise,
	/// A global npm (or pnpm) package.
	Npm,
	/// A global bun package (`~/.bun`).
	Bun,
	/// A Nix (or Guix) store or profile.
	NixStore,
	/// omp's own installer (`~/.omp`, `%LOCALAPPDATA%\omp`).
	Installer,
	/// A source checkout (a development install: [`checkout`]).
	Checkout,
	/// Anything else.
	Other,
}

impl Origin {
	/// How `path` (as found on a `PATH`), an install of `tool`, was
	/// installed, by itself and by where it leads (`real`, the path with
	/// links resolved); `home` is the user's.
	pub fn classify(tool: &Tool, path: &Path, real: &Path, home: &Path) -> Self {
		let text = |p: &Path| p.to_string_lossy().replace('\\', "/");
		let (path_text, real_text) = (text(path), text(real));
		let either = |part: &str| path_text.contains(part) || real_text.contains(part);
		let under = |dir: &Path| path.starts_with(dir) || real.starts_with(dir);
		if either("/nix/store/")
			|| either("/gnu/store/")
			|| either("/.nix-profile/")
			|| either("/nix/profiles/")
			|| either("/nix/var/nix/")
		{
			Self::NixStore
		} else if either("/Cellar/") || either("/homebrew/") || either("/.linuxbrew/") {
			Self::Homebrew
		} else if either("/mise/") {
			Self::Mise
		} else if either("/.bun/") {
			Self::Bun
		} else if either("/node_modules/")
			|| either("/npm/")
			|| either("/.npm-global/")
			|| either("/pnpm/")
		{
			Self::Npm
		} else if tool.command().is_some_and(|command| command.installer)
			&& (under(&home.join(format!(".{}", tool.name)))
				|| either(&format!("/AppData/Local/{}/", tool.name)))
		{
			Self::Installer
		} else {
			Self::Other
		}
	}

	/// How to name it.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Homebrew => "Homebrew",
			Self::Mise => "mise",
			Self::Npm => "npm global",
			Self::Bun => "bun global",
			Self::NixStore => "Nix store",
			Self::Installer => "~/.omp",
			Self::Checkout => "a source checkout",
			Self::Other => "another install",
		}
	}
}

/// The package manager whose own folders hold `real` (a program's path,
/// links resolved): a Nix or Guix store, Homebrew's `Cellar`, mise's
/// installs or a `node_modules`. Stricter than [`Origin::classify`], which
/// also goes by the folders package managers link programs into. Tern's
/// updater leaves such a copy of Tern alone ([`crate::update::Install`]).
pub fn packager(real: &Path) -> Option<Origin> {
	let text = real.to_string_lossy().replace('\\', "/");
	if text.starts_with("/nix/store/") || text.starts_with("/gnu/store/") {
		Some(Origin::NixStore)
	} else if text.contains("/Cellar/") {
		Some(Origin::Homebrew)
	} else if text.contains("/mise/installs/") {
		Some(Origin::Mise)
	} else if real
		.components()
		.any(|part| part.as_os_str() == "node_modules")
	{
		Some(Origin::Npm)
	} else {
		None
	}
}

/// The source checkout `real` (an omp's path, links resolved) runs from: the
/// nearest folder above it holding `.git` (a folder, or a worktree's file),
/// below `home` (a dotfiles repository in the home folder holds every
/// binary under it, and isn't omp's). `None` for anything a package manager
/// put there ([`packager`]), whatever repository holds it.
pub fn checkout(real: &Path, home: &Path) -> Option<PathBuf> {
	if packager(real).is_some() {
		return None;
	}
	real
		.ancestors()
		.skip(1)
		.take_while(|dir| !home.starts_with(dir))
		.find(|dir| dir.join(".git").symlink_metadata().is_ok())
		.map(Path::to_path_buf)
}

/// An omp the user's shells find that isn't Tern's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Other {
	/// The command, as found on the `PATH`.
	pub path:     PathBuf,
	/// How it was installed.
	pub origin:   Origin,
	/// It comes before Tern's (or Tern's isn't on the `PATH`): `omp` runs it.
	pub ahead:    bool,
	/// The source checkout it runs from ([`Origin::Checkout`]).
	pub checkout: Option<PathBuf>,
}

impl Other {
	/// The omp at `path` (`home` the user's), unless its links lead into
	/// `root`: Tern's under another name.
	fn found(path: PathBuf, root: &Root, home: &Path, ahead: bool) -> Option<Self> {
		let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
		let tern = std::fs::canonicalize(root.dir()).unwrap_or_else(|_| root.dir().to_path_buf());
		if real.starts_with(&tern) {
			return None;
		}
		let checkout = checkout(&real, home);
		let origin = if checkout.is_some() {
			Origin::Checkout
		} else {
			Origin::classify(root.tool, &path, &real, home)
		};
		Some(Self { path, origin, ahead, checkout })
	}

	/// The source checkout `omp` runs from in the user's shells, when it
	/// runs one: a development install, which Tern leaves alone (no
	/// suggestions, no notices about omp).
	pub fn dev(&self) -> Option<&Path> {
		self.checkout.as_deref().filter(|_| self.ahead)
	}
}

/// What [`link`] leaves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Linked {
	/// Where the user's shells find Tern's omp: the link (macOS, Linux), or
	/// `bin` on the user's `Path` (Windows).
	pub(super) link:       Option<PathBuf>,
	/// Tern put `bin` on the user's `Path` (Windows), so stopping takes it
	/// off.
	pub(super) path_entry: bool,
	/// The first other omp the user's shells find.
	pub(super) other:      Option<Other>,
}

// ------------------------------------------------------------- macOS, Linux

/// The login shell's `PATH` asked again after [`link_in`] created
/// `~/.local/bin`: once per process.
#[cfg(any(target_os = "macos", target_os = "linux"))]
static ASKED_AGAIN: OnceLock<Option<String>> = OnceLock::new();

/// The login shell's `PATH`: as asked again ([`ASKED_AGAIN`]) once it was,
/// else as first answered ([`stencil_login::env::shell_path`]); `None` while
/// the login shell doesn't answer.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn login_path() -> Option<&'static str> {
	ASKED_AGAIN
		.get()
		.and_then(Option::as_deref)
		.or_else(stencil_login::env::shell_path)
}

/// Asks the login shell for its `PATH` again, the first time only
/// ([`ASKED_AGAIN`]).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn ask_again() -> Option<String> {
	let mut first = false;
	let path = ASKED_AGAIN.get_or_init(|| {
		first = true;
		stencil_login::env::fresh_shell_path()
	});
	path.clone().filter(|_| first)
}

/// The first other omp on the login shell's `PATH`; `None` too while the
/// login shell doesn't answer.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn survey(root: &Root) -> Option<Other> {
	let home = stencil_os::user::home()?;
	let path = login_path()?;
	survey_in(root, &home, path)
}

/// Whether the login shell's `PATH` has any `omp` (Tern's, a development
/// checkout's, any other); `None` while the login shell doesn't answer.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn on_path(root: &Root) -> Option<bool> {
	login_path().map(|path| any_on(path, root.tool.exe))
}

/// Whether `path` (a `PATH`) has an `exe` file or live link.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn any_on(path: &str, exe: &str) -> bool {
	std::env::split_paths(path)
		.filter(|dir| dir.is_absolute())
		.any(|dir| dir.join(exe).is_file())
}

/// [`survey`] of `path`, `home` the user's.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn survey_in(root: &Root, home: &Path, path: &str) -> Option<Other> {
	let dirs = firstrun::bin_dirs(home);
	let placement = firstrun::link_dirs(path, &dirs, root.tool.exe, root.current(), false);
	let ahead = placement.linked.as_ref().is_none_or(|(_, first)| !first);
	placement
		.other
		.and_then(|other| Other::found(other, root, home, ahead))
}

/// Links `omp` → `<root>/bin/omp` for the login shell's `PATH` ([`link_in`]);
/// while the login shell doesn't answer, what `state` says Tern made stays.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn link(root: &Root, state: &State) -> Linked {
	let (Some(home), Some(path)) = (stencil_os::user::home(), login_path()) else {
		let exe = root.current();
		let link = state
			.link
			.clone()
			.filter(|at| firstrun::link_action(at, exe, false) == firstrun::Link::Linked);
		return Linked { link, ..Linked::default() };
	};
	link_in(root, &home, path, state.link.as_deref(), &ask_again)
}

/// Links `omp` → `<root>/bin/omp` for `path` ([`place`]). When no folder on
/// it takes the link and `~/.local/bin` doesn't exist, or holds the link
/// Tern made (`made`) though `path` lacks it (asked before it was created),
/// creates it and asks the login shell for its `PATH` again (`again`;
/// `None`: no new answer), linking there when it is on that one. The folder
/// stays either way.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn link_in(
	root: &Root,
	home: &Path,
	path: &str,
	made: Option<&Path>,
	again: &dyn Fn() -> Option<String>,
) -> Linked {
	let linked = place(root, home, path, made);
	let local = home.join(".local/bin");
	let on = |path: &str| std::env::split_paths(path).any(|dir| dir == local);
	let missing = local.symlink_metadata().is_err();
	if linked.link.is_some()
		|| on(path)
		|| !(missing || made == Some(local.join(root.tool.exe).as_path()))
	{
		return linked;
	}
	if missing {
		match std::fs::create_dir_all(&local) {
			Ok(()) => tracing::info!(
				path = %local.display(),
				tool = root.tool.name,
				"folder for the link created"
			),
			Err(error) => {
				tracing::debug!(
					path = %local.display(),
					error = %error,
					tool = root.tool.name,
					"cannot create a folder for the link"
				);
				return linked;
			},
		}
	}
	match again() {
		Some(path) if on(&path) => place(root, home, &path, made),
		_ => linked,
	}
}

/// Links `omp` → `<root>/bin/omp` in the first folder [`firstrun::link_dirs`]
/// offers on `path` that takes it, one before the other omp first; nothing
/// when Tern's link runs already, or when one is on `path` and no folder
/// before the other omp takes a new one. Tern's earlier link (`made`) behind a
/// new one goes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn place(root: &Root, home: &Path, path: &str, made: Option<&Path>) -> Linked {
	let exe = root.current();
	let dirs = firstrun::bin_dirs(home);
	let placement = firstrun::link_dirs(path, &dirs, root.tool.exe, exe, false);
	let mut link = match &placement.linked {
		Some((dir, true)) => Some(dir.join(root.tool.exe)),
		_ => None,
	};
	if link.is_none() {
		for (n, dir) in placement.dirs.iter().enumerate() {
			// Behind the other omp, the link there already does as well.
			if n >= placement.before && placement.linked.is_some() {
				break;
			}
			let at = dir.join(root.tool.exe);
			match firstrun::link(exe, &at, false) {
				Ok(true) => {
					tracing::info!(path = %at.display(), tool = root.tool.name, "tool linked");
					link = Some(at);
					break;
				},
				Ok(false) => {},
				Err(error) => {
					tracing::debug!(
						path = %at.display(),
						error = %error,
						tool = root.tool.name,
						"cannot link tool"
					);
				},
			}
		}
	}
	if let (Some(new), Some((dir, _))) = (&link, &placement.linked) {
		let old = dir.join(root.tool.exe);
		if old != *new
			&& made == Some(old.as_path())
			&& firstrun::unlink(exe, &old).is_ok_and(|gone| gone)
		{
			tracing::info!(path = %old.display(), tool = root.tool.name, "earlier link removed");
		}
	}
	let after = firstrun::link_dirs(path, &dirs, root.tool.exe, exe, false);
	let ahead = after.linked.as_ref().is_none_or(|(_, first)| !first);
	Linked {
		link:       link.or_else(|| after.linked.map(|(dir, _)| dir.join(root.tool.exe))),
		path_entry: false,
		other:      after
			.other
			.and_then(|other| Other::found(other, root, home, ahead)),
	}
}

/// Removes the links to `<root>/bin/omp` Tern may have made: in
/// [`firstrun::bin_dirs`] and the one `state` names. Anything else stays.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn unlink(root: &Root, state: &State) {
	let exe = root.current();
	let mut spots: Vec<PathBuf> = stencil_os::user::home().map_or_default(|home| {
		firstrun::bin_dirs(&home)
			.into_iter()
			.map(|dir| dir.join(root.tool.exe))
			.collect()
	});
	spots.extend(state.link.clone());
	for at in spots {
		match firstrun::unlink(exe, &at) {
			Ok(true) => tracing::info!(path = %at.display(), tool = root.tool.name, "link removed"),
			Ok(false) => {},
			Err(error) => {
				tracing::warn!(
					path = %at.display(),
					error = %error,
					tool = root.tool.name,
					"cannot remove link"
				);
			},
		}
	}
}

// ------------------------------------------------------------------ Windows

/// The user's `Path` as Tern edits it: the registry on Windows, a stand-in
/// in tests.
#[cfg(any(windows, test))]
trait UserPath {
	/// The value, unexpanded; `None` when the user has none.
	///
	/// # Errors
	/// It can't be read.
	fn read(&self) -> io::Result<Option<String>>;

	/// Replaces the value and tells running programs.
	///
	/// # Errors
	/// It can't be written.
	fn write(&self, path: &str) -> io::Result<()>;
}

/// Whether `entry` of a `Path` names `dir`: case, quotes and a trailing
/// separator aside.
#[cfg(any(windows, test))]
fn same_entry(entry: &str, dir: &str) -> bool {
	let norm = |s: &str| {
		s.trim()
			.trim_matches('"')
			.replace('/', "\\")
			.trim_end_matches('\\')
			.to_lowercase()
	};
	!entry.trim().is_empty() && norm(entry) == norm(dir)
}

/// Puts `dir` first on the user's `Path` unless it is on it already;
/// whether it did.
///
/// # Errors
/// The value can't be read or written.
#[cfg(any(windows, test))]
fn add_entry(user: &dyn UserPath, dir: &str) -> io::Result<bool> {
	let path = user.read()?.unwrap_or_default();
	if path.split(';').any(|entry| same_entry(entry, dir)) {
		return Ok(false);
	}
	let rest = path.trim_start_matches(';');
	let path = if rest.is_empty() {
		dir.to_owned()
	} else {
		format!("{dir};{rest}")
	};
	user.write(&path)?;
	Ok(true)
}

/// Takes `dir` off the user's `Path`; whether it was there.
///
/// # Errors
/// The value can't be read or written.
#[cfg(any(windows, test))]
fn remove_entry(user: &dyn UserPath, dir: &str) -> io::Result<bool> {
	let Some(path) = user.read()? else {
		return Ok(false);
	};
	let kept: Vec<&str> = path
		.split(';')
		.filter(|entry| !same_entry(entry, dir))
		.collect();
	if kept.len() == path.split(';').count() {
		return Ok(false);
	}
	user.write(&kept.join(";"))?;
	Ok(true)
}

/// A user `Path` in memory, for tests.
#[cfg(test)]
#[derive(Debug, Default)]
struct MemoryPath {
	/// The value.
	value:  RefCell<Option<String>>,
	/// How many times it was written.
	writes: RefCell<usize>,
}

#[cfg(test)]
impl UserPath for MemoryPath {
	fn read(&self) -> io::Result<Option<String>> {
		Ok(self.value.borrow().clone())
	}

	fn write(&self, path: &str) -> io::Result<()> {
		*self.value.borrow_mut() = Some(path.to_owned());
		*self.writes.borrow_mut() += 1;
		Ok(())
	}
}

/// The file names a search of the Windows `Path` runs as `tool`, in
/// `PATHEXT`'s usual order.
#[cfg(windows)]
fn launchers(tool: &Tool) -> [String; 4] {
	["com", "exe", "bat", "cmd"].map(|ext| format!("{}.{ext}", tool.name))
}

/// The first other omp a new program on Windows finds: on the machine's
/// `Path`, then the user's, each folder's `omp` by `PATHEXT`'s order.
#[cfg(windows)]
pub(super) fn survey(root: &Root) -> Option<Other> {
	let home = stencil_os::user::home().unwrap_or_default();
	let search = registry::search_path()?;
	let bin = root.bin().to_string_lossy().into_owned();
	let mut ours = false;
	for entry in search.split(';').filter(|entry| !entry.trim().is_empty()) {
		let dir = PathBuf::from(entry.trim().trim_matches('"'));
		let Some(file) = launchers(root.tool)
			.iter()
			.map(|name| dir.join(name))
			.find(|file| file.is_file())
		else {
			continue;
		};
		if same_entry(entry, &bin) {
			ours = true;
		} else if let Some(other) = Other::found(file, root, &home, !ours) {
			return Some(other);
		}
	}
	None
}

/// Whether a new program on Windows finds any `omp` (machine `Path`, then
/// the user's); `None` when neither can be read.
#[cfg(windows)]
pub(super) fn on_path(root: &Root) -> Option<bool> {
	let names = launchers(root.tool);
	let search = registry::search_path()?;
	Some(
		search
			.split(';')
			.map(|entry| PathBuf::from(entry.trim().trim_matches('"')))
			.filter(|dir| !dir.is_empty())
			.any(|dir| names.iter().any(|name| dir.join(name).is_file())),
	)
}

/// Puts `<root>\bin` first on the user's `Path` unless it is on it.
#[cfg(windows)]
pub(super) fn link(root: &Root, state: &State) -> Linked {
	let bin = root.bin();
	let (link, path_entry) = match add_entry(&registry::Registry, &bin.to_string_lossy()) {
		Ok(added) => {
			if added {
				tracing::info!(tool = root.tool.name, "bin folder put on the user's Path");
			}
			(Some(bin), added || state.path_entry)
		},
		Err(error) => {
			tracing::warn!(
				error = %error,
				tool = root.tool.name,
				"cannot put the bin folder on the user's Path"
			);
			(None, state.path_entry)
		},
	};
	Linked { link, path_entry, other: survey(root) }
}

/// Takes `<root>\bin` off the user's `Path` when Tern put it there.
#[cfg(windows)]
pub(super) fn unlink(root: &Root, state: &State) {
	if !state.path_entry {
		return;
	}
	match remove_entry(&registry::Registry, &root.bin().to_string_lossy()) {
		Ok(true) => tracing::info!(tool = root.tool.name, "bin folder taken off the user's Path"),
		Ok(false) => {},
		Err(error) => tracing::warn!(
			error = %error,
			tool = root.tool.name,
			"cannot take the bin folder off the user's Path"
		),
	}
}

/// The user's and the machine's `Path` in the registry.
#[cfg(windows)]
mod registry {
	use std::{io, ptr};

	use windows_sys::Win32::{
		Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA},
		System::Registry::{
			HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_EXPAND_SZ, RRF_NOEXPAND,
			RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW, RegSetKeyValueW,
		},
		UI::WindowsAndMessaging::{
			HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
		},
	};

	/// The user's environment key.
	const USER: &str = "Environment";

	/// The machine's environment key.
	const MACHINE: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

	/// `s`, NUL-terminated UTF-16.
	fn wide(s: &str) -> Vec<u16> {
		s.encode_utf16().chain(std::iter::once(0)).collect()
	}

	/// String value `name` of `key` under `root`; `None` when absent.
	/// `expand` expands `%VARIABLES%`.
	fn get(root: HKEY, key: &str, name: &str, expand: bool) -> io::Result<Option<String>> {
		let (key, name) = (wide(key), wide(name));
		// Expanding takes `REG_SZ` only: the expanded value is one.
		let flags = if expand {
			RRF_RT_REG_SZ
		} else {
			RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND
		};
		let mut buf: Vec<u16> = Vec::new();
		loop {
			let mut size = u32::try_from(buf.len() * 2).unwrap_or(u32::MAX);
			let data = if buf.is_empty() {
				ptr::null_mut()
			} else {
				buf.as_mut_ptr().cast()
			};
			// SAFETY: both strings are NUL-terminated; `data` is null (a size
			// query) or `buf`, whose size in bytes `size` holds.
			let status = unsafe {
				RegGetValueW(root, key.as_ptr(), name.as_ptr(), flags, ptr::null_mut(), data, &mut size)
			};
			match status {
				ERROR_FILE_NOT_FOUND => return Ok(None),
				ERROR_MORE_DATA => buf.resize((size as usize).div_ceil(2), 0),
				0 if data.is_null() => buf.resize((size as usize).div_ceil(2).max(1), 0),
				0 => {
					buf.truncate((size as usize) / 2);
					let text = String::from_utf16_lossy(&buf);
					return Ok(Some(text.trim_end_matches('\0').to_owned()));
				},
				error => return Err(io::Error::from_raw_os_error(error as i32)),
			}
		}
	}

	/// What a new program's `Path` is made of: the machine's, then the
	/// user's, expanded.
	pub(super) fn search_path() -> Option<String> {
		let machine = get(HKEY_LOCAL_MACHINE, MACHINE, "Path", true)
			.ok()
			.flatten();
		let user = get(HKEY_CURRENT_USER, USER, "Path", true).ok().flatten();
		match (machine, user) {
			(None, None) => None,
			(machine, user) => {
				Some(format!("{};{}", machine.unwrap_or_default(), user.unwrap_or_default()))
			},
		}
	}

	/// The user's `Path` in the registry.
	pub(super) struct Registry;

	impl super::UserPath for Registry {
		fn read(&self) -> io::Result<Option<String>> {
			get(HKEY_CURRENT_USER, USER, "Path", false)
		}

		fn write(&self, path: &str) -> io::Result<()> {
			let (key, name, value) = (wide(USER), wide("Path"), wide(path));
			let size = u32::try_from(value.len() * 2).map_err(|_| {
				io::Error::other(
					stencil_i18n::tr!("cli.managed_global.the_path_is_too_long").into_owned(),
				)
			})?;
			// SAFETY: the strings are NUL-terminated; `value` holds `size`
			// bytes.
			let status = unsafe {
				RegSetKeyValueW(
					HKEY_CURRENT_USER,
					key.as_ptr(),
					name.as_ptr(),
					REG_EXPAND_SZ,
					value.as_ptr().cast(),
					size,
				)
			};
			if status != 0 {
				return Err(io::Error::from_raw_os_error(status as i32));
			}
			let environment = wide("Environment");
			let mut result = 0;
			// SAFETY: `environment` is NUL-terminated and outlives the call,
			// which returns within its timeout.
			unsafe {
				SendMessageTimeoutW(
					HWND_BROADCAST,
					WM_SETTINGCHANGE,
					0,
					environment.as_ptr() as isize,
					SMTO_ABORTIFHUNG,
					5_000,
					&mut result,
				)
			};
			Ok(())
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_user_path_gets_the_folder_first_once_and_loses_only_it() {
		let user = MemoryPath::default();
		let bin = r"C:\Users\me\AppData\Local\Tern\omp\bin";
		assert!(add_entry(&user, bin).expect("add"), "no Path yet");
		assert_eq!(user.value.borrow().as_deref(), Some(bin));
		*user.value.borrow_mut() = Some(String::from(r"%USERPROFILE%\.bun\bin;C:\tools"));
		assert!(add_entry(&user, bin).expect("add"));
		assert_eq!(
			user.value.borrow().as_deref(),
			Some(r"C:\Users\me\AppData\Local\Tern\omp\bin;%USERPROFILE%\.bun\bin;C:\tools")
		);
		let writes = *user.writes.borrow();
		// Already there, however it is spelled: nothing is written.
		*user.value.borrow_mut() =
			Some(String::from(r"C:\tools;c:\users\ME\appdata\local\tern\omp\bin\"));
		assert!(!add_entry(&user, bin).expect("add"));
		assert_eq!(*user.writes.borrow(), writes);
		assert!(remove_entry(&user, bin).expect("remove"));
		assert_eq!(user.value.borrow().as_deref(), Some(r"C:\tools"));
		assert!(!remove_entry(&user, bin).expect("remove"), "gone already");
		assert_eq!(user.value.borrow().as_deref(), Some(r"C:\tools"));
	}

	#[test]
	fn an_omp_is_known_by_where_it_was_installed() {
		let home = Path::new("/Users/me");
		let at = |path: &str, real: &str| {
			Origin::classify(&super::super::OMP, Path::new(path), Path::new(real), home)
		};
		assert_eq!(
			at("/opt/homebrew/bin/omp", "/opt/homebrew/Cellar/omp/18.8.6/bin/omp"),
			Origin::Homebrew
		);
		assert_eq!(
			at("/usr/local/bin/omp", "/usr/local/Cellar/omp/18.8.6/bin/omp"),
			Origin::Homebrew
		);
		assert_eq!(
			at("/Users/me/.local/share/mise/shims/omp", "/Users/me/.local/share/mise/shims/omp"),
			Origin::Mise
		);
		assert_eq!(
			at(
				"/Users/me/.bun/bin/omp",
				"/Users/me/.bun/install/global/node_modules/@oh-my-pi/pi-coding-agent/omp"
			),
			Origin::Bun
		);
		assert_eq!(at("/usr/local/bin/omp", "/usr/local/lib/node_modules/omp/omp"), Origin::Npm);
		assert_eq!(
			at("/Users/me/.nix-profile/bin/omp", "/nix/store/0abc-omp-18.8.6/bin/omp"),
			Origin::NixStore
		);
		assert_eq!(
			at("/run/current-system/sw/bin/omp", "/nix/store/0abc-omp-18.8.6/bin/omp"),
			Origin::NixStore
		);
		assert_eq!(at("/Users/me/.omp/bin/omp", "/Users/me/.omp/bin/omp"), Origin::Installer);
		assert_eq!(at("/Users/me/.local/bin/omp", "/Users/me/.local/bin/omp"), Origin::Other);
		assert_eq!(
			at(r"C:\Users\me\AppData\Roaming\npm\omp.cmd", r"C:\Users\me\AppData\Roaming\npm\omp.cmd"),
			Origin::Npm
		);
	}
}
