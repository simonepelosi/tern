//! Forking an omp or ACP chat into a block of its own: the JSON script
//! protocol's fork op ([`json::Fork`]), which the chat's `/fork` sends from
//! a Tern pane. The daemon splits the chat's block in its window's
//! structure (or opens a tab of its own right after the block's, held to
//! that tab's ceilings, when the op says `"tab":true`), starts the new block
//! running that chat again on a fork of the session it reported
//! ([`Reopen::Fork`]: its agent command relaunched with
//! `--fork`, else a login shell typed `omp --fork FILE` or `tern acp --fork
//! AGENT:SESSION`: the block's own, or this host's when the block runs its
//! chat with no shell around it, as a restore of the command the chat
//! reported does; with `--handoff TOKEN` when an ACP chat's op names the
//! handoff it left), focuses it and publishes the structure as a script's
//! split would, so every window of the block's key adopts it at once. The
//! chat that asked stays on its own session.

use super::{
	Daemon, Note, Spawn, SpawnContext,
	json::{self, ForkError, Forked},
	state::{self, Handle, Opening, Reopen},
};
use crate::{
	layout::Axis,
	profile,
	program::Program,
	session::attach::{SavedPane, Structure},
};

impl Daemon {
	/// Answers client `from`'s fork op `id`; a client that said no hello
	/// yet is dropped.
	pub(super) fn fork(&mut self, from: u64, id: u64, op: Result<json::Fork, String>) {
		match self.clients.get(&from) {
			None => return,
			Some(client) if !client.conn.ready => {
				tracing::warn!(id = from, "daemon request before hello");
				self.note(Note::Gone(from));
				return;
			},
			Some(_) => {},
		}
		let _span = tracing::debug_span!("pane_fork", client = from).entered();
		let answer = op
			.map_err(ForkError::Invalid)
			.and_then(|op| self.fork_block(from, op));
		if let Err(error) = &answer {
			tracing::debug!(?error, "fork refused");
		}
		let Some(client) = self.clients.get(&from) else {
			return;
		};
		match super::wire::frame(&json::fork_answer(id, &answer)) {
			Ok(frame) => {
				let _ = client.conn.tx.send(frame);
			},
			Err(error) => tracing::warn!(%error, "cannot frame a fork answer"),
		}
	}

	/// Forks block `op.block`'s chat into a new block beside it, or into a
	/// tab of its own right after its tab ([`json::Fork::tab`]), started for
	/// client `from`; where the new block went.
	fn fork_block(&mut self, from: u64, op: json::Fork) -> Result<Forked, ForkError> {
		let block = op.block;
		let source = self.panes.get(&block).ok_or(ForkError::NotFound(block))?;
		let dir = source.dir().to_string_lossy();
		let handle = source
			.handles
			.handle
			.as_ref()
			.filter(|handle| handle.exists(state::Flavor::of(&source.program), &dir))
			.ok_or(ForkError::NotAgent(block))?;
		let handoff = op
			.handoff
			.as_deref()
			.map(|token| {
				state::handoff_token(token)
					.ok_or_else(|| ForkError::Invalid(format!("{token:?} is no handoff token")))
			})
			.transpose()?
			// Only a `tern acp` chat takes one.
			.filter(|_| matches!(handle, Handle::Acp(_)));
		let filter = |opening: Opening<'_>| {
			let line = source.running.as_ref().map(|(line, _)| line.as_str());
			self.filter_reopen(block, &dir, &source.program, line, opening)
		};
		let (program, args, typed) = if let Some(mut args) =
			state::relaunch(&source.program, &source.args, &dir, Some(handle), Reopen::Fork, filter)
		{
			if let Some(token) = handoff
				&& let Some(at) = args.iter().position(|arg| arg == "-c")
				&& let Some(command) = args.get_mut(at + 1)
			{
				state::hand_over(command, token);
			}
			(source.program.clone(), args, None)
		} else {
			// A wsl.exe with options of its own (`-d Debian -u me`) reads the
			// session in that distribution; the fork's login would start in the
			// default one.
			if state::Flavor::of(&source.program) == Some(state::Flavor::Wsl)
				&& !source.args.is_empty()
				&& !source
					.args
					.starts_with(&profile::command_args(&source.program, ""))
			{
				return Err(ForkError::Unsupported("Tern cannot hand a session to this shell"));
			}
			// This host's shell by name: the daemon starts its Shell setting's
			// (nu, say) where the login shell may be another, and the line is
			// quoted for the shell that reads it.
			let shell = match typed_into(&source.program) {
				"" => crate::settings::Settings::load().shell_program(),
				shell => shell.to_owned(),
			};
			let args = profile::login_args(&shell);
			let mut typed =
				state::typed_reopen(&shell, &args, &dir, Some(handle), Reopen::Fork, filter)
					.ok_or(ForkError::Unsupported("Tern cannot hand a session to this shell"))?;
			if let Some(token) = handoff {
				state::hand_over(&mut typed, token);
			}
			(shell, args, Some(typed))
		};
		let window = source.window.clone();
		let mut structure: Structure = self
			.windows
			.layouts
			.get(&window)
			.and_then(|json| serde_json::from_str(json).ok())
			.ok_or(ForkError::NotFound(block))?;
		let shown = structure
			.panes
			.iter()
			.find(|p| p.id == block)
			.cloned()
			.ok_or(ForkError::NotFound(block))?;
		let at = structure.tab_of(block).ok_or(ForkError::NotFound(block))?;
		let client = self
			.clients
			.get_mut(&from)
			.ok_or_else(|| ForkError::Failed(String::from("the script is gone")))?;
		// The new block and its split, or its tab.
		let (pane, node) = (client.key.next_id, client.key.next_id + 1);
		client.key.next_id += 2;
		let cwd = source.dir().to_path_buf();
		let fork = SavedPane {
			id: pane,
			cwd: cwd.clone(),
			// A login shell the fork is typed into runs no agent command.
			command: if typed.is_none() {
				shown.command.clone()
			} else {
				None
			},
			restored: false,
			note: None,
			// A fork's success is its own: it ends no session.
			end_on_success: false,
			..shown
		};
		// Its half of the block, or a tab the block's size, until its windows
		// lay it out.
		let (cols, rows) = (source.term.screen().cols(), source.term.screen().rows());
		let (tab, (cols, rows), limits) = if op.tab {
			let limits = structure.tabs[at].limits.of_tab(node);
			structure.open_tab_after(at, node, fork);
			(Some(node), (cols, rows), limits)
		} else {
			let axis = op.dir.axis();
			// `block` is in a tab, so only a picture in picture fails to split.
			if !structure.split(block, fork, node, axis) {
				return Err(ForkError::Unsupported(
					"a picture in picture does not split; dock it first",
				));
			}
			let size = match axis {
				Axis::Row => ((cols / 2).max(1), rows),
				Axis::Column => (cols, (rows / 2).max(1)),
			};
			// The fork shares its source's tab, and so its sandbox.
			(None, size, source.limits)
		};
		structure.focus(pane);
		let json = serde_json::to_string(&structure).map_err(|e| ForkError::Failed(e.to_string()))?;
		let spawn = Spawn {
			pane,
			cwd: cwd.to_string_lossy().into_owned(),
			program,
			args,
			cols,
			rows,
			theme: None,
			keep_open: false,
			// Its source's style, unless a window said since that the user
			// turned the native prompt off.
			prompt: source.prompt.filter(|_| self.defaults.looks.native_prompt),
			plugin: None,
			limits,
			reopens: None,
			folder_of: None,
		};
		let identity = source.identity.clone();
		let session_env = source.session_env.clone();
		self
			.start_with(&spawn, identity, window.clone(), SpawnContext {
				session_env: session_env.as_deref(),
				..SpawnContext::default()
			})
			.map_err(ForkError::Failed)?;
		if let Some(p) = self.panes.get_mut(&pane)
			&& let Some(line) = typed
		{
			p.type_line(line);
		}
		self.started(pane, from, None, 0);
		self.relay_layout(from, window, json);
		Ok(Forked { block: pane, tab })
	}
}

/// The login shell a fork of a block running `program` is typed into: that
/// shell, or this host's (empty) when `program` is no shell but the chat
/// itself, as a restore runs the command the chat reported
/// (`omp --restore FILE`), so there is no shell of its own to reuse, or is
/// cmd.exe, which can't be handed a session.
fn typed_into(program: &str) -> &str {
	let name = profile::shell_name(program);
	if state::Flavor::of(program).is_none()
		&& (name == "cmd" || Program::named(&name) != Program::Shell)
	{
		""
	} else {
		program
	}
}

#[cfg(test)]
mod tests {
	use super::typed_into;

	#[test]
	fn a_chat_restored_without_its_shell_forks_into_the_hosts() {
		assert_eq!(typed_into(r"C:\Users\me\.bun\bin\omp.exe"), "");
		assert_eq!(typed_into("/usr/local/bin/omp"), "");
		assert_eq!(typed_into(r"C:\Windows\System32\cmd.exe"), "");
		// A shell, known or not, stays: one Tern can't type into refuses.
		let pwsh = r"C:\Program Files\PowerShell\7\pwsh.exe";
		assert_eq!(typed_into(pwsh), pwsh);
		assert_eq!(typed_into("/bin/zsh"), "/bin/zsh");
		assert_eq!(typed_into("/usr/bin/xonsh"), "/usr/bin/xonsh");
		assert_eq!(typed_into(r"C:\Windows\System32\wsl.exe"), r"C:\Windows\System32\wsl.exe");
	}
}
