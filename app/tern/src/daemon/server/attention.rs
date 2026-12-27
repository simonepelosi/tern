//! What each pane asks of its user and who looks at it, for the clients
//! that follow it ([`Request::Attention`]): what a tray icon or a phone's
//! notifications show while no window does (see the
//! [module docs](super::super#attention)).
//!
//! Each pane's [`Attention`] follows its terminal's events as the loop
//! parses its output ([`super::answer`]), read as a window reads them
//! ([`crate::attention`]). Followers hear a [`Summary`] as they ask and
//! after each change, found by comparing with the last one sent: no more
//! than one per [`SUMMARY_EVERY`], the changes in between told by the next.

#[cfg(hosts)]
use std::time::SystemTime;
use std::{
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};

use stencil_term::{MouseAction, MouseButton, Notification, Screen, status::Update};

use super::{
	ClientKind, Daemon, Pane, Reply, Request, framed, live,
	wire::{ClientSummary, PaneSummary, Summary},
};
use crate::{
	agent_snapshot,
	attention::{self, AttentionState, Prompt},
	daemon::QUICK_WINDOW,
};

/// The least time between two summaries to the followers: a pane whose
/// program changes state many times a second is told once per stretch, as
/// it stood at its end.
pub(super) const SUMMARY_EVERY: Duration = Duration::from_millis(250);

/// How long a question its user acted on counts as answered while its
/// program still shows it: one open longer was not answered (an arrow key,
/// a half-typed reply).
pub(super) const ANSWER_SETTLES: Duration = Duration::from_secs(10);

/// The events of a surface that can answer its program's question; the
/// others tell what the view does (acks, focus, sizes) or edit a field.
const ANSWERS: [&[u8]; 5] = [b"action\"", b"activate\"", b"change\"", b"select\"", b"send\""];

/// The pane in which `request` has its user act on what its program shows:
/// a key, a paste, a click or an action in its surface, not what a view
/// says on its own or the pointer passing over it.
pub(super) fn acted_in(request: &Request) -> Option<u64> {
	match request {
		Request::Key { pane, .. } | Request::Paste { pane, .. } => Some(*pane),
		Request::Mouse {
			pane,
			action: MouseAction::Press,
			button: Some(MouseButton::Left | MouseButton::Middle | MouseButton::Right),
			..
		} => Some(*pane),
		Request::Input { pane, bytes } if acts(bytes) => Some(*pane),
		_ => None,
	}
}

/// Whether `bytes` a client sent a pane ([`Request::Input`]) are its user
/// acting ([`acted_in`]).
fn acts(bytes: &[u8]) -> bool {
	const EV: &[u8] = b"\"ev\":\"";
	// A mouse report's button code: 32 marks a motion, 64 the wheel.
	let clicked = |code: u32| code & (32 | 64) == 0;
	if let Some(report) = bytes.strip_prefix(b"\x1b[<") {
		return clicked(
			report
				.iter()
				.take_while(|b| b.is_ascii_digit())
				.fold(0, |code: u32, b| code.wrapping_mul(10).wrapping_add(u32::from(b - b'0'))),
		);
	}
	if let Some([code, ..]) = bytes.strip_prefix(b"\x1b[M") {
		return clicked(u32::from(code.wrapping_sub(32)));
	}
	live::typed(bytes)
		|| bytes
			.windows(EV.len())
			.enumerate()
			.filter(|(_, key)| *key == EV)
			.any(|(at, _)| {
				ANSWERS
					.iter()
					.any(|name| bytes[at + EV.len()..].starts_with(name))
			})
}

/// A batch of just TSP frame acknowledgments. Any other input in the
/// same write, including a partial event, keeps the normal input path.
pub(super) fn frame_acks(mut bytes: &[u8]) -> bool {
	#[derive(serde::Deserialize)]
	struct Kind<'a> {
		ev: &'a str,
	}
	while let Some(body) = bytes.strip_prefix(b"\x1b_tsp;e;") {
		let Some(end) = body.iter().position(|&b| b == 0x1b) else {
			return false;
		};
		let Some(rest) = body[end..].strip_prefix(b"\x1b\\") else {
			return false;
		};
		if !serde_json::from_slice::<Kind<'_>>(&body[..end]).is_ok_and(|event| event.ev == "ack") {
			return false;
		}
		if rest.is_empty() {
			return true;
		}
		bytes = rest;
	}
	false
}

/// What a pane's program asks of its user.
#[derive(Debug)]
pub(super) struct Attention {
	/// What it is doing.
	state:            AttentionState,
	/// What its status reports alone say it is doing.
	status:           AttentionState,
	/// What it said of that: its status report's `msg`, or the
	/// notification it waits with.
	message:          String,
	/// When it entered `state`.
	pub(super) since: Instant,
	/// The structured prompt it waits on (approval, question, or plan review).
	prompt:           Option<Prompt>,
	/// It waits with a notification, not a status report: no report will
	/// say it stopped, so the user typing into it does.
	noticed:          bool,
	/// When its user last acted in it ([`acted_in`]); `None` since it asked
	/// something else.
	acted:            Option<Instant>,
	/// The question and permission overlays its chat showed.
	overlays:         Vec<Arc<str>>,
	/// The states it entered since the push policy last looked, oldest
	/// first, each with what it said of it ([`Attention::take_entered`]):
	/// every change exactly once, however many one stretch of output made.
	#[cfg(hosts)]
	entered:          Vec<(AttentionState, String)>,
	/// Which of its questions `approval` is: it counts every change of
	/// its state and of the approval it waits on, so an answer meant for
	/// an earlier question is told from one for this
	/// ([`Attention::question`]).
	#[cfg(hosts)]
	question:         u64,
	/// When it entered `state` by the wall clock, which a phone's live
	/// surface counts from: the same at every look, and right after the
	/// machine slept.
	#[cfg(hosts)]
	began:            SystemTime,
}

/// The most state changes of a pane kept for the push policy's next look
/// (the loop looks every turn); the oldest of more are dropped.
#[cfg(hosts)]
const MAX_ENTERED: usize = 8;

impl Attention {
	/// A pane whose program said nothing yet.
	pub(super) fn new() -> Self {
		Self {
			state:                  AttentionState::Idle,
			status:                 AttentionState::Idle,
			message:                String::new(),
			since:                  Instant::now(),
			prompt:                 None,
			noticed:                false,
			acted:                  None,
			overlays:               Vec::new(),
			#[cfg(hosts)]
			entered:                Vec::new(),
			#[cfg(hosts)]
			question:               0,
			#[cfg(hosts)]
			began:                  SystemTime::now(),
		}
	}

	/// When it entered its state, by the wall clock.
	#[cfg(hosts)]
	pub(super) const fn began(&self) -> SystemTime {
		self.began
	}

	/// The structured prompt it waits on.
	#[cfg(hosts)]
	pub(super) const fn prompt(&self) -> Option<&Prompt> {
		self.prompt.as_ref()
	}

	/// Which of its questions the approval it waits on is: never the same
	/// number for two of them, so a phone's answer names the one it saw.
	#[cfg(hosts)]
	pub(super) const fn question(&self) -> u64 {
		self.question
	}

	/// What it is doing.
	pub(super) const fn state(&self) -> AttentionState {
		self.state
	}

	/// What its status reports alone say it is doing.
	pub(super) const fn status(&self) -> AttentionState {
		self.status
	}

	/// What it said of that.
	#[cfg(hosts)]
	pub(super) fn message(&self) -> &str {
		&self.message
	}

	/// Whether its state changed since [`Attention::take_entered`].
	#[cfg(hosts)]
	pub(super) const fn turned(&self) -> bool {
		!self.entered.is_empty()
	}

	/// The states it entered since the last call, oldest first, each with
	/// what it said of it.
	#[cfg(hosts)]
	pub(super) fn take_entered(&mut self) -> Vec<(AttentionState, String)> {
		std::mem::take(&mut self.entered)
	}

	/// A pane taken over with its program running: what `screen` holds of
	/// its status reports.
	#[cfg(unix)]
	pub(super) fn of(screen: &Screen) -> Self {
		let mut taken = Self::new();
		taken.reported(Update { record: screen.status().current().cloned(), entered: true });
		taken.settle(screen);
		// How it stood before the takeover is no news to a phone.
		#[cfg(hosts)]
		taken.entered.clear();
		taken
	}

	/// Its current program status changed, including task and message edits;
	/// returns the state its reports are in now if that is another one.
	pub(super) fn reported(&mut self, update: Update) -> Option<AttentionState> {
		let state = AttentionState::of(update.record.as_ref().map(|r| r.state));
		let message = update
			.record
			.map_or_else(String::new, attention::status_text);
		if state == AttentionState::Waiting && (update.entered || message != self.message) {
			self.acted = None;
		}
		if update.entered && self.state == state {
			self.transition(state, &message);
		}
		self.enter(state, message, false);
		(std::mem::replace(&mut self.status, state) != state).then_some(state)
	}

	/// Its program, whose terminal is `screen`, sent `notification`.
	pub(super) fn notified(&mut self, notification: Notification, screen: &Screen) {
		if let Some(state) = AttentionState::of_notice(screen) {
			let (text, sub) = attention::notice_text(notification);
			self.enter(state, attention::notice_line(&text, &sub), true);
		}
	}

	/// What it waited with a notification for came: the user typed into
	/// it, its program took the notification back, or the command ended.
	pub(super) fn answered(&mut self) {
		if self.noticed {
			self.enter(AttentionState::Idle, String::new(), false);
		}
	}

	/// Its user acted in it at `now` ([`acted_in`]).
	pub(super) const fn acted(&mut self, now: Instant) {
		self.acted = Some(now);
	}

	/// Whether no question of its program, whose terminal is `screen`, waits
	/// for an answer at `now`: it asks nothing, or its user acted since it
	/// asked, at most [`ANSWER_SETTLES`] ago. It asks as a window's agent
	/// waits for input: with a blocked status or an overlay in its chat.
	pub(super) fn settled(&self, screen: &Screen, now: Instant) -> bool {
		let status = AttentionState::of(screen.status().current().map(|r| r.state));
		let asks = status == AttentionState::Waiting
			|| agent_snapshot::chat_surface(screen)
				.is_some_and(|chat| chat.doc().has_blocking_overlay());
		!asks
			|| self
				.acted
				.is_some_and(|at| now.saturating_duration_since(at) < ANSWER_SETTLES)
	}

	/// Its program exited: it neither works nor waits any more. What it
	/// said it finished or failed at stays.
	pub(super) fn ended(&mut self) {
		if matches!(self.state, AttentionState::Working | AttentionState::Waiting) {
			self.enter(AttentionState::Idle, String::new(), false);
			self.prompt = None;
		}
	}

	/// Its program stopped for its pane to sleep, and its status reports
	/// went with it: the first one after it wakes is a change.
	pub(super) const fn slept(&mut self) {
		self.status = AttentionState::Idle;
	}

	/// Reads the structured prompt it waits on from `screen`, after its state
	/// or a surface changed.
	pub(super) fn settle(&mut self, screen: &Screen) {
		let prompt = (self.state == AttentionState::Waiting)
			.then(|| attention::prompt(screen, &self.message))
			.flatten();
		let chat = agent_snapshot::chat_surface(screen);
		let overlays = || {
			chat
				.into_iter()
				.flat_map(|chat| chat.doc().blocking_overlays())
		};
		let asks_anew = prompt
			.as_ref()
			.is_some_and(|new| self.prompt.as_ref().is_none_or(|old| !new.asks_same(old)));
		if asks_anew || overlays().any(|id| !self.overlays.contains(id)) {
			self.acted = None;
		}
		self.overlays.clear();
		self.overlays.extend(overlays().cloned());
		#[cfg(hosts)]
		if prompt != self.prompt {
			self.question += 1;
		}
		self.prompt = prompt;
	}

	/// It is in `state` from now on (since before, when it already was),
	/// saying `message`.
	fn enter(&mut self, state: AttentionState, message: String, noticed: bool) {
		if self.state != state {
			self.transition(state, &message);
		}
		self.message = message;
		self.noticed = noticed;
	}

	/// A different record or state is new work, even when another record
	/// was already waiting or finished.
	fn transition(&mut self, state: AttentionState, message: &str) {
		self.state = state;
		self.since = Instant::now();
		#[cfg(hosts)]
		{
			if self.entered.len() == MAX_ENTERED {
				self.entered.remove(0);
			}
			self.entered.push((state, message.to_owned()));
			self.question += 1;
			self.began = SystemTime::now();
		}
		#[cfg(not(hosts))]
		let _ = message;
	}
}

/// What the followers were told.
#[derive(Debug, Default)]
pub(super) struct Feed {
	/// The last summary they got, its ages left out.
	last:    Option<Summary>,
	/// When the summary was last compared with it.
	checked: Option<Instant>,
	/// The loop turned since without comparing, too soon after
	/// `checked`: it compares once [`SUMMARY_EVERY`] passed.
	owed:    bool,
}

impl Pane {
	/// What to call it: the title its program set, else its program's
	/// name.
	pub(super) fn label(&self) -> String {
		let title = self.term.screen().title();
		if title.is_empty() {
			Path::new(&self.program)
				.file_name()
				.map_or_else(|| self.program.clone(), |name| name.to_string_lossy().into_owned())
		} else {
			title.to_owned()
		}
	}

	/// What a [`Summary`] tells of it as pane `pane`, `shown` or not, its
	/// age left out.
	fn summary(&self, pane: u64, shown: bool) -> PaneSummary {
		PaneSummary {
			pane,
			window: self.window.clone(),
			label: self.label(),
			program: self.program.clone(),
			cwd: self.dir().to_string_lossy().into_owned(),
			state: self.attention.state,
			message: self.attention.message.clone(),
			state_ms: 0,
			approval: self
				.attention
				.prompt
				.as_ref()
				.and_then(Prompt::tool_approval),
			shown,
		}
	}
}

impl Daemon {
	/// Client `from` follows the panes' attention from `now` on (`on`), or
	/// stops ([`Request::Attention`]): one that starts hears how they stand
	/// at once.
	pub(super) fn follow_attention(&mut self, from: u64, on: bool, now: Instant) {
		let Some(client) = self.clients.get_mut(&from).filter(|c| c.conn.ready) else {
			return;
		};
		client.attention = on;
		if !on {
			return;
		}
		let outdated = self.outdated(now);
		let summary = self.summary(outdated);
		self.send(from, &Reply::Attention(self.aged(summary.clone(), now)));
		// The first follower has heard everything: the others are still
		// owed what changed since their last.
		let alone = !self
			.clients
			.iter()
			.any(|(&id, c)| id != from && c.attention);
		if alone {
			self.feed = Feed { last: Some(summary), checked: Some(now), owed: false };
		}
	}

	/// Tells the followers how the panes stand at `now` when that changed
	/// since they were last told, comparing at most once per
	/// [`SUMMARY_EVERY`]: a turn that comes sooner leaves it to the one
	/// [`Daemon::attention_wait`] wakes the loop for.
	pub(super) fn attention_due(&mut self, now: Instant) {
		if !self.clients.values().any(|c| c.attention) {
			self.feed.owed = false;
			return;
		}
		let soon = self
			.feed
			.checked
			.is_some_and(|at| now.saturating_duration_since(at) < SUMMARY_EVERY);
		if soon {
			self.feed.owed = true;
			return;
		}
		self.feed.owed = false;
		self.feed.checked = Some(now);
		let outdated = self.outdated(now);
		let summary = self.summary(outdated);
		if self.feed.last.as_ref() == Some(&summary) {
			return;
		}
		self.feed.last = Some(summary.clone());
		let Some(frame) = framed(&Reply::Attention(self.aged(summary, now))) else {
			return;
		};
		for client in self.clients.values().filter(|c| c.attention) {
			let _ = client.conn.tx.send(frame.clone());
		}
	}

	/// Milliseconds from `now` until the followers' summary is compared
	/// again ([`Daemon::attention_due`]); `None` while no comparison is
	/// owed.
	pub(super) fn attention_wait(&self, now: Instant) -> Option<i32> {
		let at = self.feed.checked.filter(|_| self.feed.owed)? + SUMMARY_EVERY;
		let left = at.saturating_duration_since(now).as_millis();
		Some(i32::try_from(left).unwrap_or(i32::MAX))
	}

	/// How many panes' programs run, and how many of those are agents
	/// mid-turn: what stopping the daemon ends
	/// ([`Stop`](super::wire::Stop)).
	pub(super) fn running(&self) -> (u32, u32) {
		let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
		let running = || {
			self
				.panes
				.values()
				.filter(|p| p.shadow.is_none() && p.exited.is_none())
		};
		let working = running().filter(|p| p.attention.state == AttentionState::Working);
		(count(running().count()), count(working.count()))
	}

	/// How the panes stand and who looks at them, the panes' ages left out
	/// ([`Daemon::aged`]) so that two summaries differ only by what changed;
	/// `outdated`: a build was installed over the daemon's
	/// ([`Daemon::outdated`]).
	fn summary(&self, outdated: bool) -> Summary {
		let windows = || {
			self
				.clients
				.iter()
				.filter(|(_, c)| c.conn.ready && c.conn.kind.is_window() && !c.key.closed)
		};
		let panes: Vec<PaneSummary> = self
			.panes
			.iter()
			.filter(|(_, p)| p.shadow.is_none())
			.map(|(&pane, p)| p.summary(pane, windows().any(|(_, c)| c.view.shown.contains(&pane))))
			.collect();
		let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
		let in_state =
			|state: AttentionState| count(panes.iter().filter(|p| p.state == state).count());
		let running = self
			.panes
			.values()
			.filter(|p| p.shadow.is_none() && p.exited.is_none())
			.count();
		// A window showing every window shows no key of its own.
		let mut attached: Vec<String> = windows()
			.filter(|(_, c)| !c.key.every)
			.map(|(_, c)| c.key.window.clone())
			.collect();
		attached.sort_unstable();
		attached.dedup();
		let mut clients: Vec<ClientSummary> = windows()
			.map(|(&conn, c)| ClientSummary {
				conn,
				kind: c.conn.kind,
				window: c.key.window.clone(),
				focused: self.windows.focused == Some(conn),
				label: (c.conn.kind == ClientKind::Remote).then(|| c.conn.identity.to_string()),
			})
			.collect();
		clients.sort_unstable_by_key(|c| c.conn);
		Summary {
			running: count(running),
			working: in_state(AttentionState::Working),
			waiting: in_state(AttentionState::Waiting),
			panes,
			attached,
			kept: self
				.windows
				.layouts
				.keys()
				.filter(|key| *key != QUICK_WINDOW && !self.shows(key))
				.cloned()
				.collect(),
			clients,
			outdated,
		}
	}

	/// `summary` with how long each pane has been in its state at `now`.
	fn aged(&self, mut summary: Summary, now: Instant) -> Summary {
		for pane in &mut summary.panes {
			if let Some(p) = self.panes.get(&pane.pane) {
				let ms = now.saturating_duration_since(p.attention.since).as_millis();
				pane.state_ms = u64::try_from(ms).unwrap_or(u64::MAX);
			}
		}
		summary
	}
}
