//! Which `git` executable runs: the first one on the search path that runs.
//!
//! A `git` that is found may still not run. On macOS `/usr/bin/git` is the
//! Xcode shim, which fails until the Xcode license is accepted or the
//! command line tools are installed, and an app started from the Dock has
//! only `/usr/bin:/bin:/usr/sbin:/sbin` on `PATH`, so a git installed
//! elsewhere (Homebrew, nix) is never tried. [`program`] probes each `git`
//! on the login shell's `PATH` ([`set_login_path`]), then this process's and
//! then the login's fallback (the Nix profiles on Linux) with
//! `git --version`, and runs the first that answers. The answer is
//! kept for the life of the process, except "none works" while the login
//! `PATH` is not known yet: that is probed again on the next call. When none
//! works, [`program`] says why and nothing runs: a broken git can hang.
//!
//! What that git starts itself (the `git-lfs` filter, credential helpers,
//! hooks) is looked up on its own `PATH`, so it runs with the login shell's
//! too ([`with_login_path`]).

use std::{
	borrow::Cow,
	ffi::{OsStr, OsString},
	io::Read,
	path::{Path, PathBuf},
	process::{Command, ExitStatus, Stdio},
	sync::{Arc, OnceLock},
	thread::JoinHandle,
	time::{Duration, Instant},
};

use parking_lot::Mutex;

/// How long `git --version` may take, output included, before that git
/// counts as broken.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How much of each `git --version` stream is kept (its first line is what
/// counts).
const PROBE_KEEP: usize = 4096;

/// The executable's file name.
const EXE: &str = if cfg!(windows) { "git.exe" } else { "git" };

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

/// The settled answer.
static RESOLVED: OnceLock<ProbeResolution> = OnceLock::new();

/// Serializes probing, so concurrent first calls probe once.
static PROBING: Mutex<()> = Mutex::new(());

/// What probing found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
	/// This git runs.
	Found(PathBuf),
	/// No git on the search path runs: why (each one tried and how it
	/// failed), or none was found.
	Broken(String),
}

type ProbeResolution = Result<PathBuf, Vec<(PathBuf, ProbeError)>>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeError {
	Reported(String),
	TimedOut,
	Exited(ExitStatus),
}

impl ProbeError {
	fn message(&self) -> Cow<'_, str> {
		match self {
			Self::Reported(message) => Cow::Borrowed(message),
			Self::TimedOut => stencil_i18n::tr!("git.probe_timed_out"),
			Self::Exited(status) => {
				stencil_i18n::tr!("git.exited", status = status.to_string()).into()
			},
		}
	}
}

/// Has [`program`] search the login shell's `PATH` first and its fallback last.
///
/// `login` returns the login shell's `PATH` (`None` while it is unknown),
/// searched before this process's; `fallback` the `PATH` a program gets
/// until the login shell answers, searched after. Set once, before the first
/// git runs; later calls are ignored.
pub fn set_login_path(login: fn() -> Option<&'static str>, fallback: fn() -> &'static str) {
	let _ = LOGIN_PATH.set(LoginPath { login, fallback });
}

/// The git to run, an absolute path: the first on the search path that
/// runs. When none does, why (each one tried and how it failed), for the
/// caller to report instead of running anything.
pub fn program() -> Result<Cow<'static, OsStr>, String> {
	match resolved() {
		Cow::Borrowed(Ok(path)) => Ok(Cow::Borrowed(path.as_os_str())),
		Cow::Owned(Ok(path)) => Ok(Cow::Owned(path.into_os_string())),
		Cow::Borrowed(Err(failures)) => Err(probe_failure_message(failures)),
		Cow::Owned(Err(failures)) => Err(probe_failure_message(&failures)),
	}
}

/// The settled answer, probing first when there is none.
fn resolved() -> Cow<'static, ProbeResolution> {
	if let Some(done) = RESOLVED.get() {
		return Cow::Borrowed(done);
	}
	let _probing = PROBING.lock();
	if let Some(done) = RESOLVED.get() {
		return Cow::Borrowed(done);
	}
	let search = SearchPath::read();
	let cwd = std::env::current_dir().ok();
	let found = probe_candidates(&search.lists(), cwd.as_deref(), |path| {
		probe_within(&mut Command::new(path), PROBE_TIMEOUT)
	});
	match &found {
		Ok(path) => tracing::debug!(git = %path.display(), "git resolved"),
		Err(failures) => tracing::warn!(?failures, "no git runs"),
	}
	// "None works" may change once the login shell's `PATH` is known.
	if found.is_ok() || search.login.is_some() || LOGIN_PATH.get().is_none() {
		return Cow::Borrowed(RESOLVED.get_or_init(|| found));
	}
	Cow::Owned(found)
}

/// The first file named `name` (with the platform's executable suffix) on
/// the search path [`program`] looks along, as an absolute path.
///
/// For the user's other tools a repository's state depends on (ovnfs): an
/// app started from the Dock does not find them on its own `PATH`. Neither
/// probed nor kept: the caller runs it and sees.
pub fn on_path(name: &str) -> Option<PathBuf> {
	let search = SearchPath::read();
	let cwd = std::env::current_dir().ok();
	let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
	candidates(&search.lists(), cwd.as_deref(), &exe).next()
}

/// Has `command` run with the login shell's `PATH` ([`set_login_path`]).
///
/// What git starts itself (the `git-lfs` filter, credential helpers, hooks,
/// `gpg`, `ssh`) is then found as at a terminal's prompt rather than on the
/// system `PATH` of an app started from the Dock. While the login shell's is
/// unknown, `command` keeps this process's.
///
/// Called by every command that runs the git [`program`] finds.
pub fn with_login_path(command: &mut Command) {
	if let Some(path) = LOGIN_PATH.get().and_then(|path| (path.login)()) {
		command.env("PATH", path);
	}
}

/// The `PATH` lists searched.
struct SearchPath {
	/// The login shell's, `None` while it is unknown.
	login:    Option<&'static str>,
	/// This process's.
	process:  Option<OsString>,
	/// What a program gets until the login shell answers.
	fallback: Option<&'static str>,
}

impl SearchPath {
	/// The lists as they are now ([`set_login_path`]).
	fn read() -> Self {
		let (login, fallback) = LOGIN_PATH
			.get()
			.map_or_default(|path| ((path.login)(), Some((path.fallback)())));
		Self { login, process: std::env::var_os("PATH"), fallback }
	}

	/// The lists in search order: the login shell's, this process's, the
	/// fallback.
	fn lists(&self) -> Vec<&OsStr> {
		[self.login.map(OsStr::new), self.process.as_deref(), self.fallback.map(OsStr::new)]
			.into_iter()
			.flatten()
			.collect()
	}
}

/// Every file named `exe` in `paths` (`PATH` lists, in order), each real
/// file once. Relative entries are anchored at `cwd` (skipped without one)
/// and empty ones skipped, so each is an absolute path: the program later
/// runs from another directory, where a relative one names another file.
fn candidates<'a>(
	paths: &'a [&OsStr],
	cwd: Option<&'a Path>,
	exe: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
	let mut tried: Vec<PathBuf> = Vec::new();
	paths
		.iter()
		.flat_map(std::env::split_paths)
		.filter_map(move |dir| {
			// An empty entry means whatever directory the process happens to
			// be in: never a program to trust.
			if dir.is_empty() {
				return None;
			}
			let dir = if dir.is_absolute() {
				dir
			} else {
				cwd?.join(dir)
			};
			let candidate = dir.join(exe);
			if !candidate.is_file() {
				return None;
			}
			let real = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
			if tried.contains(&real) {
				return None;
			}
			tried.push(real);
			Some(candidate)
		})
}

/// The first `git` among the [`candidates`] of `paths` that `runs`; else why
/// none did.
fn probe_candidates(
	paths: &[&OsStr],
	cwd: Option<&Path>,
	runs: impl Fn(&Path) -> Result<(), ProbeError>,
) -> ProbeResolution {
	let mut failures = Vec::new();
	for candidate in candidates(paths, cwd, EXE) {
		match runs(&candidate) {
			Ok(()) => return Ok(candidate),
			Err(why) => {
				tracing::info!(git = %candidate.display(), ?why, "git does not run; next");
				failures.push((candidate, why));
			},
		}
	}
	Err(failures)
}

/// Renders the cached probe result in the caller's current locale.
fn probe_failure_message(failures: &[(PathBuf, ProbeError)]) -> String {
	if failures.is_empty() {
		return stencil_i18n::tr!("git.no_git_on_path").into_owned();
	}
	let mut details = String::new();
	for (candidate, why) in failures {
		if !details.is_empty() {
			details.push_str("; ");
		}
		details.push_str(&stencil_i18n::tr!(
			"git.probe_failed",
			path = candidate.to_string_lossy(),
			message = why.message(),
		));
	}
	stencil_i18n::tr!("git.no_working_git", failures = details)
}

/// Runs `git --version`, bounding the run and its output together: a
/// process the program leaves behind may hold the pipe open after it exits.
fn probe_within(command: &mut Command, timeout: Duration) -> Result<(), ProbeError> {
	command
		.arg("--version")
		.env("LC_ALL", "C")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	stencil_os::console::windowless(command);
	let mut child = command
		.spawn()
		.map_err(|e| ProbeError::Reported(e.to_string()))?;
	let deadline = Instant::now() + timeout;
	let (stdout, stderr) = (Drain::spawn(child.stdout.take()), Drain::spawn(child.stderr.take()));
	let mut status = None;
	loop {
		if status.is_none() {
			match child.try_wait() {
				Ok(exited) => status = exited,
				Err(error) => {
					let _ = child.kill();
					let _ = child.wait();
					return Err(ProbeError::Reported(error.to_string()));
				},
			}
		}
		if (status.is_some() && stdout.done() && stderr.done()) || Instant::now() >= deadline {
			break;
		}
		std::thread::sleep(Duration::from_millis(5));
	}
	let Some(status) = status else {
		let _ = child.kill();
		let _ = child.wait();
		return Err(ProbeError::TimedOut);
	};
	if !(stdout.done() && stderr.done()) {
		// Its readers stay behind until whatever holds the pipes lets go.
		let path = Path::new(command.get_program());
		tracing::debug!(git = %path.display(), "git exited with its output still held open");
	}
	let (stdout, stderr) = (stdout.text(), stderr.text());
	if status.success() && stdout.starts_with("git version") {
		return Ok(());
	}
	let said = stderr
		.lines()
		.chain(stdout.lines())
		.map(str::trim)
		.find(|line| !line.is_empty())
		.map(str::to_owned);
	Err(said.map_or(ProbeError::Exited(status), ProbeError::Reported))
}

/// One output stream of a probe, read on its own thread: a full pipe never
/// stalls git, and a pipe held open never stalls the probe.
struct Drain {
	/// What was read so far, up to [`PROBE_KEEP`] bytes.
	kept:   Arc<Mutex<Vec<u8>>>,
	/// The reader; `None` without a stream or a thread to read it.
	reader: Option<JoinHandle<()>>,
}

impl Drain {
	/// Starts reading `stream` (dropped, closing the pipe, when no thread
	/// starts).
	fn spawn(stream: Option<impl Read + Send + 'static>) -> Self {
		let kept = Arc::new(Mutex::new(Vec::new()));
		let reader = stream.and_then(|mut stream| {
			let kept = Arc::clone(&kept);
			stencil_thread::Builder::new("git-probe-output", stencil_thread::Qos::User)
				.spawn(move || {
					let mut buf = [0u8; 1024];
					loop {
						match stream.read(&mut buf) {
							Ok(0) => break,
							Ok(n) => {
								let mut kept = kept.lock();
								let room = PROBE_KEEP.saturating_sub(kept.len());
								kept.extend_from_slice(&buf[..n.min(room)]);
							},
							Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {},
							Err(_) => break,
						}
					}
				})
				.inspect_err(|error| tracing::warn!(%error, "cannot read the output of git --version"))
				.ok()
		});
		Self { kept, reader }
	}

	/// Whether the stream has ended.
	fn done(&self) -> bool {
		self.reader.as_ref().is_none_or(JoinHandle::is_finished)
	}

	/// What was read so far.
	fn text(&self) -> String {
		String::from_utf8_lossy(&self.kept.lock()).into_owned()
	}
}

#[cfg(test)]
mod tests {
	use std::ffi::OsString;

	use super::*;

	fn resolve(
		paths: &[&OsStr],
		cwd: Option<&Path>,
		runs: impl Fn(&Path) -> Result<(), String>,
	) -> Resolved {
		match probe_candidates(paths, cwd, |path| runs(path).map_err(ProbeError::Reported)) {
			Ok(path) => Resolved::Found(path),
			Err(failures) => Resolved::Broken(probe_failure_message(&failures)),
		}
	}

	#[cfg(unix)]
	fn probe(path: &Path) -> Result<(), String> {
		probe_within(&mut Command::new(path), PROBE_TIMEOUT)
			.map_err(|error| error.message().into_owned())
	}

	#[test]
	fn probe_failures_render_in_the_current_locale() {
		use stencil_i18n::{Locale, with_locale};

		let failures = [(PathBuf::from(EXE), ProbeError::TimedOut)];
		assert_eq!(
			with_locale(Locale::EN, || probe_failure_message(&failures)),
			format!("no git on PATH runs ({EXE}: timed out)"),
		);
		let pseudo = with_locale(Locale::EN_XA, || probe_failure_message(&failures));
		assert!(pseudo.starts_with('[') && pseudo.contains(EXE), "{pseudo}");
	}

	/// `PATH` from `dirs`.
	fn path_of(dirs: &[&Path]) -> OsString {
		std::env::join_paths(dirs).expect("joinable")
	}

	/// A directory with an executable `git` in it.
	fn bin(root: &Path, name: &str) -> PathBuf {
		let dir = root.join(name);
		std::fs::create_dir_all(&dir).expect("dir");
		std::fs::write(dir.join(EXE), "").expect("git");
		dir
	}

	/// The Xcode shim before its license is accepted: the next git on the
	/// login `PATH` runs instead.
	#[test]
	fn a_git_that_does_not_run_gives_way_to_the_next() {
		let root = tempfile::tempdir().expect("tmp");
		let (shim, nix) = (bin(root.path(), "usr-bin"), bin(root.path(), "nix-bin"));
		let runs = |path: &Path| {
			if path.starts_with(&shim) {
				Err(String::from("You have not agreed to the Xcode license agreements."))
			} else {
				Ok(())
			}
		};
		let process = path_of(&[&shim]);
		let login = path_of(&[&shim, &nix]);
		assert_eq!(
			resolve(&[&login, &process], None, runs),
			Resolved::Found(nix.join(EXE)),
			"the login PATH's next git"
		);
		assert_eq!(resolve(&[&path_of(&[&shim, &nix])], None, runs), Resolved::Found(nix.join(EXE)));
	}

	/// The login shell's git comes before this process's, and the fallback's
	/// (a Nix profile) after, found when the others have none.
	#[test]
	fn the_login_path_comes_first_and_the_fallback_last() {
		let root = tempfile::tempdir().expect("tmp");
		let (system, brew) = (bin(root.path(), "usr-bin"), bin(root.path(), "brew-bin"));
		let nix = bin(root.path(), "nix-profile-bin");
		let empty = root.path().join("empty");
		let any = |_: &Path| -> Result<(), String> { Ok(()) };
		let (login, process, fallback) =
			(path_of(&[&brew]), path_of(&[&system]), path_of(&[&empty, &nix]));
		assert_eq!(
			resolve(&[&login, &process, &fallback], None, any),
			Resolved::Found(brew.join(EXE))
		);
		assert_eq!(resolve(&[&process, &fallback], None, any), Resolved::Found(system.join(EXE)));
		assert_eq!(
			resolve(&[&path_of(&[&empty]), &fallback], None, any),
			Resolved::Found(nix.join(EXE))
		);
	}

	/// A relative `PATH` entry is the git under the directory resolution ran
	/// in, kept as an absolute path (git later runs from each repository's
	/// directory); an empty entry (that directory itself) is never searched.
	#[test]
	fn relative_entries_are_anchored_and_empty_ones_skipped() {
		let root = tempfile::tempdir().expect("tmp");
		let tools = bin(root.path(), "tools");
		// What an empty entry would find.
		std::fs::write(root.path().join(EXE), "").expect("git in the directory itself");
		let tried = Mutex::new(Vec::new());
		let runs = |path: &Path| {
			tried.lock().push(path.to_path_buf());
			Ok(())
		};
		let path = path_of(&[Path::new(""), Path::new("tools")]);
		assert_eq!(resolve(&[&path], Some(root.path()), runs), Resolved::Found(tools.join(EXE)));
		assert_eq!(*tried.lock(), [tools.join(EXE)], "only the anchored entry is probed");
		assert_eq!(
			resolve(&[&path], None, runs),
			Resolved::Broken(String::from("git is not installed (no git on PATH)")),
			"no directory to anchor at"
		);
	}

	/// No git runs: the error names each one and why, once.
	#[test]
	fn none_running_says_why() {
		let root = tempfile::tempdir().expect("tmp");
		let shim = bin(root.path(), "usr-bin");
		let empty = root.path().join("empty");
		let path = path_of(&[&shim, &empty, &shim]);
		let Resolved::Broken(why) =
			resolve(&[&path, &path], None, |_: &Path| Err(String::from("license")))
		else {
			panic!("nothing runs");
		};
		assert_eq!(why.matches("license").count(), 1, "{why}");
		assert!(why.contains(&shim.join(EXE).display().to_string()), "{why}");
		assert_eq!(
			resolve(&[&path_of(&[&empty])], None, |_: &Path| Ok(())),
			Resolved::Broken(String::from("git is not installed (no git on PATH)"))
		);
	}

	/// The real probe takes this machine's git and refuses a program that
	/// is not git.
	#[cfg(unix)]
	#[test]
	fn the_probe_runs_git_version() {
		let cwd = std::env::current_dir().ok();
		let Some(path) = std::env::var_os("PATH") else {
			return;
		};
		let Resolved::Found(git) = resolve(&[&path], cwd.as_deref(), probe) else {
			return;
		};
		assert_eq!(probe(&git), Ok(()));
		assert!(probe(Path::new("/bin/false")).is_err());
	}

	/// A wrapper that leaves a process holding its output open: the probe
	/// still ends by its deadline, taking what the wrapper printed.
	#[cfg(unix)]
	#[test]
	fn a_wrapper_leaving_its_output_open_does_not_hold_the_probe() {
		let root = tempfile::tempdir().expect("tmp");
		let pid = root.path().join("pid");
		// Measure the inherited pipes, not launching a newly created executable.
		let mut git = Command::new("/bin/sh");
		git.args(["-c", "sleep 60 & echo $! > \"$1\"; echo 'git version 2.99.0'", "git"])
			.arg(&pid);
		let probed = probe_within(&mut git, Duration::from_millis(300));
		// The leftover is still there to kill: the probe didn't wait for it.
		let alive = std::fs::read_to_string(&pid).is_ok_and(|pid| {
			Command::new("kill")
				.arg(pid.trim())
				.status()
				.is_ok_and(|s| s.success())
		});
		assert_eq!(probed, Ok(()));
		assert!(alive, "waited for the leftover process");
	}
}
