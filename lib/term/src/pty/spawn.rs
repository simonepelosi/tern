//! Starting a program on a fresh pseudoterminal (Unix): the child leads a
//! session of its own with the pseudoterminal as its controlling terminal
//! and standard streams, in its working directory, with the default signal
//! dispositions, nothing blocked, no other descriptor open, and the
//! open-file limit this process started with
//! ([`stencil_os::open_files`]; the process itself raised it to hold
//! many panes).
//!
//! Linux starts the child as `posix_spawn` does, sharing this process's
//! memory until `exec` (`CLONE_VM | CLONE_VFORK`) but not its descriptor
//! table. This costs a copy sized for the highest open descriptor, which
//! neither closing descriptors nor `exec` shrinks. In return, cleanup
//! cannot close the parent's descriptors even on kernels or compatibility
//! layers without a working way to unshare a table in the child.
//!
//! Once the slave is attached to the standard streams, the child closes
//! the rest of its descriptors with flagless `close_range` on Linux (or by
//! listing `/proc/self/fd` if unavailable). Elsewhere the child is forked
//! and closes them itself (macOS lists them with `proc_pidinfo`).
//!
//! Between the fork (or clone) and `exec` the child only makes system calls
//! on data prepared beforehand: no allocation, no locks. A failure there is
//! reported back with its step and `errno` (through shared memory on Linux,
//! a close-on-exec pipe elsewhere) and the child exits.

#[cfg(not(target_os = "linux"))]
use std::io::Read as _;
#[cfg(target_os = "linux")]
use std::{
	ffi::c_void,
	sync::atomic::{AtomicU64, Ordering},
};
use std::{
	ffi::{CString, OsStr, OsString},
	fs::File,
	io,
	os::{
		fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
		unix::ffi::OsStrExt as _,
	},
	path::{Path, PathBuf},
	ptr,
};
#[cfg(target_os = "macos")]
use std::{sync::Arc, time::Duration};

use libc::c_char;
#[cfg(target_os = "macos")]
use parking_lot::Mutex;
use stencil_os::path::enterable_dir;

use super::{Spawn, TermError};

/// A program [`start`] started.
pub(crate) struct Started {
	/// The pseudoterminal's master: blocking, closed on `exec`.
	pub master: File,
	/// The program's process id: a child of this process, to be reaped.
	pub pid:    libc::pid_t,
}

/// Opens a pseudoterminal, turns its UTF-8 line editing on and starts
/// `command` on it.
///
/// # Errors
/// [`TermError::Open`] when no pseudoterminal opens; [`TermError::Spawn`]
/// when the program is not found in `PATH`, an argument or variable holds
/// a NUL byte, no process can be created, or the child fails a step before
/// `exec` (the directory vanished, the program cannot be executed), with
/// the step (and the directory it could not enter) and the system's reason.
pub(crate) fn start(command: &Spawn<'_>) -> Result<Started, TermError> {
	let failed = |reason: String| TermError::Spawn { program: command.program.to_owned(), reason };
	let (master, slave) =
		open(command.cols, command.rows).map_err(|e| TermError::Open(e.to_string()))?;
	enable_iutf8(&slave);
	let cwd = directory(command.cwd, command.env);
	let program = resolve(command.program, &cwd, command.env).map_err(failed)?;
	let mut plan = Plan::new(command, &program, &cwd, &slave)
		.map_err(|e| failed(format!("cannot prepare the program: {e}")))?;
	let pid = launch(&mut plan).map_err(failed)?;
	drop(slave);
	Ok(Started { master: File::from(master), pid })
}

/// Turns on IUTF8 on the fresh pseudoterminal `slave` so canonical-mode
/// line editing erases whole UTF-8 characters, not single bytes. Before the
/// program starts: once it runs, a change through the master on macOS
/// discards the output it has queued without waking it if it waits for
/// that output to drain (zsh sets its terminal with `TCSADRAIN` before each
/// prompt, and would wait for ever, its prompt lost), and a program that
/// read the settings first puts them back without IUTF8.
fn enable_iutf8(slave: &OwnedFd) {
	let mut attrs = std::mem::MaybeUninit::<libc::termios>::uninit();
	// SAFETY: `slave` is open for the call; `attrs` is a valid pointer to a
	// `termios` it fills in.
	if unsafe { libc::tcgetattr(slave.as_raw_fd(), attrs.as_mut_ptr()) } != 0 {
		tracing::warn!(error = %io::Error::last_os_error(), "cannot read pty termios");
		return;
	}
	// SAFETY: `tcgetattr` returned 0, so it initialized `attrs`.
	let mut attrs = unsafe { attrs.assume_init() };
	attrs.c_iflag |= libc::IUTF8;
	// SAFETY: `slave` is open and `attrs` is an initialized `termios`.
	if unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const attrs) } != 0 {
		tracing::warn!(error = %io::Error::last_os_error(), "cannot set IUTF8 on the pty");
	}
}

/// Opens a pseudoterminal `cols`×`rows` cells large: its master and slave,
/// both closed on `exec`.
#[cfg(not(target_os = "macos"))]
pub(super) fn open(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
	let (mut master, mut slave) = (-1, -1);
	let mut size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
	// SAFETY: the pointers name live locals the call fills in or reads; no
	// name buffer and no termios are passed.
	if unsafe {
		libc::openpty(
			&raw mut master,
			&raw mut slave,
			ptr::null_mut(),
			ptr::null_mut(),
			&raw mut size,
		)
	} != 0
	{
		return Err(io::Error::last_os_error());
	}
	// SAFETY: `openpty` succeeded: both are fresh descriptors nothing else
	// owns.
	let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
	for fd in [&master, &slave] {
		stencil_os::fd::set_on_exec(fd, stencil_os::fd::OnExec::Close)?;
	}
	Ok((master, slave))
}

/// How many masters [`open`] opens before it gives up on a healthy one.
#[cfg(target_os = "macos")]
const OPEN_ATTEMPTS: usize = 32;

/// How long [`grant`] waits for a grant, which takes microseconds, before
/// taking it for one the kernel restarts for ever.
#[cfg(target_os = "macos")]
const GRANT_DEADLINE: Duration = Duration::from_millis(500);

/// Opens a pseudoterminal `cols`×`rows` cells large: its master and slave,
/// both closed on `exec`.
///
/// `openpty`'s steps, taken one at a time, because macOS's pseudoterminal
/// allocation races in two ways (XNU's `bsd/kern/tty_ptmx.c`):
///
/// - Opens side by side are handed the same free number; the losers are retried
///   by the kernel ten times, sleeping 60–100 ms from the sixth, then fail with
///   its internal "redrive the open" code (a negative `errno` no program should
///   see). Such an open is made again.
/// - A number is handed out again once its last holder (any process's) has
///   marked it free, which comes before that holder removes its `/dev/ttysNNN`.
///   A master opened in between gets no slave node of its own (making it fails,
///   the name being taken), and granting it (`grantpt`, which `openpty` calls)
///   is restarted by the kernel for ever, the thread spinning in the call. Its
///   slave path then names no node, or the released one: granted to its user,
///   or still root's. Every fresh node is root's until granted, so a master
///   whose node is missing or someone else's is known before the grant; one
///   showing a root-owned node is known only by a grant that does not return
///   ([`grant`]).
///
/// An unusable master is set aside (kept open until the end, so the next
/// open takes another number) and another opened.
///
/// # Errors
/// When no pseudoterminal is free, a step fails for a reason of its own, or
/// [`OPEN_ATTEMPTS`] masters in a row were unusable.
#[cfg(target_os = "macos")]
pub(super) fn open(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
	let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
	let mut unusable: Vec<OwnedFd> = Vec::new();
	let mut redriven = 0;
	while unusable.len() + redriven < OPEN_ATTEMPTS {
		// SAFETY: takes flags only.
		let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
		if master < 0 {
			let error = io::Error::last_os_error();
			if !redrive(&error) {
				return Err(error);
			}
			redriven += 1;
			std::thread::yield_now();
			continue;
		}
		// SAFETY: `posix_openpt` succeeded: a fresh descriptor nothing else
		// owns.
		let master = unsafe { OwnedFd::from_raw_fd(master) };
		let mut name: [c_char; 128] = [0; 128];
		// SAFETY: TIOCPTYGNAME writes the slave's path, NUL-terminated, into
		// the 128 bytes it is given; it only formats the master's number.
		if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCPTYGNAME.into(), name.as_mut_ptr()) }
			!= 0
		{
			return Err(io::Error::last_os_error());
		}
		let mut node = std::mem::MaybeUninit::<libc::stat>::uninit();
		// SAFETY: `name` holds a NUL-terminated path and `node` is a valid
		// pointer to a `stat` the call fills in.
		if unsafe { libc::lstat(name.as_ptr(), node.as_mut_ptr()) } != 0 {
			let error = io::Error::last_os_error();
			if error.kind() != io::ErrorKind::NotFound {
				return Err(error);
			}
			unusable.push(master);
			continue;
		}
		// SAFETY: `lstat` returned 0, so it initialized `node`.
		if unsafe { node.assume_init() }.st_uid != 0 || !grant(&master)? {
			unusable.push(master);
			continue;
		}
		// SAFETY: takes the open master alone.
		if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: `name` holds a NUL-terminated path.
		let slave = unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
		if slave < 0 {
			let error = io::Error::last_os_error();
			if !redrive(&error) {
				return Err(error);
			}
			unusable.push(master);
			continue;
		}
		// SAFETY: `open` succeeded: a fresh descriptor nothing else owns.
		let slave = unsafe { OwnedFd::from_raw_fd(slave) };
		// SAFETY: TIOCSWINSZ reads the `winsize` the pointer names, which
		// outlives the call.
		if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) } != 0 {
			return Err(io::Error::last_os_error());
		}
		for fd in [&master, &slave] {
			stencil_os::fd::set_on_exec(fd, stencil_os::fd::OnExec::Close)?;
		}
		if !unusable.is_empty() || redriven > 0 {
			tracing::debug!(unusable = unusable.len(), redriven, "pty opened past unusable masters");
		}
		return Ok((master, slave));
	}
	Err(io::Error::other(format!(
		"no usable pseudoterminal in {OPEN_ATTEMPTS} opens ({} without a slave node of their own or \
		 a grant that returned, {redriven} the kernel asked to redrive)",
		unusable.len()
	)))
}

/// Grants `master`'s slave to this process's user (`grantpt`): whether it
/// was granted within [`GRANT_DEADLINE`].
///
/// The grant runs on a thread of its own, on a duplicate of `master`. The
/// kernel restarts the grant of a master without a slave node of its own
/// by returning to the call's instruction, so each restart looks the
/// descriptor up again: past the deadline the duplicate's number is made
/// `/dev/null`'s, the next restart fails, and the thread ends. The
/// duplicate is closed under a lock, so the number is never another file's
/// when it is replaced.
///
/// # Errors
/// When the duplicate, `/dev/null` or the thread cannot be had, or the
/// grant fails for a reason of its own.
#[cfg(target_os = "macos")]
fn grant(master: &OwnedFd) -> io::Result<bool> {
	let null = File::open("/dev/null")?;
	let duplicate = master.try_clone()?;
	let fd = duplicate.as_raw_fd();
	let duplicate = Arc::new(Mutex::new(Some(duplicate)));
	let held = Arc::clone(&duplicate);
	let (answer, answered) = flume::bounded(1);
	stencil_thread::Builder::new("term-pty-grant", stencil_thread::Qos::User).spawn(move || {
		// SAFETY: `fd` is `held`'s descriptor (or, past the deadline,
		// `/dev/null`), open until it is taken below.
		let result = if unsafe { libc::grantpt(fd) } == 0 {
			Ok(())
		} else {
			Err(io::Error::last_os_error())
		};
		held.lock().take();
		let _ = answer.send(result);
	})?;
	if let Ok(result) = answered.recv_timeout(GRANT_DEADLINE) {
		return result.map(|()| true);
	}
	if let Some(duplicate) = duplicate.lock().as_ref() {
		// SAFETY: both descriptors are open: the duplicate stays so while
		// the lock is held.
		if unsafe { libc::dup2(null.as_raw_fd(), duplicate.as_raw_fd()) } < 0 {
			return Err(io::Error::last_os_error());
		}
	}
	tracing::warn!(deadline = ?GRANT_DEADLINE, "pty grant did not return; master set aside");
	Ok(false)
}

/// Whether `error` is one of the kernel's internal restart codes (negative,
/// as `EREDRIVEOPEN`), which opens racing for one pseudoterminal number let
/// through, or an interrupted call: the call is to be made again.
#[cfg(target_os = "macos")]
fn redrive(error: &io::Error) -> bool {
	error.raw_os_error().is_some_and(|code| code < 0) || error.kind() == io::ErrorKind::Interrupted
}

/// The directory the program starts in: `cwd`, else the environment's
/// `HOME`, else `/`; one that is gone or may not be entered is passed over.
fn directory(cwd: &Path, env: &[(OsString, OsString)]) -> PathBuf {
	if enterable_dir(cwd) {
		return cwd.to_path_buf();
	}
	variable(env, "HOME")
		.map(PathBuf::from)
		.filter(|home| enterable_dir(home))
		.unwrap_or_else(|| PathBuf::from("/"))
}

/// The value of `name` in `env`.
fn variable<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
	env.iter()
		.find(|(key, _)| key == name)
		.map(|(_, value)| value.as_os_str())
}

/// The file `program` names, as `execvp` finds it: as given when it holds a
/// `/`, else the first executable file of that name in the directories of
/// `env`'s `PATH` (relative ones from `cwd`; `/usr/bin:/bin` without one).
///
/// # Errors
/// When no directory holds it.
fn resolve(program: &str, cwd: &Path, env: &[(OsString, OsString)]) -> Result<PathBuf, String> {
	if program.contains('/') {
		return Ok(PathBuf::from(program));
	}
	let path = variable(env, "PATH").unwrap_or_else(|| OsStr::new("/usr/bin:/bin"));
	stencil_os::path::which(program, path, Some(cwd))
		.ok_or_else(|| format!("{program} is not in PATH"))
}

/// A step of the child's preparation, reported with `errno` when it fails.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum Step {
	/// Closing the extra descriptors the child inherited.
	Descriptors = 1,
	/// `setsid`.
	Session,
	/// Taking the pseudoterminal as controlling terminal.
	Terminal,
	/// Making it the standard streams.
	Streams,
	/// Entering the working directory.
	Directory,
	/// Setting the open-file limit.
	Limit,
	/// `execve`.
	Exec,
}

impl Step {
	/// The step a reported number names.
	const fn from_number(number: u8) -> Self {
		match number {
			1 => Self::Descriptors,
			2 => Self::Session,
			3 => Self::Terminal,
			4 => Self::Streams,
			5 => Self::Directory,
			6 => Self::Limit,
			_ => Self::Exec,
		}
	}

	/// What failed, for the error.
	const fn what(self) -> &'static str {
		match self {
			Self::Descriptors => "cannot close inherited descriptors",
			Self::Session => "cannot start a session",
			Self::Terminal => "cannot take the pseudoterminal as controlling terminal",
			Self::Streams => "cannot attach the standard streams",
			Self::Directory => "cannot enter the working directory",
			Self::Limit => "cannot set the open-file limit",
			Self::Exec => "cannot execute it",
		}
	}
}

/// A failed step and its `errno`.
#[derive(Clone, Copy)]
struct Failure {
	/// The step.
	step:  Step,
	/// Why.
	errno: libc::c_int,
}

impl Failure {
	/// `step` failed with the calling thread's `errno`.
	fn now(step: Step) -> Self {
		Self { step, errno: io::Error::last_os_error().raw_os_error().unwrap_or(0) }
	}

	/// The failure as eight bytes: the step, then `errno`.
	const fn encode(self) -> [u8; 8] {
		let errno = self.errno.to_le_bytes();
		[self.step as u8, 0, 0, 0, errno[0], errno[1], errno[2], errno[3]]
	}

	/// A failure [`Failure::encode`] encoded.
	const fn decode(bytes: [u8; 8]) -> Self {
		Self {
			step:  Step::from_number(bytes[0]),
			errno: libc::c_int::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
		}
	}

	/// The error for the terminal, naming `plan`'s directory when that is
	/// what could not be entered.
	fn reason(self, plan: &Plan) -> String {
		let what = self.step.what();
		let error = io::Error::from_raw_os_error(self.errno);
		match self.step {
			Step::Directory => format!("{what} {}: {error}", plan.cwd.to_string_lossy()),
			_ => format!("{what}: {error}"),
		}
	}
}

/// Everything the child needs, prepared before it starts: it only reads
/// this and makes system calls.
struct Plan {
	/// The program's file.
	path:     CString,
	/// `argv`, null-terminated, pointing into `strings`.
	argv:     Vec<*const c_char>,
	/// `/bin/sh` running the file with the arguments, for a script without
	/// an interpreter line (`ENOEXEC`), as `execvp` does.
	script:   Vec<*const c_char>,
	/// `envp`, null-terminated, pointing into `strings`.
	envp:     Vec<*const c_char>,
	/// The working directory.
	cwd:      CString,
	/// The open-file limit to start the program with.
	limit:    Option<libc::rlimit>,
	/// The pseudoterminal's slave, inherited by the child.
	slave:    RawFd,
	/// The pipe the forked child reports a failure on (closed on `exec`).
	#[cfg(not(target_os = "linux"))]
	report:   RawFd,
	/// Room for the child's list of its descriptors.
	#[cfg(target_os = "macos")]
	listed:   Vec<libc::proc_fdinfo>,
	/// Past the highest descriptor the child may hold, for closing them one
	/// by one when it cannot list them.
	#[cfg(not(target_os = "linux"))]
	ceiling:  libc::c_int,
	/// What the child failed at: 0, or its [`Failure::encode`]d failure
	/// (shared memory: the parent reads it once the child exited).
	#[cfg(target_os = "linux")]
	failure:  AtomicU64,
	/// What the pointers point into.
	_strings: Vec<CString>,
}

impl Plan {
	/// The plan for `command` running `program` in `cwd` on the
	/// pseudoterminal `slave`.
	///
	/// # Errors
	/// When a string holds a NUL byte.
	fn new(command: &Spawn<'_>, program: &Path, cwd: &Path, slave: &OwnedFd) -> io::Result<Self> {
		let path = CString::new(program.as_os_str().as_bytes())?;
		let mut strings = Vec::with_capacity(command.args.len() + command.env.len() + 1);
		strings.push(CString::new(command.program)?);
		for arg in command.args {
			strings.push(CString::new(arg.as_str())?);
		}
		let args = strings.len();
		for (key, value) in command.env {
			let mut pair = Vec::with_capacity(key.len() + value.len() + 2);
			pair.extend_from_slice(key.as_bytes());
			pair.push(b'=');
			pair.extend_from_slice(value.as_bytes());
			strings.push(CString::new(pair)?);
		}
		let null = || ptr::null::<c_char>();
		let argv = strings[..args]
			.iter()
			.map(|s| s.as_ptr())
			.chain([null()])
			.collect();
		let script = [c"/bin/sh".as_ptr(), path.as_ptr()]
			.into_iter()
			.chain(strings[1..args].iter().map(|s| s.as_ptr()))
			.chain([null()])
			.collect();
		let envp = strings[args..]
			.iter()
			.map(|s| s.as_ptr())
			.chain([null()])
			.collect();
		Ok(Self {
			path,
			argv,
			script,
			envp,
			cwd: CString::new(cwd.as_os_str().as_bytes())?,
			limit: limit(),
			slave: slave.as_raw_fd(),
			#[cfg(not(target_os = "linux"))]
			report: -1,
			#[cfg(target_os = "macos")]
			listed: Vec::new(),
			#[cfg(not(target_os = "linux"))]
			ceiling: ceiling(),
			#[cfg(target_os = "linux")]
			failure: AtomicU64::new(0),
			_strings: strings,
		})
	}
}

/// The open-file limit programs start with: the soft limit this process
/// inherited ([`stencil_os::open_files::inherited`]) under its hard
/// limit; `None` when it never raised its own.
fn limit() -> Option<libc::rlimit> {
	let inherited = stencil_os::open_files::inherited()?;
	let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
	// SAFETY: getrlimit fills the struct the pointer names.
	if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut current) } != 0 {
		return None;
	}
	Some(libc::rlimit { rlim_cur: inherited.min(current.rlim_max), rlim_max: current.rlim_max })
}

/// Past the highest descriptor this process may hold: its soft open-file
/// limit (at most 2^20).
#[cfg(not(target_os = "linux"))]
fn ceiling() -> libc::c_int {
	let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
	// SAFETY: getrlimit fills the struct the pointer names.
	if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut current) } != 0 {
		return 1 << 16;
	}
	libc::c_int::try_from(current.rlim_cur.min(1 << 20)).unwrap_or(1 << 20)
}

/// Every signal blocked on the calling thread until dropped, which puts
/// the mask back: no handler of this process runs in the child before it
/// resets them.
struct Blocked(libc::sigset_t);

impl Blocked {
	/// Blocks every signal.
	fn all() -> Self {
		// SAFETY: sigset_t is plain data; sigfillset and pthread_sigmask
		// fill the sets the pointers name.
		unsafe {
			let mut all = std::mem::zeroed::<libc::sigset_t>();
			let mut old = std::mem::zeroed::<libc::sigset_t>();
			libc::sigfillset(&raw mut all);
			libc::pthread_sigmask(libc::SIG_SETMASK, &raw const all, &raw mut old);
			Self(old)
		}
	}
}

impl Drop for Blocked {
	fn drop(&mut self) {
		// SAFETY: restores the mask `all` saved.
		unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const self.0, ptr::null_mut()) };
	}
}

/// Signals there are (numbered from 1).
#[cfg(target_os = "linux")]
const SIGNALS: libc::c_int = 65;
/// Signals there are (numbered from 1).
#[cfg(not(target_os = "linux"))]
const SIGNALS: libc::c_int = 32;

/// The child's side, from the fork (or clone) to `exec`; returns only when
/// a step failed.
///
/// # Safety
/// Runs in the child before `exec`: `plan` was prepared before it started,
/// and on Linux the parent's thread waits, sharing the memory.
unsafe fn prepare(plan: &mut Plan) -> Failure {
	// SAFETY: system calls on the prepared plan's strings and descriptors,
	// valid for the child's run; no allocation, no locks.
	unsafe {
		for signal in 1..SIGNALS {
			libc::signal(signal, libc::SIG_DFL);
		}
		let mut none = std::mem::zeroed::<libc::sigset_t>();
		libc::sigemptyset(&raw mut none);
		libc::sigprocmask(libc::SIG_SETMASK, &raw const none, ptr::null_mut());
		if libc::setsid() == -1 {
			return Failure::now(Step::Session);
		}
		let tty = plan.slave;
		#[cfg(any(target_os = "linux", target_os = "android"))]
		let controlling = libc::ioctl(tty, libc::TIOCSCTTY, 0);
		#[cfg(not(any(target_os = "linux", target_os = "android")))]
		let controlling = libc::ioctl(tty, libc::c_ulong::from(libc::TIOCSCTTY), 0);
		if controlling == -1 {
			return Failure::now(Step::Terminal);
		}
		for stream in 0..3 {
			// dup2 clears close-on-exec unless source and destination are
			// the same descriptor (possible if the parent had closed stdio).
			if libc::dup2(tty, stream) == -1
				|| (tty == stream && libc::fcntl(stream, libc::F_SETFD, 0) == -1)
			{
				return Failure::now(Step::Streams);
			}
		}
		if tty > 2 {
			libc::close(tty);
		}
		// Do this before lowering the file limit: the fallback needs a
		// slot for its directory, normally the one the slave just freed.
		#[cfg(target_os = "linux")]
		if let Err(failure) = close_inherited() {
			return failure;
		}
		if libc::chdir(plan.cwd.as_ptr()) == -1 {
			return Failure::now(Step::Directory);
		}
		if let Some(limit) = &plan.limit
			&& libc::setrlimit(libc::RLIMIT_NOFILE, limit) == -1
		{
			return Failure::now(Step::Limit);
		}
		#[cfg(not(target_os = "linux"))]
		close_descriptors(plan);
		libc::execve(plan.path.as_ptr(), plan.argv.as_ptr(), plan.envp.as_ptr());
		if io::Error::last_os_error().raw_os_error() == Some(libc::ENOEXEC) {
			libc::execve(c"/bin/sh".as_ptr(), plan.script.as_ptr(), plan.envp.as_ptr());
		}
		Failure::now(Step::Exec)
	}
}

/// Closes all descriptors above the standard streams. If `close_range` is
/// unavailable or rejected, enumerate `/proc/self/fd`. Fail if neither
/// method works; not every descriptor may be marked close-on-exec.
///
/// # Safety
/// Only in the cloned child before `exec`, with a private descriptor table.
#[cfg(target_os = "linux")]
unsafe fn close_inherited() -> Result<(), Failure> {
	// SAFETY: all closes are on the child's own table. `getdents64` fills at
	// most the given buffer and returns whole records.
	unsafe {
		if libc::syscall(libc::SYS_close_range, 3u32, libc::c_uint::MAX, 0u32) == 0 {
			return Ok(());
		}
		let dir = libc::open(
			c"/proc/self/fd".as_ptr(),
			libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
		);
		if dir == -1 {
			return Err(Failure::now(Step::Descriptors));
		}
		// 8-byte aligned, as `linux_dirent64` records are.
		let mut buf = [0u64; 512];
		let result = 'listing: loop {
			let read = libc::syscall(
				libc::SYS_getdents64,
				dir,
				buf.as_mut_ptr().cast::<c_void>(),
				std::mem::size_of_val(&buf),
			);
			let Ok(read) = usize::try_from(read) else {
				if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
					continue;
				}
				break Err(Failure::now(Step::Descriptors));
			};
			if read == 0 {
				break Ok(());
			}
			let bytes = std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), read);
			let mut at = 0;
			// A record: inode (8), offset (8), length (2), type (1), name.
			while at < read {
				let length = usize::from(u16::from_ne_bytes([bytes[at + 16], bytes[at + 17]]));
				let mut fd: libc::c_int = 0;
				for &byte in &bytes[at + 19..at + length] {
					if !byte.is_ascii_digit() {
						break;
					}
					fd = fd
						.saturating_mul(10)
						.saturating_add(libc::c_int::from(byte - b'0'));
				}
				// Procfs resumes by descriptor number, so closing entries
				// already returned does not skip later ones.
				if fd > 2 && fd != dir && libc::close(fd) == -1 {
					break 'listing Err(Failure::now(Step::Descriptors));
				}
				at += length;
			}
		};
		let closed = libc::close(dir);
		result?;
		if closed == -1 {
			return Err(Failure::now(Step::Descriptors));
		}
		Ok(())
	}
}

/// Closes every descriptor above the standard three but the report pipe.
///
/// # Safety
/// Only in the forked child before `exec`.
#[cfg(not(target_os = "linux"))]
unsafe fn close_descriptors(plan: &mut Plan) {
	// SAFETY: `proc_pidinfo` fills the room the plan reserved at most to its
	// size; `close` on descriptor numbers.
	unsafe {
		#[cfg(target_os = "macos")]
		{
			let entry = std::mem::size_of::<libc::proc_fdinfo>();
			let room = plan.listed.capacity() * entry;
			if let Ok(size) = libc::c_int::try_from(room) {
				let filled = libc::proc_pidinfo(
					libc::getpid(),
					libc::PROC_PIDLISTFDS,
					0,
					plan.listed.as_mut_ptr().cast(),
					size,
				);
				// A full buffer may have left some out.
				if let Ok(filled) = usize::try_from(filled)
					&& filled > 0
					&& filled < room
				{
					let listed = std::slice::from_raw_parts(plan.listed.as_ptr(), filled / entry);
					for info in listed {
						if info.proc_fd > 2 && info.proc_fd != plan.report {
							libc::close(info.proc_fd);
						}
					}
					return;
				}
			}
		}
		for fd in 3..plan.ceiling {
			if fd != plan.report {
				libc::close(fd);
			}
		}
	}
}

/// Starts the child (Linux): a clone sharing memory until it execs, while
/// this thread waits. Its descriptor table is private from the start.
///
/// # Errors
/// When no process can be created, or the child failed a step.
#[cfg(target_os = "linux")]
fn launch(plan: &mut Plan) -> Result<libc::pid_t, String> {
	/// The child's entry: prepares, execs, or reports and exits.
	extern "C" fn entry(plan: *mut c_void) -> libc::c_int {
		// SAFETY: `launch` passes its plan, which outlives the child's run
		// and nothing else touches meanwhile: the parent's thread waits
		// until the child execs or exits.
		let plan = unsafe { &mut *plan.cast::<Plan>() };
		// SAFETY: this is the cloned child before `exec`.
		let failure = unsafe { prepare(plan) };
		plan
			.failure
			.store(u64::from_le_bytes(failure.encode()), Ordering::SeqCst);
		// SAFETY: ends the child without running anything of this process.
		unsafe { libc::_exit(127) }
	}

	let failed = |e: io::Error| format!("cannot start a process: {e}");
	let stack = Stack::new().map_err(failed)?;
	let pid = {
		let _blocked = Blocked::all();
		// SAFETY: `entry` runs on `stack` (alive until the child execs or
		// exits, which `CLONE_VFORK` waits for). The caller does not touch
		// `plan` until then, and the child has its own descriptor table.
		match unsafe {
			libc::clone(
				entry,
				stack.top(),
				libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
				ptr::from_mut(plan).cast(),
			)
		} {
			-1 => Err(io::Error::last_os_error()),
			pid => Ok(pid),
		}
	}
	.map_err(failed)?;
	match plan.failure.load(Ordering::SeqCst) {
		0 => Ok(pid),
		packed => {
			reap(pid);
			Err(Failure::decode(packed.to_le_bytes()).reason(plan))
		},
	}
}

/// The child's stack (Linux): mapped, with a guard page below it.
#[cfg(target_os = "linux")]
struct Stack {
	/// The mapping's start (the guard page).
	base: *mut c_void,
	/// The mapping's length.
	len:  usize,
}

#[cfg(target_os = "linux")]
impl Stack {
	/// The usable size: the child's frames take a few kilobytes.
	const SIZE: usize = 64 * 1024;

	/// Maps a stack.
	///
	/// # Errors
	/// When the memory cannot be mapped or guarded.
	fn new() -> io::Result<Self> {
		// SAFETY: sysconf only reads a system setting.
		let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
		let len = Self::SIZE + page;
		// SAFETY: a fresh private anonymous mapping nothing else uses.
		let base = unsafe {
			libc::mmap(
				ptr::null_mut(),
				len,
				libc::PROT_READ | libc::PROT_WRITE,
				libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
				-1,
				0,
			)
		};
		if base == libc::MAP_FAILED {
			return Err(io::Error::last_os_error());
		}
		let stack = Self { base, len };
		// SAFETY: the mapping's first page, which this value owns.
		if unsafe { libc::mprotect(base, page, libc::PROT_NONE) } != 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(stack)
	}

	/// The stack's top (it grows down), page-aligned.
	const fn top(&self) -> *mut c_void {
		self.base.wrapping_byte_add(self.len)
	}
}

#[cfg(target_os = "linux")]
impl Drop for Stack {
	fn drop(&mut self) {
		// SAFETY: unmaps the mapping this value made; the child that ran on
		// it has exec'd or exited.
		unsafe { libc::munmap(self.base, self.len) };
	}
}

/// Starts the child elsewhere: a fork that reports a failed step on a
/// close-on-exec pipe.
///
/// # Errors
/// When no process can be created, or the child failed a step.
#[cfg(not(target_os = "linux"))]
fn launch(plan: &mut Plan) -> Result<libc::pid_t, String> {
	let failed = |e: io::Error| format!("cannot start a process: {e}");
	let (mut reported, writer) = std::io::pipe().map_err(failed)?;
	// Above the standard three, which the child replaces; the parent keeps
	// no other copy, so the read ends when the child execs or exits.
	// SAFETY: duplicates the open write end onto a fresh descriptor (closed
	// on `exec`) this function owns.
	let report = match unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) } {
		-1 => return Err(failed(io::Error::last_os_error())),
		// SAFETY: as above: a fresh descriptor nothing else owns.
		fd => unsafe { OwnedFd::from_raw_fd(fd) },
	};
	drop(writer);
	plan.report = report.as_raw_fd();
	#[cfg(target_os = "macos")]
	{
		// SAFETY: with no buffer, `proc_pidinfo` returns the size the list
		// of this process's descriptors needs.
		let needed = unsafe {
			libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0)
		};
		let entries = usize::try_from(needed).unwrap_or(0) / std::mem::size_of::<libc::proc_fdinfo>();
		// Room for twice as many as are open now.
		plan.listed = Vec::with_capacity(entries * 2 + 64);
	}
	let pid = {
		let _blocked = Blocked::all();
		// SAFETY: the child only runs `prepare` (system calls on the plan)
		// and writes to the report pipe before it execs or exits.
		match unsafe { libc::fork() } {
			-1 => Err(io::Error::last_os_error()),
			0 => {
				// SAFETY: this is the forked child before `exec`.
				let failure = unsafe { prepare(plan) };
				let bytes = failure.encode();
				// SAFETY: writes the failure to the report pipe and exits
				// without running anything of this process.
				unsafe {
					libc::write(plan.report, bytes.as_ptr().cast(), bytes.len());
					libc::_exit(127);
				}
			},
			pid => Ok(pid),
		}
	};
	drop(report);
	let pid = pid.map_err(failed)?;
	let mut bytes = [0; 8];
	let mut read = 0;
	while read < bytes.len() {
		match reported.read(&mut bytes[read..]) {
			Ok(0) => break,
			Ok(n) => read += n,
			Err(e) if e.kind() == io::ErrorKind::Interrupted => {},
			Err(_) => break,
		}
	}
	if read < bytes.len() {
		return Ok(pid);
	}
	reap(pid);
	Err(Failure::decode(bytes).reason(plan))
}

/// Waits for the child `pid`, which failed before `exec`.
fn reap(pid: libc::pid_t) {
	let mut status = 0;
	// SAFETY: waits on this process's own child; `status` outlives the call.
	while unsafe { libc::waitpid(pid, &raw mut status, 0) } == -1
		&& io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
	{}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The directory can go or be locked between [`directory`]'s check and
	/// the child's `chdir`: the error then says which one it was.
	#[test]
	fn a_directory_that_cannot_be_entered_is_named_in_the_error() {
		let gone = Path::new("/nonexistent-directory");
		let (_master, slave) = open(80, 24).expect("a pseudoterminal");
		let command = Spawn {
			program: "/bin/sh",
			args:    &[],
			cwd:     gone,
			env:     &[],
			cols:    80,
			rows:    24,
		};
		let mut plan = Plan::new(&command, Path::new("/bin/sh"), gone, &slave).expect("a plan");
		let error = launch(&mut plan).expect_err("no such directory");
		assert!(error.contains("/nonexistent-directory: "), "{error}");
	}
}
