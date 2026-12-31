//! The daemon's prompt engine ([`crate::session::prompt`]): it computes
//! the bars of the panes whose shells started with a native prompt, next to
//! their pseudoterminals (on a remote host, that host's files and
//! programs), and hands the values to each pane's authoritative screen and
//! to every window's mirror of it ([`Reply::PromptValues`]) — never as
//! bytes in the program's output. It also keeps each such pane's control
//! file, so its shell follows the config shown — a committed one or a
//! window's preview ([`Request::PromptPreview`](super::Request)) — from its
//! next prompt on.

use std::{path::PathBuf, sync::Arc};

use stencil_term::{PromptConfig, ShellState};

use super::{Daemon, Note, Reply};

/// The directory of the control files of the daemon on `socket`: beside
/// the socket, in its private directory. A Windows named pipe
/// (`\\.\pipe\tern-<user>`) has no directory beside it, where creating one
/// fails with os error 1314: the user's temporary directory holds it.
pub(super) fn control_dir(socket: &std::path::Path) -> PathBuf {
	#[cfg(windows)]
	if let Some(name) = socket.to_str().and_then(|s| s.strip_prefix(r"\\.\pipe\")) {
		return std::env::temp_dir().join(format!("{name}.prompt"));
	}
	let socket = std::path::absolute(socket).unwrap_or_else(|_| socket.to_path_buf());
	socket.with_extension("prompt")
}

impl Daemon {
	/// How native prompts look now: a window's preview while one is shown,
	/// else the config.
	pub(super) fn shown_prompt(&self) -> &PromptConfig {
		self
			.defaults
			.looks
			.preview
			.as_ref()
			.unwrap_or(&self.defaults.looks.prompt)
	}

	/// Starts computing pane `id`'s bar when its shell started with a
	/// native prompt: its screen and its control file take the config shown,
	/// and the engine its elements. A pane already tracked (a program
	/// restarted in place) starts afresh.
	pub(super) fn prompt_open(&mut self, id: u64) {
		let shown = self.shown_prompt().clone();
		let Some(pane) = self
			.panes
			.get_mut(&id)
			.filter(|p| p.exited.is_none() && p.prompt.is_some())
		else {
			return;
		};
		pane.term.screen_mut().set_prompt_config(shown.clone());
		let notes = Arc::clone(&self.notes);
		let cwd = pane.term.screen().cwd().unwrap_or(&pane.cwd);
		self.prompts.open(
			stencil_thread::Wake::new(move || {
				notes.send(Note::Prompt);
			}),
			id,
			&shown,
			cwd,
		);
		self.sync_prompt_timers(id);
	}

	/// Enables periodic prompt timers for pane `id` only while a window shows
	/// it and its prompt bar is up (not hidden or running a command).
	pub(super) fn sync_prompt_timers(&mut self, id: u64) {
		if !self.prompts.tracks(id) {
			return;
		}
		let active = !self.windows.unseen.contains_key(&id)
			&& self
				.panes
				.get(&id)
				.is_some_and(|p| p.term.screen().prompt_bar_up());
		self.prompts.set_timers_active(id, active);
	}

	/// Pane `id`'s directory changed, or (`state`) its shell reported its
	/// state, at a new prompt (`new_prompt`) or while one is up: the engine
	/// recomputes what that makes stale.
	pub(super) fn prompt_observe(&mut self, id: u64, state: Option<ShellState>, new_prompt: bool) {
		let Some(pane) = self.panes.get(&id) else {
			return;
		};
		let cwd = pane.term.screen().cwd().unwrap_or(&pane.cwd);
		self.prompts.observe(id, cwd, state, new_prompt);
		self.sync_prompt_timers(id);
	}

	/// The engine computed fresh values: each pane's screen takes them, and
	/// so does every window's mirror of it.
	pub(super) fn prompt_values(&mut self) {
		for (id, values) in self.prompts.drain() {
			let Some(pane) = self.panes.get_mut(&id) else {
				continue;
			};
			pane
				.term
				.screen_mut()
				.set_prompt_values(Arc::clone(&values));
			self.tell_pane(id, &Reply::PromptValues { pane: id, values });
		}
	}

	/// A window's prompt config ([`Request::PromptConfig`](super::Request)),
	/// ending any preview: every native prompt and those started from now
	/// on take it ([`Daemon::show_prompt`]), and so do panes restarted
	/// later.
	pub(super) fn set_prompt_config(&mut self, config: PromptConfig) {
		if self.defaults.looks.prompt == config && self.defaults.looks.preview.is_none() {
			return;
		}
		self.defaults.looks.prompt = config;
		self.defaults.looks.preview = None;
		let style = self.defaults.looks.prompt.style;
		for pane in self.panes.values_mut().filter(|p| p.prompt.is_some()) {
			pane.prompt = Some(style);
			pane.state_dirty = true;
		}
		self.saves.dirty = true;
		self.show_prompt();
	}

	/// A window's preview ([`Request::PromptPreview`](super::Request)):
	/// every native prompt shows it, or with `None` the config again.
	pub(super) fn set_prompt_preview(&mut self, preview: Option<PromptConfig>) {
		if self.defaults.looks.preview == preview {
			return;
		}
		self.defaults.looks.preview = preview;
		self.show_prompt();
	}

	/// Every native prompt shows [`Daemon::shown_prompt`]: its screen (whose
	/// bars re-render), its control file (its shell's next prompt), the
	/// engine's elements and every window's mirror ([`Reply::PromptConfig`]).
	fn show_prompt(&mut self) {
		tracing::debug!(
			style = self.shown_prompt().style.name(),
			preview = self.defaults.looks.preview.is_some(),
			"prompt shown"
		);
		let shown = self.shown_prompt().clone();
		let ids: Vec<u64> = self.prompts.panes().collect();
		for id in ids {
			let Some(pane) = self.panes.get_mut(&id) else {
				continue;
			};
			if *pane.term.screen().prompt_config() == shown {
				continue;
			}
			pane.term.screen_mut().set_prompt_config(shown.clone());
			self.prompts.set_config(id, &shown);
			self.tell_pane(id, &Reply::PromptConfig { pane: id, config: shown.clone() });
		}
	}
}
