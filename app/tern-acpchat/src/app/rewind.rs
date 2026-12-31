//! Rewinding the chat to a prompt (a user card's Edit, Esc Esc): the chat
//! goes on from right before it, the prompt's text back in the composer to
//! edit and send again.

use stencil_acp::ext;

use super::App;
use crate::{model::Tone, transcript::Rewind};

impl App {
	/// Prefer a copy the agent cuts right before the prompt: it keeps all the
	/// agent knew then. A whole-session fork would leak later turns into the
	/// edited conversation, so otherwise start fresh, the next prompt bringing
	/// what the chat knows of the earlier ones.
	pub(super) fn rewind(&mut self, entry: usize) {
		let Some(text) = self.transcript.user_text(entry).map(str::to_owned) else {
			return;
		};
		if self.prompts.turn.is_some() {
			self
				.transcript
				.notice(Tone::Info, stencil_i18n::tr!("app_rewind.stop_the_turn_first").into_owned());
			return;
		}
		let forks = self.agent.can_fork() && self.agent.caps().is_some_and(|c| c.load_session);
		let cut = self
			.launch
			.agent
			.launch
			.cut()
			.or_else(|| self.agent.init.as_ref().and_then(ext::cut));
		match self.transcript.rewind_point(entry, forks, cut) {
			Some(Rewind::Start) => self.new_session_with_prefix(0),
			Some(Rewind::WithContext(keep)) => self.new_session_with_prefix(keep),
			Some(Rewind::At(fork)) => {
				let Some(id) = self.session.id.clone() else {
					return;
				};
				self.fork_session(id, Some((&fork, entry)));
			},
			None => return,
		}
		self.draft.composer.set(text, None);
	}
}
