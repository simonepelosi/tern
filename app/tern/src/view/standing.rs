//! A pane's standing: what it asks of you, and for how long.
//!
//! [`Group`] sorts panes by that, most pressing first: the sections of the
//! Agents widget's card ([`super::widgets`]). The parked-panes hand
//! ([`super::park`]) uses the same standings in its own order.
//! [`span`] tells how long a pane has been at it, or how long ago it stopped.

use jiff::Timestamp;
use stencil_i18n::tr;

use super::deck::Mark;
use crate::session::Pane;

/// What a pane asks of you, most pressing first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
	/// Its program waits on you.
	Waiting,
	/// It failed or exited failing, unseen.
	Failed,
	/// It works.
	Working,
	/// It finished a piece of work: its program still says so, seen or not,
	/// or it finished unseen.
	Done,
	/// It rests between turns (or its program ended).
	Idle,
}

impl Group {
	/// Every group, most pressing first.
	pub const ALL: [Self; 5] = [Self::Waiting, Self::Failed, Self::Working, Self::Done, Self::Idle];

	/// Pane `p`'s group: what its program says now, and what happened there
	/// unseen ([`Mark::of`]), a bell aside. A finish its program still
	/// reports counts once seen, when its tab's icon no longer shows it.
	pub fn of(p: &Pane) -> Self {
		match Mark::of(p) {
			Some(Mark::Waiting) => Self::Waiting,
			Some(Mark::Failed) => Self::Failed,
			Some(Mark::Working) => Self::Working,
			Some(Mark::Done) => Self::Done,
			Some(Mark::Bell) | None => Self::Idle,
		}
	}

	/// Its `data-group` value (`cards/agents.css`, `park.css`).
	pub const fn key(self) -> &'static str {
		match self {
			Self::Waiting => "waiting",
			Self::Failed => "failed",
			Self::Working => "working",
			Self::Done => "done",
			Self::Idle => "idle",
		}
	}

	/// Its heading.
	pub fn heading(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Waiting => tr!("stage.standing.needs_you"),
			Self::Failed => tr!("stage.standing.failed"),
			Self::Working => tr!("stage.standing.working"),
			Self::Done => tr!("stage.standing.done"),
			Self::Idle => tr!("stage.standing.idle"),
		}
	}

	/// How a tally counts it (`2 working`).
	pub fn word(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Waiting => tr!("stage.standing.count_need_you"),
			Self::Failed => tr!("stage.standing.count_failed"),
			Self::Working => tr!("stage.standing.count_working"),
			Self::Done => tr!("stage.standing.count_done"),
			Self::Idle => tr!("stage.standing.count_idle"),
		}
	}

	/// Whether its time is how long it has been at it (`4m`) rather than
	/// how long ago it stopped (`4m ago`).
	pub const fn under_way(self) -> bool {
		matches!(self, Self::Waiting | Self::Working)
	}
}

/// How long since `since` at `now`, as group `group` tells it: how long it
/// has been at it while under way (`<1m`, `4m`, `1h 05m`), else how long
/// ago it stopped (`just now`, `4m ago`, `2h ago`); days past a day.
pub fn span(group: Group, since: Timestamp, now: Timestamp) -> String {
	let mins = (now.as_second() - since.as_second()).max(0) / 60;
	let (h, m) = (mins / 60, mins % 60);
	let length = match mins {
		0 => None,
		1..60 => Some(format!("{m}m")),
		60..1440 if group.under_way() => Some(format!("{h}h {m:02}m")),
		60..1440 => Some(format!("{h}h")),
		_ => Some(format!("{}d", h / 24)),
	};
	match (length, group.under_way()) {
		(None, true) => String::from("<1m"),
		(None, false) => tr!("stage.standing.just_now").into_owned(),
		(Some(length), true) => length,
		(Some(length), false) => tr!("stage.standing.time_ago", length = &length),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn spans_tell_time_at_it_or_since() {
		let t = |s: i64| Timestamp::from_second(s).expect("a time");
		let at = |g, secs| span(g, t(0), t(secs));
		assert_eq!(at(Group::Working, 30), "<1m");
		assert_eq!(at(Group::Waiting, 4 * 60 + 59), "4m");
		assert_eq!(at(Group::Working, 65 * 60), "1h 05m");
		assert_eq!(at(Group::Done, 10), "just now");
		assert_eq!(at(Group::Done, 4 * 60), "4m ago");
		assert_eq!(at(Group::Idle, 125 * 60), "2h ago");
		assert_eq!(at(Group::Done, 50 * 3600), "2d ago");
		assert_eq!(span(Group::Working, t(60), t(0)), "<1m");
	}
}
