//! Pushing what the panes ask of their user to the phones that gave this
//! host a grant (see the [module docs](super#push)).
//!
//! - [`store`]: the grants, each with its sequence numbers and what was pushed
//!   per pane, kept in a private file beside the daemon's state.
//! - [`policy`]: what to push when, a pure function of how the panes changed,
//!   who looks, what was pushed and which phones' live surfaces tell it
//!   instead.
//! - [`live`]: a phone's live surface (a Live Activity, a Live Update) as the
//!   host keeps it current: what to post when, and the ids of the approvals a
//!   Lock Screen may answer.
//! - [`seal`]: a notification's text, which only the phone reads
//!   ([`crate::sealed`]: AES-256-GCM under the grant's key); a surface's is
//!   [`crate::activity`]'s.
//! - [`send`]: the thread posting to the gateways, with their answers back to
//!   the loop.
//! - [`poll`]: the threads collecting the answers given on the surfaces.
//!
//! The daemon's loop holds it all (`server/push.rs`): only the loop changes
//! the store.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

mod live;
mod policy;
mod poll;
mod seal;
mod send;
mod store;

use self::send::What;
pub(super) use self::{
	live::{ALERT_LIFE, Asks, Event, Post, Seen, Step, Surface, mint},
	policy::{Desk, Fact, Looker, Push, Watch, Watched, decide, falls_back, watch},
	poll::{Heard, Polled, Poller},
	send::{Carried, End, Message, Outcome, Sender, Told},
	store::{Grant, Store},
};
use crate::{
	activity,
	sealed::{self, SealError},
};

/// What a push is to the phone: the gateway's `kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Kind {
	/// A pane waits on its user.
	NeedsYou,
	/// A pane's program finished its turn.
	Finished,
	/// A pane's program failed and stopped.
	Failed,
	/// The pane's notification goes: what it said no longer holds.
	Clear,
}

impl Kind {
	/// Its name on the wire and in the sealed text's authenticated data.
	pub(super) const fn as_str(self) -> &'static str {
		match self {
			Self::NeedsYou => "needs-you",
			Self::Finished => "finished",
			Self::Failed => "failed",
			Self::Clear => "clear",
		}
	}

	/// How urgently the push service delivers it: a pane waiting on its
	/// user wakes the phone, the rest may wait for it.
	const fn priority(self) -> &'static str {
		match self {
			Self::NeedsYou => "high",
			Self::Finished | Self::Failed | Self::Clear => "normal",
		}
	}

	/// How long it is worth delivering: an hour for a pane that waits (and
	/// for taking its notification back), ten minutes for a turn's end.
	const fn ttl(self) -> Duration {
		match self {
			Self::NeedsYou | Self::Clear => Duration::from_hours(1),
			Self::Finished | Self::Failed => Duration::from_mins(10),
		}
	}
}

/// The id of pane `pane`'s notification on the phone of grant `grant`: the
/// grant tells that phone's hosts apart, and a later push of the same id
/// replaces the earlier notification.
pub(super) fn notification_id(grant: &str, pane: u64) -> String {
	format!("{grant}.pane-{pane}")
}

/// The id of grant `grant`'s live surface on its phone: its states are
/// sealed for it, and a newer one replaces an older one still waiting to
/// be posted.
pub(super) fn surface_id(grant: &str) -> String {
	format!("{grant}.activity")
}

/// The answer `sealed` holds when `grant`'s phone sealed it for this host
/// ([`activity::open_reply`]); `None` for anything else: the gateway only
/// carries it and may hand over what anybody posted.
pub(super) fn reply(grant: &Grant, sealed: &str) -> Option<activity::Reply> {
	activity::open_reply(sealed, &grant.key, &grant.grant)
}

/// What the payload `sealed` for notification `id` of grant `grant` says
/// when it opens as `kind` under `key`: what the phone reads.
#[cfg(test)]
pub(super) fn opened(
	key: &[u8; 32],
	grant: &str,
	id: &str,
	kind: Kind,
	sealed: &str,
) -> Option<serde_json::Value> {
	let plain = sealed::open(key, grant, id, kind.as_str(), sealed)?;
	serde_json::from_slice(&plain).ok()
}

/// `push` as the sender posts it for `grant` at `now`: its text, said by
/// host `host` at `at` (Unix seconds), sealed under the grant's key with a
/// fresh nonce.
///
/// # Errors
/// When the system gives no random nonce or the text cannot be sealed.
pub(super) fn message(
	grant: &Grant,
	push: &Push,
	host: &str,
	at: u64,
	now: Instant,
) -> Result<Message, SealError> {
	let id = notification_id(&grant.grant, push.pane);
	let text =
		seal::Text { seq: push.seq, at, host, pane: push.pane, title: &push.title, body: &push.body };
	let sealed = sealed::seal(
		&grant.key,
		&grant.grant,
		&id,
		push.kind.as_str(),
		&text.plain(),
		seal::MAX_SEALED,
	)?;
	Ok(Message {
		grant: grant.grant.clone(),
		url: grant.notify_url(),
		secret: grant.secret.clone(),
		id,
		what: What::Notify { kind: push.kind, sealed },
		expires: now + push.kind.ttl(),
	})
}

/// `post`, which carries `calls`, as the sender posts it for `grant`'s live
/// surface at `now`: its state, numbered `seq` and said by host `host` at
/// `at` (Unix seconds), with its text sealed under the grant's key
/// ([`activity::content`]).
///
/// # Errors
/// When the system gives no random nonce or the text cannot be sealed.
pub(super) fn surface_message(
	grant: &Grant,
	post: &Post,
	calls: Vec<Carried>,
	seq: u64,
	host: &str,
	at: u64,
	now: Instant,
) -> Result<Message, SealError> {
	let state = activity::content(&post.shown, host, at, seq, &grant.key, &grant.grant)?;
	Ok(Message {
		grant:   grant.grant.clone(),
		url:     grant.activity_url(),
		secret:  grant.secret.clone(),
		id:      surface_id(&grant.grant),
		what:    What::Surface {
			event: post.event,
			seq,
			state,
			alert: post.alert,
			urgent: post.urgent(),
			stale_s: live::STALE_S,
			dismiss_s: post.dismiss_s,
			calls,
		},
		expires: now + post.life(),
	})
}
