//! The program in front of a terminal, as the machine running it says.
//!
//! A command line names only what the shell started: a script ending in
//! `exec claude`, an alias or `cd app && claude` hides the agent reading the
//! keys. The pane's daemon knows the leader of the terminal's foreground
//! process group ([`Client::process`](crate::daemon::client::Client::process)),
//! for a pane of this machine and for one a phone shows from another alike.
//! What runs in that group beside its leader goes by the leader: an agent
//! whose script waits for it by the script, an editor an agent runs in its
//! own group by the agent.

use flume::{Receiver, TryRecvError};

use super::{Pane, Session, hosts};
use crate::program::Program;

/// How long after one question about a pane its daemon is asked the next
/// (ms), unless a program took or left the alternate screen: a wrapper
/// takes a moment to start its agent, and a busy screen changes on every
/// frame.
const AGAIN_MS: f64 = 2000.0;

/// What is known of the program in front of a pane.
#[derive(Default)]
pub(super) struct Front {
	/// The program its daemon last named, with the command it ran under
	/// ([`PaneCommands::generation`](super::pane::PaneCommands::generation)).
	pub(super) known:  Option<(u64, Program)>,
	/// The last question.
	asked:             Option<Asked>,
	/// Its answer on the way; closed when the daemon had none.
	pub(super) answer: Option<Receiver<Program>>,
}

/// When and of what a pane's daemon was asked.
#[derive(Clone, Copy)]
struct Asked {
	/// The command that ran.
	command:   u64,
	/// The screen's [`version`](stencil_term::Screen::version): while it
	/// stays, so does the program.
	screen:    u64,
	/// The program drew on the alternate screen: an editor starting or
	/// ending changes that.
	alternate: bool,
	/// Document time.
	at:        f64,
}

impl Pane {
	/// The program in front of its terminal: none while its shell waits at a
	/// prompt, or before its daemon answered
	/// ([`Session::follow_front`] asks).
	pub fn front_program(&self) -> Option<Program> {
		self
			.front
			.known
			.filter(|&(command, _)| command == self.commands.generation && !self.rests())
			.map(|(_, program)| program)
	}

	/// Whether its shell reported that no command runs.
	pub fn rests(&self) -> bool {
		self.commands.running.is_none()
			&& (self.commands.generation > 0
				|| self.term.as_ref().is_some_and(|t| t.screen().at_prompt()))
	}
}

impl Session {
	/// Keeps up with the program in front of pane `id`
	/// ([`Pane::front_program`]).
	///
	/// Asks its daemon on a worker once the screen changed since the last
	/// question, [`AGAIN_MS`] apart, or `afresh` whatever it was told before;
	/// the answer wakes the window ([`Session::hear_fronts`]). `now` is
	/// document time. Returns when to call again if a change has to wait for
	/// its turn, so that the last one is asked about too.
	pub fn follow_front(&mut self, id: u64, now: f64, afresh: bool) -> Option<f64> {
		let client = self.client_of(id)?.clone();
		let wake = self.waker();
		let pane = self.pane_mut(id)?;
		if pane.front.answer.is_some() || pane.rests() {
			return None;
		}
		let command = pane.commands.generation;
		let term = pane.term.as_ref()?.screen();
		let (screen, alternate) = (term.version(), term.alt_screen());
		let last = pane.front.asked.filter(|asked| asked.command == command);
		if let Some(asked) = last.filter(|_| !afresh) {
			if asked.screen == screen {
				return None;
			}
			let due = asked.at + AGAIN_MS;
			if now < due && asked.alternate == alternate {
				return Some(due);
			}
		}
		let (tx, rx) = flume::bounded(1);
		let spawned =
			stencil_thread::Builder::new("tern-front", stencil_thread::Qos::User).spawn(move || {
				match client.process(hosts::native(id)) {
					Ok(process) => {
						if let Some(front) = process.foreground {
							let _ = tx.send(Program::of_front(&front.name, &front.argv));
						}
					},
					Err(error) => {
						tracing::debug!(id, %error, "cannot ask what runs in front of a pane");
					},
				}
				drop(tx);
				wake.wake();
			});
		pane.front.asked = Some(Asked { command, screen, alternate, at: now });
		match spawned {
			Ok(_) => pane.front.answer = Some(rx),
			Err(error) => tracing::warn!(id, %error, "cannot start the front program's worker"),
		}
		None
	}

	/// Takes the answers [`Session::follow_front`] waits for. A question
	/// without one (a slow link, a program gone meanwhile) leaves what the
	/// daemon said before.
	pub(super) fn hear_fronts(&mut self) {
		for pane in &mut self.panes {
			let front = &mut pane.front;
			let Some(answer) = &front.answer else {
				continue;
			};
			match answer.try_recv() {
				Err(TryRecvError::Empty) => continue,
				Ok(program) => front.known = front.asked.map(|asked| (asked.command, program)),
				Err(TryRecvError::Disconnected) => {},
			}
			front.answer = None;
		}
	}
}
