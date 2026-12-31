//! A hosted Carly: one [`Agent`] on a thread of its own, driven by
//! [`remote::Request`]s, its [`remote::Reply`]s queued for its owner to
//! [`take`](Worker::take).
//!
//! A host's daemon runs one per user and window key for windows that cannot
//! run omp themselves. Memory tools and schedule writes do file I/O, which
//! must not hold up the daemon's loop, hence the thread. Replies wait in the
//! queue until taken however long that is: the daemon parks a worker nobody
//! holds and drains it at adoption ([`Worker::pending_calls`] says which host
//! calls still wait on a window).

use std::{
	collections::VecDeque,
	io, mem,
	path::PathBuf,
	sync::Arc,
	thread::JoinHandle,
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use stencil_thread::{Builder, Qos, Wake};

use crate::{
	agent::{Agent, Config},
	event::{Call, Event, Origin},
	remote::{Open, Reply, Request, State},
	rpc::Launcher,
	schedule::{Lease, Schedule},
};

/// How long events gather before they are queued as one reply.
const FLUSH: Duration = Duration::from_millis(50);

/// How often the schedule files are checked while the worker holds the
/// lease, and a lease held elsewhere is tried again.
const RECHECK: Duration = Duration::from_secs(1);

/// Where a hosted agent keeps its files and how it runs omp.
pub struct Hosted {
	/// Builds the omp command.
	pub launcher:  Launcher,
	/// The memory workspace.
	pub workspace: PathBuf,
	/// Its own state: the system prompt, omp's sessions, the day.
	pub state:     PathBuf,
	/// The schedule's definitions (`schedule.json`).
	pub schedule:  PathBuf,
	/// The schedule's runs (`runs.json`).
	pub runs:      PathBuf,
	/// Its window key's lease file.
	pub lease:     PathBuf,
	/// How long an idle child lives.
	pub idle:      Duration,
}

/// What the worker's thread hears.
enum Msg {
	/// A window's request.
	Request(Request),
	/// Take (`true`) or release the lease.
	Lease(bool),
	/// End the voice call of the window that let go of her.
	DropVoice,
	/// The agent's child has frames.
	Poke,
	/// End.
	Stop,
}

/// What the thread hands its owner.
#[derive(Default)]
struct Outbox {
	/// Replies not taken yet, oldest first.
	replies: VecDeque<Reply>,
	/// Host calls not answered nor cancelled.
	calls:   Vec<Call>,
	/// The agent's state as last queued.
	state:   State,
}

impl Outbox {
	/// Queues `events` and `state`, into the newest reply when that one is
	/// [`Reply::Events`] too.
	fn queue(&mut self, events: Vec<Event>, state: State) {
		for event in &events {
			match event {
				Event::Call(call) => self.calls.push(call.clone()),
				Event::Cancel(id) => self.calls.retain(|call| call.id != *id),
				Event::Done(..) | Event::Failed(_) => self.calls.clear(),
				_ => {},
			}
		}
		self.state = state;
		if let Some(Reply::Events { events: queued, state: last, .. }) = self.replies.back_mut() {
			for event in events {
				coalesce(queued, event);
			}
			*last = state;
		} else {
			self
				.replies
				.push_back(Reply::Events { seq: 0, events, state });
		}
	}
}

/// Appends `event`, replacing a reply so far that it supersedes.
fn coalesce(events: &mut Vec<Event>, event: Event) {
	if matches!(event, Event::Reply(_)) {
		events.pop_if(|last| matches!(last, Event::Reply(_)));
	}
	events.push(event);
}

/// A hosted Carly's thread ([`Hosted`]); dropping it stops her and reaps
/// her omp.
pub struct Worker {
	/// The thread's queue.
	tx:     Sender<Msg>,
	/// What it queued.
	outbox: Arc<Mutex<Outbox>>,
	/// The thread.
	thread: Option<JoinHandle<()>>,
}

impl Worker {
	/// Starts Carly over `hosted`, configured as `open` says; `wake` is
	/// called whenever replies were queued.
	pub fn spawn(hosted: Hosted, open: Open, wake: Wake) -> io::Result<Self> {
		let (tx, rx) = flume::unbounded();
		let outbox = Arc::new(Mutex::new(Outbox::default()));
		let poke = tx.clone();
		let thread_outbox = Arc::clone(&outbox);
		let thread = Builder::new("carly-worker", Qos::User).spawn(move || {
			let mut agent = Agent::new(Config {
				launcher:  hosted.launcher,
				model:     open.model,
				workspace: hosted.workspace,
				state:     hosted.state,
				host:      open.host,
				tools:     open.tools,
				idle:      hosted.idle,
			});
			agent.set_wake(Wake::new(move || {
				let _ = poke.send(Msg::Poke);
			}));
			let mut schedule = Schedule::load(&hosted.schedule, &hosted.runs);
			schedule.set_heartbeat(open.heartbeat);
			let mut runner = Runner {
				agent,
				schedule,
				applied: 0,
				lease_path: hosted.lease,
				lease: None,
				leased: false,
				recheck: Instant::now(),
				pending: Vec::new(),
				flush_at: None,
				outbox: thread_outbox,
				wake,
			};
			runner.push_schedule();
			runner.run(&rx);
		})?;
		Ok(Self { tx, outbox, thread: Some(thread) })
	}

	/// Hands her `request` (an [`Request::Open`] swaps in its model, guide,
	/// tools and heartbeat, and queues the schedule).
	pub fn send(&self, request: Request) {
		let _ = self.tx.send(Msg::Request(request));
	}

	/// Her window let go of her: ends its voice call, if any, unreported.
	pub fn drop_voice(&self) {
		let _ = self.tx.send(Msg::DropVoice);
	}

	/// The replies queued since the last call, oldest first.
	pub fn take(&self) -> Vec<Reply> {
		self.outbox.lock().replies.drain(..).collect()
	}

	/// The host calls she waits on that no window answered yet.
	pub fn pending_calls(&self) -> Vec<Call> {
		self.outbox.lock().calls.clone()
	}

	/// Her state as last queued.
	pub fn state(&self) -> State {
		self.outbox.lock().state
	}

	/// Takes her window key's lease (tried again every second while another
	/// runner holds it) or releases it.
	pub fn set_lease(&self, held: bool) {
		let _ = self.tx.send(Msg::Lease(held));
	}
}

impl Drop for Worker {
	fn drop(&mut self) {
		let _ = self.tx.send(Msg::Stop);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// The worker's thread.
struct Runner {
	/// Carly.
	agent:      Agent,
	/// The host's schedule.
	schedule:   Schedule,
	/// The last [`Request::Schedule`] `seq` applied.
	applied:    u64,
	/// The lease file.
	lease_path: PathBuf,
	/// The lease, while held.
	lease:      Option<Lease>,
	/// The owner wants the lease held.
	leased:     bool,
	/// When the schedule and lease are checked next.
	recheck:    Instant,
	/// Events not queued yet.
	pending:    Vec<Event>,
	/// When `pending` is queued.
	flush_at:   Option<Instant>,
	/// The owner's queue.
	outbox:     Arc<Mutex<Outbox>>,
	/// Tells the owner replies were queued.
	wake:       Wake,
}

impl Runner {
	/// Serves messages until told to stop.
	fn run(&mut self, rx: &Receiver<Msg>) {
		loop {
			let recheck = self.leased.then_some(self.recheck);
			let deadline = [self.agent.due(), self.flush_at, recheck]
				.into_iter()
				.flatten()
				.min();
			let message = match deadline {
				Some(at) => rx.recv_deadline(at),
				None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
			};
			match message {
				Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
				Ok(Msg::Request(request)) => self.request(request),
				Ok(Msg::DropVoice) => self.agent.voice_drop(),
				Ok(Msg::Lease(held)) => {
					self.leased = held;
					if held {
						self.recheck = Instant::now();
					} else {
						self.lease = None;
					}
				},
				Ok(Msg::Poke) | Err(RecvTimeoutError::Timeout) => {},
			}
			self.tick(Instant::now());
		}
	}

	/// Applies a window's request.
	fn request(&mut self, request: Request) {
		match request {
			Request::Open(open) => {
				self.agent.set_model(&open.model);
				self.agent.configure(open.host, open.tools);
				self.schedule.reload();
				self.schedule.set_heartbeat(open.heartbeat);
				self.push_schedule();
			},
			Request::Ask { text, attached, context } => self.agent.ask(&text, attached, &context),
			Request::Act { text, context } => self.agent.act(&text, &context),
			Request::RunTask { id, title, text, context } => {
				if !self.agent.run_task(id, &title, &text, &context) {
					let why = String::from(stencil_i18n::tr!("error.busy"));
					self.pending.push(Event::Dropped(Origin::Task(id), why));
				}
			},
			Request::History => self.agent.history(),
			Request::NewConversation => self.agent.new_conversation(),
			Request::Abort => self.agent.abort(),
			Request::Answer { id, answer } => {
				self.outbox.lock().calls.retain(|call| call.id != id);
				self.agent.answer(&id, answer);
			},
			Request::SetModel(model) => self.agent.set_model(&model),
			Request::SetHeartbeat(every) => self.schedule.set_heartbeat(every),
			Request::Schedule { seq, ops } => {
				if seq <= self.applied {
					return;
				}
				for op in ops {
					if let Err(error) = self.schedule.apply(op) {
						tracing::warn!(%error, "applying a window's Carly schedule op");
					}
				}
				self.applied = seq;
				self.push_schedule();
			},
			Request::VoiceConnect { call, sdp_offer, voice } => {
				self.agent.voice_connect(call, &sdp_offer, &voice);
			},
			Request::VoiceStop => self.agent.voice_stop(),
		}
	}

	/// Polls the agent, checks the lease and schedule when due, and queues
	/// what gathered once [`FLUSH`] passed or the state changed.
	fn tick(&mut self, now: Instant) {
		for event in self.agent.poll(now) {
			coalesce(&mut self.pending, event);
		}
		if self.leased && now >= self.recheck {
			self.recheck = now + RECHECK;
			if self.lease.is_none() {
				self.lease = Lease::take(&self.lease_path)
					.inspect_err(|error| tracing::warn!(%error, "taking a Carly lease"))
					.ok()
					.flatten();
			}
			if self.lease.is_some() && self.schedule.reload() {
				self.push_schedule();
			}
		}
		let state = State {
			busy:         self.agent.busy(),
			conversation: self.agent.conversation(),
			turn:         self.agent.turn(),
			lease:        self.lease.is_some(),
		};
		if !self.pending.is_empty() && self.flush_at.is_none() {
			self.flush_at = Some(now + FLUSH);
		}
		let changed = state != self.outbox.lock().state;
		if changed || self.flush_at.is_some_and(|at| now >= at) {
			self.flush_at = None;
			let events = mem::take(&mut self.pending);
			self.outbox.lock().queue(events, state);
			self.wake.wake();
		}
	}

	/// Queues the schedule as it stands.
	fn push_schedule(&self) {
		let snapshot = self.schedule.snapshot();
		self
			.outbox
			.lock()
			.replies
			.push_back(Reply::Schedule { snapshot, applied: self.applied });
		self.wake.wake();
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::{borrow::Cow, fs, process::Command, thread};

	use serde_json::json;

	use super::*;
	use crate::{
		agent::tests::FAKE_OMP,
		event::{Answer, Tool, Voice},
		prompt,
	};

	/// A worker on the fake omp in a temporary home, and its log.
	fn worker(dir: &tempfile::TempDir) -> (Worker, PathBuf) {
		let script = dir.path().join("omp.sh");
		let log = dir.path().join("omp.log");
		fs::write(&script, format!("echo \"pid: $$\" >> \"$CARLY_FAKE_LOG\"\n{FAKE_OMP}")).unwrap();
		let (run, logged) = (script, log.clone());
		let launcher: Launcher = Arc::new(move || {
			let mut command = Command::new("/bin/sh");
			command.arg(&run).env("CARLY_FAKE_LOG", &logged);
			Ok(command)
		});
		let root = dir.path();
		let hosted = Hosted {
			launcher,
			workspace: root.join("workspace"),
			state: root.join("state"),
			schedule: root.join("schedule.json"),
			runs: root.join("runs.json"),
			lease: root.join("owners").join("main.lock"),
			idle: crate::IDLE,
		};
		let open = Open {
			take:      true,
			seen:      None,
			model:     String::from("@Carly"),
			host:      prompt::Host { name: String::from("Tern"), guide: String::from("Tabs.") },
			tools:     vec![Tool {
				name:        Cow::Borrowed("read_block"),
				label:       Cow::Borrowed("Read block"),
				description: String::from("Reads a block."),
				parameters:  json!({ "type": "object", "properties": {} }),
			}],
			heartbeat: None,
		};
		(Worker::spawn(hosted, open, Wake::Noop).unwrap(), log)
	}

	/// Waits until `done` holds.
	fn until(mut done: impl FnMut() -> bool) {
		let deadline = Instant::now() + Duration::from_secs(10);
		while !done() {
			assert!(Instant::now() < deadline, "timed out");
			thread::sleep(Duration::from_millis(10));
		}
	}

	/// The events of `replies`, in order.
	fn events(replies: &[Reply]) -> Vec<Event> {
		replies
			.iter()
			.flat_map(|reply| match reply {
				Reply::Events { events, .. } => events.clone(),
				_ => Vec::new(),
			})
			.collect()
	}

	#[test]
	fn a_hosted_call_waits_in_order_until_answered() {
		let dir = tempfile::tempdir().unwrap();
		let (worker, log) = worker(&dir);
		worker.send(Request::Ask {
			text:     String::from("use-tool"),
			attached: Vec::new(),
			context:  String::new(),
		});
		until(|| !worker.pending_calls().is_empty());
		assert!(
			std::fs::read_to_string(log)
				.unwrap()
				.contains("--model @Carly")
		);
		// Nothing was taken: everything queued so far comes out in order.
		thread::sleep(FLUSH * 3);
		let replies = worker.take();
		assert!(matches!(replies.first(), Some(Reply::Schedule { applied: 0, .. })), "{replies:?}");
		let first = events(&replies);
		let started = first
			.iter()
			.position(|e| *e == Event::Started(Origin::User))
			.expect("started");
		let call = first
			.iter()
			.position(|e| matches!(e, Event::Call(call) if call.name == "read_block"))
			.expect("the call");
		assert!(started < call, "{first:?}");
		let pending = worker.pending_calls();
		assert_eq!(pending.len(), 1);
		assert_eq!(pending[0].name, "read_block");

		worker.send(Request::Answer { id: pending[0].id.clone(), answer: Answer::ok("block 3") });
		let mut seen = Vec::new();
		until(|| {
			seen.extend(events(&worker.take()));
			seen
				.iter()
				.any(|e| matches!(e, Event::Done(Origin::User, ..)))
		});
		assert!(worker.pending_calls().is_empty());
		assert!(!worker.state().busy);
	}

	#[test]
	fn a_hosted_call_ends_when_stopped_and_silently_when_dropped() {
		let dir = tempfile::tempdir().unwrap();
		let (worker, log) = worker(&dir);
		let connect = |call: &str| {
			worker.send(Request::VoiceConnect {
				call:      call.to_owned(),
				sdp_offer: String::from("v=0 offer"),
				voice:     String::new(),
			});
		};
		let answer = |call: &str| {
			Event::Voice(Voice::Answer { call: call.to_owned(), sdp: "v=0 answer".into() })
		};
		let ended =
			|call: &str| Event::Voice(Voice::CallEnded { call: call.to_owned(), error: None });
		let mut seen = Vec::new();
		let mut heard = |event: Event| {
			until(|| {
				seen.extend(events(&worker.take()));
				seen.contains(&event)
			});
		};
		connect("c-1");
		heard(answer("c-1"));
		worker.send(Request::VoiceStop);
		heard(ended("c-1"));
		connect("c-2");
		heard(answer("c-2"));
		worker.drop_voice();
		until(|| {
			fs::read_to_string(&log)
				.unwrap()
				.matches(r#""type":"live_stop""#)
				.count()
				== 2
		});
		// A turn settles after it: by then its end would have been heard.
		worker.send(Request::Ask {
			text:     String::from("hi"),
			attached: Vec::new(),
			context:  String::new(),
		});
		let mut rest = Vec::new();
		until(|| {
			rest.extend(events(&worker.take()));
			rest.iter().any(|event| matches!(event, Event::Done(..)))
		});
		assert!(!rest.contains(&ended("c-2")), "{rest:?}");
		let log = fs::read_to_string(log).unwrap();
		assert!(!log.contains(r#""type":"live_start""#), "{log}");
	}

	#[test]
	fn dropping_the_worker_reaps_its_child() {
		let dir = tempfile::tempdir().unwrap();
		let (worker, log) = worker(&dir);
		worker.send(Request::Ask {
			text:     String::from("hi"),
			attached: Vec::new(),
			context:  String::new(),
		});
		let pid = || {
			fs::read_to_string(&log)
				.unwrap_or_default()
				.lines()
				.find_map(|line| line.strip_prefix("pid: ").map(str::to_owned))
		};
		until(|| pid().is_some());
		let pid = pid().unwrap();
		drop(worker);
		until(|| {
			!Command::new("kill")
				.args(["-0", &pid])
				.status()
				.is_ok_and(|status| status.success())
		});
	}

	#[test]
	fn schedule_ops_apply_in_order_and_answer_with_the_schedule() {
		use jiff::{SignedDuration, Timestamp};

		use crate::schedule::{By, Task, TaskId, When};

		let dir = tempfile::tempdir().unwrap();
		let (worker, _) = worker(&dir);
		let mut mirror = Schedule::mirror();
		mirror
			.upsert(Task {
				id:     TaskId::NEW,
				title:  String::from("Tea"),
				when:   When::Once(
					Timestamp::now()
						.checked_add(SignedDuration::from_hours(1))
						.unwrap(),
				),
				check:  None,
				prompt: Some(String::from("Make tea")),
				pane:   None,
				once:   true,
				window: String::new(),
				by:     By::User,
				paused: false,
			})
			.unwrap();
		let ops = mirror.take_journal();
		worker.send(Request::Schedule { seq: 1, ops: ops.clone() });
		// A batch seen before is not applied twice.
		worker.send(Request::Schedule { seq: 1, ops });
		let mut replies = Vec::new();
		until(|| {
			replies.extend(worker.take());
			replies
				.iter()
				.any(|r| matches!(r, Reply::Schedule { applied: 1, .. }))
		});
		let Some(Reply::Schedule { snapshot, .. }) = replies
			.into_iter()
			.rfind(|r| matches!(r, Reply::Schedule { applied: 1, .. }))
		else {
			unreachable!()
		};
		let mut shown = Schedule::mirror();
		shown.adopt(snapshot, &[]);
		assert_eq!(shown.tasks().len(), 2);
		let stored = fs::read_to_string(dir.path().join("schedule.json")).unwrap();
		assert_eq!(stored.matches("\"Tea\"").count(), 1, "{stored}");
	}
}
