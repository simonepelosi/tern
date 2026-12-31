//! `tern acp`: Tern's native chat with an ACP agent (Claude Code, Codex,
//! Gemini, …), drawn over TSP in the pane it runs in
//! ([`tern_acpchat`]).
//!
//! - `tern acp <id> [--resume <session> | --fork <session> | --continue |
//!   --sessions] [--model <model>] [--effort <level>] [--mode <mode>] [--prompt
//!   <text>] [--add-dir <path>]…` opens agent `id`'s chat; `tern acp --resume
//!   <id>:<session>` (or `--fork`, with `--handoff <token>` naming what the
//!   fork handed over) is how the daemon reopens one, after the flags of the
//!   agent's own it was typed with and may keep ([`Forward::resume`]).
//! - Sessions get Settings › Agents' MCP servers for the agent
//!   ([`mcp_servers`]), Tern's own feedback one ([`crate::mcp`]) among them
//!   when it is on, and the `--add-dir` directories, which a `/fork` hands its
//!   copy, as the chat has them then, along with the message a 'Fork from here'
//!   cuts at ([`fork`]).
//! - Settings › Agents also say whether Claude shows its thinking and which
//!   agents use their own file and terminal tools ([`host_tools`]); the chat
//!   keeps its state under Tern's state directory, in `acp/`.
//! - `tern acp --typed=<cli> ARGS…` is what Tern's shell wrappers run for a
//!   typed agent CLI: the chat when it can take the arguments over, else the
//!   CLI itself with them ([`typed`]).
//!
//! Errors in the arguments exit 2.

mod args;
mod fork;
mod typed;

use std::{
	collections::BTreeMap,
	ffi::{OsStr, OsString},
	io::Write as _,
	path::PathBuf,
	process::{Command, ExitCode},
};

use stencil_acp::{
	Dirs, acp,
	catalog::{self, Agent, Custom, Inputs},
	registry,
};
use stencil_os::user::Env;
use tern_acpchat::{Exit, ForkHook, ForkRequest, Forward, Launch, Start, Target};

use self::args::Invocation;
use crate::{
	daemon::{
		identity::{PANE_ENV, PANE_SOCKET_ENV},
		open::ROUTE_ENV,
	},
	exec, mcp,
	settings::{
		Settings,
		agents::{AgentSettings, McpServer, McpTransport},
	},
};

/// What a chat opens with, besides its agent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Chat {
	/// Which session.
	start:    Start,
	/// A model to select.
	model:    Option<String>,
	/// A reasoning effort to select.
	effort:   Option<String>,
	/// A mode to select.
	mode:     Option<String>,
	/// A first prompt to send.
	prompt:   Option<String>,
	/// Directories the session may reach besides the working directory, as
	/// given (relative ones against it).
	add_dirs: Vec<PathBuf>,
	/// The token of what the fork this chat opens handed over
	/// (`--handoff`, with `--fork`).
	handoff:  Option<String>,
	/// The directory the session runs in, as given (relative to the working
	/// directory): `codex -C DIR`.
	cwd:      Option<PathBuf>,
	/// What the agent gets as typed with its CLI, beyond what ACP sets.
	forward:  Forward,
}

impl Default for Chat {
	fn default() -> Self {
		Self {
			start:    Start::New,
			model:    None,
			effort:   None,
			mode:     None,
			prompt:   None,
			add_dirs: Vec::new(),
			handoff:  None,
			cwd:      None,
			forward:  Forward::default(),
		}
	}
}

/// Runs `tern acp …` (the process's arguments).
pub fn main() -> ExitCode {
	let raw: Vec<OsString> = std::env::args_os().skip(2).collect();
	let Some(args) = raw
		.iter()
		.map(|arg| arg.to_str().map(str::to_owned))
		.collect::<Option<Vec<_>>>()
	else {
		// A typed CLI gets its arguments as they are, UTF-8 or not.
		if let Some(cli) = raw
			.first()
			.and_then(|arg| arg.to_str())
			.and_then(|arg| arg.strip_prefix("--typed="))
			.filter(|cli| !cli.is_empty())
		{
			return passthrough(cli, &raw[1..]);
		}
		stencil_trace::errln!("{}", stencil_i18n::tr!("cli.acp_mod.arguments_must_be_utf8"));
		return ExitCode::from(2);
	};
	match args::parse(args) {
		Ok(Invocation::Typed { cli, args }) => typed::run(&cli, &args),
		Ok(Invocation::Direct { agent, chat }) => direct(&agent, chat),
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!("cli.acp_mod.tern_acp", error = stencil_i18n::Arg::display(&error),)
			);
			ExitCode::from(2)
		},
	}
}

/// Where this user's agents are: adapters in `agents/` under Tern's state
/// directory ([`crate::daemon::state_dir`]), the registry in `acp/` under its
/// cache directory. `None` without a home directory.
pub(crate) fn dirs() -> Option<Dirs> {
	Some(Dirs {
		agents: crate::daemon::state_dir()?.join("agents"),
		cache:  Env::current().cache_dir("Tern")?.join("acp"),
	})
}

/// `tern acp <id> …`: agent `id`'s chat.
fn direct(id: &str, chat: Chat) -> ExitCode {
	let Some(dirs) = dirs() else {
		stencil_trace::errln!("{}", stencil_i18n::tr!("cli.acp_mod.no_home_directory"));
		return ExitCode::FAILURE;
	};
	let path = std::env::var_os("PATH").unwrap_or_default();
	let settings = Settings::load();
	let agents = detect(&settings, &dirs, &path);
	let Some(agent) = agents.iter().find(|agent| agent.id == id).cloned() else {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!(
				"cli.acp_mod.tern_acp_no_agent_named_settings_agents",
				id = stencil_i18n::Arg::display(&id),
			)
		);
		return ExitCode::from(2);
	};
	let (name, cli) = (agent.name.clone(), agent.cli.clone());
	match run_chat(agent, agents, chat, dirs, path, &settings.agents) {
		Exit::Quit(code) => exit_code(code),
		Exit::Switch(target) => switch(target),
		Exit::NoTsp => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"cli.acp_mod.tern_acp_s_chat_needs_a_tern",
					name = stencil_i18n::Arg::display(&name),
				)
			);
			ExitCode::FAILURE
		},
		Exit::Passthrough => {
			if let Some(cli) = cli {
				return passthrough(&cli, &[] as &[&str]);
			}
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"cli.acp_mod.tern_acp_has_no_interface_of_its",
					name = stencil_i18n::Arg::display(&name),
				)
			);
			ExitCode::FAILURE
		},
	}
}

/// Every agent `tern acp AGENT` takes for this user ([`detect`] under their
/// settings); none without a home directory. `tern __complete` offers them.
pub(crate) fn agents() -> Vec<Agent> {
	let Some(dirs) = dirs() else {
		return Vec::new();
	};
	let path = std::env::var_os("PATH").unwrap_or_default();
	detect(&Settings::load(), &dirs, &path)
}

/// Every agent Tern knows under `settings`: built-ins (their adapter
/// versions from the cached registry, never fetched here) and the user's
/// own.
fn detect(settings: &Settings, dirs: &Dirs, path: &OsStr) -> Vec<Agent> {
	let registry = registry::load(dirs).map(|(registry, _)| registry);
	let custom: Vec<Custom> = settings.agents.custom.iter().map(Into::into).collect();
	catalog::detect(&Inputs { path, dirs, registry: registry.as_ref(), custom: &custom })
}

/// The MCP servers `settings` give agent `id`, `${VAR}`s read from the
/// process's environment, as ACP sends them, with Tern's own when it is on
/// ([`feedback_server`]).
fn mcp_servers(settings: &AgentSettings, id: &str) -> Vec<acp::McpServer> {
	let var = |key: &str| std::env::var(key).ok();
	let mut servers = expanded_mcp_servers(settings, id, &var);
	if let Some(exe) = crate::exe() {
		servers.extend(feedback_server(settings, id, exe, &var).map(to_acp));
	}
	servers
}

/// Tern's feedback server ([`mcp`], run by `exe`) when `settings` hand it
/// to agents, unless a server of the user's for agent `id` has its name.
/// Agents may start servers without the chat's environment, so it takes
/// what leads to the pane's window along.
fn feedback_server(
	settings: &AgentSettings,
	id: &str,
	exe: &str,
	var: &dyn Fn(&str) -> Option<String>,
) -> Option<McpServer> {
	if !settings.drafts_feedback() || settings.mcp_for(id).any(|s| s.name.trim() == mcp::SERVER) {
		return None;
	}
	Some(McpServer {
		name:      mcp::SERVER.to_owned(),
		enabled:   true,
		agents:    Vec::new(),
		transport: McpTransport::Stdio {
			command: exe.to_owned(),
			args:    vec![String::from("mcp")],
			env:     ROUTE_ENV
				.into_iter()
				.filter_map(|key| Some((key.to_owned(), var(key)?)))
				.collect(),
		},
	})
}

/// [`mcp_servers`] with `${VAR}`s read by `var`; one that expansion leaves
/// unusable (an empty or non-http(s) URL, a blank command) is skipped with a
/// warning naming it.
fn expanded_mcp_servers(
	settings: &AgentSettings,
	id: &str,
	var: &dyn Fn(&str) -> Option<String>,
) -> Vec<acp::McpServer> {
	settings
		.mcp_for(id)
		.filter_map(|server| {
			let server = server.expand(var);
			if let Some(reason) = server.launch_problem() {
				tracing::warn!(server = %server.name, reason, "skipping MCP server");
				return None;
			}
			Some(to_acp(server))
		})
		.collect()
}

/// `server` as ACP's `McpServer`: environment variables and headers as
/// name/value lists.
fn to_acp(server: McpServer) -> acp::McpServer {
	let headers = |headers: BTreeMap<String, String>| -> Vec<acp::HttpHeader> {
		headers
			.into_iter()
			.map(|(name, value)| acp::HttpHeader::new(name, value))
			.collect()
	};
	match server.transport {
		McpTransport::Stdio { command, args, env } => acp::McpServer::Stdio(
			acp::McpServerStdio::new(server.name, command)
				.args(args)
				.env(
					env.into_iter()
						.map(|(name, value)| acp::EnvVariable::new(name, value))
						.collect(),
				),
		),
		McpTransport::Http { url, headers: list } => {
			acp::McpServer::Http(acp::McpServerHttp::new(server.name, url).headers(headers(list)))
		},
		McpTransport::Sse { url, headers: list } => {
			acp::McpServer::Sse(acp::McpServerSse::new(server.name, url).headers(headers(list)))
		},
	}
}

/// Runs `agent`'s chat in this pane until it ends; `agents` is the catalog
/// it was found in, `settings` hold its MCP servers.
fn run_chat(
	agent: Agent,
	agents: Vec<Agent>,
	chat: Chat,
	dirs: Dirs,
	path: OsString,
	settings: &AgentSettings,
) -> Exit {
	let cwd = match std::env::current_dir() {
		Ok(cwd) => cwd,
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"cli.acp_mod.tern_acp_no_working_directory",
					error = stencil_i18n::Arg::display(&error),
				)
			);
			return Exit::Quit(1);
		},
	};
	// A directory that isn't one is the CLI's to report.
	let cwd = match chat.cwd {
		Some(dir) => match cwd.join(dir) {
			dir if dir.is_dir() => dir,
			_ => return Exit::Passthrough,
		},
		None => cwd,
	};
	let in_pane = [PANE_ENV, PANE_SOCKET_ENV]
		.iter()
		.all(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
	let mut add_dirs: Vec<PathBuf> = chat.add_dirs.iter().map(|dir| cwd.join(dir)).collect();
	let start = chat.start;
	// A fork gets the folders of the chat it forked.
	if matches!(start, Start::Fork(_))
		&& let Some(token) = &chat.handoff
	{
		// Opening the fork whole, or without its folders, would be a
		// different fork than the one asked for.
		let Some(handoff) = fork::take(&dirs.cache, token) else {
			stencil_trace::errln!("{}", stencil_i18n::tr!("cli.acp_mod.handoff_gone"));
			return Exit::Quit(1);
		};
		for dir in handoff.dirs {
			if !add_dirs.contains(&dir) {
				add_dirs.push(dir);
			}
		}
	}
	let fork: Option<ForkHook> = in_pane.then(|| {
		let cache = dirs.cache.clone();
		Box::new(move |request: &ForkRequest<'_>| fork::fork_pane(&cache, request)) as _
	});
	let mcp_servers = mcp_servers(settings, &agent.id);
	// An agent that never calls the host's file and terminal tools (Pi) gets
	// none advertised, whatever the setting says.
	let host_tools = agent.host_tools && host_tools(settings, &agent.id);
	// The chat creates it when it first writes there.
	let state_dir =
		crate::daemon::state_dir().map_or_else(|| dirs.cache.join("state"), |dir| dir.join("acp"));
	tracing::info!(
		agent = %agent.id,
		start = ?start,
		mcp_servers = mcp_servers.len(),
		host_tools,
		"acp chat starting"
	);
	tern_acpchat::run(Launch {
		agent,
		agents: agents.into_iter().filter(|agent| agent.available).collect(),
		omp: stencil_os::path::which("omp", &path, None).is_some(),
		cwd,
		start,
		model: chat.model,
		effort: chat.effort,
		mode: chat.mode,
		prompt: chat.prompt,
		dirs,
		path,
		fork,
		tern_version: crate::VERSION.to_owned(),
		exe: crate::exe().map(str::to_owned),
		mcp_servers,
		add_dirs,
		show_thinking: settings.show_claude_thinking,
		whats_new: settings.whats_new,
		host_tools,
		state_dir,
		forward: chat.forward,
	})
}

/// Whether Tern serves agent `id`'s file and terminal tools: unless
/// `settings` let it use its own.
fn host_tools(settings: &AgentSettings, id: &str) -> bool {
	!settings.own_tools.iter().any(|own| own == id)
}

/// The process's exit code for a chat's `code`.
fn exit_code(code: i32) -> ExitCode {
	u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from)
}

/// Becomes `target`: another agent's chat or omp, in this pane.
fn switch(target: Target) -> ExitCode {
	// The chat's session handle goes with it: the daemon must not reopen
	// this chat in place of what runs next.
	let mut stdout = std::io::stdout().lock();
	if let Err(error) = stdout
		.write_all(b"\x1b]1337;SetUserVar=tern_acp_session\x07")
		.and_then(|()| stdout.flush())
	{
		tracing::warn!(error = %error, "cannot clear the chat's session variable");
	}
	drop(stdout);
	match target {
		Target::Agent(id) => match std::env::current_exe() {
			Ok(exe) => exec::replace(Command::new(exe).arg("acp").arg(&id), "tern"),
			Err(error) => {
				stencil_trace::errln!(
					"{}",
					stencil_i18n::tr!(
						"cli.acp_mod.tern_acp_cannot_find_tern_itself",
						error = stencil_i18n::Arg::display(&error),
					)
				);
				ExitCode::FAILURE
			},
		},
		// The pane's own `PATH` and environment, as typing `omp` would.
		Target::Omp => passthrough("omp", &["--append-system-prompt", crate::omp::SYSTEM_NOTE]),
	}
}

/// Runs the real `cli` with `args` in place of this process: what typing it
/// would have run without Tern's wrapper.
fn passthrough(cli: &str, args: &[impl AsRef<OsStr>]) -> ExitCode {
	match exec::command(cli) {
		Ok(mut command) => exec::replace(command.args(args), cli),
		Err(code) => code,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tern_serves_tools_unless_the_agent_uses_its_own() {
		let settings = AgentSettings { own_tools: vec!["codex".into()], ..AgentSettings::default() };
		assert!(!host_tools(&settings, "codex"));
		assert!(host_tools(&settings, "claude"));
		assert!(host_tools(&AgentSettings::default(), "codex"));
	}

	#[test]
	fn placeholder_urls_are_checked_once_expanded() {
		let web = |name: &str, url: &str| McpServer {
			name:      name.into(),
			enabled:   true,
			agents:    Vec::new(),
			transport: McpTransport::Http { url: url.into(), headers: BTreeMap::new() },
		};
		let settings = AgentSettings {
			mcp: vec![
				web("set", "${SET_URL}"),
				web("unset", "${UNSET_URL}"),
				web("bare", "$BARE_HOST"),
				web("plain", "https://mcp.example.com"),
			],
			..AgentSettings::default()
		};
		let var = |key: &str| match key {
			"SET_URL" => Some(String::from("https://set.example.com/mcp")),
			"BARE_HOST" => Some(String::from("bare.example.com")),
			_ => None,
		};
		let urls: Vec<serde_json::Value> = expanded_mcp_servers(&settings, "claude", &var)
			.into_iter()
			.map(|server| serde_json::to_value(server).unwrap()["url"].clone())
			.collect();
		assert_eq!(urls, ["https://set.example.com/mcp", "https://mcp.example.com"]);
	}

	#[test]
	fn the_feedback_server_waits_to_be_turned_on_and_finds_its_window() {
		let var = |key: &str| (key == PANE_ENV).then(|| String::from("7"));
		let server = |settings: &AgentSettings| feedback_server(settings, "codex", "/bin/tern", &var);
		assert_eq!(server(&AgentSettings::default()), None);

		let mut on = AgentSettings { feedback_mcp: Some(true), ..AgentSettings::default() };
		let tern = server(&on).expect("on");
		assert_eq!(tern.transport, McpTransport::Stdio {
			command: "/bin/tern".into(),
			args:    vec!["mcp".into()],
			env:     BTreeMap::from([(PANE_ENV.into(), "7".into())]),
		});

		// Two servers of one name: the user's own stays, for its agents.
		on.mcp = vec![McpServer { agents: vec!["codex".into()], ..tern }];
		assert_eq!(server(&on), None);
		assert!(feedback_server(&on, "claude", "/bin/tern", &var).is_some());
	}

	#[test]
	fn mcp_servers_become_acp_name_value_lists() {
		let stdio = McpServer {
			name:      "fs".into(),
			enabled:   true,
			agents:    Vec::new(),
			transport: McpTransport::Stdio {
				command: "/usr/bin/fs".into(),
				args:    vec!["--root".into(), "/srv".into()],
				env:     BTreeMap::from([("KEY".into(), "v".into())]),
			},
		};
		assert_eq!(
			serde_json::to_value(to_acp(stdio)).unwrap(),
			serde_json::json!({
				"name": "fs",
				"command": "/usr/bin/fs",
				"args": ["--root", "/srv"],
				"env": [{"name": "KEY", "value": "v"}],
			})
		);
		let http = McpServer {
			name:      "linear".into(),
			enabled:   true,
			agents:    Vec::new(),
			transport: McpTransport::Sse {
				url:     "https://mcp.linear.app/sse".into(),
				headers: BTreeMap::from([("Authorization".into(), "Bearer t".into())]),
			},
		};
		assert_eq!(
			serde_json::to_value(to_acp(http)).unwrap(),
			serde_json::json!({
				"type": "sse",
				"name": "linear",
				"url": "https://mcp.linear.app/sse",
				"headers": [{"name": "Authorization", "value": "Bearer t"}],
			})
		);
	}
}
