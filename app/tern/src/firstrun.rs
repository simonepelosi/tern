//! First run: putting a downloaded Tern where it can stay and update
//! itself.
//!
//! macOS: a bundle started from a disk image (or another read-only volume
//! under `/Volumes`), from App Translocation's read-only mirror of a
//! quarantined app, or from `~/Downloads` offers to move itself to
//! Applications ([`Relocation::current`]; `view::relocate` asks).
//! [`Relocation::run`] copies it with `ditto` beside its destination in
//! `/Applications` (`~/Applications` when that isn't writable), puts an
//! older Tern already there in the Trash (never anything else) and
//! renames the copy into place as [`BUNDLE`]; a bundle that was in
//! Downloads goes to the Trash after. [`open`] starts the moved copy. A
//! bundle that stays where it runs (a development one too: the bundle, not a
//! baked commit, marks an installed Tern) [`integrate`]s at each launch,
//! off the UI thread: unless `tern` is on the login shell's `PATH`, it links
//! itself as `tern` in the first of `~/.local/bin`, `~/bin`, `/usr/local/bin`
//! and `/opt/homebrew/bin` on that `PATH` that takes the link. A `tern` there
//! that is a link to another copy of Tern (an older or moved bundle, by its
//! bundle identifier) is moved onto this one ([`stale_link`]).
//!
//! Linux: a packaged Tern (a baked commit) runs from wherever its tarball
//! was extracted and [`integrate`]s itself at each launch, off the UI
//! thread: it registers its desktop entry, icons and scheme handlers (what
//! `tern register` does) when the entries are missing or differ from what
//! this build writes (another executable, other types), and links
//! `~/.local/bin/tern` to itself when nothing is there or only a link to a
//! path that is gone.
//!
//! The same linking ([`bin_dirs`], [`link_dirs`], [`link`]) makes the `omp`
//! link of the omp Tern manages (`crate::managed`) on both, where a dead link
//! is someone else's and stays.
//!
//! Neither macOS nor Linux integrates a Tern run from a package manager's
//! store ([`in_store`]: Nix, Guix): its path changes with every version and
//! its package installs the launchers, so what this one wrote would keep
//! starting it after the next upgrade. On both the `desktop_integration`
//! setting (Settings › General › System) turns integration at launch off
//! (`view::world` asks it); switching it off takes back the links and
//! entries Tern made ([`Integration::Remove`]).
//!
//! Windows: Tern registers its file types ("Open with") and its folder
//! action ("Open in Tern") only when the user asks: the installer's choice
//! (`tern register`) or Settings › General › System ([`Integration::Install`],
//! [`Integration::Remove`]). Updates replace the files in place without the
//! installer, so a packaged Tern keeps a registration that is in place
//! current at each launch ([`Integration::Refresh`]), off the UI thread:
//! registering again changes nothing that is current and takes back what an
//! older build wrote and this one no longer does. It never makes one.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::{fs, io};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use stencil_os::fs::LinkTo;

/// What [`integrate`] does with Tern's integration with the system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Integration {
	/// At launch, unasked: bring it up to date. On Linux and Windows only a
	/// packaged Tern (a baked commit) does; on Windows only a registration
	/// the user asked for is kept current, none is made.
	Refresh,
	/// The user turned it on (Settings › General › System): make it now.
	Install,
	/// The user turned it off: take back what Tern made.
	Remove,
}

/// Settings › General › System's switch: its label and what it covers.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn integration_switch() -> (std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>) {
	#[cfg(target_os = "macos")]
	let labels = (
		stencil_i18n::tr!("core.firstrun.command_line"),
		stencil_i18n::tr!("core.firstrun.command_line_hint"),
	);
	#[cfg(target_os = "linux")]
	let labels = (
		stencil_i18n::tr!("core.firstrun.desktop_integration"),
		stencil_i18n::tr!("core.firstrun.desktop_integration_hint"),
	);
	#[cfg(windows)]
	let labels = (
		stencil_i18n::tr!("core.firstrun.explorer_integration"),
		stencil_i18n::tr!("core.firstrun.explorer_integration_hint"),
	);
	labels
}

/// The bundle's name in Applications.
#[cfg(target_os = "macos")]
pub const BUNDLE: &str = "Tern.app";

/// Why a bundle should move to Applications.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
	/// A disk image or another read-only volume under `/Volumes`.
	Volume,
	/// App Translocation's read-only mirror of a quarantined app that
	/// wasn't moved (its original stays where it is).
	Translocated,
	/// The Downloads folder: the original goes to the Trash once copied.
	Downloads,
}

/// A bundle that runs from somewhere it should leave.
#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relocation {
	/// The `.app` bundle.
	pub bundle: PathBuf,
	/// Why it should move.
	pub origin: Origin,
}

#[cfg(target_os = "macos")]
impl Relocation {
	/// The running bundle, when it runs from a volume, translocated or from
	/// Downloads (and not from an Applications folder).
	pub fn current() -> Option<Self> {
		let exe = fs::canonicalize(std::env::current_exe().ok()?).ok()?;
		let bundle = bundle_of(&exe)?;
		let home = stencil_os::user::home()?;
		let origin = origin(&bundle, &home, writable)?;
		Some(Self { bundle, origin })
	}

	/// Copies the bundle to `/Applications/Tern.app` (else
	/// `~/Applications/Tern.app`), replacing an older Tern there; the new
	/// bundle's path.
	///
	/// # Errors
	/// Something that isn't this app holds the name, or the copy or a
	/// rename failed (nothing changed then).
	pub fn run(&self) -> Result<PathBuf, String> {
		let _span = tracing::debug_span!("bundle_relocation").entered();
		let home = stencil_os::user::home().ok_or_else(|| {
			stencil_i18n::tr!("core.firstrun.tern_can_t_find_your_home_folder").into_owned()
		})?;
		let dir = applications(Path::new("/Applications"), &home, writable).map_err(|e| {
			stencil_i18n::tr!(
				"core.firstrun.can_t_create_value1_e",
				value1 = stencil_i18n::Arg::display(&(home.join("Applications").display())),
				e = stencil_i18n::Arg::display(&e)
			)
		})?;
		let dest = dir.join(BUNDLE);
		let id = bundle_id(&self.bundle).ok_or_else(|| {
			stencil_i18n::tr!("core.firstrun.this_tern_s_bundle_names_no_identifier").into_owned()
		})?;
		let older = match occupant(&dest, &id, bundle_id) {
			Occupant::Free => false,
			Occupant::Older => true,
			Occupant::Other => {
				return Err(stencil_i18n::tr!(
					"core.firstrun.value1_is_another_app_or_file_move_or_rename",
					value1 = stencil_i18n::Arg::display(&(dest.display()))
				));
			},
		};
		let staged = dir.join(format!(".{BUNDLE}.moving-{}", std::process::id()));
		if let Err(error) = ditto(&self.bundle, &staged) {
			let _ = fs::remove_dir_all(&staged);
			return Err(error);
		}
		if older && let Err(error) = set_aside(&dest) {
			let _ = fs::remove_dir_all(&staged);
			return Err(stencil_i18n::tr!(
				"core.firstrun.can_t_replace_the_tern_in_value1_error",
				value1 = stencil_i18n::Arg::display(&(dir.display())),
				error = stencil_i18n::Arg::display(&error)
			));
		}
		if let Err(error) = stencil_os::trash::rename_new(&staged, &dest) {
			let _ = fs::remove_dir_all(&staged);
			return Err(stencil_i18n::tr!(
				"core.firstrun.can_t_move_tern_into_value1_error",
				value1 = stencil_i18n::Arg::display(&(dir.display())),
				error = stencil_i18n::Arg::display(&error)
			));
		}
		if self.origin == Origin::Downloads
			&& let Some(Err(error)) =
				stencil_os::trash::trash(std::slice::from_ref(&self.bundle)).pop()
		{
			tracing::warn!(path = %self.bundle.display(), error = %error, "cannot trash old bundle");
		}
		tracing::info!(path = %dest.display(), "bundle relocated");
		Ok(dest)
	}
}

/// Starts the bundle at `bundle` as a new instance.
///
/// # Errors
/// `open` failed.
#[cfg(target_os = "macos")]
pub fn open(bundle: &Path) -> Result<(), String> {
	let _span = tracing::debug_span!("bundle_open", path = %bundle.display()).entered();
	let status = Command::new("/usr/bin/open")
		.arg("-n")
		.arg(bundle)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status()
		.map_err(|e| {
			stencil_i18n::tr!(
				"core.firstrun.couldn_t_start_value1_e",
				value1 = stencil_i18n::Arg::display(&(bundle.display())),
				e = stencil_i18n::Arg::display(&e)
			)
		})?;
	tracing::debug!(program = "open", status = %status, "bundle launcher exited");
	if !status.success() {
		return Err(stencil_i18n::tr!(
			"core.firstrun.couldn_t_start_value1_status",
			value1 = stencil_i18n::Arg::display(&(bundle.display())),
			status = stencil_i18n::Arg::display(&status)
		));
	}
	Ok(())
}

/// The `.app` bundle enclosing `exe` (`…/X.app/Contents/MacOS/exe`).
#[cfg(target_os = "macos")]
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
	exe.parent()
		.filter(|p| p.ends_with("Contents/MacOS"))?
		.parent()?
		.parent()
		.filter(|b| b.extension().is_some_and(|e| e == "app"))
		.map(Path::to_path_buf)
}

/// Why `bundle` should move to Applications, if it should: `None` in an
/// Applications folder (`/Applications`, `home/Applications`) or anywhere
/// else the user put it. `writable` says whether a folder takes new
/// entries (a mounted disk image doesn't).
#[cfg(target_os = "macos")]
fn origin(bundle: &Path, home: &Path, writable: impl Fn(&Path) -> bool) -> Option<Origin> {
	if bundle.starts_with("/Applications") || bundle.starts_with(home.join("Applications")) {
		return None;
	}
	if bundle.to_string_lossy().contains("/AppTranslocation/") {
		return Some(Origin::Translocated);
	}
	if bundle.starts_with("/Volumes") && !bundle.parent().is_some_and(writable) {
		return Some(Origin::Volume);
	}
	bundle
		.starts_with(home.join("Downloads"))
		.then_some(Origin::Downloads)
}

/// The Applications folder a bundle moves to: `system` (`/Applications`)
/// when it takes new entries, else `home/Applications`, created.
///
/// # Errors
/// `home/Applications` can't be created.
#[cfg(target_os = "macos")]
fn applications(
	system: &Path,
	home: &Path,
	writable: impl Fn(&Path) -> bool,
) -> io::Result<PathBuf> {
	if writable(system) {
		return Ok(system.to_path_buf());
	}
	let dir = home.join("Applications");
	fs::create_dir_all(&dir)?;
	Ok(dir)
}

/// What holds a bundle's destination.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Occupant {
	/// Nothing.
	Free,
	/// A bundle of the same app (its `CFBundleIdentifier`): an older copy
	/// the move replaces.
	Older,
	/// Anything else, which the move leaves alone.
	Other,
}

/// What holds `dest`, for a bundle identified as `id`; `read_id` reads a
/// bundle's identifier.
#[cfg(target_os = "macos")]
fn occupant(dest: &Path, id: &str, read_id: impl Fn(&Path) -> Option<String>) -> Occupant {
	let Ok(meta) = dest.symlink_metadata() else {
		return Occupant::Free;
	};
	if meta.is_dir() && read_id(dest).as_deref() == Some(id) {
		Occupant::Older
	} else {
		Occupant::Other
	}
}

/// A bundle's `CFBundleIdentifier`, when its `Info.plist` names one.
#[cfg(target_os = "macos")]
fn bundle_id(bundle: &Path) -> Option<String> {
	let output = Command::new("/usr/bin/plutil")
		.args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
		.arg(bundle.join("Contents/Info.plist"))
		.stdin(Stdio::null())
		.stderr(Stdio::null())
		.output()
		.ok()?;
	let id = String::from_utf8(output.stdout).ok()?;
	let id = id.trim();
	(output.status.success() && !id.is_empty()).then(|| id.to_owned())
}

/// Copies bundle `from` to the new path `to` with `ditto` (symlinks, modes
/// and signature intact), without the quarantine flag: Gatekeeper would
/// otherwise translocate the moved copy again.
#[cfg(target_os = "macos")]
fn ditto(from: &Path, to: &Path) -> Result<(), String> {
	let _span = tracing::debug_span!("bundle_copy").entered();
	let output = Command::new("/usr/bin/ditto")
		.arg("--noqtn")
		.arg(from)
		.arg(to)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.output()
		.map_err(|e| {
			stencil_i18n::tr!("core.firstrun.couldn_t_copy_tern_e", e = stencil_i18n::Arg::display(&e))
		})?;
	tracing::debug!(program = "ditto", status = %output.status, "bundle copy exited");
	output.status.success().ok_or_else(|| {
		stencil_i18n::tr!(
			"core.firstrun.couldn_t_copy_tern_value1",
			value1 = stencil_i18n::Arg::display(&(String::from_utf8_lossy(&output.stderr).trim()))
		)
	})
}

/// Puts the older bundle at `path` in the Trash; where there is none,
/// renames it aside as `.<name>.old-<pid>` (the updater's name for what it
/// sets aside, which it deletes at its next start).
#[cfg(target_os = "macos")]
fn set_aside(path: &Path) -> io::Result<()> {
	if let Some(Ok(_)) = stencil_os::trash::trash(&[path.to_path_buf()]).pop() {
		return Ok(());
	}
	let name = path.file_name().unwrap_or_default().to_string_lossy();
	fs::rename(path, path.with_file_name(format!(".{name}.old-{}", std::process::id())))
}

/// Whether this user may create entries in `dir` (`access(2)`: false on a
/// read-only volume).
#[cfg(target_os = "macos")]
fn writable(dir: &Path) -> bool {
	use std::os::unix::ffi::OsStrExt as _;
	let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
		return false;
	};
	// SAFETY: `path` is a valid NUL-terminated string for the call.
	unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// Links a Tern bundle as `tern` on the login shell's `PATH`, or takes the
/// link back, on a worker thread; failures are logged.
///
/// A development bundle links too ([`command_line`]); one running from where
/// [`Relocation::current`] would move it does nothing.
#[cfg(target_os = "macos")]
pub fn integrate(how: Integration) {
	worker(how, move || {
		let Some(home) = stencil_os::user::home() else {
			return;
		};
		let Ok(exe) = std::env::current_exe().and_then(fs::canonicalize) else {
			return;
		};
		if in_store(&exe) {
			tracing::info!(path = %exe.display(), "desktop integration left to the package store");
			return;
		}
		if bundle_of(&exe).is_none_or(|bundle| origin(&bundle, &home, writable).is_some()) {
			return;
		}
		match how {
			Integration::Refresh | Integration::Install => command_line(&exe, &home),
			Integration::Remove => unlink_command_line(&exe, &home),
		}
	});
}

/// Runs `work` for `how` on a worker thread; failures are logged.
fn worker(how: Integration, work: impl FnOnce() + Send + 'static) {
	let spawned =
		stencil_thread::Builder::new("tern-integrate", stencil_thread::Qos::User).spawn(move || {
			let _span = tracing::debug_span!("desktop_integration", ?how).entered();
			work();
			tracing::info!("desktop integration ended");
		});
	if let Err(error) = spawned {
		tracing::warn!(error = %error, "cannot start desktop integration");
	}
}

/// The folders a command-line link (Tern's own on macOS, omp's
/// [`crate::managed`]) may go in, in order of preference: the user's own, then
/// the shared ones (on macOS Homebrew's on Intel, then on Apple silicon).
/// The shared ones take a link only where this user may write: nothing is
/// ever linked as root.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn bin_dirs(home: &Path) -> Vec<PathBuf> {
	let mut dirs = vec![home.join(".local/bin"), home.join("bin"), PathBuf::from("/usr/local/bin")];
	if cfg!(target_os = "macos") {
		dirs.push(PathBuf::from("/opt/homebrew/bin"));
	}
	dirs
}

/// Links `tern` to `exe` in the first of [`bin_dirs`] that takes it, as
/// [`link_dirs`] orders them for the login shell's `PATH`
/// ([`stencil_login::env::shell_path`]); nothing when `tern` is on it already
/// or the login shell doesn't answer.
#[cfg(target_os = "macos")]
fn command_line(exe: &Path, home: &Path) {
	let dirs = bin_dirs(home);
	// The link an earlier launch made: no login shell to ask.
	if dirs
		.iter()
		.any(|dir| fs::read_link(dir.join("tern")).is_ok_and(|to| to == exe))
	{
		return;
	}
	let Some(path) = stencil_login::env::shell_path() else {
		return;
	};
	let placement = link_dirs(path, &dirs, "tern", exe, true);
	// Another Tern's link runs ahead of this one's, if any: it points here now.
	if let Some(other) = placement.other.as_deref()
		&& placement.linked.as_ref().is_none_or(|(_, runs)| !runs)
		&& let Some(at) = stale_link(other, exe, &dirs, bundle_id)
	{
		match replace_link(exe, at) {
			Ok(()) => tracing::info!(path = %at.display(), "command line moved from another Tern"),
			Err(error) => {
				tracing::debug!(path = %at.display(), error = %error, "cannot move command line");
			},
		}
		return;
	}
	if placement.other.is_some() || placement.linked.is_some() {
		return;
	}
	let dirs = placement.dirs;
	for dir in &dirs {
		let at = dir.join("tern");
		match link(exe, &at, true) {
			Ok(true) => {
				tracing::info!(path = %at.display(), "command line linked");
				return;
			},
			Ok(false) => {},
			Err(error) => {
				tracing::debug!(path = %at.display(), error = %error, "cannot link command line");
			},
		}
	}
	tracing::info!(candidates = dirs.len(), "no folder on PATH takes the command line");
}

/// `other`, the `tern` the login shell's `PATH` runs, when it is a link in
/// one of `dirs` to another copy of the bundle `exe` is of: an older or
/// moved Tern's (or a development bundle's) link, which [`command_line`]
/// moves onto `exe`. Copies are the same app by their `CFBundleIdentifier`
/// (`read_id`); a link to anything else is someone else's.
#[cfg(target_os = "macos")]
fn stale_link<'a>(
	other: &'a Path,
	exe: &Path,
	dirs: &[PathBuf],
	read_id: impl Fn(&Path) -> Option<String>,
) -> Option<&'a Path> {
	let dir = other.parent().filter(|dir| dirs.iter().any(|d| d == dir))?;
	let to = dir.join(fs::read_link(other).ok()?);
	let theirs = bundle_of(&to).filter(|_| to != exe)?;
	let id = read_id(&bundle_of(exe)?)?;
	(read_id(&theirs).as_deref() == Some(id.as_str())).then_some(other)
}

/// Removes every `tern` link to `exe` in [`bin_dirs`] (anything else there
/// stays).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unlink_command_line(exe: &Path, home: &Path) {
	for at in bin_dirs(home).into_iter().map(|dir| dir.join("tern")) {
		match unlink(exe, &at) {
			Ok(true) => tracing::info!(path = %at.display(), "command line unlinked"),
			Ok(false) => {},
			Err(error) => {
				tracing::warn!(path = %at.display(), error = %error, "cannot unlink command line");
			},
		}
	}
}

/// Where a `PATH` runs a command and where a link to it could go
/// ([`link_dirs`]).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Placement<'a> {
	/// The folders of the candidates on the `PATH`, best first: those
	/// before [`Self::other`] (all of them when there is none), then the
	/// rest; within each, one holding a link [`link_action`] replaces first,
	/// then in the candidates' order.
	pub(crate) dirs:   Vec<&'a Path>,
	/// How many of [`Self::dirs`] come before [`Self::other`] on the `PATH`.
	pub(crate) before: usize,
	/// The first folder on the `PATH` holding the link to the executable,
	/// and whether it comes before [`Self::other`] (the link runs).
	pub(crate) linked: Option<(PathBuf, bool)>,
	/// The first command of the name on the `PATH` that isn't the link: a
	/// file, or a live link to anything else.
	pub(crate) other:  Option<PathBuf>,
}

/// Where `path` (a `PATH`) runs `name` and which of `dirs` (in order of
/// preference) could take a link `name` → `exe` ([`Placement`]);
/// `replace_dead` as [`link_action`] takes it. A folder the `PATH` names
/// again (as is, or by another path to it) runs nothing more: the second
/// copy of the link is no other command.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn link_dirs<'a>(
	path: &str,
	dirs: &'a [PathBuf],
	name: &str,
	exe: &Path,
	replace_dead: bool,
) -> Placement<'a> {
	let path: Vec<PathBuf> = std::env::split_paths(path)
		.filter(|dir| dir.is_absolute())
		.collect();
	let mut linked = None;
	let mut other = None;
	let mut seen = Vec::with_capacity(path.len());
	for (at, dir) in path.iter().enumerate() {
		let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
		if seen.contains(&real) {
			continue;
		}
		seen.push(real);
		let file = dir.join(name);
		if linked.is_none() && fs::read_link(&file).is_ok_and(|to| to == exe) {
			linked = Some((at, dir.clone()));
		} else if other.is_none() && file.is_file() {
			other = Some((at, file));
		}
	}
	let other_at = other.as_ref().map_or(usize::MAX, |(at, _)| *at);
	let mut on: Vec<(bool, &Path)> = dirs
		.iter()
		.filter_map(|dir| {
			let at = path.iter().position(|entry| entry == dir)?;
			Some((at < other_at, dir.as_path()))
		})
		.collect();
	on.sort_by_key(|(before, dir)| {
		(!before, link_action(&dir.join(name), exe, replace_dead) != Link::Replace)
	});
	Placement {
		before: on.iter().filter(|(before, _)| *before).count(),
		dirs:   on.into_iter().map(|(_, dir)| dir).collect(),
		linked: linked.map(|(at, dir)| (dir, at < other_at)),
		other:  other.map(|(_, file)| file),
	}
}

/// Integrates Tern with the desktop (its entries and the
/// `~/.local/bin/tern` link), or takes that back, on a worker thread;
/// failures are logged.
#[cfg(target_os = "linux")]
pub fn integrate(how: Integration) {
	if how == Integration::Refresh && crate::commit().is_none() {
		return;
	}
	worker(how, move || {
		let Ok(exe) = std::env::current_exe().and_then(fs::canonicalize) else {
			return;
		};
		if in_store(&exe) {
			tracing::info!(path = %exe.display(), "desktop integration left to the package store");
			return;
		}
		let home = stencil_os::user::home();
		let app = stencil_platform::app_identity();
		let associations = stencil_window::associations();
		if how == Integration::Remove {
			if let Err(error) = stencil_platform::unregister_associations(app, associations) {
				tracing::warn!(error = %error, "cannot unregister from the desktop");
			}
			if let Some(home) = home {
				unlink_command_line(&exe, &home);
			}
			return;
		}
		if !stencil_platform::associations_current(app, associations)
			&& let Err(error) = stencil_platform::register_associations(app, associations)
		{
			tracing::warn!(error = %error, "cannot register with the desktop");
		}
		if let Some(home) = home {
			let at = home.join(".local/bin/tern");
			if let Err(error) = link(&exe, &at, true) {
				tracing::warn!(path = %at.display(), error = %error, "cannot link desktop executable");
			}
		}
	});
}

/// Registers Tern's file types and folder action with the shell, or takes
/// them back, on a worker thread; failures are logged.
///
/// [`Integration::Refresh`] only keeps a registration in place current, in a
/// packaged Tern (a baked commit).
#[cfg(windows)]
pub fn integrate(how: Integration) {
	if how == Integration::Refresh && crate::commit().is_none() {
		return;
	}
	worker(how, move || {
		let app = stencil_platform::app_identity();
		let associations = stencil_window::associations();
		let done = match how {
			Integration::Refresh if !stencil_platform::associations_registered(app) => {
				tracing::debug!("no registration to keep current");
				Ok(())
			},
			Integration::Refresh | Integration::Install => {
				stencil_platform::register_associations(app, associations)
			},
			Integration::Remove => stencil_platform::unregister_associations(app, associations),
		};
		if let Err(error) = done {
			tracing::warn!(error = %error, "cannot change the registration with the shell");
		}
	});
}

/// Whether Tern's file types and folder action are registered (the
/// installer's choice, Settings › General › System or `tern register`), as
/// that switch shows.
#[cfg(windows)]
pub fn registered() -> bool {
	stencil_platform::associations_registered(stencil_platform::app_identity())
}

/// Links `at` to `exe` as [`link_action`] says (`replace_dead` as it takes
/// it), creating its folder; whether it made the link.
///
/// # Errors
/// The folder can't be created or the link can't be made there.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn link(exe: &Path, at: &Path, replace_dead: bool) -> io::Result<bool> {
	let (Some(bin), Some(_)) = (at.parent(), at.file_name()) else {
		return Ok(false);
	};
	match link_action(at, exe, replace_dead) {
		Link::Keep | Link::Linked => return Ok(false),
		Link::Create => {
			fs::create_dir_all(bin)?;
			stencil_os::fs::symlink(exe, at, LinkTo::File)?;
		},
		Link::Replace => replace_link(exe, at)?,
	}
	Ok(true)
}

/// Replaces the link at `at` with one to `exe`: a new link renamed over the
/// old one, never a moment without.
///
/// # Errors
/// The new link can't be made or renamed into place.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn replace_link(exe: &Path, at: &Path) -> io::Result<()> {
	let (Some(bin), Some(name)) = (at.parent(), at.file_name()) else {
		return Err(io::ErrorKind::InvalidInput.into());
	};
	let staged = bin.join(format!(".{}.link-{}", name.display(), std::process::id()));
	let _ = fs::remove_file(&staged);
	stencil_os::fs::symlink(exe, &staged, LinkTo::File)?;
	fs::rename(&staged, at)
}

/// Removes the link at `at` when it is one to `exe` (anything else there
/// stays); whether it removed one.
///
/// # Errors
/// The link can't be removed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn unlink(exe: &Path, at: &Path) -> io::Result<bool> {
	if link_action(at, exe, false) != Link::Linked {
		return Ok(false);
	}
	fs::remove_file(at).map(|()| true)
}

/// Package managers' stores, whose paths change with every version of a
/// package ([`in_store`]).
#[cfg(any(target_os = "macos", target_os = "linux"))]
const STORES: [&str; 2] = ["/nix/store", "/gnu/store"];

/// Whether `exe` (canonical) runs from a package manager's store
/// ([`STORES`]).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn in_store(exe: &Path) -> bool {
	STORES.iter().any(|store| exe.starts_with(store))
}

/// What to do with a command-line link to an executable.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Link {
	/// Nothing is there: link it.
	Create,
	/// A link to a path that is gone, which may be replaced: replace it.
	Replace,
	/// The link to the executable is there already.
	Linked,
	/// A real file, or a link to anything else: leave it.
	Keep,
}

/// What to do at `link`, where a command-line link to `exe` goes. A link to
/// a path that is gone is replaced when `replace_dead` (Tern's own, which
/// an older Tern there may have left), else kept like any link Tern didn't
/// make.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn link_action(link: &Path, exe: &Path, replace_dead: bool) -> Link {
	match link.symlink_metadata() {
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Link::Create,
		Ok(meta) if meta.file_type().is_symlink() => match fs::read_link(link) {
			Ok(to) if to == exe => Link::Linked,
			_ if replace_dead && fs::metadata(link).is_err() => Link::Replace,
			_ => Link::Keep,
		},
		_ => Link::Keep,
	}
}

// Every case is a macOS bundle or a Unix link.
#[cfg(all(test, unix))]
mod tests {
	use super::*;

	#[cfg(target_os = "macos")]
	#[test]
	fn only_volumes_translocation_and_downloads_move() {
		let home = Path::new("/Users/me");
		let yes = |_: &Path| true;
		let no = |_: &Path| false;
		let at =
			|path: &str, writable: &dyn Fn(&Path) -> bool| origin(Path::new(path), home, writable);
		assert_eq!(at("/Volumes/Tern/Tern.app", &no), Some(Origin::Volume));
		// A writable volume is a disk the user keeps apps on.
		assert_eq!(at("/Volumes/Work/Tern.app", &yes), None);
		assert_eq!(
			at("/private/var/folders/x/T/AppTranslocation/ABC-123/d/Tern.app", &yes),
			Some(Origin::Translocated)
		);
		assert_eq!(at("/Users/me/Downloads/Tern.app", &yes), Some(Origin::Downloads));
		assert_eq!(at("/Users/me/Downloads/Tern 2/Tern.app", &yes), Some(Origin::Downloads));
		assert_eq!(at("/Applications/Tern.app", &no), None);
		assert_eq!(at("/Users/me/Applications/Tern.app", &yes), None);
		assert_eq!(at("/Users/me/Desktop/Tern.app", &yes), None);
		assert_eq!(at("/Users/me/DownloadsOld/Tern.app", &yes), None);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn bundles_are_found_from_their_executable() {
		assert_eq!(
			bundle_of(Path::new("/Volumes/Tern/Tern.app/Contents/MacOS/tern")),
			Some(PathBuf::from("/Volumes/Tern/Tern.app"))
		);
		assert_eq!(bundle_of(Path::new("/work/target/release/tern")), None);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn the_user_applications_folder_is_created_when_the_system_one_is_read_only() {
		let tmp = tempfile::tempdir().expect("tmp");
		let system = tmp.path().join("Applications");
		let home = tmp.path().join("home");
		fs::create_dir_all(&system).expect("system");
		assert_eq!(applications(&system, &home, |_| true).expect("system"), system);
		assert!(!home.join("Applications").exists());
		let user = applications(&system, &home, |_| false).expect("user");
		assert_eq!(user, home.join("Applications"));
		assert!(user.is_dir());
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn only_an_older_copy_of_the_same_app_is_replaced() {
		let tmp = tempfile::tempdir().expect("tmp");
		let bundle = |name: &str, id: &str| {
			let path = tmp.path().join(name);
			fs::create_dir_all(path.join("Contents")).expect("bundle");
			let plist = format!(
				"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist \
				 version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>{id}</string></dict></\
				 plist>\n"
			);
			fs::write(path.join("Contents/Info.plist"), plist).expect("plist");
			path
		};
		let id = "so.stencil.tern";
		assert_eq!(occupant(&tmp.path().join("None.app"), id, bundle_id), Occupant::Free);
		assert_eq!(occupant(&bundle("Old.app", id), id, bundle_id), Occupant::Older);
		assert_eq!(occupant(&bundle("Else.app", "com.example.else"), id, bundle_id), Occupant::Other);
		let file = tmp.path().join("File.app");
		fs::write(&file, "not a bundle").expect("file");
		assert_eq!(occupant(&file, id, bundle_id), Occupant::Other);
		let empty = tmp.path().join("Empty.app");
		fs::create_dir(&empty).expect("empty");
		assert_eq!(occupant(&empty, id, bundle_id), Occupant::Other);
	}

	#[cfg(unix)]
	#[test]
	fn the_command_line_link_replaces_only_dead_links() {
		use std::os::unix::fs::symlink;
		let tmp = tempfile::tempdir().expect("tmp");
		let exe = tmp.path().join("tern/tern");
		std::fs::create_dir_all(exe.parent().expect("dir")).expect("dir");
		std::fs::write(&exe, "tern").expect("exe");
		let link = tmp.path().join("bin-tern");
		assert_eq!(link_action(&link, &exe, true), Link::Create);
		symlink(tmp.path().join("gone/tern"), &link).expect("dead link");
		assert_eq!(link_action(&link, &exe, true), Link::Replace);
		// A dead link Tern may not have made (omp's) stays.
		assert_eq!(link_action(&link, &exe, false), Link::Keep);
		std::fs::remove_file(&link).expect("rm");
		let other = tmp.path().join("other-tern");
		std::fs::write(&other, "someone else's").expect("other");
		symlink(&other, &link).expect("live link");
		assert_eq!(link_action(&link, &exe, true), Link::Keep);
		assert!(!unlink(&exe, &link).expect("unlink"), "someone else's link stays");
		assert!(link.symlink_metadata().is_ok());
		std::fs::remove_file(&link).expect("rm");
		symlink(&exe, &link).expect("own link");
		assert_eq!(link_action(&link, &exe, true), Link::Linked);
		assert!(unlink(&exe, &link).expect("unlink"));
		assert!(link.symlink_metadata().is_err());
		std::fs::write(&link, "a real file").expect("file");
		assert_eq!(link_action(&link, &exe, true), Link::Keep);
		assert!(!super::link(&exe, &link, true).expect("link"), "a real file stays");
		assert_eq!(std::fs::read_to_string(&link).expect("file"), "a real file");
	}

	#[cfg(unix)]
	#[test]
	fn the_command_line_links_only_on_a_path_without_tern() {
		let tmp = tempfile::tempdir().expect("tmp");
		let dir = |name: &str| {
			let dir = tmp.path().join(name);
			std::fs::create_dir_all(&dir).expect("dir");
			dir
		};
		let (local, off, brew, other) = (dir("local"), dir("off"), dir("brew"), dir("other"));
		let exe = tmp.path().join("Tern.app/Contents/MacOS/tern");
		let dirs = [local.clone(), off.clone(), brew.clone()];
		let path = format!("{}:{}:.", brew.display(), local.display());
		let order = |path: &str| link_dirs(path, &dirs, "tern", &exe, true);
		let placement = order(&path);
		assert_eq!(placement.dirs, vec![local.as_path(), brew.as_path()], "preference, not PATH");
		assert_eq!((placement.before, placement.linked, placement.other), (2, None, None));
		std::os::unix::fs::symlink(tmp.path().join("gone/tern"), brew.join("tern")).expect("dead");
		assert_eq!(order(&path).dirs, vec![brew.as_path(), local.as_path()], "a dead link first");
		std::fs::write(off.join("tern"), "tern").expect("off PATH");
		let placement = order(&path);
		assert_eq!(placement.dirs, vec![brew.as_path(), local.as_path()], "off PATH runs nothing");
		assert_eq!(placement.other, None);
		std::fs::write(other.join("tern"), "another tern").expect("on PATH");
		let placement = order(&format!("{path}:{}", other.display()));
		assert_eq!(placement.other, Some(other.join("tern")), "tern runs already");
	}

	#[cfg(unix)]
	#[test]
	fn a_link_goes_before_another_command_of_its_name_where_it_can() {
		use std::os::unix::fs::symlink;
		let tmp = tempfile::tempdir().expect("tmp");
		let dir = |name: &str| {
			let dir = tmp.path().join(name);
			std::fs::create_dir_all(&dir).expect("dir");
			dir
		};
		let (local, bin, brew, npm) = (dir("local"), dir("bin"), dir("brew"), dir("npm"));
		let exe = tmp.path().join("omp/bin/omp");
		let dirs = [local.clone(), bin.clone(), brew.clone()];
		// Homebrew's omp comes first; ~/bin is before it, ~/.local/bin after.
		std::fs::write(brew.join("omp"), "brew omp").expect("brew omp");
		let path =
			format!("{}:{}:{}:{}", bin.display(), brew.display(), local.display(), npm.display());
		let placement = link_dirs(&path, &dirs, "omp", &exe, false);
		assert_eq!(placement.dirs, vec![bin.as_path(), local.as_path(), brew.as_path()]);
		assert_eq!(placement.before, 1, "only ~/bin comes before Homebrew's");
		assert_eq!(placement.other, Some(brew.join("omp")));
		// A dead link someone else left ahead is neither replaced nor preferred.
		symlink(tmp.path().join("gone/omp"), bin.join("omp")).expect("dead");
		assert_eq!(link_action(&bin.join("omp"), &exe, false), Link::Keep);
		assert!(!link(&exe, &bin.join("omp"), false).expect("link"));
		// Ours, once made after the other, runs only when nothing precedes it.
		symlink(&exe, local.join("omp")).expect("ours");
		let placement = link_dirs(&path, &dirs, "omp", &exe, false);
		assert_eq!(placement.linked, Some((local.clone(), false)));
		std::fs::remove_file(brew.join("omp")).expect("rm brew omp");
		std::fs::write(npm.join("omp"), "npm omp").expect("npm omp");
		let placement = link_dirs(&path, &dirs, "omp", &exe, false);
		assert_eq!(placement.linked, Some((local, true)));
		assert_eq!(placement.other, Some(npm.join("omp")));
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_link_to_another_copy_of_tern_is_moved_onto_the_running_one() {
		use std::os::unix::fs::symlink;
		let tmp = tempfile::tempdir().expect("tmp");
		let bundle = |name: &str, id: &str| {
			let path = tmp.path().join(name);
			fs::create_dir_all(path.join("Contents/MacOS")).expect("bundle");
			fs::write(path.join("Contents/MacOS/tern"), "tern").expect("exe");
			let plist = format!(
				"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist \
				 version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>{id}</string></dict></\
				 plist>\n"
			);
			fs::write(path.join("Contents/Info.plist"), plist).expect("plist");
			path.join("Contents/MacOS/tern")
		};
		let exe = bundle("Applications/Tern.app", "so.stencil.tern");
		let old = bundle("Downloads/Tern.app", "so.stencil.tern");
		let other = bundle("Other.app", "com.example.tern");
		let (bin, off) = (tmp.path().join("bin"), tmp.path().join("off"));
		fs::create_dir_all(&bin).expect("bin");
		fs::create_dir_all(&off).expect("off");
		let dirs = [bin.clone()];
		let at = bin.join("tern");
		symlink(&old, &at).expect("old link");
		assert_eq!(stale_link(&at, &exe, &dirs, bundle_id), Some(at.as_path()));
		replace_link(&exe, &at).expect("moved");
		assert_eq!(fs::read_link(&at).expect("link"), exe);
		assert_eq!(stale_link(&at, &exe, &dirs, bundle_id), None, "ours already");
		fs::remove_file(&at).expect("rm");
		symlink(&other, &at).expect("another app's");
		assert_eq!(stale_link(&at, &exe, &dirs, bundle_id), None, "another app's stays");
		symlink(&old, off.join("tern")).expect("outside the link folders");
		assert_eq!(stale_link(&off.join("tern"), &exe, &dirs, bundle_id), None);
	}

	#[cfg(unix)]
	#[test]
	fn package_stores_are_left_to_their_packages() {
		assert!(in_store(Path::new("/nix/store/0abc-tern-0.4.2/bin/.tern-wrapped")));
		assert!(in_store(Path::new(
			"/nix/store/0abc-tern-0.4.2/Applications/Tern.app/Contents/MacOS/tern"
		)));
		assert!(in_store(Path::new("/gnu/store/0abc-tern-0.4.2/bin/tern")));
		assert!(!in_store(Path::new("/home/me/opt/tern/tern")));
		assert!(!in_store(Path::new("/nix/storefront/tern")), "a store, not a prefix of its name");
		assert!(!in_store(Path::new("/Applications/Tern.app/Contents/MacOS/tern")));
	}
}
