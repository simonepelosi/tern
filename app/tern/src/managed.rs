//! What Tern installs from build.stencil.so and keeps up to date once the
//! user asks: omp, ovnfs and ABKit.
//!
//! Each [`Tool`] ([`TOOLS`]) is a product published on build.stencil.so,
//! with its own folder ([`Root`]), manager thread ([`Manager`]) and
//! preferences section (`view::managed`). What it is ([`Kind`]) says how its
//! versions are laid out and where they are placed:
//!
//! - a [`Kind::Command`] ([`OMP`], [`OVNFS`]) is one executable per version,
//!   linked as `bin/<command>`, put first on panes' `PATH` and linked for the
//!   user's shells; everything below holds for both, with `omp` read as the
//!   tool's name. Only omp has the first-time offer, `manager.json` and its
//!   installer's folder.
//! - a [`Kind::Engine`] ([`ABKIT`]) is a folder per version, unpacked from an
//!   archive ([`unpack`]), whose one placement is the link its readers look at
//!   (`~/.o2/lib/abkit`, [`engine`]); its builds are whole archives (no
//!   patches, no other install to start from).
//!
//! Once asked (the palette's Install omp, `view::managed`), Tern installs omp,
//! the oh-my-pi coding agent's command line
//! (one executable), into a folder of its own, keeps it on the newest stable
//! build from build.stencil.so ([`service::build_url`]), puts it first on
//! `PATH` in the panes it starts ([`pane_path`]) and makes it the `omp` the
//! user's own shells run where it can ([`global`]), however omp was installed
//! before (Homebrew, mise, npm or bun, Nix, its installer, or not at all).
//!
//! The folder ([`Root`]: `omp` in Tern's state folder, `$XDG_DATA_HOME/tern/
//! omp` on Linux, never a cache) is laid out as omp expects of a manager:
//!
//! - `manager.json`, `{"manager":"tern","name":"Tern"}`, written before the
//!   first executable: an omp whose real path has it two folders up leaves `omp
//!   update` to Tern.
//! - `versions/<version>` (`<version>.exe` on Windows): each build as
//!   downloaded and checked, never changed after; the newest [`KEEP`] and any
//!   still running stay ([`prune`]). ovnfs, which reads no `manager.json`, is
//!   `versions/<version>/ovnfs` on macOS and Linux, so its processes go by its
//!   name ([`Command::own_folder`]).
//! - `bin/omp`: a link to `../versions/<version>`, a new one renamed over the
//!   old; on Windows `bin\omp.exe`, a copy, the old one renamed aside first (a
//!   running executable can't be replaced) and deleted once nothing runs it.
//! - `state.json`, guarded by `state.lock`, with `check.lock` letting one
//!   window check at a time: what Tern's windows share (whether Tern manages
//!   omp, the build installed and its SHA-256, when a check last answered, the
//!   link or `Path` entry Tern made), as the updater shares its own.
//!
//! The [`Manager`] thread asks `GET /api/products/omp/latest/{target}?
//! channel=stable&from_version=<installed>` (omp is public: no token) at the
//! updater's cadence ([`update::CHECK_EVERY`]) once Tern manages omp (only
//! when asked, Check for updates, with `Settings::update_tools` off), and
//! installs a newer version only, never an older one unless the installed
//! one was yanked (`versions/{installed}` answers `404 no_build`, [`yanked`]):
//! a build the service took back is replaced by its newest. It installs from
//! the answer's `file` patch when the installed executable is the patch's base
//! (by SHA-256; the patch and the result are checked against their sizes and
//! SHA-256s), else, on any problem with the patch, the whole file, checked
//! the same way. `404 no_build` (nothing published for the target yet) is a
//! state of its own, not a failure. An answer without a patch that says one
//! is being made (`"patch_pending": true`) downloads nothing: the manager
//! asks again every [`update::PATCH_RETRY`] and downloads the whole file
//! only once the patch has been pending for [`update::PATCH_WAIT`].
//!
//! The build service isn't trusted with what a build is ([`vouch`]): every
//! install first fetches the build's signed manifest ([`crate::signed`],
//! `/web/{tool}/{version}/{tool}-build-manifest.txt` and its `.sig`), which
//! must verify with Stencil's release key, be this tool's, of the version
//! offered (stable, for the newest build) and list the answer's file for
//! this target; the file written (downloaded, copied or patched) must have
//! the manifest's size and SHA-256, never the answer's. Only a version asked
//! for by name ([`Root::install_pinned`]) older than the tool's signing
//! floor ([`Tool::floor`]), from before its builds were signed, installs
//! without one.
//!
//! The first install starts from the other omp the login shell's `PATH`
//! runs when that is a published build ([`Donor`]: a native executable
//! whose `omp --version` names a version whose build for this target, as
//! `GET /api/products/omp/versions/{version}/{target}` has it, is that very
//! file by SHA-256; Homebrew's and mise's are omp's release files, npm's and
//! bun's are scripts, a source checkout is neither). That version the
//! newest: the file is copied; older: the check names it (`from_version`)
//! and its patch is applied to that file, with the checks and the waiting
//! for a pending patch of an update. Any problem: the whole file. That
//! file is only ever read. The report says which it was ([`Via`]).
//!
//! A pinned install ([`Root::install_pinned`], what `tern cloud apply` needs
//! to resume a conversation with the omp that wrote it) puts one exact
//! version (`GET /api/products/omp/versions/{version}/{target}`) in
//! `versions` beside the managed build, leaving `bin/omp` alone; where Tern
//! runs no build yet it becomes the managed `bin/omp`.
//!
//! A desktop window whose user's shells find no `omp` at all, on a machine
//! where Tern doesn't manage omp, offers once to install it
//! ([`claim_offer`]; `view::managed` asks).
//!
//! Stopping removes what Tern made: the link or the `Path` entry, `bin`,
//! `manager.json` and the versions nothing runs. Any other omp stays as it
//! was.
//!
//! ABKit, the web engine of omp's browser and Tern's web views, is laid out
//! the same way, with `versions/<version>` a folder (the archive's `abkit/`
//! plus `VERSION`) and `~/.o2/lib/abkit` (absolute) where omp has `bin/omp`;
//! [`engine`] says how that link is made, taken over and removed.

mod engine;
mod global;
mod unpack;

use std::{
	cmp::Ordering,
	fs::{self, File},
	io::{self, BufWriter, Read as _},
	path::{Path, PathBuf},
	sync::atomic::{self, AtomicBool},
	time::{Duration, Instant},
};

pub use engine::Occupant;
use flume::{Receiver, RecvTimeoutError, Sender};
pub use global::{Origin, Other, packager};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stencil_encoding::hex;
use stencil_os::user::Env;
use stencil_thread::Wake;

use crate::{account, service, signed, update};

/// A product Tern installs and keeps up to date from the build service:
/// [`OMP`], [`OVNFS`] or [`ABKIT`].
#[derive(Debug)]
pub struct Tool {
	/// Its name: its product on the build service and its folder in Tern's
	/// (and a command's command).
	pub name:         &'static str,
	/// How the window names it.
	pub title:        &'static str,
	/// The executable it is known by (with `.exe` on Windows): a command's
	/// file, an engine's host, which every build must hold.
	pub exe:          &'static str,
	/// It leaves its own updates to Tern when `manager.json` is two folders
	/// up from its real path ([`Root::write_manager`]).
	manager_json:     bool,
	/// What copies already running do once a newer version is installed,
	/// when the window should say so.
	pub after_update: Option<&'static str>,
	/// What it is.
	pub kind:         Kind,
	/// Its signing floor ([`signed`]): a version asked for by name this old
	/// or newer installs only with a signed manifest.
	pub floor:        &'static str,
}

/// What a [`Tool`] is: how its versions are laid out and placed.
#[derive(Debug)]
pub enum Kind {
	/// One executable per version: `bin/<exe>` links to the current one,
	/// which goes first on panes' `PATH` ([`pane_path`]) and is linked for
	/// the user's shells ([`global`]).
	Command(Command),
	/// A folder per version, unpacked from an archive ([`unpack`]): the
	/// link at [`Engine::link`] under the home folder is its only placement
	/// ([`engine`]).
	Engine(Engine),
}

/// A [`Kind::Command`]'s particulars.
#[derive(Debug)]
pub struct Command {
	/// The arguments that make it print its version ([`run_version`]).
	version_args: &'static [&'static str],
	/// The version in that output.
	version_in:   fn(&[u8]) -> Option<String>,
	/// Its installer's folders (`~/.<name>`, `%LOCALAPPDATA%\<name>`) tell
	/// [`Origin::Installer`].
	installer:    bool,
	/// A window offers it once per machine ([`claim_offer`]).
	offered:      bool,
	/// Each version is a folder holding the executable under its own name
	/// ([`Tool::exe`]) rather than an executable named by the version: macOS
	/// names a process after its executable's real path. Not for a tool that
	/// looks for `manager.json` two folders up ([`Tool::manager_json`]), nor
	/// on Windows, which runs the copy in `bin`.
	own_folder:   bool,
}

/// A [`Kind::Engine`]'s particulars.
#[derive(Debug)]
pub struct Engine {
	/// Where its readers look, under the home folder.
	link: &'static [&'static str],
}

impl Tool {
	/// A command's particulars.
	const fn command(&self) -> Option<&Command> {
		match &self.kind {
			Kind::Command(command) => Some(command),
			Kind::Engine(_) => None,
		}
	}

	/// Its place in [`TOOLS`].
	pub fn slot(&self) -> usize {
		TOOLS
			.iter()
			.position(|tool| *tool == self)
			.unwrap_or_default()
	}
}

impl PartialEq for Tool {
	fn eq(&self, other: &Self) -> bool {
		self.name == other.name
	}
}

impl Eq for Tool {}

/// omp, the oh-my-pi coding agent's command line.
pub static OMP: Tool = Tool {
	name:         "omp",
	title:        "omp",
	exe:          if cfg!(windows) { "omp.exe" } else { "omp" },
	manager_json: true,
	after_update: None,
	floor:        signed::OMP_FLOOR,
	kind:         Kind::Command(Command {
		version_args: &["--version"],
		version_in:   crate::omp::version_in,
		installer:    true,
		offered:      true,
		own_folder:   false,
	}),
};

/// ovnfs, the copy-on-write checkouts agents work in (`crate::git`'s ovnfs
/// worktrees). Its builds are whole binaries, never patched; a running
/// ovnfs daemon stays on its version until `ovnfs restart`.
pub static OVNFS: Tool = Tool {
	name:         "ovnfs",
	title:        "ovnfs",
	exe:          if cfg!(windows) { "ovnfs.exe" } else { "ovnfs" },
	manager_json: false,
	after_update: Some("A running ovnfs daemon moves to a new version on ovnfs restart"),
	floor:        signed::OVNFS_FLOOR,
	kind:         Kind::Command(Command {
		version_args: &["version"],
		version_in:   ovnfs_version_in,
		installer:    false,
		offered:      false,
		own_folder:   cfg!(unix),
	}),
};

/// ABKit, the WebKit engine omp's browser and Tern's web views run: a
/// folder per version, linked at `~/.o2/lib/abkit`.
pub static ABKIT: Tool = Tool {
	name:         "abkit",
	title:        "ABKit",
	exe:          if cfg!(windows) {
		"ABHost.exe"
	} else {
		"ABHost"
	},
	manager_json: true,
	after_update: Some("Web views and omp's browser move to a new version when they start again"),
	floor:        signed::ABKIT_FLOOR,
	kind:         Kind::Engine(Engine { link: &[".o2", "lib", "abkit"] }),
};

/// How many tools Tern manages.
pub const COUNT: usize = 3;

/// Every tool Tern manages, commands in the order panes put their folders
/// on `PATH` ([`pane_path`]).
pub static TOOLS: [&Tool; COUNT] = [&OMP, &OVNFS, &ABKIT];

/// The release channel Tern follows.
const CHANNEL: &str = "stable";

/// `manager.json`: who manages the executables beside it.
const MANAGER_JSON: &str = r#"{"manager":"tern","name":"Tern"}"#;

/// How many versions [`prune`] keeps besides those running.
const KEEP: usize = 3;

/// The budget of a request to the build service.
const API_TIMEOUT: Duration = Duration::from_secs(30);

/// How long after the manager starts its first automatic check waits.
const FIRST_CHECK: Duration = Duration::from_secs(20);

/// How often the manager reads the shared state again.
const POLL: Duration = Duration::from_secs(10);

/// The least time between two automatic checks of one window.
const RETRY: Duration = Duration::from_mins(10);

// ------------------------------------------------------------------ layout

/// The folder Tern installs a tool in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
	/// The folder.
	dir:     PathBuf,
	/// The tool installed there.
	tool:    &'static Tool,
	/// The link to the version in use: a command's `bin/<exe>`, an engine's
	/// link under the home folder (`~/.o2/lib/abkit`).
	current: PathBuf,
}

impl Root {
	/// This user's for `tool`: the tool's name (`omp`) in the settings
	/// folder when `TERN_CONFIG_DIR` relocates it, else in Tern's state
	/// folder (`~/Library/Application Support/Tern`, `%LOCALAPPDATA%\Tern`),
	/// on Linux in its data folder (`$XDG_DATA_HOME/tern`).
	pub fn locate(tool: &'static Tool) -> Option<Self> {
		Self::locate_in(tool, Env::current())
	}

	/// [`Self::locate`] in `env`.
	fn locate_in(tool: &'static Tool, env: Env<'_>) -> Option<Self> {
		let tern = if env.path(crate::settings::CONFIG_DIR_ENV).is_some() {
			crate::settings::config_dir_in(env)
		} else if cfg!(target_os = "linux") {
			Self::data_home(env).map(|dir| dir.join("tern"))
		} else {
			env.state_dir("Tern")
		};
		Some(Self::at(tool, tern?.join(tool.name), &env.home()?))
	}

	/// `$XDG_DATA_HOME` ([`Env::data_home`]).
	#[cfg(target_os = "linux")]
	fn data_home(env: Env<'_>) -> Option<PathBuf> {
		env.data_home()
	}

	/// Never asked off Linux.
	#[cfg(not(target_os = "linux"))]
	const fn data_home(_: Env<'_>) -> Option<PathBuf> {
		None
	}

	/// `tool`'s root at `dir`, for the user whose home folder is `home`
	/// (where an engine is linked).
	pub fn at(tool: &'static Tool, dir: PathBuf, home: &Path) -> Self {
		let current = match &tool.kind {
			Kind::Command(_) => dir.join("bin").join(tool.exe),
			Kind::Engine(engine) => engine
				.link
				.iter()
				.fold(home.to_path_buf(), |at, part| at.join(part)),
		};
		Self { dir, tool, current }
	}

	/// The tool installed here.
	pub const fn tool(&self) -> &'static Tool {
		self.tool
	}

	/// The folder.
	pub fn dir(&self) -> &Path {
		&self.dir
	}

	/// `bin`, which goes first on `PATH`.
	pub fn bin(&self) -> PathBuf {
		self.dir.join("bin")
	}

	/// The link to the version in use: `bin/omp`, the command, or
	/// `~/.o2/lib/abkit`, the engine.
	pub fn current(&self) -> &Path {
		&self.current
	}

	/// Installs omp `version` exactly from the build service
	/// ([`service::build_url`]) for this machine's target, beside the build
	/// `bin/omp` runs (which stays), or as `bin/omp` when Tern runs none
	/// here yet; its executable (an engine's folder).
	///
	/// # Errors
	/// No such build for this target, or the download or install failed.
	pub fn install_pinned(&self, version: &str) -> Result<PathBuf, String> {
		pin(self, &service::build_url(), service::target(), version, &running_from())
	}

	/// `versions`.
	fn versions(&self) -> PathBuf {
		self.dir.join("versions")
	}

	/// `version` in `versions`: a command's executable or the folder it is in
	/// ([`Command::own_folder`]), an engine's folder.
	fn entry(&self, version: &str) -> PathBuf {
		let name = if cfg!(windows) && matches!(self.tool.kind, Kind::Command(_)) {
			format!("{version}.exe")
		} else {
			version.to_owned()
		};
		self.versions().join(name)
	}

	/// What the current link leads to for `version`: a command's executable,
	/// an engine's folder. A version Tern 1.0.7 or older installed as a bare
	/// file is run as it is: a daemon may be running from it.
	fn target(&self, version: &str) -> PathBuf {
		let entry = self.entry(version);
		match &self.tool.kind {
			Kind::Command(command) if command.own_folder && !entry.is_file() => {
				entry.join(self.tool.exe)
			},
			_ => entry,
		}
	}

	/// Whether `version` is complete in `versions`: a command's executable
	/// is there, an engine's folder holds its host (a folder appears by one
	/// rename, complete).
	fn has(&self, version: &str) -> bool {
		match self.tool.kind {
			Kind::Command(_) => self.target(version).is_file(),
			Kind::Engine(_) => self.entry(version).join(self.tool.exe).is_file(),
		}
	}

	/// Whether the current link leads to `version`: a command's `bin/omp`
	/// runs it (on Windows a copy: that it is there), an engine's link
	/// points at its folder.
	fn placed(&self, version: &str) -> bool {
		match self.tool.kind {
			Kind::Command(_) => self.current.is_file(),
			Kind::Engine(_) => engine::points_at(self, &self.entry(version)),
		}
	}

	/// The version `name`, an entry in `versions`, holds; `None` for
	/// anything else there (staged downloads are dotfiles).
	fn version_of<'a>(&self, name: &'a str) -> Option<&'a str> {
		let version = if cfg!(windows) && matches!(self.tool.kind, Kind::Command(_)) {
			name.strip_suffix(".exe")?
		} else {
			name
		};
		plain(version).then_some(version)
	}

	/// Writes `manager.json` unless it is there, for a tool that reads it
	/// ([`Tool::manager_json`]).
	fn write_manager(&self) -> io::Result<()> {
		if !self.tool.manager_json {
			return Ok(());
		}
		let path = self.dir.join("manager.json");
		if fs::read(&path).is_ok_and(|bytes| bytes == MANAGER_JSON.as_bytes()) {
			return Ok(());
		}
		fs::create_dir_all(&self.dir)?;
		let tmp = self
			.dir
			.join(format!(".manager.json.{}", std::process::id()));
		fs::write(&tmp, MANAGER_JSON)?;
		fs::rename(&tmp, path)
	}

	/// The shared state; a missing or unreadable file is none (Tern
	/// doesn't manage omp).
	fn load(&self) -> State {
		let bytes = match fs::read(self.dir.join("state.json")) {
			Ok(bytes) => bytes,
			Err(error) => {
				if error.kind() != io::ErrorKind::NotFound {
					tracing::warn!(tool = self.tool.name, error = %error, "cannot read tool state");
				}
				return State::default();
			},
		};
		serde_json::from_slice(&bytes)
			.inspect_err(|error| {
				tracing::warn!(
					tool = self.tool.name,
					line = error.line(),
					column = error.column(),
					"cannot decode tool state"
				);
			})
			.unwrap_or_default()
	}

	/// Replaces the shared state (a rename: readers never see half).
	fn save(&self, state: &State) -> io::Result<()> {
		fs::create_dir_all(&self.dir)?;
		let tmp = self.dir.join(format!(".state.json.{}", std::process::id()));
		fs::write(&tmp, serde_json::to_vec_pretty(state).map_err(io::Error::other)?)?;
		fs::rename(&tmp, self.dir.join("state.json"))
	}

	/// Opens lock file `name`, creating the folder.
	fn lock_file(&self, name: &str) -> io::Result<File> {
		fs::create_dir_all(&self.dir)?;
		File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(self.dir.join(name))
	}

	/// Holds lock `name` until dropped, once whoever holds it lets go.
	fn lock(&self, name: &str) -> io::Result<File> {
		let file = self.lock_file(name)?;
		file.lock()?;
		Ok(file)
	}

	/// Lock `name` when nobody holds it.
	fn try_lock(&self, name: &str) -> Option<File> {
		let file = self.lock_file(name).ok()?;
		file.try_lock().ok()?;
		Some(file)
	}

	/// Changes the shared state under the state lock.
	fn update(&self, change: impl FnOnce(&mut State)) -> io::Result<State> {
		let _lock = self.lock(STATE_LOCK)?;
		let mut state = self.load();
		change(&mut state);
		self.save(&state)?;
		Ok(state)
	}
}

/// Guards `state.json` while it changes.
const STATE_LOCK: &str = "state.lock";

/// Held while a window checks, installs or stops managing.
const CHECK_LOCK: &str = "check.lock";

/// What Tern's windows share, in `state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
	/// The user asked Tern to manage omp (and hasn't asked it to stop).
	#[serde(default)]
	managed:    bool,
	/// Unix seconds of the last check that got an answer.
	#[serde(default)]
	checked:    u64,
	/// That answer was `no_build`: nothing published for this target.
	#[serde(default)]
	no_build:   bool,
	/// The build `bin/omp` runs.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	installed:  Option<Installed>,
	/// The command-line link Tern made (macOS, Linux), or an engine's link
	/// ([`Root::current`]) once it pointed at the build installed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	link:       Option<PathBuf>,
	/// Tern put `bin` on the user's `Path` (Windows).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	path_entry: bool,
	/// A window showed the first-time offer to install omp ([`claim_offer`]):
	/// it never shows again on this machine, whatever the answer.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	offered:    bool,
	/// The newer version whose patch the build service is still making
	/// ([`update::patch_wait`]).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	waiting:    Option<update::PatchWait>,
}

impl State {
	/// Whether a window checks at `now` (Unix seconds) on its schedule: Tern
	/// manages omp, and the last check is [`update::CHECK_EVERY`] old or an
	/// update waits for its patch, when scheduled checks are on (`auto`);
	/// off, only to go on with an update waiting for its patch that the
	/// user's Check for updates found (`asked`).
	const fn due(&self, now: u64, auto: bool, asked: bool) -> bool {
		let scheduled = auto || (asked && self.waiting.is_some());
		scheduled
			&& self.managed
			&& (self.waiting.is_some() || now.abs_diff(self.checked) >= update::CHECK_EVERY.as_secs())
	}

	/// How long a window waits at `now` (Unix seconds) after a check before
	/// the next one: a patch's [`update::PATCH_RETRY`] while one is pending,
	/// else [`RETRY`]. A wait older than [`update::PATCH_WAIT`] stays saved
	/// when the whole download that ended it failed: that is a failed check
	/// like any other.
	fn retry(&self, now: u64) -> Duration {
		if self
			.waiting
			.as_ref()
			.is_some_and(|wait| now.saturating_sub(wait.since) < update::PATCH_WAIT.as_secs())
		{
			update::PATCH_RETRY
		} else {
			RETRY
		}
	}
}

/// What the first-time offer asks ([`offer_for`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferKind {
	/// The user's shells find no omp: install it.
	Install,
	/// They run an omp from `Source`: let Tern keep omp up to date (that
	/// one stays as it is).
	Takeover(Source),
}

/// How the omp a takeover leaves alone was installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// Homebrew.
	Homebrew,
	/// mise.
	Mise,
	/// A global npm (or pnpm) package.
	Npm,
	/// A global bun package.
	Bun,
	/// omp's installer (`~/.omp`).
	Installer,
	/// Anything else: the executable at this path (as the `PATH` has it).
	Binary(PathBuf),
}

/// What to offer once per machine, if anything: nothing while Tern manages
/// omp, once a window has offered it, or while the login shell hasn't said
/// what its `PATH` runs (`on_path: None`). With no `omp` on it, installing
/// it; with one installed by a package manager Tern can stand beside
/// (Homebrew, mise, npm, bun), omp's installer or as a plain executable
/// (`other`, the first one on the `PATH`), managing it. A source checkout
/// (a development install) and a Nix or Guix store's omp get nothing.
fn offer_for(state: &State, on_path: Option<bool>, other: Option<&Other>) -> Option<OfferKind> {
	if state.managed || state.offered {
		return None;
	}
	if !on_path? {
		return Some(OfferKind::Install);
	}
	let other = other.filter(|other| other.checkout.is_none())?;
	let source = match other.origin {
		Origin::Homebrew => Source::Homebrew,
		Origin::Mise => Source::Mise,
		Origin::Npm => Source::Npm,
		Origin::Bun => Source::Bun,
		Origin::Installer => Source::Installer,
		Origin::Other => Source::Binary(other.path.clone()),
		Origin::NixStore | Origin::Checkout => return None,
	};
	Some(OfferKind::Takeover(source))
}

/// Claims the first-time offer for this window when [`offer_for`] has one:
/// marks it shown in the state under the state lock (one window of all
/// shows it, one offer per machine whatever its kind), as it is handed to
/// the window, which shows it at once.
fn claim_offer(root: &Root, on_path: Option<bool>, other: Option<&Other>) -> Option<OfferKind> {
	if !root.tool.command().is_some_and(|command| command.offered) {
		return None;
	}
	offer_for(&root.load(), on_path, other)?;
	let mut claimed = None;
	let saved = root.update(|state| {
		claimed = offer_for(state, on_path, other);
		state.offered |= claimed.is_some();
	});
	if let Err(error) = saved {
		tracing::warn!(tool = root.tool.name, error = %error, "cannot record the offer");
		return None;
	}
	claimed
}

/// A build in `versions` that `bin/omp` (an engine's link) leads to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
	/// Its version.
	pub version: String,
	/// Its file's SHA-256 (an engine's archive), lowercase hex.
	pub sha256:  String,
	/// How it got into `versions`; `None` when a checked copy was there
	/// already.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub via:     Option<Via>,
}

/// How an install got its executable ([`install`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub enum Via {
	/// Downloaded whole.
	Download,
	/// Made with a patch from the build before it: Tern's own, or (`from`)
	/// another install's ([`Donor`]).
	Patch {
		/// The other install whose executable was the patch's base.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		from: Option<Theirs>,
	},
	/// Copied from another install of the same build ([`Donor`]).
	Copy {
		/// That install.
		from: Theirs,
	},
}

/// Another install of omp a build came from ([`Via`]); its file is only
/// ever read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Theirs {
	/// Its `omp`, as the login shell's `PATH` has it.
	pub path:   PathBuf,
	/// How it was installed.
	pub origin: Origin,
}

// ---------------------------------------------------------------- versions

/// Whether `version` may name a file: letters, digits, `.`, `-`, `+` and
/// `_`, not starting with a dot.
pub(crate) fn plain(version: &str) -> bool {
	!version.is_empty()
		&& !version.starts_with('.')
		&& version
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

/// Orders two versions as semver does (`1.10.0` after `1.9.0`, a release
/// after its pre-releases, build metadata ignored); parts that aren't
/// numbers compare as text.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
	/// The version without build metadata, split at its pre-release.
	fn parts(version: &str) -> (&str, Option<&str>) {
		let version = version.split_once('+').map_or(version, |(v, _)| v);
		version
			.split_once('-')
			.map_or((version, None), |(core, pre)| (core, Some(pre)))
	}
	/// Two dot-separated identifiers: numbers by value and before text.
	fn identifier(a: &str, b: &str) -> Ordering {
		match (a.parse::<u64>(), b.parse::<u64>()) {
			(Ok(a), Ok(b)) => a.cmp(&b),
			(Ok(_), Err(_)) => Ordering::Less,
			(Err(_), Ok(_)) => Ordering::Greater,
			(Err(_), Err(_)) => a.cmp(b),
		}
	}
	let ((core_a, pre_a), (core_b, pre_b)) = (parts(a), parts(b));
	let (mut xs, mut ys) = (core_a.split('.'), core_b.split('.'));
	loop {
		match (xs.next(), ys.next()) {
			(None, None) => break,
			(x, y) => match identifier(x.unwrap_or("0"), y.unwrap_or("0")) {
				Ordering::Equal => {},
				other => return other,
			},
		}
	}
	match (pre_a, pre_b) {
		(None, None) => Ordering::Equal,
		(None, Some(_)) => Ordering::Greater,
		(Some(_), None) => Ordering::Less,
		(Some(a), Some(b)) => {
			let (mut xs, mut ys) = (a.split('.'), b.split('.'));
			loop {
				match (xs.next(), ys.next()) {
					(None, None) => return Ordering::Equal,
					(None, Some(_)) => return Ordering::Less,
					(Some(_), None) => return Ordering::Greater,
					(Some(x), Some(y)) => match identifier(x, y) {
						Ordering::Equal => {},
						other => return other,
					},
				}
			}
		},
	}
}

// ----------------------------------------------------------------- service

/// The build service's answer for a target: the newest stable build's
/// executable and a short-lived link to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
	/// The tool's version.
	pub(crate) version:       String,
	/// The executable's size in bytes.
	pub(crate) size:          u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256:        String,
	/// A short-lived link to it.
	pub(crate) download:      String,
	/// A patch from the version named as installed, when the build service
	/// has one ready.
	pub(crate) patch:         Option<FilePatch>,
	/// No patch yet, but the build service is making one
	/// (`"patch_pending": true`): the update waits for it
	/// ([`update::patch_wait`]).
	pub(crate) patch_pending: bool,
	/// The file's name (in the build's manifest).
	pub(crate) name:          String,
}

/// A `file` patch: the offered executable from the installed one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FilePatch {
	/// The SHA-256 of the executable it applies to.
	pub(crate) from_sha256: String,
	/// Its size in bytes.
	pub(crate) size:        u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256:      String,
	/// A short-lived link to it.
	pub(crate) url:         String,
}

/// `GET /api/products/{tool}/latest/{target}`'s body.
#[derive(Deserialize)]
struct Latest {
	build:         LatestBuild,
	file:          LatestFile,
	download:      String,
	/// Read apart ([`LatestPatch`]): a patch Tern can't use is no reason to
	/// refuse the build.
	#[serde(default)]
	patch:         Option<serde_json::Value>,
	/// The patch from the version named as installed is queued or being
	/// made.
	#[serde(default)]
	patch_pending: bool,
}

/// The build in [`Latest`].
#[derive(Deserialize)]
struct LatestBuild {
	version: String,
}

/// The file in [`Latest`].
#[derive(Deserialize)]
struct LatestFile {
	name:   String,
	size:   u64,
	sha256: String,
}

/// The patch in [`Latest`].
#[derive(Deserialize)]
struct LatestPatch {
	format:      String,
	from_sha256: String,
	size:        u64,
	sha256:      String,
	url:         String,
}

/// The `file` patch in `patch`, when it is one Tern can use.
fn parse_patch(patch: serde_json::Value) -> Option<FilePatch> {
	let patch: LatestPatch = serde_json::from_value(patch)
		.inspect_err(|error| tracing::warn!(error = %error, "ignoring the update's patch"))
		.ok()?;
	let (from_sha256, sha256) =
		(patch.from_sha256.to_ascii_lowercase(), patch.sha256.to_ascii_lowercase());
	(patch.format == "file" && update::is_sha256(&from_sha256) && update::is_sha256(&sha256))
		.then_some(FilePatch { from_sha256, size: patch.size, sha256, url: patch.url })
}

/// Reads the build service's answer for `tool`, refusing a version that
/// couldn't name a file in `versions`.
fn parse_offer(tool: &Tool, body: &[u8]) -> Result<Offer, String> {
	let name = tool.name;
	let latest: Latest = serde_json::from_slice(body).map_err(|e| {
		stencil_i18n::tr!(
			"cli.managed.the_build_service_s_answer_is_not",
			name = stencil_i18n::Arg::display(&name),
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	if !plain(&latest.build.version) {
		return Err(stencil_i18n::tr!(
			"cli.managed.the_build_service_named_an_version_tern",
			name = stencil_i18n::Arg::display(&name),
		));
	}
	let sha256 = latest.file.sha256.to_ascii_lowercase();
	if !update::is_sha256(&sha256) {
		return Err(stencil_i18n::tr!(
			"cli.managed.the_build_service_sent_no_sha_for",
			name = stencil_i18n::Arg::display(&name),
		));
	}
	Ok(Offer {
		version: latest.build.version,
		size: latest.file.size,
		sha256,
		download: latest.download,
		patch_pending: latest.patch.is_none() && latest.patch_pending,
		patch: latest.patch.and_then(parse_patch),
		name: latest.file.name,
	})
}

/// What Tern says of `tool` `version`, refused for `why`.
fn unsigned(tool: &Tool, version: &str, why: &signed::Refusal) -> String {
	tracing::warn!(tool = tool.name, version, reason = %why, "build not signed by Stencil");
	stencil_i18n::tr!(
		"cli.managed.isn_t_signed_by_stencil",
		name = stencil_i18n::Arg::display(&tool.title),
		version = stencil_i18n::Arg::display(&version),
		why = stencil_i18n::Arg::display(why),
	)
}

/// How an install asked the build service for its build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked<'a> {
	/// The newest stable build (an update, a first install).
	Latest,
	/// This version, by name (a pinned install).
	Exact(&'a str),
}

/// `offer` from the build service at `base` as its signed manifest has it
/// ([`signed::signed`]): the manifest must be `tool`'s, of the version
/// offered (the one `asked` for by name; stable for the newest) and list the
/// answer's file for this target, whose size and SHA-256 the returned offer
/// takes from it. A patch no smaller than that file is dropped (it saves
/// nothing). A version asked for by name below the tool's signing floor
/// ([`Tool::floor`]) without a manifest is taken as answered.
///
/// # Errors
/// Why the build isn't installed, to show.
fn vouch(tool: &Tool, base: &str, offer: &Offer, asked: Asked<'_>) -> Result<Offer, String> {
	let wanted = signed::Wanted {
		product: tool.name,
		version: match asked {
			Asked::Latest => &offer.version,
			Asked::Exact(version) => version,
		},
		stable:  asked == Asked::Latest,
		target:  service::target(),
		name:    &offer.name,
	};
	if offer.version != wanted.version {
		let why = signed::Refusal::Version {
			expected: wanted.version.to_owned(),
			found:    offer.version.clone(),
		};
		return Err(unsigned(tool, &offer.version, &why));
	}
	let file = match signed::signed(base, wanted) {
		Ok(signed) => signed.file,
		Err(signed::Refusal::Absent)
			if matches!(asked, Asked::Exact(_)) && !signed::required(&offer.version, tool.floor) =>
		{
			tracing::info!(
				tool = tool.name,
				version = %offer.version,
				floor = tool.floor,
				"unsigned version from before the signing floor taken"
			);
			return Ok(offer.clone());
		},
		Err(why) => return Err(unsigned(tool, &offer.version, &why)),
	};
	let mut signed = offer.clone();
	signed.patch = signed.patch.filter(|patch| patch.size < file.size);
	signed.size = file.size;
	signed.sha256 = file.sha256;
	Ok(signed)
}

/// Asks `base` for the newest stable `tool` for `target`; `None` when it has
/// none (`404 no_build`). With `from_version`, the version installed (or
/// another install's, [`Donor`]), the answer carries a patch from it when
/// the build service has one ready.
pub(crate) fn latest(
	tool: &Tool,
	base: &str,
	target: &str,
	from_version: Option<&str>,
) -> Result<Option<Offer>, String> {
	let url = format!("{base}/api/products/{}/latest/{target}", tool.name);
	let channel = ("channel", CHANNEL);
	match from_version.filter(|v| plain(v)) {
		Some(version) => ask(tool, base, &url, &[channel, ("from_version", version)]),
		None => ask(tool, base, &url, &[channel]),
	}
}

/// Asks `base` for `tool` `version`'s build for `target`; `None` when it has
/// none (`404 no_build`).
fn published(
	tool: &Tool,
	base: &str,
	target: &str,
	version: &str,
) -> Result<Option<Offer>, String> {
	if !plain(version) {
		return Ok(None);
	}
	ask(tool, base, &format!("{base}/api/products/{}/versions/{version}/{target}", tool.name), &[])
}

/// Whether the build service took `version` of `tool` back: it answers
/// `404 no_build` for this target. An installed build it took back (a bad
/// or forged release, yanked) gives way to the newest build even though
/// that is older. A version that can't be asked about, or no clear answer,
/// says no: the installed build stays.
fn yanked(tool: &Tool, base: &str, version: &str) -> bool {
	plain(version) && matches!(published(tool, base, service::target(), version), Ok(None))
}

/// `GET url` with `query` (each value percent-encoded: a version's `+`
/// would read as a space) of the build service at `base`: its build of
/// `tool`, or `None` for `404 no_build`.
fn ask(
	tool: &Tool,
	base: &str,
	url: &str,
	query: &[(&str, &str)],
) -> Result<Option<Offer>, String> {
	let mut response = service::build_http_agent(url, Some(API_TIMEOUT))
		.get(url)
		.query_pairs(query.iter().copied())
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON)
		.call()
		.map_err(|e| {
			stencil_i18n::tr!(
				"cli.managed.could_not_reach",
				base = stencil_i18n::Arg::display(&base),
				e = stencil_i18n::Arg::display(&e),
			)
		})?;
	let status = response.status().as_u16();
	let body = response.body_mut().read_to_vec().map_err(|e| {
		stencil_i18n::tr!(
			"cli.managed.could_not_read_the_answer_from",
			base = stencil_i18n::Arg::display(&base),
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	match status {
		200 => parse_offer(tool, &body).map(Some),
		404 => Ok(None),
		_ => Err(stencil_i18n::tr!(
			"cli.managed.the_build_service_answered",
			status = stencil_i18n::Arg::display(&status),
		)),
	}
}

// ------------------------------------------------------------ installation

/// The SHA-256 of the file at `path`, lowercase hex.
fn sha256_file(path: &Path) -> io::Result<String> {
	let mut file = File::open(path)?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0; 256 * 1024];
	loop {
		let n = file.read(&mut buf)?;
		if n == 0 {
			return Ok(hex::encode(&hasher.finalize()));
		}
		hasher.update(&buf[..n]);
	}
}

/// A writer that hashes what it writes.
struct Hashing<W> {
	/// Where the bytes go.
	inner:  W,
	/// What they hash to so far.
	hasher: Sha256,
}

impl<W: io::Write> io::Write for Hashing<W> {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		let n = self.inner.write(buf)?;
		self.hasher.update(&buf[..n]);
		Ok(n)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.inner.flush()
	}
}

/// Finishes `out`, `size` bytes written to a staged executable, and checks
/// them against `offer`'s size and SHA-256.
fn written(out: Hashing<BufWriter<File>>, size: u64, offer: &Offer) -> Result<(), String> {
	let io = |e: io::Error| e.to_string();
	let Hashing { inner, hasher } = out;
	let file = inner.into_inner().map_err(|e| e.into_error().to_string())?;
	file.sync_all().map_err(io)?;
	if size != offer.size || hex::encode(&hasher.finalize()) != offer.sha256 {
		return Err(
			stencil_i18n::tr!("cli.managed.the_executable_made_doesn_t_match_its").into_owned(),
		);
	}
	Ok(())
}

/// A writer to `staged`, hashing what it writes.
fn staging(staged: &Path) -> io::Result<Hashing<BufWriter<File>>> {
	Ok(Hashing { inner: BufWriter::new(File::create(staged)?), hasher: Sha256::new() })
}

// -------------------------------------------------------------- takeover

/// How long another install's `omp --version` may take: a fraction of a
/// second, but macOS checks an executable that never ran before first
/// (seconds for omp's).
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Another install's executable of a published build: what Tern's first
/// install copies (the same version) or patches (an older one) instead of
/// downloading the whole file. Only ever read: never changed, moved or
/// deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Donor {
	/// The file the other `omp` resolves to (links resolved).
	file:    PathBuf,
	/// Its version (`omp --version`).
	version: String,
	/// Its SHA-256, which the build service publishes for that version.
	sha256:  String,
	/// The install, as the report names it.
	theirs:  Theirs,
}

/// Whether `file` starts as this platform's executables do (Mach-O, ELF,
/// PE): omp's release build is one, an npm or bun package's `omp` (a
/// script) isn't.
fn native(file: &Path) -> bool {
	let mut magic = [0u8; 4];
	if File::open(file)
		.and_then(|mut f| f.read_exact(&mut magic))
		.is_err()
	{
		return false;
	}
	if cfg!(target_vendor = "apple") {
		// 64-bit Mach-O (little-endian), or a universal binary.
		matches!(magic, [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe])
	} else if cfg!(windows) {
		magic.starts_with(b"MZ")
	} else {
		magic == *b"\x7fELF"
	}
}

/// The version in `ovnfs version`'s output (`ovnfs v0.2.3 go1.26.3
/// darwin/arm64`) as the build service names it (`0.2.3`); `None` for a
/// build of a clone (`(devel)`).
pub fn ovnfs_version_in(out: &[u8]) -> Option<String> {
	let text = String::from_utf8_lossy(out);
	let mut words = text.split_whitespace();
	(words.next() == Some("ovnfs"))
		.then(|| words.next())
		.flatten()
		.and_then(|tag| tag.strip_prefix('v'))
		.filter(|version| plain(version))
		.map(str::to_owned)
}

/// What `<file>` says its version is when asked as `tool`'s are
/// ([`Command::version_args`]), within [`VERSION_TIMEOUT`].
fn run_version(tool: &Tool, file: &Path) -> Option<String> {
	let asked = tool.command()?;
	let mut command = std::process::Command::new(file);
	command.args(asked.version_args);
	let out = stencil_os::bounded::output(command, None, Instant::now() + VERSION_TIMEOUT, 4096)
		.inspect_err(|e| {
			tracing::debug!(tool = tool.name, error = ?e, "other install's version unknown");
		})
		.ok()?;
	(asked.version_in)(&out)
}

/// The other install of `tool` (`other`, the first on the login shell's
/// `PATH`) when it is a published build's executable for `target`: a native
/// executable whose version (asked through `version`) names a version
/// whose build at `base` is that very file (size and SHA-256).
fn donor(
	tool: &Tool,
	base: &str,
	target: &str,
	other: &Other,
	version: fn(&Tool, &Path) -> Option<String>,
) -> Option<Donor> {
	if other.checkout.is_some() {
		return None;
	}
	let file = fs::canonicalize(&other.path).ok()?;
	if !fs::metadata(&file).is_ok_and(|meta| meta.is_file()) || !native(&file) {
		return None;
	}
	let found = version(tool, &file)?;
	let build = published(tool, base, target, &found)
		.inspect_err(|why| {
			tracing::debug!(tool = tool.name, reason = %why, "cannot look up the other install");
		})
		.ok()??;
	if !fs::metadata(&file).is_ok_and(|meta| meta.len() == build.size) {
		return None;
	}
	let sha256 = sha256_file(&file).ok().filter(|sha| *sha == build.sha256)?;
	tracing::info!(
		tool = tool.name,
		path = %file.display(),
		version = %found,
		"other install is a published build"
	);
	Some(Donor {
		file,
		version: found,
		sha256,
		theirs: Theirs { path: other.path.clone(), origin: other.origin },
	})
}

/// What an install may start from rather than the whole download: Tern's
/// build installed, or another install's ([`Donor`]).
struct Base<'a> {
	/// The executable, only read.
	file:   PathBuf,
	/// Its SHA-256 (what the state or the build service says it is).
	sha256: &'a str,
	/// The other install it belongs to; `None`: Tern's own.
	theirs: Option<&'a Theirs>,
}

/// Copies `from` (another install's executable, only read) to `staged`,
/// checked against `offer`'s size and SHA-256.
fn copy_checked(from: &Path, offer: &Offer, staged: &Path) -> Result<(), String> {
	let io = |e: io::Error| e.to_string();
	let mut out = staging(staged).map_err(io)?;
	let size = io::copy(&mut File::open(from).map_err(io)?, &mut out).map_err(io)?;
	written(out, size, offer)
}

// ------------------------------------------------------------- installing

/// Installs `offer`, the newest build on the build service at `service`, as
/// its signed manifest has it ([`vouch`]), in `root` from `base` (the build
/// installed or another install's, if any): `manager.json` first, the
/// executable into
/// `versions` (unless a checked copy is there already) copied from `base`
/// when it is that build, from its patch when `base` is the patch's base,
/// else downloaded whole (an engine's archive unpacked, [`unpack`]), then
/// `bin/omp` switched to it ([`switch`]; `running` says what runs from an
/// engine's path a takeover would move). Reports bytes received and
/// expected to `progress`.
///
/// # Errors
/// The build isn't signed by Stencil, the download failed or didn't match
/// its size and SHA-256, or a file couldn't be written.
fn install(
	root: &Root,
	service: &str,
	offer: &Offer,
	base: Option<&Base<'_>>,
	running: &dyn Fn(&Path) -> bool,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<Installed, String> {
	let tool = root.tool.name;
	let _span = tracing::debug_span!("tool_install", tool, version = %offer.version).entered();
	let offer = &vouch(root.tool, service, offer, Asked::Latest)?;
	let via = fetch(root, offer, base, progress)?;
	switch(root, &offer.version, running)
		.map_err(|e| format!("{}: {e}", root.current().display()))?;
	tracing::info!(tool, version = %offer.version, "tool installed");
	Ok(Installed { version: offer.version.clone(), sha256: offer.sha256.clone(), via })
}

/// Puts `offer`'s executable in `versions` as [`install`] does, without
/// touching `bin/omp`: how it got there, `None` when a checked copy was
/// there already.
///
/// # Errors
/// As [`install`]'s.
fn fetch(
	root: &Root,
	offer: &Offer,
	base: Option<&Base<'_>>,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<Option<Via>, String> {
	let fail = |what: &Path, e: io::Error| format!("{}: {e}", what.display());
	root.write_manager().map_err(|e| fail(root.dir(), e))?;
	let versions = root.versions();
	fs::create_dir_all(&versions).map_err(|e| fail(&versions, e))?;
	match root.tool.kind {
		Kind::Command(_) => fetch_file(root, offer, base, progress),
		Kind::Engine(_) => unpack::fetch(root, offer, progress),
	}
}

/// [`fetch`] of a command: its executable copied from `base` when it is
/// that build, made from its patch when `base` is the patch's base, else
/// downloaded whole.
fn fetch_file(
	root: &Root,
	offer: &Offer,
	base: Option<&Base<'_>>,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<Option<Via>, String> {
	let fail = |what: &Path, e: io::Error| format!("{}: {e}", what.display());
	let versions = root.versions();
	let file = root.target(&offer.version);
	let there = fs::metadata(&file).is_ok_and(|meta| meta.len() == offer.size)
		&& sha256_file(&file).is_ok_and(|sha| sha == offer.sha256);
	let mut via = None;
	if !there {
		let staged = versions.join(format!(".{}.part-{}", offer.version, std::process::id()));
		let _ = fs::remove_file(&staged);
		let reused = base.and_then(|base| {
			let made = match base.theirs {
				Some(theirs) if base.sha256 == offer.sha256 => {
					copy_checked(&base.file, offer, &staged).map(|()| Via::Copy { from: theirs.clone() })
				},
				theirs => {
					let patch = offer.patch.as_ref()?;
					apply_patch(root, offer, patch, &base.file, &staged, progress)
						.map(|()| Via::Patch { from: theirs.cloned() })
				},
			};
			made
				.inspect_err(|why| {
					tracing::warn!(tool = root.tool.name, reason = %why, "base unusable; downloading");
				})
				.ok()
		});
		via = Some(if let Some(via) = reused {
			via
		} else {
			update::download(&offer.download, offer.size, &offer.sha256, &staged, progress)
				.inspect_err(|_| {
					let _ = fs::remove_file(&staged);
				})?;
			Via::Download
		});
		// Executable by everyone, writable by its owner (0755); Windows runs
		// any `.exe`.
		#[cfg(unix)]
		let ready = {
			use std::os::unix::fs::PermissionsExt as _;
			fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
		};
		#[cfg(not(unix))]
		let ready: io::Result<()> = Ok(());
		ready
			.and_then(|()| file.parent().map_or(Ok(()), fs::create_dir_all))
			.and_then(|()| fs::rename(&staged, &file))
			.map_err(|e| {
				let _ = fs::remove_file(&staged);
				fail(&file, e)
			})?;
	}
	Ok(via)
}

/// Installs omp `version` exactly (`GET /api/products/omp/versions/
/// {version}/{target}` at `base`, checked as every install is) into
/// `versions`, under the check lock, and returns its executable. `bin/omp`
/// stays as it is when Tern runs another build already; on a machine where
/// Tern runs none, the pinned build becomes the managed `bin/omp`.
///
/// # Errors
/// The version can't name a file, the build service has no build of it for
/// `target`, or the install failed ([`install`]).
fn pin(
	root: &Root,
	base: &str,
	target: &str,
	version: &str,
	running: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
	let tool = root.tool.name;
	let _span = tracing::debug_span!("tool_pin", tool, version).entered();
	if !plain(version) {
		return Err(stencil_i18n::tr!(
			"cli.managed.version_can_t_be_installed",
			tool = stencil_i18n::Arg::display(&tool),
			version_formatted = format!("{:?}", version),
		));
	}
	let lock_error = |e: io::Error| format!("{}: {e}", root.dir().display());
	let _lock = root.lock(CHECK_LOCK).map_err(lock_error)?;
	let offer = published(root.tool, base, target, version)?.ok_or_else(|| {
		stencil_i18n::tr!(
			"cli.managed.has_no_build_for",
			tool = stencil_i18n::Arg::display(&tool),
			version = stencil_i18n::Arg::display(&version),
			target = stencil_i18n::Arg::display(&target),
		)
	})?;
	let state = root.load();
	let current = state
		.installed
		.as_ref()
		.filter(|i| root.has(&i.version) && root.placed(&i.version));
	let offer = vouch(root.tool, base, &offer, Asked::Exact(version))?;
	// A version's answer carries no patch: the file comes whole (or is
	// there already).
	let via = fetch(root, &offer, None, &mut |_, _| {})?;
	if current.is_none() {
		switch(root, &offer.version, running)
			.map_err(|e| format!("{}: {e}", root.current().display()))?;
		root
			.update(|state| {
				state.managed = true;
				state.installed = Some(Installed {
					version: offer.version.clone(),
					sha256: offer.sha256.clone(),
					via,
				});
			})
			.map_err(lock_error)?;
	}
	tracing::info!(tool, version, managed = current.is_none(), "pinned version installed");
	Ok(root.target(&offer.version))
}

/// Makes `offer`'s executable at `staged` from `old` (an executable, only
/// read) and `patch` (downloaded beside it, gone after), checked against the
/// patch's size and SHA-256 before and the file's after.
fn apply_patch(
	root: &Root,
	offer: &Offer,
	patch: &FilePatch,
	old: &Path,
	staged: &Path,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
	// The executable on disk, not what the state or the build service says
	// it is.
	let base = sha256_file(old).map_err(|e| format!("{}: {e}", old.display()))?;
	if base != patch.from_sha256 {
		return Err(stencil_i18n::tr!(
			"cli.managed.the_at_hand_isn_t_the_patch",
			value_1 = stencil_i18n::Arg::display(&root.tool.name),
		));
	}
	let file = root
		.versions()
		.join(format!(".{}.patch-{}", offer.version, std::process::id()));
	let built = (|| {
		update::download(&patch.url, patch.size, &patch.sha256, &file, progress)?;
		let io = |e: io::Error| e.to_string();
		let mut old = File::open(old).map_err(io)?;
		let mut patch = File::open(&file).map_err(io)?;
		let mut out = staging(staged).map_err(io)?;
		let size =
			stencil_hpatch::apply(&mut old, &mut patch, &mut out).map_err(|e| e.to_string())?;
		written(out, size, offer)
	})();
	let _ = fs::remove_file(&file);
	built
}

/// Points the current link ([`Root::current`]) at `versions/<version>`:
/// a command's `bin/omp`, or an engine's link ([`engine::switch`], which
/// leaves what it must and takes over a folder nothing `running` runs from).
///
/// # Errors
/// The link can't be made or put into place.
fn switch(root: &Root, version: &str, running: &dyn Fn(&Path) -> bool) -> io::Result<()> {
	match root.tool.kind {
		Kind::Command(_) => switch_command(root, version),
		Kind::Engine(_) => engine::switch(root, version, running),
	}
}

/// Points `bin/omp` at `version`'s executable ([`Root::target`]): a new
/// relative link renamed over the old one, so it never misses.
///
/// # Errors
/// The link can't be made or renamed into place.
#[cfg(unix)]
fn switch_command(root: &Root, version: &str) -> io::Result<()> {
	let bin = root.bin();
	fs::create_dir_all(&bin)?;
	let staged = bin.join(format!(".{}.link-{}", root.tool.exe, std::process::id()));
	let _ = fs::remove_file(&staged);
	let target = root.target(version);
	let within = target.strip_prefix(root.dir()).map_err(io::Error::other)?;
	stencil_os::fs::symlink(Path::new("..").join(within), &staged, stencil_os::fs::LinkTo::File)?;
	fs::rename(&staged, root.current()).inspect_err(|_| {
		let _ = fs::remove_file(&staged);
	})
}

/// Copies `versions\<version>.exe` to `bin\omp.exe`: beside it first, the
/// old one (which a running omp holds open) renamed aside, the copy renamed
/// in; a failure puts the old one back. [`prune`] deletes what was set aside
/// once nothing runs it.
///
/// # Errors
/// A copy or rename failed.
#[cfg(windows)]
fn switch_command(root: &Root, version: &str) -> io::Result<()> {
	let bin = root.bin();
	fs::create_dir_all(&bin)?;
	let exe = root.current();
	let exe_name = root.tool.exe;
	let staged = bin.join(format!(".{exe_name}.new-{}", std::process::id()));
	let _ = fs::remove_file(&staged);
	fs::copy(root.target(version), &staged)?;
	let stamp = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or_default(|d| d.as_nanos());
	let aside = bin.join(format!(".{exe_name}.old-{stamp}"));
	let had = match fs::rename(exe, &aside) {
		Ok(()) => true,
		Err(error) if error.kind() == io::ErrorKind::NotFound => false,
		Err(error) => {
			let _ = fs::remove_file(&staged);
			return Err(error);
		},
	};
	fs::rename(&staged, exe).inspect_err(|_| {
		let _ = fs::remove_file(&staged);
		if had {
			let _ = fs::rename(&aside, exe);
		}
	})
}

/// Deletes the versions in `root` but the newest `keep`, `current` and those
/// `running` says run, and what an interrupted install or a switch left
/// (staged downloads and unpackings; on Windows the executables set aside,
/// while nothing runs them; an engine's folders a takeover retired, once
/// nothing runs from them). Called under the check lock: no install is
/// under way.
fn prune(root: &Root, keep: usize, current: Option<&str>, running: &dyn Fn(&Path) -> bool) {
	if let Kind::Engine(_) = root.tool.kind {
		engine::sweep(root, running);
	}
	let Ok(entries) = fs::read_dir(root.versions()) else {
		return;
	};
	let mut versions: Vec<(String, PathBuf)> = Vec::new();
	for entry in entries.flatten() {
		let (name, path) = (entry.file_name().to_string_lossy().into_owned(), entry.path());
		match root.version_of(&name) {
			Some(version) => versions.push((version.to_owned(), path)),
			None if name.starts_with('.') => {
				let _ = remove_entry(&path);
			},
			None => {},
		}
	}
	versions.sort_by(|(a, _), (b, _)| compare_versions(b, a));
	for (version, path) in versions.iter().skip(keep) {
		if Some(version.as_str()) == current || running(path) {
			continue;
		}
		match remove_version(root, version, path) {
			Ok(()) => tracing::info!(tool = root.tool.name, version = %version, "old version removed"),
			Err(error) => {
				tracing::debug!(
					tool = root.tool.name,
					version = %version,
					error = %error,
					"cannot remove old version"
				);
			},
		}
	}
	if cfg!(windows)
		&& root.tool.command().is_some()
		&& let Ok(entries) = fs::read_dir(root.bin())
	{
		for entry in entries.flatten() {
			if entry
				.file_name()
				.to_string_lossy()
				.starts_with(&format!(".{}.", root.tool.exe))
			{
				let _ = fs::remove_file(entry.path());
			}
		}
	}
}

/// Removes `path`, a file or a folder (with what it holds).
fn remove_entry(path: &Path) -> io::Result<()> {
	if fs::symlink_metadata(path)?.is_dir() {
		fs::remove_dir_all(path)
	} else {
		fs::remove_file(path)
	}
}

/// Removes `version` at `path` from `versions`: a file, or a folder renamed
/// aside first, so it goes whole or not at all (on Windows the rename fails
/// while a process runs from it).
fn remove_version(root: &Root, version: &str, path: &Path) -> io::Result<()> {
	if !fs::symlink_metadata(path)?.is_dir() {
		return fs::remove_file(path);
	}
	let gone = root
		.versions()
		.join(format!(".{version}.gone-{}", std::process::id()));
	fs::rename(path, &gone)?;
	fs::remove_dir_all(&gone)
}

/// Whether a process runs from a path: the file, or a file in the folder
/// ([`running_from`]).
type Running = Box<dyn Fn(&Path) -> bool>;

/// What processes run from now, asked once on first use: a predicate over
/// paths (a version's file or folder, a retired engine), for [`prune`] and
/// a takeover. A path counts when a process's executable is it or inside
/// it, and on Linux when a process has a file inside it mapped (Tern loads
/// the engine's library in process there).
fn running_from() -> Running {
	let canonical = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
	let files = std::cell::OnceCell::<Vec<PathBuf>>::new();
	Box::new(move |path: &Path| {
		let files = files.get_or_init(|| {
			let mut files: Vec<PathBuf> = stencil_procs::Sampler::new()
				.sample()
				.procs
				.into_iter()
				.filter_map(|proc| proc.exe)
				.map(|exe| canonical(&exe))
				.collect();
			files.extend(mapped_files());
			files
		});
		let path = canonical(path);
		files.iter().any(|file| file.starts_with(&path))
	})
}

/// The files the processes this user may look at have mapped
/// (`/proc/<pid>/maps`), this one's included.
#[cfg(target_os = "linux")]
fn mapped_files() -> Vec<PathBuf> {
	let mut files = Vec::new();
	let Ok(procs) = fs::read_dir("/proc") else {
		return files;
	};
	for proc in procs.flatten() {
		let name = proc.file_name();
		if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
			continue;
		}
		let Ok(maps) = fs::read_to_string(proc.path().join("maps")) else {
			continue;
		};
		for line in maps.lines() {
			// address perms offset dev inode path: the path, when there is
			// one, starts at the first `/` after the inode.
			if let Some(at) = line.find('/') {
				files.push(PathBuf::from(line[at..].trim_end_matches(" (deleted)")));
			}
		}
	}
	files.sort_unstable();
	files.dedup();
	files
}

/// Only Linux's processes load an engine in process without a trace in
/// their executable's path the process table shows; elsewhere, nothing.
#[cfg(not(target_os = "linux"))]
const fn mapped_files() -> Vec<PathBuf> {
	Vec::new()
}

/// What the manager touches outside its folder: the user's shells' `PATH`
/// (linking, finding the other omp), the other omp itself and the process
/// table; stand-ins in tests.
#[derive(Clone, Copy)]
struct Outside {
	/// Links Tern's omp for the user's shells ([`global::link`]).
	link:    fn(&Root, &State) -> global::Linked,
	/// Removes what [`Self::link`] made ([`global::unlink`]).
	unlink:  fn(&Root, &State),
	/// Finds the first other omp ([`global::survey`]).
	survey:  fn(&Root) -> Option<Other>,
	/// What processes run from ([`running_from`]).
	running: fn() -> Running,
	/// Whether the user's shells find any `omp` ([`global::on_path`]).
	on_path: fn(&Root) -> Option<bool>,
	/// Another install's version, by running it ([`run_version`]).
	version: fn(&Tool, &Path) -> Option<String>,
}

/// This machine.
const SYSTEM: Outside = Outside {
	link:    global::link,
	unlink:  global::unlink,
	survey:  global::survey,
	on_path: global::on_path,
	running: running_from,
	version: run_version,
};

// -------------------------------------------------------------- panes' PATH

/// Puts each command Tern installed (omp, ovnfs: [`TOOLS`]' commands), and
/// this build's own `tern`, first on a pane's `PATH`.
///
/// `env`, the spawn's variables over `base` (its starting environment;
/// `None`: this process's), gets `PATH` with their `bin` folders first
/// (once each, in [`TOOLS`]' order), then the folder of this build's `tern`
/// where `base`'s `PATH` has it first
/// ([`stencil_login::env::own_bin_leading`]: that `PATH` ran no `tern` or
/// another build's), and [`stencil_term::PATH_PREPEND_ENV`] naming them,
/// which an integrated shell puts first again after its startup files.
pub fn pane_path(env: &mut Vec<(String, String)>, base: Option<&[(String, String)]>) {
	#[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix appends its own bin below"))]
	let mut bins: Vec<PathBuf> = TOOLS
		.iter()
		.filter(|tool| tool.command().is_some())
		.filter_map(|tool| Root::locate(tool))
		.filter(|root| root.current().is_file())
		.map(|root| root.bin())
		.collect();
	#[cfg(unix)]
	if let Some(own) = current_path(&[], base)
		.as_deref()
		.and_then(stencil_login::env::own_bin_leading)
	{
		bins.push(own.to_path_buf());
	}
	if !bins.is_empty() {
		path_first(env, base, &bins);
	}
}

/// The `PATH` in `env`, else in `base` (`None`: this process's).
fn current_path(env: &[(String, String)], base: Option<&[(String, String)]>) -> Option<String> {
	let find = |vars: &[(String, String)]| {
		vars
			.iter()
			.rev()
			.find(|(key, _)| is_path(key))
			.map(|(_, value)| value.clone())
	};
	find(env).or_else(|| match base {
		Some(base) => find(base),
		None => std::env::var("PATH").ok(),
	})
}

/// Whether `key` names `PATH` (in any case on Windows).
fn is_path(key: &str) -> bool {
	if cfg!(windows) {
		key.eq_ignore_ascii_case("PATH")
	} else {
		key == "PATH"
	}
}

/// `env` (over `base`) with `dirs` first on `PATH` in their order, each
/// entry once, and [`stencil_term::PATH_PREPEND_ENV`] naming them before
/// the folders an earlier call put first.
pub(crate) fn path_first(
	env: &mut Vec<(String, String)>,
	base: Option<&[(String, String)]>,
	dirs: &[PathBuf],
) {
	let rest = current_path(env, base).map_or_default(|path| {
		std::env::split_paths(&path)
			.filter(|entry| !entry.is_empty() && !dirs.contains(entry))
			.collect::<Vec<_>>()
	});
	let joined = |entries: &mut dyn Iterator<Item = &PathBuf>| {
		std::env::join_paths(entries)
			.ok()
			.and_then(|path| path.into_string().ok())
	};
	let earlier = env
		.iter()
		.rev()
		.find(|(key, _)| key == stencil_term::PATH_PREPEND_ENV)
		.map_or_default(|(_, value)| {
			std::env::split_paths(value)
				.filter(|entry| !entry.as_os_str().is_empty() && !dirs.contains(entry))
				.collect::<Vec<_>>()
		});
	let (Some(path), Some(prepend)) =
		(joined(&mut dirs.iter().chain(rest.iter())), joined(&mut dirs.iter().chain(earlier.iter())))
	else {
		return;
	};
	env.retain(|(key, _)| !is_path(key) && key != stencil_term::PATH_PREPEND_ENV);
	env.push((String::from("PATH"), path));
	env.push((String::from(stencil_term::PATH_PREPEND_ENV), prepend));
}

// ------------------------------------------------------------------ status

/// What the manager is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Busy {
	/// Asking the build service.
	Checking,
	/// Downloading `version` (or its patch).
	Downloading {
		/// The version.
		version:  String,
		/// Bytes so far.
		received: u64,
		/// Bytes in all.
		total:    u64,
	},
	/// Removing what Tern made.
	Stopping,
}

/// Where omp stands, as the window shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
	/// Tern manages omp (the user asked).
	pub managed:   bool,
	/// The version `bin/omp` runs.
	pub installed: Option<String>,
	/// How it got there ([`Installed::via`]).
	pub via:       Option<Via>,
	/// When a check last got an answer (Unix seconds; 0: never).
	pub checked:   u64,
	/// That answer: nothing published for this target yet.
	pub no_build:  bool,
	/// What is under way.
	pub busy:      Option<Busy>,
	/// Why the last check, install or stop failed.
	pub failed:    Option<String>,
	/// Where the user's own shells find Tern's omp: the link Tern made
	/// (macOS, Linux) or `bin` on the user's `Path` (Windows).
	pub link:      Option<PathBuf>,
	/// The first other omp on the login shell's `PATH` (the user's `Path`
	/// on Windows).
	pub other:     Option<Other>,
	/// No folder for omp (no home).
	pub no_root:   bool,
	/// Offer omp now (to install it, or to manage the one the user has): this
	/// window claimed the first-time offer ([`claim_offer`]), recorded as
	/// shown.
	pub offer:     Option<OfferKind>,
	/// A newer version waiting for its patch from the build service.
	pub waiting:   Option<String>,
	/// What holds an engine's link path when it isn't Tern's link.
	pub occupant:  Option<Occupant>,
}

// ------------------------------------------------------------------ worker

/// Work for the manager.
enum Job {
	/// Manage omp from now on, and install it now.
	Install,
	/// Check for a newer omp now.
	Check,
	/// Stop managing omp.
	Stop,
	/// Scheduled checks on or off (`Settings::update_tools`).
	Auto(bool),
	/// The user's Check for updates still stands ([`Manager::resume`]).
	Resume,
}

/// The omp manager: a thread that installs, checks and stops, reporting
/// where omp stands and waking the window.
#[derive(Debug)]
pub struct Manager {
	/// Work to do.
	jobs:   Sender<Job>,
	/// What it reports.
	events: Receiver<Report>,
	/// The user's Check for updates last asked, as the thread holds it
	/// ([`Manager::asked`]).
	asked:  AtomicBool,
}

impl Manager {
	/// Starts `tool`'s manager, checking on its schedule when `auto`; `wake`
	/// wakes the window when the report changes.
	///
	/// # Errors
	/// The thread could not start.
	pub fn start(tool: &'static Tool, auto: bool, wake: Wake) -> io::Result<Self> {
		let (jobs, rx) = flume::unbounded();
		let (tx, events) = flume::unbounded();
		stencil_thread::Builder::new(format!("tern-{}", tool.name), stencil_thread::Qos::User)
			.spawn(move || {
				run(Root::locate(tool), &service::build_url(), SYSTEM, auto, &rx, &tx, &wake);
			})?;
		Ok(Self { jobs, events, asked: AtomicBool::new(false) })
	}

	/// Turns the checks on its schedule on or off; Check for updates works
	/// either way.
	pub fn set_auto(&self, on: bool) {
		self.asked.store(false, atomic::Ordering::Relaxed);
		let _ = self.jobs.send(Job::Auto(on));
	}

	/// Manages omp from now on and installs it now.
	pub fn install(&self) {
		let _ = self.jobs.send(Job::Install);
	}

	/// Checks for a newer omp now.
	pub fn check(&self) {
		self.asked.store(true, atomic::Ordering::Relaxed);
		let _ = self.jobs.send(Job::Check);
	}

	/// Whether the user's Check for updates last asked: an update it left
	/// waiting for its patch goes on while scheduled checks are off.
	pub fn asked(&self) -> bool {
		self.asked.load(atomic::Ordering::Relaxed)
	}

	/// Takes the user's Check for updates as still standing
	/// ([`Manager::asked`]), without a check now: the window whose manager
	/// it asked closed, and this one took over.
	pub fn resume(&self) {
		self.asked.store(true, atomic::Ordering::Relaxed);
		let _ = self.jobs.send(Job::Resume);
	}

	/// Stops managing omp: removes what Tern made.
	pub fn stop(&self) {
		let _ = self.jobs.send(Job::Stop);
	}

	/// The latest report since the last poll, offering omp when any of them
	/// did.
	pub fn poll(&self) -> Option<Report> {
		let mut latest: Option<Report> = None;
		while let Ok(mut report) = self.events.try_recv() {
			if report.offer.is_none() {
				report.offer = latest.and_then(|r| r.offer);
			}
			latest = Some(report);
		}
		latest
	}
}

/// The manager thread; ends when the [`Manager`] goes. It checks on its
/// schedule only when `auto` ([`Job::Auto`]), or to go on with an update a
/// Check for updates found waiting for its patch.
fn run(
	root: Option<Root>,
	base: &str,
	outside: Outside,
	mut auto: bool,
	jobs: &Receiver<Job>,
	events: &Sender<Report>,
	wake: &Wake,
) {
	let mut last = None;
	let mut emit = |report: Report| {
		if last.as_ref() != Some(&report) {
			last = Some(report.clone());
			if events.send(report).is_ok() {
				wake.wake();
			}
		}
	};
	let Some(root) = root else {
		emit(Report { no_root: true, ..Report::default() });
		return;
	};
	let mut failed = None;
	emit(report(&root, &root.load(), None, failed.clone(), None));
	// Which omp the user's shells run (the login shell answers within
	// seconds, off the window's thread).
	let mut other = survey(&root, outside);
	if root.tool.command().is_some()
		&& let Some(kind) = claim_offer(&root, (outside.on_path)(&root), other.as_ref())
	{
		tracing::info!(tool = root.tool.name, ?kind, "offering tool");
		let offer = report(&root, &root.load(), None, None, other.clone());
		emit(Report { offer: Some(kind), ..offer });
	}
	let mut next_try = Instant::now() + FIRST_CHECK;
	// The user's Check for updates last asked: an update it left waiting
	// for its patch goes on while scheduled checks are off.
	let mut asked = false;
	loop {
		let job = match jobs.recv_timeout(POLL) {
			Ok(job) => Some(job),
			Err(RecvTimeoutError::Timeout) => None,
			Err(RecvTimeoutError::Disconnected) => return,
		};
		let state = root.load();
		let outcome = match job {
			Some(Job::Install) => Some(manage(&root, base, outside, &mut emit, &mut other)),
			Some(Job::Check) => {
				asked = true;
				Some(check(&root, base, outside, true, &mut emit, &mut other))
			},
			Some(Job::Auto(on)) => {
				auto = on;
				asked = false;
				None
			},
			Some(Job::Resume) => {
				asked = true;
				None
			},
			Some(Job::Stop) => {
				emit(report(&root, &state, Some(Busy::Stopping), None, other.clone()));
				let stopped = stop(&root, outside);
				other = survey(&root, outside);
				Some(stopped)
			},
			None if state.due(account::now(), auto, asked) && Instant::now() >= next_try => {
				Some(check(&root, base, outside, false, &mut emit, &mut other))
			},
			None => None,
		};
		if let Some(outcome) = outcome {
			next_try = Instant::now() + root.load().retry(account::now());
			failed = outcome.err();
			if let Some(why) = &failed {
				tracing::warn!(tool = root.tool.name, reason = %why, "tool manager failed");
			}
		}
		emit(report(&root, &root.load(), None, failed.clone(), other.clone()));
	}
}

/// The report `state` makes, with what is under way (`busy`), the last
/// failure and the other omp found.
fn report(
	root: &Root,
	state: &State,
	busy: Option<Busy>,
	failed: Option<String>,
	other: Option<Other>,
) -> Report {
	let installed = state.installed.as_ref().filter(|i| match root.tool.kind {
		Kind::Command(_) => root.current().is_file(),
		Kind::Engine(_) => root.has(&i.version),
	});
	Report {
		managed: state.managed,
		installed: installed.map(|installed| installed.version.clone()),
		via: installed.and_then(|installed| installed.via.clone()),
		checked: state.checked,
		no_build: state.no_build,
		busy,
		failed,
		link: state
			.link
			.clone()
			.or_else(|| state.path_entry.then(|| root.bin())),
		other,
		no_root: false,
		offer: None,
		waiting: state.waiting.as_ref().map(|wait| wait.build.clone()),
		occupant: match root.tool.kind {
			Kind::Command(_) => None,
			Kind::Engine(_) => engine::occupant(root),
		},
	}
}

/// The first other install of a command the user's shells find
/// ([`Outside::survey`]); an engine has none.
fn survey(root: &Root, outside: Outside) -> Option<Other> {
	match root.tool.kind {
		Kind::Command(_) => (outside.survey)(root),
		Kind::Engine(_) => None,
	}
}

/// Install omp: manage it from now on and check at once.
fn manage(
	root: &Root,
	base: &str,
	outside: Outside,
	emit: &mut dyn FnMut(Report),
	other: &mut Option<Other>,
) -> Result<(), String> {
	tracing::info!(tool = root.tool.name, "tool management requested");
	root
		.update(|state| state.managed = true)
		.map_err(|e| format!("{}: {e}", root.dir().display()))?;
	check(root, base, outside, true, emit, other)
}

/// One check: asks for the newest stable omp, installs it when it is newer
/// than the one installed (or none is), links it for the user's shells and
/// prunes old versions. `asked`: the user asked, so a check another window
/// just finished doesn't stand in for it.
fn check(
	root: &Root,
	base: &str,
	outside: Outside,
	asked: bool,
	emit: &mut dyn FnMut(Report),
	other: &mut Option<Other>,
) -> Result<(), String> {
	let _span = tracing::debug_span!("tool_check", tool = root.tool.name).entered();
	let state = root.load();
	if !state.managed {
		return Ok(());
	}
	emit(report(root, &state, Some(Busy::Checking), None, other.clone()));
	let lock_error = |e: io::Error| format!("{}: {e}", root.dir().display());
	// Another window checks: once it lets go, its outcome is this one's.
	let _lock = if let Some(lock) = root.try_lock(CHECK_LOCK) {
		lock
	} else {
		let lock = root.lock(CHECK_LOCK).map_err(lock_error)?;
		if !asked && root.load().checked != state.checked {
			return Ok(());
		}
		lock
	};
	let state = root.load();
	if !state.managed {
		return Ok(());
	}
	let installed = state.installed.clone().filter(|i| root.has(&i.version));
	// Nothing installed yet: the other omp may be a published build to
	// start from (a takeover).
	let donor = if installed.is_none() {
		other
			.as_ref()
			.and_then(|other| donor(root.tool, base, service::target(), other, outside.version))
	} else {
		None
	};
	// The version a patch would start from: an engine's builds are whole
	// archives, never patched.
	let from = match root.tool.kind {
		Kind::Command(_) => installed
			.as_ref()
			.map(|i| i.version.as_str())
			.or_else(|| donor.as_ref().map(|d| d.version.as_str())),
		Kind::Engine(_) => None,
	};
	let offer = latest(root.tool, base, service::target(), from)?;
	// What holds an engine's link path that Tern leaves (a local build, a
	// link it didn't make): nothing is installed while it does.
	let held = match root.tool.kind {
		Kind::Command(_) => None,
		Kind::Engine(_) => engine::occupant(root).filter(Occupant::held),
	};
	if let Some(occupant) = &held {
		tracing::info!(tool = root.tool.name, ?occupant, "link path held; installing nothing");
	}
	let newer = offer.as_ref().filter(|offer| {
		held.is_none()
			&& installed
				.as_ref()
				.is_none_or(|i| match compare_versions(&offer.version, &i.version) {
					Ordering::Greater => true,
					Ordering::Equal => false,
					Ordering::Less => yanked(root.tool, base, &i.version),
				})
	});
	let running = (outside.running)();
	// A newer version without its patch yet, one coming: ask again soon
	// rather than download it whole, for a while.
	let waiting = newer.filter(|_| from.is_some()).and_then(|offer| {
		update::patch_wait(
			state.waiting.as_ref(),
			&offer.version,
			offer.patch_pending,
			account::now(),
		)
	});
	if let Some(wait) = &waiting {
		tracing::info!(
			tool = root.tool.name,
			version = %wait.build,
			since = wait.since,
			"update waits for its patch"
		);
	}
	let start = match (&installed, &donor) {
		(Some(current), _) => {
			Some(Base { file: root.target(&current.version), sha256: &current.sha256, theirs: None })
		},
		(None, Some(donor)) => Some(Base {
			file:   donor.file.clone(),
			sha256: &donor.sha256,
			theirs: Some(&donor.theirs),
		}),
		(None, None) => None,
	};
	let installed = match (newer.filter(|_| waiting.is_none()), installed.clone()) {
		(Some(offer), _) => {
			let mut progress = |received, total| {
				emit(report(
					root,
					&state,
					Some(Busy::Downloading { version: offer.version.clone(), received, total }),
					None,
					other.clone(),
				));
			};
			Some(install(root, base, offer, start.as_ref(), &running, &mut progress)?)
		},
		// `bin/omp` gone (or never switched), an engine's link not there (or
		// a folder there to take over): put it back.
		(None, Some(current)) if held.is_none() && !root.placed(&current.version) => {
			switch(root, &current.version, &running)
				.map_err(|e| format!("{}: {e}", root.current().display()))?;
			Some(current)
		},
		(None, current) => current,
	};
	// A command is linked for the user's shells once there is something to
	// run; an engine's link is its own placement.
	let linked = match root.tool.kind {
		Kind::Command(_) if installed.is_some() => (outside.link)(root, &state),
		Kind::Command(_) => {
			global::Linked { other: (outside.survey)(root), ..global::Linked::default() }
		},
		Kind::Engine(_) => global::Linked {
			link: installed
				.as_ref()
				.filter(|i| root.placed(&i.version))
				.map(|_| root.current().to_path_buf()),
			..global::Linked::default()
		},
	};
	other.clone_from(&linked.other);
	let current = installed.as_ref().map(|i| i.version.clone());
	root
		.update(|state| {
			state.installed = installed;
			state.checked = account::now();
			state.no_build = offer.is_none();
			state.link = linked.link;
			state.path_entry = linked.path_entry;
			state.waiting = waiting;
		})
		.map_err(lock_error)?;
	prune(root, KEEP, current.as_deref(), &running);
	Ok(())
}

/// Stops managing omp: removes the link or `Path` entry Tern made, `bin`
/// (an engine's link, while it points into the root), `manager.json` and
/// every version nothing runs.
fn stop(root: &Root, outside: Outside) -> Result<(), String> {
	let _span = tracing::debug_span!("tool_stop", tool = root.tool.name).entered();
	let fail = |what: &Path, e: io::Error| format!("{}: {e}", what.display());
	let _lock = root.lock(CHECK_LOCK).map_err(|e| fail(root.dir(), e))?;
	let state = root.load();
	match root.tool.kind {
		Kind::Command(_) => {
			(outside.unlink)(root, &state);
			match fs::remove_dir_all(root.bin()) {
				Err(error) if error.kind() != io::ErrorKind::NotFound => {
					tracing::warn!(
						tool = root.tool.name,
						error = %error,
						"cannot remove the bin folder"
					);
				},
				_ => {},
			}
		},
		Kind::Engine(_) => engine::unlink(root).map_err(|e| fail(root.current(), e))?,
	}
	match fs::remove_file(root.dir().join("manager.json")) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => {
			return Err(fail(&root.dir().join("manager.json"), error));
		},
		_ => {},
	}
	prune(root, 0, None, &(outside.running)());
	// Whether it was offered stays: a user who stopped isn't asked again.
	root
		.update(|state| *state = State { offered: state.offered, ..State::default() })
		.map_err(|e| fail(root.dir(), e))?;
	tracing::info!(tool = root.tool.name, "tool no longer managed");
	Ok(())
}

#[cfg(all(test, unix))]
mod tests;
