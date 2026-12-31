//! Several focused windows can receive the same completion request. Give
//! the window that typed into the pane one exchange with the widget, even
//! when a nearer viewer acknowledges it first.

use stencil_term::completion::{self, Reply};

use super::Pane;

/// A shell waiting for its list to open, then for a choice.
pub(super) struct Pending {
	pub(super) id:     u64,
	owner:             Option<u64>,
	pub(super) opened: bool,
	prefix:            String,
}

impl Pane {
	pub(super) fn completing(&mut self, request: completion::Request) {
		self.completion = Some(Pending {
			id:     request.id,
			owner:  self.typist,
			opened: false,
			prefix: request.prefix,
		});
	}

	/// Ignore other viewers, stale ids and repeated acks. Without a known
	/// typist (for example after scripted input), the first ack claims it.
	pub(super) fn accepts_completion(&mut self, from: u64, reply: Reply) -> bool {
		let Some(pending) = &mut self.completion else {
			return false;
		};
		if pending.owner.is_some_and(|owner| owner != from) {
			return false;
		}
		match reply {
			Reply::Ack(id) if id == pending.id && !pending.opened => {
				pending.owner = Some(from);
				pending.opened = true;
				true
			},
			Reply::Find(id) => id == pending.id && pending.opened,
			Reply::Finish(id) if id == pending.id && pending.opened => {
				self.completion = None;
				true
			},
			_ => false,
		}
	}

	/// Ends an open widget's wait, its word as it was.
	pub(super) fn end_completion(&mut self) {
		if let Some(pending) = self.completion.take_if(|p| p.opened) {
			self.input(&completion::dismiss(pending.id, &pending.prefix));
		}
	}

	/// After the ack the widget waits indefinitely. Dismiss with the
	/// original prefix when the viewer can no longer reply.
	pub(super) fn viewer_left(&mut self, from: u64) {
		if self.typist == Some(from) {
			self.typist = None;
		}
		if let Some(pending) = self.completion.take_if(|p| p.owner == Some(from))
			&& pending.opened
		{
			self.input(&completion::dismiss(pending.id, &pending.prefix));
		}
	}
}
