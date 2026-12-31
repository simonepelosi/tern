//! `/btw`: a side question, answered in a note while the chat goes on.
//!
//! No agent takes one over ACP, so the chat does what Antigravity's own `/btw`
//! does: it forks the open session (`session/fork`), gives the fork the
//! session's settings, asks there and closes it. The open session never hears
//! of the question. The note can't show sheets, so what the fork asks the user
//! is declined.

use serde_json::Value;
use stencil_acp::{RpcError, acp};

use super::{
	App, Ui, params,
	requests::{Pending, Scope, Waiting},
};
use crate::{
	model::{AsideStatus, Tone, ToolStatus, assistant_only},
	osc,
	sessions::Index,
	view::AsideAction,
};

/// What the fork is told ahead of the question. Its settings may let it do
/// more, as the open session's do.
const PREFACE: &str = "The next message is a side question about the conversation so far. The \
                       main conversation goes on without you, so don't continue its work. Answer \
                       in one reply, from the conversation and, where that helps, by reading \
                       files and searching. Unless the question asks for it, don't edit files, \
                       change anything else, or start subagents or background tasks. Tool calls \
                       that need approval are denied.";

/// The request of a side question that is out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
	/// `session/fork`.
	Fork,
	/// `session/set_config_option`, a setting the fork didn't take over.
	Configure,
	/// `session/prompt`.
	Ask,
}

/// A side question asked in this chat. Kept once it ended: what its fork
/// still sends is recognized and dropped.
pub(super) struct Run {
	/// Its note's entry id.
	note:       u64,
	/// The fork, once made.
	fork:       Option<acp::SessionId>,
	/// The prompt, until it is sent.
	prompt:     Vec<acp::ContentBlock>,
	/// The settings given to the fork, each once.
	configured: Vec<acp::SessionConfigId>,
	/// It was answered, failed or stopped.
	ended:      bool,
}

/// The first setting of `open` that `fork` has at another value, other than
/// those `configured`.
fn unlike(
	open: &[acp::SessionConfigOption],
	fork: &[acp::SessionConfigOption],
	configured: &[acp::SessionConfigId],
) -> Option<(acp::SessionConfigId, acp::SessionConfigOptionValue)> {
	open
		.iter()
		.filter(|option| !configured.contains(&option.id))
		.find_map(|option| {
			let theirs = fork.iter().find(|o| o.id == option.id)?;
			let value = match (&option.kind, &theirs.kind) {
				(acp::SessionConfigKind::Select(a), acp::SessionConfigKind::Select(b))
					if a.current_value != b.current_value =>
				{
					acp::SessionConfigOptionValue::value_id(a.current_value.clone())
				},
				(acp::SessionConfigKind::Boolean(a), acp::SessionConfigKind::Boolean(b))
					if a.current_value != b.current_value =>
				{
					acp::SessionConfigOptionValue::Boolean { value: a.current_value }
				},
				_ => return None,
			};
			Some((option.id.clone(), value))
		})
}

impl App {
	/// `/btw question`: asks `question` in a fork of the open session, or
	/// says why it can't. It never reaches the open session.
	pub(super) fn ask_aside(&mut self, question: &str) {
		if question.is_empty() {
			self
				.transcript
				.notice(Tone::Info, stencil_i18n::tr!("app_btw.usage").into_owned());
			return;
		}
		let session = self
			.session
			.id
			.clone()
			.filter(|_| self.agent.client.is_some() && !self.opening_session());
		let Some(session) = session else {
			let reason = stencil_i18n::tr!("app_input.no_session_to_fork_yet");
			self
				.transcript
				.notice(Tone::Warning, stencil_i18n::tr!("app_btw.unavailable", reason = &*reason));
			return;
		};
		if !self.agent.can_fork() {
			let reason = stencil_i18n::tr!("app_input.can_t_fork_sessions", agent = self.name());
			self
				.transcript
				.notice(Tone::Warning, stencil_i18n::tr!("app_btw.unavailable", reason = &*reason));
			return;
		}
		let attachments = self.draft.composer.take_attachments();
		let mut built = self.build(question, attachments);
		let preface = acp::TextContent::new(PREFACE)
			.annotations(acp::Annotations::new().audience(vec![acp::Role::Assistant]));
		built.blocks.insert(0, acp::ContentBlock::Text(preface));
		let history = self.earlier_messages(&built);
		built.blocks.splice(0..0, history);
		let note = self.transcript.push_aside(question.to_owned());
		self.asides.push(Run {
			note,
			fork: None,
			prompt: built.blocks,
			configured: Vec::new(),
			ended: false,
		});
		let request = self.fork_request(session, None);
		self.request(acp::AGENT_METHOD_NAMES.session_fork, &request, Pending::Aside {
			note,
			step: Step::Fork,
		});
	}

	/// Side question `note`'s running run.
	fn aside(&mut self, note: u64) -> Option<&mut Run> {
		self.asides.iter_mut().find(|r| r.note == note && !r.ended)
	}

	/// The agent answered `step` of side question `note`.
	pub(super) fn aside_answered(&mut self, note: u64, step: Step, result: Value) {
		let next = match step {
			Step::Fork => serde_json::from_value::<acp::ForkSessionResponse>(result).map(|fork| {
				self.aside_forked(note, fork.session_id);
				Some(fork.config_options.unwrap_or_default())
			}),
			Step::Configure => serde_json::from_value::<acp::SetSessionConfigOptionResponse>(result)
				.map(|set| Some(set.config_options)),
			Step::Ask => {
				let status = match result.get("stopReason").and_then(Value::as_str) {
					Some("cancelled") => AsideStatus::Stopped,
					_ => AsideStatus::Done,
				};
				self.end_aside(note, status);
				Ok(None)
			},
		};
		match next {
			Ok(Some(config)) => self.advance_aside(note, &config),
			Ok(None) => {},
			Err(err) => self.end_aside(note, AsideStatus::Failed(err.to_string())),
		}
	}

	/// The agent refused `step` of side question `note`.
	pub(super) fn aside_refused(&mut self, note: u64, step: Step, err: RpcError) {
		tracing::debug!(?step, code = err.code, message = %err.message, "a side question failed");
		let status = match step {
			// Antigravity won't fork a session that has run subagents, for one.
			Step::Fork => AsideStatus::Failed(stencil_i18n::tr!(
				"app_btw.unavailable",
				reason = err.message.as_str()
			)),
			Step::Configure | Step::Ask => AsideStatus::Failed(err.message),
		};
		self.end_aside(note, status);
	}

	/// Session `fork` was made for side question `note`; it closes again when
	/// the question was stopped meanwhile. The agent may keep and list it, so
	/// its id is recorded for [`App::without_asides`].
	fn aside_forked(&mut self, note: u64, fork: acp::SessionId) {
		let recorded =
			self
				.aside_index()
				.touch(&fork.0, &self.launch.cwd, None, jiff::Timestamp::now());
		if let Err(err) = recorded {
			tracing::warn!(%err, "recording a side question's session failed");
		}
		let Some(run) = self.asides.iter_mut().find(|r| r.note == note) else {
			return;
		};
		run.fork = Some(fork.clone());
		if run.ended {
			self.close_session(fork);
		}
	}

	/// Gives side question `note`'s fork, whose settings are `config`, the
	/// next one the open session has otherwise; asks once they agree.
	fn advance_aside(&mut self, note: u64, config: &[acp::SessionConfigOption]) {
		let Some(run) = self.asides.iter_mut().find(|r| r.note == note && !r.ended) else {
			return;
		};
		let Some(fork) = run.fork.clone() else {
			return;
		};
		if let Some((id, value)) = unlike(&self.transcript.session.config, config, &run.configured) {
			run.configured.push(id.clone());
			let request = acp::SetSessionConfigOptionRequest::new(fork, id, value);
			self.request(
				acp::AGENT_METHOD_NAMES.session_set_config_option,
				&request,
				Pending::Aside { note, step: Step::Configure },
			);
			return;
		}
		let request = acp::PromptRequest::new(fork, std::mem::take(&mut run.prompt));
		self.request(acp::AGENT_METHOD_NAMES.session_prompt, &request, Pending::Aside {
			note,
			step: Step::Ask,
		});
	}

	/// Side question `note` ended as `status`: its note says so and its fork
	/// closes. Nothing when it ended before.
	pub(super) fn end_aside(&mut self, note: u64, status: AsideStatus) {
		let Some(run) = self.aside(note) else {
			return;
		};
		run.ended = true;
		run.prompt = Vec::new();
		let fork = run.fork.clone();
		self.transcript.with_aside(note, |aside| {
			aside.status = status;
			aside.call = None;
		});
		if let Some(fork) = fork {
			self.close_session(fork);
		}
	}

	/// Stops side question `note` if it runs.
	fn stop_aside(&mut self, note: u64) {
		let fork = self.aside(note).and_then(|run| run.fork.clone());
		if let (Some(fork), Some(client)) = (fork, &self.agent.client) {
			client.notify(acp::AGENT_METHOD_NAMES.session_cancel, &acp::CancelNotification::new(fork));
		}
		self.end_aside(note, AsideStatus::Stopped);
	}

	/// Stops the side questions running (Esc with no turn, the chat moving to
	/// another session, the agent gone); whether any ran.
	pub(super) fn stop_asides(&mut self) -> bool {
		let running: Vec<u64> = self
			.asides
			.iter()
			.filter(|run| !run.ended)
			.map(|run| run.note)
			.collect();
		for &note in &running {
			self.stop_aside(note);
		}
		!running.is_empty()
	}

	/// What the user did to side question `note`'s note.
	pub(super) fn aside_action(&mut self, ui: &mut Ui, note: u64, action: AsideAction) {
		match action {
			AsideAction::Copy => {
				if let Some(aside) = self.transcript.aside(note) {
					ui.raw(&osc::copy(aside.answer.trim()));
				}
			},
			AsideAction::Stop => self.stop_aside(note),
			AsideAction::Fold(folded) => {
				self
					.transcript
					.with_aside(note, |aside| aside.folded = folded);
			},
		}
	}

	/// Whether `session` is a side question's fork.
	pub(super) fn is_aside(&self, session: &acp::SessionId) -> bool {
		self
			.asides
			.iter()
			.any(|run| run.fork.as_ref() == Some(session))
	}

	/// A side question's fork sent `update`: its text and the call it runs
	/// show in the note.
	pub(super) fn aside_update(&mut self, note: acp::SessionNotification) {
		let Some(entry) = self
			.asides
			.iter()
			.find(|run| !run.ended && run.fork.as_ref() == Some(&note.session_id))
			.map(|run| run.note)
		else {
			return;
		};
		match note.update {
			acp::SessionUpdate::AgentMessageChunk(chunk) if !assistant_only(&chunk.content) => {
				if let acp::ContentBlock::Text(text) = chunk.content {
					self
						.transcript
						.with_aside(entry, |aside| aside.say(&text.text));
				}
			},
			acp::SessionUpdate::ToolCall(call) => {
				let settled = ToolStatus::from_acp(call.status).settled();
				self.transcript.with_aside(entry, |aside| {
					aside.split = true;
					aside.call = (!settled).then(|| (call.tool_call_id.0.to_string(), call.title));
				});
			},
			acp::SessionUpdate::ToolCallUpdate(update) => {
				let settled = update
					.fields
					.status
					.is_some_and(|s| ToolStatus::from_acp(s).settled());
				self.transcript.with_aside(entry, |aside| {
					let Some((_, title)) = aside
						.call
						.as_mut()
						.filter(|(id, _)| **id == *update.tool_call_id.0)
					else {
						return;
					};
					if settled {
						aside.call = None;
					} else if let Some(new) = update.fields.title {
						*title = new;
					}
				});
			},
			_ => {},
		}
	}

	/// Agent request `waiting` waits for its sheet, unless a side question's
	/// fork asks: that is declined at once, as in Antigravity's own `/btw`.
	pub(super) fn agent_asks(&mut self, waiting: Waiting) {
		let ours = match waiting.scope() {
			Scope::Call { session, .. } => self.is_aside(&session),
			Scope::Session(session) => self.is_aside(&acp::SessionId::new(session)),
			Scope::Request(id) => self
				.requests
				.ids(|p| matches!(p, Pending::Aside { .. }))
				.contains(&id),
			Scope::Turn | Scope::Unscoped => false,
		};
		if !ours {
			return self.requests.wait(waiting);
		}
		let answer = if let Waiting::Permission(_, request) = &waiting {
			let reject = request
				.options
				.iter()
				.find(|option| option.kind == acp::PermissionOptionKind::RejectOnce);
			let outcome = reject.map_or(acp::RequestPermissionOutcome::Cancelled, |option| {
				acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
					option.option_id.clone(),
				))
			});
			params(&acp::RequestPermissionResponse::new(outcome))
		} else {
			params(&acp::CreateElicitationResponse::new(acp::ElicitationAction::Decline))
		};
		if let Some(client) = &self.agent.client {
			client.respond(waiting.id().clone(), Ok(answer));
		}
	}

	/// The sessions side questions were asked in, by any chat with this agent.
	fn aside_index(&self) -> Index {
		Index::open(&self.launch.state_dir.join("btw"), &self.launch.agent.id)
	}

	/// The `sessions` the agent listed that aren't side questions' forks: the
	/// picker doesn't offer those, and `--continue` doesn't open one.
	pub(super) fn without_asides(
		&self,
		mut sessions: Vec<acp::SessionInfo>,
	) -> Vec<acp::SessionInfo> {
		if self.antigravity() {
			let asides = self.aside_index();
			sessions.retain(|session| !asides.holds(&session.session_id.0));
		}
		sessions
	}
}
