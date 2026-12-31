//! `tern acp --typed=<cli> ARGS…`: a typed agent CLI opens Tern's chat when
//! the chat can do what its arguments ask, else runs as typed.
//!
//! The CLI runs as typed (passthrough) when Settings › Agents keeps its own
//! interface, when it is no built-in agent's, when the terminal can't carry
//! TSP ([`no_tsp`]), when its arguments ask for something only it does
//! ([`grammar`]: `claude -p`, `codex exec`, subcommands, unknown flags),
//! when the agent can't start here, and when the chat says so.
//!
//! The question Settings › Agents › ACP chats asks is answered here too: the
//! first agent CLI typed in a pane asks once, in an alert over the pane
//! ([`tern_acpchat::offer`]), and saves the answer, so it is asked once
//! per machine, not once per shell.
//! The alert also offers Tern's feedback tool ([`crate::mcp`]), off unless
//! ticked.

mod grammar;

use std::{ffi::OsString, process::ExitCode};

use stencil_acp::catalog::{BUILTINS, Launch};
use tern_acpchat::{Exit, Forward, Offer, Start};

use super::Chat;
use crate::settings::Settings;

/// The agent and chat of the daemon's `tern acp FLAGS… --resume
/// AGENT:SESSION`; `None` without flags, or with any the chat didn't report
/// ([`Forward::resume`]): a prompt, another session, a credential.
pub(super) fn reopened(args: &[String]) -> Option<(String, Chat)> {
	let [flags @ .., option, target] = args else {
		return None;
	};
	if flags.is_empty() || option != "--resume" {
		return None;
	}
	let (agent, session) = target
		.split_once(':')
		.filter(|(_, session)| !session.is_empty())?;
	let kept = Chat {
		forward: Forward { args: flags.to_vec(), resume: flags.to_vec(), ..Forward::default() },
		..Chat::default()
	};
	(grammar::chat(agent, flags)? == kept)
		.then(|| (agent.to_owned(), Chat { start: Start::Resume(session.to_owned()), ..kept }))
}

/// Runs typed `cli` with `args`: its chat, or the CLI itself.
pub(super) fn run(cli: &str, args: &[String]) -> ExitCode {
	let passthrough = || super::passthrough(cli, args);
	if !BUILTINS.iter().any(|builtin| builtin.id == cli) || no_tsp(|key| std::env::var_os(key)) {
		return passthrough();
	}
	let mut settings = Settings::load();
	// A shell started before the question was answered still wraps the CLIs
	// after it is answered: `Some(false)` is the answer, `None` asks below.
	if settings.agents.auto_acp == Some(false) || settings.agents.keep_tui.iter().any(|id| id == cli)
	{
		return passthrough();
	}
	let Some(chat) = grammar::chat(cli, args) else {
		return passthrough();
	};
	let Some(dirs) = super::dirs() else {
		return passthrough();
	};
	let path = std::env::var_os("PATH").unwrap_or_default();
	let agents = super::detect(&settings, &dirs, &path);
	let Some(agent) = agents.iter().find(|agent| agent.id == cli).cloned() else {
		return passthrough();
	};
	if !agent.available {
		// An adapter's CLI is there; its runner isn't.
		if matches!(agent.launch, Launch::Npm { .. }) && agent.cli_path.is_some() {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"cli.acp_typed.tern_node_js_or_bun_is_needed",
					value_1 = stencil_i18n::Arg::display(&agent.name),
				)
			);
		}
		return passthrough();
	}
	// The first agent CLI typed asks once whether to open Tern's chat and
	// saves the answer. Dismissed, it runs nothing; a terminal that can't
	// show the alert runs the CLI without saving, so one that can asks later.
	if settings.agents.auto_acp.is_none() {
		match tern_acpchat::offer(&agent, settings.agents.drafts_feedback()) {
			Offer::Chat { feedback } => settings = answer(true, feedback),
			Offer::Own { feedback } => {
				answer(false, feedback);
				return passthrough();
			},
			Offer::Dismissed => return ExitCode::from(130),
			Offer::Unsupported => return passthrough(),
		}
	}
	match super::run_chat(agent, agents, chat, dirs, path, &settings.agents) {
		Exit::Quit(code) => super::exit_code(code),
		Exit::Switch(target) => super::switch(target),
		Exit::NoTsp | Exit::Passthrough => passthrough(),
	}
}

/// Saves the user's answer to whether typed agent CLIs open in Tern's chat
/// (`agents.auto_acp`) and whether agents may draft feedback
/// (`agents.feedback_mcp`), re-read so the file's other settings stand; the
/// settings with it.
fn answer(opens_chats: bool, feedback: bool) -> Settings {
	let mut settings = Settings::load();
	let previous = crate::settings::Preferences::from(&settings);
	settings.agents.auto_acp = Some(opens_chats);
	if feedback != settings.agents.drafts_feedback() {
		settings.agents.feedback_mcp = Some(feedback);
	}
	if let Err(error) = settings.save_now(previous) {
		tracing::warn!(error = %error, "cannot save the ACP chat answer");
	}
	settings
}

/// Whether the terminal can't carry TSP, by the environment `var` reads:
/// `TERN_TSP=0`, or inside tmux, screen or zellij.
pub(super) fn no_tsp(var: impl Fn(&str) -> Option<OsString>) -> bool {
	var("TERN_TSP").is_some_and(|value| value == "0")
		|| ["TMUX", "STY", "ZELLIJ"]
			.iter()
			.any(|key| var(key).is_some_and(|value| !value.is_empty()))
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use super::*;

	#[test]
	fn multiplexers_and_tern_tsp_0_keep_the_cli() {
		let env = |pairs: &[(&str, &str)]| {
			let vars: HashMap<String, OsString> = pairs
				.iter()
				.map(|&(key, value)| (key.to_owned(), value.into()))
				.collect();
			no_tsp(move |key| vars.get(key).cloned())
		};
		assert!(!env(&[]));
		assert!(!env(&[("TERN_TSP", "1"), ("TMUX", "")]));
		assert!(env(&[("TERN_TSP", "0")]));
		assert!(env(&[("TMUX", "/tmp/tmux-501/default,1,0")]));
		assert!(env(&[("ZELLIJ", "0")]));
	}
}
