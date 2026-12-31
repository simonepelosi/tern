//! The chat's slash commands and the pickers, viewers and cycles they
//! open.

use std::{fs, io, path::Path};

use jiff::Timestamp;
use serde_json::{Value, json};
use stencil_acp::{acp, traffic};
use tern_sdk::wire;

use super::{App, CLAUDE, LogView, Ui, session::By};
use crate::{
	Exit,
	config::{choices, select_of},
	model::Tone,
	osc,
	overlay::{self, Feed},
	overlays::{
		auth::SignOut,
		completion::Command,
		help::Help,
		picker::{self, Level, Picker},
		roster::Roster,
		traffic::Traffic,
	},
	view,
};

/// The chat's own slash commands: `(name, description, icon)`.
const COMMANDS: &[(&str, &str, &str)] = &[
	("agent", "commands.agent", "agent"),
	("model", "commands.model", "model"),
	("mode", "commands.mode", "swap"),
	("config", "commands.config", "settings"),
	("sessions", "commands.sessions", "history"),
	("resume", "commands.sessions", "history"),
	("new", "commands.new", "plus"),
	("clear", "commands.new", "plus"),
	("fork", "commands.fork", "branch"),
	("btw", "commands.btw", "message"),
	("rewind", "commands.rewind", "revert"),
	("agents", "commands.agents", "users"),
	("copy", "commands.copy", "copy"),
	("log", "commands.log", "list"),
	("changelog", "commands.changelog", "news"),
	("logout", "commands.logout", "signOut"),
	("help", "commands.help", "help"),
	("quit", "commands.quit", "power"),
	("exit", "commands.quit", "power"),
];

/// The exported log's file name: `<agent>-<UTC yyyymmdd-hhmmss>.jsonl`.
pub(super) fn log_name(agent: &str, now: Timestamp) -> String {
	format!("{agent}-{}.jsonl", now.strftime("%Y%m%d-%H%M%S"))
}

/// The exported log: one `{at, dir, method?, id?, error, bytes, json}` line
/// per message (`json` as sent when it parses, else the cut text), then
/// `{stderr, initialize}` with the agent's stderr tail and what
/// `initialize` said.
pub(super) fn log_text(
	messages: &[traffic::Message],
	stderr: &[String],
	init: Option<&acp::InitializeResponse>,
) -> String {
	let mut text = String::new();
	for message in messages {
		let json = serde_json::from_str::<Value>(&message.json)
			.unwrap_or_else(|_| Value::String(message.json.clone()));
		let line = json!({
			"at": message.at.to_string(),
			"dir": message.direction.as_str(),
			"method": message.method,
			"id": message.id,
			"error": message.error,
			"bytes": message.bytes,
			"json": json,
		});
		text.push_str(&line.to_string());
		text.push('\n');
	}
	let initialize = init.map_or(Value::Null, |init| {
		json!({
			"protocolVersion": init.protocol_version,
			"agentInfo": init.agent_info,
			"agentCapabilities": init.agent_capabilities,
			"authMethods": init.auth_methods.iter().map(acp::AuthMethod::id).collect::<Vec<_>>(),
		})
	});
	text.push_str(&json!({"stderr": stderr, "initialize": initialize}).to_string());
	text.push('\n');
	text
}

/// Writes `text` to `path`, creating its directory.
fn write_log(path: &Path, text: &str) -> io::Result<()> {
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	fs::write(path, text)
}

impl App {
	/// Opens the prompt selector when this session has a rewindable prompt.
	pub(super) fn open_rewind(&mut self) {
		if let Some(picker) = Picker::rewind(&self.transcript) {
			self.overlays.open(picker);
		}
	}

	/// A local slash command; false when `name` isn't one (it goes to the
	/// agent as prompt text).
	pub(super) fn local(&mut self, ui: &mut Ui, name: &str, arg: &str) -> bool {
		match name {
			"agent" => self.overlays.open(Picker::agents(&self.launch)),
			"model" if arg.is_empty() => self.open_model(),
			"model" => {
				self.apply_model(arg, None, By::User);
			},
			"mode" if arg.is_empty() => self.open_mode(),
			"mode" => self.apply_mode(arg),
			"config" => {
				if self.transcript.session.config.is_empty() {
					self.transcript.notice(
						Tone::Info,
						stencil_i18n::tr!("app_commands.has_no_settings_to_change", agent = self.name()),
					);
				} else {
					let config = &self.transcript.session.config;
					self
						.overlays
						.open(Picker::config(config, self.thinking_slider().as_ref()));
				}
			},
			"resume" if !arg.is_empty() || !self.resume_alias() => return false,
			"sessions" | "resume" if self.agent.can_list() || self.session.index.is_some() => {
				let current = self.session.id.as_ref().map(|s| s.0.to_string());
				let picker = Picker::sessions(current.as_deref())
					.scoped(overlay::Scope::Here)
					.in_folder(&self.launch.cwd);
				let picker = self.deletable(picker);
				self.overlays.open(picker);
				self.session.scope = overlay::Scope::Here;
				self.fetch_sessions(None);
			},
			"new" | "clear" if name == "new" || arg.is_empty() && !self.advertises("clear") => {
				if self.prompts.turn.is_some() {
					self.cancel_turn(ui);
				}
				self.new_session();
			},
			"sessions" => {
				self.transcript.notice(
					Tone::Info,
					stencil_i18n::tr!("app_commands.can_t_list_sessions", agent = self.name()),
				);
			},
			"fork" => self.fork(),
			"btw" if self.antigravity() => self.ask_aside(arg),
			"rewind" => self.open_rewind(),
			"log" => {
				let (messages, log_view) = match (&self.agent.client, &self.agent.last_run) {
					(Some(client), _) => {
						let (messages, after) = client.traffic_since(0);
						(messages, Some(LogView { after, _watch: client.watch_traffic() }))
					},
					(None, Some(last)) => (last.traffic.clone(), None),
					(None, None) => (Vec::new(), None),
				};
				self.agent.log_view = log_view;
				let sheet = Traffic::new(self.name(), messages);
				self.overlays.open(sheet);
			},
			"copy" => match self.transcript.last_assistant_text() {
				Some(text) => {
					let bytes = osc::copy(&text);
					ui.raw(&bytes);
					self.transcript.notice(
						Tone::Success,
						stencil_i18n::tr!("app_commands.copied_the_last_answer").into_owned(),
					);
				},
				None => {
					self.transcript.notice(
						Tone::Info,
						stencil_i18n::tr!("app_commands.nothing_to_copy_yet").into_owned(),
					);
				},
			},
			"agents" => self.open_roster(),
			"changelog" if self.has_news() => self.ask_news(),
			"logout" if self.agent.can_logout() => {
				let note = (self.launch.agent.id == CLAUDE).then(|| {
					stencil_i18n::tr!("app_commands.this_also_signs_you_out_of_the_claude_command_line")
						.into_owned()
				});
				let sheet = SignOut::new(self.name(), note);
				self.overlays.open(sheet);
			},
			"logout" => {
				self.transcript.notice(
					Tone::Info,
					stencil_i18n::tr!("app_commands.can_t_sign_out", agent = self.name()),
				);
			},
			"help" => {
				let theirs = self.agent_commands();
				self
					.overlays
					.open(Help::new(self.local_commands(), self.name(), theirs));
			},
			"quit" | "exit" => self.leave.exit = Some(Exit::Quit(0)),
			_ => return false,
		}
		true
	}

	/// The local commands this agent supports.
	fn local_commands(&self) -> Vec<Command> {
		let list = self.agent.can_list() || self.session.index.is_some();
		let fork = self.agent.can_fork() && self.launch.fork.is_some();
		let logout = self.agent.can_logout();
		let news = self.has_news();
		let btw = self.antigravity() && self.agent.can_fork();
		COMMANDS
			.iter()
			.filter(|(name, ..)| match *name {
				"sessions" => list,
				"resume" => list && self.resume_alias(),
				"fork" => fork,
				"btw" => btw,
				"logout" => logout,
				"changelog" => news,
				"clear" => !self.advertises("clear"),
				_ => true,
			})
			.map(|(name, about, icon)| Command {
				name: (*name).to_owned(),
				about: stencil_i18n::tr!(about).into_owned(),
				icon,
			})
			.collect()
	}

	/// Whether the agent advertises `name`.
	fn advertises(&self, name: &str) -> bool {
		self
			.transcript
			.session
			.commands
			.iter()
			.any(|c| c.name == name)
	}

	/// Claude Code rejects a bare `/resume`. Offer the picker only for
	/// that adapter and only while it has no command of its own.
	fn resume_alias(&self) -> bool {
		self.launch.agent.id == CLAUDE && !self.advertises("resume")
	}

	/// Whether `/changelog` is the chat's: the agent publishes release notes
	/// and has no command of that name itself.
	fn has_news(&self) -> bool {
		self.launch.agent.news().is_some() && !self.advertises("changelog")
	}

	/// The agent's commands a typed `/name` reaches: those named like one of
	/// the chat's own run the chat's, except `/changelog`, an agent's own
	/// `/clear` or `/resume` ([`App::has_news`], [`App::advertises`]) and, but
	/// for Antigravity, `/btw`.
	fn agent_commands(&self) -> Vec<Command> {
		self
			.transcript
			.session
			.commands
			.iter()
			.filter(|c| match c.name.as_str() {
				"changelog" | "clear" | "resume" => true,
				"btw" => !self.antigravity(),
				theirs => !COMMANDS.iter().any(|(name, ..)| *name == theirs),
			})
			.map(|c| Command { name: c.name.clone(), about: c.description.clone(), icon: "action" })
			.collect()
	}

	/// Local and agent commands, for completion.
	pub(super) fn all_commands(&self) -> Vec<Command> {
		let mut commands = self.local_commands();
		commands.extend(self.agent_commands());
		commands
	}

	/// Feeds the open log viewer the messages recorded since it was last
	/// fed; lets go of the traffic once it is closed.
	pub(super) fn refresh_log(&mut self) {
		let (Some(view), Some(client)) = (&mut self.agent.log_view, &self.agent.client) else {
			return;
		};
		if !self.overlays.contains(Traffic::KEY) {
			self.agent.log_view = None;
			return;
		}
		let (new, last) = client.traffic_since(view.after);
		view.after = last;
		if !new.is_empty() {
			self.overlays.feed(Traffic::KEY, Feed::TrafficAppend(new));
			// Host-served requests wake the loop without an event.
			self.screen.dirty = true;
		}
	}

	/// Writes the traffic, the agent's stderr tail and what `initialize`
	/// said to `<state dir>/logs/<agent>-<UTC time>.jsonl`, then says where.
	pub(super) fn export_log(&mut self) {
		let (messages, stderr) = match (&self.agent.client, &self.agent.last_run) {
			(Some(client), _) => (client.traffic_since(0).0, client.stderr_tail()),
			(None, Some(last)) => (last.traffic.clone(), last.stderr.clone()),
			(None, None) => (Vec::new(), Vec::new()),
		};
		let text = log_text(&messages, &stderr, self.agent.init.as_ref());
		let path = self
			.launch
			.state_dir
			.join("logs")
			.join(log_name(&self.launch.agent.id, Timestamp::now()));
		match write_log(&path, &text) {
			Ok(()) => {
				let text = stencil_i18n::tr!(
					"app_commands.saved_the_log_to",
					path = path.display().to_string()
				);
				match stencil_os::path::file_url(&path) {
					Some(url) => self.transcript.notice_link(Tone::Success, text, url),
					None => self.transcript.notice(Tone::Success, text),
				};
			},
			Err(err) => {
				tracing::warn!(%err, path = %path.display(), "exporting the ACP log failed");
				self.transcript.notice(
					Tone::Error,
					stencil_i18n::tr!(
						"app_commands.couldn_t_save_the_log_to",
						path = path.display().to_string(),
						error = err.to_string()
					),
				);
			},
		}
	}

	/// The subagent roster.
	pub(super) fn open_roster(&mut self) {
		let roster = Roster::new(self.transcript.subagents());
		self.overlays.open(roster);
	}

	/// Opens a child transcript without replacing the parent session.
	pub(super) fn view_child(&mut self, id: &str) {
		if let Some(child) = self.transcript.observed().find(|a| a.tool.id == id) {
			self.screen.child = Some((id.to_owned(), view::Main::child(child)));
			self.draft.escaped = None;
		}
	}

	/// Return to the launch itself, including all enclosing task cards.
	pub(super) fn reveal(&mut self, ui: &mut Ui, id: &str) {
		self.screen.child = None;
		for key in self.transcript.reveal_folds(id) {
			self.transcript.toggle(&key, false);
		}
		// The card shows unfolded before it is scrolled to.
		self.render(ui);
		let Some(node) = view::transcript::tool_node(&self.transcript, id) else {
			return;
		};
		if let Err(err) = ui.tern.reveal(ui.sf, &node, wire::RevealAt::Start) {
			tracing::warn!(%err, "revealing a subagent failed");
		}
	}

	/// The model switcher's thinking slider: the thought level option's
	/// values, or with Antigravity each model's own levels.
	fn thinking_slider(&self) -> Option<Level> {
		let config = &self.transcript.session.config;
		let effort = select_of(config, &acp::SessionConfigOptionCategory::ThoughtLevel)
			.map(|(option, _)| option);
		if self.agy()
			&& let Some((_, models)) = select_of(config, &acp::SessionConfigOptionCategory::Model)
			&& let Some(legacy) = &self.session.legacy
		{
			return Level::antigravity(effort, models, legacy);
		}
		effort.and_then(Level::of)
	}

	/// Feeds updated config options to an open `/config` picker so its rows
	/// and sub-pickers stay current.
	pub(super) fn refresh_config_overlay(&mut self) {
		if !self.overlays.contains(picker::CONFIG) {
			return;
		}
		let options = self.transcript.session.config.clone();
		let level = self.thinking_slider();
		self
			.overlays
			.feed(picker::CONFIG, Feed::Config { options, level });
	}

	/// The model switcher over the `category: model` option's values, else
	/// the legacy `models` state's, with its thinking slider.
	pub(super) fn open_model(&mut self) {
		let config = &self.transcript.session.config;
		let level = self.thinking_slider();
		let picker = match select_of(config, &acp::SessionConfigOptionCategory::Model) {
			Some((option, _)) => Picker::models(option, level),
			None => self
				.session
				.legacy
				.as_ref()
				.map(|models| Picker::legacy_models(models, level)),
		};
		match picker {
			Some(picker) => self.overlays.open(picker),
			None => {
				self.transcript.notice(
					Tone::Info,
					stencil_i18n::tr!("app_commands.offers_no_model_choice", agent = self.name()),
				);
			},
		}
	}

	/// The mode picker: the session modes, else the mode option's values.
	pub(super) fn open_mode(&mut self) {
		if let Some(modes) = self
			.session
			.modes
			.as_ref()
			.filter(|m| m.available_modes.len() > 1)
		{
			let mut modes = modes.clone();
			if let Some(current) = &self.transcript.session.mode {
				modes.current_mode_id = acp::SessionModeId::new(current.as_str());
			}
			return self.overlays.open(Picker::modes(&modes));
		}
		match select_of(&self.transcript.session.config, &acp::SessionConfigOptionCategory::Mode)
			.and_then(|(option, _)| Picker::values(option))
		{
			Some(picker) => self.overlays.open(picker),
			None => {
				self.transcript.notice(
					Tone::Info,
					stencil_i18n::tr!("app_commands.has_no_modes", agent = self.name()),
				);
			},
		}
	}

	/// Alt+M: the next session mode, else the mode option's next value.
	pub(super) fn cycle_mode(&mut self) {
		if let Some(modes) = self
			.session
			.modes
			.as_ref()
			.filter(|m| m.available_modes.len() > 1)
		{
			let id = next_mode(modes, self.transcript.session.mode.as_deref());
			return self.set_mode(id);
		}
		self.cycle_option(&acp::SessionConfigOptionCategory::Mode);
	}

	/// Shift+Tab, Alt+T, or the thought level chip: its option's next value.
	pub(super) fn cycle_effort(&mut self) {
		self.cycle_option(&acp::SessionConfigOptionCategory::ThoughtLevel);
	}

	/// Steps the select option of `category` to its next value.
	fn cycle_option(&mut self, category: &acp::SessionConfigOptionCategory) {
		if let Some((id, value)) = next_value(&self.transcript.session.config, category) {
			self.set_config(id, acp::SessionConfigOptionValue::value_id(value), By::User);
		}
	}
}

/// The mode after `current` among `modes` (non-empty), wrapping; the first
/// when `current` isn't one of them.
pub(super) fn next_mode(
	modes: &acp::SessionModeState,
	current: Option<&str>,
) -> acp::SessionModeId {
	let list = &modes.available_modes;
	let at = list.iter().position(|m| Some(&*m.id.0) == current);
	let next = at.map_or_default(|i| (i + 1) % list.len());
	list[next].id.clone()
}

/// The select option of `category` in `config` and its value after the
/// current one, wrapping; `None` without one.
pub(super) fn next_value(
	config: &[acp::SessionConfigOption],
	category: &acp::SessionConfigOptionCategory,
) -> Option<(acp::SessionConfigId, acp::SessionConfigValueId)> {
	let (option, select) = select_of(config, category)?;
	let values = choices(select);
	let at = values
		.iter()
		.position(|v| v.value == select.current_value)?;
	let next = values.get((at + 1) % values.len())?;
	Some((option.id.clone(), next.value.clone()))
}
