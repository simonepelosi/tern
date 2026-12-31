//! Reopening a block, closed with its tab or running still: a pane a window
//! closes ([`Request::Kill`]) while its program runs is kept, the newest
//! [`KEPT`] ([`Daemon::keep_closed`]), and a [`Spawn::reopens`] naming it,
//! or naming the very pane it restarts ([`Request::RestartPane`]), starts
//! the new block as a restart would bring it back
//! ([`Daemon::restart_plan`]): the omp or `tern acp` chat it ran resumed, a
//! program's OSC 7577 resume command, or a shell typed the restartable
//! command it was running (an editor, `claude`). A block that would bring
//! back nothing starts its program afresh, as a new block does: an agent
//! block never comes back as a login shell.

use super::*;

/// How many closed panes are kept, the oldest going first: enough for the
/// blocks of every closed tab a window offers to reopen.
const KEPT: usize = 64;

impl Daemon {
	/// Keeps pane `pane`, which a window closed while its program `p` ran,
	/// for a [`Spawn::reopens`]: what it runs ([`Self::running_state`]).
	pub(super) fn keep_closed(&mut self, pane: u64, p: &Pane) {
		let Some(state) = Self::running_state(pane, p) else {
			return;
		};
		if self.closed.len() == KEPT {
			self.closed.pop_front();
		}
		self.closed.push_back(state);
	}

	/// What pane `p` runs, or would once awake, without its screen. `None`
	/// for a plugin block and a pane whose program ended: they have nothing
	/// to bring back.
	fn running_state(pane: u64, p: &Pane) -> Option<PaneState> {
		if p.exited.is_some() || p.plugin.is_some() {
			return None;
		}
		let asleep = match &p.sleep {
			Sleep::Hibernating(h) => Some(&h.cold),
			_ => p.frozen(),
		};
		Some(match asleep {
			Some(h) => Self::wake_state(pane, p, &h.meta, Bytes::new(), Bytes::new()),
			None => Self::pane_state(pane, p, Bytes::new(), Bytes::new()),
		})
	}

	/// Starts `spawn` for `identity` in window key `window` as
	/// [`Self::start`] does, or, when it reopens a pane this daemon runs or
	/// keeps ([`Spawn::reopens`]), as a restart would bring that pane back,
	/// at `spawn`'s size with its looks and limits.
	///
	/// # Errors
	/// As [`Self::start`].
	pub(super) fn start_reopened(
		&mut self,
		spawn: &Spawn,
		identity: Identity,
		window: String,
		session_env: Option<&[(String, String)]>,
	) -> Result<(), String> {
		let Some(mut reopened) = self.take_reopened(spawn) else {
			return self.start_with(spawn, identity, window, SpawnContext {
				session_env,
				..SpawnContext::default()
			});
		};
		// The plugins' `reopen` filters and its resume file name the new block.
		reopened.pane = spawn.pane;
		let restart = self.restart_plan(&reopened, reopened.command.is_some());
		let agent = reopened.args.iter().any(|a| a == "-c");
		let resumes = restart.relaunched
			|| (!agent && (restart.typed.is_some() || restart.resume_file.is_some()));
		tracing::debug!(pane = spawn.pane, reopens = spawn.reopens, resumes, "pane reopened");
		if !resumes {
			if let Some(path) = restart.resume_file {
				let _ = std::fs::remove_file(path);
			}
			return self.start_with(spawn, identity, window, SpawnContext {
				session_env,
				..SpawnContext::default()
			});
		}
		self.start_restart(spawn.clone(), restart, identity, window, session_env, None)
	}

	/// The pane `spawn` reopens: the one it restarts, as it runs now, or a
	/// closed one, taken from those kept ([`Self::keep_closed`]). `None`
	/// when it has nothing to bring back or is not kept (never, gone past
	/// [`KEPT`], or reopened already).
	fn take_reopened(&mut self, spawn: &Spawn) -> Option<PaneState> {
		let id = spawn.reopens?;
		if id == spawn.pane
			&& let Some(p) = self.panes.get(&id)
		{
			return Self::running_state(id, p);
		}
		let at = self.closed.iter().position(|p| p.pane == id)?;
		self.closed.remove(at)
	}
}
