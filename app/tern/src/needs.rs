//! The needs-you model: what waits on you across every tab and session, as
//! items a desktop window shows as cards until each is resolved.
//!
//! A pane waits on you while its program says it is blocked (OSC 7501), or,
//! reporting no status, sent a notification (an [`Alert::Waiting`] inbox
//! entry) that no Return answered while the command it ran goes on, or
//! stopped to ask for a password
//! ([`awaits_password`](crate::session::Pane::awaits_password)), which only
//! its pane takes. A
//! program saying it failed ([`Alert::Failed`], an agent's turn) stays while
//! its inbox entry does: seeing its pane, dismissing it or closing the pane
//! ends it. Completions, failed commands ([`inbox::command_failed`], a
//! banner's) and bells never come here; panes of a muted tab neither.
//!
//! Each item has a [`Group`] (what kind of answer it wants), the document
//! time the window first saw it (callers pass `now`: never the wall clock),
//! and what the user did with it:
//! - **Later** ([`Needs::later`]) takes it off the stage, **Snooze**
//!   ([`Needs::snooze`]) for [`SNOOZE_MS`]; both keep it in the Notification
//!   Center and answer nothing. Its pane asking again (it starts waiting anew,
//!   a new waiting entry, another structured prompt) brings it back.
//! - **Answered** from its card ([`Needs::answer`], [`Needs::reply`],
//!   [`Needs::send_return`]): it says so for [`ANSWERED_MS`], then stays out of
//!   sight until its pane stops waiting or asks again.
//!
//! A wait stays on the stage while its pane is merely in sight (focused, the
//! window focused, a peeked or summoned pane too). Once you press in that
//! pane or send its program input ([`Needs::attend`]), you answer it there:
//! it is off the stage until its pane leaves sight still waiting. A failure
//! in sight is off the stage while it stays so: seeing its pane reads it.
//! [`Needs::stacks`] orders what shows: oldest first within a group, groups
//! by their oldest item, failures last; items of a group asking the same
//! thing from different panes fold into one [`Card`].

use std::borrow::Cow;

use stencil_i18n::tr;
use stencil_term::{
	Screen,
	status::{Blocker, State},
	surface::Derived,
};
use web_time::Instant;

use crate::{
	attention::{self, Answer, AskKind, Prompt},
	inbox::{self, Kind},
	session::{Alert, Session},
};

/// How long a card answered in place says so before it leaves (ms).
pub const ANSWERED_MS: f64 = 700.0;
/// How long Snooze keeps an item off the stage (ms, document clock).
pub const SNOOZE_MS: f64 = 10.0 * 60.0 * 1000.0;

/// What kind of answer an item wants: one stack per group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
	/// A tool approval or permission.
	Approvals,
	/// A question, with options or free text.
	Questions,
	/// A plan to approve.
	Plans,
	/// A login, token or credential (OSC 7501 `kind=auth`), or a password a
	/// program stopped to ask for.
	SignIns,
	/// It waits on you without saying for what.
	Waiting,
	/// A program said it failed.
	Failed,
}

impl Group {
	/// The group of a pane waiting on structured prompt `kind`, else on what
	/// its blocked status record says (`blocker`), else on nothing said.
	pub const fn of(kind: Option<AskKind>, blocker: Option<Blocker>) -> Self {
		match (kind, blocker) {
			(Some(AskKind::Permission), _) | (None, Some(Blocker::Permission)) => Self::Approvals,
			(Some(AskKind::Question), _) | (None, Some(Blocker::Question)) => Self::Questions,
			(Some(AskKind::Plan), _) => Self::Plans,
			(None, Some(Blocker::Auth)) => Self::SignIns,
			(None, None) => Self::Waiting,
		}
	}

	/// Its machine name (state JSON, class names).
	pub const fn key(self) -> &'static str {
		match self {
			Self::Approvals => "approvals",
			Self::Questions => "questions",
			Self::Plans => "plans",
			Self::SignIns => "sign-ins",
			Self::Waiting => "waiting",
			Self::Failed => "failed",
		}
	}

	/// Its name, as a stack's header says it.
	pub fn name(self) -> Cow<'static, str> {
		match self {
			Self::Approvals => tr!("stage.needs.approvals"),
			Self::Questions => tr!("stage.needs.questions"),
			Self::Plans => tr!("stage.needs.plans"),
			Self::SignIns => tr!("stage.needs.sign_ins"),
			Self::Waiting => tr!("stage.needs.waiting"),
			Self::Failed => tr!("stage.needs.failed"),
		}
	}
}

/// Which item: stable while it lives (a card's DOM key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
	/// Pane N waits on you.
	Waits(u64),
	/// Pane N's inbox entry of this kind says it failed.
	Failed(u64, Kind),
}

impl Key {
	/// Its pane.
	pub const fn pane(self) -> u64 {
		match self {
			Self::Waits(pane) | Self::Failed(pane, _) => pane,
		}
	}
}

/// What an answer from a card did, as its card says before it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	/// Allowed once.
	Allowed,
	/// Allowed for this session.
	AllowedSession,
	/// A plan approved.
	Approved,
	/// Denied.
	Denied,
	/// An option, a reply or a Return went.
	Answered,
}

impl Outcome {
	/// What `answer` to a prompt of kind `kind` did.
	pub const fn of(answer: Answer, kind: AskKind) -> Self {
		match (answer, kind) {
			(Answer::Deny, _) => Self::Denied,
			(Answer::Option(_), _) | (_, AskKind::Question) => Self::Answered,
			(Answer::Once | Answer::Session, AskKind::Plan) => Self::Approved,
			(Answer::Once, AskKind::Permission) => Self::Allowed,
			(Answer::Session, AskKind::Permission) => Self::AllowedSession,
		}
	}

	/// What the card says.
	pub fn label(self) -> Cow<'static, str> {
		match self {
			Self::Allowed => tr!("stage.needs.allowed_once"),
			Self::AllowedSession => tr!("stage.needs.allowed_for_this_session"),
			Self::Approved => tr!("stage.needs.approved"),
			Self::Denied => tr!("stage.needs.denied"),
			Self::Answered => tr!("stage.needs.answered"),
		}
	}
}

/// Where an item answered from its card stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answered {
	/// Its card says the outcome until this document time (ms).
	Says(Outcome, f64),
	/// Said; its pane still waits on what was answered: out of sight until
	/// it stops waiting or asks again.
	Gone,
}

/// One thing that needs you: a pane waiting, or a failure unread. Views
/// read it; [`Needs`] changes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
	/// Which.
	pub key:      Key,
	/// Its stack.
	pub group:    Group,
	/// The inbox alert its icon's badge shows ([`Alert::Waiting`] for a
	/// wait).
	pub alert:    Alert,
	/// What it asks: the structured prompt's text, else the program's status
	/// message, else the notification or inbox entry.
	pub title:    String,
	/// The structured prompt it waits on, every option read
	/// ([`attention::prompt_all`]).
	pub prompt:   Option<Prompt>,
	/// It waits on a notification: a Return answers it
	/// ([`Needs::send_return`]).
	pub notice:   bool,
	/// Text typed into its terminal can answer it ([`Needs::reply`]): it
	/// waits on no structured prompt.
	pub reply:    bool,
	/// When the window first saw it (document clock, ms).
	pub since:    f64,
	/// When its inbox entry last happened (a failure's "4m ago"); `None` for
	/// a wait and in headless runs.
	pub at:       Option<Instant>,
	/// Its inbox entry (a failure's: dismissing the card dismisses it).
	pub seq:      Option<u64>,
	/// Put off for later: off the stage until its pane asks again.
	pub later:    bool,
	/// Snoozed: off the stage until this document time (ms).
	pub snoozed:  Option<f64>,
	/// Its pane is focused in sight: a failure is off the stage while it
	/// stays so; a wait once you answer it there ([`Needs::attend`]).
	pub in_sight: bool,
	/// Answered from its card.
	pub answered: Option<Answered>,
	/// It still waits, or its entry is still there, as of the last sync.
	live:         bool,
	/// You pressed in its pane or sent its program input while it waited;
	/// cleared once its pane leaves sight.
	attended:     bool,
}

impl Item {
	/// How long it has waited at document time `now` (ms).
	pub const fn waited(&self, now: f64) -> f64 {
		(now - self.since).max(0.0)
	}

	/// Whether it shows on `shelf`.
	pub const fn on(&self, shelf: Shelf) -> bool {
		let said = !matches!(self.answered, Some(Answered::Gone));
		match shelf {
			Shelf::Stage => {
				let seen = self.in_sight && (self.attended || matches!(self.key, Key::Failed(..)));
				said && !self.later && self.snoozed.is_none() && !seen
			},
			Shelf::Center => said,
		}
	}
}

/// Where items show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shelf {
	/// The stage's stacks: neither put off, snoozed, a failure in sight nor
	/// a wait you answer in sight.
	Stage,
	/// The Notification Center's Needs you: every live item.
	Center,
}

/// One card: an item, or several of a group asking the same thing from
/// different panes (folded, "×N"), oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
	/// Its items, oldest first; the first is its front.
	pub keys: Vec<Key>,
	/// The normalized title its items share.
	fold:     String,
}

impl Card {
	/// The item it shows.
	pub fn front(&self) -> Key {
		self.keys[0]
	}
}

/// One group's cards, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stack {
	/// Its group.
	pub group: Group,
	/// Its cards, oldest first.
	pub cards: Vec<Card>,
}

/// A program reporting no status that waits on its notification.
#[derive(Clone, Debug)]
struct Notice {
	/// Its pane.
	pane:     u64,
	/// Its shell's command count as it notified: that command ending ends
	/// the wait.
	command:  u64,
	/// What the notification said.
	said:     String,
	/// A Return went to it since.
	answered: bool,
}

impl Notice {
	/// Whether it still waits in session `s`: no Return went, its pane runs
	/// its program and the command it notified from goes on.
	fn waits(&self, s: &Session) -> bool {
		let Some(pane) = s.pane(self.pane).filter(|p| p.term.is_some()) else {
			return false;
		};
		let commands = &pane.commands;
		!self.answered
			&& commands.generation == self.command
			&& commands.finished != Some(self.command)
	}
}

/// What one sync reads of an item.
struct Fresh {
	key:      Key,
	group:    Group,
	alert:    Alert,
	title:    String,
	prompt:   Option<Prompt>,
	notice:   bool,
	reply:    bool,
	at:       Option<Instant>,
	seq:      Option<u64>,
	in_sight: bool,
}

/// The window's needs-you items and the waits behind them
/// (`Tern::needs`, synced before the stage each render).
#[derive(Debug, Default)]
pub struct Needs {
	/// Every item, live or saying it was answered.
	items:   Vec<Item>,
	/// The programs reporting no status that wait on a notification.
	notices: Vec<Notice>,
	/// Inbox entries numbered below it were read already.
	next:    u64,
	/// The structured prompt each waiting pane's live surface held when last
	/// read: a sync reads a surface again only once its document changed.
	asked:   stencil_hash::HashMap<u64, Asked>,
}

/// The prompt a pane's live surface `surface` asked at one revision of its
/// document ([`attention::prompt_all`], which reads that document alone).
#[derive(Debug)]
struct Asked {
	surface: String,
	prompt:  Derived<Option<Prompt>>,
}

/// [`attention::prompt_all`] of `screen`, pane `pane`'s, reusing what
/// `asked` read of the same surface at the same document revision.
fn asked(
	asked: &mut stencil_hash::HashMap<u64, Asked>,
	pane: u64,
	screen: &Screen,
) -> Option<Prompt> {
	let Some(surface) = screen.surfaces().live() else {
		asked.remove(&pane);
		return None;
	};
	let epoch = surface.doc().epoch();
	if let Some(seen) = asked.get(&pane).filter(|a| a.surface == surface.id())
		&& let Some(prompt) = seen.prompt.get(epoch)
	{
		return prompt.clone();
	}
	let prompt = attention::prompt_all(screen, "");
	let mut read = Derived::default();
	read.set(epoch, prompt.clone());
	asked.insert(pane, Asked { surface: surface.id().to_owned(), prompt: read });
	prompt
}

impl Needs {
	/// Brings the items up to session `s` at document time `now`: new waits
	/// and failures come in, stamped `now`; those resolved go (an answered
	/// one once its outcome was said); snoozes due end. True when anything
	/// a view shows changed.
	pub fn sync(&mut self, s: &Session, now: f64) -> bool {
		let from = std::mem::replace(&mut self.next, s.inbox.next());
		// A waiting entry since is its pane asking again; an ordinary
		// notification also starts (or renews) its own wait.
		let mut again = Vec::new();
		for e in s
			.inbox
			.entries()
			.iter()
			.rev()
			.filter(|e| e.seq >= from && e.alert == Alert::Waiting)
		{
			again.push(e.pane);
			if e.kind() != Kind::Waiting {
				continue;
			}
			let Some(pane) = s.pane(e.pane).filter(|p| p.term.is_some()) else {
				continue;
			};
			let notice = Notice {
				pane:     e.pane,
				command:  pane.commands.generation,
				said:     e.detail.clone(),
				answered: false,
			};
			match self.notices.iter_mut().find(|n| n.pane == e.pane) {
				Some(n) => *n = notice,
				None => self.notices.push(notice),
			}
		}
		self.notices.retain(|n| n.waits(s));
		let sight = s.window_focused.then(|| s.focus_id()).flatten();
		let mut changed = false;
		let mut seen = Vec::new();
		for pane in &s.panes {
			let Some(term) = &pane.term else {
				continue;
			};
			let notice = self.notices.iter().find(|n| n.pane == pane.id);
			// Read the non-blocking summary first so panes that aren't blocked
			// never wait on a background parser's screen lease.
			let blocked = pane.state() == Some(State::Blocked);
			let password = !blocked && pane.awaits_password();
			if !(blocked || password || notice.is_some()) || muted(s, pane.id) {
				continue;
			}
			let record = blocked
				.then(|| pane.status().filter(|r| r.state == State::Blocked))
				.flatten();
			let prompt = asked(&mut self.asked, pane.id, term.screen());
			// What an outline's program asks is on its way: a Return or text
			// could answer a choice nobody saw.
			let loading = term.with_screen_summary(|s| s.outline);
			let blocker = if password {
				Some(Blocker::Auth)
			} else {
				record.and_then(|r| r.blocker)
			};
			let group = Group::of(prompt.as_ref().map(|p| p.kind), blocker);
			let title = said(prompt.as_ref().map(|p| p.text.clone()))
				.or_else(|| said(record.and_then(|r| r.msg.clone())))
				.or_else(|| {
					if password {
						said(Some(tr!("cli.inbox.waiting_for_a_password").into_owned()))
					} else if blocked {
						said(
							s.inbox
								.entries()
								.iter()
								.find(|e| e.pane == pane.id && e.kind() == Kind::StatusWait)
								.map(|e| e.detail.clone()),
						)
					} else {
						said(notice.map(|n| n.said.clone()))
					}
				})
				.unwrap_or_else(|| inbox::phrase(Alert::Waiting));
			let fresh = Fresh {
				key: Key::Waits(pane.id),
				group,
				alert: Alert::Waiting,
				title,
				// A card shows what is typed in it, and a Return alone is a wrong
				// password.
				reply: prompt.is_none() && !loading && !password,
				prompt,
				notice: notice.is_some() && !loading && !password,
				at: None,
				seq: None,
				in_sight: sight == Some(pane.id),
			};
			seen.push(fresh.key);
			changed |= self.put(fresh, again.contains(&pane.id), now);
		}
		self
			.asked
			.retain(|pane, _| seen.contains(&Key::Waits(*pane)));
		for e in s
			.inbox
			.entries()
			.iter()
			.filter(|e| e.alert == Alert::Failed)
		{
			let Some(pane) = s.pane(e.pane) else {
				continue;
			};
			let fresh = Fresh {
				key:      Key::Failed(e.pane, Kind::of(e.alert)),
				group:    Group::Failed,
				alert:    e.alert,
				title:    inbox::line(e.alert, &pane.label(), &e.detail).0,
				prompt:   None,
				notice:   false,
				reply:    false,
				at:       e.at,
				seq:      Some(e.seq),
				in_sight: sight == Some(e.pane),
			};
			seen.push(fresh.key);
			changed |= self.put(fresh, false, now);
		}
		let before = self.items.len();
		self.items.retain_mut(|item| {
			if item.live && !seen.contains(&item.key) {
				item.live = false;
				changed = true;
			}
			match item.answered {
				Some(Answered::Says(_, until)) if now >= until => {
					item.answered = Some(Answered::Gone);
					changed = true;
				},
				_ => {},
			}
			if item.snoozed.is_some_and(|until| now >= until) {
				item.snoozed = None;
				changed = true;
			}
			item.live || matches!(item.answered, Some(Answered::Says(..)))
		});
		changed || self.items.len() != before
	}

	/// Takes in what a sync read of item `fresh.key` at `now`; `again`: its
	/// pane asked anew. True when anything shown changed.
	fn put(&mut self, fresh: Fresh, again: bool, now: f64) -> bool {
		let Some(item) = self.items.iter_mut().find(|i| i.key == fresh.key) else {
			self.items.push(Item {
				key:      fresh.key,
				group:    fresh.group,
				alert:    fresh.alert,
				title:    fresh.title,
				prompt:   fresh.prompt,
				notice:   fresh.notice,
				reply:    fresh.reply,
				since:    now,
				at:       fresh.at,
				seq:      fresh.seq,
				later:    false,
				snoozed:  None,
				in_sight: fresh.in_sight,
				answered: None,
				live:     true,
				attended: false,
			});
			return true;
		};
		let renewed = again
			|| item.seq.is_some_and(|seq| fresh.seq != Some(seq))
			|| matches!((&item.prompt, &fresh.prompt), (Some(was), Some(is)) if was != is);
		let mut changed = set(&mut item.live, true);
		if renewed {
			changed |= set(&mut item.later, false);
			changed |= set(&mut item.snoozed, None);
			changed |= set(&mut item.answered, None);
		}
		changed |= set(&mut item.group, fresh.group);
		changed |= set(&mut item.alert, fresh.alert);
		changed |= set(&mut item.title, fresh.title);
		changed |= set(&mut item.prompt, fresh.prompt);
		changed |= set(&mut item.notice, fresh.notice);
		changed |= set(&mut item.reply, fresh.reply);
		changed |= set(&mut item.at, fresh.at);
		changed |= set(&mut item.seq, fresh.seq);
		// Out of sight it needs you again, whatever you did in it.
		if !fresh.in_sight {
			changed |= set(&mut item.attended, false);
		}
		changed | set(&mut item.in_sight, fresh.in_sight)
	}

	/// Every item, live or saying it was answered, in no order.
	pub fn items(&self) -> &[Item] {
		&self.items
	}

	/// Item `key`.
	pub fn item(&self, key: Key) -> Option<&Item> {
		self.items.iter().find(|i| i.key == key)
	}

	/// What shows on `shelf`, in stacks: groups by their oldest item (failures
	/// last), cards and the items folded in them oldest first.
	pub fn stacks(&self, shelf: Shelf) -> Vec<Stack> {
		let mut shown: Vec<&Item> = self.items.iter().filter(|i| i.on(shelf)).collect();
		shown.sort_by(|a, b| {
			a.since
				.total_cmp(&b.since)
				.then(a.key.pane().cmp(&b.key.pane()))
		});
		let mut stacks: Vec<Stack> = Vec::new();
		for item in shown {
			let at = stacks
				.iter()
				.position(|s| s.group == item.group)
				.unwrap_or_else(|| {
					stacks.push(Stack { group: item.group, cards: Vec::new() });
					stacks.len() - 1
				});
			let cards = &mut stacks[at].cards;
			let fold = fold(&item.title);
			let pane = item.key.pane();
			match cards
				.iter_mut()
				.find(|c| c.fold == fold && !c.keys.iter().any(|k| k.pane() == pane))
			{
				Some(card) => card.keys.push(item.key),
				None => cards.push(Card { keys: vec![item.key], fold }),
			}
		}
		stacks.sort_by_key(|s| s.group == Group::Failed);
		stacks
	}

	/// Whether pane `pane` waits on you, as of the last sync: the summoned
	/// panes go back once it says no ([`crate::view::summon`]).
	pub fn waits(&self, pane: u64) -> bool {
		self
			.items
			.iter()
			.any(|i| i.key == Key::Waits(pane) && i.live)
	}

	/// Since when pane `pane` waits on you (document clock, ms): its ring
	/// lights once it waited long.
	pub fn waiting_since(&self, pane: u64) -> Option<f64> {
		self
			.items
			.iter()
			.find(|i| i.key == Key::Waits(pane) && i.live)
			.map(|i| i.since)
	}

	/// The next document time (ms) after `now` a sync changes something
	/// without the session doing anything: an outcome said, a snooze due.
	pub fn next_wake(&self, now: f64) -> Option<f64> {
		self
			.items
			.iter()
			.flat_map(|i| {
				let said = match i.answered {
					Some(Answered::Says(_, until)) => Some(until),
					_ => None,
				};
				said.into_iter().chain(i.snoozed)
			})
			.filter(|&at| at > now)
			.min_by(f64::total_cmp)
	}

	/// You pressed in pane `pane` or sent its program input (keys, text, a
	/// paste): you answer its wait there, so its card is off the stage while
	/// the pane stays in sight, the pane's next asks included. False when it
	/// does not wait or was attended already.
	pub fn attend(&mut self, pane: u64) -> bool {
		self
			.items
			.iter_mut()
			.find(|i| i.key == Key::Waits(pane) && i.live)
			.is_some_and(|item| set(&mut item.attended, true))
	}

	/// Puts item `key` off for later (× on its card): off the stage until its
	/// pane asks again; false when there is none.
	pub fn later(&mut self, key: Key) -> bool {
		let Some(item) = self.items.iter_mut().find(|i| i.key == key) else {
			return false;
		};
		item.later = true;
		item.snoozed = None;
		true
	}

	/// Snoozes item `key` at document time `now`: off the stage for
	/// [`SNOOZE_MS`], or until its pane asks again; false when there is none.
	pub fn snooze(&mut self, key: Key, now: f64) -> bool {
		let Some(item) = self.items.iter_mut().find(|i| i.key == key) else {
			return false;
		};
		item.later = false;
		item.snoozed = Some(now + SNOOZE_MS);
		true
	}

	/// × on item `key`'s card: a failure's inbox entry is dismissed (the item
	/// goes), a wait is put off for later ([`Self::later`]). False when there
	/// is none.
	pub fn close(&mut self, s: &mut Session, key: Key) -> bool {
		if matches!(key, Key::Waits(_)) {
			return self.later(key);
		}
		let Some(at) = self.items.iter().position(|i| i.key == key) else {
			return false;
		};
		let item = self.items.remove(at);
		if let Some(seq) = item.seq {
			s.dismiss_entry(seq);
		}
		true
	}

	/// Ages every item by `ms` (the `needs age` world command: headless
	/// clocks do not run on their own).
	pub fn age(&mut self, ms: f64) {
		for item in &mut self.items {
			item.since -= ms;
			if let Some(until) = &mut item.snoozed {
				*until -= ms;
			}
			if let Some(Answered::Says(_, until)) = &mut item.answered {
				*until -= ms;
			}
		}
	}

	/// Answers the structured prompt item `key` waits on with `answer` at
	/// document time `now`, as its card offered it: false when it waits on
	/// none, its prompt changed since the last sync, or `answer` does not
	/// apply.
	pub fn answer(&mut self, s: &mut Session, key: Key, answer: Answer, now: f64) -> bool {
		let Some(item) = self.items.iter_mut().find(|i| i.key == key && i.live) else {
			return false;
		};
		let Some(asked) = s
			.pane(key.pane())
			.and_then(|p| p.term.as_ref())
			.and_then(|t| attention::prompt_all(t.screen(), ""))
			.filter(|asked| item.prompt.as_ref() == Some(asked))
		else {
			return false;
		};
		if !deliver(s, key.pane(), &asked, answer) {
			return false;
		}
		item.answered = Some(Answered::Says(Outcome::of(answer, asked.kind), now + ANSWERED_MS));
		true
	}

	/// Types `text` and a Return into the terminal of item `key`, which waits
	/// on no structured prompt, at document time `now`; false when it can't
	/// take a reply.
	pub fn reply(&mut self, s: &mut Session, key: Key, text: &str, now: f64) -> bool {
		if !self.item(key).is_some_and(|i| i.reply && i.live) {
			return false;
		}
		let Some(term) = s.pane_mut(key.pane()).and_then(|p| p.term.as_mut()) else {
			return false;
		};
		if !text.is_empty() {
			term.paste(text, Vec::new());
		}
		term.write(b"\r");
		self.returned(key.pane());
		self.say(key, Outcome::Answered, now)
	}

	/// Sends a Return to item `key`, which waits on a notification, at
	/// document time `now`; false when it waits on none.
	pub fn send_return(&mut self, s: &mut Session, key: Key, now: f64) -> bool {
		if !self.item(key).is_some_and(|i| i.notice && i.live) {
			return false;
		}
		let Some(term) = s.pane_mut(key.pane()).and_then(|p| p.term.as_mut()) else {
			return false;
		};
		term.write(b"\r");
		self.returned(key.pane());
		self.say(key, Outcome::Answered, now)
	}

	/// A Return went to pane `pane`'s program (typed into its grid, or sent
	/// from its card): a wait on its notification is answered. True when
	/// one was.
	pub fn returned(&mut self, pane: u64) -> bool {
		let Some(notice) = self
			.notices
			.iter_mut()
			.find(|n| n.pane == pane && !n.answered)
		else {
			return false;
		};
		notice.answered = true;
		true
	}

	/// Item `key`'s card says `outcome` from `now`; false when there is none.
	fn say(&mut self, key: Key, outcome: Outcome, now: f64) -> bool {
		let Some(item) = self.items.iter_mut().find(|i| i.key == key) else {
			return false;
		};
		item.answered = Some(Answered::Says(outcome, now + ANSWERED_MS));
		true
	}
}

/// Delivers `answer` to `prompt`, which pane `pane` waits on.
///
/// It goes through the prompt's surface events ([`Prompt::events`]), for a
/// needs-you card's buttons and a notification's ([`crate::view::notices`]).
/// False when `answer` does not apply or the pane runs no program.
pub fn deliver(s: &mut Session, pane: u64, prompt: &Prompt, answer: Answer) -> bool {
	let events = prompt.events(answer);
	if events.is_empty() {
		return false;
	}
	let Some(term) = s.pane_mut(pane).and_then(|p| p.term.as_mut()) else {
		return false;
	};
	for event in events {
		term.respond(|screen| screen.surface_event(&event));
	}
	true
}

/// `text` when it says anything.
fn said(text: Option<String>) -> Option<String> {
	text.filter(|t| !t.is_empty())
}

/// Whether pane `pane`'s tab is muted: nothing it does calls.
fn muted(s: &Session, pane: u64) -> bool {
	s.pane_tab(pane).is_some_and(|t| s.inbox.muted(t.id))
}

/// `title` folded for comparing asks: lowercase, runs of space as one.
fn fold(title: &str) -> String {
	let mut out = String::with_capacity(title.len());
	for word in title.split_whitespace() {
		if !out.is_empty() {
			out.push(' ');
		}
		out.extend(word.chars().flat_map(char::to_lowercase));
	}
	out
}

/// Sets `slot` to `value`; true when that changed it.
fn set<T: PartialEq>(slot: &mut T, value: T) -> bool {
	if *slot == value {
		return false;
	}
	*slot = value;
	true
}

#[cfg(test)]
mod tests {
	use stencil_term::{Inbox, Screen, Terminal};

	use super::*;
	use crate::{session::tests::Played, settings::Settings};

	/// Agents blocked on a permission, a question, a sign-in and on nothing
	/// said; at work again; a program that reports no status notifying.
	const PERMISSION: &[u8] =
		b"\x1b]7501;state=blocked:kind=permission:app=omp:msg=QWxsb3cgZWRpdD8=\x07";
	const QUESTION: &[u8] =
		b"\x1b]7501;state=blocked:kind=question:app=omp:msg=V2hpY2ggb25lPw==\x07";
	const AUTH: &[u8] = b"\x1b]7501;state=blocked:kind=auth:app=omp:msg=U2lnbiBpbg==\x07";
	const BLOCKED: &[u8] = b"\x1b]7501;state=blocked:app=omp:msg=UnVuIHRlc3RzPw==\x07";
	const WORKING: &[u8] = b"\x1b]7501;state=working:app=omp\x07";

	/// A focused window with four tabs, the last shown, each tab's pane
	/// running a program fed through its inbox.
	fn session() -> (Session, Vec<(u64, Inbox)>) {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut s = Session::new(settings, std::env::temp_dir(), true);
		s.set_wake(stencil_thread::Wake::Noop);
		for _ in 0..3 {
			s.new_tab();
		}
		let fed = (0..s.tabs.len())
			.map(|at| {
				let id = s.tabs[at].focus;
				let feed = Inbox::new();
				let term = Terminal::remote(Screen::new(80, 24), Played, &feed);
				s.pane_mut(id).expect("a pane").term = Some(term);
				(id, feed)
			})
			.collect();
		s.window_focused = true;
		(s, fed)
	}

	/// Pane `fed`'s program writes `bytes`; the session polls.
	fn play(s: &mut Session, fed: &(u64, Inbox), bytes: &[u8]) {
		fed.1.push(bytes);
		s.poll();
	}

	/// What `shelf` shows: per stack its group and its cards' panes.
	fn shows(needs: &Needs, shelf: Shelf) -> Vec<(Group, Vec<Vec<u64>>)> {
		needs
			.stacks(shelf)
			.into_iter()
			.map(|s| {
				let cards = s
					.cards
					.iter()
					.map(|c| c.keys.iter().map(|k| k.pane()).collect())
					.collect();
				(s.group, cards)
			})
			.collect()
	}

	#[test]
	fn a_card_follows_its_surface_question_as_it_changes() {
		let (mut s, fed) = session();
		let feed = Inbox::new();
		let screen = Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		s.pane_mut(fed[3].0).expect("a pane").term = Some(Terminal::remote(screen, Played, &feed));
		let pane = (fed[3].0, feed);
		let frame = |seq: u64, ops: serde_json::Value| {
			format!("\x1b_tsp;f;{}\x1b\\", serde_json::json!({"sf": "s1", "s": seq, "ops": ops}))
		};
		let open = format!(
			"\x1b_tsp;o;{}\x1b\\",
			serde_json::json!({"id": "s1", "mode": "inline", "role": "omp.session"})
		);
		let ask = frame(
			1,
			serde_json::json!([[
				"add", "layer", "s1", null,
				{"id": "layer", "k": "col", "c": [
					{"id": "ask", "k": "overlay", "p": {"role": "omp.overlay.ask"}, "c": [
						{"id": "ask.q", "k": "md", "p": {"role": "omp.ask.question", "md": "Which database?"}}
					]}
				]}
			]]),
		);
		play(&mut s, &pane, &[QUESTION, open.as_bytes(), ask.as_bytes()].concat());
		let mut needs = Needs::default();
		let title = |needs: &Needs| needs.item(Key::Waits(pane.0)).map(|i| i.title.clone());
		needs.sync(&s, 0.0);
		assert_eq!(title(&needs).as_deref(), Some("Which database?"));
		needs.sync(&s, 1.0);
		assert_eq!(title(&needs).as_deref(), Some("Which database?"));
		let reworded = frame(2, serde_json::json!([["set", "ask.q", {"md": "Which cache?"}]]));
		play(&mut s, &pane, reworded.as_bytes());
		needs.sync(&s, 2.0);
		assert_eq!(title(&needs).as_deref(), Some("Which cache?"));
	}

	#[test]
	fn a_structured_prompt_wins_then_what_the_status_says_then_waiting() {
		let cases = [
			(Some(AskKind::Plan), Some(Blocker::Permission), Group::Plans),
			(Some(AskKind::Question), None, Group::Questions),
			(Some(AskKind::Permission), Some(Blocker::Auth), Group::Approvals),
			(None, Some(Blocker::Permission), Group::Approvals),
			(None, Some(Blocker::Question), Group::Questions),
			(None, Some(Blocker::Auth), Group::SignIns),
			(None, None, Group::Waiting),
		];
		for (kind, blocker, group) in cases {
			assert_eq!(Group::of(kind, blocker), group, "{kind:?} {blocker:?}");
		}
	}

	#[test]
	fn a_failed_command_needs_nothing() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		s.record(fed[0].0, Alert::Done(1), String::from("cargo test · exit 1"));
		s.record(fed[1].0, Alert::Exited(130), String::from("exit 130 · /tmp"));
		needs.sync(&s, 0.0);
		assert!(needs.items().is_empty());
	}

	#[test]
	fn stacks_hold_the_oldest_first_and_failures_go_last() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		s.record(fed[0].0, Alert::Failed, String::from("Build failed"));
		needs.sync(&s, 0.0);
		play(&mut s, &fed[1], QUESTION);
		needs.sync(&s, 1000.0);
		play(&mut s, &fed[2], AUTH);
		needs.sync(&s, 2000.0);
		play(&mut s, &fed[0], PERMISSION);
		needs.sync(&s, 3000.0);
		assert_eq!(shows(&needs, Shelf::Stage), [
			(Group::Questions, vec![vec![fed[1].0]]),
			(Group::SignIns, vec![vec![fed[2].0]]),
			(Group::Approvals, vec![vec![fed[0].0]]),
			(Group::Failed, vec![vec![fed[0].0]]),
		]);
		let item = needs.item(Key::Waits(fed[1].0)).expect("its item");
		assert_eq!((item.title.as_str(), item.waited(5000.0)), ("Which one?", 4000.0));
		// A newcomer to a group goes behind; the group keeps its place.
		s.window_focused = false;
		play(&mut s, &fed[3], b"\x1b]7501;state=blocked:kind=question:msg=UnVuIHRlc3RzPw==\x07");
		needs.sync(&s, 4000.0);
		assert_eq!(
			shows(&needs, Shelf::Stage)[0],
			(Group::Questions, vec![vec![fed[1].0], vec![fed[3].0]])
		);
	}

	#[test]
	fn the_same_ask_from_different_panes_folds_into_one_card() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		play(&mut s, &fed[0], PERMISSION);
		needs.sync(&s, 0.0);
		play(&mut s, &fed[1], b"\x1b]7501;state=blocked:kind=permission:msg=YWxsb3cgIGVkaXQ/\x07");
		needs.sync(&s, 10.0);
		play(&mut s, &fed[2], b"\x1b]7501;state=blocked:kind=permission:msg=UnVuIHRlc3RzPw==\x07");
		needs.sync(&s, 20.0);
		assert_eq!(shows(&needs, Shelf::Stage), [(Group::Approvals, vec![
			vec![fed[0].0, fed[1].0],
			vec![fed[2].0]
		])]);
	}

	#[test]
	fn a_wait_ends_when_its_program_stops_waiting_or_its_pane_closes() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		play(&mut s, &fed[0], BLOCKED);
		play(&mut s, &fed[1], BLOCKED);
		assert!(needs.sync(&s, 0.0));
		assert!(!needs.sync(&s, 100.0), "nothing changed");
		assert_eq!(needs.item(Key::Waits(fed[0].0)).map(|i| i.group), Some(Group::Waiting));
		play(&mut s, &fed[0], WORKING);
		assert!(needs.sync(&s, 200.0));
		assert!(!needs.waits(fed[0].0) && needs.waits(fed[1].0));
		s.pane_mut(fed[1].0).expect("a pane").term = None;
		needs.sync(&s, 300.0);
		assert!(needs.items().is_empty());
	}

	#[test]
	fn a_notice_waits_until_a_return_or_its_entry_dismissed_failure_goes() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		s.record(fed[0].0, Alert::Waiting, String::from("Allow edit?"));
		s.record(fed[1].0, Alert::Failed, String::from("Build failed"));
		needs.sync(&s, 0.0);
		let item = needs.item(Key::Waits(fed[0].0)).expect("a wait");
		assert!(item.notice && item.reply && item.title == "Allow edit?");
		s.mark_read(fed[0].0);
		needs.sync(&s, 100.0);
		assert!(needs.waits(fed[0].0), "seen, it still waits");
		assert!(needs.returned(fed[0].0));
		needs.sync(&s, 200.0);
		assert!(!needs.waits(fed[0].0), "a Return answered it");
		let failed = Key::Failed(fed[1].0, Kind::Failed);
		assert!(needs.close(&mut s, failed));
		assert!(s.inbox.is_empty(), "its entry went with it");
		needs.sync(&s, 300.0);
		assert!(needs.items().is_empty());
	}

	#[test]
	fn an_answer_from_the_card_says_so_then_leaves() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		s.record(fed[0].0, Alert::Waiting, String::from("Continue?"));
		needs.sync(&s, 0.0);
		let key = Key::Waits(fed[0].0);
		assert!(needs.send_return(&mut s, key, 1000.0));
		needs.sync(&s, 1000.0 + ANSWERED_MS / 2.0);
		let item = needs.item(key).expect("still said");
		assert_eq!(item.answered, Some(Answered::Says(Outcome::Answered, 1000.0 + ANSWERED_MS)));
		assert!(item.on(Shelf::Stage));
		assert_eq!(needs.next_wake(1000.0), Some(1000.0 + ANSWERED_MS));
		needs.sync(&s, 1000.0 + ANSWERED_MS);
		assert!(needs.items().is_empty());
	}

	#[test]
	fn later_stays_off_the_stage_until_the_pane_asks_again() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		play(&mut s, &fed[0], BLOCKED);
		needs.sync(&s, 0.0);
		let key = Key::Waits(fed[0].0);
		assert!(needs.later(key));
		play(&mut s, &fed[0], BLOCKED);
		needs.sync(&s, 100.0);
		assert!(shows(&needs, Shelf::Stage).is_empty(), "still the same ask");
		assert_eq!(shows(&needs, Shelf::Center).len(), 1, "the Center keeps it");
		play(&mut s, &fed[0], b"\x1b]7501;state=blocked:id=tests:msg=UnVuIHRlc3RzPw==\x07");
		needs.sync(&s, 200.0);
		assert_eq!(shows(&needs, Shelf::Stage), [(Group::Waiting, vec![vec![fed[0].0]])]);
		assert_eq!(needs.waiting_since(fed[0].0), Some(0.0), "its clock kept running");
		// Asking anew after it stopped waiting starts a new clock.
		assert!(needs.later(key));
		play(&mut s, &fed[0], b"\x1b]7501;state=clear\x07");
		needs.sync(&s, 300.0);
		play(&mut s, &fed[0], BLOCKED);
		needs.sync(&s, 400.0);
		assert!(
			needs
				.item(key)
				.is_some_and(|i| i.on(Shelf::Stage) && i.since == 400.0)
		);
	}

	#[test]
	fn a_snooze_comes_back_when_due() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		play(&mut s, &fed[0], BLOCKED);
		needs.sync(&s, 0.0);
		let key = Key::Waits(fed[0].0);
		assert!(needs.snooze(key, 1000.0));
		assert_eq!(needs.next_wake(1000.0), Some(1000.0 + SNOOZE_MS));
		needs.sync(&s, 1000.0 + SNOOZE_MS - 1.0);
		assert!(shows(&needs, Shelf::Stage).is_empty());
		assert!(needs.sync(&s, 1000.0 + SNOOZE_MS));
		assert!(needs.item(key).is_some_and(|i| i.on(Shelf::Stage)));
	}

	#[test]
	fn a_wait_in_sight_stays_on_the_stage_a_failure_leaves_it() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		let here = &fed[3];
		assert_eq!(s.focus_id(), Some(here.0));
		play(&mut s, here, BLOCKED);
		s.record(here.0, Alert::Failed, String::from("Build failed"));
		needs.sync(&s, 0.0);
		assert_eq!(shows(&needs, Shelf::Stage), [(Group::Waiting, vec![vec![here.0]])]);
		s.window_focused = false;
		needs.sync(&s, 5000.0);
		assert_eq!(shows(&needs, Shelf::Stage), [
			(Group::Waiting, vec![vec![here.0]]),
			(Group::Failed, vec![vec![here.0]]),
		]);
		assert_eq!(needs.waiting_since(here.0), Some(0.0));
	}

	#[test]
	fn a_wait_answered_in_sight_leaves_the_stage_until_its_pane_leaves_sight() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		let here = &fed[3];
		play(&mut s, here, QUESTION);
		needs.sync(&s, 0.0);
		assert!(!needs.attend(fed[0].0), "a pane that waits on nothing");
		assert!(needs.attend(here.0));
		assert!(!needs.attend(here.0), "attended already");
		needs.sync(&s, 100.0);
		assert!(shows(&needs, Shelf::Stage).is_empty());
		assert_eq!(shows(&needs, Shelf::Center).len(), 1, "the Center keeps it");
		// Its next ask, answered in the same pane, stays off too.
		play(&mut s, here, b"\x1b]7501;state=blocked:kind=question:app=omp:msg=TmV4dD8=\x07");
		needs.sync(&s, 200.0);
		assert!(shows(&needs, Shelf::Stage).is_empty());
		// Left still waiting, it needs you again, its clock unchanged.
		s.window_focused = false;
		needs.sync(&s, 300.0);
		s.window_focused = true;
		needs.sync(&s, 400.0);
		assert_eq!(shows(&needs, Shelf::Stage), [(Group::Questions, vec![vec![here.0]])]);
		assert_eq!(needs.waiting_since(here.0), Some(0.0));
	}

	#[test]
	fn a_muted_tab_needs_nothing() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		play(&mut s, &fed[0], BLOCKED);
		let tab = s.pane_tab(fed[0].0).map(|t| t.id).expect("its tab");
		s.mute_tab(tab, true);
		needs.sync(&s, 0.0);
		assert!(needs.items().is_empty());
	}

	#[test]
	fn asks_fold_by_their_words_alone() {
		assert_eq!(fold("  Allow\tEDIT  src/a.rs? "), "allow edit src/a.rs?");
	}

	#[test]
	fn sync_reports_blocked_pane_via_summary_and_clears_when_working() {
		let (mut s, fed) = session();
		let mut needs = Needs::default();
		play(&mut s, &fed[0], WORKING);
		needs.sync(&s, 0.0);
		assert!(needs.items().is_empty());
		play(&mut s, &fed[0], PERMISSION);
		needs.sync(&s, 100.0);
		assert_eq!(shows(&needs, Shelf::Stage), [(Group::Approvals, vec![vec![fed[0].0]])]);
		play(&mut s, &fed[0], WORKING);
		needs.sync(&s, 200.0);
		assert!(needs.items().is_empty());
	}
}
