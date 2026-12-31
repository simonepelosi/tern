//! A UI-free Agent Client Protocol (ACP) client.
//!
//! ACP agents (Claude Code and Codex through their adapters, Copilot and
//! Antigravity themselves, the user's own) run as child processes that speak
//! JSON-RPC, one JSON object per line, over stdin and stdout.
//! [`Client::spawn`] starts one; [`Client::request`] and [`Client::notify`]
//! talk to it; and [`Client::poll`], called whenever the [`Wake`] fires,
//! turns what it said into [`Event`]s while serving its file and terminal
//! requests itself ([`host`]).
//!
//! A chat goes `initialize` (protocol version and capabilities) →
//! `session/new` (or `session/load` / `session/resume`) → `session/prompt`,
//! whose turn streams [`Event::Update`]s, may ask [`Event::Permission`],
//! and ends with the prompt's [`Event::Answer`]. Method names and message
//! types come from the schema crate, re-exported as [`acp`]
//! (`acp::AGENT_METHOD_NAMES`).
//!
//! Vendor extensions agents speak beyond the schema (the Claude and Codex
//! adapters' steering, account status, quota, rate limits and subagents;
//! Cursor's `cursor/*` methods; the legacy `models` picker; API-key sign-in;
//! Qwen and fast-agent metadata) are in [`ext`]. Agent requests and
//! notifications this client doesn't type reach the app as
//! [`Event::Request`] (which it must answer) and [`Event::Notification`].
//!
//! The connection records the JSON-RPC traffic both ways, secrets redacted
//! ([`traffic`], [`Client::traffic_since`], [`Client::watch_traffic`]);
//! `TERN_ACP_LOG=/path` also appends it to that file.
//!
//! The rest finds agents ([`catalog`], [`registry`]), installs their
//! adapters ([`install`]), builds their commands ([`launch`]) and reads
//! their release notes ([`news`]).

use std::path::PathBuf;

pub mod catalog;
pub mod client;
pub mod ext;
pub mod host;
mod i18n;
pub mod install;
pub mod launch;
pub mod news;
pub mod registry;
pub mod rpc;
pub mod traffic;

pub use agent_client_protocol_schema::{ProtocolVersion, v1 as acp};
pub use client::{Client, Event};
pub use host::HostTools;
pub use rpc::{RpcError, SpawnError};

/// Where the app keeps agents and what it caches about them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
	/// Installed adapters, one directory per agent id.
	pub agents: PathBuf,
	/// The registry and its icons, and the agents' release notes.
	pub cache:  PathBuf,
}
