//! Running git, the executable or the one in this process
//! ([`crate::builtin`]): the commands every call starts from, the runner that
//! waits for them, worktree discovery and the [`Repo`] calls
//! built on them. Native only ([`crate::IN_PROCESS`]).

#[cfg(hosts)]
use std::io::Write as _;
use std::{
	path::{Path, PathBuf},
	process::{Command, Stdio},
	time::Instant,
};

use stencil_i18n::tr;

use crate::{GitConfig, GitError, Repo, VcsKind};

impl Repo {
	/// The worktree containing `dir` (its toplevel); [`GitError::NoGit`],
	/// running nothing, when no git runs.
	pub fn open(dir: &Path, config: GitConfig) -> Result<Self, GitError> {
		let _span = tracing::debug_span!("open_repo", dir = %dir.display()).entered();
		if matches!(stencil_vcs::detect(dir), Ok(Some(stencil_vcs::Repo::Jj(_)))) {
			return Err(GitError::PureJj(dir.to_path_buf()));
		}
		let probe = Self { root: dir.to_path_buf(), config };
		let top = probe
			.git(&["rev-parse", "--show-toplevel"])
			.map_err(|error| match error {
				GitError::Failed { message, .. } => refusal(dir, &message),
				other => other,
			})?;
		let top = top.trim();
		if top.is_empty() {
			return Err(GitError::NotRepo {
				path:   dir.to_path_buf(),
				detail: Some(tr!("error.no-worktree").into_owned()),
			});
		}
		Ok(Self { root: PathBuf::from(top), ..probe })
	}

	/// Runs `git <args>` and returns stdout, lossily decoded.
	pub fn git(&self, args: &[&str]) -> Result<String, GitError> {
		self
			.git_bytes(args, None)
			.map(String::from_utf8_lossy_owned)
	}

	/// Runs `git <args>` with `input` on stdin and returns stdout.
	pub fn git_bytes(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, GitError> {
		run(self.command(args)?, &self.config.program, args, input)
	}

	/// `git <args>` in this worktree with the call settings applied
	/// ([`GitError::NoGit`] as [`base_command`]).
	pub fn command(&self, args: &[&str]) -> Result<Command, GitError> {
		let mut command = base_command(&self.config)?;
		command.arg("-C").arg(&self.root).args(args);
		Ok(command)
	}

	/// Whether a Jujutsu workspace shares this worktree's root.
	pub fn vcs_kind(&self) -> VcsKind {
		match stencil_vcs::detect_for_display(&self.root) {
			Ok(Some(stencil_vcs::Repo::Jj(jj)))
				if std::fs::canonicalize(jj.root()).ok() == std::fs::canonicalize(&self.root).ok() =>
			{
				VcsKind::JjColocated
			},
			_ => VcsKind::Git,
		}
	}

	/// An in-process (gitoxide) handle on this worktree, opened fresh so it
	/// sees refs, config and the index as they are now.
	pub fn vcs(&self) -> Result<stencil_vcs::git::GitRepo, GitError> {
		Ok(stencil_vcs::git::GitRepo::require(&self.root)?)
	}

	/// The repository's `.git` directory for this worktree
	/// (`git rev-parse --absolute-git-dir`).
	pub fn git_dir(&self) -> Result<PathBuf, GitError> {
		Ok(PathBuf::from(self.git(&["rev-parse", "--absolute-git-dir"])?.trim()))
	}
}

/// `git` with the environment of `config`, not yet bound to a directory
/// (`clone`, `init`).
///
/// Plain `git` is the first on `PATH` that runs
/// ([`stencil_vcs::git::program`]), and [`GitError::NoGit`] when none does:
/// a git that does not run may hang rather than fail. It runs with the login
/// shell's `PATH`, where it finds what it starts itself (`git-lfs`, hooks;
/// [`stencil_vcs::git::program::with_login_path`]). Inherited variables that
/// would point it at another repository are gone
/// ([`stencil_vcs::git::AMBIENT_OVERRIDES`]).
pub fn base_command(config: &GitConfig) -> Result<Command, GitError> {
	let mut command = if crate::builtin::selected(&config.program) {
		// Never started: it carries the arguments and the environment.
		Command::new(crate::builtin::PROGRAM)
	} else if config.program == "git" {
		Command::new(stencil_vcs::git::program::program().map_err(GitError::NoGit)?)
	} else {
		Command::new(&config.program)
	};
	stencil_vcs::git::program::with_login_path(&mut command);
	for inherited in stencil_vcs::git::AMBIENT_OVERRIDES {
		command.env_remove(inherited);
	}
	stencil_os::console::windowless(&mut command)
		.env("LC_ALL", "C")
		.env("GIT_TERMINAL_PROMPT", "0")
		.env("GIT_OPTIONAL_LOCKS", "0")
		.stdin(Stdio::null());
	// A pinned clock (headless runs) dates what git commits, merges and
	// stashes, so their ids are the same every run.
	if let Some(at) = stencil_time::clock::pinned() {
		let date = format!("@{} +0000", at.as_second());
		command
			.env("GIT_AUTHOR_DATE", &date)
			.env("GIT_COMMITTER_DATE", &date);
	}
	if let Some(identity) = &config.identity {
		command
			.env("GIT_AUTHOR_NAME", &identity.name)
			.env("GIT_AUTHOR_EMAIL", &identity.email)
			.env("GIT_COMMITTER_NAME", &identity.name)
			.env("GIT_COMMITTER_EMAIL", &identity.email);
	}
	if !config.ssh.use_agent && !config.ssh.private_key.trim().is_empty() {
		let key = config.ssh.private_key.trim().replace('\'', "'\\''");
		command.env("GIT_SSH_COMMAND", format!("ssh -i '{key}' -o IdentitiesOnly=yes"));
	}
	if !config.gpg_program.trim().is_empty() && config.gpg_program != "gpg" {
		command.args(["-c", &format!("gpg.program={}", config.gpg_program.trim())]);
	}
	if !config.gpg_key.trim().is_empty() {
		command.args(["-c", &format!("user.signingkey={}", config.gpg_key.trim())]);
	}
	crate::ops::apply_active_auth(&mut command, config);
	Ok(command)
}

/// Runs `command` (whose arguments are `args`, for errors) to completion,
/// feeding `input` on stdin; returns stdout.
pub fn run(
	command: Command,
	program: &str,
	args: &[&str],
	input: Option<&[u8]>,
) -> Result<Vec<u8>, GitError> {
	let output = output(command, program, args, input)?;
	if output.code == Some(0) {
		return Ok(output.stdout);
	}
	let stderr = String::from_utf8_lossy(&output.stderr);
	let message = if stderr.trim().is_empty() {
		String::from_utf8_lossy(&output.stdout).trim().to_owned()
	} else {
		stderr.trim().to_owned()
	};
	Err(GitError::Failed { args: args.join(" "), code: output.code, message })
}

/// What a git call answered.
pub(crate) struct Answer {
	/// Its exit code (`None` when killed by a signal).
	pub code:   Option<i32>,
	/// Its output.
	pub stdout: Vec<u8>,
	/// Its errors.
	pub stderr: Vec<u8>,
}

/// Runs `command` as [`run`] does, whatever its exit code: in this process
/// when `program` is the builtin git, else as a program.
pub(crate) fn output(
	command: Command,
	program: &str,
	args: &[&str],
	input: Option<&[u8]>,
) -> Result<Answer, GitError> {
	let _span = tracing::debug_span!("git", cmd = subcommand(args)).entered();
	let started = Instant::now();
	let answer = if crate::builtin::selected(program) {
		let output = crate::builtin::run_command(&command, input);
		Answer { code: Some(output.code), stdout: output.stdout, stderr: output.stderr }
	} else {
		spawn(command, program, args, input)?
	};
	log_exit(args, answer.code, answer.stdout.len(), started);
	Ok(answer)
}

/// No program can be started here.
#[cfg(not(hosts))]
fn spawn(_: Command, program: &str, _: &[&str], _: Option<&[u8]>) -> Result<Answer, GitError> {
	let source = std::io::ErrorKind::Unsupported.into();
	Err(GitError::Spawn { program: program.to_owned(), source })
}

/// Starts `command` and waits for it, feeding it `input`.
#[cfg(hosts)]
fn spawn(
	mut command: Command,
	program: &str,
	args: &[&str],
	input: Option<&[u8]>,
) -> Result<Answer, GitError> {
	command.stdout(Stdio::piped()).stderr(Stdio::piped());
	if input.is_some() {
		command.stdin(Stdio::piped());
	}
	let mut child = command.spawn().map_err(|source| {
		tracing::warn!(program, cmd = subcommand(args), error = %source, "cannot start git");
		GitError::Spawn { program: program.to_owned(), source }
	})?;
	if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
		let input = input.to_vec();
		// A writer thread keeps a large patch from deadlocking against output.
		let writer =
			stencil_thread::Builder::new("git-stdin", stencil_thread::Qos::User).spawn(move || {
				// A git that exits before reading everything closes the pipe.
				if let Err(error) = stdin.write_all(&input) {
					tracing::debug!(error = %error, "git closed its input early");
				}
			});
		if let Err(source) = writer {
			// git would otherwise run on a truncated input.
			tracing::warn!(
				program,
				cmd = subcommand(args),
				error = %source,
				"cannot start the git input writer"
			);
			let _ = child.kill();
			let _ = child.wait();
			return Err(GitError::Spawn { program: program.to_owned(), source });
		}
	}
	let output = child.wait_with_output().map_err(|source| {
		tracing::warn!(program, cmd = subcommand(args), error = %source, "cannot wait for git");
		GitError::Spawn { program: program.to_owned(), source }
	})?;
	Ok(Answer { code: output.status.code(), stdout: output.stdout, stderr: output.stderr })
}

/// Logs how a git call ended: its subcommand and our own flags (never
/// values: they carry messages, paths and URLs), exit code, output size and
/// duration.
pub fn log_exit(args: &[&str], code: Option<i32>, bytes: usize, started: Instant) {
	tracing::debug!(
		cmd = subcommand(args),
		flags = %flags(args),
		status = ?code,
		bytes,
		elapsed = ?started.elapsed(),
		"git finished"
	);
}

/// The git subcommand of `args`: the first word that is neither an option nor
/// the value of `-c`/`-C`. For logs only.
pub fn subcommand<'a>(args: &[&'a str]) -> &'a str {
	let mut args = args.iter();
	while let Some(&arg) = args.next() {
		if arg == "-c" || arg == "-C" {
			args.next();
		} else if !arg.starts_with('-') {
			return arg;
		}
	}
	""
}

/// The plain flags of `args` (`--amend`, `-f`), up to `--`: options without
/// a value attached, which is where messages, paths and URLs would be. For
/// logs only.
fn flags(args: &[&str]) -> String {
	let plain = |arg: &str| {
		let long = arg.strip_prefix("--").is_some_and(|name| {
			!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
		});
		let short = arg.len() == 2 && arg.starts_with('-') && arg.as_bytes()[1].is_ascii_alphabetic();
		long || short
	};
	args
		.iter()
		.copied()
		.take_while(|arg| *arg != "--")
		.filter(|arg| plain(arg))
		.collect::<Vec<_>>()
		.join(" ")
}

/// `text` with the credentials of any `scheme://user:password@host` URL
/// removed, for error messages that echo a remote.
pub fn redact(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find("://") {
		let (head, tail) = rest.split_at(at + 3);
		out.push_str(head);
		let end = tail
			.find(|c: char| c.is_whitespace() || matches!(c, '/' | '\'' | '"'))
			.unwrap_or(tail.len());
		rest = tail[..end].rfind('@').map_or(tail, |at| &tail[at + 1..]);
	}
	out.push_str(rest);
	out
}

/// The worktree containing `dir`; outside any repository, when git refuses
/// it, or when no git runs, why (naming `dir`).
pub fn discover(dir: &Path, config: &GitConfig) -> Result<PathBuf, String> {
	Repo::open(dir, config.clone())
		.map(|repo| repo.root)
		.map_err(|error| error.to_string())
}

/// Why `git rev-parse` in `dir` failed with `message` (git's stderr): not
/// in a repository (with what git added to that, such as the filesystem
/// boundary it stopped at), or a repository git refuses.
fn refusal(dir: &Path, message: &str) -> GitError {
	let lines: Vec<&str> = message
		.lines()
		.map(|line| {
			let line = line.trim();
			line.strip_prefix("fatal: ").unwrap_or(line)
		})
		.filter(|line| !line.is_empty())
		.collect();
	let path = dir.to_path_buf();
	match lines.split_first() {
		Some((first, rest)) if first.starts_with("not a git repository") => {
			GitError::NotRepo { path, detail: (!rest.is_empty()).then(|| rest.join(" ")) }
		},
		_ if lines.is_empty() => GitError::NotRepo { path, detail: None },
		_ => GitError::Refused { path, why: lines.join(" ") },
	}
}

#[cfg(test)]
mod tests {
	#[cfg(unix)]
	use std::ffi::OsStr;
	use std::process::Command;

	use super::*;
	#[cfg(unix)]
	use crate::ops;

	/// Set on the re-executed child of
	/// [`with_no_git_that_runs_nothing_runs`]: the directory to look up from.
	#[cfg(unix)]
	const ENV_NO_GIT_DIR: &str = "STENCIL_GIT_TEST_NO_GIT_DIR";

	/// Set on the re-executed child of
	/// [`what_git_starts_is_found_on_the_login_path`]: the login shell's
	/// `PATH`.
	#[cfg(unix)]
	const ENV_LOGIN_PATH: &str = "STENCIL_GIT_TEST_LOGIN_PATH";

	/// Runs `test` (a test of this module) alone in a re-executed copy of the
	/// test binary with `envs` set, failing when it fails or takes over a
	/// minute. For what is settled once per process: which git runs, where
	/// the login shell's `PATH` comes from.
	#[cfg(unix)]
	fn rerun(test: &str, envs: &[(&str, &OsStr)]) {
		use std::time::{Duration, Instant};
		let name = format!(
			"{}::{test}",
			module_path!()
				.split_once("::")
				.expect("crate-qualified module path")
				.1
		);
		let mut child = Command::new(std::env::current_exe().expect("test binary"))
			.args(["--exact", &name, "--nocapture", "--test-threads=1"])
			.envs(envs.iter().copied())
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.expect("re-exec test binary");
		let deadline = Instant::now() + Duration::from_secs(60);
		while child.try_wait().expect("wait").is_none() {
			if Instant::now() >= deadline {
				let _ = child.kill();
				let _ = child.wait();
				panic!("{test} hung");
			}
			std::thread::sleep(Duration::from_millis(20));
		}
		let output = child.wait_with_output().expect("child output");
		assert!(
			output.status.success(),
			"{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
	}

	/// A fresh directory under the temp dir, gone when dropped.
	struct Scratch(PathBuf);

	impl Scratch {
		fn new(name: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("git-open-{name}-{}", std::process::id()));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(&dir).expect("temp dir");
			Self(dir)
		}

		fn git(&self, args: &[&str]) {
			let out = Command::new("git")
				.arg("-C")
				.arg(&self.0)
				.args(args)
				.output()
				.expect("git");
			assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	#[test]
	fn outside_a_repository_names_the_directory_looked_from() {
		let dir = Scratch::new("outside");
		let error = discover(&dir.0, &GitConfig::default()).expect_err("no repository");
		assert!(error.starts_with(&dir.0.display().to_string()), "{error}");
	}

	#[test]
	fn a_repository_git_refuses_says_why_rather_than_not_a_repository() {
		let dir = Scratch::new("refused");
		dir.git(&["init", "-q", "-b", "main"]);
		// What an older git says of a repository using a newer extension
		// (reftable refs, say).
		dir.git(&["config", "core.repositoryformatversion", "1"]);
		dir.git(&["config", "extensions.tomorrow", "true"]);
		let error = discover(&dir.0, &GitConfig::default()).expect_err("refused");
		assert!(error.contains(&dir.0.display().to_string()), "{error}");
		assert!(error.contains("tomorrow"), "git's reason: {error}");
		assert!(!error.contains("not inside a git repository"), "{error}");
	}

	#[test]
	fn a_refusal_keeps_gits_reason_on_one_line() {
		let dir = Path::new("/home/me/src/repo");
		let plain = "fatal: not a git repository (or any of the parent directories): .git\n";
		assert!(matches!(refusal(dir, plain), GitError::NotRepo { detail: None, .. }));
		let boundary = "fatal: not a git repository (or any parent up to mount point \
		                /home)\nStopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM \
		                not set).\n";
		let GitError::NotRepo { path, detail: Some(detail) } = refusal(dir, boundary) else {
			panic!("not a repository, with where git stopped");
		};
		assert_eq!(path, dir);
		assert!(detail.contains("GIT_DISCOVERY_ACROSS_FILESYSTEM"), "{detail}");
		let owner = "fatal: detected dubious ownership in repository at '/home/me/src/repo'\nTo add \
		             an exception for this directory, call:\n\n\tgit config --global --add \
		             safe.directory /home/me/src/repo\n";
		let GitError::Refused { path, why } = refusal(dir, owner) else {
			panic!("a repository git refuses is no missing one");
		};
		assert_eq!(path, dir);
		assert!(why.contains("safe.directory /home/me/src/repo"), "the fix git names: {why}");
		assert!(!why.contains('\n') && !why.contains("fatal:"), "{why}");
	}

	/// The only git on `PATH` fails `git --version` (the Xcode shim before
	/// its license is accepted) and hangs on anything else: discovery and
	/// `init` say no git runs, and run nothing. Which git runs is settled
	/// once per process, so this runs in a re-executed copy of the test
	/// binary with that `PATH`.
	#[cfg(unix)]
	#[test]
	fn with_no_git_that_runs_nothing_runs() {
		use std::os::unix::fs::PermissionsExt as _;
		if let Some(dir) = std::env::var_os(ENV_NO_GIT_DIR) {
			let dir = PathBuf::from(dir);
			let error = discover(&dir, &GitConfig::default()).expect_err("no git runs");
			assert!(error.contains("license"), "why no git runs: {error}");
			let init = ops::init(&GitConfig::default(), &dir.join("fresh"), "main");
			assert!(matches!(init, Err(GitError::NoGit(_))), "{init:?}");
			return;
		}
		let dir = Scratch::new("no-git");
		let bin = dir.0.join("bin");
		std::fs::create_dir_all(&bin).expect("bin");
		let sleep = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
			.map(|path| path.join("sleep"))
			.find(|path| path.is_file())
			.unwrap_or_else(|| PathBuf::from("/bin/sleep"));
		let shim = format!(
			"#!/bin/sh\nif [ \"$1\" = --version ]; then\n\techo 'You have not agreed to the Xcode \
			 license agreements.' >&2\n\texit 69\nfi\nexec '{}' 600\n",
			sleep.display()
		);
		let git = bin.join("git");
		std::fs::write(&git, shim).expect("shim");
		std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("chmod");
		rerun("with_no_git_that_runs_nothing_runs", &[
			(ENV_NO_GIT_DIR, dir.0.as_os_str()),
			("PATH", bin.as_os_str()),
		]);
	}

	/// What git starts itself (here a shell alias; in a repository tracking
	/// images with LFS, the `git-lfs` filter every status runs) is found on
	/// the login shell's `PATH`, which an app started from the Dock lacks.
	/// Where that comes from is set once per process, so this runs in a
	/// re-executed copy of the test binary.
	#[cfg(unix)]
	#[test]
	fn what_git_starts_is_found_on_the_login_path() {
		use std::{os::unix::fs::PermissionsExt as _, sync::LazyLock};

		/// The login shell's `PATH` the parent passed down.
		fn login() -> Option<&'static str> {
			static PATH: LazyLock<Option<String>> =
				LazyLock::new(|| std::env::var(ENV_LOGIN_PATH).ok());
			PATH.as_deref()
		}

		fn fallback() -> &'static str {
			""
		}

		if std::env::var_os(ENV_LOGIN_PATH).is_some() {
			stencil_vcs::git::program::set_login_path(login, fallback);
			let out = base_command(&GitConfig::default())
				.expect("git runs")
				.args(["-c", "alias.helped=!stencil-git-test-helper", "helped"])
				.output()
				.expect("git");
			assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
			assert_eq!(String::from_utf8_lossy(&out.stdout), "helped\n");
			return;
		}
		let dir = Scratch::new("login-path");
		let helper = dir.0.join("stencil-git-test-helper");
		std::fs::write(&helper, "#!/bin/sh\necho helped\n").expect("helper");
		std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
		let path = std::env::var_os("PATH").unwrap_or_default();
		let login =
			std::env::join_paths(std::iter::once(dir.0.clone()).chain(std::env::split_paths(&path)))
				.expect("login PATH");
		rerun("what_git_starts_is_found_on_the_login_path", &[(ENV_LOGIN_PATH, &login)]);
	}

	#[test]
	fn commands_drop_inherited_variables_that_point_git_elsewhere() {
		// A configured program: no `PATH` search, so this holds without git.
		let config =
			GitConfig { program: String::from("/usr/local/bin/git"), ..GitConfig::default() };
		let command = base_command(&config).expect("a configured program needs no search");
		let removed: Vec<_> = command
			.get_envs()
			.filter(|(_, value)| value.is_none())
			.map(|(key, _)| key.to_string_lossy().into_owned())
			.collect();
		for inherited in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] {
			assert!(removed.iter().any(|k| k == inherited), "{inherited} kept: {removed:?}");
		}
	}
}
