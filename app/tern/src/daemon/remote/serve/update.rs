//! Updates over the link: the service takes the build its client resolved
//! (the system service: only the newest build, fetched itself), installs it
//! over its installation and starts again as it.

#[cfg(windows)]
use std::process::Stdio;
use std::{
	io,
	path::{Path, PathBuf},
	process::ExitCode,
	sync::atomic::{AtomicBool, Ordering},
	time::Duration,
};

use noq::{RecvStream, SendStream};
use parking_lot::Mutex;
use stencil_net::{Conn, frame::read_frame, gate::PeerAddr};
use stencil_trace::errln;
use tokio::sync::{Notify, mpsc};

use super::{Server, log};
use crate::{
	daemon::{
		identity::{Identity, sanitize},
		remote::{
			proto::{self, Build, ClientMsg, Codec, ServerMsg},
			update,
		},
	},
	update::Install,
};

/// How long a connection that asked to update may take to say which
/// build, once accepted.
const UPDATE_WAIT: Duration = Duration::from_secs(30);

/// How long the service waits, after saying an update is installed, for
/// the client to hang up before it starts again (closing first would drop
/// the news).
const UPDATE_GOODBYE: Duration = Duration::from_secs(3);

/// How the service takes an update over the link, over its installation.
#[derive(Clone)]
pub(super) enum Takes {
	/// The build its client resolved ([`ClientMsg::Update`]): a user's own
	/// service.
	Build(Install),
	/// Only the newest build it fetches itself when its client asks
	/// ([`ClientMsg::Fetch`]): the system service, which installs as root no
	/// build a client names.
	Newest(Install),
}

/// An update over the link its client asked for, as the service takes it.
pub(super) enum Wanted {
	/// Install this build ([`update::over_link`]).
	Build(Build),
	/// Install the newest build the build service names
	/// ([`update::fetched`]).
	Newest,
}

impl Takes {
	/// The installation an update replaces.
	const fn install(&self) -> &Install {
		match self {
			Self::Build(install) | Self::Newest(install) => install,
		}
	}

	/// What to install for `asked`, an update's [`ClientMsg::Update`] or
	/// [`ClientMsg::Fetch`]; why not, when the service takes no such update.
	pub(super) fn wanted(&self, asked: ClientMsg) -> Result<Wanted, &'static str> {
		match (self, asked) {
			(Self::Build(_), ClientMsg::Update(build)) => Ok(Wanted::Build(build)),
			(Self::Newest(_), ClientMsg::Fetch) => Ok(Wanted::Newest),
			(Self::Newest(_), _) => {
				Err("This is the system service: it installs only the newest build it fetches itself.")
			},
			(Self::Build(_), _) => Err("This service installs the build its client resolved."),
		}
	}
}

/// An update over the link under way, and the service's start as the build
/// it installed.
#[derive(Default)]
pub(super) struct Restart {
	/// An update is under way: another is refused meanwhile.
	busy:              AtomicBool,
	/// The executable to start in this one's stead, once an update
	/// installed it.
	pub(super) exe:    Mutex<Option<PathBuf>>,
	/// Told once `exe` is set.
	pub(super) now:    Notify,
	/// Told when an update ended without installing anything.
	pub(super) failed: Notify,
}

impl Restart {
	/// Whether an update is under way.
	pub(super) fn busy(&self) -> bool {
		self.busy.load(Ordering::Acquire)
	}

	/// Has the service close every connection and start `exe` in its stead.
	fn request(&self, exe: PathBuf) {
		*self.exe.lock() = Some(exe);
		self.now.notify_one();
	}
}

/// Starts `exe` (the build an update over the link installed, or this one
/// after its relay setting changed) in this process's place with the
/// arguments this one started with, saying `why`: the service again, under
/// whatever runs it (systemd, launchd, or nothing), the
/// process id kept. The runtime and with it every socket are gone by then
/// (descriptors close on `exec` all the same).
#[cfg(unix)]
pub(super) fn start_again(exe: &Path, why: &str) -> ExitCode {
	use std::os::unix::process::CommandExt as _;
	tracing::info!(path = %exe.display(), "remote server starting again");
	errln!("{why}");
	let mut command = std::process::Command::new(exe);
	command.args(std::env::args_os().skip(1));
	// SAFETY: `restore` is async-signal-safe. The new build finds (and
	// passes on) the service's open-file limit, not the one this process
	// raised to; should the exec fail, this process exits anyway.
	unsafe { command.pre_exec(stencil_os::open_files::restore) };
	let error = command.exec();
	tracing::error!(error = %error, "cannot start the updated build");
	errln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_serve_update.serve_start_updated_build",
			error = stencil_i18n::Arg::display(&error),
		)
	);
	ExitCode::FAILURE
}

/// Starts `exe` (the build an update over the link installed, or this one
/// after its relay setting changed) with the arguments this process started
/// with, saying `why`: the service again,
/// detached (Windows has no `exec`, nor a service manager to start it). This
/// process gave up its port, sockets and control pipe first, and exits
/// once it started. The new one logs to Tern's log as this one does; it
/// writes to no console.
#[cfg(windows)]
pub(super) fn start_again(exe: &Path, why: &str) -> ExitCode {
	tracing::info!(path = %exe.display(), "remote server starting again");
	errln!("{why}");
	let mut command = std::process::Command::new(exe);
	command
		.args(std::env::args_os().skip(1))
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	match stencil_os::process::spawn_detached(&mut command) {
		Ok(child) => {
			tracing::info!(program = "tern", pid = child.id(), "remote server started again");
			ExitCode::SUCCESS
		},
		Err(error) => {
			tracing::error!(error = %error, "cannot start the updated build");
			errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_serve_update.serve_start_updated_build",
					error = stencil_i18n::Arg::display(&error),
				)
			);
			ExitCode::FAILURE
		},
	}
}

/// Serves `conn`, whose hello asked to update the service, to its end
/// ([`update_service`]): once the update is installed, gives the client a
/// moment to hang up and has the service start again as the new build.
pub(super) async fn serve_update(
	server: &Server,
	conn: &Conn,
	peer: &PeerAddr,
	identity: Identity,
	mut send: SendStream,
	mut recv: RecvStream,
) {
	let outcome = update_service(server, peer, identity, &mut send, &mut recv).await;
	match outcome {
		Ok(Some(exe)) => {
			// The client hangs up once it has the news.
			let _ = tokio::time::timeout(UPDATE_GOODBYE, read_frame(&mut recv, proto::MAX_AUTH_FRAME))
				.await;
			conn.close(0, b"bye");
			server.updates.restart.request(exe);
		},
		Ok(None) => {
			// Closing the connection drops unsent replies. Give the client time
			// to receive the refusal (or the result of an unsuccessful update).
			let _ = send.finish();
			let _ = tokio::time::timeout(UPDATE_GOODBYE, send.stopped()).await;
			conn.close(0, b"bye");
		},
		Err(error) => {
			log(peer, &format!("left the update: {error}"));
			conn.close(0, b"bye");
		},
	}
}

/// Serves a connection whose hello asked to update the service: accepts
/// it, saying what the service is (the client may leave there), takes the
/// update it asks for as the service takes one ([`Takes`]: the build it
/// sends, or for the system service the newest one it fetches itself) and
/// installs it, sending the download's progress and the
/// outcome. `Some` executable to start in this one's stead once installed.
///
/// # Errors
/// The stream failed, the client sent something else, or sent nothing in
/// time.
async fn update_service(
	server: &Server,
	peer: &PeerAddr,
	identity: Identity,
	send: &mut SendStream,
	recv: &mut RecvStream,
) -> io::Result<Option<PathBuf>> {
	let accepted =
		ServerMsg::Accepted { identity, compress: Codec::None, service: Some(server.service(false)) };
	proto::write_msg(send, &accepted).await?;
	let asked = match tokio::time::timeout(UPDATE_WAIT, proto::read_client(recv)).await {
		Ok(Ok(asked @ (ClientMsg::Update(_) | ClientMsg::Fetch))) => asked,
		Ok(Ok(_)) => {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				stencil_i18n::tr!("daemon.remote_serve_update.sent_something_but_update",).into_owned(),
			));
		},
		// It only asked what the service is, and hung up.
		Ok(Err(_)) => return Ok(None),
		Err(_) => {
			return Err(io::Error::new(
				io::ErrorKind::TimedOut,
				stencil_i18n::tr!("daemon.remote_serve_update.no_update_time",).into_owned(),
			));
		},
	};
	let refuse = |why: &str| ServerMsg::Updated(Err(why.to_owned()));
	let Some(takes) = server.updates.takes.clone() else {
		let why = "This service can't update itself: a package manager installed it, or it isn't a \
		           packaged Tern in a folder it may write.";
		proto::write_msg(send, &refuse(why)).await?;
		return Ok(None);
	};
	let wanted = match takes.wanted(asked) {
		Ok(wanted) => wanted,
		Err(why) => {
			proto::write_msg(send, &refuse(why)).await?;
			return Ok(None);
		},
	};
	if server.updates.restart.busy.swap(true, Ordering::AcqRel) {
		proto::write_msg(send, &refuse("Another update of this host is under way.")).await?;
		return Ok(None);
	}
	log(peer, &match &wanted {
		Wanted::Build(build) => format!(
			"asked to update to Tern {} ({})",
			sanitize(&build.version),
			sanitize(crate::short_commit(&build.commit))
		),
		Wanted::Newest => String::from("asked to update to the newest build"),
	});
	let (tx, mut progress) = mpsc::unbounded_channel();
	let installing = takes.install().clone();
	let worker =
		stencil_os::unblock_long("tern-remote-update", stencil_thread::Qos::User, move || {
			let mut report = |downloaded, size| {
				let _ = tx.send((downloaded, size));
			};
			match wanted {
				Wanted::Build(build) => {
					update::over_link(build, &installing, crate::commit(), &mut report)
				},
				Wanted::Newest => update::fetched(&installing, &mut report),
			}
		});
	// The client gone meanwhile, the update goes on all the same.
	let mut listening = true;
	while let Some((downloaded, size)) = progress.recv().await {
		if listening {
			let news = ServerMsg::UpdateProgress { downloaded, size };
			listening = proto::write_msg(send, &news).await.is_ok();
		}
	}
	let outcome = worker.await.unwrap_or_else(|e| {
		Err(stencil_i18n::tr!(
			"daemon.remote_serve_update.update_stopped",
			e = stencil_i18n::Arg::display(&e),
		))
	});
	match &outcome {
		Ok(true) => log(peer, "update installed; starting again as the new build"),
		Ok(false) => log(peer, "update not needed: this is that build"),
		Err(error) => log(peer, &format!("update failed: {error}")),
	}
	let installed = outcome == Ok(true);
	if !installed {
		server.updates.restart.busy.store(false, Ordering::Release);
		server.updates.restart.failed.notify_one();
	}
	// Installed, the service starts again whether or not the news went out.
	if listening {
		let _ = proto::write_msg(send, &ServerMsg::Updated(outcome)).await;
	}
	Ok(installed.then(|| takes.install().exe().to_path_buf()))
}
