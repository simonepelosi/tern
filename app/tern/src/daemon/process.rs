//! What the system says about a pane's processes ([`super::wire::Proc`]):
//! name, arguments, environment, executable and working directory by
//! process id, read from `libproc` and `sysctl` on macOS, from `/proc` on
//! Linux and from the process's own memory on Windows.

use stencil_term::Terminal;

use super::wire::Proc;

/// Processes `pids`: each one's name, arguments and working directory as far
/// as they are readable; `None` for one that does not exist (any more).
#[cfg(not(windows))]
pub(super) fn describe<const N: usize>(pids: [Option<u32>; N]) -> [Option<Proc>; N] {
	let _span = tracing::debug_span!("process_snapshot", ?pids).entered();
	pids.map(|pid| {
		let pid = pid?;
		let name = name(pid)?;
		Some(Proc { pid, name, argv: argv(pid).unwrap_or_default(), cwd: cwd(pid) })
	})
}

/// Processes `pids`: each one's name, arguments and working directory as far
/// as they are readable; `None` for one that does not exist (any more). One
/// snapshot of the system's processes answers for all of them.
#[cfg(windows)]
pub(super) fn describe<const N: usize>(pids: [Option<u32>; N]) -> [Option<Proc>; N] {
	use sysinfo::UpdateKind::Always;
	let _span = tracing::debug_span!("process_snapshot", ?pids).entered();
	let kind = sysinfo::ProcessRefreshKind::nothing()
		.with_cmd(Always)
		.with_cwd(Always);
	let mut wanted: Vec<u32> = pids.into_iter().flatten().collect();
	wanted.dedup();
	let system = if wanted.is_empty() {
		None
	} else {
		snapshot(&wanted, kind)
	};
	pids.map(|pid| {
		let pid = pid?;
		let name = name(pid)?;
		let process = system
			.as_ref()
			.and_then(|s| s.process(sysinfo::Pid::from_u32(pid)));
		let argv = process.map_or_default(|p| texts(p.cmd()));
		Some(Proc { pid, name, argv, cwd: process.and_then(directory) })
	})
}

/// What a process says of itself, as far as it is readable.
#[derive(Default)]
pub(super) struct Told {
	/// Its arguments.
	pub argv:    Vec<String>,
	/// Its environment, `NAME=value` each.
	pub environ: Vec<String>,
	/// Its working directory.
	pub cwd:     Option<String>,
}

/// What process `pid` says of itself.
#[cfg(not(windows))]
pub(super) fn told(pid: u32) -> Told {
	Told { argv: argv(pid).unwrap_or_default(), environ: environ(pid), cwd: cwd(pid) }
}

/// What process `pid` says of itself, all in one read: each costs a snapshot
/// of every process on the system.
#[cfg(windows)]
pub(super) fn told(pid: u32) -> Told {
	use sysinfo::UpdateKind::Always;
	let kind = sysinfo::ProcessRefreshKind::nothing()
		.with_cmd(Always)
		.with_environ(Always)
		.with_cwd(Always);
	read(pid, kind, |process| {
		Some(Told {
			argv:    texts(process.cmd()),
			environ: texts(process.environ()),
			cwd:     directory(process),
		})
	})
	.unwrap_or_default()
}

/// Whether the process in front of a pane is found cheaply enough to follow
/// it from the daemon's loop (macOS and Linux). On Windows it takes a
/// snapshot of every process on the system: there tmux clients are looked
/// for on another thread, and where a program works is not followed.
pub(super) const FOLLOWS: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// The process doing the work in front of a terminal whose foreground
/// group `leader` leads: down from it while the process is a shell waiting
/// on a command — a `$SHELL -c 'omp; …'` that did not `exec` its command
/// stays the leader, in the directory it started in — to its one child in
/// that group (a job it put in the background with job control left it),
/// else the shell itself. `None` when a shell has several children there:
/// which one it waits on (`omp & a=$!; (cd x && exec sleep 60) & wait $a`,
/// without job control) cannot be told, and a helper's directory must not
/// pass for the command's.
pub(super) fn worker(leader: u32) -> Option<u32> {
	let group = pgid(leader);
	let mut pid = leader;
	// Bounded: a reused id could make a cycle.
	for _ in 0..8 {
		if name(pid).is_none_or(|n| super::state::Flavor::of(&n).is_none()) {
			break;
		}
		let mut front = children(pid)
			.into_iter()
			.filter(|&child| group.is_some() && pgid(child) == group);
		let Some(child) = front.next() else {
			break;
		};
		if front.next().is_some() {
			return None;
		}
		pid = child;
	}
	Some(pid)
}

/// The process doing the work in front of `term` ([`worker`]); `None` where
/// that is not read ([`FOLLOWS`]), for a terminal that runs elsewhere, and
/// when it cannot be told.
pub(super) fn front(term: &Terminal) -> Option<u32> {
	if !FOLLOWS {
		return None;
	}
	worker(u32::try_from(term.foreground_pgid()?).ok()?)
}

/// The name of the program process `pid` runs, as plugins compare it: a tmux
/// client is `tmux` everywhere, though on Linux it renames itself
/// `tmux: client`.
pub(super) fn program(pid: u32) -> Option<String> {
	let mut name = name(pid)?;
	if name.starts_with("tmux: ") {
		name.truncate("tmux".len());
	}
	Some(name)
}

/// The name of the program in front of `term` ([`front`], [`program`]).
pub(crate) fn foreground(term: &Terminal) -> Option<String> {
	front(term).and_then(program)
}

/// Every process below `pid`, each after its parent: what a daemon stuck
/// in its upgrade leaves running (`super::rescue`). Listed whole before
/// any is signaled, so that none moves to `init` unseen as its parent
/// ends.
#[cfg(unix)]
pub(super) fn descendants(pid: u32) -> Vec<u32> {
	let mut found = children(pid);
	let mut next = 0;
	while let Some(&parent) = found.get(next) {
		next += 1;
		for child in children(parent) {
			// A reused id could make a cycle.
			if child != pid && !found.contains(&child) {
				found.push(child);
			}
		}
	}
	found
}

/// Its process group (`getpgid`).
#[cfg(unix)]
fn pgid(pid: u32) -> Option<u32> {
	let pid = libc::pid_t::try_from(pid).ok()?;
	// SAFETY: `getpgid` only reads the process table; -1 when there is no
	// such process.
	let group = unsafe { libc::getpgid(pid) };
	u32::try_from(group).ok()
}

/// Elsewhere process groups are not read (nor children listed).
#[cfg(not(unix))]
const fn pgid(_pid: u32) -> Option<u32> {
	None
}

/// Its executable's name (`proc_name`).
#[cfg(target_os = "macos")]
pub(super) fn name(pid: u32) -> Option<String> {
	let pid = libc::c_int::try_from(pid).ok()?;
	let mut buf = [0u8; 256];
	// SAFETY: `buf` is valid for writes of its length, which is passed.
	let len = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
	let len = usize::try_from(len).ok().filter(|&n| n > 0)?;
	Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// Its arguments ([`procargs`]).
#[cfg(target_os = "macos")]
pub(super) fn argv(pid: u32) -> Option<Vec<String>> {
	procargs(pid).map(|(argv, _)| argv)
}

/// Its environment, `NAME=value` each ([`procargs`]; empty when
/// unreadable: another user's process). The macOS sandbox reads it too, for
/// its tab's mark.
#[cfg(target_os = "macos")]
pub fn environ(pid: u32) -> Vec<String> {
	procargs(pid).map_or_default(|(_, env)| env)
}

/// Its executable's path (`proc_pidpath`).
#[cfg(target_os = "macos")]
pub(super) fn exe(pid: u32) -> Option<std::path::PathBuf> {
	let pid = libc::c_int::try_from(pid).ok()?;
	let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
	// SAFETY: `buf` is valid for writes of its length, which is passed.
	let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
	let len = usize::try_from(len).ok().filter(|&n| n > 0)?;
	buf.truncate(len);
	Some(std::path::PathBuf::from(String::from_utf8_lossy_owned(buf)))
}

/// Whether process `pid` runs an older build than `program` holds now: it
/// started before the program file was made (an update makes a new one,
/// the old bundle renamed aside and later deleted). Becoming another build
/// in place (`exec`) keeps the process's start.
#[cfg(target_os = "macos")]
pub(super) fn runs_replaced(pid: u32, program: &std::path::Path) -> bool {
	let Ok(made) = std::fs::metadata(program).and_then(|m| m.created()) else {
		return false;
	};
	let Some(info) = stencil_os::process::bsd_info(pid) else {
		return false;
	};
	let started = std::time::UNIX_EPOCH
		+ std::time::Duration::from_secs(info.pbi_start_tvsec)
		+ std::time::Duration::from_micros(info.pbi_start_tvusec);
	started < made
}

/// Whether process `pid` holds another code identity than `program` as
/// installed now, which macOS privacy (TCC, Local Network) holds against
/// the programs it starts: it runs another executable file (one an update
/// set aside, another copy, or one deleted since: a running process's
/// executable then has no path, and an update deletes the bundle it
/// replaced), or it started before `program` was made ([`runs_replaced`]:
/// becoming it in place since keeps the process's launch-time identity).
#[cfg(target_os = "macos")]
pub(super) fn runs_other_identity(pid: u32, program: &std::path::Path) -> bool {
	let real =
		|path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
	let other = match exe(pid) {
		Some(exe) => real(&exe) != real(program),
		None => stencil_os::process::bsd_info(pid).is_some(),
	};
	other || runs_replaced(pid, program)
}

/// Cached `KERN_ARGMAX` ceiling for `KERN_PROCARGS2` reads on macOS.
#[cfg(target_os = "macos")]
static ARGMAX: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
	let mut max: libc::c_int = 0;
	let mut len = std::mem::size_of::<libc::c_int>();
	let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
	// SAFETY: `mib` names a readable integer, written into `max` of `len`
	// bytes.
	let rc = unsafe {
		libc::sysctl(
			mib.as_mut_ptr(),
			2,
			(&raw mut max).cast(),
			&raw mut len,
			std::ptr::null_mut(),
			0,
		)
	};
	if rc == 0 {
		usize::try_from(max).unwrap_or(256 * 1024).max(8192)
	} else {
		256 * 1024
	}
});

/// Initial buffer size for `KERN_PROCARGS2` reads before growing towards
/// [`ARGMAX`].
#[cfg(target_os = "macos")]
const PROCARGS_INIT: usize = 8192;

/// Its arguments and environment from `KERN_PROCARGS2` ([`split_procargs`]).
/// A buffer shorter than the process's argument area is not refused
/// (`ENOMEM`): the kernel fills it with the area's last bytes, the argument
/// count and arguments cut off. So an answer that fills the buffer is read
/// again into one a byte longer than the size the kernel asks for.
#[cfg(target_os = "macos")]
fn procargs(pid: u32) -> Option<(Vec<String>, Vec<String>)> {
	std::thread_local! {
		static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
	}
	let pid = libc::c_int::try_from(pid).ok()?;
	let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
	BUF.with(|cell| {
		let mut buf = cell.borrow_mut();
		if buf.len() < PROCARGS_INIT {
			buf.resize(PROCARGS_INIT, 0);
		}
		loop {
			let mut len = buf.len();
			// SAFETY: `buf` is valid for writes of `len` bytes; the kernel writes
			// at most that many and stores the count in `len`.
			let rc = unsafe {
				libc::sysctl(
					mib.as_mut_ptr(),
					3,
					buf.as_mut_ptr().cast(),
					&raw mut len,
					std::ptr::null_mut(),
					0,
				)
			};
			if rc != 0 {
				return None;
			}
			let argmax = *ARGMAX;
			if len < buf.len() || buf.len() >= argmax {
				return split_procargs(&buf[..len.min(buf.len())]);
			}
			let mut need = 0;
			// SAFETY: without a buffer the kernel only stores the size of the
			// whole answer in `need`.
			let rc = unsafe {
				libc::sysctl(
					mib.as_mut_ptr(),
					3,
					std::ptr::null_mut(),
					&raw mut need,
					std::ptr::null_mut(),
					0,
				)
			};
			if rc != 0 {
				return None;
			}
			// Longer than any whole answer, so a full one is cut (the process
			// became one with more arguments since the size was asked).
			let longer = need.saturating_add(1).clamp(buf.len() + 1, argmax);
			buf.resize(longer, 0);
		}
	})
}

/// A `KERN_PROCARGS2` answer's arguments and environment: the argument
/// count, the executable path, the NULs padding it, the arguments, then
/// the environment up to an empty string, each NUL-terminated.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
fn split_procargs(buf: &[u8]) -> Option<(Vec<String>, Vec<String>)> {
	let (&argc, rest) = buf.split_first_chunk()?;
	let argc = usize::try_from(i32::from_ne_bytes(argc)).ok()?;
	// Skip the executable path and the NULs padding it.
	let path_end = rest.iter().position(|&b| b == 0)?;
	let start = rest[path_end..].iter().position(|&b| b != 0)? + path_end;
	let mut strings = rest[start..]
		.split(|&b| b == 0)
		.map(|s| String::from_utf8_lossy(s).into_owned());
	let argv = strings.by_ref().take(argc).collect();
	let env = strings.take_while(|s| !s.is_empty()).collect();
	Some((argv, env))
}

/// Its working directory (`PROC_PIDVNODEPATHINFO`).
#[cfg(target_os = "macos")]
pub(super) fn cwd(pid: u32) -> Option<String> {
	let pid = libc::c_int::try_from(pid).ok()?;
	// SAFETY: the struct is plain data, valid all zeroes.
	let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
	let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
	// SAFETY: `info` is valid for writes of `size` bytes.
	let written = unsafe {
		libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut info).cast(), size)
	};
	if written != size {
		return None;
	}
	let path = &info.pvi_cdir.vip_path;
	// SAFETY: the path is `MAXPATHLEN` contiguous bytes (libc spells the
	// array as 32 rows of 32).
	let bytes = unsafe {
		std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), std::mem::size_of_val(path))
	};
	let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
	(end > 0).then(|| String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// Its children (the first 64, [`stencil_os::process::children`]).
#[cfg(target_os = "macos")]
fn children(pid: u32) -> Vec<u32> {
	stencil_os::process::children(pid, &mut [0; 64]).collect()
}

/// Its name (`/proc/PID/comm`).
#[cfg(target_os = "linux")]
pub(super) fn name(pid: u32) -> Option<String> {
	let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
	Some(comm.trim_end_matches('\n').to_owned())
}

/// Its arguments (`/proc/PID/cmdline`, NUL-separated).
#[cfg(target_os = "linux")]
pub(super) fn argv(pid: u32) -> Option<Vec<String>> {
	let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
	let cmdline = cmdline.strip_suffix(&[0]).unwrap_or(&cmdline);
	if cmdline.is_empty() {
		return Some(Vec::new());
	}
	Some(
		cmdline
			.split(|&b| b == 0)
			.map(|arg| String::from_utf8_lossy(arg).into_owned())
			.collect(),
	)
}

/// Its environment, `NAME=value` each (`/proc/PID/environ`; empty when
/// unreadable: another user's process).
#[cfg(target_os = "linux")]
pub(super) fn environ(pid: u32) -> Vec<String> {
	let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
		return Vec::new();
	};
	environ
		.split(|&b| b == 0)
		.filter(|s| !s.is_empty())
		.map(|s| String::from_utf8_lossy(s).into_owned())
		.collect()
}

/// Its executable (`/proc/PID/exe`, which runs even when the file it
/// started from was replaced since).
#[cfg(target_os = "linux")]
pub(super) fn exe(pid: u32) -> Option<std::path::PathBuf> {
	let link = std::path::PathBuf::from(format!("/proc/{pid}/exe"));
	std::fs::read_link(&link).ok().map(|_| link)
}

/// Its working directory (`/proc/PID/cwd`).
#[cfg(target_os = "linux")]
pub(super) fn cwd(pid: u32) -> Option<String> {
	let dir = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
	Some(dir.to_string_lossy().into_owned())
}

/// Its children (`/proc/PID/task/PID/children`; without
/// `CONFIG_PROC_CHILDREN`, the processes whose `/proc/N/stat` names it
/// their parent).
#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
	if let Ok(list) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
		return list
			.split_whitespace()
			.filter_map(|p| p.parse().ok())
			.collect();
	}
	let Ok(entries) = std::fs::read_dir("/proc") else {
		return Vec::new();
	};
	entries
		.flatten()
		.filter_map(|entry| {
			let child: u32 = entry.file_name().to_str()?.parse().ok()?;
			let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
			// `PID (COMM) STATE PPID …`: the name may hold spaces and `)`.
			let parent: u32 = stat
				.rsplit_once(')')?
				.1
				.split_whitespace()
				.nth(1)?
				.parse()
				.ok()?;
			(parent == pid).then_some(child)
		})
		.collect()
}

/// Its executable's file name.
#[cfg(windows)]
pub(super) fn name(pid: u32) -> Option<String> {
	Some(exe(pid)?.file_name()?.to_string_lossy().into_owned())
}

/// Its executable's path (`QueryFullProcessImageNameW`).
#[cfg(windows)]
pub(super) fn exe(pid: u32) -> Option<std::path::PathBuf> {
	use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

	use windows_sys::Win32::System::Threading::{
		OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
		QueryFullProcessImageNameW,
	};
	// SAFETY: opens a query-only handle; checked below.
	let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
	if process.is_null() {
		return None;
	}
	// SAFETY: a fresh handle nothing else owns.
	let process = unsafe { OwnedHandle::from_raw_handle(process) };
	let mut buf = [0u16; 1024];
	let mut len = buf.len() as u32;
	// SAFETY: `buf` holds `len` UTF-16 units; `len` receives how many were
	// written.
	let ok = unsafe {
		QueryFullProcessImageNameW(
			process.as_raw_handle(),
			PROCESS_NAME_WIN32,
			buf.as_mut_ptr(),
			&raw mut len,
		)
	};
	if ok == 0 {
		return None;
	}
	Some(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

/// What `kind` names of process `pid`, read from its memory; `None` when
/// it is gone.
#[cfg(windows)]
fn read<T>(
	pid: u32,
	kind: sysinfo::ProcessRefreshKind,
	take: impl FnOnce(&sysinfo::Process) -> Option<T>,
) -> Option<T> {
	take(snapshot(&[pid], kind)?.process(sysinfo::Pid::from_u32(pid))?)
}

/// What `kind` names of processes `pids`, read from their memory after one
/// snapshot of every process on the system.
#[cfg(windows)]
fn snapshot(pids: &[u32], kind: sysinfo::ProcessRefreshKind) -> Option<sysinfo::System> {
	let pids: Vec<_> = pids.iter().copied().map(sysinfo::Pid::from_u32).collect();
	let mut system = sysinfo::System::new().ok()?;
	system.refresh_processes_specifics(sysinfo::ProcessesToUpdate::Some(&pids), false, kind);
	Some(system)
}

/// The working directory `process` told, without the separator Windows ends
/// it with.
#[cfg(windows)]
fn directory(process: &sysinfo::Process) -> Option<String> {
	let dir: std::path::PathBuf = process.cwd()?.components().collect();
	Some(dir.to_string_lossy().into_owned())
}

/// `strings` as text.
#[cfg(windows)]
fn texts(strings: &[std::ffi::OsString]) -> Vec<String> {
	strings
		.iter()
		.map(|s| s.to_string_lossy().into_owned())
		.collect()
}

/// Its arguments (its command line, split as programs do).
#[cfg(windows)]
pub(super) fn argv(pid: u32) -> Option<Vec<String>> {
	let kind = sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always);
	// Another user's process shows none.
	read(pid, kind, |process| Some(texts(process.cmd())).filter(|args| !args.is_empty()))
}

/// Its working directory.
#[cfg(windows)]
pub(super) fn cwd(pid: u32) -> Option<String> {
	told(pid).cwd
}

/// Elsewhere only whether it exists is known.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub(super) fn name(pid: u32) -> Option<String> {
	stencil_os::process::alive(pid).then(String::new)
}

/// Elsewhere the arguments are not read.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) const fn argv(_pid: u32) -> Option<Vec<String>> {
	None
}

/// Elsewhere the environment is not read.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) const fn environ(_pid: u32) -> Vec<String> {
	Vec::new()
}

/// Elsewhere the executable is not read.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) const fn exe(_pid: u32) -> Option<std::path::PathBuf> {
	None
}

/// Elsewhere the working directory is not read.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) const fn cwd(_pid: u32) -> Option<String> {
	None
}

/// Elsewhere children are not listed.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const fn children(_pid: u32) -> Vec<u32> {
	Vec::new()
}

/// Validated OS metadata for an OSC 7577 owning process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResumeOwner {
	/// OS-specific process start stamp for detecting pid reuse.
	pub(super) started:       Option<u64>,
	/// Working directory of the process read from the OS, if available.
	pub(super) cwd:           Option<String>,
	/// Ancestor pids from immediate parent up to (and including) the pane's
	/// initial child, for preferring ancestors over descendants on restore.
	pub(super) ancestors:     Vec<u32>,
	/// Whether the owning process is the first process on the pseudoterminal.
	pub(super) first_process: bool,
}

/// Low-level OS snapshot of a live (non-zombie) process for OSC 7577 checks.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Clone, Copy, Debug)]
struct LiveMeta {
	#[cfg(unix)]
	uid:     u32,
	#[cfg(unix)]
	ppid:    u32,
	started: u64,
	#[cfg(unix)]
	tty:     Option<u64>,
}

/// Validates that `pid` is a live process belonging to the current user and
/// associated with the pane (either `child_pid`, a descendant of `child_pid`,
/// or attached to the same controlling terminal as `child_pid`), and captures
/// its start time, ancestors, and working directory.
///
/// Returns `None` if `pid` is dead, a zombie, belongs to another user, runs in
/// a different root (chroot on Linux), or cannot be linked to this pane.
pub(super) fn validate_resume_owner(pid: u32, child_pid: Option<u32>) -> Option<ResumeOwner> {
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	{
		let meta = live_meta(pid)?;
		if meta.uid != stencil_os::user::uid() {
			return None;
		}
		// Walk parent chain up to `child_pid` (bounded against cycles).
		let mut ancestors = Vec::new();
		let mut cur = meta.ppid;
		let mut is_descendant = child_pid == Some(pid);
		for _ in 0..32 {
			if cur <= 1 || cur == pid || ancestors.contains(&cur) {
				break;
			}
			ancestors.push(cur);
			if child_pid == Some(cur) {
				is_descendant = true;
				break;
			}
			let Some(parent) = live_meta(cur) else {
				break;
			};
			cur = parent.ppid;
		}
		let same_tty = meta.tty.is_some()
			&& child_pid
				.and_then(live_meta)
				.is_some_and(|child| child.tty == meta.tty);
		if child_pid.is_some() && !is_descendant && !same_tty {
			return None;
		}
		#[cfg(target_os = "linux")]
		if let Some(child) = child_pid
			&& !same_root(pid, child)
		{
			return None;
		}
		Some(ResumeOwner {
			started: Some(meta.started),
			cwd: cwd(pid),
			ancestors,
			first_process: child_pid == Some(pid),
		})
	}
	#[cfg(windows)]
	{
		let meta = live_meta(pid)?;
		let me = stencil_os::sid::User::current().ok()?;
		let owner = stencil_os::sid::User::of_process(pid).ok()?;
		if !me.same(&owner) {
			return None;
		}
		Some(ResumeOwner {
			started:       Some(meta.started),
			cwd:           None,
			ancestors:     Vec::new(),
			first_process: child_pid == Some(pid),
		})
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	{
		if !stencil_os::process::alive(pid) {
			return None;
		}
		Some(ResumeOwner {
			started:       None,
			cwd:           None,
			ancestors:     Vec::new(),
			first_process: child_pid == Some(pid),
		})
	}
}

/// The live process's parent, where this host can inspect process ancestry.
pub(super) fn parent(pid: u32) -> Option<u32> {
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	{
		live_meta(pid).map(|meta| meta.ppid)
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux")))]
	{
		let _ = pid;
		None
	}
}

/// Process `pid`'s OS start stamp, as [`same_alive`] compares it; `None` when
/// it is gone or a zombie.
pub(super) fn started(pid: u32) -> Option<u64> {
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	{
		live_meta(pid).map(|meta| meta.started)
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	{
		let _ = pid;
		None
	}
}

/// Whether `pid` is still alive (not a zombie) and, if `started` was captured,
/// still has the same OS start stamp (detecting pid reuse).
pub(super) fn same_alive(pid: u32, started: Option<u64>) -> bool {
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	{
		let Some(meta) = live_meta(pid) else {
			return false;
		};
		started.is_none_or(|stamp| stamp == meta.started)
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	{
		let _ = started;
		stencil_os::process::alive(pid)
	}
}

/// Live process metadata on macOS via `PROC_PIDTBSDINFO`.
#[cfg(target_os = "macos")]
fn live_meta(pid: u32) -> Option<LiveMeta> {
	/// `SZOMB` (`sys/proc.h`).
	const SZOMB: u32 = 5;
	let info = stencil_os::process::bsd_info(pid)?;
	if info.pbi_status == SZOMB {
		return None;
	}
	let started = info
		.pbi_start_tvsec
		.saturating_mul(1_000_000)
		.saturating_add(info.pbi_start_tvusec);
	let tty = (info.e_tdev != 0 && info.e_tdev != u32::MAX).then_some(u64::from(info.e_tdev));
	Some(LiveMeta { uid: info.pbi_uid, ppid: info.pbi_ppid, started, tty })
}

/// Live process metadata on Linux via `/proc/<pid>/stat` and
/// `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn live_meta(pid: u32) -> Option<LiveMeta> {
	let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	let (_, after_comm) = stat.rsplit_once(')')?;
	let mut fields = after_comm.split_whitespace();
	// Field 3: state (`Z` zombie, `X`/`x` dead).
	let state = fields.next()?;
	if matches!(state, "Z" | "X" | "x") {
		return None;
	}
	// Field 4: ppid.
	let ppid: u32 = fields.next()?.parse().ok()?;
	// Skip field 5 (pgrp), 6 (session).
	fields.next()?;
	fields.next()?;
	// Field 7: tty_nr.
	let tty_nr: i64 = fields.next()?.parse().ok()?;
	// Skip fields 8..=21 (14 fields) to reach field 22 (starttime).
	let started: u64 = fields.nth(14)?.parse().ok()?;
	let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
	let uid: u32 = status
		.lines()
		.find_map(|line| line.strip_prefix("Uid:"))?
		.split_whitespace()
		// Real, effective, saved, filesystem uid: check effective uid.
		.nth(1)?
		.parse()
		.ok()?;
	let tty = u64::try_from(tty_nr).ok().filter(|&n| n != 0);
	Some(LiveMeta { uid, ppid, started, tty })
}

/// Whether `pid` and `other` share the same filesystem root
/// (`/proc/<pid>/root`) on Linux, rejecting chrooted children that kept the
/// token.
#[cfg(target_os = "linux")]
fn same_root(pid: u32, other: u32) -> bool {
	let Ok(a) = std::fs::read_link(format!("/proc/{pid}/root")) else {
		return true;
	};
	let Ok(b) = std::fs::read_link(format!("/proc/{other}/root")) else {
		return true;
	};
	a == b
}

/// Live process metadata on Windows via `OpenProcess`, `GetExitCodeProcess`,
/// and `stencil_os::process::started`.
#[cfg(windows)]
fn live_meta(pid: u32) -> Option<LiveMeta> {
	use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

	use windows_sys::Win32::System::Threading::{
		GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
	};

	/// `STILL_ACTIVE` (259).
	const STILL_ACTIVE: u32 = 259;

	// SAFETY: opens a query-only handle; checked below.
	let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
	if process.is_null() {
		return None;
	}
	// SAFETY: a fresh handle nothing else owns.
	let process = unsafe { OwnedHandle::from_raw_handle(process) };
	let mut code = 0u32;
	// SAFETY: valid handle and writable out-parameter.
	if unsafe { GetExitCodeProcess(process.as_raw_handle(), &raw mut code) } == 0
		|| code != STILL_ACTIVE
	{
		return None;
	}
	let started = stencil_os::process::started(pid)?
		.duration_since(std::time::UNIX_EPOCH)
		.ok()?;
	let micros = u64::try_from(started.as_micros()).unwrap_or(u64::MAX);
	Some(LiveMeta { started: micros })
}

/// The sole foreground job of a terminal, identified across PID reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Job {
	/// The program itself, past any waiting shell wrappers.
	pub(super) pid:     u32,
	/// Its OS start stamp.
	pub(super) started: u64,
	/// Its terminal's foreground process group.
	pub(super) group:   u32,
}

impl Job {
	/// Follows a single chain of waiting shells to the foreground program.
	/// A sibling (even in the same group) makes ownership ambiguous. A
	/// login shell must have handed its terminal to a separate job.
	pub(super) fn foreground(child: u32, group: u32, interactive: bool) -> Option<Self> {
		#[cfg(any(target_os = "macos", target_os = "linux"))]
		{
			if group <= 1 || Some(group) == pgid(std::process::id()) {
				return None;
			}
			let shell_group = pgid(child)?;
			if interactive && shell_group == group {
				return None;
			}
			let mut pid = child;
			for _ in 0..8 {
				let current = pgid(pid)?;
				if current != group && current != shell_group {
					return None;
				}
				let started = live_meta(pid)?.started;
				if super::state::Flavor::of(&name(pid)?).is_none() {
					return (current == group).then_some(Self { pid, started, group });
				}
				let [next] = *children(pid).as_slice() else {
					return None;
				};
				pid = next;
			}
			None
		}
		#[cfg(not(any(target_os = "macos", target_os = "linux")))]
		{
			let _ = (child, group, interactive);
			None
		}
	}

	/// Whether the program we resolved still runs.
	pub(super) fn alive(self) -> bool {
		same_alive(self.pid, Some(self.started))
	}

	/// Signals just the group we proved owned the terminal, never a shell's
	/// new foreground job or a replacement process with the same pid.
	pub(super) fn signal(self, force: bool) -> bool {
		#[cfg(unix)]
		{
			use stencil_os::process::{self, Signal};
			let signal = if force {
				Signal::Kill
			} else {
				Signal::Terminate
			};
			self.alive()
				&& pgid(self.pid) == Some(self.group)
				&& process::signal_group(self.group, signal).is_ok()
		}
		#[cfg(not(unix))]
		{
			let _ = force;
			false
		}
	}
}

/// Samples per-process `(pid, started, cpu_ns)` and optionally resident memory
/// (bytes) in one walk of the job's tree. A missing root sample returns `None`.
pub(super) fn tree_usage(root: u32, memory: bool) -> (Option<Vec<(u32, u64, u64)>>, u64) {
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	{
		let Some((root_started, root_cpu, mut rss)) = proc_usage(root, memory) else {
			return (None, 0);
		};
		let kids = descendants(root);
		let mut samples = Vec::with_capacity(1 + kids.len());
		samples.push((root, root_started, root_cpu));
		for pid in kids {
			if let Some((started, cpu, mem)) = proc_usage(pid, memory) {
				samples.push((pid, started, cpu));
				rss = rss.saturating_add(mem);
			}
		}
		(Some(samples), rss)
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux")))]
	{
		let _ = (root, memory);
		(None, 0)
	}
}

/// Whether the host is short of memory now: macOS's VM pressure level is
/// warning or worse; Linux's available memory is under a tenth of its total.
pub(super) fn memory_pressure_high() -> bool {
	#[cfg(target_os = "macos")]
	{
		let mut level: libc::c_int = 0;
		let mut len = std::mem::size_of::<libc::c_int>();
		// SAFETY: the name is NUL-terminated; `level` and `len` describe a
		// writable `c_int`, and no new value is set.
		let read = unsafe {
			libc::sysctlbyname(
				c"kern.memorystatus_vm_pressure_level".as_ptr(),
				(&raw mut level).cast(),
				&raw mut len,
				std::ptr::null_mut(),
				0,
			)
		};
		read == 0 && level >= 2
	}
	#[cfg(target_os = "linux")]
	{
		use std::io::Read as _;
		let mut buf = [0u8; 1024];
		let Ok(mut file) = std::fs::File::open("/proc/meminfo") else {
			return false;
		};
		let Ok(len) = file.read(&mut buf) else {
			return false;
		};
		let kib = |key: &[u8]| {
			buf[..len].split(|&b| b == b'\n').find_map(|line| {
				let rest = line.strip_prefix(key)?;
				std::str::from_utf8(rest)
					.ok()?
					.split_whitespace()
					.next()?
					.parse::<u64>()
					.ok()
			})
		};
		match (kib(b"MemTotal:"), kib(b"MemAvailable:")) {
			(Some(total), Some(available)) => total > 0 && available < total / 10,
			_ => false,
		}
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux")))]
	{
		false
	}
}

/// `pid`'s task info (`PROC_PIDTASKINFO`).
#[cfg(target_os = "macos")]
fn task_info(pid: u32) -> Option<libc::proc_taskinfo> {
	let pid = libc::c_int::try_from(pid).ok()?;
	let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
	// SAFETY: all-zero is a valid `proc_taskinfo` (plain integers).
	let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
	// SAFETY: `info` is a writable `proc_taskinfo` of `size` bytes.
	let read =
		unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size) };
	(read == size).then_some(info)
}

/// `pid`'s `(started, cpu_ns, rss_bytes)`, reading `PROC_PIDTASKINFO` once.
#[cfg(target_os = "macos")]
fn proc_usage(pid: u32, memory: bool) -> Option<(u64, u64, u64)> {
	let started = live_meta(pid)?.started;
	let info = task_info(pid)?;
	let ticks = info.pti_total_user.saturating_add(info.pti_total_system);
	let (numer, denom) = *MACH_TIMEBASE;
	let cpu = u64::try_from(u128::from(ticks) * u128::from(numer) / u128::from(denom)).ok()?;
	let rss = if memory { info.pti_resident_size } else { 0 };
	Some((started, cpu, rss))
}

/// The Mach tick's length as nanoseconds = ticks × `.0` / `.1`.
#[cfg(target_os = "macos")]
static MACH_TIMEBASE: std::sync::LazyLock<(u64, u64)> = std::sync::LazyLock::new(mach_timebase);

/// Reads the Mach timebase.
#[cfg(target_os = "macos")]
#[expect(deprecated, reason = "libc points at the mach2 crate for this one call")]
fn mach_timebase() -> (u64, u64) {
	let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
	// SAFETY: fills the record it is given.
	let read = unsafe { libc::mach_timebase_info(&raw mut info) };
	if read == 0 && info.denom != 0 {
		(u64::from(info.numer), u64::from(info.denom))
	} else {
		(1, 1)
	}
}

/// `pid`'s resident memory in bytes (`/proc/<pid>/statm`'s pages).
#[cfg(target_os = "linux")]
fn rss_bytes(pid: u32) -> Option<u64> {
	let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
	let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
	// SAFETY: `sysconf` only reads a system constant.
	let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
	Some(pages.saturating_mul(page))
}

/// `pid`'s `(started, cpu_ns, rss_bytes)`, reading `/proc/<pid>/stat` once.
#[cfg(target_os = "linux")]
fn proc_usage(pid: u32, memory: bool) -> Option<(u64, u64, u64)> {
	let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	// Fields after the parenthesized name, which may hold spaces: state is
	// field 0 (overall 3), utime 11 (14), stime 12 (15), starttime 19 (22).
	let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
	if fields.next()? == "Z" {
		return None;
	}
	let user: u64 = fields.nth(10)?.parse().ok()?;
	let system: u64 = fields.next()?.parse().ok()?;
	let started: u64 = fields.nth(6)?.parse().ok()?;
	// SAFETY: `sysconf` only reads a system constant.
	let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
		.ok()
		.filter(|&hz| hz > 0)?;
	let cpu = user.saturating_add(system).saturating_mul(1_000_000_000) / hz;
	let rss = if memory {
		rss_bytes(pid).unwrap_or(0)
	} else {
		0
	};
	Some((started, cpu, rss))
}

// These run Unix programs.
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
	use super::*;

	/// Set on the copy of the test binary that
	/// [`a_process_whose_executable_was_deleted_holds_another_identity`]
	/// runs: there the test only waits (macOS kills a copy of a system
	/// program such as `/bin/sleep`).
	#[cfg(target_os = "macos")]
	const WAITING_CHILD_ENV: &str = "TERN_TEST_WAITING_CHILD";

	/// A process whose executable was deleted (an update deletes the bundle
	/// it replaced) holds another identity than the program installed now,
	/// though it started after that one was made: the decision that has the
	/// remote service and the session daemon start again as the build
	/// installed.
	#[cfg(target_os = "macos")]
	#[test]
	fn a_process_whose_executable_was_deleted_holds_another_identity() {
		const NAME: &str =
			"daemon::process::tests::a_process_whose_executable_was_deleted_holds_another_identity";
		if std::env::var_os(WAITING_CHILD_ENV).is_some() {
			std::thread::sleep(std::time::Duration::from_secs(5));
			return;
		}
		let dir = tempfile::tempdir().expect("tmp");
		let installed = dir.path().join("installed");
		std::fs::write(&installed, "new build").expect("write");
		let replaced = dir.path().join("replaced");
		std::fs::copy(std::env::current_exe().expect("exe"), &replaced).expect("copy");
		std::thread::sleep(std::time::Duration::from_millis(20));
		let mut child = std::process::Command::new(&replaced)
			.args(["--exact", NAME])
			.env(WAITING_CHILD_ENV, "1")
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::null())
			.spawn()
			.expect("child");
		let pid = child.id();
		let running = runs_other_identity(pid, &replaced);
		std::fs::remove_file(&replaced).expect("delete");
		let deleted = runs_other_identity(pid, &installed);
		let _ = child.kill();
		let _ = child.wait();
		assert!(!running, "it runs that program, made before it started");
		assert!(deleted, "its executable is gone");
	}

	/// A daemon holds this window's code identity when it runs the window's
	/// executable and started after it was installed; another program, or
	/// one installed after it started, is another identity.
	#[cfg(target_os = "macos")]
	#[test]
	fn a_process_holds_another_identity_when_it_runs_another_program_or_predates_it() {
		let dir = tempfile::tempdir().expect("tmp");
		let older = dir.path().join("older");
		std::fs::write(&older, "old").expect("write");
		std::thread::sleep(std::time::Duration::from_millis(20));
		let mut child = std::process::Command::new("/bin/sleep")
			.arg("5")
			.spawn()
			.expect("sleep");
		std::thread::sleep(std::time::Duration::from_millis(20));
		let newer = dir.path().join("newer");
		std::fs::write(&newer, "new").expect("write");
		let pid = child.id();
		let own = runs_other_identity(pid, std::path::Path::new("/bin/sleep"));
		let (other, later) = (runs_other_identity(pid, &older), runs_other_identity(pid, &newer));
		let _ = child.kill();
		let _ = child.wait();
		assert!(!own, "it runs the program as installed before it started");
		assert!(other, "it runs another program");
		assert!(later, "the program was installed after it started");
	}

	#[test]
	fn this_process_is_described() {
		let me = Some(std::process::id());
		let [me, again, none, gone] = describe([me, me, None, Some(u32::MAX - 1)]);
		let me = me.expect("this process");
		assert_eq!(again.map(|p| p.pid), Some(me.pid), "the shell itself in front");
		assert!(!me.name.is_empty());
		assert!(!me.argv.is_empty(), "the test binary has arguments");
		let here = std::env::current_dir().expect("cwd");
		let cwd = std::path::PathBuf::from(me.cwd.expect("readable"));
		assert_eq!(cwd.canonicalize().ok(), here.canonicalize().ok());
		assert!(none.is_none() && gone.is_none(), "no such process");
	}

	#[test]
	fn this_process_names_its_environment_and_executable() {
		let env = environ(std::process::id());
		let path = std::env::var("PATH").expect("PATH is set");
		assert!(env.contains(&format!("PATH={path}")), "{env:?}");
		let exe = exe(std::process::id()).expect("readable");
		let me = std::env::current_exe().expect("current exe");
		assert_eq!(exe.canonicalize().ok(), me.canonicalize().ok());
	}

	/// `sh -c script dir` in a group of its own, killed with it on drop.
	struct Shell(std::process::Child);

	impl Shell {
		fn run(script: &str, dir: &std::path::Path) -> Self {
			use std::os::unix::process::CommandExt as _;

			let child = std::process::Command::new("/bin/sh")
				.args(["-c", script, "sh"])
				.arg(dir)
				.process_group(0)
				.spawn()
				.expect("sh");
			Self(child)
		}

		fn pid(&self) -> u32 {
			self.0.id()
		}

		/// Waits until `ready` holds of it, at most five seconds.
		fn until(&self, ready: impl Fn(u32) -> bool) {
			let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
			while !ready(self.pid()) {
				assert!(std::time::Instant::now() < deadline, "the script never got there");
				std::thread::sleep(std::time::Duration::from_millis(10));
			}
		}
	}

	impl Drop for Shell {
		fn drop(&mut self) {
			for child in descendants(self.pid()) {
				let _ = stencil_os::process::signal(child, stencil_os::process::Signal::Kill);
			}
			let _ = stencil_os::process::signal_group(self.pid(), stencil_os::process::Signal::Kill);
			let _ = self.0.wait();
		}
	}

	#[test]
	fn a_shell_waiting_on_its_command_leads_to_it() {
		let dir = tempfile::tempdir().expect("tmp");
		let sh = Shell::run("cd \"$1\" && sleep 30; :", dir.path());
		sh.until(|pid| worker(pid).and_then(name).as_deref() == Some("sleep"));
		let there = worker(sh.pid()).and_then(cwd).expect("readable");
		let there = std::path::PathBuf::from(there).canonicalize().ok();
		assert_eq!(there, dir.path().canonicalize().ok());
	}

	#[test]
	fn a_shell_waiting_beside_a_newer_helper_names_no_worker() {
		let dir = tempfile::tempdir().expect("tmp");
		let sh = Shell::run("sleep 30 & a=$!; (cd \"$1\" && exec sleep 30) & wait $a", dir.path());
		sh.until(|pid| children(pid).len() == 2);
		assert_eq!(worker(sh.pid()), None, "which child it waits on cannot be told");
	}

	#[test]
	fn this_process_tree_has_memory_and_cpu_time() {
		let me = std::process::id();
		let (samples, rss) = tree_usage(me, true);
		assert!(rss > 0);
		let samples = samples.expect("root process sampled");
		assert!(samples.iter().any(|&(pid, ..)| pid == me));
	}

	#[test]
	fn a_shell_with_a_background_job_has_other_jobs() {
		let dir = tempfile::tempdir().expect("tmp");
		let sh = Shell::run("set -m; sleep 30 & wait", dir.path());
		sh.until(|pid| !children(pid).is_empty());
		assert!(Job::foreground(sh.pid(), sh.pid(), true).is_none());
	}

	#[test]
	fn procargs_split_arguments_from_the_environment() {
		let mut buf = 2i32.to_ne_bytes().to_vec();
		buf.extend_from_slice(b"/usr/bin/tmux\0\0\0tmux\0-Lwork\0TMUX_TMPDIR=/run/t\0A=b\0\0junk\0");
		let (argv, env) = split_procargs(&buf).expect("well formed");
		assert_eq!(argv, ["tmux", "-Lwork"]);
		assert_eq!(env, ["TMUX_TMPDIR=/run/t", "A=b"]);
	}
}
