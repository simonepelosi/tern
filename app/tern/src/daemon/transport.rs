//! The daemon's local transport (see the [module docs](super)): a Unix
//! domain socket on Unix, a named pipe on Windows. Synchronous clients —
//! windows, scripts, `tern whoami` — use [`connect`] and
//! [`Stream`], which has `UnixStream`'s
//! calls on both (`try_clone`, `set_read_timeout`,
//! `set_write_timeout`, `shutdown`, `Read`, `Write`), and the daemon
//! listens through [`bind`].
//!
//! Only the daemon's own user reaches it. On Unix the socket is `0600` in a
//! directory created `0700` (or a root-owned sticky one like `/tmp`), each
//! connection's peer uid is checked as it is accepted (root passes: the
//! network service's proxy), and a lock file beside the socket makes one
//! daemon per socket. On Windows the pipe (`\\.\pipe\tern-<user>`) has a
//! protected DACL granting the user's SID alone and refuses remote
//! clients; its first instance is the lock (another daemon's makes
//! creating one fail), and a client checks that the pipe's server runs as
//! its own user before it says anything, since anyone could have created
//! the name first.

#[cfg(unix)]
use std::{
	fs::File,
	os::{
		fd::{AsRawFd, FromRawFd, RawFd},
		unix::{
			fs::{MetadataExt as _, PermissionsExt as _},
			net::UnixListener,
		},
	},
	path::PathBuf,
};
use std::{io, path::Path, sync::Arc};

use tokio::sync::Notify;

#[cfg(windows)]
mod pipe;
#[cfg(windows)]
pub(in crate::daemon) mod sid;

/// A connection to the daemon.
#[cfg(unix)]
pub(in crate::daemon) use std::os::unix::net::UnixStream as Stream;

/// A connection to the daemon.
#[cfg(windows)]
pub(in crate::daemon) use pipe::Pipe as Stream;

/// Connects to the daemon on `socket`.
///
/// # Errors
/// When nothing listens there (`NotFound` or `ConnectionRefused`), or, on
/// Windows, when the pipe's server is another user's process.
pub(in crate::daemon) fn connect(socket: &Path) -> io::Result<Stream> {
	#[cfg(unix)]
	{
		let stream = Stream::connect(socket)?;
		widen(&stream);
		Ok(stream)
	}
	#[cfg(windows)]
	{
		pipe::Pipe::connect_own(socket)
	}
}

/// A client connection registered with the shared IO runtime.
#[cfg(all(unix, desktop))]
pub(in crate::daemon) type AsyncClientStream = tokio::net::UnixStream;

/// A client connection registered with the shared IO runtime.
#[cfg(windows)]
pub(in crate::daemon) type AsyncClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Registers an unshared synchronous client connection on the IO runtime.
///
/// # Errors
/// When the connection cannot become nonblocking or be registered.
#[cfg(desktop)]
pub(in crate::daemon) fn into_async(stream: Stream) -> io::Result<AsyncClientStream> {
	let _guard = stencil_os::io(stencil_thread::Qos::User).enter();
	#[cfg(unix)]
	{
		stream.set_nonblocking(true)?;
		tokio::net::UnixStream::from_std(stream)
	}
	#[cfg(windows)]
	{
		stream.into_async()
	}
}

/// The daemon's hold on its socket: dropping it gives the socket up (on
/// Unix the socket file goes, unless it is no longer this daemon's, then
/// the lock; on Windows the listener stops and closes its waiting
/// instance).
pub(in crate::daemon) struct Claim {
	/// The socket held; `None` for a daemon reached only inside this process
	/// ([`Claim::private`]).
	#[cfg(unix)]
	bound: Option<Bound>,
	/// Stops the accept task when the claim is given up.
	stop:  Arc<Notify>,
}

/// A socket file a daemon listens on.
#[cfg(unix)]
struct Bound {
	/// The socket file.
	socket: PathBuf,
	/// The socket file's device and inode, as bound.
	file:   (u64, u64),
	/// The lock file, locked.
	lock:   File,
}

impl Claim {
	/// The claim of a daemon that listens on no socket: it is handed its
	/// connections, so nothing can take it from the daemon.
	#[cfg(unix)]
	pub(in crate::daemon) fn private() -> Self {
		Self { bound: None, stop: Arc::default() }
	}

	/// Whether windows can still reach this daemon: on Unix, false once its
	/// socket file was removed (its temporary directory cleaned up, say) or
	/// replaced, so a daemon nothing can reach any more ends instead of
	/// running its programs forever.
	#[cfg_attr(
		windows,
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "a pipe cannot be removed from under its listener; only Unix checks"
		)
	)]
	pub(in crate::daemon) fn held(&self) -> bool {
		#[cfg(unix)]
		{
			self.bound.as_ref().is_none_or(|bound| {
				std::fs::symlink_metadata(&bound.socket).is_ok_and(|m| (m.dev(), m.ino()) == bound.file)
			})
		}
		#[cfg(windows)]
		{
			true
		}
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		self.stop.notify_one();
		#[cfg(unix)]
		if let Some(bound) = &self.bound
			&& self.held()
		{
			let _ = std::fs::remove_file(&bound.socket);
		}
	}
}

/// A bound local listener, ready to register with the shared IO runtime.
pub(in crate::daemon) struct Listener {
	/// The socket.
	#[cfg(unix)]
	socket: UnixListener,
	/// The daemon's user.
	#[cfg(unix)]
	me:     libc::uid_t,
	/// The pipe's server side.
	#[cfg(windows)]
	pipe:   pipe::Server,
	/// Signaled when the claim is given up.
	stop:   Arc<Notify>,
}

impl Listener {
	/// Registers this listener with the shared user-priority IO runtime.
	///
	/// # Errors
	/// When the socket cannot become nonblocking or be registered.
	#[cfg_attr(
		windows,
		expect(
			clippy::unnecessary_wraps,
			reason = "same signature as the Unix variant, which can fail"
		)
	)]
	pub(in crate::daemon) fn into_async(self) -> io::Result<AsyncListener> {
		#[cfg(unix)]
		{
			self.socket.set_nonblocking(true)?;
			let _guard = stencil_os::io(stencil_thread::Qos::User).enter();
			Ok(AsyncListener {
				socket: tokio::net::UnixListener::from_std(self.socket)?,
				me:     self.me,
				stop:   self.stop,
			})
		}
		#[cfg(windows)]
		{
			Ok(AsyncListener { pipe: self.pipe, stop: self.stop })
		}
	}
}

/// An accepted connection driven by the shared IO runtime.
#[cfg(unix)]
pub(in crate::daemon) type AsyncStream = tokio::net::UnixStream;

/// An accepted connection driven by the shared IO runtime.
#[cfg(windows)]
pub(in crate::daemon) type AsyncStream = tokio::net::windows::named_pipe::NamedPipeServer;

/// The daemon's user's connections, accepted without blocking the IO driver.
pub(in crate::daemon) struct AsyncListener {
	/// The listening socket.
	#[cfg(unix)]
	socket: tokio::net::UnixListener,
	/// The daemon's user.
	#[cfg(unix)]
	me:     libc::uid_t,
	/// The pipe's server side.
	#[cfg(windows)]
	pipe:   pipe::Server,
	/// Signaled when the claim is given up.
	stop:   Arc<Notify>,
}

impl AsyncListener {
	/// Accepts an admitted connection; `None` once the claim is given up.
	///
	/// # Errors
	/// When accepting or creating the next pipe instance fails.
	#[cfg_attr(
		unix,
		expect(
			clippy::needless_pass_by_ref_mut,
			reason = "same signature as the Windows variant, which takes the next pipe instance"
		)
	)]
	pub(in crate::daemon) async fn accept(&mut self) -> io::Result<Option<AsyncStream>> {
		tokio::select! {
			biased;
			() = self.stop.notified() => Ok(None),
			stream = async {
				#[cfg(unix)]
				loop {
					let (stream, _) = self.socket.accept().await?;
					// Another user's connection is closed unheard.
					if stencil_os::user::peer_uid(&stream).is_ok_and(|peer| admits(peer, self.me)) {
						widen(&stream);
						break Ok(stream);
					}
				}
				#[cfg(windows)]
				{
					self.pipe.accept().await
				}
			} => stream.map(Some),
		}
	}
}

/// The socket buffer each way of a connection. A pane's output reaches
/// its windows in frames of up to about a MiB, and a local socket's
/// default 8 KiB (`net.local.stream.sendspace`) would pass each in over a
/// hundred round trips between the daemon's writer and the window's
/// reader, each a sleep and a wakeup on both sides. The kernel takes
/// memory for what is in flight only.
#[cfg(unix)]
const SOCKET_BUFFER: libc::c_int = 4 << 20;

/// Gives `stream` [`SOCKET_BUFFER`] both ways; a socket that keeps a
/// smaller buffer still works, in smaller steps.
#[cfg(unix)]
fn widen(stream: &impl AsRawFd) {
	let size = SOCKET_BUFFER;
	let len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(4);
	for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
		// SAFETY: `stream` is an open socket and `size` a c_int of `len`
		// bytes that outlives the call.
		let set = unsafe {
			libc::setsockopt(
				stream.as_raw_fd(),
				libc::SOL_SOCKET,
				option,
				(&raw const size).cast(),
				len,
			)
		};
		if set != 0 {
			tracing::debug!(error = %io::Error::last_os_error(), option, "cannot widen a daemon socket");
		}
	}
}

/// Claims `socket` and listens on it; `None` when another daemon holds it.
///
/// # Errors
/// When its directory is not private ([`prepare_dir`]), or the lock or the
/// socket cannot be set up.
#[cfg(unix)]
pub(in crate::daemon) fn bind(socket: &Path) -> io::Result<Option<(Claim, Listener)>> {
	let _span = tracing::debug_span!("daemon_bind", path = %socket.display()).entered();
	if let Some(dir) = socket.parent().filter(|d| !d.is_empty()) {
		prepare_dir(dir)?;
	}
	let lock = File::create(lock_path(socket))?;
	match lock.try_lock() {
		Ok(()) => {},
		Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
		Err(std::fs::TryLockError::Error(error)) => return Err(error),
	}
	// Holding the lock, any socket file left is a dead daemon's.
	let _ = std::fs::remove_file(socket);
	let listener = UnixListener::bind(socket)?;
	let bound = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
		.and_then(|()| std::fs::symlink_metadata(socket));
	let file = match bound {
		Ok(meta) => (meta.dev(), meta.ino()),
		Err(error) => {
			let _ = std::fs::remove_file(socket);
			return Err(error);
		},
	};
	let stop = Arc::new(Notify::new());
	let bound = Bound { socket: socket.to_path_buf(), file, lock };
	let claim = Claim { bound: Some(bound), stop: Arc::clone(&stop) };
	let me = stencil_os::user::uid();
	Ok(Some((claim, Listener { socket: listener, me, stop })))
}

/// Claims the pipe `socket` names and listens on it; `None` when another
/// daemon serves it.
///
/// # Errors
/// When the user's SID, the pipe's DACL or its first instance cannot be
/// made.
#[cfg(windows)]
pub(in crate::daemon) fn bind(socket: &Path) -> io::Result<Option<(Claim, Listener)>> {
	let _span = tracing::debug_span!("daemon_bind", path = %socket.display()).entered();
	Ok(pipe::Server::bind(socket)?.map(|pipe| {
		let stop = Arc::new(Notify::new());
		(Claim { stop: Arc::clone(&stop) }, Listener { pipe, stop })
	}))
}

/// The descriptors behind `claim` and `listener` (the lock file, the
/// listening socket), for a daemon handing them to the image it `exec`s
/// ([`adopt`]); `None` for a claim on no socket.
#[cfg(unix)]
pub(in crate::daemon) fn descriptors(claim: &Claim, listener: &Listener) -> Option<(RawFd, RawFd)> {
	let bound = claim.bound.as_ref()?;
	Some((bound.lock.as_raw_fd(), listener.socket.as_raw_fd()))
}

/// Claims `socket` again from the lock file `lock` and listening socket
/// `listener` an image of this daemon before the `exec` that started this
/// one held ([`descriptors`]); they close on `exec` again.
///
/// # Errors
/// When either is not an open descriptor, or `listener` does not listen on
/// `socket`.
#[cfg(unix)]
pub(in crate::daemon) fn adopt(
	socket: &Path,
	lock: RawFd,
	listener: RawFd,
) -> io::Result<(Claim, Listener)> {
	for fd in [lock, listener] {
		// SAFETY: F_SETFD only sets the close-on-exec flag of `fd`; an fd
		// that is not open fails with EBADF.
		if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
			return Err(io::Error::last_os_error());
		}
	}
	// SAFETY: both are open (checked above) and nothing else in this image
	// owns them: the image before `exec` handed them over, by number.
	let (lock, listener) = unsafe { (File::from_raw_fd(lock), UnixListener::from_raw_fd(listener)) };
	if listener.local_addr()?.as_pathname() != Some(socket) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!("daemon.transport.handed_socket_listens_elsewhere",).into_owned(),
		));
	}
	let meta = std::fs::symlink_metadata(socket)?;
	let stop = Arc::new(Notify::new());
	let bound = Bound { socket: socket.to_path_buf(), file: (meta.dev(), meta.ino()), lock };
	let claim = Claim { bound: Some(bound), stop: Arc::clone(&stop) };
	let me = stencil_os::user::uid();
	Ok((claim, Listener { socket: listener, me, stop }))
}

/// Whether no daemon holds `socket` any more: a daemon keeps its lock until
/// it has saved its state and let go of the socket, past the moment its
/// socket stops answering.
#[cfg(unix)]
pub(in crate::daemon) fn released(socket: &Path) -> bool {
	// No lock file: no daemon ever claimed the socket.
	let Ok(lock) = File::open(lock_path(socket)) else {
		return true;
	};
	!matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Whether no daemon holds `socket` any more: the pipe's first instance is
/// the lock, so a pipe that stopped answering is free.
#[cfg(windows)]
pub(in crate::daemon) const fn released(_socket: &Path) -> bool {
	true
}

/// The lock file guarding `socket`.
#[cfg(unix)]
pub(in crate::daemon) fn lock_path(socket: &Path) -> PathBuf {
	let mut name = socket.as_os_str().to_owned();
	name.push(".lock");
	PathBuf::from(name)
}

/// Makes `dir` ready for the socket: created `0700` when missing; when it
/// exists, this user's and writable by nobody else (a group whose one
/// member is the user, which `umask 002` gives every folder, counts as
/// nobody: [`own_group_only`]), or a root-owned sticky directory like
/// `/tmp` (where nobody can replace another's socket).
///
/// # Errors
/// When it cannot be created or is not safe.
#[cfg(unix)]
pub(in crate::daemon) fn prepare_dir(dir: &Path) -> io::Result<()> {
	stencil_os::fs::private_dirs().recursive(true).create(dir)?;
	let meta = std::fs::metadata(dir)?;
	let me = stencil_os::user::uid();
	// `S_ISVTX`, which libc types `u16` on macOS and `u32` on Linux.
	let sticky = meta.mode() & 0o1000 != 0;
	if (meta.uid() == me && meta.mode() & 0o022 == 0)
		|| (meta.uid() == 0 && sticky)
		|| own_group_only(&meta, me)
	{
		return Ok(());
	}
	Err(io::Error::new(
		io::ErrorKind::PermissionDenied,
		format!(
			"{}: owned by uid {} with mode {:o}; the socket needs a private directory",
			dir.display(),
			meta.uid(),
			meta.mode() & 0o7777
		),
	))
}

/// Whether `meta` is `me`'s and writable, besides by `me`, only by a group
/// whose one member `me` is: the private group `useradd` makes for every
/// account, which `umask 002` setups hand down to every folder (sshd's
/// `StrictModes` allows it on Debian too, [`strict`]).
///
/// [`strict`]: stencil_os::strict
#[cfg(unix)]
#[cfg_attr(
	not(hosts),
	expect(clippy::missing_const_for_fn, reason = "the `hosts` body reads file metadata")
)]
fn own_group_only(meta: &std::fs::Metadata, me: libc::uid_t) -> bool {
	#[cfg(hosts)]
	{
		meta.uid() == me && stencil_os::strict::foreign_writers(meta, me).is_none()
	}
	#[cfg(not(hosts))]
	{
		let _ = (meta, me);
		false
	}
}

/// Whether a connection from `peer` may talk to a daemon run by `me`: the
/// same user, or root (the network service's proxy).
#[cfg(unix)]
const fn admits(peer: libc::uid_t, me: libc::uid_t) -> bool {
	peer == me || peer == 0
}

/// The process at the other end of `stream`: on the client side, the
/// daemon (to stop it when it is another build's,
/// [`super::client::Client::replace`]).
///
/// # Errors
/// When the system call fails, or the platform does not say.
#[cfg(unix)]
pub(in crate::daemon) fn peer_pid(stream: &impl AsRawFd) -> io::Result<u32> {
	#[cfg(any(target_os = "linux", target_os = "android"))]
	{
		u32::try_from(peer_cred(stream)?.pid).map_err(io::Error::other)
	}
	#[cfg(target_vendor = "apple")]
	{
		let mut pid: libc::pid_t = 0;
		let mut len =
			libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>()).map_err(io::Error::other)?;
		// SAFETY: a valid socket and out-buffer of `len` bytes.
		let rc = unsafe {
			libc::getsockopt(
				stream.as_raw_fd(),
				libc::SOL_LOCAL,
				libc::LOCAL_PEERPID,
				(&raw mut pid).cast(),
				&raw mut len,
			)
		};
		if rc != 0 {
			return Err(io::Error::last_os_error());
		}
		u32::try_from(pid).map_err(io::Error::other)
	}
	#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
	{
		let _ = stream;
		Err(io::Error::from(io::ErrorKind::Unsupported))
	}
}

/// The process serving the pipe `stream` is connected to: the daemon (to
/// stop it when it is another build's,
/// [`super::client::Client::replace`]).
///
/// # Errors
/// When the connection is closed or the system call fails.
#[cfg(windows)]
pub(in crate::daemon) fn peer_pid(stream: &Stream) -> io::Result<u32> {
	stream.server_pid()
}

/// The process at the other end of accepted connection `stream`: on the
/// daemon's side, the window (a restart ends one that hangs).
///
/// # Errors
/// When the system call fails, or the platform does not say.
#[cfg(unix)]
pub(in crate::daemon) fn client_pid(stream: &AsyncStream) -> io::Result<u32> {
	peer_pid(stream)
}

/// The process at the other end of accepted connection `stream`: on the
/// daemon's side, the window (a restart ends one that hangs).
///
/// # Errors
/// When the system call fails.
#[cfg(windows)]
pub(in crate::daemon) fn client_pid(stream: &AsyncStream) -> io::Result<u32> {
	use std::os::windows::io::AsRawHandle as _;

	use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

	let mut client = 0;
	// SAFETY: a live pipe handle and an out-parameter.
	if unsafe { GetNamedPipeClientProcessId(stream.as_raw_handle(), &raw mut client) } == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(client)
}

/// The credentials of the process at the other end of `stream`.
///
/// # Errors
/// When the system call fails.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_cred(stream: &impl AsRawFd) -> io::Result<libc::ucred> {
	// SAFETY: ucred is plain data; getsockopt fills at most `len` bytes.
	let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
	let mut len =
		libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()).map_err(io::Error::other)?;
	// SAFETY: a valid socket and out-buffer of `len` bytes.
	let rc = unsafe {
		libc::getsockopt(
			stream.as_raw_fd(),
			libc::SOL_SOCKET,
			libc::SO_PEERCRED,
			(&raw mut cred).cast(),
			&raw mut len,
		)
	};
	if rc != 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(cred)
}

#[cfg(all(test, unix))]
mod tests {
	use super::*;

	#[test]
	fn only_the_daemons_user_and_root_are_admitted() {
		assert!(admits(501, 501));
		assert!(admits(0, 501), "the network service's proxy");
		assert!(!admits(502, 501));
	}

	#[test]
	fn a_socket_directory_others_can_write_is_refused() {
		let tmp = tempfile::tempdir().expect("tmp");
		let open = tmp.path().join("open");
		std::fs::create_dir(&open).expect("mkdir");
		std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).expect("chmod");
		assert_eq!(prepare_dir(&open).expect_err("unsafe").kind(), io::ErrorKind::PermissionDenied);
		assert!(bind(&open.join("daemon.sock")).is_err());
	}

	#[test]
	fn a_second_claim_on_a_held_socket_yields_to_the_first() {
		let tmp = tempfile::tempdir().expect("tmp");
		let socket = tmp.path().join("d/daemon.sock");
		let (claim, _listener) = bind(&socket).expect("binds").expect("free");
		assert!(bind(&socket).expect("no error").is_none(), "another daemon holds it");
		drop(claim);
		assert!(!socket.exists(), "the socket goes with the claim");
		assert!(bind(&socket).expect("binds again").is_some());
	}

	#[test]
	fn a_stopping_daemon_is_not_released_until_its_claim_goes() {
		let tmp = tempfile::tempdir().expect("tmp");
		let socket = tmp.path().join("d/daemon.sock");
		let (claim, listener) = bind(&socket).expect("binds").expect("free");
		assert!(!released(&socket));
		// Saving its state, it no longer answers but still holds the lock.
		drop(listener);
		assert!(connect(&socket).is_err());
		assert!(!released(&socket));
		drop(claim);
		assert!(released(&socket));
		assert!(bind(&socket).expect("binds").is_some(), "asking kept no lock");
	}

	#[test]
	fn a_claim_whose_socket_was_replaced_is_lost_and_leaves_the_new_one() {
		let tmp = tempfile::tempdir().expect("tmp");
		let socket = tmp.path().join("d/daemon.sock");
		let (claim, _listener) = bind(&socket).expect("binds").expect("free");
		assert!(claim.held());
		std::fs::remove_file(&socket).expect("rm");
		assert!(!claim.held(), "a removed socket is lost");
		let _other = UnixListener::bind(&socket).expect("another binds");
		assert!(!claim.held(), "a replaced socket is lost");
		drop(claim);
		assert!(socket.exists(), "the new socket is not removed");
	}
}
