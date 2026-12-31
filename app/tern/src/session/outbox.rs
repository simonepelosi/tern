//! What the session queues for the view to take: toasts, clipboard
//! writes, completions and the requests daemons relayed ([`Outbox`]).

use super::*;

/// Text copied for the view to put on the clipboard, with the HTML and
/// custom flavors a program offered beside it (an OSC 5522 write: omp's
/// prompt with its structured atoms and inline images).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clip {
	/// The plain text.
	pub text:   String,
	/// The HTML flavor, if the program offered one.
	pub html:   Option<String>,
	/// Custom clipboard flavors (platform type name, raw bytes).
	pub custom: Vec<(String, Vec<u8>)>,
}

/// What the session queued for the view to take, oldest first.
pub struct Outbox {
	/// Toasts to show, oldest first ([`Self::take_toasts`]).
	pub(super) toasts:         Vec<Toast>,
	/// Commit metadata keyed by the toast's position in `toasts`.
	pub(super) commit_toasts:
		Vec<(usize, stencil_git::repos::Place, stencil_git::ops::CommitOutcome)>,
	/// What a program (or a view, [`Self::copy`]) copied for the view to put
	/// on the clipboard ([`Self::take_clipboard`]).
	pub(super) clipboard:      Option<Clip>,
	/// Text a program copied (OSC 52) for the view to make the primary
	/// selection (Linux, [`Self::take_primary`]).
	pub(super) primary:        Option<String>,
	/// Text programs asked to copy under [`Permission::Ask`], by pane and
	/// target, oldest first, for the view to confirm
	/// ([`Self::take_copy_asks`]).
	pub(super) copy_asks:      Vec<(u64, ClipboardTarget, Clip)>,
	/// Completion requests and prompt changes for the view, oldest first
	/// ([`Self::take_completions`]).
	pub(super) completions:    Vec<Completing>,
	/// Browser automation ops the daemons relayed, oldest first, for the
	/// view to run ([`Self::take_browser_calls`]).
	pub(super) browser_calls:  Vec<web::BrowserCall>,
	/// `tern open` requests the daemons relayed, by host, oldest first, for
	/// the view to run ([`Self::take_relayed_opens`]).
	#[cfg(native)]
	pub(super) relayed_opens:  Vec<(hosts::HostId, crate::daemon::open::Incoming)>,
	/// This machine's daemon asked for a restart since the view last
	/// looked ([`Self::take_relaunch`]).
	#[cfg(native)]
	pub(super) relaunch:       bool,
	/// This machine's daemon said it stops for its user since the view last
	/// looked ([`Self::take_quit`]).
	#[cfg(native)]
	pub(super) quit:           bool,
	/// What the tray asked this window to show since the view last looked
	/// ([`Self::take_shows`]).
	#[cfg(native)]
	pub(super) shows:          Vec<crate::daemon::wire::Show>,
	/// Remote hosts whose own settings say they update automatically, as
	/// their first answer since attaching said
	/// ([`Self::take_auto_updates`]).
	pub(super) auto_updates:   Vec<hosts::HostId>,
	/// Canvas actions window Lua sent with `cx.session:event`, delivered
	/// like clicks once the call returns ([`crate::plugins::poll`]), with
	/// the canvas as the sender left it (`None`: nothing readable yet).
	#[cfg(native)]
	pub(super) canvas_actions:
		Vec<(u64, serde_json::Value, Option<tern_plugins::block::canvas::Canvas>)>,
	/// What host plugins asked of the window (toasts, opens, copies), with
	/// the pane they came from when known, oldest first
	/// ([`Self::take_plugin_effects`]).
	pub(super) plugin_effects: Vec<(Option<u64>, tern_plugins::effect::Effect)>,
	/// This machine's daemon broadcast its plugin catalog: the window's
	/// plugins reload too, the one named or all when empty
	/// ([`Self::take_window_reload`]).
	pub(super) window_reload:  Option<String>,
	/// Files `media` nodes named since the last [`Self::take_named_media`],
	/// with their pane, oldest first.
	pub(super) named_media:    Vec<(u64, stencil_term::NamedMedia)>,
	/// Hosts whose daemon client was attached afresh, oldest first
	/// ([`Self::take_reattached`]).
	pub(super) reattached:     Vec<hosts::HostId>,
	/// Slots vacated even if another host took them before the next render.
	pub(super) removed_hosts:  Vec<hosts::HostId>,
}

/// A toast the view shows next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
	/// Kind.
	pub level: ToastLevel,
	/// Headline.
	pub text:  String,
	/// Detail.
	pub sub:   String,
	/// The pane it is about: clicking the toast focuses it.
	pub pane:  Option<u64>,
}

/// Shell completion traffic for the window's popover
/// ([`crate::view::complete`], [`stencil_term::completion`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Completing {
	/// The focused pane's shell asked, and the request was acked.
	Asked {
		/// The pane.
		pane:    u64,
		/// Its candidates.
		request: stencil_term::completion::Request,
	},
	/// Pane `.0`'s shell moved on (a command started or finished): its
	/// completion widget is gone, so an open popover closes unanswered.
	Moved(u64),
	/// Pane `pane`'s widget for request `id` stopped waiting on its own
	/// (input reached it): a popover showing that request closes unanswered.
	Ended {
		/// The pane.
		pane: u64,
		/// The request.
		id:   u64,
	},
	/// Pane `pane`'s widget answered the popover's filter with the
	/// candidates it matches.
	Found {
		/// The pane.
		pane:  u64,
		/// The candidates, for request `found.id`.
		found: stencil_term::completion::Found,
	},
}

impl Outbox {
	/// Queues `toast` for the view to show after the ones already queued.
	pub fn toast(&mut self, toast: Toast) {
		self.toasts.push(toast);
	}

	/// Queues `toasts` in order, after the ones already queued.
	pub fn toast_all(&mut self, toasts: impl IntoIterator<Item = Toast>) {
		self.toasts.extend(toasts);
	}

	/// How many toasts wait for the view: a call that changes it queued
	/// some, so the window renders to show them.
	pub const fn toasts_queued(&self) -> usize {
		self.toasts.len()
	}

	/// The toasts queued since the last call, oldest first: the view shows
	/// each.
	pub fn take_toasts(&mut self) -> Vec<Toast> {
		self.commit_toasts.clear();
		std::mem::take(&mut self.toasts)
	}

	/// Takes a worktree's oldest commit toast so its composer can replace it.
	pub fn take_commit_toast(
		&mut self,
		place: &stencil_git::repos::Place,
	) -> Option<stencil_git::ops::CommitOutcome> {
		let index = self
			.commit_toasts
			.iter()
			.position(|(_, root, _)| root == place)?;
		let (at, _, commit) = self.commit_toasts.remove(index);
		self.toasts.remove(at);
		for (next, ..) in &mut self.commit_toasts[index..] {
			*next -= 1;
		}
		Some(commit)
	}

	/// Puts `text` on the clipboard when the view next takes it, replacing
	/// text not yet taken.
	pub fn copy(&mut self, text: String) {
		self.clipboard = Some(Clip { text, html: None, custom: Vec::new() });
	}

	/// What was copied since the last call, if anything, for the view to put
	/// on the clipboard.
	pub const fn take_clipboard(&mut self) -> Option<Clip> {
		self.clipboard.take()
	}

	/// The text a program copied to the primary selection since the last
	/// call, if any, for the view to set it (Linux).
	pub const fn take_primary(&mut self) -> Option<String> {
		self.primary.take()
	}

	/// The copies programs asked for under [`Permission::Ask`] since the last
	/// call, by pane and target, oldest first, for the view to confirm.
	pub fn take_copy_asks(&mut self) -> Vec<(u64, ClipboardTarget, Clip)> {
		std::mem::take(&mut self.copy_asks)
	}

	/// The completion traffic since the last call, oldest first, for the
	/// view's popover to apply.
	pub fn take_completions(&mut self) -> Vec<Completing> {
		std::mem::take(&mut self.completions)
	}

	/// The files `media` nodes named since the last call, with their pane,
	/// oldest first: [`crate::view::surface_media`] reads them right away
	/// (in panes out of sight too), so they show as they were when named.
	pub fn take_named_media(&mut self) -> Vec<(u64, stencil_term::NamedMedia)> {
		std::mem::take(&mut self.named_media)
	}

	/// The `tern open` requests the daemons relayed since the last call,
	/// with the host each came from.
	#[cfg(native)]
	pub fn take_relayed_opens(&mut self) -> Vec<(hosts::HostId, crate::daemon::open::Incoming)> {
		std::mem::take(&mut self.relayed_opens)
	}

	/// Hosts whose daemon client was attached afresh since the last call:
	/// the window hands the new client to every session it keeps there.
	pub fn take_reattached(&mut self) -> Vec<hosts::HostId> {
		std::mem::take(&mut self.reattached)
	}

	/// Hosts removed from the window, not those reconnecting.
	pub(crate) fn take_removed_hosts(&mut self) -> Vec<hosts::HostId> {
		std::mem::take(&mut self.removed_hosts)
	}

	/// Remote hosts that update automatically (their own Update
	/// automatically on), each once per connection: the window updates them
	/// when they run an older Tern (`view::hosts::update::auto`).
	pub fn take_auto_updates(&mut self) -> Vec<hosts::HostId> {
		std::mem::take(&mut self.auto_updates)
	}

	/// The plugin this machine's daemon reloaded since the last call (empty:
	/// all of them; `None`: none): the window's plugins reload the same.
	pub const fn take_window_reload(&mut self) -> Option<String> {
		self.window_reload.take()
	}

	/// What host plugins asked of the window since the last call, with the
	/// pane each came from when known, oldest first.
	pub fn take_plugin_effects(&mut self) -> Vec<(Option<u64>, tern_plugins::effect::Effect)> {
		std::mem::take(&mut self.plugin_effects)
	}

	/// Whether a restart was asked since the last call: the view starts
	/// Tern again.
	#[cfg(native)]
	pub fn take_relaunch(&mut self) -> bool {
		std::mem::take(&mut self.relaunch)
	}

	/// Whether this machine's daemon said it stops for its user since the
	/// last call: the view quits Tern, keeping its sessions.
	#[cfg(native)]
	pub fn take_quit(&mut self) -> bool {
		std::mem::take(&mut self.quit)
	}

	/// What the tray asked this window to show since the last call, in
	/// order: the view shows each.
	#[cfg(native)]
	pub fn take_shows(&mut self) -> Vec<crate::daemon::wire::Show> {
		std::mem::take(&mut self.shows)
	}

	/// The browser ops relayed since the last call, oldest first.
	pub fn take_browser_calls(&mut self) -> Vec<BrowserCall> {
		std::mem::take(&mut self.browser_calls)
	}
}
