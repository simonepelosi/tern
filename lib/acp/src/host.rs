//! What an agent may use on the client's side: reading and writing text
//! files, and running commands in terminals.
//!
//! [`Host`] answers the agent's `fs/*` and `terminal/*` requests inside
//! [`Client::poll`](crate::Client::poll), on the caller's thread, except
//! `terminal/wait_for_exit`, which it parks until the command exits. A
//! terminal runs its command through a shell (bash or `/bin/sh` on Unix, in
//! a separate session; pwsh or Windows PowerShell on Windows), as Zed
//! does. Two I/O tasks collect stdout and stderr into one buffer and a
//! waiter records the exit, each waking the caller; the next poll takes what
//! they collected. [`Host::terminal`] shows a terminal as of that poll, so
//! the chat can draw its output.

use std::{
	borrow::Cow,
	collections::HashMap,
	fs, io,
	path::{Path, PathBuf},
	process::{Command, ExitStatus, Stdio},
	sync::Arc,
	time::Duration,
};

use flume::{Receiver, Sender};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use stencil_thread::{Qos, Wake};
use tokio::{
	io::{AsyncRead, AsyncReadExt as _},
	process::{Child, ChildStderr, ChildStdout},
};

use crate::{
	acp,
	rpc::{RpcError, parse},
};

/// `fs/read_text_file`.
const READ: &str = acp::CLIENT_METHOD_NAMES.fs_read_text_file;
/// `fs/write_text_file`.
const WRITE: &str = acp::CLIENT_METHOD_NAMES.fs_write_text_file;
/// `terminal/create`.
const CREATE: &str = acp::CLIENT_METHOD_NAMES.terminal_create;
/// `terminal/output`.
const OUTPUT: &str = acp::CLIENT_METHOD_NAMES.terminal_output;
/// `terminal/kill`.
const KILL: &str = acp::CLIENT_METHOD_NAMES.terminal_kill;
/// `terminal/release`.
const RELEASE: &str = acp::CLIENT_METHOD_NAMES.terminal_release;
/// `terminal/wait_for_exit`.
const WAIT: &str = acp::CLIENT_METHOD_NAMES.terminal_wait_for_exit;

/// The bytes a terminal's reader takes at a time.
const CHUNK: usize = 8192;

/// Fallback output byte cap when an agent calls `terminal/create` without an
/// explicit `outputByteLimit`, preventing runaway command output from growing
/// without bound in memory.
const DEFAULT_OUTPUT_BYTE_LIMIT: usize = 4 << 20;

/// How long a terminal's exit waits for the rest of its output.
const OUTPUT_SETTLE: Duration = Duration::from_secs(1);

/// A terminal as the chat shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalView<'a> {
	/// Its output so far: the tail within the agent's byte limit.
	pub output:  &'a str,
	/// Its exit code, once it exited with one.
	pub exit:    Option<i32>,
	/// Whether its command still runs.
	pub running: bool,
}

/// Whether Tern answers the agent's `fs/*` and `terminal/*` requests
/// ([`Client::set_host_tools`](crate::Client::set_host_tools)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HostTools {
	/// The [`Host`] serves them.
	#[default]
	Served,
	/// They are answered [`RpcError::METHOD_NOT_FOUND`]: the agent was not
	/// offered them and uses its own tools.
	Refused,
}

/// A parked request's id and its answer.
pub(crate) type Answer = (Value, Result<Value, RpcError>);

/// Serves the agent's file and terminal requests.
pub struct Host {
	/// Where terminals run when the agent names no directory.
	cwd:       PathBuf,
	/// Pokes the caller when a terminal's output or exit changes.
	wake:      Wake,
	/// Every terminal the agent created, released ones too (for display).
	terminals: HashMap<String, Terminal>,
	/// The number in the next terminal's id.
	next:      u64,
	/// Parked `terminal/wait_for_exit` requests: their id and terminal.
	waits:     Vec<(Value, String)>,
}

/// One `terminal/create`d command, as of the last [`Terminal::sync`].
struct Terminal {
	/// Shared with its I/O tasks.
	run:       Arc<Mutex<Run>>,
	/// Its output: the part from `start` on is what it shows.
	text:      String,
	/// Where the shown output starts in `text`.
	start:     usize,
	/// The bytes of output it keeps, as the agent asked.
	limit:     Option<usize>,
	/// Whether output was dropped to stay within `limit`.
	truncated: bool,
	/// How it ended, once it has.
	exit:      Option<Exit>,
	/// The agent released it: requests on it fail, the chat still shows it.
	released:  bool,
	/// Its output or exit changed since the last [`Host::poll`].
	changed:   bool,
}

/// What a terminal's I/O tasks hand over.
struct Run {
	/// Output since the last [`Terminal::sync`].
	fresh:   String,
	/// `fresh` lost its front to the limit, and with it everything before.
	dropped: bool,
	/// The terminal's limit, which `fresh` keeps to (loosely).
	limit:   Option<usize>,
	/// Requests that the waiter kill its shell and process group.
	kill:    Sender<()>,
	/// How it ended, once the waiter reaped it.
	exit:    Option<Exit>,
}

/// How a terminal's command ended.
#[derive(Clone, Debug, Default)]
struct Exit {
	/// Its exit code, when it exited.
	code:   Option<i32>,
	/// The signal that ended it, when one did (Unix).
	signal: Option<String>,
}

impl Host {
	/// A host whose terminals run in `cwd` unless the agent says otherwise.
	pub(crate) fn new(cwd: PathBuf, wake: Wake) -> Self {
		Self { cwd, wake, terminals: HashMap::new(), next: 0, waits: Vec::new() }
	}

	/// Runs later terminals in `cwd` when the agent names no directory (a
	/// loaded session's own folder); running ones stay where they are.
	pub(crate) fn set_cwd(&mut self, cwd: PathBuf) {
		self.cwd = cwd;
	}

	/// Whether `method` is a request the host serves.
	pub(crate) fn serves(method: &str) -> bool {
		matches!(method, READ | WRITE | CREATE | OUTPUT | KILL | RELEASE | WAIT)
	}

	/// The answer to the agent's request `id` for `method` (one it
	/// [`serves`](Self::serves)); `None` when it is parked, for a later
	/// [`poll`](Self::poll) to answer.
	pub(crate) fn request(
		&mut self,
		id: &Value,
		method: &str,
		params: Value,
	) -> Option<Result<Value, RpcError>> {
		Some(match method {
			READ => parse(params).and_then(|request| read_text_file(&request)),
			WRITE => parse(params).and_then(|request| write_text_file(&request)),
			CREATE => parse(params).and_then(|request| self.create(request)),
			OUTPUT => parse(params).and_then(|request| self.output(&request)),
			KILL => parse(params).and_then(|request| self.kill(&request)),
			RELEASE => parse(params).and_then(|request| self.release(&request)),
			WAIT => {
				return parse(params)
					.and_then(|request| self.wait(id, &request))
					.transpose();
			},
			_ => Err(RpcError::new(
				RpcError::METHOD_NOT_FOUND,
				stencil_i18n::tr!("error.unsupported_method", method = method),
			)),
		})
	}

	/// Takes what the terminals' I/O tasks collected. Returns the parked
	/// requests it can now answer and the ids of terminals whose output or
	/// exit changed since the last call.
	pub(crate) fn poll(&mut self) -> (Vec<Answer>, Vec<String>) {
		let mut changed = Vec::new();
		for (id, terminal) in &mut self.terminals {
			terminal.sync();
			if std::mem::take(&mut terminal.changed) {
				changed.push(id.clone());
			}
		}
		let terminals = &self.terminals;
		let answers = self
			.waits
			.extract_if(.., |(_, terminal)| terminals.get(terminal).is_none_or(|t| t.exit.is_some()))
			.map(|(id, terminal)| {
				let answer = match terminals.get(&terminal).and_then(|t| t.exit.as_ref()) {
					Some(exit) => reply(acp::WaitForTerminalExitResponse::new(exit.status())),
					None => Err(unknown_terminal(&terminal)),
				};
				(id, answer)
			})
			.collect();
		(answers, changed)
	}

	/// Terminal `id` as of the last poll; released ones too.
	pub fn terminal(&self, id: &str) -> Option<TerminalView<'_>> {
		let terminal = self.terminals.get(id)?;
		Some(TerminalView {
			output:  terminal.output(),
			exit:    terminal.exit.as_ref().and_then(|exit| exit.code),
			running: terminal.exit.is_none(),
		})
	}

	/// `terminal/create`: starts the command and answers its id.
	fn create(&mut self, request: acp::CreateTerminalRequest) -> Result<Value, RpcError> {
		let cwd = request
			.cwd
			.as_ref()
			.map_or_else(|| self.cwd.clone(), |cwd| self.cwd.join(cwd));
		let mut command = shell(&request.command, &request.args);
		command
			.current_dir(&cwd)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			// Pagers would wait for keys no one presses.
			.env("PAGER", "")
			.env("GIT_PAGER", "cat")
			.envs(request.env.iter().map(|var| (&var.name, &var.value)));
		let limit = Some(
			request
				.output_byte_limit
				.map_or(DEFAULT_OUTPUT_BYTE_LIMIT, |limit| {
					usize::try_from(limit).unwrap_or(DEFAULT_OUTPUT_BYTE_LIMIT)
				}),
		);
		let run = start(command, limit, &self.wake).map_err(|error| {
			RpcError::new(
				RpcError::INTERNAL,
				stencil_i18n::tr!(
					"error.run",
					command = request.command.as_str(),
					error = error.to_string()
				),
			)
		})?;
		let id = format!("term-{}", self.next);
		self.next += 1;
		tracing::debug!(id, command = request.command, cwd = %cwd.display(), "terminal started");
		self.terminals.insert(id.clone(), Terminal {
			run,
			text: String::new(),
			start: 0,
			limit,
			truncated: false,
			exit: None,
			released: false,
			changed: false,
		});
		reply(acp::CreateTerminalResponse::new(id))
	}

	/// `terminal/output`: the output so far and the exit, once it came.
	fn output(&mut self, request: &acp::TerminalOutputRequest) -> Result<Value, RpcError> {
		let terminal = self.live(&request.terminal_id)?;
		reply(
			acp::TerminalOutputResponse::new(terminal.output(), terminal.truncated)
				.exit_status(terminal.exit.as_ref().map(Exit::status)),
		)
	}

	/// `terminal/kill`: kills the command; the terminal stays.
	fn kill(&mut self, request: &acp::KillTerminalRequest) -> Result<Value, RpcError> {
		self.live(&request.terminal_id)?.kill();
		reply(acp::KillTerminalResponse::new())
	}

	/// `terminal/release`: kills the command if it still runs; the agent is
	/// done with the terminal, the chat still shows it.
	fn release(&mut self, request: &acp::ReleaseTerminalRequest) -> Result<Value, RpcError> {
		let terminal = self.live(&request.terminal_id)?;
		terminal.kill();
		terminal.released = true;
		reply(acp::ReleaseTerminalResponse::new())
	}

	/// `terminal/wait_for_exit`: the exit when it came, else parks `id`.
	fn wait(
		&mut self,
		id: &Value,
		request: &acp::WaitForTerminalExitRequest,
	) -> Result<Option<Value>, RpcError> {
		let terminal = self.live(&request.terminal_id)?;
		if let Some(exit) = &terminal.exit {
			return reply(acp::WaitForTerminalExitResponse::new(exit.status())).map(Some);
		}
		self
			.waits
			.push((id.clone(), request.terminal_id.0.to_string()));
		Ok(None)
	}

	/// The unreleased terminal `id`, synced.
	fn live(&mut self, id: &acp::TerminalId) -> Result<&mut Terminal, RpcError> {
		let terminal = self
			.terminals
			.get_mut(&*id.0)
			.filter(|terminal| !terminal.released)
			.ok_or_else(|| unknown_terminal(&id.0))?;
		terminal.sync();
		Ok(terminal)
	}
}

impl Drop for Host {
	fn drop(&mut self) {
		for terminal in self.terminals.values() {
			terminal.kill();
		}
	}
}

impl Terminal {
	/// The output it shows.
	fn output(&self) -> &str {
		&self.text[self.start..]
	}

	/// Takes what its I/O tasks collected since the last sync.
	fn sync(&mut self) {
		let mut run = self.run.lock();
		let fresh = std::mem::take(&mut run.fresh);
		let dropped = std::mem::take(&mut run.dropped);
		let exit = if self.exit.is_none() {
			run.exit.clone()
		} else {
			None
		};
		drop(run);
		if dropped {
			// `fresh` holds at least `limit` bytes: all that is kept.
			self.text.clear();
			self.start = 0;
			self.truncated = true;
		}
		if !fresh.is_empty() || dropped {
			self.append(&fresh);
			self.changed = true;
		}
		if exit.is_some() {
			self.exit = exit;
			self.changed = true;
		}
	}

	/// Adds `fresh` to the output, dropping its front past the limit at a
	/// character boundary.
	fn append(&mut self, fresh: &str) {
		self.text.push_str(fresh);
		let Some(limit) = self.limit else {
			return;
		};
		if self.text.len() - self.start > limit {
			self.start = self.text.ceil_char_boundary(self.text.len() - limit);
			self.truncated = true;
		}
		// Moves the kept output to the front only once the dropped part
		// outgrew it, so appending stays linear.
		if self.start > limit {
			self.text.drain(..self.start);
			self.start = 0;
		}
	}

	/// Kills its command while it runs.
	fn kill(&self) {
		let _ = self.run.lock().kill.send(());
	}
}

impl Run {
	/// Adds output, keeping `fresh` within twice the limit: a sync then still
	/// finds at least `limit` bytes in it.
	fn append(&mut self, text: &str) {
		self.fresh.push_str(text);
		if let Some(limit) = self.limit
			&& self.fresh.len() > limit.saturating_mul(2)
		{
			let cut = self.fresh.ceil_char_boundary(self.fresh.len() - limit);
			self.fresh.drain(..cut);
			self.dropped = true;
		}
	}
}

impl Exit {
	/// How `status` ended.
	fn of(status: ExitStatus) -> Self {
		#[cfg(unix)]
		let signal = {
			use std::os::unix::process::ExitStatusExt as _;
			status.signal().map(signal_name)
		};
		#[cfg(not(unix))]
		let signal = None;
		Self { code: status.code(), signal }
	}

	/// As ACP says it.
	fn status(&self) -> acp::TerminalExitStatus {
		acp::TerminalExitStatus::new()
			.exit_code(self.code.map(i32::cast_unsigned))
			.signal(self.signal.clone())
	}
}

/// `response` as a result value.
fn reply(response: impl Serialize) -> Result<Value, RpcError> {
	serde_json::to_value(response)
		.map_err(|error| RpcError::new(RpcError::INTERNAL, error.to_string()))
}

/// `-32002` for terminal `id`.
fn unknown_terminal(id: &str) -> RpcError {
	RpcError::new(RpcError::RESOURCE_NOT_FOUND, stencil_i18n::tr!("error.terminal", id = id))
}

/// `fs/read_text_file`: the file's text (lossy UTF-8), or `limit` lines of
/// it from 1-based `line` on.
fn read_text_file(request: &acp::ReadTextFileRequest) -> Result<Value, RpcError> {
	let path = &request.path;
	let bytes = fs::read(path).map_err(|error| {
		if error.kind() == io::ErrorKind::NotFound {
			RpcError::new(
				RpcError::RESOURCE_NOT_FOUND,
				stencil_i18n::tr!("error.not_found", path = path.display().to_string()),
			)
		} else {
			RpcError::new(
				RpcError::INTERNAL,
				stencil_i18n::tr!(
					"error.read",
					path = path.display().to_string(),
					error = error.to_string()
				),
			)
		}
	})?;
	let text = String::from_utf8_lossy(&bytes);
	let content = if request.line.is_none() && request.limit.is_none() {
		text.into_owned()
	} else {
		let skip = request.line.map_or_default(|line| line.saturating_sub(1));
		let take = request
			.limit
			.map_or(usize::MAX, |limit| usize::try_from(limit).unwrap_or(usize::MAX));
		text
			.split_inclusive('\n')
			.skip(usize::try_from(skip).unwrap_or(usize::MAX))
			.take(take)
			.collect()
	};
	reply(acp::ReadTextFileResponse::new(content))
}

/// `fs/write_text_file`: replaces the file (an absolute path) at once.
fn write_text_file(request: &acp::WriteTextFileRequest) -> Result<Value, RpcError> {
	let path = &request.path;
	if !path.is_absolute() {
		return Err(RpcError::new(
			RpcError::INVALID_PARAMS,
			stencil_i18n::tr!("error.relative_path", path = path.display().to_string()),
		));
	}
	write_atomically(path, request.content.as_bytes()).map_err(|error| {
		RpcError::new(
			RpcError::INTERNAL,
			stencil_i18n::tr!(
				"error.write",
				path = path.display().to_string(),
				error = error.to_string()
			),
		)
	})?;
	reply(acp::WriteTextFileResponse::new())
}

/// Writes `content` to `<path>.tern-tmp` (with the old file's permissions)
/// and renames it over `path`, creating the directories it needs. A symlink
/// stays one: its target is replaced.
fn write_atomically(path: &Path, content: &[u8]) -> io::Result<()> {
	let path = fs::canonicalize(path).map_or(Cow::Borrowed(path), Cow::Owned);
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	let mut temp = path.as_os_str().to_owned();
	temp.push(".tern-tmp");
	let temp = PathBuf::from(temp);
	fs::write(&temp, content)?;
	let moved = match fs::metadata(&path) {
		Ok(old) => fs::set_permissions(&temp, old.permissions()),
		Err(_) => Ok(()),
	}
	.and_then(|()| fs::rename(&temp, &path));
	if moved.is_err() {
		let _ = fs::remove_file(&temp);
	}
	moved
}

/// Spawns `command` and the I/O tasks that collect its output and exit.
fn start(command: Command, limit: Option<usize>, wake: &Wake) -> io::Result<Arc<Mutex<Run>>> {
	let mut child = {
		let _guard = stencil_os::io(Qos::User).enter();
		tokio::process::Command::from(command).spawn()?
	};
	let (kill, killed) = flume::unbounded();
	let stdout = child.stdout.take();
	let stderr = child.stderr.take();
	let run =
		Arc::new(Mutex::new(Run { fresh: String::new(), dropped: false, limit, kill, exit: None }));
	start_tasks(&run, child, killed, stdout, stderr, wake);
	Ok(run)
}

/// Starts the I/O tasks that collect `run`'s output and exit.
fn start_tasks(
	run: &Arc<Mutex<Run>>,
	child: Child,
	killed: Receiver<()>,
	stdout: Option<ChildStdout>,
	stderr: Option<ChildStderr>,
	wake: &Wake,
) {
	// Each reader drops its `reading` at EOF, which the waiter waits for.
	let (reading, drained) = flume::bounded::<()>(0);
	if let Some(stdout) = stdout {
		collect(stdout, run, wake, reading.clone());
	}
	if let Some(stderr) = stderr {
		collect(stderr, run, wake, reading.clone());
	}
	drop(reading);
	let (waiter, wake) = (Arc::clone(run), wake.clone());
	stencil_os::io(Qos::User)
		.spawn(async move { wait_exit(child, killed, &waiter, &wake, &drained).await });
}

/// Starts an I/O task that appends what `pipe` carries to `run`'s output and
/// drops `reading` at its end.
fn collect(
	mut pipe: impl AsyncRead + Unpin + Send + 'static,
	run: &Arc<Mutex<Run>>,
	wake: &Wake,
	reading: Sender<()>,
) {
	let (run, wake) = (Arc::clone(run), wake.clone());
	stencil_os::io(Qos::User).spawn(async move {
		let mut buffer = vec![0; CHUNK];
		// Bytes read but not yet decoded: an incomplete UTF-8 sequence.
		let mut pending = Vec::new();
		loop {
			match pipe.read(&mut buffer).await {
				Ok(0) => break,
				Ok(read) => {
					pending.extend_from_slice(&buffer[..read]);
					let text = decode(&mut pending);
					run.lock().append(&text);
					wake.wake();
				},
				Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
				Err(_) => break,
			}
		}
		if !pending.is_empty() {
			run.lock().append(&String::from_utf8_lossy(&pending));
			wake.wake();
		}
		drop(reading);
	});
}

/// The text in `pending`, invalid sequences as U+FFFD; an incomplete
/// sequence at its end stays in `pending` for the next read to finish.
fn decode(pending: &mut Vec<u8>) -> String {
	let mut text = String::with_capacity(pending.len());
	let mut keep = 0;
	let mut chunks = pending.utf8_chunks().peekable();
	while let Some(chunk) = chunks.next() {
		text.push_str(chunk.valid());
		let invalid = chunk.invalid();
		if invalid.is_empty() {
			continue;
		}
		let incomplete = std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
		if chunks.peek().is_none() && incomplete {
			keep = invalid.len();
		} else {
			text.push(char::REPLACEMENT_CHARACTER);
		}
	}
	pending.drain(..pending.len() - keep);
	text
}

/// The waiter task: once the shell exits, reaps it, lets the readers take
/// its last output (a while: what it left running may hold the pipes open),
/// records how it ended and wakes the caller.
async fn wait_exit(
	mut child: Child,
	killed: Receiver<()>,
	run: &Mutex<Run>,
	wake: &Wake,
	drained: &Receiver<()>,
) {
	let status = tokio::select! {
		status = child.wait() => status,
		_ = killed.recv_async() => {
			kill(&mut child);
			child.wait().await
		},
	};
	let _ = tokio::time::timeout(OUTPUT_SETTLE, drained.recv_async()).await;
	let exit = match status {
		Ok(status) => Exit::of(status),
		Err(error) => {
			tracing::warn!(%error, "couldn't reap a terminal's command");
			Exit::default()
		},
	};
	run.lock().exit = Some(exit);
	wake.wake();
}

/// Kills `child` and, on Unix, the process group it leads.
#[cfg(unix)]
#[expect(
	clippy::needless_pass_by_ref_mut,
	reason = "the signature of Windows' version, which kills through `Child::start_kill`"
)]
fn kill(child: &mut Child) {
	// The shell was spawned in a session of its own, so its pid is the id of
	// a group holding it and what it started, and it is not reaped yet
	// (callers hold it), so the id is not reused.
	if let Some(pid) = child.id() {
		let _ = stencil_os::process::signal_group(pid, stencil_os::process::Signal::Kill);
	}
}

/// Kills `child`.
#[cfg(not(unix))]
fn kill(child: &mut Child) {
	let _ = child.start_kill();
}

/// The name of signal `number` (`SIGKILL`), or the number.
#[cfg(unix)]
fn signal_name(number: i32) -> String {
	let name = match number {
		libc::SIGHUP => "SIGHUP",
		libc::SIGINT => "SIGINT",
		libc::SIGQUIT => "SIGQUIT",
		libc::SIGILL => "SIGILL",
		libc::SIGTRAP => "SIGTRAP",
		libc::SIGABRT => "SIGABRT",
		libc::SIGBUS => "SIGBUS",
		libc::SIGFPE => "SIGFPE",
		libc::SIGKILL => "SIGKILL",
		libc::SIGUSR1 => "SIGUSR1",
		libc::SIGSEGV => "SIGSEGV",
		libc::SIGUSR2 => "SIGUSR2",
		libc::SIGPIPE => "SIGPIPE",
		libc::SIGALRM => "SIGALRM",
		libc::SIGTERM => "SIGTERM",
		_ => return number.to_string(),
	};
	name.to_owned()
}

/// The shell that runs `command` with `args`: bash from `PATH` (else
/// `/bin/sh`) with `-c`, in a separate session without the pane's tty.
#[cfg(unix)]
fn shell(command: &str, args: &[String]) -> Command {
	let bash =
		std::env::var_os("PATH").and_then(|path| stencil_os::path::which("bash", &path, None));
	let mut shell = Command::new(bash.as_deref().unwrap_or_else(|| Path::new("/bin/sh")));
	shell
		.env_remove("OSC7577_TOKEN")
		.arg("-c")
		.arg(command_line(command, args, quote_posix));
	stencil_os::process::in_new_session(&mut shell);
	shell
}

/// The shell that runs `command` with `args`: pwsh from `PATH` (else Windows
/// PowerShell) with `-Command`, without a console window.
#[cfg(windows)]
fn shell(command: &str, args: &[String]) -> Command {
	let pwsh =
		std::env::var_os("PATH").and_then(|path| stencil_os::path::which("pwsh", &path, None));
	let (program, quote): (&Path, fn(&str) -> Cow<'_, str>) = match &pwsh {
		Some(pwsh) => (pwsh, quote_pwsh),
		None => (Path::new("powershell"), quote_powershell),
	};
	let mut line = command_line(command, args, quote);
	// A quoted command is a string to PowerShell until `&` calls it.
	if !args.is_empty() && matches!(quote(command), Cow::Owned(_)) {
		line.insert_str(0, "& ");
	}
	let mut shell = Command::new(program);
	shell
		.env_remove("OSC7577_TOKEN")
		.args(["-NoLogo", "-NoProfile", "-Command"])
		.arg(line);
	stencil_os::console::windowless(&mut shell);
	shell
}

/// `command` and `args` as one line for the shell. Without args the command
/// is taken as written (agents send whole shell commands that way); with
/// them every word is quoted where it needs it.
fn command_line(command: &str, args: &[String], quote: fn(&str) -> Cow<'_, str>) -> String {
	if args.is_empty() {
		return command.to_owned();
	}
	let mut line = quote(command).into_owned();
	for arg in args {
		line.push(' ');
		line.push_str(&quote(arg));
	}
	line
}

/// `word` for a POSIX shell, as Python's `shlex.quote`: as it is when it is
/// all letters, digits and `@%+=:,./_-`, else single-quoted (`'it'\''s'`).
#[cfg(unix)]
fn quote_posix(word: &str) -> Cow<'_, str> {
	let plain = !word.is_empty()
		&& word
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c));
	if plain {
		Cow::Borrowed(word)
	} else {
		Cow::Owned(format!("'{}'", word.replace('\'', "'\\''")))
	}
}

/// Whether PowerShell would read `word` as more than one plain word.
#[cfg(windows)]
fn powershell_special(word: &str) -> bool {
	word.is_empty()
		|| word.chars().any(|c| {
			c.is_whitespace()
				|| matches!(
					c,
					'"' | '`'
						| '$'
						| '&'
						| '|'
						| '<'
						| '>'
						| ';'
						| '('
						| ')'
						| '['
						| ']'
						| '{'
						| '}'
						| ','
						| '\''
						| '@'
				)
		})
}

/// `word` single-quoted for PowerShell (`'it''s'`).
#[cfg(windows)]
fn single_quoted(word: &str) -> String {
	format!("'{}'", word.replace('\'', "''"))
}

/// `word` for pwsh, which passes arguments to programs as they are.
#[cfg(windows)]
fn quote_pwsh(word: &str) -> Cow<'_, str> {
	if powershell_special(word) {
		Cow::Owned(single_quoted(word))
	} else {
		Cow::Borrowed(word)
	}
}

/// `word` for Windows PowerShell, which wraps an argument with whitespace
/// in double quotes when it passes it to a program but leaves the quotes
/// inside it alone: those are escaped for the program first, as Zed does.
#[cfg(windows)]
fn quote_powershell(word: &str) -> Cow<'_, str> {
	let mut quotes = 0;
	let wrapped = word.chars().any(|c| {
		quotes += usize::from(c == '"');
		c.is_whitespace() && quotes.is_multiple_of(2)
	});
	let escaped = quote_windows(word, !wrapped);
	if powershell_special(word) {
		Cow::Owned(single_quoted(&escaped))
	} else {
		escaped
	}
}

/// `word` as the Windows C runtime reads one argument: backslashes before a
/// quote doubled, quotes escaped, and `enclose`d in quotes when it has
/// whitespace or quotes.
#[cfg(windows)]
fn quote_windows(word: &str, enclose: bool) -> Cow<'_, str> {
	if word.is_empty() {
		return Cow::Borrowed("\"\"");
	}
	if !word.contains([' ', '\t', '"']) {
		return Cow::Borrowed(word);
	}
	let mut quoted = String::with_capacity(word.len() + 2);
	if enclose {
		quoted.push('"');
	}
	let mut backslashes = 0;
	for c in word.chars() {
		match c {
			'\\' => backslashes += 1,
			'"' => {
				quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
				quoted.push('"');
				backslashes = 0;
			},
			_ => {
				quoted.extend(std::iter::repeat_n('\\', backslashes));
				quoted.push(c);
				backslashes = 0;
			},
		}
	}
	// Trailing backslashes come before the closing quote (ours, or the one
	// PowerShell adds): doubled.
	quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
	if enclose {
		quoted.push('"');
	}
	Cow::Owned(quoted)
}
