//! Handing the daemon on to a new process (Unix): a local window's
//! [`Request::Upgrade`](super::Request::Upgrade) with
//! [`Handover::Successor`](crate::daemon::wire::Handover::Successor) (on
//! macOS every upgrade, and `tern restart`'s: `Daemon::become_build`) has
//! the daemon start the newer build's daemon and pass it what an upgrade in
//! place keeps open across `exec` ([`super::handoff`]): its lock file, its
//! listening socket, every pane's controlling pseudoterminal and the
//! plugins' children's pipes, with the same [`Handoff`]. The programs keep
//! running and windows reconnect to the same socket, as after `exec`, but
//! the daemon is a new process: on macOS one that holds the new build's
//! code identity, which macOS privacy (TCC) holds against every program it
//! starts, and that runs as Tern's launch agent where the one before did
//! not. The programs it did not start are not its children: the system
//! tells it that one ended, not how (`stencil_term::Terminal::adopt`).
//!
//! # Reaping (macOS)
//!
//! macOS privacy answers for a program as the process responsible for it,
//! which it inherits from its parent: the daemon that started it
//! (`stencil_os::responsibility`). Once that process exits, the program and
//! what it starts answer for themselves and lose Tern's permissions (Local
//! Network, Full Disk Access), and nothing can give them back. So an old
//! daemon that started programs it handed on frees the handoff, terminal
//! screens and replay buffers, keeping the terminals themselves alive.
//! The bare reaper ([`Reaper`]) keeps only descriptors guarded by system
//! libraries ([`close_unguarded`]). It runs only the thread waiting for
//! those programs, serves nothing and writes nothing, and exits
//! once they all ended. It marks itself beside the socket ([`reaping`]):
//! where it was Tern's launch agent, launchd still takes it for the agent's
//! daemon, so a daemon starting meanwhile is spawned rather than asked of
//! launchd ([`crate::daemon::client::start_daemon`]), and a daemon told to
//! stop ends the reapers with it ([`end_reapers`]).
//!
//! # Rendezvous
//!
//! The old daemon listens on a socket beside the daemon's ([`rendezvous`])
//! and starts `tern daemon` of the new build ([`start`]). Every daemon
//! looks there before it claims the socket ([`receive`]); with nothing
//! there it starts as ever. The first connection from this user's process
//! running the build asked for ([`admits`]) gets, in turn:
//!
//! 1. [`HELLO`], then the count of descriptors (`u32`) and the handoff's length
//!    (`u64`), little-endian;
//! 2. the descriptors, at most [`MAX_FDS`] with each byte [`FDS`];
//! 3. the encoded [`Handoff`], each descriptor field naming one by its place
//!    among them ([`Handoff::descriptors_mut`]).
//!
//! The successor answers [`TAKEN`] once it holds all of it; the old daemon
//! stops its tray, answers [`GO`] and exits or becomes a reaper on macOS.
//! Neither path drops the terminals: that would hang up on the programs
//! whose pseudoterminals the successor holds open. The successor
//! waits for that connection to close (the old process is gone, or reaps
//! holding nothing) before it starts anything of its own. Until [`GO`]
//! either side failing leaves the old daemon serving as it was, and the
//! successor finds the socket taken and exits.

#[cfg(target_os = "macos")]
use std::ffi::{CString, OsStr};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt as _;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
	io::{self, Read as _, Write as _},
	os::{
		fd::{AsRawFd as _, BorrowedFd, IntoRawFd as _, OwnedFd, RawFd},
		unix::{
			fs::PermissionsExt as _,
			net::{UnixListener, UnixStream},
		},
	},
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use stencil_os::fd::MAX_FDS;

use super::{
	Daemon,
	handoff::{Packed, inherit_open_files},
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::daemon::transport;
use crate::daemon::{client::spawn_daemon, wire::Handoff};

/// What the old daemon says first: the rendezvous' version.
const HELLO: [u8; 4] = *b"TDS1";
/// The byte each batch of descriptors comes with.
const FDS: u8 = b'd';
/// The successor holds everything passed.
const TAKEN: u8 = b't';
/// The old daemon is gone, or about to be: the successor serves.
const GO: u8 = b'g';
/// How long the successor gets to connect once started: launchd may hold
/// a spawn back a second, and a new build's first start is verified.
const ARRIVE: Duration = Duration::from_secs(10);
/// How long either side waits for the other at each step of the exchange.
const STEP: Duration = Duration::from_secs(10);
/// How long the successor waits for the old daemon to be gone after
/// [`GO`].
const GONE: Duration = Duration::from_secs(2);
/// The most descriptors a handoff may pass: a pane's master each, a pipe
/// pair per plugin child, the socket and its lock.
const MOST_FDS: u32 = 1 << 16;

impl Daemon {
	/// Hands every program to a new daemon process of the build at `exe`
	/// ([module docs](self)) and exits, on macOS once the programs it
	/// started ended ([`Reaper`]). Returns only when that failed, with why,
	/// everything as it was.
	pub(super) fn hand_on(&mut self, exe: &str) -> String {
		let Some((lock, listener)) = self.life.held else {
			return String::from("this daemon runs inside another program");
		};
		let path = rendezvous(&self.socket);
		let waiting = match listen(&path) {
			Ok(waiting) => waiting,
			Err(error) => return format!("cannot wait for the next daemon: {error}"),
		};
		let mut packed = match self.pack(lock, listener) {
			Ok(packed) => packed,
			Err(error) => {
				let _ = std::fs::remove_file(&path);
				return error;
			},
		};
		let exe = Path::new(exe);
		let passed = start(exe, &self.socket)
			.map_err(|error| {
				stencil_i18n::tr!(
					"daemon.server_successor.start",
					exe = stencil_i18n::Arg::display(&exe.display()),
					error = stencil_i18n::Arg::display(&error),
				)
			})
			.and_then(|()| arrive(&waiting, &path, exe))
			.and_then(|stream| {
				offer(&stream, &mut packed)
					.map(|()| stream)
					.map_err(|error| {
						stencil_i18n::tr!(
							"daemon.server_successor.next_did_take",
							error = stencil_i18n::Arg::display(&error),
						)
					})
			});
		let error = match passed {
			Ok(stream) => {
				tracing::info!(
					exe = %exe.display(),
					count = packed.handoff.panes.len(),
					children = packed.handoff.children.len(),
					"daemon handed on"
				);
				// The successor starts its own build's.
				self.tray.stop();
				#[cfg(target_os = "macos")]
				let reaper = Reaper::new(&self.socket, exe, &packed.handoff);
				stencil_trace::flush();
				match (&stream).write_all(&[GO]) {
					Ok(()) => {
						// Only after GO can the reaper discard the rollback state.
						#[cfg(target_os = "macos")]
						if let Some(reaper) = reaper {
							drop(packed.handoff);
							self.remote_sleep.release();
							self.release_reaper_memory();
							reaper.run();
						}
						// Exit without running destructors: dropping a terminal would
						// hang up on the program just handed on.
						std::process::exit(0)
					},
					Err(error) => format!("the next daemon left: {error}"),
				}
			},
			Err(error) => error,
		};
		let _ = std::fs::remove_file(&path);
		self.unpack(packed.children);
		error
	}

	/// Keep the terminals themselves: dropping a local one hangs up on
	/// its program. The reaper never needs the screens or replay buffers.
	#[cfg(target_os = "macos")]
	fn release_reaper_memory(&mut self) {
		for pane in self.panes.values_mut() {
			pane.term.discard_screen();
			pane.sent = super::Replay::default();
		}
		self.closed.clear();
		self.saves.awaiting.clear();
		self.windows.layouts.clear();
		// Collect before suspending threads that may hold allocator locks.
		// SAFETY: mi_collect has no preconditions. It collects this thread's
		// heap and the allocator's arenas.
		unsafe { libmimalloc_sys::mi_collect(true) };
	}
}

/// What an old daemon that handed on programs it started keeps to reap
/// them ([module docs](self#reaping-macos)): their pids, and its mark.
#[cfg(target_os = "macos")]
struct Reaper {
	/// The programs it started that still run.
	programs:        Vec<libc::pid_t>,
	/// Its mark beside the socket ([`mark`]), removed as it exits.
	mark_path:       PathBuf,
	/// Null-terminated [`Self::mark_path`] for async-signal-safe `unlink`.
	mark:            CString,
	/// Optional sibling mark advertising `SIGUSR1` daemon spawn support.
	spawn_mark_path: Option<PathBuf>,
	/// Null-terminated [`Self::spawn_mark_path`] for async-signal-safe `unlink`.
	spawn_mark:      Option<CString>,
	/// Pre-allocated `posix_spawn` specification for a replacement daemon.
	spawner:         Option<stencil_os::responsibility::Detached>,
	/// Previous `SIGUSR1` action, restored if `hand_on` fails before `run`.
	prev_sigusr1:    Option<libc::sigaction>,
}

/// Set by [`handle_spawn_signal`] when a window or successor asks the active
/// [`Reaper`] to spawn a replacement daemon via `SIGUSR1`.
#[cfg(target_os = "macos")]
static SPAWN_DAEMON: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe `SIGUSR1` handler waking [`Reaper::run`] from `waitpid`.
#[cfg(target_os = "macos")]
extern "C" fn handle_spawn_signal(_: libc::c_int) {
	SPAWN_DAEMON.store(true, Ordering::Release);
}

#[cfg(target_os = "macos")]
impl Reaper {
	/// The reaper for `handoff`'s panes and plugin children this process
	/// started that still run, marked beside `socket`; `None` (nothing to
	/// stay for) when it started none, or cannot mark itself.
	fn new(socket: &Path, exe: &Path, handoff: &Handoff) -> Option<Self> {
		let me = std::process::id();
		let programs: Vec<libc::pid_t> = handoff
			.panes
			.iter()
			.map(|pane| pane.pid)
			.chain(handoff.children.iter().map(|child| child.pid))
			.filter(|&pid| stencil_os::process::bsd_info(pid).is_some_and(|info| info.pbi_ppid == me))
			.filter_map(|pid| libc::pid_t::try_from(pid).ok())
			.collect();
		if programs.is_empty() {
			return None;
		}
		let started = crate::daemon::process::started(me)?;
		let mark_path = mark(socket, me);
		let marked = std::fs::write(&mark_path, started.to_string())
			.map_err(|error| error.to_string())
			.and_then(|()| {
				CString::new(mark_path.as_os_str().as_encoded_bytes())
					.map_err(|error| error.to_string())
			});
		let mark = match marked {
			Ok(mark) => mark,
			Err(error) => {
				let _ = std::fs::remove_file(&mark_path);
				tracing::warn!(%error, "cannot mark the daemon reaping its programs; it exits");
				return None;
			},
		};
		let mut reaper = Self {
			programs,
			mark_path,
			mark,
			spawn_mark_path: None,
			spawn_mark: None,
			spawner: None,
			prev_sigusr1: None,
		};
		reaper.arm_spawn(socket, me, exe);
		tracing::info!(programs = reaper.programs.len(), "daemon reaps the programs it handed on");
		Some(reaper)
	}

	/// Pre-builds a disclaimed `posix_spawn` specification and installs
	/// `SIGUSR1` so clients can ask this reaper to spawn a replacement daemon
	/// inside its launchd coalition rather than from a window process. Failures
	/// degrade to reaping without spawn support.
	fn arm_spawn(&mut self, socket: &Path, me: u32, exe: &Path) {
		let target = crate::daemon::client::daemon_program(exe);
		let Ok(spawner) = stencil_os::responsibility::Detached::new(&target, &[
			OsStr::new("daemon"),
			OsStr::new("--socket"),
			socket.as_os_str(),
		]) else {
			return;
		};
		let sm_path = spawn_mark(socket, me);
		let Ok(sm_cstr) = CString::new(sm_path.as_os_str().as_encoded_bytes()) else {
			return;
		};
		SPAWN_DAEMON.store(false, Ordering::Release);
		// SAFETY: installing a `SIGUSR1` handler without `SA_RESTART` so
		// `waitpid` wakes with `EINTR`; the previous action is saved in `prev`
		// and restored on `Drop` if `hand_on` rolls back.
		let prev = unsafe {
			let mut sa: libc::sigaction = std::mem::zeroed();
			sa.sa_sigaction = handle_spawn_signal as *const () as libc::sighandler_t;
			libc::sigemptyset(&raw mut sa.sa_mask);
			sa.sa_flags = 0;
			let mut prev: libc::sigaction = std::mem::zeroed();
			if libc::sigaction(libc::SIGUSR1, &raw const sa, &raw mut prev) != 0 {
				return;
			}
			prev
		};
		if std::fs::write(&sm_path, target.as_os_str().as_bytes()).is_err() {
			// SAFETY: restoring the action replaced immediately above.
			unsafe {
				libc::sigaction(libc::SIGUSR1, &raw const prev, std::ptr::null_mut());
			}
			return;
		}
		self.spawner = Some(spawner);
		self.prev_sigusr1 = Some(prev);
		self.spawn_mark_path = Some(sm_path);
		self.spawn_mark = Some(sm_cstr);
	}

	/// Spawns the pre-built replacement daemon when [`SPAWN_DAEMON`] was
	/// flagged.
	fn maybe_spawn(&self) {
		if SPAWN_DAEMON.swap(false, Ordering::AcqRel)
			&& let Some(spawner) = &self.spawner
		{
			let _ = spawner.spawn();
		}
	}

	/// Becomes the bare reaper, the successor serving: every other thread
	/// stops for good, every descriptor but the standard three and those
	/// the system guards closes ([`close_unguarded`]), stop signals end the
	/// process again, and it waits for its programs, then exits. Once the
	/// other threads stop, nothing here allocates, locks or logs: one of
	/// them may hold the allocator's lock.
	fn run(mut self) -> ! {
		// SAFETY: asking for the size writes nothing.
		let listed = unsafe {
			libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
		};
		let entry = size_of::<libc::proc_fdinfo>();
		let room = usize::try_from(listed).unwrap_or(0) / entry + 64;
		let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(room);
		// SAFETY: the calls below act on this process alone: its threads
		// (all but this one stop, never to run again, so none touches a
		// descriptor closed under it or reopens a number), its signal
		// dispositions (`SIGUSR1` keeps our handler), its descriptors (listed
		// into `fds`, allocated above) and its children.
		unsafe {
			stop_other_threads();
			for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT, libc::SIGCHLD] {
				libc::signal(signal, libc::SIG_DFL);
			}
			let mut all: libc::sigset_t = std::mem::zeroed();
			libc::sigfillset(&raw mut all);
			libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const all, std::ptr::null_mut());
			let size = libc::c_int::try_from(room * entry).unwrap_or(libc::c_int::MAX);
			let filled = libc::proc_pidinfo(
				libc::getpid(),
				libc::PROC_PIDLISTFDS,
				0,
				fds.as_mut_ptr().cast(),
				size,
			);
			let filled = usize::try_from(filled).unwrap_or(0) / entry;
			if filled > 0 && filled < room {
				fds.set_len(filled);
				for info in &fds {
					if info.proc_fd > 2 {
						close_unguarded(info.proc_fd);
					}
				}
			} else {
				for fd in 3..libc::getdtablesize() {
					close_unguarded(fd);
				}
			}
			// Restore the user's open-file soft limit before any spawned daemon
			// reads it (async-signal-safe: atomic load + getrlimit/setrlimit).
			let _ = stencil_os::open_files::restore();
			while !self.programs.is_empty() {
				self.maybe_spawn();
				let pid = libc::waitpid(-1, std::ptr::null_mut(), 0);
				if pid > 0 {
					self.programs.retain(|&p| p != pid);
				} else if *libc::__error() != libc::EINTR {
					break;
				}
			}
			if let Some(spawn_mark) = &self.spawn_mark {
				libc::unlink(spawn_mark.as_ptr());
			}
			libc::unlink(self.mark.as_ptr());
			self.maybe_spawn();
			libc::_exit(0)
		}
	}
}

#[cfg(target_os = "macos")]
impl Drop for Reaper {
	fn drop(&mut self) {
		if let Some(prev) = self.prev_sigusr1 {
			// SAFETY: restoring the `SIGUSR1` action replaced by `arm_spawn`
			// when `hand_on` failed before entering `run`.
			unsafe {
				libc::sigaction(libc::SIGUSR1, &raw const prev, std::ptr::null_mut());
			}
		}
		if let Some(path) = &self.spawn_mark_path {
			let _ = std::fs::remove_file(path);
		}
		let _ = std::fs::remove_file(&self.mark_path);
	}
}

/// Suspends every thread of this process but the calling one.
///
/// # Safety
/// The suspended threads never run again: nothing may wait for them or for
/// a lock one of them may hold.
#[cfg(target_os = "macos")]
unsafe fn stop_other_threads() {
	unsafe extern "C" {
		/// Mach's `thread_suspend` (`mach/thread_act.h`), which libc does
		/// not declare.
		fn thread_suspend(target: libc::thread_act_t) -> libc::kern_return_t;
		/// This task's port (`mach_task_self()`).
		static mach_task_self_: libc::mach_port_t;
	}
	// SAFETY: as the caller promises; `task_threads` fills `threads` with
	// `count` thread ports of this task, which stay valid as they are not
	// deallocated (the process exits before long).
	unsafe {
		let me = libc::pthread_mach_thread_np(libc::pthread_self());
		let mut threads: libc::thread_act_array_t = std::ptr::null_mut();
		let mut count: libc::mach_msg_type_number_t = 0;
		if libc::task_threads(mach_task_self_, &raw mut threads, &raw mut count) != 0 {
			return;
		}
		for at in 0..count as usize {
			let thread = *threads.add(at);
			if thread != me {
				thread_suspend(thread);
			}
		}
	}
}

// XNU's descriptor guards (`sys/guarded.h`, private, so libc does not
// declare them). System libraries guard descriptors they own (libdispatch's
// kqueues, Network's NECP descriptor); closing one without its guard kills
// the process (`EXC_GUARD`).
#[cfg(target_os = "macos")]
unsafe extern "C" {
	/// Swaps `fd`'s guard `guard` with flags `guardflags` (null and 0: it
	/// has none) for `nguard` with `nguardflags` (null and 0: none).
	fn change_fdguard_np(
		fd: RawFd,
		guard: *const u64,
		guardflags: libc::c_uint,
		nguard: *const u64,
		nguardflags: libc::c_uint,
		fdflagsp: *mut libc::c_int,
	) -> libc::c_int;
	/// Closes `fd`, guarded with `guard`.
	fn guarded_close_np(fd: RawFd, guard: *const u64) -> libc::c_int;
}

/// A guard flag: `close` without the guard kills the process.
#[cfg(target_os = "macos")]
const GUARD_CLOSE: libc::c_uint = 1 << 0;
/// A guard flag every guard needs: `dup` without the guard kills the process.
#[cfg(target_os = "macos")]
const GUARD_DUP: libc::c_uint = 1 << 1;

/// Closes descriptor `fd` unless a system library guards it for itself
/// ([`change_fdguard_np`]). Guarding it tells them apart: the kernel
/// refuses one guarded already (`EINVAL`), which stays open, and guards
/// only files, pipes, sockets, kqueues and NECP descriptors (`ENOTSUP`:
/// unguarded, closes). A number not open (`EBADF`) is left alone. Calls
/// nothing but the kernel, as [`Reaper::run`] needs.
///
/// # Safety
/// Nothing may use `fd` again unless the system guards it.
#[cfg(target_os = "macos")]
unsafe fn close_unguarded(fd: RawFd) {
	// Any id but zero.
	let guard: u64 = 1;
	// SAFETY: as the caller promises; both calls only read `guard`.
	unsafe {
		if change_fdguard_np(
			fd,
			std::ptr::null(),
			0,
			&raw const guard,
			GUARD_CLOSE | GUARD_DUP,
			std::ptr::null_mut(),
		) == 0
		{
			guarded_close_np(fd, &raw const guard);
		} else if *libc::__error() == libc::ENOTSUP {
			libc::close(fd);
		}
	}
}

/// The mark a daemon `pid` reaping its programs beside `socket` leaves:
/// `<socket>.reaper.<pid>`, holding its start stamp
/// ([`crate::daemon::process::started`]).
#[cfg(target_os = "macos")]
fn mark(socket: &Path, pid: u32) -> PathBuf {
	socket.with_added_extension(format!("reaper.{pid}"))
}

/// The sibling mark a [`Reaper`] armed for `SIGUSR1` daemon spawning leaves:
/// `<socket>.reaper-spawn.<pid>`, holding its prepared daemon executable path.
#[cfg(target_os = "macos")]
fn spawn_mark(socket: &Path, pid: u32) -> PathBuf {
	socket.with_added_extension(format!("reaper-spawn.{pid}"))
}

/// Whether process `pid` is an old daemon of `socket` reaping its programs
/// ([`Reaper`]): its mark is there, and it is the process that left it.
#[cfg(target_os = "macos")]
pub(in crate::daemon) fn reaping(socket: &Path, pid: u32) -> bool {
	std::fs::read_to_string(mark(socket, pid))
		.ok()
		.and_then(|stamp| stamp.trim().parse().ok())
		.is_some_and(|stamp| crate::daemon::process::same_alive(pid, Some(stamp)))
}

/// Whether active reaper `pid` on `socket` advertised `SIGUSR1` spawn support
/// for executable `exe`.
#[cfg(target_os = "macos")]
pub(in crate::daemon) fn reaper_can_spawn(socket: &Path, pid: u32, exe: &Path) -> bool {
	if !reaping(socket, pid) {
		return false;
	}
	let Ok(bytes) = std::fs::read(spawn_mark(socket, pid)) else {
		return false;
	};
	let stored = Path::new(OsStr::from_bytes(&bytes));
	stored == exe
		|| matches!(
			(std::fs::canonicalize(stored), std::fs::canonicalize(exe)),
			(Ok(a), Ok(b)) if a == b
		)
}

/// Asks active reaper `pid` on `socket` to spawn a new daemon running `exe`
/// inside the reaper's launchd coalition via `SIGUSR1`. Returns `false` if
/// `pid` is not an armed reaper for `exe` or no longer alive.
#[cfg(target_os = "macos")]
pub(in crate::daemon) fn ask_reaper_to_spawn(socket: &Path, pid: u32, exe: &Path) -> bool {
	if !reaper_can_spawn(socket, pid, exe) {
		return false;
	}
	let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
		return false;
	};
	if raw_pid <= 0 {
		return false;
	}
	// SAFETY: `reaper_can_spawn` verified `pid` is alive with its recorded start
	// stamp and armed with a `SIGUSR1` handler.
	unsafe { libc::kill(raw_pid, libc::SIGUSR1) == 0 }
}

/// Ends the old daemons of `socket` still reaping their programs (a stop
/// takes everything down), and takes their marks away, along with marks
/// left by reapers that are gone. Their programs go on until the daemon
/// stopping hangs them up.
#[cfg(target_os = "macos")]
pub(in crate::daemon) fn end_reapers(socket: &Path) {
	let (Some(dir), Some(name)) = (socket.parent(), socket.file_name()) else {
		return;
	};
	let mut prefix = name.to_owned();
	prefix.push(".reaper.");
	let mut spawn_prefix = name.to_owned();
	spawn_prefix.push(".reaper-spawn.");
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	let mut spawn_marks = Vec::new();
	for entry in entries.flatten() {
		let file_name = entry.file_name();
		let bytes = file_name.as_encoded_bytes();
		if bytes.starts_with(spawn_prefix.as_encoded_bytes()) {
			spawn_marks.push(entry.path());
			continue;
		}
		let Some(pid) = bytes
			.strip_prefix(prefix.as_encoded_bytes())
			.and_then(|pid| std::str::from_utf8(pid).ok()?.parse::<u32>().ok())
		else {
			continue;
		};
		if reaping(socket, pid) {
			tracing::info!(pid, "ending the old daemon reaping its programs");
			if let Err(error) =
				stencil_os::process::signal(pid, stencil_os::process::Signal::Terminate)
			{
				tracing::warn!(pid, %error, "cannot end the old daemon reaping its programs");
			}
		}
		let _ = std::fs::remove_file(entry.path());
	}
	for path in spawn_marks {
		let _ = std::fs::remove_file(path);
	}
}

/// Where the daemon on `socket` waits for its successor:
/// `<socket>.successor`, in the socket's private directory.
fn rendezvous(socket: &Path) -> PathBuf {
	socket.with_added_extension("successor")
}

/// Listens at `path` for the successor, readable by this user alone; a
/// socket file left there (a daemon that died handing itself on) goes.
fn listen(path: &Path) -> io::Result<UnixListener> {
	let _ = std::fs::remove_file(path);
	let listener = UnixListener::bind(path)?;
	std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
	listener.set_nonblocking(true)?;
	Ok(listener)
}

/// Starts `exe`'s daemon on `socket` to take this one's programs over: as
/// Tern's launch agent where the agent serves the socket and runs no process
/// (neither this daemon nor an old one reaping, [`Reaper`]), else as this
/// process's child, which outlives it ([`spawn_daemon`]: its own process
/// group, responsible for itself). A daemon whose bundle an update moved
/// aside ([`runs_installed`]) cannot register the agent (`SMAppService`
/// answers "Invalid argument" for a bundle no longer there), so it spawns
/// straight away.
fn start(exe: &Path, socket: &Path) -> io::Result<()> {
	#[cfg(target_os = "macos")]
	if runs_installed(exe) && crate::daemon::client::agent_serves(exe, socket) {
		match stencil_platform::agent_process(&crate::daemon::AGENT) {
			Ok(None) => match stencil_platform::start_agent(&crate::daemon::AGENT) {
				Ok(()) => return Ok(()),
				Err(error) => {
					tracing::warn!(error = %error, "daemon launch agent did not start; spawning the next daemon");
				},
			},
			Ok(Some(pid)) if pid != std::process::id() && reaping(socket, pid) => {
				let target = crate::daemon::client::daemon_program(exe);
				if ask_reaper_to_spawn(socket, pid, &target) {
					return Ok(());
				}
				if !reaping(socket, pid) && stencil_platform::start_agent(&crate::daemon::AGENT).is_ok()
				{
					return Ok(());
				}
			},
			_ => {},
		}
	}
	spawn_daemon(exe, socket)
}

/// Whether this process still runs from `exe`'s bundle: its executable is
/// that file or the bundle's daemon program, not one an update renamed
/// aside (`.Tern.app.old-*`) or deleted.
#[cfg(target_os = "macos")]
fn runs_installed(exe: &Path) -> bool {
	let real = |path: &Path| std::fs::canonicalize(path).ok();
	let Some(own) = crate::daemon::process::exe(std::process::id()).and_then(|own| real(&own))
	else {
		return false;
	};
	[exe.to_owned(), crate::daemon::client::daemon_program(exe)]
		.iter()
		.any(|path| real(path).as_ref() == Some(&own))
}

/// The successor's connection to `waiting` at `path`, within [`ARRIVE`];
/// any other process that comes first is turned away ([`admits`]). The
/// rendezvous goes once it came: nobody else is let in.
fn arrive(waiting: &UnixListener, path: &Path, exe: &Path) -> Result<UnixStream, String> {
	let deadline = Instant::now() + ARRIVE;
	loop {
		match waiting.accept() {
			Ok((stream, _)) if admits(&stream, exe) => {
				let _ = std::fs::remove_file(path);
				return stream
					.set_nonblocking(false)
					.and_then(|()| stream.set_read_timeout(Some(STEP)))
					.and_then(|()| stream.set_write_timeout(Some(STEP)))
					.map(|()| stream)
					.map_err(|error| {
						stencil_i18n::tr!(
							"daemon.server_successor.talk_next",
							error = stencil_i18n::Arg::display(&error),
						)
					});
			},
			Ok(_) => tracing::warn!("a process other than the next daemon came for the programs"),
			Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
				if Instant::now() >= deadline {
					return Err(String::from("the next daemon did not come"));
				}
				std::thread::sleep(Duration::from_millis(10));
			},
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
			Err(error) => {
				return Err(stencil_i18n::tr!(
					"daemon.server_successor.wait_next",
					error = stencil_i18n::Arg::display(&error),
				));
			},
		}
	}
}

/// Whether `stream` comes from this user's process running `exe`: the only
/// one the programs go to.
fn admits(stream: &UnixStream, exe: &Path) -> bool {
	if !stencil_os::user::peer_uid(stream).is_ok_and(|peer| peer == stencil_os::user::uid()) {
		return false;
	}
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	{
		let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
		transport::peer_pid(stream)
			.ok()
			.and_then(crate::daemon::process::exe)
			.is_some_and(|peer| real(&peer) == real(exe))
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux")))]
	{
		let _ = exe;
		true
	}
}

/// Passes `packed`'s descriptors and handoff over `stream` ([module
/// docs](self)) and waits for [`TAKEN`]. The handoff's descriptor fields
/// name places among those passed from here on.
fn offer(stream: &UnixStream, packed: &mut Packed) -> io::Result<()> {
	let fds: Vec<RawFd> = packed.handoff.descriptors().collect();
	for (at, field) in packed.handoff.descriptors_mut().enumerate() {
		*field = at as i32;
	}
	let payload = packed.handoff.encode();
	let mut head = Vec::with_capacity(16);
	head.extend_from_slice(&HELLO);
	head.extend_from_slice(&(fds.len() as u32).to_le_bytes());
	head.extend_from_slice(&(payload.len() as u64).to_le_bytes());
	(&*stream).write_all(&head)?;
	for batch in fds.chunks(MAX_FDS) {
		// SAFETY: the daemon's lock, listener, pane masters and plugin
		// children's pipes, which it keeps open while it runs.
		let batch: Vec<BorrowedFd<'_>> = batch
			.iter()
			.map(|&fd| unsafe { BorrowedFd::borrow_raw(fd) })
			.collect();
		stencil_os::fd::send(stream, &[FDS], &batch)?;
	}
	(&*stream).write_all(&payload)?;
	expect(stream, TAKEN)
}

/// Takes over what the daemon handing itself on at `socket`'s rendezvous
/// passes ([module docs](self)), its descriptors this process's now, once
/// that daemon is gone; `None` (logged when one was there) to claim the
/// socket afresh.
///
/// Programs this process starts get the open-file limit the daemon before
/// found ([`Handoff::open_files`]), as after an upgrade in place.
pub(super) fn receive(socket: &Path) -> Option<Handoff> {
	let stream = match UnixStream::connect(rendezvous(socket)) {
		Ok(stream) => stream,
		// Nothing there, a socket file left by a daemon that died handing
		// itself on, or a path too long for a socket (none could listen).
		Err(error)
			if matches!(
				error.kind(),
				io::ErrorKind::NotFound
					| io::ErrorKind::ConnectionRefused
					| io::ErrorKind::InvalidInput
			) =>
		{
			return None;
		},
		Err(error) => {
			tracing::warn!(error = %error, "cannot reach the daemon handing itself on");
			return None;
		},
	};
	let handoff = take(&stream)
		.inspect_err(|error| {
			tracing::error!(error = %error, "cannot take over from the daemon handing itself on");
		})
		.ok()?;
	gone(&stream);
	inherit_open_files(&handoff);
	Some(handoff)
}

/// Receives the descriptors and the handoff over `stream`, answers
/// [`TAKEN`] and waits for [`GO`]: the handoff, each descriptor field
/// naming a descriptor this process owns from then on. The descriptors
/// close again when anything fails first.
fn take(stream: &UnixStream) -> io::Result<Handoff> {
	if !stencil_os::user::peer_uid(stream).is_ok_and(|peer| peer == stencil_os::user::uid()) {
		return Err(io::Error::new(
			io::ErrorKind::PermissionDenied,
			stencil_i18n::tr!("daemon.server_successor.another_user_s",).into_owned(),
		));
	}
	stream.set_read_timeout(Some(STEP))?;
	stream.set_write_timeout(Some(STEP))?;
	let mut head = [0; 16];
	(&*stream).read_exact(&mut head)?;
	let (hello, rest) = head.split_first_chunk::<4>().ok_or_else(malformed)?;
	let (count, len) = rest.split_first_chunk::<4>().ok_or_else(malformed)?;
	let len: [u8; 8] = len.try_into().map_err(|_| malformed())?;
	let count = u32::from_le_bytes(*count);
	if *hello != HELLO || count > MOST_FDS {
		return Err(malformed());
	}
	let len = usize::try_from(u64::from_le_bytes(len)).map_err(|_| malformed())?;
	let mut fds: Vec<Option<OwnedFd>> = Vec::with_capacity(count as usize);
	while fds.len() < count as usize {
		let mut byte = [0];
		let (read, batch) = stencil_os::fd::recv(stream, &mut byte)?;
		if read == 0 {
			return Err(io::ErrorKind::UnexpectedEof.into());
		}
		if byte != [FDS] || fds.len() + batch.len() > count as usize {
			return Err(malformed());
		}
		fds.extend(batch.into_iter().map(Some));
	}
	let mut payload = vec![0; len];
	(&*stream).read_exact(&mut payload)?;
	let mut handoff = Handoff::decode(&payload)
		.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
	let mut taken = Vec::with_capacity(fds.len());
	for field in handoff.descriptors_mut() {
		let fd = usize::try_from(*field)
			.ok()
			.and_then(|at| fds.get_mut(at))
			.and_then(Option::take)
			.ok_or_else(malformed)?;
		*field = fd.as_raw_fd();
		taken.push(fd);
	}
	(&*stream).write_all(&[TAKEN])?;
	expect(stream, GO)?;
	// The handoff names them by number from here, as an `exec` keeps them.
	for fd in taken {
		let _ = fd.into_raw_fd();
	}
	Ok(handoff)
}

/// Waits for the daemon that handed itself on to be gone, its connection
/// `stream` closing as it exits, at most [`GONE`].
fn gone(stream: &UnixStream) {
	let _ = stream.set_read_timeout(Some(GONE));
	if !matches!((&*stream).read(&mut [0]), Ok(0)) {
		tracing::warn!("the daemon that handed itself on is still there");
	}
}

/// Reads one byte from `stream`, which must be `answer`.
fn expect(stream: &UnixStream, answer: u8) -> io::Result<()> {
	let mut byte = [0];
	(&*stream).read_exact(&mut byte)?;
	if byte == [answer] {
		Ok(())
	} else {
		Err(malformed())
	}
}

/// The other side does not follow the rendezvous.
fn malformed() -> io::Error {
	io::Error::new(
		io::ErrorKind::InvalidData,
		stencil_i18n::tr!("daemon.server_successor.handing_itself",).into_owned(),
	)
}

#[cfg(test)]
mod tests {
	use std::os::fd::FromRawFd as _;

	use bytes::Bytes;
	use stencil_thread::{Builder, Qos};

	use super::*;
	use crate::daemon::wire::{HandoffChild, HandoffPane, State};

	#[cfg(target_os = "macos")]
	#[test]
	fn reaping_releases_scrollback_and_shared_frames() {
		use crate::daemon::server::{Store, channel, tests::fed_pane};

		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		fed_pane(&mut daemon, 7, "");
		let pane = daemon.panes.get_mut(&7).expect("pane");
		pane
			.term
			.screen_mut()
			.feed(b"history\r\n1\r\n2\r\n3\r\n4\r\n");
		let frame = Bytes::from(vec![1; 4096]);
		pane.sent.log(1, true, frame.clone().into());
		assert!(!frame.is_unique());
		assert!(pane.term.screen().scrollback_text().contains("history"));

		daemon.release_reaper_memory();

		assert!(frame.is_unique(), "no replay still holds the frame");
		let pane = &daemon.panes[&7];
		assert!(pane.term.screen().scrollback_text().trim().is_empty());
	}

	/// A handoff naming `lock`, `listener`, one pane's `master` and one
	/// plugin child's `stdout`, with no state to speak of.
	fn handoff(lock: RawFd, listener: RawFd, master: RawFd, stdout: RawFd) -> Handoff {
		Handoff {
			state: State {
				next_block: 3,
				layouts:    Default::default(),
				theme:      stencil_term::Theme::default(),
				surfaces:   None,
				panes:      Vec::new(),
				showing:    Default::default(),
			},
			panes: vec![HandoffPane {
				pane: 7,
				master,
				pid: 42,
				window: String::from("w"),
				resume_token: None,
			}],
			listener,
			lock,
			scrollback: 1000,
			open_files: None,
			children: vec![HandoffChild {
				plugin:      String::from("p"),
				pid:         43,
				stdout:      Some(stdout),
				stderr:      None,
				timeout_ms:  None,
				stdout_tail: Bytes::new(),
				stderr_tail: Bytes::new(),
				status:      None,
				timed_out:   false,
			}],
		}
	}

	/// What passes is the same open files, each field naming the
	/// successor's own descriptor for its file, whatever numbers the old
	/// daemon had: writing into the pane's master and the child's pipe as
	/// received reaches the old daemon's other ends.
	#[test]
	fn the_successor_takes_every_descriptor_by_its_field() {
		let (old, new) = UnixStream::pair().expect("socket pair");
		let pipes: Vec<_> = (0..4).map(|_| std::io::pipe().expect("pipe")).collect();
		let fd = |at: usize| pipes[at].1.as_raw_fd();
		let mut packed =
			Packed { handoff: handoff(fd(0), fd(1), fd(2), fd(3)), children: Vec::new() };
		let sent = packed.handoff.clone();
		let old = Builder::new("test-old-daemon", Qos::User)
			.spawn(move || {
				offer(&old, &mut packed).expect("taken");
				(&old).write_all(&[GO]).expect("go");
			})
			.expect("spawn");
		let mut taken = take(&new).expect("takes over");
		old.join().expect("the old side");
		let received: Vec<RawFd> = taken.descriptors().collect();
		let before: Vec<RawFd> = sent.descriptors().collect();
		assert_eq!(received.len(), before.len());
		for (at, &fd) in received.iter().enumerate() {
			assert_ne!(fd, before[at], "its own descriptor");
			// SAFETY: `take` handed this process the descriptors the fields
			// name.
			let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
			(&file).write_all(&[b'0' + at as u8]).expect("writes");
		}
		for (at, (reader, writer)) in pipes.into_iter().enumerate() {
			drop(writer);
			let mut got = Vec::new();
			(&reader).read_to_end(&mut got).expect("reads");
			assert_eq!(got, [b'0' + at as u8], "pipe {at}");
		}
		for field in taken.descriptors_mut() {
			*field = -1;
		}
		let mut expected = sent;
		for field in expected.descriptors_mut() {
			*field = -1;
		}
		assert_eq!(taken, expected, "the rest of the handoff as sent");
	}

	/// The reaper closes what it holds but not a descriptor a system
	/// library guards: closing that would kill it (`EXC_GUARD`) before it
	/// reaped anything, and the programs it started would lose Tern's
	/// privacy permissions.
	#[cfg(target_os = "macos")]
	#[test]
	fn closing_leaves_guarded_descriptors_open() {
		let (reader, writer) = std::io::pipe().expect("pipe");
		let (guarded, plain) = (reader.into_raw_fd(), writer.into_raw_fd());
		let guard: u64 = 7;
		// SAFETY: guards a descriptor this test owns; reads `guard` only.
		let set = unsafe {
			change_fdguard_np(
				guarded,
				std::ptr::null(),
				0,
				&raw const guard,
				GUARD_CLOSE | GUARD_DUP,
				std::ptr::null_mut(),
			)
		};
		assert_eq!(set, 0, "guards it: {}", io::Error::last_os_error());
		// SAFETY: both are this test's; only the guarded one is used again.
		unsafe {
			close_unguarded(guarded);
			close_unguarded(plain);
		}
		// SAFETY: asks for the flags of a descriptor number.
		let open = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1;
		assert!(open(guarded), "the guarded one stays open");
		assert!(!open(plain), "the other closes");
		// SAFETY: closes the guarded descriptor with its guard.
		assert_eq!(unsafe { guarded_close_np(guarded, &raw const guard) }, 0);
	}

	/// An old daemon that never says go (it failed, or left) leaves the
	/// successor without the socket, which the old daemon keeps serving.
	#[test]
	fn without_go_the_successor_takes_nothing() {
		let (old, new) = UnixStream::pair().expect("socket pair");
		let (_reader, writer) = std::io::pipe().expect("pipe");
		let fd = writer.as_raw_fd();
		let old = Builder::new("test-old-daemon", Qos::User)
			.spawn(move || {
				let mut packed = Packed { handoff: handoff(fd, fd, fd, fd), children: Vec::new() };
				offer(&old, &mut packed).expect("taken");
			})
			.expect("spawn");
		assert!(take(&new).is_err(), "the connection closed before go");
		old.join().expect("the old side");
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn ask_reaper_to_spawn_checks_mark_and_executable_and_end_reapers_cleans_spawn_marks() {
		let dir = tempfile::tempdir().expect("tempdir");
		let socket = dir.path().join("daemon.sock");
		let pid = std::process::id();
		let started = crate::daemon::process::started(pid).expect("started");
		let exe = std::env::current_exe().expect("current_exe");

		// Missing marks are rejected.
		assert!(!reaper_can_spawn(&socket, pid, &exe));
		assert!(!ask_reaper_to_spawn(&socket, pid, &exe));

		std::fs::write(mark(&socket, pid), started.to_string()).expect("write mark");
		assert!(!reaper_can_spawn(&socket, pid, &exe), "missing spawn mark");

		std::fs::write(spawn_mark(&socket, pid), "/nonexistent/tern").expect("write wrong exe");
		assert!(!reaper_can_spawn(&socket, pid, &exe), "mismatched exe");

		std::fs::write(spawn_mark(&socket, pid), exe.as_os_str().as_bytes()).expect("write exe");
		assert!(reaper_can_spawn(&socket, pid, &exe), "matching mark and exe");

		// Clean up both marks via a fake stale pid so end_reapers does not signal
		// us.
		let stale = u32::MAX;
		std::fs::write(mark(&socket, stale), "1").expect("stale mark");
		std::fs::write(spawn_mark(&socket, stale), "x").expect("stale spawn mark");
		let _ = std::fs::remove_file(mark(&socket, pid));
		let _ = std::fs::remove_file(spawn_mark(&socket, pid));
		end_reapers(&socket);
		assert!(!mark(&socket, stale).exists());
		assert!(!spawn_mark(&socket, stale).exists());
	}
}
