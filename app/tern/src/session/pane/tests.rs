use super::*;
use crate::{
	daemon::wire::Reply,
	session::attach::tests::failures::{Host, Watched, window},
};

/// Pane `id` holds a prompt sent while its program slept: in the composer
/// of a chat on its screen, or with none there.
fn holds_prompt(s: &mut Session, id: u64, composer: bool) {
	let pane = s.pane_mut(id).expect("the pane");
	if composer {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		screen.feed(b"still here\r\n");
		screen.feed(
			concat!(
				"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"inline\",\"chat\":true}\x1b\\",
				"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[[\"add\",\"dock\",\"s1\",null,",
				"{\"id\":\"dock\",\"k\":\"col\",\"c\":[{\"id\":\"ed\",\"k\":\"editor\",",
				"\"p\":{\"text\":\"\"}}]}]]}\x1b\\"
			)
			.as_bytes(),
		);
		*pane.term.as_mut().expect("it runs").screen_mut() = screen;
	}
	pane.wake_queue().push(WakeInput::Draft {
		node:   String::from("ed"),
		text:   String::from("deploy it"),
		cursor: 0,
		decor:  None,
		submit: true,
	});
}

/// The prompt of [`holds_prompt`] is an unsent draft that no program is
/// to hear, and either the kept text shows it or it is due in the editor.
#[track_caller]
fn shows_prompt(s: &Session, id: u64, in_text: bool) {
	let pane = s.pane(id).expect("it stays");
	assert_eq!(pane.unsent.as_deref(), Some("deploy it"));
	assert!(!pane.wake_input.as_ref().is_some_and(|q| q.pending()), "nothing waits to be sent");
	let field = pane
		.ended
		.as_ref()
		.filter(|_| pane.keeps_text())
		.and_then(|term| {
			let mut surfaces = term.screen().surfaces().iter();
			surfaces.find_map(|s| Some(s.doc().get("ed")?.text().to_owned()))
		});
	assert_eq!(field.as_deref(), in_text.then_some("deploy it"));
	assert_eq!(pane.unsent_due(), !in_text);
}

/// A draft of a lost host's chat is due once the text that shows it ends,
/// whatever took its place, and at once where no text shows it.
#[test]
fn a_lost_draft_is_due_when_no_text_shows_it() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum Back {
		Live,
		Exited(i32),
		/// Asleep, and out of sight: the window builds no terminal.
		Asleep,
		/// A daemon that cannot replace a program in place: Retry clears
		/// the text first.
		Cleared,
	}
	for back in [Back::Live, Back::Exited(0), Back::Exited(2), Back::Asleep, Back::Cleared] {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, None);
		holds_prompt(&mut s, id, true);
		host.lost(&mut s);
		shows_prompt(&s, id, true);
		s.restart(id);
		shows_prompt(&s, id, true);

		let again = host.comes_back(&mut s, id);
		shows_prompt(&s, id, true);
		match back {
			Back::Live => again.connects(&mut s, 1, None),
			Back::Exited(status) => again.connects(&mut s, 1, Some(status)),
			Back::Asleep => {
				again.sleeps(&mut s);
				assert!(s.pane(id).is_some_and(|p| p.hibernated && p.term.is_none()));
			},
			Back::Cleared => s.pane_mut(id).expect("it stays").reset_for_restart(),
		}
		assert!(s.pane(id).is_some_and(|p| !p.keeps_text()), "{back:?}");
		shows_prompt(&s, id, false);
	}

	// Its program had drawn no composer, or no terminal was here.
	for asleep in [false, true] {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, None);
		holds_prompt(&mut s, id, false);
		if asleep {
			let pane = s.pane_mut(id).expect("the pane");
			pane.hibernated = true;
			pane.term = None;
		}
		host.lost(&mut s);
		assert_eq!(s.pane(id).map(|p| p.keeps_text()), Some(!asleep));
		shows_prompt(&s, id, false);
	}
}

/// Text kept later does not show a draft that an earlier one did.
#[test]
fn a_lost_draft_stays_due_when_its_host_is_lost_again() {
	let host = Host::new(7);
	let mut s = window();
	let id = host.attach(&mut s, "me@box");
	host.connects(&mut s, 1, None);
	holds_prompt(&mut s, id, true);
	host.lost(&mut s);
	let again = host.comes_back(&mut s, id);
	again.connects(&mut s, 1, None);
	again.lost(&mut s);
	assert!(s.pane(id).is_some_and(|p| p.keeps_text()));
	shows_prompt(&s, id, false);
}

/// A prompt sent to a chat whose pane turns out to be gone stays as an
/// unsent draft in its last text, also while a Retry waits or fails. It is
/// due in the editor once a program took the place of that text, which does
/// not hear it, and at once when the text has no composer to show it.
#[test]
fn a_prompt_waiting_for_a_gone_pane_stays_a_draft() {
	for dropped in [None, Some(true), Some(false)] {
		let mut w = Watched::synced();
		holds_prompt(&mut w.s, w.id, true);
		w.host.client.drops();
		w.reconnects_without_it();
		w.answer(true);
		w.s.poll();
		w.ended_with_text();
		shows_prompt(&w.s, w.id, true);

		let mut restart = w.restarts();
		w.s.poll();
		shows_prompt(&w.s, w.id, true);
		if let Some(dropped) = dropped {
			if dropped {
				w.host.client.drops();
			} else {
				w.host.client.hear(Reply::Failed {
					pane:       w.host.pane,
					error:      String::from("no such program"),
					terminal:   false,
					restart_id: restart,
				});
			}
			w.s.poll();
			w.keeps_its_text();
			shows_prompt(&w.s, w.id, true);
			if dropped {
				w.reconnects_without_it();
			}
			w.answer(true);
			w.s.poll();
			shows_prompt(&w.s, w.id, true);
			w.asked();
			restart = w.restarts();
		}
		w.restarted(restart);
		assert!(w.pane().term.is_some());
		shows_prompt(&w.s, w.id, false);
	}

	let mut w = Watched::synced();
	holds_prompt(&mut w.s, w.id, false);
	w.host.client.drops();
	w.reconnects_without_it();
	w.answer(true);
	w.s.poll();
	w.ended_with_text();
	shows_prompt(&w.s, w.id, false);
}
