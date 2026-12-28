//! The session daemon an authenticated client is relayed to: the user's
//! own (user mode), found or started, or the one a real login starts for
//! the account it acts as (system mode).

use std::{
	io,
	path::Path,
	time::{Duration, Instant},
};
#[cfg(unix)]
use std::{path::PathBuf, process::Stdio};

#[cfg(unix)]
use stencil_net::gate::PeerAddr;
#[cfg(unix)]
use tokio::{
	net::UnixStream,
	process::{Child, Command},
};

#[cfg(unix)]
use super::{Server, connection::Authed};
#[cfg(unix)]
use crate::daemon::remote::{access::Pam, login};
use crate::daemon::{identity, transport::AsyncClientStream};

/// How long a freshly started daemon (user mode) gets to answer.
const STARTUP: Duration = Duration::from_secs(5);
/// How long the login helper gets to say how the login went: well past what
/// its own waits on the user's daemon add up to ([`login`]), as PAM's
/// modules may ask a directory server.
#[cfg(unix)]
const LOGIN: Duration = Duration::from_mins(1);
/// How long a helper told to end gets to close its login before it is
/// killed.
#[cfg(unix)]
const LEAVE: Duration = Duration::from_secs(10);

/// The session daemon an authenticated client is relayed to.
pub(super) struct Attached {
	/// The connection to it.
	pub(super) daemon: AsyncClientStream,
	/// The login helper that started it (system mode), which stays until
	/// the connection ends.
	#[cfg(unix)]
	pub(super) login:  Option<Child>,
}

impl Attached {
	/// This user's own daemon, `daemon` (user mode).
	pub(super) const fn own(daemon: AsyncClientStream) -> Self {
		Self {
			daemon,
			#[cfg(unix)]
			login: None,
		}
	}
}

/// This user's session daemon (user mode): found, or started, unless its
/// user stopped it at the machine (`daemon::held_refusal`): the client
/// then hears that its sessions were stopped there.
#[tracing::instrument(level = "debug", skip_all, name = "remote_attach")]
pub(super) async fn own_daemon() -> io::Result<AsyncClientStream> {
	let socket = crate::daemon::socket_path().ok_or_else(|| {
		io::Error::other(
			stencil_i18n::tr!("daemon.remote_serve_attach.no_directory_s_socket",).into_owned(),
		)
	})?;
	match connect_daemon(&socket).await {
		Ok(daemon) => return Ok(daemon),
		// Another user's (or an elevated) daemon holds the pipe: one
		// started here could not take it.
		Err(error) if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied => {
			return Err(error);
		},
		Err(_) => {},
	}
	if let Some(why) = crate::daemon::held_refusal(&socket, &identity::hostname()) {
		return Err(io::Error::other(why));
	}
	// What the daemon would refuse to start in, said here rather than as
	// its socket missing.
	#[cfg(unix)]
	if let Some(dir) = socket.parent().filter(|d| !d.is_empty()) {
		crate::daemon::transport::prepare_dir(dir)?;
	}
	// The remote service has no window. On macOS its new session daemon must
	// outlive desktop logout too, not register or kickstart the app's graphical
	// launch agent.
	crate::daemon::client::spawn_daemon(&std::env::current_exe()?, &socket)?;
	let deadline = Instant::now() + STARTUP;
	loop {
		match connect_daemon(&socket).await {
			Ok(daemon) => return Ok(daemon),
			Err(error) if Instant::now() >= deadline => {
				let log =
					stencil_trace::log_dir().map_or_default(|dir| format!(" in {}", dir.display()));
				return Err(io::Error::new(
					error.kind(),
					format!(
						"the session daemon did not start ({}: {error}); its log{log} says why",
						socket.display()
					),
				));
			},
			Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
		}
	}
}

/// Connects to this user's session daemon on `socket`.
///
/// # Errors
/// When nothing listens there; on Windows also when the pipe's server is
/// not this user's process.
async fn connect_daemon(socket: &Path) -> io::Result<AsyncClientStream> {
	#[cfg(unix)]
	{
		UnixStream::connect(socket).await
	}
	// The pipe's owner is checked as it opens, which may wait for a busy
	// pipe: off the event loop.
	#[cfg(windows)]
	{
		use crate::daemon::transport;
		let socket = socket.to_path_buf();
		stencil_os::unblock(stencil_thread::Qos::User, move || {
			transport::connect(&socket).and_then(transport::into_async)
		})
		.await?
	}
}

/// The session daemon of the account `authed` acts as, through a real
/// login (system mode; the helper stays until the connection ends).
#[cfg(unix)]
#[tracing::instrument(level = "debug", skip_all, name = "remote_attach")]
pub(super) async fn login_session(
	server: &Server,
	authed: &Authed,
	peer: &PeerAddr,
) -> io::Result<Attached> {
	let (user, uid) = (authed.account.name.clone(), authed.account.uid);
	let identity = authed.identity.to_env();
	let from = peer.origin();
	let pam = server.pam().map_err(io::Error::other)?;
	let (socket, child) = login_helper(&user, &from, &identity, pam).await?;
	let stream = stencil_os::unblock(stencil_thread::Qos::User, move || {
		let stream = login::connect_owned(&socket, uid)?;
		stream.set_nonblocking(true)?;
		Ok::<_, io::Error>(stream)
	})
	.await??;
	Ok(Attached { daemon: UnixStream::from_std(stream)?, login: Some(child) })
}

/// Applies the system service's PAM account policy to an authenticated update.
#[cfg(unix)]
pub(super) async fn check_update_account(
	server: &Server,
	authed: &Authed,
	peer: &PeerAddr,
) -> io::Result<()> {
	let pam = server.pam().map_err(io::Error::other)?;
	let mut command = login_command(&authed.account.name, &peer.origin(), pam)?;
	// A PAM module may block. The handshake bounds the wait and dropping
	// the command's future kills the helper, leaving the event loop free.
	let output = command
		.arg("--account-only")
		.stdin(Stdio::null())
		.kill_on_drop(true)
		.output()
		.await?;
	if output.status.success() {
		return Ok(());
	}
	let reply = String::from_utf8_lossy(&output.stdout);
	let why = reply.trim_end().strip_prefix("error ");
	Err(io::Error::other(
		why.map_or_else(|| format!("login helper exited with {}", output.status), str::to_owned),
	))
}

/// Builds the helper command shared by account checks and full logins.
#[cfg(unix)]
fn login_command(user: &str, from: &str, pam: Pam) -> io::Result<Command> {
	let pam = match pam {
		Pam::Required => "required",
		Pam::Optional => "optional",
	};
	let mut command = Command::new(std::env::current_exe()?);
	command
		.args(["remote", "login", "--user", user, "--from", from, "--pam", pam])
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit());
	Ok(command)
}

/// Starts `tern remote login` for `user` and waits for its `ready SOCKET`.
#[cfg(unix)]
#[tracing::instrument(level = "debug", skip_all, name = "remote_login_helper")]
async fn login_helper(
	user: &str,
	from: &str,
	identity: &str,
	pam: Pam,
) -> io::Result<(PathBuf, Child)> {
	let mut command = login_command(user, from, pam)?;
	command.args(["--identity", identity]).stdin(Stdio::piped());
	// SAFETY: `restore` is async-signal-safe. The helper finds (and gives
	// the user's daemon) the service's open-file limit, not the one this
	// process raised to.
	unsafe { command.pre_exec(stencil_os::open_files::restore) };
	let child = command.spawn()?;
	tracing::debug!(program = "tern", pid = child.id(), "login helper spawned");
	ready(child, LOGIN).await
}

/// The socket the login helper `child` says is `ready` within `within`, and
/// the helper. One that fails or runs late is told to end, and killed when
/// it does not ([`LEAVE`]).
///
/// # Errors
/// Why the login failed, or [`io::ErrorKind::TimedOut`].
#[cfg(unix)]
pub(super) async fn ready(mut child: Child, within: Duration) -> io::Result<(PathBuf, Child)> {
	use tokio::io::{AsyncBufReadExt as _, BufReader};

	let mut line = String::new();
	let said = match child.stdout.take() {
		Some(stdout) => {
			let mut stdout = BufReader::new(stdout);
			tokio::time::timeout(within, stdout.read_line(&mut line))
				.await
				.unwrap_or_else(|_| {
					Err(io::Error::new(
						io::ErrorKind::TimedOut,
						"login: the login helper did not answer in time",
					))
				})
		},
		None => Ok(0),
	};
	let error = match (said, line.trim_end().split_once(' ')) {
		(Ok(_), Some(("ready", socket))) => return Ok((PathBuf::from(socket), child)),
		(Ok(_), other) => {
			let why = other.map_or("the login helper said nothing", |(_, why)| why);
			io::Error::other(format!("login: {why}"))
		},
		(Err(error), _) => error,
	};
	// The client hears why without waiting for the login to close.
	tokio::spawn(async move {
		let pid = child.id();
		drop(child.stdin.take());
		if let Err(error) = stencil_os::process::reap(child, LEAVE).await {
			tracing::warn!(pid, error = %error, "cannot reap login helper");
		}
	});
	Err(error)
}
