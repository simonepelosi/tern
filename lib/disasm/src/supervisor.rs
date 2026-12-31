//! Multi-backend disassembler discovery and Python worker process supervision.
//!
//! Each open binary/database runs in its own isolated Python worker speaking
//! NDJSON v2 over a Unix domain socket (or loopback TCP port file on Windows),
//! authenticated by a per-session secret token (`OMP_DISASM_WORKER_TOKEN`).
//! The script it runs, its endpoint and its log live in a directory only the
//! user may enter, made for the session and removed with it.
//! Requests execute FIFO on a dedicated `Qos::User` supervisor thread, wake the
//! UI on every event via [`stencil_thread::Wake`], support live cancellation
//! (SIGINT for IDA/Binja on Unix; `{"interrupt": id}` frame for Ghidra and
//! Windows), and autosave dirty databases after 10 seconds of inactivity.

use std::{
	fs::File,
	io::{self, BufRead, BufReader, Read, Write},
	path::{Path, PathBuf},
	process::{Child, Command, Stdio},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use serde_json::{Value, json};
use stencil_os::fs::private_files;
use stencil_thread::{Builder, Qos, Wake};
use tempfile::TempDir;

use crate::{
	binja,
	error::{DisasmError, Result},
	ghidra, ida,
	ops::{DisasmEvent, DisasmOp, DisasmReply, OpenOptions as DisasmOpenOptions},
	store::{
		DatabaseLocation, FileLock, acquire_lock, hex_encode, locate_database, prepare_store_dir,
		remove_creation_leftovers,
	},
	types::{
		BackendChoice, BackendConfig, BackendId, BackendProbe, BinaryMeta, ProgressEvent,
		WorkerRuntime,
	},
};

/// Environment variable passing the per-connection authentication token to the
/// Python worker.
const WORKER_TOKEN_ENV: &str = "OMP_DISASM_WORKER_TOKEN";
/// Maximum wait for a newly spawned worker to begin accepting IPC connections.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Poll interval while dialing a starting worker's IPC endpoint.
const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// Idle period after which a dirty database is automatically saved.
const AUTOSAVE_IDLE: Duration = Duration::from_secs(10);
/// Grace period for a worker to exit cleanly after answering `close`.
const EXIT_GRACE: Duration = Duration::from_secs(10);
/// Tail bytes read from worker stderr/stdout log for crash diagnostics.
const LOG_TAIL_BYTES: u64 = 64 * 1024;
/// Maximum lines included from the worker log tail.
const LOG_TAIL_LINES: usize = 20;

/// Return the embedded Python worker script source for `backend`.
pub const fn worker_script(backend: BackendId) -> &'static str {
	match backend {
		BackendId::Ida => ida::WORKER_SCRIPT,
		BackendId::Ghidra => ghidra::WORKER_SCRIPT,
		BackendId::Binja => binja::WORKER_SCRIPT,
	}
}

/// Resolve which disassembler backend should open `path` under `config`.
///
/// Existing databases (`.i64`/`.idb`/`.bndb`) always route to their owning
/// backend unless [`BackendChoice::StaticOnly`] is selected.
pub fn resolve_active_backend(config: &BackendConfig, path: &Path) -> Option<BackendId> {
	if config.choice == BackendChoice::StaticOnly {
		return None;
	}
	if let Some(owner) = BackendId::database_owner(path) {
		return Some(owner);
	}
	match config.choice {
		BackendChoice::Auto => {
			if ida::probe(config).available {
				Some(BackendId::Ida)
			} else if ghidra::host_supported()
				&& (ghidra::probe(config).available || config.auto_provision_ghidra)
			{
				Some(BackendId::Ghidra)
			} else {
				None
			}
		},
		BackendChoice::Ida => Some(BackendId::Ida),
		BackendChoice::Ghidra => Some(BackendId::Ghidra),
		BackendChoice::Binja => Some(BackendId::Binja),
		BackendChoice::StaticOnly => None,
	}
}

/// Probe all supported disassembler backends for installation status and
/// versions.
pub fn probe_all(config: &BackendConfig) -> Vec<BackendProbe> {
	vec![ida::probe(config), ghidra::probe(config), binja::probe(config)]
}

/// Internal command delivered to the background supervisor thread.
enum SupervisorCmd {
	/// Execute an RPC operation and report its reply under `ticket`.
	Op { ticket: u64, op: DisasmOp },
	/// Shut down the worker cleanly (`None` = save only if dirty).
	Shutdown { save: Option<bool> },
}

/// Platform write half of the worker IPC connection.
enum WorkerWriter {
	#[cfg(unix)]
	Unix(std::os::unix::net::UnixStream),
	#[cfg(windows)]
	Tcp(std::net::TcpStream),
}

impl WorkerWriter {
	fn write_line(&mut self, json_line: &str) -> std::io::Result<()> {
		match self {
			#[cfg(unix)]
			Self::Unix(s) => {
				s.write_all(json_line.as_bytes())?;
				s.write_all(b"\n")?;
				s.flush()
			},
			#[cfg(windows)]
			Self::Tcp(s) => {
				s.write_all(json_line.as_bytes())?;
				s.write_all(b"\n")?;
				s.flush()
			},
		}
	}
}

/// Platform read half of the worker IPC connection.
enum WorkerReader {
	#[cfg(unix)]
	Unix(BufReader<std::os::unix::net::UnixStream>),
	#[cfg(windows)]
	Tcp(BufReader<std::net::TcpStream>),
}

impl WorkerReader {
	fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
		buf.clear();
		match self {
			#[cfg(unix)]
			Self::Unix(r) => r.read_line(buf),
			#[cfg(windows)]
			Self::Tcp(r) => r.read_line(buf),
		}
	}
}

/// Shared cancellation handle allowing [`DisasmSession::cancel_current`] to
/// interrupt an in-flight RPC immediately while the supervisor thread is
/// blocked reading the response line.
struct CancelState {
	worker_pid:          AtomicU32,
	current_rpc_id:      AtomicU64,
	use_frame_interrupt: AtomicBool,
	writer:              Mutex<Option<WorkerWriter>>,
}

impl CancelState {
	const fn new() -> Self {
		Self {
			worker_pid:          AtomicU32::new(0),
			current_rpc_id:      AtomicU64::new(0),
			use_frame_interrupt: AtomicBool::new(false),
			writer:              Mutex::new(None),
		}
	}

	fn interrupt(&self) {
		let req_id = self.current_rpc_id.load(Ordering::Acquire);
		if req_id == 0 {
			return;
		}
		if cfg!(windows) || self.use_frame_interrupt.load(Ordering::Acquire) {
			let frame = json!({ "interrupt": req_id }).to_string();
			if let Some(writer) = self.writer.lock().as_mut() {
				let _ = writer.write_line(&frame);
			}
			return;
		}
		#[cfg(unix)]
		{
			let pid = self.worker_pid.load(Ordering::Acquire);
			if pid != 0 {
				// SAFETY: `pid` is the positive process ID of our spawned child
				// Python worker; sending `SIGINT` requests cooperative interruption
				// of the active RPC.
				let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
			}
		}
	}
}

/// Asynchronous handle to a supervised disassembler backend session.
pub struct DisasmSession {
	cmd_tx:      Sender<SupervisorCmd>,
	event_rx:    Receiver<DisasmEvent>,
	next_ticket: AtomicU64,
	closed:      AtomicBool,
	cancel:      Arc<CancelState>,
}

/// The backend's end of a [`DisasmSession`]: the operations asked for and the
/// events answering them.
pub struct DisasmPeer {
	cmd_rx:   Receiver<SupervisorCmd>,
	event_tx: Sender<DisasmEvent>,
	wake:     Wake,
}

impl DisasmPeer {
	/// The next operation and the ticket its reply goes under, waiting for one;
	/// `None` once the session closed.
	pub fn recv(&self) -> Option<(u64, DisasmOp)> {
		match self.cmd_rx.recv() {
			Ok(SupervisorCmd::Op { ticket, op }) => Some((ticket, op)),
			Ok(SupervisorCmd::Shutdown { .. }) | Err(_) => None,
		}
	}

	/// The next operation already asked for, if any.
	pub fn try_recv(&self) -> Option<(u64, DisasmOp)> {
		match self.cmd_rx.try_recv() {
			Ok(SupervisorCmd::Op { ticket, op }) => Some((ticket, op)),
			Ok(SupervisorCmd::Shutdown { .. }) | Err(_) => None,
		}
	}

	/// Sends `event` to the session.
	pub fn send(&self, event: DisasmEvent) {
		Emit { tx: &self.event_tx, wake: &self.wake }.send(event);
	}
}

impl DisasmSession {
	/// A session whose backend is the caller, at the other end.
	pub fn pair(wake: Wake) -> (Self, DisasmPeer) {
		let (cmd_tx, cmd_rx) = flume::unbounded();
		let (event_tx, event_rx) = flume::unbounded();
		let session = Self {
			cmd_tx,
			event_rx,
			next_ticket: AtomicU64::new(1),
			closed: AtomicBool::new(false),
			cancel: Arc::new(CancelState::new()),
		};
		(session, DisasmPeer { cmd_rx, event_tx, wake })
	}

	/// Spawn a background supervisor thread that resolves the backend, prepares
	/// the database store, starts and authenticates the Python worker, opens the
	/// binary, and services [`DisasmOp`]s.
	pub fn start(opts: DisasmOpenOptions, wake: Wake) -> Self {
		let (session, DisasmPeer { cmd_rx, event_tx, wake }) = Self::pair(wake);
		let cancel = Arc::clone(&session.cancel);

		let spawn_res = Builder::new("disasm-supervisor", Qos::User).spawn(move || {
			run_supervisor(opts, cmd_rx, event_tx, wake, cancel);
		});
		if let Err(err) = spawn_res {
			tracing::error!(error = %err, "failed to spawn disasm-supervisor thread");
		}
		session
	}

	/// Enqueue a [`DisasmOp`] and return its monotonic ticket ID (matched on
	/// [`DisasmEvent::Reply`]).
	pub fn submit(&self, op: DisasmOp) -> u64 {
		let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
		let _ = self.cmd_tx.send(SupervisorCmd::Op { ticket, op });
		ticket
	}

	/// Interrupt the currently executing worker RPC, if any.
	pub fn cancel_current(&self) {
		self.cancel.interrupt();
	}

	/// Non-blocking poll for the next [`DisasmEvent`] emitted by the supervisor.
	pub fn try_recv(&self) -> Option<DisasmEvent> {
		self.event_rx.try_recv().ok()
	}

	/// Request clean worker shutdown, optionally saving dirty changes first.
	pub fn shutdown(&self, save: bool) {
		if !self.closed.swap(true, Ordering::AcqRel) {
			let _ = self
				.cmd_tx
				.send(SupervisorCmd::Shutdown { save: Some(save) });
		}
	}
}

impl Drop for DisasmSession {
	fn drop(&mut self) {
		if !self.closed.swap(true, Ordering::AcqRel) {
			let _ = self.cmd_tx.send(SupervisorCmd::Shutdown { save: None });
		}
	}
}

// ---------------------------------------------------------------------------
// Background supervisor thread
// ---------------------------------------------------------------------------

struct Emit<'a> {
	tx:   &'a Sender<DisasmEvent>,
	wake: &'a Wake,
}

impl Emit<'_> {
	fn send(&self, event: DisasmEvent) {
		let _ = self.tx.send(event);
		self.wake.wake();
	}

	fn progress(&self, phase: impl Into<String>, detail: impl Into<String>, percent: Option<u8>) {
		self.send(DisasmEvent::Progress(ProgressEvent {
			phase: phase.into(),
			detail: detail.into(),
			percent,
		}));
	}
}

fn run_supervisor(
	opts: DisasmOpenOptions,
	cmd_rx: Receiver<SupervisorCmd>,
	event_tx: Sender<DisasmEvent>,
	wake: Wake,
	cancel: Arc<CancelState>,
) {
	let emit = Emit { tx: &event_tx, wake: &wake };

	let Some(backend) = opts
		.backend
		.or_else(|| resolve_active_backend(&opts.config, &opts.path))
	else {
		emit.send(DisasmEvent::OpenFailed {
			message: String::from("no disassembler backend configured or installed (static mode)"),
		});
		return;
	};

	emit.progress(
		format!("Resolving {} runtime", backend.label()),
		opts.path.display().to_string(),
		Some(5),
	);

	let runtime = match resolve_worker_runtime(backend, &opts.config, &emit) {
		Ok(rt) => rt,
		Err(err) => {
			emit.send(DisasmEvent::OpenFailed { message: err.to_string() });
			return;
		},
	};

	emit.progress(
		format!("Preparing {} database", backend.label()),
		opts.path.display().to_string(),
		Some(20),
	);

	let mut loc = match locate_database(
		backend,
		&opts.path,
		opts.slice_arch.as_deref(),
		opts.config.store_root.as_deref(),
	) {
		Ok(loc) => loc,
		Err(err) => {
			emit.send(DisasmEvent::OpenFailed { message: err.to_string() });
			return;
		},
	};

	let lock = match acquire_lock(&loc.lock_target) {
		Ok(lock) => lock,
		Err(err) => {
			emit.send(DisasmEvent::OpenFailed { message: err.to_string() });
			return;
		},
	};

	if let Err(err) = prepare_store_dir(backend, &mut loc) {
		emit.send(DisasmEvent::OpenFailed { message: err.to_string() });
		return;
	}

	emit.progress(format!("Starting {} worker", backend.label()), loc.id.clone(), Some(40));

	let mut worker = match WorkerProcess::spawn(backend, &loc, &runtime, lock, &cancel) {
		Ok(w) => w,
		Err(err) => {
			if !loc.is_inplace && loc.is_new {
				remove_creation_leftovers(&loc);
			}
			emit.send(DisasmEvent::OpenFailed { message: err.to_string() });
			return;
		},
	};

	emit.progress(
		format!("Analyzing with {}", backend.label()),
		loc.open_path.display().to_string(),
		Some(65),
	);

	let project_dir = worker
		.alias_project_path()
		.unwrap_or_else(|| loc.dir.clone());
	let open_params = json!({
		"path": loc.open_path.to_string_lossy(),
		"new": loc.is_new,
		"binary": loc.staged_path.to_string_lossy(),
		"project": project_dir.to_string_lossy(),
	});

	let open_val = match worker.rpc("open", open_params) {
		Ok(val) => val,
		Err(err) => {
			worker.kill();
			if !loc.is_inplace && loc.is_new {
				remove_creation_leftovers(&loc);
			}
			emit.send(DisasmEvent::OpenFailed { message: err.to_string() });
			return;
		},
	};

	let meta = parse_open_meta(backend, &loc, open_val);
	let mut db_path = meta
		.db_path
		.clone()
		.unwrap_or_else(|| loc.open_path.display().to_string());
	let mut exec_since_save = false;

	emit.send(DisasmEvent::Opened { meta, dirty: worker.dirty });

	// Service incoming operations FIFO with idle autosave when dirty.
	loop {
		let next_cmd = if worker.dirty {
			match cmd_rx.recv_timeout(AUTOSAVE_IDLE) {
				Ok(cmd) => Some(cmd),
				Err(RecvTimeoutError::Timeout) => {
					match worker.rpc("save", json!({})) {
						Ok(val) => {
							exec_since_save = false;
							let saved_path = extract_saved_path(&val, &db_path);
							db_path.clone_from(&saved_path);
							emit.send(DisasmEvent::AutoSaved { path: saved_path });
						},
						Err(err) => {
							tracing::warn!(error = %err, id = %loc.id, "disasm idle autosave failed");
							if worker.has_exited() {
								emit.send(DisasmEvent::WorkerExited { message: worker.exit_message() });
								break;
							}
						},
					}
					continue;
				},
				Err(RecvTimeoutError::Disconnected) => None,
			}
		} else {
			cmd_rx.recv().ok()
		};

		let Some(cmd) = next_cmd else {
			// Channel dropped: close gracefully saving if needed.
			let should_save = worker.dirty || exec_since_save;
			let _ = worker.close_gracefully(should_save);
			break;
		};

		match cmd {
			SupervisorCmd::Shutdown { save } => {
				let should_save = save.unwrap_or(worker.dirty || exec_since_save);
				let _ = worker.close_gracefully(should_save);
				break;
			},
			SupervisorCmd::Op { ticket, op } => {
				if let DisasmOp::Close { save } = op {
					let res = worker.close_gracefully(save).map(|()| DisasmReply::Closed);
					emit.send(DisasmEvent::Reply { ticket, result: res, dirty: worker.dirty });
					break;
				}

				let is_exec = matches!(op, DisasmOp::Exec { .. } | DisasmOp::RunScriptFile { .. });
				let is_save = matches!(op, DisasmOp::Save);
				let (method, params) = encode_op(&op);

				match worker.rpc(method, params) {
					Ok(val) => {
						if is_exec {
							exec_since_save = true;
						} else if is_save {
							exec_since_save = false;
						}
						let reply = decode_reply(&op, val, &db_path);
						if let Ok(DisasmReply::Saved { ref path }) = reply {
							db_path.clone_from(path);
						}
						emit.send(DisasmEvent::Reply { ticket, result: reply, dirty: worker.dirty });
					},
					Err(err) => {
						let exited = worker.has_exited();
						emit.send(DisasmEvent::Reply { ticket, result: Err(err), dirty: worker.dirty });
						if exited {
							emit.send(DisasmEvent::WorkerExited { message: worker.exit_message() });
							break;
						}
					},
				}
			},
		}
	}
}

/// Resolve the Python runtime for `backend`, forwarding progress notifications
/// for Ghidra.
fn resolve_worker_runtime(
	backend: BackendId,
	config: &BackendConfig,
	emit: &Emit<'_>,
) -> Result<WorkerRuntime> {
	match backend {
		BackendId::Ida => ida::resolve_runtime(config),
		BackendId::Binja => binja::resolve_runtime(config),
		BackendId::Ghidra => ghidra::resolve_runtime(config, &|ev| {
			emit.send(DisasmEvent::Progress(ev));
		}),
	}
}

/// Parse the `open` RPC JSON payload into [`BinaryMeta`], filling defaults from
/// `backend` and `loc`.
fn parse_open_meta(backend: BackendId, loc: &DatabaseLocation, val: Value) -> BinaryMeta {
	let idb_fallback = val.get("idb").and_then(Value::as_str).map(str::to_owned);
	let mut meta: BinaryMeta = serde_json::from_value(val).unwrap_or_default();
	if meta.backend.is_none() {
		meta.backend = Some(backend);
	}
	if meta.backend_label.is_empty() {
		backend.label().clone_into(&mut meta.backend_label);
	}
	if meta.module.is_empty() {
		loc.source_path
			.file_name()
			.and_then(|n| n.to_str())
			.unwrap_or("binary")
			.clone_into(&mut meta.module);
	}
	if meta.db_path.is_none() {
		meta.db_path = idb_fallback.or_else(|| Some(loc.open_path.display().to_string()));
	}
	if meta.fat.is_none() {
		meta.fat.clone_from(&loc.fat);
	}
	meta
}

fn extract_saved_path(val: &Value, fallback: &str) -> String {
	val.get("path")
		.or_else(|| val.get("idb"))
		.and_then(Value::as_str)
		.map_or_else(|| fallback.to_owned(), str::to_owned)
}

// ---------------------------------------------------------------------------
// Worker process lifecycle & NDJSON v2 RPC framing
// ---------------------------------------------------------------------------

/// One worker's files, in a randomly named directory only the user may enter:
/// the script it runs, its IPC endpoint, its log and Ghidra's project link.
/// Dropping it removes the directory.
struct SessionDir(TempDir);

impl SessionDir {
	fn create() -> io::Result<Self> {
		let mut builder = tempfile::Builder::new();
		// Ghidra refuses project paths with a hidden component, so no leading
		// dot.
		builder.prefix("tern-disasm-");
		#[cfg(unix)]
		{
			use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};
			builder.permissions(Permissions::from_mode(0o700));
		}
		builder.tempdir().map(Self)
	}

	/// Write the embedded worker script of `backend` and return its path.
	fn stage_script(&self, backend: BackendId) -> io::Result<PathBuf> {
		let path = self.0.path().join(format!("{}_worker.py", backend.code()));
		create_file(&path)?.write_all(worker_script(backend).as_bytes())?;
		Ok(path)
	}

	/// The worker's Unix socket, or on Windows the file naming its TCP port.
	fn endpoint(&self) -> PathBuf {
		self.0.path().join(if cfg!(windows) {
			"worker.port"
		} else {
			"worker.sock"
		})
	}

	fn log(&self) -> PathBuf {
		self.0.path().join("worker.log")
	}

	/// Link to the store directory, for backends that
	/// [need an alias](BackendId::needs_project_alias).
	fn project(&self) -> PathBuf {
		self.0.path().join("project")
	}
}

/// Create a file only the user may read, failing if anything is at `path`.
fn create_file(path: &Path) -> io::Result<File> {
	private_files().write(true).create_new(true).open(path)
}

struct WorkerProcess {
	backend: BackendId,
	id:      String,
	child:   Child,
	reader:  WorkerReader,
	cancel:  Arc<CancelState>,
	dir:     SessionDir,
	_lock:   FileLock,
	next_id: u64,
	/// Whether the database has unsaved changes, as last reported.
	dirty:   bool,
}

impl WorkerProcess {
	fn spawn(
		backend: BackendId,
		loc: &DatabaseLocation,
		runtime: &WorkerRuntime,
		lock: FileLock,
		cancel: &Arc<CancelState>,
	) -> Result<Self> {
		let token = generate_token()?;
		let dir = SessionDir::create()?;
		let script_path = dir.stage_script(backend)?;
		let endpoint = dir.endpoint();
		let log_path = dir.log();
		let log_file = create_file(&log_path)?;
		let log_err = log_file.try_clone()?;
		if backend.needs_project_alias() {
			create_dir_link(&loc.dir, &dir.project())?;
		}

		let listen_flag = if cfg!(windows) {
			"--port-file"
		} else {
			"--socket"
		};

		let mut cmd = Command::new(&runtime.python_path);
		cmd.arg("-u")
			.arg(&script_path)
			.arg(listen_flag)
			.arg(&endpoint)
			.current_dir(&loc.dir)
			.stdin(Stdio::null())
			.stdout(Stdio::from(log_file))
			.stderr(Stdio::from(log_err))
			.env(WORKER_TOKEN_ENV, &token);

		for (k, v) in &runtime.env {
			cmd.env(k, v);
		}

		#[cfg(windows)]
		{
			use std::os::windows::process::CommandExt as _;
			const CREATE_NO_WINDOW: u32 = 0x0800_0000;
			cmd.creation_flags(CREATE_NO_WINDOW);
		}

		let mut child = cmd.spawn().map_err(|err| {
			DisasmError::Worker(format!(
				"failed to spawn {} Python worker ({}): {err}",
				backend.label(),
				runtime.python_path.display()
			))
		})?;

		let child_pid = child.id();
		cancel.worker_pid.store(child_pid, Ordering::Release);
		cancel
			.use_frame_interrupt
			.store(matches!(backend, BackendId::Ghidra), Ordering::Release);

		let (reader, mut writer) = match connect_with_retry(&mut child, &endpoint, &log_path, backend)
		{
			Ok(pair) => pair,
			Err(err) => {
				let _ = child.kill();
				let _ = child.wait();
				return Err(err);
			},
		};

		// Authenticate connection with token frame as the first line.
		let auth_frame = json!({ "token": token }).to_string();
		if let Err(err) = writer.write_line(&auth_frame) {
			let _ = child.kill();
			let _ = child.wait();
			return Err(DisasmError::Worker(format!("failed to authenticate worker: {err}")));
		}

		*cancel.writer.lock() = Some(writer);

		Ok(Self {
			backend,
			id: loc.id.clone(),
			child,
			reader,
			cancel: Arc::clone(cancel),
			dir,
			_lock: lock,
			next_id: 1,
			dirty: false,
		})
	}

	fn alias_project_path(&self) -> Option<PathBuf> {
		self
			.backend
			.needs_project_alias()
			.then(|| self.dir.project())
	}

	fn has_exited(&mut self) -> bool {
		matches!(self.child.try_wait(), Ok(Some(_)))
	}

	fn exit_message(&mut self) -> String {
		let status = self
			.child
			.try_wait()
			.ok()
			.flatten()
			.map_or_else(|| String::from("exited"), |s| format!("exited ({s})"));
		let tail = read_log_tail(&self.dir.log());
		if tail.is_empty() {
			format!("{} worker for {} {status}", self.backend.label(), self.id)
		} else {
			format!("{} worker for {} {status}: {tail}", self.backend.label(), self.id)
		}
	}

	fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
		let id = self.next_id;
		self.next_id += 1;

		let frame = json!({
			"id": id,
			"method": method,
			"params": params,
		})
		.to_string();

		self.cancel.current_rpc_id.store(id, Ordering::Release);
		let write_res = {
			let mut guard = self.cancel.writer.lock();
			match guard.as_mut() {
				Some(w) => w.write_line(&frame),
				None => Err(std::io::Error::new(
					std::io::ErrorKind::NotConnected,
					"worker IPC connection is closed",
				)),
			}
		};
		if let Err(err) = write_res {
			self.cancel.current_rpc_id.store(0, Ordering::Release);
			return Err(DisasmError::Worker(format!(
				"failed to send {method} to {} worker: {err}",
				self.backend.label()
			)));
		}

		let mut line = String::new();
		let outcome = loop {
			match self.reader.read_line(&mut line) {
				Ok(0) => {
					break Err(DisasmError::Worker(self.exit_message()));
				},
				Ok(_) => {
					let trimmed = line.trim();
					if trimmed.is_empty() {
						continue;
					}
					let parsed: Value = match serde_json::from_str(trimmed) {
						Ok(v) => v,
						Err(err) => {
							tracing::warn!(
								error = %err,
								backend = self.backend.code(),
								"worker wrote non-JSON protocol line"
							);
							continue;
						},
					};
					let Some(resp_id) = parsed.get("id").and_then(Value::as_u64) else {
						continue;
					};
					if resp_id != id {
						continue;
					}
					let (result, dirty) = decode_response(parsed, self.dirty);
					self.dirty = dirty;
					break result;
				},
				Err(err) => {
					break Err(DisasmError::Worker(format!(
						"{} worker read failed: {err}",
						self.backend.label()
					)));
				},
			}
		};

		self.cancel.current_rpc_id.store(0, Ordering::Release);
		outcome
	}

	fn close_gracefully(&mut self, save: bool) -> Result<()> {
		let res = self.rpc("close", json!({ "save": save }));
		*self.cancel.writer.lock() = None;
		self.cancel.worker_pid.store(0, Ordering::Release);

		let deadline = Instant::now() + EXIT_GRACE;
		while Instant::now() < deadline {
			if matches!(self.child.try_wait(), Ok(Some(_))) {
				return res.map(|_| ());
			}
			std::thread::sleep(Duration::from_millis(50));
		}
		let _ = self.child.kill();
		let _ = self.child.wait();
		res.map(|_| ())
	}

	fn kill(&mut self) {
		*self.cancel.writer.lock() = None;
		self.cancel.worker_pid.store(0, Ordering::Release);
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// Dial the worker IPC listener in a retry loop until it accepts, exits, or
/// times out.
fn connect_with_retry(
	child: &mut Child,
	endpoint: &Path,
	log_path: &Path,
	backend: BackendId,
) -> Result<(WorkerReader, WorkerWriter)> {
	let deadline = Instant::now() + CONNECT_TIMEOUT;
	loop {
		if let Ok(Some(status)) = child.try_wait() {
			let tail = read_log_tail(log_path);
			let detail = if tail.is_empty() {
				format!("{} worker exited during startup ({status})", backend.label())
			} else {
				format!("{} worker exited during startup ({status}): {tail}", backend.label())
			};
			return Err(DisasmError::Worker(detail));
		}

		if let Some(pair) = try_dial(endpoint) {
			return Ok(pair);
		}

		if Instant::now() >= deadline {
			let tail = read_log_tail(log_path);
			let detail = if tail.is_empty() {
				format!(
					"{} worker did not accept a connection within {}s",
					backend.label(),
					CONNECT_TIMEOUT.as_secs()
				)
			} else {
				format!(
					"{} worker did not accept a connection within {}s: {tail}",
					backend.label(),
					CONNECT_TIMEOUT.as_secs()
				)
			};
			return Err(DisasmError::Worker(detail));
		}

		std::thread::sleep(CONNECT_RETRY);
	}
}

fn try_dial(endpoint: &Path) -> Option<(WorkerReader, WorkerWriter)> {
	#[cfg(unix)]
	{
		use std::os::unix::net::UnixStream;
		let stream = UnixStream::connect(endpoint).ok()?;
		let writer = stream.try_clone().ok()?;
		Some((WorkerReader::Unix(BufReader::new(stream)), WorkerWriter::Unix(writer)))
	}
	#[cfg(windows)]
	{
		use std::net::TcpStream;
		let text = std::fs::read_to_string(endpoint).ok()?;
		let port: u16 = text.trim().parse().ok()?;
		let stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
		let writer = stream.try_clone().ok()?;
		Some((WorkerReader::Tcp(BufReader::new(stream)), WorkerWriter::Tcp(writer)))
	}
}

/// Generate a 256-bit hex secret token for authenticating the worker IPC
/// connection, from the OS's randomness.
fn generate_token() -> io::Result<String> {
	let mut secret = [0u8; 32];
	getrandom::fill(&mut secret).map_err(io::Error::other)?;
	Ok(hex_encode(&secret))
}

/// Create a directory symlink (Unix) or junction (Windows) for Ghidra
/// projects. A Windows symlink needs Developer Mode or an elevated
/// privilege; a junction needs neither.
fn create_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
	#[cfg(unix)]
	{
		std::os::unix::fs::symlink(target, link)
	}
	#[cfg(windows)]
	{
		stencil_os::fs::junction(target, link)
	}
}

/// Read the last lines of the worker log file for error diagnostics.
fn read_log_tail(log_path: &Path) -> String {
	let Ok(mut file) = File::open(log_path) else {
		return String::new();
	};
	let len = file.metadata().map_or(0, |m| m.len());
	if len > LOG_TAIL_BYTES {
		use std::io::{Seek, SeekFrom};
		let _ = file.seek(SeekFrom::Start(len - LOG_TAIL_BYTES));
	}
	let mut buf = String::new();
	let _ = file.read_to_string(&mut buf);
	let lines: Vec<&str> = buf.trim_end().lines().collect();
	let start = lines.len().saturating_sub(LOG_TAIL_LINES);
	lines[start..].join("\n")
}

// ---------------------------------------------------------------------------
// NDJSON v2 method / reply mapping
// ---------------------------------------------------------------------------

fn encode_op(op: &DisasmOp) -> (&'static str, Value) {
	match op {
		DisasmOp::NavBand { buckets } => ("nav_band", json!({ "buckets": buckets })),
		DisasmOp::LinearMetrics => ("linear_metrics", json!({})),
		DisasmOp::LinearSlice { start_row, count } => {
			("linear_slice", json!({ "start_row": start_row, "count": count }))
		},
		DisasmOp::LinearLocate { ea } => ("linear_locate", json!({ "ea": ea })),
		DisasmOp::Cfg { func_ea } => ("cfg", json!({ "func_ea": func_ea })),
		DisasmOp::CallGraph { ea, depth, dir } => {
			("call_graph", json!({ "ea": ea, "depth": depth, "dir": dir }))
		},
		DisasmOp::Decompile { func_ea, il_level } => {
			("decompile", json!({ "func_ea": func_ea, "il_level": il_level }))
		},
		DisasmOp::ListFunctions { offset, limit, filter, sort, named_only, folder } => (
			"list_functions",
			json!({
				"offset": offset,
				"limit": limit,
				"filter": filter,
				"sort": sort,
				"named_only": named_only,
				"folder": folder,
			}),
		),
		DisasmOp::ListFunctionFolders { named_only } => {
			("list_function_folders", json!({ "named_only": named_only }))
		},
		DisasmOp::CreateFunctionFolder { path, functions } => {
			("create_function_folder", json!({ "path": path, "functions": functions }))
		},
		DisasmOp::RenameFunctionFolder { path, new_path } => {
			("rename_function_folder", json!({ "path": path, "new_path": new_path }))
		},
		DisasmOp::DeleteFunctionFolder { path } => {
			("delete_function_folder", json!({ "path": path }))
		},
		DisasmOp::MoveFunctions { functions, folder } => {
			("move_functions", json!({ "functions": functions, "folder": folder }))
		},
		DisasmOp::ListStrings { offset, limit, filter, sort } => (
			"list_strings",
			json!({ "offset": offset, "limit": limit, "filter": filter, "sort": sort }),
		),
		DisasmOp::ListImports { offset, limit, filter } => {
			("list_imports", json!({ "offset": offset, "limit": limit, "filter": filter }))
		},
		DisasmOp::ListExports { offset, limit, filter } => {
			("list_exports", json!({ "offset": offset, "limit": limit, "filter": filter }))
		},
		DisasmOp::ListSegments => ("list_segments", json!({})),
		DisasmOp::ListTypes { offset, limit, filter } => {
			("list_types", json!({ "offset": offset, "limit": limit, "filter": filter }))
		},
		DisasmOp::TypeDetail { name } => ("type_detail", json!({ "name": name })),
		DisasmOp::Xrefs { ea } => ("xrefs", json!({ "ea": ea })),
		DisasmOp::ReadBytes { ea, size } => ("read_bytes", json!({ "ea": ea, "size": size })),
		DisasmOp::EaInfo { ea } => ("ea_info", json!({ "ea": ea })),
		DisasmOp::Search { kind, query, limit } => {
			("search", json!({ "kind": kind, "query": query, "limit": limit }))
		},
		DisasmOp::PatchedBytes => ("patched_bytes", json!({})),
		DisasmOp::Rename { target, name } => ("rename", json!({ "target": target, "name": name })),
		DisasmOp::RenameLvar { func_ea, old_name, new_name } => {
			("rename_lvar", json!({ "func_ea": func_ea, "old_name": old_name, "new_name": new_name }))
		},
		DisasmOp::Comment { ea, text, repeatable, kind } => {
			("comment", json!({ "ea": ea, "text": text, "repeatable": repeatable, "kind": kind }))
		},
		DisasmOp::SetType { target, decl } => ("set_type", json!({ "target": target, "decl": decl })),
		DisasmOp::UpsertType { decl } => ("upsert_type", json!({ "decl": decl })),
		DisasmOp::DeleteType { name } => ("delete_type", json!({ "name": name })),
		DisasmOp::MakeCode { ea } => ("make_code", json!({ "ea": ea })),
		DisasmOp::MakeData { ea, size } => ("make_data", json!({ "ea": ea, "size": size })),
		DisasmOp::MakeString { ea } => ("make_string", json!({ "ea": ea })),
		DisasmOp::MakeArray { ea, count } => ("make_array", json!({ "ea": ea, "count": count })),
		DisasmOp::Undefine { ea } => ("undefine", json!({ "ea": ea })),
		DisasmOp::MakeFunction { ea } => ("make_function", json!({ "ea": ea })),
		DisasmOp::SetOperandRepr { ea, op_index, repr } => {
			("set_operand_repr", json!({ "ea": ea, "op_index": op_index, "repr": repr }))
		},
		DisasmOp::PatchBytes { ea, bytes } => ("patch_bytes", json!({ "ea": ea, "bytes": bytes })),
		DisasmOp::Undo => ("undo", json!({})),
		DisasmOp::Redo => ("redo", json!({})),
		DisasmOp::Exec { code } => ("exec", json!({ "code": code })),
		DisasmOp::Save => ("save", json!({})),
		DisasmOp::Close { save } => ("close", json!({ "save": save })),
		DisasmOp::MakeStringEx { ea, encoding, length } => {
			("make_string_ex", json!({ "ea": ea, "encoding": encoding, "length": length }))
		},
		DisasmOp::MakeDataEx { ea, kind, struct_name, count } => (
			"make_data_ex",
			json!({ "ea": ea, "kind": kind, "struct_name": struct_name, "count": count }),
		),
		DisasmOp::SetOperandReprEx { ea, op_index, repr, target, delta } => (
			"set_operand_repr_ex",
			json!({
				"ea": ea,
				"op_index": op_index,
				"repr": repr,
				"target": target,
				"delta": delta,
			}),
		),
		DisasmOp::DeleteFunction { ea } => ("delete_function", json!({ "ea": ea })),
		DisasmOp::EditFunction { ea, start_ea, end_ea, noreturn, library, thunk, color } => (
			"edit_function",
			json!({
				"ea": ea,
				"start_ea": start_ea,
				"end_ea": end_ea,
				"noreturn": noreturn,
				"library": library,
				"thunk": thunk,
				"color": color,
			}),
		),
		DisasmOp::SetFuncEnd { ea, end_ea } => {
			("set_func_end", json!({ "ea": ea, "end_ea": end_ea }))
		},
		DisasmOp::GetStackFrame { func_ea } => ("get_stack_frame", json!({ "func_ea": func_ea })),
		DisasmOp::RenameStackVar { func_ea, offset, name } => {
			("rename_stack_var", json!({ "func_ea": func_ea, "offset": offset, "name": name }))
		},
		DisasmOp::SetStackVarType { func_ea, offset, decl } => {
			("set_stack_var_type", json!({ "func_ea": func_ea, "offset": offset, "decl": decl }))
		},
		DisasmOp::SetSpDelta { func_ea, ea, delta } => {
			("set_sp_delta", json!({ "func_ea": func_ea, "ea": ea, "delta": delta }))
		},
		DisasmOp::RenameRegister { func_ea, reg, name, comment } => (
			"rename_register",
			json!({ "func_ea": func_ea, "reg": reg, "name": name, "comment": comment }),
		),
		DisasmOp::DecompileEx { func_ea, il_level, options } => {
			("decompile_ex", json!({ "func_ea": func_ea, "il_level": il_level, "options": options }))
		},
		DisasmOp::SetLvarType { func_ea, name, decl } => {
			("set_lvar_type", json!({ "func_ea": func_ea, "name": name, "decl": decl }))
		},
		DisasmOp::SetLvarComment { func_ea, name, text } => {
			("set_lvar_comment", json!({ "func_ea": func_ea, "name": name, "text": text }))
		},
		DisasmOp::MapLvar { func_ea, src_name, dst_name } => {
			("map_lvar", json!({ "func_ea": func_ea, "src_name": src_name, "dst_name": dst_name }))
		},
		DisasmOp::UnmapLvar { func_ea, name } => {
			("unmap_lvar", json!({ "func_ea": func_ea, "name": name }))
		},
		DisasmOp::ForceCallType { func_ea, call_ea, decl } => {
			("force_call_type", json!({ "func_ea": func_ea, "call_ea": call_ea, "decl": decl }))
		},
		DisasmOp::ResetDecompiler { func_ea } => ("reset_decompiler", json!({ "func_ea": func_ea })),
		DisasmOp::CopyPseudoComments { func_ea } => {
			("copy_pseudo_comments", json!({ "func_ea": func_ea }))
		},
		DisasmOp::ListNames { offset, limit, filter, sort } => {
			("list_names", json!({ "offset": offset, "limit": limit, "filter": filter, "sort": sort }))
		},
		DisasmOp::ListProblems { offset, limit } => {
			("list_problems", json!({ "offset": offset, "limit": limit }))
		},
		DisasmOp::ListTypeLibs => ("list_type_libs", json!({})),
		DisasmOp::LoadTypeLib { name } => ("load_type_lib", json!({ "name": name })),
		DisasmOp::ListSignatures => ("list_signatures", json!({})),
		DisasmOp::ApplySignature { name } => ("apply_signature", json!({ "name": name })),
		DisasmOp::XrefTree { ea, dir, depth } => {
			("xref_tree", json!({ "ea": ea, "dir": dir, "depth": depth }))
		},
		DisasmOp::FindNext { ea, kind, backward } => {
			("find_next", json!({ "ea": ea, "kind": kind, "backward": backward }))
		},
		DisasmOp::FindRegAccess { ea, reg, find_def, backward } => (
			"find_reg_access",
			json!({ "ea": ea, "reg": reg, "find_def": find_def, "backward": backward }),
		),
		DisasmOp::EvalExpr { expr, ea } => ("eval_expr", json!({ "expr": expr, "ea": ea })),
		DisasmOp::Assemble { ea, text, patch } => {
			("assemble", json!({ "ea": ea, "text": text, "patch": patch }))
		},
		DisasmOp::RevertPatch { ea, size } => ("revert_patch", json!({ "ea": ea, "size": size })),
		DisasmOp::SetItemColor { ea, color } => {
			("set_item_color", json!({ "ea": ea, "color": color }))
		},
		DisasmOp::EditSegment { ea, name, class, perms } => {
			("edit_segment", json!({ "ea": ea, "name": name, "class": class, "perms": perms }))
		},
		DisasmOp::RebaseProgram { delta } => ("rebase_program", json!({ "delta": delta })),
		DisasmOp::Reanalyze { start_ea, end_ea } => {
			("reanalyze", json!({ "start_ea": start_ea, "end_ea": end_ea }))
		},
		DisasmOp::LoadHeader { path } => ("load_header", json!({ "path": path })),
		DisasmOp::ExportFile { kind, path, func_ea } => {
			("export_file", json!({ "kind": kind, "path": path, "func_ea": func_ea }))
		},
		DisasmOp::RunScriptFile { path } => ("run_script_file", json!({ "path": path })),
	}
}

/// The outcome in a worker's response frame, and whether the database now has
/// unsaved changes. Not every worker says so with an error; the database is
/// then as dirty as it was.
fn decode_response(mut response: Value, was_dirty: bool) -> (Result<Value>, bool) {
	let dirty = response.get("dirty").and_then(Value::as_bool);
	if response.get("ok").and_then(Value::as_bool) == Some(true) {
		let result = response.get_mut("result").map_or_default(Value::take);
		return (Ok(result), dirty.unwrap_or(false));
	}
	let err_obj = response.get("error");
	let kind = err_obj
		.and_then(|e| e.get("type").or_else(|| e.get("kind")))
		.and_then(Value::as_str)
		.unwrap_or("WorkerError")
		.to_owned();
	let message = err_obj
		.and_then(|e| e.get("message"))
		.and_then(Value::as_str)
		.unwrap_or("worker request failed")
		.to_owned();
	let error =
		if kind.eq_ignore_ascii_case("KeyboardInterrupt") || kind.eq_ignore_ascii_case("Cancelled") {
			DisasmError::Cancelled(message)
		} else {
			DisasmError::Rpc { kind, message }
		};
	(Err(error), dirty.unwrap_or(was_dirty))
}

fn decode_optional_ea(val: &Value) -> Option<u64> {
	if val.is_null() {
		None
	} else if let Some(ea) = val.as_u64() {
		Some(ea)
	} else {
		val.get("ea").and_then(Value::as_u64)
	}
}

fn decode_vec_or_items<T: serde::de::DeserializeOwned>(val: Value) -> Result<Vec<T>> {
	if let Some(items) = val.as_object().and_then(|m| m.get("items")) {
		return Ok(serde_json::from_value(items.clone())?);
	}
	Ok(serde_json::from_value(val)?)
}

fn decode_reply(op: &DisasmOp, val: Value, fallback_db_path: &str) -> Result<DisasmReply> {
	Ok(match op {
		DisasmOp::NavBand { .. } => DisasmReply::NavBand(serde_json::from_value(val)?),
		DisasmOp::LinearMetrics => DisasmReply::LinearMetrics(serde_json::from_value(val)?),
		DisasmOp::LinearSlice { .. } => DisasmReply::LinearSlice(serde_json::from_value(val)?),
		DisasmOp::LinearLocate { .. } => {
			let row = if val.is_null() {
				None
			} else if let Some(n) = val.as_u64() {
				Some(n)
			} else {
				val.get("row_idx")
					.or_else(|| val.get("row"))
					.and_then(Value::as_u64)
			};
			DisasmReply::LinearLocate(row)
		},
		DisasmOp::Cfg { .. } => DisasmReply::Cfg(serde_json::from_value(val)?),
		DisasmOp::CallGraph { .. } => DisasmReply::CallGraph(serde_json::from_value(val)?),
		DisasmOp::Decompile { .. } | DisasmOp::DecompileEx { .. } => {
			DisasmReply::Decompile(serde_json::from_value(val)?)
		},
		DisasmOp::ListFunctions { .. } => DisasmReply::Functions(serde_json::from_value(val)?),
		DisasmOp::ListFunctionFolders { .. } => {
			DisasmReply::FunctionFolders(serde_json::from_value(val)?)
		},
		DisasmOp::ListStrings { .. } => DisasmReply::Strings(serde_json::from_value(val)?),
		DisasmOp::ListImports { .. } => DisasmReply::Imports(serde_json::from_value(val)?),
		DisasmOp::ListExports { .. } => DisasmReply::Exports(serde_json::from_value(val)?),
		DisasmOp::ListSegments => DisasmReply::Segments(serde_json::from_value(val)?),
		DisasmOp::ListTypes { .. } => DisasmReply::Types(serde_json::from_value(val)?),
		DisasmOp::TypeDetail { .. } => DisasmReply::TypeDetail(serde_json::from_value(val)?),
		DisasmOp::Xrefs { .. } => DisasmReply::Xrefs(serde_json::from_value(val)?),
		DisasmOp::ReadBytes { .. } => DisasmReply::Bytes(serde_json::from_value(val)?),
		DisasmOp::EaInfo { .. } => DisasmReply::EaInfo(serde_json::from_value(val)?),
		DisasmOp::Search { .. } => DisasmReply::Search(serde_json::from_value(val)?),
		DisasmOp::PatchedBytes => DisasmReply::PatchedBytes(serde_json::from_value(val)?),
		DisasmOp::GetStackFrame { .. } => DisasmReply::StackFrame(serde_json::from_value(val)?),
		DisasmOp::ListNames { .. } => DisasmReply::Names(serde_json::from_value(val)?),
		DisasmOp::ListProblems { .. } => DisasmReply::Problems(serde_json::from_value(val)?),
		DisasmOp::ListTypeLibs => DisasmReply::TypeLibs(decode_vec_or_items(val)?),
		DisasmOp::ListSignatures => DisasmReply::Signatures(decode_vec_or_items(val)?),
		DisasmOp::XrefTree { .. } => DisasmReply::XrefTree(serde_json::from_value(val)?),
		DisasmOp::FindNext { .. } | DisasmOp::FindRegAccess { .. } => {
			DisasmReply::FoundEa(decode_optional_ea(&val))
		},
		DisasmOp::EvalExpr { .. } => DisasmReply::EvalExpr(serde_json::from_value(val)?),
		DisasmOp::Assemble { .. } => DisasmReply::Assemble(serde_json::from_value(val)?),
		DisasmOp::ExportFile { .. } => DisasmReply::Export(serde_json::from_value(val)?),
		DisasmOp::Rename { .. }
		| DisasmOp::RenameLvar { .. }
		| DisasmOp::Comment { .. }
		| DisasmOp::SetType { .. }
		| DisasmOp::UpsertType { .. }
		| DisasmOp::DeleteType { .. }
		| DisasmOp::MakeCode { .. }
		| DisasmOp::MakeData { .. }
		| DisasmOp::MakeString { .. }
		| DisasmOp::MakeArray { .. }
		| DisasmOp::Undefine { .. }
		| DisasmOp::MakeFunction { .. }
		| DisasmOp::SetOperandRepr { .. }
		| DisasmOp::PatchBytes { .. }
		| DisasmOp::Undo
		| DisasmOp::Redo
		| DisasmOp::MakeStringEx { .. }
		| DisasmOp::MakeDataEx { .. }
		| DisasmOp::SetOperandReprEx { .. }
		| DisasmOp::DeleteFunction { .. }
		| DisasmOp::CreateFunctionFolder { .. }
		| DisasmOp::RenameFunctionFolder { .. }
		| DisasmOp::DeleteFunctionFolder { .. }
		| DisasmOp::MoveFunctions { .. }
		| DisasmOp::EditFunction { .. }
		| DisasmOp::SetFuncEnd { .. }
		| DisasmOp::RenameStackVar { .. }
		| DisasmOp::SetStackVarType { .. }
		| DisasmOp::SetSpDelta { .. }
		| DisasmOp::RenameRegister { .. }
		| DisasmOp::SetLvarType { .. }
		| DisasmOp::SetLvarComment { .. }
		| DisasmOp::MapLvar { .. }
		| DisasmOp::UnmapLvar { .. }
		| DisasmOp::ForceCallType { .. }
		| DisasmOp::ResetDecompiler { .. }
		| DisasmOp::CopyPseudoComments { .. }
		| DisasmOp::LoadTypeLib { .. }
		| DisasmOp::ApplySignature { .. }
		| DisasmOp::RevertPatch { .. }
		| DisasmOp::SetItemColor { .. }
		| DisasmOp::EditSegment { .. }
		| DisasmOp::RebaseProgram { .. }
		| DisasmOp::Reanalyze { .. }
		| DisasmOp::LoadHeader { .. } => DisasmReply::Mutation(serde_json::from_value(val)?),
		DisasmOp::Exec { .. } | DisasmOp::RunScriptFile { .. } => {
			DisasmReply::Exec(serde_json::from_value(val)?)
		},
		DisasmOp::Save => DisasmReply::Saved { path: extract_saved_path(&val, fallback_db_path) },
		DisasmOp::Close { .. } => DisasmReply::Closed,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::types::{
		DataKind, DecompileOptions, ExportKind, FindNextKind, FunctionLink, ListSort, OperandRepr,
		StringEncoding,
	};

	#[cfg(unix)]
	#[test]
	fn session_files_are_private_and_go_with_the_session() {
		use std::os::unix::fs::PermissionsExt as _;
		let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;

		let store = tempfile::tempdir().unwrap();
		let database = store.path().join("omp.gpr");
		std::fs::write(&database, "db").unwrap();

		let dir = SessionDir::create().unwrap();
		let script = dir.stage_script(BackendId::Ghidra).unwrap();
		create_dir_link(store.path(), &dir.project()).unwrap();
		let root = dir.0.path().to_owned();
		assert_eq!(mode(&root), 0o700);
		assert_eq!(mode(&script), 0o600);
		assert_eq!(std::fs::read_to_string(&script).unwrap(), worker_script(BackendId::Ghidra));

		drop(dir);
		assert!(!root.exists());
		assert!(database.exists(), "the linked store outlives the session");
	}

	#[test]
	fn session_files_never_reuse_what_is_already_there() {
		let dir = SessionDir::create().unwrap();
		let planted = dir.0.path().join("ida_worker.py");
		std::fs::write(&planted, "planted").unwrap();
		assert_eq!(
			dir.stage_script(BackendId::Ida).unwrap_err().kind(),
			io::ErrorKind::AlreadyExists
		);
		assert_eq!(std::fs::read_to_string(&planted).unwrap(), "planted");

		#[cfg(unix)]
		{
			let target = dir.0.path().join("target");
			std::fs::write(&target, "kept").unwrap();
			std::os::unix::fs::symlink(&target, dir.log()).unwrap();
			assert!(create_file(&dir.log()).is_err());
			assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
		}
	}

	#[test]
	fn encode_op_maps_all_new_methods() {
		let cases: Vec<(DisasmOp, &str)> = vec![
			(
				DisasmOp::MakeStringEx { ea: 1, encoding: StringEncoding::C, length: None },
				"make_string_ex",
			),
			(
				DisasmOp::MakeDataEx {
					ea:          1,
					kind:        DataKind::Dword,
					struct_name: None,
					count:       None,
				},
				"make_data_ex",
			),
			(
				DisasmOp::SetOperandReprEx {
					ea:       1,
					op_index: 0,
					repr:     OperandRepr::Enum,
					target:   Some(String::from("Flags")),
					delta:    None,
				},
				"set_operand_repr_ex",
			),
			(DisasmOp::DeleteFunction { ea: 1 }, "delete_function"),
			(DisasmOp::ListFunctionFolders { named_only: true }, "list_function_folders"),
			(
				DisasmOp::CreateFunctionFolder {
					path:      String::from("/net"),
					functions: vec![FunctionLink { ea: 1, folder: String::from("/") }],
				},
				"create_function_folder",
			),
			(
				DisasmOp::RenameFunctionFolder {
					path:     String::from("/net"),
					new_path: String::from("/http"),
				},
				"rename_function_folder",
			),
			(DisasmOp::DeleteFunctionFolder { path: String::from("/net") }, "delete_function_folder"),
			(
				DisasmOp::MoveFunctions {
					functions: vec![FunctionLink { ea: 1, folder: String::from("/net") }],
					folder:    String::from("/"),
				},
				"move_functions",
			),
			(
				DisasmOp::EditFunction {
					ea:       1,
					start_ea: None,
					end_ea:   None,
					noreturn: Some(true),
					library:  None,
					thunk:    None,
					color:    None,
				},
				"edit_function",
			),
			(DisasmOp::SetFuncEnd { ea: 1, end_ea: 2 }, "set_func_end"),
			(DisasmOp::GetStackFrame { func_ea: 1 }, "get_stack_frame"),
			(
				DisasmOp::RenameStackVar { func_ea: 1, offset: -8, name: String::from("x") },
				"rename_stack_var",
			),
			(
				DisasmOp::SetStackVarType { func_ea: 1, offset: -8, decl: String::from("int") },
				"set_stack_var_type",
			),
			(DisasmOp::SetSpDelta { func_ea: 1, ea: 2, delta: -16 }, "set_sp_delta"),
			(
				DisasmOp::RenameRegister {
					func_ea: 1,
					reg:     String::from("rax"),
					name:    String::from("res"),
					comment: None,
				},
				"rename_register",
			),
			(
				DisasmOp::DecompileEx {
					func_ea:  1,
					il_level: None,
					options:  DecompileOptions::default(),
				},
				"decompile_ex",
			),
			(
				DisasmOp::SetLvarType {
					func_ea: 1,
					name:    String::from("v1"),
					decl:    String::from("u64"),
				},
				"set_lvar_type",
			),
			(
				DisasmOp::SetLvarComment {
					func_ea: 1,
					name:    String::from("v1"),
					text:    String::from("note"),
				},
				"set_lvar_comment",
			),
			(
				DisasmOp::MapLvar {
					func_ea:  1,
					src_name: String::from("v2"),
					dst_name: String::from("v1"),
				},
				"map_lvar",
			),
			(DisasmOp::UnmapLvar { func_ea: 1, name: String::from("v2") }, "unmap_lvar"),
			(DisasmOp::ForceCallType { func_ea: 1, call_ea: 2, decl: None }, "force_call_type"),
			(DisasmOp::ResetDecompiler { func_ea: 1 }, "reset_decompiler"),
			(DisasmOp::CopyPseudoComments { func_ea: 1 }, "copy_pseudo_comments"),
			(
				DisasmOp::ListNames { offset: 0, limit: 50, filter: None, sort: ListSort::Address },
				"list_names",
			),
			(DisasmOp::ListProblems { offset: 0, limit: 50 }, "list_problems"),
			(DisasmOp::ListTypeLibs, "list_type_libs"),
			(DisasmOp::LoadTypeLib { name: String::from("gnulnx_x64") }, "load_type_lib"),
			(DisasmOp::ListSignatures, "list_signatures"),
			(DisasmOp::ApplySignature { name: String::from("libc") }, "apply_signature"),
			(DisasmOp::XrefTree { ea: 1, dir: String::from("to"), depth: 2 }, "xref_tree"),
			(DisasmOp::FindNext { ea: 1, kind: FindNextKind::Code, backward: false }, "find_next"),
			(
				DisasmOp::FindRegAccess {
					ea:       1,
					reg:      String::from("rdi"),
					find_def: false,
					backward: false,
				},
				"find_reg_access",
			),
			(DisasmOp::EvalExpr { expr: String::from("1+1"), ea: None }, "eval_expr"),
			(DisasmOp::Assemble { ea: 1, text: String::from("nop"), patch: false }, "assemble"),
			(DisasmOp::RevertPatch { ea: 1, size: 1 }, "revert_patch"),
			(DisasmOp::SetItemColor { ea: 1, color: None }, "set_item_color"),
			(DisasmOp::EditSegment { ea: 1, name: None, class: None, perms: None }, "edit_segment"),
			(DisasmOp::RebaseProgram { delta: 0x1000 }, "rebase_program"),
			(DisasmOp::Reanalyze { start_ea: None, end_ea: None }, "reanalyze"),
			(DisasmOp::LoadHeader { path: String::from("a.h") }, "load_header"),
			(
				DisasmOp::ExportFile {
					kind:    ExportKind::Asm,
					path:    String::from("a.asm"),
					func_ea: None,
				},
				"export_file",
			),
			(DisasmOp::RunScriptFile { path: String::from("a.py") }, "run_script_file"),
		];

		for (op, expected_method) in cases {
			let (method, params) = encode_op(&op);
			assert_eq!(method, expected_method);
			assert!(params.is_object());
		}
	}

	#[test]
	fn a_failed_request_leaves_the_dirty_state_the_worker_reports() {
		let failed = |dirty: Value, was_dirty| {
			let mut response = json!({
				"id": 1,
				"ok": false,
				"error": { "type": "ValueError", "message": "no" },
			});
			if !dirty.is_null() {
				response["dirty"] = dirty;
			}
			let (result, dirty) = decode_response(response, was_dirty);
			assert!(matches!(
				result,
				Err(DisasmError::Rpc { kind, message }) if kind == "ValueError" && message == "no"
			));
			dirty
		};
		assert!(failed(json!(true), false));
		assert!(!failed(json!(false), true));
		assert!(failed(Value::Null, true), "a worker that does not say changes nothing");
		assert!(!failed(Value::Null, false));

		let (result, dirty) =
			decode_response(json!({ "id": 1, "ok": true, "result": [1], "dirty": true }), false);
		assert_eq!(result.unwrap(), json!([1]));
		assert!(dirty);
		let (result, dirty) = decode_response(json!({ "id": 1, "ok": true }), true);
		assert_eq!(result.unwrap(), Value::Null);
		assert!(!dirty, "success without the bit is clean");
	}

	#[test]
	fn function_links_go_to_the_worker_with_their_folder() {
		let (_, params) = encode_op(&DisasmOp::MoveFunctions {
			functions: vec![FunctionLink { ea: 1, folder: String::from("/net") }],
			folder:    String::from("/"),
		});
		assert_eq!(params, json!({ "functions": [{ "ea": 1, "folder": "/net" }], "folder": "/" }));
	}

	#[test]
	fn decode_reply_handles_new_reply_shapes() {
		let find_op =
			DisasmOp::FindNext { ea: 0x1000, kind: FindNextKind::Code, backward: false };
		assert_eq!(decode_reply(&find_op, Value::Null, "").unwrap(), DisasmReply::FoundEa(None));
		assert_eq!(
			decode_reply(&find_op, json!(0x1010), "").unwrap(),
			DisasmReply::FoundEa(Some(0x1010))
		);
		assert_eq!(
			decode_reply(&find_op, json!({ "ea": 0x1020 }), "").unwrap(),
			DisasmReply::FoundEa(Some(0x1020))
		);

		let til_arr =
			decode_reply(&DisasmOp::ListTypeLibs, json!([{ "name": "macosx64", "loaded": true }]), "")
				.unwrap();
		assert!(matches!(til_arr, DisasmReply::TypeLibs(v) if v.len() == 1 && v[0].loaded));

		let til_wrapped = decode_reply(
			&DisasmOp::ListTypeLibs,
			json!({ "items": [{ "name": "gnulnx_x64", "types_count": 500 }] }),
			"",
		)
		.unwrap();
		assert!(
			matches!(til_wrapped, DisasmReply::TypeLibs(v) if v.len() == 1 && v[0].types_count == 500)
		);

		let sigs = decode_reply(
			&DisasmOp::ListSignatures,
			json!([{ "name": "libc", "matches": 7, "state": "applied" }]),
			"",
		)
		.unwrap();
		assert!(matches!(sigs, DisasmReply::Signatures(v) if v.len() == 1 && v[0].matches == 7));

		let eval = decode_reply(
			&DisasmOp::EvalExpr { expr: String::from("0x10"), ea: None },
			json!({ "expr": "0x10", "ok": true, "value": 16, "signed": 16, "hex": "0x10", "dec": "16" }),
			"",
		)
		.unwrap();
		assert!(matches!(eval, DisasmReply::EvalExpr(r) if r.ok && r.value == Some(16)));

		let script = decode_reply(
			&DisasmOp::RunScriptFile { path: String::from("s.py") },
			json!({ "output": "done\n" }),
			"",
		)
		.unwrap();
		assert!(matches!(script, DisasmReply::Exec(r) if r.output == "done\n"));
	}
}
