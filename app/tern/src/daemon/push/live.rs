//! A phone's live surface (an iOS Live Activity, an Android Live Update)
//! as the host keeps it current: what to post when, decided from what the
//! panes amount to, where the phone is and what the gateway answered,
//! without a clock or a socket of its own.
//!
//! - A surface begins with an agent under way or with a call the policy lets it
//!   announce, and is posted every change of what it shows ([`Surface::look`]).
//!   Elapsed time is the view's own timer: nothing is posted for it.
//! - While the phone's app is in front it shows the panes itself and runs no
//!   surface: nothing is posted, and what the host knew of one is forgotten.
//! - The gateway has no surface to post to (`409`): while the phone is
//!   attached, or after a push started one, its token is on the way and the
//!   state is posted again with the phone's next message or the next change,
//!   [`AGAIN`] later at the latest, a few times; otherwise a push starts one
//!   ([`Step::Start`]), once per stretch of work. A surface the host ended is
//!   started anew the same way: an ended one takes no more states.
//! - The host's user is at the machine with a window of it open
//!   ([`Seen::here`]): no push starts a surface, which would light their phone
//!   up for what the host tells them itself. One that runs is posted as ever,
//!   and a start held back is made once they are gone, if agents are still
//!   under way.
//! - The surface is gone (`410`): nothing more is posted until the phone hands
//!   its grant over again.
//! - Nothing has been under way for [`IDLE_END`]: the surface ends, its last
//!   state staying [`DISMISS_S`] seconds. With nothing left to show it ends at
//!   once.
//!
//! The approvals the panes ask are given ids here too ([`Asks`]): only an
//! answer naming the id of the question a pane asks right now is taken.

use std::{
	collections::BTreeMap,
	time::{Duration, Instant},
};

use stencil_encoding::base64::{Engine as _, URL_SAFE_NO_PAD};

use super::send::End;
use crate::{
	activity::{Ask, Phase, Shown},
	attention::Prompt,
};

/// How many seconds a view shows a state before it calls itself stale: the
/// host has not been heard of for that long.
pub(in crate::daemon) const STALE_S: u32 = 180;

/// How long nothing is under way before a surface ends.
pub(in crate::daemon) const IDLE_END: Duration = Duration::from_mins(3);

/// How many seconds an ended surface's last state stays on the phone.
pub(in crate::daemon) const DISMISS_S: u32 = 240;

/// How long after the gateway had no surface to post to the state is
/// posted again at the latest, while its token is on the way.
pub(in crate::daemon) const AGAIN: Duration = Duration::from_secs(5);

/// The soonest a state is posted again once the phone said something: its
/// token takes a moment to reach the gateway.
pub(in crate::daemon) const SOON: Duration = Duration::from_secs(1);

/// How many times in a row a state is posted again for a token on its way
/// before the host stops expecting it.
const TRIES: u8 = 4;

/// How long a post that calls for the user is worth delivering: past it a
/// notification tells what it would have.
pub(in crate::daemon) const ALERT_LIFE: Duration = Duration::from_secs(30);

/// How many seconds a Lock Screen may answer an approval after it was
/// first shown one.
pub(in crate::daemon) const ASK_S: u64 = 600;

/// Minimum interval between telemetry-only updates (tokens, progress, step)
/// so active streaming agents do not burn push budget.
pub(in crate::daemon) const TELEMETRY_EVERY: Duration = Duration::from_secs(30);

/// What a post does to a surface: the gateway's `event`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::daemon) enum Event {
	/// Starts one on a phone that runs none (a push-to-start).
	Start,
	/// Gives the running one its next state.
	Update,
	/// Ends it with its last state.
	End,
}

impl Event {
	/// Its name on the wire and in the logs.
	pub(in crate::daemon) const fn as_str(self) -> &'static str {
		match self {
			Self::Start => "start",
			Self::Update => "update",
			Self::End => "end",
		}
	}
}

/// One post to make for a surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::daemon) struct Post {
	/// What it does to the surface.
	pub(in crate::daemon) event:     Event,
	/// The state it gives it.
	pub(in crate::daemon) shown:     Shown,
	/// It lights the screen: it tells of a wait or a turn's end, or starts
	/// a surface.
	pub(in crate::daemon) alert:     bool,
	/// How many seconds the state stays once the surface ended.
	pub(in crate::daemon) dismiss_s: u32,
}

impl Post {
	/// Whether the push services deliver it at once: a call for the user
	/// that waits on them, and an end.
	pub(in crate::daemon) const fn urgent(&self) -> bool {
		matches!(self.event, Event::End) || (self.alert && matches!(self.shown.phase, Phase::Waiting))
	}

	/// How long it is worth delivering: as long as the gateway lets the
	/// push services keep it (a state ten minutes old must raise nothing,
	/// a late end still has to clean up), a call for the user only while
	/// a notification would not have told it sooner.
	pub(in crate::daemon) const fn life(&self) -> Duration {
		match self.event {
			Event::End => Duration::from_hours(1),
			Event::Start | Event::Update if self.alert => ALERT_LIFE,
			Event::Start | Event::Update => Duration::from_mins(10),
		}
	}
}

/// How a surface stands with the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stand {
	/// None runs as far as the host knows.
	Idle,
	/// Its last state went to the gateway and was not refused.
	Running,
	/// The gateway had none to post to while its token is on the way, or
	/// was not reached: the state is posted again.
	Awaiting {
		/// When, at the latest.
		at:   Instant,
		/// The soonest, when the phone says something before.
		soon: Instant,
	},
	/// None can be posted to: notifications tell what the panes ask, and
	/// the next change tries again.
	Off,
	/// It is gone for good: nothing is posted until the phone hands its
	/// grant over again.
	Stopped,
}

/// What a look at a surface sees.
#[derive(Clone, Copy, Debug)]
pub(in crate::daemon) struct Seen<'a> {
	/// What the panes amount to.
	pub(in crate::daemon) shown:     Option<&'a Shown>,
	/// The grant's phone is attached with its app in front.
	pub(in crate::daemon) front:     bool,
	/// The grant's phone is attached to the host.
	pub(in crate::daemon) attached:  bool,
	/// The host's user is at the machine with a window of it open
	/// (`Watch::Here`): no push starts a surface for them.
	pub(in crate::daemon) here:      bool,
	/// The policy leaves a call to the surface at this look: its state is
	/// posted whether it changed or not.
	pub(in crate::daemon) announced: bool,
	/// A call left to it earlier is not known to have reached the phone.
	pub(in crate::daemon) owed:      bool,
	/// When it looks.
	pub(in crate::daemon) now:       Instant,
}

/// What the gateway's answer to a surface's post asks of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::daemon) enum Step {
	/// Nothing.
	Nothing,
	/// The calls left to the surface reached the phone.
	Told,
	/// The calls left to the surface go as notifications after all.
	FallBack,
	/// The phone runs no surface and is away: a push starts one with the
	/// state last posted ([`Surface::posted`]), carrying the calls.
	Start,
}

/// One grant's live surface, as far as the host knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::daemon) struct Surface {
	/// How it stands with the gateway.
	stand:         Stand,
	/// The state last posted.
	posted:        Option<Shown>,
	/// When `posted` was sent (for telemetry coalescing).
	posted_at:     Option<Instant>,
	/// Deferred flush deadline for coalesced telemetry-only updates.
	telemetry_due: Option<Instant>,
	/// Since when nothing has been under way.
	idle:          Option<Instant>,
	/// A push started one in this stretch of work: no second one is
	/// started beside it.
	started:       bool,
	/// A push found nothing to start one with in this stretch of work
	/// (the phone handed the gateway no token for it): none is tried again.
	unstartable:   bool,
	/// The token the gateway may still hold is of a surface that ended (by
	/// the host's own end, or by the app coming to the front): being told
	/// it is gone says nothing of the next one.
	ended:         bool,
	/// How many times in a row its state was posted again for a token on
	/// its way.
	tries:         u8,
	/// The host's user was at the machine at the last look.
	here:          bool,
	/// A push would have started one, but for the host's user being at
	/// the machine: nothing is posted until they are gone, and then the
	/// start is made.
	withheld:      bool,
}

/// A state for an end that leaves nothing on the phone, when the host no
/// longer knows what it last posted.
const fn blank() -> Shown {
	Shown {
		phase:   Phase::Finished,
		working: 0,
		waiting: 0,
		since:   0,
		label:   String::new(),
		message: String::new(),
		title:   String::new(),
		agents:  Vec::new(),
		ask:     None,
		done:    None,
	}
}

impl Surface {
	/// A surface the host has posted nothing to since it started, running
	/// (`runs`) or not as far as its file says.
	pub(in crate::daemon) const fn new(runs: bool) -> Self {
		Self {
			stand:         if runs { Stand::Running } else { Stand::Idle },
			posted:        None,
			posted_at:     None,
			telemetry_due: None,
			idle:          None,
			started:       false,
			unstartable:   false,
			ended:         false,
			tries:         0,
			here:          false,
			withheld:      false,
		}
	}

	/// The state last posted.
	pub(in crate::daemon) const fn posted(&self) -> Option<&Shown> {
		self.posted.as_ref()
	}

	/// Whether it runs as far as the host knows: what a restarted daemon
	/// goes on from.
	pub(in crate::daemon) const fn runs(&self) -> bool {
		matches!(self.stand, Stand::Running | Stand::Awaiting { .. })
	}

	/// Whether a call for the user is left to it (its next state alerts)
	/// rather than pushed as a notification, the phone's app being in
	/// front (`front`) or not. A start held back for the host's user
	/// carries the call once they are gone.
	pub(in crate::daemon) const fn announces(&self, front: bool) -> bool {
		!front
			&& (self.withheld
				|| matches!(self.stand, Stand::Idle | Stand::Running | Stand::Awaiting { .. }))
	}

	/// Whether a start is held back until the host's user is gone: the
	/// caller looks again when they may be.
	pub(in crate::daemon) const fn withheld(&self) -> bool {
		self.withheld
	}

	/// When to look again though nothing changed: a state to post again,
	/// the end of a surface with nothing under way.
	pub(in crate::daemon) fn next(&self) -> Option<Instant> {
		match self.stand {
			Stand::Awaiting { at, .. } => Some(at),
			Stand::Running => match (self.idle.map(|since| since + IDLE_END), self.telemetry_due) {
				(Some(a), Some(b)) => Some(a.min(b)),
				(Some(a), None) => Some(a),
				(None, Some(b)) => Some(b),
				(None, None) => None,
			},
			Stand::Idle | Stand::Off | Stand::Stopped => None,
		}
	}

	/// The grant's phone said something at `now`: a state waiting to be
	/// posted again goes as soon as it may. False when none waits.
	pub(in crate::daemon) fn heard(&mut self, now: Instant) -> bool {
		let Stand::Awaiting { at, soon } = self.stand else {
			return false;
		};
		self.stand = Stand::Awaiting { at: at.min(soon.max(now)), soon };
		true
	}

	/// Whether `shown` differs from the state last posted in a way worth an
	/// immediate post (phase, counts, ask, message, title, receipt, or roster
	/// membership/model/subagents). A bare pane label alone is not.
	fn immediate_changed(&self, shown: Option<&Shown>) -> bool {
		match (&self.posted, shown) {
			(None, None) => false,
			(Some(posted), Some(shown)) => {
				(posted.phase, posted.working, posted.waiting, posted.since)
					!= (shown.phase, shown.working, shown.waiting, shown.since)
					|| posted.message != shown.message
					|| posted.title != shown.title
					|| posted.ask != shown.ask
					|| posted.done != shown.done
					|| posted.agents.len() != shown.agents.len()
					|| posted
						.agents
						.iter()
						.zip(&shown.agents)
						.any(|(a, b)| a.structural_key() != b.structural_key())
			},
			(None, Some(_)) | (Some(_), None) => true,
		}
	}

	/// Whether only volatile telemetry (`tokens`, `progress`, `step`) moved
	/// since `posted`: coalesced to [`TELEMETRY_EVERY`] at normal priority.
	fn telemetry_changed(&self, shown: Option<&Shown>) -> bool {
		match (&self.posted, shown) {
			(Some(posted), Some(shown)) => posted.agents != shown.agents,
			_ => false,
		}
	}

	/// None runs any more as far as the host knows: the next stretch of
	/// work begins anew.
	fn rest(&mut self) {
		*self = Self { ended: self.ended, ..Self::new(false) };
	}

	/// The post giving it `shown`, alerting or not.
	fn update(&mut self, shown: &Shown, alert: bool, now: Instant) -> Post {
		self.stand = Stand::Running;
		self.posted = Some(shown.clone());
		self.posted_at = Some(now);
		self.telemetry_due = None;
		Post { event: Event::Update, shown: shown.clone(), alert, dismiss_s: 0 }
	}

	/// The post starting one on a phone that runs none, showing `shown`.
	fn start(&mut self, shown: &Shown, now: Instant) -> Post {
		self.stand = Stand::Running;
		self.posted = Some(shown.clone());
		self.posted_at = Some(now);
		self.telemetry_due = None;
		Post { event: Event::Start, shown: shown.clone(), alert: true, dismiss_s: 0 }
	}

	/// The post ending it with `shown`, which stays `dismiss_s` seconds.
	fn end(&mut self, shown: Shown, dismiss_s: u32) -> Post {
		*self = Self { ended: true, ..Self::new(false) };
		Post { event: Event::End, shown, alert: false, dismiss_s }
	}

	/// What to post for what `seen` shows, if anything.
	pub(in crate::daemon) fn look(&mut self, seen: &Seen<'_>) -> Option<Post> {
		if seen.front && self.stand != Stand::Stopped {
			// Its app shows the panes itself and ended the surface it ran.
			*self = Self { ended: true, ..Self::new(false) };
			return None;
		}
		let under_way = seen
			.shown
			.is_some_and(|shown| shown.working > 0 || shown.waiting > 0);
		self.idle = match seen.shown {
			Some(_) if !under_way => self.idle.or(Some(seen.now)),
			_ => None,
		};
		// A start held back for the host's user is made once they are gone.
		let resumed = self.withheld && !seen.here;
		self.withheld &= seen.here;
		self.here = seen.here;
		let changed = self.immediate_changed(seen.shown) || resumed;
		let alert = seen.announced || seen.owed;
		match (self.stand, seen.shown) {
			(Stand::Stopped, _) => None,
			(Stand::Idle | Stand::Off, shown) => {
				// A turn that ended long ago begins no surface.
				let Some(shown) = shown.filter(|_| under_way || seen.announced) else {
					self.rest();
					return None;
				};
				// None runs, and none is started while the host's user is
				// there.
				if self.withheld || (!changed && !seen.announced) {
					return None;
				}
				// The one that ended takes no more states, and nobody is
				// there to begin another.
				let anew = self.stand == Stand::Idle
					&& self.ended
					&& !seen.attached
					&& !self.started
					&& !self.unstartable;
				if anew && seen.here {
					self.withheld = true;
					return None;
				}
				Some(if anew {
					self.start(shown, seen.now)
				} else {
					self.update(shown, alert, seen.now)
				})
			},
			(Stand::Awaiting { at, .. }, Some(shown)) => (changed || seen.announced || at <= seen.now)
				.then(|| self.update(shown, alert, seen.now)),
			(Stand::Awaiting { .. }, None) => {
				self.rest();
				None
			},
			(Stand::Running, Some(shown)) => {
				let over = self
					.idle
					.is_some_and(|since| seen.now.saturating_duration_since(since) >= IDLE_END);
				if over && !seen.announced {
					Some(self.end(shown.clone(), DISMISS_S))
				} else if changed || seen.announced {
					Some(self.update(shown, alert, seen.now))
				} else if self.telemetry_changed(Some(shown)) {
					let due = self.posted_at.map_or(seen.now, |t| t + TELEMETRY_EVERY);
					if seen.now >= due {
						Some(self.update(shown, false, seen.now))
					} else {
						self.telemetry_due = Some(due);
						None
					}
				} else {
					self.telemetry_due = None;
					None
				}
			},
			(Stand::Running, None) => {
				let last = self.posted.take().unwrap_or_else(blank);
				Some(self.end(last, 0))
			},
		}
	}

	/// The gateway's answer `end` to its post of `event` arrived at `now`:
	/// `latest` when no newer post was made since, `attached` while the
	/// grant's phone is connected to the host.
	pub(in crate::daemon) fn answered(
		&mut self,
		event: Event,
		end: End,
		latest: bool,
		attached: bool,
		now: Instant,
	) -> Step {
		if event == Event::Start {
			self.started |= end == End::Sent;
			self.unstartable |= end == End::Missing;
		}
		// A newer post's answer decides.
		if !latest {
			return Step::Nothing;
		}
		match end {
			End::Sent => {
				self.tries = 0;
				// A state that went shows its token is a running surface's;
				// one a push just started has yet to hand its token over.
				if event == Event::Update {
					self.ended = false;
				}
				return Step::Told;
			},
			// The grant itself goes, and its surface with it.
			End::Forget(_) => return Step::Nothing,
			End::Missing | End::Gone | End::Refused(_) | End::Expired => {},
		}
		// An end has nothing to try again, nor has a surface that moved on.
		if event == Event::End || self.stand != Stand::Running {
			return Step::FallBack;
		}
		// A token of a surface that ended says nothing of the next.
		let missing = end == End::Missing || (end == End::Gone && self.ended);
		// Its token is on the way, or the gateway was out of reach.
		let again = (missing && (attached || self.started)) || end == End::Expired;
		match event {
			Event::Update if again => {
				if self.tries < TRIES {
					self.tries += 1;
					self.stand = Stand::Awaiting { at: now + AGAIN, soon: now + SOON };
				} else {
					self.tries = 0;
					self.stand = Stand::Off;
				}
				Step::FallBack
			},
			Event::Update if missing && !self.unstartable && self.posted.is_some() => {
				if self.here {
					// The host tells its user itself: once they are gone.
					self.withheld = true;
					self.stand = Stand::Off;
					Step::FallBack
				} else {
					Step::Start
				}
			},
			Event::Update if end == End::Gone => {
				self.stand = Stand::Stopped;
				Step::FallBack
			},
			Event::Start | Event::Update | Event::End => {
				self.stand = Stand::Off;
				Step::FallBack
			},
		}
	}
}

/// A fresh id for an approval: 16 random bytes in base64url, which nobody
/// guesses; `None` when the system gives none.
pub(in crate::daemon) fn mint() -> Option<String> {
	let mut bytes = [0; 16];
	match getrandom::fill(&mut bytes) {
		Ok(()) => Some(URL_SAFE_NO_PAD.encode(bytes)),
		Err(error) => {
			tracing::warn!(%error, "no random id for an approval");
			None
		},
	}
}

/// The id given to the approval a pane asks.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asked {
	/// Which of the pane's questions it is.
	question: u64,
	/// The id.
	id:       String,
	/// When the host stops taking an answer to it (Unix seconds).
	expires:  u64,
}

/// The ids of the approvals the panes ask, by pane: an answer from a Lock
/// Screen names one.
#[derive(Debug, Default)]
pub(in crate::daemon) struct Asks(BTreeMap<u64, Asked>);

impl Asks {
	/// The approval pane `pane` asks as its question number `question`, as
	/// a Lock Screen may answer it at `at` (Unix seconds): a new question
	/// takes a new id from `mint`, good for [`ASK_S`] seconds. `None` once
	/// that passed, or when there is no id to give.
	pub(in crate::daemon) fn ask(
		&mut self,
		pane: u64,
		question: u64,
		prompt: &Prompt,
		at: u64,
		mint: impl FnOnce() -> Option<String>,
	) -> Option<Ask> {
		if self
			.0
			.get(&pane)
			.is_none_or(|asked| asked.question != question)
		{
			self.0.remove(&pane);
			let id = mint()?;
			self
				.0
				.insert(pane, Asked { question, id, expires: at + ASK_S });
		}
		let asked = self.0.get(&pane)?;
		(at < asked.expires).then(|| Ask {
			id:      asked.id.clone(),
			kind:    prompt.kind,
			text:    prompt.text.clone(),
			short:   prompt.short.clone(),
			detail:  prompt.detail.clone(),
			scopes:  prompt.scopes,
			options: prompt.options.clone(),
			expires: Some(asked.expires),
		})
	}

	/// Pane `pane`'s question was answered through its id, which takes no
	/// second answer.
	pub(in crate::daemon) fn spend(&mut self, pane: u64) {
		if let Some(asked) = self.0.get_mut(&pane) {
			asked.expires = 0;
		}
	}

	/// Forgets the ids of the panes that do not ask (`asks`) any more.
	pub(in crate::daemon) fn keep(&mut self, asks: impl Fn(u64) -> bool) {
		self.0.retain(|&pane, _| asks(pane));
	}

	/// The pane and its question's number the id `id` was given to, while
	/// it takes an answer at `at` (Unix seconds).
	pub(in crate::daemon) fn of(&self, id: &str, at: u64) -> Option<(u64, u64)> {
		self
			.0
			.iter()
			.find(|(_, asked)| asked.id == id && at < asked.expires)
			.map(|(&pane, asked)| (pane, asked.question))
	}

	/// When the next id stops taking answers after `at` (Unix seconds):
	/// its buttons leave the surface then.
	pub(in crate::daemon) fn expires(&self, at: u64) -> Option<u64> {
		self
			.0
			.values()
			.map(|asked| asked.expires)
			.filter(|&expires| expires > at)
			.min()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A state with `working` and `waiting` agents, the deciding one since
	/// `since`.
	fn shown(working: u32, waiting: u32, since: u64) -> Shown {
		let phase = match (working, waiting) {
			(_, 1..) => Phase::Waiting,
			(1.., 0) => Phase::Working,
			(0, 0) => Phase::Finished,
		};
		Shown {
			phase,
			working,
			waiting,
			since,
			label: String::from("omp · api"),
			message: String::new(),
			title: String::new(),
			agents: Vec::new(),
			ask: None,
			done: None,
		}
	}

	fn test_prompt(scopes: bool) -> Prompt {
		Prompt {
			kind: crate::attention::AskKind::Permission,
			text: String::from("Allow?"),
			short: String::from("Allow?"),
			detail: None,
			options: Vec::new(),
			scopes,
			action: crate::attention::PromptAction::ToolApproval {
				surface: String::from("s1"),
				node: String::from("n1"),
				scopes,
			},
		}
	}

	/// What a look at `now` sees of `shown`, the phone away, nothing
	/// announced.
	fn seen(shown: Option<&Shown>, now: Instant) -> Seen<'_> {
		Seen { shown, front: false, attached: false, here: false, announced: false, owed: false, now }
	}

	/// A surface whose last update of `shown` the gateway took.
	fn running(shown: &Shown, now: Instant) -> Surface {
		let mut surface = Surface::new(false);
		assert!(surface.look(&seen(Some(shown), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Sent, true, false, now), Step::Told);
		surface
	}

	/// The event and alert of `post`.
	fn told(post: Post) -> (Event, bool) {
		(post.event, post.alert)
	}

	#[test]
	fn a_surface_is_posted_each_change_and_nothing_in_between() {
		let now = Instant::now();
		let mut surface = Surface::new(false);
		assert_eq!(surface.look(&seen(None, now)), None);
		let works = shown(1, 0, 5);
		let post = surface.look(&seen(Some(&works), now)).expect("a post");
		let update = Post {
			event:     Event::Update,
			shown:     works.clone(),
			alert:     false,
			dismiss_s: 0,
		};
		assert_eq!(post, update);
		assert!(!post.urgent());
		assert!(surface.runs() && surface.posted() == Some(&works));
		// Time alone posts nothing: the view counts by itself.
		let later = now + Duration::from_mins(30);
		assert_eq!(surface.look(&seen(Some(&works), later)), None);
		assert_eq!(surface.next(), None);
		let more = shown(2, 0, 5);
		assert_eq!(surface.look(&seen(Some(&more), later)).map(told), Some((Event::Update, false)));
		let said = Shown { message: String::from("Reading files"), ..more };
		assert_eq!(surface.look(&seen(Some(&said), later)).map(told), Some((Event::Update, false)));
		// A new title alone is not worth a post; the next one says it.
		let titled = Shown { label: String::from("⠋ omp · api"), ..said.clone() };
		assert_eq!(surface.look(&seen(Some(&titled), later)), None);
		let ask = Ask { id: String::from("q"), expires: Some(9), ..Ask::default() };
		let asks = Shown { ask: Some(ask), ..titled };
		let post = surface.look(&seen(Some(&asks), later)).expect("a post");
		assert_eq!(post.shown.label, "⠋ omp · api");
	}

	#[test]
	fn a_call_left_to_the_surface_alerts_whether_its_state_changed_or_not() {
		let now = Instant::now();
		let waits = shown(0, 1, 5);
		let mut surface = running(&waits, now);
		assert_eq!(surface.look(&seen(Some(&waits), now)), None);
		// The wait held back while somebody looked is told now.
		let announced = Seen { announced: true, ..seen(Some(&waits), now) };
		let post = surface.look(&announced).expect("a post");
		assert!(post.alert && post.urgent(), "a wait wakes the phone");
		// One not known to have arrived keeps alerting with the next state.
		let more = shown(1, 1, 5);
		let owed = Seen { owed: true, ..seen(Some(&more), now) };
		assert_eq!(surface.look(&owed).map(told), Some((Event::Update, true)));
		assert_eq!(surface.look(&owed), None, "but posts nothing by itself");
		// A turn's end alerts without hurry.
		let done = shown(0, 0, 9);
		let turn = Seen { announced: true, ..seen(Some(&done), now) };
		let post = surface.look(&turn).expect("a post");
		assert!(post.alert && !post.urgent());
	}

	#[test]
	fn a_surface_begins_with_work_or_a_call_not_with_a_turn_that_ended_before() {
		let now = Instant::now();
		let done = shown(0, 0, 5);
		let mut surface = Surface::new(false);
		assert_eq!(surface.look(&seen(Some(&done), now)), None);
		assert!(!surface.runs());
		let announced = Seen { announced: true, ..seen(Some(&done), now) };
		assert_eq!(surface.look(&announced).map(told), Some((Event::Update, true)));
		assert!(surface.runs());
	}

	#[test]
	fn three_idle_minutes_end_it_keeping_its_last_state_four_more() {
		let start = Instant::now();
		let mut surface = running(&shown(1, 0, 5), start);
		let done = shown(0, 0, 9);
		assert_eq!(surface.look(&seen(Some(&done), start)).map(told), Some((Event::Update, false)));
		assert_eq!(surface.next(), Some(start + IDLE_END));
		let before = start + IDLE_END.saturating_sub(Duration::from_secs(1));
		assert_eq!(surface.look(&seen(Some(&done), before)), None);
		let post = surface
			.look(&seen(Some(&done), start + IDLE_END))
			.expect("the end");
		let end =
			Post { event: Event::End, shown: done.clone(), alert: false, dismiss_s: 240 };
		assert_eq!(post, end);
		assert!(post.urgent(), "an end cleans up at once");
		assert!(!surface.runs());
		// The same finished turn begins nothing again.
		let later = start + IDLE_END * 2;
		assert_eq!(surface.look(&seen(Some(&done), later)), None);
	}

	#[test]
	fn no_push_starts_a_surface_while_the_hosts_user_is_there_and_one_does_once_they_are_gone() {
		let now = Instant::now();
		let works = shown(1, 0, 20);
		let here = |shown| Seen { here: true, ..seen(shown, now) };
		// The phone may run one of its own: the state is posted to find out.
		let mut surface = Surface::new(false);
		assert_eq!(surface.look(&here(Some(&works))).map(told), Some((Event::Update, false)));
		let none = surface.answered(Event::Update, End::Missing, true, false, now);
		assert_eq!(none, Step::FallBack, "no start for a user at the host");
		assert!(surface.withheld() && !surface.runs());
		assert!(surface.announces(false), "the start to come carries what the panes ask");
		// Nothing is posted to a phone that runs none while they stay.
		let more = shown(2, 0, 20);
		assert_eq!(surface.look(&here(Some(&more))), None);
		// Gone: the state is posted again, and a push starts one.
		assert_eq!(surface.look(&seen(Some(&more), now)).map(told), Some((Event::Update, false)));
		assert!(!surface.withheld());
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::Start);
		assert_eq!(surface.posted(), Some(&more));

		// One the host ended itself is known to take no states: nothing
		// is posted for the next stretch of work until they are gone.
		let mut surface = running(&shown(1, 0, 5), now);
		assert_eq!(surface.look(&seen(None, now)).map(told), Some((Event::End, false)));
		assert_eq!(surface.answered(Event::End, End::Sent, true, false, now), Step::Told);
		assert_eq!(surface.look(&here(Some(&works))), None);
		assert!(surface.withheld());
		assert_eq!(surface.look(&seen(Some(&works), now)).map(told), Some((Event::Start, true)));
	}

	#[test]
	fn a_start_held_back_is_dropped_with_the_work_and_a_running_surface_is_posted_as_ever() {
		let now = Instant::now();
		let works = shown(1, 0, 20);
		let here = |shown| Seen { here: true, ..seen(shown, now) };
		let mut surface = Surface::new(false);
		assert!(surface.look(&here(Some(&works))).is_some());
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::FallBack);
		// The agents are done before the user leaves: nothing to start.
		assert_eq!(surface.look(&here(None)), None);
		assert!(!surface.withheld());
		assert_eq!(surface.look(&seen(None, now)), None);
		// A surface the phone runs is none of this: its states go on.
		let mut surface = running(&works, now);
		let waits = shown(1, 1, 20);
		assert_eq!(surface.look(&here(Some(&waits))).map(told), Some((Event::Update, false)));
		assert!(!surface.withheld());
	}

	#[test]
	fn work_after_the_hosts_own_end_starts_a_surface_anew_unless_the_phone_is_there() {
		let now = Instant::now();
		let works = shown(1, 0, 20);
		let ended = || {
			let mut surface = running(&shown(1, 0, 5), now);
			assert_eq!(surface.look(&seen(None, now)).map(told), Some((Event::End, false)));
			assert_eq!(surface.answered(Event::End, End::Sent, true, false, now), Step::Told);
			surface
		};
		// An ended surface takes no more states: a push starts the next.
		let mut surface = ended();
		let post = surface.look(&seen(Some(&works), now)).expect("a post");
		assert_eq!((post.event, post.alert, post.urgent()), (Event::Start, true, false));
		assert_eq!(surface.answered(Event::Start, End::Sent, true, false, now), Step::Told);
		let more = shown(2, 0, 20);
		assert_eq!(surface.look(&seen(Some(&more), now)).map(told), Some((Event::Update, false)));
		// The phone attached begins its own: the host only tells it.
		let mut surface = ended();
		let attached = Seen { attached: true, ..seen(Some(&works), now) };
		assert_eq!(surface.look(&attached).map(told), Some((Event::Update, false)));
		// A phone that gave no token to start with is not asked twice.
		let mut surface = ended();
		assert_eq!(surface.look(&seen(Some(&works), now)).map(told), Some((Event::Start, true)));
		assert_eq!(surface.answered(Event::Start, End::Missing, true, false, now), Step::FallBack);
		assert_eq!(surface.look(&seen(Some(&more), now)).map(told), Some((Event::Update, false)));
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::FallBack);
		assert!(!surface.announces(false));
	}

	#[test]
	fn work_that_resumes_stops_the_idle_clock() {
		let start = Instant::now();
		let mut surface = running(&shown(1, 0, 5), start);
		let done = shown(0, 0, 9);
		assert!(surface.look(&seen(Some(&done), start)).is_some());
		let soon = start + Duration::from_mins(2);
		let works = shown(1, 0, 12);
		assert_eq!(surface.look(&seen(Some(&works), soon)).map(told), Some((Event::Update, false)));
		assert_eq!(surface.next(), None);
		// Idle again: three minutes from now, not from the first time.
		assert!(surface.look(&seen(Some(&done), soon)).is_some());
		assert_eq!(surface.look(&seen(Some(&done), start + IDLE_END)), None);
		assert_eq!(surface.next(), Some(soon + IDLE_END));
	}

	#[test]
	fn nothing_left_to_show_ends_it_at_once_with_what_it_last_showed() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let mut surface = running(&works, now);
		let post = surface.look(&seen(None, now)).expect("the end");
		assert_eq!(post, Post {
			event:     Event::End,
			shown:     works,
			alert:     false,
			dismiss_s: 0,
		});
		assert_eq!(surface.look(&seen(None, now)), None);
		// A restarted daemon that knows only that one ran ends it too.
		let mut kept = Surface::new(true);
		let post = kept.look(&seen(None, now)).expect("the end");
		assert_eq!((post.event, post.dismiss_s, post.shown), (Event::End, 0, blank()));
		// And tells it how the panes stand when they still show something.
		let mut kept = Surface::new(true);
		let done = shown(0, 0, 9);
		assert_eq!(kept.look(&seen(Some(&done), now)).map(told), Some((Event::Update, false)));
	}

	#[test]
	fn nothing_is_posted_while_the_phones_app_is_in_front() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let mut surface = running(&works, now);
		assert!(surface.announces(false) && !surface.announces(true));
		let waits = shown(0, 1, 6);
		let front = Seen { front: true, announced: true, ..seen(Some(&waits), now) };
		assert_eq!(surface.look(&front), None);
		assert!(!surface.runs(), "the app ended the surface it ran");
		// It leaves: the surface it starts is told how the panes stand.
		let away = Seen { attached: true, ..seen(Some(&works), now) };
		assert_eq!(surface.look(&away).map(told), Some((Event::Update, false)));
	}

	/// The gateway answers `surface`'s update at `at` that it has no
	/// surface to post to, the phone attached.
	fn missing(surface: &mut Surface, at: Instant) -> Step {
		surface.answered(Event::Update, End::Missing, true, true, at)
	}

	#[test]
	fn no_surface_while_attached_posts_again_within_five_seconds_and_never_starts() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let update = Some((Event::Update, false));
		let mut surface = Surface::new(false);
		assert!(surface.look(&seen(Some(&works), now)).is_some());
		let mut at = now;
		for _ in 0..TRIES {
			assert_eq!(missing(&mut surface, at), Step::FallBack);
			assert_eq!(surface.next(), Some(at + AGAIN));
			assert!(surface.announces(false), "its token is on the way");
			let before = at + AGAIN.saturating_sub(Duration::from_millis(1));
			assert_eq!(surface.look(&seen(Some(&works), before)), None);
			at += AGAIN;
			assert_eq!(surface.look(&seen(Some(&works), at)).map(told), update);
		}
		// Enough: notifications tell from here, until a change.
		assert_eq!(missing(&mut surface, at), Step::FallBack);
		assert_eq!(surface.next(), None);
		assert!(!surface.announces(false) && !surface.heard(at));
		let later = at + Duration::from_mins(1);
		assert_eq!(surface.look(&seen(Some(&works), later)), None);
		let more = shown(2, 0, 5);
		assert_eq!(surface.look(&seen(Some(&more), later)).map(told), update);
		assert_eq!(surface.answered(Event::Update, End::Sent, true, true, later), Step::Told);
		assert!(surface.announces(false));
	}

	#[test]
	fn the_phones_next_message_or_a_change_posts_the_awaited_state_sooner() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let update = Some((Event::Update, false));
		let mut surface = Surface::new(false);
		assert!(!surface.heard(now), "nothing waits to be posted again");
		assert!(surface.look(&seen(Some(&works), now)).is_some());
		assert_eq!(missing(&mut surface, now), Step::FallBack);
		// Not at once: its token takes a moment to reach the gateway.
		assert!(surface.heard(now));
		assert_eq!(surface.next(), Some(now + SOON));
		assert_eq!(surface.look(&seen(Some(&works), now)), None);
		assert_eq!(surface.look(&seen(Some(&works), now + SOON)).map(told), update);
		// A message that comes later posts with it, and never delays.
		assert_eq!(missing(&mut surface, now), Step::FallBack);
		assert!(surface.heard(now + SOON * 3));
		assert_eq!(surface.next(), Some(now + SOON * 3));
		assert!(surface.heard(now + AGAIN * 2));
		assert_eq!(surface.next(), Some(now + SOON * 3));
		// A change goes at once.
		let more = shown(2, 0, 5);
		assert_eq!(surface.look(&seen(Some(&more), now)).map(told), update);
	}

	#[test]
	fn no_surface_on_a_phone_that_is_away_is_started_once_by_a_push() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let mut surface = Surface::new(false);
		assert!(surface.look(&seen(Some(&works), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::Start);
		assert_eq!(surface.posted(), Some(&works), "what the start shows");
		assert_eq!(surface.answered(Event::Start, End::Sent, true, false, now), Step::Told);
		// Its token is on the way: no second surface beside it.
		let more = shown(2, 0, 5);
		assert!(surface.look(&seen(Some(&more), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::FallBack);
		assert_eq!(surface.next(), Some(now + AGAIN));
		// A start the device has no token for leaves it to notifications.
		let mut surface = Surface::new(false);
		assert!(surface.look(&seen(Some(&works), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::Start);
		assert_eq!(surface.answered(Event::Start, End::Missing, true, false, now), Step::FallBack);
		assert!(!surface.announces(false) && !surface.runs());
	}

	#[test]
	fn a_start_that_went_counts_even_when_a_newer_post_was_made_since() {
		let now = Instant::now();
		let mut surface = Surface::new(false);
		assert!(surface.look(&seen(Some(&shown(1, 0, 5)), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::Start);
		assert!(surface.look(&seen(Some(&shown(2, 0, 5)), now)).is_some());
		assert_eq!(surface.answered(Event::Start, End::Sent, false, false, now), Step::Nothing);
		assert_eq!(surface.answered(Event::Update, End::Missing, true, false, now), Step::FallBack);
	}

	#[test]
	fn a_surface_that_is_gone_stops_the_posts_but_a_stale_token_of_an_ended_one_does_not() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let mut surface = running(&works, now);
		let more = shown(2, 0, 5);
		assert!(surface.look(&seen(Some(&more), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Gone, true, false, now), Step::FallBack);
		assert!(!surface.announces(false) && !surface.runs());
		let later = now + Duration::from_hours(1);
		assert_eq!(surface.look(&seen(Some(&shown(3, 0, 5)), later)), None, "whatever changes");
		assert_eq!(surface.next(), None);

		// The phone's app ended the surface it ran when it came to the
		// front: the token left at the gateway is that one's, so being told
		// it is gone while the phone is there means the next is on its way.
		let mut surface = running(&works, now);
		let front = Seen { front: true, attached: true, ..seen(Some(&works), now) };
		assert_eq!(surface.look(&front), None);
		let away = Seen { attached: true, ..seen(Some(&more), later) };
		assert_eq!(surface.look(&away).map(told), Some((Event::Update, false)));
		assert_eq!(surface.answered(Event::Update, End::Gone, true, true, later), Step::FallBack);
		assert!(surface.announces(false) && surface.next() == Some(later + AGAIN));
		// The phone gone too, a push starts one.
		let gone = seen(Some(&more), later + AGAIN);
		assert_eq!(surface.look(&gone).map(told), Some((Event::Update, false)));
		assert_eq!(surface.answered(Event::Update, End::Gone, true, false, later), Step::Start);
		assert_eq!(surface.answered(Event::Start, End::Sent, true, false, later), Step::Told);
		// That one gone is gone for good.
		assert!(surface.look(&seen(Some(&works), later)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Sent, true, false, later), Step::Told);
		assert!(surface.look(&seen(Some(&more), later)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Gone, true, false, later), Step::FallBack);
		assert!(!surface.announces(false));
	}

	#[test]
	fn a_refused_or_late_post_falls_back_and_only_the_latest_answer_decides() {
		let now = Instant::now();
		let works = shown(1, 0, 5);
		let refused = End::Refused(413);
		let mut surface = running(&works, now);
		assert!(surface.look(&seen(Some(&shown(2, 0, 5)), now)).is_some());
		assert_eq!(surface.answered(Event::Update, refused, false, false, now), Step::Nothing);
		assert!(surface.announces(false), "a newer post is on its way");
		assert_eq!(surface.answered(Event::Update, refused, true, false, now), Step::FallBack);
		assert!(!surface.announces(false));
		assert_eq!(surface.next(), None);
		// The next change tries again.
		assert!(surface.look(&seen(Some(&shown(3, 0, 5)), now)).is_some());
		// A gateway out of reach is tried again by itself, phone or not.
		let mut surface = running(&works, now);
		assert!(surface.look(&seen(Some(&shown(2, 0, 5)), now)).is_some());
		assert_eq!(surface.answered(Event::Update, End::Expired, true, false, now), Step::FallBack);
		assert_eq!(surface.next(), Some(now + AGAIN));
		// A grant the gateway dropped is the caller's to forget.
		let mut surface = running(&works, now);
		let dropped = End::Forget(404);
		assert_eq!(surface.answered(Event::Update, dropped, true, false, now), Step::Nothing);
		// An end nobody took leaves nothing to do but tell what was owed.
		let mut surface = running(&works, now);
		assert!(surface.look(&seen(None, now)).is_some());
		assert_eq!(surface.answered(Event::End, End::Missing, true, false, now), Step::FallBack);
		assert!(!surface.runs() && surface.announces(false));
	}

	#[test]
	fn telemetry_only_updates_coalesce_to_thirty_seconds_at_low_priority() {
		use crate::activity::AgentSummary;

		let now = Instant::now();
		let mut base = shown(1, 0, 5);
		base.agents = vec![AgentSummary {
			app:      String::from("omp"),
			vendor:   String::from("anthropic"),
			model:    String::from("Opus 4.5"),
			state:    Phase::Working,
			since:    5,
			step:     String::from("reading"),
			progress: Some(10),
			tokens:   Some(10_000),
			subs:     0,
		}];
		let mut surface = running(&base, now);
		assert_eq!(surface.next(), None);

		// Token/step bump 10s later is deferred until now + TELEMETRY_EVERY.
		let mut bumped = base.clone();
		bumped.agents[0].tokens = Some(50_000);
		bumped.agents[0].step = String::from("editing store.rs");
		let t10 = now + Duration::from_secs(10);
		assert_eq!(surface.look(&seen(Some(&bumped), t10)), None);
		assert_eq!(surface.next(), Some(now + TELEMETRY_EVERY));

		// At 30s it flushes silently at normal priority (not urgent).
		let t30 = now + TELEMETRY_EVERY;
		let post = surface
			.look(&seen(Some(&bumped), t30))
			.expect("coalesced flush");
		assert_eq!(post.event, Event::Update);
		assert!(!post.alert && !post.urgent());
		assert_eq!(post.shown.agents[0].tokens, Some(50_000));
		assert_eq!(surface.next(), None);

		// A subagent spawning is structural and posts immediately without waiting
		// 30s.
		let mut sub = bumped;
		sub.agents[0].subs = 2;
		let post = surface
			.look(&seen(Some(&sub), t30 + Duration::from_secs(2)))
			.expect("immediate");
		assert_eq!(post.shown.agents[0].subs, 2);
	}

	#[test]
	fn each_question_takes_one_id_good_for_ten_minutes() {
		let mut asks = Asks::default();
		let mut minted = 0;
		let mut mint = || {
			minted += 1;
			Some(format!("id-{minted}"))
		};
		let scoped = test_prompt(true);
		let plain = test_prompt(false);
		let first = asks.ask(7, 1, &scoped, 100, &mut mint).expect("an ask");
		assert_eq!(first, Ask {
			id:      String::from("id-1"),
			kind:    crate::attention::AskKind::Permission,
			text:    String::from("Allow?"),
			short:   String::from("Allow?"),
			detail:  None,
			scopes:  true,
			options: Vec::new(),
			expires: Some(700),
		});
		// The same question keeps its id and its time.
		assert_eq!(asks.ask(7, 1, &scoped, 400, &mut mint), Some(first));
		assert_eq!(asks.of("id-1", 699), Some((7, 1)));
		assert_eq!(asks.expires(100), Some(700));
		// Past it no Lock Screen answers, and no new id extends it.
		assert_eq!(asks.ask(7, 1, &scoped, 700, &mut mint), None);
		assert_eq!(asks.of("id-1", 700), None);
		assert_eq!(asks.expires(700), None);
		// The pane's next question is another one; so is another pane's.
		let second = asks.ask(7, 2, &plain, 800, &mut mint).expect("an ask");
		assert_eq!(second.id, "id-2");
		assert!(!second.scopes && second.expires == Some(1400));
		assert_eq!(asks.of("id-1", 800), None, "the earlier question's id names nothing");
		assert_eq!(
			asks
				.ask(9, 1, &plain, 900, &mut mint)
				.map(|ask| ask.id)
				.as_deref(),
			Some("id-3")
		);
		assert_eq!(asks.expires(800), Some(1400));
		assert_eq!(asks.of("id-3", 900), Some((9, 1)));
		assert_eq!(asks.of("nope", 900), None);
		// A pane that asks no more loses its id.
		asks.keep(|pane| pane == 9);
		assert_eq!(asks.of("id-2", 900), None);
		assert_eq!(asks.of("id-3", 900), Some((9, 1)));
		// An id takes one answer: its buttons go, and no new id comes for
		// the same question.
		asks.spend(9);
		assert_eq!(asks.of("id-3", 900), None);
		assert_eq!(asks.ask(9, 1, &plain, 900, &mut mint), None);
		assert_eq!(
			asks
				.ask(9, 2, &plain, 900, &mut mint)
				.map(|ask| ask.id)
				.as_deref(),
			Some("id-4")
		);
	}

	#[test]
	fn without_an_id_to_give_nothing_is_asked_and_minted_ids_differ() {
		let mut asks = Asks::default();
		let scoped = test_prompt(true);
		assert_eq!(asks.ask(7, 1, &scoped, 100, || None), None);
		assert_eq!(asks.expires(0), None);
		let (first, second) = (mint().expect("an id"), mint().expect("an id"));
		assert_ne!(first, second);
		assert_eq!(URL_SAFE_NO_PAD.decode(&first).ok().map(|bytes| bytes.len()), Some(16));
	}
}
