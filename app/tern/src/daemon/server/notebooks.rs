//! Notebook sessions ([`Reply::Notebook`] answers them): the kernels the
//! daemon runs for windows' notebook blocks on this host.
//!
//! A kernel belongs to the session that started it ([`Kernels::live`]).
//! When its window's connection goes without the window closing for good,
//! the kernel runs on, parked ([`Kernels::parked`]) under the window's
//! actor, window key, client nonce and block, its events kept in a bounded
//! backlog; the same window's next connection adopts it
//! ([`NotebookRequest::Attach`]) and hears what it missed. Only parked
//! kernels are adoptable, so a kernel someone holds is never shared. A
//! parked kernel ends after [`PARK_TTL`], when its backlog overflows, or
//! when newer parked kernels push it out ([`MAX_PARKED`]). This build of
//! the daemon on iOS runs none: it refuses every session.

#[cfg(hosts)]
use std::{
	collections::{BTreeMap, HashMap},
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::{Duration, Instant},
};

#[cfg(hosts)]
use bytes::Bytes;
#[cfg(hosts)]
use parking_lot::Mutex;
#[cfg(hosts)]
use stencil_notebook::{
	Notebook, Output, Stream,
	kernel::{self, Event, FigureFormat, Info, Kind, Process, RequestId},
	store,
};

use super::{Daemon, Outbox, queue};
#[cfg(hosts)]
use super::{Note, park};
#[cfg(hosts)]
use crate::daemon::notebook::Running;
use crate::daemon::{
	notebook::{NotebookReply, NotebookRequest},
	wire::Reply,
};
#[cfg(hosts)]
use crate::{daemon::identity::Actor, notebook::host};

/// Most notebook sessions one client may keep open.
#[cfg(hosts)]
const MAX_NOTEBOOKS: usize = 32;
/// Most kernels one client may run (started, starting or adopted).
#[cfg(hosts)]
const MAX_KERNELS: usize = 8;
/// Most parked kernels per daemon: past it the oldest shuts down.
#[cfg(hosts)]
const MAX_PARKED: usize = 16;
/// Most kernels starting at once per daemon.
#[cfg(hosts)]
const MAX_NOTEBOOK_STARTS: usize = 4;
/// Most interpreter listings, exports, removals and namings running at
/// once per daemon.
#[cfg(hosts)]
const MAX_NOTEBOOK_JOBS: usize = 8;
/// How long a parked kernel waits for its window.
#[cfg(hosts)]
pub(super) const PARK_TTL: Duration = Duration::from_hours(1);
/// Most bytes of a kernel's events kept for a resume.
#[cfg(hosts)]
const BACKLOG_BYTES: usize = 16 << 20;
/// The largest event sent: a larger output becomes a note naming its size.
#[cfg(hosts)]
const NOTEBOOK_EVENT_MAX: usize = crate::daemon::wire::MAX_FRAME / 4;

/// What a parked kernel waits under: the acting hop's actor, the window
/// key, the client nonce and the block.
#[cfg(hosts)]
type ParkKey = (Actor, String, u128, u64);

/// A client's notebook session.
#[cfg(hosts)]
#[derive(Debug, Default)]
pub(super) struct Session {
	/// Its kernel (live or starting), a key into [`Kernels`].
	kernel: Option<u64>,
}

/// A kernel the daemon runs.
#[cfg(hosts)]
struct Hosted {
	/// Its key in [`Kernels`].
	id:          u64,
	/// The process.
	process:     Process,
	/// The live client and session holding it (`None`: parked).
	owner:       Option<(u64, u64)>,
	/// What it parks under.
	key:         ParkKey,
	/// The interpreter it runs.
	python:      PathBuf,
	/// What it reported when ready.
	info:        Option<Info>,
	/// The highest request id forwarded.
	seen:        RequestId,
	/// The requests not answered yet.
	outstanding: BTreeMap<RequestId, Kind>,
	/// The last event numbered.
	seq:         u64,
	/// The events sent while it is live, for a resume after a drop.
	backlog:     park::Backlog,
}

#[cfg(hosts)]
impl Hosted {
	/// Forwards `request`, noting its id.
	fn forward(&mut self, request: &kernel::Request) {
		let asked = match request {
			kernel::Request::Execute { id, .. } => Some((*id, Kind::Execute)),
			kernel::Request::Complete { id, .. } => Some((*id, Kind::Complete)),
			kernel::Request::Inspect { id, .. } => Some((*id, Kind::Inspect)),
			kernel::Request::Variables { id } => Some((*id, Kind::Variables)),
			kernel::Request::InputReply { .. } => None,
		};
		if let Some((id, kind)) = asked {
			self.seen = self.seen.max(id);
			self.outstanding.insert(id, kind);
		}
		self.process.send(request);
	}

	/// What a window taking it over needs.
	fn running(&self) -> Result<Running, String> {
		let python = self.python.to_str().ok_or_else(|| {
			stencil_i18n::tr!(
				"daemon.server_notebooks.isn_utf_8",
				python = stencil_i18n::Arg::display(&self.python.display()),
			)
		})?;
		Ok(Running {
			python:      python.to_owned(),
			info:        self.info.clone(),
			seen:        self.seen,
			outstanding: self
				.outstanding
				.iter()
				.map(|(id, kind)| (*id, *kind))
				.collect(),
			seq:         self.seq,
		})
	}

	/// The events the process queued, numbered and encoded as replies:
	/// consecutive stream chunks of one request merged, oversized outputs
	/// replaced by a note.
	fn drain(&mut self) -> Vec<(u64, String)> {
		let mut out = Vec::new();
		for event in merged(self.process.take()) {
			match &event {
				Event::Ready(info) => self.info = Some(info.clone()),
				Event::Done { request, .. }
				| Event::Completions { request, .. }
				| Event::Inspection { request, .. }
				| Event::Variables { request, .. } => {
					self.outstanding.remove(request);
				},
				Event::Died { .. } => self.outstanding.clear(),
				_ => {},
			}
			self.seq += 1;
			let seq = self.seq;
			match serde_json::to_string(&NotebookReply::Event { seq, event: capped(event) }) {
				Ok(json) => out.push((seq, json)),
				Err(error) => tracing::warn!(seq, %error, "cannot encode a kernel event"),
			}
		}
		out
	}
}

/// `events` with each run of stream chunks of one request and stream made
/// one chunk.
#[cfg(hosts)]
fn merged(events: Vec<Event>) -> Vec<Event> {
	let mut out: Vec<Event> = Vec::with_capacity(events.len());
	for event in events {
		if let Event::Output { request, output: Output::Stream { name, text } } = &event
			&& let Some(Event::Output {
				request: last,
				output: Output::Stream { name: last_name, text: last_text },
			}) = out.last_mut()
			&& last == request
			&& last_name == name
		{
			last_text.push_str(text);
			continue;
		}
		out.push(event);
	}
	out
}

/// `event`, or for an output past [`NOTEBOOK_EVENT_MAX`] a stderr note
/// naming its size.
#[cfg(hosts)]
fn capped(event: Event) -> Event {
	let Event::Output { request, .. } = &event else {
		return event;
	};
	let size = serde_json::to_string(&event).map_or_default(|json| json.len());
	if size <= NOTEBOOK_EVENT_MAX {
		return event;
	}
	Event::Output {
		request: *request,
		output:  Output::Stream {
			name: Stream::Stderr,
			text: format!("[An output of {size} bytes is too large to show here.]\n"),
		},
	}
}

/// A kernel starting on a worker.
#[cfg(hosts)]
struct Starting {
	/// The client and session that asked.
	owner:  (u64, u64),
	/// What it parks under.
	key:    ParkKey,
	/// Requests made before it was up, in order.
	queued: Vec<kernel::Request>,
	/// The worker's answer.
	slot:   Arc<Mutex<Option<Started>>>,
}

/// A start's answer: the process and the interpreter it runs, or why not.
#[cfg(hosts)]
type Started = Result<(Process, PathBuf), String>;

/// The daemon's kernels: live, starting and parked.
#[cfg(hosts)]
pub(super) struct Kernels {
	/// Kernels someone holds, by id.
	live:     HashMap<u64, Hosted>,
	/// Kernels starting, by id.
	starting: HashMap<u64, Starting>,
	/// Kernels whose window went, for its reconnect to adopt.
	parked:   park::Parked<ParkKey, Hosted>,
	/// The parked kernels' keys, by id.
	ids:      HashMap<u64, ParkKey>,
	/// The last id given out.
	last:     u64,
	/// Starts running on workers.
	starts:   Arc<AtomicUsize>,
	/// Other jobs running on workers.
	jobs:     Arc<AtomicUsize>,
}

#[cfg(hosts)]
impl Default for Kernels {
	fn default() -> Self {
		Self {
			live:     HashMap::new(),
			starting: HashMap::new(),
			parked:   park::Parked::new(PARK_TTL, MAX_PARKED),
			ids:      HashMap::new(),
			last:     0,
			starts:   Arc::default(),
			jobs:     Arc::default(),
		}
	}
}

#[cfg(hosts)]
impl Kernels {
	/// How many kernels client `client` runs or starts.
	fn owned_by(&self, client: u64) -> usize {
		self
			.live
			.values()
			.filter(|h| h.owner.is_some_and(|(c, _)| c == client))
			.count()
			+ self
				.starting
				.values()
				.filter(|s| s.owner.0 == client)
				.count()
	}

	/// Parks `hosted`, shutting down what that pushes out.
	fn park(&mut self, mut hosted: Hosted) {
		hosted.owner = None;
		// Only what is dropped while parked loses a resume: the parked
		// backlog starts from what the live one kept.
		let mut backlog = park::Backlog::new(BACKLOG_BYTES);
		for (seq, bytes) in hosted.backlog.after(0) {
			backlog.push(*seq, bytes.clone());
		}
		hosted.backlog = park::Backlog::new(0);
		self.ids.insert(hosted.id, hosted.key.clone());
		if let Some(old) = self.parked.park(hosted.key.clone(), hosted, backlog) {
			self.ids.remove(&old.id);
			stop(vec![old]);
		}
	}
}

/// Shuts `kernels` down on a thread of their own: each gets its grace to
/// exit, which must not hold up the loop.
#[cfg(hosts)]
fn stop(kernels: Vec<Hosted>) {
	if kernels.is_empty() {
		return;
	}
	let _ = stencil_thread::Builder::new("tern-daemon-kernel-stop", stencil_thread::Qos::Background)
		.spawn(move || {
			for hosted in kernels {
				hosted.process.shutdown();
			}
		});
}

/// Sends notebook session `id` `reply`.
pub(super) fn send_notebook(tx: &Outbox, id: u64, reply: &NotebookReply) {
	match serde_json::to_string(reply) {
		Ok(json) => {
			queue(tx, &Reply::Notebook { id, json });
		},
		Err(error) => tracing::warn!(id, %error, "cannot encode a notebook reply"),
	}
}

/// `path` as the string payloads carry, or why it can't be.
#[cfg(hosts)]
fn path_string(path: PathBuf) -> Result<String, String> {
	path.into_string().map_err(|path| {
		stencil_i18n::tr!(
			"daemon.server_notebooks.isn_utf_8_2",
			path = stencil_i18n::Arg::display(&path.display()),
		)
	})
}

#[cfg(hosts)]
impl Daemon {
	/// Hands client `from`'s notebook session `id` a request (see the
	/// module docs); sessions past [`MAX_NOTEBOOKS`] are refused.
	pub(super) fn notebook_request(&mut self, from: u64, id: u64, json: &str) {
		let request = match serde_json::from_str::<NotebookRequest>(json) {
			Ok(request) => request,
			Err(error) => {
				tracing::warn!(from, id, %error, "dropping a notebook request");
				return;
			},
		};
		let Some(client) = self.clients.get_mut(&from) else {
			return;
		};
		if !client.sessions.notebooks.contains_key(&id) {
			if request == NotebookRequest::Close {
				return;
			}
			if client.sessions.notebooks.len() >= MAX_NOTEBOOKS {
				let why = String::from("Too many notebooks open");
				send_notebook(&client.conn.tx, id, &NotebookReply::Failed(why));
				return;
			}
			client.sessions.notebooks.insert(id, Session::default());
		}
		match request {
			NotebookRequest::Attach { block, nonce, seq } => {
				self.notebook_attach(from, id, (nonce, block), seq);
			},
			NotebookRequest::Start { block, nonce, python, dir, figure_format } => {
				let python = python.map(PathBuf::from);
				self.notebook_start(
					from,
					id,
					(nonce, block),
					python,
					PathBuf::from(dir),
					figure_format,
				);
			},
			NotebookRequest::Kernel(request) => self.notebook_forward(from, id, request),
			NotebookRequest::Interrupt => {
				if let Some(hosted) = self.notebook_live(from, id) {
					hosted.process.interrupt();
				}
			},
			NotebookRequest::Shutdown => self.notebook_end(from, id),
			NotebookRequest::Interpreters { ticket, dir } => {
				let refused = |why| NotebookReply::Interpreters { ticket, found: Err(why) };
				self.notebook_job(from, id, refused, move || NotebookReply::Interpreters {
					ticket,
					found: Ok(host::interpreters(Path::new(&dir))),
				});
			},
			NotebookRequest::Export { ticket, what, to, notebook } => {
				let refused = |why| NotebookReply::Done { ticket, result: Err(why) };
				self.notebook_job(from, id, refused, move || {
					let result = Notebook::parse(&notebook)
						.map_err(|e| e.to_string())
						.and_then(|nb| {
							store::export_to(&nb, what, Path::new(&to)).map_err(|e| e.to_string())
						})
						.map(|()| None);
					NotebookReply::Done { ticket, result }
				});
			},
			NotebookRequest::Remove { ticket, path } => {
				let refused = |why| NotebookReply::Done { ticket, result: Err(why) };
				self.notebook_job(from, id, refused, move || NotebookReply::Done {
					ticket,
					result: host::remove(Path::new(&path))
						.map(|()| None)
						.map_err(|e| e.to_string()),
				});
			},
			NotebookRequest::Untitled { ticket, dir, taken } => {
				let refused = |why| NotebookReply::Done { ticket, result: Err(why) };
				self.notebook_job(from, id, refused, move || {
					let taken: Vec<PathBuf> = taken.into_iter().map(PathBuf::from).collect();
					let path = host::untitled(Path::new(&dir), &taken);
					NotebookReply::Done { ticket, result: path_string(path).map(Some) }
				});
			},
			NotebookRequest::Close => {
				self.notebook_end(from, id);
				if let Some(client) = self.clients.get_mut(&from) {
					client.sessions.notebooks.remove(&id);
				}
			},
		}
	}

	/// Client `from`'s session `id`'s live kernel.
	fn notebook_live(&mut self, from: u64, id: u64) -> Option<&mut Hosted> {
		let kernel = self
			.clients
			.get(&from)?
			.sessions
			.notebooks
			.get(&id)?
			.kernel?;
		self.kernels.live.get_mut(&kernel)
	}

	/// Ends the kernel client `from`'s session `id` holds or starts (a start
	/// in flight is dropped when its worker answers).
	fn notebook_end(&mut self, from: u64, id: u64) {
		let Some(kernel) = self
			.clients
			.get_mut(&from)
			.and_then(|c| c.sessions.notebooks.get_mut(&id))
			.and_then(|s| s.kernel.take())
		else {
			return;
		};
		self.kernels.starting.remove(&kernel);
		if let Some(hosted) = self.kernels.live.remove(&kernel) {
			tracing::info!(client = from, id, kernel, "notebook kernel shutting down");
			stop(vec![hosted]);
		}
	}

	/// Starts a kernel for client `from`'s session `id` (`key`: nonce and
	/// block) on a worker; [`Self::notebook_events`] takes the answer.
	fn notebook_start(
		&mut self,
		from: u64,
		id: u64,
		(nonce, block): (u128, u64),
		python: Option<PathBuf>,
		dir: PathBuf,
		figure: FigureFormat,
	) {
		self.notebook_end(from, id);
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let tx = client.conn.tx.clone();
		let key = (client.conn.identity.actor(), client.key.window.clone(), nonce, block);
		let refuse = |why: &str| send_notebook(&tx, id, &NotebookReply::Started(Err(why.to_owned())));
		if self.kernels.owned_by(from) >= MAX_KERNELS {
			refuse("Too many kernels running for this window");
			return;
		}
		let starts = Arc::clone(&self.kernels.starts);
		if starts.fetch_add(1, Ordering::AcqRel) >= MAX_NOTEBOOK_STARTS {
			starts.fetch_sub(1, Ordering::AcqRel);
			refuse("Too many kernels starting at once");
			return;
		}
		self.kernels.last += 1;
		let kernel = self.kernels.last;
		let slot = Arc::new(Mutex::new(None));
		let notes = Arc::clone(&self.notes);
		let thread_slot = Arc::clone(&slot);
		let thread_starts = Arc::clone(&starts);
		tracing::info!(client = from, id, kernel, python = ?python, dir = %dir.display(), "notebook kernel starting");
		let spawned =
			stencil_thread::Builder::new("tern-daemon-kernel-start", stencil_thread::Qos::User).spawn(
				move || {
					let woken = Arc::clone(&notes);
					let wake = stencil_thread::Wake::new(move || {
						woken.send(Note::Notebook { kernel });
					});
					let started = host::start(python, &dir, figure, wake);
					*thread_slot.lock() = Some(started);
					drop(thread_slot);
					thread_starts.fetch_sub(1, Ordering::AcqRel);
					notes.send(Note::Notebook { kernel });
				},
			);
		if let Err(error) = spawned {
			starts.fetch_sub(1, Ordering::AcqRel);
			refuse(&format!("Cannot start the kernel: {error}"));
			return;
		}
		self.kernels.starting.insert(kernel, Starting {
			owner: (from, id),
			key,
			queued: Vec::new(),
			slot,
		});
		if let Some(session) = self
			.clients
			.get_mut(&from)
			.and_then(|c| c.sessions.notebooks.get_mut(&id))
		{
			session.kernel = Some(kernel);
		}
	}

	/// Forwards a kernel request of client `from`'s session `id`, in order
	/// (queued while its kernel starts; dropped without one).
	fn notebook_forward(&mut self, from: u64, id: u64, request: kernel::Request) {
		let Some(kernel) = self
			.clients
			.get(&from)
			.and_then(|c| c.sessions.notebooks.get(&id))
			.and_then(|s| s.kernel)
		else {
			tracing::debug!(client = from, id, "a kernel request without a kernel");
			return;
		};
		if let Some(hosted) = self.kernels.live.get_mut(&kernel) {
			hosted.forward(&request);
		} else if let Some(starting) = self.kernels.starting.get_mut(&kernel) {
			starting.queued.push(request);
		}
	}

	/// Client `from`'s session `id` adopts the kernel parked under its
	/// actor, window key and `(nonce, block)`, hearing the events after
	/// `seq`; `running: None` when none waits there or what it missed is
	/// gone.
	fn notebook_attach(
		&mut self,
		from: u64,
		id: u64,
		(nonce, block): (u128, u64),
		seq: Option<u64>,
	) {
		self.notebook_end(from, id);
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let tx = client.conn.tx.clone();
		let key = (client.conn.identity.actor(), client.key.window.clone(), nonce, block);
		if self.kernels.owned_by(from) >= MAX_KERNELS {
			let why = String::from("Too many kernels running for this window");
			send_notebook(&tx, id, &NotebookReply::Failed(why));
			return;
		}
		let lost = |tx: &Outbox| send_notebook(tx, id, &NotebookReply::Attached { running: None });
		let Some((mut hosted, backlog)) = self.kernels.parked.adopt(&key) else {
			lost(&tx);
			return;
		};
		self.kernels.ids.remove(&hosted.id);
		let missed = seq.is_some_and(|seen| {
			seen < hosted.seq
				&& backlog
					.after(seen)
					.next()
					.is_none_or(|(at, _)| *at != seen + 1)
		});
		let running = hosted.running();
		let running = match running {
			Ok(running) if !backlog.overflowed() && !missed => running,
			_ => {
				// What the window missed is gone: the kernel ends.
				stop(vec![hosted]);
				lost(&tx);
				return;
			},
		};
		tracing::info!(client = from, id, kernel = hosted.id, "notebook kernel adopted");
		send_notebook(&tx, id, &NotebookReply::Attached { running: Some(running) });
		for (_, bytes) in backlog.after(seq.unwrap_or(0)) {
			let json = String::from_utf8_lossy(bytes).into_owned();
			queue(&tx, &Reply::Notebook { id, json });
		}
		hosted.backlog = backlog;
		hosted.owner = Some((from, id));
		let kernel = hosted.id;
		self.kernels.live.insert(kernel, hosted);
		if let Some(session) = self
			.clients
			.get_mut(&from)
			.and_then(|c| c.sessions.notebooks.get_mut(&id))
		{
			session.kernel = Some(kernel);
		}
		self.notebook_events(kernel);
	}

	/// Runs a notebook job on a worker (at most [`MAX_NOTEBOOK_JOBS`] at
	/// once, else `refused`); its reply goes to client `from`'s session
	/// `id`.
	fn notebook_job(
		&self,
		from: u64,
		id: u64,
		refused: impl FnOnce(String) -> NotebookReply,
		job: impl FnOnce() -> NotebookReply + Send + 'static,
	) {
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let jobs = Arc::clone(&self.kernels.jobs);
		if jobs.fetch_add(1, Ordering::AcqRel) >= MAX_NOTEBOOK_JOBS {
			jobs.fetch_sub(1, Ordering::AcqRel);
			send_notebook(
				&client.conn.tx,
				id,
				&refused(String::from("Too many notebook tasks at once")),
			);
			return;
		}
		let tx = client.conn.tx.clone();
		let thread_jobs = Arc::clone(&jobs);
		let spawned =
			stencil_thread::Builder::new("tern-daemon-notebook-job", stencil_thread::Qos::User).spawn(
				move || {
					let reply = job();
					thread_jobs.fetch_sub(1, Ordering::AcqRel);
					send_notebook(&tx, id, &reply);
				},
			);
		if let Err(error) = spawned {
			jobs.fetch_sub(1, Ordering::AcqRel);
			send_notebook(&client.conn.tx, id, &refused(error.to_string()));
		}
	}

	/// Kernel `kernel` has news: its start's answer, or events, numbered,
	/// kept in its backlog and sent to its holder (a parked kernel's
	/// backlog overflowing ends it).
	pub(super) fn notebook_events(&mut self, kernel: u64) {
		self.notebook_started(kernel);
		if let Some(hosted) = self.kernels.live.get_mut(&kernel) {
			let drained = hosted.drain();
			let to = hosted
				.owner
				.and_then(|(client, id)| Some((self.clients.get(&client)?.conn.tx.clone(), id)));
			for (seq, json) in drained {
				hosted.backlog.push(seq, Bytes::from(json.clone()));
				if let Some((tx, id)) = &to {
					queue(tx, &Reply::Notebook { id: *id, json });
				}
			}
			return;
		}
		let Some(key) = self.kernels.ids.get(&kernel).cloned() else {
			return;
		};
		let Some((hosted, backlog)) = self.kernels.parked.get_mut(&key) else {
			return;
		};
		for (seq, json) in hosted.drain() {
			backlog.push(seq, Bytes::from(json));
		}
		if backlog.overflowed()
			&& let Some((hosted, _)) = self.kernels.parked.adopt(&key)
		{
			tracing::info!(kernel, "a parked notebook kernel's backlog overflowed");
			self.kernels.ids.remove(&kernel);
			stop(vec![hosted]);
		}
	}

	/// Takes kernel `kernel`'s start's answer once its worker gave it: the
	/// kernel goes live (its queued requests sent) and its session hears
	/// [`NotebookReply::Started`].
	fn notebook_started(&mut self, kernel: u64) {
		let answered = self
			.kernels
			.starting
			.get(&kernel)
			.is_some_and(|s| s.slot.lock().is_some());
		if !answered {
			return;
		}
		let Some(starting) = self.kernels.starting.remove(&kernel) else {
			return;
		};
		let Some(result) = starting.slot.lock().take() else {
			return;
		};
		let (from, id) = starting.owner;
		let tx = self.clients.get(&from).map(|c| c.conn.tx.clone());
		let say = |reply: &NotebookReply| {
			if let Some(tx) = &tx {
				send_notebook(tx, id, reply);
			}
		};
		let forget = |daemon: &mut Self| {
			if let Some(session) = daemon
				.clients
				.get_mut(&from)
				.and_then(|c| c.sessions.notebooks.get_mut(&id))
				.filter(|s| s.kernel == Some(kernel))
			{
				session.kernel = None;
			}
		};
		let (process, python) = match result {
			Ok(started) => started,
			Err(why) => {
				tracing::warn!(client = from, id, kernel, error = %why, "notebook kernel didn't start");
				say(&NotebookReply::Started(Err(why)));
				forget(self);
				return;
			},
		};
		let mut hosted = Hosted {
			id: kernel,
			process,
			owner: Some((from, id)),
			key: starting.key,
			python,
			info: None,
			seen: 0,
			outstanding: BTreeMap::new(),
			seq: 0,
			backlog: park::Backlog::new(BACKLOG_BYTES),
		};
		for request in &starting.queued {
			hosted.forward(request);
		}
		match hosted.running() {
			Ok(running) => {
				tracing::info!(client = from, id, kernel, "notebook kernel started");
				say(&NotebookReply::Started(Ok(running)));
				self.kernels.live.insert(kernel, hosted);
			},
			Err(why) => {
				say(&NotebookReply::Started(Err(why)));
				forget(self);
				stop(vec![hosted]);
			},
		}
	}

	/// Client `client` went: its kernels park for its reconnect, or shut
	/// down when its window closed for good (`closed`); its starts are
	/// dropped as their workers answer.
	pub(super) fn notebooks_gone(&mut self, client: u64, closed: bool) {
		self.kernels.starting.retain(|_, s| s.owner.0 != client);
		let held: Vec<u64> = self
			.kernels
			.live
			.values()
			.filter(|h| h.owner.is_some_and(|(c, _)| c == client))
			.map(|h| h.id)
			.collect();
		for kernel in held {
			let Some(hosted) = self.kernels.live.remove(&kernel) else {
				continue;
			};
			if closed {
				stop(vec![hosted]);
			} else {
				tracing::info!(client, kernel, "notebook kernel parked");
				self.kernels.park(hosted);
			}
		}
	}

	/// Shuts down the kernels parked past [`PARK_TTL`].
	pub(super) fn sweep_notebooks(&mut self) {
		if self.kernels.parked.is_empty() {
			return;
		}
		let expired = self.kernels.parked.sweep(Instant::now());
		for hosted in &expired {
			self.kernels.ids.remove(&hosted.id);
		}
		stop(expired);
	}
}

#[cfg(not(hosts))]
impl Daemon {
	/// Refuses notebook sessions: this device can't run Python.
	pub(super) fn notebook_request(&self, from: u64, id: u64, json: &str) {
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		match serde_json::from_str::<NotebookRequest>(json) {
			Ok(NotebookRequest::Close) | Err(_) => {},
			Ok(_) => {
				let why = String::from("This device can't run Python");
				send_notebook(&client.conn.tx, id, &NotebookReply::Failed(why));
			},
		}
	}
}

#[cfg(all(test, hosts))]
mod tests {
	use std::{
		path::{Path, PathBuf},
		time::{Duration, Instant},
	};

	use bytes::Bytes;
	use stencil_notebook::{
		Output, Stream,
		kernel::{Event, Execute, FigureFormat, Request as KernelRequest},
	};

	use super::{BACKLOG_BYTES, MAX_NOTEBOOKS, PARK_TTL};
	use crate::daemon::{
		identity::{Hop, Identity, Method},
		notebook::{NotebookReply, NotebookRequest, Running},
		server::{
			Daemon, Note, Store, Wakeup, channel,
			tests::{Frames, join},
		},
		wire::{self, ClientKind, Reply, Request},
	};

	/// How long a kernel may take.
	const TIMEOUT: Duration = Duration::from_secs(30);

	/// The interpreter the tests run (`$TERN_TEST_PYTHON`, else the
	/// automatic one); `None` skips them.
	fn python() -> Option<PathBuf> {
		if let Some(path) = std::env::var_os("TERN_TEST_PYTHON") {
			return Some(PathBuf::from(path));
		}
		let found = stencil_notebook::python::default_for(&std::env::temp_dir(), None);
		if found.is_none() {
			stencil_trace::errln!("skipped: no Python interpreter (set TERN_TEST_PYTHON)");
		}
		found
	}

	/// A daemon and its note channel's loop side.
	fn daemon() -> (Wakeup, Daemon) {
		let (wakeup, notes) = channel().expect("channel");
		(wakeup, Daemon::new(Path::new("daemon.sock"), Store::new(None), notes))
	}

	/// Window `id` joined as `identity` with window key `window`; its frames
	/// arrive on the receiver.
	fn window(daemon: &mut Daemon, id: u64, identity: Option<Identity>) -> Frames {
		let rx = join(daemon, id);
		daemon.note(Note::Request(id, Request::Hello {
			version:  wire::VERSION,
			identity: None,
			kind:     ClientKind::Window,
			window:   String::from("w"),
			fresh:    false,
			every:    false,
			native:   false,
		}));
		if let Some(identity) = identity {
			daemon.clients.get_mut(&id).expect("joined").conn.identity = identity;
		}
		replies(&rx);
		rx
	}

	/// Someone at `from`.
	fn person(principal: &str, from: &str, user: &str) -> Identity {
		Identity { hops: vec![Hop::new(principal, Method::Tailscale, from, "box", user)] }
	}

	/// Sends client `from`'s notebook session `id` `request`.
	fn send(daemon: &mut Daemon, from: u64, id: u64, request: &NotebookRequest) {
		let json = serde_json::to_string(request).expect("encodes");
		daemon.note(Note::Request(from, Request::Notebook { id, json }));
	}

	/// The notebook replies waiting on `rx`.
	fn replies(rx: &Frames) -> Vec<NotebookReply> {
		let mut out = Vec::new();
		while let Ok(frame) = rx.try_recv() {
			let bytes = frame.into_bytes();
			let mut stream = bytes.as_ref();
			let payload = wire::read_frame(&mut stream).expect("a frame");
			if let Ok(Reply::Notebook { json, .. }) = Reply::decode(Bytes::from(payload)) {
				out.push(serde_json::from_str(&json).expect("a reply"));
			}
		}
		out
	}

	/// Pumps the daemon's notes until `done` holds of what `rx` heard
	/// (kept in `log`).
	fn until(
		wakeup: &Wakeup,
		daemon: &mut Daemon,
		rx: &Frames,
		log: &mut Vec<NotebookReply>,
		done: impl Fn(&[NotebookReply]) -> bool,
	) {
		let deadline = Instant::now() + TIMEOUT;
		loop {
			log.extend(replies(rx));
			if done(log) {
				return;
			}
			assert!(Instant::now() < deadline, "timed out; heard {log:?}");
			if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(50)) {
				daemon.note(note);
			}
		}
	}

	/// What `log` says the kernel printed to stdout.
	fn stdout(log: &[NotebookReply]) -> String {
		log.iter()
			.filter_map(|reply| match reply {
				NotebookReply::Event {
					event: Event::Output { output: Output::Stream { name: Stream::Stdout, text }, .. },
					..
				} => Some(text.as_str()),
				_ => None,
			})
			.collect()
	}

	/// Whether `log` holds request `id`'s end.
	fn done(log: &[NotebookReply], id: u64) -> bool {
		log.iter().any(|reply| {
			matches!(reply, NotebookReply::Event { event: Event::Done { request, .. }, .. } if *request == id)
		})
	}

	/// The `Running` of `log`'s start.
	fn started(log: &[NotebookReply]) -> Option<&Running> {
		log.iter().find_map(|reply| match reply {
			NotebookReply::Started(Ok(running)) => Some(running),
			_ => None,
		})
	}

	/// Runs `code` as request `id`.
	fn execute(daemon: &mut Daemon, from: u64, session: u64, id: u64, code: &str) {
		let request =
			KernelRequest::Execute { id, code: code.to_owned(), options: Execute::default() };
		send(daemon, from, session, &NotebookRequest::Kernel(request));
	}

	/// Starts a kernel for client `from`'s session 1 (block 7, nonce
	/// `nonce`) and waits for it.
	fn start(
		wakeup: &Wakeup,
		daemon: &mut Daemon,
		from: u64,
		rx: &Frames,
		nonce: u128,
		python: &Path,
	) {
		let dir = std::env::temp_dir();
		send(daemon, from, 1, &NotebookRequest::Start {
			block: 7,
			nonce,
			python: Some(python.display().to_string()),
			dir: dir.display().to_string(),
			figure_format: FigureFormat::Png,
		});
		let mut log = Vec::new();
		until(wakeup, daemon, rx, &mut log, |log| {
			log.iter().any(|r| matches!(r, NotebookReply::Started(_)))
		});
		assert!(started(&log).is_some(), "started: {log:?}");
	}

	/// The `running` of `log`'s attach (`None`: lost; panics without one).
	fn attached(log: &[NotebookReply]) -> Option<Running> {
		log.iter()
			.find_map(|reply| match reply {
				NotebookReply::Attached { running } => Some(running.clone()),
				_ => None,
			})
			.expect("an attach answer")
	}

	#[test]
	fn a_kernel_starts_runs_cells_and_streams_outputs() {
		let Some(python) = python() else {
			return;
		};
		let (wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		start(&wakeup, &mut daemon, 1, &rx, 5, &python);
		execute(&mut daemon, 1, 1, 1, "print('hello')\nprint('again')");
		let mut log = Vec::new();
		until(&wakeup, &mut daemon, &rx, &mut log, |log| done(log, 1));
		assert_eq!(stdout(&log), "hello\nagain\n");
		assert!(
			log.iter()
				.any(|r| matches!(r, NotebookReply::Event { event: Event::Ready(_), .. }))
		);
		let seqs: Vec<u64> = log
			.iter()
			.filter_map(|r| match r {
				NotebookReply::Event { seq, .. } => Some(*seq),
				_ => None,
			})
			.collect();
		assert!(seqs.array_windows().all(|&[a, b]| b == a + 1), "numbered in order: {seqs:?}");
		send(&mut daemon, 1, 1, &NotebookRequest::Close);
		assert!(daemon.kernels.live.is_empty());
	}

	#[test]
	fn a_parked_kernel_is_adopted_only_by_its_actor_key_and_nonce() {
		let Some(python) = python() else {
			return;
		};
		let (wakeup, mut daemon) = daemon();
		let alice = person("alice@github", "100.64.0.1", "alice");
		let first = window(&mut daemon, 1, Some(alice.clone()));
		start(&wakeup, &mut daemon, 1, &first, 5, &python);
		execute(&mut daemon, 1, 1, 1, "x = 41");
		let mut log = Vec::new();
		until(&wakeup, &mut daemon, &first, &mut log, |log| done(log, 1));
		let seen = log
			.iter()
			.filter_map(|r| match r {
				NotebookReply::Event { seq, .. } => Some(*seq),
				_ => None,
			})
			.max()
			.expect("events");

		// A live kernel is never adopted, not even by its own key.
		let twin = window(&mut daemon, 2, Some(alice.clone()));
		send(&mut daemon, 2, 1, &NotebookRequest::Attach { block: 7, nonce: 5, seq: None });
		assert_eq!(attached(&replies(&twin)), None);

		// Its window goes: the kernel parks and runs on.
		daemon.note(Note::Gone(1));
		assert_eq!((daemon.kernels.live.len(), daemon.kernels.parked.len()), (0, 1));

		// Another principal, another user or another nonce gets nothing.
		for (id, who, nonce) in [
			(3, person("eve@github", "100.64.0.1", "alice"), 5),
			(4, person("alice@github", "100.64.0.1", "root"), 5),
			(5, alice.clone(), 6),
		] {
			let rx = window(&mut daemon, id, Some(who));
			send(&mut daemon, id, 1, &NotebookRequest::Attach { block: 7, nonce, seq: Some(seen) });
			assert_eq!(attached(&replies(&rx)), None);
		}
		assert_eq!(daemon.kernels.parked.len(), 1);

		// The same actor from another address adopts it, with its state.
		let back = window(&mut daemon, 6, Some(person("alice@github", "192.0.2.9", "alice")));
		send(&mut daemon, 6, 1, &NotebookRequest::Attach { block: 7, nonce: 5, seq: Some(seen) });
		let running = attached(&replies(&back)).expect("adopted");
		assert!(running.seq >= seen);
		assert!(running.info.is_some());
		execute(&mut daemon, 6, 1, 2, "print(x + 1)");
		let mut log = Vec::new();
		until(&wakeup, &mut daemon, &back, &mut log, |log| done(log, 2));
		assert_eq!(stdout(&log), "42\n");

		// A reloaded tab (no seq) gets the backlog from its start.
		daemon.note(Note::Gone(6));
		let reloaded = window(&mut daemon, 7, Some(alice));
		send(&mut daemon, 7, 1, &NotebookRequest::Attach { block: 7, nonce: 5, seq: None });
		let log = replies(&reloaded);
		assert!(attached(&log).is_some());
		assert_eq!(stdout(&log), "42\n");
		send(&mut daemon, 7, 1, &NotebookRequest::Close);
		assert!(daemon.kernels.live.is_empty() && daemon.kernels.parked.is_empty());
	}

	#[test]
	fn an_overflowed_backlog_loses_the_kernel_and_closed_windows_end_theirs() {
		let Some(python) = python() else {
			return;
		};
		let (wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		start(&wakeup, &mut daemon, 1, &rx, 5, &python);
		daemon.note(Note::Gone(1));
		let key = daemon.kernels.ids.values().next().cloned().expect("parked");
		let backlog = daemon.kernels.parked.backlog(&key).expect("its backlog");
		backlog.push(1000, Bytes::from(vec![b' '; BACKLOG_BYTES]));
		backlog.push(1001, Bytes::from_static(b" "));
		let back = window(&mut daemon, 2, None);
		send(&mut daemon, 2, 1, &NotebookRequest::Attach { block: 7, nonce: 5, seq: Some(0) });
		assert_eq!(attached(&replies(&back)), None);
		assert!(daemon.kernels.parked.is_empty());

		// A window closed for good takes its kernel along.
		start(&wakeup, &mut daemon, 2, &back, 5, &python);
		daemon.note(Note::Request(2, Request::CloseWindow));
		daemon.note(Note::Gone(2));
		assert!(daemon.kernels.live.is_empty() && daemon.kernels.parked.is_empty());

		// The time to live runs out.
		let rx = window(&mut daemon, 3, None);
		start(&wakeup, &mut daemon, 3, &rx, 5, &python);
		daemon.note(Note::Gone(3));
		let expired = daemon
			.kernels
			.parked
			.sweep(Instant::now() + PARK_TTL + Duration::from_secs(1));
		assert_eq!(expired.len(), 1);
		super::stop(expired);
	}

	#[test]
	fn sessions_past_the_cap_are_refused() {
		let (_wakeup, mut daemon) = daemon();
		let rx = window(&mut daemon, 1, None);
		let ask = NotebookRequest::Interpreters { ticket: 1, dir: String::from("/") };
		for id in 0..u64::try_from(MAX_NOTEBOOKS).expect("fits") {
			send(&mut daemon, 1, id, &NotebookRequest::Shutdown);
		}
		send(&mut daemon, 1, 99, &ask);
		assert!(
			replies(&rx)
				.iter()
				.any(|r| matches!(r, NotebookReply::Failed(_))),
			"the 33rd session is refused"
		);
		send(&mut daemon, 1, 0, &NotebookRequest::Close);
		send(&mut daemon, 1, 99, &NotebookRequest::Shutdown);
		assert!(replies(&rx).is_empty());
	}
}
