//! Pushing what the panes ask of their user to the phones that gave this
//! host a grant ([`Request::PushGrant`]; see the
//! [module docs](super::super#push)).
//!
//! The loop keeps the grants ([`Store`]) and looks every turn at how the
//! panes' attention changed ([`Daemon::push_due`]): each state a pane
//! entered is noted once where it changes ([`Attention`]), so a turn with
//! nothing new costs one pass over the panes, and none while no phone gave
//! a grant. What the policy decides ([`push::decide`]) is sealed and handed
//! to the sender's thread, whose answers come back as notes
//! ([`Daemon::push_outcome`]).
//!
//! A grant that asks for it has a live surface on its phone too
//! ([`Live`]): the same look posts it what the panes amount to
//! ([`activity::shown`]) whenever that changes, and the policy leaves it
//! the calls it announces. The approvals the panes ask get ids
//! ([`Asks`]); while a surface shows one, a thread collects the answers
//! given there, which the loop opens and gives the pane's program as the
//! approval's own buttons would ([`Daemon::push_answers`]).

use std::{
	collections::BTreeMap,
	path::PathBuf,
	sync::Arc,
	time::{Duration, Instant, SystemTime},
};

use super::{ClientKind, Daemon, Note, Notes, Pane, Reply};
#[cfg(doc)]
use super::{Request, attention::Attention};
use crate::{
	activity,
	attention::{Answer, AttentionState},
	daemon::{
		identity::{self, Actor},
		push::{
			self, ALERT_LIFE, Asks, Carried, Desk, End, Event, Fact, Grant, Heard, Kind, Looker,
			Outcome, Polled, Poller, Post, Push, Seen, Sender, Step, Store, Surface, Told, Watch,
			Watched,
		},
		wire::PushGrant,
	},
};

/// How long an answer that the host's user is gone stands before the system
/// is asked again: one who came back is found within it.
const DESK_EVERY: Duration = Duration::from_secs(1);

/// One grant's live surface on its phone, as the loop keeps it.
struct Live {
	/// How it stands with the gateway and what it was posted.
	surface: Surface,
	/// The calls the policy left to it that are not known to have reached
	/// the phone: pushed as notifications when its post does not.
	owed:    Vec<Owed>,
	/// The ids of the approvals its states were posted with: only those
	/// are answered through this grant, and they go when it goes.
	asked:   Vec<String>,
	/// The connection that handed the grant over last: its phone, while it
	/// is attached.
	conn:    Option<u64>,
	/// Its phone's app was in front at the last look.
	front:   bool,
}

/// A call the policy left to a live surface.
struct Owed {
	/// The notification that tells it otherwise.
	push:   Push,
	/// The number of the first state posted with it, and when the
	/// notification goes instead; `None` before one was.
	posted: Option<(u64, Instant)>,
}

impl Live {
	/// The surface of a grant handed over on connection `conn`, running
	/// (`runs`) or not as far as the host knows.
	const fn new(runs: bool, conn: Option<u64>) -> Self {
		Self { surface: Surface::new(runs), owed: Vec::new(), asked: Vec::new(), conn, front: false }
	}
}

/// Whether `call` still calls for the user, `panes` standing as they do: a
/// wait only while its pane waits.
fn calls(call: &Push, panes: &BTreeMap<u64, Pane>) -> bool {
	call.kind != Kind::NeedsYou
		|| panes
			.get(&call.pane)
			.is_some_and(|p| p.attention.state() == AttentionState::Waiting)
}

/// The calls `owed` to `grant` that a state posted to its live surface
/// carries: what its sender needs to end it in time for the notifications
/// that tell them otherwise.
fn carried(owed: &[Owed], grant: &Grant, panes: &BTreeMap<u64, Pane>) -> Vec<Carried> {
	owed
		.iter()
		.filter(|owed| calls(&owed.push, panes))
		.filter_map(|Owed { push, posted }| {
			posted.map(|(first, by)| Carried {
				first,
				by: push::falls_back(grant, push.kind).then_some(by),
			})
		})
		.collect()
}

/// The daemon's pushes.
pub(super) struct Pushes {
	/// The grants and what each phone shows.
	store:    Store,
	/// The thread posting to the gateways.
	sender:   Sender,
	/// How the panes stood at the last look.
	watched:  BTreeMap<u64, Watched>,
	/// When a push held back while somebody looked is due.
	next:     Option<Instant>,
	/// The panes of the last look: how many, their ids' sum and the sum of
	/// their question numbers. A pane that went since changes it, as ids
	/// are not used twice, and so does an approval asked or answered.
	panes:    Option<(usize, u64, u64)>,
	/// This host's name, as the phones show it.
	host:     String,
	/// The live surfaces, by grant: one per grant that asks for it.
	surfaces: BTreeMap<String, Live>,
	/// The ids of the approvals the panes ask.
	asks:     Asks,
	/// When an approval's id stops taking answers: its buttons leave the
	/// surfaces then.
	ask_due:  Option<Instant>,
	/// The threads collecting the answers given on the surfaces.
	poller:   Poller,
	/// Something the surfaces show changed that no pane's attention tells
	/// (a grant handed over, an approval answered): the next turn looks.
	stale:    bool,
	/// Asks the system how long ago the host's user last touched the
	/// machine ([`Pushes::idle_from`]); `None` asks nobody, and a focused
	/// window stands in for its user.
	idle:     Option<fn() -> Option<Duration>>,
	/// Where the host's user was when the system was last asked, and until
	/// when that stands.
	desk:     Option<(Desk, Instant)>,
	/// Until when the host's user holds back a push or the start of a
	/// surface, as last found: the loop looks again then.
	here:     Option<Instant>,
}

impl Pushes {
	/// The pushes of a daemon keeping its grants in `file`, its sender and
	/// its poller reporting through `notes`.
	pub(super) fn new(file: Option<PathBuf>, notes: &Arc<Notes>) -> Self {
		let store = Store::open(file);
		let surfaces = store
			.grants()
			.iter()
			.filter(|grant| grant.activity)
			.map(|grant| (grant.grant.clone(), Live::new(grant.live, None)))
			.collect();
		let (sent, polled) = (Arc::clone(notes), Arc::clone(notes));
		Self {
			store,
			sender: Sender::new(move |outcome| {
				sent.send(Note::Push(outcome));
			}),
			watched: BTreeMap::new(),
			next: None,
			panes: None,
			host: identity::hostname(),
			surfaces,
			asks: Asks::default(),
			ask_due: None,
			poller: Poller::new(move |answers| {
				polled.send(Note::Answers(answers));
			}),
			stale: false,
			idle: None,
			desk: None,
			here: None,
		}
	}

	/// Finds the host's user through `idle`, which says how long ago they
	/// last touched the machine: nothing is pushed to a phone while they
	/// are at it with a window open ([`Watch::Here`]).
	pub(super) const fn idle_from(&mut self, idle: fn() -> Option<Duration>) {
		self.idle = Some(idle);
	}

	/// Forgets how the panes stood: the next look is a first one.
	fn reset(&mut self) {
		self.watched.clear();
		self.next = None;
		self.panes = None;
	}
}

/// How long after the Unix epoch `time` is.
fn since_epoch(time: SystemTime) -> Duration {
	time
		.duration_since(SystemTime::UNIX_EPOCH)
		.unwrap_or_default()
}

/// Now, in Unix seconds.
fn unix_now() -> u64 {
	since_epoch(SystemTime::now()).as_secs()
}

/// Now, in Unix milliseconds.
fn unix_ms() -> u64 {
	u64::try_from(since_epoch(SystemTime::now()).as_millis()).unwrap_or(u64::MAX)
}

impl Daemon {
	/// Who client `from` is to the grants it gives, when the network
	/// service authenticated it: only such a client hands this host a
	/// gateway to post to, and only the one that gave a grant changes it.
	fn push_owner(&self, from: u64) -> Option<Actor> {
		self
			.clients
			.get(&from)
			.filter(|c| c.conn.kind == ClientKind::Remote)
			.map(|c| c.conn.identity.actor())
	}

	/// Client `from` hands the host `grant` ([`Request::PushGrant`] `id`):
	/// kept when it comes from a remote client, is well-formed and takes
	/// no other client's place, and answered either way.
	pub(super) fn push_grant(&mut self, from: u64, id: u64, grant: PushGrant) {
		let error = if let Some(owner) = self.push_owner(from) {
			let device = identity::sanitize(&grant.device);
			let first = self.push.store.grants().is_empty();
			let (given, activity) = (grant.grant.clone(), grant.activity);
			match self.push.store.grant(grant, &owner, unix_now()) {
				Ok(gone) => {
					// What hung on a grant that went, or on credentials
					// that changed, goes with it.
					for went in gone.iter().filter(|went| **went != given) {
						self.push_drop(went);
					}
					let replaced = gone.contains(&given);
					if replaced {
						self.push.sender.forget(&given);
					}
					let grants = self.push.store.grants().len();
					tracing::info!(from, %device, grants, activity, "push grant kept");
					// What the panes did before anybody could be told is
					// not news to a phone that asks now.
					if first {
						for pane in self.panes.values_mut() {
							pane.attention.take_entered();
						}
						self.push.reset();
					}
					self.surface_given(from, &given, activity, replaced);
					None
				},
				Err(error) => {
					tracing::warn!(from, %device, %error, "push grant refused");
					Some(error.to_string())
				},
			}
		} else {
			tracing::warn!(from, "push grant from a client that is not remote");
			Some(String::from("only a phone connected to this host may ask it for notifications"))
		};
		self.send(from, &Reply::PushGrant { id, error });
	}

	/// The client that gave grant `grant` handed it over on connection
	/// `from`, asking for its live surface (`activity`) or not, with other
	/// credentials than before (`replaced`) or the same. A surface it asks
	/// for is told how the panes stand at the next look, whatever the
	/// gateway said of the one before: the phone hands its grant over again
	/// when it has a new surface to post to. Credentials that changed leave
	/// nothing of what was sealed, asked or polled with the earlier ones.
	fn surface_given(&mut self, from: u64, grant: &str, activity: bool, replaced: bool) {
		let earlier = self.push.surfaces.remove(grant);
		if replaced || !activity {
			self.push.poller.forget(grant);
		}
		if activity {
			let runs = earlier.as_ref().is_some_and(|live| live.surface.runs());
			let (owed, asked) = earlier
				.filter(|_| !replaced)
				.map_or_default(|live| (live.owed, live.asked));
			let live = Live { owed, asked, ..Live::new(runs, Some(from)) };
			self.push.surfaces.insert(grant.to_owned(), live);
			// The answer to a post made before says nothing of this one.
			if let Some(given) = self.push.store.get(grant) {
				let seq = given.next_shown(unix_ms());
				self.push.store.posted(grant, seq, unix_now());
			}
		}
		self.asks_kept();
		self.push.stale = true;
	}

	/// Client `from` takes grant `grant` back ([`Request::PushRevoke`]):
	/// forgotten when that client gave it.
	pub(super) fn push_revoke(&mut self, from: u64, grant: &str) {
		let Some(owner) = self.push_owner(from) else {
			tracing::warn!(from, "push revoke from a client that is not remote");
			return;
		};
		match self.push.store.revoke(grant, &owner) {
			Ok(true) => {
				self.push_gone(grant);
				tracing::info!(from, "push grant revoked");
			},
			Ok(false) => {},
			Err(error) => tracing::warn!(from, %error, "push revoke refused"),
		}
	}

	/// Client `from`'s app came to the front or left it
	/// ([`Request::Presence`]).
	pub(super) fn presence(&mut self, from: u64, active: bool) {
		if let Some(client) = self.clients.get_mut(&from) {
			client.away = !active;
		}
	}

	/// Client `from` said something at `now`: when it is a phone whose
	/// live surface's state waits to be posted again, its token may have
	/// reached the gateway by now.
	pub(super) fn push_heard(&mut self, from: u64, now: Instant) {
		for live in self.push.surfaces.values_mut() {
			if live.conn == Some(from) {
				live.surface.heard(now);
			}
		}
	}

	/// Drops everything that hangs on grant `grant`, which went or is
	/// about to: what waits to be posted with it (notifications and its
	/// live surface's states), its surface with the calls left to it and
	/// the questions it was shown, and the poll for its answers.
	fn push_drop(&mut self, grant: &str) {
		self.push.sender.forget(grant);
		self.push.surfaces.remove(grant);
		self.push.poller.forget(grant);
		self.asks_kept();
	}

	/// Forgets the ids of the approvals no surface is left to show: with
	/// the last surface gone nothing answers them.
	fn asks_kept(&mut self) {
		if self.push.surfaces.is_empty() {
			self.push.asks = Asks::default();
			self.push.ask_due = None;
		}
	}

	/// Grant `grant` left the store: drops everything that hangs on it
	/// ([`Daemon::push_drop`]) and saves.
	fn push_gone(&mut self, grant: &str) {
		self.push_drop(grant);
		self.push.store.flush();
		if self.push.store.grants().is_empty() {
			self.push.reset();
		}
	}

	/// The attached clients that show panes, as the policy sees them.
	fn lookers(&self) -> impl Iterator<Item = Looker> {
		let focused = self.windows.focused;
		self
			.clients
			.iter()
			.filter(|(_, c)| c.conn.ready && !c.key.closed && c.conn.kind.is_window())
			.map(move |(&conn, c)| Looker {
				remote:  c.conn.kind == ClientKind::Remote,
				focused: focused == Some(conn),
				away:    c.away,
			})
	}

	/// Where the host's user is at `now`. The system is not asked again
	/// while they are known to be at the machine, and once in
	/// [`DESK_EVERY`] otherwise.
	fn desk(&mut self, now: Instant) -> Desk {
		let Some(idle) = self.push.idle else {
			return Desk::Unknown;
		};
		if let Some((desk, fresh)) = self.push.desk
			&& now < fresh
		{
			return desk;
		}
		let desk = Desk::of(idle(), now);
		let fresh = match desk {
			Desk::Here { until } => until,
			Desk::Away | Desk::Unknown => now + DESK_EVERY,
		};
		self.push.desk = Some((desk, fresh));
		desk
	}

	/// Who may see the panes ask at `now` ([`push::watch`]), noting until
	/// when the host's user holds things back.
	fn watch(&mut self, now: Instant) -> Watch {
		let lookers: Vec<Looker> = self.lookers().collect();
		// Only a window on the host makes its user count.
		let desk = if lookers.iter().any(|looker| !looker.remote) {
			self.desk(now)
		} else {
			Desk::Unknown
		};
		let watch = push::watch(&lookers, desk);
		self.push.here = match watch {
			Watch::Here { until } => Some(until),
			Watch::Nobody | Watch::Maybe => None,
		};
		watch
	}

	/// Whether the phone that handed a grant over on connection `conn` is
	/// attached, and whether its app is in front.
	fn phone(&self, conn: Option<u64>) -> (bool, bool) {
		let phone = conn
			.and_then(|conn| self.clients.get(&conn))
			.filter(|c| c.conn.ready && !c.key.closed);
		(phone.is_some(), phone.is_some_and(|c| !c.away))
	}

	/// Pushes what the panes' changes since the last call ask for at `now`,
	/// and what was held back until now or until whoever watched left, and
	/// posts the live surfaces what the panes amount to when that changed,
	/// their time came or the host's user who kept one from starting is
	/// gone. Runs every loop turn.
	pub(super) fn push_due(&mut self, now: Instant) {
		if self.push.store.grants().is_empty() {
			return;
		}
		let mut turned = false;
		let mut panes = (0, 0_u64, 0_u64);
		for (&id, pane) in self.panes.iter().filter(|(_, p)| p.shadow.is_none()) {
			turned |= pane.attention.turned();
			panes = (
				panes.0 + 1,
				panes.1.wrapping_add(id),
				panes.2.wrapping_add(pane.attention.question()),
			);
		}
		// Somebody holds back a push or the start of a surface: whether
		// they still do.
		let held = self.push.next.is_some()
			|| self
				.push
				.surfaces
				.values()
				.any(|live| live.surface.withheld());
		let watch = held.then(|| self.watch(now));
		let due = self
			.push
			.next
			.is_some_and(|at| at <= now || watch == Some(Watch::Nobody));
		let gone = !matches!(watch, Some(Watch::Here { .. }));
		let live = self.push.stale
			|| self.push.ask_due.is_some_and(|at| at <= now)
			|| self.push.surfaces.values().any(|live| {
				live.surface.next().is_some_and(|at| at <= now)
					|| live.front != self.phone(live.conn).1
					|| (gone && live.surface.withheld())
			});
		if !turned && !due && !live && self.push.panes == Some(panes) {
			return;
		}
		self.push.stale = false;
		let facts: Vec<Fact> = self
			.panes
			.iter_mut()
			.filter(|(_, p)| p.shadow.is_none())
			.map(|(&pane, p)| Fact {
				pane,
				label: p.label(),
				state: p.attention.state(),
				message: p.attention.message().to_owned(),
				entered: p.attention.take_entered(),
			})
			.collect();
		let watch = watch.unwrap_or_else(|| self.watch(now));
		let fronts: Vec<bool> = self
			.push
			.surfaces
			.values()
			.map(|live| self.phone(live.conn).1)
			.collect();
		for (live, front) in self.push.surfaces.values_mut().zip(fronts) {
			live.front = front;
		}
		// The surfaces that tell their phones what the panes ask.
		let telling: Vec<&str> = self
			.push
			.surfaces
			.iter()
			.filter(|(_, live)| live.surface.announces(live.front))
			.map(|(grant, _)| grant.as_str())
			.collect();
		let decision =
			push::decide(&self.push.watched, &facts, watch, self.push.store.grants(), &telling, now);
		let at = unix_now();
		for told in &decision.pushes {
			self.notify(told, at, now);
		}
		for (grant, pane) in &decision.forgotten {
			self.push.store.forget(grant, *pane);
		}
		let mut announced = Vec::new();
		for call in decision.announced {
			if let Some(live) = self.push.surfaces.get_mut(&call.grant) {
				announced.push(call.grant.clone());
				// A pane's newer call stands for its older one.
				live.owed.retain(|owed| owed.push.pane != call.pane);
				live.owed.push(Owed { push: call, posted: None });
			}
		}
		self.surfaces_due(&announced, matches!(watch, Watch::Here { .. }), at, now);
		self.push.store.flush();
		self.push.watched = decision.watched;
		self.push.next = decision.next;
		self.push.panes = Some(panes);
	}

	/// Hands the notification `told` to the sender at `now` (`at` in Unix
	/// seconds) and notes what its grant's phone shows from now on.
	fn notify(&mut self, told: &Push, at: u64, now: Instant) {
		let Some(grant) = self.push.store.get(&told.grant) else {
			return;
		};
		let (pane, kind, seq) = (told.pane, told.kind.as_str(), told.seq);
		match push::message(grant, told, &self.push.host, at, now) {
			Ok(message) => {
				tracing::debug!(pane, kind, seq, device = %grant.device, "pushing");
				self.push.sender.post(message);
			},
			Err(error) => tracing::warn!(pane, kind, %error, "cannot seal a push"),
		}
		self.push.store.pushed(told, at);
	}

	/// Posts each live surface what the panes amount to at `now` (`at` in
	/// Unix seconds) when that changed, when the policy left it a call
	/// (the grants in `announced`) or when its time came. With the host's
	/// user at the machine (`here`) no push starts one.
	fn surfaces_due(&mut self, announced: &[String], here: bool, at: u64, now: Instant) {
		if self.push.surfaces.is_empty() {
			return;
		}
		let asks = &mut self.push.asks;
		let panes: Vec<activity::Pane> = self
			.panes
			.iter()
			.filter(|(_, p)| p.shadow.is_none())
			.map(|(&pane, p)| {
				let state = p.attention.state();
				let label = p.label();
				let message = p.attention.message().to_owned();
				let since = since_epoch(p.attention.began()).as_secs();
				let elapsed_s = u32::try_from(at.saturating_sub(since)).unwrap_or(u32::MAX);
				let snap = crate::agent_snapshot::snapshot(
					p.term.screen(),
					&p.program,
					&label,
					state == AttentionState::Finished,
					elapsed_s,
				);
				// Only this host gives a question the id an answer names.
				let ask = match p.attention.prompt() {
					Some(prompt) if prompt.answerable() => {
						asks.ask(pane, p.attention.question(), prompt, at, push::mint)
					},
					Some(prompt) => Some(activity::Ask {
						id:      String::new(),
						kind:    prompt.kind,
						text:    prompt.text.clone(),
						short:   prompt.short.clone(),
						detail:  prompt.detail.clone(),
						scopes:  false,
						options: Vec::new(),
						expires: None,
					}),
					None if state == AttentionState::Waiting && !message.is_empty() => {
						let kind = match p.term.screen().status().current().and_then(|r| r.blocker) {
							Some(stencil_term::status::Blocker::Question) => {
								crate::attention::AskKind::Question
							},
							_ => crate::attention::AskKind::Permission,
						};
						let text = crate::agent_snapshot::summarize_question(&message, 96);
						let short = crate::agent_snapshot::short_question(kind.as_str(), &text);
						Some(activity::Ask {
							id: String::new(),
							kind,
							text,
							short,
							detail: None,
							scopes: false,
							options: Vec::new(),
							expires: None,
						})
					},
					None => None,
				};
				activity::Pane {
					label,
					state,
					message,
					since,
					ask,
					app: snap.app,
					vendor: snap.vendor,
					model: snap.model,
					title: snap.title,
					step: snap.step,
					progress: snap.progress,
					tokens: snap.tokens,
					subs: snap.subs,
					done: snap.done.map(activity::Done::from),
				}
			})
			.collect();
		let asking = &self.panes;
		asks.keep(|pane| {
			asking.get(&pane).is_some_and(|p| {
				p.attention
					.prompt()
					.is_some_and(crate::attention::Prompt::answerable)
			})
		});
		self.push.ask_due = asks
			.expires(at)
			.map(|expires| now + Duration::from_secs(expires - at));
		let shown = activity::shown(&panes);
		let grants: Vec<String> = self.push.surfaces.keys().cloned().collect();
		for grant in grants {
			let Some(conn) = self.push.surfaces.get(&grant).map(|live| live.conn) else {
				continue;
			};
			let (attached, _) = self.phone(conn);
			let Some(live) = self.push.surfaces.get_mut(&grant) else {
				continue;
			};
			if live.front {
				// Its app shows the panes and what they ask by itself.
				live.owed.clear();
			}
			let seen = Seen {
				shown: shown.as_ref(),
				front: live.front,
				attached,
				here,
				announced: announced.contains(&grant),
				owed: !live.owed.is_empty(),
				now,
			};
			if let Some(post) = live.surface.look(&seen) {
				self.post_surface(&grant, &post, at, now);
			}
			self.surface_settled(&grant);
		}
	}

	/// Hands `post` for grant `grant`'s live surface to the sender at `now`
	/// (`at` in Unix seconds), for no longer than the calls it carries may
	/// wait ([`carried`]). When it cannot be sealed, the calls left to the
	/// surface go as notifications.
	fn post_surface(&mut self, grant: &str, post: &Post, at: u64, now: Instant) {
		let Some(given) = self.push.store.get(grant) else {
			return;
		};
		let seq = given.next_shown(unix_ms());
		let calls = match self.push.surfaces.get_mut(grant) {
			Some(live) if post.event != Event::End => {
				for owed in &mut live.owed {
					owed.posted.get_or_insert((seq, now + ALERT_LIFE));
				}
				carried(&live.owed, given, &self.panes)
			},
			_ => Vec::new(),
		};
		match push::surface_message(given, post, calls, seq, &self.push.host, at, now) {
			Ok(message) => {
				let (event, alert) = (post.event.as_str(), post.alert);
				tracing::debug!(event, seq, alert, device = %given.device, "posting a live surface");
				self.push.sender.post(message);
				self.push.store.posted(grant, seq, at);
				if let Some(live) = self.push.surfaces.get_mut(grant) {
					// What its phone may answer: the questions still open
					// among those it was shown, and this one.
					let asks = &self.push.asks;
					live.asked.retain(|id| asks.of(id, at).is_some());
					if let Some(ask) = &post.shown.ask
						&& ask.answerable()
						&& !live.asked.contains(&ask.id)
					{
						live.asked.push(ask.id.clone());
					}
				}
			},
			Err(error) => {
				tracing::warn!(%error, "cannot seal a live surface's state");
				self.fall_back(grant, at, now);
			},
		}
	}

	/// Grant `grant`'s live surface stands anew: the file says whether it
	/// runs, and its answers are collected while it shows a question.
	fn surface_settled(&mut self, grant: &str) {
		let Some(live) = self.push.surfaces.get(grant) else {
			return;
		};
		let runs = live.surface.runs();
		let asks = runs
			&& live
				.surface
				.posted()
				.is_some_and(|shown| shown.ask.as_ref().is_some_and(activity::Ask::answerable));
		self.push.store.surface(grant, runs);
		match self.push.store.get(grant) {
			Some(given) if asks => self.push.poller.poll(given),
			_ => self.push.poller.stop(grant),
		}
	}

	/// The calls left to grant `grant`'s live surface did not reach its
	/// phone: those its grant asks to be pushed go as notifications at
	/// `now` (`at` in Unix seconds) after all, a wait only while its pane
	/// still waits.
	fn fall_back(&mut self, grant: &str, at: u64, now: Instant) {
		let Some(live) = self.push.surfaces.get_mut(grant) else {
			return;
		};
		for Owed { push: mut call, .. } in std::mem::take(&mut live.owed) {
			let Some(given) = self.push.store.get(grant) else {
				return;
			};
			if !push::falls_back(given, call.kind) || !calls(&call, &self.panes) {
				continue;
			}
			call.seq = given.seq + 1;
			self.notify(&call, at, now);
		}
	}

	/// Milliseconds from `now` until the next look is due though no pane
	/// changes ([`Daemon::push_due`]): a push held back while somebody
	/// watched, a live surface's state to post again, its end or the start
	/// its host's user kept from it, an approval's buttons to take back;
	/// `None` while none is.
	pub(super) fn push_wait(&self, now: Instant) -> Option<i32> {
		let withheld = self
			.push
			.surfaces
			.values()
			.any(|live| live.surface.withheld());
		let next = self
			.push
			.surfaces
			.values()
			.filter_map(|live| live.surface.next())
			.chain(self.push.next)
			.chain(self.push.here.filter(|_| withheld))
			.chain(self.push.ask_due)
			.min()?;
		let left = next.saturating_duration_since(now).as_millis();
		Some(i32::try_from(left).unwrap_or(i32::MAX))
	}

	/// The sender's thread says what became of a message.
	pub(super) fn push_outcome(&mut self, outcome: &Outcome) {
		let Outcome { grant, told, end } = outcome;
		let kind = told.as_str();
		let device = self
			.push
			.store
			.get(grant)
			.map_or_default(|g| g.device.clone());
		if let End::Forget(status) = *end {
			if self.push.store.remove(grant) {
				self.push_gone(grant);
				tracing::info!(%device, status, "the push gateway dropped a grant; forgotten");
			}
			return;
		}
		match *told {
			Told::Notify(_) => match *end {
				End::Sent => tracing::debug!(%device, kind, "push sent"),
				End::Expired => tracing::debug!(%device, kind, "push not delivered in time"),
				End::Refused(status) => {
					tracing::warn!(%device, kind, status, "the push gateway refused a push");
				},
				// The grant went above; a notification has no surface.
				End::Forget(_) | End::Missing | End::Gone => {},
			},
			Told::Surface { event, seq } => {
				tracing::debug!(%device, kind, seq, ?end, "a live surface's post ended");
				self.surface_answered(grant, event, seq, *end);
			},
		}
	}

	/// The gateway answered the post numbered `seq` of grant `grant`'s
	/// live surface, an `event`, with `end`: the surface stands as the
	/// answer to its newest post says, and what was left to it is known to
	/// have arrived, pushed as notifications instead, or carried by the
	/// push that starts a surface on a phone that runs none. The calls an
	/// earlier post carried are told once the gateway took it.
	fn surface_answered(&mut self, grant: &str, event: Event, seq: u64, end: End) {
		let now = Instant::now();
		let at = unix_now();
		let latest = self
			.push
			.store
			.get(grant)
			.is_some_and(|given| given.shown_seq == seq);
		let Some(conn) = self.push.surfaces.get(grant).map(|live| live.conn) else {
			return;
		};
		let (attached, _) = self.phone(conn);
		let Some(live) = self.push.surfaces.get_mut(grant) else {
			return;
		};
		if end == End::Sent && event != Event::End {
			live
				.owed
				.retain(|owed| owed.posted.is_none_or(|(first, _)| first > seq));
		}
		match live.surface.answered(event, end, latest, attached, now) {
			Step::Nothing => {},
			Step::Told => live.owed.clear(),
			Step::FallBack => self.fall_back(grant, at, now),
			Step::Start => {
				if let Some(shown) = live.surface.posted().cloned() {
					let start = Post { event: Event::Start, shown, alert: true, dismiss_s: 0 };
					self.post_surface(grant, &start, at, now);
				}
			},
		}
		self.surface_settled(grant);
		self.push.store.flush();
	}

	/// A poll brought the answers given on grant `polled.grant`'s live
	/// surface. Each is opened with the grant's key and given to the
	/// program of the pane whose question it names, as the approval's own
	/// buttons would ([`crate::attention::Approval::event`]), when that
	/// grant's surface was shown the question, it is the approval the pane
	/// waits on right now and its id still takes an answer; anything else
	/// is dropped.
	pub(super) fn push_answers(&mut self, polled: &Polled) {
		let Polled { grant, heard } = polled;
		let device = self
			.push
			.store
			.get(grant)
			.map_or_default(|g| g.device.clone());
		let answers = match heard {
			Heard::Answers(answers) => answers,
			Heard::Forget(status) => {
				if self.push.store.remove(grant) {
					self.push_gone(grant);
					tracing::info!(%device, status, "the push gateway dropped a grant; forgotten");
				}
				return;
			},
			Heard::Later(_) => return,
		};
		let at = unix_now();
		for sealed in answers {
			let opened = self
				.push
				.store
				.get(grant)
				.and_then(|given| push::reply(given, sealed));
			let Some(reply) = opened else {
				tracing::debug!(%device, "an answer that does not open as its grant's; dropped");
				continue;
			};
			let Some(answer) = Answer::of(&reply.answer) else {
				tracing::debug!(%device, "an answer that says nothing known; dropped");
				continue;
			};
			let shown = self
				.push
				.surfaces
				.get(grant)
				.is_some_and(|live| live.asked.contains(&reply.ask));
			if !shown {
				tracing::debug!(%device, "an answer to a question its grant was not shown; dropped");
				continue;
			}
			let Some((pane, question)) = self.push.asks.of(&reply.ask, at) else {
				tracing::debug!(%device, "an answer to a question nobody asks any more; dropped");
				continue;
			};
			let asked = self.panes.get_mut(&pane).and_then(|p| {
				let prompt = p.attention.prompt()?.clone();
				(p.attention.question() == question).then_some((p, prompt))
			});
			let Some((p, prompt)) = asked else {
				tracing::debug!(%device, pane, "an answer to a question its pane left; dropped");
				continue;
			};
			let events = prompt.events(answer);
			if events.is_empty() {
				tracing::debug!(%device, pane, answer = answer.as_str(), "an answer does not apply to this prompt; dropped");
				continue;
			}
			// As a window's input does: it answers what the pane waited
			// with, and reaches the program through its terminal.
			p.attention.answered();
			p.attention.acted(Instant::now());
			for event in events {
				p.term.respond(|screen| screen.surface_event(&event));
			}
			// One answer per question: its buttons leave the surfaces.
			self.push.asks.spend(pane);
			self.push.stale = true;
			let answer = answer.as_str();
			tracing::info!(%device, pane, answer, "an approval answered on a phone's live surface");
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::Cell, io::BufReader, net::TcpListener};

	use flume::Receiver;
	use parking_lot::Mutex;
	use stencil_encoding::base64::{Engine as _, URL_SAFE_NO_PAD};

	use super::{
		super::{
			Wakeup,
			tests::{
				fed_pane, heard,
				push::{
					BLOCKED, WAIT, WORKING, ago, daemon, grant, live, live_gateway, next_post, notified,
					outcome, phone, request_of, respond, surface_post,
				},
				welcomed, written,
			},
		},
		*,
	};
	use crate::daemon::wire::Request;

	/// A pane's program opens surface `s1` whose node `n1` asks a
	/// structured approval.
	const ASKS: &str = concat!(
		"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"screen\"}\x1b\\",
		"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[[\"add\",\"main\",\"s1\",null,",
		"{\"id\":\"main\",\"k\":\"col\",\"c\":[",
		"{\"id\":\"n1\",\"k\":\"text\",\"p\":{\"text\":\"Allow edit?\",\"status\":\"ask\"}}",
		"]}]]}\x1b\\",
	);

	/// A gateway on this machine answering each post with the next of
	/// `statuses`: its URL, and what it was asked (the request line, the
	/// `Authorization` header and the body) on the receiver.
	fn gateway(statuses: Vec<u16>) -> (String, Receiver<(String, String, String)>) {
		let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
		let url = format!("http://{}", listener.local_addr().expect("its address"));
		let (tx, rx) = flume::unbounded();
		stencil_thread::Builder::new("test-push-gateway", stencil_thread::Qos::User)
			.spawn(move || {
				for status in statuses {
					let Ok((stream, _)) = listener.accept() else {
						return;
					};
					let mut reader = BufReader::new(stream);
					let request = request_of(&mut reader);
					respond(&mut reader, status, "{}");
					let _ = tx.send(request);
				}
			})
			.expect("the gateway's thread");
		(url, rx)
	}

	/// Applies the notes other threads send `daemon`, up to and with the
	/// next answers a poll brought.
	fn answered(daemon: &mut Daemon, wakeup: &Wakeup) {
		loop {
			let note = wakeup.rx.recv_timeout(WAIT).expect("the poller's note");
			let polled = matches!(note, Note::Answers(_));
			daemon.note(note);
			if polled {
				return;
			}
		}
	}

	/// What the sealed part of content state `state` says to the phone
	/// that gave `given`: the words and the state a view believes, whatever
	/// the clear members beside it say.
	fn said(given: &PushGrant, state: &serde_json::Value) -> serde_json::Value {
		let sealed = state["sealed"].as_str().expect("a sealed part");
		let id = format!("{}.activity", given.grant);
		let plain = crate::sealed::open(&given.key, &given.grant, &id, "activity", sealed)
			.expect("it opens under the phone's key");
		serde_json::from_slice(&plain).expect("JSON")
	}

	/// A link recording what a pane's program is written.
	struct Typed(flume::Sender<Vec<u8>>);

	impl stencil_term::Link for Typed {
		fn write(&mut self, bytes: &[u8]) {
			let _ = self.0.send(bytes.to_vec());
		}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	/// Gives pane `pane` a terminal that takes surfaces and records what
	/// its program is written, on the receiver.
	fn surfaced(daemon: &mut Daemon, pane: u64) -> Receiver<Vec<u8>> {
		let (tx, rx) = flume::unbounded();
		let p = daemon.panes.get_mut(&pane).expect("the pane");
		let inbox = p.inbox.clone().expect("its inbox");
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let screen = stencil_term::Screen::with_config(80, 24, config);
		p.term = stencil_term::Terminal::remote(screen, Typed(tx), &inbox);
		rx
	}

	/// The `action` events written to a pane's program since the last call.
	fn actions(typed: &Receiver<Vec<u8>>) -> Vec<serde_json::Value> {
		let written: Vec<u8> = typed.try_iter().flatten().collect();
		String::from_utf8_lossy(&written)
			.split("\x1b_tsp;e;")
			.skip(1)
			.filter_map(|event| event.split("\x1b\\").next())
			.filter_map(|json| serde_json::from_str::<serde_json::Value>(json).ok())
			.filter(|event| event["ev"] == "action")
			.collect()
	}

	#[test]
	fn only_a_client_the_network_service_authenticated_gives_and_takes_grants() {
		let (_wakeup, mut daemon) = daemon();
		let window = welcomed(&mut daemon, 1);
		let other = phone(&mut daemon, 3, "mallory@github");
		let phone = phone(&mut daemon, 2, "alice@github");
		let given = grant("https://push.stencil.so");

		daemon.note(Note::Request(1, Request::PushGrant { id: 5, grant: given.clone() }));
		assert!(matches!(&heard(&window)[..], [Reply::PushGrant { id: 5, error: Some(_) }]));
		assert!(daemon.push.store.grants().is_empty());

		let plain = grant("http://push.stencil.so");
		daemon.note(Note::Request(2, Request::PushGrant { id: 6, grant: plain }));
		assert!(matches!(&heard(&phone)[..], [Reply::PushGrant { id: 6, error: Some(_) }]));
		assert!(daemon.push.store.grants().is_empty());

		daemon.note(Note::Request(2, Request::PushGrant { id: 7, grant: given.clone() }));
		assert_eq!(heard(&phone), [Reply::PushGrant { id: 7, error: None }]);
		assert_eq!(daemon.push.store.grants().len(), 1);

		// Another phone knows the grant's id: it neither takes it over nor
		// takes it away.
		heard(&other);
		let theirs = PushGrant { device: String::from("Mallory’s"), ..given.clone() };
		daemon.note(Note::Request(3, Request::PushGrant { id: 8, grant: theirs }));
		assert!(matches!(&heard(&other)[..], [Reply::PushGrant { id: 8, error: Some(_) }]));
		daemon.note(Note::Request(3, Request::PushRevoke { grant: given.grant.clone() }));
		let kept = daemon
			.push
			.store
			.get(&given.grant)
			.map(|g| g.device.as_str());
		assert_eq!(kept, Some(given.device.as_str()));

		daemon.note(Note::Request(1, Request::PushRevoke { grant: given.grant.clone() }));
		assert_eq!(daemon.push.store.grants().len(), 1, "a window on the host revokes nothing");
		daemon.note(Note::Request(2, Request::PushRevoke { grant: given.grant }));
		assert!(daemon.push.store.grants().is_empty());
	}

	#[test]
	fn a_wait_nobody_looks_at_reaches_the_gateway_sealed_and_a_gone_phones_grant_is_forgotten() {
		let (url, asked) = gateway(vec![202, 410]);
		let (wakeup, mut daemon) = daemon();
		let phone = phone(&mut daemon, 2, "alice@github");
		let given = grant(&url);
		daemon.note(Note::Request(2, Request::PushGrant { id: 1, grant: given.clone() }));
		assert_eq!(heard(&phone), [Reply::PushGrant { id: 1, error: None }]);
		fed_pane(&mut daemon, 7, "");
		let now = Instant::now();

		// The phone's app is in front: its user may answer there.
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		assert_eq!(daemon.push_wait(now), Some(30_000));
		written(&mut daemon, 7, WORKING);
		daemon.push_due(now);
		assert_eq!(daemon.push_wait(now), None);

		// It leaves while the next wait is held back: pushed at once.
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		assert_eq!(daemon.push_wait(now), Some(30_000));
		daemon.note(Note::Request(2, Request::Presence { active: false }));
		daemon.push_due(now);
		assert_eq!(daemon.push_wait(now), None);
		let (request, authorization, body) = asked.recv_timeout(WAIT).expect("a post");
		assert_eq!(request, format!("POST /v1/grants/{}/notify HTTP/1.1", given.grant));
		assert_eq!(authorization, format!("Bearer {}", given.secret));
		let body: serde_json::Value = serde_json::from_str(&body).expect("JSON");
		let id = format!("{}.pane-7", given.grant);
		assert_eq!(body["id"].as_str(), Some(id.as_str()));
		assert_eq!(
			(body["kind"].as_str(), body["priority"].as_str()),
			(Some("needs-you"), Some("high"))
		);
		assert!(
			body["ttl_s"]
				.as_u64()
				.is_some_and(|ttl| (3590..=3600).contains(&ttl)),
			"{body}"
		);
		let sealed = body["sealed"].as_str().expect("a sealed text");
		let said = push::opened(&given.key, &given.grant, &id, Kind::NeedsYou, sealed)
			.expect("it opens under the phone's key");
		assert_eq!((said["seq"].as_u64(), said["pane"].as_u64()), (Some(1), Some(7)));
		assert_eq!(said["title"].as_str(), Some("test"));
		assert_eq!(said["body"].as_str(), Some("Waiting for you: Allow edit?"));
		assert_eq!(said["host"].as_str(), Some(identity::hostname().as_str()));
		outcome(&mut daemon, &wakeup);
		assert_eq!(daemon.push.store.grants().len(), 1, "the gateway took it");

		// The wait ends: the notification is taken back. The gateway says
		// the phone is gone, and so is its grant.
		written(&mut daemon, 7, WORKING);
		daemon.push_due(now);
		let (_, _, body) = asked.recv_timeout(WAIT).expect("a post");
		assert!(body.contains(r#""kind":"clear""#), "{body}");
		outcome(&mut daemon, &wakeup);
		assert!(daemon.push.store.grants().is_empty());
	}

	thread_local! {
		/// How long ago this test's host was last touched, as [`idle`] says.
		static IDLE: Cell<Option<Duration>> = const { Cell::new(None) };
	}

	/// The system's idle time, as the test sets it.
	fn idle() -> Option<Duration> {
		IDLE.get()
	}

	#[test]
	fn a_user_at_the_host_keeps_a_wait_from_their_phone_until_they_are_gone() {
		let (url, asked) = gateway(vec![202]);
		let (_wakeup, mut daemon) = daemon();
		daemon.push.idle_from(idle);
		let phone = phone(&mut daemon, 2, "alice@github");
		let given = grant(&url);
		daemon.note(Note::Request(2, Request::PushGrant { id: 1, grant: given.clone() }));
		assert_eq!(heard(&phone), [Reply::PushGrant { id: 1, error: None }]);
		daemon.note(Note::Request(2, Request::Presence { active: false }));
		// A window is open on the host, which they touched twenty seconds
		// ago: it never had the focus.
		let _window = welcomed(&mut daemon, 3);
		IDLE.set(Some(Duration::from_secs(20)));
		fed_pane(&mut daemon, 7, "");
		let now = Instant::now();
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		assert_eq!(daemon.push_wait(now), Some(40_000), "until they may be gone");

		// Its thirty seconds are over, and they touched the host again.
		IDLE.set(Some(Duration::from_secs(5)));
		let later = now + Duration::from_secs(40);
		daemon.push_due(later);
		assert_eq!(daemon.push_wait(later), Some(55_000));
		assert!(asked.try_recv().is_err(), "the host tells them itself");

		// A minute without a touch: their phone hears.
		IDLE.set(Some(Duration::from_mins(1)));
		let gone = later + Duration::from_secs(55);
		daemon.push_due(gone);
		assert_eq!(daemon.push_wait(gone), None);
		let (request, _, body) = asked.recv_timeout(WAIT).expect("a post");
		assert_eq!(request, format!("POST /v1/grants/{}/notify HTTP/1.1", given.grant));
		let body: serde_json::Value = serde_json::from_str(&body).expect("JSON");
		assert_eq!(body["kind"].as_str(), Some("needs-you"));
	}

	#[test]
	fn no_push_starts_a_surface_for_a_user_at_the_host_until_they_are_gone() {
		let (url, posts) = live_gateway(vec![409, 409, 202], &Arc::default());
		let (wakeup, mut daemon, _given, _phone) = live(&url);
		daemon.push.idle_from(idle);
		// The phone is gone, and its user sits at the host with a window
		// open.
		daemon.note(Note::Gone(2));
		let _window = welcomed(&mut daemon, 3);
		IDLE.set(Some(Duration::ZERO));
		let now = Instant::now();
		written(&mut daemon, 7, WORKING);
		daemon.push_due(now);
		assert_eq!(surface_post(&next_post(&posts).1), ("update", false, "normal"));
		outcome(&mut daemon, &wakeup);
		// The phone runs none, and none is started: the next look is when
		// they may be gone.
		assert_eq!(daemon.push_wait(now), Some(60_000));

		IDLE.set(Some(Duration::from_secs(10)));
		let later = now + Duration::from_mins(1);
		daemon.push_due(later);
		assert_eq!(daemon.push_wait(later), Some(50_000));
		assert!(posts.try_recv().is_err(), "nothing is posted while they stay");

		// A minute without a touch: the state again, and a push starts one.
		IDLE.set(Some(Duration::from_mins(1)));
		let gone = later + Duration::from_secs(50);
		daemon.push_due(gone);
		assert_eq!(surface_post(&next_post(&posts).1), ("update", false, "normal"));
		outcome(&mut daemon, &wakeup);
		let (path, start) = next_post(&posts);
		assert_eq!((path.as_str(), surface_post(&start)), ("activity", ("start", true, "normal")));
		outcome(&mut daemon, &wakeup);
		assert_eq!(daemon.push_wait(gone), None);
	}

	#[test]
	fn a_change_of_what_the_agents_do_posts_the_live_surface_and_idle_minutes_end_it() {
		let (url, posts) = live_gateway(Vec::new(), &Arc::default());
		let (wakeup, mut daemon, given, _phone) = live(&url);
		let now = Instant::now();

		written(&mut daemon, 7, WORKING);
		daemon.push_due(now);
		let (path, body) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(surface_post(&body), ("update", false, "normal"));
		assert_eq!((body["stale_s"].as_u64(), body["dismiss_s"].as_u64()), (Some(180), Some(0)));
		let first = said(&given, &body["state"]);
		assert_eq!(
			(first["state"].as_str(), first["working"].as_u64(), first["waiting"].as_u64()),
			(Some("working"), Some(1), Some(0))
		);
		// The clear members repeat it for a view without the key.
		for member in ["state", "working", "waiting", "since", "at", "seq"] {
			assert_eq!(body["state"][member], first[member], "{member}");
		}
		let text = &first;
		assert_eq!((text["label"].as_str(), text["message"].as_str()), (Some("test"), Some("")));
		assert_eq!(text["host"].as_str(), Some(identity::hostname().as_str()));
		assert_eq!(text.get("ask"), None);
		outcome(&mut daemon, &wakeup);

		// Time alone posts nothing: the next post is the next change's,
		// numbered above the first and counting from the same moment.
		daemon.push_due(now + Duration::from_mins(1));
		written(&mut daemon, 7, b"working on it");
		daemon.push_due(now + Duration::from_mins(1));
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now + Duration::from_mins(1));
		let (_, body) = next_post(&posts);
		assert_eq!(surface_post(&body), ("update", true, "high"), "a wait wakes the phone");
		let second = said(&given, &body["state"]);
		assert_eq!(second["state"].as_str(), Some("waiting"));
		assert_eq!(second["waiting"].as_u64(), Some(1));
		assert!(second["seq"].as_u64() > first["seq"].as_u64(), "{second} after {first}");
		assert_eq!(second["message"].as_str(), Some("Allow edit?"));
		outcome(&mut daemon, &wakeup);

		// Its turn ends: told without hurry, and three idle minutes later
		// the surface ends, its last state staying four more.
		written(&mut daemon, 7, b"\x1b]7501;state=done\x07");
		daemon.push_due(now);
		let (_, body) = next_post(&posts);
		assert_eq!(surface_post(&body), ("update", true, "normal"));
		assert_eq!(said(&given, &body["state"])["state"].as_str(), Some("finished"));
		outcome(&mut daemon, &wakeup);
		assert_eq!(daemon.push_wait(now), Some(180_000));
		daemon.push_due(now + Duration::from_mins(3));
		let (path, body) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(surface_post(&body), ("end", false, "high"));
		assert_eq!(body["dismiss_s"].as_u64(), Some(240));
		assert_eq!(said(&given, &body["state"])["state"].as_str(), Some("finished"));
		outcome(&mut daemon, &wakeup);
		assert_eq!(daemon.push_wait(now), None);
	}

	#[test]
	fn no_surface_at_the_gateway_is_posted_again_with_the_phone_attached_and_started_without() {
		let (url, posts) = live_gateway(vec![409, 409, 409, 202], &Arc::default());
		let (wakeup, mut daemon, given, _phone) = live(&url);
		written(&mut daemon, 7, WORKING);
		daemon.push_due(Instant::now());
		assert_eq!(surface_post(&next_post(&posts).1), ("update", false, "normal"));
		outcome(&mut daemon, &wakeup);

		// Its token is on the way: the state again five seconds later at
		// the latest, sooner once the phone says something, and no start.
		let wait = daemon
			.push_wait(Instant::now())
			.expect("a time to post again");
		assert!((4_000..=5_000).contains(&wait), "{wait}");
		daemon.note(Note::Request(2, Request::Presence { active: false }));
		let wait = daemon
			.push_wait(Instant::now())
			.expect("a time to post again");
		assert!(wait <= 1_000, "{wait}");
		daemon.push_due(Instant::now() + Duration::from_secs(1));
		assert_eq!(surface_post(&next_post(&posts).1), ("update", false, "normal"));
		outcome(&mut daemon, &wakeup);

		// The phone is gone: the next time a push starts a surface there,
		// saying what the update said.
		daemon.note(Note::Gone(2));
		daemon.push_due(Instant::now() + Duration::from_secs(5));
		let (_, update) = next_post(&posts);
		assert_eq!(surface_post(&update), ("update", false, "normal"));
		outcome(&mut daemon, &wakeup);
		let (path, start) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(surface_post(&start), ("start", true, "normal"));
		let (started, updated) = (said(&given, &start["state"]), said(&given, &update["state"]));
		assert_eq!(started["state"].as_str(), Some("working"));
		assert!(started["seq"].as_u64() > updated["seq"].as_u64());
		outcome(&mut daemon, &wakeup);
		assert_eq!(daemon.push_wait(Instant::now()), None);
	}

	#[test]
	fn a_wait_the_live_surface_tells_is_pushed_no_notification_unless_its_post_is_refused() {
		let (url, posts) = live_gateway(vec![202, 202, 409, 202], &Arc::default());
		let (wakeup, mut daemon, given, _phone) = live(&url);
		let now = Instant::now();

		// The surface takes the wait: one alert, and no notification.
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		let (path, body) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(surface_post(&body), ("update", true, "high"));
		outcome(&mut daemon, &wakeup);
		// So there is none to take back when the wait ends: the next post
		// is the surface's again.
		written(&mut daemon, 7, WORKING);
		daemon.push_due(now);
		let (path, body) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(surface_post(&body), ("update", false, "normal"));
		outcome(&mut daemon, &wakeup);

		// The next wait's post finds no surface: the notification goes as
		// it would have without one.
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		let (path, body) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(surface_post(&body), ("update", true, "high"));
		outcome(&mut daemon, &wakeup);
		let (path, body) = next_post(&posts);
		assert_eq!(path, "notify");
		assert_eq!(
			(body["kind"].as_str(), body["priority"].as_str()),
			(Some("needs-you"), Some("high"))
		);
		let id = format!("{}.pane-7", given.grant);
		let sealed = body["sealed"].as_str().expect("a sealed text");
		let text = push::opened(&given.key, &given.grant, &id, Kind::NeedsYou, sealed)
			.expect("it opens under the phone's key");
		assert_eq!(text["seq"].as_u64(), Some(1), "the grant's first notification");
		assert_eq!(text["body"].as_str(), Some("Waiting for you: Allow edit?"));
		outcome(&mut daemon, &wakeup);
	}

	/// The gateway answers state number `seq` of the live surface of
	/// `given`, an `event`, with `end`. What the sender's own thread makes
	/// of the state is a note the test need not apply.
	fn answer(daemon: &mut Daemon, given: &PushGrant, event: Event, seq: u64, end: End) {
		let told = Told::Surface { event, seq };
		daemon.push_outcome(&Outcome { grant: given.grant.clone(), told, end });
	}

	/// The numbers of the last state posted to the live surface of `given`
	/// and of its last notification (0: none yet).
	fn numbers(daemon: &Daemon, given: &PushGrant) -> (u64, u64) {
		let grant = daemon.push.store.get(&given.grant).expect("the grant");
		(grant.shown_seq, grant.seq)
	}

	/// When a state posted now to the live surface of `given` ends for the
	/// calls it carries; `None` when it keeps its whole time.
	fn ends_by(daemon: &Daemon, given: &PushGrant) -> Option<Instant> {
		let grant = daemon.push.store.get(&given.grant).expect("the grant");
		Carried::end(&carried(&daemon.push.surfaces[&given.grant].owed, grant, &daemon.panes), 0)
	}

	/// The id of the next notification `posts` brings, whatever states come
	/// before it.
	fn next_notified(posts: &Receiver<(String, serde_json::Value)>) -> String {
		loop {
			let (path, body) = next_post(posts);
			if path == "notify" {
				return body["id"].as_str().expect("an id").to_owned();
			}
		}
	}

	#[test]
	fn a_call_left_to_a_surface_keeps_its_time_when_another_comes_after() {
		let (url, posts) = live_gateway(Vec::new(), &Arc::default());
		let (_wakeup, mut daemon, given, _phone) = live(&url);
		fed_pane(&mut daemon, 8, "");
		daemon.note(Note::Gone(2));
		let began = Instant::now();
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(began);
		let (update, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, update, End::Missing);
		assert_eq!(ends_by(&daemon, &given), Some(began + ALERT_LIFE), "the start's time");
		// The start is on its way when the second pane waits too.
		written(&mut daemon, 8, BLOCKED);
		daemon.push_due(began + Duration::from_secs(10));
		assert_eq!(ends_by(&daemon, &given), Some(began + ALERT_LIFE), "the first wait's time");

		let (both, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, both, End::Expired);
		let told = [next_notified(&posts), next_notified(&posts)];
		assert_eq!(told, [7, 8].map(|pane| format!("{}.pane-{pane}", given.grant)));
		assert!(daemon.push.surfaces[&given.grant].owed.is_empty(), "each is told once");
	}

	#[test]
	fn a_start_asked_for_after_the_waits_time_is_one_notification_at_once() {
		let (url, posts) = live_gateway(Vec::new(), &Arc::default());
		let (wakeup, mut daemon, given, _phone) = live(&url);
		daemon.note(Note::Gone(2));
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(ago(Duration::from_secs(31)));
		// The loop hears of the refusal once the time is over.
		let (update, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, update, End::Missing);
		assert!(numbers(&daemon, &given).0 > update, "a start is asked for");
		let (id, before) = notified(&mut daemon, &wakeup, &posts);
		assert_eq!(id, format!("{}.pane-7", given.grant));
		assert!(before.is_empty(), "no start is posted: {before:?}");
		assert_eq!(numbers(&daemon, &given).1, 1, "one notification");
		assert!(daemon.push.surfaces[&given.grant].owed.is_empty(), "and none after it");
	}

	#[test]
	fn a_wait_its_start_told_is_not_notified_with_a_later_one() {
		let (url, posts) = live_gateway(Vec::new(), &Arc::default());
		let (_wakeup, mut daemon, given, _phone) = live(&url);
		fed_pane(&mut daemon, 8, "");
		daemon.note(Note::Gone(2));
		let now = Instant::now();
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		let (update, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, update, End::Missing);
		let (start, _) = numbers(&daemon, &given);
		// The second pane waits before the loop hears that the start went.
		written(&mut daemon, 8, BLOCKED);
		daemon.push_due(now);
		answer(&mut daemon, &given, Event::Start, start, End::Sent);
		let (later, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, later, End::Expired);

		let id = next_notified(&posts);
		assert_eq!(id, format!("{}.pane-8", given.grant), "the start told the first wait");
		assert_eq!(numbers(&daemon, &given).1, 1, "one notification");
	}

	#[test]
	fn a_wait_answered_before_its_start_neither_shortens_it_nor_is_notified() {
		let (url, _posts) = live_gateway(Vec::new(), &Arc::default());
		let (_wakeup, mut daemon, given, _phone) = live(&url);
		daemon.note(Note::Gone(2));
		let began = Instant::now();
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(began);
		assert_eq!(ends_by(&daemon, &given), Some(began + ALERT_LIFE));
		written(&mut daemon, 7, WORKING);
		assert_eq!(ends_by(&daemon, &given), None);

		let (update, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, update, End::Missing);
		let (start, _) = numbers(&daemon, &given);
		assert!(start > update, "a start is asked for");
		answer(&mut daemon, &given, Event::Start, start, End::Expired);
		assert_eq!(numbers(&daemon, &given).1, 0, "no notification");
		assert!(daemon.push.surfaces[&given.grant].owed.is_empty());
	}

	#[test]
	fn a_wait_no_notification_would_tell_keeps_its_starts_whole_time() {
		let (url, _posts) = live_gateway(Vec::new(), &Arc::default());
		let (_wakeup, mut daemon, given, phone) = live(&url);
		let only = PushGrant { needs: false, ..given.clone() };
		daemon.note(Note::Request(2, Request::PushGrant { id: 2, grant: only }));
		assert_eq!(heard(&phone), [Reply::PushGrant { id: 2, error: None }]);
		daemon.note(Note::Gone(2));
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(Instant::now());
		let (update, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, update, End::Missing);
		assert!(numbers(&daemon, &given).0 > update, "a start is asked for");
		assert_eq!(daemon.push.surfaces[&given.grant].owed.len(), 1, "which carries the wait");
		assert_eq!(ends_by(&daemon, &given), None);
	}

	#[test]
	fn a_wait_its_start_told_in_time_is_no_notification() {
		let (url, _posts) = live_gateway(Vec::new(), &Arc::default());
		let (_wakeup, mut daemon, given, _phone) = live(&url);
		daemon.note(Note::Gone(2));
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(Instant::now());
		let (update, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Update, update, End::Missing);
		let (start, _) = numbers(&daemon, &given);
		answer(&mut daemon, &given, Event::Start, start, End::Sent);
		assert_eq!(numbers(&daemon, &given).1, 0, "no notification");
		assert!(daemon.push.surfaces[&given.grant].owed.is_empty());
	}

	#[test]
	fn only_the_client_that_gave_a_grant_lifts_the_stop_of_its_live_surface() {
		let (url, posts) = live_gateway(vec![410], &Arc::default());
		let (wakeup, mut daemon, given, alice) = live(&url);
		let other = phone(&mut daemon, 3, "mallory@github");
		daemon.note(Note::Request(3, Request::Presence { active: false }));
		let now = Instant::now();

		// The push service knows the surface no more: nothing is posted
		// to it from here on.
		written(&mut daemon, 7, WORKING);
		daemon.push_due(now);
		assert_eq!(next_post(&posts).0, "activity");
		outcome(&mut daemon, &wakeup);

		// Another phone hands the same grant over: refused, and the stop
		// stays, so the next wait is a notification's to tell.
		daemon.note(Note::Request(3, Request::PushGrant { id: 8, grant: given.clone() }));
		let refused = heard(&other)
			.iter()
			.any(|reply| matches!(reply, Reply::PushGrant { id: 8, error: Some(_) }));
		assert!(refused);
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		assert_eq!(next_post(&posts).0, "notify");
		outcome(&mut daemon, &wakeup);

		// The phone that gave it hands it over again: its surface is told
		// how the panes stand at once.
		daemon.note(Note::Request(2, Request::PushGrant { id: 9, grant: given.clone() }));
		assert!(heard(&alice).contains(&Reply::PushGrant { id: 9, error: None }));
		daemon.push_due(now);
		let (path, body) = next_post(&posts);
		assert_eq!(path, "activity");
		assert_eq!(body["event"].as_str(), Some("update"));
		assert_eq!(said(&given, &body["state"])["state"].as_str(), Some("waiting"));
	}

	#[test]
	fn a_grant_that_goes_takes_its_surface_and_the_questions_it_was_shown_along() {
		let (url, posts) = live_gateway(Vec::new(), &Arc::default());
		let (wakeup, mut daemon, given, _phone) = live(&url);
		let typed = surfaced(&mut daemon, 7);
		let now = Instant::now();
		written(&mut daemon, 7, ASKS.as_bytes());
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		let (_, body) = next_post(&posts);
		let ask = said(&given, &body["state"])["ask"].clone();
		let first = ask["id"].as_str().expect("an ask").to_owned();
		outcome(&mut daemon, &wakeup);

		// Its phone takes the grant back: nothing of it is left, and an
		// answer the poll under way still brings reaches nobody.
		daemon.note(Note::Request(2, Request::PushRevoke { grant: given.grant.clone() }));
		assert!(daemon.push.store.grants().is_empty() && daemon.push.surfaces.is_empty());
		assert_eq!(daemon.push.asks.of(&first, unix_now()), None);
		let reply = |ask: &str| {
			let reply = activity::Reply {
				ask:    ask.to_owned(),
				answer: String::from("deny"),
				at:     unix_now(),
			};
			let sealed = activity::seal_reply(&reply, &given.key, &given.grant).expect("sealed");
			Polled { grant: given.grant.clone(), heard: Heard::Answers(vec![sealed]) }
		};
		daemon.note(Note::Answers(reply(&first)));
		assert_eq!(actions(&typed), Vec::<serde_json::Value>::new());

		// Given again, the same question is asked under another id, and
		// the earlier one answers nothing.
		daemon.note(Note::Request(2, Request::PushGrant { id: 2, grant: given.clone() }));
		daemon.push_due(now);
		let (_, body) = next_post(&posts);
		let ask = said(&given, &body["state"])["ask"].clone();
		let second = ask["id"].as_str().expect("an ask").to_owned();
		assert_ne!(second, first);
		daemon.note(Note::Answers(reply(&first)));
		assert_eq!(actions(&typed), Vec::<serde_json::Value>::new());
		daemon.note(Note::Answers(reply(&second)));
		assert_eq!(actions(&typed), [
			serde_json::json!({ "ev": "action", "sf": "s1", "id": "n1", "act": "deny" })
		]);
	}

	#[test]
	fn an_answer_reaches_the_pane_only_for_the_question_it_asks_now_from_its_grants_phone() {
		let answers = Arc::<Mutex<Vec<String>>>::default();
		let (url, posts) = live_gateway(Vec::new(), &answers);
		let (wakeup, mut daemon, given, _phone) = live(&url);
		let typed = surfaced(&mut daemon, 7);
		let now = Instant::now();
		let reply = |ask: &str, answer: &str, key: &[u8; 32]| {
			let reply = activity::Reply {
				ask:    ask.to_owned(),
				answer: answer.to_owned(),
				at:     unix_now(),
			};
			activity::seal_reply(&reply, key, &given.grant).expect("sealed")
		};

		// The pane asks: its surface shows the question under a fresh id,
		// good for ten minutes.
		written(&mut daemon, 7, ASKS.as_bytes());
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		let (_, body) = next_post(&posts);
		let ask = said(&given, &body["state"])["ask"].clone();
		let first = ask["id"].as_str().expect("an ask").to_owned();
		assert_eq!(URL_SAFE_NO_PAD.decode(&first).ok().map(|id| id.len()), Some(16));
		assert_eq!(ask["scopes"].as_bool(), Some(false));
		let left = ask["expires"].as_u64().expect("its end") - unix_now();
		assert!((590..=600).contains(&left), "{left}");
		outcome(&mut daemon, &wakeup);

		// Sealed under another key, naming no question, saying nothing
		// known: all dropped.
		*answers.lock() = vec![
			reply(&first, "deny", &[9; 32]),
			reply("AAAAAAAAAAAAAAAAAAAAAA", "deny", &given.key),
			reply(&first, "open", &given.key),
		];
		answered(&mut daemon, &wakeup);
		assert_eq!(actions(&typed), Vec::<serde_json::Value>::new());

		// The answer to its question goes to its program as the
		// approval's own button would send it, once.
		*answers.lock() =
			vec![reply(&first, "deny", &given.key), reply(&first, "allow-once", &given.key)];
		answered(&mut daemon, &wakeup);
		assert_eq!(actions(&typed), [
			serde_json::json!({ "ev": "action", "sf": "s1", "id": "n1", "act": "deny" })
		]);

		// The pane goes on and asks again: another question, another id,
		// and the earlier one answers nothing.
		written(&mut daemon, 7, WORKING);
		written(&mut daemon, 7, BLOCKED);
		daemon.push_due(now);
		let (_, body) = next_post(&posts);
		let ask = said(&given, &body["state"])["ask"].clone();
		let second = ask["id"].as_str().expect("an ask").to_owned();
		assert_ne!(second, first);
		outcome(&mut daemon, &wakeup);
		*answers.lock() = vec![reply(&first, "allow-once", &given.key)];
		answered(&mut daemon, &wakeup);
		assert_eq!(actions(&typed), Vec::<serde_json::Value>::new());
		*answers.lock() = vec![reply(&second, "allow-session", &given.key)];
		answered(&mut daemon, &wakeup);
		assert_eq!(actions(&typed), [
			serde_json::json!({ "ev": "action", "sf": "s1", "id": "n1", "act": "allow" })
		]);
	}
}
