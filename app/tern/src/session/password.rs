//! Programs that stop out of sight to ask for a password
//! (`agents.notify_password`): their pane waits on you as a blocked agent's
//! does, by an inbox entry and a needs-you card, until the prompt is answered.
//!
//! What tells such a prompt is the terminal, not words on the screen: the
//! program turned echo off as a password read does
//! ([`Terminal::password_input`]) and rests right after a prompt
//! ([`stencil_term::Screen::after_prompt`]). It waits on you once it rested
//! there unseen for [`STEADY`] without any output, so a program that hides
//! the keys while it works says nothing. What is typed is never read: at such
//! a prompt it is not on the screen.
//!
//! A prompt that had the focus was seen, and stays silent when you leave it.
//! A program may keep echo off from one prompt to the next, so that holds for
//! the prompt it was at: once the program prints on, the next one is another.
//!
//! A lost link to a pane's daemon says nothing about its prompt: what is known
//! of it stays until the daemon says again whether the pane reads a password
//! ([`Session::password_input`]).

use std::{
	sync::{Arc, atomic::Ordering},
	time::Duration,
};

use stencil_term::Terminal;
use stencil_thread::Qos;
use web_time::Instant;

use super::{
	Session,
	hosts::{HostId, host_of},
};
use crate::inbox::Kind;

/// How long a prompt rests unseen before its pane waits on you.
const STEADY: Duration = Duration::from_secs(2);

/// The password prompt a pane's program rests at.
#[derive(Clone, Copy, Debug)]
pub(super) struct Prompt {
	/// The screen it is on ([`Terminal::screen_id`]).
	screen:  u64,
	/// What was printed there by then ([`stencil_term::Screen::printed`]).
	printed: u64,
	/// Who knows of it.
	stage:   Stage,
}

/// How far a [`Prompt`] got.
#[derive(Clone, Copy, Debug)]
enum Stage {
	/// Nobody saw it since then.
	Rests(Instant),
	/// It had the focus before it called for anybody.
	Seen,
	/// Its pane waits on you.
	Waits,
}

impl Prompt {
	/// The prompt `term`'s program is at `now`, after `was`; `seen`: its pane
	/// has the focus.
	fn next(was: Option<Self>, term: &Terminal, seen: bool, now: Instant) -> Option<Self> {
		let (screen, printed) = (term.screen_id(), term.screen().printed());
		// A new link's screen counts anew: its prompt is the one known.
		let same = was.filter(|was| was.screen != screen || was.printed == printed);
		let stage = match same.map(|was| was.stage) {
			Some(Stage::Rests(_)) if seen => Stage::Seen,
			Some(Stage::Rests(since)) if now.saturating_duration_since(since) >= STEADY => {
				Stage::Waits
			},
			Some(stage) => stage,
			None if !term.screen().after_prompt() => return None,
			None if seen => Stage::Seen,
			None => Stage::Rests(now),
		};
		Some(Self { screen, printed, stage })
	}

	/// Whether its pane waits on you.
	pub(super) const fn waits(&self) -> bool {
		matches!(self.stage, Stage::Waits)
	}
}

impl Session {
	/// Follows the panes' password prompts: one that rested unseen starts to
	/// wait on you, and one answered no longer does. True when a pane's wait
	/// came or went. `focus`: the pane in sight; `held`: hosts whose screens
	/// are left alone.
	pub(super) fn poll_passwords(&mut self, focus: Option<u64>, held: &[HostId]) -> bool {
		let on = self.settings.agents.notify_password;
		let now = stencil_time::clock::instant();
		let mut moved = Vec::new();
		let mut due: Option<Instant> = None;
		for at in 0..self.panes.len() {
			let pane = &self.panes[at];
			let (id, was) = (pane.id, pane.signals.password);
			let asks =
				was.is_some() || (on && pane.term.as_ref().is_some_and(Terminal::password_input));
			if !asks || held.contains(&host_of(id)) {
				continue;
			}
			// An agent says itself when it waits.
			let reads = if on && !pane.is_agent() {
				self.password_input(id)
			} else {
				Some(false)
			};
			let is = match reads {
				None => continue,
				Some(false) => None,
				Some(true) => {
					// While its output is being parsed the next poll looks.
					let Some(term) = self.panes[at].term.as_mut() else {
						continue;
					};
					if !term.try_acquire() {
						continue;
					}
					Prompt::next(was, term, focus == Some(id), now)
				},
			};
			if let Some(Prompt { stage: Stage::Rests(since), .. }) = is {
				let steady = since + STEADY;
				due = Some(due.map_or(steady, |due| due.min(steady)));
			}
			self.panes[at].signals.password = is;
			let waits = is.is_some_and(|prompt| prompt.waits());
			if was.is_some_and(|prompt| prompt.waits()) != waits {
				moved.push((id, waits));
			}
		}
		for &(id, waits) in &moved {
			if waits {
				self.record_password_wait(id);
			} else {
				self.resolve_wait(id, Kind::PasswordWait);
			}
		}
		if let Some(due) = due {
			self.poll_password_later(due.saturating_duration_since(now));
		}
		!moved.is_empty()
	}

	/// Wakes the window to poll again after `left`, as a prompt has rested
	/// long enough: one out of sight prints nothing that would. One wake on
	/// its way is enough, as no prompt found since is due before it.
	fn poll_password_later(&self, left: Duration) {
		if self.wakes.password_poll.swap(true, Ordering::AcqRel) {
			return;
		}
		let armed = Arc::clone(&self.wakes.password_poll);
		let wake = self.waker();
		stencil_os::io(Qos::User).spawn(async move {
			tokio::time::sleep(left).await;
			armed.store(false, Ordering::Release);
			wake.wake();
		});
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::AtomicBool;

	use super::*;
	use crate::{
		needs::{Group, Needs, Shelf},
		session::Alert,
		settings::Settings,
	};

	/// A program's far end that says whether it reads a password.
	#[derive(Clone, Default)]
	struct Far(Arc<AtomicBool>);

	impl stencil_term::Link for Far {
		fn write(&mut self, _: &[u8]) {}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}

		fn password_input(&self) -> bool {
			self.0.load(Ordering::Relaxed)
		}
	}

	/// A window in the background whose pane runs a scripted program, on a
	/// clock the test moves.
	struct Away {
		s:    Session,
		pane: u64,
		far:  Far,
		feed: stencil_term::Inbox,
		ms:   f64,
	}

	impl Away {
		fn new() -> Self {
			stencil_time::clock::set_virtual(0.0);
			let mut s = Session::new(Settings::default(), std::env::temp_dir(), true);
			s.window_focused = false;
			let pane = s.focus_id().expect("a pane");
			let (far, feed) = (Far::default(), stencil_term::Inbox::new());
			let screen = stencil_term::Screen::new(80, 24);
			s.pane_mut(pane).expect("the pane").term =
				Some(Terminal::remote(screen, far.clone(), &feed));
			Self { s, pane, far, feed, ms: 0.0 }
		}

		/// The program prints `output`, reading a password or not.
		fn print(&mut self, output: &str, reads: bool) {
			self.far.0.store(reads, Ordering::Relaxed);
			self.feed.push(output.as_bytes());
			self.s.poll();
		}

		fn wait(&mut self, ms: f64) {
			self.ms += ms;
			stencil_time::clock::set_virtual(self.ms);
			self.s.poll();
		}

		/// The pane's entries that call for you.
		fn calls(&self) -> usize {
			let entries = self.s.inbox.entries().iter();
			entries
				.filter(|e| e.pane == self.pane && e.alert == Alert::Waiting)
				.count()
		}
	}

	#[test]
	fn a_prompt_nobody_sees_waits_on_you_until_it_is_answered() {
		let mut away = Away::new();
		let mut needs = Needs::default();
		away.print("[sudo] password for me: ", true);
		away.wait(1000.0);
		assert_eq!(away.calls(), 0, "it has not rested yet");
		away.wait(1500.0);
		assert_eq!(away.calls(), 1);
		needs.sync(&away.s, away.ms);
		let stacks = needs.stacks(Shelf::Stage);
		assert_eq!(stacks.iter().map(|s| s.group).collect::<Vec<_>>(), [Group::SignIns]);
		let item = &needs.items()[0];
		assert!(!item.reply && !item.notice, "no card takes a password");
		away.print("\r\n", false);
		assert_eq!(away.calls(), 0);
		assert_eq!(away.s.pane(away.pane).expect("the pane").signals.alert, None);
		needs.sync(&away.s, away.ms);
		assert!(needs.stacks(Shelf::Center).is_empty());
	}

	#[test]
	fn a_prompt_you_left_is_silent_and_the_next_one_calls() {
		let mut away = Away::new();
		away.s.window_focused = true;
		away.print("Password: ", true);
		away.s.window_focused = false;
		away.wait(5000.0);
		assert_eq!(away.calls(), 0);
		away.print("\r\nSorry, try again.\r\nPassword: ", true);
		away.wait(2500.0);
		assert_eq!(away.calls(), 1);
	}

	#[test]
	fn hidden_keys_without_a_prompt_and_the_setting_off_call_nobody() {
		let mut away = Away::new();
		away.print("Working", true);
		away.wait(5000.0);
		assert_eq!(away.calls(), 0);
		away.print("\r\nPassword: ", true);
		away.wait(2500.0);
		assert_eq!(away.calls(), 1);
		away.s.settings.agents.notify_password = false;
		away.wait(16.0);
		assert_eq!(away.calls(), 0, "switched off it takes back what it said");
	}
}
