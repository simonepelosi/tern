//! The agent's life: installing its adapter, spawning it, `initialize`,
//! sending our requests, restarting it and stopping it when the chat leaves.

use std::{
	thread,
	time::{Duration, Instant},
};

use flume::Sender;
use serde::Serialize;
use serde_json::{Value, json};
use stencil_acp::{
	Client, Event, HostTools, ProtocolVersion, acp,
	catalog::{Launch as Via, Source},
	ext,
	install::{self, Installed, Progress},
	launch,
};
use stencil_thread::{Builder, Qos};

use super::{
	Agent, App, CLAUDE, CLOSE_WAIT, LogView, Ui, params,
	requests::{Pending, Request},
	session::merge_meta,
};
use crate::{
	Exit, Start,
	model::{CardAction, Entry, SetupState, Tone},
	osc,
	overlays::traffic::Traffic,
};

/// The environment variable Claude's adapter reads its thinking budget from.
const MAX_THINKING_TOKENS: &str = "MAX_THINKING_TOKENS";

/// What the install thread reports.
pub(super) enum Installing {
	/// A step or output line.
	Progress(Progress),
	/// It finished.
	Done(Result<Installed, String>),
}

/// The capabilities `initialize` advertises. With `host_tools` Tern serves
/// the agent's file reads and writes and its terminals (streaming their
/// output, `_meta.terminal_output`); without, the agent uses its own tools.
pub(super) fn client_caps(host_tools: bool) -> acp::ClientCapabilities {
	let mut meta = acp::Meta::new();
	if host_tools {
		meta.insert("terminal_output".to_owned(), Value::Bool(true));
	}
	meta.insert("terminal-auth".to_owned(), Value::Bool(true));
	acp::ClientCapabilities::new()
		.fs(
			acp::FileSystemCapabilities::new()
				.read_text_file(host_tools)
				.write_text_file(host_tools),
		)
		.terminal(host_tools)
		.auth(acp::AuthCapabilities::new().terminal(true))
		.elicitation(
			acp::ElicitationCapabilities::new()
				.form(acp::ElicitationFormCapabilities::new())
				.url(acp::ElicitationUrlCapabilities::new()),
		)
		.session(
			acp::ClientSessionCapabilities::new()
				.config_options(
					acp::SessionConfigOptionsCapabilities::new()
						.boolean(acp::BooleanConfigOptionCapabilities::new()),
				)
				.notices(acp::NoticeCapabilities::new())
				.compaction(acp::CompactionCapabilities::new()),
		)
		.plan(acp::PlanCapabilities::new())
		.subagents(acp::SubagentCapabilities::new())
		.meta(meta)
}

/// Claude's `options.thinking` for an adapter whose `MAX_THINKING_TOKENS` is
/// `max_tokens`: unset, adaptive; `N` > 0, that budget; either way with
/// summarized text, as recent models show none otherwise. `0` (thinking off)
/// sends nothing, keeping the adapter's own choice; so does an unreadable
/// value the adapter ignores.
pub(super) fn thinking(max_tokens: Option<&str>) -> Option<Value> {
	let Some(max) = max_tokens.map(str::trim) else {
		return Some(json!({"type": "adaptive", "display": "summarized"}));
	};
	match max.parse::<u64>() {
		Ok(0) => None,
		Ok(budget) => {
			Some(json!({"type": "enabled", "budgetTokens": budget, "display": "summarized"}))
		},
		Err(_) => Some(json!({"type": "adaptive", "display": "summarized"})),
	}
}

/// `_meta.claudeCode.options.thinking` for a session request.
pub(super) fn thinking_meta(thinking: Value) -> acp::Meta {
	let mut meta = acp::Meta::new();
	meta.insert("claudeCode".to_owned(), json!({"options": {"thinking": thinking}}));
	meta
}

impl Agent {
	/// The agent's capabilities, once initialized.
	pub(super) fn caps(&self) -> Option<&acp::AgentCapabilities> {
		self.init.as_ref().map(|i| &i.agent_capabilities)
	}

	/// Whether the agent can list sessions.
	pub(super) fn can_list(&self) -> bool {
		self
			.caps()
			.is_some_and(|c| c.session_capabilities.list.is_some())
	}

	/// Whether the agent can fork sessions.
	pub(super) fn can_fork(&self) -> bool {
		self
			.caps()
			.is_some_and(|c| c.session_capabilities.fork.is_some())
	}

	/// Whether the agent can delete sessions.
	pub(super) fn can_delete(&self) -> bool {
		self
			.caps()
			.is_some_and(|c| c.session_capabilities.delete.is_some())
	}

	/// Whether the agent can close sessions.
	pub(super) fn can_close(&self) -> bool {
		self
			.caps()
			.is_some_and(|c| c.session_capabilities.close.is_some())
	}

	/// Whether the agent can sign out.
	pub(super) fn can_logout(&self) -> bool {
		self.caps().is_some_and(|c| c.auth.logout.is_some())
	}

	/// Whether Tern keeps its own index of the agent's sessions: it can load
	/// them but not list them.
	pub(super) fn indexes(&self) -> bool {
		self.caps().is_some_and(|c| c.load_session) && !self.can_list()
	}

	/// The agent's `MAX_THINKING_TOKENS`: its launch's own, else the pane's.
	pub(super) fn max_thinking_tokens(&self) -> Option<String> {
		self
			.spec
			.as_ref()
			.and_then(|s| s.env.iter().find(|(k, _)| k == MAX_THINKING_TOKENS))
			.map(|(_, v)| v.clone())
			.or_else(|| std::env::var(MAX_THINKING_TOKENS).ok())
	}

	/// `goose configure`, with the Goose binary the chat runs when it is one.
	pub(super) fn goose_configure(&self) -> Vec<String> {
		let program = self
			.spec
			.as_ref()
			.map(|s| &s.program)
			.filter(|p| p.file_stem().is_some_and(|s| s == "goose"))
			.map_or_else(|| "goose".to_owned(), |p| p.display().to_string());
		vec![program, "configure".to_owned()]
	}
}

impl App {
	/// Turns paste reports on, draws the welcome card, then installs or
	/// spawns the agent.
	pub(super) fn begin(&mut self, ui: &mut Ui) {
		let on = self.draft.paste.start();
		ui.raw(&on);
		self.render(ui);
		self.install_or_spawn();
	}

	/// The version an adapter install targets, for agents Tern installs.
	fn install_target(&self) -> Option<String> {
		match &self.launch.agent.launch {
			Via::Npm { version, .. } => Some(version.clone()),
			_ => None,
		}
	}

	/// Installs the adapter on a thread when it's missing or outdated, else
	/// spawns the agent.
	pub(super) fn install_or_spawn(&mut self) {
		let agent = &self.launch.agent;
		let Some(target) = self.install_target() else {
			return self.spawn();
		};
		let have = install::installed(&agent.id, &self.launch.dirs).map(|i| i.version);
		if have.as_deref() == Some(target.as_str()) {
			return self.spawn();
		}
		let (tx, rx) = flume::unbounded();
		let (agent, dirs, path, wake) =
			(agent.clone(), self.launch.dirs.clone(), self.launch.path.clone(), self.wake());
		let spawned = Builder::new("acp-install", Qos::User).spawn(move || {
			let send = |tx: &Sender<Installing>, msg: Installing| {
				let _ = tx.send(msg);
				wake.wake();
			};
			let result =
				install::ensure(&agent, &dirs, &path, &mut |p| send(&tx, Installing::Progress(p)))
					.map_err(|err| err.to_string());
			send(&tx, Installing::Done(result));
		});
		if let Err(err) = spawned {
			self.transcript.error(
				stencil_i18n::tr!("app_agent.couldn_t_set_up", agent = self.name()),
				None,
				err.to_string(),
				vec![CardAction::RetryInstall],
			);
			return;
		}
		self.agent.install = Some(rx);
		self.agent.setup = Some(self.transcript.push(Entry::Setup {
			name:   self.name().to_owned(),
			step:   stencil_i18n::tr!("app_agent.preparing").into_owned(),
			output: Vec::new(),
			state:  SetupState::Running,
		}));
	}

	/// Folds the install thread's reports in.
	pub(super) fn drain_install(&mut self) {
		let Some(rx) = &self.agent.install else {
			return;
		};
		let reports: Vec<Installing> = rx.try_iter().collect();
		for report in reports {
			self.screen.dirty = true;
			let setup = self.agent.setup;
			match report {
				Installing::Progress(progress) => {
					if let Some(i) = setup {
						self.transcript.update(i, |e| {
							if let Entry::Setup { step, output, .. } = e {
								match progress {
									Progress::Step(s) => *step = s,
									Progress::Output(line) => output.push(line),
								}
							}
						});
					}
				},
				Installing::Done(result) => {
					self.agent.install = None;
					let ok = result.is_ok();
					if let Some(i) = setup {
						self.transcript.update(i, |e| {
							if let Entry::Setup { state, step, .. } = e {
								*state = if ok {
									SetupState::Done
								} else {
									SetupState::Failed
								};
								if ok {
									*step = stencil_i18n::tr!("app_agent.ready").into_owned();
								}
							}
						});
					}
					match result {
						Ok(_) => self.spawn(),
						Err(err)
							if install::installed(&self.launch.agent.id, &self.launch.dirs).is_some() =>
						{
							self.transcript.notice(
								Tone::Warning,
								stencil_i18n::tr!(
									"app_agent.couldn_t_update_s_adapter",
									agent = self.name(),
									error = err.as_str()
								),
							);
							self.spawn();
						},
						Err(err) => {
							let mut actions = vec![CardAction::RetryInstall];
							if self.launch.agent.source == Source::BuiltIn {
								actions.push(CardAction::Passthrough);
							}
							self.transcript.error(
								stencil_i18n::tr!("app_agent.couldn_t_set_up", agent = self.name()),
								None,
								err,
								actions,
							);
						},
					}
					return;
				},
			}
		}
	}

	/// Spawns the agent and sends `initialize`.
	fn spawn(&mut self) {
		let agent = &self.launch.agent;
		let mut spec = match launch::spec(agent, &self.launch.dirs, &self.launch.path) {
			Ok(spec) => spec,
			Err(err) => return self.failed_to_start(err.to_string()),
		};
		spec.args.extend_from_slice(&self.launch.forward.args);
		spec.env.extend_from_slice(&self.launch.forward.env);
		let cwd = self.launch.cwd.clone();
		let mut client = match Client::spawn(spec.command(&cwd), cwd, self.wake()) {
			Ok(client) => client,
			Err(err) => return self.failed_to_start(err.to_string()),
		};
		self.sign_in.methods = Vec::new();
		self.sign_in.auth = Vec::new();
		if !self.launch.host_tools {
			client.set_host_tools(HostTools::Refused);
		}
		// An open log viewer goes on with the new run's traffic.
		self.agent.log_view = self
			.overlays
			.contains(Traffic::KEY)
			.then(|| LogView { after: 0, _watch: client.watch_traffic() });
		self.agent.last_run = None;
		self.agent.quota = super::Quota::default();
		self.agent.client = Some(client);
		self.agent.spec = Some(spec);
		let mut request = params(
			&acp::InitializeRequest::new(ProtocolVersion::V1)
				.client_capabilities(client_caps(self.launch.host_tools))
				.client_info(
					acp::Implementation::new("tern", self.launch.tern_version.clone())
						.title("Tern".to_owned()),
				),
		);
		// Asks for `cursor_update`s ([`ext::Cursor`]). The schema crate has no
		// field for it yet.
		request["clientCapabilities"]["session"]["cursors"] = json!({});
		self.send(Request {
			what:   Pending::Initialize,
			method: acp::AGENT_METHOD_NAMES.initialize,
			params: request,
		});
	}

	/// The `_meta` every session request carries: for Claude, the messages
	/// around its turns ([`ext::claude_turns_meta`]) and its thinking shown
	/// (summarized) unless turned off in Settings; and what the launch forwards
	/// ([`crate::Forward::meta`]).
	pub(super) fn session_meta(&self) -> Option<acp::Meta> {
		let forward = &self.launch.forward.meta;
		if self.launch.agent.id != CLAUDE {
			return (!forward.is_empty()).then(|| forward.clone());
		}
		let mut meta = ext::claude_turns_meta();
		if self.launch.show_thinking
			&& let Some(thinking) = thinking(self.agent.max_thinking_tokens().as_deref())
		{
			meta = merge_meta(Some(meta), thinking_meta(thinking));
		}
		Some(merge_meta(Some(meta), forward.clone()))
	}

	/// The agent couldn't start: an exit card with Restart.
	fn failed_to_start(&mut self, err: String) {
		self.transcript.error(
			stencil_i18n::tr!("app_agent.couldn_t_start", agent = self.name()),
			None,
			err,
			vec![CardAction::Restart],
		);
		self.screen.dirty = true;
	}

	/// Sends a request and remembers what it was for.
	pub(super) fn request(&mut self, method: &'static str, value: &impl Serialize, what: Pending) {
		self.send(Request { what, method, params: params(value) });
	}

	/// Sends `request` (again).
	pub(super) fn send(&mut self, request: Request) {
		let Some(client) = &self.agent.client else {
			return;
		};
		self.requests.issue(client, request);
	}

	/// Respawns the agent, installing its adapter again when that is gone, and
	/// reopens the session it had.
	pub(super) fn restart(&mut self) {
		self.launch.start = self
			.session
			.id
			.take()
			.map_or(Start::New, |id| Start::Resume(id.0.to_string()));
		self.agent.init = None;
		// An installed adapter of another version still restarts: another chat
		// may have updated it since this one started.
		if self.install_target().is_some()
			&& install::installed(&self.launch.agent.id, &self.launch.dirs).is_none()
		{
			return self.install_or_spawn();
		}
		self.spawn();
	}

	/// Leaves: the progress ring, the program status and paste reports off,
	/// TSP closed, then the agent stopped.
	pub(super) fn quit(mut self, mut ui: Ui, exit: Exit) -> Exit {
		ui.raw(osc::IDLE);
		self.status.clear(&mut ui);
		// Clear OSC 7577 only on user-initiated exit, never on
		// SIGHUP/SIGTERM/terminal loss.
		if !self.leave.hung_up
			&& let Some(token) = &self.resume_token
			&& let Some(clear) = osc::resume_clear(token)
		{
			ui.raw(&clear);
		}
		let off = self.draft.paste.stop();
		ui.raw(&off);
		if let Err(err) = ui.tern.close() {
			tracing::warn!(%err, "closing TSP failed");
		}
		self.stop_agent();
		exit
	}

	/// Stops the agent: `session/close` for the open session when supported
	/// (its answer awaited up to [`CLOSE_WAIT`]), then its stdin closes and it
	/// is reaped (killed if it lingers), so it never outlives the chat.
	pub(super) fn stop_agent(&mut self) {
		self.agent.quota = super::Quota::default();
		let Some(mut client) = self.agent.client.take() else {
			return;
		};
		if self.agent.can_close()
			&& let Some(session) = &self.session.id
		{
			let id = client.request(
				acp::AGENT_METHOD_NAMES.session_close,
				&acp::CloseSessionRequest::new(session.clone()),
			);
			let deadline = Instant::now() + CLOSE_WAIT;
			'wait: while Instant::now() < deadline {
				for event in client.poll() {
					match event {
						Event::Answer { id: answered, .. } if answered == id => break 'wait,
						Event::Closed { .. } => break 'wait,
						_ => {},
					}
				}
				thread::sleep(Duration::from_millis(10));
			}
		}
		client.shutdown();
	}
}
