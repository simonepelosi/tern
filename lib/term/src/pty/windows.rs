//! A local terminal's program on Windows, on a `ConPTY` pseudoconsole
//! ([`conpty`]): its pipes cannot be polled, so a thread blocks reading
//! its output and another writing its input for the terminal's life, and
//! one more waits for the program's exit (the pseudoconsole's output pipe
//! stays open after it). Windows has no process groups or `tcgetpgrp`: the
//! process in front is found by walking the program's process tree.

use std::{
	collections::BTreeMap,
	ffi::OsString,
	io::{self, Write},
	os::windows::{
		ffi::OsStringExt as _,
		io::{AsHandle as _, AsRawHandle as _, FromRawHandle as _, OwnedHandle},
	},
	path::Path,
	ptr,
};

use stencil_thread::{Builder, Qos, Wake};
use windows_sys::{
	Win32::{
		Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS, FILETIME, INVALID_HANDLE_VALUE, WAIT_FAILED},
		System::{
			Diagnostics::ToolHelp::{
				CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
				TH32CS_SNAPPROCESS,
			},
			Environment::ExpandEnvironmentStringsW,
			Registry::{
				HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ,
				RegCloseKey, RegEnumValueW, RegOpenKeyExW,
			},
			Threading::{
				GetProcessTimes, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
				WaitForSingleObject,
			},
		},
	},
	core::{PCWSTR, w},
};

use super::{
	Spawn, TermError, conpty, conpty_input, conpty_output,
	reader::{self, Shared},
};

/// A program on a local pseudoconsole.
pub(super) struct Local {
	/// The pseudoconsole (for resizing); dropping it ends the program's
	/// console.
	console: conpty::Console,
	/// The program.
	process: conpty::Process,
	/// Input to the program, written in order by its writer thread so a
	/// program that stops reading never blocks the caller. Dropping it ends
	/// the thread.
	input:   flume::Sender<Vec<u8>>,
	/// The thread reading its output into the queue.
	reader:  reader::Reader,
	/// The previous pump's allocation, exchanged for the next output.
	output:  Vec<u8>,
	/// Its exit code once known.
	status:  Option<i32>,
}

impl Local {
	/// Starts `spawn` on a fresh pseudoconsole, running `wake` for output and
	/// exit.
	///
	/// # Errors
	/// When the pseudoconsole, the program or a thread cannot start.
	pub(super) fn spawn(spawn: &Spawn<'_>, wake: Wake) -> Result<Self, TermError> {
		// `canonicalize` spells a share `\\?\UNC\…`, which wsl.exe can't
		// translate: it would start at home.
		let legacy = spawn
			.cwd
			.to_str()
			.and_then(stencil_os::path::legacy_windows);
		let cwd = legacy.as_deref().map_or(spawn.cwd, Path::new);
		// The program inherits whether this process ignores Ctrl+C; one a
		// launcher left ignoring it (a new process group, `start /b`) would
		// make the pseudoconsole's Ctrl+C stop nothing here.
		if let Err(error) = stencil_os::console::heed_ctrl_c() {
			tracing::warn!(%error, "cannot stop ignoring Ctrl+C");
		}
		let conpty::Started { console, process, input, output } =
			conpty::start(&Spawn { cwd, ..*spawn }).inspect_err(
				|e| tracing::warn!(program = spawn.program, error = %e, "cannot spawn pty program"),
			)?;
		tracing::debug!(
			program = spawn.program,
			pid = process.pid(),
			cols = spawn.cols,
			rows = spawn.rows,
			"pty program spawned"
		);
		// Programs drawing in the legacy console's default colors write its
		// black background as SGR 40: the default background instead.
		let source = conpty_output::BlackAsDefault::new(output);
		// ConPTY's input parser drops APC strings: TSP replies and events
		// travel to the program as OSC 877 instead.
		let input = start_writer(conpty_input::TspOverOsc::new(input))?;
		watch_exit(&process, wake.clone())?;
		let reader = reader::Reader::start(source, wake)?;
		Ok(Self { console, process, input, reader, output: Vec::new(), status: None })
	}

	/// The output queue.
	pub(super) fn out(&self) -> &Shared {
		self.reader.shared()
	}

	/// Takes the output for this pump; the caller empties it after parsing.
	pub(super) fn take_output(&mut self) -> &mut Vec<u8> {
		self.reader.shared().take(&mut self.output);
		&mut self.output
	}

	/// Writes `bytes` to the program through its writer thread.
	pub(super) fn send(&self, bytes: &[u8]) {
		let _ = self.input.send(bytes.to_vec());
	}

	/// Writes whole clipboard read answer packets, in order: the writer
	/// thread queues them behind the input already queued, and later input
	/// queues behind them, since `ConPTY` has one input stream.
	pub(super) fn send_bulk(&self, packets: Vec<Vec<u8>>) {
		for packet in packets {
			self.send(&packet);
		}
	}

	/// Resizes the pseudoconsole to `cols`×`rows` cells (a pseudoconsole
	/// has no pixel size).
	pub(super) fn resize(&self, cols: u16, rows: u16, _width: u16, _height: u16) {
		if let Err(e) = self.console.resize(cols, rows) {
			tracing::warn!(error = %e, cols, rows, "cannot resize the pty");
		}
	}

	/// The program's exit code once it exited.
	pub(super) fn try_wait(&mut self) -> Option<i32> {
		if self.status.is_none() {
			match self.process.exit_code() {
				Ok(Some(code)) => {
					tracing::debug!(pid = self.process.pid(), status = code, "pty program exited");
					self.status = Some(code.cast_signed());
				},
				Ok(None) => {},
				Err(e) => tracing::debug!(error = %e, "cannot query pty program exit"),
			}
		}
		self.status
	}

	/// The program's process id.
	#[expect(clippy::unnecessary_wraps, reason = "Unix's, which this matches, can have none")]
	pub(super) const fn pid(&self) -> Option<u32> {
		Some(self.process.pid())
	}

	/// The process in front of the program's console ([`foreground`]).
	pub(super) fn foreground(&self) -> Option<i32> {
		foreground(self.process.pid()).and_then(|pid| i32::try_from(pid).ok())
	}
}

impl Drop for Local {
	/// Ends a program still running.
	fn drop(&mut self) {
		if self.try_wait().is_none() {
			let _ = self.process.kill();
		}
	}
}

/// The inherited environment: this process's variables with machine and
/// then user registry settings overlaid. Keep the latest name's spelling.
pub(super) fn base_environment() -> Vec<(OsString, OsString)> {
	let mut env: BTreeMap<_, _> = std::env::vars_os()
		.map(|(name, value)| (conpty::fold(&name), (name, value)))
		.collect();
	registry_vars(
		HKEY_LOCAL_MACHINE,
		w!("System\\CurrentControlSet\\Control\\Session Manager\\Environment"),
		|name, value| {
			// Machine USERNAME is SYSTEM, not the current user.
			if !name.eq_ignore_ascii_case("USERNAME") {
				env.insert(conpty::fold(&name), (name, value));
			}
		},
	);
	registry_vars(HKEY_CURRENT_USER, w!("Environment"), |name, value| {
		let key = conpty::fold(&name);
		if name.eq_ignore_ascii_case("PATH")
			&& let Some((spelling, path)) = env.get_mut(&key)
		{
			*spelling = name;
			path.push(";");
			path.push(value);
		} else {
			env.insert(key, (name, value));
		}
	});
	env.into_values().collect()
}

/// Visits the registry key's string values ([`decode_registry_value`]).
/// `REG_EXPAND_SZ` references are expanded against the process environment.
fn registry_vars(root: HKEY, path: PCWSTR, mut visit: impl FnMut(OsString, OsString)) {
	let mut key: HKEY = ptr::null_mut();
	// SAFETY: a predefined root, a NUL-terminated path and an out-parameter.
	if unsafe { RegOpenKeyExW(root, path, 0, KEY_READ, &raw mut key) } != ERROR_SUCCESS {
		return;
	}
	let (mut name, mut data) = (vec![0_u16; 2048], vec![0_u16; 1024]);
	let mut index = 0;
	loop {
		let mut name_len = u32::try_from(name.len()).unwrap_or(u32::MAX);
		// Reserve a NUL beyond the data: even REG_EXPAND_SZ may lack one.
		let mut bytes = u32::try_from((data.len() - 1) * 2).unwrap_or(u32::MAX);
		let mut kind = 0;
		// SAFETY: an open key, buffers of the lengths given and
		// out-parameters.
		let status = unsafe {
			RegEnumValueW(
				key,
				index,
				name.as_mut_ptr(),
				&raw mut name_len,
				ptr::null(),
				&raw mut kind,
				data.as_mut_ptr().cast(),
				&raw mut bytes,
			)
		};
		match status {
			ERROR_SUCCESS => {},
			// Names run to 16383 characters; `bytes` is the data's size.
			ERROR_MORE_DATA => {
				name.resize(16_384, 0);
				data.resize((bytes as usize).div_ceil(2) + 1, 0);
				continue;
			},
			_ => break,
		}
		index += 1;
		let end = bytes as usize / 2;
		let Some(value) = decode_registry_value(kind, &mut data, end) else {
			continue;
		};
		visit(OsString::from_wide(&name[..name_len as usize]), value);
	}
	// SAFETY: opened above, closed once.
	unsafe { RegCloseKey(key) };
}

/// The `REG_SZ` or `REG_EXPAND_SZ` value in `data[..end]` up to its first
/// NUL, expanded; `None` for other kinds. `REG_MULTI_SZ` holds a NUL between
/// its strings, which an environment block cannot carry, and Windows leaves
/// it out of new processes' environments too.
fn decode_registry_value(kind: u32, data: &mut [u16], end: usize) -> Option<OsString> {
	match kind {
		REG_EXPAND_SZ => {
			// `ExpandEnvironmentStringsW` stops at the first NUL.
			data[end] = 0;
			expand(&data[..=end])
		},
		REG_SZ => Some(OsString::from_wide(before_nul(&data[..end]))),
		_ => None,
	}
}

/// `text` with its `%NAME%` references replaced from this process's
/// environment.
fn expand(text: &[u16]) -> Option<OsString> {
	let mut expanded = vec![0_u16; text.len()];
	loop {
		let room = u32::try_from(expanded.len()).ok()?;
		// SAFETY: a NUL-terminated source and a buffer of `room` units.
		let needed = unsafe { ExpandEnvironmentStringsW(text.as_ptr(), expanded.as_mut_ptr(), room) };
		if needed == 0 {
			return None;
		}
		if needed <= room {
			return Some(OsString::from_wide(&expanded[..needed as usize - 1]));
		}
		expanded.resize(needed as usize, 0);
	}
}

/// `words` before its first NUL terminator.
fn before_nul(words: &[u16]) -> &[u16] {
	let len = words
		.iter()
		.position(|&unit| unit == 0)
		.unwrap_or(words.len());
	&words[..len]
}

/// Starts the thread writing a program's input to `writer`
/// ([`write_loop`]); the sender queues it.
fn start_writer(writer: impl Write + Send + 'static) -> Result<flume::Sender<Vec<u8>>, TermError> {
	let (input, queued) = flume::unbounded();
	Builder::new("stencil-pty-writer", Qos::User)
		.spawn(move || write_loop(writer, &queued))
		.map_err(|e| {
			tracing::warn!(error = %e, "cannot start pty writer");
			TermError::Io(e.to_string())
		})?;
	Ok(input)
}

/// Writes each queued input to `writer` in order until the terminal drops
/// its sender or a write fails (the program is gone; the bytes are
/// dropped).
fn write_loop(mut writer: impl Write + Send + 'static, queued: &flume::Receiver<Vec<u8>>) {
	tracing::debug!("pty writer started");
	while let Ok(bytes) = queued.recv() {
		let _span = tracing::trace_span!("pty_write", bytes = bytes.len()).entered();
		if let Err(e) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
			if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) {
				tracing::debug!(error = %e, "pty input closed");
			} else {
				tracing::warn!(error = %e, "pty writer exited after a write failure");
			}
			return;
		}
	}
	tracing::debug!("pty writer stopped");
}

/// Starts a thread that calls `wake` once `process` exits.
///
/// # Errors
/// When its process handle cannot be duplicated or the thread cannot start.
fn watch_exit(process: &conpty::Process, wake: Wake) -> io::Result<()> {
	let process = process.as_handle().try_clone_to_owned()?;
	Builder::new("term-pty-exit", Qos::User).spawn(move || {
		// SAFETY: a live process handle this thread owns.
		let result = unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
		if result == WAIT_FAILED {
			tracing::warn!(error = %io::Error::last_os_error(), "pty exit watcher failed");
		} else {
			tracing::debug!("pty exit watcher observed program exit");
		}
		wake.wake();
	})?;
	Ok(())
}

/// The process in front of program `root`'s console: its newest
/// descendant, walking down to the child started last at each level until
/// one has no children (`root` itself at a shell's prompt); `None` when
/// `root` is gone. A parent id is only believed for a child started after
/// that parent (process ids are reused).
pub(super) fn foreground(root: u32) -> Option<u32> {
	front_paths(&[root], |_| false)?.pop()?.pop()
}

/// The processes from each of `roots`, a terminal's program, down to the
/// one in front of its console ([`crate::Terminal::foreground_pgid`]), both
/// included; empty for a root that is gone, and `None` when the system's
/// processes cannot be listed. Of the programs one process started, one
/// `holds` accepts is in front of the others, whatever started last: a job in
/// the background may be newer. One snapshot of the system's
/// processes answers for all of them: it costs milliseconds, so take it off
/// a thread that must not wait.
#[must_use]
pub fn front_paths(roots: &[u32], holds: impl Fn(u32) -> bool) -> Option<Vec<Vec<u32>>> {
	let tree = processes()?;
	let paths = roots
		.iter()
		.map(|&root| path_to_front(&tree, root, started, &holds))
		.collect();
	Some(paths)
}

/// The path from `root` to the process in front of it in `tree` (id,
/// parent id), `started` telling when a process did and `holds` as
/// [`front_paths`] has it.
fn path_to_front(
	tree: &[(u32, u32)],
	root: u32,
	started: impl Fn(u32) -> Option<u64>,
	holds: impl Fn(u32) -> bool,
) -> Vec<u32> {
	let Some(at) = started(root) else {
		return Vec::new();
	};
	let mut front = (root, at);
	let mut path = vec![root];
	for _ in 0..tree.len() {
		let newest = tree
			.iter()
			.filter(|&&(_, parent)| parent == front.0)
			.filter_map(|&(pid, _)| Some((pid, started(pid)?)))
			.filter(|&(_, at)| at >= front.1)
			.max_by_key(|&(pid, at)| (holds(pid), at));
		match newest {
			Some(child) => {
				front = child;
				path.push(child.0);
			},
			None => break,
		}
	}
	path
}

/// Every process as (id, parent id), from a Toolhelp32 snapshot.
fn processes() -> Option<Vec<(u32, u32)>> {
	// SAFETY: a process snapshot of the whole system; checked below.
	let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
	if snapshot == INVALID_HANDLE_VALUE {
		return None;
	}
	// SAFETY: a fresh handle nothing else owns.
	let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
	let mut entry =
		PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
	let mut out = Vec::new();
	// SAFETY: a live snapshot and an entry whose size is set.
	let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &raw mut entry) } != 0;
	while more {
		out.push((entry.th32ProcessID, entry.th32ParentProcessID));
		// SAFETY: as above.
		more = unsafe { Process32NextW(snapshot.as_raw_handle(), &raw mut entry) } != 0;
	}
	Some(out)
}

/// When process `pid` started (100 ns ticks since 1601), if it can be
/// queried.
fn started(pid: u32) -> Option<u64> {
	// SAFETY: opens a query-only handle; checked below.
	let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
	if process.is_null() {
		return None;
	}
	// SAFETY: a fresh handle nothing else owns.
	let process = unsafe { OwnedHandle::from_raw_handle(process) };
	let (mut created, mut exited, mut kernel, mut user) =
		(FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
	// SAFETY: a live process handle and four out-parameters.
	let ok = unsafe {
		GetProcessTimes(
			process.as_raw_handle(),
			&raw mut created,
			&raw mut exited,
			&raw mut kernel,
			&raw mut user,
		)
	};
	(ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

#[cfg(test)]
mod tests {
	use std::os::windows::ffi::OsStrExt as _;

	use windows_sys::Win32::System::Registry::{REG_DWORD, REG_MULTI_SZ};

	use super::*;

	fn encode_wide(text: &str) -> Vec<u16> {
		OsString::from(text).encode_wide().collect()
	}

	/// Processes that started in the order of their ids.
	fn front_paths_of(tree: &[(u32, u32)], roots: &[u32]) -> Vec<Vec<u32>> {
		roots
			.iter()
			.map(|&root| path_to_front(tree, root, |pid| Some(u64::from(pid)), |_| false))
			.collect()
	}

	#[test]
	fn the_path_to_the_front_names_every_process_on_the_way() {
		// Shell 10 ran 20 before 30, which started 40 and 50; 60 is another's.
		let tree = [(10, 1), (20, 10), (30, 10), (40, 30), (50, 30), (60, 2)];
		assert_eq!(front_paths_of(&tree, &[10, 60, 50]), [vec![10, 30, 50], vec![60], vec![50]]);
	}

	#[test]
	fn a_newer_job_does_not_take_the_front_from_a_program_that_holds_it() {
		// Shell 10 ran 20, which started 40, and then the job 30.
		let tree = [(10, 1), (20, 10), (30, 10), (40, 20)];
		let front =
			|holder| path_to_front(&tree, 10, |pid| Some(u64::from(pid)), |pid| pid == holder);
		assert_eq!(front(20), [10, 20, 40]);
		assert_eq!(front(99), [10, 30]);
	}

	#[test]
	fn a_child_older_than_its_parent_is_another_process_child() {
		// 5 names 10 as its parent, but started before it: 10 is reused.
		assert_eq!(front_paths_of(&[(10, 1), (5, 10)], &[10]), [vec![10]]);
	}

	#[test]
	fn a_live_program_is_on_its_own_path_and_a_gone_one_has_none() {
		let me = std::process::id();
		let paths = front_paths(&[me, u32::MAX], |_| false).expect("a snapshot");
		assert_eq!(paths[0].first(), Some(&me));
		assert!(paths[1].is_empty());
	}

	#[test]
	fn decode_registry_skips_multi_sz_and_truncates_embedded_nul() {
		let mut reg_sz = encode_wide("alpha\0beta\0");
		let len = reg_sz.len();
		let decoded = decode_registry_value(REG_SZ, &mut reg_sz, len);
		assert_eq!(decoded, Some(OsString::from("alpha")));

		// Trailing extra buffer elements past `end` must not be read.
		let mut un_terminated = encode_wide("C:\\ToolsXXXX");
		let decoded = decode_registry_value(REG_SZ, &mut un_terminated, 8);
		assert_eq!(decoded, Some(OsString::from("C:\\Tools")));

		// REG_MULTI_SZ holds embedded NULs between entries; skipping it keeps
		// `environment_block` from rejecting the spawned environment.
		let mut multi = encode_wide("first\0second\0\0");
		let multi_len = multi.len();
		assert_eq!(decode_registry_value(REG_MULTI_SZ, &mut multi, multi_len), None);
		assert_eq!(decode_registry_value(REG_DWORD, &mut [1, 0], 2), None);

		// REG_EXPAND_SZ data may lack its NUL: only `data[..end]` is read.
		let mut expand_buf = encode_wide("plainXXXX");
		let expanded = decode_registry_value(REG_EXPAND_SZ, &mut expand_buf, 5);
		assert_eq!(expanded, Some(OsString::from("plain")));

		let vars = vec![
			(OsString::from("KEEP"), decoded.unwrap()),
			(OsString::from("EXP"), expanded.unwrap()),
		];
		assert!(conpty::environment_block(&vars).is_ok());
	}
}
