//! What the demo computer's daemon ([`Daemon::demo`]) answers with the
//! machine's own parts, where a real host starts programs or reads its
//! system: notebook kernels ([`tern_demo::python`]) and an invented process
//! table.
//!
//! Every session runs on a thread of its own and answers its client
//! directly; one ends when its client closes it or goes.

use std::{collections::HashSet, sync::atomic::AtomicU64};

use flume::{Receiver, RecvTimeoutError, Sender};
use parking_lot::{Condvar, Mutex};
use stencil_notebook::{
	MimeBundle, Notebook, Output, Stream,
	kernel::{Completion, Completions, Done, Event, Info, Request as KernelRequest, Variable},
	python::{Interpreter, Source},
	store,
};
use tern_demo::python::{Host, Interp, Rich};

use super::{notebooks::send_notebook, *};
use crate::{
	daemon::{
		notebook::{NotebookReply, NotebookRequest, Running},
		procs::{Loads, ProcsReply, ProcsRequest, Refusal},
	},
	notebook::host,
};

/// The interpreter's path as programs on the demo computer name it.
const PYTHON: &str = "/usr/bin/python3";
/// How long a cell's prints gather before they are sent.
const FLUSH: Duration = Duration::from_millis(40);
/// Most bytes of prints sent at once.
const CHUNK: usize = 8 << 10;
/// Most sessions of one kind a client may have.
const MAX_SESSIONS: usize = 32;

/// The sessions of the demo computer's blocks, by client and session.
#[derive(Default)]
pub(super) struct Blocks {
	kernels: HashMap<(u64, u64), Kernel>,
	procs:   HashMap<(u64, u64), Sender<ProcsRequest>>,
	/// The invented processes the user ended.
	ended:   Arc<Mutex<HashSet<u32>>>,
}

impl Daemon {
	/// Answers a request of client `from` that the demo computer has parts
	/// of its own for.
	pub(super) fn demo_request(&mut self, from: u64, request: Request) {
		let Some(tx) = self.clients.get(&from).map(|client| client.conn.tx.clone()) else {
			return;
		};
		match request {
			Request::Notebook { id, json } => match serde_json::from_str(&json) {
				Ok(request) => self.demo_notebook((from, id), tx, request),
				Err(error) => tracing::warn!(from, id, %error, "dropping a notebook request"),
			},
			Request::Procs { id, json } => match serde_json::from_str(&json) {
				Ok(request) => self.demo_procs((from, id), tx, request),
				Err(error) => tracing::warn!(from, id, %error, "malformed process request"),
			},
			_ => {},
		}
	}

	/// Ends every session of client `client`, which went.
	pub(super) fn demo_gone(&mut self, client: u64) {
		// A kernel that is dropped stops what it runs; a sampler ends with its
		// requests.
		self
			.demo_blocks
			.kernels
			.retain(|(from, _), _| *from != client);
		self
			.demo_blocks
			.procs
			.retain(|(from, _), _| *from != client);
	}

	fn demo_notebook(&mut self, key: (u64, u64), tx: Outbox, request: NotebookRequest) {
		let Some(machine) = &self.demo else { return };
		let kernels = &mut self.demo_blocks.kernels;
		let id = key.1;
		let say = |reply: &NotebookReply| send_notebook(&tx, id, reply);
		match request {
			// Kernels end with their window's connection, which lasts as long
			// as the app.
			NotebookRequest::Attach { .. } => say(&NotebookReply::Attached { running: None }),
			NotebookRequest::Start { dir, .. } => {
				kernels.remove(&key);
				if kernels.keys().filter(|(from, _)| *from == key.0).count() >= MAX_SESSIONS {
					say(&NotebookReply::Started(Err(String::from("Too many kernels running"))));
					return;
				}
				let dir = PathBuf::from(dir);
				let dir = if dir.is_dir() {
					dir
				} else {
					machine.home().to_path_buf()
				};
				say(&NotebookReply::Started(Ok(Running {
					python:      String::from(PYTHON),
					info:        None,
					seen:        0,
					outstanding: Vec::new(),
					seq:         0,
				})));
				match Kernel::start(dir, machine.home().to_path_buf(), tx.clone(), id) {
					Ok(kernel) => {
						kernels.insert(key, kernel);
					},
					Err(error) => say(&NotebookReply::Failed(error.to_string())),
				}
			},
			NotebookRequest::Kernel(request) => {
				if let Some(kernel) = kernels.get(&key) {
					let _ = kernel.requests.send(request);
				}
			},
			NotebookRequest::Interrupt => {
				if let Some(kernel) = kernels.get(&key) {
					kernel.stop.set();
				}
			},
			NotebookRequest::Shutdown | NotebookRequest::Close => {
				kernels.remove(&key);
			},
			NotebookRequest::Interpreters { ticket, .. } => say(&NotebookReply::Interpreters {
				ticket,
				found: Ok(vec![Interpreter {
					path:   PathBuf::from(PYTHON),
					label:  String::from("Demo Python"),
					source: Source::Configured,
				}]),
			}),
			NotebookRequest::Export { ticket, what, to, notebook } => {
				let result = Notebook::parse(&notebook)
					.map_err(|error| error.to_string())
					.and_then(|notebook| {
						store::export_to(&notebook, what, Path::new(&to))
							.map_err(|error| error.to_string())
					})
					.map(|()| None);
				say(&NotebookReply::Done { ticket, result });
			},
			NotebookRequest::Remove { ticket, path } => say(&NotebookReply::Done {
				ticket,
				result: host::remove(Path::new(&path))
					.map(|()| None)
					.map_err(|error| error.to_string()),
			}),
			NotebookRequest::Untitled { ticket, dir, taken } => {
				let taken: Vec<PathBuf> = taken.into_iter().map(PathBuf::from).collect();
				let path = host::untitled(Path::new(&dir), &taken);
				let result = Ok(Some(path.to_string_lossy().into_owned()));
				say(&NotebookReply::Done { ticket, result });
			},
		}
	}

	fn demo_procs(&mut self, key: (u64, u64), tx: Outbox, request: ProcsRequest) {
		let blocks = &mut self.demo_blocks;
		if request == ProcsRequest::Close {
			blocks.procs.remove(&key);
			return;
		}
		if let ProcsRequest::Signal { signal, targets, .. } = &request {
			let results = targets
				.iter()
				.map(|(pid, name)| (*pid, name.clone(), end_process(&blocks.ended, *pid, *signal)))
				.collect();
			let reply = ProcsReply::Signaled { signal: *signal, results };
			send_procs(&tx, key.1, serde_json::to_string(&reply));
			if let Some(session) = blocks.procs.get(&key) {
				let _ = session.send(ProcsRequest::Refresh);
			}
			return;
		}
		if let Some(session) = blocks.procs.get(&key) {
			let _ = session.send(request);
			return;
		}
		if !matches!(
			request,
			ProcsRequest::Run { on: true, .. }
				| ProcsRequest::Vitals { on: true, .. }
				| ProcsRequest::Load { on: true, .. }
		) {
			return;
		}
		let (requests, received) = flume::unbounded();
		let ended = Arc::clone(&blocks.ended);
		let id = key.1;
		let started = stencil_thread::Builder::new("tern-demo-procs", stencil_thread::Qos::Utility)
			.spawn(move || sample(&tx, id, request, &received, &ended));
		match started {
			Ok(_) => {
				blocks.procs.insert(key, requests);
			},
			Err(error) => tracing::warn!(%error, "cannot start the demo process table"),
		}
	}
}

// Notebooks.

/// An interrupt a sleeping cell wakes up for.
#[derive(Default)]
struct Stop {
	set:     Mutex<bool>,
	changed: Condvar,
}

impl Stop {
	fn set(&self) {
		*self.set.lock() = true;
		self.changed.notify_all();
	}

	/// Waits `time` for an interrupt; takes it.
	fn wait(&self, time: Duration) -> bool {
		let mut set = self.set.lock();
		if !*set && !time.is_zero() {
			let until = Instant::now().checked_add(time);
			while !*set {
				match until {
					Some(until) => {
						if self.changed.wait_until(&mut set, until).timed_out() {
							break;
						}
					},
					None => self.changed.wait(&mut set),
				}
			}
		}
		std::mem::take(&mut *set)
	}
}

/// A notebook's kernel; dropping it stops its cell and ends it.
struct Kernel {
	requests: Sender<KernelRequest>,
	stop:     Arc<Stop>,
	/// It is gone: nothing it runs goes on.
	gone:     Arc<AtomicBool>,
}

impl Drop for Kernel {
	fn drop(&mut self) {
		self.gone.store(true, Ordering::Release);
		self.stop.set();
	}
}

/// Sends a kernel's numbered events.
struct Events {
	tx:  Outbox,
	id:  u64,
	seq: AtomicU64,
}

impl Events {
	fn send(&self, event: Event) {
		let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
		send_notebook(&self.tx, self.id, &NotebookReply::Event { seq, event });
	}
}

impl Kernel {
	fn start(dir: PathBuf, home: PathBuf, tx: Outbox, id: u64) -> io::Result<Self> {
		/// Python calls nest on the thread's stack.
		const STACK: usize = 8 << 20;
		let (requests, received) = flume::unbounded();
		let kernel = Self { requests, stop: Arc::default(), gone: Arc::default() };
		let (stop, gone) = (Arc::clone(&kernel.stop), Arc::clone(&kernel.gone));
		stencil_thread::Builder::new("tern-demo-kernel", stencil_thread::Qos::User)
			.stack_size(STACK)
			.spawn(move || {
				let events = Events { tx, id, seq: AtomicU64::new(0) };
				events.send(Event::Ready(info()));
				Session {
					python: Interp::new(dir).home(&home),
					events,
					requests: received,
					waiting: VecDeque::new(),
					stop,
					gone,
					count: 0,
				}
				.run();
			})?;
		Ok(kernel)
	}
}

/// What the kernel says about itself.
fn info() -> Info {
	let version = tern_demo::python::version();
	let language = serde_json::json!({
		"name": "python",
		"version": version,
		"mimetype": "text/x-python",
		"file_extension": ".py",
		"pygments_lexer": "ipython3",
		"codemirror_mode": { "name": "ipython", "version": 3 },
		"nbconvert_exporter": "python",
	});
	Info {
		version,
		implementation: String::from("Demo Python"),
		executable: PathBuf::from(PYTHON),
		env_name: None,
		language_info: match language {
			serde_json::Value::Object(language) => language,
			_ => serde_json::Map::new(),
		},
		pid: 0,
	}
}

/// A kernel's thread.
struct Session {
	python:   Interp,
	events:   Events,
	requests: Receiver<KernelRequest>,
	/// Requests that came while a cell asked for input.
	waiting:  VecDeque<KernelRequest>,
	stop:     Arc<Stop>,
	gone:     Arc<AtomicBool>,
	/// The last execution count.
	count:    u32,
}

impl Session {
	fn run(mut self) {
		while !self.gone.load(Ordering::Acquire) {
			let request = match self.waiting.pop_front() {
				Some(request) => request,
				None => match self.requests.recv() {
					Ok(request) => request,
					Err(_) => return,
				},
			};
			match request {
				KernelRequest::Execute { id, code, options } => {
					self.execute(id, &code, options.silent, options.allow_stdin, options.stop_on_error);
				},
				KernelRequest::Complete { id, code, cursor } => {
					let at = code
						.char_indices()
						.nth(cursor)
						.map_or(code.len(), |(at, _)| at);
					let (start, matches) = self.python.complete(&code, at);
					let completions = Completions {
						matches: matches
							.into_iter()
							.map(|found| Completion {
								text:      found.text,
								kind:      found.kind.to_owned(),
								signature: found.signature,
							})
							.collect(),
						start:   code[..start].chars().count(),
						end:     cursor,
					};
					self
						.events
						.send(Event::Completions { request: id, completions });
				},
				KernelRequest::Inspect { id, code, cursor, detail } => {
					let at = code
						.char_indices()
						.nth(cursor)
						.map_or(code.len(), |(at, _)| at);
					let help = self.python.inspect(&code, at, detail > 0);
					self.events.send(Event::Inspection {
						request: id,
						found:   help.is_some(),
						data:    help.map(text).unwrap_or_default(),
					});
				},
				KernelRequest::Variables { id } => {
					let variables = self
						.python
						.variables()
						.into_iter()
						.map(|variable| Variable {
							name:    variable.name,
							kind:    variable.kind,
							size:    variable.size,
							summary: variable.summary,
						})
						.collect();
					self
						.events
						.send(Event::Variables { request: id, variables });
				},
				// Nothing asks.
				KernelRequest::InputReply { .. } => {},
			}
		}
	}

	fn execute(&mut self, id: u64, code: &str, silent: bool, stdin: bool, stop_on_error: bool) {
		// An interrupt that came between cells is no cell's.
		self.stop.wait(Duration::ZERO);
		if !silent {
			self.count += 1;
		}
		let count = self.count;
		self.events.send(Event::Started { request: id, count });
		let magic = code
			.lines()
			.find(|line| line.starts_with(['%', '!']))
			.map(str::to_owned);
		let mut cell = Cell {
			request: id,
			events: &self.events,
			requests: &self.requests,
			waiting: &mut self.waiting,
			stop: &self.stop,
			gone: &self.gone,
			stdin,
			text: String::new(),
			error: false,
			flushed: Instant::now(),
		};
		let result = match magic {
			Some(line) => {
				let evalue =
					format!("`{line}`: magics and shell commands do not run in the demo's notebooks");
				Err((String::from("NotImplementedError"), evalue.clone(), evalue))
			},
			None => self
				.python
				.run_as(&format!("Cell In[{count}]"), code, &mut cell)
				.map_err(|failure| (failure.name, failure.message, failure.traceback)),
		};
		cell.flush();
		let status = match result {
			Ok(value) => {
				if let Some(value) = value.filter(|_| !silent) {
					self.events.send(Event::Output {
						request: id,
						output:  Output::ExecuteResult {
							count:    Some(count),
							data:     text(value.text),
							metadata: serde_json::Map::new(),
						},
					});
				}
				Done::Ok
			},
			Err((ename, evalue, traceback)) => {
				self.events.send(Event::Output {
					request: id,
					output:  Output::Error {
						ename,
						evalue,
						traceback: traceback.lines().map(str::to_owned).collect(),
					},
				});
				Done::Error
			},
		};
		self
			.events
			.send(Event::Done { request: id, status, count: (!silent).then_some(count) });
		if status == Done::Error && stop_on_error {
			self.waiting.extend(self.requests.try_iter());
			let queued = std::mem::take(&mut self.waiting);
			for request in queued {
				if let KernelRequest::Execute { id, .. } = request {
					self
						.events
						.send(Event::Done { request: id, status: Done::Aborted, count: None });
				} else {
					self.waiting.push_back(request);
				}
			}
		}
	}
}

/// A running cell, as Python's host.
struct Cell<'a> {
	request:  u64,
	events:   &'a Events,
	requests: &'a Receiver<KernelRequest>,
	waiting:  &'a mut VecDeque<KernelRequest>,
	stop:     &'a Stop,
	gone:     &'a AtomicBool,
	stdin:    bool,
	/// Prints not sent yet, to stderr when `error`.
	text:     String,
	error:    bool,
	flushed:  Instant,
}

impl Cell<'_> {
	fn flush(&mut self) {
		self.flushed = Instant::now();
		if self.text.is_empty() {
			return;
		}
		self.events.send(Event::Output {
			request: self.request,
			output:  Output::Stream {
				name: if self.error {
					Stream::Stderr
				} else {
					Stream::Stdout
				},
				text: std::mem::take(&mut self.text),
			},
		});
	}

	fn print(&mut self, text: &str, error: bool) {
		if self.error != error {
			self.flush();
			self.error = error;
		}
		self.text.push_str(text);
		if self.text.len() > CHUNK {
			self.flush();
		}
	}
}

impl Host for Cell<'_> {
	fn write(&mut self, text: &str) {
		self.print(text, false);
	}

	fn write_error(&mut self, text: &str) {
		self.print(text, true);
	}

	fn pause(&mut self, time: Duration) -> bool {
		if !time.is_zero() || self.flushed.elapsed() > FLUSH {
			self.flush();
		}
		!self.stop.wait(time) && !self.gone.load(Ordering::Acquire)
	}

	fn input(&mut self, prompt: &str) -> Option<String> {
		const LOOK: Duration = Duration::from_millis(50);
		if !self.stdin {
			return None;
		}
		self.flush();
		self.events.send(Event::Input {
			request:  self.request,
			prompt:   prompt.to_owned(),
			password: false,
		});
		loop {
			match self.requests.recv_timeout(LOOK) {
				Ok(KernelRequest::InputReply { value }) => return Some(value),
				Ok(other) => self.waiting.push_back(other),
				Err(RecvTimeoutError::Disconnected) => return None,
				Err(RecvTimeoutError::Timeout) => {
					if self.gone.load(Ordering::Acquire) {
						return None;
					}
					if self.stop.wait(Duration::ZERO) {
						// The next look at the host interrupts the cell.
						self.stop.set();
						return Some(String::new());
					}
				},
			}
		}
	}

	fn display(&mut self, value: Rich) {
		self.flush();
		self.events.send(Event::Output {
			request: self.request,
			output:  Output::DisplayData {
				data:       text(value.text),
				metadata:   serde_json::Map::new(),
				display_id: None,
			},
		});
	}
}

/// `text` as a value's plain text form.
fn text(text: String) -> MimeBundle {
	MimeBundle([(String::from("text/plain"), serde_json::Value::String(text))].into())
}

// Processes.

/// Ends invented process `pid`, or says why not.
fn end_process(
	ended: &Mutex<HashSet<u32>>,
	pid: u32,
	signal: stencil_os::process::Signal,
) -> Option<Refusal> {
	use stencil_os::process::Signal;

	let table = stencil_procs::synthetic_snapshot(1);
	let Some(process) = table.procs.iter().find(|process| process.pid == pid) else {
		return Some(Refusal::Gone);
	};
	if process.user.as_deref() != Some("ada") {
		return Some(Refusal::Denied);
	}
	if process.name == "tern" {
		return Some(Refusal::Other(String::from("The demo computer keeps Tern running")));
	}
	if !matches!(signal, Signal::Terminate | Signal::Kill | Signal::Interrupt | Signal::Hangup) {
		return Some(Refusal::Unsupported);
	}
	let mut ended = ended.lock();
	if !ended.insert(pid) {
		return Some(Refusal::Gone);
	}
	// What it started ends with it.
	loop {
		let more: Vec<u32> = table
			.procs
			.iter()
			.filter(|p| {
				p.parent
					.is_some_and(|parent| parent != 1 && ended.contains(&parent))
			})
			.map(|p| p.pid)
			.filter(|pid| !ended.contains(pid))
			.collect();
		if more.is_empty() {
			return None;
		}
		ended.extend(more);
	}
}

/// Sample number `seq` of the demo computer's processes: the synthetic
/// table with the demo's user and today's times, without what was ended.
fn processes(seq: u64, ended: &Mutex<HashSet<u32>>) -> stencil_procs::Snapshot {
	let mut table = stencil_procs::synthetic_snapshot(seq);
	let ended = ended.lock();
	table.procs.retain(|process| !ended.contains(&process.pid));
	let now = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs();
	// The table's times count from its own day.
	let since = table
		.procs
		.iter()
		.map(|process| process.started)
		.max()
		.unwrap_or(now);
	let own = |path: &Path| match path.strip_prefix("/Users/ada") {
		Ok(rest) => Path::new("/Users/demo").join(rest),
		Err(_) => path.to_path_buf(),
	};
	for process in &mut table.procs {
		process.started = (process.started + now).saturating_sub(since + 30);
		if process.user.as_deref() == Some("ada") {
			process.user = Some(String::from("demo"));
		}
		process.exe = process.exe.as_deref().map(own);
		process.cwd = process.cwd.as_deref().map(own);
		for part in &mut process.cmd {
			*part = part
				.replace("/Users/ada", "/Users/demo")
				.replace("ada@", "demo@");
		}
	}
	table
}

/// Samples as `request` says until the session closes.
fn sample(
	tx: &Outbox,
	id: u64,
	request: ProcsRequest,
	requests: &Receiver<ProcsRequest>,
	ended: &Mutex<HashSet<u32>>,
) {
	let mut wanted = request;
	let mut seq = 0;
	loop {
		seq += 1;
		let (json, every) = match &wanted {
			ProcsRequest::Vitals { on, every_ms } => (
				serde_json::to_string(&ProcsReply::Vitals(stencil_procs::synthetic_vitals(seq))),
				on.then_some(*every_ms),
			),
			// The panes' programs are Tern's own threads: no process to
			// measure.
			ProcsRequest::Load { on, every_ms, .. } => {
				(serde_json::to_string(&ProcsReply::Load(Loads::default())), on.then_some(*every_ms))
			},
			ProcsRequest::Run { on, every_ms } => {
				(crate::daemon::procs::sample_json(&processes(seq, ended)), on.then_some(*every_ms))
			},
			_ => return,
		};
		send_procs(tx, id, json);
		let next = match every {
			Some(every) => requests.recv_timeout(Duration::from_millis(every.max(250))),
			None => requests.recv().map_err(|_| RecvTimeoutError::Disconnected),
		};
		match next {
			Ok(ProcsRequest::Refresh) | Err(RecvTimeoutError::Timeout) => {},
			Ok(request) => wanted = request,
			Err(RecvTimeoutError::Disconnected) => return,
		}
	}
}
