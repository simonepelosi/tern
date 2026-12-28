//! The chat: its state, what input does to it, and what is drawn.
//!
//! One thread runs it all. Between two steps of a script, and while it
//! waits, [`Chat::pump`] reads the terminal, so the user can type, queue
//! prompts, open a picker or interrupt at any moment.

use std::{
	collections::VecDeque,
	path::PathBuf,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use stencil_encoding::base64::{Engine as _, STANDARD};
use tern_sdk::{
	Error, Event, Input, Key, Node, Options, Session, Surface, SurfaceOptions, View, nodes, ui,
	wire::feature,
};

use super::{
	Msg,
	draft::{Draft, Keyed, Prompt},
	link::Link,
	panels::{Act, Answer, Asks, Completion, Dialog, Picker, Picks, Sheet, Step},
	project,
	turn::Live,
	view::{self, Dock, EFFORTS, Face, INPUT, MODELS},
};
use crate::{Launch, Tty};

/// The size of the context the meter measures against, in tokens.
const WINDOW: u64 = 32_000;
/// What the agent holds before the first prompt, in tokens.
const BASE: u64 = 900;
/// Largest picture shown as itself, in bytes.
const MAX_PICTURE: u64 = 12_000_000;
/// The dialog's node id: the question docked over the composer.
const DIALOG: &str = "dock.composer.dialog";
/// How long a second ⌃C has to follow the first to leave.
const AGAIN: Duration = Duration::from_secs(2);

/// Prompts offered where the agent has nothing else to say.
pub(super) const OFFERS: [(&str, &str); 3] = [
	("Change the greeting in src/greet.py", "pen"),
	("Plan a feature and wait for my approval", "list-checks"),
	("Review the project with two subagents", "users"),
];

/// Why a script stops before its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Halt {
	/// The user interrupted the turn.
	Stop,
	/// The user left the chat, or the terminal is gone.
	Quit,
}

/// A block of a transcript.
pub(super) struct Block {
	/// Its id, unique in the chat.
	pub(super) id:     u64,
	/// Its key in `main`.
	pub(super) key:    String,
	/// How it is drawn.
	pub(super) node:   Node<Msg>,
	/// The parts of a reply still written; empty for other blocks.
	pub(super) parts:  Vec<Node<Msg>>,
	/// Nothing is added to it anymore.
	pub(super) closed: bool,
	/// Its text, for the clipboard.
	pub(super) text:   String,
	/// The user's message it shows.
	pub(super) prompt: Option<Prompt>,
}

/// A subagent and what it did.
pub(super) struct Subagent {
	/// Its name.
	pub(super) name:    &'static str,
	/// What it was asked.
	pub(super) task:    &'static str,
	/// Its transcript.
	pub(super) blocks:  Vec<Block>,
	/// The tool it uses and what for; its result once done.
	pub(super) doing:   (&'static str, String),
	/// Calls so far.
	pub(super) tools:   u32,
	/// When it began.
	pub(super) since:   Instant,
	/// How long it worked, once it ended.
	pub(super) took:    Option<u64>,
	/// Whether it was stopped before its end.
	pub(super) stopped: bool,
	/// How old it was when last drawn anew, in ms: Tern clocks it on.
	pub(super) seen:    u64,
}

impl Subagent {
	/// Its face.
	pub(super) fn face(&self, model: &'static str) -> Face<'_> {
		Face {
			name: self.name,
			task: self.task,
			running: self.took.is_none(),
			stopped: self.stopped,
			doing: (self.doing.0, &self.doing.1),
			tools: self.tools,
			age: self.took.unwrap_or(self.seen),
			model,
		}
	}
}

/// The work under way.
pub(super) struct Busy {
	/// What it is, in words.
	pub(super) label: String,
	/// When the turn began.
	pub(super) since: Instant,
	/// How old it was when its row was first drawn, in ms: Tern clocks it on.
	age:              i64,
}

/// What a program status report (OSC 7501) says of the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
	/// At its prompt.
	Idle,
	/// At work.
	Working,
	/// Waiting on the user, for a `permission` or an answer (`question`).
	Blocked(&'static str),
	/// Finished a turn.
	Done,
}

/// The chat.
pub(super) struct Chat {
	/// The connection to Tern.
	session:             Session<Msg>,
	/// The chat's surface.
	surface:             Surface,
	/// Where the agent was started.
	pub(super) cwd:      PathBuf,
	/// The home directory.
	pub(super) home:     PathBuf,
	/// How long pauses last, 1 being natural.
	pace:                f64,
	/// The conversation.
	pub(super) blocks:   Vec<Block>,
	/// The last id given to a block.
	last:                u64,
	/// What is being drawn at the end of the conversation.
	pub(super) live:     Option<Live>,
	/// The composer's draft.
	draft:               Draft,
	/// What finishes the word being typed.
	completion:          Completion,
	/// Prompts sent while the agent works.
	queue:               VecDeque<Prompt>,
	/// The work under way.
	pub(super) busy:     Option<Busy>,
	/// The todo list of the work under way.
	pub(super) todo:     Option<Value>,
	/// The question the agent waits on.
	dialog:              Option<Dialog>,
	/// The composer has the keys under the question.
	lent:                bool,
	/// The answer to the question or the plan.
	answer:              Option<Answer>,
	/// The sheet over the pane.
	sheet:               Option<Sheet>,
	/// The conversation's subagents.
	pub(super) agents:   Vec<Subagent>,
	/// The subagent shown in the conversation's place.
	viewing:             Option<&'static str>,
	/// The model in use, an index into [`MODELS`].
	model:               usize,
	/// The thinking level, an index into [`EFFORTS`].
	effort:              usize,
	/// Commands run without asking, as the user allowed.
	pub(super) trusted:  bool,
	/// What the last change replaced: files and their text before (`None`:
	/// they were not there).
	pub(super) before:   Vec<(PathBuf, Option<String>)>,
	/// The plan the user wants changed, and the notes on it so far.
	pub(super) refining: Option<Vec<String>>,
	/// Tokens the conversation holds, about.
	used:                u64,
	/// The user asked to stop the turn.
	stop:                bool,
	/// The user leaves.
	quit:                bool,
	/// Something changed since the last frame.
	dirty:               bool,
	/// The focus last asked for.
	focus:               Option<Option<String>>,
	/// The last status report.
	report:              String,
	/// When ⌃C was pressed with nothing to stop or clear.
	leaving:             Option<Instant>,
	/// The message to go back to once the turn stopped, and whether to send
	/// it again.
	rewound:             Option<(u64, bool)>,
	/// Whether the turn has changed a file yet.
	pub(super) changed:  bool,
}

/// Runs the chat on `tty` until the user leaves it.
pub(super) fn run(
	tty: &Tty,
	launch: &Launch,
	name: &str,
	pace: f64,
	prompt: Option<String>,
) -> i32 {
	let options = Options::new()
		.app("omp")
		.version(env!("CARGO_PKG_VERSION"))
		.record(None)
		.feature(feature::EDIT)
		.feature(feature::UNDO)
		.feature(feature::SEND);
	let session = match Session::with_terminal(Link::new(tty.clone()), options) {
		Ok(Some(session)) => session,
		Ok(None) => {
			tty.print(
				"The demo agent needs Tern's native program surfaces. Turn them on in Settings › \
				 Terminal.\n",
			);
			return 1;
		},
		Err(error) => {
			tracing::warn!(%error, "the demo agent could not open its chat");
			return 1;
		},
	};
	// The title is given back on the way out.
	tty.write(b"\x1b[22;0t");
	let code = match Chat::start(session, launch, name, pace) {
		Ok(mut chat) => {
			if let Some(prompt) = prompt {
				chat.queue.push_back(Prompt::new(prompt));
			}
			chat.serve();
			chat.close();
			0
		},
		Err(error) => {
			tracing::warn!(%error, "the demo agent could not open its chat");
			1
		},
	};
	tty.write(b"\x1b]7501;state=clear\x1b\\\x1b[23;0t");
	code
}

/// How the chat's surface opens.
fn surface() -> SurfaceOptions {
	SurfaceOptions::inline()
		.id("s:1")
		.title("Demo agent")
		.role("omp.session")
		.keep(false)
}

/// `time` in whole milliseconds.
pub(super) fn ms(time: Duration) -> u64 {
	u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// Milliseconds since the epoch.
pub(super) fn epoch() -> u64 {
	SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, ms)
}

impl Chat {
	/// Opens the chat of an agent started as `name`.
	fn start(
		mut session: Session<Msg>,
		launch: &Launch,
		name: &str,
		pace: f64,
	) -> Result<Self, Error> {
		let surface = session.open(surface())?;
		let mut chat = Self {
			session,
			surface,
			cwd: launch.cwd.clone(),
			home: launch.home.clone(),
			pace,
			blocks: Vec::new(),
			last: 0,
			live: None,
			draft: Draft::default(),
			completion: Completion::default(),
			queue: VecDeque::new(),
			busy: None,
			todo: None,
			dialog: None,
			lent: false,
			answer: None,
			sheet: None,
			agents: Vec::new(),
			viewing: None,
			model: 0,
			effort: 2,
			trusted: false,
			before: Vec::new(),
			refining: None,
			used: BASE,
			stop: false,
			quit: false,
			dirty: true,
			focus: None,
			report: String::new(),
			leaving: None,
			rewound: None,
			changed: false,
		};
		if name != "omp" {
			chat.notice(
				"info",
				&format!(
					"{name} is not on the demo computer, so the demo agent answers in its place. \
					 Connect a computer to run the real one."
				),
			);
		}
		chat.title("Demo agent");
		chat.report(Status::Idle, None);
		Ok(chat)
	}

	/// Answers prompts until the user leaves.
	fn serve(&mut self) {
		loop {
			if let Some((id, resend)) = self.rewound.take() {
				self.rewind(id, resend);
			}
			let halted = match self.queue.pop_front() {
				Some(prompt) => self.turn(prompt),
				None => self.pump(self.leaving.map(|_| AGAIN)),
			};
			if self.leaving.is_some_and(|at| at.elapsed() >= AGAIN) {
				self.leaving = None;
				self.dirty = true;
			}
			if halted == Err(Halt::Quit) {
				return;
			}
		}
	}

	/// Takes the chat off the pane.
	fn close(self) {
		if let Err(error) = self.session.close()
			&& !matches!(error, Error::InputClosed)
		{
			tracing::debug!(%error, "the demo agent's chat did not close cleanly");
		}
	}

	// ------------------------------------------------------------ waiting

	/// Draws what changed, then handles one input, waiting for it up to
	/// `wait` (`None`: until it comes).
	pub(super) fn pump(&mut self, wait: Option<Duration>) -> Result<(), Halt> {
		self.paint()?;
		match self.session.next(wait) {
			Ok(Some(input)) => {
				self.dirty = true;
				self.input(input);
			},
			Ok(None) => {},
			Err(error) => {
				if !matches!(error, Error::InputClosed) {
					tracing::warn!(%error, "the demo agent lost its terminal");
				}
				self.quit = true;
			},
		}
		if self.quit { Err(Halt::Quit) } else { Ok(()) }
	}

	/// Spends `ms` as someone at work does; an interrupt ends it at once.
	pub(super) fn rest(&mut self, ms: u64) -> Result<(), Halt> {
		let speed = match self.model {
			0 => 1.0,
			1 => 0.5,
			_ => 1.6,
		};
		let time = Duration::from_millis(ms).mul_f64(self.pace * speed);
		let end = Instant::now() + time;
		loop {
			let left = end.saturating_duration_since(Instant::now());
			self.pump(Some(left))?;
			if self.stop {
				return Err(Halt::Stop);
			}
			if left.is_zero() {
				return Ok(());
			}
		}
	}

	/// Asks `question` over the composer and waits for the answer.
	pub(super) fn ask(&mut self, question: &str, kind: Asks) -> Result<Answer, Halt> {
		let id = self.next_id();
		let dialog = Dialog { key: format!("ask-{id}"), question: question.to_owned(), kind };
		self.lent = false;
		self.report(Status::Blocked(dialog.waits_for()), Some(question));
		self.dialog = Some(dialog);
		let answer = self.wait();
		self.dialog = None;
		answer
	}

	/// Shows `sheet`, a plan, and waits for the answer.
	pub(super) fn review(&mut self, sheet: Sheet, question: &str) -> Result<Answer, Halt> {
		self.report(Status::Blocked("question"), Some(question));
		self.sheet = Some(sheet);
		let answer = self.wait();
		self.sheet = None;
		answer
	}

	/// Waits for the user's answer.
	fn wait(&mut self) -> Result<Answer, Halt> {
		self.answer = None;
		self.dirty = true;
		// What the agent waits on is asked in the conversation.
		self.viewing = None;
		let answer = loop {
			self.pump(None)?;
			if self.stop {
				return Err(Halt::Stop);
			}
			if let Some(answer) = self.answer.take() {
				break answer;
			}
		};
		self.dirty = true;
		let label = self.busy.as_ref().map(|busy| busy.label.clone());
		self.report(Status::Working, label.as_deref());
		Ok(answer)
	}

	// ------------------------------------------------------------ input

	/// Handles one input.
	fn input(&mut self, input: Input<Msg>) {
		match input {
			Input::Key(key) => self.key(&key),
			Input::Msg(msg, _) => self.msg(msg),
			// The line the chat hung on is gone (the pane was cleared): it
			// comes back whole on a surface of its own.
			Input::Event(Event::Gone(_)) if !self.session.is_open(self.surface) => {
				match self.session.open(surface()) {
					Ok(surface) => {
						self.surface = surface;
						self.focus = None;
					},
					Err(error) => {
						tracing::warn!(%error, "the demo agent could not open its chat again");
						self.quit = true;
					},
				}
			},
			Input::Event(_) | Input::Clipboard(_) => {},
		}
	}

	/// Handles a key: the sheet's, the question's, the completion's, the
	/// chat's own, else the draft's.
	fn key(&mut self, key: &Key) {
		if key.is("ctrl+c") {
			self.leaving_or_stopping();
			return;
		}
		if let Some(sheet) = &mut self.sheet {
			let step = sheet.key(key);
			self.step(step);
			return;
		}
		if self.viewing.is_some() {
			if key.is("escape") {
				self.show(None);
			}
			return;
		}
		if !self.lent
			&& let Some(dialog) = &mut self.dialog
		{
			let answer = dialog.key(key);
			self.answer = answer.or(self.answer.take());
			return;
		}
		if self.completion.is_open() {
			match key.name.as_str() {
				"escape" => return self.completion.dismiss(),
				"tab" => {
					self.completion.accept(&mut self.draft);
					return;
				},
				"enter" if !key.shift => {
					if self.completion.accept(&mut self.draft) {
						self.submit();
					}
					return;
				},
				_ if self.completion.moved(key) => return,
				_ => {},
			}
		}
		match key.name.as_str() {
			"escape" if self.lent => self.lent = false,
			"escape" => self.stop = self.busy.is_some(),
			"d" if key.ctrl && self.draft.text.is_empty() => self.quit = true,
			"l" if key.ctrl => {},
			"p" if key.alt => self.msg(Msg::Model),
			"tab" if key.shift => self.msg(Msg::Effort(None)),
			"up" if key.alt => self.msg(Msg::Unqueue),
			_ => {
				if self.draft.key(key) == Keyed::Submit {
					self.submit();
				} else {
					self.drafted();
				}
			},
		}
	}

	/// ⌃C: stops the turn, else clears the draft, else leaves when pressed
	/// twice.
	fn leaving_or_stopping(&mut self) {
		if self.busy.is_some() {
			self.stop = true;
		} else if self.sheet.take().is_some() {
			// Closed.
		} else if !self.draft.text.is_empty() || !self.draft.files.is_empty() {
			self.draft.take();
			self.drafted();
		} else if self.leaving.is_some_and(|at| at.elapsed() < AGAIN) {
			self.quit = true;
		} else {
			self.leaving = Some(Instant::now());
		}
	}

	/// Handles what a node reported.
	fn msg(&mut self, msg: Msg) {
		match msg {
			Msg::Edit(edit) => {
				self.draft.edit(&edit);
				self.drafted();
			},
			Msg::Undo => {
				self.draft.undo();
				self.drafted();
			},
			Msg::Compose => {
				self.lent = self.dialog.is_some();
				// Tern asks for the keys: answer even when they were ours.
				self.focus = None;
			},
			Msg::Submit => self.submit(),
			Msg::Send(text) => self.send(Prompt::new(text)),
			Msg::Stop => self.stop = self.busy.is_some(),
			Msg::Model => {
				let picker = Picker::models(MODELS[self.model].id);
				self.sheet.get_or_insert(Sheet::Picker(picker));
			},
			Msg::Effort(level) => {
				self.effort = level
					.and_then(|level| EFFORTS.iter().position(|e| *e == level))
					.unwrap_or((self.effort + 1) % EFFORTS.len());
			},
			Msg::Unqueue => self.unqueue(),
			Msg::Detach(id) => self.draft.files.retain(|file| file.id != id),
			Msg::Agents => {
				let picker = Picker::agents(self.agents.iter().map(|agent| (agent.name, agent.task)));
				self.sheet.get_or_insert(Sheet::Picker(picker));
			},
			Msg::View(name) => self.show(Some(&name)),
			Msg::Back => self.show(None),
			Msg::Copy(id) => {
				let text = self
					.blocks
					.iter()
					.find(|block| block.id == id)
					.map(|block| block.text.clone());
				if let Some(text) = text {
					self.copy(&text);
				}
			},
			Msg::Rewind { id, resend } => self.rewind(id, resend),
			Msg::Dialog(key, act) => {
				if let Some(dialog) = self.dialog.as_mut().filter(|dialog| dialog.key == key) {
					self.lent = false;
					let answer = dialog.act(&act);
					self.answer = answer.or(self.answer.take());
				}
			},
			Msg::Sheet(act) => {
				if let Some(sheet) = &mut self.sheet {
					let step = sheet.act(&act);
					self.step(step);
				}
			},
			Msg::Complete(act) => match act {
				Act::Select(row) => self.completion.select(&row),
				Act::Activate(row) => {
					self.completion.select(&row);
					self.completion.accept(&mut self.draft);
				},
				Act::Press(_) => {},
			},
		}
	}

	/// Does what the sheet asks.
	fn step(&mut self, step: Step) {
		match step {
			Step::Stay => return,
			Step::Copy(text) => return self.copy(&text),
			Step::Close => {},
			Step::Answered(answer) => self.answer = Some(answer),
			Step::Picked(picks, id) => match picks {
				Picks::Model => {
					self.model = MODELS
						.iter()
						.position(|model| model.id == id)
						.unwrap_or(self.model);
				},
				Picks::Effort => self.msg(Msg::Effort(Some(id))),
				Picks::Agent => self.show(Some(&id)),
			},
		}
		self.sheet = None;
	}

	/// Shows subagent `name`'s transcript, or the conversation.
	fn show(&mut self, name: Option<&str>) {
		self.viewing = name.and_then(|name| {
			let agent = self.agents.iter().find(|agent| agent.name == name)?;
			Some(agent.name)
		});
		// The clocks are drawn anew.
		for agent in &mut self.agents {
			agent.seen = ms(agent.since.elapsed());
		}
		if let Some(busy) = &mut self.busy {
			busy.age = i64::try_from(ms(busy.since.elapsed())).unwrap_or(i64::MAX);
		}
	}

	/// The draft changed: uploads new pictures and looks for completions.
	fn drafted(&mut self) {
		self.leaving = None;
		for file in &mut self.draft.files {
			let Some(kind) = file
				.kind
				.filter(|_| file.blob.is_none() && file.is_picture())
			else {
				continue;
			};
			if file.size > MAX_PICTURE
				|| !matches!(kind.mime(), "image/png" | "image/jpeg" | "image/gif" | "image/webp")
			{
				continue;
			}
			let sent = std::fs::read(&file.path)
				.map_err(Error::from)
				.and_then(|bytes| self.session.blob(bytes, Some(kind.mime())));
			match sent {
				Ok(blob) => file.blob = Some(blob),
				// It stays a plain attachment.
				Err(error) => tracing::debug!(%error, "a picture could not be shown"),
			}
		}
		let cwd = &self.cwd;
		self
			.completion
			.update(&self.draft, || project::files_below(cwd));
	}

	/// Sends the draft.
	fn submit(&mut self) {
		let prompt = self.draft.take();
		self.drafted();
		self.send(prompt);
	}

	/// Sends `prompt`: a command runs at once, a prompt waits its turn.
	fn send(&mut self, prompt: Prompt) {
		if prompt.is_empty() {
			return;
		}
		let mut words = prompt.text.split_whitespace();
		let command = words.next().and_then(|word| word.strip_prefix('/'));
		let rest = words.next();
		match (command, rest) {
			(Some("exit" | "quit"), _) => self.quit = true,
			(Some("model"), _) => self.msg(Msg::Model),
			(Some("effort"), Some(level)) if EFFORTS.contains(&level) => {
				self.msg(Msg::Effort(Some(level.to_owned())));
			},
			(Some("effort"), _) => {
				let picker = Picker::efforts(EFFORTS[self.effort]);
				self.sheet.get_or_insert(Sheet::Picker(picker));
			},
			_ => self.queue.push_back(prompt),
		}
	}

	/// Puts the waiting prompts back into the draft, before what it holds.
	fn unqueue(&mut self) {
		let mut texts = Vec::with_capacity(self.queue.len() + 1);
		let draft = std::mem::take(&mut self.draft.text);
		for prompt in self.queue.drain(..) {
			texts.push(prompt.text);
			self.draft.files.extend(prompt.files);
		}
		texts.push(draft);
		texts.retain(|text| !text.trim().is_empty());
		self.draft.set(texts.join("\n\n"));
	}

	/// Goes back to before message `id` and drafts it, or sends it again.
	fn rewind(&mut self, id: u64, resend: bool) {
		let Some(at) = self.blocks.iter().position(|block| block.id == id) else {
			return;
		};
		if self.busy.is_some() {
			// The blocks are the turn's until it stopped.
			self.stop = true;
			self.rewound = Some((id, resend));
			return;
		}
		let prompt = self.blocks[at].prompt.clone().unwrap_or_default();
		self.blocks.truncate(at);
		if resend {
			self.queue.push_front(prompt);
		} else {
			self.draft.set(prompt.text);
			self.draft.files = prompt.files;
			self.focus = None;
		}
	}

	/// Puts `text` on the clipboard.
	fn copy(&mut self, text: &str) {
		self.send_raw(&format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(text)));
	}

	// ------------------------------------------------------------ telling

	/// Writes a terminal sequence.
	fn send_raw(&mut self, sequence: &str) {
		if let Err(error) = self.session.write_raw(sequence.as_bytes()) {
			tracing::debug!(%error, "the demo agent's terminal took no more");
		}
	}

	/// Names the session.
	pub(super) fn title(&mut self, title: &str) {
		self.send_raw(&format!("\x1b]2;{title}\x1b\\"));
	}

	/// Reports what the agent does (OSC 7501), which raises Tern's needs-you
	/// notices and the Live Activity.
	pub(super) fn report(&mut self, status: Status, msg: Option<&str>) {
		let state = match status {
			Status::Idle => "idle".to_owned(),
			Status::Working => "working".to_owned(),
			Status::Blocked(kind) => format!("blocked:kind={kind}"),
			Status::Done => "done".to_owned(),
		};
		let mut report = format!("\x1b]7501;state={state}:app=omp");
		if let Some(msg) = msg {
			report.push_str(":msg=");
			report.push_str(&STANDARD.encode(msg.replace('\n', " ")));
		}
		report.push_str("\x1b\\");
		if report != self.report {
			self.send_raw(&report);
			self.report = report;
		}
	}

	/// Says what the agent is doing now.
	pub(super) fn label(&mut self, label: &str) {
		if let Some(busy) = &mut self.busy
			&& busy.label != label
		{
			label.clone_into(&mut busy.label);
			self.dirty = true;
			self.report(Status::Working, Some(label));
		}
	}

	/// A new id for a block.
	pub(super) fn next_id(&mut self) -> u64 {
		self.last += 1;
		self.last
	}

	/// Adds a line of the program itself.
	pub(super) fn notice(&mut self, tone: &str, text: &str) {
		let id = self.next_id();
		let key = format!("n{id}");
		let node = view::notice(&key, tone, text);
		self.push(Block {
			id,
			key,
			node,
			parts: Vec::new(),
			closed: true,
			text: text.to_owned(),
			prompt: None,
		});
	}

	/// Adds a block to the conversation.
	pub(super) fn push(&mut self, block: Block) {
		self.blocks.push(block);
		self.dirty = true;
	}

	/// Asks for a frame.
	pub(super) const fn touch(&mut self) {
		self.dirty = true;
	}

	/// Whether the user asked to stop the turn.
	pub(super) const fn stopping(&self) -> bool {
		self.stop
	}

	/// The model's name.
	pub(super) const fn model_name(&self) -> &'static str {
		MODELS[self.model].name
	}

	/// Counts `text` as part of the context.
	pub(super) const fn count(&mut self, text: &str) {
		self.used += (text.len() / 4) as u64;
	}

	/// Forgets the conversation, keeping about `summary` of it.
	pub(super) const fn forget(&mut self, summary: &str) {
		self.used = BASE;
		self.count(summary);
	}

	/// The thinking level, 0 being none.
	pub(super) const fn depth(&self) -> usize {
		self.effort
	}

	/// The time as the user's clock shows it.
	pub(super) fn clock(&self) -> String {
		let format = if self.session.caps().hour12 {
			"%-I:%M %p"
		} else {
			"%H:%M"
		};
		jiff::Zoned::now().strftime(format).to_string()
	}

	// ------------------------------------------------------------ turns

	/// Opens a turn.
	pub(super) fn begin(&mut self) {
		self.stop = false;
		self.leaving = None;
		self.busy = Some(Busy { label: "Working".to_owned(), since: Instant::now(), age: 0 });
		self.report(Status::Working, Some("Working"));
		self.dirty = true;
	}

	/// Closes the turn. The prompts queued behind an interrupted one go back
	/// to the draft: the user stopped to say something.
	pub(super) fn end(&mut self, interrupted: bool) {
		self.busy = None;
		if interrupted && !self.queue.is_empty() && self.draft.text.is_empty() {
			self.unqueue();
		}
		self.todo = None;
		self.sheet = None;
		self.stop = false;
		self.report(
			if interrupted {
				Status::Idle
			} else {
				Status::Done
			},
			None,
		);
		// Tern may let go of old blocks in a very long session.
		if self.viewing.is_none() && self.paint().is_ok() {
			for block in self.blocks.iter().rev().take(16) {
				let id = format!("main.{}", block.key);
				if let Err(error) = self.session.settle(self.surface, &id) {
					tracing::debug!(%error, "a block was not settled");
					break;
				}
			}
		}
		self.dirty = true;
	}

	/// Clears the conversation.
	pub(super) fn clear(&mut self) {
		self.blocks.clear();
		self.agents.clear();
		self.viewing = None;
		self.refining = None;
		self.used = BASE;
		self.dirty = true;
	}

	// ------------------------------------------------------------ drawing

	/// Draws the chat when it changed.
	pub(super) fn paint(&mut self) -> Result<(), Halt> {
		if !std::mem::take(&mut self.dirty) {
			return Ok(());
		}
		let view = self.view();
		let focus = self.wanted_focus();
		let drawn = self.session.render(self.surface, view).and_then(|()| {
			if self.focus.as_ref() == Some(&focus) {
				return Ok(());
			}
			let sent = self.session.focus(self.surface, focus.as_deref());
			self.focus = Some(focus);
			sent
		});
		match drawn {
			Ok(()) => Ok(()),
			// Tern let go of it; `input` opens another.
			Err(Error::SurfaceClosed(_)) => Ok(()),
			Err(error @ Error::DuplicateId { .. }) => {
				tracing::error!(%error, "the demo agent drew two nodes with one key");
				Ok(())
			},
			Err(error) => {
				tracing::warn!(%error, "the demo agent could not draw");
				Err(Halt::Quit)
			},
		}
	}

	/// The node that should have the keys.
	fn wanted_focus(&self) -> Option<String> {
		if self.sheet.is_some() || self.viewing.is_some() {
			return None;
		}
		match &self.dialog {
			Some(dialog) if !self.lent => dialog.focus(DIALOG),
			_ => Some(INPUT.to_owned()),
		}
	}

	/// What the pane shows.
	fn view(&self) -> View<Msg> {
		let viewed = self
			.viewing
			.and_then(|name| self.agents.iter().find(|agent| agent.name == name));
		let mut main: Vec<Node<Msg>> = Vec::with_capacity(self.blocks.len() + 4);
		if let Some(agent) = viewed {
			main.extend(agent.blocks.iter().map(|block| block.node.clone()));
		} else {
			main.extend(nodes![
				ui::spacer().key("top").prop("size", "sm"),
				view::welcome(),
				ui::spacer().key("gap").prop("size", "sm"),
			]);
			if self.blocks.iter().all(|block| block.prompt.is_none()) {
				main.push(view::suggestions("offers", &OFFERS));
			}
			main.extend(self.blocks.iter().map(|block| block.node.clone()));
		}
		let model = self.model_name();
		let placeholder = if self.leaving.is_some_and(|at| at.elapsed() < AGAIN) {
			"Press ⌃C again to leave"
		} else if self.refining.is_some() {
			"Say what the plan should change"
		} else {
			"Ask the demo agent · / commands · @ files"
		};
		let dock = Dock {
			draft: &self.draft,
			placeholder,
			busy: self
				.busy
				.as_ref()
				.filter(|_| viewed.is_none())
				.map(|busy| (busy.label.as_str(), busy.age)),
			todo: self.todo.as_ref(),
			queue: self
				.queue
				.iter()
				.map(|prompt| prompt.text.as_str())
				.collect(),
			agents: self.agents.iter().map(|agent| agent.face(model)).collect(),
			tray: self.session.caps().has_feature("tray"),
			viewing: viewed.map(|agent| agent.name),
			model,
			effort: EFFORTS[self.effort],
			context: ((self.used as f64 / WINDOW as f64).min(1.0), WINDOW),
			dialog: self.dialog.as_ref().map(Dialog::node),
			folded: self.dialog.is_some() && !self.lent,
		};
		let mut layer: Vec<Node<Msg>> = Vec::new();
		layer.extend(self.sheet.as_ref().map(Sheet::node));
		if self.sheet.is_none() && (self.dialog.is_none() || self.lent) {
			layer.extend(self.completion.node());
		}
		View::new().main(main).dock(dock.nodes()).layer(layer)
	}
}
