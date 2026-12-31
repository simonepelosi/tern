//! Agent blocks at conversation level, shared by Carly and window plugins.

use std::{
	path::Path,
	rc::Rc,
	time::{Duration, Instant},
};

use mlua::{AnyUserData, ObjectLike, Table, UserData, UserDataFields, UserDataMethods, Value};
use serde_json::{Value as Json, json};
use stencil_term::{
	status::State,
	surface::{
		Document, Kind, Node,
		part::{self, Chat},
	},
};
use tern_plugins::api::json as wire;

use super::{Caller, Shared, app_id, borrow, lua_id, resolve_spec};
use crate::{
	plugins::ops::agents::{
		self as ops, AgentScope, agents, chat, content, exited, pane_info, text,
	},
	session::Pane,
	view::Tern,
};

/// A scoped conversation-level agent API.
pub(super) struct AgentsCx<'a> {
	/// The scoped window.
	pub(super) app:    Shared<'a>,
	/// Who prompts: Carly's prompts mark the agent's turn
	/// ([`Pane::carly_turn`]).
	pub(super) caller: Rc<Caller>,
}

/// An agent block `cx.agents:get` found. It holds only the pane, so it
/// outlives the `cx` it came from: each method acts in the window of the
/// call it runs in.
struct Agent {
	/// The agent's pane.
	pane: u64,
}

impl UserData for Agent {
	fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
		fields.add_field_method_get("pane", |_, agent| Ok(lua_id(agent.pane)));
	}

	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("tocarly", |lua, agent, (event, message): (String, String)| {
			let agents: AnyUserData = super::current(lua)?.get("agents")?;
			agents.call_method::<u32>("_tocarly", (lua_id(agent.pane), event, message))
		});
	}
}

/// The message role a chat part takes in a transcript: a prompt is the
/// user's, a reply the assistant's.
const fn speaker(part: Option<Chat>) -> Option<&'static str> {
	match part {
		Some(Chat::Prompt) => Some("user"),
		Some(Chat::Reply) => Some("assistant"),
		_ => None,
	}
}

fn messages(doc: &Document, node: &Node, out: &mut Vec<Json>, skip: &mut usize) {
	if let Some(role) = speaker(part::chat(node)) {
		if *skip > 0 {
			*skip -= 1;
		} else {
			out.push(json!({ "role": role,
				"text": content(doc, node), "tools": [] }));
		}
		fn tools(doc: &Document, node: &Node, out: &mut Vec<Json>, skip: &mut usize) {
			if node.kind() == Kind::Tool {
				messages(doc, node, out, skip);
			} else {
				for child in doc.children(node) {
					tools(doc, child, out, skip);
				}
			}
		}
		for child in doc.children(node) {
			tools(doc, child, out, skip);
		}
		return;
	}
	if node.kind() == Kind::Tool {
		if let Some(message) = out
			.last_mut()
			.filter(|message| message["role"] == "assistant")
		{
			let mut tool = Json::Object(node.props().clone());
			let mut body = String::new();
			for child in doc.children(node) {
				text(doc, child, &mut body);
			}
			tool["text"] = body.trim_end().into();
			message["tools"]
				.as_array_mut()
				.expect("message tools array")
				.push(tool);
		}
		return;
	}
	for child in doc.children(node) {
		messages(doc, child, out, skip);
	}
}

fn transcript(pane: &Pane, last: usize) -> Vec<Json> {
	let Some(surface) = chat(pane) else {
		return Vec::new();
	};
	let doc = surface.doc();
	let mut out = Vec::new();
	fn count(doc: &Document, node: &Node) -> usize {
		if speaker(part::chat(node)).is_some() {
			1
		} else if node.kind() == Kind::Tool {
			0
		} else {
			doc.children(node).map(|child| count(doc, child)).sum()
		}
	}
	if last != 0
		&& let Some(main) = doc.get("main")
	{
		let mut skip = count(doc, main).saturating_sub(last);
		messages(doc, main, &mut out, &mut skip);
	}
	out
}

fn last_reply(pane: &Pane) -> Option<&Node> {
	chat(pane)?.doc().chat_last_reply()
}

fn last_message(pane: &Pane) -> Option<String> {
	reply_message(pane, last_reply(pane)?)
}

/// Extracts the text of a reply already found in the agent's chat.
fn reply_message(pane: &Pane, reply: &Node) -> Option<String> {
	let value = content(chat(pane)?.doc(), reply);
	(!value.is_empty()).then_some(value)
}

/// Whether a prompt still needs to reach the agent or be acknowledged.
fn submitting(pane: &Pane) -> bool {
	pane.agent.pending || pane.agent.prompt.is_some()
}

/// Facts needed to tell whether an idle reply answered a queued prompt.
/// The control reply borrows the node id for serialization; the CLI owns it.
#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct WaitFacts<Reply> {
	/// A prompt was queued or awaiting submission when sampled.
	pending:       bool,
	/// This agent answers prompts in a chat surface.
	expects_reply: bool,
	/// The last assistant message's node id.
	reply:         Option<Reply>,
}

impl<Reply: AsRef<str>> WaitFacts<Reply> {
	/// The last reply while the initial prompt was pending; the inner
	/// `None` means the conversation had not received any reply yet.
	pub(crate) fn baseline(&self) -> Option<Option<String>> {
		self
			.pending
			.then(|| self.reply.as_ref().map(|id| id.as_ref().to_owned()))
	}

	/// Whether an idle observation can finish this wait.
	pub(crate) fn accepts_idle(&self, baseline: &Option<Option<String>>, has_message: bool) -> bool {
		!self.expects_reply
			|| baseline.as_ref().is_none_or(|previous| {
				let reply: Option<&str> = self.reply.as_ref().map(AsRef::as_ref);
				reply != previous.as_deref() && has_message
			})
	}
}

/// The wait facts of `pane` and its already located last reply.
fn wait_facts<'a>(pane: &Pane, reply: Option<&'a Node>) -> WaitFacts<&'a str> {
	WaitFacts {
		pending:       submitting(pane),
		expects_reply: chat(pane).is_some()
			|| pane.agent.command.as_deref().is_some_and(|command| {
				crate::program::Program::of_line(command) == crate::program::Program::Omp
			}),
		reply:         reply.map(Node::id),
	}
}

/// Agent `pane`'s state as `cx.agents:list()` and the `agent_state` event
/// name it: `working`, `waiting_input`, `idle` or `exited`.
pub fn state(pane: &Pane) -> &'static str {
	if exited(pane) {
		return "exited";
	}
	if pane.agent.error.is_some() || pane.state() == Some(State::Blocked) {
		return "waiting_input";
	}
	let chat = chat(pane);
	if chat.is_some_and(|surface| surface.doc().has_blocking_overlay()) {
		return "waiting_input";
	}
	if submitting(pane)
		|| pane.working()
		|| (!pane.commands.reports
			&& chat.is_none()
			&& pane.agent.command.as_deref().is_some_and(|command| {
				crate::program::Program::of_line(command) != crate::program::Program::Omp
			})
			&& pane.busy())
	{
		"working"
	} else {
		"idle"
	}
}

/// The model agent `pane`'s chat shows (its composer's or status bar's
/// model chip), as it reads there.
pub fn model(pane: &Pane) -> Option<String> {
	let doc = chat(pane)?.doc();
	doc.chat_model().map(|node| content(doc, node))
}

/// How many messages a transcript holds unless asked otherwise.
const TRANSCRIPT_LAST: usize = 50;
/// The most messages a transcript holds.
const TRANSCRIPT_MAX: usize = 1000;

/// Agent `pane`'s row as `cx.agents:list()` and the `agents` world commands
/// answer it: its pane record, with what its conversation shows.
pub fn row(app: &Tern, pane: &Pane) -> Json {
	row_with_message(app, pane, last_message(pane))
}

/// The agent row using a last message the caller already extracted.
fn row_with_message(app: &Tern, pane: &Pane, message: Option<String>) -> Json {
	let mut value = pane_info(app, pane);
	value["pane"] = lua_id(pane.id).into();
	if let Some(id) = value["tab"].as_u64() {
		value["tab"] = lua_id(id).into();
	}
	if let Some(id) = value["session"].as_u64() {
		value["session"] = lua_id(id).into();
	}
	value["command"] = json!(pane.agent.command);
	value["model"] = model(pane).into();
	value["state"] = state(pane).into();
	value["delivery_error"] = json!(pane.agent.error);
	value["last_message"] = message.into();
	value["omp_session_file"] = json!(pane.omp_session());
	value["acp_session"] = json!(pane.acp_session());
	value
}

/// The control answer to `agents get`: the row and the observation a wait
/// needs to avoid taking an old reply for a queued prompt's answer.
pub(crate) fn wait_row(app: &Tern, pane: &Pane) -> Json {
	let reply = last_reply(pane);
	let message = reply.and_then(|reply| reply_message(pane, reply));
	json!({ "agent": row_with_message(app, pane, message), "wait": wait_facts(pane, reply) })
}

/// The [`row`] of every agent in the window, whatever its session.
pub fn rows(app: &Tern) -> Vec<Json> {
	agents(&app.session, AgentScope { all_sessions: true })
		.map(|pane| row(app, pane))
		.collect()
}

/// The agent pane `spec` names: a pane id as `tern ls` shows it,
/// `@focused`, a title or a program name.
///
/// # Errors
/// When `spec` names no pane, or one that runs no agent.
pub fn named<'a>(app: &'a Tern, spec: &str) -> Result<&'a Pane, String> {
	let id = resolve_spec(&app.session, spec)
		.ok_or_else(|| stencil_i18n::tr!("cli.plugins_cx_agents.agent_not_found").into_owned())?;
	app.session
		.pane(id)
		.filter(|pane| pane.is_agent())
		.ok_or_else(|| stencil_i18n::tr!("cli.plugins_cx_agents.pane_runs_no_agent").into_owned())
}

/// The last `last` messages of agent `pane`'s conversation
/// ([`TRANSCRIPT_LAST`] unless given, at most [`TRANSCRIPT_MAX`]), as
/// `cx.agents:transcript` answers them.
pub fn recent(pane: &Pane, last: Option<usize>) -> Vec<Json> {
	transcript(pane, last.unwrap_or(TRANSCRIPT_LAST).min(TRANSCRIPT_MAX))
}

fn resolve_id(app: &Tern, spec: Value) -> mlua::Result<Option<u64>> {
	Ok(match spec {
		Value::Integer(id) if id >= 0 => Some(app_id(id)),
		Value::Number(id)
			if id.is_finite() && id >= 0.0 && id.fract() == 0.0 && id <= (1u64 << 53) as f64 =>
		{
			Some(app_id(id as i64))
		},
		Value::String(spec) => resolve_spec(&app.session, &spec.to_str()?),
		Value::UserData(agent) if agent.is::<Agent>() => Some(agent.borrow::<Agent>()?.pane),
		_ => {
			return Err(mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_agents.agent_must_be_a_pane_id_resolve").into_owned(),
			));
		},
	})
}

fn not_agent() -> mlua::Error {
	mlua::Error::runtime(stencil_i18n::tr!("cli.plugins_cx_agents.pane_runs_no_agent").into_owned())
}

fn resolve(app: &Tern, spec: Value) -> mlua::Result<u64> {
	let id = resolve_id(app, spec)?.ok_or_else(|| {
		mlua::Error::runtime(stencil_i18n::tr!("cli.plugins_cx_agents.agent_not_found").into_owned())
	})?;
	if app.session.pane(id).is_none_or(|pane| !pane.is_agent()) {
		return Err(not_agent());
	}
	Ok(id)
}

impl UserData for AgentsCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("list", |lua, cx, ()| {
			let app = borrow(&cx.app)?;
			let list = lua.create_table()?;
			for value in rows(&app) {
				list.push(wire::from_json(lua, &value)?)?;
			}
			Ok(list)
		});
		methods.add_method("get", |lua, cx, spec: Value| {
			let app = borrow(&cx.app)?;
			lua.create_userdata(Agent { pane: resolve(&app, spec)? })
		});
		// `Agent::tocarly`: a once-only `agent_finished` watch on the agent
		// whose prompt is `message`.
		methods.add_method("_tocarly", |_, cx, (spec, event, message): (Value, String, String)| {
			if event != "finished" {
				return Err(mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_agents.tocarly_unknown_event_finished",
					event = stencil_i18n::Arg::display(&event),
				)));
			}
			let message = message.trim();
			if message.is_empty() {
				return Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_agents.tocarly_message_must_not_be_blank")
						.into_owned(),
				));
			}
			let mut app = borrow(&cx.app)?;
			let pane = resolve(&app, spec)?;
			let title: String = message
				.lines()
				.next()
				.unwrap_or_default()
				.trim()
				.chars()
				.take(60)
				.collect();
			let spec = json!({
				"title": title, "on": "agent_finished", "pane": lua_id(pane), "prompt": message,
			});
			crate::view::carly::tasks::add(&mut app, spec, cx.caller.by())
				.map(|id| id.0)
				.map_err(mlua::Error::runtime)
		});
		methods.add_method("transcript", |lua, cx, (spec, opts): (Value, Option<Table>)| {
			let last = opts
				.map(|opts| opts.get::<Option<usize>>("last"))
				.transpose()?
				.flatten();
			let app = borrow(&cx.app)?;
			let id = resolve(&app, spec)?;
			wire::from_json(lua, &json!(recent(app.session.pane(id).expect("resolved agent"), last)))
		});
		methods.add_method("ask", |_, cx, (spec, text): (Value, String)| {
			let mut app = borrow(&cx.app)?;
			let id = resolve(&app, spec)?;
			ops::ask(&mut app, id, &text, cx.caller.is_carly()).map_err(mlua::Error::runtime)
		});
		methods.add_method("try_ask", |lua, cx, (spec, text): (Value, Value)| {
			let Value::String(text) = text else {
				return Err(mlua::Error::FromLuaConversionError {
					from:    text.type_name(),
					to:      "string".into(),
					message: None,
				});
			};
			let text = text.to_str()?;
			let mut app = borrow(&cx.app)?;
			let id = resolve_id(&app, spec)?;
			if id
				.and_then(|id| app.session.pane(id))
				.is_some_and(|pane| !pane.is_agent())
			{
				return Err(not_agent());
			}
			let status = ops::try_ask(&mut app, id, &text, cx.caller.is_carly())
				.map_err(mlua::Error::runtime)?;
			let result = lua.create_table_with_capacity(0, 1)?;
			result.set("status", status)?;
			Ok(result)
		});
		methods.add_method("interrupt", |_, cx, spec: Value| {
			let mut app = borrow(&cx.app)?;
			let id = resolve(&app, spec)?;
			ops::interrupt(&mut app, id).map_err(mlua::Error::runtime)
		});
		methods.add_method("stop", |_, cx, spec: Value| {
			let mut app = borrow(&cx.app)?;
			let id = resolve(&app, spec)?;
			app.session.close_pane(id);
			Ok(())
		});
		start_method(methods);
		wait_method(methods);
	}
}

fn start_method<'a, M: UserDataMethods<AgentsCx<'a>>>(methods: &mut M) {
	methods.add_method("start", |_, cx, opts: Table| {
		let prompt: String = opts.get("prompt")?;
		let cwd: String = opts.get("cwd")?;
		let command: Option<String> = opts.get("command")?;
		let how: Option<String> = opts.get("how")?;
		let placement = how
			.as_deref()
			.map(ops::placement)
			.transpose()
			.map_err(mlua::Error::runtime)?;
		let mut app = borrow(&cx.app)?;
		let cwd = crate::plugins::ops::layout::launch_dir(
			app.session.current_host(),
			Some(Path::new(&cwd)),
			Path::new(""),
		);
		let id = ops::start(&mut app, cwd, command, prompt, placement, cx.caller.is_carly())
			.map_err(mlua::Error::runtime)?;
		Ok(lua_id(id))
	});
}

fn wait_method<'a, M: UserDataMethods<AgentsCx<'a>>>(methods: &mut M) {
	methods.add_method("wait", |lua, cx, (spec, opts): (Value, Option<Table>)| {
		let timeout = opts
			.map(|opts| opts.get::<Option<u64>>("timeout"))
			.transpose()?
			.flatten()
			.unwrap_or(30_000);
		let mut app = borrow(&cx.app)?;
		let id = resolve(&app, spec)?;
		wait_idle(lua, &mut app, id, timeout)
	});
}

fn wait_idle(
	lua: &mlua::Lua,
	app: &mut Tern,
	id: u64,
	timeout: u64,
) -> mlua::Result<mlua::AnyUserData> {
	let deadline = Instant::now()
		.checked_add(Duration::from_millis(timeout))
		.ok_or_else(|| {
			mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_agents.timeout_is_too_large").into_owned(),
			)
		})?;
	let baseline = app
		.session
		.pane(id)
		.filter(|pane| submitting(pane))
		.and_then(|pane| wait_facts(pane, last_reply(pane)).baseline());
	crate::plugins::pending::hold(lua, app, "agent_wait", Some(deadline), move |app, _| {
		let Some(pane) = app.session.pane(id) else {
			return Some(Err(stencil_i18n::tr!("cli.plugins_cx_agents.agent_is_gone").into_owned()));
		};
		if let Some(error) = &pane.agent.error {
			return Some(Err(error.clone()));
		}
		match state(pane) {
			"idle" => {
				let reply = last_reply(pane);
				let message = reply.and_then(|reply| reply_message(pane, reply));
				if !wait_facts(pane, reply).accepts_idle(&baseline, message.is_some()) {
					return None;
				}
				Some(Ok(json!(message)))
			},
			"exited" => Some(Err(
				stencil_i18n::tr!("cli.plugins_cx_agents.agent_exited_before_becoming_idle")
					.into_owned(),
			)),
			_ => None,
		}
	})
}

#[cfg(test)]
pub(crate) mod tests {
	use std::path::PathBuf;

	use tern_plugins::{
		clock::Clock,
		vm::{Awaitable, Context, Owner, Profile, Setup, Vm},
	};

	use super::*;
	use crate::{
		plugins::ops::agents::{QueuedPrompt, inspect, poll, submit},
		session::{Session, hosts},
		settings::Settings,
		view::read::Caps,
	};

	#[test]
	fn late_chat_identifies_a_shell_but_not_a_command_terminal() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let lua = mlua::Lua::new();
		let plugin = Caller::Plugin("test".into());
		agent_lua(
			&lua,
			&mut app,
			&plugin,
			"
			shell = assert(cx.layout:new_tab())
			tui = assert(cx.layout:new_tab({command='omp', agent=false}))
			assert(#cx.agents:list() == 0)
		",
		);
		for name in ["shell", "tui"] {
			let id = lua.globals().get::<u64>(name).unwrap();
			fixture(&mut app.session, id);
		}
		agent_lua(
			&lua,
			&mut app,
			&plugin,
			"
			local agents = cx.agents:list()
			assert(#agents == 1 and agents[1].pane == shell)
			assert(cx.session:pane(shell).kind == 'agent')
			assert(cx.session:pane(tui).kind == 'terminal')
			assert(not pcall(function() cx.agents:ask(tui, 'hello') end))
		",
		);
	}

	#[test]
	fn command_terminals_are_neither_listed_nor_prompted() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		agent_lua(
			&mlua::Lua::new(),
			&mut app,
			&Caller::Plugin("test".into()),
			"
			local agent = assert(cx.layout:new_tab({command='custom-agent'}))
			local tui = assert(cx.layout:split(agent, 'right', {command='htop', agent=false}))
			local agents = cx.agents:list()
			assert(#agents == 1 and agents[1].pane == agent)
			assert(cx.session:pane(agent).kind == 'agent')
			assert(cx.session:pane(tui).kind == 'terminal')
			assert(not pcall(function() cx.agents:ask(tui, 'hello') end))
			",
		);
	}

	#[test]
	fn agents_scope_never_includes_shells() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let first = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let current = AgentScope { all_sessions: false };
		let every = AgentScope { all_sessions: true };
		assert_eq!(inspect(&app, &Caps::default(), current)["rows"][0]["pane"], first);
		assert_eq!(inspect(&app, &Caps::default(), current)["total"], 1);
		app.session.new_space(None);
		let second = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let here = inspect(&app, &Caps::default(), current);
		assert_eq!(here["total"], 1);
		assert_eq!(here["rows"][0]["pane"], second);
		let all = inspect(&app, &Caps::default(), every);
		assert_eq!(all["total"], 2);
		assert_eq!(all["rows"][0]["pane"], first);
		assert_eq!(all["rows"][1]["pane"], second);
		let caps = Caps { rows: 1, from: Some(2), ..Caps::default() };
		assert_eq!(inspect(&app, &caps, every)["rows"][0]["pane"], second);
	}

	/// A test program recording prompt input without a live process.
	struct Input(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

	impl stencil_term::Link for Input {
		fn write(&mut self, bytes: &[u8]) {
			self.0.lock().extend_from_slice(bytes);
		}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
			self.0.lock().extend_from_slice(text.as_bytes());
		}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	pub(crate) fn fixture(
		session: &mut Session,
		id: u64,
	) -> std::sync::Arc<parking_lot::Mutex<Vec<u8>>> {
		fixture_features(session, id, &["edit", "undo", "send"], true)
	}

	fn fixture_features(
		session: &mut Session,
		id: u64,
		features: &[&str],
		sendable: bool,
	) -> std::sync::Arc<parking_lot::Mutex<Vec<u8>>> {
		let mut screen = stencil_term::Screen::with_config(160, 48, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		screen.feed(
			format!(
				"\x1b_tsp;q;{}\x1b\\",
				json!({"q": "hello", "v": [1], "app": "omp", "features": features})
			)
			.as_bytes(),
		);
		for line in include_str!("../../../goldens/fixtures/omp-chat.jsonl").lines() {
			let mut value: Json = serde_json::from_str(line).expect("fixture JSON");
			if !sendable && value["verb"] == "f" && value["body"]["s"] == 1 {
				value["body"]["ops"]
					.as_array_mut()
					.expect("ops")
					.push(json!(["set", "k.line/input", {"sendable": false}]));
			}
			let verb = value["verb"].as_str().expect("verb");
			if value["dir"] == "out" && matches!(verb, "o" | "f") {
				screen.feed(format!("\x1b_tsp;{verb};{}\x1b\\", value["body"]).as_bytes());
			}
		}
		attach(session, id, screen)
	}

	/// Gives agent `id` a terminal showing `screen`; what Tern sends it lands
	/// in the returned buffer.
	pub(crate) fn attach(
		session: &mut Session,
		id: u64,
		screen: stencil_term::Screen,
	) -> std::sync::Arc<parking_lot::Mutex<Vec<u8>>> {
		let input = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
		let inbox = stencil_term::Inbox::new();
		session.pane_mut(id).expect("agent").term =
			Some(stencil_term::Terminal::remote(screen, Input(std::sync::Arc::clone(&input)), &inbox));
		session
			.pane_mut(id)
			.expect("agent")
			.term
			.as_mut()
			.expect("term")
			.respond(|_| {});
		input.lock().clear();
		input
	}

	#[test]
	fn agents_transcript_reads_messages_not_chrome_or_thinking() {
		let mut session = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let id = session.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		fixture(&mut session, id);
		let pane = session.pane(id).expect("agent");
		let messages = transcript(pane, 100);
		assert_eq!(messages.len(), 4);
		assert_eq!(messages[0]["role"], "user");
		assert_eq!(messages[1]["role"], "assistant");
		assert_eq!(messages[1]["text"], "");
		assert_eq!(messages[1]["tools"].as_array().expect("tools").len(), 3);
		assert_eq!(messages[1]["tools"][0]["name"], "web_search");
		assert!(
			last_message(pane)
				.expect("answer")
				.starts_with("Pick based on")
		);
		assert_eq!(transcript(pane, 1).len(), 1);
		assert!(transcript(pane, 0).is_empty());
		assert!(!messages[0]["text"].as_str().expect("user").contains("Copy"));
	}

	#[test]
	fn agent_list_reads_the_latest_reply_after_rewind_and_reorder() {
		use stencil_term::{Config, Screen};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), "omp".into(), None);
		let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
		let open = json!({"id": "s:1", "mode": "screen", "chat": true});
		screen.feed(format!("\x1b_tsp;o;{open}\x1b\\").as_bytes());
		attach(&mut app.session, id, screen);

		let frame = |app: &mut Tern, seq, ops| {
			let frame = json!({"sf": "s:1", "s": seq, "ops": ops});
			feed(&mut app.session, id, format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		};
		let work: Vec<_> = (0..4096)
			.map(|i| json!({"id": format!("work-{i}"), "k": "text", "p": {"text": "old work"}}))
			.collect();
		frame(
			&mut app,
			1,
			json!([
				["add", "main", "s:1", null, {"id": "main", "k": "col", "c": [
					{"id": "first", "k": "text", "p": {"role": "omp.assistant", "text": "First"}},
					{"id": "group", "k": "col", "c": [
						{"id": "second", "k": "text", "p": {"chatPart": "reply", "text": "Second"}}
					]},
					{"id": "rewound", "k": "col", "p": {"role": "omp.assistant.rewound"}, "c": work}
				]}],
				["add", "outside", "s:1", null,
					{"id": "outside", "k": "text", "p": {"chatPart": "reply", "text": "Not a turn"}}]
			]),
		);
		assert_eq!(rows(&app)[0]["last_message"], "Second");

		frame(&mut app, 2, json!([["move", "first", "main", null]]));
		assert_eq!(rows(&app)[0]["last_message"], "First");
		frame(&mut app, 3, json!([["set", "first", {"role": "omp.assistant.rewound"}]]));
		assert_eq!(rows(&app)[0]["last_message"], "Second");
		frame(&mut app, 4, json!([["move", "group", "outside", null]]));
		assert!(rows(&app)[0]["last_message"].is_null());
		frame(&mut app, 5, json!([["move", "group", "main", null]]));
		assert_eq!(rows(&app)[0]["last_message"], "Second");
		frame(&mut app, 6, json!([["del", "group"]]));
		assert!(rows(&app)[0]["last_message"].is_null());
		frame(&mut app, 7, json!([["set", "first", {"role": "omp.assistant"}]]));
		assert_eq!(rows(&app)[0]["last_message"], "First");
	}

	/// `props` with omp's roles said by the public props, every role gone.
	fn neutral_props(props: &mut serde_json::Map<String, Json>) {
		let Some(Json::String(role)) = props.remove("role") else {
			return;
		};
		let (key, part) = match role.as_str() {
			"omp.user" => ("chatPart", "prompt"),
			"omp.assistant" => ("chatPart", "reply"),
			"omp.thinking" => ("chatPart", "thought"),
			"omp.editor" => ("composerPart", "composer"),
			"omp.composer.model" => ("composerPart", "model"),
			_ => return,
		};
		props.insert(key.to_owned(), json!(part));
	}

	/// `node` and its subtree with [`neutral_props`].
	fn neutral_node(node: &mut Json) {
		if let Some(props) = node.get_mut("p").and_then(Json::as_object_mut) {
			neutral_props(props);
		}
		for child in node
			.get_mut("c")
			.and_then(Json::as_array_mut)
			.into_iter()
			.flatten()
		{
			neutral_node(child);
		}
	}

	/// omp's recorded chat as a program that is not omp would say it: a
	/// `chat:true` surface whose nodes carry public parts and no role.
	fn neutral_fixture(
		session: &mut Session,
		id: u64,
	) -> std::sync::Arc<parking_lot::Mutex<Vec<u8>>> {
		let mut screen = stencil_term::Screen::with_config(160, 48, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let hello = json!({"q": "hello", "v": [1], "app": "neutral", "features": ["send"]});
		screen.feed(format!("\x1b_tsp;q;{hello}\x1b\\").as_bytes());
		for line in include_str!("../../../goldens/fixtures/omp-chat.jsonl").lines() {
			let mut value: Json = serde_json::from_str(line).expect("fixture JSON");
			let verb = value["verb"].as_str().expect("verb").to_owned();
			if value["dir"] != "out" {
				continue;
			}
			let body = &mut value["body"];
			match verb.as_str() {
				"o" => {
					let open = body.as_object_mut().expect("open body");
					open.remove("role");
					open.insert(String::from("chat"), json!(true));
				},
				"f" => {
					for op in body["ops"].as_array_mut().expect("ops") {
						match op[0].as_str() {
							Some("add") => neutral_node(&mut op[4]),
							Some("set") => {
								if let Some(props) = op[2].as_object_mut() {
									neutral_props(props);
								}
							},
							_ => {},
						}
					}
				},
				_ => continue,
			}
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		}
		attach(session, id, screen)
	}

	#[test]
	fn a_neutral_chat_reads_as_omps_does() {
		let mut session = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let omp = session.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		fixture(&mut session, omp);
		let neutral = session.new_agent(PathBuf::from("/tmp"), String::from("neutral-agent"), None);
		neutral_fixture(&mut session, neutral);
		let read = |id: u64| {
			let pane = session.pane(id).expect("agent");
			(transcript(pane, 100), last_message(pane), model(pane))
		};
		let (want, want_last, want_model) = read(omp);
		let (got, got_last, got_model) = read(neutral);
		let tools = |message: &Json| -> Vec<(Json, Json)> {
			message["tools"]
				.as_array()
				.expect("tools")
				.iter()
				.map(|tool| (tool["name"].clone(), tool["text"].clone()))
				.collect()
		};
		assert_eq!(got.len(), want.len());
		for (got, want) in got.iter().zip(&want) {
			assert_eq!(got["role"], want["role"]);
			assert_eq!(tools(got), tools(want));
			// omp's turn extras (its prompt's time) have no public part.
			if want["role"] == "assistant" {
				assert_eq!(got["text"], want["text"]);
			}
		}
		assert!(want_last.is_some());
		assert_eq!((got_last, got_model), (want_last, want_model));
	}

	/// Agent `id` as a neutral chat whose dock holds a composer with props
	/// `composer` around a sendable editor, after a sendable editor in `main`
	/// outside any composer. Nothing holds the focus.
	fn neutral_composer(
		session: &mut Session,
		id: u64,
		composer: Json,
	) -> std::sync::Arc<parking_lot::Mutex<Vec<u8>>> {
		let mut screen = stencil_term::Screen::with_config(160, 48, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let hello = json!({"q": "hello", "v": [1], "app": "neutral", "features": ["send"]});
		let open = json!({"id": "s:1", "mode": "inline", "chat": true});
		let frame = json!({"sf": "s:1", "s": 1, "ops": [
			["add", "main", "s:1", null, {"id": "main", "k": "col", "c": [
				{"id": "note", "k": "editor", "p": {"sendable": true}},
			]}],
			["add", "dock", "s:1", null, {"id": "dock", "k": "col", "c": [
				{"id": "k", "k": "col", "p": composer, "c": [
					{"id": "k/input", "k": "editor", "p": {"sendable": true}},
				]},
			]}],
		]});
		screen.feed(format!("\x1b_tsp;q;{hello}\x1b\\").as_bytes());
		screen.feed(format!("\x1b_tsp;o;{open}\x1b\\").as_bytes());
		screen.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		attach(session, id, screen)
	}

	#[test]
	fn model_tracks_visible_tree_order_and_role_changes() {
		let mut session = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let id = session.new_agent(PathBuf::from("/tmp"), String::from("neutral-agent"), None);
		neutral_composer(&mut session, id, json!({"composerPart": "model", "text": "dock"}));
		let pane = session.pane_mut(id).unwrap();
		assert_eq!(model(pane).as_deref(), Some("dock"));
		let mut seq = 1;
		let mut update = |ops: Json| {
			seq += 1;
			let frame = json!({"sf": "s:1", "s": seq, "ops": ops});
			pane.term.as_mut().unwrap().respond(|screen| {
				screen.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
			});
			model(pane)
		};
		let status = json!(["set", "note", {"role": "omp.status.model", "text": "status"}]);
		assert_eq!(update(json!([status])).as_deref(), Some("status"));
		assert_eq!(update(json!([["move", "dock", "s:1", "main"]])).as_deref(), Some("dock"));
		assert_eq!(update(json!([["set", "dock", {"hidden": true}]])).as_deref(), Some("status"));
		assert_eq!(update(json!([["del", "main"]])), None);
		assert_eq!(
			update(json!([
				["set", "dock", {"hidden": false}],
				["set", "k", {"composerPart": "bar", "role": "omp.composer.model"}]
			])),
			None
		);
		assert_eq!(update(json!([["set", "k", {"composerPart": null}]])).as_deref(), Some("dock"));
	}

	#[test]
	fn a_neutral_chat_is_prompted_in_its_composer_unfocused_but_not_while_it_asks() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("neutral-agent"), None);
		let input = neutral_composer(&mut app.session, id, json!({"composerPart": "composer"}));
		submit(&mut app, id, "hello").expect("sent");
		let sent = json!({"ev": "send", "sf": "s:1", "id": "k/input", "text": "hello"});
		assert_eq!(*input.lock(), format!("\x1b_tsp;e;{sent}\x1b\\").into_bytes());

		let asking =
			app.session
				.new_agent(PathBuf::from("/tmp"), String::from("neutral-agent"), None);
		let input = neutral_composer(
			&mut app.session,
			asking,
			json!({"composerPart": "composer", "ask": true}),
		);
		submit(&mut app, asking, "hello").expect("queued");
		assert!(input.lock().is_empty(), "an asking composer takes no prompt");
		let pane = app.session.pane(asking).expect("agent");
		assert_eq!(pane.agent.prompt.as_ref().map(QueuedPrompt::text), Some("hello"));
	}

	#[test]
	fn content_leaves_out_finished_thoughts_but_not_a_live_one() {
		use stencil_term::{Config, Screen};
		let thought = |id: &str, live: bool| {
			json!({"id": id, "k": "section", "p": {"chatPart": "thought", "live": live},
				"c": [{"id": format!("{id}/t"), "k": "text", "p": {"text": id}}]})
		};
		let reply = json!({"id": "r", "k": "col", "p": {"chatPart": "reply"}, "c": [
			thought("done", false),
			thought("streaming", true),
			{"id": "a", "k": "text", "p": {"text": "answer"}},
		]});
		let frame = json!({"sf": "s:1", "s": 1, "ops": [["add", "r", "s:1", null, reply]]});
		let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
		let open = json!({"id": "s:1", "mode": "screen", "chat": true});
		screen.feed(format!("\x1b_tsp;o;{open}\x1b\\").as_bytes());
		screen.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		let surface = screen
			.surfaces()
			.iter()
			.find(|s| s.is_open())
			.expect("open surface");
		let doc = surface.doc();
		assert_eq!(content(doc, doc.get("r").expect("reply")), "streaming\nanswer");
	}

	fn event(prompt: &str) -> Vec<u8> {
		format!(
			"\x1b_tsp;e;{}\x1b\\",
			json!({
				"ev": "send", "sf": "s:1", "id": "k.line/input", "text": prompt
			})
		)
		.into_bytes()
	}

	pub(crate) fn feed(session: &mut Session, id: u64, bytes: &[u8]) {
		session
			.pane_mut(id)
			.expect("agent")
			.term
			.as_mut()
			.expect("term")
			.screen_mut()
			.feed(bytes);
	}

	fn editability(session: &mut Session, id: u64, seq: u64, readonly: bool) {
		feed(
			session,
			id,
			format!(
				"\x1b_tsp;f;{}\x1b\\",
				json!({
					"sf": "s:1", "s": seq, "ops": [["set", "k.line/input", {"readonly": readonly}]]
				})
			)
			.as_bytes(),
		);
	}

	fn sendability(session: &mut Session, id: u64, seq: u64, sendable: bool) {
		feed(
			session,
			id,
			format!(
				"\x1b_tsp;f;{}\x1b\\",
				json!({
					"sf": "s:1", "s": seq, "ops": [["set", "k.line/input", {"sendable": sendable}]]
				})
			)
			.as_bytes(),
		);
	}

	#[test]
	fn agents_start_owns_prompt_and_submits_once_when_ready() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let lua = mlua::Lua::new();
		super::super::scoped(&lua, &mut app, &super::super::Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				"
				agent = cx.agents:start({prompt='first\\nsecond', cwd='/tmp', how='tab'})
				assert(#cx.agents:list() == 1)
				assert(not pcall(function() cx.agents:ask(agent, 'too early') end))
				assert(not pcall(function() cx.agents:ask('missing', 'no') end))
			",
			)
			.exec()
		})
		.expect("start");
		drop(lua);
		let id = app.session.focus_id().expect("agent");
		assert_eq!(
			app.session
				.pane(id)
				.expect("agent")
				.agent
				.prompt
				.as_ref()
				.map(QueuedPrompt::text),
			Some("first\nsecond")
		);
		assert!(!poll(&mut app.session));
		let input = fixture_features(&mut app.session, id, &["edit", "undo", "send"], false);
		assert!(!poll(&mut app.session));
		assert!(!poll(&mut app.session));
		assert!(input.lock().is_empty());
		let pane = app.session.pane(id).expect("agent");
		let doc = chat(pane).expect("chat").doc();
		let editor = doc.get("k.line/input").expect("composer");
		assert_eq!(doc.focus(), Some(editor.id()));
		assert_ne!(editor.props().get("readonly").and_then(Json::as_bool), Some(true));
		assert_ne!(editor.props().get("disabled").and_then(Json::as_bool), Some(true));
		assert_eq!(editor.props().get("sendable").and_then(Json::as_bool), Some(false));
		assert_eq!(pane.agent.prompt.as_ref().map(QueuedPrompt::text), Some("first\nsecond"));
		assert!(pane.agent.pending && pane.agent.error.is_none());
		sendability(&mut app.session, id, 100, true);
		assert!(poll(&mut app.session));
		assert_eq!(*input.lock(), event("first\nsecond"));
		assert!(!poll(&mut app.session));
		assert_eq!(*input.lock(), event("first\nsecond"));
		assert!(app.session.pane(id).expect("agent").agent.prompt.is_none());
		assert_eq!(state(app.session.pane(id).expect("agent")), "working");
		assert!(
			submit(&mut app, id, "too soon")
				.expect_err("pending")
				.contains("pending")
		);
		feed(&mut app.session, id, b"\x1b]9;4;0\x07");
		app.session.poll();
		assert!(app.session.pane(id).expect("agent").agent.pending, "idle report is not acceptance");
		feed(&mut app.session, id, b"\x1b]9;4;3\x07\x1b]9;4;0\x07");
		app.session.poll();
		assert!(!app.session.pane(id).expect("agent").agent.pending);
		assert_eq!(state(app.session.pane(id).expect("agent")), "idle");
	}

	#[test]
	fn agents_ask_queues_until_composer_is_editable_and_survives_vm_reset() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let input = fixture(&mut app.session, id);
		editability(&mut app.session, id, 100, true);
		let lua = mlua::Lua::new();
		super::super::scoped(&lua, &mut app, &super::super::Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.globals().set("agent", lua_id(id))?;
			lua.load(
				"
				cx.agents:ask(agent, 'ask first\\nask second')
				assert(not pcall(function() cx.agents:ask(agent, 'overwrite') end))
			",
			)
			.exec()
		})
		.expect("queued ask");
		drop(lua);
		assert!(!poll(&mut app.session));
		assert!(input.lock().is_empty());
		assert_eq!(
			app.session
				.pane(id)
				.expect("agent")
				.agent
				.prompt
				.as_ref()
				.map(QueuedPrompt::text),
			Some("ask first\nask second")
		);
		feed(&mut app.session, id, b"\x1b]9;4;3\x07\x1b]9;4;0\x07");
		app.session.poll();
		assert!(app.session.pane(id).expect("agent").agent.pending);
		editability(&mut app.session, id, 101, false);
		assert!(poll(&mut app.session));
		assert_eq!(*input.lock(), event("ask first\nask second"));
		assert!(!poll(&mut app.session));
		assert_eq!(*input.lock(), event("ask first\nask second"));
		assert!(app.session.pane(id).expect("agent").agent.pending);
		assert_eq!(state(app.session.pane(id).expect("agent")), "working");
	}

	#[test]
	fn agents_ask_keeps_editable_focused_prompt_until_sendable_after_vm_reset() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let input = fixture_features(&mut app.session, id, &["edit", "undo", "send"], false);
		let lua = mlua::Lua::new();
		super::super::scoped(&lua, &mut app, &super::super::Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.globals().set("agent", lua_id(id))?;
			lua.load(
				"
				cx.agents:ask(agent, '  ask first\\nask second  ')
				assert(not pcall(function() cx.agents:ask(agent, 'overwrite') end))
			",
			)
			.exec()
		})
		.expect("queued ask");
		drop(lua);
		assert!(!poll(&mut app.session));
		assert!(!poll(&mut app.session));
		assert!(input.lock().is_empty());
		let pane = app.session.pane(id).expect("agent");
		assert_eq!(
			pane.agent.prompt.as_ref().map(QueuedPrompt::text),
			Some("  ask first\nask second  ")
		);
		assert!(pane.agent.pending && pane.agent.error.is_none());
		sendability(&mut app.session, id, 100, true);
		assert!(poll(&mut app.session));
		assert_eq!(*input.lock(), event("  ask first\nask second  "));
		assert!(!poll(&mut app.session));
		assert_eq!(*input.lock(), event("  ask first\nask second  "));
		let pane = app.session.pane(id).expect("agent");
		assert!(pane.agent.prompt.is_none() && pane.agent.pending && pane.agent.error.is_none());
		assert_eq!(state(pane), "working");
	}

	#[test]
	fn agents_unsupported_native_send_reports_update_without_typing_or_losing_prompt() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let input = fixture_features(&mut app.session, id, &["edit", "undo"], true);
		assert!(
			submit(&mut app, id, "ask\nprompt")
				.expect_err("unsupported")
				.contains("update omp")
		);
		let pane = app.session.pane_mut(id).expect("agent");
		pane.agent.prompt = Some(QueuedPrompt::new(String::from("start\nprompt")));
		pane.agent.pending = true;
		assert!(poll(&mut app.session));
		let pane = app.session.pane(id).expect("agent");
		assert!(
			pane
				.agent
				.error
				.as_deref()
				.expect("delivery error")
				.contains("update omp")
		);
		assert_eq!(pane.agent.prompt.as_ref().map(QueuedPrompt::text), Some("start\nprompt"));
		assert_eq!(state(pane), "waiting_input");
		assert!(!poll(&mut app.session));
		assert!(input.lock().is_empty());
		app.session.pane_mut(id).expect("agent").exited = Some(1);
		assert!(poll(&mut app.session));
		let pane = app.session.pane(id).expect("agent");
		assert!(pane.agent.prompt.is_none() && pane.agent.error.is_none() && !pane.agent.pending);
	}

	#[test]
	fn agents_non_omp_keeps_prompt_driven_pty_fallback() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("other-agent"), None);
		let input = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(b"\x1b]133;A\x07> \x1b]133;B\x07");
		let inbox = stencil_term::Inbox::new();
		app.session.pane_mut(id).expect("agent").term =
			Some(stencil_term::Terminal::remote(screen, Input(std::sync::Arc::clone(&input)), &inbox));
		submit(&mut app, id, "generic\nprompt").expect("PTY prompt");
		assert_eq!(&*input.lock(), b"generic\nprompt\r");
		assert!(app.session.pane(id).expect("agent").agent.pending);
	}

	fn agent_lua(lua: &mlua::Lua, app: &mut Tern, caller: &Caller, code: &str) {
		super::super::scoped(lua, app, caller, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(code).exec()
		})
		.expect("agent API");
	}

	fn report_omp_session(session: &mut Session, pane: u64, name: &str) {
		use stencil_encoding::base64::{Engine as _, STANDARD};

		let dir = if cfg!(windows) {
			r"C:\sessions"
		} else {
			"/tmp"
		};
		let path = PathBuf::from(dir).join(name);
		let value = STANDARD.encode(path.to_str().expect("session path"));
		feed(session, pane, format!("\x1b]1337;SetUserVar=omp_session_file={value}\x07").as_bytes());
	}

	#[test]
	fn agents_queued_chat_prompts_end_with_their_recipient() {
		let (_dir, vm) = agent_vm();
		let lua = vm.lua();
		let plugin = Caller::Plugin("test".into());
		for asleep in [false, true] {
			let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
			app.session.new_block(crate::settings::BlockKind::Shell);
			let id = app.session.focus_id().expect("shell pane");
			let input = fixture(&mut app.session, id);
			report_omp_session(&mut app.session, id, "original.jsonl");
			feed(
				&mut app.session,
				id,
				b"\x1b_tsp;f;{\"sf\":\"s:1\",\"s\":100,\"ops\":[[\"focus\",null]]}\x1b\\",
			);
			app.session.pane_mut(id).expect("chat pane").hibernated = asleep;
			lua.globals().set("pane", lua_id(id)).expect("pane");
			agent_lua(
				lua,
				&mut app,
				&plugin,
				"assert(cx.agents:try_ask(pane, 'review the notes').status == 'queued')
				waiting = cx.agents:wait(pane)",
			);
			let waiting: mlua::AnyUserData = lua.globals().get("waiting").expect("wait");
			let waiter = waiting.borrow::<Awaitable>().expect("awaitable").id;
			assert!(vm.outcome(waiter).is_none());
			assert!(!poll(&mut app.session));

			app.session.pane_mut(id).expect("chat pane").hibernated = false;
			feed(
				&mut app.session,
				id,
				b"\x1b_tsp;x;{\"id\":\"s:1\"}\x1b\\\x1b]133;A\x07> \x1b]133;B\x07",
			);
			assert!(poll(&mut app.session));
			crate::plugins::pending::poll(&mut app);
			let Some(Err(error)) = vm.outcome(waiter) else {
				panic!("a wait must reject when its queued prompt loses its recipient");
			};
			assert_eq!(row(&app, app.session.pane(id).expect("shell pane"))["delivery_error"], error);
			assert!(input.lock().is_empty(), "the shell must receive no prompt or Return");
			assert!(!poll(&mut app.session));
		}
	}

	#[test]
	fn agents_prompts_queued_before_the_chat_opens_never_reach_the_shell() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.session.new_block(crate::settings::BlockKind::Shell);
		let id = app.session.focus_id().expect("shell pane");
		let input = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
		let output = stencil_term::Inbox::new();
		app.session.pane_mut(id).expect("shell pane").term = Some(stencil_term::Terminal::remote(
			stencil_term::Screen::new(80, 24),
			Input(std::sync::Arc::clone(&input)),
			&output,
		));
		output.push(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]133;C;cmdline=omp\x07");
		app.session.poll();
		assert!(app.session.pane(id).expect("shell pane").is_agent());

		submit(&mut app, id, "rm -rf notes").expect("queued ask");
		assert!(!poll(&mut app.session), "omp has not opened its chat yet");
		assert_eq!(String::from_utf8_lossy(&input.lock()), "");

		output.push(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
		app.session.poll();
		poll(&mut app.session);
		assert!(row(&app, app.session.pane(id).expect("shell pane"))["delivery_error"].is_string());
		assert!(input.lock().is_empty(), "the shell must receive no prompt or Return");
	}

	#[test]
	fn agents_queued_chat_prompts_follow_only_the_original_session() {
		for (asleep, same_session) in [(true, true), (true, false), (false, false)] {
			let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
			let id = app
				.session
				.new_agent(PathBuf::from("/tmp"), "omp".into(), None);
			let mut input = fixture_features(&mut app.session, id, &["send"], false);
			report_omp_session(&mut app.session, id, "original.jsonl");
			app.session.pane_mut(id).expect("chat").hibernated = asleep;
			submit(&mut app, id, "review the notes").expect("queued");
			assert!(!poll(&mut app.session));
			assert!(input.lock().is_empty());

			if asleep {
				input = fixture_features(&mut app.session, id, &["send"], false);
				app.session.pane_mut(id).expect("chat").hibernated = false;
			}
			let name = if same_session {
				"original.jsonl"
			} else {
				"next.jsonl"
			};
			report_omp_session(&mut app.session, id, name);
			sendability(&mut app.session, id, 100, true);
			assert!(poll(&mut app.session));
			if same_session {
				assert_eq!(*input.lock(), event("review the notes"));
			} else {
				let pane = app.session.pane(id).expect("chat");
				assert!(row(&app, pane)["delivery_error"].is_string());
				assert!(input.lock().is_empty(), "the replacement chat must receive no prompt");
				submit(&mut app, id, "new prompt").expect("new ask to the replacement chat");
				assert_eq!(*input.lock(), event("new prompt"));
			}
		}
	}

	#[test]
	fn agents_try_ask_distinguishes_queued_dispatch_and_occupied_slots() {
		let plugin = Caller::Plugin("test".into());
		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		for native in [true, false] {
			let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
			let command = if native { "omp" } else { "other-agent" };
			let id = app
				.session
				.new_agent(PathBuf::from("/tmp"), command.into(), None);
			let input = if native {
				fixture_features(&mut app.session, id, &["edit", "undo", "send"], false)
			} else {
				attach(&mut app.session, id, stencil_term::Screen::new(80, 24))
			};
			let lua = mlua::Lua::new();
			lua.globals().set("pane", lua_id(id)).expect("pane");
			agent_lua(
				&lua,
				&mut app,
				&plugin,
				r"
				assert(cx.agents:try_ask(pane, '  first\nsecond  ').status == 'queued')
				assert(not pcall(function() cx.agents:try_ask(pane, '  ') end))
				",
			);
			agent_lua(
				&lua,
				&mut app,
				&carly,
				"assert(cx.agents:try_ask(pane, 'overwrite').status == 'busy')",
			);
			assert!(!app.session.pane(id).expect("agent").agent.carly_turn);
			assert!(!poll(&mut app.session));
			assert!(input.lock().is_empty());

			if native {
				sendability(&mut app.session, id, 100, true);
			} else {
				feed(&mut app.session, id, b"\x1b]133;A\x07> \x1b]133;B\x07");
			}
			assert!(poll(&mut app.session));
			agent_lua(
				&lua,
				&mut app,
				&plugin,
				"assert(cx.agents:try_ask(pane, 'too early').status == 'busy')",
			);
			let mut expected = if native {
				event("  first\nsecond  ")
			} else {
				b"  first\nsecond  \r".to_vec()
			};
			assert_eq!(*input.lock(), expected);

			feed(&mut app.session, id, b"\x1b]9;4;3\x07\x1b]9;4;0\x07");
			app.session.poll();
			agent_lua(
				&lua,
				&mut app,
				&carly,
				"
				assert(cx.agents:try_ask(pane, 'next').status == 'accepted')
				assert(cx.agents:try_ask(pane, 'too early').status == 'busy')
				",
			);
			let pane = app.session.pane(id).expect("agent");
			assert!(pane.agent.carly_turn && pane.agent.pending && pane.agent.prompt.is_none());
			assert!(!poll(&mut app.session));
			if native {
				expected.extend(event("next"));
			} else {
				expected.extend_from_slice(b"next\r");
			}
			assert_eq!(*input.lock(), expected);
		}
	}

	#[test]
	fn agents_try_ask_distinguishes_missing_agents_from_invalid_targets() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.session.new_block(crate::settings::BlockKind::Shell);
		let shell = app.session.focus_id().expect("shell");
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), "omp".into(), None);
		let lua = mlua::Lua::new();
		let plugin = Caller::Plugin("test".into());
		lua.globals().set("pane", lua_id(id)).expect("pane");
		lua.globals().set("shell", lua_id(shell)).expect("shell");
		app.session.pane_mut(id).expect("agent").exited = Some(1);
		agent_lua(
			&lua,
			&mut app,
			&plugin,
			"
			local agent = cx.agents:get(pane)
			assert(cx.agents:try_ask(agent, 'hi').status == 'exited')
			assert(not pcall(function() cx.agents:ask(agent, 'hi') end))
			assert(not pcall(function() cx.agents:try_ask(shell, 'hi') end))
			assert(not pcall(function() cx.agents:try_ask({}, 'hi') end))
			assert(not pcall(function() cx.agents:try_ask(pane, 42) end))
			assert(not pcall(function() cx.agents:try_ask(agent, ' ') end))
			cx.agents:stop(agent)
			assert(cx.agents:try_ask(agent, 'hi').status == 'exited')
			assert(cx.agents:try_ask(pane, 'hi').status == 'exited')
			assert(cx.agents:try_ask('missing agent', 'hi').status == 'exited')
			assert(not pcall(function() cx.agents:try_ask('missing agent', ' ') end))
			",
		);
	}

	#[test]
	fn agents_try_ask_and_ask_raise_on_native_delivery_errors() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), "omp".into(), None);
		fixture_features(&mut app.session, id, &["edit", "undo", "send"], false);
		let lua = mlua::Lua::new();
		let plugin = Caller::Plugin("test".into());
		lua.globals().set("pane", lua_id(id)).expect("pane");
		let errors = "
			for _, name in ipairs({'try_ask', 'ask'}) do
				local ok, err = pcall(function() cx.agents[name](cx.agents, pane, 'later') end)
				assert(not ok and string.find(tostring(err), 'update omp', 1, true))
			end
		";
		agent_lua(
			&lua,
			&mut app,
			&plugin,
			"assert(cx.agents:try_ask(pane, 'original').status == 'queued')",
		);
		let input = fixture_features(&mut app.session, id, &["edit", "undo"], true);
		assert!(poll(&mut app.session));
		agent_lua(&lua, &mut app, &plugin, errors);
		let pane = app.session.pane_mut(id).expect("agent");
		assert_eq!(pane.agent.prompt.as_ref().map(QueuedPrompt::text), Some("original"));
		pane.agent.prompt = None;
		pane.agent.error = None;
		agent_lua(&lua, &mut app, &plugin, errors);
		assert!(input.lock().is_empty());
	}

	#[test]
	fn agents_interrupt_stops_omp_by_its_composer_and_others_by_ctrl_c() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let mut agent = |command: &str| {
			app.session
				.new_agent(PathBuf::from("/tmp"), command.to_owned(), None)
		};
		let (omp, dialect, plain) = (agent("omp"), agent("claude"), agent("other-agent"));
		let omp_input = fixture(&mut app.session, omp);
		// Another program's chat in omp's dialect: its composer may not take
		// the action.
		let dialect_input = fixture(&mut app.session, dialect);
		let hello = json!({"q": "hello", "v": [1], "app": "claude", "features": ["send"]});
		feed(&mut app.session, dialect, format!("\x1b_tsp;q;{hello}\x1b\\").as_bytes());
		app.session
			.pane_mut(dialect)
			.unwrap()
			.term
			.as_mut()
			.unwrap()
			.respond(|_| {});
		dialect_input.lock().clear();
		let plain_input = attach(&mut app.session, plain, stencil_term::Screen::new(80, 24));
		for id in [omp, dialect, plain] {
			ops::interrupt(&mut app, id).expect("interrupted");
		}
		let stop = json!({"ev": "action", "sf": "s:1", "id": "k", "act": "interrupt"});
		assert_eq!(*omp_input.lock(), format!("\x1b_tsp;e;{stop}\x1b\\").into_bytes());
		assert_eq!(*dialect_input.lock(), b"\x03");
		assert_eq!(*plain_input.lock(), b"\x03");

		app.session.pane_mut(omp).unwrap().exited = Some(0);
		omp_input.lock().clear();
		assert!(ops::interrupt(&mut app, omp).is_err());
		assert!(omp_input.lock().is_empty());
	}

	#[test]
	fn agents_start_expands_home_relative_cwd_on_the_launch_host() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let home = crate::session::home_dir();
		let lua = mlua::Lua::new();
		super::super::scoped(&lua, &mut app, &super::super::Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				"
				home_agent = cx.agents:start({prompt='home', cwd='~', how='tab'})
				child_agent = cx.agents:start({prompt='child', cwd='~/work/project', how='tab'})
			",
			)
			.exec()
		})
		.expect("home launches");
		let home_id: i64 = lua.globals().get("home_agent").expect("home id");
		let child_id: i64 = lua.globals().get("child_agent").expect("child id");
		assert_eq!(app.session.pane(app_id(home_id)).expect("home").dir.path, home);
		assert_eq!(
			app.session.pane(app_id(child_id)).expect("child").dir.path,
			home.join("work/project")
		);
		let remote: hosts::HostId = 1;
		assert_eq!(
			crate::plugins::ops::layout::launch_dir(remote, Some(Path::new("~/work")), Path::new("")),
			Session::shell_home(remote).join("work")
		);
	}

	fn agent_vm() -> (tempfile::TempDir, Vm) {
		let dir = tempfile::tempdir().expect("VM dir");
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: "test".into(),
				name: "Test".into(),
				dir: dir.path().to_path_buf(),
				..Owner::default()
			},
			data:    dir.path().join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
			profile: Profile::Plugin,
		})
		.expect("VM");
		(dir, vm)
	}

	#[test]
	fn agents_wait_observes_status_input_timeout_and_exit() {
		let (_dir, vm) = agent_vm();
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let pane = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		fixture(&mut app.session, pane);
		app.session.pane_mut(pane).expect("agent").agent.pending = true;
		let data = wait_idle(vm.lua(), &mut app, pane, 30_000).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		assert!(vm.outcome(id).is_none(), "submitted input is not idle");
		app.session.pane_mut(pane).expect("agent").agent.pending = false;
		feed(&mut app.session, pane, b"\x1b]7501;state=blocked:kind=question\x07");
		crate::plugins::pending::poll(&mut app);
		assert!(vm.outcome(id).is_none(), "waiting for user input is not idle");
		feed(&mut app.session, pane, b"\x1b]7501;state=idle\x07");
		crate::plugins::pending::poll(&mut app);
		assert!(vm.outcome(id).is_none(), "an old reply is not the answer");
		let surface = app
			.session
			.pane(pane)
			.unwrap()
			.term
			.as_ref()
			.unwrap()
			.screen()
			.surfaces()
			.live()
			.unwrap();
		let frame = json!({
			"sf": surface.id(), "s": surface.seq() + 1,
			"ops": [
				["add", "new-reply", "main", null, {
					"id": "new-reply", "k": "card", "p": {"role": "omp.assistant"},
					"c": [{"id": "new-reply.text", "k": "md", "p": {"text": "new reply"}}]
				}],
				["add", "agent-wait.ask", surface.id(), null, {
					"id": "agent-wait.ask", "k": "col", "p": {"role": "omp.overlay.ask.question"}
				}]
			]
		});
		let hide = json!({
			"sf": surface.id(), "s": surface.seq() + 2,
			"ops": [["set", "agent-wait.ask", {"hidden": true}]]
		});
		feed(&mut app.session, pane, format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		crate::plugins::pending::poll(&mut app);
		assert!(vm.outcome(id).is_none(), "an open question blocks completion of the new reply");
		feed(&mut app.session, pane, format!("\x1b_tsp;f;{hide}\x1b\\").as_bytes());
		crate::plugins::pending::poll(&mut app);
		let Value::String(answer) = vm.outcome(id).expect("settled").expect("idle") else {
			panic!("assistant message")
		};
		assert_eq!(&*answer.to_str().expect("text"), "new reply");

		app.session.pane_mut(pane).expect("agent").agent.error = Some(String::from("update omp"));
		let data = wait_idle(vm.lua(), &mut app, pane, 30_000).expect("delivery wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		assert!(matches!(vm.outcome(id), Some(Err(error)) if error == "update omp"));
		app.session.pane_mut(pane).expect("agent").agent.error = None;
		app.session.pane_mut(pane).expect("agent").agent.pending = true;
		let data = wait_idle(vm.lua(), &mut app, pane, 0).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		assert!(matches!(vm.outcome(id), Some(Err(error)) if error == "agent_wait timed out"));
		app.session.pane_mut(pane).expect("agent").exited = Some(1);
		let data = wait_idle(vm.lua(), &mut app, pane, 30_000).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		assert!(matches!(vm.outcome(id), Some(Err(error)) if error.contains("exited")));
		app.session.close_pane(pane);
		let data = wait_idle(vm.lua(), &mut app, pane, 30_000).expect("wait");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		assert!(matches!(vm.outcome(id), Some(Err(error)) if error == "agent is gone"));
	}

	#[test]
	fn agents_status_distinguishes_waiting_work_and_exit() {
		let mut session = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let id = session.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		fixture(&mut session, id);
		let said = |session: &mut Session, report: &[u8]| {
			feed(session, id, report);
			state(session.pane(id).expect("agent"))
		};
		assert_eq!(said(&mut session, b""), "idle");
		session.pane_mut(id).expect("agent").agent.pending = true;
		assert_eq!(said(&mut session, b""), "working");
		session.pane_mut(id).expect("agent").agent.pending = false;
		assert_eq!(said(&mut session, b"\x1b]7501;state=working:app=omp\x07"), "working");
		assert_eq!(said(&mut session, b"\x1b]7501;state=blocked:app=omp\x07"), "waiting_input");
		assert_eq!(said(&mut session, b"\x1b]7501;state=done:app=omp\x07"), "idle");
		// Without reports of its own, paused progress stands in for waiting.
		assert_eq!(said(&mut session, b"\x1bc\x1b]9;4;4\x07"), "waiting_input");
		session.pane_mut(id).expect("agent").exited = Some(0);
		assert_eq!(said(&mut session, b""), "exited");
	}

	#[test]
	fn agents_list_names_the_session_file_omp_reported() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let omp = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		fixture(&mut app.session, omp);
		let other = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("neutral-agent"), None);
		neutral_fixture(&mut app.session, other);
		let files = |app: &mut Tern| {
			let lua = mlua::Lua::new();
			let file = |value: Value| match value {
				Value::String(file) => Some(String::from(&*file.to_str().expect("path"))),
				Value::Boolean(false) => None,
				unlisted => panic!("omp_session_file is {unlisted:?}"),
			};
			super::super::scoped(&lua, app, &Caller::Plugin("test".into()), |cx| {
				lua.globals().set("cx", cx)?;
				lua.globals().set("omp", lua_id(omp))?;
				lua.globals().set("other", lua_id(other))?;
				let (omp_file, other_file): (Value, Value) = lua
					.load(
						"local files = {}
						for _, agent in ipairs(cx.agents:list()) do
							files[agent.pane] = agent.omp_session_file or false
						end
						return files[omp], files[other]",
					)
					.eval()?;
				Ok((file(omp_file), file(other_file)))
			})
			.expect("list")
		};
		assert_eq!(files(&mut app), (None, None));
		let (path, reported) = if cfg!(windows) {
			(r"C:\sessions\chat.jsonl", "Qzpcc2Vzc2lvbnNcY2hhdC5qc29ubA==")
		} else {
			("/tmp/chat.jsonl", "L3RtcC9jaGF0Lmpzb25s")
		};
		feed(
			&mut app.session,
			omp,
			format!("\x1b]1337;SetUserVar=omp_session_file={reported}\x07").as_bytes(),
		);
		assert_eq!(files(&mut app), (Some(path.to_owned()), None));
	}

	#[test]
	fn agents_list_names_the_session_an_acp_chat_reported() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let chat = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("neutral-agent"), None);
		neutral_fixture(&mut app.session, chat);
		let session = |app: &mut Tern| {
			let lua = mlua::Lua::new();
			super::super::scoped(&lua, app, &Caller::Plugin("test".into()), |cx| {
				lua.globals().set("cx", cx)?;
				lua.globals().set("chat", lua_id(chat))?;
				lua.load(
					"for _, agent in ipairs(cx.agents:list()) do
						if agent.pane == chat then
							assert(agent.omp_session_file == nil)
							return agent.acp_session
						end
					end
					error('the chat is not listed')",
				)
				.eval::<Option<String>>()
			})
			.expect("list")
		};
		assert_eq!(session(&mut app), None);
		// What the daemon listed stands in until the chat reports.
		let pane = app.session.pane_mut(chat).expect("chat");
		pane.agent.listed_acp_session = Some(String::from("agy:listed"));
		assert_eq!(session(&mut app).as_deref(), Some("agy:listed"));
		feed(&mut app.session, chat, b"\x1b]1337;SetUserVar=tern_acp_session=YWd5OmFiYw==\x07");
		app.session.poll();
		assert_eq!(session(&mut app).as_deref(), Some("agy:abc"));
		// A chat that ends takes both back.
		feed(&mut app.session, chat, b"\x1b]1337;SetUserVar=tern_acp_session\x07");
		app.session.poll();
		assert_eq!(session(&mut app), None);
	}

	#[test]
	fn agents_glow_only_while_working_on_carly_prompts() {
		use stencil_term::{Key, Mods};
		use stencil_termview::Sending;

		use crate::view::grid_sending;

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		fixture(&mut app.session, id);
		let ask = |app: &mut Tern, caller: Caller| {
			let lua = mlua::Lua::new();
			super::super::scoped(&lua, app, &caller, |cx| {
				lua.globals().set("cx", cx)?;
				lua.globals().set("agent", lua_id(id))?;
				lua.load("cx.agents:ask(agent, 'go')").exec()
			})
			.expect("ask");
		};
		let report = |app: &mut Tern, progress: &[u8]| {
			feed(&mut app.session, id, progress);
			app.session.poll();
			app.session.pane(id).expect("agent").carly_working()
		};
		ask(&mut app, Caller::Plugin("test".into()));
		assert!(!report(&mut app, b"\x1b]9;4;3\x07"), "a plugin's prompt stays plain");
		assert!(!report(&mut app, b"\x1b]9;4;0\x07"));
		ask(&mut app, Caller::Carly { origin: tern_carly::Origin::User, turn: 1 });
		assert!(!report(&mut app, b"\x1b]9;4;0\x07"), "an idle report before acceptance");
		assert!(report(&mut app, b"\x1b]9;4;3\x07"), "Carly's prompt glows while it works");
		grid_sending(&mut app, id, Sending::Text("try again"));
		grid_sending(&mut app, id, Sending::Key(Key::Enter, Mods::SHIFT, None));
		assert!(app.session.pane(id).expect("agent").carly_working(), "drafting keeps the glow");
		grid_sending(&mut app, id, Sending::Key(Key::Enter, Mods::EMPTY, None));
		let pane = app.session.pane(id).expect("agent");
		assert!(pane.working() && !pane.carly_working(), "the user's send takes over mid-turn");
		assert!(!report(&mut app, b"\x1b]9;4;0\x07"));
		ask(&mut app, Caller::Carly { origin: tern_carly::Origin::User, turn: 2 });
		assert!(report(&mut app, b"\x1b]9;4;3\x07"), "Carly can take over again");
		assert!(!report(&mut app, b"\x1b]9;4;0\x07"), "the glow ends with Carly's turn");
	}

	#[test]
	fn agents_take_in_omp_typed_into_a_shell_block_and_its_carly_prompts_glow() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.session.new_block(crate::settings::BlockKind::Shell);
		let id = app.session.focus_id().expect("shell");
		let shell = app.session.pane_mut(id).expect("shell");
		assert!(shell.agent.command.is_none());
		// A title outlives the program that set it: it names no agent.
		shell.title = String::from("omp");
		shell.carly_prompted();
		assert!(!shell.agent.carly_turn, "typing into a shell is no agent's turn");
		assert_eq!(crate::view::read::kind(shell), "terminal");
		// omp started at the prompt says hello over the surface protocol.
		fixture(&mut app.session, id);
		assert_eq!(crate::view::read::kind(app.session.pane(id).expect("omp")), "agent");
		let listed = inspect(&app, &Caps::default(), AgentScope { all_sessions: true });
		assert!(
			listed["rows"]
				.as_array()
				.expect("rows")
				.iter()
				.any(|row| row["pane"] == id)
		);
		let lua = mlua::Lua::new();
		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		super::super::scoped(&lua, &mut app, &carly, |cx| {
			lua.globals().set("cx", cx)?;
			lua.globals().set("agent", lua_id(id))?;
			lua.load("cx.agents:ask(agent, 'go')").exec()
		})
		.expect("Carly asks the shell's omp");
		feed(&mut app.session, id, b"\x1b]9;4;3\x07");
		app.session.poll();
		assert!(app.session.pane(id).expect("omp").carly_working(), "it glows while it works");
		feed(&mut app.session, id, b"\x1b]9;4;0\x07");
		app.session.poll();
		// Carly typing her next prompt (`send_input`, `cx:run`) is her turn too.
		app.session.pane_mut(id).expect("omp").carly_prompted();
		feed(&mut app.session, id, b"\x1b]9;4;3\x07");
		app.session.poll();
		assert!(app.session.pane(id).expect("omp").carly_working());
	}
}
