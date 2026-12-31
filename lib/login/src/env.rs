//! The environment the programs an app runs start from (a terminal's panes,
//! the user's omp): a fresh login's, whoever started the process that spawns
//! them.
//!
//! A program must not see what happened to start the app: an agent harness's
//! `NO_COLOR`, `CI` and `PAGER=cat`, a devshell's variables, or only the
//! system's `PATH` when the Dock started it. A daemon outlives the window and
//! inherits the environment of whichever process asked for it first, so
//! inheriting is not even deterministic. On Unix a program starts from the
//! basics a login sets for the user's password-database entry ([`basics`],
//! which remote logins start from too), the user's login shell ([`shell`]) as
//! `SHELL`, and the session variables in [`KEPT`] (and the app's own,
//! [`App::kept`]) read from this process. On Windows a program starts from
//! the user's environment as the registry has it when it starts (the
//! system's and the user's variables, as a new Explorer window would), with
//! the app's own ([`App::kept`]) from this process: a variable the user
//! added, changed or removed since the daemon started is so in each new
//! pane.
//!
//! `PATH` is [`DEFAULT_PATH`] for an interactive login shell (followed by
//! WSL's Windows interop directories on WSL unless disabled in
//! `/etc/wsl.conf`), which builds its own from the system's and the user's
//! startup files (a longer one would come back with their entries twice).
//! Anything else gets the `PATH` and the XDG base directories
//! ([`CAPTURED_VARS`]) an interactive login shell builds ([`login_vars`]), and
//! lacks those it unsets or empties, with every other variable it exports but
//! those of its own session ([`SESSION_VARS`]): the ones a terminal's prompt
//! has: a program run directly, a shell named without a path, and a login shell
//! running a command (`$SHELL -l -c COMMAND`, an agent block), which reads the
//! profile but not `.zshrc` and the like, where installers such as bun's put
//! their directories (entries the profile adds may then come twice) and users
//! export the API keys agents read (omp's `CLINE_API_KEY`, Copilot's
//! `COPILOT_PROVIDER_*`); omp, for one, keeps its data under
//! `$XDG_DATA_HOME/omp` when that is set. It is asked for once, and again until
//! it answers ([`direct`]); until then such a program gets [`fallback_path`],
//! which on Linux puts the Nix profiles first, where NixOS keeps nearly every
//! program.
//!
//! On Unix an app that asks for it ([`App::own_bin`]) has the folder of its
//! command line ([`own_bin`]: a macOS app bundle's `Contents/MacOS`, else its
//! executable's own, a development build's or an unpacked tarball's) first on
//! its programs' `PATH`, so they run the build that started them even where
//! no folder on the login shell's `PATH` took the command-line link, or where
//! one ahead holds a link to another build. A `PATH` that runs that very
//! executable already is left as it is: a package's `/usr/bin` must not go
//! ahead of the user's folders. The login shell asked for its `PATH` never
//! sees it, and an interactive one's startup files may put their folders
//! ahead of it again, which a terminal can undo after them
//! ([`own_bin_leading`]).
//!
//! A headless session's programs ([`pane`]) run in its private home
//! ([`crate::home`]): `HOME`, `TMPDIR`, `ZDOTDIR` and the XDG base
//! directories are there. The login shell asked for its `PATH` is not one
//! of them: the process asks it once, in the user's home. An interactive
//! login shell there starts from that `PATH`, since the home has none of
//! the user's startup files to build it: a shot's prompt finds the user's
//! toolchains (`rustc`, `cargo`) as a window's does.

#[cfg(windows)]
use std::sync::OnceLock;
use std::{borrow::Cow, collections::BTreeMap, process::Command};
#[cfg(unix)]
use std::{
	env::var_os,
	ffi::OsString,
	io::{self, BufRead as _, Read as _},
	path::{Path, PathBuf},
	process::Stdio,
	sync::{
		LazyLock, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

#[cfg(unix)]
use stencil_os::path::which;
#[cfg(unix)]
use stencil_os::user::Account;
#[cfg(unix)]
use stencil_thread::{Builder, Qos};

/// `PATH` of a fresh login (session modules and the login shell's profile
/// extend it).
#[cfg(unix)]
pub const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Where NixOS links the system's programs, last of the Nix profiles on its
/// `PATH` ([`nix_dirs`]).
#[cfg(unix)]
const NIX_SYSTEM_BIN: &str = "/run/current-system/sw/bin";

/// What an app adds to the environment its programs start from
/// ([`configure`]); the default adds nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct App {
	/// Variables kept from this process's environment (on Unix besides
	/// `KEPT`): the relocations the app itself honors (a settings directory,
	/// a daemon socket), so its command-line tool run by one of its programs
	/// finds the same ones.
	pub kept:    &'static [&'static str],
	/// Whether the folder of the app's command line goes first on its
	/// programs' `PATH` (on Unix, [`own_bin`]).
	pub own_bin: bool,
	/// The variable set to `1` for the login shell while it is asked for its
	/// environment ([`login_vars`]) and for nothing else, so its startup
	/// files can tell that run from a prompt (and skip what asks for a PIN
	/// or starts an agent). The answer never carries it.
	pub capture: Option<&'static str>,
}

/// The [`App`] this process [`configure`]d; the default once an environment
/// has been built without one.
static APP: OnceLock<App> = OnceLock::new();

/// Sets what this app adds to the environment its programs start from.
///
/// Call it before anything here builds an environment ([`pane`],
/// [`shell_path`], [`warm`]), as the process starts; a later call, or a
/// second, is ignored with a warning.
pub fn configure(app: App) {
	if APP.set(app).is_err() {
		tracing::warn!(?app, "login environment configured after its first use; ignored");
	}
}

/// The [`App`] this process [`configure`]d, the default when none was.
fn app() -> App {
	*APP.get_or_init(App::default)
}

/// Variables describing a Unix desktop / graphical session: X11, Wayland,
/// D-Bus, XDG desktop/runtime directories, and compositor IPC sockets
/// (`hyprctl`, `swaymsg`, `i3-msg`, `niri`). `XAUTHORITY` goes with
/// `DISPLAY`: display managers keep the X server's cookie outside
/// `~/.Xauthority` (SDDM's and GDM's under `$XDG_RUNTIME_DIR`), so X clients
/// and `ssh -X` would find none.
const DESKTOP_SESSION: [&str; 11] = [
	"DISPLAY",
	"XAUTHORITY",
	"WAYLAND_DISPLAY",
	"XDG_RUNTIME_DIR",
	"XDG_CURRENT_DESKTOP",
	"XDG_CONFIG_DIRS",
	"DBUS_SESSION_BUS_ADDRESS",
	"HYPRLAND_INSTANCE_SIGNATURE",
	"SWAYSOCK",
	"I3SOCK",
	"NIRI_SOCKET",
];

/// Prefixes of desktop-session variable families ([`DESKTOP_SESSION`]):
/// `XDG_SESSION_*` (`XDG_SESSION_TYPE`, `XDG_SESSION_DESKTOP`, …) and
/// `KDE_*` (`KDE_SESSION_VERSION`, which `xdg-open` reads, `KDE_FULL_SESSION`,
/// …).
const DESKTOP_SESSION_PREFIXES: [&str; 2] = ["XDG_SESSION_", "KDE_"];

/// Maximum number of desktop-session variables accepted by
/// [`filter_desktop_session`].
const MAX_DESKTOP_SESSION_VARS: usize = 64;
/// Maximum byte length of a desktop-session variable name.
const MAX_DESKTOP_SESSION_KEY: usize = 128;
/// Maximum byte length of a desktop-session variable value.
const MAX_DESKTOP_SESSION_VALUE: usize = 4096;

/// Whether `key` is an allowlisted Unix desktop-session variable name:
/// one of [`DESKTOP_SESSION`] or a valid POSIX variable name under
/// [`DESKTOP_SESSION_PREFIXES`].
#[must_use]
pub fn is_desktop_session(key: &str) -> bool {
	DESKTOP_SESSION.contains(&key)
		|| (key.len() <= MAX_DESKTOP_SESSION_KEY
			&& DESKTOP_SESSION_PREFIXES
				.iter()
				.any(|p| key.len() > p.len() && key.starts_with(p))
			&& key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

/// Keeps only allowlisted desktop-session entries from `vars`: valid names
/// ([`is_desktop_session`]) with non-empty, NUL-free, bounded values, up to
/// [`MAX_DESKTOP_SESSION_VARS`] entries.
#[must_use]
pub fn filter_desktop_session<I, K, V>(vars: I) -> BTreeMap<String, String>
where
	I: IntoIterator<Item = (K, V)>,
	K: Into<String>,
	V: Into<String>,
{
	let mut out = BTreeMap::new();
	for (key, value) in vars {
		if out.len() >= MAX_DESKTOP_SESSION_VARS {
			break;
		}
		let key: String = key.into();
		let value: String = value.into();
		if is_desktop_session(&key)
			&& !value.is_empty()
			&& value.len() <= MAX_DESKTOP_SESSION_VALUE
			&& !value.contains('\0')
		{
			out.insert(key, value);
		}
	}
	out
}

/// Allowlisted desktop-session variables currently set in this process's
/// environment ([`filter_desktop_session`]).
#[cfg(unix)]
#[must_use]
pub fn desktop_session() -> BTreeMap<String, String> {
	filter_desktop_session(
		std::env::vars_os()
			.filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
	)
}

/// Variables a program keeps from this process's environment (besides
/// [`DESKTOP_SESSION`]): locale and time zone, the per-user temporary
/// directory, the SSH agent, the macOS session (`__CF_USER_TEXT_ENCODING`,
/// `COMMAND_MODE`), the WSL session (`WSL_DISTRO_NAME`, `WSL_INTEROP`,
/// `WSLENV`, `WSL2_GUI_APPS_ENABLED`), what shell integration reads
/// (`ZDOTDIR`, `XDG_DATA_DIRS`, `TERMINFO_DIRS`), the user's XDG base
/// directories, and the HTTP proxy (`HTTPS_PROXY`, `NO_PROXY`, … in either
/// case, as a service or a desktop session sets them); the app's own
/// relocations are [`App::kept`].
#[cfg(unix)]
const KEPT: [&str; 25] = [
	"LANG",
	"TZ",
	"TMPDIR",
	"SSH_AUTH_SOCK",
	"__CF_USER_TEXT_ENCODING",
	"COMMAND_MODE",
	"WSL_DISTRO_NAME",
	"WSL_INTEROP",
	"WSLENV",
	"WSL2_GUI_APPS_ENABLED",
	"ZDOTDIR",
	"XDG_DATA_DIRS",
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"XDG_STATE_HOME",
	"XDG_CACHE_HOME",
	"TERMINFO_DIRS",
	"HTTPS_PROXY",
	"https_proxy",
	"HTTP_PROXY",
	"http_proxy",
	"ALL_PROXY",
	"all_proxy",
	"NO_PROXY",
	"no_proxy",
];

/// Prefixes of the variable families a program keeps (besides
/// [`DESKTOP_SESSION_PREFIXES`]): the locale categories and the macOS XPC
/// session.
#[cfg(unix)]
const KEPT_PREFIXES: [&str; 2] = ["LC_", "XPC_"];

/// Whether a program keeps `key` from this process's environment: one of
/// [`KEPT`], [`is_desktop_session`], of the app's own (`kept`) or of the
/// [`KEPT_PREFIXES`] families.
#[cfg(unix)]
fn is_kept(key: &str, kept: &[&str]) -> bool {
	KEPT.contains(&key)
		|| is_desktop_session(key)
		|| kept.contains(&key)
		|| KEPT_PREFIXES.iter().any(|p| key.starts_with(p))
}

/// How long the login shell gets to report its `PATH` the first time
/// ([`direct`]), which the program asking waits for.
#[cfg(unix)]
const FIRST_CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the login shell gets to report its `PATH` when asked again in
/// the background ([`direct`]).
#[cfg(unix)]
const RETRY_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// What a program other than an interactive login shell takes from one
/// ([`direct`]) whether it has them or not: `PATH` first, then the XDG base
/// directories its startup files may set or unset. The other variables it
/// exports come as it has them ([`Answer::exported`]).
#[cfg(unix)]
const CAPTURED_VARS: [&str; 5] =
	["PATH", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"];

/// Variables an interactive login shell exports about its own session, not
/// the user's setup, which a program it answered for takes none of
/// ([`marked`]): its directories, nesting and last command, and the terminal
/// it ran without (a `.zshrc`'s `GPG_TTY=$(tty)` is `not a tty` there,
/// powerlevel10k marks the terminal as one it has seen).
#[cfg(unix)]
const SESSION_VARS: [&str; 13] = [
	"PWD",
	"OLDPWD",
	"SHLVL",
	"_",
	"TERM",
	"COLORTERM",
	"TERM_PROGRAM",
	"TERM_PROGRAM_VERSION",
	"COLUMNS",
	"LINES",
	"GPG_TTY",
	"P9K_TTY",
	"_P9K_TTY",
];

/// What an interactive login shell answered ([`login_vars`]).
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct Answer {
	/// The [`CAPTURED_VARS`] in their order, `None` for those it lacks or has
	/// empty.
	vars:     Vec<(&'static str, Option<String>)>,
	/// Every other variable it exports with a value, but [`SESSION_VARS`], in
	/// the order it printed them.
	exported: Vec<(String, String)>,
}

/// Brackets the environment the login shell prints ([`login_vars`]), apart
/// from whatever its startup files print.
#[cfg(unix)]
const MARK: &str = "__stencil_login_env__";

/// A login shell that did not report a usable path.
#[cfg(unix)]
const NO_PATH: &str = "the shell ended without printing a PATH";

/// A capture that ran out of space before the closing mark arrived.
#[cfg(unix)]
const CAPTURE_LIMIT_REACHED: &str =
	"the login environment reached the 8 MiB limit before the closing mark";

/// Where nearly every Unix system has `env` (a NixOS may not), run by path
/// so no alias or function stands in ([`env_program`]).
#[cfg(unix)]
const USR_BIN_ENV: &str = "/usr/bin/env";

/// An interactive login shell's environment ([`local`]).
#[cfg(unix)]
static LOGIN: LazyLock<Vec<(String, String)>> = LazyLock::new(local);

/// [`LOGIN`] with the [`CAPTURED_VARS`] the login shell answered with
/// ([`direct`], [`captured`]).
#[cfg(unix)]
static CAPTURED: OnceLock<Vec<(String, String)>> = OnceLock::new();

/// The variables every login of `account` sets: `HOME`, `USER`, `LOGNAME`,
/// `SHELL`, `PATH` ([`DEFAULT_PATH`]) and `MAIL`.
#[cfg(unix)]
pub fn basics(account: &Account) -> Vec<(String, String)> {
	vec![
		(String::from("HOME"), account.home.to_string_lossy().into_owned()),
		(String::from("USER"), account.name.clone()),
		(String::from("LOGNAME"), account.name.clone()),
		(
			String::from("SHELL"),
			account
				.shell
				.as_deref()
				.unwrap_or_else(|| Path::new("/bin/sh"))
				.to_string_lossy()
				.into_owned(),
		),
		(String::from("PATH"), String::from(DEFAULT_PATH)),
		(String::from("MAIL"), format!("/var/mail/{}", account.name)),
	]
}

/// The command running `program` with `args` in [`pane`]'s environment.
///
/// On Unix `program` is found on that environment's `PATH` first
/// ([`which`]; relative directories are skipped), so std can start it with
/// `posix_spawn`: a bare name under a replaced `PATH` makes it fork the
/// whole process instead. `None` when it is not there. Elsewhere the
/// platform looks the program up as it spawns.
pub fn command(program: &str, args: &[&str]) -> Option<Command> {
	let env = pane(program, args);
	#[cfg(unix)]
	let mut command = {
		let path = match env.as_deref() {
			Some(env) => env
				.iter()
				.rev()
				.find(|(key, _)| key == "PATH")
				.map(|(_, path)| OsString::from(path)),
			None => var_os("PATH"),
		}?;
		Command::new(which(program, &path, None)?)
	};
	#[cfg(not(unix))]
	let mut command = Command::new(program);
	if let Some(env) = env {
		command
			.env_clear()
			.envs(env.iter().map(|(key, value)| (key, value)));
	}
	command.args(args);
	Some(command)
}

/// The environment a program running as `program` with `args` starts from
/// (a terminal's pane, a helper the app runs).
///
/// See the [module docs](self); `None` inherits this process's (a Windows
/// user environment that cannot be read).
/// The first program that is not an interactive login shell named by path
/// waits for [`login_vars`] ([`direct`]) unless [`warm`] has had it asked.
/// While a private home is current ([`crate::home::current`]) the program
/// runs in it.
#[cfg(unix)]
pub fn pane(program: &str, args: &[&str]) -> Option<Cow<'static, [(String, String)]>> {
	let prompt = Path::new(program).is_absolute()
		&& args
			.first()
			.is_some_and(|flag| matches!(*flag, "-l" | "--login"))
		&& !args.contains(&"-c");
	let env = with_own_bin(if prompt { LOGIN.as_slice() } else { direct() });
	if let Some(home) = crate::home::current() {
		let mut env = env.to_vec();
		home.apply(&mut env);
		// The private home holds none of the user's startup files, where an
		// interactive login shell's PATH gets the user's toolchains (rustup's
		// cargo, Homebrew): its shell starts from the PATH the user's login
		// shell builds ([`shell_path`]) instead of a fresh login's.
		if prompt && let Some(path) = shell_path() {
			set(&mut env, "PATH", path.to_owned());
		}
		return Some(Cow::Owned(env));
	}
	Some(Cow::Borrowed(env))
}

/// `env` ([`LOGIN`], [`CAPTURED`] or [`fallback`]'s) with [`own_bin`] first
/// on its `PATH` ([`path_leading`]).
#[cfg(unix)]
fn with_own_bin(env: &'static [(String, String)]) -> &'static [(String, String)] {
	/// `env` with it.
	fn with(env: &[(String, String)]) -> Vec<(String, String)> {
		own().map_or_else(|| env.to_vec(), |own| path_leading(env, own))
	}
	/// [`LOGIN`] with it.
	static LOGIN_OWN: LazyLock<Vec<(String, String)>> = LazyLock::new(|| with(&LOGIN));
	/// [`fallback`]'s with it, until the login shell answers.
	static FALLBACK_OWN: LazyLock<Vec<(String, String)>> = LazyLock::new(|| with(fallback()));
	/// [`CAPTURED`] with it, once the login shell has answered.
	static CAPTURED_OWN: OnceLock<Vec<(String, String)>> = OnceLock::new();
	if own().is_none() {
		return env;
	}
	if std::ptr::eq(env, LOGIN.as_slice()) {
		&LOGIN_OWN
	} else if std::ptr::eq(env, fallback()) {
		&FALLBACK_OWN
	} else {
		CAPTURED_OWN.get_or_init(|| with(env))
	}
}

/// The app's command line, as its programs run it ([`own_bin`]).
#[cfg(unix)]
#[derive(Debug)]
struct OwnBin {
	/// Its folder, which goes first on `PATH`.
	dir:  String,
	/// Its name there.
	name: String,
	/// The executable it is, canonical.
	exe:  PathBuf,
}

/// The app's command line when it asks for it ([`App::own_bin`]).
#[cfg(unix)]
fn own() -> Option<&'static OwnBin> {
	static OWN: LazyLock<Option<OwnBin>> = LazyLock::new(|| {
		if !app().own_bin {
			return None;
		}
		let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
		let own = own_bin_of(&exe);
		tracing::debug!(?own, "the app's command line on its programs' PATH");
		own
	});
	OWN.as_ref()
}

/// The command line of the app whose executable is `exe` (canonical): its
/// folder is a macOS app bundle's `Contents/MacOS` ([`bundle_bin`]: a
/// helper's programs run the app's), else `exe`'s own. `None` for a folder
/// a `PATH` can't name (not UTF-8, or holding `:`).
#[cfg(unix)]
fn own_bin_of(exe: &Path) -> Option<OwnBin> {
	let name = exe.file_name()?.to_str()?.to_owned();
	#[cfg(target_os = "macos")]
	let dir = bundle_bin(exe).or_else(|| exe.parent().map(Path::to_path_buf))?;
	#[cfg(not(target_os = "macos"))]
	let dir = exe.parent()?.to_path_buf();
	let exe = std::fs::canonicalize(dir.join(&name)).unwrap_or_else(|_| exe.to_path_buf());
	let dir = dir.into_os_string().into_string().ok()?;
	(!dir.contains(':')).then_some(OwnBin { dir, name, exe })
}

/// The folder of the app's command line.
///
/// Its programs have it first on their `PATH` unless that runs it already:
/// a macOS app bundle's `Contents/MacOS`, else the folder of its executable.
/// `None` unless the app asks for it ([`App::own_bin`]).
#[cfg(unix)]
pub fn own_bin() -> Option<&'static Path> {
	own().map(|own| Path::new(&own.dir))
}

/// [`own_bin`] when `path` (a `PATH` value) starts with it.
///
/// That is where [`pane`] put it, the `PATH` running no command of its name
/// or another build's. A terminal puts it first again after an interactive
/// shell's startup files; `None` when it need not.
#[cfg(unix)]
pub fn own_bin_leading(path: &str) -> Option<&'static Path> {
	let own = own()?;
	(path.split(':').next() == Some(own.dir.as_str())).then(|| Path::new(&own.dir))
}

/// The `Contents/MacOS` of the app executable `exe` is of: its own folder,
/// or for a helper app the app's bundle carries
/// (`App.app/Contents/Helpers/Helper.app`) the app's, so the command-line
/// tool the helper's programs run is the app's, not the background
/// helper's. `None` outside a bundle.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn bundle_bin(exe: &Path) -> Option<PathBuf> {
	let dir = exe.parent().filter(|dir| dir.ends_with("Contents/MacOS"))?;
	let app = dir
		.parent()
		.and_then(Path::parent)
		.and_then(Path::parent)
		.filter(|helpers| helpers.ends_with("Contents/Helpers"))
		.map(|helpers| helpers.with_file_name("MacOS"))
		.filter(|app| app.is_dir());
	Some(app.unwrap_or_else(|| dir.to_owned()))
}

/// `env` with `own`'s folder first on its `PATH`, once, unless the command
/// of its name that `PATH` runs is `own`'s executable already.
#[cfg(unix)]
fn path_leading(env: &[(String, String)], own: &OwnBin) -> Vec<(String, String)> {
	let mut env = env.to_vec();
	let path = env
		.iter()
		.find(|(key, _)| key == "PATH")
		.map_or_default(|(_, path)| path.as_str());
	let runs = which(&own.name, path.as_ref(), None)
		.and_then(|found| std::fs::canonicalize(found).ok())
		.is_some_and(|found| found == own.exe);
	if !runs {
		let mut leading = own.dir.clone();
		if !path.is_empty() {
			for entry in path.split(':').filter(|entry| *entry != own.dir) {
				leading.push(':');
				leading.push_str(entry);
			}
		}
		set(&mut env, "PATH", leading);
	}
	env
}

/// The `PATH` an interactive login shell builds ([`login_vars`]): where a
/// terminal's prompt finds programs. `None` while the login shell has not
/// answered; asks and waits as [`direct`] does.
#[cfg(unix)]
pub fn shell_path() -> Option<&'static str> {
	shell_var("PATH")
}

/// Variable `name` as an interactive login shell sets it ([`login_vars`]),
/// such as the `SSH_AUTH_SOCK` a user's startup files point at their own
/// agent. `None` when unset or while the login shell has not answered;
/// asks and waits as [`direct`] does.
#[cfg(unix)]
pub fn shell_var(name: &str) -> Option<&'static str> {
	direct();
	CAPTURED
		.get()?
		.iter()
		.find(|(key, _)| key == name)
		.map(|(_, value)| value.as_str())
}

/// The `PATH` an interactive login shell builds now, asked afresh.
///
/// [`shell_path`] keeps its first answer for the life of the process; this
/// is for a caller that just changed what startup files test, such as
/// creating `~/.local/bin`. `None` when the login shell fails or takes longer
/// than [`RETRY_CAPTURE_TIMEOUT`].
#[cfg(unix)]
pub fn fresh_shell_path() -> Option<String> {
	login_vars(shell(), &LOGIN, app().capture, RETRY_CAPTURE_TIMEOUT)?
		.vars
		.into_iter()
		.find(|(key, _)| *key == "PATH")
		.and_then(|(_, path)| path)
}

/// Has the login shell asked for its `PATH` ([`direct`]) in the background,
/// so the first program run need not wait for it.
///
/// A daemon calls it as it
/// starts. In the user class: that program waits for this ask when it comes
/// before the answer.
#[cfg(unix)]
pub fn warm() {
	let warm = Builder::new("login-path-warm", Qos::User).spawn(|| {
		direct();
	});
	if let Err(error) = warm {
		tracing::warn!(error = %error, "cannot start login environment capture");
	}
}

/// The current background capture. Dropping its sender wakes all waiters.
#[cfg(unix)]
static RETRY: parking_lot::Mutex<Option<flume::Receiver<()>>> = parking_lot::Mutex::new(None);

/// After a failed lookup, wait for the current capture or cancellation.
/// Retry only if a login shell has supplied a different search path.
#[cfg(unix)]
pub fn wait_for_path(path: &std::ffi::OsStr, stop: &flume::Receiver<()>) -> bool {
	let ready = RETRY.lock().clone();
	if let Some(ready) = ready {
		flume::Selector::new()
			.recv(&ready, |_| ())
			.recv(stop, |_| ())
			.wait();
	}
	!stop.is_disconnected()
		&& CAPTURED.get().is_some_and(|vars| {
			with_own_bin(vars)
				.iter()
				.any(|(k, v)| k == "PATH" && path != std::ffi::OsStr::new(v))
		})
}

/// The environment of a program other than an interactive login shell.
///
/// It is a login shell's ([`LOGIN`]) with the `PATH` and XDG base
/// directories an interactive login builds and the other variables it
/// exports ([`login_vars`], [`captured`]).
///
/// The first ask waits for the login shell, up to [`FIRST_CAPTURE_TIMEOUT`];
/// so do asks made meanwhile. Until one answers, every ask gets [`fallback`]
/// at once and has the login shell asked again in the background,
/// one at a time, for up to [`RETRY_CAPTURE_TIMEOUT`]. Once one answers, its
/// `PATH` is kept for the life of the process.
#[cfg(unix)]
fn direct() -> &'static [(String, String)] {
	/// Set once the first ask has been made, which the asks during it wait for.
	static FIRST: OnceLock<()> = OnceLock::new();

	/// Asks the login shell for its environment, keeping its answer.
	fn capture(timeout: Duration) {
		if let Some(answer) = login_vars(shell(), &LOGIN, app().capture, timeout) {
			let _ = CAPTURED.set(captured(LOGIN.clone(), answer));
		}
	}

	FIRST.get_or_init(|| capture(FIRST_CAPTURE_TIMEOUT));
	if let Some(env) = CAPTURED.get() {
		return env;
	}
	let mut retry = RETRY.lock();
	if retry.as_ref().is_none_or(flume::Receiver::is_disconnected) && CAPTURED.get().is_none() {
		let (done, ready) = flume::bounded(0);
		*retry = Some(ready);
		let worker = Builder::new("login-path-retry", Qos::Background).spawn(move || {
			capture(RETRY_CAPTURE_TIMEOUT);
			drop(done);
		});
		if let Err(error) = worker {
			tracing::warn!(error = %error, "cannot start login environment retry");
		}
	}
	drop(retry);
	CAPTURED.get().map_or_else(fallback, Vec::as_slice)
}

/// What a program other than an interactive login shell gets until the login
/// shell answers ([`direct`]): [`LOGIN`] with [`fallback_path`] as `PATH`.
#[cfg(unix)]
fn fallback() -> &'static [(String, String)] {
	/// [`LOGIN`] with its `PATH` replaced; `None` when that changes nothing.
	static FALLBACK: LazyLock<Option<Vec<(String, String)>>> = LazyLock::new(|| {
		let get = |key: &str| {
			LOGIN
				.iter()
				.find(|(k, _)| k == key)
				.map(|(_, v)| v.as_str())
		};
		let dirs = if cfg!(target_os = "linux") {
			nix_dirs(get("HOME"), get("USER"))
		} else {
			Vec::new()
		};
		let base = get("PATH").unwrap_or(DEFAULT_PATH);
		let path = path_before_base(&dirs, base, &|dir: &Path| dir.is_dir());
		tracing::debug!(path = %path, "fallback PATH until the login shell answers");
		(get("PATH") != Some(path.as_str())).then(|| {
			let mut env = LOGIN.clone();
			set(&mut env, "PATH", path);
			env
		})
	});
	FALLBACK.as_deref().unwrap_or(LOGIN.as_slice())
}

/// The `PATH` a program other than an interactive login shell gets until it
/// answers.
///
/// [`LOGIN`]'s `PATH` ([`DEFAULT_PATH`], with WSL's Windows interop
/// directories after it on WSL unless disabled in `/etc/wsl.conf`), after the
/// Nix profiles that exist on Linux ([`nix_dirs`]): where a caller that cannot
/// wait for [`shell_path`] looks for programs.
#[cfg(unix)]
pub fn fallback_path() -> &'static str {
	fallback()
		.iter()
		.find(|(key, _)| key == "PATH")
		.map_or(DEFAULT_PATH, |(_, path)| path.as_str())
}

/// Where Nix puts the programs of the user with `home` and login name `user`,
/// in the order NixOS has them on `PATH`: the user's own profile, the per-user
/// profile and the system's.
#[cfg(unix)]
pub(crate) fn nix_dirs(home: Option<&str>, user: Option<&str>) -> Vec<PathBuf> {
	let own = home
		.filter(|home| !home.is_empty())
		.map(|home| Path::new(home).join(".nix-profile").join("bin"));
	let per_user = user
		.filter(|user| !user.is_empty() && !user.contains('/'))
		.map(|user| Path::new("/etc/profiles/per-user").join(user).join("bin"));
	own.into_iter()
		.chain(per_user)
		.chain([PathBuf::from(NIX_SYSTEM_BIN)])
		.collect()
}

/// Those of `dirs` that `exists` says are there, in their order and each
/// once; a directory already on `base`, or whose name holds the separator, is
/// left out.
#[cfg(unix)]
fn filter_path_dirs<'a>(
	dirs: &'a [PathBuf],
	base: &str,
	exists: &dyn Fn(&Path) -> bool,
) -> Vec<&'a str> {
	let mut entries: Vec<&str> = Vec::new();
	for dir in dirs {
		let Some(name) = dir.to_str() else {
			continue;
		};
		if name.contains(':')
			|| entries.contains(&name)
			|| base.split(':').any(|entry| entry == name)
			|| !exists(dir)
		{
			continue;
		}
		entries.push(name);
	}
	entries
}

/// `base` after those of `dirs` that `exists` says are there, in their order
/// and each once ([`filter_path_dirs`]).
#[cfg(unix)]
fn path_before_base(dirs: &[PathBuf], base: &str, exists: &dyn Fn(&Path) -> bool) -> String {
	let mut entries = filter_path_dirs(dirs, base, exists);
	entries.push(base);
	entries.join(":")
}

/// `base` followed by `extra` (already filtered by [`filter_path_dirs`]).
#[cfg(unix)]
fn path_after_filtered(base: &str, extra: &[&str]) -> String {
	let mut entries = Vec::with_capacity(extra.len() + 1);
	entries.push(base);
	entries.extend_from_slice(extra);
	entries.join(":")
}

/// Settings from `/etc/wsl.conf` that govern WSL's Windows `PATH` interop.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WslConf {
	/// `[automount] root`, defaulting to `/mnt/`.
	automount_root:      PathBuf,
	/// Whether `[interop] enabled` is not explicitly `false`/`0`.
	interop_enabled:     bool,
	/// Whether `[interop] appendWindowsPath` is not explicitly `false`/`0`.
	append_windows_path: bool,
}

#[cfg(unix)]
impl Default for WslConf {
	fn default() -> Self {
		Self {
			automount_root:      PathBuf::from("/mnt/"),
			interop_enabled:     true,
			append_windows_path: true,
		}
	}
}

/// Parses a boolean value as WSL's `ParseBool` does: case-insensitive
/// `true`/`false` as well as `1`/`0`.
#[cfg(unix)]
fn parse_wsl_bool(value: &str) -> Option<bool> {
	if value.eq_ignore_ascii_case("true") || value == "1" {
		Some(true)
	} else if value.eq_ignore_ascii_case("false") || value == "0" {
		Some(false)
	} else {
		None
	}
}

/// Parses `[automount] root`, `[interop] enabled`, and
/// `[interop] appendWindowsPath` from `wsl.conf` text.
#[cfg(unix)]
fn parse_wsl_conf(conf: &str) -> WslConf {
	let mut out = WslConf::default();
	let mut section = "";
	for line in conf.lines() {
		let line = line.split(['#', ';']).next().unwrap_or_default().trim();
		if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
			section = name.trim();
			continue;
		}
		let Some((key, value)) = line.split_once('=') else {
			continue;
		};
		let key = key.trim();
		let value = value.trim().trim_matches('"');
		if section.eq_ignore_ascii_case("automount") && key.eq_ignore_ascii_case("root") {
			if !value.is_empty() {
				out.automount_root = PathBuf::from(value);
			}
		} else if section.eq_ignore_ascii_case("interop") {
			if key.eq_ignore_ascii_case("enabled")
				&& let Some(enabled) = parse_wsl_bool(value)
			{
				out.interop_enabled = enabled;
			} else if key.eq_ignore_ascii_case("appendWindowsPath")
				&& let Some(append) = parse_wsl_bool(value)
			{
				out.append_windows_path = append;
			}
		}
	}
	out
}

/// Whether `dir` is under a mounted Windows drive below `automount_root`
/// (e.g. `/mnt/c/Windows/System32`).
#[cfg(unix)]
fn is_wsl_drive_path(dir: &Path, automount_root: &Path) -> bool {
	let Ok(rest) = dir.strip_prefix(automount_root) else {
		return false;
	};
	let Some(drive) = rest.components().next() else {
		return false;
	};
	let drive = drive.as_os_str().to_str().unwrap_or_default();
	drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic()
}

/// `base` followed by WSL's Windows interop directories: drive-mount entries
/// already on `parent_path` (which WSL's `/init` sets before startup files
/// run), or, when a service such as `systemd --user` started with no Windows
/// entries on `PATH`, Windows' core system folders under `<automount_root>/c`.
/// Returns `base` unchanged when `[interop]` disables interop or
/// `appendWindowsPath`. Each candidate is checked with `exists` at most once.
#[cfg(unix)]
fn append_wsl_interop_dirs(
	base: &str,
	parent_path: Option<&str>,
	wsl_conf: &str,
	exists: &dyn Fn(&Path) -> bool,
) -> String {
	let conf = parse_wsl_conf(wsl_conf);
	if !conf.interop_enabled || !conf.append_windows_path {
		return base.to_owned();
	}
	let inherited: Vec<PathBuf> = parent_path
		.into_iter()
		.flat_map(std::env::split_paths)
		.filter(|dir| is_wsl_drive_path(dir, &conf.automount_root))
		.collect();
	let kept = filter_path_dirs(&inherited, base, exists);
	if !kept.is_empty() {
		return path_after_filtered(base, &kept);
	}
	let c_drive = conf.automount_root.join("c");
	let fallback: Vec<PathBuf> =
		["Windows/System32", "Windows", "Windows/System32/WindowsPowerShell/v1.0"]
			.into_iter()
			.map(|rel| c_drive.join(rel))
			.collect();
	let kept = filter_path_dirs(&fallback, base, exists);
	path_after_filtered(base, &kept)
}

/// Whether this Linux host is WSL with Windows binary interop enabled.
#[cfg(unix)]
fn is_wsl_with_interop() -> bool {
	if !cfg!(target_os = "linux") {
		return false;
	}
	let is_wsl = std::fs::read_to_string("/proc/version")
		.is_ok_and(|v| v.to_ascii_lowercase().contains("microsoft"));
	if !is_wsl {
		return false;
	}
	let Ok(entries) = std::fs::read_dir("/proc/sys/fs/binfmt_misc") else {
		return false;
	};
	entries.flatten().any(|entry| {
		entry
			.file_name()
			.to_string_lossy()
			.starts_with("WSLInterop")
			&& std::fs::read_to_string(entry.path())
				.is_ok_and(|status| status.lines().next() == Some("enabled"))
	})
}

/// [`DEFAULT_PATH`] with WSL's Windows interop folders appended when running
/// on WSL with interop enabled.
#[cfg(unix)]
fn default_path_for_host() -> String {
	if !is_wsl_with_interop() {
		return String::from(DEFAULT_PATH);
	}
	let parent_path = std::env::var("PATH").ok();
	let conf = std::fs::read_to_string("/etc/wsl.conf").unwrap_or_default();
	append_wsl_interop_dirs(DEFAULT_PATH, parent_path.as_deref(), &conf, &|dir: &Path| dir.is_dir())
}

/// How the script [`login_vars`] runs in `shell` names `env`: by path
/// ([`USR_BIN_ENV`]) when `usr_bin_env` says it is there, else looked up
/// on the `PATH` the shell's startup files built, past any alias or function
/// (`command`, which nu lacks: its `^` runs the external program), or by bare
/// name in a shell that has neither.
#[cfg(unix)]
fn env_program(shell: &str, usr_bin_env: bool) -> &'static str {
	if usr_bin_env {
		return USR_BIN_ENV;
	}
	let name = Path::new(shell)
		.file_name()
		.and_then(|name| name.to_str())
		.unwrap_or_default();
	match name {
		"nu" => "^env",
		"sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "oksh" | "ash" | "yash" | "fish" => {
			"command env"
		},
		_ => "env",
	}
}

/// The environment a program running as `program` with `args` starts from.
///
/// That is, the user's as the registry has it now ([`user_env`]), not this
/// process's, which a daemon keeps from whenever it started, with the
/// [`App::kept`] variables of this process. `None` inherits this process's,
/// when the user's cannot be read.
#[cfg(windows)]
pub fn pane(_program: &str, _args: &[&str]) -> Option<Cow<'static, [(String, String)]>> {
	let mut env = user_env()
		.inspect_err(|error| {
			tracing::warn!(%error, "cannot read the user's environment; programs inherit Tern's");
		})
		.ok()?;
	for key in app().kept {
		if let Ok(value) = std::env::var(key) {
			env.retain(|(name, _)| !name.eq_ignore_ascii_case(key));
			env.push(((*key).to_owned(), value));
		}
	}
	Some(Cow::Owned(env))
}

/// The environment a new login of this process's user gets
/// (`CreateEnvironmentBlock` without this process's): the system's and the
/// user's variables from the registry, `PATH` the system's then the user's,
/// and the profile's folders and the session's volatile variables.
///
/// # Errors
/// When this process's token cannot be opened or the block built.
#[cfg(windows)]
fn user_env() -> std::io::Result<Vec<(String, String)>> {
	use std::{
		io,
		os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
		ptr,
	};

	use windows_sys::Win32::{
		Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
		System::{
			Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
			Threading::{GetCurrentProcess, OpenProcessToken},
		},
	};

	let mut token = ptr::null_mut();
	let access = TOKEN_QUERY | TOKEN_DUPLICATE;
	// SAFETY: the pseudo handle for this process needs no closing, and an
	// out-parameter.
	if unsafe { OpenProcessToken(GetCurrentProcess(), access, &raw mut token) } == 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: a fresh handle nothing else owns.
	let token = unsafe { OwnedHandle::from_raw_handle(token) };
	let mut block = ptr::null_mut();
	// SAFETY: a primary token with query and duplicate access, and an
	// out-parameter the call allocates.
	if unsafe { CreateEnvironmentBlock(&raw mut block, token.as_raw_handle(), 0) } == 0 {
		return Err(io::Error::last_os_error());
	}
	let start = block.cast::<u16>().cast_const();
	let mut len = 0;
	// SAFETY: the block is `KEY=value` strings, each ending in a NUL, and an
	// empty one (a second NUL) after the last: reads stop there.
	while unsafe { *start.add(len) != 0 || *start.add(len + 1) != 0 } {
		len += 1;
	}
	// SAFETY: the `len + 1` units read above, before the closing NULs.
	let env = block_vars(unsafe { std::slice::from_raw_parts(start, len + 1) });
	// SAFETY: built above, destroyed once.
	unsafe { DestroyEnvironmentBlock(block) };
	Ok(env)
}

/// The variables in a Windows environment block's `KEY=value` strings
/// (NUL-separated, UTF-16): a `=` that starts an entry is part of its name
/// (`=C:`); an entry that isn't Unicode, or has no `=`, is left out.
#[cfg(any(windows, test))]
fn block_vars(block: &[u16]) -> Vec<(String, String)> {
	block
		.split(|&unit| unit == 0)
		.filter_map(|entry| {
			let entry = String::from_utf16(entry).ok()?;
			let (at, _) = entry.match_indices('=').find(|&(at, _)| at != 0)?;
			Some((entry[..at].to_owned(), entry[at + 1..].to_owned()))
		})
		.collect()
}

/// An interactive login shell's environment: this user's [`basics`] (what
/// this process was told when the password database has no entry), the
/// user's login shell ([`shell`]) as `SHELL`, and the [`KEPT`] and
/// [`App::kept`] variables of this process.
#[cfg(unix)]
fn local() -> Vec<(String, String)> {
	let kept = app().kept;
	let mut env = Account::current().map_or_else(
		|| {
			let told = ["HOME", "USER", "LOGNAME"]
				.into_iter()
				.filter_map(|key| Some((key.to_owned(), std::env::var(key).ok()?)));
			told
				.chain([(String::from("PATH"), String::from(DEFAULT_PATH))])
				.collect()
		},
		|account| basics(&account),
	);
	set(&mut env, "PATH", default_path_for_host());
	set(&mut env, "SHELL", shell().to_owned());
	env.extend(
		std::env::vars_os()
			.filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
			.filter(|(key, _)| is_kept(key, kept)),
	);
	env
}

/// The user's login shell ([`login_shell`], resolved once): what a fresh
/// login runs, and what [`pane`] asks for its `PATH`.
#[cfg(unix)]
pub fn shell() -> &'static str {
	static PROGRAM: LazyLock<String> = LazyLock::new(|| {
		login_shell(
			&|key| std::env::var_os(key).map(PathBuf::from),
			&|| Account::current().and_then(|account| account.shell),
			&stencil_os::path::executable,
		)
	});
	PROGRAM.as_str()
}

/// The user's login shell: `$SHELL` when it names an executable, else the
/// passwd entry's shell when executable, else the first of zsh, bash and sh
/// on `$PATH`, else `/bin/sh`. `env` reads the environment, `passwd` the
/// passwd entry's shell, `executable` whether a path is an executable file.
#[cfg(unix)]
fn login_shell(
	env: &dyn Fn(&str) -> Option<PathBuf>,
	passwd: &dyn Fn() -> Option<PathBuf>,
	executable: &dyn Fn(&Path) -> bool,
) -> String {
	let named = |p: &PathBuf| p.is_absolute() && executable(p);
	env("SHELL")
		.filter(named)
		.or_else(|| passwd().filter(named))
		.or_else(|| {
			let path = env("PATH")?;
			["zsh", "bash", "sh"].iter().find_map(|name| {
				std::env::split_paths(&path)
					.map(|dir| dir.join(name))
					.find(|p| named(p))
			})
		})
		.and_then(|p| p.into_string().ok())
		.unwrap_or_else(|| String::from("/bin/sh"))
}

/// The environment `shell` exports as an interactive login shell started
/// with `env` ([`Answer`]): what `env -0` prints between [`MARK`] lines
/// through `-l -i -c`, so what its startup files print is left out
/// ([`marked`]). `None` when it fails, prints no `PATH` or takes longer than
/// `timeout`. `marker` ([`App::capture`]), when given, is set to `1` for the
/// shell and left out of the answer.
///
/// The shell runs in a session of its own, without a terminal to take over
/// when this process has one. Once it has answered or run out of time, it goes
/// with everything left in its session: its logout files, and what its startup
/// files left running, which could hold the output open.
/// The variable choosing xonsh's history backend (`dummy` keeps none).
#[cfg(unix)]
const XONSH_HISTORY_BACKEND: &str = "XONSH_HISTORY_BACKEND";

#[cfg(unix)]
fn login_vars(
	shell: &str,
	env: &[(String, String)],
	marker: Option<&str>,
	timeout: Duration,
) -> Option<Answer> {
	let _span = tracing::debug_span!("login_environment").entered();
	let started = Instant::now();
	let home = env
		.iter()
		.find(|(key, _)| key == "HOME")
		.map(|(_, home)| home.as_str())
		.filter(|home| Path::new(home).is_dir())
		.unwrap_or("/");
	// One line POSIX shells, fish and nu all run: `;` and single quotes, no
	// `||` or `$`, and no command that fails (which ends it under `set -e`
	// and in nu) as a variable the shell lacks is just not printed. `env` by
	// path when it is there, so no alias or builtin stands in; `-0` ends each
	// entry with a NUL so a value keeps its newlines.
	let env_program = env_program(shell, stencil_os::path::executable(Path::new(USR_BIN_ENV)));
	let script = format!("printf '{MARK}\\n'; {env_program} -0; printf '{MARK}\\n'");
	let mut command = Command::new(shell);
	command
		.args(["-l", "-i", "-c", &script])
		.env_clear()
		.envs(env.iter().map(|(key, value)| (key, value)))
		.current_dir(home)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null());
	if let Some(marker) = marker {
		command.env(marker, "1");
	}
	// An interactive xonsh opens a history session (a file in the user's
	// data directory) for every start, this one's too: it gets none, unless
	// the environment names a backend.
	let xonsh_quiet = Path::new(shell)
		.file_name()
		.is_some_and(|name| name == "xonsh")
		&& !env.iter().any(|(key, _)| key == XONSH_HISTORY_BACKEND);
	if xonsh_quiet {
		command.env(XONSH_HISTORY_BACKEND, "dummy");
	}
	stencil_os::process::in_new_session(&mut command);
	let mut child = command
		.spawn()
		.inspect_err(|error| {
			tracing::warn!(error = %error, "cannot start login environment capture");
		})
		.ok()?;
	let (tx, rx) = flume::bounded(1);
	let reader = child.stdout.take().map(|stdout| {
		Builder::new("login-path", Qos::User).spawn(move || {
			let _ = tx.send(marked(stdout));
		})
	});
	let vars = match reader {
		Some(Ok(_)) => match rx.recv_timeout(timeout) {
			Ok(Ok(mut vars)) => {
				vars
					.exported
					.retain(|(key, _)| Some(key.as_str()) != marker);
				if xonsh_quiet {
					// The backend set here, and the file of this run's
					// session (none), are this run's alone.
					vars
						.exported
						.retain(|(key, _)| key != XONSH_HISTORY_BACKEND && key != "XONSH_HISTORY_FILE");
				}
				Ok(vars)
			},
			Ok(Err(reason)) => Err(reason),
			Err(_) => Err("the shell took too long"),
		},
		Some(Err(error)) => {
			tracing::warn!(error = %error, "cannot start login environment reader");
			Err("no reader")
		},
		None => Err("no output"),
	};
	// The child leads its own session's process group until reaped below.
	let _ = stencil_os::process::signal_group(child.id(), stencil_os::process::Signal::Kill);
	let _ = child.wait();
	tracing::debug!(
		elapsed = ?started.elapsed(),
		success = vars.is_ok(),
		"login environment capture ended"
	);
	if let Err(reason) = vars {
		/// Whether a failed capture has been warned about, so retries only
		/// log at debug.
		static WARNED: AtomicBool = AtomicBool::new(false);
		if WARNED.swap(true, Ordering::Relaxed) {
			tracing::debug!(reason, shell, env_program, ?timeout, "login environment capture failed");
		} else {
			tracing::warn!(reason, shell, env_program, ?timeout, "login environment capture failed");
		}
	}
	vars.ok()
}

/// Reads through the closing mark without waiting for the shell to exit.
///
/// A startup file may print before the opening mark. Inside the environment
/// only a NUL ends a value, so a mark on a line in a value closes nothing.
#[cfg(unix)]
fn marked(stdout: impl io::Read) -> Result<Answer, &'static str> {
	const CHUNK: u64 = 8 * 1024;
	let mut reader = io::BufReader::new(stdout).take(CHUNK);
	let mark = format!("{MARK}\n");
	let mut out = Vec::new();
	let mut in_env = false;
	let env = loop {
		let n = reader
			.read_until(b'\n', &mut out)
			.inspect_err(|error| {
				tracing::warn!(error = %error, "cannot read login environment capture");
			})
			.map_err(|_| "cannot read login environment capture")?;
		if n == 0 {
			return Err(NO_PATH);
		}
		if !in_env {
			if out.ends_with(mark.as_bytes()) {
				in_env = true;
				out.clear();
				// Bound the environment even if its closing mark never comes.
				reader.set_limit(8 * 1024 * 1024);
			} else if reader.limit() == 0 {
				// Discard startup output, keeping a possible partial mark.
				out.drain(..out.len().saturating_sub(mark.len() - 1));
				reader.set_limit(CHUNK);
			}
		} else if let Some(env) = out.strip_suffix(mark.as_bytes())
			&& (env.is_empty() || env.ends_with(b"\0"))
		{
			break env;
		} else if reader.limit() == 0 {
			return Err(CAPTURE_LIMIT_REACHED);
		}
	};
	let mut vars: Vec<_> = CAPTURED_VARS.into_iter().map(|key| (key, None)).collect();
	let mut exported = Vec::new();
	for entry in env.split(|&byte| byte == 0) {
		let Some(eq) = entry.iter().position(|&byte| byte == b'=') else {
			continue;
		};
		let (key, value) = (&entry[..eq], &entry[eq + 1..]);
		if let Some(var) = vars.iter_mut().find(|(name, _)| name.as_bytes() == key) {
			var.1 = (!value.is_empty()).then(|| String::from_utf8_lossy(value).into_owned());
		} else if !value.is_empty()
			&& let Ok(key) = std::str::from_utf8(key)
			&& !key.is_empty()
			&& !SESSION_VARS.contains(&key)
		{
			exported.push((key.to_owned(), String::from_utf8_lossy(value).into_owned()));
		}
	}
	vars[0].1.as_ref().ok_or(NO_PATH)?;
	Ok(Answer { vars, exported })
}

/// `env` with what a login shell answered ([`login_vars`]): the
/// [`CAPTURED_VARS`] it has set, those it lacks removed, so a value this
/// process passed on does not outlive the shell unsetting it; then every
/// other variable it exports, its value winning.
#[cfg(unix)]
fn captured(mut env: Vec<(String, String)>, answer: Answer) -> Vec<(String, String)> {
	for (key, value) in answer.vars {
		match value {
			Some(value) => set(&mut env, key, value),
			None => env.retain(|(existing, _)| existing != key),
		}
	}
	for (key, value) in answer.exported {
		set(&mut env, &key, value);
	}
	env
}

/// Sets `key` in `env`, replacing an earlier entry with the same key.
#[cfg(unix)]
fn set(env: &mut Vec<(String, String)>, key: &str, value: String) {
	match env.iter_mut().find(|(existing, _)| existing == key) {
		Some(entry) => entry.1 = value,
		None => env.push((key.to_owned(), value)),
	}
}

#[cfg(all(test, unix))]
mod tests {
	use super::*;

	#[test]
	fn closing_the_last_document_cancels_a_pending_path_wait() {
		let (capture, ready) = flume::bounded(0);
		let previous = RETRY.lock().replace(ready);
		let (alive, stop) = flume::bounded(0);
		let (done, result) = flume::bounded(1);
		let waiter = Builder::new("wait-for-login", Qos::Utility)
			.spawn(move || done.send(wait_for_path("".as_ref(), &stop)).unwrap())
			.unwrap();
		// Cancel only once the production wait has subscribed to the capture.
		let deadline = Instant::now() + Duration::from_secs(5);
		while capture.receiver_count() == 1 {
			assert!(Instant::now() < deadline, "login wait never started");
			std::thread::yield_now();
		}
		drop(alive);
		let canceled = result.recv_deadline(deadline);
		*RETRY.lock() = previous;
		drop(capture);
		waiter.join().unwrap();
		assert_eq!(canceled, Ok(false));
	}

	#[test]
	fn a_bundled_helpers_programs_run_the_apps_command_line() {
		let root = std::env::temp_dir().join(format!("stencil-login-bin-{}", std::process::id()));
		let app = root.join("App.app/Contents/MacOS");
		let helper = root.join("App.app/Contents/Helpers/App Helper.app/Contents/MacOS");
		std::fs::create_dir_all(&helper).unwrap();
		// A helper outside an app's bundle keeps its own.
		assert_eq!(bundle_bin(&helper.join("app")), Some(helper.clone()));
		std::fs::create_dir_all(&app).unwrap();
		assert_eq!(bundle_bin(&helper.join("app")), Some(app.clone()));
		assert_eq!(bundle_bin(&app.join("app")), Some(app));
		assert_eq!(bundle_bin(&root.join("app")), None);
		std::fs::remove_dir_all(&root).unwrap();
	}

	#[test]
	fn keeps_session_families() {
		assert!(is_kept("KDE_SESSION_VERSION", &[]));
		assert!(is_kept("KDE_FULL_SESSION", &[]));
		assert!(is_kept("LC_ALL", &[]));
		assert!(is_kept("LANG", &[]));
		assert!(is_kept("XAUTHORITY", &[]), "X clients need the display's cookie");
		assert!(is_kept("HYPRLAND_INSTANCE_SIGNATURE", &[]), "hyprctl needs its instance");
		assert!(is_kept("WSL_DISTRO_NAME", &[]), "programs in WSL read the distro name");
		assert!(is_kept("WSL_INTEROP", &[]), "WSL interop tools read the interop socket");
		assert!(is_kept("WSLENV", &[]));
		assert!(is_kept("WSL2_GUI_APPS_ENABLED", &[]));
		assert!(is_kept("TERN_HOME", &["TERN_HOME"]));
		assert!(!is_kept("NO_COLOR", &[]));
		assert!(!is_kept("KDEDIR", &[]));
	}

	#[test]
	fn desktop_session_allowlist_filters_narrowly() {
		for allowed in [
			"DISPLAY",
			"XAUTHORITY",
			"WAYLAND_DISPLAY",
			"XDG_RUNTIME_DIR",
			"XDG_CURRENT_DESKTOP",
			"XDG_CONFIG_DIRS",
			"DBUS_SESSION_BUS_ADDRESS",
			"HYPRLAND_INSTANCE_SIGNATURE",
			"SWAYSOCK",
			"I3SOCK",
			"NIRI_SOCKET",
			"XDG_SESSION_TYPE",
			"XDG_SESSION_DESKTOP",
			"KDE_SESSION_VERSION",
			"KDE_FULL_SESSION",
		] {
			assert!(is_desktop_session(allowed), "{allowed} should be allowlisted");
		}
		for denied in [
			"PATH",
			"HOME",
			"LD_PRELOAD",
			"NO_COLOR",
			"CI",
			"SSH_AUTH_SOCK",
			"XDG_CONFIG_HOME",
			"KDEDIR",
			"KDE_",
			"XDG_SESSION_",
			"KDE_BAD-NAME",
			"XDG_SESSION_BAD=1",
			"KDE_NUL\0KEY",
		] {
			assert!(!is_desktop_session(denied), "{denied} should be rejected");
		}

		let oversized = "x".repeat(MAX_DESKTOP_SESSION_VALUE + 1);
		let filtered = filter_desktop_session([
			("DISPLAY", ":0"),
			("WAYLAND_DISPLAY", "wayland-0"),
			("XAUTHORITY", "/run/user/1000/.mutter-Xwaylandauth.1"),
			("XDG_SESSION_TYPE", "wayland"),
			("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
			("SWAYSOCK", ""),
			("I3SOCK", "has\0nul"),
			("NIRI_SOCKET", oversized.as_str()),
			("NO_COLOR", "1"),
			("LD_PRELOAD", "/tmp/evil.so"),
		]);
		assert_eq!(
			filtered,
			BTreeMap::from([
				(
					String::from("DBUS_SESSION_BUS_ADDRESS"),
					String::from("unix:path=/run/user/1000/bus")
				),
				(String::from("DISPLAY"), String::from(":0")),
				(String::from("WAYLAND_DISPLAY"), String::from("wayland-0")),
				(String::from("XAUTHORITY"), String::from("/run/user/1000/.mutter-Xwaylandauth.1")),
				(String::from("XDG_SESSION_TYPE"), String::from("wayland")),
			])
		);

		let many = (0..(MAX_DESKTOP_SESSION_VARS + 10))
			.map(|i| (format!("XDG_SESSION_VAR_{i}"), String::from("1")));
		assert_eq!(filter_desktop_session(many).len(), MAX_DESKTOP_SESSION_VARS);
	}

	/// A home holding `files` (name, contents) and the environment a capture
	/// in it starts from; `None` without `/bin/zsh`.
	fn zsh_home(name: &str, files: &[(&str, &str)]) -> Option<(PathBuf, Vec<(String, String)>)> {
		if !Path::new("/bin/zsh").exists() {
			return None;
		}
		let home = std::env::temp_dir().join(format!("stencil-login-{name}-{}", std::process::id()));
		std::fs::create_dir_all(&home).unwrap();
		for (file, contents) in files {
			std::fs::write(home.join(file), contents).unwrap();
		}
		let env = vec![
			(String::from("HOME"), home.display().to_string()),
			(String::from("PATH"), String::from(DEFAULT_PATH)),
		];
		Some((home, env))
	}

	/// The captured `key`, `None` when `vars` lacks it.
	fn var<'a>(vars: &'a [(&str, Option<String>)], key: &str) -> Option<&'a str> {
		vars
			.iter()
			.find(|(name, _)| *name == key)
			.and_then(|(_, value)| value.as_deref())
	}

	#[test]
	fn the_path_and_xdg_dirs_come_from_zshrc_too_without_what_startup_files_print() {
		let Some((home, env)) = zsh_home("zshrc", &[
			(".zprofile", "echo profile says hi\n"),
			(
				".zshrc",
				"echo zshrc banner\nexport PATH=\"$HOME/rc-bin:$PATH\"\nexport \
				 XDG_DATA_HOME=\"$HOME/data\"\nexport CLINE_API_KEY=\"secret key\"\nexport \
				 GPG_TTY=$(tty)\n",
			),
			(".zlogout", "echo bye\n"),
		]) else {
			return;
		};
		let answer = login_vars("/bin/zsh", &env, None, Duration::from_secs(10));
		std::fs::remove_dir_all(&home).unwrap();
		let answer = answer.expect("the shell answers");
		// What `.zshrc` exports reaches an agent block (`zsh -l -c`), which
		// never reads it; the capture's own session doesn't.
		let exported = |key: &str| {
			answer
				.exported
				.iter()
				.find(|(k, _)| k == key)
				.map(|(_, v)| v.as_str())
		};
		assert_eq!(exported("CLINE_API_KEY"), Some("secret key"));
		for session in ["PWD", "SHLVL", "GPG_TTY", "PATH", "XDG_DATA_HOME"] {
			assert_eq!(exported(session), None, "{session}");
		}
		let vars = &answer.vars;
		let path = vars[0].1.as_deref().expect("a PATH");
		assert_eq!(vars[0].0, "PATH");
		assert!(path.starts_with(&format!("{}/rc-bin:", home.display())), "{path}");
		assert!(!path.contains(char::is_whitespace), "{path}");
		// omp keeps its data under `$XDG_DATA_HOME/omp` when the shell sets it.
		assert_eq!(vars[1..], [
			("XDG_CONFIG_HOME", None),
			("XDG_DATA_HOME", Some(format!("{}/data", home.display()))),
			("XDG_STATE_HOME", None),
			("XDG_CACHE_HOME", None),
		]);
	}

	/// A login xonsh asked for its environment opens no history session in
	/// the user's data directory, and the answer holds none of that.
	#[test]
	fn a_xonsh_capture_keeps_no_history_session() {
		let Some(xonsh) = std::env::var_os("PATH").and_then(|path| {
			std::env::split_paths(&path)
				.map(|dir| dir.join("xonsh"))
				.find(|xonsh| xonsh.is_file())
		}) else {
			return;
		};
		let home = std::env::temp_dir().join(format!("stencil-login-xonsh-{}", std::process::id()));
		std::fs::create_dir_all(&home).unwrap();
		let env = vec![
			(String::from("HOME"), home.display().to_string()),
			(String::from("PATH"), String::from(DEFAULT_PATH)),
		];
		let answer = login_vars(&xonsh.to_string_lossy(), &env, None, Duration::from_secs(30));
		let sessions =
			std::fs::read_dir(home.join(".local/share/xonsh/history_json")).map_or(0, Iterator::count);
		std::fs::remove_dir_all(&home).unwrap();
		let answer = answer.expect("xonsh answers");
		assert!(
			answer
				.exported
				.iter()
				.any(|(key, _)| key == "XONSH_VERSION")
		);
		assert!(
			!answer
				.exported
				.iter()
				.any(|(key, _)| key == XONSH_HISTORY_BACKEND || key == "XONSH_HISTORY_FILE"),
			"{:?}",
			answer.exported
		);
		assert_eq!(sessions, 0, "the capture kept a history session");
	}

	#[test]
	fn the_capture_shell_alone_sees_the_marker_and_the_answer_leaves_it_out() {
		let Some((home, env)) = zsh_home("marker", &[(
			".zshrc",
			concat!(
				"export SAW=\"${TERN_ENV_CAPTURE:-prompt}\"\n",
				"[ -n \"$TERN_ENV_CAPTURE\" ] && return\n",
				"export AGENT=started\n",
			),
		)]) else {
			return;
		};
		let marked = login_vars("/bin/zsh", &env, Some("TERN_ENV_CAPTURE"), Duration::from_secs(10));
		let unmarked = login_vars("/bin/zsh", &env, None, Duration::from_secs(10));
		std::fs::remove_dir_all(&home).unwrap();
		let exported = |answer: &Answer, key: &str| {
			answer
				.exported
				.iter()
				.find(|(k, _)| k == key)
				.map(|(_, v)| v.clone())
		};
		let marked = marked.expect("the shell answers");
		assert_eq!(exported(&marked, "SAW").as_deref(), Some("1"));
		assert_eq!(exported(&marked, "AGENT"), None, "the startup file skipped the rest");
		assert_eq!(exported(&marked, "TERN_ENV_CAPTURE"), None, "never passed on");
		let unmarked = unmarked.expect("the shell answers");
		assert_eq!(exported(&unmarked, "SAW").as_deref(), Some("prompt"));
		assert_eq!(exported(&unmarked, "AGENT").as_deref(), Some("started"));
	}

	#[test]
	fn a_strict_profile_lacking_xdg_dirs_still_answers() {
		let Some((home, env)) = zsh_home("strict", &[(
			".zshrc",
			"set -e\nexport PATH=\"$HOME/rc-bin:$PATH\"\nexport XDG_STATE_HOME=\"$HOME/state\"\n",
		)]) else {
			return;
		};
		let answer = login_vars("/bin/zsh", &env, None, Duration::from_secs(10));
		std::fs::remove_dir_all(&home).unwrap();
		let vars = answer.expect("the shell answers despite `set -e`").vars;
		let path = var(&vars, "PATH").expect("a PATH");
		assert!(path.starts_with(&format!("{}/rc-bin:", home.display())), "{path}");
		assert_eq!(var(&vars, "XDG_DATA_HOME"), None);
		assert_eq!(var(&vars, "XDG_CACHE_HOME"), None);
		assert_eq!(var(&vars, "XDG_STATE_HOME"), Some(format!("{}/state", home.display()).as_str()));
	}

	#[test]
	fn what_the_shell_unsets_or_empties_is_gone_and_what_it_sets_wins() {
		let Some((home, mut env)) = zsh_home("unset", &[(
			".zshrc",
			"unset XDG_DATA_HOME\nexport XDG_CONFIG_HOME=\nexport XDG_CACHE_HOME=\"$HOME/cache \"\n",
		)]) else {
			return;
		};
		for (key, value) in [
			("XDG_DATA_HOME", "/stale/data"),
			("XDG_CONFIG_HOME", "/stale/config"),
			("XDG_STATE_HOME", "/kept/state"),
			("XDG_CACHE_HOME", "/stale/cache"),
		] {
			env.push((key.to_owned(), value.to_owned()));
		}
		let vars = login_vars("/bin/zsh", &env, None, Duration::from_secs(10));
		std::fs::remove_dir_all(&home).unwrap();
		let env = captured(env, vars.expect("the shell answers"));
		let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
		assert_eq!(get("XDG_DATA_HOME"), None, "unset by the shell");
		assert_eq!(get("XDG_CONFIG_HOME"), None, "emptied by the shell");
		assert_eq!(get("XDG_STATE_HOME"), Some("/kept/state"), "left alone by the shell");
		// A directory whose name ends in a space keeps it.
		assert_eq!(get("XDG_CACHE_HOME"), Some(format!("{}/cache ", home.display()).as_str()));
		assert_eq!(env.iter().filter(|(k, _)| k == "PATH").count(), 1);
	}

	#[test]
	fn the_captured_vars_replace_and_remove_the_inherited_ones() {
		let env = vec![
			(String::from("HOME"), String::from("/home/me")),
			(String::from("SSH_AUTH_SOCK"), String::from("/launchd/agent")),
			(String::from("PATH"), String::from(DEFAULT_PATH)),
			(String::from("XDG_DATA_HOME"), String::from("/stale")),
		];
		let env = captured(env, Answer {
			vars:     vec![
				("PATH", Some(String::from("/a:/b"))),
				("XDG_CONFIG_HOME", Some(String::from("/conf"))),
				("XDG_DATA_HOME", None),
				("XDG_STATE_HOME", None),
				("XDG_CACHE_HOME", None),
			],
			exported: vec![
				(String::from("SSH_AUTH_SOCK"), String::from("/rc/agent")),
				(String::from("COPILOT_MODEL"), String::from("own")),
			],
		});
		assert_eq!(env, [
			(String::from("HOME"), String::from("/home/me")),
			(String::from("SSH_AUTH_SOCK"), String::from("/rc/agent")),
			(String::from("PATH"), String::from("/a:/b")),
			(String::from("XDG_CONFIG_HOME"), String::from("/conf")),
			(String::from("COPILOT_MODEL"), String::from("own")),
		]);
	}

	#[test]
	fn the_own_bin_leads_the_path_unless_it_runs_the_own_command_already() {
		use std::os::unix::fs::{PermissionsExt as _, symlink};
		let root = std::env::temp_dir().join(format!("stencil-login-own-{}", std::process::id()));
		let (own_dir, old, linked) = (root.join("build"), root.join("old"), root.join("linked"));
		for dir in [&own_dir, &old, &linked] {
			std::fs::create_dir_all(dir).unwrap();
		}
		let exe = own_dir.join("app");
		std::fs::write(&exe, "#!/bin/sh\n").unwrap();
		std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
		let root = std::fs::canonicalize(&root).unwrap();
		let own = own_bin_of(&std::fs::canonicalize(&exe).unwrap()).expect("own bin");
		let dir = own.dir.clone();
		// A link to another build, ahead of the own folder.
		let other = root.join("other-app");
		std::fs::write(&other, "#!/bin/sh\n").unwrap();
		std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
		symlink(&other, old.join("app")).unwrap();
		symlink(&own.exe, linked.join("app")).unwrap();
		let old = old.to_str().unwrap();
		let linked = linked.to_str().unwrap();
		let env = |path: Option<String>| {
			let mut env = vec![(String::from("HOME"), String::from("/Users/me"))];
			env.extend(path.map(|path| (String::from("PATH"), path)));
			env
		};
		let path_of = |env: &[(String, String)]| {
			env.iter()
				.find(|(key, _)| key == "PATH")
				.map(|(_, path)| path.clone())
		};
		let stale = env(Some(format!("{old}:{DEFAULT_PATH}:{dir}")));
		let led = path_leading(&stale, &own);
		assert_eq!(led[0], stale[0]);
		assert_eq!(path_of(&led), Some(format!("{dir}:{old}:{DEFAULT_PATH}")), "once, first");
		assert_eq!(path_leading(&led, &own), led, "runs it already");
		// What a shell run under it finds.
		let found = Command::new("/bin/sh")
			.args(["-c", "command -v app"])
			.env_clear()
			.envs(led.iter().map(|(key, value)| (key, value)))
			.output()
			.unwrap();
		assert_eq!(String::from_utf8_lossy(&found.stdout).trim(), format!("{dir}/app"));
		let none = env(Some(String::from(DEFAULT_PATH)));
		assert_eq!(path_of(&path_leading(&none, &own)), Some(format!("{dir}:{DEFAULT_PATH}")));
		// A link to this very executable runs it: the PATH stays as it is.
		let link = env(Some(format!("{linked}:{DEFAULT_PATH}")));
		assert_eq!(path_leading(&link, &own), link);
		assert_eq!(path_of(&path_leading(&env(None), &own)), Some(dir));
		assert_eq!(own_bin_of(Path::new("/a:b/app")).map(|own| own.dir), None);
		std::fs::remove_dir_all(&root).unwrap();
	}

	#[test]
	fn a_job_holding_the_output_open_does_not_hold_up_the_answer() {
		let Some((home, env)) = zsh_home("job", &[(".zshrc", "sleep 30 &\n")]) else {
			return;
		};
		// The job holds the output past the timeout: an answer at all means
		// the capture didn't wait for it.
		let path = login_vars("/bin/zsh", &env, None, Duration::from_secs(10));
		std::fs::remove_dir_all(&home).unwrap();
		assert!(path.is_some());
	}

	#[test]
	fn login_shell_prefers_shell_then_passwd_then_path() {
		let installed = ["/usr/bin/fish", "/run/current-system/sw/bin/bash", "/usr/bin/zsh"];
		let executable = |p: &Path| installed.iter().any(|i| p == Path::new(i));
		let resolve = |shell: Option<&str>, passwd: Option<&str>, path: Option<&str>| {
			let env = |key: &str| match key {
				"SHELL" => shell.map(PathBuf::from),
				"PATH" => path.map(PathBuf::from),
				_ => None,
			};
			login_shell(&env, &|| passwd.map(PathBuf::from), &executable)
		};
		let path = Some("/nowhere:/run/current-system/sw/bin:/usr/bin");
		assert_eq!(resolve(Some("/usr/bin/fish"), Some("/usr/bin/zsh"), path), "/usr/bin/fish");
		// A $SHELL that isn't there (NixOS has no /bin/zsh) falls to passwd.
		assert_eq!(resolve(Some("/bin/zsh"), Some("/usr/bin/fish"), path), "/usr/bin/fish");
		assert_eq!(resolve(None, Some("/bin/bash"), path), "/usr/bin/zsh");
		assert_eq!(
			resolve(None, None, Some("/run/current-system/sw/bin")),
			"/run/current-system/sw/bin/bash"
		);
		assert_eq!(resolve(Some("fish"), None, None), "/bin/sh");
	}

	#[test]
	fn the_vars_count_once_the_closing_mark_is_in() {
		let mark = |text: &str| marked(text.replace('#', MARK).as_bytes());
		assert_eq!(
			mark(concat!(
				"motd\n#\nHOME=/h\0XDG_DATA_HOME=/d\0PATH=/a:/b\0XDG_CONFIG_HOME=\0",
				"SHLVL=1\0EMPTY=\0#\nbye\0\n",
			)),
			Ok(Answer {
				vars:     vec![
					("PATH", Some(String::from("/a:/b"))),
					("XDG_CONFIG_HOME", None),
					("XDG_DATA_HOME", Some(String::from("/d"))),
					("XDG_STATE_HOME", None),
					("XDG_CACHE_HOME", None),
				],
				exported: vec![(String::from("HOME"), String::from("/h"))],
			})
		);
		assert_eq!(mark("motd\n#\nPATH=/a:/b\0XDG_DATA_HOME=/d\0#"), Err(NO_PATH));
		assert_eq!(mark("#\nHOME=/h\0PATH=\0#\n"), Err(NO_PATH));
		let odd = mark("#\nPATH=/a\0F=x\n#\nPATH=/no\0XDG_DATA_HOME= /c=\n/d \0#\n").expect("closed");
		assert_eq!(odd.vars[0].1.as_deref(), Some("/a"), "a mark inside a value closes nothing");
		assert_eq!(odd.exported, [(String::from("F"), format!("x\n{MARK}\nPATH=/no"))]);
		assert_eq!(odd.vars[2].1.as_deref(), Some(" /c=\n/d "), "only the framing goes");
		assert_eq!(mark("no marks at all\n"), Err(NO_PATH));
	}

	#[test]
	fn login_capture_handles_a_split_at_any_byte() {
		let text = format!("banner{MARK}\nPATH=/bin\0A=x\n{MARK}\ny\0{MARK}\n");
		for at in 0..=text.len() {
			let (head, tail) = text.as_bytes().split_at(at);
			let answer = marked(head.chain(tail)).expect("both marks");
			assert_eq!(answer.vars[0].1.as_deref(), Some("/bin"));
			assert_eq!(answer.exported, [(String::from("A"), format!("x\n{MARK}\ny"))]);
		}
	}

	#[test]
	fn login_capture_bounds_the_environment_after_a_long_banner() {
		let env = format!("{MARK}\nPATH=/bin\0{MARK}\n");
		// The opening mark straddles the end of the last chunk.
		let banner = io::repeat(b'x').take(8 * 1024 * 1024 - 1);
		let answer = marked(banner.chain(env.as_bytes())).expect("the banner is discarded");
		assert_eq!(answer.vars[0].1.as_deref(), Some("/bin"));

		let mut oversized = io::repeat(b'x').take(16 * 1024 * 1024);
		let start = format!("{MARK}\nPATH=/bin\0A=");
		assert_eq!(marked(start.as_bytes().chain(&mut oversized)), Err(CAPTURE_LIMIT_REACHED));
		assert!(oversized.limit() > 0);
	}

	#[test]
	fn the_capture_limit_includes_the_closing_newline() {
		let prefix = "PWD=/";
		let start = format!("{MARK}\n{prefix}");
		let end = format!("\0PATH=/bin\0{MARK}\n");
		let capture = |size: usize| {
			let padding = io::repeat(b'x').take((size - prefix.len() - end.len()) as u64);
			marked(start.as_bytes().chain(padding).chain(end.as_bytes()))
		};
		let limit = 8 * 1024 * 1024;
		let answer = capture(limit).expect("the closing newline fits");
		assert_eq!(answer.vars[0].1.as_deref(), Some("/bin"));
		assert_eq!(capture(limit + 1), Err(CAPTURE_LIMIT_REACHED));
	}

	#[test]
	fn the_fallback_path_puts_the_nix_profiles_there_first_in_order_once() {
		let dirs = nix_dirs(Some("/home/me"), Some("me"));
		assert_eq!(dirs, [
			PathBuf::from("/home/me/.nix-profile/bin"),
			PathBuf::from("/etc/profiles/per-user/me/bin"),
			PathBuf::from("/run/current-system/sw/bin"),
		]);
		let all = |_: &Path| true;
		assert_eq!(
			path_before_base(&dirs, DEFAULT_PATH, &all),
			format!(
				"/home/me/.nix-profile/bin:/etc/profiles/per-user/me/bin:/run/current-system/sw/bin:\
				 {DEFAULT_PATH}"
			)
		);
		// A home without a Nix profile, on a system with one.
		let system = |dir: &Path| !dir.starts_with("/home");
		assert_eq!(
			path_before_base(&dirs, DEFAULT_PATH, &system),
			format!("/etc/profiles/per-user/me/bin:/run/current-system/sw/bin:{DEFAULT_PATH}")
		);
		assert_eq!(
			path_before_base(&dirs, DEFAULT_PATH, &|_: &Path| false),
			DEFAULT_PATH,
			"not NixOS"
		);
		// What is on it already, or would split it, comes once at most.
		let odd = [
			PathBuf::from("/usr/bin"),
			PathBuf::from("/run/current-system/sw/bin"),
			PathBuf::from("/a:b/bin"),
			PathBuf::from("/run/current-system/sw/bin"),
		];
		assert_eq!(
			path_before_base(&odd, DEFAULT_PATH, &all),
			format!("/run/current-system/sw/bin:{DEFAULT_PATH}")
		);
		assert_eq!(nix_dirs(None, Some("../x")), [PathBuf::from("/run/current-system/sw/bin")]);
		assert_eq!(nix_dirs(Some(""), None), [PathBuf::from("/run/current-system/sw/bin")]);
		// Trailing WSL Windows directories on `base` survive Nix prepending.
		let wsl_base = format!("{DEFAULT_PATH}:/mnt/c/Windows/System32");
		assert_eq!(
			path_before_base(&dirs, &wsl_base, &system),
			format!("/etc/profiles/per-user/me/bin:/run/current-system/sw/bin:{wsl_base}")
		);
	}

	#[test]
	fn wsl_interop_dirs_keeps_windows_path_and_falls_back_for_services() {
		let all = |_: &Path| true;
		// Inherited WSL PATH entries under /mnt/<drive> are preserved, deduped,
		// and each candidate is checked with `exists` at most once.
		let checks = std::sync::atomic::AtomicUsize::new(0);
		let counting = |_: &Path| {
			checks.fetch_add(1, Ordering::Relaxed);
			true
		};
		assert_eq!(
			append_wsl_interop_dirs(
				DEFAULT_PATH,
				Some(
					"/usr/bin:/mnt/c/Windows/System32:/mnt/d/tools:/mnt/c/Windows/System32:/mnt/wslg/\
					 runtime"
				),
				"",
				&counting,
			),
			format!("{DEFAULT_PATH}:/mnt/c/Windows/System32:/mnt/d/tools")
		);
		assert_eq!(checks.load(Ordering::Relaxed), 2, "each unique Windows dir is statted once");

		// A systemd --user service starts without Windows dirs on PATH: fall back
		// to the core Windows system directories under the configured automount
		// root.
		assert_eq!(
			append_wsl_interop_dirs(
				DEFAULT_PATH,
				Some("/usr/local/bin:/usr/bin:/bin"),
				"[automount]\nroot = \"/win/\"\n",
				&all,
			),
			format!(
				"{DEFAULT_PATH}:/win/c/Windows/System32:/win/c/Windows:/win/c/Windows/System32/\
				 WindowsPowerShell/v1.0"
			)
		);

		// Respect [interop] appendWindowsPath and enabled for both false and 0,
		// and let a later true/1 override an earlier false/0.
		for disabled in [
			"[interop]\nappendWindowsPath = false\n",
			"[interop]\nappendWindowsPath = 0\n",
			"[interop]\nenabled = false\n",
			"[interop]\nenabled = 0\n",
		] {
			assert_eq!(
				append_wsl_interop_dirs(DEFAULT_PATH, Some("/mnt/c/Windows/System32"), disabled, &all),
				DEFAULT_PATH,
				"{disabled}"
			);
		}
		assert_eq!(
			append_wsl_interop_dirs(
				DEFAULT_PATH,
				Some("/mnt/c/Windows/System32"),
				"[interop]\nappendWindowsPath = 0\nappendWindowsPath = 1\n",
				&all,
			),
			format!("{DEFAULT_PATH}:/mnt/c/Windows/System32")
		);
	}

	#[test]
	fn env_runs_by_path_else_as_each_shell_finds_the_program() {
		assert_eq!(env_program("/run/current-system/sw/bin/nu", true), "/usr/bin/env");
		assert_eq!(env_program("/run/current-system/sw/bin/zsh", false), "command env");
		assert_eq!(env_program("/run/current-system/sw/bin/bash", false), "command env");
		assert_eq!(env_program("/usr/bin/fish", false), "command env");
		assert_eq!(env_program("/home/me/.nix-profile/bin/nu", false), "^env");
		assert_eq!(env_program("/bin/tcsh", false), "env");
	}

	#[test]
	fn without_usr_bin_env_zsh_runs_the_env_on_its_path_past_a_function() {
		let Some((home, env)) =
			zsh_home("command-env", &[(".zshrc", "env() { echo shadowed; }\nalias env=false\n")])
		else {
			return;
		};
		let script =
			format!("printf '{MARK}\\n'; {} -0; printf '{MARK}\\n'", env_program("/bin/zsh", false));
		let out = Command::new("/bin/zsh")
			.args(["-l", "-i", "-c", &script])
			.env_clear()
			.envs(env.iter().map(|(key, value)| (key, value)))
			.current_dir(&home)
			.stdin(Stdio::null())
			.output();
		std::fs::remove_dir_all(&home).unwrap();
		let vars = marked(out.expect("zsh runs").stdout.as_slice())
			.expect("the marked environment")
			.vars;
		assert!(var(&vars, "PATH").is_some_and(|path| path.contains("/usr/bin")), "{vars:?}");
	}
}

#[cfg(test)]
mod windows_tests {
	use super::block_vars;

	#[test]
	fn a_windows_environment_block_reads_as_its_variables() {
		let block: Vec<u16> = "=C:=C:\\work\0Path=C:\\a;C:\\b\0EMPTY=\0变量=a=b\0noequals\0\0"
			.encode_utf16()
			.collect();
		let vars = block_vars(&block[..block.len() - 1]);
		let expected = [("=C:", "C:\\work"), ("Path", "C:\\a;C:\\b"), ("EMPTY", ""), ("变量", "a=b")];
		assert_eq!(
			vars,
			expected
				.map(|(key, value)| (key.to_owned(), value.to_owned()))
				.to_vec()
		);
	}
}
