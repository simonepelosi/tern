//! The user's prompts: where a submission goes (a prompt, a steer, the
//! queue, or the queue after interrupting the turn), the turn it starts,
//! cancelling it, and the program status the turns report.

use std::time::Instant;

use serde_json::Value;
use stencil_acp::{
	acp,
	ext::{self, SteerOutcome},
};

use super::{
	App, Status, Turn, Ui,
	requests::{Cancel, Pending},
	sign_in::auth_need,
};
use crate::{
	agy,
	composer::Attachment,
	model::{self, Entry, Tone, User},
	osc, prompt,
	transcript::{Carry, End, now_ms},
	view::dock::{Delivery, Queued},
};

/// A steer the agent hasn't answered yet.
pub(super) struct Steer {
	/// Its text and images, queued as they are when it is refused.
	pub(super) prompt: Queued,
	/// The images the agent got, for its user card.
	pub(super) images: Vec<Option<String>>,
	pub(super) media:  Vec<model::Attachment>,
	/// What was sent, for a later rewind once the agent takes it.
	pub(super) sent:   Vec<acp::ContentBlock>,
	/// How many prompts ahead of the follow-ups were queued before it.
	pub(super) before: usize,
}

impl Steer {
	/// The refused steer back in `queue`, behind the prompts submitted
	/// before it and ahead of those submitted while it was out and of the
	/// follow-ups.
	pub(super) fn requeue(self, queue: &mut Vec<Queued>) {
		let at = self.before.min(ahead(queue));
		queue.insert(at, self.prompt);
	}
}

/// How many queued prompts go before the follow-ups.
fn ahead(queue: &[Queued]) -> usize {
	queue.partition_point(|q| q.delivery == Delivery::Interrupt)
}

/// Queues `prompt`: a follow-up last, any other behind the prompts already
/// waiting and ahead of the follow-ups.
pub(super) fn enqueue(queue: &mut Vec<Queued>, prompt: Queued) {
	let at = match prompt.delivery {
		Delivery::Interrupt => ahead(queue),
		Delivery::FollowUp => queue.len(),
	};
	queue.insert(at, prompt);
}

/// Where a submission goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
	/// Into the running turn: `_session/steering`, or another
	/// `session/prompt` to an agent that steers with one
	/// ([`ext::prompt_steering`]).
	Steer,
	/// The queue, ahead of the follow-ups, once the running turn is told to
	/// stop (`session/cancel`) so the prompt goes next.
	Interrupt,
	/// The queue, for later.
	Queue,
	/// `session/prompt`, starting a turn.
	Prompt,
}

/// What decides where a submission goes and whether the queue drains.
#[derive(Clone, Copy, Debug)]
pub(super) struct Gate {
	/// A session exists.
	pub(super) session:  bool,
	/// A model, thinking level, mode or option the chat set is unanswered.
	pub(super) settling: bool,
	/// A turn runs.
	pub(super) turn:     bool,
	/// The running turn is being cancelled.
	pub(super) stopping: bool,
	/// A steer is unanswered.
	pub(super) steering: bool,
	/// The agent takes steers: `_session/steering`, or another
	/// `session/prompt`.
	pub(super) steers:   bool,
	/// A refused steer asked for a sign-in, which the queue waits for.
	pub(super) owed:     bool,
	/// The submission is a command the agent runs only as a prompt of its
	/// own, or goes behind one ([`App::held`]).
	pub(super) held:     bool,
}

impl Gate {
	/// Where a submission `delivery` asks for goes. Nothing overtakes an
	/// unanswered steer: while one is out, and while there is no session,
	/// submissions queue. A new turn waits for the settings the chat set to
	/// land. A running turn takes one that interrupts as a steer when the
	/// agent supports them, else stops for it; a follow-up, a command the
	/// agent wouldn't run from a steer with what is sent after it, and
	/// anything while the turn is already stopping, waits for it to end.
	pub(super) const fn lane(self, delivery: Delivery) -> Lane {
		if !self.session || self.steering {
			return Lane::Queue;
		}
		if !self.turn {
			return if self.settling {
				Lane::Queue
			} else {
				Lane::Prompt
			};
		}
		if self.stopping || matches!(delivery, Delivery::FollowUp) {
			Lane::Queue
		} else if self.steers {
			if self.held { Lane::Queue } else { Lane::Steer }
		} else {
			Lane::Interrupt
		}
	}

	/// Whether a queued prompt may go: a session exists, the settings the
	/// chat set landed, no turn runs, no steer is unanswered and no sign-in
	/// is owed.
	pub(super) const fn drains(self) -> bool {
		self.session && !self.settling && !self.turn && !self.steering && !self.owed
	}
}

/// Whether a steer's outcome means the agent has the text; anything else
/// (an error, `promptRequired`, `failed`) sends it as a prompt after the
/// turn.
pub(super) const fn taken(outcome: Option<SteerOutcome>) -> bool {
	matches!(outcome, Some(SteerOutcome::Injected | SteerOutcome::StartedNewTurn))
}

/// The bytes base64 `data` decodes to.
pub(super) fn decoded_len(data: &str) -> u64 {
	let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
	let pad = if data.ends_with("==") {
		2
	} else {
		u64::from(data.ends_with('='))
	};
	(len / 4 * 3).saturating_sub(pad)
}

/// Drops the images `limits` don't allow from the prompt (too large, or past
/// the count); how many it dropped.
pub(super) fn limit_images(prompt: &mut prompt::Prompt, limits: &ext::ImageLimits) -> usize {
	let before = prompt.blocks.len();
	let mut previews = std::mem::take(&mut prompt.images).into_iter();
	prompt.blocks.retain(|block| {
		let acp::ContentBlock::Image(image) = block else {
			return true;
		};
		let preview = previews.next().flatten();
		let fits = limits
			.max_bytes
			.is_none_or(|max| decoded_len(&image.data) <= max);
		let room = limits
			.max_images
			.is_none_or(|max| prompt.images.len() < max);
		if fits && room {
			prompt.images.push(preview);
		}
		fits && room
	});
	before - prompt.blocks.len()
}

/// How a turn that ended `end` settles the program status: stopped,
/// idle; failed, error with its message; else done.
pub(super) fn settled_of(end: &End) -> (osc::State, Option<String>) {
	match end {
		End::Response(result)
			if result.get("stopReason").and_then(Value::as_str) == Some("cancelled") =>
		{
			(osc::State::Idle, None)
		},
		End::Response(_) => (osc::State::Done, None),
		End::Failed { message, .. } => (osc::State::Error, Some(message.clone())),
		End::Interrupted | End::Preempted(_) => (osc::State::Idle, None),
	}
}

/// Rewrites a cancelled or interrupted turn end to [`End::Preempted`] when the
/// user interrupted it to send a queued prompt, leaving normal answers and
/// failures as they are.
pub(super) fn preempted_end(end: End) -> End {
	match end {
		End::Response(result)
			if result.get("stopReason").and_then(Value::as_str) == Some("cancelled") =>
		{
			End::Preempted(Some(result))
		},
		End::Interrupted => End::Preempted(None),
		other => other,
	}
}

/// The program status: blocked while a sheet waits on the user, working
/// while a turn runs, else how the last turn settled (`None`: nothing to
/// report).
pub(super) fn run_status<'a>(
	blocker: Option<(osc::Kind, &'a str)>,
	turn: bool,
	settled: Option<&'a (osc::State, Option<String>)>,
) -> Option<(osc::State, Option<osc::Kind>, Option<&'a str>)> {
	if let Some((kind, msg)) = blocker {
		return Some((osc::State::Blocked, Some(kind), Some(msg)));
	}
	if turn {
		return Some((osc::State::Working, None, None));
	}
	settled.map(|(state, msg)| (*state, None, msg.as_deref()))
}

impl Status {
	/// Removes the program status (the session was replaced, the agent
	/// exited, the chat closes); nothing is reported until the next turn.
	pub(super) fn clear(&mut self, ui: &mut Ui) {
		self.settled = None;
		if self.reported.take().is_some() {
			ui.raw(osc::STATUS_CLEAR);
		}
	}
}

impl App {
	/// Reports the program status (OSC 7501) when it changed: blocked on the
	/// first sheet waiting on the user, working while a turn runs, else how
	/// the last turn settled; cleared once none of those remain (a sheet
	/// opened before any turn was answered).
	pub(super) fn sync_status(&mut self, ui: &mut Ui) {
		let blocker = self.requests.blocker();
		let Some((state, kind, msg)) =
			run_status(blocker, self.prompts.turn.is_some(), self.status.settled.as_ref())
		else {
			if self.status.reported.take().is_some() {
				ui.raw(osc::STATUS_CLEAR);
			}
			return;
		};
		let tokens = self
			.transcript
			.session
			.usage
			.as_ref()
			.map(|u| u.used)
			.or_else(|| {
				self
					.transcript
					.items()
					.iter()
					.rev()
					.find_map(|item| match &item.entry {
						Entry::Turn(turn) => turn.usage.map(|u| u.total),
						_ => None,
					})
			});
		let meta = osc::StatusMeta { model: self.active_model(), tokens };
		let report = osc::status(state, kind, &self.launch.agent.id, msg, meta);
		if self.status.reported.as_ref() != Some(&report) {
			ui.raw(&report);
			self.status.reported = Some(report);
		}
	}

	/// Rejects a blank draft before taking it; empty Enter still controls the
	/// queue.
	pub(super) fn submit_draft(&mut self, ui: &mut Ui, delivery: Delivery) {
		if !self.draft.composer.text.is_empty()
			&& self.draft.composer.text.trim().is_empty()
			&& self.draft.composer.attachments().is_empty()
		{
			return;
		}
		let text = self.draft.composer.take();
		self.submit(ui, &text, delivery);
	}

	/// Sends what the user wrote with the composer's images: a local command
	/// runs here; else it goes where [`Gate::lane`] says for `delivery`. An
	/// empty submit that interrupts while a turn runs and prompts are queued
	/// stops the turn quietly so the queued prompts send next.
	pub(super) fn submit(&mut self, ui: &mut Ui, raw: &str, delivery: Delivery) {
		let text = raw.trim();
		if text.is_empty() && self.draft.composer.attachments().is_empty() {
			if raw.is_empty()
				&& delivery == Delivery::Interrupt
				&& self.prompts.turn.is_some()
				&& !self.prompts.queue.is_empty()
			{
				self.preempt_turn(ui);
			}
			return;
		}
		if self.command(ui, text) {
			return;
		}
		let prompt = Queued {
			text: text.to_owned(),
			attachments: self.draft.composer.take_attachments(),
			delivery,
			held: delivery == Delivery::Interrupt && self.held(text),
		};
		let gate = Gate { held: prompt.held, ..self.gate() };
		match gate.lane(delivery) {
			Lane::Steer => self.steer(prompt),
			Lane::Interrupt => {
				enqueue(&mut self.prompts.queue, prompt);
				self.preempt_turn(ui);
			},
			Lane::Queue => enqueue(&mut self.prompts.queue, prompt),
			Lane::Prompt => self.prompt(ui, prompt),
		}
	}

	/// Runs `text` when it is a local slash command; false when it goes to
	/// the agent.
	fn command(&mut self, ui: &mut Ui, text: &str) -> bool {
		let Some(command) = text.strip_prefix('/') else {
			return false;
		};
		let (name, arg) = command
			.split_once(char::is_whitespace)
			.unwrap_or((command, ""));
		self.local(ui, name, arg.trim())
	}

	/// The state routing submissions and draining the queue.
	fn gate(&self) -> Gate {
		Gate {
			// A promptly edited message must not reach the old session while
			// its replacement is still opening; a prompt waits while the
			// agent's program is gone (Restart reopens the session first).
			session:  self.session.id.is_some()
				&& self.agent.client.is_some()
				&& !self.opening_session(),
			settling: self.settling(),
			turn:     self.prompts.turn.is_some(),
			stopping: self.prompts.turn.as_ref().is_some_and(|t| t.stopping),
			steering: self.prompts.steering.is_some(),
			steers:   self
				.agent
				.init
				.as_ref()
				.is_some_and(|init| ext::steering(init) || ext::prompt_steering(init)),
			owed:     self.sign_in.owed,
			// About a submission: [`App::submit`] fills it in.
			held:     false,
		}
	}

	/// Whether the agent takes a steer as another `session/prompt` rather
	/// than `_session/steering` ([`ext::prompt_steering`]).
	fn steers_by_prompt(&self) -> bool {
		self
			.agent
			.init
			.as_ref()
			.is_some_and(|init| !ext::steering(init) && ext::prompt_steering(init))
	}

	/// Whether `text` waits for the running turn to end instead of steering
	/// into it ([`Gate::held`]): a slash command for an agent that runs none
	/// from a steer (Codex passes steered text to the model unparsed), and
	/// what is sent while such a command, or a prompt behind it, still waits.
	/// `/plan`, then `design X`, plans X.
	fn held(&self, text: &str) -> bool {
		let Some(init) = self.agent.init.as_ref() else {
			return false;
		};
		if ext::steers_commands(init) {
			return false;
		}
		let queue = &self.prompts.queue;
		if queue[..ahead(queue)].last().is_some_and(|q| q.held) {
			return true;
		}
		let Some(name) = text
			.strip_prefix('/')
			.and_then(|rest| rest.split_whitespace().next())
		else {
			return false;
		};
		let commands = &self.transcript.session.commands;
		if commands.is_empty() {
			return ext::codex_builtin(name);
		}
		commands
			.iter()
			.any(|command| !command.name.starts_with('$') && command.name.eq_ignore_ascii_case(name))
	}

	/// Whether a `session/prompt` is in flight. An agent steered with another
	/// prompt answers the one before it at once: only the last answer ends
	/// the turn.
	pub(super) fn prompting(&self) -> bool {
		self.requests.in_flight(|p| matches!(p, Pending::Prompt(_)))
	}

	/// `text` and `attachments` as prompt blocks for this agent, with a
	/// notice when images had to stay behind.
	pub(super) fn build(&mut self, text: &str, attachments: Vec<Attachment>) -> prompt::Prompt {
		let none = acp::PromptCapabilities::default();
		let caps = self.agent.caps().map_or(&none, |c| &c.prompt_capabilities);
		let mut built = prompt::build(text, &self.launch.cwd, attachments, caps);
		if built.dropped > 0 {
			self.transcript.notice(
				Tone::Warning,
				stencil_i18n::tr!("app_prompts.doesn_t_take_images", agent = self.name()),
			);
		}
		let cut = limit_images(&mut built, &self.agent.images);
		if cut > 0 {
			self.transcript.notice(
				Tone::Warning,
				stencil_i18n::tr!(
					"app_prompts.left_out_other_can_t_take_too_large_or_too_many",
					count = cut,
					agent = self.name()
				),
			);
		}
		built
	}

	/// Sends `prompt` into the running turn: as `_session/steering`, which
	/// the dock shows until the agent answers, or as another `session/prompt`
	/// to an agent that steers with one.
	fn steer(&mut self, prompt: Queued) {
		let Some(session) = self.session.id.clone() else {
			return;
		};
		if self.steers_by_prompt() {
			return self.prompt_into_turn(session, prompt);
		}
		// The images are kept to go with the text if it has to queue.
		let built = self.build(&prompt.text, prompt.attachments.clone());
		if built.blocks.is_empty() {
			return;
		}
		let request = ext::SteerRequest::new(session, built.blocks);
		self.request(ext::STEERING, &request, Pending::Steer);
		self.prompts.steering = Some(Steer {
			prompt,
			images: built.images,
			media: built.media,
			sent: request.prompt,
			before: ahead(&self.prompts.queue),
		});
	}

	/// Sends `prompt` as another `session/prompt` while the turn runs. The
	/// agent takes it into the turn, or starts the next turn with it when
	/// this one just ended, so it joins the transcript now; the turn ends with
	/// its answer ([`App::prompting`]). Nothing is cancelled: the agent's
	/// subagents and background tasks keep running.
	fn prompt_into_turn(&mut self, session: acp::SessionId, prompt: Queued) {
		let built = self.build(&prompt.text, prompt.attachments);
		if built.blocks.is_empty() {
			return;
		}
		self.transcript.steer_user(User {
			attachments: built.media,
			..User::live(prompt.text, built.images, now_ms())
		});
		let request = acp::PromptRequest::new(session, built.blocks);
		self.request(acp::AGENT_METHOD_NAMES.session_prompt, &request, Pending::Prompt(None));
		self.transcript.keep_files(request.prompt);
	}

	/// The agent answered the steer: taken, it joins the transcript (its own
	/// user card when the turn already ended); else it queues with its
	/// images, ahead of what was submitted while it was out. Either way the
	/// queue it held back may drain.
	pub(super) fn steered(&mut self, ui: &mut Ui, outcome: Option<SteerOutcome>) {
		let Some(steer) = self.prompts.steering.take() else {
			return;
		};
		if taken(outcome) {
			self.transcript.steer_user(User {
				attachments: steer.media,
				..User::live(steer.prompt.text, steer.images, now_ms())
			});
			self.transcript.keep_files(steer.sent);
		} else {
			steer.requeue(&mut self.prompts.queue);
		}
		self.drain_queue(ui);
	}

	/// What goes ahead of `new` in a session that began without the
	/// conversation before it ([`Transcript::rewind_context`]): for Antigravity
	/// as much as it reads along.
	///
	/// [`Transcript::rewind_context`]: crate::transcript::Transcript::rewind_context
	pub(super) fn earlier_messages(&self, new: &prompt::Prompt) -> Vec<acp::ContentBlock> {
		let room = if self.antigravity() {
			agy::REWOUND_PROMPT.saturating_sub(new.text_len())
		} else {
			usize::MAX
		};
		let none = acp::PromptCapabilities::default();
		let limits = &self.agent.images;
		let client = self.agent.client.as_ref();
		self.transcript.rewind_context(&Carry {
			room,
			caps: self.agent.caps().map_or(&none, |c| &c.prompt_capabilities),
			images: ext::ImageLimits {
				max_bytes:  limits.max_bytes,
				max_images: limits
					.max_images
					.map(|max| max.saturating_sub(new.images.len())),
			},
			terminal: &|id: &str| Some(client?.terminal(id)?.output.to_owned()),
		})
	}

	/// Sends `prompt` as `session/prompt`.
	fn prompt(&mut self, ui: &mut Ui, prompt: Queued) {
		let Some(session) = self.session.id.clone() else {
			return;
		};
		let mut built = self.build(&prompt.text, prompt.attachments);
		if built.blocks.is_empty() {
			return;
		}
		let mut blocks = self.earlier_messages(&built);
		let earlier = blocks.len();
		blocks.append(&mut built.blocks);
		self.transcript.submit_user(User {
			attachments: built.media,
			..User::live(prompt.text.clone(), built.images, now_ms())
		});
		let request = acp::PromptRequest::new(session, blocks);
		self.request(
			acp::AGENT_METHOD_NAMES.session_prompt,
			&request,
			Pending::Prompt(Some(prompt.text)),
		);
		self
			.transcript
			.keep_files(request.prompt.into_iter().skip(earlier));
		self.index_session(None);
		self.prompts.turn = Some(Turn {
			started:   Instant::now(),
			age:       None,
			stopping:  false,
			preempted: false,
			agent:     false,
		});
		ui.raw(osc::BUSY);
	}

	/// The turn ended: the transcript closes it, then the queue drains,
	/// unless a refused steer asked for a sign-in: that is asked for first.
	pub(super) fn end_turn(&mut self, ui: &mut Ui, end: End) {
		let preempted = self.prompts.turn.take().is_some_and(|t| t.preempted);
		let end = if preempted { preempted_end(end) } else { end };
		let answered = matches!(end, End::Response(_));
		self.status.settled = Some(settled_of(&end));
		self.transcript.end_turn(end, now_ms());
		ui.raw(osc::IDLE);
		if answered {
			self.refresh_agy(false);
		}
		if self.sign_in.owed {
			match self.sign_in.offer.take() {
				Some(err) => self.open_auth_for(&err, auth_need(&err)),
				// A prompt sent since then went through: no sign-in is needed.
				None if answered => self.sign_in.owed = false,
				None => {},
			}
		}
		self.drain_queue(ui);
	}

	/// Sends the oldest queued prompt once a session exists, no turn runs
	/// and no steer is out ([`Gate::drains`]); a queued local command (the
	/// launch's `--prompt`) runs and the next one goes.
	pub(super) fn drain_queue(&mut self, ui: &mut Ui) {
		while self.gate().drains() && !self.prompts.queue.is_empty() {
			let next = self.prompts.queue.remove(0);
			if !self.command(ui, &next.text) {
				self.prompt(ui, next);
			}
		}
	}

	/// Alt+Up / the queue's Edit: the last queued prompt back into the
	/// composer, text and images ahead of the draft's.
	pub(super) fn unqueue(&mut self) {
		let Some(last) = self.prompts.queue.pop() else {
			return;
		};
		// A prompt submitted before the steer out left: the steer's place
		// moves up with it.
		if let Some(steer) = &mut self.prompts.steering {
			steer.before = steer.before.min(self.prompts.queue.len());
		}
		let text = if self.draft.composer.text.is_empty() {
			last.text
		} else {
			format!("{}\n{}", last.text, self.draft.composer.text)
		};
		self.draft.composer.set(text, None);
		let mut attachments = last.attachments;
		attachments.extend(self.draft.composer.take_attachments());
		for attachment in attachments {
			self.draft.composer.attach(attachment);
		}
	}

	/// Esc while busy: `session/cancel`; the agent requests the turn scopes
	/// (permissions, Cursor's asks, elicitations of the session or of the
	/// prompt request) close, answered cancelled. A turn the agent started
	/// itself ends here, as no prompt answer will.
	pub(super) fn cancel_turn(&mut self, ui: &mut Ui) {
		self.stop_turn(ui, false);
	}

	/// A prompt that interrupts while a turn runs: stops the turn quietly so
	/// the queued prompts send next.
	fn preempt_turn(&mut self, ui: &mut Ui) {
		self.stop_turn(ui, true);
	}

	/// Cancels the running turn (`session/cancel`); `preempted` suppresses the
	/// interrupt error when the turn settles.
	fn stop_turn(&mut self, ui: &mut Ui, preempted: bool) {
		let (Some(turn), Some(session)) = (&mut self.prompts.turn, self.session.id.clone()) else {
			return;
		};
		if preempted && turn.stopping {
			return;
		}
		if preempted {
			turn.preempted = true;
		}
		turn.stopping = true;
		let agent = turn.agent;
		let Some(client) = &self.agent.client else {
			return;
		};
		client.notify(
			acp::AGENT_METHOD_NAMES.session_cancel,
			&acp::CancelNotification::new(session.clone()),
		);
		let prompts = self.requests.ids(|p| matches!(p, Pending::Prompt(_)));
		self.cancel_scoped(&Cancel { session: Some(&*session.0), requests: &prompts });
		if agent {
			self.end_agent_turn(ui, (osc::State::Idle, None));
		}
	}
}
