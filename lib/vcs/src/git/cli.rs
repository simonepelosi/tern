//! The git-CLI escape hatch for reftable ref reads (no in-process reftable
//! implementation exists) and the working-tree summary (`git status`, whose
//! untracked walk and stat refresh gitoxide would have to reimplement).
//!
//! The runner applies a hardened subprocess contract:
//! non-interactive env (`GIT_TERMINAL_PROMPT=0`, askpass rejection, `LC_ALL`
//! handling), `--no-optional-locks` (every call is a read, so the repository's
//! fsmonitor and untracked cache stay on), ambient `GIT_DIR`-family vars
//! stripped, bounded output capture, and a deadline kill.

use std::{
	io,
	path::Path,
	process::{Command, Stdio},
	time::Duration,
};

use tokio::{
	io::{AsyncRead, AsyncReadExt as _},
	process::Child,
};

use crate::error::{Error, Result};

/// Deadline for synchronous plumbing on render paths (reftable HEAD reads):
/// a stalled invocation degrades instead of freezing the UI.
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum captured stdout bytes before truncation.
pub const OUTPUT_LIMIT_BYTES: usize = 8 * 1024 * 1024;

const TRUNCATION_MARKER: &str = "\n[git subprocess output truncated at the capture limit]\n";

/// Captured result of a completed git invocation.
#[derive(Debug, Clone)]
pub struct CliOutput {
	/// Process exit code (a deadline kill returns [`Error::CliTimeout`]
	/// instead).
	pub exit_code: i32,
	/// Captured stdout, possibly truncated.
	pub stdout:    String,
}

/// Captured result of a completed git invocation, stdout kept as raw bytes
/// (paths in `-z` output need not be UTF-8).
#[derive(Debug, Clone)]
pub struct CliBytes {
	/// Process exit code (a deadline kill returns [`Error::CliTimeout`]
	/// instead).
	pub exit_code: i32,
	/// Captured stdout, cut at the retention cap.
	pub stdout:    Vec<u8>,
	/// Whether stdout exceeded the cap and was cut.
	pub truncated: bool,
}

/// A git in this process: runs a command line in a directory, answering its
/// exit code and stdout.
pub type InProcess = fn(&Path, &[String]) -> (i32, Vec<u8>);

/// The git [`set_in_process`] set.
static IN_PROCESS: std::sync::OnceLock<InProcess> = std::sync::OnceLock::new();

/// Sets the git that stands in for the executable where no program can be
/// started; elsewhere it changes nothing.
pub fn set_in_process(run: InProcess) {
	let _ = IN_PROCESS.set(run);
}

/// Apply the non-interactive environment contract to a command builder:
/// prompts rejected, editors disabled, ambient repo-location and pathspec
/// overrides stripped, `LC_MESSAGES=C` for parseable errors while preserving a
/// UTF-8 character locale. `LC_ALL` must go: it outranks `LC_MESSAGES`, so
/// leaving it inherited would hand back localized diagnostics.
///
/// The `*_PATHSPECS` variables are global pathspec modes, so an inherited
/// `GIT_LITERAL_PATHSPECS=1` would make the `:(literal)` magic this crate
/// builds match a filename containing that prefix (i.e. nothing), and
/// `GIT_ICASE_PATHSPECS=1` would match case variants the caller did not ask
/// for. Explicit magic is only explicit once they are gone.
fn apply_env(cmd: &mut Command) {
	for stripped in super::AMBIENT_OVERRIDES {
		cmd.env_remove(stripped);
	}
	if let Some(lc_all) = std::env::var_os("LC_ALL") {
		let lc_all = lc_all.to_string_lossy().into_owned();
		if is_utf8_locale(&lc_all) {
			cmd.env("LC_CTYPE", &lc_all);
		}
	}
	cmd.env_remove("LC_ALL");
	cmd.env("LC_MESSAGES", "C");
	cmd.env("GIT_OPTIONAL_LOCKS", "0");
	cmd.env("GIT_ASKPASS", "true");
	cmd.env("GIT_EDITOR", "true");
	cmd.env("GIT_TERMINAL_PROMPT", "0");
	cmd.env("SSH_ASKPASS", "false");
}

/// Loose match for a UTF-8 character locale (`en_US.UTF-8`, `C.utf8`, …).
fn is_utf8_locale(value: &str) -> bool {
	let lower = value.to_ascii_lowercase();
	["utf-8", "utf8"].iter().any(|needle| {
		lower
			.split(['.', '_', '-', '@'])
			.any(|part| part == *needle)
			|| lower.ends_with(needle)
			|| lower.contains(&format!(".{needle}"))
	})
}

/// Synchronous bounded runner with a caller-chosen deadline; render paths pass
/// [`SYNC_TIMEOUT`] so a stalled git cannot freeze the UI. Stdout is drained
/// concurrently with capped retention, so output larger than the OS pipe
/// buffer can never stall the child into a spurious timeout; stderr is
/// discarded.
pub fn run_sync(cwd: &Path, args: &[String], timeout: Duration) -> Result<CliOutput> {
	run_sync_capped(cwd, args, timeout, OUTPUT_LIMIT_BYTES)
}

/// [`run_sync`] with an explicit stdout retention cap.
pub fn run_sync_capped(
	cwd: &Path,
	args: &[String],
	timeout: Duration,
	limit: usize,
) -> Result<CliOutput> {
	let out = run_sync_bytes(cwd, args, timeout, limit)?;
	let mut stdout = String::from_utf8_lossy_owned(out.stdout);
	if out.truncated {
		stdout.push_str(TRUNCATION_MARKER);
	}
	Ok(CliOutput { exit_code: out.exit_code, stdout })
}

/// [`run_sync_capped`] without decoding: stdout is returned byte for byte and
/// truncation is reported as a flag rather than an appended marker.
pub fn run_sync_bytes(
	cwd: &Path,
	args: &[String],
	timeout: Duration,
	limit: usize,
) -> Result<CliBytes> {
	if cfg!(not(hosts)) {
		let run = IN_PROCESS
			.get()
			.ok_or_else(|| spawn_error(cwd, std::io::ErrorKind::Unsupported.into()))?;
		let (exit_code, mut stdout) = run(cwd, args);
		let truncated = stdout.len() > limit;
		stdout.truncate(limit);
		return Ok(CliBytes { exit_code, stdout, truncated });
	}
	let _span = tracing::debug_span!("git", cmd = subcommand(args)).entered();
	let started = std::time::Instant::now();
	let mut cmd = Command::new(super::program::program().map_err(Error::NoGit)?);
	let add_prefix = !args.iter().any(|arg| arg == "--no-optional-locks");
	if add_prefix {
		cmd.arg("--no-optional-locks");
	}
	cmd.args(args)
		.current_dir(cwd)
		.stdin(Stdio::null())
		.stderr(Stdio::null());
	apply_env(&mut cmd);
	super::program::with_login_path(&mut cmd);
	stencil_os::console::windowless(&mut cmd);
	let Some(out) = stencil_os::block_on(capture(cmd, cwd, timeout, limit))? else {
		tracing::warn!(cmd = subcommand(args), ?timeout, "git timed out");
		let prefix = if add_prefix {
			"--no-optional-locks "
		} else {
			""
		};
		return Err(Error::CliTimeout { command: format!("git {prefix}{}", args.join(" ")) });
	};
	tracing::debug!(
		cmd = subcommand(args),
		status = out.exit_code,
		bytes = out.stdout.len(),
		truncated = out.truncated,
		elapsed = ?started.elapsed(),
		"git finished"
	);
	Ok(out)
}

/// The git subcommand of `args`: the first word that is neither an option nor
/// the value of `-c`/`-C`. Only for diagnostics.
fn subcommand(args: &[String]) -> &str {
	let mut args = args.iter();
	while let Some(arg) = args.next() {
		if arg == "-c" || arg == "-C" {
			args.next();
		} else if !arg.starts_with('-') {
			return arg;
		}
	}
	""
}

/// Run the command to completion (including stdout EOF), or kill and reap it
/// on an I/O error or deadline. The pipe closes before cleanup: a descendant
/// that inherited stdout must not hold the caller or a reader thread hostage.
async fn capture(
	mut command: Command,
	cwd: &Path,
	timeout: Duration,
	limit: usize,
) -> Result<Option<CliBytes>> {
	#[cfg(windows)]
	let stdout = windows_stdout(&mut command).await?;
	#[cfg(not(windows))]
	command.stdout(Stdio::piped());
	let mut child = tokio::process::Command::from(command)
		.kill_on_drop(true)
		.spawn()
		.map_err(|err| spawn_error(cwd, err))?;
	#[cfg(not(windows))]
	let stdout = child.stdout.take().expect("spawned with piped stdout");

	let result = collect(stdout, &mut child, timeout, limit).await;
	if !matches!(result, Ok(Some(_))) {
		loop {
			match child.kill().await {
				Ok(()) => break, // Tokio kills and reaps.
				Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
				Err(err) => {
					// A descendant can still hold stdout after git exits. A
					// failed kill is harmless if we can reap it now; never
					// wait indefinitely for a live child we couldn't kill.
					if child.try_wait()?.is_none() {
						return Err(err.into());
					}
					break;
				},
			}
		}
	}
	Ok(result?)
}

/// Tokio's standard Windows child stdout uses a blocking-pool read, which
/// cannot be cancelled if a descendant holds the writer. Give the child a
/// normal synchronous write handle, but use overlapped I/O on the read end.
#[cfg(windows)]
async fn windows_stdout(
	command: &mut Command,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
	use tokio::net::windows::named_pipe::ServerOptions;

	let mut nonce = [0; 16];
	getrandom::fill(&mut nonce).map_err(io::Error::other)?;
	let name = format!(r"\\.\pipe\stencil-git-{:032x}", u128::from_ne_bytes(nonce));
	let reader = ServerOptions::new()
		.first_pipe_instance(true)
		.max_instances(1)
		.access_outbound(false)
		.reject_remote_clients(true)
		.create(&name)?;
	let writer = std::fs::OpenOptions::new().write(true).open(name)?;
	reader.connect().await?;
	command.stdout(writer);
	Ok(reader)
}

/// One deadline for both phases. Check it on *each read*, even after the
/// retention cap: a producer with permanently ready stdout need never yield.
async fn collect(
	mut stdout: impl AsyncRead + Unpin,
	child: &mut Child,
	timeout: Duration,
	limit: usize,
) -> io::Result<Option<CliBytes>> {
	let deadline = tokio::time::sleep(timeout);
	tokio::pin!(deadline);
	let mut retained = Vec::new();
	let mut buf = [0; 8192];
	let mut truncated = false;
	loop {
		let result = tokio::select! {
			biased;
			() = &mut deadline => return Ok(None),
			result = stdout.read(&mut buf) => result,
		};
		match result {
			Ok(0) => break,
			Ok(n) => {
				let keep = n.min(limit - retained.len());
				retained.extend_from_slice(&buf[..keep]);
				truncated |= n > keep;
			},
			Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
			Err(err) => return Err(err),
		}
	}
	drop(stdout);
	let status = loop {
		let result = tokio::select! {
			biased;
			() = &mut deadline => return Ok(None),
			result = child.wait() => result,
		};
		match result {
			Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
			result => break result?,
		}
	};
	Ok(Some(CliBytes { exit_code: status.code().unwrap_or(-1), stdout: retained, truncated }))
}

fn spawn_error(cwd: &Path, err: std::io::Error) -> Error {
	if err.kind() == std::io::ErrorKind::NotFound {
		// A deleted cwd also surfaces as spawn ENOENT; only blame the binary
		// when the working directory actually exists.
		let message = if cwd.exists() {
			stencil_i18n::tr!("git.not_installed").into_owned()
		} else {
			stencil_i18n::tr!("git.missing_working_directory", path = cwd.to_string_lossy())
		};
		return Error::backend("git spawn", message);
	}
	Error::Io(err)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn captures_stdout_from_inside_a_current_thread_runtime() {
		let mut cmd = Command::new("git");
		cmd.arg("--version");
		let out = stencil_os::block_on(capture(cmd, Path::new("."), SYNC_TIMEOUT, 3))
			.expect("run git")
			.expect("completed before deadline");
		assert_eq!(out.stdout.as_slice(), b"git");
		assert!(out.truncated);
		assert_eq!(out.exit_code, 0);
	}

	#[cfg(unix)]
	fn shell(script: &str, timeout: Duration, limit: usize) -> Option<CliBytes> {
		let mut cmd = Command::new("/bin/sh");
		cmd.args(["-c", script])
			.stdin(Stdio::null())
			.stderr(Stdio::null());
		stencil_os::block_on(capture(cmd, Path::new("/"), timeout, limit)).expect("run shell")
	}

	#[cfg(unix)]
	#[test]
	fn deadline_bounds_both_stdout_and_child_exit() {
		for script in [
			"exec 1>&-; exec sleep 4", // EOF, but the child is still running.
			"sleep 4 & exit 0",        // The child exits; its descendant holds stdout.
			"exec yes",                // No EOF and a perpetually readable pipe.
		] {
			let start = std::time::Instant::now();
			assert!(shell(script, Duration::from_millis(100), 0).is_none(), "{script}");
			assert!(start.elapsed() < Duration::from_secs(3), "{script}");
		}
	}

	#[cfg(unix)]
	#[test]
	fn drains_past_cap_without_losing_status_or_raw_bytes() {
		let out = shell("dd if=/dev/zero bs=65536 count=16; exit 7", SYNC_TIMEOUT, 3)
			.expect("completed before deadline");
		assert_eq!(out.exit_code, 7);
		assert_eq!(out.stdout, [0; 3]);
		assert!(out.truncated);
		let exact = shell(r"printf '\377\000'", SYNC_TIMEOUT, 2).expect("completed before deadline");
		assert_eq!(exact.stdout, [0xff, 0]);
		assert!(!exact.truncated);
	}

	/// Set on the re-executed child; carries the fixture repository it should
	/// probe. Its presence is what tells the test body which side it is on.
	const ENV_PROBE_REPO: &str = "PI_VCS_TEST_ENV_PROBE_REPO";

	/// Asks git to report the ambient variables it was started with. A `!`-alias
	/// is the only way to make git print its own environment.
	const ENV_PROBE_ALIAS: &str = r#"!printf 'LC_ALL=[%s] LC_CTYPE=[%s] LC_MESSAGES=[%s] LITERAL=[%s] ICASE=[%s]' "$LC_ALL" "$LC_CTYPE" "$LC_MESSAGES" "$GIT_LITERAL_PATHSPECS" "$GIT_ICASE_PATHSPECS""#;

	/// Two guarantees this crate builds on top of, both of which depend on what
	/// the child process actually receives:
	///
	/// - The ownership fallback reads git's diagnostic, and `LC_ALL` outranks
	///   `LC_MESSAGES`, so an inherited one hands back a translated message that
	///   [`is_dubious_ownership`] cannot match.
	/// - The `:(literal)` magic this crate builds is only explicit once the
	///   global pathspec modes are gone; `GIT_LITERAL_PATHSPECS=1` would turn
	///   the prefix into filename text and match nothing.
	///
	/// Asserted through [`run_sync`] rather than [`apply_env`] directly, because
	/// the regression this covers was the synchronous builder not calling the
	/// helper. The variables have to be present before the process starts, and
	/// `set_var` in a running test binary is observable by every other thread,
	/// so the probe runs in a re-executed copy of this test binary spawned with
	/// them already in its environment.
	#[test]
	fn sync_runner_pins_message_locale_and_scrubs_pathspec_modes() {
		if let Some(repo) = std::env::var_os(ENV_PROBE_REPO) {
			let out = run_sync(
				Path::new(&repo),
				&["-c".to_owned(), format!("alias.envprobe={ENV_PROBE_ALIAS}"), "envprobe".to_owned()],
				SYNC_TIMEOUT,
			)
			.expect("run alias");

			assert_eq!(out.exit_code, 0, "alias failed: {out:?}");
			assert!(out.stdout.contains("LC_ALL=[]"), "LC_ALL leaked: {out:?}");
			assert!(out.stdout.contains("LC_MESSAGES=[C]"), "messages not pinned: {out:?}");
			// The character locale is preserved so paths keep round-tripping as
			// UTF-8; only the message locale is forced.
			assert!(
				out.stdout.contains("LC_CTYPE=[fr_FR.UTF-8]"),
				"UTF-8 character locale dropped: {out:?}"
			);
			assert!(out.stdout.contains("LITERAL=[]"), "literal pathspec mode leaked: {out:?}");
			assert!(out.stdout.contains("ICASE=[]"), "icase pathspec mode leaked: {out:?}");
			return;
		}

		let dir = tempfile::tempdir().expect("tempdir");
		let init = std::process::Command::new("git")
			.args(["init", "-q", "-b", "main"])
			.current_dir(dir.path())
			.status()
			.expect("spawn git init");
		assert!(init.success(), "git init failed");

		let name = format!(
			"{}::sync_runner_pins_message_locale_and_scrubs_pathspec_modes",
			module_path!()
				.split_once("::")
				.expect("crate-qualified module path")
				.1
		);
		let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
			.args(["--exact", &name, "--nocapture", "--test-threads=1"])
			.env(ENV_PROBE_REPO, dir.path())
			.env("LC_ALL", "fr_FR.UTF-8")
			.env("GIT_LITERAL_PATHSPECS", "1")
			.env("GIT_ICASE_PATHSPECS", "1")
			.output()
			.expect("re-exec test binary");
		assert!(
			child.status.success(),
			"environment probe failed:\n{}{}",
			String::from_utf8_lossy(&child.stdout),
			String::from_utf8_lossy(&child.stderr)
		);
	}
}
