//! The process macOS holds responsible for another.
//!
//! The responsible process is the one whose privacy permissions (System
//! Settings › Privacy & Security: Accessibility, Full Disk Access, Local
//! Network, …) the system checks when that other asks.
//!
//! A process inherits its parent's responsible process, so a shell a
//! terminal starts, and every program run in it, asks as the terminal app.
//! Once the responsible process exits, the processes it was responsible for
//! (and those they start) answer for themselves: a program run in a shell
//! that a since-exited Tern window started is no longer Tern to the system
//! and lacks every permission granted to Tern. [`disclaim`] starts a
//! process responsible for itself, as launchd and Launch Services start
//! apps: running an app bundle's executable, it holds that app's
//! permissions however its starter fares, and so do the programs it starts.
//!
//! A program on a network volume is never disclaimed: responsible for
//! itself, it needs Files & Folders › Network Volumes of its own just to
//! load, and macOS stops it on a prompt for that, again for every unsigned
//! build (a development build in a network-mounted checkout). It runs as
//! its starter instead, which reached that volume already.

use std::{
	ffi::{CString, OsStr, c_char, c_int},
	io,
	os::unix::{ffi::OsStrExt as _, process::CommandExt as _},
	path::Path,
	process::Command,
	ptr,
};

unsafe extern "C" {
	/// libSystem's `responsibility_spawnattrs_setdisclaim` (libquarantine,
	/// private; Chromium, LLDB and Qt Creator start processes with it): a
	/// `posix_spawn` given `attr` starts a process responsible for itself
	/// when `disclaim` is nonzero. 0 on success, else an error number.
	fn responsibility_spawnattrs_setdisclaim(
		attr: *mut libc::posix_spawnattr_t,
		disclaim: c_int,
	) -> c_int;
}

/// Has `command` start a process responsible for itself, not for this
/// process's responsible process ([module docs](self)); leaves `command`
/// as it is when its program lies on a network volume.
///
/// The child `command` forks prepares as always (working directory,
/// standard streams, process group, every other `pre_exec` hook), then runs
/// the program with `posix_spawn` (`POSIX_SPAWN_SETEXEC`, responsibility
/// disclaimed) in place of `exec`. Call it last: it takes `command`'s
/// program, arguments and environment as they are now, and its hook runs
/// after the ones added before it. The program must be a path (as
/// `std::env::current_exe` gives), not a name to look up on `PATH`;
/// `env_clear` and `arg0` are not carried over.
///
/// # Errors
/// When the program, an argument or an environment variable holds a NUL
/// byte, or the spawn attributes cannot be made. A program that does not
/// start fails `command`'s spawn, as an `exec` that fails does.
pub fn disclaim(command: &mut Command) -> io::Result<()> {
	if !local(Path::new(command.get_program())) {
		return Ok(());
	}
	let exec = Exec::new(command)?;
	// SAFETY: `Exec::run` is async-signal-safe: it reads memory allocated
	// before the fork and calls `posix_spawn`, which hands its arguments to
	// the kernel without allocating or taking locks.
	unsafe { command.pre_exec(move || exec.run()) };
	Ok(())
}

/// A pre-allocated `posix_spawn` specification that starts a detached child
/// responsible for itself ([module docs](self)).
///
/// The child has its own process group, default unmasked signals and
/// `/dev/null` on standard streams. A program on a network volume is not
/// disclaimed.
///
/// Built while normal allocation is allowed, then [`Detached::spawn`] runs
/// using only async-signal-safe system calls (no heap allocation, locks, or
/// environment reads).
pub struct Detached {
	/// `POSIX_SPAWN_SETPGROUP`, `POSIX_SPAWN_SETSIGDEF`,
	/// `POSIX_SPAWN_SETSIGMASK`, responsibility disclaimed on a local
	/// volume.
	attr:         SpawnAttr,
	/// `/dev/null` opened onto descriptors 0, 1 and 2.
	file_actions: FileActions,
	/// The program's path.
	program:      CString,
	/// The arguments and environment entries `argv` and `envp` point into.
	_strings:     Vec<CString>,
	/// The arguments, the program first; null-terminated.
	argv:         Vec<*mut c_char>,
	/// The captured environment; null-terminated.
	envp:         Vec<*mut c_char>,
}

// SAFETY: every pointer and OS handle is owned by `Detached`, built in `new`,
// and only read during `spawn`.
unsafe impl Send for Detached {}
// SAFETY: shared references only read immutable buffers and handles.
unsafe impl Sync for Detached {}

impl Detached {
	/// Prepares to spawn `program` with `args` (after `argv[0] = program`) and
	/// this process's current environment.
	///
	/// # Errors
	/// When `program`, an argument or an environment variable contains a NUL
	/// byte, or the spawn attributes or file actions cannot be initialized.
	pub fn new(program: &Path, args: &[&OsStr]) -> io::Result<Self> {
		let disclaim = c_int::from(local(program));
		let program = c_string(program.as_os_str().as_bytes())?;
		let mut strings = vec![program.clone()];
		for arg in args {
			strings.push(c_string(arg.as_bytes())?);
		}
		let arg_count = strings.len();
		for (key, value) in std::env::vars_os() {
			push_env(&mut strings, key.as_bytes(), value.as_bytes())?;
		}
		let argv = pointers(&strings[..arg_count]);
		let envp = pointers(&strings[arg_count..]);

		let mut file_actions = FileActions::new()?;
		file_actions.open_dev_null(0, libc::O_RDONLY)?;
		file_actions.open_dev_null(1, libc::O_WRONLY)?;
		file_actions.open_dev_null(2, libc::O_WRONLY)?;

		let mut attr = SpawnAttr::new()?;
		// SAFETY: `sigset_t` is plain integers and zero-initializable before
		// `sig*set`.
		let mut sig_all: libc::sigset_t = unsafe { std::mem::zeroed() };
		// SAFETY: as above.
		let mut sig_none: libc::sigset_t = unsafe { std::mem::zeroed() };
		// SAFETY: both `sigset_t`s are aligned, writable stack values.
		unsafe {
			libc::sigfillset(&raw mut sig_all);
			libc::sigemptyset(&raw mut sig_none);
		}
		let flags = (libc::POSIX_SPAWN_SETPGROUP
			| libc::POSIX_SPAWN_SETSIGDEF
			| libc::POSIX_SPAWN_SETSIGMASK) as libc::c_short;
		// SAFETY: `attr` was initialized by `SpawnAttr::new`; setters only read
		// the masks and flags.
		let results = unsafe {
			[
				libc::posix_spawnattr_setpgroup(&mut attr.0, 0),
				libc::posix_spawnattr_setsigdefault(&mut attr.0, &raw const sig_all),
				libc::posix_spawnattr_setsigmask(&mut attr.0, &raw const sig_none),
				libc::posix_spawnattr_setflags(&mut attr.0, flags),
				responsibility_spawnattrs_setdisclaim(&mut attr.0, disclaim),
			]
		};
		for err in results {
			if err != 0 {
				return Err(io::Error::from_raw_os_error(err));
			}
		}

		Ok(Self { attr, file_actions, program, _strings: strings, argv, envp })
	}

	/// Spawns the prepared child process and returns its pid. Async-signal-safe:
	/// allocates nothing and takes no locks.
	///
	/// # Errors
	/// When `posix_spawn` fails.
	pub fn spawn(&self) -> io::Result<u32> {
		let mut pid: libc::pid_t = 0;
		// SAFETY: `program`, `argv`, `envp`, `file_actions` and `attr` were
		// initialized in `new` and remain alive for `&self`.
		let error = unsafe {
			libc::posix_spawn(
				&raw mut pid,
				self.program.as_ptr(),
				&raw const self.file_actions.0,
				&raw const self.attr.0,
				self.argv.as_ptr(),
				self.envp.as_ptr(),
			)
		};
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		u32::try_from(pid).map_err(|_| io::Error::other("invalid spawned pid"))
	}
}

struct SpawnAttr(libc::posix_spawnattr_t);

// SAFETY: opaque OS handle initialized before sharing and only read in `spawn`.
unsafe impl Send for SpawnAttr {}
// SAFETY: as for `Send`: shared references only read the handle.
unsafe impl Sync for SpawnAttr {}

impl SpawnAttr {
	fn new() -> io::Result<Self> {
		let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
		// SAFETY: `attr` is valid for initialization.
		let error = unsafe { libc::posix_spawnattr_init(&mut attr) };
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		Ok(Self(attr))
	}
}

impl Drop for SpawnAttr {
	fn drop(&mut self) {
		// SAFETY: initialized in `SpawnAttr::new` and destroyed once.
		unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
	}
}

struct FileActions(libc::posix_spawn_file_actions_t);

// SAFETY: opaque OS handle initialized before sharing and only read in `spawn`.
unsafe impl Send for FileActions {}
// SAFETY: as for `Send`: shared references only read the handle.
unsafe impl Sync for FileActions {}

impl FileActions {
	fn new() -> io::Result<Self> {
		let mut fa: libc::posix_spawn_file_actions_t = ptr::null_mut();
		// SAFETY: `fa` is valid for initialization.
		let error = unsafe { libc::posix_spawn_file_actions_init(&mut fa) };
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		Ok(Self(fa))
	}

	fn open_dev_null(&mut self, fd: c_int, oflag: c_int) -> io::Result<()> {
		// SAFETY: `self.0` is initialized and `c"/dev/null"` is static
		// NUL-terminated.
		let error = unsafe {
			libc::posix_spawn_file_actions_addopen(&mut self.0, fd, c"/dev/null".as_ptr(), oflag, 0)
		};
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		Ok(())
	}
}

impl Drop for FileActions {
	fn drop(&mut self) {
		// SAFETY: initialized in `FileActions::new` and destroyed once.
		unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
	}
}

/// Whether `program` lies on a local volume (`MNT_LOCAL`); `true` when
/// `statfs` cannot tell, so the spawn fails or disclaims as it would have.
fn local(program: &Path) -> bool {
	let Ok(path) = CString::new(program.as_os_str().as_bytes()) else {
		return true;
	};
	// SAFETY: plain data that `statfs` fills; all zeros is a valid value.
	let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
	// SAFETY: `path` is NUL-terminated and `stat` is writable.
	if unsafe { libc::statfs(path.as_ptr(), &raw mut stat) } < 0 {
		return true;
	}
	stat.f_flags & libc::MNT_LOCAL as u32 != 0
}

fn c_string(bytes: &[u8]) -> io::Result<CString> {
	CString::new(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn push_env(strings: &mut Vec<CString>, key: &[u8], value: &[u8]) -> io::Result<()> {
	let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
	entry.extend_from_slice(key);
	entry.push(b'=');
	entry.extend_from_slice(value);
	strings.push(c_string(&entry)?);
	Ok(())
}

fn pointers(strings: &[CString]) -> Vec<*mut c_char> {
	strings
		.iter()
		.map(|s| s.as_ptr().cast_mut())
		.chain([ptr::null_mut()])
		.collect()
}

/// What the forked child runs in place of `exec` ([`disclaim`]), all of it
/// allocated in the parent.
struct Exec {
	/// `POSIX_SPAWN_SETEXEC`, responsibility disclaimed.
	attr:     libc::posix_spawnattr_t,
	/// The program's path.
	program:  CString,
	/// The arguments and environment entries `argv` and `envp` point into.
	_strings: Vec<CString>,
	/// The arguments, the program first; null-terminated.
	argv:     Vec<*mut c_char>,
	/// The environment, when `command` changes this process's;
	/// null-terminated. `None`: the child's own (`environ`), as `exec`
	/// would pass.
	envp:     Option<Vec<*mut c_char>>,
}

// SAFETY: the attributes and every pointer are this value's own, made in
// `Exec::new` and never written afterwards; `run` only reads them.
unsafe impl Send for Exec {}
// SAFETY: as for `Send`: shared references only read.
unsafe impl Sync for Exec {}

impl Exec {
	/// The program, arguments, environment and spawn attributes for
	/// `command`.
	fn new(command: &Command) -> io::Result<Self> {
		let program = c_string(command.get_program().as_bytes())?;
		let mut strings = vec![program.clone()];
		for arg in command.get_args() {
			strings.push(c_string(arg.as_bytes())?);
		}
		let args = strings.len();
		let changed: Vec<_> = command.get_envs().collect();
		if !changed.is_empty() {
			let kept = std::env::vars_os()
				.filter(|(key, _)| changed.iter().all(|(name, _)| key.as_os_str() != *name));
			let set = changed
				.iter()
				.filter_map(|(key, value)| Some((key.to_os_string(), (*value)?.to_os_string())));
			for (key, value) in kept.chain(set) {
				push_env(&mut strings, key.as_bytes(), value.as_bytes())?;
			}
		}
		let argv = pointers(&strings[..args]);
		let envp = (!changed.is_empty()).then(|| pointers(&strings[args..]));
		let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
		// SAFETY: `attr` is valid for the call to initialize.
		let error = unsafe { libc::posix_spawnattr_init(&mut attr) };
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		// From here `Drop` destroys the attributes.
		let mut exec = Self { attr, program, _strings: strings, argv, envp };
		// SAFETY: `exec.attr` was initialized above; the flag fits a
		// `c_short`.
		let error = unsafe {
			libc::posix_spawnattr_setflags(&mut exec.attr, libc::POSIX_SPAWN_SETEXEC as libc::c_short)
		};
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		// SAFETY: as above; the call sets a field of the attributes.
		let error = unsafe { responsibility_spawnattrs_setdisclaim(&mut exec.attr, 1) };
		if error != 0 {
			return Err(io::Error::from_raw_os_error(error));
		}
		Ok(exec)
	}

	/// Runs the program in this (the forked) process's place, responsible
	/// for itself; returns only when it cannot.
	fn run(&self) -> io::Result<()> {
		let envp = match &self.envp {
			Some(envp) => envp.as_ptr(),
			// SAFETY: `_NSGetEnviron` returns the address of `environ`, which
			// the forked child's one thread alone reads.
			None => unsafe { *libc::_NSGetEnviron() }.cast_const(),
		};
		// SAFETY: the path, `argv` and `envp` are null-terminated and alive
		// (owned by `self`); `attr` was initialized in `new`. No process id
		// is asked for, and with `POSIX_SPAWN_SETEXEC` a call that succeeds
		// does not return.
		let error = unsafe {
			libc::posix_spawn(
				ptr::null_mut(),
				self.program.as_ptr(),
				ptr::null(),
				&self.attr,
				self.argv.as_ptr(),
				envp,
			)
		};
		Err(io::Error::from_raw_os_error(error))
	}
}

impl Drop for Exec {
	fn drop(&mut self) {
		// SAFETY: `attr` was initialized in `new` and is destroyed once.
		unsafe { libc::posix_spawnattr_destroy(&mut self.attr) };
	}
}

#[cfg(test)]
mod tests {
	use std::process::{Child, Stdio};

	use super::*;

	unsafe extern "C" {
		/// libSystem's (private): the process `pid`'s responsible process.
		fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
	}

	/// The process responsible for `pid`.
	fn responsible(pid: u32) -> libc::pid_t {
		let pid = libc::pid_t::try_from(pid).expect("a process id");
		// SAFETY: a query by process id; no memory is passed.
		unsafe { responsibility_get_pid_responsible_for_pid(pid) }
	}

	/// A `sleep` that runs until killed, disclaimed or not.
	fn sleeper(disclaimed: bool) -> Child {
		let mut command = Command::new("/bin/sleep");
		command.arg("30").stdin(Stdio::null()).stdout(Stdio::null());
		if disclaimed {
			disclaim(&mut command).expect("disclaim");
		}
		command.spawn().expect("spawn /bin/sleep")
	}

	/// A disclaimed child is responsible for itself; another inherits the
	/// responsible process of its parent.
	#[test]
	fn disclaimed_child_is_its_own_responsible_process() {
		// Without a live responsible process macOS reports every child's
		// own pid. Start the comparison in a known, live root.
		const ROOT: &str = "STENCIL_TEST_RESPONSIBILITY_ROOT";
		let Some(marker) = std::env::var_os(ROOT) else {
			let dir = tempfile::tempdir().expect("test directory");
			let marker = dir.path().join("ran");
			let mut command = Command::new(std::env::current_exe().expect("test binary"));
			command
				.args([
					"--exact",
					"responsibility::tests::disclaimed_child_is_its_own_responsible_process",
				])
				.env(ROOT, &marker);
			disclaim(&mut command).expect("disclaim");
			let status = command.status().expect("start responsible parent");
			assert!(status.success(), "responsible parent exited with {status}");
			assert!(marker.exists(), "the child ran the comparison");
			return;
		};
		let mut plain = sleeper(false);
		let mut own = sleeper(true);
		let own_pid = libc::pid_t::try_from(own.id()).expect("a process id");
		let plain_responsible = responsible(plain.id());
		let own_responsible = responsible(own.id());
		// This process, unless it runs from a volume `disclaim` leaves alone.
		let parent = responsible(std::process::id());
		let _ = plain.kill();
		let _ = own.kill();
		let _ = plain.wait();
		let _ = own.wait();

		assert_eq!(plain_responsible, parent);
		assert_eq!(own_responsible, own_pid);
		std::fs::File::create_new(marker).expect("record comparison");
	}

	/// The program gets `command`'s arguments, standard streams and
	/// environment changes, and the rest of this process's environment.
	#[test]
	#[expect(clippy::literal_string_with_formatting_args, reason = "shell parameter expansions")]
	fn disclaimed_child_gets_arguments_and_environment() {
		let mut command = Command::new("/bin/sh");
		command
			.args([
				"-c",
				r#"printf '%s|%s|%s|%s' "$1" "$STENCIL_PROBE" "${PATH:+kept}" "${HOME-gone}""#,
				"sh",
				"one two",
			])
			.env("STENCIL_PROBE", "set")
			.env_remove("HOME")
			.stdout(Stdio::piped());
		disclaim(&mut command).expect("disclaim");
		let output = command.output().expect("run /bin/sh");
		assert!(output.status.success());
		assert_eq!(String::from_utf8_lossy(&output.stdout), "one two|set|kept|gone");
	}

	/// A program that cannot start fails the spawn, as `exec` would.
	#[test]
	fn missing_program_fails_the_spawn() {
		let mut command = Command::new("/nonexistent/stencil-probe");
		disclaim(&mut command).expect("disclaim");
		let error = command.spawn().expect_err("no such program");
		assert_eq!(error.kind(), io::ErrorKind::NotFound);
	}

	/// [`Detached`] spawns a disclaimed child in its own process group.
	#[test]
	fn detached_spawn_is_disclaimed_in_its_own_group() {
		let spawn =
			Detached::new(Path::new("/bin/sleep"), &[OsStr::new("30")]).expect("build detached spawn");
		let pid = spawn.spawn().expect("spawn /bin/sleep");
		let pid_i32 = libc::pid_t::try_from(pid).expect("pid fits");
		// SAFETY: inspecting and signaling the child we just spawned.
		let pgid = unsafe { libc::getpgid(pid_i32) };
		let resp = responsible(pid);
		// SAFETY: killing and reaping the child we just spawned.
		unsafe {
			libc::kill(pid_i32, libc::SIGKILL);
			libc::waitpid(pid_i32, ptr::null_mut(), 0);
		}
		assert_eq!(pgid, pid_i32);
		assert_eq!(resp, pid_i32);
	}
}
