//! Tern's native chat for ACP agents.

use std::{ffi::OsString, path::PathBuf};

use stencil_acp::{Dirs, acp, catalog::Agent};

mod agy;
mod app;
mod composer;
mod config;
mod files;
mod history;
mod i18n;
mod model;
mod msg;
mod offer;
mod osc;
mod overlay;
/// The overlays the app opens.
mod overlays {
	pub mod ask;
	pub mod auth;
	pub mod completion;
	pub mod help;
	pub mod link;
	pub mod permission;
	pub mod picker;
	pub mod plan;
	pub mod roster;
	pub mod traffic;
}
mod paste;
mod picks;
mod prompt;
pub mod quota;
mod search;
mod sessions;
mod transcript;
mod view;

pub use app::run;
pub use offer::{Offer, offer};

/// What a fork asks the pane to open.
pub struct ForkRequest<'a> {
	/// The open session's id (the one announced in `tern_acp_session`).
	pub session:  &'a str,
	/// The chat's additional directories as they are now (loading a session
	/// can change them), which the copy gets too.
	pub add_dirs: &'a [PathBuf],
}

/// Splits the pane into a copy of a chat, as `request` says; an error says
/// why it couldn't (the folders couldn't be handed over, the daemon
/// refused), and no pane opens.
pub type ForkHook = Box<dyn Fn(&ForkRequest<'_>) -> Result<(), String>>;

/// Everything [`run`] needs to open one agent's chat.
pub struct Launch {
	/// The agent to chat with.
	pub agent:         Agent,
	/// The available agents, for the switcher.
	pub agents:        Vec<Agent>,
	/// Whether omp was found: the switcher offers it.
	pub omp:           bool,
	/// The session's working directory.
	pub cwd:           PathBuf,
	/// Which session to open.
	pub start:         Start,
	/// A model to select once the session exists.
	pub model:         Option<String>,
	/// A reasoning effort (thought level) to select once the session exists.
	pub effort:        Option<String>,
	/// A mode to select once the session exists.
	pub mode:          Option<String>,
	/// A first prompt to send.
	pub prompt:        Option<String>,
	/// Where agents are installed and cached.
	pub dirs:          Dirs,
	/// The `PATH` agents and their runners are found on.
	pub path:          OsString,
	/// Splits the pane into a copy of this chat (`/fork`); `None` outside a
	/// daemon pane.
	pub fork:          Option<ForkHook>,
	/// Tern's version, for `clientInfo`.
	pub tern_version:  String,
	/// The program that runs this Tern from a console (`tern::exe`: on
	/// Windows the `tern.com` launcher, which shells wait for and hand their
	/// console), named by the chat's resume reports (OSC 7577); `None`:
	/// `tern` on the `PATH`.
	pub exe:           Option<String>,
	/// The MCP servers every session gets (`mcpServers`), already filtered
	/// to this agent and `${VAR}`-expanded; HTTP and SSE ones go only to an
	/// agent whose `mcpCapabilities` takes them.
	pub mcp_servers:   Vec<acp::McpServer>,
	/// Absolute directories sessions may reach besides `cwd`
	/// (`additionalDirectories`), sent when the agent advertises
	/// `sessionCapabilities.additionalDirectories`.
	pub add_dirs:      Vec<PathBuf>,
	/// Whether Claude's sessions ask it to show its (summarized) thinking.
	pub show_thinking: bool,
	/// Whether a new chat shows the agent's release notes once after it was
	/// updated (`/changelog` shows them either way).
	pub whats_new:     bool,
	/// Whether Tern serves the agent's file reads, writes and terminals
	/// (`clientCapabilities.fs` and `terminal`); off, the agent uses its own.
	pub host_tools:    bool,
	/// Where the chat keeps its own state (prompt history, session index,
	/// exported logs, the agents' last seen versions, the models last picked);
	/// created when first written.
	pub state_dir:     PathBuf,
	/// What the agent gets beyond what ACP sets, as typed with its CLI.
	pub forward:       Forward,
}

/// What a chat hands its agent as the agent's CLI was typed with it, for
/// what ACP has no request for: Antigravity's and Copilot's permission
/// flags, Claude Code's CLI flags, Codex's config overrides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Forward {
	/// Arguments after the agent's own (`agy acp --sandbox`).
	pub args:   Vec<String>,
	/// Those of `args` the chat's resume report (OSC 7577) keeps for when
	/// Tern reopens it. The daemon saves them, so none holds a credential.
	pub resume: Vec<String>,
	/// Environment on top of the process's (Codex's `CODEX_CONFIG`).
	pub env:    Vec<(String, String)>,
	/// `_meta` every session request carries, merged with the chat's own
	/// (Claude Code's `claudeCode.options.extraArgs` and `systemPrompt`).
	pub meta:   acp::Meta,
}

/// Which session a chat opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
	/// A new one.
	New,
	/// This one, by id.
	Resume(String),
	/// A copy of this one, by id.
	Fork(String),
	/// The newest one in the working directory.
	Continue,
	/// One the user picks from a list, searching for this text when given
	/// (a session's name).
	Pick(Option<String>),
}

/// How a chat ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
	/// The user quit; the process exits with this code.
	Quit(i32),
	/// The terminal doesn't speak TSP.
	NoTsp,
	/// The user asked for the agent's own interface.
	Passthrough,
	/// The user switched to another agent.
	Switch(Target),
}

/// What a switch opens instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
	/// An ACP agent, by id.
	Agent(String),
	/// omp, through its own native path.
	Omp,
}
