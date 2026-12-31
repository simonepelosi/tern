//! The agent's answers to our requests, its refusals, and withdrawing
//! requests the user gave up on.

use serde_json::Value;
use stencil_acp::{
	ProtocolVersion, RpcError, acp,
	catalog::Source,
	ext::{self, AuthKind, SteerOutcome, legacy},
};

use super::{
	App, Ui,
	requests::{Cancel, ConfigPick, Copied, Pending, Request},
	session::Preset,
	sign_in::{AuthNeed, auth_need, merge_methods},
};
use crate::{
	agy::Selection,
	model::{AsideStatus, CardAction, Tone},
	osc,
	overlay::Feed,
	overlays::{auth, picker},
	picks::Picks,
	sessions::Index,
	transcript::End,
};

/// The name `agentInfo` gives a custom agent configured without one (empty,
/// or just its id): its title, else its name.
pub(super) fn advertised_name(
	agent: &stencil_acp::catalog::Agent,
	info: &acp::Implementation,
) -> Option<String> {
	let unnamed =
		agent.source == Source::Custom && (agent.name.trim().is_empty() || agent.name == agent.id);
	if !unnamed {
		return None;
	}
	info
		.title
		.as_deref()
		.filter(|t| !t.trim().is_empty())
		.or_else(|| Some(info.name.as_str()).filter(|n| !n.trim().is_empty()))
		.map(str::to_owned)
}

impl App {
	/// An answer to one of our requests.
	pub(super) fn answer(&mut self, ui: &mut Ui, request: Request, result: Result<Value, RpcError>) {
		let result = match result {
			Ok(value) => value,
			Err(err) => {
				if let Pending::SetConfig { pick: Some(pick), .. } = &request.what {
					if self.session.id.as_ref() != Some(&pick.session) {
						return;
					}
					self.undo_pick(pick);
				}
				return self.refused(ui, request, err);
			},
		};
		// Gemini, Qwen and OpenCode answer with the legacy `models` state.
		if matches!(
			request.what,
			Pending::New(..) | Pending::Load(_) | Pending::Resume(_) | Pending::Fork(_)
		) && let Some(models) = legacy::Models::from_response(&result)
		{
			self.session.legacy = Some(models);
		}
		// The schema has no quota capability yet, so it is read before parsing.
		if matches!(request.what, Pending::Initialize) {
			self.agent.quota.supported = ext::supports_quota_status(&result);
		}
		match request.what {
			Pending::QuotaStatus => {
				if let Some(status) = ext::QuotaStatus::parse(&result) {
					self.read_quota(&status);
				} else {
					tracing::debug!(%result, "dropped a quota/status answer without pools");
				}
			},
			Pending::Initialize => match serde_json::from_value::<acp::InitializeResponse>(result) {
				Ok(init) if init.protocol_version != ProtocolVersion::V1 => {
					self.transcript.error(
						stencil_i18n::tr!(
							"app_answers.protocol_version",
							agent = self.name(),
							version = init.protocol_version.as_u16()
						),
						None,
						String::new(),
						Vec::new(),
					);
					// The schema says to disconnect from an agent of another
					// version.
					self.stop_agent();
				},
				Ok(init) => {
					if let Some(info) = &init.agent_info {
						self.agent.version.clone_from(&info.version);
						if let Some(name) = advertised_name(&self.launch.agent, info) {
							self.launch.agent.name = name;
						}
					}
					self.sign_in.methods = Vec::new();
					merge_methods(&mut self.sign_in.methods, init.auth_methods.clone());
					self.sign_in.auth = auth::entries(&self.sign_in.methods, self.agent.spec.as_ref());
					if let Some(models) = legacy::Models::from_init_meta(init.meta.as_ref()) {
						self.session.legacy = Some(models);
					}
					self.agent.images = ext::ImageLimits::from_init(&init);
					self.agent.init = Some(init);
					if self.agent.indexes() {
						if self.session.index.is_none() {
							self.session.index =
								Some(Index::open(&self.launch.state_dir, &self.launch.agent.id));
						}
					} else {
						self.session.index = None;
					}
					self.check_news();
					self.open_start();
				},
				Err(err) => self.malformed("initialize", &err),
			},
			Pending::New(keep, renewal, selection) => {
				match serde_json::from_value::<acp::NewSessionResponse>(result) {
					Ok(r) => {
						if self.session.id.is_some() {
							// Only replace the old conversation once the agent accepts
							// the switch. A rejected /new leaves it usable.
							// A cancelled turn's answer may arrive after session/new.
							// It cannot end a turn in the replacement session.
							self.forget(|p| matches!(p, Pending::Prompt(_) | Pending::Steer));
							if self.prompts.turn.take().is_some() {
								ui.raw(osc::IDLE);
							}
							self.prompts.steering = None;
							// The dropped turn's refused steer asks nothing of the new
							// session.
							self.sign_in.owed = false;
							self.sign_in.offer = None;
							self.news.forget();
							self.transcript.start_session(keep);
							ui.raw(&osc::title(self.name()));
						}
						if let Some(renewal) = renewal {
							self.renewed(&r.session_id, renewal);
						}
						if let Some(selection) = selection {
							selection.save(&self.launch.state_dir, &r.session_id);
						}
						// Read afresh: another chat may have picked since.
						let picks = Picks::load(&self.launch.state_dir, &self.launch.agent.id);
						self.session_opened(ui, r.session_id, r.modes, r.config_options, picks);
					},
					Err(err) => self.malformed("session/new", &err),
				}
			},
			Pending::Load(id) => match serde_json::from_value::<acp::LoadSessionResponse>(result) {
				Ok(r) => self.session_opened(ui, id, r.modes, r.config_options, Picks::default()),
				Err(err) => self.reopen_failed(&id, |app| app.malformed(request.method, &err)),
			},
			Pending::Resume(id) => {
				match serde_json::from_value::<acp::ResumeSessionResponse>(result) {
					Ok(r) => {
						self.transcript.forget_rewind_context();
						self.transcript.notice(
							Tone::Info,
							stencil_i18n::tr!(
								"app_answers.resumed_without_showing_earlier_messages",
								agent = self.name()
							),
						);
						self.session_opened(ui, id, r.modes, r.config_options, Picks::default());
					},
					Err(err) => self.reopen_failed(&id, |app| app.malformed(request.method, &err)),
				}
			},
			Pending::Fork(Copied { selection, .. }) => {
				match serde_json::from_value::<acp::ForkSessionResponse>(result) {
					Ok(r) => {
						if let Some(selection) = selection {
							selection.save(&self.launch.state_dir, &r.session_id);
						}
						if self.agent.caps().is_some_and(|c| c.load_session) {
							self.reopen(r.session_id);
						} else {
							self.transcript.forget_rewind_context();
							self.session_opened(
								ui,
								r.session_id,
								r.modes,
								r.config_options,
								Picks::default(),
							);
						}
					},
					Err(err) => self.malformed("session/fork", &err),
				}
			},
			Pending::Newest => match serde_json::from_value::<acp::ListSessionsResponse>(result) {
				Ok(r) => {
					let listed = !r.sessions.is_empty();
					let newest = self
						.without_asides(r.sessions)
						.into_iter()
						.filter(|s| !ext::child_session(s))
						.max_by(|a, b| a.updated_at.cmp(&b.updated_at));
					match (newest, r.next_cursor) {
						(Some(newest), _) => self.reopen(newest.session_id),
						// Only side questions' forks and subagents so far: the
						// chats come later.
						(None, Some(next)) if listed && !next.is_empty() => {
							self.list(Some(next), Pending::Newest);
						},
						(None, _) => self.new_session(),
					}
				},
				Err(err) => {
					self.malformed("session/list", &err);
					self.new_session();
				},
			},
			Pending::Sessions => match serde_json::from_value::<acp::ListSessionsResponse>(result) {
				Ok(r) => {
					let listed = !r.sessions.is_empty();
					let list = self.without_asides(r.sessions);
					match r.next_cursor {
						// A page of side questions' forks alone leaves no row to
						// scroll past, so the picker would never ask for the next.
						Some(next) if listed && list.is_empty() && !next.is_empty() => {
							self.list(Some(next), Pending::Sessions);
						},
						next => self
							.overlays
							.feed(picker::SESSIONS, Feed::Sessions { list, next }),
					}
				},
				Err(err) => self
					.overlays
					.feed(picker::SESSIONS, Feed::Failed(err.to_string())),
			},
			// An agent steered with another prompt answers the one before it
			// `end_turn` at once: the turn ends with the last answer.
			Pending::Prompt(_) if self.prompting() => {},
			Pending::Prompt(_) => {
				self.end_turn(ui, End::Response(result));
			},
			Pending::Authenticate => {
				self.overlays.close(auth::KEY);
				self.signed_in(ui);
			},
			Pending::SetMode(mode) => {
				if let Some(modes) = &mut self.session.modes {
					modes.current_mode_id = mode;
				}
				self.drain_queue(ui);
			},
			// A prompt held for the model goes once its thinking level, sent
			// now, is answered too.
			Pending::SetConfig { effort, pick, picked } => {
				let current = pick
					.as_ref()
					.is_none_or(|p| self.session.id.as_ref() == Some(&p.session));
				let confirmed = if result.as_object().is_some_and(serde_json::Map::is_empty) {
					pick.as_ref().map(|p| p.selection.clone())
				} else if let Ok(r) =
					serde_json::from_value::<acp::SetSessionConfigOptionResponse>(result)
				{
					let confirmed = pick
						.as_ref()
						.and_then(|_| Selection::current(&r.config_options));
					if current {
						let transcript = self.session.kept.as_mut().unwrap_or(&mut self.transcript);
						transcript.session.config = r.config_options;
						self.refresh_config_overlay();
					}
					confirmed
				} else {
					if current && let Some(pick) = &pick {
						self.undo_pick(pick);
					}
					None
				};
				// A late answer may update its own saved choice, never the
				// next chat's level or queue.
				let switched = pick.as_ref().is_none_or(|p| {
					confirmed
						.as_ref()
						.is_some_and(|c| c.model == p.selection.model)
				});
				let agreed = current && switched;
				if agreed && let Some(picked) = picked {
					self.keep_pick(picked);
				}
				let pending = agreed && effort.is_some_and(|effort| self.apply_effort(&effort));
				if !pending && let (Some(pick), Some(selection)) = (pick, confirmed) {
					selection.save(&self.launch.state_dir, &pick.session);
				}
				if current {
					self.drain_queue(ui);
				}
			},
			Pending::Steer => self.steered(ui, SteerOutcome::parse(&result)),
			Pending::Delete(id) => {
				if self.agy() {
					// A late answer cannot recreate a deleted chat's selection.
					self.forget(
						|p| matches!(p, Pending::SetConfig { pick: Some(pick), .. } if pick.session == id),
					);
					Selection::remove(&self.launch.state_dir, &id);
				}
				if let Some(index) = &mut self.session.index
					&& let Err(err) = index.remove(&id.0)
				{
					tracing::warn!(%err, "saving the session index failed");
				}
				self.overlays.feed(picker::SESSIONS, Feed::Deleted(id));
			},
			Pending::Close => {},
			Pending::Aside { note, step } => self.aside_answered(note, step, result),
			Pending::Logout => {
				// Not every agent reports the change (`_auth/status_update`).
				self.drop_quota();
				self.sign_in.account.take_if(|a| a.kind != AuthKind::None);
				self.transcript.notice(
					Tone::Success,
					stencil_i18n::tr!("app_answers.signed_out_of", agent = self.name()),
				);
			},
			Pending::SetLegacyModel { model, effort, picked } => {
				if let Some(models) = &mut self.session.legacy {
					models.current = model;
				}
				if let Some(picked) = picked {
					self.keep_pick(picked);
				}
				if let Some(effort) = effort {
					self.apply_effort(&effort);
				}
				self.drain_queue(ui);
			},
		}
	}

	/// Session `id` opened, a new one on what the user last picked (`picks`,
	/// none for a chat going on). Over ACP, agy opens every one on the same
	/// model, so a chat with no saved choice goes on the one in agy's settings.
	fn session_opened(
		&mut self,
		ui: &mut Ui,
		id: acp::SessionId,
		modes: Option<acp::SessionModeState>,
		config: Option<Vec<acp::SessionConfigOption>>,
		picks: Picks,
	) {
		let home = self.home.as_deref().filter(|_| self.agy());
		let configured = home.and_then(crate::agy::default_model);
		self.adopt(ui, id, modes, config, Preset { picks, configured });
	}

	/// Roll back only the value this request put on screen. An agent
	/// update or a newer pick may already have replaced it.
	fn undo_pick(&mut self, pick: &ConfigPick) {
		use acp::SessionConfigOptionCategory::{Model, ThoughtLevel};
		let transcript = self.session.kept.as_mut().unwrap_or(&mut self.transcript);
		let Some(option) = transcript
			.session
			.config
			.iter_mut()
			.find(|o| o.id == pick.option)
		else {
			return;
		};
		let requested = match option.category {
			Some(Model) => Some(&pick.selection.model),
			Some(ThoughtLevel) => pick.selection.effort.as_ref(),
			_ => None,
		};
		if let acp::SessionConfigKind::Select(select) = &mut option.kind
			&& Some(&select.current_value) == requested
		{
			select.current_value.clone_from(&pick.previous);
		}
	}

	/// An answer that didn't parse.
	fn malformed(&mut self, method: &str, err: &serde_json::Error) {
		self.transcript.error(
			stencil_i18n::tr!(
				"app_answers.answered_in_a_way_tern_doesn_t_understand",
				agent = self.name(),
				method = method
			),
			None,
			err.to_string(),
			Vec::new(),
		);
	}

	/// The agent refused to open a session.
	fn session_error(&mut self, err: RpcError) {
		self.transcript.error(
			stencil_i18n::tr!("app_answers.couldn_t_open_a_session", agent = self.name()),
			Some(err.code.to_string()),
			err.message,
			Vec::new(),
		);
	}

	/// A request failed: `-32000` (and Goose's missing provider) opens the
	/// sign-in sheet; `-32800` means it was cancelled.
	fn refused(&mut self, ui: &mut Ui, request: Request, err: RpcError) {
		if err.code == RpcError::REQUEST_CANCELLED {
			return self.request_cancelled(ui, request);
		}
		let need = auth_need(&err);
		let auth = need != AuthNeed::None;
		match request.what {
			// Another prompt carries the turn on: a steer that failed (or the
			// prompt it was steered into) leaves it running. Refused for want
			// of a sign-in, it asks for one once the turn settles.
			Pending::Prompt(_) if self.prompting() => {
				if auth {
					self.owe_sign_in(err.clone());
				}
				self.transcript.notice(Tone::Error, err.message);
			},
			// The turn's own prompt, refused before the agent answered: taken
			// back, to go again once signed in.
			Pending::Prompt(Some(text)) if auth => {
				self.transcript.retract();
				self.prompts.turn = None;
				self.status.settled = Some((osc::State::Idle, None));
				ui.raw(osc::IDLE);
				self.sign_in.resend = Some(text);
				self.open_auth_for(&err, need);
			},
			// The last prompt out failed: the turn ends. A steer refused for
			// want of a sign-in keeps what the turn's own prompt did, and asks
			// for one.
			Pending::Prompt(_) => {
				if auth {
					self.owe_sign_in(err.clone());
				}
				self.end_turn(ui, End::Failed { code: err.code, message: err.message });
			},
			Pending::New(..) | Pending::Load(_) | Pending::Resume(_) | Pending::Fork(_) if auth => {
				self.sign_in.retry = Some(request);
				self.open_auth_for(&err, need);
			},
			Pending::Load(id) | Pending::Resume(id) => {
				if self.retry_reopen_in_session_folder(&id, &err) {
					return;
				}
				if let Some(home) = ext::session_folder(&err) {
					self.renew_away(&id, home.to_owned());
				} else {
					self.reopen_failed(&id, |app| app.session_error(err));
				}
			},
			// Antigravity won't fork a session that has run subagents, for one.
			// The rewind goes on without the agent's own cut.
			Pending::Fork(Copied { selection, keep: Some(keep) }) => {
				tracing::debug!(code = err.code, message = %err.message, "a cut was refused");
				self.new_session_from(keep, selection);
			},
			Pending::New(..) | Pending::Fork(_) => {
				self.session_error(err);
				if self.session.id.is_none() && matches!(request.what, Pending::Fork(_)) {
					self.new_session();
				}
			},
			Pending::Authenticate => self.overlays.feed(auth::KEY, Feed::Failed(err.message)),
			Pending::Sessions => self
				.overlays
				.feed(picker::SESSIONS, Feed::Failed(err.message)),
			Pending::Newest => self.new_session(),
			Pending::Initialize => {
				self.transcript.error(
					stencil_i18n::tr!("app_answers.didn_t_initialize", agent = self.name()),
					Some(err.code.to_string()),
					err.message,
					vec![CardAction::Restart],
				);
			},
			Pending::SetMode(_) | Pending::SetConfig { .. } | Pending::SetLegacyModel { .. } => {
				self.transcript.notice(Tone::Error, err.message);
				self.drain_queue(ui);
			},
			Pending::Steer => {
				tracing::debug!(code = err.code, message = %err.message, "a steer was refused");
				self.steered(ui, None);
			},
			Pending::Delete(_) => self
				.overlays
				.feed(picker::SESSIONS, Feed::Failed(err.message)),
			Pending::Close => {
				tracing::debug!(code = err.code, message = %err.message, "session/close failed");
			},
			Pending::QuotaStatus => {
				tracing::debug!(code = err.code, message = %err.message, "quota/status failed");
			},
			Pending::Aside { note, step } => self.aside_refused(note, step, err),
			Pending::Logout => {
				self.transcript.notice(
					Tone::Error,
					stencil_i18n::tr!(
						"app_answers.couldn_t_sign_out_of",
						agent = self.name(),
						error = err.message.as_str()
					),
				);
			},
		}
	}

	/// Our request was answered `-32800` (usually because we withdrew it):
	/// it ends quietly, and what waited on it moves on.
	fn request_cancelled(&mut self, ui: &mut Ui, request: Request) {
		tracing::debug!(method = request.method, "a request was cancelled");
		match request.what {
			Pending::Prompt(_) if !self.prompting() => self.end_turn(ui, End::Interrupted),
			Pending::Load(id) | Pending::Resume(id) => self.reopen_failed(&id, |_| {}),
			Pending::New(..) | Pending::Fork(_) if self.session.id.is_none() => {
				self.transcript.notice(
					Tone::Info,
					stencil_i18n::tr!("app_answers.stopped_opening_the_session_new_starts_one")
						.into_owned(),
				);
			},
			Pending::Newest => self.new_session(),
			Pending::Aside { note, .. } => self.end_aside(note, AsideStatus::Stopped),
			Pending::Sessions => self.overlays.feed(
				picker::SESSIONS,
				Feed::Failed(stencil_i18n::tr!("app_answers.cancelled").into_owned()),
			),
			Pending::Steer => self.steered(ui, None),
			Pending::SetMode(_) | Pending::SetConfig { .. } | Pending::SetLegacyModel { .. } => {
				self.drain_queue(ui);
			},
			// The sign-in sheet's spinner stops; it stays for another try.
			Pending::Authenticate => self.overlays.feed(
				auth::KEY,
				Feed::Failed(stencil_i18n::tr!("app_answers.the_sign_in_was_cancelled").into_owned()),
			),
			_ => {},
		}
	}

	/// Withdraw superseded requests and their sheets, ignoring late replies.
	pub(super) fn forget(&mut self, picks: impl Fn(&Pending) -> bool) {
		let ids = self.requests.forget(self.agent.client.as_ref(), picks);
		if !ids.is_empty() {
			self.cancel_scoped(&Cancel { session: None, requests: &ids });
		}
	}

	/// Withdraws our requests in flight that `abandoned` picks
	/// (`$/cancel_request`), closing the agent requests scoped to them.
	pub(super) fn abandon(&mut self, abandoned: impl Fn(&Pending) -> bool) {
		let Some(client) = &self.agent.client else {
			return;
		};
		let ids = self.requests.withdraw(client, abandoned);
		if ids.is_empty() {
			return;
		}
		self.cancel_scoped(&Cancel { session: None, requests: &ids });
	}
}
