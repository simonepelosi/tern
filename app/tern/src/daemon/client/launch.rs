//! Starting, stopping and replacing this machine's daemon process.

use super::*;

/// Whether the daemon on `socket` was gone within `wait`: its lock is free
/// ([`transport::released`]) and its socket stopped accepting connections.
/// Check the lock first to avoid probing a daemon still saving its state,
/// then again after a failed connection: another daemon may have taken
/// the lock in [`transport::bind`] but not started listening yet.
pub(in crate::daemon) fn gone_within(socket: &Path, wait: Duration) -> bool {
	let deadline = Instant::now() + wait;
	while Instant::now() < deadline {
		if transport::released(socket)
			&& transport::connect(socket).is_err()
			&& transport::released(socket)
		{
			return true;
		}
		thread::sleep(Duration::from_millis(10));
	}
	false
}

/// Stops the daemon `pid` serving `socket`: SIGTERM, then SIGKILL, each
/// given [`STOP`] to be gone ([`gone_within`]). The socket and its lock,
/// not the pid, tell: a killed daemon whose parent lives on stays a zombie.
///
/// # Errors
/// When `pid` is out of range, signaling it fails, or the socket still
/// accepts connections after both signals.
#[cfg(unix)]
pub(in crate::daemon) fn stop(pid: u32, socket: &Path) -> Result<(), String> {
	use stencil_os::process::{Signal, signal};

	outlive_pane(socket);
	for sent in [Signal::Terminate, Signal::Kill] {
		if let Err(error) = signal(pid, sent)
			&& error.kind() != io::ErrorKind::NotFound
		{
			return Err(stencil_i18n::tr!(
				"daemon.client_launch.stop_old_session_pid",
				pid = stencil_i18n::Arg::display(&pid),
				error = stencil_i18n::Arg::display(&error),
			));
		}
		if gone_within(socket, STOP) {
			return Ok(());
		}
	}
	Err(stencil_i18n::tr!(
		"daemon.client_launch.old_session_pid_did_stop",
		pid = stencil_i18n::Arg::display(&pid),
	))
}

/// Keeps this process running through its pane's hang-up when it was
/// started from a shell in a pane of the daemon on `socket` (its
/// `TERN_PANE_SOCKET` names that socket), which it is about to stop: the
/// shell passes SIGHUP on to its jobs as the daemon ends it, and the
/// signal's default action would end this window with them. SIGHUP is
/// caught and left unread ([`stencil_os::signal`]) rather than set to
/// `SIG_IGN`, which every program this process starts from then on would
/// inherit.
#[cfg(unix)]
pub(in crate::daemon) fn outlive_pane(socket: &Path) {
	if std::env::var_os(PANE_SOCKET_ENV).is_none_or(|own| Path::new(&own) != socket) {
		return;
	}
	if let Err(error) = stencil_os::signal::catch(&[libc::SIGHUP]) {
		tracing::warn!(%error, "cannot outlive the pane's hang-up");
	}
}

/// Stops the daemon `pid` serving `socket` with `TerminateProcess` (an
/// older build knows no gentler way), giving the pipe [`STOP`] to go. Its
/// panes' consoles close with it, ending their programs.
///
/// # Errors
/// When the pipe still accepts connections after [`STOP`] (the process
/// could not be opened or terminated, or did not exit).
#[cfg(windows)]
pub(in crate::daemon) fn stop(pid: u32, socket: &Path) -> Result<(), String> {
	use stencil_os::process::{Signal, signal};

	// A failure (the daemon may be exiting already) shows in whether the
	// pipe goes.
	let failed = signal(pid, Signal::Kill).err();
	if gone_within(socket, STOP) {
		return Ok(());
	}
	Err(match failed {
		Some(error) => format!("could not stop the old session daemon (pid {pid}): {error}"),
		None => format!("the old session daemon (pid {pid}) did not stop"),
	})
}

/// Starts `exe`'s `tern daemon` on `socket` so that it outlives this
/// process.
///
/// On macOS launchd starts it as Tern's launch agent ([`crate::daemon::AGENT`])
/// when `exe` is this process's executable, Tern runs from its bundle and
/// the agent serves `socket` ([`agent_serves`]): no window is then its
/// parent, and macOS keeps an app that quit while a process it started runs
/// on in the Dock as "Running in Background". Else, or when the agent does
/// not start (the user turned Tern's background items off), this process
/// spawns it ([`spawn_daemon`]), as it does while launchd's agent process is
/// an old daemon reaping the programs it handed on
/// ([`crate::daemon::server::reaping`]): launchd starts none beside it.
///
/// # Errors
/// When the process cannot start.
pub(in crate::daemon) fn start_daemon(exe: &Path, socket: &Path) -> io::Result<()> {
	#[cfg(target_os = "macos")]
	if agent_serves(exe, socket) {
		match stencil_platform::agent_process(&crate::daemon::AGENT) {
			Ok(Some(pid)) if crate::daemon::server::reaping(socket, pid) => {
				let target = daemon_program(exe);
				if crate::daemon::server::ask_reaper_to_spawn(socket, pid, &target) {
					return Ok(());
				}
				// The reaper may have exited just as we checked; if so, launchd can
				// start the agent itself now.
				if !crate::daemon::server::reaping(socket, pid)
					&& stencil_platform::start_agent(&crate::daemon::AGENT).is_ok()
				{
					return Ok(());
				}
			},
			_ => match stencil_platform::start_agent(&crate::daemon::AGENT) {
				Ok(()) => return Ok(()),
				Err(error @ AgentError::Unavailable) => {
					tracing::debug!(error = %error, "no daemon launch agent; spawning the daemon");
				},
				Err(error) => {
					tracing::warn!(error = %error, "daemon launch agent did not start; spawning the daemon");
				},
			},
		}
	}
	spawn_daemon(exe, socket)
}

/// Spawns `exe`'s daemon program ([`daemon_program`]) on `socket` as a
/// child of this process, detached: no stdio, on Unix its own process
/// group, on Windows no console, on macOS responsible for itself
/// (`stencil_os::responsibility`) as the launch agent is: its programs
/// keep Tern's privacy permissions after this process (a window, the menu
/// bar helper, `tern daemon --login`) exits. [`start_daemon`] when the
/// launch agent does not; a rescue from a stuck daemon
/// (`crate::daemon::rescue`) always, as launchd takes the stuck process for the
/// agent's running job.
///
/// # Errors
/// When the process cannot start.
pub(in crate::daemon) fn spawn_daemon(exe: &Path, socket: &Path) -> io::Result<()> {
	let mut command = std::process::Command::new(daemon_program(exe));
	command
		.arg("daemon")
		.arg("--socket")
		.arg(socket)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null());
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt as _;
		command.process_group(0);
		// SAFETY: `restore` is async-signal-safe. The daemon's shells get
		// the user's open-file limit, not the one this process raised to.
		unsafe { command.pre_exec(stencil_os::open_files::restore) };
	}
	#[cfg(target_os = "macos")]
	stencil_os::responsibility::disclaim(&mut command)?;
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt as _;

		use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
		// No new process group: it would start the daemon ignoring Ctrl+C,
		// which each pane spawn has to undo for its program
		// (`stencil_os::console::heed_ctrl_c`).
		command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
	}
	let mut child = command.spawn().inspect_err(|error| {
		tracing::error!(error = %error, "cannot spawn daemon process");
	})?;
	let pid = child.id();
	tracing::debug!(program = "tern", pid, "daemon process spawned");
	// Waited for, so one that exits (refusing to start, or later) leaves
	// no zombie behind under a long-lived parent (`tern remote serve`).
	let reaper = stencil_thread::Builder::new("tern-daemon-reap", stencil_thread::Qos::Background)
		.spawn(move || match child.wait() {
			Ok(status) => tracing::debug!(program = "tern", pid, status = %status, "daemon exited"),
			Err(error) => tracing::warn!(pid, error = %error, "cannot wait for the daemon"),
		});
	if let Err(error) = reaper {
		tracing::warn!(pid, error = %error, "cannot start the daemon's reaper");
	}
	Ok(())
}

/// The program `exe`'s `tern daemon` runs: Tern.app's own executable, as
/// Tern's launch agent does ([`crate::daemon::AGENT`]), when `exe` is the
/// executable of its helper app `Tern Tray` (the menu bar icon restarting the
/// daemon, [`stencil_platform::app_program`]), else `exe`. A daemon run from
/// the helper would give its programs the helper's privacy permissions.
pub(in crate::daemon) fn daemon_program(exe: &Path) -> std::path::PathBuf {
	let tern = <crate::view::Tern as stencil_window::App>::identity();
	stencil_platform::app_program(&tern, exe)
}

/// Whether Tern's launch agent is `exe`'s daemon on `socket`: it runs this
/// process's bundle's executable ([`daemon_program`]) in launchd's
/// environment, which sets none
/// of the variables that move the socket ([`crate::daemon::SOCKET_ENV`],
/// `TERN_CONFIG_DIR`, `XDG_RUNTIME_DIR`), so it serves the user's default
/// socket.
#[cfg(target_os = "macos")]
pub(in crate::daemon) fn agent_serves(exe: &Path, socket: &Path) -> bool {
	let home = std::env::var_os("HOME");
	let launchd = move |key: &str| if key == "HOME" { home.clone() } else { None };
	std::env::current_exe().is_ok_and(|own| own == exe)
		&& crate::daemon::socket_path_in(Env::new(&launchd)).as_deref() == Some(socket)
}
