//! What a segment sees while it computes ([`Cx`]) and the caches the engine
//! keeps for it across computations ([`Caches`]).

use std::{
	cell::{OnceCell, RefCell},
	collections::HashMap,
	ffi::OsString,
	fs::{self, File, Metadata},
	io::Read as _,
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, SystemTime},
};

use parking_lot::Mutex;
use stencil_term::ShellState;

use crate::{
	Host,
	run::{self, Ran},
};

/// How long a program may run unless the segment says otherwise.
pub(crate) const RUN_TIMEOUT: Duration = Duration::from_secs(2);

/// Entries a cache holds before it starts over.
const CACHE_LIMIT: usize = 1024;

/// Files read for a segment larger than this are not applicable to it.
const READ_LIMIT: u64 = 4 << 20;

/// A file's state as far as caches care: its modification time and size, or
/// that it is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Stamp(Option<(SystemTime, u64)>);

impl Stamp {
	/// `path`'s state now (following symbolic links).
	pub(crate) fn of(path: &Path) -> Self {
		Self::from_metadata(fs::metadata(path).ok().as_ref())
	}

	fn from_metadata(metadata: Option<&Metadata>) -> Self {
		Self(metadata.map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len())))
	}

	/// Whether the file exists.
	pub(crate) const fn exists(self) -> bool {
		self.0.is_some()
	}
}

/// The files a computation depended on, each with its state when it was
/// read: when one of them changes the value is stale.
pub(crate) type Deps = Vec<(PathBuf, Stamp)>;

/// A cached program run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RunKey {
	/// The resolved program and its state.
	bin:  (PathBuf, Stamp),
	args: Vec<String>,
	/// The values of the segment's environment variables.
	env:  Vec<Option<String>>,
	/// The files the output depends on, with their state.
	deps: Deps,
}

/// What the engine caches for segments, shared by every computation.
pub(crate) struct Caches {
	/// File contents by path, valid while the stamp holds.
	reads:    Mutex<HashMap<PathBuf, (Stamp, Arc<str>)>>,
	/// Program outputs.
	runs:     Mutex<HashMap<RunKey, Option<String>>>,
	/// The engine's own environment without what the shell reports (or
	/// unsets): the base every program run gets before the shell's values.
	base_env: Vec<(OsString, OsString)>,
}

impl Caches {
	/// Empty caches; programs get this process's environment minus `reported`
	/// (the shell's values replace them) and git's repository overrides.
	pub(crate) fn new(reported: &[&str]) -> Self {
		let base_env = std::env::vars_os()
			.filter(|(k, _)| {
				let k = k.to_string_lossy();
				!reported.contains(&&*k) && !GIT_OVERRIDES.contains(&&*k)
			})
			.collect();
		Self { reads: Mutex::default(), runs: Mutex::default(), base_env }
	}
}

/// Inherited variables that point git at another repository than the
/// directory's (the engine's environment must not decide that).
const GIT_OVERRIDES: [&str; 10] = [
	"GIT_DIR",
	"GIT_COMMON_DIR",
	"GIT_WORK_TREE",
	"GIT_INDEX_FILE",
	"GIT_OBJECT_DIRECTORY",
	"GIT_ALTERNATE_OBJECT_DIRECTORIES",
	"GIT_LITERAL_PATHSPECS",
	"GIT_GLOB_PATHSPECS",
	"GIT_NOGLOB_PATHSPECS",
	"GIT_ICASE_PATHSPECS",
];

/// What a segment sees while it computes: the pane's directory and shell
/// state, the host, and cached file and program lookups.
///
/// Every file read through [`Cx::read`] (and every dependency named to
/// [`Cx::run_keyed`] or [`Cx::depend`]) is recorded: the engine watches them
/// and recomputes the segment when one changes.
pub struct Cx<'a> {
	cwd:     &'a Path,
	state:   &'a ShellState,
	host:    &'a Host,
	caches:  &'a Caches,
	/// The computing segment's environment variables (part of run keys).
	env:     &'static [&'static str],
	parents: OnceCell<Vec<PathBuf>>,
	deps:    RefCell<Deps>,
}

impl<'a> Cx<'a> {
	/// A context for one computation.
	pub(crate) fn new(
		cwd: &'a Path,
		state: &'a ShellState,
		host: &'a Host,
		caches: &'a Caches,
		env: &'static [&'static str],
	) -> Self {
		Self { cwd, state, host, caches, env, parents: OnceCell::new(), deps: RefCell::default() }
	}

	/// The files the computation depended on so far, deduplicated.
	pub(crate) fn into_deps(self) -> Deps {
		let mut deps = self.deps.into_inner();
		deps.sort_by(|a, b| a.0.cmp(&b.0));
		deps.dedup_by(|a, b| a.0 == b.0);
		deps
	}

	/// The pane's working directory.
	#[must_use]
	pub const fn cwd(&self) -> &Path {
		self.cwd
	}

	/// The shell's `HOME`.
	#[must_use]
	pub fn home(&self) -> Option<&Path> {
		self.env("HOME").filter(|h| !h.is_empty()).map(Path::new)
	}

	/// One of the shell's environment variables (what it reported:
	/// `TERN_PROMPT_ENV`'s names), not Tern's.
	#[must_use]
	pub fn env(&self, name: &str) -> Option<&str> {
		self.state.env.get(name).map(String::as_str)
	}

	/// The shell's state at its latest prompt. A segment's value is shared
	/// with every pane whose directory, environment and uid match, so it
	/// should read nothing else of it.
	#[must_use]
	pub const fn state(&self) -> &ShellState {
		self.state
	}

	/// The machine.
	#[must_use]
	pub const fn host(&self) -> &Host {
		self.host
	}

	/// The directories p10k looks for project files in, nearest first: from
	/// the directory up to `HOME` (inclusive) when under it, else up to but
	/// not including `/`.
	#[must_use]
	pub fn parents(&self) -> &[PathBuf] {
		self.parents.get_or_init(|| parents(self.cwd, self.home()))
	}

	/// The nearest `name` (a file or directory; may hold `/`) in
	/// [`Cx::parents`]: its path.
	#[must_use]
	pub fn find_up(&self, name: &str) -> Option<PathBuf> {
		// A stat per directory is what a per-directory cache would cost to
		// validate, so the lookup is not cached.
		self
			.parents()
			.iter()
			.map(|dir| dir.join(name))
			.find(|path| std::fs::symlink_metadata(path).is_ok())
	}

	/// A regular text file's content (lossy UTF-8), cached until its
	/// modification time or size changes; `None` when it is missing, unreadable
	/// or over 4 MiB. Recorded as a dependency, missing or not. Not for `/proc`
	/// and `/sys`, whose files keep their time and size: read those directly.
	pub fn read(&self, path: &Path) -> Option<Arc<str>> {
		let metadata = fs::metadata(path).ok();
		let stamp = Stamp::from_metadata(metadata.as_ref());
		self.deps.borrow_mut().push((path.to_owned(), stamp));
		let metadata = metadata?;
		if !metadata.is_file() || metadata.len() > READ_LIMIT {
			return None;
		}
		if let Some((cached, text)) = self.caches.reads.lock().get(path)
			&& *cached == stamp
		{
			return Some(Arc::clone(text));
		}
		let mut options = File::options();
		options.read(true);
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt as _;

			// The path may now name a FIFO; opening it must not wait for a writer.
			options.custom_flags(libc::O_NONBLOCK);
		}
		let file = options.open(path).ok()?;
		let metadata = file.metadata().ok()?;
		if !metadata.is_file() || metadata.len() > READ_LIMIT {
			return None;
		}
		let mut bytes = Vec::with_capacity(usize::try_from(metadata.len() + 1).ok()?);
		let mut limited = file.take(READ_LIMIT + 1);
		limited.read_to_end(&mut bytes).ok()?;
		if limited.limit() == 0 {
			return None;
		}
		let text: Arc<str> = String::from_utf8_lossy(&bytes).into();
		let mut reads = self.caches.reads.lock();
		if reads.len() >= CACHE_LIMIT {
			reads.clear();
		}
		reads.insert(path.to_owned(), (Stamp::from_metadata(Some(&metadata)), Arc::clone(&text)));
		Some(text)
	}

	/// Records `path` as a dependency without reading it: when it is
	/// created, changed or removed the segment is recomputed.
	pub fn depend(&self, path: &Path) {
		self
			.deps
			.borrow_mut()
			.push((path.to_owned(), Stamp::of(path)));
	}

	/// `program` resolved with the shell's `PATH` (a name holding a path
	/// separator is taken as a path, relative to the directory).
	#[must_use]
	pub fn which(&self, program: &str) -> Option<PathBuf> {
		let path = std::ffi::OsStr::new(self.env("PATH").unwrap_or_default());
		stencil_os::path::which(program, path, Some(self.cwd))
	}

	/// Runs a program (resolved with [`Cx::which`], in the directory, with
	/// the shell's environment): its trimmed stdout, or stderr when stdout is
	/// empty; `None` when it is missing, fails or overruns 2 s.
	///
	/// Cached by the program's path and state, the arguments and the
	/// segment's environment variables: for output that depends on nothing
	/// else (a version). The program is a dependency.
	pub fn run(&self, program: &str, args: &[&str]) -> Option<String> {
		self.run_cached(program, args, Vec::new())
	}

	/// [`Cx::run`], also cached by the state of `deps` (missing ones too),
	/// which become dependencies: for output read from those files.
	pub fn run_keyed(&self, program: &str, args: &[&str], deps: &[&Path]) -> Option<String> {
		let deps: Deps = deps
			.iter()
			.map(|p| (p.to_path_buf(), Stamp::of(p)))
			.collect();
		self.deps.borrow_mut().extend(deps.iter().cloned());
		self.run_cached(program, args, deps)
	}

	/// [`Cx::run`] uncached: runs every time (output that depends on the
	/// directory or changes on its own, like `git status`).
	pub fn run_in_cwd(&self, program: &str, args: &[&str]) -> Option<String> {
		self.run_fresh(program, args, RUN_TIMEOUT)
	}

	/// [`Cx::run_in_cwd`] with its own time limit.
	pub fn run_fresh(&self, program: &str, args: &[&str], timeout: Duration) -> Option<String> {
		let bin = self.which(program)?;
		match self.exec(&bin, args, timeout) {
			Ran::Exited(out) => out,
			Ran::TimedOut => None,
		}
	}

	/// A cached run.
	fn run_cached(&self, program: &str, args: &[&str], deps: Deps) -> Option<String> {
		let bin = self.which(program)?;
		let stamp = Stamp::of(&bin);
		self.deps.borrow_mut().push((bin.clone(), stamp));
		let key = RunKey {
			bin: (bin, stamp),
			args: args.iter().map(|&a| a.to_owned()).collect(),
			env: self
				.env
				.iter()
				.map(|&k| self.env(k).map(str::to_owned))
				.collect(),
			deps,
		};
		if let Some(out) = self.caches.runs.lock().get(&key) {
			return out.clone();
		}
		match self.exec(&key.bin.0, args, RUN_TIMEOUT) {
			Ran::Exited(out) => {
				let mut runs = self.caches.runs.lock();
				if runs.len() >= CACHE_LIMIT {
					runs.clear();
				}
				runs.insert(key, out.clone());
				out
			},
			// Not cached: the next computation tries again.
			Ran::TimedOut => None,
		}
	}

	/// Runs the resolved `bin` with the shell's environment.
	fn exec(&self, bin: &Path, args: &[&str], timeout: Duration) -> Ran {
		let mut env = self.caches.base_env.clone();
		env.extend(self.state.env.iter().map(|(k, v)| (k.into(), v.into())));
		let cwd = if self.cwd.is_dir() {
			self.cwd
		} else {
			Path::new("/")
		};
		run::run(bin, args, cwd, &env, timeout)
	}
}

/// [`Cx::parents`] of `cwd`.
fn parents(cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
	let stop = home.filter(|h| cwd.starts_with(h));
	let mut dirs = Vec::new();
	let mut dir = Some(cwd);
	while let Some(d) = dir {
		let Some(parent) = d.parent() else {
			// The root holds no project.
			break;
		};
		dirs.push(d.to_path_buf());
		if stop == Some(d) {
			break;
		}
		dir = Some(parent);
	}
	dirs
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::testing::Fixture;

	#[test]
	fn parents_stop_at_home_and_skip_the_root() {
		let home = Path::new("/u/me");
		let dirs = parents(Path::new("/u/me/a/b"), Some(home));
		assert_eq!(dirs, [Path::new("/u/me/a/b"), Path::new("/u/me/a"), home]);
		let dirs = parents(Path::new("/srv/x"), Some(home));
		assert_eq!(dirs, [Path::new("/srv/x"), Path::new("/srv")]);
		assert!(parents(Path::new("/"), Some(home)).is_empty());
	}

	#[cfg(unix)]
	#[test]
	fn slow_programs_time_out() {
		let fx = Fixture::new("/", &[("PATH", "/bin:/usr/bin")]);
		let cx = fx.cx(&crate::segments::core::TIME);
		assert_eq!(cx.run_fresh("sleep", &["5"], Duration::from_millis(200)), None);
		assert_eq!(cx.run_in_cwd("echo", &["hi"]).as_deref(), Some("hi"));
	}

	#[cfg(unix)]
	#[test]
	fn runs_are_cached_by_their_dependencies() {
		let dir = tempfile::tempdir().expect("tempdir");
		let bin = dir.path().join("count");
		let log = dir.path().join("log");
		let data = dir.path().join("data");
		fs::write(
			&bin,
			format!("#!/bin/sh\necho x >> '{}'\ncat '{}'\n", log.display(), data.display()),
		)
		.expect("write");
		fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
			.expect("chmod");
		fs::write(&data, "one").expect("write");
		let path = format!("{}:/bin:/usr/bin", dir.path().display());
		let fx = Fixture::new(dir.path(), &[("PATH", &path)]);
		let runs = || fs::read_to_string(&log).map_or_default(|l| l.lines().count());
		let cx = fx.cx(&crate::segments::core::TIME);
		assert_eq!(cx.run_keyed("count", &[], &[&data]).as_deref(), Some("one"));
		assert_eq!(cx.run_keyed("count", &[], &[&data]).as_deref(), Some("one"));
		assert_eq!(runs(), 1);
		fs::write(&data, "three").expect("write");
		assert_eq!(cx.run_keyed("count", &[], &[&data]).as_deref(), Some("three"));
		assert_eq!(runs(), 2);
		let deps = cx.into_deps();
		assert!(deps.iter().any(|(p, _)| *p == data));
		assert!(deps.iter().any(|(p, _)| *p == bin));
	}

	#[test]
	fn reads_are_recorded_even_when_missing() {
		let dir = tempfile::tempdir().expect("tempdir");
		let fx = Fixture::new(dir.path(), &[]);
		let cx = fx.cx(&crate::segments::core::TIME);
		let file = dir.path().join("f");
		assert_eq!(cx.read(&file), None);
		fs::write(&file, "a").expect("write");
		assert_eq!(cx.read(&file).as_deref(), Some("a"));
		assert_eq!(cx.into_deps().len(), 1);
	}

	#[test]
	fn prompt_reads_enforce_the_size_limit() {
		let dir = tempfile::tempdir().unwrap();
		let fx = Fixture::new(dir.path(), &[]);
		let cx = fx.cx(&crate::segments::core::TIME);
		let path = dir.path().join("text");
		let file = File::create(&path).unwrap();
		file.set_len(READ_LIMIT).unwrap();
		assert_eq!(cx.read(&path).unwrap().len(), usize::try_from(READ_LIMIT).unwrap());
		file.set_len(READ_LIMIT + 1).unwrap();
		assert_eq!(cx.read(&path), None);
	}

	#[cfg(unix)]
	#[test]
	fn prompt_reads_follow_regular_file_links_but_skip_special_files() {
		use std::{ffi::CString, os::unix::fs::symlink};

		let dir = tempfile::tempdir().unwrap();
		let fx = Fixture::new(dir.path(), &[]);
		let cx = fx.cx(&crate::segments::core::TIME);
		let text = dir.path().join("text");
		fs::write(&text, "work").unwrap();
		let link = dir.path().join("environment");
		symlink(&text, &link).unwrap();
		assert_eq!(cx.read(&link).as_deref(), Some("work"));

		fs::remove_file(&link).unwrap();
		symlink("/dev/null", &link).unwrap();
		assert_eq!(cx.read(&link), None);
		assert_eq!(cx.read(dir.path()), None);

		let fifo = dir.path().join("pipe");
		let name = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
		// SAFETY: name is a live NUL-terminated path in the temporary directory.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
		assert_eq!(cx.read(&fifo), None);
	}
}
